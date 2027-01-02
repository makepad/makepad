#![forbid(unsafe_code)]

use relax_types::{cfg::CfgSet, codedb_front::FrontDefinition, codedb_types::*, consts::GenericArg,
    infer::InferCtxt, instance::{Instance, InstanceKind}, next_solver::{fulfill::ObligationCtxt, ClausePolarity,
    Goal, ParamEnvId, TraitRef}, program::{DefId, Prim, Program}, tcx::{FnSigT, ImplRow, Tcx, TyKey, TypingMode},
    types::{variance::GenericIndices, AliasTyKind, RegionArgsId, TyId, TyKind, Types}, Session};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst}};

use ClausePolarity::{Negative, Positive};

fn load(p: &mut Program, name: &str, src: &str, deps: &[u32]) -> u32 {
    let path = format!("{name}.rs");
    p.sources = Arc::new(p.sources.overlay(&path, src.as_bytes().into()));
    let deps = deps.iter().map(|&k| (p.crates[k as usize].name, k)).collect();
    p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), deps).unwrap()
}

fn named(p: &Program, name: &str) -> DefId {
    DefId(p.defs.iter().position(|d| p.syms.str(d.name) == name).unwrap() as u32)
}

fn goal(tys: &Types, td: DefId, ty: TyId) -> TraitRef {
    TraitRef::new(tys, td, &[GenericArg::Type(ty)])
}

fn holds(t: &Tcx, p: &Program, tr: TraitRef) -> bool {
    let infcx = InferCtxt::new(t, TypingMode::PostAnalysis, Default::default());
    infcx.evaluate_root_goal(p, Goal { param_env: ParamEnvId::EMPTY, predicate: tr.to_predicate() }, None)
        .is_ok_and(|r| r.certainty.is_yes())
}

fn normalize(t: &Tcx, p: &Program, assoc: DefId) -> TyId {
    let infcx = InferCtxt::new(t, TypingMode::PostAnalysis, Default::default());
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: assoc }, &[GenericArg::Type(t.tys.u32_)]);
    ObligationCtxt::new(&infcx, p).deeply_normalize_ty(&ParamEnvId::EMPTY, alias).unwrap()
}

#[derive(Default)]
struct Reader {
    rows: HashMap<CandidateQuery, Arc<[ImplCandidate]>>,
    definitions: HashMap<DefId, FrontDefinition>,
    types: HashMap<DefId, TyId>,
    epoch: AtomicU64,
    root: AtomicU64,
    calls: AtomicUsize,
    signatures: AtomicUsize,
    fault: Mutex<Option<ReadError>>,
    racing: AtomicBool,
    added: Option<DefId>,
}

impl TypesCodeDbReader for Reader {
    type Definition = FrontDefinition;

