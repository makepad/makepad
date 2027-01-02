//! A generation is an immutable metadata view. Recollection uses a private,
//! densely numbered Program. Its local IDs never cross a generation boundary.
use super::{CodeDbBridges, CodeDbObs, CodeDbReader, CodeDbStore, CrateMeta, DefPath,
    FileLoader, ImplKey, InputKind, PreCrate, Projection, Receiver, RootId};
use crate::cache::{pool_identity::{CrateLogicalId, DefPathId}, pool_pack::digest};
use crate::{dirs::Anchors, fxhash::{HashMap, HashSet}, jit::jit_obs, lexer::{self, T}, pmhost::{ReplayLoad, ReplayScope}, preload, source::{SourceFile, SourceRegistry}, zone_alloc};
use relax_front::codedb_front::{scoped_file, FileRevision, LoadScope, ReadError};
use relax_front::program::{DefId, DefKind, Program};
use relax_pool_wire::Digest32;
use relax_types::tcx::Tcx;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::AtomicBool};

/// The files a collection has before the parse workers pay for their start.
const POOLED_LOAD: usize = if cfg!(test) { 2 } else { 16 };

/// The crates a file's closure sees before all of them are read ahead: a small program's selection
/// opens only those it reaches.
const POOLED_CRATES: usize = 32;

fn diagnostic(e: impl std::fmt::Debug) -> String { format!("CodeDB demand: {e:?}") }

fn worker() -> Result<(), String> {
    crate::owner::forbid_in_publish("front", u32::MAX);
    if crate::owner::is_owner() { return Err("prepare CodeDB demand on a worker".into()); }
    Ok(())
}

/// The host may retain the source registry of the running generation. If a
/// lazy read can no longer recover those bytes the only safe answer is restart.
pub struct DemandFront {
    pub program: Program,
    pub types: Tcx,
    bridges: CodeDbBridges,
    inputs: Arc<Inputs>,
}

/// Immutable workspace snapshots. Only selected files acquire a decompressed
/// copy in the running generation's SourceRegistry. Workers add snapshots
/// while the generation runs. A path without one is read from disk and
/// checked against the generation's digest.
#[derive(Default)]
pub(crate) struct PinnedSources(std::sync::RwLock<BTreeMap<String, PinnedSource>>);

#[derive(Clone)]
struct PinnedSource {
    digest: Digest32,
    len: usize,
    block: SourceBlock,
}

#[derive(Clone)]
enum SourceBlock {
    Memory(Arc<[u8]>),
    #[cfg(unix)]
    File { file: Arc<std::fs::File>, offset: u64, len: usize },
}

impl PinnedSource {
    fn read(&self) -> Result<Vec<u8>, String> {
        #[cfg(unix)]
        let mut buf;
        let block = match &self.block {
            SourceBlock::Memory(bytes) => &**bytes,
            #[cfg(unix)]
            SourceBlock::File { file, offset, len } => {
                buf = vec![0; *len];
                crate::cache::pool_io::read_exact_at(file, *offset, &mut buf)
                    .map_err(|e| format!("cannot read pinned source: {e}"))?;
                &buf[..]
            }
        };
        let bytes = relax_base::lz4::decompress_block(block, self.len).ok_or("damaged pinned source")?;
        if digest(&bytes) != self.digest { return Err("pinned source digest mismatch".into()); }
        Ok(bytes)
    }
}

/// Each worker appends to its own file. A published range is immutable and
/// keeps the descriptor alive independently of the writer and the workspace.
pub(crate) struct SourcePinWriter<'a> {
    pins: &'a PinnedSources,
    #[cfg(unix)]
    next: Option<(Arc<std::fs::File>, u64)>,
}

impl SourcePinWriter<'_> {
    fn store(&mut self, block: Vec<u8>) -> SourceBlock {
        #[cfg(unix)]
        if let Some((file, offset)) = self.next.take() {
            use std::os::unix::fs::FileExt;
            if file.write_all_at(&block, offset).is_ok() {
                self.next = Some((file.clone(), offset + block.len() as u64));
                return SourceBlock::File { file, offset, len: block.len() };
            }
            // A partial write leaves earlier pins intact. Keep this worker's
            // remaining snapshots in memory.
        }
        SourceBlock::Memory(block.into())
    }

    pub(crate) fn pin(&mut self, path: &str, bytes: &[u8], expected: Digest32) {
        if digest(bytes) != expected { return; }
        let block = self.store(relax_base::lz4::compress_block(bytes));
        let source = PinnedSource { digest: expected, len: bytes.len(), block };
        self.pins.0.write().unwrap_or_else(|e| e.into_inner()).insert(path.into(), source);
    }
}

impl PinnedSources {
    pub(crate) fn has(&self, path: &str) -> bool {
        self.0.read().unwrap_or_else(|e| e.into_inner()).contains_key(path)
    }

    fn text(&self, path: &str) -> Result<Option<Arc<[u8]>>, String> {
        let source = self.0.read().unwrap_or_else(|e| e.into_inner()).get(path).cloned();
        source.map(|s| zone_alloc::kept_with(|| s.read()).map(Into::into)).transpose()
    }

