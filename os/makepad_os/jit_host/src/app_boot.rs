//! The unified cached-JIT app boot: `makepad-dso` on the Rigol DHO924S (Mali-T860) and
//! `makepad-app-wm` on the x86_64 workstation (NVIDIA), both compiled on the device from `/src`
//! (the `MKPGIT01` pack, the commercial `MKPGIT02` pack at `/src/apps/commercial`, `/overlay/src`
//! over both) and cached in `/cache/relax`.
//!
//! 1. Bring-up: the platform's HAL backend on `Hal::global()`, its draw dialect behind a
//!    persistent shader cache, its host bridges; the provided crates (`provided_host`).
//! 2. O(1) probe of `/cache/jit_boot_manifest.bin` against this image, the git packs, the overlay
//!    and the host ABI (`jit_cache::probe_boot_cache`).
//! 3. Restore and prelink a warm startup image, or load the cold front end on a supervisor
//!    thread. The app lazily compiles the functions it calls on the way to its first frame.
//! 4. Update the boot framebuffer while the app starts. Its first window frame closes CPU
//!    access. After a cold launch, record the observed startup image behind the running app.

use makepad_hal::{backend_id, dialect};
use makepad_os_core::abi::{FramebufferInfo, KernelPalTable, PixelFormat};
use makepad_os_core::boot_splash::{self, DirectFbGate, GateWait};
use makepad_os_core::jit_manifest::{auto_cache_budget_bytes, CacheProbeOutcome, JitBootManifest, JIT_FLAG_HAS_O3_AHEAD};
use makepad_os_jit_host::jit_cache;
use makepad_os_std_shim as shim;
use relax_boot::baremetal::{BootProgressChannel, BootProgressSnapshot, BootStage, STATUS_TEXT_CAP};
use relax_compiler::cache::{Cache, FrontImages, Mode};
use relax_compiler::jit::{self, FnKey, Unit};
use relax_compiler::owner;
use relax_compiler::program::{DefId, DefKind, Program};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Once, OnceLock};
use std::time::{Duration, Instant};

/// What one device boots, and how.
#[derive(Clone, Debug)]
pub struct AppTarget {
    /// The boot manifest's app identity: "makepad-dso" | "makepad-wm".
    pub app_id: &'static str,
    /// The boot screen's title.
    pub display_name: &'static str,
    /// The Cargo package compiled: "makepad-dso" | "makepad-app-wm".
    pub package_name: &'static str,
    /// The package's manifest on the device.
    pub manifest_path: &'static str,
    /// The function the app starts at in its root crate.
    pub entry_symbol: &'static str,
    pub hal_backend: u32,
    pub shader_dialect: u32,
    pub shader_cache_path: &'static str,
    /// Initial calibration for the functions installed before this app's first window frame.
    pub expected_cold_fns: u32,
}

impl AppTarget {
    /// The Rigol DHO924S: `makepad-dso` from the commercial pack, on the Mali-T860.
    pub fn rigol_dso() -> Self {
        AppTarget {
            app_id: "makepad-dso",
            display_name: "Makepad DSO",
            package_name: "makepad-dso",
            manifest_path: "/src/apps/commercial/dso/Cargo.toml",
            entry_symbol: "main",
            hal_backend: backend_id::MALI,
            shader_dialect: dialect::MIDGARD,
            shader_cache_path: makepad_os_mali_midgard::shader_cache::SHADER_CACHE_PATH,
            expected_cold_fns: 22_000,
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
            shader_cache_path: "/cache/nv_sass_shaders.bin",
            expected_cold_fns: 8_000,
        }
    }

