//! On-device self-update of the kernel and the resident image, the image's half (PAL version 9).
//!
//! The loop: take the source (`/src`, the store's Git mount, at its HEAD) -> Relax builds the
//! kernel AOT from it (`aot_kernel::compile_kernel_o3`) -> the static verifier checks the bytes
//! and their SHA-256 is taken -> `kernel_self_update_stage` writes them to the inactive A/B slot
//! (the kernel verifies its own copy again) -> `kernel_self_update_kexec` jumps into the trial
//! under the watchdog -> on the trial boot, `on_startup` runs the health gate and
//! `kernel_self_update_commit` makes the new slot the active one. A trial that hangs, crashes
//! or fails its gate never commits: the watchdog resets the machine, and the known-good kernel
//! rolls the journal back.
//!
//! An update is asked for by writing the file `REQUEST_PATH`; it is taken once, at the next start,
//! and deleted before anything else happens, so a broken update cannot repeat itself every boot.
//! What the file holds chooses the images: `resident` builds this image too
//! (`aot_resident::compile_resident_o3`), anything else the kernel alone, beside the running app.
//! A kernel that comes out as the active one is not staged again: the resident is then paired with
//! a copy of it.
//!
//! A resident build has the process to itself: Relax resolves one workspace per process, and the
//! app's is another. It runs before any app, and one that fails ends in a restart, with the reason
//! left in `FAILED_PATH` for the next start to report. No app draws meanwhile, so the build itself
//! renews the boot's watchdog while it gets on (`join_build`); a trial's is never renewed.

use makepad_os_core::abi::{
    KernelPalTable, SelfUpdateStatus, BOOT_FLAG_TRIAL_BOOT, SELF_UPDATE_STATE_ROLLED_BACK, SELF_UPDATE_STATE_TRIAL_ARMED,
    STORE_PUBLISH_INDETERMINATE,
};
#[cfg(feature = "kernel-aot")]
use makepad_os_core::abi::{image_threads_ran_ns, PalThreadStat};
use makepad_os_std_shim as shim;
use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Writing this file asks for one self-update at the next start of the image.
pub const REQUEST_PATH: &str = "/selfupdate/request";
/// Why the last update that ended in a restart failed.
#[cfg(feature = "kernel-aot")]
const FAILED_PATH: &str = "/selfupdate/failed";
/// The most bytes of the reason that are kept.
#[cfg(feature = "kernel-aot")]
const FAILED_MAX: usize = 16 << 10;
/// The store key the health gate writes and reads back.
const HEALTH_PROBE_KEY: &[u8] = b"/selfupdate/health_probe";
/// How long a trial keeps running before it may commit.
pub const DEFAULT_SOAK_MS: u64 = 5_000;

#[cfg(feature = "kernel-aot")]
mod build {
use super::*;
use makepad_os_core::{abi, elf, jit_identity, kernel_verify, self_update::{CompatTuple, KernelImageKind, KernelInterfaces}};
use relax_compiler::aot_kernel::{compile_kernel_o3, KernelArch, KernelBuildSpec, KernelFormat};
use relax_compiler::aot_resident::{compile_resident_o3, name_files_from, ResidentBuildSpec, ResidentSource, ResidentWorkspace, UNWIND_RUNTIME};
use relax_compiler::aot_unwind::UnwindTable;
use std::sync::Arc;

/// The trial's budget: boot, start the image, pass the gate, commit.
pub const DEFAULT_TRIAL_TIMEOUT_MS: u32 = 60_000;

#[derive(Clone, Debug)]
pub struct SelfUpdateConfig {
    /// Where the source tree is mounted (`/src/os/kernel/...`).
    pub src_root: String,
    pub trial_timeout_ms: u32,
    /// Builds the resident too. Nothing else may use Relax in this process then, or after.
    pub resident: bool,
}

impl Default for SelfUpdateConfig {
    fn default() -> Self {
        Self { src_root: "/src".into(), trial_timeout_ms: DEFAULT_TRIAL_TIMEOUT_MS, resident: false }
    }
}

/// Which step of the loop failed, and why.
#[derive(Debug)]
pub struct SelfUpdateError {
    pub step: &'static str,
    pub detail: String,
}

impl fmt::Display for SelfUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.step, self.detail)
    }
}

