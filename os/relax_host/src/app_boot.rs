//! The unified cached-JIT app boot: `makepad-dso` or `makepad-app-wm` on the Rigol DHO800/900
//! (Mali-T860; `/boot/app` picks) and `makepad-app-wm` on the x86_64 workstation (NVIDIA), all
//! compiled on the device from `/src` (the `MKPGIT01` pack, the commercial `MKPGIT02` pack at
//! `/src/apps/commercial`, `/overlay/src` over both). The code pool, CodeDB and device shader
//! binaries persist under `/cache`.
//!
//! 1. Register the platform's HAL backend on `Hal::global()`, its draw dialect and shader
//!    cache, its host bridges and the provided crates (`provided_host`).
//! 2. Link the app from the pool's sealed generation for this image, the git packs, the overlay
//!    and the host ABI (`pool_boot`). Its front end hydrates from CodeDB on demand.
//! 3. Without one, compile the image's app at O3 into the pool and slabs, drop the compiler's
//!    unit and link again. Source edits and any other refusal load the cold front end on a
//!    supervisor thread instead, and keep nothing.
//! 4. Update the boot framebuffer while the app starts. Its first window frame closes CPU
//!    access and starts the shader writer and the desktop beside a scope. Std verification
//!    follows any background prelink.

use makepad_hal::{backend_id, dialect, types::clock_ns};
use makepad_os_core::abi::{FramebufferInfo, KernelPalTable, PixelFormat};
use makepad_os_core::boot_splash::{self, milestone, DirectFbGate, GateWait, LaunchMarks};
use makepad_os_core::jit_manifest::{codegen_opts_hash, JitBootManifest, PoolTarget, SealError};
use makepad_os_core::jit_prewarm::O3RuntimeTuning;
use makepad_os_relax_host::{jit_cache, o3_prewarm};
use makepad_os_std_shim as shim;
use relax_boot::baremetal::{BootProgressChannel, BootProgressSnapshot, BootStage, STATUS_TEXT_CAP};
use relax_compiler::cache::{Cache, PoolBackendMode};
use relax_compiler::jit::{self, FnKey, Unit};
use relax_compiler::owner;
use relax_compiler::program::{DefId, DefKind, Program};
use std::fmt::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Once, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// What one device boots, and how.
#[derive(Clone, Debug)]
pub struct AppTarget {
    /// The boot manifest's app identity.
    pub app_id: &'static str,
    /// The boot screen's title.
    pub display_name: &'static str,
    /// The Cargo package compiled.
    pub package_name: &'static str,
    /// The package's manifest on the device.
    pub manifest_path: &'static str,
    /// The function the app starts at in its root crate.
    pub entry_symbol: &'static str,
    pub hal_backend: u32,
    pub shader_dialect: u32,
    /// The C-ABI exports JIT code links by name on this host (part of the boot cache's key).
    pub host_c_abi_exports: &'static [(&'static str, &'static str)],
    /// The apps a desktop opens once it is up, unless the person chose its own
    /// (`~/.makepad/wm/autostart`) and `/etc/wm.conf` has none: the WM's `MAKEPAD_WM_AUTOSTART`, a comma list.
    pub autostart: &'static str,
    /// The person edits this app on the device (`/overlay/src`): a launch of edited sources never
    /// seals into the code pool, and an edited app that fails stays resident for the next edit
    /// instead of failing the boot.
    pub supervised_edits: bool,
}

impl AppTarget {
    /// The Rigol DHO800/900: `makepad-dso` from the commercial pack, on the Mali-T860. It seals
    /// with the same host table as `rigol_wm`, so the WM started beside it (`start_desktop_beside`)
    /// links from the scope's own generation (`jit-prewarm --app dso-wm`).
    #[cfg(feature = "gpu-mali")]
    pub fn rigol_dso() -> Self {
        AppTarget {
            app_id: "makepad-dso",
            display_name: "Makepad DSO",
            package_name: "makepad-dso",
            manifest_path: "/src/apps/commercial/dso/Cargo.toml",
            entry_symbol: "main",
            hal_backend: backend_id::MALI,
            shader_dialect: dialect::MIDGARD,
            host_c_abi_exports: makepad_os_core::jit_manifest::DHO900_WM_HOST_C_ABI_EXPORTS,
            autostart: "",
            supervised_edits: true,
        }
    }

    /// The x86_64 workstation: `makepad-app-wm` on the NVIDIA GPU.
    pub fn x86_wm() -> Self {
        AppTarget {
            app_id: "makepad-wm",
            display_name: "Makepad WM",
            package_name: "makepad-app-wm",
            manifest_path: "/src/apps/wm/Cargo.toml",
            entry_symbol: "main",
            hal_backend: backend_id::NVCHANNEL,
            shader_dialect: dialect::SASS,
            host_c_abi_exports: makepad_os_core::jit_manifest::X86_WM_HOST_C_ABI_EXPORTS,
            autostart: "",
            supervised_edits: false,
        }
    }

    #[cfg(all(feature = "cpu-gop", target_arch = "x86_64"))]
    fn sandbox() -> Self {
        Self {
            app_id: "makepad-sandbox",
            display_name: "Sandbox",
            package_name: "makepad-sandbox",
            manifest_path: "/src/apps/commercial/sandbox/Cargo.toml",
            ..Self::x86_wm()
        }
    }

    /// The Rigol DHO800/900: the workstation's `makepad-app-wm` from the base pack, on the
    /// Mali-T860's built-in panel, beside the DSO host's front-panel bridge.
    #[cfg(feature = "gpu-mali")]
    pub fn rigol_wm() -> Self {
        AppTarget {
            hal_backend: backend_id::MALI,
            shader_dialect: dialect::MIDGARD,
            host_c_abi_exports: makepad_os_core::jit_manifest::DHO900_WM_HOST_C_ABI_EXPORTS,
            ..AppTarget::x86_wm()
        }
    }

    /// Apple Silicon (`t8132` M4): `makepad-app-wm` from `/src` on the AGX G16G GPU + HDMI
    /// swapchain + USB-C HID, hosting child Relax app domains. It boots into the Browser.
    pub fn apple_wm() -> Self {
        AppTarget {
            hal_backend: backend_id::AGX,
            shader_dialect: dialect::AGX,
            host_c_abi_exports: makepad_os_core::jit_manifest::APPLE_WM_HOST_C_ABI_EXPORTS,
            autostart: "browser",
            ..AppTarget::x86_wm()
        }
    }

    /// Headless x86_64 VM (`makepad-app-wm` without a PCI GPU): keeps the x86_64 WM host ABI
    /// export table so prewarmed x86_64 pool generations match identically.
    pub fn x86_headless_wm() -> Self {
        AppTarget {
            hal_backend: backend_id::HEADLESS,
            shader_dialect: dialect::NONE,
            ..AppTarget::x86_wm()
        }
    }

    /// Headless ARM64 `board-virt` VM (`makepad-app-wm` without AGX/Mali): keeps the ARM64 WM
    /// host ABI export table so prewarmed `aarch64-linux-lse` pool generations match identically.
    pub fn arm64_headless_wm() -> Self {
        AppTarget {
            hal_backend: backend_id::HEADLESS,
            shader_dialect: dialect::NONE,
            autostart: "",
            ..AppTarget::apple_wm()
        }
    }

    /// The target this store's sources boot, if any. ARM64: Apple Silicon boots `apple_wm` when
    /// `/sys/apple-handoff` is present; `board-virt` boots `arm64_headless_wm`; Rigol picks
    /// `/boot/app` (`dso` or `wm`). x86_64: `x86_wm` when an NVIDIA PCI GPU is present, or in a
    /// `cpu-gop` VM whose `/boot/app` is `wm`, else `x86_headless_wm`.
    pub fn for_store(pal: &'static KernelPalTable) -> Option<AppTarget> {
        #[cfg(feature = "vm-host")]
        use makepad_os_apple_core::apple_handoff::APPLE_HANDOFF_KEY;
        let held = |target: &AppTarget| Path::new(target.manifest_path).is_file();
        if cfg!(target_arch = "aarch64") {
            #[cfg(feature = "vm-host")]
            if Path::new(APPLE_HANDOFF_KEY).is_file() && held(&AppTarget::apple_wm()) {
                return Some(AppTarget::apple_wm());
            }
            if is_arm64_virt_board(pal) && held(&AppTarget::arm64_headless_wm()) {
                println!("[jit-boot] arm64 board-virt detected; booting makepad-wm on headless HAL");
                return Some(AppTarget::arm64_headless_wm());
            }
            #[cfg(feature = "gpu-mali")]
            {
                use makepad_os_core::jit_manifest::{BootApp, BOOT_APP_KEY};
                let key = std::fs::read_to_string(BOOT_APP_KEY).ok();
                let wanted = key.as_deref().and_then(BootApp::parse);
                let app = BootApp::choose(wanted, held(&AppTarget::rigol_dso()), held(&AppTarget::rigol_wm()))?;
                if let Some(text) = key.filter(|_| wanted != Some(app)) {
                    println!("[jit-boot] {BOOT_APP_KEY} reads {:?}: booting {app:?} (dso or wm, from what this store holds)", text.trim());
                }
                return Some(match app {
                    BootApp::Dso => AppTarget::rigol_dso(),
                    BootApp::Wm => AppTarget::rigol_wm(),
                });
            }
        }
        #[cfg(all(feature = "cpu-gop", target_arch = "x86_64"))]
        match std::fs::read_to_string(makepad_os_core::jit_manifest::BOOT_APP_KEY).as_deref().map(str::trim) {
            Ok("sandbox") => return Some(Self::sandbox()),
            // The desktop a VM draws in software and shares by Desk Link. The headless one takes no input.
            Ok("wm") if pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0 => return Some(AppTarget::x86_wm()),
            _ => {}
        }
        if cfg!(target_arch = "x86_64") && held(&AppTarget::x86_wm()) {
            if has_nvidia_pci(pal) {
                return Some(AppTarget::x86_wm());
            }
            println!("[jit-boot] no hardware GPU detected; booting makepad-wm on headless HAL");
            return Some(AppTarget::x86_headless_wm());
        }
        None
    }
}

fn is_arm64_virt_board(pal: &'static KernelPalTable) -> bool {
    if pal.version < 16 {
        return false;
    }
    let mut stat = makepad_os_core::abi::PalCoreStat::default();
    (pal.cpu_core_stats)(&mut stat, 1) > 0 && stat.arch_tag == makepad_os_core::abi::PAL_ARCH_ARM64_GENERIC
}

