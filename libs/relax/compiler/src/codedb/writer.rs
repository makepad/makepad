//! One cold generation from a loaded Program and its collected Tcx. Extraction
//! only reads. Every fact is either stated or marked unstated, so that a reader
//! recollects it instead of learning that it does not exist.
#![forbid(unsafe_code)]

use super::{terms::{self, Encoder, UNSETTLED}, schema::StagedCrate, AppRecipe, AssociatedItem, Binding, BodyPlace,
    CodeDbRoot, CodeDbStore, Coherence, CrateIdentity, CrateMeta, Definition, DefPath, Error, Expansion, FileInstance,
    GenericHeader, HygieneMark, ImplHeader, MacroKind, MacroReplay, Module, Namespace, Origin, PathData, Polarity, Producer,
    Publisher, Receiver, ReplayFailure, RootId, Segment, Signature, TermBytes, TraitRef, Transparency, Visibility};
use crate::cache::pool_identity::{CrateLogicalId, DefPathId};
use crate::cache::pool_runtime::crate_logical_ids;
use crate::cache::pool_symbols::DefBytes;
use crate::front::{file_manifest, FileRow};
use crate::lexer::T;
use relax_base::{dirs::Anchors, fxhash::HashMap, sha256::sha256};
use relax_front::codedb_front as front;
use relax_front::parser::ParsedFile;
use relax_front::program::{BindVis, DefId, DefKind, Program, NO_DEF};
use relax_pool_wire::{Digest32, SourceFence};
use relax_types::tcx::{ty_key, Tcx};
use relax_types::types::TyKind;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What became durable. The segments are in the recipe's crate order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodeDbCommit {
    pub root: RootId,
    pub segments: Vec<Segment>,
    pub root_len: u64,
}

/// One collection's file revisions and the body locals open at the start
/// of the write. Demand compilation may open more bodies through `&Program`.
pub(crate) struct WriteSnapshot {
    files: Vec<Arc<ParsedFile>>,
    bodies: Vec<DefId>,
}

impl WriteSnapshot {
    /// Capture the immutable inputs now. The writer hashes them on first use.
    pub(crate) fn new(prog: &Program) -> Self {
        let bodies = prog.body_defs.owners().flat_map(|(owner, b)| (0..b.defs.len()).map(move |i| DefId::body_local(owner, i as u16)));
        Self { files: prog.files.clone(), bodies: bodies.collect() }
    }

    pub(crate) fn check_files(&self, prog: &Program) -> Result<(), Error> {
        if prog.has_edit_versions() || self.files.len() != prog.files.len() || self.files.iter().zip(&prog.files).any(|(a, b)| !Arc::ptr_eq(a, b)) {
            return Err(Error::Stale);
        }
        Ok(())
    }

    pub(crate) fn recipe(&self, prog: &Program, facts: &super::GraphFacts) -> Result<AppRecipe, Error> {
        self.check_files(prog)?;
        AppRecipe::of_program(prog, facts)
    }

    fn write_generation(self, store: &dyn CodeDbStore, prog: &Program, tcx: &Tcx, recipe: AppRecipe) -> Result<CodeDbCommit, Error> {
        self.encode(store, prog, tcx, &recipe, false, || true)?.publish(|| recipe.certify(prog))
    }
}

/// Publish the checked front of an embedded app alongside its executable
/// image. The caller fences renames against the receiver's source clocks.
pub fn write_embedded(cache: &std::path::Path, seal: relax_pool_wire::recipe::AppSeal, source: SourceFence,
    u: &crate::jit::Unit, root: u32) -> Result<CodeDbCommit, Error> {
    let dir = super::DirectoryStore::partition(cache, &seal)?;
    let store = super::DirectoryStore::new(dir, std::sync::Arc::new(std::sync::RwLock::new(source)));
    let store = super::SealedStore::new(store, seal, source);
    settle_declarations(&u.prog, &u.tcx);
    let snapshot = WriteSnapshot::new(&u.prog);
    let recipe = snapshot.recipe(&u.prog, &super::GraphFacts { root, ..Default::default() })?;
    snapshot.encode(&store, &u.prog, &u.tcx, &recipe, true, || true)?.publish(|| recipe.certify(&u.prog))
}

/// Write each crate's segment and then the one root that selects them. The
/// recipe is checked against the Program and every input once more just before
/// the root, so the previous generation stays selected if anything moved.
pub fn write_generation(store: &dyn CodeDbStore, prog: &Program, tcx: &Tcx, recipe: AppRecipe) -> Result<CodeDbCommit, Error> {
    WriteSnapshot::new(prog).write_generation(store, prog, tcx, recipe)
}

/// All rows now own their bytes. Neither a segment flush nor the root's
/// index merge needs to exclude edits from the live front.
pub(crate) struct EncodedGeneration<'a> {
    store: &'a dyn CodeDbStore,
    identity: (relax_pool_wire::recipe::AppSeal, SourceFence),
    previous: Option<RootId>,
    recipe: &'a AppRecipe,
    environments: Vec<Option<super::RecordedEnv>>,
    selections: Vec<u128>,
    rows: Vec<Result<StagedCrate, Error>>,
    start: Instant,
    extracted: Duration,
    staging: Duration,
    slowest: (Duration, usize),
}

impl WriteSnapshot {
    pub(crate) fn encode<'s>(&self, store: &'s dyn CodeDbStore, prog: &Program, tcx: &Tcx, recipe: &'s AppRecipe,
        embedded: bool, current: impl Fn() -> bool + Sync) -> Result<EncodedGeneration<'s>, Error> {
        let start = Instant::now();
        let extractor = Extractor::new(prog, tcx, recipe, self)?;
        let extracted = start.elapsed();
        let identity = store.identity();
        let previous = store.selected()?;
        let crates = &recipe.crates;
        let mut environments: Vec<_> = prog.crates.iter().map(super::RecordedEnv::of).collect();
        if embedded {
            let anchors = Anchors::current(&crate::std_dir());
            for (env, c) in environments.iter_mut().zip(crates) {
                if let Some(env) = env { env.record_outputs(c, &anchors)?; }
            }
        }
        let selections = prog.crates.iter().map(|c| c.context.fingerprint()).collect();
        let slowest = relax_session::sync::Mutex::new((Duration::ZERO, 0));
        let begun = Instant::now();
        // Each crate's rows and encoding are its own: every worker takes the next crate.
        let rows = par_map(crates.len(), 1, |k| {
            if !current() { return Err(Error::Stale); }
            let one = Instant::now();
            let staged = StagedCrate::of(k, crates[k].id, extractor.segment(k as u32, crates[k].id));
            let took = one.elapsed();
            let mut slowest = slowest.lock().unwrap();
            if took > slowest.0 { *slowest = (took, k); }
            staged
        });
        if !current() { return Err(Error::Stale); }
        let slowest = *slowest.lock().unwrap();
        Ok(EncodedGeneration { store, identity, previous, recipe, environments, selections, rows, start, extracted, staging: begun.elapsed(), slowest })
    }
}

