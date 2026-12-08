//! Tier 4: LLM superoptimisation of hot JIT fns, kept in a durable "harder cache".
//!
//! An oracle (a model behind `RELAX_SUPEROPT_CMD`: `agy`, `claude`, `codex`, ...) gets all
//! Relax knows of a hot fn ([`dossier`]) and answers with native assembly. Relax's own
//! assembler takes it, and it must pass every gate ([`verify`]): the static policy, differential
//! execution against the fn's O3 code in a hardware sandbox (poisoned callee-saved registers,
//! guard pages around every buffer, faults caught), and an interleaved A/B timing. A refusal
//! goes back to the oracle with its exact counterexample ([`driver`]). Verified code is kept in
//! [`hard_cache`], outside `target/` and keyed without any compiler identity, and installed into
//! the fn's slot on its O3 install ([`jit_link`]) with the O3 code kept for rollback.
//!
//! `RELAX_SUPEROPT`:
//! - unset / `lookup`: link verified entries on O3 installs; never asks an oracle
//! - `bg`: also queue hot leaf fns that miss for a background worker (oracle + gates); a
//!   verified entry is stored and linked at the fn's next O3 install or the next run
//! - `off`: neither (and no entry is read)
//!
//! `RELAX_SUPEROPT_DIR` (default `~/.makepad/relax/superopt`), `RELAX_SUPEROPT_TEAM_DIR`
//! (read-only), `RELAX_SUPEROPT_CMD`, `RELAX_SUPEROPT_TIMEOUT_SECS`, `RELAX_SUPEROPT_MIN_SPEEDUP`
//! (1.05), `RELAX_SUPEROPT_REPAIR_ROUNDS` (3), `RELAX_SUPEROPT_FUZZ` (512),
//! `RELAX_SUPEROPT_HOT_CALLS` (the call count that makes a fn worth an oracle in `bg`, 10000),
//! `RELAX_SUPEROPT_TRACE`.

pub mod dossier;
pub mod driver;
pub(crate) mod exec;
pub mod hard_cache;
pub mod jit_link;
pub mod key;
pub mod verify;

#[cfg(test)]
mod tests;

pub use dossier::{extract_asm_block, OptDossier, PgoBlockInfo};
pub use driver::{superopt_with_repair, CliOracle, RepairConfig, SuperoptOracle};
pub use hard_cache::{HardCache, HardCacheEntry, HardCacheStats, SuperoptProvenance};
pub use key::{compute_superopt_key, AbiClass, AbiContract, AbiParam, CpuFeatures, Elem, FloatPolicy, StableSymRef, SuperoptKey};
pub use verify::{assemble_source, generate_cases, verify_and_bench_candidate, TestCase, VerifiedCandidate, VerifyArg, VerifyConfig, VerifyFailure};

/// What the JIT does with the hard cache.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SuperoptMode {
    Off,
    Lookup,
    Background,
}

impl SuperoptMode {
    pub fn parse(v: Option<&str>) -> SuperoptMode {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0" | "no" | "false") => SuperoptMode::Off,
            Some("bg" | "background") => SuperoptMode::Background,
            _ => SuperoptMode::Lookup,
        }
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
    pub verify_fuzz_cases: u32,
    pub cmd: Option<String>,
    pub hot_calls: u64,
}

