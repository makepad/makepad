//! Launch from stored code: the app linked from an installed archive, or from a generation this
//! device published itself, with no resolve, build script, crate load or front restore. Every
//! check runs before any of the stored code does. An app of the image that the store lacks compiles
//! ahead of time first, in a unit of its own that is gone before the app links (`build_app`). Any
//! other refusal leaves a cold boot to run instead.

use super::*;
use makepad_os_core::jit_manifest::{optional_imports, pool_app_digest, receiver_cpu_features, PoolApp, PoolBootRefusal, SealField};
use makepad_os_core::pool_wire::{recipe::AppSeal, Cancel, NeverCancel, PoolLease, PoolReader, SourceFence};
use super::release::Installed;
use crate::wm_domains::{by_slabs, installed_slabs, pool_slabs, LaunchBudget, LaunchCode, PoolLaunch, FRONT_RAM, POOL_LAUNCH, RAM};
use relax_compiler::cache::pool_publish::{slab_build, PublishRequest};
use relax_compiler::cache::pool_runtime::{AppFactEnv, PoolGenerationLease};
use relax_compiler::codedb::{self, DemandFront, DirectoryStore, GraphFacts, SealedStore};
use relax_compiler::fxhash::HashSet;
use relax_compiler::jit::cache_target::{MakepadOsTarget, TargetPool, WalkPace};
use makepad_os_core::pool_wire::{Digest32, FrontStatus, LaunchVerdict};
use makepad_os_relax_host::devhub_node::crash_reports::LaunchStrikes;
use o3_prewarm::{Pause, PoolStop, PoolTask, PoolWork, PrewarmRuntimeContext, SourceVersions};
use relax_compiler::domain;
use relax_compiler::jit::pool_demand::ClosedReach;
use relax_compiler::jit::pool_link::{launch_archive, PoolHost, PoolLinkError, PoolLinkOutcome, PoolLinkRequest};
use relax_compiler::jit::{jit_obs, FallbackReason, PoolDemandRequest};
use std::collections::BTreeSet;
use std::sync::RwLock;

// Slabs reach a thread's storage through the word that std_shim keeps for it in the control block.
const _: () = {
    let start = if cfg!(target_arch = "x86_64") { 0 } else { makepad_os_core::abi::JIT_TCB_SIZE as i64 };
    assert!(relax_compiler::os::tls::makepados_block_offset(cfg!(target_arch = "x86_64")) + start == shim::JIT_TCB_TLS_BLOCK as i64);
};

/// A session that compiles for the code pool, with the keys a launch of its code checks.
fn recording_session(target: MakepadOsTarget) -> Arc<relax_compiler::Session> {
    let mut session = relax_compiler::Session::default();
    session.options = jit::cache_target::resident_options();
    target.configure(&mut session.options);
    Arc::new(session)
}

/// The symbols of this image that the foreign items of `prog` name: what its stored code may import.
fn program_exports(prog: &Program) -> BTreeSet<String> {
    use std::ffi::{c_char, c_void, CString};
    extern "C" { fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void; }
    prog.defs.iter().enumerate()
        .filter(|(_, def)| matches!(def.kind, DefKind::ForeignFn | DefKind::ForeignStatic))
        .map(|(i, _)| link_name(prog, DefId(i as u32)))
        .filter(|name| CString::new(name.as_str()).is_ok_and(|name| {
            // SAFETY: a symbol lookup by a C string that outlives the call.
            unsafe { !dlsym(std::ptr::null_mut(), name.as_ptr()).is_null() }
        })).collect()
}

/// The linker's name of the foreign item `d`: its `#[link_name]`, or its own.
fn link_name(prog: &Program, d: DefId) -> String {
    let def = prog.def(d);
    let file = &prog.files[def.file as usize];
    file.ast.list(file.ast.item(def.item).attrs).iter().map(|attr| attr.toks)
        .find(|t| t.hi >= t.lo + 3 && file.tok_text(t.lo) == "link_name" && file.tok_text(t.lo + 1) == "=")
        .map_or_else(|| prog.name(d).to_string(), |t| {
            let name = relax_compiler::lit::unescape_str(file.tok_text(t.lo + 2));
            name.strip_prefix('\u{1}').map_or_else(|| name.clone(), str::to_string)
        })
}

/// A unit that only compiles for the code pool. It retires on every exit, including cancellation or unwind.
struct AuxUnit(Box<Unit>);

impl Drop for AuxUnit {
    fn drop(&mut self) {
        // SAFETY: off-owner, all walk workers joined. Nothing entered the unit's code.
        unsafe { jit::retire_unit(&mut *self.0); }
    }
}

impl AuxUnit {
    /// The checked unit of `prog`. Process-wide tier workers and front state belong to the running
    /// app: an auxiliary unit leaves them alone.
    fn new(prog: Program) -> Result<Self, PoolStop> {
        let core = prog.prelude_crate.ok_or_else(|| PoolStop::Failed("missing core".into()))?;
        let mut tcx = relax_compiler::tcx::Tcx::new();
        // Impl headers can contain const expressions: coherence waits for the unit's evaluator.
        tcx.collect_declarations(&prog);
        let mut unit = Self(Unit::new_aux(prog, tcx, core));
        let u = &mut *unit.0;
        u.tcx.check_coherence(&u.prog);
        if !u.tcx.errors.is_empty() { return Err(PoolStop::Failed(u.tcx.errors.join("\n"))); }
        let errors = domain::boot_unit_errors(u);
        if !errors.is_empty() { return Err(PoolStop::Failed(errors.join("\n"))); }
        Ok(unit)
    }

