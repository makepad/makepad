//! The oracle and the repair loop: ask, verify, tell the oracle exactly what failed, ask again.

use super::dossier::{extract_asm_block, OptDossier};
use super::hard_cache::{HardCacheEntry, SuperoptProvenance, ENTRY_VERSION};
use super::key::{compute_superopt_key, SuperoptKey};
use super::verify::{verify_and_bench_with_rir, TestCase, VerifyConfig, VerifyFailure};

/// Whatever writes candidates: a model behind a command line, a test's script, a person.
pub trait SuperoptOracle: Send + Sync {
    fn model_name(&self) -> &str;
    /// The answer to the dossier's prompt (with the last refusal): text holding one fenced
    /// assembly block.
    fn optimize(&self, dossier: &OptDossier, feedback: Option<&VerifyFailure>) -> Result<String, String>;
}

/// An oracle behind a command (`RELAX_SUPEROPT_CMD`, split at whitespace, run without a shell):
/// `{prompt_file}` in it becomes the path of a file holding the prompt, `{prompt}` the prompt
/// itself; with neither, the prompt goes to its stdin. Its stdout is the answer. E.g.
/// `agy -p {prompt} --model gemini-4-neon-xhigh --output-format text`,
/// `claude -p {prompt}`, `codex exec {prompt}`.
pub struct CliOracle {
    argv: Vec<String>,
    model: String,
    timeout: std::time::Duration,
}

impl CliOracle {
    pub fn new(cmd: &str, timeout: std::time::Duration) -> Option<CliOracle> {
        let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        let prog = argv.first()?.clone();
        let model = argv.iter().position(|a| a == "--model" || a == "-m").and_then(|i| argv.get(i + 1)).cloned().unwrap_or(prog);
        Some(CliOracle { argv, model, timeout })
    }

    /// `RELAX_SUPEROPT_CMD` and `RELAX_SUPEROPT_TIMEOUT_SECS` (default 600).
    pub fn from_env() -> Option<CliOracle> {
        let cmd = std::env::var("RELAX_SUPEROPT_CMD").ok().filter(|c| !c.trim().is_empty())?;
        let secs = std::env::var("RELAX_SUPEROPT_TIMEOUT_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
        CliOracle::new(&cmd, std::time::Duration::from_secs(secs))
    }
}

impl SuperoptOracle for CliOracle {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn optimize(&self, dossier: &OptDossier, feedback: Option<&VerifyFailure>) -> Result<String, String> {
        use std::io::{Read, Write};
        let prompt = dossier.render_prompt(feedback);
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let file = std::env::temp_dir().join(format!("relax-superopt-{}-{}.md", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::write(&file, &prompt).map_err(|e| format!("prompt file: {}", e))?;
        let mut via_stdin = true;
        let args: Vec<String> = self.argv[1..]
            .iter()
            .map(|a| {
                if a.contains("{prompt_file}") || a.contains("{prompt}") {
                    via_stdin = false;
                }
                a.replace("{prompt_file}", &file.to_string_lossy()).replace("{prompt}", &prompt)
            })
            .collect();
        let child = std::process::Command::new(&self.argv[0])
            .args(&args)
            .stdin(if via_stdin { std::process::Stdio::piped() } else { std::process::Stdio::null() })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_file(&file);
                return Err(format!("`{}` did not start: {}", self.argv[0], e));
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let p = prompt.clone();
            std::thread::spawn(move || {
                let _ = stdin.write_all(p.as_bytes());
            });
        }
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = String::new();
            let r = stdout.read_to_string(&mut s).map(|_| s);
            let _ = tx.send(r);
        });
        let out = rx.recv_timeout(self.timeout);
        let answer = match out {
            Ok(Ok(s)) => {
                let _ = child.wait();
                Ok(s)
            }
            Ok(Err(e)) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(format!("reading the answer: {}", e))
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(format!("no answer within {} s", self.timeout.as_secs()))
            }
        };
        let _ = std::fs::remove_file(&file);
        answer
    }
}

impl OptDossier {
    /// The key a verified candidate for this dossier is filed under.
    pub fn key(&self) -> SuperoptKey {
        compute_superopt_key(&self.canonical_fn, self.orig_source_hash, self.abi.sig_hash(), &self.cpu.arch, &self.cpu.canonical(), self.float_policy)
    }
}

/// One round of the oracle dialogue. Timings are present even for a rejected slowdown.
#[derive(Clone, Debug)]
pub struct AttemptSummary {
    pub round: u32,
    pub outcome: String,
    pub speedup_x: Option<f64>,
    pub ns: Option<f64>,
    pub note: String,
}

/// The repair loop's settings.
#[derive(Clone, Debug)]
pub struct RepairConfig {
    pub verify: VerifyConfig,
    /// rounds after the first one in which the oracle gets its last refusal back
    pub max_repair_rounds: u32,
    pub refine_rounds: u32,
    /// Optional destination for discoveries from verified wins.
    pub dir: Option<std::path::PathBuf>,
}

impl Default for RepairConfig {
    fn default() -> Self {
        RepairConfig { verify: VerifyConfig::default(), max_repair_rounds: 3, refine_rounds: 1, dir: None }
    }
}