impl EncodedGeneration<'_> {
    /// Keep the certification's guard through the atomic compare and switch.
    pub(crate) fn publish<G>(self, certify: impl Fn() -> Result<G, Error>) -> Result<CodeDbCommit, Error> {
        let Self { store, identity: (seal, fence), previous, recipe, environments, selections, rows, start, extracted, staging, slowest } = self;
        let mut txn = Transaction { store, certify: &certify, segments: Vec::new(), root_len: 0, times: Times::default() };
        let root = CodeDbRoot::publish_recorded(&mut txn, previous, fence, seal, recipe.clone(), environments, selections, |_| rows)?;
        if crate::preload::trace() {
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let (slow, k) = slowest;
            let bytes: u64 = txn.root_len + txn.segments.iter().map(|s| s.len).sum::<u64>();
            eprintln!("boot-trace: codedb: write {} crates, {:.1} MB: extractor {:.1}, segments {:.1} (slowest {} {:.1}), stage {:.1}, certify {:.1}, select {:.1}, total {:.1} ms",
                recipe.crates.len(), bytes as f64 / 1e6, ms(extracted), ms(staging), recipe.crates.get(k).map_or("-", |c| c.name.as_str()), ms(slow),
                ms(txn.times.stage), ms(txn.times.certify), ms(txn.times.select), ms(start.elapsed()));
        }
        Ok(CodeDbCommit { root, segments: txn.segments, root_len: txn.root_len })
    }
}

struct Transaction<'a, G> {
    store: &'a dyn CodeDbStore,
    certify: &'a dyn Fn() -> Result<G, Error>,
    segments: Vec<Segment>,
    root_len: u64,
    times: Times,
}

#[derive(Default)]
struct Times { stage: Duration, certify: Duration, select: Duration }

impl<G> Transaction<'_, G> {
    /// The source and every input are still the ones the rows were read from.
    fn certified(&mut self, fence: SourceFence, root: &[u8]) -> Result<G, Error> {
        if self.store.identity().1 != fence { return Err(Error::Stale); }
        let start = Instant::now();
        let guard = (self.certify)()?;
        self.times.certify = start.elapsed();
        self.root_len = root.len() as u64;
        Ok(guard)
    }
}

impl<G> Publisher for Transaction<'_, G> {
    fn selected(&self) -> Result<Option<RootId>, Error> { self.store.selected() }

    fn stage(&mut self, segment: Segment, bytes: &[u8]) -> Result<(), Error> {
        self.store.stage(segment, bytes)?;
        self.segments.push(segment);
        Ok(())
    }

    fn stage_batch(&mut self, segments: &[(Segment, Vec<u8>)]) -> Result<(), Error> {
        let start = Instant::now();
        self.store.stage_batch(segments)?;
        self.times.stage = start.elapsed();
        self.segments.extend(segments.iter().map(|&(segment, _)| segment));
        Ok(())
    }

    fn select(&mut self, previous: Option<RootId>, fence: SourceFence, root: &[u8]) -> Result<(), Error> {
        let _guard = self.certified(fence, root)?;
        self.store.select(previous, root)
    }

    fn select_encoded(&mut self, previous: Option<RootId>, fence: SourceFence, root: &CodeDbRoot, bytes: &[u8]) -> Result<(), Error> {
        let _guard = self.certified(fence, bytes)?;
        let start = Instant::now();
        self.store.select_encoded(previous, root, bytes)?;
        self.times.select = start.elapsed();
        Ok(())
    }
}

/// `f` over `0..n` on up to `budget::cores()` workers, this thread one of them. Each worker
/// claims the next `chunk` indices, so uneven items balance and each worker reads a
/// contiguous run. Results come back in index order.
pub(super) fn par_map<R: Send>(n: usize, chunk: usize, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
    let chunk = chunk.max(1);
    let parts = n.div_ceil(chunk);
    let width = (makepad_cpu_budget::cores() as usize).min(parts);
    if width < 2 { return (0..n).map(f).collect(); }
    let next = AtomicUsize::new(0);
    let run = || {
        let mut done = Vec::new();
        loop {
            let part = next.fetch_add(1, Ordering::Relaxed);
            if part >= parts { return done; }
            done.push((part, (part * chunk..n.min(part * chunk + chunk)).map(&f).collect::<Vec<R>>()));
        }
    };
    let done = crate::pool::scope(|scope| {
        let helpers: Vec<_> = (1..width).map(|_| scope.spawn(run)).collect();
        let mut done = run();
        for helper in helpers { done.extend(helper.join().unwrap_or_else(|e| std::panic::resume_unwind(e))); }
        done
    });
    crate::lint::in_index_order(parts, done).flatten().collect()
}

/// Lower every declaration a generation states. This also reads the late inputs
/// their constants name, so it comes before `AppRecipe::of_program`. Each
/// declaration is a query of its own, whichever worker asks first.
pub fn settle_declarations(prog: &Program, tcx: &Tcx) {
    let start = Instant::now();
    par_map(prog.defs.len(), 32, |i| {
        let d = DefId(i as u32);
        // Every impl and trait gets its own query. Only signature
        // encoding needs to combine those clauses with a method's.
        match declared(prog, d) {
            Declared::Callable => { tcx.fn_sig(prog, d); tcx.own_clauses_of(prog, d); }
            Declared::Typed => { let _ = tcx.type_of(prog, d); }
            Declared::Alias => { let _ = tcx.type_of(prog, d); tcx.own_clauses_of(prog, d); tcx.generic_indices_of(prog, d); }
            Declared::Generic => { tcx.own_clauses_of(prog, d); tcx.generic_indices_of(prog, d); }
            Declared::Plain | Declared::Unstated => {}
        }
    });
    if crate::preload::trace() {
        eprintln!("boot-trace: codedb: settle {} declarations on {} cores {:.1} ms", prog.defs.len(), makepad_cpu_budget::cores(),
            start.elapsed().as_secs_f64() * 1e3);
    }
}

enum Declared { Callable, Typed, Alias, Generic, Plain, Unstated }

