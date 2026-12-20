//! What the oracle is told about a hot fn: everything Relax knows of it, rendered as one
//! deterministic prompt, and how its answer is read back.
//!
//! The dossier holds the Rust source, the canonical path, the PGO-annotated RIR (block
//! execution counts, frequencies relative to the hottest block, loop depths, branch ratios),
//! the current O3 machine code disassembled by Relax's own decoder, the optimisation remarks,
//! the ABI contract (registers, callee-saved set, layouts, the only symbols it may name), the
//! CPU features, scheduling guidance, a measured baseline and the history of this search.

#![forbid(unsafe_code)]

use super::driver::AttemptSummary;
use super::key::{AbiContract, CpuFeatures, FloatPolicy};
use super::microarch::{BaselineProfile, MicroarchCard};
use super::verify::VerifyFailure;
use relax_backend::rir::{Func, Term};

/// One RIR block's profile.
#[derive(Clone, PartialEq, Debug)]
pub struct PgoBlockInfo {
    pub block_id: u32,
    /// its execution count in the counted build (an estimate where none was counted)
    pub count: f64,
    /// relative to the hottest block (0..=1)
    pub rel_freq: f64,
    /// how many loops contain it
    pub loop_depth: u32,
    /// a two-way branch's first target taken, in percent of the block's runs
    pub branch_taken_pct: Option<f64>,
}

/// Everything the oracle gets for one fn.
#[derive(Clone)]
pub struct OptDossier {
    pub fn_name: String,
    pub canonical_fn: String,
    pub rust_source: String,
    pub orig_source_hash: u128,
    pub rir_pgo: String,
    pub pgo_blocks: Vec<PgoBlockInfo>,
    pub o3_disasm: String,
    pub remarks: Vec<String>,
    pub abi: AbiContract,
    pub cpu: CpuFeatures,
    pub microarch: MicroarchCard,
    pub baseline: Option<BaselineProfile>,
    pub attempts: Vec<AttemptSummary>,
    pub best_asm: Option<String>,
    pub hot_calls: u64,
    pub float_policy: FloatPolicy,
    /// The RIR the baseline was compiled from, for Gate 2.5 (never in the prompt)
    pub baseline_rir: Option<std::sync::Arc<Func>>,
}

impl std::fmt::Debug for OptDossier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OptDossier")
            .field("fn_name", &self.fn_name)
            .field("canonical_fn", &self.canonical_fn)
            .field("rust_source", &self.rust_source)
            .field("orig_source_hash", &self.orig_source_hash)
            .field("rir_pgo", &self.rir_pgo)
            .field("pgo_blocks", &self.pgo_blocks)
            .field("o3_disasm", &self.o3_disasm)
            .field("remarks", &self.remarks)
            .field("abi", &self.abi)
            .field("cpu", &self.cpu)
            .field("microarch", &self.microarch)
            .field("baseline", &self.baseline)
            .field("attempts", &self.attempts)
            .field("best_asm", &self.best_asm)
            .field("hot_calls", &self.hot_calls)
            .field("float_policy", &self.float_policy)
            .field("baseline_rir", &self.baseline_rir.as_ref().map(|r| (&r.name, r.blocks.len())))
            .finish()
    }
}

/// Natural-loop depth per block (a back edge b -> h makes every block that reaches b without
/// passing h part of h's loop).
fn loop_depths(f: &Func) -> Vec<u32> {
    let n = f.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (b, blk) in f.blocks.iter().enumerate() {
        for t in blk.term.succs() {
            if (t as usize) < n {
                preds[t as usize].push(b);
            }
        }
    }
    let back = relax_backend::profile::back_edge_targets(f);
    let mut depth = vec![0u32; n];
    for (h, is_head) in back.iter().enumerate() {
        if !is_head {
            continue;
        }
        // the blocks of h's loop: backwards from each latch (a predecessor h dominates is not
        // known here, so every predecessor that h reaches is taken as a latch)
        let mut reach = vec![false; n];
        let mut stack = vec![h];
        reach[h] = true;
        while let Some(b) = stack.pop() {
            for t in f.blocks[b].term.succs() {
                let t = t as usize;
                if t < n && !reach[t] {
                    reach[t] = true;
                    stack.push(t);
                }
            }
        }
        let mut body = vec![false; n];
        body[h] = true;
        let mut stack: Vec<usize> = preds[h].iter().copied().filter(|&p| reach[p]).collect();
        while let Some(b) = stack.pop() {
            if body[b] {
                continue;
            }
            body[b] = true;
            for &p in &preds[b] {
                if !body[p] && reach[p] {
                    stack.push(p);
                }
            }
        }
        for (b, inb) in body.iter().enumerate() {
            if *inb {
                depth[b] += 1;
            }
        }
    }
    depth
}

