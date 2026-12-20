//! The gates a candidate passes before it may replace a fn's code.
//!
//! 1. Static ([`assemble_source`]): Relax's own assembler takes the text (`@SYM_n` placeholders
//!    become symbol operands of the contract's table); refused are syntax errors, privileged /
//!    trapping / system-call instructions, indirect calls, data sections, symbols outside the
//!    table, labels it does not define and code over the size bound.
//! 2. Differential execution ([`verify_and_bench_candidate`]): the baseline and the candidate
//!    run every case (captured inputs, type-driven boundary values with odd buffer lengths,
//!    seeded fuzz) in the hardware sandbox (`exec.rs`): poisoned callee-saved registers, buffers
//!    against guard pages on both sides, faults caught. Results and written buffers must match
//!    bit for bit (or within `max_ulp` under `FloatPolicy::FastMath`).
//! 2.5. Symbolic ([`relax_backend::bv::verify_native_against_rir`]), with the baseline's RIR and
//!    exact-IEEE floats: the candidate's machine code proved equal to the RIR for every input
//!    (`VerifyLevel::FullSymbolic`) or every slice up to a length (`BoundedSymbolic`); a
//!    counterexample refuses it, a proof that gives up leaves it fuzzed only (`FuzzOnly`), or
//!    refuses it under `VerifyConfig::require_symbolic`.
//! 3. Speed: interleaved A/B timing on the largest case; the candidate must be `min_speedup`
//!    times faster.
//!
//! Gate 4 (the swap) is the JIT hook's (`super::jit_link`); the repair loop is `driver.rs`'s.

use super::exec;
use super::hard_cache::VerifyLevel;
use super::key::{AbiClass, AbiContract, Elem, FloatPolicy, StableSymRef};
use relax_backend::asm::{self, FixKind};
use relax_backend::rir::Func;

/// A symbol field of assembled code: at `at`, of `kind`, the address of table symbol `sym` + `addend`.
#[derive(Clone, PartialEq, Debug)]
pub struct SymFixup {
    pub at: u32,
    pub kind: FixKind,
    pub sym: u32,
    pub addend: i64,
}

/// Assembled candidate code: its bytes (entry at offset 0) and its symbol fields.
#[derive(Clone, PartialEq, Debug)]
pub struct Assembled {
    pub code: Vec<u8>,
    pub fixups: Vec<SymFixup>,
}

impl Assembled {
    /// Fills the symbol fields for code placed at `base`, the table's symbols at `addrs`.
    pub fn patch(&self, b: &mut [u8], base: u64, addrs: &[u64]) -> Result<(), String> {
        for f in &self.fixups {
            let target = *addrs.get(f.sym as usize).ok_or_else(|| format!("no address for symbol {}", f.sym))? as i64 + f.addend;
            asm::patch(b, f.at as usize, f.kind, target, base as i64 + f.at as i64)?;
        }
        Ok(())
    }
}

/// Why a candidate was refused: what the oracle is told in the next round.
#[derive(Clone, PartialEq, Debug)]
pub enum VerifyFailure {
    AssembleError(String),
    StaticPolicyViolation(String),
    /// the candidate faulted (`pc_offset`: into its code; None: outside it)
    Timeout { case_idx: usize },
    HardwareFault { case_idx: usize, signal: i32, pc_offset: Option<u64>, fault_addr: u64 },
    CalleeSavedClobbered { reg: String, expected: u64, actual: u64 },
    OutputMismatch { case_idx: usize, input_desc: String, expected_hex: String, actual_hex: String },
    SpeedupTooLow { baseline_ns: f64, opt_ns: f64, speedup_x: f64, required_x: f64 },
    /// the baseline itself faulted or broke the contract on a case (the case is not valid input)
    BaselineFault { case_idx: usize, detail: String },
    /// Gate 2.5 found inputs on which the candidate differs from the baseline's RIR (`input_desc`
    /// names the slice length `n` and the elements), or an access outside a buffer (`oob_detail`)
    SymbolicCounterexample { input_desc: String, expected_hex: String, actual_hex: String, oob_detail: Option<String> },
    /// Gate 2.5 could not decide, and a proof is required
    SymbolicUnknown(&'static str),
    /// the oracle gave no answer
    Oracle(String),
    /// this host cannot run the gates (not a fault of the candidate)
    Unsupported(String),
}

fn sig_name(s: i32) -> &'static str {
    match s {
        4 => "SIGILL",
        8 => "SIGFPE",
        11 => "SIGSEGV",
        7 | 10 => "SIGBUS",
        _ => "signal",
    }
}

impl std::fmt::Display for VerifyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyFailure::AssembleError(m) => write!(f, "the assembler refused the code: {}", m),
            VerifyFailure::StaticPolicyViolation(m) => write!(f, "static policy: {}", m),
            VerifyFailure::Timeout { case_idx } => write!(f, "timeout on case {} (check loop bounds and progress)", case_idx),
            VerifyFailure::HardwareFault { case_idx, signal, pc_offset, fault_addr } => write!(
                f,
                "hardware fault on case {}: {} ({}) at {}, data address {:#x} (reads and writes past either end of a buffer hit a guard page)",
                case_idx,
                sig_name(*signal),
                signal,
                pc_offset.map_or("a pc outside the candidate".to_string(), |o| format!("code offset {:#x}", o)),
                fault_addr
            ),
            VerifyFailure::CalleeSavedClobbered { reg, expected, actual } => write!(f, "callee-saved register {} not preserved: held {:#018x} at the call, {:#018x} on return", reg, expected, actual),
            VerifyFailure::OutputMismatch { case_idx, input_desc, expected_hex, actual_hex } => {
                write!(f, "wrong output on case {} ({}): expected {}, got {}", case_idx, input_desc, expected_hex, actual_hex)
            }
            VerifyFailure::SpeedupTooLow { baseline_ns, opt_ns, speedup_x, required_x } => {
                write!(f, "too slow: {:.1} ns per call against the baseline's {:.1} ns ({:.3}x, {:.2}x required)", opt_ns, baseline_ns, speedup_x, required_x)
            }
            VerifyFailure::BaselineFault { case_idx, detail } => write!(f, "the baseline itself failed on case {}: {}", case_idx, detail),
            VerifyFailure::SymbolicCounterexample { input_desc, expected_hex, actual_hex, oob_detail } => {
                write!(f, "proved wrong against the baseline's RIR on {}: expected {}, got {}", input_desc, expected_hex, actual_hex)?;
                match oob_detail {
                    Some(o) => write!(f, "; out of bounds: {}", o),
                    None => Ok(()),
                }
            }
            VerifyFailure::SymbolicUnknown(why) => write!(f, "no proof against the baseline's RIR ({}), and one is required", why),
            VerifyFailure::Oracle(m) => write!(f, "oracle: {}", m),
            VerifyFailure::Unsupported(m) => write!(f, "unsupported: {}", m),
        }
    }
}

