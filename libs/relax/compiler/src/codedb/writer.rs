//! One cold generation from a loaded Program and its collected Tcx. Extraction
//! only reads. Every fact is either stated or marked unstated, so that a reader
//! recollects it instead of learning that it does not exist.
#![forbid(unsafe_code)]

use super::{base::{BaseCrate, StdBase}, terms::{self, Encoder, UNSETTLED}, schema::StagedCrate, AppRecipe, AssociatedItem, Binding, BodyPlace,
    CodeDbRoot, CodeDbStore, Coherence, CrateIdentity, CrateMeta, Definition, DefPath, Error, Expansion, FileInstance,
    GenericHeader, HygieneMark, ImplHeader, InputsAhead, MacroKind, MacroReplay, Module, Namespace, Origin, PathData, Polarity, Producer,
    Publisher, Receiver, ReplayFailure, RootId, Segment, Signature, TermBytes, TraitRef, Transparency, Visibility};
use crate::cache::pool_identity::{CrateLogicalId, DefPathId};
use crate::cache::pool_runtime::crate_logical_ids;
use crate::cache::pool_symbols::DefBytes;
use crate::front::{file_manifest, FileRow};
use crate::lexer::T;
use relax_base::{dirs::Anchors, fxhash::{HashMap, HashSet}, sha256::sha256};
use relax_front::codedb_front as front;
use relax_front::def_collector::NodeId;
use relax_front::parser::ParsedFile;
use relax_front::program::{BindVis, DefId, DefKind, Program, NO_DEF};
use relax_pool_wire::{Digest32, SourceFence};
use relax_types::tcx::{ty_key, Tcx};
use relax_types::types::TyKind;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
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
        self.recipe_after(prog, facts, None)
    }

    fn recipe_after(&self, prog: &Program, facts: &super::GraphFacts, ahead: Option<&InputsAhead>) -> Result<AppRecipe, Error> {
        self.check_files(prog)?;
        AppRecipe::after(prog, facts, ahead)
    }

    /// The recipe of a program that `settle_app_declarations` settled with this `base`. The
    /// crates whose base does not match after all are settled here. Where one is given, the
    /// write takes the matching bases and stores the others.
    pub(crate) fn measure(&self, prog: &Program, tcx: &Tcx, facts: &super::GraphFacts, base: Option<StdBase>) -> Result<(AppRecipe, Option<StdBase>), Error> {
        let start = Instant::now();
        self.check_files(prog)?;
        let Some(mut base) = base else { return Ok((self.recipe(prog, facts)?, None)) };
        let reads = || super::LateLedger::of(prog, &super::LateLedger::node_reads()).reads;
        let ahead = base.ahead.take().filter(|a| a.is_of(&self.files));
        let recipe = || self.recipe_after(prog, facts, ahead.as_ref());
        let mut gap = base.keep_out(self.bodies.iter().map(|&d| prog.def(d).krate));
        let recipe = loop {
            let mut recipe = if gap.is_empty() { recipe() }
                else { made_beside(reads, || settle(prog, tcx, |k| gap.contains(&k)), &recipe) }?;
            gap = base.adopt(prog, &mut recipe)?;
            if gap.is_empty() { break recipe; }
        };
        if crate::preload::trace() {
            eprintln!("boot-trace: codedb: {} of {} crates have a base, measure {:.1} ms", base.hits(), prog.crates.len(), start.elapsed().as_secs_f64() * 1e3);
        }
        Ok((recipe, Some(base)))
    }

    fn write_generation(self, store: &dyn CodeDbStore, prog: &Program, tcx: &Tcx, recipe: AppRecipe) -> Result<CodeDbCommit, Error> {
        self.encode(store, prog, tcx, &recipe, false, None, || true)?.publish(|| recipe.certify(prog))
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
    snapshot.encode(&store, &u.prog, &u.tcx, &recipe, true, None, || true)?.publish(|| recipe.certify(&u.prog))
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
    /// The bases these rows make, for the next write.
    base: Option<(StdBase, Vec<BaseCrate>)>,
    start: Instant,
    extracted: Duration,
    staging: Duration,
    slowest: (Duration, usize),
}

impl WriteSnapshot {
    pub(crate) fn encode<'s>(&self, store: &'s dyn CodeDbStore, prog: &Program, tcx: &Tcx, recipe: &'s AppRecipe,
        embedded: bool, base: Option<&StdBase>, current: impl Fn() -> bool + Sync) -> Result<EncodedGeneration<'s>, Error> {
        let start = Instant::now();
        let anchors = Anchors::current(&crate::std_dir());
        let extractor = Extractor::new(prog, tcx, recipe, self, &anchors, base)?;
        let reused = |k: usize| base.and_then(|base| base.reused(k));
        let extracted = start.elapsed();
        let identity = store.identity();
        let previous = store.selected()?;
        let crates = &recipe.crates;
        let mut environments: Vec<_> = prog.crates.iter().map(super::RecordedEnv::of).collect();
        if embedded {
            for (env, c) in environments.iter_mut().zip(crates) {
                if let Some(env) = env { env.record_outputs(c, &anchors)?; }
            }
        }
        let selections = prog.crates.iter().map(|c| c.context.fingerprint()).collect();
        let slowest = relax_session::sync::Mutex::new((Duration::ZERO, 0));
        let begun = Instant::now();
        // Each crate's rows and encoding are its own. The largest crates start first, a run of
        // definitions at a time, and the worker that finishes a crate's last part encodes it.
        let parts: Vec<_> = (0..crates.len()).map(|k| CrateParts::new(extractor.parts(k, RUN))).collect();
        // A base already states its crate.
        let mut tasks: Vec<(usize, usize)> = parts.iter().enumerate().filter(|&(k, _)| reused(k).is_none()).flat_map(|(k, c)| (0..c.steps.len()).map(move |i| (k, i))).collect();
        tasks.sort_by_key(|&(k, _)| std::cmp::Reverse(extractor.weight(k)));
        let done = par_map(tasks.len(), 1, |t| {
            let (k, i) = tasks[t];
            let one = Instant::now();
            let part = if current() { extractor.part(k as u32, &parts[k].steps[i]) } else { Err(Error::Stale) };
            let staged = parts[k].finish(i, part).map(|parts| (k, StagedCrate::of(k, crates[k].id, extractor.merge(k, crates[k].id, parts))));
            let took = one.elapsed();
            let mut slowest = slowest.lock().unwrap();
            if took > slowest.0 { *slowest = (took, k); }
            staged
        });
        if !current() { return Err(Error::Stale); }
        let mut done: Vec<_> = done.into_iter().flatten().collect();
        done.extend((0..crates.len()).filter_map(|k| reused(k).map(|c| (k, Ok(StagedCrate::stored(c.segment, c.rows.clone()))))));
        let rows: Vec<_> = crate::lint::in_index_order(crates.len(), done).collect();
        // A build that takes a base never states its crate again, so it would not meet the
        // crate's errors either. Every declaration is stated by now, and its error is known.
        let base = base.filter(|_| !tcx.has_errors()).map(|base| Ok::<_, Error>((base.clone(), base.made(recipe, &rows, |k| extractor.twins(k))?))).transpose()?;
        let slowest = *slowest.lock().unwrap();
        Ok(EncodedGeneration { store, identity, previous, recipe, environments, selections, rows, base, start, extracted, staging: begun.elapsed(), slowest })
    }
}