    /// Compiles the whole app at O3 into one image of the code pool. Never on the compiler's owner.
    fn record(&mut self, facts: &GraphFacts, (app, target, seal): (PoolApp, MakepadOsTarget, AppSeal), class: owner::Class,
        workers: usize, pause: &Pause<'_>, progress: &mut dyn FnMut(usize, usize)) -> Result<TargetPool, PoolStop> {
        let stopped = std::cell::Cell::new(false);
        let mut go_on = || loop {
            match pause() {
                Ok(false) => return Ok(()),
                Ok(true) => {
                    let _idle = relax_compiler::pool::suspend();
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(why) => {
                    stopped.set(true);
                    return Err(why.to_string());
                }
            }
        };
        let u = &mut *self.0;
        let exports = program_exports(&u.prog);
        let scratch = relax_compiler::dirs::relax_dir().join("aux-o3");
        target.record_aux_o3(u, facts, scratch, seal, &exports, optional_imports(app),
            &mut WalkPace { class, workers, pause: &mut go_on, progress })
            .map_err(|why| if stopped.get() { PoolStop::Retry(why) } else { PoolStop::Failed(why) })
    }
}

/// The boot app as the code pool keys it, and the sources it compiles from.
struct BootBuild {
    app: PoolApp,
    target: MakepadOsTarget,
    seal: AppSeal,
    source: SourceFence,
    overlay: u64,
    tree: jit_cache::BootTree,
}

impl BootBuild {
    /// None: this launch keeps nothing in the code pool.
    fn measure(inputs: &BootInputs, target: &AppTarget, manifest: &JitBootManifest) -> Option<Self> {
        if PoolBackendMode::selected() != PoolBackendMode::PoolV2 { return None; }
        let tree = inputs.current_tree()?;
        let app = jit_cache::pool_app(target.app_id)?;
        let partition = PoolTarget::parse(&relax_compiler::codegen_id::target_tag())?;
        let resident = MakepadOsTarget::resident()?;
        let cfgs: Vec<_> = inputs.session.options.cfgs.iter().map(String::as_str).collect();
        let (seal, sources) = jit_cache::pool_seal(inputs.pal, tree.versions, manifest, app, partition, &cfgs, inputs.pal.jit_image_sha256)
            .inspect_err(|e| println!("[jit-boot] {}: unsealed cold launch ({e})", target.app_id)).ok()?;
        // Each sealed launch adds a generation and a CodeDB partition. The catalog keeps a few
        // per app: launches of edits would push the image's own generation out of it.
        if target.supervised_edits && sources.edited() {
            println!("[jit-boot] {}: unsealed cold launch (source edits stay out of the code pool)", target.app_id);
            return None;
        }
        Some(Self { app, target: resident, seal, source: SourceFence { sequence: tree.versions.0, seal: seal.source_seal }, overlay: tree.versions.1, tree })
    }

    /// Writes the app's CodeDB, which a front attaches from on demand, and returns the crates its
    /// Base slab holds. The launch does without either.
    fn write_codedb(&self, unit: &Unit, root: u32) -> HashSet<Digest32> {
        // The shim compares both clocks inside each persistent rename, including the final root switch.
        let commit = shim::with_source_fence((self.source.sequence, self.overlay), b"/cache/codedb/", ||
            codedb::write_embedded(Path::new("/cache"), self.seal, self.source, unit, root));
        match commit {
            Ok(commit) => jit_obs().inc_codedb_logical_bytes(commit.root_len + commit.segments.iter().map(|s| s.len).sum::<u64>()),
            Err(e) => {
                println!("[jit-boot] {}: no CodeDB ({e:?})", self.app.id());
                return HashSet::default();
            }
        }
        DirectoryStore::partition(Path::new("/cache"), &self.seal).ok().and_then(|dir| std::fs::read(dir.join("root")).ok())
            .and_then(|root| slab_build::immutable_crates(&root, self.source.sequence, "/std")).unwrap_or_default()
    }

    /// `budget` ends the compile and the publication, and the slabs, which the launch does without.
    fn run(self, inputs: &BootInputs, target: &AppTarget, budget: &LaunchBudget, prof: &mut BootProf) -> Result<(), String> {
        let pal = inputs.pal;
        let current = || if jit_cache::source_versions(pal) == Some((self.source.sequence, self.overlay)) { Ok(()) }
            else { Err("the sources changed while the app compiled".to_string()) };
        let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::INTERACTIVE, "boot compile");
        set_launch_sched(pal);
        let started = Instant::now();
        let private = BootInputs { session: recording_session(self.target), tree_key: std::sync::Mutex::new(Some(self.tree)), pal };
        let recipe = prepare_app_recipe(target, &private, None, prof)?;
        let steps = recipe.pre.len() as u64 + 3;
        let splash = |from, to, done: u64, total: u64| post_splash(pal, boot_splash::band_permille(from, to, done.min(total), total));
        let parsed = BootProf::measure(&mut prof.restore_front_ms, || parse_front(target, &private, &recipe,
            |step, _| splash(milestone::LOAD, milestone::PRELINK, step as u64, steps)));
        relax_compiler::pmhost::free_world();
        let prog = parsed?;
        let facts = GraphFacts::of_graph(&private.session, &recipe.graph, &recipe.crate_of, recipe.root_crate, std::iter::empty());
        let root = recipe.root_crate;
        drop(recipe);
        let stop = |why| match why {
            PoolStop::Failed(why) | PoolStop::Retry(why) => why,
            why => format!("{why:?}"),
        };
        let mut unit = BootProf::measure(&mut prof.unit_setup_ms, || AuxUnit::new(prog)).map_err(stop)?;
        let immutable = self.write_codedb(&unit.0, root);
        let workers = makepad_cpu_budget::cores().min(pal.cpu_count).max(1) as usize;
        let image = unit.record(&facts, (self.app, self.target, self.seal), owner::Class::Program, workers,
            &|| if budget.over() { Err("out of memory") } else { Ok(false) },
            &mut |done, total| splash(milestone::PRELINK, milestone::LAUNCH, done as u64, total as u64)).map_err(stop)?;
        drop(unit);
        relax_compiler::memstat::release_unused_heap_pages();
        current()?;
        let published = Instant::now();
        let done = image.publish(relax_compiler::store::makepados_pool(),
            PublishRequest { source: self.source, overlay_gen: self.overlay, attempts: 4, cancel: budget });
        relax_compiler::memstat::release_unused_heap_pages();
        let done = done?;
        jit_obs().record_timing_ms(jit::ObsTiming::Publish, published.elapsed().as_secs_f64() * 1e3);
        o3_prewarm::lifecycle().request_sweep();
        println!("[jit-boot] {}: compiled ahead into generation {} in {} ms", target.app_id, done.selector.current.generation, started.elapsed().as_millis());
        o3_prewarm::build_slabs(self.app.id(), &self.seal, &immutable, workers, budget);
        Ok(())
    }
}

/// Compiles the image's own app ahead of its launch, into the code pool and slabs, after `miss`.
/// The unit it compiles in is gone when this returns. False: the app boots cold.
pub(super) fn build_app(inputs: &BootInputs, target: &AppTarget, manifest: &JitBootManifest, miss: &PoolMiss, prof: &mut BootProf) -> bool {
    if !miss.lacks_image(target) { return false; }
    let Some(build) = BootBuild::measure(inputs, target, manifest) else { return false };
    println!("[jit-boot] {}: no stored code to launch from ({miss}); compiling it ahead", target.app_id);
    let built = RAM.room(FRONT_RAM).and_then(|()| RAM.admit()).and_then(|budget| {
        if !ensure_std_digest() { return Err("the standard library digest check failed".into()); }
        // Parsing and type checking run on this thread. The kernel clamps and demand-pages the stack.
        let held = &budget;
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new().name("boot-compile".into()).stack_size(64 << 20)
                .spawn_scoped(scope, move || build.run(inputs, target, held, prof)).map_err(|e| e.to_string())?;
            worker.join().unwrap_or_else(|_| Err("the compile panicked".into()))
        }).map_err(|why| budget.refusal().unwrap_or(why))
    });
    relax_compiler::memstat::release_unused_heap_pages();
    built.inspect_err(|why| println!("[jit-boot] {}: not compiled ahead ({why})", target.app_id)).is_ok()
}

