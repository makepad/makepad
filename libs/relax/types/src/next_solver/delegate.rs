// ported from N:rustc_trait_selection/src/solve/delegate.rs @8d1a764
use super::*;
use crate::infer::fresh_args::ArgFolder;
use crate::program::Program;
use crate::tcx::Tcx;
use crate::types::{List, TyKind, RegionArgsId};

impl crate::types::variance::GenericIndices {
    /// Expand the compact arguments directly into declaration order. The
    /// lifetime slots need no separate region list when they are all erased.
    pub(crate) fn args_with_erased_regions(&self, tys: &crate::types::Types, compact: &[TyId]) -> Vec<GenericArg> {
        assert_eq!(compact.len(), self.types_consts.len());
        let mut args = vec![GenericArg::Lifetime(crate::types::RegionId::ERASED); compact.len() + self.lifetimes.len()];
        self.place_types_consts(tys, compact, &mut args);
        args
    }

    /// `args_with_erased_regions`, interned.
    pub(crate) fn intern_args_with_erased_regions(&self, tys: &crate::types::Types, compact: &[TyId]) -> List<GenericArg> {
        assert_eq!(compact.len(), self.types_consts.len());
        intern_args(tys, compact.len() + self.lifetimes.len(), |args| self.place_types_consts(tys, compact, args))
    }

    fn place_types_consts(&self, tys: &crate::types::Types, compact: &[TyId], args: &mut [GenericArg]) {
        for (&full, &ty) in self.types_consts.iter().zip(compact) {
            args[full as usize] = match tys.kind(ty) {
                TyKind::Const(ct) => GenericArg::Const(*ct),
                _ => GenericArg::Type(ty),
            };
        }
    }
}

/// Interns `len` arguments, erased lifetimes but for what `fill` writes. Lists of up to 16 are
/// built on the stack.
pub(super) fn intern_args(tys: &crate::types::Types, len: usize, fill: impl FnOnce(&mut [GenericArg])) -> List<GenericArg> {
    const ERASED: GenericArg = GenericArg::Lifetime(crate::types::RegionId::ERASED);
    let (mut short, mut long) = ([ERASED; 16], Vec::new());
    let args = match short.get_mut(..len) {
        Some(args) => args,
        None => { long.resize(len, ERASED); &mut long[..] }
    };
    fill(args);
    tys.mk_list(args)
}

impl Tcx {
    pub fn complete_args(&self, prog: &Program, def: DefId, compact: &[TyId], regions: RegionArgsId) -> Vec<GenericArg> {
        let indices = self.generic_indices_of(prog, def);
        let regions = self.tys.region_args(regions);
        assert_eq!(compact.len(), indices.types_consts.len(), "generic type/const slots for {}", prog.def_path(def));
        assert_eq!(regions.len(), indices.lifetimes.len(), "generic lifetime slots for {}", prog.def_path(def));
        let mut args = indices.args_with_erased_regions(&self.tys, compact);
        for (&full, &region) in indices.lifetimes.iter().zip(regions.iter()) {
            args[full as usize] = GenericArg::Lifetime(region);
        }
        args
    }
    pub fn instantiate_ty(&self, prog: &Program, def: DefId, args: &[GenericArg], ty: TyId) -> TyId {
        crate::types::fold::EarlyBinder::bind(&self.tys, ty).instantiate(&self.tys, &self.generic_indices_of(prog, def), args)
    }
    /// rustc `fn_sig(def).instantiate(tcx, args)`: each type of the signature is instantiated inside the
    /// signature's binder (depth 1, as when its fn pointer type is folded), and no fn pointer type is
    /// interned for a signature that is only read.
    pub fn instantiate_sig_tys(&self, prog: &Program, def: DefId, args: &[GenericArg], params: &[TyId], ret: TyId) -> (Vec<TyId>, TyId) {
        use crate::types::fold::TypeFolder;
        let mut f = ArgFolder { indices: self.generic_indices_of(prog, def), args };
        let mut inst = |t| {
            let t = self.tys.set_aliases_to_non_rigid(t);
            if args.is_empty() { assert!(!self.tys.flags(t).contains(crate::types::TypeFlags::HAS_TY_PARAM)); return t; }
            f.fold_ty(&self.tys, t, 1)
        };
        (params.iter().map(|&t| inst(t)).collect(), inst(ret))
    }
    pub fn instantiate_predicate(&self, prog: &Program, def: DefId, args: &[GenericArg], p: &Predicate) -> Predicate {
        fold::fold_predicate(&self.tys, p, &mut ArgFolder { indices: &self.generic_indices_of(prog, def), args })
    }
    pub(crate) fn identity_impl_trait_ref(&self, prog: &Program, imp: DefId) -> &TraitRef {
        self.declared_impl_trait_ref(prog, imp, || crate::body_facts::item_text(prog, imp, crate::body_facts::ItemCell::Declaration, || {
            let def_id = self.impl_trait(prog, imp).expect("collected impl");
            let mut compact = vec![self.impl_self(prog, imp).expect("collected impl")];
            compact.extend_from_slice(self.impl_trait_args(prog, imp));
            let regions = self.impl_trait_regions(prog, imp).unwrap_or(RegionArgsId::EMPTY);
            TraitRef::new(&self.tys, def_id, &self.complete_args(prog, def_id, &compact, regions))
        }))
    }
    pub fn impl_trait_ref(&self, prog: &Program, imp: DefId, args: &[GenericArg]) -> TraitRef {
        let identity = self.identity_impl_trait_ref(prog, imp);
        let mut f = ArgFolder { indices: self.generic_indices_of(prog, imp), args };
        TraitRef { def_id: identity.def_id, args: fold::fold_generic_args(&self.tys, identity.args, &mut f, 0) }
    }