impl EncodedGeneration<'_> {
    /// Keep the certification's guard through the atomic compare and switch.
    pub(crate) fn publish<G>(self, certify: impl Fn() -> Result<G, Error>) -> Result<CodeDbCommit, Error> {
        let Self { store, identity: (seal, fence), previous, recipe, environments, selections, rows, base, start, extracted, staging, slowest } = self;
        let mut txn = Transaction { store, certify: &certify, segments: Vec::new(), root_len: 0, times: Times::default() };
        let root = CodeDbRoot::publish_recorded(&mut txn, previous, fence, seal, recipe.clone(), environments, selections, |_| rows)?;
        // The generation stands without it. The next app only writes cold again.
        if let Some(Err(e)) = base.map(|(store, base)| store.save(&base)) {
            if crate::preload::trace() { eprintln!("boot-trace: codedb: bases not stored: {e:?}"); }
        }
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
        self.store.stage(segment, bytes)
    }

    fn stage_batch(&mut self, segments: &[(Segment, Vec<u8>)]) -> Result<(), Error> {
        let start = Instant::now();
        self.store.stage_batch(segments)?;
        self.times.stage = start.elapsed();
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
        self.segments.clone_from(&root.directory);
        self.times.select = start.elapsed();
        Ok(())
    }
}

/// The most workers a CodeDB pass takes. Its items share the front's tables, and the largest
/// crate's last part bounds a write however many there are. `settle` takes every core.
const WORKERS: usize = 16;

/// The definitions or impls one worker states at a time. A crate with more of them is split.
const RUN: usize = 1024;

/// `f` over `0..n` on up to [`WORKERS`] workers, this thread one of them. Each worker
/// claims the next `chunk` indices, so uneven items balance and each worker reads a
/// contiguous run. Results come back in index order.
pub(super) fn par_map<R: Send>(n: usize, chunk: usize, f: impl Fn(usize) -> R + Sync) -> Vec<R> { par_map_on(WORKERS, n, chunk, f) }

fn par_map_on<R: Send>(workers: usize, n: usize, chunk: usize, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
    let chunk = chunk.max(1);
    let parts = n.div_ceil(chunk);
    let width = (makepad_cpu_budget::cores() as usize).min(workers).min(parts);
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
pub fn settle_declarations(prog: &Program, tcx: &Tcx) { settle(prog, tcx, |_| true); }

/// `settle_declarations` for a write that can take crates from their bases, which are read here.
/// It leaves those crates out.
pub(crate) fn settle_app_declarations(prog: &Program, tcx: &Tcx, mut base: Option<StdBase>) -> Option<StdBase> {
    if let Some(base) = &mut base { base.find(prog, tcx); }
    settle(prog, tcx, |k| stated(base.as_ref(), k));
    base
}

/// `settle_app_declarations` beside a check of `app`, whose crates are left to `settle_crates`.
/// Also reads ahead what the recipe takes from the sources alone.
pub(crate) fn settle_dependency_declarations(prog: &Program, tcx: &Tcx, mut base: Option<StdBase>, app: &[u32]) -> Option<StdBase> {
    let Some(base_ref) = &mut base else {
        settle(prog, tcx, |k| !app.contains(&k));
        return None;
    };
    base_ref.find(prog, tcx);
    let ahead = crate::pool::scope(|scope| {
        let ahead = scope.spawn(|| InputsAhead::read(prog));
        settle(prog, tcx, |k| !app.contains(&k) && stated(Some(base_ref), k));
        ahead.join().unwrap_or_else(|e| std::panic::resume_unwind(e))
    });
    base_ref.ahead = Some(ahead);
    base
}

/// Settle what `settle_dependency_declarations` left: the crates `app`.
pub(crate) fn settle_crates(prog: &Program, tcx: &Tcx, base: Option<&StdBase>, app: &[u32]) {
    settle(prog, tcx, |k| app.contains(&k) && stated(base, k));
}

/// Whether the write states crate `k` itself.
fn stated(base: Option<&StdBase>, k: u32) -> bool { base.is_none_or(|base| base.reused(k as usize).is_none()) }

/// What `make` answers once `settle` is done. Both run at the same time, and `make` runs
/// again if `settle` read an input the first answer may lack.
fn made_beside<R: PartialEq, T>(reads: impl Fn() -> R, settle: impl FnOnce() + Send, make: impl Fn() -> T) -> T {
    let before = reads();
    let made = crate::pool::scope(|scope| {
        let settling = scope.spawn(settle);
        let made = make();
        settling.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
        made
    });
    if reads() == before { made } else { make() }
}

/// Settle the declarations of the crates `own` names.
fn settle(prog: &Program, tcx: &Tcx, own: impl Fn(u32) -> bool) {
    let start = Instant::now();
    let own: Vec<bool> = (0..prog.crates.len() as u32).map(own).collect();
    let defs: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|&d| own.get(prog.def(d).krate as usize) == Some(&true)).collect();
    let workers = makepad_cpu_budget::cores() as usize;
    par_map_on(workers, defs.len(), 32, |i| {
        let d = defs[i];
        // Every impl and trait gets its own query. Only signature
        // encoding needs to combine those clauses with a method's.
        match declared(prog, d) {
            Declared::Callable => { tcx.fn_sig(prog, d); tcx.own_clauses_of(prog, d); }
            Declared::Typed => {
                let _ = tcx.type_of(prog, d);
                if prog.def(d).kind == DefKind::AssocTy && !prog.impl_trait_in_trait_data.contains_key(&d) { tcx.own_clauses_of(prog, d); }
            }
            Declared::Alias => { let _ = tcx.type_of(prog, d); tcx.own_clauses_of(prog, d); tcx.generic_indices_of(prog, d); }
            Declared::Generic => { tcx.own_clauses_of(prog, d); tcx.generic_indices_of(prog, d); }
            Declared::Plain | Declared::Unstated => {}
        }
        if has_defaults(prog.def(d).kind) { tcx.settle_param_defaults(prog, d); }
    });
    if crate::preload::trace() {
        eprintln!("boot-trace: codedb: settle {} declarations on {} workers {:.1} ms", defs.len(), workers,
            start.elapsed().as_secs_f64() * 1e3);
    }
}

