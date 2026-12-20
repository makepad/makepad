//! Tier 4: LLM superoptimisation of hot JIT fns, kept in a durable "harder cache".
//!
//! An oracle (a model of an AI Hub, [`aihub`], or one behind `RELAX_SUPEROPT_CMD`: `agy`,
//! `claude`, `codex`, ...) gets all Relax knows of a hot fn ([`dossier`]) and answers with native
//! assembly. Relax's own assembler takes it, and it must pass every gate ([`verify`]): the static policy, differential
//! execution against the fn's O3 code in a hardware sandbox (poisoned callee-saved registers,
//! guard pages around every buffer, faults caught), and an interleaved A/B timing. A refusal
//! goes back to the oracle with its exact counterexample ([`driver`]). Verified code is kept in
//! [`hard_cache`], outside `target/` and keyed without any compiler identity, and installed into
//! the fn's slot on its O3 install ([`jit_link`]) with the O3 code kept for rollback.
//!
//! `RELAX_SUPEROPT`:
//! - unset / `verified`: read-only lookup of entries proved for every input (`verify_level=full`)
//! - `off`: no cache probe, no worker
//! - `lookup` (`on`, `1`): link verified entries on O3 installs; never asks an oracle
//! - `bg`: also queue hot leaf fns that miss for a background worker (oracle + gates); a
//!   verified entry is stored and linked at the fn's next O3 install or the next run
//!
//! `RELAX_SUPEROPT_DIR` (default `~/.makepad/relax/superopt`), `RELAX_SUPEROPT_TEAM_DIR`
//! (read-only), `RELAX_SUPEROPT_AIHUB` (asked before `RELAX_SUPEROPT_CMD`), `RELAX_SUPEROPT_MODEL`,
//! `RELAX_SUPEROPT_TOKEN`, `RELAX_SUPEROPT_CMD`, `RELAX_SUPEROPT_TIMEOUT_SECS`,
//! `RELAX_SUPEROPT_MIN_SPEEDUP` (1.05), `RELAX_SUPEROPT_REPAIR_ROUNDS` (3), `RELAX_SUPEROPT_FUZZ` (512),
//! `RELAX_SUPEROPT_HOT_CALLS` (the call count that makes a fn worth an oracle in `bg`, 10000),
//! `RELAX_SUPEROPT_REFINE_ROUNDS` (1), `RELAX_SUPEROPT_FAST_MATH_ULP` (unset means exact),
//! `RELAX_SUPEROPT_REQUIRE_PROOF` (`1`: refuse a candidate Gate 2.5 cannot prove),
//! `RELAX_SUPEROPT_TRACE`.

use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub mod aihub;
mod decode;
pub mod dossier;
pub mod microarch;
pub mod rules;
pub mod driver;
pub(crate) mod exec;
pub mod hard_cache;
pub mod jit_link;
pub mod key;
pub mod verify;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_bv_silicon;

pub use aihub::AiHubOracle;
pub use dossier::{extract_asm_block, OptDossier, PgoBlockInfo};
pub use driver::{superopt_with_repair, CliOracle, RepairConfig, SuperoptOracle};
pub use hard_cache::{HardCache, HardCacheEntry, HardCacheStats, SuperoptProvenance, VerifyLevel};
pub use key::{compute_superopt_key, AbiClass, AbiContract, AbiParam, CpuFeatures, Elem, FloatPolicy, StableSymRef, SuperoptKey};
pub use verify::{assemble_source, generate_cases, verify_and_bench_candidate, verify_and_bench_with_rir, TestCase, VerifiedCandidate, VerifyArg, VerifyConfig, VerifyFailure};

/// What the JIT does with the hard cache.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SuperoptMode {
    Off,
    Lookup,
    /// lookup of fully proved entries only
    VerifiedLookup,
    Background,
}

