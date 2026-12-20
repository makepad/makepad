//! Lazy, owned answers for one Program and its type interner. Readers translate
//! structural identities into this generation's IDs before returning them.

#![forbid(unsafe_code)]

use crate::instance::Instance;
use crate::next_solver::{ClausePolarity, NormalizesTo, Predicate, TraitRef};
use crate::program::DefId;
use crate::tcx::{FnSigT, ImplRow, TyKey};
use crate::types::{variance::GenericIndices, TyId, TyKind, Types};
use std::sync::Arc;

/// A failed read cannot establish absence. Only successful answers may be cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    Unavailable,
    Corrupt,
    Cancelled,
    Stale,
}

/// Declaration publication changes the candidate universe even within a pinned root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CandidateUniverse {
    pub root: [u8; 32],
    pub declarations: u64,
}

/// Trait dispatch and coherence start with every receiver, including blanket impls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImplIndex {
    Trait(DefId),
    Inherent(TyKey),
}

/// A view applies Program::crate_sees. None requests the complete program order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CandidateQuery {
    pub index: ImplIndex,
    pub view: Option<u32>,
}

/// A resolved header and the declaration data needed by dispatch and coherence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImplCandidate {
    pub def: DefId,
    pub krate: u32,
    pub row: ImplRow,
    pub polarity: ClausePolarity,
    pub generics: GenericIndices,
    pub predicates: Arc<[Predicate]>,
    /// Declaration order. Each item's definition supplies its visibility.
    pub items: Arc<[DefId]>,
}

impl ImplCandidate {
    /// True for a parameter self type, as in the solver's dispatch table.
    pub fn is_blanket(&self, tys: &Types) -> bool {
        tys.contains(self.row.self_ty) && matches!(tys.kind(self.row.self_ty), TyKind::Param(_))
    }
}

/// Evidence for one monomorphization. The instance includes canonical const arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenericProvenance {
    pub canonical: Instance,
    pub target_layout_digest: [u8; 32],
    pub selections: Arc<[(TraitRef, DefId)]>,
    pub normalizations: Arc<[NormalizesTo]>,
}

/// The injected reader pins its root. IDs and memoized results belong to a single
/// Tcx. Intern all returned terms in its permanent interner, outside scratch scopes.
pub trait TypesCodeDbReader: Send + Sync {
    /// The front reader's owned definition, including body-local ownership.
    type Definition: Send + Sync + 'static;

    /// Advance the epoch on any header, item, order or visibility change.
    fn universe(&self) -> CandidateUniverse;
    /// Required for dispatch when the trait declaration itself is not resident.
    /// Indices include Self, lifetime and const slots in declaration order.
    fn trait_header(&self, _id: DefId) -> Result<(bool, GenericIndices), ReadError> {
        Err(ReadError::Unavailable)
    }
    fn definition(&self, id: DefId) -> Result<Option<Self::Definition>, ReadError>;
    fn type_of(&self, tys: &Types, id: DefId) -> Result<Option<TyId>, ReadError>;
    fn fn_sig(&self, tys: &Types, id: DefId) -> Result<Option<Arc<FnSigT>>, ReadError>;
    fn generic_provenance(&self, tys: &Types, instance: &Instance) -> Result<Option<Arc<GenericProvenance>>, ReadError>;
    /// All affected instantiations across crates, including inline and summary-only uses.
    fn dependent_instances(&self, tys: &Types, changed: DefId) -> Result<Arc<[Instance]>, ReadError>;
    /// Preserve eager collection order and both polarities. Missing segments or
    /// unresolved trait paths must fail the query, even after a partial match.
    fn candidates(&self, tys: &Types, query: CandidateQuery) -> Result<Arc<[ImplCandidate]>, ReadError>;
}

/// A complete answer, including an empty one, scoped to this Tcx's declaration set.
pub struct CandidateSet {
    universe: CandidateUniverse,
    query: CandidateQuery,
    headers: Arc<[ImplCandidate]>,
}

impl CandidateSet {
    /// Reject a publication racing a multi-segment query.
    pub fn read(reader: &(impl TypesCodeDbReader + ?Sized), tys: &Types, query: CandidateQuery) -> Result<Self, ReadError> {
        let universe = reader.universe();
        let headers = crate::types::scratch::permanent(|| reader.candidates(tys, query))?;
        if reader.universe() != universe { return Err(ReadError::Stale); }
        Ok(Self { universe, query, headers })
    }

    /// None requires a new query. Some(&[]) is a verified miss.
    pub fn get(&self, universe: CandidateUniverse, query: CandidateQuery) -> Option<&[ImplCandidate]> {
        (self.universe == universe && self.query == query).then_some(&self.headers)
    }

    pub(crate) fn headers(&self) -> &Arc<[ImplCandidate]> { &self.headers }
}