/// Instructions no candidate may contain: system calls, privileged and trapping instructions,
/// port I/O, waits.
#[cfg(target_arch = "aarch64")]
const FORBIDDEN: &[&str] = &["svc", "hvc", "smc", "brk", "hlt", "udf", "eret", "drps", "dcps1", "dcps2", "dcps3", "msr", "sys", "sysl", "wfi", "wfe"];
#[cfg(not(target_arch = "aarch64"))]
const FORBIDDEN: &[&str] = &[
    "syscall", "sysenter", "sysexit", "sysret", "int", "int1", "int3", "into", "icebp", "hlt", "cli", "sti", "ud0", "ud1", "ud2", "in", "out", "ins", "insb", "insw", "insd", "outs", "outsb", "outsw", "outsd",
    "iret", "iretd", "iretq", "lgdt", "lidt", "lldt", "ltr", "wrmsr", "rdmsr", "swapgs", "invd", "wbinvd", "invlpg", "clts", "lmsw",
];

/// The bound on a candidate's code.
pub const MAX_CODE_BYTES: usize = 64 * 1024;

/// The first word of each statement of `src` (labels and comments skipped), lowercase.
fn mnemonics(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (ln, line) in src.lines().enumerate() {
        let mut l = line;
        for c in ["//", ";", "#"] {
            // (`#` starts an x86 comment, but is an arm64 immediate prefix)
            if c == "#" && cfg!(target_arch = "aarch64") {
                continue;
            }
            if let Some(i) = l.find(c) {
                l = &l[..i];
            }
        }
        let mut rest = l.trim();
        while let Some((head, tail)) = rest.split_once(':') {
            if head.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '$') && !head.trim().is_empty() {
                rest = tail.trim();
            } else {
                break;
            }
        }
        if let Some(w) = rest.split_whitespace().next() {
            if !w.starts_with('.') {
                out.push((ln + 1, w.to_ascii_lowercase()));
            }
        }
    }
    out
}

