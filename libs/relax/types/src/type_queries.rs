// ported from N:rustc_middle/src/mir/interpret/queries.rs @8d1a764
// ported from N:rustc_hir_typeck/src/lib.rs @8d1a764
//! Type properties on the shared query engine. Tcx owns tables; providers borrow the
//! collected program. rustc_middle/src/ty/context.rs:258 and query/plumbing.rs:25.

pub(crate) mod place_types;
use crate::types::AliasTyKind;
use crate::types::AliasTy;
use crate::fxhash::HashSet;
use crate::program::{DefId, DefKind, Program};
use crate::query::{Fingerprint, QueryEngine, QueryError, QueryId, QueryTable};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::{TyId, TyKind};
use std::hash::{Hash, Hasher};
use crate::const_eval::{ConstEvalKey, ErrorHandled, EvalToValTreeResult};
use crate::ast::ItemKind;
use crate::consts::GenericArg;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct TypeKey { env: TypingEnv, ty: TyId }

struct KeyHasher(crate::sip::Sip128);
impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) { self.0.write(bytes); }
    fn finish(&self) -> u64 { self.0.clone().finish128() as u64 }
}

// Interned identities are session-local, as are these tables. Q7 must replace this
// encoding with DefPath/type encodings before persisting any of these nodes.
fn type_fp(key: &TypeKey) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    key.hash(&mut h);
    Fingerprint(h.0.finish128())
}

fn property_bool_fp(value: &bool) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    value.hash(&mut h);
    Fingerprint(h.0.finish128())
}
fn property_ty_fp(value: &Result<TyId, crate::next_solver::NoSolution>) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    value.map_or(u32::MAX, |t| t.0).hash(&mut h);
    Fingerprint(h.0.finish128())
}

fn const_key_fp(key: &ConstEvalKey) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    key.hash(&mut h);
    Fingerprint(h.0.finish128())
}

fn const_value_fp(value: &EvalToValTreeResult) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    match value {
        Ok(value) => { 0u8.hash(&mut h); value.hash(&mut h); }
        Err(ErrorHandled::TooGeneric) => 1u8.hash(&mut h),
        // Distinguish reported failure from unresolved generic inputs.
        Err(ErrorHandled::Reported(error)) => { 2u8.hash(&mut h); format!("{error:?}").hash(&mut h); }
    }
    Fingerprint(h.0.finish128())
}

fn coherence_key_fp(key: &(u32, DefId)) -> Fingerprint {
    Fingerprint::from_bytes(&((key.0 as u64) << 32 | key.1.0 as u64).to_le_bytes())
}
fn type_param_key_fp(key: &(DefId, u32, crate::program::Sym)) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    key.hash(&mut h);
    Fingerprint(h.0.finish128())
}
pub struct QueryCx {
    // Checked before the offline walk, still waiting for a first consumer.
    // The query table remains the only owner of the cached result.
    awaiting_lower: Vec<std::sync::atomic::AtomicBool>,
    file_count: u32,
    crate_count: u32,
    type_param_clauses: QueryTable<(DefId, u32, crate::program::Sym), Vec<crate::next_solver::Predicate>>,
    specialization_graph: QueryTable<(u32, DefId), bool>,
    inherent_overlap: QueryTable<DefId, bool>,
    pub(crate) engine: QueryEngine,
    pub(crate) declarations: crate::next_solver::sizedness::DeclarationQueries,
    pub(crate) solver: crate::next_solver::search_graph::SolverCache,
    drop: QueryTable<TypeKey, bool>,
    freeze: QueryTable<TypeKey, bool>,
    normalize: QueryTable<TypeKey, Result<TyId, crate::next_solver::NoSolution>>,
    const_eval: QueryTable<ConstEvalKey, EvalToValTreeResult>,
    param_env: QueryTable<DefId, crate::tcx::ParamEnvId>,
    pub(crate) compare_impl_item: QueryTable<DefId, Result<(), crate::next_solver::NoSolution>>,
    typeck: QueryTable<DefId, (u64, std::sync::Arc<crate::typeck::Body>)>,
    opaque_generics: QueryTable<DefId, crate::next_solver::rpitit::OpaqueGenerics>,
    variances: QueryTable<DefId, crate::types::variance::Variances>,
    lifetime_names: QueryTable<DefId, (u64, std::sync::Arc<crate::tcx::lifetime_resolve::LifetimeResolution>)>,
    resolved_bound_vars: QueryTable<DefId, (u64, std::sync::Arc<crate::tcx::resolve_bound_vars::ResolveBoundVars>)>,
    /// a lazily parsed fn's bound variables with its body's (`resolved_bound_vars` holds its
    /// signature's alone, so no signature query opens the body)
    resolved_body_bound_vars: QueryTable<DefId, (u64, std::sync::Arc<crate::tcx::resolve_bound_vars::ResolveBoundVars>)>,
    pub(crate) opaque_hidden_type: QueryTable<DefId, Result<TyId, crate::next_solver::NoSolution>>,
    /// rustc_middle/src/query/mod.rs codegen_select_candidate (PseudoCanonicalInput<TraitRef>)
    /// (with the post-boot loader's misses of its computation: they travel with the cached
    /// answer, as Body::deferred_misses do, so every reader fails for the same skipped modules)
    codegen_select: QueryTable<(TypingEnv, crate::next_solver::TraitRef), (Result<crate::next_solver::select::ImplSource, crate::next_solver::codegen::CodegenObligationError>, Misses)>,
    /// rustc_middle/src/query/mod.rs resolve_instance_raw (PseudoCanonicalInput<(DefId, GenericArgsRef)>)
    resolve_instance: QueryTable<(TypingEnv, DefId, crate::types::TyList), (Result<crate::instance::Instance, crate::next_solver::codegen::CodegenObligationError>, Misses)>,
    /// rustc_middle/src/query/mod.rs dyn_compatibility_violations (per trait)
    dyn_compatibility: QueryTable<DefId, Vec<DefId>>,
    /// rustc_middle/src/query/mod.rs own_existential_vtable_entries (per trait)
    own_vtable_entries: QueryTable<DefId, Vec<DefId>>,
    /// rustc_middle/src/query/mod.rs first_method_vtable_slot (per trait ref)
    first_vtable_slot: QueryTable<crate::next_solver::TraitRef, (usize, Misses)>,
}

/// None when nothing was missed, as nearly always: a cache hit then touches no shared count.
pub(crate) type Misses = Option<std::sync::Arc<[(u32, String)]>>;

/// `f` with this thread's miss notes started clean; returns its value and its misses, and
/// leaves the enclosing notes plus these.
pub(crate) fn collect_misses<R>(f: impl FnOnce() -> R) -> (R, Vec<(u32, String)>) {
    let enclosing = crate::program::missing_save();
    let r = f();
    let misses = crate::program::take_missing();
    crate::program::missing_restore(enclosing);
    if !misses.is_empty() { crate::program::note_misses(&misses); }
    (r, misses)
}

pub(crate) fn with_misses<R>(f: impl FnOnce() -> R) -> (R, Misses) {
    let (r, misses) = collect_misses(f);
    (r, (!misses.is_empty()).then(|| misses.into()))
}

/// Retire the answers that nothing else holds and `kept` does not name. They are freed before
/// this returns, since they can hold those of the table retired next, but on every worker.
fn retire_shared<T: Send + Sync>(table: &mut QueryTable<DefId, (u64, std::sync::Arc<T>)>, engine: &mut QueryEngine, kept: &dyn Fn(&T) -> bool) -> usize {
    let retired = std::cell::RefCell::new(Vec::new());
    let values = table.compact_between_waves(engine, &|_, v| {
        let keep = std::sync::Arc::strong_count(&v.1) > 1 && kept(&v.1);
        if !keep { retired.borrow_mut().push(v.1.clone()); }
        keep
    });
    let mut retired = retired.into_inner();
    let per = retired.len().div_ceil(crate::preload::jobs()).max(1024);
    crate::pool::scope(move |scope| {
        while retired.len() > per {
            let part = retired.split_off(retired.len() - per);
            scope.spawn(move || drop(part));
        }
        drop(retired);
    });
    values
}

fn hash_fp<T: Hash>(value: &T) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    value.hash(&mut h);
    Fingerprint(h.0.finish128())
}

// A recomputed whole-owner result changes its fingerprint even when its return
// type is unchanged: node coordinates, call decisions and captures may differ.
fn typeck_fp(value: &(u64, std::sync::Arc<crate::typeck::Body>)) -> Fingerprint {
    Fingerprint::from_bytes(&value.0.to_le_bytes())
}
fn opaque_def_fp(def: &DefId) -> Fingerprint { Fingerprint::from_bytes(&def.0.to_le_bytes()) }
fn opaque_ty_fp(ty: &Result<TyId, crate::next_solver::NoSolution>) -> Fingerprint { Fingerprint::from_bytes(&ty.map_or(u32::MAX, |t| t.0).to_le_bytes()) }

// Lead decision 52 (R1): declaration inputs are per crate. Input (0, k) is the
// declarations crate k can see -- its own and those of its transitive dependencies --
// so a declaration edit changes the inputs of the crates that can see it
// (reload::crates_seeing_edit), as rustc recompiles only those crates and decodes
// every other crate's answers from metadata. Input (0, ALL_CRATES) is every crate's
// declarations: const_eval, representability of an instantiated ADT and any type-keyed
// query whose key is not a plain post-analysis type read it (read_type_declarations).
pub(crate) const DECLARATIONS: QueryId = QueryId { kind: 0, key: ALL_CRATES };
const ALL_CRATES: u32 = u32::MAX;
const FILE_BODIES: u16 = 21;

/// Memory report (RELAX_MEM_REPORT): per typeck owner (first read ms, last read ms, reads,
/// reads more than 2 s after the first) -- who still reads a Body after its owner is lowered.
static TYPECK_READS: relax_session::sync::Mutex<Option<crate::fxhash::HashMap<u32, (u64, u64, u32, u32)>>> = relax_session::sync::Mutex::new(None);
static TYPECK_READS_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn note_typeck_read(def: DefId) {
    let ms = TYPECK_READS_T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
    let mut g = TYPECK_READS.lock().unwrap_or_else(|e| e.into_inner());
    let e = g.get_or_insert_with(Default::default).entry(def.0).or_insert((ms, ms, 0, 0));
    e.1 = ms;
    e.2 += 1;
    if ms > e.0 + 2000 { e.3 += 1; }
}

impl QueryCx {
    pub fn disable_incremental(&mut self) {
        self.engine.disable_incremental();
    }

