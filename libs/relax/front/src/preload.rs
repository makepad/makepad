//! Parallel Rust source scans and parsing with ordered macro publication.

use crate::ast::{Attr, TokRange};
use crate::cfg::{CfgSet, Src};
use crate::lexer::{Tok, T};
use crate::macros::{MacroRef, MacroTable, MacroUse};
use crate::parser::ParsedFile;
use crate::fxhash::{HashMap, HashSet};
use std::sync::Arc;
use relax_session::sync::{Condvar, Mutex};

#[path = "lazy.rs"]
mod lazy;
pub use lazy::PendingPlan as DemandPlan;
pub(crate) use lazy::demand::outline_tokens;
pub(crate) use lazy::items as rs_items;
pub use lazy::{DemandPart, DemandImage, FileIndex as FileIndex, recipe_identity as demand_recipe_identity};

pub(crate) fn configured_tokens(src: &[u8], tokens: &[Tok], cfg: &CfgSet) -> Vec<Tok> {
    lazy::demand::active_tokens(src, tokens, cfg)
}

/// One crate of a boot, in load order.
#[derive(Clone)]
pub struct PreCrate {
    pub name: String,
    pub root: String,
    pub edition: u16,
    pub cfg: CfgSet,
    /// the extern prelude: (name the crate uses, the dependency's crate name)
    pub deps: Vec<(String, String)>,
    pub proc_macro: bool,
    /// a binary target (CrateInfo::is_bin): carried so a restore sets it as the load does
    pub is_bin: bool,
    /// built with `--test` (CrateInfo::harness)
    pub harness: bool,
    /// Indices in this preload, in Program dependency order (including implicit std).
    pub image_deps: Vec<usize>,
    pub image_dep_names: Vec<(String, String)>,
}

/// Test and build crates can share both their name and root file.
pub type CrateKey = (String, String, bool);

pub fn crate_key(name: &str, root: &str, cfg: &CfgSet) -> CrateKey {
    (name.to_string(), root.to_string(), cfg.holds("test"))
}

impl PreCrate {
    pub fn key(&self) -> CrateKey { crate_key(&self.name, &self.root, &self.cfg) }
}

/// `crates` in the load order `order` (positions in `crates`, each once), the dependency indices
/// renumbered; None when that order puts a crate before one of its dependencies.
pub fn reorder(crates: &[PreCrate], order: &[usize]) -> Option<Vec<PreCrate>> {
    let mut at = vec![usize::MAX; crates.len()];
    for (j, &i) in order.iter().enumerate() { *at.get_mut(i)? = j; }
    if order.len() != crates.len() || at.contains(&usize::MAX) { return None; }
    order.iter().enumerate().map(|(j, &i)| {
        let mut c = crates[i].clone();
        c.image_deps = c.image_deps.iter().map(|&d| at.get(d).copied().filter(|&k| k < j)).collect::<Option<_>>()?;
        Some(c)
    }).collect()
}

/// What load_crate takes for one crate.
pub struct CrateAhead {
    pub name: String,
    /// index of the crate in its preload (parse results are keyed by it and the path)
    pub idx: u32,
    /// `macro_rules!` definitions in prescan order
    pub defs: Vec<MacroRef>,
    /// macro imports under another name ((crate, alias) -> (first path segment, orig))
    pub aliases: Vec<((String, String), (String, String))>,
    pub macro_use: Vec<String>,
    pub mods: Arc<crate::macros::CrateMods>,
    /// every file found, sorted by path (each is a parse job unless there are no workers)
    pub files: Vec<String>,
    /// without workers: (path, src, tokens, a skeleton lex's lazy bodies) of the files read and
    /// lexed by the scan
    pub prelexed: Vec<(String, Vec<u8>, Vec<Tok>, Vec<crate::lexer::LazyBodyTok>)>,
    pub image: bool,
    /// restored, or parsed with a validated record (CrateImage::fp_only): its store is current
    pub valid: bool,
    /// A failed scan cannot certify the crate's complete macro/module input set.
    pub complete: bool,
    /// Includes scanned files that collection later skips. Their macros still matter.
    pub inputs: Vec<(String, u128)>,
    /// Module resolution choices, including absent earlier candidates.
    pub probes: Vec<(String, bool)>,
    /// Indexed module files omitted by this load's demand closure.
    pub deferred: Vec<String>,
    /// Only this crate's indexed/reached selection, compared after demand planning.
    pub demand_plan: u128,
}

/// std / core / alloc are in every extern prelude already.
fn is_std(name: &str) -> bool { matches!(name, "std" | "core" | "alloc") }

/// Whether `loader_mods` binds the same names to the same crates for both dependency lists.
fn same_extern_deps(a: &[(String, String)], b: &[(String, String)]) -> bool {
    // (a name given twice is the later crate's)
    fn bound<'a>(deps: &'a [(String, String)], name: &str) -> Option<&'a str> {
        deps.iter().rev().find(|d| d.0 == name).map(|d| d.1.as_str())
    }
    let holds = |a: &[(String, String)], b: &[(String, String)]| a.iter().all(|(n, _)| is_std(n) || bound(a, n) == bound(b, n));
    holds(a, b) && holds(b, a)
}

/// Per crate, whether its scopes come out the same in any table that has its dependencies: the
/// preload knows each of those by name and by index, and no other crate has its name or one of
/// theirs (a binary takes its library's place in the table).
fn scopes_known(crates: &[PreCrate]) -> Vec<bool> {
    let mut named: HashMap<&str, usize> = HashMap::default();
    for c in crates { *named.entry(c.name.as_str()).or_default() += 1; }
    crates.iter().map(|c| {
        let indexed = |n: &str| c.image_deps.iter().any(|&d| crates.get(d).is_some_and(|x| x.name == n));
        named[c.name.as_str()] == 1
            && c.deps.iter().all(|(_, n)| is_std(n) || named.get(n.as_str()) == Some(&1) && indexed(n))
            && c.image_deps.iter().all(|&d| crates.get(d).is_some_and(|x| is_std(&x.name) || c.deps.iter().any(|(_, n)| *n == x.name)))
    }).collect()
}

/// A crate's modules and imports, with the dependency names its loader gives it.
fn loader_mods(mods: &crate::macros::CrateMods, deps: &[(String, String)]) -> Arc<crate::macros::CrateMods> {
    let mut mods = mods.unresolved();
    for (n, dep) in deps {
        if !is_std(n) { mods.externs.insert(n.clone(), dep.clone()); }
    }
    // A single-crate prescan does not know the dependency names yet.
    mods.bind_extern_aliases();
    Arc::new(mods)
}

/// Publish against the loader's dependency imports, without the prescan's resolved scopes.
/// `resolved`: what `loader_mods` makes, its scopes resolved already (Pool::take_scope).
pub(crate) fn publish_macros(table: &mut MacroTable, name: &str, defs: &[MacroRef],
    aliases: &[((String, String), (String, String))], mods: &crate::macros::CrateMods,
    macro_use: &[String], deps: &[(String, String)], resolved: Option<Arc<crate::macros::CrateMods>>) {
    for d in defs { table.push(d.clone()); }
    for (k, v) in aliases { table.add_alias(k.0.clone(), k.1.clone(), v.clone()); }
    table.add_crate(name.to_string(), resolved.unwrap_or_else(|| loader_mods(mods, deps)));
    if !macro_use.is_empty() {
        let v = table.macro_use.entry(name.to_string()).or_default();
        for u in macro_use {
            if !v.contains(u) { v.push(u.clone()); }
        }
    }
}

pub struct Preparsed {
    /// Failures from this parse, published when the loader accepts the file.
    pub derive_failures: Vec<crate::macro_reg::DeriveFailure>,
    /// A lowered file parsed in the loader's scope failed; retrying cannot change it.
    pub error: Option<String>,
    pub verify: Option<fn(&ParsedFile, &ParsedFile)>,
    pub parsed: Option<(ParsedFile, MacroUse)>,
    /// cfg strip, identifier list and body block index (Program::prepare_file)
    pub prep: Option<crate::program::FilePrep>,
    pub mod_path: String,
    pub src_len: usize,
    /// the bytes of the image the worker wrote for `parsed` (0: none; parse_job)
    pub image_bytes: usize,
}

/// Parse-worker result. Restored images carry just the public Preparsed payload.
pub(crate) struct Parsed {
    pub file: Preparsed,
    pub pre_defs: Option<Arc<crate::def_collector::FilePreDefs>>,
    /// the load's numbers of `FilePrep::idents` (LoadNames; empty: none)
    pub names: Vec<u32>,
    /// the macro-world state it was parsed with (None: an image)
    world: Option<WorldState>,
}

/// How many finished parses may wait for the loader before workers stop parsing ahead of it, when
/// no sink takes their trees.
const EARLY_HELD: usize = 512;

/// Images parse workers wrote (parse_job), and of those the ones a publication kept (the rest are
/// parses the load made again or did not take: unreferenced entries in the run store), with bytes,
/// for the run summary
pub static WORKER_IMAGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static WORKER_IMAGE_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static WORKER_IMAGES_USED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static WORKER_IMAGE_BYTES_USED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Files of parsed crates taken from an earlier record's images (Pool::previous), for the summary
pub static PREVIOUS_FILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Optional embedder check for complete worker/collection-scope parse equivalence.
pub static VERIFY: std::sync::OnceLock<fn(&ParsedFile, &ParsedFile)> = std::sync::OnceLock::new();

struct Job {
    /// load-order crate index
    krate: u32,
    path: String,
    mod_path: String,
    src: Vec<u8>,
    hash: u128,
    toks: Vec<Tok>,
    /// a skeleton lex's `T::LazyBody` tokens and their flags (`lexer::lex_skeleton_into`)
    lazy_meta: Vec<crate::lexer::LazyBodyTok>,
    ctx: Arc<CrateCtx>,

}

/// Prepared without the pool lock, installed in crate order under that lock.
struct Publication {
    ahead: CrateAhead,
    jobs: Vec<Job>,
    done: Vec<(String, Preparsed)>,
}

struct CrateCtx {
    context: Arc<crate::source_context::Context>,
    name: String,
    edition: u16,
    cfg: CfgSet,
    /// the crate's graph node environment (Pool::crate_env): its parses' FileCtx::env
    env: Option<Arc<crate::crates::CrateEnv>>,
    table: Arc<MacroTable>,
    /// the loader thread's macro-world state for this crate (macro_reg in_world, world_builder),
    /// taken when it starts the crate's parses: a job runs with it on whichever thread parses it.
    /// The macro world's loader turns macros on per crate (pmhost uses_boot); a worker that kept
    /// its pool's start state waited for the world it was parsing for (the Robrix load hang).
    world: WorldState,
    /// not in the loader's own table (Pool::early, Pool::resolve_scope): the parse notes what it asks
    ahead: bool,
}

/// (macro_reg in_world, world_builder) of a thread
type WorldState = (bool, bool);

fn world_state() -> WorldState {
    (crate::macro_reg::in_world(), crate::macro_reg::world_builder())
}

/// (crate index, file, its dir for `mod x;`, its module path)
type ScanKey = (usize, String, String, String);
/// A parse candidate, skeleton body flags and hash of its authored input.
type FileScan = (Scanned, Vec<crate::lexer::LazyBodyTok>, u128);
/// Lowerings before Rust work; unblock dependency crates first, largest file
/// first within each crate. Large leaf crates must not delay the loader's first
/// lowered dependency (and the serial macro work that can overlap later scans).
type ScanPriority = (usize, u64);

/// Final cfgs in load order. Only streaming plans need to wait for unfilled slots.
struct CfgSlots {
    cfgs: Vec<std::sync::OnceLock<CfgSet>>,
    /// per crate, its graph node environment, set before its cfg (a pending crate's with it)
    envs: Vec<std::sync::OnceLock<Arc<crate::crates::CrateEnv>>>,
    remaining: Mutex<Result<usize, String>>,
    wake: Condvar,
}

impl CfgSlots {
    fn wait(&self) -> Result<Vec<CfgSet>, String> {
        let mut left = self.remaining.lock().unwrap();
        while matches!(*left, Ok(n) if n != 0) { left = self.wake.wait(left).unwrap(); }
        left.as_ref().map_err(Clone::clone)?;
        Ok(self.cfgs.iter().map(|cfg| cfg.get().expect("all scripts finished").clone()).collect())
    }

    fn arrived(&self) {
        if let Ok(n) = &mut *self.remaining.lock().unwrap() {
            *n -= 1;
            if *n == 0 { self.wake.notify_all(); }
        }
    }

    fn fail(&self, msg: &str) {
        let mut left = self.remaining.lock().unwrap();
        if matches!(*left, Ok(n) if n != 0) { *left = Err(msg.to_owned()); }
        self.wake.notify_all();
    }
}

#[derive(Clone)]
enum PoolFailure { Worker(String), Script(String) }

impl PoolFailure {
    fn load_error(self, operation: String) -> String {
        match self {
            Self::Worker(why) => panic!("{operation}: {why}"),
            Self::Script(why) => format!("{operation}: {why}"),
        }
    }
}

/// Publication installs a crate's files together, largest first with stable ties.
/// It is ready once the dependency macro scope is available. A worker with nothing else to do
/// parses ahead of that (`Pool::early`).
#[derive(Default)]
struct ParseQueue {
    files: std::collections::VecDeque<Job>,
    ready: bool,
    /// a worker resolves or has resolved the crate's scopes (PoolState::unscoped)
    scoped: bool,
    /// the macro-world state of the parses that started before the loader's start_parsing
    ahead_world: Option<WorldState>,
}

impl ParseQueue {
    /// Gives the jobs left the scope `ctx` and lets workers take them. Returns the scope they had.
    fn start(&mut self, ctx: &Arc<CrateCtx>) -> Option<Arc<CrateCtx>> {
        let old = self.files.front().map(|job| job.ctx.clone());
        for job in &mut self.files { job.ctx = ctx.clone(); }
        self.ready = true;
        old
    }
}

/// Names of the files of one load, numbered once by the parse workers: the loader keeps each
/// number's symbol, and looks a name up by its text only the first time.
pub(crate) struct LoadNames { shards: [crate::CachePadded<Mutex<crate::program::FlatSyms>>; NAME_SHARDS] }
const NAME_SHARDS: usize = 32;
/// The name has no number (it is not UTF-8).
pub(crate) const NO_LOAD_NAME: u32 = u32::MAX;

impl Default for LoadNames {
    fn default() -> Self { Self { shards: std::array::from_fn(|_| crate::CachePadded::new(Default::default())) } }
}

impl LoadNames {
    fn id(&self, name: &[u8]) -> u32 {
        let h = crate::program::sym_hash(name);
        // (a table's slots are by the high bits, its tags the low byte)
        let shard = (h >> 24) as usize % NAME_SHARDS;
        let mut names = self.shards[shard].lock().unwrap();
        let at = match (names.get_with_hash(name, h), std::str::from_utf8(name)) {
            (Some(at), _) => at,
            (None, Ok(name)) => names.insert(name, h),
            (None, Err(_)) => return NO_LOAD_NAME,
        };
        at * NAME_SHARDS as u32 + shard as u32
    }
}

struct PoolState {
    cfg_pending: Vec<bool>,
    cfg_prefix: usize,
    stopped: bool,
    finished: bool,
    planning: bool,
    /// Work the pool's threads owned ended in a panic (the plan, a scan, a parse): what it would
    /// have published never comes, so the loader's waits fail with this (take_ahead, wait_inner)
    /// and the workers end, rather than wait for work nobody owns.
    failed: Option<PoolFailure>,
    /// Streaming build scripts have not yet installed proc-macro build outputs and
    /// started the proc-macro world. Delay early-starting target crates from
    /// `crate_loaded` and item-position hosted macro prescans until
    /// `macro_closure_done` runs.
    macro_pending: bool,
    /// Scans deferred because they encountered an active item-position hosted proc
    /// macro while `macro_pending` was true. Re-enqueued by `macro_closure_done`.
    macro_scans: Vec<ScanKey>,
    /// Latest macro table and world state from `crate_loaded` while `macro_pending` is true,
    /// used to enqueue scope resolution for ready target crates once `macro_closure_done` arrives.
    deferred_table: Option<(Arc<MacroTable>, WorldState)>,
    /// Crates successfully collected and sealed by the loader.
    loaded: Vec<bool>,
    images: Vec<Option<crate::crate_image::CrateImage>>,
    pending_images: Vec<Option<crate::crate_image::CrateImage>>,
    /// per crate: its record validated (restored or fingerprint only)
    valid: Vec<bool>,
    scans: std::collections::BTreeMap<ScanPriority, ScanKey>,
    scan_seq: u64,
    seen: HashSet<ScanKey>,
    /// the scan that found each scanned module file (a `mod` cycle ends at a file already on its chain)
    found_by: HashMap<ScanKey, ScanKey>,
    /// per crate: scans queued or running
    scan_left: Vec<usize>,
    /// per crate: each file's scan and its skeleton lex's lazy bodies (scan_file)
    scanned: Vec<HashMap<ScanKey, Option<FileScan>>>,
    /// One publisher owns the table outside the queue lock until its crate commits.
    publishing: bool,
    /// crates whose definitions and parse jobs are out, in load order
    published: usize,
    /// Highest crate allowed to scan/parse (cold write-then-map bounds the queue).
    through: Option<u32>,
    /// the macro table as the next crate to publish starts
    table: MacroTable,
    ahead: HashMap<u32, CrateAhead>,
    /// crates whose dependencies have all loaded, with the loader's table and macro-world state
    /// then: a worker resolves their scopes (Pool::resolve_scope) into `scopes`
    unscoped: std::collections::BTreeMap<u32, (Arc<MacroTable>, WorldState)>,
    scopes: HashMap<u32, Arc<crate::macros::CrateMods>>,
    jobs: Vec<ParseQueue>,
    done: HashMap<(u32, String), Box<Parsed>>,
    priority_crate: Option<u32>,
    running: HashSet<(u32, String)>,
    cancelled: HashSet<(u32, String)>,
}

pub struct Pool {
    cfgs: Arc<CfgSlots>,
    pub demand_plan: Option<Arc<DemandPlan>>,
    /// The outline of a load without a demand plan (every file is parsed), made when a file calls a
    /// macro the raw scan lacks (`outline_plan`).
    outline: std::sync::OnceLock<DemandPlan>,
    /// A collected prefix can reuse a completed plan for the entire graph.
    plan_offset: usize,
    contexts: Vec<Arc<crate::source_context::Context>>,
    crates: Vec<PreCrate>,
    /// `scopes_known` of `crates`
    scopes_known: Vec<bool>,
    /// parse on workers (false: the loader parses, from the scan's tokens)
    parse: bool,
    /// per crate parsed (no crate image): its unchanged files' images from an earlier record
    /// (CrateImages::previous_files), taken instead of a parse when the loader replays them
    previous: Vec<Option<crate::crate_image::PreviousFiles>>,
    /// what writes a parse's images (the program's front sink): a worker writes them as it ends
    /// its parse (parse_job), set before the loader starts any crate's parses
    sink: std::sync::OnceLock<Arc<dyn crate::parser::ImageSink>>,
    names: LoadNames,
    st: Mutex<PoolState>,
    cv: Condvar,
}

impl Drop for Pool {
    fn drop(&mut self) {
        for context in &self.contexts { context.release_prescan(); }
        if let Some(context) = self.contexts.first() { context.report_host_profile(); }
        if trace() {
            let st = self.st.lock().unwrap();
            for (p, x) in st.done.iter() {
                eprintln!("boot-trace-left: {} {}", p.1, x.file.src_len);
            }
        }
    }
}

enum Work {
    Scan(ScanKey, bool),
    Parse(Job),
    Scope(u32, Arc<MacroTable>, WorldState),
}

/// A crate's scopes as a worker resolved them, and the scope for its parses.
struct ScopeAhead { mods: Option<Arc<crate::macros::CrateMods>>, ctx: Arc<CrateCtx> }

impl Pool {
    fn cfg(&self, ci: usize) -> &CfgSet { self.cfgs.cfgs[ci].get().expect("unlocked before scan") }

    /// Crate `ci`'s graph node environment (crates::CrateEnv), which its parses and proc-macro
    /// calls read; None: the crate is known by its name alone.
    pub fn crate_env(&self, ci: usize) -> Option<Arc<crate::crates::CrateEnv>> {
        self.cfgs.envs[ci].get().cloned()
    }

    /// Gives crate `ci` its cfg and its graph node environment, both complete once its build
    /// script ran: its scans can start.
    pub fn unlock_crate_with_env(&self, ci: usize, cfg: CfgSet, env: Option<Arc<crate::crates::CrateEnv>>) {
        if self.cfgs.cfgs[ci].get().is_some() { return; }
        if let Some(env) = env { let _ = self.cfgs.envs[ci].set(env); }
        if self.cfgs.cfgs[ci].set(cfg).is_err() { return; }
        let mut st = self.st.lock().unwrap();
        if std::mem::take(&mut st.cfg_pending[ci]) {
            Self::enqueue_root(&mut st, ci, &self.crates[ci]);
            while st.cfg_prefix < st.cfg_pending.len() && !st.cfg_pending[st.cfg_prefix] { st.cfg_prefix += 1; }
            let prefix = st.cfg_prefix;
            drop(st);
            self.cfgs.arrived();
            if let Some(plan) = &self.demand_plan { plan.publish_unlocked_prefix(prefix); }
            self.cv.notify_all();
        }
    }