    pub(crate) fn writer(&self, dir: &std::path::Path) -> SourcePinWriter<'_> {
        #[cfg(unix)]
        let next = {
            use std::os::unix::fs::OpenOptionsExt;
            let path = dir.join(format!(".{:x}.pins", crate::pack::nonce()));
            // Unlink before writing any text. There is no name to reuse on
            // another launch, and the last descriptor releases the blocks.
            std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600)
                .open(&path).and_then(|file| std::fs::remove_file(path).map(|()| (Arc::new(file), 0))).ok()
        };
        #[cfg(not(unix))]
        let _ = dir;
        SourcePinWriter { pins: self, #[cfg(unix)] next }
    }

    #[cfg(test)]
    pub(crate) fn pin(&mut self, path: &str, bytes: &[u8]) {
        let mut writer = SourcePinWriter { pins: self, #[cfg(unix)] next: None };
        zone_alloc::kept_with(|| writer.pin(path, bytes, digest(bytes)));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize { self.0.read().unwrap_or_else(|e| e.into_inner()).len() }
}

struct Inputs {
    pinned: std::sync::OnceLock<Arc<PinnedSources>>,
    /// Pins already registered in this frontend's immutable source registry.
    restored: std::sync::Mutex<BTreeSet<String>>,
    reader: Arc<CodeDbReader>,
    indexes: Vec<std::sync::OnceLock<Box<CrateFiles>>>,
    /// File instances fix both the digest and the crate's edition and aliases
    /// in this generation. Different inclusions of one path stay distinct.
    scans: crate::conc::MemoMap<u32, Arc<SourceScan>>,
    #[cfg(test)]
    source_checks: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    skeletons: std::sync::atomic::AtomicUsize,
    session: Arc<crate::Session>,
    sources: Arc<SourceRegistry>,
    anchors: Anchors,
    producers: crate::native_macros::Producers,
    envs: BTreeMap<CrateLogicalId, Arc<crate::crates::CrateEnv>>,
}

/// An edit is one whole source revision. In particular it is never a byte
/// range into the generation's parsed file.
pub struct SourceEdit {
    pub base: FileRevision,
    pub bytes: Arc<[u8]>,
}

/// Generation IDs only. The owner selects the body, while its concrete
/// substitutions can also require declarations from the caller's crates.
#[derive(Clone, Default)]
pub(crate) struct PoolRoots {
    pub owner: Option<DefId>,
    pub argument_files: Vec<u32>,
    /// The backend synthesizes the body from the owner's declaration.
    pub shim: bool,
}

pub struct PreparedDemand {
    pub(crate) program: Program,
    pub(crate) types: Tcx,
    pub(crate) def: DefId,
    pub crates: Vec<CrateLogicalId>,
    pub(crate) root: RootId,
    pub(crate) edited: bool,
    runtime: Option<DemandRuntime>,
}

impl PreparedDemand {
    pub fn program(&self) -> &Program { &self.program }
    pub fn types(&self) -> &Tcx { &self.types }
    pub fn definition(&self) -> DefId { self.def }
    pub fn root(&self) -> RootId { self.root }
    pub fn is_edit(&self) -> bool { self.edited }
}

impl DemandFront {
    pub fn open<S: CodeDbStore + 'static>(store: Arc<S>, session: &Arc<crate::Session>,
        sources: Arc<SourceRegistry>) -> Result<Self, String> {
        Self::open_with_envs(store, session, sources, BTreeMap::new())
    }

    /// Reuse a launcher's nodes only if they match the authenticated recipe.
    pub fn open_with_envs<S: CodeDbStore + 'static>(store: Arc<S>, session: &Arc<crate::Session>,
        sources: Arc<SourceRegistry>, envs: BTreeMap<CrateLogicalId, Arc<crate::crates::CrateEnv>>) -> Result<Self, String> {
        Self::open_inner(store, session, sources, envs, None)
    }

    /// The sealed target graph contains empty crates for hosted macros.
    /// Restore the producers before pinning this front's macro registration.
    pub fn open_embedded<S: CodeDbStore + 'static>(store: Arc<S>, session: &Arc<crate::Session>,
        workspace: &str, package: &str) -> Result<Self, String> {
        Self::open_inner(store, session, Arc::default(), BTreeMap::new(), Some((workspace, package)))
    }

    fn open_inner<S: CodeDbStore + 'static>(store: Arc<S>, session: &Arc<crate::Session>, sources: Arc<SourceRegistry>,
        mut envs: BTreeMap<CrateLogicalId, Arc<crate::crates::CrateEnv>>, embedded: Option<(&str, &str)>) -> Result<Self, String> {
        worker()?;
        let (seal, fence) = store.identity();
        zone_alloc::compiler_with(|| {
            let reader = Arc::new(CodeDbReader::open_generation(store, &seal, fence,
                Arc::new(CodeDbObs::for_jit())).map_err(diagnostic)?);
            let root = reader.root();
            let anchors = Anchors::current(&crate::std_dir());
            for ((c, saved), &selection) in root.recipe.crates.iter().zip(&root.environments).zip(&root.selections) {
                c.validate_env(saved.as_ref()).map_err(diagnostic)?;
                let id = CrateLogicalId(c.id.logical);
                if saved.is_some() || selection != 0 {
                    let path = anchors.unanchored(&c.root).ok_or("missing CodeDB crate anchor")?;
                    let node = saved.as_ref().map(|e| e.node);
                    if crate::cache::pool_runtime::crate_logical_id(&anchors, &c.name, &path, node, selection) != id {
                        return Err("CodeDB crate identity mismatch".into());
                    }
                }
                let Some(saved) = saved else {
                    if envs.contains_key(&id) { return Err("unexpected CodeDB crate environment".into()); }
                    continue;
                };
                let env = envs.entry(id).or_insert_with(|| Arc::new(crate::crates::CrateEnv::from_recorded(
                    &saved.name, saved.node, saved.digest, &saved.env_vars)));
                if env.node() != saved.node || env.name() != saved.name || env.digest() != saved.digest
                    || env.vars().ne(saved.env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str()))) {
                    return Err("CodeDB crate environment mismatch".into());
                }
            }
            if let Some((workspace, package)) = embedded {
                root.recipe.embedded_macros(session, &root.environments, &root.macro_hosts, &anchors, workspace, package)?;
            }
            let indexes = (0..root.directory.len()).map(|_| std::sync::OnceLock::new()).collect();
            let inputs = Arc::new(Inputs { indexes, scans: crate::conc::MemoMap::with_bits(10),
                #[cfg(test)] source_checks: Default::default(),
                #[cfg(test)] skeletons: Default::default(),
                pinned: Default::default(), restored: Default::default(),
                reader: reader.clone(), session: session.clone(), sources, envs,
                producers: crate::native_macros::Producers::capture(), anchors });
            let mut program = Program::new(session);
            let mut types = Tcx::new();
            types.tys.ptr_bytes = program.ptr_bytes;
            let bridges = reader.bridges(&program, inputs.loader());
            bridges.attach(&mut program, &mut types);
            Ok(Self { program, types, bridges, inputs })
        })
    }

    pub(crate) fn with_pinned(self, pinned: Arc<PinnedSources>) -> Result<Self, String> {
        self.inputs.pinned.set(pinned.clone()).map_err(|_| "duplicate source pin")?;
        if !self.inputs.sources.pin(move |path| pinned.text(path)) { return Err("duplicate source pin".into()); }
        Ok(self)
    }

    pub fn reader(&self) -> &Arc<CodeDbReader> { self.bridges.reader() }

    #[cfg(test)]
    pub(super) fn scan_counts(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.inputs.source_checks.load(Relaxed), self.inputs.skeletons.load(Relaxed))
    }

    /// Check the selected instance against the generation before resolving any
    /// offsets. A candidate edit has its own source registry and query caches.
    pub fn prepare(&self, id: DefId, edit: Option<&SourceEdit>, cancel: &AtomicBool) -> Result<PreparedDemand, String> {
        worker()?;
        zone_alloc::compiler_with(|| self.prepare_private(id, edit, &[], true, cancel))
    }

    fn prepare_private(&self, id: DefId, edit: Option<&SourceEdit>, argument_files: &[u32], body: bool,
        cancel: &AtomicBool) -> Result<PreparedDemand, String> {
        let root = self.reader().id();
        let scope = LoadScope::new(root.digest.0, cancel);
        scope.check().map_err(diagnostic)?;
        let def = self.program.definition(id).map_err(diagnostic)?.ok_or("missing CodeDB definition")?;
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) { return Err("expected a callable CodeDB definition".into()); }
        if let Some(edit) = edit {
            if edit.base != def.file { return Err("edit belongs to a different source revision".into()); }
        }
        let _missing = Missing::save();
        let replay = crate::pmhost::ReplayScope::enter();
        let _included = self.inputs.sources.replay();
        let name = self.program.syms.try_str(def.name).ok_or("missing CodeDB owner name")?;
        let Collected { mut program, crates, files } = self.inputs.collect(&replay, &scope, def.file, Some(name), edit, argument_files)?;
        // A run's startup collection (Tcx::collect_declarations): coherence over a sparse
        // selection decides nothing, and its overlap check would evaluate every selected
        // impl header's constants before any executable provider exists.
        let mut types = Tcx::new();
        types.collect_declarations(&program);
        if !types.errors.is_empty() { return Err(diagnostic(&types.errors)); }
        let saved = self.reader().definition(id.0).map_err(diagnostic)?.ok_or("missing CodeDB owner")?;
        let (local, projection) = if edit.is_some() {
            // An edit may change declaration numbers and the entire impl
            // universe. Never attach S's reader to this candidate.
            let logical = self.reader().root().recipe.crates[def.krate as usize].id.logical;
            let local = find_item(&program, &self.inputs.anchors, &files, &saved.path, def.file.instance, logical)?;
            (local, None)
        } else {
            let projection = Projection::new(self.reader().clone(), &program, &crates, &files)?;
            let local = projection.local(id).ok_or("missing demanded item")?;
            (local, Some(projection))
        };
        let row = program.def(local);
        if row.kind != def.kind || files.get(row.file as usize) != Some(&def.file.instance) {
            return Err("CodeDB body owner changed".into());
        }
        // Compare the locally collected declaration before attaching a
        // reader that could answer the same question from the saved header.
        let logical: Vec<_> = crates.iter().map(|&k| CrateLogicalId(self.reader().root().recipe.crates[k as usize].id.logical)).collect();
        let sig = types.fn_sig(&program, local).ok_or("missing local signature")?;
        let clauses = types.clauses_of(&program, local);
        zone_alloc::with_transient_job("CodeDB signature", program.session.runtime.burst_arena, || {
            let path = |d: DefId| {
                let key = DefPathId::of(&program, logical[program.def(d).krate as usize], d, &self.inputs.anchors)
                    .map_err(|_| super::Error::Incompatible)?;
                super::PathData::from_pool(crate::cache::pool_symbols::DefBytes(key.shared_bytes())).map(Arc::new)
            };
            let terms = super::terms::Encoder { tys: &types.tys, path: &path };
            let actual = terms.signature(sig, &clauses)?;
            if saved.signature.as_deref() != Some(&actual) { return Err(super::Error::Incompatible); }
            Ok(())
        }).map_err(|e| format!("CodeDB signature unavailable or changed: {e:?}, restart required"))?;
        let bound = projection.map(|p| p.install(&mut program, &mut types));
        crate::typeck::check_demand_owner(&program, &types, local, body, &self.settled_misses(&program, &crates))?;
        zone_alloc::with_transient_job("CodeDB inputs", program.session.runtime.burst_arena, || {
            self.inputs.check_reads(&mut program, &crates)
        }).map_err(diagnostic)?;
        replay.validate()?;
        scope.check().map_err(diagnostic)?;
        let runtime = bound.map(|types| DemandRuntime {
            inputs: self.inputs.clone(),
            selected: std::sync::RwLock::new(Selected { crates, files: files.into_iter().collect(), types, unfinished: false }),
        });
        Ok(PreparedDemand { program, types, def: local, crates: logical, root, edited: edit.is_some(), runtime })
    }

    /// Whether a lookup that missed in module `m`, which the selection of the
    /// private `program` skipped, is a definite miss (typeck::check_demand_owner).
    /// The front notes every skipped module a missed name may wait on, through
    /// any chain of deferred imports and globs. Loading modules can bind a name
    /// only in a skipped module's own scope, through a pending named import of
    /// that name (a rename too), or through a pending glob: a completed import
    /// is final, a load retries only the open ones. The generation records each
    /// of those scopes: a name none of them binds stays unbound. A deferred
    /// import of the very name ("") is never settled.
    pub(super) fn settled_misses<'a>(&'a self, program: &'a Program, crates: &'a [u32]) -> impl Fn(u32, &str) -> bool + 'a {
        let reader = self.reader();
        let pending = std::cell::OnceCell::new();
        let skipped = std::cell::RefCell::new(BTreeMap::new());
        move |m, name| {
            if name.is_empty() || !program.skipped_files.contains_key(&m) { return false; }
            let pending = pending.get_or_init(|| {
                let (mut names, mut globbing) = (BTreeSet::new(), BTreeSet::new());
                for im in program.imports.iter().filter(|im| !im.done) {
                    if im.glob {
                        globbing.insert(im.module);
                    } else if let Some(b) = im.bind {
                        names.insert(program.syms.str(b).to_owned());
                    }
                }
                let mut seen = BTreeSet::new();
                for m in globbing {
                    let id = self.inputs.generation_def(program, crates, program.mods.get(m as usize)?.def)?;
                    scope_names(reader, id, false, &mut names, &mut seen)?;
                }
                Some(names)
            });
            let Some(pending) = pending else { return false };
            if pending.contains(name) { return false; }
            skipped.borrow_mut().entry(m).or_insert_with(|| {
                let id = self.inputs.generation_def(program, crates, program.mods.get(m as usize)?.def)?;
                let mut names = BTreeSet::new();
                scope_names(reader, id, true, &mut names, &mut BTreeSet::new())?;
                Some(names)
            }).as_ref().is_some_and(|names: &BTreeSet<String>| !names.contains(name))
        }
    }
}

/// Adds the names a module's (or an enum's) recorded scope binds through its
/// globs, and with `own` its own bindings too. None: a scope the generation
/// did not state, or a glob target it cannot place.
fn scope_names(reader: &CodeDbReader, id: u32, own: bool, names: &mut BTreeSet<String>, seen: &mut BTreeSet<u32>) -> Option<()> {
    if own && !seen.insert(id) { return Some(()); }
    let k = reader.root().definitions.owner(id)?;
    let meta = reader.crate_meta(k).ok()?;
    let row = meta.definitions.get(&id)?;
    if row.kind == DefKind::Enum {
        for &(variant, _) in meta.variants.get(&id)? { names.insert(meta.definitions.get(&variant)?.name.clone()); }
        return Some(());
    }
    let scope = meta.modules.get(&row.sub).filter(|_| row.kind == DefKind::Mod && !meta.unstated.contains(&id))?;
    if own { names.extend(scope.bindings.iter().map(|b| b.name.clone())); }
    for (target, _) in &scope.globs { scope_names(reader, reader.resolve_from(k, target).ok()?, true, names, seen)?; }
    Some(())
}

type BoundTypes = Arc<super::TypesBridge<super::GenerationBindings>>;

struct Selected {
    crates: Vec<u32>,
    files: BTreeSet<u32>,
    types: BoundTypes,
    unfinished: bool,
}

/// Retained by the gate, so no reference to the private staging Unit escapes.
/// The reader and source registry are pinned to S even after a live edit.
pub(crate) struct DemandRuntime {
    inputs: Arc<Inputs>,
    selected: std::sync::RwLock<Selected>,
}

impl DemandRuntime {
    pub(crate) fn logical(&self, local: u32) -> Option<CrateLogicalId> {
        let k = *self.selected.read().unwrap_or_else(|e| e.into_inner()).crates.get(local as usize)?;
        Some(CrateLogicalId(self.inputs.reader.root().recipe.crates[k as usize].id.logical))
    }