fn has_nvidia_pci(pal: &'static KernelPalTable) -> bool {
    use makepad_os_core::abi::PciDeviceDesc;
    use makepad_os_core::pci::{PCI_CLASS_DISPLAY, PCI_VENDOR_NVIDIA};
    if pal.version < 4 {
        return false;
    }
    let count = (pal.pci_device_count)();
    for index in 0..count {
        let mut desc = PciDeviceDesc::default();
        if (pal.pci_device_info)(index, &mut desc) == 0
            && desc.class == PCI_CLASS_DISPLAY
            && desc.vendor_id == PCI_VENDOR_NVIDIA
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------
// Bring-up
// ---------------------------------------------------------------------------------------------

mod board_gpu;
pub(crate) mod desktop_beside;
mod edits;
mod pool_boot;
mod release;
mod supervisor;
pub(crate) use supervisor::{observe, observe_panic};
pub(crate) use release::OpenArchive;
pub(crate) use pool_boot::publish_child;
use board_gpu::BoardGpuHost;

static ACTIVE_GPU: OnceLock<(u32, &'static dyn BoardGpuHost)> = OnceLock::new();

fn gpu() -> &'static dyn BoardGpuHost {
    ACTIVE_GPU.get().expect("board selected before app boot").1
}

/// Runtime board check for `wm_bridge` (true when booting on Apple Silicon with AGX/handoff).
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
pub(crate) fn is_apple_silicon_host() -> bool {
    Path::new(makepad_os_apple_core::apple_handoff::APPLE_HANDOFF_KEY).exists()
}

#[cfg(target_arch = "x86_64")]
static SASS_CACHE: OnceLock<Arc<makepad_os_nv_sass::NvSassShaderCache>> = OnceLock::new();

/// The SASS compiler behind the in-memory SASS shader memo.
#[cfg(target_arch = "x86_64")]
fn compile_sass_cached(
    output: &makepad_shader::shader_output::ShaderOutput,
    ir: &mut makepad_shader::shader_ir::IrModule,
    types: &dyn makepad_shader::shader_types::ShaderTypes,
) -> Result<Vec<u8>, String> {
    use makepad_os_nv::gfx_bin::NvDrawBinary;
    SASS_CACHE.get().expect("registered SASS compiler").compile_or_lookup(output, ir, types, NvDrawBinary::compile_dialect)
        .inspect_err(|err| println!("[jit-boot] SASS shader refused: {err}"))
}

#[cfg(feature = "vm-host")]
mod linux_console;

extern "C" fn jit_install(index: u32) -> u64 {
    use relax_compiler::boot_stats;
    let end = boot_stats::installs();
    if index == u32::MAX { return end as u64; }
    if index >= end { return 0; }
    let Some(f) = boot_stats::install(index) else { return 0 };
    relax_boot::galaxy::Install { slot: f.slot, aux: f.aux, weight: f.weight, o3: f.o3 }.pack()
}

/// Zero probes the capability. Only the resident WM may confirm a normal
/// restart. The firmware chooses the disk, with no request to change it.
extern "C" fn wm_restart_to_startup_disk(confirm: u64) -> i32 {
    use relax_compiler::domain;
    // The boot domain's ID is zero. Its static block has a real address.
    let root = domain::default_base();
    if root == 0 || domain::current() != root || jit::current_thread_id() != jit::MAIN_TID.load(Ordering::Relaxed) {
        return -1; // EPERM
    }
    if !matches!(ACTIVE_GPU.get(), Some((backend_id::AGX, _))) {
        return -38; // ENOSYS
    }
    let Some(pal) = BOOT_PAL.get().filter(|pal| pal.version >= 11) else { return -38 };
    match confirm {
        0 => 0,
        0x5357_4954_4348_4F53 => match crate::fs_bridge::flush_before_restart() {
            Ok(()) => (pal.reboot_mode)(makepad_os_core::abi::REBOOT_NORMAL),
            Err(e) => -e,
        },
        _ => -22, // EINVAL
    }
}

/// The platform's HAL backend on `Hal::global()`, its dialect and shader cache, its bridges.
fn bring_up(pal: &'static KernelPalTable, target: &AppTarget) -> Result<(), String> {
    if !shim::register_host_symbol("mkp_jit_install", jit_install as *const () as usize) {
        return Err("Cannot register the Relax install log".into());
    }
    #[cfg(feature = "vm-host")]
    if !shim::register_host_symbol("mkp_linux_console", linux_console::console as *const () as usize) {
        return Err("Cannot register the Linux serial console".into());
    }
    let service_call: makepad_os_core::abi::services::RawCall = crate::service_host::call;
    if !shim::register_host_symbol(crate::service_host::EXPORT.0, service_call as *const () as usize) {
        return Err("Cannot register mkp_service_call".into());
    }
    makepad_os_relax_host::register_input_inject_symbol()?;
    // Without it TLS runs its portable ciphers: no reason to stop a boot.
    if let Err(why) = makepad_os_relax_host::hw_aes::register_symbols() { eprintln!("[hw-aes] {why}"); }
    makepad_os_relax_host::hwenc_bridge::register_symbols()?;
    makepad_os_relax_host::hwdec_bridge::register_symbols()?;
    o3_prewarm::install_pool_prewarm(pool_boot::open_pool_batch).map_err(|_| "duplicate pool prewarm service")?;
    o3_prewarm::register_symbols()?;
    makepad_os_relax_host::sys_snapshot::register_symbols(pal)?;
    // A WM beside the boot app links it too; it answers only the boot WM.
    const RESTART: &str = "mkp_wm_restart_to_startup_disk";
    if target.host_c_abi_exports.iter().any(|&(name, _)| name == RESTART)
        && !shim::register_host_symbol(RESTART, wm_restart_to_startup_disk as *const () as usize) {
        return Err("Cannot register the WM restart command".into());
    }
    if target.app_id == "makepad-wm" {
        makepad_os_relax_host::hwenc_bridge::allow_privileged_root(true);
        o3_prewarm::allow_privileged_root(true);
    }
    gpu().bring_up(pal, target)
}

static BOOT_PAL: OnceLock<&'static KernelPalTable> = OnceLock::new();

fn pal_free_ram_bytes() -> u64 {
    BOOT_PAL.get().map_or(u64::MAX, |pal| (pal.free_frames)().saturating_mul(pal.page_size))
}

/// The RAM the baseline O3 compiles can use.
fn spare_ram_bytes() -> u64 { o3_prewarm::spare_ram(pal_free_ram_bytes()) }

static BOARD_UI_BUSY: OnceLock<fn() -> bool> = OnceLock::new();

/// Keep O3 upgrades behind the same startup barrier as prewarm.
/// Building replacement bodies while the first image is being staged
/// competes for its memory and can change the startup call graph.
fn o3_upgrades_busy() -> bool {
    !STARTUP_CACHE_SETTLED.load(Ordering::Acquire)
        || relax_compiler::domain::loading() || BOARD_UI_BUSY.get().is_some_and(|busy| busy())
}

static RELAX_PREPARED: OnceLock<O3RuntimeTuning> = OnceLock::new();

#[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
fn probe_relax_jit_hud() -> makepad_os_core::jit_hud::JitHudInput {
    use makepad_os_core::jit_hud::JitHudInput;
    use relax_compiler::postframe;

    let snap = postframe::live_snapshot();
    let hyd = postframe::hydrate_status();
    let ui_in_episode = postframe::ui_in_episode();
    let compiled_fns = jit::COMPILED_FNS.load(Ordering::Relaxed);
    let (ahead_done, ahead_pending) = postframe::ahead_progress();
    let mut input = JitHudInput {
        ui_waiting: snap.ui_waiting || (postframe::ui_idle_ns() == 0 && ui_in_episode),
        ui_in_episode,
        ui_stall_ns: snap.ui_stall_ns,
        ui_wait_ns_total: snap.ui_wait_ns,
        owner_wait_ns_total: snap.owner_wait_ns,
        installed_fns: snap.installed_fns,
        compiled_fns,
        ahead_done,
        ahead_pending,
        o2_done: 0,
        o2_pending: 0,
        o3_done: u64::from(snap.o3_done),
        o3_pending: u64::from(snap.o3_queued) + u64::from(snap.o3_active),
        o3b_done: u64::from(snap.o3b_done),
        // Each upgrade is asked for by itself: none waits.
        o3b_eligible: u64::from(snap.o3b_done) + u64::from(snap.o3b_active),
        o3b_active: u64::from(snap.o3b_active),
        settle_active: snap.settle_active,
        ..JitHudInput::default()
    };
    let label_len = usize::from(snap.label_len).min(snap.label.len());
    if let Ok(label) = std::str::from_utf8(&snap.label[..label_len]) {
        input.set_label(label);
    }
    if let Some(h) = hyd {
        let pct = ((u32::from(h.permille) * 100) / 1000).min(100);
        if input.ui_waiting || h.state == jit::HydrateState::Hydrating {
            input.ahead_done = u64::from(h.permille);
            input.ahead_pending = u64::from(1000u16.saturating_sub(h.permille));
            if input.ui_waiting {
                if h.state == jit::HydrateState::Failed {
                    input.set_label("Loading failed");
                } else {
                    input.set_label(&format!("Loading Relax {pct}%"));
                }
            } else {
                input.set_label(&format!("JIT {pct}%"));
            }
        }
    }
    input
}

fn active_o3_tuning() -> O3RuntimeTuning {
    if let Some(tuning) = RELAX_PREPARED.get() { return *tuning; }
    let (cpus, total_ram) = BOOT_PAL
        .get()
        .map_or((4usize, 4u64 << 30), |pal| (pal.cpu_count as usize, pal.total_ram_bytes));
    let constrained_storage = shim::store_free_bytes()
        .is_some_and(|(_, total)| total > 0 && total < makepad_os_core::jit_manifest::JIT_CACHE_LARGE_STORE_BYTES);
    O3RuntimeTuning::for_machine(cpus, total_ram, constrained_storage)
}

/// Relax's own folders: in RAM, apart from the person's files.
const CARGO_HOME: &str = "/tmp/.cargo";
const RELAX_HOME: &str = "/tmp/.relax";

/// Sets the homes of the process environment before the first compile; a board's bring-up may
/// have named its own `HOME`. `HOME` is where apps keep the person's files: the persistent
/// `/home` where the image has one, else RAM. Relax would derive its cargo and run homes from
/// `HOME`; they are named so that its build folders stay in RAM either way.
pub(crate) fn set_homes() {
    let home = if Path::new("/home").is_dir() { "/home" } else { "/tmp" };
    for (name, value) in [("HOME", home), ("CARGO_HOME", CARGO_HOME), ("RELAX_HOME", RELAX_HOME)] {
        std::env::set_var(name, value);
    }
}

/// The source mount may still be in progress. Only the GPU hooks need
/// to wait for target selection and its manifest probes.
pub(crate) fn prepare_relax(pal: &'static KernelPalTable) -> &'static O3RuntimeTuning {
    RELAX_PREPARED.get_or_init(|| {
        let _ = BOOT_PAL.set(pal);
        shim::set_git_cache_scope(|insert| relax_compiler::zone_alloc::kept_with(insert));
        std::env::set_var("RELAX_STD", "/std");
        std::env::set_var("RELAX_WORKSPACE", "/src");
        std::env::set_var("RELAX_CACHE_DIR", "/tmp/relax");
        if let Err(why) = PoolBackendMode::select_for_run(|| Ok(())) { println!("[jit-boot] {why}"); }
        // Build scripts stay in /tmp. The boot stores always belong to the
        // persistent run directory, even if a driver initialized Relax first.
        relax_compiler::dirs::set_target_anchors_override(Some(relax_compiler::dirs::Anchors::of(
            &[("run", jit_cache::JIT_CACHE_DIR), ("cargo", CARGO_HOME), ("ws", "/src"), ("std", "/std")], "/std")));
        relax_compiler::lexer::register_raw_body(&["script_mod"]);
        relax_compiler::pmhost::install();
        let _ = shim::register_host_symbol("relax_first_present", jit::relax_first_present as *const () as usize);
        let _ = shim::register_host_symbol("relax_frame_done", relax_compiler::postframe::relax_frame_done as *const () as usize);
        let _ = shim::register_host_symbol("relax_boot_progress", relax_boot_progress as *const () as usize);
        let tuning = active_o3_tuning();
        jit::CHECK_FIRST.store(false, Ordering::Relaxed);
        o3_prewarm::set_ram_reserve(tuning.min_free_ram_bytes);
        jit::set_upgrade_probes(o3_upgrades_busy, spare_ram_bytes);
        jit::set_upgrade_limits(jit::UpgradeLimits {
            min_free_ram_bytes: tuning.min_free_ram_bytes,
            max_code_bytes: tuning.baseline_budget(pal_free_ram_bytes()),
        });
        tuning
    })
}

// ---------------------------------------------------------------------------------------------
// Loading the app
// ---------------------------------------------------------------------------------------------

/// The app's unit: kept for the life of the device (the app runs until power-off).
#[derive(Clone)]
struct LoadedApp {
    up: *mut Unit,
    root_crate: u32,
    main_def: DefId,
    main_slot: u32,
}

// SAFETY: the unit is leaked (it lives for the process) and every access to it from another
// thread goes through Relax's owner requests (`owner::call`, the jit API).
unsafe impl Send for LoadedApp {}

fn stage(progress: Option<&BootProgressChannel>, s: BootStage, done: u32, total: u32, text: &str) {
    if let Some(p) = progress {
        p.set_stage(s, done, total, text);
    }
}

// Ownership follows the load onto the cold supervisor and back with its LoadedApp.
struct BootProf {
    t0: Instant,
    bring_up_ms: u64,
    prepare_relax_ms: u64,
    host_abi_ms: u64,
    probe_ms: u64,
    pool_link_ms: u64,
    unit_graph_ms: u64,
    unitgraph_load_ms: u64,
    check_provided_ms: u64,
    build_scripts_ms: u64,
    substitutes_ms: u64,
    recipe_ms: u64,
    restore_front_ms: u64,
    unit_setup_ms: u64,
    cache_open_ms: u64,
    spawn_at: Option<Instant>,
    spawn_to_first_frame_ms: u64,
}

impl BootProf {
    fn new() -> Self {
        Self {
            t0: Instant::now(), bring_up_ms: 0, prepare_relax_ms: 0, host_abi_ms: 0, probe_ms: 0, pool_link_ms: 0,
            unit_graph_ms: 0, unitgraph_load_ms: 0, check_provided_ms: 0, build_scripts_ms: 0,
            substitutes_ms: 0, recipe_ms: 0, restore_front_ms: 0, unit_setup_ms: 0,
            cache_open_ms: 0, spawn_at: None, spawn_to_first_frame_ms: 0,
        }
    }

    fn measure<T>(ms: &mut u64, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let value = f();
        *ms += start.elapsed().as_millis() as u64;
        value
    }
}

struct BootInputs {
    session: Arc<relax_compiler::Session>,
    tree_key: std::sync::Mutex<Option<jit_cache::BootTree>>,
    pal: &'static KernelPalTable,
}

impl BootInputs {
    fn current_tree(&self) -> Option<jit_cache::BootTree> {
        let mut guard = self.tree_key.lock().unwrap_or_else(|e| e.into_inner());
        let tree = (*guard)?;
        if jit_cache::source_versions(self.pal) == Some(tree.versions) {
            Some(tree)
        } else {
            *guard = None;
            None
        }
    }
}

/// A session that compiles for this system (`cfg(makepad_os)`) and its processor.
pub(crate) fn boot_session() -> Arc<relax_compiler::Session> {
    let mut session = relax_compiler::Session::default();
    session.options = jit::cache_target::resident_options();
    Arc::new(session)
}

// Background O3 work waits until the launch's own work is over.
static STARTUP_CACHE_SETTLED: AtomicBool = AtomicBool::new(false);

// A single pending sweep covers every child sharing the boot compiler.
// Only the boot Unit stays pinned after its app is replaced.
struct BootCompiler {
    address: usize,
    gate: Arc<jit::HydrateGate>,
    reclaim: std::sync::mpsc::SyncSender<()>,
}

static BOOT_COMPILER: OnceLock<BootCompiler> = OnceLock::new();

// A stop can run on the UI thread or the compiler owner. Neither may sweep.
pub(crate) fn request_reclaim() {
    if let Some(boot) = BOOT_COMPILER.get() {
        if let Err(std::sync::mpsc::TrySendError::Disconnected(())) = boot.reclaim.try_send(()) {
            eprintln!("[jit-boot] compiler reclaim worker stopped");
        }
    }
}

fn reclaim_boot_compiler() -> bool {
    let Some(boot) = BOOT_COMPILER.get() else { return true };
    // A restart pauses compile jobs before it releases the old front.
    let _job = jit::compile_job();
    if !boot.gate.is_ready() || pool_boot::boot_withdrawn().load(Ordering::Acquire) { return true; }
    let generation = jit::reclaim_generation();
    // SAFETY: off-owner, with the boot Unit pinned until power-off and
    // its hydrated front protected against release across owner turns.
    let done = unsafe { jit::reclaim_for_prewarm(boot.address as *mut Unit) };
    done && generation == jit::reclaim_generation()
}

fn start_reclaim_worker(up: *mut Unit, gate: Arc<jit::HydrateGate>) {
    let _kept = relax_compiler::zone_alloc::kept();
    let (reclaim, rx) = std::sync::mpsc::sync_channel(1);
    if BOOT_COMPILER.set(BootCompiler { address: up as usize, gate, reclaim }).is_err() { return; }
    let worker = std::thread::Builder::new().name("compiler-reclaim".into()).stack_size(8 << 20).spawn(move || {
        let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "compiler reclaim");
        while rx.recv().is_ok() {
            while !o3_prewarm::lifecycle().is_exiting() {
                if !relax_compiler::domain::loading() && reclaim_boot_compiler() { break; }
                // A reader, a foreground request or a fresh install won the
                // owner turn. Keep the request and fold in intervening exits.
                let _ = rx.recv_timeout(Duration::from_secs(1));
            }
        }
    });
    if let Err(e) = worker { eprintln!("[jit-boot] compiler reclaim worker unavailable: {e}"); }
}

/// Startup caches settled: background O3 work may start, and the run's `[jit-obs]` settled
/// barrier prints, once.
fn settle_startup() {
    if STARTUP_CACHE_SETTLED.swap(true, Ordering::AcqRel) { return; }
    o3_prewarm::lifecycle().startup_settled();
    jit::jit_obs().mark_settled();
    jit::jit_obs().emit("settled");
}

fn start_o3_prewarm_services(pal: &'static KernelPalTable, up: *mut Unit, target: &AppTarget) {
    o3_prewarm::install_runtime_context(o3_prewarm::PrewarmRuntimeContext {
        up,
        pal,
        primary_app_id: target.app_id,
        tuning: active_o3_tuning(),
        ui_busy: gpu().ui_busy(),
        foreground_ready: Some(|| STARTUP_CACHE_SETTLED.load(Ordering::Acquire)
            && STD_VERIFIED.get() == Some(&true) && APP_FIRST_FRAME.get().is_some()
            // The unit below is the first run's: nothing is worth compiling for a replaced one.
            && !supervisor::has_restarted()
            // Its front went to make room for a restart that did not come through.
            && app_gate().is_none_or(|gate| gate.state() != jit::HydrateState::Failed)),
        free_ram_bytes: Some(pal_free_ram_bytes),
        free_store_bytes: Some(|| shim::store_free_bytes().map(|(free, _)| free)),
        boot_seal: crate::wm_domains::POOL_LAUNCH.get().map(|launch| launch.seal),
        installed: Some(|seal| crate::wm_domains::POOL_LAUNCH.get()?.installed(seal)),
    });
    o3_prewarm::start_post_boot_services();
}

struct AppRecipe {
    graph: relax_compiler::unitgraph::Graph,
    /// The program's crate of each of the graph's. u32::MAX: it has none.
    crate_of: Vec<u32>,
    boot_crates: relax_compiler::domain::BootCrates,
    pre: Vec<relax_compiler::preload::PreCrate>,
    root_crate: u32,
    std_count: usize,
    pool_envs: Vec<(usize, Arc<relax_compiler::crates::CrateEnv>)>,
}

fn prepare_app_recipe(target: &AppTarget, inputs: &BootInputs, progress: Option<&BootProgressChannel>, prof: &mut BootProf)
    -> Result<AppRecipe, String> {
    use relax_compiler::cfg::CfgSet;
    use relax_compiler::crates::{apply_substitutes, set_crate_env, topo_order};
    use relax_compiler::unitgraph;

    let session = inputs.session.clone();
    stage(progress, BootStage::ResolveGraph, 0, 1, &format!("Resolving {}", target.package_name));
    let unify = relax_compiler::provided::unify_groups(None);
    // Keep sibling tools out of the boot unit. The startup image and its entry belong to this binary.
    let flags = [String::from("--bin"), target.package_name.to_owned()];
    let units = BootProf::measure(&mut prof.unit_graph_ms, ||
        unitgraph::unit_graph(&session, "/src", target.package_name, &flags, false, &unify))?;
    let mut g = BootProf::measure(&mut prof.unitgraph_load_ms, || unitgraph::load(&units, false, false))?;

    let start = Instant::now();
    let pkgs: Vec<relax_compiler::srchash::SrcPkg> = g
        .crates
        .iter()
        .zip(g.pkg.iter())
        .map(|(c, (dir, name, ver))| relax_compiler::srchash::SrcPkg {
            name: name.clone(),
            version: ver.clone(),
            dir: dir.clone(),
            features: c.features.clone(),
            deps: c.deps.iter().map(|d| d.0).collect(),
            proc_macro: c.proc_macro,
        })
        .collect();
    // The mounted trees' certificate covers a crate only while they stay current.
    let in_tree = inputs.current_tree().is_some();
    let checked = crate::provided_host::check_provided_sources_for_makepados(&pkgs, in_tree);
    let checked = if in_tree && inputs.current_tree().is_none() {
        crate::provided_host::check_provided_sources_for_makepados(&pkgs, false)
    } else { checked };
    prof.check_provided_ms += start.elapsed().as_millis() as u64;
    checked?;

    let start = Instant::now();
    let tool = if g.build_scripts.is_empty() { 0 } else { relax_compiler::std_source::script_tool() };
    // OUT_DIR contributes to crate identity. Match the root used by domain launches.
    let target_dir = relax_compiler::dirs::relax_dir().display().to_string();
    unitgraph::run_build_scripts(&session, &mut g, &target_dir, tool, None, false, None, None)?;
    relax_compiler::macro_reg::set_build_outputs(&session, &g.crates, &g.cfgs, &g.env, &vec![Vec::new(); g.crates.len()]);
    prof.build_scripts_ms += start.elapsed().as_millis() as u64;
    BootProf::measure(&mut prof.substitutes_ms, || apply_substitutes(&session, &mut g.crates, "/std", false))?;
    let start = Instant::now();
    let order = topo_order(&g.crates);

    let cfgs: Vec<_> = g.crates.iter().enumerate().map(|(ci, c)| {
        set_crate_env(&c.name, g.env[ci].clone());
        let mut cfg = CfgSet::host(&session, &c.features);
        if !cfg.set.iter().any(|x| x == "makepad_os") {
            cfg.set.push("makepad_os".to_string());
        }
        if !cfg.set.iter().any(|x| x == "relax") {
            cfg.set.push("relax".to_string());
        }
        cfg.set.extend(g.cfgs[ci].iter().map(|x| x.replace('"', "")));
        cfg
    }).collect();
    let std = relax_compiler::std_pre_crates(&session, false, false);
    let std_count = std.len();
    let (pre, index) = relax_compiler::run::boot_crate_recipe(std, &g.crates, &cfgs, &order);
    let root_crate = index.get(g.root).copied().filter(|&k| k < pre.len())
        .ok_or_else(|| format!("{}: the root crate did not load", target.manifest_path))? as u32;
    let envs = g.crate_envs(&cfgs, &relax_compiler::crates::config_env())?;
    let pool_envs = order.iter().map(|&ci| (index[ci], envs[ci].clone())).collect();
    let crate_of: Vec<_> = index.into_iter().map(|k| u32::try_from(k).unwrap_or(u32::MAX)).collect();
    let boot_crates = relax_compiler::domain::BootCrates::new(&g, &cfgs, &order, &crate_of);
    prof.recipe_ms += start.elapsed().as_millis() as u64;
    Ok(AppRecipe { graph: g, crate_of, boot_crates, pre, root_crate, std_count, pool_envs })
}

fn parse_front(target: &AppTarget, inputs: &BootInputs, recipe: &AppRecipe, progress: impl Fn(usize, &str)) -> Result<Program, String> {
    let mut seen = std::collections::HashMap::new();
    for (i, c) in recipe.pre.iter().enumerate() {
        if let Some(previous) = seen.insert(c.key(), i) {
            println!("[jit-boot] {}: duplicate preload crate key {:?} (indices {} and {})", target.package_name, c.key(), previous, i);
        }
    }
    relax_compiler::cache::parse_boot_front(&inputs.session, &recipe.pre, &recipe.pool_envs, recipe.std_count, None, false, progress)
        .map_err(|why| format!("{} does not load:\n{why}", target.package_name))
}

fn parse_and_collect_front(target: &AppTarget, inputs: &BootInputs, recipe: &AppRecipe,
    collect: fn(&mut relax_compiler::tcx::Tcx, &Program), progress: impl Fn(usize, &str),
) -> Result<(Program, relax_compiler::tcx::Tcx), String> {
    let prog = parse_front(target, inputs, recipe, &progress)?;
    let mut tcx = relax_compiler::tcx::Tcx::new();
    progress(recipe.pre.len() + 2, "Collecting types...");
    collect(&mut tcx, &prog);
    Ok((prog, tcx))
}

/// Loads the app's front from its sources. Nothing of it persists: everything compiles this boot.
fn load_app(target: &AppTarget, inputs: &BootInputs, progress: &BootProgressChannel, prof: &mut BootProf) -> Result<LoadedApp, String> {
    let recipe = prepare_app_recipe(target, inputs, Some(progress), prof)?;
    let AppRecipe { root_crate, .. } = recipe;
    let total_steps = recipe.pre.len() as u32 + 3;
    let start = Instant::now();
    progress.set_stage(BootStage::ParseFront, 0, total_steps, "");
    // Impl headers can contain const expressions: coherence waits for Unit::new below.
    let collect = relax_compiler::tcx::Tcx::collect_declarations;
    let (prog, tcx) = parse_and_collect_front(target, inputs, &recipe, collect, |step, label| {
        progress.set_stage(BootStage::ParseFront, step as u32, total_steps, label);
    })?;
    prof.restore_front_ms += start.elapsed().as_millis() as u64;
    let start = Instant::now();
    let core = prog.prelude_crate.filter(|&k| (k as usize) < prog.crates.len()).ok_or("missing core crate")?;
    let module = prog.crates[root_crate as usize].root_mod;
    let entry_def = prog.syms.get(target.entry_symbol)
        .and_then(|sym| prog.lookup_in_module(module, sym, false, &mut Vec::new()))
        .filter(|&d| prog.def(d).kind == DefKind::Fn)
        .ok_or_else(|| format!("{} defines no `{}`", target.package_name, target.entry_symbol))?;
    let mut unit = Unit::new(prog, tcx, core);
    unit.hydrate.mark_ready();
    // Impl headers can contain const expressions. As in makepad check,
    // run coherence with the evaluator installed by Unit::new.
    unit.tcx.check_coherence(&unit.prog);
    if !unit.tcx.errors.is_empty() {
        return Err(format!("{} failed type collection:\n{}", target.package_name, unit.tcx.errors.join("\n")));
    }
    let errors = relax_compiler::domain::boot_unit_errors(&mut unit);
    if !errors.is_empty() {
        return Err(format!("{} failed unit setup:\n{}", target.package_name, errors.join("\n")));
    }
    prof.unit_setup_ms += start.elapsed().as_millis() as u64;
    jit::CODE_CACHE_EMPTY.store(true, Ordering::Relaxed);
    println!("[jit-boot] {}: unsealed launch; everything compiles this boot", target.package_name);
    recipe.boot_crates.publish();
    let unit = Box::leak(unit);
    let up = unit as *mut Unit;
    // SAFETY: the unit lives as long as the code that runs from it.
    unsafe { edits::set_app_unit(up) };
    if target.supervised_edits { edits::start(inputs.pal); }
    let main_slot = owner::call(owner::Class::Program, || unit.fn_id(FnKey::Inst(entry_def, vec![])));
    println!("{}", shim::format_boot_io_prof("after-load"));
    // This launch built its front before any app code runs.
    let lifecycle = o3_prewarm::lifecycle();
    lifecycle.begin_hydration();
    lifecycle.front_attached();
    Ok(LoadedApp { up, root_crate, main_def: entry_def, main_slot })
}

/// Runs the app's entry in the unit's permanent boot domain.
fn spawn_app_main(app: LoadedApp, target: &AppTarget) -> AppMain {
    let package = target.package_name;
    spawn_app_main_thread(app.up, target, || {}, move || {
        let app = app;
        // SAFETY: the unit is leaked for the device's lifetime and the owner resolves its entry.
        let entry = owner::call(owner::Class::Program, || unsafe { (&*app.up).entry(app.main_slot) });
        println!("[jit-boot] {package} starts at {entry:#x} (crate {})", app.root_crate);
        unsafe { relax_compiler::domain::run_boot_entry(app.up, package, app.root_crate, app.main_def, entry) }
    })
}

fn spawn_app_main_slots(up: *mut Unit, target: &AppTarget, ctor_slots: Vec<u32>, main_slot: u32, lang_start_slot: Option<u32>,
    prepare: impl FnOnce() + Send + 'static) -> AppMain {
    let package = target.package_name;
    let address = up as usize;
    spawn_app_main_thread(up, target, prepare, move || unsafe {
        relax_compiler::domain::run_boot_entry_slots(address as *mut Unit, package, 0, &ctor_slots, main_slot, lang_start_slot)
    })
}

// ---------------------------------------------------------------------------------------------
// The boot
// ---------------------------------------------------------------------------------------------

/// The cold boot's progress, for the HAL's first-frame callback (a plain `fn`, lock-free).
static PROGRESS: OnceLock<Arc<BootProgressChannel>> = OnceLock::new();

static APP_FIRST_FRAME: OnceLock<Instant> = OnceLock::new();
/// The running app's front.
static APP_GATE: RwLock<Option<Arc<jit::HydrateGate>>> = RwLock::new(None);

fn app_gate() -> Option<Arc<jit::HydrateGate>> { APP_GATE.read().unwrap_or_else(|e| e.into_inner()).clone() }

fn set_app_gate(gate: Arc<jit::HydrateGate>) { *APP_GATE.write().unwrap_or_else(|e| e.into_inner()) = Some(gate); }

fn start_devhub() {
    static START: Once = Once::new();
    if app_gate().is_some() {
        START.call_once(|| crate::domain_host::start_devhub(|| app_gate().expect("set before DevHub starts")));
    }
}

// A stalled or non-graphical app must remain reachable for diagnosis.
fn check_devhub_fallback() {
    let spawn = LAUNCH.spawn.load(Ordering::Acquire);
    if spawn != 0 && clock_ns().saturating_sub(spawn) >= 10_000_000_000 {
        start_devhub();
    }
}

static FB_GATE: DirectFbGate = DirectFbGate::new();

/// `FB_GATE`'s sleeps on the kernel futex; a thread the kernel refuses (`-EINVAL`: an RT thread
/// or none) or a missing PAL yields instead.
struct PalGateWait<'a>(Option<&'a KernelPalTable>);

impl GateWait for PalGateWait<'_> {
    fn wait(&self, word: &AtomicU32, expected: u32) {
        if let Some(pal) = self.0 {
            let rc = (pal.futex_wait)(word.as_ptr(), expected, -1);
            if rc != -22 {
                return;
            }
        }
        std::thread::yield_now();
    }
    fn wake_all(&self, word: &AtomicU32) {
        if let Some(pal) = self.0 {
            (pal.futex_wake)(word.as_ptr(), u32::MAX);
        }
    }
}
static SPLASH_INITIALIZED: AtomicBool = AtomicBool::new(false);
static SPLASH: boot_splash::SplashBar = boot_splash::SplashBar::new();
/// The bar's steps as drawn, in milliseconds since the first (`[boot-prof] jit-splash`).
static SPLASH_STEPS: boot_splash::SplashTrace<128> = boot_splash::SplashTrace::new();
static SPLASH_T0: OnceLock<Instant> = OnceLock::new();
/// Fixed from bring-up until the app takes over scanout.
static LAUNCH_STATUS: OnceLock<String> = OnceLock::new();
static LAUNCH: LaunchTrace = LaunchTrace::new();