/// What a definition declares, or that only a later phase knows it.
fn declared(prog: &Program, d: DefId) -> Declared {
    let def = prog.def(d);
    match def.kind {
        DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn => Declared::Callable,
        DefKind::Const | DefKind::AssocConst | DefKind::AnonConst | DefKind::Static => Declared::Typed,
        DefKind::TypeAlias => Declared::Alias,
        DefKind::AssocTy if prog.impl_trait_in_trait_data.contains_key(&d) => Declared::Typed,
        DefKind::AssocTy => {
            let ast = &prog.files[def.file as usize].ast;
            let defined = matches!(&ast.item(def.item).kind, crate::ast::ItemKind::TypeAlias(r) if ast.row(*r).ty.get().is_some());
            if defined { Declared::Typed } else { Declared::Unstated }
        }
        DefKind::Trait | DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Impl => Declared::Generic,
        // An opaque type's hidden type needs its owner's body checked.
        DefKind::OpaqueTy | DefKind::ForeignStatic => Declared::Unstated,
        DefKind::Mod | DefKind::Variant | DefKind::ForeignTy | DefKind::Closure | DefKind::Field
            | DefKind::MacroRules | DefKind::Prim(_) => Declared::Plain,
    }
}

struct Extractor<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    ids: Vec<CrateIdentity>,
    files: Vec<FileRow>,
    anchors: Anchors,
    paths: HashMap<DefId, DefPath>,
    /// Each crate's definitions in number order, opened bodies last.
    owned: Vec<Vec<DefId>>,
    /// Each crate's impls with their place in the eager candidate order.
    impls: Vec<Vec<(u64, DefId)>>,
    /// Modules that wait for a file the selection left out.
    incomplete: BTreeSet<u32>,
    /// `macro_rules!` items by file and start.
    macros: BTreeMap<(&'a str, u32), DefId>,
}

impl<'a> Extractor<'a> {
    fn new(prog: &'a Program, tcx: &'a Tcx, recipe: &AppRecipe, snapshot: &WriteSnapshot) -> Result<Self, Error> {
        // An edited file has two versions, and one generation states only one.
        snapshot.check_files(prog)?;
        if prog.codedb_generation().is_some() || tcx.candidate_universe().is_some() { return Err(Error::Incompatible); }
        if !prog.errors.is_empty() || !tcx.errors.is_empty() { return Err(Error::Corrupt("program errors")); }
        let anchors = Anchors::current(&crate::std_dir());
        let logical = crate_logical_ids(prog, &anchors).map_err(|_| Error::DuplicateKey)?;
        if logical.len() != recipe.crates.len() || logical.iter().zip(&recipe.crates).any(|(id, c)| id.0 != c.id.logical) {
            return Err(Error::Incompatible);
        }
        // The caller settled the declarations before it made the recipe. Rows read
        // them again on demand, and the root's certify fails on any input read since.
        if snapshot.bodies.iter().any(|&d| !prog.has_def(d)) { return Err(Error::Stale); }
        let start = Instant::now();
        let files = file_manifest(prog);
        if crate::preload::trace() {
            eprintln!("boot-trace: codedb: manifest {} files {:.1} ms", files.len(), start.elapsed().as_secs_f64() * 1e3);
        }
        let mut owned = vec![Vec::new(); prog.crates.len()];
        for d in (0..prog.defs.len()).map(|i| DefId(i as u32)).chain(snapshot.bodies.iter().copied()) {
            let def = prog.def(d);
            if matches!(def.kind, DefKind::Prim(_)) { continue; }
            owned.get_mut(def.krate as usize).ok_or(Error::Corrupt("definition crate"))?.push(d);
        }
        let prims = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|&d| matches!(prog.def(d).kind, DefKind::Prim(_)));
        let paths = paths_of(prog, &logical, &anchors, prims.chain(owned.iter().flatten().copied()).collect())?;
        let macros = prog.defs.iter().enumerate().filter(|(_, d)| d.kind == DefKind::MacroRules).map(|(i, d)| {
            let item = prog.files[d.file as usize].ast.item(d.item);
            ((prog.file_paths[d.file as usize].as_str(), item.lo), DefId(i as u32))
        }).collect();
        Ok(Self { prog, tcx, ids: recipe.crates.iter().map(|c| c.id).collect(), files, anchors, paths,
            impls: impl_order(prog, tcx)?, owned, incomplete: incomplete_modules(prog), macros })
    }

    fn path(&self, d: DefId) -> Result<&DefPath, Error> { self.paths.get(&d).ok_or(UNSETTLED) }

    fn segment(&self, k: u32, id: CrateIdentity) -> Result<CrateMeta, Error> {
        let references = RefCell::new(BTreeMap::new());
        let path = |d: DefId| {
            let path = self.path(d)?;
            let def = self.prog.def(d);
            if def.krate != k || matches!(def.kind, DefKind::Prim(_)) { references.borrow_mut().insert(path.clone(), d.0); }
            Ok(path.clone())
        };
        let mut row = Rows { x: self, krate: k, path: &path, terms: Encoder { tys: &self.tcx.tys, path: &path },
            headers: BTreeMap::new(), variants: BTreeMap::new(), unstated: BTreeSet::new() };
        let files = row.files()?;
        let modules = row.modules()?;
        let definitions = self.owned[k as usize].iter().map(|&d| Ok((d.0, row.definition(d)?))).collect::<Result<BTreeMap<_, _>, Error>>()?;
        let impls = self.impls[k as usize].iter().map(|&(at, d)| Ok((at, row.impl_header(d)?))).collect::<Result<BTreeMap<_, _>, Error>>()?;
        let expansions = row.expansions()?;
        let mut replay = BTreeMap::new();
        for &f in files.keys() {
            if let Some(proof) = super::macro_replay::output(&self.prog.files[f as usize])? {
                replay.insert(f, proof);
            }
        }
        let (headers, variants, unstated) = (row.headers, row.variants, row.unstated);
        let info = &self.prog.crates[k as usize];
        Ok(CrateMeta { id, crate_name: info.crate_name(self.prog).into_owned(), recursion_limit: info.recursion_limit as u64, files, modules, definitions, impls, expansions, replay, headers, variants, unstated,
            references: references.into_inner(), slots: BTreeMap::new(), provenance: BTreeMap::new(), dependents: BTreeMap::new() })
    }
}