impl SuperoptMode {
    /// Parse an explicit setting, failing closed. The environment default lives in `from_env`.
    pub fn parse(v: Option<&str>) -> SuperoptMode {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("bg" | "background") => SuperoptMode::Background,
            Some("lookup" | "on" | "1" | "yes" | "true") => SuperoptMode::Lookup,
            Some("verified") => SuperoptMode::VerifiedLookup,
            _ => SuperoptMode::Off,
        }
    }

    /// Whether this mode links entry `e` on this host (Err: why not).
    pub fn admits(self, e: &HardCacheEntry) -> Result<(), String> {
        match self {
            SuperoptMode::Off => return Err("RELAX_SUPEROPT is off".to_string()),
            SuperoptMode::VerifiedLookup if e.provenance.verify_level != VerifyLevel::FullSymbolic => {
                return Err(format!("verified as {}, and RELAX_SUPEROPT=verified links only full proofs", e.provenance.verify_level.text()));
            }
            _ => {}
        }
        if !CpuFeatures::host().covers(&e.required_features) {
            return Err(format!("needs CPU features {} this host lacks", e.required_features.join(",")));
        }
        Ok(())
    }
}

/// Settings, from the environment.
#[derive(Clone, Debug)]
pub struct SuperoptConfig {
    pub dir: Option<std::path::PathBuf>,
    pub team_dir: Option<std::path::PathBuf>,
    pub mode: SuperoptMode,
    pub min_speedup: f64,
    pub max_repair_rounds: u32,
    pub refine_rounds: u32,
    pub float_policy: FloatPolicy,
    pub verify_fuzz_cases: u32,
    pub cmd: Option<String>,
    /// an AI Hub's URL(s) or `auto` (asked before `cmd`)
    pub aihub: Option<String>,
    /// the AI Hub model (None: its default)
    pub model: Option<String>,
    pub hot_calls: u64,
    /// refuse a candidate Gate 2.5 cannot prove
    pub require_proof: bool,
}

impl SuperoptConfig {
    pub fn from_env() -> SuperoptConfig {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<f64>().ok());
        let cache = HardCache::from_env();
        let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        SuperoptConfig {
            dir: cache.as_ref().map(|c| c.dir().to_path_buf()),
            team_dir: cache.as_ref().and_then(|c| c.team_dir().map(|p| p.to_path_buf())),
            mode: match std::env::var_os("RELAX_SUPEROPT") {
                None => SuperoptMode::VerifiedLookup,
                Some(v) => SuperoptMode::parse(v.to_str()),
            },
            min_speedup: num("RELAX_SUPEROPT_MIN_SPEEDUP").unwrap_or(1.05),
            max_repair_rounds: num("RELAX_SUPEROPT_REPAIR_ROUNDS").map_or(3, |v| v as u32),
            refine_rounds: set("RELAX_SUPEROPT_REFINE_ROUNDS").and_then(|v| v.trim().parse().ok()).unwrap_or(1),
            float_policy: FloatPolicy::from_env(),
            verify_fuzz_cases: num("RELAX_SUPEROPT_FUZZ").map_or(512, |v| v as u32),
            cmd: set("RELAX_SUPEROPT_CMD"),
            aihub: set("RELAX_SUPEROPT_AIHUB"),
            model: set("RELAX_SUPEROPT_MODEL"),
            hot_calls: num("RELAX_SUPEROPT_HOT_CALLS").map_or(10_000, |v| v as u64),
            require_proof: set("RELAX_SUPEROPT_REQUIRE_PROOF").is_some_and(|v| v.trim() == "1"),
        }
    }

    /// Whether an oracle is configured for `bg`.
    pub fn has_oracle(&self) -> bool {
        self.aihub.is_some() || self.cmd.is_some()
    }

    pub fn cache(&self) -> Option<HardCache> {
        self.dir.as_ref().map(|d| HardCache::open(d.clone(), self.team_dir.clone()))
    }

    pub fn repair(&self) -> RepairConfig {
        RepairConfig {
            verify: VerifyConfig { float_policy: self.float_policy, fuzz_cases: self.verify_fuzz_cases, min_speedup: self.min_speedup, require_symbolic: self.require_proof, ..VerifyConfig::default() },
            max_repair_rounds: self.max_repair_rounds,
            refine_rounds: self.refine_rounds,
            dir: self.dir.clone(),
        }
    }
}