fn fail(step: &'static str, detail: impl Into<String>) -> SelfUpdateError {
    SelfUpdateError { step, detail: detail.into() }
}

/// Brings the source to the revision to build and names its commit. The network fetch
/// (`git_sync::fetch_and_apply_overlay`) plugs in here; `MountedSource` builds what the store's
/// Git mount holds.
pub trait SourceFetch {
    fn fetch(&mut self) -> Result<Option<[u8; 20]>, String>;
}

/// The store's Git mount, reloaded so a fetch that already landed in the store is seen.
pub struct MountedSource;

impl SourceFetch for MountedSource {
    fn fetch(&mut self) -> Result<Option<[u8; 20]>, String> {
        if shim::makepad_os_reload_git_mount() != 0 {
            return Err("the store holds no Git mount to build from".into());
        }
        Ok(shim::git_head_oid())
    }
}

/// A kernel image as the builder hands it to the kernel.
pub struct BuiltKernel {
    pub bytes: Vec<u8>,
    pub sha256: [u8; 32],
    pub entry_va: u64,
    pub commit_oid: Option<[u8; 20]>,
}

/// The boards a kernel is built for, as `makepad os build --board` tells them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelBoard { X86_64, Apple, Rk3399, Rk3566, MicroDuck }

/// What a board's kernel is built as: format, entry symbol, features, and whether the kernel's
/// default features join them.
type BoardBuild = (KernelArch, KernelFormat, &'static str, &'static [&'static str], bool);

impl KernelBoard {
    /// The board this image runs on, by the features it was built with and the kernel's granule.
    fn of_image(page_size: u64) -> Option<Self> {
        Self::pick(cfg!(target_arch = "aarch64"), page_size, cfg!(feature = "board-microduck"), cfg!(feature = "board-rk3566"), cfg!(feature = "gpu-mali"))
    }

    const fn pick(arm64: bool, page_size: u64, microduck: bool, rk3566: bool, mali: bool) -> Option<Self> {
        Some(match (arm64, page_size) {
            (false, _) => Self::X86_64,
            (true, 16384) => Self::Apple,
            // (board-microduck turns on board-rk3566)
            (true, 4096) if microduck => Self::MicroDuck,
            (true, 4096) if rk3566 => Self::Rk3566,
            (true, 4096) if mali => Self::Rk3399,
            _ => return None,
        })
    }

    const fn build(self) -> BoardBuild {
        let (features, defaults): (&[&str], bool) = match self {
            Self::X86_64 => (&[], true),
            Self::Apple => (&["page-16k", "board-apple"], false),
            Self::Rk3399 => (&["board-rk3399"], false),
            Self::Rk3566 => (&["board-rk3566"], false),
            Self::MicroDuck => (&["board-microduck"], false),
        };
        match self {
            Self::X86_64 => (KernelArch::X86_64, KernelFormat::Elf64, "_start", features, defaults),
            _ => (KernelArch::Aarch64, KernelFormat::Arm64LinuxImage, "_head", features, defaults),
        }
    }
}

// This image has no host test harness.
const _: () = {
    use {KernelArch::{Aarch64, X86_64}, KernelBoard as B, KernelFormat::{Arm64LinuxImage, Elf64}};
    const fn same(a: &str, b: &str) -> bool {
        let (a, b) = (a.as_bytes(), b.as_bytes());
        let mut i = 0;
        while i < a.len() && i < b.len() && a[i] == b[i] { i += 1; }
        i == a.len() && i == b.len()
    }
    const fn arm64(board: B, feature: &str) -> bool {
        matches!(board.build(), (Aarch64, Arm64LinuxImage, entry, [only], false) if same(entry, "_head") && same(only, feature))
    }
    assert!(matches!(B::X86_64.build(), (X86_64, Elf64, entry, [], true) if same(entry, "_start")));
    assert!(matches!(B::Apple.build(), (Aarch64, Arm64LinuxImage, entry, [granule, board], false)
        if same(entry, "_head") && same(granule, "page-16k") && same(board, "board-apple")));
    assert!(arm64(B::Rk3399, "board-rk3399") && arm64(B::Rk3566, "board-rk3566") && arm64(B::MicroDuck, "board-microduck"));
    assert!(!arm64(B::MicroDuck, "board-rk3566") && !arm64(B::Rk3399, "board-rk33"));
    assert!(matches!(B::pick(false, 4096, false, false, true), Some(B::X86_64)));
    assert!(matches!(B::pick(true, 16384, false, false, false), Some(B::Apple)));
    assert!(matches!(B::pick(true, 4096, false, false, true), Some(B::Rk3399)));
    assert!(matches!(B::pick(true, 4096, false, true, false), Some(B::Rk3566)));
    assert!(matches!(B::pick(true, 4096, true, true, false), Some(B::MicroDuck)));
    assert!(B::pick(true, 4096, false, false, false).is_none());
    assert!(B::pick(true, 65536, true, true, true).is_none());
};

/// Resolve the kernel and its drivers from the mounted revision for this image's board.
pub fn kernel_build_spec(src_root: &str, page_size: u64) -> Result<KernelBuildSpec, String> {
    let board = KernelBoard::of_image(page_size)
        .ok_or_else(|| format!("this image does not name the board to build a kernel for ({page_size}-byte pages)"))?;
    kernel_build_spec_for_board(src_root, board)
}

/// Resolve `board`'s kernel and its drivers from the mounted revision.
pub fn kernel_build_spec_for_board(src_root: &str, board: KernelBoard) -> Result<KernelBuildSpec, String> {
    let root = Path::new(src_root);
    let (arch, format, entry, features, defaults) = board.build();
    KernelBuildSpec::from_cargo_manifest_ex(
        &root.join("os/kernel/Cargo.toml"), arch, format,
        kernel_verify::X86_64_KERNEL_LINK_BASE, entry, features, defaults, &root.join("libs/relax/compiler/std"),
    )
}

/// Steps 2 and 3: build the kernel with Relax, then check it the way the kernel will.
pub fn build_and_verify(cfg: &SelfUpdateConfig, page_size: u64, commit_oid: Option<[u8; 20]>) -> Result<BuiltKernel, SelfUpdateError> {
    let spec = kernel_build_spec(&cfg.src_root, page_size).map_err(|e| fail("build", e))?;
    if !Path::new(&spec.root_path).exists() {
        return Err(fail("build", format!("no kernel source at {}", spec.root_path)));
    }
    let started = Instant::now();
    let artifact = compile_kernel_o3(&Arc::new(relax_compiler::Session::default()), &spec).map_err(|e| fail("build", e))?;
    println!(
        "[self-update] built the kernel: {} KiB, {} functions at O3, {} asm blocks, sha256={}, {} ms",
        artifact.bytes.len() >> 10,
        artifact.functions_compiled_o3,
        artifact.asm_blocks_assembled,
        hex(&artifact.sha256),
        started.elapsed().as_millis()
    );
    let info = if cfg!(target_arch = "aarch64") {
        kernel_verify::verify_arm64_kernel_image_for_page_size(&artifact.bytes, page_size)
    } else {
        kernel_verify::verify_x86_64_kernel_elf(&artifact.bytes)
    }
    .map_err(|e| fail("verify", format!("{e:?}")))?;
    let sha256 = makepad_core_util::sha256::sha256(&artifact.bytes);
    if sha256 != artifact.sha256 {
        return Err(fail("verify", "the builder's digest does not match its bytes"));
    }
    Ok(BuiltKernel { bytes: artifact.bytes, sha256, entry_va: info.entry_va, commit_oid })
}

/// A resident image as the builder hands it to the kernel.
pub struct BuiltResident {
    pub bytes: Vec<u8>,
    pub sha256: [u8; 32],
}

/// The features this image was built with, as `makepad os build resident` names them for its board.
fn resident_flags() -> Vec<String> {
    let x86 = cfg!(target_arch = "x86_64");
    let features: Vec<&str> = [("relax", !x86), ("gpu-apple-agx", !x86 && cfg!(feature = "gpu-apple-agx")),
        ("gpu-mali", !x86 && cfg!(feature = "gpu-mali")), ("board-microduck", !x86 && cfg!(feature = "board-microduck")),
        ("board-rk3566", !x86 && cfg!(feature = "board-rk3566") && !cfg!(feature = "board-microduck")), ("selftest", cfg!(feature = "selftest"))]
        .into_iter().filter(|f| f.1).map(|f| f.0).collect();
    let mut flags = vec!["--bin".to_owned(), "makepad-relax".into()];
    if !x86 { flags.push("--no-default-features".into()); }
    if !features.is_empty() { flags.extend(["--features".into(), features.join(",")]); }
    flags
}

/// This image's own build from the mounted revision `commit_oid`.
pub fn resident_build_spec(src_root: &str, commit_oid: &[u8; 20]) -> ResidentBuildSpec {
    let arch = if cfg!(target_arch = "aarch64") { KernelArch::Aarch64 } else { KernelArch::X86_64 };
    let mut spec = ResidentBuildSpec::new(arch, ResidentSource::Workspace(ResidentWorkspace {
        package: "makepad-os-relax-host".into(), flags: resident_flags(), revision: hex(commit_oid),
        provided: crate::provided_host::PROVIDED.iter().map(|c| c.name.replace('_', "-")).collect(),
    }));
    // (the default is where the running image was built)
    spec.unwind_runtime = Path::new(src_root).join(UNWIND_RUNTIME);
    spec
}

/// The interfaces `kernel` serves a resident, as the kernel that stages the pair judges them.
fn interfaces_of(kernel: &BuiltKernel) -> Result<KernelInterfaces, SelfUpdateError> {
    let kind = if cfg!(target_arch = "aarch64") { KernelImageKind::Arm64Image } else { KernelImageKind::X86_64Elf };
    kind.pal(&kernel.bytes).map(KernelInterfaces::of_pal).ok_or_else(|| fail("verify", "the built kernel names no PAL version"))
}

/// Builds the resident with Relax, then checks what its loaders read of it, for a kernel that
/// serves `kernel`.
pub fn build_and_verify_resident(cfg: &SelfUpdateConfig, commit_oid: &[u8; 20], kernel: &KernelInterfaces) -> Result<BuiltResident, SelfUpdateError> {
    let dir = Path::new(&cfg.src_root).join("os/relax_host");
    if !dir.join("Cargo.toml").exists() {
        return Err(fail("build", format!("no resident source at {}", dir.display())));
    }
    let started = Instant::now();
    std::env::set_var("RELAX_WORKSPACE", &dir);
    let artifact = compile_resident_o3(&Arc::new(relax_compiler::Session::default()), &resident_build_spec(&cfg.src_root, commit_oid)).map_err(|e| fail("build", e))?;
    println!(
        "[self-update] built the resident: {} KiB, {} functions at O3, {} frames, sha256={}, {} ms",
        artifact.bytes.len() >> 10,
        artifact.functions_compiled_o3,
        artifact.frames,
        hex(&artifact.sha256),
        started.elapsed().as_millis()
    );
    let needs = CompatTuple::of_resident(&artifact.bytes).map_err(|e| fail("verify", format!("{e:?}")))?
        .ok_or_else(|| fail("verify", "the resident names no interfaces"))?;
    kernel.admit(&needs).map_err(|e| fail("verify", format!("{e:?}")))?;
    let id = jit_identity::extract_jit_identity(&artifact.bytes).map_err(|e| fail("verify", format!("{e:?}")))?;
    if id.entries.is_empty() || id.defined_global_symbols.is_empty() {
        return Err(fail("verify", "the tables Relax code links with are empty"));
    }
    let machine = if cfg!(target_arch = "aarch64") { elf::EM_AARCH64 } else { elf::EM_X86_64 };
    let parsed = elf::ParsedElf64::parse_in_range(&artifact.bytes, machine, abi::VA_JIT_HOST_BASE, abi::VA_JIT_HOST_END).map_err(|e| fail("verify", format!("{e:?}")))?;
    let table = artifact.sections.iter().find(|s| s.name == "mkp_unwind")
        .and_then(|s| parsed.va_slice(&artifact.bytes, s.address, s.size))
        .ok_or_else(|| fail("verify", "the resident has no unwind table"))?;
    UnwindTable::parse(table).map_err(|e| fail("verify", format!("the unwind table: {e:?}")))?;
    let sha256 = makepad_core_util::sha256::sha256(&artifact.bytes);
    if sha256 != artifact.sha256 {
        return Err(fail("verify", "the builder's digest does not match its bytes"));
    }
    Ok(BuiltResident { bytes: artifact.bytes, sha256 })
}

/// Stages the resident for the kernel staged from the same commit, else for a copy of the active
/// one: the kernel tells the two images apart. Returns the slot.
pub fn stage_resident(pal: &KernelPalTable, resident: &BuiltResident, commit_oid: &[u8; 20]) -> Result<u8, SelfUpdateError> {
    let rc = (pal.kernel_self_update_stage)(resident.bytes.as_ptr(), resident.bytes.len(), resident.sha256.as_ptr(), commit_oid.as_ptr());
    u8::try_from(rc).map_err(|_| fail("stage", format!("the resident ({} KiB) was refused by the kernel (errno {})", resident.bytes.len() >> 10, -rc)))
}

/// Step 4: the kernel writes the image to the inactive slot. Returns that slot.
pub fn stage(pal: &KernelPalTable, kernel: &BuiltKernel) -> Result<u8, SelfUpdateError> {
    let oid = kernel.commit_oid.as_ref().map_or(std::ptr::null(), |o| o.as_ptr());
    let rc = (pal.kernel_self_update_stage)(kernel.bytes.as_ptr(), kernel.bytes.len(), kernel.sha256.as_ptr(), oid);
    if rc < 0 {
        return Err(fail("stage", format!("refused by the kernel (errno {})", -rc)));
    }
    Ok(rc as u8)
}

/// Names source files from the root of the mount in both images, as a host's build does. Relax asks
/// for the root once per process, and a later app's is the same: call it before the update's thread
/// and the app's start can ask.
pub fn name_sources(cfg: &SelfUpdateConfig) -> Result<(), SelfUpdateError> {
    std::env::set_var("RELAX_WORKSPACE", &cfg.src_root);
    name_files_from(Path::new(&cfg.src_root)).map_err(|e| fail("build", e))
}

/// The whole loop, after `name_sources`. On success the machine is running the trial kernel and
/// this never returns; every return is a failure, with the step that failed.
pub fn update_os(pal: &'static KernelPalTable, cfg: &SelfUpdateConfig, source: &mut dyn SourceFetch) -> SelfUpdateError {
    let mut run = || -> Result<i32, SelfUpdateError> {
        let oid = source.fetch().map_err(|e| fail("fetch", e))?;
        println!("[self-update] source at commit {}", oid.map_or("(unknown)".into(), |o| hex(&o)));
        if cfg.resident {
            crate::app_boot::set_homes();
            // the macros and the build script answers of the image's own crates
            crate::provided_host::register_native_macros();
            crate::provided_host::register_script_answers();
            crate::app_boot::prepare_relax(pal);
            std::env::set_var("RELAX_STD", Path::new(&cfg.src_root).join("libs/relax/compiler/std"));
        }
        let kernel = build_and_verify(cfg, pal.page_size, oid)?;
        let active = cfg.resident && status(pal).is_ok_and(|st| st.active_digest == kernel.sha256);
        let resident = if cfg.resident {
            let oid = oid.ok_or_else(|| fail("build", "the source names no commit to pair the images by"))?;
            let serves = if active { KernelInterfaces::OWN } else { interfaces_of(&kernel)? };
            Some((build_and_verify_resident(cfg, &oid, &serves)?, oid))
        } else {
            None
        };
        let mut slot = if active { 0 } else { stage(pal, &kernel)? };
        if let Some((resident, oid)) = &resident {
            slot = stage_resident(pal, resident, oid)?;
            println!("[self-update] slot {} pairs resident sha256={} with {} kernel", slot, hex(&resident.sha256), if active { "the active" } else { "the new" });
        }
        drop(resident);
        println!("[self-update] staged slot {} sha256={} entry {:#x}; trial kexec, {} ms to commit", slot, hex(&kernel.sha256), kernel.entry_va, cfg.trial_timeout_ms);
        drop(kernel);
        Ok((pal.kernel_self_update_kexec)(cfg.trial_timeout_ms))
    };
    match run() {
        Ok(rc) => fail("kexec", format!("the trial jump failed (errno {}); the journal rolled it back", -rc)),
        Err(e) => e,
    }
}

}

/// How often a resident build tells the kernel that it gets on: well inside the shortest watchdog
/// a board arms.
#[cfg(feature = "kernel-aot")]
const BUILD_LOOK: Duration = Duration::from_secs(1);
/// The longest a build renews the watchdog, as long as `makepados.net` may set it: one that spins
/// for good still ends in a reset.
#[cfg(feature = "kernel-aot")]
const BUILD_LIMIT: Duration = Duration::from_secs(makepad_os_core::abi::NetBootCfg::MAX_WATCHDOG_SECS as u64);

/// Whether threads that ran `ran_ns` within `span_ns` get a build on: a tenth of one core. A build
/// that waits for good runs less, whatever the services beside it do.
#[cfg(feature = "kernel-aot")]
const fn build_gets_on(ran_ns: u64, span_ns: u64) -> bool {
    ran_ns != 0 && ran_ns >= span_ns / 10
}

// This image has no host test harness.
#[cfg(feature = "kernel-aot")]
const _: () = {
    assert!(build_gets_on(1_000_000_000, 1_000_000_000) && build_gets_on(100_000_000, 1_000_000_000));
    assert!(!build_gets_on(99_999_999, 1_000_000_000) && !build_gets_on(0, 0));
};

/// Lists the threads into `threads`, in tid order.
#[cfg(feature = "kernel-aot")]
fn list_threads(pal: &KernelPalTable, threads: &mut Vec<PalThreadStat>) {
    let mut cap = threads.capacity().max(128);
    loop {
        threads.resize(cap, PalThreadStat::default());
        let total = (pal.thread_list_stats)(threads.as_mut_ptr(), cap);
        if total <= cap { return threads.truncate(total); }
        // (more may start meanwhile)
        cap = total.saturating_add(16);
    }
}

/// Waits for the resident build's thread, on the thread that would start the app. Until then the
/// kernel sees no first frame, so each look that finds the build getting on renews the boot's
/// watchdog in the app's place. The kernel ignores that on a trial, and from the jump into one.
#[cfg(feature = "kernel-aot")]
fn join_build<T>(pal: &KernelPalTable, build: std::thread::JoinHandle<T>) -> std::thread::Result<T> {
    // (the first PAL with `thread_list_stats`)
    if pal.version < 16 {
        println!("[self-update] this kernel (PAL version {}) does not tell how a build gets on: a watchdog shorter than the build resets the machine", pal.version);
        return build.join();
    }
    let started = Instant::now();
    let (mut at, mut before, mut threads) = (started, Vec::new(), Vec::new());
    list_threads(pal, &mut before);
    while !build.is_finished() {
        std::thread::sleep(BUILD_LOOK);
        let now = Instant::now();
        if now.saturating_duration_since(started) >= BUILD_LIMIT {
            println!("[self-update] the build has run for {} s: it no longer renews the watchdog", BUILD_LIMIT.as_secs());
            break;
        }
        list_threads(pal, &mut threads);
        let span = u64::try_from(now.saturating_duration_since(at).as_nanos()).unwrap_or(u64::MAX);
        let gets_on = build_gets_on(image_threads_ran_ns(&before, &threads), span);
        at = now;
        std::mem::swap(&mut before, &mut threads);
        if gets_on {
            let rc = (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_UPDATE_BUILDING);
            if rc != 0 {
                println!("[self-update] this kernel takes no word from a build (errno {}): a watchdog shorter than the build resets the machine", -rc);
                break;
            }
        }
    }
    build.join()
}

/// Restarts the machine, or stops here: after a resident build, this process can start no app.
#[cfg(feature = "kernel-aot")]
fn restart_or_park(pal: &KernelPalTable) -> ! {
    // (the first PAL with `reboot_mode`)
    if pal.version < 11 {
        println!("[self-update] this kernel (PAL version {}) has no restart: stopped until the machine is reset", pal.version);
    } else {
        // Nobody is there to take a refusal, and the new system waits: a failure is only logged.
        let _ = crate::fs_bridge::flush_before_restart();
        // Apple Silicon queues its restart and returns 0; every other board returns a refusal only
        match (pal.reboot_mode)(makepad_os_core::abi::REBOOT_NORMAL) {
            0 => println!("[self-update] restart requested"),
            rc => println!("[self-update] the restart was refused (errno {}): stopped until the machine is reset", -rc),
        }
    }
    loop { std::thread::sleep(Duration::from_secs(3600)); }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Why the kernel did not report the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusError {
    /// `-EPERM`: no update authority here (no device key provisioned, or a Hard-RT caller).
    NoAuthority,
    /// A journal write began and its outcome is unknown until the store is mounted again.
    Indeterminate,
    /// `-ENOENT`: no store is mounted, so there is no journal to read.
    NoJournal,
    Errno(i32),
}

impl StatusError {
    pub fn from_rc(rc: i32) -> Self {
        const EPERM: i32 = 1;
        const ENOENT: i32 = 2;
        match rc {
            STORE_PUBLISH_INDETERMINATE => Self::Indeterminate,
            rc if rc == -EPERM => Self::NoAuthority,
            rc if rc == -ENOENT => Self::NoJournal,
            rc => Self::Errno(-rc),
        }
    }
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAuthority => f.write_str("no update authority on this device (errno 1)"),
            Self::Indeterminate => f.write_str("the last journal write may or may not be durable; the next boot reads which one is"),
            Self::NoJournal => f.write_str("no journal: no store is mounted (errno 2)"),
            Self::Errno(e) => write!(f, "the journal is unreadable (errno {e})"),
        }
    }
}

