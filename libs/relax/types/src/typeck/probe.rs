// ported from N:rustc_hir_typeck/src/method/probe.rs @8d1a764
// Feature cuts: arbitrary_self_types{,_pointers}, pin_ergonomics,
// supertrait_item_shadowing, unstable-library stability filtering. Diagnostic
// suggestion probes, import provenance and private-candidate notes are debloated.
use super::*;
use super::method_index;
use crate::consts::GenericArg;
use crate::next_solver::{ClausePolarity, ParamEnvId};
use crate::next_solver::fulfill::ObligationCtxt;
use crate::next_solver::canonical::{Canonical, method_response::{self, QueryResponse}};

#[derive(Clone, PartialEq, Eq)]
enum CandidateKind {
    InherentImplCandidate(DefId),
    ObjectCandidate(Predicate),
    WhereClauseCandidate(Predicate),
    TraitCandidate,
}
#[derive(Clone, PartialEq, Eq)]
struct Candidate { item: DefId, kind: CandidateKind }
struct CandidateStep {
    self_ty: TyId,
    response: Canonical<QueryResponse>,
    autoderefs: usize,
    unsize: bool,
    self_ty_is_opaque: bool,
    from_unsafe_deref: bool,
    bad_ty: bool,
}

/// probe.rs:640-794, hir_analysis/autoderef.rs:59-201. Autoderef runs in
/// a separate inference context; each step captures its own canonical response.
/// Later derefs must not constrain an earlier receiver (method-probe-no-guessing).
fn method_autoderef_steps(fcx: &Fcx<'_>, receiver: TyId) -> (Vec<CandidateStep>, Vec<GenericArg>, bool) {
    let (goal, original) = method_response::canonicalize_method_autoderef_goal(&fcx.infcx, fcx.param_env.clone(), receiver);
    let mut infcx = crate::infer::InferCtxt::new(fcx.tcx, fcx.infcx.typing_mode.get(), fcx.infcx.recursion_limit);
    infcx.impl_view = fcx.infcx.impl_view;
    let (goal, values) = method_response::instantiate_method_autoderef_goal(&infcx, &goal);
    for (key, ty) in goal.predefined_opaques_in_body { infcx.inner.borrow_mut().opaque_types().register(key, crate::infer::opaque_types::ProvisionalHiddenType::new(ty)); }
    let previous = infcx.inner.borrow_mut().opaque_types().num_entries();
    let mut steps = Vec::new();
    let mut cur = infcx.deeply_resolve_ignoring_regions(goal.self_ty);
    let mut derefs = 0usize;
    let mut from_unsafe_deref = false;
    let mut overflow = false;
    loop {
        let self_ty_is_opaque = match fcx.tcx.tys.kind(cur) { TyKind::Infer(var) => infcx.has_opaques_with_sub_unified_hidden_type(*var), _ => false };
        let response = method_response::make_query_response_ignoring_pending_obligations(&infcx, &values, cur, previous);
        steps.push(CandidateStep { self_ty: cur, response, autoderefs: derefs, unsize: false, self_ty_is_opaque, from_unsafe_deref, bad_ty: matches!(fcx.tcx.tys.kind(cur), TyKind::Error) || (matches!(fcx.tcx.tys.kind(cur), TyKind::Infer(_)) && !self_ty_is_opaque) });
        if let TyKind::Array(element, _) = fcx.tcx.tys.kind(cur) {
            let ty = fcx.tcx.tys.intern(TyKind::Slice(*element));
            let response = method_response::make_query_response_ignoring_pending_obligations(&infcx, &values, ty, previous);
            steps.push(CandidateStep { self_ty: ty, response, autoderefs: derefs, unsize: true, self_ty_is_opaque: false, from_unsafe_deref, bad_ty: false });
            break;
        }
        if derefs > infcx.recursion_limit(fcx.prog) { overflow = true; break; }
        let next = match fcx.tcx.tys.kind(cur) {
            TyKind::Ref(_, ty, _) => Some(*ty),
            TyKind::Ptr(_, ty) => { from_unsafe_deref = true; Some(*ty) }
            TyKind::Error => None,
            TyKind::Infer(_) if !self_ty_is_opaque => None,
            _ if !may_implement_deref(fcx.tcx, goal.param_env, cur) => None,
            _ => overloaded_deref_ty(&infcx, fcx.prog, &goal.param_env, cur),
        };
        let Some(next) = next else { break; };
        cur = infcx.deeply_resolve_ignoring_regions(next); derefs += 1;
    }
    (steps, original, overflow)
}
/// Whether `ty: Deref` could hold: `false` only when the solver has no candidate to try, so the
/// autoderef step asks it nothing (most receivers are a primitive or a type without a `Deref`
/// impl). A type the solver may still learn about (inference variables, parameters, placeholders,
/// aliases, opaques) and a trait object (its object candidates) always may. Any other type is
/// proven by an impl under its own key or a blanket one (assemble_impl_candidates reads exactly
/// these two lists) or by a caller bound; an impl that would not apply still answers `true`.
fn may_implement_deref(tcx: &Tcx, param_env: ParamEnvId, ty: TyId) -> bool {
    use crate::types::TypeFlags;
    let tys = &tcx.tys;
    let Some(deref) = tcx.lang_items.get(crate::lang_items::LangItem::Deref) else { return true };
    if tys.has_infer(ty) || tys.has_opaque(ty) || tys.has_assoc(ty) || tys.has_error(ty)
        || tys.flags(ty).intersects(TypeFlags::HAS_PARAM | TypeFlags::HAS_PLACEHOLDER | TypeFlags::HAS_ALIAS | TypeFlags::HAS_ANY_INFER | TypeFlags::HAS_BOUND_VARS) { return true; }
    let key = ty_key(tys, ty);
    if matches!(key, crate::tcx::TyKey::Dyn(_) | crate::tcx::TyKey::Error) { return true; }
    if tcx.trait_impls.get(&(key, deref)).is_some() || tcx.trait_impls.get(&(crate::tcx::TyKey::Other, deref)).is_some() { return true; }
    tcx.param_env_by_id(param_env).clauses.iter().any(|p| matches!(&p.kind, PredicateKind::Clause(ClauseKind::Trait(tr)) if tr.trait_ref.def_id == deref))
}
/// One autoderef step the fast path took: no canonical response (the step's type has no
/// inference variable to replay), so the probe reads `self_ty` as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FastStep {
    self_ty: TyId,
    autoderefs: u32,
    unsize: bool,
    from_unsafe_deref: bool,
}

/// The fast path's steps, in order: up to four in place (most receivers take one to three),
/// a longer chain on the heap.
struct FastSteps {
    inline: [FastStep; 4],
    /// how many of `inline` are steps, while `heap` is empty
    len: u8,
    heap: Vec<FastStep>,
}

impl FastSteps {
    fn new() -> Self {
        let none = FastStep { self_ty: TyId(u32::MAX), autoderefs: 0, unsize: false, from_unsafe_deref: false };
        Self { inline: [none; 4], len: 0, heap: Vec::new() }
    }
    fn push(&mut self, step: FastStep) {
        let n = self.len as usize;
        if !self.heap.is_empty() { self.heap.push(step); }
        else if n < self.inline.len() { self.inline[n] = step; self.len += 1; }
        else { self.heap.reserve(2 * n); self.heap.extend_from_slice(&self.inline); self.heap.push(step); }
    }
}

impl std::ops::Deref for FastSteps {
    type Target = [FastStep];
    fn deref(&self) -> &[FastStep] { if self.heap.is_empty() { &self.inline[..self.len as usize] } else { &self.heap } }
}

enum FastAutoderef {
    /// The steps, taken without canonicalizing the receiver or a second inference context.
    Steps(FastSteps),
    /// The recursion limit was reached (E0055).
    Overflow,
    /// The canonical `method_autoderef_steps` decides: an inference variable, alias, opaque,
    /// placeholder or error in a step or the environment, a defining opaque in the body, or an
    /// overloaded deref that constrained a region.
    Fallback,
}

/// What sends a step to the canonical path: its answer there could differ from the type as it is.
/// A region variable does not (`&'?r S`, `Guard<'?r, T>`): a built-in deref asks nothing of it,
/// and an overloaded deref's probe falls back when it constrained one or made a new one.
fn fast_step_disqualifiers() -> crate::types::TypeFlags {
    use crate::types::TypeFlags;
    TypeFlags::HAS_NON_REGION_INFER | TypeFlags::HAS_ALIAS | TypeFlags::HAS_TY_OPAQUE | TypeFlags::HAS_ERROR | TypeFlags::HAS_PLACEHOLDER
}

