//! PoolV2-direct launch: the app linked from one sealed generation, with no resolve, build
//! script, crate load or front restore. Every check runs before any of the generation's code
//! does, and a refusal leaves a cold boot to run instead.

use super::*;
use makepad_os_core::jit_manifest::{optional_imports, receiver_cpu_features, select_pool_app, PoolApp, PoolBootRefusal, SealField};
use makepad_os_core::pool_wire::{recipe::AppSeal, NeverCancel, PoolLease, PoolReader, SourceFence};
use crate::wm_domains::{PoolLaunch, POOL_LAUNCH};
use relax_compiler::cache::pool_runtime::{AppFactEnv, PoolGenerationLease, ResidentRecording};
use relax_compiler::codedb::{self, DemandFront, DirectoryStore, SealedStore};
use relax_compiler::jit::cache_target::{MakepadOsTarget, TargetPool};
use relax_compiler::cache::pool_record::{PoolRecorder, PrewarmSlotError};
use makepad_os_core::pool_wire::{index::Binding, Digest32, FrontStatus, LaunchVerdict, TierVerdict};
use o3_prewarm::{Pause, PoolBurst, PoolPrewarmBatch, PoolStop, PoolWork, PrewarmRuntimeContext, SourceVersions};
use relax_compiler::domain;
use relax_compiler::jit::pool_demand::ClosedReach;
use relax_compiler::jit::pool_link::{PoolHost, PoolLinkError, PoolLinkOutcome, PoolLinkRequest};
use relax_compiler::jit::{jit_obs, FallbackReason, PoolDemandRequest};
use std::sync::RwLock;

/// One measured source generation shared by the private front and all
/// machine code captured before the first frame.
pub(super) struct ColdImage {
    seal: AppSeal,
    app: PoolApp,
    target: MakepadOsTarget,
    source: SourceFence,
    overlay: u64,
}

pub(super) struct ColdRecording {
    image: ColdImage,
    recording: ResidentRecording,
}

impl ColdImage {
    pub(super) fn measure(inputs: &BootInputs, target: &AppTarget, manifest: &JitBootManifest) -> Option<Self> {
        if PoolBackendMode::selected() != PoolBackendMode::PoolV2 { return None; }
        let versions = inputs.current_tree()?.versions;
        let app = jit_cache::pool_app(target.app_id)?;
        let partition = PoolTarget::parse(&relax_compiler::codegen_id::target_tag())?;
        let resident = MakepadOsTarget::resident()?;
        let cfgs: Vec<_> = inputs.session.options.cfgs.iter().map(String::as_str).collect();
        let seal = jit_cache::pool_seal(inputs.pal, versions, manifest, app, partition, &cfgs, inputs.pal.jit_image_sha256)
            .inspect_err(|e| println!("[jit-boot] {}: unsealed cold launch ({e})", target.app_id)).ok()?;
        Some(Self { seal, app, target: resident, source: SourceFence { sequence: versions.0, seal: seal.source_seal }, overlay: versions.1 })
    }

    pub(super) fn begin(self, unit: &mut Unit, root: u32, entry: DefId) -> Result<(Cache, ColdRecording), String> {
        let mut cache = Cache::open_pool_for_unit(unit)?;
        // The shim compares both clocks inside each persistent rename,
        // including the final root switch. No live code may enter yet.
        let commit = shim::with_source_fence((self.source.sequence, self.overlay), b"/cache/codedb/", ||
            codedb::write_embedded(Path::new("/cache"), self.seal, self.source, unit, root))
            .map_err(|e| format!("cold CodeDB: {e:?}"))?;
        jit_obs().inc_codedb_logical_bytes(commit.root_len + commit.segments.iter().map(|s| s.len).sum::<u64>());
        let recording = owner::call(owner::Class::Program, || {
            ResidentRecording::start(&mut cache, unit, self.seal, root, entry, Some((self.target, optional_imports(self.app))), &[])
        })?;
        Ok((cache, ColdRecording { image: self, recording }))
    }
}