    pub(crate) fn refresh(&self, program: &Program, tcx: &Tcx) {
        let types = self.selected.read().unwrap_or_else(|e| e.into_inner()).types.clone();
        types.refresh(program, tcx);
    }

    pub(crate) fn reader(&self) -> &CodeDbReader { &self.inputs.reader }

    /// As [`DemandFront::records`], for the running generation.
    pub(crate) fn records(&self, path: &str) -> Result<bool, String> { self.inputs.records(path) }

    pub(crate) fn selection(&self, path: Option<&str>, roots: PoolRoots, cancel: &AtomicBool) -> Result<Selection, String> {
        self.select_batch(path, [roots], cancel, &|| Ok(()))
    }

    /// The published files only grow. A selection made before a racing
    /// append may not cover every impl in the combined declaration view.
    pub(crate) fn selection_current(&self, selection: &Selection) -> bool {
        self.selected.read().unwrap_or_else(|e| e.into_inner()).files.len() == selection.base_files
    }

    /// Keep each body's lexical scan separate, but select trait impls over
    /// the same union of crate views as the projected solver.
    pub(crate) fn select_batch<E: From<String>>(&self, path: Option<&str>, roots: impl IntoIterator<Item = PoolRoots>, cancel: &AtomicBool,
        ready: &dyn Fn() -> Result<(), E>) -> Result<Selection, E> {
        worker()?;
        let inputs = &self.inputs;
        let reader = &inputs.reader;
        let scope = LoadScope::new(reader.id().digest.0, cancel);
        inputs.check_producers()?;
        zone_alloc::with_transient_job("CodeDB selection", inputs.session.runtime.burst_arena, || {
            let mut batch = Vec::new();
            let mut seen = BTreeSet::new();
            let mut views = BTreeSet::new();
            for root in roots {
                ready()?;
                let (revision, name) = inputs.target(path, root.owner)?;
                if !seen.insert((revision.instance, name.clone(), root.argument_files.clone())) { continue; }
                for &f in std::iter::once(&revision.instance).chain(&root.argument_files) {
                    views.insert(reader.root().files.owner(f).ok_or_else(|| "unknown file instance".to_owned())?);
                }
                batch.push((revision, name, root.argument_files));
            }
            let state = self.selected.read().unwrap_or_else(|e| e.into_inner());
            let base_files = state.files.len();
            let old = state.crates.clone();
            let previously_visible = |k| old.iter().any(|&v| reader.sees(v, k) == Some(true));
            let expands = views.iter().any(|&v| !previously_visible(v));
            let files: Vec<_> = if expands { state.files.iter().copied().collect() } else { Vec::new() };
            drop(state);

            // A new view can expose impls of an already resident trait even
            // when the edit and its imports never mention that trait.
            let mut extra = Vec::new();
            let mut members = Names::default();
            for instance in files {
                scope.check().map_err(diagnostic)?;
                let k = reader.root().files.owner(instance).ok_or_else(|| "unknown file instance".to_owned())?;
                let Some(index) = inputs.indexes[k as usize].get() else { continue }; // implicit core shell
                for key in index.subjects.get(&instance).into_iter().flatten() {
                    if matches!(key, ImplKey::Trait { .. }) {
                        members.select_impls(inputs, key, |k| !previously_visible(k)
                            && views.iter().any(|&v| reader.sees(v, k) == Some(true)), &mut extra)?;
                    }
                }
            }
            views.extend(old);
            let mut selected: Option<Selection> = None;
            for (revision, name, mut args) in batch {
                ready()?;
                args.append(&mut extra);
                let part = Selection::build(inputs, &scope, revision, name.as_deref(), None, &args, Some(&views))?;
                if let Some(all) = &mut selected {
                    all.crates.extend(part.crates);
                    all.reached.extend(part.reached);
                    all.instances.extend(part.instances);
                } else { selected = Some(part); }
            }
            let mut selected = selected.ok_or_else(|| E::from("empty CodeDB selection".to_owned()))?;
            selected.base_files = base_files;
            Ok(selected)
        })
    }

    pub(crate) fn extend(&self, program: &mut Program, tcx: &mut Tcx, selection: Selection,
        cancel: &AtomicBool) -> Result<(), String> {
        let inputs = &self.inputs;
        let scope = LoadScope::new(inputs.reader.id().digest.0, cancel);
        scope.check().map_err(diagnostic)?;
        inputs.check_producers()?;
        // An append can open deferred modules in existing crates as well as
        // add new crates. After an error neither the local ids nor the files
        // are described by the last published projection. Never retry into
        // that partially collected Program.
        let (mut crates, previous) = {
            let mut state = self.selected.write().unwrap_or_else(|e| e.into_inner());
            if state.unfinished || state.crates.len() != program.crates.len() {
                return Err("unpublished CodeDB frontend changes, restart required".into());
            }
            if selection.base_files != state.files.len() { return Err("stale CodeDB selection".into()); }
            if selection.instances.is_subset(&state.files) {
                if !program.errors.is_empty() { return Err(diagnostic(&program.errors)); }
                return Ok(());
            }
            state.unfinished = true;
            (state.crates.clone(), state.types.clone())
        };
        let _missing = Missing::save();
        let replay = crate::pmhost::ReplayScope::enter();
        let _included = inputs.sources.replay();
        let start = program.defs.len();
        let (files, failures) = crate::macro_reg::capture_derive_failures(|| {
            zone_alloc::compiler_with(|| selection.append(inputs, None, &scope, None, program, &mut crates))
        });
        if let Some(failure) = failures.first() { return Err(failure.msg.clone()); }
        let files = files?;
        replay.validate()?;
        if files.is_empty() {
            self.selected.write().unwrap_or_else(|e| e.into_inner()).unfinished = false;
            return Ok(());
        }
        // Lowering a new header can itself ask the solver. Its Program and
        // type reader must already agree on the appended definitions.
        let projection = previous.projection().ok_or("missing CodeDB projection")?.extend(program, &crates, &files, start)?;
        let types = projection.install(program, tcx);
        types.extend_epoch(&previous, program, tcx);
        let defs: Vec<_> = (start..program.defs.len()).map(|i| DefId(i as u32)).collect();
        let errors = tcx.collect_added(program, &defs, false);
        if !errors.is_empty() { return Err(diagnostic(errors)); }
        let mut state = self.selected.write().unwrap_or_else(|e| e.into_inner());
        if files.iter().any(|f| state.files.contains(f)) { return Err("duplicate CodeDB file instance".into()); }
        state.types = types;
        state.crates = crates;
        state.files.extend(files);
        state.unfinished = false;
        Ok(())
    }
}

impl Inputs {
    fn target(&self, path: Option<&str>, id: Option<DefId>) -> Result<(FileRevision, Option<String>), String> {
        let reader = &self.reader;
        let recipe = &reader.root().recipe;
        let (instance, name) = if let Some(id) = id {
            let row = reader.definition(id.0).map_err(diagnostic)?.ok_or("missing CodeDB owner")?;
            (row.file, Some(row.name))
        } else {
            let root = &recipe.crates[recipe.root as usize];
            let anchored = path.map(|p| self.anchored(p));
            let want = anchored.as_deref().unwrap_or(root.root.as_str());
            // The NUL markers of an anchored name do not show in a diagnostic.
            let shown = || self.anchors.unanchored(want).map_or_else(|| want.replace('\0', "/"), std::borrow::Cow::into_owned);
            (self.instance(want)?.ok_or_else(|| format!("unrecorded CodeDB path {}", shown()))?, None)
        };
        let file = reader.file(instance).map_err(diagnostic)?.ok_or("missing CodeDB source")?;
        Ok((FileRevision { root: reader.id().digest.0, instance, source_sha256: file.source.0 }, name))
    }

    /// The generation's number for what the private `program` numbers `local`.
    fn generation_def(&self, program: &Program, crates: &[u32], local: DefId) -> Option<u32> {
        let k = *crates.get(program.def(local).krate as usize)?;
        let logical = CrateLogicalId(self.reader.root().recipe.crates.get(k as usize)?.id.logical);
        let key = DefPathId::of(program, logical, local, &self.anchors).ok()?;
        let path = super::PathData::from_pool(crate::cache::pool_symbols::DefBytes(key.shared_bytes())).ok()?;
        self.reader.resolve_from(k, &Arc::new(path)).ok()
    }

    fn anchored(&self, path: &str) -> String { self.anchors.anchored(path).unwrap_or_else(|| path.to_owned()) }

    /// The file instance a crate compiled from an anchored source name. None:
    /// a watched file that no crate compiles, such as one its cfg excludes.
    fn instance(&self, want: &str) -> Result<Option<u32>, String> {
        let reader = &self.reader;
        let mut found = None;
        for (k, c) in reader.root().recipe.crates.iter().enumerate() {
            if c.root != want && !c.probes.keys().any(|p| p.kind == InputKind::Source && p.name == want) { continue; }
            let meta = reader.crate_meta(k as u32).map_err(diagnostic)?;
            for (&instance, f) in &meta.files {
                if f.path == want && found.replace(instance).is_some() { return Err("ambiguous CodeDB file instance".into()); }
            }
        }
        Ok(found)
    }

    fn records(&self, path: &str) -> Result<bool, String> {
        worker()?;
        Ok(self.instance(&self.anchored(path))?.is_some())
    }
}

impl DemandFront {
    /// Whether a crate compiled the source at `path`. A watched file outside
    /// every crate's compilation (cfg-excluded, a test, an example) is not.
    pub(crate) fn records(&self, path: &str) -> Result<bool, String> { self.inputs.records(path) }

    /// A slot, a file with no callable item, and an explicit host request
    /// share the same selection and structural validation.
    pub(crate) fn prepare_pool(&self, path: Option<&str>, roots: PoolRoots, cancel: &AtomicBool)
        -> Result<(Program, Tcx, DemandRuntime), String> {
        worker()?;
        let PoolRoots { owner, argument_files, shim } = roots;
        if let Some(id) = owner {
            let row = self.program.definition(id).map_err(diagnostic)?.ok_or("missing CodeDB definition")?;
            if matches!(row.kind, DefKind::Fn | DefKind::AssocFn) {
                let d = zone_alloc::compiler_with(|| self.prepare_private(id, None, &argument_files, !shim, cancel))?;
                return Ok((d.program, d.types, d.runtime.ok_or("missing projection")?));
            }
        }
        let inputs = &self.inputs;
        let (revision, name) = inputs.target(path, owner)?;
        let scope = LoadScope::new(inputs.reader.id().digest.0, cancel);
        let _missing = Missing::save();
        let replay = crate::pmhost::ReplayScope::enter();
        let _included = inputs.sources.replay();
        let Collected { mut program, crates, files } = inputs.collect(&replay, &scope, revision, name.as_deref(), None, &argument_files)?;
        let mut types = Tcx::new();
        // The projection reads the collected program alone and hands out no number.
        let projection = crate::pool::scope(|scope| {
            let projection = scope.spawn(|| zone_alloc::compiler_with(|| Projection::new(inputs.reader.clone(), &program, &crates, &files)));
            types.collect_declarations(&program);
            projection.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
        });
        if !types.errors.is_empty() { return Err(diagnostic(&types.errors)); }
        let projection = projection?;
        if let Some(id) = owner { projection.local(id).ok_or("missing demanded item")?; }
        let bound = projection.install(&mut program, &mut types);
        inputs.check_reads(&mut program, &crates).map_err(diagnostic)?;
        replay.validate()?;
        scope.check().map_err(diagnostic)?;
        let selected = std::sync::RwLock::new(Selected { crates, files: files.into_iter().collect(), types: bound, unfinished: false });
        Ok((program, types, DemandRuntime { inputs: inputs.clone(), selected }))
    }
}