enum Declared { Callable, Typed, Alias, Generic, Plain, Unstated }

/// What a definition declares, or that only a later phase knows it.
fn declared(prog: &Program, d: DefId) -> Declared {
    let def = prog.def(d);
    match def.kind {
        DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn => Declared::Callable,
        DefKind::AnonConst if !settles_const(prog, d) => Declared::Unstated,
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

/// The items whose generic parameters can have defaults.
fn has_defaults(kind: DefKind) -> bool { matches!(kind, DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Trait | DefKind::TypeAlias) }

/// Whether collecting and settling the declarations gives an anonymous constant its type.
/// The type comes from whatever lowers the constant's holder. For one in a body, a pattern,
/// a field default or an associated type's bounds, that is a check or a use elsewhere in the
/// program, at any time or never. Those are always unstated: a reader lowers the holder.
/// This must name exactly the positions that `Tcx::collect_declarations` and `settle` lower.
fn settles_const(prog: &Program, d: DefId) -> bool {
    use crate::ast::{ItemKind, List, FieldDef, SelfParam};
    if d.is_body_local() { return false; }
    let Some((file, NodeId::AnonConst(e))) = prog.def_node(d) else { return false };
    let owner = prog.def(d).parent;
    if owner == NO_DEF { return false; }
    let def = prog.def(owner);
    if def.file != file { return false; }
    let ast = &prog.files[file as usize].ast;
    let find = FindConst { ast, e };
    match def.kind {
        // Its only constant of its own is the discriminant.
        DefKind::Variant => return true,
        DefKind::Field => {
            let Some((_, NodeId::Field(row))) = prog.def_node(owner) else { return false };
            return ast.list(List::<FieldDef>::new(row, 1)).first().is_some_and(|f| find.ty(f.ty));
        }
        DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn | DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::TypeAlias
            | DefKind::AssocTy | DefKind::Trait | DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Impl => {}
        _ => return false,
    }
    let item = ast.item(def.item);
    let declares = match item.kind {
        ItemKind::Fn(sig, ..) => {
            let sig = ast.fn_sig(sig);
            matches!(sig.self_param.get(), Some(SelfParam::Typed(_, ty)) if find.ty(ty))
                || ast.list(sig.params).iter().any(|p| find.ty(p.ty)) || sig.ret.get().is_some_and(|t| find.ty(t))
        }
        ItemKind::Const(ty, _) => ty.get().is_some_and(|t| find.ty(t)),
        ItemKind::Static(_, ty, _) => find.ty(ty),
        ItemKind::TypeAlias(row) => match ast.row(row).ty.get() {
            Some(ty) => find.ty(ty),
            // An associated type a trait leaves open is unstated itself.
            None => return false,
        },
        ItemKind::Trait(row) => find.bounds(ast.row(row).supers),
        ItemKind::Impl(row) => {
            let imp = ast.row(row);
            imp.trait_.get().is_some_and(|p| find.path(&p)) || find.ty(imp.self_ty)
        }
        _ => false,
    };
    declares || ast.kind_generics(&item.kind).is_some_and(|g| find.generics(g, has_defaults(def.kind)))
}

/// Whether some syntax holds one anonymous constant, not counting those nested in another.
/// Binders (`for<..>`) hold lifetimes only, and a relaxed bound (`?Sized`) is not lowered.
#[derive(Clone, Copy)]
struct FindConst<'a> { ast: &'a crate::ast::Ast, e: crate::ast::ExprId }

impl FindConst<'_> {
    fn ty(self, t: crate::ast::TyId) -> bool {
        use crate::ast::Ty;
        let ast = self.ast;
        match *ast.ty(t) {
            Ty::Array(item, len) => len == self.e || self.ty(item),
            Ty::Path(p) => self.path(&p),
            Ty::Ref(_, _, t) | Ty::Ptr(_, t) | Ty::Slice(t) | Ty::Paren(t) => self.ty(t),
            Ty::Tuple(ts) => ast.list(ts).iter().any(|&t| self.ty(t)),
            Ty::Fn(f) => { let f = ast.fn_ptr(f); ast.list(f.params).iter().any(|&t| self.ty(t)) || f.ret.get().is_some_and(|t| self.ty(t)) }
            Ty::ImplTrait(bounds) | Ty::DynTrait(bounds, _) => self.bounds(bounds),
            Ty::Never | Ty::Infer | Ty::ImplicitSelf | Ty::CVarArgs | Ty::Mac(_) => false,
        }
    }

    fn path(self, p: &crate::ast::Path) -> bool {
        self.ast.qself(p).is_some_and(|q| self.ty(q.ty) || q.trait_path.get().is_some_and(|p| self.path(&p)))
            || self.ast.segs(p.segs).iter().any(|&s| self.args(self.ast.seg_args(s)))
    }

    fn args(self, args: crate::ast::GenericArgsId) -> bool {
        use crate::ast::{GenericArgKind, GenericArgsKind};
        let ast = self.ast;
        match ast.gargs_kind(args) {
            Some(GenericArgsKind::Angle(args)) => ast.list(args).iter().any(|a| match a.kind() {
                GenericArgKind::Lifetime(_) => false,
                GenericArgKind::Type(t) => self.ty(t),
                GenericArgKind::Const(e) => e == self.e,
                GenericArgKind::Binding(row) => { let b = ast.row(row); self.args(b.args) || self.ty(b.ty) }
                GenericArgKind::Constraint(row) => { let c = ast.row(row); self.args(c.args) || self.bounds(c.bounds) }
            }),
            Some(GenericArgsKind::Paren(row)) => {
                let row = ast.row(row);
                ast.list(row.inputs).iter().any(|&t| self.ty(t)) || row.ret.get().is_some_and(|t| self.ty(t))
            }
            None => false,
        }
    }

    fn bounds(self, bounds: crate::ast::List<crate::ast::Bound>) -> bool {
        self.ast.list(bounds).iter().any(|b| matches!(b, crate::ast::Bound::Trait { maybe: false, path, .. } if self.path(path)))
    }

    fn generics(self, g: &crate::ast::Generics, defaults: bool) -> bool {
        use crate::ast::{GenericParamKind, WherePred};
        self.ast.list(g.params).iter().any(|p| match p.kind {
            GenericParamKind::Lifetime(_) => false,
            GenericParamKind::Type(bounds, default) => self.bounds(bounds) || defaults && default.get().is_some_and(|t| self.ty(t)),
            GenericParamKind::Const(ty, default) => self.ty(ty) || defaults && default.get() == Some(self.e),
        }) || self.ast.list(g.where_).iter().any(|w| matches!(*w, WherePred::Bound { ty, bounds, .. } if self.ty(ty) || self.bounds(bounds)))
    }
}