impl OptDossier {
    /// The profile of each block of `f` (counts from its counted build; estimates elsewhere).
    pub fn pgo_blocks_of(f: &Func) -> Vec<PgoBlockInfo> {
        let est: Vec<f64> = relax_backend::profile::estimates(f).unwrap_or_else(|| f.blocks.iter().map(|b| b.count.max(0.0) as f64).collect());
        let top = est.iter().copied().fold(0.0f64, f64::max);
        let depth = loop_depths(f);
        f.blocks
            .iter()
            .enumerate()
            .map(|(b, blk)| {
                let taken = match &blk.term {
                    Term::Branch(_, t, e) | Term::BranchCmp(_, t, e) => {
                        let (x, y) = (est.get(*t as usize).copied().unwrap_or(0.0), est.get(*e as usize).copied().unwrap_or(0.0));
                        (x + y > 0.0).then(|| 100.0 * x / (x + y))
                    }
                    _ => None,
                };
                PgoBlockInfo { block_id: b as u32, count: est[b], rel_freq: if top > 0.0 { est[b] / top } else { 0.0 }, loop_depth: depth[b], branch_taken_pct: taken }
            })
            .collect()
    }

    /// The RIR with its block table in front.
    pub fn rir_with_pgo(f: &Func, blocks: &[PgoBlockInfo]) -> String {
        let mut s = String::from("block profile (count, share of the hottest block, loop depth, first branch target taken):\n");
        for b in blocks {
            s += &format!("  b{}: count={:.0} rel={:.4} depth={}", b.block_id, b.count, b.rel_freq, b.loop_depth);
            if let Some(t) = b.branch_taken_pct {
                s += &format!(" taken={:.1}%", t);
            }
            s.push('\n');
        }
        s += "RIR:\n";
        s += &f.dump();
        s
    }

    /// Machine code `code` (mapped at `addr`) as Relax's decoder spells it.
    pub fn disasm(code: &[u8], addr: u64) -> String {
        relax_backend::asm::dis::decode(relax_backend::asm::Arch::host(), code, addr)
            .iter()
            .map(|i| format!("  {:#06x}: {}\n", i.off, i.text()))
            .collect()
    }

    /// Profile the same input used for A/B timing. Branch bias and spill counts
    /// suggest where to look, without claiming to measure hardware events.
    pub fn profile(&mut self, ns_per_call: f64, elements_per_call: f64, bytes_per_call: f64) {
        let spills = self.remarks.iter().filter(|s| s.starts_with("spill:")).count();
        let split = self.pgo_blocks.iter().filter(|b| {
            b.rel_freq >= 0.1 && b.branch_taken_pct.is_some_and(|p| (25.0..=75.0).contains(&p))
        }).count();
        let bottleneck = if spills > 0 {
            format!("register pressure ({} spilled values), check stack traffic before unrolling", spills)
        } else if split > 0 {
            format!("{} hot branches with weak bias, consider conditional selects", split)
        } else if self.pgo_blocks.iter().any(|b| b.loop_depth > 0) {
            "check loop-carried dependencies and load throughput in the hot loop".to_string()
        } else {
            format!("straight-line latency or branch overhead ({} static instructions)", self.o3_disasm.lines().count())
        };
        self.baseline = Some(BaselineProfile {
            ns_per_call,
            ns_per_elem: (elements_per_call > 0.0).then(|| ns_per_call / elements_per_call),
            bytes_per_call,
            bottleneck,
        });
    }

