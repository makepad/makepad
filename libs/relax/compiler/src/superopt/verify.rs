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
//! 3. Speed: interleaved A/B timing on the largest case; the candidate must be `min_speedup`
//!    times faster.
//!
//! Gate 4 (the swap) is the JIT hook's (`super::jit_link`); the repair loop is `driver.rs`'s.

use super::exec;
use super::key::{AbiClass, AbiContract, Elem, FloatPolicy, StableSymRef};
use relax_backend::asm::{self, FixKind};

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
    HardwareFault { case_idx: usize, signal: i32, pc_offset: Option<u64>, fault_addr: u64 },
    CalleeSavedClobbered { reg: String, expected: u64, actual: u64 },
    OutputMismatch { case_idx: usize, input_desc: String, expected_hex: String, actual_hex: String },
    SpeedupTooLow { baseline_ns: f64, opt_ns: f64, speedup_x: f64, required_x: f64 },
    /// the baseline itself faulted or broke the contract on a case (the case is not valid input)
    BaselineFault { case_idx: usize, detail: String },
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
            return Err(VerifyFailure::StaticPolicyViolation(format!("data section `{}` (constants go in the code section, after the last instruction)", s.name)));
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
    for insn in asm::dis::decode(asm::Arch::host(), &code, 0) {
        if FORBIDDEN.contains(&insn.mnem.as_str()) || insn.class == asm::dis::Class::Trap {
            return Err(VerifyFailure::StaticPolicyViolation(format!("forbidden instruction `{}` at offset {:#x}", insn.text(), insn.off)));
        }
        if insn.class == asm::dis::Class::IndirectCall {
            return Err(VerifyFailure::StaticPolicyViolation(format!("indirect call `{}` at offset {:#x} (calls go to @SYM_n only)", insn.text(), insn.off)));
        }
        // (Apple's platform register)
        if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) && insn.ops.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "x18" || w == "w18") {
            return Err(VerifyFailure::StaticPolicyViolation(format!("`{}` at offset {:#x} uses x18, the platform register", insn.text(), insn.off)));
        }
    }
    Ok(Assembled { code, fixups })
}

// ---------------------------------------------------------------- test cases