    fn universe(&self) -> CandidateUniverse {
        CandidateUniverse { root: [self.root.load(SeqCst) as u8; 32], declarations: self.epoch.load(SeqCst) }
    }
    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError> { Ok(self.definitions.get(&id).cloned()) }
    fn trait_header(&self, _: DefId) -> Result<(bool, GenericIndices), ReadError> {
        Ok((false, GenericIndices { types_consts: vec![0], ..GenericIndices::EMPTY }))
    }
    fn candidates(&self, tys: &Types, query: CandidateQuery) -> Result<Arc<[ImplCandidate]>, ReadError> {
        self.calls.fetch_add(1, SeqCst);
        if let Some(err) = self.fault.lock().unwrap().take() { return Err(err); }
        if self.racing.swap(false, SeqCst) { self.epoch.fetch_add(1, SeqCst); }
        if let Some(td) = self.added {
            if self.epoch.load(SeqCst) == 2 && query.index == ImplIndex::Trait(td) {
                return Ok(Arc::from([ImplCandidate {
                    def: DefId(900_001), krate: 1, polarity: Positive,
                    row: ImplRow { self_ty: tys.intern(TyKind::Param(0)), trait_def: td, ..ImplRow::EMPTY },
                    generics: GenericIndices { types_consts: vec![0], ..GenericIndices::EMPTY },
                    predicates: Arc::from([]), items: Arc::from([]),
                }]));
            }
            return Ok(Arc::from([]));
        }
        self.rows.get(&query).cloned().ok_or(ReadError::Unavailable)
    }
    fn type_of(&self, tys: &Types, id: DefId) -> Result<Option<TyId>, ReadError> {
        if id == DefId(911) {
            return Ok(Some(tys.intern(TyKind::Tuple(tys.mk_list(&[tys.intern(TyKind::Infer(700)), tys.bool_])))));
        }
        Ok(self.types.get(&id).copied())
    }
    fn fn_sig(&self, tys: &Types, _: DefId) -> Result<Option<Arc<FnSigT>>, ReadError> {
        self.signatures.fetch_add(1, SeqCst);
        let ret = if self.epoch.load(SeqCst) == 3 { tys.bool_ } else { tys.u32_ };
        Ok(Some(Arc::new(FnSigT { params: tys.mk_list(&[tys.bool_]), ..FnSigT::empty(ret) })))
    }
    fn generic_provenance(&self, tys: &Types, instance: &Instance) -> Result<Option<Arc<GenericProvenance>>, ReadError> {
        Ok(Some(Arc::new(GenericProvenance {
            canonical: *instance, target_layout_digest: [8; 32],
            selections: Arc::from([(goal(tys, DefId(45), tys.u32_), DefId(90))]), normalizations: Arc::from([]),
        })))
    }
    fn dependent_instances(&self, tys: &Types, _: DefId) -> Result<Arc<[Instance]>, ReadError> {
        Ok([92, 54, 600].map(|id| Instance { def: InstanceKind::Item(DefId(id)), args: tys.mk_list(&[GenericArg::Type(tys.u32_)]) }).into())
    }
}