/// Gate 1: the candidate text assembled, checked against the static policy.
pub fn assemble_source(src: &str, syms: &[StableSymRef]) -> Result<Assembled, VerifyFailure> {
    // `@SYM_n` -> operand n (a symbol of the table)
    let mut pieces: Vec<asm::Piece> = Vec::new();
    let mut text = String::new();
    let mut rest = src;
    while let Some(i) = rest.find("@SYM_") {
        text += &rest[..i];
        let digits: String = rest[i + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
        let n: usize = digits.parse().map_err(|_| VerifyFailure::StaticPolicyViolation("`@SYM_` without a symbol number".to_string()))?;
        if n >= syms.len() {
            return Err(VerifyFailure::StaticPolicyViolation(format!("unauthorized symbol @SYM_{} (the contract allows {} symbol(s))", n, syms.len())));
        }
        if !text.is_empty() {
            pieces.push(asm::Piece::Text(std::mem::take(&mut text)));
        }
        pieces.push(asm::Piece::Op(n as u32, None));
        rest = &rest[i + 5 + digits.len()..];
    }
    text += rest;
    if !text.is_empty() {
        pieces.push(asm::Piece::Text(text));
    }
    for (ln, m) in mnemonics(src) {
        if FORBIDDEN.contains(&m.as_str()) {
            return Err(VerifyFailure::StaticPolicyViolation(format!("forbidden instruction `{}` on line {}", m, ln)));
        }
    }
    let args: Vec<asm::Arg> = syms.iter().map(|s| asm::Arg::Sym(asm::SymRef::Name(s.symbol_name.clone()))).collect();
    let out = asm::assemble(asm::Arch::host(), asm::Format::host(), asm::Kind::Global, &pieces, &args, false).map_err(|e| VerifyFailure::AssembleError(e.to_string()))?;
    let mut text_sec = None;
    for (i, s) in out.sections.iter().enumerate() {
        if s.bytes.is_empty() {
            continue;
        }
        if !s.exec {
            return Err(VerifyFailure::StaticPolicyViolation(format!("data section `{}`", s.name)));
        }
        if text_sec.is_some() {
            return Err(VerifyFailure::StaticPolicyViolation("more than one code section".to_string()));
        }
        text_sec = Some(i);
    }
    let Some(ti) = text_sec else { return Err(VerifyFailure::StaticPolicyViolation("no code".to_string())) };
    let code = out.sections[ti].bytes.clone();
    if code.len() > MAX_CODE_BYTES {
        return Err(VerifyFailure::StaticPolicyViolation(format!("{} bytes of code (the bound is {})", code.len(), MAX_CODE_BYTES)));
    }
    let mut fixups = Vec::new();
    for f in &out.fixups {
        if f.section as usize != ti {
            return Err(VerifyFailure::StaticPolicyViolation("a fixup outside the code section".to_string()));
        }
        match &f.target {
            asm::Value::Sym(asm::SymRef::Name(n), add) => match syms.iter().position(|s| &s.symbol_name == n) {
                Some(k) => fixups.push(SymFixup { at: f.at, kind: f.kind, sym: k as u32, addend: *add }),
                None => return Err(VerifyFailure::StaticPolicyViolation(format!("unauthorized symbol `{}` (only the contract's @SYM_n may be named)", n))),
            },
            asm::Value::Label(l, _) => return Err(VerifyFailure::StaticPolicyViolation(format!("label {:?} is used but not defined in the code", l))),
            other => return Err(VerifyFailure::StaticPolicyViolation(format!("unsupported relocation target {:?}", other))),
        }
    }
    let assembled = Assembled { code, fixups };
    super::decode::check(&assembled, syms).map_err(VerifyFailure::StaticPolicyViolation)?;
    Ok(assembled)
}

// ---------------------------------------------------------------- test cases

/// One argument of a case (a buffer's bytes; a length is an `Int`).
#[derive(Clone, PartialEq, Debug)]
pub enum VerifyArg {
    Int(u64),
    F32(f32),
    F64(f64),
    Buf(Vec<u8>),
    /// Reuse an earlier shared buffer, including its address.
    Alias(usize),
}

#[derive(Clone, PartialEq, Debug)]
pub struct TestCase {
    pub args: Vec<VerifyArg>,
}

/// A deterministic generator (SplitMix64).
pub struct Prng(u64);

impl Prng {
    pub fn new(seed: u64) -> Prng {
        Prng(seed)
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
}

/// Buffer lengths every candidate meets (elements): empty, odd, around every vector width.
pub const EDGE_LENS: [usize; 74] = {
    let mut lens = [0; 74];
    let mut i = 0;
    while i <= 64 { lens[i] = i; i += 1; }
    let more = [65, 127, 128, 129, 255, 256, 257, 1024, 4096];
    while i < lens.len() { lens[i] = more[i - 65]; i += 1; }
    lens
};

/// Fill exactly n bytes without ever splitting a codepoint. Vary both the prefix
/// and the width of the final codepoint near SIMD and page boundaries.
fn utf8_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(n);
    let corpus = ["a", "é", "界", "🦀", "aé界🦀", "\0"];
    let unit = corpus[seed as usize % corpus.len()].as_bytes();
    b.resize(n % unit.len(), b'x');
    while b.len() < n { b.extend_from_slice(unit); }
    b
}

fn int_of(v: i128, bits: u8, signed: bool) -> u64 {
    let b = bits.clamp(1, 64) as u32;
    let m = if b == 64 { u64::MAX } else { (1u64 << b) - 1 };
    let x = (v as u64) & m;
    if signed && b < 64 && x >> (b - 1) & 1 == 1 {
        x | !m
    } else {
        x
    }
}

fn int_edges(bits: u8, signed: bool, range: Option<(i64, i64)>) -> Vec<i128> {
    if let Some((lo, hi)) = range {
        let (lo, hi) = (lo as i128, hi as i128);
        let mut v = vec![lo, hi, lo + 1, hi - 1, 0, 1, -1, 2, 7, 16, 17];
        v.retain(|x| *x >= lo && *x <= hi);
        return v;
    }
    let b = bits.clamp(1, 64) as u32;
    if signed {
        let max = (1i128 << (b - 1)) - 1;
        vec![0, 1, -1, -max - 1, max, -max, max - 1, 2]
    } else {
        let max = (1i128 << b) - 1;
        vec![0, 1, max, max - 1, 1i128 << (b - 1), 2, 7, 17]
    }
}

fn f64_edges() -> [f64; 12] {
    [0.0, -0.0, 1.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MIN_POSITIVE, f64::MAX, f64::MIN, 0.5, 4.9e-324]
}

fn f32_edges() -> [f32; 12] {
    [0.0, -0.0, 1.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MIN_POSITIVE, f32::MAX, f32::MIN, 0.5, 1.0e-45]
}

fn elem_bytes(e: Elem, pick: &mut dyn FnMut() -> (bool, u64)) -> Vec<u8> {
    let (edge, r) = pick();
    let v: u64 = if edge {
        match e {
            Elem::F32 => f32_edges()[(r % 12) as usize].to_bits() as u64,
            Elem::F64 => f64_edges()[(r % 12) as usize].to_bits(),
            _ => {
                let signed = matches!(e, Elem::I8 | Elem::I16 | Elem::I32 | Elem::I64);
                let ed = int_edges((e.size() * 8) as u8, signed, None);
                int_of(ed[(r as usize) % ed.len()], (e.size() * 8) as u8, signed)
            }
        }
    } else {
        match e {
            Elem::F32 => (((r % 2_000_001) as f32 - 1_000_000.0) / 997.0).to_bits() as u64,
            Elem::F64 => (((r % 2_000_000_001) as f64 - 1e9) / 9973.0).to_bits(),
            _ => r,
        }
    };
    v.to_le_bytes()[..e.size()].to_vec()
}

/// The element count of each `Buf` parameter: the one its `LenOf` gives, else the first counted one's.
fn buf_lens(abi: &AbiContract, len_pick: &mut dyn FnMut(usize) -> usize) -> Vec<usize> {
    let mut lens = vec![0usize; abi.params.len()];
    let counted: Vec<usize> = abi.params.iter().filter_map(|p| if let AbiClass::LenOf(b) = p.class { Some(b as usize) } else { None }).collect();
    for &b in &counted {
        lens[b] = len_pick(b);
    }
    let shared = counted.first().map(|&b| lens[b]).unwrap_or(1);
    for (i, p) in abi.params.iter().enumerate() {
        if matches!(p.class, AbiClass::Buf { .. }) && !counted.contains(&i) {
            lens[i] = shared;
        }
    }
    lens
}

/// The case generator's input for one parameter set: `edge` picks boundary values, `k` which.
fn make_case(abi: &AbiContract, rng: &mut Prng, edge: Option<usize>, max_len: usize) -> TestCase {
    let lens = buf_lens(abi, &mut |b| match edge {
        Some(k) => EDGE_LENS[(k + b) % EDGE_LENS.len()],
        None => rng.below(max_len as u64 + 1) as usize,
    });
    let mut args = Vec::with_capacity(abi.params.len());
    for (i, p) in abi.params.iter().enumerate() {
        let k = edge.map(|k| k + i);
        args.push(match &p.class {
            AbiClass::Int { .. } if p.rust_ty == "bool" => VerifyArg::Int(k.map_or_else(|| rng.below(2), |k| (k % 2) as u64)),
            AbiClass::Int { .. } if p.rust_ty == "char" => {
                let v = k.map_or_else(|| rng.below(0x110000) as u32, |k| [0, 1, 127, 0xd7ff, 0xe000, 0x10ffff][k % 6]);
                VerifyArg::Int(char::from_u32(v).unwrap_or('�') as u64)
            }
            AbiClass::Int { bits, signed } => {
                let ed = int_edges(*bits, *signed, p.range);
                let v = match (k, p.range) {
                    (Some(k), _) => ed[k % ed.len()],
                    (None, Some((lo, hi))) => lo as i128 + rng.below((hi as i128 - lo as i128 + 1).min(u64::MAX as i128) as u64) as i128,
                    (None, None) if rng.below(4) == 0 => rng.below(64) as i128,
                    (None, None) => rng.next() as i128,
                };
                VerifyArg::Int(int_of(v, *bits, *signed))
            }
            AbiClass::F32 => VerifyArg::F32(match k {
                Some(k) => f32_edges()[k % 12],
                None => ((rng.below(2_000_001) as f32) - 1_000_000.0) / 977.0,
            }),
            AbiClass::F64 => VerifyArg::F64(match k {
                Some(k) => f64_edges()[k % 12],
                None => ((rng.below(2_000_000_001) as f64) - 1e9) / 9967.0,
            }),
            AbiClass::Buf { .. } if p.is_str => VerifyArg::Buf(utf8_bytes(lens[i], k.map_or_else(|| rng.next(), |k| k as u64))),
            AbiClass::Buf { elem, .. } => {
                let mut b = Vec::with_capacity(lens[i] * elem.size());
                for _ in 0..lens[i] {
                    let mut pick = || match edge {
                        Some(_) => (rng.below(3) == 0, rng.next()),
                        None => (rng.below(16) == 0, rng.next()),
                    };
                    b.extend(elem_bytes(*elem, &mut pick));
                }
                VerifyArg::Buf(b)
            }
            AbiClass::LenOf(b) => VerifyArg::Int(lens[*b as usize] as u64),
            AbiClass::Opaque => VerifyArg::Int(0),
        });
    }
    TestCase { args }
}

/// Gives every buffer of `c` `len` random elements.
fn set_lens(abi: &AbiContract, c: &mut TestCase, rng: &mut Prng, len: usize) {
    let lens = buf_lens(abi, &mut |_| len);
    for (i, p) in abi.params.iter().enumerate() {
        match p.class {
            AbiClass::Buf { .. } if p.is_str => c.args[i] = VerifyArg::Buf(utf8_bytes(lens[i], rng.next())),
            AbiClass::Buf { elem, .. } => {
                let mut b = Vec::with_capacity(lens[i] * elem.size());
                for _ in 0..lens[i] {
                    b.extend(elem_bytes(elem, &mut || (false, rng.next())));
                }
                c.args[i] = VerifyArg::Buf(b);
            }
            AbiClass::LenOf(b) => c.args[i] = VerifyArg::Int(lens[b as usize] as u64),
            _ => {}
        }
    }
}

/// The cases a candidate runs: `captured` (real calls), then one boundary case per edge buffer
/// length (each scalar at a boundary value; with several counted buffers, also one with all of
/// them that long), then `fuzz` seeded random ones (buffers up to 257
/// elements), and one large case for the timing.
pub fn generate_cases(abi: &AbiContract, captured: &[TestCase], fuzz: u32, seed: u64) -> Vec<TestCase> {
    let mut rng = Prng::new(seed);
    let mut out: Vec<TestCase> = captured.to_vec();
    let lengths = if abi.params.iter().any(|p| matches!(p.class, AbiClass::LenOf(_))) { EDGE_LENS.len() } else { 1 };
    let n_edge = lengths.max(abi.params.iter().map(|p| if let AbiClass::Int { bits, signed } = p.class { int_edges(bits, signed, p.range).len() } else { 12 }).max().unwrap_or(1));
    for k in 0..n_edge {
        out.push(make_case(abi, &mut rng, Some(k), 0));
    }
    // (the lengths above differ between buffers, and random ones rarely meet: two slices of one
    // length are what a zip or a dot product is mostly called with)
    if abi.params.iter().filter(|p| matches!(p.class, AbiClass::LenOf(_))).count() > 1 {
        for (k, &len) in EDGE_LENS.iter().enumerate() {
            let mut c = make_case(abi, &mut rng, Some(k), 0);
            set_lens(abi, &mut c, &mut rng, len);
            out.push(c);
        }
    }
    // Equal byte spans can be shared even for slices of different element widths.
    for (i, p) in abi.params.iter().enumerate() {
        let AbiClass::Buf { mutable: false, .. } = p.class else { continue };
        for (j, q) in abi.params[..i].iter().enumerate() {
            let AbiClass::Buf { mutable: false, .. } = q.class else { continue };
            let mut c = make_case(abi, &mut rng, Some(1), 0);
            c.args[j] = VerifyArg::Buf(utf8_bytes(64, 4));
            c.args[i] = VerifyArg::Alias(j);
            for (par, arg) in abi.params.iter().zip(&mut c.args) {
                if let AbiClass::LenOf(b) = par.class {
                    let b = b as usize;
                    if b == i || b == j {
                        if let AbiClass::Buf { elem, .. } = abi.params[b].class {
                            *arg = VerifyArg::Int((64 / elem.size()) as u64);
                        }
                    }
                }
            }
            out.push(c);
        }
    }
    for _ in 0..fuzz {
        out.push(make_case(abi, &mut rng, None, 257));
    }
    if abi.params.iter().any(|p| matches!(p.class, AbiClass::Buf { .. })) {
        let mut c = make_case(abi, &mut rng, None, 0);
        set_lens(abi, &mut c, &mut rng, 4096);
        out.push(c);
    }
    out
}

/// A case as a mismatch report names it (`n=17, xs=[17 x u32: 0x01 ..]`).
pub fn describe_case(abi: &AbiContract, c: &TestCase) -> String {
    let mut parts = Vec::new();
    for (p, a) in abi.params.iter().zip(&c.args) {
        let v = match a {
            VerifyArg::Int(v) => match p.class {
                AbiClass::Int { signed: true, .. } => format!("{}", *v as i64),
                _ => format!("{}", v),
            },
            VerifyArg::F32(v) => format!("{:?}", v),
            VerifyArg::F64(v) => format!("{:?}", v),
            VerifyArg::Alias(index) => format!("alias of argument {}", index),
            VerifyArg::Buf(b) => {
                let es = if let AbiClass::Buf { elem, .. } = p.class { elem.size() } else { 1 };
                let n = b.len() / es.max(1);
                let shown: Vec<String> = b.chunks(es.max(1)).take(8).map(|ch| {
                    let mut w = [0u8; 8];
                    w[..ch.len()].copy_from_slice(ch);
                    format!("{:#x}", u64::from_le_bytes(w))
                }).collect();
                format!("[{} x {}: {}{}]", n, if let AbiClass::Buf { elem, .. } = p.class { elem.name() } else { "u8" }, shown.join(" "), if n > 8 { " .." } else { "" })
            }
        };
        parts.push(format!("{}={}", p.name, v));
    }
    parts.join(", ")
}

// ---------------------------------------------------------------- running

/// What a run produced: the result (masked to its width) and each written buffer.
#[derive(Clone, PartialEq, Debug)]
struct Outputs {
    ret: Option<u64>,
    bufs: Vec<(usize, Vec<u8>)>,
}

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
struct Placed {
    iargs: [u64; 8],
    fargs: [u64; 8],
    bufs: Vec<(usize, exec::GuardedBuf)>,
}

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
impl Placed {
    fn new(abi: &AbiContract, c: &TestCase, right: bool, offset: usize) -> Result<Placed, VerifyFailure> {
        if abi.params.len() != c.args.len() {
            return Err(VerifyFailure::Unsupported("case argument count does not match ABI".into()));
        }
        let bytes = |i: usize| match c.args.get(i) {
            Some(VerifyArg::Buf(b)) => Some(b),
            Some(VerifyArg::Alias(j)) if *j < i => match &c.args[*j] {
                VerifyArg::Buf(b) if matches!(abi.params[*j].class, AbiClass::Buf { mutable: false, .. }) => Some(b),
                _ => None,
            },
            _ => None,
        };
        let mut p = Placed { iargs: [0; 8], fargs: [0; 8], bufs: Vec::new() };
        let (mut ni, mut nf) = (0usize, 0usize);
        for (i, (par, a)) in abi.params.iter().zip(&c.args).enumerate() {
            let iv = match (&par.class, a) {
                (AbiClass::F32, VerifyArg::F32(v)) => {
                    p.fargs[nf] = v.to_bits() as u64;
                    nf += 1;
                    continue;
                }
                (AbiClass::F64, VerifyArg::F64(v)) => {
                    p.fargs[nf] = v.to_bits();
                    nf += 1;
                    continue;
                }
                (AbiClass::Buf { elem, mutable }, _) => {
                    let b = bytes(i).ok_or_else(|| VerifyFailure::Unsupported("invalid buffer argument".into()))?;
                    if b.len() % elem.size() != 0 || (par.is_str && std::str::from_utf8(b).is_err()) {
                        return Err(VerifyFailure::Unsupported("invalid slice contents".into()));
                    }
                    if let VerifyArg::Alias(j) = a {
                        let ptr = p.bufs.iter().find(|(k, _)| k == j).unwrap().1.ptr();
                        if *mutable || ptr % elem.size() as u64 != 0 {
                            return Err(VerifyFailure::Unsupported("mutable or misaligned alias".into()));
                        }
                        p.iargs[ni] = ptr;
                        ni += 1;
                        continue;
                    }
                    let mut align = elem.size();
                    for (q, arg) in abi.params.iter().zip(&c.args) {
                        if *arg == VerifyArg::Alias(i) {
                            if let AbiClass::Buf { elem, .. } = q.class { align = align.max(elem.size()); }
                        }
                    }
                    let g = exec::GuardedBuf::new(b, right, *mutable, offset * align).map_err(VerifyFailure::Unsupported)?;
                    let ptr = g.ptr();
                    p.bufs.push((i, g));
                    ptr
                }
                (AbiClass::LenOf(j), VerifyArg::Int(v)) => {
                    let j = *j as usize;
                    let AbiClass::Buf { elem, .. } = abi.params[j].class else { unreachable!() };
                    if bytes(j).map(|b| (b.len() / elem.size()) as u64) != Some(*v) {
                        return Err(VerifyFailure::Unsupported("length does not match buffer".into()));
                    }
                    *v
                }
                (AbiClass::Int { .. }, VerifyArg::Int(v)) => *v,
                _ => return Err(VerifyFailure::Unsupported(format!("case argument {} does not fit parameter `{}`", i, par.name))),
            };
            if ni >= 8 {
                return Err(VerifyFailure::Unsupported("more integer arguments than registers".to_string()));
            }
            p.iargs[ni] = iv;
            ni += 1;
        }
        Ok(p)
    }

    fn outputs(&self, abi: &AbiContract, out: &exec::RunOut) -> Outputs {
        let ret = abi.ret.as_ref().map(|r| match r.class {
            AbiClass::Int { bits, .. } => out.ret_i[0] & if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 },
            AbiClass::F32 => out.ret_f[0] & 0xffff_ffff,
            AbiClass::F64 => out.ret_f[0],
            _ => out.ret_i[0],
        });
        let bufs = self.bufs.iter().filter(|(i, _)| matches!(abi.params[*i].class, AbiClass::Buf { mutable: true, .. })).map(|(i, g)| (*i, g.bytes())).collect();
        Outputs { ret, bufs }
    }
}