    /// The target this store's sources boot, if any: the DSO on ARM64 when the commercial pack
    /// holds it, the WM on x86_64 when the base pack does.
    pub fn for_store() -> Option<AppTarget> {
        if cfg!(target_arch = "aarch64") && Path::new(AppTarget::rigol_dso().manifest_path).is_file() {
            return Some(AppTarget::rigol_dso());
        }
        if cfg!(target_arch = "x86_64") && Path::new(AppTarget::x86_wm().manifest_path).is_file() {
            return Some(AppTarget::x86_wm());
        }
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Bring-up
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
static SASS_CACHE: OnceLock<Arc<makepad_os_nv_sass::NvSassShaderCache>> = OnceLock::new();

/// The SASS compiler behind the persistent `/cache/nv_sass_shaders.bin`.
#[cfg(target_arch = "x86_64")]
fn compile_sass_cached(
    output: &makepad_shader::shader_output::ShaderOutput,
    ir: &mut makepad_shader::shader_ir::IrModule,
    types: &dyn makepad_shader::shader_types::ShaderTypes,
) -> Result<Vec<u8>, String> {
    use makepad_os_nv::gfx_bin::NvDrawBinary;
    SASS_CACHE.get().expect("registered SASS compiler").compile_or_lookup(output, ir, types, NvDrawBinary::compile_dialect, |bytes| NvDrawBinary::decode(bytes).is_ok())
}

/// The platform's HAL backend on `Hal::global()`, its dialect and shader cache, its bridges.
fn bring_up(pal: &'static KernelPalTable, target: &AppTarget) -> Result<(), String> {
    #[cfg(target_arch = "aarch64")]
    {
        if target.hal_backend != backend_id::MALI || target.shader_dialect != dialect::MIDGARD {
            return Err(format!("{} needs backend {} / dialect {}, and this ARM64 image drives the Mali-T860", target.app_id, target.hal_backend, target.shader_dialect));
        }
        // the library's Midgard cache (init_mali_and_dho900) has its one file
        if target.shader_cache_path != makepad_os_mali_midgard::shader_cache::SHADER_CACHE_PATH {
            return Err(format!("the Midgard shader cache is {}, not {}", makepad_os_mali_midgard::shader_cache::SHADER_CACHE_PATH, target.shader_cache_path));
        }
        makepad_os_jit_host::init_mali_and_dho900(pal);
        Ok(())
    }
    #[cfg(target_arch = "x86_64")]
    {
        if target.hal_backend != backend_id::NVCHANNEL || target.shader_dialect != dialect::SASS {
            return Err(format!("{} needs backend {} / dialect {}, and this x86_64 image drives the NVIDIA GPU", target.app_id, target.hal_backend, target.shader_dialect));
        }
        crate::nv_bridge::s6c_boot(pal)?;
        crate::hal_nv::Direct3dChannel::register_global();
        SASS_CACHE.get_or_init(|| {
            // the key carries the binary format's version: another SASS encoder never reads them
            Arc::new(makepad_os_nv_sass::NvSassShaderCache::open(target.shader_cache_path, u32::from(makepad_os_nv::gfx_bin::MKPGFX_VERSION), 0))
        });
        makepad_platform::makepad_script::shader_compile::register_global_draw_dialect(dialect::SASS, compile_sass_cached);
        crate::net_bridge::init(pal)?;
        std::env::set_var("MAKEPAD_HAL_BACKEND", "nvchannel");
        std::env::set_var("HOME", "/tmp");
        Ok(())
    }
}

/// The C-ABI exports JIT code links by name on this platform.
fn host_c_abi_exports() -> &'static [(&'static str, &'static str)] {
    if cfg!(target_arch = "aarch64") {
        makepad_os_core::jit_manifest::DHO900_HOST_C_ABI_EXPORTS
    } else {
        makepad_os_core::jit_manifest::X86_WM_HOST_C_ABI_EXPORTS
    }
}

fn on_app_first_frame(cb: fn(u64)) {
    #[cfg(target_arch = "aarch64")]
    makepad_os_jit_host::hal_mali::on_app_first_frame_callback(cb);
    #[cfg(target_arch = "x86_64")]
    crate::hal_nv::on_app_first_frame_callback(cb);
}

/// Writes the platform's shader cache behind the app when it holds entries the file lacks.
fn flush_shader_cache() {
    #[cfg(target_arch = "aarch64")]
    if let Some(writer) = makepad_os_jit_host::flush_midgard_shader_cache() {
        let _ = writer.join();
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(cache) = SASS_CACHE.get() {
        if let Err(e) = cache.flush_if_dirty() {
            println!("[jit-boot] the SASS shader cache was not written: {e}");
        }
    }
}

static BOOT_PAL: OnceLock<&'static KernelPalTable> = OnceLock::new();

fn pal_free_ram_bytes() -> u64 {
    BOOT_PAL.get().map_or(u64::MAX, |pal| (pal.free_frames)().saturating_mul(pal.page_size))
}

static RELAX_PREPARED: Once = Once::new();

#[cfg(target_arch = "aarch64")]
fn probe_relax_jit_hud() -> makepad_os_core::jit_hud::JitHudInput {
    use makepad_os_core::jit_hud::JitHudInput;
    use relax_compiler::postframe;

    let snap = postframe::live_snapshot();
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
        o2_done: u64::from(snap.o2_done),
        o2_pending: u64::from(snap.o2_queued) + u64::from(snap.o2_active),
        o3_done: u64::from(snap.o3_done),
        o3_pending: u64::from(snap.o3_queued) + u64::from(snap.o3_active),
        o3b_done: u64::from(snap.o3b_done),
        o3b_eligible: u64::from(snap.o3b_eligible),
        o3b_active: u64::from(snap.o3b_active),
        settle_active: snap.settle_active,
        ..JitHudInput::default()
    };
    let label_len = usize::from(snap.label_len).min(snap.label.len());
    if let Ok(label) = std::str::from_utf8(&snap.label[..label_len]) {
        input.set_label(label);
    }
    input
}

fn prepare_relax() {
    RELAX_PREPARED.call_once(|| {
        std::env::set_var("RELAX_STD", "/std");
        std::env::set_var("HOME", "/tmp");
        std::env::set_var("RELAX_CACHE_DIR", "/tmp/relax");
        relax_compiler::lexer::register_raw_body(&["script_mod"]);
        relax_compiler::pmhost::install();
        let _ = shim::register_host_symbol("relax_first_present", jit::relax_first_present as *const () as usize);
        let _ = shim::register_host_symbol("relax_frame_done", relax_compiler::postframe::relax_frame_done as *const () as usize);
        let mut o3b_cfg = jit::O3BaselineConfig::default();
        o3b_cfg.enabled = true;
        jit::CHECK_FIRST.store(false, Ordering::Relaxed);
        #[cfg(target_arch = "aarch64")]
        {
            use makepad_os_core::jit_hud::HudMode;
            use makepad_os_jit_host::{hal_mali, perf_telemetry};

            // One idle worker on the little cores, with headroom for the app on a 4 GiB board.
            o3b_cfg.workers = 1;
            o3b_cfg.start_delay_ns = 5_000_000_000;
            o3b_cfg.demand_quiet_ns = 1_000_000_000;
            o3b_cfg.min_free_ram_bytes = 256 << 20;
            o3b_cfg.max_code_bytes = 32 << 20;
            jit::set_o3_baseline_probes(perf_telemetry::is_ui_busy, pal_free_ram_bytes);
            perf_telemetry::set_jit_enabled(true);
            hal_mali::set_jit_hud_probe(probe_relax_jit_hud);
            hal_mali::set_hud_mode(HudMode::AlwaysLive);
            relax_compiler::postframe::on_ui_wait(hal_mali::wake_jit_hud);
        }
        #[cfg(not(target_arch = "aarch64"))]
        jit::set_o3_baseline_probes(|| false, pal_free_ram_bytes);
        jit::set_o3_baseline_config(o3b_cfg);
    });
}

/// What code generation the cache entries were made with (the manifest's `codegen_opts_hash`).
fn codegen_opts_hash(o3: bool) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    // MKPJIT01 already binds the base pack and overlay. Git blobs have image-wide file
    // times, so a same-size edit in the independent commercial pack must also miss the probe.
    let tier = if o3 { b"o3".as_slice() } else { b"tier0" };
    for b in b"relax-ahead:".iter().chain(tier).copied().chain(shim::git_commercial_tree_oid().into_iter().flatten()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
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
    crates: usize,
    front_cached: bool,
    front_failure_reason: Option<String>,
}

// SAFETY: the unit is leaked (it lives for the process) and every access to it from another
// thread goes through Relax's owner requests (`owner::call`, the jit API).
unsafe impl Send for LoadedApp {}

fn stage(progress: Option<&BootProgressChannel>, s: BootStage, done: u32, total: u32, text: &str) {
    if let Some(p) = progress {
        p.set_stage(s, done, total, text);
    }
}

/// Resolves the target's package from `/src` (Relax's own resolver; no cargo), runs its build
/// scripts (makepad-platform's answered in-process), checks the provided crates, loads every
/// crate and builds the unit, the disk cache attached.
fn load_app(target: &AppTarget, progress: Option<&BootProgressChannel>) -> Result<LoadedApp, String> {
    use relax_compiler::cfg::CfgSet;
    use relax_compiler::crates::{apply_substitutes, set_crate_env, topo_order};
    use relax_compiler::tcx::Tcx;
    use relax_compiler::unitgraph;

    let mut session = relax_compiler::Session::default();
    // The device loads every module, including ones reached only through host callbacks.
    session.options.source_eager = true;
    // Match makepad-jit's own `--cfg makepad_os` build so unit-graph target predicates
    // (e.g. `platform/hal/Cargo.toml`'s `not(makepad_os)`) resolve identically on-device.
    session.options.cfgs.push("makepad_os".to_string());
    let session = Arc::new(session);
    stage(progress, BootStage::ResolveGraph, 0, 1, &format!("Resolving {}", target.package_name));
    let unify = relax_compiler::provided::unify_groups(None);
    let units = unitgraph::unit_graph(&session, "/src", target.package_name, &[], false, &unify)?;
    let mut g = unitgraph::load(&units, false, false)?;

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
    crate::provided_host::check_provided_sources_for_makepados(&pkgs)?;

    let tool = if g.build_scripts.is_empty() { 0 } else { relax_compiler::std_source::script_tool() };
    unitgraph::run_build_scripts(&session, &mut g, "/tmp/relax-target", tool, None, false, None, None)?;
    relax_compiler::macro_reg::set_build_outputs(&session, &g.crates, &g.cfgs, &g.env, &vec![Vec::new(); g.crates.len()]);
    apply_substitutes(&session, &mut g.crates, "/std", false)?;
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
    let cache_root = Path::new(jit_cache::JIT_CACHE_DIR);
    let total_steps = pre.len() as u32 + 3;
    let mut front_failure_reason = None;
    let (prog, tcx, proof) = if let Some(progress) = progress {
        progress.set_stage(BootStage::ParseFront, 0, total_steps, "");
        let images = FrontImages::open_in(cache_root, true);
        let mut prog = Program::new(&session);
        prog.front_sink = images.as_ref().and_then(FrontImages::sink);
        prog.record_front = prog.front_sink.is_some();
        // Always parse the cold load from source, including recovery from a damaged image.
        let mut seen = std::collections::HashMap::new();
        for (i, c) in pre.iter().enumerate() {
            if let Some(previous) = seen.insert(c.key(), i) {
                println!("[jit-boot] {}: duplicate preload crate key {:?} (indices {} and {})", target.package_name, c.key(), previous, i);
            }
        }
        prog.preload(pre.clone());
        let (core, _) = relax_compiler::load_std_crates(&session, &mut prog)?;
        for (i, c) in pre.iter().enumerate().skip(std_count) {
            let deps = c.image_dep_names.iter().zip(&c.image_deps)
                .filter(|(_, d)| **d < i)
                .map(|((alias, _), &d)| (prog.syms.intern(alias), d as u32)).collect();
            let k = prog.load_crate_deferred(&c.name, &c.root, c.edition, c.cfg.clone(), deps)?;
            prog.crates[k as usize].proc_macro = c.proc_macro;
            prog.crates[k as usize].is_bin = c.is_bin;
            prog.crates[k as usize].harness = c.harness;
            progress.set_stage(BootStage::ParseFront, i as u32 + 1, total_steps, &c.name);
        }
        prog.prelude_crate = Some(core);
        progress.set_stage(BootStage::ParseFront, total_steps - 2, total_steps, "Resolving imports...");
        prog.resolve_imports();
        if !prog.errors.is_empty() {
            return Err(format!("{} does not load:\n{}", target.package_name, prog.errors.join("\n")));
        }
        prog.boot_files = prog.files.len();
        if let Some(images) = images {
            let report = images.finish_boot_load_checked(&mut prog);
            if !report.graph_written {
                println!("[jit-boot] {}: front load report: {}/{} crate records, graph={}, err={:?}",
                    target.package_name, report.records_written, report.crates_total, report.graph_written, report.failure_reason);
                front_failure_reason = report.failure_reason;
            }
        } else {
            front_failure_reason = Some("FrontImages::open_in returned None".into());
        }
        let mut tcx = Tcx::new();
        progress.set_stage(BootStage::ParseFront, total_steps - 1, total_steps, "Collecting types...");
        tcx.collect(&prog);
        (prog, tcx, None)
    } else {
        let (prog, tcx, proof) = relax_compiler::run::restore_boot_front(&session, cache_root, &pre)?;
        (prog, tcx, Some(proof))
    };
    let core = prog.prelude_crate.filter(|&k| (k as usize) < prog.crates.len()).ok_or("missing core crate")?;
    let module = prog.crates[root_crate as usize].root_mod;
    let entry_def = prog.syms.get(target.entry_symbol)
        .and_then(|sym| prog.lookup_in_module(module, sym, false, &mut Vec::new()))
        .filter(|&d| prog.def(d).kind == DefKind::Fn)
        .ok_or_else(|| format!("{} defines no `{}`", target.package_name, target.entry_symbol))?;
    let mut unit = Unit::new(prog, tcx, core);
    let errors = relax_compiler::domain::boot_unit_errors(&mut unit);
    if !errors.is_empty() {
        return Err(format!("{} failed unit setup:\n{}", target.package_name, errors.join("\n")));
    }
    // The supervisor still owns the unit exclusively. Commit the cold front before JIT
    // compilation can extend its tables. A warm open reuses the validated fingerprints.
    let mut front_cached = proof.is_some();
    stage(progress, BootStage::ParseFront, total_steps, total_steps, "Indexing front cache...");
    match Cache::open_in_collected(&unit, Mode::On, cache_root.to_owned(), proof.as_ref()) {
        Ok(mut cache) => {
            if !front_cached && unit.prog.record_front {
                match cache.record_collected_checked(&unit.prog, &unit.tcx) {
                    Ok(()) => {
                        front_cached = true;
                        front_failure_reason = None;
                    }
                    Err(mut why) => {
                        if why == "graph certificate" {
                            if let Some(reason) = front_failure_reason.take() {
                                why = format!("{why}: {reason}");
                            }
                        }
                        println!("[jit-boot] {}: collected front image skipped: {why}", target.package_name);
                        front_failure_reason = Some(why);
                    }
                }
            }
            cache.load_manifest(root_crate);
            println!("[jit-boot] {}: {} crates, {} code stores, {} entries", target.package_name, order.len(), cache.stats.code_stores, cache.stats.index_entries);
            jit::CODE_CACHE_EMPTY.store(cache.stats.code_stores == 0, Ordering::Relaxed);
            unit.set_cache(cache);
        }
        Err(e) => {
            println!("[jit-boot] {}: no disk cache ({e}); everything compiles this boot", target.package_name);
            front_failure_reason.get_or_insert_with(|| format!("cache open: {e}"));
            front_cached = false;
        }
    }
    let unit = Box::leak(unit);
    let up = unit as *mut Unit;
    // SAFETY: the unit lives as long as the code that runs from it.
    unsafe { jit::set_runtime_unit(up) };
    let main_slot = owner::call(owner::Class::Program, || unit.fn_id(FnKey::Inst(entry_def, vec![])));
    Ok(LoadedApp { up, root_crate, main_def: entry_def, main_slot, crates: order.len(), front_cached, front_failure_reason })
}

/// Runs the app's entry in the unit's permanent boot domain.
fn run_app(app: LoadedApp, target: &AppTarget) -> Result<(), String> {
    // SAFETY: the unit is leaked and live.
    let unit = unsafe { &*app.up };
    let entry = owner::call(owner::Class::Program, || unit.entry(app.main_slot));
    println!("[jit-boot] {} starts at {entry:#x} (crate {})", target.package_name, app.root_crate);
    // SAFETY: app.up is leaked for the device's lifetime and entry is app.main_def's slot.
    let res = unsafe { relax_compiler::domain::run_boot_entry(app.up, target.package_name, app.root_crate, app.main_def, entry) };
    if res.is_ok() {
        println!("[jit-boot] {} main() returned cleanly", target.package_name);
        // Let detached loggers flush their queued messages before the host exits.
        std::thread::sleep(Duration::from_millis(50));
    }
    res
}

// ---------------------------------------------------------------------------------------------
// The boot
// ---------------------------------------------------------------------------------------------

/// The cold boot's progress, for the HAL's first-frame callback (a plain `fn`, lock-free).
static PROGRESS: OnceLock<Arc<BootProgressChannel>> = OnceLock::new();

static APP_FIRST_FRAME: AtomicBool = AtomicBool::new(false);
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
static SPLASH_PERMILLE: AtomicU16 = AtomicU16::new(0);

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
    if APP_FIRST_FRAME.load(Ordering::Acquire)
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
        crate::nv_bridge::with_gop_pixel_writer(run)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        run()
    }
}