    /// memory report (RELAX_MEM_REPORT): the solver cache and the bound-vars tables
    pub fn mem_lines(&self, tys: &crate::types::Types) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let mut p = |name: &str, (n, b): (usize, usize)| out.push((format!("qt {} ({})", name, n), b as u64));
        p("resolved_bound_vars", self.resolved_bound_vars.mem_stats(&|_, v| { let (a, b) = v.1.heap_bytes_split(); if std::sync::Arc::strong_count(&v.1) > 1 { 8 } else { 16 + std::mem::size_of::<crate::tcx::resolve_bound_vars::ResolveBoundVars>() + a + b } }));
        p("resolved_body_bound_vars", self.resolved_body_bound_vars.mem_stats(&|_, v| { let (a, b) = v.1.heap_bytes_split(); if std::sync::Arc::strong_count(&v.1) > 1 { 8 } else { 16 + std::mem::size_of::<crate::tcx::resolve_bound_vars::ResolveBoundVars>() + a + b } }));
        p("lifetime_names Arc<LifetimeResolution>", self.lifetime_names.mem_stats(&|_, v| if std::sync::Arc::strong_count(&v.1) > 2 { 8 } else { 16 + v.1.heap_bytes() }));
        p("needs_drop", self.drop.mem_stats(&|_, _| 0));
        p("freeze", self.freeze.mem_stats(&|_, _| 0));
        p("normalize", self.normalize.mem_stats(&|_, _| 0));
        p("typeck slots", self.typeck.mem_stats(&|_, _| 0));
        p("codegen_select", self.codegen_select.mem_stats(&|_, _| 0));
        out.extend(self.solver.mem_lines());
        {
            use std::sync::atomic::Ordering::Relaxed;
            out.push((format!("qt settle retirement: {} values retired, {} derived again since", crate::query::RETIRED_VALUES.load(Relaxed), crate::query::RECOMPUTED_VALUES.load(Relaxed)), 0));
        }
        {
            // keys hold an interned list id: 4 B, no heap. A Vec<TyId> key (the previous layout)
            // was 20 B more inline plus an exact-size heap block (glibc chunk: len * 4 + 8 rounded
            // up to 16, at least 32), held twice: by the slot and by the shard's key index.
            let stats = self.resolve_instance.mem_stats(&|_, _| 0);
            let mut vec_keys = 0usize;
            let inline = std::mem::size_of::<(TypingEnv, DefId, Vec<TyId>)>() - std::mem::size_of::<(TypingEnv, DefId, crate::types::TyList)>();
            self.resolve_instance.for_each(&mut |k, _, _| {
                let n = tys.list(k.2).len();
                vec_keys += 2 * (inline + if n == 0 { 0 } else { (n * 4 + 8).div_ceil(16).max(2) * 16 });
            });
            out.push((format!("qt resolve_instance ({}; {} B; Vec<TyId> keys would add {} B)", stats.0, stats.1, vec_keys), stats.1 as u64));
        }
        {
            let mut acc = std::collections::BTreeMap::new();
            let (mut n, mut shared) = (0u64, 0u64);
            let mut prev = 0u64;
            self.typeck.for_each(&mut |_, v, _| {
                n += 1;
                if std::sync::Arc::strong_count(&v.1) > 1 { shared += 1; }
                v.1.mem_breakdown(&mut acc);
                prev += v.1.prev_layout_bytes(tys) as u64;
            });
            let total: u64 = acc.values().map(|x| x.1).sum();
            out.push((format!("qt typeck bodies ({n}; {shared} also held elsewhere; {total} B; previous layout {prev} B)"), total));
            // reads: [generic owner][read in the last 10 s] -> (bodies, bytes, reads, late reads)
            let now = TYPECK_READS_T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
            let reads = TYPECK_READS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
            let mut cls = [[(0u64, 0u64, 0u64, 0u64); 2]; 2];
            self.typeck.for_each(&mut |def, v, _| {
                let (_, last, n, late) = reads.get(&def.0).copied().unwrap_or((0, 0, 0, 0));
                let c = &mut cls[!v.1.args.is_empty() as usize][(now.saturating_sub(last) < 10_000) as usize];
                c.0 += 1;
                c.1 += (std::mem::size_of::<crate::typeck::Body>() + v.1.heap_bytes()) as u64;
                c.2 += n as u64;
                c.3 += late as u64;
            });
            for (g, gname) in [(0, "non-generic"), (1, "generic")] {
                for (r, rname) in [(0, "idle 10 s"), (1, "read in the last 10 s")] {
                    let c = cls[g][r];
                    out.push((format!("  typeck reads: {gname} owners, {rname}: {} bodies, {} reads, {} reads > 2 s after the first; {} B", c.0, c.2, c.3, c.1), c.1));
                }
            }
            for (k, (e, b)) in acc {
                out.push((format!("  typeck.{k} ({e}; {b} B)"), b));
            }
        }
        out
    }
    pub(crate) fn read_declarations(&self) -> Result<Fingerprint, QueryError> {
        self.engine.input(DECLARATIONS.kind, DECLARATIONS.key)
    }
    pub(crate) fn engine_mem_lines(&self) -> Vec<(String, u64)> { self.engine.mem_lines() }

    pub fn new() -> Self {
        let mut engine = QueryEngine::new();
        engine.register_input(DECLARATIONS.kind, DECLARATIONS.key, Fingerprint::from_bytes(b"declarations")).unwrap();
        engine.set_input(DECLARATIONS.kind, DECLARATIONS.key, Fingerprint::from_bytes(&0u64.to_le_bytes())).unwrap();
        Self { awaiting_lower: Vec::new(), file_count: 0, crate_count: 0, type_param_clauses: QueryTable::new(20, type_param_key_fp, item_bounds_fp), specialization_graph: QueryTable::new(18, coherence_key_fp, property_bool_fp), inherent_overlap: QueryTable::new(19, opaque_def_fp, property_bool_fp), opaque_generics: QueryTable::new(15, opaque_def_fp, opaque_generics_fp), variances: QueryTable::new(17, opaque_def_fp, variances_fp), lifetime_names: QueryTable::new(13, opaque_def_fp, |v| Fingerprint::from_bytes(&v.0.to_le_bytes())), resolved_bound_vars: QueryTable::new(14, opaque_def_fp, |v| Fingerprint::from_bytes(&v.0.to_le_bytes())), resolved_body_bound_vars: QueryTable::new(27, opaque_def_fp, |v| Fingerprint::from_bytes(&v.0.to_le_bytes())), param_env: QueryTable::new(12, opaque_def_fp, param_env_fp), compare_impl_item: QueryTable::new(11, opaque_def_fp, |r| property_bool_fp(&r.is_ok())), typeck: QueryTable::new(10, opaque_def_fp, typeck_fp), opaque_hidden_type: QueryTable::new(9, opaque_def_fp, opaque_ty_fp), engine, declarations: crate::next_solver::sizedness::DeclarationQueries::new(), solver: Default::default(), drop: QueryTable::new(1, type_fp, property_bool_fp), freeze: QueryTable::new(2, type_fp, property_bool_fp), normalize: QueryTable::new(3, type_fp, property_ty_fp),
            const_eval: QueryTable::new(4, const_key_fp, const_value_fp),
            codegen_select: QueryTable::new(22, hash_fp, hash_fp), resolve_instance: QueryTable::new(23, hash_fp, hash_fp),
            dyn_compatibility: QueryTable::new(24, opaque_def_fp, hash_fp), own_vtable_entries: QueryTable::new(25, opaque_def_fp, hash_fp),
            first_vtable_slot: QueryTable::new(26, hash_fp, hash_fp) }
    }

    /// Publish only under the same exclusive Tcx borrow that edits the tables.
    /// `visible`: the crates that can see the change (None: all of them).
    pub(crate) fn collected(&mut self, epoch: u64, visible: Option<&[bool]>) {
        self.collected_with_solver(epoch, visible, false);
    }

    pub(crate) fn collected_with_solver(&mut self, epoch: u64, visible: Option<&[bool]>, keep_solver: bool) {
        let fp = Fingerprint::from_bytes(&epoch.to_le_bytes());
        self.engine.set_input(DECLARATIONS.kind, DECLARATIONS.key, fp).unwrap();
        if let Some(visible) = visible { self.register_crates(visible.len()); }
        for krate in 0..self.crate_count {
            if visible.map_or(true, |v| v.get(krate as usize).copied().unwrap_or(true)) {
                self.engine.set_input(DECLARATIONS.kind, krate, fp).unwrap();
            }
        }
        let solver = &mut self.solver;
        if keep_solver {
            let before = solver.cached_len();
            solver.remove_misses();
            if std::env::var_os("RELAX_INVALIDATION_TRACE").is_some() { eprintln!("invalidation-trace: solver dropped={} kept={}", before - solver.cached_len(), solver.cached_len()); }
            return;
        }
        let retired = std::mem::take(solver);
        if std::env::var_os("RELAX_INVALIDATION_TRACE").is_some() { eprintln!("invalidation-trace: solver dropped={} kept=0", retired.cached_len()); }
        // Freeing a session's worth of solver entries took ~0.4 s of every declaration edit
        // (lead decision 52 R1); nothing reads the retired cache, so it is freed off the
        // edit's critical path. (rustc starts each incremental session with an empty cache.)
        if retired.len() > 4096 {
            let _ = crate::run_threads::spawn("run-solver-free", move || drop(retired));
        }
    }

    /// The signature and body queries own their results. Once declaration
    /// checking has joined, release the resolutions used to make them.
    pub fn retire_resolutions(&mut self) -> usize {
        // A shared singleton is pinned by its interner even with no
        // readers. Release body answers before their signature and names.
        let live = self.engine.incremental();
        let mut values = retire_shared(&mut self.resolved_body_bound_vars, &mut self.engine, &|v| live || !v.is_trivial());
        values += retire_shared(&mut self.resolved_bound_vars, &mut self.engine, &|v| live || !v.is_trivial());
        values += retire_shared(&mut self.lifetime_names, &mut self.engine, &|v| live || !v.is_empty());
        values
    }

    /// Settle-time retirement (caller: exclusive Tcx borrow, FRONT_RW written): the solver cache and the
    /// values of the type-side query tables that a query derives again on demand. A body checked
    /// ahead that something else still holds (a second Arc) is not retired. Returns the number of
    /// table values and solver entries dropped.
    pub(crate) fn retire_settled(&mut self) -> (usize, usize) {
        // a body with errors is kept: recomputing it would report the taint message instead of its
        // errors (the diagnostics context drops repeated reports)
        let mut values = self.typeck.retire(&|_, v| std::sync::Arc::strong_count(&v.1) > 1 || !v.1.errors.is_empty());
        values += self.retire_resolutions();
        values += self.resolve_instance.retire(&|_, _| false);
        values += self.codegen_select.retire(&|_, _| false);
        let retired = std::mem::take(&mut self.solver);
        let entries = retired.cached_len();
        let _ = crate::run_threads::spawn("run-solver-free", move || drop(retired));
        (values, entries)
    }

    /// A check finished every body of crate `krate`: the solver's proof trees go, which are read
    /// while one diagnostic or opaque type is worked out and then never again (a reader has its
    /// own copy, so this is safe beside the other crates' checks). Returns how many went.
    ///
    /// The crate's bound-variable and lifetime-name resolutions stay, though nothing of the crate
    /// reads them again: a body of a later crate that asked for one would derive it anew, and be
    /// the first to read that item's text (body_facts.rs `item_text`). A check's stored verdicts
    /// rest on the owners phase having computed every such cell, so that no import use depends
    /// on which bodies ran (check_reuse_tests: "items resolved in a body").
    pub(crate) fn release_crate_memos(&self, _prog: &Program, _krate: u32) -> usize {
        self.solver.clear_proof_trees()
    }

    /// Between two waves of a check's bodies, with no thread inside the type context: once the
    /// solver cache holds `max_bytes` or more (approximately) it is dropped whole, as a
    /// declaration edit drops it (`collected_with_solver`), and with it the instance and impl
    /// selections the next wave derives again. Body facts, errors, signatures, ADTs and types are
    /// other tables' and stay. Returns (solver entries dropped, query values retired); (0, 0)
    /// under the cap.
    pub(crate) fn check_wave_checkpoint(&mut self, max_bytes: usize) -> (usize, usize) {
        if self.solver.approx_bytes() < max_bytes {
            return (0, 0);
        }
        let retired = std::mem::take(&mut self.solver);
        let entries = retired.len();
        let values = self.resolve_instance.retire(&|_, _| false) + self.codegen_select.retire(&|_, _| false);
        // (freed off the check's thread: the next wave starts meanwhile)
        if entries > 4096 {
            let _ = crate::run_threads::spawn("run-solver-free", move || drop(retired));
        }
        (entries, values)
    }

    /// Drops the stored type checks of the fns `done` names that nothing reads again
    /// (`Tcx::release_checked_bodies`). A body something holds, or one with errors or missed
    /// files (checked again, it would say another thing), is kept.
    fn release_bodies(&self, done: &dyn Fn(DefId, &crate::typeck::Body) -> bool) -> usize {
        self.typeck.retire(&|&d, v| {
            std::sync::Arc::strong_count(&v.1) > 1 || !v.1.errors.is_empty() || !v.1.deferred_misses.is_empty() || !done(d, &v.1)
        })
    }

    pub fn register_crates(&mut self, count: usize) {
        while self.crate_count < count as u32 {
            let krate = self.crate_count;
            self.engine.register_input(DECLARATIONS.kind, krate, Fingerprint::from_bytes(&(krate as u64 | 1 << 40).to_le_bytes())).unwrap();
            self.engine.set_input(DECLARATIONS.kind, krate, Fingerprint::default()).unwrap();
            self.crate_count += 1;
        }
    }

    /// The declarations an owner of crate `krate` can see. rustc's separate compilation:
    /// a crate's queries observe only its own and its dependencies' declarations; the
    /// orphan rules keep a downstream crate's impls out of every upstream goal.
    pub(crate) fn read_crate_declarations(&self, krate: u32) -> Result<Fingerprint, QueryError> {
        if krate >= self.crate_count { return self.read_declarations(); }
        self.engine.input(DECLARATIONS.kind, krate)
    }

    /// The declaration inputs a type-keyed query reads (lead decision 52 R1): under the empty
    /// environment after analysis, the answer for a type depends only on the declarations of
    /// the crates naming its items -- impls of a trait for it live in the trait's or a named
    /// type's crate (orphan rules), its fields are declared in its ADTs' crates -- and each
    /// crate's input covers its dependencies. Any other key (a generic environment, opaque
    /// types being defined, a closure, an unevaluated constant, ...) reads every crate.
    fn read_type_declarations(&self, tcx: &Tcx, prog: &Program, key: &TypeKey) -> Result<(), QueryError> {
        self.read_key_declarations(tcx, prog, key.env, &[key.ty], &[])
    }

    fn read_key_declarations(&self, tcx: &Tcx, prog: &Program, env: TypingEnv, types: &[TyId], defs: &[DefId]) -> Result<(), QueryError> {
        use crate::consts::ConstKind;
        // The traversal below only establishes incremental invalidation edges.
        if !self.engine.incremental() { return Ok(()); }
        let all = |q: &Self| q.read_declarations().map(|_| ());
        if env.param_env != crate::tcx::ParamEnvId::EMPTY || !matches!(env.mode, crate::tcx::TypingMode::PostAnalysis | crate::tcx::TypingMode::Codegen) {
            return all(self);
        }
        let mut crates: Vec<u32> = Vec::new();
        let add = |d: DefId, crates: &mut Vec<u32>| -> bool {
            if d == crate::program::NO_DEF || (d.0 as usize) >= prog.defs.len() { return false; }
            let k = prog.def(d).krate;
            if !crates.contains(&k) { crates.push(k); }
            true
        };
        for &d in defs { if !add(d, &mut crates) { return all(self); } }
        let mut todo = types.to_vec();
        while let Some(t) = todo.pop() {
            if todo.len() > 256 { return all(self); }
            let known = match tcx.tys.kind(t) {
                TyKind::Shape(_) | TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Error | TyKind::Param(_) => true,
                TyKind::Tuple(ts) => { todo.extend_from_slice(tcx.tys.list(*ts)); true }
                TyKind::Slice(x) | TyKind::Ptr(_, x) | TyKind::Ref(_, x, _) => { todo.push(*x); true }
                TyKind::Array(x, c) => { todo.push(*x); match tcx.tys.const_kind(*c) { ConstKind::Value(v) => { todo.push(v.ty); true } _ => false } }
                TyKind::Const(c) => match tcx.tys.const_kind(*c) { ConstKind::Value(v) => { todo.push(v.ty); true } _ => false },
                TyKind::Adt(d, args, _) | TyKind::FnDef(d, args, _) => { todo.extend_from_slice(tcx.tys.list(*args)); add(*d, &mut crates) }
                TyKind::Foreign(d) => add(*d, &mut crates),
                TyKind::FnPtr(ps, r, _, _) => { todo.extend_from_slice(tcx.tys.list(*ps)); todo.push(*r); true }
                TyKind::Alias(_, a) => { todo.extend_from_slice(tcx.tys.list(a.args)); add(a.kind.def_id(), &mut crates) }
                TyKind::Dyn(p, args, bindings, _, _, _, autos) => {
                    let mut ok = *p == crate::program::NO_DEF || add(*p, &mut crates);
                    todo.extend(tcx.tys.list(*args).iter().copied());
                    for &(d, x, _) in tcx.tys.list(*bindings).iter() { ok &= add(d, &mut crates); todo.push(x); }
                    for &d in tcx.tys.list(*autos).iter() { ok &= add(d, &mut crates); }
                    ok
                }
                _ => false,
            };
            if !known { return all(self); }
        }
        if crates.is_empty() { return all(self); }
        for k in crates { self.read_crate_declarations(k)?; }
        Ok(())
    }

    fn read_trait_ref_declarations(&self, tcx: &Tcx, prog: &Program, env: TypingEnv, tr: &crate::next_solver::TraitRef) -> Result<(), QueryError> {
        if !self.engine.incremental() { return Ok(()); }
        let mut types = Vec::new();
        for arg in tcx.tys.list(tr.args) {
            match arg {
                GenericArg::Type(ty) => types.push(*ty),
                GenericArg::Const(c) => types.push(tcx.tys.intern(TyKind::Const(*c))),
                GenericArg::Lifetime(_) => {},
            }
        }
        self.read_key_declarations(tcx, prog, env, &types, &[tr.def_id])
    }

    /// Only incremental queries consume the edge. A one-shot check has no
    /// next revision and need not look up the fingerprint on every cell hit.
    pub(crate) fn read_def_declarations(&self, prog: &Program, def: DefId) -> Result<(), QueryError> {
        if !self.engine.incremental() { return Ok(()); }
        // (a body-local definition reads its own crate's, as its owner)
        let def = def.skeleton();
        if (def.0 as usize) >= prog.defs.len() { return self.read_declarations().map(|_| ()); }
        self.read_crate_declarations(prog.def(def).krate).map(|_| ())
    }

    pub fn register_files(&mut self, count: usize) {
        while self.file_count < count as u32 {
            let file = self.file_count;
            self.engine.register_input(FILE_BODIES, file, Fingerprint::from_bytes(&file.to_le_bytes())).unwrap();
            self.engine.set_input(FILE_BODIES, file, Fingerprint::default()).unwrap();
            self.file_count += 1;
        }
    }

    pub(crate) fn file_bodies_changed(&mut self, files: &[u32], epoch: u64) {
        for &file in files {
            self.register_files(file as usize + 1);
            self.engine.set_input(FILE_BODIES, file, Fingerprint::from_bytes(&epoch.to_le_bytes())).unwrap();
        }
    }

    // Lead design rounds 47-48. Nightly resolve_bound_vars.rs:253-285,430-442
    // traverses whole owners. File-relative nodes require the entire edited file
    // to change, including unchanged siblings: an owner without a body too (a struct,
    // an impl, a trait), whose lifetime uses are keyed by its file's nodes and positions,
    // which an edit of any body in the file renumbers (an edited version is parsed whole).
    fn read_owner(&self, prog: &Program, owner: DefId) -> Result<(), QueryError> {
        if !self.engine.incremental() { return Ok(()); }
        self.read_def_declarations(prog, owner)?;
        self.engine.input(FILE_BODIES, prog.def(owner).file)?;
        Ok(())
    }

}