/// One argument of a case (a buffer's bytes; a length is an `Int`).
#[derive(Clone, PartialEq, Debug)]
pub enum VerifyArg {
    Int(u64),
    F32(f32),
    F64(f64),
    Buf(Vec<u8>),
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
pub const EDGE_LENS: [usize; 13] = [0, 1, 3, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65];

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

/// The cases a candidate runs: `captured` (real calls), then one boundary case per edge buffer
/// length (each scalar at a boundary value), then `fuzz` seeded random ones (buffers up to 257
/// elements), and one large case for the timing.
pub fn generate_cases(abi: &AbiContract, captured: &[TestCase], fuzz: u32, seed: u64) -> Vec<TestCase> {
    let mut rng = Prng::new(seed);
    let mut out: Vec<TestCase> = captured.to_vec();
    let n_edge = EDGE_LENS.len().max(abi.params.iter().map(|p| if let AbiClass::Int { bits, signed } = p.class { int_edges(bits, signed, p.range).len() } else { 12 }).max().unwrap_or(1));
    for k in 0..n_edge {
        out.push(make_case(abi, &mut rng, Some(k), 0));
    }
    for _ in 0..fuzz {
        out.push(make_case(abi, &mut rng, None, 257));
    }
    if abi.params.iter().any(|p| matches!(p.class, AbiClass::Buf { .. })) {
        let lens_large = buf_lens(abi, &mut |_| 4096);
        let mut c = make_case(abi, &mut rng, None, 0);
        for (i, p) in abi.params.iter().enumerate() {
            match p.class {
                AbiClass::Buf { elem, .. } => {
                    let mut b = Vec::with_capacity(lens_large[i] * elem.size());
                    for _ in 0..lens_large[i] {
                        b.extend(elem_bytes(elem, &mut || (false, rng.next())));
                    }
                    c.args[i] = VerifyArg::Buf(b);
                }
                AbiClass::LenOf(b) => c.args[i] = VerifyArg::Int(lens_large[b as usize] as u64),
                _ => {}
            }
        }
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
    fn new(abi: &AbiContract, c: &TestCase, right: bool) -> Result<Placed, VerifyFailure> {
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
                (AbiClass::Buf { mutable, .. }, VerifyArg::Buf(b)) => {
                    let g = exec::GuardedBuf::new(b, right, *mutable).map_err(VerifyFailure::Unsupported)?;
                    let ptr = g.ptr();
                    p.bufs.push((i, g));
                    ptr
                }
                (_, VerifyArg::Int(v)) => *v,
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
    if a.is_nan() && b.is_nan() {
        return 0;
    }
    let o = |x: f64| {
        let i = x.to_bits() as i64;
        if i < 0 { i64::MIN - i } else { i }
    };
    (o(a) as i128 - o(b) as i128).unsigned_abs().min(u64::MAX as u128) as u64
}

fn ulps_f32(a: f32, b: f32) -> u64 {
    if a.is_nan() && b.is_nan() {
        return 0;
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
}

impl Default for VerifyConfig {
    fn default() -> Self {
        VerifyConfig { fuzz_cases: 512, seed: 0x5EED_5EED_0000_0001, min_speedup: 1.05, float_policy: FloatPolicy::ExactIeee, bench_rounds: 9, bench_target_ns: 1_000_000 }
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
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v[v.len() / 2]
}

/// Gates 1 to 3 for `asm_source` against `baseline` (the address of the code it would replace,
/// callable by `abi`) on `cases`; `sym_addrs` are the addresses of `abi.allowed_syms`.
pub fn verify_and_bench_candidate(asm_source: &str, abi: &AbiContract, baseline: u64, cases: &[TestCase], sym_addrs: &[u64], cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    let a = assemble_source(asm_source, &abi.allowed_syms)?;
    if !abi.verifiable() {
        return Err(VerifyFailure::Unsupported("the contract has a parameter or result the verifier cannot make inputs for".to_string()));
    }
    if sym_addrs.len() != abi.allowed_syms.len() {
        return Err(VerifyFailure::Unsupported("an address for every allowed symbol is needed".to_string()));
    }
    run_gates(a, abi, baseline, cases, sym_addrs, cfg)
}

#[cfg(not(all(unix, any(target_arch = "aarch64", target_arch = "x86_64"))))]
fn run_gates(_a: Assembled, _abi: &AbiContract, _baseline: u64, _cases: &[TestCase], _sym_addrs: &[u64], _cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    Err(VerifyFailure::Unsupported(exec::unsupported()))
}

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
fn run_gates(a: Assembled, abi: &AbiContract, baseline: u64, cases: &[TestCase], sym_addrs: &[u64], cfg: &VerifyConfig) -> Result<VerifiedCandidate, VerifyFailure> {
    let mem = exec::ExecMem::new(&a.code, |b, base| a.patch(b, base, sym_addrs)).map_err(VerifyFailure::Unsupported)?;
    let cand = mem.addr();
    let session = exec::Session::begin().map_err(VerifyFailure::Unsupported)?;
    let fault_of = |ci: usize, f: exec::Fault| VerifyFailure::HardwareFault { case_idx: ci, signal: f.sig, pc_offset: mem.contains(f.pc).then(|| f.pc - cand), fault_addr: f.addr };
    // Gate 2: every case, the baseline once, the candidate with its buffers against each guard
    for (ci, c) in cases.iter().enumerate() {
        let pb = Placed::new(abi, c, true)?;
        let ob = session.run(baseline, &pb.iargs, &pb.fargs);
        if let Some(f) = ob.fault {
            return Err(VerifyFailure::BaselineFault { case_idx: ci, detail: format!("signal {} at {:#x}, data address {:#x}", f.sig, f.pc, f.addr) });
        }
        if let Some((r, _, _)) = &ob.clobber {
            return Err(VerifyFailure::BaselineFault { case_idx: ci, detail: format!("{} not preserved", r) });
        }
        let want = pb.outputs(abi, &ob);
        drop(pb);
        for right in [true, false] {
            let pc = Placed::new(abi, c, right)?;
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
    // Gate 3: interleaved timing on the largest case
    let bi = (0..cases.len())
        .max_by_key(|&i| cases[i].args.iter().map(|a| if let VerifyArg::Buf(b) = a { b.len() } else { 0 }).sum::<usize>())
        .unwrap_or(0);
    let (baseline_ns, opt_ns) = if cases.is_empty() {
        (0.0, 0.0)
    } else {
        let pb = Placed::new(abi, &cases[bi], true)?;
        let time = |is_cand: bool, f: u64, iters: u64| -> Result<u64, VerifyFailure> {
            session.bench(f, &pb.iargs, &pb.fargs, iters).map_err(|e| if is_cand {
                fault_of(bi, e)
            } else {
                VerifyFailure::BaselineFault { case_idx: bi, detail: format!("signal {} while timed", e.sig) }
            })
        };
        let mut iters = 1u64;
        loop {
            let ns = time(false, baseline, iters)?;
            if ns >= cfg.bench_target_ns || iters >= 1 << 26 {
                break;
            }
            iters = if ns == 0 { iters * 16 } else { (iters * 2).max(iters * cfg.bench_target_ns / ns.max(1)).min(iters * 16) };
        }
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
    Ok(VerifiedCandidate { assembled: a, baseline_ns, opt_ns, speedup_x, cases_run: cases.len() as u32, seed: cfg.seed })
}
