//! Tier-4 superopt: the key, the hard cache, the gates, the repair loop and the JIT link.
//! Machine code runs only through the sandbox's trampoline; every kernel is written for both
//! hosts (aarch64 and x86_64).

use super::jit_link::{link_slot, on_o3_installed, rollback_slot, slot_dossier, slot_facts};
use super::key::{source_hash, SYM_CALL};
use super::*;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- helpers

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("relax-superopt-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A unit over one `#![no_std]` file at `dir/<krate>.rs` and the slot of its fn `f`.
fn unit_at(dir: &Path, krate: &str, source: &str, f: &str) -> (&'static mut crate::jit::Unit, u32) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{}.rs", krate));
    std::fs::write(&path, source).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = crate::program::Program::new(&session);
    prog.load_crate(krate, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let d = (0..prog.defs.len() as u32).map(crate::program::DefId).find(|&d| prog.name(d) == f).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    // (units are kept: a dropped unit stops the process's cache and checks)
    let u = Box::leak(crate::jit::Unit::new(prog, tcx, 0));
    let id = crate::owner::call(crate::owner::Class::Program, || u.fn_id(crate::jit::FnKey::Inst(d, Vec::new())));
    (u, id)
}

/// Slot `id` built and installed (its first code), as a lazy compile does.
fn build(u: &mut crate::jit::Unit, id: u32) -> u64 {
    let up = u as *mut crate::jit::Unit;
    crate::owner::call(crate::owner::Class::Program, || unsafe {
        let (code, pc, relocs) = crate::jit::compile_fn(up, id).unwrap();
        (*up).install(id, &code, &relocs, pc, 0).unwrap()
    })
}

fn dossier_for(name: &str, src: &str, abi: AbiContract) -> OptDossier {
    OptDossier {
        fn_name: name.to_string(),
        canonical_fn: format!("superopt_tests::{}", name),
        rust_source: src.to_string(),
        orig_source_hash: source_hash(src),
        rir_pgo: String::new(),
        pgo_blocks: Vec::new(),
        o3_disasm: String::new(),
        remarks: Vec::new(),
        abi,
        cpu: CpuFeatures::host(),
        hot_calls: 1_000_000,
        float_policy: FloatPolicy::ExactIeee,
    }
}

/// An oracle that answers from a script, round by round, and keeps what it was told.
struct ScriptOracle {
    answers: Vec<String>,
    told: std::sync::Mutex<Vec<(Option<String>, String)>>,
}

impl ScriptOracle {
    fn new(answers: &[&str]) -> ScriptOracle {
        ScriptOracle { answers: answers.iter().map(|s| s.to_string()).collect(), told: Default::default() }
    }
}

impl SuperoptOracle for ScriptOracle {
    fn model_name(&self) -> &str {
        "script"
    }
    fn optimize(&self, dossier: &OptDossier, feedback: Option<&VerifyFailure>) -> Result<String, String> {
        let mut t = self.told.lock().unwrap();
        let k = t.len();
        t.push((feedback.map(|f| f.to_string()), dossier.render_prompt(feedback)));
        self.answers.get(k).map(|a| format!("Here is the kernel.\n```asm\n{}```\nDone.\n", a)).ok_or_else(|| "no more answers".to_string())
    }
}

fn sum_u32_abi() -> AbiContract {
    AbiContract::host(&[("xs", "*const u32", AbiClass::Buf { elem: Elem::U32, mutable: false }), ("n", "usize", AbiClass::LenOf(0))], Some(("u64", AbiClass::Int { bits: 64, signed: false })), Vec::new()).unwrap()
}

fn sum_u8_abi() -> AbiContract {
    AbiContract::host(&[("xs", "*const u8", AbiClass::Buf { elem: Elem::U8, mutable: false }), ("n", "usize", AbiClass::LenOf(0))], Some(("u64", AbiClass::Int { bits: 64, signed: false })), Vec::new()).unwrap()
}

extern "C" fn base_sum_u32(xs: *const u32, n: usize) -> u64 {
    let mut s = 0u64;
    for i in 0..n {
        s = s.wrapping_add(std::hint::black_box(unsafe { *xs.add(i) }) as u64);
    }
    s
}

extern "C" fn base_sum_u8(xs: *const u8, n: usize) -> u64 {
    let mut s = 0u64;
    for i in 0..n {
        s = s.wrapping_add(std::hint::black_box(unsafe { *xs.add(i) }) as u64);
    }
    s
}

extern "C" fn base_zero(x: u64) -> u64 {
    std::hint::black_box(x) & 0
}

/// A trivially returning entry for the cache tests.
#[cfg(target_arch = "aarch64")]
const RET42: &str = "mov x0, #42\nret\n";
#[cfg(not(target_arch = "aarch64"))]
const RET42: &str = "mov eax, 42\nret\n";

fn entry_for(fn_name: &str, src: &str, asm: &str) -> HardCacheEntry {
    let abi = AbiContract::host(&[], Some(("u64", AbiClass::Int { bits: 64, signed: false })), Vec::new()).unwrap();
    let cpu = CpuFeatures::host();
    let key = compute_superopt_key(fn_name, source_hash(src), abi.sig_hash(), &cpu.arch, &cpu.canonical(), FloatPolicy::ExactIeee);
    HardCacheEntry {
        version: hard_cache::ENTRY_VERSION,
        key,
        fn_name: fn_name.to_string(),
        orig_source_hash: source_hash(src),
        abi_sig_hash: abi.sig_hash(),
        arch: cpu.arch.clone(),
        key_features: cpu.canonical(),
        required_features: Vec::new(),
        asm_source: asm.to_string(),
        allowed_syms: Vec::new(),
        provenance: SuperoptProvenance {
            model: "script".to_string(),
            created_unix_secs: 1_700_000_000,
            baseline_ns: 10.5,
            opt_ns: 5.25,
            speedup_x: 2.0,
            verify_cases: 525,
            verify_seed: 7,
            pgo_calls: 123_456,
            float_policy: FloatPolicy::ExactIeee,
        },
    }
}

// ---------------------------------------------------------------- kernels

/// sum of `n` u32 into a u64, 16 per iteration; `bug` drops the last tail element whenever the
/// vector loop ran (first wrong at n = 17).
#[cfg(target_arch = "aarch64")]
fn sum_u32_fast(bug: bool) -> String {
    format!(
        "movi v0.2d, #0\nmovi v1.2d, #0\nmov x2, x0\nmov x5, #0\nlsr x3, x1, #4\ncbz x3, 2f\n\
         1:\nldr q2, [x2], #16\nldr q3, [x2], #16\nldr q4, [x2], #16\nldr q5, [x2], #16\n\
         uaddlp v2.2d, v2.4s\nuaddlp v3.2d, v3.4s\nuaddlp v4.2d, v4.4s\nuaddlp v5.2d, v5.4s\n\
         add v0.2d, v0.2d, v2.2d\nadd v1.2d, v1.2d, v3.2d\nadd v0.2d, v0.2d, v4.2d\nadd v1.2d, v1.2d, v5.2d\n\
         subs x3, x3, #1\nb.ne 1b\n{}\
         2:\nadd v0.2d, v0.2d, v1.2d\naddp d0, v0.2d\nfmov x0, d0\nand x3, x1, #15\ncbz x3, 4f\n{}\
         3:\nldr w4, [x2], #4\nadd x0, x0, x4\nsubs x3, x3, #1\nb.ne 3b\n4:\nret\n",
        if bug { "mov x5, #1\n" } else { "" },
        if bug { "sub x3, x3, x5\ncbz x3, 4f\n" } else { "" }
    )
}

#[cfg(not(target_arch = "aarch64"))]
fn sum_u32_fast(bug: bool) -> String {
    let mut body = String::new();
    for (k, r) in ["xmm2", "xmm3", "xmm4", "xmm5"].iter().enumerate() {
        body += &format!(
            "movdqu {r}, xmmword ptr [rdx + {o}]\nmovdqa xmm6, {r}\npunpckldq {r}, xmm7\npunpckhdq xmm6, xmm7\npaddq xmm0, {r}\npaddq xmm1, xmm6\n",
            r = r,
            o = 16 * k
        );
    }
    format!(
        "pxor xmm0, xmm0\npxor xmm1, xmm1\npxor xmm7, xmm7\nmov rdx, rdi\nxor r8d, r8d\nmov rcx, rsi\nshr rcx, 4\njz 2f\n\
         1:\n{}add rdx, 64\nsub rcx, 1\njnz 1b\n{}\
         2:\npaddq xmm0, xmm1\npshufd xmm1, xmm0, 0xee\npaddq xmm0, xmm1\nmovq rax, xmm0\nmov rcx, rsi\nand rcx, 15\njz 4f\n{}\
         3:\nmov r9d, dword ptr [rdx]\nadd rax, r9\nadd rdx, 4\nsub rcx, 1\njnz 3b\n4:\nret\n",
        body,
        if bug { "mov r8d, 1\n" } else { "" },
        if bug { "sub rcx, r8\njz 4f\n" } else { "" }
    )
}

/// sum of `n` u32, one per iteration (the timing test's baseline); `slow` puts a divide by one
/// in the loop's dependency chain.
#[cfg(target_arch = "aarch64")]
fn sum_u32_scalar(slow: bool) -> String {
    format!(
        "mov x2, x0\nmov x0, #0\nmov x7, #1\ncbz x1, 2f\n1:\nldr w4, [x2], #4\nadd x0, x0, x4\n{}subs x1, x1, #1\nb.ne 1b\n2:\nret\n",
        if slow { "udiv x0, x0, x7\n" } else { "" }
    )
}

#[cfg(not(target_arch = "aarch64"))]
fn sum_u32_scalar(slow: bool) -> String {
    format!(
        "mov r8, rdi\nxor eax, eax\nmov r10d, 1\ntest rsi, rsi\njz 2f\n1:\nmov ecx, dword ptr [r8]\nadd rax, rcx\n{}add r8, 4\nsub rsi, 1\njnz 1b\n2:\nret\n",
        if slow { "xor edx, edx\ndiv r10\n" } else { "" }
    )
}

/// sum of `n` u8: correct, reading one byte past the end, or one byte before the start.
#[cfg(target_arch = "aarch64")]
fn sum_u8(kind: u8) -> &'static str {
    match kind {
        0 => "mov x3, #0\ncbz x1, 2f\nmov x2, #0\n1:\nldrb w4, [x0, x2]\nadd x3, x3, x4\nadd x2, x2, #1\ncmp x2, x1\nb.ne 1b\n2:\nmov x0, x3\nret\n",
        1 => "mov x3, #0\nmov x2, #0\n1:\nldrb w4, [x0, x2]\nadd x3, x3, x4\nadd x2, x2, #1\ncmp x2, x1\nb.ls 1b\nsub x3, x3, x4\nmov x0, x3\nret\n",
        _ => "ldurb w5, [x0, #-1]\nmov x3, #0\ncbz x1, 2f\nmov x2, #0\n1:\nldrb w4, [x0, x2]\nadd x3, x3, x4\nadd x2, x2, #1\ncmp x2, x1\nb.ne 1b\n2:\nmov x0, x3\nret\n",
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn sum_u8(kind: u8) -> &'static str {
    match kind {
        0 => "xor eax, eax\ntest rsi, rsi\njz 2f\nxor ecx, ecx\n1:\nmovzx edx, byte ptr [rdi + rcx]\nadd rax, rdx\nadd rcx, 1\ncmp rcx, rsi\njne 1b\n2:\nret\n",
        1 => "xor eax, eax\nxor ecx, ecx\n1:\nmovzx edx, byte ptr [rdi + rcx]\nadd rax, rdx\nadd rcx, 1\ncmp rcx, rsi\njbe 1b\nsub rax, rdx\nret\n",
        _ => "movzx r8d, byte ptr [rdi - 1]\nxor eax, eax\ntest rsi, rsi\njz 2f\nxor ecx, ecx\n1:\nmovzx edx, byte ptr [rdi + rcx]\nadd rax, rdx\nadd rcx, 1\ncmp rcx, rsi\njne 1b\n2:\nret\n",
    }
}

/// `sum_sq(n) = sum of i*i for i < n`, as a Relax JIT slot computes it (a core-less unit: plain
/// operators; no input the tests give overflows).
const SUM_SQ: &str = "#![no_std]\npub fn sum_sq(n: u64) -> u64 {\n    let mut s = 0u64;\n    let mut i = 0u64;\n    while i < n {\n        s = s + i * i;\n        i += 1;\n    }\n    s\n}\n";

#[cfg(target_arch = "aarch64")]
const SUM_SQ_ASM: &str = "mov x1, #0\nmov x2, #0\ncbz x0, 2f\n1:\nmul x3, x2, x2\nadd x1, x1, x3\nadd x2, x2, #1\ncmp x2, x0\nb.ne 1b\n2:\nmov x0, x1\nret\n";
#[cfg(not(target_arch = "aarch64"))]
const SUM_SQ_ASM: &str = "xor eax, eax\nxor ecx, ecx\ntest rdi, rdi\njz 2f\n1:\nmov rdx, rcx\nimul rdx, rcx\nadd rax, rdx\nadd rcx, 1\ncmp rcx, rdi\njne 1b\n2:\nret\n";

fn sum_sq(n: u64) -> u64 {
    (0..n).fold(0u64, |s, i| s.wrapping_add(i.wrapping_mul(i)))
}

// ---------------------------------------------------------------- 1. the key

#[test]
fn superopt_key_survives_codegen_id_change_and_invalidates_on_source_edit() {
    isolated_test!(superopt_key_survives_codegen_id_change_and_invalidates_on_source_edit);
    crate::borrowck::lazy::disable_gandalf();
    let root = scratch("key");
    // the derivation's own format: a fixed input gives this key in every Relax build (no
    // codegen id, store format or path is in it); changing it orphans every stored entry
    let golden = compute_superopt_key("k::f", 1, 2, "aarch64", "neon", FloatPolicy::ExactIeee);
    assert_eq!(golden.hex(), GOLDEN_KEY, "the key derivation changed: every hard-cache entry would miss");
    assert_eq!(SuperoptKey::from_hex(&golden.hex()), Some(golden), "a key round-trips through its file name");

    let (ua, ia) = unit_at(&root.join("checkout_a"), "keyed", SUM_SQ, "sum_sq");
    let (ub, ib) = unit_at(&root.join("elsewhere/second_checkout"), "keyed", SUM_SQ, "sum_sq");
    let fa = slot_facts(ua, ia).expect("a monomorphic integer fn is keyed");
    let fb = slot_facts(ub, ib).unwrap();
    assert_eq!(fa.key, fb.key, "the same fn in two checkouts at different paths has one key");
    assert!(!fa.canonical_fn.contains(&*root.to_string_lossy()) && fa.canonical_fn.ends_with("sum_sq"), "the canonical path names no folder: {}", fa.canonical_fn);
    assert_eq!(fa.abi.params.len(), 1, "sum_sq(n: u64)");
    assert_eq!(fa.abi.params[0].class, AbiClass::Int { bits: 64, signed: false });

    // an edit outside the body keeps the key; an edit of the body misses it
    let (uc, ic) = unit_at(&root.join("checkout_c"), "keyed", &format!("// a comment above\n{}", SUM_SQ), "sum_sq");
    assert_eq!(slot_facts(uc, ic).unwrap().key, fa.key, "text outside the body is not the fn");
    let edited = SUM_SQ.replace("s + i * i", "s + i * i + 1");
    let (ud, id) = unit_at(&root.join("checkout_d"), "keyed", &edited, "sum_sq");
    let fd = slot_facts(ud, id).unwrap();
    assert_ne!(fd.source_hash, fa.source_hash, "the body's hash follows its text");
    assert_ne!(fd.key, fa.key, "a source edit misses the entry");
    // the signature: another parameter type is another ABI
    let (ue, ie) = unit_at(&root.join("checkout_e"), "keyed", &SUM_SQ.replace("(n: u64)", "(n: u32)").replace("while i < n", "while i < n as u64"), "sum_sq");
    let fe = slot_facts(ue, ie).unwrap();
    assert_ne!(fe.abi.sig_hash(), fa.abi.sig_hash(), "u32 and u64 parameters are different contracts");
    assert_ne!(fe.key, fa.key);

    // every other part of the key
    let (src, abi) = (fa.source_hash, fa.abi.sig_hash());
    let k = |arch: &str, cpu: &str, fp: FloatPolicy| compute_superopt_key(&fa.canonical_fn, src, abi, arch, cpu, fp);
    let host = CpuFeatures::host();
    assert_eq!(k(&host.arch, &host.canonical(), FloatPolicy::ExactIeee), fa.key, "the slot's key is the host's");
    assert_ne!(k(&host.arch, "neon", FloatPolicy::ExactIeee), k(&host.arch, "dotprod,neon", FloatPolicy::ExactIeee), "CPU features");
    assert_ne!(k("aarch64", "x", FloatPolicy::ExactIeee), k("x86_64", "x", FloatPolicy::ExactIeee), "arch");
    assert_ne!(k("aarch64", "x", FloatPolicy::ExactIeee), k("aarch64", "x", FloatPolicy::FastMath { max_ulp: 2 }), "float policy");
    let ranged = fa.abi.clone().with_range(0, 0, 300);
    assert_eq!(ranged.sig_hash(), fa.abi.sig_hash(), "a verification range is no ABI");
    let mut syms = fa.abi.clone();
    syms.allowed_syms.push(StableSymRef::new(0, "keyed::helper", SYM_CALL));
    assert_ne!(syms.sig_hash(), fa.abi.sig_hash(), "the symbols it may name are part of the contract");

    assert_eq!(SuperoptMode::parse(None), SuperoptMode::Lookup, "unset: lookup");
    assert_eq!(SuperoptMode::parse(Some("lookup")), SuperoptMode::Lookup);
    assert_eq!(SuperoptMode::parse(Some("bg")), SuperoptMode::Background);
    assert_eq!(SuperoptMode::parse(Some("off")), SuperoptMode::Off);
    let _ = std::fs::remove_dir_all(&root);
}

const GOLDEN_KEY: &str = "e93437b11b24d990195b3ae1d16711f8";

// ---------------------------------------------------------------- 2. the hard cache

#[test]
fn hard_cache_survives_regular_cache_prune_and_reassembles_on_layer2_miss() {
    let root = scratch("hard");
    // the regular cache root, the hard cache nested inside its cache folder (the worst place)
    // and one in a home folder of its own
    let relax_root = root.join("target-relax");
    std::fs::create_dir_all(relax_root.join("cache")).unwrap();
    let nested = HardCache::open(relax_root.join("cache").join("superopt"), None);
    let home = HardCache::open(root.join("home/.makepad/relax/superopt"), None);
    let e = entry_for("demo::answer", "{ 42 }", RET42);
    assert!(nested.is_empty() && home.is_empty());
    nested.put(&e).unwrap();
    home.put(&e).unwrap();
    assert_eq!(home.load(e.key).unwrap().as_ref(), Some(&e), "an entry reads back field for field");
    assert_eq!(home.list(), vec![(e.key, false)]);

    // pruning the regular cache (and, needlessly, the hard cache's own folders) keeps them
    crate::cache::prune_root(&relax_root);
    crate::cache::prune_root(&root.join("home"));
    crate::cache::prune_root(nested.dir());
    assert_eq!(nested.get(e.key).as_ref(), Some(&e), "prune_root never deletes a hard-cache entry");
    assert_eq!(home.get(e.key).as_ref(), Some(&e));

    // layer 2: made at the first link, used at the next, made again from layer 1 when gone
    let first = home.link(&e).unwrap();
    assert!(!first.from_layer2, "no layer 2 yet: assembled from layer 1");
    let second = home.link(&e).unwrap();
    assert!(second.from_layer2, "the fast-link copy is used");
    assert_eq!(second.assembled, first.assembled);
    std::fs::remove_dir_all(home.dir().join("v1/link")).unwrap();
    let again = home.link(&e).unwrap();
    assert!(!again.from_layer2, "layer 2 gone (an upgrade, a wipe): assembled again, no oracle");
    assert_eq!(again.assembled, first.assembled, "the same machine code from the same source");
    assert_eq!(home.stats(), HardCacheStats { entries: 1, team_entries: 0, linked: 1, bytes: home.stats().bytes, corrupt: 0 });

    // a corrupt layer 2 is made again; a corrupt layer 1 is refused
    let rsl = std::fs::read_dir(home.dir().join("v1/link")).unwrap().next().unwrap().unwrap().path();
    let mut b = std::fs::read(&rsl).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0xff;
    std::fs::write(&rsl, &b).unwrap();
    let healed = home.link(&e).unwrap();
    assert!(!healed.from_layer2 && healed.assembled == first.assembled, "a corrupt fast-link copy is never used");
    let rso = home.dir().join(format!("v1/{}.rso", e.key.hex()));
    let good = std::fs::read(&rso).unwrap();
    let text = String::from_utf8(good.clone()).unwrap().replace("mov", "mvn");
    std::fs::write(&rso, text).unwrap();
    assert!(home.load(e.key).unwrap_err().contains("SHA-256"), "a changed entry fails its checksum");
    assert_eq!(home.get(e.key), None, "and is a miss, never linked");
    assert_eq!(home.stats().corrupt, 1);
    std::fs::write(&rso, &good[..good.len() - 10]).unwrap();
    assert!(home.load(e.key).is_err(), "a cut-short entry is refused");
    // an entry filed under another key is refused too
    std::fs::write(&rso, &good).unwrap();
    let other = SuperoptKey(e.key.0 ^ 1);
    std::fs::copy(&rso, home.dir().join(format!("v1/{}.rso", other.hex()))).unwrap();
    assert!(home.load(other).is_err(), "an entry under a key its fields do not give");

    // the team layer: read-only, behind the writable one
    let team_dir = root.join("team");
    let e2 = entry_for("demo::other", "{ 7 }", RET42);
    HardCache::open(&team_dir, None).put(&e2).unwrap();
    let with_team = HardCache::open(home.dir().to_path_buf(), Some(team_dir.clone()));
    assert_eq!(with_team.get(e2.key).as_ref(), Some(&e2), "a team entry is found");
    assert!(with_team.list().contains(&(e2.key, true)));
    assert!(!with_team.remove(e2.key).unwrap(), "removing never reaches the team layer");
    assert!(with_team.get(e2.key).is_some());
    assert!(with_team.remove(e.key).unwrap() && with_team.get(e.key).is_none());
    // (no temporary file is left by the atomic writes)
    let leftovers: Vec<_> = std::fs::read_dir(home.dir().join("v1")).unwrap().flatten().filter(|d| d.file_name().to_string_lossy().contains(".tmp.")).collect();
    assert!(leftovers.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------- 3. gate 1

#[test]
fn verify_rejects_bad_asm_and_forbidden_syscalls() {
    let one = vec![StableSymRef::new(0, "demo::helper", SYM_CALL)];
    let static_err = |src: &str, syms: &[StableSymRef]| match assemble_source(src, syms) {
        Err(VerifyFailure::StaticPolicyViolation(m)) => m,
        other => panic!("expected a static policy refusal of {:?}, got {:?}", src, other),
    };
    assert!(matches!(assemble_source("this is not an instruction\nret\n", &[]), Err(VerifyFailure::AssembleError(_))), "a syntax error");
    #[cfg(target_arch = "aarch64")]
    let (syscall, trap, indirect, named, call_sym, data) = (
        "mov x8, #93\nsvc #0\nret\n",
        "brk #1\nret\n",
        "blr x1\nret\n",
        "bl memcpy\nret\n",
        "stp x29, x30, [sp, #-16]!\nbl @SYM_0\nldp x29, x30, [sp], #16\nret\n",
        ".data\n.quad 1\n.text\nret\n",
    );
    #[cfg(not(target_arch = "aarch64"))]
    let (syscall, trap, indirect, named, call_sym, data) = (
        "mov eax, 60\nsyscall\nret\n",
        "ud2\nret\n",
        "call rsi\nret\n",
        "call memcpy\nret\n",
        "sub rsp, 8\ncall @SYM_0\nadd rsp, 8\nret\n",
        ".data\n.quad 1\n.text\nret\n",
    );
    let m = static_err(syscall, &[]);
    assert!(m.contains("svc") || m.contains("syscall"), "a system call: {}", m);
    assert!(static_err(trap, &[]).contains("forbidden"), "a trap");
    assert!(static_err(indirect, &[]).contains("indirect call"), "an indirect call");
    assert!(static_err(named, &one).contains("unauthorized symbol `memcpy`"), "a symbol outside the table");
    assert!(static_err("bl @SYM_3\nret\n", &one).contains("@SYM_3"), "a placeholder past the table");
    assert!(static_err(data, &[]).contains("data section"), "a data section");
    // the same call through the table is accepted: one fixup to symbol 0
    let a = assemble_source(call_sym, &one).expect("a call to an allowed symbol");
    assert_eq!(a.fixups.len(), 1);
    assert_eq!(a.fixups[0].sym, 0);
    let plain = assemble_source(RET42, &[]).unwrap();
    assert!(plain.fixups.is_empty() && !plain.code.is_empty());
    // the extraction of an oracle's answer
    assert_eq!(extract_asm_block("text\n```asm\nret\n```\nmore").unwrap(), "ret\n");
    assert_eq!(extract_asm_block("```rust\nfn f() {}\n```\n```aarch64\nret\n```").unwrap(), "ret\n", "the assembly block, not the Rust one");
    assert!(extract_asm_block("no code here").is_err());
    assert!(extract_asm_block("```asm\nret\n").is_err(), "an unterminated block");
}

// ---------------------------------------------------------------- 4. gate 2 + the repair loop

#[cfg(unix)]
#[test]
fn verify_catches_wrong_output_and_repairs_in_round_2() {
    isolated_test!(verify_catches_wrong_output_and_repairs_in_round_2);
    let abi = sum_u32_abi();
    let xs: Vec<u32> = (0..100).collect();
    assert_eq!(base_sum_u32(xs.as_ptr(), xs.len()), 4950, "the baseline (compiled before it is verified against)");
    let baseline = base_sum_u32 as extern "C" fn(*const u32, usize) -> u64 as usize as u64;
    let cfg = VerifyConfig { fuzz_cases: 512, ..VerifyConfig::default() };
    let cases = generate_cases(&abi, &[], cfg.fuzz_cases, cfg.seed);
    assert!(cases.len() >= 512 + verify::EDGE_LENS.len());
    // the bug alone: caught on the first case it shows in
    match verify_and_bench_candidate(&sum_u32_fast(true), &abi, baseline, &cases, &[], &cfg) {
        Err(VerifyFailure::OutputMismatch { input_desc, expected_hex, actual_hex, .. }) => {
            assert!(input_desc.contains("n=17") && input_desc.contains("[17 x u32"), "the first odd length past one vector block: {}", input_desc);
            assert_ne!(expected_hex, actual_hex);
        }
        other => panic!("expected an output mismatch, got {:?}", other.map(|v| v.speedup_x)),
    }
    // the loop: round 1 buggy, round 2 fixed
    let fixed = sum_u32_fast(false);
    let oracle = ScriptOracle::new(&[&sum_u32_fast(true), &fixed]);
    let dossier = dossier_for("sum_u32", "pub fn sum_u32(xs: &[u32]) -> u64 { xs.iter().map(|&x| x as u64).sum() }", abi.clone());
    let rc = RepairConfig { verify: cfg.clone(), max_repair_rounds: 3 };
    let entry = superopt_with_repair(&oracle, &dossier, baseline, &cases, &[], &rc).unwrap_or_else(|f| panic!("refused: {:?}", f));
    let told = oracle.told.lock().unwrap();
    assert_eq!(told.len(), 2, "admitted in round 2");
    assert!(told[0].0.is_none(), "round 1 has no feedback");
    let fb = told[1].0.as_deref().unwrap();
    assert!(fb.contains("wrong output") && fb.contains("n=17"), "round 2 is told the counterexample: {}", fb);
    assert!(told[1].1.contains(fb) && told[1].1.contains("Your previous candidate was refused"), "and the prompt carries it");
    assert!(told[0].1.contains("ABI contract") && told[0].1.contains(if cfg!(target_arch = "aarch64") { "x0" } else { "rdi" }), "the prompt states the contract");
    assert_eq!(entry.asm_source, fixed);
    assert!(entry.provenance.verify_cases as usize >= 512, "every fuzz case ran");
    assert!(entry.provenance.speedup_x >= 1.05, "and it is faster: {:.2}x", entry.provenance.speedup_x);
    assert_eq!(entry.key, dossier.key());
    let root = scratch("repair");
    let cache = HardCache::open(root.join("superopt"), None);
    cache.put(&entry).unwrap();
    assert_eq!(cache.get(entry.key).as_ref(), Some(&entry), "admitted to the hard cache");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------- 5. guard pages

#[cfg(unix)]
#[test]
fn verify_catches_oob_read_via_guard_page_without_crashing() {
    isolated_test!(verify_catches_oob_read_via_guard_page_without_crashing);
    let abi = sum_u8_abi();
    let xs = [1u8, 2, 3];
    assert_eq!(base_sum_u8(xs.as_ptr(), 3), 6);
    let baseline = base_sum_u8 as extern "C" fn(*const u8, usize) -> u64 as usize as u64;
    let cfg = VerifyConfig { fuzz_cases: 64, min_speedup: 0.0, bench_rounds: 1, bench_target_ns: 10_000, ..VerifyConfig::default() };
    let cases = generate_cases(&abi, &[], cfg.fuzz_cases, cfg.seed);
    let is_fault_sig = |s: i32| s == 11 || s == 10 || s == 7;
    for (kind, what) in [(1u8, "one byte past the end"), (2, "one byte before the start")] {
        match verify_and_bench_candidate(sum_u8(kind), &abi, baseline, &cases, &[], &cfg) {
            Err(VerifyFailure::HardwareFault { signal, pc_offset, fault_addr, .. }) => {
                assert!(is_fault_sig(signal), "{}: a memory fault, got signal {}", what, signal);
                assert!(pc_offset.is_some(), "{}: the fault is in the candidate's code", what);
                assert!(fault_addr != 0, "{}: the address it touched is known", what);
            }
            other => panic!("{}: expected a hardware fault, got {:?}", what, other.map(|v| v.speedup_x)),
        }
    }
    // the process is whole, and the gates still pass correct code
    let ok = verify_and_bench_candidate(sum_u8(0), &abi, baseline, &cases, &[], &cfg).expect("a correct candidate passes after the faults");
    assert_eq!(ok.cases_run as usize, cases.len());
}

// ---------------------------------------------------------------- 6. callee-saved canaries

#[cfg(unix)]
#[test]
fn verify_catches_callee_saved_register_clobber() {
    isolated_test!(verify_catches_callee_saved_register_clobber);
    let abi = AbiContract::host(&[("x", "u64", AbiClass::Int { bits: 64, signed: false })], Some(("u64", AbiClass::Int { bits: 64, signed: false })), Vec::new()).unwrap();
    assert_eq!(base_zero(5), 0);
    let baseline = base_zero as extern "C" fn(u64) -> u64 as usize as u64;
    let cfg = VerifyConfig { fuzz_cases: 16, min_speedup: 0.0, bench_rounds: 1, bench_target_ns: 10_000, ..VerifyConfig::default() };
    let cases = generate_cases(&abi, &[], cfg.fuzz_cases, cfg.seed);
    #[cfg(target_arch = "aarch64")]
    let (clobbers, keeps): (&[(&str, &str, Option<u64>)], &str) = (
        &[("mov x19, #7\nmov x0, #0\nret\n", "x19", Some(7)), ("fmov d8, xzr\nmov x0, #0\nret\n", "d8", Some(0)), ("sub sp, sp, #16\nmov x0, #0\nret\n", "sp", None)],
        "str x19, [sp, #-16]!\nmov x19, #5\nmov x0, #0\nldr x19, [sp], #16\nret\n",
    );
    #[cfg(not(target_arch = "aarch64"))]
    let (clobbers, keeps): (&[(&str, &str, Option<u64>)], &str) = (
        &[("mov ebx, 7\nxor eax, eax\nret\n", "rbx", Some(7)), ("xor r15d, r15d\nxor eax, eax\nret\n", "r15", Some(0))],
        "push rbx\nmov ebx, 5\nxor eax, eax\npop rbx\nret\n",
    );
    for (src, want, actual_want) in clobbers {
        match verify_and_bench_candidate(src, &abi, baseline, &cases, &[], &cfg) {
            Err(VerifyFailure::CalleeSavedClobbered { reg, expected, actual }) => {
                assert_eq!(&reg, want, "the exact register");
                assert_ne!(expected, actual);
                if let Some(a) = actual_want {
                    assert_eq!(actual, *a, "what it was left holding");
                    assert!(expected >> 48 != 0, "it held a poison value, not a plausible one");
                }
            }
            other => panic!("{}: expected a clobber, got {:?}", want, other.map(|v| v.speedup_x)),
        }
    }
    verify_and_bench_candidate(keeps, &abi, baseline, &cases, &[], &cfg).expect("a callee that saves and restores the register passes");
}

// ---------------------------------------------------------------- 7. gate 3

#[cfg(unix)]
#[test]
fn verify_rejects_slower_candidate_and_accepts_faster_real_asm() {
    isolated_test!(verify_rejects_slower_candidate_and_accepts_faster_real_asm);
    let abi = sum_u32_abi();
    // the baseline: a one-element-per-iteration scalar loop, placed as candidates are
    let base_code = assemble_source(&sum_u32_scalar(false), &[]).unwrap();
    let base = exec::ExecMem::new(&base_code.code, |_, _| Ok(())).unwrap();
    let cfg = VerifyConfig { fuzz_cases: 128, ..VerifyConfig::default() };
    let cases = generate_cases(&abi, &[], cfg.fuzz_cases, cfg.seed);
    match verify_and_bench_candidate(&sum_u32_scalar(true), &abi, base.addr(), &cases, &[], &cfg) {
        Err(VerifyFailure::SpeedupTooLow { speedup_x, required_x, baseline_ns, opt_ns }) => {
            assert!(speedup_x < 1.0 && required_x == 1.05, "a divide in the chain is slower: {:.2}x", speedup_x);
            assert!(opt_ns > baseline_ns);
        }
        other => panic!("expected the slower candidate refused, got {:?}", other.map(|v| v.speedup_x)),
    }
    let v = verify_and_bench_candidate(&sum_u32_fast(false), &abi, base.addr(), &cases, &[], &cfg).unwrap_or_else(|f| panic!("the vector kernel was refused: {}", f));
    assert!(v.speedup_x >= 1.05, "{:.2}x", v.speedup_x);
    // and it runs: placed, called, right
    let fast = exec::ExecMem::new(&v.assembled.code, |b, at| v.assembled.patch(b, at, &[])).unwrap();
    let f = unsafe { std::mem::transmute::<u64, extern "C" fn(*const u32, usize) -> u64>(fast.addr()) };
    for n in [0usize, 1, 17, 1000, 4099] {
        let xs: Vec<u32> = (0..n as u32).map(|i| i.wrapping_mul(2_654_435_761)).collect();
        assert_eq!(f(xs.as_ptr(), n), xs.iter().map(|&x| x as u64).sum::<u64>(), "n={}", n);
    }
}

// ---------------------------------------------------------------- 8. the JIT link

#[cfg(unix)]
#[test]
fn end_to_end_relax_jit_slot_links_from_hard_cache() {
    isolated_test!(end_to_end_relax_jit_slot_links_from_hard_cache);
    crate::borrowck::lazy::disable_gandalf();
    let root = scratch("e2e");
    let hard_dir = root.join("home/.makepad/relax/superopt");
    let regular = root.join("regular-cache");
    std::env::set_var("RELAX_SUPEROPT_DIR", &hard_dir);
    std::env::set_var("RELAX_SUPEROPT", "lookup");
    std::env::set_var("RELAX_CACHE_DIR", &regular);

    // run 1: the slot's own code is the baseline a verified candidate must match
    let (u1, id1) = unit_at(&root.join("run1"), "superopt_e2e", SUM_SQ, "sum_sq");
    let base1 = build(u1, id1);
    let f1 = unsafe { std::mem::transmute::<u64, extern "C" fn(u64) -> u64>(base1) };
    assert_eq!(f1(10), sum_sq(10), "the JIT's own code");
    {
        let up = u1 as *mut crate::jit::Unit;
        crate::owner::call(crate::owner::Class::Program, || {
            let c = crate::cache::Cache::open_in(unsafe { &*up }, crate::cache::Mode::On, regular.clone()).unwrap();
            drop(c);
        });
    }
    let facts = slot_facts(u1, id1).unwrap();
    let mut dossier = slot_dossier(u1, id1).unwrap_or_else(|| dossier_for("sum_sq", &facts.rust_source, facts.abi.clone()));
    dossier.canonical_fn = facts.canonical_fn.clone();
    dossier.orig_source_hash = facts.source_hash;
    dossier.abi = facts.abi.clone().with_range(0, 0, 300);
    assert!(dossier.render_prompt(None).contains("sum_sq"), "the dossier names the fn");
    let rc = RepairConfig { verify: VerifyConfig { fuzz_cases: 512, min_speedup: 0.0, ..VerifyConfig::default() }, max_repair_rounds: 0 };
    let cases = generate_cases(&dossier.abi, &[], rc.verify.fuzz_cases, rc.verify.seed);
    let entry = superopt_with_repair(&ScriptOracle::new(&[SUM_SQ_ASM]), &dossier, base1, &cases, &[], &rc).unwrap_or_else(|f| panic!("refused: {:?}", f));
    assert_eq!(entry.key, facts.key, "the entry is filed under the slot's key");
    HardCache::open(&hard_dir, None).put(&entry).unwrap();

    // the regular cache goes completely; a fresh unit in another checkout starts
    assert!(regular.exists());
    std::fs::remove_dir_all(&regular).unwrap();
    let (u2, id2) = unit_at(&root.join("run2/checkout"), "superopt_e2e", SUM_SQ, "sum_sq");
    let base2 = build(u2, id2);
    // the O3 hook (as the tier-up and the warm link call it) links the slot from the hard cache
    let up2 = u2 as *mut crate::jit::Unit;
    crate::owner::call(crate::owner::Class::Program, || unsafe { on_o3_installed(up2, id2) });
    let at = u2.fns[id2 as usize].code;
    assert_ne!(at, base2, "the slot runs the superoptimised code");
    assert_eq!(crate::jit::slot_word(u2, id2), at, "its slot word moved to it");
    assert!(u2.fns[id2 as usize].o3.load(std::sync::atomic::Ordering::Relaxed));
    let code = unsafe { std::slice::from_raw_parts(at as *const u8, u2.fns[id2 as usize].code_len as usize) };
    assert_eq!(code, &assemble_source(SUM_SQ_ASM, &[]).unwrap().code[..], "the entry's machine code");
    let thunk = unsafe { std::mem::transmute::<u64, extern "C" fn(u64) -> u64>(u2.slots.thunk(id2)) };
    for n in [0u64, 1, 2, 17, 300, 100_000] {
        assert_eq!(thunk(n), sum_sq(n), "calls through the slot get the right result, n={}", n);
    }
    assert!(!regular.exists(), "nothing of it came from the regular cache");
    assert_eq!(HardCache::open(&hard_dir, None).stats().linked, 1, "the link left its fast-link copy");

    // rollback: the code it replaced runs again at once
    assert!(rollback_slot(u2, id2));
    assert_eq!(u2.fns[id2 as usize].code, base2);
    assert_eq!(crate::jit::slot_word(u2, id2), base2);
    assert_eq!(thunk(17), sum_sq(17));
    // and links again (layer 2 now)
    assert!(link_slot(u2, id2, &HardCache::open(&hard_dir, None)).unwrap().is_some());

    // an edited body misses: its own code stays, the old entry is kept
    let edited = SUM_SQ.replace("s + i * i", "s + i * i + 1");
    let (u3, id3) = unit_at(&root.join("run3"), "superopt_e2e", &edited, "sum_sq");
    let base3 = build(u3, id3);
    let up3 = u3 as *mut crate::jit::Unit;
    crate::owner::call(crate::owner::Class::Program, || unsafe { on_o3_installed(up3, id3) });
    assert_eq!(u3.fns[id3 as usize].code, base3, "an edited fn falls back to its own code");
    let f3 = unsafe { std::mem::transmute::<u64, extern "C" fn(u64) -> u64>(u3.slots.thunk(id3)) };
    assert_eq!(f3(5), (0..5u64).map(|i| i * i + 1).sum::<u64>(), "and computes the edited body");
    assert_eq!(HardCache::open(&hard_dir, None).list(), vec![(entry.key, false)], "the entry for the old source stays");
    let _ = std::fs::remove_dir_all(&root);
}