/// One boot's launch on the PAL monotonic clock, the GPU backends' clock: absolute ns, 0 until
/// reached. Its line has the steps from bring-up to first present beside the GPU's marks.
struct LaunchTrace {
    t0: AtomicU64,
    bring_up: AtomicU64,
    probe: AtomicU64,
    pool_link: AtomicU64,
    spawn: AtomicU64,
    app_main: AtomicU64,
    present: AtomicU64,
}

impl LaunchTrace {
    const fn new() -> Self {
        Self {
            t0: AtomicU64::new(0), bring_up: AtomicU64::new(0), probe: AtomicU64::new(0),
            pool_link: AtomicU64::new(0), spawn: AtomicU64::new(0),
            app_main: AtomicU64::new(0), present: AtomicU64::new(0),
        }
    }

    fn begin(&self) {
        let _ = self.t0.compare_exchange(0, clock_ns(), Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Stamps the first time `step` is reached, after `begin`.
    fn mark(&self, step: &AtomicU64) {
        if self.t0.load(Ordering::Relaxed) != 0 {
            let _ = step.compare_exchange(0, clock_ns(), Ordering::Release, Ordering::Relaxed);
        }
    }

    fn reached(step: &AtomicU64) -> bool {
        step.load(Ordering::Acquire) != 0
    }

    fn line(&self, gpu: board_gpu::GpuMarks) -> String {
        let t0 = self.t0.load(Ordering::Relaxed);
        let mut line = String::from("[boot-prof] launch-clock (ms since the profile began):");
        for (name, ns) in [
            ("bring_up", self.bring_up.load(Ordering::Relaxed)),
            ("gpu_open_begin", gpu.open_begin_ns), ("gpu_open_end", gpu.open_end_ns),
            ("probe", self.probe.load(Ordering::Relaxed)),
            ("pool_link", self.pool_link.load(Ordering::Relaxed)),
            ("spawn", self.spawn.load(Ordering::Relaxed)),
            ("app_main", self.app_main.load(Ordering::Relaxed)),
            ("app_gpu", gpu.app_gpu_ns),
            ("first_submit", gpu.first_submit_ns),
            ("first_present", self.present.load(Ordering::Relaxed)),
        ] {
            if ns != 0 {
                let _ = write!(line, " {name}={:.1}", ns.saturating_sub(t0) as f64 / 1e6);
            }
        }
        line
    }
}

/// The boot screen's frame period: the heartbeat draws a frame each.
const FRAME: Duration = Duration::from_nanos(16_666_667);
/// Install-log entries the sky takes in one frame; later ones are born in the next frames.
const SKY_BIRTHS_PER_FRAME: u32 = 2048;

/// What the bar eases toward: the furthest milestone or measured progress posted (permille).
static SPLASH_TARGET: AtomicU32 = AtomicU32::new(0);
/// The app's own startup steps (`makepad_platform::boot_progress`), `done << 32 | total`. JIT code
/// has statics of its own: its reports reach this copy through `relax_boot_progress`.
static APP_STEPS: AtomicU64 = AtomicU64::new(0);

const HEARTBEAT_IDLE: u32 = 0;
const HEARTBEAT_RUNNING: u32 = 1;
const HEARTBEAT_STOPPING: u32 = 2;
const HEARTBEAT_EXITED: u32 = 3;
/// The splash heartbeat's state, also its futex word: a stop wakes it at once.
static HEARTBEAT: AtomicU32 = AtomicU32::new(HEARTBEAT_IDLE);

/// The loader symbol behind `makepad_platform::boot_progress`: a store, from any app thread.
extern "C" fn relax_boot_progress(done: u32, total: u32) {
    APP_STEPS.store(u64::from(done) << 32 | u64::from(total), Ordering::Release);
}

fn app_steps() -> (u32, u32) {
    let steps = APP_STEPS.load(Ordering::Acquire);
    ((steps >> 32) as u32, steps as u32)
}

/// Starts the one thread that draws the boot screen until the app's first frame: 60 frames a
/// second whatever the boot thread is doing, each from atomics alone (`SPLASH_TARGET`, the
/// install log, the bar), so no boot step waits for it and it waits for none. Without it the
/// posts draw their steps themselves.
fn start_heartbeat(pal: &'static KernelPalTable) {
    if HEARTBEAT.compare_exchange(HEARTBEAT_IDLE, HEARTBEAT_RUNNING, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("splash-heartbeat".into())
        .stack_size(256 << 10)
        .spawn(move || heartbeat(pal));
    if let Err(e) = spawned {
        println!("[jit-boot] splash heartbeat unavailable, the bar moves at each step: {e}");
        HEARTBEAT.store(HEARTBEAT_EXITED, Ordering::Release);
    }
}

fn heartbeat(pal: &'static KernelPalTable) {
    if pal.version >= 10 {
        use makepad_os_core::abi::{CORE_PREF_ANY, SCHED_CLASS_UI};
        (pal.thread_set_sched)(SCHED_CLASS_UI, CORE_PREF_ANY);
    }
    let mut sky = LaunchSky::default();
    let start = Instant::now();
    let period = FRAME.as_nanos() as u64;
    let mut next = clock_ns();
    while HEARTBEAT.load(Ordering::Acquire) == HEARTBEAT_RUNNING {
        sky.draw(pal, start.elapsed(), SPLASH_TARGET.load(Ordering::Acquire) as u16);
        let now = clock_ns();
        // A late frame paces the next ones from now, never in a burst.
        next = if next + period > now { next + period } else { now + period };
        let rc = (pal.futex_wait)(HEARTBEAT.as_ptr(), HEARTBEAT_RUNNING, (next - now) as i64);
        if rc == -22 {
            std::thread::sleep(Duration::from_nanos(next - now));
        }
    }
    HEARTBEAT.store(HEARTBEAT_EXITED, Ordering::Release);
    (pal.futex_wake)(HEARTBEAT.as_ptr(), u32::MAX);
}

/// Stops the heartbeat and returns once its last frame is done, so the caller draws alone. Also
/// keeps one from starting later. Any thread, any number of times.
fn stop_heartbeat() {
    let waiter = PalGateWait(BOOT_PAL.get().copied());
    let mut state = HEARTBEAT.load(Ordering::Acquire);
    loop {
        let next = match state {
            HEARTBEAT_IDLE => HEARTBEAT_EXITED,
            HEARTBEAT_RUNNING => HEARTBEAT_STOPPING,
            _ => break,
        };
        match HEARTBEAT.compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                waiter.wake_all(&HEARTBEAT);
                break;
            }
            Err(now) => state = now,
        }
    }
    while HEARTBEAT.load(Ordering::Acquire) == HEARTBEAT_STOPPING {
        waiter.wait(&HEARTBEAT, HEARTBEAT_STOPPING);
    }
}

/// The bar moves toward `permille`: the heartbeat eases there, or without one it draws the step.
fn post_splash(pal: &KernelPalTable, permille: u16) {
    SPLASH_TARGET.fetch_max(u32::from(permille), Ordering::AcqRel);
    if HEARTBEAT.load(Ordering::Acquire) != HEARTBEAT_RUNNING {
        with_pal_fb(pal, |fb, info| advance_splash(fb, info, permille));
    }
}

fn launch_marks() -> LaunchMarks {
    LaunchMarks {
        spawned: LaunchTrace::reached(&LAUNCH.spawn),
        app_main: LaunchTrace::reached(&LAUNCH.app_main),
        gpu_open: gpu().gpu_open_done(),
        first_submit: gpu().first_submit_done(),
    }
}

fn dma_barrier() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: drain Normal-NC framebuffer stores for VOPL DMA.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    std::sync::atomic::fence(Ordering::SeqCst);
}

