//! What a producer of pool records and its receiver agree on: the identities of runtime entries,
//! providers, imports, files and crates, the proof of a sealed launch, and a desktop's seal. Both
//! sides compute each one here, so a name in a pack means what its reader takes it for.

use super::pool_cert::{Fact, FactEnv, ReadKind, Subject, key_of};
use super::pool_desktop::DesktopPool;
use super::pool_gc::GcPolicy;
pub use super::pool_live::PoolGenerationLease;
use super::pool_live::{store_env, LedgerCheck, LiveBatch, LiveChange, LiveSink, ReadFile, StoreLive, Stores};
use super::pool_pack::PoolOpError;
use super::pool_publish::{PoolBackend, PoolPublisher, PublishOutcome, PublishRequest};
use super::pool_record::FrozenImage;
use super::pool_identity::CrateLogicalId;
use super::{Cache, Mode};
use crate::dirs::Anchors;
use crate::program::{DefId, DefKind, Program};
use relax_pool_wire::{Digest32, NeverCancel, PoolError, PoolFile, SourceFence, record::TargetArch, recipe::{AppKey, AppSeal, pool_app_digest}};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Condvar, Mutex, MutexGuard};

/// `len` zeros, which the system has not backed with memory before they are touched if they are
/// many. None: there is no room.
pub(super) fn try_zeroed(len: usize) -> Option<Vec<u8>> {
    let layout = std::alloc::Layout::array::<u8>(len).ok()?;
    if len == 0 { return Some(Vec::new()); }
    // SAFETY: `layout` is not empty.
    let bytes = unsafe { std::alloc::alloc_zeroed(layout) };
    if bytes.is_null() { return None; }
    // SAFETY: the global allocator gave `bytes` for this layout, which is that of a Vec<u8> with
    // this capacity, and all `len` of them are initialized.
    Some(unsafe { Vec::from_raw_parts(bytes, len, len) })
}

/// A runtime entry (`SymKind::Rt`) under a pool ABI.
pub fn pool_rt_abi(pool_abi: Digest32, entry: &str) -> Digest32 {
    key_of(b"relax-rt-entry-v1", &[&pool_abi.0, entry.as_bytes()])
}

/// A symbol one of the launch's provided crates supplies.
pub fn pool_provided_abi(host_provided_abi: Digest32, name: &str) -> Digest32 {
    key_of(b"relax-provided-v1", &[&host_provided_abi.0, name.as_bytes()])
}

/// The ABI of a foreign declaration. Its resolved policy is also checked by the receiver.
pub fn pool_import_abi(abi: Digest32, def: Digest32, name: &str, is_fn: bool) -> Digest32 {
    key_of(b"relax-target-import-v2", &[&abi.0, &def.0, name.as_bytes(), &[u8::from(is_fn)]])
}

impl super::pool_data::Import {
    /// Packs name the declaration under the pool ABI. A launch dictionary
    /// attests it under that app's seal. Verify the old binding before
    /// projecting it in either direction.
    pub(super) fn rebind(&mut self, from: Digest32, to: Digest32) -> Result<(), &'static str> {
        let function = self.kind == super::pool_data::ImportKind::Function;
        if self.abi != pool_import_abi(from, self.def, &self.name, function) {
            return Err("unproved import ABI");
        }
        self.abi = pool_import_abi(to, self.def, &self.name, function);
        Ok(())
    }
}

/// A source file, by its anchored path. None: it lies outside every known root.
pub fn pool_file_id(anchors: &Anchors, path: &str) -> Option<Digest32> {
    let key = anchors.anchored(&crate::vfs::normalize_path(path))?;
    Some(key_of(b"relax-file-v1", &[key.as_bytes()]))
}

/// A resolved crate's identity before loading it. `node` is the resolver's CrateEnv::node,
/// `selection` the recorded source-demand fingerprint (zero for an eager crate).
pub fn crate_logical_id(anchors: &Anchors, name: &str, path: &str, node: Option<u128>, selection: u128) -> CrateLogicalId {
    // A front rebuilt from sources can spell the same root differently.
    // Unanchored roots use the VFS identity too, just like definition paths.
    let root = anchors.anchored(path).unwrap_or_else(|| crate::vfs::normalize_path(path));
    CrateLogicalId(key_of(b"relax-target-crate-v1", &[name.as_bytes(), root.as_bytes(),
        &node.unwrap_or_default().to_le_bytes(), &selection.to_le_bytes()]))
}

/// Each crate's logical id, by the program's crate index.
pub fn crate_logical_ids(prog: &Program, anchors: &Anchors) -> Result<Vec<CrateLogicalId>, String> {
    let mut unique = HashSet::new();
    prog.crates.iter().map(|c| {
        let name = prog.syms.str(c.name);
        let logical = crate_logical_id(anchors, name, c.root_path(), c.node(), c.context.fingerprint());
        if !unique.insert(logical) { return Err(format!("ambiguous target crate {name}")); }
        Ok(logical)
    }).collect()
}

/// The receiver's proof of a sealed launch, from inputs it measured itself: a certificate that
/// covers the whole graph holds exactly when both sides derive the same environment.
pub struct AppFactEnv {
    pub abi: Digest32,
    pub environment: Digest32,
}

impl AppFactEnv {
    pub fn new(seal: &AppSeal, abi: Digest32) -> Result<Self, String> {
        if [seal.key.app_id_digest, seal.key.target_triple_digest, seal.key.profile_digest,
            seal.source_seal, seal.std_digest, seal.abi, seal.codegen_id, seal.host_provided_abi,
            seal.build_env_digest, abi].iter().any(|d| d.is_zero()) {
            return Err("unmeasured pool input".into());
        }
        let mut bytes = Vec::new();
        seal.encode(&mut bytes).map_err(|e| e.to_string())?;
        Ok(Self { abi, environment: key_of(b"relax-target-environment-v1", &[&abi.0, &bytes]) })
    }
}

impl FactEnv for AppFactEnv {
    fn graph_env(&self) -> Option<Digest32> { Some(self.environment) }

    // Demand carries these answers across the final publication boundary.
    fn answer(&self, _: ReadKind, _: &Subject, _: &Digest32) -> Option<Fact> { Some(Fact::SealedInputs(self.environment)) }

    fn attests_graph_reads(&self) -> bool { true }
    fn sealed_inputs(&self) -> Option<Digest32> { Some(self.environment) }

    fn attests_seal(&self, seal: &AppSeal) -> bool {
        // The device manifest has its own ABI. The graph digest binds that
        // seal and the independently measured dispatch contract together.
        self.abi == crate::codegen_id::pool_abi().0 && Self::new(seal, self.abi).is_ok_and(|f| f.environment == self.environment)
    }
}

const HOST_ARCH: TargetArch = if cfg!(target_arch = "aarch64") { TargetArch::Aarch64 } else { TargetArch::X86_64 };

/// Skipping a complete image and adopting an individual record must
/// agree with the loader, even across a feature-specific epoch change.
pub(super) fn host_features_current(arch: TargetArch, stamp: relax_pool_wire::record::BodyFeatureStamp) -> bool {
    arch == HOST_ARCH && super::pool_cert::features_current((arch, stamp))
}

/// The processor features code of this process may use, as pool records state them.
pub(crate) fn host_abi_flags(options: &relax_session::Options) -> u32 {
    super::pool_capture::abi_flags(HOST_ARCH, options)
}

/// What a desktop launch runs, besides the program its cache describes.
pub struct DesktopLaunch<'a> {
    /// the package, as `devhub jitcache` names it
    pub app: &'a str,
    /// run, test or another entry of the same package
    pub mode: &'a str,
    /// the crate the launch enters, by the program's index
    pub root: u32,
    pub abi_flags: u32,
}

/// The app a desktop launch is of, whatever its source: each has one store.
pub fn desktop_key(prog: &Program, launch: &DesktopLaunch<'_>) -> Result<AppKey, String> {
    let &root = crate_logical_ids(prog, &Anchors::current(&crate::std_dir()))?.get(launch.root as usize).ok_or("launch root without a crate")?;
    Ok(desktop_key_for_root(launch.app, launch.mode, root, &prog.session.options))
}

/// The same key from the resolved launch, without a program or any run-local crate index.
pub fn desktop_key_for_root(app: &str, mode: &str, root: CrateLogicalId, options: &relax_session::Options) -> AppKey {
    AppKey {
        app_id_digest: pool_app_digest(app),
        target_triple_digest: key_of(b"relax-desktop-target-v1", &[crate::codegen_id::target_tag().as_bytes()]),
        // (a build profile has its own entry, so that two of them do not replace each other)
        profile_digest: key_of(b"relax-desktop-profile-v1", &[mode.as_bytes(), &root.0.0, &options.fingerprint().to_le_bytes()]),
    }
}

/// The app an embedded run is of, whatever its source: its image names it, and has no checkout.
pub fn embedded_key(app: &str, options: &relax_session::Options) -> AppKey {
    AppKey {
        app_id_digest: pool_app_digest(app),
        target_triple_digest: key_of(b"relax-embedded-target-v1", &[crate::codegen_id::target_tag().as_bytes()]),
        profile_digest: key_of(b"relax-embedded-profile-v1", &[&options.fingerprint().to_le_bytes()]),
    }
}

/// Build [`crate::cache::pool_bind::FrontIds`] for a restored `Program` being attached
/// to a `PoolV2`-launched `Unit` (shared by both desktop and MakepadOS hydration paths).
pub fn front_ids_for_program(
    gate: &Arc<crate::jit::HydrateGate>,
    prog: &Program,
    anchors: Anchors,
) -> Result<crate::cache::pool_bind::FrontIds, String> {
    let launch = gate.pool_bridge().ok_or("missing pool bridge")?.boot.launch.clone();
    Ok(crate::cache::pool_bind::FrontIds {
        launch,
        crates: crate_logical_ids(prog, &anchors)?,
        defs: (0..prog.defs.len() as u32).map(DefId).collect(),
        files: prog.file_paths.iter().enumerate().filter_map(|(i, f)| pool_file_id(&anchors, f).map(|id| (id, i as u32))).collect(),
        anchors,
    })
}

impl Cache {
    /// Install the resident's capture before publishing a restored front.
    pub fn resume_embedded(&mut self, stage: &crate::jit::PoolStage,
        target: crate::jit::cache_target::MakepadOsTarget, optional: &[&str]) -> Result<Arc<super::pool_record::PoolRecorder>, String> {
        let u = stage.staged();
        let bridge = u.hydrate.pool_bridge().ok_or("missing pool namespace")?;
        // The previous image lists only the imports it reached. Its
        // families were keyed by every resolvable declaration instead.
        let recorder = self.target_recorder(u, target, bridge.boot.launch.seal, &resident_exports(u), optional)?;
        self.set_pool_capture(recorder.clone())?;
        Ok(recorder)
    }

    /// Build in-memory key and dependency tables without opening legacy
    /// stores, manifests, front images, or scheduling their maintenance.
    pub fn open_pool_only(stage: &crate::jit::PoolStage) -> Result<Self, String> {
        Self::open_pool_for_unit(stage.staged())
    }

    pub fn open_pool_for_unit(u: &crate::jit::Unit) -> Result<Self, String> {
        Self::open_pool_from(super::OpenFrom::with(u, &u.prog, &u.tcx), Mode::On, None)
    }

    pub(crate) fn open_pool_from(mut from: super::OpenFrom<'_>, mode: Mode, pending: Option<super::PendingDigests>) -> Result<Self, String> {
        from.shared = None;
        let mut plan = Self::prepare_open(&from, mode, Default::default(), None, None, &from.prog.session.options, pending);
        plan.cache.pool_backend = super::PoolBackendMode::PoolV2;
        plan.cache.late_now = Arc::new(Mutex::new(super::LateNow { crates: std::mem::take(&mut plan.present), read: Default::default() }));
        // There is no legacy store directory for this cache.
        plan.cache.dir.clear();
        let elapsed = plan.started.elapsed();
        Ok(plan.finish(from.prog, from.tcx, elapsed))
    }

    pub(crate) fn pool_only(&self) -> bool {
        self.pool_backend == super::PoolBackendMode::PoolV2 && self.dir.as_os_str().is_empty()
    }

    /// The compiler can enqueue transient const, verdict and macro entries
    /// alongside PoolV2 records. Keep deduplication keys, just as a spill
    /// would, without ever creating legacy files.
    pub(crate) fn discard_legacy_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    pub(crate) fn extend_pool_tables(&mut self, prog: &Program, bound: Vec<(u32, u64)>) {
        if self.fps.len() < prog.crates.len() {
            let ext = self.covered(bound).extend_over(prog);
            self.extend_crates(prog, ext);
        }
    }

    /// Whether a ledger's inputs still have the content its producer read.
    /// When they do, they are this run's inputs too: its own ledgers and the live reload list them.
    fn pool_ledger_check(&self) -> LedgerCheck {
        if self.live.lease.is_some() { return Arc::new(|_| Some(false)); }
        let now = self.late_now.clone();
        Arc::new(move |ledger| {
            let super::LateNow { crates, read } = &mut *now.lock().unwrap_or_else(|e| e.into_inner());
            if super::decode_ledger(ledger)?.iter().any(|(c, ..)| !crates.contains(c)) { return None; }
            let name_of = |c: &str| Some(c.to_string());
            let holds = super::ledger_payload_current(ledger, &name_of, read);
            if holds { super::replay_ledger_payload(ledger, &name_of, read); }
            Some(holds)
        })
    }
}

/// A pool that runs keep their apps' stores in.
pub trait LiveBackend: PoolBackend<Lease: Send, Stage: Send> + Send + Sync + 'static {
    /// A reader of `files` that outlives the lease.
    fn detach(&self, lease: &Self::Lease, files: &[PoolFile]) -> Result<ReadFile, PoolError>;
}

impl LiveBackend for DesktopPool {
    fn detach(&self, lease: &Self::Lease, files: &[PoolFile]) -> Result<ReadFile, PoolError> { DesktopPool::detach(self, lease, files) }
}

/// The clocks of the pool's sources now, which fence a publication: the stored sources', and that
/// of the edits over them.
pub type SourceClocks = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;

/// From here on `cache`, just opened, links what the store of the launch's app holds of `prog`,
/// whatever state of its source that was made from, and keeps what the run builds for it. None: a
/// run that stores nothing. Err: why the run neither links from the pool nor adds to it.
pub(crate) fn attach_desktop(cache: &mut Cache, checkout: &Path, prog: &Program, launch: &DesktopLaunch<'_>) -> Result<Option<Arc<LivePoolSession>>, String> {
    let key = desktop_key(prog, launch)?;
    let pool = if cache.pool_only() {
        DesktopPool::at(&crate::dirs::cache_dir(), checkout, cache.mode)?
    } else {
        DesktopPool::for_cache(cache.pool_view(), checkout)?
    };
    if cache.mode == Mode::On {
        let publisher = crate::store::desktop_pool(pool.ok_or("the cache serves no pool")?.layout().root())?;
        let source = publisher.clone();
        return Ok(Some(LivePoolSession::attach(cache, publisher, key, launch.abi_flags, Arc::new(move || (source.source_sequence(), 0)))));
    }
    let (env, ledger) = (store_env(cache.pool_view(), launch.abi_flags), cache.pool_ledger_check());
    // (None: no run made the checkout's partition)
    let stores = pool.map_or(Ok(None), |pool| Stores::open(Arc::new(pool.reading(key)), key, env, ledger, |p, lease, files| p.detach(lease, files)));
    let stores = readable(cache, stores);
    cache.attach_stores(stores);
    Ok(None)
}

/// A damaged store has nothing to link: the run's publication writes it again.
fn readable(cache: &Cache, stores: Result<Option<Stores>, PoolOpError>) -> Option<Stores> {
    stores.unwrap_or_else(|e| {
        if cache.verbose { eprintln!("relax pool: the app's store is not read ({e})"); }
        None
    })
}

fn open_stores<B: LiveBackend>(publisher: &Arc<PoolPublisher<B>>, key: AppKey, env: Digest32, ledger: &LedgerCheck) -> Result<Option<Stores>, PoolOpError> {
    Stores::open(publisher.clone(), key, env, ledger.clone(), |p, lease, files| p.detach(lease, files))
}

/// The checkout moved under a desktop snapshot: a graph input or a sealed file changed on disk, or
/// the source clocks advanced. Nothing built from the snapshot can be published, but a build over
/// the edited sources adopts every checkpointed body that still verifies.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SourceMoved {
    GraphInput(String),
    Inputs(crate::codedb::Error),
    Clocks(&'static str),
}

impl std::fmt::Display for SourceMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GraphInput(name) => write!(f, "changed graph input {name}"),
            Self::Inputs(e) => write!(f, "desktop inputs changed: {e:?}"),
            Self::Clocks(what) => f.write_str(what),
        }
    }
}

/// The publications of one live run in its app's store. The program's owner takes a snapshot, any
/// thread writes it, and one is under way at a time.
pub struct LivePoolSession<B: LiveBackend = DesktopPool> {
    key: AppKey,
    /// pool_live::store_env
    env: Digest32,
    ledger: LedgerCheck,
    publisher: Arc<PoolPublisher<B>>,
    clocks: SourceClocks,
    source: SourceFence,
    overlay_gen: u64,
    /// the builds the run's cache kept for the store so far
    builds: Arc<AtomicUsize>,
    /// Completed steps of desktop publication, for the exit stall guard.
    pub(crate) write_progress: AtomicUsize,
    pub(crate) recording: std::sync::OnceLock<Arc<desktop::Recording>>,
    upgrade: std::sync::OnceLock<Arc<desktop::Upgrade>>,
    /// The first source move this session saw.
    moved: Arc<std::sync::OnceLock<SourceMoved>>,
    state: Mutex<LiveState>,
    idle: Condvar,
}

#[derive(Default)]
struct LiveState {
    writing: bool,
    /// the run's builds when its last snapshot was taken
    builds: usize,
    /// bodies stored by this run
    stored: usize,
    /// what the store did not get yet
    kept: LiveBatch,
    /// whether the store knows of this start
    started: bool,
    /// Cold recording only. The next delta must match this exact committed page.
    recorded: Option<Box<super::pool_publish::RecordedImage>>,
    /// the store as an embedded run's last write left it (LiveSink::adopt)
    reopened: Option<(Stores, u32)>,
}

/// A snapshot on its way to the pool. Until it is written or dropped no other one is taken.
pub struct LiveWrite<B: LiveBackend = DesktopPool> {
    session: Arc<LivePoolSession<B>>,
    live: LiveBatch,
    /// the batches in it (Cache::take_live)
    batch: u32,
}

/// An active writer owns the snapshot. Its result determines what remains dirty.
#[derive(Debug)]
pub(crate) struct WriteBusy;

impl<B: LiveBackend> LivePoolSession<B> {
    /// `cache`, just opened, links what the app `key` has in the pool, and keeps what it builds for it.
    pub fn attach(cache: &mut Cache, publisher: Arc<PoolPublisher<B>>, key: AppKey, abi_flags: u32, clocks: SourceClocks) -> Arc<Self> {
        // A legacy Store page is keyed by environment, independently of
        // the program's text. Capture its clocks before linking anything.
        let (sequence, overlay_gen) = clocks();
        let env = store_env(cache.pool_view(), abi_flags);
        Self::attach_with(cache, publisher, key, env, clocks, SourceFence { sequence, seal: env }, overlay_gen, open_stores)
    }

    /// Attach to the generation already used by the linker and demand reader. The session
    /// publishes to the same pool, even when the selector has moved since boot.
    pub fn attach_leased(cache: &mut Cache, generation: Arc<PoolGenerationLease<PoolPublisher<B>>>, key: AppKey, abi_flags: u32,
        clocks: SourceClocks, source: SourceFence, overlay_gen: u64) -> Arc<Self>
    where B::Lease: Sync {
        let publisher = generation.backend().0.clone();
        let env = store_env(cache.pool_view(), abi_flags);
        Self::attach_with(cache, publisher, key, env, clocks, source, overlay_gen, |_, key, env, ledger| {
            Stores::open(generation.clone(), key, env, ledger.clone(), |_, pin, files| {
                let (publisher, lease) = pin.backend();
                publisher.detach(lease, files)
            })
        })
    }

    /// A trusted prewarm can populate an empty pool. It builds from its own
    /// graph without consulting earlier Stores or the resident late ledger.
    #[cfg(any(test, feature = "makepados"))]
    pub(crate) fn for_lease_prewarm(cache: &mut Cache, publisher: Arc<PoolPublisher<B>>, key: AppKey, abi_flags: u32,
        clocks: SourceClocks, source: SourceFence, overlay_gen: u64) -> Arc<Self> {
        assert!(cache.is_lease_producer());
        let env = store_env(cache.pool_view(), abi_flags);
        Self::attach_with(cache, publisher, key, env, clocks, source, overlay_gen, |_, _, _, _| Ok(None))
    }

    fn attach_with(cache: &mut Cache, publisher: Arc<PoolPublisher<B>>, key: AppKey, env: Digest32, clocks: SourceClocks, source: SourceFence, overlay_gen: u64,
        open: impl FnOnce(&Arc<PoolPublisher<B>>, AppKey, Digest32, &LedgerCheck) -> Result<Option<Stores>, PoolOpError>) -> Arc<Self> {
        let ledger = cache.pool_ledger_check();
        let stores = readable(cache, open(&publisher, key, env, &ledger));
        let builds = cache.attach_stores(stores);
        Arc::new(LivePoolSession { key, env, ledger, publisher, clocks, source, overlay_gen, builds, write_progress: AtomicUsize::new(0),
            recording: Default::default(), upgrade: Default::default(), moved: Default::default(), state: Mutex::default(), idle: Condvar::new() })
    }

    /// An embedded run's `attach`, before its startup manifest is read: what its cache's flushes
    /// write goes into the pool with them. What the app's store holds, or None for a cache on the
    /// legacy stores, which has none.
    pub fn attach_embedded(cache: &mut Cache, publisher: Arc<PoolPublisher<B>>, app: &str, options: &relax_session::Options, clocks: SourceClocks) -> Option<String> {
        if cache.pool_backend() != super::PoolBackendMode::PoolV2 { return None; }
        let session = Self::attach(cache, publisher, embedded_key(app, options), host_abi_flags(options), clocks);
        cache.live.sink = Some(session);
        Some(cache.stores_line())
    }

    fn state(&self) -> MutexGuard<'_, LiveState> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Whether the run compiled enough since its last write for another one while it goes on:
    /// each write makes the store's page again.
    pub fn due(&self) -> bool {
        let builds = self.builds.load(Ordering::Relaxed);
        let state = self.state();
        !state.writing && builds > state.builds && (builds - state.builds) * 20 >= state.builds
    }

    /// Waits until no write is under way. None of its work needs the owner.
    pub fn wait_idle(&self) {
        let mut state = self.state();
        while state.writing { state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner()); }
    }

    /// What the store lacks of the run, on its owner. None: nothing, or a write is under way.
    pub fn snapshot(self: &Arc<Self>, cache: &mut Cache) -> Option<LiveWrite<B>> {
        self.try_snapshot(cache).ok().flatten()
    }

    pub(crate) fn try_snapshot(self: &Arc<Self>, cache: &mut Cache) -> Result<Option<LiveWrite<B>>, WriteBusy> {
        let mut state = self.state();
        if state.writing { return Err(WriteBusy); }
        let desktop = if let Some(recording) = self.recording.get() {
            let Ok(image) = recording.image() else { return Ok(None) };
            Some(&image.resident.recorder)
        } else { self.upgrade.get().map(|r| &r.recorder) };
        if desktop.is_some_and(|r| !r.has_pending()) { return Ok(None); }
        state.writing = true;
        state.builds = self.builds.load(Ordering::Relaxed);
        let mut write = LiveWrite { session: self.clone(), live: std::mem::take(&mut state.kept), batch: 0 };
        drop(state);
        let (new, batch) = cache.take_live();
        write.batch = batch;
        write.live.extend(new);
        Ok((!write.live.is_empty() || desktop.is_some()).then_some(write))
    }

    /// Attempt admission in the same owner turn that captures the unit. A
    /// required write retries after any winner completes, including a writer
    /// that overtook this caller on its way back to the owner.
    pub(crate) fn snapshot_on_owner<R>(&self, required: bool, mut take: impl FnMut() -> Result<Option<R>, WriteBusy>) -> Option<R> {
        loop {
            match crate::owner::call(crate::owner::Class::Program, &mut take) {
                Err(WriteBusy) if required => self.wait_idle(),
                result => return result.ok().flatten(),
            }
        }
    }

    /// Bodies this run stored.
    pub fn stored(&self) -> usize { self.state().stored }

    /// A publication can succeed with every incumbent winning the election.
    pub(crate) fn published(&self) -> bool { self.state().started }

    /// Removes the files no generation names: those this run's writes replaced among them.
    pub fn sweep(&self) -> Result<u64, String> {
        match self.publisher.run_gc_and_compact(self.request(), &GcPolicy { sweep: true, measure_dead: false }, None) {
            PublishOutcome::Committed(done) => Ok(done.files.reclaimed_bytes),
            other => Err(format!("{other:?}")),
        }
    }

    // Keep the original proof even across dropped and retried snapshots.
    fn request(&self) -> PublishRequest<'static> {
        PublishRequest { source: self.source, overlay_gen: self.overlay_gen, attempts: 16, cancel: &NeverCancel }
    }
}

impl<B: LiveBackend> LiveWrite<B> {
    /// Complete O3 builds remaining after the ledger check at snapshot time.
    pub fn o3_functions(&self) -> usize { self.live.o3_functions() }

    /// Not on the program's owner while the program runs: it takes the time of the disk. The bodies
    /// the run stored so far, or why this write stored nothing (a later one has it again).
    pub fn store(&mut self) -> Result<usize, String> {
        self.store_until(&NeverCancel)
    }

    /// Honor the caller's cancellation through staging and publication.
    pub fn store_until(&mut self, cancel: &dyn relax_pool_wire::Cancel) -> Result<usize, String> {
        let session = &self.session;
        if (session.clocks)() != (session.source.sequence, session.overlay_gen) {
            return Err(PoolOpError::SourceMoved.to_string());
        }
        let change = LiveChange::new(session.key, session.env, !session.state().started, &self.live);
        match session.publisher.publish_live(PublishRequest { cancel, ..session.request() }, &change) {
            PublishOutcome::Committed(_) => {}
            other => return Err(format!("{other:?}")),
        }
        let stored = std::mem::take(&mut self.live).functions();
        let mut state = session.state();
        state.started = true;
        state.stored += stored;
        Ok(state.stored)
    }

    /// The store as it is now, for a run that goes on (Cache::reopen_stores): what it held of its
    /// builds is read from there.
    pub fn reopened(self) -> Option<(Stores, u32)> {
        let LivePoolSession { key, env, ledger, publisher, .. } = &*self.session;
        Some((open_stores(publisher, *key, *env, ledger).ok()??, self.batch))
    }
}

impl<B: LiveBackend> Drop for LiveWrite<B> {
    fn drop(&mut self) {
        let mut state = self.session.state();
        // (one that was not worth a write: what it linked is told with the next)
        state.kept = std::mem::take(&mut self.live);
        state.writing = false;
        drop(state);
        self.session.idle.notify_all();
    }
}

impl<B: LiveBackend> LiveSink for LivePoolSession<B> {
    fn take(self: Arc<Self>, cache: &mut Cache) -> Option<StoreLive> {
        if cache.pool_only() { cache.discard_legacy_pending(); }
        self.adopt(cache);
        let mut write = self.snapshot(cache)?;
        Some(Box::new(move || {
            let bodies = write.live.functions();
            write.store()?;
            let reopened = write.reopened();
            self.state().reopened = reopened;
            // (the files the write replaced; those the open store still reads are leased)
            if let Err(e) = self.sweep() { eprintln!("relax pool: not swept ({e})"); }
            Ok(bodies)
        }))
    }

    fn adopt(&self, cache: &mut Cache) {
        let reopened = self.state().reopened.take();
        if let Some((stores, batch)) = reopened { cache.reopen_stores(stores, batch); }
    }
}

/// Native and embedded recording share a dispatch namespace, entry order
/// and pre-patch capture. The installer uses the same recorder off-target.
pub struct ResidentRecording {
    recorder: Arc<super::pool_record::PoolRecorder>,
    roots: crate::jit::BootSlots,
    callbacks: Vec<u32>,
}

/// The foreign declarations a resident can bind. Every target family key
/// hashes this set, so a cold recording and its resumed recorder must
/// derive it from the program alone, never from what an image imported.
fn resident_exports(u: &crate::jit::Unit) -> std::collections::BTreeSet<String> {
    u.prog.defs.iter().enumerate().filter(|(_, def)| matches!(def.kind, DefKind::ForeignFn | DefKind::ForeignStatic))
        .map(|(i, _)| u.link_name(DefId(i as u32)))
        .filter(|name| u.cache_target_only || crate::jit::snapshot_foreign_addr(name).is_some()).collect()
}

/// Only slot assignment needs the mutable unit. The writer binds the
/// recorder to those same slots once its source seal is durable.
struct ResidentSlots {
    exports: std::collections::BTreeSet<String>,
    roots: crate::jit::BootSlots,
    callbacks: Vec<u32>,
}

impl ResidentSlots {
    fn reserve(u: &mut crate::jit::Unit, root: u32, main: DefId, callbacks: &[DefId]) -> Result<Self, String> {
        use crate::jit;
        if u.fns.len() != 0 { return Err("pool recording needs a fresh slot table".into()); }
        let exports = resident_exports(u);
        let slot = u.new_pool_slots(&["main"], &NeverCancel)?;
        if !u.name_slot_as(slot, jit::FnKey::Inst(main, Vec::new()), None) { return Err("duplicate main".into()); }
        let roots = jit::BootSlots::resolve(u, root)?;
        let callbacks = callbacks.iter().map(|&d| u.fn_id(jit::FnKey::Inst(d, Vec::new()))).collect();
        Ok(Self { exports, roots, callbacks })
    }

    fn bind(self, recorder: Arc<super::pool_record::PoolRecorder>) -> ResidentRecording {
        ResidentRecording { recorder, roots: self.roots, callbacks: self.callbacks }
    }
}

impl ResidentRecording {
    pub fn start(cache: &mut Cache, u: &mut crate::jit::Unit, seal: AppSeal, root: u32,
        main: DefId, embedded: Option<(crate::jit::cache_target::MakepadOsTarget, &[&str])>, callbacks: &[DefId]) -> Result<Self, String> {
        let slots = ResidentSlots::reserve(u, root, main, callbacks)?;
        // The embedded seal's ABI describes target cfgs. Its dispatch ABI
        // is independently measured, just as in an installer compilation.
        let recorder = if let Some((target, optional)) = embedded {
            let recorder = cache.target_recorder(u, target, seal, &slots.exports, optional)?;
            cache.set_pool_capture(recorder.clone())?;
            recorder
        } else {
            cache.native_recorder(u, seal, &slots.exports, &[])?
        };
        Ok(slots.bind(recorder))
    }

    fn freeze(&self, u: &crate::jit::Unit) -> Result<FrozenImage, String> {
        self.recorder.freeze_resident(u, self.roots.main, self.roots.lang, &self.roots.ctors, &self.callbacks)
    }

    /// The slots reserved before capture, including any external callbacks.
    pub fn startup_slots(&self) -> impl Iterator<Item = u32> + '_ {
        self.roots.entries().chain(self.callbacks.iter().copied())
    }

    pub fn recorder(&self) -> Arc<super::pool_record::PoolRecorder> { self.recorder.clone() }

    /// Retire exactly the captures elected by the first commit. A late
    /// install or a concurrent promotion remains available for a delta.
    pub fn publish<B: LiveBackend>(&self, image: crate::jit::cache_target::TargetPool, publisher: &PoolPublisher<B>,
        request: PublishRequest<'_>) -> Result<super::pool_publish::Publication, String> {
        let submitted = image.functions.clone();
        let mut saved = None;
        let done = image.write_image(publisher, request, false, &mut saved, || true)?;
        self.recorder.acknowledge(&submitted, &done, saved);
        Ok(done)
    }

    /// Seal a cold resident after first present. The writer takes only
    /// short owner turns for discovery and finishes encoding off owner.
    ///
    /// # Safety
    /// Call on the background writer with the resident unit pinned for
    /// the duration of the snapshot.
    pub unsafe fn snapshot(&self, up: *mut crate::jit::Unit) -> Result<crate::jit::cache_target::TargetPool, String> {
        debug_assert!(!crate::owner::is_owner());
        crate::jit::ensure_altstack();
        let frozen = {
            let _job = crate::jit::compile_job();
            // SAFETY: the writer keeps the resident pinned across these turns.
            unsafe { self.recorder.freeze_cold(up, &self.roots, &self.callbacks) }?
        };
        // The freeze owns every input. Reclaim rebuildable compiler state
        // before expanding the binding dictionary and writing the page.
        // SAFETY: the same resident is still pinned and we are off owner.
        unsafe { crate::jit::reclaim_for_prewarm(up); }
        frozen.finish()
    }

    /// A private child walk never contributes to the primary's call order.
    pub fn snapshot_child(&self, u: &mut crate::jit::Unit) -> Result<crate::jit::cache_target::TargetPool, String> {
        if !u.aux { return Err("expected a private child unit".into()); }
        // SAFETY: the writer exclusively borrows this private child until
        // the drain and every owner turn have returned.
        unsafe { self.snapshot(u) }
    }
}

impl crate::jit::cache_target::TargetPool {
    /// Fixture for receivers upgrading a generation without FastPage sections.
    #[cfg(all(test, unix))]
    pub(crate) fn publish_canonical<B: PoolBackend>(&self, pool: &PoolPublisher<B>, request: PublishRequest<'_>) {
        let mut batch = self.checked_records().unwrap();
        batch.apps.push(super::pool_pack::AppChange::Install {
            recipe: self.recipe.clone(), bindings: self.bindings.clone(),
        });
        let done = pool.publish_promotion(request, &batch, &mut |app, row| {
            Ok(app == &self.recipe.seal && batch.functions.iter().any(|f| f.record.object_id == row.object_id))
        }, &Default::default());
        assert!(matches!(done, PublishOutcome::Committed(_)), "{done:?}");
    }

    /// Rebuild the proposal from the original bindings on every compare
    /// failure. A sparse capture starts at its first new body. Restore the
    /// sealed launch roots by symbol before proposing an UpgradeExact.
    pub(super) fn propose<'a>(&'a self, index: &relax_pool_wire::index::Index<'_>, source: SourceFence,
        mut recipe: super::pool_pack::RecipeSpec, mut bindings: Vec<super::pool_pack::BindingSpec>,
        mut batch: super::pool_pack::MergeBatch<'a>) -> Result<super::pool_pack::MergeBatch<'a>, String> {
        use super::pool_pack as pack;
        let seal = self.recipe.seal;
        if recipe.seal != seal { return Err("pool projection seal changed".into()); }
        let app = index.app(seal.key).map_err(|e| e.to_string())?;
        let launch = index.recipe(&app).map_err(|e| e.to_string())?;
        if launch.seal != seal || source.seal != seal.source_seal { return Err("pool upgrade seal changed".into()); }
        let mut slots: crate::fxhash::HashMap<_, _> = bindings.iter().enumerate()
            .filter(|(_, b)| !b.fn_code_key.is_zero()).map(|(i, b)| (pack::digest(&b.identity), i as u64)).collect();
        let mut ordinal = |n| -> Result<u64, String> {
            let b = index.binding(&app, n).map_err(|e| e.to_string())?;
            if let Some(&id) = slots.get(&b.symbol) { return Ok(id); }
            let identity = pack::binding_identity(index, &b).map_err(|e| e.to_string())?;
            let id = bindings.len() as u64;
            bindings.push(pack::BindingSpec { identity, fn_code_key: b.fn_code_key, mode: b.mode });
            slots.insert(b.symbol, id);
            Ok(id)
        };
        let built = recipe.main;
        recipe.entry = ordinal(launch.entry)?;
        recipe.main = ordinal(launch.main)?;
        recipe.lang_item = launch.lang_item.map(&mut ordinal).transpose()?;
        recipe.ctors = launch.ctors.iter().map(&mut ordinal).collect::<Result<_, _>>()?;
        // A promotion is not a new execution observation. Keep the old
        // startup order even when the burst happens to cover every slot.
        let order = std::mem::take(&mut recipe.order);
        for (src, dst) in [(launch.startup, &mut recipe.startup), (launch.order, &mut recipe.order)] {
            for n in src.iter() {
                let b = index.binding(&app, n).map_err(|e| e.to_string())?;
                if let Some(&id) = slots.get(&b.symbol) { dst.push(id); }
            }
        }
        let recorded: crate::fxhash::HashSet<_> = recipe.order.iter().copied().collect();
        recipe.order.extend(order.into_iter().filter(|n| !recorded.contains(n)));
        let hot: crate::fxhash::HashSet<_> = recipe.startup_slots().collect();
        if !hot.contains(&built) { recipe.cold.push(built); }
        recipe.cold.retain(|id| !hot.contains(id));
        batch.apps.push(pack::AppChange::UpgradeExact { source, recipe, bindings });
        Ok(batch)
    }

    /// The merger accepts authenticated schema-2 identities directly. Each
    /// capture owns its certificate, so the checks can run independently
    /// before the single deterministic election and pack layout.
    pub(super) fn checked_records(&self) -> Result<super::pool_pack::MergeBatch<'_>, String> {
        let start = std::time::Instant::now();
        use super::pool_pack as pack;
        let seal = self.recipe.seal;
        let facts = AppFactEnv::new(&seal, self.abi)?;
        let functions = &self.functions;
        let check = |part: std::ops::Range<usize>| {
            functions[part].iter().map(|f| {
                let (stamped, cert) = f.verified().map_err(|e| e.to_string())?;
                let record = stamped.body;
                // (the processor features the code uses: within the seal's)
                if !record.verdict.eligible() || record.verdict.provisional || (u64::from(record.abi_flags) & !seal.feature_flags) != 0
                    || !cert.validate(&f.sym, &facts).is_hit() {
                    return Err("unproved pool publication".to_string());
                }
                Ok(pack::FnCandidate { record, dep_summary_digest: cert.summary_digest() })
            }).collect::<Result<Vec<_>, _>>()
        };
        let n = functions.len();
        let per = n.div_ceil(crate::cache::image_workers()).max(1);
        let functions = if n <= per {
            check(0..n)?
        } else {
            crate::pool::scope(|scope| {
                let check = &check;
                let jobs: Vec<_> = (per..n).step_by(per).map(|start| {
                    scope.spawn(move || check(start..n.min(start + per)))
                }).collect();
                let mut out = check(0..per)?;
                out.reserve(n - per);
                for job in jobs {
                    out.extend(job.join().map_err(|_| "pool proof worker failed")??);
                }
                Ok::<_, String>(out)
            })?
        };
        let bodies = start.elapsed();
        let data = pack::decode_data(&self.data).map_err(|e| e.to_string())?;
        if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("relax pool: record proofs {} bodies in {:.1} ms, {} initializers in {:.1} ms", n,
                bodies.as_secs_f64() * 1e3, data.len(), (start.elapsed() - bodies).as_secs_f64() * 1e3);
        }
        Ok(pack::MergeBatch { functions, data, apps: Vec::new() })
    }

    /// One writer for every store: an Install, or an UpgradeExact of the
    /// same seal. `source_current` fences the selector after staging.
    pub(crate) fn write_image<B: PoolBackend>(mut self, publisher: &PoolPublisher<B>, request: PublishRequest<'_>, upgrade: bool,
        retained: &mut Option<Box<super::pool_publish::RecordedImage>>,
        source_current: impl Fn() -> bool) -> Result<super::pool_publish::Publication, String> {
        let seal = self.recipe.seal;
        if request.source.seal != seal.source_seal { return Err("pool source changed".into()); }
        if !self.checked.baked.is_empty() { return Err("baked initializers require an image delta".into()); }
        let bindings = std::mem::take(&mut self.bindings);
        let checked = std::mem::take(&mut self.checked);
        let mut batch = self.checked_records()?;
        let proofs: crate::fxhash::HashMap<_, _> = batch.functions.iter().map(|f| (&f.record.object_id, f)).collect();
        let recipe = self.recipe.clone();
        batch.apps.push(if upgrade {
            super::pool_pack::AppChange::UpgradeExact { source: request.source, recipe, bindings }
        } else {
            super::pool_pack::AppChange::Install { recipe, bindings }
        });
        match publisher.publish_image(request, &batch, self.abi, &mut |app, row| {
            Ok(app == &seal && proofs.get(&row.object_id).is_some_and(|f| f.record.fn_code_key == row.fn_code_key
                && f.record.cert_digest == row.cert_digest && f.dep_summary_digest == row.dep_summary_digest))
        }, checked, retained, source_current) {
            PublishOutcome::Committed(done) => Ok(done),
            other => Err(format!("pool image publication: {other:?}")),
        }
    }
}

/// A desktop boot proves the CodeDB recipe against the checkout before the
/// first resolver call. Only this root is read. No metadata segment is opened.
pub(crate) mod desktop {
    use super::*;
    use super::super::{pool_identity::{CrateRevId, Launch}, pool_index::seal_id, pool_pack::digest};
    use crate::{codedb::{self, probe::{FileRole, ProbeIndex, StatStamp}, AppRecipe, DirectoryStore, GraphFacts, Input, InputKind, SegmentStore}, jit::{self, Unit}};
    use relax_pool_wire::PoolLease;
    use std::collections::BTreeMap;
    use std::sync::{atomic::AtomicBool, OnceLock, RwLock};
    use super::super::{pool_capture::{Hook, UnlinkedBuild}, pool_record::PoolRecorder};

    pub(crate) type Lease = PoolGenerationLease<PoolPublisher<DesktopPool>>;

    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
    }

    fn host(callbacks: &[u8]) -> Digest32 {
        let mut bytes = Vec::new();
        for (name, binding) in crate::provided::binding_identities() {
            field(&mut bytes, name.as_bytes());
            bytes.extend_from_slice(&binding.to_le_bytes());
        }
        key_of(b"relax-desktop-providers-v1", &[&bytes, callbacks])
    }

    /// The resolver's external inputs, including feature selection, explicit
    /// cfgs and cargo's `[env]` as it applies (`config`: every crate's
    /// environment, so every node identity, takes it). Environment values
    /// outside this set enter through the late ledger.
    fn build_env(workspace: &str, flags: &[String], session: &Arc<crate::Session>, config: &[(String, String)]) -> Digest32 {
        let mut bytes = Vec::new();
        field(&mut bytes, workspace.as_bytes());
        field(&mut bytes, crate::std_dir().as_bytes());
        bytes.push(session.options.allow_c as u8);
        field(&mut bytes, crate::run::native_receipt().unwrap_or_default().as_bytes());
        for list in [flags, &session.options.cfgs, &crate::cfg::CfgSet::host(session, &[]).set] {
            bytes.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for flag in list { field(&mut bytes, flag.as_bytes()); }
        }
        for var in ["CARGO_HOME", "HOME", "USERPROFILE", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS", "CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS", "CARGO_PROFILE_RELEASE_OPT_LEVEL", "CARGO_PROFILE_RELEASE_DEBUG",
            "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_DEBUG_ASSERTIONS", "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_OVERFLOW_CHECKS",
            "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_OPT_LEVEL", "CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_DEBUG",
            "RELAX_CHECK_TARGET", "RELAX_FEATURES", "RELAX_PROFILE", "RELAX_HOME", "CARGO_NET_OFFLINE", "RELAX_OFFLINE", "RELAX_TRACE", "MAKEPAD_BUILD"] {
            let value = crate::unit_cache::input_var(var);
            bytes.push(value.is_some() as u8);
            if let Some(value) = value { field(&mut bytes, value.as_encoded_bytes()); }
        }
        bytes.extend_from_slice(&(config.len() as u64).to_le_bytes());
        for (name, value) in config {
            field(&mut bytes, name.as_bytes());
            field(&mut bytes, value.as_bytes());
        }
        key_of(b"relax-desktop-build-v1", &[&bytes])
    }

    // The host registry defines the callable ABI. Native callback
    // ordinals are app-local launch inputs, even for identical callees.
    fn launch_inputs(env: Digest32, bindings: Digest32) -> Digest32 {
        key_of(b"relax-desktop-launch-inputs-v1", &[&env.0, &bindings.0])
    }

    const ROUTES_ALLOCATOR: u64 = 1;
    pub(crate) const PRESENTS: u64 = 2;
    pub(crate) const WINDOW_HOST: u64 = 4;
    // The last two compulsory callbacks are the core alloc/dealloc shims.
    const PROGRAM_ALLOCATOR: u64 = 8;
    // PROGRAM_ALLOCATOR describes launch callbacks. The allocator shim's
    // body proof separately names the selected provider.
    pub(in crate::cache) const LOWERING_FLAGS: u64 = ROUTES_ALLOCATOR | WINDOW_HOST;

    fn seal(key: AppKey, recipe: &AppRecipe, env: Digest32, abi_flags: u32, callbacks: &[u8], profile: u64) -> Result<AppSeal, String> {
        let memo = recipe.provided_host.as_ref().ok_or("missing host proof")?;
        if memo.key != host(callbacks) { return Err("changed host bindings".into()); }
        let names: Vec<_> = memo.entries.iter().map(|e| e.name.as_str()).collect();
        let routes = crate::provided::crates_run_in_program(&names)?;
        let allocator = profile & PROGRAM_ALLOCATOR;
        if allocator != 0 && (!routes || profile & WINDOW_HOST == 0 || callbacks.len() < 2 * 32) {
            return Err("invalid desktop allocator callbacks".into());
        }
        let mut revisions = Vec::new();
        for c in &recipe.crates { revisions.extend_from_slice(&c.id.revision.0); }
        let env = launch_inputs(env, memo.key);
        let revision = CrateRevId(key_of(b"relax-desktop-revisions-v1", &[&revisions, &env.0]));
        Ok(Launch {
            entry: &recipe.crates[recipe.root as usize].id.logical.0, mode: b"run",
            allocator: &[routes as u8 | allocator as u8], host: &host(&[]).0, std: env!("RELAX_STD_DIGEST").as_bytes(),
            codegen: &crate::codegen_id::id().to_le_bytes(), build_env: &env.0,
            feature_flags: abi_flags.into(), profile_flags: routes as u64 | allocator | (profile & (PRESENTS | WINDOW_HOST)),
        }.seal(key, revision, crate::codegen_id::pool_abi()))
    }

    /// What a seal states of this process, checked without its recipe. `seal`
    /// derives the same fields from one. The catalog names the seal, and the
    /// probe beside its root lists the inputs.
    fn check_binding(key: AppKey, env: Digest32, abi_flags: u32, probe: &ProbeIndex, callbacks: &[u8]) -> Result<(), &'static str> {
        let saved = &probe.seal;
        if saved.key != key { return Err("launch profile"); }
        if saved.abi != crate::codegen_id::pool_abi().0 || saved.feature_flags != u64::from(abi_flags) { return Err("target ABI"); }
        if saved.build_env_digest != digest(&launch_inputs(env, probe.provided_host_key).0) { return Err("build environment"); }
        if saved.std_digest != digest(env!("RELAX_STD_DIGEST").as_bytes()) { return Err("standard library"); }
        if saved.codegen_id != digest(&crate::codegen_id::id().to_le_bytes()) { return Err("compiler"); }
        if probe.provided_host_key != host(callbacks) || callbacks.len() % 32 != 0
            || saved.host_provided_abi != digest(&host(&[]).0) { return Err("host bindings"); }
        let names: Vec<_> = probe.provided_host_names.iter().map(String::as_str).collect();
        let routes = crate::provided::crates_run_in_program(&names).map_err(|_| "provided crates")?;
        let profile = saved.profile_flags;
        let allocator = profile & PROGRAM_ALLOCATOR != 0;
        if allocator && (!routes || profile & WINDOW_HOST == 0 || callbacks.len() < 2 * 32)
            || profile & !(PRESENTS | WINDOW_HOST | PROGRAM_ALLOCATOR) != routes as u64 { return Err("allocator callbacks"); }
        Ok(())
    }

    /// The probe has no source sequence of its own. It is written beside a
    /// root of sequence zero and read at sequence zero. Any other sequence
    /// takes the root, which states its own.
    const PROBE: &str = "probe";

    fn store_probe(dir: &Path, probe: &ProbeIndex) -> Result<(), String> {
        let bytes = probe.encode().map_err(|e| format!("desktop probe: {e:?}"))?;
        crate::pack::write_atomic(dir, PROBE, &bytes).map(|_| ()).map_err(|e| format!("desktop probe: {e}"))
    }

    fn path(anchors: &Anchors, name: &str) -> Result<String, codedb::Error> {
        let unanchored = anchors.unanchored(name).ok_or(codedb::Error::Incompatible)?;
        Ok(crate::vfs::normalize_path(&unanchored))
    }

    /// Same unframed (String, bool) sequence as AppRecipe's directory probes.
    fn read(path: &str, directory: bool) -> Result<Option<Vec<u8>>, codedb::Error> {
        let result = if directory {
            crate::vfs::read_dir(path).map(|entries| {
                let mut out = Vec::new();
                for (name, dir) in entries { field(&mut out, name.as_bytes()); out.push(dir as u8); }
                out
            })
        } else { crate::vfs::read_unheld(path) };
        match result {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
            Err(_) => Err(codedb::Error::Storage),
        }
    }

    pub(crate) struct Witness {
        pub path: String,
        pub(crate) role: FileRole,
        directory: bool,
        confined_depth: u32,
        content: Option<Digest32>,
        /// As the probe measured it on disk. None: absent, or read through the VFS.
        pub(crate) stamp: Option<StatStamp>,
        /// The recorded proof accepts this stamp, including its original age.
        mature: bool,
    }

    impl Witness {
        fn from_probe(file: &codedb::probe::ProbeFile, at: (i64, u32), path: String, stamp: Option<StatStamp>, role: FileRole) -> Self {
            let mature = stamp.is_some_and(|s| s.matches_recorded(file.stamp, at));
            Self { path, role, directory: file.directory, confined_depth: file.confined_depth, content: file.content, stamp, mature }
        }

        pub fn current(&self) -> bool {
            if self.confined_depth != 0 {
                let expected = self.content.map(|_| self.directory);
                if codedb::probe::confined_kind(&self.path, self.confined_depth) != Ok(expected) { return false; }
            }
            read(&self.path, self.directory).is_ok_and(|bytes| bytes.as_deref().map(digest) == self.content)
        }

        /// Files still needing a byte check across native registration, or
        /// None for all. The disk watch reports sorted indices. A save always
        /// needs its bytes, even if the editor preserved the timestamp.
        pub(crate) fn checks_after_arm(files: &[Self], named: &[usize]) -> Option<Vec<usize>> {
            if crate::vfs::recording() || crate::vfs::edits_enabled() || !crate::vfs::mounts_text().is_empty() { return None; }
            Some(files.iter().enumerate().filter_map(|(i, file)| {
                let unchanged = file.mature && named.binary_search(&i).is_err() && file.stamp.is_some_and(|stamp| {
                    codedb::probe::disk_stat(&file.path, file.confined_depth).is_ok_and(|meta| {
                        meta.is_some_and(|m| StatStamp::from_metadata(&m) == stamp)
                    })
                });
                (!unchanged).then_some(i)
            }).collect())
        }
    }

    #[test]
    fn watcher_reuses_only_mature_disk_proofs() {
        isolated_test!(watcher_reuses_only_mature_disk_proofs);
        use std::fs;
        let dir = std::env::temp_dir().join(format!("relax-watch-proof-{:x}", crate::pack::nonce()));
        let disk = dir.join("disk");
        let overlay = dir.join("overlay");
        fs::create_dir_all(&disk).unwrap();
        fs::create_dir_all(&overlay).unwrap();
        let path = disk.join("main.rs").to_str().unwrap().to_owned();
        fs::write(&path, "old").unwrap();
        let root = codedb::test_root(&path, b"old");
        let (index, verified) = ProbeIndex::from_recipe(root.seal, &root.recipe, 123, ".", &[], 0, || 0).unwrap();
        let stamp = verified.paths[0].1.unwrap();
        let last = stamp.mtime.max(stamp.ctime);
        // Advance the recording clock, never the watcher's. A withdrawn
        // stamp (the probe overlapped its maturity boundary) stays unusable.
        let at = (last.0 + 2, last.1);
        let mut file = index.files[0].clone();
        let observed = |file: &codedb::probe::ProbeFile, at| Witness::from_probe(file, at, path.clone(), Some(stamp), file.role);
        let mut files = vec![observed(&file, at), observed(&file, last)];
        file.stamp = None;
        files.push(observed(&file, at));
        assert_eq!(Witness::checks_after_arm(&files, &[]), Some(vec![1, 2]));
        assert_eq!(Witness::checks_after_arm(&files, &[0]), Some(vec![0, 1, 2]));
        fs::write(&path, "changed before arm").unwrap();
        assert_eq!(Witness::checks_after_arm(&files, &[]), Some(vec![0, 1, 2]));
        assert!(!files[0].current());
        fs::write(&path, "old").unwrap();
        assert!(files[0].current());
        #[cfg(unix)]
        {
            // Renaming the directory preserves the leaf's inode and stamp.
            let original = dir.join("original");
            fs::rename(&disk, &original).unwrap();
            std::os::unix::fs::symlink(&original, &disk).unwrap();
            let stamp = StatStamp::from_metadata(&fs::metadata(&path).unwrap());
            file.stamp = Some(stamp);
            file.role = FileRole::Build;
            file.confined_depth = 2;
            let last = stamp.mtime.max(stamp.ctime);
            let at = (last.0 + 2, last.1);
            let checked = [Witness::from_probe(&file, at, path.clone(), Some(stamp), file.role)];
            assert!(checked[0].mature);
            assert_eq!(Witness::checks_after_arm(&checked, &[]), Some(vec![0]));
            assert!(!checked[0].current());
            fs::remove_file(&disk).unwrap();
            fs::rename(&original, &disk).unwrap();
        }
        fs::write(overlay.join("main.rs"), "new").unwrap();
        crate::vfs::mount_folder(disk.to_str().unwrap(), &overlay);
        assert_eq!(Witness::checks_after_arm(&files, &[]), None);
        assert!(!files[0].current());
        fs::remove_dir_all(dir).unwrap();
    }

    #[derive(Debug)]
    pub(crate) enum RestoreChange<'a> {
        Saved(Vec<&'a str>),
        Fatal(String),
    }

    impl RestoreChange<'_> {
        fn message(&self) -> String {
            match self {
                Self::Saved(paths) => format!("{} changed during CodeDB restore, restart required", paths[0]),
                Self::Fatal(why) => why.clone(),
            }
        }

        #[cfg(test)]
        pub(crate) fn contains(&self, text: &str) -> bool { self.message().contains(text) }
    }

    /// Check all build inputs even after a save. Only a source recorded in
    /// CodeDB, or a file one includes, has the running generation's snapshot.
    pub(crate) fn check_restore_inputs<'a>(files: &'a [Witness], edits: impl AsRef<[(String, Arc<[u8]>)]>, front: &codedb::DemandFront)
        -> Result<(), RestoreChange<'a>> {
        let mut saved = Vec::new();
        for w in files {
            let current = match edits.as_ref().iter().find(|(path, _)| path == &w.path) {
                Some((_, bytes)) if matches!(w.role, FileRole::Source | FileRole::Include) => read(&w.path, false).is_ok_and(|v| v.as_deref() == Some(&**bytes)),
                _ => w.current(),
            };
            if current { continue; }
            // The program goes on with what its scripts said, the watcher offers the restart.
            // An included file's readers replay its pinned text, the watcher patches them after.
            // Reads of a held landing's file give its text from before the landing.
            if matches!(w.role, FileRole::Script | FileRole::Include) || crate::reload::held_back(&w.path, false) { continue; }
            if w.role != FileRole::Source { return Err(RestoreChange::Fatal(format!("{} changed during CodeDB restore, restart required", w.path))); }
            if front.records(&w.path).map_err(RestoreChange::Fatal)? { saved.push(w.path.as_str()); }
        }
        if saved.is_empty() { Ok(()) } else { Err(RestoreChange::Saved(saved)) }
    }

    pub(crate) fn witnesses(recipe: &AppRecipe) -> Result<Vec<Witness>, codedb::Error> {
        let anchors = Anchors::current(&crate::std_dir());
        let mut files = BTreeMap::new();
        for c in &recipe.crates {
            let inputs = c.probes.iter().map(|(i, v)| (&i.kind, &i.name, *v))
                .chain(c.late.iter().map(|(i, v)| (&i.input.kind, &i.input.name, v.content)))
                .chain(c.script.out_dir.iter().map(|(p, d)| (&InputKind::OutDir, p, Some(*d))));
            for (kind, name, content) in inputs {
                if kind.is_environment() { continue; }
                if name == crate::pmhost::UNTRACKED_CALL { return Err(codedb::Error::Incompatible); }
                let path = path(&anchors, name)?;
                let role = FileRole::of(kind, &path, content.is_some());
                let entry = files.entry(path).or_insert((kind.is_directory(), content, role, 0u32));
                if (entry.0, entry.1) != (kind.is_directory(), content) { return Err(codedb::Error::Stale); }
                entry.2 = entry.2.join(role);
                entry.3 = entry.3.max(kind.confined_depth());
            }
        }
        Ok(files.into_iter().map(|(path, (directory, content, role, confined_depth))|
            Witness { path, directory, content, role, confined_depth, stamp: None, mature: false }).collect())
    }

    /// What a launch reads of the recipe, which stays in the CodeDB root.
    pub(crate) struct Facts {
        pub root: u32,
        pub root_logical: CrateLogicalId,
        /// (crate name, manifest folder), by the recipe's crate index
        pub crate_dirs: Vec<(String, String)>,
        /// the root crate's script environment
        pub env: Vec<(String, String)>,
        pub link_libs: Vec<(String, bool, bool)>,
        pub link_search: Vec<String>,
        pub provided: Vec<String>,
        /// Cargo's `[env]`, as the probe's environment inputs were checked against it
        pub config: Vec<(String, String)>,
    }

    /// The probe of a found candidate, until the run has presented.
    struct Probed {
        index: ProbeIndex,
        /// The unanchored paths in Candidate::files belong to this checkout.
        anchors: Anchors,
        /// its stamps are newer than the stored ones, or none is stored
        unsaved: bool,
    }

    pub(crate) struct Candidate {
        dir: std::path::PathBuf,
        workspace: String,
        package: String,
        flags: Vec<String>,
        pinned: Arc<codedb::PinnedSources>,
        probe: Mutex<Option<Probed>>,
        /// the build inputs the seal was checked against
        env: Digest32,
        pub lease: Arc<Lease>,
        pub seal: AppSeal,
        pub facts: Facts,
        pub source: SourceFence,
        pub current: Arc<RwLock<SourceFence>>,
        pub files: Arc<Vec<Witness>>,
        /// what `find` took, for the launch's account of its probe
        pub probe_ms: f64,
        callbacks: Vec<Digest32>,
    }

    impl Candidate {
        pub fn native_callback_count(&self) -> usize {
            self.callbacks.len() - if self.seal.profile_flags & PROGRAM_ALLOCATOR != 0 { 2 } else { 0 }
        }

        pub fn allocator_entries(&self, out: &jit::pool_link::PoolLinkOutcome) -> Option<[usize; 2]> {
            if self.seal.profile_flags & PROGRAM_ALLOCATOR == 0 { return None; }
            // The linker returns one slot per sealed callback in request order.
            let i = self.native_callback_count();
            Some([out.callbacks[i], out.callbacks[i + 1]].map(|slot| out.unit.entry(slot) as usize))
        }

        /// `preflight`: the run's options are not final, and any profile of the
        /// app is taken. The launch binds it to its own (`bind`).
        pub fn find(workspace: &str, app: &str, flags: &[String], session: &Arc<crate::Session>, preflight: bool, pinned: Option<Arc<Lease>>)
            -> Result<Option<Self>, String> {
            let started = std::time::Instant::now();
            let Ok(partition) = crate::run::desktop_pool_root(workspace, false) else { return Ok(None) };
            let publisher = crate::store::desktop_pool(&partition)?;
            let sequence = publisher.source_sequence();
            let lease = match pinned {
                Some(lease) if Arc::ptr_eq(lease.backend().0, &publisher) => lease,
                Some(_) => return Ok(None),
                None => {
                    let Some(lease) = Lease::pin(publisher.clone()).map_err(|e| e.to_string())? else { return Ok(None) };
                    Arc::new(lease)
                }
            };
            let pages = lease.desktop_pages(pool_app_digest(app)).map_err(|e| e.to_string())?;
            if pages.is_empty() { return Ok(None); }
            let Ok((config, _)) = crate::resolve::cargo_env(workspace) else { return Ok(None) };
            let env = build_env(workspace, flags, session, &config);
            let abi_flags = host_abi_flags(&session.options);
            let std = crate::std_dir();
            let key = |root: Digest32, saved: &AppSeal| if preflight { saved.key }
                else { desktop_key_for_root(app, "run", CrateLogicalId(root), &session.options) };
            let callbacks = |dir: &Path, host_key: Digest32| if host_key == host(&[]) { Some(Vec::new()) }
                else { std::fs::read(dir.join("callbacks")).ok() };
            // Stamps exist only for inputs read from the disk itself.
            let stamped = |paths: &[(String, Option<StatStamp>)]| sequence == 0 && paths.iter().any(|(_, stamp)| stamp.is_some());
            let candidate = |dir: std::path::PathBuf, index: ProbeIndex, verified: codedb::probe::Verification, table: Vec<u8>, unsaved: bool| {
                let saved = index.seal;
                let source = SourceFence { sequence, seal: saved.source_seal };
                let files = index.files.iter().zip(verified.paths).map(|(file, (path, stamp))| {
                    let own = (preflight || session.options.live) && Path::new(&path).starts_with(workspace)
                        && !Path::new(&path).starts_with(&std) && !path.contains("/.cargo/registry/");
                    Witness::from_probe(file, index.recorded_at, path, stamp, if own { file.role } else { FileRole::Build })
                }).collect();
                let facts = Facts { root: index.root_crate, root_logical: CrateLogicalId(index.root_logical),
                    crate_dirs: index.crate_dirs.clone(), env: index.root_script_env.clone(),
                    link_libs: index.link_libs.iter().map(|(name, (framework, safe))| (name.clone(), *framework, *safe)).collect(),
                    link_search: index.link_search.clone(), provided: index.provided_host_names.clone(), config: config.clone() };
                Self { dir, workspace: workspace.into(), package: app.into(), flags: flags.to_vec(), pinned: Arc::default(),
                    probe: Mutex::new(Some(Probed { index, anchors: verified.anchors, unsaved })), env, lease: lease.clone(), seal: saved, facts, source,
                    current: Arc::new(RwLock::new(source)), files: Arc::new(files), probe_ms: started.elapsed().as_secs_f64() * 1e3,
                    callbacks: table.chunks_exact(32).map(|id| Digest32(id.try_into().unwrap())).collect() }
            };
            // A probe beside the root: the catalog names its seal, and neither
            // the image's page nor the root is read. What it refuses stays refused.
            let mut judged = Vec::new();
            if sequence == 0 {
                for page in &pages {
                    let Ok(dir) = crate::pack::desktop_codedb_by_id(&partition, page.seal, false) else { continue };
                    let stored = std::fs::read(dir.join(PROBE)).ok().and_then(|bytes| ProbeIndex::decode(&bytes).ok())
                        .filter(|p| p.seal.key == page.key && seal_id(&p.seal).ok() == Some(page.seal)
                            && std::fs::metadata(dir.join("root")).is_ok_and(|m| m.len() == p.root_root_len));
                    let Some(mut index) = stored else { continue };
                    judged.push(page.seal);
                    let Some(table) = callbacks(&dir, index.provided_host_key) else {
                        if session.options.verbose { eprintln!("relax pool: no callback table for {app}"); }
                        continue;
                    };
                    if let Err(why) = check_binding(key(index.root_logical, &index.seal), env, abi_flags, &index, &table) {
                        if session.options.verbose { eprintln!("relax pool: {app} probe rejected ({why})"); }
                        continue;
                    }
                    let verified = match index.verify_parallel(workspace, &config, sequence, || publisher.source_sequence()) {
                        Ok(v) => v,
                        Err(e) => {
                            if session.options.verbose { eprintln!("relax pool: {app} probe inputs rejected ({e:?})"); }
                            continue;
                        }
                    };
                    let unsaved = verified.needs_stamp_refresh && stamped(&verified.paths);
                    return Ok(Some(candidate(dir, index, verified, table, unsaved)));
                }
                if judged.len() == pages.len() { return Ok(None); }
            }
            // Without one, the image's own seal names the root, which is read
            // and checked whole. A root that serves gets its probe.
            lease.desktop_image(pool_app_digest(app), |saved| {
                if saved.abi != crate::codegen_id::pool_abi().0 || saved.feature_flags != u64::from(abi_flags) { return None; }
                if judged.contains(&seal_id(&saved).ok()?) { return None; }
                let dir = crate::pack::desktop_codedb(&partition, &saved, false).ok()?;
                let bytes = std::fs::read(dir.join("root")).ok()?;
                let (named, recipe) = codedb::CodeDbRoot::decode_recipe(&bytes, sequence).ok()?;
                let root = recipe.crates[recipe.root as usize].id.logical;
                let table = callbacks(&dir, recipe.provided_host.as_ref()?.key)?;
                if named != saved || table.len() % 32 != 0
                    || seal(key(root, &saved), &recipe, env, abi_flags, &table, saved.profile_flags).ok()? != saved { return None; }
                let (index, verified) = ProbeIndex::from_recipe(saved, &recipe, bytes.len() as u64, workspace, &config, sequence,
                    || publisher.source_sequence()).ok()?;
                // (a failed write is tried again, and said, once the run has presented)
                let unsaved = stamped(&verified.paths) && store_probe(&dir, &index).is_err();
                Some(candidate(dir, index, verified, table, unsaved))
            }).map_err(|e| e.to_string())
        }

        fn fast_page(&self) -> Result<Option<super::super::pool_index::MappedAppPage>, PoolOpError> {
            let pin = &*self.lease;
            let seal = seal_id(&self.seal)?;
            let Some(entry) = pin.desktop_pages(self.seal.key.app_id_digest)?.into_iter()
                .find(|e| e.key == self.seal.key && e.seal == seal) else { return Ok(None) };
            let page = super::super::pool_index::MappedAppPage::scan(pin, &entry)?;
            Ok(page.fast_link().then_some(page))
        }

        // A feature or mapping fallback can link the ordinary tables of
        // a precompile. Its slot namespace still belongs to the same page.
        pub(super) fn precompile_global(&self, mapped: Option<&[u8]>) -> Result<Option<Digest32>, String> {
            if let Some(bytes) = mapped {
                return super::super::pool_symbols::SymArena::desktop_global(bytes).map_err(|_| "invalid pool dictionary".into());
            }
            let Some(page) = self.fast_page().map_err(|e| e.to_string())? else { return Ok(None) };
            Ok(super::super::pool_source::BindingIndex::open(&page).map_err(|e| e.to_string())?.global)
        }

        /// Count physical bodies only on a complete, authenticated precompile.
        /// A live page can have an ordinary O1 body or a missing executable.
        pub(crate) fn is_complete_o3(&self) -> Result<Option<u64>, PoolOpError> {
            use super::super::pool_io;
            use relax_pool_wire::{frame::PackLayout, PoolFileKind, TierRank};
            let pin = &*self.lease;
            let Some(page) = self.fast_page()? else { return Ok(None) };
            let settled = page.is_settled();
            let launch = page.fast_launch()?;
            if launch.header.total_syms == 0 || launch.header.frontier_slots != launch.header.total_syms
                || !(2..=3).contains(&launch.roots.len()) { return Ok(None); }
            for input in launch.feature_stamps.iter() {
                let (arch, stamp) = input?;
                if !host_features_current(arch, stamp) { return Ok(None); }
            }
            let blocks = launch.cold_hashes.len();
            let packs = launch.pack_heads.len();
            let workers = crate::cache::image_workers().min(blocks);
            let per = blocks.div_ceil(workers);
            let check = |worker: usize| -> Result<Option<u64>, PoolOpError> {
                let mut count = 0;
                for i in worker * per..blocks.min((worker + 1) * per) {
                    for row in page.fast_cold_block(i)?.iter() {
                        let row = row?;
                        if row.alias_target != u32::MAX {
                            let target = page.fast_cold_row(row.alias_target)?;
                            if target.alias_target != u32::MAX || target.family != row.family { return Ok(None); }
                            continue;
                        }
                        if row.proof_len == 0 || row.raw_len == 0 || row.pack_idx as usize >= packs { return Ok(None); }
                        let verdict = row.verdict()?;
                        if !verdict.eligible() || verdict.provisional { return Ok(None); }
                        if verdict.rank < TierRank::O3Baseline && !(settled && super::super::pool_stream::cold_o1(verdict)) {
                            return Ok(None);
                        }
                        count += 1;
                    }
                }
                // A stale index cannot stand in for a missing or truncated pack.
                let (pool, lease) = pin.backend();
                for i in (worker..packs).step_by(workers) {
                    let pack = page.fast_pack(i as u32)?;
                    let file = PoolFile { kind: PoolFileKind::Pack, id: pack.entry.pack_id };
                    let handle = pool.pin_file(lease, file)?;
                    if handle.metadata().map_err(pool_io::pool_error)?.len() != pack.entry.file_len { return Ok(None); }
                    let mut head = [0; PackLayout::HEAD_LEN];
                    pool_io::read_exact_at(&handle, 0, &mut head).map_err(pool_io::pool_error)?;
                    if digest(&head) != pack.head_sha256 { return Ok(None); }
                }
                Ok(Some(count))
            };
            let mut results = vec![Ok(None); workers - 1];
            let first = crate::pool::scope(|scope| {
                let check = &check;
                for (i, result) in results.iter_mut().enumerate() {
                    scope.spawn(move || *result = check(i + 1));
                }
                check(0)
            });
            let mut total = 0;
            for result in std::iter::once(first).chain(results) {
                let Some(count) = result? else { return Ok(None) };
                total += count;
            }
            Ok((total > 0).then_some(total))
        }

        /// Whether a preflight found this candidate for the same launch.
        pub fn found_for(&self, workspace: &str, app: &str, flags: &[String]) -> bool {
            self.workspace == workspace && self.package == app && self.flags == flags
        }

        /// A preflight's candidate for the session that launches it, whose
        /// options and build inputs are final now. None: it is another run's.
        pub fn bind(mut self, workspace: &str, app: &str, flags: &[String], session: &Arc<crate::Session>) -> Option<Self> {
            let serves = self.found_for(workspace, app, flags)
                && self.seal.key == desktop_key_for_root(app, "run", self.facts.root_logical, &session.options)
                && self.seal.feature_flags == u64::from(host_abi_flags(&session.options))
                && self.env == build_env(workspace, flags, session, &self.facts.config)
                && self.lease.backend().0.source_sequence() == self.source.sequence;
            if !serves { return None; }
            if !session.options.live {
                // Only a live run patches a source in place.
                for file in Arc::get_mut(&mut self.files)? { file.role = FileRole::Build; }
            }
            Some(self)
        }

        /// Reuse only the paths from preflight. Every input still gets a fresh
        /// stat or content check before launch, even with a deferred watch.
        pub fn recheck(&self) -> Result<(), codedb::Error> {
            let publisher = self.lease.backend().0;
            let probe = self.probe.lock().unwrap_or_else(|e| e.into_inner());
            let probe = probe.as_ref().ok_or(codedb::Error::Stale)?;
            if probe.anchors != Anchors::current(&crate::std_dir()) { return Err(codedb::Error::Stale); }
            let files = &self.files;
            probe.index.recheck_paths_parallel(&self.workspace, self.source.sequence, || publisher.source_sequence(),
                |i, _| files.get(i).map(|w| std::borrow::Cow::Borrowed(w.path.as_str())))
        }

        /// Off the launch: the probe goes, stored first when its stamps are new.
        pub fn release_probe(&self) -> Result<(), String> {
            let Some(probe) = self.probe.lock().unwrap_or_else(|e| e.into_inner()).take() else { return Ok(()) };
            if probe.unsaved { store_probe(&self.dir, &probe.index)?; }
            Ok(())
        }

        /// Snapshot the sources of a live run, and what they include, for its first edit (`under`: those of
        /// one directory; one pinned already keeps its text), on the pool's workers. A file that no longer has the generation's text is
        /// left out: the edit that needs it is refused, and the run restarts.
        pub fn pin_sources(&self, under: Option<&std::path::Path>) {
            let sources: Vec<_> = self.files.iter().filter(|w| matches!(w.role, FileRole::Source | FileRole::Include)
                && under.is_none_or(|dir| std::path::Path::new(&w.path).starts_with(dir)) && !self.pinned.has(&w.path)).collect();
            let workers = crate::cache::image_workers().clamp(1, 4);
            let (pinned, dir) = (&self.pinned, &self.dir);
            crate::pool::scope(|scope| {
                for files in sources.chunks(sources.len().div_ceil(workers).max(1)) {
                    scope.spawn(move || {
                        // The snapshots outlive every compiler generation.
                        let _kept = crate::zone_alloc::kept();
                        let mut writer = pinned.writer(dir);
                        for w in files {
                            if crate::run_threads::run_ending() { break; }
                            let (Some(digest), Ok(Some(bytes))) = (w.content, read(&w.path, false)) else { continue };
                            writer.pin(&w.path, &bytes, digest);
                        }
                    });
                }
            });
        }

        #[cfg(test)]
        pub(crate) fn pinned_sources(&self) -> usize { self.pinned.len() }

        #[cfg(test)]
        pub fn launch(&self, session: &Arc<crate::Session>) -> Result<jit::pool_link::PoolLinkOutcome, String> {
            self.launch_with(session, None, || Ok(())).map(|(out, ())| out)
        }

        pub fn launch_with<T>(&self, session: &Arc<crate::Session>, slabs: Option<&jit::SlabOffer>, setup: impl FnOnce() -> Result<T, String>)
            -> Result<(jit::pool_link::PoolLinkOutcome, T), String> {
            let abi = crate::codegen_id::pool_abi().0;
            let abi_flags = host_abi_flags(&session.options);
            let facts = Arc::new(AppFactEnv::new(&self.seal, abi)?);
            let host = jit::pool_link::PoolHost::desktop(&self.seal, abi, abi_flags)?;
            let request = jit::pool_link::PoolLinkRequest { session, seal: self.seal, source: self.source, current: self.current.clone(),
                dispatch_abi: abi, routes_allocator: self.seal.profile_flags & ROUTES_ALLOCATOR != 0, host: &host, facts: &*facts, callbacks: &self.callbacks,
                workers: crate::cache::image_workers(), cancel: &NeverCancel, slabs };
            let demand = jit::PoolDemandRequest { facts: facts.clone(), abi_flags, reach: Default::default(), cancel: Arc::default() };
            let out = jit::pool_link::launch_paged(&*self.lease, &request, demand, setup).map_err(|e| format!("{e:?}"))?;
            crate::zone_alloc::compiler_trim();
            jit::jit_obs().set_generations(self.source.sequence, self.lease.selector().current.generation);
            Ok(out)
        }

        /// The generation lease is shared by the linker, cold reader and write sink.
        pub(crate) unsafe fn hydrate(&self, session: &Arc<crate::Session>, up: *mut Unit, gate: &Arc<jit::HydrateGate>)
            -> Result<Arc<LivePoolSession>, String> {
            let resuming = gate.resuming();
            gate.set_progress(10, "Opening CodeDB");
            let store = codedb::SealedStore::new(DirectoryStore::desktop(&self.dir, self.current.clone())?, self.seal, self.source);
            // The launch kept no recipe, and one found by its probe never read
            // the root: the recipe is bound to the seal here, before its first use.
            let (saved, recipe) = store.read_root().and_then(|bytes| codedb::CodeDbRoot::decode_recipe(&bytes, self.source.sequence))
                .map_err(|e| format!("CodeDB recipe: {e:?}"))?;
            let table: Vec<u8> = self.callbacks.iter().flat_map(|id| id.0).collect();
            if saved != self.seal || seal(saved.key, &recipe, self.env, saved.feature_flags as u32, &table, saved.profile_flags)? != saved {
                return Err("CodeDB root changed, restart required".into());
            }
            let envs = recipe.desktop_macro_envs(session, &self.workspace, &self.package, &self.flags)?;
            let bridge = gate.pool_bridge().ok_or("missing pool namespace")?;
            if bridge.boot.launch.seal != saved || bridge.boot.launch.source != self.source {
                return Err("inconsistent pool namespace".into());
            }
            let graph = self.precompile_global(bridge.mapped_dictionary())?.map(|g| super::super::pool_dag::Graph::restore(&recipe, g)).transpose()?;
            drop(recipe);
            let front = codedb::DemandFront::open_with_envs(Arc::new(store), session, Arc::default(), envs)?.with_pinned(self.pinned.clone())?;
            let stage = gate.stage_codedb_demand(&front, &std::sync::atomic::AtomicBool::new(false))?;
            let mut cache = Cache::open_pool_only(&stage)?;
            let live = self.attach(&mut cache);
            let exports = bridge.boot.storage.imports.values().map(|f| f.name.clone()).collect();
            let recorder = cache.native_capture(stage.staged(), self.seal, &exports, &[], graph)?;
            let capture = Arc::new(Upgrade { recorder, builds: live.builds.clone(),
                current: self.current.clone(), source: self.source });
            cache.set_pool_capture(capture.clone())?;
            live.upgrade.set(capture).map_err(|_| "duplicate pool upgrade recorder")?;
            let changes = check_restore_inputs(&self.files, gate.edits(), &front).err();
            if let Some(change) = &changes {
                match change {
                    RestoreChange::Saved(paths) => stage.verify_sources(paths),
                    RestoreChange::Fatal(why) => Err(why.clone()),
                }.inspect_err(|e| gate.mark_failed(e.clone()))?;
            }
            // SAFETY: the run pins its unit; attach_pool_front_with_cache acquires
            // the Program owner and installs `cache` inside `gate.finish` before waking compilers.
            unsafe {
                if resuming { Unit::resume_pool_front(up, stage, cache)?; }
                else { Unit::attach_pool_front_with_cache(up, stage, Some(cache), |_| {})?; }
            }
            if let Some(change) = changes { crate::reload::offer_restart(&change.message()); }
            Ok(live)
        }

        pub fn attach(&self, cache: &mut Cache) -> Arc<LivePoolSession> {
            let publisher = self.lease.backend().0.clone();
            LivePoolSession::attach_leased(cache, self.lease.clone(), self.seal.key, self.seal.feature_flags as u32,
                Arc::new(move || (publisher.source_sequence(), 0)), self.source, 0)
        }
    }

    /// Reuse the cold producer's pre-relocation capture for every demand
    /// build. The sparse compiler cannot re-certify an entire launch.
    pub(super) struct Upgrade {
        pub(super) recorder: Arc<super::super::pool_record::PoolRecorder>,
        builds: Arc<AtomicUsize>,
        current: Arc<RwLock<SourceFence>>,
        source: SourceFence,
    }

    impl super::super::pool_capture::Hook for Upgrade {
        // Deferred installs pin this same source via HydrateGate::launch_fence.
        fn recorder(&self) -> Option<&PoolRecorder> { Some(&self.recorder) }

        fn admitted(&self) { self.builds.fetch_add(1, Ordering::Release); }

        fn capture(&self, cache: &mut Cache, u: &Unit, build: &super::super::pool_capture::UnlinkedBuild<'_>) {
            let Ok(source) = self.current.try_read() else { return };
            if *source != self.source || u.fns[build.slot as usize].patch_gen() != 0 { return; }
            let refused = cache.stats.unencodable;
            self.recorder.capture(cache, u, build);
            if cache.stats.unencodable == refused { self.admitted(); }
        }
    }

    impl Upgrade {
        fn freeze(&self, u: &Unit) -> Result<FrozenImage, String> {
            let bridge = u.hydrate.pool_bridge().ok_or("missing pool bridge")?;
            let boot = &bridge.boot;
            let source = self.current.try_read().map_err(|_| "edit in progress")?;
            if *source != self.source || self.source != boot.launch.source { return Err("stale pool upgrade".into()); }
            self.recorder.desktop_delta(u)
        }
    }

    pub(super) struct DesktopImage {
        recipe: AppRecipe,
        probe: Option<(String, Arc<ProbeIndex>)>,
        source: SourceFence,
        pub(super) resident: ResidentRecording,
    }

    /// Installed before the first compile. While the writer is running the
    /// usual deferred record queue keeps the original unpatched builds.
    pub(crate) struct Recording {
        image: OnceLock<Result<DesktopImage, String>>,
        started: AtomicBool,
        epoch: u64,
        presents: bool,
        prepared: OnceLock<()>,
        pub(crate) seeds: Arc<crate::run::StartupWorker>,
    }

    impl Hook for Recording {
        fn ready(&self) -> bool { self.image.get().is_some() }
        fn recorder(&self) -> Option<&PoolRecorder> {
            Some(&self.image.get()?.as_ref().ok()?.resident.recorder)
        }
        fn capture(&self, cache: &mut Cache, u: &Unit, build: &UnlinkedBuild<'_>) {
            if let Some(recorder) = self.recorder() { recorder.capture(cache, u, build); }
        }
    }

    impl Recording {
        pub(crate) fn presents(&self) -> bool { self.presents }

        pub(super) fn image(&self) -> Result<&DesktopImage, String> {
            self.image.get().ok_or("CodeDB pending")?.as_ref().map_err(Clone::clone)
        }

        pub(crate) fn pending(&self) -> bool { !self.ready() }

        /// Only a required write or teardown may wait, outside the owner.
        /// A failed boot may leave before the worker was ever started.
        pub(crate) fn wait(&self) {
            if self.pending() && self.started.load(Ordering::Acquire) && !crate::owner::is_owner() {
                let _budget = crate::pool::suspend();
                let _ = self.image.wait();
            }
        }

        fn current(&self) -> bool {
            Self::current_epoch(self.epoch)
        }

        fn current_epoch(epoch: u64) -> bool {
            !jit::PATCH_OPEN.load(Ordering::Acquire) && jit::RELOADING.load(Ordering::Acquire) == 0
                && jit::patch_epoch() == epoch
        }
    }

    struct PrecompileReady {
        /// The inputs are measured, and the writer reads the front no more until `go`.
        measured: std::sync::mpsc::SyncSender<()>,
        go: std::sync::mpsc::Receiver<()>,
        send: std::sync::mpsc::SyncSender<(Arc<PoolRecorder>, Vec<u32>)>,
        settled: Option<crate::check::Settled>,
    }

    /// Why a writer stops when its compiler reported errors of its own.
    const ABANDONED: &str = "abandoned desktop recording";

    /// A writer that measures the program while the compiler may read it too. Dropped before
    /// `finish`, it waits until the writer has stopped, and nothing was written.
    #[must_use]
    pub(crate) struct MeasuringWrite {
        // Dropped first: a writer waiting for `go` has to end before `pending` waits for it.
        go: std::sync::mpsc::SyncSender<()>,
        measured: std::sync::mpsc::Receiver<()>,
        receive: std::sync::mpsc::Receiver<(Arc<PoolRecorder>, Vec<u32>)>,
        pending: PendingRecording,
    }

    impl MeasuringWrite {
        /// Wait until the writer reads neither the program nor its types. The caller may change
        /// them until `finish`. A failed measurement is reported there.
        pub(crate) fn wait(&self) {
            let _budget = crate::pool::suspend();
            let _ = self.measured.recv();
        }

        /// Compilation needs the measured graph. Only checkpoint and launch
        /// publication need the encoded, certified CodeDB generation.
        pub(crate) fn finish(self) -> Result<(Arc<PoolRecorder>, Vec<u32>, PendingRecording), String> {
            let Self { go, measured: _, receive, pending } = self;
            let _ = go.send(());
            let budget = crate::pool::suspend();
            let Ok((recorder, roots)) = receive.recv() else {
                drop(budget);
                pending.finish()?;
                return Err("missing desktop compiler inputs".into());
            };
            Ok((recorder, roots, pending))
        }
    }

    #[must_use]
    pub(crate) struct DesktopWrite {
        recording: Arc<Recording>,
        capture: crate::run::CaptureLive,
        write: Box<dyn FnOnce(Option<PrecompileReady>) -> Result<DesktopImage, String> + Send>,
    }

    /// The offline driver owns the unit until the writer has released
    /// the front, including on an interrupt or a failed compilation.
    pub(crate) struct PendingRecording(Arc<Recording>);

    impl Drop for PendingRecording {
        fn drop(&mut self) { self.0.wait(); }
    }

    impl PendingRecording {
        pub(crate) fn finish(self) -> Result<(), String> {
            self.0.wait();
            if self.0.image()?.probe.is_none() { return Err("desktop CodeDB probe unavailable".into()); }
            Ok(())
        }
    }

    impl DesktopWrite {
        /// Start measuring the program. Until `wait` returns, the caller only reads it.
        pub(crate) fn measure(self, settled: Option<crate::check::Settled>) -> MeasuringWrite {
            let pending = PendingRecording(self.recording.clone());
            let (measured, inputs) = std::sync::mpsc::sync_channel(1);
            let (go, proceed) = std::sync::mpsc::sync_channel(1);
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            self.start_writer(Some(PrecompileReady { measured, go: proceed, send, settled }));
            MeasuringWrite { go, measured: inputs, receive, pending }
        }

        #[cfg(test)]
        pub(crate) fn precompile(self, settled: Option<crate::check::Settled>) -> Result<(Arc<PoolRecorder>, Vec<u32>, PendingRecording), String> {
            self.measure(settled).finish()
        }

        pub(crate) fn start(self) { self.start_writer(None); }

        fn start_writer(self, ready: Option<PrecompileReady>) {
            let Self { recording, capture, write } = self;
            recording.started.store(true, Ordering::Release);
            let worker = recording.clone();
            let spawn = crate::run_threads::spawn("run-codedb", move || {
                let t = std::time::Instant::now();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _thread = crate::zone_alloc::compiler_thread();
                    write(ready)
                })).unwrap_or_else(|p| Err(format!("CodeDB worker panicked: {}", jit::panic_diagnostic(&*p))));
                // Release waiters before diagnostics, even if stderr is gone.
                let _ = worker.image.set(result);
                drop(capture);
                crate::run::wake_monitor();
                if let Some(Err(e)) = worker.image.get().filter(|image| !matches!(image, Err(e) if e == ABANDONED)) {
                    eprintln!("relax pool: desktop recording unavailable ({e})");
                }
                if crate::preload::trace() {
                    eprintln!("boot-trace: codedb: background recording {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
                }
            });
            if let Err(e) = spawn {
                let _ = recording.image.set(Err(format!("starting CodeDB worker: {e}")));
                eprintln!("relax pool: cannot start CodeDB worker ({e})");
            }
        }
    }

    /// The image stays private until its file witnesses and clocks agree.
    /// Neither the probe nor the pending image borrows the running unit.
    #[must_use]
    pub(crate) struct PendingDesktop<'a> {
        session: &'a LivePoolSession,
        check: Option<(&'a DesktopImage, Arc<jit::FrontShared>)>,
        image: Snapshot,
        verbose: bool,
    }

    enum Snapshot {
        Frozen(FrozenImage),
        /// The dictionary is encoded beside the retiring compiler.
        Encoding(std::sync::mpsc::Receiver<Result<jit::cache_target::TargetPool, String>>),
    }

    impl PendingDesktop<'_> {
        pub(crate) fn take_unbuilt(&mut self) -> Vec<u32> {
            match &mut self.image {
                Snapshot::Frozen(image) => std::mem::take(&mut image.unbuilt),
                Snapshot::Encoding(_) => Vec::new(),
            }
        }

        // With all workers joined and no running program there can be no
        // new front reads. Certify the snapshot while the front is pinned,
        // then encode the dictionary while the compiler retires. The caller
        // joins the returned work before it finishes the image.
        pub(crate) fn certify_precompile(&mut self) -> Result<impl FnOnce() + Send + 'static, String> {
            let (r, _) = self.check.as_ref().ok_or("missing desktop recording")?;
            let Snapshot::Frozen(image) = &mut self.image else { return Err("certified twice".into()) };
            let retire = image.take_dictionary(&r.resident.recorder);
            Self::verify(self.session, self.check.take(), self.verbose)?;
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            let Snapshot::Frozen(image) = std::mem::replace(&mut self.image, Snapshot::Encoding(receive)) else { unreachable!() };
            Ok(move || crate::pool::scope(|scope| {
                scope.spawn(retire);
                let _ = send.send(image.finish());
            }))
        }

        pub(crate) fn finish(self) -> Result<jit::cache_target::TargetPool, String> {
            if !self.session.desktop_current() { return Err(self.session.note_move(SourceMoved::Clocks("stale desktop snapshot"))); }
            let image = match self.image {
                Snapshot::Frozen(image) => image.finish(),
                Snapshot::Encoding(image) => image.recv().map_err(|_| "pool dictionary worker failed")?,
            }?;
            Self::verify(self.session, self.check, self.verbose)?;
            Ok(image)
        }

        fn verify(session: &LivePoolSession, check: Option<(&DesktopImage, Arc<jit::FrontShared>)>, verbose: bool) -> Result<(), String> {
            if let Some((r, front)) = check {
                // Compare the ledgers on the writer. New reads since the
                // owner froze the slots must also belong to this recipe.
                let t = std::time::Instant::now();
                let read = jit::front_read("desktop input ledgers");
                let (prog, _) = read.live(&front).ok_or("retired desktop front")?;
                let sequence = || session.publisher.source_sequence();
                // A ledger also refuses a read the snapshot never sealed, which a new build would
                // only repeat. The checkout moved only if the disk or the clocks say so.
                let refused = |e| {
                    let disk = r.probe.as_ref().is_some_and(|(workspace, probe)|
                        probe.recheck_stamps_parallel(workspace, r.source.sequence, sequence).is_err());
                    if disk || !session.desktop_current() { session.note_move(SourceMoved::Inputs(e)) } else { SourceMoved::Inputs(e).to_string() }
                };
                let inputs = match &r.probe {
                    Some((workspace, probe)) => r.recipe.prepare_inputs(prog, probe, workspace, r.source, sequence).map(Some),
                    None => r.recipe.certify(prog).map(|()| None),
                }.map_err(refused)?;
                drop(read);
                if verbose {
                    eprintln!("relax pool: matched desktop program inputs in {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
                }
                let t = std::time::Instant::now();
                if let Some(inputs) = inputs {
                    inputs.check(sequence).map_err(|e| session.note_move(SourceMoved::Inputs(e)))?;
                }
                if verbose {
                    eprintln!("relax pool: certified desktop files in {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
                }
            }
            if !session.desktop_current() { return Err(session.note_move(SourceMoved::Clocks("stale desktop snapshot"))); }
            Ok(())
        }
    }

    /// The graph's inputs outside the compiler's own file and late-input
    /// ledgers. Reuse the watcher's complete dependency walk on live boots.
    pub fn graph_inputs(sess: &Arc<crate::Session>, g: &crate::unitgraph::Graph, crate_of: &[u32], root: u32, workspace: &str,
        inputs: &crate::reload::Inputs, attrs: Vec<(String, bool)>) -> GraphFacts {
        let mut facts = GraphFacts::of_graph(sess, g, crate_of, root, crate::reload::watch_events::pool_inputs(inputs));
        let script = facts.scripts.entry(root).or_default();
        for (name, fw) in attrs {
            if !script.link_libs.iter().any(|(n, (f, _))| *n == name && *f == fw)
                && !g.native.as_ref().is_some_and(|lib| lib.statics.contains(&name)) {
                script.link_libs.push((name, (fw, false)));
            }
        }
        let mut add = |name: String, kind| { facts.inputs.insert((root, Input { name, kind })); };
        if let Some(receipt) = crate::run::native_receipt() {
            add(receipt.into(), InputKind::BuildScript);
            if let Some(lib) = &g.native { add(lib.path.clone(), InputKind::BuildScript); }
        }
        for dir in Path::new(workspace).ancestors() {
            for file in ["Cargo.toml", "Cargo.lock", ".cargo/config", ".cargo/config.toml"] {
                add(dir.join(file).display().to_string(), InputKind::Manifest);
            }
        }
        let anchors = Anchors::current(&crate::std_dir());
        if let Some(home) = anchors.unanchored("\0cargo\0") {
            for file in ["config", "config.toml"] { add(format!("{home}/{file}"), InputKind::Manifest); }
        }
        add(format!("{}/substitutes.txt", crate::std_dir()), InputKind::Source);
        facts
    }

    /// A directory's CodeDB input is its sorted (name, kind) listing.
    /// Temporary files can turn over the stamp without changing that input.
    /// Only a stable observation from before loading can prove this.
    pub(crate) struct GraphStart {
        started: u128,
        packages: BTreeMap<String, (u64, Vec<(String, bool)>)>,
    }

    impl GraphStart {
        pub(crate) fn new(boot: std::time::SystemTime) -> Self {
            Self { started: boot.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos(), packages: BTreeMap::new() }
        }

        fn listing(dir: &str) -> Option<Vec<(String, bool)>> {
            // Use the recipe's ordering and entry kinds, but fail closed on
            // an unreadable child instead of comparing partial listings.
            Some(crate::vfs::read_dir_entries(dir).ok()?.into_iter().map(|e| (e.name, e.is_dir)).collect())
        }

        pub(crate) fn observe_package(&mut self, dir: &str, resolving: std::time::SystemTime) {
            if dir.is_empty() || self.packages.contains_key(dir) { return; }
            let Some(stat) = crate::vfs::file_stat(dir) else { return };
            let before = resolving.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            if u128::from(stat.ctime_ns.max(stat.mtime_ns)) >= before { return; }
            let Some(entries) = Self::listing(dir) else { return };
            if crate::vfs::file_stat(dir) == Some(stat) {
                self.packages.insert(dir.into(), (stat.ino, entries));
            }
        }

        fn stamp(&self, input: &Input) -> Result<Option<crate::vfs::FileStat>, SourceMoved> {
            let moved = || SourceMoved::GraphInput(input.name.clone());
            let Some(stat) = crate::vfs::file_stat(&input.name) else {
                return if self.packages.contains_key(&input.name) { Err(moved()) } else { Ok(None) };
            };
            if u128::from(stat.ctime_ns.max(stat.mtime_ns)) >= self.started {
                let unchanged = input.kind == InputKind::Directory && self.packages.get(&input.name).is_some_and(|(ino, entries)| {
                    stat.ino == *ino && Self::listing(&input.name).as_ref() == Some(entries)
                        && crate::vfs::file_stat(&input.name) == Some(stat)
                });
                if !unchanged { return Err(moved()); }
            }
            Ok(Some(stat))
        }
    }

    #[cfg(all(test, unix))]
    #[test]
    fn desktop_precompile_directory_churn_preserves_only_the_same_listing() {
        isolated_test!(desktop_precompile_directory_churn_preserves_only_the_same_listing);
        use crate::run::desktop_pool_tests::Checkout;
        let checkout = Checkout::new();
        let dir = Input { name: checkout.path().into(), kind: InputKind::Directory };
        let manifest = checkout.0.join("Cargo.toml");
        std::fs::write(&manifest, "[workspace]\n").unwrap();
        // Bracket setup independently of the file system's timestamp precision.
        let mut start = GraphStart::new(std::time::UNIX_EPOCH);
        start.observe_package(&dir.name, std::time::SystemTime::now() + std::time::Duration::from_secs(60));
        let temporary = checkout.0.join("temporary");
        std::fs::write(&temporary, b"").unwrap();
        assert!(matches!(start.stamp(&dir), Err(SourceMoved::GraphInput(_))));
        std::fs::remove_file(temporary).unwrap();
        assert!(start.stamp(&dir).unwrap().is_some());
        std::fs::write(&manifest, "[workspace]\nmembers = []\n").unwrap();
        let file = Input { name: manifest.display().to_string(), kind: InputKind::Manifest };
        assert!(matches!(start.stamp(&file), Err(SourceMoved::GraphInput(_))));
        std::fs::remove_file(manifest).unwrap();
        assert!(matches!(start.stamp(&dir), Err(SourceMoved::GraphInput(_))));
    }

    impl LivePoolSession {
        /// Before any slot has been allocated. The resident compiler and the
        /// later linker must agree on immutable thunks from slot zero onward.
        pub(crate) fn record_desktop(self: &Arc<Self>, cache: &mut Cache, u: &mut Unit, workspace: &str, flags: &[String], mut facts: GraphFacts,
            main: DefId, profile: u64, callbacks: &[DefId], boot: GraphStart) -> Result<DesktopWrite, String> {
            // The resolver and the deferred recipe must describe the same
            // inputs, including paths that disappeared or were absent at boot.
            let stamps = facts.files().map(|(_, input)| boot.stamp(input).map_err(|why| self.note_move(why)))
                .collect::<Result<Vec<_>, _>>()?;
            let precompile = u.cache_target_only;
            if precompile && u.session.options.check_target != crate::options::CheckTarget::Host {
                return Err("incompatible native pool partition".into());
            }
            let abi_flags = host_abi_flags(&u.session.options);
            let root = facts.root;
            let mut profile_flags = profile & (PRESENTS | WINDOW_HOST);
            let mut callbacks = callbacks.to_vec();
            if profile_flags & WINDOW_HOST != 0 && u.routes_allocator {
                if let Some((_, entries)) = crate::domain::ProgramAllocatorCtx::entries(u)? {
                    profile_flags |= PROGRAM_ALLOCATOR;
                    callbacks.extend(entries);
                }
            }
            // A receipt pins the library and therefore its ordered stub table.
            // Only structural ids cross a run boundary, never process addresses.
            let mut table = Vec::new();
            if !callbacks.is_empty() {
                let anchors = Anchors::current(&crate::std_dir());
                let crates = crate_logical_ids(&u.prog, &anchors)?;
                let mut arena = super::super::pool_symbols::SymArena::new();
                for &d in &callbacks {
                    use super::super::{pool_identity::DefPathId, pool_symbols::{DefBytes, Node}};
                    let k = crates[u.prog.def(d).krate as usize];
                    let def = DefBytes(DefPathId::of(&u.prog, k, d, &anchors)?.bytes().into());
                    let id = arena.intern(k.0, Node::Instance { def, args: Vec::new() }).map_err(|_| "invalid native callback")?;
                    table.extend_from_slice(&arena.sym(id).0);
                }
            }
            facts.provided_host = Some(codedb::ProvidedHost { key: host(&table), entries: u.provided.iter().map(|(k, _)|
                codedb::HostEntry { name: u.prog.syms.str(u.prog.crates[*k as usize].name).into(),
                    status: codedb::HostStatus::Matched, detail: String::new() }).collect() });
            let env = build_env(workspace, flags, &u.session, &crate::crates::config_env());
            let partition = crate::run::desktop_pool_root(workspace, false).map_err(|e| e.to_string())?;
            let workspace = workspace.to_owned();
            let routes_allocator = u.routes_allocator;
            let snapshot = codedb::WriteSnapshot::new(&u.prog);
            let slots = ResidentSlots::reserve(u, root, main, &callbacks)?;
            if !u.immutable_dispatch() { return Err("legacy target dispatch".into()); }
            let recording = Arc::new(Recording {
                epoch: jit::patch_epoch(), presents: profile_flags & PRESENTS != 0, image: OnceLock::new(),
                started: AtomicBool::new(false), prepared: OnceLock::new(), seeds: Default::default(),
            });
            cache.set_pool_capture(recording.clone())?;
            self.recording.set(recording.clone()).map_err(|_| "duplicate desktop recorder")?;
            let session = self.clone();
            let front = u.front.clone();
            // A settle must retain the type side for unkeyed records,
            // including the intervals before main and after the front read.
            let capture = crate::run::CaptureLive::enter();
            Ok(DesktopWrite { recording, capture, write: Box::new(move |mut ready| {
                // The compiler that waits for the recipe reads an earlier image next, if there is one,
                // and needs the definitions by path for it.
                let mut earlier = if precompile { PoolRecorder::find_first(session.publisher.clone(), &session.key) } else { None };
                let mut measure = |prog: &crate::program::Program, tcx: &crate::tcx::Tcx, base: Option<codedb::StdBase>| {
                    let earlier = earlier.take();
                    let reads = earlier.is_some();
                    let (recipe, base, paths, first) = crate::pool::scope(|scope| {
                        let first = earlier.map(|first| scope.spawn(move || PoolRecorder::open_first(first)));
                        if !session.desktop_current() { return Err(session.note_move(SourceMoved::Clocks("stale desktop source"))); }
                        let paths = reads.then(|| scope.spawn(|| PoolRecorder::index_paths(prog)));
                        let (recipe, base) = snapshot.measure(prog, tcx, &facts, base)
                            .map_err(|e| format!("CodeDB recipe: {e:?}"))?;
                        let paths = paths.map(|job| job.join().map_err(|_| "definition path worker failed")).transpose()?.transpose()?;
                        let first = first.map(|job| job.join().map_err(|_| "earlier image worker failed")).transpose()?;
                        Ok::<_, String>((recipe, base, paths, first))
                    })?;
                    for ((_, input), before) in facts.files().zip(&stamps) {
                        if crate::vfs::file_stat(&input.name) != *before { return Err(session.note_move(SourceMoved::GraphInput(input.name.clone()))); }
                    }
                    let saved = seal(session.key, &recipe, env, abi_flags, &table, profile_flags)?;
                    if routes_allocator != (saved.profile_flags & ROUTES_ALLOCATOR != 0)
                        || saved.abi != crate::codegen_id::pool_abi().0 || saved.feature_flags != u64::from(host_abi_flags(&prog.session.options)) {
                        return Err("incompatible native pool partition".into());
                    }
                    let recorder = crate::pool::scope(|scope| {
                        let witnessed = scope.spawn(|| witnesses(&recipe).map(|_| ()).map_err(|e| format!("desktop inputs: {e:?}")));
                        let recorder = PoolRecorder::new(prog, None, saved, &slots.exports, &[], Default::default()).and_then(|mut recorder| {
                            if precompile { recorder.measure(prog, tcx, &recipe)?; }
                            Ok(recorder)
                        });
                        witnessed.join().unwrap_or_else(|e| std::panic::resume_unwind(e))?;
                        recorder
                    })?;
                    Ok::<_, String>(((recipe, base, saved, recorder), (paths, first)))
                };
                // Only a live front behind this read guard may supply the
                // snapshot's queries. Never request the owner from this worker.
                let mut read = jit::front_read("desktop CodeDB");
                let (prog, tcx) = read.live(&front).ok_or("retired desktop front")?;
                if !session.desktop_current() { return Err(session.note_move(SourceMoved::Clocks("stale desktop front"))); }
                if prog.has_edit_versions() { return Err("stale desktop front".into()); }
                let shared = codedb::StdBase::desktop(&partition);
                let folder = |base: &Option<codedb::StdBase>| base.as_ref().map(|base| base.folder().to_owned());
                let base = match ready.as_mut().and_then(|r| r.settled.take()) {
                    Some(s) if s.epoch == tcx.collect_epoch.load(Ordering::SeqCst) && folder(&s.base) == folder(&shared) => s.base,
                    _ => codedb::settle_app_declarations(prog, tcx, shared),
                };
                let (mut inputs, (paths, first)) = measure(prog, tcx, base)?;
                if let Some(PrecompileReady { measured, go, .. }) = &ready {
                    // The compiler read the program beside this. It retires what neither needs
                    // again before it lets the writer go on.
                    drop(read);
                    let _ = measured.send(());
                    go.recv().map_err(|_| ABANDONED)?;
                    read = jit::front_read("desktop CodeDB");
                    let (prog, tcx) = read.live(&front).ok_or("retired desktop front")?;
                    // The recipe can lack an input that was read beside it.
                    if !inputs.0.has_late_reads(prog).map_err(|e| format!("CodeDB recipe: {e:?}"))? { inputs = measure(prog, tcx, inputs.1)?.0; }
                }
                let (prog, tcx) = read.live(&front).ok_or("retired desktop front")?;
                let (recipe, base, saved, recorder) = inputs;
                // Opened once, for whichever recorder the measurement ended with.
                if let Some(paths) = paths { paths(&recorder); }
                if let Some(first) = first { first(&recorder); }
                let resident = slots.bind(Arc::new(recorder));
                if let Some(PrecompileReady { send, .. }) = ready {
                    let ResidentRecording { recorder, roots, callbacks } = &resident;
                    let ids = roots.ctors.iter().copied().chain(roots.lang).chain([roots.main]).chain(callbacks.iter().copied()).collect();
                    send.send((recorder.clone(), ids)).map_err(|_| "desktop compiler retired")?;
                }
                let source = SourceFence { sequence: session.source.sequence, seal: saved.source_seal };
                let dir = crate::pack::desktop_codedb(&partition, &saved, true)?;
                if !table.is_empty() {
                    crate::pack::write_atomic(&dir, "callbacks", &table).map_err(|e| e.to_string())?;
                }
                let store = codedb::SealedStore::new(DirectoryStore::desktop(&dir, Arc::new(RwLock::new(source)))?, saved, source);
                let current = || session.desktop_current();
                let generation = snapshot.encode(&store, prog, tcx, &recipe, false, base.as_ref(), current)
                    .map_err(|e| format!("CodeDB encode: {e:?}"))?;
                drop(read);
                let commit = generation.publish(|| {
                    if !current() { return Err(codedb::Error::Stale); }
                    let read = jit::front_read("desktop CodeDB commit");
                    let (prog, _) = read.live(&front).ok_or(codedb::Error::Stale)?;
                    snapshot.check_files(prog)?;
                    recipe.certify(prog)?;
                    if !current() { return Err(codedb::Error::Stale); }
                    Ok(read)
                }).map_err(|e| format!("CodeDB commit: {e:?}"))?;
                jit::jit_obs().inc_codedb_logical_bytes(commit.root_len + commit.segments.iter().map(|s| s.len).sum::<u64>());
                // The root is new: a probe of the one it replaced must not serve it. A
                // warm boot makes the probe again when this one cannot be written.
                let _ = std::fs::remove_file(dir.join(PROBE));
                let mut probe = None;
                if source.sequence == 0 {
                    if let Ok((config, _)) = crate::resolve::cargo_env(&workspace) {
                        if let Ok((index, _)) = ProbeIndex::from_recipe(saved, &recipe, commit.root_len, &workspace, &config, 0,
                            || session.publisher.source_sequence()) {
                            let written = store_probe(&dir, &index);
                            if precompile { written?; }
                            probe = Some((workspace, Arc::new(index)));
                        }
                    }
                }
                if !session.desktop_current() { return Err(session.note_move(SourceMoved::Clocks("stale desktop source"))); }
                Ok(DesktopImage { recipe, probe, source, resident })
            }) })
        }

        pub(crate) fn upgrading(&self) -> bool { self.upgrade.get().is_some() }

        pub(crate) fn upgrades_flushed(&self) -> bool {
            !self.state().writing && self.upgrade.get().is_some_and(|up| !up.recorder.has_pending())
        }

        fn prepare_calls(&self, u: &mut Unit, shutdown: bool) {
            let Some(r) = self.recording.get() else { return };
            if u.cache.is_none() || !self.desktop_current() { return; }
            let Ok(image) = r.image() else { return };
            let ResidentRecording { recorder, roots, callbacks } = &image.resident;
            r.prepared.get_or_init(|| recorder.prepare_desktop_calls(u, roots, callbacks));
            let mut startup = if shutdown { r.seeds.take_traversal() } else { None };
            if shutdown { recorder.prepare_shutdown(u, startup.as_mut()); }
            // A provisional launch callback may never execute in this run.
            // Retry it alongside real calls before the first and settled
            // snapshots, and include calls made during teardown at exit.
            recorder.recover_calls(u, image.resident.startup_slots(), shutdown, startup.as_ref());
        }

        pub fn prepare_callbacks(&self, u: &mut Unit) { self.prepare_calls(u, false); }

        pub(crate) fn recover_startup(&self, u: &mut Unit, slots: &mut std::collections::VecDeque<u32>) -> usize {
            let Some(r) = self.recording.get().filter(|_| self.desktop_current()) else { slots.clear(); return 0 };
            let Ok(image) = r.image() else { slots.clear(); return 0 };
            image.resident.recorder.recover_startup(u, slots)
        }

        pub(crate) fn prepare_shutdown(&self, u: &mut Unit) { self.prepare_calls(u, true); }

        pub fn finish_desktop(&self, u: &Unit) -> Result<jit::cache_target::TargetPool, String> {
            self.prepare_desktop(u)?.finish()
        }

        pub(crate) fn begin_precompile(self: &Arc<Self>, recorder: &PoolRecorder, u: &Unit, roots: &[u32], force: bool) -> Result<(), String> {
            recorder.begin_stream(self.publisher.clone(), Arc::downgrade(self), u, roots, force)
        }

        pub(in crate::cache) fn prepare_checkpoint(&self, u: &Unit, seal: AppSeal)
            -> Result<impl FnOnce(&super::super::pool_pack::IndexModel, &mut super::super::pool_index::InstallBase)
                -> Result<bool, String> + Send + 'static, String> {
            // Seal the input ledger while all consumers of this wave have
            // joined. The writer needs neither the unit nor the recorder.
            let recording = self.recording.get().ok_or("no desktop recording")?;
            recording.wait();
            let r = recording.image()?;
            PendingDesktop::verify(self, Some((r, u.front.clone())), u.session.options.verbose)?;
            let (source, epoch, probe) = (r.source, recording.epoch, r.probe.clone());
            let (publisher, clocks, moved) = (self.publisher.clone(), self.clocks.clone(), self.moved.clone());
            let PublishRequest { overlay_gen, attempts, .. } = self.request();
            Ok(move |model: &super::super::pool_pack::IndexModel, base: &mut super::super::pool_index::InstallBase| {
                // Disk inputs and source clocks must still match after the
                // last immutable metadata pack has been written.
                let refuse = |why: SourceMoved| {
                    let text = why.to_string();
                    let _ = moved.set(why);
                    text
                };
                if let Some((workspace, index)) = probe {
                    index.recheck_stamps_parallel(&workspace, source.sequence, || publisher.source_sequence())
                        .map_err(|e| refuse(SourceMoved::Inputs(e)))?;
                }
                if !Recording::current_epoch(epoch) || clocks() != (source.sequence, overlay_gen) {
                    return Err(refuse(SourceMoved::Clocks("stale desktop snapshot")));
                }
                publisher.checkpoint(PublishRequest { source, overlay_gen, attempts, cancel: &NeverCancel }, &seal, model, base)
            })
        }

        /// Take it before the scope that publishes: no way out of a precompile leaves the slabs' thread.
        pub(crate) fn slabs_end(&self) -> crate::cache::pool_publish::SlabsEnd<'_, DesktopPool> { self.publisher.slabs_end() }

        pub(crate) fn collect_precompile(&self) -> Result<u64, String> {
            match self.publisher.retire_previous(self.request()) {
                PublishOutcome::Committed(_) => self.sweep(),
                other => Err(format!("retiring precompile generation: {other:?}")),
            }
        }

        fn desktop_current(&self) -> bool {
            self.recording.get().is_none_or(|r| r.current())
                && (self.clocks)() == (self.source.sequence, self.overlay_gen)
        }

        /// Keep the first move this session saw and say why the build stops.
        fn note_move(&self, why: SourceMoved) -> String {
            let text = why.to_string();
            let _ = self.moved.set(why);
            text
        }

        /// The checkout moved under this session's snapshot. A build that failed for it can start
        /// again over the edited sources; any other failure would only repeat.
        pub(crate) fn sources_moved(&self) -> Option<&SourceMoved> { self.moved.get() }

        pub(crate) fn prepare_desktop(&self, u: &Unit) -> Result<PendingDesktop<'_>, String> {
            let verbose = u.session.options.verbose;
            if !self.desktop_current() { return Err(self.note_move(SourceMoved::Clocks("stale desktop source"))); }
            if let Some(upgrade) = self.upgrade.get() {
                return Ok(PendingDesktop { session: self, check: None, image: Snapshot::Frozen(upgrade.freeze(u)?), verbose });
            }
            let r = self.recording.get().ok_or("no desktop recording")?.image()?;
            let image = if self.state().started { r.resident.recorder.desktop_delta(u) } else { r.resident.freeze(u) }?;
            Ok(PendingDesktop { session: self, check: Some((r, u.front.clone())), image: Snapshot::Frozen(image), verbose })
        }

        pub fn publish_desktop(&self, image: jit::cache_target::TargetPool) -> Result<usize, String> {
            if !self.desktop_current() { return Err(self.note_move(SourceMoved::Clocks("stale desktop source"))); }
            let fence = self.upgrade.get().map(|u| u.current.try_read().map_err(|_| "edit in progress")).transpose()?;
            let (source, recorder, probe) = if let Some(upgrade) = self.upgrade.get() {
                if fence.as_deref() != Some(&upgrade.source) {
                    return Err("stale desktop pool upgrade".into());
                }
                (upgrade.source, &upgrade.recorder, None)
            } else {
                let r = self.recording.get().ok_or("no desktop recording")?.image()?;
                (r.source, &r.resident.recorder, r.probe.as_ref())
            };
            let packed = image.checked.packed_count();
            let submitted = image.functions.clone();
            // The publisher checks for cancellation between encoder and
            // storage steps. Each checkpoint is progress for the exit guard.
            struct Publishing<'a>(&'a AtomicUsize, Option<&'a Recording>);
            impl relax_pool_wire::Cancel for Publishing<'_> {
                fn cancelled(&self) -> bool {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    self.1.is_some_and(|r| !r.current())
                }
            }
            let request = PublishRequest { source, cancel: &Publishing(&self.write_progress, self.recording.get().map(Arc::as_ref)), ..self.request() };
            let mut retained = None;
            let publication = if self.state().started || self.upgrade.get().is_some() {
                retained = self.state().recorded.take();
                match self.publisher.publish_delta(request, &image, &mut retained) {
                    PublishOutcome::Committed(done) => done,
                    other => return Err(format!("pool upgrade: {other:?}")),
                }
            } else {
                image.write_image(&self.publisher, request, false, &mut retained, || {
                    self.desktop_current() && probe.is_none_or(|(workspace, index)|
                        index.recheck_stamps_parallel(workspace, source.sequence, || self.publisher.source_sequence()).is_ok())
                })?
            };
            jit::jit_obs().inc_pool_bytes(publication.report.bytes_written);
            drop(fence);
            // Ack only the published objects. A later O3 build for the same
            // slot, or any build arriving during I/O, belongs to the next write.
            let bodies = if packed != 0 {
                let mut receipt = retained.take().filter(|image| image.winners().count() == packed)
                    .ok_or("unacknowledged installation")?;
                // Only the offline installer discards a complete image on
                // commit. Its index, symbol arena and claims are independent.
                let index = std::mem::take(&mut receipt.model);
                crate::pool::scope(|scope| {
                    scope.spawn(move || drop(index));
                    scope.spawn(move || drop(receipt));
                    recorder.end_stream();
                });
                packed
            } else {
                retained.as_ref().map_or(0, |model|
                    recorder.committed_objects(&submitted, &publication.report.refused, |family, id| model.winner(family, id)))
            };
            jit::jit_obs().set_generations(source.sequence, publication.selector.current.generation);
            if self.recording.get().is_none() { drop(retained.take()); }
            let mut state = self.state();
            state.started = true;
            state.recorded = retained;
            state.stored += bodies;
            Ok(bodies)
        }
    }
}

/// G-ALLOWLIST: the files under `root` that are neither a PoolV2 file (`code/`), a CodeDB file
/// (`codedb/`) nor one of `keep` (a test's own inputs; an entry ending in `/` keeps that folder).
/// The v1 store's bookkeeping (`live/<build>` locks, `sets/` lists) is admitted until the v1
/// Store retires; the callers' legacy counters still prove no v1 store is mapped, read or written.
#[cfg(test)]
pub(crate) fn persisted_outside_allowlist(root: &std::path::Path, keep: &[&str]) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) { walk(&path, out) } else { out.push(path) }
        }
    }
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    let named = |file: &str, n: usize, suffix: &str| file.strip_suffix(suffix).is_some_and(|h| hex(h, n));
    let allowed = |rel: &str| {
        let parts: Vec<&str> = rel.split('/').collect();
        if let Some(at) = parts.iter().position(|&p| p == "codedb") {
            // App roots and std bases pin immutable crate segments by digest.
            if let ["segments", file] = &parts[at + 1..] {
                return *file == "root.lock" || named(file, 64, ".meta");
            }
            if let ["base", file] = &parts[at + 1..] { return hex(file, 64); }
            return matches!(&parts[at + 1..], [seal, file] if hex(seal, 64)
                && (matches!(*file, "root" | "root.lock" | "callbacks" | "probe") || named(file, 64, ".meta")));
        }
        let v1_set = |file: &str| named(file, 16, ".retiring")
            || file.split_once('-').is_some_and(|(build, program)| hex(build, 16) && hex(program, 16));
        match parts[..] {
            [.., "live", file] if hex(file, 16) => return true,
            [.., "sets", file] if v1_set(file) => return true,
            _ => {}
        }
        let Some(at) = parts.iter().position(|&p| p == "code") else { return false };
        // `code/[<checkout>/[<policy>/]]{selector.bin, selector.old, selector.lock, epoch, indices/<id>.idx, packs/<id>.pack,
        // leases/<pid>-<n>.lease, slabs/{slabs.lock, launch-<app>, {base,app}-<key>.{slab,side}}}`
        match parts[at + 1..].iter().rev().collect::<Vec<_>>()[..] {
            [file, ..] if matches!(*file, "selector.bin" | "selector.old" | "selector.lock" | "epoch") => true,
            [file, dir, ..] if *dir == "indices" => named(file, 32, ".idx"),
            [file, dir, ..] if *dir == "packs" => named(file, 32, ".pack"),
            [file, dir, ..] if *dir == "leases" => file.ends_with(".lease"),
            [file, dir, ..] if *dir == "slabs" => *file == "slabs.lock" || file.strip_prefix("launch-").is_some_and(|f| hex(f, 64)) || file.strip_prefix("base-").or(file.strip_prefix("app-"))
                .is_some_and(|f| named(f, 64, ".slab") || named(f, 64, ".side")),
            _ => false,
        }
    };
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut outside: Vec<String> = files.iter().filter_map(|path| {
        let rel = path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
        let kept = keep.iter().any(|k| *k == rel || k.ends_with('/') && rel.starts_with(k));
        (!kept && !allowed(&rel)).then_some(rel)
    }).collect();
    outside.sort();
    outside
}

#[cfg(test)]
macro_rules! closure_fixture {
    ($items:literal) => { concat!(r#"#![no_std]
    #[lang = "fn_once"] trait FnOnce<Args> {
        #[lang = "fn_once_output"] type Output;
        extern "rust-call" fn call_once(self, args: Args) -> Self::Output;
    }
    #[lang = "fn_mut"] trait FnMut<Args>: FnOnce<Args> {
        extern "rust-call" fn call_mut(&mut self, args: Args) -> Self::Output;
    }
    #[lang = "fn"] trait Fn<Args>: FnMut<Args> {
        extern "rust-call" fn call(&self, args: Args) -> Self::Output;
    }
"#, $items) };
}

#[cfg(test)]
pub(super) const NAMED_PREDICATE_SOURCE: &str = closure_fixture!(r#"
    static mut AGAIN: bool = false;
    #[inline(never)] fn choose<F: Fn(u64) -> u64>(test: F) -> u64 {
        let ready = unsafe { let old = AGAIN; AGAIN = true; old };
        if ready { test(41) } else { 7 }
    }
    #[inline(never)] fn transform<F: Fn(u64) -> u64>(x: u64, apply: F) -> u64 { apply(x) }
    #[inline(never)] fn advance(x: u64) -> u64 { transform(x, |n: u64| n + 1) }
    #[inline(never)] fn value(x: u64) -> u64 { x }
    #[inline(never)] fn forward(x: u64) -> u64 { value(x) }
    pub extern "C" fn main() -> u64 { choose(|x: u64| advance(forward(x))) }
"#);

#[cfg(all(test, unix))]
pub(crate) use tests::with_precompiled_desktop;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cache::{image::ImageTierStatus, CacheCell, OpenFrom, PoolBackendMode};
    use crate::jit::{self, FnKey, Unit};
    use crate::owner::{call, Class};
    use crate::run::desktop_pool_tests::Checkout;
    use relax_pool_wire::{index::FunctionEntry, page::{PageEntry, PageKind}};

    #[test]
    fn pool_file_id_anchors_external_std() {
        isolated_test!(pool_file_id_anchors_external_std);
        let target = Anchors::of(&[("ws", "/src"), ("std", "/std")], "/std");
        let path = "/std/core/src/fmt/mod.rs";
        let key = "\0std\0core/src/fmt/mod.rs";
        assert_eq!(target.anchored(path).as_deref(), Some(key));
        assert_eq!(target.unanchored(key).as_deref(), Some(path));
        let id = pool_file_id(&target, path).unwrap();
        let installed = Anchors::current("/installed/std");
        assert_eq!(pool_file_id(&installed, "/installed/std/core/src/fmt/mod.rs"), Some(id));
        assert_eq!(pool_file_id(&installed, "/installed/stdx/core/src/fmt/mod.rs"), None);
        let run = installed.dirs().find(|&(tag, _)| tag == "run").unwrap().1;
        let nested = Anchors::current(&format!("{run}/std"));
        assert_eq!(nested.anchored(&format!("{run}/std/core/lib.rs")).as_deref(), Some("\0run\0std/core/lib.rs"));
    }

    #[test]
    fn the_default_relax_home_spelled_out_is_no_build_input() {
        isolated_test!(the_default_relax_home_spelled_out_is_no_build_input);
        let user = std::env::temp_dir().join("relax-home-input");
        std::env::set_var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }, &user);
        let default = user.join(".relax");
        let other = user.join("other");
        for (value, input) in [(None, None), (Some(std::path::PathBuf::new()), None), (Some(default.clone()), None),
            (Some(default.join("")), None), (Some(other.join("")), Some(&other))] {
            match &value {
                Some(value) => std::env::set_var("RELAX_HOME", value),
                None => std::env::remove_var("RELAX_HOME"),
            }
            assert_eq!(crate::unit_cache::input_var("RELAX_HOME"), input.map(|p| p.clone().into_os_string()), "{value:?}");
            assert_eq!(crate::gitstore::relax_home(), *input.unwrap_or(&default), "{value:?}");
        }
    }

    #[test]
    fn pre_frontend_desktop_lookup_matches_loaded_crate() {
        isolated_test!(pre_frontend_desktop_lookup_matches_loaded_crate);
        use crate::cache::pool_desktop::DesktopLookup;
        let checkout = Checkout::new();
        let path = checkout.0.join("main.rs");
        std::fs::write(&path, "#![no_std]\npub fn main() {}").unwrap();
        let path = path.to_str().unwrap();
        let session = Arc::new(crate::Session::default());
        let options = &session.options;
        let launch = DesktopLaunch { app: "package", mode: "run", root: 0, abi_flags: host_abi_flags(options) };
        let anchors = Anchors::current(&crate::std_dir());
        let root = crate_logical_id(&anchors, "binary", path, None, 0);
        let probe = || DesktopLookup::probe(checkout.path(), launch.app, launch.mode, root, options).unwrap();
        assert!(probe().is_none());
        assert!(!checkout.0.join("isolated").exists());
        let pool = DesktopPool::at(&crate::dirs::cache_dir(), &checkout.0, Mode::On).unwrap().unwrap();
        let found = probe().unwrap();
        assert_eq!(found.partition, pool.layout().root());
        let mut prog = Program::new(&session);
        prog.load_crate("binary", path, 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        assert_eq!(found.key, desktop_key(&prog, &launch).unwrap());
        assert_ne!(found.key, desktop_key_for_root(launch.app, "test", root, options));
        for (node, selection) in [(Some(3), 0), (None, 42)] {
            let other = crate_logical_id(&anchors, "binary", path, node, selection);
            assert_ne!(found.key, desktop_key_for_root(launch.app, launch.mode, other, options));
        }
    }

    /// One launch of the program in `checkout`.
    struct Run {
        unit: Box<Unit>,
        main: u32,
        session: Option<Arc<LivePoolSession>>,
    }

    fn launch(checkout: &Checkout, mode: Mode) -> Run {
        launch_with(checkout, mode, None, 0)
    }

    fn launch_with(checkout: &Checkout, mode: Mode, facts: Option<crate::codedb::GraphFacts>, profile: u64) -> Run {
        let (run, writer) = prepare_launch(checkout, mode, facts, profile, false);
        if let Some(writer) = writer {
            writer.start();
            let recording = run.session.as_ref().unwrap().recording.get().unwrap();
            recording.wait();
            recording.image().unwrap();
        }
        run
    }

    const SINGLE_CRATE: &[(&str, &str)] = &[("pool_desktop_run", "main.rs")];

    fn prepare_launch(checkout: &Checkout, mode: Mode, facts: Option<crate::codedb::GraphFacts>, profile: u64, precompile: bool)
        -> (Run, Option<desktop::DesktopWrite>) {
        prepare_chain(checkout, mode, facts, profile, precompile, SINGLE_CRATE)
    }

    /// Each crate depends on its predecessor. The last crate is the launch root.
    fn prepare_chain(checkout: &Checkout, mode: Mode, facts: Option<crate::codedb::GraphFacts>, profile: u64, precompile: bool,
        crates: &[(&str, &str)]) -> (Run, Option<desktop::DesktopWrite>) {
        let mut session = crate::Session::default();
        if !precompile { session.options.ctfe = crate::options::Ctfe::Off; }
        session.options.tier1 = true;
        session.options.live = true;
        session.options.tyck_ahead = false;
        let session = Arc::new(session);
        let mut prog = Program::new(&session);
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let mut root = None;
        for &(name, file) in crates {
            let deps = root.map(|k: u32| (prog.crates[k as usize].name, k)).into_iter().collect();
            root = Some(prog.load_crate(name, checkout.0.join(file).to_str().unwrap(), 2021, cfg.clone(), deps).unwrap());
        }
        let root = root.unwrap();
        if crates.len() > 1 { prog.resolve_imports(); }
        let mut tcx = crate::tcx::Tcx::new();
        // A precompile leaves coherence to its check, which then has the errors.
        if precompile { tcx.collect_declarations(&prog); } else { tcx.collect(&prog); }
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let entry = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == "main").unwrap();
        let from = OpenFrom::from_boot(&prog, &tcx, &[], None);
        let mut cache = if facts.is_some() {
            Cache::open_pool_from(from, mode, None).unwrap()
        } else {
            Cache::open_from(&from, mode, checkout.0.join("run"), None).unwrap()
        };
        let wanted = DesktopLaunch { app: crates.last().unwrap().0, mode: "run", root, abi_flags: host_abi_flags(&session.options) };
        let session = attach_desktop(&mut cache, &checkout.0, &prog, &wanted).unwrap();
        call(Class::Program, || {
            let mut tables = Unit::alloc_tables(&prog, 0, &[]);
            tables.cache_target_only = precompile;
            let mut unit = Unit::assemble(prog, tcx, 0, vec![], tables, false);
            assert!(!unit.immutable_dispatch());
            let writer = facts.map(|mut facts| {
                facts.root = root;
                let callbacks: Vec<_> = (0..unit.prog.defs.len() as u32).map(DefId).filter(|&d| unit.prog.name(d) == "notify").collect();
                let live = session.as_ref().unwrap();
                let writer = live.record_desktop(&mut cache, &mut unit, checkout.path(), &[], facts, entry, profile, &callbacks, desktop::GraphStart::new(std::time::SystemTime::now())).unwrap();
                assert!(cache.capture_pending());
                assert!(live.try_snapshot(&mut cache).ok().unwrap().is_none());
                writer
            });
            unit.cache = Some(Box::new(CacheCell::new(cache)));
            let main = unit.fn_id(FnKey::Inst(entry, vec![]));
            (Run { unit, main, session }, writer)
        })
    }

    #[test]
    fn desktop_pool_first_o3_records_startup_order_once() {
        isolated_test!(desktop_pool_first_o3_records_startup_order_once);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            pub extern "C" fn main() -> u64 { 42 }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        jit::set_o3_only(true);
        assert!(cold.unit.immutable_dispatch());
        assert_eq!(cold.call(cold.main), 42);
        assert_eq!(cold.call(cold.main), 42);
        jit::set_o3_only(false);
        assert_eq!(cold.unit.pool_verdict(cold.main).unwrap().rank, relax_pool_wire::TierRank::O3Baseline);
        assert_eq!(cold.unit.startup_installs().iter().filter(|&&id| id == cold.main).count(), 1);
    }

    #[test]
    fn desktop_image_keeps_installs_before_the_seal_and_rejects_lost_inputs() {
        isolated_test!(desktop_image_keeps_installs_before_the_seal_and_rejects_lost_inputs);
        use crate::cache::{pool_record::Batch, warm_count};
        use crate::codedb::{GraphFacts, Input, InputKind};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        let manifest = checkout.0.join("Cargo.toml");
        std::fs::write(&manifest, "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            pub extern "C" fn main() -> u64 { 42 }
        "#).unwrap();
        {
            let (cold, writer) = prepare_launch(&checkout, Mode::On, Some(GraphFacts::default()), 0, false);
            let session = cold.session.clone().unwrap();
            let recording = session.recording.get().unwrap();
            drop(cold);
            writer.unwrap().start();
            recording.wait();
            assert!(matches!(recording.image(), Err(e) if e == "retired desktop front"));
            assert!(!session.published());
        }
        {
            // A live edit wins before the worker gets its first read.
            let (cold, writer) = prepare_launch(&checkout, Mode::On, Some(GraphFacts::default()), 0, false);
            let session = cold.session.as_ref().unwrap();
            let recording = session.recording.get().unwrap();
            let edit = jit::front_write();
            writer.unwrap().start();
            assert!(recording.pending());
            jit::bump_patch_epoch();
            drop(edit);
            recording.wait();
            assert!(matches!(recording.image(), Err(e) if e == "stale desktop front"));
            assert!(!session.published());
        }
        for lost in [true, false] {
            let mut facts = GraphFacts::default();
            facts.inputs.insert((0, Input { name: manifest.display().to_string(), kind: InputKind::Manifest }));
            let (mut cold, writer) = prepare_launch(&checkout, Mode::On, Some(facts), 0, false);
            let session = cold.session.clone().unwrap();
            let recording = session.recording.get().unwrap();
            assert_eq!(cold.call(cold.main), 42);
            assert!(crate::run::capture_running(), "the pending seal keeps early installs keyable");
            let waiting = || warm_count::get(warm_count::RECORDS_WAITING);
            assert_eq!(waiting(), 1);
            let mut batch = Batch::new(1);
            assert!(!call(Class::Program, || cold.unit.record_cache_batch(u64::MAX, true, Some(&mut batch))));
            assert_eq!((batch.len(), waiting()), (0, 1), "no work or retry until the seal is ready");
            assert!(cold.snapshot().is_none(), "main ran before any image was available");
            assert_eq!(waiting(), 1);
            if lost { std::fs::remove_file(&manifest).unwrap(); }
            writer.unwrap().start();
            recording.wait();
            assert!(!recording.pending());
            if lost {
                assert!(matches!(recording.image(), Err(e) if e.contains("changed graph input")));
                assert!(cold.snapshot().is_none());
                assert!(!session.published());
                std::fs::write(&manifest, "[workspace]\n").unwrap();
                continue;
            }
            recording.image().unwrap();
            let _guard = cold.snapshot().expect("the early install is still queued");
            let image = call(Class::Program, || session.finish_desktop(&cold.unit)).unwrap();
            assert_eq!(session.publish_desktop(image).unwrap(), 1);
            let opts = cold.unit.session.clone();
            let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &opts, false, None).unwrap().unwrap();
            jit::jit_obs().reset();
            let out = boot.launch(&opts).unwrap();
            let mut warm = Run { unit: out.unit, main: out.main, session: None };
            assert_eq!(warm.call(warm.main), 42);
            let counts = jit::jit_obs().snapshot().counters;
            assert_eq!((counts.fns_compiled, counts.frontend_starts, counts.genuine_misses, counts.legacy_reads), (0, 0, 0, 0));
        }
    }

    impl Run {
        fn call(&mut self, slot: u32) -> u64 {
            let up = &mut *self.unit as *mut Unit;
            let entry = self.unit.entry(slot);
            // SAFETY: the unit stays pinned through the call, and the tests call only such functions.
            unsafe {
                jit::set_runtime_unit(up);
                crate::domain::enter((*up).syms.dom0());
                let value = std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(entry as usize)();
                jit::clear_runtime_unit_for_test(up);
                value
            }
        }

        /// What `main` returns, and the functions of the program compiled for it: the others were linked.
        fn main(&mut self) -> (u64, Vec<String>) {
            let value = self.call(self.main);
            let u = &*self.unit;
            let cache = unsafe { &*u.cache.as_ref().unwrap().get() };
            let mut built: Vec<_> = u.fns.iter().enumerate().filter(|(i, f)| f.is_compiled() && !cache.linked_key.contains_key(&(*i as u32)))
                .map(|(_, f)| f.name().rsplit("::").next().unwrap().to_string()).collect();
            built.sort();
            (value, built)
        }

        fn snapshot(&mut self) -> Option<LiveWrite> {
            let Run { unit, session, .. } = self;
            let session = session.as_ref().unwrap();
            call(Class::Program, || {
                unit.flush_cache_records();
                // SAFETY: this test owns the unit exclusively on its program owner.
                session.snapshot(unsafe { &mut *unit.cache.as_ref().unwrap().get() })
            })
        }

        /// Stores what the run compiled: the bodies it stored so far.
        fn store(&mut self) -> Option<usize> {
            let mut write = self.snapshot()?;
            let stored = write.store().unwrap();
            let (stores, batch) = write.reopened().unwrap();
            call(Class::Program, || unsafe { &mut *self.unit.cache.as_ref().unwrap().get() }.reopen_stores(stores, batch));
            Some(stored)
        }

        fn end(mut self) { self.unit.retired = true; }
    }

    fn files(root: &Path) -> Vec<(std::path::PathBuf, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(root).unwrap().map(Result::unwrap) {
            let meta = entry.metadata().unwrap();
            if meta.is_dir() { found.extend(files(&entry.path())); } else { found.push((entry.path(), meta.len(), meta.modified().unwrap())); }
        }
        found.sort();
        found
    }

    const SOURCE: &str = "#![no_std]\n\
        macro_rules! scale { ($v:expr) => { $v << 1 } }\n\
        #[repr(C)] struct Pair { a: u32, b: u64 }\n\
        const MASK: u64 = 0x100000;\n\
        #[inline(never)] fn callee(v: u64) -> u64 { v ^ 0x1 }\n\
        #[inline(always)] fn inlined(v: u64) -> u64 { v ^ 0x10 }\n\
        #[inline(never)] fn calls(v: u64) -> u64 { callee(v) }\n\
        #[inline(never)] fn inlines(v: u64) -> u64 { inlined(v) }\n\
        #[inline(never)] fn reads(p: &Pair) -> u64 { p.b }\n\
        #[inline(never)] fn makes(v: u64) -> u64 { let p = Pair { a: 7, b: v }; reads(&p) }\n\
        #[inline(never)] fn expands(v: u64) -> u64 { scale!(v) }\n\
        #[inline(never)] fn masks(v: u64) -> u64 { v ^ MASK }\n\
        #[inline(never)] fn apart(v: u64) -> u64 { v ^ 0x10000 }\n\
        pub fn main() -> u64 { calls(0) ^ inlines(0) ^ makes(0x300) ^ expands(0x1000) ^ masks(0) ^ apart(0) }";
    const VALUE: u64 = 0x112311;

    #[test]
    fn codedb_desktop_boot_installs_cold_code_before_frontend_and_refuses_drift() {
        isolated_test!(codedb_desktop_boot_installs_cold_code_before_frontend_and_refuses_drift);
        use crate::codedb::{GraphFacts, Input, InputKind};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        let manifest = checkout.0.join("Cargo.toml");
        let file = checkout.0.join("main.rs");
        let src = "#![no_std]\n#[inline(never)] pub fn leaf() -> u64 { 42 }\npub extern \"C\" fn main() -> u64 { leaf() }\n\
            #[inline(never)] fn invoke(f: fn() -> u64) -> u64 { f() }\n\
            #[inline(never)] fn answer() -> u64 { 17 }\n\
            pub extern \"C\" fn notify() -> u64 { invoke(answer) }\n\
            pub extern \"C\" fn shutdown() -> u64 { 29 }";
        std::fs::write(&manifest, "[workspace]\n").unwrap();
        std::fs::write(&file, src).unwrap();
        crate::dirs::set_workspace_dir(checkout.path().into());
        let var = "RELAX_TEST_CODEDB_ABSENT";
        std::env::remove_var(var);
        let mut facts = GraphFacts::default();
        let generated = checkout.0.join("generated");
        std::fs::create_dir(&generated).unwrap();
        let data = generated.join("input");
        std::fs::write(&data, b"one").unwrap();
        facts.inputs.insert((0, Input { kind: InputKind::Directory, name: generated.display().to_string() }));
        facts.inputs.insert((0, Input { kind: InputKind::IncludeBytes, name: data.display().to_string() }));
        let module = checkout.0.join("optional.rs");
        facts.inputs.insert((0, Input { kind: InputKind::Module, name: module.display().to_string() }));
        facts.inputs.insert((0, Input { kind: InputKind::Manifest, name: manifest.display().to_string() }));
        facts.inputs.insert((0, Input { kind: InputKind::Environment, name: var.into() }));
        let mut cold = launch_with(&checkout, Mode::On, Some(facts), desktop::WINDOW_HOST);
        let session = cold.unit.session.clone();
        let live = cold.session.clone().unwrap();
        assert_eq!(cold.call(cold.main), 42);
        let notify = call(Class::Program, || {
            let d = (0..cold.unit.prog.defs.len() as u32).map(DefId).find(|&d| cold.unit.prog.name(d) == "notify").unwrap();
            cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
        });
        assert!(!cold.unit.fns[notify as usize].is_compiled());
        let image = call(Class::Program, || {
            let previous = jit::QUIT_SEEN.swap(true, Ordering::AcqRel);
            live.prepare_callbacks(&mut cold.unit);
            jit::QUIT_SEEN.store(previous, Ordering::Release);
            cold.unit.flush_cache_records();
            jit::ORDER_PRESENT_LEN.store(0, Ordering::Release);
            live.finish_desktop(&cold.unit).unwrap()
        });
        std::fs::write(&data, b"changed after the front was released").unwrap();
        assert!(live.publish_desktop(image).unwrap_err().contains("SourceMoved"));
        std::fs::write(&data, b"one").unwrap();
        let image = call(Class::Program, || live.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(cold.call(notify), 17);
        assert!(!image.recipe.cold.is_empty());
        // A shutdown call arriving during the first write belongs to the
        // tail, even if its record is flushed before the write commits.
        let shutdown = call(Class::Program, || {
            let d = (0..cold.unit.prog.defs.len() as u32).map(DefId).find(|&d| cold.unit.prog.name(d) == "shutdown").unwrap();
            cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
        });
        assert_eq!(cold.call(shutdown), 29);
        call(Class::Program, || cold.unit.flush_cache_records());
        assert!(live.publish_desktop(image).unwrap() >= 2);
        let guard = cold.snapshot().unwrap();
        // A successful initial probe cannot certify a later edit or turn a
        // formerly absent module into the negative witness of the old run.
        let pending = call(Class::Program, || live.prepare_desktop(&cold.unit)).unwrap();
        std::fs::write(&data, b"two").unwrap();
        assert!(pending.finish().is_err(), "a file changed after capture and before the worker checked the probe");
        assert!(call(Class::Program, || live.finish_desktop(&cold.unit)).is_err());
        std::fs::write(&data, b"one").unwrap();
        let pending = call(Class::Program, || live.prepare_desktop(&cold.unit)).unwrap();
        std::fs::write(generated.join("other"), b"").unwrap();
        assert!(pending.finish().is_err(), "a directory gained an entry while its snapshot was in flight");
        std::fs::remove_file(generated.join("other")).unwrap();
        std::fs::write(&module, "// now present").unwrap();
        assert!(call(Class::Program, || live.finish_desktop(&cold.unit)).is_err());
        std::fs::remove_file(&module).unwrap();
        let mut delta = call(Class::Program, || live.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(delta.functions.len(), 1);
        let tail = delta.functions[0].sym;
        delta.recipe.seal.source_seal.0[0] ^= 1;
        assert!(live.publish_desktop(delta).is_err());
        drop(guard);
        let guard = cold.snapshot().unwrap();
        let retry = call(Class::Program, || live.finish_desktop(&cold.unit)).unwrap();
        let old = call(Class::Program, || live.prepare_desktop(&cold.unit)).unwrap();
        assert_eq!(live.publish_desktop(retry).unwrap(), 1);
        drop(guard);
        assert!(cold.snapshot().is_none());
        call(Class::Program, || { jit::open_patch(); jit::close_patch(); });
        assert!(old.finish().is_err(), "even a rolled-back edit invalidates an outstanding snapshot");
        assert!(cold.unit.cache.as_ref().unwrap().pool_only());
        assert!(!checkout.0.join("run").exists());
        assert!(persisted_outside_allowlist(&checkout.0.join("isolated"), &[]).is_empty());
        drop(cold);
        let find = |flags: &[String]| desktop::Candidate::find(checkout.path(), "pool_desktop_run", flags, &session, false, None).unwrap();
        jit::jit_obs().reset();
        let pin = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, true, None).unwrap()
            .expect("committed CodeDB root and executable generation").lease;
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, Some(pin.clone())).unwrap().unwrap();
        assert!(Arc::ptr_eq(&pin, &boot.lease));
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        let gate = Arc::downgrade(&warm.unit.hydrate);
        warm.unit.hydrate.set_on_urgent(Box::new(move || gate.upgrade().unwrap().mark_failed("unexpected miss".into())));
        assert_eq!(out.callbacks.len(), 1);
        assert!(warm.unit.hydrate.pool_bridge().unwrap().installed(out.callbacks[0]).is_some());
        assert_eq!(warm.call(out.callbacks[0]), 17);
        assert_eq!(warm.call(warm.main), 42);
        let shutdown = warm.unit.hydrate.pool_bridge().unwrap().slot(tail).unwrap();
        assert!(warm.unit.hydrate.pool_bridge().unwrap().installed(shutdown).is_none());
        assert_eq!(warm.call(shutdown), 29);
        assert!(warm.unit.hydrate.pool_bridge().unwrap().installed(shutdown).is_some());
        let obs = jit::jit_obs().snapshot();
        assert_eq!(obs.boot_path, Some(jit::BootPath::PoolV2));
        assert_eq!(obs.counters.frontend_starts, 0);
        assert_eq!(obs.counters.frontend_requests, 0);
        assert!(obs.counters.direct_installs >= 1);
        assert!(find(&["--all-features".into()]).is_none());
        std::fs::write(&data, b"two").unwrap();
        assert!(find(&[]).is_none());
        std::fs::write(&data, b"one").unwrap();
        std::fs::write(generated.join("other"), b"").unwrap();
        assert!(find(&[]).is_none());
        std::fs::remove_file(generated.join("other")).unwrap();
        std::fs::write(&module, "// now present").unwrap();
        assert!(find(&[]).is_none());
        std::fs::remove_file(module).unwrap();
        std::env::set_var(var, "changed");
        assert!(find(&[]).is_none());
        std::env::remove_var(var);
        std::fs::write(&file, src.replace("42", "43")).unwrap();
        assert!(find(&[]).is_none());
        std::fs::write(&file, src).unwrap();
        assert!(find(&[]).is_some());
        // The home the generation was recorded under, however it is spelled (the Runner names
        // the default one), is one build input; another home is not.
        let recorded = std::env::var_os("RELAX_HOME");
        let home = crate::gitstore::relax_home();
        for (spelled, same) in [(home.clone(), true), (home.join(""), true), (home.join("."), true), (home.join("other"), false)] {
            std::env::set_var("RELAX_HOME", &spelled);
            assert_eq!(find(&[]).is_some(), same, "{spelled:?}");
        }
        match recorded {
            Some(value) => std::env::set_var("RELAX_HOME", value),
            None => std::env::remove_var("RELAX_HOME"),
        }
        let partition = crate::run::desktop_pool_root(checkout.path(), false).unwrap();
        // The recording left a probe beside the root. A lost or damaged one is
        // made again from the root, and a candidate found either way is the same.
        let probe = crate::pack::desktop_codedb(&partition, &boot.seal, false).unwrap().join("probe");
        let stored = std::fs::read(&probe).unwrap();
        assert!(crate::codedb::probe::ProbeIndex::decode(&stored).is_ok_and(|p| p.seal == boot.seal));
        for damage in [None, Some(&stored[..stored.len() / 2])] {
            match damage {
                None => std::fs::remove_file(&probe).unwrap(),
                Some(bytes) => std::fs::write(&probe, bytes).unwrap(),
            }
            let healed = find(&[]).expect("the root serves without its probe");
            assert_eq!(healed.seal, boot.seal);
            assert_eq!(healed.files.len(), boot.files.len());
            assert!(crate::codedb::probe::ProbeIndex::decode(&std::fs::read(&probe).unwrap()).is_ok_and(|p| p.seal == boot.seal));
        }
        assert!(persisted_outside_allowlist(&checkout.0.join("isolated"), &[]).is_empty());
        let table = crate::pack::desktop_codedb(&partition, &boot.seal, false).unwrap().join("callbacks");
        let ids = std::fs::read(&table).unwrap();
        std::fs::write(&table, [0; 32]).unwrap();
        assert!(find(&[]).is_none());
        std::fs::write(&table, ids).unwrap();
        assert!(find(&[]).is_some());
        std::fs::write(&manifest, "[workspace]\n# changed").unwrap();
        assert!(find(&[]).is_none());
        // A checkout update can deliver its source notification first.
        std::fs::write(&file, src.replace("42", "43")).unwrap();
        let dirty = boot.files.iter().position(|w| w.path == file.to_string_lossy()).unwrap();
        let gate = jit::HydrateGate::deferred();
        let refused = crate::reload::watch_events::PoolWatch::request_sources(&gate, &boot.files, &[dirty]);
        assert!(refused.unwrap_err().contains("build input changed"));
        assert!(!gate.is_urgent() && gate.edits().is_empty());
        std::fs::write(&file, src).unwrap();
        std::fs::remove_file(manifest).unwrap();
        assert!(find(&[]).is_none());
    }

    #[test]
    fn desktop_pool_production_first_edit_patches_in_place() {
        isolated_test!(desktop_pool_production_first_edit_patches_in_place);
        desktop_first_edit(true, EditLeaf::Native);
    }

    #[test]
    fn desktop_pool_first_edit_uses_an_embedded_rust_path() {
        isolated_test!(desktop_pool_first_edit_uses_an_embedded_rust_path);
        desktop_first_edit(true, EditLeaf::Rust);
    }

    #[test]
    fn desktop_pool_first_edit_reaches_a_transitive_inline_on_reentry() {
        isolated_test!(desktop_pool_first_edit_reaches_a_transitive_inline_on_reentry);
        edit_suspended_wrapper();
    }

    fn assert_no_guarded_targets(hit: &crate::cache::pool_bind::Installed) {
        assert!(!hit.object.proof.reads().iter().any(|r| r.kind == ReadKind::GuardedTarget));
    }

    /// Edits the leaf of a wrapper chain `main` inlined while a frame of `main` runs: the frame
    /// ends in the code it entered, the next call runs the rebuilt one.
    fn edit_suspended_wrapper() {
        use crate::cache::pool_cert::{self, Coverage, Fact, ReadKind};
        use crate::reload::{self, watch_events::PoolWatch};
        type Hook = extern "C" fn(usize, u64);
        type Entry = unsafe extern "C" fn(Hook, usize, u64) -> u64;
        struct Pending {
            up: *mut Unit,
            edit: Option<reload::Edit>,
            result: Option<reload::Outcome>,
        }
        extern "C" fn step(ctx: usize, i: u64) {
            if i != 1 || ctx == 0 { return; }
            // SAFETY: the single synchronous caller keeps the context and unit alive.
            let p = unsafe { &mut *(ctx as *mut Pending) };
            if let Some(edit) = p.edit.take() {
                // SAFETY: the callback applies its only update on the runtime thread.
                let update = || unsafe { reload::apply_update(p.up, vec![edit]) };
                p.result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(update)).ok();
            }
        }

        // A large loop with three live copies per iteration. The extra work is on its own arm.
        let src = format!(r#"#![no_std]
            #[inline(always)] fn leaf() -> u64 {{ 42 }}
            #[inline(always)] fn wrapper() -> u64 {{ leaf() }}
            #[inline(never)] pub extern "C" fn main(cb: extern "C" fn(usize, u64), ctx: usize, n: u64) -> u64 {{
                if n == 9 {{ {} }}
                let mut i = 0u64;
                let mut x = 0u64;
                while i < n {{
                    cb(ctx, i);
                    x = (x << 8) | wrapper();
                    x = (x << 8) | wrapper();
                    x = (x << 8) | wrapper();
                    i += 1;
                }}
                x
            }}
        "#, "cb(ctx, n);".repeat(1001));
        with_precompiled_desktop(&src, |mut out, boot| {
            let session = out.unit.session.clone();
            let gate = out.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let root = out.main;
            let old = bridge.installed(root).unwrap();
            let entry = out.unit.entry(root);
            let proof = &old.object.proof;
            assert_eq!(proof.coverage(), Coverage::Exact);
            let rows = proof.reads();
            assert_no_guarded_targets(old);
            let copies: HashSet<_> = rows.iter().filter(|r| r.kind == ReadKind::InlineCopy
                && r.context == pool_cert::inline_context()
                && matches!(r.fact, Fact::Digest(_))).filter_map(|r| r.proof_input()).collect();
            assert_eq!(copies.len(), 2, "both wrapper and leaf must be copied into main");
            assert!(copies.iter().all(|&s| bridge.slot(s).is_none()));

            let up = &mut *out.unit as *mut Unit;
            // SAFETY: the entry thunk uses the fixture's C ABI. Each invocation pins
            // the unit for the entire synchronous call, including any nested edit.
            let run = |arg: usize| unsafe {
                jit::set_runtime_unit(up);
                crate::domain::enter((*up).syms.dom0());
                let invoke = std::mem::transmute::<usize, Entry>(entry as usize);
                let answer = invoke(step, arg, 2);
                jit::clear_runtime_unit_for_test(up);
                answer
            };
            assert_eq!(run(0), 0x2a2a2a_2a2a2a);
            let c = jit::jit_obs().snapshot().counters;
            assert_eq!((c.frontend_starts, c.fns_compiled, c.genuine_misses), (0, 0, 0));

            boot.pin_sources(None);
            let index = boot.files.iter().position(|f| f.role == crate::codedb::probe::FileRole::Source && f.path.ends_with("/main.rs")).unwrap();
            let path = boot.files[index].path.clone();
            std::fs::write(&path, src.replace("42", "73")).unwrap();
            gate.request_edit(PoolWatch::source_edits(&boot.files, &[index]).unwrap());
            // SAFETY: this test owns the runtime until all checks have finished.
            let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            let file = out.unit.prog.file_paths.iter().position(|p| p == &path).unwrap() as u32;
            let edit = reload::Edit { file, path, src: gate.edits()[0].1.to_vec() };
            let mut p = Pending { up, edit: Some(edit), result: None };
            let answer = run(&mut p as *mut Pending as usize);
            let patch = p.result.expect("callback failed to apply the edit");
            assert_eq!(patch.rung, reload::Rung::Patch, "{:?}", patch.lines);
            assert_ne!(out.unit.fns[root as usize].code, old.code);
            assert_eq!(answer, 0x2a2a2a_2a2a2a, "the running frame keeps its code");
            assert_eq!(out.unit.entry(root), entry);
            assert_eq!(run(0), 0x494949_494949);
            assert!(reload::restart_pending().is_empty());
        });
    }

    #[test]
    fn desktop_pool_first_edit_rebuilds_precompiled_inline_callers() {
        isolated_test!(desktop_pool_first_edit_rebuilds_precompiled_inline_callers);
        desktop_first_edit(true, EditLeaf::Inlined { streamed: false });
    }

    #[test]
    fn desktop_pool_first_edit_rebuilds_streamed_inline_callers() {
        isolated_test!(desktop_pool_first_edit_rebuilds_streamed_inline_callers);
        desktop_first_edit(true, EditLeaf::Inlined { streamed: true });
    }

    #[test]
    fn desktop_pool_first_edit_rebuilds_both_callers_of_a_slotless_leaf() {
        isolated_test!(desktop_pool_first_edit_rebuilds_both_callers_of_a_slotless_leaf);
        desktop_first_edit(true, EditLeaf::Slotless);
    }

    #[test]
    fn desktop_pool_unpinned_first_edit_fails_closed() {
        isolated_test!(desktop_pool_unpinned_first_edit_fails_closed);
        desktop_first_edit(false, EditLeaf::Native);
    }

    #[test]
    fn desktop_pool_dehydrated_edit_resumes_and_patches() {
        isolated_test!(desktop_pool_dehydrated_edit_resumes_and_patches);
        desktop_first_edit(true, EditLeaf::Resume);
    }

    #[test]
    fn desktop_pool_dehydrated_restart_skips_later_edits() {
        isolated_test!(desktop_pool_dehydrated_restart_skips_later_edits);
        desktop_first_edit(true, EditLeaf::Restart);
    }

    enum EditLeaf { Native, Rust, Inlined { streamed: bool }, Slotless, Resume, Restart }

    fn precompile_wave(unit: &mut Unit, roots: &[u32], walk: &jit::cache_target::DesktopWalk<'_>, workers: usize, stop_at: Option<u64>)
        -> Result<jit::PrecompileO3Report, String> {
        let done = std::sync::atomic::AtomicU64::new(0);
        let should_pause = || if stop_at.is_some_and(|n| done.load(Ordering::Acquire) >= n) { Err("cancel") } else { Ok(false) };
        let up = unit as *mut Unit;
        // SAFETY: this test pins the unit until all workers join. No program code runs.
        let result = unsafe {
            jit::set_runtime_unit(up);
            let result = jit::try_precompile_o3_parallel_into(up, roots, workers, &should_pause,
                &|p| done.store(p.done, Ordering::Release), Some(walk));
            jit::clear_runtime_unit_for_test(up);
            result
        };
        if let Some(n) = stop_at { assert_eq!(done.load(Ordering::Acquire), n, "{result:?}"); }
        result.map(|(built, _)| built)
    }

    fn precompile_for_edit(checkout: &Checkout, streamed: bool) -> (Run, jit::cache_target::TargetPool) {
        let (mut cold, writer) = prepare_chain(checkout, Mode::On, Some(Default::default()), 0, true, SINGLE_CRATE);
        let (recorder, mut roots, recording) = writer.unwrap().precompile(None).unwrap();
        recording.finish().unwrap();
        let pool = cold.session.as_ref().unwrap();
        if streamed { pool.begin_precompile(&recorder, &cold.unit, &roots, false).unwrap(); }
        let walk = jit::cache_target::DesktopWalk::new(&cold.unit, &recorder);
        let image = loop {
            let built = precompile_wave(&mut cold.unit, &roots, &walk, 1, None).unwrap();
            assert!(built.visited > 0);
            assert_eq!(built.compiled_o3, built.visited);
            let mut pending = call(Class::Program, || pool.prepare_desktop(&cold.unit).unwrap());
            roots = pending.take_unbuilt();
            if roots.is_empty() {
                let retire = pending.certify_precompile().unwrap();
                retire();
                break pending.finish().unwrap();
            }
        };
        assert!(cold.unit.fns.iter().all(|f| !f.is_compiled()));
        (cold, image)
    }

    fn stream_precompile(checkout: &Checkout, crates: &[(&str, &str)], stop_at: Option<u64>, force: bool)
        -> (Arc<crate::Session>, Result<jit::PrecompileO3Report, String>) {
        stream_install(checkout, crates, stop_at, force, |image| image)
    }

    fn stream_install(checkout: &Checkout, crates: &[(&str, &str)], stop_at: Option<u64>, force: bool,
        before_install: impl FnOnce(jit::cache_target::TargetPool) -> jit::cache_target::TargetPool)
        -> (Arc<crate::Session>, Result<jit::PrecompileO3Report, String>) {
        stream_install_from(checkout, crates, 1, stop_at, force, |_| {}, before_install)
    }

    fn stream_install_from(checkout: &Checkout, crates: &[(&str, &str)], workers: usize, stop_at: Option<u64>, force: bool,
        before_walk: impl FnOnce(&crate::cache::pool_record::PoolRecorder),
        before_install: impl FnOnce(jit::cache_target::TargetPool) -> jit::cache_target::TargetPool)
        -> (Arc<crate::Session>, Result<jit::PrecompileO3Report, String>) {
        let (mut cold, writer) = prepare_chain(checkout, Mode::On, Some(Default::default()), 0, true, crates);
        let (recorder, roots, recording) = writer.unwrap().precompile(None).unwrap();
        recording.finish().unwrap();
        let pool = cold.session.as_ref().unwrap();
        pool.begin_precompile(&recorder, &cold.unit, &roots, force).unwrap();
        before_walk(&recorder);
        let walk = jit::cache_target::DesktopWalk::new(&cold.unit, &recorder);
        let result = precompile_wave(&mut cold.unit, &roots, &walk, workers, stop_at);
        // Unix scratch files are unlinked immediately, while still in use.
        assert!(!recorder.scratch_open());
        let result = result.and_then(|built| {
            let mut pending = call(Class::Program, || pool.prepare_desktop(&cold.unit).unwrap());
            assert!(pending.take_unbuilt().is_empty(), "offline walk missed reachable slots");
            let retire = pending.certify_precompile().unwrap();
            retire();
            let image = pending.finish().unwrap();
            assert_eq!((image.checked.packed_count() + image.functions.len()) as u64, built.visited);
            assert!(image.functions.is_empty(), "offline bodies must already be packed");
            assert_eq!(pool.publish_desktop(before_install(image))? as u64, built.visited);
            pool.collect_precompile().unwrap();
            Ok(built)
        });
        assert!(cold.unit.fns.iter().all(|f| !f.is_compiled() && f.code_len == 0));
        drop(walk);
        drop(recorder);
        let session = cold.unit.session.clone();
        cold.end();
        let outside = persisted_outside_allowlist(&checkout.0.join("isolated"), &[]);
        assert!(outside.is_empty(), "unexpected files after offline walk: {outside:?}");
        (session, result)
    }

    fn stream_pages(pin: &desktop::Lease) -> Vec<PageEntry> {
        use crate::cache::pool_pack::{read_root, WireSha};
        use relax_pool_wire::{page::Catalog, PoolLease};
        let tuple = pin.selector().current;
        let root = read_root(pin, pin, tuple, &NeverCancel).unwrap();
        let catalog = Catalog::decode(&root, tuple, &WireSha).unwrap();
        catalog.pages().collect::<Result<Vec<_>, _>>().unwrap()
    }

    fn verify_stream(boot: &desktop::Candidate, session: &Arc<crate::Session>, total: u64, expected: u64,
        previous: &[FunctionEntry], hits: u64, expected_full: u64) -> Vec<FunctionEntry> {
        use crate::cache::pool_index::{OpenPage, seal_id};
        use relax_pool_wire::{index::Section, TierRank};
        let seal = seal_id(&boot.seal).unwrap();
        let pin = &*boot.lease;
        let catalog = stream_pages(pin);
        let image = catalog.iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
        assert_eq!(image.key, boot.seal.key);
        assert!(!catalog.iter().any(|p| p.kind == PageKind::Store
            && (p.key == crate::cache::pool_index::checkpoint_key(boot.seal.key) || p.seal == seal)));
        let opened = OpenPage::read(pin, pin, image, &NeverCancel).unwrap();
        let index = opened.index().unwrap();
        assert_eq!(index.count(Section::Functions), total);
        let rows: Vec<_> = (0..total).map(|i| index.function(i).unwrap()).collect();
        let mut full_rows = 0u64;
        for row in &rows {
            match row.verdict.rank {
                TierRank::O3Baseline => {}
                TierRank::O3Full => full_rows += 1,
                other => panic!("unexpected tier rank {other:?}"),
            }
            assert!(row.verdict.verified && !row.verdict.provisional);
        }
        assert_eq!(full_rows, expected_full, "O3Full rank count must match #[relax(hot)] functions");
        let retained = rows.iter().filter(|row| previous.iter().any(|old|
            old.object_id == row.object_id && old.locator == row.locator)).count();
        assert_eq!(retained as u64, hits, "reuse must keep the original packed bodies");
        assert_eq!(boot.is_complete_o3().unwrap(), Some(total));
        jit::jit_obs().reset();
        let out = boot.launch(session).unwrap();
        assert!(out.unit.prog.crates.is_empty());
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), expected);
        let counts = jit::jit_obs().snapshot().counters;
        assert_eq!((counts.fns_compiled, counts.frontend_starts, counts.frontend_requests, counts.genuine_misses, counts.legacy_reads), (0, 0, 0, 0, 0));
        assert_eq!((counts.mapped_o3_baseline, counts.linked_o3_baseline), (total, total));
        warm.end();
        rows
    }

    fn interrupted_precompile(edit: bool) {
        use crate::cache::{pool_index::seal_id, pool_record::checkpoint_entries};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        // One new callee per frontier makes the halfway point independent of worker timing.
        const TOTAL: u64 = 12;
        let source = |mask| {
            let mut src = String::from("#![no_std]\n#[inline(never)] fn f0() -> u64 { 43 }\n");
            for i in 1..TOTAL - 1 {
                src.push_str(&format!("#[inline(never)] fn f{i}() -> u64 {{ f{}() ^ 1 }}\n", i - 1));
            }
            src.push_str(&format!("pub extern \"C\" fn main() -> u64 {{ f{}() ^ {mask} }}\n", TOTAL - 2));
            src
        };
        let path = checkout.0.join("main.rs");
        std::fs::write(&path, source(1)).unwrap();
        let crates = [("pool_desktop_run", "main.rs")];
        let (session, stopped) = stream_precompile(&checkout, &crates, Some(TOTAL / 2), false);
        assert_eq!(stopped.unwrap_err(), "cancel");
        assert!(persisted_outside_allowlist(&checkout.0, &["Cargo.toml", "main.rs"]).is_empty());
        let find = |session: &Arc<crate::Session>| desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], session, false, None).unwrap();
        assert!(find(&session).is_none(), "an incomplete walk must never be launchable");
        // Open a new generation lease after all writer state has been dropped.
        let (saved, checkpoint) = {
            let root = files(&checkout.0).into_iter().find(|(path, ..)| path.ends_with("root")).unwrap().0;
            let (saved, _) = crate::codedb::CodeDbRoot::decode_recipe(&std::fs::read(root).unwrap(), 0).unwrap();
            let partition = crate::run::desktop_pool_root(checkout.path(), false).unwrap();
            let pin = desktop::Lease::pin(crate::store::desktop_pool(&partition).unwrap()).unwrap().unwrap();
            let catalog = stream_pages(&pin);
            let [entry] = catalog.as_slice() else { panic!("expected only a checkpoint: {catalog:?}") };
            assert_eq!((entry.kind, entry.key, entry.seal), (PageKind::Store, crate::cache::pool_index::checkpoint_key(saved.key), seal_id(&saved).unwrap()));
            let rows = checkpoint_entries(&pin, entry, &saved).unwrap();
            assert_eq!(rows.len() as u64, TOTAL / 2);
            (saved, rows)
        };
        let old_files: Vec<_> = files(&checkout.0).into_iter().map(|(p, ..)| p).filter(|p| {
            let code = checkpoint.iter().any(|f| p.ends_with(crate::cache::pool_io::file_name(PoolFile {
                kind: relax_pool_wire::PoolFileKind::Pack, id: f.locator.pack_id,
            })));
            p.extension().is_some_and(|ext| ext == "pack") && !code
        }).collect();
        assert!(!old_files.is_empty(), "checkpoint should have durable metadata");
        if edit { std::fs::write(&path, source(3)).unwrap(); }
        let (session, completed) = stream_precompile(&checkout, &crates, None, false);
        let built = completed.unwrap();
        // The edit is in `main`, which the checkpoint holds, and no other body reads that.
        let hits = TOTAL / 2 - u64::from(edit);
        assert_eq!(built.visited, TOTAL);
        assert_eq!((built.linked_from_cache, built.compiled_o3), (hits, TOTAL - hits));
        assert_eq!((built.already_compiled, built.compiled_fallback), (0, 0));
        let boot = find(&session).unwrap();
        assert_eq!(boot.seal == saved, !edit);
        verify_stream(&boot, &session, TOTAL, if edit { 40 } else { 42 }, &checkpoint, hits, 0);
        assert!(old_files.iter().all(|p| !p.exists()), "obsolete checkpoint packs survived the sweep");
    }

    #[test]
    fn desktop_precompile_resumes_packed_half_and_boots_complete_o3() {
        isolated_test!(desktop_precompile_resumes_packed_half_and_boots_complete_o3);
        interrupted_precompile(false);
    }

    #[test]
    fn streamed_cold_callee_survives_checkpoint_and_image_reuse() {
        isolated_test!(streamed_cold_callee_survives_checkpoint_and_image_reuse);
        use relax_pool_wire::TierRank;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] fn leaf() -> u64 { 40 }
            #[cold] fn slow() -> u64 { leaf() + 1 }
            pub extern "C" fn main() -> u64 { slow() + 1 }
        "#).unwrap();
        let crates = [("app", "main.rs")];
        let find = |s: &Arc<crate::Session>| desktop::Candidate::find(checkout.path(), "app", &[], s, false, None).unwrap();
        // The second checkpoint can advance only by saving the cold body.
        for stop in [1, 2] {
            let (session, stopped) = stream_precompile(&checkout, &crates, Some(stop), false);
            assert_eq!(stopped.unwrap_err(), "cancel");
            assert!(find(&session).is_none());
        }
        let (_, forced) = stream_precompile(&checkout, &crates, Some(1), true);
        assert_eq!(forced.unwrap_err(), "cancel");
        // Reusing slow must still discover leaf, its only callee. A forced
        // remake compiles all three but keeps every byte-identical placement.
        let mut original = Vec::new();
        for (hits, force) in [(2, false), (3, false), (0, true)] {
            let (session, result) = stream_install(&checkout, &crates, None, force, |image| {
                let placed = image.checked.placed.as_ref().unwrap();
                let mut rows: Vec<_> = placed.bodies.iter().map(|(_, f)| f.entry).collect();
                rows.sort_unstable_by_key(|f| f.fn_code_key);
                assert_eq!(rows.len(), 3);
                if original.is_empty() { original = rows; } else { assert_eq!(rows, original); }
                if force { assert!(placed.bodies.iter().all(|(_, f)| f.published)); }
                image
            });
            let built = result.unwrap();
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3, built.compiled_fallback), (3, hits, 3 - hits, 0));
            let boot = find(&session).unwrap();
            assert_eq!(boot.is_complete_o3().unwrap(), Some(3));
            let out = boot.launch(&session).unwrap();
            let mut warm = Run { unit: out.unit, main: out.main, session: None };
            assert_eq!(warm.call(warm.main), 42);
            let bridge = warm.unit.hydrate.pool_bridge().unwrap();
            assert_eq!(bridge.slot_count(), 3);
            for id in 0..3 {
                let slow = bridge.slot_binding(id).unwrap().name.contains("::slow");
                assert_eq!(warm.unit.pool_verdict(id).unwrap().rank, if slow { TierRank::O1 } else { TierRank::O3Baseline });
            }
            warm.end();
        }
    }

    #[test]
    fn cancellation_retries_failed_periodic_checkpoint_without_new_code() {
        isolated_test!(cancellation_retries_failed_periodic_checkpoint_without_new_code);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"),
            "#![no_std] #[inline(never)] fn f() -> u64 { 4 } pub extern \"C\" fn main() -> u64 { f() + 1 }").unwrap();
        let (mut cold, writer) = prepare_launch(&checkout, Mode::On, Some(Default::default()), 0, true);
        let (recorder, roots, recording) = writer.unwrap().precompile(None).unwrap();
        recording.finish().unwrap();
        cold.session.as_ref().unwrap().begin_precompile(&recorder, &cold.unit, &roots, false).unwrap();
        recorder.fail_next_checkpoint();
        let walk = jit::cache_target::DesktopWalk::new(&cold.unit, &recorder);
        assert_eq!(precompile_wave(&mut cold.unit, &roots, &walk, 1, Some(1)).unwrap_err(), "cancel");
        drop(walk);
        drop(recorder);
        cold.end();
        let (_, result) = stream_precompile(&checkout, SINGLE_CRATE, None, false);
        assert_eq!(result.unwrap().linked_from_cache, 1);
    }

    /// The bodies keep their own rows, and the same pass goes on to publish them.
    #[test]
    fn a_torn_checkpoint_spill_does_not_reach_publication() {
        isolated_test!(a_torn_checkpoint_spill_does_not_reach_publication);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"),
            "#![no_std] #[inline(never)] fn f() -> u64 { 4 } pub extern \"C\" fn main() -> u64 { f() + 1 }").unwrap();
        let mut torn = None;
        let (_, result) = stream_install_from(&checkout, SINGLE_CRATE, 1, None, false, |recorder| torn = Some(recorder.tear_next_checkpoint()), |image| image);
        assert!(torn.unwrap().load(Ordering::Acquire), "no checkpoint refused the torn spill");
        assert_eq!(result.unwrap().compiled_o3, 2);
        let (_, result) = stream_precompile(&checkout, SINGLE_CRATE, None, false);
        assert_eq!(result.unwrap().linked_from_cache, 2);
    }

    #[test]
    fn desktop_precompile_rejects_changed_prepared_environment_and_initializer() {
        isolated_test!(desktop_precompile_rejects_changed_prepared_environment_and_initializer);
        use relax_pool_wire::record::DataRecord;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            static mut VALUE: u64 = 41;
            pub extern "C" fn main() -> u64 { unsafe { VALUE + 1 } }
        "#).unwrap();
        for change_abi in [true, false] {
            let (session, result) = stream_install(&checkout, &[("app", "main.rs")], None, false, |mut image| {
                if change_abi {
                    image.abi.0[0] ^= 1;
                } else {
                    let (bytes, _) = image.data.iter_mut().find(|(_, item)| *item).unwrap();
                    let mut record = DataRecord::decode(bytes).unwrap();
                    assert!(record.align > 1);
                    record.align /= 2;
                    let mut changed = Vec::new();
                    record.encode(&mut changed).unwrap();
                    *bytes = changed;
                }
                image
            });
            let why = result.unwrap_err();
            assert!(why.contains(if change_abi { "certificate projection" } else { "prepared initializer" }), "{why}");
            assert!(desktop::Candidate::find(checkout.path(), "app", &[], &session, false, None).unwrap().is_none());
        }
    }

    #[test]
    fn desktop_precompile_rejects_moved_names_and_proofs() {
        isolated_test!(desktop_precompile_rejects_moved_names_and_proofs);
        use crate::jit::pool_link::dictionary;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"),
            r#"#![no_std] #[inline(never)] fn f() -> u64 { 4 } pub extern "C" fn main() -> u64 { f() + 1 }"#).unwrap();
        for (tag, reason) in [(dictionary::NAME, "moved packed name"), (dictionary::CERT, "moved packed proof")] {
            let (session, result) = stream_install(&checkout, &[("app", "main.rs")], None, false, |mut image| {
                let rows: Vec<_> = image.bindings.iter().enumerate().filter_map(|(i, b)|
                    (relax_pool_wire::index::Identity::decode(&b.identity).unwrap().tag == tag).then_some(i)).collect();
                assert_eq!(rows.len(), 2);
                image.bindings.swap(rows[0], rows[1]);
                image
            });
            let error = result.unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert!(desktop::Candidate::find(checkout.path(), "app", &[], &session, false, None).unwrap().is_none());
        }
    }

    #[test]
    fn desktop_precompile_rejects_two_storage_keys_for_one_static() {
        isolated_test!(desktop_precompile_rejects_two_storage_keys_for_one_static);
        use crate::jit::pool_link::dictionary;
        use relax_pool_wire::index::Identity;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            static mut FIRST: u64 = 20;
            static mut SECOND: u64 = 22;
            pub extern "C" fn main() -> u64 { unsafe { FIRST + SECOND } }
        "#).unwrap();
        let (session, result) = stream_install(&checkout, &[("app", "main.rs")], None, false, |mut image| {
            let mut rows = image.bindings.iter_mut().filter(|b| {
                let r = Identity::decode(&b.identity).unwrap();
                r.tag == dictionary::DEF && image.recipe.statics.contains(&r.namespace)
            });
            let first = Identity::decode(&rows.next().unwrap().identity).unwrap();
            let second = rows.next().unwrap();
            let key = Identity::decode(&second.identity).unwrap().namespace;
            assert_ne!(first.namespace, key);
            second.identity = dictionary::row(dictionary::DEF, key, first.payload).unwrap().into();
            image
        });
        let error = result.unwrap_err();
        assert!(error.contains("duplicate static definition"), "{error}");
        assert!(desktop::Candidate::find(checkout.path(), "app", &[], &session, false, None).unwrap().is_none());
    }

    #[test]
    fn desktop_precompile_refuses_unsealed_late_reads_at_checkpoint() {
        isolated_test!(desktop_precompile_refuses_unsealed_late_reads_at_checkpoint);
        refuse_checkpoint(false);
    }

    #[test]
    fn desktop_precompile_refuses_checkpoint_with_pending_diagnostics() {
        isolated_test!(desktop_precompile_refuses_checkpoint_with_pending_diagnostics);
        refuse_checkpoint(true);
    }

    fn refuse_checkpoint(diagnostics: bool) {
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"),
            "#![no_std] #[inline(never)] fn f() -> u64 { 4 } pub extern \"C\" fn main() -> u64 { f() + 1 }").unwrap();
        let (mut cold, writer) = prepare_launch(&checkout, Mode::On, Some(Default::default()), 0, true);
        let (recorder, roots, recording) = writer.unwrap().precompile(None).unwrap();
        recording.finish().unwrap();
        let pool = cold.session.as_ref().unwrap();
        pool.begin_precompile(&recorder, &cold.unit, &roots, false).unwrap();
        let walk = jit::cache_target::DesktopWalk::new(&cold.unit, &recorder);
        let expected = if diagnostics {
            cold.unit.note_error("unreported diagnostic".into());
            "precompile diagnostics pending"
        } else {
            crate::sip::note_late_input("pool_desktop_run", crate::sip::LATE_FILE, checkout.0.join("missing").to_str().unwrap(), None);
            "desktop inputs changed"
        };
        let why = precompile_wave(&mut cold.unit, &roots, &walk, 1, Some(1)).unwrap_err();
        assert!(why.contains(expected), "{why}");
        assert_eq!(pool.sources_moved(), None, "a refusal the checkout did not cause repeats in a new pass");
        if let Some(pin) = desktop::Lease::pin(pool.publisher.clone()).unwrap() {
            assert!(stream_pages(&pin).is_empty());
        }
        drop(walk);
        drop(recorder);
        cold.end();
    }

    #[test]
    fn desktop_precompile_denies_stale_checkpoint_after_one_byte_edit() {
        isolated_test!(desktop_precompile_denies_stale_checkpoint_after_one_byte_edit);
        interrupted_precompile(true);
    }

    /// The compiler reads an input beside the first measurement. The recipe gets it, and the
    /// recorder of the second one still begins with the earlier image.
    #[test]
    fn codedb_measured_again_for_a_late_read_keeps_the_earlier_image() {
        isolated_test!(codedb_measured_again_for_a_late_read_keeps_the_earlier_image);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"),
            "#![no_std] #[inline(never)] fn f() -> u64 { 4 } pub extern \"C\" fn main() -> u64 { f() + 1 }").unwrap();
        stream_precompile(&checkout, SINGLE_CRATE, None, false).1.unwrap();
        for late in [false, true] {
            let (cold, writer) = prepare_launch(&checkout, Mode::On, Some(Default::default()), 0, true);
            let writing = writer.unwrap().measure(None);
            writing.wait();
            if late {
                crate::sip::note_late_input("pool_desktop_run", crate::sip::LATE_FILE, checkout.0.join("missing").to_str().unwrap(), None);
            }
            let (recorder, _, recording) = writing.finish().unwrap();
            assert!(recorder.begins_ahead(), "late read: {late}");
            // The commit certifies the recipe against every read made so far.
            recording.finish().unwrap();
            drop(recorder);
            cold.end();
        }
    }

    /// Nothing but the writer states the alias, which it does beside the coherence check. An
    /// ordinary run that recorded the same crates before leaves no base that hides the error.
    #[test]
    fn coherence_beside_the_writer_reports_an_unused_alias_of_a_dependency() {
        isolated_test!(coherence_beside_the_writer_reports_an_unused_alias_of_a_dependency);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("app.rs"), "#![no_std]\npub extern \"C\" fn main() -> u64 { base::value() }\n").unwrap();
        let crates = [("base", "base.rs"), ("app", "app.rs")];
        let bases = || {
            let partition = crate::run::desktop_pool_root(checkout.path(), false).unwrap();
            std::fs::read_dir(crate::codedb::StdBase::desktop(&partition).unwrap().folder()).map_or(0, |dir| dir.count())
        };
        for (alias, recorded, fails) in [("u64", false, false), ("Missing", false, true), ("Missing", true, true), ("u64", true, false)] {
            std::fs::write(checkout.0.join("base.rs"), format!("#![no_std]\npub type Bad = {alias};\npub fn value() -> u64 {{ 1 }}\n")).unwrap();
            if recorded {
                let (cold, writer) = prepare_chain(&checkout, Mode::On, Some(Default::default()), 0, false, &crates);
                writer.unwrap().start();
                let recording = cold.session.as_ref().unwrap().recording.get().unwrap();
                recording.wait();
                recording.image().unwrap();
                assert_eq!(bases(), if fails { 0 } else { crates.len() }, "`{alias}`");
                cold.end();
            }
            let (mut cold, writer) = prepare_chain(&checkout, Mode::On, Some(Default::default()), 0, true, &crates);
            let writing = writer.unwrap().measure(None);
            let checked = crate::run::coherence_beside(&mut cold.unit, &writing);
            assert_eq!(checked.as_ref().is_err_and(|e| e.contains("E0425")), fails, "{checked:?}");
            assert_eq!(checked.is_err(), fails);
            if recorded && !fails {
                let (recorder, _, recording) = writing.finish().unwrap();
                recording.finish().unwrap();
                drop(recorder);
                assert_eq!(bases(), crates.len(), "the precompile names the bases as the run did");
            } else {
                drop(writing);
            }
            cold.end();
        }
    }

    /// A land during publication stales the pass. Its walk already saved every body, and the
    /// next pass over the edited sources adopts the unchanged crate from that superseded journal.
    #[test]
    fn desktop_precompile_adopts_unchanged_crates_after_a_moved_publication() {
        isolated_test!(desktop_precompile_adopts_unchanged_crates_after_a_moved_publication);
        use crate::cache::{pool_index::{checkpoint_key, seal_id}, pool_record::checkpoint_entries};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        // `base` keeps its BASE bodies; `app` holds main and changes by one byte.
        const BASE: u64 = 10;
        let mut base = String::from("#![no_std]\n#[inline(never)] fn f0() -> u64 { 40 }\n");
        for i in 1..BASE - 1 { base.push_str(&format!("#[inline(never)] fn f{i}() -> u64 {{ f{}() + 1 }}\n", i - 1)); }
        base.push_str(&format!("#[inline(never)] pub fn value() -> u64 {{ f{}() }}\n", BASE - 2));
        std::fs::write(checkout.0.join("base.rs"), base).unwrap();
        let app = |mask: u64| format!("#![no_std]\npub extern \"C\" fn main() -> u64 {{ base::value() ^ {mask} }}\n");
        std::fs::write(checkout.0.join("app.rs"), app(1)).unwrap();
        let crates = [("base", "base.rs"), ("app", "app.rs")];
        let interrupt = |mask: u64| {
            let (mut cold, writer) = prepare_chain(&checkout, Mode::On, Some(Default::default()), 0, true, &crates);
            let (recorder, roots, recording) = writer.unwrap().precompile(None).unwrap();
            recording.finish().unwrap();
            let pool = cold.session.as_ref().unwrap();
            pool.begin_precompile(&recorder, &cold.unit, &roots, false).unwrap();
            let walk = jit::cache_target::DesktopWalk::new(&cold.unit, &recorder);
            assert_eq!(precompile_wave(&mut cold.unit, &roots, &walk, 1, None).unwrap().visited, BASE + 1);
            std::fs::write(checkout.0.join("app.rs"), app(mask)).unwrap();
            let mut pending = call(Class::Program, || pool.prepare_desktop(&cold.unit).unwrap());
            assert!(pending.take_unbuilt().is_empty());
            let Err(why) = pending.certify_precompile() else { panic!("published over a moved checkout") };
            assert!(why.starts_with("desktop inputs changed"), "{why}");
            assert!(matches!(pool.sources_moved(), Some(SourceMoved::Inputs(_))), "{:?}", pool.sources_moved());
            drop(pending);
            drop(walk);
            drop(recorder);
            cold.end();
        };
        interrupt(3);
        let (saved, journaled) = {
            let root = files(&checkout.0).into_iter().find(|(path, ..)| path.ends_with("root")).unwrap().0;
            let (saved, _) = crate::codedb::CodeDbRoot::decode_recipe(&std::fs::read(root).unwrap(), 0).unwrap();
            let partition = crate::run::desktop_pool_root(checkout.path(), false).unwrap();
            let pin = desktop::Lease::pin(crate::store::desktop_pool(&partition).unwrap()).unwrap().unwrap();
            let catalog = stream_pages(&pin);
            let [entry] = catalog.as_slice() else { panic!("expected only the walk's checkpoint: {catalog:?}") };
            assert_eq!((entry.kind, entry.key, entry.seal), (PageKind::Store, checkpoint_key(saved.key), seal_id(&saved).unwrap()));
            let rows = checkpoint_entries(&pin, entry, &saved).unwrap();
            assert_eq!(rows.len() as u64, BASE + 1, "the last wave saves every packed body");
            (saved, rows)
        };
        let (session, completed) = stream_precompile(&checkout, &crates, None, false);
        let built = completed.unwrap();
        assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (BASE + 1, BASE, 1), "only the edited crate compiles");
        let boot = desktop::Candidate::find(checkout.path(), "app", &[], &session, false, None).unwrap().unwrap();
        assert_ne!(boot.seal, saved);
        verify_stream(&boot, &session, BASE + 1, (40 + BASE - 2) ^ 3, &journaled, BASE, 0);
        // An installed image now holds every body but `main`: a save would protect that one alone.
        std::fs::write(checkout.0.join("app.rs"), app(5)).unwrap();
        interrupt(7);
        let partition = crate::run::desktop_pool_root(checkout.path(), false).unwrap();
        let pin = desktop::Lease::pin(crate::store::desktop_pool(&partition).unwrap()).unwrap().unwrap();
        assert!(stream_pages(&pin).iter().all(|p| p.kind == PageKind::Image));
        drop(pin);
        let (_, completed) = stream_precompile(&checkout, &crates, None, false);
        let built = completed.unwrap();
        assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (BASE + 1, BASE, 1));
    }

    #[test]
    fn desktop_precompile_shares_sibling_closures_until_transitive_edit() {
        isolated_test!(desktop_precompile_shares_sibling_closures_until_transitive_edit);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        let base = |value| format!("#![no_std]\n#[inline(always)] fn leaf() -> u64 {{ {value} }}
            #[inline(never)] pub fn value() -> u64 {{ leaf() }}");
        let main = |mask| format!("#![no_std]\npub extern \"C\" fn main() -> u64 {{ shared::mix({mask}) }}");
        std::fs::write(checkout.0.join("base.rs"), base(43)).unwrap();
        std::fs::write(checkout.0.join("shared.rs"),
            "#![no_std]\n#[inline(never)] pub fn mix(n: u64) -> u64 { base::value() ^ n }").unwrap();
        std::fs::write(checkout.0.join("left.rs"), main(1)).unwrap();
        std::fs::write(checkout.0.join("right.rs"), main(3)).unwrap();
        let compile = |app: &str, file: &str, previous: &[FunctionEntry], hits: u64, expected: u64| {
            let crates = [("base", "base.rs"), ("shared", "shared.rs"), (app, file)];
            let (session, completed) = stream_install(&checkout, &crates, None, false, |image| {
                assert_eq!(image.checked.arena.len(), 4, "every receiver needs the copied leaf identity");
                assert_eq!(image.checked.packed_count(), 3, "the leaf needs no standalone code");
                image
            });
            let built = completed.unwrap();
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (3, hits, 3 - hits));
            let boot = desktop::Candidate::find(checkout.path(), app, &[], &session, false, None).unwrap().unwrap();
            verify_stream(&boot, &session, 3, expected, previous, hits, 0)
        };
        let left = compile("left", "left.rs", &[], 0, 42);
        let right = compile("right", "right.rs", &left, 2, 40);
        {
            // --force exercises all compiler stages, then retains only exact
            // output, including the two bodies also reachable from the sibling.
            let crates = [("base", "base.rs"), ("shared", "shared.rs"), ("right", "right.rs")];
            let (session, forced) = stream_precompile(&checkout, &crates, None, true);
            let built = forced.unwrap();
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (3, 0, 3));
            let boot = desktop::Candidate::find(checkout.path(), "right", &[], &session, false, None).unwrap().unwrap();
            assert_eq!(verify_stream(&boot, &session, 3, 40, &right, 3, 0), right);
        }
        std::fs::write(checkout.0.join("right.rs"), main(2)).unwrap();
        let edited = compile("right", "right.rs", &right, 2, 41);
        // The copy of an edited leaf is rebuilt, and nothing that only calls the function holding it.
        std::fs::write(checkout.0.join("base.rs"), base(42)).unwrap();
        compile("right", "right.rs", &edited, 2, 40);
    }

    #[test]
    fn desktop_precompile_rebuilds_an_upstream_instance_for_an_edited_downstream_type() {
        isolated_test!(desktop_precompile_rebuilds_an_upstream_instance_for_an_edited_downstream_type);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("widgets.rs"), r#"#![no_std]
            pub trait Value { fn get() -> u64; }
            #[relax(hot)] #[inline(never)] pub fn foo<T: Value>() -> u64 { T::get() }
            #[inline(never)] pub fn shared() -> u64 { 8 }
        "#).unwrap();
        let compile = |value: u64, previous: &[FunctionEntry]| {
            std::fs::write(checkout.0.join("app.rs"), format!(r#"#![no_std]
                pub struct Bar;
                impl widgets::Value for Bar {{ #[inline(never)] fn get() -> u64 {{ {value} }} }}
                pub extern "C" fn main() -> u64 {{ widgets::foo::<Bar>() ^ widgets::shared() }}
            "#)).unwrap();
            let crates = [("widgets", "widgets.rs"), ("app", "app.rs")];
            let (session, result) = stream_precompile(&checkout, &crates, None, false);
            let built = result.unwrap();
            // `Bar::get` and the instance that copies or calls it are new, `shared` and `main` are not.
            let hits = if previous.is_empty() { 0 } else { 2 };
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (4, hits, 4 - hits));
            let boot = desktop::Candidate::find(checkout.path(), "app", &[], &session, false, None).unwrap().unwrap();
            if !previous.is_empty() {
                use crate::cache::pool_pack::{read_root, WireSha};
                use relax_pool_wire::{page::Catalog, PoolLease};
                let pin = &*boot.lease;
                let tuple = pin.selector().current;
                let root = read_root(pin, pin, tuple, &NeverCancel).unwrap();
                let catalog = Catalog::decode(&root, tuple, &WireSha).unwrap();
                let images = catalog.pages_of(boot.seal.key, PageKind::Image).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
                let first = catalog.pages().position(|p| p.unwrap().file == images[0].file).unwrap();
                assert_eq!(catalog.page_base(first as u64).unwrap(), Some(images[1].file));
            }
            let rows = verify_stream(&boot, &session, 4, value ^ 8, previous, hits, 1);
            assert_eq!(rows.iter().filter(|r| previous.iter().any(|old| r.fn_code_key == old.fn_code_key)).count(), if previous.is_empty() { 0 } else { 3 }, "the instance keeps its family");
            rows
        };
        let first = compile(35, &[]);
        compile(36, &first);
    }

    /// An edited program of two crates, `base` below `app`, precompiled over the last one.
    struct EditedApp { checkout: Checkout, total: u64, full: u64, rows: Vec<FunctionEntry> }

    impl EditedApp {
        const CRATES: [(&'static str, &'static str); 2] = [("base", "base.rs"), ("app", "app.rs")];

        fn new(base: &str, app: &str, total: u64, full: u64, expected: u64) -> Self {
            crate::borrowck::lazy::disable_gandalf();
            PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
            let checkout = Checkout::new();
            crate::dirs::set_workspace_dir(checkout.path().into());
            std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
            std::fs::write(checkout.0.join("app.rs"), app).unwrap();
            let mut run = Self { checkout, total, full, rows: Vec::new() };
            run.build(base, false, 0, expected);
            run
        }

        fn write(&self, file: &str, text: &str) { std::fs::write(self.checkout.0.join(file), text).unwrap(); }

        fn build(&mut self, base: &str, force: bool, kept: u64, expected: u64) {
            self.write("base.rs", base);
            let (session, result) = stream_precompile(&self.checkout, &Self::CRATES, None, force);
            let built = result.unwrap();
            let hits = if force { 0 } else { kept };
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (self.total, hits, self.total - hits), "{base}");
            let boot = desktop::Candidate::find(self.checkout.path(), "app", &[], &session, false, None).unwrap().unwrap();
            self.rows = verify_stream(&boot, &session, self.total, expected, &self.rows, kept, self.full);
        }

        /// Every body the edit kept must be the one a compile of the edited program makes.
        fn edit(&mut self, base: &str, kept: u64, expected: u64) {
            self.build(base, false, kept, expected);
            self.build(base, true, self.total, expected);
        }
    }

    #[test]
    fn precompile_keeps_all_but_the_readers_of_an_edited_private_body() {
        isolated_test!(precompile_keeps_all_but_the_readers_of_an_edited_private_body);
        let base = |body: &str, copied: u64, tail: &str| format!("#![no_std]
            #[inline(never)] pub fn other(v: u64) -> u64 {{ v ^ 8 }}
            #[inline(always)] fn leaf() -> u64 {{ {copied} }}
            #[inline(never)] pub fn copies() -> u64 {{ leaf() ^ 0x100 }}
            #[inline(never)] fn hidden(v: u64) -> u64 {{ {body} }}
            #[relax(hot)] #[inline(never)] pub fn calls(v: u64) -> u64 {{ hidden(v) ^ 0x200 }}{tail}");
        let app = "#![no_std]
            #[inline(never)] fn far(v: u64) -> u64 { base::other(v) ^ 0x1000 }
            #[inline(never)] fn near() -> u64 { base::copies() ^ 0x2000 }
            #[inline(never)] fn calling(v: u64) -> u64 { base::calls(v) ^ 0x4000 }
            pub extern \"C\" fn main() -> u64 { far(1) ^ near() ^ calling(2) }";
        let value = |hidden: u64, copied: u64| (1 ^ 8 ^ 0x1000) ^ (copied ^ 0x100 ^ 0x2000) ^ (hidden ^ 0x200 ^ 0x4000);
        // other, copies, hidden, calls, far, near, calling and main.
        let mut run = EditedApp::new(&base("v ^ 3", 4, ""), app, 8, 1, value(1, 4));
        // The edited function and its caller.
        run.edit(&base("v ^ 5", 4, ""), 6, value(7, 4));
        // The function that holds a copy.
        run.edit(&base("v ^ 5", 6, ""), 7, value(7, 6));
        // Neither a comment nor a new item below the code reaches any of it.
        run.edit(&base("v ^ 5", 6, " // a note\n\n// more\n"), 8, value(7, 6));
    }

    #[test]
    fn precompile_rebuilds_the_callers_that_relied_on_an_edited_bodys_effects() {
        isolated_test!(precompile_rebuilds_the_callers_that_relied_on_an_edited_bodys_effects);
        // It writes nothing and cannot unwind, then may do either: a caller may have kept a value across it.
        let base = |body: &str| format!("#![no_std]
            pub static mut CELL: u64 = 7;
            static mut HOOK: fn(u64) -> u64 = other;
            #[inline(never)] pub fn other(v: u64) -> u64 {{ v ^ 8 }}
            #[inline(never)] fn inner(v: u64, at: *mut u64) -> u64 {{ {body} }}
            #[relax(hot)] #[inline(never)] fn effect(v: u64, at: *mut u64) -> u64 {{ inner(v, at) }}
            #[relax(hot)] #[inline(never)] pub fn between(v: u64) -> u64 {{ unsafe {{
                let at = &raw mut CELL;
                let before = *at;
                let own = effect(v, at);
                before ^ *at ^ own
            }} }}");
        let app = "#![no_std] #[relax(hot)] pub extern \"C\" fn main() -> u64 { base::between(2) ^ base::other(0x100) }";
        // `between` relies on what it knows of `inner` through `effect`, and `main` on what that
        // makes of `between`. Only `other` stays.
        let mut run = EditedApp::new(&base("v"), app, 5, 3, 2 ^ 0x108);
        run.edit(&base("unsafe { HOOK(v) }"), 1, 10 ^ 0x108);
        run.edit(&base("unsafe { *at ^= 0x40; } v"), 1, 0x40 ^ 2 ^ 0x108);
    }

    #[test]
    fn precompile_rebuilds_the_readers_of_edited_values_types_and_templates() {
        isolated_test!(precompile_rebuilds_the_readers_of_edited_values_types_and_templates);
        // Each fragment is a body no signature mentions, but whose text its readers take in.
        let base = |edit: Option<usize>| {
            let v = |k: usize| if edit == Some(k) { "2" } else { "1" };
            format!("{}
            #[inline(never)] pub fn other(v: u64) -> u64 {{ v ^ 8 }}
            const fn folded() -> u64 {{ 0x{}0 }}
            pub const VALUE: u64 = folded();
            pub static INITIAL: u64 = 0x{}00;
            pub fn local() -> u64 {{ static OWN: u64 = 0x{}000; OWN }}
            pub fn generic<T>(v: T) -> (T, u64) {{ (v, 0x{}_0000) }}
            #[inline] pub fn hinted() -> u64 {{ 0x{}0_0000 }}
            #[macro_export] macro_rules! template {{ () => {{ 0x{}00_0000u64 }} }}
            #[inline(never)] pub fn apply<F: Fn(u64) -> u64>(f: F) -> u64 {{ f(1) }}
            pub fn closes() -> u64 {{ apply(|n: u64| n ^ 0x{}000_0001) }}
            pub fn hides() -> impl Fn(u64) -> u64 {{ |n: u64| n ^ 0x{}_0000_0001 }}
            pub fn includes() -> u64 {{ include!(\"value.in\") }}",
            closure_fixture!("").replace("] trait", "] pub trait"), v(0), v(1), v(2), v(3), v(4), v(5), v(6), v(7))
        };
        let app = "#![no_std] pub extern \"C\" fn main() -> u64 {
            base::VALUE ^ base::INITIAL ^ base::local() ^ base::generic(0u8).1 ^ base::hinted() ^ base::template!()
                ^ base::closes() ^ base::apply(base::hides()) ^ base::includes() ^ base::other(0)
        }";
        crate::borrowck::lazy::disable_gandalf();
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let write = |file: &str, text: &str| std::fs::write(checkout.0.join(file), text).unwrap();
        write("Cargo.toml", "[workspace]\n");
        write("app.rs", app);
        let build = |force: bool| {
            let (session, result) = stream_precompile(&checkout, &EditedApp::CRATES, None, force);
            let built = result.unwrap();
            let boot = desktop::Candidate::find(checkout.path(), "app", &[], &session, false, None).unwrap().unwrap();
            let out = boot.launch(&session).unwrap();
            let mut run = Run { unit: out.unit, main: out.main, session: None };
            let value = run.call(run.main);
            run.end();
            let rows = desktop_rows(&boot);
            (built, value, rows)
        };
        let ones = 0x1_1111_1110u64 ^ 8;
        let mut wanted = Vec::new();
        for edit in std::iter::once(None).chain((0..8).map(Some)) { wanted.push((base(edit), "0x1".to_string(), edit.map_or(0, |k| 0x10u64 << (4 * k)))); }
        wanted.push((base(None), "0x2".into(), 1));
        for (text, value, nibble) in wanted {
            write("base.rs", &text);
            write("value.in", &value);
            // An edit turns one digit from 1 to 2.
            let expected = (ones | 1) + nibble;
            let (_, warm, kept) = build(false);
            assert_eq!(warm, expected, "{value} {text}");
            let (_, fresh, all) = build(true);
            assert_eq!(fresh, expected);
            assert_eq!(kept, all, "a kept body differs from the one the edited program compiles to");
        }
    }

    /// Each function's family and object, in order.
    fn desktop_rows(boot: &desktop::Candidate) -> Vec<(Digest32, Digest32)> {
        use crate::cache::pool_index::{OpenPage, seal_id};
        use relax_pool_wire::index::Section;
        let seal = seal_id(&boot.seal).unwrap();
        let pin = &*boot.lease;
        let image = stream_pages(pin).into_iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
        let opened = OpenPage::read(pin, pin, &image, &NeverCancel).unwrap();
        let index = opened.index().unwrap();
        let mut rows: Vec<_> = (0..index.count(Section::Functions)).map(|i| {
            let row = index.function(i).unwrap();
            (row.fn_code_key, row.object_id)
        }).collect();
        rows.sort_unstable();
        rows
    }

    macro_rules! unsizing_lang_items {
        () => { r#"
            #[lang = "sized"] trait Sized: MetaSized {}
            #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
            #[lang = "pointee_sized"] trait PointeeSized {}
            #[lang = "unsize"] trait Unsize<T: PointeeSized>: PointeeSized {}
            #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T>: Sized {}
            impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}
            #[lang = "coerce_unsized"] trait CoerceUnsized<T: PointeeSized> {}
            impl<'a, 'b: 'a, T: PointeeSized + Unsize<U>, U: PointeeSized> CoerceUnsized<&'a U> for &'b T {}"# };
    }

    macro_rules! handler_fixture {
        ($items:literal) => { concat!("#![no_std]", unsizing_lang_items!(), r#"
            pub trait Handler { fn answer(&self) -> u64; }"#, $items, r#"
            #[inline(never)] pub fn read(h: &dyn Handler) -> u64 { h.answer() }
        "#) };
    }

    #[test]
    fn desktop_pool_stored_closure_follows_two_inlined_leaf_edits() {
        isolated_test!(desktop_pool_stored_closure_follows_two_inlined_leaf_edits);
        edit_stored_closure(false);
    }

    #[test]
    fn desktop_pool_stored_closure_with_a_slot_follows_two_inlined_leaf_edits() {
        isolated_test!(desktop_pool_stored_closure_with_a_slot_follows_two_inlined_leaf_edits);
        edit_stored_closure(true);
    }

    fn edit_stored_closure(slotted: bool) {
        use crate::reload::{self, watch_events::PoolWatch};
        const SRC: &str = concat!(closure_fixture!(""), unsizing_lang_items!(), r#"
            #[inline(always)] fn leaf() -> u64 { 42 }
            trait Handler { fn run(&self) -> u64; }
            struct Callback<F>(F);
            impl<F: Fn() -> u64> Handler for Callback<F> {
                fn run(&self) -> u64 { (self.0)() }
            }
            #[inline(never)] fn invoke(f: &dyn Handler) -> u64 { f.run() }
            pub extern "C" fn main(save: extern "C" fn(usize), ctx: usize) -> u64 {
                let initial = leaf();
                let callback = Callback(move || (initial << 8) | leaf());
                let stored: &dyn Handler = &callback;
                let first = invoke(stored);
                save(ctx);
                let second = invoke(stored);
                save(ctx);
                (first << 32) | (second << 16) | invoke(stored)
            }
        "#);
        struct Pending {
            up: *mut Unit,
            edit: Option<reload::Edit>,
            next: Vec<u8>,
            done: Vec<reload::Outcome>,
        }
        extern "C" fn save(ctx: usize) {
            if ctx == 0 { return; }
            // SAFETY: the synchronous call pins the context and its running unit.
            let p = unsafe { &mut *(ctx as *mut Pending) };
            let Some(edit) = p.edit.take() else { return };
            let path = edit.path.clone();
            // SAFETY: edits run serially on the program thread.
            let apply = || unsafe { reload::apply_update(p.up, vec![edit]) };
            if let Ok(patch) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(apply)) {
                if p.done.is_empty() {
                    p.edit = patch.files.first().map(|&file| reload::Edit { file, path, src: std::mem::take(&mut p.next) });
                }
                p.done.push(patch);
            }
        }
        // A cold adapter calls the closure out of line. Otherwise the
        // adapter's body holds both the closure and the leaf.
        let src = if slotted { SRC.replace("fn run(&self) -> u64 {", "#[cold] fn run(&self) -> u64 {") } else { SRC.to_string() };
        with_precompiled_desktop(&src, |mut out, boot| {
            let gate = out.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let entry = out.unit.entry(out.main);
            let up = &mut *out.unit as *mut Unit;
            type Entry = unsafe extern "C" fn(extern "C" fn(usize), usize) -> u64;
            // SAFETY: the entry has this C ABI and the unit stays pinned for both saves.
            let run = |ctx| unsafe {
                jit::set_runtime_unit(up);
                crate::domain::enter((*up).syms.dom0());
                let result = std::mem::transmute::<usize, Entry>(entry as usize)(save, ctx);
                jit::clear_runtime_unit_for_test(up);
                result
            };
            assert_eq!(run(0), 0x2a2a_2a2a_2a2a);
            let c = jit::jit_obs().snapshot().counters;
            assert_eq!((c.frontend_starts, c.fns_compiled, c.genuine_misses), (0, 0, 0));
            boot.pin_sources(None);
            let index = boot.files.iter().position(|f| f.role == crate::codedb::probe::FileRole::Source && f.path.ends_with("/main.rs")).unwrap();
            let path = boot.files[index].path.clone();
            std::fs::write(&path, src.replace("42", "73")).unwrap();
            gate.request_edit(PoolWatch::source_edits(&boot.files, &[index]).unwrap());
            let session = out.unit.session.clone();
            // SAFETY: this test is the sole owner until attachment completes.
            let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            let file = out.unit.prog.file_paths.iter().position(|p| p == &path).unwrap() as u32;
            let edit = reload::Edit { file, path, src: gate.edits()[0].1.to_vec() };
            let mut p = Pending { up, edit: Some(edit), next: src.replace("42", "97").into_bytes(), done: Vec::new() };
            let answer = run(&mut p as *mut Pending as usize);
            assert_eq!(p.done.len(), 2);
            for patch in &p.done {
                assert_eq!(patch.rung, reload::Rung::Patch, "{:?}", patch.lines);
                assert!(reload::held_items(patch).is_empty(), "{:?}", patch.lines);
            }
            assert!(reload::restart_pending().is_empty());
            let u = &out.unit;
            let [old, middle, new] = [file, p.done[0].files[0], p.done[1].files[0]].map(|f| {
                let id = u.closures_of_slots([out.main]).into_iter().find(|&s|
                    matches!(*u.fns[s as usize].key(), FnKey::Closure(v, _, _) if v == f)).unwrap();
                assert_eq!(u.fn_map.get(u.fns[id as usize].key()), Some(id));
                id
            });
            let copies = |s| bridge.installed(s).unwrap().object.proof.reads().iter()
                .filter(|r| r.kind == ReadKind::InlineCopy).filter_map(|r| r.proof_input()).collect::<HashSet<_>>();
            assert_eq!(bridge.installed(old).is_some(), slotted);
            let carrier = if slotted { old } else {
                (0..bridge.slot_count() as u32).find(|&s| bridge.slot_binding(s).unwrap().name.ends_with("::run")).unwrap()
            };
            let body = copies(carrier);
            assert_eq!(body.len(), if slotted { 1 } else { 2 });
            assert_eq!(body.intersection(&copies(out.main)).count(), 1, "the callback and its maker inlined the leaf");
            assert!(old != middle && middle != new && old != new);
            assert_eq!(u.forward_of(old), Some((new, true)));
            assert_eq!(u.forward_of(middle), Some((old, false)));
            assert_eq!(u.forward_of(new), None);
            assert_eq!(answer, 0x2a2a_2a49_2a61, "the stored callback kept its original capture");
            assert_eq!(run(0), 0x6161_6161_6161);
        });
    }

    #[test]
    fn desktop_precompile_shares_the_table_but_rebuilds_its_makers() {
        isolated_test!(desktop_precompile_shares_the_table_but_rebuilds_its_makers);
        use crate::cache::{pool_cert, pool_data::DataMeta, pool_index::seal_id, pool_pack::DetachedPack, pool_source::Source};
        use relax_pool_wire::{PoolFileKind, record::{DataRecord, RecordKind}};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("shared.rs"), handler_fixture!(r#"
            pub struct Value(pub u64);
            impl Handler for Value { fn answer(&self) -> u64 { self.0 } }
            #[inline(never)] pub fn make(v: &Value) -> &dyn Handler { v }"#)).unwrap();
        std::fs::write(checkout.0.join("left.rs"), r#"#![no_std]
            #[inline(never)] fn local(v: &shared::Value) -> &dyn shared::Handler { v }
            pub extern "C" fn main() -> u64 {
                shared::read(shared::make(&shared::Value(17))) + shared::read(local(&shared::Value(25)))
            }
        "#).unwrap();
        std::fs::write(checkout.0.join("right.rs"), r#"#![no_std]
            pub extern "C" fn main() -> u64 { shared::read(shared::make(&shared::Value(42))) }
        "#).unwrap();
        let compile = |app: &str, file: &str, previous: &[FunctionEntry]| {
            let mut table = None;
            let (session, result) = stream_install(&checkout, &[("shared", "shared.rs"), (app, file)], None, false, |image| {
                assert_eq!(image.recipe.vtables.len(), 1);
                table = Some(image.recipe.vtables[0]);
                image
            });
            let built = result.unwrap();
            if !previous.is_empty() { assert_eq!(built.linked_from_cache + 1, built.visited); }
            let boot = desktop::Candidate::find(checkout.path(), app, &[], &session, false, None).unwrap().unwrap();
            let pin = &*boot.lease;
            let seal = seal_id(&boot.seal).unwrap();
            let image = stream_pages(pin).into_iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
            let src = Source::open(pin, &image, &boot.seal).unwrap().unwrap();
            let id = table.unwrap();
            let (row, pack, digest, meta) = src.data(id).unwrap().unwrap();
            let (pool, lease) = pin.backend();
            let file = PoolFile { kind: PoolFileKind::Pack, id: pack.entry.pack_id };
            let pack = DetachedPack::open(pack, pool.detach(lease, &[file]).unwrap(), &NeverCancel).unwrap();
            let bytes = pack.record(&row.locator, id, RecordKind::Data, &NeverCancel).unwrap();
            let record = DataRecord::decode_verified_parts(&bytes, digest, pool_cert::sha).unwrap();
            let makers = DataMeta::decode(meta, &record).unwrap().vtable.unwrap().makers;
            assert!(makers.iter().all(|sym| src.arena().unwrap().lookup(sym).is_some()));
            (verify_stream(&boot, &session, built.visited, 42, previous, built.linked_from_cache, 0), row, makers)
        };
        let (left, first, both) = compile("left", "left.rs", &[]);
        let (_, second, one) = compile("right", "right.rs", &left);
        assert_eq!(first, second);
        assert_eq!((both.len(), one.len()), (2, 1));
        assert!(both.contains(&one[0]));
    }

    #[test]
    fn desktop_precompile_keeps_a_vtable_maker_lowered_after_its_table() {
        isolated_test!(desktop_precompile_keeps_a_vtable_maker_lowered_after_its_table);
        two_vtable_makers("direct", "promoted");
    }

    #[test]
    fn desktop_precompile_keeps_a_vtable_maker_lowered_before_its_table() {
        isolated_test!(desktop_precompile_keeps_a_vtable_maker_lowered_before_its_table);
        two_vtable_makers("promoted", "direct");
    }

    /// `direct` makes a trait object. `promoted` has it inside a constant, and names no vtable
    /// itself. Whichever is captured first, an edit finds both.
    fn two_vtable_makers(first: &str, second: &str) {
        with_precompiled_desktop(&vtable_makers_source(first, second), |out, boot| {
            assert_eq!(hydrated_makers(out, boot), ["direct", "promoted"], "{first} first");
        });
    }

    fn vtable_makers_source(first: &str, second: &str) -> String {
        // Each call leads to the next body, so one worker lowers them in this order.
        concat!("#![no_std]", unsizing_lang_items!(), r#"
            pub trait Handler { fn answer(&self) -> u64; }
            pub struct Value(pub u64);
            impl Handler for Value { fn answer(&self) -> u64 { self.0 } }
            pub struct Held { pub handler: &'static dyn Handler }
            #[inline(never)] pub fn read(h: &dyn Handler) -> u64 { h.answer() }
            #[inline(never)] pub fn held(h: &'static Held) -> u64 { read(h.handler) }
            #[inline(never)] pub fn direct(v: &Value) -> u64 { read(v) + DIRECT }
            #[inline(never)] pub fn promoted(v: &Value) -> u64 { held(&Held { handler: &Value(25) }) + PROMOTED }
            #[inline(never)] pub fn last(v: &Value) -> u64 { 0 }
            pub extern "C" fn main() -> u64 { FIRST(&Value(17)) }
        "#).replace("FIRST", first).replace(&first.to_uppercase(), &format!("{second}(v)")).replace(&second.to_uppercase(), "last(v)")
    }

    /// Runs the image, attaches its front, and names the makers of its one vtable.
    fn hydrated_makers(out: jit::pool_link::PoolLinkOutcome, boot: &desktop::Candidate) -> Vec<String> {
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 42);
        boot.pin_sources(None);
        let (gate, session) = (warm.unit.hydrate.clone(), warm.unit.session.clone());
        let up = &mut *warm.unit as *mut Unit;
        // SAFETY: the test pins the running unit until the front is attached.
        let live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
        let makers = warm.unit.vtable_makers.lock().unwrap().clone();
        assert_eq!(makers.len(), 1);
        let mut names: Vec<_> = makers.values().flatten().map(|&slot| warm.unit.fns[slot as usize].name().rsplit("::").next().unwrap().to_string()).collect();
        names.sort_unstable();
        drop(live);
        warm.end();
        names
    }

    #[test]
    fn desktop_resume_keeps_a_promoted_vtable_maker() {
        isolated_test!(desktop_resume_keeps_a_promoted_vtable_maker);
        reused_vtable_makers("direct", "promoted");
    }

    #[test]
    fn desktop_resume_keeps_a_vtable_maker_after_a_promoted_one() {
        isolated_test!(desktop_resume_keeps_a_vtable_maker_after_a_promoted_one);
        reused_vtable_makers("promoted", "direct");
    }

    /// A body taken from a checkpoint or from an earlier image is not lowered again, and the
    /// vtable's own list of makers stays behind: each proof must name what its body makes.
    fn reused_vtable_makers(first: &str, second: &str) {
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), vtable_makers_source(first, second)).unwrap();
        // main, direct, promoted, read, held, last and answer. The checkpoint has them all.
        const BODIES: u64 = 7;
        let (_, stopped) = stream_precompile(&checkout, SINGLE_CRATE, Some(BODIES), false);
        assert_eq!(stopped.unwrap_err(), "cancel");
        for from in ["the checkpoint", "the image"] {
            let (session, result) = stream_precompile(&checkout, SINGLE_CRATE, None, false);
            let built = result.unwrap();
            assert_eq!((built.visited, built.linked_from_cache), (BODIES, BODIES));
            let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
            assert_eq!(hydrated_makers(boot.launch(&session).unwrap(), &boot), ["direct", "promoted"], "{first} first, from {from}");
        }
    }

    /// One team member or many: the same bodies, proofs, initializers and vtable makers.
    #[test]
    fn desktop_precompile_is_the_same_for_any_number_of_workers() {
        isolated_test!(desktop_precompile_is_the_same_for_any_number_of_workers);
        use crate::cache::{pool_index::seal_id, pool_source::Source};
        use jit::cache_target::FOLLOWED;
        use std::collections::BTreeMap;
        use std::fmt::Write;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        const CHAINS: u64 = 24;
        // Of each chain: `named` has the assembler name a static, and `used` reads it as code does.
        // Only a constant leads from one to the other, so `used` is lowered after the owner's turn
        // that captured `named`, and a worker can capture it. The static alone leads to `hooked`.
        // `direct` and `promoted` make one trait object, the second inside a constant. `own` needs
        // writable storage and a thread-local.
        let mut src = String::from(concat!("#![no_std] #![feature(thread_local)]", unsizing_lang_items!(), r#"
            pub trait Handler { fn answer(&self) -> u64; }
            pub struct Held { pub handler: &'static dyn Handler, pub next: &'static [&'static [u64; 2]; 2] }
            static mut COUNT: u64 = 1;
            #[thread_local] static mut LOCAL: u64 = 2;
            #[inline(never)] pub fn read(h: &dyn Handler) -> u64 { h.answer() }
            #[inline(never)] pub fn held(h: &'static Held, v: u64) -> u64 { read(h.handler) ^ h.next[1][0] ^ v }
            #[inline(never)] pub fn call(f: &'static &'static fn(u64) -> u64, v: u64) -> u64 { (**f)(v) }
        "#));
        let load = if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) { "adrp {0}, {1}@PAGE\nadd {0}, {0}, {1}@PAGEOFF" }
            else if cfg!(target_arch = "aarch64") { "adrp {0}, {1}\nadd {0}, {0}, :lo12:{1}" } else { "lea {0}, [rip + {1}]" };
        for i in 0..CHAINS {
            writeln!(src, r#"
                pub struct V{i}(pub u64);
                impl Handler for V{i} {{ fn answer(&self) -> u64 {{ self.0 }} }}
                fn hooked{i}(v: u64) -> u64 {{ v ^ {i} }}
                static HOOK{i}: fn(u64) -> u64 = hooked{i};
                static OUTER{i}: &fn(u64) -> u64 = &HOOK{i};
                #[inline(never)] fn named{i}() -> u64 {{
                    let p: u64;
                    unsafe {{ asm!("{load}", out(reg) p, sym OUTER{i}, options(nomem, nostack, preserves_flags)); }}
                    call(&&(used{i} as fn(u64) -> u64), p)
                }}
                #[inline(never)] fn used{i}(v: u64) -> u64 {{ call(&OUTER{i}, v) ^ direct{i}(v) }}
                #[inline(never)] fn direct{i}(v: u64) -> u64 {{ read(&V{i}(v)) ^ promoted{i}(v) }}
                #[inline(never)] fn promoted{i}(v: u64) -> u64 {{ held(&Held {{ handler: &V{i}({i}), next: &[&[{i}, 1], &[2, {i}]] }}, v) ^ own{i}(v) }}
                #[inline(never)] fn own{i}(v: u64) -> u64 {{ unsafe {{ COUNT ^= {i}; LOCAL ^= v; COUNT ^ LOCAL }} }}"#).unwrap();
        }
        let calls: Vec<_> = (0..CHAINS).map(|i| format!("named{i}()")).collect();
        writeln!(src, "pub extern \"C\" fn main() -> u64 {{ {} }}", calls.join(" ^ ")).unwrap();
        std::fs::write(checkout.0.join("main.rs"), src).unwrap();
        let build = |workers| {
            for n in &FOLLOWED { n.store(0, Ordering::Relaxed); }
            let mut bodies = BTreeMap::new();
            // A forced walk adopts nothing.
            let (session, result) = stream_install_from(&checkout, SINGLE_CRATE, workers, None, true, |_| {}, |image| {
                for (_, f) in &image.checked.placed.as_ref().unwrap().bodies {
                    let row = (f.entry.object_id, f.entry.cert_digest, f.entry.dep_summary_digest, f.shape.certificate.to_vec(), f.refs().collect::<Vec<_>>());
                    assert!(bodies.insert((*f.owner(), f.entry.fn_code_key), row).is_none());
                }
                image
            });
            let built = result.unwrap();
            assert_eq!((built.compiled_o3, built.visited), (built.visited, bodies.len() as u64));
            let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
            let seal = seal_id(&boot.seal).unwrap();
            let page = stream_pages(&boot.lease).into_iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
            let source = Source::open(&boot.lease, &page, &boot.seal).unwrap().unwrap();
            let mut data = BTreeMap::new();
            for id in source.directory().unwrap().descriptors.values().filter_map(|d| d.storage()) {
                let (_, _, digest, meta) = source.data(id).unwrap().unwrap();
                data.insert(id, (digest, meta.to_vec()));
            }
            let [owner, worker, left] = [0, 1, 2].map(|i| FOLLOWED[i].load(Ordering::Relaxed));
            assert_eq!((owner + worker) as u64, built.visited);
            // Every `own` and `named` is the owner's. The workers take most of the others.
            assert!(owner as u64 >= 2 * CHAINS && worker as u64 >= 2 * CHAINS, "{workers} workers: {owner} by the owner, {worker} by a worker");
            (bodies, data, left)
        };
        let (bodies, data, left) = build(1);
        // main, read, held, call and seven of each chain.
        assert_eq!(bodies.len() as u64, 4 + 7 * CHAINS);
        assert!(left as u64 >= CHAINS, "only {left} statics were a worker's to leave");
        for workers in [2, 4, 8, 8, 8] {
            let (other, storage, left) = build(workers);
            assert!(left > 0, "{workers} workers: none left a static to the owner");
            assert!(bodies.keys().eq(other.keys()), "{workers} workers reach other bodies");
            for (key, body) in &bodies { assert!(other[key] == *body, "{workers} workers: another body or proof of {key:?}"); }
            assert!(data == storage, "{workers} workers: other initializers or vtable makers");
        }
    }

    #[test]
    fn desktop_pool_first_edit_rebuilds_an_installed_vtable_maker() {
        isolated_test!(desktop_pool_first_edit_rebuilds_an_installed_vtable_maker);
        edit_precompiled_data(DataEdit::Maker);
    }

    #[test]
    fn desktop_pool_first_edit_refuses_a_mapped_trait_object_layout_change() {
        isolated_test!(desktop_pool_first_edit_refuses_a_mapped_trait_object_layout_change);
        edit_precompiled_data(DataEdit::Layout);
    }

    #[test]
    fn desktop_pool_staged_edit_takes_a_mapped_trait_object_layout_change() {
        isolated_test!(desktop_pool_staged_edit_takes_a_mapped_trait_object_layout_change);
        edit_precompiled_data(DataEdit::Staged);
    }

    #[test]
    fn desktop_pool_layout_edit_restarts_where_no_thread_can_be_listed() {
        isolated_test!(desktop_pool_layout_edit_restarts_where_no_thread_can_be_listed);
        crate::inspect::instrument::UNLISTED.store(true, Ordering::Relaxed);
        edit_precompiled_data(DataEdit::Unlisted);
    }

    #[test]
    fn desktop_pool_first_edit_follows_nested_initializers() {
        isolated_test!(desktop_pool_first_edit_follows_nested_initializers);
        edit_precompiled_data(DataEdit::Nested);
    }

    #[test]
    fn desktop_pool_first_edit_rebuilds_the_readers_of_a_const() {
        isolated_test!(desktop_pool_first_edit_rebuilds_the_readers_of_a_const);
        edit_precompiled_data(DataEdit::Const);
    }

    enum DataEdit { Maker, Layout, Unlisted, Staged, Nested, Const }

    fn edit_precompiled_data(edit: DataEdit) {
        use crate::reload::{self, watch_events::PoolWatch};
        let maker_src = handler_fixture!(r#"
            pub struct Value { pub n: u32 }
            impl Handler for Value { fn answer(&self) -> u64 { self.n as u64 } }
            pub extern "C" fn main() -> u64 {
                let value = Value { n: 42 };
                read(&value)
            }"#);
        let (src, before, after) = match edit {
            DataEdit::Maker => (maker_src, "n: 42", "n: 73"),
            DataEdit::Layout | DataEdit::Staged => (maker_src, "n: u32", "n: u64"),
            DataEdit::Unlisted => (r#"#![no_std]
                pub struct Value { pub n: u32 }
                #[inline(never)] pub fn value() -> u64 { let v = Value { n: 42 }; v.n as u64 }
                pub extern "C" fn main() -> u64 { value() }
            "#, "n: u32", "n: u64"),
            DataEdit::Nested => (r#"#![no_std]
                #[inline(never)] pub fn load(p: &'static &'static u64) -> u64 { **p }
                pub extern "C" fn main() -> u64 { load(&&10) + 32 }
            "#, "+ 32", "+ 63"),
            // Both are folded: nothing in the mapped code names either.
            DataEdit::Const => (r#"#![no_std]
                const BASE: u64 = 10;
                const SUM: u64 = BASE + 32;
                pub extern "C" fn main() -> u64 { SUM }
            "#, "= 10", "= 41"),
        };
        let layout = matches!(edit, DataEdit::Layout | DataEdit::Unlisted);
        let held = matches!(edit, DataEdit::Layout);
        let why = if matches!(edit, DataEdit::Unlisted) { "cannot be read" } else { "trait objects" };
        // the app a restart is about to launch: nothing of it ran before the edit
        let staged = matches!(edit, DataEdit::Staged);
        with_precompiled_desktop(src, |out, boot| {
            let root = out.main;
            let mut warm = Run { unit: out.unit, main: root, session: None };
            let gate = warm.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let entry = warm.unit.entry(root);
            let hit = bridge.installed(root).unwrap();
            let images = bridge.boot.storage.images.as_ref().unwrap();
            let table = if matches!(edit, DataEdit::Nested) {
                assert!(hit.object.proof.reads().iter().any(|r| r.kind == ReadKind::Layout && matches!(r.subject,
                    Subject::Key(k) if images.image(hit.object.domain, k).is_some() && !hit.object.data.ids().any(|v| v == k))));
                None
            } else if matches!(edit, DataEdit::Const | DataEdit::Unlisted) {
                None
            } else {
                let maker = hit.object.proof.reads().iter().find(|r| r.kind == ReadKind::VtableMaker)
                    .expect("main must construct a trait object");
                assert_eq!(maker.subject, Subject::Code(bridge.symbol(root).unwrap()));
                let table = images.image(hit.object.domain, maker.context).unwrap().address;
                assert!(hit.object.links.makes.contains(&table));
                assert!(warm.unit.syms.is_vtable(table));
                Some(table)
            };
            if !staged { assert_eq!(warm.call(root), 42); }
            let c = jit::jit_obs().snapshot().counters;
            assert_eq!((c.frontend_starts, c.fns_compiled, c.genuine_misses), (0, 0, 0));

            boot.pin_sources(None);
            let index = boot.files.iter().position(|f| f.role == crate::codedb::probe::FileRole::Source && f.path.ends_with("/main.rs")).unwrap();
            let path = boot.files[index].path.clone();
            std::fs::write(&path, src.replace(before, after)).unwrap();
            gate.request_edit(PoolWatch::source_edits(&boot.files, &[index]).unwrap());
            let session = warm.unit.session.clone();
            let up = &mut *warm.unit as *mut Unit;
            // SAFETY: the test pins the running unit through attachment and the synchronous edit.
            let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            if let Some(table) = table { assert!(warm.unit.vtable_makers.lock().unwrap()[&table].contains(&root)); }
            let file = warm.unit.prog.file_paths.iter().position(|p| p == &path).unwrap() as u32;
            let edit = reload::Edit { file, path, src: gate.edits()[0].1.to_vec() };
            // (the app it replaces may be one no edit applies to any more)
            if staged { reload::mark_unit_suspect(std::ptr::null(), "an internal compiler error"); }
            // SAFETY: this test is the only user of the runtime until the transaction returns.
            let patch = unsafe {
                jit::set_runtime_unit(up);
                let patch = if staged { reload::apply_staged(up, vec![edit]) } else { reload::apply_update(up, vec![edit]) };
                jit::clear_runtime_unit_for_test(up);
                patch
            };
            assert_eq!(warm.unit.entry(root), entry);
            if layout {
                // A struct the reason names keeps its running text and waits for the restart.
                assert_eq!(patch.rung, if held { reload::Rung::Patch } else { reload::Rung::Restart }, "{:?}", patch.lines);
                assert!(patch.lines.iter().any(|line| line.contains(why) && line.starts_with(reload::HELD) == held), "{:?}", patch.lines);
                assert_eq!(warm.unit.fns[root as usize].code, hit.code);
                assert_eq!(warm.call(root), 42);
            } else if staged {
                assert_eq!(patch.rung, reload::Rung::Patch, "{:?}", patch.lines);
                let made: Vec<u64> = warm.unit.vtables.snapshot().into_values().collect();
                let [made] = made[..] else { panic!("{made:x?}") };
                assert_ne!(Some(made), table);
                // SAFETY: a vtable is [drop, size, align, methods...].
                assert_eq!(unsafe { *((made + 8) as *const [u64; 2]) }, [8, 8]);
                assert_eq!(warm.call(root), 42);
            } else {
                assert_eq!(patch.rung, reload::Rung::Patch, "{:?}", patch.lines);
                assert!(reload::restart_pending().is_empty());
                assert_ne!(warm.unit.fns[root as usize].code, hit.code);
                assert_eq!(warm.call(root), 73);
                // A newly linked app is to replace it: the patched code runs on without a front.
                // SAFETY: as above.
                let release = || unsafe { jit::release_pool_front(up, "replaced") };
                unsafe { jit::set_runtime_unit(up); }
                let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while let Err(why) = release() {
                    assert!(std::time::Instant::now() < end, "{why}");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                assert_eq!(release(), Err("no front is attached"));
                unsafe { jit::clear_runtime_unit_for_test(up); }
                assert_eq!((warm.unit.hydrate.state(), warm.unit.hydrate.failure_message()), (jit::HydrateState::Failed, Some("replaced".into())));
                assert!(warm.unit.prog.files.is_empty() && warm.unit.cache.is_none());
                assert_eq!(warm.call(root), 73);
            }
        });
    }

    #[test]
    fn desktop_precompile_combines_tls_beyond_the_fixed_reserve() {
        isolated_test!(desktop_precompile_combines_tls_beyond_the_fixed_reserve);
        use crate::cache::{pool_data::{PoolSymDesc, TlsForm}, pool_index::seal_id, pool_source::Source};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("shared.rs"), r#"#![no_std] #![feature(thread_local)]
            #[thread_local] pub static mut SHARED: [u8; 10240] = [0; 10240];
            #[inline(never)] pub fn bump() -> u64 { unsafe {
                SHARED[0] += 1;
                SHARED[0] as u64
            } }
        "#).unwrap();
        std::fs::write(checkout.0.join("left.rs"), r#"#![no_std]
            pub extern "C" fn main() -> u64 { shared::bump() }
        "#).unwrap();
        std::fs::write(checkout.0.join("right.rs"), r#"#![no_std] #![feature(thread_local)]
            #[thread_local] static mut LOCAL: [u8; 10240] = [0; 10240];
            pub extern "C" fn main() -> u64 { unsafe {
                LOCAL[0] = 37;
                shared::SHARED[0] = 4;
                shared::bump() + LOCAL[0] as u64
            } }
        "#).unwrap();
        let compile = |app: &str, file: &str, previous: &[FunctionEntry], hits: u64, expected: u64| {
            let (session, result) = stream_precompile(&checkout, &[("shared", "shared.rs"), (app, file)], None, false);
            let built = result.unwrap();
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (2, hits, 2 - hits));
            let boot = desktop::Candidate::find(checkout.path(), app, &[], &session, false, None).unwrap().unwrap();
            let seal = seal_id(&boot.seal).unwrap();
            let image = stream_pages(&boot.lease).into_iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
            let src = Source::open(&boot.lease, &image, &boot.seal).unwrap().unwrap();
            let initializers: Vec<_> = src.directory().unwrap().descriptors.values().filter_map(|desc| match desc {
                PoolSymDesc::ThreadLocal(t) => {
                    assert_eq!(t.form, TlsForm::Block);
                    Some(src.data(t.initializer).unwrap().unwrap().0)
                }
                _ => None,
            }).collect();
            assert_eq!(initializers.len() as u64, 1 + hits);
            (verify_stream(&boot, &session, 2, expected, previous, hits, 0), initializers)
        };
        let (left, shared) = compile("left", "left.rs", &[], 0, 1);
        let (_, right) = compile("right", "right.rs", &left, 1, 42);
        assert!(right.contains(&shared[0]), "the fresh root and the reused callee share one original TLS initializer");

        // Lose only the initializer, leaving the code and its certificate
        // available from both siblings. Neither is sufficient for a hit.
        let id = shared[0].locator.pack_id;
        assert!(left.iter().all(|body| body.locator.pack_id != id));
        let file = crate::cache::pool_io::file_name(PoolFile { kind: relax_pool_wire::PoolFileKind::Pack, id });
        let path = files(&checkout.0).into_iter().find(|(p, ..)| p.ends_with(&file)).unwrap().0;
        std::fs::remove_file(path).unwrap();
        std::fs::copy(checkout.0.join("left.rs"), checkout.0.join("third.rs")).unwrap();
        let (_, repaired) = compile("third", "third.rs", &left, 0, 1);
        assert_eq!(repaired[0].data_id, shared[0].data_id);
    }

    #[test]
    fn desktop_import_identity_agrees_across_live_and_offline_publication() {
        isolated_test!(desktop_import_identity_agrees_across_live_and_offline_publication);
        use crate::cache::{pool_data::PoolSymDesc, pool_index::seal_id, pool_source::Source};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            extern "C" { fn abs(n: i32) -> i32; }
            pub extern "C" fn main() -> u64 { unsafe { abs(0xffffffd6u32 as i32) as u64 } }
        "#).unwrap();
        let declaration = |session: &Arc<crate::Session>| {
            let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], session, false, None).unwrap().unwrap();
            let seal = seal_id(&boot.seal).unwrap();
            let page = stream_pages(&boot.lease).into_iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
            let src = Source::open(&boot.lease, &page, &boot.seal).unwrap().unwrap();
            let mut imports = src.directory().unwrap().descriptors.iter().filter_map(|(&key, desc)| match desc {
                PoolSymDesc::Foreign(i) if i.name == "abs" => Some((key, i.clone())),
                _ => None,
            });
            let row = imports.next().unwrap();
            assert!(imports.next().is_none());
            assert_eq!(row.1.abi, pool_import_abi(boot.seal.abi, row.1.def, "abs", true));
            row
        };
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        assert_eq!(cold.call(cold.main), 42);
        let live = cold.session.clone().unwrap();
        let image = call(Class::Program, || {
            cold.unit.flush_cache_records();
            live.finish_desktop(&cold.unit).unwrap()
        });
        live.publish_desktop(image).unwrap();
        let binding = declaration(&cold.unit.session);
        cold.end();
        let (session, result) = stream_precompile(&checkout, &[("pool_desktop_run", "main.rs")], None, false);
        assert_eq!(result.unwrap().linked_from_cache, 0);
        assert_eq!(binding, declaration(&session));
    }

    #[test]
    fn desktop_precompile_links_shared_and_local_declarations_of_one_import() {
        isolated_test!(desktop_precompile_links_shared_and_local_declarations_of_one_import);
        use crate::cache::{pool_data::PoolSymDesc, pool_index::seal_id, pool_source::Source};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("shared.rs"), r#"#![no_std]
            extern "C" { #[link_name = "abs"] fn shared_abs(n: i32) -> i32; }
            #[inline(never)] pub fn magnitude(n: i32) -> u64 { unsafe { shared_abs(n) as u64 } }
            #[inline(never)] pub fn address() -> u64 { shared_abs as *const () as u64 }
        "#).unwrap();
        std::fs::write(checkout.0.join("left.rs"), r#"#![no_std]
            pub extern "C" fn main() -> u64 { shared::magnitude(0xffffffd6u32 as i32) }
        "#).unwrap();
        std::fs::write(checkout.0.join("right.rs"), r#"#![no_std]
            extern "C" { #[link_name = "abs"] fn local_abs(n: i32) -> i32; }
            pub extern "C" fn main() -> u64 { (unsafe { local_abs(0xfffffffdu32 as i32) as u64 }) ^ shared::magnitude(0xffffffd6u32 as i32) }
        "#).unwrap();
        let compile = |app: &str, file: &str, previous: &[FunctionEntry], hits: u64, expected: u64| {
            let (session, result) = stream_precompile(&checkout, &[("shared", "shared.rs"), (app, file)], None, false);
            let built = result.unwrap();
            assert_eq!((built.visited, built.linked_from_cache, built.compiled_o3), (2, hits, 2 - hits));
            let boot = desktop::Candidate::find(checkout.path(), app, &[], &session, false, None).unwrap().unwrap();
            let seal = seal_id(&boot.seal).unwrap();
            let image = stream_pages(&boot.lease).into_iter().find(|p| p.kind == PageKind::Image && p.seal == seal).unwrap();
            let src = Source::open(&boot.lease, &image, &boot.seal).unwrap().unwrap();
            let declarations: std::collections::HashSet<_> = src.directory().unwrap().descriptors.values().filter_map(|desc| match desc {
                PoolSymDesc::Foreign(i) if i.name == "abs" => Some(i.def),
                _ => None,
            }).collect();
            assert_eq!(declarations.len() as u64, 1 + hits);
            verify_stream(&boot, &session, 2, expected, previous, hits, 0)
        };
        let left = compile("left", "left.rs", &[], 0, 42);
        compile("right", "right.rs", &left, 1, 41);

        // A static alias can name the address of the external. Neither
        // caller dereferences the alias or calls through it. Their two
        // distinct definitions keep independent relocation identities.
        std::fs::write(checkout.0.join("address.rs"), r#"#![no_std]
            pub extern "C" fn main() -> u64 { (shared::address() != 0) as u64 }
        "#).unwrap();
        std::fs::write(checkout.0.join("mixed.rs"), r#"#![no_std]
            extern "C" { #[link_name = "abs"] static ABS_ADDRESS: u8; }
            pub extern "C" fn main() -> u64 {
                let local = unsafe { &raw const ABS_ADDRESS };
                (local as u64) ^ shared::address()
            }
        "#).unwrap();
        let address = compile("address", "address.rs", &[], 0, 1);
        let mixed = compile("mixed", "mixed.rs", &address, 1, 0);
        assert_eq!(mixed.iter().filter(|row| address.iter().any(|old| row.fn_code_key == old.fn_code_key)).count(), 1);
    }

    pub(crate) fn with_precompiled_desktop(src: &str, check: impl FnOnce(jit::pool_link::PoolLinkOutcome, &desktop::Candidate)) {
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), src).unwrap();
        let (mut cold, image) = precompile_for_edit(&checkout, true);
        let session = cold.unit.session.clone();
        cold.session.as_ref().unwrap().publish_desktop(image).unwrap();
        // SAFETY: nothing runs in it. The process goes on to the next one.
        unsafe { jit::retire_unit(&mut *cold.unit); }
        drop(cold);
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        check(boot.launch(&session).unwrap(), &boot);
    }

    #[test]
    fn a_failed_precompile_waits_for_its_slabs() {
        isolated_test!(a_failed_precompile_waits_for_its_slabs);
        slabs_end_after_a_late_failure(false);
    }

    #[test]
    fn a_panicked_precompile_waits_for_its_slabs() {
        isolated_test!(a_panicked_precompile_waits_for_its_slabs);
        slabs_end_after_a_late_failure(true);
    }

    /// The image is published while the compiler's end beside it panics: the precompile returns
    /// that as its error, or unwinds.
    fn slabs_end_after_a_late_failure(unwinds: bool) {
        use relax_base::test_points;
        if jit::cache_target::slab_tls().is_none() { return; }
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std] pub extern \"C\" fn main() -> u64 { 42 }").unwrap();
        let (cold, image) = precompile_for_edit(&checkout, true);
        let pool = cold.session.as_ref().unwrap();
        test_points::begin();
        let building = test_points::hold("slab-committed", None);
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let set = released.clone();
        // The slabs' thread goes on only well after the publication and the failure.
        let release = std::thread::spawn(move || {
            building.wait();
            std::thread::sleep(std::time::Duration::from_millis(100));
            set.store(true, Ordering::Release);
            building.release();
        });
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slabs = pool.slabs_end();
            crate::pool::scope(|scope| {
                let publish = scope.spawn(|| pool.publish_desktop(image));
                let retire = scope.spawn(|| -> () { panic!("retiring the compiler") });
                assert_eq!(publish.join().unwrap(), Ok(1));
                let Err(panic) = retire.join() else { return Ok(()) };
                if unwinds { std::panic::resume_unwind(panic); }
                Err("a retirement panicked")
            })
        }));
        assert!(released.load(Ordering::Acquire), "the slabs' thread outlived the precompile");
        assert_eq!(ended.ok(), if unwinds { None } else { Some(Err("a retirement panicked")) });
        release.join().unwrap();
        cold.end();
    }

    /// The declarations of the dependencies are settled beside the app's check, and have all asked
    /// their queries before it starts here. The app's errors are still the check's, each time the
    /// same: an overlap its item check meets, and a constant that does not evaluate.
    #[test]
    fn a_desktop_check_keeps_the_errors_of_the_app() {
        isolated_test!(a_desktop_check_keeps_the_errors_of_the_app, cores = 4);
        use relax_base::test_points;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        test_points::begin();
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("dep.rs"), "#![no_std] pub trait Tr {} pub struct Held<const N: usize>; pub const LEN: usize = 3; impl Tr for Held<LEN> {}").unwrap();
        let checked = |app: &str, settled_first: bool| {
            std::fs::write(checkout.0.join("main.rs"), format!("#![no_std] {app} pub extern \"C\" fn main() -> u64 {{ 42 }}")).unwrap();
            let (mut cold, writer) = prepare_chain(&checkout, Mode::On, Some(Default::default()), 0, true, &[("desktop_dep", "dep.rs"), ("desktop_app", "main.rs")]);
            let app = cold.unit.prog.crates.len() as u32 - 1;
            // Whichever goes first, the check has the errors.
            let (first, then) = if settled_first { ("dependencies-settled", "desktop-check") } else { ("desktop-check", "dependencies-settled") };
            let seen = test_points::seen(first);
            let held = test_points::hold(then, None);
            let (errors, settled) = std::thread::scope(|scope| {
                scope.spawn(move || {
                    held.wait();
                    while test_points::seen(first) == seen { std::thread::yield_now(); }
                    held.release();
                });
                // Off the owner, as a run: its workers ask the owner for constants.
                crate::check::check_desktop(&mut cold.unit, &[app])
            });
            assert_eq!(settled.is_some(), errors.is_empty());
            drop(writer);
            cold.end();
            errors
        };
        for (app, code) in [
            ("pub struct S; impl desktop_dep::Tr for S {} impl desktop_dep::Tr for S {}", Some("E0119")),
            ("pub const BAD: usize = [0usize; 1][desktop_dep::LEN]; pub static USES: [u8; BAD] = [0; BAD];", Some("E0080")),
            ("pub struct S; impl desktop_dep::Tr for S {}", None),
        ] {
            let errors = checked(app, true);
            match code {
                Some(code) => assert!(errors.iter().any(|e| e.contains(code)), "{code}: {errors:?}"),
                None => assert!(errors.is_empty(), "{errors:?}"),
            }
            for first in [false, true, false] { assert_eq!(checked(app, first), errors); }
        }
    }

    /// The sources change while an image is published and its slabs are being linked: neither is
    /// kept, and the publication waits for the slabs' thread.
    #[test]
    fn a_refused_publication_discards_the_slabs_linked_for_it() {
        isolated_test!(a_refused_publication_discards_the_slabs_linked_for_it);
        use relax_base::test_points;
        if jit::cache_target::slab_tls().is_none() { return; }
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std] pub extern \"C\" fn main() -> u64 { 42 }").unwrap();
        let (cold, image) = precompile_for_edit(&checkout, true);
        let pool = cold.session.as_ref().unwrap();
        test_points::begin();
        let publishing = test_points::hold("slabs-linking", None);
        let published = std::thread::scope(|scope| {
            scope.spawn(move || {
                publishing.wait();
                pool.publisher.note_source_mutation();
                publishing.release();
            });
            pool.publish_desktop(image)
        });
        assert!(published.is_err(), "{published:?}");
        assert_eq!(["slabs-thread", "slabs-thread-end", "slab-committed"].map(test_points::seen), [1, 1, 0]);
        let root = crate::run::desktop_pool_root(&crate::dirs::workspace_dir(), false).unwrap();
        let left: Vec<_> = std::fs::read_dir(root.join(crate::cache::pool_publish::slab_build::FOLDER)).into_iter().flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".slab") || n.ends_with(".side") || n.starts_with("launch-") || n.starts_with(".tmp-")).collect();
        assert!(left.is_empty(), "{left:?}");
        cold.end();
    }

    #[test]
    fn precompiled_cold_functions_execute_and_promote_from_o1() {
        isolated_test!(precompiled_cold_functions_execute_and_promote_from_o1);
        promote_cold_functions(false);
    }

    #[test]
    fn streamed_cold_functions_execute_and_promote_from_o1() {
        isolated_test!(streamed_cold_functions_execute_and_promote_from_o1);
        promote_cold_functions(true);
    }

    fn promote_cold_functions(streamed: bool) {
        use relax_pool_wire::TierRank;
        crate::borrowck::lazy::disable_gandalf();
        jit::stop_queue_workers(std::time::Duration::from_secs(1));
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[cold] pub fn slow() -> u64 { 20 }
            pub fn panic_in_cleanup() -> u64 { 2 }
            #[cold] pub fn fmt_fallback() -> u64 { 1 }
            #[inline(never)] pub fn fmt() -> u64 { 2 }
            pub extern "C" fn main() -> u64 { slow() * panic_in_cleanup() + fmt() + fmt_fallback() }
        "#).unwrap();
        let (cold, image) = precompile_for_edit(&checkout, streamed);
        if streamed {
            assert!(image.functions.is_empty());
            let placed = image.checked.placed.as_ref().unwrap();
            assert_eq!(placed.bodies.len(), 5);
            assert_eq!(placed.bodies.iter().filter(|(_, f)| f.entry.verdict.rank == TierRank::O1).count(), 3);
        } else {
            assert_eq!(image.verdicts().filter(|v| v.as_ref().is_ok_and(|v| v.rank == TierRank::O1)).count(), 3);
        }
        cold.session.as_ref().unwrap().publish_desktop(image).unwrap();
        let options = cold.unit.session.options.clone();
        let session = Arc::new(crate::Session { options, ..Default::default() });
        let find = || desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let boot = find();
        assert_eq!(boot.is_complete_o3().unwrap(), streamed.then_some(5));
        let page = boot.lease.desktop_pages(boot.seal.key.app_id_digest).unwrap()[0];
        let source = crate::cache::pool_source::Source::open(&boot.lease, &page, &boot.seal).unwrap().unwrap();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 43);
        assert_eq!(warm.unit.pool_verdict(warm.main).unwrap().rank, TierRank::O3Baseline);
        let gate = warm.unit.hydrate.clone();
        let bridge = gate.pool_bridge().unwrap();
        let mut promote = None;
        let mut formatting = 0;
        for id in 0..bridge.slot_count() as u32 {
            if id == warm.main { continue; }
            let v = warm.unit.pool_verdict(id).unwrap();
            let binding = bridge.slot_binding(id).unwrap();
            assert!(v.verified && v.counting_eligible && !v.provisional && !v.capped, "{v:?}");
            if binding.name.ends_with("::fmt") {
                assert_eq!(v.rank, TierRank::O3Baseline);
                formatting += 1;
            } else {
                assert_eq!(v.rank, TierRank::O1);
            }
            let candidate = source.function(binding.sym, binding.family, None).unwrap();
            assert_eq!(candidate.map(|(entry, _, _)| entry.verdict), (streamed || v.rank == TierRank::O3Baseline).then_some(v));
            if binding.name.ends_with(if streamed { "::slow" } else { "::fmt_fallback" }) { promote = Some((id, binding.sym)); }
        }
        assert_eq!(formatting, 1);
        let (id, sym) = promote.unwrap();
        let up = &mut *warm.unit as *mut Unit;
        gate.request(jit::HydrateDemand::Host);
        // SAFETY: this test pins the unit through the synchronous attach and the build.
        let live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
        assert!(unsafe { jit::compile_tier1(up, id) });
        assert_eq!(warm.unit.pool_verdict(id).unwrap().rank, TierRank::O3Baseline);
        assert_eq!(warm.call(warm.main), 43);
        let delta = call(Class::Program, || {
            warm.unit.flush_cache_records();
            live.finish_desktop(&warm.unit).unwrap()
        });
        assert_eq!(live.publish_desktop(delta).unwrap(), 1);
        warm.end();
        let out = find().launch(&session).unwrap();
        let mut again = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(again.call(again.main), 43);
        let id = again.unit.hydrate.pool_bridge().unwrap().slot(sym).unwrap();
        assert_eq!(again.unit.pool_verdict(id).unwrap().rank, TierRank::O3Baseline);
    }

    /// The samples of a run have a bounded function built in full; its entry takes the build at
    /// once, and the next launch starts with it. A run that does not promote keeps the bounded one.
    /// MakepadOS builds without a bound and never promotes.
    #[cfg(not(feature = "makepados"))]
    #[test]
    fn a_sampled_hot_function_is_built_in_full_for_this_run_and_the_next() {
        isolated_test!(a_sampled_hot_function_is_built_in_full_for_this_run_and_the_next);
        use relax_pool_wire::TierRank;
        crate::borrowck::lazy::disable_gandalf();
        jit::stop_queue_workers(std::time::Duration::from_secs(1));
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(always)] fn mix(x: u64, k: u64) -> u64 { x * k ^ x >> 7 }
            pub fn step(x: u64) -> u64 { let y = mix(x, 3); let z = y * 5 ^ y >> 9; let w = z * 7 ^ z >> 11; let v = w * 9 ^ w >> 13; let t = v * 11 ^ v >> 15; t * 13 ^ t >> 17 }
            #[inline(never)] pub fn hot(x: u64) -> u64 { step(x) ^ step(x + 1) }
            #[cold] pub fn slow() -> u64 { 20 }
            pub extern "C" fn main() -> u64 { hot(5) + slow() }
        "#).unwrap();
        let (cold, image) = precompile_for_edit(&checkout, true);
        cold.session.as_ref().unwrap().publish_desktop(image).unwrap();
        let options = cold.unit.session.options.clone();
        let session = Arc::new(crate::Session { options, ..Default::default() });
        let find = || desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let named = |u: &Unit, name: &str| {
            let bridge = u.hydrate.clone();
            let bridge = bridge.pool_bridge().unwrap();
            (0..bridge.slot_count() as u32).find(|&id| bridge.slot_binding(id).unwrap().name.ends_with(name)).unwrap()
        };
        let boot = find();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        let want = warm.call(warm.main);
        let id = named(&warm.unit, "::hot");
        assert_eq!(warm.unit.pool_verdict(id).unwrap().rank, TierRank::O3Baseline);
        assert!(named(&warm.unit, "::step") != id, "the bounded build calls step");
        let gate = warm.unit.hydrate.clone();
        let up = &mut *warm.unit as *mut Unit;
        // SAFETY: this test pins the unit until the run ends.
        unsafe { jit::set_runtime_unit(up); }
        let sampled = |pc: u64| std::thread::scope(|s| s.spawn(move || jit::promote_at(pc)).join().unwrap());
        let before = warm.unit.fns[id as usize].code;
        sampled(before);
        assert_eq!(warm.unit.fns[id as usize].code, before, "the front is not there yet");
        assert!(gate.first_demand().is_some(), "the hot function asks for it");
        // SAFETY: as above.
        let live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
        sampled(before);
        assert_ne!(warm.unit.fns[id as usize].code, before);
        assert_eq!(warm.unit.pool_verdict(id).unwrap().rank, TierRank::O3Full);
        assert_eq!(warm.unit.pool_verdict(warm.main).unwrap().rank, TierRank::O3Baseline, "nothing else is promoted");
        assert_eq!(warm.call(warm.main), want, "main calls the new build through the entry");
        let delta = call(Class::Program, || {
            warm.unit.flush_cache_records();
            live.finish_desktop(&warm.unit).unwrap()
        });
        assert_eq!(live.publish_desktop(delta).unwrap(), 1, "one function's build is stored");
        assert_eq!(find().is_complete_o3().unwrap(), Some(4), "the next launch needs no precompile: slow stays cold on purpose");
        // SAFETY: the sampling thread is joined.
        unsafe { jit::clear_runtime_unit_for_test(up); }
        warm.end();
        let out = find().launch(&session).unwrap();
        let mut again = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(again.call(again.main), want);
        let id = named(&again.unit, "::hot");
        assert_eq!(again.unit.pool_verdict(id).unwrap().rank, TierRank::O3Full);
    }

    #[test]
    fn complete_o3_skip_requires_cold_proofs_and_accepts_foreign_jumps() {
        isolated_test!(complete_o3_skip_requires_cold_proofs_and_accepts_foreign_jumps);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        // The test launcher takes notify as a callback, forcing a foreign slot.
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            extern "C" { #[link_name = "strlen"] fn notify(s: *const u8) -> usize; }
            #[inline(never)] pub extern "C" fn leaf() -> u64 { 42 }
            pub extern "C" fn main() -> u64 { leaf() }
        "#).unwrap();
        for partial in [true, false] {
            let (cold, mut image) = precompile_for_edit(&checkout, false);
            assert_eq!(image.functions.len(), 3);
            assert_eq!(image.recipe.cold.len(), 1);
            if partial {
                // Preserve the leaf binding and its caller but omit its body,
                // as in a live image that hasn't called the leaf yet.
                let family = image.bindings[image.recipe.cold[0] as usize].fn_code_key;
                image.functions.retain(|f| f.family != family);
                assert_eq!(image.functions.len(), 2);
            }
            cold.session.as_ref().unwrap().publish_desktop(image).unwrap();
            let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &cold.unit.session, false, None)
                .unwrap().unwrap();
            assert_eq!(boot.is_complete_o3().unwrap(), (!partial).then_some(3));
            let session = &cold.unit.session;
            let mut other = session.options.clone();
            other.live = !other.live;
            let other = Arc::new(crate::Session { options: other, runtime: session.runtime.clone() });
            let app = "pool_desktop_run";
            assert!(!crate::run::o3_pool_preflight(&other, checkout.path(), app, &[]));
            assert_eq!(crate::run::o3_pool_preflight(session, checkout.path(), app, &[]), !partial);
            assert!(!crate::run::o3_pool_preflight(&other, checkout.path(), app, &[]));
            drop(crate::run::boot_candidate(session, checkout.path(), app, &[]).unwrap());
            cold.end();
        }
    }

    /// `pinned`: the sources were snapshotted before the save, as a run does
    /// once it has presented. Otherwise the save comes first.
    fn desktop_first_edit(pinned: bool, leaf: EditLeaf) {
        use crate::reload::{self, watch_events::PoolWatch};
        use crate::cache::pool_cert::Coverage;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        let path = checkout.0.join("main.rs");
        let resume = matches!(leaf, EditLeaf::Resume | EditLeaf::Restart);
        let native_leaf = resume || matches!(leaf, EditLeaf::Native);
        let slotless = matches!(leaf, EditLeaf::Slotless);
        let precompile = matches!(leaf, EditLeaf::Inlined { .. }) || slotless;
        let (defs, main) = match leaf {
            EditLeaf::Native | EditLeaf::Resume | EditLeaf::Restart => (r#"#[inline(never)] pub extern "C" fn leaf() -> u64 { 42 }"#, "leaf()"),
            EditLeaf::Rust => ("#[inline(never)] pub fn leaf() -> u64 { 42 }", "leaf()"),
            // Passing the fallback keeps a callable slot without executing it.
            // In either case a stale copy in one caller gives 42 & 73.
            EditLeaf::Inlined { .. } => ("#[inline(always)] pub fn leaf() -> u64 { 42 }
                #[inline(never)] pub fn demand(n: u64, fallback: fn() -> u64) -> u64 {
                    if n == 0 { fallback() } else { n & leaf() }
                }", "let _ = notify(); demand(leaf(), leaf)"),
            EditLeaf::Slotless => ("#[inline(always)] pub fn leaf() -> u64 { 42 }
                #[inline(never)] pub fn demand(n: u64) -> u64 { n & leaf() }", "demand(leaf())"),
        };
        let src = format!(r#"#![no_std]
            {defs}
            pub extern "C" fn notify() -> u64 {{ 17 }}
            pub extern "C" fn main() -> u64 {{ {main} }}
        "#);
        std::fs::write(&path, &src).unwrap();
        let (cold, image) = if precompile {
            precompile_for_edit(&checkout, !matches!(leaf, EditLeaf::Inlined { streamed: false }))
        } else {
            let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
            assert_eq!(cold.call(cold.main), 42);
            let notify = call(Class::Program, || {
                let d = (0..cold.unit.prog.defs.len() as u32).map(DefId).find(|&d| cold.unit.prog.name(d) == "notify").unwrap();
                cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
            });
            assert_eq!(cold.call(notify), 17);
            let image = call(Class::Program, || {
                cold.unit.flush_cache_records();
                jit::ORDER_PRESENT_LEN.store(0, Ordering::Release);
                cold.session.as_ref().unwrap().finish_desktop(&cold.unit).unwrap()
            });
            (cold, image)
        };
        let session = cold.unit.session.clone();
        let recorder = cold.session.clone().unwrap();
        let paths: HashSet<_> = image.bindings.iter().map(|b| relax_pool_wire::index::Identity::decode(&b.identity).unwrap())
            .filter(|row| row.tag == jit::pool_link::dictionary::DEF).map(|row| row.namespace).collect();
        let anchors = Anchors::current(&crate::std_dir());
        let prog = &cold.unit.prog;
        let crates = crate_logical_ids(prog, &anchors).unwrap();
        for (name, exported) in [("main", true), ("notify", true), ("leaf", native_leaf)] {
            let d = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == name).unwrap();
            let key = crate::cache::pool_identity::DefPathId::of(prog, crates[prog.def(d).krate as usize], d, &anchors).unwrap();
            assert_eq!(paths.contains(&key.digest()), exported, "{name}");
        }
        assert_eq!(recorder.publish_desktop(image).unwrap(), if precompile && !slotless { 4 } else { 3 });
        let obs = jit::jit_obs();
        obs.reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        // The launch reads no source for a later edit.
        assert_eq!(boot.pinned_sources(), 0);
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        let gate = warm.unit.hydrate.clone();
        let bridge = gate.pool_bridge().unwrap();
        let entry = warm.unit.entry(warm.main);
        let callback = out.callbacks[0];
        let untouched = warm.unit.fns[callback as usize].code;
        if precompile { assert_eq!(bridge.bodies().count(), 2); }
        assert_eq!(warm.call(warm.main), 42);
        assert_eq!(warm.call(callback), 17);
        assert_eq!(obs.snapshot().boot_path, Some(jit::BootPath::PoolV2));
        assert_eq!(obs.snapshot().counters.frontend_starts, 0);
        assert_eq!(bridge.bodies().count(), 3);
        assert!(bridge.ready_arena().is_none());
        for (_, hit) in bridge.bodies() {
            let proof = &hit.object.proof;
            assert_eq!(proof.coverage(), Coverage::Exact, "{proof:?}");
            assert!(!proof.reads().iter().any(|r| matches!(r.kind, ReadKind::CoarseFile | ReadKind::CoarseInterface)));
        }
        let copied = if precompile {
            let counters = obs.snapshot().counters;
            assert_eq!((counters.tier_promotions, counters.fns_compiled,
                counters.frontend_requests, counters.genuine_misses), (0, 0, 0, 0));
            for (id, hit) in bridge.bodies() { assert_eq!(jit::slot_word(&warm.unit, id), hit.code); }
            let main = &bridge.installed(warm.main).unwrap().object;
            let (demand, _) = bridge.bodies().find(|&(id, _)| id != warm.main && id != callback).unwrap();
            assert!(main.references.contains(&demand));
            let sym = main.proof.reads().iter().filter(|r| r.kind == ReadKind::InlineCopy)
                .find_map(|r| r.proof_input()).expect("main must have inlined leaf");
            let leaf = bridge.slot(sym);
            assert_eq!(leaf.is_none(), slotless);
            if slotless { assert_eq!(bridge.slot_count(), 3); }
            if let Some(leaf) = leaf { assert!(bridge.installed(leaf).is_none(), "neither caller should execute leaf"); }
            let callers = [warm.main, demand];
            let code = warm.unit.code.read().unwrap();
            for id in callers {
                let hit = bridge.installed(id).unwrap();
                assert_eq!(hit.object.verdict().rank, relax_pool_wire::TierRank::O3Baseline);
                assert_no_guarded_targets(hit);
                if let Some(leaf) = leaf {
                    assert!(hit.object.links.inlined.contains(&leaf));
                    assert!(code.inlined_at(hit.code).unwrap().contains(&jit::Callee::from_slot(leaf)));
                } else {
                    assert!(hit.object.links.inlined.is_empty());
                }
                assert!(hit.object.proof.reads().iter().any(|r| r.kind == ReadKind::InlineCopy
                    && r.subject == Subject::InlineOnly(sym) && r.context == crate::cache::pool_cert::inline_context()
                    && matches!(r.fact, Fact::Digest(_))), "{:?}", hit.object.proof);
            }
            Some((leaf, callers))
        } else { None };
        if pinned {
            boot.pin_sources(Some(std::path::Path::new("elsewhere")));
            assert_eq!(boot.pinned_sources(), 0);
            for under in [std::path::Path::new(&path).parent(), None] {
                boot.pin_sources(under);
                assert_eq!(boot.pinned_sources(), 1);
            }
        }
        let boot = Arc::new(boot);
        let up = &mut *warm.unit as *mut Unit;
        let writer = Arc::new(std::sync::Mutex::new(None));
        if resume {
            let (worker, sink, sess, boot) = (Arc::downgrade(&gate), writer.clone(), session.clone(), boot.clone());
            let addr = up as usize;
            gate.on_restore(Arc::new(move || {
                let gate = worker.upgrade().unwrap();
                // SAFETY: this test owns the pinned unit through both synchronous callbacks.
                let restored = unsafe { boot.hydrate(&sess, addr as *mut Unit, &gate) };
                assert!(sink.lock().unwrap().replace(restored).is_none());
            }));
            gate.request(jit::HydrateDemand::Slot(warm.main));
            let live = writer.lock().unwrap().take().unwrap().unwrap();
            if matches!(leaf, EditLeaf::Restart) {
                gate.request_edit(vec![(path.display().to_string(), Arc::from(src.as_bytes()))]);
                reload::offer_restart("source edit requires restart");
            }
            crate::run::test_retire_pool(&mut warm.unit, live);
            assert_eq!(warm.call(warm.main), 42);
        }
        // A save can overwrite the original inode without changing its size.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&file, b"73", src.find("42").unwrap() as u64).unwrap();
        drop(file);
        if !pinned {
            // The saved text is not the generation's: no snapshot is taken of it.
            boot.pin_sources(None);
            assert_eq!(boot.pinned_sources(), 0);
        }
        let dirty: Vec<_> = (0..boot.files.len()).filter(|&i| !boot.files[i].current()).collect();
        assert_eq!(dirty.len(), 1);
        if matches!(leaf, EditLeaf::Restart) {
            assert!(!PoolWatch::request_sources(&gate, &boot.files, &dirty).unwrap());
            assert_eq!(gate.state(), jit::HydrateState::Deferred);
            assert!(gate.edits().is_empty() && !gate.is_urgent());
            assert_eq!(obs.snapshot().counters.frontend_starts, 1);
            return;
        }
        let hydrated = if resume {
            assert!(PoolWatch::request_sources(&gate, &boot.files, &dirty).unwrap());
            writer.lock().unwrap().take().unwrap()
        } else {
            gate.request_edit(PoolWatch::source_edits(&boot.files, &dirty).unwrap());
            // SAFETY: the test pins the running unit through this synchronous restore.
            unsafe { boot.hydrate(&session, up, &gate) }
        };
        let apply = |warm: &mut Run| {
            let (path, bytes) = &gate.edits()[0];
            let file = warm.unit.prog.file_paths.iter().position(|p| p == path).unwrap() as u32;
            let edit = reload::Edit { file, path: path.clone(), src: bytes.to_vec() };
            // SAFETY: the live transaction owns this runtime until it returns.
            unsafe {
                jit::set_runtime_unit(up);
                let patch = reload::apply_update(up, vec![edit]);
                jit::clear_runtime_unit_for_test(up);
                patch
            }
        };
        if !pinned {
            // Without the text the generation was built from, the edit is never
            // compiled as if it were that text: the run keeps its code and restarts.
            let refused = match &hydrated {
                Err(e) => e.clone(),
                Ok(_) => {
                    let patch = apply(&mut warm);
                    assert_ne!(patch.rung, reload::Rung::Patch, "{:?}", patch.lines);
                    format!("{:?} {:?} {:?}", patch.rung, patch.lines, reload::restart_pending())
                }
            };
            assert!(refused.contains("restart"), "{refused}");
            assert_eq!(warm.unit.entry(warm.main), entry);
            assert_eq!(warm.call(warm.main), 42);
            assert_eq!(warm.call(callback), 17);
            return;
        }
        let _live = hydrated.unwrap();
        assert!(bridge.ready_arena().is_some());
        if let Some((Some(leaf), callers)) = copied {
            let hosts = warm.unit.copies_of(leaf);
            for id in callers { assert!(hosts.contains(&id), "missing reverse link from {leaf} to {id}"); }
        }
        let patch = apply(&mut warm);
        assert_eq!(patch.rung, reload::Rung::Patch, "{:?}", patch.lines);
        assert!(reload::restart_pending().is_empty());
        assert_eq!(warm.unit.entry(warm.main), entry);
        assert_eq!(warm.call(warm.main), 73);
        if let Some((leaf, callers)) = copied {
            if let Some(leaf) = leaf { assert!(warm.unit.fns[leaf as usize].is_patched(std::sync::atomic::Ordering::Acquire)); }
            for id in callers { assert_ne!(warm.unit.fns[id as usize].code, bridge.installed(id).unwrap().code); }
        }
        assert_eq!(warm.unit.fns[callback as usize].code, untouched);
        assert_eq!(warm.call(callback), 17);
        assert_eq!(boot.current.read().unwrap().sequence, boot.source.sequence + 1);
        let c = obs.snapshot().counters;
        let restores = if resume { 2 } else { 1 };
        assert_eq!((c.frontend_starts, c.frontend_completions, c.genuine_misses), (restores, restores, 0));
        eprint!("{}", obs.snapshot().format("production-first-edit"));
    }

    #[test]
    fn desktop_pool_refuses_damaged_slot_name_directory_and_root_proof() {
        isolated_test!(desktop_pool_refuses_damaged_slot_name_directory_and_root_proof);
        use relax_pool_wire::{index::Section, page::PageTables, PoolFileKind};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub extern \"C\" fn main() -> u64 { 42 }").unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let session = cold.unit.session.clone();
        let live = cold.session.clone().unwrap();
        assert_eq!(cold.call(cold.main), 42);
        let guard = cold.snapshot().unwrap();
        let image = call(Class::Program, || live.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(live.publish_desktop(image).unwrap(), 1);
        drop((guard, cold, live));
        let candidate = || desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let page = {
            let boot = candidate();
            boot.lease.desktop_pages(boot.seal.key.app_id_digest).unwrap().into_iter()
                .find(|p| p.key == boot.seal.key).unwrap()
        };
        let pool = DesktopPool::at(&crate::dirs::cache_dir(), &checkout.0, Mode::On).unwrap().unwrap();
        let path = pool.layout().file(PoolFile { kind: PoolFileKind::Index, id: page.file });
        let mut bytes = std::fs::read(&path).unwrap();
        let tables = PageTables::open(&bytes, &page, &super::super::pool_pack::WireSha).unwrap();
        let bindings = tables.row(Section::FastBindings).unwrap();
        // One executable slot, so the final byte belongs to the compulsory proof.
        let cold_offset = tables.row(Section::FastColdIndex).unwrap().offset;
        for at in [cold_offset, tables.row(Section::FastNames).unwrap().offset,
            tables.row(Section::FastStartupFns).unwrap().offset, bindings.offset,
            bindings.offset + relax_pool_wire::fast::FastBindings::index_len(1).unwrap() as u64 + 16, bindings.stored_end().unwrap() - 1] {
            bytes[at as usize] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            if at == cold_offset { assert!(candidate().is_complete_o3().is_err()); }
            assert!(candidate().launch(&session).is_err(), "damaged byte at {at}");
            bytes[at as usize] ^= 1;
        }
        std::fs::write(&path, &bytes).unwrap();
        let out = candidate().launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 42);
    }

    #[test]
    fn desktop_pool_preflight_candidate_is_reused_and_rechecked() {
        isolated_test!(desktop_pool_preflight_candidate_is_reused_and_rechecked);
        use crate::reload::watch_events::PoolWatch;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        let path = checkout.0.join("main.rs");
        let src = "#![no_std]\n#[inline(never)] pub extern \"C\" fn leaf() -> u64 { 42 }\npub extern \"C\" fn main() -> u64 { leaf() }\n";
        std::fs::write(&path, src).unwrap();
        let app = "pool_desktop_run";
        let folder = checkout.path().to_string();
        let script = crate::codedb::ScriptDelta { env: vec![("CARGO_MANIFEST_DIR".into(), Some(folder.clone()))], ..Default::default() };
        let facts = crate::codedb::GraphFacts { scripts: [(0, script)].into(), ..Default::default() };
        let mut cold = launch_with(&checkout, Mode::On, Some(facts), 0);
        let session = cold.unit.session.clone();
        let recorder = cold.session.clone().unwrap();
        assert_eq!(cold.call(cold.main), 42);
        let image = call(Class::Program, || {
            cold.unit.flush_cache_records();
            jit::ORDER_PRESENT_LEN.store(0, Ordering::Release);
            recorder.finish_desktop(&cold.unit).unwrap()
        });
        recorder.publish_desktop(image).unwrap();
        drop(cold);
        // --ahead changes the scheduling of optimized code, not the seal.
        let mut runtime = session.runtime.clone();
        runtime.ahead = crate::options::AheadLevel::AotMax;
        let ahead = Arc::new(crate::Session { options: session.options.clone(), runtime });
        let preflight = || crate::run::pool_preflight(&session, checkout.path(), app, &[]);
        let launch = |flags: &[String]| crate::run::boot_candidate(&ahead, checkout.path(), app, flags).unwrap();
        let obs = jit::jit_obs();
        obs.reset();
        // The runner's preflight and the host decision probe once between them.
        // Its caller compiles, and the handoff still leaves the compiler's arena alone.
        let arena = || {
            let zone = crate::zone_alloc::memory_snapshot().compiler;
            (zone.committed_bytes, zone.live_bytes)
        };
        let dormant = arena();
        let found = {
            let _compiler = crate::zone_alloc::compiler();
            preflight()
        };
        assert_eq!(arena(), dormant);
        assert_eq!(found, Some((folder.clone(), false)));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(preflight(), Some((folder.clone(), false)), "the found candidate answers, with no second probe");
        std::fs::write(&path, src).unwrap();
        // The launch takes that candidate: same pin, and the probe's time is its own.
        let boot = {
            let _compiler = crate::zone_alloc::compiler();
            launch(&[])
        }.expect("the preflight's candidate");
        assert_eq!(arena(), dormant);
        assert!(boot.probe_ms > 0.0);
        assert!(obs.snapshot().timing_ms(jit::ObsTiming::Probe) >= boot.probe_ms);
        eprint!("{}", obs.snapshot().format("candidate-handoff"));
        assert_eq!(boot.pinned_sources(), 0);
        let stamps = || boot.files.iter().map(|f| (f.path.clone(), f.stamp)).collect::<Vec<_>>();
        assert!(boot.files.iter().any(|f| f.role == crate::codedb::probe::FileRole::Source && f.stamp.is_some()));
        let watch = PoolWatch::arm_with_stamps(stamps()).unwrap();
        boot.recheck().expect("nothing changed since the probe");
        let previous = crate::dirs::set_target_anchors_override(Some(Anchors::of(&[("ws", "/other")], "/std")));
        assert_eq!(boot.recheck(), Err(crate::codedb::Error::Stale), "preflight paths belong to their original checkout");
        crate::dirs::set_target_anchors_override(previous);
        boot.recheck().expect("the original checkout still matches");
        drop(watch);
        // A save between the probe and the armed watch ends the candidate.
        assert_eq!(preflight(), Some((folder.clone(), false)));
        std::fs::write(&path, src.replace("42", "43")).unwrap();
        let stale = launch(&[]).expect("the preflight's candidate");
        let watch = PoolWatch::arm_with_stamps(stale.files.iter().map(|f| (f.path.clone(), f.stamp)).collect()).unwrap();
        assert!(matches!(stale.recheck(), Err(crate::codedb::Error::Stale)));
        drop((watch, stale));
        assert_eq!(preflight(), None);
        assert!(launch(&[]).is_none());
        std::fs::write(&path, src).unwrap();
        // Another launch's words: the held candidate is not taken for them.
        assert_eq!(preflight(), Some((folder, false)));
        assert!(launch(&["--all-features".into()]).is_none());
        assert!(launch(&[]).is_some(), "the launch probes for itself");
    }

    #[test]
    fn codedb_miss_persists_the_new_leaf() {
        isolated_test!(codedb_miss_persists_the_new_leaf);
        desktop_miss_rehit(MissCase::Live);
    }

    #[test]
    fn codedb_miss_rejects_stale_takes_and_relaunches_pgo() {
        isolated_test!(codedb_miss_rejects_stale_takes_and_relaunches_pgo);
        desktop_miss_rehit(MissCase::Promote);
    }

    #[test]
    fn codedb_miss_repairs_a_precompiled_leaf_in_its_original_family() {
        isolated_test!(codedb_miss_repairs_a_precompiled_leaf_in_its_original_family);
        desktop_miss_rehit(MissCase::Precompiled);
    }

    #[test]
    fn codedb_miss_uses_the_pinned_revision_during_a_save() {
        isolated_test!(codedb_miss_uses_the_pinned_revision_during_a_save);
        desktop_miss_rehit(MissCase::Save);
    }

    #[test]
    fn cancelled_hydration_drains_thread_exit_destructors() {
        #[cfg(any(target_vendor = "apple", all(target_os = "linux", target_arch = "x86_64")))]
        if !crate::test_child::run_alone_within(module_path!(), "cancelled_hydration_drains_thread_exit_destructors", 10) { return; }
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_arch = "x86_64"))))]
        isolated_test!(cancelled_hydration_drains_thread_exit_destructors);
        desktop_miss_rehit(MissCase::Cancel);
    }

    #[test]
    fn desktop_pool_dehydrates_twice_and_persists_both_misses() {
        isolated_test!(desktop_pool_dehydrates_twice_and_persists_both_misses);
        desktop_miss_rehit(MissCase::Cycle);
    }

    enum MissCase { Live, Promote, Precompiled, Save, Cancel, Cycle }

    fn desktop_miss_rehit(case: MissCase) {
        use relax_pool_wire::TierRank;
        let promote = matches!(case, MissCase::Promote);
        let precompiled = matches!(case, MissCase::Precompiled);
        let initial_rank = if precompiled { TierRank::O3Baseline } else { TierRank::O1 };
        crate::borrowck::lazy::disable_gandalf();
        jit::stop_queue_workers(std::time::Duration::from_secs(1));
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        // Each function reads a thread-local of its own: the leaf built after the miss names the
        // storage the image placed as the image does, beside main's and the other leaf's.
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #![feature(thread_local)]
            static mut MASK: u64 = 0;
            #[thread_local] static mut OWN: u64 = 0;
            #[thread_local] static mut FIRST: u64 = 42;
            #[thread_local] static mut SECOND: u64 = 17;
            #[inline(never)] pub extern "C" fn first() -> u64 { unsafe { FIRST ^ MASK } }
            #[inline(never)] pub extern "C" fn second() -> u64 { unsafe { SECOND ^ MASK } }
            pub extern "C" fn main() -> u64 { first() ^ second() ^ unsafe { OWN } }
        "#).unwrap();
        let (cold, mut image) = if precompiled {
            precompile_for_edit(&checkout, false)
        } else {
            let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
            assert_eq!(cold.call(cold.main), 42 ^ 17);
            let image = call(Class::Program, || {
                cold.unit.flush_cache_records();
                jit::ORDER_PRESENT_LEN.store(0, Ordering::Release);
                cold.session.as_ref().unwrap().finish_desktop(&cold.unit).unwrap()
            });
            (cold, image)
        };
        let session = cold.unit.session.clone();
        let recorder = cold.session.clone().unwrap();
        // Keep both identities and the call edges. Only one leaf has an executable.
        assert_eq!(image.recipe.cold.len(), 2);
        let mut leaves = image.recipe.cold.iter().map(|&n| {
            let key = image.bindings[n as usize].fn_code_key;
            image.functions.iter().find(|f| f.family == key).unwrap().sym
        });
        let (missing, linked) = (leaves.next().unwrap(), leaves.next().unwrap());
        let cycle = matches!(case, MissCase::Cycle);
        image.functions.retain(|f| f.sym != missing && !(cycle && f.sym == linked));
        assert_eq!(recorder.publish_desktop(image).unwrap(), if cycle { 1 } else { 2 });
        // G-ALLOWLIST: each phase leaves only PoolV2 and CodeDB files and counts no legacy store use.
        recorder.publisher.finish_slabs();
        let allowlisted = |phase: &str| {
            let outside = persisted_outside_allowlist(&checkout.0, &["Cargo.toml", "main.rs"]);
            assert!(outside.is_empty(), "{phase}: persisted outside PoolV2 and CodeDB: {outside:?}");
            let c = jit::jit_obs().snapshot().counters;
            assert_eq!((c.legacy_reads, c.legacy_mappings, c.legacy_writes), (0, 0, 0), "{phase}");
        };
        allowlisted("cold");
        // Unit teardown stops preemptible frontend work process-wide. The
        // producer owns no runtime pointer after call() but must outlive PGO.
        let _producer = cold;
        let find = || desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None)
            .unwrap().expect("sealed CodeDB and matching executable generation");
        let obs = jit::jit_obs();
        obs.reset();
        let boot = find();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        allowlisted("warm");
        let gate = warm.unit.hydrate.clone();
        let bridge = gate.pool_bridge().unwrap();
        let miss = bridge.slot(missing).unwrap();
        let hit = bridge.slot(linked).unwrap();
        assert!(bridge.installed(miss).is_none() && bridge.installed(hit).is_none());
        let up = &mut *warm.unit as *mut Unit;
        if cycle {
            let addr = up as usize;
            let (worker, sess) = (Arc::downgrade(&gate), session.clone());
            let writer = Arc::new(std::sync::Mutex::new(None));
            let sink = writer.clone();
            gate.on_restore(Arc::new(move || {
                let gate = worker.upgrade().unwrap();
                // SAFETY: this test pins the boxed unit through both synchronous restores.
                let live = unsafe { boot.hydrate(&sess, addr as *mut Unit, &gate) }.unwrap();
                assert!(sink.lock().unwrap().replace(live).is_none());
            }));
            let start = crate::zone_alloc::memory_snapshot();
            let mut answer = 0;
            for (n, id) in [miss, hit].into_iter().enumerate() {
                let value = warm.call(id);
                answer ^= value;
                assert_eq!(gate.first_demand(), Some(jit::HydrateDemand::Slot(id)));
                let code = warm.unit.fns[id as usize].code;
                let live = writer.lock().unwrap().take().unwrap();
                let before = crate::zone_alloc::memory_snapshot();
                crate::run::test_retire_pool(&mut warm.unit, live);
                let after = crate::zone_alloc::memory_snapshot();
                if before.compiler.live_bytes != 0 {
                    assert!(after.compiler.live_bytes * 2 < before.compiler.live_bytes, "{before:?} -> {after:?}");
                    assert!(after.compiler.committed_bytes < before.compiler.committed_bytes);
                }
                // No retained selection bytes, even while the front is live.
                assert!(before.burst.live_bytes <= start.burst.live_bytes, "{start:?} -> {before:?}");
                assert!(after.burst.live_bytes <= start.burst.live_bytes, "{start:?} -> {after:?}");
                if before.burst.chunks_idle > 0 {
                    assert!(after.burst.committed_bytes < before.burst.committed_bytes);
                }
                assert_eq!(warm.unit.fns[id as usize].code, code);
                assert_eq!(warm.call(id), value);
                assert_eq!(gate.state(), jit::HydrateState::Deferred);
                assert_eq!(obs.snapshot().counters.frontend_completions, n as u64 + 1);
            }
            assert_eq!(answer, 42 ^ 17);
            assert_eq!(warm.call(warm.main), answer);
            assert_eq!(gate.state(), jit::HydrateState::Deferred);
            let out = find().launch(&session).unwrap();
            let mut again = Run { unit: out.unit, main: out.main, session: None };
            let next = Arc::downgrade(&again.unit.hydrate);
            again.unit.hydrate.set_on_urgent(Box::new(move || next.upgrade().unwrap().mark_failed("miss after flush".into())));
            assert_eq!(again.call(again.main), answer);
            assert_eq!(again.unit.hydrate.state(), jit::HydrateState::Deferred);
            allowlisted("two idle flushes");
            return;
        }
        if matches!(case, MissCase::Cancel) {
            use crate::domain_threads::{key_create, key_set};
            use std::ffi::c_void;
            static STEPS: AtomicUsize = AtomicUsize::new(0);
            extern "C" fn drain(_: *mut c_void) { STEPS.fetch_add(2, Ordering::SeqCst); }
            extern "C" fn demand(entry: *mut c_void) {
                STEPS.fetch_add(1, Ordering::SeqCst);
                // SAFETY: the test passes a pinned extern "C" leaf's entry.
                unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> u64>(entry)(); }
                STEPS.fetch_add(4, Ordering::SeqCst);
            }
            gate.mark_failed("pool hydration cancelled".into());
            let (base, entry) = (warm.unit.syms.dom0(), warm.unit.entry(miss));
            // SAFETY: the test owns this unit until the worker and its TLS destructors exit.
            unsafe { jit::set_runtime_unit(up); }
            std::thread::spawn(move || {
                crate::domain::enter(base);
                for dtor in [drain as *const (), demand as *const ()] {
                    key_set(key_create(dtor as usize, 0), entry as *const c_void);
                }
            }).join().unwrap();
            unsafe { jit::clear_runtime_unit_for_test(up); }
            assert_eq!(STEPS.load(Ordering::SeqCst), 3);
            return;
        }
        let save = matches!(case, MissCase::Save);
        let path = checkout.0.join("main.rs");
        if save { boot.pin_sources(None); }
        let addr = up as usize;
        let writer = Arc::new(std::sync::OnceLock::new());
        let (worker, sink, sess) = (Arc::downgrade(&gate), writer.clone(), session.clone());
        gate.set_on_urgent(Box::new(move || {
            let gate = worker.upgrade().unwrap();
            if save {
                gate.set_progress(1, "Opening CodeDB");
                std::fs::write(&path, "#![no_std]\npub fn main() {}").unwrap();
            }
            // SAFETY: this test runs the restore synchronously on the demanding
            // thread. The boxed Unit stays pinned throughout the lazy call.
            match unsafe { boot.hydrate(&sess, addr as *mut Unit, &gate) } {
                Ok(live) => assert!(sink.set(live).is_ok()),
                Err(e) => gate.mark_failed(e),
            }
        }));
        // SAFETY: this is a reserved lazy slot in the live test Unit.
        unsafe { jit::compile_slot(up, miss); }
        assert!(gate.is_ready(), "{:?}", gate.failure_message());
        assert_eq!(gate.first_demand(), Some(jit::HydrateDemand::Slot(miss)));
        let value = warm.call(miss);
        let demand = obs.snapshot();
        eprint!("{}", demand.format("codedb-miss"));
        let c = demand.counters;
        assert_eq!((c.frontend_starts, c.frontend_completions, c.genuine_misses), (1, 1, 1));
        assert_eq!(c.fns_compiled, 1);
        assert!(c.crates_deserialized <= 15 && c.files_parsed <= 4 && c.keys_decoded <= 64 && c.slots_bound <= 64);
        assert!(c.codedb_phys_bytes <= 6 << 20);
        assert_eq!((c.legacy_reads, c.legacy_mappings, c.legacy_writes), (0, 0, 0));
        allowlisted("demand");
        // SAFETY: this test owns the pinned Unit through both calls.
        let calls = || unsafe { jit::pool_call_count(up) };
        let before_hit = calls();
        let other = warm.call(hit);
        assert_eq!(calls(), before_hit, "an existing mapped body needs no new receipt");
        assert!(matches!((value, other), (42, 17) | (17, 42)));
        let after = obs.snapshot().counters;
        assert_eq!(after.direct_installs, c.direct_installs + 1);
        assert_eq!((after.fns_compiled, after.keys_decoded, after.codedb_phys_bytes),
            (c.fns_compiled, c.keys_decoded, c.codedb_phys_bytes));
        assert_eq!(warm.unit.pool_verdict(hit).unwrap().rank, initial_rank);
        if save {
            assert!(crate::reload::restart_pending().iter().any(|why| why.contains("changed during CodeDB restore")));
            assert_eq!(warm.call(warm.main), 42 ^ 17);
            assert!(gate.failure_message().is_none());
            return;
        }
        let live = writer.get().unwrap();
        if promote {
            call(Class::Program, || warm.unit.flush_cache_records());
            let version = warm.unit.fns[hit as usize].version;
            let builds = live.builds.load(Ordering::Acquire);
            jit::TAKE_MEETS_PATCH.store(hit, Ordering::Relaxed);
            // SAFETY: the test hook advances the epoch of this live Unit after codegen.
            assert!(!unsafe { jit::compile_tier1(up, hit) });
            jit::TAKE_MEETS_PATCH.store(u32::MAX, Ordering::Relaxed);
            call(Class::Program, || warm.unit.flush_cache_records());
            assert_eq!(live.builds.load(Ordering::Acquire), builds, "a stale take reached the write sink");
            assert_eq!(warm.unit.fns[hit as usize].version, version);
            assert_eq!(obs.snapshot().counters.tier_promotions, 0);
            assert_eq!(warm.call(hit), other);
            let refused = call(Class::Program, || warm.unit.cache.as_ref().unwrap().stats.unencodable);
            // SAFETY: the Unit stays pinned with no background workers in this isolated test.
            assert!(unsafe { jit::compile_tier1(up, hit) });
            assert_eq!(warm.unit.pool_verdict(hit).unwrap().rank, TierRank::O3Baseline);
            assert_eq!(warm.call(warm.main), 42 ^ 17);
            assert_eq!(obs.snapshot().counters.tier_promotions, 1);
            call(Class::Program, || {
                warm.unit.flush_cache_records();
                assert_eq!(warm.unit.cache.as_ref().unwrap().stats.unencodable, refused);
            });
            assert_eq!(live.builds.load(Ordering::Acquire), builds + 1);
        }
        let mut upgrade = call(Class::Program, || {
            warm.unit.flush_cache_records();
            live.finish_desktop(&warm.unit).unwrap()
        });
        let captured = upgrade.functions.iter().map(|f| (f.sym, f.family, f.record().unwrap().verdict.rank)).collect::<Vec<_>>();
        assert!(captured.contains(&(missing, bridge.binding(missing).unwrap().family, TierRank::O1)));
        let global = find().precompile_global(bridge.mapped_dictionary()).unwrap();
        assert_eq!(global.is_some(), precompiled);
        assert_eq!(upgrade.checked.global, global);
        if precompiled { live.publisher.check_precompile_upgrade(live.request(), &mut upgrade); }
        if promote {
            assert!(captured.contains(&(linked, bridge.binding(linked).unwrap().family, TierRank::O3Baseline)));
            let body = upgrade.functions.iter().find(|f| f.sym == linked).unwrap();
            let mut record = body.record().unwrap();
            assert_eq!(record.verdict.profile_gen, 0);
            assert!(body.certificate().unwrap().matches_profile(&record));
            record.verdict.profile_present = true;
            record.verdict.profile_gen += 1;
            assert!(!body.certificate().unwrap().matches_profile(&record));
            let mut stale = AppFactEnv::new(&upgrade.recipe.seal, upgrade.abi).unwrap();
            stale.environment.0[0] ^= 1;
            assert!(!body.certificate().unwrap().validate(&linked, &stale).is_hit());
        }
        assert_eq!(live.publish_desktop(upgrade).unwrap(), if promote { 2 } else { 1 });
        assert!(matches!(jit::settle_rebuild::run(up, false), jit::settle_rebuild::Outcome::Done));
        obs.record_memory(jit::MemoryObs::sample());
        let promoted = obs.snapshot();
        eprint!("{}", promoted.format("codedb-promoted"));
        assert!(promoted.memory.mem_valid && promoted.memory.exec_rss.is_some_and(|n| n > 0));
        assert!(promoted.memory.compiler_arena_rss.is_some_and(|n| n < 200 << 20));
        assert_eq!((promoted.counters.legacy_mappings, promoted.counters.legacy_writes), (0, 0));
        allowlisted("background");
        drop(warm);
        allowlisted("exit");
        obs.reset();
        let out = find().launch(&session).unwrap();
        let mut again = Run { unit: out.unit, main: out.main, session: None };
        let gate = Arc::downgrade(&again.unit.hydrate);
        again.unit.hydrate.set_on_urgent(Box::new(move || gate.upgrade().unwrap().mark_failed("unexpected miss".into())));
        assert_eq!(again.call(again.main), 42 ^ 17);
        let bridge = again.unit.hydrate.pool_bridge().unwrap();
        let latest = find();
        assert_eq!(latest.precompile_global(bridge.mapped_dictionary()).unwrap(), global);
        assert_eq!(latest.precompile_global(None).unwrap(), global);
        let installed = |sym| bridge.installed(bridge.slot(sym).unwrap()).unwrap().object.verdict().rank;
        assert_eq!(installed(missing), TierRank::O1);
        assert_eq!(installed(linked), if promote { TierRank::O3Baseline } else { initial_rank });
        if promote {
            let winner = &bridge.installed(bridge.slot(linked).unwrap()).unwrap().object;
            assert_eq!(winner.verdict().profile_gen, 0);
        }
        let rehit = obs.snapshot();
        eprint!("{}", rehit.format("codedb-rehit"));
        let c = rehit.counters;
        assert!(c.direct_installs >= 1);
        assert_eq!((c.legacy_reads, c.legacy_mappings, c.legacy_writes), (0, 0, 0));
        assert_eq!((c.frontend_starts, c.frontend_requests, c.fns_compiled, c.keys_decoded), (0, 0, 0, 0));
        allowlisted("rehit");
    }

    #[test]
    fn desktop_pool_follows_only_called_words_of_made_vtables() {
        isolated_test!(desktop_pool_follows_only_called_words_of_made_vtables);
        use crate::cache::pool_record::DesktopCalls;
        use crate::types::TyKind;
        crate::borrowck::lazy::disable_gandalf();
        let src = r#"#![no_std]
            // This unit has no core. The solver needs the shared-reference
            // dispatch impl to admit &self methods to the vtable.
            #[lang = "sized"] trait Sized: MetaSized {}
            #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
            #[lang = "pointee_sized"] trait PointeeSized {}
            #[lang = "unsize"] trait Unsize<T: PointeeSized>: PointeeSized {}
            #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T>: Sized {}
            impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}

            pub trait Handler {
                fn answer(&self) -> u64;
                fn other(&self) -> u64;
            }
            pub struct Value;
            impl Handler for Value {
                fn answer(&self) -> u64 { 42 }
                fn other(&self) -> u64 { 17 }
            }
            pub fn concrete(_: &Value) {}
            pub fn dispatch(handler: &dyn Handler) -> u64 { handler.answer() }
        "#;
        let (mut u, ids) = jit::tests::unit_of("desktop_virtual", src, &["concrete", "dispatch"], false);
        let (sym, methods) = call(Class::Program, || {
            let param = |slot: u32| {
                let FnKey::Inst(d, _) = u.fns[slot as usize].key() else { unreachable!() };
                let sig = u.tcx.fn_sig(&u.prog, *d).unwrap();
                let TyKind::Ref(_, ty, _) = u.tcx.tys.kind(sig.params(&u.tcx.tys)[0]) else { unreachable!() };
                *ty
            };
            let table = u.vtable(param(ids[0]), param(ids[1])).unwrap();
            // SAFETY: this test pins the unit on its owner. No code runs.
            unsafe { jit::compile_slot(&mut *u, ids[1]); }
            u.fns[ids[1] as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![ids[1]];
            (u.data_sym(table), crate::syms::vtable_thunks(&u, table))
        });
        assert_eq!(methods.len(), 2);
        let answer = *methods.iter().find(|&&id| u.fns[id as usize].name().ends_with("::answer")).unwrap();
        let dispatch = &u.fns[ids[1] as usize];
        assert!(dispatch.is_compiled(), "{:?}", dispatch.meta().build_err);
        let mut work = DesktopCalls::default();
        let seeds = |u: &mut Unit, work: &mut DesktopCalls| call(Class::Program, || {
            let mut out = Vec::new();
            let mut left = work.pending();
            while work.more(1, left) { out.extend(work.batch(u, 1, &mut left)); }
            out
        });
        work.after_present();
        assert!(seeds(&mut u, &mut work).is_empty(), "a merely declared table stays lazy");
        u.syms.set_made(sym);
        assert!(work.revisit_changed());
        assert_eq!(seeds(&mut u, &mut work), [answer]);
        assert_eq!(work.virtual_targets(), 1);
    }

    #[test]
    fn desktop_startup_seeds_follow_observed_direct_calls() {
        isolated_test!(desktop_startup_seeds_follow_observed_direct_calls);
        use crate::cache::pool_record::DesktopCalls;
        crate::borrowck::lazy::disable_gandalf();
        let src = r#"#![no_std]
            #[inline(never)] pub fn helper() -> u64 { 29 }
            #[inline(never)] pub fn alternate() -> u64 { helper() }
            #[relax(keep_reachable)] pub fn growth() -> u64 { alternate() }
            #[inline(never)] pub fn listener() -> u64 { 17 }
            #[inline(never)] pub extern "C" fn callback() -> u64 { 37 }
            pub fn route(flag: bool, out: &mut fn() -> u64, host: &mut extern "C" fn() -> u64) -> u64 {
                *out = listener;
                *host = callback;
                if flag { alternate() } else { 42 }
            }
            #[inline(never)] pub fn register(host: &mut extern "C" fn() -> u64) { *host = callback; }
            pub fn enable(flag: bool, host: &mut extern "C" fn() -> u64) { if flag { register(host); } }
            #[inline(never)] pub fn branch(flag: bool) -> u64 { if flag { helper() } else { listener() } }
            pub fn root(flag: bool) -> u64 { branch(flag) }
            pub fn late() -> u64 { listener() }
            struct Value;
            struct Left;
            struct Right;
            trait Compare {
                #[inline(never)] fn below(&self) -> u64 { self.above() + self.parts() }
                #[inline(never)] fn above(&self) -> u64 { 37 }
                fn parts(&self) -> u64;
                fn offset(&self) -> u64 { 0 }
            }
            impl Compare for Value {
                #[inline(never)] fn parts(&self) -> u64 { Left.parts() + Right.parts() }
            }
            impl Compare for Left {
                #[inline(never)] fn parts(&self) -> u64 { Right.offset() + helper() + listener() }
            }
            impl Compare for Right {
                #[inline(never)] fn parts(&self) -> u64 { 8 }
                #[inline(never)] fn offset(&self) -> u64 { 5 }
            }
            #[inline(never)] pub fn compare(flag: bool) -> u64 { if flag { Value.below() } else { Value.above() } }
            pub fn choose(flag: bool) -> u64 { compare(flag) }
            #[inline(never)] fn release<T>(x: T) -> T { x }
            #[inline(never)] fn retain<T>(x: T) -> T { x }
            #[inline(never)] fn channel<T>(flag: bool, x: T) -> T {
                if flag { release(x) } else { retain(x) }
            }
            pub fn one(flag: bool, x: u64) -> u64 { channel(flag, x) }
            pub fn two(flag: bool, x: u8) -> u8 { channel(flag, x) }
            mod digits {
                #[inline(never)] pub fn higher(x: u64) -> u64 { x + 1 }
                #[inline(never)] pub fn lower(x: u64) -> u64 { x - 1 }
            }
            mod slow {
                #[inline(never)] pub fn render(x: u64) -> u64 {
                    if x > 2 { super::digits::higher(x) } else { super::digits::lower(x) }
                }
            }
            mod fast {
                #[inline(never)] pub fn render(x: u64) -> u64 { if x > 0 { x } else { super::slow::render(x) } }
            }
            pub fn render_value(x: u64) -> u64 { fast::render(x) }
        "#;
        let names = ["route", "alternate", "listener", "callback", "helper", "growth", "branch", "root", "late", "choose", "compare", "one", "two", "render_value", "enable", "register"];
        let (mut u, ids) = jit::tests::unit_of("desktop_seeds", src, &names, false);
        let &[route, alternate, listener, host, helper, marked, branch, root, late, choose, compare, one, two, render, enable, register] = ids.as_slice() else { unreachable!() };
        call(Class::Program, || {
            // SAFETY: this test pins the unit on its owner. No code runs.
            unsafe { jit::compile_slot(&mut *u, route); }
            assert!(u.fns[route as usize].is_compiled());
            u.start_order = vec![route];
            let seeds = |u: &mut Unit, work: &mut DesktopCalls| {
                let mut calls = Vec::new();
                let end = u.start_order.len();
                let mut remaining = work.pending();
                while work.more(end, remaining) { calls.extend(work.batch(u, end, &mut remaining)); }
                calls
            };
            let mut work = DesktopCalls::default();
            assert!(seeds(&mut u, &mut work).is_empty(), "installation alone is not evidence of a call");
            u.fns[route as usize].set_first_by_call(true, Ordering::Release);
            assert!(work.revisit_changed(), "the first-call mark can follow installation");
            assert_eq!(seeds(&mut u, &mut work), [host, alternate], "the native callback goes before the ordinary helper");
            assert!(seeds(&mut u, &mut work).is_empty(), "a pending build is offered only once");
            work.close_roots();
            let mut growth = DesktopCalls::default();
            // SAFETY: this test still holds the pinned unit on its owner.
            unsafe { jit::compile_slot(&mut *u, marked); }
            u.fns[marked as usize].set_first_by_call(true, Ordering::Release);
            let end = jit::ORDER_PRESENT_LEN.swap(u.start_order.len(), Ordering::AcqRel);
            let shutdown = |u: &Unit| DesktopCalls::default().shutdown(u);
            assert!(shutdown(&u).is_empty(), "the startup prefix already had its own discovery");
            u.fns[host as usize].set_baseline_hint(true, Ordering::Relaxed);
            u.fns[alternate as usize].set_baseline_hint(true, Ordering::Relaxed);
            let mut canceled = [host, alternate];
            canceled.sort_unstable();
            assert_eq!(shutdown(&u), canceled, "a canceled direct seed and native callback both get a final chance");
            u.fns[host as usize].set_baseline_hint(false, Ordering::Relaxed);
            u.fns[alternate as usize].set_baseline_hint(false, Ordering::Relaxed);
            jit::ORDER_PRESENT_LEN.store(1, Ordering::Release);
            assert_eq!(shutdown(&u), [alternate], "a marked branch on the request before quit");
            jit::ORDER_PRESENT_LEN.store(end, Ordering::Release);
            assert_eq!(seeds(&mut u, &mut growth), [host, alternate], "a marked caller promotes a deferred edge");
            assert_eq!(growth.pending(), 2, "promotion keeps just one request for each slot");
            // SAFETY: same owner. A completed alternative exposes a local helper.
            unsafe { jit::compile_slot(&mut *u, alternate); }
            assert_eq!(seeds(&mut u, &mut growth), [helper], "a marked path follows calls through an unmarked helper");
            assert_eq!((growth.completed(), growth.pending()), (1, 2));
            assert!(seeds(&mut u, &mut growth).is_empty(), "the deferred edge was promoted once");
            assert_eq!(seeds(&mut u, &mut work), [helper], "a late worker can still reveal a forwarding call");
            assert!(work.direct(helper), "the sole local implementation keeps its caller's priority");
            let mut eager = DesktopCalls::default();
            assert_eq!(seeds(&mut u, &mut eager), [host], "the already installed alternative needs no new build");
            assert_eq!(seeds(&mut u, &mut eager), [helper], "an uncalled install exposes the same continuation");
            assert!(!u.fns[alternate as usize].is_first_by_call(Ordering::Acquire));
            assert!(!u.fns[listener as usize].is_compiled(), "an arbitrary Rust pointer stays lazy");
            u.fns[alternate as usize].set_first_by_call(true, Ordering::Release);
            assert!(shutdown(&u).is_empty(), "ordinary installs stay out of the shutdown walk");
            u.start_order = vec![route];
            assert_eq!(shutdown(&u), [helper], "a late call exposes its conditional helpers");
            // SAFETY: these are additional distinct slots of the same pinned fixture.
            unsafe { jit::compile_slot(&mut *u, root); }
            u.fns[root as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![root];
            let mut work = DesktopCalls::default();
            assert_eq!(seeds(&mut u, &mut work), [branch]);
            work.close_roots();
            // SAFETY: same owner. Neither build executes the program.
            unsafe {
                jit::compile_slot(&mut *u, branch);
                jit::compile_slot(&mut *u, late);
            }
            u.fns[late as usize].set_first_by_call(true, Ordering::Release);
            assert!(seeds(&mut u, &mut work).is_empty(), "no ordinary fanout or new roots once the snapshot starts");
            // SAFETY: this test still owns the same pinned fixture.
            unsafe { jit::compile_slot(&mut *u, choose); }
            u.fns[choose as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![choose];
            let mut work = DesktopCalls::default();
            assert_eq!(seeds(&mut u, &mut work), [compare]);
            work.close_roots();
            // SAFETY: same owner. Both comparison methods use defaults.
            unsafe { jit::compile_slot(&mut *u, compare); }
            let methods: Vec<_> = seeds(&mut u, &mut work).into_iter().map(|id| u.fns[id as usize].name().to_owned()).collect();
            assert!(methods.iter().any(|name| name.ends_with("::below")), "{methods:?}");
            assert!(methods.iter().any(|name| name.ends_with("::above")), "{methods:?}");
            let callee = |u: &Unit, id: u32, name: &str| u.fns[id as usize].meta().calls.iter().copied()
                .find(|&slot| u.fns[slot as usize].name().ends_with(name)).unwrap();
            let below = callee(&u, compare, "::below");
            let above = callee(&u, compare, "::above");
            // SAFETY: the owner holds all these slots in the same fixture.
            unsafe {
                jit::compile_slot(&mut *u, above);
                jit::compile_slot(&mut *u, below);
            }
            let parts = callee(&u, below, "::parts");
            assert_eq!(seeds(&mut u, &mut work), [parts], "a default method dispatches to its implementation");
            // SAFETY: the fixture is still pinned.
            unsafe { jit::compile_slot(&mut *u, parts); }
            let fields = seeds(&mut u, &mut work);
            assert_eq!(fields.len(), 2);
            assert!(fields.iter().all(|&id| u.fns[id as usize].name().ends_with("::parts")));
            // SAFETY: the two delegates were named by the preceding build.
            for field in fields { unsafe { jit::compile_slot(&mut *u, field); } }
            let calls = seeds(&mut u, &mut work);
            assert_eq!(calls.len(), 1, "follow the other trait method without ordinary helper fanout");
            assert!(u.fns[calls[0] as usize].name().ends_with("::offset"));
            // SAFETY: this test still holds the pinned unit on its owner.
            unsafe {
                jit::compile_slot(&mut *u, one);
                jit::compile_slot(&mut *u, two);
            }
            let first = callee(&u, one, "::channel");
            let second = callee(&u, two, "::channel");
            assert_ne!(first, second);
            // SAFETY: these slots were named by the two preceding builds.
            unsafe { jit::compile_slot(&mut *u, first); }
            let released = callee(&u, first, "::release");
            // SAFETY: the owner still holds the same unit.
            unsafe { jit::compile_slot(&mut *u, released); }
            u.start_order = vec![first, released, two];
            for &id in &u.start_order { u.fns[id as usize].set_first_by_call(true, Ordering::Release); }
            let mut work = DesktopCalls::default();
            assert!(seeds(&mut u, &mut work).contains(&second));
            work.close_roots();
            // SAFETY: still on the same owner.
            unsafe { jit::compile_slot(&mut *u, second); }
            assert_eq!(seeds(&mut u, &mut work), [callee(&u, second, "::release")],
                "another channel needs the observed branch without the other speculative arm");
            // SAFETY: all three slots belong to this unit on its owner.
            unsafe { jit::compile_slot(&mut *u, render); }
            let fast = callee(&u, render, "::render");
            unsafe { jit::compile_slot(&mut *u, fast); }
            let slow = callee(&u, fast, "::render");
            u.fns[fast as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![fast];
            assert!(shutdown(&u).contains(&slow));
            let mut work = DesktopCalls::default();
            assert_eq!(seeds(&mut u, &mut work), [slow]);
            work.close_roots();
            unsafe { jit::compile_slot(&mut *u, slow); }
            let helpers = seeds(&mut u, &mut work);
            assert!(helpers.contains(&callee(&u, slow, "::higher")));
            assert!(helpers.contains(&callee(&u, slow, "::lower")));
            assert_eq!(work.fallbacks(), 3);
            // SAFETY: this test still owns the same pinned fixture.
            unsafe { jit::compile_slot(&mut *u, enable); }
            u.fns[enable as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![enable];
            let mut work = DesktopCalls::default();
            assert_eq!(seeds(&mut u, &mut work), [register]);
            unsafe { jit::compile_slot(&mut *u, register); }
            assert!(seeds(&mut u, &mut work).is_empty(), "a speculative registration does not expose its callbacks");
            u.fns[register as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![register];
            assert_eq!(seeds(&mut u, &mut DesktopCalls::default()), [host], "a real registration does");
        });
    }

    #[test]
    fn desktop_startup_keeps_the_calls_of_an_ahead_local_closure() {
        isolated_test!(desktop_startup_keeps_the_calls_of_an_ahead_local_closure);
        crate::borrowck::lazy::disable_gandalf();
        for inline in [true, false] { local_helpers(inline); }
    }

    fn local_helpers(inline: bool) {
        use crate::cache::pool_record::DesktopCalls;
        let src = closure_fixture!(r#"
            #[inline(never)] pub fn left(x: u64) -> u64 { x + 1 }
            #[inline(never)] pub fn right(x: u64) -> u64 { x - 1 }
            #[inline(never)] pub fn fallback(x: u64) -> u64 {
                let score = |y: u64| left(y) + right(y);
                score(x)
            }
            pub fn choose(flag: bool, x: u64) -> u64 { if flag { fallback(x) } else { x } }
        "#);
        let opt: &[&str] = if inline { &[] } else { &["-inline", "+basenoinl_all"] };
        let (mut u, ids) = jit::tests::unit_of_opt("ahead_closure", src, &["choose", "fallback", "left", "right"], false, opt);
        let &[choose, fallback, left, right] = ids.as_slice() else { unreachable!() };
        call(Class::Program, || {
            // SAFETY: the owner pins the fixture. Simulate ahead builds without executing them.
            unsafe {
                jit::compile_slot(&mut *u, choose);
                jit::compile_slot(&mut *u, fallback);
            }
            let f = &u.fns[fallback as usize];
            assert!(f.is_compiled() && f.meta().build_err.is_none(), "{:?}", f.meta().build_err);
            let score = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Closure(_, _, parent) if parent == fallback))
                .expect("the alternative directly calls its own closure") as u32;
            assert!(f.meta().calls.contains(&score));
            let code = u.code.read().unwrap();
            let refs = code.refs_at(f.code).unwrap();
            assert_eq!(refs.slots().contains(&score), !inline, "expected the two distinct machine-code paths");
            drop(code);
            // SAFETY: same owner, same fixture.
            unsafe { jit::compile_slot(&mut *u, score); }
            u.fns[choose as usize].set_first_by_call(true, Ordering::Release);
            u.start_order = vec![choose];
            let mut work = DesktopCalls::default();
            let mut calls = Vec::new();
            for _ in [choose, fallback, score] {
                let mut pending = work.pending();
                while work.more(1, pending) { calls.extend(work.batch(&mut u, 1, &mut pending)); }
            }
            calls.sort_unstable();
            assert_eq!(calls, [left, right], "inline={inline}");
        });
    }

    #[test]
    fn desktop_keeps_a_named_predicate_that_did_not_run() {
        isolated_test!(desktop_keeps_a_named_predicate_that_did_not_run);
        check_late_callback(NAMED_PREDICATE_SOURCE, None);
    }

    #[test]
    fn desktop_keeps_an_escaped_closures_uncalled_dispatch() {
        isolated_test!(desktop_keeps_an_escaped_closures_uncalled_dispatch);
        check_late_callback(closure_fixture!(r#"
            static mut AGAIN: bool = false;
            #[inline(never)] fn register(hook: fn(u64) -> u64) -> u64 {
                let ready = unsafe { let old = AGAIN; AGAIN = true; old };
                if ready { hook(41) } else { 7 }
            }
            #[inline(never)] fn read(value: u64) -> u64 { value }
            #[inline(never)] fn advance(value: u64) -> u64 { value + 1 }
            #[inline(never)] fn dispatch(value: u64) -> u64 { advance(read(value)) }
            #[inline(never)] fn relay(value: u64) -> u64 { dispatch(value) }
            pub extern "C" fn main() -> u64 { register(|x: u64| relay(x)) }
        "#), Some(Default::default()));
    }

    fn check_late_callback(source: &str, startup: Option<crate::cache::pool_record::DesktopCalls>) {
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), source).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let session = cold.session.clone().unwrap();
        let opts = cold.unit.session.clone();
        assert_eq!(cold.call(cold.main), 7);
        let predicate = cold.unit.fns.iter().position(|f| matches!(f.key(), FnKey::Closure(..))).unwrap();
        jit::ORDER_PRESENT_LEN.store(cold.unit.start_order.len(), Ordering::Release);
        if let Some(work) = startup {
            session.recording.get().unwrap().seeds.share(Arc::new(Mutex::new(work)));
        }
        call(Class::Program, || session.prepare_shutdown(&mut cold.unit));
        assert!(!cold.unit.fns[predicate].is_first_by_call(Ordering::Acquire));
        let _guard = cold.snapshot().unwrap();
        let image = call(Class::Program, || session.finish_desktop(&cold.unit)).unwrap();
        for row in image.bindings.iter().filter(|b| !b.fn_code_key.is_zero()) {
            assert!(image.functions.iter().any(|f| f.family == row.fn_code_key), "unbuilt predicate helper");
        }
        session.publish_desktop(image).unwrap();
        drop(cold);
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &opts, false, None).unwrap().unwrap();
        jit::jit_obs().reset();
        let out = boot.launch(&opts).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 7);
        assert_eq!(warm.call(warm.main), 42);
        let c = jit::jit_obs().snapshot().counters;
        assert_eq!((c.fns_compiled, c.frontend_starts, c.genuine_misses, c.legacy_reads), (0, 0, 0, 0));
    }

    #[test]
    fn desktop_shutdown_follows_cleanup_on_the_same_receiver_only() {
        isolated_test!(desktop_shutdown_follows_cleanup_on_the_same_receiver_only);
        use crate::cache::pool_record::DesktopCalls;
        let src = r#"#![no_std]
            pub struct Handle<T> { last: bool, value: T }
            static mut TOTAL: u64 = 0;
            impl<T> Handle<T> {
                #[inline(never)] fn finish(&self) -> bool {
                    if self.last { self.clear(); } else { self.change(3); }
                    self.last
                }
                #[inline(never)] fn clear(&self) { unsafe { TOTAL = 0; } }
                #[inline(never)] fn change(&self, x: u64) { unsafe { TOTAL = x; } }
            }
            pub fn finish_handle(h: &Handle<u64>) -> bool { h.finish() }
        "#;
        let (mut u, ids) = jit::tests::unit_of("desktop_cleanup", src, &["finish_handle"], false);
        call(Class::Program, || {
            let callee = |u: &Unit, id: u32, name: &str| u.fns[id as usize].meta().calls.iter().copied()
                .find(|&slot| u.fns[slot as usize].name().ends_with(name)).unwrap();
            // SAFETY: the owner holds the pinned fixture throughout both builds.
            unsafe { jit::compile_slot(&mut *u, ids[0]); }
            let finish = callee(&u, ids[0], "::finish");
            unsafe { jit::compile_slot(&mut *u, finish); }
            u.start_order = vec![ids[0], finish];
            for &id in &u.start_order { u.fns[id as usize].set_first_by_call(true, Ordering::Release); }
            jit::ORDER_PRESENT_LEN.store(u.start_order.len(), Ordering::Release);
            let held = DesktopCalls::default().shutdown(&u);
            assert!(held.contains(&callee(&u, finish, "::clear")));
            assert!(!held.contains(&callee(&u, finish, "::change")));
        });
    }

    #[test]
    fn desktop_pool_settle_recovers_direct_seeds_and_close_keeps_the_rest() {
        isolated_test!(desktop_pool_settle_recovers_direct_seeds_and_close_keeps_the_rest);
        use crate::cache::pool_record::DesktopCalls;
        crate::borrowck::lazy::disable_gandalf();
        jit::stop_queue_workers(std::time::Duration::from_secs(1));
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            trait Access { fn item(&self) -> u64; }
            struct A<T>(T);
            struct B<T>(T);
            impl<T> A<T> { #[inline(never)] fn read(&self) -> u64 { 29 } }
            impl<T> B<T> { #[inline(never)] fn read(&self) -> u64 { 17 } }
            impl<T> Access for A<T> { #[inline(never)] fn item(&self) -> u64 { self.read() } }
            impl<T> Access for B<T> { #[inline(never)] fn item(&self) -> u64 { self.read() } }
            #[inline(never)] fn select(flag: bool) -> u64 {
                if flag { A(0u32).item() + B(1u16).item() } else { 42 }
            }
            pub extern "C" fn main() -> u64 { select(false) }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        assert_eq!(cold.call(cold.main), 42);
        call(Class::Program, || {
            let u = &mut cold.unit;
            let mut work = DesktopCalls::default();
            let end = u.start_order.len();
            jit::ORDER_PRESENT_LEN.store(end, Ordering::Release);
            let mut left = 0;
            while work.more(end, left) { let _ = work.batch(u, end, &mut left); }
            let mut pending = work.unserved();
            pending.retain(|&id| u.fns[id as usize].name().ends_with("::item"));
            assert_eq!(pending.len(), 2);
            for &id in &pending { u.fns[id as usize].set_baseline_hint(true, Ordering::Relaxed); }
            let late = pending.pop_back().unwrap();
            let early = pending[0];
            assert_eq!(producer.recover_startup(u, &mut pending), 1);
            assert!(u.fns[early as usize].is_compiled());
            assert!(!u.fns[late as usize].is_compiled());
            producer.prepare_shutdown(u);
            assert!(u.fns[late as usize].is_compiled());
            let accessor = u.fns[late as usize].meta().calls.iter().copied()
                .find(|&id| u.fns[id as usize].name().ends_with("::read")).unwrap();
            assert!(u.fns[accessor as usize].is_compiled(), "the canceled accessor's local continuation is covered");
            for id in [early, late, accessor] { assert!(!u.fns[id as usize].is_first_by_call(Ordering::Acquire)); }
        });
    }

    #[test]
    fn desktop_pool_close_finishes_the_parked_startup_traversal() {
        isolated_test!(desktop_pool_close_finishes_the_parked_startup_traversal);
        use crate::cache::pool_record::DesktopCalls;
        crate::borrowck::lazy::disable_gandalf();
        jit::stop_queue_workers(std::time::Duration::from_secs(1));
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] fn inner(x: u64) -> u64 { x * 3 }
            #[inline(never)] fn outer(x: u64) -> u64 { inner(x) + 1 }
            #[inline(never)] fn select(flag: bool) -> u64 { if flag { outer(5) } else { 42 } }
            pub extern "C" fn main() -> u64 { select(false) }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        assert_eq!(cold.call(cold.main), 42);
        call(Class::Program, || {
            let u = &mut cold.unit;
            let [outer, inner] = ["outer", "inner"].map(|name| {
                let d = crate::cache::tests::snapshot_def(u, 0, name);
                u.fn_id(FnKey::Inst(d, Vec::new()))
            });
            let mut work = DesktopCalls::default();
            let end = u.start_order.len();
            jit::ORDER_PRESENT_LEN.store(end, Ordering::Release);
            let mut left = 0;
            while work.more(end, left) { let _ = work.batch(u, end, &mut left); }
            // The quit stopped the worker before it built the neighbor.
            assert!(work.unserved().contains(&outer));
            assert!(!u.fns[outer as usize].is_compiled() && !u.fns[inner as usize].is_compiled());
            producer.recording.get().unwrap().seeds.share(Arc::new(std::sync::Mutex::new(work)));
            producer.prepare_shutdown(u);
            assert!(u.fns[outer as usize].is_compiled(), "the unbuilt seed");
            assert!(u.fns[inner as usize].is_compiled(), "and the continuation its answer exposes");
            for id in [outer, inner] { assert!(!u.fns[id as usize].is_first_by_call(Ordering::Acquire)); }
        });
    }

    #[test]
    fn desktop_pool_keeps_ahead_first_code_without_counting_a_call() {
        isolated_test!(desktop_pool_keeps_ahead_first_code_without_counting_a_call);
        use relax_pool_wire::TierRank;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] pub extern "C" fn alternative() -> u64 { 73 }
            #[inline(never)] pub fn route(flag: bool) -> u64 { if flag { alternative() } else { 42 } }
            pub extern "C" fn main() -> u64 { route(false) }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        let session = cold.unit.session.clone();
        assert_eq!(cold.call(cold.main), 42);
        let up = &mut *cold.unit as *mut Unit;
        // SAFETY: the test pins this unit through speculative first-code preparation.
        let id = call(Class::Program, || {
            let d = crate::cache::tests::snapshot_def(&cold.unit, 0, "alternative");
            cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
        });
        unsafe { jit::stage_first_code(up, id) };
        let image = call(Class::Program, || {
            let u = &mut cold.unit;
            let held = u.fns[id as usize].meta().spec.as_ref().unwrap().held.as_ref().unwrap().clone();
            let mut work = crate::cache::pool_record::DesktopCalls::default();
            let end = u.start_order.len();
            // First drain finds the alternative, second observes the
            // finished build, and the next drain must not repeat it.
            for expected in [0, 1, 1] {
                let mut left = work.pending();
                while work.more(end, left) { assert!(work.batch(u, end, &mut left).is_empty()); }
                assert_eq!(work.origins()[5], expected);
            }
            producer.prepare_shutdown(u);
            let f = &u.fns[id as usize];
            assert!(!f.is_compiled() && !f.is_first_by_call(Ordering::Acquire));
            assert!(Arc::ptr_eq(&held, f.meta().spec.as_ref().unwrap().held.as_ref().unwrap()));
            u.flush_cache_records();
            jit::ORDER_PRESENT_LEN.store(u.start_order.len(), Ordering::Release);
            producer.finish_desktop(u).unwrap()
        });
        assert_eq!(image.recipe.cold.len(), 1);
        let family = image.bindings[image.recipe.cold[0] as usize].fn_code_key;
        let alternative = image.functions.iter().find(|f| f.family == family).unwrap();
        let sym = alternative.sym;
        assert!(alternative.record().unwrap().verdict.rank <= TierRank::O1);
        assert_eq!(producer.publish_desktop(image).unwrap(), 3);
        call(Class::Program, || {
            let u = &mut cold.unit;
            let mut cache = u.cache.take().unwrap();
            cache.record_pending(u, u.fns[id as usize].meta().spec.as_ref().unwrap().held.as_ref().unwrap());
            u.cache = Some(cache);
        });
        assert!(!producer.recording.get().unwrap().image().unwrap().resident.recorder.has_pending(), "the same first code is already durable");
        assert_eq!(cold.call(id), 73, "the original first call can still install its code");
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 42);
        let id = warm.unit.hydrate.pool_bridge().unwrap().slot(sym).unwrap();
        assert_eq!(warm.call(id), 73);
        let counts = jit::jit_obs().snapshot().counters;
        assert_eq!((counts.fns_compiled, counts.frontend_starts, counts.linked_o3_baseline, counts.linked_o3_pgo), (0, 0, 0, 0));
    }

    #[test]
    fn desktop_pool_rebuilds_an_invoked_provisional_callback_before_exit() {
        isolated_test!(desktop_pool_rebuilds_an_invoked_provisional_callback_before_exit);
        provisional_callback(true);
    }

    #[test]
    fn desktop_pool_rebuilds_an_uncalled_provisional_alternative_before_exit() {
        isolated_test!(desktop_pool_rebuilds_an_uncalled_provisional_alternative_before_exit);
        provisional_callback(false);
    }

    fn provisional_callback(invoke: bool) {
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] pub extern "C" fn cleanup() -> u64 { 73 }
            #[inline(never)] pub fn route(quit: bool) -> u64 { if quit { cleanup() } else { 42 } }
            pub extern "C" fn main() -> u64 { route(false) }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        let session = cold.unit.session.clone();
        assert_eq!(cold.call(cold.main), 42);
        let up = &mut *cold.unit as *mut Unit;
        // SAFETY: the test pins this unit through speculative first-code preparation.
        let id = call(Class::Program, || {
            let d = crate::cache::tests::snapshot_def(&cold.unit, 0, "cleanup");
            cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
        });
        unsafe { jit::stage_first_code(up, id) };
        let first = call(Class::Program, || {
            let u = &mut cold.unit;
            let spec = u.fns[id as usize].meta_mut().spec.as_mut().unwrap();
            // The first speculative build ran with an unresolved input.
            Arc::get_mut(spec.held.as_mut().unwrap()).unwrap().pending.push(cold.main);
            u.flush_cache_records();
            jit::ORDER_PRESENT_LEN.store(u.start_order.len(), Ordering::Release);
            producer.finish_desktop(u).unwrap()
        });
        assert_eq!(producer.publish_desktop(first).unwrap(), 2);
        if invoke {
            assert_eq!(cold.call(id), 73);
        } else {
            // Quit before the parked traversal answers the alternate edge.
            producer.recording.get().unwrap().seeds.share(Arc::new(std::sync::Mutex::new(Default::default())));
        }
        let retry = call(Class::Program, || {
            let u = &mut cold.unit;
            u.flush_cache_records();
            let recorder = &producer.recording.get().unwrap().image().unwrap().resident.recorder;
            assert!(!recorder.has_pending(), "provisional code was refused");
            let installed = u.fns[id as usize].code;
            assert_eq!(u.fns[id as usize].is_first_by_call(Ordering::Acquire), invoke);
            u.fns[id as usize].meta_mut().rir = None;
            producer.prepare_shutdown(u);
            assert_eq!(u.fns[id as usize].code, installed);
            assert_eq!(u.fns[id as usize].is_first_by_call(Ordering::Acquire), invoke);
            assert!(recorder.has_pending());
            producer.finish_desktop(u).unwrap()
        });
        assert_eq!(retry.functions.len(), 1);
        let sym = retry.functions[0].sym;
        assert!(!retry.functions[0].record().unwrap().verdict.provisional);
        assert_eq!(producer.publish_desktop(retry).unwrap(), 1);
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 42);
        let id = warm.unit.hydrate.pool_bridge().unwrap().slot(sym).unwrap();
        assert_eq!(warm.call(id), 73);
        let counts = jit::jit_obs().snapshot().counters;
        assert_eq!((counts.fns_compiled, counts.frontend_starts), (0, 0));
    }

    #[test]
    fn embedded_pool_post_miss_recovers_an_invoked_provisional_build() {
        isolated_test!(embedded_pool_post_miss_recovers_an_invoked_provisional_build);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] pub extern "C" fn late() -> u64 { 73 }
            #[inline(never)] fn route(flag: bool) -> u64 { if flag { late() } else { 42 } }
            pub extern "C" fn enter() -> u64 { route(false) }
            pub extern "C" fn main() -> u64 { 42 }
        "#).unwrap();
        let mut run = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = run.session.clone().unwrap();
        let resident = &producer.recording.get().unwrap().image().unwrap().resident;
        let up = &mut *run.unit as *mut Unit;
        assert_eq!(run.call(run.main), 42);
        jit::ORDER_PRESENT_LEN.store(1, Ordering::Release);
        // SAFETY: this test pins the resident through each writer and compiler turn.
        let initial = unsafe { resident.snapshot(up) }.unwrap();
        assert_eq!(producer.publish_desktop(initial).unwrap(), 1);
        let [enter, late] = call(Class::Program, || ["enter", "late"].map(|name| {
            let d = crate::cache::tests::snapshot_def(&run.unit, 0, name);
            run.unit.fn_id(FnKey::Inst(d, Vec::new()))
        }));
        assert_eq!(run.call(enter), 42);
        // SAFETY: the same pinned unit owns the speculative build and its inputs.
        unsafe { jit::stage_first_code(up, late) };
        call(Class::Program, || {
            let spec = run.unit.fns[late as usize].meta_mut().spec.as_mut().unwrap();
            Arc::get_mut(spec.held.as_mut().unwrap()).unwrap().pending.push(enter);
        });
        // SAFETY: no prewarm or shutdown task can replace the pinned unit.
        let post = || unsafe { resident.recorder.post_miss_snapshot(up, 4, &|_, _| true) }.unwrap();
        assert_eq!(producer.publish_desktop(post().unwrap()).unwrap(), 2);
        assert!(!resident.recorder.post_miss_pending());
        std::thread::scope(|scope| {
            let addr = up as usize;
            let (send, ready) = std::sync::mpsc::channel();
            let writer = scope.spawn(move || {
                let up = addr as *const Unit;
                let limit = std::time::Duration::from_secs(5);
                // SAFETY: this is the only writer and the parent pins the
                // resident until the scoped thread joins.
                unsafe {
                    let before = jit::pool_call_count(up);
                    jit::wait_for_pool_call(up, before, std::time::Duration::ZERO);
                    send.send(()).unwrap();
                    let started = std::time::Instant::now();
                    loop {
                        let left = limit.checked_sub(started.elapsed()).expect("writer was not woken");
                        jit::wait_for_pool_call(up, before, left);
                        assert!(started.elapsed() < limit, "first call left the writer asleep");
                        if jit::pool_call_count(up) != before { break; }
                    }
                }
            });
            ready.recv().unwrap();
            assert_eq!(run.call(late), 73);
            writer.join().unwrap();
        });
        let installed = call(Class::Program, || {
            run.unit.flush_cache_records();
            assert!(!resident.recorder.has_pending(), "provisional code was refused");
            let f = &mut run.unit.fns[late as usize];
            assert!(f.is_first_by_call(Ordering::Acquire));
            f.meta_mut().rir = None;
            f.set_building(true);
            (f.code, f.version)
        });
        assert!(post().is_none(), "a busy slot cannot be rebuilt");
        assert!(resident.recorder.post_miss_pending(), "retain the busy call");
        call(Class::Program, || run.unit.fns[late as usize].set_building(false));
        let delta = post().expect("a late call needs a fresh verified body without a shutdown or O3 walk");
        assert_eq!(delta.functions.len(), 1);
        assert!(!delta.functions[0].record().unwrap().verdict.provisional);
        assert!(resident.recorder.post_miss_pending(), "the receipt is still outstanding");
        let f = &run.unit.fns[late as usize];
        assert_eq!((f.code, f.version), installed);
        assert_eq!(producer.publish_desktop(delta).unwrap(), 1);
        assert!(!resident.recorder.post_miss_pending());
        assert!(post().is_none());
    }

    #[test]
    fn desktop_pool_repairs_nested_provisional_inputs_without_installing() {
        isolated_test!(desktop_pool_repairs_nested_provisional_inputs_without_installing);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(always)] fn value() -> u64 { 73 }
            #[inline(always)] fn leaf() -> u64 { value() }
            #[inline(always)] fn helper() -> u64 { leaf() }
            pub extern "C" fn main() -> u64 { helper() }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        let session = cold.unit.session.clone();
        let root = cold.main;
        let [helper, leaf, value] = call(Class::Program, || {
            let u = &mut *cold.unit;
            let ids = ["helper", "leaf", "value"].map(|name| {
                u.fn_id(FnKey::Inst(crate::cache::tests::snapshot_def(u, 0, name), Vec::new()))
            });
            let [helper, leaf, value] = ids;
            // SAFETY: this owner pins the cold unit and no workers are active.
            unsafe {
                jit::rebuild_rir_for_inspect(u, helper).unwrap();
                for (id, dep) in [(helper, leaf), (leaf, value)] {
                    Arc::make_mut(u.fns[id as usize].meta_mut().rir.as_mut().unwrap()).aux_mut().pending.push(dep);
                }
                jit::rebuild_rir_for_inspect(u, root).unwrap();
            }
            assert!(jit::inline_body(&u.fns[root as usize]).unwrap().aux().pending.contains(&helper));
            ids
        });
        assert_eq!(cold.call(root), 73);
        let image = call(Class::Program, || {
            let u = &mut *cold.unit;
            u.flush_cache_records();
            let recorder = &producer.recording.get().unwrap().image().unwrap().resident.recorder;
            assert!(!recorder.has_pending(), "installed provisional bytes cannot be saved");
            let dispatch = |u: &Unit| [root, helper, leaf, value].map(|id| {
                let f = &u.fns[id as usize];
                (jit::slot_word(u, id), f.code, f.version)
            });
            let before = dispatch(u);
            u.fns[leaf as usize].set_building(true);
            recorder.recover_calls(u, [root].into_iter(), false, None);
            assert!(!recorder.has_pending(), "an active input cannot be replaced");
            u.fns[leaf as usize].set_building(false);
            Arc::make_mut(u.fns[leaf as usize].meta_mut().rir.as_mut().unwrap()).aux_mut().pending[0] = helper;
            recorder.recover_calls(u, [root].into_iter(), false, None);
            assert!(!recorder.has_pending(), "a pending cycle cannot prove itself");
            Arc::make_mut(u.fns[leaf as usize].meta_mut().rir.as_mut().unwrap()).aux_mut().pending[0] = value;
            recorder.recover_calls(u, [root].into_iter(), false, None);
            for id in [root, helper, leaf] {
                assert!(jit::inline_body(&u.fns[id as usize]).unwrap().aux().pending.is_empty());
            }
            assert_eq!(dispatch(u), before);
            producer.finish_desktop(u).unwrap()
        });
        assert_eq!(image.functions.len(), 1);
        assert!(!image.functions[0].record().unwrap().verdict.provisional);
        assert_eq!(producer.publish_desktop(image).unwrap(), 1);
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 73);
        let counts = jit::jit_obs().snapshot().counters;
        assert_eq!((counts.fns_compiled, counts.frontend_starts), (0, 0));
    }

    #[test]
    fn desktop_pool_rebuilds_an_unused_provisional_launch_callback() {
        isolated_test!(desktop_pool_rebuilds_an_unused_provisional_launch_callback);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] pub extern "C" fn notify() -> u64 { 73 }
            #[inline(never)] pub fn route(quit: bool) -> u64 { if quit { notify() } else { 42 } }
            pub extern "C" fn main() -> u64 { route(false) }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), desktop::WINDOW_HOST);
        let producer = cold.session.clone().unwrap();
        let session = cold.unit.session.clone();
        assert_eq!(cold.call(cold.main), 42);
        let notify = producer.recording.get().unwrap().image().unwrap().resident.callbacks[0];
        // SAFETY: the test pins this unit through speculative first-code preparation.
        unsafe { jit::stage_first_code(&mut *cold.unit, notify) };
        let image = call(Class::Program, || {
            let u = &mut cold.unit;
            let id = producer.recording.get().unwrap().image().unwrap().resident.callbacks[0];
            let spec = u.fns[id as usize].meta_mut().spec.as_mut().unwrap();
            Arc::get_mut(spec.held.as_mut().unwrap()).unwrap().pending.push(cold.main);
            let cache = u.cache.take();
            producer.prepare_callbacks(u);
            assert!(!u.fns[id as usize].is_compiled(), "detached cache must not consume the callback");
            u.cache = cache;
            producer.prepare_callbacks(u);
            assert!(u.fns[id as usize].is_compiled());
            assert!(!u.fns[id as usize].is_first_by_call(Ordering::Acquire));
            producer.finish_desktop(u).unwrap()
        });
        assert_eq!(producer.publish_desktop(image).unwrap(), 3);
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(out.callbacks[0]), 73);
        let counts = jit::jit_obs().snapshot().counters;
        assert_eq!((counts.fns_compiled, counts.frontend_starts), (0, 0));
    }

    #[test]
    fn desktop_pool_promotes_two_old_slots_and_preserves_a_reference() {
        isolated_test!(desktop_pool_promotes_two_old_slots_and_preserves_a_reference);
        use relax_pool_wire::TierRank;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), r#"#![no_std]
            #[inline(never)] pub extern "C" fn leaf() -> u64 { 8 }
            #[inline(never)] pub extern "C" fn left() -> u64 { leaf() + 1 }
            #[inline(never)] pub extern "C" fn right() -> u64 { leaf() + 2 }
            #[inline(never)] pub extern "C" fn other() -> u64 { 23 }
            pub extern "C" fn main() -> u64 { left() + right() + other() }
        "#).unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        let session = cold.unit.session.clone();
        assert_eq!(cold.call(cold.main), 42);
        let ids = call(Class::Program, || ["left", "right"].map(|name| {
            let d = crate::cache::tests::snapshot_def(&cold.unit, 0, name);
            cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
        }));
        let guard = cold.snapshot().unwrap();
        let first = call(Class::Program, || producer.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(producer.publish_desktop(first).unwrap(), 5);
        drop(guard);
        assert!(producer.state().recorded.is_some());
        let up = &mut *cold.unit as *mut Unit;
        for id in ids {
            // SAFETY: this test pins the running Unit through the build.
            assert!(unsafe { jit::compile_tier1(up, id) });
        }
        let guard = cold.snapshot().unwrap();
        let delta = call(Class::Program, || producer.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(delta.functions.len(), 2);
        let mut promoted: Vec<_> = delta.functions.iter().map(|f| f.sym).collect();
        assert_eq!(producer.publish_desktop(delta).unwrap(), 2);
        drop(guard);
        assert!(producer.state().recorded.is_some());
        // A later tail can change an unrelated family. The latest committed
        // image must keep both previous winners and their shared leaf.
        let other = call(Class::Program, || {
            let d = crate::cache::tests::snapshot_def(&cold.unit, 0, "other");
            cold.unit.fn_id(FnKey::Inst(d, Vec::new()))
        });
        // SAFETY: the same pinned Unit still owns the other slot.
        assert!(unsafe { jit::compile_tier1(up, other) });
        let guard = cold.snapshot().unwrap();
        let delta = call(Class::Program, || producer.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(delta.functions.len(), 1);
        promoted.push(delta.functions[0].sym);
        assert_eq!(producer.publish_desktop(delta).unwrap(), 1);
        drop(guard);
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        assert_eq!(boot.is_complete_o3().unwrap(), None, "O1 slots remain beside the promoted slots");
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 42);
        let bridge = warm.unit.hydrate.pool_bridge().unwrap();
        crate::pack::release_resident();
        let candidate = jit::pool_demand::prelink_candidates(bridge);
        assert!(candidate(u32::MAX).is_none());
        for sym in promoted {
            let slot = bridge.slot(sym).unwrap();
            assert_eq!(warm.unit.pool_verdict(slot).unwrap().rank, TierRank::O3Baseline);
            let obj = &bridge.installed(slot).unwrap().object;
            let record = obj.proof.record();
            let entry = obj.entry().unwrap();
            assert_eq!(candidate(slot), Some((sym, entry)));
            assert_eq!(entry.verdict, obj.verdict());
            let mut wrong = entry;
            wrong.locator.raw_offset ^= 1;
            assert!(crate::cache::pool_bind::Object::new(wrong, obj.proof.clone(), obj.exec_flags, Default::default()).is_err());
            let reloaded = crate::cache::pool_cert::CertRecord::open(&record.bytes, &entry.cert_digest).unwrap();
            assert_eq!(reloaded.summary_digest(), entry.dep_summary_digest);
            assert_eq!(reloaded, obj.proof);
        }
        assert_eq!(jit::jit_obs().snapshot().counters.fns_compiled, 0);
    }

    #[test]
    fn desktop_snapshot_keeps_a_concurrent_o3_promotion() {
        isolated_test!(desktop_snapshot_keeps_a_concurrent_o3_promotion);
        use relax_pool_wire::TierRank;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub extern \"C\" fn main() -> u64 { 42 }").unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let producer = cold.session.clone().unwrap();
        let session = cold.unit.session.clone();
        assert_eq!(cold.call(cold.main), 42);
        let guard = cold.snapshot().unwrap();
        let frozen = call(Class::Program, || producer.prepare_desktop(&cold.unit)).unwrap();
        let earlier = call(Class::Program, || producer.finish_desktop(&cold.unit)).unwrap();
        let up = &mut *cold.unit as *mut Unit;
        // SAFETY: this test pins the boxed Unit through the build.
        assert!(unsafe { jit::compile_tier1(up, cold.main) });
        call(Class::Program, || cold.unit.flush_cache_records());
        assert!(cold.snapshot().is_none());
        let first = frozen.finish().unwrap();
        assert_eq!(first.functions[0].stamped().unwrap().body.verdict.rank, TierRank::O1);
        assert_eq!(producer.publish_desktop(first).unwrap(), 1);
        // The background writer still owns its guard. A periodic caller may
        // skip, but the exit caller must retry the exact admission it lost.
        let mut active = Some(guard);
        let mut attempts = 0;
        let guard = call(Class::Program, || {
            let mut take = || producer.try_snapshot(cold.unit.cache.as_mut().unwrap());
            assert!(producer.snapshot_on_owner(false, &mut take).is_none());
            producer.snapshot_on_owner(true, || {
                attempts += 1;
                let result = take();
                if let Some(writer) = active.take() {
                    assert!(matches!(result, Err(WriteBusy)));
                    drop(writer);
                }
                result
            }).unwrap()
        });
        assert_eq!(attempts, 2);
        let delta = call(Class::Program, || producer.finish_desktop(&cold.unit)).unwrap();
        assert_eq!(delta.functions[0].stamped().unwrap().body.verdict.rank, TierRank::O3Baseline);
        let recorder = &producer.recording.get().unwrap().image().unwrap().resident.recorder;
        let refused = delta.functions[0].record().unwrap().object_id;
        assert_ne!(refused, delta.functions[0].object_id);
        let winners = |family, _| (family == delta.functions[0].family).then_some(delta.functions[0].object_id);
        assert_eq!(recorder.committed_objects(&delta.functions, &[refused], winners), 0);
        assert!(recorder.has_pending(), "a disputed upgrade remains dirty");
        let stamped = delta.functions[0].stamped().unwrap().body.object_id;
        assert_eq!(stamped, delta.functions[0].object_id);
        assert_eq!(recorder.committed_objects(&delta.functions, &[stamped], winners), 0);
        assert!(recorder.has_pending(), "a disputed stamped upgrade remains dirty");
        assert_eq!(producer.publish_desktop(delta).unwrap(), 1);
        drop(guard);
        assert!(cold.snapshot().is_none());
        call(Class::Program, || assert!(matches!(producer.try_snapshot(cold.unit.cache.as_mut().unwrap()), Ok(None))));
        assert_eq!(producer.publish_desktop(earlier).unwrap(), 0, "the newer O3 incumbent won without a refusal");
        assert_eq!(producer.stored(), 2);
        jit::jit_obs().reset();
        let boot = desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None).unwrap().unwrap();
        assert_eq!(boot.is_complete_o3().unwrap(), Some(1));
        let out = boot.launch(&session).unwrap();
        let mut warm = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(warm.call(warm.main), 42);
        assert_eq!(warm.unit.pool_verdict(warm.main).unwrap().rank, TierRank::O3Baseline);
        let counts = jit::jit_obs().snapshot().counters;
        assert_eq!((counts.mapped_o3_baseline, counts.linked_o3_baseline), (1, 1));
        assert_eq!(counts.fns_compiled, 0);
    }

    #[test]
    fn embedded_pool_private_child_records_its_reserved_roots_off_owner() {
        isolated_test!(embedded_pool_private_child_records_its_reserved_roots_off_owner);
        use crate::codegen_id::{self, TargetKeyOverride};
        use crate::jit::cache_target::MakepadOsTarget;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let mut graph = target.test_graph(&checkout.0, r#"#![no_std]
            pub extern "C" fn main(x: u64) -> u64 { child(x) }
            #[inline(never)] fn child(x: u64) -> u64 { x ^ 42 }
        "#);
        let u = &mut *graph.unit;
        let keys = TargetKeyOverride::for_prewarm(&u.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        u.cache_target_only = false;
        u.aux = true;
        u.tier1 = None;
        let main = crate::cache::tests::snapshot_def(u, 0, "main");
        let mut cache = Cache::open_pool_for_unit(u).unwrap();
        assert!(!crate::owner::is_owner());
        let recording = ResidentRecording::start(&mut cache, u, target.test_seal(), 0, main, Some((target, &[])), &[]).unwrap();
        u.set_cache(cache);
        let roots: Vec<_> = recording.startup_slots().collect();
        assert_eq!(roots, [0]);
        // SAFETY: this test exclusively owns the child until the walk joins.
        let (_, reached) = unsafe { jit::try_precompile_o3_parallel(u, &roots, 1, &|| Ok(false), &|_| {}) }.unwrap();
        assert_eq!(reached.len(), 2);
        let image = recording.snapshot_child(u).unwrap();
        assert_eq!(image.functions.len(), 2);
        // Only the roots start the child: its callee stays cold, linked on its demand.
        assert_eq!(image.recipe.cold.len(), 1);
        assert_eq!(image.recipe.entry, image.recipe.main);
        assert_eq!(image.recipe.startup_slots().collect::<std::collections::BTreeSet<_>>(), [0].into());
        assert!(image.recipe.startup.is_empty());
        image.checked_records().unwrap();
        codegen_id::set_target_key_override(old);
    }

    #[test]
    fn embedded_pool_fast_launch_heals_a_late_call_and_relaunches_o3() {
        isolated_test!(embedded_pool_fast_launch_heals_a_late_call_and_relaunches_o3);
        exercise_late_call(LateCall::Data, false);
    }

    #[test]
    fn embedded_pool_late_call_keeps_its_alternate_direct_call() {
        isolated_test!(embedded_pool_late_call_keeps_its_alternate_direct_call);
        exercise_late_call(LateCall::Alternate, false);
    }

    // The target image uses the Linux thread-pointer ABI.
    #[cfg(target_os = "linux")]
    #[test]
    fn embedded_pool_late_call_preserves_tls_order_and_adds_a_new_template() {
        isolated_test!(embedded_pool_late_call_preserves_tls_order_and_adds_a_new_template);
        exercise_late_call(LateCall::Tls, false);
    }

    #[test]
    fn embedded_pool_late_call_releases_baked_pointer_graph_after_promotion() {
        isolated_test!(embedded_pool_late_call_releases_baked_pointer_graph_after_promotion);
        exercise_late_call(LateCall::Alternate, true);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn embedded_pool_late_call_extends_baked_tls_after_promotion() {
        isolated_test!(embedded_pool_late_call_extends_baked_tls_after_promotion);
        exercise_late_call(LateCall::Tls, true);
    }

    /// The late function makes a trait object inside a constant. Its table is the launch image's,
    /// which names only `main` as a maker.
    #[test]
    fn embedded_pool_late_call_joins_the_makers_of_a_baked_vtable() {
        isolated_test!(embedded_pool_late_call_joins_the_makers_of_a_baked_vtable);
        exercise_late_call(LateCall::Vtable, true);
    }

    enum LateCall {
        Data,
        Alternate,
        Vtable,
        #[cfg(target_os = "linux")]
        Tls,
    }

    fn exercise_late_call(case: LateCall, release: bool) {
        let alternate = matches!(case, LateCall::Alternate);
        let vtable = matches!(case, LateCall::Vtable);
        let late_name = if alternate { "delayed" } else { "later" };
        let tls = match case {
            #[cfg(target_os = "linux")]
            LateCall::Tls => true,
            _ => false,
        };
        use crate::cache::{pool_index::{self, MappedAppPage}, pool_pack::IndexModel};
        use crate::codegen_id::{self, TargetKeyOverride};
        use crate::jit::{cache_target::MakepadOsTarget, pool_demand::ClosedReach, pool_link::{self, PoolHost, PoolLinkRequest}};
        use relax_pool_wire::{PoolLease, TierRank};
        use std::sync::RwLock;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let program = if tls {
            r#"#![no_std] #![feature(thread_local)]
            static mut TEXT: &[u8; 3] = b"ABC";
            #[thread_local] static mut FIRST: u64 = 0;
            #[thread_local] static mut SECOND: u64 = 0;
            #[thread_local] static mut LATE: u64 = 0;
            pub extern "C" fn main() -> u64 {
                unsafe { FIRST ^ (*(TEXT as *const [u8; 3] as *const u8) as u64 - 23) }
            }
            pub extern "C" fn early() -> u64 { unsafe { 17 ^ SECOND } }
            pub extern "C" fn later() -> u64 {
                unsafe { LATE ^ SECOND ^ FIRST ^ (*(TEXT as *const [u8; 3] as *const u8) as u64 + 8) }
            }
            "#
        } else if vtable {
            concat!("#![no_std]", unsizing_lang_items!(), r#"
            static mut TEXT: &[u8; 3] = b"ABC";
            static mut PRIVATE: &mut &mut u8 = &mut &mut 7;
            static mut HELD: usize = 0;
            static mut SEEN: [usize; 2] = [0; 2];
            pub trait Handler { fn answer(&self) -> u64; }
            pub struct Value(pub u64);
            impl Handler for Value { fn answer(&self) -> u64 { self.0 } }
            pub struct Held { pub handler: &'static dyn Handler }
            pub extern "C" fn main() -> u64 {
                unsafe {
                    let seen: &dyn Handler = &Value(5);
                    SEEN = *(&seen as *const &dyn Handler as *const [usize; 2]);
                    HELD = 1;
                    **PRIVATE = 8;
                    *(TEXT as *const [u8; 3] as *const u8) as u64 - 23
                }
            }
            pub extern "C" fn early() -> u64 { 17 }
            pub fn types(_: &Value, _: &'static dyn Handler) {}
            pub extern "C" fn later() -> u64 {
                let held: &'static Held = &Held { handler: &Value(25) };
                unsafe { HELD = held as *const Held as usize; }
                73
            }
            "#)
        } else {
            // No image reaches `strlen`, yet its export keys every family.
            r#"#![no_std]
            extern "C" { fn strlen(s: *const u8) -> usize; }
            static mut TEXT: &[u8; 3] = b"ABC";
            static mut PRIVATE: &mut &mut u8 = &mut &mut 7;
            pub extern "C" fn main() -> u64 {
                unsafe {
                    let initial = **PRIVATE;
                    **PRIVATE = 8;
                    *(TEXT as *const [u8; 3] as *const u8) as u64 - 16 - initial as u64
                }
            }
            pub extern "C" fn early() -> u64 { 17 }
            pub extern "C" fn later() -> u64 {
                unsafe { *(TEXT as *const [u8; 3] as *const u8) as u64 + **PRIVATE as u64 }
            }
            #[inline(never)] fn other(x: u64) -> u64 { x + 14 }
            pub extern "C" fn delayed() -> u64 {
                unsafe {
                    let x = *(TEXT as *const [u8; 3] as *const u8) as u64;
                    if **PRIVATE == 7 { other(x) } else { x + **PRIVATE as u64 }
                }
            }
            "#
        };
        let mut graph = target.test_graph(&checkout.0, program);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        if release { seal.key.profile_digest = crate::cache::pool_publish::release_profile(); }
        // Only a live receiver takes the image's vtables for its own (as `lease_session` makes it).
        let session = if vtable {
            let mut live = crate::Session { options: session.options.clone(), runtime: session.runtime.clone() };
            live.options.live = true;
            Arc::new(live)
        } else { session };
        let dispatch_abi = codegen_id::pool_abi().0;
        assert_ne!(seal.abi, dispatch_abi);
        let root = checkout.0.join("code");
        #[cfg(feature = "makepados")]
        let (publisher, sequence) = crate::store::pool_pal::test_publisher(&root);
        #[cfg(not(feature = "makepados"))]
        let (publisher, sequence) = {
            let pool = crate::store::desktop_pool(&root).unwrap();
            let seq = pool.source_sequence();
            (pool, seq)
        };
        let source = SourceFence { sequence, seal: seal.source_seal };
        let request = || PublishRequest { source, overlay_gen: 0, attempts: 2, cancel: &NeverCancel };
        let u = &mut *graph.unit;
        u.cache_target_only = false;
        let recording = call(Class::Program, || {
            let main = crate::cache::tests::snapshot_def(u, 0, "main");
            let mut cache = Cache::open_pool_for_unit(u).unwrap();
            let recording = ResidentRecording::start(&mut cache, u, seal, 0, main, Some((target, &[])), &[]).unwrap();
            u.set_cache(cache);
            let early = crate::cache::tests::snapshot_def(u, 0, "early");
            for def in [main, early] {
                let id = u.fn_id(FnKey::Inst(def, vec![]));
                // SAFETY: this test pins the cold unit and holds the owner.
                unsafe { jit::compile_slot(u, id); }
                u.fns[id as usize].set_first_by_call(true, std::sync::atomic::Ordering::Release);
            }
            assert_eq!(u.start_order.len(), 2);
            jit::ORDER_PRESENT_LEN.store(u.start_order.len(), std::sync::atomic::Ordering::Release);
            recording
        });
        // SAFETY: the cold unit stays pinned until the writer finishes.
        let image = unsafe { recording.snapshot(u) }.unwrap();
        // SAFETY: the cold unit stays pinned while the writer reclaims scratch.
        unsafe { jit::reclaim_for_prewarm(u); }
        assert_eq!(image.functions.len(), 2);
        // A newly called body reads the same pointer-bearing static
        // after attachment. Both the initializer and its literal must
        // keep the cold record's identity through placement and recapture.
        let initial: Vec<_> = image.data.iter().map(|(bytes, _)| bytes.clone()).collect();
        assert!(initial.len() >= 2);
        // Keep the same cold records in a canonical-only generation. A
        // receiver must still boot this image and upgrade it in place.
        let prior = crate::store::desktop_pool(&checkout.0.join("prior")).unwrap();
        let prior_source = SourceFence { sequence: prior.source_sequence(), ..source };
        let prior_request = || PublishRequest { source: prior_source, ..request() };
        image.publish_canonical(&prior, prior_request());
        let first = recording.publish(image, &publisher, request()).unwrap();
        assert_eq!(first.selector.current.generation, 1);
        let cold_pin = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        let mut other = seal;
        other.abi.0[0] ^= 1;
        assert!(recording.recorder.with_selection(&cold_pin, &other, |_, _| ()).is_none());
        for _ in 0..2 {
            let count = recording.recorder.with_selection(&cold_pin, &seal, |model, app| {
                let nested = recording.recorder.with_selection(&cold_pin, &seal, |inner, _| std::ptr::eq(model, inner));
                assert_eq!(nested, Some(true));
                assert_eq!(app.recipe.seal, seal);
                model.functions.len()
            });
            assert!(count.is_some_and(|n| n >= 2));
        }
        // SAFETY: the cold writer has joined. No caller or tier worker
        // retains the cold runtime when the next boot takes ownership.
        unsafe { jit::clear_runtime_unit_for_test(u); }
        drop(graph);
        let facts = Arc::new(AppFactEnv::new(&seal, dispatch_abi).unwrap());
        let abi_flags = target.pool_features();
        let host = PoolHost::for_receiver(&seal, dispatch_abi, abi_flags, &[]).unwrap();
        let obs = jit::jit_obs();
        let demand = || jit::PoolDemandRequest { facts: facts.clone(), abi_flags,
            reach: ClosedReach::default(), cancel: Arc::default() };
        let link = |source| PoolLinkRequest { session: &session, seal, source,
            current: Arc::new(RwLock::new(source)), dispatch_abi, routes_allocator: false,
            host: &host, facts: &*facts, callbacks: &[], workers: 2, cancel: &NeverCancel, slabs: None };
        let prior_launch = |paged| {
            let pin = PoolGenerationLease::pin(prior.clone()).unwrap().unwrap();
            let entries = pin.desktop_pages(seal.key.app_id_digest).unwrap();
            let page = MappedAppPage::open(&pin, &entries[0], &NeverCancel).unwrap();
            assert_eq!(page.fast_link(), paged);
            let stale = pool_link::launch_paged_if(&pin, &link(prior_source), demand(), || Ok(()), || false);
            assert!(matches!(&stale, Err(pool_link::PoolLinkError::AppSealMismatch)), "paged={paged}: {:?}", stale.err());
            let (out, ()) = pool_link::launch_paged(&pin, &link(prior_source), demand(), || Ok(())).unwrap();
            let mut run = Run { unit: out.unit, main: out.main, session: None };
            assert_eq!(run.call(run.main), 42);
            assert_eq!(run.unit.hydrate.state(), jit::HydrateState::Deferred);
            if paged {
                let early = run.unit.observed_startup().iter().copied().find(|&id| id != run.main).unwrap();
                assert!(!run.unit.fns[early as usize].is_compiled());
                let row = page.fast_cold_row(early).unwrap();
                assert!(row.code_len > 0 && row.code_align.is_power_of_two(), "incumbent lost its layout on migration");
                assert!(page.fast_startup_fns().unwrap().iter().any(|hint| hint.unwrap().slot_id == run.main));
                // SAFETY: this test pins the unit until the prelink task returns.
                let task = unsafe { jit::pool_demand::prepare_prelink(&mut *run.unit, jit::pool_demand::PrelinkOrder::Observed) }.unwrap();
                let gate = run.unit.hydrate.clone();
                gate.request(jit::HydrateDemand::Host);
                gate.set_progress(1, "Restoring");
                task();
                assert_eq!(gate.state(), jit::HydrateState::Hydrating);
                assert!(gate.pool_bridge().unwrap().installed(early).is_some());
                assert_eq!(run.call(early), 17);
            }
            run.end();
        };
        prior_launch(false);
        let launch = |generation, rank| {
            let pin = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
            assert_eq!(pin.selector().current.generation, generation);
            let entries = pin.desktop_pages(seal.key.app_id_digest).unwrap();
            let (main, early, later) = if release {
                use relax_pool_wire::{index::{Binding, Selection}, PoolFile, PoolFileKind, PoolReader};
                let entry = &entries[0];
                let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
                let bytes = pin.map_file(&pin, file).unwrap().unwrap();
                let page = pool_index::MappedImage::open(&bytes, entry).unwrap();
                let launch = page.launch().unwrap();
                assert_eq!(launch.head.seal, seal);
                let row = page.row(launch.roots.get(1).unwrap()).unwrap();
                let verdict = row.verdict().unwrap();
                assert_eq!(verdict.rank, rank);
                let main = Binding { symbol: row.sym, identity_off: 0, identity_len: 0, fn_code_key: row.family, mode: verdict.mode,
                    selected: Some(Selection { cert_digest: row.cert_digest, object_id: row.object_id }) };
                let find = |name| (0..page.total_syms()).find(|&id| page.name(&page.row(id).unwrap()).unwrap().ends_with(name));
                (main, find("early").unwrap(), find(late_name))
            } else {
                let page = MappedAppPage::open(&pin, &entries[0], &NeverCancel).unwrap();
                assert!(page.fast_link() && page.mapped_tables().is_some());
                let header = page.fast_launch().unwrap().header;
                assert!(header.bindings >= header.total_syms);
                page.fast_bindings().unwrap().check_direct_count(header.total_syms).unwrap();
                assert_eq!(page.fast_startup_fns().unwrap().len(), header.startup_fns as usize);
                assert_eq!(page.fast_data_plan().unwrap().len(), header.data_items as usize);
                let mut bytes = pool_index::IndexBytes::default();
                let index = bytes.open_election(&pin, &seal, &NeverCancel).unwrap().unwrap();
                let app = index.app(seal.key).unwrap();
                let main = index.binding(&app, index.recipe(&app).unwrap().main).unwrap();
                let mut canonical = pool_index::IndexBytes::default();
                let original = pool_index::open_app(&pin, &pin, pin.selector().current, &seal, &mut canonical, &NeverCancel).unwrap().unwrap();
                assert_eq!(original.binding(&app, original.recipe(&app).unwrap().main).unwrap(), main);
                let model = IndexModel::decode(&original).unwrap();
                assert_eq!(IndexModel::decode(&index).unwrap(), model);
                assert_eq!(IndexModel::decode(&page.open_cold_index(&NeverCancel).unwrap()).unwrap(), model);
                let slot = page.fast_launch().unwrap().roots.get(1).unwrap();
                let row = page.fast_cold_row(slot).unwrap();
                assert_eq!(row.family, main.fn_code_key);
                assert_eq!(row.object_id, main.selected.unwrap().object_id);
                assert_eq!(row.verdict().unwrap().rank, rank);
                assert_eq!(row.proof_off, 0, "the entry proof precedes cold winners");
                let early = (0..header.total_syms).find(|&id| page.fast_name(id).unwrap().ends_with("early")).unwrap();
                assert_eq!(page.fast_cold_row(early).unwrap().proof_off, u64::from(row.proof_len));
                let later = (0..header.total_syms).find(|&id| page.fast_name(id).unwrap().ends_with(late_name));
                (main, early, later)
            };
            assert_eq!(later.is_some(), generation > 1);
            let mut req = link(source);
            req.dispatch_abi = seal.abi;
            assert!(matches!(pool_link::launch_paged(&pin, &req, demand(), || Ok(())), Err(pool_link::PoolLinkError::AppSealMismatch)));
            req.dispatch_abi = dispatch_abi;
            obs.reset();
            let (out, ()) = pool_link::launch_paged(&pin, &req, demand(), || Ok(())).unwrap();
            let mut run = Run { unit: out.unit, main: out.main, session: None };
            assert_eq!(run.unit.hydrate.state(), jit::HydrateState::Deferred);
            if !tls {
                let images = run.unit.hydrate.pool_bridge().unwrap().boot.storage.images.as_ref().unwrap();
                let base = run.unit.syms.dom0();
                assert!(images.images().filter(|(domain, _, image)| *domain == Some(0) && if release {
                    image.address > base && image.address + image.size <= base + (1 << 32)
                } else { run.unit.syms.rw_sym_at(image.address).is_some() }).count() >= 2,
                    "both promoted initializers must have private storage");
            }
            assert_eq!(run.unit.observed_startup_len, 2);
            assert!(!run.unit.fns[early as usize].is_compiled());
            // SAFETY: the test owns this unit and joins all prelink workers before it can move.
            let task = unsafe { jit::pool_demand::prepare_prelink(&mut *run.unit, jit::pool_demand::PrelinkOrder::Observed) }.unwrap();
            task();
            assert!(run.unit.fns[early as usize].is_compiled());
            assert_eq!(run.call(early), 17);
            if alternate && generation > 1 {
                // Before main changes PRIVATE the late call takes the
                // direct alternative that did not run on the first boot.
                assert_eq!(run.call(later.unwrap()), 79);
            }
            assert_eq!(run.call(run.main), 42);
            assert_eq!(run.unit.pool_verdict(run.main).unwrap().rank, rank);
            if generation > 1 {
                assert_eq!(run.call(later.expect("healed call in mapped name table")), 73);
            }
            let snap = obs.snapshot();
            let counts = snap.counters;
            assert_eq!((counts.frontend_starts, counts.genuine_misses, counts.fns_compiled), (0, 0, 0));
            assert_eq!(snap.timing_ms(jit::ObsTiming::Hydrate), 0.0);
            eprintln!("generation {generation} linked in {:.3} ms, activated in {:.3} ms",
                snap.timing_ms(jit::ObsTiming::Link), snap.timing_ms(jit::ObsTiming::Activate));
            (run, main)
        };
        let (mut warm, main) = launch(1, TierRank::O1);
        jit::relax_first_present();
        let attach = |u: &mut Unit| {
            let gate = u.hydrate.clone();
            gate.request(jit::HydrateDemand::Host);
            let mut prog = Program::new(&session);
            prog.load_crate("pool_graph", checkout.0.join("graph.rs").to_str().unwrap(), 2021,
                crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let ids = front_ids_for_program(&gate, &prog, Anchors::current(&crate::std_dir())).unwrap();
            let stage = Unit::stage_pool_front(&gate, prog, tcx, 0, vec![], ids).unwrap();
            let mut cache = Cache::open_pool_only(&stage).unwrap();
            let recorder = cache.resume_embedded(&stage, target, &[]).unwrap();
            // SAFETY: one hydrator, with the live unit pinned across all owner turns.
            unsafe { Unit::attach_pool_front_with_cache(u, stage, Some(cache), |_| {}).unwrap(); }
            recorder
        };
        let recorder = attach(&mut warm.unit);
        let up = &mut *warm.unit as *mut Unit;
        // Both makers of the one table, each bound as an edit binds it.
        let check_makers = |mut run: Run| {
            if vtable {
                let _recorder = attach(&mut run.unit);
                let makers: Vec<_> = run.unit.vtable_makers.lock().unwrap().values().cloned().collect();
                let [makers] = &makers[..] else { panic!("one table: {makers:?}") };
                let mut names: Vec<_> = makers.iter().map(|&id| run.unit.fns[id as usize].name().rsplit("::").next().unwrap().to_string()).collect();
                names.sort_unstable();
                assert_eq!(names, ["later", "main"]);
                for &id in makers {
                    call(Class::Program, || crate::reload::bind_installed(&mut run.unit, id)).unwrap();
                }
            }
            run.end();
        };
        let late = call(Class::Program, || {
            let d = crate::cache::tests::snapshot_def(&warm.unit, 0, late_name);
            if vtable {
                // A lowering makes a table of its own. Have this one name the image's.
                let u = &warm.unit;
                let sig = u.tcx.fn_sig(&u.prog, crate::cache::tests::snapshot_def(u, 0, "types")).unwrap();
                let [src, dy] = [0, 1].map(|i| {
                    let crate::types::TyKind::Ref(_, t, _) = *u.tcx.tys.kind(sig.params(&u.tcx.tys)[i]) else { panic!("no reference") };
                    u.tcx.tys.erase_regions(t)
                });
                let bridge = u.hydrate.pool_bridge().unwrap();
                let at = bridge.boot.storage.images.as_ref().unwrap().images().find(|(_, _, image)| u.syms.is_vtable(image.address)).unwrap().2.address;
                assert_eq!(u.vtables.insert_first((src, dy), at), at);
            }
            warm.unit.fn_id(FnKey::Inst(d, vec![]))
        });
        // SAFETY: the same resident stays pinned through both calls.
        let calls = || unsafe { jit::pool_call_count(up) };
        let before = calls();
        assert_eq!(warm.call(late), 73);
        assert_eq!(warm.call(late), 73);
        assert_eq!(calls(), before + 1);
        if alternate {
            // SAFETY: the same private unit is pinned until the writer joins.
            let limited = unsafe { recorder.post_miss_snapshot(up, 1, &|_, _| true) }.unwrap().unwrap();
            assert_eq!(limited.functions.len(), 1);
            let body = limited.functions[0].record().unwrap();
            assert!(body.relocs.iter().any(|r| matches!(r.role, relax_pool_wire::RelocRole::Call
                | relax_pool_wire::RelocRole::Body | relax_pool_wire::RelocRole::Slot)),
                "with room for only one entry, keep the caller that actually ran");
        }
        let publish = |expected| {
            // SAFETY: the unit outlives the writer and its background drain.
            let mut delta = unsafe {
                let first = recorder.post_miss_snapshot(up, 2048, &|_, _| true).unwrap();
                if expected == 2 { first.unwrap() } else {
                    assert!(first.is_none(), "an upgrade is not a new first call");
                    recorder.prewarm_snapshot(up, 1, &|_, _| true).unwrap().unwrap()
                }
            };
            if alternate && expected == 2 {
                assert_eq!(delta.verdicts().len(), 2, "both the late call and its other branch");
            } else {
                assert_eq!(delta.verdicts().len(), 1);
            }
            if expected == 3 {
                assert_eq!(delta.functions[0].family, main.fn_code_key, "the resumed recorder keys the cold family");
            }
            if expected == 2 {
                if tls {
                    assert!(initial.len() >= 4);
                    if release {
                        assert_eq!(delta.data.len(), 1);
                        assert_eq!(delta.checked.baked.len(), 3);
                    } else {
                        assert_eq!(delta.data.len(), initial.len() + 1);
                        for bytes in &initial { assert!(delta.data.iter().any(|(b, _)| b == bytes)); }
                    }
                    // A second name for the same TLS template cannot become
                    // the selected generation, even with a valid symbol id.
                    use crate::cache::{pool_capture, pool_data::PoolSymDesc, pool_pack::PoolOpError};
                    use pool_link::dictionary;
                    let conflict = delta.bindings.iter().find_map(|b| {
                        let id = relax_pool_wire::index::Identity::decode(&b.identity).unwrap();
                        if id.tag != dictionary::SYMBOL { return None; }
                        let PoolSymDesc::ThreadLocal(mut t) = PoolSymDesc::decode(id.payload).unwrap() else { return None };
                        // Resident and new templates alike keep their definition order.
                        assert_eq!(t.order, 1 << 63 | u64::from_le_bytes(t.def.0[..8].try_into().unwrap()));
                        // A dense order is a valid layout that names the same template twice.
                        t.order = 3;
                        let desc = PoolSymDesc::ThreadLocal(t);
                        let mut bytes = Vec::new();
                        desc.encode(&mut bytes).unwrap();
                        let key = pool_capture::sym_desc_id(&desc).unwrap();
                        let mut row = b.clone();
                        row.identity = dictionary::row(dictionary::SYMBOL, key, &bytes).unwrap().into();
                        Some(row)
                    }).unwrap();
                    delta.bindings.push(conflict);
                    let bad = recorder.publish_delta(&delta, &publisher, request());
                    assert!(matches!(bad, PublishOutcome::Failed { error: PoolOpError::Wire(
                        relax_pool_wire::WireError::Invalid { field: "duplicate TLS storage" }), committed: None }), "{bad:?}");
                    assert!(recorder.has_pending());
                    let unchanged = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
                    assert_eq!(unchanged.selector(), cold_pin.selector());
                    delta.bindings.pop();
                } else if release {
                    // (the constant that holds the trait object, and the value behind that)
                    assert_eq!(delta.data.len(), if vtable { 2 } else { 0 });
                    assert_eq!(delta.checked.makers.values().map(Vec::len).collect::<Vec<_>>(), if vtable { vec![1] } else { vec![] });
                    assert_eq!(delta.checked.baked.len(), 2);
                } else {
                    assert_eq!(delta.data.len(), initial.len());
                    for (bytes, _) in &delta.data { assert!(initial.contains(bytes), "recaptured initializer changed"); }
                }
                if release {
                    let (&id, &original) = delta.checked.baked.iter().next().unwrap();
                    delta.checked.baked.get_mut(&id).unwrap().row.init_digest.0[0] ^= 1;
                    let moved = recorder.publish_delta(&delta, &publisher, request());
                    assert!(matches!(moved, PublishOutcome::Failed { error: crate::cache::pool_pack::PoolOpError::SourceMoved,
                        committed: None }), "{moved:?}");
                    assert!(recorder.has_pending());
                    let unchanged = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
                    assert_eq!(unchanged.selector(), cold_pin.selector());
                    delta.checked.baked.insert(id, original);
                }
                let upgraded = prior.publish_delta(prior_request(), &delta, &mut None);
                if release {
                    assert!(matches!(upgraded, PublishOutcome::Failed { error: crate::cache::pool_pack::PoolOpError::SourceMoved,
                        committed: None }), "{upgraded:?}");
                    prior_launch(false);
                } else {
                    assert!(matches!(upgraded, PublishOutcome::Committed(_)), "{upgraded:?}");
                    prior_launch(true);
                }
            }
            let mut stale = request();
            stale.source.sequence += 1;
            assert!(!matches!(recorder.publish_delta(&delta, &publisher, stale), PublishOutcome::Committed(_)));
            assert!(recorder.has_pending());
            if expected == 2 {
                let pages = cold_pin.desktop_pages(seal.key.app_id_digest).unwrap();
                let page = (!release).then(|| MappedAppPage::open(&cold_pin, &pages[0], &NeverCancel).unwrap());
                jit::set_upgrade_probes(|| false, || 0);
                if let Some(page) = &page {
                    assert!(matches!(page.open_cold_index(&NeverCancel),
                        Err(crate::cache::pool_pack::PoolOpError::Pool(relax_pool_wire::PoolError::NoSpace))));
                }
                let full = recorder.publish_delta(&delta, &publisher, request());
                assert!(matches!(full, PublishOutcome::Failed { committed: None,
                    error: crate::cache::pool_pack::PoolOpError::Pool(relax_pool_wire::PoolError::NoSpace) }), "{full:?}");
                assert!(recorder.has_pending());
                let unchanged = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
                assert_eq!(unchanged.selector(), cold_pin.selector());
                jit::set_upgrade_probes(|| false, || u64::MAX);
                if let Some(page) = page {
                    let index = page.open_cold_index(&NeverCancel).unwrap();
                    assert_eq!(index.recipe(&index.app(seal.key).unwrap()).unwrap().seal, seal);
                } else {
                    let selected = pool_index::open_image_launch(&cold_pin, &cold_pin, &pages[0], &NeverCancel).unwrap().unwrap();
                    assert_eq!(selected.launch.seal, seal);
                }
            }
            let result = recorder.publish_delta(&delta, &publisher, request());
            let PublishOutcome::Committed(done) = result else { panic!("failed to publish generation {expected}: {result:?}") };
            assert_eq!(done.selector.current.generation, expected);
            assert!(done.report.refused.is_empty());
            assert!(!recorder.has_pending());
            let pin = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
            assert!(recorder.with_selection(&cold_pin, &seal, |_, _| ()).is_none());
            assert!(recording.recorder.with_selection(&pin, &seal, |_, _| ()).is_none());
            assert_eq!(recorder.with_selection(&pin, &seal, |_, app| app.recipe.seal), Some(seal));
        };
        publish(2);
        check_makers(launch(2, TierRank::O1).0);
        jit::set_upgrade_limits(jit::UpgradeLimits { min_free_ram_bytes: 0, ..Default::default() });
        // SAFETY: all workers join before this test clears the runtime pointer.
        unsafe {
            jit::set_runtime_unit(up);
            let roots = recorder.prewarm_slots(up, &[main], &|| Ok(false)).unwrap();
            assert_eq!(roots, [warm.main]);
            // A full front may compile a first call even when the pinned
            // page already has a body. Its upgrade belongs in the tier turn.
            if alternate { (&*up).fns[warm.main as usize].set_first_by_call(true, Ordering::Release); }
            let report = jit::prewarm_selected_o3(up, roots, 1, &|| Ok(false)).unwrap();
            assert_eq!(report.visited, 1);
            assert_eq!(report.compiled_o3, 1, "{report:?}");
            jit::clear_runtime_unit_for_test(up);
        }
        if alternate {
            // Recover from the mapped page when the lower tiers have
            // already returned the writer's only in-memory election.
            recorder.release_publication();
            let pin = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
            assert!(recorder.with_selection(&pin, &seal, |_, _| ()).is_none());
        }
        publish(3);
        let pin = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        // A low-memory release during planning must survive the reader.
        let held = recorder.with_selection(&pin, &seal, |_, app| {
            recorder.release_publication();
            assert!(recorder.with_selection(&pin, &seal, |_, _| ()).is_none());
            app.recipe.seal
        });
        assert_eq!(held, Some(seal));
        assert!(recorder.with_selection(&pin, &seal, |_, _| ()).is_none());
        drop(pin);
        warm.end();
        let last = launch(3, TierRank::O3Baseline).0;
        let counts = obs.snapshot().counters;
        check_makers(last);
        assert!(counts.mapped_o3_baseline > 0 && counts.linked_o3_baseline > 0);
        codegen_id::set_target_key_override(old);
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    #[test]
    fn pool_explicit_prewarm_defers_the_front_and_persists_o3() {
        isolated_test!(pool_explicit_prewarm_defers_the_front_and_persists_o3);
        use crate::cache::pool_index;
        use relax_pool_wire::{PoolLease, TierRank};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        std::fs::write(checkout.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub extern \"C\" fn main() -> u64 { 42 }").unwrap();
        let mut cold = launch_with(&checkout, Mode::On, Some(Default::default()), 0);
        let session = cold.unit.session.clone();
        let producer = cold.session.clone().unwrap();
        assert_eq!(cold.call(cold.main), 42);
        let image = call(Class::Program, || {
            cold.unit.flush_cache_records();
            producer.finish_desktop(&cold.unit).unwrap()
        });
        assert_eq!(producer.publish_desktop(image).unwrap(), 1);
        let find = || desktop::Candidate::find(checkout.path(), "pool_desktop_run", &[], &session, false, None)
            .unwrap().unwrap();
        let binding = |boot: &desktop::Candidate| {
            let lease = &*boot.lease;
            let mut bytes = pool_index::IndexBytes::default();
            let index = pool_index::open_app(lease, lease, lease.selector().current, &boot.seal, &mut bytes, &NeverCancel)
                .unwrap().unwrap();
            let app = index.app(boot.seal.key).unwrap();
            let b = index.binding(&app, index.recipe(&app).unwrap().main).unwrap();
            let f = index.lookup_function(b.fn_code_key, b.selected.unwrap().cert_digest).unwrap();
            (b, f.verdict.rank)
        };
        let obs = jit::jit_obs();
        obs.reset();
        let boot = find();
        let (before, rank) = binding(&boot);
        assert_eq!(rank, TierRank::O1);
        let mut out = boot.launch(&session).unwrap();
        let gate = out.unit.hydrate.clone();
        let up = &mut *out.unit as *mut Unit;
        // SAFETY: this isolated test holds the boxed Unit throughout the walk.
        unsafe { jit::set_runtime_unit(up); }
        jit::relax_first_present();
        assert_eq!(gate.state(), jit::HydrateState::Deferred);
        assert_eq!(obs.snapshot().counters.frontend_starts, 0);

        // The device's explicit request attaches the same sparse front and
        // proposes a bounded promotion against the authenticated boot recipe.
        // SAFETY: the Unit stays pinned and the owner performs publication.
        let live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
        assert_eq!(obs.snapshot().counters.frontend_starts, 1);
        let recorder = &live.upgrade.get().unwrap().recorder;
        // SAFETY: this test pins the running Unit for all prewarm turns.
        let roots = unsafe { recorder.prewarm_slots(up, &[before], &|| Ok(false)) }.unwrap();
        assert_eq!(roots, [out.main]);
        let promote = |key: relax_pool_wire::Digest32, verdict: relax_pool_wire::TierVerdict| key == before.fn_code_key && verdict.rank == TierRank::O3Baseline;
        // SAFETY: the isolated test pins the running Unit throughout each drain.
        assert_eq!(unsafe { recorder.prewarm_ready(up, 1, &promote) }, Ok(0));
        jit::set_upgrade_limits(jit::UpgradeLimits { min_free_ram_bytes: 0, ..Default::default() });
        // SAFETY: the walk joins before the test releases the runtime pointer.
        let (report, _) = unsafe { jit::try_precompile_o3_parallel(up, &roots, 1, &|| Ok(false), &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 1, "{report:?}");
        // the built upgrade is counted, and still there for the snapshot
        // SAFETY: both drains finish before the pinned Unit is released.
        assert_eq!(unsafe { recorder.prewarm_ready(up, 1, &promote) }, Ok(1));
        let image = unsafe { recorder.prewarm_snapshot(up, 1, &promote) }.unwrap().unwrap();
        assert_eq!(live.publish_desktop(image).unwrap(), 1);
        // SAFETY: no worker retains this pointer after the walk.
        unsafe { jit::clear_runtime_unit_for_test(up); }
        obs.reset();
        let next = find();
        assert_eq!(binding(&next).1, TierRank::O3Baseline);
        let out = next.launch(&session).unwrap();
        let mut again = Run { unit: out.unit, main: out.main, session: None };
        assert_eq!(again.call(again.main), 42);
        assert_eq!(again.unit.pool_verdict(again.main).unwrap().rank, TierRank::O3Baseline);
        let counts = obs.snapshot().counters;
        assert_eq!((counts.mapped_o3_baseline, counts.linked_o3_baseline), (1, 1));
        assert_eq!(counts.frontend_starts, 0);
    }

    #[test]
    fn a_deferred_live_write_cannot_refresh_a_stale_source_proof() {
        isolated_test!(a_deferred_live_write_cannot_refresh_a_stale_source_proof);
        use relax_pool_wire::PoolReader;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub fn main() -> u64 { 7 }").unwrap();
        let mut run = launch(&checkout, Mode::On);
        assert_eq!(run.main().0, 7);
        let mut write = run.snapshot().unwrap();
        let publisher = write.session.publisher.clone();
        publisher.note_source_mutation();
        assert_eq!(write.store().unwrap_err(), PoolOpError::SourceMoved.to_string());
        drop(write);
        assert_eq!(run.snapshot().unwrap().store().unwrap_err(), PoolOpError::SourceMoved.to_string());
        assert!(publisher.pin_generation().unwrap().is_none());
        run.end();
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    #[test]
    fn frontend_attach_uses_the_boot_generation_after_retirement() {
        isolated_test!(frontend_attach_uses_the_boot_generation_after_retirement);
        use relax_pool_wire::{PoolFileKind, PoolLease, PoolReader};
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub fn main() -> u64 { 7 }").unwrap();
        let mut run = launch(&checkout, Mode::On);
        assert_eq!(run.main().0, 7);
        assert_eq!(run.store(), Some(1));
        let session = run.session.as_ref().unwrap();
        let publisher = &session.publisher;
        let boot = Arc::new(PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap());
        let root = PoolFile { kind: PoolFileKind::Index, id: boot.selector().current.index_id };
        assert!(matches!(publisher.retire_app(session.request(), session.key), PublishOutcome::Committed(_)));
        assert!(matches!(publisher.retire_previous(session.request()), PublishOutcome::Committed(Some(_))));
        session.sweep().unwrap();
        let latest = PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        assert_ne!(boot.selector(), latest.selector());
        assert!(matches!(boot.file_len(&latest, root), Err(PoolError::Wire(_))));
        assert!(open_stores(publisher, session.key, session.env, &session.ledger).unwrap().is_none());
        let from = OpenFrom::from_boot(&run.unit.prog, &run.unit.tcx, &[], None);
        let mut cache = Cache::open_from(&from, Mode::On, checkout.0.join("attached"), None).unwrap();
        let flags = host_abi_flags(&run.unit.session.options);
        let source = SourceFence { sequence: 0, seal: Digest32([9; 32]) };
        let attached = LivePoolSession::attach_leased(&mut cache, boot, session.key, flags, Arc::new(|| (0, 0)), source, 0);
        assert_eq!(attached.request().source, source);
        assert!(Arc::ptr_eq(&attached.publisher, publisher));
        assert!(cache.live.stores.as_ref().unwrap().own().unwrap().rows_held() > 0);
        run.end();
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    /// A start links every stored function an edit does not reach, and compiles each one it does:
    /// also those whose own text is as it was.
    #[test]
    fn an_edit_compiles_what_it_reaches_and_its_undo_nothing() {
        isolated_test!(an_edit_compiles_what_it_reaches_and_its_undo_nothing);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        let launch = |source: &str| {
            std::fs::write(checkout.0.join("main.rs"), source).unwrap();
            super::tests::launch(&checkout, Mode::On)
        };
        // G-ALLOWLIST: an edit's restarts leave only PoolV2 and CodeDB files.
        let allowlisted = |phase: &str| {
            let outside = super::persisted_outside_allowlist(&checkout.0, &["main.rs"]);
            assert!(outside.is_empty(), "{phase}: persisted outside PoolV2 and CodeDB: {outside:?}");
            let c = jit::jit_obs().snapshot().counters;
            assert_eq!((c.legacy_reads, c.legacy_mappings, c.legacy_writes), (0, 0, 0), "{phase}");
        };
        let mut first = launch(SOURCE);
        let (value, built) = first.main();
        assert_eq!((value, built.len()), (VALUE, 10), "{built:?}");
        assert_eq!(first.store(), Some(10));
        assert_eq!(first.store(), None, "nothing new");
        first.end();
        allowlisted("cold");
        // (the edit, the value with it, a function it reaches)
        let edits = [
            ("v ^ 0x1 }", "v ^ 0x2 }", 0x112312, "callee"),
            ("v ^ 0x10 }", "v ^ 0x20 }", 0x112321, "inlines"),
            ("Pair { a: u32, b: u64 }", "Pair { b: u64, a: u32 }", VALUE, "reads"),
            ("$v << 1", "$v << 2", 0x114311, "expands"),
            ("MASK: u64 = 0x100000", "MASK: u64 = 0x200000", 0x212311, "masks"),
        ];
        for (from, to, value, reached) in edits {
            assert_eq!(SOURCE.matches(from).count(), 1);
            let mut run = launch(&SOURCE.replace(from, to));
            let (got, built) = run.main();
            assert_eq!(got, value, "{to}: {built:?}");
            assert!(built.iter().any(|f| f == reached) && !built.iter().any(|f| f == "apart") && built.len() < 4, "{to}: {built:?}");
            assert_eq!(run.store(), Some(built.len()));
            run.end();
            allowlisted(reached);
        }
        // every state of the source has its code now
        for (source, value) in std::iter::once((SOURCE.to_string(), VALUE)).chain(edits.map(|(from, to, value, _)| (SOURCE.replace(from, to), value))) {
            let mut run = launch(&source);
            assert_eq!(run.main(), (value, vec![]), "{source}");
            assert_eq!(run.store(), None);
            run.end();
        }
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    /// A file a macro includes is an input of the code made with it: each content has its code, and
    /// a run links that of the one it finds, from the store and from a startup image.
    #[test]
    fn an_included_file_tells_its_code_apart() {
        isolated_test!(an_included_file_tells_its_code_apart);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub fn main() -> u64 { include_bytes!(\"note.txt\")[0] as u64 }").unwrap();
        // the build of each content: the key, which, and its tier
        let mut builds = std::collections::BTreeMap::new();
        for (note, made) in [("a", true), ("b", true), ("a", false), ("b", false)] {
            std::fs::write(checkout.0.join("note.txt"), note).unwrap();
            // (what this process read for the launch before is none of this one's)
            crate::sip::reset_late();
            let mut run = launch(&checkout, Mode::On);
            let cache = |run: &Run| unsafe { &*run.unit.cache.as_ref().unwrap().get() };
            // a startup image made under the other content has none of this one's code
            for (of, &(key, sum, tier)) in &builds {
                let now = cache(&run).image_tier_status(key, sum, tier);
                assert!(now == if *of == note { ImageTierStatus::CurrentExact } else { ImageTierStatus::Stale }, "{of} under {note}");
            }
            let built = if made { vec!["main".to_string()] } else { vec![] };
            assert_eq!(run.main(), (note.as_bytes()[0] as u64, built), "{note}");
            assert_eq!(run.store(), made.then_some(1));
            let main = run.main;
            let key = call(Class::Program, || unsafe { &mut *run.unit.cache.as_ref().unwrap().get() }.slot_key(&run.unit, main)).unwrap();
            let (tier, sum) = cache(&run).live.build(key).unwrap();
            builds.insert(note, (key, sum, tier));
            run.end();
        }
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    /// Neither a read-only run nor a verify run writes a byte; a verify run compiles what it links
    /// too, and finds it the same.
    #[test]
    fn read_only_and_verify_runs_link_and_write_nothing() {
        isolated_test!(read_only_and_verify_runs_link_and_write_nothing);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        std::fs::write(checkout.0.join("main.rs"), SOURCE).unwrap();
        let mut empty = launch(&checkout, Mode::ReadOnly);
        assert_eq!((empty.main().1.len(), empty.session.is_none()), (10, true));
        assert!(!checkout.0.join("run/code").exists(), "a read-only run makes no partition");
        let mut writer = launch(&checkout, Mode::On);
        writer.main();
        assert_eq!(writer.store(), Some(10));
        let pool = crate::run::desktop_pool_root(checkout.path(), false).unwrap();
        let before = files(&pool);
        assert!(!before.is_empty());
        let mut reader = launch(&checkout, Mode::ReadOnly);
        assert_eq!((reader.main(), reader.session.is_none()), ((VALUE, vec![]), true));
        let mut verify = launch(&checkout, Mode::Verify);
        assert_eq!((verify.main().0, verify.session.is_none()), (VALUE, true));
        let stats = &unsafe { &*verify.unit.cache.as_ref().unwrap().get() }.stats;
        assert_eq!((stats.verify_same, stats.verify_diff), (10, 0));
        assert!(files(&pool) == before, "neither writes");
        for run in [empty, writer, reader, verify] { run.end(); }
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    /// The code of a crate loaded after the boot (a run-time module's) is stored as the program's is.
    #[test]
    fn a_crate_added_after_the_boot_links_in_the_next_run() {
        isolated_test!(a_crate_added_after_the_boot_links_in_the_next_run);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub fn main() -> u64 { 3 }").unwrap();
        let added = checkout.0.join("added.rs");
        std::fs::write(&added, "#![no_std]\npub fn seven() -> u64 { 7 }").unwrap();
        for linked in [false, true] {
            let mut run = launch(&checkout, Mode::On);
            // SAFETY: the unit is live, and this thread is not its owner.
            unsafe {
                let module = crate::modules::load_trusted_crate(&mut *run.unit, "added", added.to_str().unwrap(), &[]).unwrap();
                crate::cache::register_dynamic_crate(&mut *run.unit, module.krate).unwrap();
            }
            let seven = call(Class::Program, || {
                let d = (0..run.unit.prog.defs.len() as u32).map(DefId).find(|&d| run.unit.prog.name(d) == "seven").unwrap();
                run.unit.fn_id(FnKey::Inst(d, vec![]))
            });
            assert_eq!(run.call(seven), 7);
            assert_eq!(run.main(), (3, if linked { vec![] } else { vec!["main".into(), "seven".into()] }));
            assert_eq!(run.store(), (!linked).then_some(2));
            run.end();
        }
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }

    /// A trusted module is built as it loads, before its first call, and the next run links that build.
    #[test]
    fn a_trusted_module_loads_as_final_code() {
        isolated_test!(a_trusted_module_loads_as_final_code);
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let checkout = Checkout::new();
        std::fs::write(checkout.0.join("main.rs"), "#![no_std]\npub fn main() -> u64 { 3 }").unwrap();
        let added = checkout.0.join("added.rs");
        std::fs::write(&added, "#![no_std]\n#[inline(never)] fn six() -> u64 { 6 }\npub fn seven() -> u64 { six() + 1 }").unwrap();
        for linked in [false, true] {
            let mut run = launch(&checkout, Mode::On);
            let up = &mut *run.unit as *mut Unit;
            // SAFETY: the unit is live, and this thread is not its owner.
            let krate = unsafe {
                let module = crate::modules::load_trusted_crate(up, "added", added.to_str().unwrap(), &[]).unwrap();
                crate::cache::register_dynamic_crate(up, module.krate).unwrap();
                module.krate
            };
            let slots = call(Class::Program, || {
                // SAFETY: the unit is live, and this is its owner's turn.
                let u = unsafe { &mut *up };
                let slots = ["six", "seven"].map(|name| {
                    let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap();
                    u.fn_id(FnKey::Inst(d, vec![]))
                });
                let own = |u: &Unit, id: u32| matches!(u.fns[id as usize].key(), FnKey::Inst(d, _) if u.prog.def(*d).krate == krate);
                unsafe { crate::modules::compile_all(up, vec![slots[1]], &own, &own) }.unwrap();
                slots
            });
            for slot in slots {
                let f = &run.unit.fns[slot as usize];
                assert!(f.is_compiled());
                let kind = run.unit.code.read().unwrap().kind_of(f.code);
                // (a linked one is final code only where the run keeps unprofiled O3: not in a test)
                if linked { assert_eq!(kind.origin, jit::origin::CACHE, "{}", f.name()); }
                else { assert_eq!((kind.tier, kind.origin), (jit::tier::O3, jit::origin::O3_BASELINE), "{}", f.name()); }
                assert_eq!(run.unit.startup_installs().iter().filter(|&&id| id == slot).count(), 1);
            }
            assert_eq!(run.call(slots[1]), 7);
            assert_eq!(run.main(), (3, if linked { vec![] } else { vec!["main".into(), "seven".into(), "six".into()] }));
            assert_eq!(run.store(), (!linked).then_some(3));
            run.end();
        }
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
    }
}