    /// The demand outline may resolve hosted macros. Its final selection waits
    /// for the registered host outputs as well as every target crate's cfg.
    /// Early-parsing target crates also waits for the macro closure so workers do
    /// not expand proc macros before their build-script outputs are registered.
    pub fn macro_closure_done(&self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                let std = self.std_crates();
                let mut st = self.st.lock().unwrap();
                st.macro_pending = false;
                for key in std::mem::take(&mut st.macro_scans) {
                    st.scan_seq += 1;
                    let seq = st.scan_seq;
                    st.scans.insert((key.0, seq), key);
                }
                if let Some((table, world)) = st.deferred_table.take() {
                    if st.through.is_none() && self.parse {
                        let PoolState { ahead, loaded, unscoped, jobs, .. } = &mut *st;
                        for (ci, c) in self.crates.iter().enumerate() {
                            if jobs[ci].scoped || !self.scopes_known[ci] || !ahead.contains_key(&(ci as u32))
                                || !loaded[..ci.min(std)].iter().all(|&l| l) || !c.image_deps.iter().all(|&d| loaded[d]) { continue; }
                            jobs[ci].scoped = true;
                            unscoped.insert(ci as u32, (table.clone(), world));
                        }
                    }
                }
                drop(st);
                self.cfgs.arrived();
                self.cv.notify_all();
            }
            Err(e) => self.fail_external(&e),
        }
    }

    fn enqueue_root(st: &mut PoolState, ci: usize, c: &PreCrate) {
        let key = (ci, c.root.clone(), crate::program::dir_of(&c.root).to_owned(), c.name.clone());
        st.seen.insert(key.clone());
        st.scan_seq += 1;
        st.scans.insert((ci, st.scan_seq), key);
    }

    /// The plan whose outline has the definitions and imports macro expansions write: the load's
    /// demand plan, or one made for the outline alone (once) when the load has none.
    fn outline_plan(&self) -> &DemandPlan {
        match &self.demand_plan {
            Some(plan) => plan,
            None => self.outline.get_or_init(|| {
                let slots = self.cfgs.clone();
                let contexts = self.contexts.iter().map(|c| c.for_outline()).collect();
                DemandPlan::new_streaming(&self.crates, contexts, 0, Arc::new(move || slots.wait()))
            }),
        }
    }

    /// The outline macro definitions of crate `ci` (PendingPlan::outline_macros).
    pub(crate) fn outline_macros(&self, ci: u32) -> Option<Vec<MacroRef>> {
        self.outline_plan().outline_macros(ci as usize + self.plan_offset)
    }
    /// The program's image sink (Program::front_sink), before its first start_parsing.
    pub fn set_sink(&self, sink: Arc<dyn crate::parser::ImageSink>) {
        let _ = self.sink.set(sink);
    }

    /// The outline of crate `ci`: its expansion-made imports (PendingPlan::outline_expansions).
    pub(crate) fn outline_expansions(&self, ci: u32) -> Option<Arc<crate::fxhash::HashMap<(String, String), Vec<crate::macros::ExpUse>>>> {
        self.outline_plan().outline_expansions(ci as usize + self.plan_offset)
    }
    fn crate_ctx(&self, ci: usize, table: Arc<MacroTable>, world: WorldState, ahead: bool) -> Arc<CrateCtx> {
        let c = &self.crates[ci];
        Arc::new(CrateCtx { context: self.contexts[ci].clone(), name: c.name.clone(), edition: c.edition, cfg: self.cfg(ci).clone(), env: self.crate_env(ci), table, world, ahead })
    }

    /// The standard library's crates, the first of the preload.
    fn std_crates(&self) -> usize { self.crates.iter().take_while(|c| is_std(&c.name)).count() }

    /// Set queued jobs' scope; entering the crate replaces an early snapshot with the loader's.
    pub fn start_parsing(&self, ci: u32, table: Arc<MacroTable>) {
        let ctx = self.crate_ctx(ci as usize, table, world_state(), false);
        let mut st = self.st.lock().unwrap();
        let PoolState { jobs, done, running, cancelled, .. } = &mut *st;
        let queue = &mut jobs[ci as usize];
        // (proc macros expand by the macro-world state, which no ask records: a parse with another
        // one is made again)
        if queue.ahead_world.is_some_and(|w| w != ctx.world) {
            done.retain(|k, x| k.0 != ci || x.world.is_none_or(|w| w == ctx.world));
            cancelled.extend(running.iter().filter(|k| k.0 == ci).cloned());
        }
        // Retire the shared macro snapshot outside the queue lock.
        let old = queue.start(&ctx);
        drop(st);
        self.cv.notify_all();
        drop(old);
    }

    /// Crates whose dependencies have all been collected: workers resolve their scopes and start
    /// the parses that are left.
    pub fn crate_loaded(&self, loaded: u32, table: Arc<MacroTable>) {
        let world = world_state();
        let std = self.std_crates();
        let mut st = self.st.lock().unwrap();
        st.loaded[loaded as usize] = true;
        if st.through.is_some() || !self.parse { return; }
        if st.macro_pending {
            st.deferred_table = Some((table, world));
            return;
        }
        let PoolState { ahead, loaded, unscoped, jobs, .. } = &mut *st;
        for (ci, c) in self.crates.iter().enumerate() {
            if jobs[ci].scoped || !self.scopes_known[ci] || !ahead.contains_key(&(ci as u32))
                || !loaded[..ci.min(std)].iter().all(|&l| l) || !c.image_deps.iter().all(|&d| loaded[d]) { continue; }
            jobs[ci].scoped = true;
            unscoped.insert(ci as u32, (table.clone(), world));
        }
        drop(st);
        self.cv.notify_all();
    }

    /// Crate `ci`'s scopes in `table`, which has all its dependencies, for the loader and for the
    /// parses of the crate that have not started. `world`: the loader's state with `table`.
    fn resolve_scope(&self, ci: u32, table: Arc<MacroTable>, world: WorldState) {
        if let Some(scope) = self.scope_ahead(ci, table, world) { self.publish_scope(ci, scope); }
    }

    /// None: the loader has taken the crate.
    fn scope_ahead(&self, ci: u32, mut table: Arc<MacroTable>, world: WorldState) -> Option<ScopeAhead> {
        let c = &self.crates[ci as usize];
        let (defs, aliases, mods, macro_use) = self.st.lock().unwrap().ahead.get(&ci)
            .map(|a| (a.defs.clone(), a.aliases.clone(), a.mods.clone(), a.macro_use.clone()))?;
        publish_macros(Arc::make_mut(&mut table), &c.name, &defs, &aliases, &mods, &macro_use, &c.deps, None);
        let mods = table.resolve_scope(&c.name);
        Some(ScopeAhead { mods, ctx: self.crate_ctx(ci as usize, table, world, true) })
    }

    fn publish_scope(&self, ci: u32, scope: ScopeAhead) {
        let mut st = self.st.lock().unwrap();
        let PoolState { ahead, jobs, scopes, .. } = &mut *st;
        let queue = &mut jobs[ci as usize];
        // (the loader has the crate: its own scope stands)
        if queue.ready || !ahead.contains_key(&ci) { return; }
        scopes.extend(scope.mods.map(|mods| (ci, mods)));
        let old = queue.start(&scope.ctx);
        drop(st);
        self.cv.notify_all();
        drop(old);
    }

    /// What `loader_mods` makes of crate `ci` with the dependencies `deps`, if a worker resolved its
    /// scopes for those.
    pub(crate) fn take_scope(&self, ci: u32, deps: &[(String, String)]) -> Option<Arc<crate::macros::CrateMods>> {
        let mods = self.st.lock().unwrap().scopes.remove(&ci)?;
        same_extern_deps(&self.crates[ci as usize].deps, deps).then_some(mods)
    }

    /// Every crate the program loads is in: the workers end.
    pub(crate) fn finish(&self) {
        self.st.lock().unwrap().finished = true;
        self.cv.notify_all();
    }

    pub fn context(&self, ci: u32) -> Arc<crate::source_context::Context> { self.contexts[ci as usize].clone() }
    /// The sequential loader's reads go through the pool's snapshot while it loads a crate
    /// (a scope on the loader's stack, for that load only).
    pub fn bind_reads(&self) -> Option<crate::vfs::ReadScope> { self.contexts.first().map(|c| c.bind_source_reads()) }
    /// What the scan found for crate `ci` (its definitions, files), helping with the scan while
    /// it is not complete.
    /// Crate `ci`'s dependencies as the preload saw them (the crate image's identity: extern
    /// crate aliases its sources add later are not part of it).
    pub fn dep_names(&self, ci: u32) -> Vec<(String, String)> {
        self.crates.get(ci as usize).map(|c| c.image_dep_names.clone()).unwrap_or_default()
    }

    pub fn take_ahead(&self, ci: u32) -> CrateAhead {
        self.try_take_ahead(ci).unwrap_or_else(|e| panic!("{e}"))
    }

    pub(crate) fn try_take_ahead(&self, ci: u32) -> Result<CrateAhead, String> {
        let profile = self.crates[ci as usize].cfg.session.runtime.profile;
        let _profile = crate::load_profile::span(profile, "loader-ahead", &self.crates[ci as usize].name);
        let t = std::time::Instant::now();
        let mut st = self.st.lock().unwrap();
        if let Some(through) = &mut st.through { *through = (*through).max(ci.saturating_add(1)); }
        self.cv.notify_all();
        loop {
            if let Some(a) = st.ahead.remove(&ci) {
                st.unscoped.remove(&ci);
                if st.ahead.is_empty() { self.cv.notify_all(); }
                WAIT_NS.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                return Ok(a);
            }
            if let Some(why) = st.failed.clone() {
                // (not under the lock: the pool's teardown takes it on the way out)
                drop(st);
                return Err(why.load_error(format!("the load of crate {} cannot complete", self.crates[ci as usize].name)));
            }
            // the loader thread helps with scans (never with a parse: those must not wait on it)
            if let Some(key) = Self::next_scan(&st, Some(ci as usize)) {
                let key = st.scans.remove(&key).unwrap();
                let defer = st.macro_pending;
                drop(st);
                self.scan(key, defer);
                st = self.st.lock().unwrap();
                continue;
            }
            let _wait = crate::load_profile::span(profile, "wait-scan", &self.crates[ci as usize].name);
            st = self.cv.wait(st).unwrap();
        }
    }

    /// The parse of a submitted file; a job not started yet is parsed right here.
    pub fn wait(&self, sess: &std::sync::Arc<crate::Session>, krate: u32, path: &str) -> Option<Preparsed> {
        self.wait_in_scope(sess, krate, path, None)
    }

    pub fn wait_in_scope(&self, sess: &std::sync::Arc<crate::Session>, krate: u32, path: &str, table: Option<Arc<MacroTable>>) -> Option<Preparsed> {
        self.take_in_scope(sess, krate, path, table).unwrap_or_else(|e| panic!("{e}")).map(|p| p.file)
    }

    pub(crate) fn take_in_scope(&self, sess: &Arc<crate::Session>, krate: u32, path: &str, table: Option<Arc<MacroTable>>) -> Result<Option<Parsed>, String> {
        let _profile = crate::load_profile::span(sess.runtime.profile, "loader-file", path);
        let t = std::time::Instant::now();
        let key = (krate, path.to_string());
        let r = self.wait_inner(sess, &key, table);
        WAIT_NS.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        r
    }

    fn wait_inner(&self, sess: &std::sync::Arc<crate::Session>, key: &(u32, String), table: Option<Arc<MacroTable>>) -> Result<Option<Parsed>, String> {
        let mut st = self.st.lock().unwrap();
        loop {
            if let Some(x) = st.done.remove(key) {
                // (workers may parse ahead again)
                if st.done.len() + 1 == EARLY_HELD && self.sink.get().is_none() { self.cv.notify_all(); }
                return Ok(Some(*x));
            }
            if let Some(why) = st.failed.clone() {
                drop(st);
                return Err(why.load_error(format!("the parse of {} cannot complete", key.1)));
            }
            st.priority_crate = Some(key.0);
            if !st.running.contains(key) {
                let Some(queue) = st.jobs.get_mut(key.0 as usize) else { return Ok(None) };
                let Some(k) = queue.files.iter().position(|j| j.path == key.1) else { return Ok(None) };
                let mut job = queue.files.remove(k).unwrap();
                drop(st);
                self.cv.notify_all();
                if let Some(table) = table {
                    let ctx = &job.ctx;
                    job.ctx = Arc::new(CrateCtx { context: ctx.context.clone(), name: ctx.name.clone(), edition: ctx.edition, cfg: ctx.cfg.clone(), env: ctx.env.clone(), table, world: ctx.world, ahead: false });
                }
                return Ok(Some(parse_job(crate::parser::lazy_auto(), job, true, self.sink.get(), &self.names).1));
            }
            let _wait = crate::load_profile::span(sess.runtime.profile, "wait-parse", &key.1);
            st = self.cv.wait(st).unwrap();
        }
    }

    /// Files a crate's modules did not load (cfg'd out in ways the scan cannot see): drop their
    /// jobs and results.
    pub fn cancel(&self, krate: u32, paths: &[String]) {
        if paths.is_empty() { return; }
        let set: HashSet<&String> = paths.iter().collect();
        let mut st = self.st.lock().unwrap();
        if let Some(queue) = st.jobs.get_mut(krate as usize) {
            queue.files.retain(|j| !set.contains(&j.path));
        }
        for p in paths {
            let key = (krate, p.clone());
            st.done.remove(&key);
            if st.running.contains(&key) {
                st.cancelled.insert(key);
            }
        }
        self.cv.notify_all();
    }

    pub fn stop(&self) {
        // (also on the way out of a failed load)
        self.cfgs.fail("preload stopped");
        self.st.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
        self.cv.notify_all();
    }

    pub fn unbound(&self) {
        self.st.lock().unwrap().through = None;
        self.cv.notify_all();
    }

    fn scan(&self, key: ScanKey, defer_hosted_macros: bool) {
        let c = &self.crates[key.0];
        // Rust scans preserve the full macro surface regardless of selection.
        // They can run before the closure; only their parse jobs and hosted item
        // macro prescans need the macro closure's build outputs.
        let scan_env = ScanEnv::enter(self.crate_env(key.0));
        let mode = if self.demand_plan.is_some() { ScanMode::Planned } else { ScanMode::Eager };
        let outcome = scan_file(&key.1, &key.2, &key.3, &c.name, c.edition, self.cfg(key.0), &self.contexts[key.0], mode, defer_hosted_macros);
        drop(scan_env);
        let r = match outcome {
            ScanOutcome::Done(r) => Some(r),
            ScanOutcome::Failed => None,
            ScanOutcome::DeferMacros => {
                let mut st = self.st.lock().unwrap();
                if st.macro_pending {
                    st.macro_scans.push(key);
                } else {
                    st.scan_seq += 1;
                    let seq = st.scan_seq;
                    st.scans.insert((key.0, seq), key);
                }
                self.cv.notify_all();
                return;
            }
        };
        let lock = crate::load_profile::span(self.cfg(key.0).session.runtime.profile, "scan-publish-lock", &key.1);
        let mut st = self.st.lock().unwrap();
        drop(lock);
        if let Some((s, _, _)) = &r {
            for (p, d, m) in &s.children {
                let k = (key.0, p.clone(), d.clone(), m.clone());
                // rustc_expand: a file that includes itself through `mod` items is an error the
                // loader reports; the prescan stops at the repeat
                let mut on_chain = key.1 == *p;
                let mut up = st.found_by.get(&key);
                while let (false, Some(parent)) = (on_chain, up) { on_chain = parent.1 == *p; up = st.found_by.get(parent); }
                if on_chain { continue; }
                if st.seen.insert(k.clone()) {
                    st.found_by.insert(k.clone(), key.clone());
                    st.scan_seq += 1;
                    let seq = st.scan_seq;
                    st.scans.insert((key.0, seq), k);
                    st.scan_left[key.0] += 1;
                }
            }
        }
        let ci = key.0;
        st.scanned[ci].insert(key, r);
        st.scan_left[ci] -= 1;
        drop(self.publish(st));
        crate::program::load_step();
        self.cv.notify_all();
    }

    fn next_scan(st: &PoolState, loader: Option<usize>) -> Option<ScanPriority> {
        // Both limits are upper bounds on the first component of the priority.
        let (&priority, _) = st.scans.first_key_value()?;
        (st.through.map_or(true, |t| priority.0 <= t as usize) && loader.map_or(true, |t| priority.0 <= t)).then_some(priority)
    }

    // Candidates are source-validated during preload setup. Selection validation
    // belongs to the planning worker, never a dereference on the boot thread.
    fn resolve_images(&self, st: &mut PoolState) {
        let Some(pending) = &self.demand_plan else { return; };
        for ci in 0..self.crates.len() {
            if st.pending_images[ci].is_none() { continue; }
            let plan_ci = ci + self.plan_offset;
            let selection = if let Some(plan) = pending.ready() {
                Some((plan.selection_identity(plan_ci), plan.deferred(plan_ci)))
            } else if pending.eagerly_selected(plan_ci) { Some((0, Vec::new())) }
            else { None };
            let Some((selection, deferred)) = selection else { continue; };
            let c = &self.crates[ci];
            if c.image_deps.iter().any(|&d| st.pending_images[d].is_some()) { continue; }
            let image = st.pending_images[ci].take().unwrap();
            let valid = image.ahead.demand_plan == selection && image.ahead.deferred == deferred
                && c.image_deps.iter().all(|&d| st.valid[d]);
            st.valid[ci] = valid;
            if valid && !image.fp_only {
                st.images[ci] = Some(image);
                st.scan_left[ci] = 0;
            } else {
                Self::enqueue_root(st, ci, c);
            }
        }
    }

    /// The first published crate whose files an idle worker may parse before its dependencies have
    /// loaded, in the table its publication saw. That lacks only the macros and imports that
    /// expansions of the dependencies make: the loader takes the parse once every lookup of it
    /// (`MacroUse::replays`, `asks_hold`) has the same answer in its own table.
    /// Std loads first: the macro world is built from it, and a derive waits for that world. A
    /// parse for the world itself needs the state its loader sets (CrateCtx::world), and a crate
    /// whose dependencies have no names here the loader's.
    fn early(&self, st: &PoolState, end: usize) -> Option<usize> {
        let std = self.std_crates();
        if st.through.is_some() || !st.loaded[..std].iter().all(|&l| l) { return None; }
        (std..end).find(|&ci| !st.jobs[ci].ready && (!self.crates[ci].deps.is_empty() || self.crates[ci].image_deps.is_empty())
            && st.jobs[ci].files.front().is_some_and(|j| j.ctx.world == (false, false)))
    }

    fn selection_ready(&self, st: &PoolState, ci: usize) -> bool {
        let pending = self.demand_plan.as_ref().filter(|p| p.ready().is_none());
        // The eager prefix is retained in full; a crate after it (the last one) needs the
        // whole-graph certificate. Use the same gate for preparation and commit.
        st.planning == false || pending.is_none_or(|p| p.eagerly_selected(ci + self.plan_offset))
    }

    /// Publish complete prescans in load order. Only queue transfers hold st:
    /// hashing, source replay, macro snapshots and dependency ledgers do not.
    fn publish<'a>(&'a self, mut st: relax_session::sync::MutexGuard<'a, PoolState>) -> relax_session::sync::MutexGuard<'a, PoolState> {
        if st.publishing { return st; }
        st.publishing = true;
        self.resolve_images(&mut st);
        while st.published < self.crates.len() && st.scan_left[st.published] == 0 {
            let ci = st.published;
            let c = &self.crates[ci];
            if !self.selection_ready(&st, ci) { break; }
            let mut table = std::mem::take(&mut st.table);
            let scanned = std::mem::take(&mut st.scanned[ci]);
            let image = st.images[ci].take();
            let valid = st.valid[ci];
            drop(st);
            let t = std::time::Instant::now();
            let mut publication = self.publish_inner(ci, &mut table, scanned, image, valid);
            publication.jobs.sort_by_key(|job| std::cmp::Reverse(job.src.len()));
            PUBLISH_NS.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            st = self.st.lock().unwrap();
            let _commit = crate::load_profile::span(self.cfg(ci).session.runtime.profile, "publish-commit", &c.name);
            // Only the publisher can enqueue work, once per crate. publish_inner
            // selects the first occurrence of each path and splits off image hits.
            debug_assert!(st.jobs[ci].files.is_empty());
            st.jobs[ci].files = publication.jobs.into();
            for (path, file) in publication.done { st.done.insert((ci as u32, path), Box::new(Parsed { file, pre_defs: None, names: Vec::new(), world: None })); }
            st.table = table;
            st.ahead.insert(ci as u32, publication.ahead);
            st.published += 1;
            self.cv.notify_all();
            drop(_commit);
            // Planning may have completed while the table was detached.
            self.resolve_images(&mut st);
        }
        st.publishing = false;
        st
    }

    fn publish_inner(&self, ci: usize, table: &mut MacroTable,
        mut scanned: HashMap<ScanKey, Option<FileScan>>,
        image: Option<crate::crate_image::CrateImage>, valid: bool) -> Publication {
        let c = &self.crates[ci];
        let _profile = crate::load_profile::span(self.cfg(ci).session.runtime.profile, "publish", &c.name);
        if let Some(mut image) = image {
            self.contexts[ci].restore_fingerprint(image.selection_hash);
            image.ahead.idx = ci as u32;
            for (k, v) in &image.ahead.aliases {
                table.add_alias(k.0.clone(), k.1.clone(), v.clone());
            }
            for u in &image.ahead.macro_use {
                let v = table.macro_use.entry(c.name.clone()).or_default();
                if !v.contains(u) {
                    v.push(u.clone());
                }
            }
            if c.name == "core" {
                table.s2_fmt = crate::vfs::exists(std::path::Path::new(&c.root).parent().unwrap_or(std::path::Path::new("")).join("fmt/mod.rs"));
            }
            for d in &image.ahead.defs {
                table.push(d.clone());
            }
            table.add_crate(c.name.clone(), image.ahead.mods.clone());
            return Publication { ahead: image.ahead, jobs: Vec::new(), done: image.files };
        }
        let mut complete = true;
        let mut inputs = Vec::new();
        let mut probes = Vec::new();
        let mut stack = vec![(c.root.clone(), crate::program::dir_of(&c.root).to_string(), c.name.clone())];
        // each file and the module it is parsed as (its first); `walked`: every (file, module),
        // one file declared as two modules (`#[path]`) being two modules with their own imports
        let mut seen: HashMap<String, String> = HashMap::default();
        let mut walked: crate::fxhash::HashSet<(String, String)> = Default::default();
        let mut defs = Vec::new();
        let mut aliases = Vec::new();
        let mut macro_use: Vec<String> = Vec::new();
        let mut cmods = crate::macros::CrateMods { root: c.name.clone(), src: c.root.clone(), ..Default::default() };
        for (e, n) in &c.deps {
            cmods.externs.insert(e.clone(), n.clone());
        }
        let mut lexed = Vec::new();
        let replay = crate::load_profile::span(self.cfg(ci).session.runtime.profile, "publish-replay", &c.name);
        while let Some((path, dir, mpath)) = stack.pop() {
            if !walked.insert((path.clone(), mpath.clone())) {
                continue;
            }
            // a file met again under another module: that module's items, imports and children
            // count; the file's input and its parse job are the first module's
            let first = !seen.contains_key(&path);
            if first {
                seen.insert(path.clone(), mpath.clone());
            }
            let (s, lazy_meta, hash) = match scanned.remove(&(ci, path.clone(), dir, mpath)) {
                Some(Some(s)) => s,
                // (a file that includes itself: the scan stopped at the repeat)
                _ if !first => continue,
                _ => { complete = false; continue; }
            };
            if first {
                inputs.push((path.clone(), hash));
                inputs.extend(s.included);
            }
            probes.extend(s.probes);
            if path == c.root && s.recursion_limit.is_some() {
                cmods.recursion_limit = s.recursion_limit;
            }
            for d in s.defs {
                defs.push(Arc::new(d));
            }
            for (alias, qual, target) in s.aliases {
                table.add_alias(c.name.clone(), alias.clone(), (qual.clone(), target.clone()));
                aliases.push(((c.name.clone(), alias), (qual, target)));
            }
            for m in s.mods {
                cmods.mods.insert(m);
            }
            cmods.items.extend(s.mod_items);
            cmods.inner_macro_use.extend(s.inner_macro_use);
            for u in s.uses { cmods.add_use(u); }
            for u in s.macro_use {
                let v = table.macro_use.entry(c.name.clone()).or_default();
                if !v.contains(&u) {
                    v.push(u.clone());
                }
                macro_use.push(u);
            }
            // Stack traversal must publish sibling definitions in source order.
            stack.extend(s.children.into_iter().rev());
            if first && !self.demand_plan.as_ref().is_some_and(|p| p.skips_at(Some(ci + self.plan_offset), &c.root, self.cfg(ci).holds("test"), &path)) {
                // The scan worker already made the parser's mutable copy.
                let mut src = match s.src { ScanBytes::Owned(v) => v, other => other.to_vec() };
                src.truncate(s.src_len);
                lexed.push((hash, (path, src, s.toks.into_vec(), lazy_meta)));
            }
        }
        if c.name == "core" {
            let dir = std::path::Path::new(&c.root).parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let path = dir.join("fmt/mod.rs");
            table.s2_fmt = crate::vfs::exists(&path);
            probes.push((path.to_string_lossy().into_owned(), table.s2_fmt));
        }
        drop(replay);
        let snapshot = crate::load_profile::span(self.cfg(ci).session.runtime.profile, "publish-macro-snapshot", &c.name);
        for d in &defs {
            table.push(d.clone());
        }
        cmods.bind_extern_aliases();
        let cmods = Arc::new(cmods);
        table.add_crate(c.name.clone(), cmods.clone());
        let mut files: Vec<String> = seen.keys().cloned().collect();
        files.sort();
        let mut prelexed = Vec::new();
        let mut jobs = Vec::new();
        // an unchanged file's image from an earlier record of the crate: no parse (the loader
        // replays its macro lookups in its scope, and parses it when one finds another answer)
        let mut done = Vec::new();
        if let Some(previous) = &self.previous[ci] {
            let _reuse = crate::load_profile::span(self.cfg(ci).session.runtime.profile, "publish-previous-images", &c.name);
            lexed.retain(|(hash, (path, ..))| match previous(path, *hash, &seen[path]) {
                Some(x) => { done.push((path.clone(), x)); false }
                None => true,
            });
            PREVIOUS_FILES.fetch_add(done.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        if self.parse {
            let ctx = self.crate_ctx(ci, Arc::new(table.clone()), world_state(), true);
            for (hash, (path, src, toks, lazy_meta)) in lexed {
                let mod_path = seen[&path].clone();
                jobs.push(Job { krate: ci as u32, path, mod_path, src, hash, toks, lazy_meta, ctx: ctx.clone() });
            }
        } else {
            prelexed = lexed.into_iter().map(|(_, input)| input).collect();
        }
        drop(snapshot);
        let _inputs = crate::load_profile::span(self.cfg(ci).session.runtime.profile, "publish-inputs", &c.name);
        let plan = self.demand_plan.as_ref().and_then(|p| p.ready()).filter(|p| p.counts().1 != 0);
        let deferred = plan.map(|p| p.deferred(ci + self.plan_offset)).unwrap_or_default();
        let demand_plan = plan.map_or(0, |p| p.selection_identity(ci + self.plan_offset));
        // The selection and scan/schema inputs belong to this crate. The
        // whole-plan certificate is recorded separately in the graph.
        inputs.sort(); inputs.dedup();
        probes.sort(); probes.dedup();
        let ahead = CrateAhead { name: c.name.clone(), idx: ci as u32, defs, aliases, macro_use, mods: cmods, files, prelexed, inputs, probes, deferred, demand_plan, image: false, valid, complete };
        Publication { ahead, jobs, done }
    }

    /// The work a thread of the pool owns ends in a panic (`what`): the pool fails (`failed`).
    fn fail(&self, what: &str) {
        self.stop_failed(PoolFailure::Worker(format!("{what} panicked on its thread")));
    }

    pub fn fail_external(&self, msg: &str) {
        self.stop_failed(PoolFailure::Script(msg.to_owned()));
    }

    fn stop_failed(&self, reason: PoolFailure) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        match &reason { PoolFailure::Worker(msg) | PoolFailure::Script(msg) => self.cfgs.fail(msg) }
        st.failed.get_or_insert(reason);
        drop(st);
        self.cv.notify_all();
    }

    /// The next job of crate `ci`, for a worker.
    fn take_job(st: &mut PoolState, ci: usize) -> Work {
        let queue = &mut st.jobs[ci];
        let j = queue.files.pop_front().unwrap();
        if j.ctx.ahead { queue.ahead_world = Some(j.ctx.world); }
        st.running.insert((j.krate, j.path.clone()));
        Work::Parse(j)
    }

    fn work(&self, sess: &std::sync::Arc<crate::Session>, _worker: usize) {
        let _reads = self.contexts.first().map(|c| c.bind_source_reads());
        loop {
            let w = {
                let mut st = self.st.lock().unwrap();
                loop {
                    if st.stopped || st.failed.is_some() { return; }
                    // Syntax, derives and file preparation run on workers. The loader
                    // validates recorded macro lookups in its exact textual environment
                    // before publishing definitions/imports, for both Rust and lowered input.
                    let end = st.through.map_or(st.published, |t| st.published.min(t as usize + 1));
                    if let Some((ci, (table, world))) = st.unscoped.pop_first() { break Work::Scope(ci, table, world); }
                    let queues = &st.jobs[..end];
                    // (a parse with an image in the sink holds little until the loader takes it)
                    let full = self.sink.get().is_none() && st.done.len() >= EARLY_HELD;
                    let ready = |q: &ParseQueue| q.ready && q.files.front().is_some_and(|j| !(full && j.ctx.ahead));
                    let next = st.priority_crate.map(|ci| ci as usize).filter(|&ci| queues.get(ci).is_some_and(ready))
                        .or_else(|| queues.iter().position(ready));
                    if let Some(ci) = next { break Self::take_job(&mut st, ci); }
                    if let Some(key) = Self::next_scan(&st, None) {
                        break Work::Scan(st.scans.remove(&key).unwrap(), st.macro_pending);
                    }
                    if let Some(ci) = self.early(&st, end).filter(|_| !full) { break Self::take_job(&mut st, ci); }
                    if st.published == self.crates.len() && (st.finished || st.ahead.is_empty()) && st.jobs.iter().all(|q| q.files.is_empty()) {
                        return;
                    }
                    let _wait = crate::load_profile::span(sess.runtime.profile, "worker-wait", "no eligible scan or parse; awaiting scan completion / loader macro scope");
                    st = self.cv.wait(st).unwrap();
                }
            };
            let _owned = OwnedWork(self, match &w {
                Work::Scan(k, _) => format!("the scan of {}", k.1),
                Work::Parse(j) => format!("the parse of {}", j.path),
                Work::Scope(ci, ..) => format!("the scopes of {}", self.crates[*ci as usize].name),
            });
            match w {
                Work::Scan(k, defer) => self.scan(k, defer),
                Work::Scope(ci, table, world) => self.resolve_scope(ci, table, world),
                Work::Parse(job) => {
                    let ((krate, path), x) = parse_job(crate::parser::lazy_auto(), job, false, self.sink.get(), &self.names);
                    let x = Box::new(x);
                    let mut st = self.st.lock().unwrap();
                    let key = (krate, path);
                    st.running.remove(&key);
                    if !st.cancelled.remove(&key) {
                        st.done.insert(key, x);
                    }
                    crate::program::load_step();
                    self.cv.notify_all();
                }
            }
        }
    }
}

