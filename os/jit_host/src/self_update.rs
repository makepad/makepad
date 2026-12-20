//! On-device kernel self-update, the image's half (PAL version 9).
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
//! An update is asked for by writing the file `REQUEST_PATH` (any content); it is taken once, at
//! the next start, and deleted before anything else happens, so a broken update cannot repeat
//! itself every boot.

use makepad_os_core::abi::{
    KernelPalTable, SelfUpdateStatus, BOOT_FLAG_TRIAL_BOOT, SELF_UPDATE_STATE_ROLLED_BACK, SELF_UPDATE_STATE_TRIAL_ARMED,
    STORE_PUBLISH_INDETERMINATE,
};
use makepad_os_std_shim as shim;
use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Writing this file asks for one self-update at the next start of the image.
pub const REQUEST_PATH: &str = "/selfupdate/request";
/// The store key the health gate writes and reads back.
const HEALTH_PROBE_KEY: &[u8] = b"/selfupdate/health_probe";
/// How long a trial keeps running before it may commit.
pub const DEFAULT_SOAK_MS: u64 = 5_000;

#[cfg(feature = "kernel-aot")]
mod build {
use super::*;
use makepad_os_core::kernel_verify;
use relax_compiler::aot_kernel::{compile_kernel_o3, KernelArch, KernelBuildSpec, KernelFormat};
use std::sync::Arc;

/// The trial's budget: boot, start the image, pass the gate, commit.
pub const DEFAULT_TRIAL_TIMEOUT_MS: u32 = 60_000;

#[derive(Clone, Debug)]
pub struct SelfUpdateConfig {
    /// Where the source tree is mounted (`/src/os/kernel/...`).
    pub src_root: String,
    pub trial_timeout_ms: u32,
}

impl Default for SelfUpdateConfig {
    fn default() -> Self {
        Self { src_root: "/src".into(), trial_timeout_ms: DEFAULT_TRIAL_TIMEOUT_MS }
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

/// Resolve the kernel and its drivers from the mounted revision for this host's granule.
pub fn kernel_build_spec(src_root: &str, page_size: u64) -> Result<KernelBuildSpec, String> {
    let root = Path::new(src_root);
    let arm64 = cfg!(target_arch = "aarch64");
    let (arch, format, entry) = if arm64 {
        (KernelArch::Aarch64, KernelFormat::Arm64LinuxImage, "_head")
    } else {
        (KernelArch::X86_64, KernelFormat::Elf64, "_start")
    };
    let features: &[&str] = if arm64 && page_size == 16384 { &["page-16k"] } else { &[] };
    KernelBuildSpec::from_cargo_manifest(
        &root.join("os/kernel/Cargo.toml"), arch, format,
        kernel_verify::X86_64_KERNEL_LINK_BASE, entry, features, &root.join("libs/relax/compiler/std"),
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
        "[self-update] built the kernel: {} KiB, {} functions at O3, {} asm blocks, {} ms",
        artifact.bytes.len() >> 10,
        artifact.functions_compiled_o3,
        artifact.asm_blocks_assembled,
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

/// Step 4: the kernel writes the image to the inactive slot. Returns that slot.
pub fn stage(pal: &KernelPalTable, kernel: &BuiltKernel) -> Result<u8, SelfUpdateError> {
    let oid = kernel.commit_oid.as_ref().map_or(std::ptr::null(), |o| o.as_ptr());
    let rc = (pal.kernel_self_update_stage)(kernel.bytes.as_ptr(), kernel.bytes.len(), kernel.sha256.as_ptr(), oid);
    if rc < 0 {
        return Err(fail("stage", format!("refused by the kernel (errno {})", -rc)));
    }
    Ok(rc as u8)
}

/// The whole loop. On success the machine is running the trial kernel and this never returns;
/// every return is a failure, with the step that failed.
pub fn update_os(pal: &KernelPalTable, cfg: &SelfUpdateConfig, source: &mut dyn SourceFetch) -> SelfUpdateError {
    let mut run = || -> Result<i32, SelfUpdateError> {
        let oid = source.fetch().map_err(|e| fail("fetch", e))?;
        println!("[self-update] source at commit {}", oid.map_or("(unknown)".into(), |o| hex(&o)));
        let kernel = build_and_verify(cfg, pal.page_size, oid)?;
        let slot = stage(pal, &kernel)?;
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
    Ok(format!("{} cores, store ok, {source}, soaked {} ms", pal.cpu_count, started.elapsed().as_millis()))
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
    if Path::new(REQUEST_PATH).exists() {
        use build::{update_os, SelfUpdateConfig, MountedSource};
        if let Err(e) = std::fs::remove_file(REQUEST_PATH) {
            println!("[self-update] update request not taken: it cannot be removed ({e})");
            return;
        }
        let spawned = std::thread::Builder::new().name("self-update".into()).spawn(move || {
            let e = update_os(pal, &SelfUpdateConfig::default(), &mut MountedSource);
            println!("[self-update] update failed at {e}");
        });
        if let Err(e) = spawned {
            println!("[self-update] cannot start the update ({e})");
        }
    }
}