/// The pool's paths. Items of sibling blocks can share one. Each of those then
/// carries its place among them, in definition order.
pub(super) fn paths_of(prog: &Program, logical: &[CrateLogicalId], anchors: &Anchors, defs: Vec<DefId>) -> Result<HashMap<DefId, DefPath>, Error> {
    let start = Instant::now();
    let encode = DefPathId::batch_for(prog, anchors, defs.len());
    let indexed = start.elapsed();
    let ids = par_map(defs.len(), 64, |k| {
        let d = defs[k];
        encode(logical[prog.def(d).krate as usize], d).map_err(|_| Error::Corrupt("definition path"))
    }).into_iter().collect::<Result<Vec<_>, Error>>()?;
    drop(encode);
    crate::jit::jit_obs().inc_codedb_defs_hashed(ids.len() as u64);
    if crate::preload::trace() {
        eprintln!("boot-trace: codedb: paths {} definitions, block index {:.1}, path ids {:.1} ms",
            defs.len(), indexed.as_secs_f64() * 1e3, (start.elapsed() - indexed).as_secs_f64() * 1e3);
    }
    // A second occurrence gives the first one ordinal zero. Keep the
    // latest index so each path needs just one full lookup.
    let mut seen = HashMap::with_capacity_and_hasher(ids.len(), Default::default());
    let mut places = vec![None; ids.len()];
    for (k, id) in ids.iter().enumerate() {
        if let Some(previous) = seen.insert(id.bytes(), k) {
            let last = *places[previous].get_or_insert(0u32);
            places[k] = Some(last + 1);
        }
    }
    drop(seen);
    let paths = par_map(defs.len(), 256, |k| -> Result<_, Error> {
        let bytes = if let Some(place) = places[k] {
            let mut path = ids[k].bytes().to_vec();
            path.push(10);
            path.extend_from_slice(&4u64.to_le_bytes());
            path.extend_from_slice(&place.to_le_bytes());
            path.into()
        } else { ids[k].shared_bytes() };
        Ok((defs[k], DefPath::new(PathData::from_pool(DefBytes(bytes))?)))
    });
    let mut by_def = HashMap::with_capacity_and_hasher(paths.len(), Default::default());
    for path in paths {
        let (def, path) = path?;
        by_def.insert(def, path);
    }
    Ok(by_def)
}

/// Each list's own impl numbers, sorted and dealt out in list order. Lists are
/// disjoint, so every impl has one number and each list sorts as it was.
fn impl_order(prog: &Program, tcx: &Tcx) -> Result<Vec<Vec<(u64, DefId)>>, Error> {
    let mut impls = vec![Vec::new(); prog.crates.len()];
    let mut listed = 0;
    let traits = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|&d| prog.def(d).kind == DefKind::Trait);
    for list in traits.map(|t| tcx.trait_impls_of(prog, t)).chain(tcx.inherent.values().map(Vec::as_slice)) {
        let mut order: Vec<u32> = list.iter().map(|&d| prog.def(d).sub).collect();
        order.sort_unstable();
        listed += list.len();
        for (at, &imp) in order.into_iter().zip(list) { impls[prog.def(imp).krate as usize].push((at.into(), imp)); }
    }
    // An impl in no list would read back as a certified miss.
    if listed != prog.impls.len() { return Err(Error::Corrupt("uncollected impl")); }
    Ok(impls)
}

/// A glob of an incomplete module, or an import that waits for one, leaves its
/// own module incomplete too.
fn incomplete_modules(prog: &Program) -> BTreeSet<u32> {
    let mut open: BTreeSet<u32> = prog.skipped_files.keys().copied().collect();
    if open.is_empty() { return open; }
    open.extend(prog.imports.iter().filter(|i| !i.done).map(|i| i.module));
    loop {
        let before = open.len();
        for (m, md) in (0u32..).zip(prog.mods.iter()) {
            let waits = |(target, _): &(DefId, BindVis)| { let d = prog.def(*target); d.kind == DefKind::Mod && open.contains(&d.sub) };
            if md.globs().iter().any(waits) { open.insert(m); }
        }
        if open.len() == before { return open; }
    }
}

/// None for a term only the owning body's check can settle.
fn settled<T>(term: Result<T, Error>) -> Result<Option<T>, Error> {
    match term { Err(UNSETTLED) => Ok(None), other => other.map(Some) }
}

/// One segment under construction. `path` notes each foreign definition named.
struct Rows<'a> {
    x: &'a Extractor<'a>,
    krate: u32,
    path: &'a dyn Fn(DefId) -> Result<DefPath, Error>,
    terms: Encoder<'a>,
    headers: BTreeMap<u32, GenericHeader>,
    variants: BTreeMap<u32, Vec<(u32, bool)>>,
    unstated: BTreeSet<u32>,
}

