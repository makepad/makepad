// ported from N:rustc_hir_analysis/src/collect/resolve_bound_vars.rs @8d1a764
use crate::ast::{GenericArgKind, GenericArgsKind};
use super::*;
use super::lifetime_resolve::{LifetimeDecl, LifetimeRes, LifetimeResolution};
use crate::types::{BoundVar, BoundRegionKind};
use crate::next_solver::BoundVariableKind;
use crate::types::variance::GenericIndices;

pub use crate::types::LifetimeId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum BinderId { Item, FnPointer(u32), Trait(u32), Where(u32), Closure(u32), GenericBound(u32), ArgumentImplTrait(u32), Opaque(DefId) }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum LifetimeKey {
    Named(u32, u32),
    Reference(u32),
    SelfReference,
    Path(u32, u32),
    ObjectDefault(u32),
    /// A use inside the where-predicate with binder `Where(pred)`. The derives reuse one type
    /// node under several predicates with different binders, so a use is keyed by the
    /// predicate it is resolved in as well as by its node (the unscoped key stays: last wins).
    Scoped(u32, u32, u32, u32),
}

impl LifetimeKey {
    pub(super) fn scoped(self, pred: Option<u32>) -> LifetimeKey {
        let Some(pred) = pred else { return self };
        match self {
            LifetimeKey::Named(a, b) => LifetimeKey::Scoped(pred, 0, a, b),
            LifetimeKey::Reference(a) => LifetimeKey::Scoped(pred, 1, a, 0),
            LifetimeKey::SelfReference => LifetimeKey::Scoped(pred, 2, 0, 0),
            LifetimeKey::Path(a, b) => LifetimeKey::Scoped(pred, 3, a, b),
            LifetimeKey::ObjectDefault(a) => LifetimeKey::Scoped(pred, 4, a, 0),
            scoped @ LifetimeKey::Scoped(..) => scoped,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ResolvedArg {
    StaticLifetime,
    EarlyBound(LifetimeId),
    LateBound(u32, BoundVar, LifetimeId),
    Free(DefId, LifetimeId),
    Error,
}
impl ResolvedArg {
    fn shifted(self, depth: u32) -> Self {
        match self { Self::LateBound(d, var, id) => Self::LateBound(d + depth, var, id), _ => self }
    }
}

#[derive(Debug)]
pub struct ResolveBoundVars {
    // shared with the lifetime_names query result; copied only when an opaque adds declarations
    pub(super) names: std::sync::Arc<LifetimeResolution>,
    pub(super) named_variable_map: HashMap<LifetimeKey, ResolvedArg>,
    pub(super) late_bound_vars_map: HashMap<BinderId, Vec<BoundVariableKind>>,
    pub(crate) opaque_captured_lifetimes: HashMap<DefId, Vec<(ResolvedArg, LifetimeId)>>,
    pub(super) early_indices: HashMap<LifetimeId, u32>,
    pub(crate) generic_indices: GenericIndices,
}

type TrivialAnswers = HashMap<GenericIndices, std::sync::Arc<ResolveBoundVars>>;

/// Taken once per thread and distinct index set; only the allocator runs under it. The background
/// check runs while the program may fork, so the forking thread holds it across the fork (`lock_for_fork`).
static TRIVIAL: relax_session::sync::Mutex<Option<TrivialAnswers>> = relax_session::sync::Mutex::new(None);

crate::memo_local! {
    /// The answers of TRIVIAL this thread has used: most items are answered here, without a lock.
    /// An answer depends on its key alone, so one kept past `drop_trivial` is still right.
    static TRIVIAL_SEEN: std::cell::RefCell<TrivialAnswers>;
}

/// TRIVIAL, held by the forking thread across a plain fork: parent and child each release it.
pub struct ForkGuard { _trivial: relax_session::sync::MutexGuard<'static, Option<TrivialAnswers>> }

/// Waits for the thread in TRIVIAL, if any, and keeps the others out until the guard is dropped.
pub fn lock_for_fork() -> ForkGuard { ForkGuard { _trivial: TRIVIAL.lock().unwrap_or_else(|e| e.into_inner()) } }

/// Whether TRIVIAL is free now (relax-compiler's settle_tests probes it across prepare and release).
#[doc(hidden)]
pub fn fork_lock_free() -> bool { TRIVIAL.try_lock().is_ok() }

/// Drops the shared trivial answers (a settle rebuild: they are made again on demand). Each
/// thread's own go when its memos are retired, or with the thread.
pub(crate) fn drop_trivial() {
    let t = TRIVIAL.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(t);
}

impl ResolveBoundVars {
    pub(crate) fn is_trivial(&self) -> bool {
        self.names.is_empty() && self.named_variable_map.is_empty() && self.opaque_captured_lifetimes.is_empty()
            && self.early_indices.is_empty() && self.late_bound_vars_map.len() == 1
            && self.late_bound_vars_map.get(&BinderId::Item).is_some_and(|v| v.is_empty())
    }

    /// An item without lifetimes: its answer depends only on its generic indices, so equal
    /// ones are one shared value (most items; each distinct index set is stored once).
    pub(crate) fn share(self) -> std::sync::Arc<ResolveBoundVars> {
        if !self.is_trivial() { return std::sync::Arc::new(self); }
        let seen = TRIVIAL_SEEN.with(|seen| seen.borrow().get(&self.generic_indices).cloned());
        if let Some(seen) = seen { return seen; }
        let (key, made) = (self.generic_indices.clone(), std::sync::Arc::new(self));
        let shared = TRIVIAL.lock().unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Default::default).entry(key.clone()).or_insert(made).clone();
        TRIVIAL_SEEN.with(|seen| seen.borrow_mut().insert(key, shared.clone()));
        shared
    }
    /// The lifetime resolution these bound variables were made from (with any opaque-capture
    /// declarations they added).
    pub(crate) fn names(&self) -> &std::sync::Arc<LifetimeResolution> { &self.names }
    /// memory report: (names owned here, other maps) heap bytes; shared names count as 0
    pub(crate) fn heap_bytes_split(&self) -> (usize, usize) {
        fn hm<K, V, S>(m: &std::collections::HashMap<K, V, S>) -> usize { m.capacity() * (std::mem::size_of::<(K, V)>() + 1) * 8 / 7 }
        let names = if std::sync::Arc::strong_count(&self.names) > 1 { 0 } else { self.names.heap_bytes() };
        let rest = hm(&self.named_variable_map) + hm(&self.late_bound_vars_map) + self.late_bound_vars_map.values().map(|v| v.capacity() * std::mem::size_of::<crate::next_solver::BoundVariableKind>()).sum::<usize>()
            + hm(&self.opaque_captured_lifetimes) + self.opaque_captured_lifetimes.values().map(|v| v.capacity() * std::mem::size_of::<(ResolvedArg, LifetimeId)>()).sum::<usize>()
            + hm(&self.early_indices) + (self.generic_indices.lifetimes.capacity() + self.generic_indices.types_consts.capacity() + self.generic_indices.consts.capacity()) * 4;
        (names, rest)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BinderScopeType { Normal, Concatenating }

enum Scope {
    Root { parent: Vec<LifetimeId> },
    Binder { bound_vars: Vec<(LifetimeId, ResolvedArg)>, scope_type: BinderScopeType, id: BinderId, apit: bool },
    Body(DefId),
    ObjectLifetimeDefault(Option<ResolvedArg>),
    Supertrait(Vec<BoundVariableKind>),
    TraitRefBoundary,
    Opaque(DefId),
    LateBoundary { what: &'static str, deny_late_regions: bool },
}

struct BoundVarContext<'a> {
    tcx: &'a Tcx,
    prog: &'a Program,
    owner: DefId,
    file: u32,
    module: u32,
    rbv: ResolveBoundVars,
    scopes: Vec<Scope>,
    capture_errors: Vec<u32>,
    /// the names and declarations this owner's paths resolved already
    paths: std::cell::RefCell<super::lifetime_resolve::PathCache>,
}

impl BoundVarContext<'_> {
    fn cause(&self, span: u32) -> crate::next_solver::fulfill::ObligationCause {
        crate::next_solver::fulfill::ObligationCause { body_id: self.owner, span }
    }

    /// The where-predicate whose binder encloses the current position.
    fn pred(&self) -> Option<u32> {
        self.scopes.iter().rev().find_map(|scope| match scope { Scope::Binder { id: BinderId::Where(n), .. } => Some(*n), _ => None })
    }
    /// The recorded mapping of a use: the one made in the current predicate, else the plain one.
    fn mapped(&self, key: LifetimeKey) -> Option<ResolvedArg> {
        self.rbv.named_variable_map.get(&key.scoped(self.pred())).or_else(|| self.rbv.named_variable_map.get(&key)).copied()
    }
    fn map_use(&mut self, key: LifetimeKey, arg: ResolvedArg) {
        if let Some(pred) = self.pred() { self.rbv.named_variable_map.insert(key.scoped(Some(pred)), arg); }
        self.rbv.named_variable_map.insert(key, arg);
    }

    fn declaration(&self, id: LifetimeId) -> &LifetimeDecl {
        if id.owner == self.owner { &self.rbv.names.declarations[id.local as usize] }
        else { self.rbv.names.inherited.iter().find(|d| d.id == id).expect("inherited lifetime declaration") }
    }

    /// resolve_bound_vars.rs:1560-1668. Captures are remapped from the outermost
    /// opaque inward; an inner opaque captures the outer opaque's fresh identity.
    fn remap_opaque_captures(&mut self, scopes: &[DefId], mut lifetime: ResolvedArg, span: u32) -> ResolvedArg {
        if !scopes.is_empty() {
            if let ResolvedArg::LateBound(_, _, id) = lifetime {
                if self.declaration(id).binder != BinderId::Item {
                    self.capture_errors.push(span);
                    self.tcx.dcx.delayed_bug(self.cause(span), "opaque capture error not emitted".into());
                    lifetime = ResolvedArg::Error;
                }
            }
        }
        for &opaque in scopes.iter().rev() {
            let existing = self.rbv.opaque_captured_lifetimes.entry(opaque).or_default().iter().find(|(arg, _)| *arg == lifetime).map(|(_, id)| *id);
            let id = if let Some(id) = existing { id } else {
                let id = LifetimeId { owner: self.owner, local: self.rbv.names.declarations.len() as u32 };
                let name = match lifetime {
                    ResolvedArg::EarlyBound(id) | ResolvedArg::LateBound(_, _, id) | ResolvedArg::Free(_, id) => self.declaration(id).name.clone(),
                    _ => None,
                };
                std::sync::Arc::make_mut(&mut self.rbv.names).declarations.push(LifetimeDecl { id, binder: BinderId::Opaque(opaque), name, span });
                self.rbv.opaque_captured_lifetimes.get_mut(&opaque).unwrap().push((lifetime, id));
                id
            };
            lifetime = ResolvedArg::EarlyBound(id);
        }
        lifetime
    }

    fn emit_opaque_capture_errors(&mut self) {
        let spans = std::mem::take(&mut self.capture_errors);
        for span in spans {
            self.tcx.dcx.report_unowned(self.cause(span), "opaque type captures a higher-ranked lifetime".into());
        }
    }

    fn visit_lifetime(&mut self, key: LifetimeKey, span: u32) {
        let res = self.rbv.names.uses.get(&key.scoped(self.pred())).or_else(|| self.rbv.names.uses.get(&key)).copied().expect("lifetime resolved before bound-variable collection");
        match res {
            LifetimeRes::Static => self.map_use(key, ResolvedArg::StaticLifetime),
            LifetimeRes::Error => self.map_use(key, ResolvedArg::Error),
            LifetimeRes::Infer => {}
            LifetimeRes::Param(id) => self.resolve_lifetime_ref(id, key, span),
        }
    }

    fn named_lifetime(&mut self, name: ast::Ident) { self.visit_lifetime(LifetimeKey::Named(name.lo, name.hi), name.lo); }

    /// resolve_bound_vars.rs:1354-1560: opaque boundaries reset late depth;
    /// only late-bound parameters are liberated when crossing a body scope.
    fn resolve_lifetime_ref(&mut self, id: LifetimeId, key: LifetimeKey, span: u32) {
        let mut depth = 0;
        let mut body = None;
        let mut boundary = None;
        let mut captures = Vec::new();
        let mut result = None;
        for scope in self.scopes.iter().rev() {
            match scope {
                Scope::Root { parent } => {
                    if parent.contains(&id) { result = Some(ResolvedArg::EarlyBound(id)); }
                    break;
                }
                Scope::Binder { bound_vars, scope_type, apit, .. } => {
                    if let Some((_, arg)) = bound_vars.iter().find(|(decl, _)| *decl == id) {
                        result = Some(arg.shifted(depth));
                        break;
                    }
                    if *scope_type == BinderScopeType::Normal { depth += 1; }
                    if *apit && self.declaration(id).name.is_none() {
                        let def = self.prog.def(self.owner);
                        let ast = &self.prog.files[self.file as usize].ast;
                        let async_fn = matches!(ast.item(def.item).kind, ItemKind::Fn(sig, _, _) if ast.fn_sig(sig).asyncness);
                        if !async_fn {
                            self.tcx.dcx.report_unowned(self.cause(span), "E0658: anonymous lifetimes in `impl Trait` are unstable".into());
                            return;
                        }
                    }
                }
                Scope::Body(owner) => body = Some(*owner),
                Scope::Opaque(def) => { captures.push(*def); depth = 0; }
                Scope::LateBoundary { what, deny_late_regions: true } => boundary = Some(*what),
                Scope::LateBoundary { deny_late_regions: false, .. } | Scope::ObjectLifetimeDefault(_) | Scope::Supertrait(_) | Scope::TraitRefBoundary => {}
            }
        }
        if let Some(arg) = result {
            let mut arg = self.remap_opaque_captures(&captures, arg, span);
            if let ResolvedArg::LateBound(_, _, id) = arg {
                if let Some(what) = boundary {
                    self.tcx.dcx.report_unowned(self.cause(span), format!("cannot capture late-bound lifetime in {what}"));
                    arg = ResolvedArg::Error;
                } else if let Some(body) = body { arg = ResolvedArg::Free(body, id); }
            }
            self.map_use(key, arg);
        } else if self.scopes.iter().any(|scope| matches!(scope, Scope::Binder { apit: true, .. })) {
            self.tcx.dcx.report_unowned(self.cause(span), "lifetime is not accessible in this impl Trait bound".into());
        } else {
            self.tcx.dcx.delayed_bug(self.cause(span), "could not resolve lifetime in bound-variable scope".into());
        }
    }

    fn poly_trait_ref_binder_info(&mut self) -> (Vec<BoundVariableKind>, BinderScopeType) {
        let mut supertrait_vars = Vec::new();
        for scope in self.scopes.iter().rev() {
            match scope {
                Scope::Body(_) | Scope::Root { .. } => break,
                Scope::Supertrait(vars) => supertrait_vars = vars.clone(),
                Scope::TraitRefBoundary => {
                    if !supertrait_vars.is_empty() {
                        self.tcx.dcx.delayed_bug(self.cause(0), "supertrait lifetimes without a binder".into());
                    }
                    break;
                }
                Scope::Binder { id, .. } => {
                    let mut vars = self.rbv.late_bound_vars_map.get(id).cloned().unwrap_or_default();
                    vars.extend(supertrait_vars);
                    return (vars, BinderScopeType::Concatenating);
                }
                Scope::Opaque(_) | Scope::ObjectLifetimeDefault(_) | Scope::LateBoundary { .. } => {}
            }
        }
        (Vec::new(), BinderScopeType::Normal)
    }

    fn push_binder(&mut self, id: BinderId, mut binders: Vec<BoundVariableKind>, scope_type: BinderScopeType, apit: bool) {
        let mut bound_vars = Vec::new();
        if let Some(declarations) = self.rbv.names.binders.get(&id) {
            for &decl in declarations {
                let arg = ResolvedArg::LateBound(0, BoundVar(binders.len() as u32), decl);
                bound_vars.push((decl, arg));
                binders.push(BoundVariableKind::Region(BoundRegionKind::Named(decl)));
            }
        }
        self.rbv.late_bound_vars_map.insert(id, binders);
        self.scopes.push(Scope::Binder { bound_vars, scope_type, id, apit });
    }

    fn resolve_object_lifetime_default(&mut self, key: LifetimeKey) {
        let mut depth = 0;
        let mut captures = Vec::new();
        let mut result = ResolvedArg::StaticLifetime;
        for scope in self.scopes.iter().rev() {
            match scope {
                Scope::Binder { scope_type: BinderScopeType::Normal, .. } => depth += 1,
                Scope::Root { .. } => break,
                Scope::Body(_) | Scope::ObjectLifetimeDefault(None) => return,
                Scope::ObjectLifetimeDefault(Some(arg)) => { result = arg.shifted(depth); break; }
                Scope::Opaque(def) => { captures.push(*def); depth = 0; }
                _ => {}
            }
        }
        let result = self.remap_opaque_captures(&captures, result, 0);
        self.map_use(key, result);
    }

    /// rustc_hir_analysis check_opaque_precise_captures: the `use<..>` list names each parameter once, lifetimes
    /// first, and every type and const parameter in scope of the opaque.
    fn check_precise_captures(&mut self, bounds: ast::List<ast::Bound>) {
        let ast = &self.prog.files[self.file as usize].ast;
        let Some(args) = ast.list(bounds).iter().find_map(|b| if let ast::Bound::Use(a) = b { Some(*a) } else { None }) else { return };
        let Some(GenericArgsKind::Angle(list)) = ast.gargs_kind(args) else { return };
        let text = |i: ast::Ident| self.prog.files[self.file as usize].text(i).to_string();
        let mut seen: Vec<String> = Vec::new();
        let mut first_non_lifetime = false;
        for arg in ast.list(list) {
            let (name, pos, lifetime) = match arg.kind() {
                GenericArgKind::Lifetime(lt) => (text(lt), lt.lo, true),
                GenericArgKind::Type(t) => match ast.ty(t) {
                    ast::Ty::Path(p) if p.no_qself() && ast.segs(p.segs).len() == 1 => { let seg = ast.segs(p.segs)[0]; (text(ast.seg_name(seg)), ast.seg_name(seg).lo, false) }
                    _ => continue,
                },
                _ => continue,
            };
            if lifetime && first_non_lifetime {
                self.tcx.dcx.report_unowned(self.cause(pos), format!("lifetime parameter `{}` must be listed before non-lifetime parameters", name));
            }
            if !lifetime { first_non_lifetime = true; }
            if seen.contains(&name) {
                self.tcx.dcx.report_unowned(self.cause(pos), format!("cannot capture parameter `{}` twice", name));
            }
            seen.push(name);
        }
    }

    fn visit_opaque_ty(&mut self, opaque: DefId, bounds: ast::List<ast::Bound>, async_output: Option<ast::TyId>) {
        if self.tcx.validates(self.prog, self.file) { self.check_precise_captures(bounds); }
        self.rbv.opaque_captured_lifetimes.entry(opaque).or_default();
        let ast = &self.prog.files[self.file as usize].ast;
        let span = ast.item(self.prog.def(self.owner).item).lo;
        if opaque_captures_all_in_scope_lifetimes(self.tcx, self.prog, self.owner, bounds, matches!(self.prog.def_node(opaque), Some((_, relax_front::def_collector::NodeId::AsyncReturn(_))))) {
            let mut depth = 0;
            let mut captures = vec![opaque];
            for i in (0..self.scopes.len()).rev() {
                match &self.scopes[i] {
                    Scope::Binder { bound_vars, scope_type, .. } => {
                        let vars = bound_vars.clone();
                        let normal = *scope_type == BinderScopeType::Normal;
                        for &(decl, arg) in vars.iter().rev() {
                            self.remap_opaque_captures(&captures, arg.shifted(depth), self.declaration(decl).span);
                        }
                        if normal { depth += 1; }
                    }
                    Scope::Root { parent } => {
                        let parent = parent.clone();
                        for &decl in parent.iter().rev() {
                            self.remap_opaque_captures(&captures, ResolvedArg::EarlyBound(decl), self.declaration(decl).span);
                        }
                        break;
                    }
                    Scope::Opaque(def) => { captures.push(*def); depth = 0; }
                    Scope::Body(_) => panic!("return opaque capture inside body scope"),
                    Scope::ObjectLifetimeDefault(_) | Scope::Supertrait(_) | Scope::TraitRefBoundary | Scope::LateBoundary { .. } => {}
                }
            }
            self.rbv.opaque_captured_lifetimes.get_mut(&opaque).unwrap().reverse();
        }
        self.scopes.push(Scope::Opaque(opaque));
        self.scopes.push(Scope::TraitRefBoundary);
        self.scopes.push(Scope::LateBoundary { what: "nested impl Trait", deny_late_regions: false });
        self.visit_bounds(bounds);
        if let Some(output) = async_output { self.visit_ty(output); }
        self.scopes.pop(); self.scopes.pop(); self.scopes.pop();
        let _ = span;
        self.emit_opaque_capture_errors();
    }
}

fn opaque_captures_all_in_scope_lifetimes(_tcx: &Tcx, prog: &Program, owner: DefId, bounds: ast::List<ast::Bound>, is_async: bool) -> bool {
    let def = prog.def(owner);
    let ast = &prog.files[def.file as usize].ast;
    if ast.list(bounds).iter().any(|b| matches!(b, ast::Bound::Use(_))) { return false; }
    let parent = prog.def(def.parent);
    let trait_impl = parent.kind == DefKind::Impl && { let a = &prog.files[parent.file as usize].ast; a.as_impl(&a.item(parent.item).kind).is_some_and(|i| i.trait_.is_some()) };
    is_async || prog.crates[def.krate as usize].edition >= 2024 || parent.kind == DefKind::Trait || trait_impl
}

struct LifetimeCollector<'a> {
    tcx: &'a Tcx,
    prog: &'a Program,
    owner: DefId,
    names: &'a LifetimeResolution,
    constrained: bool,
    regions: Vec<LifetimeId>,
    has_fully_capturing_opaque: bool,
}
impl LifetimeCollector<'_> {
    fn lifetime(&mut self, key: LifetimeKey) {
        if let Some(LifetimeRes::Param(id)) = self.names.uses.get(&key) {
            if !self.regions.contains(id) { self.regions.push(*id); }
        }
    }
    fn named(&mut self, name: ast::Ident) { self.lifetime(LifetimeKey::Named(name.lo, name.hi)); }
    fn generic_arg(&mut self, arg: ast::GenericArg) {
        let ast = &self.prog.files[self.prog.def(self.owner).file as usize].ast;
        match arg.kind() {
            GenericArgKind::Lifetime(name) => self.named(name),
            GenericArgKind::Type(ty) => self.ty(ty),
            GenericArgKind::Binding(row) => {
                let crate::ast::GenericBindingRow { args, ty, .. } = *ast.row(row);
                self.args(args);
                self.ty(ty);
            }
            GenericArgKind::Constraint(row) => {
                let crate::ast::GenericConstraintRow { args, bounds, .. } = *ast.row(row);
                self.args(args);
                self.bounds(bounds);
            }
            GenericArgKind::Const(_) => {}
        }
    }
    fn args(&mut self, args: ast::GenericArgsId) {
        let ast = &self.prog.files[self.prog.def(self.owner).file as usize].ast;
        match ast.gargs_kind(args) {
            Some(GenericArgsKind::Angle(arguments)) => for &arg in ast.list(arguments) { self.generic_arg(arg); },
            Some(GenericArgsKind::Paren(row)) => {
                let crate::ast::ParenArgsRow { inputs, ret: output } = *ast.row(row);
                for &ty in ast.list(inputs) { self.ty(ty); }
                if let Some(ty) = &output.get() { self.ty(*ty); }
            }
            None => {}
        }
    }
    fn path(&mut self, path: &ast::Path) {
        let file = self.prog.def(self.owner).file;
        let ast = &self.prog.files[file as usize].ast;
        if self.constrained {
            if path.has_qself() { return; }
            if path.segs.len() > 1 {
                let root = ast.segs(path.segs)[0];
                let symbol = self.prog.syms.get(self.prog.files[file as usize].seg_text(root));
                if ast.seg_kind(root) == SegKind::SelfType || symbol.is_some_and(|name| self.tcx.lifetime_path_is_parameter(self.prog, self.owner, name)) { return; }
            }
            let resolved = self.tcx.lifetime_path_def(self.prog, self.owner, file, self.tcx.item_module(self.prog, self.owner), path);
            if let Some(def) = resolved {
                if self.prog.def(def).kind == DefKind::AssocTy { return; }
                if self.prog.def(def).kind == DefKind::TypeAlias {
                    self.alias_args(def, path);
                    return;
                }
            }
            if let Some(last) = ast.segs(path.segs).last() {
                self.args(ast.seg_args(*last));
                let segment = path.segs.lo + path.segs.len() as u32 - 1;
                self.implicit_args(segment);
            }
        } else {
            if let Some(qself) = ast.qself(path) {
                self.ty(qself.ty);
                if let Some(path) = qself.trait_path.get() { self.path(&path); }
            }
            for (i, segment) in ast.segs(path.segs).iter().enumerate() {
                self.args(ast.seg_args(*segment));
                self.implicit_args(path.segs.lo + i as u32);
            }
        }
    }
    fn implicit_args(&mut self, segment: u32) {
        let mut i = 0;
        while self.names.uses.contains_key(&LifetimeKey::Path(segment, i)) {
            self.lifetime(LifetimeKey::Path(segment, i));
            i += 1;
        }
    }
    /// resolve_bound_vars.rs:2668-2781: inspect the alias's identity type and
    /// visit only arguments that remain outside projections after expansion.
    fn alias_args(&mut self, alias: DefId, path: &ast::Path) {
        use crate::types::fold::{TypeFolder, super_fold_ty};
        struct ConstrainedCollectorPostHirTyLowering { constrained: Vec<bool>, types: Vec<u32> }
        impl TypeFolder for ConstrainedCollectorPostHirTyLowering {
            fn fold_ty(&mut self, tys: &Types, ty: TyId, depth: u32) -> TyId {
                match tys.kind(ty) {
                    TyKind::Param(index) => {
                        if let Some(&index) = self.types.get(*index as usize) { self.constrained[index as usize] = true; }
                    }
                    TyKind::Alias(_, crate::types::AliasTy { kind: AliasTyKind::Projection { .. } | AliasTyKind::Inherent { .. }, .. }) => return ty,
                    _ => {}
                }
                super_fold_ty(tys, ty, self, depth)
            }
            fn fold_region(&mut self, tys: &Types, region: RegionId, _: u32) -> RegionId {
                if let RegionKind::ReEarlyParam(index) = tys.region_kind(region) {
                    if let Some(slot) = self.constrained.get_mut(index as usize) { *slot = true; }
                }
                region
            }
            fn fold_const(&mut self, _: &Types, value: crate::consts::Const, _: u32) -> crate::consts::Const { value }
        }
        let indices = self.tcx.generic_indices_of(self.prog, alias);
        let mut walker = ConstrainedCollectorPostHirTyLowering {
            constrained: vec![false; indices.lifetimes.len() + indices.types_consts.len()], types: indices.types_consts.clone(),
        };
        if let Ok(ty) = self.tcx.type_of(self.prog, alias) { walker.fold_ty(&self.tcx.tys, ty, 0); }
        let ast = &self.prog.files[self.prog.def(self.owner).file as usize].ast;
        let last = ast.segs(path.segs).last().expect("path segment");
        let segment = path.segs.lo + path.segs.len() as u32 - 1;
        let mut i = 0;
        while self.names.uses.contains_key(&LifetimeKey::Path(segment, i)) {
            if walker.constrained.get(i as usize) == Some(&true) { self.lifetime(LifetimeKey::Path(segment, i)); }
            i += 1;
        }
        if let Some(GenericArgsKind::Angle(arguments)) = ast.gargs_kind(ast.seg_args(*last)) {
            for &arg in ast.list(arguments) {
                if matches!(arg.kind(), GenericArgKind::Binding(..) | GenericArgKind::Constraint(..)) { continue; }
                match walker.constrained.get(i as usize) {
                    Some(true) => self.generic_arg(arg),
                    Some(false) => {},
                    None => self.tcx.dcx.delayed_bug(crate::next_solver::fulfill::ObligationCause { body_id: self.owner, span: path.lo }, "incorrect generic argument count for alias".into()),
                }
                i += 1;
            }
        }
    }
    fn bounds(&mut self, bounds: ast::List<ast::Bound>) {
        let ast = &self.prog.files[self.prog.def(self.owner).file as usize].ast;
        for bound in ast.list(bounds) {
            match *bound {
                ast::Bound::Lifetime(name) => self.named(name),
                ast::Bound::Trait { path, .. } => self.path(&path),
                ast::Bound::Use(args) => self.args(args),
            }
        }
    }
    fn ty(&mut self, ty: ast::TyId) {
        let ast = &self.prog.files[self.prog.def(self.owner).file as usize].ast;
        match *ast.ty(ty) {
            ast::Ty::Path(path) => self.path(&path),
            ast::Ty::Ref(_, name, inner) => {
                self.lifetime(name.get().map_or(LifetimeKey::Reference(ty.0), |lt| LifetimeKey::Named(lt.lo, lt.hi)));
                self.ty(inner);
            }
            ast::Ty::Ptr(_, inner) | ast::Ty::Slice(inner) | ast::Ty::Array(inner, _) | ast::Ty::Paren(inner) => self.ty(inner),
            ast::Ty::Tuple(types) => for &ty in ast.list(types) { self.ty(ty); },
            ast::Ty::Fn(pointer) => {
                let pointer = ast.fn_ptr(pointer);
                for &ty in ast.list(pointer.params) { self.ty(ty); }
                if let Some(ty) = pointer.ret.get() { self.ty(ty); }
            }
            ast::Ty::DynTrait(bounds, _) => self.bounds(bounds),
            ast::Ty::ImplTrait(bounds) => {
                self.has_fully_capturing_opaque |= opaque_captures_all_in_scope_lifetimes(self.tcx, self.prog, self.owner, bounds, false);
                self.bounds(bounds);
            }
            _ => {}
        }
    }
    fn generics(&mut self, generics: &ast::Generics) {
        let ast = &self.prog.files[self.prog.def(self.owner).file as usize].ast;
        for param in ast.list(generics.params) {
            match param.kind {
                GenericParamKind::Lifetime(bounds) => if !bounds.is_empty() {
                    self.named(param.name);
                    for &lt in ast.list(bounds) { self.named(lt); }
                },
                GenericParamKind::Type(bounds, default) => {
                    self.bounds(bounds);
                    if let Some(ty) = default.get() { self.ty(ty); }
                }
                GenericParamKind::Const(ty, _) => self.ty(ty),
            }
        }
        for pred in ast.list(generics.where_) {
            match *pred {
                ast::WherePred::Lifetime(lt, bounds) => { self.named(lt); for &lt in ast.list(bounds) { self.named(lt); } }
                ast::WherePred::Bound { ty, bounds, .. } => { self.ty(ty); self.bounds(bounds); }
            }
        }
    }
}

pub(crate) fn owner_generics(prog: &Program, owner: DefId) -> ast::Generics {
    let def = prog.def(owner);
    let ast = &prog.files[def.file as usize].ast;
    match ast.kind_generics(&ast.item(def.item).kind) {
        Some(g) => *g,
        None => Default::default(),
    }
}

/// The bound variables of `owner`: of its signature alone when it is a fn whose body is lazily
/// parsed (the body's go on with `extend_bound_vars_with_fn_body`), else of the whole owner.
pub(crate) fn resolve_bound_vars(tcx: &Tcx, prog: &Program, owner: DefId, parent: Option<&ResolveBoundVars>) -> ResolveBoundVars {
    resolve_bound_vars_mode(tcx, prog, owner, parent, !prog.fn_is_lazy(owner))
}

/// `resolve_bound_vars`; `include_body` as the owner's lifetime resolution (`resolve_lifetimes`):
/// a fn's parameter patterns and body block too.
pub(crate) fn resolve_bound_vars_mode(tcx: &Tcx, prog: &Program, owner: DefId, parent: Option<&ResolveBoundVars>, include_body: bool) -> ResolveBoundVars {
    let def = prog.def(owner);
    let ast = &prog.files[def.file as usize].ast;
    let names = tcx.resolve_lifetime_names(prog, owner);
    let generics = owner_generics(prog, owner);
    let function = match ast.item(def.item).kind { ItemKind::Fn(sig, _, _) => Some(ast.fn_sig(sig)), _ => None };
    let mut late = Vec::new();
    let apits = function.map_or_else(Vec::new, |sig| super::fn_impl_trait_params(ast, sig));
    // (only a lifetime the fn declares itself can be late-bound: most declare none)
    if let Some(sig) = function.filter(|_| names.declarations.iter().any(|d| d.binder == BinderId::Item)) {
        let collector = |constrained| LifetimeCollector { tcx, prog, owner, names: &names, constrained, regions: Vec::new(), has_fully_capturing_opaque: false };
        let mut inputs = collector(true);
        for p in ast.list(sig.params) { inputs.ty(p.ty); }
        match sig.self_param.get() {
            Some(ast::SelfParam::Ref(name, _)) => inputs.lifetime(name.get().map_or(LifetimeKey::SelfReference, |lt| LifetimeKey::Named(lt.lo, lt.hi))),
            Some(ast::SelfParam::Typed(_, ty)) => inputs.ty(ty),
            _ => {}
        }
        let mut output = collector(false);
        if let Some(ty) = sig.ret.get() { output.ty(ty); }
        if sig.asyncness || output.has_fully_capturing_opaque {
            for declaration in &names.declarations {
                if declaration.binder == BinderId::Item { output.regions.push(declaration.id); }
            }
        }
        let mut where_clause = collector(false);
        where_clause.generics(&generics);
        for &ty in &apits {
            if let ast::Ty::ImplTrait(bounds) = ast.ty(ty) { where_clause.bounds(*bounds); }
        }
        for declaration in &names.declarations {
            if declaration.binder == BinderId::Item && !where_clause.regions.contains(&declaration.id) &&
                (inputs.regions.contains(&declaration.id) || !output.regions.contains(&declaration.id)) {
                late.push(declaration.id);
            }
        }
    }
    let mut indices = parent.map_or_else(GenericIndices::default, |p| p.generic_indices.clone());
    let mut early_indices = parent.map_or_else(HashMap::default, |p| p.early_indices.clone());
    let mut index = (indices.lifetimes.len() + indices.types_consts.len()) as u32;
    if def.kind == DefKind::Trait { indices.types_consts.push(index); index += 1; }
    for param in ast.list(generics.params) {
        match param.kind {
            GenericParamKind::Lifetime(_) => {
                let LifetimeRes::Param(id) = names.uses[&LifetimeKey::Named(param.name.lo, param.name.hi)] else { unreachable!() };
                if late.contains(&id) { continue; }
                early_indices.insert(id, index);
                indices.lifetimes.push(index);
            }
            GenericParamKind::Type(..) => indices.types_consts.push(index),
            GenericParamKind::Const(..) => { indices.types_consts.push(index); indices.consts.push(index); }
        }
        index += 1;
    }
    // ast_lowering/item.rs:1803-1819: generated lifetime declarations follow
    // written parameters; synthetic APIT parameters follow those lifetimes.
    for declaration in &names.declarations {
        if declaration.binder == BinderId::Item && declaration.name.is_none() && !late.contains(&declaration.id) {
            early_indices.insert(declaration.id, index);
            indices.lifetimes.push(index);
            index += 1;
        }
    }
    for _ in &apits { indices.types_consts.push(index); index += 1; }
    let mut bound_vars = Vec::new();
    for declaration in &names.declarations {
        if declaration.binder != BinderId::Item { continue; }
        let arg = if let Some(index) = late.iter().position(|id| *id == declaration.id) {
            ResolvedArg::LateBound(0, BoundVar(index as u32), declaration.id)
        } else { ResolvedArg::EarlyBound(declaration.id) };
        bound_vars.push((declaration.id, arg));
    }
    let mut late_bound_vars_map = HashMap::default();
    late_bound_vars_map.insert(BinderId::Item, late.iter().map(|&id| BoundVariableKind::Region(BoundRegionKind::Named(id))).collect());
    let inherited = names.inherited.iter().map(|d| d.id).collect();
    // Every item pushes a boundary above the root and binder during the walk.
    let mut scopes = Vec::with_capacity(4);
    scopes.push(Scope::Root { parent: inherited });
    scopes.push(Scope::Binder { bound_vars, scope_type: BinderScopeType::Normal, id: BinderId::Item, apit: false });
    if function.is_none() { scopes.push(Scope::TraitRefBoundary); }
    let mut visitor = BoundVarContext {
        tcx, prog, owner, file: def.file, module: tcx.item_module(prog, owner), capture_errors: Vec::new(),
        rbv: ResolveBoundVars { names, named_variable_map: Default::default(), late_bound_vars_map,
            opaque_captured_lifetimes: Default::default(), early_indices, generic_indices: indices },
        scopes,
        paths: Default::default(),
    };
    visitor.visit_item(&apits, include_body);
    for captures in visitor.rbv.opaque_captured_lifetimes.values() {
        for (i, &(_, captured)) in captures.iter().enumerate() { visitor.rbv.early_indices.insert(captured, index + i as u32); }
    }
    visitor.rbv
}

/// Extend the signature-only bound variables of lazily parsed fn `owner` with its parameter
/// patterns and body block (`sig_rbv` is not changed: its values are copied once). The body's
/// lifetime declarations follow the signature's and its opaques' captures
/// (`lifetime_resolve::extend_with_fn_body` starts from `sig_rbv.names`), so no id is reused;
/// the scopes are those the one-pass walk has at the body: the root, the item's binder (its
/// early- and late-bound parameters as the signature pass bound them), the body.
pub(crate) fn extend_bound_vars_with_fn_body(tcx: &Tcx, prog: &Program, owner: DefId, sig_rbv: &ResolveBoundVars) -> ResolveBoundVars {
    let def = prog.def(owner);
    let ast = &prog.files[def.file as usize].ast;
    let mut names = (*sig_rbv.names).clone();
    super::lifetime_resolve::extend_with_fn_body(tcx, prog, owner, &mut names);
    let late = sig_rbv.late_bound_vars_map.get(&BinderId::Item).map_or(&[][..], Vec::as_slice);
    let mut bound_vars = Vec::new();
    for declaration in &names.declarations {
        if declaration.binder != BinderId::Item { continue; }
        let arg = match late.iter().position(|v| *v == BoundVariableKind::Region(BoundRegionKind::Named(declaration.id))) {
            Some(index) => ResolvedArg::LateBound(0, BoundVar(index as u32), declaration.id),
            None => ResolvedArg::EarlyBound(declaration.id),
        };
        bound_vars.push((declaration.id, arg));
    }
    let inherited = names.inherited.iter().map(|d| d.id).collect();
    let rbv = ResolveBoundVars {
        names: names.share(),
        named_variable_map: sig_rbv.named_variable_map.clone(),
        late_bound_vars_map: sig_rbv.late_bound_vars_map.clone(),
        opaque_captured_lifetimes: sig_rbv.opaque_captured_lifetimes.clone(),
        early_indices: sig_rbv.early_indices.clone(),
        generic_indices: sig_rbv.generic_indices.clone(),
    };
    let mut visitor = BoundVarContext {
        tcx, prog, owner, file: def.file, module: tcx.item_module(prog, owner), capture_errors: Vec::new(), rbv,
        scopes: vec![Scope::Root { parent: inherited }, Scope::Binder { bound_vars, scope_type: BinderScopeType::Normal, id: BinderId::Item, apit: false }, Scope::Body(owner)],
        paths: Default::default(),
    };
    if let ItemKind::Fn(sig, _, _) = ast.item(def.item).kind {
        let sig = ast.fn_sig(sig);
        for param in ast.list(sig.params) { visitor.visit_pat(param.pat); }
        if let Some(body) = prog.fn_body(def.file, def.item).expect("collected body") { visitor.visit_block(body); }
    }
    visitor.rbv
}

impl BoundVarContext<'_> {
    fn visit_item(&mut self, apits: &[ast::TyId], include_body: bool) {
        let def = self.prog.def(self.owner);
        let ast = &self.prog.files[self.file as usize].ast;
        let generics = owner_generics(self.prog, self.owner);
        self.visit_generics(&generics);
        self.scopes.push(Scope::TraitRefBoundary);
        for &ty in apits {
            if let ast::Ty::ImplTrait(bounds) = *ast.ty(ty) {
                self.push_binder(BinderId::ArgumentImplTrait(ty.0), Vec::new(), BinderScopeType::Normal, true);
                self.visit_bounds(bounds);
                self.scopes.pop();
            }
        }
        self.scopes.pop();
        match ast.item(def.item).kind {
            ItemKind::Fn(sig, _, _) => {
                let sig = ast.fn_sig(sig);
                self.scopes.push(Scope::ObjectLifetimeDefault(Some(ResolvedArg::StaticLifetime)));
                match sig.self_param.get() {
                    Some(ast::SelfParam::Ref(name, _)) => self.visit_lifetime(name.get().map_or(LifetimeKey::SelfReference, |lt| LifetimeKey::Named(lt.lo, lt.hi)), ast.item(def.item).lo),
                    Some(ast::SelfParam::Typed(_, ty)) => self.visit_ty(ty),
                    _ => {}
                }
                for param in ast.list(sig.params) { self.visit_ty(param.ty); }
                // (ast_lowering of a foreign fn ignores `async`, rejected by ast validation: no opaque)
                if let Some(opaque) = sig.asyncness.then(|| self.prog.node_def_in_owner(None, self.file, relax_front::def_collector::NodeId::AsyncReturn(def.item))).flatten() {
                    self.visit_opaque_ty(opaque, Default::default(), sig.ret.get());
                } else if let Some(ty) = sig.ret.get() { self.visit_ty(ty); }
                self.scopes.pop();
                // (a lazily parsed body's signature: extend_bound_vars_with_fn_body walks the body)
                if let Some(body) = include_body.then(|| self.prog.fn_body(self.file, def.item).expect("collected body")).flatten() {
                    self.scopes.push(Scope::Body(self.owner));
                    for param in ast.list(sig.params) { self.visit_pat(param.pat); }
                    self.visit_block(body);
                    self.scopes.pop();
                }
            }
            ItemKind::Struct(r) => self.visit_variant_data(ast.row(r).data),
            ItemKind::Union(r) => self.visit_fields(ast.row(r).fields),
            ItemKind::Enum(r) => for variant in ast.list(ast.row(r).variants) {
                self.visit_variant_data(variant.data);
                if let Some(expr) = variant.disc.get() { self.visit_anon_const(expr); }
            },
            ItemKind::TypeAlias(r) => {
                let ast::TypeAliasItem { bounds, ty, .. } = *ast.row(r);
                self.visit_bounds(bounds);
                if let Some(ty) = ty.get() { self.visit_ty(ty); }
            }
            ItemKind::Trait(r) => self.visit_bounds(ast.row(r).supers),
            ItemKind::TraitAlias(r) => self.visit_bounds(ast.row(r).bounds),
            ItemKind::Impl(r) => {
                let ast::ImplItem { trait_, self_ty, .. } = *ast.row(r);
                if let Some(path) = trait_.get() { self.visit_path(&path, false); }
                self.visit_ty(self_ty);
            }
            // (an initializer is never lazily parsed: read from the item, not as a demanded body)
            ItemKind::Const(ty, value) => {
                if let Some(ty) = ty.get() { self.visit_ty(ty); }
                if let Some(expr) = value.get() {
                    self.scopes.push(Scope::Body(self.owner)); self.visit_expr(expr); self.scopes.pop();
                }
            }
            ItemKind::Static(_, ty, value) => {
                self.visit_ty(ty);
                if let Some(expr) = value.get() {
                    self.scopes.push(Scope::Body(self.owner)); self.visit_expr(expr); self.scopes.pop();
                }
            }
            _ => {}
        }
    }

    fn visit_generics(&mut self, generics: &ast::Generics) {
        let ast = &self.prog.files[self.file as usize].ast;
        self.scopes.push(Scope::TraitRefBoundary);
        for (i, param) in ast.list(generics.params).iter().enumerate() {
            match param.kind {
                GenericParamKind::Lifetime(bounds) => {
                    if !bounds.is_empty() { self.named_lifetime(param.name); }
                    for &lt in ast.list(bounds) { self.named_lifetime(lt); }
                }
                GenericParamKind::Type(bounds, default) => {
                    self.push_binder(BinderId::GenericBound(generics.params.lo + i as u32), Vec::new(), BinderScopeType::Normal, false);
                    self.visit_bounds(bounds);
                    self.scopes.pop();
                    if let Some(ty) = default.get() { self.visit_ty(ty); }
                }
                GenericParamKind::Const(ty, default) => {
                    self.visit_ty(ty);
                    if let Some(expr) = default.get() { self.visit_anon_const(expr); }
                }
            }
        }
        for (i, pred) in ast.list(generics.where_).iter().enumerate() {
            match *pred {
                ast::WherePred::Lifetime(lt, bounds) => { self.named_lifetime(lt); for &lt in ast.list(bounds) { self.named_lifetime(lt); } }
                ast::WherePred::Bound { ty, bounds, .. } => {
                    self.push_binder(BinderId::Where(generics.where_.lo + i as u32), Vec::new(), BinderScopeType::Normal, false);
                    self.visit_ty(ty);
                    self.visit_bounds(bounds);
                    self.scopes.pop();
                }
            }
        }
        self.scopes.pop();
    }

    fn visit_bounds(&mut self, bounds: ast::List<ast::Bound>) {
        let ast = &self.prog.files[self.file as usize].ast;
        for bound in ast.list(bounds) {
            match *bound {
                ast::Bound::Lifetime(name) => self.named_lifetime(name),
                ast::Bound::Trait { path, hrtb, .. } => {
                    let (binders, scope_type) = self.poly_trait_ref_binder_info();
                    self.push_binder(BinderId::Trait(path.segs.lo), binders, scope_type, false);
                    for param in ast.list(hrtb) {
                        if !matches!(param.kind, GenericParamKind::Lifetime(_)) {
                            self.tcx.dcx.report_unowned(self.cause(param.name.lo), "non-lifetime binders are unstable".into());
                        }
                    }
                    self.visit_path(&path, false);
                    self.scopes.pop();
                }
                ast::Bound::Use(args) => {
                    if let Some(GenericArgsKind::Angle(arguments)) = ast.gargs_kind(args) {
                        for arg in ast.list(arguments) {
                            match arg.kind() {
                                GenericArgKind::Lifetime(lt) => {
                                    match self.rbv.names.uses[&LifetimeKey::Named(lt.lo, lt.hi)] {
                                        LifetimeRes::Param(_) => self.named_lifetime(lt),
                                        LifetimeRes::Error => {},
                                        _ => self.tcx.dcx.report_unowned(self.cause(lt.lo), "precise capture must name a lifetime parameter".into()),
                                    }
                                }
                                GenericArgKind::Type(ty) => self.visit_precise_capturing_param(ty),
                                _ => self.tcx.dcx.report_unowned(self.cause(0), "precise capture must name a type or const parameter".into()),
                            }
                        }
                    }
                }
            }
        }
    }

    // resolve_bound_vars.rs:678-704 and 1671-1798. With non-lifetime HRTBs
    // feature-cut, type/const capture names can only resolve to early parameters;
    // the declaration environment supplies that same lexical parameter lookup.
    fn visit_precise_capturing_param(&self, ty: ast::TyId) {
        let ast = &self.prog.files[self.file as usize].ast;
        let ast::Ty::Path(path) = ast.ty(ty) else {
            self.tcx.dcx.report_unowned(self.cause(0), "precise capture must name a type or const parameter".into());
            return;
        };
        let segments = ast.segs(path.segs);
        let Some(segment) = segments.first() else { return; };
        let symbol = self.prog.syms.get(self.prog.files[self.file as usize].seg_text(*segment));
        let parameter = path.no_qself() && segments.len() == 1 && ast.seg_args(*segment).is_none() && symbol.is_some_and(|name| self.tcx.lifetime_path_is_parameter(self.prog, self.owner, name));
        if ast.seg_kind(*segment) == SegKind::SelfType && !parameter {
            self.tcx.dcx.report_unowned(self.cause(ast.seg_name(*segment).lo), "precise capture cannot name the Self alias of an impl".into());
        } else if !parameter {
            self.tcx.dcx.report_unowned(self.cause(ast.seg_name(*segment).lo), "precise capture must name a type or const parameter".into());
        }
    }

    fn visit_ty(&mut self, ty: ast::TyId) {
        let ast = &self.prog.files[self.file as usize].ast;
        match *ast.ty(ty) {
            ast::Ty::Ref(_, name, inner) => {
                let key = name.get().map_or(LifetimeKey::Reference(ty.0), |lt| LifetimeKey::Named(lt.lo, lt.hi));
                self.visit_lifetime(key, name.get().map_or(0, |lt| lt.lo));
                self.scopes.push(Scope::ObjectLifetimeDefault(self.mapped(key)));
                self.visit_ty(inner);
                self.scopes.pop();
            }
            ast::Ty::Ptr(_, inner) | ast::Ty::Slice(inner) | ast::Ty::Paren(inner) => self.visit_ty(inner),
            ast::Ty::Array(inner, length) => { self.visit_ty(inner); self.visit_anon_const(length); }
            ast::Ty::Tuple(types) => for &ty in ast.list(types) { self.visit_ty(ty); },
            ast::Ty::Fn(pointer) => {
                let pointer = ast.fn_ptr(pointer);
                self.push_binder(BinderId::FnPointer(ty.0), Vec::new(), BinderScopeType::Normal, false);
                for param in ast.list(pointer.hrtb) {
                    if !matches!(param.kind, GenericParamKind::Lifetime(_)) { self.tcx.dcx.report_unowned(self.cause(param.name.lo), "late-bound type or const parameter not allowed on function pointers".into()); }
                }
                // resolve_bound_vars.rs:720-749: a fn pointer adds only its binder; the
                // enclosing object lifetime default reaches its inputs and output.
                for &ty in ast.list(pointer.params) { self.visit_ty(ty); }
                if let Some(ty) = pointer.ret.get() { self.visit_ty(ty); }
                self.scopes.pop();
            }
            ast::Ty::Path(path) => {
                let trait_object = self.paths.borrow_mut().path_def(self.tcx, self.prog, self.owner, self.file, self.module, &path).is_some_and(|def| self.prog.def(def).kind == DefKind::Trait);
                if trait_object {
                    self.scopes.push(Scope::TraitRefBoundary);
                    self.push_binder(BinderId::Trait(path.segs.lo), Vec::new(), BinderScopeType::Normal, false);
                }
                self.visit_path(&path, false);
                if trait_object {
                    self.scopes.pop(); self.scopes.pop();
                    self.resolve_object_lifetime_default(LifetimeKey::ObjectDefault(ty.0));
                }
            }
            ast::Ty::DynTrait(bounds, _) => {
                self.scopes.push(Scope::TraitRefBoundary);
                self.visit_bounds(bounds);
                self.scopes.pop();
                if !ast.list(bounds).iter().any(|bound| matches!(bound, ast::Bound::Lifetime(_))) {
                    self.resolve_object_lifetime_default(LifetimeKey::ObjectDefault(ty.0));
                }
            }
            ast::Ty::ImplTrait(bounds) => {
                if let Some(opaque) = self.prog.node_def_in_owner(None, self.file, relax_front::def_collector::NodeId::OpaqueTy(ty)) {
                    self.visit_opaque_ty(opaque, bounds, None);
                }
            }
            _ => {}
        }
    }

    fn visit_variant_data(&mut self, data: VariantData) {
        match data { VariantData::Tuple(fields) | VariantData::Struct(fields) => self.visit_fields(fields), VariantData::Unit => {} }
    }
    fn visit_fields(&mut self, fields: ast::List<ast::FieldDef>) {
        for field in self.prog.files[self.file as usize].ast.list(fields) {
            self.visit_ty(field.ty);
            if let Some(expr) = field.default.get() { self.visit_anon_const(expr); }
        }
    }
    fn visit_anon_const(&mut self, expr: ast::ExprId) {
        self.scopes.push(Scope::LateBoundary { what: "constant", deny_late_regions: true });
        let owner = self.prog.node_def_in_owner(Some(self.owner), self.file, relax_front::def_collector::NodeId::AnonConst(expr)).expect("anonymous constant definition");
        self.scopes.push(Scope::Body(owner));
        self.visit_expr(expr);
        self.scopes.pop(); self.scopes.pop();
    }
}

impl BoundVarContext<'_> {
    fn visit_block(&mut self, block: ast::BlockId) {
        let outer_module = self.module;
        if let Some(&module) = self.prog.block_mods.get(&(self.file, block.0)) { self.module = module; }
        let ast = &self.prog.files[self.file as usize].ast;
        for stmt in ast.list(ast.block(block).stmts()) {
            match *stmt {
                ast::Stmt::Let(r) => {
                    let ast::LetStmt { pat, ty, init, else_, .. } = *ast.row(r);
                    self.visit_pat(pat);
                    if let Some(ty) = ty.get() { self.visit_ty(ty); }
                    if let Some(expr) = init.get() { self.visit_expr(expr); }
                    if let Some(block) = else_.get() { self.visit_block(block); }
                }
                ast::Stmt::Expr(_, expr) => self.visit_expr(expr),
                ast::Stmt::Attrs(r) => self.visit_expr(ast.row(r).expr),
                ast::Stmt::Item(_) | ast::Stmt::Empty => {}
            }
        }
        self.module = outer_module;
    }