/// The sources a launch links from: what its front must still find when it attaches.
pub(super) struct LaunchFence {
    source: SourceFence,
    overlay: u64,
    current: Arc<RwLock<SourceFence>>,
    withdrawn: Arc<AtomicBool>,
}

/// Set once the boot launch's app is replaced (`LaunchFence::withdrawn`).
pub(super) fn boot_withdrawn() -> Arc<AtomicBool> {
    static WITHDRAWN: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    WITHDRAWN.get_or_init(Arc::default).clone()
}

impl LaunchFence {
    /// The boot launch's.
    pub(super) fn of_boot() -> Option<Self> {
        POOL_LAUNCH.get().map(|l| Self { source: l.source, overlay: l.overlay_gen, current: l.current.clone(), withdrawn: boot_withdrawn() })
    }

    pub(super) fn versions(&self) -> SourceVersions { (self.source.sequence, self.overlay) }

    /// Whoever replaces the launch's app sets it: its front stops where it is.
    pub(super) fn withdrawn(&self) -> Arc<AtomicBool> { self.withdrawn.clone() }

    pub(super) fn is_withdrawn(&self) -> bool { self.withdrawn.load(Ordering::Acquire) }
}

/// Links the boot launch's app again, from the same stored code. `/src` must read as it did for
/// that launch: the seal says so, under today's source clocks. `budget` ends the link.
pub(super) fn relink(pal: &'static KernelPalTable, target: &AppTarget, session: &Arc<relax_compiler::Session>, manifest: &JitBootManifest,
    budget: &(dyn makepad_os_core::pool_wire::Cancel + Sync)) -> Result<(PoolLinkOutcome, LaunchFence), String> {
    let _kept = relax_compiler::zone_alloc::kept();
    let launch = POOL_LAUNCH.get().ok_or("this boot holds no stored code")?;
    let app = jit_cache::pool_app(target.app_id).ok_or("unknown pool app")?;
    let partition = PoolTarget::parse(&relax_compiler::codegen_id::target_tag()).ok_or("unknown pool partition")?;
    let versions = jit_cache::source_versions(pal).ok_or("the sources are unsealed")?;
    let cfgs: Vec<&str> = session.options.cfgs.iter().map(String::as_str).collect();
    let (seal, _) = jit_cache::pool_seal(pal, versions, manifest, app, partition, &cfgs, pal.jit_image_sha256).map_err(|miss| PoolBootRefusal::from(miss).to_string())?;
    if seal != launch.seal { return Err("the image's sources changed since the boot".into()); }
    let pool_abi = relax_compiler::codegen_id::pool_abi().0;
    // One host for all: a run that was staged in vain returns its thread-local places to it.
    let host = {
        use std::collections::hash_map::Entry;
        match launch.receivers.lock().unwrap_or_else(|e| e.into_inner()).entry(app) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => entry.insert(Arc::new(PoolHost::for_receiver(&seal, pool_abi, launch.abi_flags, optional_imports(app))?)).clone(),
        }
    };
    let facts = Arc::new(AppFactEnv::new(&seal, pool_abi)?);
    let source = SourceFence { sequence: versions.0, seal: seal.source_seal };
    let fence = LaunchFence { source, overlay: versions.1, current: Arc::new(RwLock::new(source)), withdrawn: Arc::default() };
    let cancel = Arc::new(AtomicBool::new(false));
    let slabs = launch.code.slabs(&seal);
    let request = PoolLinkRequest {
        session, seal, source, current: fence.current.clone(), dispatch_abi: pool_abi,
        routes_allocator: relax_compiler::provided::any_runs_in_program(), host: &host, facts: &*facts, callbacks: &[],
        workers: launch.workers, cancel: budget, slabs: slabs.as_ref(),
    };
    let demand = || PoolDemandRequest { facts: facts.clone(), abi_flags: launch.abi_flags, reach: ClosedReach::default(), cancel: cancel.clone() };
    let unchanged = || jit_cache::source_versions(pal) == Some(versions);
    let (outcome, ()) = match &launch.code {
        LaunchCode::Archive(open) => by_slabs(&request, || launch_archive(&open.archive, &request, demand(), || Ok(()), unchanged)),
        LaunchCode::Pool(lease) => by_slabs(&request, || jit::pool_link::launch_paged_if(lease, &request, demand(), || Ok(()), unchanged)),
    }.map_err(|e| e.to_string())?;
    Ok((outcome, fence))
}

/// Why a launch did not run from the code pool.
pub(super) enum PoolMiss {
    Refused(PoolBootRefusal),
    Read(String),
    Link(PoolLinkError),
    /// Its code passes every check and did not come up at its last launches.
    Crashed(String),
}

impl PoolMiss {
    /// Whether the store was read and has no image of this build of `target`'s app: what compiling it
    /// ahead puts right (`o3_prewarm::lacks_image`). Code that crashed would only be made again.
    fn lacks_image(&self, target: &AppTarget) -> bool {
        match self {
            PoolMiss::Refused(why) => o3_prewarm::lacks_image(why),
            PoolMiss::Link(PoolLinkError::MissingCompulsoryObject(id)) =>
                jit_cache::pool_app(target.app_id).is_some_and(|app| *id == pool_app_digest(app.id())),
            PoolMiss::Link(_) | PoolMiss::Read(_) | PoolMiss::Crashed(_) => false,
        }
    }

    /// The fallback the run's `[jit-obs]` record names. None: the run never asked the pool.
    fn fallback(&self) -> Option<FallbackReason> {
        Some(match self {
            PoolMiss::Refused(PoolBootRefusal::Disabled) => return None,
            PoolMiss::Refused(PoolBootRefusal::NoGeneration) | PoolMiss::Read(_) => FallbackReason::StoreUnavailable,
            PoolMiss::Refused(PoolBootRefusal::NoApp) | PoolMiss::Link(PoolLinkError::MissingCompulsoryObject(_)) => FallbackReason::NoCandidate,
            PoolMiss::Refused(_) | PoolMiss::Link(PoolLinkError::AppSealMismatch) => FallbackReason::ProofRejected,
            PoolMiss::Link(_) | PoolMiss::Crashed(_) => FallbackReason::LinkFailed,
        })
    }
}

impl std::fmt::Display for PoolMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolMiss::Refused(why) => write!(f, "{} ({why})", why.label()),
            PoolMiss::Read(why) => write!(f, "read ({why})"),
            PoolMiss::Link(e) => write!(f, "link ({e})"),
            PoolMiss::Crashed(why) => write!(f, "crashed ({why})"),
        }
    }
}

