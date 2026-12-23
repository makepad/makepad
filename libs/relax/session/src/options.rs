//! Frozen output inputs, owned by the driver and passed to compiler consumers.
//! rustc: compiler/rustc_session/src/session.rs:90-93 (session ownership),
//! compiler/rustc_session/src/options.rs:222-259 (whole-options dependency hash).
use crate::sip::Sip128;

/// The error inline assembly in crate `krate` gets under `--no-asm`.
pub fn asm_blocked(krate: &str) -> String {
    format!("inline assembly (asm!, global_asm!, naked_asm!) in crate `{}` is blocked by `--no-asm` (RELAX_NO_ASM=1)", krate)
}
/// The error a program whose dependencies compile C gets without `--allow-c`.
/// No-codegen mode (`Options::no_codegen`) as the environment `get` asks for it: always on iOS and
/// tvOS, where a signed app cannot map executable memory; `RELAX_NO_CODEGEN=1` elsewhere.
pub fn no_codegen_env(get: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    cfg!(any(target_os = "ios", target_os = "tvos")) || get("RELAX_NO_CODEGEN").is_some_and(|v| !v.is_empty() && v != "0")
}

pub const C_GATE: &str = "is built only with `--allow-c`: cargo and the system C compiler build it, and its library is linked into the run";

/// A module call's fuel when no `--allow-module-fuel=<n>` sets it (`RuntimeOptions::module_fuel`).
pub const MODULE_FUEL: i64 = 4_000_000_000;

/// What the person grants an invocation: what opens the confinement of `makepad run` (C builds, a
/// module's checks and its fuel), each a word before `--` and an environment name. Under
/// `makepad run` (Policy::Sandboxed) the words are the only source: a host drops the names from
/// its environment at its start, each said in one line (relax-compiler `session_from_env`), and a
/// child of the run gets the words its parent Relax writes (the self-exec line and a restart all
/// of them; a build script's host and a test's package binary `--allow-c`). Bare `relax`
/// (Policy::Open) reads the names too. A word ending in `=` takes a value; any other `--allow-`
/// word is an error (`apply_grant`).
pub const GRANTS: [(&str, &str); 5] = [
    ("--allow-c", "RELAX_ALLOW_C"),
    ("--allow-host-modules", "RELAX_MODULES_TRUSTED"),
    ("--allow-unchecked-modules", "RELAX_SANDBOX_NOCHECK"),
    ("--allow-unmetered-modules", "RELAX_SANDBOX_FUEL"),
    ("--allow-module-fuel=", "RELAX_MODULE_FUEL"),
];

/// A word of the command line before `--` that names a grant (`GRANTS`, `apply_grant`).
pub fn is_grant_word(word: &str) -> bool {
    word.starts_with("--allow-")
}

/// `word` (one before `--`) as a grant into `options` and `runtime`: Ok(true) when it is one,
/// Ok(false) when it is no `--allow-` word, an error naming it when it is one but no grant, or
/// its value does not parse.
pub fn apply_grant(word: &str, options: &mut Options, runtime: &mut RuntimeOptions) -> Result<bool, String> {
    if !is_grant_word(word) {
        return Ok(false);
    }
    if let Some(n) = word.strip_prefix(GRANTS[4].0) {
        runtime.module_fuel = n.parse().map_err(|_| format!("`{word}`: the fuel is a whole number of loop iterations"))?;
        return Ok(true);
    }
    match word {
        "--allow-c" => options.allow_c = true,
        "--allow-host-modules" => options.modules_trusted = true,
        "--allow-unchecked-modules" => options.sandbox_nocheck = true,
        "--allow-unmetered-modules" => options.sandbox_fuel = false,
        _ => {
            let known: Vec<String> = GRANTS.iter().map(|(w, _)| if w.ends_with('=') { format!("{w}<n>") } else { w.to_string() }).collect();
            return Err(format!("`{word}` is no grant (the grants are {})", known.join(", ")));
        }
    }
    Ok(true)
}