impl ColdRecording {
    pub(super) fn publish(&self, inputs: &BootInputs, up: *mut Unit) -> Result<u64, String> {
        use relax_compiler::cache::pool_publish::PublishRequest;
        let _kept = relax_compiler::zone_alloc::kept();
        // SAFETY: the settle worker runs off-owner and the resident Unit
        // stays pinned for the device's lifetime.
        let image = unsafe { self.recording.snapshot(up) }?;
        let (source, overlay_gen) = (self.image.source, self.image.overlay);
        if jit_cache::source_versions(inputs.pal) != Some((source.sequence, overlay_gen)) {
            return Err("cold pool source changed".into());
        }
        let start = std::time::Instant::now();
        let done = self.recording.publish(image, relax_compiler::store::makepados_pool(),
            PublishRequest { source, overlay_gen, attempts: 4, cancel: &NeverCancel })?;
        jit_obs().record_timing_ms(jit::ObsTiming::Publish, start.elapsed().as_secs_f64() * 1e3);
        let generation = done.selector.current.generation;
        jit_obs().set_generations(source.sequence, generation);
        CAPTURE.set(Capture { seal: self.image.seal, versions: (source.sequence, overlay_gen),
            recorder: self.recording.recorder() }).map_err(|_| "duplicate resident recorder")?;
        if let Err(why) = self.image.hold_launch(inputs, done.selector.current) {
            println!("[jit-boot] cold PoolV2 generation {generation} is not held for child launches ({why})");
        }
        Ok(generation)
    }
}

impl ColdImage {
    /// Holds the published generation for the run, as a linked launch does, so child launches
    /// find a lease, this receiver's seal and its source fence.
    fn hold_launch(&self, inputs: &BootInputs, published: makepad_os_core::pool_wire::GenTuple) -> Result<(), String> {
        let partition = PoolTarget::parse(&relax_compiler::codegen_id::target_tag()).ok_or("unknown pool partition")?;
        let lease = PoolGenerationLease::pin(relax_compiler::store::makepados_pool().clone())
            .map_err(|e| format!("{e:?}"))?.ok_or("no selected generation")?;
        if lease.selector().current != published || jit_cache::source_versions(inputs.pal) != Some((self.source.sequence, self.overlay)) {
            return Err("pool or sources changed after cold publication".into());
        }
        POOL_LAUNCH.set(PoolLaunch { lease, seal: self.seal, source: self.source, overlay_gen: self.overlay,
            abi_flags: receiver_cpu_features(partition), session: inputs.session.clone(),
            current: Arc::new(RwLock::new(self.source)), workers: active_o3_tuning().baseline_workers.max(1),
            pal: inputs.pal, receivers: Default::default() }).map_err(|_| "a launch generation is already held".to_string())
    }
}

/// Why a launch did not run from the code pool.
pub(super) enum PoolMiss {
    Refused(PoolBootRefusal),
    Read(String),
    Link(PoolLinkError),
}

impl PoolMiss {
    /// The fallback the run's `[jit-obs]` record names. None: the run never asked the pool.
    fn fallback(&self) -> Option<FallbackReason> {
        Some(match self {
            PoolMiss::Refused(PoolBootRefusal::Disabled) => return None,
            PoolMiss::Refused(PoolBootRefusal::NoGeneration) | PoolMiss::Read(_) => FallbackReason::StoreUnavailable,
            PoolMiss::Refused(PoolBootRefusal::NoApp) | PoolMiss::Link(PoolLinkError::MissingCompulsoryObject(_)) => FallbackReason::NoCandidate,
            PoolMiss::Refused(_) | PoolMiss::Link(PoolLinkError::AppSealMismatch) => FallbackReason::ProofRejected,
            PoolMiss::Link(_) => FallbackReason::LinkFailed,
        })
    }
}

impl std::fmt::Display for PoolMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolMiss::Refused(why) => write!(f, "{} ({why})", why.label()),
            PoolMiss::Read(why) => write!(f, "read ({why})"),
            PoolMiss::Link(e) => write!(f, "link ({e})"),
        }
    }
}

