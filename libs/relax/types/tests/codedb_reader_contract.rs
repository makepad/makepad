#![forbid(unsafe_code)]

use relax_types::{codedb_types::*, instance, next_solver, program, tcx, types};
use instance::{Instance, InstanceKind};
use next_solver::{AliasTerm, ClausePolarity, NormalizesTo, Term, TraitRef};
use program::{DefId, Prim, NO_DEF};
use relax_types::consts::{Const, GenericArg, IsRigid, ScalarInt, ValTree};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tcx::{FnSigT, ImplRow, TyKey};
use types::{variance::GenericIndices, AliasTy, AliasTyKind, RegionArgsId, TyId, TyKind, Types};

const OWNER: DefId = DefId(21);
const TRAIT: DefId = DefId(3);
const ITEM: DefId = DefId(9);
const ALL: CandidateQuery = CandidateQuery { index: ImplIndex::Trait(TRAIT), view: None };

#[derive(Default)]
struct Reader {
    epoch: AtomicU64,
    publish_during_read: bool,
    fault: Option<ReadError>,
}

impl TypesCodeDbReader for Reader {
    type Definition = (DefId, DefId);

    fn universe(&self) -> CandidateUniverse {
        CandidateUniverse { root: [7; 32], declarations: self.epoch.load(Ordering::Acquire) }
    }

    fn definition(&self, id: DefId) -> Result<Option<Self::Definition>, ReadError> {
        Ok(id.is_body_local().then(|| (id, id.body_owner())))
    }

    fn type_of(&self, tys: &Types, id: DefId) -> Result<Option<TyId>, ReadError> {
        Ok((id == ITEM).then_some(tys.u32_))
    }

    fn fn_sig(&self, tys: &Types, id: DefId) -> Result<Option<Arc<FnSigT>>, ReadError> {
        Ok((id == OWNER).then(|| Arc::new(FnSigT { params: tys.mk_list(&[tys.bool_]), ..FnSigT::empty(tys.u32_) })))
    }

    fn generic_provenance(&self, tys: &Types, instance: &Instance) -> Result<Option<Arc<GenericProvenance>>, ReadError> {
        if instance.def != InstanceKind::Item(OWNER) { return Ok(None); }
        let tr = TraitRef::new(tys, TRAIT, instance.args_slice(tys));
        let projection = tys.intern(TyKind::Alias(IsRigid::No, AliasTy {
            kind: AliasTyKind::Projection { def_id: ITEM }, args: tys.mk_list(&[tys.bool_]), regions: RegionArgsId::EMPTY,
        }));
        Ok(Some(Arc::new(GenericProvenance {
            canonical: *instance,
            target_layout_digest: [4; 32],
            selections: Arc::from([(tr, DefId(42))]),
            normalizations: Arc::from([NormalizesTo { alias: AliasTerm::Ty(projection), term: Term::Ty(tys.u32_) }]),
        })))
    }

    fn dependent_instances(&self, tys: &Types, changed: DefId) -> Result<Arc<[Instance]>, ReadError> {
        if changed != ITEM { return Ok(Arc::from([])); }
        let scalar = ScalarInt::try_from_uint(11, 4).unwrap();
        let ct = Const::new_value(tys, ValTree::from_scalar_int(tys, scalar), tys.u32_);
        Ok(Arc::from([Instance {
            def: InstanceKind::Item(OWNER), args: tys.mk_list(&[GenericArg::Type(tys.bool_), GenericArg::Const(ct)]),
        }]))
    }

    fn candidates(&self, tys: &Types, query: CandidateQuery) -> Result<Arc<[ImplCandidate]>, ReadError> {
        if let Some(error) = self.fault { return Err(error); }
        if self.publish_during_read { self.epoch.fetch_add(1, Ordering::Release); }
        let header = |def, krate, self_ty, trait_def, polarity| ImplCandidate {
            def: DefId(def), krate, row: ImplRow { self_ty, trait_def, ..ImplRow::EMPTY }, polarity,
            generics: GenericIndices::EMPTY, predicates: Arc::from([]), items: Arc::from([]),
        };
        let mut rows = Vec::new();
        match query.index {
            ImplIndex::Trait(TRAIT) => {
                let param = tys.intern(TyKind::Param(0));
                let bound = TraitRef::new(tys, DefId(19), &[GenericArg::Type(param)]);
                let mut blanket = header(42, 2, param, TRAIT, ClausePolarity::Positive);
                blanket.generics.types_consts.push(0);
                blanket.predicates = Arc::from([bound.to_predicate()]);
                blanket.items = Arc::from([ITEM]);
                rows.push(blanket);
                if query.view != Some(2) {
                    rows.push(header(6, 8, tys.str_ref, TRAIT, ClausePolarity::Negative));
                }
            }
            ImplIndex::Inherent(TyKey::Prim(Prim::U32)) => {
                rows.push(header(31, 2, tys.u32_, NO_DEF, ClausePolarity::Positive));
            }
            _ => {}
        }
        Ok(rows.into())
    }
}

