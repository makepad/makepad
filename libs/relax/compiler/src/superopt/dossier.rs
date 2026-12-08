//! What the oracle is told about a hot fn: everything Relax knows of it, rendered as one
//! deterministic prompt, and how its answer is read back.
//!
//! The dossier holds the Rust source, the canonical path, the PGO-annotated RIR (block
//! execution counts, frequencies relative to the hottest block, loop depths, branch ratios),
//! the current O3 machine code disassembled by Relax's own decoder, the optimisation remarks,
//! the ABI contract (registers, callee-saved set, layouts, the only symbols it may name), the
//! host CPU features and the float policy. The prompt asks for one fenced assembly block.

use super::key::{AbiContract, CpuFeatures, FloatPolicy};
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
#[derive(Clone, Debug)]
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
    pub hot_calls: u64,
    pub float_policy: FloatPolicy,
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

    /// The prompt (with the last round's refusal, when there was one).
    pub fn render_prompt(&self, feedback: Option<&VerifyFailure>) -> String {
        let arch = &self.cpu.arch;
        let syntax = if arch == "aarch64" { "AArch64 (ARM64) assembly, LLVM syntax" } else { "x86-64 assembly, Intel syntax (no `%` registers)" };
        let mut s = String::new();
        s += "You are the Tier-4 superoptimiser of Relax, a Rust JIT. Write a faster drop-in replacement for one hot function, \
              in native machine assembly for this exact CPU. Your code is assembled by Relax's own assembler, then checked by \
              differential execution against the current code on boundary values and thousands of fuzz inputs, with buffers \
              between inaccessible guard pages and poisoned callee-saved registers, then timed. Only a candidate that is bit-exact \
              and faster is used.\n\n";
        s += &format!("## Function\n`{}` (canonical path `{}`), {} hot calls seen.\n\n```rust\n{}\n```\n\n", self.fn_name, self.canonical_fn, self.hot_calls, self.rust_source.trim_end());
        s += &format!("## Target\narch: {}\nCPU features: {}\nfloat policy: {}\n\n", arch, self.cpu.canonical(), match self.float_policy {
            FloatPolicy::ExactIeee => "exact IEEE-754: results must be bit-identical (no reassociation, no FMA contraction)".to_string(),
            FloatPolicy::FastMath { max_ulp } => format!("fast math: float results may differ by up to {} ulp", max_ulp),
        });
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
        if let Some(f) = feedback {
            s += &format!("## Your previous candidate was refused\n{}\nFix exactly this problem; keep everything else that was right.\n\n", f);
        }
        s += &format!(
            "## Output rules\n- Answer with ONE fenced code block tagged `asm` holding {} for the function body only: its entry is the first instruction.\n\
             - No directives that make sections or data other than code; constants go after the last instruction.\n\
             - Name no symbol except the contract's `@SYM_n` placeholders. No system calls, privileged, trap or breakpoint instructions, no indirect calls.\n\
             - Keep the calling convention: preserve every callee-saved register and the stack pointer; return as the contract says.\n\
             - Handle every input length exactly, including 0 and lengths that are not a multiple of the vector width; never read or write past either end of a buffer.\n",
            syntax
        );
        s
    }
}

/// The assembly in an oracle's answer: the first fenced block tagged as assembly (`asm`, `s`,
/// `assembly`, `aarch64`, `arm64`, `x86_64`, `x86`, `nasm`, `gas`), else the only fenced block.
pub fn extract_asm_block(llm_response: &str) -> Result<String, String> {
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
            return Err("an unterminated code block".to_string());
        }
        blocks.push((tag, body));
    }
    const ASM_TAGS: [&str; 10] = ["asm", "s", "assembly", "aarch64", "arm64", "x86_64", "x86", "nasm", "gas", "armasm"];
    if let Some((_, b)) = blocks.iter().find(|(t, _)| ASM_TAGS.contains(&t.as_str())) {
        return Ok(b.clone());
    }
    match blocks.len() {
        1 => Ok(blocks.remove(0).1),
        0 => Err("no fenced code block in the answer".to_string()),
        _ => Err("several code blocks and none tagged as assembly".to_string()),
    }
}