pub fn status(pal: &KernelPalTable) -> Result<SelfUpdateStatus, StatusError> {
    let mut st = SelfUpdateStatus::default();
    match (pal.kernel_self_update_status)(&mut st) {
        0 => Ok(st),
        rc => Err(StatusError::from_rc(rc)),
    }
}

/// This boot is the trial of a staged slot: the journal says so, and the kernel was told so.
pub fn is_trial_boot(pal: &KernelPalTable, st: &SelfUpdateStatus) -> bool {
    st.state == SELF_UPDATE_STATE_TRIAL_ARMED && pal.boot_flags & BOOT_FLAG_TRIAL_BOOT != 0 && u32::from(st.trial_slot) == pal.boot_slot
}

/// A panic runs the destructors of the frames it leaves and ends in its catch: the image's unwind
/// table and the thread-locals the unwinder keeps its state in are whole.
fn unwinds() -> Result<(), String> {
    struct Passed<'a>(&'a std::cell::Cell<u32>);
    impl Drop for Passed<'_> {
        fn drop(&mut self) { self.0.set(self.0.get() + 1); }
    }
    #[inline(never)]
    fn leave(depth: u32, passed: &std::cell::Cell<u32>) -> u32 {
        let _frame = Passed(passed);
        if depth == 0 { std::panic::resume_unwind(Box::new(0x4d4b_5055u32)) }
        std::hint::black_box(leave(depth - 1, passed)) + 1
    }
    let passed = std::cell::Cell::new(0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| leave(3, &passed)));
    match caught {
        Err(p) if p.downcast_ref() == Some(&0x4d4b_5055u32) && passed.get() == 4 && !std::thread::panicking() => Ok(()),
        Err(_) => Err(format!("a panic passed {} of 4 frames, or lost its payload", passed.get())),
        Ok(_) => Err("a panic did not unwind".into()),
    }
}