fn ulps_f64(a: f64, b: f64) -> u64 {
    if !a.is_finite() || !b.is_finite() {
        return if a == b || (a.is_nan() && b.is_nan()) { 0 } else { u64::MAX };
    }
    let o = |x: f64| {
        let i = x.to_bits() as i64;
        if i < 0 { i64::MIN - i } else { i }
    };
    (o(a) as i128 - o(b) as i128).unsigned_abs().min(u64::MAX as u128) as u64
}

fn ulps_f32(a: f32, b: f32) -> u64 {
    if !a.is_finite() || !b.is_finite() {
        return if a == b || (a.is_nan() && b.is_nan()) { 0 } else { u64::MAX };
    }
    let o = |x: f32| {
        let i = x.to_bits() as i32;
        if i < 0 { i32::MIN as i64 - i as i64 } else { i as i64 }
    };
    (o(a) - o(b)).unsigned_abs()
}

fn same_value(class: &AbiClass, policy: FloatPolicy, a: u64, b: u64) -> bool {
    match (class, policy) {
        (AbiClass::F32, FloatPolicy::FastMath { max_ulp }) => ulps_f32(f32::from_bits(a as u32), f32::from_bits(b as u32)) <= max_ulp as u64,
        (AbiClass::F64, FloatPolicy::FastMath { max_ulp }) => ulps_f64(f64::from_bits(a), f64::from_bits(b)) <= max_ulp as u64,
        _ => a == b,
    }
}