pub fn splash_init(pal: &KernelPalTable, permille: u16, status: &str) {
    splash_draw(pal, permille, status, false);
}

fn splash_draw(pal: &KernelPalTable, permille: u16, status: &str, error: bool) {
    with_pal_fb(pal, |fb, info| {
        let p = permille.min(1000);
        let p = SPLASH_PERMILLE.fetch_max(p, Ordering::AcqRel).max(p);
        let first = !SPLASH_INITIALIZED.swap(true, Ordering::AcqRel);
        if first && !cfg!(target_arch = "aarch64") {
            boot_splash::draw_full(fb, info, p, status, error);
        } else {
            boot_splash::update_bar(fb, info, p, status, error);
        }
    });
}

pub fn splash_fail(pal: &KernelPalTable, error: &str) {
    splash_draw(pal, SPLASH_PERMILLE.load(Ordering::Acquire).max(100), error, true);
}

fn notify_first_frame(ns: u64) {
    APP_FIRST_FRAME.store(true, Ordering::Release);
    FB_GATE.close_wait(&PalGateWait(BOOT_PAL.get().copied()));
    if let Some(p) = PROGRESS.get() {
        p.notify_app_first_frame(ns);
    }
}

fn arm_relax_startup(app: &LoadedApp, warm: bool) {
    // SAFETY: the unit is live for the process and startup precedes app-main.
    let unit = unsafe { &*app.up };
    jit::begin_startup_phase();
    jit::enable_pipelining(&unit.session.options);
    if warm {
        unsafe { jit::spec_seed_manifest(app.up) };
    }
    jit::startup_main(true);
}