/// Asks `oracle` for a replacement of `baseline_fn` (callable by `dossier.abi`) and verifies it
/// on `cases`; a refusal goes back to the oracle, for up to `max_repair_rounds` more rounds.
/// The fastest candidate through every gate becomes a hard-cache entry (not stored here). Err:
/// every round's refusal, in order.
pub fn superopt_with_repair(oracle: &dyn SuperoptOracle, dossier: &OptDossier, baseline_fn: u64, cases: &[TestCase], sym_addrs: &[u64], cfg: &RepairConfig) -> Result<HardCacheEntry, Vec<VerifyFailure>> {
    repair(oracle, dossier, baseline_fn, cases, sym_addrs, cfg, None)
}

pub(super) fn repair(
    oracle: &dyn SuperoptOracle,
    dossier: &OptDossier,
    baseline_fn: u64,
    cases: &[TestCase],
    sym_addrs: &[u64],
    cfg: &RepairConfig,
    live: Option<&std::sync::Mutex<bool>>,
) -> Result<HardCacheEntry, Vec<VerifyFailure>> {
    let mut failures = Vec::new();
    let mut best: Option<(HardCacheEntry, f64)> = None;
    let mut dossier = dossier.clone();
    // The policy in the key must be precisely the one used for comparison.
    let verify = VerifyConfig { float_policy: dossier.float_policy, ..cfg.verify.clone() };
    let retired = || VerifyFailure::Unsupported("the baseline's run ended".to_string());
    let borrow = || live.map(|run| run.lock().unwrap_or_else(|e| e.into_inner()));
    {
        let guard = borrow();
        if guard.as_deref() == Some(&false) { return Err(vec![retired()]); }
        super::verify::profile(&mut dossier, baseline_fn, cases, &verify).map_err(|e| vec![e])?;
    }
    let mut remaining = cfg.refine_rounds;
    let mut round = 0u32;
    loop {
        if best.is_some() {
            if remaining == 0 { break; }
            remaining -= 1;
        } else if round > cfg.max_repair_rounds {
            break;
        }
        if borrow().as_deref() == Some(&false) {
            failures.push(retired());
            break;
        }
        round = round.saturating_add(1);
        let feedback = if best.is_none() { failures.last() } else { None };
        let answer = oracle.optimize(&dossier, feedback);
        let guard = borrow();
        if guard.as_deref() == Some(&false) {
            failures.push(retired());
            break;
        }
        let mut asm = String::new();
        let verified = match &answer {
            Ok(reply) => {
                asm = extract_asm_block(reply).unwrap_or_else(|_| reply.clone());
                verify_and_bench_with_rir(&asm, &dossier.abi, baseline_fn, dossier.baseline_rir.as_deref(), cases, sym_addrs, &verify)
            }
            Err(e) => Err(VerifyFailure::Oracle(e.clone())),
        };
        drop(guard);
        let strategy = asm.lines().map(str::trim).filter(|l| !l.is_empty()).take(6).collect::<Vec<_>>().join(" / ");
        match verified {
            Ok(v) => {
                let previous = best.as_ref().map(|(_, ns)| *ns);
                let faster = previous.is_none_or(|ns| v.opt_ns < ns);
                dossier.attempts.push(AttemptSummary {
                    round, outcome: if faster { "new best" } else { "regressed" }.into(),
                    speedup_x: Some(v.speedup_x), ns: Some(v.opt_ns), note: strategy,
                });
                if !faster { break; }
                dossier.best_asm = Some(asm.clone());
                let key = dossier.key();
                let entry = HardCacheEntry {
                    version: ENTRY_VERSION,
                    key,
                    fn_name: dossier.canonical_fn.clone(),
                    orig_source_hash: dossier.orig_source_hash,
                    abi_sig_hash: dossier.abi.sig_hash(),
                    arch: dossier.cpu.arch.clone(),
                    key_features: dossier.cpu.canonical(),
                    required_features: dossier.cpu.features.clone(),
                    asm_source: asm,
                    allowed_syms: dossier.abi.allowed_syms.clone(),
                    provenance: SuperoptProvenance {
                        model: oracle.model_name().to_string(),
                        created_unix_secs: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
                        baseline_ns: v.baseline_ns,
                        opt_ns: v.opt_ns,
                        speedup_x: v.speedup_x,
                        verify_cases: v.cases_run,
                        verify_seed: v.seed,
                        pgo_calls: dossier.hot_calls,
                        float_policy: dossier.float_policy,
                        verify_level: v.verify_level,
                    },
                };
                if let (Some(dir), Ok(reply)) = (&cfg.dir, answer) {
                    if v.speedup_x > 1.0 {
                        super::rules::record_verified(dir, &reply, &entry);
                    }
                }
                best = Some((entry, v.opt_ns));
                if previous.is_some_and(|ns| v.opt_ns > ns * 0.95) { break; }
            }
            Err(f) => {
                let (ns, speedup_x) = match &f {
                    VerifyFailure::SpeedupTooLow { opt_ns, speedup_x, .. } => (Some(*opt_ns), Some(*speedup_x)),
                    _ => (None, None),
                };
                dossier.attempts.push(AttemptSummary {
                    round, outcome: "refused".into(), ns, speedup_x, note: format!("{} {}", f, strategy),
                });
                let stop = best.is_some() || matches!(f, VerifyFailure::Unsupported(_) | VerifyFailure::BaselineFault { .. });
                failures.push(f);
                if stop { break; }
            }
        }
    }
    best.map(|(entry, _)| entry).ok_or(failures)
}