impl Rows<'_> {
    fn files(&self) -> Result<BTreeMap<u32, FileInstance>, Error> {
        let (x, prog) = (self.x, self.x.prog);
        let root = prog.mods[prog.crates[self.krate as usize].root_mod as usize].def;
        let mut seen = HashMap::<(DefPath, String), u32>::default();
        let mut files = BTreeMap::new();
        for (f, file) in x.files.iter().enumerate().filter(|(f, _)| prog.file_crate[*f] == self.krate) {
            let owner = file.module.map_or(root, |m| prog.mods[m as usize].def);
            let module = (self.path)(owner)?;
            let path = x.anchors.anchored(&prog.file_paths[f]).unwrap_or_else(|| prog.file_paths[f].clone());
            let next = seen.entry((module.clone(), path.clone())).or_default();
            files.insert(f as u32, FileInstance { path, source: Digest32(file.source), module, occurrence: *next });
            *next += 1;
        }
        Ok(files)
    }

    fn limit(&self, to: BindVis) -> Result<Visibility, Error> {
        Ok(match to {
            None => Visibility::Public,
            Some(m) => Visibility::Restricted { module: (self.path)(self.x.prog.mods[m as usize].def)? },
        })
    }

    fn modules(&mut self) -> Result<BTreeMap<u32, Module>, Error> {
        let prog = self.x.prog;
        let mut modules = BTreeMap::new();
        for (m, md) in (0u32..).zip(prog.mods.iter()).filter(|(_, md)| md.krate == self.krate) {
            let own = prog.def(md.def);
            // A block's module shares the definition of the module it is in.
            if own.kind != DefKind::Mod || own.sub != md.normal { return Err(Error::Corrupt("module")); }
            if self.x.incomplete.contains(&m) { self.unstated.insert(md.def.0); }
            let row = prog.module(m).ok().flatten().ok_or(Error::Corrupt("module"))?;
            let mut bindings = row.bindings.iter().map(|b| Ok(Binding {
                name: prog.syms.str(b.name).into(),
                namespace: match b.namespace {
                    front::Namespace::Type => Namespace::Type,
                    front::Namespace::Value => Namespace::Value,
                    front::Namespace::Macro => Namespace::Macro,
                },
                target: (self.path)(b.target)?, visibility: self.limit(b.visibility)?, import_flags: b.import_flags,
            })).collect::<Result<Vec<_>, Error>>()?;
            // The table is unordered, unlike globs, where the first match can win.
            bindings.sort_unstable_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
            modules.insert(m, Module {
                definition: md.def.0, normal: row.normal, lexical_parent: row.lexical_parent, parent_mod: row.parent_mod, bindings,
                globs: row.globs.iter().map(|&(d, v)| Ok(((self.path)(d)?, self.limit(v)?))).collect::<Result<_, Error>>()?,
                anon_traits: row.anon_traits.iter().map(|&(d, used)| Ok(((self.path)(d)?, used))).collect::<Result<_, Error>>()?,
            });
        }
        Ok(modules)
    }

    fn visibility(&self, d: DefId) -> Result<Visibility, Error> {
        let prog = self.x.prog;
        let def = prog.def(d);
        if !def.is_pub { return self.limit(Some(prog.mods[def.scope as usize].normal)); }
        let is_item = match def.kind {
            DefKind::Mod => def.parent != NO_DEF && prog.mods[def.sub as usize].lexical_parent.is_none(),
            DefKind::Variant | DefKind::Field | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy
                | DefKind::Impl | DefKind::MacroRules | DefKind::Prim(_) => false,
            _ => true,
        };
        if !is_item { return Ok(Visibility::Public); }
        let vis = prog.files[def.file as usize].ast.item(def.item).vis();
        if matches!(vis.kind(), crate::ast::VisKind::Private) { return Ok(Visibility::Public); }
        Ok(match self.limit(prog.vis_module(def.file, def.scope, &vis))? {
            Visibility::Restricted { module } => Visibility::Scoped { module },
            public => public,
        })
    }

    fn definition(&mut self, d: DefId) -> Result<Definition, Error> {
        let prog = self.x.prog;
        let def = prog.def(d);
        let body = d.is_body_local().then(|| BodyPlace { skeleton: d.body_owner().0, ordinal: d.body_ord() as u32 });
        let (mut ty, mut signature) = (None, None);
        let stated = if body.is_some() && def.kind != DefKind::AnonConst { false } else {
            match declared(prog, d) {
                Declared::Callable => { signature = self.signature(d)?.map(Into::into); signature.is_some() }
                Declared::Typed => { ty = self.type_of(d)?; ty.is_some() }
                Declared::Alias => { ty = self.type_of(d)?; self.header(d)? && ty.is_some() }
                Declared::Generic => def.kind == DefKind::Impl || self.header(d)?,
                Declared::Plain => true,
                Declared::Unstated => false,
            }
        };
        if !stated { self.unstated.insert(d.0); }
        if def.kind == DefKind::Enum && body.is_none() {
            let variants = prog.variants[def.sub as usize].iter()
                .map(|&v| (v.0, prog.lookup_in_container(d, prog.def(v).name, false).is_none())).collect();
            self.variants.insert(d.0, variants);
        }
        Ok(Definition {
            path: (self.path)(d)?, name: prog.syms.str(def.name).into(), kind: def.kind, file: def.file, scope: def.scope,
            sub: def.sub, visibility: self.visibility(d)?, parent: (def.parent != NO_DEF).then_some(def.parent.0), body, ty, signature,
        })
    }

    fn type_of(&self, d: DefId) -> Result<Option<TermBytes>, Error> {
        match self.x.tcx.type_of(self.x.prog, d) { Ok(t) => settled(self.terms.ty(t)), Err(_) => Ok(None) }
    }

    fn signature(&self, d: DefId) -> Result<Option<Signature>, Error> {
        let (prog, tcx) = (self.x.prog, self.x.tcx);
        match tcx.fn_sig(prog, d) {
            Some(sig) if tcx.signature_errors(prog, d).is_empty() => settled(self.terms.signature(sig, &tcx.clauses_of(prog, d))),
            _ => Ok(None),
        }
    }

    fn header(&mut self, d: DefId) -> Result<bool, Error> {
        let (prog, tcx) = (self.x.prog, self.x.tcx);
        let def = prog.def(d);
        let ast = &prog.files[def.file as usize].ast;
        let clauses = tcx.own_clauses_of(prog, d);
        let parameters = settled(self.terms.parameters(tcx.generic_indices_of(prog, d), clauses))?;
        let predicates = settled(clauses.iter().map(|p| self.terms.predicate(p)).collect::<Result<_, _>>())?;
        let (Some(parameters), Some(predicates)) = (parameters, predicates) else { return Ok(false) };
        let auto = def.kind == DefKind::Trait && ast.as_trait(&ast.item(def.item).kind).is_some_and(|t| t.auto);
        self.headers.insert(d.0, GenericHeader { auto, parameters, predicates });
        Ok(true)
    }

    // A trait impl that cannot be stated fails the write. Leaving it out would
    // certify that its trait has no such impl.
    fn impl_header(&self, d: DefId) -> Result<ImplHeader, Error> {
        let (prog, tcx) = (self.x.prog, self.x.tcx);
        let def = prog.def(d);
        let ast = &prog.files[def.file as usize].ast;
        let item = ast.item(def.item);
        let imp = ast.as_impl(&item.kind).ok_or(Error::Corrupt("impl header"))?;
        let row = tcx.impl_row(prog, d).filter(|r| r.is_present()).ok_or(Error::Corrupt("impl header"))?;
        let clauses = tcx.own_clauses_of(prog, d);
        let trait_ref = row.trait_def().map(|t| Ok::<_, Error>(TraitRef { definition: (self.path)(t)?,
            arguments: self.terms.split_args(row.trait_regions, row.trait_args)? })).transpose()?;
        let key = ty_key(&tcx.tys, row.self_ty);
        let receiver = match *tcx.tys.kind(row.self_ty) {
            TyKind::Param(index) if trait_ref.is_some() => Receiver::Parameter { index },
            _ => terms::receiver(key, self.path)?,
        };
        let subject = match *tcx.tys.kind(row.self_ty) { TyKind::Adt(a, ..) | TyKind::Dyn(a, ..) | TyKind::Foreign(a) => Some(a), _ => None };
        let items = prog.impls[def.sub as usize].items.iter().map(|&i| {
            let own = prog.def(i);
            Ok(AssociatedItem {
                definition: (self.path)(i)?, trait_item: prog.trait_item_def_id.get(&i).map(|&t| (self.path)(t)).transpose()?,
                visibility: self.visibility(i)?, defaulted: prog.files[own.file as usize].ast.item(own.item).is_default(),
            })
        }).collect::<Result<_, Error>>()?;
        Ok(ImplHeader {
            definition: (self.path)(d)?, trait_ref, receiver, self_ty: self.terms.ty(row.self_ty)?,
            polarity: if imp.negative { Polarity::Negative } else { Polarity::Positive },
            parameters: self.terms.parameters(tcx.generic_indices_of(prog, d), clauses)?,
            predicates: clauses.iter().map(|p| self.terms.predicate(p)).collect::<Result<_, _>>()?,
            items, visibility: self.visibility(d)?,
            coherence: Coherence {
                local: row.trait_def().into_iter().chain(subject).any(|d| prog.def(d).krate == self.krate),
                default_impl: imp.default_, specialization_parent: None,
                reservation: crate::lang_items::has_attr(prog, def.file, ast.list(item.attrs), "rustc_reservation_impl"),
            },
        })
    }

    /// The replay chain of every scope that holds generated items.
    fn expansions(&self) -> Result<BTreeMap<DefPath, MacroReplay>, Error> {
        let prog = self.x.prog;
        let mut scopes = BTreeMap::<DefId, BTreeMap<(u32, usize), Vec<DefId>>>::new();
        let mut failed = BTreeMap::<DefId, ReplayFailure>::new();
        for &d in &self.x.owned[self.krate as usize] {
            let def = prog.def(d);
            // A body's own expansions belong to the parse of that body.
            if d.is_body_local() || def.parent == NO_DEF || matches!(def.kind, DefKind::Variant | DefKind::Field | DefKind::AnonConst
                | DefKind::OpaqueTy | DefKind::Closure) { continue; }
            let pf = &prog.files[def.file as usize];
            if self.x.files[def.file as usize].fragment {
                // Its file only has the call, at another position.
                failed.insert(def.parent, ReplayFailure::MissingInput);
                continue;
            }
            let Some(row) = innermost(pf, pf.ast.item(def.item).lo) else { continue };
            let parent = prog.def(def.parent);
            let inherited = parent.file == def.file && parent.kind != DefKind::Mod
                && innermost(pf, pf.ast.item(parent.item).lo) == Some(row);
            if !inherited { scopes.entry(def.parent).or_default().entry((def.file, row)).or_default().push(d); }
        }
        let mut all = BTreeMap::new();
        for (scope, regions) in scopes {
            let replay = match failed.remove(&scope) {
                Some(reason) => MacroReplay::Unverifiable { reason },
                None => self.replay(scope, &regions)?,
            };
            all.insert((self.path)(scope)?, replay);
        }
        for (scope, reason) in failed { all.insert((self.path)(scope)?, MacroReplay::Unverifiable { reason }); }
        Ok(all)
    }

    fn replay(&self, scope: DefId, regions: &BTreeMap<(u32, usize), Vec<DefId>>) -> Result<MacroReplay, Error> {
        let prog = self.x.prog;
        let mut chain = BTreeMap::<(u32, usize), Expansion>::new();
        for (&(file, row), made) in regions {
            let pf = &prog.files[file as usize];
            // Outermost first. Text only grows, so an outer region has the lower row.
            let mut nest = vec![row];
            loop {
                let (_, _, call) = pf.exp_map.get(nest[nest.len() - 1]).ok_or(Error::Corrupt("expansion"))?;
                match innermost(pf, call) {
                    Some(outer) if outer < nest[nest.len() - 1] => nest.push(outer),
                    Some(_) => return Err(Error::Corrupt("expansion")),
                    None => break,
                }
            }
            nest.reverse();
            let mut marks = Vec::new();
            let mut outer = None;
            for row in nest {
                let mut step = match self.expansion(scope, file, row, outer)? { Ok(step) => step, Err(reason) => return Ok(MacroReplay::Unverifiable { reason }) };
                marks.append(&mut step.hygiene);
                step.hygiene = marks.clone();
                let (lo, _, _) = pf.exp_map.get(row).ok_or(Error::Corrupt("expansion"))?;
                outer = Some((lo, step.output));
                chain.entry((file, row)).or_insert(step);
            }
            let step = chain.get_mut(&(file, row)).ok_or(Error::Corrupt("expansion"))?;
            for &d in made {
                let list = if prog.def(d).kind == DefKind::MacroRules { &mut step.generated_macros } else { &mut step.generated_items };
                list.push((self.path)(d)?);
            }
        }
        Ok(MacroReplay::Chain { expansions: chain.into_values().collect() })
    }

    /// One `macro_rules!` expansion with everything it depended on, or why that
    /// is not known. Other producers do not report what they read.
    fn expansion(&self, scope: DefId, file: u32, row: usize, outer: Option<(u32, Digest32)>) -> Result<Result<Expansion, ReplayFailure>, Error> {
        let (x, prog) = (self.x, self.x.prog);
        let pf = &*prog.files[file as usize];
        let (lo, hi, call) = pf.exp_map.get(row).ok_or(Error::Corrupt("expansion"))?;
        let Some((_, (_, _, at, edition))) = pf.rules_exp.floor(lo).filter(|(_, r)| r.0 == lo && r.1 == hi) else {
            return Ok(Err(ReplayFailure::UntrackedProducer));
        };
        let Some((name, end)) = macro_call(pf, call) else { return Ok(Err(ReplayFailure::UnknownHygiene)) };
        let here = prog.file_paths[file as usize].as_str();
        // The preload and the parse can both register one definition.
        let mut found = prog.macros.defs.get(&name).into_iter().flatten()
            .filter(|m| if at == u32::MAX { m.def_file != here } else { m.def_file == here && m.def_pos == at });
        let Some(rules) = found.next() else { return Ok(Err(ReplayFailure::UntrackedProducer)) };
        if found.any(|m| (&m.def_file, m.def_pos) != (&rules.def_file, rules.def_pos)) { return Ok(Err(ReplayFailure::UntrackedProducer)); }
        // A renamed import can give another macro this name.
        if rules.builtin != 0 || prog.macros.renames.contains(&name) { return Ok(Err(ReplayFailure::UntrackedProducer)); }
        let Some((definition, text)) = x.macro_source(&rules.def_file, rules.def_pos) else { return Ok(Err(ReplayFailure::UntrackedProducer)) };
        let (input, output) = (pf.bytes(call, end), pf.bytes(lo, hi));
        if [text, input, output].iter().any(|t| reads_input(t)) { return Ok(Err(ReplayFailure::MissingInput)); }
        let defining_crate = x.ids[prog.def(definition).krate as usize];
        let digest = Digest32(sha256(output));
        let origin = match outer {
            Some((base, output)) if call >= base => Origin::Expansion { output, ordinal: call - base },
            Some(_) => return Err(Error::Corrupt("expansion")),
            None => Origin::Source { krate: x.ids[self.krate as usize], file, start: call, end, revision: Digest32(x.files[file as usize].source) },
        };
        Ok(Ok(Expansion {
            kind: MacroKind::Rules, producer: Producer::Declarative, producer_fingerprint: Digest32(sha256(text)), name,
            definition: Some((self.path)(definition)?), defining_crate, edition,
            hygiene: vec![HygieneMark { expansion: digest, transparency: Transparency::SemiTransparent, dollar_crate: defining_crate }],
            textual_scope: (self.path)(scope)?, position: call, origins: vec![origin], input_fingerprint: Digest32(sha256(input)),
            env: BTreeMap::new(), cfg: BTreeMap::new(), output: digest, generated_items: Vec::new(), generated_macros: Vec::new(),
        }))
    }
}