/// The words of the grants `options` and `runtime` hold, in `GRANTS` order: what a child that
/// is this run again gets on its command line.
pub fn grant_words(options: &Options, runtime: &RuntimeOptions) -> Vec<String> {
    let mut out = Vec::new();
    for (on, word) in [(options.allow_c, GRANTS[0].0), (options.modules_trusted, GRANTS[1].0), (options.sandbox_nocheck, GRANTS[2].0), (!options.sandbox_fuel, GRANTS[3].0)] {
        if on {
            out.push(word.to_string());
        }
    }
    if runtime.module_fuel != MODULE_FUEL {
        out.push(format!("{}{}", GRANTS[4].0, runtime.module_fuel));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Borrowck { Off, Moves, Full }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorrowckAll { Default, Nongeneric, Std, All }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckTarget { Host, MacosArm64, LinuxX64, WindowsX64, WindowsX64Msvc, AndroidArm64, IosArm64, Web(PtrWidth), LinuxArm64 }
/// The web target's pointer width, a parameter of the target (`wasm32-unknown-unknown` /
/// `wasm64-unknown-unknown`): usize, isize and pointers are 4 or 8 bytes, every layout is rustc's
/// for that triple, and the trace host runs the program in that mode (32: pointers are offsets into
/// the linear memory's window; 64: native pointers inside it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtrWidth { W32, W64 }
/// Thread profile of a web target. The default wasm target and exported pages are
/// single-threaded; cargo-makepad-style checks opt into atomics explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebThreads { Off, On }
impl PtrWidth {
    /// size_of::<usize>() (and of a thin pointer)
    pub fn bytes(self) -> u32 {
        match self {
            PtrWidth::W32 => 4,
            PtrWidth::W64 => 8,
        }
    }
}
impl CheckTarget {
    /// The targets Relax runs on (and checks for), by triple: `RELAX_CHECK_TARGET` and `makepad host-gen`.
    pub const TRIPLES: [(&'static str, CheckTarget); 7] = [
        ("aarch64-apple-darwin", CheckTarget::MacosArm64),
        ("x86_64-unknown-linux-gnu", CheckTarget::LinuxX64),
        ("aarch64-unknown-linux-gnu", CheckTarget::LinuxArm64),
        ("x86_64-pc-windows-gnu", CheckTarget::WindowsX64),
        ("x86_64-pc-windows-msvc", CheckTarget::WindowsX64Msvc),
        ("aarch64-linux-android", CheckTarget::AndroidArm64),
        ("aarch64-apple-ios", CheckTarget::IosArm64),
    ];
    /// The web targets, by pointer width: the program's crates are read as a web build reads
    /// them (cfg(target_family = "wasm"), the web platform backend), every layout is rustc's for
    /// the triple, and this machine's JIT runs them in the trace host (`makepad-web-trace`). Not
    /// host-gen targets.
    pub const WEB_TRIPLES: [(&'static str, PtrWidth); 2] = [("wasm32-unknown-unknown", PtrWidth::W32), ("wasm64-unknown-unknown", PtrWidth::W64)];
    /// The web target's pointer width, None for the native targets.
    pub fn web(self) -> Option<PtrWidth> {
        match self {
            CheckTarget::Web(w) => Some(w),
            _ => None,
        }
    }
    /// The triple of a web target.
    pub fn web_triple(w: PtrWidth) -> &'static str {
        Self::WEB_TRIPLES.iter().find(|(_, x)| *x == w).unwrap().0
    }
    /// The triple a session checks and compiles for (`Options::target`): Host is the machine's.
    pub fn triple(self) -> &'static str {
        match self {
            CheckTarget::Web(w) => Self::web_triple(w),
            CheckTarget::Host if cfg!(all(target_os = "linux", target_arch = "aarch64")) => "aarch64-unknown-linux-gnu",
            CheckTarget::Host if cfg!(target_os = "android") => "aarch64-linux-android",
            CheckTarget::Host if cfg!(all(target_os = "macos", target_arch = "aarch64")) => "aarch64-apple-darwin",
            CheckTarget::Host if cfg!(target_os = "ios") => "aarch64-apple-ios",
            CheckTarget::Host if cfg!(all(windows, target_env = "msvc")) => "x86_64-pc-windows-msvc",
            CheckTarget::Host if cfg!(windows) => "x86_64-pc-windows-gnu",
            CheckTarget::Host => "x86_64-unknown-linux-gnu",
            native => Self::TRIPLES.iter().find(|(_, c)| *c == native).unwrap().0,
        }
    }
    pub fn from_triple(triple: &str) -> Option<CheckTarget> {
        if let Some((_, w)) = Self::WEB_TRIPLES.iter().find(|(t, _)| *t == triple) {
            return Some(CheckTarget::Web(*w));
        }
        Self::TRIPLES.iter().find(|(t, _)| *t == triple).map(|(_, c)| *c)
    }

    /// Supported native triples followed by web triples, in table order.
    pub fn supported_triples() -> impl Iterator<Item = &'static str> {
        Self::TRIPLES.iter().map(|(t, _)| *t).chain(Self::WEB_TRIPLES.iter().map(|(t, _)| *t))
    }

    fn supported_triples_list() -> String {
        Self::supported_triples().collect::<Vec<_>>().join(", ")
    }

    /// An unset or empty `RELAX_CHECK_TARGET` selects the host. Any other value must name a
    /// supported target.
    pub fn from_env_value(value: Option<&std::ffi::OsStr>) -> Result<CheckTarget, String> {
        let Some(os) = value.filter(|v| !v.is_empty()) else {
            return Ok(CheckTarget::Host);
        };
        let Some(s) = os.to_str() else {
            return Err(format!("RELAX_CHECK_TARGET is not valid UTF-8 ({os:?}); supported targets: {}", Self::supported_triples_list()));
        };
        Self::from_triple(s).ok_or_else(|| format!("unknown RELAX_CHECK_TARGET `{s}`; supported targets: {}", Self::supported_triples_list()))
    }

    /// An explicit target flag must name a supported native or web triple.
    pub fn parse_triple(triple: &str) -> Result<CheckTarget, String> {
        Self::from_triple(triple).ok_or_else(|| format!("unknown target `{triple}`; supported targets: {}", Self::supported_triples_list()))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ctfe { Off, Check, On }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier0Baseline { Off, Startup, Always }
/// How much the JIT compiles ahead of the program's calls (`makepad run --ahead=<level>`,
/// `RELAX_AHEAD`). Every level compiles what runs on its first call and tiers hot code up to
/// O3; they differ in the work done for code that has not run yet (jit::AheadPolicy).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AheadLevel {
    /// iteration: only what ran (plus the startup image and O3 for what is hot)
    Minimal,
    /// the default: a bounded, prioritised compile-ahead of what the UI is about to need
    Balanced,
    /// a background AOT pass at worker priority: everything reachable from what ran, on every
    /// worker the policy allows
    AotMax,
    /// the same coverage as AotMax, slowly: few workers, every background compile thread in the
    /// OS's background class (macOS QOS_CLASS_BACKGROUND on efficiency cores, Linux SCHED_IDLE,
    /// Windows EcoQoS); left running a few minutes, the warm cache then holds all of it
    AotMin,
}
impl AheadLevel {
    pub fn name(self) -> &'static str {
        match self { AheadLevel::Minimal => "minimal", AheadLevel::Balanced => "balanced", AheadLevel::AotMax => "aot-max", AheadLevel::AotMin => "aot-min" }
    }
    pub fn parse(v: &str) -> Option<AheadLevel> {
        match v { "minimal" => Some(AheadLevel::Minimal), "balanced" => Some(AheadLevel::Balanced), "aot-max" => Some(AheadLevel::AotMax), "aot-min" => Some(AheadLevel::AotMin), _ => None }
    }
}

/// Effective machine capabilities; detected once by codegen before freezing Options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuFeatures {
    pub avx: bool,
    pub bmi2: bool,
    pub popcnt: bool,
    pub lzcnt: bool,
    pub bmi1: bool,
    /// FMA3 (vfmadd*) next to AVX: the fused multiply-add intrinsics lower to hardware
    pub fma: bool,
    /// AVX2 next to AVX: per-lane variable vector shifts (vpsllv*, vpsrlv*, vpsravd)
    pub avx2: bool,
    /// AVX-512F + AVX-512VL (OS-enabled): EVEX encodings reach xmm16..xmm31, so the register
    /// allocator gets 16 more float/vector registers (x64 reg_config)
    pub avx512: bool,
    /// AVX-512BW next to `avx512`: the byte and word EVEX forms (vmovdqu8 / vmovdqu16, the byte
    /// and word lane ops) and the 32- and 64-bit opmask moves (kmovd / kmovq)
    pub avx512bw: bool,
    /// AVX-512DQ next to `avx512`: the quadword multiply and conversions (vpmullq, vcvtqq2pd) and
    /// the byte opmask moves (kmovb)
    pub avx512dq: bool,
    /// MOVBE: a load that reverses the bytes (x64 `movbe`)
    pub movbe: bool,
    /// ARM64 target LSE support for a cross-target JIT cache. None uses the native probe.
    pub arm_lse: Option<bool>,
    /// ARM64 target FEAT_DotProd (sdot / udot). None uses the native probe unless `arm_lse` is
    /// set (a cross-target or AOT image: then none).
    pub arm_dotprod: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// `--verbose` / `RELAX_VERBOSE=1`: informational diagnostics only, not a codegen input.
    pub verbose: bool,
    /// `RELAX_CHECK_WINDOWS`; default `false`.
    pub check_windows: bool,
    /// `--no-asm` / `RELAX_NO_ASM=1` (sandboxed uses): `asm!`, `global_asm!` and
    /// `naked_asm!` are an error naming the crate and the flag. Default `false`: inline assembly
    /// is assembled (backend asm).
    pub no_asm: bool,
    /// `--allow-c` (a grant: `GRANTS`): dependencies whose build script compiles C are built
    /// by cargo and the system C compiler and linked in (front native.rs); without it they are an
    /// error naming the flag. Default `false`.
    pub allow_c: bool,
    /// `RELAX_NO_AVX`; default `false`.
    pub no_avx: bool,
    /// `RELAX_NO_AVX512`; default `false`: no xmm16..31 (CpuFeatures::avx512).
    pub no_avx512: bool,
    /// `RELAX_NO_BITOPS`; default `false`.
    pub no_bitops: bool,
    /// `RELAX_NO_BLOCK_FREQ`; default `false`.
    pub no_block_freq: bool,
    /// `RELAX_PGO=1`; default `false`: the counted tier (block counts from running code, then an
    /// O3 build from them) is opt-in. Without it hot code goes to O3 on static frequencies.
    pub pgo: bool,
    /// `RELAX_NO_BMI2`; default `false`.
    pub no_bmi2: bool,
    /// `RELAX_NO_COALESCE`; default `false`.
    pub no_coalesce: bool,
    /// `RELAX_NO_FULL_UNROLL`; default `false`.
    pub no_full_unroll: bool,
    /// `RELAX_NO_IV_RANGES`; default `false`.
    pub no_iv_ranges: bool,
    /// `RELAX_NO_JUMP_TABLES`; default `false`.
    pub no_jump_tables: bool,
    /// `RELAX_NO_LAYOUT_FN`; default `None`.
    pub no_layout_fn: Option<String>,
    /// `RELAX_NO_NOALIAS`; default `false`.
    pub no_noalias: bool,
    /// `RELAX_NO_QUICK_RA`; default `false`: baseline code takes the full register allocator.
    pub no_quick_ra: bool,
    /// `RELAX_NO_RANGES`; default `false`.
    pub no_ranges: bool,
    /// `RELAX_NO_RCX`; default `false`.
    pub no_rcx: bool,
    /// `RELAX_NO_REMAT`; default `false`.
    pub no_remat: bool,
    /// `RELAX_NO_SIMD`; default `false`.
    pub no_simd: bool,
    /// `RELAX_NO_SLOT_SHARE`; default `false`.
    pub no_slot_share: bool,
    /// `RELAX_NO_SPLIT`; default `false`.
    pub no_split: bool,
    /// `RELAX_NO_STORE_MERGE`; default `false`.
    pub no_store_merge: bool,
    /// `RELAX_NO_THROUGH`; default `false`.
    pub no_through: bool,
    /// `RELAX_NO_UNROLL`; default `false`.
    pub no_unroll: bool,
    /// `RELAX_NO_VECTORIZE`; default `false`.
    pub no_vectorize: bool,
    /// `RELAX_NO_WINDOWS`; default `false`.
    pub no_windows: bool,
    /// `RELAX_O1`: default startup; `0` disables; `always` exercises
    /// baseline in standalone test/check drivers which have no startup phase.
    pub t0_baseline: Tier0Baseline,
    /// `RELAX_BORROWCK_INSTANCES`; default `false`.
    pub borrowck_instances: bool,
    /// `RELAX_LIVE_STREAM`; default `false`.
    pub live_stream: bool,
    /// `RELAX_GANDALF`; default `true`.
    pub gandalf: bool,
    /// `RELAX_DERIVES`; default `true`.
    pub derives: bool,
    /// `RELAX_LAZY_BODIES`; default `true`.
    pub lazy_bodies: bool,
    /// Eager source selection: false for every user-facing mode (run, check, serve). Set only
    /// internally (single-crate loaders without a preload graph, RELAX_LAZY_VERIFY's eager
    /// replay); its deletion is the next step. Part of the compiler/cache identity.
    pub source_eager: bool,
    /// Outline Rust modules and select them in the demand closure; the post-boot loader brings
    /// in the rest. The one user-facing mode (true).
    pub rs_lazy: bool,
    /// `RELAX_LAZY_MACRO_OUTPUT`; default `true`.
    pub lazy_macro_output: bool,
    /// `RELAX_NATIVE_BITFLAGS`; default `true`.
    pub native_bitflags: bool,
    /// `RELAX_PRE_DERIVES`; default `true`.
    pub pre_derives: bool,
    /// Whether a module call runs on fuel; `--allow-unmetered-modules` (a grant: `GRANTS`) turns
    /// it off. Default `true`.
    pub sandbox_fuel: bool,
    /// `RELAX_SPEC`; default `true`.
    pub spec: bool,
    /// `RELAX_O3`; default `true`. `RELAX_O3=0` turns tier-up off entirely: no count stubs and no
    /// O3 queue, so neither the O3 builds nor the O2 builds of slow baseline code that come with it.
    /// In bench_rt's runs its code was baseline or O1, never O2, and which functions got O1 differed
    /// from one cold cache to the next (one kernel 1.7 ms against 27): no stand-in for O2 code in an
    /// A/B, and a spread of its own.
    pub tier1: bool,
    /// `RELAX_TYCK_AHEAD`; default `true`.
    pub tyck_ahead: bool,
    /// `RELAX_UNWIND`; default `true`.
    pub unwind: bool,
    /// `RELAX_NO_CODEGEN=1`: the process makes no machine code (the platforms without
    /// writable+executable memory, iOS): every function runs in the threaded interpreter
    /// (codegen interp.rs), the runtime glue is the precompiled set (jit/static_glue.rs), and any
    /// write to code memory is an error. The code cache holds the interpreter's
    /// relocatable form (codegen interp/blob.rs); O3 builds are threaded code too (the interpreter's
    /// count stubs and loop counters queue them). Default `false`.
    pub no_codegen: bool,
    /// A live session (hot reload, watcher): `makepad run` of a working tree, `makepad live`; never
    /// from the environment. Default `false`.
    pub live: bool,
    /// `--allow-host-modules` (a grant: `GRANTS`): a module runs as host code, unconfined
    /// (diagnosis only). Default `false`.
    pub modules_trusted: bool,
    /// `--allow-unchecked-modules` (a grant: `GRANTS`): a module's source is not refused at its
    /// load, its memory still confined (tests of the confinement alone). Default `false`.
    pub sandbox_nocheck: bool,
    /// `RELAX_BORROWCK_ONLY`; default `None`.
    pub borrowck_only: Option<String>,
    /// `RELAX_LAYOUT_ONLY`; default `None`.
    pub layout_only: Option<String>,
    /// `RELAX_NOHINT`; default `None`.
    pub nohint: Option<String>,
    /// `RELAX_NOINL`; default `None`.
    pub noinl: Option<String>,
    /// `RELAX_NOINL_CALLEE`; default `None`.
    pub noinl_callee: Option<String>,
    /// `RELAX_RELAXED`; default `None`.
    pub relaxed: Option<String>,
    /// `RELAX_UNROLL_ONLY`; default `None`.
    pub unroll_only: Option<String>,
    /// `RELAX_PERTURB`; default `0`.
    pub perturb: u64,
    /// `RELAX_SPEC_DEPTH`; default `3`.
    pub spec_depth: u8,
    /// `RELAX_SPEC_HOT_FROM`; default `2`.
    pub spec_hot_from: u8,
    /// `RELAX_SPEC_TTL_MS`; default `2000`.
    pub spec_ttl_ms: u64,
    /// `RELAX_O3_CALLS`; default `2000`: the O3 threshold as the decayed cost of this many
    /// calls of a small fn (jit.rs Tier1Cfg).
    pub tier1_calls: u64,
    /// `RELAX_CORE_HINT`; default `None`.
    pub core_hint: Option<bool>,
    /// `RELAX_SPEC_HOT`; default `None`.
    pub spec_hot: Option<bool>,
    /// `RELAX_SANDBOX_OPT`; default `None`.
    pub sandbox_opt: Option<bool>,
    /// `RELAX_INLINE_SRC`; default `None`.
    pub inline_src: Option<u32>,
    /// `RELAX_INLINE_LEAF`; default `(40, 8)`.
    pub inline_leaf: (usize, usize),
    /// `RELAX_OPT`; default `Vec::new()`.
    pub opt: Vec<String>,
    /// `RELAX_A64`; default `Vec::new()`.
    pub a64: Vec<String>,
    /// `RELAX_BORROWCK`; default `Borrowck::Full`.
    pub borrowck: Borrowck,
    /// `RELAX_BORROWCK_ALL`; default `BorrowckAll::Default`.
    pub borrowck_all: BorrowckAll,
    /// `RELAX_CHECK_TARGET`; default `CheckTarget::Host`.
    pub check_target: CheckTarget,
    /// `RELAX_WEB_THREADS=1` selects atomics; the default is rustc's unthreaded wasm cfg.
    pub web_threads: WebThreads,
    /// `RELAX_CTFE`; default `Ctfe::On`.
    pub ctfe: Ctfe,
    /// Set by `makepad check` only: loops count their iterations while a constant is evaluated,
    /// so one that never ends is rustc's `long_running_const_eval` error (the interpreter's
    /// terminator limit) instead of a hang. Changes the compiled code.
    pub const_fuel: bool,
    /// `RELAX_TINY_CONST_EVAL_LIMIT=1`: rustc's `-Z tiny-const-eval-limit`, a constant's evaluation
    /// reaches `long_running_const_eval` after 20 steps instead of 2,000,000, and the progress
    /// warnings start there (tests of the boundary). Changes no compiled code.
    pub tiny_const_eval_limit: bool,
    /// A check of a build (internal: `RELAX_CHECK_BUILD=1`, the rustc UI suite's build-fail
    /// cases): after the analyses, rustc's monomorphization collector reduced to its constants and
    /// its recursion limit runs too (check.rs mono_check), as rustc's codegen reports them. `makepad
    /// check` is cargo check: its errors are the analyses', and post-monomorphization errors appear
    /// when the program is built or run. Changes no compiled code.
    pub post_mono: bool,
    /// Default `false`: the quick allocation round (no live-range splitting) also coalesces
    /// copies. Compute kernels set it.
    pub ra_quick_coalesce: bool,
    /// Default `false`: float identities that would return a NaN operand
    /// unquieted (`x * 1.0`, `x / 1.0`, `x - 0.0`, `x + -0.0` -> x; the hardware op quiets a
    /// signaling NaN) stay ops. Compute kernels set it: their results are bit-specified (the
    /// interpreter's), and Rust leaves the payload unspecified, so Relax's tiers fold them.
    pub nan_exact: bool,
    /// `RELAX_XCRATE_HOT_RATIO=<f32>` (ablation sweeps): the site frequency relative to its
    /// caller's entry at which a profiled O3 build inlines a cross-crate callee past the crate
    /// boundary's size wall (codegen `XCratePolicy::hot_freq_ratio`). None: the policy's default.
    pub xcrate_hot_ratio: Option<f32>,
    /// `RELAX_XCRATE_MAX_INSTS=<n>` (ablation sweeps): the largest cross-crate callee such a site
    /// takes (codegen `XCratePolicy::max_hot_insts`). None: the policy's default.
    pub xcrate_max_hot_insts: Option<usize>,
    /// `--cfg <name>` / `--cfg name="value"` of `makepad run|check` (what `RUSTFLAGS=--cfg` is to
    /// cargo), as `name` / `name=value` entries added to the cfg set the program is read with.
    pub cfgs: Vec<String>,
    /// Effective target triple: the check target's (CheckTarget::triple), the machine's by
    /// default, so a session no driver finalized reads and checks code for one machine.
    pub target: String,
    pub cpu: CpuFeatures,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            verbose: false,
            check_windows: false,
            no_asm: false,
            allow_c: false,
            no_avx: false,
            no_avx512: false,
            no_bitops: false,
            no_block_freq: false,
            pgo: false,
            no_bmi2: false,
            no_coalesce: false,
            no_full_unroll: false,
            no_iv_ranges: false,
            no_jump_tables: false,
            no_layout_fn: None,
            no_noalias: false,
            no_ranges: false,
            no_quick_ra: false,
            no_rcx: false,
            no_remat: false,
            no_simd: false,
            no_slot_share: false,
            no_split: false,
            no_store_merge: false,
            no_through: false,
            no_unroll: false,
            no_vectorize: false,
            no_windows: false,
            t0_baseline: Tier0Baseline::Startup,
            borrowck_instances: false,
            live_stream: false,
            gandalf: true,
            derives: true,
            lazy_bodies: true,
            source_eager: false,
            rs_lazy: true,
            lazy_macro_output: true,
            native_bitflags: true,
            pre_derives: true,
            sandbox_fuel: true,
            spec: true,
            tier1: true,
            tyck_ahead: true,
            unwind: true,
            no_codegen: false,
            live: false,
            modules_trusted: false,
            sandbox_nocheck: false,
            borrowck_only: None,
            layout_only: None,
            nohint: None,
            noinl: None,
            noinl_callee: None,
            relaxed: None,
            unroll_only: None,
            perturb: 0,
            spec_depth: 3,
            spec_hot_from: 2,
            spec_ttl_ms: 2000,
            tier1_calls: 2000,
            core_hint: None,
            spec_hot: None,
            sandbox_opt: None,
            inline_src: None,
            inline_leaf: (40, 8),
            opt: Vec::new(),
            a64: Vec::new(),
            borrowck: Borrowck::Full,
            borrowck_all: BorrowckAll::Default,
            check_target: CheckTarget::Host,
            web_threads: WebThreads::Off,
            ctfe: Ctfe::On,
            const_fuel: false,
            tiny_const_eval_limit: false,
            post_mono: false,
            ra_quick_coalesce: false,
            nan_exact: false,
            xcrate_hot_ratio: None,
            xcrate_max_hot_insts: None,
            cfgs: Vec::new(),
            target: CheckTarget::Host.triple().to_string(),
            cpu: CpuFeatures::default(),
        }
    }
}