thread_local! {
    /// The graph node environment of the crate this thread scans (Pool::scan): the hosted item
    /// macros its prescan runs (builtins::prescan_defs) read it. None outside a pool's scan.
    static SCAN_ENV: std::cell::RefCell<Option<Arc<crate::crates::CrateEnv>>> = const { std::cell::RefCell::new(None) };
}

/// SCAN_ENV for one scan; the value before it comes back when it drops.
struct ScanEnv(Option<Arc<crate::crates::CrateEnv>>);

impl ScanEnv {
    fn enter(env: Option<Arc<crate::crates::CrateEnv>>) -> Self {
        ScanEnv(SCAN_ENV.with(|e| e.replace(env)))
    }
}

impl Drop for ScanEnv {
    fn drop(&mut self) {
        let before = self.0.take();
        let _ = SCAN_ENV.try_with(|e| *e.borrow_mut() = before);
    }
}

/// Work a worker of the pool owns (a scan, a parse): a panic that ends it fails the pool.
struct OwnedWork<'a>(&'a Pool, String);
impl Drop for OwnedWork<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() { self.0.fail(&self.1); }
    }
}

/// The planning thread's plan: a panic that ends it fails the pool (if the load still has it).
struct OwnedPlan(std::sync::Weak<Pool>);
impl Drop for OwnedPlan {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Some(pool) = self.0.upgrade() { pool.fail("the demand plan"); }
        }
    }
}

/// Parses one file against its crate's table snapshot. A speculative failure is
/// retried in the loader's scope; only that scope can certify a parse error. With a `sink`, the
/// finished parse's image is written here, by the thread that made it (Program::write_image): the
/// loader no longer encodes the files it publishes as they are, and their arrays leave the heap now.
fn parse_job(lazy_auto: bool, job: Job, in_scope: bool, sink: Option<&Arc<dyn crate::parser::ImageSink>>, load_names: &LoadNames) -> ((u32, String), Parsed) {
    let Job { krate, path, mod_path, src, hash, toks, lazy_meta, ctx } = job;
    struct World(WorldState);
    impl Drop for World {
        fn drop(&mut self) { crate::macro_reg::set_in_world(self.0 .0); crate::macro_reg::set_world_builder(self.0 .1); }
    }
    let _world = World(world_state());
    crate::macro_reg::set_in_world(ctx.world.0);
    crate::macro_reg::set_world_builder(ctx.world.1);
    crate::why::event("parse", &path, 0, "", None);
    let src_len = src.len();
    let t = std::time::Instant::now();
    if trace() && crate::memstat::enabled() { eprintln!("boot-trace-job-start: {} {} src={}KB", ctx.name, path, src_len >> 10); }
    // RELAX_BOOT_TRACE with RELAX_MEM_REPORT: the bytes this job retains on its thread and its peak
    let (live0, peak) = (crate::memstat::thread_live(), crate::memstat::peak_start());
    let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&ctx.name, &path, &mod_path, &ctx.cfg).with_env(ctx.env.clone()));
    let (r, derive_failures) = crate::macro_reg::capture_derive_failures(|| {
        // the scan's rows become the parser's columns here, on the worker
        ctx.context.parse_input(src, Some(crate::lexer::LexToks::from_aos_with_meta(&toks, lazy_meta)), ctx.edition,
            Some(if ctx.ahead { crate::macros::MacroScope::ahead(ctx.table.clone()) } else { crate::macros::MacroScope::new(ctx.table.clone()) }), bctx, lazy_auto)
    });
    PARSE_NS.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    if trace() && crate::memstat::enabled() {
        let pk = crate::memstat::peak_end(peak);
        eprintln!("boot-trace-job: {} {} src={}KB retained={}KB peak={}KB rss={}MB live={}MB {:.1}ms", ctx.name, path, src_len >> 10,
            (crate::memstat::thread_live() - live0) >> 10, pk >> 10, crate::memstat::resident() >> 20, crate::memstat::live_total() >> 20, t.elapsed().as_secs_f64() * 1e3);
    }
    let mut error = None;
    let mut parsed = match r {
        Ok((pf, used)) => {
            pf.seed_source_hash(path.clone(), hash);
            Some((pf, used.unwrap()))
        }
        Err(e) => {
            if trace() { eprintln!("boot-trace-parse-error: {path} in_scope={in_scope} {e}"); }
            if in_scope { error = Some(e); }
            None
        }
    };
    let mut names = Vec::new();
    let (prep, pre_defs) = parsed.as_mut().map(|(pf, _)| {
        let prep = crate::program::prepare_file(pf, &ctx.cfg);
        let plans = crate::def_collector::scan_file_defs(pf, &ctx.cfg, &prep);
        names.extend(prep.idents.iter().map(|&(lo, hi)| load_names.id(pf.bytes(lo, hi))));
        (prep, Arc::new(plans))
    }).unzip();
    let mut image_bytes = 0;
    if let (Some(sink), Some((pf, _))) = (sink, parsed.as_mut()) {
        image_bytes = crate::program::write_image(sink, &path, pf);
        if image_bytes > 0 {
            WORKER_IMAGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            WORKER_IMAGE_BYTES.fetch_add(image_bytes as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let verify = ctx.cfg.session.runtime.parse_verify.then(|| VERIFY.get().copied()).flatten();
    ((krate, path), Parsed { file: Preparsed { parsed, prep, mod_path, src_len, verify, error, image_bytes, derive_failures }, pre_defs, names, world: Some(ctx.world) })
}

/// RELAX_BOOT_TRACE=1: boot-path timing and why files were parsed again (stderr `boot-trace`).
pub fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("RELAX_BOOT_TRACE").is_ok())
}

/// RELAX_TRACE, read once (parse workers ask per expansion; std::env::var takes the env lock and
/// allocates).
pub fn relax_trace() -> Option<&'static str> {
    static T: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&T, "RELAX_TRACE")
}

/// RELAX_DERIVES=0 (derives are not expanded; measurement baseline), read once.
pub fn derives_off(options: &crate::options::Options) -> bool {
    !options.derives
}

/// Parse-time split for RELAX_BOOT_TRACE: 0 fn bodies, 1 derives, 2 macro_rules transcription,
/// 3 built-in macros (format family etc.), 4 hosted / native fn-like macros; outermost call per slot only.
pub static PHASE_NS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

pub fn timed<R>(slot: usize, f: impl FnOnce() -> R) -> R {
    let _reload = (slot != 0).then(|| crate::parse_work::time(match slot { 1 => 2, 2 => 4, _ => 3 }));
    thread_local! {
        static DEPTH: std::cell::Cell<[u8; 5]> = const { std::cell::Cell::new([0; 5]) };
    }
    use crate::memstat::Tag;
    let _mem = crate::memstat::tag([Tag::ParseBody, Tag::Derive, Tag::MacroRules, Tag::Fmt, Tag::MacOther][slot.min(4)]);
    if !trace() {
        return f();
    }
    let mut d = DEPTH.with(|d| d.get());
    if d[slot] > 0 {
        return f();
    }
    d[slot] = 1;
    DEPTH.with(|x| x.set(d));
    let t = std::time::Instant::now();
    let r = f();
    PHASE_NS[slot].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    let mut d = DEPTH.with(|d| d.get());
    d[slot] = 0;
    DEPTH.with(|x| x.set(d));
    r
}

/// Per macro name: (calls, ns) for RELAX_BOOT_TRACE.
pub static BY_NAME: Mutex<Vec<(String, u64, u64)>> = Mutex::new(Vec::new());

pub fn timed_named<R>(slot: usize, name: &str, f: impl FnOnce() -> R) -> R {
    if !trace() {
        return timed(slot, f);
    }
    let t = std::time::Instant::now();
    let r = timed(slot, f);
    let ns = t.elapsed().as_nanos() as u64;
    let mut m = BY_NAME.lock().unwrap();
    match m.iter_mut().find(|e| e.0 == name) {
        Some(e) => {
            e.1 += 1;
            e.2 += ns;
        }
        None => m.push((name.to_string(), 1, ns)),
    }
    r
}

/// Time the sequential loader waited for parse results (boot trace).
pub static WAIT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Time spent publishing crates under the pool lock (boot trace).
pub static PUBLISH_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Worker CPU time spent parsing (boot trace).
pub static PARSE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// a crate loaded while the program runs (a run-time module): parsed on the calling thread,
    /// no parse workers (hotreload lane)
    pub static SINGLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn jobs() -> usize {
    if SINGLE.with(|s| s.get()) {
        return 1;
    }
    crate::options::parse_jobs(std::env::var_os("RELAX_JOBS"))
}

/// The answers of `par_lookups`, taken in item order.
pub(crate) struct Lookups<R> {
    answers: std::iter::Flatten<std::vec::IntoIter<Vec<Option<R>>>>,
    /// what the lookups of the items that have an answer noted, by item
    notes: std::iter::Peekable<std::iter::Flatten<std::vec::IntoIter<Vec<(usize, crate::program::LookupNotes)>>>>,
    item: usize,
}

impl<R> Lookups<R> {
    /// The next item's answer, what its lookups noted now noted on this thread. None: the caller
    /// looks the item up itself, now.
    pub(crate) fn next(&mut self, prog: &crate::program::Program) -> Option<R> {
        let item = self.item;
        self.item += 1;
        let answer = self.answers.next()??;
        if let Some((_, notes)) = self.notes.next_if(|n| n.0 == item) { notes.note(prog); }
        Some(answer)
    }
}

/// Looks `items` up on the loader's workers, for a pass that then takes them in order (`Lookups`)
/// and writes to the program. `f` (with a state of its own per chunk) only reads the program, by
/// name lookups and paths, not `glob_ambiguity` or `traits_in_scope`; None where it cannot answer.
/// The caller also looks up itself what met a glob cycle, and every item when they are few or there
/// is one worker: the program, its caches and the thread's notes are left as by one thread.
pub(crate) fn par_lookups<T: Sync, S: Default, R: Send>(items: &[T], f: impl Fn(&mut S, &T) -> Option<R> + Sync) -> Lookups<R> {
    use crate::program::{ahead_notes, look_ahead, quiet_lookups};
    // below this many items a worker costs more to start than it saves
    const WORTH: usize = 256;
    let jobs = jobs().min(items.len() / WORTH);
    #[cfg(test)]
    let jobs = LookupSchedule::jobs().unwrap_or(jobs).min(items.len());
    let mut done = Vec::new();
    if jobs >= 2 {
        let size = items.len().div_ceil(jobs * 4);
        let chunks: Vec<(usize, &[T])> = items.chunks(size).enumerate().map(|(k, c)| (k * size, c)).collect();
        #[cfg(test)]
        let chunks = LookupSchedule::order(chunks);
        let (next, quiet) = (std::sync::atomic::AtomicUsize::new(0), quiet_lookups());
        done = crate::pool::scope(|scope| {
            let workers: Vec<_> = (0..jobs).map(|_| scope.spawn(|| look_ahead(quiet, || {
                let mut out = Vec::new();
                while let Some(&(first, chunk)) = chunks.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let (mut state, mut answers, mut notes) = (S::default(), Vec::with_capacity(chunk.len()), Vec::new());
                    for (k, item) in chunk.iter().enumerate() {
                        let answer = f(&mut state, item);
                        let noted = ahead_notes();
                        let answer = answer.filter(|_| noted.is_some());
                        if let Some(noted) = noted.filter(|n| answer.is_some() && !n.is_empty()) { notes.push((first + k, noted)); }
                        answers.push(answer);
                    }
                    out.push((first, answers, notes));
                }
                out
            }))).collect();
            workers.into_iter().flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
        });
        done.sort_unstable_by_key(|d| d.0);
        #[cfg(test)]
        LookupSchedule::count(done.iter().flat_map(|d| &d.1).filter(|a| a.is_some()).count());
    }
    let (answers, notes): (Vec<_>, Vec<_>) = done.into_iter().map(|(_, answers, notes)| (answers, notes)).unzip();
    Lookups { answers: answers.into_iter().flatten(), notes: notes.into_iter().flatten().peekable(), item: 0 }
}

/// How `par_lookups` runs on this thread while it lives, whatever RELAX_JOBS and the item count say:
/// on `jobs` workers (1: also a single-thread load), the last chunks first when `backward`.
#[cfg(test)]
pub(crate) struct LookupSchedule { before: Option<(usize, bool)>, single: bool }