    fn visit_pat(&mut self, p: ast::PatId) {
        let ast = &self.prog.files[self.file as usize].ast;
        match *ast.pat(p) {
            ast::Pat::Ident { sub, .. } if let Some(p) = sub.get() => self.visit_pat(p),
            ast::Pat::Ref(_, p) | ast::Pat::Paren(p) | ast::Pat::Box(p) => self.visit_pat(p),
            ast::Pat::Lit(e) => self.visit_expr(e),
            ast::Pat::Range(a, b, _) => { if let Some(e) = a.get() { self.visit_expr(e); } if let Some(e) = b.get() { self.visit_expr(e); } }
            ast::Pat::Path(p) => self.visit_path(&p, true),
            ast::Pat::TupleStruct(r) => {
                let row = ast.row(r);
                self.visit_path(&row.path, true);
                for p in ast.list(row.fields) { self.visit_pat(*p); }
            }
            ast::Pat::Struct(r) => {
                let row = ast.row(r);
                self.visit_path(&row.path, true);
                for f in ast.list(row.fields()) { self.visit_pat(f.pat); }
            }
            ast::Pat::Tuple(ps) | ast::Pat::Slice(ps) | ast::Pat::Or(ps) => for p in ast.list(ps) { self.visit_pat(*p); },
            ast::Pat::Mac(m) => { let m = *ast.row(m); self.visit_mac(m) }
            ast::Pat::Wild | ast::Pat::Rest | ast::Pat::Ident { .. } => {}
        }
    }
    fn visit_expr(&mut self, e: ast::ExprId) {
        match self.prog.files[self.file as usize].ast.expr(e).kind() {
            ast::ExprKind::Repeat(v, n) => { self.visit_expr(v); self.visit_anon_const(n); }
            ast::ExprKind::ConstBlock(b) => {
                let owner = self.prog.node_def_in_owner(Some(self.owner), self.file, relax_front::def_collector::NodeId::InlineConst(e)).expect("inline const definition");
                self.scopes.push(Scope::Body(owner));
                self.visit_block(b);
                self.scopes.pop();
            }
            ast::ExprKind::Closure(row) => {
                let ast::ClosureRow { params, ret, body, .. } = *self.prog.files[self.file as usize].ast.row(row);
                self.push_binder(BinderId::Closure(e.0), Vec::new(), BinderScopeType::Normal, false);
                self.scopes.push(Scope::ObjectLifetimeDefault(Some(ResolvedArg::StaticLifetime)));
                for p in self.prog.files[self.file as usize].ast.list(params) { if let Some(t) = p.ty.get() { self.visit_ty(t); } }
                self.scopes.pop();
                if let Some(t) = ret.get() { self.visit_ty(t); }
                let owner = self.prog.node_def_in_owner(Some(self.owner), self.file, relax_front::def_collector::NodeId::Closure(e)).expect("closure definition");
                self.scopes.push(Scope::Body(owner));
                for p in self.prog.files[self.file as usize].ast.list(params) { self.visit_pat(p.pat); }
                self.visit_expr(body); self.scopes.pop(); self.scopes.pop();
            }
            ast::ExprKind::Async(_, b) => {
                self.push_binder(BinderId::Closure(e.0), Vec::new(), BinderScopeType::Normal, false);
                let owner = self.prog.node_def_in_owner(Some(self.owner), self.file, relax_front::def_collector::NodeId::Closure(e)).expect("closure definition");
                self.scopes.push(Scope::Body(owner));
                self.visit_block(b); self.scopes.pop(); self.scopes.pop();
            }
            ast::ExprKind::Path(p) => self.visit_path(&p, true),
            ast::ExprKind::Unary(_, x) | ast::ExprKind::Field(x, _) | ast::ExprKind::TupleField(x, _) |
            ast::ExprKind::AddrOf(_, _, x) | ast::ExprKind::Try(x) | ast::ExprKind::Await(x) | ast::ExprKind::Paren(x) | ast::ExprKind::Box(x) => self.visit_expr(x),
            ast::ExprKind::Binary(_, a, b) | ast::ExprKind::Assign(a, b) | ast::ExprKind::AssignOp(_, a, b) | ast::ExprKind::Index(a, b) => { self.visit_expr(a); self.visit_expr(b); }
            ast::ExprKind::Call(f, args) => { self.visit_expr(f); for e in self.prog.files[self.file as usize].ast.list(args) { self.visit_expr(*e); } }
            ast::ExprKind::MethodCall(recv, row) => {
                let ast = &self.prog.files[self.file as usize].ast;
                let ast::MethodCallRow { seg, args } = *ast.row(row);
                let turbofish = ast.seg_args(seg);
                self.visit_expr(recv); self.visit_constraint_args(turbofish); for e in ast.list(args) { self.visit_expr(*e); }
            }
            ast::ExprKind::Cast(e, t) => { self.visit_expr(e); self.visit_ty(t); }
            ast::ExprKind::Block(b, _) | ast::ExprKind::Unsafe(b) | ast::ExprKind::TryBlock(b) | ast::ExprKind::Loop(b, _) => self.visit_block(b),
            ast::ExprKind::If(e, b, other) => { self.visit_expr(e); self.visit_block(b); if let Some(e) = other.get() { self.visit_expr(e); } }
            ast::ExprKind::Let(p, e) => { self.visit_pat(p); self.visit_expr(e); }
            ast::ExprKind::Match(e, arms) => {
                self.visit_expr(e); for a in self.prog.files[self.file as usize].ast.list(arms) { self.visit_pat(a.pat); if let Some(e) = a.guard.get() { self.visit_expr(e); } self.visit_expr(a.body); }
            }
            ast::ExprKind::While(row) => { let ast::WhileRow { cond: e, body: b, .. } = *self.prog.files[self.file as usize].ast.row(row); self.visit_expr(e); self.visit_block(b); }
            ast::ExprKind::For(row) => { let ast::ForRow { pat: p, iter: e, body: b, .. } = *self.prog.files[self.file as usize].ast.row(row); self.visit_pat(p); self.visit_expr(e); self.visit_block(b); }
            ast::ExprKind::Break(_, v) | ast::ExprKind::Return(v) | ast::ExprKind::Yield(v) => if let Some(e) = v.get() { self.visit_expr(e); },
            ast::ExprKind::Tuple(es) | ast::ExprKind::Array(es) => for e in self.prog.files[self.file as usize].ast.list(es) { self.visit_expr(*e); },
            ast::ExprKind::Struct(row) => {
                let row = self.prog.files[self.file as usize].ast.row(row);
                let ast::StructRow { path: p, base, .. } = *row;
                let fs = row.fields();
                self.visit_path(&p, true); for f in self.prog.files[self.file as usize].ast.list(fs) { self.visit_expr(f.expr); }
                if let Some(e) = base.get() { self.visit_expr(e); }
            }
            ast::ExprKind::Range(a, b, _) => { if let Some(e) = a.get() { self.visit_expr(e); } if let Some(e) = b.get() { self.visit_expr(e); } }
            ast::ExprKind::Mac(m) => { let m = *self.prog.files[self.file as usize].ast.row(m); self.visit_mac(m) }
            ast::ExprKind::Lit(_) | ast::ExprKind::Continue(_) | ast::ExprKind::Underscore => {}
        }
    }
    fn visit_mac(&mut self, m: ast::MacCall) {
        if m.args == ast::NO_MAC_ARGS { return; }
        let args = *self.prog.files[self.file as usize].ast.mac_arg(m.args);
        for e in self.prog.files[self.file as usize].ast.list(args.exprs) { self.visit_expr(*e); }
        if let Some(p) = args.pat.get() { self.visit_pat(p); } if let Some(e) = args.guard.get() { self.visit_expr(e); }
        if let Some(asm) = args.asm.get() {
            for op in self.prog.files[self.file as usize].ast.list(asm.ops) {
                if let Some(e) = op.input.get() { if op.dir == ast::AsmDir::Const { self.visit_anon_const(e); } else { self.visit_expr(e); } }
                if let Some(e) = op.output.get() { self.visit_expr(e); }
            }
        }
    }
}