/// The first difference: (expected, actual) as hex.
fn first_diff(abi: &AbiContract, policy: FloatPolicy, e: &Outputs, a: &Outputs) -> Option<(String, String)> {
    if let (Some(r), Some(x), Some(y)) = (&abi.ret, e.ret, a.ret) {
        if !same_value(&r.class, policy, x, y) {
            return Some((format!("return {:#x}", x), format!("return {:#x}", y)));
        }
    }
    for ((i, xb), (_, yb)) in e.bufs.iter().zip(&a.bufs) {
        let elem = if let AbiClass::Buf { elem, .. } = abi.params[*i].class { elem } else { Elem::U8 };
        let es = elem.size();
        for (k, (xc, yc)) in xb.chunks(es).zip(yb.chunks(es)).enumerate() {
            let rd = |c: &[u8]| {
                let mut w = [0u8; 8];
                w[..c.len()].copy_from_slice(c);
                u64::from_le_bytes(w)
            };
            let (x, y) = (rd(xc), rd(yc));
            let ok = match (elem, policy) {
                (Elem::F32, FloatPolicy::FastMath { .. }) => same_value(&AbiClass::F32, policy, x, y),
                (Elem::F64, FloatPolicy::FastMath { .. }) => same_value(&AbiClass::F64, policy, x, y),
                _ => x == y,
            };
            if !ok {
                let name = &abi.params[*i].name;
                return Some((format!("{}[{}] = {:#x}", name, k, x), format!("{}[{}] = {:#x}", name, k, y)));
            }
        }
    }
    None
}