/// `may_implement_deref` for a step of the fast path, whose type has no inference variable,
/// alias, opaque or error: a type built from parameters (`Wrap<T>`, `Option<&T>`) is answered
/// too, since only an impl under its key, a blanket impl or a caller bound can prove it `Deref`,
/// and the environment's trait bloom rules out a bound in one load. A parameter itself and a
/// trait object still may.
fn may_implement_deref_fast(tcx: &Tcx, prog: &Program, param_env: ParamEnvId, ty: TyId) -> bool {
    use crate::types::TypeFlags;
    let tys = &tcx.tys;
    let Some(deref) = tcx.lang_items.get(crate::lang_items::LangItem::Deref) else { return true };
    if tys.flags(ty).intersects(fast_step_disqualifiers() | TypeFlags::HAS_BOUND_VARS)
        || matches!(tys.kind(ty), TyKind::Param(_) | TyKind::Placeholder(_) | TyKind::Dyn(..)) { return true; }
    let key = ty_key(tys, ty);
    if matches!(key, crate::tcx::TyKey::Dyn(_) | crate::tcx::TyKey::Error) { return true; }
    if tcx.trait_dispatch.has_any_positive_impl_for(tcx, prog, deref, ty) { return true; }
    if tcx.param_env_meta(param_env).1 & ParamEnvId::bloom_bit(deref) == 0 { return false; }
    tcx.param_env_by_id(param_env).clauses.iter().any(|p| matches!(&p.kind, PredicateKind::Clause(ClauseKind::Trait(tr)) if tr.trait_ref.def_id == deref))
}

/// The autoderef steps of a receiver with no type or const inference variable
/// (method_autoderef_steps without its canonical query): built-in derefs ask nothing, a type no
/// `Deref` can hold for ends the chain, and an overloaded deref is solved in a probe of the
/// body's own context, its answer kept only when it left no new region variable, region
/// constraint, region obligation or opaque behind (an `impl Deref for S<'static>` asked with
/// another lifetime goes to the canonical path, which ignores those constraints; a region
/// variable made in the probe, as an HRTB bound's target makes, would dangle after it).
/// The environment keeps `HAS_ANY_INFER`: a body's is its item's, with no region variable.
fn try_fast_autoderef_steps(fcx: &Fcx<'_>, receiver: TyId) -> FastAutoderef {
    use crate::types::TypeFlags;
    let tys = &fcx.tcx.tys;
    let disqual = fast_step_disqualifiers();
    if fcx.tcx.param_env_flags(fcx.param_env) & (TypeFlags::HAS_ANY_INFER | TypeFlags::HAS_PLACEHOLDER).bits() != 0 { return FastAutoderef::Fallback; }
    if !fcx.infcx.inner.borrow_mut().opaque_types().is_empty() { return FastAutoderef::Fallback; }
    let mut cur = fcx.infcx.deeply_resolve_ignoring_regions(receiver);
    if tys.flags(cur).intersects(disqual) { return FastAutoderef::Fallback; }
    let mut steps = FastSteps::new();
    let mut derefs = 0u32;
    let mut from_unsafe_deref = false;
    loop {
        steps.push(FastStep { self_ty: cur, autoderefs: derefs, unsize: false, from_unsafe_deref });
        if let TyKind::Array(element, _) = tys.kind(cur) {
            steps.push(FastStep { self_ty: tys.intern(TyKind::Slice(*element)), autoderefs: derefs, unsize: true, from_unsafe_deref });
            break;
        }
        if derefs as usize > fcx.infcx.recursion_limit(fcx.prog) { return FastAutoderef::Overflow; }
        let next = match tys.kind(cur) {
            TyKind::Ref(_, ty, _) => Some(*ty),
            TyKind::Ptr(_, ty) => { from_unsafe_deref = true; Some(*ty) }
            _ if !may_implement_deref_fast(fcx.tcx, fcx.prog, fcx.param_env, cur) => None,
            _ => {
                let deref = fcx.infcx.probe(|snapshot| {
                    let prev_region_vars = fcx.infcx.num_region_vars();
                    let obligations = fcx.infcx.inner.borrow().region_obligations().len();
                    let next = overloaded_deref_ty(&fcx.infcx, fcx.prog, &fcx.param_env, cur);
                    // (separate statements: the obligations' `borrow` ends before the next `borrow_mut`)
                    let region_vars_changed = fcx.infcx.num_region_vars() != prev_region_vars;
                    let obligations_changed = fcx.infcx.inner.borrow().region_obligations().len() != obligations;
                    if region_vars_changed
                        || obligations_changed
                        || fcx.infcx.opaque_types_added_in_snapshot(snapshot)
                        || fcx.infcx.region_constraints_added_in_snapshot(snapshot) { return Err(()); }
                    let Some(next) = next else { return Ok(None) };
                    if tys.flags(next).intersects(disqual) { return Err(()); }
                    Ok(Some(next))
                });
                match deref { Ok(next) => next, Err(()) => return FastAutoderef::Fallback }
            }
        };
        let Some(next) = next else { break };
        cur = next; derefs += 1;
    }
    FastAutoderef::Steps(steps)
}

/// The autoderef steps a probe searches: the fast path's, or the canonical query's with the
/// receiver's original values.
enum ProbeSteps {
    Fast(FastSteps),
    Canonical(Vec<CandidateStep>, Vec<GenericArg>),
}

/// rustc_hir_analysis/src/autoderef.rs:149-202. Pending normalization goals
/// belong to the deref query; confirmation records the chosen adjustments.
pub(crate) fn overloaded_deref_ty(infcx: &crate::infer::InferCtxt<'_>, prog: &Program, env: &ParamEnvId, ty: TyId) -> Option<TyId> {
    let tcx = infcx.tcx;
    let td = tcx.lang_items.get(crate::lang_items::LangItem::Deref)?;
    let target = tcx.lang_items.get(crate::lang_items::LangItem::DerefTarget)?;
    let goal = Goal { param_env: env.clone(), predicate: crate::next_solver::collect::trait_predicate(&tcx.tys, td, &[GenericArg::Type(ty)]) };
    if !infcx.root_goal_may_hold_opaque_types_jank(prog, goal) { return None; }
    let projection = tcx.alias_ty_with_args(AliasTyKind::Projection { def_id: target }, &[GenericArg::Type(ty)]);
    let mut ocx = ObligationCtxt::new(infcx, prog);
    let ty = ocx.normalize_ty(env, projection);
    if !ocx.try_evaluate_obligations().is_empty() { return None; }
    Some(infcx.deeply_resolve_ignoring_regions(ty))
}

pub(super) struct Pick {
    pub item: DefId,
    pub imp: DefId,
    pub self_ty: TyId,
    pub autoderefs: usize,
    pub autoref: u8,
    pub args: Vec<GenericArg>,
}