#[test]
fn owned_answers_use_the_callers_interner() {
    let tys = Types::new();
    let reader: Box<dyn TypesCodeDbReader<Definition = (DefId, DefId)>> = Box::new(Reader::default());
    let local = DefId::body_local(OWNER, 5);
    assert_eq!(reader.definition(local).unwrap(), Some((local, OWNER)));
    assert_eq!(reader.definition(ITEM).unwrap(), None);
    assert_eq!(reader.type_of(&tys, ITEM).unwrap(), Some(tys.u32_));
    let sig = reader.fn_sig(&tys, OWNER).unwrap().unwrap();
    let uses = reader.dependent_instances(&tys, ITEM).unwrap();
    let evidence = reader.generic_provenance(&tys, &uses[0]).unwrap().unwrap();
    drop(reader);
    assert_eq!(sig.params(&tys), &[tys.bool_]);
    assert_eq!(evidence.canonical, uses[0]);
    assert!(matches!(evidence.canonical.args_slice(&tys)[1], GenericArg::Const(_)));
    assert_eq!(evidence.target_layout_digest, [4; 32]);
    assert_eq!(evidence.selections[0].0.args(&tys), uses[0].args_slice(&tys));
    assert_eq!(evidence.normalizations[0].term, Term::Ty(sig.ret));
}

#[test]
fn ordered_headers_keep_polarity_bounds_items_and_crate_view() {
    let tys = Types::new();
    let reader = Reader::default();
    let set = CandidateSet::read(&reader, &tys, ALL).unwrap();
    let rows = set.get(reader.universe(), ALL).unwrap();
    assert_eq!(rows.iter().map(|r| r.def).collect::<Vec<_>>(), [DefId(42), DefId(6)]);
    assert!(rows[0].is_blanket(&tys));
    assert_eq!(rows[0].generics.types_consts, [0]);
    assert_eq!(rows[0].predicates.len(), 1);
    assert_eq!(&*rows[0].items, &[ITEM]);
    assert!(!rows[1].is_blanket(&tys));
    assert_eq!(rows[1].polarity, ClausePolarity::Negative);
    let local = CandidateQuery { view: Some(2), ..ALL };
    assert!(set.get(reader.universe(), local).is_none());
    assert_eq!(&*reader.candidates(&tys, local).unwrap(), &rows[..1]);
    let inherent = CandidateQuery { index: ImplIndex::Inherent(TyKey::Prim(Prim::U32)), ..ALL };
    assert!(set.get(reader.universe(), inherent).is_none());
    let headers = reader.candidates(&tys, inherent).unwrap();
    assert_eq!(headers[0].row.trait_def(), None);
    assert_eq!(headers[0].row.self_ty, tys.u32_);
}

#[test]
fn root_and_declaration_publications_invalidate_hits_and_misses() {
    let tys = Types::new();
    let reader = Reader::default();
    let miss = CandidateQuery { index: ImplIndex::Inherent(TyKey::Tuple), ..ALL };
    for query in [ALL, miss] {
        let set = CandidateSet::read(&reader, &tys, query).unwrap();
        let stamp = reader.universe();
        assert_eq!(set.get(stamp, query).unwrap().is_empty(), query == miss);
        assert!(set.get(CandidateUniverse { root: [8; 32], ..stamp }, query).is_none());
        reader.epoch.fetch_add(1, Ordering::Release);
        assert!(set.get(reader.universe(), query).is_none());
    }
}

#[test]
fn incomplete_queries_never_become_cached_misses() {
    let tys = Types::new();
    let racing = Reader { publish_during_read: true, ..Reader::default() };
    assert!(matches!(CandidateSet::read(&racing, &tys, ALL), Err(ReadError::Stale)));
    for fault in [ReadError::Cancelled, ReadError::Unavailable, ReadError::Corrupt] {
        let reader = Reader { fault: Some(fault), ..Reader::default() };
        assert_eq!(CandidateSet::read(&reader, &tys, ALL).err(), Some(fault));
    }
}
