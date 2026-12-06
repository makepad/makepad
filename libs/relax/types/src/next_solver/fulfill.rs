// ported from N:rustc_trait_selection/src/solve/fulfill.rs @8d1a764
// ported from N:rustc_trait_selection/src/traits/engine.rs @8d1a764
use super::*;
use crate::infer::InferCtxt;
use crate::program::Program;

/// rustc_middle/src/traits/mod.rs ObligationCause: diagnostics retain the
/// initiating expression and its analysis owner across fulfillment retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObligationCause { pub span: u32, pub body_id: crate::program::DefId }
impl Default for ObligationCause {
    fn default() -> Self { Self { span: 0, body_id: crate::program::NO_DEF } }
}
#[derive(Clone, Debug)]
pub struct PredicateObligation { pub goal: Goal, pub recursion_depth: usize, pub cause: ObligationCause }
#[derive(Clone, Debug)]
pub enum NextSolverError { TrueError(PredicateObligation), Ambiguity(PredicateObligation), Overflow(PredicateObligation) }
#[derive(Default)]
struct ObligationStorage { pending: Vec<(PredicateObligation, Option<GoalStalledOn>)> }
pub struct FulfillmentCtxt { obligations: ObligationStorage, usable_in_snapshot: usize }
impl FulfillmentCtxt {
    pub fn new(infcx: &InferCtxt<'_>) -> Self { Self { obligations: Default::default(), usable_in_snapshot: infcx.num_open_snapshots() } }
    /// fulfill.rs:129-151: a goal the fast path proves is never added; one it finds stalled waits
    /// with its precise `stalled_on` (evaluate_root_goal tries the fast path again only then).
    pub fn register_predicate_obligation(&mut self, infcx: &InferCtxt<'_>, prog: &Program, obligation: PredicateObligation) {
        assert_eq!(self.usable_in_snapshot, infcx.num_open_snapshots());
        let span = infcx.origin_span.replace(obligation.cause.span);
        let fast = super::eval_ctxt::fast_path::compute_goal_fast_path(infcx, prog, &obligation.goal);
        infcx.origin_span.set(span);
        match fast {
            Some(r) if r.certainty.is_yes() => {}
            Some(r) => self.obligations.pending.push((obligation, r.stalled_on)),
            None => self.obligations.pending.push((obligation, None)),
        }
    }
    pub fn has_pending_obligations(&self) -> bool { !self.obligations.pending.is_empty() }

    /// Borrowed iterator over pending obligations in registration order (zero clones/allocs).
    pub fn pending_obligations_iter(&self) -> impl ExactSizeIterator<Item = &PredicateObligation> + DoubleEndedIterator {
        self.obligations.pending.iter().map(|(o, _)| o)
    }

    /// Consumes this context and yields pending obligations in registration order (zero clones/allocs).
    pub fn into_pending_obligations(self) -> impl ExactSizeIterator<Item = PredicateObligation> + DoubleEndedIterator {
        self.obligations.pending.into_iter().map(|(o, _)| o)
    }

    /// An owned snapshot of the pending obligations.
    pub fn pending_obligations(&self) -> Vec<PredicateObligation> {
        self.pending_obligations_iter().cloned().collect()
    }
    pub fn try_evaluate_obligations(&mut self, infcx: &InferCtxt<'_>, prog: &Program) -> Vec<NextSolverError> {
        assert_eq!(self.usable_in_snapshot, infcx.num_open_snapshots());
        let mut errors = Vec::new();
        loop {
            let mut any_changed = false;
            self.obligations.pending.retain_mut(|(obligation, stalled_on)| {
                infcx.origin_span.set(obligation.cause.span);
                let result = match infcx.evaluate_root_goal(prog, obligation.goal.clone(), stalled_on.as_ref()) {
                    Ok(result) => result,
                    Err(NoSolution) => { errors.push(NextSolverError::TrueError(obligation.clone())); return false; }
                };
                obligation.goal = result.goal;
                *stalled_on = result.stalled_on;
                if result.has_changed {
                    if obligation.recursion_depth >= infcx.recursion_limit(prog) {
                        errors.push(NextSolverError::Overflow(obligation.clone())); return false;
                    }
                    obligation.recursion_depth += 1; any_changed = true;
                }
                // Goals may depend on structural identity of their regions: the uniquification of
                // regions in MIR borrowck may make them fail. HIR typeck records them, unless the
                // fast path (which does not depend on region identity) proves them. (Relax's HIR
                // typeck has erased regions where rustc has region variables.)
                if result.certainty.is_yes() && infcx.in_hir_typeck
                    && obligation.goal.predicate.flags(&infcx.tcx.tys) & (crate::types::TypeFlags::HAS_NON_REGION_INFER.bits() | crate::types::TypeFlags::HAS_FREE_REGIONS.bits() | crate::types::TypeFlags::HAS_RE_ERASED.bits()) != 0
                    && !super::eval_ctxt::fast_path::goal_proven_by_fast_path_readonly(infcx, prog, &obligation.goal) {
                    infcx.push_hir_typeck_potentially_region_dependent_goal(obligation.clone());
                }
                !result.certainty.is_yes()
            });
            if !any_changed { break; }
        }
        errors
    }
    /// rustc `drain_stalled_obligations_for_coroutines`: the pending goals that wait for a coroutine of the body
    /// being type-checked (its witness is known once the body's MIR is built).
    pub fn drain_stalled_obligations_for_coroutines(&mut self, infcx: &InferCtxt<'_>) -> Vec<PredicateObligation> {
        if !matches!(infcx.typing_mode.get(), crate::tcx::TypingMode::Typeck { .. }) { return Vec::new(); }
        let is_coro = |s: &Option<GoalStalledOn>| {
            s.as_ref().is_some_and(|s| matches!(s.stalled_maybe_info.stalled_on_coroutines, crate::next_solver::StalledOnCoroutines::Yes))
        };
        if !self.obligations.pending.iter().any(|(_, s)| is_coro(s)) { return Vec::new(); }
        let mut stalled = Vec::new();
        let prev = std::mem::take(&mut self.obligations.pending);
        self.obligations.pending.reserve(prev.len());
        for (obligation, stalled_on) in prev {
            if is_coro(&stalled_on) { stalled.push(obligation); }
            else { self.obligations.pending.push((obligation, stalled_on)); }
        }
        stalled
    }
    pub fn evaluate_obligations_error_on_ambiguity(&mut self, infcx: &InferCtxt<'_>, prog: &Program) -> Vec<NextSolverError> {
        let mut errors = self.try_evaluate_obligations(infcx, prog);
        // fulfillment_error_for_stalled: an ambiguous goal that overflows when evaluated again is an overflow
        for (obligation, _) in std::mem::take(&mut self.obligations.pending) {
            let overflow = infcx.probe(|_| matches!(infcx.evaluate_root_goal(prog, obligation.goal.clone(), None), Ok(r) if r.certainty.is_overflow()));
            errors.push(if overflow { NextSolverError::Overflow(obligation) } else { NextSolverError::Ambiguity(obligation) });
        }
        errors
    }
}
pub struct ObligationCtxt<'a, 'tcx> { pub infcx: &'a InferCtxt<'tcx>, pub prog: &'a Program, pub engine: FulfillmentCtxt, pub cause: ObligationCause }
impl<'a, 'tcx> ObligationCtxt<'a, 'tcx> {
    pub fn new(infcx: &'a InferCtxt<'tcx>, prog: &'a Program) -> Self { Self { infcx, prog, engine: FulfillmentCtxt::new(infcx), cause: infcx.cause } }
    pub fn register_obligation(&mut self, goal: Goal) { self.engine.register_predicate_obligation(self.infcx, self.prog, PredicateObligation { goal, recursion_depth: 0, cause: self.cause }); }
    pub fn register_obligations(&mut self, goals: Vec<Goal>) { for goal in goals { self.register_obligation(goal); } }
    pub fn eq(&mut self, env: &ParamEnvId, a: TyId, b: TyId) -> Result<(), NoSolution> {
        let goals = self.infcx.at(self.prog, env.clone()).eq(a, b).map_err(|_| NoSolution)?;
        self.register_obligations(goals); Ok(())
    }
    pub fn normalize_ty(&mut self, env: &ParamEnvId, ty: TyId) -> TyId {
        let (ty, goals) = self.infcx.normalize_ty(self.prog, env, ty); self.register_obligations(goals); ty
    }
    pub fn normalize_predicate(&mut self, env: &ParamEnvId, p: &Predicate) -> Predicate {
        let (p, goals) = self.infcx.normalize_predicate(self.prog, env, p); self.register_obligations(goals); p
    }
    pub fn deeply_normalize_ty(&mut self, env: &ParamEnvId, ty: TyId) -> Result<TyId, NoSolution> {
        let ty = self.normalize_ty(env, ty);
        self.evaluate_obligations_error_on_ambiguity()?;
        Ok(self.infcx.deeply_resolve_ignoring_regions(ty))
    }
    pub fn deeply_normalize_predicate(&mut self, env: &ParamEnvId, p: &Predicate) -> Result<Predicate, NoSolution> {
        let p = self.normalize_predicate(env, p);
        self.evaluate_obligations_error_on_ambiguity()?;
        let mut resolver = crate::infer::resolve::DeepResolverIgnoringRegions::new(self.infcx);
        Ok(fold::fold_predicate(&self.infcx.tcx.tys, &p, &mut resolver))
    }
    pub fn evaluate_obligations_error_on_ambiguity(&mut self) -> Result<(), NoSolution> {
        if self.engine.evaluate_obligations_error_on_ambiguity(self.infcx, self.prog).is_empty() { Ok(()) } else { Err(NoSolution) }
    }
    /// rustc_trait_selection/src/traits/engine.rs (ObligationCtxt::try_evaluate_obligations).
    pub fn try_evaluate_obligations(&mut self) -> Vec<NextSolverError> { self.engine.try_evaluate_obligations(self.infcx, self.prog) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::build::pattern::tests::program;
    use crate::tcx::TypingMode;

    #[test]
    fn fulfill_nested_snapshots_zero_clone_commit_rollback_and_suspended_sized_order() {
        let (prog, tcx) = program(r#"#[lang = "sized"] trait Sized {}"#);
        let infcx = InferCtxt::new(&tcx, TypingMode::non_body_analysis(), Default::default());
        let sized = tcx.lang_items.get(crate::lang_items::LangItem::Sized).unwrap();
        let obligation = |ty, span| PredicateObligation {
            goal: Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&tcx.tys, sized, &[GenericArg::Type(ty)]) },
            cause: ObligationCause { span, ..Default::default() }, recursion_depth: 0,
        };
        let span = |o: &PredicateObligation| o.cause.span;
        let var = infcx.next_ty_var();
        let other = infcx.next_ty_var();
        let mut root = FulfillmentCtxt::new(&infcx);
        root.register_predicate_obligation(&infcx, &prog, obligation(other, 1));
        infcx.probe(|_| {
            let mut outer = FulfillmentCtxt::new(&infcx);
            outer.register_predicate_obligation(&infcx, &prog, obligation(other, 2));
            let snapshot = infcx.start_snapshot();
            let mut local = FulfillmentCtxt::new(&infcx);
            for (ty, pos) in [(other, 3), (other, 4), (var, 5), (other, 6), (other, 7)] {
                local.register_predicate_obligation(&infcx, &prog, obligation(ty, pos));
            }
            assert_eq!(local.pending_obligations_iter().len(), 5);
            assert!(local.pending_obligations_iter().map(span).eq(local.pending_obligations().iter().map(span)));
            assert!(local.pending_obligations_iter().rev().map(span).eq([7, 6, 5, 4, 3]));
            assert!(local.drain_stalled_obligations_for_coroutines(&infcx).is_empty());
            for (obligation, stall) in &mut local.obligations.pending {
                if matches!(span(obligation), 4 | 6) {
                    stall.as_mut().unwrap().stalled_maybe_info.stalled_on_coroutines = StalledOnCoroutines::Yes;
                }
            }
            let drained = local.drain_stalled_obligations_for_coroutines(&infcx);
            assert!(drained.iter().map(span).eq([4, 6]));
            assert!(local.pending_obligations_iter().map(span).eq([3, 5, 7]));

            let crate::types::TyKind::Infer(vid) = *tcx.tys.kind(var) else { unreachable!() };
            infcx.inner.borrow_mut().type_variables().instantiate(vid, tcx.tys.u32_);
            infcx.commit_from(snapshot);
            for obligation in local.into_pending_obligations() {
                outer.register_predicate_obligation(&infcx, &prog, obligation);
            }
            // The re-registered Sized goal at span 5 now succeeds on the fast path.
            assert!(outer.pending_obligations_iter().map(span).eq([2, 3, 7]));
        });
        assert_eq!(infcx.shallow_resolve(var), var);
        assert!(root.into_pending_obligations().map(|o| o.cause.span).eq([1]));
    }
}