/// Each definition's path. Those of a crate that a base states are made as rows name them.
struct Paths<'a> {
    skeleton: Vec<OnceLock<DefPath>>,
    bodies: HashMap<DefId, DefPath>,
    twins: BTreeMap<u32, u32>,
    /// None for a crate stated here, whose paths are all made at the start.
    encode: Box<dyn Fn(DefId) -> Option<Result<DefPathId, String>> + Sync + 'a>,
}

impl Paths<'_> {
    fn get(&self, d: DefId) -> Result<&DefPath, Error> {
        if d.is_body_local() { return self.bodies.get(&d).ok_or(UNSETTLED); }
        let cell = self.skeleton.get(d.0 as usize).ok_or(UNSETTLED)?;
        if let Some(path) = cell.get() { return Ok(path); }
        let id = (self.encode)(d).ok_or(UNSETTLED)?.map_err(|_| Error::Corrupt("definition path"))?;
        let path = placed(&id, self.twins.get(&d.0).copied())?;
        Ok(cell.get_or_init(|| path))
    }
}

/// What a crate's macro calls can name: the macros and renamed imports of the crate
/// and its dependencies. No other crate of the program counts, whatever its name.
struct MacroView<'a> {
    crates: BTreeSet<u32>,
    names: BTreeSet<&'a str>,
    /// None if some crate has no module tree, so that its renames are unknown.
    trees: Option<Vec<&'a relax_front::macros::CrateMods>>,
}

impl<'a> MacroView<'a> {
    fn of(prog: &'a Program, krate: u32) -> Self {
        let mut crates = BTreeSet::from([krate]);
        let mut todo = vec![krate];
        while let Some(k) = todo.pop() {
            for &(_, d) in &prog.crates[k as usize].deps { if crates.insert(d) { todo.push(d); } }
        }
        let name = |k: u32| prog.syms.str(prog.crates[k as usize].name);
        // A binary takes its library's name. The library's tree moves aside.
        let trees = crates.iter().map(|&k| [name(k).to_owned(), format!("{}\u{1}lib", name(k))].iter()
            .filter_map(|key| prog.macros.crates.get(key)).find(|tree| tree.src == prog.crates[k as usize].root_path()).map(|tree| &**tree)).collect();
        Self { names: crates.iter().map(|&k| name(k)).collect(), crates, trees }
    }

    fn renamed(&self, name: &str) -> bool { self.trees.as_ref().is_none_or(|t| t.iter().any(|tree| tree.renames.contains(name))) }
}

struct Extractor<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    ids: Vec<CrateIdentity>,
    files: Vec<FileRow>,
    anchors: &'a Anchors,
    paths: Paths<'a>,
    /// Each crate's definitions in number order, opened bodies last.
    owned: Vec<Vec<DefId>>,
    /// Each crate's impls with their place in the eager candidate order.
    impls: Vec<Vec<(u64, DefId)>>,
    /// Modules that wait for a file the selection left out.
    incomplete: BTreeSet<u32>,
    /// `macro_rules!` items by file and start. Crates can share a file.
    macros: BTreeSet<(&'a str, u32, DefId)>,
    /// The crates each file belongs to, skipped files too.
    homes: HashMap<&'a str, Vec<u32>>,
}

impl<'a> Extractor<'a> {
    fn new(prog: &'a Program, tcx: &'a Tcx, recipe: &AppRecipe, snapshot: &WriteSnapshot, anchors: &'a Anchors,
        base: Option<&StdBase>) -> Result<Self, Error> {
        // An edited file has two versions, and one generation states only one.
        snapshot.check_files(prog)?;
        if prog.codedb_generation().is_some() || tcx.candidate_universe().is_some() { return Err(Error::Incompatible); }
        if !prog.errors.is_empty() || !tcx.errors.is_empty() { return Err(Error::Corrupt("program errors")); }
        let logical = crate_logical_ids(prog, anchors).map_err(|_| Error::DuplicateKey)?;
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
        // Nothing states the crates with a base here.
        let based: Vec<_> = (0..prog.crates.len()).map(|k| base.and_then(|base| base.reused(k))).collect();
        let mut owned = vec![Vec::new(); prog.crates.len()];
        let mut prims = Vec::new();
        for d in (0..prog.defs.len()).map(|i| DefId(i as u32)).chain(snapshot.bodies.iter().copied()) {
            let def = prog.def(d);
            if matches!(def.kind, DefKind::Prim(_)) { prims.push(d); continue; }
            let own = owned.get_mut(def.krate as usize).ok_or(Error::Corrupt("definition crate"))?;
            if based[def.krate as usize].is_none() { own.push(d); }
        }
        // Skeleton IDs are dense. Only open bodies have sparse IDs.
        let skeleton: Vec<_> = (0..prog.defs.len()).map(|_| OnceLock::new()).collect();
        let mut bodies = HashMap::with_capacity_and_hasher(snapshot.bodies.len(), Default::default());
        let defs = prims.into_iter().chain(owned.iter().flatten().copied()).collect();
        let mut twins = paths_with_twins(prog, &logical, anchors, defs, |d, path| {
            if d.is_body_local() { bodies.insert(d, path); } else { let _ = skeleton[d.0 as usize].set(path); }
        })?;
        twins.extend(based.iter().flatten().flat_map(|c| &c.twins));
        let based: Vec<bool> = based.iter().map(Option::is_some).collect();
        let encode = DefPathId::batch_for(prog, anchors, 0);
        let paths = Paths { skeleton, bodies, twins, encode: Box::new(move |d| {
            let k = prog.def(d).krate as usize;
            based[k].then(|| encode(logical[k], d))
        }) };
        let macros = prog.defs.iter().enumerate().filter(|(_, d)| d.kind == DefKind::MacroRules).map(|(i, d)| {
            let item = prog.files[d.file as usize].ast.item(d.item);
            (prog.file_paths[d.file as usize].as_str(), item.lo, DefId(i as u32))
        }).collect();
        let mut homes = HashMap::<&str, Vec<u32>>::default();
        let skipped = prog.skipped_files.iter().map(|(&m, (path, ..))| (path, prog.mods[m as usize].krate));
        for (path, krate) in prog.file_paths.iter().zip(prog.file_crate.iter().copied()).chain(skipped) { homes.entry(path.as_str()).or_default().push(krate); }
        Ok(Self { prog, tcx, ids: recipe.crates.iter().map(|c| c.id).collect(), files, anchors, paths,
            impls: impl_order(prog, tcx)?, owned, incomplete: incomplete_modules(prog), macros, homes })
    }