    /// rustc_hir_analysis/src/collect/item_bounds.rs:526: elaborate in the impl's
    /// identity binder once, then instantiate for each candidate. (Not item text of its own: it
    /// is read from the impl's trait reference and the trait's supertraits, cells that read their
    /// text, body_facts.rs item_text.)
    pub fn impl_super_outlives(&self, prog: &Program, imp: DefId) -> &[Predicate] {
        self.declared_impl_super_outlives(prog, imp, || {
            let identity = self.identity_impl_trait_ref(prog, imp);
            self.supertraits(prog, identity.to_predicate())
                .into_iter().filter(|p| matches!(p.kind,
                    PredicateKind::Clause(ClauseKind::RegionOutlives(..) | ClauseKind::TypeOutlives(..)))).collect()
        })
    }

}

impl Tcx {
    /// rustc_trait_selection/src/solve/delegate.rs:439-488, final LeafDef path.
    /// DEBLOAT(round9): collection rejects specialization, so every impl is a
    /// leaf and an omitted item uses the trait's definition in every typing mode.
    pub fn fetch_eligible_assoc_item(&self, prog: &Program, trait_assoc_def_id: DefId, impl_def_id: DefId) -> DefId {
        self.try_fetch_eligible_assoc_item(prog, trait_assoc_def_id, impl_def_id).expect("associated item metadata")
    }

    pub fn try_fetch_eligible_assoc_item(&self, prog: &Program, trait_assoc_def_id: DefId, impl_def_id: DefId)
        -> Result<DefId, crate::codedb_types::ReadError> {
        use crate::codedb_types::ReadError;
        let trait_item = prog.def(trait_assoc_def_id);
        if let Some(db) = &self.codedb {
            if db.facts(impl_def_id).is_none() {
                let query = crate::codedb_types::CandidateQuery {
                    index: crate::codedb_types::ImplIndex::Trait(trait_item.parent), view: None,
                };
                db.candidates(self, prog, query)?;
            }
            if self.impl_trait(prog, impl_def_id) != Some(trait_item.parent) { return Err(ReadError::Stale); }
        }
        debug_assert_eq!(self.impl_trait(prog, impl_def_id), Some(trait_item.parent));
        let items = match self.codedb.as_ref().and_then(|db| db.facts(impl_def_id)) {
            Some(facts) => &*facts.header.items,
            None => &prog.impls[prog.def(impl_def_id).sub as usize].items[..],
        };
        for &item in items {
            if prog.trait_item_def_id.get(&item) == Some(&trait_assoc_def_id) { return Ok(item); }
            if !prog.has_def(item) {
                let d = self.codedb.as_ref().ok_or(ReadError::Unavailable)?.definition(item)?;
                if d.parent != Some(impl_def_id) { return Err(ReadError::Corrupt); }
                if d.kind == trait_item.kind && d.name == trait_item.name { return Ok(item); }
            }
        }
        Ok(trait_assoc_def_id)
    }
}

#[cfg(test)]
mod tests;
