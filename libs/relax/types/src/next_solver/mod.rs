// ported from N:rustc_type_ir/src/solve/mod.rs @8d1a764
// ported from N:rustc_type_ir/src/predicate.rs @8d1a764
// ported from N:rustc_type_ir/src/predicate_kind.rs @8d1a764
use crate::consts::{AliasConst, AliasConstKind, AliasConstTag, Const, GenericArg};
use crate::program::DefId;
pub use crate::tcx::ParamEnvId;
use std::sync::Arc;
mod adt_summary;
pub(crate) mod scratch;
pub mod canonical;
pub mod fold;
pub mod typing_mode;
use typing_mode::{NoSolutionOrRerunNonErased, QueryResultOrRerunNonErased, AccessedOpaques};
pub mod response;
pub use response::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParamEnv { pub clauses: Arc<[Predicate]> }
impl std::hash::Hash for ParamEnv {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        crate::solver_work::count(crate::solver_work::ENV_HASHES);
        crate::solver_work::add(crate::solver_work::ENV_HASH_CLAUSES, self.clauses.len() as u64);
        std::hash::Hash::hash(&self.clauses, state);
    }
}
use crate::types::{List, ListElem, RegionId, TyId, Types};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Term { Ty(TyId), Const(Const) }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TraitRef { pub def_id: DefId, pub args: List<GenericArg> }
impl TraitRef {
    #[inline]
    pub fn new(tys: &Types, def_id: DefId, args: &[GenericArg]) -> Self { Self { def_id, args: tys.mk_list(args) } }
    #[inline(always)]
    pub fn args(self, tys: &Types) -> &[GenericArg] { tys.list(self.args) }
    /// The first argument's type (a trait's `Self`).
    #[inline]
    pub fn self_ty(self, tys: &Types) -> TyId {
        match tys.list(self.args).first() { Some(GenericArg::Type(t)) => *t, _ => panic!("trait reference without a self type") }
    }
    #[inline]
    pub fn to_predicate(self) -> Predicate {
        Predicate::dummy(PredicateKind::Clause(ClauseKind::Trait(TraitClause { trait_ref: self, polarity: ClausePolarity::Positive })))
    }
}

