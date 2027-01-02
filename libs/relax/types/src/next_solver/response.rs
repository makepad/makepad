// ported from N:rustc_type_ir/src/solve/mod.rs @8d1a764
use super::{GenericArg, Goal};
use crate::infer::opaque_types::OpaqueTypeKey;
use crate::types::{List, RegionId, TyId, Types};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NoSolution;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GoalSource {
    Misc,
    /// A nested goal required to prove that types are equal/subtypes (always unproductive).
    TypeRelating,
    ImplWhereBound,
    /// A where-clause of a written impl: an `ImplWhereBound` that gives a cycle of a coinductive trait no
    /// productive step, so `unsafe impl Sync for S where S: Sync` does not prove itself (rustc issue 149743).
    UserImplWhereBound,
    AliasBoundConstCondition,
    AliasWellFormed,
    /// A normalization of an alias in a nested goal, tracking the nested goal's own path kind.
    NormalizeGoal(super::search_graph::PathKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionConstraint { RegionOutlives(RegionId, RegionId), TypeOutlives(TyId, RegionId), Eq(RegionId, RegionId) }

/// Interned in the solver cache (`SolverCache::external_constraints`), so equal ids are equal data.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ExternalConstraintsData {
    pub region_constraints: Vec<(RegionConstraint, bool)>,
    pub opaque_types: Vec<(OpaqueTypeKey, TyId)>,
    pub normalization_nested_goals: Vec<(GoalSource, Goal)>,
}

impl ExternalConstraintsData {
    pub fn is_empty(&self) -> bool {
        self.region_constraints.is_empty() && self.opaque_types.is_empty() && self.normalization_nested_goals.is_empty()
    }
    pub(crate) fn has_scratch(&self) -> bool {
        self.region_constraints.iter().any(|(c, _)| matches!(c, RegionConstraint::TypeOutlives(t, _) if t.is_scratch()))
            || self.opaque_types.iter().any(|(k, t)| k.args.is_scratch() || t.is_scratch())
            || self.normalization_nested_goals.iter().any(|(_, g)| g.has_scratch())
    }
    /// memory report: the vectors' bytes
    pub(crate) fn heap_bytes(&self) -> usize {
        self.region_constraints.capacity() * std::mem::size_of::<(RegionConstraint, bool)>()
            + self.opaque_types.capacity() * std::mem::size_of::<(OpaqueTypeKey, TyId)>()
            + self.normalization_nested_goals.capacity() * std::mem::size_of::<(GoalSource, Goal)>()
    }
}

/// An interned `ExternalConstraintsData`. It lives as long as the solver cache that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ExternalConstraintsId(pub(super) u32);
impl ExternalConstraintsId {
    pub const EMPTY: Self = Self(0);
    /// Every empty set is EMPTY (interning returns it), so this needs no table read.
    #[inline(always)]
    pub fn is_empty(self) -> bool { self.0 == 0 }
}

/// A canonical response: plain ids, so a cached one is copied out of the solver cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Response {
    pub certainty: Certainty,
    pub var_values: List<GenericArg>,
    pub external_constraints: ExternalConstraintsId,
}
impl Response {
    #[inline(always)]
    pub fn var_values(self, tys: &Types) -> &[GenericArg] { tys.list(self.var_values) }
    #[inline]
    pub(crate) fn view(self, tcx: &crate::tcx::Tcx) -> ResponseRef<'_> {
        ResponseRef { certainty: self.certainty, var_values: tcx.tys.list(self.var_values), external_constraints: tcx.queries.solver.external_constraints(self.external_constraints) }
    }
}

/// A response being built or replayed: it may name inference variables, so it is not interned.
#[derive(Debug)]
pub struct ResponseData {
    pub certainty: Certainty,
    pub var_values: Vec<GenericArg>,
    pub external_constraints: ExternalConstraintsData,
}
impl ResponseData {
    #[inline]
    pub(crate) fn view(&self) -> ResponseRef<'_> {
        ResponseRef { certainty: self.certainty, var_values: &self.var_values, external_constraints: &self.external_constraints }
    }
    /// Interns a canonicalized response.
    pub(crate) fn intern(self, tcx: &crate::tcx::Tcx) -> Response {
        Response { certainty: self.certainty, var_values: tcx.tys.mk_list(&self.var_values), external_constraints: tcx.queries.solver.intern_external_constraints(self.external_constraints) }
    }
}