fn find_item(program: &Program, anchors: &Anchors, files: &[u32], path: &DefPath, instance: u32,
    logical: Digest32) -> Result<DefId, String> {
    let mut found = None;
    for (i, row) in program.defs.iter().enumerate() {
        if files.get(row.file as usize) != Some(&instance) || !matches!(row.kind, DefKind::Fn | DefKind::AssocFn) { continue; }
        let d = DefId(i as u32);
        if DefPathId::of(program, CrateLogicalId(logical), d, anchors)?.bytes() == &*path.0 && found.replace(d).is_some() {
            return Err("ambiguous edited definition".into());
        }
    }
    found.ok_or_else(|| "edited definition moved or disappeared".into())
}

// Speculative collection and type checking must not consume or leave a
// deferred lookup in the worker's next job, including on an early return.
struct Missing(Option<(Vec<(u32, String)>, usize)>);

impl Missing {
    fn save() -> Self { Self(Some(crate::program::missing_save())) }
}

impl Drop for Missing {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() { crate::program::missing_restore(saved); }
    }
}

struct Collected {
    program: Program,
    crates: Vec<u32>,
    files: Vec<u32>,
}

impl Inputs {
    fn files(&self, k: u32) -> Result<&CrateFiles, String> {
        let slot = self.indexes.get(k as usize).ok_or("unknown CodeDB crate")?;
        if let Some(files) = slot.get() { return Ok(files); }
        let index = zone_alloc::compiler_with(|| CrateFiles::new(&self.reader, k).map(Box::new))?;
        Ok(slot.get_or_init(|| index))
    }

    fn check_producers(&self) -> Result<(), String> {
        if !self.producers.matches(&crate::native_macros::Producers::capture()) {
            return Err("CodeDB macro registration changed, restart required".into());
        }
        Ok(())
    }

    fn restore_source(&self, path: &str) -> Result<(), String> {
        let Some(pinned) = self.pinned.get() else { return Ok(()) };
        if self.restored.lock().unwrap_or_else(|e| e.into_inner()).contains(path) { return Ok(()); }
        let Some(bytes) = pinned.text(path)? else { return Ok(()) };
        zone_alloc::compiler_with(|| {
            self.sources.register(path, bytes)?;
            self.restored.lock().unwrap_or_else(|e| e.into_inner()).insert(path.into());
            Ok(())
        })
    }

    /// The recipe's check of what the program read. A pinned file saved since is measured as
    /// the includes replayed it, through an overlay the program has only for the check.
    fn check_reads(&self, program: &mut Program, crates: &[u32]) -> Result<(), super::Error> {
        let recipe = &self.reader.root().recipe;
        let checked = recipe.check_demand_inputs(program, crates);
        let Some(pinned) = self.pinned.get().filter(|_| checked == Err(super::Error::Stale)) else { return checked };
        let included: BTreeSet<_> = super::LateLedger::of(program, &super::LateLedger::node_reads()).reads.into_iter().flatten()
            .filter(|(kind, ..)| crate::sip::late_base(*kind) == crate::sip::LATE_FILE)
            .map(|(_, path, _)| crate::vfs::normalize_path(&path)).collect();
        let own = program.sources.clone();
        zone_alloc::compiler_with(|| for path in included {
            let Ok(Some(bytes)) = pinned.text(&path) else { continue };
            program.sources = Arc::new(program.sources.overlay(&path, bytes));
        });
        let checked = recipe.check_demand_inputs(program, crates);
        program.sources = own;
        checked
    }

    fn path(&self, name: &str) -> Result<String, String> {
        self.anchors.unanchored(name).map(|p| crate::vfs::normalize_path(&p)).ok_or_else(|| "missing CodeDB source anchor".into())
    }

    fn scan(&self, sources: &SourceRegistry, instance: u32, path: &str, expected: Digest32, editing: bool)
        -> Result<(Arc<SourceFile>, Arc<SourceScan>), String> {
        // An overlay can replace the source of several file instances.
        // Never consult or publish generation entries through that registry.
        let shared = std::ptr::eq(sources, self.sources.as_ref());
        if shared {
            if let Some(scan) = self.scans.get(&instance) {
                if let Some(source) = scan.source.upgrade() { return Ok((source, scan)); }
            }
        }
        if !editing { self.restore_source(path)?; }
        let source = zone_alloc::compiler_with(|| sources.get(sources.source_id(path)))?;
        if !editing {
            #[cfg(test)]
            self.source_checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if Digest32(relax_base::sha256::sha256(&source.src)) != expected {
                return Err(format!("source revision unavailable for {path}, restart required"));
            }
        }
        let scan = zone_alloc::compiler_with(|| {
            let scan = Arc::new(SourceScan { source: Arc::downgrade(&source), declarations: Default::default() });
            if !shared { return scan; }
            // Mapping an identical snapshot can retire a SourceFile. Its
            // replacement has just passed the same digest check.
            self.scans.put_unless(instance, scan, |old| old.source.strong_count() != 0);
            self.scans.get(&instance).unwrap()
        });
        Ok((source, scan))
    }

    fn declarations<'a>(&self, source: &SourceFile, scan: &'a SourceScan, edition: u16, aliases: &BTreeSet<String>) -> Result<&'a Declarations, String> {
        if let Some(decl) = scan.declarations.get() { return Ok(decl); }
        #[cfg(test)]
        self.skeletons.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let decl = Declarations::new(&source.src, edition, aliases)?;
        Ok(scan.declarations.get_or_init(|| decl))
    }

    /// Reads, checks and lexes the files of a selection's next round on the pool, and indexes the
    /// crates in `views` whose impls they reach. The walk opens every one of them and meets there
    /// what fails here.
    fn scan_ahead(&self, round: &[u32], views: &BTreeSet<u32>) {
        let files: Vec<_> = round.iter().copied().filter(|f| !self.scans.contains_key(f)).collect();
        if files.len() < 2 { return; }
        let root = self.reader.root();
        let mut crates: Vec<_> = files.iter().filter_map(|&f| root.files.owner(f)).collect();
        crates.sort_unstable();
        crates.dedup();
        crate::lint::par_each(&crates, |&k| { let _ = self.files(k); });
        crate::lint::par_each(&files, |&f| -> Result<(), String> {
            let k = root.files.owner(f).ok_or("unknown CodeDB file")?;
            let meta = self.reader.crate_meta(k).map_err(diagnostic)?;
            let file = meta.files.get(&f).ok_or("missing CodeDB file")?;
            let (source, scan) = self.scan(&self.sources, f, &self.path(&file.path)?, file.source, false)?;
            self.declarations(&source, &scan, root.recipe.crates[k as usize].edition, &self.files(k)?.aliases).map(|_| ())
        });
        let unread = |k: &u32| self.indexes[*k as usize].get().is_none();
        let (mut impls, mut named) = (BTreeSet::new(), BTreeSet::new());
        for &f in &files {
            let Some((k, index)) = root.files.owner(f).and_then(|k| Some((k, self.files(k).ok()?))) else { continue };
            for key in index.subjects.get(&f).into_iter().flatten() {
                impls.extend(root.impl_crates.get(key).into_iter().flatten().filter(|k| unread(k)));
            }
            let scan = self.scans.get(&f);
            let Some(decl) = scan.as_ref().and_then(|s| s.declarations.get()) else { continue };
            named.extend(root.recipe.crates[k as usize].deps.iter().filter(|(alias, _)| decl.dependencies.contains_key(alias.as_str()))
                .filter_map(|(_, name)| dependency(k, name, &root.recipe.crates).ok()).filter(unread));
        }
        named.extend(impls.into_iter().filter(|&k| views.iter().any(|&v| self.reader.sees(v, k) == Some(true))));
        crate::lint::par_each(&named.into_iter().collect::<Vec<_>>(), |&k| { let _ = self.files(k); });
    }

    fn loader(self: &Arc<Self>) -> FileLoader {
        let inputs = self.clone();
        Arc::new(move |revision, file| {
            let path = inputs.path(&file.path).map_err(|_| ReadError::InvalidMetadata)?;
            let sources = inputs.sources.clone();
            let saved = inputs.clone();
            let load = inputs.clone();
            Ok(scoped_file(revision, move |_| {
                worker().map_err(|_| ReadError::InvalidMetadata)?;
                saved.restore_source(&path).map_err(|_| ReadError::RevisionUnavailable(revision))?;
                zone_alloc::compiler_with(|| sources.get(sources.source_id(&path)))
                    .map(|s| s.src.to_vec()).map_err(|_| ReadError::RevisionUnavailable(revision))
            }, move |scope, _| {
                let _missing = Missing::save();
                let replay = crate::pmhost::ReplayScope::enter();
                let _included = load.sources.replay();
                let parse = |message| ReadError::Parse { offset: 0, message };
                let mut local = load.collect(&replay, scope, revision, None, None, &[]).map_err(parse)?;
                load.check_reads(&mut local.program, &local.crates).map_err(|e| parse(diagnostic(e)))?;
                replay.validate().map_err(parse)?;
                let at = local.files.iter().position(|&i| i == revision.instance).ok_or(ReadError::InvalidMetadata)?;
                let parsed = local.program.files.swap_remove(at);
                drop(local);
                Arc::try_unwrap(parsed).map_err(|_| ReadError::InvalidMetadata)
            }))
        })
    }

    fn collect(&self, replay: &ReplayScope, scope: &LoadScope<'_>, revision: FileRevision, name: Option<&str>, edit: Option<&SourceEdit>,
        argument_files: &[u32]) -> Result<Collected, String> {
        self.check_producers()?;
        let load = replay.load(&self.session);
        let (result, failures) = crate::macro_reg::capture_derive_failures(|| {
            zone_alloc::with_transient_job("CodeDB selection", self.session.runtime.burst_arena, || {
                let selection = Selection::build(self, scope, revision, name, edit, argument_files, None)?;
                // The Program retains its source context, files and interner.
                // Keep the walk and token lists entirely inside this job.
                let load = Some(load).filter(|_| selection.instances.len() >= POOLED_LOAD);
                zone_alloc::compiler_with(|| selection.collect(self, load.as_ref(), scope, edit))
            })
        });
        if let Some(failure) = failures.first() { return Err(failure.msg.clone()); }
        result
    }
}

