//! The settle rebuild (MEMSAFE.DESIGN.md R2): once a run has settled, the compile state its cold
//! start built (the program and type context with every interned inference type, the query tables,
//! the bodies, the RIR kept for inlining, the caches) is replaced by the warm-sized state a warm
//! start would map, and the old state is dropped by value. The compiler arena then gets back whole
//! chunks: what the dropped values held and the free slots that sat between them.
//!
//! Nothing is freed in bulk and no thread is quiesced. Safety rests on two rules:
//! - every block is freed by its owner's Drop (the old values are moved out of the Unit and
//!   dropped off the owner; whatever still holds an `Arc` into them keeps it alive);
//! - off the owner, the program and type context are read only through a front read
//!   (`FrontRead::unit` / `FrontRead::of`, whose references cannot outlive it), and the replace
//!   runs on the owner under a front write: no reader holds a reference into the old values
//!   while they are moved out. The owner's own readers are its request frames: the replace is a
//!   Program request, which no pump serves (owner.rs `keeps_job`), so it never runs nested in one.
//!
//! Steps (driver: the run monitor, after a settle; retried while preconditions fail):
//! 1. the entries the cache recorded are written to its stores (off the owner); the collected
//!    image of the program as it is now, encoded under a front read (compiles go on) and committed
//!    to the store -- unless the store holds an image of this program already (a warm start's, or
//!    an earlier rebuild's) and only the interners grew since: step 3 tops those up. Crates added
//!    at run time (an app domain's: modules::add_crates) are in the image too: the program is
//!    listed as a boot would list it (`with_added`), and their stores and the graph of the whole
//!    program are written for it (cache::record_added_crates); the cache stays the boot's;
//! 2. the image restored into a new program and type context, on the monitor thread (it reads
//!    only the image and the stores), and its counts checked against the program's under a front
//!    read: an image the store holds from another process of this program (its interners grew
//!    otherwise) is not this program's, and the next try encodes its own;
//! 3. one owner request under a front write: the counts must be those of the encode (only the
//!    interners may have grown: the new interner is topped up from the live one, so type ids stay
//!    identical), what the old cache recorded since step 1 is written to its stores, the cache is
//!    opened as a warm start opens it and inherits what the old one learned, and the Unit's
//!    compile fields are replaced; the old ones are returned;
//! 4. the old values are dropped on the monitor's thread, then the heap is trimmed.
//! `RELAX_SETTLE_REBUILD=0` turns it off.
//!
//! The monitor asks again a second after a precondition failed; a try that paid for an encode or a
//! restore and then stopped waits longer each time, and one that failed as the last one failed ends
//! the round (`Round::wait`): the same restore a hundred times held the front write and the owner
//! a hundred times, and cost a running game its frames.

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

/// On unless RELAX_SETTLE_REBUILD=0.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_SETTLE_REBUILD").map_or(true, |v| v != "0"))
}

/// The crate list of this launch (kept: the rebuild restores against it, and the crates added
/// at run time after it: `with_added`).
static BOOT: relax_session::sync::Mutex<Option<Vec<crate::preload::PreCrate>>> = relax_session::sync::Mutex::new(None);

pub(crate) fn remember_boot(pre: &[crate::preload::PreCrate]) {
    *BOOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::zone_alloc::kept_with(|| pre.to_vec()));
}

/// Minimum fresh builds or live compiler arena growth since first present before an already-restored warm
/// launch (`COLLECTED_RESTORED`) runs a full `settle_rebuild` (beyond `try_settle`'s query/memo
/// retire and trim).
pub(crate) const WARM_REBUILD_MIN_BUILDS: u64 = 1_000;
pub(crate) const WARM_REBUILD_MIN_COMPILER_GROWTH: u64 = 32 * 1024 * 1024;

/// Pure decision for `warm_worthwhile_stats` (unit-tested directly).
pub(crate) fn warm_worthwhile_counts(added_crates: bool, fresh_builds: u64, compiler_bytes: u64, boot_compiler_bytes: u64) -> bool {
    added_crates
        || fresh_builds >= WARM_REBUILD_MIN_BUILDS
        || (boot_compiler_bytes != 0 && compiler_bytes.saturating_sub(boot_compiler_bytes) >= WARM_REBUILD_MIN_COMPILER_GROWTH)
}

/// Whether a launch that booted from the collected image (`COLLECTED_RESTORED`) has accumulated
/// enough live compile state to benefit from replacing `Program`/`Tcx`/`Cache` via `settle_rebuild`.
/// Returns `(worthwhile, added_crates, fresh_builds, live_compiler_bytes)`.
pub(crate) fn warm_worthwhile_stats(up: *mut Unit, boot_compiler_bytes: u64) -> (bool, bool, u64, u64) {
    let added_crates = BOOT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|boot| {
        let n = boot.len();
        owner::publish(|| unsafe { (*up).prog.crates.len() > n })
    });
    let fresh_builds = crate::jit::COMPILED_FNS.load(Ordering::Relaxed)
        + crate::jit::o2_installed_count()
        + crate::cache::warm_count::get(crate::cache::warm_count::O1V_BUILT)
        + crate::jit::TIER1_INSTALLS.load(Ordering::Relaxed);
    let compiler_bytes = crate::zone_alloc::compiler_stats().1 as u64;
    let worthy = warm_worthwhile_counts(added_crates, fresh_builds, compiler_bytes, boot_compiler_bytes);
    (worthy, added_crates, fresh_builds, compiler_bytes)
}

/// The counts of the collected image the store holds for this run's program: the one a warm start
/// restored whole, then each rebuild's. A rebuild whose program differs from it only in the
/// interners restores that image as it is (no encode): the replace tops the interners up.
static STORED: relax_session::sync::Mutex<Option<Counts>> = relax_session::sync::Mutex::new(None);

/// A warm start restored the whole program from the collected image: the store holds it.
pub(crate) fn remember_restored(prog: &Program, tcx: &Tcx) {
    *STORED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Counts::of(prog, tcx));
}

static REBUILDS: AtomicU32 = AtomicU32::new(0);
static ENCODES: AtomicU32 = AtomicU32::new(0);

