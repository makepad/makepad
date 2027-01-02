//! The reader supplies complete answers, including already materialized impls.
//! Concatenating the local table and a lazy suffix would lose collection order.
#![forbid(unsafe_code)]

use super::{ty_key, DefId, FnSigT, HashMap, Program, Tcx, TyId, Types};
use crate::codedb_front::FrontDefinition;
use crate::codedb_types::{CandidateQuery, CandidateSet, CandidateUniverse, GenericProvenance,
    ImplCandidate, ImplIndex, ReadError, TypesCodeDbReader};
use crate::conc::AppendVec;
use crate::instance::Instance;
use crate::next_solver::{dispatch::TraitDispatchEntry, ClausePolarity, Predicate, TraitRef};
use crate::types::scratch;
use relax_session::sync::Mutex;
use std::sync::{Arc, OnceLock};

type Reader = dyn TypesCodeDbReader<Definition = FrontDefinition>;

pub(crate) struct Candidates {
    pub set: CandidateSet,
    pub dispatch: OnceLock<TraitDispatchEntry>,
}

/// Borrowed declaration APIs return references valid for the life of this Tcx.
/// Only declarations those APIs actually borrow need such a pin. The indexes
/// into the pins, including derived trait references, are generation specific.
pub(crate) struct ImplFacts {
    pub header: ImplCandidate,
    pub identity: OnceLock<TraitRef>,
    pub outlives: OnceLock<Vec<Predicate>>,
}

#[derive(Default)]
struct Index {
    universe: Option<CandidateUniverse>,
    queries: HashMap<CandidateQuery, Arc<Candidates>>,
    by_impl: HashMap<DefId, (CandidateQuery, usize)>,
    facts: HashMap<DefId, usize>,
    signatures: HashMap<DefId, usize>,
    trait_ids: HashMap<DefId, usize>,
}

pub(crate) struct Metadata {
    reader: Arc<Reader>,
    index: Mutex<Index>,
    signatures: AppendVec<Arc<FnSigT>>,
    facts: AppendVec<Box<ImplFacts>>,
    trait_ids: AppendVec<Box<[DefId]>>,
}

impl Metadata {
    pub(crate) fn universe(&self) -> CandidateUniverse { self.reader.universe() }

    fn program_epoch(&self, prog: &Program) -> Result<CandidateUniverse, ReadError> {
        let epoch = self.universe();
        if prog.codedb_generation().is_some_and(|root| root != epoch.root) { return Err(ReadError::Stale); }
        Ok(epoch)
    }

    /// Never call the reader with the publication lock held. A slow reader of
    /// an older universe cannot publish its answer in the active index.
    fn access<T>(&self, epoch: CandidateUniverse, f: impl FnOnce(&mut Index) -> T) -> Result<T, ReadError> {
        if self.universe() != epoch { return Err(ReadError::Stale); }
        let result = {
            let mut index = self.index.lock().unwrap();
            if index.universe != Some(epoch) {
                *index = Index { universe: Some(epoch), ..Index::default() };
            }
            f(&mut index)
        };
        if self.universe() != epoch { return Err(ReadError::Stale); }
        Ok(result)
    }

    fn read<T>(&self, f: impl FnOnce(&Reader) -> Result<T, ReadError>) -> Result<T, ReadError> {
        let epoch = self.universe();
        let value = scratch::permanent(|| f(&*self.reader))?;
        if self.universe() != epoch { return Err(ReadError::Stale); }
        Ok(value)
    }