/// Links `target`'s app from the installed archive, else from the generation this device published
/// itself: an archive ships one build, and the device publishes its own edits. This receiver's seal (PAL,
/// host ABI, resident binary, sources) must equal the stored one, and every compulsory root must
/// run installed code, before anything is entered. `expected` is the boot manifest this
/// receiver computes, the seal's source of every identity the v1 envelope also binds.
pub(super) fn link_from_pool(inputs: &BootInputs, target: &AppTarget, expected: &JitBootManifest) -> Result<PoolLinkOutcome, PoolMiss> {
    use PoolMiss::Refused;
    let _kept = relax_compiler::zone_alloc::kept();
    if PoolBackendMode::selected() != PoolBackendMode::PoolV2 { return Err(Refused(PoolBootRefusal::Disabled)); }
    let pal = inputs.pal;
    crate::provided_host::check_pool_receiver(pal).map_err(Refused)?;
    let versions = jit_cache::source_versions(pal).ok_or(Refused(PoolBootRefusal::SourceUnsealed))?;
    let unsupported = Refused(PoolBootRefusal::Seal(SealError::UnsupportedPairing));
    let (Some(app), Some(partition)) = (jit_cache::pool_app(target.app_id), PoolTarget::parse(&relax_compiler::codegen_id::target_tag())) else {
        return Err(unsupported);
    };
    // A store without code refuses before any source is hashed.
    let installed = Installed::pin(pal);
    let lease = PoolGenerationLease::pin(relax_compiler::store::makepados_pool().clone()).map_err(|e| PoolMiss::Read(format!("{e:?}")));
    if let (Ok(None), Ok(None)) = (&installed, &lease) { return Err(Refused(PoolBootRefusal::NoGeneration)); }
    let cfgs: Vec<&str> = inputs.session.options.cfgs.iter().map(String::as_str).collect();
    let (seal, _) = jit_cache::pool_seal(pal, versions, expected, app, partition, &cfgs, pal.jit_image_sha256).map_err(|miss| Refused(miss.into()))?;
    let pool_abi = relax_compiler::codegen_id::pool_abi().0;
    let abi_flags = receiver_cpu_features(partition);
    let host = PoolHost::for_receiver(&seal, pool_abi, abi_flags, optional_imports(app)).map_err(PoolMiss::Read)?;
    let facts = Arc::new(AppFactEnv::new(&seal, pool_abi).map_err(PoolMiss::Read)?);
    let source = SourceFence { sequence: versions.0, seal: seal.source_seal };
    let cancel = Arc::new(AtomicBool::new(false));
    let request = PoolLinkRequest {
        session: &inputs.session, seal, source, current: Arc::new(RwLock::new(source)), dispatch_abi: pool_abi,
        routes_allocator: relax_compiler::provided::any_runs_in_program(), host: &host, facts: &*facts, callbacks: &[],
        // This is the foreground launch. Keep the smaller idle O3 budget
        // for the work that competes with the running program.
        workers: makepad_cpu_budget::cores().min(pal.cpu_count).max(1) as usize, cancel: &*cancel, slabs: None,
    };
    let demand = || PoolDemandRequest { facts: facts.clone(), abi_flags, reach: ClosedReach::default(), cancel: cancel.clone() };
    let unchanged = || jit_cache::source_versions(pal) == Some(versions);
    let hold = |code: LaunchCode| {
        // An archive holds every body, so a cold one links on demand in a few milliseconds. Linking
        // them all ahead takes cores and memory a small board has no spare of.
        if matches!(code, LaunchCode::Archive(_)) && (pal.cpu_count <= 6 || pal.total_ram_bytes <= 8 << 30) {
            super::prepare_relax(pal);
            jit::set_cold_tail_scan(false);
        }
        jit_obs().set_generations(versions.0, code.generation());
        let _ = POOL_LAUNCH.set(PoolLaunch { code, seal, source, overlay_gen: versions.1, abi_flags, session: inputs.session.clone(),
            current: request.current.clone(), workers: request.workers, pal, receivers: Default::default() });
    };
    let marks = launch_strikes(target.app_id);
    let not_crashing = |name: String| marks.refusal(&name).map_or(Ok(()), |why| Err(PoolMiss::Crashed(why)));
    let archived = installed.and_then(|held| {
        let open = held.ok_or(Refused(PoolBootRefusal::NoGeneration))?.open(&seal)?;
        not_crashing(format!("archive-{}", open.generation))?;
        let slabs = installed_slabs(&seal);
        let request = PoolLinkRequest { current: request.current.clone(), slabs: slabs.as_ref(), ..request };
        let (outcome, ()) = by_slabs(&request, || launch_archive(&open.archive, &request, demand(), || Ok(()), unchanged)).map_err(PoolMiss::Link)?;
        Ok((open, outcome))
    });
    let refusal = match archived {
        Ok((open, outcome)) => {
            println!("[jit-boot] {}: linked from archive {}", target.app_id, open.generation);
            hold(LaunchCode::Archive(open));
            return Ok(outcome);
        }
        Err(miss) => miss,
    };
    let local_sources = |refusal: &PoolBootRefusal| if *refusal == PoolBootRefusal::SealMismatch(SealField::Source) {
        println!("[jit-boot] {}: sources beyond the mounted packs:{}", target.app_id, jit_cache::local_sources(pal));
    };
    if let Refused(why) = &refusal { local_sources(why); }
    let Some(lease) = lease? else { return Err(refusal) };
    if !matches!(refusal, Refused(PoolBootRefusal::NoGeneration)) {
        println!("[jit-boot] {}: installed archive refused: {refusal}; trying this device's own pool", target.app_id);
    }
    not_crashing(format!("pool-{}", lease.selector().current.generation))?;
    let slabs = pool_slabs(&seal);
    let request = PoolLinkRequest { current: request.current.clone(), slabs: slabs.as_ref(), ..request };
    let (outcome, ()) = by_slabs(&request, || jit::pool_link::launch_paged_if(&lease, &request, demand(), || Ok(()), unchanged)).map_err(|e| match e {
            PoolLinkError::MissingCompulsoryObject(id) if id == seal.key.app_id_digest => match stored_refusal(&lease, &seal) {
                Some(refusal) => {
                    local_sources(&refusal);
                    Refused(refusal)
                }
                None => PoolMiss::Link(e),
            },
            e => PoolMiss::Link(e),
        })?;
    hold(LaunchCode::Pool(lease));
    Ok(outcome)
}