/// A carried frontend demand plan keeps deferred modules out of both the
/// scanner and parser. Crate ordinals here always belong to the immutable root.
pub(crate) struct Selection {
    sources: Arc<SourceRegistry>,
    crates: BTreeMap<u32, Arc<CrateMeta>>,
    reached: BTreeSet<(u32, String)>,
    instances: BTreeSet<u32>,
    base_files: usize,
}

struct SourceScan {
    source: std::sync::Weak<SourceFile>,
    declarations: std::sync::OnceLock<Declarations>,
}

/// Indexed lazily per crate in the pinned generation. Local references can
/// start in any scope. Dependency paths start at the dependency's root.
struct CrateFiles {
    root: u32,
    root_module: u32,
    aliases: BTreeSet<String>,
    local: BTreeMap<String, Vec<u32>>,
    value_files: BTreeMap<u32, Vec<String>>,
    modules: BTreeMap<u32, Vec<u32>>,
    subjects: BTreeMap<u32, Vec<ImplKey>>,
    impls: BTreeMap<ImplKey, Vec<SelectImpl>>,
}

/// An impl's definitions by number: every selection asks them again.
struct SelectImpl {
    /// None: the crate does not define it.
    file: Option<u32>,
    /// The members of an inherent impl, which their names select. None: a trait's.
    items: Option<Box<[Option<u32>]>>,
}

impl CrateFiles {
    fn root_file(meta: &CrateMeta, c: &PreCrate) -> Result<u32, String> {
        meta.files.iter().find_map(|(&id, f)| (f.path == c.root).then_some(id))
            .ok_or_else(|| "missing CodeDB root file".into())
    }

    fn new(reader: &CodeDbReader, k: u32) -> Result<Self, String> {
        let meta = reader.crate_meta(k).map_err(diagnostic)?;
        let root = reader.root();
        let c = &root.recipe.crates[k as usize];
        let first = Self::root_file(&meta, c)?;
        let root_module = reader.resolve_from(k, &meta.files[&first].module).map_err(diagnostic)?;
        let mut aliases = BTreeSet::new();
        for (alias, name) in &c.deps {
            if dependency(k, name, &root.recipe.crates)? != k { aliases.insert(alias.clone()); }
        }
        let mut files = Self { root: first, root_module, aliases, local: BTreeMap::new(), modules: BTreeMap::new(),
            subjects: BTreeMap::new(), impls: BTreeMap::new(), value_files: BTreeMap::new() };
        for header in meta.impls.values() {
            let define = |path| reader.resolve_from(k, path).ok().filter(|id| meta.definitions.contains_key(id));
            let items = header.trait_ref.is_none().then(|| header.items.iter().map(|item| define(&item.definition)).collect());
            let file = define(&header.definition).map(|id| meta.definitions[&id].file);
            files.impls.entry(header.key()).or_default().push(SelectImpl { file, items });
        }
        for (&f, file) in &meta.files {
            let module = reader.resolve_from(k, &file.module).map_err(diagnostic)?;
            let row = meta.definitions.get(&module).ok_or("missing file module")?;
            files.local.entry(row.name.clone()).or_default().push(f);
            files.modules.entry(module).or_default().push(f);
            // The lazy loader defers imports from skipped modules. A leaf
            // with only ordinary functions and constants cannot affect trait
            // scope, macro lookup, destructors or the visible set of impls.
            let scope = meta.modules.get(&row.sub).ok_or("missing CodeDB file scope")?;
            if !meta.unstated.contains(&module)
                && scope.globs.is_empty() && scope.anon_traits.is_empty()
                && scope.bindings.iter().all(|b| b.import_flags == 0) {
                files.value_files.insert(f, Vec::new());
            }
        }
        // Built-in receivers have no nominal definition file to pull their
        // inherent impls into the selection. They are part of core's scope.
        if c.name == "core" {
            let keys = files.subjects.entry(first).or_default();
            for header in meta.impls.values() {
                if header.trait_ref.is_none() && matches!(header.receiver, Receiver::Primitive { .. }
                    | Receiver::Slice | Receiver::Str | Receiver::Array | Receiver::Pointer) {
                    let key = ImplKey::Inherent { head: header.receiver.clone() };
                    if !keys.contains(&key) { keys.push(key); }
                }
            }
        }
        for (&d, row) in &meta.definitions {
            if !matches!(row.kind, DefKind::Fn | DefKind::Const) || meta.unstated.contains(&d) {
                files.value_files.remove(&row.file);
            } else if !matches!(row.visibility, super::Visibility::Restricted { .. }) {
                // Private helpers of a leaf cannot be named by a sibling.
                if let Some(names) = files.value_files.get_mut(&row.file) { names.push(row.name.clone()); }
            }
            if !root.impl_subjects.contains_key(&d) { continue; }
            let key = match row.kind {
                DefKind::Trait => {
                    let dyn_key = ImplKey::Inherent { head: Receiver::Dyn { principal: row.path.clone() } };
                    if root.impl_crates.contains_key(&dyn_key) {
                        files.subjects.entry(row.file).or_default().push(dyn_key);
                    }
                    ImplKey::Trait { definition: row.path.clone() }
                }
                DefKind::Struct | DefKind::Union | DefKind::Enum => ImplKey::Inherent { head: Receiver::Adt { def: row.path.clone() } },
                _ => continue,
            };
            files.subjects.entry(row.file).or_default().push(key);
        }
        Ok(files)
    }

    fn select_file(&self, file: u32, values: &mut Names, todo: &mut Vec<u32>) {
        if let Some(names) = self.value_files.get(&file).filter(|v| !v.is_empty()) {
            for name in names {
                if values.demand(name, file, todo) { break; }
            }
        } else {
            todo.push(file);
        }
    }

    /// An implicit scope is not a use of every re-export in core. Check all
    /// recorded editions and their globs, keeping incomplete scopes eager.
    fn uses_prelude(reader: &CodeDbReader, k: u32, meta: &CrateMeta, root: u32,
        names: &HashSet<String>) -> Result<bool, String> {
        let mut todo = vec![root];
        let mut seen = BTreeSet::new();
        while let Some(id) = todo.pop() {
            if !seen.insert(id) { continue; }
            let Some(row) = meta.definitions.get(&id) else { return Ok(true); };
            if row.kind != DefKind::Mod || meta.unstated.contains(&id) { return Ok(true); }
            let module = meta.modules.get(&row.sub).ok_or("missing CodeDB prelude module")?;
            for b in &module.bindings {
                if id != root && names.contains(&b.name) { return Ok(true); }
                let child = if id == root { b.name == "prelude" } else { b.name.starts_with("rust_") };
                if child && b.namespace == super::Namespace::Type {
                    todo.push(reader.resolve_from(k, &b.target).map_err(diagnostic)?);
                }
            }
            for (target, _) in &module.globs {
                todo.push(reader.resolve_from(k, target).map_err(diagnostic)?);
            }
        }
        Ok(false)
    }

    /// A path rooted at `crate` or an extern alias has a known starting
    /// module. Follow recorded edges, including renames and globs, without
    /// pulling in every similarly named module in other branches of the tree.
    fn follow(inputs: &Inputs, mut work: Vec<(u32, &str)>,
        local: Option<u32>, visited: &mut HashSet<(u32, String, bool)>, values: &mut Names, todo: &mut Vec<u32>) -> Result<(), String> {
        let reader = &inputs.reader;
        while let Some((id, path)) = work.pop() {
            // Primitives have no owning segment and cannot contain modules.
            if (id as usize) < crate::program::PRIMS.len() { continue; }
            let k = reader.root().definitions.owner(id).ok_or("missing CodeDB path owner")?;
            let own = local == Some(k);
            if !visited.insert((id, path.to_owned(), own)) { continue; }
            let meta = reader.crate_meta(k).map_err(diagnostic)?;
            let def = meta.definitions.get(&id).ok_or("missing CodeDB path component")?;
            if def.kind != DefKind::Mod { continue; }
            if path.is_empty() {
                let files = inputs.files(k)?;
                if let Some(found) = files.modules.get(&id) {
                    for &file in found { files.select_file(file, values, todo); }
                } else { todo.push(def.file); } // inline module
                continue;
            }
            let (name, rest) = path.split_once("::").unwrap_or((path, ""));
            let module = meta.modules.get(&def.sub).ok_or("missing CodeDB module")?;
            if module.definition != id { return Err("CodeDB module owner mismatch".into()); }
            // The writer sorts bindings by namespace and name.
            let hit = module.bindings.binary_search_by(|b| b.namespace.cmp(&super::Namespace::Type)
                .then_with(|| b.name.as_str().cmp(name)));
            if let Ok(i) = hit {
                let binding = &module.bindings[i];
                if own || binding.visibility == super::Visibility::Public {
                    work.push((reader.resolve_from(k, &binding.target).map_err(diagnostic)?, rest));
                }
            } else {
                for (target, visibility) in &module.globs {
                    if own || *visibility == super::Visibility::Public {
                        work.push((reader.resolve_from(k, target).map_err(diagnostic)?, path));
                    }
                }
            }
        }
        Ok(())
    }
}

/// A use can precede its declaration or vice versa. Match inherent members
/// by name (including through autoderef), without guessing receiver types.
#[derive(Default)]
struct Names {
    names: HashSet<String>,
    pending: HashMap<String, Vec<u32>>,
    opaque: bool,
}