/// An alias term; a const alias keeps its kind's tag apart from its item so the term is three
/// words (an `AliasConst` field would add a tag word).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AliasTerm {
    Ty(TyId),
    Const { tag: AliasConstTag, def_id: DefId, args: List<GenericArg> },
}
impl AliasTerm {
    #[inline(always)]
    pub fn from_const(a: AliasConst) -> Self {
        AliasTerm::Const { tag: a.kind.tag(), def_id: a.kind.def_id(), args: a.args }
    }
    #[inline(always)]
    pub fn as_const(self) -> Option<AliasConst> {
        match self {
            AliasTerm::Const { tag, def_id, args } => Some(AliasConst { kind: AliasConstKind::from_tag(tag, def_id), args }),
            AliasTerm::Ty(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProjectionClause { pub projection_term: AliasTerm, pub term: Term }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SubtypePredicate { pub a_is_expected: bool, pub a: TyId, pub b: TyId }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClausePolarity { Positive, Negative }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TraitClause { pub trait_ref: TraitRef, pub polarity: ClausePolarity }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClauseKind {
    Trait(TraitClause),
    Projection(ProjectionClause),
    RegionOutlives(RegionId, RegionId),
    TypeOutlives(TyId, RegionId),
    WellFormed(Term),
    ConstEvaluatable(Const),
    ConstArgHasType(Const, TyId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CoercePredicate { pub a: TyId, pub b: TyId }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NormalizesTo { pub alias: AliasTerm, pub term: Term }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PredicateKind {
    Clause(ClauseKind),
    DynCompatible(DefId),
    Subtype(SubtypePredicate),
    Coerce(CoercePredicate),
    ConstEquate(Const, Const),
    Ambiguous,
    NormalizesTo(NormalizesTo),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundVariableKind { Ty, Region(crate::types::BoundRegionKind), Const }

/// A `BoundVariableKind` as a list holds it: three words, the unused ones 0 (an enum's unused
/// payload bytes are uninitialised, so the enum itself cannot be read as words).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct PackedBoundVar { tag: u32, w1: u32, w2: u32 }
impl PackedBoundVar {
    const TAG_TY: u32 = 0x5000_0000;
    const TAG_CONST: u32 = 0x5000_0001;
    const TAG_REGION_ANON: u32 = 0x5000_0002;
    const TAG_REGION_NAMED: u32 = 0x5000_0003;

    pub const TY: Self = Self { tag: Self::TAG_TY, w1: 0, w2: 0 };
    pub const CONST: Self = Self { tag: Self::TAG_CONST, w1: 0, w2: 0 };
    pub const ANON_REGION: Self = Self { tag: Self::TAG_REGION_ANON, w1: 0, w2: 0 };

    #[inline(always)]
    pub const fn pack(v: BoundVariableKind) -> Self {
        match v {
            BoundVariableKind::Ty => Self::TY,
            BoundVariableKind::Const => Self::CONST,
            BoundVariableKind::Region(crate::types::BoundRegionKind::Anon) => Self::ANON_REGION,
            BoundVariableKind::Region(crate::types::BoundRegionKind::Named(id)) =>
                Self { tag: Self::TAG_REGION_NAMED, w1: id.owner.0, w2: id.local },
        }
    }
    #[inline(always)]
    pub const fn unpack(self) -> BoundVariableKind {
        match self.tag {
            Self::TAG_TY => BoundVariableKind::Ty,
            Self::TAG_CONST => BoundVariableKind::Const,
            Self::TAG_REGION_ANON => BoundVariableKind::Region(crate::types::BoundRegionKind::Anon),
            Self::TAG_REGION_NAMED => BoundVariableKind::Region(crate::types::BoundRegionKind::Named(
                crate::types::LifetimeId { owner: DefId(self.w1), local: self.w2 })),
            _ => unreachable!(),
        }
    }
    #[inline(always)]
    pub const fn is_region(self) -> bool { self.tag == Self::TAG_REGION_ANON || self.tag == Self::TAG_REGION_NAMED }
    /// The variable with a named region made anonymous.
    #[inline(always)]
    pub const fn anonymize(self) -> Self { if self.tag == Self::TAG_REGION_NAMED { Self::ANON_REGION } else { self } }
    #[cfg(test)]
    pub(crate) fn words(self) -> [u32; 3] { [self.tag, self.w1, self.w2] }
}
impl std::fmt::Debug for PackedBoundVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.unpack().fmt(f) }
}
// SAFETY: three u32s, repr(C), no padding.
unsafe impl ListElem for PackedBoundVar { const WORDS: usize = 3; }

/// predicate.rs: a predicate retains its binder even when no variables are bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Predicate { pub kind: PredicateKind, pub bound_vars: List<PackedBoundVar> }

const _: () = {
    assert!(std::mem::size_of::<PackedBoundVar>() == 12 && std::mem::align_of::<PackedBoundVar>() == 4);
    assert!(std::mem::size_of::<TraitRef>() == 8);
    assert!(std::mem::size_of::<AliasConst>() == 12);
    assert!(std::mem::size_of::<AliasTerm>() == 12);
    assert!(std::mem::size_of::<Predicate>() <= 32);
    assert!(std::mem::size_of::<Goal>() <= 36);
};

impl Predicate {
    /// rustc_type_ir/flags.rs: aggregate the cached flags of each predicate child.
    pub(crate) fn flags(&self, tys: &crate::types::Types) -> u32 {
        fn arg(tys: &crate::types::Types, a: GenericArg) -> u32 {
            match a {
                GenericArg::Type(t) => tys.flags(t).bits(),
                GenericArg::Const(c) => tys.const_flags(c).0,
                GenericArg::Lifetime(r) => tys.region_flags(r),
            }
        }
        let term = |t: Term| match t { Term::Ty(t) => tys.flags(t).bits(), Term::Const(c) => tys.const_flags(c).0 };
        let alias = |a: &AliasTerm| match *a {
            AliasTerm::Ty(t) => tys.flags(t).bits(),
            AliasTerm::Const { args, .. } => tys.list(args).iter().fold(crate::types::TypeFlags::HAS_ALIAS.bits(), |flags, a| flags | arg(tys, *a)),
        };
        match &self.kind {
            PredicateKind::Clause(c) => match c {
                ClauseKind::Trait(t) => tys.list(t.trait_ref.args).iter().fold(0, |flags, a| flags | arg(tys, *a)),
                ClauseKind::Projection(p) => alias(&p.projection_term) | term(p.term),
                ClauseKind::RegionOutlives(a, b) => tys.region_flags(*a) | tys.region_flags(*b),
                ClauseKind::TypeOutlives(t, r) => tys.flags(*t).bits() | tys.region_flags(*r),
                ClauseKind::WellFormed(t) => term(*t),
                ClauseKind::ConstEvaluatable(c) => tys.const_flags(*c).0,
                ClauseKind::ConstArgHasType(c, t) => tys.const_flags(*c).0 | tys.flags(*t).bits(),
            },
            PredicateKind::Subtype(p) => tys.flags(p.a).bits() | tys.flags(p.b).bits(),
            PredicateKind::Coerce(p) => tys.flags(p.a).bits() | tys.flags(p.b).bits(),
            PredicateKind::ConstEquate(a, b) => tys.const_flags(*a).0 | tys.const_flags(*b).0,
            PredicateKind::NormalizesTo(p) => alias(&p.alias) | term(p.term),
            PredicateKind::DynCompatible(_) | PredicateKind::Ambiguous => 0,
        }
    }

    pub const fn dummy(kind: PredicateKind) -> Self { Self { kind, bound_vars: List::EMPTY } }

    /// Whether any id this predicate names lives in a scratch frame (lists holding a scratch
    /// id are scratch themselves, so this reads no arena).
    pub fn has_scratch(&self) -> bool {
        if self.bound_vars.is_scratch() { return true; }
        let term = |t: Term| match t { Term::Ty(t) => t.is_scratch(), Term::Const(c) => c.is_scratch() };
        let alias = |a: AliasTerm| match a { AliasTerm::Ty(t) => t.is_scratch(), AliasTerm::Const { args, .. } => args.is_scratch() };
        match self.kind {
            PredicateKind::Clause(c) => match c {
                ClauseKind::Trait(t) => t.trait_ref.args.is_scratch(),
                ClauseKind::Projection(p) => alias(p.projection_term) || term(p.term),
                ClauseKind::RegionOutlives(..) => false,
                ClauseKind::TypeOutlives(t, _) => t.is_scratch(),
                ClauseKind::WellFormed(t) => term(t),
                ClauseKind::ConstEvaluatable(c) => c.is_scratch(),
                ClauseKind::ConstArgHasType(c, t) => c.is_scratch() || t.is_scratch(),
            },
            PredicateKind::Subtype(p) => p.a.is_scratch() || p.b.is_scratch(),
            PredicateKind::Coerce(p) => p.a.is_scratch() || p.b.is_scratch(),
            PredicateKind::ConstEquate(a, b) => a.is_scratch() || b.is_scratch(),
            PredicateKind::NormalizesTo(p) => alias(p.alias) || term(p.term),
            PredicateKind::DynCompatible(_) | PredicateKind::Ambiguous => false,
        }
    }
}

/// `args` with its first argument replaced (the same list when it already is `first`); up to
/// eight arguments are rebuilt on the stack.
pub(crate) fn with_first_arg(tys: &Types, args: List<GenericArg>, first: GenericArg) -> List<GenericArg> {
    let old = tys.list(args);
    if old.first() == Some(&first) { return args; }
    if old.len() <= 8 {
        let mut buf = [first; 8];
        buf[1..old.len()].copy_from_slice(&old[1..]);
        return tys.mk_list(&buf[..old.len()]);
    }
    let mut v = old.to_vec();
    v[0] = first;
    tys.mk_list(&v)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Goal { pub param_env: ParamEnvId, pub predicate: Predicate }
impl Goal {
    #[inline]
    pub fn has_scratch(&self) -> bool { self.param_env.is_scratch() || self.predicate.has_scratch() }
}

pub mod delegate;

pub mod collect;
pub mod elaborate;
pub mod rpitit;

pub mod search_graph;
pub mod eval_ctxt;
mod goals;
pub type QueryResult = Result<canonical::Canonical<Response>, NoSolution>;

pub(crate) fn response_values_are_identity(tys: &crate::types::Types, response: &canonical::Canonical<Response>, ignore_regions: bool) -> bool {
    for (index, value) in response.value.var_values(tys).iter().enumerate() {
        let identity = match value {
            GenericArg::Lifetime(r) => ignore_regions || matches!(tys.region_kind(*r), crate::types::RegionKind::ReBound(0, var) if var.0 == index as u32),
            GenericArg::Type(ty) => matches!(tys.kind(*ty), crate::types::TyKind::Bound(0, bound) if bound.var.0 == index as u32),
            GenericArg::Const(ct) => matches!(tys.const_kind(*ct), crate::consts::ConstKind::Bound(0, bound) if bound.var.0 == index as u32),
        };
        if !identity { return false; }
    }
    true
}
pub fn has_only_region_constraints(tcx: &crate::tcx::Tcx, response: &canonical::Canonical<Response>) -> bool {
    if !response_values_are_identity(&tcx.tys, response, true) { return false; }
    let constraints = tcx.queries.solver.external_constraints(response.value.external_constraints);
    constraints.opaque_types.is_empty() && constraints.normalization_nested_goals.is_empty()
}
pub fn has_no_inference_or_external_constraints(tys: &crate::types::Types, response: &canonical::Canonical<Response>) -> bool {
    response_values_are_identity(tys, response, false) && response.value.external_constraints.is_empty()
}

pub mod placeholder;
pub mod normalize;

pub mod assembly;
mod trait_goals;

mod project_goals;

pub mod wf;

pub mod fulfill;
pub mod param_env;
pub mod type_op;
pub mod dropck_outlives;

pub mod implied_outlives_bounds;

mod object;

pub(crate) mod dyn_compatibility;

mod type_of;

mod opaque_types;

#[cfg(test)]
mod tests;

fn map_err_to_rerun<T>(result: Result<T, NoSolutionOrRerunNonErased>) -> Result<Result<T, NoSolution>, NoSolutionOrRerunNonErased> {
    match result { Ok(r) => Ok(Ok(r)), Err(NoSolutionOrRerunNonErased::NoSolution) => Ok(Err(NoSolution)), Err(e) => Err(e) }
}

mod unsize;

pub mod coherence;

pub mod sizedness;
mod normalize_at;
pub(crate) use normalize_at::norm_bail_flags;

pub mod inspect;
pub(crate) mod diagnostics;
pub mod select;
pub mod codegen;
pub mod vtable;
mod compare_impl_item;
pub mod evaluate_obligation;

impl Predicate {
    /// rustc_type_ir/src/visit.rs: binder declarations alone do not escape.
    pub fn has_bound_vars(&self, tys: &crate::types::Types) -> bool {
        struct Finder(bool);
        impl crate::types::fold::TypeFolder for Finder {
            fn fold_ty(&mut self, tys: &crate::types::Types, t: TyId, depth: u32) -> TyId {
                self.0 |= tys.has_vars_bound_at_or_above(t, depth); t
            }
            fn fold_const(&mut self, tys: &crate::types::Types, c: Const, depth: u32) -> Const {
                self.0 |= tys.has_vars_bound_at_or_above(tys.intern(crate::types::TyKind::Const(c)), depth); c
            }
            fn fold_region(&mut self, tys: &crate::types::Types, r: crate::types::RegionId, depth: u32) -> crate::types::RegionId {
                self.0 |= matches!(tys.region_kind(r), crate::types::RegionKind::ReBound(d, _) if d >= depth); r
            }
        }
        let mut finder = Finder(false);
        fold::fold_predicate_kind(tys, &self.kind, &mut finder, 0); finder.0
    }
}

pub mod fast_reject;
pub(crate) mod dispatch;
pub mod overlap;
pub mod specialization_graph;
pub mod inherent_impls_overlap;

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    collect::reset_statics();
    search_graph::reset_statics();
}