/// The configured oracle: the AI Hub's when `RELAX_SUPEROPT_AIHUB` is set, else the command's.
pub fn oracle_from_env() -> Option<Box<dyn SuperoptOracle>> {
    if let Some(hub) = AiHubOracle::from_env() {
        return Some(Box::new(hub));
    }
    CliOracle::from_env().map(|cli| Box::new(cli) as Box<dyn SuperoptOracle>)
}

pub(crate) fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_SUPEROPT_TRACE").is_some())
}

/// The process's superopt state: its settings, its cache, whether the cache may hold anything.
pub(crate) struct Manager {
    pub cfg: SuperoptConfig,
    pub cache: Option<HardCache>,
    /// false while no cache directory existed at start and no entry was stored since: the O3 hook's
    /// fast exit (no key is made, no file is read)
    pub maybe_entries: std::sync::atomic::AtomicBool,
}

impl Manager {
    /// Probe the version directories once, without enumerating entries. Off skips even this.
    pub(crate) fn new(cfg: SuperoptConfig) -> Manager {
        let cache = if cfg.mode == SuperoptMode::Off { None } else { cfg.cache() };
        let any = cache.as_ref().is_some_and(HardCache::has_store);
        if cfg.mode == SuperoptMode::Background && !cfg.has_oracle() && trace() {
            eprintln!("relax superopt: RELAX_SUPEROPT=bg without RELAX_SUPEROPT_AIHUB or RELAX_SUPEROPT_CMD: nothing is asked");
        }
        Manager { cfg, cache, maybe_entries: std::sync::atomic::AtomicBool::new(any) }
    }
}

pub(crate) fn manager() -> &'static Manager {
    static M: std::sync::OnceLock<Manager> = std::sync::OnceLock::new();
    M.get_or_init(|| {
        let _kept = crate::zone_alloc::kept();
        Manager::new(SuperoptConfig::from_env())
    })
}