impl Names {
    fn scan<'a>(&mut self, names: impl Iterator<Item = &'a str>, opaque: bool, todo: &mut Vec<u32>) {
        if self.opaque { return; }
        if opaque {
            self.opaque = true;
            for files in std::mem::take(&mut self.pending).into_values() { todo.extend(files); }
            return;
        }
        for name in names {
            if !self.names.contains(name) {
                self.names.insert(name.to_owned());
                if let Some(files) = self.pending.remove(name) { todo.extend(files); }
            }
        }
    }

    fn demand(&mut self, name: &str, file: u32, todo: &mut Vec<u32>) -> bool {
        if self.opaque || self.names.contains(name) {
            todo.push(file);
            return true;
        }
        self.pending.entry(name.to_owned()).or_default().push(file);
        false
    }

    fn select_impls(&mut self, inputs: &Inputs, key: &ImplKey, visible: impl Fn(u32) -> bool, todo: &mut Vec<u32>) -> Result<(), String> {
        let reader = &inputs.reader;
        for &krate in reader.root().impl_crates.get(key).into_iter().flatten() {
            if !visible(krate) { continue; }
            let index = inputs.files(krate)?;
            let meta = reader.crate_meta(krate).map_err(diagnostic)?;
            for imp in index.impls.get(key).ok_or("missing CodeDB impl directory")? { self.select(&meta, imp, todo)?; }
        }
        Ok(())
    }

    fn select(&mut self, meta: &CrateMeta, imp: &SelectImpl, todo: &mut Vec<u32>) -> Result<(), String> {
        let file = imp.file.ok_or("missing CodeDB impl definition")?;
        // A reached trait needs all its candidates, including negative and
        // blanket impls. Imports can make methods visible without naming them.
        let Some(items) = imp.items.as_ref().filter(|_| !self.opaque) else {
            todo.push(file);
            return Ok(());
        };
        for item in items {
            let row = item.and_then(|id| meta.definitions.get(&id)).ok_or("missing CodeDB impl definition")?;
            if self.demand(&row.name, file, todo) { break; }
        }
        Ok(())
    }
}

impl Selection {
    fn build(inputs: &Inputs, scope: &LoadScope<'_>, revision: FileRevision, name: Option<&str>, edit: Option<&SourceEdit>,
        argument_files: &[u32], batch_views: Option<&BTreeSet<u32>>) -> Result<Self, String> {
        let reader = &inputs.reader;
        let root = reader.root();
        let mut selected = Self { sources: inputs.sources.clone(), crates: BTreeMap::new(),
            reached: BTreeSet::new(), instances: BTreeSet::new(), base_files: 0 };
        let mut todo = vec![revision.instance];
        todo.extend_from_slice(argument_files);
        let own_views;
        let views = if let Some(views) = batch_views { views } else {
            own_views = todo.iter().map(|&f| root.files.owner(f).ok_or("unknown file instance")).collect::<Result<BTreeSet<_>, _>>()?;
            &own_views
        };
        let mut visited = HashSet::default();
        let mut members = Names { opaque: name.is_none() || edit.is_some(), ..Names::default() };
        let mut values = Names { opaque: members.opaque, ..Names::default() };
        let mut implicit_core = None;
        let mut needs_lang_items = !argument_files.is_empty();
        // The files a round reaches are the next one's: what is selected does not depend on the
        // order in a round, and its files can be read and lexed together.
        let mut round = Vec::new();
        // A whole file's closure reaches nearly every crate it sees. Read them together.
        if members.opaque && edit.is_none() {
            let seen: Vec<_> = (0..root.recipe.crates.len() as u32).filter(|&k| views.iter().any(|&v| reader.sees(v, k) == Some(true))).collect();
            if seen.len() >= POOLED_CRATES { crate::lint::par_each(&seen, |&k| { let _ = inputs.files(k); }); }
        }
        loop {
            if round.is_empty() {
                round = std::mem::take(&mut todo);
                round.sort_unstable();
                round.dedup();
                round.retain(|f| !selected.instances.contains(f));
                if edit.is_none() { inputs.scan_ahead(&round, views); }
            }
            let implicit = round.is_empty();
            let Some(instance) = round.pop().or_else(|| implicit_core.take()) else { break; };
            if !selected.instances.insert(instance) { continue; }
            scope.check().map_err(diagnostic)?;
            let k = root.files.owner(instance).ok_or("unknown CodeDB file")?;
            let c = &root.recipe.crates[k as usize];
            let meta = reader.crate_meta(k).map_err(diagnostic)?;
            let file = meta.files.get(&instance).ok_or("missing CodeDB file")?;
            if selected.crates.insert(k, meta.clone()).is_none() && file.path != c.root {
                todo.push(CrateFiles::root_file(&meta, c)?);
            }
            let module = reader.resolve_from(k, &file.module).map_err(diagnostic)?;
            let owner = meta.definitions.get(&module).ok_or("missing file module")?;
            todo.push(owner.file);
            let path = inputs.path(&file.path)?;
            if instance == revision.instance && revision.source_sha256 != file.source.0 {
                return Err("CodeDB file revision changed".into());
            }
            let editing = edit.filter(|_| instance == revision.instance);
            if let Some(edit) = editing {
                selected.sources = zone_alloc::compiler_with(|| Arc::new(inputs.sources.overlay(&path, edit.bytes.clone())));
            }
            let (source, scan) = inputs.scan(&selected.sources, instance, &path, file.source, editing.is_some())?;
            selected.reached.insert((k, path));
            // Only a root reached solely through the implicit extern prelude
            // can be kept as a shell. Explicit paths and impls always win.
            if implicit && !needs_lang_items && !members.opaque && members.names.is_empty()
                && !CrateFiles::uses_prelude(reader, k, &meta, module, &values.names)? { continue; }
            let files = inputs.files(k)?;
            let decl = inputs.declarations(&source, &scan, c.edition, &files.aliases)?;
            let body = match name.filter(|_| instance == revision.instance) {
                Some(owner) => decl.body(&source.src, c.edition, owner, &files.aliases)?,
                None => SourcePaths::default(),
            };
            needs_lang_items |= decl.lang_items || body.lang_items || meta.replay.contains_key(&instance);
            members.scan(decl.members.iter().map(AsRef::as_ref).chain(body.members.iter().copied()), body.opaque, &mut todo);
            values.scan(decl.values.iter().map(AsRef::as_ref).chain(body.values.iter().copied()), body.opaque, &mut todo);
            for name in decl.local.iter().map(AsRef::as_ref).chain(body.local.iter().copied()) {
                for &f in files.local.get(name).into_iter().flatten() {
                    files.select_file(f, &mut values, &mut todo);
                }
            }
            let root_module = files.root_module;
            let paths = |alias: &str| decl.dependencies.get(alias).into_iter().chain(body.dependencies.get(alias));
            let work = paths("crate").flatten().map(|p| (root_module, p.as_str())).collect();
            CrateFiles::follow(inputs, work, Some(k), &mut visited, &mut values, &mut todo)?;
            // Index once per crate instead of rescanning and cloning every
            // header for each subject encountered in a signature.
            for key in files.subjects.get(&instance).into_iter().flatten() {
                members.select_impls(inputs, key, |k| views.iter().any(|&v| reader.sees(v, k) == Some(true)), &mut todo)?;
            }
            for (alias, name) in &c.deps {
                // Every crate sees core's edition prelude without a written core:: path.
                let prelude = name == "core" && file.path == c.root;
                let mut modules = paths(alias).peekable();
                let explicit = modules.peek().is_some();
                if !prelude && !explicit { continue; }
                let dep = dependency(k, name, &root.recipe.crates)?;
                if dep == k { continue; }
                if prelude && !explicit {
                    // A plain scalar demand never needs an index over core's impls.
                    if implicit_core.is_none() && !selected.crates.contains_key(&dep) {
                        let meta = reader.crate_meta(dep).map_err(diagnostic)?;
                        implicit_core = Some(CrateFiles::root_file(&meta, &root.recipe.crates[dep as usize])?);
                    }
                    continue;
                }
                let files = inputs.files(dep)?;
                todo.push(files.root);
                let work = modules.flatten().map(|p| (files.root_module, p.as_str())).collect();
                CrateFiles::follow(inputs, work, None, &mut visited, &mut values, &mut todo)?;
            }
        }
        Ok(selected)
    }

    fn collect(self, inputs: &Inputs, load: Option<&ReplayLoad<'_>>, scope: &LoadScope<'_>, edit: Option<&SourceEdit>) -> Result<Collected, String> {
        let mut program = Program::new(&inputs.session);
        let mut crates = Vec::new();
        let files = self.append(inputs, load, scope, edit, &mut program, &mut crates)?;
        Ok(Collected { program, crates, files })
    }