/// A paged generation finds an app's image by its whole seal, so a receiver whose seal differs in
/// any field finds no app at all. The seal stored under the app's key names the field that differs.
fn stored_refusal<R>(lease: &PoolGenerationLease<R>, seal: &AppSeal) -> Option<PoolBootRefusal>
where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    use makepad_os_core::pool_wire::page::{Catalog, PageKind};
    use relax_compiler::cache::{pool_index::{is_paged, open_stored_seal}, pool_pack::{read_root, WireSha}};
    let tuple = lease.selector().current;
    let root = read_root(lease, lease, tuple, &NeverCancel).ok()?;
    if !is_paged(&root) { return None; }
    let entry = Catalog::decode(&root, tuple, &WireSha).ok()?.pages_of(seal.key, PageKind::Image).ok()?.next()?.ok()?;
    let stored = open_stored_seal(lease, &entry, &NeverCancel).ok()?;
    makepad_os_core::jit_manifest::seal_mismatch(seal, &stored).map(PoolBootRefusal::SealMismatch)
}

/// Logs a refused launch and records its fallback. Nothing of the generation ran.
pub(super) fn refused(target: &AppTarget, miss: &PoolMiss) {
    println!("[jit-boot] {}: PoolV2 launch refused: {miss}; cold boot", target.app_id);
    if let Some(reason) = miss.fallback() { jit_obs().record_fallback(None, reason); }
}

// Each private walk holds a whole compiler front. A foreground load interrupts
// a prewarm walk. Taken before the resolver's graph (`domain::resident_graph`).
static PRIVATE_BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn open_pool_batch(ctx: &'static PrewarmRuntimeContext, task: PoolTask, versions: SourceVersions) -> Result<PoolWork, PoolStop> {
    let spec = task.app();
    let launch = POOL_LAUNCH.get().ok_or_else(|| PoolStop::Failed("unsealed launch".into()))?;
    let target = MakepadOsTarget::resident().ok_or_else(|| PoolStop::Failed("unknown resident target".into()))?;
    let partition = PoolTarget::parse(target.tag()).ok_or_else(|| PoolStop::Failed("unknown partition".into()))?;
    crate::provided_host::check_pool_receiver(ctx.pal).map_err(|e| PoolStop::Failed(e.to_string()))?;
    let current = move || (launch.source.sequence, launch.overlay_gen) == versions
        && jit_cache::source_versions(ctx.pal) == Some(versions)
        && launch.current.try_read().is_ok_and(|s| *s == launch.source);
    if !current() { return Err(PoolStop::Edited); }
    let child = || -> Result<_, PoolStop> {
        let child = PoolApp::child(spec.app_id).filter(|a| a.child_spec() == Some(spec))
            .ok_or_else(|| PoolStop::Failed("unknown child".into()))?;
        Ok((child, child.child_seal(partition, &launch.seal).map_err(|e| PoolStop::Failed(e.to_string()))?))
    };
    let check_front = move || if !current() || front_edited() { Err(PoolStop::Edited) } else { Ok(()) };
    let PoolTask::LeaseStore(_, profile) = task else {
        let (app, seal) = child()?;
        // (an archive's children never launch from the pool)
        return Ok(PoolWork::Child { seal, slabs: matches!(launch.code, LaunchCode::Pool(_)), build: Box::new(move |pause| {
            let _build = PRIVATE_BUILD.lock().unwrap_or_else(|e| e.into_inner());
            check_front()?;
            let image = record_child(app, target, seal, owner::Class::Background, ctx.tuning.prewarm_workers, &|| {
                if domain::loading() { Err("child launch") } else { pause() }
            }, &mut |_, _| {});
            if !current() { return Err(PoolStop::Edited); }
            image
        }) });
    };
    let seal = if spec.app_id == ctx.primary_app_id { launch.seal } else { child()?.1 };
    Ok(PoolWork::LeaseStore { seal, build: Box::new(move |pause| {
        use domain::lease_prewarm::PrepareError;
        let _build = PRIVATE_BUILD.lock().unwrap_or_else(|e| e.into_inner());
        check_front()?;
        // Only a shipped graph can supply other domains. A pre-existing
        // edit may belong to the sealed launch itself.
        if jit_cache::source_edited(ctx.pal)
            || shim::overlay_diff_sha256() != makepad_os_core::jit_manifest::overlay_hasher().finalize() {
            return Ok(None);
        }
        let interrupted = AtomicBool::new(false);
        let observe = || {
            let state = if domain::loading() { Err("child launch") } else { pause() };
            if state != Ok(false) { interrupted.store(true, Ordering::Release); }
            state
        };
        // The boot pin already required the PAL source clocks.
        let clocks = Arc::new(move || ((ctx.pal.store_source_seq)(), shim::source_overlay_gen()));
        let result = domain::lease_prewarm::installed(&launch.session, spec.package_name, spec.manifest_path,
            &catalog_flags(spec), profile.test_profile(), launch.source, launch.overlay_gen, clocks, ctx.tuning.prewarm_workers, &observe);
        check_front()?;
        result.map_err(|error| match error {
            PrepareError::Interrupted => PoolStop::Retry("lease O3 pass interrupted".into()),
            PrepareError::Refused(why) if interrupted.load(Ordering::Acquire) => PoolStop::Retry(why),
            PrepareError::Refused(why) => PoolStop::Failed(why),
        })
    }) })
}

fn front_edited() -> bool {
    let Some(boot) = BOOT_COMPILER.get() else { return true };
    let up = boot.address as *mut Unit;
    let _read = jit::front_read("installed inputs");
    // SAFETY: the boot Unit stays pinned and the read excludes front edits.
    let prog = unsafe { &*std::ptr::addr_of!((*up).prog) };
    prog.has_edit_versions()
}

/// A foreground miss already holds a launch turn against cache clearing.
/// The publisher serializes the election with concurrent deltas, even when
/// the WM has never requested its own front.
pub(crate) fn publish_child(launch: &PoolLaunch, app: PoolApp, seal: AppSeal, cancel: &(dyn Cancel + Sync),
    progress: &mut dyn FnMut(usize, usize)) -> Result<(), String> {
    let _build = PRIVATE_BUILD.lock().unwrap_or_else(|e| e.into_inner());
    let pool = relax_compiler::store::makepados_pool();
    if pool.is_frozen() { return Err("pool frozen".into()); }
    let target = MakepadOsTarget::resident().ok_or("unknown resident target")?;
    let fence = LaunchFence::of_boot().ok_or("missing launch generation")?;
    let check = || {
        if cancel.cancelled() || o3_prewarm::lifecycle().is_exiting() { return Err("child launch cancelled"); }
        if fence.is_withdrawn() || front_edited()
            || jit_cache::source_versions(launch.pal) != Some(fence.versions())
            || !fence.current.try_read().is_ok_and(|s| *s == fence.source) {
            return Err("child sources changed");
        }
        Ok(())
    };
    check()?;
    RAM.room(FRONT_RAM)?;
    let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::INTERACTIVE, "child compile");
    let _kept = relax_compiler::zone_alloc::kept();
    let pause = || if cancel.cancelled() || fence.is_withdrawn() { Err("child launch cancelled") } else { Ok(false) };
    // record_child joins the walk and drops the private Unit before the
    // publisher allocates its index or the linker maps the new generation.
    let image = record_child(app, target, seal, owner::Class::Program, launch.workers, &pause, progress);
    relax_compiler::memstat::release_unused_heap_pages();
    let image = image.map_err(|why| format!("child recording: {why:?}"))?;
    check()?;
    let published = image.publish(pool, PublishRequest { source: fence.source, overlay_gen: fence.overlay, attempts: 4, cancel });
    relax_compiler::memstat::release_unused_heap_pages();
    let done = published?;
    check()?;
    println!("[jit-boot] {}: published child generation {}", app.id(), done.selector.current.generation);
    o3_prewarm::lifecycle().request_sweep();
    o3_prewarm::build_slabs(app.id(), &seal, &HashSet::default(), launch.workers, cancel);
    Ok(())
}