/// Links `target`'s app from the current generation on one lease. This receiver's seal (PAL,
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
    // A cold pool refuses before any source is hashed.
    let lease = PoolGenerationLease::pin(relax_compiler::store::makepados_pool().clone())
        .map_err(|e| PoolMiss::Read(format!("{e:?}")))?
        .ok_or(Refused(PoolBootRefusal::NoGeneration))?;
    let cfgs: Vec<&str> = inputs.session.options.cfgs.iter().map(String::as_str).collect();
    let seal = jit_cache::pool_seal(pal, versions, expected, app, partition, &cfgs, pal.jit_image_sha256).map_err(|miss| Refused(miss.into()))?;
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
        workers: makepad_cpu_budget::cores().min(pal.cpu_count).max(1) as usize, cancel: &*cancel,
    };
    let demand = PoolDemandRequest { facts: facts.clone(), abi_flags, reach: ClosedReach::default(), cancel: cancel.clone() };
    let (outcome, ()) = jit::pool_link::launch_paged_if(&lease, &request, demand, || Ok(()),
        || jit_cache::source_versions(pal) == Some(versions)).map_err(|e| match e {
            PoolLinkError::MissingCompulsoryObject(id) if id == seal.key.app_id_digest => match stored_refusal(&lease, &seal) {
                Some(refusal) => {
                    if refusal == PoolBootRefusal::SealMismatch(SealField::Source) {
                        println!("[jit-boot] {}: sources beyond the mounted packs:{}", target.app_id, jit_cache::local_sources(pal));
                    }
                    Refused(refusal)
                }
                None => PoolMiss::Link(e),
            },
            e => PoolMiss::Link(e),
        })?;
    jit_obs().set_generations(versions.0, lease.backend().1.selector().current.generation);
    let _ = POOL_LAUNCH.set(PoolLaunch { lease, seal, source, overlay_gen: versions.1, abi_flags,
        session: inputs.session.clone(), current: request.current, workers: request.workers, pal, receivers: Default::default() });
    Ok(outcome)
}

/// A paged generation finds an app's image by its whole seal, so a receiver whose seal differs in
/// any field finds no app at all. The seal stored under the app's key names the field that differs.
fn stored_refusal<R>(lease: &PoolGenerationLease<R>, seal: &AppSeal) -> Option<PoolBootRefusal>
where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    use makepad_os_core::pool_wire::{index::Index, page::{Catalog, PageKind}};
    use relax_compiler::cache::{pool_index::{is_paged, MappedAppPage}, pool_pack::{read_root, WireSha}};
    let tuple = lease.selector().current;
    let root = read_root(lease, lease, tuple, &NeverCancel).ok()?;
    if !is_paged(&root) {
        return select_pool_app(&Index::decode_with(&root, tuple, &WireSha, &NeverCancel).ok()?, seal).err();
    }
    let entry = Catalog::decode(&root, tuple, &WireSha).ok()?.pages_of(seal.key, PageKind::Image).ok()?.next()?.ok()?;
    let page = MappedAppPage::open(lease, &entry, &NeverCancel).ok()?;
    select_pool_app(&page.open_cold_index(&NeverCancel).ok()?, seal).err()
}

/// Logs a refused launch and records its fallback. Nothing of the generation ran.
pub(super) fn refused(target: &AppTarget, miss: &PoolMiss) {
    println!("[jit-boot] {}: PoolV2 launch refused: {miss}; cold boot", target.app_id);
    if let Some(reason) = miss.fallback() { jit_obs().record_fallback(None, reason); }
}

/// A cold launch retains its recorder after the initial commit. A warm
/// launch creates one only while attaching the requested front.
struct Capture {
    seal: AppSeal,
    versions: SourceVersions,
    recorder: Arc<PoolRecorder>,
}
static CAPTURE: OnceLock<Capture> = OnceLock::new();

pub(super) fn attach_launch_generation(app: &str, stage: &jit::PoolStage, cache: &mut Cache) -> Result<(), String> {
    let _kept = relax_compiler::zone_alloc::kept();
    let launch = POOL_LAUNCH.get().ok_or("missing PoolV2 lease")?;
    let target = MakepadOsTarget::resident().ok_or("unknown resident target")?;
    let imports = optional_imports(jit_cache::pool_app(app).ok_or("unknown pool app")?);
    let recorder = cache.resume_embedded(stage, target, imports)?;
    CAPTURE.set(Capture { seal: launch.seal, versions: (launch.source.sequence, launch.overlay_gen), recorder })
        .map_err(|_| "duplicate resident recorder")?;
    println!("[jit-boot] {app}: front attached to the launch generation {}", launch.lease.selector().current.generation);
    Ok(())
}

struct PoolBatch {
    ctx: &'static PrewarmRuntimeContext,
    capture: &'static Capture,
}

