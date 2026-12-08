//! The oracle and the repair loop: ask, verify, tell the oracle exactly what failed, ask again.

use super::dossier::{extract_asm_block, OptDossier};
use super::hard_cache::{HardCacheEntry, SuperoptProvenance, ENTRY_VERSION};
use super::key::{compute_superopt_key, SuperoptKey};
use super::verify::{verify_and_bench_candidate, TestCase, VerifyConfig, VerifyFailure};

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
        extract_asm_block(&answer?)
    }
}

impl OptDossier {
    /// The key a verified candidate for this dossier is filed under.
    pub fn key(&self) -> SuperoptKey {
        compute_superopt_key(&self.canonical_fn, self.orig_source_hash, self.abi.sig_hash(), &self.cpu.arch, &self.cpu.canonical(), self.float_policy)
    }
}

/// The repair loop's settings.
#[derive(Clone, Debug)]
pub struct RepairConfig {
    pub verify: VerifyConfig,
    /// rounds after the first one in which the oracle gets its last refusal back
    pub max_repair_rounds: u32,
}

impl Default for RepairConfig {
    fn default() -> Self {
        RepairConfig { verify: VerifyConfig::default(), max_repair_rounds: 3 }
    }
}

/// Asks `oracle` for a replacement of `baseline_fn` (callable by `dossier.abi`) and verifies it
/// on `cases`; a refusal goes back to the oracle, for up to `max_repair_rounds` more rounds.
/// The first candidate through every gate becomes a hard-cache entry (not stored here). Err:
/// every round's refusal, in order.
pub fn superopt_with_repair(oracle: &dyn SuperoptOracle, dossier: &OptDossier, baseline_fn: u64, cases: &[TestCase], sym_addrs: &[u64], cfg: &RepairConfig) -> Result<HardCacheEntry, Vec<VerifyFailure>> {
    let mut failures: Vec<VerifyFailure> = Vec::new();
    for _round in 0..=cfg.max_repair_rounds {
        let answer = match oracle.optimize(dossier, failures.last()) {
            Ok(a) => a,
            Err(e) => {
                failures.push(VerifyFailure::Oracle(e));
                continue;
            }
        };
        let asm = extract_asm_block(&answer).unwrap_or(answer);
        match verify_and_bench_candidate(&asm, &dossier.abi, baseline_fn, cases, sym_addrs, &cfg.verify) {
            Ok(v) => {
                let key = dossier.key();
                return Ok(HardCacheEntry {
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
                    },
                });
            }
            // not the candidate's fault: another round cannot help
            Err(f @ (VerifyFailure::Unsupported(_) | VerifyFailure::BaselineFault { .. })) => {
                failures.push(f);
                return Err(failures);
            }
            Err(f) => failures.push(f),
        }
    }
    Err(failures)
}