fn catalog_flags(spec: &makepad_os_core::jit_prewarm::PrewarmAppSpec) -> Vec<String> {
    let mut flags = spec.cargo_flags();
    flags.extend(["--bin".into(), spec.package_name.into(), "--offline".into()]);
    flags
}

/// Resolve the catalog binary directly into a private front. A foreground
/// source launch alone may add crates to the WM's domain registry.
fn child_front(session: &Arc<relax_compiler::Session>, spec: &makepad_os_core::jit_prewarm::PrewarmAppSpec)
    -> Result<(Program, GraphFacts), String> {
    use relax_compiler::{cfg::CfgSet, crates, macro_reg, provided, resolve, unitgraph};
    let _job = jit::compile_job();
    let flags = catalog_flags(spec);
    let units = unitgraph::unit_graph(session, "/src", spec.package_name, &flags, false, &provided::unify_groups(None))?;
    if let Some((u, feature, why)) = provided::non_additive_unified(&units.unified) {
        return Err(format!("{}: host feature {feature} changes the child build ({why})", u.name));
    }
    let mut g = unitgraph::load(&units, false, false)?;
    let pkgs: Vec<_> = g.crates.iter().zip(&g.pkg).map(|(c, (dir, name, version))| relax_compiler::srchash::SrcPkg {
        name: name.clone(), version: version.clone(), dir: dir.clone(), features: c.features.clone(),
        deps: c.deps.iter().map(|d| d.0).collect(), proc_macro: c.proc_macro,
    }).collect();
    provided::check_sources(&pkgs, None).map_err(|why| format!("child provider mismatch: {why:?}"))?;

    // Add macro definitions as a domain load does. Replacing the registry
    // would invalidate the running WM's macros.
    crates::apply_substitutes(session, &mut g.crates, "/std", true)?;
    let tool = if g.build_scripts.is_empty() { 0 } else { relax_compiler::std_source::script_tool() };
    let dir = relax_compiler::dirs::relax_dir();
    unitgraph::run_build_scripts(session, &mut g, &dir.to_string_lossy(), tool, None, false, None, None)?;
    macro_reg::set_build_outputs(session, &g.crates, &g.cfgs, &g.env, &vec![Vec::new(); g.crates.len()]);
    let profile = resolve::profile("/src", "release")?;
    let cfgs: Vec<_> = g.crates.iter().enumerate().map(|(i, c)| {
        let mut cfg = CfgSet::host(session, &c.features);
        cfg.set.push("relax".into());
        cfg.set.extend(g.cfgs[i].iter().map(|s| s.replace('"', "")));
        let (dir, name, version) = &g.pkg[i];
        for check in profile.checks(dir, name, version, c.registry, c.host_only || c.proc_macro).cfgs() {
            if !cfg.set.iter().any(|x| x == check) { cfg.set.push(check.into()); }
        }
        cfg
    }).collect();
    // Substitutions can disconnect build-only crates from the binary.
    // Only its transitive dependencies belong in the recorded program.
    let mut order = crates::topo_order(&g.crates);
    let mut needed = vec![false; g.crates.len()];
    needed[g.root] = true;
    for &ci in order.iter().rev() {
        if needed[ci] {
            for &(dep, _) in &g.crates[ci].deps { needed[dep] = true; }
        }
    }
    order.retain(|&ci| needed[ci]);
    let std = relax_compiler::std_pre_crates(session, false, false);
    let std_count = std.len();
    let (pre, index) = relax_compiler::run::boot_crate_recipe(std, &g.crates, &cfgs, &order);
    let root = index.get(g.root).copied().filter(|&k| k < pre.len()).ok_or("invalid child root")? as u32;
    // Install each node's build outputs before expansion. A name alone
    // cannot distinguish two incarnations with different dependencies.
    let envs = g.crate_envs(&cfgs, &resolve::cargo_env("/src")?.0)?;
    let mut seen = std::collections::HashMap::new();
    let mut bindings = Vec::new();
    bindings.try_reserve_exact(order.len()).map_err(|e| format!("child bindings: {e}"))?;
    for ci in order {
        let c = &pre[index[ci]];
        let node = envs[ci].node();
        if seen.insert(c.key(), node).is_some_and(|old| old != node) {
            return Err(format!("ambiguous child environment for {}", c.name));
        }
        bindings.push((index[ci], envs[ci].clone()));
    }
    let parsed = relax_compiler::cache::parse_boot_front(session, &pre, &bindings, std_count, None, false, |_, _| {});
    relax_compiler::pmhost::free_world();
    let parsed = parsed?;
    let crate_of: Vec<_> = index.into_iter().map(|k| u32::try_from(k).ok().filter(|&k| (k as usize) < pre.len()).unwrap_or(u32::MAX)).collect();
    let facts = GraphFacts::of_graph(session, &g, &crate_of, root, std::iter::empty());
    Ok((parsed, facts))
}

fn record_child(app: PoolApp, target: MakepadOsTarget, seal: AppSeal, class: owner::Class, workers: usize, pause: &Pause<'_>,
    progress: &mut dyn FnMut(usize, usize)) -> Result<TargetPool, PoolStop> {
    let spec = app.child_spec().ok_or_else(|| PoolStop::Failed("missing child spec".into()))?;
    // Leave the resolver to a pending foreground launch or DevHub lease.
    let paused = || pause().map_err(|why| PoolStop::Retry(why.into()));
    if paused()? { return Err(PoolStop::Retry("child resolution paused".into())); }
    // A lease temporarily replaces the resolver's macro registry. Only
    // resolution needs it, never the walk, publication or launch.
    let front = {
        let _graph = domain::resident_graph();
        if paused()? { return Err(PoolStop::Retry("child resolution paused".into())); }
        child_front(&recording_session(target), spec)
    };
    if paused()? { return Err(PoolStop::Retry("child recording paused".into())); }
    let (prog, facts) = front.map_err(PoolStop::Failed)?;
    AuxUnit::new(prog)?.record(&facts, (app, target, seal), class, workers, pause, progress)
}