#[test]
fn eager_and_sparse_tables_dispatch_and_normalize_identically() {
    let mut p = Program::new(&Arc::new(Session::default()));
    let base = load(&mut p, "base", "pub trait Bound {} pub trait Tr { type Out; } pub trait Shape {}
        pub auto trait Sendable {} pub struct S; pub trait Conv<T> {}", &[]);
    let prefix = p.defs.len();
    let dep = load(&mut p, "dep", "
        use base::*;
        impl Bound for u32 {} impl Tr for bool { type Out = bool; }
        impl<T: Bound> Tr for T { type Out = T; }
        impl !Sendable for S {} impl Sendable for u32 {}
        impl Conv<u8> for u32 {} impl Conv<bool> for u32 {}
        impl S { pub fn a() {} } impl u32 { pub fn b() {} } impl &u32 { pub fn c() {} }
        impl (u32, bool) { pub fn d() {} } impl dyn Shape { pub fn e() {} }
        pub fn sample(x: bool) -> u32 { 0 }
    ", &[base]);
    let other = load(&mut p, "other", "impl base::Tr for u8 { type Out = u8; }", &[base]);
    p.resolve_imports();
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    let mut t = Tcx::new();
    // Primitive and tuple impls exercise the same index as sysroot declarations.
    t.collect_declarations(&p);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let tr = named(&p, "Tr");
    let send = named(&p, "Sendable");
    let bound = named(&p, "Bound");
    let conv = named(&p, "Conv");
    let assoc = named(&p, "Out");
    let fun = named(&p, "sample");
    let sig = t.fn_sig(&p, fun).unwrap().clone();
    let mut reader = Reader::default();
    for index in [ImplIndex::Trait(tr), ImplIndex::Trait(bound), ImplIndex::Trait(send), ImplIndex::Trait(conv),
        ImplIndex::Inherent(TyKey::Adt(named(&p, "S"))), ImplIndex::Inherent(TyKey::Prim(Prim::U32)),
        ImplIndex::Inherent(TyKey::Ref), ImplIndex::Inherent(TyKey::Tuple), ImplIndex::Inherent(TyKey::Dyn(named(&p, "Shape")))] {
        for view in [None, Some(dep), Some(other), Some(base)] {
            let query = CandidateQuery { index, view };
            let rows = t.impl_candidates(&p, query).unwrap();
            if view.is_none() { assert!(!rows.is_empty(), "{index:?}"); }
            if index == ImplIndex::Trait(tr) && view.is_none() {
                assert_eq!(rows.len(), 3);
                assert!(rows[1].is_blanket(&t.tys));
                assert!(!rows[1].predicates.is_empty());
                for h in &*rows {
                    let item = h.items[0];
                    reader.definitions.insert(item, p.definition(item).unwrap().unwrap());
                    reader.types.insert(item, t.type_of(&p, item).unwrap());
                }
            }
            reader.rows.insert(query, rows);
        }
    }
    let tr_ids = t.trait_impls_of(&p, tr).to_vec();
    let mut cases = Vec::new();
    let s = t.tys.intern(TyKind::Adt(named(&p, "S"), t.tys.mk_list(&[]), RegionArgsId::EMPTY));
    for goal in [goal(&t.tys, tr, t.tys.bool_), goal(&t.tys, tr, t.tys.u8_), goal(&t.tys, send, s),
        TraitRef::new(&t.tys, conv, &[GenericArg::Type(t.tys.u32_), GenericArg::Type(t.tys.u8_)])] {
        for polarity in [Negative, Positive] {
            for view in [None, Some(dep), Some(other), Some(base)] {
                cases.push((goal, polarity, view, t.relevant_impls(&p, &goal, polarity, view).unwrap()));
            }
        }
    }
    assert!(cases.iter().any(|(_, pol, _, ids)| *pol == Negative && !ids.is_empty()));
    assert_eq!(cases.iter().find(|(g, pol, v, _)| g.def_id == tr && *pol == Positive && v.is_none()).unwrap().3, tr_ids[..2]);
    assert!(holds(&t, &p, goal(&t.tys, tr, t.tys.u32_)));
    let normalized = normalize(&t, &p, assoc);
    assert_eq!(normalized, t.tys.u32_);

    // Preserve this interner's IDs, retire the declaration tables and solver
    // answers, then let only the reader supply those impls and signatures.
    t.retain_collected_prefix(prefix);
    assert_eq!(p.retain_collected_prefix(1), Some(prefix));
    assert!(p.impls.is_empty() && p.files.len() == 1 && !p.has_def(fun));
    assert!(t.impls.is_empty() && t.inherent.is_empty() && t.trait_impls_of(&p, tr).is_empty());
    assert!(t.fn_sig(&p, fun).is_none());
    let reader = Arc::new(reader);
    t.attach_codedb(reader.clone());
    assert_eq!(t.trait_impls_of(&p, tr), tr_ids);
    for (q, expected) in &reader.rows { assert_eq!(t.impl_candidates(&p, *q).unwrap(), *expected); }
    for (g, pol, view, expected) in cases { assert_eq!(t.relevant_impls(&p, &g, pol, view).unwrap(), expected); }
    assert!(holds(&t, &p, goal(&t.tys, tr, t.tys.u32_)));
    assert_eq!(normalize(&t, &p, assoc), normalized);
    let loaded = t.fn_sig(&p, fun).unwrap();
    assert_eq!((loaded.params(&t.tys), loaded.ret, loaded.header), (sig.params(&t.tys), sig.ret, sig.header));
    assert_eq!(reader.calls.load(SeqCst), reader.rows.len());
}

#[test]
fn unloaded_blanket_invalidates_miss_then_hit_and_solver_result() {
    let mut p = Program::new(&Arc::new(Session::default()));
    load(&mut p, "local", "pub trait Mark {}", &[]);
    let mut t = Tcx::new();
    t.collect(&p);
    let td = named(&p, "Mark");
    let tr = goal(&t.tys, td, t.tys.u32_);
    let reader = Arc::new(Reader { added: Some(td), ..Reader::default() });
    t.attach_codedb(reader.clone());
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    *reader.fault.lock().unwrap() = Some(ReadError::Cancelled);
    let cancelled = infcx.try_evaluate_root_goal(&p, Goal { param_env: ParamEnvId::EMPTY, predicate: tr.to_predicate() });
    assert_eq!(cancelled.unwrap_err(), ReadError::Cancelled);
    assert_eq!(reader.calls.swap(0, SeqCst), 1);
    for (epoch, yes) in [(1, false), (2, true), (3, false)] {
        reader.epoch.store(epoch, SeqCst);
        for _ in 0..2 {
            let ids = t.relevant_impls(&p, &tr, Positive, None).unwrap();
            assert_eq!(ids, if yes { vec![DefId(900_001)] } else { vec![] });
            assert_eq!(holds(&t, &p, tr), yes);
        }
        assert_eq!(reader.calls.load(SeqCst), epoch as usize);
    }
    assert!(!p.has_def(DefId(900_001)));
    reader.root.store(7, SeqCst);
    assert!(t.relevant_impls(&p, &tr, Positive, None).unwrap().is_empty());
    assert_eq!(reader.calls.load(SeqCst), 4);
}

/// Every level holds the next one twice. Proved once per path instead of once per type, the auto
/// trait of the outermost level takes 2^40 goals.
#[test]
fn shared_fields_are_proved_once_with_a_metadata_reader() {
    let mut p = Program::new(&Arc::new(Session::default()));
    let mut src = String::from("pub auto trait Mark {} pub struct A<T>(T); pub struct B<T>(T); pub struct L0(u32);");
    for i in 1..=40 { src.push_str(&format!("pub struct L{i}(A<L{0}>, B<L{0}>);", i - 1)); }
    load(&mut p, "local", &src, &[]);
    let mut t = Tcx::new();
    t.collect(&p);
    let td = named(&p, "Mark");
    let last = t.tys.intern(TyKind::Adt(named(&p, "L40"), t.tys.mk_list(&[]), RegionArgsId::EMPTY));
    let tr = goal(&t.tys, td, last);
    let reader = Arc::new(Reader { added: Some(DefId(900_002)), ..Reader::default() });
    t.attach_codedb(reader.clone());
    // A failed read leaves no answer behind.
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    *reader.fault.lock().unwrap() = Some(ReadError::Cancelled);
    let cancelled = infcx.try_evaluate_root_goal(&p, Goal { param_env: ParamEnvId::EMPTY, predicate: tr.to_predicate() });
    assert_eq!(cancelled.unwrap_err(), ReadError::Cancelled);
    for epoch in [1, 2] {
        reader.epoch.store(epoch, SeqCst);
        assert!(holds(&t, &p, tr));
    }
}

#[test]
fn failed_reads_retry_and_owned_answers_survive_scratch() {
    let p = Program::new(&Arc::new(Session::default()));
    let mut t = Tcx::new();
    let td = DefId(400);
    let reader = Arc::new(Reader { added: Some(td), ..Reader::default() });
    t.attach_codedb(reader.clone());
    let tr = goal(&t.tys, td, t.tys.bool_);
    for error in [ReadError::Unavailable, ReadError::Corrupt, ReadError::Cancelled, ReadError::Stale] {
        *reader.fault.lock().unwrap() = Some(error);
        assert_eq!(t.relevant_impls(&p, &tr, Positive, None), Err(error));
    }
    reader.racing.store(true, SeqCst);
    assert_eq!(t.relevant_impls(&p, &tr, Positive, None), Err(ReadError::Stale));
    reader.epoch.store(2, SeqCst);
    let (tuple, sig, uses, provenance) = {
        let _scratch = t.tys.enter_scratch();
        let tuple = t.type_of(&p, DefId(911)).unwrap();
        assert!(!tuple.is_scratch());
        assert!(t.tys.intern(TyKind::Infer(701)).is_scratch());
        let sig = t.try_fn_sig(&p, DefId(95)).unwrap().unwrap();
        assert_eq!(t.relevant_impls(&p, &tr, Positive, None).unwrap(), [DefId(900_001)]);
        let uses = t.dependent_instances(td).unwrap();
        let provenance = t.generic_provenance(&uses[2]).unwrap().unwrap();
        (tuple, sig, uses, provenance)
    };
    assert!(matches!(t.tys.kind(tuple), TyKind::Tuple(list) if !list.is_scratch()));
    assert_eq!(uses.len(), 3);
    assert_eq!(provenance.canonical, uses[2]);
    assert_eq!(provenance.selections[0].0.self_ty(&t.tys), t.tys.u32_);
    assert_eq!(reader.calls.load(SeqCst), 6);
    assert_eq!(sig.params(&t.tys), &[t.tys.bool_]);
    assert_eq!(t.fn_sig(&p, DefId(95)).unwrap().ret, t.tys.u32_);
    reader.epoch.store(3, SeqCst);
    assert_eq!(t.fn_sig(&p, DefId(95)).unwrap().ret, t.tys.bool_);
    assert_eq!(reader.signatures.load(SeqCst), 2);
    assert_eq!(sig.ret, t.tys.u32_);
}