/// What a fold reads of either form.
#[derive(Clone, Copy)]
pub struct ResponseRef<'a> {
    pub certainty: Certainty,
    pub var_values: &'a [GenericArg],
    pub external_constraints: &'a ExternalConstraintsData,
}

const _: () = {
    const fn copy<T: Copy>() {}
    copy::<Response>();
    copy::<super::QueryResult>();
    copy::<super::AccessedOpaques>();
    copy::<(super::QueryResult, super::AccessedOpaques)>();
    assert!(std::mem::size_of::<ExternalConstraintsId>() == 4);
    assert!(std::mem::size_of::<Response>() <= 16);
    assert!(std::mem::size_of::<super::AccessedOpaques>() <= 8);
    assert!(std::mem::size_of::<(super::QueryResult, super::AccessedOpaques)>() <= 32);
};
#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub enum Certainty {
    Yes,
    Maybe(MaybeInfo),
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub struct MaybeInfo {
    pub cause: MaybeCause,
    pub opaque_types_jank: OpaqueTypesJank,
    pub stalled_on_coroutines: StalledOnCoroutines,
}

impl MaybeInfo {
    pub const AMBIGUOUS: MaybeInfo = MaybeInfo {
        cause: MaybeCause::Ambiguity,
        opaque_types_jank: OpaqueTypesJank::AllGood,
        stalled_on_coroutines: StalledOnCoroutines::No,
    };

    fn and(self, other: MaybeInfo) -> MaybeInfo {
        MaybeInfo {
            cause: self.cause.and(other.cause),
            opaque_types_jank: self.opaque_types_jank.and(other.opaque_types_jank),
            stalled_on_coroutines: self.stalled_on_coroutines.and(other.stalled_on_coroutines),
        }
    }