pub(crate) struct Providers<'a> { pub(crate) tcx: &'a Tcx, pub(crate) prog: &'a Program }
impl Providers<'_> {
    pub(crate) fn force(&self, id: QueryId) -> Result<(), QueryError> {
        let q = &self.tcx.queries;
        match id.kind {
            20 => { self.type_param_clauses(q.type_param_clauses.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            22 => { let _ = self.codegen_select_candidate(q.codegen_select.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            23 => { let _ = self.resolve_instance_raw(q.resolve_instance.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            24 => { self.dyn_compatibility_violations(q.dyn_compatibility.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            25 => { self.own_existential_vtable_entries(q.own_vtable_entries.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            26 => { self.first_method_vtable_slot(q.first_vtable_slot.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            18 => { self.specialization_graph(q.specialization_graph.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            19 => { self.crate_inherent_impls_overlap_check(q.inherent_overlap.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            15 => { self.opaque_generics(q.opaque_generics.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            17 => { self.variances_of(q.variances.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            13 => { self.resolve_lifetime_names(q.lifetime_names.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            14 => { self.resolve_bound_vars(q.resolved_bound_vars.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            27 => { self.resolve_bound_vars_with_body(q.resolved_body_bound_vars.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            1 => { self.needs_drop(q.drop.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            2 => { self.is_freeze(q.freeze.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            12 => { self.param_env(q.param_env.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            11 => { let _ = self.compare_impl_item(q.compare_impl_item.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            10 => { self.typeck(q.typeck.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            9 => { let _ = self.type_of_opaque_hir_typeck(q.opaque_hidden_type.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            3 => { let _ = self.try_normalize_generic_arg_after_erasing_regions(q.normalize.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            4 => { let _ = self.const_eval_resolve(q.const_eval.key(id.key).ok_or(QueryError::MissingQuery(id))?)?; }
            5..=8 => self.force_declaration(id)?,
            _ => return Err(QueryError::MissingQuery(id)),
        }
        Ok(())
    }

    pub(crate) fn specialization_graph(&self, key: (u32, DefId)) -> Result<bool, QueryError> {
        self.specialization_graph_with(key, None)
    }
    /// `impls`: the trait's impls in program order when the caller has them (coherence_check).
    fn specialization_graph_with(&self, key: (u32, DefId), impls: Option<&[DefId]>) -> Result<bool, QueryError> {
        let q=&self.tcx.queries;
        q.specialization_graph.get(&q.engine,key,&mut |(krate,def)| {
            q.read_crate_declarations(krate)?;
            q.read_def_declarations(self.prog, def)?;
            Ok(match impls {
                Some(impls) => crate::next_solver::specialization_graph::specialization_graph_of(self.tcx,self.prog,krate,def,impls),
                None => crate::next_solver::specialization_graph::specialization_graph(self.tcx,self.prog,krate,def),
            })
        },&|id| self.force(id))
    }
    pub(crate) fn crate_inherent_impls_overlap_check(&self, krate: DefId) -> Result<bool, QueryError> {
        self.inherent_overlap_with(krate, None)
    }
    fn inherent_overlap_with(&self, krate: DefId, impls: Option<&[DefId]>) -> Result<bool, QueryError> {
        let q=&self.tcx.queries;
        q.inherent_overlap.get(&q.engine,krate,&mut |krate| {
            q.read_crate_declarations(krate.0)?;
            use crate::next_solver::inherent_impls_overlap as overlap;
            Ok(match impls {
                Some(ids) => overlap::check_impls(self.tcx, self.prog, krate.0, ids.iter().copied()),
                None => overlap::crate_inherent_impls_overlap_check(self.tcx, self.prog, krate.0),
            })
        },&|id| self.force(id))
    }
    pub(crate) fn opaque_generics(&self, def: DefId) -> Result<crate::next_solver::rpitit::OpaqueGenerics, QueryError> {
        let q = &self.tcx.queries;
        q.opaque_generics.get(&q.engine, def, &mut |def| {
            q.read_def_declarations(self.prog, def)?;
            Ok(self.tcx.opaque_generics_uncached(self.prog, def))
        }, &|id| self.force(id))
    }
    pub(crate) fn variances_of(&self, def: DefId) -> Result<crate::types::variance::Variances, QueryError> {
        let q = &self.tcx.queries;
        q.variances.get(&q.engine, def, &mut |def| {
            q.read_def_declarations(self.prog, def)?;
            Ok(self.tcx.variances_of_uncached(self.prog, def))
        }, &|id| self.force(id))
    }

    fn resolve_lifetime_names(&self, def: DefId) -> Result<std::sync::Arc<crate::tcx::lifetime_resolve::LifetimeResolution>, QueryError> {
        let q = &self.tcx.queries;
        let (_, names) = q.lifetime_names.get(&q.engine, def, &mut |def| {
            q.read_owner(self.prog, def)?;
            let parent = self.prog.def(def).parent;
            let parent = if parent != crate::program::NO_DEF && matches!(self.prog.def(parent).kind, crate::program::DefKind::Trait | crate::program::DefKind::Impl) { Some(self.resolve_lifetime_names(parent)?) } else { None };
            let names = crate::body_facts::item_text(self.prog, def, crate::body_facts::ItemCell::Lifetimes, || crate::tcx::lifetime_resolve::resolve_lifetimes(self.tcx, self.prog, def, parent.as_deref()));
            Ok((self.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), names.share()))
        }, &|id| self.force(id))?;
        Ok(names)
    }

    fn resolve_bound_vars(&self, def: DefId) -> Result<std::sync::Arc<crate::tcx::resolve_bound_vars::ResolveBoundVars>, QueryError> {
        let q = &self.tcx.queries;
        let (_, vars) = q.resolved_bound_vars.get(&q.engine, def, &mut |def| {
            q.read_owner(self.prog, def)?;
            let parent = self.prog.def(def).parent;
            let parent = if parent != crate::program::NO_DEF && matches!(self.prog.def(parent).kind, crate::program::DefKind::Trait | crate::program::DefKind::Impl) { Some(self.resolve_bound_vars(parent)?) } else { None };
            let vars = crate::body_facts::item_text(self.prog, def, crate::body_facts::ItemCell::BoundVars, || crate::tcx::resolve_bound_vars::resolve_bound_vars(self.tcx, self.prog, def, parent.as_deref()));
            Ok((self.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), vars.share()))
        }, &|id| self.force(id))?;
        Ok(vars)
    }

    /// The bound variables of `def` with its body's: those of `resolve_bound_vars` unless `def`
    /// is a fn whose body is lazily parsed, whose signature's are extended with its body's here.
    fn resolve_bound_vars_with_body(&self, def: DefId) -> Result<std::sync::Arc<crate::tcx::resolve_bound_vars::ResolveBoundVars>, QueryError> {
        if !self.prog.fn_is_lazy(def) { return self.resolve_bound_vars(def); }
        let q = &self.tcx.queries;
        let (_, vars) = q.resolved_body_bound_vars.get(&q.engine, def, &mut |def| {
            q.read_owner(self.prog, def)?;
            let sig = self.resolve_bound_vars(def)?;
            let vars = crate::tcx::resolve_bound_vars::extend_bound_vars_with_fn_body(self.tcx, self.prog, def, &sig);
            Ok((self.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), vars.share()))
        }, &|id| self.force(id))?;
        Ok(vars)
    }

    fn type_param_clauses(&self, key: (DefId, u32, crate::program::Sym)) -> Result<Vec<crate::next_solver::Predicate>, QueryError> {
        let q = &self.tcx.queries;
        q.type_param_clauses.get(&q.engine, key, &mut |(owner, param, assoc)| {
            q.read_def_declarations(self.prog, owner)?;
            Ok(crate::body_facts::item_text(self.prog, owner, crate::body_facts::ItemCell::Declaration,
                || self.tcx.compute_type_param_clauses(self.prog, owner, param, assoc)))
        }, &|id| self.force(id))
    }

    /// Selection observes the crates named by its trait and arguments (including dependencies).
    fn codegen_select_candidate(&self, key: (TypingEnv, crate::next_solver::TraitRef)) -> Result<Result<crate::next_solver::select::ImplSource, crate::next_solver::codegen::CodegenObligationError>, QueryError> {
        let q = &self.tcx.queries;
        let mut computed = false;
        let (r, misses) = q.codegen_select.get(&q.engine, key, &mut |(typing_env, trait_ref)| {
            q.read_trait_ref_declarations(self.tcx, self.prog, typing_env, &trait_ref)?;
            computed = true;
            let value = with_misses(|| self.tcx.codegen_select_candidate_uncached(self.prog, typing_env, trait_ref));
            if value.1.is_some() { q.read_declarations()?; }
            Ok(value)
        }, &|id| self.force(id))?;
        if let (false, Some(misses)) = (computed, &misses) { crate::program::note_misses(misses); }
        Ok(r)
    }

    fn resolve_instance_raw(&self, key: (TypingEnv, DefId, crate::types::TyList)) -> Result<Result<crate::instance::Instance, crate::next_solver::codegen::CodegenObligationError>, QueryError> {
        let q = &self.tcx.queries;
        let mut computed = false;
        let (r, misses) = q.resolve_instance.get(&q.engine, key, &mut |(typing_env, def, args)| {
            let args = self.tcx.tys.list(args);
            q.read_key_declarations(self.tcx, self.prog, typing_env, args, &[def])?;
            computed = true;
            let value = with_misses(|| self.tcx.resolve_instance_raw_uncached(self.prog, typing_env, def, args));
            debug_assert!(!value.0.is_ok_and(|i| i.args.is_scratch()), "relax: scratch arguments in a cached instance");
            if value.1.is_some() { q.read_declarations()?; }
            Ok(value)
        }, &|id| self.force(id))?;
        if let (false, Some(misses)) = (computed, &misses) { crate::program::note_misses(misses); }
        Ok(r)
    }

    fn dyn_compatibility_violations(&self, def: DefId) -> Result<Vec<DefId>, QueryError> {
        let q = &self.tcx.queries;
        q.dyn_compatibility.get(&q.engine, def, &mut |def| {
            q.read_def_declarations(self.prog, def)?;
            Ok(self.tcx.dyn_compatibility_violations_uncached(self.prog, def))
        }, &|id| self.force(id))
    }
    fn own_existential_vtable_entries(&self, def: DefId) -> Result<Vec<DefId>, QueryError> {
        let q = &self.tcx.queries;
        q.own_vtable_entries.get(&q.engine, def, &mut |def| {
            q.read_def_declarations(self.prog, def)?;
            Ok(self.tcx.own_existential_vtable_entries_uncached(self.prog, def))
        }, &|id| self.force(id))
    }
    fn first_method_vtable_slot(&self, key: crate::next_solver::TraitRef) -> Result<usize, QueryError> {
        let q = &self.tcx.queries;
        let mut computed = false;
        let (value, misses) = q.first_vtable_slot.get(&q.engine, key, &mut |key| {
            q.read_trait_ref_declarations(self.tcx, self.prog, TypingEnv::fully_monomorphized(self.prog), &key)?;
            computed = true;
            let value = with_misses(|| self.tcx.first_method_vtable_slot_uncached(self.prog, &key));
            if value.1.is_some() { q.read_declarations()?; }
            Ok(value)
        }, &|id| self.force(id))?;
        if let (false, Some(misses)) = (computed, &misses) { crate::program::note_misses(misses); }
        Ok(value)
    }

    fn param_env(&self, def: DefId) -> Result<crate::tcx::ParamEnvId, QueryError> {
        let q = &self.tcx.queries;
        q.param_env.get(&q.engine, def, &mut |def| {
            q.read_def_declarations(self.prog, def)?;
            Ok(self.tcx.intern_param_env(crate::next_solver::param_env::param_env(self.tcx, self.prog, def)))
        }, &|id| self.force(id))
    }

    pub(crate) fn compare_impl_item(&self, def: DefId) -> Result<Result<(), crate::next_solver::NoSolution>, QueryError> {
        let q = &self.tcx.queries;
        q.compare_impl_item.get(&q.engine, def, &mut |def| {
            q.read_def_declarations(self.prog, def)?;
            Ok(self.tcx.compare_impl_item_uncached(self.prog, def))
        }, &|id| self.force(id))
    }

    pub(crate) fn typeck(&self, def: DefId) -> Result<std::sync::Arc<crate::typeck::Body>, QueryError> {
        let q = &self.tcx.queries;
        let (_, body) = q.typeck.get(&q.engine, def, &mut |def| {
            q.read_owner(self.prog, def)?;
            test_typeck_panic(self.prog, def);
            Ok((self.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst),
                std::sync::Arc::new(crate::body_facts::with_typeck_owner(self.prog, def, || self.check_body(def)))))
        }, &|id| self.force(id))?;
        // the post-boot loader's misses travel with the cached failure (Body::deferred_misses)
        if !body.deferred_misses.is_empty() { crate::program::note_misses(&body.deferred_misses); }
        if let Some(waiting) = q.awaiting_lower.get(def.0 as usize) {
            waiting.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if crate::memstat::enabled() { note_typeck_read(def); }
        Ok(body)
    }

    /// typeck's value of `def` when the table holds it now; else the provider's work done here
    /// without storing the body (makepad run's background check of the bodies no build asked
    /// for: a whole program's bodies held at once would be gigabytes). The same body and errors
    /// as `typeck`.
    fn typeck_unstored(&self, def: DefId) -> std::sync::Arc<crate::typeck::Body> {
        let q = &self.tcx.queries;
        if let Some((_, body)) = q.typeck.peek(&q.engine, &def) { return body; }
        std::sync::Arc::new(crate::body_facts::with_typeck_owner(self.prog, def, || self.check_body(def)))
    }

    /// The typeck provider's work for `def`.
    fn check_body(&self, def: DefId) -> crate::typeck::Body {
        let _scratch = self.tcx.tys.enter_scratch();
        BODIES_CHECKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mark = crate::program::missing_mark();
        // a lazily parsed body's definitions are made when it opens: what their collection
        // reports (a generic parameter in a constant, an invalid legacy const generic argument)
        // is this body's to report, as the eager collection reports it for the program
        let collected: Vec<String> = if self.prog.fn_is_lazy(def) {
            match relax_front::def_collector::ensure_body_defs(self.prog, def) {
                Ok(b) => b.errors.to_vec(),
                Err(e) => vec![e],
            }
        } else { Vec::new() };
        let mut body = crate::typeck::check_fn(self.prog, self.tcx, def);
        for e in collected { if !body.errors.contains(&e) { body.errors.push(e); } }
        // run mode (no lints: `makepad run` / `test` / `live`): the unsafety and impl-soundness
        // errors `makepad check` reports are the body's errors too, for the crates the borrow
        // checker covers -- safe code may not dereference raw pointers or forge Send/Sync.
        // (Errors, not a stub body: closures' layouts still read its tables.)
        // A body that compile-time evaluation runs (a constant, a static, an anonymous constant, a
        // const fn) never starts the crate's impl checks: they evaluate the impls' constants (an
        // array length in an impl header of a trait with supertraits), and that evaluation may
        // need this very body's check, then in progress: a false E0391, and an impl whose header
        // is an error, which instance selection then finds ambiguous. rustc's body checks never
        // depend on its impl checks. (The next other body starts them; the app check checks the
        // impls on its own.)
        let evaluable = match self.prog.def(def).kind {
            crate::program::DefKind::Fn | crate::program::DefKind::AssocFn => self.tcx.fn_sig(self.prog, def).is_some_and(|s| s.is_const()),
            _ => true,
        };
        if body.errors.is_empty() && !crate::lint::enabled() && crate::borrowck::event::admit(self.prog, self.prog.def(def).krate) {
            let mut errors: Vec<String> = if evaluable { Vec::new() } else { crate::unsafety::run_crate_impl_errors(self.prog, self.tcx, self.prog.def(def).krate).to_vec() };
            errors.extend(crate::unsafety::run_body_errors(self.prog, self.tcx, &body));
            for e in errors { body.errors.push(e); }
        }
        if !body.errors.is_empty() { body.deferred_misses = crate::program::missing_since(mark).into(); }
        body
    }

    fn const_eval_resolve(&self, key: ConstEvalKey) -> Result<EvalToValTreeResult, QueryError> {
        let q = &self.tcx.queries;
        q.const_eval.get(&q.engine, key, &mut |key| {
            q.read_declarations()?;
            let emitted = crate::infer::diagnostics::DiagCtxt::thread_emitted();
            let value = crate::body_facts::item_value(self.prog, key.def, || crate::const_eval::eval_to_valtree(self.tcx, self.prog, &key));
            // a failure the evaluator already reported (its own "evaluation panicked" ..) is reported
            // once; one it left unreported (an overflow found while lowering) gets the generic E0080
            if let Err(ErrorHandled::Reported(crate::const_eval::ValTreeCreationError::ErrorHandled(why))) = &value {
                if crate::infer::diagnostics::DiagCtxt::thread_emitted() == emitted {
                    let d = self.prog.def(key.def);
                    // (the evaluator's reason, never its Debug form)
                    let what = if *why == "constant evaluation failed" { String::new() } else { format!(": {why}") };
                    self.tcx.dcx.report(crate::next_solver::fulfill::ObligationCause {
                        body_id: key.def, span: self.prog.files[d.file as usize].ast.item(d.item).lo,
                    }, format!("E0080: constant evaluation failed{what}"));
                }
            }
            Ok(value)
        }, &|id| self.force(id))
    }

    /// rustc_traits/src/normalize_erasing_regions.rs:11-16 provider.
    fn try_normalize_generic_arg_after_erasing_regions(&self, key: TypeKey) -> Result<Result<TyId, crate::next_solver::NoSolution>, QueryError> {
        let q = &self.tcx.queries;
        q.normalize.get(&q.engine, key, &mut |key| {
            q.read_type_declarations(self.tcx, self.prog, &key)?;
            let value = self.tcx.try_normalize_after_erasing_regions(self.prog, key.env, key.ty);
            Ok(value)
        }, &|id| self.force(id))
    }

    /// rustc_ty_utils/src/needs_drop.rs:108,193,236,354: traverse components,
    /// normalize fields, and stop at destructors. A seen set belongs to this walk,
    /// never a provisional false entry in the query cache.
    fn needs_drop(&self, key: TypeKey) -> Result<bool, QueryError> {
        let q = &self.tcx.queries;
        q.drop.get(&q.engine, key, &mut |key| {
            q.read_type_declarations(self.tcx, self.prog, &key)?;
            let value = self.needs_drop_raw(key)?;
            Ok(value)
        }, &|id| self.force(id))
    }
    fn needs_drop_raw(&self, key: TypeKey) -> Result<bool, QueryError> {
            let tcx = self.tcx;
            let mut todo = vec![key.ty];
            let mut seen = HashSet::default();
            while let Some(ty) = todo.pop() {
                // needs_drop.rs:193-200: a component that does not normalize always
                // requires drop
                let Ok(ty) = tcx.try_normalize_erasing_regions(self.prog, key.env, ty) else { return Ok(true) };
                if !seen.insert(ty) { continue; }
                if tcx.is_coroutine(ty) { return Ok(true); }
                match tcx.tys.kind(ty) {
                    TyKind::Shape(id) if tcx.tys.shape_flags(*id) & crate::types::shape::SHAPE_NEEDS_DROP != 0 => return Ok(true),
                    TyKind::Adt(d, args, _) => {
                        let adt = &tcx.adts[d];
                        if adt.is_manually_drop() || adt.is_phantom_data() { continue; }
                        if adt.is_box() || tcx.adt_destructor(*d).is_some() { return Ok(true); }
                        if adt.is_union() { continue; }
                        for v in &adt.variants {
                            for f in &v.fields { todo.push(tcx.tys.subst(f.ty, tcx.tys.list(*args))); }
                        }
                    }
                    TyKind::Tuple(fields) => todo.extend_from_slice(tcx.tys.list(*fields)),
                    TyKind::Array(elem, len) => { if len.try_to_target_usize(&self.tcx.tys) != Some(0) { todo.push(*elem); } }
                    TyKind::Slice(elem) | TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: elem, .. }) => todo.push(*elem),
                    TyKind::Param(_) | TyKind::Alias(_, AliasTy { kind: AliasTyKind::Projection { .. }, .. }) | TyKind::Alias(_, AliasTy { kind: AliasTyKind::Opaque { .. }, .. }) => {
                        // needs_drop.rs:108-118: a Copy component never needs drop
                        if !tcx.is_copy_modulo_regions(self.prog, key.env, ty) { return Ok(true); }
                    }
                    TyKind::Dyn(..) | TyKind::Error | TyKind::Infer(_) => return Ok(true),
                    _ => {}
                }
            }
            Ok(false)
    }

    /// Structural Freeze until T5: rustc_middle/src/ty/util.rs:1144 and
    /// library/core/src/marker.rs:904-917 (negative UnsafeCell, pointer/PhantomData impls).
    fn is_freeze(&self, key: TypeKey) -> Result<bool, QueryError> {
        let q = &self.tcx.queries;
        q.freeze.get(&q.engine, key, &mut |key| {
            q.read_type_declarations(self.tcx, self.prog, &key)?;
            let value = self.is_freeze_raw(key)?;
            Ok(value)
        }, &|id| self.force(id))
    }
    fn is_freeze_raw(&self, key: TypeKey) -> Result<bool, QueryError> {
            let tcx = self.tcx;
            let mut todo = vec![key.ty];
            let mut seen = HashSet::default();
            while let Some(ty) = todo.pop() {
                let Ok(ty) = tcx.try_normalize_erasing_regions(self.prog, key.env, ty) else { return Ok(false) };
                if !seen.insert(ty) { continue; }
                match tcx.tys.kind(ty) {
                    TyKind::Shape(id) if tcx.tys.shape_flags(*id) & crate::types::shape::SHAPE_IS_FREEZE != 0 => {}
                    TyKind::Adt(d, args, _) => {
                        let adt = &tcx.adts[d];
                        if adt.is_unsafe_cell() { return Ok(false); }
                        if adt.is_phantom_data() { continue; }
                        for v in &adt.variants {
                            for f in &v.fields { todo.push(tcx.tys.subst(f.ty, tcx.tys.list(*args))); }
                        }
                    }
                    TyKind::Tuple(fields) => todo.extend_from_slice(tcx.tys.list(*fields)),
                    TyKind::Array(elem, _) | TyKind::Slice(elem) => todo.push(*elem),
                    TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: up, .. }) => {
                        if tcx.is_coroutine(ty) { return Ok(false); }
                        todo.push(*up);
                    }
                    TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Str
                    | TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..) => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
    }
}

/// Bodies type-checked so far (the typeck provider's runs, stored or not): makepad run's account
/// of what its startup checked.
pub static BODIES_CHECKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// The audit's read barrier (compiler check.rs, RELAX_CHECK_AUDIT): while set, the crate whose
    /// bodies this thread checks, and the type checks of other crates' owners asked for meanwhile.
    static READ_BARRIER: std::cell::RefCell<Option<(u32, Vec<DefId>)>> = const { std::cell::RefCell::new(None) };
}

/// Starts recording, on this thread, the type checks asked for of owners outside crate `krate`.
pub fn read_barrier_begin(krate: u32) {
    let _ = READ_BARRIER.try_with(|cell| {
        if let Ok(mut barrier) = cell.try_borrow_mut() {
            *barrier = Some((krate, Vec::new()));
        }
    });
}

/// Ends the recording and returns the owners recorded (typeck roots, deduplicated).
pub fn read_barrier_end() -> Vec<DefId> {
    let mut reads = READ_BARRIER.try_with(|cell| cell.try_borrow_mut().ok()?.take())
        .ok().flatten().map(|(_, reads)| reads).unwrap_or_default();
    reads.sort_unstable();
    reads.dedup();
    reads
}

#[inline]
fn read_barrier_note(prog: &Program, def: DefId) {
    let _ = READ_BARRIER.try_with(|cell| {
        let Ok(mut barrier) = cell.try_borrow_mut() else { return };
        if let Some((krate, reads)) = barrier.as_mut() {
            if prog.def(def).krate != *krate { reads.push(def); }
        }
    });
}

/// rustc_middle ty/util.rs typeck_root_def_id (is_typeck_child): a closure or an inline const
/// (`const { .. }`) is type-checked with the body that holds it, never on its own: an inline
/// const's type is that body's, never fed, so its own typeck failed `anonymous const type`.
pub fn typeck_root_def_id(prog: &Program, mut def: DefId) -> DefId {
    while prog.def(def).kind == crate::program::DefKind::Closure
        || matches!(prog.def_node(def), Some((_, relax_front::def_collector::NodeId::InlineConst(_)))) {
        def = prog.def(def).parent;
    }
    def
}

impl Tcx {
    /// rustc_hir_typeck/src/lib.rs:84-101: closures share their typeck root.
    pub fn typeck(&self, prog: &Program, def: DefId) -> std::sync::Arc<crate::typeck::Body> {
        let def = typeck_root_def_id(prog, def);
        read_barrier_note(prog, def);
        // an anonymous constant's type comes from its holder's lowering, which a warm run may not
        // have done (feed_anon_const_from_holder): done before the query, which a holder's body
        // evaluating the constant enters
        self.feed_anon_const_from_holder(prog, def);
        match crate::body_facts::with_owner(prog, def, || (Providers { tcx: self, prog }).typeck(def)) {
            Ok(body) => body,
            // rustc_query_system cycle_error: E0391, the query's error value
            Err(QueryError::Cycle(_)) => {
                let d = prog.def(def);
                let args = self.generic_indices_of(prog, def).identity_types_consts(&self.tys);
                let mut body = crate::typeck::Body::empty(def, args, d.file, self.tys.unit);
                body.errors.push(prog.record_error(d.file, prog.files[d.file as usize].ast.item(d.item).lo, "typeck",
                    format!("E0391: cycle detected when type-checking `{}`", prog.def_path(def))));
                std::sync::Arc::new(body)
            }
            Err(e) => panic!("typeck query: {e:?}"),
        }
    }

    /// `typeck` for a caller that wants only the verdict: the stored body when the query holds
    /// one, else the check done without storing its body (Providers::typeck_unstored).
    pub fn typeck_unstored(&self, prog: &Program, def: DefId) -> std::sync::Arc<crate::typeck::Body> {
        let def = typeck_root_def_id(prog, def);
        read_barrier_note(prog, def);
        self.feed_anon_const_from_holder(prog, def);
        (Providers { tcx: self, prog }).typeck_unstored(def)
    }

    /// The typeck roots whose stored body is read after their own check: the owners of anonymous
    /// constants, whose passes ask the owner's body what it typed.
    pub fn body_holders(prog: &Program) -> crate::fxhash::HashSet<DefId> {
        Self::body_holders_of(prog, (0..prog.defs.len() as u32).map(DefId))
    }

    /// The same roots for the crates being released. An anonymous constant and its
    /// root owner always belong to the same crate.
    pub fn body_holders_of(prog: &Program, active_defs: impl Iterator<Item = DefId>) -> crate::fxhash::HashSet<DefId> {
        active_defs.filter(|&d| prog.def(d).kind == DefKind::AnonConst)
            .map(|d| crate::borrowck::body::root_owner(prog, d))
            .collect()
    }

    /// Releases the stored type checks of crate `krate`'s fns once their checks are over (their
    /// expression and pattern types, resolutions, adjustments and closure tables: most of what a
    /// check holds). A body another definition's check reads stays: a constant's, a static's or
    /// a `const fn`'s (evaluated), one that defines the hidden type of an opaque (`impl Trait`,
    /// `async`, a type alias's) and the owners in `holders` (`body_holders`). Signatures, ADT,
    /// trait and impl tables, constant values and hidden types are other queries' and stay. A
    /// body asked for again is checked again. Returns how many were released.
    ///
    /// Safe beside other crates' checks: only values nothing holds go.
    pub fn release_checked_bodies(&self, prog: &Program, krate: u32, holders: &crate::fxhash::HashSet<DefId>) -> usize {
        self.queries.release_bodies(&|d, _| {
            let def = prog.def(d);
            def.krate == krate && matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && !holders.contains(&d)
                && prog.opaque_types_defined_by.get(&d).is_none_or(|o| o.is_empty())
                // (read from the AST: a query here would run under the table's lock)
                && { let ast = &prog.files[def.file as usize].ast; matches!(ast.item(def.item).kind, ItemKind::Fn(sig, _, _) if !ast.fn_sig(sig).konst) }
        })
    }

    /// Keep a clean app check through the first wave that reads it. Otherwise
    /// the first checkpoint evicts the checks for every later frontier.
    pub fn retain_precompile_checks(&mut self, prog: &Program) {
        let q = &mut self.queries;
        let mut waiting = Vec::new();
        waiting.resize_with(prog.defs.len(), || std::sync::atomic::AtomicBool::new(false));
        q.typeck.for_each(&mut |d, (_, body), _| {
            let Some(flag) = waiting.get_mut(d.0 as usize) else { return };
            if body.args.is_empty() && matches!(prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) {
                *flag.get_mut() = true;
            }
        });
        q.awaiting_lower = waiting;
    }

    /// An offline wave drops instance lowerings. Keep one identity body per
    /// generic definition for later substitutions in the same collection.
    /// Desktop closures can be lowered in later waves than their enclosing
    /// function. They all read the same typeck root.
    pub fn precompile_wave_checkpoint(&mut self, max_solver_bytes: usize) {
        let waiting = &self.queries.awaiting_lower;
        self.queries.typeck.retire_between_waves(&mut self.queries.engine, &|d, (_, body)| {
            if waiting.get(d.0 as usize).is_some_and(|flag| !body.closures.is_empty() || flag.load(std::sync::atomic::Ordering::Relaxed)) { return true; }
            !body.args.is_empty() || std::sync::Arc::strong_count(body) > 1
                || !body.errors.is_empty() || !body.deferred_misses.is_empty()
        });
        // Body checks can refill these after declaration settlement. The
        // readers have joined, including the solver's proof-tree consumers.
        let q = &mut self.queries;
        q.retire_resolutions();
        if !q.engine.incremental() {
            q.codegen_select.compact_between_waves(&mut q.engine, &|_, _| false);
            q.drop.compact_between_waves(&mut q.engine, &|_, _| false);
            q.freeze.compact_between_waves(&mut q.engine, &|_, _| false);
        }
        q.check_wave_checkpoint(max_solver_bytes);
        q.solver.clear_proof_trees();
    }

    /// typeck's value of `def` when the query holds it now (nothing is checked).
    pub fn typeck_peek(&self, prog: &Program, def: DefId) -> Option<std::sync::Arc<crate::typeck::Body>> {
        let def = typeck_root_def_id(prog, def);
        self.queries.typeck.peek(&self.queries.engine, &def).map(|(_, b)| b)
    }

    /// Nightly mir/interpret/queries.rs:58,90: retain the environment and full
    /// instance arguments. The provider folds or executes the resolved constant.
    pub fn const_was_evaluated(&self, def: DefId) -> bool {
        let mut found = false;
        self.queries.const_eval.for_each(&mut |key, value, _| {
            found |= key.def == def && value.is_ok();
        });
        found
    }

    pub fn const_eval_resolve(&self, prog: &Program, mut typing_env: TypingEnv, def: DefId, args: &[GenericArg]) -> EvalToValTreeResult {
        // Round-31 L1': executable CTFE runs under the final crate's policy,
        // including requests made while analysing a dependency's declaration.
        typing_env.limit = TypingEnv::fully_monomorphized(prog).limit;
        // queries.rs:66: context-local inference variables cannot enter this cache.
        let mut has_re_infer = false;
        for arg in args {
            let infer = match *arg {
                GenericArg::Type(ty) => {
                    has_re_infer |= ty.is_scratch() || self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_RE_INFER);
                    self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_NON_REGION_INFER)
                }
                GenericArg::Const(ct) => {
                    has_re_infer |= ct.is_scratch();
                    ct.has_non_region_infer(&self.tys)
                }
                GenericArg::Lifetime(r) => {
                    has_re_infer |= self.tys.is_re_var(r);
                    false
                }
            };
            assert!(!infer, "const_eval_resolve received non-region inference variables");
        }
        let args: std::sync::Arc<[GenericArg]> = if has_re_infer {
            args.iter().map(|&arg| match arg {
                GenericArg::Type(ty) => GenericArg::Type(self.tys.erase_regions(ty)),
                GenericArg::Const(ct) => GenericArg::Const(self.tys.erase_const_regions(ct, false)),
                GenericArg::Lifetime(r) => GenericArg::Lifetime(self.tys.erase_region(r)),
            }).collect()
        } else {
            args.into()
        };
        debug_assert!(!typing_env.param_env.is_scratch(), "relax: scratch ParamEnvId passed to const_eval_resolve");
        debug_assert!(args.iter().all(|a| match *a {
            GenericArg::Type(t) => !t.is_scratch(),
            GenericArg::Const(c) => !c.is_scratch(),
            GenericArg::Lifetime(_) => true,
        }), "relax: scratch arg passed to const_eval_resolve");
        match (Providers { tcx: self, prog }).const_eval_resolve(ConstEvalKey { typing_env, def, args }) {
            Ok(value) => value,
            // a constant that needs its own value: E0391 (rustc report_cycle); the caller goes on
            // with a recovery value
            Err(QueryError::Cycle(_)) => {
                crate::cycle::note_stand_in();
                let d = prog.def(def);
                self.dcx.report(crate::next_solver::fulfill::ObligationCause {
                    body_id: def, span: prog.files[d.file as usize].ast.item(d.item).lo,
                }, format!("E0391: cycle detected when const-evaluating `{}`", prog.def_path(def)));
                Err(ErrorHandled::Reported(crate::const_eval::ValTreeCreationError::CyclicConst))
            }
            Err(e) => panic!("const_eval_resolve query: {e:?}"),
        }
    }

    /// rustc_middle/src/ty/util.rs:1337: no query in the simple cases (`needs_drop_components`);
    /// a single component is the query's key, normalized with its regions erased.
    pub fn needs_drop(&self, prog: &Program, env: TypingEnv, ty: TyId) -> bool {
        let mut parts = (0usize, ty);
        if self.needs_drop_components(ty, &mut parts).is_err() { return true; }
        let query_ty = match parts { (0, _) => return false, (1, c) => c, _ => ty };
        let query_ty = self.try_normalize_erasing_regions(prog, env, query_ty).unwrap_or_else(|_| self.tys.erase_regions(query_ty));
        if query_ty.is_scratch() || env.param_env.is_scratch() || self.tys.flags(query_ty).intersects(crate::types::TypeFlags::HAS_ANY_INFER) {
            return Providers { tcx: self, prog }.needs_drop_raw(TypeKey { env, ty: query_ty }).expect("needs_drop query");
        }
        Providers { tcx: self, prog }.needs_drop(TypeKey { env, ty: query_ty }).expect("needs_drop query")
    }

    /// util.rs:1533 `needs_drop_components` as a count and the first component (`needs_drop` only
    /// asks for none, one or more): Err = always requires drop.
    fn needs_drop_components(&self, ty: TyId, out: &mut (usize, TyId)) -> Result<(), ()> {
        let add = |n: usize, first: TyId, out: &mut (usize, TyId)| { if out.0 == 0 { out.1 = first; } out.0 += n; };
        match *self.tys.kind(ty) {
            TyKind::Bool | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Char
            | TyKind::Ptr(..) | TyKind::Ref(..) | TyKind::Str | TyKind::Foreign(_) => Ok(()),
            TyKind::Shape(id) => if self.tys.shape_flags(id) & crate::types::shape::SHAPE_NEEDS_DROP != 0 { Err(()) } else { Ok(()) },
            TyKind::Dyn(..) | TyKind::Error => Err(()),
            TyKind::Slice(e) => self.needs_drop_components(e, out),
            TyKind::Array(e, len) => {
                let mut elem = (0usize, e);
                let res = self.needs_drop_components(e, &mut elem);
                if res.is_ok() && elem.0 == 0 { return Ok(()); }
                match len.try_to_target_usize(&self.tys) {
                    // arrays of size zero don't need drop, even if their element type does
                    Some(0) => Ok(()),
                    Some(_) => { res?; add(elem.0, elem.1, out); Ok(()) }
                    None => { add(1, ty, out); Ok(()) }
                }
            }
            TyKind::Tuple(fields) => {
                for &f in self.tys.list(fields) { self.needs_drop_components(f, out)?; }
                Ok(())
            }
            _ => { add(1, ty, out); Ok(()) }
        }
    }

    pub fn is_freeze(&self, prog: &Program, env: TypingEnv, ty: TyId) -> bool {
        let ty = self.tys.erase_regions(ty);
        if ty.is_scratch() || env.param_env.is_scratch() || self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_ANY_INFER) {
            return Providers { tcx: self, prog }.is_freeze_raw(TypeKey { env, ty }).expect("is_freeze query");
        }
        Providers { tcx: self, prog }.is_freeze(TypeKey { env, ty }).expect("is_freeze query")
    }

    /// rustc_middle/src/ty/mod.rs:1449: field declaration + plain instantiation.
    /// Query providers reading declarations must first read the collected-program
    /// input, until Q3 supplies rustc's per-item type_of query.
    pub fn field_ty(&self, prog: &Program, env: TypingEnv, adt: DefId, variant: u32, field: u32, args: &[TyId]) -> TyId {
        let decl = self.adts[&adt].variants[variant as usize].fields[field as usize].ty;
        self.normalize_erasing_regions(prog, env, self.tys.subst(self.tys.erase_regions(decl), args))
    }

    /// rustc_middle/src/ty/normalize_erasing_regions.rs:41-66: outside type inference,
    /// normalization is assumed to succeed.
    pub fn normalize_erasing_regions(&self, prog: &Program, env: TypingEnv, ty: TyId) -> TyId {
        match self.try_normalize_erasing_regions(prog, env, ty) {
            Ok(ty) => ty,
            Err(_) => panic!("Failed to normalize {}, maybe try to call try_normalize_erasing_regions instead", crate::typeck::ty_to_string(false, prog, self, ty)),
        }
    }

    /// rustc_middle/src/ty/normalize_erasing_regions.rs:140-149. `value` is
    /// one function binder's payload; nested binders keep their own regions.
    pub fn normalize_erasing_late_bound_regions(&self, prog: &Program, env: TypingEnv, value: TyId) -> TyId {
        self.normalize_erasing_regions(prog, env, self.instantiate_fn_bound_regions_with_erased(value))
    }

    /// The fallible form, with the function's region binder instantiated first.
    pub fn try_normalize_erasing_late_bound_regions(&self, prog: &Program, env: TypingEnv, value: TyId) -> Result<TyId, crate::next_solver::NoSolution> {
        self.try_normalize_erasing_regions(prog, env, self.instantiate_fn_bound_regions_with_erased(value))
    }

    /// Erase one function region binder without normalizing its declared types.
    pub(crate) fn instantiate_fn_bound_regions_with_erased(&self, value: TyId) -> TyId {
        let mut replacer = crate::types::fold::BoundVarReplacer::new(
            |_| crate::types::RegionId::ERASED, |_| panic!("bound type in a function region binder"));
        replacer.instantiate(&self.tys, value)
    }

    /// normalize_erasing_regions.rs:95-120: erase before keying; alias-free types bypass
    /// the query. HAS_ALIAS includes type and const aliases at every depth.
    pub fn try_normalize_erasing_regions(&self, prog: &Program, env: TypingEnv, ty: TyId) -> Result<TyId, crate::next_solver::NoSolution> {
        if !self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_ALIAS) { return Ok(self.tys.erase_regions(ty)); }
        let ty = self.tys.erase_regions(self.tys.set_aliases_to_non_rigid(ty));
        if ty.is_scratch() || env.param_env.is_scratch() || self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_ANY_INFER) {
            return self.try_normalize_after_erasing_regions(prog, env, ty);
        }
        Providers { tcx: self, prog }.try_normalize_generic_arg_after_erasing_regions(TypeKey { env, ty }).expect("normalize_erasing_regions query")
    }

}

/// RELAX_TEST_TYPECK_PANIC=<fn name>[:gandalf]: `typeck`'s provider panics for that body, on
/// the background checker's thread with `:gandalf`, else on every thread (compiler
/// lazy_reload_tests: a panic in a background check stays in that check).
fn test_typeck_panic(prog: &Program, def: DefId) {
    static WANT: std::sync::OnceLock<Option<(String, bool)>> = std::sync::OnceLock::new();
    let want = WANT.get_or_init(|| crate::zone_alloc::kept_with(|| std::env::var("RELAX_TEST_TYPECK_PANIC").ok().filter(|w| !w.is_empty()).map(|w| match w.strip_suffix(":gandalf") {
        Some(name) => (name.to_string(), true),
        None => (w, false),
    })));
    if let Some((name, only_gandalf)) = want {
        if prog.name(def) == name.as_str() && (!*only_gandalf || std::thread::current().name() == Some("gandalf")) {
            panic!("RELAX_TEST_TYPECK_PANIC: forced panic type-checking `{name}`");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tcx::TypingMode;
    use crate::next_solver::ParamEnv;
    use crate::types::RegionArgsId;

    fn program(source: &[u8]) -> (Program, Tcx) {
        let dir = std::env::temp_dir().join(format!("relax-type-queries-{}-{}", std::process::id(), crate::unique_test_suffix()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, source).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        prog.load_crate("query_tests", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&prog.session, &[]), Vec::new()).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);

        tcx.publish_collected();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (prog, tcx)
    }
    fn named(prog: &Program, name: &str) -> DefId {
        for i in 0..prog.defs.len() {
            let d = DefId(i as u32);
            if prog.name(d) == name { return d; }
        }
        panic!("missing {name}")
    }
    fn adt(prog: &Program, tcx: &Tcx, name: &str, args: Vec<TyId>) -> TyId {
        tcx.tys.intern(TyKind::Adt(named(prog, name), tcx.tys.mk_list(&args), RegionArgsId::EMPTY))
    }

    // Body capture and import recording are process-wide. Other type tests run in parallel.
    fn body_facts_child(test: &str) -> bool {
        if std::env::var("RELAX_BODY_FACTS_TEST").as_deref() == Ok(test) { return true; }
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("type_queries::tests::{test}"), "--nocapture", "--test-threads=1"])
            .env("RELAX_BODY_FACTS_TEST", test));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        false
    }

    #[test]
    fn body_facts_nested_typeck_unwind_restores_caller_owner() {
        if !body_facts_child("body_facts_nested_typeck_unwind_restores_caller_owner") { return; }
        use crate::body_facts as facts;
        let (prog, _) = program(b"#![no_std] fn caller_body() {} fn callee_body() {}");
        let a = named(&prog, "caller_body");
        let b = named(&prog, "callee_body");
        let k = prog.def(a).krate;
        for fresh in [true, false] {
            facts::begin(&vec![fresh; prog.crates.len()]);
            facts::open();
            facts::with_owner(&prog, a, || {
                assert!(facts::record(|f| f.method_traits.push((k, a))));
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    facts::with_typeck_owner(&prog, b, || {
                        assert!(facts::record(|f| f.method_traits.push((k, b))));
                        panic!("unwind a nested body");
                    });
                }));
                assert!(result.is_err());
                assert!(facts::record(|f| f.method_traits.push((k, a))));
            });
            facts::close();
            let owners = facts::take();
            let caller = &owners.iter().find(|(d, _)| *d == a).unwrap().1;
            let callee = owners.iter().find(|(d, _)| *d == b).map(|(_, f)| f.method_traits.as_slice());
            assert_eq!(caller.method_traits, [(k, a), (k, a)]);
            assert_eq!(callee, fresh.then_some(&[(k, b)][..]));
            assert_eq!(facts::escaped(), 0);
        }
    }

    #[test]
    fn body_facts_nested_typeck_fresh_crate_routes_to_callee_owner() {
        if !body_facts_child("body_facts_nested_typeck_fresh_crate_routes_to_callee_owner") { return; }
        use crate::body_facts as facts;
        let src = "mod inner { pub struct Item; } use inner::Item;
            fn needs_send<T: Send>(_: T) {}
            fn caller_body() { needs_send(callee_body()); }
            fn callee_body() -> impl Sized { Item }";
        let (mut prog, _, user) = crate::borrowck::mir_source_tests::load_source(src, 2021, "fact_owner");
        crate::program::set_record_import_uses(true);
        let find = |name| (0..prog.defs.len()).map(|i| DefId(i as u32))
            .find(|&d| prog.def(d).krate == user && prog.name(d) == name).unwrap();
        let (a, b) = (find("caller_body"), find("callee_body"));
        let import = (prog.def(b).scope, prog.syms.intern("Item"), false);
        let mut first: Option<[facts::BodyFacts; 2]> = None;
        for order in [[a, b], [b, a]] {
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            let mut fresh = vec![false; prog.crates.len()];
            fresh[user as usize] = true;
            facts::begin(&fresh);
            facts::open();
            for d in order {
                let body = tcx.typeck(&prog, d);
                assert!(body.errors.is_empty(), "{:?}", body.errors);
                if d == a { assert!(tcx.typeck_peek(&prog, b).is_some(), "opaque Send obligation checked the callee"); }
            }
            facts::close();
            let owners = facts::take();
            let got = [a, b].map(|d| {
                let f = &owners.iter().find(|(owner, _)| *owner == d).unwrap().1;
                assert_eq!(f.import_uses.import.contains(&import), d == b);
                // Compare exactly what check_bodies stores. Prelude lookups in unchecked
                // sysroot crates can be made by whichever query resolves a name first.
                let mut stored = f.stored(&prog, user).unwrap();
                stored.retain_uses(&prog, |c| c == user);
                stored.canonical()
            });
            if let Some(previous) = first.as_ref() {
                for (prior, current) in previous.iter().zip(&got) {
                    assert_eq!(prior.first_difference(&prog, current), None, "stored verdict depends on body order");
                }
            }
            first = Some(got);
            assert_eq!(facts::escaped(), 0);
        }
    }

    #[test]
    fn body_facts_nested_typeck_reused_middle_keeps_inner_fresh_lints() {
        if !body_facts_child("body_facts_nested_typeck_reused_middle_keeps_inner_fresh_lints") { return; }
        use crate::{body_facts as facts, lint};
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        let cfg = || crate::cfg::CfgSet::host(&session, &[]);
        let core = prog.load_crate("core", concat!(env!("CARGO_MANIFEST_DIR"), "/../compiler/std/core/lib.rs"),
            2021, cfg(), Vec::new()).unwrap();
        let core_dep = (prog.syms.intern("core"), core);
        let dir = std::env::temp_dir().join(format!("relax-nested-typeck-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut dependency = None;
        for (name, src) in [
            ("crate_b", "#![no_std]
                mod inner { pub struct Item; }
                use inner::Item;
                pub fn make_b() -> impl Sized { let _ = 0u32 as u32; Item }
                pub fn bad_b(s: &[u8]) -> impl Sized { let _unsized = *s; Item }"),
            ("crate_a", "#![no_std]
                fn check_send<T: Send>(v: T) -> T { v }
                pub fn make_a() -> impl Sized {
                    let ok = check_send(crate_b::make_b());
                    let _ = check_send(crate_b::bad_b(&[]));
                    ok
                }"),
            ("crate_c", "#![no_std]
                fn needs_send<T: Send>(_: T) {}
                pub fn caller_c() { needs_send(crate_a::make_a()); }"),
        ] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, src).unwrap();
            let mut deps = vec![core_dep];
            deps.extend(dependency);
            let k = prog.load_crate(name, path.to_str().unwrap(), 2021, cfg(), deps).unwrap();
            prog.crates[k as usize].validate = true;
            dependency = Some((prog.syms.intern(name), k));
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let (b, bad, a, c) = (named(&prog, "make_b"), named(&prog, "bad_b"), named(&prog, "make_a"), named(&prog, "caller_c"));
        let fresh = [false, true, false, true];
        assert_eq!([core, prog.def(b).krate, prog.def(a).krate, prog.def(c).krate], [0, 1, 2, 3]);
        lint::enable();
        crate::program::set_record_import_uses(true);
        let emit = |d| lint::emit(&prog, d, &lint::lint("dead_code"), prog.def(d).file, 0, "nested scope");
        for suppressed in [false, true] {
            let _outer = suppressed.then(lint::Suppress::new);
            let scope = |discard| {
                assert_eq!(lint::enabled(), !suppressed, "a fact owner changed check mode");
                assert_eq!(facts::discarding(), discard);
            };
            facts::begin(&fresh);
            facts::open();
            facts::with_owner(&prog, c, || {
                scope(false);
                facts::with_typeck_owner(&prog, a, || {
                    scope(true);
                    emit(a);
                    assert!(lint::take_reported().is_empty());
                    assert!(lint::capture(|| emit(a)).1.is_empty(), "a reused body's lint reached a capture");
                    facts::with_typeck_owner(&prog, b, || { scope(false); emit(b); });
                    scope(true);
                    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        facts::with_typeck_owner(&prog, b, || panic!("unwind fresh B"));
                    }));
                    assert!(unwind.is_err());
                    scope(true);
                });
                scope(false);
            });
            facts::close();
            let owners = facts::take();
            assert!(owners.iter().all(|(d, _)| *d != a));
            assert!(owners.iter().find(|(d, _)| *d == c).unwrap().1.reported.is_empty());
            let reports = &owners.iter().find(|(d, _)| *d == b).unwrap().1.reported;
            if suppressed { assert!(reports.is_empty()); }
            else { assert!(matches!(reports.as_slice(), [r] if r.def == b && r.lint == "dead_code")); }
            assert!(lint::take_reported().is_empty());
            assert_eq!(facts::escaped(), 0);
        }

        let mut nested: Option<facts::BodyFacts> = None;
        for order in [[c, b, bad], [b, bad, c]] {
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            facts::begin(&fresh);
            facts::open();
            for d in order {
                tcx.typeck(&prog, d);
                if d == c && order[0] == c {
                    for forced in [a, b, bad] {
                        assert!(tcx.typeck_peek(&prog, forced).is_some(), "caller_c did not force {}", prog.name(forced));
                    }
                }
            }
            facts::close();
            let errors = &tcx.typeck_peek(&prog, bad).unwrap().errors;
            assert!(errors.iter().any(|e| e.contains("E0277")), "bad_b lost its unsized-binding error: {errors:?}");
            assert!(!tcx.typeck_peek(&prog, b).unwrap().coercion_casts.is_empty(), "make_b lost its coercion cast");
            let owners = facts::take();
            assert!(owners.iter().all(|(d, _)| *d != a), "reused make_a published facts");
            let b_crate = prog.def(b).krate;
            let mut stored = owners.iter().find(|(d, _)| *d == b).unwrap().1.stored(&prog, b_crate).unwrap();
            stored.retain_uses(&prog, |k| k == b_crate);
            let got = stored.canonical();
            if let Some(first) = &nested {
                assert_eq!(first.first_difference(&prog, &got), None, "make_b's verdict depends on typeck order");
            }
            nested = Some(got);
            assert_eq!(facts::escaped(), 0);
        }
    }

    #[test]
    fn round31_normalization_query_separates_limit_values() {
        use crate::tcx::RecursionLimit;
        let dir = std::env::temp_dir().join(format!("relax-r31-query-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let chain = "trait A { type Out; } trait B {} trait C {} trait D {} trait E {} impl<T: B> A for T { type Out = u8; } impl<T: C> B for T {} impl<T: D> C for T {} impl<T: E> D for T {} impl E for u32 {}";
        for (name, limit) in [("low", 1), ("high", 64), ("same", 64)] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, format!("#![no_std]\n#![recursion_limit = \"{limit}\"]\n{chain}\nfn {name}() {{}}")).unwrap();
            let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
            prog.load_crate(name, path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
        let mut tcx = Tcx::new(); tcx.collect(&prog);
        let alias = tcx.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&prog, "Out") }, &[GenericArg::Type(tcx.tys.u32_)]);
        let env = |name| TypingEnv { param_env: Default::default(), mode: TypingMode::PostAnalysis, limit: RecursionLimit::for_item(&prog, named(&prog, name)) };
        let high = env("high"); let low = env("low");
        assert_eq!(high.limit, RecursionLimit(64)); assert_eq!(low.limit, RecursionLimit(1));
        assert_eq!(high, env("same"));
        for _ in 0..2 {
            assert_eq!(tcx.try_normalize_erasing_regions(&prog, high, alias), Ok(tcx.tys.u8_));
            assert!(tcx.try_normalize_erasing_regions(&prog, low, alias).is_err());
        }
        let high_key = TypeKey { env: high, ty: alias };
        let low_key = TypeKey { env: low, ty: alias };
        assert_ne!(tcx.queries.normalize.query_id(&high_key), tcx.queries.normalize.query_id(&low_key));
        tcx.publish_collected();
        assert!(tcx.try_normalize_erasing_regions(&prog, low, alias).is_err());
        assert_eq!(tcx.try_normalize_erasing_regions(&prog, high, alias), Ok(tcx.tys.u8_));
    }

    #[test]
    fn round32_const_query_reports_once_across_hits() {
        let (prog, tcx) = program(b"#![no_std] const BAD: u8 = 255 + 1;");
        let def = named(&prog, "BAD");
        for i in 0..2 {
            assert!(matches!(tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), def, &[]), Err(ErrorHandled::Reported(_))));
            let (reported, _) = tcx.dcx.drain_reported();
            assert_eq!(reported.len(), if i == 0 { 1 } else { 0 });
            assert_eq!(tcx.dcx.err_count(), 1);
        }
        tcx.dcx.flush_delayed();
    }

    #[test]
    fn release_drops_the_checked_fn_bodies_nothing_reads_again() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source("#![no_std]
            const fn width() -> usize { 2 }
            fn plain(x: u8) -> u8 { x }
            fn held(a: [u8; 1 + 1]) -> [u8; 2] { let b: [u8; 2] = a; b }
            fn opaque() -> impl Copy { 1u8 }
            fn broken() -> u8 { false }
            const LEN: usize = width();", 2021, "release");
        let all: Vec<DefId> = ["width", "plain", "held", "opaque", "broken", "LEN"].iter().map(|n| {
            (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.def(d).krate == user && prog.name(d) == *n).unwrap()
        }).collect();
        let checked: Vec<Vec<String>> = all.iter().map(|&d| tcx.typeck(&prog, d).errors.to_vec()).collect();
        assert_eq!(checked.iter().map(Vec::len).collect::<Vec<_>>(), [0, 0, 0, 0, 1, 0], "{checked:?}");
        let holders = Tcx::body_holders(&prog);
        assert!(holders.contains(&all[2]), "the owner of an anonymous constant (an array length)");
        let krate = user;
        assert_eq!(tcx.release_checked_bodies(&prog, krate + 1, &holders), 0, "another crate's release");
        let plain = tcx.typeck(&prog, all[1]);
        assert_eq!(tcx.release_checked_bodies(&prog, krate, &holders), 0, "a body something holds stays");
        drop(plain);
        assert_eq!(tcx.release_checked_bodies(&prog, krate, &holders), 1);
        let kept: Vec<bool> = all.iter().map(|&d| tcx.typeck_peek(&prog, d).is_some()).collect();
        // only `plain` goes: the const fn, the anonymous constant's owner, the opaque's definer,
        // the body with an error and the constant stay
        assert_eq!(kept, [true, false, true, true, true, true]);
        assert!(tcx.fn_sig(&prog, all[1]).is_some(), "its signature stays");
        // asked for again, it is checked again
        let again = tcx.typeck(&prog, all[1]);
        assert!(again.errors.is_empty() && again.ret == tcx.tys.u8_, "{:?}", again.errors);
    }

    #[test]
    fn precompile_instance_reuses_app_check_until_consumed() {
        let (prog, mut tcx) = program(b"#![no_std] fn first() {} fn later() {} fn borrowed<'a>(x: &'a u8) -> &'a u8 { x } fn broken() -> u8 { false }");
        let [first, later, broken] = ["first", "later", "broken"].map(|s| named(&prog, s));
        tcx.queries.disable_incremental();
        let checked = std::sync::Arc::downgrade(&tcx.typeck(&prog, later));
        let errors = tcx.typeck(&prog, broken).errors.to_vec();
        assert!(!errors.is_empty());
        tcx.retain_precompile_checks(&prog);
        drop(tcx.typeck(&prog, first));
        drop(tcx.resolve_bound_vars(&prog, first));
        let borrowed = named(&prog, "borrowed");
        let vars = tcx.resolve_bound_vars(&prog, borrowed);
        tcx.precompile_wave_checkpoint(usize::MAX);
        assert!(tcx.queries.resolved_bound_vars.peek(&tcx.queries.engine, &borrowed).is_some());
        drop(vars);
        assert!(tcx.typeck_peek(&prog, first).is_none());
        assert!(tcx.queries.resolved_bound_vars.query_id(&first).is_none());
        assert!(tcx.queries.lifetime_names.query_id(&first).is_none());
        assert!(std::sync::Arc::ptr_eq(&checked.upgrade().unwrap(), &tcx.typeck(&prog, later)));
        assert_eq!(tcx.typeck(&prog, broken).errors.to_vec(), errors);
        tcx.precompile_wave_checkpoint(usize::MAX);
        assert!(checked.upgrade().is_none());
        assert!(tcx.queries.resolved_bound_vars.peek(&tcx.queries.engine, &borrowed).is_none());
        assert!(tcx.queries.lifetime_names.peek(&tcx.queries.engine, &borrowed).is_none());
        drop(tcx.resolve_bound_vars(&prog, borrowed));
        assert!(tcx.queries.resolved_bound_vars.peek(&tcx.queries.engine, &borrowed).is_some());
        assert_eq!(tcx.typeck_peek(&prog, broken).unwrap().errors.to_vec(), errors);
    }

    #[test]
    fn precompile_closure_uses_its_owners_check_across_waves() {
        let (prog, mut tcx) = program(b"#![no_std] fn outer() { let _closure = || (); }");
        let outer = named(&prog, "outer");
        let closure = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d|
            prog.def(*d).kind == crate::program::DefKind::Closure && prog.def(*d).parent == outer).unwrap();
        tcx.queries.disable_incremental();
        tcx.retain_precompile_checks(&prog);
        let checked = std::sync::Arc::downgrade(&tcx.typeck(&prog, outer));
        tcx.precompile_wave_checkpoint(usize::MAX);
        assert!(std::sync::Arc::ptr_eq(&checked.upgrade().unwrap(), &tcx.typeck(&prog, closure)));
        tcx.retire_settled();
        assert!(checked.upgrade().is_none());
    }

    #[test]
    fn typeck_is_definition_owned_and_invalidated() {
        let (prog, mut tcx) = program(b"#![no_std] fn identity<T>(value: T) -> T { let _closure = || (); value }");
        let def = named(&prog, "identity");
        let body = tcx.typeck(&prog, def);
        assert!(body.errors.is_empty(), "{:?}", body.errors);
        assert!(matches!(tcx.tys.kind(body.ret), TyKind::Param(0)));
        let closure = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d|
            prog.def(*d).kind == crate::program::DefKind::Closure && prog.def(*d).parent == def).unwrap();
        assert!(std::sync::Arc::ptr_eq(&body, &tcx.typeck(&prog, closure)));
        let state = crate::tcx::EvalState::new();
        let cx = crate::tcx::EvalCx::new(&prog, &tcx, TypingEnv::fully_monomorphized(&prog), &state);
        for ty in [tcx.tys.u8_, tcx.tys.bool_] {
            let instance = crate::typeck::instantiate_body(&cx, &prog, &tcx, def, &[ty]);
            assert!(instance.errors.is_empty(), "{:?}", instance.errors);
            assert_eq!(instance.ret, ty);
            assert!(std::sync::Arc::ptr_eq(&body, &tcx.typeck(&prog, def)));
        }
        let query = tcx.queries.typeck.query_id(&def).unwrap();
        // (an owner query reads its crate's declaration input: lead decision 52 R1)
        assert!(tcx.queries.engine.dependencies(query).contains(&QueryId { kind: 0, key: prog.def(def).krate }));
        tcx.publish_collected();
        let refreshed = tcx.typeck(&prog, def);
        assert!(!std::sync::Arc::ptr_eq(&body, &refreshed));
        assert_eq!(tcx.queries.typeck.query_id(&def), Some(query));
    }

    #[test]
    fn const_eval_identity_and_provider_invalidation() {
        use crate::consts::{Const, ScalarInt, ValTree};
        use crate::types::{RegionId, RegionKind};
        let (prog, mut tcx) = program(b"#![no_std] const A: u8 = 7; const B: u8 = 9;");
        let env = TypingEnv::fully_monomorphized(&prog);
        let n = Const::new_value(&tcx.tys, ValTree::from_scalar_int(&tcx.tys,
            ScalarInt::try_from_uint(1u128 << 127, 16).unwrap()), tcx.tys.intern(TyKind::Int(crate::program::Prim::U128)));
        let region = tcx.tys.intern_region(RegionKind::ReStatic);
        let mut key = ConstEvalKey { typing_env: env, def: named(&prog, "A"),
            args: vec![GenericArg::Lifetime(region), GenericArg::Type(tcx.tys.u8_), GenericArg::Const(n)].into() };
        let mut ids = Vec::new();
        for step in 0..5 {
            match step {
                1 => key.def = named(&prog, "B"),
                2 => key.typing_env.mode = TypingMode::Typeck { defining_opaque_types_and_generators: crate::tcx::DefiningOpaquesId::default() },
                3 => key.args = vec![GenericArg::Lifetime(RegionId::ERASED), GenericArg::Type(tcx.tys.u8_), GenericArg::Const(n)].into(),
                4 => key.args = vec![GenericArg::Lifetime(RegionId::ERASED), GenericArg::Type(tcx.tys.bool_), GenericArg::Const(n)].into(),
                _ => {}
            }
            assert_eq!(tcx.const_eval_resolve(&prog, key.typing_env, key.def, &key.args).unwrap().try_to_leaf(&tcx.tys).unwrap().to_bits(1), if key.def == named(&prog, "A") { 7 } else { 9 });
            let id = tcx.queries.const_eval.query_id(&key).unwrap();
            assert!(!ids.contains(&id));
            ids.push(id);
            // Lowering the const's declared type reads its owner's resolve_bound_vars (kind 14), itself
            // an input of the collected program; nothing else.
            let deps = tcx.queries.engine.dependencies(id);
            assert!(deps.contains(&DECLARATIONS));
            assert!(deps.iter().all(|d| d.kind == 0 || d.kind == 14), "{deps:?}");
        }
        tcx.publish_collected();
        assert_eq!(tcx.const_eval_resolve(&prog, key.typing_env, key.def, &key.args).unwrap().try_to_leaf(&tcx.tys).unwrap().to_bits(1), if key.def == named(&prog, "A") { 7 } else { 9 });
        assert_eq!(tcx.queries.const_eval.query_id(&key), ids.last().copied());
    }

    #[test]
    #[should_panic(expected = "const_eval_resolve received non-region inference variables")]
    fn const_eval_rejects_inference_before_caching() {
        use crate::consts::{AliasConst, AliasConstKind, ConstKind, IsRigid};
        let (prog, tcx) = program(b"#![no_std] const A: u8 = 7;");
        let def = named(&prog, "A");
        let ty = tcx.tys.intern(TyKind::Infer(0));
        let nested = tcx.tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
            kind: AliasConstKind::Free { def_id: def }, args: tcx.tys.mk_list(&[GenericArg::Type(ty)]),
        }));
        let _ = tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), def, &[GenericArg::Const(nested)]);
    }

    #[test]
    fn drop_components_and_freeze() {
        let (prog, tcx) = program(br#"#![no_std]
            #[lang = "drop"] trait Drop { fn drop(&mut self); }
            #[lang = "copy"] trait Copy {}
            #[lang = "owned_box"] struct Heap<T>(*mut T);
            #[lang = "manually_drop"] struct Manual<T>(T);
            #[lang = "phantom_data"] struct Phantom<T>;
            #[lang = "unsafe_cell"] struct Cell<T>(T);
            struct D; impl Drop for D { fn drop(&mut self) {} }
            struct Node { next: Heap<Node> }
            struct Plain { next: *mut Plain }
            union U { d: D }
        "#);
        let env = TypingEnv::fully_monomorphized(&prog);
        let d = adt(&prog, &tcx, "D", vec![]);
        for name in ["D", "Node"] { assert!(tcx.needs_drop(&prog, env, adt(&prog, &tcx, name, vec![]))); }
        for name in ["Plain", "U"] { assert!(!tcx.needs_drop(&prog, env, adt(&prog, &tcx, name, vec![]))); }
        for name in ["Manual", "Phantom"] { assert!(!tcx.needs_drop(&prog, env, adt(&prog, &tcx, name, vec![d]))); }
        assert!(!tcx.needs_drop(&prog, env, tcx.tys.intern(TyKind::Array(d, tcx.tys.const_usize(0)))));
        assert!(tcx.needs_drop(&prog, env, tcx.tys.intern(TyKind::Array(d, tcx.tys.const_usize(2)))));
        assert!(tcx.needs_drop(&prog, env, tcx.tys.intern(TyKind::Slice(d))));
        let cell = adt(&prog, &tcx, "Cell", vec![tcx.tys.bool_]);
        assert!(!tcx.is_freeze(&prog, env, cell));
        assert!(!tcx.is_freeze(&prog, env, tcx.tys.intern(TyKind::Array(cell, tcx.tys.const_usize(0)))));
        assert!(tcx.is_freeze(&prog, env, adt(&prog, &tcx, "Phantom", vec![cell])));
        assert!(tcx.is_freeze(&prog, env, tcx.tys.intern(TyKind::Ptr(false, cell))));
        assert!(tcx.is_freeze(&prog, env, adt(&prog, &tcx, "Node", vec![])));
        let sig = tcx.tys.intern(TyKind::FnPtr(tcx.tys.mk_list(&[]), tcx.tys.unit, crate::types::FnHeader::RUST, 0));
        let owner = tcx.tys.intern(TyKind::FnDef(named(&prog, "drop"), tcx.tys.mk_list(&[]), RegionArgsId::EMPTY));
        let up = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[d, cell])));
        let closure = tcx.tys.intern(TyKind::Closure(0, 0, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty: tcx.tys.prim(crate::program::Prim::I8), closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: up }));
        assert!(tcx.needs_drop(&prog, env, closure));
        assert!(!tcx.is_freeze(&prog, env, closure));
    }
    #[test]
    fn polymorphic_copy_bounds() {
        let (prog, tcx) = program(br#"#![no_std]
            #[lang = "copy"] trait Copy {}
            trait Tr { type A: Copy; }
            struct S<T: Tr> { value: T::A }
        "#);
        let param = tcx.tys.intern(TyKind::Param(0));
        let predicates = ParamEnv { clauses: vec![crate::next_solver::collect::trait_predicate(&tcx.tys, named(&prog, "Copy"), &[GenericArg::Type(param)])].into() };
        // the struct's own environment: `T: Tr` (its declared item bound makes T::A: Copy)
        let struct_env = ParamEnv { clauses: vec![crate::next_solver::collect::trait_predicate(&tcx.tys, named(&prog, "Tr"), &[GenericArg::Type(param)])].into() };
        for mode in [TypingMode::Typeck { defining_opaque_types_and_generators: Default::default() }, TypingMode::PostTypeckUntilBorrowck { defining_opaque_types: Default::default() }, TypingMode::PostAnalysis] {
            let empty = TypingEnv { limit: Default::default(), param_env: Default::default(), mode };
            assert!(tcx.needs_drop(&prog, empty, param));
            let env = TypingEnv { limit: Default::default(), param_env: tcx.intern_param_env(predicates.clone()), mode };
            assert!(!tcx.needs_drop(&prog, env, param));
            let bounded = TypingEnv { limit: Default::default(), param_env: tcx.intern_param_env(struct_env.clone()), mode };
            let projection = tcx.field_ty(&prog, bounded, named(&prog, "S"), 0, 0, &[param]);
            assert!(!tcx.needs_drop(&prog, bounded, projection), "associated Copy bound in {mode:?}");
        }
    }
    #[test]
    fn collected_input_invalidates_fields_and_properties() {
        let (prog, mut tcx) = program(br#"#![no_std]
            #[lang = "drop"] trait Drop { fn drop(&mut self); }
            #[lang = "unsafe_cell"] struct Cell<T>(T);
            struct D; impl Drop for D { fn drop(&mut self) {} }
            struct S { value: bool }
        "#);
        let env = TypingEnv::fully_monomorphized(&prog);
        let d = adt(&prog, &tcx, "D", vec![]);
        let cell = adt(&prog, &tcx, "Cell", vec![d]);
        let sid = named(&prog, "S");
        let ty = adt(&prog, &tcx, "S", vec![]);
        let key = TypeKey { env, ty };
        assert!(!tcx.needs_drop(&prog, env, ty));
        assert!(tcx.is_freeze(&prog, env, ty));
        let drop_id = tcx.queries.drop.query_id(&key).unwrap();
        // (S names only its own crate's items: that crate's declaration input, R1)
        assert_eq!(tcx.queries.engine.dependencies(drop_id), vec![QueryId { kind: 0, key: prog.def(sid).krate }]);
        assert!(tcx.queries.normalize.query_id(&TypeKey { env, ty: tcx.tys.bool_ }).is_none());
        for next in [cell, tcx.tys.bool_] {
            tcx.adts.get_mut(&sid).unwrap().variants[0].fields[0].ty = next;
            tcx.publish_collected();
            assert_eq!(tcx.field_ty(&prog, env, sid, 0, 0, &[]), next);
            assert_eq!(tcx.needs_drop(&prog, env, ty), next == cell);
            assert_eq!(tcx.is_freeze(&prog, env, ty), next != cell);
        }
    }

    #[test]
    fn check_session_invalidation_updates_type_queries() {
        let (prog, mut tcx) = program(br#"#![no_std]
            #[lang = "drop"] trait Drop { fn drop(&mut self); }
            struct D; impl Drop for D { fn drop(&mut self) {} }
            struct S { value: bool }
            struct Removed;
        "#);
        let env = TypingEnv::fully_monomorphized(&prog);
        let sid = named(&prog, "S");
        let ty = adt(&prog, &tcx, "S", vec![]);
        let droppable = adt(&prog, &tcx, "D", vec![]);
        assert!(!tcx.needs_drop(&prog, env, ty));
        tcx.adts.get_mut(&sid).unwrap().variants[0].fields[0].ty = droppable;
        tcx.invalidate_check(&[]);
        assert!(tcx.needs_drop(&prog, env, ty));
        tcx.adts.get_mut(&sid).unwrap().variants[0].fields[0].ty = tcx.tys.bool_;
        tcx.invalidate_check(&[named(&prog, "Removed")]);
        assert!(!tcx.needs_drop(&prog, env, ty));
    }

    #[test]
    fn fields_only_query_aliases_after_substitution_and_erasure() {
        let (prog, tcx) = program(br#"#![no_std]
            trait Tr { type A; }
            struct S<T> { first: T, second: T }
        "#);
        let env = TypingEnv::fully_monomorphized(&prog);
        let sid = named(&prog, "S");
        let region = tcx.tys.intern_region(crate::types::RegionKind::ReStatic);
        let reference = tcx.tys.intern(TyKind::Ref(false, tcx.tys.bool_, region));
        let erased = tcx.tys.erase_regions(reference);
        assert_eq!(tcx.field_ty(&prog, env, sid, 0, 0, &[reference]), erased);
        assert!(tcx.queries.normalize.query_id(&TypeKey { env, ty: erased }).is_none());

        let projection = tcx.tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy { kind: AliasTyKind::Projection { def_id: named(&prog, "A") }, args: tcx.tys.mk_list(&[reference]), regions: RegionArgsId::EMPTY }));
        let erased_projection = tcx.tys.erase_regions(projection);
        let predicates = ParamEnv { clauses: vec![
            crate::next_solver::collect::trait_predicate(&tcx.tys, named(&prog, "Tr"), &[GenericArg::Type(erased)]),
            crate::next_solver::Predicate::dummy(crate::next_solver::PredicateKind::Clause(crate::next_solver::ClauseKind::Projection(crate::next_solver::ProjectionClause {
                projection_term: crate::next_solver::AliasTerm::Ty(erased_projection), term: crate::next_solver::Term::Ty(tcx.tys.char_) }))),
        ].into() };
        let env = TypingEnv { limit: Default::default(), param_env: tcx.intern_param_env(predicates), mode: TypingMode::PostTypeckUntilBorrowck { defining_opaque_types: Default::default() } };
        for field in 0..2 {
            assert_eq!(tcx.field_ty(&prog, env, sid, 0, field, &[projection]), tcx.tys.char_);
        }
        assert!(tcx.queries.normalize.query_id(&TypeKey { env, ty: projection }).is_none());
        let id = tcx.queries.normalize.query_id(&TypeKey { env, ty: erased_projection }).unwrap();
        assert_eq!(tcx.queries.engine.dependencies(id), vec![DECLARATIONS]);
        // has_assoc excludes closure captures; the normalization fast path must not.
        let sig = tcx.tys.intern(TyKind::FnPtr(tcx.tys.mk_list(&[]), tcx.tys.unit, crate::types::FnHeader::RUST, 0));
        let closure = tcx.tys.intern(TyKind::Closure(0, 0, crate::types::ClosureArgs { parent_args: tcx.tys.unit, closure_kind_ty: tcx.tys.prim(crate::program::Prim::I8), closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: projection }));
        let normalized = tcx.normalize_erasing_regions(&prog, env, closure);
        assert!(matches!(tcx.tys.kind(normalized), TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: up, .. }) if *up == tcx.tys.char_));
    }

    #[test]
    fn unresolved_components_and_coroutines() {
        let (prog, tcx) = program(br#"#![no_std]
            #[lang = "copy"] trait Copy {}
            #[lang = "phantom_data"] struct Phantom<T>;
            trait Tr { type A; }
            trait Shown {}
            impl Shown for () {}
            fn owner() -> impl Shown {}
        "#);
        let env = TypingEnv::fully_monomorphized(&prog);
        let param = tcx.tys.intern(TyKind::Param(0));
        let projection = tcx.tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy { kind: AliasTyKind::Projection { def_id: named(&prog, "A") }, args: tcx.tys.mk_list(&[param]), regions: RegionArgsId::EMPTY }));
        for ty in [param, projection] {
            assert!(tcx.needs_drop(&prog, env, ty));
            assert!(!tcx.is_freeze(&prog, env, ty));
        }
        // outside its defining scope an opaque is rigid: only its item bounds speak for it
        let opaque = tcx.fn_sig(&prog, named(&prog, "owner")).unwrap().ret;
        let analysis = TypingEnv { limit: Default::default(), param_env: Default::default(), mode: TypingMode::non_body_analysis() };
        assert!(tcx.needs_drop(&prog, analysis, opaque));
        assert!(!tcx.is_freeze(&prog, analysis, opaque));
        let len = tcx.tys.intern_const(crate::consts::ConstKind::Param(crate::consts::ParamConst { index: 0 }));
        assert!(tcx.needs_drop(&prog, env, tcx.tys.intern(TyKind::Array(param, len))));
        let phantom = adt(&prog, &tcx, "Phantom", vec![param]);
        assert!(!tcx.needs_drop(&prog, env, tcx.tys.intern(TyKind::Array(phantom, len))));
        let sig = tcx.tys.intern(TyKind::FnPtr(tcx.tys.mk_list(&[]), tcx.tys.unit, crate::types::FnHeader::RUST, 0));
        let owner = tcx.tys.intern(TyKind::FnDef(named(&prog, "owner"), tcx.tys.mk_list(&[]), RegionArgsId::EMPTY));
        tcx.coroutines.insert((0, 1), ());
        let coroutine = tcx.tys.intern(TyKind::Closure(0, 1, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty: tcx.tys.prim(crate::program::Prim::I8), closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: tcx.tys.unit }));
        assert!(tcx.needs_drop(&prog, env, coroutine));
        assert!(!tcx.is_freeze(&prog, env, coroutine));
    }

}

fn param_env_fp(result: &crate::tcx::ParamEnvId) -> Fingerprint {
    let mut h = KeyHasher(crate::sip::Sip128::new());
    result.hash(&mut h);
    Fingerprint(h.0.finish128())
}
impl Tcx {
    pub(crate) fn type_param_clauses(&self, prog: &Program, owner: DefId, param: u32, assoc: crate::program::Sym) -> Vec<crate::next_solver::Predicate> {
        Providers { tcx: self, prog }.type_param_clauses((owner, param, assoc)).expect("type_param_clauses query")
    }
    pub fn param_env(&self, prog: &Program, def: DefId) -> crate::next_solver::ParamEnv {
        self.param_env_by_id(self.param_env_id(prog, def)).clone()
    }
    /// The declaration query retains its interned identity, as rustc's param_env query does.
    pub fn param_env_id(&self, prog: &Program, def: DefId) -> crate::tcx::ParamEnvId {
        match (Providers { tcx: self, prog }).param_env(def) {
            Ok(env) => env,
            Err(QueryError::Cycle(_)) => {
                let d = prog.def(def);
                self.dcx.report(crate::next_solver::fulfill::ObligationCause {
                    body_id: def, span: prog.files[d.file as usize].ast.item(d.item).lo,
                }, format!("E0391: cycle detected when computing the bounds of `{}`", prog.def_path(def)));
                crate::tcx::ParamEnvId::EMPTY
            }
            Err(e) => panic!("param_env query: {e:?}"),
        }
    }
    /// The dyn_compatibility_violations query (provider: dyn_compatibility_violations_uncached).
    pub fn dyn_compatibility_violations(&self, prog: &Program, def: DefId) -> Vec<DefId> {
        // a cycle (the trait's own bounds name `dyn` of itself) leaves the trait compatible here; rustc reports E0391
        Providers { tcx: self, prog }.dyn_compatibility_violations(def).unwrap_or_default()
    }
    /// The own_existential_vtable_entries query (provider: own_existential_vtable_entries_uncached).
    pub fn own_existential_vtable_entries(&self, prog: &Program, def: DefId) -> Vec<DefId> {
        Providers { tcx: self, prog }.own_existential_vtable_entries(def).expect("own_existential_vtable_entries query")
    }
    /// The first_method_vtable_slot query (provider: first_method_vtable_slot_uncached).
    pub fn first_method_vtable_slot(&self, prog: &Program, key: &crate::next_solver::TraitRef) -> usize {
        let mut key = *key;
        key.args = self.erase_re_infer_args(key.args);
        if key.args.is_scratch() || self.args_have_infer_or_scratch(self.tys.list(key.args)) {
            return self.first_method_vtable_slot_uncached(prog, &key);
        }
        Providers { tcx: self, prog }.first_method_vtable_slot(key).expect("first_method_vtable_slot query")
    }
    /// The codegen_select_candidate query (provider: codegen_select_candidate_uncached).
    pub fn codegen_select_candidate(&self, prog: &Program, typing_env: TypingEnv, mut trait_ref: crate::next_solver::TraitRef) -> Result<crate::next_solver::select::ImplSource, crate::next_solver::codegen::CodegenObligationError> {
        trait_ref.args = self.erase_re_infer_args(trait_ref.args);
        if typing_env.param_env.is_scratch() || trait_ref.args.is_scratch() || self.args_have_infer_or_scratch(self.tys.list(trait_ref.args)) {
            return self.codegen_select_candidate_uncached(prog, typing_env, trait_ref);
        }
        Providers { tcx: self, prog }.codegen_select_candidate((typing_env, trait_ref)).expect("codegen_select_candidate query")
    }
    /// The resolve_instance_raw query (provider: resolve_instance_raw_uncached).
    pub fn resolve_instance_raw(&self, prog: &Program, typing_env: TypingEnv, def: DefId, args: &[TyId]) -> Result<crate::instance::Instance, crate::next_solver::codegen::CodegenObligationError> {
        let list = if args.iter().all(|&t| self.tys.erase_regions(t) == t) {
            // An offline walk can use the provider directly for normalized
            // instances. Concrete trait calls still query impl selection and
            // signature compatibility, without retaining a second query per
            // method and substitution for the lifetime of the graph.
            if !self.queries.engine.incremental() && self.lang_items.get(crate::lang_items::LangItem::DropGlue) != Some(def)
                && args.iter().all(|&t| !self.tys.flags(t).intersects(crate::types::TypeFlags::HAS_ALIAS | crate::types::TypeFlags::HAS_ANY_INFER))
            {
                let parent = prog.def(def).parent;
                if parent == crate::program::NO_DEF || prog.def(parent).kind != DefKind::Trait
                    || typing_env.param_env == crate::tcx::ParamEnvId::EMPTY && args.iter().all(|&t| self.tys.is_concrete(t))
                {
                    let args = self.generic_indices_of(prog, def).intern_args_with_erased_regions(&self.tys, args);
                    return self.resolve_instance_with_normalized_args(prog, typing_env, def, args);
                }
            }
            self.tys.mk_list(args)
        } else {
            let erased: Vec<TyId> = args.iter().map(|&t| self.tys.erase_regions(t)).collect();
            self.tys.mk_list(&erased)
        };
        if typing_env.param_env.is_scratch() || list.is_scratch()
            || self.tys.list(list).iter().any(|&t| self.tys.flags(t).intersects(crate::types::TypeFlags::HAS_ANY_INFER))
        {
            return self.resolve_instance_raw_uncached(prog, typing_env, def, self.tys.list(list));
        }
        Providers { tcx: self, prog }.resolve_instance_raw((typing_env, def, list)).expect("resolve_instance_raw query")
    }
    fn args_have_infer_or_scratch(&self, args: &[GenericArg]) -> bool {
        args.iter().any(|arg| match *arg {
            GenericArg::Type(t) => t.is_scratch() || self.tys.flags(t).intersects(crate::types::TypeFlags::HAS_ANY_INFER),
            GenericArg::Const(c) => c.is_scratch() || c.has_non_region_infer(&self.tys),
            GenericArg::Lifetime(r) => self.tys.is_re_var(r),
        })
    }
    /// The arguments with their region inference variables erased (the same list when they hold none).
    fn erase_re_infer_args(&self, list: crate::types::List<GenericArg>) -> crate::types::List<GenericArg> {
        let needs = |arg: &GenericArg| match *arg {
            GenericArg::Type(t) => t.is_scratch() || self.tys.flags(t).intersects(crate::types::TypeFlags::HAS_RE_INFER),
            GenericArg::Const(c) => c.is_scratch(),
            GenericArg::Lifetime(r) => self.tys.is_re_var(r),
        };
        if !self.tys.list(list).iter().any(needs) { return list; }
        let mut args = self.tys.list(list).to_vec();
        for arg in &mut args {
            match *arg {
                GenericArg::Type(t) if t.is_scratch() || self.tys.flags(t).intersects(crate::types::TypeFlags::HAS_RE_INFER) => {
                    *arg = GenericArg::Type(self.tys.erase_regions(t));
                }
                GenericArg::Const(c) if c.is_scratch() => {
                    *arg = GenericArg::Const(self.tys.erase_const_regions(c, false));
                }
                GenericArg::Lifetime(r) if self.tys.is_re_var(r) => {
                    *arg = GenericArg::Lifetime(crate::types::RegionId::ERASED);
                }
                _ => {}
            }
        }
        self.tys.mk_list(&args)
    }
}

impl Tcx {
    pub(crate) fn resolve_lifetime_names(&self, prog: &Program, owner: DefId) -> std::sync::Arc<crate::tcx::lifetime_resolve::LifetimeResolution> {
        Providers { tcx: self, prog }.resolve_lifetime_names(bound_vars_owner(prog, owner)).expect("lifetime name resolution query")
    }
    pub(crate) fn resolve_bound_vars(&self, prog: &Program, owner: DefId) -> std::sync::Arc<crate::tcx::resolve_bound_vars::ResolveBoundVars> {
        Providers { tcx: self, prog }.resolve_bound_vars(bound_vars_owner(prog, owner)).expect("bound-variable resolution query")
    }
    /// `resolve_bound_vars` with a lazily parsed fn body's own (opening the body): for the
    /// readers of a body (its type check, its constants), never for a signature.
    pub(crate) fn resolve_bound_vars_with_body(&self, prog: &Program, owner: DefId) -> std::sync::Arc<crate::tcx::resolve_bound_vars::ResolveBoundVars> {
        Providers { tcx: self, prog }.resolve_bound_vars_with_body(bound_vars_owner(prog, owner)).expect("body bound-variable resolution query")
    }
    /// `resolve_lifetime_names` with a lazily parsed fn body's own (opening the body).
    pub(crate) fn resolve_lifetime_names_with_body(&self, prog: &Program, owner: DefId) -> std::sync::Arc<crate::tcx::lifetime_resolve::LifetimeResolution> {
        let owner = bound_vars_owner(prog, owner);
        if !prog.fn_is_lazy(owner) { return self.resolve_lifetime_names(prog, owner); }
        self.resolve_bound_vars_with_body(prog, owner).names().clone()
    }
}

fn bound_vars_owner(prog: &Program, mut owner: DefId) -> DefId {
    if let Some(data) = prog.impl_trait_in_trait_data.get(&owner) {
        owner = match *data {
            relax_front::assoc::ImplTraitInTraitData::Trait { fn_def_id, .. } | relax_front::assoc::ImplTraitInTraitData::Impl { fn_def_id } => fn_def_id,
        };
    }
    while matches!(prog.def(owner).kind, crate::program::DefKind::AnonConst | crate::program::DefKind::OpaqueTy | crate::program::DefKind::Closure | crate::program::DefKind::Field | crate::program::DefKind::Variant) {
        owner = prog.def(owner).parent;
    }
    owner
}

fn opaque_generics_fp(value: &crate::next_solver::rpitit::OpaqueGenerics) -> Fingerprint {
    let mut hash = KeyHasher(crate::sip::Sip128::new()); value.hash(&mut hash); Fingerprint(hash.0.finish128())
}
fn item_bounds_fp(value: &Vec<crate::next_solver::Predicate>) -> Fingerprint {
    let mut hash = KeyHasher(crate::sip::Sip128::new()); value.hash(&mut hash); Fingerprint(hash.0.finish128())
}
fn variances_fp(value: &crate::types::variance::Variances) -> Fingerprint {
    let mut hash = KeyHasher(crate::sip::Sip128::new()); value.hash(&mut hash); Fingerprint(hash.0.finish128())
}

impl Tcx {
    /// rustc_hir_analysis/src/coherence/mod.rs: coherence is checked after the
    /// complete impl index has been published, independently of body reachability.
    pub fn coherence_check(&self, prog: &Program) {
        self.coherence_check_of(prog, None);
    }

    /// `coherence_check` for the traits/inherent impls of `crates` only (None: every crate).
    pub fn coherence_check_of(&self, prog: &Program, crates: Option<&[u32]>) {
        // The collected per-trait index supplies impls; this pass preserves each crate's
        // traits in the order of its first impl of them (what a per-crate scan finds).
        let mut traits_of: Vec<Vec<DefId>> = vec![Vec::new(); prog.crates.len()];
        let mut inherent = vec![Vec::new(); prog.crates.len()];
        let mut seen: crate::fxhash::HashSet<(u32, DefId)> = Default::default();
        for im in &prog.impls {
            let krate=prog.def(im.def).krate;
            let Some(td)=self.impl_trait(prog, im.def) else {
                inherent[krate as usize].push(im.def);
                continue;
            };
            if seen.insert((krate,td)) { traits_of[krate as usize].push(td); }
        }
        let mut checks = Vec::new();
        for (i, traits) in traits_of.into_iter().enumerate() {
            if matches!(prog.syms.str(prog.crates[i].name),"core"|"alloc"|"std"|"proc_macro") { continue; }
            let krate = i as u32;
            if crates.is_some_and(|c| !c.contains(&krate)) { continue; }
            checks.extend(traits.into_iter().map(|td| (krate, Some(td))));
            checks.push((krate, None));
        }
        let check = |&(krate, td): &(u32, Option<DefId>)| {
            let providers = Providers { tcx: self, prog };
            if let Some(td) = td {
                providers.specialization_graph_with((krate, td), Some(self.trait_impls_of(prog, td))).expect("coherence query");
            } else {
                providers.inherent_overlap_with(DefId(krate), Some(&inherent[krate as usize])).expect("inherent coherence query");
            }
        };
        // The installer's full check and named checks can share the pool across
        // crate boundaries. Background coherence stays on its calling thread.
        if crates.is_some() || !self.queries.engine.incremental() {
            crate::lint::par_each(&checks, check);
        } else {
            checks.iter().for_each(check);
        }
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&TYPECK_READS, relax_session::sync::Mutex::new(None));
    reset(&BODIES_CHECKED, std::sync::atomic::AtomicU64::new(0));
}