    pub(crate) fn candidates(&self, tcx: &Tcx, prog: &Program, query: CandidateQuery) -> Result<Arc<Candidates>, ReadError> {
        let epoch = self.program_epoch(prog)?;
        if let Some(hit) = self.access(epoch, |i| i.queries.get(&query).cloned())? { return Ok(hit); }
        let set = CandidateSet::read(&*self.reader, &tcx.tys, query)?;
        let rows = set.get(epoch, query).ok_or(ReadError::Stale)?;
        for h in rows {
            let row = h.row;
            if !permanent_ty(&tcx.tys, row.self_ty) || row.trait_args.is_scratch() || row.trait_regions.is_scratch()
                || h.predicates.iter().any(Predicate::has_scratch) || h.krate > crate::next_solver::dispatch::ImplEntry::KRATE_MASK {
                return Err(ReadError::Corrupt);
            }
            match query.index {
                ImplIndex::Trait(td) if row.trait_def() != Some(td) => return Err(ReadError::Corrupt),
                ImplIndex::Inherent(key) if row.trait_def().is_some() || ty_key(&tcx.tys, row.self_ty) != key => return Err(ReadError::Corrupt),
                _ => {}
            }
            if let Some(view) = query.view {
                if !prog.try_crate_sees(view, h.krate).map_err(|_| ReadError::Unavailable)? { return Err(ReadError::Corrupt); }
            }
        }
        let answer = Arc::new(Candidates { set, dispatch: OnceLock::new() });
        self.access(epoch, |i| {
            if let Some(hit) = i.queries.get(&query) { return hit.clone(); }
            for (pos, row) in answer.set.headers().iter().enumerate() { i.by_impl.insert(row.def, (query, pos)); }
            i.queries.insert(query, answer.clone());
            answer
        })
    }

    pub(crate) fn definition(&self, id: DefId) -> Result<FrontDefinition, ReadError> {
        let d = self.read(|reader| reader.definition(id))?.ok_or(ReadError::Unavailable)?;
        if d.id != id { return Err(ReadError::Corrupt); }
        if d.file.root != self.universe().root { return Err(ReadError::Stale); }
        Ok(d)
    }

    pub(crate) fn trait_header(&self, td: DefId) -> Result<(bool, crate::types::variance::GenericIndices), ReadError> {
        self.read(|reader| reader.trait_header(td))
    }

    pub(crate) fn facts(&self, def: DefId) -> Option<&ImplFacts> {
        let epoch = self.universe();
        let mut i = self.index.lock().unwrap();
        if i.universe != Some(epoch) { return None; }
        let &(query, pos) = i.by_impl.get(&def)?;
        let slot = if let Some(&slot) = i.facts.get(&def) { slot } else {
            let header = i.queries[&query].set.headers()[pos].clone();
            let slot = self.facts.push(Box::new(ImplFacts { header, identity: OnceLock::new(), outlives: OnceLock::new() }));
            i.facts.insert(def, slot);
            slot
        };
        Some(&self.facts[slot])
    }

    pub(super) fn trait_impls(&self, tcx: &Tcx, prog: &Program, td: DefId) -> Result<&[DefId], ReadError> {
        let query = CandidateQuery { index: ImplIndex::Trait(td), view: None };
        let epoch = self.universe();
        let set = self.candidates(tcx, prog, query)?;
        let headers = set.set.get(epoch, query).ok_or(ReadError::Stale)?;
        self.access(epoch, |i| {
            let slot = *i.trait_ids.entry(td).or_insert_with(|| self.trait_ids.push(headers.iter().map(|h| h.def).collect()));
            &*self.trait_ids[slot]
        })
    }
}

fn permanent_ty(tys: &Types, ty: TyId) -> bool { !ty.is_scratch() && tys.contains(ty) }

impl Tcx {
    pub fn attach_codedb(&mut self, reader: Arc<Reader>) {
        self.codedb = Some(Box::new(Metadata {
            reader, index: Mutex::default(),
            signatures: AppendVec::with_capacity(u32::MAX as usize),
            facts: AppendVec::with_capacity(u32::MAX as usize),
            trait_ids: AppendVec::with_capacity(u32::MAX as usize),
        }));
        self.trait_dispatch.invalidate();
    }

    pub fn candidate_universe(&self) -> Option<CandidateUniverse> { self.codedb.as_ref().map(|db| db.universe()) }