fn spawn_app_main(app: LoadedApp, target: &AppTarget) -> Result<std::thread::JoinHandle<Result<(), String>>, String> {
    let target = target.clone();
    std::thread::Builder::new()
        .name("app-main".into())
        .stack_size(8 << 20)
        .spawn(move || {
            let _ = makepad_cpu_budget::set_ui_thread();
            run_app(app, &target)
        })
        .map_err(|e| format!("Cannot start app thread: {e}"))
}

/// Boots the configured app and returns when its main thread exits.
pub fn boot_cached_jit_app(pal: &'static KernelPalTable, target: AppTarget) -> bool {
    let _ = BOOT_PAL.set(pal);
    let t0 = Instant::now();
    splash_init(pal, 210, &format!("Resolving {}...", target.package_name));
    if let Err(e) = bring_up(pal, &target) {
        println!("[FAIL] jit-boot: {} bring-up: {e}", target.app_id);
        splash_fail(pal, &e);
        return false;
    }
    prepare_relax();
    crate::provided_host::register_provided_host_crates();
    let o3 = false;
    let host_abi = crate::provided_host::build_host_abi_descriptor(pal, host_c_abi_exports());
    let opts = codegen_opts_hash(o3);
    let manifest_root = Path::new(target.manifest_path);
    let probe = jit_cache::probe_boot_cache(target.app_id, manifest_root, &host_abi, opts);
    println!("[jit-boot] {} probed in {} ms: {probe:?}", target.app_id, t0.elapsed().as_millis());

    let (expected, reuse, restored_app) = match probe {
        CacheProbeOutcome::WarmHit { manifest } => {
            splash_draw(pal, 380, "Restoring cached front end...", false);
            match load_app(&target, None) {
                Ok(app) => {
                    splash_draw(pal, 540, "Prelinking startup image...", false);
                    if prelink_warm(&app) {
                        println!("[jit-boot] warm: {} crates ready in {} ms", app.crates, t0.elapsed().as_millis());
                        return run_warm(pal, app, &target, t0);
                    }
                    (manifest, true, Some(app))
                }
                Err(e) => {
                    println!("[jit-boot] warm load failed ({e}); compiling with the boot screen");
                    (manifest, true, None)
                }
            }
        }
        CacheProbeOutcome::ColdMiss { reason, reuse_rcs_stores, expected } => {
            println!(
                "[jit-boot] cold boot: {reason:?} (code stores {})",
                if reuse_rcs_stores { "kept" } else { "cleared" }
            );
            (expected, reuse_rcs_stores, None)
        }
    };
    splash_draw(pal, 210, &format!("First-time setup: resolving {}...", target.display_name), false);
    if !reuse {
        let _ = std::fs::remove_dir_all(jit_cache::JIT_CACHE_DIR);
    }
    cold_boot(pal, &target, expected, t0, restored_app)
}