/// Rebuilds that encoded and stored a new collected image (the others restored the stored one).
#[cfg(test)]
pub(crate) fn encodes() -> u32 {
    ENCODES.load(Ordering::Relaxed)
}

/// Settle rebuilds done so far.
pub(crate) fn rebuilds() -> u32 {
    REBUILDS.load(Ordering::Relaxed)
}

/// A rebuild is running now (its preconditions held; postframe::activity).
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn running() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

struct Running;
impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Relaxed);
    }
}

/// How many monitor tries (one a second) a rebuild waits for the tier-up tail before it runs anyway.
pub(crate) const TAIL_WAIT: u32 = 60;

pub(crate) enum Outcome {
    Done,
    /// not now (a precondition): the monitor asks again in a second
    Retry(String),
    /// the try paid for an encode or a restore, then stopped. `passing`: on a condition that passes
    /// (a request or a reader waited, a slot was being built), else on the image or the store
    Costly { why: String, passing: bool },
    /// never in this run
    Refused(String),
}

/// A try that paid for an encode or a restore and met a passing condition.
fn busy(why: impl Into<String>) -> Outcome {
    Outcome::Costly { why: why.into(), passing: true }
}

/// The restored image is not this program's: the store's is not taken again (STORED goes), the
/// next try encodes the program's own.
fn misfit(why: impl Into<String>) -> Outcome {
    *STORED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    failed(why)
}

/// A try that paid for an encode or a restore and failed on the image or the stores.
fn failed(why: impl Into<String>) -> Outcome {
    Outcome::Costly { why: why.into(), passing: false }
}

/// The tries of one settle round (the monitor's: a round per first present).
#[derive(Default)]
pub(crate) struct Round {
    pub(crate) tries: u32,
    /// tries that paid for an encode or a restore and stopped
    costly: u32,
    /// what the last of those that did not meet a passing condition failed on (its text before ':')
    failed: Option<String>,
}

impl Round {
    /// How long the monitor waits after `o` (a retry) before it tries again; None ends the round.
    /// A precondition is asked again in a second. A try that paid for an encode or a restore waits
    /// longer each time (1, 2, 4 .. 60 s); one that failed on what the last such try failed on ends
    /// the round (the same image and stores: the next try would do the same), a passing condition
    /// does not. `TAIL_WAIT` + 40 tries end it too.
    pub(crate) fn wait(&mut self, o: &Outcome) -> Option<std::time::Duration> {
        let secs = match o {
            Outcome::Costly { why, passing } => {
                if !passing {
                    let kind = why.split(':').next().unwrap_or(why);
                    if self.failed.as_deref() == Some(kind) {
                        return None;
                    }
                    self.failed = Some(kind.to_string());
                }
                self.costly += 1;
                (1u64 << (self.costly - 1).min(6)).min(60)
            }
            _ => 1,
        };
        (self.tries < TAIL_WAIT + 40).then(|| std::time::Duration::from_secs(secs))
    }
}

impl Outcome {
    /// Why a retry stopped (empty for Done).
    pub(crate) fn why(&self) -> &str {
        match self {
            Outcome::Done => "",
            Outcome::Retry(why) | Outcome::Refused(why) | Outcome::Costly { why, .. } => why,
        }
    }
}

/// What must be equal between the encode and the replace (the interners may only grow).
#[derive(PartialEq, Debug, Clone, Copy)]
struct Counts {
    defs: usize,
    files: usize,
    crates: usize,
    mods: usize,
    tys: usize,
    regions: (usize, usize),
    syms: usize,
    late_syms: usize,
    lists: (usize, usize),
}

impl Counts {
    fn of(prog: &Program, tcx: &Tcx) -> Counts {
        Counts { defs: prog.defs.len(), files: prog.files.len(), crates: prog.crates.len(), mods: prog.mods.len(), tys: tcx.tys.len(),
            regions: tcx.tys.region_counts(), syms: prog.syms.len(), late_syms: prog.syms.late_len(), lists: tcx.tys.list_const_counts() }
    }

    /// The same definitions, files, crates, modules and symbols (the interners aside).
    fn same_items(&self, o: &Counts) -> bool {
        (self.defs, self.files, self.crates, self.mods, self.syms, self.late_syms) == (o.defs, o.files, o.crates, o.mods, o.syms, o.late_syms)
    }

    /// Equal but for the interners, which only grew.
    fn same_program(&self, o: &Counts) -> bool {
        self.same_items(o) && self.tys <= o.tys && self.regions.0 <= o.regions.0 && self.regions.1 <= o.regions.1 && self.lists.0 <= o.lists.0 && self.lists.1 <= o.lists.1
    }
}

/// Counts equal, and rows sampled across the tables: a restore that renumbered anything shows here.
fn compare(old: (&Program, &Tcx), new: (&Program, &Tcx), restored_tys: usize) -> Result<(), String> {
    let (a, b) = (Counts::of(old.0, old.1), Counts::of(new.0, new.1));
    if a != b {
        return Err(format!("counts differ: running {a:?}, restored {b:?}"));
    }
    if old.0.file_paths != new.0.file_paths {
        return Err("file paths differ".into());
    }
    // (a crate's node is in every identity of its definitions: TypeIds folded into code, cache keys)
    if let Some(i) = (0..a.crates).find(|&i| old.0.crates[i].node() != new.0.crates[i].node()) {
        return Err(format!("crate {i}'s graph node differs"));
    }
    let step = |n: usize| (n / 96).max(1);
    for i in (0..a.defs).step_by(step(a.defs)) {
        let d = DefId(i as u32);
        let (x, y) = (old.0.def(d), new.0.def(d));
        if (x.kind, x.name, x.parent, x.file, x.krate, x.scope) != (y.kind, y.name, y.parent, y.file, y.krate, y.scope) || old.0.def_path(d) != new.0.def_path(d) {
            return Err(format!("definition {i} differs"));
        }
    }
    for i in (0..a.syms).step_by(step(a.syms)) {
        if old.0.syms.str(i as u32) != new.0.syms.str(i as u32) {
            return Err(format!("symbol {i} differs"));
        }
    }
    let prefix = (0..restored_tys).step_by(step(restored_tys));
    let tail = (restored_tys..a.tys).step_by(step(a.tys - restored_tys));
    for i in prefix.chain(tail) {
        let t = TyId(i as u32);
        if old.1.tys.kind(t) != new.1.tys.kind(t) {
            return Err(format!("type {i} differs"));
        }
    }
    for i in (0..a.regions.0).step_by(step(a.regions.0)) {
        let r = crate::types::RegionId(i as u32 + 1);
        if old.1.tys.region_kind(r) != new.1.tys.region_kind(r) {
            return Err(format!("region {} differs", r.0));
        }
    }
    for i in (0..a.regions.1).step_by(step(a.regions.1)) {
        let r = crate::types::RegionArgsId(i as u32 + 1);
        if old.1.tys.region_args(r) != new.1.tys.region_args(r) {
            return Err(format!("region args {} differ", r.0));
        }
    }
    Ok(())
}