/// Gate settings.
#[derive(Clone, Debug)]
pub struct VerifyConfig {
    pub fuzz_cases: u32,
    pub seed: u64,
    pub min_speedup: f64,
    pub float_policy: FloatPolicy,
    /// timing rounds per side (interleaved)
    pub bench_rounds: u32,
    /// wall ns one timing sample aims at
    pub bench_target_ns: u64,
    /// Gate 2.5 must prove the candidate (fully or bounded): `RELAX_SUPEROPT_REQUIRE_PROOF=1`
    pub require_symbolic: bool,
    /// Gate 2.5's whole check (50 ms, 20,000 conflicts per proof)
    pub symbolic_budget: relax_backend::bv::ProofBudget,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        VerifyConfig { fuzz_cases: 512, seed: 0x5EED_5EED_0000_0001, min_speedup: 1.05, float_policy: FloatPolicy::ExactIeee, bench_rounds: 9, bench_target_ns: 1_000_000, require_symbolic: false, symbolic_budget: relax_backend::bv::ProofBudget::default() }
    }
}

/// A candidate that passed every gate.
#[derive(Clone, Debug)]
pub struct VerifiedCandidate {
    pub assembled: Assembled,
    pub baseline_ns: f64,
    pub opt_ns: f64,
    pub speedup_x: f64,
    pub cases_run: u32,
    pub seed: u64,
    /// What Gate 2.5 proved
    pub verify_level: VerifyLevel,
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v[v.len() / 2]
}

fn timing_case(cases: &[TestCase]) -> usize {
    (0..cases.len()).max_by_key(|&i| cases[i].args.iter().map(|a| if let VerifyArg::Buf(b) = a { b.len() } else { 0 }).sum::<usize>()).unwrap_or(0)
}

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
fn calibrate(target_ns: u64, time: impl Fn(u64) -> Result<u64, VerifyFailure>) -> Result<u64, VerifyFailure> {
    let mut iters = 1u64;
    loop {
        let ns = time(iters)?;
        if ns >= target_ns || iters >= 1 << 26 {
            return Ok(iters);
        }
        iters = if ns == 0 { iters * 16 } else { (iters * 2).max(iters.saturating_mul(target_ns) / ns.max(1)).min(iters * 16) };
    }
}

/// Profile the same workload used by the interleaved speed gate. This is a hint,
/// never a substitute for remeasuring O3 beside each new candidate.
pub(super) fn profile(d: &mut super::OptDossier, baseline: u64, cases: &[TestCase], cfg: &VerifyConfig) -> Result<(), VerifyFailure> {
    #[cfg(not(all(unix, any(target_arch = "aarch64", target_arch = "x86_64"))))]
    { let _ = (d, baseline, cases, cfg); Err(VerifyFailure::Unsupported(exec::unsupported())) }
    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        if cases.is_empty() { return Ok(()); }
        let bi = timing_case(cases);
        let c = &cases[bi];
        let p = Placed::new(&d.abi, c, true, 0)?;
        let session = exec::Session::begin().map_err(VerifyFailure::Unsupported)?;
        let time = |n| session.bench(baseline, &p.iargs, &p.fargs, n).map_err(|f| VerifyFailure::BaselineFault {
            case_idx: bi, detail: if f.sig == exec::TIMEOUT { "timeout".into() } else { format!("signal {}", f.sig) },
        });
        let n = calibrate(cfg.bench_target_ns, time)?;
        let ns = median((0..3).map(|_| time(n).map(|v| v as f64 / n as f64)).collect::<Result<_, _>>()?);
        let mut elements = 0;
        let mut bytes = 0;
        for (par, arg) in d.abi.params.iter().zip(&c.args) {
            if let (AbiClass::Buf { elem, .. }, VerifyArg::Buf(b)) = (&par.class, arg) {
                elements = elements.max(b.len() / elem.size());
                bytes += b.len();
            }
        }
        d.profile(ns, elements as f64, bytes as f64);
        Ok(())
    }
}