impl BoundVarContext<'_> {
    /// HIR's QPath::TypeRelative is a path whose resolution stops at a type (`<T>::A`, `T::A`,
    /// `Self::A`, `S::new`): its unresolved segments' arguments are walked without a scope of
    /// their own (rustc's visit_segment_args only runs for resolved paths), so they see the
    /// enclosing object lifetime default; the resolved prefix's own containers still apply.
    fn resolved_prefix_len(&self, path: &ast::Path) -> usize {
        let ast = &self.prog.files[self.file as usize].ast;
        let segs = ast.segs(path.segs);
        if let Some(qself) = ast.qself(path) { return if qself.trait_path.is_none() { 0 } else { segs.len() }; }
        if segs.len() < 2 || path.global() { return segs.len(); }
        let first = &segs[0];
        let first_is_param = ast.seg_kind(*first) == SegKind::SelfType || (ast.seg_kind(*first) == SegKind::Ident
            && self.prog.syms.get(self.prog.files[self.file as usize].seg_text(*first)).is_some_and(|name| self.tcx.lifetime_path_is_parameter(self.prog, self.owner, name)));
        if first_is_param { return 1; }
        if self.tcx.lifetime_path_def(self.prog, self.owner, self.file, self.module, path).is_some() { return segs.len(); }
        (1..segs.len()).rev().find(|&k| {
            let prefix = ast::Path { segs: path.segs.prefix(k), ..*path };
            self.tcx.lifetime_path_def(self.prog, self.owner, self.file, self.module, &prefix)
                .is_some_and(|def| matches!(self.prog.def(def).kind, DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::TypeAlias))
        }).unwrap_or(segs.len())
    }

    /// `inferred`: an expression or pattern path, whose elided lifetimes lifetime_resolve leaves
    /// unrecorded (inferred).
    fn visit_path(&mut self, path: &ast::Path, inferred: bool) {
        let ast = &self.prog.files[self.file as usize].ast;
        let segs = ast.segs(path.segs);
        // A simple name has no arguments to walk. A type name may still
        // have hidden lifetime arguments recorded by lifetime resolution.
        if let [seg] = segs {
            if path.no_qself() && ast.seg_args(*seg).is_none()
                && !self.rbv.names.uses.contains_key(&LifetimeKey::Path(path.segs.lo, 0)) { return; }
        }
        // The resolved prefix only picks the containers whose bounds give the written arguments'
        // object lifetime defaults: a path without arguments (most body paths) resolves nothing.
        let angle_args = |s: &ast::PathSeg| matches!(ast.gargs_kind(ast.seg_args(*s)), Some(GenericArgsKind::Angle(a)) if !ast.list(a).is_empty());
        let resolved_len = if path.has_qself() || segs.iter().any(angle_args) { self.resolved_prefix_len(path) } else { 0 };
        let resolved = ast::Path { segs: path.segs.prefix(resolved_len), ..*path };
        // rustc visit_qpath, QPath::TypeRelative: the defaults such a path induces would need
        // type-dependent resolution, so inside it the default is indeterminate (E0228 in an item)
        let type_relative = resolved_len < path.segs.len();
        if type_relative { self.scopes.push(Scope::ObjectLifetimeDefault(None)); }
        // an inferred path's segments that elide lifetimes (asked only for a written constraint)
        let mut elided: Option<Vec<(usize, u32)>> = None;
        if let Some(qself) = ast.qself(path) {
            if let Some(trait_path) = qself.trait_path.get() { self.visit_path(&trait_path, inferred); }
        }
        for (i, segment) in segs.iter().enumerate() {
            if let Some(GenericArgsKind::Paren(row)) = ast.gargs_kind(ast.seg_args(*segment)) {
                let crate::ast::ParenArgsRow { inputs, ret: output } = *ast.row(row);
                self.scopes.push(Scope::ObjectLifetimeDefault(Some(ResolvedArg::StaticLifetime)));
                for &ty in ast.list(inputs) { self.visit_ty(ty); }
                if let Some(ty) = &output.get() { self.visit_ty(*ty); }
                self.scopes.pop();
                continue;
            }
            let segment_id = path.segs.lo + i as u32;
            let arguments = match ast.gargs_kind(ast.seg_args(*segment)) { Some(GenericArgsKind::Angle(arguments)) => ast.list(arguments), _ => &[] };
            let mut has_lifetimes = false;
            for argument in arguments {
                if let GenericArgKind::Lifetime(name) = argument.kind() {
                    self.named_lifetime(name);
                    has_lifetimes = true;
                }
            }
            let mut j = 0;
            while self.rbv.names.uses.contains_key(&LifetimeKey::Path(segment_id, j)) {
                let key = LifetimeKey::Path(segment_id, j);
                self.visit_lifetime(key, ast.seg_name(*segment).lo);
                has_lifetimes = true;
                j += 1;
            }
            let prefix = ast::Path { segs: path.segs.prefix(i + 1), ..*path };
            let container = if !arguments.is_empty() && i < resolved_len { self.eligible_container(&resolved, i) } else { None };
            let defaults = container.map(|def| self.compute_object_lifetime_defaults(def, &prefix)).unwrap_or_default();
            let mut index = usize::from(container.is_some_and(|def| self.prog.def(def).kind == DefKind::Trait));
            for argument in arguments {
                match argument.kind() {
                    GenericArgKind::Lifetime(_) => {}
                    GenericArgKind::Type(ty) => {
                        if let Some(default) = defaults.get(index) {
                            self.scopes.push(Scope::ObjectLifetimeDefault(*default));
                            self.visit_ty(ty);
                            self.scopes.pop();
                        } else { self.visit_ty(ty); }
                        index += 1;
                    }
                    GenericArgKind::Const(expr) => { self.visit_anon_const(expr); index += 1; }
                    GenericArgKind::Binding(..) | GenericArgKind::Constraint(..) => {}
                }
            }
            for argument in arguments {
                let (name, own_args, ty, bounds) = match argument.kind() {
                    GenericArgKind::Binding(row) => {
                        let crate::ast::GenericBindingRow { name, args, ty } = *ast.row(row);
                        (name, args, Some(ty), None)
                    }
                    GenericArgKind::Constraint(row) => {
                        let crate::ast::GenericConstraintRow { name, args, bounds } = *ast.row(row);
                        (name, args, None, Some(bounds))
                    }
                    _ => continue,
                };
                let own_has_lifetimes = matches!(ast.gargs_kind(own_args), Some(GenericArgsKind::Angle(args)) if ast.list(args).iter().any(|a| matches!(a.kind(), GenericArgKind::Lifetime(_))));
                // (rustc's segment arguments hold the elided lifetimes of an inferred path too)
                let has_lifetimes = has_lifetimes || inferred && elided
                    .get_or_insert_with(|| {
                        let mut segments = Vec::new();
                        super::lifetime_resolve::elided_path_lifetimes(self.tcx, self.prog, self.owner, self.file, self.module, path, &mut self.paths.borrow_mut(), &mut segments);
                        segments
                    })
                    .iter().any(|&(s, _)| s == i);
                self.scopes.push(Scope::ObjectLifetimeDefault(if has_lifetimes || own_has_lifetimes { None } else { Some(ResolvedArg::StaticLifetime) }));
                let supertrait_vars = container.map(|def| self.supertrait_hrtb_vars(def, name)).unwrap_or_default();
                self.scopes.push(Scope::Supertrait(supertrait_vars));
                self.visit_constraint_args(own_args);
                if let Some(ty) = ty { self.visit_ty(ty); }
                if let Some(bounds) = bounds { self.visit_bounds(bounds); }
                self.scopes.pop(); self.scopes.pop();
            }
        }
        if let Some(qself) = ast.qself(path) {
            let default = if let Some(trait_path) = qself.trait_path.get() {
                let td = self.tcx.resolve_type_path_def(self.prog, self.file, self.module, &trait_path);
                td.and_then(|td| self.compute_object_lifetime_defaults(td, &trait_path).first().copied()).flatten()
            } else { None };
            self.scopes.push(Scope::ObjectLifetimeDefault(default));
            self.visit_ty(qself.ty);
            self.scopes.pop();
        }
        if type_relative { self.scopes.pop(); }
    }

    /// resolve_bound_vars.rs:2000-2094: only the resolved declaration's
    /// eligible segments supply object defaults. Variant parameters belong to
    /// their enum even when written on the variant segment.
    fn eligible_container(&self, path: &ast::Path, segment: usize) -> Option<DefId> {
        let def = self.paths.borrow_mut().path_def(self.tcx, self.prog, self.owner, self.file, self.module, path)?;
        let reverse = path.segs.len() - segment - 1;
        match self.prog.def(def).kind {
            DefKind::AssocTy => match reverse {
                0 => Some(def),
                1 => Some(self.prog.def(def).parent),
                _ => None,
            },
            DefKind::Variant => match reverse {
                0 | 1 => Some(self.prog.def(def).parent),
                _ => None,
            },
            DefKind::Enum | DefKind::Struct | DefKind::Trait | DefKind::TypeAlias | DefKind::Union if reverse == 0 => Some(def),
            _ => None,
        }
    }

    fn visit_constraint_args(&mut self, args: ast::GenericArgsId) {
        let ast = &self.prog.files[self.file as usize].ast;
        if let Some(GenericArgsKind::Angle(arguments)) = ast.gargs_kind(args) {
            for argument in ast.list(arguments) {
                match argument.kind() {
                    GenericArgKind::Lifetime(name) => self.named_lifetime(name),
                    GenericArgKind::Type(ty) => self.visit_ty(ty),
                    GenericArgKind::Const(expr) => self.visit_anon_const(expr),
                    GenericArgKind::Binding(row) => {
                        let crate::ast::GenericBindingRow { args, ty, .. } = *ast.row(row);
                        self.visit_constraint_args(args);
                        self.visit_ty(ty);
                    }
                    GenericArgKind::Constraint(row) => {
                        let crate::ast::GenericConstraintRow { args, bounds, .. } = *ast.row(row);
                        self.visit_constraint_args(args);
                        self.visit_bounds(bounds);
                    }
                }
            }
        }
    }

    /// resolve_bound_vars.rs:1181-1234,2094-2190: defaults are declaration
    /// bounds, not trait selection. Multiple different lifetime bounds remain
    /// indeterminate; an empty set is static outside a body and inferred in one.
    fn compute_object_lifetime_defaults(&self, container: DefId, path: &ast::Path) -> Vec<Option<ResolvedArg>> {
        let def = self.prog.def(container);
        let file = &self.prog.files[def.file as usize];
        let generics = owner_generics(self.prog, container);
        let in_body = self.scopes.iter().any(|scope| matches!(scope, Scope::Body(_)));
        let mut parameters = Vec::new();
        if def.kind == DefKind::Trait {
            let bounds = match file.ast.as_trait(&file.ast.item(def.item).kind) { Some(t) => t.supers, None => Default::default() };
            parameters.push(("Self", bounds));
        }
        for param in file.ast.list(generics.params) {
            match param.kind {
                GenericParamKind::Type(bounds, _) => parameters.push((file.text(param.name), bounds)),
                GenericParamKind::Const(..) => parameters.push(("", Default::default())),
                _ => {}
            }
        }
        let names = self.tcx.resolve_lifetime_names(self.prog, container);
        let mut result = Vec::new();
        for (name, bounds) in parameters {
            let mut lifetimes = Vec::new();
            let mut add = |bounds| {
                for bound in file.ast.list(bounds) {
                    if let ast::Bound::Lifetime(lt) = bound {
                        let res = names.uses[&LifetimeKey::Named(lt.lo, lt.hi)];
                        if !lifetimes.contains(&res) { lifetimes.push(res); }
                    }
                }
            };
            add(bounds);
            for pred in file.ast.list(generics.where_) {
                if let ast::WherePred::Bound { hrtb, ty, bounds } = *pred {
                    if !hrtb.is_empty() { continue; }
                    if let ast::Ty::Path(path) = file.ast.ty(ty) {
                        if path.no_qself() && path.segs.len() == 1 && file.seg_text(file.ast.segs(path.segs)[0]) == name { add(bounds); }
                    }
                }
            }
            let default = match lifetimes.as_slice() {
                [] => if in_body { None } else { Some(ResolvedArg::StaticLifetime) },
                [LifetimeRes::Static] => Some(ResolvedArg::StaticLifetime),
                [LifetimeRes::Param(id)] => self.object_lifetime_argument(container, *id, path),
                _ => None,
            };
            result.push(default);
        }
        result
    }

    // resolve_bound_vars.rs:2136-2169: a parameter belonging to an ancestor
    // declaration uses the matching earlier segment's argument list.
    fn object_lifetime_argument(&self, mut container: DefId, id: LifetimeId, path: &ast::Path) -> Option<ResolvedArg> {
        let mut reverse_segment = 0;
        loop {
            let names = self.tcx.resolve_lifetime_names(self.prog, container);
            let generics = owner_generics(self.prog, container);
            let def = self.prog.def(container);
            let file = &self.prog.files[def.file as usize];
            let mut lifetime_index = 0;
            for param in file.ast.list(generics.params) {
                if !matches!(param.kind, GenericParamKind::Lifetime(_)) { continue; }
                if names.uses.get(&LifetimeKey::Named(param.name.lo, param.name.hi)) == Some(&LifetimeRes::Param(id)) {
                    let ast = &self.prog.files[self.file as usize].ast;
                    let (segments, reverse_index) = if reverse_segment < path.segs.len() {
                        (path.segs, reverse_segment)
                    } else {
                        (ast.qself(path)?.trait_path.get()?.segs, reverse_segment - path.segs.len())
                    };
                    let index = segments.len().checked_sub(reverse_index + 1)?;
                    let segment = ast.segs(segments)[index];
                    if let Some(GenericArgsKind::Angle(args)) = ast.gargs_kind(ast.seg_args(segment)) {
                        let mut ordinal = 0;
                        for arg in ast.list(args) {
                            if let GenericArgKind::Lifetime(lt) = arg.kind() {
                                if ordinal == lifetime_index { return self.mapped(LifetimeKey::Named(lt.lo, lt.hi)); }
                                ordinal += 1;
                            }
                        }
                    }
                    return self.mapped(LifetimeKey::Path(segments.lo + index as u32, lifetime_index));
                }
                lifetime_index += 1;
            }
            if !matches!(def.kind, DefKind::AssocTy | DefKind::AssocFn | DefKind::AssocConst) { return None; }
            container = def.parent;
            reverse_segment += 1;
        }
    }

    /// resolve_bound_vars.rs:2204-2260. The explicit-supertrait traversal retains
    /// each predicate's named binder inputs from the immutable owner table.
    fn supertrait_hrtb_vars(&self, container: DefId, name: ast::Ident) -> Vec<BoundVariableKind> {
        let symbol = self.prog.syms.get(self.prog.files[self.file as usize].text(name));
        let Some(symbol) = symbol else { return Vec::new(); };
        let mut stack = vec![(container, Vec::new())];
        let mut visited = crate::fxhash::HashSet::default();
        while let Some((def, vars)) = stack.pop() {
            let d = self.prog.def(def);
            if !matches!(d.kind, DefKind::Trait | DefKind::Impl) { break; }
            if d.kind == DefKind::Trait {
                for &item in &self.prog.traits[d.sub as usize] {
                    let item = self.prog.def(item);
                    if item.kind == DefKind::AssocTy && item.name == symbol { return vars; }
                }
            }
            for predicate in self.tcx.explicit_supertraits_containing_assoc_item(self.prog, def, symbol) {
                if let crate::next_solver::PredicateKind::Clause(crate::next_solver::ClauseKind::Trait(clause)) = predicate.kind {
                    let super_def = clause.trait_ref.def_id;
                    if visited.insert(super_def) {
                        let mut next = vars.clone();
                        next.extend(self.tcx.tys.list(predicate.bound_vars).iter().map(|v| v.unpack()));
                        stack.push((super_def, next));
                    }
                }
            }
        }
        Vec::new()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    fn source(text: &str, edition: u16) -> (Program, Tcx) {
        let path = std::env::temp_dir().join(format!("relax-r32-lifetimes-{}-{}.rs", std::process::id(), crate::conc::thread_id()));
        std::fs::write(&path, text).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("probe", path.to_str().unwrap(), edition, cfg, vec![]).unwrap();
        let mut tcx = Tcx::new(); tcx.collect(&prog);  tcx.publish_collected();
        std::fs::remove_file(path).unwrap();
        (prog, tcx)
    }
    /// Threads share one trivial answer per index set, also after `drop_trivial`; an answer still
    /// held outlives the drop.
    #[test]
    fn trivial_answers_are_shared_across_threads() {
        fn answer(index: u32) -> std::sync::Arc<ResolveBoundVars> {
            let made = ResolveBoundVars {
                names: Default::default(), named_variable_map: Default::default(),
                late_bound_vars_map: [(BinderId::Item, Vec::new())].into_iter().collect(),
                opaque_captured_lifetimes: Default::default(), early_indices: Default::default(),
                generic_indices: GenericIndices { types_consts: vec![index], ..Default::default() },
            };
            assert!(made.is_trivial());
            made.share()
        }
        // (index sets no real item has: other tests share these statics)
        let (a, b) = (u32::MAX, u32::MAX - 1);
        let on_threads = || {
            let threads: Vec<_> = (0..4).map(|_| std::thread::spawn(move || {
                let (first, other) = (answer(a), answer(b));
                assert!(std::sync::Arc::ptr_eq(&first, &answer(a)) && !std::sync::Arc::ptr_eq(&first, &other));
                first
            })).collect();
            let got: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert!(got.iter().all(|one| std::sync::Arc::ptr_eq(one, &got[0])));
            got[0].clone()
        };
        let old = on_threads();
        drop_trivial();
        // new threads have seen nothing: they make and share a new answer
        let new = on_threads();
        assert!(!std::sync::Arc::ptr_eq(&old, &new));
        assert_eq!((&old.generic_indices, old.is_trivial()), (&new.generic_indices, true));
    }
    pub(crate) fn named(prog: &Program, name: &str) -> DefId {
        (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name).unwrap()
    }
    /// `text` (no `#![no_std]`: it is a module) as a lazily parsed file of a `no_std` crate: its fn
    /// bodies are skipped at load (`Program::fn_is_lazy`) and open on their first reader. Also the
    /// lazily parsed file's index.
    pub(crate) fn lazy_source(text: &str) -> (Program, Tcx, u32) {
        lazy_source_in(crate::Session::default(), text)
    }
    fn lazy_source_in(session: crate::Session, text: &str) -> (Program, Tcx, u32) {
        let dir = std::env::temp_dir().join(format!("relax-r2-lazy-{}-{}", std::process::id(), crate::conc::thread_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("lib.rs");
        std::fs::write(&root, "#![no_std]\n").unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(session));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        let krate = prog.load_crate("probe", root.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        assert!(!prog.has_lazy_files, "an eager load has no lazily parsed file");
        let path = dir.join("lazy.rs");
        let path = path.to_str().unwrap();
        let parse = |prog: &Program| {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("probe", path, "probe", &cfg));
            let scope = relax_front::macros::MacroScope::new(prog.macros.clone());
            let (pf, _) = crate::parser::parse_owned_ctx(&prog.session, text.as_bytes().to_vec(), None, 2021, Some(scope), "probe", Some(ctx), true).unwrap();
            assert!(pf.lazy.is_some() && pf.part.get().is_none());
            pf
        };
        let module = prog.crates[krate as usize].root_mod;
        let file = prog.add_generated_file(path, parse(&prog), krate, module).unwrap();
        assert!(prog.has_lazy_files);
        prog.resolve_imports();
        // (collecting a generated file without its preload scan parsed its bodies' part: a fresh
        // parse of the same text, as a boot from a collected image has, before any reader)
        let mut fresh = parse(&prog);
        fresh.bind_sources(path, &prog.sources).unwrap();
        prog.files[file as usize] = std::sync::Arc::new(fresh);
        assert_eq!(prog.opened_body_defs().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
        let mut tcx = Tcx::new(); tcx.collect(&prog); tcx.publish_collected();
        (prog, tcx, file)
    }
    /// Whether lazily parsed file `file` has had a body opened (parsing any parses its part).
    fn opened(prog: &Program, file: u32) -> bool {
        prog.files[file as usize].part.get().is_some() || prog.opened_body_defs().count() != 0
    }
    /// The bound variables of `owner` as an id-free shape: the item's early- and late-bound
    /// lifetimes, its generic indices, and each opaque's captures (by opaque name).
    fn shape(prog: &Program, rbv: &ResolveBoundVars) -> (usize, usize, GenericIndices, Vec<(String, usize)>) {
        let late = rbv.late_bound_vars_map.get(&BinderId::Item).map_or(0, |v| v.len());
        let mut opaques: Vec<(String, usize)> = rbv.opaque_captured_lifetimes.iter().map(|(&d, caps)| (prog.def_path(d), caps.len())).collect();
        opaques.sort();
        (rbv.early_indices.len(), late, rbv.generic_indices.clone(), opaques)
    }
    fn sig_text(prog: &Program, tcx: &Tcx, d: DefId) -> String {
        let sig = tcx.fn_sig(prog, d).expect("a fn signature");
        let params: Vec<String> = tcx.tys.list(sig.params).iter().map(|&t| crate::typeck::ty_to_string(false, prog, tcx, t)).collect();
        format!("({}) -> {} [{} bound, {} generics]", params.join(", "), crate::typeck::ty_to_string(false, prog, tcx, sig.ret), sig.bound_regions, sig.n_generics)
    }

    /// Slice R2 (W2.3b-3) leaks 1-4: a lazily parsed fn's signature, parameter environment,
    /// bound variables, lifetime names and opaque generics, and whether a trait method has a
    /// default body, are all answered without opening its body, and equal an eager program's.
    #[test]
    fn lazy_fn_sig_and_solver_do_not_open_lazy_body() {
        let text = "pub trait Tr { fn m(&self) -> u32 { let _c = |x: u32| x; 1 } }\n\
            impl<T> Tr for T {}\n\
            pub struct S;\n\
            pub fn rpit<'a, T: Tr>(x: &'a T) -> impl Tr + 'a { let _c = |r: &u32| *r; x }\n\
            pub trait Tr2<'x> {}\n\
            pub fn elided(x: &S, y: u32) -> &S { let _o: &dyn for<'b> Tr2<'b>; let _ = y; x }\n";
        let (prog, tcx, file) = lazy_source(text);
        let (eager, etcx) = source(&format!("#![no_std]\n{text}"), 2021);
        let fns = ["m", "rpit", "elided"];
        for name in fns {
            let (d, e) = (named(&prog, name), named(&eager, name));
            assert!(prog.fn_is_lazy(d) && !eager.fn_is_lazy(e), "`{name}` is lazily parsed only in the lazy program");
            assert_eq!(sig_text(&prog, &tcx, d), sig_text(&eager, &etcx, e), "`{name}`'s signature");
            tcx.param_env(&prog, d);
            assert_eq!(shape(&prog, &tcx.resolve_bound_vars(&prog, d)), shape(&eager, &etcx.resolve_bound_vars(&eager, e)), "`{name}`'s bound variables");
            let (names, enames) = (tcx.resolve_lifetime_names(&prog, d), etcx.resolve_lifetime_names(&eager, e));
            assert_eq!(names.binders.get(&BinderId::Item).map(Vec::len), enames.binders.get(&BinderId::Item).map(Vec::len), "`{name}`'s own lifetimes");
            assert!(names.binders.keys().all(|b| !matches!(b, BinderId::Closure(_) | BinderId::Trait(_))), "`{name}`'s signature pass has no body binder");
        }
        let m = named(&prog, "m");
        assert!(tcx.associated_item_has_value(&prog, m), "the default body counts without being opened");
        let opaque = (0..prog.defs.len() as u32).map(DefId).find(|&o| prog.def(o).kind == DefKind::OpaqueTy && prog.def(o).parent == named(&prog, "rpit")).expect("rpit's opaque");
        let eopaque = (0..eager.defs.len() as u32).map(DefId).find(|&o| eager.def(o).kind == DefKind::OpaqueTy && eager.def(o).parent == named(&eager, "rpit")).unwrap();
        let (og, eog) = (tcx.opaque_generics(&prog, opaque), etcx.opaque_generics(&eager, eopaque));
        assert_eq!((og.parent, og.captured_lifetimes.len()), (eog.parent, eog.captured_lifetimes.len()), "the opaque captures `'a` as eagerly");
        assert!(!opened(&prog, file), "no signature or solver query opened a lazily parsed body");
        // the bodies' readers open them: the same typeck as the eager program's
        for name in fns {
            let (body, ebody) = (tcx.typeck(&prog, named(&prog, name)), etcx.typeck(&eager, named(&eager, name)));
            assert!(body.errors.is_empty() && ebody.errors.is_empty(), "`{name}`: {:?} / {:?}", body.errors, ebody.errors);
        }
        assert!(opened(&prog, file));
        assert_eq!(tcx.dcx.err_count(), 0);
    }

    /// The body's lifetime declarations follow the signature's and the opaque captures the
    /// signature's bound-variable pass appended: every id is its own index, none is reused.
    #[test]
    fn lazy_fn_rpit_opaque_and_body_closure_no_lifetime_id_collision() {
        // (a body holding `fn` stays eager, body_outline's "item inside": the body's binders are
        // a closure's and a higher-ranked trait object's)
        let text = "pub trait Tr {}\nimpl<T> Tr for T {}\npub trait Tr2<'x> {}\n\
            pub fn f<'a>(x: &'a u32) -> impl Tr + 'a { let _c = |r: &u32| -> &u32 { r }; let _o: &dyn for<'b> Tr2<'b>; x }\n";
        let (prog, tcx, file) = lazy_source(text);
        let (eager, etcx) = source(&format!("#![no_std]\n{text}"), 2021);
        let (f, ef) = (named(&prog, "f"), named(&eager, "f"));
        assert!(prog.fn_is_lazy(f));
        let sig = tcx.resolve_bound_vars(&prog, f);
        assert!(!opened(&prog, file));
        let opaque_ids: Vec<LifetimeId> = sig.opaque_captured_lifetimes.values().flatten().map(|&(_, id)| id).collect();
        assert!(!opaque_ids.is_empty(), "the opaque captures `'a`");
        let body = tcx.resolve_bound_vars_with_body(&prog, f);
        assert!(opened(&prog, file));
        let decls = &body.names.declarations;
        for (i, d) in decls.iter().enumerate() { assert_eq!((d.id.owner, d.id.local), (f, i as u32), "declaration {i} is its own index"); }
        assert_eq!(&decls[..sig.names.declarations.len()].iter().map(|d| d.id).collect::<Vec<_>>(), &sig.names.declarations.iter().map(|d| d.id).collect::<Vec<_>>(), "the signature's declarations come first, unchanged");
        assert!(decls[sig.names.declarations.len()..].iter().all(|d| matches!(d.binder, BinderId::Closure(_) | BinderId::Trait(_))), "the body adds its binders' lifetimes after the opaque captures");
        assert!(decls.iter().any(|d| matches!(d.binder, BinderId::Closure(_))) && decls.iter().any(|d| matches!(d.binder, BinderId::Trait(_))));
        assert_eq!(body.opaque_captured_lifetimes, sig.opaque_captured_lifetimes);
        assert_eq!(shape(&prog, &body), shape(&eager, &etcx.resolve_bound_vars(&eager, ef)), "the opaque captures and indices are the eager program's");
        // the body pass resolved every use the one-pass walk resolves
        assert_eq!(body.names.uses.len(), etcx.resolve_bound_vars(&eager, ef).names.uses.len());
        assert_eq!(body.named_variable_map.len(), etcx.resolve_bound_vars(&eager, ef).named_variable_map.len());
        let typeck = tcx.typeck(&prog, f);
        assert!(typeck.errors.is_empty(), "{:?}", typeck.errors);
        assert!(std::sync::Arc::ptr_eq(&body, &tcx.resolve_bound_vars_with_body(&prog, f)), "the body's resolution is one query value");
        assert_eq!(tcx.dcx.err_count(), 0);
    }

    /// A lazily parsed body's own constants (an inline `const` block holding a closure's
    /// binder, an array repeat count) see the body's lifetimes and binders: their environment is
    /// the body's. (A repeat count's block with a `let` does not evaluate without `core`, eager
    /// or lazy: the count here is a literal.)
    #[test]
    fn lazy_fn_body_local_inline_const_eval_sees_body_lifetimes() {
        let text = "pub fn f() -> usize { let n = const { let _g = |x: &u8| *x; 42usize }; let _a = [0u8; 4]; n }\n";
        let (prog, tcx, file) = lazy_source(text);
        let (eager, etcx) = source(&format!("#![no_std]\n{text}"), 2021);
        let f = named(&prog, "f");
        assert!(prog.fn_is_lazy(f) && !opened(&prog, file));
        let body = tcx.typeck(&prog, f);
        let ebody = etcx.typeck(&eager, named(&eager, "f"));
        assert!(body.errors.is_empty() && ebody.errors.is_empty(), "{:?} / {:?}", body.errors, ebody.errors);
        let consts: Vec<DefId> = prog.opened_body_defs().filter(|(_, d)| d.kind == DefKind::AnonConst).map(|(d, _)| d).collect();
        assert_eq!(consts.len(), 2, "the inline const and the repeat count are body-local");
        let with_body = tcx.resolve_bound_vars_with_body(&prog, f);
        assert!(with_body.names.declarations.iter().any(|d| matches!(d.binder, BinderId::Closure(_))), "the inline constant's closure binder");
        for d in consts {
            assert!(d.is_body_local());
            let env = tcx.item_env(&prog, d);
            assert_eq!(env.regions.next_param, tcx.bound_region_env_for_body(&prog, f).next_param);
            let _ = crate::const_eval::fold_without_execution(&tcx, &prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), d);
        }
        assert_eq!(tcx.dcx.err_count(), 0);
    }

    /// P1-3: a body-only edit of a lazily parsed fn drops its body-local definitions' declaration
    /// rows (the reopened body's definitions take the same ids) and leaves other owners'; the
    /// edited owner's bound variables are made again from the new text.
    #[test]
    fn lazy_body_edit_clears_body_decl_rows_and_recomputes_body_bound_vars() {
        let text = "pub fn f(x: &u32) -> u32 { let _c = |r: &u32| *r; *x }\npub fn g() -> u32 { let _k = || 2u32; 2 }\n";
        let (mut prog, mut tcx, old) = lazy_source(text);
        let (f, g) = (named(&prog, "f"), named(&prog, "g"));
        for d in [f, g] { assert!(tcx.typeck(&prog, d).errors.is_empty()); }
        let closures: Vec<DefId> = prog.opened_body_defs().filter(|(_, d)| d.kind == DefKind::Closure).map(|(d, _)| d).collect();
        assert_eq!(closures.len(), 2);
        for &c in &closures { tcx.declarations.touch_body_decl(&prog, c); }
        assert_eq!(tcx.declarations.body_decl_owners(), vec![f, g]);
        let before = tcx.resolve_bound_vars_with_body(&prog, f);
        let closure_decls = |rbv: &ResolveBoundVars| rbv.names.declarations.iter().filter(|d| matches!(d.binder, BinderId::Closure(_))).count();
        assert_eq!(closure_decls(&before), 1);
        // f's closure takes a second reference: a lifetime more in its binder
        let edited = text.replace("let _c = |r: &u32| *r;", "let _c = |r: &u32, s: &u32| *r + *s;");
        let version = prog.parse_version(old, "lazy.rs", edited.into_bytes()).unwrap();
        let pairs: Vec<_> = (0..version.pf.ast.items.len() as u32).map(|i| (i, i)).collect();
        let new = prog.commit_body_version(version, &pairs).unwrap();
        prog.lower_body_declarations(&[f], &[new]);
        tcx.clear_body_owner_declarations(&[f]);
        tcx.publish_file_bodies(&[old, new]);
        assert_eq!(tcx.declarations.body_decl_owners(), vec![g], "the edited owner's rows went, another's stayed");
        let after = tcx.resolve_bound_vars_with_body(&prog, f);
        assert!(!std::sync::Arc::ptr_eq(&before, &after), "the body's bound variables are made again");
        assert_eq!(closure_decls(&after), 2, "from the new body");
        let body = tcx.typeck(&prog, f);
        assert!(body.errors.is_empty(), "{:?}", body.errors);
        assert_eq!(body.file, new);
    }
    /// One name written many times in an owner resolves as each use resolved on its own: a type
    /// with a lifetime parameter elides one per use, a parameter of the owner shadows the item of
    /// its name, and a block's own item of that name is another module's answer. (The body of a
    /// dependency's fn is still walked: skipping one that is not parsed yet would leave the cached
    /// resolution without the body the JIT type-checks later.)
    #[test]
    fn chk3_lifetime_resolve_cached_paths_and_dep_body_skip() {
        let text = "#![no_std] struct MyRef<'a>(&'a u8); struct Plain; enum Opt<T> { None, Some(T) } \
            fn f(a: f64, b: f64, c: Opt<f64>, d: MyRef, e: MyRef, p: Plain, q: Opt<MyRef>, r: Plain) -> f64 { let _x: MyRef = d; let _y: Plain = p; let _z: f64 = b; a } \
            fn g<MyRef>(x: MyRef, y: MyRef, z: Plain) { loop {} } \
            fn h(a: MyRef) { struct MyRef; let _v: MyRef = MyRef; let _w: MyRef = MyRef; } \
            fn k() { let _c = |x: &u8| *x; }";
        let (prog, tcx) = source(text, 2021);
        let path_uses = |name: &str| tcx.resolve_lifetime_names(&prog, named(&prog, name)).uses.keys().filter(|key| matches!(key, LifetimeKey::Path(..))).count();
        let item_params = |name: &str| tcx.resolve_lifetime_names(&prog, named(&prog, name)).binders.get(&BinderId::Item).map_or(0, |ids| ids.len());
        // d, e and q's argument in the signature, `_x` in the body; f64, Opt and Plain elide none
        assert_eq!(path_uses("f"), 4, "every `MyRef` of f elides one lifetime, each use on its own");
        assert_eq!(item_params("f"), 3, "the three in the signature are fresh parameters of f");
        assert_eq!(path_uses("g"), 0, "g's parameter `MyRef` shadows the struct at every use");
        assert_eq!(path_uses("h"), 1, "the block's own `MyRef` has no lifetime; the signature's has one");
        // a fresh resolution with the same parent answers what the query cached
        for name in ["f", "g", "h"] {
            let owner = named(&prog, name);
            let cached = tcx.resolve_lifetime_names(&prog, owner);
            let fresh = crate::tcx::lifetime_resolve::resolve_lifetimes(&tcx, &prog, owner, None);
            assert_eq!(cached.uses, fresh.uses, "{name}");
        }
        for name in ["f", "g", "h", "k"] { tcx.resolve_bound_vars(&prog, named(&prog, name)); }
        // the body is part of the resolution: the closure's `&u8` binds a lifetime of the closure
        let closure_params: usize = tcx.resolve_lifetime_names(&prog, named(&prog, "k")).binders.iter().filter(|(binder, _)| matches!(binder, BinderId::Closure(_))).map(|(_, ids)| ids.len()).sum();
        assert_eq!(closure_params, 1, "k's body is walked");
        assert_eq!(tcx.dcx.err_count(), 0);
    }

    #[test]
    fn round49_file_body_inputs_recompute_siblings_and_preserve_other_files() {
        // Whole-owner query results contain file-relative node ids, so growing
        // f must invalidate g as well (resolve_bound_vars.rs:253-285 @8d1a764).
        let text = "#![no_std] fn f() { let _x = 1u8; } fn g() { let _y = 2u8; }";
        let (mut prog, _) = source(text, 2021);
        let path = std::env::temp_dir().join(format!("relax-r49-other-{}.rs", std::process::id()));
        std::fs::write(&path, "#![no_std] fn h() { let _z = 3u8; }").unwrap();
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("other", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut tcx = Tcx::new(); tcx.collect(&prog);
        let owners = [named(&prog, "f"), named(&prog, "g"), named(&prog, "h")];
        let before = owners.map(|d| tcx.typeck(&prog, d));
        for b in &before { assert!(b.errors.is_empty(), "{:?}", b.errors); }
        let declarations = tcx.queries.read_declarations().unwrap();
        let old = prog.def(owners[0]).file;
        let edited = text.replace("let _x = 1u8;", "let _longer_name = 1u8; let _more = 4u8;");
        let version = prog.parse_version(old, "round49.rs", edited.into_bytes()).unwrap();
        let pairs: Vec<_> = (0..version.pf.ast.items.len() as u32).map(|i| (i, i)).collect();
        let new = prog.commit_body_version(version, &pairs).unwrap();
        prog.lower_body_declarations(&[owners[0]], &[new]);
        tcx.publish_file_bodies(&[old, new]);
        let after = owners.map(|d| tcx.typeck(&prog, d));
        let mut recomputed = 0;
        for i in 0..owners.len() {
            assert!(after[i].errors.is_empty(), "{:?}", after[i].errors);
            if !std::sync::Arc::ptr_eq(&before[i], &after[i]) { recomputed += 1; }
        }
        assert_eq!(recomputed, 2);
        assert_eq!(after[0].file, new);
        assert_eq!(after[1].file, new);
        assert!(std::sync::Arc::ptr_eq(&before[2], &after[2]));
        assert_eq!(tcx.queries.read_declarations().unwrap(), declarations);
        prog.revert_version(old, new, &pairs);
        tcx.publish_file_bodies(&[old, new]);
        for i in 0..2 {
            let restored = tcx.typeck(&prog, owners[i]);
            assert_eq!(restored.file, old);
            assert!(restored.errors.is_empty(), "{:?}", restored.errors);
        }
        assert!(std::sync::Arc::ptr_eq(&before[2], &tcx.typeck(&prog, owners[2])));
        eprintln!("round49 file inputs: 2 edited-file owners recomputed; 1 other-file owner reused; revert correct");
    }

    #[test]
    fn a_body_edit_renews_the_lifetime_names_of_an_owner_without_a_body() {
        // A struct's lifetime names are keyed by its file's nodes too (the anonymous `&` by its
        // type node): an edit of a body before it renumbers them, so they follow the file's
        // version as a fn's do. An app edit was refused with "lifetime resolved before
        // bound-variable collection" for a struct like S: its names stayed the version before
        // the edit's, its bound variables were resolved on the edited one.
        let text = "#![no_std] fn f() { let _x = 1u8; } struct S<'s> { h: &'s (dyn Fn(&u8) + Sync) }";
        let (mut prog, mut tcx) = source(text, 2021);
        let (f, s) = (named(&prog, "f"), named(&prog, "S"));
        let old = prog.def(s).file;
        let before = tcx.resolve_lifetime_names(&prog, s);
        let reference = |names: &LifetimeResolution| names.uses.keys().copied().find(|k| matches!(k, LifetimeKey::Reference(_))).expect("the anonymous reference");
        let edited = text.replace("let _x = 1u8;", "let _x: u8 = 1;");
        let version = prog.parse_version(old, "struct_names.rs", edited.into_bytes()).unwrap();
        let pairs: Vec<_> = (0..version.pf.ast.items.len() as u32).map(|i| (i, i)).collect();
        let new = prog.commit_body_version(version, &pairs).unwrap();
        prog.lower_body_declarations(&[f], &[new]);
        tcx.publish_file_bodies(&[old, new]);
        assert_eq!(prog.def(s).file, new);
        let fresh = crate::tcx::lifetime_resolve::resolve_lifetimes(&tcx, &prog, s, None);
        assert_ne!(reference(&before), reference(&fresh), "the edit renumbers the struct's type nodes");
        let after = tcx.resolve_bound_vars(&prog, s);
        assert_eq!(reference(&after.names), reference(&fresh));
        prog.revert_version(old, new, &pairs);
        tcx.publish_file_bodies(&[old, new]);
        assert_eq!(reference(&tcx.resolve_bound_vars(&prog, s).names), reference(&before));
    }

    #[test]
    fn round46_body_edit_changes_bound_variable_resolution() {
        // rustc_hir_analysis/src/collect/resolve_bound_vars.rs:430-442:
        // owner resolution includes the body, including local type binders.
        let text = "#![no_std] fn f() { let _: fn(&u8); }";
        let (mut prog, mut tcx) = source(text, 2021);
        let owner = named(&prog, "f");
        let old = prog.def(owner).file;
        let before = tcx.resolve_bound_vars(&prog, owner);
        assert!(!before.names.declarations.iter().any(|d| d.name.as_deref() == Some("'fresh")));
        let edited = text.replace("fn(&u8)", "for<'fresh> fn(&'fresh u8)");
        let version = prog.parse_version(old, "round46.rs", edited.into_bytes()).unwrap();
        let pairs: Vec<_> = (0..version.pf.ast.items.len() as u32).map(|i| (i, i)).collect();
        let new = prog.commit_body_version(version, &pairs).unwrap();
        prog.lower_body_declarations(&[owner], &[new]);
        tcx.publish_file_bodies(&[old, new]);
        let after = tcx.resolve_bound_vars(&prog, owner);
        assert!(after.names.declarations.iter().any(|d| d.name.as_deref() == Some("'fresh")),
            "body-only edit reused stale lifetime resolution");
        let fresh = after.names.declarations.iter().find(|d| d.name.as_deref() == Some("'fresh")).unwrap();
        assert!(after.late_bound_vars_map[&fresh.binder].iter().any(|v|
            matches!(v, BoundVariableKind::Region(BoundRegionKind::Named(id)) if *id == fresh.id)));
        prog.revert_version(old, new, &pairs);
        tcx.publish_file_bodies(&[old, new]);
        let restored = tcx.resolve_bound_vars(&prog, owner);
        assert!(!restored.names.declarations.iter().any(|d| d.name.as_deref() == Some("'fresh")));
    }

    #[test]
    fn round32_lifetime_queries_precede_signature_and_invalidate() {
        let (prog, mut tcx) = source("#![no_std] trait Bound<'a> {} fn f<'a: 'a>(x: &'a u8) -> impl Bound<'a> { loop {} }", 2021);
        let owner = named(&prog, "f");
        assert!(tcx.sigs[&owner].get().is_none());
        let opaque = prog.opaque_types_defined_by[&owner][0];
        let before = tcx.resolve_bound_vars(&prog, owner);
        let generics = tcx.opaque_generics(&prog, opaque);
        let bounds = tcx.explicit_item_bounds(&prog, opaque).to_vec();
        let variances = tcx.variances_of(&prog, opaque);
        assert!(tcx.sigs[&owner].get().is_none());
        assert_eq!(generics.captured_lifetimes.len(), 1);
        assert_eq!(variances, vec![crate::types::variance::V::Bi, crate::types::variance::V::Inv]);
        tcx.fn_sig(&prog, owner).unwrap();
        assert_eq!(generics.captured_lifetimes, tcx.opaque_generics(&prog, opaque).captured_lifetimes);
        assert_eq!(bounds, tcx.explicit_item_bounds(&prog, opaque));
        assert_eq!(variances, tcx.variances_of(&prog, opaque));
        assert!(std::sync::Arc::ptr_eq(&before, &tcx.resolve_bound_vars(&prog, owner)));
        tcx.publish_collected();
        let after = tcx.resolve_bound_vars(&prog, owner);
        assert!(!std::sync::Arc::ptr_eq(&before, &after));
        assert_eq!(before.opaque_captured_lifetimes, after.opaque_captured_lifetimes);
        assert_eq!(bounds, tcx.explicit_item_bounds(&prog, opaque));
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_async_and_precise_capture_editions() {
        for edition in [2021, 2024] {
            let (prog, tcx) = source("#![no_std] trait Bound {} #[lang = \"future_trait\"] trait Future { #[lang = \"future_output\"] type Output; } async fn asynchronous(x: &u8) {} fn precise<'a>(x: &'a u8) -> impl Bound + use<> { loop {} } fn implicit<'a>(x: &'a u8) -> impl Bound { loop {} }", edition);
            for (name, count) in [("asynchronous", 1), ("precise", 0), ("implicit", usize::from(edition >= 2024))] {
                let owner = named(&prog, name);
                let opaque = prog.opaque_types_defined_by[&owner][0];
                assert_eq!(tcx.opaque_generics(&prog, opaque).captured_lifetimes.len(), count, "{name} {edition}");
                tcx.explicit_item_bounds(&prog, opaque);
                tcx.fn_sig(&prog, owner).unwrap();
            }
            assert_eq!(tcx.dcx.err_count(), 0);
        }
    }
    #[test]
    fn round32_lifetime_supertrait_binder_order() {
        let (prog, tcx) = source("#![no_std] trait Sup<'a> { type Assoc; } trait Mid: for<'b> Sup<'b> {} trait Sub: Mid {} trait Inner<'a> {} fn f() -> impl Sub<Assoc: for<'c> Inner<'c>> { loop {} }", 2021);
        let owner = named(&prog, "f");
        let table = tcx.resolve_bound_vars(&prog, owner);
        let mut found = false;
        for (binder, vars) in &table.late_bound_vars_map {
            if !matches!(binder, BinderId::Trait(_)) || vars.len() != 2 { continue; }
            let BoundVariableKind::Region(BoundRegionKind::Named(inherited)) = vars[0] else { panic!(); };
            let BoundVariableKind::Region(BoundRegionKind::Named(own)) = vars[1] else { panic!(); };
            assert_eq!(inherited.owner, named(&prog, "Mid"));
            assert_eq!(own.owner, owner);
            found = true;
        }
        assert!(found);
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_qualified_object_default_uses_trait_argument() {
        let (prog, tcx) = source("#![no_std] trait Bound {} trait Tr<'a>: 'a { type Out; } type Alias<'a> = <dyn Bound as Tr<'a>>::Out;", 2021);
        let owner = named(&prog, "Alias");
        let table = tcx.resolve_bound_vars(&prog, owner);
        let mut found = false;
        for (key, arg) in &table.named_variable_map {
            if matches!(key, LifetimeKey::ObjectDefault(_)) {
                assert_eq!(table.region_for_arg(*arg), RegionKind::ReEarlyParam(0));
                found = true;
            }
        }
        assert!(found);
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_qualified_gat_default_uses_parent_argument() {
        let (prog, tcx) = source("#![no_std] trait Bound {} trait Tr<'a> { type Out<T: ?Sized + 'a>; } type Alias<'a, T: Tr<'a>> = <T as Tr<'a>>::Out<dyn Bound>;", 2021);
        let table = tcx.resolve_bound_vars(&prog, named(&prog, "Alias"));
        assert!(table.named_variable_map.iter().any(|(key, arg)| matches!(key, LifetimeKey::ObjectDefault(_)) && table.region_for_arg(*arg) == RegionKind::ReEarlyParam(0)));
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_default_rpitit_environment_has_no_inference_regions() {
        let (prog, tcx) = source("#![no_std] trait Copy {} trait Source<'a> { fn get<'b, T: 'b>(&'b self, x: &'b T) -> impl Copy + use<'a, 'b, Self, T> { x } }", 2021);
        let owner = named(&prog, "get");
        let env = tcx.param_env(&prog, owner);
        struct NoRegionVars;
        impl crate::types::fold::TypeFolder for NoRegionVars {
            fn fold_region(&mut self, tys: &Types, region: RegionId, _: u32) -> RegionId {
                assert!(!matches!(tys.region_kind(region), RegionKind::ReVar(_)), "declaration contains {:?}", tys.region_kind(region));
                region
            }
        }
        for predicate in &*env.clauses { crate::next_solver::fold::fold_predicate(&tcx.tys, predicate, &mut NoRegionVars); }
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_variant_segment_defaults() {
        let (prog, tcx) = source("#![no_std] trait Bound {} enum Enum<'a, T: ?Sized + 'a> { Variant { value: &'a T } } fn f<'a>() { let _ = Enum::Variant::<'a, dyn Bound> { value: loop {} }; let _ = Enum::<'a, dyn Bound>::Variant { value: loop {} }; }", 2021);
        let owner = named(&prog, "f");
        let table = tcx.resolve_bound_vars(&prog, owner);
        let defaults: Vec<_> = table.named_variable_map.iter().filter(|(key, _)| matches!(key, LifetimeKey::ObjectDefault(_))).collect();
        assert_eq!(defaults.len(), 2);
        assert!(defaults.iter().all(|(_, arg)| matches!(arg, ResolvedArg::Free(def, _) if *def == owner)));
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_type_parameter_shadows_nominal_type() {
        let (prog, tcx) = source("#![no_std] struct Shadow<'a>(&'a u8); fn f<Shadow>(x: Shadow) {}", 2021);
        let owner = named(&prog, "f");
        assert_eq!(tcx.fn_sig(&prog, owner).unwrap().bound_regions, 0);
        assert!(tcx.resolve_bound_vars(&prog, owner).names.declarations.is_empty());
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round32_lifetime_associated_const_path_elision_error() {
        let (prog, tcx) = source("#![no_std] struct Wrap<'a>(&'a u8); trait Tr { const VALUE: Wrap; } static STANDALONE: Wrap = loop {};", 2021);
        tcx.resolve_bound_vars(&prog, named(&prog, "VALUE"));
        let table = tcx.resolve_bound_vars(&prog, named(&prog, "STANDALONE"));
        assert!(tcx.dcx.err_count() > 0);
        assert!(table.named_variable_map.values().any(|r| *r == ResolvedArg::StaticLifetime));
        tcx.dcx.flush_delayed();
    }
    #[test]
    fn round32_lifetime_identity_and_elision() {
        let (prog, tcx) = source("#![no_std] fn named<'a>(x: &'a u8) -> &'a u8 { x } fn anonymous(x: &u8) -> &u8 { x }", 2021);
        for name in ["named", "anonymous"] {
            let owner = named(&prog, name);
            let table = resolve_bound_vars(&tcx, &prog, owner, None);
            assert_eq!(table.late_bound_vars_map[&BinderId::Item].len(), 1);
            assert!(table.generic_indices.lifetimes.is_empty());
            let BoundVariableKind::Region(BoundRegionKind::Named(id)) = table.late_bound_vars_map[&BinderId::Item][0] else { panic!("named lifetime binder"); };
            assert_eq!(id.owner, owner);
            assert_eq!(table.named_variable_map.values().filter(|arg| **arg == ResolvedArg::LateBound(0, BoundVar(0), id)).count(), 2);
        }
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn elision_distinguishes_repeated_lifetimes_from_multiple_inputs() {
        let (prog, tcx) = source("#![no_std]
            fn pair<'a>(x: (&'a u8, &'a u8)) -> &u8 { x.0 }
            fn split<'a>(x: &'a u8, y: &'a u8) -> &u8 { x }
            fn distinct<'a, 'b>(x: (&'a u8, &'b u8)) -> &u8 { x.0 }", 2021);
        let table = tcx.resolve_bound_vars(&prog, named(&prog, "pair"));
        let [BoundVariableKind::Region(BoundRegionKind::Named(id))] = &table.late_bound_vars_map[&BinderId::Item][..] else { panic!("one named lifetime"); };
        assert_eq!(table.named_variable_map.values().filter(|arg| **arg == ResolvedArg::LateBound(0, BoundVar(0), *id)).count(), 3);
        assert_eq!(tcx.dcx.err_count(), 0);
        for name in ["split", "distinct"] {
            let before = tcx.dcx.err_count();
            tcx.resolve_bound_vars(&prog, named(&prog, name));
            assert_eq!(tcx.dcx.err_count(), before + 1);
        }
        tcx.dcx.flush_delayed();
    }
    #[test]
    fn round32_lifetime_nested_capture_remapping() {
        let (prog, tcx) = source("#![no_std] trait Outer { type Assoc; } trait Inner<'a> {} fn nested<'a>(x: &'a u8) -> impl Outer<Assoc = impl Inner<'a>> { loop {} }", 2021);
        let owner = named(&prog, "nested");
        let table = resolve_bound_vars(&tcx, &prog, owner, None);
        let opaques = &prog.opaque_types_defined_by[&owner];
        assert_eq!(opaques.len(), 2);
        let outer = table.opaque_captured_lifetimes[&opaques[0]][0];
        let inner = table.opaque_captured_lifetimes[&opaques[1]][0];
        assert!(matches!(outer.0, ResolvedArg::LateBound(0, BoundVar(0), _)));
        assert_eq!(inner.0, ResolvedArg::EarlyBound(outer.1));
        assert_ne!(inner.1, outer.1);
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round33_lifetime_trait_default_and_impl_rpitit_capture_all() {
        // resolve_bound_vars.rs:527-617 + opaque_captures_all_in_scope_lifetimes: RPITITs (trait
        // default, trait required, impl) capture every in-scope lifetime incl. the parent item's
        // (Scope::Root walk :563-575) in every edition; an inherent RPIT only from 2024 on.
        for edition in [2021, 2024] {
            let (prog, tcx) = source("#![no_std] trait Copy {} impl<'x> Copy for &'x u8 {} trait Tr<'t> { fn default_body<'a>(&'a self, x: &'a u8) -> impl Copy { x } fn required<'a>(&'a self, x: &'a u8) -> impl Copy; } struct S; impl<'i> Tr<'i> for S { fn required<'a>(&'a self, x: &'a u8) -> impl Copy { x } } fn inherent<'a>(x: &'a u8) -> impl Copy { loop {} }", edition);
            let methods: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|&d| matches!(prog.name(d), "default_body" | "required" | "inherent") && prog.def(d).kind != crate::program::DefKind::OpaqueTy).collect();
            assert_eq!(methods.len(), 4);
            for owner in methods {
                let opaque = prog.opaque_types_defined_by[&owner][0];
                let expected = if prog.name(owner) == "inherent" { usize::from(edition >= 2024) } else { 2 };
                let before = tcx.opaque_generics(&prog, opaque);
                assert_eq!(before.captured_lifetimes.len(), expected, "{} {edition}", prog.name(owner));
                let bounds = tcx.explicit_item_bounds(&prog, opaque).to_vec();
                tcx.fn_sig(&prog, owner).unwrap();
                assert_eq!(before.captured_lifetimes, tcx.opaque_generics(&prog, opaque).captured_lifetimes);
                assert_eq!(bounds, tcx.explicit_item_bounds(&prog, opaque));
            }
            // The impl's RPITIT value is the impl opaque, remapped onto the trait's synthesized
            // associated type (compare_impl_item.rs:717-756) without errors.
            let impl_required = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == "required" && prog.def(prog.def(d).parent).kind == crate::program::DefKind::Impl).unwrap();
            let values = tcx.collect_return_position_impl_trait_in_trait_tys(&prog, impl_required).unwrap();
            assert_eq!(values.len(), 1);
            // The value is the impl's own opaque, instantiated with the impl method's identity args.
            let TyKind::Alias(_, alias) = tcx.tys.kind(values[0].1) else { panic!("RPITIT value is not an alias") };
            let impl_opaque = prog.opaque_types_defined_by[&impl_required][0];
            assert_eq!(alias.kind, AliasTyKind::Opaque { def_id: impl_opaque });
            let generics = tcx.opaque_generics(&prog, impl_opaque);
            assert_eq!(tcx.tys.region_args(alias.regions).len(), generics.parent.lifetimes.len() + generics.captured_lifetimes.len());
            assert_eq!(tcx.dcx.err_count(), 0, "{edition}");
        }
    }
    fn sig_errors(tcx: &Tcx, prog: &Program, name: &str) -> Vec<String> {
        tcx.signature_parts(prog, named(prog, name)).map_or(Vec::new(), |parts| parts.errors.clone())
    }
    fn object_default(tcx: &Tcx, prog: &Program, owner: DefId) -> Vec<RegionKind> {
        let table = tcx.resolve_bound_vars(prog, owner);
        let mut defaults: Vec<_> = table.named_variable_map.iter().filter(|(key, _)| matches!(key, LifetimeKey::ObjectDefault(_))).map(|(key, arg)| (*key, table.region_for_arg(*arg))).collect();
        defaults.sort_by_key(|(key, _)| match key { LifetimeKey::ObjectDefault(t) => *t, _ => 0 });
        defaults.into_iter().map(|(_, r)| r).collect()
    }
    #[test]
    fn round33_lifetime_fn_pointer_inherits_object_default() {
        // resolve_bound_vars.rs:720-749: a fn pointer only adds a binder, so `dyn Tr` inside
        // `&'a fn(*const dyn Tr)` defaults to 'a (rustc accepts g below).
        let (prog, tcx) = source("#![no_std] trait Tr {} struct S<'a>(&'a fn(*const dyn Tr)); fn g<'a>(f: &'a fn(*const dyn Tr), p: *const (dyn Tr + 'a)) { f(p) }", 2021);
        assert_eq!(object_default(&tcx, &prog, named(&prog, "S")), [RegionKind::ReEarlyParam(0)]);
        assert!(tcx.typeck(&prog, named(&prog, "g")).errors.is_empty());
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round33_lifetime_type_relative_paths_have_no_object_default() {
        // resolve_bound_vars.rs visit_qpath: `X::A<dyn Tr>` (type-relative) has an indeterminate
        // object default (E0228 in a signature); `<X as G>::A<dyn Tr>` is resolved and takes A's
        // declared default.
        let (prog, tcx) = source("#![no_std] trait Tr {} trait G { type A<T: ?Sized>; } fn relative<X: G>(_: X::A<dyn Tr>) {} fn qualified<X: G>(_: <X as G>::A<dyn Tr>) {}", 2021);
        tcx.fn_sig(&prog, named(&prog, "relative"));
        assert!(sig_errors(&tcx, &prog, "relative").iter().any(|e| e.contains("E0228")), "{:?}", sig_errors(&tcx, &prog, "relative"));
        tcx.fn_sig(&prog, named(&prog, "qualified"));
        assert!(sig_errors(&tcx, &prog, "qualified").is_empty(), "{:?}", sig_errors(&tcx, &prog, "qualified"));
        assert_eq!(object_default(&tcx, &prog, named(&prog, "qualified")), [RegionKind::ReStatic]);
    }
    #[test]
    fn round33_lifetime_type_relative_prefix_keeps_its_container() {
        // resolve_bound_vars.rs:904-944: in `S::<'a, dyn Tr>::new()` the resolved prefix `S`
        // still supplies S's `T: 'x` default ('a) to its own arguments.
        let (prog, tcx) = source("#![no_std] trait Tr {} struct S<'x, T: ?Sized + 'x>(&'x T); impl<'x, T: ?Sized + 'x> S<'x, T> { fn new() {} } fn body<'a>() { S::<'a, dyn Tr>::new(); }", 2021);
        let owner = named(&prog, "body");
        let table = tcx.resolve_bound_vars(&prog, owner);
        let defaults: Vec<_> = table.named_variable_map.iter().filter(|(key, _)| matches!(key, LifetimeKey::ObjectDefault(_))).map(|(_, arg)| *arg).collect();
        assert_eq!(defaults.len(), 1);
        assert!(matches!(defaults[0], ResolvedArg::LateBound(..) | ResolvedArg::EarlyBound(_) | ResolvedArg::Free(..)), "{defaults:?}");
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round33_lifetime_impl_header_rejects_implicit_path_lifetime() {
        // late.rs:3549-3552: AnonymousCreateParameter { report_in_path: true } (E0726).
        for (text, errors) in [("#![no_std] struct S<'a>(&'a u8); impl S {}", 1), ("#![no_std] struct S<'a>(&'a u8); impl S<'_> {}", 0)] {
            let (prog, tcx) = source(text, 2021);
            let imp = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.def(d).kind == DefKind::Impl).unwrap();
            tcx.resolve_bound_vars(&prog, imp);
            assert_eq!(tcx.dcx.err_count(), errors, "{text}");
            tcx.dcx.flush_delayed();
        }
    }
    #[test]
    fn round33_lifetime_expression_and_pattern_paths_infer() {
        // late.rs:2271-2296 (PathSource) + resolve_params :4067-4077: implicit lifetimes of
        // expression/pattern paths are inferred (left unrecorded: no entry reads as Infer), also
        // in closure parameter patterns; only the written `'_` of the parameter type creates a
        // closure lifetime.
        let (prog, tcx) = source("#![no_std] struct W<'a>(&'a u8); fn f() { let c = |W(x): W<'_>| *x; }", 2021);
        let owner = named(&prog, "f");
        let names = tcx.resolve_lifetime_names(&prog, owner);
        assert!(!names.uses.keys().any(|key| matches!(key, LifetimeKey::Path(..))));
        let closure_params: usize = names.binders.iter().filter(|(binder, _)| matches!(binder, BinderId::Closure(_))).map(|(_, ids)| ids.len()).sum();
        assert_eq!(closure_params, 1);
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    #[test]
    fn round33_lifetime_self_elision_requires_a_type_constructor() {
        // late.rs:2730-2745 + resolve_fn_params (Set1::Empty => Elision::None): a type alias
        // impl self type is not `Self` for elision, so `-> &u8` takes x's lifetime (rustc
        // accepts returning x); for the struct itself the output takes self's lifetime.
        for (text, from_self) in [
            ("#![no_std] struct S; type Alias = S; impl Alias { fn f(self: &Alias, x: &u8) -> &u8 { x } }", false),
            ("#![no_std] struct S; impl S { fn f(self: &S, x: &u8) -> &u8 { loop {} } }", true),
        ] {
            let (prog, tcx) = source(text, 2021);
            let sig = tcx.fn_sig(&prog, named(&prog, "f")).unwrap();
            let region = |t: TyId| match tcx.tys.kind(t) { TyKind::Ref(_, _, r) => *r, _ => panic!("reference") };
            assert_eq!(region(sig.ret) == region(sig.params(&tcx.tys)[0]), from_self, "{text}");
            assert_eq!(region(sig.ret) == region(sig.params(&tcx.tys)[1]), !from_self, "{text}");
            assert_eq!(tcx.dcx.err_count(), 0, "{text}");
        }
    }
    #[test]
    fn round33_lifetime_constraint_gat_arguments_forbid_anonymous() {
        // late.rs:1341-1347: `I<'_> = ()` in a constraint is AnonymousReportError (E0637).
        let (prog, tcx) = source("#![no_std] trait L { type I<'a>; } fn f(x: &u8) -> impl L<I<'_> = ()> { loop {} }", 2021);
        tcx.resolve_bound_vars(&prog, named(&prog, "f"));
        assert_eq!(tcx.dcx.err_count(), 1);
        tcx.dcx.flush_delayed();
    }
    #[test]
    fn round33_lifetime_paren_sugar_outside_a_poly_trait_walks_normally() {
        // late.rs:1366-1396: `FnOnce(&u8)` in a qualified path has no poly-trait binder; its
        // `&u8` elides like any input type of `f` instead of binding on a missing binder.
        let (prog, tcx) = source("#![no_std] #[lang = \"fn_once\"] trait FnOnce<Args> { #[lang = \"fn_once_output\"] type Output; } fn f<F: FnOnce(&u8)>(x: <F as FnOnce(&u8)>::Output) {}", 2021);
        let owner = named(&prog, "f");
        let names = tcx.resolve_lifetime_names(&prog, owner);
        assert_eq!(names.binders.get(&BinderId::Item).map_or(0, |ids| ids.len()), 1, "the qualified path's `&u8` is a fresh parameter of f");
        tcx.resolve_bound_vars(&prog, owner);
        assert_eq!(tcx.dcx.err_count(), 0);
        tcx.dcx.flush_delayed();
    }
    #[test]
    fn round33_lifetime_associated_type_segment_has_no_elided_lifetimes() {
        // late.rs:2229-2258: only the trait segment of `<T as L>::I` gets elided lifetimes;
        // the associated type's own (GAT) lifetimes are not fabricated.
        let (prog, tcx) = source("#![no_std] trait L<'t> { type I<'a>; } fn g<'b, T: L<'b>>(x: &<T as L>::I<'b>) {} fn h<'b, T: L<'b>>(x: <T as L<'b>>::I) {}", 2021);
        let path_uses = |name| tcx.resolve_lifetime_names(&prog, named(&prog, name)).uses.keys().filter(|key| matches!(key, LifetimeKey::Path(..))).count();
        assert_eq!(path_uses("g"), 1, "only L's lifetime on the trait segment");
        assert_eq!(path_uses("h"), 0, "I's own lifetime is not elided");
    }
    #[test]
    fn round33_param_assoc_type_ambiguity_is_e0221() {
        // hir_ty_lowering/mod.rs:1351-1397: two bounds defining `X` are ambiguous (E0221); the
        // same trait reached twice (directly and as a supertrait) is one candidate.
        let (prog, tcx) = source("#![no_std] trait A { type X; } trait B { type X; } trait C: A {} fn two<T: A + B>(_: T::X) {} fn one<T: A>(_: T::X) {} fn dedup<T: C + A>(_: T::X) {}", 2021);
        for (name, ambiguous) in [("two", true), ("one", false), ("dedup", false)] {
            tcx.fn_sig(&prog, named(&prog, name));
            assert_eq!(sig_errors(&tcx, &prog, name).iter().any(|e| e.contains("E0221")), ambiguous, "{name}: {:?}", sig_errors(&tcx, &prog, name));
        }
    }
    #[test]
    fn round32_lifetime_higher_ranked_capture_is_rejected() {
        let (prog, tcx) = source("#![no_std] trait Outer<'a> { type Assoc; } trait Inner<'a> {} fn higher() -> impl for<'a> Outer<'a, Assoc = impl Inner<'a>> { loop {} }", 2021);
        let owner = named(&prog, "higher");
        let table = resolve_bound_vars(&tcx, &prog, owner, None);
        assert_eq!(tcx.dcx.err_count(), 1);
        assert!(table.opaque_captured_lifetimes.values().any(|captures| captures.iter().any(|(arg, _)| *arg == ResolvedArg::Error)));
        tcx.dcx.flush_delayed();
    }
}

impl ResolveBoundVars {
    pub(super) fn declaration_region(&self, id: LifetimeId) -> RegionKind {
        if let Some(&index) = self.early_indices.get(&id) { return RegionKind::ReEarlyParam(index); }
        let vars = &self.late_bound_vars_map[&BinderId::Item];
        let index = vars.iter().position(|var| *var == BoundVariableKind::Region(BoundRegionKind::Named(id))).expect("late lifetime declaration");
        RegionKind::ReBound(0, BoundVar(index as u32))
    }
    pub(super) fn region_for_use(&self, key: LifetimeKey, pred: Option<u32>) -> Option<RegionKind> {
        let arg = match self.named_variable_map.get(&key.scoped(pred)).or_else(|| self.named_variable_map.get(&key)).copied() {
            Some(arg) => arg,
            None => {
                if let LifetimeKey::Named(lo, hi) = key {
                    if let Some(LifetimeRes::Param(id)) = self.names.uses.get(&key) {
                        let declaration = self.names.declarations.iter().chain(&self.names.inherited).find(|d| d.id == *id).expect("named lifetime declaration");
                        if declaration.binder == BinderId::Item && declaration.span == lo && hi > lo {
                            return Some(self.declaration_region(*id));
                        }
                    }
                }
                return None;
            }
        };
        Some(self.region_for_arg(arg))
    }
    /// `map_opaque_lifetime_to_parent_lifetime` for each lifetime the opaque captures: a lifetime
    /// that maps to a parameter of an enclosing opaque keeps mapping until it reaches the item's own.
    pub(crate) fn opaque_captured_parent_lifetimes(&self, opaque: DefId, owner: DefId) -> Vec<RegionKind> {
        self.opaque_captured_lifetimes[&opaque].iter().map(|&(mut arg, _)| {
            while let ResolvedArg::EarlyBound(id) = arg {
                let decl = self.names.declarations.iter().chain(self.names.inherited.iter()).find(|d| d.id == id).expect("lifetime declaration");
                let BinderId::Opaque(outer) = decl.binder else { break };
                arg = self.opaque_captured_lifetimes[&outer].iter().find(|(_, own)| *own == id).expect("captured lifetime of the enclosing opaque").0;
            }
            match arg {
                // a late-bound parameter of the item, as its signature's liberated regions name it
                ResolvedArg::LateBound(_, var, _) => RegionKind::ReLateParam(crate::types::RegionScope::Item(owner), crate::types::LateParamKind::Anon(var.0)),
                _ => self.region_for_arg(arg),
            }
        }).collect()
    }
    /// The names of the lifetimes the opaque captures (its own duplicated lifetimes, in order).
    pub(crate) fn opaque_capture_names(&self, opaque: DefId) -> Vec<Option<String>> {
        self.opaque_captured_lifetimes.get(&opaque).map_or(Vec::new(), |v| v.iter().map(|&(_, own)| {
            self.names.declarations.iter().find(|d| d.id == own).and_then(|d| d.name.clone())
        }).collect())
    }
    pub(crate) fn region_for_arg(&self, arg: ResolvedArg) -> RegionKind {
        match arg {
            ResolvedArg::StaticLifetime => RegionKind::ReStatic,
            ResolvedArg::EarlyBound(id) => RegionKind::ReEarlyParam(self.early_indices[&id]),
            ResolvedArg::LateBound(depth, var, _) => RegionKind::ReBound(depth, var),
            ResolvedArg::Free(owner, id) => {
                let declaration = self.names.declarations.iter().find(|d| d.id == id).expect("liberated lifetime declaration");
                let vars = &self.late_bound_vars_map[&declaration.binder];
                let index = vars.iter().position(|var| *var == BoundVariableKind::Region(BoundRegionKind::Named(id))).unwrap();
                let scope = match declaration.binder {
                    BinderId::Closure(expr) => crate::types::RegionScope::Closure { owner: id.owner, expr },
                    _ => crate::types::RegionScope::Item(owner),
                };
                RegionKind::ReLateParam(scope, crate::types::LateParamKind::Anon(index as u32))
            }
            ResolvedArg::Error => RegionKind::ReError,
        }
    }
}

crate::collected_enum!(BinderId; 0 => Item, 1 => FnPointer(n), 2 => Trait(n), 3 => Where(n), 4 => Closure(n), 5 => GenericBound(n), 6 => ArgumentImplTrait(n), 7 => Opaque(d));
crate::collected_enum!(LifetimeKey; 0 => Named(a,b), 1 => Reference(n), 2 => SelfReference, 3 => Path(a,b), 4 => ObjectDefault(n), 5 => Scoped(p,t,a,b));
crate::collected_enum!(ResolvedArg; 0 => StaticLifetime, 1 => EarlyBound(id), 2 => LateBound(d,v,id), 3 => Free(d,id), 4 => Error);
crate::collected_fields!(ResolveBoundVars, names, named_variable_map, late_bound_vars_map, opaque_captured_lifetimes, early_indices, generic_indices);
crate::collected_enum!(BoundVariableKind; 0 => Ty, 1 => Region(r), 2 => Const);

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&TRIVIAL, relax_session::sync::Mutex::new(None));
}
