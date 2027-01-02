// ported from N:rustc_trait_selection/src/solve/normalize.rs @8d1a764
use super::*;
use crate::infer::{InferCtxt, resolve::DeepVariableResolver};
use crate::program::Program;
use crate::types::{TypeFlags, Types, TyKind, UniverseIndex};
use crate::types::fold::{TypeFolder, super_fold_ty, super_fold_const};
use crate::consts::{ConstKind, IsRigid};
use super::placeholder::BoundVarReplacer;

#[inline]
pub(crate) fn norm_bail_flags() -> crate::types::TypeFlags {
    use crate::types::TypeFlags as F;
    F::HAS_ALIAS | F::HAS_TY_OPAQUE | F::HAS_NON_REGION_INFER
}

#[inline]
pub(crate) fn predicate_has_aliases_or_non_region_infer(tys: &Types, p: &Predicate) -> bool {
    // A const projection's flags describe its arguments, not the alias itself.
    matches!(p.kind, PredicateKind::Clause(ClauseKind::Projection(_)) | PredicateKind::NormalizesTo(_))
        || p.flags(tys) & norm_bail_flags().bits() != 0
}

impl InferCtxt<'_> {
    // Inference can reveal a projection. Only skip the graph when the
    // resolved value also has no aliases, including in closure parents.
    #[inline]
    pub(crate) fn try_normalize_without_aliases(&self, ty: TyId) -> Option<TyId> {
        let tys = &self.tcx.tys;
        let flags = tys.flags(ty);
        if !flags.intersects(norm_bail_flags()) { return Some(ty); }
        if flags.intersects(TypeFlags::HAS_ALIAS) { return None; }
        let resolved = DeepVariableResolver::without_regions(self).fold_ty(tys, ty, 0);
        (!tys.flags(resolved).intersects(TypeFlags::HAS_ALIAS)).then_some(resolved)
    }

    /// normalize.rs:22-35: failed eager normalization is represented by fresh
    /// terms and projection obligations; fulfillment owns the eventual errors.
    pub fn normalize_ty(&self, prog: &Program, env: &ParamEnvId, ty: TyId) -> (TyId, Vec<Goal>) {
        if let Some(resolved) = self.try_normalize_without_aliases(ty) { return (resolved, Vec::new()); }
        match self.normalize_ty_with_universes(prog, env, ty) {
            Ok(result) => result,
            Err(_) => {
                let tys = &self.tcx.tys;
                let resolved = DeepVariableResolver::without_regions(self).fold_ty(tys, ty, 0);
                if tys.flags(ty).intersects(TypeFlags::HAS_ERROR) || tys.flags(resolved).intersects(TypeFlags::HAS_ERROR) {
                    self.set_tainted_by_errors();
                }
                let mut folder = ReplaceAliasWithInfer::new(self, env);
                let ty = folder.fold_ty(tys, resolved, 0);
                (ty, folder.obligations)
            }
        }
    }
    pub fn normalize_predicate(&self, prog: &Program, env: &ParamEnvId, p: &Predicate) -> (Predicate, Vec<Goal>) {
        let tys = &self.tcx.tys;
        let flags = p.flags(tys);
        if flags & norm_bail_flags().bits() == 0 || matches!(p.kind, PredicateKind::Clause(ClauseKind::WellFormed(_))) {
            return (*p, Vec::new());
        }
        if flags & TypeFlags::HAS_ALIAS.bits() == 0 {
            let resolved = fold::fold_predicate(tys, p, &mut DeepVariableResolver::without_regions(self));
            if resolved.flags(tys) & TypeFlags::HAS_ALIAS.bits() == 0 { return (resolved, Vec::new()); }
        }
        match self.normalize_predicate_with_universes(prog, env, p) {
            Ok(result) => result,
            Err(_) => {
                let mut resolver = DeepVariableResolver::without_regions(self);
                let p = fold::fold_predicate(tys, p, &mut resolver);
                if (flags | p.flags(tys)) & TypeFlags::HAS_ERROR.bits() != 0 {
                    self.set_tainted_by_errors();
                }
                let mut folder = ReplaceAliasWithInfer::new(self, env);
                let p = fold::fold_predicate(tys, &p, &mut folder);
                (p, folder.obligations)
            }
        }
    }
}
struct ReplaceAliasWithInfer<'a, 'tcx> {
    infcx: &'a InferCtxt<'tcx>, env: &'a ParamEnvId, obligations: Vec<Goal>, universes: Vec<Option<UniverseIndex>>,
}
impl<'a, 'tcx> ReplaceAliasWithInfer<'a, 'tcx> {
    fn new(infcx: &'a InferCtxt<'tcx>, env: &'a ParamEnvId) -> Self { Self { infcx, env, obligations: Vec::new(), universes: Vec::new() } }
    fn term_to_infer(&mut self, alias: AliasTerm) -> Term {
        let term = match alias { AliasTerm::Ty(_) => Term::Ty(self.infcx.next_ty_var()), AliasTerm::Const { .. } => Term::Const(self.infcx.next_const_var()) };
        self.obligations.push(Goal { param_env: self.env.clone(), predicate: Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause { projection_term: alias, term }))) });
        term
    }
}
impl TypeFolder for ReplaceAliasWithInfer<'_, '_> {
    fn fold_flags(&self) -> Option<TypeFlags> { Some(TypeFlags::HAS_ALIAS) }

    fn fold_ty(&mut self, tys: &Types, ty: TyId, depth: u32) -> TyId {
        if !tys.flags(ty).intersects(TypeFlags::HAS_ALIAS) { return ty; }
        let ty = super_fold_ty(tys, ty, self, depth);
        self.universes.truncate(depth as usize);
        if !matches!(tys.kind(ty), TyKind::Alias(IsRigid::No, _)) { return ty; }
        if tys.has_vars_bound_at_or_above(ty, 0) {
            self.universes.resize(depth as usize, None);
            let mapped = BoundVarReplacer::new(self.infcx, &mut self.universes).fold_ty(tys, ty, 0);
            self.term_to_infer(AliasTerm::Ty(mapped)); ty
        } else { let Term::Ty(ty) = self.term_to_infer(AliasTerm::Ty(ty)) else { unreachable!() }; ty }
    }
    fn fold_const(&mut self, tys: &Types, ct: Const, depth: u32) -> Const {
        let ct = super_fold_const(tys, ct, self, depth);
        self.universes.truncate(depth as usize);
        let ConstKind::Alias(IsRigid::No, alias) = tys.const_kind(ct) else { return ct; };
        if tys.has_vars_bound_at_or_above(tys.intern(TyKind::Const(ct)), 0) {
            self.universes.resize(depth as usize, None);
            let mapped = BoundVarReplacer::new(self.infcx, &mut self.universes).fold_const(tys, ct, 0);
            let ConstKind::Alias(_, alias) = tys.const_kind(mapped) else { unreachable!() };
            self.term_to_infer(AliasTerm::from_const(alias)); ct
        } else { let Term::Const(ct) = self.term_to_infer(AliasTerm::from_const(alias)) else { unreachable!() }; ct }
    }
}