pub(super) fn open_pool_batch(ctx: &'static PrewarmRuntimeContext,
    app: Option<&'static makepad_os_core::jit_prewarm::PrewarmAppSpec>, versions: SourceVersions)
    -> Result<Option<PoolWork>, PoolStop> {
    let Some(capture) = CAPTURE.get() else {
        return if app.is_none() { Ok(None) } else { Err(PoolStop::Failed("unsealed launch".into())) };
    };
    if versions != capture.versions || POOL_LAUNCH.get().is_some_and(|launch| {
        launch.seal != capture.seal || !launch.current.try_read().is_ok_and(|s| *s == launch.source)
    }) { return Err(PoolStop::Edited); }
    if let Some(spec) = app.filter(|a| a.app_id != ctx.primary_app_id) {
        let launch = POOL_LAUNCH.get().ok_or_else(|| PoolStop::Failed("missing WM generation".into()))?;
        let child = PoolApp::child(spec.app_id).filter(|a| a.child_spec() == Some(spec))
            .ok_or_else(|| PoolStop::Failed("unknown child".into()))?;
        let target = MakepadOsTarget::resident().ok_or_else(|| PoolStop::Failed("unknown resident target".into()))?;
        let partition = PoolTarget::parse(target.tag()).ok_or_else(|| PoolStop::Failed("unknown partition".into()))?;
        crate::provided_host::check_pool_receiver(ctx.pal).map_err(|e| PoolStop::Failed(e.to_string()))?;
        let current = move || (launch.source.sequence, launch.overlay_gen) == versions
            && jit_cache::source_versions(ctx.pal) == Some(versions)
            && launch.current.try_read().is_ok_and(|s| *s == launch.source);
        if !current() { return Err(PoolStop::Edited); }
        let seal = child.child_seal(partition, &launch.seal).map_err(|e| PoolStop::Failed(e.to_string()))?;
        return Ok(Some(PoolWork::Child { seal, build: Box::new(move |pause| {
            if !current() { return Err(PoolStop::Edited); }
            let image = record_child(ctx, child, target, seal, pause);
            if !current() { return Err(PoolStop::Edited); }
            image
        }) }));
    }
    Ok(Some(PoolWork::Promote(Box::new(PoolBatch { ctx, capture }))))
}

/// A recorder needs a fresh slot table and signs its own app's environment.
/// Copy the loaded child's dependency graph under a front read before parsing.
/// No WM slot, constructor, execution observation or code certificate is reused.
fn child_front(prog: &Program, root: u32) -> Result<impl FnOnce() -> Result<(Program, u32), String>, String> {
    use relax_compiler::preload::PreCrate;
    if prog.has_edit_versions() || root as usize >= prog.crates.len() {
        return Err("child front changed".into());
    }
    let session = prog.session.clone();
    let sources = prog.sources.clone();
    let (simd, overflow) = (prog.std_simd, prog.std_overflow_checks);
    let mut pre = relax_compiler::std_pre_crates(&session, simd, overflow);
    let std_count = pre.len();
    if (root as usize) < std_count { return Err("invalid child root".into()); }
    let mut indices: Vec<_> = (0..std_count).collect();
    let mut envs = std::collections::HashMap::new();
    for (i, c) in prog.crates.iter().enumerate().take(root as usize + 1).skip(std_count) {
        if !prog.crate_sees(root, i as u32) {
            indices.push(usize::MAX);
            continue;
        }
        let mut deps = Vec::new();
        let mut image_deps = Vec::new();
        let mut image_dep_names = Vec::new();
        for &(alias, k) in &c.deps {
            let index = indices.get(k as usize).copied().filter(|&n| n < pre.len()).ok_or("invalid child dependency")?;
            let names = (prog.syms.str(alias).to_string(), pre[index].name.clone());
            if index >= std_count { deps.push(names.clone()); }
            image_dep_names.push(names);
            image_deps.push(index);
        }
        let input = PreCrate { name: prog.syms.str(c.name).into(), root: c.root_path().into(),
            edition: c.edition, cfg: c.cfg.clone(), proc_macro: c.proc_macro, is_bin: c.is_bin,
            harness: c.harness, deps, image_deps, image_dep_names };
        indices.push(pre.len());
        let env = c.env().ok_or("missing child crate environment")?;
        if envs.insert(input.key(), env.clone()).is_some_and(|old| old.node() != env.node()) {
            return Err(format!("ambiguous child environment for {}", input.name));
        }
        pre.push(input);
    }
    let root = indices[root as usize] as u32;
    Ok(move || {
        // Child build outputs are per graph node. Expansion must see them
        // before any preload worker can fall back to the WM's namesakes.
        let mut prog = Program::new(&session);
        prog.sources = sources;
        prog.std_simd = simd;
        prog.std_overflow_checks = overflow;
        for (key, env) in envs { prog.set_crate_env(key, env); }
        prog.preload(pre.clone());
        let (core, _) = relax_compiler::load_std_crates(&session, &mut prog)?;
        for c in pre.into_iter().skip(std_count) {
            let deps = c.image_dep_names.into_iter().zip(c.image_deps)
                .map(|((alias, _), n)| (prog.syms.intern(&alias), n as u32)).collect();
            let k = prog.load_crate_deferred(&c.name, &c.root, c.edition, c.cfg, deps)?;
            let krate = &mut prog.crates[k as usize];
            krate.proc_macro = c.proc_macro;
            krate.is_bin = c.is_bin;
            krate.harness = c.harness;
        }
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        if !prog.errors.is_empty() { return Err(prog.errors.join("\n")); }
        prog.boot_files = prog.files.len();
        Ok((prog, root))
    })
}

/// Retire the private compilation on every exit, including cancellation or unwind.
struct ChildUnit(Box<Unit>);

impl Drop for ChildUnit {
    fn drop(&mut self) {
        // SAFETY: off-owner, all precompile workers joined. Nothing entered the child.
        unsafe { jit::retire_unit(&mut *self.0); }
    }
}

fn record_child(ctx: &PrewarmRuntimeContext, app: PoolApp, target: MakepadOsTarget, seal: AppSeal,
    pause: &Pause<'_>) -> Result<TargetPool, PoolStop> {
    let spec = app.child_spec().ok_or_else(|| PoolStop::Failed("missing child spec".into()))?;
    // The domain registry resolves the exact package and features, including aliases
    // and any crate versions already shared with the WM.
    // SAFETY: the boot Unit is pinned and this is the off-owner coordinator.
    let loaded = unsafe { domain::load_package_for_prewarm(ctx.up, spec.package_name, &spec.cargo_flags()) }
        .map_err(PoolStop::Failed)?;
    let mut roots = loaded.ctor_slots;
    roots.push(loaded.main_slot);
    // O3 counters belong to the running Unit. Keep the child's installed code
    // there for relaunches, even if the separate persistent capture fails.
    // SAFETY: the boot Unit is pinned and the walk joins all workers.
    let walk = unsafe { jit::try_precompile_o3_parallel(ctx.up, &roots, ctx.tuning.prewarm_workers, pause, &|_| {}) };
    // SAFETY: the walk joined every worker. Release its scratch before
    // constructing the independent child capture.
    unsafe { jit::reclaim_for_prewarm(ctx.up) };
    walk.map_err(PoolStop::Retry)?;
    // The private front below grows with no yield point of its own. Stop between its stages
    // when RAM runs short or the request is cancelled; other pauses wait for the next walk.
    let headroom = || pause().map(drop).map_err(|why| PoolStop::Retry(why.into()));
    headroom()?;
    let parse = {
        let _read = jit::front_read("prewarm child inputs");
        // SAFETY: the boot unit is pinned and a front read protects this
        // program until we have copied the child graph and environments.
        let prog = unsafe { &*std::ptr::addr_of!((*ctx.up).prog) };
        child_front(prog, loaded.root_crate).map_err(PoolStop::Failed)?
    };
    let (prog, root) = parse().map_err(PoolStop::Failed)?;
    headroom()?;
    // Auxiliary units use the host allocator, so they cannot certify a
    // program that supplies its own.
    if jit::global_allocator_linked_by(&prog, root).is_some() {
        return Err(PoolStop::Failed("child requires its own global allocator".into()));
    }
    let core = prog.prelude_crate.ok_or_else(|| PoolStop::Failed("missing core".into()))?;
    let module = prog.crates[root as usize].root_mod;
    let entry = prog.syms.get("main").and_then(|sym| prog.lookup_in_module(module, sym, false, &mut Vec::new()))
        .filter(|&d| prog.def(d).kind == DefKind::Fn).ok_or_else(|| PoolStop::Failed("missing child main".into()))?;
    let mut tcx = relax_compiler::tcx::Tcx::new();
    tcx.collect_declarations(&prog);
    let mut private = ChildUnit(Unit::new(prog, tcx, core));
    let u = &mut *private.0;
    // As with the macro host, process-wide tier workers belong to the running app.
    u.aux = true;
    u.tier1 = None;
    u.tcx.check_coherence(&u.prog);
    if !u.tcx.errors.is_empty() { return Err(PoolStop::Failed(u.tcx.errors.join("\n"))); }
    let errors = domain::boot_unit_errors(u);
    if !errors.is_empty() { return Err(PoolStop::Failed(errors.join("\n"))); }
    let mut cache = Cache::open_pool_for_unit(u).map_err(PoolStop::Failed)?;
    // Only this worker can reach the private unit. Resolve its foreign
    // names and startup slots here, before sharing it with the walk.
    let recording = ResidentRecording::start(&mut cache, u, seal, root, entry,
        Some((target, optional_imports(app))), &[]).map_err(PoolStop::Failed)?;
    u.set_cache(cache);
    let roots: Vec<_> = recording.startup_slots().collect();
    // With tiering off the walk records baseline code. A second tiering Unit
    // would route its counters to unrelated slots in the running program.
    // SAFETY: all compilation goes through the owner and the walk joins its workers.
    let (_, reached) = unsafe { jit::try_precompile_o3_parallel(u, &roots, ctx.tuning.prewarm_workers, pause, &|_| {}) }
        .map_err(PoolStop::Retry)?;
    // The private walk joined. Native address-only thunks have no
    // relocation and the child cannot defer them to its parent.
    for id in reached {
        let f = &u.fns[u.resolve_alias(id) as usize];
        if matches!(*f.key(), FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) {
            return Err(PoolStop::Failed(format!("child requires an unrecordable foreign slot {}", f.name())));
        }
    }
    let mut image = recording.snapshot_child(u).map_err(PoolStop::Failed)?;
    let refused = u.cache.as_ref().ok_or_else(|| PoolStop::Failed("missing child cache".into()))?.stats.unencodable;
    if refused != 0 { return Err(PoolStop::Failed(format!("{refused} child builds could not be certified"))); }
    domain::prelink_child(&mut image);
    Ok(image)
}

impl PoolPrewarmBatch for PoolBatch {
    fn seal(&self) -> AppSeal { self.capture.seal }
    fn recorder(&self) -> &PoolRecorder { &self.capture.recorder }

    fn prepare(&self, missing: &[Binding], burst: &mut PoolBurst, promote: &dyn Fn(Digest32, TierVerdict) -> bool,
        pause: &(dyn Fn() -> Result<bool, &'static str> + Sync)) -> Result<Option<TargetPool>, PoolStop> {
        let recorder = &self.capture.recorder;
        let up = self.ctx.up;
        let limit = burst.limit;
        // Drain completed work first. Only the remaining room belongs
        // to the current election's unpromoted families.
        // SAFETY: the worker runs off-owner and the boot Unit is pinned until power-off.
        let ready = if missing.is_empty() { limit } else {
            unsafe { recorder.prewarm_ready(up, limit, promote) }.map_err(PoolStop::Failed)?
        };
        let roots = if ready < limit {
            // SAFETY: the coordinator keeps the Unit pinned across selection and all owner turns.
            let mut roots = unsafe { recorder.prewarm_slots(up, missing, pause) }.map_err(|why| match why {
                PrewarmSlotError::Paused(reason) => PoolStop::Retry(reason.into()),
                PrewarmSlotError::Failed(reason) => PoolStop::Failed(reason),
            })?;
            burst.select(&mut roots);
            roots.truncate(limit - ready);
            roots
        } else { Vec::new() };
        let build = if roots.is_empty() { Ok(()) } else {
            // SAFETY: the coordinator pins the Unit and the recorder has
            // resolved these slots. All worker requests finish before return.
            unsafe { jit::prewarm_selected_o3(up, roots, self.ctx.tuning.prewarm_workers, pause) }
                .map(|_| ()).map_err(PoolStop::Retry)
        };
        if !missing.is_empty() {
            // Release scratch even if the captures already filled the burst
            // or a pause interrupted it. Idle drains do not sweep the Unit.
            // SAFETY: the pinned runtime has joined all walk workers.
            unsafe { jit::reclaim_for_prewarm(up) };
        }
        build?;
        // SAFETY: the pinned Unit outlives this final drain and snapshot.
        unsafe { recorder.prewarm_snapshot(up, limit, promote) }.map_err(PoolStop::Failed)
    }
}

/// Standalone apps rebuild only for an absent root. A failed
/// authentication, cancelled request or changed tree leaves the unit untouched.
pub(super) fn restore_codedb(up: *mut Unit, gate: &Arc<jit::HydrateGate>, inputs: &BootInputs,
    target: &AppTarget) -> Result<bool, String> {
    // Until sparse fronts support child domains, WM needs the full std prefix
    // and the boot crate registry published into domain::LOADED.
    if target.app_id == "makepad-wm" {
        println!("[jit-boot] {}: CodeDB demand front skipped, child domains share this unit's whole front", target.app_id);
        return Ok(false);
    }
    let launch = POOL_LAUNCH.get().ok_or("missing PoolV2 lease")?;
    let dir = DirectoryStore::partition(Path::new("/cache"), &launch.seal).map_err(|e| format!("{e:?}"))?;
    if !dir.join("root").try_exists().map_err(|e| e.to_string())? { return Ok(false); }
    let check = || {
        if jit_cache::source_versions(inputs.pal) == Some((launch.source.sequence, launch.overlay_gen)) { Ok(()) }
        else { Err("source changed during CodeDB demand".to_owned()) }
    };
    check()?;
    let store = DirectoryStore::new(dir, launch.current.clone());
    let sealed = Arc::new(SealedStore::receiver(store, launch.seal, launch.source));
    let front = DemandFront::open_embedded(sealed.clone(), &inputs.session, "/src", target.package_name)?;
    sealed.hold_embedded_outputs(front.reader().root(), "/tmp/relax").map_err(|e| format!("CodeDB build outputs: {e:?}"))?;
    let stage = gate.stage_codedb_demand(&front, &AtomicBool::new(false))?;
    let mut cache = Cache::open_pool_only(&stage)?;
    attach_launch_generation(target.app_id, &stage, &mut cache)?;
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

/// The launch stays pinned through cold prelink and the subsequent repack.
/// New foreground work withdraws the repack at the next block boundary.
fn repack_after_present(pal: &'static KernelPalTable, unit: usize, record: jit::pool_demand::StartupCohort,
    after_present: Option<impl FnOnce() + Send + 'static>) {
    use makepad_os_core::pool_wire::{Cancel, PoolError};
    use relax_compiler::cache::pool_pack::PoolOpError;
    use relax_compiler::cache::pool_publish::{PublishOutcome, PublishRequest};

    struct RepackCancel;
    impl Cancel for RepackCancel {
        fn cancelled(&self) -> bool {
            makepad_os_jit_host::perf_telemetry::is_touch_active()
                || relax_compiler::postframe::ui_in_episode()
        }
    }

    let Some(launch) = POOL_LAUNCH.get() else { return };
    let ui_busy = gpu().ui_busy();
    let cancel = RepackCancel;
    let thread = std::thread::Builder::new().name("pool-repack".into());
    if let Err(e) = thread.spawn(move || {
        let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool repack");
        set_boot_background(pal);
        // A single idle worker inherits this background job. Keep cohort
        // capture on its own schedule and avoid competing pack streams.
        let captured = relax_compiler::pool::scope(|scope| {
            let _prelink = after_present.map(|task| scope.spawn(task));
            wait_for_cache_idle();
            // SAFETY: the launch Unit stays pinned until power-off. record
            // takes its install-order snapshot on the exclusive owner.
            unsafe { record.record(unit as *mut Unit) }
        });
        match captured {
            Ok((added, demand)) => println!("[jit-boot] startup cohort +{added} of {demand} slots through settled frames"),
            Err(e) => {
                println!("[jit-boot] startup cohort not kept ({e})");
                return;
            }
        }
        if !*STD_VERIFIED.wait() { return; }
        let not_ready = || ui_busy() || cancel.cancelled()
            || relax_compiler::postframe::ui_idle_ns() < 1_000_000_000;
        const MAX_ATTEMPTS: usize = 12;
        for attempt in 1..=MAX_ATTEMPTS {
            let wait_start = Instant::now();
            while not_ready() && wait_start.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(250));
            }
            if not_ready() {
                if attempt < MAX_ATTEMPTS { continue; }
                println!("[jit-boot] startup repack deferred: UI remained busy");
                return;
            }
            let started = Instant::now();
            let request = PublishRequest { source: launch.source, overlay_gen: launch.overlay_gen, attempts: 1, cancel: &cancel };
            match relax_compiler::store::makepados_pool().pool_repack_startup_cohort(request, &launch.seal, Path::new("/cache")) {
                PublishOutcome::Committed(None) => return,
                PublishOutcome::Committed(Some(p)) => {
                    println!("[jit-boot] startup cohort committed in generation {} in {} ms",
                        p.selector.current.generation, started.elapsed().as_millis());
                    return;
                }
                PublishOutcome::Failed { error: PoolOpError::Pool(PoolError::Cancelled), .. }
                | PublishOutcome::Contended { .. } if attempt < MAX_ATTEMPTS => {
                    println!("[jit-boot] startup repack paused (attempt {attempt}/{MAX_ATTEMPTS}, touch={}, episode={}); retrying when idle",
                        makepad_os_jit_host::perf_telemetry::is_touch_active(),
                        relax_compiler::postframe::ui_in_episode());
                    std::thread::sleep(Duration::from_secs(3));
                }
                result => {
                    println!("[jit-boot] startup repack deferred: {result:?}");
                    return;
                }
            }
        }
    }) {
        println!("[jit-boot] startup repack worker unavailable: {e}");
    }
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

/// Runs an app linked from the pool. Its front end stays unloaded until a domain load, a genuine
/// miss, a prewarm request or an edit asks for it. The prewarm coordinator asks after first
/// present when the image lacks full O3 coverage. Startup settles at first present.
pub(super) fn run_pool_launch(
    pal: &'static KernelPalTable, outcome: PoolLinkOutcome, target: &AppTarget, inputs: BootInputs, prof: BootProf,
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
    unsafe {
        jit::set_runtime_unit(up);
        relax_compiler::run::set_running_unit(up);
    }
    use jit::pool_demand::{CohortPrelink, PrelinkOrder, PrelinkStart};
    let (order, start) = PrelinkOrder::for_launch(pal.cpu_count, closed);
    // SAFETY: take the immutable launch view before the hydrator or any
    // program thread can run. This Unit remains pinned until power-off.
    let prelink = unsafe { jit::pool_demand::prepare_prelink_with_cohort(up, order, Some(Path::new("/cache"))) };
    let CohortPrelink { task, cohort, record, after_present } = prelink
        .unwrap_or(CohortPrelink { task: None, cohort: 0, record: None, after_present: None });
    // The last run's calls through its first steady frames (the page's
    // startup cohort) link before entry, frame-sorted on every core: startup then links
    // nothing on demand. Without one, only a single core replays its order
    // before entry. Spare cores leave startup's calls to link on demand with
    // the storage to themselves, and the first present keeps them for the next
    // launch: a speculative order beside them would compete for every read.
    let before_entry = task.filter(|_| cohort != 0 || start == PrelinkStart::BeforeEntry);
    // Only a single-core closed image replays its whole order before entry.
    // Every other prelink leaves resident pack pages after the first frame.
    let replays_image = closed && start == PrelinkStart::BeforeEntry && cohort == 0;
    let lifecycle = o3_prewarm::lifecycle();
    lifecycle.code_running();
    println!("[jit-boot] {}: PoolV2 launch ready ({total_slots} slots, {frames} frames, startup cohort {cohort}) in {} ms",
        target.app_id, prof.t0.elapsed().as_millis());
    hydrate.set_on_urgent(Box::new(|| { o3_prewarm::lifecycle().request_front(); }));
    let worker_gate = Arc::downgrade(&hydrate);
    hydrate.set_on_worker_start(Arc::new(move || {
        if worker_gate.upgrade().is_some_and(|gate| gate.is_urgent()) { set_hydration_interactive(pal); } else { set_boot_background(pal); }
    }));
    let address = up as usize;
    let worker_target = target.clone();
    let worker_gate = hydrate.clone();
    let hydrate_work = move || {
        let (hydrate, target, lifecycle) = (worker_gate, worker_target, o3_prewarm::lifecycle());
        if !lifecycle.wait_front_request() || !lifecycle.begin_hydration() { return; }
        let _hold = lifecycle.hold();
        println!("[jit-boot] {}: front requested ({:?})", target.app_id, hydrate.first_demand());
        let restored = match inputs.current_tree() {
            Some(tree) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore_front_for_hydration(address as *mut Unit, &hydrate, &inputs, &target, tree, total_slots)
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
        let thread = std::thread::Builder::new().name("jit-hydrate".into()).stack_size(8 << 20);
        if let Err(e) = thread.spawn(hydrate_work) {
            let err = format!("Cannot start jit-hydrate: {e}");
            o3_prewarm::lifecycle().front_failed(&err);
            hydrate.mark_failed(err);
        }
        #[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
        let warm_fonts = target.hal_backend == backend_id::MALI && pal.cpu_count > 1 && cohort != 0;
        spawn_app_main_slots(up, target, ctors, main, lang, move || {
            if let Some(task) = before_entry {
                task();
                #[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
                if warm_fonts { preload_widget_fonts(pal); }
            }
        })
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
        start_o3_prewarm_services(pal, up, target);
        settle_startup();
        if let Some(record) = record { repack_after_present(pal, up as usize, record, after_present); }
    })
}