/// Gates 1 to 3 for `asm_source` against `baseline` (the address of the code it would replace,
/// callable by `abi`) on `cases`; `sym_addrs` are the addresses of `abi.allowed_syms`. Without
/// the baseline's RIR, Gate 2.5 does not run (see [`verify_and_bench_with_rir`]).
pub fn verify_and_bench_candidate(asm_source: &str, abi: &AbiContract, baseline: u64, cases: &[TestCase], sym_addrs: &[u64], cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    verify_and_bench_with_rir(asm_source, abi, baseline, None, cases, sym_addrs, cfg)
}

/// Gates 1 to 3 with Gate 2.5 against `baseline_rir`, the RIR `baseline` was compiled from.
pub fn verify_and_bench_with_rir(asm_source: &str, abi: &AbiContract, baseline: u64, baseline_rir: Option<&Func>, cases: &[TestCase], sym_addrs: &[u64], cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    let a = assemble_source(asm_source, &abi.allowed_syms)?;
    if !abi.verifiable() {
        return Err(VerifyFailure::Unsupported("the contract has a parameter or result the verifier cannot make inputs for".to_string()));
    }
    if sym_addrs.len() != abi.allowed_syms.len() {
        return Err(VerifyFailure::Unsupported("an address for every allowed symbol is needed".to_string()));
    }
    if cases.is_empty() { return Err(VerifyFailure::Unsupported("no verification cases".into())); }
    run_gates(a, abi, baseline, baseline_rir, cases, sym_addrs, cfg)
}

#[cfg(not(all(unix, any(target_arch = "aarch64", target_arch = "x86_64"))))]
fn run_gates(_a: Assembled, _abi: &AbiContract, _baseline: u64, _baseline_rir: Option<&Func>, _cases: &[TestCase], _sym_addrs: &[u64], _cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    Err(VerifyFailure::Unsupported(exec::unsupported()))
}

/// The contract as the symbolic check takes it: None for what it does not model (a result in
/// memory, an opaque pointer, registers other than the convention's in order)
#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
fn native_abi(abi: &AbiContract) -> Option<relax_backend::bv::NativeAbi> {
    use relax_backend::bv::{NativeAbi, NativeClass, NativeParam};
    if abi.sret {
        return None;
    }
    let (iregs, fregs, iret, fret) = super::key::arg_regs();
    let (mut ni, mut nf) = (0usize, 0usize);
    let mut params = Vec::new();
    for p in &abi.params {
        let class = match p.class {
            AbiClass::Int { bits, signed } => NativeClass::Int { bits, signed },
            AbiClass::F32 => NativeClass::F32,
            AbiClass::F64 => NativeClass::F64,
            AbiClass::Buf { elem, mutable } => NativeClass::Buf { elem_size: elem.size() as u8, mutable },
            AbiClass::LenOf(b) => NativeClass::Len { buf: b },
            AbiClass::Opaque => return None,
        };
        let reg = if matches!(class, NativeClass::F32 | NativeClass::F64) {
            nf += 1;
            fregs.get(nf - 1)?
        } else {
            ni += 1;
            iregs.get(ni - 1)?
        };
        if p.reg != *reg {
            return None;
        }
        // (a contract's ranges are the values Gate 2 tries, no caller's promise: a proof
        // assumes none, so it holds wherever the entry is linked)
        params.push(NativeParam { name: p.name.clone(), class, range: None });
    }
    let ret = match &abi.ret {
        None => None,
        Some(r) => {
            let (class, reg) = match r.class {
                AbiClass::Int { bits, signed } => (NativeClass::Int { bits, signed }, iret),
                AbiClass::F32 => (NativeClass::F32, fret),
                AbiClass::F64 => (NativeClass::F64, fret),
                _ => return None,
            };
            if r.reg != reg {
                return None;
            }
            Some(class)
        }
    };
    Some(NativeAbi { params, ret })
}