impl Fcx<'_> {
    fn assemble_candidates_for_bounds(&self, clauses: Vec<Predicate>, name: Sym, object: bool, candidates: &mut Vec<Candidate>) {
        for clause in clauses {
            let PredicateKind::Clause(ClauseKind::Trait(ref tr)) = clause.kind else { continue; };
            if tr.polarity != ClausePolarity::Positive { continue; }
            // (the trait's methods called `name`, method_index.rs: no scan of its items)
            self.tcx.method_index.trait_fns_named(self.prog, tr.trait_ref.def_id, name, |item| {
                if !self.tcx.fn_sig(self.prog, item).is_some_and(|s| s.self_kind() != 0) { return; }
                let kind = if object { CandidateKind::ObjectCandidate(clause.clone()) } else { CandidateKind::WhereClauseCandidate(clause.clone()) };
                let candidate = Candidate { item, kind };
                if !candidates.contains(&candidate) { candidates.push(candidate); }
            });
        }
    }

    /// :880-1203: collect candidates before testing receiver adjustments. Bounds on
    /// a parameter and object methods have inherent priority. An alias receiver
    /// (projection or opaque) gets no candidates from its item bounds or from
    /// where-clauses on it, only the traits in scope, as in rustc's assemble_probe.
    /// All predicates retain their binders and lifetime args.
    /// `self_tys`: the self type of each autoderef step.
    fn assemble_inherent_candidates(&self, self_tys: impl IntoIterator<Item = TyId>, name: Sym) -> Vec<Candidate> {
        let mut inherent = Vec::new();
        for ty in self_tys {
            let key = ty_key(&self.tcx.tys, ty);
            // the items called `name` of the key's inherent impls (method_index.rs); a signature
            // is lowered only for an item of that name
            self.tcx.method_index.with_inherent(self.tcx, self.prog, key, name, |items| {
                for entry in items {
                    if !entry.is_fn { continue; }
                    if !self.tcx.fn_sig(self.prog, entry.item).is_some_and(|s| s.self_kind() != 0) || !self.item_visible(entry.item) { continue; }
                    let candidate = Candidate { item: entry.item, kind: CandidateKind::InherentImplCandidate(entry.imp) };
                    if !inherent.contains(&candidate) { inherent.push(candidate); }
                }
            });
            match self.tcx.tys.kind(ty) {
                TyKind::Param(_) => {
                    let mut clauses = Vec::new();
                    for p in self.tcx.param_env_by_id(self.param_env).clauses.iter() {
                        if let PredicateKind::Clause(ClauseKind::Trait(tr)) = &p.kind {
                            if self.tcx.tys.list(tr.trait_ref.args).first() == Some(&GenericArg::Type(ty)) { clauses.push(p.clone()); }
                        }
                    }
                    self.assemble_candidates_for_bounds(clauses, name, false, &mut inherent);
                }
                TyKind::Dyn(td, args, _, regions, _, bound, _) if *td != NO_DEF => {
                    let mut compact = vec![ty]; compact.extend_from_slice(self.tcx.tys.list(*args));
                    let mut p = crate::next_solver::collect::trait_predicate(&self.tcx.tys, *td, &self.tcx.complete_args(self.prog, *td, &compact, *regions));
                    p.bound_vars = self.tcx.tys.mk_anon_bound_regions(*bound as usize);
                    self.assemble_candidates_for_bounds(self.tcx.supertraits(self.prog, p), name, true, &mut inherent);
                }
                _ => {}
            }
        }
        inherent
    }

    /// :1092-1175: the methods called `name` of the traits in scope. Assembled when the first
    /// receiver adjustment asks for them: a call an inherent method takes at the first adjustment
    /// tried never reads the traits.
    /// The traits in scope are those of `Fcx::traits_in_scope`: the module's (its methods by name
    /// in method_index.rs) and, inside a trait impl, the implemented trait.
    fn assemble_extension_candidates(&self, name: Sym) -> Vec<Candidate> {
        let mut extension = Vec::new();
        let mut push = |item: DefId| {
            if !self.tcx.fn_sig(self.prog, item).is_some_and(|s| s.self_kind() != 0) { return; }
            let candidate = Candidate { item, kind: CandidateKind::TraitCandidate };
            if !extension.contains(&candidate) { extension.push(candidate); }
        };
        self.tcx.method_index.with_module_trait_fns(self.prog, self.module, name, |items| for &item in items { push(item); });
        let parent = self.prog.def(self.b.def).parent;
        if parent != NO_DEF && self.prog.def(parent).kind == DefKind::Impl {
            if let Some(td) = self.tcx.impl_trait(self.prog, parent) { self.tcx.method_index.trait_fns_named(self.prog, td, name, &mut push); }
        }
        extension
    }

    /// :2018-2035: #[rustc_skip_during_method_dispatch] applies to the trait,
    /// independent of the spelling of any method in it, by the edition of the method name's span.
    fn skip_during_method_dispatch(&self, td: DefId, receiver: TyId) -> bool {
        let ed = || if self.method_name_lo == u32::MAX { self.prog.crates[self.prog.mods[self.module as usize].krate as usize].edition }
            else { self.prog.files[self.file as usize].edition_at(self.method_name_lo) };
        let array = matches!(self.tcx.tys.kind(receiver), TyKind::Array(..)) && ed() < 2021;
        let boxed_slice = match self.tcx.tys.kind(receiver) {
            TyKind::Adt(d, args, _) if self.tcx.lang_items.get(crate::lang_items::LangItem::OwnedBox) == Some(*d) => self.tcx.tys.list(*args).first().is_some_and(|t| matches!(self.tcx.tys.kind(*t), TyKind::Slice(_))) && ed() < 2024,
            _ => false,
        };
        if !array && !boxed_slice { return false; }
        // the trait's attribute, read once (method_index.rs)
        let bits = self.tcx.method_index.skip_dispatch_bits(self.prog, td);
        (array && bits & method_index::SKIP_ARRAY != 0) || (boxed_slice && bits & method_index::SKIP_BOXED_SLICE != 0)
    }

    /// :2010-2275: transform the receiver, relate it, then evaluate predicates
    /// and leak-check. The caller owns the rollback boundary.
    fn consider_probe(&self, candidate: &Candidate, sig: &FnSigT, receiver: TyId, steps: &[CandidateStep], original: &[GenericArg], obligations: &[Goal], probing: bool) -> Option<(TyId, Vec<GenericArg>, Vec<Goal>)> {
        let mut ocx = ObligationCtxt::new(&self.infcx, self.prog);
        if !obligations.is_empty() {
            for &goal in obligations { ocx.register_obligation(goal); }
            if !ocx.try_evaluate_obligations().is_empty() { return None; }
        }
        let (self_ty, parent_args, parent) = match &candidate.kind {
            CandidateKind::InherentImplCandidate(imp) => {
                let args = self.infcx.fresh_args_for_item(self.prog, *imp);
                let self_ty = self.tcx.instantiate_ty(self.prog, *imp, &args, self.tcx.impl_self(self.prog, *imp).expect("collected impl"));
                (self_ty, args, *imp)
            }
            CandidateKind::ObjectCandidate(p) | CandidateKind::WhereClauseCandidate(p) => {
                let PredicateKind::Clause(ClauseKind::Trait(tr)) = self.infcx.instantiate_predicate_binder_with_infer(p) else { unreachable!() };
                let GenericArg::Type(self_ty) = self.tcx.tys.list(tr.trait_ref.args)[0] else { unreachable!() };
                if matches!(candidate.kind, CandidateKind::WhereClauseCandidate(_)) {
                    let self_ty = ocx.normalize_ty(&self.param_env, self_ty);
                    if !matches!(self.tcx.tys.kind(self.infcx.shallow_resolve(self_ty)), TyKind::Param(_)) { return None; }
                }
                (self_ty, self.tcx.tys.list(tr.trait_ref.args).to_vec(), tr.trait_ref.def_id)
            }
            CandidateKind::TraitCandidate => {
                let td = self.prog.def(candidate.item).parent;
                let args = self.infcx.fresh_args_for_item(self.prog, td);
                let GenericArg::Type(self_ty) = args[0] else { unreachable!() };
                (self_ty, args, td)
            }
        };
        if matches!(candidate.kind, CandidateKind::TraitCandidate) && self.skip_during_method_dispatch(parent, receiver) { return None; }
        let mut full = self.infcx.fresh_args_for_item(self.prog, candidate.item);
        full[..parent_args.len()].copy_from_slice(&parent_args);
        // :2604-2640: probe erases only the method's own lifetime arguments
        // and its late-bound regions. Confirmation instantiates fresh regions.
        if probing {
            for arg in &mut full[parent_args.len()..] {
                if matches!(arg, GenericArg::Lifetime(_)) { *arg = GenericArg::Lifetime(crate::types::RegionId::ERASED); }
            }
        }
        let inherent = matches!(candidate.kind, CandidateKind::InherentImplCandidate(_));
        // the receiver parameter, and the return type an inherent candidate normalizes
        let (raw_self, ret) = if probing {
            // A probe reads the receiver parameter (and an inherent candidate's return type) alone:
            // each is instantiated inside the signature's binder and its late-bound regions erased,
            // as the signature's fn pointer was, and no fn pointer or tuple type is interned for a
            // candidate that is only tested.
            use crate::types::fold::TypeFolder;
            let tys = &self.tcx.tys;
            let mut folder = crate::infer::fresh_args::ArgFolder { indices: self.tcx.generic_indices_of(self.prog, candidate.item), args: &full };
            let mut instantiate = |t: TyId| {
                let t = tys.set_aliases_to_non_rigid(t);
                let t = if full.is_empty() { t } else { folder.fold_ty(tys, t, 1) };
                if tys.flags(t).intersects(crate::types::TypeFlags::HAS_RE_BOUND) { tys.instantiate_bound_regions(t, |_| crate::types::RegionId::ERASED) } else { t }
            };
            (instantiate(sig.params(&tys)[0]), inherent.then(|| instantiate(sig.ret)))
        } else {
            let (params, ret) = self.instantiate_call_signature(candidate.item, &full, sig);
            (params[0], Some(ret))
        };
        let xform_self_ty = ocx.normalize_ty(&self.param_env, raw_self);
        let goals = self.infcx.at(self.prog, self.param_env).sub(receiver, xform_self_ty).ok()?;
        ocx.register_obligations(goals);
        let mut trait_goal = None;
        match &candidate.kind {
            CandidateKind::InherentImplCandidate(imp) => {
                ocx.normalize_ty(&self.param_env, ret.expect("an inherent candidate's return type"));
                for p in self.tcx.own_clauses_of(self.prog, *imp) {
                    let p = self.tcx.instantiate_predicate(self.prog, *imp, &parent_args, p);
                    let p = ocx.normalize_predicate(&self.param_env, &p);
                    ocx.register_obligation(Goal { param_env: self.param_env, predicate: p });
                }
            }
            CandidateKind::TraitCandidate => {
                let goal = Goal { param_env: self.param_env, predicate: crate::next_solver::collect::trait_predicate(&self.tcx.tys, parent, &parent_args) };
                trait_goal = Some(goal.clone()); ocx.register_obligation(goal);
            }
            _ => {}
        }
        if !ocx.try_evaluate_obligations().is_empty() { return None; }
        // :2280-2368: the candidate must still hold with defining opaques rigid.
        if let Some(goal) = trait_goal { if !self.infcx.root_goal_may_hold_opaque_types_jank(self.prog, goal) { return None; } }
        // :2317-2368: a defining opaque in the autoderef chain must remain
        // an unconstrained type variable after applying the candidate.
        for step in steps {
            if !step.self_ty_is_opaque { continue; }
            let constrained = self.infcx.probe(|_| {
                let Ok((ty, goals)) = method_response::probe_instantiate_query_response(&self.infcx, self.prog, &self.param_env, original, &step.response) else { return false; };
                let mut ocx = ObligationCtxt::new(&self.infcx, self.prog); ocx.register_obligations(goals);
                ocx.try_evaluate_obligations().is_empty() && !matches!(self.tcx.tys.kind(self.infcx.deeply_resolve_ignoring_regions(ty)), TyKind::Infer(_))
            });
            if constrained { return None; }
        }
        // The probe only tests applicability. Confirmation needs the pending goals.
        let goals = if probing { Vec::new() } else { ocx.engine.into_pending_obligations().map(|o| o.goal).collect() };
        Some((self.infcx.deeply_resolve_ignoring_regions(self_ty), full, goals))
    }

    /// :1772-1843,2371-2406: collapse only candidates from the same trait;
    /// different traits or inherent impls are E0034, including ambiguous probes.
    /// `stable_only` (:1834-1843 `unstable_candidates`): an applicable candidate the calling crate
    /// may not use (`#[unstable]` in another crate, its feature not enabled) is set aside.
    fn consider_candidates(&mut self, receiver: TyId, candidates: &[Candidate], steps: &[CandidateStep], original: &[GenericArg], obligations: &[Goal], lo: u32, stable_only: bool) -> Result<Option<Candidate>, ()> {
        let mut applicable = Vec::new();
        for candidate in candidates {
            let Some(sig) = self.tcx.fn_sig(self.prog, candidate.item) else { continue };
            // Subtyping preserves the outer reference and its mutability. Each
            // autoref adjustment gets its own attempt with the same candidates.
            let tys = &self.tcx.tys;
            let formal = sig.params(tys)[0];
            if let TyKind::Ref(required, ..) = tys.kind(formal) {
                match tys.kind(receiver) {
                    TyKind::Ref(actual, ..) if actual == required => {}
                    TyKind::Infer(_) | TyKind::Alias(..) | TyKind::Error => {}
                    _ if obligations.is_empty() && !tys.flags(formal).intersects(crate::types::TypeFlags::HAS_ALIAS | crate::types::TypeFlags::HAS_ERROR)
                        && matches!(candidate.kind, CandidateKind::InherentImplCandidate(_) | CandidateKind::TraitCandidate) => continue,
                    _ => {}
                }
            }
            let ok = self.infcx.probe(|snapshot| {
                let universe = self.infcx.universe();
                self.consider_probe(candidate, sig, receiver, steps, original, obligations, true).is_some() && self.infcx.leak_check(universe, Some(snapshot)).is_ok()
            });
            if ok { applicable.push(candidate.clone()); }
        }
        if stable_only { applicable.retain(|candidate| !self.unstable_here(candidate.item)); }
        if applicable.len() > 1 {
            if let Some(candidate) = self.collapse_candidates_to_trait_pick(&applicable) { return Ok(Some(candidate)); }
            self.err(lo, "E0034: multiple applicable items in scope".into());
            return Err(());
        }
        Ok(applicable.pop())
    }

    /// stability.rs eval_stability's `Deny`: `item` is `#[unstable]` in another crate and the
    /// calling crate does not enable its feature.
    fn unstable_here(&self, item: DefId) -> bool {
        let krate = self.prog.mods[self.module as usize].krate;
        if self.prog.def(item).krate == krate { return false; }
        crate::feature_gate::unstable_of(self.prog, item).is_some_and(|(feature, _)| !self.prog.crates[krate as usize].features(self.prog).has(&feature))
    }

    fn collapse_candidates_to_trait_pick(&self, candidates: &[Candidate]) -> Option<Candidate> {
        let td = self.prog.def(candidates[0].item).parent;
        if self.prog.def(td).kind != DefKind::Trait { return None; }
        for candidate in &candidates[1..] { if self.prog.def(candidate.item).parent != td { return None; } }
        Some(Candidate { item: candidates[0].item, kind: CandidateKind::TraitCandidate })
    }

    /// method/confirm.rs:366-406: a typed receiver may still be Arc<dyn Tr>,
    /// Box<dyn Tr> or a reference. Extract its object without recording further
    /// receiver adjustments: these derefs recover Self, not the call operand.
    fn extract_existential_trait_ref(&self, mut ty: TyId, parent: DefId) -> Predicate {
        loop {
            ty = self.infcx.deeply_resolve_ignoring_regions(ty);
            match self.tcx.tys.kind(ty) {
                TyKind::Dyn(td, args, _, regions, _, bound, _) => {
                    let mut compact = vec![ty]; compact.extend_from_slice(self.tcx.tys.list(*args));
                    let mut p = crate::next_solver::collect::trait_predicate(&self.tcx.tys, *td, &self.tcx.complete_args(self.prog, *td, &compact, *regions));
                    p.bound_vars = self.tcx.tys.mk_anon_bound_regions(*bound as usize);
                    return self.tcx.supertraits_unfiltered(self.prog, p).into_iter().find(|p| matches!(&p.kind, PredicateKind::Clause(ClauseKind::Trait(tr)) if tr.trait_ref.def_id == parent)).expect("object supertrait");
                }
                TyKind::Ref(_, inner, _) | TyKind::Ptr(_, inner) => ty = *inner,
                _ => ty = overloaded_deref_ty(&self.infcx, self.prog, &self.param_env, ty).expect("object pick never dereferenced to an object"),
            }
        }
    }

    /// `RELAX_SOLVER_VERIFY=1`: the fast path's steps are the canonical path's, step for step
    /// (each type compared with its regions erased: the canonical one names its own region
    /// variables), and an overflow is one there too.
    fn verify_fast_autoderef(&self, receiver: TyId, fast: &FastAutoderef) {
        let stats = &self.tcx.method_index.fast_stats;
        let which = match fast { FastAutoderef::Steps(_) => method_index::FAST_STEPS, FastAutoderef::Fallback => method_index::FAST_FALLBACK, FastAutoderef::Overflow => method_index::FAST_OVERFLOW };
        stats[which].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if matches!(fast, FastAutoderef::Fallback) { return; }
        let (slow, _, overflow) = method_autoderef_steps(self, receiver);
        let tys = &self.tcx.tys;
        let same = match fast {
            FastAutoderef::Overflow => overflow,
            FastAutoderef::Steps(fast) => !overflow && slow.len() == fast.len() && slow.iter().zip(fast.iter()).all(|(s, f)| !s.bad_ty && !s.self_ty_is_opaque
                && s.autoderefs == f.autoderefs as usize && s.unsize == f.unsize && s.from_unsafe_deref == f.from_unsafe_deref
                && tys.erase_regions(s.self_ty) == tys.erase_regions(f.self_ty)),
            FastAutoderef::Fallback => true,
        };
        if !same {
            let show = |t: TyId| ty_to_diag_string(self.prog, self.tcx, t);
            let fast = match fast { FastAutoderef::Steps(f) => f.iter().map(|f| format!("{}/{}/{}/{}", show(f.self_ty), f.autoderefs, f.unsize, f.from_unsafe_deref)).collect::<Vec<_>>().join(", "), _ => "overflow".into() };
            let slow = slow.iter().map(|s| format!("{}/{}/{}/{}", show(s.self_ty), s.autoderefs, s.unsize, s.from_unsafe_deref)).collect::<Vec<_>>().join(", ");
            panic!("RELAX_SOLVER_VERIFY: fast autoderef of `{}` differs from the canonical steps: fast [{fast}], canonical [{slow}] (overflow {overflow})", show(receiver));
        }
    }

    /// :1304-1450,1568-1723: at each autoderef step, try value, shared
    /// autoref, mutable autoref, then *mut-to-*const. Inherent picks precede
    /// extension picks at each receiver adjustment, never across adjustments.
    pub(super) fn pick_all_method(&mut self, expr: ExprId, receiver: TyId, name: Sym, lo: u32) -> Result<Option<Pick>, ()> {
        let receiver = self.normalize_body_type(receiver);
        self.cx.state.impl_read.set(true);
        let fast = if self.tcx.method_index.fast_autoderef { try_fast_autoderef_steps(self, receiver) } else { FastAutoderef::Fallback };
        if self.tcx.method_index.verify { self.verify_fast_autoderef(receiver, &fast); }
        let mut steps = match fast {
            FastAutoderef::Overflow => { self.err(lo, "E0055: reached the recursion limit while auto-dereferencing".into()); return Err(()); }
            // (no step has an error or inference variable: no bad type to report)
            FastAutoderef::Steps(steps) => ProbeSteps::Fast(steps),
            FastAutoderef::Fallback => {
                let (steps, original, overflow) = method_autoderef_steps(self, receiver);
                if overflow { self.err(lo, "E0055: reached the recursion limit while auto-dereferencing".into()); return Err(()); }
                // probe.rs:473-563: an unresolved final autoderef type is an error,
                // with the 2015 raw-pointer compatibility lint (rustc 1.97 has no diverging-variable exception).
                if let Some(step) = steps.last().filter(|s| s.bad_ty) {
                    let (ty, _) = method_response::probe_instantiate_query_response(&self.infcx, self.prog, &self.param_env, &original, &step.response).expect("bad autoderef response");
                    let edition = self.prog.crates[self.prog.mods[self.module as usize].krate as usize].edition;
                    if step.from_unsafe_deref && edition < 2018 {
                        crate::lint::emit(self.prog, self.b.def, &crate::lint::TYVAR_BEHIND_RAW_POINTER, self.file, lo, "type annotations needed");
                    } else {
                        if !self.infcx.tainted_by_errors() && !self.tcx.tys.has_error(ty) { let (r, t) = (self.ty_str(receiver), self.ty_str(ty)); self.err(lo, format!("E0282: type annotations needed for method receiver (the receiver `{r}` dereferences to `{t}`, still unknown)")); }
                        self.eq(ty, self.tcx.tys.error);
                        return Err(());
                    }
                }
                ProbeSteps::Canonical(steps, original)
            }
        };
        let snapshot = self.start_snapshot();
        // probe.rs:566: all generalized candidate variables and query replay
        // assignments live only for this probe. Confirmation recomputes autoderef.
        let inherent = match &mut steps {
            ProbeSteps::Fast(steps) => self.assemble_inherent_candidates(steps.iter().map(|s| s.self_ty), name),
            ProbeSteps::Canonical(steps, _) => {
                for step in steps.iter_mut() { step.self_ty = method_response::generalize_response(&self.infcx, &step.response); }
                self.assemble_inherent_candidates(steps.iter().map(|s| s.self_ty), name)
            }
        };
        let steps = &steps;
        let len = match steps { ProbeSteps::Fast(s) => s.len(), ProbeSteps::Canonical(s, _) => s.len() };
        // (asked for at the first receiver adjustment whose inherent candidates do not apply)
        let mut extension: Option<Vec<Candidate>> = None;
        // probe.rs pick_core: stable methods first, the unstable ones only when no stable one
        // applies (shellexpand's own `as_str` trait method, not the unstable inherent `str::as_str`)
        let mut search = |stable_only: bool| -> Result<Option<_>, ()> {
            for i in 0..len {
                // a fast step is its own type with nothing to replay (no opaque step either:
                // consider_probe reads no step)
                let (self_ty, obligations, autoderefs, unsize, candidate_steps, original): (TyId, Vec<Goal>, usize, bool, &[CandidateStep], &[GenericArg]) = match steps {
                    ProbeSteps::Fast(s) => {
                        let step = s[i];
                        if step.from_unsafe_deref { continue; }
                        (step.self_ty, Vec::new(), step.autoderefs as usize, step.unsize, &[], &[])
                    }
                    ProbeSteps::Canonical(s, original) => {
                        let step = &s[i];
                        if step.from_unsafe_deref || self.tcx.tys.has_error(step.self_ty) { continue; }
                        let (self_ty, obligations) = method_response::probe_instantiate_query_response(&self.infcx, self.prog, &self.param_env, original, &step.response).expect("applicable autoderef response");
                        (self_ty, obligations, step.autoderefs, step.unsize, s, original)
                    }
                };
                for adjustment in 0..4 {
                    if unsize && adjustment == 0 { continue; }
                    let receiver = match adjustment {
                        0 => self_ty,
                        1 | 2 => self.tcx.tys.intern(TyKind::Ref(adjustment == 2, self_ty, crate::types::RegionId::ERASED)),
                        _ => match self.tcx.tys.kind(self_ty) { TyKind::Ptr(true, t) => self.tcx.tys.intern(TyKind::Ptr(false, *t)), _ => continue },
                    };
                    for extensions in [false, true] {
                        let candidates: &[Candidate] = if extensions { extension.get_or_insert_with(|| self.assemble_extension_candidates(name)) } else { &inherent };
                        if let Some(candidate) = self.consider_candidates(receiver, candidates, candidate_steps, original, &obligations, lo, stable_only)? {
                            let (autoderefs, autoref) = if adjustment == 0 {
                                match self.tcx.tys.kind(self_ty) {
                                    TyKind::Ref(m, _, _) => (autoderefs + 1, if *m { 2 } else { 1 }),
                                    _ => (autoderefs, 0),
                                }
                            } else { (autoderefs, if adjustment == 3 { 0 } else { adjustment }) };
                            return Ok(Some((candidate, autoderefs, autoref, unsize, adjustment == 3)));
                        }
                    }
                }
            }
            Ok(None)
        };
        let result = match search(true) { Ok(None) => search(false), found => found };
        self.rollback_to(snapshot);
        let Some((mut candidate, autoderefs, autoref, unsize, const_ptr)) = result? else { return Ok(None); };
        let mut adjusted = self.shallow(receiver);
        for step in 0..autoderefs {
            // the steps were computed by the solver's overloaded_deref_ty (an opaque type of the
            // function being defined derefs through its item bounds there)
            adjusted = match self.deref_step(expr.0, step, adjusted) {
                Some(next) => next,
                None => overloaded_deref_ty(&self.infcx, self.prog, &self.param_env, self.infcx.deeply_resolve_ignoring_regions(adjusted)).expect("confirmed autoderef step"),
            };
        }
        if unsize { let TyKind::Array(element, _) = self.tcx.tys.kind(adjusted) else { panic!("unsize method receiver"); }; adjusted = self.tcx.tys.intern(TyKind::Slice(*element)); }
        // confirm.rs fresh_receiver_args reconstructs object and trait picks;
        // only a where-clause pick retains the caller's original predicate.
        match candidate.kind {
            CandidateKind::ObjectCandidate(_) => {
                let parent = self.prog.def(candidate.item).parent;
                if !self.tcx.dyn_compatibility_violations(self.prog, parent).is_empty() || self.tcx.tys.has_error(adjusted) {
                    self.err(lo, "E0038: trait is not dyn compatible".into()); return Err(());
                }
                candidate.kind = CandidateKind::ObjectCandidate(self.extract_existential_trait_ref(adjusted, parent));
            }
            _ => {}
        }
        if autoref != 0 { adjusted = self.tcx.tys.intern(TyKind::Ref(autoref == 2, adjusted, self.infcx.next_region_var())); }
        if const_ptr { let TyKind::Ptr(_, ty) = self.tcx.tys.kind(adjusted) else { unreachable!() }; adjusted = self.tcx.tys.intern(TyKind::Ptr(false, *ty)); }
        let sig = self.tcx.fn_sig(self.prog, candidate.item).expect("picked method");
        let Some((self_ty, args, goals)) = self.consider_probe(&candidate, sig, adjusted, &[], &[], &[], false) else { panic!("applicable method became inapplicable"); };
        for goal in goals { self.register_goal(goal, lo); }
        let imp = match candidate.kind { CandidateKind::InherentImplCandidate(imp) => imp, _ => NO_DEF };
        Ok(Some(Pick { item: candidate.item, imp, self_ty, autoderefs, autoref, args }))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fast_steps_stay_inline_up_to_four_then_spill_in_order() {
        let step = |i: u32| FastStep { self_ty: TyId(i), autoderefs: i, unsize: i % 2 == 1, from_unsafe_deref: i > 2 };
        let mut steps = FastSteps::new();
        assert!(steps.is_empty());
        for n in 1..=20 {
            steps.push(step(n - 1));
            assert_eq!(steps.heap.capacity() == 0, n <= 4, "{n} steps");
            assert_eq!(*steps, *(0..n).map(step).collect::<Vec<_>>());
        }
    }

    use super::*;

    fn source(text: &str) -> (Program, Tcx) { source_in(text, 2021) }
    fn source_in(text: &str, edition: u16) -> (Program, Tcx) {
        let path = std::env::temp_dir().join(format!("relax-chk3-probe-{}-{}.rs", std::process::id(), crate::conc::thread_id()));
        std::fs::write(&path, text).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("probe", path.to_str().unwrap(), edition, cfg, vec![]).unwrap();
        prog.resolve_imports();
        let mut tcx = Tcx::new(); tcx.collect(&prog); tcx.publish_collected();
        std::fs::remove_file(path).unwrap();
        (prog, tcx)
    }
    fn named(prog: &Program, name: &str) -> DefId {
        (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name).unwrap()
    }
    /// The type errors of fn `name`: each fn below returns the type only the right method has.
    fn errors(prog: &Program, tcx: &Tcx, name: &str) -> Vec<String> { tcx.typeck(prog, named(prog, name)).errors.to_vec() }
    const CORE: &str = "#![no_std]\n#[lang = \"sized\"] pub trait Sized {}\n#[lang = \"deref\"] pub trait Deref { #[lang = \"deref_target\"] type Target: ?Sized; fn deref(&self) -> &Self::Target; }\n";

    /// The method picked at each call of fn `name` (expr, method, derefs, autoref) and its errors.
    fn picks(prog: &Program, tcx: &Tcx, name: &str) -> (Vec<(u32, DefId, u32, u8)>, Vec<String>) {
        let body = tcx.typeck(prog, named(prog, name));
        (body.methods.as_slice().iter().map(|(e, m)| (*e, m.def, m.derefs, m.autoref)).collect(), body.errors.to_vec())
    }
    fn impl_of(prog: &Program, method: &str) -> DefId { prog.def(named(prog, method)).parent }

    /// The inherent index keeps the probe's visibility and ambiguity: a private inherent method of
    /// another module is no candidate there (a visible trait method of that name wins), a
    /// `pub(super)` one is one in the parent, two visible inherent methods are E0034. Probing
    /// `m` lowers the signatures of the items called `m` only.
    #[test]
    fn method_index_inherent_visibility_ambiguity_and_lazy_sigs() {
        let (prog, tcx) = source(&format!("{CORE}\
            pub struct S;\n\
            mod a {{ impl super::S {{ fn hidden(&self) -> u8 {{ 1 }} pub(super) fn near(&self) -> u8 {{ 2 }} pub fn unused_a(&self) -> u32 {{ 0 }} }} }}\n\
            impl S {{ pub fn m(&self) -> u8 {{ 3 }} pub fn unused_b(&self) -> u64 {{ 0 }} pub fn twice(&self) -> u8 {{ 4 }} }}\n\
            mod b {{ impl super::S {{ pub fn twice(&self) -> u8 {{ 5 }} }} }}\n\
            pub trait Tr {{ fn hidden(&self) -> u16; }}\n\
            impl Tr for S {{ fn hidden(&self) -> u16 {{ 6 }} }}\n\
            pub fn calls_m(s: &S) -> u8 {{ s.m() }}\n\
            pub fn trait_wins(s: &S) -> u16 {{ s.hidden() }}\n\
            pub fn parent_sees_pub_super(s: &S) -> u8 {{ s.near() }}\n\
            pub fn ambiguous(s: &S) -> u8 {{ s.twice() }}\n"));
        let (unused_a, unused_b) = (named(&prog, "unused_a"), named(&prog, "unused_b"));
        let (m, e) = picks(&prog, &tcx, "calls_m");
        assert!(e.is_empty(), "calls_m: {e:?}");
        assert_eq!(m.iter().map(|p| p.1).collect::<Vec<_>>(), [named(&prog, "m")], "`s.m()` is the inherent `m`");
        assert!(!tcx.signature_lowered(unused_a) && !tcx.signature_lowered(unused_b), "indexing S's inherent items lowers no signature of an item not called `m`");
        let (m, e) = picks(&prog, &tcx, "trait_wins");
        assert!(e.is_empty(), "trait_wins: {e:?}");
        assert_eq!(prog.def(m[0].1).parent, named(&prog, "Tr"), "the private inherent `hidden` of mod a is invisible here: the trait's wins");
        let (m, e) = picks(&prog, &tcx, "parent_sees_pub_super");
        assert!(e.is_empty() && m[0].1 == named(&prog, "near"), "a pub(super) inherent method is visible in the parent: {e:?}");
        let e = errors(&prog, &tcx, "ambiguous");
        assert!(e.iter().any(|e| e.contains("E0034")), "two visible inherent `twice` methods are ambiguous: {e:?}");
        assert!(!tcx.signature_lowered(unused_a) && !tcx.signature_lowered(unused_b), "no probe lowered an unused method's signature");
    }

    /// The traits a probe reads: the module's (an import in a child module), the implemented trait
    /// inside its impl (not imported there), none in a module that imports nothing; and the
    /// trait's `#[rustc_skip_during_method_dispatch(array)]` by the call's edition (2018 skips the
    /// array's impl for the autoref'd one, 2021 takes it).
    #[test]
    fn method_index_module_scope_enclosing_impl_and_edition_skip_dispatch() {
        let text = format!("{CORE}\
            pub struct S;\n\
            pub mod inner {{ pub trait Hidden {{ fn hid(&self) -> u8; fn other(&self) -> u8; }} }}\n\
            impl inner::Hidden for S {{ fn hid(&self) -> u8 {{ 1 }} fn other(&self) -> u8 {{ self.hid() }} }}\n\
            pub mod user {{ use super::inner::Hidden; pub fn via_use(s: &super::S) -> u8 {{ s.hid() }} }}\n\
            pub fn not_in_scope(s: &S) -> u8 {{ s.hid() }}\n\
            #[rustc_skip_during_method_dispatch(array)] pub trait Skip {{ fn take(self) -> u8; }}\n\
            impl Skip for [u8; 2] {{ fn take(self) -> u8 {{ 1 }} }}\n\
            impl<'a> Skip for &'a [u8; 2] {{ fn take(self) -> u8 {{ 2 }} }}\n\
            pub fn by_edition(a: [u8; 2]) -> u8 {{ a.take() }}\n");
        let (prog, tcx) = source(&text);
        let (m, e) = picks(&prog, &tcx, "via_use");
        assert!(e.is_empty() && m[0].1 == named(&prog, "hid"), "an imported trait's method: {e:?}");
        let other = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.name(d) == "other" && prog.def(prog.def(d).parent).kind == DefKind::Impl).unwrap();
        let body = tcx.typeck(&prog, other);
        assert!(body.errors.is_empty(), "the implemented trait is in scope in its impl: {:?}", body.errors);
        assert_eq!(body.methods.as_slice().len(), 1, "`self.hid()` resolves inside the impl");
        assert!(errors(&prog, &tcx, "not_in_scope").iter().any(|e| !e.is_empty()), "Hidden is not in scope at the crate root");
        // (the pick is the trait's `take`: its autoref says which impl's receiver it took)
        let skip = |prog: &Program, tcx: &Tcx| { let (m, e) = picks(prog, tcx, "by_edition"); assert!(e.is_empty(), "{e:?}"); (m[0].1, m[0].3) };
        let take = named(&prog, "take");
        assert_eq!(skip(&prog, &tcx), (take, 0), "2021: the array's impl, by value");
        let (prog, tcx) = source_in(&text, 2018);
        assert_eq!(skip(&prog, &tcx), (take, 1), "2018: the array's impl is skipped for the reference's, by autoref");
        assert_eq!(tcx.method_index.skip_dispatch_bits(&prog, named(&prog, "Skip")), method_index::SKIP_KNOWN | method_index::SKIP_ARRAY);
    }

    /// The fast autoderef path takes the canonical path's steps (checked step for step with
    /// verify on) and picks what it picks (a context with the fast path off), for built-in
    /// derefs, an array unsize, a raw pointer, an overloaded Deref, a generic ADT and a `Deref`
    /// parameter and a receiver with a region variable; a Deref impl only for `'static` and a
    /// receiver with a type inference variable go the canonical way.
    #[test]
    fn fast_concrete_autoderef_parity_with_slow_path_and_lifetime_deref_fallback() {
        let text = format!("{CORE}\
            pub struct Inner; impl Inner {{ pub fn method(&self) -> u8 {{ 1 }} }}\n\
            pub struct S; impl S {{ pub fn m(&self) -> u8 {{ 1 }} }}\n\
            pub struct MyBox(Inner);\n\
            impl Deref for MyBox {{ type Target = Inner; fn deref(&self) -> &Inner {{ &self.0 }} }}\n\
            pub struct Wrap<T>(T); impl<T> Wrap<T> {{ pub fn wm(&self) -> u8 {{ 1 }} }}\n\
            pub fn mk<T>() -> Wrap<T> {{ loop {{}} }}\n\
            pub struct StaticRef<'a>(&'a Inner);\n\
            impl Deref for StaticRef<'static> {{ type Target = Inner; fn deref(&self) -> &Inner {{ self.0 }} }}\n\
            pub trait L {{ fn l(&self) -> u8; }} impl L for [u8] {{ fn l(&self) -> u8 {{ 1 }} }}\n\
            pub trait P {{ fn pm(self) -> u8; }} impl P for *const S {{ fn pm(self) -> u8 {{ 1 }} }}\n\
            pub fn by_ref(s: &S) -> u8 {{ s.m() }}\n\
            pub fn ref_mut_ref(s: &&mut S) -> u8 {{ s.m() }}\n\
            pub fn array_unsize(a: &[u8; 4]) -> u8 {{ a.l() }}\n\
            pub fn raw(p: *const S) -> u8 {{ p.pm() }}\n\
            pub fn overloaded(b: &MyBox) -> u8 {{ b.method() }}\n\
            pub fn generic<T>(w: &Wrap<T>) -> u8 {{ w.wm() }}\n\
            pub fn bounded<T: Deref<Target = Inner>>(t: &T) -> u8 {{ t.method() }}\n\
            pub fn missing(s: &S) -> u8 {{ s.nothing() }}\n\
            pub fn static_only<'a>(r: StaticRef<'a>) -> u8 {{ r.method() }}\n\
            pub fn infer_var() -> u8 {{ let w = mk(); let r = w.wm(); let _: Wrap<u32> = w; r }}\n\
            pub fn local_ref(s: S) -> u8 {{ let r = &s; r.m() }}\n");
        fast_autoderef_parity(&text, &[("by_ref", true), ("ref_mut_ref", true), ("array_unsize", true), ("raw", true), ("overloaded", true),
            ("generic", true), ("bounded", true), ("missing", true), ("static_only", false), ("infer_var", false), ("local_ref", true)]);
    }

    /// Each fn `(name, fast)` of `text`, with verify on: the fast path applies (or falls back),
    /// it picks what a context with the fast path off picks, and only `missing` has errors.
    fn fast_autoderef_parity(text: &str, cases: &[(&str, bool)]) {
        let (prog, mut tcx) = source(text);
        tcx.method_index.verify = true;
        let (slow_prog, mut slow) = source(text);
        slow.method_index.fast_autoderef = false;
        let stats = |tcx: &Tcx| tcx.method_index.fast_stats.each_ref().map(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        for &(name, fast) in cases {
            let before = stats(&tcx);
            let got = picks(&prog, &tcx, name);
            let after = stats(&tcx);
            let (took_fast, fell_back) = (after[method_index::FAST_STEPS] - before[method_index::FAST_STEPS], after[method_index::FAST_FALLBACK] - before[method_index::FAST_FALLBACK]);
            if fast { assert!(took_fast > 0 && fell_back == 0, "{name}: the fast path applies (fast {took_fast}, fallback {fell_back})"); }
            else { assert!(fell_back > 0, "{name}: the canonical path decides (fast {took_fast}, fallback {fell_back})"); }
            assert_eq!(got, picks(&slow_prog, &slow, name), "{name}: the same picks and errors with the fast path off");
            assert_eq!(got.1.is_empty(), name != "missing", "{name}: {:?}", got.1);
        }
        assert_eq!(stats(&slow)[method_index::FAST_STEPS], 0, "the context with the fast path off took none");
    }

    /// A region variable keeps a receiver on the fast path: `&'?r S` derefs built in, an
    /// overloaded `Deref` of `Guard<'?r, S>` to `S` and of `RefGuard<'?r, S>` to `&'?r S` (the
    /// outer variable, no new one) leave nothing behind, and `Wrap<&'?r S>` is no `Deref` in one
    /// index load.
    #[test]
    fn fast_autoderef_re_infer_ref_and_guard_targets_stay_fast() {
        let text = format!("{CORE}\
            pub struct S; impl S {{ pub fn m(&self) -> u8 {{ 1 }} }}\n\
            pub struct Guard<'a, T>(&'a T);\n\
            impl<'a, T> Deref for Guard<'a, T> {{ type Target = T; fn deref(&self) -> &T {{ self.0 }} }}\n\
            pub struct RefGuard<'a, T>(&'a T);\n\
            impl<'a, T> Deref for RefGuard<'a, T> {{ type Target = &'a T; fn deref(&self) -> &&'a T {{ &self.0 }} }}\n\
            pub struct Wrap<T>(T); impl<T> Wrap<T> {{ pub fn wm(&self) -> u8 {{ 1 }} }}\n\
            pub fn local_ref(s: S) -> u8 {{ let r = &s; r.m() }}\n\
            pub fn guard(s: S) -> u8 {{ let g = Guard(&s); g.m() }}\n\
            pub fn ref_guard(s: S) -> u8 {{ let rg = RefGuard(&s); rg.m() }}\n\
            pub fn wrap_ref(s: S) -> u8 {{ let w = Wrap(&s); w.wm() }}\n");
        fast_autoderef_parity(&text, &[("local_ref", true), ("guard", true), ("ref_guard", true), ("wrap_ref", true)]);
    }

    /// An overloaded deref that constrains a region variable (`StaticRef<'?r>` against an impl
    /// for `'static`, `Pair<'?r1, '?r2>` against one for `Pair<'a, 'a>`) or makes a new one (an
    /// HRTB bound's `&'a Inner` target, which would dangle after the probe) falls back.
    #[test]
    fn fast_autoderef_re_infer_constrained_and_hrtb_deref_fall_back() {
        let text = format!("{CORE}\
            pub struct Inner; impl Inner {{ pub fn method(&self) -> u8 {{ 1 }} }}\n\
            pub struct StaticRef<'a>(&'a Inner);\n\
            impl Deref for StaticRef<'static> {{ type Target = Inner; fn deref(&self) -> &Inner {{ self.0 }} }}\n\
            pub struct Pair<'a, 'b>(&'a Inner, &'b Inner);\n\
            impl<'a> Deref for Pair<'a, 'a> {{ type Target = Inner; fn deref(&self) -> &Inner {{ self.0 }} }}\n\
            pub fn static_ref(inner: Inner) -> u8 {{ let r = StaticRef(&inner); r.method() }}\n\
            pub fn pair(a: Inner, b: Inner) -> u8 {{ let p = Pair(&a, &b); p.method() }}\n\
            pub fn hrtb_deref<T>(x: T) -> u8 where for<'a> T: Deref<Target = &'a Inner> {{ x.method() }}\n");
        fast_autoderef_parity(&text, &[("static_ref", false), ("pair", false), ("hrtb_deref", false)]);
    }

    /// The indexes follow the impl tables and scopes: an inherent impl taken out (a refused
    /// reload) is gone from the next probe, collected again it is back, and a bodies publish
    /// drops the module trait indexes.
    #[test]
    fn method_index_live_reload_invalidates_inherent_and_module_traits() {
        let (prog, mut tcx) = source(&format!("{CORE}\
            pub struct S; impl S {{ pub fn a(&self) -> u8 {{ 1 }} }}\n\
            impl S {{ pub fn b(&self) -> u16 {{ 2 }} }}\n\
            pub mod m {{ pub trait T {{ fn t(&self) -> u8; }} impl T for super::S {{ fn t(&self) -> u8 {{ 3 }} }} }}\n\
            use m::T;\n\
            pub fn calls_b(s: &S) -> u16 {{ s.b() }}\n\
            pub fn calls_t(s: &S) -> u8 {{ s.t() }}\n"));
        let key = crate::tcx::TyKey::Adt(named(&prog, "S"));
        let (b, imp_b) = (named(&prog, "b"), impl_of(&prog, "b"));
        let b_sym = prog.def(b).name;
        let items_b = |tcx: &Tcx| tcx.method_index.with_inherent(tcx, &prog, key, b_sym, |items| items.iter().map(|e| e.item).collect::<Vec<_>>());
        assert!(errors(&prog, &tcx, "calls_b").is_empty() && errors(&prog, &tcx, "calls_t").is_empty());
        assert_eq!(items_b(&tcx), [b]);
        assert_eq!(tcx.method_index.populated(), (true, true), "the probes built the inherent and module indexes");
        tcx.uncollect_impls(&[imp_b]);
        assert_eq!(tcx.method_index.populated(), (false, false), "taking an impl out drops every index");
        assert!(items_b(&tcx).is_empty(), "the removed impl's `b` is gone");
        assert!(errors(&prog, &tcx, "calls_b").iter().any(|e| !e.is_empty()), "`s.b()` has no method once its impl is gone");
        let errs = tcx.collect_added(&prog, &[imp_b, b], false);
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(items_b(&tcx), [b], "collected again, `b` is back");
        assert!(errors(&prog, &tcx, "calls_b").is_empty(), "`s.b()` resolves again");
        assert!(errors(&prog, &tcx, "calls_t").is_empty());
        assert_eq!(tcx.method_index.populated(), (true, true));
        tcx.publish_file_bodies(&[0]);
        assert_eq!(tcx.method_index.populated(), (true, false), "a bodies publish drops the module trait indexes only");
        assert!(errors(&prog, &tcx, "calls_t").is_empty(), "and the next probe builds them again");
    }

    /// The traits in scope are read when a receiver adjustment's inherent candidates do not
    /// apply, in the order the probe always had: an inherent method wins over a trait's at the
    /// same adjustment, a trait-only method is still found, and a trait method that takes the
    /// receiver by value still wins over an inherent one that needs an autoref.
    #[test]
    fn chk3_probe_inherent_beats_extension_without_scanning_traits() {
        let (prog, tcx) = source(&format!("{CORE}\
            pub struct S; impl S {{ pub fn m(self) -> u8 {{ 1 }} }}\n\
            pub trait T {{ fn m(self) -> u16; fn only(self) -> u32; }}\n\
            impl T for S {{ fn m(self) -> u16 {{ 2 }} fn only(self) -> u32 {{ 3 }} }}\n\
            pub fn inherent_first(s: S) -> u8 {{ s.m() }}\n\
            pub fn trait_only(s: S) -> u32 {{ s.only() }}\n\
            pub fn not_the_trait(s: S) -> u16 {{ s.m() }}\n\
            pub struct R; impl R {{ pub fn p(&self) -> u8 {{ 1 }} }}\n\
            pub trait P {{ fn p(self) -> u16; }}\n\
            impl P for R {{ fn p(self) -> u16 {{ 2 }} }}\n\
            pub fn by_value_first(r: R) -> u16 {{ r.p() }}\n\
            pub fn through_a_reference(r: &R) -> u8 {{ r.p() }}\n"));
        for name in ["inherent_first", "trait_only", "by_value_first", "through_a_reference"] {
            let e = errors(&prog, &tcx, name);
            assert!(e.is_empty(), "{name}: {e:?}");
        }
        assert!(!errors(&prog, &tcx, "not_the_trait").is_empty(), "`s.m()` is the inherent method (u8), not the trait's (u16)");
    }

    #[test]
    fn shared_trait_borrow_precedes_inherent_mutable_borrow() {
        let (prog, tcx) = source(&format!("{CORE}\
            pub struct S; impl S {{ pub fn read(&mut self) -> u8 {{ 1 }} }}\n\
            pub trait Read {{ fn read(&self) -> u16; }}\n\
            impl Read for S {{ fn read(&self) -> u16 {{ 2 }} }}\n\
            pub fn owned(mut s: S) -> u16 {{ s.read() }}\n\
            pub fn shared(s: &S) -> u16 {{ s.read() }}\n\
            pub fn exclusive(s: &mut S) -> u8 {{ s.read() }}\n"));
        let tr = named(&prog, "Read");
        for (name, parent, derefs, borrow) in [
            ("owned", tr, 0, 1), ("shared", tr, 1, 1), ("exclusive", impl_of(&prog, "read"), 1, 2),
        ] {
            let (methods, errors) = picks(&prog, &tcx, name);
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let &[(_, method, d, b)] = methods.as_slice() else { panic!("{name}: {methods:?}") };
            assert_eq!((prog.def(method).parent, d, b), (parent, derefs, borrow), "{name}");
        }
    }

    /// A receiver with no `Deref` candidate asks the solver nothing, and one with an impl still
    /// dereferences through it.
    #[test]
    fn chk3_probe_deref_fast_reject_respects_custom_deref_impl() {
        let (prog, tcx) = source(&format!("{CORE}\
            pub struct Inner; impl Inner {{ pub fn method(&self) -> u8 {{ 1 }} }}\n\
            pub struct MyBox(Inner);\n\
            impl Deref for MyBox {{ type Target = Inner; fn deref(&self) -> &Inner {{ &self.0 }} }}\n\
            pub struct Plain; impl Plain {{ pub fn here(&self) -> u8 {{ 2 }} }}\n\
            pub struct Wrap<T>(T);\n\
            pub fn through_the_box(b: MyBox) -> u8 {{ b.method() }}\n\
            pub fn through_a_reference(b: &MyBox) -> u8 {{ b.method() }}\n\
            pub fn no_deref(p: Plain) -> u8 {{ p.here() }}\n\
            pub fn four_steps(p: &&&Plain) -> u8 {{ p.here() }}\n\
            pub fn past_the_inline_steps(p: &&&&&&Plain) -> u8 {{ p.here() }}\n\
            pub fn missing(p: Plain) -> u8 {{ p.method() }}\n\
            pub fn bounded<T: Deref<Target = Inner>>(t: T) -> u8 {{ t.method() }}\n"));
        let tys = &tcx.tys;
        let env = ParamEnvId::EMPTY;
        let adt = |name: &str| tys.intern(TyKind::Adt(named(&prog, name), tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
        assert!(!may_implement_deref(&tcx, env, tys.f64_), "f64 has no Deref impl");
        assert!(!may_implement_deref(&tcx, env, tys.unit), "() has none");
        assert!(!may_implement_deref(&tcx, env, adt("Plain")), "Plain has none");
        assert!(may_implement_deref(&tcx, env, adt("MyBox")), "MyBox has one");
        let bounded = named(&prog, "bounded");
        let param = tcx.fn_sig(&prog, bounded).unwrap().params(&tcx.tys)[0];
        assert!(may_implement_deref(&tcx, tcx.param_env_id(&prog, bounded), param), "a parameter may be bounded by Deref");
        assert!(may_implement_deref(&tcx, tcx.param_env_id(&prog, bounded), adt("Plain")), "a caller bound on Deref is left to the solver");
        // the answer the solver gives is the one the reject stands for
        let infcx = crate::infer::InferCtxt::new(&tcx, crate::tcx::TypingMode::PostAnalysis, Default::default());
        assert_eq!(overloaded_deref_ty(&infcx, &prog, &env, adt("Plain")), None);
        assert_eq!(overloaded_deref_ty(&infcx, &prog, &env, tys.f64_), None);
        assert_eq!(overloaded_deref_ty(&infcx, &prog, &env, adt("MyBox")), Some(adt("Inner")));
        for name in ["through_the_box", "through_a_reference", "no_deref", "four_steps", "past_the_inline_steps", "bounded"] {
            let e = errors(&prog, &tcx, name);
            assert!(e.is_empty(), "{name}: {e:?}");
        }
        assert!(!errors(&prog, &tcx, "missing").is_empty(), "Plain has no `method` and nothing to dereference to");
    }

    /// A probed candidate's receiver parameter and return type are instantiated on their own:
    /// a late-bound lifetime of the method, a higher-ranked parameter and an associated return
    /// type match and normalize as they did through the signature's fn pointer.
    #[test]
    fn chk3_probe_zero_intern_preserves_hrtb_self_and_assoc_ret() {
        let (prog, tcx) = source(&format!("{CORE}\
            pub trait Out {{ type O; }}\n\
            impl Out for u8 {{ type O = u16; }}\n\
            pub struct S<T>(T);\n\
            impl<T: Out> S<T> {{\n\
                pub fn f<'a>(&'a self) -> T::O {{ loop {{}} }}\n\
                pub fn get_mut<'a>(&'a mut self) -> &'a mut T {{ &mut self.0 }}\n\
                pub fn hr<'a>(&'a self, g: for<'x> fn(&'x u8) -> &'x u8) -> &'a T {{ &self.0 }}\n\
                pub fn by_fn(self: for<'x> fn(&'x u8) -> &'x u8) -> u8 {{ 0 }}\n\
            }}\n\
            pub fn assoc_ret(s: &S<u8>) -> u16 {{ s.f() }}\n\
            pub fn assoc_ret_by_value(s: S<u8>) -> u16 {{ s.f() }}\n\
            pub fn mut_receiver(s: &mut S<u8>) -> &mut u8 {{ s.get_mut() }}\n\
            pub fn mut_autoref(mut s: S<u8>) -> u8 {{ *s.get_mut() }}\n\
            pub fn wrong_ret(s: &S<u8>) -> u8 {{ s.f() }}\n\
            pub fn higher_ranked<'s>(s: &'s S<u8>, g: for<'x> fn(&'x u8) -> &'x u8) -> &'s u8 {{ s.hr(g) }}\n\
            pub fn unbounded(s: &S<u32>) {{ s.f(); }}\n"));
        for name in ["assoc_ret", "assoc_ret_by_value", "higher_ranked", "mut_receiver", "mut_autoref"] {
            let e = errors(&prog, &tcx, name);
            assert!(e.is_empty(), "{name}: {e:?}");
        }
        assert!(!errors(&prog, &tcx, "wrong_ret").is_empty(), "`s.f()` is `<u8 as Out>::O`, which is u16");
        assert!(!errors(&prog, &tcx, "unbounded").is_empty(), "u32 is not Out: the impl's clause rejects the candidate");
    }
}