fn with_pal_fb(pal: &KernelPalTable, f: impl FnOnce(&mut [u32], &FramebufferInfo)) -> bool {
    let fb = &pal.fb;
    if APP_FIRST_FRAME.get().is_some()
        || fb.present == 0
        || fb.bpp != 32
        || fb.width == 0
        || fb.height == 0
        || fb.stride_pixels < fb.width
        || PixelFormat::from_u32(fb.format) == PixelFormat::Unknown
    {
        return false;
    }
    let Ok(addr) = usize::try_from(pal.fb_va) else { return false };
    let Some(pixels) = (fb.stride_pixels as usize).checked_mul(fb.height as usize) else { return false };
    let Some(bytes) = pixels.checked_mul(4) else { return false };
    if addr == 0
        || !addr.is_multiple_of(align_of::<u32>())
        || bytes > isize::MAX as usize
        || addr.checked_add(bytes).is_none()
        || (fb.size != 0 && bytes as u64 > fb.size)
    {
        return false;
    }
    let run = || {
        FB_GATE.with_exclusive_wait(
            &PalGateWait(Some(pal)),
            || {
                // SAFETY: the PAL maps these checked, aligned pixels. The gate excludes other
                // writers until handoff, and the x86 GOP lock also excludes presenter snapshots.
                let pixels = unsafe { std::slice::from_raw_parts_mut(addr as *mut u32, pixels) };
                f(pixels, fb);
            },
            dma_barrier,
        )
        .is_some()
    };
    #[cfg(target_arch = "x86_64")]
    {
        crate::nv_bridge::with_gop_pixel_writer(|| {
            #[cfg(feature = "cpu-gop")]
            if crate::nv_bridge::cpu_gop_visible() { return false; }
            run()
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        run()
    }
}

pub fn splash_init(pal: &KernelPalTable, permille: u16, status: &str) {
    splash_draw(pal, permille, status, false);
}

/// Read the same install log as the desktop JIT window. A writer may have
/// reserved the next slot without publishing its contents yet.
#[derive(Default)]
struct LaunchSky {
    motion: boot_splash::GalaxyMotion,
    positions: std::collections::HashMap<(u32, bool), (i16, i16)>,
    seen: u32,
}

impl LaunchSky {
    /// One heartbeat frame: the sky's motion, the stars of new installs, the bar eased toward
    /// `target`.
    fn draw(&mut self, pal: &KernelPalTable, elapsed: Duration, target: u16) {
        use relax_compiler::boot_stats;
        let end = boot_stats::installs().min(self.seen.saturating_add(SKY_BIRTHS_PER_FRAME));
        with_pal_fb(pal, |fb, info| {
            let installs = core::iter::from_fn(|| {
                if self.seen >= end { return None; }
                let f = boot_stats::install(self.seen)?;
                self.seen += 1;
                let birth = self.positions.len() as u32;
                let &(x, y) = &*self.positions.entry((f.slot, f.aux)).or_insert_with(|| {
                    let (a, r, _) = relax_boot::galaxy::star_at(birth);
                    let (sn, cs) = a.sin_cos();
                    ((cs * r * 1024.0) as i16, (sn * r * 1024.0) as i16)
                });
                Some(boot_splash::InstallStar { x, y, weight: f.weight, gold: f.o3 })
            });
            let ms = elapsed.as_millis() as u64;
            self.motion.advance_installs(fb, info, ms, installs);
            if let Some(status) = LAUNCH_STATUS.get() {
                let before = SPLASH.permille();
                if let Some(p) = SPLASH.animate(fb, info, target, ms).filter(|&p| p != before) {
                    record_splash(p, status, false);
                }
            }
        });
    }
}

fn record_splash(p: u16, _status: &str, _error: bool) {
    #[cfg(all(feature = "cpu-gop", target_arch = "x86_64"))]
    crate::gop_desklink::splash(p, _status, _error);
    SPLASH_STEPS.record(p, SPLASH_T0.get_or_init(Instant::now).elapsed().as_millis() as u64);
}

fn advance_splash(fb: &mut [u32], info: &FramebufferInfo, progress: u16) {
    if let Some(status) = LAUNCH_STATUS.get() {
        if let Some(p) = SPLASH.advance(fb, info, progress) {
            record_splash(p, status, false);
        }
    }
}

/// Draws the bar at `permille` (or where it stands, if further) with the caller's status.
fn splash_draw(pal: &KernelPalTable, permille: u16, status: &str, error: bool) {
    with_pal_fb(pal, |fb, info| {
        let Some(p) = SPLASH.step(permille, error) else { return };
        let first = !SPLASH_INITIALIZED.swap(true, Ordering::AcqRel);
        if first && !cfg!(target_arch = "aarch64") {
            boot_splash::draw_full(fb, info, p, status, error);
        } else {
            boot_splash::update_bar(fb, info, p, status, error);
        }
        record_splash(p, status, error);
    });
}

pub fn splash_fail(pal: &KernelPalTable, error: &str) {
    stop_heartbeat();
    splash_draw(pal, SPLASH.permille().max(100), error, true);
}

/// Right before the app's first frame replaces the boot screen: the heartbeat's last frame ends,
/// then the bar is drawn full, alone, and flushed for scanout. Once; the display callbacks of
/// Mali and AGX call it before their flip.
fn pre_present_first_frame() {
    stop_heartbeat();
    if let Some(pal) = BOOT_PAL.get() {
        with_pal_fb(pal, |fb, info| advance_splash(fb, info, milestone::READY));
    }
}

fn notify_first_frame(ns: u64) {
    let frame_at = Instant::now();
    LAUNCH.mark(&LAUNCH.present);
    shim::end_boot_io_prof();
    if cfg!(not(target_arch = "aarch64")) {
        pre_present_first_frame();
    }
    // A backend without a pre-present callback (headless, VirtIO) still ends the heartbeat
    // before the framebuffer gate closes.
    stop_heartbeat();
    let _ = APP_FIRST_FRAME.set(frame_at);
    supervisor::frame_shown(ns);
    FB_GATE.close_wait(&PalGateWait(BOOT_PAL.get().copied()));
    if let Some(pal) = BOOT_PAL.get().filter(|pal| pal.version >= 11) {
        (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_FIRST_FRAME);
    }
    if let Some(p) = PROGRESS.get() {
        p.notify_app_first_frame(ns);
    }
}

fn arm_relax_startup(up: *mut Unit, warm: bool) {
    // SAFETY: the unit is live for the process and startup precedes app-main.
    let unit = unsafe { &*up };
    let gate = unit.hydrate.clone();
    jit::set_startup_awaits_present(true);
    jit::begin_startup_phase();
    jit::enable_pipelining(&unit.session.options);
    if warm {
        jit::prelinked_start();
    }
    jit::startup_main(true);
    start_reclaim_worker(up, gate);
}

type AppMain = Result<std::thread::JoinHandle<Result<(), String>>, String>;

fn spawn_app_main_thread(up: *mut Unit, target: &AppTarget, prepare: impl FnOnce() + Send + 'static,
    entry: impl FnOnce() -> Result<(), String> + Send + 'static) -> AppMain {
    let package = target.package_name;
    let privileged = target.app_id == "makepad-wm";
    // SAFETY: the published boot unit lives for the device's lifetime.
    let hydrate = owner::call(owner::Class::Program, || unsafe { (&*up).hydrate.clone() });
    set_app_gate(hydrate.clone());
    if privileged {
        crate::domain_host::register(hydrate);
    }
    LAUNCH.mark(&LAUNCH.spawn);
    std::thread::Builder::new()
        .name("app-main".into())
        .stack_size(8 << 20)
        .spawn(move || {
            // This thread is the sequential pack reader during replay.
            if let Some(pal) = BOOT_PAL.get().filter(|p| p.version >= 10) {
                use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE, SCHED_CLASS_UI};
                // The WM draws the desktop: its thread is the UI class, an app's is below it.
                (pal.thread_set_sched)(if privileged { SCHED_CLASS_UI } else { SCHED_CLASS_INTERACTIVE }, CORE_PREF_PREFER_BIG);
            }
            // Keep the boot thread drawing progress until replay finishes.
            prepare();
            let _ = makepad_cpu_budget::set_ui_thread();
            #[cfg(all(feature = "gpu-mali", target_arch = "aarch64"))]
            crate::ui_watchdog::watch_this_thread();
            shim::set_boot_io_main();
            gpu().app_enter(BOOT_PAL.get().expect("boot PAL installed"));
            LAUNCH.mark(&LAUNCH.app_main);
            // The permanent boot domain enters directly, without a Running notification.
            let result = {
                let _services = crate::service_host::attach(0)
                    .map_err(|error| format!("Cannot attach boot services: {error:?}"))?;
                makepad_hal::with_caps(makepad_hal::Caps { privileged }, entry)
            };
            if result.is_ok() {
                println!("[jit-boot] {package} main() returned cleanly");
                std::thread::sleep(Duration::from_millis(50));
            }
            result
        })
        .map_err(|e| format!("Cannot start app thread: {e}"))
}

static STD_VERIFIED: OnceLock<bool> = OnceLock::new();
static STD_VERIFY_FN: OnceLock<fn() -> Result<String, String>> = OnceLock::new();

// A source tree key or a cold compile can require the digest before first
// present. It alone cannot release the post-frame workers or the watchdog.
fn ensure_std_digest() -> bool {
    static DIGEST_OK: OnceLock<bool> = OnceLock::new();
    *DIGEST_OK.get_or_init(|| {
        // Markers run this before the cached boot chooses its verifier.
        let verify = STD_VERIFY_FN.get().copied().unwrap_or(crate::verify_std_from_store);
        crate::step("jit_verify_std_from_store_ok", verify)
    })
}

pub fn ensure_std_verified() -> bool {
    let ok = *STD_VERIFIED.get_or_init(|| {
        (cfg!(feature = "selftest") || crate::check_std_runtime()) && ensure_std_digest()
    });
    if ok {
        if let Some(pal) = BOOT_PAL.get().filter(|pal| pal.version >= 11) {
            (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_VERIFIED);
        }
    }
    ok
}

fn verify_app_std(pal: &KernelPalTable) -> bool {
    if ensure_std_verified() { return true; }
    if pal.version >= 11 {
        (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_FAILED);
    }
    false
}

fn start_std_verification(pal: &'static KernelPalTable) -> Option<std::thread::JoinHandle<bool>> {
    if APP_FIRST_FRAME.get().is_some() && STD_VERIFIED.get().is_none() {
        match std::thread::Builder::new().name("std-verify".into()).spawn(move || {
            set_boot_background(pal);
            verify_app_std(pal)
        }) {
            Ok(worker) => return Some(worker),
            Err(e) => println!("[jit-boot] verifying std synchronously ({e})"),
        }
    }
    // Failed spawn or an app that returned without presenting.
    verify_app_std(pal);
    None
}

fn std_verification_ok(worker: Option<std::thread::JoinHandle<bool>>) -> bool {
    worker.map_or_else(|| STD_VERIFIED.get() == Some(&true), |w| w.join().unwrap_or(false))
}

/// The DSO marker also uses the cached boot when the commercial sources are present.
pub fn boot_cached_jit_app(pal: &'static KernelPalTable, target: AppTarget) -> bool {
    boot_cached_jit_app_with_verifier(pal, target, crate::verify_std_from_store)
}

/// Boots the configured app and returns when its main thread exits. A launch of someone's
/// edits (`AppTarget::supervised_edits`) does not return once the host is up: see
/// [`hold_edited_boot`].
pub fn boot_cached_jit_app_with_verifier(pal: &'static KernelPalTable, target: AppTarget, verify: fn() -> Result<String, String>) -> bool {
    let _ = STD_VERIFY_FN.set(verify);
    let _ = BOOT_PAL.set(pal);
    shim::set_boot_io_main();
    let supervised = target.supervised_edits;
    if supervised && jit_cache::source_edited(pal) {
        println!("[jit-boot] {}: launching source edits; if they fail, the host stays up for the next edit", target.app_id);
    }
    let ok = run_cached_jit_app(pal, target);
    APP_ENDED.store(true, Ordering::Release);
    DESKTOP_BESIDE.changed();
    // Edits from the launch or sent while it ran.
    let edited = supervised && jit_cache::source_edited(pal);
    // The app may have ended before it ran: a fix can still be sent.
    if supervised { edits::start(pal); }
    // Covers failed spawns and exits before the first frame on both boot paths. An app that
    // never spawned shares no front: DevHub compiles on its own.
    if app_gate().is_none() { set_app_gate(Arc::new(jit::HydrateGate::ready())); }
    start_devhub();
    o3_prewarm::lifecycle().exit();
    jit::jit_obs().emit("exit");
    // The image's own app, with its edits hidden, fails the boot as any other does.
    let edited = edited && (!shim::source_edits_hidden() || supervisor::has_restarted());
    if edited && HOST_UP.load(Ordering::Acquire) && ensure_std_verified() {
        hold_edited_boot(pal, ok);
    }
    if pal.version >= 11 {
        use makepad_os_core::abi::{BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED};
        (pal.boot_notify)(if ok { BOOT_NOTIFY_APP_EXITED } else { BOOT_NOTIFY_APP_FAILED });
    }
    ok
}

/// The host is up (GPU, board bridges, Relax): what fails after this is the app's.
static HOST_UP: AtomicBool = AtomicBool::new(false);
/// The app's main thread ended; the host outlives it.
static APP_ENDED: AtomicBool = AtomicBool::new(false);

/// The app's main thread ended, and no restart in place brought it back.
fn app_ended() -> bool {
    if supervisor::is_active() { supervisor::is_over() } else { APP_ENDED.load(Ordering::Acquire) }
}

/// The edited app ended or never started. The host stays up with DevHub, OTA and the edit
/// service, and the screen shows the failure (or the app's last frame). The device counts as
/// running, so the boot commits as stable: an edit never strikes the boot toward safe mode or
/// the stock firmware.
fn hold_edited_boot(pal: &KernelPalTable, ok: bool) -> ! {
    println!("[jit-boot] the edited app {}; the host stays up: push a fix (`dho900-img ota patch`) or clear the edits",
        if ok { "returned" } else { "failed" });
    if APP_FIRST_FRAME.get().is_none() && pal.version >= 11 {
        (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_FIRST_FRAME);
    }
    loop {
        std::thread::park();
    }
}

fn run_cached_jit_app(pal: &'static KernelPalTable, target: AppTarget) -> bool {
    let mut prof = BootProf::new();
    let t0 = prof.t0;
    if pal.version >= 10 {
        use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
        (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
    }
    let selected = match board_gpu::select(&target) {
        Ok(board) => board,
        Err(e) => { splash_fail(pal, &e); return false; }
    };
    let &(backend, _) = ACTIVE_GPU.get_or_init(|| (target.hal_backend, selected));
    if backend != target.hal_backend {
        splash_fail(pal, "cannot change the active GPU backend");
        return false;
    }
    selected.begin_profile(pal);
    LAUNCH.begin();
    // The resident takes the screen over from the kernel: one sky, the launch's label, then
    // every frame from the heartbeat until the app's first.
    selected.first_light(pal);
    let status = LAUNCH_STATUS.get_or_init(|| boot_splash::launch_status(target.display_name));
    splash_init(pal, milestone::RUNTIME, status);
    start_heartbeat(pal);
    if let Err(e) = BootProf::measure(&mut prof.bring_up_ms, || bring_up(pal, &target)) {
        println!("[FAIL] jit-boot: {} bring-up: {e}", target.app_id);
        splash_fail(pal, &e);
        return false;
    }
    LAUNCH.mark(&LAUNCH.bring_up);
    HOST_UP.store(true, Ordering::Release);
    set_homes();
    let autostart = makepad_os_relax_host::desktop::autostart(target.autostart);
    if !autostart.is_empty() {
        std::env::set_var("MAKEPAD_WM_AUTOSTART", autostart);
    }
    BootProf::measure(&mut prof.prepare_relax_ms, || {
        let tuning = prepare_relax(pal);
        if BOARD_UI_BUSY.set(gpu().ui_busy()).is_ok() { gpu().configure_jit(tuning); }
    });
    if pal.version >= 10 {
        // The Relax owner runs on a BIG core for good: every later launch, and every first call in
        // a running app, waits for it. It is below the UI class, so the desktop preempts it.
        owner::call(owner::Class::Program, || {
            use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
            (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
        });
    }
    crate::ui_watchdog::start_upkeep(pal);
    let start = Instant::now();
    crate::provided_host::register_provided_host_crates();
    let o3 = false;
    let host_abi = crate::provided_host::build_host_abi_descriptor(pal, target.host_c_abi_exports);
    prof.host_abi_ms = start.elapsed().as_millis() as u64;
    let opts = codegen_opts_hash(o3);
    let session = boot_session();
    supervisor::plan_boot(pal, &target);
    let probe = || {
        let versions = jit_cache::source_versions(pal);
        let expected = jit_cache::build_expected_manifest(target.app_id, &host_abi, opts);
        let key = versions.and_then(|v| jit_cache::boot_tree_key(pal, &expected, v, &session.options.cfgs, target.package_name, ensure_std_digest));
        (expected, key)
    };
    let (expected, tree_key) = BootProf::measure(&mut prof.probe_ms, &probe);
    LAUNCH.mark(&LAUNCH.probe);
    name_build(tree_key.as_ref());
    let inputs = BootInputs {
        session: session.clone(),
        tree_key: std::sync::Mutex::new(tree_key),
        pal,
    };
    jit::jit_obs().set_identity(jit::ObsIdentity {
        run_id: clock_ns(), app: target.app_id.into(), target: relax_compiler::codegen_id::target_tag().to_string(),
        source_gen: jit_cache::source_versions(pal).map_or(0, |v| v.0), pool_gen: 0,
        fixture_id: std::env::var("MAKEPAD_JIT_OBS_FIXTURE").unwrap_or_default(),
    });
    // A verified pool launch links its sealed generation. When the store has none for this build the
    // image's app compiles ahead into the pool and links from there. Any other refusal boots cold.
    let lifecycle = o3_prewarm::lifecycle();
    if lifecycle.begin_pool_boot() {
        post_splash(pal, milestone::LOAD);
        let hold = lifecycle.hold();
        let mut linked = BootProf::measure(&mut prof.pool_link_ms, || pool_boot::link_from_pool(&inputs, &target, &expected));
        if let Err(miss) = &linked {
            if pool_boot::build_app(&inputs, &target, &expected, miss, &mut prof) {
                linked = BootProf::measure(&mut prof.pool_link_ms, || pool_boot::link_from_pool(&inputs, &target, &expected));
            }
        }
        drop(hold);
        match linked {
            Ok(outcome) => {
                LAUNCH.mark(&LAUNCH.pool_link);
                return pool_boot::run_pool_launch(pal, outcome, &target, inputs, &expected, prof);
            }
            Err(miss) => {
                pool_boot::refused(&target, &miss);
                lifecycle.pool_boot_refused();
            }
        }
    }
    if supervisor::launch_with_edits() {
        let (_, tree) = probe();
        name_build(tree.as_ref());
        *inputs.tree_key.lock().unwrap_or_else(|e| e.into_inner()) = tree;
    }

    println!("[jit-boot] {}: cold boot {} ms after the probe began", target.app_id, t0.elapsed().as_millis());
    cold_boot(pal, &target, inputs, prof)
}

/// Tells the apps which build they run, for what they keep in `/home` for that build alone: the
/// image's commit and the sources the launch compiles, edits included. Nothing where either is
/// unknown.
fn name_build(tree: Option<&jit_cache::BootTree>) {
    use std::fmt::Write;
    let mut id = String::from(env!("MAKEPAD_OS_GIT_REV"));
    match tree.filter(|_| !id.is_empty()) {
        Some(tree) => {
            id.push('-');
            for byte in tree.key { let _ = write!(id, "{byte:02x}"); }
            std::env::set_var("MAKEPAD_BUILD_ID", id);
        }
        None => std::env::remove_var("MAKEPAD_BUILD_ID"),
    }
}

fn set_boot_background(pal: &KernelPalTable) {
    use makepad_os_core::abi::{CORE_PREF_LITTLE_ONLY, SCHED_CLASS_BACKGROUND};
    let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
    if pal.version >= 10 {
        (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
    }
}

/// The scheduler class of JIT launch and compile work someone waits for: above everything but
/// the splash while the boot screen is up, and level with ordinary threads once an app's first
/// frame is on the display, so a launch never competes with the running UI.
fn launch_sched_class(first_frame_shown: bool) -> u32 {
    use makepad_os_core::abi::{SCHED_CLASS_INTERACTIVE, SCHED_CLASS_NORMAL};
    if first_frame_shown { SCHED_CLASS_NORMAL } else { SCHED_CLASS_INTERACTIVE }
}

/// Puts the calling thread in [`launch_sched_class`] on the big cores.
fn set_launch_sched(pal: &KernelPalTable) {
    if pal.version >= 10 {
        (pal.thread_set_sched)(launch_sched_class(APP_FIRST_FRAME.get().is_some()), makepad_os_core::abi::CORE_PREF_PREFER_BIG);
    }
}

fn set_hydration_interactive(pal: &KernelPalTable) {
    let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::INTERACTIVE);
    set_launch_sched(pal);
}

/// Attaches the pool launch's front: its CodeDB demand front when the generation has one, or a
/// front rebuilt from the sources in RAM.
fn restore_front_for_hydration(
    up: *mut Unit, hydrate: &Arc<jit::HydrateGate>, inputs: &BootInputs, target: &AppTarget,
    tree: jit_cache::BootTree, total_slots: usize, fence: &pool_boot::LaunchFence,
) -> Result<(), String> {
    let start = Instant::now();
    let boosted = AtomicBool::new(false);
    let progress = |permille, label: &str| {
        if hydrate.is_urgent() && !boosted.swap(true, Ordering::Relaxed) {
            set_hydration_interactive(inputs.pal);
        }
        hydrate.set_progress(permille, label);
    };
    let check_tree = || {
        if fence.is_withdrawn() { return Err("a restart of the app took its place".to_string()); }
        if inputs.current_tree().is_some_and(|t| t.key == tree.key && t.versions == tree.versions) { Ok(()) }
        else { Err("source tree changed during front hydration".to_string()) }
    };
    progress(100, "JIT 10%");
    check_tree()?;
    let Some(bridge) = hydrate.pool_bridge() else { return Err("front hydration needs a PoolV2 launch".into()) };
    match pool_boot::restore_codedb(up, hydrate, inputs, target, fence) {
        Ok(true) => {
            println!("[jit-boot] {}: CodeDB demand attached in {} ms", target.app_id, start.elapsed().as_millis());
            return Ok(());
        }
        Ok(false) => {}
        // An unusable stored CodeDB of unchanged sources: their front replaces it, unless the
        // hydration already began staging or failed (nothing can stage after that).
        Err(err) => {
            check_tree()?;
            if bridge.staged() || hydrate.failure_message().is_some() { return Err(err); }
            println!("[WARN] jit-boot: {}: CodeDB demand restore failed ({err}); rebuilding front from sources", target.app_id);
        }
    }
    // The rebuild replaces the resident macro registry, which leases and child builds also use.
    let graph = relax_compiler::domain::exclusive_graph();
    check_tree()?;
    let recipe = prepare_app_recipe(target, inputs, None, &mut BootProf::new())?;
    let recipe_done = Instant::now();
    progress(250, "JIT 25%");
    check_tree()?;
    println!("[jit-boot] {}: building the whole front from sources", target.app_id);
    let collect = relax_compiler::tcx::Tcx::collect;
    let (mut prog, tcx) = parse_and_collect_front(target, inputs, &recipe, collect, |step, label| {
        progress(250 + (600 * step / (recipe.pre.len() + 2)) as u16, label);
    })?;
    drop(graph);
    check_tree()?;
    if !tcx.errors.is_empty() { return Err(format!("front collection failed: {}", tcx.errors.join("\n"))); }
    let front_done = Instant::now();
    progress(850, "JIT 85%");
    let core = prog.prelude_crate.filter(|&k| (k as usize) < prog.crates.len()).ok_or("missing core crate")?;
    let provided = Unit::prepare_provided(&mut prog, core);
    let anchors = relax_compiler::dirs::Anchors::current(&relax_compiler::std_dir());
    let ids = relax_compiler::cache::pool_runtime::front_ids_for_program(hydrate, &prog, anchors)?;
    let stage = Unit::stage_pool_front(hydrate, prog, tcx, core, provided, ids)?;
    // (it records nothing: no publisher would take what this run compiles)
    let cache = Cache::open_pool_only(&stage)?;
    progress(900, "JIT 90%");
    check_tree()?;
    // SAFETY: this is the only hydrator. The running PoolV2 unit stays pinned for the
    // process lifetime; `attach_pool_front_with_cache` installs `cache` and publishes
    // `recipe.boot_crates` atomically inside `gate.finish` before waking compilers.
    unsafe {
        Unit::attach_pool_front_with_cache(up, stage, Some(cache), |_| {
            recipe.boot_crates.publish();
        })?;
    }
    let done = Instant::now();
    println!("[jit-boot] {}: background hydration complete in {} ms ({total_slots} slots bound; recipe={}ms, front={}ms, attach={}ms)",
        target.app_id, (done - start).as_millis(), (recipe_done - start).as_millis(), (front_done - recipe_done).as_millis(),
        (done - front_done).as_millis());
    Ok(())
}

/// The app thread streams the startup pack before entering main.
fn run_warm_main(
    pal: &'static KernelPalTable, up: *mut Unit, target: &AppTarget, mut prof: BootProf,
    launch: impl FnOnce() -> AppMain, on_frame: impl FnOnce(),
) -> bool {
    let progress = PROGRESS.get_or_init(|| Arc::new(BootProgressChannel::new()));
    let mut text = [0; STATUS_TEXT_CAP];
    let base = progress.snapshot(&mut text).fns_installed;
    gpu().first_frame(notify_first_frame);
    post_splash(pal, milestone::PRELINK);
    arm_relax_startup(up, true);
    let launched = Instant::now();
    prof.spawn_at = Some(launched);
    let ran = launch().and_then(|main| {
        let mut hydrate = 0;
        // The heartbeat draws; this thread measures, a frame at a time.
        while APP_FIRST_FRAME.get().is_none() && !main.is_finished() {
            check_devhub_fallback();
            std::thread::sleep(FRAME);
            let marks = launch_marks();
            let startup = if marks.app_main { None } else {
                app_gate().and_then(|gate| jit::pool_demand::startup_progress(&gate))
            };
            if let Some(h) = relax_compiler::postframe::hydrate_status() {
                if h.state == jit::HydrateState::Hydrating { hydrate = hydrate.max(h.permille); }
            } else if hydrate != 0 {
                hydrate = 1000;
            }
            let installed = relax_compiler::boot_stats::installs().saturating_sub(base);
            post_splash(pal, marks.progress(startup, installed, hydrate, app_steps()));
        }
        if APP_FIRST_FRAME.get().is_some() {
            finish_first_frame(target, prof, progress, base);
            start_devhub();
            let wait = app_gate().and_then(|gate| jit::pool_demand::background_prelink_wait(&gate, gpu().ui_busy()));
            on_frame();
            // Neither waits for the prelink, which can take minutes: a reboot before then would
            // lose the new shaders, and the prelink parks while the desktop links.
            gpu().start_shader_writer();
            start_desktop_beside(target);
            // on_frame handed off the remaining pack reads. Std verification reads the store
            // too: wait here on the boot worker, leaving the UI and the compiler owner free.
            if let Some(wait) = wait { wait(); }
        } else {
            drop(on_frame);
        }
        let verifier = start_std_verification(pal);
        let result = main.join().unwrap_or_else(|_| Err("App thread panicked".into()));
        if !std_verification_ok(verifier) {
            return Err("Standard library verification failed".into());
        }
        result
    });
    match ran {
        Ok(()) => true,
        Err(e) => {
            splash_fail(pal, &e);
            println!("[FAIL] jit-boot: {e}");
            false
        }
    }
}

/// Releases startup compilation outside the display callback and logs the launch's profile.
fn finish_first_frame(target: &AppTarget, mut prof: BootProf, progress: &BootProgressChannel, base: u32) {
    let frame = *APP_FIRST_FRAME.get().expect("frame signalled");
    let elapsed = frame.duration_since(prof.t0);
    jit::relax_first_present();
    jit::jit_obs().record_timing_ms(jit::ObsTiming::FirstPresent, elapsed.as_secs_f64() * 1e3);
    jit::jit_obs().record_timing_ms(jit::ObsTiming::Probe, prof.probe_ms as f64);
    jit::jit_obs().mark_first_present();
    jit::jit_obs().emit("first present");
    if let Some(pal) = BOOT_PAL.get().filter(|p| p.version >= 10) {
        use makepad_os_core::abi::{CORE_PREF_ANY, SCHED_CLASS_NORMAL};
        // The boot is over: its coordinator, this thread, leaves the BIG cores to the UI.
        (pal.thread_set_sched)(SCHED_CLASS_NORMAL, CORE_PREF_ANY);
    }
    let elapsed = elapsed.as_millis() as u64;
    prof.spawn_to_first_frame_ms = frame.duration_since(prof.spawn_at.expect("app spawned")).as_millis() as u64;
    println!("[boot-prof] jit-phases: bring_up={}ms prepare_relax={}ms host_abi={}ms probe={}ms pool_link={}ms unit_graph={}ms ug_load={}ms check_provided={}ms build_scripts={}ms substitutes={}ms recipe={}ms restore_front={}ms unit_setup={}ms cache_open={}ms run_warm={}ms total={elapsed}ms",
        prof.bring_up_ms, prof.prepare_relax_ms, prof.host_abi_ms, prof.probe_ms, prof.pool_link_ms, prof.unit_graph_ms, prof.unitgraph_load_ms,
        prof.check_provided_ms, prof.build_scripts_ms, prof.substitutes_ms, prof.recipe_ms, prof.restore_front_ms,
        prof.unit_setup_ms, prof.cache_open_ms, prof.spawn_to_first_frame_ms);
    let snap = relax_compiler::postframe::live_snapshot();
    let compiled = jit::COMPILED_FNS.load(Ordering::Relaxed) as u64;
    println!("[boot-prof] jit-warm: ui_wait_ns={} owner_wait_ns={} installed={} compiled={} demand_compiles={} o3_done={} o3_queued={} o3_active={} {}",
        snap.ui_wait_ns, snap.owner_wait_ns, snap.installed_fns, compiled, snap.demand_compiles,
        snap.o3_done, snap.o3_queued, snap.o3_active, jit::boot_compile_prof_summary());
    println!("{}", shim::format_boot_io_prof("first-frame"));
    println!("{}", LAUNCH.line(gpu().marks()));
    gpu().report_profile();
    #[cfg(all(feature = "gpu-mali", target_arch = "aarch64"))]
    if target.hal_backend == backend_id::MALI {
        makepad_os_relax_host::shader_cache();
    }
    println!("[boot-prof] jit-splash: {SPLASH_STEPS}");
    let installed = progress.snapshot(&mut [0; STATUS_TEXT_CAP]).fns_installed.saturating_sub(base);
    println!("[jit-boot] {} first frame {elapsed} ms after the probe began ({installed} fns installed)", target.app_id);
}

/// The wait of `start_desktop_beside`.
static DESKTOP_BESIDE: desktop_beside::Wake = desktop_beside::Wake::new();

/// The desktop beside the boot app: once a board wants one (Desk Link on, or a monitor on HDMI
/// that is to show it) and the app's first frame has settled, the WM of an image that carries it
/// starts in a root domain of its own. A monitor plugged in or given to the desktop later starts
/// it then. The app runs on whatever happens to the WM.
fn start_desktop_beside(target: &AppTarget) {
    let Some(probe) = gpu().desktop_beside() else { return };
    let Some(wm) = makepad_os_core::jit_prewarm::find_prewarm_app("wm") else { return };
    // The boot WM is the desktop itself.
    if target.app_id == wm.app_id { return; }
    let (Some(&first), Some(hydrate)) = (APP_FIRST_FRAME.get(), app_gate()) else { return };
    let app_id = target.app_id;
    let spawned = std::thread::Builder::new().name("desktop-beside".into()).spawn(move || {
        let why = DESKTOP_BESIDE.wait(first + desktop_beside::SETTLE, desktop_beside::LOOK, || {
            if app_ended() { Some(None) } else { probe().map(Some) }
        });
        let Some(why) = why else { return };
        if !Path::new(wm.manifest_path).is_file() {
            println!("[jit-boot] {why}, but this image carries no WM ({} is absent): {app_id} runs alone", wm.manifest_path);
            return;
        }
        crate::domain_host::register(hydrate);
        match crate::wm_domains::start_desktop(wm) {
            Ok(domain) => println!("[jit-boot] {why}: the desktop starts beside {app_id} as domain {domain}"),
            Err(e) => println!("[jit-boot] {why}, but the desktop did not start ({e}): {app_id} runs alone"),
        }
    });
    if let Err(e) = spawned {
        println!("[jit-boot] no desktop beside {app_id}: {e}");
    }
}

fn wait_for_cache_idle() {
    let start = Instant::now();
    std::thread::sleep(Duration::from_millis(2_500));
    while !relax_compiler::domain::loading() && relax_compiler::postframe::ui_idle_ns() < 1_000_000_000
        && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Keep crate and compiler details in diagnostics. The panel only needs the measured progress.
fn cold_progress(snap: &BootProgressSnapshot, compiled: u32) -> u16 {
    let band = |from, to| boot_splash::band_permille(from, to, u64::from(snap.done), u64::from(snap.total));
    match snap.stage {
        BootStage::ProbeCache | BootStage::MountSource => milestone::RESOLVE,
        BootStage::ResolveGraph => band(milestone::RESOLVE, milestone::LOAD),
        BootStage::ParseFront => band(milestone::LOAD, milestone::PRELINK),
        BootStage::PrelinkCode => band(milestone::PRELINK, milestone::LAUNCH),
        BootStage::CompileCrates | BootStage::LaunchApp => launch_marks().progress(None, compiled, 0, app_steps()).max(milestone::PRELINK),
        BootStage::AppFirstFrame => milestone::READY,
        BootStage::Failed => SPLASH.permille(),
    }
}

fn cold_boot(
    pal: &'static KernelPalTable,
    target: &AppTarget,
    inputs: BootInputs,
    mut prof: BootProf,
) -> bool {
    if !ensure_std_digest() {
        splash_fail(pal, "Standard library digest check failed");
        return false;
    }
    jit::jit_obs().set_boot_path(jit::BootPath::ColdCompile);
    let t0 = prof.t0;
    let progress = PROGRESS.get_or_init(|| Arc::new(BootProgressChannel::new())).clone();
    progress.set_stage(BootStage::ProbeCache, 0, 1, "");
    let mut text = [0; STATUS_TEXT_CAP];
    let base_fns = progress.snapshot(&mut text).fns_installed;
    gpu().first_frame(notify_first_frame);
    let (app_tx, app_rx) = std::sync::mpsc::channel();
    let app_exited = Arc::new(AtomicBool::new(false));
    let exited = app_exited.clone();
    let app_target = target.clone();
    let sup_progress = progress.clone();
    let supervisor =
        std::thread::Builder::new().name("compile-supervisor".into()).stack_size(8 << 20).spawn(move || {
            let result = (|| {
                let app = load_app(&app_target, &inputs, &sup_progress, &mut prof)?;
                sup_progress.set_stage(BootStage::CompileCrates, 0, 1, "");
                arm_relax_startup(app.up, false);
                prof.spawn_at = Some(Instant::now());
                let main = spawn_app_main(app.clone(), &app_target)?;
                let _ = app_tx.send(Ok((app, prof)));
                main.join().unwrap_or_else(|_| Err("App thread panicked".into()))
            })();
            if let Err(e) = &result {
                println!("[FAIL] jit-boot: {}: {e}", app_target.app_id);
                sup_progress.set_failed(e);
                let _ = app_tx.send(Err(e.clone()));
            } else {
                exited.store(true, Ordering::Release);
            }
            result
        });
    let supervisor = match supervisor {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("Cannot start compile supervisor: {e}");
            println!("[FAIL] jit-boot: {msg}");
            splash_fail(pal, &msg);
            return false;
        }
    };

    let mut loaded_app = None;
    let (mut last_compiled, mut idle_ticks) = (0, 0u32);
    // The stall diagnostics come after this many frames of no new install: 10 s and 30 s.
    let stalled = |secs: u32| secs * (1_000_000_000 / FRAME.as_nanos() as u32);
    let (mut last_log_at, mut last_stage, mut last_log_fns) = (Instant::now(), None, 0);
    loop {
        if loaded_app.is_none() {
            match app_rx.try_recv() {
                Ok(Ok(app)) => loaded_app = Some(app),
                Ok(Err(e)) => {
                    splash_fail(pal, &e);
                    return false;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let msg = "Compile supervisor ended unexpectedly";
                    println!("[FAIL] jit-boot: {msg}");
                    splash_fail(pal, msg);
                    return false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if APP_FIRST_FRAME.get().is_some() {
            break;
        }
        check_devhub_fallback();
        if app_exited.load(Ordering::Acquire) {
            if APP_FIRST_FRAME.get().is_some() {
                break;
            }
            println!("[jit-boot] {} exited before its first frame", target.app_id);
            return verify_app_std(pal);
        }
        let snap = progress.snapshot(&mut text);
        let compiled = snap.fns_installed.saturating_sub(base_fns);
        idle_ticks = if snap.stage == BootStage::CompileCrates && compiled > 0 && compiled == last_compiled {
            idle_ticks.saturating_add(1)
        } else {
            0
        };
        if idle_ticks == stalled(10) || idle_ticks == stalled(30) {
            println!(
                "[jit-boot] stall-diag ({compiled} fns, {:.1}s): owner_serving_ms={} queued={} installed={} request={}",
                t0.elapsed().as_secs_f64(),
                owner::serving_ns() / 1_000_000,
                owner::queued_note(),
                relax_compiler::postframe::live_snapshot().installed_fns,
                owner::serving_detail(),
            );
        }
        last_compiled = compiled;
        let raw = std::str::from_utf8(&text[..snap.text_len]).unwrap_or("");
        if snap.stage == BootStage::Failed {
            splash_fail(pal, if raw.is_empty() { "Boot failed" } else { raw });
            return false;
        }
        if supervisor.is_finished() && !app_exited.load(Ordering::Acquire) {
            // A panic after publishing LoadedApp must also release the foreground loop.
            let error = match supervisor.join() {
                Ok(Err(e)) => e,
                Err(_) => {
                    println!("[FAIL] jit-boot: Compile supervisor panicked");
                    "Compile supervisor panicked".into()
                }
                Ok(Ok(())) => return true,
            };
            splash_fail(pal, &error);
            return false;
        }
        let p = cold_progress(&snap, compiled);
        let dt = last_log_at.elapsed();
        if last_stage != Some(snap.stage) || dt >= Duration::from_secs(2) {
            let rate = u64::from(compiled.saturating_sub(last_log_fns)) * 1000 / dt.as_millis().max(1) as u64;
            println!(
                "[jit-boot] {}: {:?} {}.{}% ({} fns, +{}/s, {:.1}s) - {}",
                target.package_name,
                snap.stage,
                p / 10,
                p % 10,
                compiled,
                rate,
                t0.elapsed().as_secs_f64(),
                raw
            );
            last_stage = Some(snap.stage);
            last_log_fns = compiled;
            last_log_at = Instant::now();
        }
        post_splash(pal, p);
        std::thread::sleep(FRAME);
    }
    let (app, prof) = match loaded_app {
        Some(app) => app,
        None => match app_rx.recv() {
            Ok(Ok(app)) => app,
            Ok(Err(_)) => return false,
            Err(_) => {
                println!("[FAIL] jit-boot: Compile supervisor ended unexpectedly");
                return false;
            }
        },
    };

    finish_first_frame(target, prof, &progress, base_fns);
    gpu().start_shader_writer();
    let verifier = start_std_verification(pal);
    start_devhub();
    start_desktop_beside(target);

    // what waits for the launch, behind the running app
    let app_id = target.app_id;
    let settle_target = target.clone();
    let up = app.up;
    if let Err(e) = std::thread::Builder::new().name("boot-settle".into()).stack_size(8 << 20).spawn(move || {
        let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "boot settle");
        set_boot_background(pal);
        let app = app;
        let verified = *STD_VERIFIED.wait();
        wait_for_cache_idle();
        if !reclaim_boot_compiler() { request_reclaim(); }
        if !verified { return; }
        settle_startup();
        start_o3_prewarm_services(pal, app.up, &settle_target);
    }) {
        println!("[jit-boot] {app_id}: boot settle worker unavailable: {e}");
        if !reclaim_boot_compiler() { request_reclaim(); }
        settle_startup();
        start_o3_prewarm_services(pal, up, target);
    }

    let ok = match supervisor.join() {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            println!("[FAIL] jit-boot: the compile supervisor panicked");
            false
        }
    };
    std_verification_ok(verifier) && ok
}