/// Standalone apps rebuild only for an absent root. A failed
/// authentication, cancelled request or changed tree leaves the unit untouched.
pub(super) fn restore_codedb(up: *mut Unit, gate: &Arc<jit::HydrateGate>, inputs: &BootInputs,
    target: &AppTarget, fence: &LaunchFence) -> Result<bool, String> {
    // Until sparse fronts support child domains, WM needs the full std prefix
    // and the boot crate registry published into domain::LOADED.
    if target.app_id == "makepad-wm" {
        println!("[jit-boot] {}: CodeDB demand front skipped, child domains share this unit's whole front", target.app_id);
        return Ok(false);
    }
    // An edit asks which code may handle a type, and a sparse front leaves most answers open. The
    // whole front is also the quicker one to attach.
    if target.supervised_edits { return Ok(false); }
    let launch = POOL_LAUNCH.get().ok_or("missing PoolV2 lease")?;
    let dir = DirectoryStore::partition(Path::new("/cache"), &launch.seal).map_err(|e| format!("{e:?}"))?;
    if !dir.join("root").try_exists().map_err(|e| e.to_string())? { return Ok(false); }
    let check = || {
        if jit_cache::source_versions(inputs.pal) == Some(fence.versions()) { Ok(()) }
        else { Err("source changed during CodeDB demand".to_owned()) }
    };
    check()?;
    let store = DirectoryStore::new(dir, fence.current.clone());
    let sealed = Arc::new(SealedStore::receiver(store, launch.seal, fence.source));
    let front = DemandFront::open_embedded(sealed.clone(), &inputs.session, "/src", target.package_name)?;
    sealed.hold_embedded_outputs(front.reader().root(), "/tmp/relax").map_err(|e| format!("CodeDB build outputs: {e:?}"))?;
    let stage = gate.stage_codedb_demand(&front, &fence.withdrawn)?;
    // (it records nothing: no publisher would take what this run compiles)
    let cache = Cache::open_pool_only(&stage)?;
    // Recheck the device clocks after any wait for the owner. The nested
    // attach runs inline, under its own front lock and source-fence check.
    owner::call(owner::Class::Program, || {
        check()?;
        // SAFETY: a single hydrator owns the stage and the owner has the
        // pinned launch unit for the duration of this commit.
        unsafe { Unit::attach_pool_front_with_cache(up, stage, Some(cache), |_| {}) }
    })?;
    Ok(true)
}

/// Links what the launch predicts beyond its startup, beside the running app.
fn link_after_present(pal: &'static KernelPalTable, task: impl FnOnce() + Send + 'static) {
    let spawned = std::thread::Builder::new().name("background-links".into()).spawn(move || {
        let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "background links");
        set_boot_background(pal);
        RAM.run_optional("background links", task);
        relax_compiler::memstat::release_unused_heap_pages();
    });
    if let Err(e) = spawned { println!("[jit-boot] no background links, calls link on demand ({e})"); }
}

// Start only after the foreground pack stream has ended. The normal read-only
// open resolves overlays and fills the mount's verified blob cache. Other fonts
// (including large fallback faces) stay on demand.
#[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
fn preload_widget_fonts(pal: &'static KernelPalTable) {
    let started = Instant::now();
    let launch = std::thread::Builder::new().name("boot-fonts".into()).spawn(move || {
        set_boot_background(pal);
        let mut opened = 0;
        for path in [
            "/src/widgets/resources/IBMPlexSans-Text.ttf",
            "/src/widgets/resources/LiberationMono-Regular.ttf",
            "/src/widgets/resources/NotoSans-Regular.ttf",
            "/src/widgets/resources/jetbrains_mono_variable.ttf",
        ] {
            if APP_FIRST_FRAME.get().is_some() { break; }
            if std::fs::File::open(path).is_ok() { opened += 1; }
        }
        println!("[boot-prof] widget fonts: {opened} opened in {}us", started.elapsed().as_micros());
    });
    if let Err(e) = launch { println!("[jit-boot] widget fonts on demand ({e})"); }
}

/// How long an app has to run after its first frame for its launch to count as good.
const CAME_UP: Duration = Duration::from_secs(30);

/// The launches of `app` on this machine that did not come up.
fn launch_strikes(app: &str) -> LaunchStrikes { LaunchStrikes::new(format!("/cache/launch/{app}")) }

/// Marks the launch's generation until the app has come up. The mark is on the store when this
/// returns: the linked code runs after it, and may take the machine down at once.
fn mark_launch(app: &'static str) {
    let Some(name) = POOL_LAUNCH.get().map(|launch| launch.code.mark()) else { return };
    let marks = launch_strikes(app);
    if let Err(e) = marks.enter(&name) { return println!("[jit-boot] {app}: this launch leaves no mark ({e})"); }
    let mark = name.clone();
    let spawned = std::thread::Builder::new().name("launch-mark".into()).spawn(move || {
        let _kept = relax_compiler::zone_alloc::kept();
        let up = || if supervisor::is_active() { supervisor::shown_for() } else { APP_FIRST_FRAME.get().map(Instant::elapsed) };
        while up().is_none_or(|up| up < CAME_UP) && !supervisor::returned() {
            if app_ended() { return; }
            std::thread::sleep(Duration::from_secs(1));
        }
        if let Err(e) = marks.came_up(&mark) { println!("[jit-boot] {app}: the mark of its launch stays ({e})"); }
    });
    if let Err(e) = spawned {
        println!("[jit-boot] {app}: nobody waits for this launch to come up ({e})");
        // (a good launch must not count as a strike)
        if let Err(e) = launch_strikes(app).came_up(&name) { println!("[jit-boot] {app}: the mark of its launch stays ({e})"); }
    }
}