    fn path(&self, d: DefId) -> Result<&DefPath, Error> { self.paths.get(d) }

    /// The places of crate `k`'s definitions that share a path.
    fn twins(&self, k: u32) -> BTreeMap<u32, u32> {
        self.paths.twins.iter().filter(|&(&d, _)| self.prog.defs[d as usize].krate == k).map(|(&d, &place)| (d, place)).collect()
    }

    /// The rows a crate states, for the order its workers start in.
    fn weight(&self, k: usize) -> usize { self.owned[k].len() + self.impls[k].len() }

    /// Crate `k`'s steps, dealt out to parts of at most `run` definitions or impls. The first
    /// error in step order is the crate's, whichever part finishes first.
    fn parts(&self, k: usize, run: usize) -> Vec<Vec<Step>> {
        let ranges = |n: usize| (0..n).step_by(run).map(move |lo| lo..n.min(lo.saturating_add(run)));
        let mut steps = vec![Step::Names];
        steps.extend(ranges(self.owned[k].len()).map(Step::Definitions));
        steps.extend(ranges(self.impls[k].len()).map(Step::Impls));
        steps.extend([Step::Expansions, Step::Replay]);
        if self.weight(k) <= run { vec![steps] } else { steps.into_iter().map(|s| vec![s]).collect() }
    }

    /// The whole segment on this thread, which every split must match.
    #[cfg(test)]
    fn segment(&self, k: u32, id: CrateIdentity) -> Result<CrateMeta, Error> {
        self.merge(k as usize, id, self.parts(k as usize, usize::MAX).iter().map(|steps| self.part(k, steps)).collect())
    }

    fn part(&self, k: u32, steps: &[Step]) -> Result<Part, Error> {
        let references = RefCell::new(HashSet::default());
        let path = |d: DefId| {
            let path = self.path(d)?;
            let def = self.prog.def(d);
            if def.krate != k || matches!(def.kind, DefKind::Prim(_)) { references.borrow_mut().insert(d); }
            Ok(path.clone())
        };
        let mut row = Rows { x: self, krate: k, path: &path, terms: Encoder { tys: &self.tcx.tys, path: &path },
            headers: BTreeMap::new(), variants: BTreeMap::new(), unstated: BTreeSet::new() };
        let mut part = Part::default();
        for step in steps {
            match step {
                Step::Names => { part.files = row.files()?; part.modules = row.modules()?; }
                Step::Definitions(run) => part.definitions = self.owned[k as usize][run.clone()].iter()
                    .map(|&d| Ok((d.0, row.definition(d)?))).collect::<Result<_, Error>>()?,
                Step::Impls(run) => part.impls = self.impls[k as usize][run.clone()].iter()
                    .map(|&(at, d)| Ok((at, row.impl_header(d)?))).collect::<Result<_, Error>>()?,
                Step::Expansions => part.expansions = row.expansions()?,
                Step::Replay => for (f, file) in self.prog.files.iter().enumerate().filter(|(f, _)| self.prog.file_crate[*f] == k) {
                    if let Some(proof) = super::macro_replay::output(file)? { part.replay.insert(f as u32, proof); }
                },
            }
        }
        (part.headers, part.variants, part.unstated) = (row.headers, row.variants, row.unstated);
        part.references = references.into_inner();
        Ok(part)
    }

    /// One segment from its parts, in step order. Their rows are disjoint, and parts that name
    /// the same foreign definition agree on its number.
    fn merge(&self, k: usize, id: CrateIdentity, parts: Vec<Result<Part, Error>>) -> Result<CrateMeta, Error> {
        fn join<K: Ord, V>(parts: &mut [Part], field: impl Fn(&mut Part) -> &mut BTreeMap<K, V>) -> BTreeMap<K, V> {
            if let [only] = parts { return std::mem::take(field(only)); }
            parts.iter_mut().flat_map(|p| std::mem::take(field(p))).collect()
        }
        let mut parts = parts.into_iter().collect::<Result<Vec<_>, _>>()?;
        let parts = parts.as_mut_slice();
        // Each foreign definition can occur many times in a signature or in
        // different runs. Order its full path just once, for the wire map.
        let foreign: HashSet<_> = parts.iter_mut().flat_map(|p| std::mem::take(&mut p.references)).collect();
        let references = foreign.into_iter().map(|d| Ok((self.path(d)?.clone(), d.0))).collect::<Result<_, Error>>()?;
        let info = &self.prog.crates[k];
        Ok(CrateMeta { id, crate_name: info.crate_name(self.prog).into_owned(), recursion_limit: info.recursion_limit as u64,
            files: join(parts, |p| &mut p.files), modules: join(parts, |p| &mut p.modules),
            definitions: parts.iter_mut().flat_map(|p| std::mem::take(&mut p.definitions)).collect(),
            impls: parts.iter_mut().flat_map(|p| std::mem::take(&mut p.impls)).collect(),
            expansions: join(parts, |p| &mut p.expansions), replay: join(parts, |p| &mut p.replay),
            headers: join(parts, |p| &mut p.headers), variants: join(parts, |p| &mut p.variants),
            unstated: parts.iter_mut().flat_map(|p| std::mem::take(&mut p.unstated)).collect(),
            references,
            slots: BTreeMap::new(), provenance: BTreeMap::new(), dependents: BTreeMap::new() })
    }
}

/// What one part of a segment states. The ranges index the crate's `owned` and `impls`.
enum Step { Names, Definitions(Range<usize>), Impls(Range<usize>), Expansions, Replay }

/// The rows of some steps of one crate.
#[derive(Default)]
struct Part {
    files: BTreeMap<u32, FileInstance>,
    modules: BTreeMap<u32, Module>,
    definitions: Vec<(u32, Definition)>,
    impls: Vec<(u64, ImplHeader)>,
    expansions: BTreeMap<DefPath, MacroReplay>,
    replay: BTreeMap<u32, Digest32>,
    headers: BTreeMap<u32, GenericHeader>,
    variants: BTreeMap<u32, Vec<(u32, bool)>>,
    unstated: BTreeSet<u32>,
    references: HashSet<DefId>,
}

/// A crate's parts while workers state them.
struct CrateParts {
    steps: Vec<Vec<Step>>,
    done: relax_session::sync::Mutex<Vec<(usize, Result<Part, Error>)>>,
}