#[test]
fn default_lookup_requires_full_proof_and_never_writes() {
    isolated_test!(default_lookup_requires_full_proof_and_never_writes);
    use std::sync::atomic::Ordering;
    let root = tests::scratch("default-lookup");
    let dir = root.join("superopt");
    std::env::set_var("RELAX_SUPEROPT_DIR", &dir);
    std::env::remove_var("RELAX_SUPEROPT_TEAM_DIR");
    std::env::remove_var("RELAX_SUPEROPT");
    let empty = Manager::new(SuperoptConfig::from_env());
    assert!(!empty.maybe_entries.load(Ordering::Relaxed));
    assert!(!dir.exists());

    let cache = HardCache::open(&dir, None);
    let asm = if cfg!(target_arch = "aarch64") { "mov x0, #42\nret\n" } else { "mov eax, 42\nret\n" };
    let mut entry = tests::entry_for("demo::answer", "{ 42 }", asm);
    cache.put(&entry).unwrap();
    let m = Manager::new(SuperoptConfig::from_env());
    assert_eq!(m.cfg.mode, SuperoptMode::VerifiedLookup);
    assert!(m.maybe_entries.load(Ordering::Relaxed));
    let lookup = || {
        let c = m.cache.as_ref().unwrap();
        c.link_for_jit(&c.get(entry.key).unwrap(), m.cfg.mode)
    };
    assert!(lookup().is_err());
    entry.provenance.verify_level = VerifyLevel::BoundedSymbolic { max_len: 4 };
    cache.put(&entry).unwrap();
    assert!(lookup().is_err());
    entry.provenance.verify_level = VerifyLevel::FullSymbolic;
    cache.put(&entry).unwrap();
    assert_eq!(lookup().unwrap().assembled.code, assemble_source(asm, &[]).unwrap().code);
    assert_eq!(cache.stats().linked, 0);

    std::env::set_var("RELAX_SUPEROPT", "off");
    let off = Manager::new(SuperoptConfig::from_env());
    assert!(off.cache.is_none() && !off.maybe_entries.load(Ordering::Relaxed));
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------- the background worker

/// One fn for the worker: its dossier and the address of its O3 code (code is append-only, so
/// the address stays valid code while the run lasts).
pub(crate) struct BgJob {
    pub dossier: OptDossier,
    pub baseline: u64,
}

// A worker can be waiting on an oracle while the run that supplied its
// code ends. Only verification borrows that code. Retire the borrow before
// freeing the unit, without waiting on the oracle or holding the queue.
struct Pending {
    jobs: std::collections::VecDeque<BgJob>,
    seen: std::collections::HashSet<SuperoptKey>,
    live: Arc<Mutex<bool>>,
}

impl Pending {
    fn new() -> Self {
        Self { jobs: Default::default(), seen: Default::default(), live: Arc::new(Mutex::new(true)) }
    }
}

struct BgQueue {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl BgQueue {
    fn new() -> Self {
        Self { pending: Mutex::new(Pending::new()), ready: Condvar::new() }
    }

    fn push(&self, job: BgJob) -> bool {
        let key = job.dossier.key();
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.seen.insert(key) { return false; }
        pending.jobs.push_back(job);
        drop(pending);
        self.ready.notify_one();
        true
    }

    fn pop(&self) -> (BgJob, Arc<Mutex<bool>>) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = pending.jobs.pop_front() {
                return (job, pending.live.clone());
            }
            pending = self.ready.wait(pending).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn end_run(&self) {
        let _kept = crate::zone_alloc::kept();
        let stale = std::mem::replace(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()), Pending::new());
        *stale.live.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

static BG: OnceLock<Option<Arc<BgQueue>>> = OnceLock::new();

pub(crate) fn end_run() {
    if let Some(Some(q)) = BG.get() { q.end_run(); }
}

/// Queues a job (never waits for verification, each key at most once per run).
pub(crate) fn enqueue(job: BgJob) -> bool {
    BG.get_or_init(start_worker).as_ref().is_some_and(|q| q.push(job))
}

fn start_worker() -> Option<Arc<BgQueue>> {
    let oracle = oracle_from_env()?;
    let q = Arc::new(BgQueue::new());
    let worker = q.clone();
    let spawned = std::thread::Builder::new().name("relax-superopt".to_string()).spawn(move || bg_worker(worker, oracle));
    if let Err(e) = spawned {
        eprintln!("relax superopt: the background worker did not start: {}", e);
        return None;
    }
    Some(q)
}

fn bg_worker(q: Arc<BgQueue>, oracle: Box<dyn SuperoptOracle>) {
    let _kept = crate::zone_alloc::kept();
    loop {
        let (job, live) = q.pop();
        let m = manager();
        let rc = m.cfg.repair();
        let cases = generate_cases(&job.dossier.abi, &[], rc.verify.fuzz_cases, rc.verify.seed);
        match driver::repair(oracle.as_ref(), &job.dossier, job.baseline, &cases, &[], &rc, Some(&live)) {
            Ok(entry) => {
                let stored = m.cache.as_ref().map(|c| c.put(&entry));
                m.maybe_entries.store(true, std::sync::atomic::Ordering::Release);
                if trace() {
                    eprintln!("relax superopt: {} verified at {:.2}x ({:?})", entry.fn_name, entry.provenance.speedup_x, stored.map(|r| r.map(|p| p.display().to_string())));
                }
            }
            Err(f) => {
                if trace() {
                    eprintln!("relax superopt: {} refused after {} round(s): {}", job.dossier.canonical_fn, f.len(), f.last().map(|x| x.to_string()).unwrap_or_default());
                }
            }
        }
    }
}