#[cfg(test)]
thread_local! {
    static SCHEDULE: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
    static ANSWERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl LookupSchedule {
    pub(crate) fn set(jobs: usize, backward: bool) -> Self {
        Self { before: SCHEDULE.replace(Some((jobs, backward))), single: SINGLE.replace(jobs == 1) }
    }
    fn jobs() -> Option<usize> { SCHEDULE.get().map(|s| s.0) }
    fn order<T>(mut chunks: Vec<T>) -> Vec<T> {
        if SCHEDULE.get().is_some_and(|s| s.1) { chunks.reverse(); }
        chunks
    }
    fn count(n: usize) { ANSWERED.set(ANSWERED.get() + n); }
    /// How many items workers answered for this thread since the last call.
    pub(crate) fn answered() -> usize { ANSWERED.take() }
}

#[cfg(test)]
impl Drop for LookupSchedule {
    fn drop(&mut self) {
        SCHEDULE.set(self.before);
        SINGLE.set(self.single);
    }
}

/// A scanned file's source bytes: its own, a mapped image's, or the registry's authored bytes
/// shared (a scan of an authored file with no expansion text holds the one copy the registry
/// holds, not a second one).
#[derive(Clone)]
pub(crate) enum ScanBytes {
    Owned(Vec<u8>),
    Mapped(&'static [u8]),
    Shared(Arc<[u8]>),
    SharedPrefix(Arc<Vec<u8>>, usize),
}
impl std::ops::Deref for ScanBytes {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped(s) => s,
            Self::Shared(a) => a,
            Self::SharedPrefix(a, len) => &a[..(*len).min(a.len())],
        }
    }
}
impl From<Vec<u8>> for ScanBytes {
    fn from(v: Vec<u8>) -> Self { Self::Owned(v) }
}
impl From<&crate::source::SourceBytes> for ScanBytes {
    fn from(src: &crate::source::SourceBytes) -> Self {
        match src {
            crate::source::SourceBytes::Shared(a) => Self::Shared(a.clone()),
            crate::source::SourceBytes::SharedPrefix(a, len) => Self::SharedPrefix(a.clone(), *len),
            crate::source::SourceBytes::Mapped(m) => Self::Mapped(m),
        }
    }
}

/// A scanned file: source, tokens, its `macro_rules!` definitions in token order and the
/// module files it declares (path, dir for their `mod x;`, module path).
#[derive(Clone)]
struct Scanned {
    src_len: usize,
    probes: Vec<(String, bool)>,
    src: ScanBytes,
    toks: crate::arena::Arena<Tok>,
    defs: Vec<crate::macros::MacroDef>,
    children: Vec<(String, String, String)>,
    /// `use path::{orig as alias}` imports: (alias, first path segment, orig)
    aliases: Vec<(String, String, String)>,
    /// `#[macro_use] extern crate dep;` crates
    macro_use: Vec<String>,
    /// module-level `use` / `extern crate` bindings (macro path resolution)
    uses: Vec<crate::macros::UseItem>,
    /// module paths of the file (its own and inline / declared children)
    mods: Vec<String>,
    /// the `mod` item of each module declared in the file
    mod_items: Vec<(String, crate::macros::ModItem)>,
    /// `#![macro_use]` belongs to this file's module bodies, not their declarations.
    inner_macro_use: Vec<String>,
    /// `#![recursion_limit = ".."]` in the file's leading inner attributes
    pub(crate) recursion_limit: Option<u32>,
    /// the files `include!`d at item position, with their content hashes: inputs of the scan
    included: Vec<(String, u128)>,
}

/// The text of a plain string literal token (`"a/b.rs"`, `r"a/b.rs"`, `r#"a/b.rs"#`); None for one
/// with escapes or a byte or C string.
fn plain_str(lit: &[u8]) -> Option<String> {
    let lit = std::str::from_utf8(lit).ok()?;
    let raw = lit.strip_prefix('r').map(|r| r.trim_matches('#'));
    let body = raw.unwrap_or(lit).strip_prefix('"')?.strip_suffix('"')?;
    (raw.is_some() || !body.contains('\\')).then(|| body.to_string())
}