    /// With `load`, its parse workers take the files.
    fn append(self, inputs: &Inputs, load: Option<&ReplayLoad<'_>>, scope: &LoadScope<'_>, edit: Option<&SourceEdit>,
        program: &mut Program, crates: &mut Vec<u32>) -> Result<Vec<u32>, String> {
        let recipe = &inputs.reader.root().recipe;
        let session = load.map_or(&inputs.session, ReplayLoad::session);
        let old_files = program.files.len();
        let first = crates.len();
        let mut local_ids: BTreeMap<_, _> = crates.iter().enumerate().map(|(i, &k)| (k, i as u32)).collect();
        for &k in self.crates.keys() {
            local_ids.entry(k).or_insert_with(|| { crates.push(k); (crates.len() - 1) as u32 });
        }
        let mut pre = Vec::new();
        let mut plan = preload::DemandImage::default();
        let mut edges = Vec::new();
        for (i, &k) in crates.iter().enumerate().skip(first) {
            let c = &recipe.crates[k as usize];
            let mut deps = Vec::new();
            let mut local = Vec::new();
            for (alias, name) in &c.deps {
                let d = dependency(k, name, &recipe.crates)?;
                if let Some(&index) = local_ids.get(&d) {
                    deps.push((alias.clone(), name.clone()));
                    local.push((program.syms.intern(alias), index));
                }
            }
            edges.push(local);
            let cfg = crate::cfg::CfgSet { session: session.clone(), set: c.cfg.iter().cloned().collect() };
            for input in c.probes.keys().filter(|p| p.kind == InputKind::Source) {
                let path = inputs.path(&input.name)?;
                if self.reached.contains(&(k, path.clone())) { plan.reached.insert((i, path.clone())); }
                plan.files.push(preload::FileIndex { ci: i, path, module: String::new(), names: Default::default(),
                    glob_names: Default::default(), impls: vec![], blankets: Default::default(), force: false });
            }
            let node = preload::PreCrate { name: c.name.clone(), root: inputs.path(&c.root)?, edition: c.edition, cfg,
                image_deps: c.image_deps.iter().filter_map(|d| local_ids.get(d)?.checked_sub(first as u32).map(|id| id as usize)).collect(),
                image_dep_names: deps.clone(), deps, proc_macro: c.proc_macro, is_bin: c.is_bin, harness: c.harness };
            let env = inputs.envs.get(&CrateLogicalId(c.id.logical));
            let vars = c.probes.iter().filter(|(p, _)| p.kind == InputKind::Environment);
            let digest = |v: &str| Digest32(relax_base::sha256::sha256(v.as_bytes()));
            if vars.clone().any(|(p, expected)| env.and_then(|e| e.get(&p.name)).map(digest) != *expected)
                || env.is_some_and(|e| e.vars().count() != vars.filter(|(_, h)| h.is_some()).count()) {
                return Err("unavailable CodeDB crate environment".into());
            }
            if let Some(env) = env { program.set_crate_env(node.key(), env.clone()); }
            pre.push(node);
        }
        if !inputs.session.options.rs_lazy || inputs.session.runtime.lazy_verify {
            return Err("CodeDB demand requires lazy source selection".into());
        }
        if !pre.is_empty() {
            let contexts = crate::source_context::Context::for_crates(&pre, self.sources, &inputs.session);
            for (ctx, &k) in contexts.iter().zip(&crates[first..]) {
                // Capture and subsequent lookups must use the cold compiler's
                // selection, not the smaller set this particular demand reached.
                ctx.restore_fingerprint(inputs.reader.root().selections[k as usize]);
            }
            // Preload only the suffix, but keep the earlier crates in the
            // plan. Opening a deferred module there must still defer its
            // unselected children after another crate has been appended.
            let plan = if first == 0 {
                preload::DemandPlan::carried(&pre, contexts, Arc::new(plan))
            } else {
                let prior = program.demand_plan.as_ref().ok_or("missing CodeDB demand plan")?;
                let mut all = prior.crates().to_vec();
                let mut ctx = prior.contexts().to_vec();
                if all.len() != first { return Err("invalid CodeDB demand plan prefix".into()); }
                all.extend_from_slice(&pre);
                ctx.extend(contexts);
                for (c, &k) in all[first..].iter_mut().zip(&crates[first..]) {
                    c.image_deps = recipe.crates[k as usize].image_deps.iter()
                        .filter_map(|d| local_ids.get(d).map(|&id| id as usize)).collect();
                }
                plan.files.extend_from_slice(&prior.image.files);
                plan.reached.extend(prior.image.reached.iter().cloned());
                plan.reached.extend(self.reached.iter().map(|(k, p)| (local_ids[k] as usize, p.clone())));
                preload::DemandPlan::carried(&all, ctx, Arc::new(plan))
            };
            program.preload_images_bounded(pre.clone(), None, load.is_none(), Some(Arc::new(plan)));
        }
        // A newly resident dependency is visible to every existing caller,
        // including crates outside the current body's selection.
        if first != crates.len() {
            for (i, &k) in crates[..first].iter().enumerate() {
                for (name, target) in &recipe.crates[k as usize].deps {
                    let dep = dependency(k, target, &recipe.crates)?;
                    let Some(&local) = local_ids.get(&dep) else { continue };
                    if local as usize >= first { program.crates[i].deps.push((program.syms.intern(name), local)); }
                }
            }
        }
        for (c, deps) in pre.into_iter().zip(edges) {
            scope.check().map_err(diagnostic)?;
            let start = program.files.len();
            let loaded = program.load_crate_deferred(&c.name, &c.root, c.edition, c.cfg, deps);
            jit_obs().inc_files_parsed((program.files.len() - start) as u64);
            let krate = loaded?;
            if c.name == "core" { program.prelude_crate = Some(krate); }
            let info = &mut program.crates[krate as usize];
            info.is_bin = c.is_bin;
            info.harness = c.harness;
            info.proc_macro = c.proc_macro;
        }
        if program.files.len() != old_files { program.resolve_imports(); }
        let (first_file, first_def) = (program.files.len() as u32, program.defs.len());
        loop {
            let mut pending: Vec<_> = program.skipped_files.iter().filter_map(|(&m, (path, _, _))| {
                let k = crates[program.mods[m as usize].krate as usize];
                self.reached.contains(&(k, crate::vfs::normalize_path(path))).then_some(m)
            }).collect();
            if pending.is_empty() { break; }
            pending.sort_unstable();
            let start = program.files.len();
            for m in pending { program.load_deferred_module(m)?; }
            jit_obs().inc_files_parsed((program.files.len() - start) as u64);
        }
        // A newly loaded impl needs its trait-item links before Tcx can
        // answer projections, even when no new crate was added.
        program.link_deferred_modules(first_file, first_def);
        if !program.errors.is_empty() { return Err(diagnostic(&program.errors)); }
        // A new specialization can reuse every resident file. Avoid hashing
        // the program's authored sources again while holding the front lock.
        if program.files.len() == old_files { return Ok(Vec::new()); }
        let mut files = Vec::new();
        let mut occurrences = BTreeMap::new();
        let mut replays = Vec::new();
        for (f, row) in crate::front::file_manifest(program).into_iter().enumerate().skip(old_files) {
            let k = crates[program.file_crate[f] as usize];
            let meta = &self.crates[&k];
            let path = crate::vfs::normalize_path(&program.file_paths[f]);
            let module = row.module.ok_or("missing module for demanded file")?;
            let owner = program.mods[module as usize].def;
            let key = DefPathId::of(&program, CrateLogicalId(meta.id.logical), owner, &inputs.anchors)?;
            let at = occurrences.entry((k, path.clone(), key.clone())).or_insert(0);
            let (&instance, file) = meta.files.iter().find(|(_, file)| file.occurrence == *at
                && &*file.module.0 == key.bytes() && inputs.path(&file.path).as_ref() == Ok(&path))
                .ok_or("uncertified CodeDB file instance")?;
            *at += 1;
            if !self.reached.contains(&(k, path)) {
                return Err(format!("unexpected file outside CodeDB demand in crate {k}: {}", program.file_paths[f]));
            }
            if let Some(edit) = edit.filter(|e| e.base.instance == instance) {
                if row.source != relax_base::sha256::sha256(&edit.bytes) { return Err("edit revision changed".into()); }
            } else {
                if row.source != file.source.0 { return Err("source changed during CodeDB collection".into()); }
                replays.push((meta, instance, &program.files[f]));
            }
            files.push(instance);
        }
        // Each file's text and expansions are hashed again, apart from every other's.
        for expansions in crate::lint::par_each(&replays, |(meta, instance, file)| meta.verify_replay(*instance, file)) {
            jit_obs().inc_expansions_replayed(expansions.map_err(diagnostic)?);
        }
        Ok(files)
    }
}

#[derive(Default)]
struct SourcePaths<'a> {
    local: BTreeSet<&'a str>,
    dependencies: BTreeMap<&'a str, BTreeSet<String>>,
    members: BTreeSet<&'a str>,
    values: BTreeSet<&'a str>,
    lang_items: bool,
    opaque: bool,
}

impl<'a> SourcePaths<'a> {
    fn scan(&mut self, text: &'a str, tokens: &[lexer::Tok], aliases: &BTreeSet<String>) {
        let mut path = Vec::new();
        let mut groups = Vec::new();
        let mut in_use = false;
        for (i, pair) in tokens.windows(2).enumerate() {
            let kind = pair[0].kind;
            if kind == T::PathSep { continue; }
            let prev = if i == 0 { T::Eof } else { tokens[i - 1].kind };
            // Keep the implicit prelude for non-scalar operations. Even a
            // local closure call needs the Fn traits. Only the parentheses
            // declaring a function's parameters are unambiguously harmless.
            self.lang_items |= matches!(kind, T::KwStruct | T::KwEnum | T::KwType | T::KwTrait | T::KwImpl
                | T::KwDyn | T::KwWhere | T::KwFor | T::KwTry | T::KwAsync | T::KwAwait | T::KwYield
                | T::KwBox | T::KwRef | T::And | T::AndAnd | T::Str | T::RawStr | T::ByteStr | T::CStr
                | T::Question | T::DotDot | T::DotDotEq | T::DotDotDot | T::OpenBracket | T::Lt)
                || kind == T::KwUse && !matches!(pair[1].kind, T::KwCrate | T::KwSelfValue | T::KwSuper)
                || kind == T::OpenParen && !(i >= 2 && tokens[i - 2].kind == T::KwFn && prev.is_ident_like());
            // An import binds a name without using it. Retain the source
            // of a rename since subsequent uses can have a different name.
            if kind == T::KwUse && pair[1].kind != T::Lt { in_use = true; }
            if kind == T::Semi { in_use = false; }
            if matches!(kind, T::Ident | T::RawIdent) && !matches!(prev, T::KwMod | T::KwFn | T::KwConst | T::Dot)
                && (!in_use || pair[1].kind == T::KwAs) {
                self.values.insert(pair[0].text(text).trim_start_matches("r#"));
            }
            if !in_use && matches!(prev, T::Dot | T::PathSep) && kind.is_ident_like() {
                self.members.insert(pair[0].text(text).trim_start_matches("r#"));
            }
            // A grouped import retains its prefix across sibling paths.
            if kind == T::OpenBrace && prev == T::PathSep {
                groups.push(path.len());
                continue;
            }
            if kind == T::CloseBrace { groups.pop(); }
            let import = prev == T::KwUse || prev == T::KwCrate && i >= 2 && tokens[i - 2].kind == T::KwExtern;
            let child = !path.is_empty() && matches!(prev, T::PathSep | T::OpenBrace | T::Comma);
            let segment = matches!(kind, T::Ident | T::RawIdent | T::KwCrate | T::KwSuper | T::KwSelfValue | T::KwSelfType);
            if segment && (pair[1].kind == T::PathSep || import || child) {
                let part = pair[0].text(text).trim_start_matches("r#");
                path.push(part);
                if path[0] == "crate" || aliases.contains(path[0]) {
                    let modules = self.dependencies.entry(path[0]).or_default();
                    if path.len() > 1 { modules.insert(path[1..].join("::")); }
                } else if pair[1].kind == T::PathSep || import {
                    self.local.insert(part);
                }
                if pair[1].kind == T::PathSep { continue; }
            }
            path.truncate(groups.last().copied().unwrap_or(0));
        }
    }
}

/// Retain the derived names and byte ranges, never a skeleton or source text.
/// A body's names must not affect demand for a different owner in this file.
struct Declarations {
    local: Box<[Box<str>]>,
    members: Box<[Box<str>]>,
    values: Box<[Box<str>]>,
    dependencies: BTreeMap<Box<str>, BTreeSet<String>>,
    lang_items: bool,
    bodies: Box<[BodyRange]>,
}

#[derive(Clone, Copy)]
struct BodyRange {
    name: lexer::Span32,
    body: lexer::Span32,
}

impl BodyRange {
    fn name<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[self.name.lo as usize..self.name.hi as usize]
    }
}