    /// The prompt including all previous attempts at this function.
    pub fn render_prompt(&self, feedback: Option<&VerifyFailure>) -> String {
        let arch = &self.cpu.arch;
        let (syntax, examples) = if arch == "aarch64" {
            ("AArch64 (ARM64). Leave x18 and x30 alone in a leaf", ARM64_EXAMPLES)
        } else {
            ("x86-64 Intel syntax, destination first, no `%` register prefixes, EVEX or explicit rsp access in a leaf", X64_EXAMPLES)
        };
        let mut s = String::new();
        s += "You are the Tier-4 superoptimiser of Relax, a Rust JIT. Write a faster drop-in replacement for one hot function, \
              in native machine assembly for this exact CPU. Your code is assembled by Relax's own assembler, then checked by \
              differential execution against the current code on boundary values and fuzz inputs, with buffers \
              between inaccessible guard pages and poisoned callee-saved registers, then timed. Preserve exact results \
              subject to the float policy below.\n\n";
        s += &format!("## Function\n`{}` (canonical path `{}`), {} hot calls seen.\n\n```rust\n{}\n```\n\n", self.fn_name, self.canonical_fn, self.hot_calls, self.rust_source.trim_end());
        s += &format!("## Target\narch: {}\nCPU features: {}\nfloat policy: {}\n\n", arch, self.cpu.canonical(), match self.float_policy {
            FloatPolicy::ExactIeee => "exact IEEE-754: results must be bit-identical (no reassociation, no FMA contraction)".to_string(),
            FloatPolicy::FastMath { max_ulp } => format!("FastMath allows finite float results to differ by up to {} ULP", max_ulp),
        });
        s += &self.microarch.describe();
        if let Some(p) = &self.baseline {
            s += &format!("\n## Baseline profile\n{}", p.describe(&self.microarch));
        }
        s.push('\n');
        s += &format!("## ABI contract\n{}\n", self.abi.describe());
        if !self.remarks.is_empty() {
            s += "## Optimisation remarks\n";
            for r in &self.remarks {
                s += &format!("- {}\n", r);
            }
            s.push('\n');
        }
        s += &format!("## Current O3 code (Relax disassembly)\n```\n{}```\n\n", self.o3_disasm);
        s += &format!("## PGO-annotated RIR\n```\n{}\n```\n\n", self.rir_pgo.trim_end());
        if !self.attempts.is_empty() {
            s += "## Attempt ledger\nAvoid repeating failed or slower strategies.\n";
            for attempt in &self.attempts {
                s += &format!("- Round {} {}", attempt.round, attempt.outcome);
                if let Some(x) = attempt.speedup_x {
                    s += &format!(" {:.3}x", x);
                }
                if let Some(ns) = attempt.ns {
                    s += &format!(" {:.3} ns/call", ns);
                }
                s += &format!(" — {}\n", attempt.note);
            }
            s.push('\n');
        }
        if let Some(f) = feedback {
            s += &format!("## Your previous candidate was refused\n{}\nCorrect this failure in your next attempt.\n\n", f);
        }
        if let Some(best) = &self.best_asm {
            s += &format!("## Fastest verified candidate\nPush further toward the roofline while preserving correctness.\n```asm\n{}\n```\n\n", best.trim_end());
        }
        s += &format!(
            "## Relax assembler dialect\n{}.\nUse one statement per line, // comments and numeric local labels (1b backward, 2f forward).\n\
             Syntax examples only, with a vector count as the second argument\n```asm\n{}```\n\n",
            syntax, examples
        );
        s += "## Output rules\n- First return one fenced `asm` block for the body only. Entry is the first instruction.\n\
              - Materialise constants in registers. Omit directives, macros, raw bytes and literal pools.\n\
              - Branch only to local instructions. Use only direct calls to allowed `@SYM_n` placeholders. Return with plain `ret`.\n\
              - No system calls, privileged, trap or breakpoint instructions. Preserve callee-saved registers and stack pointer.\n\
              - Handle every length including zero and partial vectors. Never access beyond either end of a buffer.\n";
        s += super::rules::PROMPT;
        s
    }
}

const ARM64_EXAMPLES: &str = "movi v0.2d, #0
cbz x1, 2f
1:
ldr q1, [x0], #16
add v0.4s, v0.4s, v1.4s
subs x1, x1, #1
b.ne 1b
2:
ret
";

const X64_EXAMPLES: &str = "pxor xmm0, xmm0
test rsi, rsi
jz 2f
1:
movdqu xmm1, xmmword ptr [rdi]
paddd xmm0, xmm1
add rdi, 16
sub rsi, 1
jnz 1b
2:
ret
";

const ASM_TAGS: [&str; 10] = ["asm", "s", "assembly", "aarch64", "arm64", "x86_64", "x86", "nasm", "gas", "armasm"];