/// The trial's health gate. Every check names what it saw; the first failure stops the gate.
pub fn health_gate(pal: &KernelPalTable, soak_ms: u64) -> Result<String, String> {
    let started = Instant::now();
    // (a) the cores came up and the heap works.
    if pal.cpu_count == 0 {
        return Err("no CPU reported".into());
    }
    let mut block = vec![0u8; 1 << 20];
    for (i, b) in block.iter_mut().enumerate() {
        *b = i as u8;
    }
    if block.iter().enumerate().any(|(i, &b)| b != i as u8) {
        return Err("the heap does not hold what was written".into());
    }
    drop(block);
    unwinds()?;
    // (b) the store reads back what it was given, and the source mount answers.
    let probe = started.elapsed().as_nanos().to_le_bytes();
    if (pal.store_put)(HEALTH_PROBE_KEY.as_ptr(), HEALTH_PROBE_KEY.len(), probe.as_ptr(), probe.len()) != 0 {
        return Err("the store refused a write".into());
    }
    let mut back = [0u8; 16];
    let n = (pal.store_get)(HEALTH_PROBE_KEY.as_ptr(), HEALTH_PROBE_KEY.len(), back.as_mut_ptr(), back.len());
    let _ = (pal.store_delete)(HEALTH_PROBE_KEY.as_ptr(), HEALTH_PROBE_KEY.len());
    if n != probe.len() as i64 || back != probe {
        return Err("the store did not read back its write".into());
    }
    let source = match shim::git_head_oid() {
        Some(head) => {
            let entries = std::fs::read_dir("/src").map_err(|e| format!("the source mount is unreadable: {e}"))?.count();
            if entries == 0 {
                return Err("the source mount is empty".into());
            }
            format!("/src at {}", &hex(&head)[..12])
        }
        None => "no source mount".into(),
    };
    // (c) the screen the kernel handed over is mapped.
    if pal.fb.present != 0 && pal.fb_va == 0 {
        return Err("the framebuffer was not mapped".into());
    }
    // (d) the trial keeps running for the soak.
    let soak = Duration::from_millis(soak_ms);
    while started.elapsed() < soak {
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(format!("{} cores, unwind ok, store ok, {source}, soaked {} ms", pal.cpu_count, started.elapsed().as_millis()))
}

/// At the image's start. On a trial boot: the health gate, then the commit, on a thread of their
/// own so the image's start does not wait for the soak. Otherwise: reports a rollback, and takes
/// a pending update request.
pub fn on_startup(pal: &'static KernelPalTable) {
    let st = match status(pal) {
        Ok(st) => st,
        Err(e) => {
            println!("[self-update] journal status: {e}");
            return;
        }
    };
    if is_trial_boot(pal, &st) {
        println!("[self-update] trial boot of slot {} (sha256 {}): health gate, then commit", st.trial_slot, hex(&st.staged_digest[..8]));
        let spawned = std::thread::Builder::new().name("self-update-commit".into()).spawn(move || match health_gate(pal, DEFAULT_SOAK_MS) {
            Ok(detail) => match (pal.kernel_self_update_commit)() {
                rc if rc >= 0 => println!("[self-update] committed slot {rc}: {detail}"),
                rc => match status(pal) {
                    Err(StatusError::Indeterminate) => println!("[self-update] commit failed (errno {}) and may still be durable: the trial watchdog stays armed, the next boot decides", -rc),
                    _ => println!("[self-update] commit refused (errno {}): the watchdog will roll back", -rc),
                },
            },
            Err(why) => println!("[self-update] health gate failed: {why}; no commit, the watchdog will roll back"),
        });
        if let Err(e) = spawned {
            println!("[self-update] cannot run the health gate ({e}); the watchdog will roll back");
        }
        return;
    }
    if st.state == SELF_UPDATE_STATE_ROLLED_BACK {
        println!("[self-update] the last trial was rolled back (error {:#x}); slot {} is active", st.last_error, st.active_slot);
    }
    #[cfg(not(feature = "kernel-aot"))]
    if Path::new(REQUEST_PATH).exists() {
        println!("[self-update] kernel build unavailable in this image, leaving request pending");
    }
    #[cfg(feature = "kernel-aot")]
    {
        use build::{name_sources, update_os, SelfUpdateConfig, MountedSource};
        if let Ok(why) = std::fs::read_to_string(FAILED_PATH) {
            println!("[self-update] the last update failed at {why}");
            let _ = (pal.store_delete)(FAILED_PATH.as_ptr(), FAILED_PATH.len());
        }
        let Ok(request) = std::fs::read(REQUEST_PATH) else { return };
        // (a store key: the file system over the store is read-only)
        let rc = (pal.store_delete)(REQUEST_PATH.as_ptr(), REQUEST_PATH.len());
        if rc != 0 {
            println!("[self-update] update request not taken: it cannot be removed (errno {})", -rc);
            return;
        }
        let cfg = SelfUpdateConfig { resident: request.trim_ascii() == b"resident", ..Default::default() };
        if let Err(e) = name_sources(&cfg) {
            println!("[self-update] update failed at {e}");
            return;
        }
        let resident = cfg.resident;
        let spawned = std::thread::Builder::new().name("self-update".into()).spawn(move || {
            let e = update_os(pal, &cfg, &mut MountedSource);
            println!("[self-update] update failed at {e}");
            e.to_string()
        });
        match spawned {
            Ok(update) if resident => {
                let why = join_build(pal, update).unwrap_or_else(|p| format!("build: panicked: {}", crate::panic_text(&*p)));
                let why = &why[..why.floor_char_boundary(FAILED_MAX)];
                let rc = (pal.store_put)(FAILED_PATH.as_ptr(), FAILED_PATH.len(), why.as_ptr(), why.len());
                if rc != 0 { println!("[self-update] the reason is not kept for the next start (errno {})", -rc); }
                println!("[self-update] restarting: a resident build leaves no process for an app");
                restart_or_park(pal);
            }
            Ok(_) => {}
            Err(e) => println!("[self-update] cannot start the update ({e})"),
        }
    }
}