impl CrateParts {
    fn new(steps: Vec<Vec<Step>>) -> Self { Self { steps, done: relax_session::sync::Mutex::new(Vec::new()) } }

    /// Every part in step order, for the worker that brings the last one.
    fn finish(&self, i: usize, part: Result<Part, Error>) -> Option<Vec<Result<Part, Error>>> {
        let mut done = self.done.lock().unwrap();
        done.push((i, part));
        if done.len() < self.steps.len() { return None; }
        let mut all = std::mem::take(&mut *done);
        drop(done);
        all.sort_unstable_by_key(|&(i, _)| i);
        Some(all.into_iter().map(|(_, part)| part).collect())
    }
}

/// The pool's paths. Items of sibling blocks can share one. Each of those then
/// carries its place among them, in definition order.
pub(super) fn paths_of(prog: &Program, logical: &[CrateLogicalId], anchors: &Anchors, defs: Vec<DefId>) -> Result<HashMap<DefId, DefPath>, Error> {
    let mut paths = HashMap::with_capacity_and_hasher(defs.len(), Default::default());
    paths_with_twins(prog, logical, anchors, defs, |d, path| { paths.insert(d, path); })?;
    Ok(paths)
}

fn placed(id: &DefPathId, place: Option<u32>) -> Result<DefPath, Error> {
    let bytes = if let Some(place) = place {
        let mut path = id.bytes().to_vec();
        path.push(10);
        path.extend_from_slice(&4u64.to_le_bytes());
        path.extend_from_slice(&place.to_le_bytes());
        path.into()
    } else { id.shared_bytes() };
    Ok(DefPath::new(PathData::from_pool(DefBytes(bytes))?))
}

/// Also the place of each of the skeleton's definitions that has one.
fn paths_with_twins(prog: &Program, logical: &[CrateLogicalId], anchors: &Anchors, defs: Vec<DefId>, mut put: impl FnMut(DefId, DefPath))
    -> Result<BTreeMap<u32, u32>, Error> {
    let start = Instant::now();
    // Let each worker build the block index of the files it reaches, even on a full write.
    let encode = DefPathId::batch_for(prog, anchors, 0);
    let ids = par_map(defs.len(), 64, |k| {
        let d = defs[k];
        encode(logical[prog.def(d).krate as usize], d).map_err(|_| Error::Corrupt("definition path"))
    }).into_iter().collect::<Result<Vec<_>, Error>>()?;
    drop(encode);
    crate::jit::jit_obs().inc_codedb_defs_hashed(ids.len() as u64);
    if crate::preload::trace() {
        eprintln!("boot-trace: codedb: paths {} definitions, block index and path ids {:.1} ms",
            defs.len(), start.elapsed().as_secs_f64() * 1e3);
    }
    // A path starts with its crate's logical id. Count twins independently
    // per crate, keeping definition order within each group.
    let mut groups = vec![Vec::new(); logical.len()];
    for (i, &d) in defs.iter().enumerate() { groups[prog.def(d).krate as usize].push(i); }
    groups.sort_unstable_by_key(|g| std::cmp::Reverse(g.len()));
    let repeated = par_map(groups.len(), 1, |g| {
        let group = &groups[g];
        let mut seen = HashMap::with_capacity_and_hasher(group.len(), Default::default());
        let mut repeated = Vec::new();
        for &i in group {
            let (first, count) = seen.entry(ids[i].bytes()).or_insert((i, 0u32));
            if *first != i {
                if *count == 0 { repeated.push((*first, 0)); }
                *count += 1;
                repeated.push((i, *count));
            }
        }
        repeated
    });
    let mut places = vec![None; ids.len()];
    for (i, place) in repeated.into_iter().flatten() { places[i] = Some(place); }
    let paths = par_map(defs.len(), 256, |k| placed(&ids[k], places[k]));
    for (&d, path) in defs.iter().zip(paths) { put(d, path?); }
    Ok(defs.iter().zip(places).filter(|(d, _)| !d.is_body_local()).filter_map(|(d, place)| Some((d.0, place?))).collect())
}