// The executable mapping and its lease stay with the Unit. A newer selector on
// disk does not change the source the live slots were bound against.
fn pool_fence(gate: &HydrateGate) -> Result<Option<std::sync::RwLockReadGuard<'_, relax_pool_wire::SourceFence>>, Outcome> {
    let Some(bridge) = gate.pool_bridge() else { return Ok(None) };
    if gate.state() == HydrateState::Failed {
        return Err(Outcome::Refused(gate.failure_message().unwrap_or_else(|| "pool hydration failed".into())));
    }
    if !gate.is_ready() { return Err(Outcome::Retry("the pool front is not attached".into())); }
    let fence = match bridge.boot.current.try_read() {
        Ok(fence) => fence,
        Err(std::sync::TryLockError::WouldBlock) => return Err(Outcome::Retry("a pool source edit is in progress".into())),
        Err(std::sync::TryLockError::Poisoned(_)) => return Err(Outcome::Refused("the pool source fence is unavailable".into())),
    };
    if *fence != bridge.boot.launch.source {
        return Err(Outcome::Refused("the pool source changed, restart required".into()));
    }
    Ok(Some(fence))
}

/// Reasons the rebuild can never run in this process.
fn refuse(up: *mut Unit) -> Option<String> {
    // (a refused or undone edit too: its file versions and definitions stay in the tables. The
    // monitor thread asks: the count, not the program's tables, which the owner writes)
    if crate::reload::program_edits() != 0 {
        return Some("a live edit was applied (the collected image no longer describes the program)".into());
    }
    if crate::sandbox::any_live(unsafe { &*up }) {
        return Some("a sandbox module exists".into());
    }
    if BOOT.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        return Some("no boot record".into());
    }
    if unsafe { (*up).retired } {
        return Some("a retired unit".into());
    }
    None
}

/// Reasons not to start now.
fn not_now() -> Option<String> {
    if owner::request_waiting() {
        return Some("a request waits for the owner".into());
    }
    // (its first present, or a program that never presents went quiet at its start)
    if !started() || startup_phase() {
        return Some("still starting".into());
    }
    if RELOADING.load(Ordering::Acquire) > 0 {
        return Some("a reload is in progress".into());
    }
    // a live save seen and not applied yet (its tree settling, a git lock): the restore checks
    // the crates against the files on disk and would take only those before the saved one, a
    // misfit after a costly encode, twice (a live test session held by a git lock, 11-14)
    if crate::reload::save_seen() {
        return Some("a save waits to be applied".into());
    }
    None
}

/// The crates of the program as a boot would list them: the boot's, then each crate added at run
/// time (modules::add_crates: an app domain's) with the dependencies it was loaded with. The
/// collected image of the whole program is recorded and restored against this list.
fn with_added(prog: &Program, boot: &[crate::preload::PreCrate]) -> Vec<crate::preload::PreCrate> {
    let mut pre = boot.to_vec();
    for (ci, c) in prog.crates.iter().enumerate().skip(boot.len()) {
        let deps: Vec<(u32, (String, String))> = c.deps.iter().filter(|&&(_, k)| k as usize != ci && (k as usize) < prog.crates.len())
            .map(|&(alias, k)| (k, (prog.syms.str(alias).to_string(), prog.syms.str(prog.crates[k as usize].name).to_string()))).collect();
        pre.push(crate::preload::PreCrate {
            is_bin: c.is_bin, harness: c.harness,
            name: prog.syms.str(c.name).to_string(), root: c.root_path().to_string(), edition: c.edition, cfg: c.cfg.clone(),
            deps: deps.iter().map(|(_, d)| d.clone()).collect(), proc_macro: c.proc_macro,
            image_deps: deps.iter().map(|&(k, _)| k as usize).collect(), image_dep_names: deps.into_iter().map(|(_, d)| d).collect(),
        });
    }
    pre
}

/// The verdict keys queued so far (borrowck::lazy::VERDICT_KEYS: the background type check's,
/// Gandalf's) go to the cache with the records flushed beside this: their spill is written before
/// the new cache opens the stores, so none waits on the old cache's next write.
fn flush_verdict_keys(u: &mut Unit) {
    let Some(c) = u.cache.as_mut() else { return };
    for (k, v) in crate::borrowck::lazy::take_verdict_keys() {
        c.record_borrowck(k, v);
    }
}