impl Extractor<'_> {
    fn macro_source(&self, file: &str, at: u32) -> Option<(DefId, &[u8])> {
        let (&(path, _), &d) = self.macros.range(..=(file, at)).next_back()?;
        let def = self.prog.def(d);
        let pf = &self.prog.files[def.file as usize];
        let item = pf.ast.item(def.item);
        (path == file && at < item.hi).then(|| (d, pf.bytes(item.lo, item.hi)))
    }
}

/// The row of the innermost expansion whose text holds `pos`.
fn innermost(pf: &ParsedFile, pos: u32) -> Option<usize> {
    if pos < pf.src_len { return None; }
    pf.exp_map.floor(pos).filter(|(_, r)| pos < r.1).map(|(i, _)| i)
}

/// The macro's name and where its call ends. None unless a call starts at `at`.
fn macro_call(pf: &ParsedFile, at: u32) -> Option<(String, u32)> {
    let (mut low, mut high) = (0, pf.toks.len() as u32);
    while low < high {
        let middle = low + (high - low) / 2;
        if pf.tok(middle).lo < at { low = middle + 1; } else { high = middle; }
    }
    if pf.tok(low).lo != at { return None; }
    let mut name = None;
    let mut i = low;
    while pf.tok(i).kind != T::Not {
        match pf.tok(i).kind {
            T::Eof | T::OpenParen | T::OpenBracket | T::OpenBrace => return None,
            _ => name = Some(pf.tok_text(i).trim_start_matches("r#").to_owned()),
        }
        i += 1;
    }
    let mut depth = 0usize;
    loop {
        i += 1;
        let token = pf.tok(i);
        match token.kind {
            T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
            T::CloseParen | T::CloseBracket | T::CloseBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 { return Some((name?, token.hi)); }
            }
            _ if depth == 0 => return None,
            T::Eof => return None,
            _ => {}
        }
    }
}