impl Options {
    /// One `--cfg` value as a cfg set entry: `name` or `name="value"` (-> `name=value`).
    pub fn cfg_entry(v: &str) -> String {
        match v.split_once('=') {
            Some((k, val)) => format!("{}={}", k.trim(), val.trim().trim_matches('"')),
            None => v.trim().to_string(),
        }
    }

    /// Reads compiler options, including `RELAX_CHECK_TARGET`.
    pub fn try_from_env() -> Result<Self, String> {
        Self::read(&|name| std::env::var_os(name))
    }

    /// Reads host-only backend options for standalone RIR emitters. Compiler drivers use
    /// [`Self::try_from_env`].
    pub fn from_env() -> Self {
        Self::read_with(&|name| std::env::var_os(name), false).expect("host-only options read cannot fail")
    }

    fn read(get: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Result<Self, String> {
        Self::read_with(get, true)
    }

    fn read_with(get: &dyn Fn(&str) -> Option<std::ffi::OsString>, read_check_target: bool) -> Result<Self, String> {
        let check_target = if read_check_target {
            CheckTarget::from_env_value(get("RELAX_CHECK_TARGET").as_deref())?
        } else {
            CheckTarget::Host
        };
        let mut options = Self {
            verbose: get("RELAX_VERBOSE").is_some_and(|v| v == "1"),
            check_windows: { let os = get("RELAX_CHECK_WINDOWS"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_asm: get("RELAX_NO_ASM").is_some_and(|v| v == "1"),
            allow_c: get("RELAX_ALLOW_C").is_some_and(|v| v == "1"),
            no_avx: { let os = get("RELAX_NO_AVX"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_avx512: { let os = get("RELAX_NO_AVX512"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_bitops: { let os = get("RELAX_NO_BITOPS"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_block_freq: { let os = get("RELAX_NO_BLOCK_FREQ"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            pgo: get("RELAX_PGO").is_some_and(|v| v == "1"),
            no_bmi2: { let os = get("RELAX_NO_BMI2"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_coalesce: { let os = get("RELAX_NO_COALESCE"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_full_unroll: { let os = get("RELAX_NO_FULL_UNROLL"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_iv_ranges: { let os = get("RELAX_NO_IV_RANGES"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_jump_tables: { let os = get("RELAX_NO_JUMP_TABLES"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_layout_fn: { let os = get("RELAX_NO_LAYOUT_FN"); let v = os.and_then(|v| v.into_string().ok()); v },
            no_noalias: { let os = get("RELAX_NO_NOALIAS"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_ranges: { let os = get("RELAX_NO_RANGES"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_quick_ra: { let os = get("RELAX_NO_QUICK_RA"); os.is_some() },
            no_rcx: { let os = get("RELAX_NO_RCX"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_remat: { let os = get("RELAX_NO_REMAT"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_simd: { let os = get("RELAX_NO_SIMD"); os.is_some() },
            no_slot_share: { let os = get("RELAX_NO_SLOT_SHARE"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_split: { let os = get("RELAX_NO_SPLIT"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_store_merge: { let os = get("RELAX_NO_STORE_MERGE"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_through: { let os = get("RELAX_NO_THROUGH"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_unroll: { let os = get("RELAX_NO_UNROLL"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_vectorize: { let os = get("RELAX_NO_VECTORIZE"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            no_windows: { let os = get("RELAX_NO_WINDOWS"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            // no-codegen: no baseline startup tier -- its O2 upgrade is driven by the sampler
            // finding baseline machine code, and interpreted code has none, so it would stay
            // unoptimised for good
            t0_baseline: match get("RELAX_O1").and_then(|v| v.into_string().ok()).as_deref() {
                _ if no_codegen_env(get) => Tier0Baseline::Off,
                Some("0") => Tier0Baseline::Off,
                Some("always") => Tier0Baseline::Always,
                _ => Tier0Baseline::Startup,
            },
            borrowck_instances: { let os = get("RELAX_BORROWCK_INSTANCES"); os.is_some() },
            live_stream: { let os = get("RELAX_LIVE_STREAM"); os.is_some() },
            gandalf: { let os = get("RELAX_GANDALF"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            derives: { let os = get("RELAX_DERIVES"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            lazy_bodies: { let os = get("RELAX_LAZY_BODIES"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            // one mode: lazy Rust selection (source_eager is internal only)
            source_eager: false,
            rs_lazy: true,
            lazy_macro_output: { let os = get("RELAX_LAZY_MACRO_OUTPUT"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            native_bitflags: { let os = get("RELAX_NATIVE_BITFLAGS"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            pre_derives: { let os = get("RELAX_PRE_DERIVES"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            sandbox_fuel: { let os = get("RELAX_SANDBOX_FUEL"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            spec: { let os = get("RELAX_SPEC"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            tier1: { let os = get("RELAX_O3"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            tyck_ahead: { let os = get("RELAX_TYCK_AHEAD"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            unwind: { let os = get("RELAX_UNWIND"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            no_codegen: no_codegen_env(get),
            live: false,
            modules_trusted: { let os = get("RELAX_MODULES_TRUSTED"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() == Some("1") },
            sandbox_nocheck: { let os = get("RELAX_SANDBOX_NOCHECK"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() == Some("1") },
            borrowck_only: { let os = get("RELAX_BORROWCK_ONLY"); let v = os.and_then(|v| v.into_string().ok()); v },
            layout_only: { let os = get("RELAX_LAYOUT_ONLY"); let v = os.and_then(|v| v.into_string().ok()); v },
            nohint: { let os = get("RELAX_NOHINT"); let v = os.and_then(|v| v.into_string().ok()); v },
            noinl: { let os = get("RELAX_NOINL"); let v = os.and_then(|v| v.into_string().ok()); v },
            noinl_callee: { let os = get("RELAX_NOINL_CALLEE"); let v = os.and_then(|v| v.into_string().ok()); v },
            relaxed: { let os = get("RELAX_RELAXED"); let v = os.and_then(|v| v.into_string().ok()); v },
            unroll_only: { let os = get("RELAX_UNROLL_ONLY"); let v = os.and_then(|v| v.into_string().ok()); v },
            perturb: { let os = get("RELAX_PERTURB"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(0) },
            spec_depth: { let os = get("RELAX_SPEC_DEPTH"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(3) },
            spec_hot_from: { let os = get("RELAX_SPEC_HOT_FROM"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(2) },
            spec_ttl_ms: { let os = get("RELAX_SPEC_TTL_MS"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(2000) },
            tier1_calls: { let os = get("RELAX_O3_CALLS"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(2000) },
            core_hint: { let os = get("RELAX_CORE_HINT"); let v = os.and_then(|v| v.into_string().ok()); v.map(|v| v == "1") },
            spec_hot: { let os = get("RELAX_SPEC_HOT"); let v = os.and_then(|v| v.into_string().ok()); v.map(|v| v == "1") },
            sandbox_opt: { let os = get("RELAX_SANDBOX_OPT"); let v = os.and_then(|v| v.into_string().ok()); match v.as_deref() { Some("0") => Some(false), Some("1") => Some(true), _ => None } },
            inline_src: { let os = get("RELAX_INLINE_SRC"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()) },
            inline_leaf: { let os = get("RELAX_INLINE_LEAF"); let v = os.and_then(|v| v.into_string().ok()); parse_leaf(v.as_deref()) },
            opt: { let os = get("RELAX_OPT"); let v = os.and_then(|v| v.into_string().ok()); split(v) },
            a64: { let os = get("RELAX_A64"); let v = os.and_then(|v| v.into_string().ok()); split(v) },
            borrowck: { let os = get("RELAX_BORROWCK"); let v = os.and_then(|v| v.into_string().ok()); match v.as_deref() { Some("off") => Borrowck::Off, Some("moves") => Borrowck::Moves, _ => Borrowck::Full } },
            borrowck_all: { let os = get("RELAX_BORROWCK_ALL"); let v = os.and_then(|v| v.into_string().ok()); match v.as_deref() { Some("nongeneric") => BorrowckAll::Nongeneric, None => BorrowckAll::Default, Some("std") => BorrowckAll::Std, _ => BorrowckAll::All } },
            check_target,
            web_threads: if get("RELAX_WEB_THREADS").as_deref() == Some(std::ffi::OsStr::new("1")) { WebThreads::On } else { WebThreads::Off },
            const_fuel: false,
            tiny_const_eval_limit: get("RELAX_TINY_CONST_EVAL_LIMIT").as_deref() == Some(std::ffi::OsStr::new("1")),
            post_mono: false,
            ctfe: { let os = get("RELAX_CTFE"); let v = os.and_then(|v| v.into_string().ok()); match v.as_deref() { Some("0") => Ctfe::Off, Some("check") => Ctfe::Check, _ => Ctfe::On } },
            ra_quick_coalesce: false,
            nan_exact: false,
            xcrate_hot_ratio: get("RELAX_XCRATE_HOT_RATIO")
                .and_then(|v| v.into_string().ok())
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|r| r.is_finite() && *r >= 0.0)
                .map(|r| if r == 0.0 { 0.0 } else { r }),
            xcrate_max_hot_insts: { let os = get("RELAX_XCRATE_MAX_INSTS"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.trim().parse().ok()) },
            cfgs: Vec::new(),
            target: String::new(),
            cpu: CpuFeatures::default(),
        };
        options.target = options.check_target.triple().to_string();
        Ok(options)
    }

    /// Exhaustive destructuring makes adding an unhashed field a compile error.
    pub fn fingerprint(&self) -> u128 {
        let Self {
            // Logging does not change compiled code or invalidate warm caches.
            verbose: _,
            // which dependencies cargo builds does not change the code Relax compiles from them
            allow_c: _,
            check_windows,
            no_asm,
            no_avx,
            no_avx512,
            no_bitops,
            no_block_freq,
            // which slots are profiled is scheduling: a profiled O3 body carries its rank
            // (TierRank::O3Pgo), so opting in or out shares the warm caches
            pgo: _,
            no_bmi2,
            no_coalesce,
            no_full_unroll,
            no_iv_ranges,
            no_jump_tables,
            no_layout_fn,
            no_noalias,
            no_ranges,
            no_quick_ra,
            no_rcx,
            no_remat,
            no_simd,
            no_slot_share,
            no_split,
            no_store_merge,
            no_through,
            no_unroll,
            no_vectorize,
            no_windows,
            t0_baseline,
            borrowck_instances,
            live_stream,
            gandalf,
            derives,
            lazy_bodies,
            source_eager,
            rs_lazy,
            lazy_macro_output,
            native_bitflags,
            pre_derives,
            sandbox_fuel,
            spec,
            tier1,
            tyck_ahead,
            unwind,
            no_codegen,
            live,
            modules_trusted,
            sandbox_nocheck,
            borrowck_only,
            layout_only,
            nohint,
            noinl,
            noinl_callee,
            relaxed,
            unroll_only,
            perturb,
            spec_depth,
            spec_hot_from,
            spec_ttl_ms,
            tier1_calls,
            core_hint,
            // a run-time scheduling knob, filled in from the machine's state at session start
            // (lib.rs session_from_env: on battery): it decides when bodies are compiled, not
            // what code they compile to -- hashing it made a cache written on mains a stranger
            // to the next launch (every record rejected: "identity: parser options")
            spec_hot: _,
            sandbox_opt,
            inline_src,
            inline_leaf,
            opt,
            a64,
            borrowck,
            borrowck_all,
            check_target,
            web_threads,
            ctfe,
            const_fuel,
            // (no compiled code depends on it; a check's verdicts are keyed by every RELAX_* variable)
            tiny_const_eval_limit: _,
            // (no compiled code depends on it; a check's verdicts are keyed by RELAX_CHECK_BUILD)
            post_mono: _,
            ra_quick_coalesce,
            nan_exact,
            xcrate_hot_ratio,
            xcrate_max_hot_insts,
            cfgs, target, cpu,
        } = self;
        let mut h = Sip128::new();
        h.str("relax-options-v1");
        h.str("check_windows");
        h.u8(*check_windows as u8);
        h.str("no_asm");
        h.u8(*no_asm as u8);
        h.str("no_avx");
        h.u8(*no_avx as u8);
        h.str("no_avx512");
        h.u8(*no_avx512 as u8);
        h.str("no_bitops");
        h.u8(*no_bitops as u8);
        h.str("no_block_freq");
        h.u8(*no_block_freq as u8);
        h.str("no_bmi2");
        h.u8(*no_bmi2 as u8);
        h.str("no_coalesce");
        h.u8(*no_coalesce as u8);
        h.str("no_full_unroll");
        h.u8(*no_full_unroll as u8);
        h.str("no_iv_ranges");
        h.u8(*no_iv_ranges as u8);
        h.str("no_jump_tables");
        h.u8(*no_jump_tables as u8);
        h.str("no_layout_fn");
        match no_layout_fn { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("no_noalias");
        h.u8(*no_noalias as u8);
        h.str("no_ranges");
        h.u8(*no_ranges as u8);
        h.str("no_quick_ra");
        h.u8(*no_quick_ra as u8);
        h.str("no_rcx");
        h.u8(*no_rcx as u8);
        h.str("no_remat");
        h.u8(*no_remat as u8);
        h.str("no_simd");
        h.u8(*no_simd as u8);
        h.str("no_slot_share");
        h.u8(*no_slot_share as u8);
        h.str("no_split");
        h.u8(*no_split as u8);
        h.str("no_store_merge");
        h.u8(*no_store_merge as u8);
        h.str("no_through");
        h.u8(*no_through as u8);
        h.str("no_unroll");
        h.u8(*no_unroll as u8);
        h.str("no_vectorize");
        h.u8(*no_vectorize as u8);
        h.str("no_windows");
        h.u8(*no_windows as u8);
        h.str("o1");
        h.u8(*t0_baseline as u8);
        h.str("borrowck_instances");
        h.u8(*borrowck_instances as u8);
        h.str("live_stream");
        h.u8(*live_stream as u8);
        h.str("gandalf");
        h.u8(*gandalf as u8);
        h.str("derives");
        h.u8(*derives as u8);
        h.str("lazy_bodies");
        h.u8(*lazy_bodies as u8);
        h.str("source_eager");
        h.u8(*source_eager as u8);
        h.str("rs_lazy");
        h.u8(*rs_lazy as u8);
        h.str("lazy_macro_output");
        h.u8(*lazy_macro_output as u8);
        h.str("native_bitflags");
        h.u8(*native_bitflags as u8);
        h.str("pre_derives");
        h.u8(*pre_derives as u8);
        h.str("sandbox_fuel");
        h.u8(*sandbox_fuel as u8);
        h.str("spec");
        h.u8(*spec as u8);
        h.str("o3");
        h.u8(*tier1 as u8);
        h.str("tyck_ahead");
        h.u8(*tyck_ahead as u8);
        h.str("unwind");
        h.u8(*unwind as u8);
        h.str("no_codegen");
        h.u8(*no_codegen as u8);
        h.str("live");
        h.u8(*live as u8);
        // Keep existing non-live keys. Live code from before next-entry
        // reload carries guard reads that its loader must register.
        if *live { h.str("next-entry-v1"); }
        h.str("modules_trusted");
        h.u8(*modules_trusted as u8);
        h.str("sandbox_nocheck");
        h.u8(*sandbox_nocheck as u8);
        h.str("borrowck_only");
        match borrowck_only { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("layout_only");
        match layout_only { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("nohint");
        match nohint { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("noinl");
        match noinl { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("noinl_callee");
        match noinl_callee { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("relaxed");
        match relaxed { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("unroll_only");
        match unroll_only { Some(v) => { h.u8(1); h.str(v); }, None => h.u8(0) }
        h.str("perturb");
        h.u64(*perturb as u64);
        h.str("spec_depth");
        h.u64(*spec_depth as u64);
        h.str("spec_hot_from");
        h.u64(*spec_hot_from as u64);
        h.str("spec_ttl_ms");
        h.u64(*spec_ttl_ms as u64);
        h.str("o3_calls");
        h.u64(*tier1_calls as u64);
        h.str("core_hint");
        match core_hint { Some(v) => { h.u8(1); h.u64(*v as u64); }, None => h.u8(0) }
        h.str("sandbox_opt");
        match sandbox_opt { Some(v) => { h.u8(1); h.u64(*v as u64); }, None => h.u8(0) }
        h.str("inline_src");
        match inline_src { Some(v) => { h.u8(1); h.u64(*v as u64); }, None => h.u8(0) }
        h.str("inline_leaf");
        h.u64(inline_leaf.0 as u64); h.u64(inline_leaf.1 as u64);
        h.str("opt");
        h.u64(opt.len() as u64); for v in opt { h.str(v); }
        h.str("cfgs");
        h.u64(cfgs.len() as u64); for v in cfgs { h.str(v); }
        h.str("a64");
        h.u64(a64.len() as u64); for v in a64 { h.str(v); }
        h.str("borrowck");
        h.u8(*borrowck as u8);
        h.str("borrowck_all");
        h.u8(*borrowck_all as u8);
        h.str("web_threads");
        h.u8(if *web_threads == WebThreads::On { 1 } else { 0 });
        h.str("check_target");
        h.u8(match *check_target {
            CheckTarget::Host => 0,
            CheckTarget::MacosArm64 => 1,
            CheckTarget::LinuxX64 => 2,
            CheckTarget::WindowsX64 => 3,
            CheckTarget::AndroidArm64 => 4,
            CheckTarget::Web(PtrWidth::W32) => 5,
            CheckTarget::Web(PtrWidth::W64) => 6,
            CheckTarget::IosArm64 => 7,
            CheckTarget::LinuxArm64 => 8,
            CheckTarget::WindowsX64Msvc => 9,
        });
        h.str("ctfe");
        h.u8(*ctfe as u8);
        h.str("const_fuel");
        h.u8(*const_fuel as u8);
        h.str("ra_quick_coalesce");
        h.u8(*ra_quick_coalesce as u8);
        // (only when set: the default key stays the key it was before the option existed)
        if *nan_exact {
            h.str("nan_exact");
            h.u8(1);
        }
        if let Some(r) = xcrate_hot_ratio {
            h.str("xcrate_hot_ratio");
            h.u64(r.to_bits() as u64);
        }
        if let Some(m) = xcrate_max_hot_insts {
            h.str("xcrate_max_hot_insts");
            h.u64(*m as u64);
        }
        h.str(target);
        let CpuFeatures { avx, bmi2, popcnt, lzcnt, bmi1, fma, avx2, avx512, avx512bw, avx512dq, movbe, arm_lse, arm_dotprod } = cpu;
        for b in [avx, bmi2, popcnt, lzcnt, bmi1, fma, avx2, avx512, movbe] { h.u8(*b as u8); }
        // (only when set: a CPU without them keeps the key it had before they were probed)
        for (on, name) in [(avx512bw, "avx512bw"), (avx512dq, "avx512dq")] {
            if *on {
                h.str(name);
                h.u8(1);
            }
        }
        if let Some(lse) = arm_lse {
            h.str("arm_lse");
            h.u8(*lse as u8);
        }
        if let Some(dot) = arm_dotprod {
            h.str("arm_dotprod");
            h.u8(*dot as u8);
        }
        h.finish128()
    }
}

/// The parser and the module index share the run's CPU grant.
pub fn default_parse_jobs() -> usize {
    makepad_cpu_budget::cores() as usize
}

/// Only a user-supplied override is subject to the RELAX_JOBS range.
pub fn parse_jobs(jobs: Option<std::ffi::OsString>) -> usize {
    jobs.and_then(|v| v.into_string().ok()).and_then(|v| v.parse::<usize>().ok())
        .map_or_else(default_parse_jobs, |n| n.clamp(1, 32))
}

#[derive(Clone, Debug)]
pub struct RuntimeOptions {
    /// Reparse accepted worker files in collection scope and compare their complete ASTs.
    pub parse_verify: bool,
    /// Frozen execution options for the source lowering core.
    pub profile: bool,
    pub parse_jobs: usize,
    /// Check indexed declarations and complete lazy/eager program equivalence.
    pub lazy_verify: bool,
    /// `RELAX_BOOT_ONLY`; default `false`.
    pub boot_only: bool,
    /// `RELAX_MEM_AT_TRIM`; default `false`.
    pub mem_at_trim: bool,
    /// `RELAX_MEM_TRIM`; default `true`.
    pub mem_trim: bool,
    /// `RELAX_SETTLE_DROP`; default `true`.
    pub settle_drop: bool,
    /// `RELAX_BURST_ARENA`; default `true`.
    pub burst_arena: bool,
    /// A module call's fuel (loop iterations); `--allow-module-fuel=<n>` (a grant: `GRANTS`)
    /// sets it. Default `MODULE_FUEL`.
    pub module_fuel: i64,
    /// `RELAX_MODULE_MEM_MB`; default `256`.
    pub module_mem_mb: u64,
    /// `RELAX_REPEAT`; default `1`.
    pub repeat: usize,
    /// `RELAX_TEST_DOMAINS`: `makepad test` runs each test at the same time in this many domains
    /// (each its own thread and static block); default `1`.
    pub test_domains: usize,
    /// `RELAX_WATCHDOG_MS`: how long a `makepad test` test may make no progress (no compile,
    /// install, spawn, thread start or end, no bytes read or written on its thread) before it is
    /// reported as a hang; default `20_000`. A test that keeps progressing runs as long as it takes.
    pub watchdog_ms: u64,
    /// `RELAX_RESTORE`; default `None`.
    pub restore: Option<String>,
    /// `RELAX_AHEAD` (`--ahead=<level>` sets it); default `AheadLevel::Balanced`. Not part of
    /// the code identity: every level makes the same code for a slot, so they share warm caches.
    pub ahead: AheadLevel,
    /// `RELAX_AHEAD_O3=1` (`--ahead` sets it); default `false`. Once startup has settled, spare
    /// cores build the code the program can reach at O3 before it is called (jit.rs run-ahead
    /// O3). Not part of the code identity: it makes the same code a hot slot gets.
    pub ahead_o3: bool,
    /// `RELAX_O3_ONLY=1` (`--o3-only` sets it). Start at O3 on first calls and
    /// live edits. Statically cold bodies may use fast emission unless they
    /// request O3 explicitly. This scheduling choice leaves code identity intact.
    pub o3_only: bool,
    /// `RELAX_AHEAD_THREADS`: how many threads run-ahead O3 uses; 0 (unset): half the cores, two
    /// to six.
    pub ahead_threads: usize,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            parse_verify: false,
            profile: false,
            parse_jobs: default_parse_jobs(),
            lazy_verify: false,
            boot_only: false,
            mem_at_trim: false,
            mem_trim: true,
            settle_drop: true,
            burst_arena: true,
            module_fuel: MODULE_FUEL,
            module_mem_mb: 256,
            repeat: 1,
            test_domains: 1,
            watchdog_ms: 20_000,
            restore: None,
            ahead: AheadLevel::Balanced,
            ahead_o3: false,
            o3_only: false,
            ahead_threads: 0,
        }
    }
}

impl RuntimeOptions {
    pub fn from_env() -> Self {
        Self::read(&|name| std::env::var_os(name))
    }

    fn read(get: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        Self {
            parse_verify: get("RELAX_PARSE_VERIFY").as_deref() == Some(std::ffi::OsStr::new("1")),
            profile: get("RELAX_PROFILE").is_some(),
            parse_jobs: parse_jobs(get("RELAX_JOBS")),
            lazy_verify: get("RELAX_LAZY_VERIFY").as_deref() == Some(std::ffi::OsStr::new("1")),
            boot_only: { let os = get("RELAX_BOOT_ONLY"); let v = os.and_then(|v| v.into_string().ok()); v.is_some() },
            mem_at_trim: { let os = get("RELAX_MEM_AT_TRIM"); os.is_some() },
            mem_trim: { let os = get("RELAX_MEM_TRIM"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            settle_drop: { let os = get("RELAX_SETTLE_DROP"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            burst_arena: { let os = get("RELAX_BURST_ARENA"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref() != Some("0") },
            module_fuel: { let os = get("RELAX_MODULE_FUEL"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(MODULE_FUEL) },
            module_mem_mb: { let os = get("RELAX_MODULE_MEM_MB"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(256) },
            repeat: { let os = get("RELAX_REPEAT"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(1) },
            test_domains: { let os = get("RELAX_TEST_DOMAINS"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).filter(|n: &usize| *n >= 1).unwrap_or(1) },
            watchdog_ms: { let os = get("RELAX_WATCHDOG_MS"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(20_000) },
            restore: { let os = get("RELAX_RESTORE"); let v = os.and_then(|v| v.into_string().ok()); v },
            ahead: { let os = get("RELAX_AHEAD"); let v = os.and_then(|v| v.into_string().ok()); v.as_deref().and_then(AheadLevel::parse).unwrap_or(AheadLevel::Balanced) },
            ahead_o3: get("RELAX_AHEAD_O3").as_deref() == Some(std::ffi::OsStr::new("1")),
            o3_only: get("RELAX_O3_ONLY").as_deref() == Some(std::ffi::OsStr::new("1")),
            ahead_threads: { let os = get("RELAX_AHEAD_THREADS"); let v = os.and_then(|v| v.into_string().ok()); v.and_then(|v| v.parse().ok()).unwrap_or(0) },
        }
    }
}

fn split(v: Option<String>) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(v) = v {
        for p in v.split(',') { parts.push(p.to_string()); }
    }
    parts
}

fn parse_leaf(v: Option<&str>) -> (usize, usize) {
    let mut parts = v.unwrap_or("").split(',');
    let insts = parts.next().and_then(|v| v.parse().ok()).unwrap_or(40);
    let blocks = parts.next().and_then(|v| v.parse().ok()).unwrap_or(8);
    (insts, blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn assert_lists_supported(error: &str) {
        for triple in CheckTarget::TRIPLES.iter().map(|t| t.0).chain(CheckTarget::WEB_TRIPLES.iter().map(|t| t.0)) {
            assert!(error.contains(triple), "missing {triple} in {error}");
        }
    }

    #[test]
    fn arm_lse_only_explicit_overrides_change_the_options_key() {
        let mut o = Options::default();
        assert_eq!(o.cpu.arm_lse, None);
        let native = o.fingerprint();
        o.cpu.arm_lse = Some(false);
        let llsc = o.fingerprint();
        o.cpu.arm_lse = Some(true);
        let lse = o.fingerprint();
        assert_ne!(llsc, lse);
        assert_ne!(native, llsc);
        assert_ne!(native, lse);
        o.cpu.arm_lse = None;
        assert_eq!(o.fingerprint(), native);
    }

    #[test]
    fn arm_dotprod_only_explicit_overrides_change_the_options_key() {
        let mut o = Options::default();
        assert_eq!(o.cpu.arm_dotprod, None);
        let native = o.fingerprint();
        o.cpu.arm_dotprod = Some(false);
        let without = o.fingerprint();
        o.cpu.arm_dotprod = Some(true);
        let with = o.fingerprint();
        assert_ne!(without, with);
        assert_ne!(native, without);
        assert_ne!(native, with);
        o.cpu.arm_lse = Some(true);
        assert_ne!(o.fingerprint(), with, "arm_lse and arm_dotprod hash apart");
        o.cpu = Default::default();
        assert_eq!(o.fingerprint(), native);
    }

    /// Why: code built with AVX-512BW / DQ byte, word and quadword forms faults on a CPU without
    /// them, so the key names each; a CPU without them keeps its key (they hash only when set).
    #[test]
    fn avx512_bw_and_dq_change_the_options_key_only_when_set() {
        let mut o = Options::default();
        o.cpu.avx512 = true;
        let f = o.fingerprint();
        o.cpu.avx512bw = true;
        let bw = o.fingerprint();
        o.cpu.avx512bw = false;
        o.cpu.avx512dq = true;
        let dq = o.fingerprint();
        assert!(f != bw && f != dq && bw != dq);
        o.cpu.avx512dq = false;
        assert_eq!(o.fingerprint(), f);
    }

    #[test]
    fn check_target_env_unset_or_empty_is_host() {
        for value in [None, Some("")] {
            let options = Options::read(&|name| if name == "RELAX_CHECK_TARGET" { value.map(OsString::from) } else { None }).unwrap();
            assert_eq!(options.check_target, CheckTarget::Host);
            assert_eq!(options.target, CheckTarget::Host.triple());
        }
    }

    #[test]
    fn check_target_env_accepts_every_native_and_web_triple() {
        let web = CheckTarget::WEB_TRIPLES.into_iter().map(|(triple, width)| (triple, CheckTarget::Web(width)));
        for (triple, expected) in CheckTarget::TRIPLES.into_iter().chain(web) {
            let options = Options::read(&|name| (name == "RELAX_CHECK_TARGET").then(|| triple.into())).unwrap();
            assert_eq!(options.check_target, expected, "{triple}");
            assert_eq!(options.target, triple);
        }
    }

    #[test]
    fn check_target_env_rejects_unknown_triple_and_lists_supported() {
        for value in ["aarch64-unknown-linux-musl", "x86_64-apple-darwin", "i686-pc-windows-msvc", " "] {
            let error = Options::read(&|name| (name == "RELAX_CHECK_TARGET").then(|| value.into())).unwrap_err();
            assert!(error.contains(&format!("unknown RELAX_CHECK_TARGET `{value}`")), "{error}");
            assert_lists_supported(&error);
        }
    }

    #[cfg(unix)]
    #[test]
    fn check_target_env_rejects_non_utf8_and_lists_supported() {
        use std::os::unix::ffi::OsStringExt;
        let error = Options::read(&|name| (name == "RELAX_CHECK_TARGET").then(|| OsString::from_vec(vec![0xff]))).unwrap_err();
        assert!(error.contains("RELAX_CHECK_TARGET is not valid UTF-8"), "{error}");
        assert_lists_supported(&error);
    }

    #[test]
    fn check_target_parse_triple_rejects_empty_and_unknown() {
        for value in ["", "aarch64-unknown-linux-musl"] {
            let error = CheckTarget::parse_triple(value).unwrap_err();
            assert!(error.contains(&format!("unknown target `{value}`")), "{error}");
            assert_lists_supported(&error);
        }
        for triple in CheckTarget::supported_triples() {
            assert_eq!(CheckTarget::parse_triple(triple).unwrap().triple(), triple);
        }
    }

    #[test]
    fn host_only_options_read_ignores_check_target() {
        for value in ["aarch64-unknown-linux-musl", "aarch64-unknown-linux-gnu", "wasm32-unknown-unknown"] {
            let options = Options::read_with(&|name| (name == "RELAX_CHECK_TARGET").then(|| value.into()), false).unwrap();
            assert_eq!(options.check_target, CheckTarget::Host, "{value}");
        }
    }

    /// Each grant word sets its option, `grant_words` gives the words back, and an `--allow-` word
    /// that is no grant, or a fuel that is no number, is an error naming it.
    #[test]
    fn grant_words_set_their_options_and_come_back_as_words() {
        let (mut options, mut runtime) = (Options::read(&|_| None).unwrap(), RuntimeOptions::read(&|_| None));
        assert!(grant_words(&options, &runtime).is_empty(), "no grant without a word");
        let words = ["--allow-c", "--allow-host-modules", "--allow-unchecked-modules", "--allow-unmetered-modules", "--allow-module-fuel=1000"];
        for w in words {
            assert_eq!(apply_grant(w, &mut options, &mut runtime), Ok(true), "{w}");
        }
        assert!(options.allow_c && options.modules_trusted && options.sandbox_nocheck && !options.sandbox_fuel && runtime.module_fuel == 1000);
        assert_eq!(grant_words(&options, &runtime), words);
        assert_eq!(apply_grant("--quiet", &mut options, &mut runtime), Ok(false));
        let e = apply_grant("--allow-nonsense", &mut options, &mut runtime).unwrap_err();
        assert!(e.contains("`--allow-nonsense` is no grant") && e.contains("--allow-module-fuel=<n>"), "{e}");
        assert!(apply_grant("--allow-module-fuel=lots", &mut options, &mut runtime).unwrap_err().contains("`--allow-module-fuel=lots`"));
    }

    #[test]
    fn q2_options_preserve_parsing_and_presence() {
        let empty = Options::read(&|_| None).unwrap();
        assert_eq!(empty.fingerprint(), Options::default().fingerprint());
        let opts = Options::read(&|name| match name {
            "RELAX_INLINE_LEAF" => Some("bad,17".into()),
            "RELAX_INLINE_SRC" => Some("bad".into()),
            "RELAX_OPT" => Some(" -thread,-ifconv".into()),
            "RELAX_BORROWCK_ALL" => Some("0".into()),
            "RELAX_CORE_HINT" => Some("0".into()),
            _ => None,
        }).unwrap();
        assert_eq!(opts.inline_leaf, (40, 17));
        assert_eq!(opts.inline_src, None);
        assert_eq!(opts.core_hint, Some(false));
        assert_eq!(opts.borrowck_all, BorrowckAll::All);
        assert_eq!(opts.opt, [" -thread", "-ifconv"]);
        assert_ne!(empty.fingerprint(), opts.fingerprint());
    }

    #[test]
    fn xcrate_options_parse_and_fingerprint() {
        let read = |ratio: Option<&str>, max_insts: Option<&str>| Options::read_with(&|name| match name {
            "RELAX_XCRATE_HOT_RATIO" => ratio.map(Into::into),
            "RELAX_XCRATE_MAX_INSTS" => max_insts.map(Into::into),
            _ => None,
        }, false).unwrap();
        let default = Options::default().fingerprint();
        let unset = read(None, None);
        assert_eq!((unset.xcrate_hot_ratio, unset.xcrate_max_hot_insts), (None, None));
        assert_eq!(unset.fingerprint(), default);
        for value in ["bad", "-1", "NaN", "inf"] {
            let invalid = read(Some(value), Some(value));
            assert_eq!((invalid.xcrate_hot_ratio, invalid.xcrate_max_hot_insts), (None, None), "{value}");
            assert_eq!(invalid.fingerprint(), default, "{value}");
        }
        let ratio = read(Some(" 2.5 "), None);
        assert_eq!(ratio.xcrate_hot_ratio, Some(2.5));
        assert_ne!(ratio.fingerprint(), default);
        let cap = read(None, Some(" 340 "));
        assert_eq!(cap.xcrate_max_hot_insts, Some(340));
        assert_ne!(cap.fingerprint(), default);
        let zero = read(Some("-0.0"), None);
        assert_eq!(zero.xcrate_hot_ratio.map(f32::to_bits), Some(0));
        assert_eq!(zero.fingerprint(), read(Some("0.0"), None).fingerprint());
    }

    #[test]
    fn pgo_is_opt_in_and_shares_the_code_identity() {
        let read = |v: Option<&str>| Options::read(&|name| (name == "RELAX_PGO").then(|| v.map(OsString::from)).flatten()).unwrap();
        assert!(!Options::default().pgo, "PGO is off by default");
        assert!(!read(None).pgo && !read(Some("0")).pgo && !read(Some("yes")).pgo);
        let on = read(Some("1"));
        assert!(on.pgo, "RELAX_PGO=1 opts in");
        assert_eq!(on.fingerprint(), read(None).fingerprint(), "warm caches are shared");
    }

    #[test]
    fn q2_options_hash_effective_cpu_and_target() {
        let base = Options::default();
        let fingerprint = base.fingerprint();
        let mut changed = base.clone();
        changed.live = true;
        assert_ne!(fingerprint, changed.fingerprint());
        changed = base.clone();
        changed.cpu.avx = true;
        assert_ne!(fingerprint, changed.fingerprint());
        changed = base.clone();
        changed.target = "x86_64-pc-windows-gnu".to_string();
        assert_ne!(fingerprint, changed.fingerprint());
        assert_eq!(base.fingerprint(), base.clone().fingerprint());
    }

    #[cfg(unix)]
    #[test]
    fn q2_options_non_utf8_matches_var_and_var_os() {
        use std::os::unix::ffi::OsStringExt;
        let opts = Options::read(&|name| (name != "RELAX_CHECK_TARGET").then(|| OsString::from_vec(vec![0xff]))).unwrap();
        assert!(!opts.no_avx);
        assert!(opts.no_simd);
        assert!(opts.live_stream);
        assert!(opts.derives);
        assert_eq!(opts.core_hint, None);
    }

    #[test]
    fn q2_runtime_policy_is_separate() {
        let runtime = RuntimeOptions::read(&|name| match name {
            "RELAX_REPEAT" => Some("3".into()),
            "RELAX_WATCHDOG_MS" => Some("123".into()),
            "RELAX_BURST_ARENA" => Some("0".into()),
            _ => None,
        });
        assert_eq!(runtime.repeat, 3);
        assert_eq!(runtime.watchdog_ms, 123);
        assert!(!runtime.burst_arena);
        let options = Options::read(&|name| match name {
            "RELAX_REPEAT" | "RELAX_WATCHDOG_MS" | "RELAX_BURST_ARENA" => Some("123".into()),
            _ => None,
        }).unwrap();
        assert_eq!(Options::default().fingerprint(), options.fingerprint());
    }

    #[test]
    fn selection_is_lazy_and_runtime_verify_reads() {
        let options = Options::read(&|_| None).unwrap();
        assert!(options.rs_lazy && !options.source_eager);
        assert!(RuntimeOptions::read(&|name| (name == "RELAX_LAZY_VERIFY").then(|| "1".into())).lazy_verify);
    }

    #[test]
    fn parse_pool_and_core_defaults_agree_and_explicit_jobs_still_override() {
        let read = |jobs: Option<&str>| RuntimeOptions::read(&|name| {
            (name == "RELAX_JOBS").then(|| jobs.map(OsString::from)).flatten()
        }).parse_jobs;
        assert_eq!(read(None), default_parse_jobs());
        assert_eq!(read(None), RuntimeOptions::default().parse_jobs);
        assert_eq!(read(None), makepad_cpu_budget::cores() as usize);
        assert_eq!(read(Some("1")), 1);
        assert_eq!(read(Some("16")), 16);
        assert_eq!(read(Some("0")), 1);
        assert_eq!(read(Some("99")), 32);
        assert_eq!(read(Some("invalid")), read(None));
    }
}