fn trace(what: &str) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("RELAX_SETTLE_TRACE").is_some()) {
        let (rss, peak, extra) = crate::memstat::process_rss();
        eprintln!("relax settle rebuild: {what} (t={:.0} ms; rss {} MB, peak {} MB, {})", crate::clock::ms_since_start(), rss >> 20, peak >> 20, extra.split(';').next().unwrap_or(""));
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

/// The settle's steps off the owner and on it, timed for its summary line: a frame a program
/// thread loses during a settle is matched to the step that ran then (the steps between the
/// restore and the cache open were untimed, and a frame lost there was taken for the settle's).
#[derive(Default)]
struct Steps(Vec<(&'static str, f64)>);
impl Steps {
    fn time<R>(&mut self, what: &'static str, f: impl FnOnce() -> R) -> R {
        let t = Instant::now();
        let r = f();
        self.0.push((what, ms(t)));
        r
    }
    /// An owner call: how long it waited for the owner and how long it held it.
    fn owner<R>(&mut self, what: &'static str, f: impl FnOnce() -> R) -> R {
        let t = Instant::now();
        let (r, t_in, held) = owner::call(owner::Class::Program, || {
            let t_in = Instant::now();
            let r = f();
            (r, t_in, ms(t_in))
        });
        self.0.push((what, held));
        self.0.push(("  its wait for the owner", t_in.duration_since(t).as_secs_f64() * 1e3));
        r
    }
    fn said(&self) -> String {
        self.0.iter().map(|(w, ms)| format!("{} {ms:.1}", w.trim_start())).collect::<Vec<_>>().join(", ")
    }
}

/// The replaced compile state of the Unit, dropped by value off the owner. (The slot fields
/// `calls`, `rir_refs` and `spec` are ids and code: they stay.)
struct Old {
    _prog: Program,
    _tcx: Tcx,
    _lay: crate::layout::Layouts,
    _cache: Option<Box<crate::cache::CacheCell>>,
    _front: std::sync::Arc<FrontShared>,
    _const_failed: std::collections::HashSet<(DefId, Vec<TyId>)>,
    _bodies: crate::fxhash::HashMap<u32, std::sync::Arc<Body>>,
    _old_bodies: crate::fxhash::HashMap<(u32, u32), std::sync::Arc<Body>>,
    _coro_rir: crate::conc::MemoMap<u32, relax_backend::rir::Func>,
    _spec_cached: crate::conc::MemoMap<u32, ()>,
    _unwind_drop_cache: crate::conc::MemoMap<TyId, bool>,
    _unpin_cache: crate::conc::MemoMap<TyId, bool>,
    _core_path_cache: crate::conc::MemoMap<String, Option<DefId>>,
    _ctfe_fn_bodies: relax_session::sync::Mutex<crate::fxhash::HashMap<(DefId, Vec<TyId>), (u64, std::sync::Arc<Body>)>>,
    _query_errors: relax_types::infer::diagnostics::DiagCtxt,
    _rir: Vec<std::sync::Arc<relax_backend::rir::Func>>,
    /// SPCS: summaries and shape keys name the old type context's types (aliases made stay)
    _param_summaries: crate::conc::MemoMap<DefId, std::sync::Arc<crate::lower::shape::MonoParamSummary>>,
    _shape_pool: crate::lower::shape::ShapePool,
}
// SAFETY: every value in `Old` was moved out of the Unit under a front write on the owner; no
// thread holds a reference into it (off-owner readers go through a front read, the owner's own
// request frames are not nested under this one). What is shared with other threads is shared
// through Arcs, whose counts are atomic.
unsafe impl Send for Old {}

/// The state built from the restored image, ready to be moved into the Unit.
struct Fresh {
    prog: Program,
    tcx: Tcx,
    collected: crate::cache::CollectedCache,
    /// its cache, opened before the replace (off the owner thread)
    cache: Option<crate::cache::Cache>,
    /// the image covers crates added at run time (`with_added`)
    added: bool,
}

/// Runs the rebuild. Called by the monitor thread once the run has settled and its collected
/// image is current; `up` is the run's unit.
/// `patient`: the rebuild may still wait for the tier-up tail (`TAIL_WAIT`).
pub(crate) fn run(up: *mut Unit, patient: bool) -> Outcome {
    // SAFETY: the monitor pins the Unit and its hydration gate for this round.
    let gate = unsafe { &(*up).hydrate };
    if gate.pool_bridge().is_some() || owner::publish(|| unsafe { (*up).prog.codedb_generation().is_some() }) {
        // The monitor's settle sweep already released idle RIR and query memos.
        // A sparse Program cannot be represented by the collected graph.
        crate::zone_alloc::compiler_hand_back_idle();
        crate::memstat::trim();
        return Outcome::Done;
    }
    if let Err(outcome) = pool_fence(gate) { return outcome; }
    if let Some(why) = refuse(up) {
        return Outcome::Refused(why);
    }
    if let Some(why) = not_now() {
        return Outcome::Retry(why);
    }
    // the tier-up tail first: a rebuild drops every slot's RIR, and each O3 build still queued
    // then lowers its callees again, which stay pinned while they tier up (a game rebuilt
    // during the tail: 18-22k RIR bodies and 190k query nodes regrown, 400 MB live, against 2k
    // and 250 MB after a rebuild behind it)
    if patient {
        let queued = queue::counts()[2] + TIER_ACTIVE.lock().map_or(0, |a| a.len());
        if queued > 0 {
            return Outcome::Retry("O3 builds are queued".into());
        }
    }
    // the recipe, the session, the images: process state
    let _k = crate::zone_alloc::kept();
    // what the rebuild keeps is the program's state loaded from its images: charged to cache-load
    // (untagged, it was most of the "other" category after a rebuild)
    let _mem = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    RUNNING.store(true, Ordering::Relaxed);
    let _running = Running;
    let t_all = Instant::now();
    let mut steps = Steps::default();
    let rss0 = crate::memstat::resident();
    let boot = BOOT.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap();
    let sess = unsafe { unit_session(up) };
    let Some(mode) = crate::cache::mode_from_env(&sess.options) else { return Outcome::Refused("the cache mode is off".into()) };

    // a pool run's cache, with its front from the pool or built by this run
    let pool = owner::publish(|| unsafe { (*up).cache.as_ref().is_some_and(|c| c.pool_backend() == crate::cache::PoolBackendMode::PoolV2) });
    if pool && (mode != crate::cache::Mode::On || !owner::publish(|| unsafe { (*up).cache.as_ref().is_some_and(|c| c.mode == mode) })) {
        return Outcome::Refused("no writable cache for this pool run".into());
    }
    if !pool && gate.pool_bridge().is_some() {
        return Outcome::Refused("no cache for the attached pool front".into());
    }

    // a slot being built would defer the replace: ask before paying for the encode and restore
    if let Some(i) = owner::publish(|| unsafe { (*up).fns.iter().position(|f| f.is_building() || f.is_inflight(Ordering::Acquire)) }) {
        return Outcome::Retry(format!("slot {i} is being built"));
    }
    // the recorded entries go to the stores now, off the owner: the new cache opens the stores
    // as they are, and an entry recorded but not yet written would be unknown to it (every slot
    // such entries hold compiled again: a large app's settled state grew back to 18k RIR bodies)
    let spill = steps.time("records flushed and taken first (a publish)", || owner::publish(|| unsafe {
        (*up).flush_cache_records();
        flush_verdict_keys(&mut *up);
        (*up).cache.as_mut().and_then(|c| c.spill_take())
    }));
    if let Some(s) = spill {
        if let Err(e) = steps.time("spill written first", || s.write()) {
            return Outcome::Retry(format!("the cache spill failed: {e}"));
        }
    }
    // 1. the collected image of the program now, under a front read (compiles go on); none when
    // the store holds one of this program and only the interners grew since (the replace tops
    // them up). The image borrows the program's arrays, so it goes into the store under the same
    // read: nothing of the program is copied for it.
    let t = Instant::now();
    let Some(inputs) = owner::publish(|| unsafe { (*up).cache.as_ref().map(|c| c.collected_inputs()) }) else {
        return Outcome::Retry("the cache is not in the unit".into());
    };
    let stored = *STORED.lock().unwrap_or_else(|e| e.into_inner());
    // the run's resident cache file pages go first: the encode adds its image to what the old
    // state holds
    steps.time("pages released before the encode", crate::pack::release_resident);
    let (before, encoded, pre) = {
        let _c = crate::zone_alloc::compiler();
        let r = front_read("settle rebuild encode");
        let (prog, tcx) = r.unit(up);
        let before = Counts::of(prog, tcx);
        trace(&format!("the program {before:?}, the stored image {stored:?}, proc-macro world {}", if crate::pmhost::world_alive() { "alive" } else { "none" }));
        let stop = || crate::preempt::writer_waiting() || crate::preempt::is_stopped();
        // crates added at run time (app domains) are in the image too, listed after the boot's
        let pre = with_added(prog, &boot);
        if stored.is_some_and(|s| s.same_program(&before)) {
            (before, false, pre)
        } else {
            let inputs = if pre.len() == boot.len() { inputs } else {
                match inputs.with_added(prog, &pre, boot.len()) {
                    Ok(inputs) => inputs,
                    Err(why) => return Outcome::Refused(format!("the crates added at run time are not recordable: {why}")),
                }
            };
            let (dest, payload) = match inputs.encode_now(prog, tcx, &stop) {
                crate::cache::CollectedRecord::Ready(dest, payload) => (dest, payload),
                crate::cache::CollectedRecord::Current => return Outcome::Retry("the store already holds the image".into()),
                crate::cache::CollectedRecord::Yielded => return busy("the encode yielded to a front writer"),
                crate::cache::CollectedRecord::Failed => return Outcome::Refused("the program is not recordable".into()),
            };
            trace("encoded, before the store write");
            if crate::cache::Cache::commit_collected(None, dest, payload, &stop).is_none() {
                return if stop() { busy("the image write yielded to a front writer") } else { failed("the collected image could not be written") };
            }
            (before, true, pre)
        }
    };
    let added = pre.len() > boot.len();
    if encoded {
        *STORED.lock().unwrap_or_else(|e| e.into_inner()) = Some(before);
        ENCODES.fetch_add(1, Ordering::Relaxed);
    }
    // the cache files' pages this process has resident (the old state's images, read by the
    // encode) go before the new state maps its own: never both at once (they are read-only file
    // pages; a later read faults one back from the page cache)
    steps.time("pages released after it", crate::pack::release_resident);
    let encode_ms = ms(t);
    let encode = if encoded { format!("encode {encode_ms:.1} ms") } else { "no encode (the store holds the program's image)".to_string() };
    trace(&encode);

    // 2. the restore (the image and the stores only)
    let t = Instant::now();
    // what the old state's chunks still hold after the rebuild is counted apart (`memory` arena
    // states: "old"); the new state goes into chunks carved from here on
    crate::zone_alloc::compiler_mark_old();
    let mut fresh = {
        let _c = crate::zone_alloc::compiler();
        // the new state in fresh chunks: compact, not in the old state's partly free ones
        let _f = crate::zone_alloc::compiler_fresh();
        let restored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let images = crate::cache::FrontImages::open(&sess.options).ok_or_else(|| "the front image stores did not open".to_string())?;
            // (the graph of a program with crates added at run time has none of their records:
            // a restore that finds it stale would parse)
            if added && !images.certified(&pre) { return Err("the graph of the program and its added crates is not current".to_string()); }
            images.restore_collected(&sess, &pre)
        }));
        match restored {
            Ok(Ok((prog, tcx, Some(mut collected)))) => {
                // the cache stays the boot's: the added crates are cached by none of its tables
                collected.boot_crates(boot.len());
                Fresh { prog, tcx, collected, cache: None, added }
            }
            Ok(Ok(_)) => return misfit("only a prefix of the program was restored"),
            Ok(Err(why)) => return misfit(format!("the collected image was not restored: {why}")),
            Err(_) => return misfit("the restore panicked"),
        }
    };
    crate::program::share_std_end();
    // the image must be the program's as it is now, but for the interners, which may only have
    // grown since (the replace tops them up): asked under a front read, before the replace takes
    // the front write. Another process of this program may have stored its image since, its
    // interners grown otherwise (a game's second instance on one cache: "regions running 69413,
    // restored 69438", the same restore and front write each second for 100 s): the next try
    // encodes this one's
    let restored = Counts::of(&fresh.prog, &fresh.tcx);
    let (now, prefix_ok) = {
        let r = front_read("settle rebuild counts");
        let (prog, tcx) = r.unit(up);
        let now = Counts::of(prog, tcx);
        let prefix_ok = restored.same_program(&now) && fresh.tcx.tys.is_prefix_of(&tcx.tys);
        // A collected image holds no crate's graph node (Program::restore_collected_batch): the
        // restored crates take the running program's before the cache opens over them, as a warm
        // start's take its graph's (run.rs). Every definition's identity hashes its crate's node
        // (stable::crate_ident): without it, code built after the replace folds other TypeIds than
        // the code before it (a value boxed as `dyn Any` before fails `downcast_mut` after), and
        // the cache keys the crates as another program's.
        if prefix_ok {
            let _c = crate::zone_alloc::compiler();
            let _f = crate::zone_alloc::compiler_fresh();
            fresh.prog.inherit_crate_envs(prog);
        }
        (now, prefix_ok)
    };
    if !before.same_program(&now) {
        return busy("the program changed after the encode");
    }
    if !prefix_ok {
        // Round::wait distinguishes a reused image from an overwrite racing our own encode.
        let head = if encoded {
            "the store's image was overwritten after the encode"
        } else {
            "the store's image is not this program's"
        };
        let detail = if !restored.same_program(&now) {
            format!("running {now:?}, restored {restored:?}")
        } else {
            format!("interned prefix differs (running {now:?}, restored {restored:?})")
        };
        return misfit(format!("{head}: {detail}"));
    }
    let restore_ms = ms(t);
    trace(&format!("restored in {restore_ms:.1} ms"));
    // the new image's pages the restore read go again: the new state faults back what it uses,
    // as a warm start does
    steps.time("pages released after the restore", crate::pack::release_resident);

    // 3. the replace, on the owner under a front write; what the cache recorded so far is
    // written first, off the owner (the replace writes only what comes after this)
    // ... and the new state's cache opened, off the owner too: the new program is this thread's
    // alone until the replace (what the old cache records meanwhile is written by the replace
    // and found by the next start). The records made so far are encoded first in bounded
    // publishes, a batch per owner hold, as the run monitor drains them: the call below takes
    // only what is left (in a cold run thousands, else a long owner hold)
    steps.time("records drained", super::drain_records_bounded);
    let (spill, settings) = steps.owner("the rest flushed and taken on the owner", || unsafe {
        let u = &mut *up;
        u.flush_cache_records();
        flush_verdict_keys(u);
        // (the shared code stores as the run's cache uses them: its stale ones stay stale)
        let shared = u.cache.as_ref().and_then(|c| c.shared_for_rebuild());
        (u.cache.as_mut().and_then(|c| c.spill_take()), (u.opt.clone(), u.tier1.is_some(), u.provided.iter().map(|(k, pc)| (*k, pc.binding)).collect::<Vec<_>>(), shared))
    });
    if let Some(s) = spill {
        if let Err(e) = steps.time("spill written", || s.write()) { return failed(format!("the cache spill failed: {e}")); }
    }
    // A pool cache owns this run's capture hook and dictionary. Reopening
    // would lose both and select stores unrelated to the pinned namespace.
    if !pool {
        let t_open = Instant::now();
        let (opt, tier1, provided, shared) = settings;
        let from = crate::cache::OpenFrom { prog: &fresh.prog, tcx: &fresh.tcx, opt, tier1, global_allocator: crate::jit::global_allocator_static_of(&fresh.prog, false), provided, anchors: None, shared };
        let mut cache = match crate::cache::Cache::open_from(&from, mode, crate::dirs::relax_dir(), Some(&fresh.collected)) {
            Ok(c) => c,
            Err(e) => return failed(format!("the cache did not open: {e}")),
        };
        cache.load_manifest(crate::layout::root_crate());
        fresh.cache = Some(cache);
        trace(&format!("cache opened in {:.1} ms", ms(t_open)));
        steps.0.push(("cache opened", ms(t_open)));
        // and the pages the open read once (indexes, ledgers), before the replace
        steps.time("pages released after the open", crate::pack::release_resident);
    }
    // what was recorded while the cache opened goes the same way, so that the replace's own flush
    // and spill, on the owner under the front write, are only what the last moments added
    let t = Instant::now();
    steps.time("records drained again", super::drain_records_bounded);
    let spill = steps.owner("the rest flushed and taken again", || unsafe {
        let u = &mut *up;
        u.flush_cache_records();
        flush_verdict_keys(u);
        u.cache.as_mut().and_then(|c| c.spill_take())
    });
    if let Some(s) = spill {
        if let Err(e) = steps.time("spill written again", || s.write()) { return failed(format!("the cache spill failed: {e}")); }
    }
    let spill_ms = ms(t);
    let t = Instant::now();
    let replaced = steps.owner("replaced on the owner", || unsafe { replace(up, &sess, mode, fresh, before) });
    let old = match replaced {
        Ok(old) => old,
        Err(o) => return o,
    };
    let replace_ms = ms(t);

    // 4. the old state goes by value, off the owner (on this, the monitor's, thread)
    let t = Instant::now();
    note_replaced_front(&old._front);
    steps.time("old state dropped", || drop(old));
    // the process-wide memos that only grow go too (made again on demand)
    steps.time("memos dropped", || {
        drop_compile_memos();
        relax_types::tcx::drop_process_memos();
    });
    steps.time("shared std dropped", crate::program::drop_shared_std);
    let drop_ms = ms(t);
    steps.time("heap trimmed", crate::memstat::trim);
    steps.time("pages released at the end", crate::pack::release_resident);
    let rss1 = crate::memstat::resident();
    trace("the old state dropped");
    REBUILDS.fetch_add(1, Ordering::Relaxed);
    if crate::run::VERBOSE.load(Ordering::Relaxed) || crate::memstat::enabled() { eprintln!("relax settle rebuild at t={:.0} ms: {}, restore {:.1} ms, spill {:.1} ms, replace on the owner {:.1} ms, old state dropped in {:.1} ms; total {:.1} ms; rss {:.0} -> {:.0} MB; steps (ms): {}",
        crate::clock::ms_since_start(), encode, restore_ms, spill_ms, replace_ms, drop_ms, ms(t_all), rss0 as f64 / 1048576.0, rss1 as f64 / 1048576.0, steps.said()); }
    Outcome::Done
}