    pub fn try_fn_sig(&self, prog: &Program, id: DefId) -> Result<Option<&FnSigT>, ReadError> {
        if let Some(parts) = self.signature_parts(prog, id) { return Ok(parts.sig.as_ref()); }
        let Some(db) = &self.codedb else { return Ok(None) };
        let epoch = db.program_epoch(prog)?;
        if let Some(slot) = db.access(epoch, |i| i.signatures.get(&id).copied())? {
            return Ok(Some(&db.signatures[slot]));
        }
        let sig = db.read(|r| r.fn_sig(&self.tys, id))?;
        if db.universe() != epoch { return Err(ReadError::Stale); }
        let Some(sig) = sig else { return Ok(None) };
        if !permanent_ty(&self.tys, sig.ret) || sig.params.is_scratch() || sig.params(&self.tys).iter().any(|&t| !permanent_ty(&self.tys, t)) {
            return Err(ReadError::Corrupt);
        }
        db.access(epoch, |i| {
            let slot = *i.signatures.entry(id).or_insert_with(|| db.signatures.push(sig));
            Some(&*db.signatures[slot])
        })
    }

    /// The signature of `id`, which this program does not declare, if it was read before. A
    /// publish asks: it waits for no lock and leaves an index of another epoch alone.
    pub(super) fn stored_sig_ready(&self, prog: &Program, id: DefId) -> Option<Option<&FnSigT>> {
        let Some(db) = &self.codedb else { return Some(None) };
        let epoch = db.program_epoch(prog).ok()?;
        let slot = {
            let index = db.index.try_lock().ok()?;
            if index.universe != Some(epoch) { return None; }
            *index.signatures.get(&id)?
        };
        if db.universe() != epoch { return None; }
        Some(Some(&db.signatures[slot]))
    }

    pub fn try_type_of(&self, prog: &Program, id: DefId) -> Result<Option<TyId>, ReadError> {
        if let Some(db) = &self.codedb {
            if let Some(ty) = self.const_tys.fed_type(&id) { return Ok(Some(ty)); }
            if self.const_tys.declaration(&id).is_none() {
                let env = super::TypingEnv::fully_monomorphized(prog);
                if let Some(ty) = self.alias_tys.get(&(env, id)) { return Ok(Some(ty)); }
                let epoch = db.program_epoch(prog)?;
                let ty = db.read(|r| r.type_of(&self.tys, id))?;
                if db.universe() != epoch { return Err(ReadError::Stale); }
                if ty.is_some_and(|t| !permanent_ty(&self.tys, t)) { return Err(ReadError::Corrupt); }
                if ty.is_some() || !prog.has_def(id) { return Ok(ty); }
            }
        }
        Ok(self.local_type_of(prog, id).ok())
    }

    /// Full declaration order for coherence and inherent lookup. A view is a
    /// distinct answer, never a partial population of the all-crates query.
    pub fn impl_candidates(&self, prog: &Program, query: CandidateQuery) -> Result<Arc<[ImplCandidate]>, ReadError> {
        if let Some(db) = &self.codedb { return Ok(db.candidates(self, prog, query)?.set.headers().clone()); }
        let ids = match query.index {
            ImplIndex::Trait(td) => self.trait_impls_of(prog, td),
            ImplIndex::Inherent(k) => self.inherent.get(&k).map_or(&[][..], Vec::as_slice),
        };
        let mut rows = Vec::with_capacity(ids.len());
        for &def in ids {
            let d = prog.def(def);
            if query.view.is_some_and(|view| !prog.crate_sees(view, d.krate)) { continue; }
            let row = self.impl_row(prog, def).ok_or(ReadError::Unavailable)?;
            let ast = &prog.files[d.file as usize].ast;
            let imp = ast.as_impl(&ast.item(d.item).kind).ok_or(ReadError::Corrupt)?;
            rows.push(ImplCandidate {
                def, krate: d.krate, row,
                polarity: if imp.negative { ClausePolarity::Negative } else { ClausePolarity::Positive },
                generics: self.generic_indices_of(prog, def).clone(), predicates: self.clauses_of(prog, def).into(),
                items: prog.impls[d.sub as usize].items.as_slice().into(),
            });
        }
        Ok(rows.into())
    }