    pub fn or(self, other: MaybeInfo) -> MaybeInfo {
        MaybeInfo {
            cause: self.cause.or(other.cause),
            opaque_types_jank: self.opaque_types_jank.or(other.opaque_types_jank),
            stalled_on_coroutines: self.stalled_on_coroutines.or(other.stalled_on_coroutines),
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub enum OpaqueTypesJank {
    AllGood,
    ErrorIfRigidSelfTy,
}
impl OpaqueTypesJank {
    fn and(self, other: OpaqueTypesJank) -> OpaqueTypesJank {
        match (self, other) {
            (OpaqueTypesJank::AllGood, OpaqueTypesJank::AllGood) => OpaqueTypesJank::AllGood,
            (OpaqueTypesJank::ErrorIfRigidSelfTy, _) | (_, OpaqueTypesJank::ErrorIfRigidSelfTy) => {
                OpaqueTypesJank::ErrorIfRigidSelfTy
            }
        }
    }

    pub fn or(self, other: OpaqueTypesJank) -> OpaqueTypesJank {
        match (self, other) {
            (OpaqueTypesJank::ErrorIfRigidSelfTy, OpaqueTypesJank::ErrorIfRigidSelfTy) => {
                OpaqueTypesJank::ErrorIfRigidSelfTy
            }
            (OpaqueTypesJank::AllGood, _) | (_, OpaqueTypesJank::AllGood) => {
                OpaqueTypesJank::AllGood
            }
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub enum StalledOnCoroutines {
    Yes,
    No,
}

impl StalledOnCoroutines {
    fn and(self, other: StalledOnCoroutines) -> StalledOnCoroutines {
        match (self, other) {
            (StalledOnCoroutines::No, StalledOnCoroutines::No) => StalledOnCoroutines::No,
            (StalledOnCoroutines::Yes, _) | (_, StalledOnCoroutines::Yes) => {
                StalledOnCoroutines::Yes
            }
        }
    }

    pub fn or(self, other: StalledOnCoroutines) -> StalledOnCoroutines {
        StalledOnCoroutines::and(self, other)
    }
}

impl Certainty {
    pub const AMBIGUOUS: Certainty = Certainty::Maybe(MaybeInfo::AMBIGUOUS);

    pub fn and(self, other: Certainty) -> Certainty {
        match (self, other) {
            (Certainty::Yes, Certainty::Yes) => Certainty::Yes,
            (Certainty::Yes, Certainty::Maybe { .. }) => other,
            (Certainty::Maybe { .. }, Certainty::Yes) => self,
            (Certainty::Maybe(a_maybe), Certainty::Maybe(b_maybe)) => {
                Certainty::Maybe(a_maybe.and(b_maybe))
            }
        }
    }

    pub const fn overflow(suggest_increasing_limit: bool) -> Certainty {
        Certainty::Maybe(MaybeInfo {
            cause: MaybeCause::Overflow { suggest_increasing_limit, keep_constraints: false },
            opaque_types_jank: OpaqueTypesJank::AllGood,
            stalled_on_coroutines: StalledOnCoroutines::No,
        })
    }

    pub fn is_yes(&self) -> bool {
        match self {
            Certainty::Yes => true,
            Certainty::Maybe(_) => false,
        }
    }

    pub fn is_overflow(&self) -> bool {
        match self {
            Certainty::Maybe(MaybeInfo { cause: MaybeCause::Overflow { .. }, .. }) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub enum MaybeCause {
    Ambiguity,
    Overflow { suggest_increasing_limit: bool, keep_constraints: bool },
}

impl MaybeCause {
    fn and(self, other: MaybeCause) -> MaybeCause {
        match (self, other) {
            (MaybeCause::Ambiguity, MaybeCause::Ambiguity) => MaybeCause::Ambiguity,
            (MaybeCause::Ambiguity, MaybeCause::Overflow { .. }) => other,
            (MaybeCause::Overflow { .. }, MaybeCause::Ambiguity) => self,
            (
                MaybeCause::Overflow {
                    suggest_increasing_limit: limit_a,
                    keep_constraints: keep_a,
                },
                MaybeCause::Overflow {
                    suggest_increasing_limit: limit_b,
                    keep_constraints: keep_b,
                },
            ) => MaybeCause::Overflow {
                suggest_increasing_limit: limit_a && limit_b,
                keep_constraints: keep_a && keep_b,
            },
        }
    }

    pub fn or(self, other: MaybeCause) -> MaybeCause {
        match (self, other) {
            (MaybeCause::Ambiguity, MaybeCause::Ambiguity) => MaybeCause::Ambiguity,

            (
                MaybeCause::Ambiguity,
                MaybeCause::Overflow { suggest_increasing_limit, keep_constraints: _ },
            ) => MaybeCause::Overflow { suggest_increasing_limit, keep_constraints: true },
            (
                MaybeCause::Overflow { suggest_increasing_limit, keep_constraints: _ },
                MaybeCause::Ambiguity,
            ) => MaybeCause::Overflow { suggest_increasing_limit, keep_constraints: true },

            (
                MaybeCause::Overflow {
                    suggest_increasing_limit: limit_a,
                    keep_constraints: keep_a,
                },
                MaybeCause::Overflow {
                    suggest_increasing_limit: limit_b,
                    keep_constraints: keep_b,
                },
            ) => MaybeCause::Overflow {
                suggest_increasing_limit: limit_a || limit_b,
                keep_constraints: keep_a || keep_b,
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum SucceededInErased { Yes { accessed_opaques: super::AccessedOpaques }, No }
#[derive(Clone, Copy, Debug)]
pub enum GoalStalledOnOpaques {
    No,
    Yes { num_opaques_in_storage: usize, previously_succeeded_in_erased: SucceededInErased },
}
#[derive(Clone, Debug)]
pub struct GoalStalledOn {
    pub stalled_vars: Vec<GenericArg>,
    pub sub_roots: Vec<u32>,
    pub stalled_maybe_info: MaybeInfo,
    pub opaques: GoalStalledOnOpaques,
}