impl Declarations {
    fn new(bytes: &[u8], edition: u16, aliases: &BTreeSet<String>) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(diagnostic)?;
        let mut tokens = Vec::new();
        lexer::lex_skeleton_into(bytes, edition, &mut tokens, None).map_err(diagnostic)?;
        let mut paths = SourcePaths::default();
        paths.scan(text, &tokens, aliases);
        let mut function = None;
        let mut bodies = Vec::new();
        for pair in tokens.windows(2) {
            if pair[0].kind == T::KwFn && pair[1].kind.is_ident_like() {
                let name = pair[1].text(text).trim_start_matches("r#");
                let hi = pair[1].hi;
                function = Some(lexer::Span32 { lo: hi - name.len() as u32, hi });
            }
            if pair[0].kind == T::LazyBody {
                if let Some(name) = function {
                    bodies.push(BodyRange { name, body: lexer::Span32 { lo: pair[0].lo, hi: pair[0].hi } });
                }
            }
        }
        bodies.sort_by_key(|b| b.name(bytes));
        // All scratch, including joined module paths, belongs to the job.
        // Copy only the projection into the generation's compiler arena.
        zone_alloc::compiler_with(|| {
            let names = |set: &BTreeSet<&str>| set.iter().map(|&s| Box::<str>::from(s)).collect();
            Ok(Self {
                local: names(&paths.local), members: names(&paths.members), values: names(&paths.values),
                dependencies: paths.dependencies.iter().map(|(&k, v)| (k.into(), v.clone())).collect(),
                lang_items: paths.lang_items, bodies: bodies.as_slice().into(),
            })
        })
    }

    fn body<'a>(&self, bytes: &'a [u8], edition: u16, owner: &str, aliases: &BTreeSet<String>) -> Result<SourcePaths<'a>, String> {
        let mut paths = SourcePaths::default();
        let first = self.bodies.partition_point(|b| b.name(bytes) < owner.as_bytes());
        let mut found = false;
        // Structural binding disambiguates same-named functions. Open all
        // matching holes conservatively, including raw identifiers.
        for range in &self.bodies[first..] {
            if range.name(bytes) != owner.as_bytes() { break; }
            found = true;
            let body = &bytes[range.body.lo as usize..range.body.hi as usize];
            let mut inner = Vec::new();
            lexer::lex_keep_shebang(body, edition, &mut inner).map_err(diagnostic)?;
            // A macro can introduce a method name absent from the source.
            paths.opaque |= inner.windows(2).any(|p| p[0].kind.is_ident_like() && p[1].kind == T::Not);
            paths.scan(std::str::from_utf8(body).map_err(diagnostic)?, &inner, aliases);
        }
        paths.opaque |= !found;
        Ok(paths)
    }
}

pub(super) fn dependency(k: u32, name: &str, crates: &[PreCrate]) -> Result<u32, String> {
    // A package's binary commonly imports its namesake library. Only
    // self aliases have no corresponding edge in the image graph.
    let c = &crates[k as usize];
    let mut matching = c.image_deps.iter().copied().filter(|&i| crates[i as usize].name == name);
    let Some(id) = matching.next() else {
        return if name == c.name { Ok(k) } else { Err("missing dependency in CodeDB recipe".into()) };
    };
    if matching.next().is_some() { return Err("ambiguous dependency in CodeDB recipe".into()); }
    Ok(id)
}

#[cfg(all(test, unix))]
mod pin_tests {
    use super::*;
    use std::os::unix::fs::{FileExt, MetadataExt};

    #[test]
    fn pinned_ranges_survive_the_writer_and_reject_corruption() {
        let pins = PinnedSources::default();
        let mut writer = pins.writer(&std::env::temp_dir());
        let original = b"fn a() {}";
        let digest = digest(original);
        writer.pin("a.rs", original, digest);
        writer.pin("b.rs", original, digest);
        writer.pin("changed.rs", b"fn b() {}", digest);
        drop(writer);
        let pins = pins.0.into_inner().unwrap();
        assert_eq!(pins.len(), 2);
        let SourceBlock::File { file, offset, len } = &pins["b.rs"].block else { panic!("no file pin") };
        let meta = file.metadata().unwrap();
        assert_eq!(meta.nlink(), 0);
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert!(*offset > 0);
        assert_eq!(pins["b.rs"].read().unwrap(), original);
        // A valid LZ4 block with the right length but different text.
        let other = relax_base::lz4::compress_block(b"fn b() {}");
        assert_eq!(other.len(), *len);
        file.write_all_at(&other, *offset).unwrap();
        assert!(pins["b.rs"].read().unwrap_err().contains("digest mismatch"));
        file.set_len(*offset).unwrap();
        assert!(pins["b.rs"].read().is_err());
        assert_eq!(pins["a.rs"].read().unwrap(), original);
    }

    #[test]
    fn pin_storage_failure_keeps_original_text_in_memory() {
        let dir = std::env::temp_dir();
        let pins = PinnedSources::default();
        let mut writer = pins.writer(&dir.join(format!("missing-{:x}", crate::pack::nonce())));
        let original = b"fn app() {}";
        let digest = digest(original);
        writer.pin("a.rs", original, digest);
        // The descriptor exists, but cannot take the write.
        writer.next = Some((Arc::new(std::fs::File::open(dir).unwrap()), 0));
        writer.pin("b.rs", original, digest);
        assert!(writer.next.is_none());
        drop(writer);
        let pins = pins.0.into_inner().unwrap();
        for path in ["a.rs", "b.rs"] {
            assert!(matches!(pins[path].block, SourceBlock::Memory(_)));
            assert_eq!(pins[path].read().unwrap(), original);
        }
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;
    use crate::codedb::{settle_declarations, write_generation, AppRecipe, GraphFacts, MemoryStore, SealedStore};
    use relax_pool_wire::{recipe::{AppKey, AppSeal}, SourceFence};
    use std::fmt::Write;

    /// A resumed front must repeat every number the retired one handed out: the workers of a load
    /// may finish its files in any order.
    #[test]
    fn a_load_numbers_alike_on_one_worker_and_on_many() {
        isolated_test!(a_load_numbers_alike_on_one_worker_and_on_many, cores = 4);
        const MODULES: usize = 24;
        crate::codedb::macro_replay::register_serde();
        let dir = std::env::temp_dir().join(format!("relax-codedb-load-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let mut root = String::from("#![no_std] pub struct Vec<T>(pub T);
            pub trait SerBin { fn ser_bin(&self, s: &mut Vec<u8>); }
            pub trait Read<T> { type Out; fn read(&self, t: T) -> Self::Out; }\n");
        let mut args = String::new();
        for i in 0..MODULES {
            writeln!(root, "pub mod m{i};").unwrap();
            write!(args, "a{i}: crate::m{i}::Cell{i}, ").unwrap();
            // The first files are the longest, so a later one is parsed before them.
            let filler: String = (0..(MODULES - i) * 8).map(|k| format!("pub fn filler{i}_{k}(x: [u8; {}]) -> u32 {{ {k} }}\n", k + 1)).collect();
            write(&format!("m{i}.rs"), &format!("
                use crate::{{SerBin, Vec}};
                macro_rules! made {{ ($name:ident) => {{ pub struct $name(pub [u16; {i}]); }} }}
                made!(Made{i});
                #[derive(SerBin)] pub struct Record{i} {{}}
                pub struct Cell{i}(pub Made{i});
                impl crate::Read<[u32; {i}]> for Cell{i} {{ type Out = (Made{i}, u{}); fn read(&self, t: [u32; {i}]) -> Self::Out {{ loop {{}} }} }}
                {filler}", [8, 16, 32, 64][i % 4]));
        }
        writeln!(root, "pub fn run({args}) -> u32 {{ 7 }}").unwrap();
        let mut options = crate::Session::default();
        options.options.ctfe = crate::options::Ctfe::Off;
        let mut p = Program::new(&Arc::new(options));
        let host = write("host.rs", "");
        let cfg = crate::cfg::CfgSet::host(&p.session, &[]);
        let derive = p.load_crate("makepad_micro_serde_derive", &host, 2021, cfg.clone(), Vec::new()).unwrap();
        let deps = vec![(p.crates[derive as usize].name, derive)];
        p.load_crate("example", &write("example.rs", &root), 2021, cfg, deps).unwrap();
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let mut t = Tcx::new();
        t.collect(&p);
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        p.crates[derive as usize].proc_macro = true;

        let hash = |byte| Digest32([byte; 32]);
        let seal = AppSeal {
            key: AppKey { app_id_digest: hash(1), target_triple_digest: hash(2), profile_digest: hash(3) },
            source_seal: hash(4), std_digest: hash(5), abi: hash(6), codegen_id: hash(7), host_provided_abi: hash(8),
            feature_flags: 0, profile_flags: 0, build_env_digest: hash(9),
        };
        let fence = SourceFence { sequence: 1, seal: seal.source_seal };
        let store = Arc::new(SealedStore::new(MemoryStore::new(Arc::new(std::sync::RwLock::new(fence))), seal, fence));
        settle_declarations(&p, &t);
        let recipe = AppRecipe::of_program(&p, &GraphFacts { root: p.crates.len() as u32 - 1, ..GraphFacts::default() }).unwrap();
        write_generation(&*store, &p, &t, recipe).unwrap();
        let run = (0..p.defs.len() as u32).map(DefId).find(|&d| p.syms.str(p.def(d).name) == "run").unwrap();
        let load = |single| {
            let front = DemandFront::open_embedded(store.clone(), &p.session, dir.to_str().unwrap(), "example").unwrap();
            let _single = crate::pmhost::SingleLoad::when(single);
            assert_eq!(crate::preload::jobs() == 1, single);
            jit_obs().reset();
            let roots = PoolRoots { owner: Some(run), ..Default::default() };
            let (program, types, _) = front.prepare_pool(None, roots, &AtomicBool::new(false)).unwrap();
            assert!(jit_obs().snapshot().counters.expansions_replayed >= MODULES as u64);
            (program, types, front.scan_counts())
        };
        let (program, types, scans) = load(true);
        assert!(program.files.len() > MODULES);
        let names = |p: &Program| p.syms.names().chain(p.syms.late_names()).map(|s| s.to_string()).collect::<Vec<_>>();
        let defs = |p: &Program| p.defs.iter().map(|d| (d.name, d.kind, d.file, d.krate, d.parent)).collect::<Vec<_>>();
        for _ in 0..3 {
            let (other, other_types, other_scans) = load(false);
            assert_eq!(names(&other), names(&program));
            assert!(defs(&other) == defs(&program));
            assert_eq!(other.file_paths, program.file_paths);
            assert_eq!(other.file_crate, program.file_crate);
            assert!(other_types.tys.is_prefix_of(&types.tys) && types.tys.is_prefix_of(&other_types.tys));
            assert_eq!(other_scans, scans);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