/// Runs an app linked from the pool. Its front end stays unloaded until a domain load, a genuine
/// miss, a prewarm request or an edit asks for it, and no thread waits for that. Startup settles
/// at first present.
pub(super) fn run_pool_launch(
    pal: &'static KernelPalTable, outcome: PoolLinkOutcome, target: &AppTarget, inputs: BootInputs, manifest: &JitBootManifest, prof: BootProf,
) -> bool {
    let PoolLinkOutcome { unit, entry, ctors, main, lang, callbacks, frames,
        mapped_o3_baseline, mapped_o3_pgo, .. } = outcome;
    let roots: std::collections::BTreeSet<_> = [entry, main].into_iter().chain(lang)
        .chain(ctors.iter().chain(&callbacks).copied()).collect();
    let required = roots.len() as u64;
    let linked = roots.iter().filter(|&&id| unit.fns[id as usize].is_compiled()).count() as u64;
    let started = prof.t0;
    let total_slots = unit.fns.len();
    // A closed offline image has no call history to separate hot and cold.
    // Its complete static order is the prediction. Prelinked bodies stay
    // unobserved: only real calls join the run's order.
    let closed = unit.observed_startup().is_empty() && unit.start_order.len() == total_slots
        && mapped_o3_baseline + mapped_o3_pgo == total_slots as u64;
    let hydrate = unit.hydrate.clone();
    let up = Box::into_raw(unit);
    // SAFETY: the launch committed this Unit; it is leaked for the device's lifetime.
    unsafe { super::edits::set_app_unit(up) };
    use jit::pool_demand::{CohortPrelink, PrelinkOrder, PrelinkStart};
    let (order, start) = PrelinkOrder::for_launch(pal.cpu_count, closed);
    // SAFETY: take the immutable launch view before the hydrator or any
    // program thread can run. This Unit remains pinned until power-off.
    let prelink = unsafe { jit::pool_demand::prepare_prelink_with_cohort(up, order, Some(Path::new("/cache"))) };
    // (slabs have every body: there is nothing to link)
    let code = if prelink.is_none() { "slabs" } else { "packs" };
    let by_pool_slabs = prelink.is_none() && target.app_id == "makepad-wm"
        && POOL_LAUNCH.get().is_some_and(|launch| matches!(launch.code, LaunchCode::Pool(_)));
    let CohortPrelink { task, cohort, record, after_present } = prelink
        .unwrap_or(CohortPrelink { task: None, cohort: 0, record: None, after_present: None });
    if let Some(record) = &record { crate::provided_host::register_early_prelink(record.early_ready()); }
    // The image's startup cohort links before entry, frame-sorted on every core:
    // startup then links nothing on demand. Without one, only a single core replays
    // its order before entry. Spare cores leave startup's calls to link on demand with
    // the storage to themselves: a speculative order beside them would compete for every read.
    let before_entry = task.filter(|_| cohort != 0 || start == PrelinkStart::BeforeEntry);
    // Only a single-core closed image replays its whole order before entry.
    // Every other prelink leaves resident pack pages after the first frame.
    let replays_image = closed && start == PrelinkStart::BeforeEntry && cohort == 0;
    let lifecycle = o3_prewarm::lifecycle();
    lifecycle.code_running();
    mark_launch(target.app_id);
    println!("[jit-boot] {}: PoolV2 launch ready from {code} ({total_slots} slots, {frames} frames, startup cohort {cohort}) in {} ms",
        target.app_id, prof.t0.elapsed().as_millis());
    hydrate.set_on_urgent(Box::new(|| { o3_prewarm::lifecycle().request_front(); }));
    let worker_gate = Arc::downgrade(&hydrate);
    hydrate.set_on_worker_start(Arc::new(move || {
        if worker_gate.upgrade().is_some_and(|gate| gate.is_urgent()) { set_hydration_interactive(pal); } else { set_boot_background(pal); }
    }));
    let address = up as usize;
    let worker_target = target.clone();
    let worker_gate = hydrate.clone();
    let inputs = Arc::new(inputs);
    let app_inputs = inputs.clone();
    let hydrate_work = move || {
        let (hydrate, target, lifecycle) = (worker_gate, worker_target, o3_prewarm::lifecycle());
        if !lifecycle.begin_hydration() { return; }
        let _hold = lifecycle.hold();
        println!("[jit-boot] {}: front requested ({:?})", target.app_id, hydrate.first_demand());
        let restored = match inputs.current_tree().zip(LaunchFence::of_boot()) {
            Some((tree, fence)) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore_front_for_hydration(address as *mut Unit, &hydrate, &inputs, &target, tree, total_slots, &fence)
            })).unwrap_or_else(|_| Err("jit-hydrate panicked during front restore".into())),
            None => Err("the sources changed since the launch".into()),
        };
        set_boot_background(pal);
        match restored {
            Ok(()) => { lifecycle.front_attached(); }
            Err(err) => {
                println!("[FAIL] jit-boot: {} front restore failed ({err}); the run keeps its pooled code", target.app_id);
                lifecycle.front_failed(&err);
                hydrate.mark_failed(err);
            }
        }
    };
    run_warm_main(pal, up, target, prof, || {
        let gate = hydrate.clone();
        o3_prewarm::lifecycle().on_front_request(move || {
            let _kept = relax_compiler::zone_alloc::kept();
            let thread = std::thread::Builder::new().name("jit-hydrate".into()).stack_size(8 << 20);
            if let Err(e) = thread.spawn(hydrate_work) {
                let err = format!("Cannot start jit-hydrate: {e}");
                o3_prewarm::lifecycle().front_failed(&err);
                gate.mark_failed(err);
            }
        });
        #[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
        let warm_fonts = target.hal_backend == backend_id::MALI && pal.cpu_count > 1 && cohort != 0;
        let prepare = move || {
            if let Some(task) = before_entry {
                task();
                #[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
                if warm_fonts { preload_widget_fonts(pal); }
            }
        };
        // A desktop whose sources changed since the link runs all the same, but cannot link again.
        if target.supervised_edits || supervisor::is_desktop(target) && app_inputs.current_tree().is_some() {
            supervisor::launch_first(up, target, &app_inputs, manifest, relax_compiler::run::LinkedEntry { main, lang, ctors }, prepare)
        } else {
            spawn_app_main_slots(up, target, ctors, main, lang, prepare)
        }
    }, || {
        let obs = jit_obs().snapshot();
        let front = match hydrate.state() {
            jit::HydrateState::Deferred => FrontStatus::NotNeeded,
            jit::HydrateState::Hydrating => FrontStatus::Pending,
            jit::HydrateState::Ready => FrontStatus::Ready,
            jit::HydrateState::Failed => FrontStatus::Failed,
        };
        println!("[jit-boot] {}", LaunchVerdict {
            version: LaunchVerdict::VERSION, generation: obs.identity.pool_gen, miss: None,
            required, linked, missing: required - linked, compiled: obs.counters.fns_compiled,
            demand: obs.counters.direct_installs, urgent: obs.counters.frontend_starts, front,
            first_present_us: APP_FIRST_FRAME.get().map(|t| t.duration_since(started).as_micros() as u64),
            elapsed_us: started.elapsed().as_micros() as u64,
        });
        // Prelink and the first frame share mapped proofs and packs. Drop
        // these clean pages on the boot worker after both reads. A full
        // replay before entry already released its own.
        if !replays_image { jit::pool_demand::release_resident(&hydrate); }
        if by_pool_slabs { o3_prewarm::note_desktop_slabs(); }
        start_o3_prewarm_services(pal, up, target);
        settle_startup();
        if let Some(task) = after_present { link_after_present(pal, task); }
    })
}