/// Each list's own impl numbers, sorted and dealt out in list order. Lists are
/// disjoint, so every impl has one number and each list sorts as it was.
pub(super) fn impl_order(prog: &Program, tcx: &Tcx) -> Result<Vec<Vec<(u64, DefId)>>, Error> {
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
        let stated = if body.is_some() { false } else {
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
        let view = MacroView::of(prog, self.krate);
        let mut all = BTreeMap::new();
        for (scope, regions) in scopes {
            let replay = match failed.remove(&scope) {
                Some(reason) => MacroReplay::Unverifiable { reason },
                None => self.replay(&view, scope, &regions)?,
            };
            all.insert((self.path)(scope)?, replay);
        }
        for (scope, reason) in failed { all.insert((self.path)(scope)?, MacroReplay::Unverifiable { reason }); }
        Ok(all)
    }

    fn replay(&self, view: &MacroView, scope: DefId, regions: &BTreeMap<(u32, usize), Vec<DefId>>) -> Result<MacroReplay, Error> {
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
                let mut step = match self.expansion(view, scope, file, row, outer)? { Ok(step) => step, Err(reason) => return Ok(MacroReplay::Unverifiable { reason }) };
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
    fn expansion(&self, view: &MacroView, scope: DefId, file: u32, row: usize, outer: Option<(u32, Digest32)>) -> Result<Result<Expansion, ReplayFailure>, Error> {
        let (x, prog) = (self.x, self.x.prog);
        let pf = &*prog.files[file as usize];
        let (lo, hi, call) = pf.exp_map.get(row).ok_or(Error::Corrupt("expansion"))?;
        let Some((_, (_, _, at, edition))) = pf.rules_exp.floor(lo).filter(|(_, r)| r.0 == lo && r.1 == hi) else {
            return Ok(Err(ReplayFailure::UntrackedProducer));
        };
        let Some((name, end)) = macro_call(pf, call) else { return Ok(Err(ReplayFailure::UnknownHygiene)) };
        let here = prog.file_paths[file as usize].as_str();
        // The preload and the parse can both register one definition.
        let mut found = prog.macros.defs.get(&name).into_iter().flatten().filter(|m| x.sees(view, m))
            .filter(|m| if at == u32::MAX { m.def_file != here } else { m.def_file == here && m.def_pos == at });
        let Some(rules) = found.next() else { return Ok(Err(ReplayFailure::UntrackedProducer)) };
        if found.any(|m| (&m.def_file, m.def_pos) != (&rules.def_file, rules.def_pos)) { return Ok(Err(ReplayFailure::UntrackedProducer)); }
        // A renamed import can give another macro this name.
        if rules.builtin != 0 || view.renamed(&name) { return Ok(Err(ReplayFailure::UntrackedProducer)); }
        let Some((definition, text)) = x.macro_source(view, &rules.def_file, rules.def_pos) else { return Ok(Err(ReplayFailure::UntrackedProducer)) };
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
    /// The table knows a macro's crate by name only. Its file tells namesakes apart.
    fn sees(&self, view: &MacroView, m: &relax_front::macros::MacroDef) -> bool {
        m.krate.is_empty() || view.names.contains(m.krate.as_str())
            && self.homes.get(m.def_file.as_str()).is_none_or(|homes| homes.iter().any(|k| view.crates.contains(k)))
    }

    fn macro_source(&self, view: &MacroView, file: &str, at: u32) -> Option<(DefId, &[u8])> {
        let &(path, _, d) = self.macros.range(..=(file, at, DefId(u32::MAX))).rev().find(|&&(_, _, d)| view.crates.contains(&self.prog.def(d).krate))?;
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
    fn a_recipe_made_beside_a_settlement_has_every_input_that_read() {
        for late in [false, true] {
            let read = relax_session::sync::Mutex::new(vec!["seen"]);
            let (send, made) = std::sync::mpsc::channel();
            let inputs = &read;
            let settle = move || {
                made.recv().unwrap();
                if late { inputs.lock().unwrap().push("late"); }
            };
            let runs = AtomicUsize::new(0);
            let recipe = made_beside(|| read.lock().unwrap().clone(), settle, || {
                let seen = read.lock().unwrap().clone();
                if runs.fetch_add(1, Ordering::Relaxed) == 0 { send.send(()).unwrap(); }
                seen
            });
            assert_eq!((recipe, runs.into_inner()), (read.into_inner().unwrap(), 1 + late as usize));
        }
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

    /// Every position a constant can have. Those from 100 up have no type until a check or
    /// a use lowers their holder.
    const CONSTS: &str = r#"
        #![feature(associated_type_defaults, default_field_values)]
        pub struct P<const N: usize>(pub u8);
        pub trait R<const N: usize> {}
        pub trait F<const N: usize> { type A; }
        pub trait Q<const N: usize = { 1 + 0 }, T = [u8; { 2 + 0 }]>: R<{ 3 + 0 }> where P<{ 4 + 0 }>: R<0> {
            type Out = [u8; { 5 + 0 }];
            type Open: R<{ 100 + 0 }>;
            const C: [u8; { 6 + 0 }];
            fn m(&self, a: [u8; { 7 + 0 }]) -> [u8; { 8 + 0 }] where P<{ 9 + 0 }>: R<0>;
        }
        pub type Buf<T: R<{ 10 + 0 }> = [u8; { 11 + 0 }]> = [T; { 12 + 0 }];
        pub struct S<T = u8, const M: usize = { 13 + 0 }> where [u8; { 14 + 0 }]: R<{ 15 + 0 }> {
            pub x: [T; { 16 + 0 }], pub y: fn(&dyn F<{ 17 + 0 }, A = [u8; { 18 + 0 }]>) -> P<{ 19 + 0 }>,
        }
        pub enum E { A = 20 + 0 }
        pub union U<T = [u8; { 21 + 0 }]> { pub a: &'static T }
        impl<T: R<{ 22 + 0 }>> F<{ 23 + 0 }> for [T; { 24 + 0 }] where P<{ 25 + 0 }>: R<1> { type A = [u8; { 26 + 0 }]; }
        pub trait G { type A<T> where T: R<{ 101 + 0 }>; }
        impl G for S { type A<T> = [T; { 27 + 0 }] where T: R<{ 28 + 0 }>; }
        pub const K: [u8; { 29 + 0 }] = [0; { 102 + 0 }];
        pub static L: [u8; { 30 + 0 }] = [0; { 103 + 0 }];
        impl<const N: usize> R<N> for P<1> {}
        pub fn f<T: R<{ 31 + 0 }>>(P::<{ 104 + 0 }>(_a): P<{ 32 + 0 }>, _b: impl R<{ 33 + 0 }>) -> impl R<{ 105 + 0 }> {
            let _x: [u8; { 106 + 0 }] = [0; { 107 + 0 }]; P::<1>(0)
        }
        pub struct D { pub z: usize = 108 + 0, pub w: [u8; { 34 + 0 }] }
        extern "C" { pub fn ff(a: &[u8; { 35 + 0 }]); pub static FS: [u8; { 109 + 0 }]; }
        pub type Nested = P<{ 36 + 0 * { let _y = [0u8; { 110 + 0 }]; 1 } }>;
    "#;

    #[test]
    fn a_constant_is_stated_exactly_where_settling_types_it() {
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.sources = Arc::new(p.sources.overlay("consts/lib.rs", CONSTS.as_bytes().into()));
        p.load_crate("consts", "consts/lib.rs", 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect_declarations(&p);
        settle_declarations(&p, &t);
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        let mut seen = BTreeSet::new();
        for (d, (file, node)) in p.def_nodes() {
            let NodeId::AnonConst(e) = node else { continue };
            let pf = &p.files[file as usize];
            let (lo, hi) = pf.ast.expr_span(e);
            let text = std::str::from_utf8(pf.bytes(lo, hi)).unwrap();
            let digits: String = text.chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
            if !text.contains('+') { continue; }
            let n: u32 = digits.parse().unwrap();
            assert_eq!(settles_const(&p, d), n < 100, "{text}");
            // A signature also lowers the bounds of its opaque type, which no segment states.
            assert!(t.const_ty(&p, d).is_some() == (n < 100) || n == 105, "{text}");
            seen.insert(n);
        }
        assert!((1..=36).chain([100, 101, 102, 103, 104, 105, 108, 109, 110]).all(|n| seen.contains(&n)), "{seen:?}");
    }

    #[test]
    fn a_root_of_an_older_version_only_counts_the_generation() {
        let (p, t) = load();
        settle_declarations(&p, &t);
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: p.crates.len() as u32 - 1, ..GraphFacts::default() }).unwrap();
        let seal = crate::cache::pool_pack::tests::seal(1);
        let fence = SourceFence { sequence: 3, seal: seal.source_seal };
        let scratch = Scratch::new("older-root");
        let store = SealedStore::new(DirectoryStore::new(&scratch.0, Arc::new(RwLock::new(fence))), seal, fence);
        let first = write_generation(&store, &p, &t, recipe.clone()).unwrap();
        // The magic is all that tells a root over segments of version 3 apart.
        let root = store.read_root().unwrap();
        let old = super::super::codec::frame(b"MKPCDBR6", &root[super::super::codec::HEADER..root.len() - Digest32::LEN]);
        std::fs::write(scratch.0.join("root"), &old).unwrap();
        assert_eq!(CodeDbRoot::decode(&old, &seal, fence), Err(Error::BadMagic));
        assert_eq!(store.selected().unwrap().map(|r| r.generation), Some(first.root.generation));
        let next = write_generation(&store, &p, &t, recipe).unwrap();
        assert_eq!((next.root.generation, next.segments), (first.root.generation + 1, first.segments));
        assert_eq!(CodeDbRoot::decode(&store.read_root().unwrap(), &seal, fence).unwrap().generation, next.root.generation);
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
        assert!(matches!(stale.encode(&after, &p, &t, &recipe, false, None, || false), Err(Error::Stale)));
        let generation = stale.encode(&after, &p, &t, &recipe, false, None, || true).unwrap();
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

    /// A crate of several full runs, beside one with nothing but its root module: every run size
    /// around the crate's weight gives the bytes of the segment stated in one part.
    #[test]
    fn a_large_segment_split_into_runs_keeps_its_bytes() {
        use std::fmt::Write;
        let mut big = String::from("pub trait Tag { fn tag(&self, x: base::Base) -> u32; }\n");
        // Each item names a foreign definition and one a run or more away.
        let n = 2 * RUN / 3 + 5;
        for i in 0..n {
            let far = (i + n / 2) % n;
            writeln!(big, "pub struct S{i}(pub base::Base, pub *const S{far}); impl Tag for S{i} {{ fn tag(&self, _: base::Base) -> u32 {{ {i} }} }}").unwrap();
        }
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        for (name, text) in [("base", "pub struct Base;"), ("empty", ""), ("big", big.as_str())] {
            let path = format!("{name}/lib.rs");
            p.sources = Arc::new(p.sources.overlay(&path, text.as_bytes().into()));
            let deps = p.crates.iter().zip(0..).map(|(c, k)| (c.name, k)).collect();
            p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), deps).unwrap();
        }
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect_declarations(&p);
        settle_declarations(&p, &t);
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: 2, ..GraphFacts::default() }).unwrap();
        let anchors = Anchors::current(&crate::std_dir());
        let x = Extractor::new(&p, &t, &recipe, &WriteSnapshot::new(&p), &anchors, None).unwrap();
        for (k, c) in recipe.crates.iter().enumerate() {
            let (whole, weight) = (x.segment(k as u32, c.id).unwrap(), x.weight(k));
            let bytes = whole.encode().unwrap();
            for run in [1000, RUN, weight - 1, weight, weight + 1].into_iter().filter(|&run| run > 0) {
                let split = CrateParts::new(x.parts(k, run));
                assert_eq!(split.steps.len() > 1, weight > run, "{weight} rows in runs of {run}");
                let steps = split.steps.iter().flatten();
                let covered: usize = steps.map(|s| match s { Step::Definitions(r) | Step::Impls(r) => { assert!(r.len() <= run); r.len() } _ => 0 }).sum();
                assert_eq!(covered, weight);
                let mut merged = par_map(split.steps.len(), 1, |i| split.finish(i, x.part(k as u32, &split.steps[i]))).into_iter().flatten();
                let split = x.merge(k, c.id, merged.next().unwrap()).unwrap();
                assert!(merged.next().is_none());
                assert_eq!(sha256(&split.encode().unwrap()), sha256(&bytes), "{weight} rows in runs of {run}");
                assert_eq!(split, whole);
            }
        }
        assert!(x.owned[2].len() > 2 * RUN && x.owned[2].len() % RUN != 0);
        assert_eq!((x.weight(1), x.impls[2].len()), (1, n));
    }

    #[test]
    fn parallel_writing_matches_one_crate_at_a_time() {
        let (p, t) = load();
        settle_declarations(&p, &t);
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: p.crates.len() as u32 - 1, ..GraphFacts::default() }).unwrap();
        let snapshot = WriteSnapshot::new(&p);
        let anchors = Anchors::current(&crate::std_dir());
        let x = Extractor::new(&p, &t, &recipe, &snapshot, &anchors, None).unwrap();
        // A shared path's definitions are numbered in definition order.
        let logical = crate_logical_ids(&p, &anchors).unwrap();
        let prims = (0..p.defs.len() as u32).map(DefId).filter(|&d| matches!(p.def(d).kind, DefKind::Prim(_)));
        let mut same = HashMap::<Vec<u8>, Vec<DefId>>::default();
        for d in prims.chain(x.owned.iter().flatten().copied()) {
            same.entry(DefPathId::of(&p, logical[p.def(d).krate as usize], d, &anchors).unwrap().bytes().to_vec()).or_default().push(d);
        }
        let stated = x.paths.skeleton.iter().filter_map(OnceLock::get).chain(x.paths.bodies.values());
        let count = same.values().map(Vec::len).sum::<usize>();
        assert_eq!(stated.clone().count(), count);
        assert_eq!(stated.collect::<BTreeSet<_>>().len(), count);
        for (path, defs) in &same {
            for (i, d) in (0u32..).zip(defs) {
                let mut expected = path.clone();
                if defs.len() > 1 { expected.extend([10].into_iter().chain(4u64.to_le_bytes()).chain(i.to_le_bytes())); }
                assert_eq!(*x.path(*d).unwrap(), DefPath::new(PathData::from_pool(DefBytes(expected.into())).unwrap()));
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
        // A segment split at any size has the bytes of the one stated in a single part.
        for (k, c) in recipe.crates.iter().enumerate() {
            let whole = x.segment(k as u32, c.id).unwrap();
            let bytes = whole.encode().unwrap();
            for run in [1, 2, 3, x.weight(k).max(2) - 1, RUN] {
                let parts = x.parts(k, run);
                assert_eq!(parts.len() > 1, x.weight(k) > run, "crate {k} in runs of {run}");
                let split = CrateParts::new(parts);
                let mut merged = None;
                for i in (0..split.steps.len()).rev() {
                    assert!(merged.is_none());
                    merged = split.finish(i, x.part(k as u32, &split.steps[i]));
                }
                let split = x.merge(k, c.id, merged.unwrap()).unwrap();
                assert_eq!(split, whole);
                assert_eq!(split.encode().unwrap(), bytes);
            }
            // The first failing part in step order decides, not the first to finish.
            let failed = CrateParts::new(x.parts(k, 1));
            let last = failed.steps.len() - 1;
            let mut merged = None;
            for i in (0..=last).rev() { merged = failed.finish(i, Err(Error::UnknownVersion(i as u32))); }
            assert_eq!(x.merge(k, c.id, merged.unwrap()), Err(Error::UnknownVersion(0)));
        }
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