/// The front states settle rebuilds replaced, weakly: once the rebuild's in-flight builds end,
/// nothing may hold one (a holder keeps its memos, and with them the cold state's compiler
/// chunks, alive). `memory compiler=1` reports what the ones still alive hold (`replaced_fronts_alive`).
static REPLACED_FRONTS: relax_session::sync::Mutex<Vec<std::sync::Weak<FrontShared>>> = relax_session::sync::Mutex::new(Vec::new());

fn note_replaced_front(f: &std::sync::Arc<FrontShared>) {
    let mut r = REPLACED_FRONTS.lock().unwrap_or_else(|e| e.into_inner());
    r.retain(|w| w.strong_count() > 0);
    r.push(std::sync::Arc::downgrade(f));
}

/// Replaced front states something still holds (`note_replaced_front`), for the memory report.
pub(crate) fn replaced_fronts_alive() -> Vec<std::sync::Arc<FrontShared>> {
    REPLACED_FRONTS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(|w| w.upgrade()).collect()
}

/// Owner request under a front write: checks the program against the encode, finishes the new
/// state (interner top-up, cache, front state) and moves it into the Unit. The old values come
/// back to be dropped elsewhere.
unsafe fn replace(up: *mut Unit, sess: &std::sync::Arc<crate::Session>, mode: crate::cache::Mode, fresh: Fresh, before: Counts) -> Result<Old, Outcome> {
    let t_r = Instant::now();
    let _mem = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    let mut laps: Vec<(&str, f64)> = Vec::new();
    let lap = |w: &'static str, laps: &mut Vec<(&'static str, f64)>| laps.push((w, t_r.elapsed().as_secs_f64() * 1e3));
    // (the steps up to the swap give way to a waiting request: the rebuild is tried again later.
    // While it waits for the front write the owner serves Job and Publish requests, which a reader
    // may wait for: there only a program thread's request is held up)
    let quitting = || crate::jit::QUIT_SEEN.load(Ordering::Relaxed);
    let yielded = || owner::request_waiting() && !quitting();
    let Some(_front) = super::front_write_unless(1000, &|| owner::program_waiting() && !quitting()) else {
        return Err(busy(if owner::program_waiting() && !quitting() { gave_way("front write", t_r) } else { "a front reader held on for 1 s".into() }));
    };
    lap("front write", &mut laps);
    // The proc-macro world stays alive through the rebuild: it is its own unit, program, type
    // context and cache, and nothing of the state replaced here is reachable from it. A hosted
    // call runs as one whole program request, as this replace does, so none is in flight now. One
    // that is breaks that rule: the rebuild waits for it, and the flight recorder says so.
    let calls = crate::pmhost::calls_in_flight();
    if calls != 0 {
        crate::inspect::flightrec::event("settle.hosted-call", &format!("{calls} hosted macro call(s) in flight at the replace"), calls as u64, 0);
        return Err(busy(format!("{calls} hosted macro call(s) in flight")));
    }
    let _f = crate::zone_alloc::compiler_fresh();
    let u = &mut *up;
    let now = Counts::of(&u.prog, &u.tcx);
    if !before.same_program(&now) {
        return Err(busy("the program changed after the encode"));
    }
    for (i, f) in u.fns.iter().enumerate() {
        if f.is_building() || f.is_inflight(Ordering::Acquire) {
            return Err(busy(format!("slot {i} is being built")));
        }
    }
    let Fresh { mut prog, mut tcx, collected: _, cache: fresh_cache, added } = fresh;
    // the types interned since the encode, copied from the live interner: ids stay identical
    let restored_tys = tcx.tys.len();
    tcx.tys.top_up_from(&u.tcx.tys)
        .ok_or_else(|| misfit("the restored image's interner is not a prefix of the running program's"))?;
    // ... and which of those closure types are coroutines. The image holds declarations only, and
    // the slots that stay (their keys name these types) are the only users left: without the mark
    // an async block's type is a plain closure with no `Future` impl, and the next instance built
    // from source over it stops at "failed to normalize body for codegen".
    tcx.inherit_coroutines(&u.tcx);
    lap("top up", &mut laps);
    if yielded() { return Err(busy(gave_way("top up", t_r))); }
    compare((&u.prog, &u.tcx), (&prog, &tcx), restored_tys).map_err(misfit)?;
    // the crates the unit bound (Unit::new, bind_added_provided) keep rustc's layout: the restored
    // program has their marks, as the new layouts below have the opaque types
    for (c, now) in prog.crates.iter_mut().zip(&u.prog.crates) {
        c.rustc_laid = now.rustc_laid;
    }
    if added {
        // the program's own recipes, not the image's: its graph is the boot's (what the cache
        // records the program by) and its load recipe lists each crate as it was loaded
        prog.front_graph = u.prog.front_graph.clone();
        prog.load_recipe = u.prog.load_recipe.clone();
    }
    lap("compare", &mut laps);
    if yielded() { return Err(busy(gave_way("compare", t_r))); }
    // what was recorded since the spill just before this request (a few entries) is written
    // before the new cache takes over: a rebuild never waits for spills
    u.flush_cache_records();
    flush_verdict_keys(u);
    lap("flush", &mut laps);
    if let Some(s) = u.cache.as_mut().and_then(|c| c.spill_take()) {
        s.write().map_err(|e| failed(format!("the cache spill failed: {e}")))?;
    }
    lap("spill", &mut laps);
    // the cache, as the warm start opens it, and what the old one learned
    let mut cache = fresh_cache;
    lap("cache open", &mut laps);
    if yielded() { return Err(busy(gave_way("cache open", t_r))); }
    if let Some(new) = &mut cache {
        if let Some(old) = u.cache.as_ref() { new.inherit_run_state(old); }
    }
    let mut front = FrontShared::new(sess);
    front.census_id = u.front.census_id;
    front.checker_id = u.front.checker_id;
    front.linked_start.store(u.front.linked_start.load(Ordering::Relaxed), Ordering::Relaxed);
    for (i, f) in u.fns.iter().enumerate() {
        front.slot_keys.insert(i as u32, f.key().clone());
    }
    let mut lay = crate::layout::Layouts::new();
    lay.opaque = u.lay.opaque.clone();
    let const_failed = u.const_failed.clone();
    let query_errors = tcx.dcx.clone();
    let checked_epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    lap("front state", &mut laps);
    if yielded() { return Err(busy(gave_way("front state", t_r))); }
    // Recheck under the front write. A save can race the off-owner restore,
    // including an edit that leaves all declaration counts unchanged.
    let gate = u.hydrate.clone();
    let _fence = pool_fence(&gate)?;
    if u.cache.as_ref().is_some_and(|c| c.pool_backend() == crate::cache::PoolBackendMode::PoolV2 && c.mode == mode) {
        if cache.is_some() || crate::reload::program_edits() != 0 {
            return Err(Outcome::Refused("pool bindings no longer match the restored front".into()));
        }
    } else if cache.is_none() {
        return Err(failed("no cache"));
    }
    // the replace: nothing can fail from here
    u.front.retire_memos();
    // the old front state names the old program: no reader may reach it after the replace (a
    // reader checks `alive` under its front read, and this runs under the front write)
    queue::retire_front(&u.front);
    // a slot's RIR goes, and what is kept beside it, read only while that RIR is set: a baseline
    // body's own lowering and a full body's normal RIR. All of it was built from the old program,
    // between its blocks: kept, it held the cold chunks resident (a large app: 20 MB of RIR in
    // 600 old chunks, 194 MB resident). A build after the rebuild lowers again from the new one.
    let mut rir = Vec::new();
    for m in u.fns.iter_mut().filter_map(|e| e.meta.as_deref_mut()) {
        rir.extend(m.rir.take());
        rir.extend(m.lowering.take());
        rir.extend(m.normal_rir.take());
        m.build_err = None;
    }
    let old = Old {
        _prog: std::mem::replace(&mut u.prog, prog),
        _tcx: std::mem::replace(&mut u.tcx, tcx),
        _lay: std::mem::replace(&mut u.lay, lay),
        _cache: cache.and_then(|new| u.cache.replace(Box::new(crate::cache::CacheCell::new(new)))),
        _front: std::mem::replace(&mut u.front, std::sync::Arc::new(front)),
        _const_failed: std::mem::replace(&mut u.const_failed, const_failed),
        _bodies: std::mem::replace(&mut u.bodies, Default::default()),
        _old_bodies: std::mem::replace(&mut u.old_bodies, Default::default()),
        _coro_rir: std::mem::replace(&mut u.coro_rir, Default::default()),
        _spec_cached: std::mem::replace(&mut u.spec_cached, Default::default()),
        _unwind_drop_cache: std::mem::replace(&mut u.unwind_drop_cache, Default::default()),
        _unpin_cache: std::mem::replace(&mut u.unpin_cache, Default::default()),
        _core_path_cache: std::mem::replace(&mut u.core_path_cache, crate::conc::MemoMap::with_bits(8)),
        _ctfe_fn_bodies: std::mem::replace(&mut u.ctfe_fn_bodies, Default::default()),
        _query_errors: std::mem::replace(&mut u.query_errors, query_errors),
        _rir: rir,
        _param_summaries: std::mem::replace(&mut u.param_summaries, crate::conc::MemoMap::with_bits(10)),
        _shape_pool: std::mem::take(&mut u.shape_pool),
    };
    // (a new type interner: the closure types are looked at again in it)
    u.closure_owners.interner_replaced();
    // what Unit::new does with a restored program, again for the new one
    u.tcx.const_eval_provider = Some(relax_types::const_eval::ConstEvalProvider {
        context: u.self_ptr.0 as usize, evaluate: const_eval_to_valtree,
    });
    u.prog.body_memos.store(true, Ordering::Relaxed);
    // the same program: its collect epochs go on from the old one's (the checker's epochs only
    // advance: a restored context counting from its image would put every later epoch behind)
    u.tcx.collect_epoch.fetch_max(checked_epoch, Ordering::SeqCst);
    u.tcx.publish_collected();
    u.publish_owner_verdicts();
    // the background borrow checker keeps every verdict and queued check (the same program)
    let epoch_to = u.tcx.collect_epoch.load(Ordering::SeqCst);
    crate::borrowck::lazy::carry_whole(u.front.checker_id, checked_epoch, epoch_to);
    set_shared_front(u, u.core_crate);
    // ... and reads them from the new front state: the old one (dead now) is not kept alive by
    // the queue or the worker (its memos pinned the cold state's chunks)
    let src: std::sync::Arc<dyn crate::borrowck::lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(u.front.clone()));
    let moved = crate::borrowck::lazy::rehome(&src);
    trace(&format!("{moved} queued borrow checks moved to the new front state (epoch {checked_epoch} -> {epoch_to})"));
    crate::run::set_diagnostics(u.tcx.dcx.clone());
    // every thread's compiler memos go at its next access (dropped there, by value)
    relax_session::memo_local::retire_all();
    lap("swap", &mut laps);
    // where the owner's time went (the flight recorder: a UI compile queued behind a replace)
    let verbose = crate::run::VERBOSE.load(Ordering::Relaxed);
    if verbose || crate::inspect::flightrec::on() {
        let steps = laps.iter().map(|(w, t)| format!("{w} {t:.1}")).collect::<Vec<_>>().join(", ");
        crate::inspect::flightrec::event("settle.replace", &format!("the replace held the owner {:.1} ms (ms to): {steps}", ms(t_r)), t_r.elapsed().as_micros() as u64, 0);
        if verbose {
            trace(&format!("replace steps (ms to): {steps}"));
            eprintln!("relax settle rebuild replace (ms to): {steps}");
        }
    }
    Ok(old)
}

/// The replace stepped aside for a waiting request at `step` (it is tried again later); the flight
/// recorder notes when, as it notes a whole replace's steps.
fn gave_way(step: &str, t_r: Instant) -> String {
    crate::inspect::flightrec::event("settle.yield", &format!("the replace gave the owner back at its {step}, {:.1} ms in: a request waited", ms(t_r)), t_r.elapsed().as_micros() as u64, 0);
    format!("yielded to a waiting request at its {step}")
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&BOOT, relax_session::sync::Mutex::new(None));
    reset(&STORED, relax_session::sync::Mutex::new(None));
    reset(&REBUILDS, AtomicU32::new(0));
    reset(&ENCODES, AtomicU32::new(0));
    reset(&RUNNING, std::sync::atomic::AtomicBool::new(false));
    reset(&REPLACED_FRONTS, relax_session::sync::Mutex::new(Vec::new()));
}