pub(super) fn fenced_blocks(llm_response: &str) -> Result<Vec<(String, String)>, String> {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut lines = llm_response.lines();
    while let Some(l) = lines.next() {
        let t = l.trim_start();
        let Some(tag) = t.strip_prefix("```") else { continue };
        let tag = tag.trim().to_ascii_lowercase();
        let mut body = String::new();
        let mut closed = false;
        for l in lines.by_ref() {
            if l.trim_start().starts_with("```") {
                closed = true;
                break;
            }
            body += l;
            body.push('\n');
        }
        if !closed {
            // A truncated optional rule must not discard an already complete kernel.
            if blocks.iter().any(|(t, _)| ASM_TAGS.contains(&t.as_str())) {
                break;
            }
            return Err("an unterminated code block".to_string());
        }
        blocks.push((tag, body));
    }
    Ok(blocks)
}

/// The first block tagged as assembly, or the only block if its tag is unspecified.
pub fn extract_asm_block(llm_response: &str) -> Result<String, String> {
    let mut blocks = fenced_blocks(llm_response)?;
    if let Some(i) = blocks.iter().position(|(t, _)| ASM_TAGS.contains(&t.as_str())) {
        return Ok(blocks.swap_remove(i).1);
    }
    blocks.retain(|(tag, _)| !matches!(tag.as_str(), "rule" | "json"));
    match blocks.len() {
        1 => Ok(blocks.remove(0).1),
        0 => Err("no fenced code block in the answer".to_string()),
        _ => Err("several code blocks and none tagged as assembly".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::key::{AbiClass, Elem};
    use relax_backend::asm::{self, Format, Kind, Piece, TargetArch};

    #[test]
    fn prompt_examples_assemble_on_both_targets() {
        for (arch, src) in [(TargetArch::Arm64, ARM64_EXAMPLES), (TargetArch::X64, X64_EXAMPLES)] {
            for format in [Format::MachO, Format::Elf] {
                let out = asm::assemble(arch, format, Kind::Global, &[Piece::Text(src.into())], &[], false).unwrap();
                assert!(out.sections.iter().any(|s| s.exec && !s.bytes.is_empty()));
                assert!(out.fixups.is_empty(), "the numeric labels must resolve locally");
            }
        }
        let host = if cfg!(target_arch = "aarch64") { ARM64_EXAMPLES } else { X64_EXAMPLES };
        super::super::assemble_source(host, &[]).expect("syntax examples must pass the host's byte policy");
    }

    #[test]
    fn prompt_profiles_the_timed_input_and_describes_the_host_contract() {
        let cpu = CpuFeatures::host();
        let microarch = MicroarchCard::host(&cpu);
        assert!(microarch.l1_load_bytes_per_cycle() > 0 && microarch.l1d_kib > 0 && microarch.line_bytes > 0);
        let abi = AbiContract::host(&[
            ("xs", "&mut [u32]", AbiClass::Buf { elem: Elem::U32, mutable: true }),
            ("n", "usize", AbiClass::LenOf(0)),
        ], None, vec![]).unwrap();
        let mut d = OptDossier {
            fn_name: "clear".into(), canonical_fn: "demo::clear".into(), rust_source: String::new(), orig_source_hash: 0,
            rir_pgo: String::new(), pgo_blocks: vec![], o3_disasm: String::new(), remarks: vec!["spill: live value".into()],
            abi, cpu, microarch, baseline: None, attempts: vec![], best_asm: None, hot_calls: 100,
            float_policy: FloatPolicy::FastMath { max_ulp: 2 }, baseline_rir: None,
        };
        d.profile(32.0, 64.0, 256.0);
        let prompt = d.render_prompt(None);
        for needle in [
            d.microarch.family, "vector pipes", "L1D", "noalias", "FastMath", "2 ULP", "32.000 ns/call", "0.5000 ns/elem",
            "L1 load roofline", "register pressure", "Relax assembler dialect", super::super::rules::PROMPT,
            if cfg!(target_arch = "aarch64") { ARM64_EXAMPLES } else { X64_EXAMPLES },
        ] {
            assert!(prompt.contains(needle), "missing {needle}");
        }
        d.profile(1.0, 0.0, 0.0);
        assert!(!d.render_prompt(None).contains("ns/elem"));
    }

    #[test]
    fn broken_optional_rule_does_not_discard_assembly() {
        let answer = "```asm\nret\n```\n```json\n{";
        assert_eq!(extract_asm_block(answer).unwrap(), "ret\n");
        assert!(extract_asm_block("```rule\n{}\n```").is_err());
    }
}