thread_local! {
    /// the files an `include!` scan is inside of on this thread (a file that includes itself, a
    /// rustc error, stops at the repeat)
    static INCLUDING: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The scan of a file `include!`d into module `mpath`, and its content hash. Its `mod x;` resolve
/// in its own folder, in any module (rustc's expand_include sets the module's directory to the
/// included file's and owns it).
fn scan_included(path: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, context: &crate::source_context::Context, surface: ScanSurface) -> Option<(u128, Scanned)> {
    if INCLUDING.with(|c| c.borrow().iter().any(|p| p == path)) { return None; }
    let source = context.read_source(path).ok()?;
    let hash = source.hash_for(path);
    let src = ScanBytes::from(&source.src);
    let mut toks = Vec::with_capacity(src.len() / 4);
    crate::lexer::lex(&src, edition, &mut toks).ok()?;
    INCLUDING.with(|c| c.borrow_mut().push(path.to_string()));
    let s = scan_tokens(path, crate::program::dir_of(path), mpath, krate, edition, cfg, src.len(), src, toks, context, surface, false).into_option();
    INCLUDING.with(|c| { c.borrow_mut().pop(); });
    Some((hash, s?))
}

/// The bindings of a `use` tree in tokens `lo..hi` (after `use`, before `;`) under `prefix`.
/// The `;` of the `use` item at `toks[at]`; None when what follows is no use tree.
fn use_item_end(toks: &[Tok], at: usize) -> Option<usize> {
    let mut depth = 0u32;
    for (j, t) in toks.iter().enumerate().skip(at + 1) {
        match t.kind {
            T::Semi => return (depth == 0).then_some(j),
            T::OpenBrace => depth += 1,
            T::CloseBrace => depth = depth.checked_sub(1)?,
            T::Ident | T::RawIdent | T::PathSep | T::Comma | T::Star | T::KwAs | T::KwCrate | T::KwSelfValue | T::KwSuper => {}
            _ => return None,
        }
    }
    None
}

/// Read the visibility immediately before this item. Block imports have no
/// visibility outside the enclosing module in the prescan.
fn scan_vis(src: &[u8], toks: &[Tok], i: usize, module_level: bool) -> crate::macros::UseVis {
    use crate::macros::UseVis;
    if !module_level || i == 0 { return UseVis::Private; }
    match toks[i - 1].kind {
        T::KwPub => return UseVis::Pub,
        T::CloseParen => {}
        _ => return UseVis::Private,
    }
    // Visibility paths contain no nested delimiters.
    let mut open = i - 1;
    while open > 0 {
        open -= 1;
        match toks[open].kind {
            T::OpenParen => break,
            T::KwIn | T::KwCrate | T::KwSuper | T::KwSelfValue | T::PathSep | T::Ident | T::RawIdent => {}
            _ => return UseVis::Private,
        }
    }
    if open == 0 || toks[open - 1].kind != T::KwPub { return UseVis::Private; }
    let mut inner = &toks[open + 1..i - 1];
    if inner.first().is_some_and(|t| t.kind == T::KwIn) {
        inner = &inner[1..];
    } else if inner.len() != 1 {
        return UseVis::Private;
    } else {
        return match inner[0].kind {
            T::KwCrate => UseVis::Crate,
            T::KwSuper => UseVis::Super,
            _ => UseVis::Private,
        };
    }
    if let [one] = inner {
        match one.kind {
            T::KwCrate => return UseVis::Crate,
            T::KwSuper => return UseVis::Super,
            T::KwSelfValue => return UseVis::Private,
            _ => {}
        }
    }
    let mut path = Vec::new();
    if inner.first().is_some_and(|t| t.kind == T::PathSep) {
        path.push(String::new());
        inner = &inner[1..];
    }
    if inner.is_empty() || inner.len() % 2 == 0 { return UseVis::Private; }
    for (j, t) in inner.iter().enumerate() {
        if j % 2 == 1 {
            if t.kind != T::PathSep { return UseVis::Private; }
        } else if matches!(t.kind, T::Ident | T::RawIdent | T::KwCrate | T::KwSuper | T::KwSelfValue) {
            path.push(String::from_utf8_lossy(&src[t.lo as usize..t.hi as usize]).trim_start_matches("r#").to_string());
        } else {
            return UseVis::Private;
        }
    }
    UseVis::In(path)
}

pub(crate) fn use_tree(text: &dyn Fn(usize) -> String, toks: &[Tok], lo: usize, hi: usize, prefix: &[String], module: &str, vis: &crate::macros::UseVis, out: &mut Vec<crate::macros::UseItem>) {
    let mut path: Vec<String> = prefix.to_vec();
    let mut i = lo;
    if i < hi && toks[i].kind == T::PathSep && prefix.is_empty() {
        path.push(String::new());
        i += 1;
    }
    while i < hi {
        match toks[i].kind {
            T::OpenBrace => {
                // `{a, b::c, d as e, f::*}`: top-level comma-separated subtrees
                let mut d = 0i32;
                let mut s = i + 1;
                let mut k = i;
                while k < hi {
                    match toks[k].kind {
                        T::OpenBrace => d += 1,
                        T::CloseBrace => {
                            d -= 1;
                            if d == 0 {
                                if k > s {
                                    use_tree(text, toks, s, k, &path, module, vis, out);
                                }
                                break;
                            }
                        }
                        T::Comma if d == 1 => {
                            if k > s {
                                use_tree(text, toks, s, k, &path, module, vis, out);
                            }
                            s = k + 1;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                return;
            }
            T::Star => {
                out.push(crate::macros::UseItem { module: module.to_string(), path, bind: None, vis: vis.clone() });
                return;
            }
            T::PathSep => i += 1,
            _ => {
                let t = text(i);
                if t == "as" {
                    // `x as y` / `x as _`
                    if i + 1 < hi {
                        let b = text(i + 1);
                        if b != "_" && !path.is_empty() {
                            let last = path.last().cloned().unwrap_or_default();
                            let p = if last == "self" { path[..path.len() - 1].to_vec() } else { path.clone() };
                            out.push(crate::macros::UseItem { module: module.to_string(), path: p, bind: Some(b), vis: vis.clone() });
                        }
                    }
                    return;
                }
                path.push(t);
                i += 1;
            }
        }
    }
    // a plain path: bound under its last segment (`a::{self}` binds `a`)
    if let Some(last) = path.last().cloned() {
        if last == "self" {
            if path.len() >= 2 {
                let b = path[path.len() - 2].clone();
                out.push(crate::macros::UseItem { module: module.to_string(), path: path[..path.len() - 1].to_vec(), bind: Some(b), vis: vis.clone() });
            }
        } else if !last.is_empty() {
            out.push(crate::macros::UseItem { module: module.to_string(), path, bind: Some(last), vis: vis.clone() });
        }
    }
}

/// Attributes of a declaration, configured before the prescan publishes it.
struct DeclAttrs {
    active: bool,
    path: Option<String>,
    macro_use: bool,
    exported: bool,
    local_inner: bool,
}

fn decl_attrs(src: &[u8], toks: &[Tok], i: usize, cfg: &CfgSet) -> DeclAttrs {
    let p = Src { src, plain: toks, ext: &[], parts: None };
    let attrs = crate::cfg::attrs_before(p, i, cfg);
    let mut out = DeclAttrs {
        active: crate::cfg::active(p, &attrs, cfg),
        path: None,
        macro_use: false,
        exported: false,
        local_inner: false,
    };
    for attr in attrs {
        let lo = attr.toks.lo as usize;
        let hi = attr.toks.hi as usize;
        if lo >= hi { continue; }
        match crate::cfg::tok_str(p, lo) {
            b"path" if lo + 2 < hi && toks[lo + 1].kind == T::Eq => {
                out.path = Some(String::from_utf8_lossy(crate::cfg::tok_str(p, lo + 2)).trim_matches('"').to_string());
            }
            b"macro_use" => out.macro_use = true,
            b"macro_export" => {
                out.exported = true;
                out.local_inner |= (lo + 1..hi).any(|k| crate::cfg::tok_str(p, k) == b"local_inner_macros");
            }
            _ => {}
        }
    }
    out
}

/// Leading inner attributes, configured just like the parser's `inner_attrs`.
fn inner_attrs(src: &[u8], toks: &[Tok], cfg: &CfgSet) -> Vec<Attr> {
    let mut attrs = Vec::new();
    let mut i = 0;
    while i + 2 < toks.len() && toks[i].kind == T::Pound && toks[i + 1].kind == T::Not && toks[i + 2].kind == T::OpenBracket {
        let mut d = 0i32;
        let mut j = i + 2;
        while j < toks.len() {
            match toks[j].kind {
                T::OpenBracket => d += 1,
                T::CloseBracket => {
                    d -= 1;
                    if d == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        attrs.push(Attr { inner: true, toks: TokRange { lo: (i + 3) as u32, hi: j as u32 } });
        i = j + 1;
    }
    crate::cfg::expand_cfg_attr_list(Src { src, plain: toks, ext: &[], parts: None }, &attrs, cfg)
}

/// The file's leading inner attributes (`#![..]`) hold their #[cfg]s.
pub fn file_cfg_active(src: &[u8], toks: &[Tok], cfg: &CfgSet) -> bool {
    let attrs = inner_attrs(src, toks, cfg);
    crate::cfg::active(Src { src, plain: toks, ext: &[], parts: None }, &attrs, cfg)
}

fn inner_macro_use(src: &[u8], toks: &[Tok], cfg: &CfgSet) -> bool {
    let p = Src { src, plain: toks, ext: &[], parts: None };
    inner_attrs(src, toks, cfg).iter().any(|a| a.toks.hi > a.toks.lo && crate::cfg::tok_str(p, a.toks.lo as usize) == b"macro_use")
}

enum ScanOutcome<T> {
    Done(T),
    /// An active item-position hosted proc macro was encountered while streaming
    /// proc-macro build outputs were still pending.
    DeferMacros,
    Failed,
}

impl<T> ScanOutcome<T> {
    fn into_option(self) -> Option<T> {
        match self {
            Self::Done(v) => Some(v),
            Self::DeferMacros | Self::Failed => None,
        }
    }
}

/// A file's scan, with its skeleton lex's lazy bodies and their flags (the parse job reads them
/// and scans no body again).
fn scan_file(path: &str, dir: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, context: &crate::source_context::Context, mode: ScanMode, defer_hosted_macros: bool) -> ScanOutcome<FileScan> {
    let _profile = crate::load_profile::span(cfg.session.runtime.profile, "prescan", path);
    let Ok(source) = context.read_source(path) else { return ScanOutcome::Failed };
    let hash = source.hash_for(path);
    match scan_text_lexed(path, dir, mpath, krate, edition, cfg, source.src.to_vec().into(), context, mode, defer_hosted_macros) {
        ScanOutcome::Done((scan, lazy)) => ScanOutcome::Done((scan, lazy, hash)),
        ScanOutcome::DeferMacros => ScanOutcome::DeferMacros,
        ScanOutcome::Failed => ScanOutcome::Failed,
    }
}

fn scan_text(path: &str, dir: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, src: ScanBytes, context: &crate::source_context::Context) -> Option<Scanned> {
    scan_text_mode(path, dir, mpath, krate, edition, cfg, src, context, false)
}

fn scan_text_mode(path: &str, dir: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, src: ScanBytes, context: &crate::source_context::Context, declarations_only: bool) -> Option<Scanned> {
    let mode = if declarations_only { ScanMode::Declarations } else { ScanMode::Planned };
    scan_text_lexed(path, dir, mpath, krate, edition, cfg, src, context, mode, false).into_option().map(|s| s.0)
}

#[derive(Clone, Copy, PartialEq)]
enum ScanMode { Eager, Planned, Declarations }

/// scan_text_mode, with the `lexer::LazyBodyTok`s of its skeleton lex (none for a full lex).
fn scan_text_lexed(path: &str, dir: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, src: ScanBytes, context: &crate::source_context::Context, mode: ScanMode, defer_hosted_macros: bool) -> ScanOutcome<(Scanned, Vec<crate::lexer::LazyBodyTok>)> {
    let declarations_only = mode == ScanMode::Declarations;
    let macro_surface = !declarations_only || cfg.session.options.rs_lazy;
    let src_len = src.len();
    let mut toks;
    let mut lazy_meta = Vec::new();
    if cfg.session.options.rs_lazy {
        // the scan's lex: the parse's tokens, or (declarations only) the outline's input,
        // whose cfg-active tokens the scan keeps; the outline keeps only its name index
        toks = Vec::with_capacity(src.len() / 4);
        if crate::lexer::lex(&src, edition, &mut toks).is_err() { return ScanOutcome::Failed; }
        if mode == ScanMode::Eager && !crate::why::enabled() && !crate::rs_outline::verify_elision() {
            if crate::rs_outline::check_lexed(&src, &toks, cfg).is_none() { return ScanOutcome::Failed; }
        } else {
            let Some((_, active)) = context.rust_outline_lexed(path, &src, edition, cfg, &toks) else { return ScanOutcome::Failed };
            if declarations_only { toks = active; }
        }
        toks.shrink_to_fit();
    } else {
        let _profile = crate::load_profile::span(cfg.session.runtime.profile, "source-lex", path);
        toks = Vec::with_capacity(src.len() / 4);
        if crate::parser::lazy_auto() && !declarations_only {
            // a lazy load's parse keeps the fn bodies it can do later as one token each (W2.3a):
            // they hold no import, module, macro definition or item macro the scan reads
            if crate::lexer::lex_skeleton_into(&src, edition, &mut toks, Some(&mut lazy_meta)).is_err() { return ScanOutcome::Failed; }
        } else {
            if crate::lexer::lex(&src, edition, &mut toks).is_err() { return ScanOutcome::Failed; }
        }
        toks.shrink_to_fit();
    }
    if declarations_only && !cfg.session.options.rs_lazy {
        toks = lazy::demand::active_tokens(&src, &toks, cfg);
    }
    match scan_tokens(path, dir, mpath, krate, edition, cfg, src_len, src, toks, context, if macro_surface { ScanSurface::Macros } else { ScanSurface::Modules }, defer_hosted_macros) {
        ScanOutcome::Done(scanned) => ScanOutcome::Done((scanned, lazy_meta)),
        ScanOutcome::DeferMacros => ScanOutcome::DeferMacros,
        ScanOutcome::Failed => ScanOutcome::Failed,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImportFastPath { Skip, Fallback }

fn import_edit_fast_path(previous: &crate::parser::ParsedFile, old: &[u8], src: &[u8]) -> ImportFastPath {
    use crate::skip_body::{simd_diff_range, simd_skip_body, SB_HAS_ANY_MAC, SB_HAS_INNER_ATTR, SB_HAS_MISMATCH,
        SB_HAS_USE_MOD_EXTERN};
    let (prefix, old_end, new_end) = simd_diff_range(old, src);
    if prefix == old.len() && prefix == src.len() { return ImportFastPath::Skip; }
    if previous.token_input { return ImportFastPath::Fallback; }
    // (any macro call: a pure built-in's name may be another crate's import-defining macro)
    let forbidden = SB_HAS_USE_MOD_EXTERN | SB_HAS_ANY_MAC | SB_HAS_INNER_ATTR | SB_HAS_MISMATCH;
    for item in previous.ast.items.iter() {
        let crate::ast::ItemKind::Fn(sig, body, _) = item.kind else { continue };
        let (lo, hi) = if let Some(b) = body.get() {
            let block = previous.ast.block(b);
            (block.lo as usize, block.hi as usize)
        } else if let Some(r) = previous.ast.fn_sig(sig).lazy_body.get() {
            if r.lo == 0 || r.hi as usize >= previous.toks.len() { continue; }
            (previous.tok(r.lo - 1).lo as usize, previous.tok(r.hi).hi as usize)
        } else { continue };
        if lo >= prefix || old_end >= hi || hi > old.len() || hi - lo < 2 ||
            old[lo] != b'{' || old[hi - 1] != b'}' { continue; }
        let clean = |text, close| simd_skip_body(text, lo, previous.edition)
            .is_some_and(|m| m.byte_hi as usize == close && m.flags & forbidden == 0);
        let close = new_end + (hi - 1 - old_end);
        if clean(old, hi - 1) && clean(src, close) { return ImportFastPath::Skip; }
    }
    ImportFastPath::Fallback
}

/// What an edit to the snapshot's file changes in its crate's imports (None: nothing, or text
/// the lexer refuses, which the parse reports). The macro definitions it adds come from the parse.
pub(crate) fn import_edit(s: &crate::program::ParseSnapshot, src: &[u8]) -> Option<crate::macros::ImportEdit> {
    let previous = s.previous.as_ref()?;
    let old = &previous.src[..previous.src_len as usize];
    if import_edit_fast_path(previous, old, src) == ImportFastPath::Skip { return None; }
    let imports = |text: &[u8]| file_imports(&s.path, &s.dir, &s.mod_path, &s.kname, s.edition, &s.cfg, text, &s.context);
    let (was, now) = (imports(old)?, imports(src)?);
    if was.same_as(&now) { return None; }
    Some(crate::macros::ImportEdit { krate: s.kname.clone(), root: s.root.clone(), was, now })
}

/// A module file a live edit declared: no prescan read its imports.
pub(crate) fn new_file_imports(path: &str, mpath: &str, krate: &str, root: &str, edition: u16, cfg: &CfgSet, src: &[u8], context: &crate::source_context::Context) -> Option<crate::macros::ImportEdit> {
    let dir = if path.ends_with("/mod.rs") { crate::program::dir_of(path).to_string() } else { format!("{}/{}", crate::program::dir_of(path), crate::program::stem_of(path)) };
    let now = file_imports(path, &dir, mpath, krate, edition, cfg, src, context)?;
    Some(crate::macros::ImportEdit { krate: krate.to_string(), root: root.to_string(), was: Default::default(), now })
}

fn file_imports(path: &str, dir: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, src: &[u8], context: &crate::source_context::Context) -> Option<crate::macros::FileImports> {
    let mut toks = Vec::with_capacity(src.len() / 4);
    crate::lexer::lex(src, edition, &mut toks).ok()?;
    let scan = scan_tokens(path, dir, mpath, krate, edition, cfg, src.len(), src.to_vec().into(), toks, context, ScanSurface::Imports, false).into_option()?;
    Some(crate::macros::FileImports { uses: scan.uses, aliases: scan.aliases, macro_use: scan.macro_use, mods: scan.mods, mod_items: scan.mod_items, inner_macro_use: scan.inner_macro_use })
}

/// What a scan reads besides the file's modules.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ScanSurface {
    Modules,
    Imports,
    /// imports and macro definitions, running the hosted item macros that can define them
    Macros,
}

fn scan_tokens(path: &str, dir: &str, mpath: &str, krate: &str, edition: u16, cfg: &CfgSet, src_len: usize,
    src: ScanBytes, toks: Vec<Tok>, context: &crate::source_context::Context, surface: ScanSurface, defer_hosted_macros: bool,
) -> ScanOutcome<Scanned> {
    // A scan of one of the macro world's crates runs for the world's builder, on whichever thread
    // takes it (a parse worker, a demand plan's discovery). A hosted item macro in it that the boot
    // world lacks (builtins.rs prescan_defs) must not wait for the world, as on the builder's own
    // thread: the builder waits for this scan (take_ahead). A parse job carries the same state
    // (CrateCtx::world). Before: every scan worker stood in pmhost world_inner behind the builder,
    // which stood in take_ahead (sqlx-macros' world holds tokio, serde_json and time).
    struct ForBuilder(bool);
    impl Drop for ForBuilder {
        fn drop(&mut self) { crate::macro_reg::set_world_builder(self.0); }
    }
    let _for_builder = context.world_builder().then(|| {
        let was = crate::macro_reg::world_builder();
        crate::macro_reg::set_world_builder(true);
        ForBuilder(was)
    });
    let mut defs = Vec::new();
    let mut children = Vec::new();
    let mut probes = Vec::new();
    let mut aliases = Vec::new();
    let mut included: Vec<(String, u128)> = Vec::new();
    let mut macro_use = Vec::new();
    let mut uses: Vec<crate::macros::UseItem> = Vec::new();
    let mut mods: Vec<String> = vec![mpath.to_string()];
    let mut mod_items: Vec<(String, crate::macros::ModItem)> = Vec::new();
    if !file_cfg_active(&src, &toks, cfg) {
        // `#![cfg(false)]` file: removed with its module; nothing in it counts
        return ScanOutcome::Done(Scanned { src_len, src, toks: toks.into(), defs, children, probes, aliases, macro_use, uses, mods: Vec::new(), mod_items: Vec::new(), inner_macro_use: Vec::new(), recursion_limit: None, included: Vec::new() });
    }
    let mut inner_macro_uses = Vec::new();
    if inner_macro_use(&src, &toks, cfg) { inner_macro_uses.push(mpath.to_string()); }
    let mut recursion_limit = None;
    {
        let mut i = 0;
        while i + 5 < toks.len() && toks[i].kind == T::Pound && toks[i + 1].kind == T::Not && toks[i + 2].kind == T::OpenBracket {
            let mut d = 0i32;
            let mut j = i + 2;
            while j < toks.len() {
                match toks[j].kind {
                    T::OpenBracket => d += 1,
                    T::CloseBracket => { d -= 1; if d == 0 { break; } }
                    _ => {}
                }
                j += 1;
            }
            if j == i + 6 && &src[toks[i + 3].lo as usize..toks[i + 3].hi as usize] == b"recursion_limit" && toks[i + 4].kind == T::Eq {
                if let Ok(s) = std::str::from_utf8(&src[toks[i + 5].lo as usize..toks[i + 5].hi as usize]) {
                    recursion_limit = s.trim_matches('"').parse::<u32>().ok().or(recursion_limit);
                }
            }
            i = j + 1;
        }
    }
    {
        let text = |i: usize| -> &[u8] { &src[toks[i].lo as usize..toks[i].hi as usize] };
        let fdir = crate::program::dir_of(path).to_string();
        // inline `mod x { .. }` nesting: (brace depth inside it, its dir, its module path, active)
        let mut dirs: Vec<(u32, String, String, bool)> = vec![(0, dir.to_string(), mpath.to_string(), true)];
        let mut depth = 0u32;
        let mut i = 0;
        while i < toks.len() {
            let k = toks[i].kind;
            match k {
                T::OpenBrace => depth += 1,
                T::CloseBrace => {
                    if dirs.len() > 1 && dirs.last().unwrap().0 == depth {
                        let closed = dirs.pop().unwrap();
                        if let Some(it) = mod_items.iter_mut().rev().find(|(p, _)| *p == closed.2) { it.1.end = toks[i].hi; }
                    }
                    depth = depth.saturating_sub(1);
                }
                // `use std::{eprintln as log_error};`: a macro renamed by `use` (rustc: macros
                // are importable items; `crate::log_error!` names the import). Recorded per
                // crate as alias -> (first path segment, original name); the parser consults it
                // when no macro has the name. The import's `#[cfg]` is evaluated.
                T::KwUse => {
                    // Only the word goes when this is no Rust import: a macro's tokens can say
                    // `use` in their own language (Splash's `use mod.widgets.*`, no `;`), and the
                    // next `;` lies past the braces it sits in.
                    let Some(j) = use_item_end(&toks, i) else {
                        i += 1;
                        continue;
                    };
                    // Demand discovery extracts module bindings in Names::scan;
                    // it never consumes this macro prescan's imports or aliases.
                    if surface == ScanSurface::Modules { i = j + 1; continue; }
                    let attrs = decl_attrs(&src, &toks, i, cfg);
                    // its bindings, for the module (an import in a fn body is block-scoped in
                    // rustc; macro calls inside that body see it -- the module's lookups also do
                    // here, which only matters if another module-level binding shadows it)
                    if attrs.active && dirs.last().map_or(true, |l| l.3) {
                        let vis = scan_vis(&src, &toks, i, depth == dirs.last().unwrap().0);
                        let module = dirs.last().unwrap().2.clone();
                        let tx = |k: usize| String::from_utf8_lossy(text(k)).trim_start_matches("r#").to_string();
                        use_tree(&tx, &toks, i + 1, j, &[], &module, &vis, &mut uses);
                    }
                    if attrs.active && dirs.last().map_or(true, |l| l.3) {
                        let mut f = i + 1;
                        while f < j && toks[f].kind == T::PathSep {
                            f += 1;
                        }
                        let qual = if f < j { String::from_utf8_lossy(text(f)).into_owned() } else { String::new() };
                        let mut m = i + 1;
                        while m + 2 < j {
                            if matches!(toks[m].kind, T::Ident | T::RawIdent) && text(m + 1) == b"as" && matches!(toks[m + 2].kind, T::Ident | T::RawIdent) {
                                let target = String::from_utf8_lossy(text(m)).trim_start_matches("r#").to_string();
                                let alias = String::from_utf8_lossy(text(m + 2)).trim_start_matches("r#").to_string();
                                if alias != "_" {
                                    aliases.push((alias, qual.clone(), target));
                                }
                            }
                            m += 1;
                        }
                        // `use dep::log::{trace, warn};` from another crate: the names as they are
                        // (the dep may export them under another name: `pub use crate::{__trace as
                        // trace}`, followed through the dep's own aliases)
                        let external = !matches!(qual.as_str(), "" | "std" | "core" | "alloc" | "crate" | "self" | "super");
                        if external {
                            for m in f + 1..j {
                                let leaf = matches!(toks[m].kind, T::Ident | T::RawIdent) && (m + 1 >= j || matches!(toks[m + 1].kind, T::Comma | T::CloseBrace)) && text(m - 1) != b"as";
                                if leaf {
                                    let name = String::from_utf8_lossy(text(m)).trim_start_matches("r#").to_string();
                                    if name != "self" {
                                        aliases.push((name.clone(), qual.clone(), name));
                                    }
                                }
                            }
                        }
                    }
                    i = j;
                }
                // `#[macro_use] extern crate dep;`: dep's exported macros in scope (rustc's
                // macro_use prelude)
                T::KwExtern if surface != ScanSurface::Modules && i + 2 < toks.len() && toks[i + 1].kind == T::KwCrate && matches!(toks[i + 2].kind, T::Ident | T::RawIdent | T::KwSelfValue) => {
                    let attrs = decl_attrs(&src, &toks, i, cfg);
                    let n = String::from_utf8_lossy(text(i + 2)).trim_start_matches("r#").to_string();
                    if attrs.active && dirs.last().map_or(true, |l| l.3) {
                        // `extern crate x;` / `extern crate x as y;`: binds the crate in the module
                        let bind = if i + 4 < toks.len() && text(i + 3) == b"as" { String::from_utf8_lossy(text(i + 4)).trim_start_matches("r#").to_string() } else { n.clone() };
                        if n != "self" && bind != "_" {
                            let module = dirs.last().unwrap().2.clone();
                            let vis = scan_vis(&src, &toks, i, depth == dirs.last().unwrap().0);
                            uses.push(crate::macros::UseItem { module, path: vec![String::new(), n.clone()], bind: Some(bind), vis });
                        } else if n == "self" && bind != "self" && bind != "_" {
                            // `extern crate self as name;` (makepad-draw): the crate under another
                            // name -- bound in the module, and at the root in the extern prelude
                            // (the collector below adds it, UseItem path ["crate"])
                            let module = dirs.last().unwrap().2.clone();
                            let vis = scan_vis(&src, &toks, i, depth == dirs.last().unwrap().0);
                            uses.push(crate::macros::UseItem { module, path: vec!["crate".to_string()], bind: Some(bind), vis });
                        }
                    }
                    if attrs.active && dirs.last().map_or(true, |l| l.3) && attrs.macro_use {
                        if n != "self" && !macro_use.contains(&n) {
                            macro_use.push(n);
                        }
                    }
                }
                T::KwMod if i + 2 < toks.len() && matches!(toks[i + 1].kind, T::Ident | T::RawIdent) => {
                    let name = String::from_utf8_lossy(text(i + 1)).trim_start_matches("r#").to_owned();
                    let (cur, cur_path, cur_active) = {
                        let l = dirs.last().unwrap();
                        (l.1.clone(), l.2.clone(), l.3)
                    };
                    let child_path = format!("{}::{}", cur_path, name.trim_start_matches("r#"));
                    let attrs = decl_attrs(&src, &toks, i, cfg);
                    let active = attrs.active;
                    let pa = attrs.path;
                    if cur_active && active {
                        let vis = scan_vis(&src, &toks, i, depth == dirs.last().unwrap().0);
                        mod_items.push((child_path.clone(), crate::macros::ModItem { pos: toks[i].lo, end: toks[i + 2].hi, macro_use: attrs.macro_use, vis }));
                    }
                    if toks[i + 2].kind == T::Semi {
                        if cur_active && active {
                            let explicit_path = pa.is_some();
                            let cands = match pa {
                                Some(p) => vec![crate::crates::join_path(if dirs.len() > 1 { &cur } else { &fdir }, &p)],
                                None => vec![format!("{}/{}.rs", cur, name), format!("{}/{}/mod.rs", cur, name)],
                            };
                            for c in cands {
                                let exists = context.exists(&c);
                                probes.push((c.clone(), exists));
                                if exists {
                                    let cdir = if explicit_path || c.ends_with("/mod.rs") {
                                        crate::program::dir_of(&c).to_string()
                                    } else {
                                        format!("{}/{}", crate::program::dir_of(&c), crate::program::stem_of(&c))
                                    };
                                    if crate::why::enabled() {
                                        crate::why::edge(&c, crate::why::Cause::new(path, crate::lexer::line_col(&src, toks[i].lo).0, "module-decl", &child_path));
                                    }
                                    children.push((c, cdir, child_path.clone()));
                                    mods.push(child_path.clone());
                                    break;
                                }
                            }
                        }
                    } else if toks[i + 2].kind == T::OpenBrace {
                        let active = active && file_cfg_active(&src, &toks[i + 3..], cfg);
                        if cur_active && active {
                            mods.push(child_path.clone());
                            if inner_macro_use(&src, &toks[i + 3..], cfg) { inner_macro_uses.push(child_path.clone()); }
                        }
                        // at file level an explicit path is relative to the file, as a `mod x;`'s is, not
                        // to the module directory a non-mod.rs file implies
                        let child_dir = pa.map_or_else(|| format!("{}/{}", cur, name), |p| crate::crates::join_path(if dirs.len() > 1 { &cur } else { &fdir }, &p));
                        dirs.push((depth + 1, child_dir, child_path, cur_active && active));
                    }
                }
                // `include!("file.rs");` at item position (rustc_builtin_macros source_util.rs
                // expand_include): the file's items are this module's, so its `use`s and `mod`
                // declarations are scanned as the module's, and its `mod x;` resolve in the
                // included file's folder. Its macro definitions come from the parse, as before.
                // (A module the included file declares got no imports: relax issue 173.)
                T::Ident
                    if text(i) == b"include"
                        && i + 4 < toks.len()
                        && toks[i + 1].kind == T::Not
                        && toks[i + 2].kind == T::OpenParen
                        && toks[i + 3].kind == T::Str
                        && toks[i + 4].kind == T::CloseParen
                        && dirs.last().map_or(false, |l| l.0 == depth && l.3) =>
                {
                    if let Some(name) = decl_attrs(&src, &toks, i, cfg).active.then(|| plain_str(text(i + 3))).flatten() {
                        let inc = crate::crates::join_path(&fdir, &name);
                        let module = dirs.last().unwrap().2.clone();
                        let inc_surface = if surface == ScanSurface::Macros { ScanSurface::Imports } else { surface };
                        match scan_included(&inc, &module, krate, edition, cfg, context, inc_surface) {
                            Some((hash, s)) => {
                                probes.push((inc.clone(), true));
                                included.push((inc, hash));
                                included.extend(s.included);
                                probes.extend(s.probes);
                                children.extend(s.children);
                                aliases.extend(s.aliases);
                                macro_use.extend(s.macro_use);
                                uses.extend(s.uses);
                                for m in s.mods {
                                    if !mods.contains(&m) { mods.push(m); }
                                }
                                mod_items.extend(s.mod_items);
                            }
                            None => probes.push((inc, false)),
                        }
                    }
                    i += 5;
                    continue;
                }
                T::Ident
                    if i + 2 < toks.len()
                        && toks[i + 1].kind == T::Not
                        && matches!(toks[i + 2].kind, T::OpenParen | T::OpenBracket | T::OpenBrace)
                        && dirs.last().map_or(false, |l| l.0 == depth && l.3)
                        && crate::builtins::prescan_hosted(&String::from_utf8_lossy(text(i))) =>
                {
                    // item macros that may define macro_rules!: function-like proc macros of
                    // the JIT host called at item position (run here, their macro_rules! kept;
                    // builtins.rs prescan_defs)
                    let close = lazy::demand::close(&toks, i + 2);
                    if close < toks.len() && surface == ScanSurface::Macros && decl_attrs(&src, &toks, i, cfg).active {
                        if defer_hosted_macros {
                            return ScanOutcome::DeferMacros;
                        }
                        let arg = &src[toks[i + 2].hi as usize..toks[close].lo as usize];
                        let env = SCAN_ENV.with(|e| e.borrow().clone());
                        defs.extend(crate::builtins::prescan_defs(cfg, &String::from_utf8_lossy(text(i)), arg, krate, env.as_ref()));
                    }
                    i = close;
                }
                T::Ident if text(i) == b"macro_rules" && i + 3 < toks.len() && toks[i + 1].kind == T::Not => {
                    let name = String::from_utf8_lossy(text(i + 2)).trim_start_matches("r#").to_string();
                    let open = i + 3;
                    let mut d = 0i32;
                    let mut close = open;
                    while close < toks.len() {
                        match toks[close].kind {
                            T::OpenParen | T::OpenBracket | T::OpenBrace => d += 1,
                            T::CloseParen | T::CloseBracket | T::CloseBrace => {
                                d -= 1;
                                if d == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        close += 1;
                    }
                    // The demand outline only needs the definition's tokens.
                    // Building matcher trees here duplicates the real preload.
                    if surface != ScanSurface::Macros { i = close + 1; continue; }
                    // A cfg-false definition must never reach either textual scope or
                    // the crate-root export table, including inside an inactive module.
                    let attrs = decl_attrs(&src, &toks, i, cfg);
                    if !attrs.active || !dirs.last().unwrap().3 {
                        i = close + 1;
                        continue;
                    }
                    let mt = crate::macros::definition_tokens(&toks[open + 1..close.min(toks.len())],
                        |lo, hi| &src[lo as usize..hi as usize]);
                    if let Ok(mut def) = crate::macros::parse_def(&name, krate, edition, &mt) {
                        def.exported = attrs.exported;
                        if attrs.local_inner {
                            crate::macros::local_inner_macros(&mut def);
                        }
                        // the definition the file's own parse makes (MacroScope::define reuses
                        // it: lookups made ahead of load order then replay)
                        def.def_file = path.to_string();
                        def.def_pos = toks[i + 2].lo;
                        def.def_mod = dirs.last().unwrap().2.clone();
                        defs.push(def);
                    }
                    i = close;
                }
                _ => {}
            }
            i += 1;
        }
    }
    ScanOutcome::Done(Scanned { src_len, src, toks: toks.into(), defs, children, probes, aliases, macro_use, uses, mods, mod_items, inner_macro_use: inner_macro_uses, recursion_limit, included })
}

/// Starts the pipeline for `crates` (load order): scans (all crates at once, earliest crate
/// first), then each crate published in order with its parse jobs, on worker threads (none when
/// `jobs()` < 2: the loader scans and parses itself). `base`: the macro table before the first
/// of them loads.
pub fn start(sess: &std::sync::Arc<crate::Session>, crates: Vec<PreCrate>, base: &MacroTable, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, sources: Arc<crate::source::SourceRegistry>) -> (Arc<Pool>, Vec<std::thread::JoinHandle<()>>) {
    start_with_plan(sess, crates, Vec::new(), base, images, bounded, sources, None)
}

/// `envs`: each crate's graph node environment (Pool::crate_env), index for index with `crates`,
/// or empty when every crate is known by its name alone.
pub fn start_with_plan(sess: &std::sync::Arc<crate::Session>, crates: Vec<PreCrate>, envs: CrateEnvs, base: &MacroTable, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, sources: Arc<crate::source::SourceRegistry>, plan: Option<Arc<DemandPlan>>) -> (Arc<Pool>, Vec<std::thread::JoinHandle<()>>) {
    start_with_contexts_plan(sess, crates, envs, base, images, bounded, sources, None, plan, None)
}

pub fn start_with_contexts(sess: &std::sync::Arc<crate::Session>, crates: Vec<PreCrate>, envs: CrateEnvs, base: &MacroTable, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, sources: Arc<crate::source::SourceRegistry>, contexts: Option<Vec<Arc<crate::source_context::Context>>>) -> (Arc<Pool>, Vec<std::thread::JoinHandle<()>>) {
    start_with_contexts_plan(sess, crates, envs, base, images, bounded, sources, contexts, None, None)
}

/// A pending crate's environment comes with its cfg (Pool::unlock_crate_with_env), not from `envs`.
pub fn start_preload_streaming(sess: &Arc<crate::Session>, crates: Vec<PreCrate>, envs: CrateEnvs, base: &MacroTable, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, sources: Arc<crate::source::SourceRegistry>, pending: Vec<bool>) -> (Arc<Pool>, Vec<std::thread::JoinHandle<()>>) {
    start_with_contexts_plan(sess, crates, envs, base, images, bounded, sources, None, None, Some(pending))
}

/// Per crate of a preload, its graph node environment (empty: none has one).
pub type CrateEnvs = Vec<Option<Arc<crate::crates::CrateEnv>>>;

fn start_with_contexts_plan(sess: &std::sync::Arc<crate::Session>, crates: Vec<PreCrate>, envs: CrateEnvs, base: &MacroTable, images: Option<&dyn crate::crate_image::CrateImages>, bounded: bool, sources: Arc<crate::source::SourceRegistry>, contexts: Option<Vec<Arc<crate::source_context::Context>>>, plan: Option<Arc<DemandPlan>>, pending: Option<Vec<bool>>) -> (Arc<Pool>, Vec<std::thread::JoinHandle<()>>) {
    let _profile = crate::load_profile::span(sess.runtime.profile, "front-preload-setup", "main");
    let images = if sources.overridden_paths().is_empty() { images } else { None };
    if let Some(images) = images.filter(|_| pending.is_none()) { images.begin_load(&crates); }
    let jobs = jobs();
    if crate::why::enabled() {
        for c in &crates { crate::why::edge(&c.root, crate::why::Cause::new(&c.root, 1, "crate-root", &c.name)); }
    }
    let n = crates.len();
    // (the plan's own crates and contexts: a pending plan is not waited for here)
    let plan_offset = plan.as_ref().map_or(0, |p| p.crates().len().checked_sub(n).expect("preload is a suffix of the demand plan"));
    let contexts = plan.as_ref().map(|p| {
        assert!(p.crates()[plan_offset..].iter().zip(&crates).all(|(a, b)| a.name == b.name && a.root == b.root));
        p.contexts()[plan_offset..].to_vec()
    }).or(contexts).unwrap_or_else(|| crate::source_context::Context::for_crates(&crates, sources, sess));
    let streaming = pending.is_some();
    let pending = pending.unwrap_or_else(|| vec![false; n]);
    assert_eq!(pending.len(), n);
    assert!(envs.is_empty() || envs.len() == n, "one environment per crate");
    let cfgs = Arc::new(CfgSlots {
        cfgs: crates.iter().zip(&pending).map(|(c, &pending)| {
            if pending { Default::default() } else { std::sync::OnceLock::from(c.cfg.clone()) }
        }).collect(),
        envs: (0..n).map(|ci| match envs.get(ci) {
            Some(Some(env)) if !pending[ci] => std::sync::OnceLock::from(env.clone()),
            _ => std::sync::OnceLock::new(),
        }).collect(),
        remaining: Mutex::new(Ok(pending.iter().filter(|p| **p).count() + usize::from(streaming))), wake: Condvar::new(),
    });
    let demand_plan = plan.or_else(|| (!sess.options.source_eager && sess.options.rs_lazy).then(|| Arc::new(if streaming {
        let slots = cfgs.clone();
        DemandPlan::new_streaming(&crates, contexts.clone(), pending.iter().position(|&p| p).unwrap_or(n), Arc::new(move || slots.wait()))
    } else { DemandPlan::new(&crates, contexts.clone(), images, jobs >= 2) })))
        .filter(|plan| plan.ready().map_or(true, |p| p.counts().1 != 0));
    let planning = demand_plan.as_ref().is_some_and(|p| p.ready().is_none());
    let mut fps = vec![None; n];
    let mut restored = Vec::with_capacity(n);
    let mut previous = Vec::with_capacity(n);
    let mut wants_previous = Vec::new();
    let mut valid = Vec::with_capacity(n);
    for (ci, c) in crates.iter().enumerate() {
        if pending[ci] {
            previous.push(None);
            restored.push(None);
            valid.push(false);
            continue;
        }
        let deps: Option<Vec<u128>> = c.image_deps.iter().map(|&d| fps.get(d).copied().flatten()).collect();
        if images.is_some() && deps.is_none() && trace() {
            let miss: Vec<&str> = c.image_deps.iter().filter(|&&d| fps.get(d).copied().flatten().is_none()).map(|&d| crates.get(d).map_or("?", |x| x.name.as_str())).collect();
            eprintln!("boot-trace: {} parsed: dependencies not restored ({})", c.name, miss.join(", "));
        }
        let plan = demand_plan.as_ref().and_then(|p| p.ready());
        let deferred = plan.map(|p| p.deferred(ci + plan_offset)).unwrap_or_default();
        let plan_id = plan.map_or(0, |p| p.selection_identity(ci + plan_offset));
        let image = deps.as_ref().and_then(|d| images.and_then(|i| {
            let image = i.crate_image_selected(c, &d, plan_id, &deferred);
            if planning { image.or_else(|| i.crate_image(c, &d)) } else { image }
        }));
        valid.push(!planning && image.is_some());
        if images.is_some() && image.is_none() && trace() && c.image_deps.iter().all(|&d| fps.get(d).copied().flatten().is_some()) {
            eprintln!("boot-trace: {} parsed: no valid crate image", c.name);
        }
        fps[ci] = image.as_ref().map(|i| i.fingerprint);
        let image = if planning { image } else { image.filter(|i| !i.fp_only) };
        previous.push(None);
        if image.is_none() { wants_previous.push((ci, deps)); }
        restored.push(image);
    }
    // a parsed crate's unchanged files: earlier records' images. The proc-macro crates known by
    // now (those a partial restore kept and those this load restores) as a record hashes them:
    // those loaded up to its crate (a record written as its crate loaded) or the whole
    // program's (one written at the end of the load). Either holds every proc macro its crate
    // can reach, the loads being in dependency order.
    if let Some(i) = images {
        let retained: Vec<(String, Option<u128>)> = i.retained_proc_macros().into_iter().map(|(n, f)| (n, Some(f))).collect();
        let procs: Vec<(usize, String, Option<u128>)> = crates.iter().enumerate().filter(|(_, c)| c.proc_macro).map(|(k, c)| (k, c.name.clone(), fps[k])).collect();
        let upto = |last: usize| crate::crate_image::proc_fps(retained.iter().cloned()
            .chain(procs.iter().filter(|(k, _, _)| *k <= last).map(|(_, n, f)| (n.clone(), *f))));
        let whole = upto(n);
        for (ci, deps) in wants_previous {
            let c = &crates[ci];
            let mut proc: Vec<u128> = upto(ci).into_iter().chain(whole).collect();
            proc.dedup();
            previous[ci] = if deps.is_some() || !proc.is_empty() { i.previous_files(c, deps.as_deref(), &proc) } else { None };
            if trace() {
                eprintln!("boot-trace: {}: parsed; earlier images: {}", c.name, if previous[ci].is_some() { "yes" } else if deps.is_none() && proc.is_empty() { "dependencies not restored" } else { "none" });
            }
        }
    }
    if let Some(images) = images { images.end_load(); }
    if sess.options.verbose && images.is_some() && (trace() || crate::memstat::enabled()) {
        let count = restored.iter().flatten().count();
        let files: usize = restored.iter().flatten().map(|i| i.files.len()).sum();
        if planning {
            eprintln!("relax front: {count} crate image candidates ({files} files); selection validation on planning worker");
        } else {
            eprintln!("relax front: {} crates from crate images ({} files, no parse), {} crates parsed", count, files, n - count);
        }
    }
    let pending_images = if planning { std::mem::replace(&mut restored, (0..n).map(|_| None).collect()) }
        else { (0..n).map(|_| None).collect() };
    let mut st = PoolState {
        cfg_prefix: pending.iter().position(|&p| p).unwrap_or(n),
        cfg_pending: pending,
        stopped: false,
        finished: false,
        planning,
        failed: None,
        macro_pending: streaming,
        macro_scans: Vec::new(),
        deferred_table: None,
        loaded: vec![false; n],
        images: restored,
        pending_images,
        valid,
        scans: Default::default(),
        scan_seq: 0,
        seen: HashSet::default(),
        found_by: HashMap::default(),
        scan_left: vec![1; n],
        scanned: (0..n).map(|_| HashMap::default()).collect(),
        publishing: false,
        published: 0,
        through: bounded.then_some(1),
        table: base.clone(),
        ahead: HashMap::default(),
        unscoped: Default::default(),
        scopes: HashMap::default(),
        jobs: (0..n).map(|_| ParseQueue::default()).collect(),
        priority_crate: None,
        done: HashMap::default(),
        running: HashSet::default(),
        cancelled: HashSet::default(),
    };
    // the setup's own reads (the first publication); the loader binds again for each load
    let _reads = contexts.first().map(|c| c.bind_source_reads());
    for (ci, c) in crates.iter().enumerate() {
        if st.cfg_pending[ci] || st.pending_images[ci].is_some() { continue; }
        if st.images[ci].is_some() {
            st.scan_left[ci] = 0;
            continue;
        }
        Pool::enqueue_root(&mut st, ci, c);
    }
    let pool = Arc::new(Pool { cfgs, demand_plan, outline: std::sync::OnceLock::new(), plan_offset, contexts, scopes_known: scopes_known(&crates), crates, parse: jobs >= 2, previous, sink: std::sync::OnceLock::new(), names: Default::default(), st: Mutex::new(st), cv: Condvar::new() });
    if let Some(plan) = &pool.demand_plan {
        let weak = Arc::downgrade(&pool);
        plan.on_early_publish(move || {
            if let Some(pool) = weak.upgrade() {
                let st = pool.st.lock().unwrap();
                drop(pool.publish(st));
                pool.cv.notify_all();
            }
        });
    }
    {
        let st = pool.st.lock().unwrap();
        drop(pool.publish(st));
    }
    let replay_sources = pool.contexts.first()
        .filter(|c| c.sources().is_replaying())
        .map(|c| c.sources().clone());
    if planning {
        // The plan completes on its own thread, not a parse worker: the load joins its workers
        // when its last crate is in, and a load that does not wait for the plan (the crates it
        // selects in full) must not wait there either. Completion publishes what waited for it.
        let weak = Arc::downgrade(&pool);
        let plan = pool.demand_plan.clone().expect("a planning pool has a plan");
        let in_world = crate::macro_reg::in_world();
        let replay = replay_sources.clone();
        let started = relax_base::run_threads::spawn("run-demand-select", move || { let _z = crate::zone_alloc::compiler_thread();
            let _replaying = replay.as_ref().map(|s| s.replay());
            crate::macro_reg::set_in_world(in_world);
            {
                let _owned = OwnedPlan(weak.clone());
                plan.complete();
            }
            if let Some(pool) = weak.upgrade() {
                let mut st = pool.st.lock().unwrap();
                if plan.failed() { return; }
                st.planning = false;
                drop(pool.publish(st));
                pool.cv.notify_all();
            }
        });
        if let Err(e) = started {
            pool.fail_external(&format!("starting demand selection: {e}"));
            pool.demand_plan.as_ref().unwrap().fail();
        }
    }
    let mut handles = Vec::new();
    if jobs >= 2 {
        // the macro world's own pool (pmhost) inherits that its threads build it
        let in_world = crate::macro_reg::in_world();
        for worker in 0..jobs {
            let p = pool.clone();
            let sess = sess.clone();
            let replay = replay_sources.clone();
            if let Ok(h) = relax_base::run_threads::spawn_sized(&format!("run-parse-{worker}"), relax_base::run_threads::COMPILER_STACK, move || { let _z = crate::zone_alloc::compiler_thread();
                let _replaying = replay.as_ref().map(|s| s.replay());
                crate::macro_reg::set_in_world(in_world);
                let _mem = crate::memstat::tag(if in_world { crate::memstat::Tag::PmHost } else { crate::memstat::Tag::Parse });
                p.work(&sess, worker)
            }) {
                handles.push(h);
            }
        }
    }
    (pool, handles)
}

/// Rebuild macro prescans from committed buffers using the startup scanner. A package's
/// library and binary share a macro namespace, so refresh both contexts together.
pub fn check_macros(prog: &mut crate::program::Program, krate: u32, files: &[(u32, Vec<u8>)]) -> Vec<(u32, Vec<String>)> {
    let name = prog.syms.str(prog.crates[krate as usize].name).to_string();
    let mut contexts = Vec::new();
    for (k, c) in prog.crates.iter().enumerate().filter(|(_, c)| prog.syms.str(c.name) == name) {
        let mut mods = crate::macros::CrateMods { root: name.clone(), src: c.root_path().to_string(), ..Default::default() };
        for (alias, dep) in &c.deps { mods.externs.insert(prog.syms.str(*alias).to_string(), prog.syms.str(prog.crates[*dep as usize].name).to_string()); }
        let mut scans = Vec::new();
        let mut reachable = Vec::new();
        let root = c.root_path().to_string();
        let mut todo = vec![(root.clone(), crate::program::dir_of(&root).to_string(), name.clone())];
        // every (file, module): one file declared as two modules (`#[path]`) is two modules with
        // their own imports; a file that includes itself (its path an enclosing module's: rustc's
        // error) stops at the repeat
        let mut walked: crate::fxhash::HashSet<(String, String)> = Default::default();
        let mut file_of: HashMap<String, String> = HashMap::default();
        while let Some((path, dir, module)) = todo.pop() {
            let mut up = module.rsplit_once("::").map(|(m, _)| m);
            let mut on_chain = false;
            while let (false, Some(m)) = (on_chain, up) {
                on_chain = file_of.get(m) == Some(&path);
                up = m.rsplit_once("::").map(|(m, _)| m);
            }
            if on_chain || !walked.insert((path.clone(), module.clone())) { continue; }
            file_of.insert(module.clone(), path.clone());
            if !reachable.contains(&path) { reachable.push(path.clone()); }
            let text = files.iter().find(|(f, _)| prog.file_paths[*f as usize] == path).map(|(_, t)| t.clone())
                .or_else(|| crate::vfs::read(&path).ok());
            if let Some(scan) = text.and_then(|t| scan_text(&path, &dir, &module, &name, c.edition, &c.cfg, t.into(), &c.context)) {
                todo.extend(scan.children.iter().rev().cloned());
                scans.push(scan);
            }
        }
        contexts.push((k as u32, reachable, mods, scans));
    }
    let table = std::sync::Arc::make_mut(&mut prog.macros);
    for defs in Arc::make_mut(&mut table.defs).values_mut() { defs.retain(|d| d.krate != name); }
    table.aliases.remove(&name); table.macro_use.remove(&name); table.exp_uses.remove(&name); table.forget_expansion_index(&name); table.sealed.remove(&name);
    table.crates.remove(&name); table.crates.remove(&format!("{}\u{1}lib", name));
    let mut reached = Vec::new();
    for (k, reachable, mut mods, scans) in contexts {
        for scan in scans {
            if scan.recursion_limit.is_some() && mods.recursion_limit.is_none() {
                mods.recursion_limit = scan.recursion_limit;
            }
            for d in scan.defs { table.define(d); }
            for (alias, qual, target) in scan.aliases { table.add_alias(name.clone(), alias, (qual, target)); }
            table.macro_use.entry(name.clone()).or_default().extend(scan.macro_use);
            mods.mods.extend(scan.mods);
            mods.items.extend(scan.mod_items);
            mods.inner_macro_use.extend(scan.inner_macro_use);
            for u in scan.uses { mods.add_use(u); }
        }
        table.add_crate(name.clone(), std::sync::Arc::new(mods));
        reached.push((k, reachable));
    }
    reached
}

#[cfg(test)]
mod cold_tests {
    use super::*;

    #[test]
    fn preload_reuses_authored_hash_for_the_scanned_path_only() {
        let session = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&session, &[]);
        let source = b"pub fn run() -> u32 { 42 }";
        let registry = crate::source::SourceRegistry::default().overlay("shared.rs", Arc::from(&source[..]));
        let context = crate::source_context::Context::new("shared.rs", Arc::new(registry), &session);
        for path in ["shared.rs", "./shared.rs"] {
            let (scan, lazy_meta, hash) = scan_file(path, ".", "test", "test", 2021, &cfg, &context, ScanMode::Eager, false).into_option().unwrap();
            assert_eq!(hash, crate::crate_image::file_hash(path, source));
            let ScanBytes::Owned(src) = scan.src else { panic!("missing owned parse input") };
            let ctx = Arc::new(CrateCtx { context: context.clone(), name: "test".into(), edition: 2021,
                cfg: cfg.clone(), env: None, table: Arc::default(), world: (false, false), ahead: false });
            let job = Job { krate: 0, path: path.into(), mod_path: "test".into(), src, hash,
                toks: scan.toks.into_vec(), lazy_meta, ctx };
            let (_, result) = parse_job(false, job, true, None, &LoadNames::default());
            let (pf, _) = result.file.parsed.unwrap();
            assert_eq!(pf.source_hash(path), hash);
            assert_eq!(pf.source_hash("other.rs"), crate::crate_image::file_hash("other.rs", source));
        }
    }

    #[test]
    fn preload_script_failure_wakes_loader_and_lazy_selection() {
        let mut session = crate::Session::default();
        session.options.rs_lazy = true;
        session.options.source_eager = false;
        let sess = Arc::new(session);
        let c = PreCrate { name: "scripted".into(), root: "scripted.rs".into(), edition: 2021,
            cfg: CfgSet::host(&sess, &[]), deps: vec![], image_deps: vec![], image_dep_names: vec![],
            proc_macro: false, is_bin: false, harness: false };
        let (pool, workers) = start_preload_streaming(&sess, vec![c], Vec::new(), &MacroTable::default(), None, false, Default::default(), vec![true]);
        let plan = pool.demand_plan.as_ref().unwrap();
        assert_eq!(plan.early_prefix(), 0);
        std::thread::scope(|s| {
            let loader = s.spawn(|| pool.try_take_ahead(0).err());
            let planner = s.spawn(|| plan.settle().is_none());
            pool.fail_external("fixture build script failed");
            assert!(loader.join().unwrap().unwrap().contains("fixture build script failed"));
            assert!(planner.join().unwrap(), "no plan can publish from partial cfgs");
        });
        for w in workers { w.join().unwrap(); }
    }

    #[test]
    fn preload_lazy_parse_job_does_not_force_part_eagerly() {
        let session = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&session, &[]);
        let root = std::env::temp_dir().join(format!("relax-lazy-worker-{}.rs", std::process::id()));
        std::fs::write(&root, "#![no_std]").unwrap();
        let path = "lazy_worker.rs";
        let src = b"pub fn f(x: u32) -> u32 { let c = |y: u32| y + x; c(1) }";
        let mut toks = Vec::new();
        crate::lexer::lex(src, 2021, &mut toks).map_err(|e| e.msg).unwrap();
        let ctx = Arc::new(CrateCtx {
            context: crate::source_context::Context::new(path, Default::default(), &session),
            name: "test".into(), edition: 2021, cfg: cfg.clone(), env: None, table: Arc::default(), world: (false, false), ahead: false,
        });
        let collect = |deferred: bool| {
            let job = Job { krate: 0, path: path.into(), mod_path: "test".into(), src: src.to_vec(),
                hash: crate::crate_image::file_hash(path, src), toks: toks.clone(), lazy_meta: Vec::new(), ctx: ctx.clone() };
            let (_, result) = parse_job(true, job, true, None, &LoadNames::default());
            let (pf, _) = result.file.parsed.unwrap();
            assert!(pf.lazy.is_some() && pf.part.get().is_none());
            let plans = result.pre_defs.unwrap();
            // (the lazy fn's plan covers its signature alone: its body's definitions are body-local)
            assert_eq!(plans.planned_children(0), Some(0));
            assert!(pf.part.get().is_none());
            if !deferred { assert!(pf.part(&cfg).is_some()); }
            let mut prog = crate::program::Program::new(&session);
            let k = prog.load_crate("test", root.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
            let module = prog.crates[k as usize].root_mod;
            let file = prog.files.len() as u32;
            let plans = if deferred { plans } else { Arc::new(crate::def_collector::scan_file_defs(&pf, &cfg, result.file.prep.as_ref().unwrap())) };
            prog.file_pre_defs.insert(file, crate::def_collector::PreFile::new(plans, Vec::new()));
            prog.add_generated_file(path, pf, k, module).unwrap();
            if deferred { assert!(prog.files[file as usize].part.get().is_none(), "collecting the file's definitions parses no lazy body"); }
            prog.defs.iter().map(|d| (d.kind, prog.syms.str(d.name).to_string(), d.parent, d.file, d.item, d.sub, d.is_pub, d.krate, d.scope)).collect::<Vec<_>>()
        };
        assert_eq!(collect(true), collect(false));
        std::fs::remove_file(root).unwrap();
    }

    #[test]
    fn import_edit_fast_path_skips_body_only_and_falls_back_on_use_or_brace_break() {
        use ImportFastPath::{Skip, Fallback};
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let path = "import_edit.rs";
        let ctx = crate::source_context::Context::new(path, Default::default(), &sess);
        let snapshot = |old: &[u8], lazy| {
            let bctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let macros = Arc::new(MacroTable::default());
            let (pf, _) = crate::parser::parse_owned_ctx(&sess, old.to_vec(), None, 2021,
                Some(crate::macros::MacroScope::new(macros.clone())), "test", Some(bctx), lazy).unwrap();
            crate::program::ParseSnapshot { old: 0, path: path.into(), edition: 2021, kname: "test".into(),
                mod_path: "test".into(), dir: ".".into(), root: path.into(), together: vec![], cfg: cfg.clone(),
                macros, reuse: Default::default(), previous: Some(Arc::new(pf)), context: ctx.clone(), line_origins: Default::default() }
        };
        for lazy in [true, false] {
            let old = b"fn f(){ let _ = 1; }";
            let s = snapshot(old, lazy);
            let pf = s.previous.as_ref().unwrap();
            assert_eq!(pf.lazy.is_some(), lazy);
            for (src, decision) in [
                ("fn f(){ let _ = 22; }", Skip), ("fn f(){ use foo::Bar; }", Fallback),
                ("fn f(){ mod sub; }", Fallback), ("fn f(){ let _ = \"; }", Fallback),
                ("fn f(){ { let _ = 1; }", Fallback), ("fn f(){ let _ = 1; } }", Fallback),
                ("fn f(){ vec![1]; }", Fallback), ("fn f(){ custom!(); }", Fallback),
            ] {
                assert_eq!(import_edit_fast_path(pf, old, src.as_bytes()), decision, "{src}");
                let edit = import_edit(&s, src.as_bytes());
                if src.contains("use foo") {
                    assert!(edit.unwrap().now.uses.iter().any(|u| u.path == ["foo", "Bar"]));
                } else if src.contains("mod sub") {
                    assert!(edit.unwrap().now.mod_items.iter().any(|(m, _)| m == "test::sub"));
                } else { assert!(edit.is_none(), "{src}"); }
            }
            assert!(pf.part.get().is_none(), "import comparison populated old bodies");
        }
        let old = b"fn f(){ use foo::Bar; }";
        let s = snapshot(old, false);
        let new = b"fn f(){ let _ = 1; }";
        assert_eq!(import_edit_fast_path(s.previous.as_ref().unwrap(), old, new), Fallback);
        let edit = import_edit(&s, new).unwrap();
        assert!(edit.was.uses.iter().any(|u| u.path == ["foo", "Bar"]) && edit.now.uses.is_empty());
        // A stray close moves the following import out of its inline module.
        let old = b"mod m { fn f(){ let _ = 1; } use foo::Bar; }";
        let s = snapshot(old, false);
        for src in ["mod m { fn f(){ } let _ = 1; } use foo::Bar; }",
                    "mod m { fn f(){ { let _ = 1; } use foo::Bar; }"] {
            assert_eq!(import_edit_fast_path(s.previous.as_ref().unwrap(), old, src.as_bytes()), Fallback);
        }
        let edit = import_edit(&s, b"mod m { fn f(){ } let _ = 1; } use foo::Bar; }").unwrap();
        assert_eq!(edit.was.uses[0].module, "test::m");
        assert_eq!(edit.now.uses[0].module, "test");
    }

    #[test]
    fn parse_job_captures_derive_failures_without_touching_global_table() {
        let path = crate::macro_reg::FailurePath("derive_parse_job.rs");
        let name = "__Slice2ParseJobDerive";
        let src = b"#[derive(__Slice2ParseJobDerive)] pub struct S { x: u32 }";
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let _guard = crate::builtins::seed_pre_derive_failure(path.0, cfg.holds("test"), 0, src.len() as u32, name, "worker");
        let mut toks = Vec::new();
        crate::lexer::lex(src, 2021, &mut toks).map_err(|e| e.msg).unwrap();
        let ctx = Arc::new(CrateCtx {
            context: crate::source_context::Context::new(path.0, Default::default(), &sess),
            name: "test".into(), edition: 2021, cfg, env: None, table: Arc::default(), world: (false, false), ahead: false,
        });
        let job = Job { krate: 0, path: path.0.into(), mod_path: "test".into(), src: src.to_vec(),
            hash: crate::crate_image::file_hash(path.0, src), toks, lazy_meta: Vec::new(), ctx };
        let (_, preparsed) = parse_job(false, job, false, None, &LoadNames::default());
        assert!(preparsed.file.parsed.is_some(), "worker discarded the fixture's parse");
        assert!(!crate::builtins::has_pre_derive_entries(path.0), "worker missed the seeded entry");
        assert!(path.messages().is_empty(), "speculative worker published a failure");
        assert_eq!(preparsed.file.derive_failures, [crate::macro_reg::DeriveFailure {
            path: path.0.into(), item_lo: 0, line: 1, col: 1, name: name.into(), msg: "worker".into(),
        }]);
        drop(preparsed);
        assert!(path.messages().is_empty(), "discarding the worker result published its failure");
    }

    /// A file-level inline module's `#[path]` is relative to its file: in a non-mod.rs file the
    /// scan finds the module's children there, and their imports (relax PR 182).
    #[test]
    fn inline_path_scans_imports_relative_to_the_containing_file() {
        let dir = std::env::temp_dir().join(format!("relax-inline-path-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(dir.join("custom")).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let _cleanup = Cleanup(dir.clone());
        let file = dir.join("module.rs").to_string_lossy().into_owned();
        let child = dir.join("custom/leaf.rs").to_string_lossy().into_owned();
        let source = b"#[path=\"custom\"] mod inside { mod leaf; }";
        let imported = b"use dep::answer;";
        std::fs::write(&file, source).unwrap();
        std::fs::write(&child, imported).unwrap();
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let context = crate::source_context::Context::new(&file, Default::default(), &sess);
        let module_dir = dir.join("module").to_string_lossy().into_owned();
        let scan = scan_text_mode(&file, &module_dir, "app::module", "app", 2021, &cfg, source.to_vec().into(), &context, false).unwrap();
        let expected = (child, dir.join("custom/leaf").to_string_lossy().into_owned(), "app::module::inside::leaf".to_string());
        assert_eq!(scan.children, vec![expected.clone()], "the child is found beside the file");
        let (path, dir, module) = expected;
        let child = scan_text_mode(&path, &dir, &module, "app", 2021, &cfg, imported.to_vec().into(), &context, false).unwrap();
        assert!(child.uses.iter().any(|u| u.module == module && u.bind.as_deref() == Some("answer")), "its import is scanned");
    }

    #[test]
    fn configured_inner_attributes_do_not_absorb_the_next_items_cfg() {
        let session = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&session, &[]);
        for source in [
            "#![forbid(unsafe_code)] #[cfg(feature = \"tweaker\")] use super::ShaderField; pub struct ShaderInfo; mod needed;",
            "mod generated { #![allow(dead_code)] #[cfg_attr(not(test), cfg(any()))] use absent::Field; pub struct ShaderInfo; mod needed; }",
        ] {
            let mut toks = Vec::new();
            assert!(crate::lexer::lex(source.as_bytes(), 2021, &mut toks).is_ok());
            let active = configured_tokens(source.as_bytes(), &toks, &cfg);
            let index = crate::rs_outline::expanded_index(source.as_bytes(), &active).unwrap();
            let scope = index.modules.iter().find_map(|module| module.inline.as_deref()).unwrap_or(&index);
            assert!(scope.items.iter().any(|item| item.name == "ShaderInfo"), "{source}: {index:?}");
            assert!(scope.modules.iter().any(|module| module.name == "needed"), "{source}: {index:?}");
            assert!(scope.uses.is_empty(), "disabled import survived: {:?}", scope.uses);
        }
    }

    /// Feed the same source to rustc and the real prescan/outline pipeline. rustc only
    /// compiles fixture libraries; none of their code is launched.
    fn scan_macro_test_crate(table: &mut MacroTable, cfg: &CfgSet, name: &str, path: &str, source: &str, deps: &[&str]) {
        let context = crate::source_context::Context::new(path, Default::default(), &cfg.session);
        let scan = scan_text_mode(path, ".", name, name, 2021, cfg, source.as_bytes().to_vec().into(), &context, true).unwrap();
        let mut mods = crate::macros::CrateMods { root: name.into(), src: path.into(), ..Default::default() };
        mods.externs.extend(deps.iter().map(|dep| (dep.to_string(), dep.to_string())));
        mods.mods.extend(scan.mods);
        mods.items.extend(scan.mod_items);
        mods.inner_macro_use.extend(scan.inner_macro_use);
        for u in scan.uses { mods.add_use(u); }
        for def in scan.defs { table.define(def); }
        table.add_crate(name.into(), Arc::new(mods));
    }

    #[test]
    fn cross_crate_macro_glob_visibility_matches_rustc() {
        let dir = std::env::temp_dir().join(format!("relax-glob-vis-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let _cleanup = Cleanup(dir.clone());
        let dep = r#"
            #[macro_export] macro_rules! m { () => {} }
            pub mod via_pub { pub use crate::*; }
            pub mod via_priv_helper { pub use self::hidden::*; mod hidden { pub use crate::m; } }
            pub mod via_crate { pub(crate) use crate::*; pub fn keep() { m!(); } }
            pub mod via_priv { use crate::*; pub fn keep() { m!(); } }
            pub mod via_pub_over_crate { pub use super::via_crate::*; }
            pub mod via_crate_mod { pub(crate) mod inner { pub use crate::m; } pub fn keep() { inner::m!(); } }
        "#;
        let cfg = CfgSet::host(&Arc::new(crate::Session::default()), &[]);
        let dep_path = dir.join("dep.rs");
        std::fs::write(&dep_path, dep).unwrap();
        let output = std::process::Command::new("rustc").args(["--edition=2021", "--crate-type=rlib"])
            .arg(&dep_path).arg("--out-dir").arg(&dir).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let mut base = MacroTable::default();
        scan_macro_test_crate(&mut base, &cfg, "dep", dep_path.to_str().unwrap(), dep, &[]);
        base.seal_crate("dep");

        let app = dir.join("app.rs");
        for (module, inner, legal) in [("via_pub", false, true), ("via_priv_helper", false, true),
            ("via_crate", false, false), ("via_priv", false, false), ("via_pub_over_crate", false, false),
            ("via_crate_mod", true, false)] {
            let leaf = if inner { "inner::m" } else { "m" };
            let source = format!("use dep::{module}::*; pub fn call() {{ {leaf}!(); dep::{module}::{leaf}!(); }}");
            std::fs::write(&app, &source).unwrap();
            let output = std::process::Command::new("rustc").args(["--edition=2021", "--crate-type=rlib", "--emit=metadata"])
                .arg(&app).arg("--out-dir").arg(&dir).arg("--extern").arg(format!("dep={}", dir.join("libdep.rlib").display()))
                .output().unwrap();
            let errors = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), legal, "{module}: {errors}");
            if !legal {
                assert!(errors.contains(if inner { "E0433" } else { "cannot find macro `m`" }), "{module}: {errors}");
            }
            let mut table = base.clone();
            scan_macro_test_crate(&mut table, &cfg, "app", app.to_str().unwrap(), &source, &["dep"]);
            let table = Arc::new(table);
            let scope = crate::macros::MacroScope::new(table.clone());
            let local: Vec<String> = if inner { vec!["inner".into()] } else { vec![] };
            let mut qualified = vec!["dep".into(), module.into()];
            qualified.extend(local.iter().cloned());
            for path in [&local, &qualified] {
                assert_eq!(table.lookup("m", "app", path, "app").is_some(), legal, "{module} {path:?}: scope table");
                assert_eq!(scope.lookup("m", "app", path, "app").is_some(), legal, "{module} {path:?}: import fallback");
                // import_binds reports explicit imports; a macro_export in the root is a definition.
                if !legal || module == "via_priv_helper" {
                    assert_eq!(scope.import_binds("app", "app", path, "m"), legal, "{module} {path:?}: alias scope");
                }
            }
        }
    }

    fn check_glob_cycle(sources: &[(&str, &[&str], &str)], modules: &[&str]) {
        let dir = std::env::temp_dir().join(format!("relax-glob-cycle-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let absent = dir.join("absent.rs");
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let mut table = MacroTable::default();
        for &(name, deps, source) in sources {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, source).unwrap();
            let mut rustc = std::process::Command::new("rustc");
            rustc.args(["--edition=2021", "--crate-type=rlib", "-O", "--crate-name", name])
                .arg(&path).arg("--out-dir").arg(&dir).arg("-L").arg(format!("dependency={}", dir.display()));
            for dep in deps { rustc.arg("--extern").arg(format!("{dep}={}/lib{dep}.rlib", dir.display())); }
            let output = rustc.output().expect("rustc is required for the macro-resolution oracle");
            assert!(output.status.success(), "rustc {name}: {}", String::from_utf8_lossy(&output.stderr));

            let path = path.to_string_lossy().into_owned();
            scan_macro_test_crate(&mut table, &cfg, name, &path, source, deps);
            let mut toks = Vec::new();
            assert!(crate::lexer::lex(source.as_bytes(), 2021, &mut toks).is_ok());
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new(name, &path, name, &cfg));
            let before = Arc::new(table.clone());
            let surface = crate::parser::rs_expand::expand(source.as_bytes(), toks, 2021, ctx, before.clone());
            assert!(surface.unknown.is_empty(), "{name}: {:?}", surface.unknown);
            assert!(surface.used.replays(&before, name, &path));
            table.add_exp_uses(name, surface.used.uses.clone());
            if name == "app" {
                let pending = Arc::new(table.clone());
                let scope = crate::macros::MacroScope::new(pending.clone());
                for module in modules {
                    let path: Vec<String> = module.split("::").map(str::to_string).collect();
                    let found = scope.lookup("selected", name, &path, name).expect("reachable through the cycle");
                    assert_eq!(found.krate, "defs");
                    for missing in ["unreachable", "missing"] {
                        assert!(scope.lookup(missing, name, &path, name).is_none(), "{module}::{missing}");
                        // rustc must reject both a real macro with no import route and a name
                        // with no definition. Compile-only: successful calls above are in source.
                        std::fs::write(&absent, format!("{source}\n{module}::{missing}!(Absent);\n")).unwrap();
                        let mut rustc = std::process::Command::new("rustc");
                        rustc.args(["--edition=2021", "--crate-type=rlib", "--emit=metadata", "-O", "--crate-name", "app"])
                            .arg(&absent).arg("--out-dir").arg(&dir).arg("-L").arg(format!("dependency={}", dir.display()));
                        for dep in deps { rustc.arg("--extern").arg(format!("{dep}={}/lib{dep}.rlib", dir.display())); }
                        let output = rustc.output().unwrap();
                        assert!(!output.status.success());
                        let errors = String::from_utf8_lossy(&output.stderr);
                        assert!(errors.contains("E0433") && errors.contains(missing), "{errors}");
                    }
                }
                let used = scope.finish();
                assert!(used.replays(&pending, name, &path));
                table.seal_crate(name);
                assert!(used.replays(&Arc::new(table.clone()), name, &path));
                // Once generated parents are published, the prescan's scope fixpoint gives
                // the same answer without the per-parse import resolver.
                for module in modules {
                    let path: Vec<String> = module.split("::").map(str::to_string).collect();
                    assert_eq!(table.lookup("selected", name, &path, name).unwrap().krate, "defs");
                    for missing in ["unreachable", "missing"] { assert!(table.lookup(missing, name, &path, name).is_none()); }
                }
            } else {
                table.seal_crate(name);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    const CYCLE_DEFS: &str = r#"
        #[macro_export]
        macro_rules! selected { ($name:ident) => { pub struct $name; }; }
        #[macro_export]
        macro_rules! unreachable { ($name:ident) => { pub struct $name; }; }
    "#;

    #[test]
    fn outline_mutual_glob_cycle_matches_rustc_before_and_after_publication() {
        check_glob_cycle(&[
            ("defs", &[], CYCLE_DEFS),
            ("app", &["defs"], r#"
                macro_rules! modules { () => {
                    pub mod generated {
                        pub mod a { pub use super::b::*; }
                        pub mod b { pub use super::a::*; pub use defs::selected; pub use defs as runtime; }
                    }
                }; }
                modules!();
                crate::generated::a::selected!(A);
                crate::generated::b::selected!(B);
                crate::generated::a::runtime::selected!(C);
            "#),
        ], &["crate::generated::a", "crate::generated::b"]);
    }

    #[test]
    fn outline_cross_crate_facade_glob_cycle_matches_rustc() {
        check_glob_cycle(&[
            ("defs", &[], CYCLE_DEFS),
            ("draw", &["defs"], r#"
                macro_rules! modules { () => {
                    pub mod rr { pub use super::bridge::*; }
                    pub mod bridge { pub use super::rr::*; pub use defs::selected; }
                }; }
                modules!();
                crate::rr::selected!(Draw);
            "#),
            ("facade", &["draw"], r#"
                pub use lib_rr::*;
                mod lib_rr { pub use super::*; pub use draw::rr; }
            "#),
            ("app", &["facade"], r#"
                macro_rules! modules { () => {
                    pub mod rr { pub use super::lib_rr::*; pub use facade::rr::*; }
                    mod lib_rr { pub use super::rr::*; }
                }; }
                modules!();
                crate::rr::selected!(App);
                facade::rr::selected!(External);
            "#),
        ], &["crate::rr", "crate::lib_rr", "facade::rr"]);
    }

    #[test]
    fn outline_resolves_exported_macros_through_module_and_glob_reexports() {
        let sess = Arc::new(crate::Session::default());
        let mut cfg = CfgSet::host(&sess, &[]);
        cfg.set.push("relax".into());
        let mut table = MacroTable::default();
        for (name, deps, source) in [
            ("draw", vec![], r#"
                extern crate self as draw;
                pub mod rr {
                    #[cfg(relax)]
                    #[macro_export]
                    macro_rules! enabled { ($($body:tt)*) => { $($body)* }; }
                    #[cfg(not(relax))]
                    #[macro_export]
                    macro_rules! enabled { ($($body:tt)*) => {}; }
                    #[macro_export]
                    macro_rules! disabled { ($($body:tt)*) => {}; }
                    pub use crate::{enabled, disabled};
                }
            "#),
            ("widgets_core", vec!["draw"], "pub extern crate draw; pub use draw::*; pub mod rr { pub use draw::rr::*; }"),
            ("widgets", vec!["widgets_core"], "pub use widgets_core::*; pub use widgets_core::{rr, rr as runtime};"),
            ("app", vec!["widgets", "draw"], "pub use widgets::*; mod ui {}"),
        ] {
            let path = format!("{name}.rs");
            let context = crate::source_context::Context::new(&path, Default::default(), &sess);
            let scan = scan_text_mode(&path, ".", name, name, 2021, &cfg, source.as_bytes().to_vec().into(), &context, true).unwrap();
            let mut mods = crate::macros::CrateMods { root: name.into(), src: path, ..Default::default() };
            mods.externs.extend(deps.into_iter().map(|dep| (dep.into(), dep.into())));
            mods.mods.extend(scan.mods);
            mods.items.extend(scan.mod_items);
            mods.inner_macro_use.extend(scan.inner_macro_use);
            for u in scan.uses {
                if let Some(bind) = &u.bind {
                    if u.path.last() != Some(bind) { mods.renames.insert(bind.clone()); }
                }
                Arc::make_mut(&mut mods.uses).entry(u.module.clone()).or_default().push(u);
            }
            for def in scan.defs { table.define(def); }
            table.add_crate(name.into(), Arc::new(mods));
            table.seal_crate(name);
        }
        let source = br#"
            macro_rules! bridge { () => { pub mod generated { pub use draw::rr::*; } }; }
            bridge!();
            crate::rr::enabled! { pub struct Selected; }
            crate::runtime::enabled! { pub struct Aliased; }
            draw::rr::enabled! { pub struct Direct; }
            crate::rr::disabled! { unknown!(); }
            self::generated::enabled! { pub struct Generated; }
            crate::ui::generated::enabled! { pub struct Absolute; }
        "#;
        let mut toks = Vec::new();
        assert!(crate::lexer::lex(source, 2021, &mut toks).is_ok());
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("app", "ui.rs", "app::ui", &cfg));
        let table = Arc::new(table);
        let surface = crate::parser::rs_expand::expand(source, toks, 2021, ctx, table.clone());
        assert!(surface.unknown.is_empty(), "{:?}", surface.unknown);
        let index = crate::rs_outline::expanded_index(&surface.text(source), &surface.toks).unwrap();
        let names = index.items.iter().map(|item| item.name.as_str()).collect::<Vec<_>>();
        assert_eq!(names, ["bridge", "generated", "Selected", "Aliased", "Direct", "Generated", "Absolute"]);
        assert!(surface.used.replays(&table, "app", "ui.rs"));
        let mut published = (*table).clone();
        published.add_exp_uses("app", surface.used.uses);
        published.seal_crate("app");
        assert!(published.lookup("enabled", "app", &["crate".into(), "ui".into(), "generated".into()], "app").is_some());
    }



    #[test]
    fn cold_preparse_stays_within_load_window_and_drains() {
        let mut session = crate::Session::default();
        session.options.source_eager = true;
        let sess = &std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-cold-pool-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("leaf.rs"), "pub fn leaf() {}").unwrap();
        let crates: Vec<_> = (0..5).map(|i| {
            let root = dir.join(format!("c{}.rs", i)).to_string_lossy().into_owned();
            std::fs::write(&root, "pub mod leaf; pub fn f() -> u32 { 1 }").unwrap();
            PreCrate { is_bin: false, harness: false,  name: format!("c{}", i), root, edition: 2021, cfg: CfgSet::host(sess, &[]), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] }
        }).collect();
        let (pool, workers) = start(sess, crates, &MacroTable::default(), None, true, Default::default());
        let outline = &pool.outline_plan().contexts()[0];
        let eager = pool.context(0);
        assert!(Arc::ptr_eq(outline.read_snapshot(), eager.read_snapshot()));
        assert!(Arc::ptr_eq(outline.sources(), eager.sources()));
        outline.set_demand_identity(42);
        assert_eq!(outline.fingerprint(), 42);
        assert_eq!(eager.fingerprint(), 0);
        for ci in 0..5 {
            let a = pool.take_ahead(ci);
            assert!(pool.st.lock().unwrap().published <= ci as usize + 2);
            assert_eq!(a.files.len(), 2);
            if pool.parse {
                let st = pool.st.lock().unwrap();
                let files = &st.jobs[ci as usize].files;
                assert_eq!(files.len(), 2);
                assert!(files[0].src.len() > files[1].src.len());
                let table = files[0].ctx.table.clone();
                let leaf = files[1].path.clone();
                drop(st);
                // Cancellation is local to this crate even for the same path.
                if ci == 0 { pool.cancel(ci, &[leaf]); }
                pool.start_parsing(ci, table);
            }
            for path in a.files {
                // With a single parse job configured, the load would use a.prelexed instead.
                if pool.parse { assert_eq!(pool.wait(sess, ci, &path).is_some(), ci != 0 || !path.ends_with("leaf.rs")); }
            }
        }
        for w in workers { w.join().unwrap(); }
        assert!(pool.st.lock().unwrap().done.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn streaming_preload_defers_hosted_macro_scans_and_early_parse_until_macro_closure_done() {
        struct HostedBangGuard(&'static str);
        impl Drop for HostedBangGuard {
            fn drop(&mut self) {
                crate::macro_reg::REG.with(|r| {
                    if let Some(reg) = r.borrow_mut().as_mut() {
                        reg.macros.retain(|(n, _)| n != self.0);
                    }
                });
            }
        }
        const HOSTED_BANG: &str = "__relax_test_hosted_bang";
        crate::macro_reg::REG.with(|r| {
            let mut slot = r.borrow_mut();
            let reg = slot.get_or_insert_with(Default::default);
            let unit = reg.units.len();
            reg.units.push(crate::macro_reg::UnitInfo {
                name: "hosted_macro_crate".into(),
                src_path: String::new(),
                edition: 2021,
                features: vec![],
                deps: vec![],
                proc_macro: true,
                harness: false,
                registry: false,
                cfgs: vec![],
                env: vec![],
            });
            reg.macros.push((
                HOSTED_BANG.into(),
                crate::macro_reg::Entry {
                    unit,
                    fname: HOSTED_BANG.into(),
                    kind: crate::macro_reg::Kind::Bang,
                },
            ));
        });
        let _guard = HostedBangGuard(HOSTED_BANG);

        let sess = &std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-stream-macro-defer-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let dep_root = dir.join("dep.rs").to_string_lossy().into_owned();
        let app_root = dir.join("app.rs").to_string_lossy().into_owned();
        std::fs::write(&dep_root, "pub fn base() -> u32 { 1 }\n").unwrap();
        // A hosted bang macro at item position must defer prescanning before the macro world's
        // closure is ready instead of entering the proc-macro host.
        std::fs::write(&app_root, format!("{HOSTED_BANG}! {{ pub fn generated() -> u32 {{ dep::base() }} }}\n")).unwrap();
        let cfg = CfgSet::host(sess, &[]);
        // Direct scan_tokens check: DeferMacros when defer_hosted_macros is true.
        let ctx = crate::source_context::Context::new(&app_root, Default::default(), sess);
        let src = std::fs::read(&app_root).unwrap();
        let mut toks = Vec::new();
        assert!(crate::lexer::lex(&src, 2021, &mut toks).is_ok());
        assert!(matches!(
            scan_tokens(&app_root, dir.to_str().unwrap(), "app", "app", 2021, &cfg, src.len(), src.into(), toks, &ctx, ScanSurface::Macros, true),
            ScanOutcome::DeferMacros
        ));

        let crates = vec![
            PreCrate { is_bin: false, harness: false, name: "dep".into(), root: dep_root.clone(), edition: 2021, cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] },
            PreCrate { is_bin: false, harness: false, name: "app".into(), root: app_root.clone(), edition: 2021, cfg: cfg.clone(), deps: vec![("dep".into(), "dep".into())], proc_macro: false, image_deps: vec![0], image_dep_names: vec![("dep".into(), "dep".into())] },
        ];
        let (pool, workers) = start_preload_streaming(sess, crates, Default::default(), &MacroTable::default(), None, false, Default::default(), vec![false, false]);
        // Crate 0 has no hosted macros and scans immediately, while crate 1 defers its hosted scan.
        let dep_ahead = pool.take_ahead(0);
        assert_eq!(dep_ahead.files, vec![dep_root.clone()]);
        // Loading crate 0 while macro_pending is still true must not early-start parsing crate 1.
        pool.crate_loaded(0, Arc::new(MacroTable::default()));
        {
            let st = pool.st.lock().unwrap();
            assert!(st.macro_pending);
            assert!(st.deferred_table.is_some());
            assert!(!st.jobs[1].ready);
        }
        // Releasing the macro closure re-enqueues the deferred scan and allows crate 1 to publish.
        pool.macro_closure_done(Ok(()));
        let app_ahead = pool.take_ahead(1);
        assert_eq!(app_ahead.files, vec![app_root.clone()]);
        pool.crate_loaded(1, Arc::new(MacroTable::default()));
        for path in app_ahead.files {
            if pool.parse { let _ = pool.wait(sess, 1, &path); }
        }
        pool.stop();
        for w in workers { w.join().unwrap(); }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod lowered_scope_tests {
    use super::*;

    /// Splash's `use` in a macro's tokens has no `;`: the scan must not skip the braces around it,
    /// or the next inline module nests in the one before and its imports go missing.
    #[test]
    fn a_use_in_a_macros_tokens_leaves_the_module_nesting_alone() {
        let source = "mod a { fn f() { m!(vm, {use mod.widgets.* Thing{}}); } }\nmod b { use super::*; use std::{fmt as f, io::*}; }\n";
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let context = crate::source_context::Context::new("t.rs", Default::default(), &sess);
        let scan = scan_text_mode("t.rs", ".", "t", "t", 2021, &cfg, source.as_bytes().to_vec().into(), &context, false).unwrap();
        assert!(scan.mods.iter().any(|m| m == "t::b"), "{:?}", scan.mods);
        assert_eq!(scan.uses.iter().filter(|u| u.module == "t::b").count(), 3);
    }

    #[test]
    fn cfg_macro_imports_use_configured_attributes() {
        let sess = Arc::new(crate::Session::default());
        let source = br#"
            #[cfg_attr(feature = "selected", macro_use)]
            extern crate enabled;
            #[cfg(not(feature = "selected"))]
            #[macro_use]
            extern crate disabled;
            #[cfg(any())]
            #[macro_use]
            extern crate absent;
            #[cfg_attr(any(), macro_use)]
            extern crate ordinary;
        "#;
        let path = "cfg_macro_imports.rs";
        let context = crate::source_context::Context::new(path, Default::default(), &sess);
        for (features, expected) in [(vec![], "disabled"), (vec!["selected".to_string()], "enabled")] {
            let cfg = CfgSet::host(&sess, &features);
            let scan = scan_text(path, ".", "fixture", "fixture", 2021, &cfg, source.to_vec().into(), &context).unwrap();
            assert_eq!(scan.macro_use, [expected]);
        }
    }

    #[test]
    fn inner_macro_use_is_configured_and_owned_by_the_module_body() {
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let path = "defs.rs";
        let context = crate::source_context::Context::new(path, Default::default(), &sess);
        let source = br#"
            #![cfg_attr(all(), macro_use)]
            mod enabled { #![cfg_attr(all(), macro_use)] }
            mod disabled { #![cfg_attr(any(), macro_use)] }
            mod removed { #![cfg(any())] #![macro_use] }
        "#;
        for declarations_only in [false, true] {
            let scan = scan_text_mode(path, ".", "c::defs", "c", 2021, &cfg, source.to_vec().into(), &context, declarations_only).unwrap();
            assert_eq!(scan.inner_macro_use, ["c::defs", "c::defs::enabled"]);
            assert!(scan.mod_items.iter().all(|(_, item)| !item.macro_use), "inner attributes do not rewrite parent declarations");
        }
        let before = file_imports(path, ".", "c::defs", "c", 2021, &cfg, source, &context).unwrap();
        let changed = String::from_utf8(source.to_vec()).unwrap().replacen("cfg_attr(all(), macro_use)", "cfg_attr(any(), macro_use)", 1);
        let after = file_imports(path, ".", "c::defs", "c", 2021, &cfg, changed.as_bytes(), &context).unwrap();
        assert!(!before.same_as(&after), "removing a child-owned attribute changes its import snapshot");
        let parent = file_imports("root.rs", ".", "c", "c", 2021, &cfg, b"mod defs;", &context).unwrap();
        assert!(parent.inner_macro_use.is_empty());
        assert!(!parent.mod_items[0].1.macro_use);
    }

    /// How the crates of `Early` load.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Parse {
        /// by the loader alone
        Serial,
        /// by idle workers, before the first has loaded
        Ahead,
        /// by workers, before its own load, in scopes that lack the names of its dependencies
        /// (only the load gives those)
        Unnamed,
    }

    /// Crates of one file tree each, every one depending on those before it.
    struct Early { dir: std::path::PathBuf, crates: Vec<&'static str> }

    impl Early {
        fn new(name: &str, crates: &[(&'static str, &str)]) -> Self {
            let dir = std::env::temp_dir().join(format!("relax-early-{name}-{}-{:?}", std::process::id(), std::thread::current().id()));
            for (krate, src) in crates {
                std::fs::create_dir_all(dir.join(krate)).unwrap();
                std::fs::write(dir.join(krate).join("lib.rs"), src).unwrap();
            }
            Early { dir, crates: crates.iter().map(|c| c.0).collect() }
        }

        /// The definitions or the error of the load, with the derives that failed in it.
        fn load(&self, parse: Parse) -> (Result<Vec<String>, String>, Vec<String>) {
            use crate::program::{DefId, Program};
            let mut session = crate::Session::default();
            session.options.rs_lazy = false;
            let session = Arc::new(session);
            let cfg = CfgSet::host(&session, &[]);
            let roots: Vec<String> = self.crates.iter().map(|c| self.dir.join(c).join("lib.rs").to_string_lossy().into_owned()).collect();
            let mut p = Program::new(&session);
            let drained = |pool: &Pool, crates: std::ops::Range<usize>| {
                let mut st = pool.st.lock().unwrap();
                while pool.parse && (st.published < self.crates.len() || !st.running.is_empty()
                    || st.done.len() < EARLY_HELD && st.jobs[crates.clone()].iter().any(|q| !q.files.is_empty())) {
                    let (next, waited) = pool.cv.wait_timeout(st, std::time::Duration::from_secs(60)).unwrap();
                    assert!(!waited.timed_out(), "no worker parsed ahead of the loader");
                    st = next;
                }
                assert!(st.done.len() <= EARLY_HELD + jobs(), "{} parses wait for the loader", st.done.len());
            };
            if parse != Parse::Serial {
                p.preload(self.crates.iter().enumerate().map(|(i, name)| PreCrate {
                    name: name.to_string(), root: roots[i].clone(), edition: 2021, cfg: cfg.clone(),
                    deps: self.crates[..i].iter().filter(|_| parse == Parse::Ahead).map(|d| (d.to_string(), d.to_string())).collect(),
                    proc_macro: false, is_bin: false, harness: false,
                    image_deps: (0..i).collect(), image_dep_names: Vec::new(),
                }).collect());
                drained(p.preload_pool(), 0..if parse == Parse::Ahead { self.crates.len() } else { 0 });
            }
            let loaded = self.crates.iter().enumerate().try_for_each(|(i, name)| {
                if parse == Parse::Unnamed && p.preload_pool().parse {
                    p.preload_pool().resolve_scope(i as u32, p.macros.clone(), world_state());
                    drained(p.preload_pool(), i..i + 1);
                }
                let deps = self.crates[..i].iter().enumerate().map(|(k, d)| (p.syms.intern(d), k as u32)).collect();
                p.load_crate(name, &roots[i], 2021, cfg.clone(), deps).map(drop)
            });
            let loaded = loaded.and_then(|()| {
                p.resolve_imports();
                if !p.errors.is_empty() { return Err(p.errors.join("\n")); }
                Ok((0..p.defs.len() as u32).map(|d| match p.def_node(DefId(d)) {
                    Some(node) => format!("{} {node:?}", p.def_path(DefId(d))),
                    None => p.def_path(DefId(d)),
                }).collect())
            });
            let own = self.dir.to_string_lossy();
            let failures = crate::macro_reg::derive_failures().into_iter().filter(|f| f.contains(&*own)).collect();
            crate::macro_reg::clear_derive_failures(&roots);
            (loaded, failures)
        }
    }

    impl Drop for Early {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    /// Idle workers parse the files of a crate before its dependency has loaded, when nothing has
    /// yet expanded the macro that defines the macro they call. The program is the same as without them.
    #[test]
    fn files_parsed_before_their_dependencies_load_the_same_program() {
        let files = 24;
        let early = Early::new("files", &[("maker", r#"
            macro_rules! define { ($($name:ident $made:ident)*) => { $(#[macro_export] macro_rules! $name { () => { pub struct $made; }; })* } }
            define! { first First second Second }
        "#), ("user", &(0..files).map(|i| format!("pub mod m{i};\n")).collect::<String>())]);
        for i in 0..files {
            std::fs::write(early.dir.join(format!("user/m{i}.rs")), format!("maker::{}! {{}} pub fn f{i}() -> u32 {{ {i} }}", if i % 2 == 0 { "first" } else { "second" })).unwrap();
        }
        let plain = early.load(Parse::Serial);
        let defs = plain.0.as_ref().unwrap();
        assert!(defs.iter().any(|d| d == "user::m0::First") && defs.iter().any(|d| d == "user::m1::Second"), "{defs:?}");
        assert_eq!(early.load(Parse::Ahead), plain);
    }

    /// The same for the proc macros a file names through an alias of a crate, and through imports
    /// that only an expansion in a dependency writes: none is left unexpanded. (This front runs no
    /// proc macro, so each one that is reached fails, by name.)
    #[test]
    fn proc_macros_named_before_their_dependencies_load_are_expanded() {
        let unit = |name: &str, src_path: String, proc_macro, deps: &[usize]| crate::crates::CrateUnit {
            name: name.into(), src_path, edition: 2021, features: Vec::new(), deps: deps.iter().map(|&d| (d, String::new())).collect(), host: None,
            proc_macro, bin: false, harness: false, build_script: false, version: String::new(), registry: false, host_only: false,
        };
        let source = Early::new("macros", &[("early_attrs", "#[proc_macro_attribute] pub fn early_decorate(_: TokenStream, item: TokenStream) -> TokenStream { item }\n\
            #[proc_macro_derive(EarlyMade)] pub fn early_made(_: TokenStream) -> TokenStream { TokenStream::new() }")]);
        let at = source.dir.join("early_attrs/lib.rs").to_string_lossy().into_owned();
        crate::macro_reg::register_and_strip(&Arc::new(crate::Session::default()),
            &mut [unit("early_attrs", at, true, &[]), unit("early_facade", String::new(), false, &[0]), unit("early_user", String::new(), false, &[1])], "", true).unwrap();
        let facade = "macro_rules! uses { () => { pub use early_attrs::early_decorate as early_mark; pub use early_attrs::early_decorate; \
            pub use early_attrs::EarlyMade; pub mod all { pub use early_attrs::*; } } } uses! {}";
        for (at, user) in [
            "use ::early_attrs as alias; #[alias::early_decorate] pub struct S;",
            "use ::early_attrs as alias; #[derive(alias::EarlyMade)] pub struct S;",
            "#[early_facade::early_mark] pub struct S;",
            "#[early_facade::early_decorate] pub struct S;",
            "#[early_facade::all::early_decorate] pub struct S;",
            "use early_facade::early_mark; #[early_mark] pub struct S;",
            "use early_facade::*; #[early_mark] pub struct S;",
            "#[derive(early_facade::EarlyMade)] pub struct S;",
            "#[derive(early_facade::all::EarlyMade)] pub struct S;",
        ].into_iter().enumerate() {
            let early = Early::new(&format!("proc-{at}"), &[("early_attrs", ""), ("early_facade", facade), ("early_user", user)]);
            let plain = early.load(Parse::Serial);
            assert!(plain.0.as_ref().err().into_iter().chain(&plain.1).any(|e| e.contains("proc macro `early_")), "{user}: {plain:?}");
            for parse in [Parse::Ahead, Parse::Unnamed] { assert_eq!(early.load(parse), plain, "{user} {parse:?}"); }
        }
    }

    /// Without a sink, workers stop parsing ahead of the loader at a bound, and the load completes.
    #[test]
    fn parses_ahead_of_the_loader_are_bounded_without_a_sink() {
        let files = EARLY_HELD + 64;
        let early = Early::new("many", &[("first", "pub struct First;"), ("user", &(0..files).map(|i| format!("pub mod m{i};\n")).collect::<String>())]);
        for i in 0..files { std::fs::write(early.dir.join(format!("user/m{i}.rs")), format!("pub struct S{i};")).unwrap(); }
        let plain = early.load(Parse::Serial);
        assert!(plain.0.is_ok(), "{plain:?}");
        assert_eq!(early.load(Parse::Ahead), plain);
    }

    #[test]
    fn extern_deps_compare_by_what_they_bind() {
        let deps = |d: &[(&str, &str)]| d.iter().map(|(n, c)| (n.to_string(), c.to_string())).collect::<Vec<_>>();
        let known = deps(&[("a", "x"), ("b", "y")]);
        assert!(same_extern_deps(&known, &deps(&[("core", "core"), ("alloc", "alloc"), ("std", "std"), ("b", "y"), ("a", "x")])));
        assert!(same_extern_deps(&known, &deps(&[("a", "y"), ("b", "y"), ("a", "x")])), "the later of two crates");
        for other in [&[("a", "y"), ("b", "y")][..], &[("a", "x")], &[("a", "x"), ("b", "y"), ("c", "x")], &[("a", "x"), ("b", "y"), ("a", "y")]] {
            assert!(!same_extern_deps(&known, &deps(other)) && !same_extern_deps(&deps(other), &known), "{other:?}");
        }
    }

    /// A worker's scope of a crate: taken with the loader's macro-world state, adopted by the loader
    /// when its dependency names agree, and never put over the loader's own.
    #[test]
    fn a_workers_scope_keeps_the_loaders_state_and_never_replaces_the_loaders() {
        let source = Early::new("scope", &[("core", ""), ("dep", "#[macro_export] macro_rules! made { () => { pub struct Made; } }"),
            ("user", "pub mod a; pub mod b; dep::made! {}"), ("nameless", "")]);
        for m in ["a", "b"] { std::fs::write(source.dir.join(format!("user/{m}.rs")), "pub struct S;").unwrap(); }
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let named = |names: &[&str]| names.iter().map(|n| (n.to_string(), n.to_string())).collect::<Vec<_>>();
        let crates: Vec<_> = source.crates.iter().enumerate().map(|(i, name)| PreCrate {
            name: name.to_string(), root: source.dir.join(name).join("lib.rs").to_string_lossy().into_owned(), edition: 2021, cfg: cfg.clone(),
            deps: if *name == "user" { named(&["dep"]) } else { Vec::new() },
            proc_macro: false, is_bin: false, harness: false, image_deps: (0..i.min(2)).collect(), image_dep_names: Vec::new(),
        }).collect();
        // the crates published, none loaded (so none parsed: core is not in), and no worker left
        let ready = || {
            let (pool, workers) = start(&sess, crates.clone(), &MacroTable::default(), None, false, Default::default());
            let mut st = pool.st.lock().unwrap();
            while st.published < crates.len() { st = pool.cv.wait_timeout(st, std::time::Duration::from_secs(60)).unwrap().0; }
            drop(st);
            pool.stop();
            for w in workers { w.join().unwrap(); }
            let mut table = MacroTable::default();
            for ci in 0..2 {
                let a = pool.take_ahead(ci);
                publish_macros(&mut table, &a.name, &a.defs, &a.aliases, &a.mods, &a.macro_use, &[], None);
            }
            (pool, Arc::new(table))
        };
        let (pool, table) = ready();
        if !pool.parse { return; }
        pool.crate_loaded(1, table.clone());
        assert!(pool.st.lock().unwrap().unscoped.is_empty(), "core has not loaded");
        struct Builder;
        impl Drop for Builder { fn drop(&mut self) { crate::macro_reg::set_world_builder(false); } }
        {
            let _builder = Builder;
            crate::macro_reg::set_world_builder(true);
            pool.crate_loaded(0, table.clone());
        }
        let (ci, (scope_table, world)) = pool.st.lock().unwrap().unscoped.pop_first().expect("its dependencies are in");
        assert_eq!((ci, world), (2, (false, true)));
        assert!(pool.st.lock().unwrap().unscoped.is_empty(), "the names of a crate's dependencies are not known");
        pool.resolve_scope(ci, scope_table, world);
        let (job, resolved) = {
            let mut st = pool.st.lock().unwrap();
            assert!(st.jobs[2].files.len() == 3 && st.jobs[2].files.iter().all(|j| j.ctx.world == world && j.ctx.ahead));
            let Work::Parse(job) = Pool::take_job(&mut st, 2) else { unreachable!() };
            (job, st.scopes[&2].clone())
        };
        let std = named(&["core", "alloc", "std"]);
        let adopted = pool.take_scope(2, &[&std[..], &named(&["dep"])].concat()).expect("the same dependencies");
        assert!(Arc::ptr_eq(&adopted, &resolved));
        pool.st.lock().unwrap().scopes.insert(2, resolved);
        assert!(pool.take_scope(2, &[("dep".to_string(), "core".to_string())]).is_none(), "another crate under the name");
        // the loader's state is another: what ran with the worker's is dropped, done or running
        let ((krate, path), parsed) = parse_job(false, job, false, None, &pool.names);
        {
            let mut st = pool.st.lock().unwrap();
            st.running.clear();
            st.done.insert((krate, path), Box::new(parsed));
            let Work::Parse(job) = Pool::take_job(&mut st, 2) else { unreachable!() };
            assert!(st.running.contains(&(2, job.path)));
        }
        pool.start_parsing(2, table);
        let st = pool.st.lock().unwrap();
        assert!(st.done.is_empty() && st.cancelled == st.running && st.cancelled.len() == 1);
        drop(st);

        // the worker finishes after the loader took the crate, and after it set its own scope
        for started in [false, true] {
            let (pool, table) = ready();
            let late = pool.scope_ahead(2, table.clone(), world).unwrap();
            pool.take_ahead(2);
            let own = Arc::new((*table).clone());
            if started { pool.start_parsing(2, own.clone()); }
            pool.publish_scope(2, late);
            let st = pool.st.lock().unwrap();
            assert!(st.scopes.is_empty() && st.jobs[2].ready == started && st.jobs[2].files.len() == 3);
            assert!(st.jobs[2].files.iter().all(|j| Arc::ptr_eq(&j.ctx.table, &own) == started && j.ctx.ahead != started && j.ctx.world == (false, false)));
        }
    }

    /// A batch whose next crate fails leaves the definitions of those before it in the tables.
    #[test]
    fn a_failed_crate_leaves_the_batch_before_it_whole() {
        use crate::program::{DefId, Program};
        let source = Early::new("partial", &[("first", "pub struct S(u8); pub fn f() { let _ = || [0; 3]; }"), ("second", "pub fn broken( {")]);
        let session = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&session, &[]);
        let roots: Vec<_> = source.crates.iter().map(|c| source.dir.join(c).join("lib.rs").to_string_lossy().into_owned()).collect();
        let nodes = |p: &Program, n: usize| (0..n as u32).map(|d| (p.def_path(DefId(d)), p.def_node(DefId(d)))).collect::<Vec<_>>();
        let (plain, count) = {
            let mut p = Program::new(&session);
            p.load_crate("first", &roots[0], 2021, cfg.clone(), Vec::new()).unwrap();
            (nodes(&p, p.defs.len()), p.defs.len())
        };
        assert!(plain.iter().filter(|(_, node)| node.is_some()).count() >= 3, "{plain:?}");
        // (the second crate's root does not parse, or is not there)
        for missing in [false, true] {
            if missing { std::fs::remove_file(&roots[1]).unwrap(); }
            let mut p = Program::new(&session);
            p.preload(source.crates.iter().zip(&roots).map(|(name, root)| PreCrate {
                name: name.to_string(), root: root.clone(), edition: 2021, cfg: cfg.clone(), deps: Vec::new(),
                proc_macro: false, is_bin: false, harness: false, image_deps: Vec::new(), image_dep_names: Vec::new(),
            }).collect());
            p.load_crate_deferred("first", &roots[0], 2021, cfg.clone(), Vec::new()).unwrap();
            assert!(!p.new_defs.is_empty(), "a batch keeps its rows");
            p.load_crate_deferred("second", &roots[1], 2021, cfg.clone(), Vec::new()).unwrap_err();
            assert!(p.new_defs.is_empty());
            assert_eq!(nodes(&p, count), plain);
        }
        // a prefix of the batch whose imports resolve before the rest loads
        let mut p = Program::new(&session);
        p.preload(source.crates.iter().zip(&roots).map(|(name, root)| PreCrate {
            name: name.to_string(), root: root.clone(), edition: 2021, cfg: cfg.clone(), deps: Vec::new(),
            proc_macro: false, is_bin: false, harness: false, image_deps: Vec::new(), image_dep_names: Vec::new(),
        }).collect());
        p.load_crate_deferred("first", &roots[0], 2021, cfg.clone(), Vec::new()).unwrap();
        p.resolve_imports_added(0, 0);
        assert!(p.new_defs.is_empty());
        assert_eq!(nodes(&p, count), plain);
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&PREVIOUS_FILES, std::sync::atomic::AtomicU64::new(0));
    reset(&WORKER_IMAGES, std::sync::atomic::AtomicU64::new(0));
    reset(&WORKER_IMAGE_BYTES, std::sync::atomic::AtomicU64::new(0));
    reset(&WORKER_IMAGES_USED, std::sync::atomic::AtomicU64::new(0));
    reset(&WORKER_IMAGE_BYTES_USED, std::sync::atomic::AtomicU64::new(0));
    reset(&PHASE_NS, [const { std::sync::atomic::AtomicU64::new(0) }; 5]);
    reset(&BY_NAME, Mutex::new(Vec::new()));
    reset(&WAIT_NS, std::sync::atomic::AtomicU64::new(0));
    reset(&PUBLISH_NS, std::sync::atomic::AtomicU64::new(0));
    reset(&PARSE_NS, std::sync::atomic::AtomicU64::new(0));
}