impl SuperoptConfig {
    pub fn from_env() -> SuperoptConfig {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<f64>().ok());
        let cache = HardCache::from_env();
        SuperoptConfig {
            dir: cache.as_ref().map(|c| c.dir().to_path_buf()),
            team_dir: cache.as_ref().and_then(|c| c.team_dir().map(|p| p.to_path_buf())),
            mode: SuperoptMode::parse(std::env::var("RELAX_SUPEROPT").ok().as_deref()),
            min_speedup: num("RELAX_SUPEROPT_MIN_SPEEDUP").unwrap_or(1.05),
            max_repair_rounds: num("RELAX_SUPEROPT_REPAIR_ROUNDS").map_or(3, |v| v as u32),
            verify_fuzz_cases: num("RELAX_SUPEROPT_FUZZ").map_or(512, |v| v as u32),
            cmd: std::env::var("RELAX_SUPEROPT_CMD").ok().filter(|c| !c.trim().is_empty()),
            hot_calls: num("RELAX_SUPEROPT_HOT_CALLS").map_or(10_000, |v| v as u64),
        }
    }

    pub fn cache(&self) -> Option<HardCache> {
        self.dir.as_ref().map(|d| HardCache::open(d.clone(), self.team_dir.clone()))
    }

    pub fn repair(&self) -> RepairConfig {
        RepairConfig { verify: VerifyConfig { fuzz_cases: self.verify_fuzz_cases, min_speedup: self.min_speedup, ..VerifyConfig::default() }, max_repair_rounds: self.max_repair_rounds }
    }
}

pub(crate) fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_SUPEROPT_TRACE").is_some())
}

/// The process's superopt state: its settings, its cache, whether the cache may hold anything.
pub(crate) struct Manager {
    pub cfg: SuperoptConfig,
    pub cache: Option<HardCache>,
    /// false while the cache had no entry at start and none was stored since: the O3 hook's
    /// fast exit (no key is made, no file is read)
    pub maybe_entries: std::sync::atomic::AtomicBool,
}

pub(crate) fn manager() -> &'static Manager {
    static M: std::sync::OnceLock<Manager> = std::sync::OnceLock::new();
    M.get_or_init(|| {
        let cfg = SuperoptConfig::from_env();
        let cache = if cfg.mode == SuperoptMode::Off { None } else { cfg.cache() };
        let any = cache.as_ref().is_some_and(|c| !c.is_empty());
        Manager { cfg, cache, maybe_entries: std::sync::atomic::AtomicBool::new(any) }
    })
}

// ---------------------------------------------------------------- the background worker

/// One fn for the worker: its dossier and the address of its O3 code (code is append-only, so
/// the address stays valid code while the run lasts).
pub(crate) struct BgJob {
    pub dossier: OptDossier,
    pub baseline: u64,
}

struct BgQueue {
    jobs: std::sync::Mutex<std::collections::VecDeque<BgJob>>,
    ready: std::sync::Condvar,
    /// keys queued or done this run (each is asked for once)
    seen: std::sync::Mutex<std::collections::HashSet<SuperoptKey>>,
}

fn bg() -> &'static BgQueue {
    static Q: std::sync::OnceLock<BgQueue> = std::sync::OnceLock::new();
    Q.get_or_init(|| {
        let q = BgQueue { jobs: Default::default(), ready: std::sync::Condvar::new(), seen: Default::default() };
        let spawned = std::thread::Builder::new().name("relax-superopt".to_string()).spawn(bg_worker);
        if let Err(e) = spawned {
            eprintln!("relax superopt: the background worker did not start: {}", e);
        }
        q
    })
}

/// Queues a job (never waits: a short lock; a key already asked for this run is dropped).
pub(crate) fn enqueue(job: BgJob) -> bool {
    let q = bg();
    if !q.seen.lock().unwrap_or_else(|e| e.into_inner()).insert(job.dossier.key()) {
        return false;
    }
    q.jobs.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
    q.ready.notify_one();
    true
}

fn bg_worker() {
    let Some(oracle) = CliOracle::from_env() else {
        if trace() {
            eprintln!("relax superopt: RELAX_SUPEROPT=bg without RELAX_SUPEROPT_CMD: nothing is asked");
        }
        return;
    };
    loop {
        let job = {
            let q = bg();
            let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = jobs.pop_front() {
                    break j;
                }
                jobs = q.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
            }
        };
        let m = manager();
        let rc = m.cfg.repair();
        let cases = generate_cases(&job.dossier.abi, &[], rc.verify.fuzz_cases, rc.verify.seed);
        match superopt_with_repair(&oracle, &job.dossier, job.baseline, &cases, &[], &rc) {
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