    pub fn generic_provenance(&self, instance: &Instance) -> Result<Option<Arc<GenericProvenance>>, ReadError> {
        if instance.args.is_scratch() { return Err(ReadError::Corrupt); }
        let value = self.codedb.as_ref().ok_or(ReadError::Unavailable)?.read(|r| r.generic_provenance(&self.tys, instance))?;
        if let Some(p) = &value {
            if p.canonical.args.is_scratch() || p.selections.iter().any(|(tr, _)| tr.args.is_scratch())
                || p.normalizations.iter().any(|n| Predicate::dummy(crate::next_solver::PredicateKind::NormalizesTo(*n)).has_scratch()) {
                return Err(ReadError::Corrupt);
            }
        }
        Ok(value)
    }

    pub fn dependent_instances(&self, changed: DefId) -> Result<Arc<[Instance]>, ReadError> {
        let uses = self.codedb.as_ref().ok_or(ReadError::Unavailable)?.read(|r| r.dependent_instances(&self.tys, changed))?;
        if uses.iter().any(|instance| instance.args.is_scratch()) { return Err(ReadError::Corrupt); }
        Ok(uses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::variance::GenericIndices;
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

    struct Signatures(AtomicU64);

    impl TypesCodeDbReader for Signatures {
        type Definition = FrontDefinition;

        fn universe(&self) -> CandidateUniverse { CandidateUniverse { root: [0; 32], declarations: self.0.load(SeqCst) } }
        fn trait_header(&self, _: DefId) -> Result<(bool, GenericIndices), ReadError> { Err(ReadError::Unavailable) }
        fn definition(&self, _: DefId) -> Result<Option<FrontDefinition>, ReadError> { Ok(None) }
        fn type_of(&self, _: &Types, _: DefId) -> Result<Option<TyId>, ReadError> { Ok(None) }
        fn fn_sig(&self, tys: &Types, _: DefId) -> Result<Option<Arc<FnSigT>>, ReadError> { Ok(Some(Arc::new(FnSigT::empty(tys.never)))) }
        fn generic_provenance(&self, _: &Types, _: &Instance) -> Result<Option<Arc<GenericProvenance>>, ReadError> { Ok(None) }
        fn dependent_instances(&self, _: &Types, _: DefId) -> Result<Arc<[Instance]>, ReadError> { Ok(Arc::from([])) }
        fn candidates(&self, _: &Types, _: CandidateQuery) -> Result<Arc<[ImplCandidate]>, ReadError> { Ok(Arc::from([])) }
    }

    /// A probe that waited would hang here: this thread holds the lock.
    #[test]
    fn a_stored_signature_probe_neither_waits_nor_replaces_the_index() {
        let prog = Program::new(&Arc::new(crate::Session::default()));
        let mut tcx = Tcx::new();
        let reader = Arc::new(Signatures(AtomicU64::new(1)));
        tcx.attach_codedb(reader.clone());
        let id = DefId(95);
        let ready = || tcx.fn_sig_ready(&prog, id).map(|sig| sig.unwrap().ret);
        assert_eq!(ready(), None, "nobody read it yet");
        assert_eq!(tcx.fn_sig(&prog, id).unwrap().ret, tcx.tys.never);
        assert_eq!(ready(), Some(tcx.tys.never));
        let db = tcx.codedb.as_ref().unwrap();
        let held = db.index.lock().unwrap();
        assert_eq!(ready(), None, "the index is busy");
        drop(held);
        assert_eq!(ready(), Some(tcx.tys.never));
        reader.0.store(2, SeqCst);
        assert_eq!(ready(), None, "the index is of an older epoch");
        assert_eq!(db.index.lock().unwrap().universe.unwrap().declarations, 1, "a probe must not replace the index");
    }
}