/// Gate 2.5: the candidate's code proved against `baseline_rir` within `cfg.symbolic_budget`
#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
fn gate_symbolic(a: &Assembled, abi: &AbiContract, baseline_rir: Option<&Func>, cfg: &VerifyConfig) -> Result<VerifyLevel, VerifyFailure> {
    use relax_backend::bv::{verify_native_against_rir, NativeArch, NativeVerifyResult};
    let undecided = |why: &'static str| {
        if super::trace() {
            eprintln!("[superopt] gate 2.5: no proof ({})", why);
        }
        if cfg.require_symbolic {
            Err(VerifyFailure::SymbolicUnknown(why))
        } else {
            Ok(VerifyLevel::FuzzOnly)
        }
    };
    let Some(rir) = baseline_rir else { return undecided("no baseline RIR") };
    if cfg.float_policy != FloatPolicy::ExactIeee {
        return undecided("a fast-math float policy");
    }
    if !a.fixups.is_empty() {
        return undecided("the candidate names symbols");
    }
    let Some(nabi) = native_abi(abi) else { return undecided("a contract the symbolic check does not model") };
    match verify_native_against_rir(NativeArch::host(), rir, &a.code, &nabi, cfg.symbolic_budget) {
        NativeVerifyResult::ProvedFull => Ok(VerifyLevel::FullSymbolic),
        NativeVerifyResult::ProvedBounded { max_len } => Ok(VerifyLevel::BoundedSymbolic { max_len }),
        NativeVerifyResult::Counterexample(ce) => {
            if super::trace() {
                eprintln!("[superopt] gate 2.5: counterexample on {}: expected {}, got {}{}", ce.input_desc, ce.expected_hex, ce.actual_hex, ce.oob_detail.as_deref().map_or(String::new(), |o| format!(" ({})", o)));
            }
            Err(VerifyFailure::SymbolicCounterexample { input_desc: ce.input_desc, expected_hex: ce.expected_hex, actual_hex: ce.actual_hex, oob_detail: ce.oob_detail })
        }
        NativeVerifyResult::Unknown(why) => undecided(why),
    }
}

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
fn run_gates(a: Assembled, abi: &AbiContract, baseline: u64, baseline_rir: Option<&Func>, cases: &[TestCase], sym_addrs: &[u64], cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    let mem = exec::ExecMem::new(&a.code, |b, base| a.patch(b, base, sym_addrs)).map_err(VerifyFailure::Unsupported)?;
    let cand = mem.addr();
    let session = exec::Session::begin().map_err(VerifyFailure::Unsupported)?;
    let fault_of = |ci: usize, f: exec::Fault| if f.sig == exec::TIMEOUT {
        VerifyFailure::Timeout { case_idx: ci }
    } else {
        VerifyFailure::HardwareFault { case_idx: ci, signal: f.sig, pc_offset: mem.contains(f.pc).then(|| f.pc - cand), fault_addr: f.addr }
    };
    // Gate 2: every case, the baseline once, the candidate with its buffers against each guard
    for (ci, c) in cases.iter().enumerate() {
        let pb = Placed::new(abi, c, true, 0)?;
        let ob = session.run(baseline, &pb.iargs, &pb.fargs);
        if let Some(f) = ob.fault {
            if f.sig == exec::TIMEOUT { return Err(VerifyFailure::BaselineFault { case_idx: ci, detail: "timeout".into() }); }
            return Err(VerifyFailure::BaselineFault { case_idx: ci, detail: format!("signal {} at {:#x}, data address {:#x}", f.sig, f.pc, f.addr) });
        }
        if let Some((r, _, _)) = &ob.clobber {
            return Err(VerifyFailure::BaselineFault { case_idx: ci, detail: format!("{} not preserved", r) });
        }
        let want = pb.outputs(abi, &ob);
        drop(pb);
        // Both page boundaries plus a rotating, naturally aligned sub-offset.
        for (right, offset) in [(true, 0), (false, 0), (false, ci % 63 + 1)] {
            if offset != 0 && !c.args.iter().any(|a| matches!(a, VerifyArg::Buf(_))) { continue; }
            let pc = Placed::new(abi, c, right, offset)?;
            let oc = session.run(cand, &pc.iargs, &pc.fargs);
            if let Some(f) = oc.fault {
                return Err(fault_of(ci, f));
            }
            if let Some((reg, expected, actual)) = oc.clobber {
                return Err(VerifyFailure::CalleeSavedClobbered { reg, expected, actual });
            }
            let got = pc.outputs(abi, &oc);
            if let Some((e, g)) = first_diff(abi, cfg.float_policy, &want, &got) {
                return Err(VerifyFailure::OutputMismatch { case_idx: ci, input_desc: describe_case(abi, c), expected_hex: e, actual_hex: g });
            }
        }
    }
    let verify_level = gate_symbolic(&a, abi, baseline_rir, cfg)?;
    // Gate 3: interleaved timing on the largest case
    let bi = timing_case(cases);
    let (baseline_ns, opt_ns) = if cases.is_empty() {
        (0.0, 0.0)
    } else {
        let pb = Placed::new(abi, &cases[bi], true, 0)?;
        let time = |is_cand: bool, f: u64, iters: u64| -> Result<u64, VerifyFailure> {
            session.bench(f, &pb.iargs, &pb.fargs, iters).map_err(|e| if is_cand {
                fault_of(bi, e)
            } else {
                VerifyFailure::BaselineFault { case_idx: bi, detail: format!("signal {} while timed", e.sig) }
            })
        };
        let iters = calibrate(cfg.bench_target_ns, |n| time(false, baseline, n))?;
        time(true, cand, iters)?;
        time(false, baseline, iters)?;
        let (mut tb, mut tc) = (Vec::new(), Vec::new());
        for r in 0..cfg.bench_rounds.max(1) {
            let order = if r % 2 == 0 { [true, false] } else { [false, true] };
            for base_first in order {
                if base_first {
                    tb.push(time(false, baseline, iters)? as f64 / iters as f64);
                } else {
                    tc.push(time(true, cand, iters)? as f64 / iters as f64);
                }
            }
        }
        (median(tb), median(tc))
    };
    drop(session);
    let speedup_x = if opt_ns > 0.0 { baseline_ns / opt_ns } else { 1.0 };
    if speedup_x < cfg.min_speedup {
        return Err(VerifyFailure::SpeedupTooLow { baseline_ns, opt_ns, speedup_x, required_x: cfg.min_speedup });
    }
    drop(mem);
    Ok(VerifiedCandidate { assembled: a, baseline_ns, opt_ns, speedup_x, cases_run: cases.len() as u32, seed: cfg.seed, verify_level })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_math_only_relaxes_float_comparisons_within_the_requested_distance() {
        let policy = FloatPolicy::FastMath { max_ulp: 2 };
        let x = 1.0f32.to_bits() as u64;
        assert!(!same_value(&AbiClass::F32, FloatPolicy::ExactIeee, x, x + 1));
        assert!(same_value(&AbiClass::F32, policy, x, x + 2));
        assert!(!same_value(&AbiClass::F32, policy, x, x + 3));
        assert!(!same_value(&AbiClass::F64, policy, f64::MAX.to_bits(), f64::INFINITY.to_bits()));
        assert!(!same_value(&AbiClass::F64, policy, f64::INFINITY.to_bits(), f64::INFINITY.to_bits() + 1));
        assert!(!same_value(&AbiClass::Int { bits: 64, signed: false }, policy, x, x + 1));
    }

    #[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn aliased_buffers_share_a_naturally_aligned_subslice() {
        let abi = AbiContract::host(&[
            ("a", "&[u32]", AbiClass::Buf { elem: Elem::U32, mutable: false }), ("n", "usize", AbiClass::LenOf(0)),
            ("b", "&[u32]", AbiClass::Buf { elem: Elem::U32, mutable: false }), ("m", "usize", AbiClass::LenOf(2)),
        ], None, vec![]).unwrap();
        let c = generate_cases(&abi, &[], 0, 0).into_iter().find(|c| c.args[2] == VerifyArg::Alias(0)).unwrap();
        let p = Placed::new(&abi, &c, false, 1).unwrap();
        assert_eq!(p.iargs[0], p.iargs[2]);
        assert_eq!(p.iargs[0] % 64, 4);
    }
}