fn run_warm(pal: &KernelPalTable, app: LoadedApp, target: &AppTarget, t0: Instant) -> bool {
    let progress = PROGRESS.get_or_init(|| Arc::new(BootProgressChannel::new()));
    let mut text = [0; STATUS_TEXT_CAP];
    let base = progress.snapshot(&mut text).fns_installed;
    on_app_first_frame(notify_first_frame);
    splash_draw(pal, 960, &format!("Starting {}...", target.display_name), false);
    arm_relax_startup(&app, true);
    spawn_shader_cache_writer();
    let ran = spawn_app_main(app, target).and_then(|main| {
        while !APP_FIRST_FRAME.load(Ordering::Acquire) && !main.is_finished() {
            std::thread::sleep(Duration::from_millis(33));
        }
        if APP_FIRST_FRAME.load(Ordering::Acquire) {
            finish_first_frame(target, t0, progress, base);
        }
        main.join().unwrap_or_else(|_| Err("App thread panicked".into()))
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

/// Release startup compilation from the foreground, outside the display callback.
fn finish_first_frame(target: &AppTarget, t0: Instant, progress: &BootProgressChannel, base: u32) -> u64 {
    jit::relax_first_present();
    let elapsed = t0.elapsed().as_millis() as u64;
    let installed = progress.snapshot(&mut [0; STATUS_TEXT_CAP]).fns_installed.saturating_sub(base);
    println!("[jit-boot] {} first frame {elapsed} ms after the probe began ({installed} fns installed)", target.app_id);
    elapsed
}

/// A partial prelink goes through lazy startup with the same live unit.
fn prelink_warm(app: &LoadedApp) -> bool {
    // SAFETY: the unit lives until power-off and the app has not started yet.
    let report = unsafe { jit::prelink_startup_report(app.up) };
    let unit = unsafe { &*app.up };
    let entry_ready = owner::call(owner::Class::Program, || unit.fns[app.main_slot as usize].compiled);
    let complete = report.has_startup_image && report.prelinked > 0 && entry_ready
        && report.stats.is_some_and(|s| s.packs_rejected == 0 && s.prelink_changed == 0 && s.prelink_failed == 0);
    if !complete {
        println!("[jit-boot] incomplete startup image ({} slots prelinked); compiling with the boot screen", report.prelinked);
    }
    complete
}

/// Writes the shader cache behind the running app, now and then (a write happens only when a new
/// shader was compiled).
fn spawn_shader_cache_writer() {
    let _ = std::thread::Builder::new().name("shader-cache-flush".into()).spawn(|| {
        let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        loop {
            std::thread::sleep(Duration::from_secs(2));
            flush_shader_cache();
        }
    });
}

/// Formats the live status into a reusable buffer so unchanged ticks allocate nothing.
fn progress_line(
    target: &AppTarget,
    snap: &BootProgressSnapshot,
    raw: &str,
    compiled: u32,
    idle_ticks: u16,
    launch_ticks: u16,
    previous: u16,
    line: &mut String,
) -> u16 {
    line.clear();
    let name = target.display_name;
    let scaled =
        |span: u32| (u64::from(snap.done.min(snap.total)) * u64::from(span) / u64::from(snap.total.max(1))) as u16;
    let p = match snap.stage {
        BootStage::ProbeCache | BootStage::MountSource | BootStage::ResolveGraph => {
            let _ = write!(line, "First-time setup: resolving {name}...");
            if snap.stage == BootStage::ResolveGraph {
                210 + scaled(20)
            } else {
                210
            }
        }
        BootStage::ParseFront => {
            line.push_str("First-time setup: ");
            if raw.is_empty() {
                line.push_str("parsing Rust sources...");
            } else if snap.total > 3 && snap.done <= snap.total - 3 {
                let _ = write!(line, "parsing {raw} ({}/{})", snap.done, snap.total - 3);
            } else {
                line.push_str(raw);
            }
            230 + scaled(190)
        }
        BootStage::CompileCrates => {
            let p = boot_splash::map_compile_permille(compiled, target.expected_cold_fns, idle_ticks, previous);
            if compiled == 0 {
                let _ = write!(line, "Compiling {name} for the first time...");
            } else if idle_ticks >= 30 {
                let _ = write!(line, "Starting {name} ({compiled} fns)...");
            } else {
                let _ = write!(line, "Compiling {name} for the first time ({}% - {compiled} fns)", p / 10);
            }
            p
        }
        BootStage::PrelinkCode => {
            line.push_str("Prelinking native code...");
            920 + scaled(40)
        }
        BootStage::LaunchApp => {
            let _ = write!(line, "Starting {name}...");
            960 + launch_ticks.min(25)
        }
        BootStage::AppFirstFrame => return 1000,
        BootStage::Failed => {
            line.push_str(if raw.is_empty() { "Boot failed" } else { raw });
            return previous.clamp(100, 1000);
        }
    };
    previous.max(p).min(999)
}

fn cold_boot(
    pal: &'static KernelPalTable,
    target: &AppTarget,
    mut manifest: JitBootManifest,
    t0: Instant,
    restored_app: Option<LoadedApp>,
) -> bool {
    let progress = PROGRESS.get_or_init(|| Arc::new(BootProgressChannel::new())).clone();
    progress.set_stage(BootStage::ProbeCache, 0, 1, "");
    let mut text = [0; STATUS_TEXT_CAP];
    let base_fns = progress.snapshot(&mut text).fns_installed;
    on_app_first_frame(notify_first_frame);
    let (app_tx, app_rx) = std::sync::mpsc::channel();
    let app_exited = Arc::new(AtomicBool::new(false));
    let exited = app_exited.clone();
    let app_target = target.clone();
    let sup_progress = progress.clone();
    let supervisor =
        std::thread::Builder::new().name("compile-supervisor".into()).stack_size(8 << 20).spawn(move || {
            let result = (|| {
                let app = match restored_app {
                    Some(app) => app,
                    None => load_app(&app_target, Some(&sup_progress))?,
                };
                sup_progress.set_stage(BootStage::CompileCrates, 0, 1, "");
                arm_relax_startup(&app, false);
                let main = spawn_app_main(app.clone(), &app_target)?;
                let _ = app_tx.send(Ok(app));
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
    let mut previous = SPLASH_PERMILLE.load(Ordering::Acquire);
    let (mut line, mut last_line) = (String::new(), String::new());
    let (mut last_compiled, mut idle_ticks, mut launch_ticks) = (0, 0u16, 0u16);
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
        if APP_FIRST_FRAME.load(Ordering::Acquire) {
            break;
        }
        if app_exited.load(Ordering::Acquire) {
            if APP_FIRST_FRAME.load(Ordering::Acquire) {
                break;
            }
            println!("[jit-boot] {} exited before its first frame", target.app_id);
            return true;
        }
        let snap = progress.snapshot(&mut text);
        let compiled = snap.fns_installed.saturating_sub(base_fns);
        idle_ticks = if snap.stage == BootStage::CompileCrates && compiled > 0 && compiled == last_compiled {
            idle_ticks.saturating_add(1)
        } else {
            0
        };
        if idle_ticks == 300 || idle_ticks == 900 {
            println!(
                "[jit-boot] stall-diag ({compiled} fns, {:.1}s): owner_serving_ms={} queued={} installed={}",
                t0.elapsed().as_secs_f64(),
                owner::serving_ns() / 1_000_000,
                owner::queued_note(),
                relax_compiler::postframe::live_snapshot().installed_fns,
            );
        }
        last_compiled = compiled;
        if snap.stage == BootStage::LaunchApp {
            launch_ticks = launch_ticks.saturating_add(1);
        }
        let raw = std::str::from_utf8(&text[..snap.text_len]).unwrap_or("");
        let p = progress_line(target, &snap, raw, compiled, idle_ticks, launch_ticks, previous, &mut line);
        if snap.stage == BootStage::Failed {
            splash_fail(pal, &line);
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
                line
            );
            last_stage = Some(snap.stage);
            last_log_fns = compiled;
            last_log_at = Instant::now();
        }
        if p != previous || line != last_line {
            splash_draw(pal, p, &line, false);
            previous = p;
            std::mem::swap(&mut last_line, &mut line);
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    let first_frame_ms = finish_first_frame(target, t0, &progress, base_fns);
    let app = match loaded_app {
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

    // the caches, behind the running app
    let manifest_root = PathBuf::from(target.manifest_path);
    let app_id = target.app_id;
    let _ = std::thread::Builder::new().name("cache-flush".into()).spawn(move || {
        let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        manifest.last_cold_compile_ms = first_frame_ms.min(u64::from(u32::MAX)) as u32;
        manifest.flags &= !JIT_FLAG_HAS_O3_AHEAD;
        let budget = auto_cache_budget_bytes(shim::store_free_bytes());
        // (the whole LoadedApp moves in: it is Send, its raw pointer field alone is not)
        let app = app;
        if !app.front_cached {
            println!("[jit-boot] {app_id}: front image unavailable ({}); skipping boot manifest commit",
                app.front_failure_reason.as_deref().unwrap_or("unknown"));
            flush_shader_cache();
            return;
        }
        let wait_start = Instant::now();
        std::thread::sleep(Duration::from_millis(2_500));
        while relax_compiler::postframe::ui_idle_ns() < 1_000_000_000
            && wait_start.elapsed() < Duration::from_secs(30)
        {
            std::thread::sleep(Duration::from_millis(250));
        }
        match jit_cache::commit_boot_cache(app.up, &manifest_root, &mut manifest, budget) {
            Ok(r) => println!(
                "[jit-boot] {app_id}: cold compile finished in {first_frame_ms} ms, cache committed ({} MiB in {}, {} keys, {} stores pruned) in {} ms",
                r.rcs_bytes_after_prune >> 20,
                jit_cache::JIT_CACHE_DIR,
                r.store_keys_flushed,
                r.rcs_files_pruned,
                r.flush_ms
            ),
            Err(e) => println!("[jit-boot] {app_id}: the code cache was not committed: {e}"),
        }
        relax_compiler::run::settle();
        flush_shader_cache();
    });
    spawn_shader_cache_writer();

    match supervisor.join() {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            println!("[FAIL] jit-boot: the compile supervisor panicked");
            false
        }
    }
}