/// Text that can depend on more than itself: a cfg, a variable or a file.
fn reads_input(text: &[u8]) -> bool {
    [&b"cfg"[..], b"env!", b"include"].iter().any(|word| text.windows(word.len()).any(|w| w == *word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{store::tests::Scratch, DirectoryStore, GraphFacts, MemoryStore, RecordedEnv, SealedStore, SegmentStore};
    use relax_front::cfg::CfgSet;
    use std::sync::{Arc, RwLock};

    /// Three crates, whose `const _` blocks each name an `S` of their own.
    fn load() -> (Program, Tcx) {
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        let mut deps = Vec::new();
        for (name, text) in [
            ("par_base", "pub trait Tr {} pub struct A; impl Tr for A {} const _: () = { pub struct S; impl S { pub fn f() {} } }; const _: () = { pub struct S; };"),
            ("par_mid", "pub use par_base::*; pub struct B; impl Tr for B {} impl B { pub fn g(&self) -> u32 { 1 } } impl B { pub fn f() {} }
                pub fn blocks() { { struct Local; } { struct Local; } } pub fn other() { struct Local; }"),
            ("par_user", "use par_mid::*; pub struct C; impl Tr for C {} const _: () = { struct S; }; const _: () = { struct S; }; pub fn h(_: A, y: B) -> u32 { y.g() }"),
        ] {
            let path = format!("{name}/lib.rs");
            p.sources = Arc::new(p.sources.overlay(&path, text.as_bytes().into()));
            let k = p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), std::mem::take(&mut deps)).unwrap();
            deps.push((p.crates[k as usize].name, k));
        }
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect_declarations(&p);
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        (p, t)
    }

    #[test]
    fn indexed_blocks_match_item_order_and_exclude_aliases() {
        let (mut p, _) = load();
        let check = |p: &Program| {
            let places = crate::stable::BlockPlaces::new(p);
            let anchors = Anchors::current(&crate::std_dir());
            let encode = DefPathId::batch(p, &anchors);
            let partial = DefPathId::batch_for(p, &anchors, 1);
            let logical = CrateLogicalId(Digest32::ZERO);
            for &d in p.item_defs.values() {
                assert_eq!(places.get(p, d), crate::stable::block_place(p, d), "{d:?}");
                let path = DefPathId::of(p, logical, d, &anchors);
                assert_eq!(encode(logical, d), path, "{d:?}");
                assert_eq!(partial(logical, d), path, "{d:?}");
            }
        };
        check(&p);
        let local = p.item_defs.values().copied().find(|&d| p.name(d) == "Local"
            && matches!(crate::stable::block_place(&p, d), (Some(_), 1))).unwrap();
        let file = p.def(local).file;
        p.item_defs.insert((file, 0), local);
        check(&p);
        let [a, b] = ["blocks", "other"].map(|name| p.item_defs.values().copied().find(|&d| p.name(d) == name).unwrap());
        p.defs[a.0 as usize].parent = b;
        p.defs[b.0 as usize].parent = a;
        let anchors = Anchors::current(&crate::std_dir());
        for count in [1, p.defs.len()] {
            let encode = DefPathId::batch_for(&p, &anchors, count);
            assert_eq!(encode(CrateLogicalId(Digest32::ZERO), a).unwrap_err(), "missing or cyclic definition owner");
        }
    }

    #[test]
    fn snapshot_preserves_open_bodies_and_rechecks_overlays() {
        isolated_test!(snapshot_preserves_open_bodies_and_rechecks_overlays);
        crate::parser::LAZY_AUTO.store(true, Ordering::Relaxed);
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        Arc::make_mut(&mut p.macros).s2_fmt = true;
        let path = "snapshot/lib.rs";
        let text = "pub fn first() -> u32 { let f = || 1; f() } pub fn second() -> u32 { let g = || 2; g() }";
        p.sources = Arc::new(p.sources.overlay(path, text.as_bytes().into()));
        p.load_crate("snapshot", path, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let mut t = Tcx::new();
        t.collect_declarations(&p);
        settle_declarations(&p, &t);
        let owners: Vec<_> = (0..p.defs.len() as u32).map(DefId).filter(|&d| p.fn_is_lazy(d)).collect();
        assert_eq!(owners.len(), 2);
        assert!(!p.body_defs_of(owners[0]).defs.is_empty());
        assert!(p.body_defs.get(owners[1]).is_none());
        let snapshot = WriteSnapshot::new(&p);
        let pf = &p.files[0];
        assert!(!pf.src.has_authored_sha256(pf.src_len));
        let recipe = snapshot.recipe(&p, &GraphFacts::default()).unwrap();
        assert_eq!(recipe, AppRecipe::of_program(&p, &GraphFacts::default()).unwrap());
        assert_eq!(pf.src.authored_sha256(pf.src_len, |_| panic!("already hashed")), sha256(text.as_bytes()));

        let seal = crate::cache::pool_pack::tests::seal(1);
        let fence = SourceFence { sequence: 3, seal: seal.source_seal };
        let store = || SealedStore::new(MemoryStore::new(Arc::new(RwLock::new(fence))), seal, fence);
        let (before, after) = (store(), store());
        let baseline = write_generation(&before, &p, &t, recipe.clone()).unwrap();
        assert!(!p.body_defs_of(owners[1]).defs.is_empty());
        assert_eq!(snapshot.write_generation(&after, &p, &t, recipe.clone()), Ok(baseline));
        assert_eq!(before.read_root().unwrap(), after.read_root().unwrap());

        let stale = WriteSnapshot::new(&p);
        assert_eq!(stale.recipe(&p, &GraphFacts::default()).unwrap(), recipe);
        assert!(matches!(stale.encode(&after, &p, &t, &recipe, false, || false), Err(Error::Stale)));
        let generation = stale.encode(&after, &p, &t, &recipe, false, || true).unwrap();
        let sources = p.sources.clone();
        p.sources = Arc::new(p.sources.overlay(path, b"pub fn changed() {}".as_slice().into()));
        assert_eq!(generation.publish(|| recipe.certify(&p)), Err(Error::Stale));
        assert_eq!(stale.write_generation(&after, &p, &t, recipe.clone()), Err(Error::Stale));
        assert_eq!(before.read_root().unwrap(), after.read_root().unwrap());
        p.sources = sources;
        let late = WriteSnapshot::new(&p);
        assert_eq!(late.recipe(&p, &GraphFacts::default()).unwrap(), recipe);
        crate::sip::note_late_input("snapshot", crate::sip::LATE_FILE, "snapshot/missing.txt", None);
        assert_eq!(late.write_generation(&after, &p, &t, recipe), Err(Error::Stale));
        assert_eq!(before.read_root().unwrap(), after.read_root().unwrap());
    }

    #[test]
    fn parallel_writing_matches_one_crate_at_a_time() {
        let (p, t) = load();
        settle_declarations(&p, &t);
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: p.crates.len() as u32 - 1, ..GraphFacts::default() }).unwrap();
        let snapshot = WriteSnapshot::new(&p);
        let x = Extractor::new(&p, &t, &recipe, &snapshot).unwrap();
        // A shared path's definitions are numbered in definition order.
        let anchors = Anchors::current(&crate::std_dir());
        let logical = crate_logical_ids(&p, &anchors).unwrap();
        let prims = (0..p.defs.len() as u32).map(DefId).filter(|&d| matches!(p.def(d).kind, DefKind::Prim(_)));
        let mut same = HashMap::<Vec<u8>, Vec<DefId>>::default();
        for d in prims.chain(x.owned.iter().flatten().copied()) {
            same.entry(DefPathId::of(&p, logical[p.def(d).krate as usize], d, &anchors).unwrap().bytes().to_vec()).or_default().push(d);
        }
        assert_eq!(x.paths.len(), same.values().map(Vec::len).sum::<usize>());
        assert_eq!(x.paths.values().collect::<BTreeSet<_>>().len(), x.paths.len());
        for (path, defs) in &same {
            for (i, d) in (0u32..).zip(defs) {
                let mut expected = path.clone();
                if defs.len() > 1 { expected.extend([10].into_iter().chain(4u64.to_le_bytes()).chain(i.to_le_bytes())); }
                assert_eq!(x.paths[d], DefPath::new(PathData::from_pool(DefBytes(expected.into())).unwrap()));
            }
        }
        // The batched, parallel write selects the same bytes as a serial one.
        let seal = crate::cache::pool_pack::tests::seal(1);
        let fence = SourceFence { sequence: 3, seal: seal.source_seal };
        let environments: Vec<_> = p.crates.iter().map(RecordedEnv::of).collect();
        let selections: Vec<u128> = p.crates.iter().map(|c| c.context.fingerprint()).collect();
        let failing = |k: usize| Error::Corrupt(["first", "second", "third"][k]);
        let serial = |fail: Option<usize>| {
            let store = MemoryStore::new(Arc::new(RwLock::new(fence)));
            let id = CodeDbRoot::publish_recorded(&mut &store, None, fence, seal, recipe.clone(), environments.clone(), selections.clone(), |crates| {
                let mut staged = Vec::new();
                for (k, c) in crates.iter().enumerate() {
                    staged.push(StagedCrate::of(k, c.id, if fail == Some(k) { Err(failing(k)) } else { x.segment(k as u32, c.id) }));
                    if staged[k].is_err() { break; }
                }
                staged
            });
            (id, store)
        };
        let scratch = Scratch::new("parallel-write");
        let store = SealedStore::new(DirectoryStore::new(&scratch.0, Arc::new(RwLock::new(fence))), seal, fence);
        let commit = write_generation(&store, &p, &t, recipe.clone()).unwrap();
        let (id, memory) = serial(None);
        assert_eq!(id, Ok(commit.root));
        assert_eq!(store.read_root().unwrap(), memory.read_root().unwrap());
        for &segment in &commit.segments { assert_eq!(store.read_segment(segment).unwrap(), memory.read_segment(segment).unwrap()); }
        // Where crates fail, the first in recipe order decides, the crates before it
        // are staged, and nothing is selected.
        for k in 0..recipe.crates.len() {
            let store = MemoryStore::new(Arc::new(RwLock::new(fence)));
            let id = CodeDbRoot::publish_recorded(&mut &store, None, fence, seal, recipe.clone(), environments.clone(), selections.clone(), |crates| {
                par_map(crates.len(), 1, |j| StagedCrate::of(j, crates[j].id, if j >= k { Err(failing(j)) } else { x.segment(j as u32, crates[j].id) }))
            });
            assert_eq!(id, serial(Some(k)).0);
            assert_eq!(id, Err(failing(k)));
            assert!(store.read_root().is_err());
            for (j, &segment) in commit.segments.iter().enumerate() { assert_eq!(store.read_segment(segment).is_ok(), j < k); }
        }
    }
}
