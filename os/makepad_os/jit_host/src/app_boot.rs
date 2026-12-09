//! The unified cached-JIT app boot: `makepad-dso` on the Rigol DHO924S (Mali-T860) and
//! `makepad-app-wm` on the x86_64 workstation (NVIDIA), both compiled on the device from `/src`
//! (the `MKPGIT01` pack, the commercial `MKPGIT02` pack at `/src/apps/commercial`, `/overlay/src`
//! over both) and cached in `/cache/relax`.
//!
//! 1. Bring-up: the platform's HAL backend on `Hal::global()`, its draw dialect behind a
//!    persistent shader cache, its host bridges; the provided crates (`provided_host`).
//! 2. O(1) probe of `/cache/jit_boot_manifest.bin` against this image, the git packs, the overlay
//!    and the host ABI (`jit_cache::probe_boot_cache`).
//! 3. Enter a sealed code snapshot and hydrate its compiler front behind the first frame.
//!    On a miss, prelink the warm image or load the cold front end on a supervisor thread.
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
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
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
    if let Some(h) = hyd {
        let pct = ((u32::from(h.permille) * 100) / 1000).min(100);
        if input.ui_waiting || h.state == jit::HydrateState::Hydrating {
            input.ahead_done = u64::from(h.permille);
            input.ahead_pending = u64::from(1000u16.saturating_sub(h.permille));
            if input.ui_waiting {
                if h.state == jit::HydrateState::Failed {
                    input.set_label("Loading failed");
                } else {
                    input.set_label(&format!("Loading JIT {pct}%"));
                }
            } else {
                input.set_label(&format!("JIT {pct}%"));
            }
        }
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
            hal_mali::set_hud_mode(if std::env::var_os("MAKEPAD_SHOW_FPS").is_some() {
                HudMode::AlwaysLive
            } else {
                HudMode::AutoHide
            });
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

// Durations accumulate across a warm restore that falls back to a cold load. Ownership
// follows the load onto the cold supervisor and back with its LoadedApp.
struct BootProf {
    t0: Instant,
    bring_up_ms: u64,
    prepare_relax_ms: u64,
    host_abi_ms: u64,
    probe_ms: u64,
    code_snap_ms: u64,
    unit_graph_ms: u64,
    unitgraph_load_ms: u64,
    check_provided_ms: u64,
    build_scripts_ms: u64,
    substitutes_ms: u64,
    recipe_ms: u64,
    restore_front_ms: u64,
    unit_setup_ms: u64,
    cache_open_ms: u64,
    load_manifest_ms: u64,
    prelink_ms: u64,
    spawn_at: Option<Instant>,
    spawn_to_first_frame_ms: u64,
}

impl BootProf {
    fn new() -> Self {
        Self {
            t0: Instant::now(), bring_up_ms: 0, prepare_relax_ms: 0, host_abi_ms: 0, probe_ms: 0, code_snap_ms: 0,
            unit_graph_ms: 0, unitgraph_load_ms: 0, check_provided_ms: 0, build_scripts_ms: 0,
            substitutes_ms: 0, recipe_ms: 0, restore_front_ms: 0, unit_setup_ms: 0,
            cache_open_ms: 0, load_manifest_ms: 0, prelink_ms: 0, spawn_at: None, spawn_to_first_frame_ms: 0,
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

    fn certificate(&self) -> Option<([u8; 32], &'static [&'static str])> {
        self.current_tree().map(|tree| (tree.key, &["/src", "/std"][..]))
    }
}

// These writers publish completed bytes by renaming a transient file. Check the
// destination inside that rename, after the compiler has finished reading its inputs.
fn fence_publication<T>(_inputs: &BootInputs, tree: Option<jit_cache::BootTree>, destination: &'static [u8], produce: impl FnOnce() -> T) -> T {
    match tree {
        Some(tree) => shim::with_source_fence(tree.versions, destination, produce),
        None => produce(),
    }
}

fn boot_session() -> Arc<relax_compiler::Session> {
    let mut session = relax_compiler::Session::default();
    // The device loads every module, including ones reached only through host callbacks.
    session.options.source_eager = true;
    // Match makepad-jit's own `--cfg makepad_os` build so unit-graph target predicates
    // (e.g. `platform/hal/Cargo.toml`'s `not(makepad_os)`) resolve identically on-device.
    session.options.cfgs.push("makepad_os".to_string());
    Arc::new(session)
}

struct AppRecipe {
    pre: Vec<relax_compiler::preload::PreCrate>,
    root_crate: u32,
    std_count: usize,
    app_crates: usize,
}

fn prepare_app_recipe(target: &AppTarget, inputs: &BootInputs, manifest: &JitBootManifest, progress: Option<&BootProgressChannel>, prof: &mut BootProf) -> Result<AppRecipe, String> {
    use relax_compiler::cfg::CfgSet;
    use relax_compiler::crates::{apply_substitutes, set_crate_env, topo_order};
    use relax_compiler::unitgraph;

    let session = inputs.session.clone();
    stage(progress, BootStage::ResolveGraph, 0, 1, &format!("Resolving {}", target.package_name));
    let unify = relax_compiler::provided::unify_groups(None);
    let units = BootProf::measure(&mut prof.unit_graph_ms, || {
        let cache = relax_compiler::pack::unit_graph_cache(Path::new(jit_cache::JIT_CACHE_DIR));
        match cache {
            Some(cache) => {
                let tree = inputs.current_tree();
                let units = fence_publication(inputs, tree, b"/cache/relax/cache/unit-graph-", || cache.require_tree_match().unit_graph_certified(
                    &session, "/src", target.package_name, &[], false, &unify, "release", inputs.certificate()));
                if tree.is_some() && inputs.current_tree().is_none() {
                    unitgraph::unit_graph(&session, "/src", target.package_name, &[], false, &unify)
                } else { units }
            }
            None => unitgraph::unit_graph(&session, "/src", target.package_name, &[], false, &unify),
        }
    })?;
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
    let memo_tree = inputs.current_tree();
    let memo_key = memo_tree.map(|tree| crate::provided_host::provided_memo_key(tree.key, manifest, &session.options.cfgs, target.package_name, &pkgs));
    let checked = fence_publication(inputs, memo_tree, b"/cache/jit_provided.bin", || crate::provided_host::check_provided_sources_for_makepados(&pkgs, memo_key, progress.is_none()));
    let checked = if memo_tree.is_some() && inputs.current_tree().is_none() {
        crate::provided_host::check_provided_sources_for_makepados(&pkgs, None, false)
    } else { checked };
    prof.check_provided_ms += start.elapsed().as_millis() as u64;
    checked?;

    let start = Instant::now();
    let tool = if g.build_scripts.is_empty() { 0 } else { relax_compiler::std_source::script_tool() };
    unitgraph::run_build_scripts(&session, &mut g, "/tmp/relax-target", tool, None, false, None, None)?;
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
    prof.recipe_ms += start.elapsed().as_millis() as u64;
    Ok(AppRecipe { pre, root_crate, std_count, app_crates: order.len() })
}

/// Restore only a front certified for the mounted sources at the start and end of the read.
fn restore_app_front(inputs: &BootInputs, pre: &[relax_compiler::preload::PreCrate], on_phase: &(dyn Fn(&str) + Sync))
    -> Result<(Program, relax_compiler::tcx::Tcx, relax_compiler::cache::CollectedCache), String>
{
    let tree = inputs.certificate().ok_or("source tree changed before front restore")?;
    let restored = relax_compiler::run::restore_boot_front_with_progress(&inputs.session, Path::new(jit_cache::JIT_CACHE_DIR), pre, Some(tree), true, on_phase);
    if inputs.current_tree().is_none() { return Err("source tree changed during front restore".into()); }
    restored
}

fn load_app(target: &AppTarget, inputs: &BootInputs, manifest: &JitBootManifest, progress: Option<&BootProgressChannel>, prof: &mut BootProf) -> Result<LoadedApp, String> {
    use relax_compiler::tcx::Tcx;

    let AppRecipe { pre, root_crate, std_count, app_crates } = prepare_app_recipe(target, inputs, manifest, progress, prof)?;
    let session = &inputs.session;
    let cache_root = Path::new(jit_cache::JIT_CACHE_DIR);
    let total_steps = pre.len() as u32 + 3;
    let mut front_failure_reason = None;
    let start = Instant::now();
    let (prog, tcx, proof) = if let Some(progress) = progress {
        progress.set_stage(BootStage::ParseFront, 0, total_steps, "");
        let images = FrontImages::open_in(cache_root, true);
        let mut prog = Program::new(session);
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
        let (core, _) = relax_compiler::load_std_crates(session, &mut prog)?;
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
            let tree = inputs.current_tree();
            let certified = inputs.certificate().and_then(|cert| FrontImages::open_in_with_tree(cache_root, true, Some(cert)));
            let report = fence_publication(inputs, tree, b"/cache/relax/cache/front_graph-", || certified.as_ref().unwrap_or(&images).finish_boot_load_checked(&mut prog));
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
        prof.restore_front_ms += start.elapsed().as_millis() as u64;
        (prog, tcx, None)
    } else {
        let restored = restore_app_front(inputs, &pre, &|_| {});
        prof.restore_front_ms += start.elapsed().as_millis() as u64;
        let (prog, tcx, proof) = restored?;
        (prog, tcx, Some(proof))
    };
    let start = Instant::now();
    let core = prog.prelude_crate.filter(|&k| (k as usize) < prog.crates.len()).ok_or("missing core crate")?;
    let module = prog.crates[root_crate as usize].root_mod;
    let entry_def = prog.syms.get(target.entry_symbol)
        .and_then(|sym| prog.lookup_in_module(module, sym, false, &mut Vec::new()))
        .filter(|&d| prog.def(d).kind == DefKind::Fn)
        .ok_or_else(|| format!("{} defines no `{}`", target.package_name, target.entry_symbol))?;
    let mut unit = Unit::new(prog, tcx, core);
    // A snapshot rejected during placement may already have published a deferred HUD.
    unit.hydrate.mark_ready();
    let errors = relax_compiler::domain::boot_unit_errors(&mut unit);
    if !errors.is_empty() {
        return Err(format!("{} failed unit setup:\n{}", target.package_name, errors.join("\n")));
    }
    prof.unit_setup_ms += start.elapsed().as_millis() as u64;
    // The supervisor still owns the unit exclusively. Commit the cold front before JIT
    // compilation can extend its tables. A warm open reuses the validated fingerprints.
    let mut front_cached = proof.is_some();
    stage(progress, BootStage::ParseFront, total_steps, total_steps, "Indexing front cache...");
    let cache = BootProf::measure(&mut prof.cache_open_ms, || Cache::open_in_collected_with_manifest(&unit, Mode::On, cache_root.to_owned(), proof.as_ref(), root_crate));
    match cache {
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
            BootProf::measure(&mut prof.load_manifest_ms, || cache.load_manifest(root_crate));
            println!("[jit-boot] {}: {} crates, {} code stores, {} entries", target.package_name, app_crates, cache.stats.code_stores, cache.stats.index_entries);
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
    println!("{}", shim::format_boot_io_prof("after-load"));
    Ok(LoadedApp { up, root_crate, main_def: entry_def, main_slot, crates: app_crates, front_cached, front_failure_reason })
}

/// Runs the app's entry in the unit's permanent boot domain.
fn spawn_app_main(app: LoadedApp, target: &AppTarget) -> AppMain {
    let package = target.package_name;
    spawn_app_main_thread(package, move || {
        let app = app;
        // SAFETY: the unit is leaked for the device's lifetime and the owner resolves its entry.
        let entry = owner::call(owner::Class::Program, || unsafe { (&*app.up).entry(app.main_slot) });
        println!("[jit-boot] {package} starts at {entry:#x} (crate {})", app.root_crate);
        unsafe { relax_compiler::domain::run_boot_entry(app.up, package, app.root_crate, app.main_def, entry) }
    })
}

fn spawn_app_main_slots(up: *mut Unit, target: &AppTarget, ctor_slots: Vec<u32>, main_slot: u32, lang_start_slot: Option<u32>) -> AppMain {
    let package = target.package_name;
    let address = up as usize;
    spawn_app_main_thread(package, move || unsafe {
        relax_compiler::domain::run_boot_entry_slots(address as *mut Unit, package, 0, &ctor_slots, main_slot, lang_start_slot)
    })
}

// ---------------------------------------------------------------------------------------------
// The boot
// ---------------------------------------------------------------------------------------------

/// The cold boot's progress, for the HAL's first-frame callback (a plain `fn`, lock-free).
static PROGRESS: OnceLock<Arc<BootProgressChannel>> = OnceLock::new();

static APP_FIRST_FRAME: OnceLock<Instant> = OnceLock::new();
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
    let frame_at = Instant::now();
    shim::end_boot_io_prof();
    if let Some(pal) = BOOT_PAL.get().filter(|pal| pal.version >= 11) {
        (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_FIRST_FRAME);
    }
    let _ = APP_FIRST_FRAME.set(frame_at);
    FB_GATE.close_wait(&PalGateWait(BOOT_PAL.get().copied()));
    if let Some(p) = PROGRESS.get() {
        p.notify_app_first_frame(ns);
    }
}

fn arm_relax_startup(up: *mut Unit, warm: bool) {
    // SAFETY: the unit is live for the process and startup precedes app-main.
    let unit = unsafe { &*up };
    jit::set_startup_awaits_present(true);
    jit::begin_startup_phase();
    jit::enable_pipelining(&unit.session.options);
    if warm {
        jit::prelinked_start();
        if unit.hydrate.is_ready() {
            unsafe { jit::spec_seed_manifest(up) };
        }
    }
    jit::startup_main(true);
}

type AppMain = Result<std::thread::JoinHandle<Result<(), String>>, String>;

fn spawn_app_main_thread(package: &'static str, entry: impl FnOnce() -> Result<(), String> + Send + 'static) -> AppMain {
    std::thread::Builder::new()
        .name("app-main".into())
        .stack_size(8 << 20)
        .spawn(move || {
            if let Some(pal) = BOOT_PAL.get().filter(|p| p.version >= 10) {
                use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
                (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
            }
            let _ = makepad_cpu_budget::set_ui_thread();
            shim::set_boot_io_main();
            #[cfg(target_arch = "aarch64")]
            makepad_os_jit_host::hal_mali::boot_app_enter(BOOT_PAL.get().expect("boot PAL installed"));
            let result = entry();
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

pub fn ensure_std_verified() -> bool {
    let ok = *STD_VERIFIED.get_or_init(|| {
        // Markers run this before the cached boot chooses its verifier.
        let verify = STD_VERIFY_FN.get().copied().unwrap_or(crate::verify_std_from_store);
        crate::step("jit_verify_std_from_store_ok", verify)
    });
    if ok {
        if let Some(pal) = BOOT_PAL.get().filter(|pal| pal.version >= 11) {
            (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_VERIFIED);
        }
    }
    ok
}

fn verify_warm_std(pal: &KernelPalTable) -> bool {
    if ensure_std_verified() { return true; }
    if let Err(e) = std::fs::remove_file(jit_cache::JIT_MANIFEST_PATH) {
        println!("[FAIL] jit-boot: could not invalidate boot manifest: {e}");
    }
    if pal.version >= 11 {
        (pal.boot_notify)(makepad_os_core::abi::BOOT_NOTIFY_APP_FAILED);
    }
    false
}

/// The DSO marker also uses the cached boot when the commercial sources are present.
pub fn boot_cached_jit_app(pal: &'static KernelPalTable, target: AppTarget) -> bool {
    boot_cached_jit_app_with_verifier(pal, target, crate::verify_std_from_store)
}

/// Boots the configured app and returns when its main thread exits.
pub fn boot_cached_jit_app_with_verifier(pal: &'static KernelPalTable, target: AppTarget, verify: fn() -> Result<String, String>) -> bool {
    let _ = STD_VERIFY_FN.set(verify);
    let _ = BOOT_PAL.set(pal);
    shim::set_boot_io_main();
    let ok = run_cached_jit_app(pal, target);
    if pal.version >= 11 {
        use makepad_os_core::abi::{BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED};
        (pal.boot_notify)(if ok { BOOT_NOTIFY_APP_EXITED } else { BOOT_NOTIFY_APP_FAILED });
    }
    ok
}

fn run_cached_jit_app(pal: &'static KernelPalTable, target: AppTarget) -> bool {
    let mut prof = BootProf::new();
    let t0 = prof.t0;
    if pal.version >= 10 {
        use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
        (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
    }
    #[cfg(target_arch = "aarch64")]
    makepad_os_jit_host::hal_mali::begin_boot_prof(pal);
    splash_init(pal, 210, &format!("Resolving {}...", target.package_name));
    if let Err(e) = BootProf::measure(&mut prof.bring_up_ms, || bring_up(pal, &target)) {
        println!("[FAIL] jit-boot: {} bring-up: {e}", target.app_id);
        splash_fail(pal, &e);
        return false;
    }
    BootProf::measure(&mut prof.prepare_relax_ms, prepare_relax);
    if pal.version >= 10 {
        // Place the Relax owner thread on a BIG core during boot (restore to ANY after first frame).
        owner::call(owner::Class::Program, || {
            use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
            (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
        });
    }
    let start = Instant::now();
    crate::provided_host::register_provided_host_crates();
    let o3 = false;
    let host_abi = crate::provided_host::build_host_abi_descriptor(pal, host_c_abi_exports());
    prof.host_abi_ms = start.elapsed().as_millis() as u64;
    let opts = codegen_opts_hash(o3);
    let manifest_root = Path::new(target.manifest_path);
    let session = boot_session();
    let (probe, tree_key) = BootProf::measure(&mut prof.probe_ms, || {
        let versions = jit_cache::source_versions(pal);
        let expected = jit_cache::build_expected_manifest(target.app_id, &host_abi, opts);
        let key = versions.and_then(|v| jit_cache::boot_tree_key(pal, &expected, v, &session.options.cfgs, target.package_name, ensure_std_verified));
        let probe = match jit_cache::probe_expected_manifest(manifest_root, &expected) {
            CacheProbeOutcome::WarmHit { .. } if key.is_none() =>
                CacheProbeOutcome::ColdMiss { reason: jit_cache::CacheMissReason::GitTreeChanged, reuse_rcs_stores: true, expected },
            outcome => outcome,
        };
        (probe, key)
    });
    let inputs = BootInputs {
        session,
        tree_key: std::sync::Mutex::new(tree_key),
        pal,
    };
    println!("[jit-boot] {} probed in {} ms: {probe:?}", target.app_id, t0.elapsed().as_millis());

    let (expected, reuse, restored_app) = match probe {
        CacheProbeOutcome::WarmHit { manifest } => 'warm: {
            let Some(tree) = inputs.current_tree() else { break 'warm (manifest, true, None) };
            let target_tag = relax_compiler::codegen_id::target_tag();
            let seal = jit_cache::code_snap_seal_hash(&tree.key, &manifest, &target_tag);
            splash_draw(pal, 350, "Loading cached machine code...", false);
            let loaded = BootProf::measure(&mut prof.code_snap_ms, || unsafe {
                jit::load_code_snapshot(&inputs.session, &seal, Path::new(jit_cache::JIT_CODE_SNAP_PATH))
            });
            match loaded {
                Ok(mut snap) if inputs.current_tree().is_none() => {
                    // The sources changed during SD reads. Release the unpublished arenas.
                    snap.unit.retired = true;
                    println!("[jit-boot] source tree changed during code-snap load; starting cold");
                    break 'warm (manifest, true, None);
                }
                Ok(snap) => return run_warm_code_snap(pal, snap, manifest, seal, tree, &target, inputs, prof),
                Err(why) => println!("[jit-boot] code-snap miss ({why}); falling back to full warm restore"),
            }
            splash_draw(pal, 380, "Restoring cached front end...", false);
            // BOOT_TRACE also enables per-file diagnostics on fallback. Only enable the
            // collected section timings here, where a whole restore reads a single image.
            let enable_trace = std::env::var_os("RELAX_COLLECTED_TRACE").is_none();
            if enable_trace { std::env::set_var("RELAX_COLLECTED_TRACE", "1"); }
            let restored = load_app(&target, &inputs, &manifest, None, &mut prof);
            if enable_trace { std::env::remove_var("RELAX_COLLECTED_TRACE"); }
            match restored {
                Ok(app) => {
                    splash_draw(pal, 540, "Prelinking startup image...", false);
                    let signals = BootProf::measure(&mut prof.prelink_ms, || prelink_warm(&app));
                    println!("{}", shim::format_boot_io_prof("after-prelink"));
                    if inputs.current_tree().is_some() {
                        if let Some(signals) = signals {
                            println!("[jit-boot] warm: {} crates ready in {} ms", app.crates, t0.elapsed().as_millis());
                            return run_warm(pal, app, manifest, signals, &target, prof, Some(seal), true);
                        }
                        (manifest, true, Some(app))
                    } else {
                        (manifest, true, None)
                    }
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
    cold_boot(pal, &target, inputs, expected, prof, restored_app, reuse)
}

fn run_warm(
    pal: &'static KernelPalTable, app: LoadedApp, manifest: JitBootManifest,
    signals: HealSignals, target: &AppTarget, prof: BootProf, seal: Option<[u8; 32]>, code_snap_missed: bool,
) -> bool {
    let up = app.up;
    let front_cached = app.front_cached;
    run_warm_main(pal, up, target, prof, || spawn_app_main(app, target), |frame| {
        if front_cached {
            let signals = HealSignals { compiled: frame.compiled, demand_compiles: frame.demand_compiles, ..signals };
            let task = if heal_due(&signals) { "cache-heal" } else { "tier-heal" };
            let target = target.clone();
            let address = up as usize;
            let heal = std::thread::Builder::new().name(task.into()).spawn(move || {
                set_boot_background(pal);
                heal_warm_cache(address as *mut Unit, &target, manifest, frame.elapsed_ms, signals, seal.as_ref(), code_snap_missed);
            });
            if let Err(e) = heal { println!("[jit-boot] cannot start {task}: {e}"); }
        }
    })
}

#[derive(Default)]
struct HydrateWakeFlags {
    frame1_ready: bool,
    urgent: bool,
    cancelled: bool,
}

#[derive(Default)]
struct HydrateWake {
    flags: Mutex<HydrateWakeFlags>,
    cv: Condvar,
    frame: OnceLock<FirstFrame>,
}

impl HydrateWake {
    fn urgent(&self) {
        self.flags.lock().unwrap_or_else(|e| e.into_inner()).urgent = true;
        self.cv.notify_all();
    }

    fn wait(&self, allow_urgent: bool) -> bool {
        let flags = self.flags.lock().unwrap_or_else(|e| e.into_inner());
        let flags = self.cv.wait_while(flags, |f| !f.cancelled && !f.frame1_ready && !(allow_urgent && f.urgent))
            .unwrap_or_else(|e| e.into_inner());
        flags.frame1_ready || (allow_urgent && flags.urgent)
    }

    fn first_frame(&self, frame: FirstFrame) {
        let _ = self.frame.set(frame);
        self.flags.lock().unwrap_or_else(|e| e.into_inner()).frame1_ready = true;
        self.cv.notify_all();
    }
}

/// Dropping the first-frame callback on a launch failure or early exit also releases the worker.
struct WakeOnExit(Arc<HydrateWake>);

impl Drop for WakeOnExit {
    fn drop(&mut self) {
        let mut flags = self.0.flags.lock().unwrap_or_else(|e| e.into_inner());
        if !flags.frame1_ready {
            flags.cancelled = true;
            self.0.cv.notify_all();
        }
    }
}

fn set_boot_background(pal: &KernelPalTable) {
    use makepad_os_core::abi::{CORE_PREF_LITTLE_ONLY, SCHED_CLASS_BACKGROUND};
    let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
    if pal.version >= 10 {
        (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
    }
}

fn set_hydration_interactive(pal: &KernelPalTable) {
    use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
    let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::INTERACTIVE);
    if pal.version >= 10 {
        (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
    }
}

fn restore_front_for_hydration(
    up: *mut Unit, hydrate: &jit::HydrateGate, inputs: &BootInputs, target: &AppTarget,
    manifest: &JitBootManifest, tree: jit_cache::BootTree, total_slots: usize,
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
        if inputs.current_tree().is_some_and(|t| t.key == tree.key && t.versions == tree.versions) { Ok(()) }
        else { Err("source tree changed during code snapshot hydration".to_string()) }
    };
    progress(100, "JIT 10%");
    check_tree()?;
    let recipe = prepare_app_recipe(target, inputs, manifest, None, &mut BootProf::new())?;
    let recipe_done = Instant::now();
    progress(250, "JIT 25%");
    let (mut prog, tcx, proof) = restore_app_front(inputs, &recipe.pre, &|phase| match phase {
        "crate stores" => progress(280, "JIT 28%"),
        "Program" => progress(380, "JIT 38%"),
        "Tcx" => progress(480, "JIT 48%"),
        "prefix records" => progress(550, "JIT 55%"),
        "definitions" => progress(600, "JIT 60%"),
        _ => {}
    })?;
    let front_done = Instant::now();
    progress(650, "JIT 65%");
    let core = prog.prelude_crate.filter(|&k| (k as usize) < prog.crates.len()).ok_or("missing core crate")?;
    let (provided, cache) = Cache::prepare_hydration_cache(&mut prog, &tcx, core, PathBuf::from(jit_cache::JIT_CACHE_DIR), Some(&proof), recipe.root_crate)?;
    let cache_done = Instant::now();
    progress(900, "JIT 90%");
    check_tree()?;
    // All reads of the front and its .rcs stores were private to this thread.
    unsafe { Unit::attach_hydrated_front(up, prog, tcx, core, provided, cache)?; }
    let done = Instant::now();
    println!("[jit-boot] {}: background hydration complete in {} ms ({total_slots} slots bound; recipe={}ms, front={}ms, cache={}ms, attach={}ms)",
        target.app_id, (done - start).as_millis(), (recipe_done - start).as_millis(), (front_done - recipe_done).as_millis(),
        (cache_done - front_done).as_millis(), (done - cache_done).as_millis());
    Ok(())
}

fn fail_hydration(hydrate: &jit::HydrateGate, app_id: &str, err: String) {
    hydrate.mark_failed(err.clone());
    let path = jit_cache::JIT_CODE_SNAP_PATH;
    let removed = std::fs::remove_file(path);
    let flushed = shim::flush_persistent_cache();
    let cleared = removed.is_ok() || removed.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if cleared && flushed.is_ok() {
        println!("[FAIL] jit-boot: {app_id} background hydration failed ({err}); cleared {path} for next-boot recovery");
    } else {
        println!("[FAIL] jit-boot: {app_id} background hydration failed ({err}); clearing {path}: {removed:?}, flush: {flushed:?}");
    }
}

fn run_warm_code_snap(
    pal: &'static KernelPalTable, snap: jit::LoadedCodeSnap, manifest: JitBootManifest, seal: [u8; 32],
    tree: jit_cache::BootTree, target: &AppTarget, inputs: BootInputs, prof: BootProf,
) -> bool {
    let total_slots = snap.unit.fns.len();
    let prelinked = snap.unit.fns.iter().filter(|f| f.compiled).count();
    let hydrate = snap.unit.hydrate.clone();
    let up = Box::into_raw(snap.unit);
    unsafe { jit::set_runtime_unit(up) };
    println!("[jit-boot] warm code-snap ready ({prelinked}/{total_slots} slots) in {} ms", prof.t0.elapsed().as_millis());

    let wake = Arc::new(HydrateWake::default());
    let urgent_wake = wake.clone();
    hydrate.set_on_urgent(Box::new(move || urgent_wake.urgent()));
    let worker_gate = Arc::downgrade(&hydrate);
    hydrate.set_on_worker_start(Arc::new(move || {
        if let Some(gate) = worker_gate.upgrade() {
            if gate.is_urgent() { set_hydration_interactive(pal); } else { set_boot_background(pal); }
        }
    }));
    let address = up as usize;
    let end_wait = WakeOnExit(wake.clone());
    let worker_gate = hydrate.clone();
    let worker_target = target.clone();
    let hydrate_work = move || {
        let hydrate = worker_gate;
        if !wake.wait(true) {
            hydrate.mark_failed("App exited before its first frame".into());
            return;
        }
        let up = address as *mut Unit;
        let restored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !hydrate.is_urgent() { set_boot_background(pal); }
            restore_front_for_hydration(up, &hydrate, &inputs, &worker_target, &manifest, tree, total_slots)
        })).unwrap_or_else(|_| Err("jit-hydrate panicked during front restore".into()));
        set_boot_background(pal);
        if let Err(err) = restored {
            fail_hydration(&hydrate, worker_target.app_id, err);
            return;
        }
        // The coordinator owns std verification, including its synchronous spawn fallback.
        // An urgent restore may finish before it starts. Only heal a presented, verified boot.
        if !wake.wait(false) || !*STD_VERIFIED.wait() { return; }
        let frame = wake.frame.get().expect("first frame signalled");
        let urgent_miss = hydrate.is_urgent();
        let early_snap = relax_compiler::postframe::live_snapshot();
        let pre_hydration_miss = urgent_miss || frame.demand_compiles > 0 || early_snap.demand_compiles > 0;
        if pre_hydration_miss {
            // Capture the post-hydration burst (e.g. f=50..200 periodic frames) so any miss
            // that woke hydration is sealed into `jit_code_snap.bin` before the next boot.
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        let missed = if pre_hydration_miss {
            let post_snap = relax_compiler::postframe::live_snapshot();
            frame.demand_compiles.max(post_snap.demand_compiles).max(u64::from(urgent_miss))
        } else {
            frame.demand_compiles
        };
        let compiled = if pre_hydration_miss {
            frame.compiled.max(jit::COMPILED_FNS.load(Ordering::Relaxed) as u64)
        } else {
            frame.compiled
        };
        let signals = HealSignals {
            image_rewrite: missed > 0,
            compiled,
            demand_compiles: missed,
            ..HealSignals::default()
        };
        heal_warm_cache(up, &worker_target, manifest, frame.elapsed_ms, signals, Some(&seal), false);
    };
    run_warm_main(pal, up, target, prof, || {
        let thread = std::thread::Builder::new().name("jit-hydrate".into()).stack_size(8 << 20);
        if let Err(e) = thread.spawn(hydrate_work) {
            fail_hydration(&hydrate, target.app_id, format!("Cannot start jit-hydrate: {e}"));
        }
        spawn_app_main_slots(up, target, snap.ctor_slots, snap.main_slot, snap.lang_start_slot)
    }, move |frame| {
        end_wait.0.first_frame(frame);
        drop(end_wait);
    })
}

fn heal_warm_cache(
    up: *mut Unit, target: &AppTarget, mut manifest: JitBootManifest,
    elapsed_ms: u64, signals: HealSignals, seal: Option<&[u8; 32]>, code_snap_missed: bool,
) {
    let manifest_root = Path::new(target.manifest_path);
    let app_id = target.app_id;
    manifest.last_warm_load_ms = elapsed_ms.min(u64::from(u32::MAX)) as u32;
    if heal_due(&signals) {
        wait_for_cache_idle();
        if !ensure_std_verified() { return; }
        match commit_observed_startup_sealed(up, manifest_root, &mut manifest, false, seal) {
            Ok(r) => println!("[jit-boot] {app_id}: warm self-heal committed ({} MiB, {} keys, {} pruned) in {} ms (trigger: compiled={}, demand_compiles={})",
                r.rcs_bytes_after_prune >> 20, r.store_keys_flushed, r.rcs_files_pruned, r.flush_ms, signals.compiled, signals.demand_compiles),
            Err(e) => println!("[jit-boot] {app_id}: warm self-heal commit failed: {e}"),
        }
        return;
    }
    if !wait_for_verified_tier_idle() { return; }
    let upgrades = unsafe { jit::startup_tier_upgrades(up) };
    if upgrades < 16 {
        if let Some(seal) = seal.filter(|_| code_snap_missed) {
            match jit_cache::record_code_snapshot_only(up, manifest_root, seal) {
                Ok(jit::CodeSnapWriteOutcome::Recorded) => println!("[jit-boot] {app_id}: recorded missing or damaged warm code snapshot"),
                Ok(jit::CodeSnapWriteOutcome::Skipped(why)) => println!("[jit-boot] code snapshot skipped: {why}"),
                Err(e) => println!("[jit-boot] code snapshot record failed: {e}"),
            }
        }
        return;
    }
    if relax_compiler::postframe::live_snapshot().o3_done > 0 { manifest.flags |= JIT_FLAG_HAS_O3_AHEAD; }
    match commit_observed_startup_sealed(up, manifest_root, &mut manifest, true, seal) {
        Ok(r) => println!("[jit-boot] {app_id}: tier-heal committed ({} MiB, {} keys, {} pruned) in {} ms ({upgrades} startup tier upgrades)",
            r.rcs_bytes_after_prune >> 20, r.store_keys_flushed, r.rcs_files_pruned, r.flush_ms),
        Err(e) => println!("[jit-boot] {app_id}: tier-heal commit failed: {e}"),
    }
}

#[derive(Clone, Copy)]
struct FirstFrame {
    elapsed_ms: u64,
    demand_compiles: u64,
    compiled: u64,
}

fn run_warm_main(
    pal: &'static KernelPalTable, up: *mut Unit, target: &AppTarget, mut prof: BootProf,
    launch: impl FnOnce() -> AppMain, on_frame: impl FnOnce(FirstFrame),
) -> bool {
    let progress = PROGRESS.get_or_init(|| Arc::new(BootProgressChannel::new()));
    let mut text = [0; STATUS_TEXT_CAP];
    let base = progress.snapshot(&mut text).fns_installed;
    on_app_first_frame(notify_first_frame);
    splash_draw(pal, 420, &format!("Starting {}...", target.display_name), false);
    arm_relax_startup(up, true);
    spawn_shader_cache_writer();
    prof.spawn_at = Some(Instant::now());
    let ran = launch().and_then(|main| {
        const SPIN: [char; 4] = ['|', '/', '-', '\\'];
        let mut tick = 0u32;
        let mut last_p = SPLASH_PERMILLE.load(Ordering::Acquire);
        let mut last_status = format!("Starting {}...", target.display_name);
        while APP_FIRST_FRAME.get().is_none() && !main.is_finished() {
            std::thread::sleep(Duration::from_millis(60));
            tick = tick.wrapping_add(1);
            let hyd = relax_compiler::postframe::hydrate_status();
            let snap = relax_compiler::postframe::live_snapshot();
            let compiled = jit::COMPILED_FNS.load(Ordering::Relaxed);
            let (raw_p, status) = if snap.ui_waiting {
                let s = SPIN[(tick as usize) & 3];
                if let Some(h) = hyd.filter(|h| h.state == jit::HydrateState::Hydrating) {
                    let pct = ((u32::from(h.permille) * 100) / 1000).min(100);
                    let bar = 540u16.saturating_add((h.permille * 38 / 100).min(380));
                    (bar, format!("Loading JIT {pct}% {s}"))
                } else if compiled > 0 {
                    let bar = 920u16.saturating_add(((compiled.min(300) * 60) / 300) as u16);
                    (bar, format!("Compiling UI ({compiled} fns) {s}"))
                } else {
                    (920, format!("Linking JIT {s}"))
                }
            } else if compiled > 0 {
                let s = SPIN[(tick as usize) & 3];
                let bar = 920u16.saturating_add(((compiled.min(300) * 60) / 300) as u16);
                (bar, format!("Preparing {} ({compiled} fns) {s}", target.display_name))
            } else {
                let bar = 420u16.saturating_add((tick * 4).min(120) as u16);
                (bar, format!("Starting {}...", target.display_name))
            };
            let p = last_p.max(raw_p).min(980);
            if p != last_p || status != last_status {
                splash_draw(pal, p, &status, false);
                last_p = p;
                last_status = status;
            }
        }
        let verifier = if APP_FIRST_FRAME.get().is_some() {
            on_frame(finish_first_frame(target, prof, progress, base));
            if STD_VERIFIED.get().is_some() { None } else {
                std::thread::Builder::new().name("std-verify".into()).spawn(move || {
                    use makepad_os_core::abi::{CORE_PREF_LITTLE_ONLY, SCHED_CLASS_BACKGROUND};
                    if pal.version >= 10 {
                        (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
                    }
                    verify_warm_std(pal)
                }).ok()
            }
        } else {
            drop(on_frame);
            None
        };
        // If spawning failed or the app exited before presenting, still run the check once.
        let synchronous_ok = verifier.is_some() || verify_warm_std(pal);
        let result = main.join().unwrap_or_else(|_| Err("App thread panicked".into()));
        if !synchronous_ok || verifier.is_some_and(|job| !job.join().unwrap_or(false)) {
            return Err("Standard library digest check failed".into());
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

/// Release startup compilation outside the display callback. Return the frame's
/// elapsed milliseconds, demand count, and compiled count from its telemetry snapshot.
fn finish_first_frame(target: &AppTarget, mut prof: BootProf, progress: &BootProgressChannel, base: u32) -> FirstFrame {
    jit::relax_first_present();
    if let Some(pal) = BOOT_PAL.get().filter(|p| p.version >= 10) {
        use makepad_os_core::abi::{CORE_PREF_ANY, SCHED_CLASS_NORMAL};
        // Release boot-time BIG-core pinning on coordinator & owner so UI owns the A72 cores cleanly.
        (pal.thread_set_sched)(SCHED_CLASS_NORMAL, CORE_PREF_ANY);
        owner::call(owner::Class::Program, || {
            (pal.thread_set_sched)(SCHED_CLASS_NORMAL, CORE_PREF_ANY);
        });
    }
    let frame = *APP_FIRST_FRAME.get().expect("frame signalled");
    let elapsed = frame.duration_since(prof.t0).as_millis() as u64;
    prof.spawn_to_first_frame_ms = frame.duration_since(prof.spawn_at.expect("app spawned")).as_millis() as u64;
    println!("[boot-prof] jit-phases: bring_up={}ms prepare_relax={}ms host_abi={}ms probe={}ms code_snap={}ms unit_graph={}ms ug_load={}ms check_provided={}ms build_scripts={}ms substitutes={}ms recipe={}ms restore_front={}ms unit_setup={}ms cache_open={}ms manifest={}ms prelink={}ms run_warm={}ms total={elapsed}ms",
        prof.bring_up_ms, prof.prepare_relax_ms, prof.host_abi_ms, prof.probe_ms, prof.code_snap_ms, prof.unit_graph_ms, prof.unitgraph_load_ms,
        prof.check_provided_ms, prof.build_scripts_ms, prof.substitutes_ms, prof.recipe_ms, prof.restore_front_ms,
        prof.unit_setup_ms, prof.cache_open_ms, prof.load_manifest_ms, prof.prelink_ms, prof.spawn_to_first_frame_ms);
    let snap = relax_compiler::postframe::live_snapshot();
    let compiled = jit::COMPILED_FNS.load(Ordering::Relaxed) as u64;
    println!("[boot-prof] jit-warm: ui_wait_ns={} owner_wait_ns={} installed={} compiled={} demand_compiles={} o2_done={} o2_queued={} o2_active={} o3_done={} o3_queued={} o3_active={} {}",
        snap.ui_wait_ns, snap.owner_wait_ns, snap.installed_fns, compiled, snap.demand_compiles,
        snap.o2_done, snap.o2_queued, snap.o2_active, snap.o3_done, snap.o3_queued, snap.o3_active, jit::boot_compile_prof_summary());
    println!("{}", shim::format_boot_io_prof("first-frame"));
    #[cfg(target_arch = "aarch64")]
    println!("{}", makepad_os_jit_host::hal_mali::boot_prof_summary());
    let installed = progress.snapshot(&mut [0; STATUS_TEXT_CAP]).fns_installed.saturating_sub(base);
    println!("[jit-boot] {} first frame {elapsed} ms after the probe began ({installed} fns installed)", target.app_id);
    FirstFrame { elapsed_ms: elapsed, demand_compiles: snap.demand_compiles, compiled }
}

/// A partial prelink goes through lazy startup with the same live unit.
fn prelink_warm(app: &LoadedApp) -> Option<HealSignals> {
    // SAFETY: the unit lives until power-off and the app has not started yet.
    let report = unsafe { jit::prelink_startup_report(app.up) };
    let (entry_ready, manifest_missing) = owner::call(owner::Class::Program, || {
        let unit = unsafe { &*app.up };
        (unit.fns[app.main_slot as usize].compiled, unit.cache.as_ref().map_or(0, |c| c.manifest_missing as u64))
    });
    let complete = report.has_startup_image && report.prelinked > 0 && entry_ready
        && report.stats.is_some_and(|s| s.packs_rejected == 0 && s.prelink_changed == 0 && s.prelink_failed == 0);
    if !complete {
        println!("[jit-boot] incomplete startup image ({} slots prelinked); compiling with the boot screen", report.prelinked);
    }
    // Failed or changed prelinks already take the cold commit path. Relax keeps its
    // seeded and uncalled slot counts private. The demand count is sampled at first frame.
    complete.then_some(HealSignals { image_rewrite: report.image_rewrite, manifest_missing, ..HealSignals::default() })
}

fn wait_for_verified_tier_idle() -> bool {
    let start = Instant::now();
    let mut idle = None;
    while start.elapsed() < Duration::from_secs(60) {
        match STD_VERIFIED.get() {
            Some(false) => return false,
            Some(true) if !jit::tier_queue_busy() => {
                if idle.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(3) { return true; }
            }
            _ => idle = None,
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

fn wait_for_cache_idle() {
    let start = Instant::now();
    std::thread::sleep(Duration::from_millis(2_500));
    while relax_compiler::postframe::ui_idle_ns() < 1_000_000_000 && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn commit_observed_startup_sealed(
    up: *mut Unit, manifest_root: &Path, manifest: &mut JitBootManifest, force_image: bool, seal: Option<&[u8; 32]>,
) -> Result<jit_cache::FlushReport, String> {
    use relax_compiler::{borrowck::lazy, cache::warm_count};
    let start = Instant::now();
    let records = || warm_count::get(warm_count::RECORDS_WAITING);
    // Let Relax's startup worker encode its batches. A live app can keep adding
    // work, and a short tail can stay below the worker's automatic drain threshold.
    while start.elapsed() < Duration::from_millis(2_500)
        && (records() != 0 || lazy::queued() != 0 || lazy::running().is_some())
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    jit::sweep_verdicts();
    // The embedded unit has no cmd_run monitor to transfer completed verdicts.
    let verdicts = owner::call(owner::Class::Program, || {
        // SAFETY: this live unit's cache is accessed exclusively on its owner.
        let cache = unsafe { (&mut *up).cache.as_mut() }.ok_or("no disk cache attached")?;
        let verdicts = lazy::take_verdict_keys();
        let count = verdicts.len();
        for (key, verdict) in verdicts { cache.record_borrowck(key, verdict); }
        Ok::<_, String>(count)
    })?;
    let pending = records();
    // Do NOT call `jit::flush_disk_cache` here: `flush()` clears `c.pending_keys` without
    // reopening the stores it just wrote, which would blind `record_manifest` inside
    // `commit_boot_cache` (`record_startup_and_flush` calls `flush_cache_records()` BEFORE
    // `record_manifest` and `c.flush()` AFTER).
    if start.elapsed() > Duration::from_millis(500) {
        println!("[jit-boot] cache drain took {} ms ({verdicts} verdicts, {pending} residual records, {} checks still queued)",
            start.elapsed().as_millis(), lazy::queued());
    }
    let budget = auto_cache_budget_bytes(shim::store_free_bytes());
    jit_cache::commit_boot_cache_with_snap(up, manifest_root, manifest, budget, force_image, seal)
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
    inputs: BootInputs,
    mut manifest: JitBootManifest,
    mut prof: BootProf,
    restored_app: Option<LoadedApp>,
    reuse_rcs_stores: bool,
) -> bool {
    if !ensure_std_verified() {
        splash_fail(pal, "Standard library digest check failed");
        return false;
    }
    if !reuse_rcs_stores {
        let _ = std::fs::remove_dir_all(jit_cache::JIT_CACHE_DIR);
    }
    let t0 = prof.t0;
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
                    None => load_app(&app_target, &inputs, &manifest, Some(&sup_progress), &mut prof)?,
                };
                sup_progress.set_stage(BootStage::CompileCrates, 0, 1, "");
                arm_relax_startup(app.up, false);
                prof.spawn_at = Some(Instant::now());
                let main = spawn_app_main(app.clone(), &app_target)?;
                let _ = app_tx.send(Ok((app, prof, inputs)));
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
        if APP_FIRST_FRAME.get().is_some() {
            break;
        }
        if app_exited.load(Ordering::Acquire) {
            if APP_FIRST_FRAME.get().is_some() {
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
    let (app, prof, inputs) = match loaded_app {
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

    let first_frame_ms = finish_first_frame(target, prof, &progress, base_fns).elapsed_ms;

    // the caches, behind the running app
    let manifest_root = PathBuf::from(target.manifest_path);
    let app_id = target.app_id;
    let _ = std::thread::Builder::new().name("cache-flush".into()).spawn(move || {
        let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        manifest.last_cold_compile_ms = first_frame_ms.min(u64::from(u32::MAX)) as u32;
        manifest.flags &= !JIT_FLAG_HAS_O3_AHEAD;
        // (the whole LoadedApp moves in: it is Send, its raw pointer field alone is not)
        let app = app;
        if !app.front_cached {
            println!("[jit-boot] {app_id}: front image unavailable ({}); skipping boot manifest commit",
                app.front_failure_reason.as_deref().unwrap_or("unknown"));
            flush_shader_cache();
            return;
        }
        wait_for_cache_idle();
        let seal = inputs.current_tree().map(|tree|
            jit_cache::code_snap_seal_hash(&tree.key, &manifest, &relax_compiler::codegen_id::target_tag()));
        match commit_observed_startup_sealed(app.up, &manifest_root, &mut manifest, false, seal.as_ref()) {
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

#[derive(Clone, Copy, Debug, Default)]
struct HealSignals {
    image_rewrite: bool,
    compiled: u64,
    demand_compiles: u64,
    manifest_missing: u64,
    seeded_startup: u64,
    not_called_at_present: u64,
}

const HEAL_DEMAND_MIN: u64 = 8;
const HEAL_REWRITE_MIN: u64 = 32;

fn heal_due(s: &HealSignals) -> bool {
    s.image_rewrite || s.compiled > 0
        || s.demand_compiles >= HEAL_DEMAND_MIN
        || s.manifest_missing > 0
        || s.seeded_startup > 0
        || s.not_called_at_present > HEAL_REWRITE_MIN
}

#[test]
fn heal_due_only_on_misses() {
    let clean = HealSignals::default();
    assert!(!heal_due(&clean));
    assert!(!heal_due(&HealSignals { demand_compiles: 7, ..clean }));
    assert!(!heal_due(&HealSignals { not_called_at_present: 32, ..clean }));
    for miss in [
        HealSignals { compiled: 1, ..clean },
        HealSignals { image_rewrite: true, ..clean },
        HealSignals { demand_compiles: 8, ..clean },
        HealSignals { manifest_missing: 1, ..clean },
        HealSignals { seeded_startup: 1, ..clean },
        HealSignals { not_called_at_present: 33, ..clean },
    ] {
        assert!(heal_due(&miss), "{miss:?}");
    }
}
