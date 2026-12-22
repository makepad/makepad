#[cfg(not(test))]
use super::*;

#[cfg(not(test))]
/// One boot's GPU marks on the PAL monotonic clock, absolute ns: 0 for a step not reached or
/// a backend that keeps it to its own `report_profile` line.
#[derive(Clone, Copy, Default)]
pub(super) struct GpuMarks {
    pub open_begin_ns: u64,
    pub open_end_ns: u64,
    pub app_gpu_ns: u64,
    pub first_submit_ns: u64,
}

#[cfg(not(test))]
pub(super) trait BoardGpuHost: Sync {
    /// The resident's first touch of the boot framebuffer, before its splash heartbeat starts.
    fn first_light(&self, _pal: &'static KernelPalTable) {}
    fn bring_up(&self, pal: &'static KernelPalTable, target: &AppTarget) -> Result<(), String>;
    fn first_frame(&self, cb: fn(u64));
    fn start_shader_writer(&self) {}
    fn ui_busy(&self) -> fn() -> bool { || false }
    fn configure_jit(&self, _tuning: &O3RuntimeTuning) {}
    fn begin_profile(&self, _pal: &'static KernelPalTable) {}
    fn app_enter(&self, _pal: &'static KernelPalTable) {}
    fn report_profile(&self) {}
    fn marks(&self) -> GpuMarks { GpuMarks::default() }
    /// The app's first frame went to the GPU.
    fn first_submit_done(&self) -> bool { false }
    /// The app reached its GPU: Mali opens the device for it; on AGX the host opened the device
    /// at bring-up, so the app's first queued GPU work marks it.
    fn gpu_open_done(&self) -> bool { false }
    /// A board whose GPU can show a desktop (the WM) on a head of its own beside the boot app
    /// answers with the check the host makes once the boot app has settled: why the desktop
    /// should start, if it should.
    fn desktop_beside(&self) -> Option<fn() -> Option<&'static str>> { None }
}

#[cfg(not(test))]
pub(super) fn select(target: &AppTarget) -> Result<&'static dyn BoardGpuHost, String> {
    // Board selection precedes both cold crate loading and warm restore.
    let read = || jit_cache::source_versions(*BOOT_PAL.get()?);
    relax_compiler::domain::set_source_versions(read);
    relax_compiler::resolve::set_source_fence(&shim::SOURCE_ROOTS, read);
    match (target.hal_backend, target.shader_dialect) {
        (backend_id::HEADLESS, dialect::NONE) => Ok(&Headless),
        #[cfg(all(target_arch = "aarch64", feature = "gpu-apple-agx"))]
        (backend_id::AGX, dialect::AGX) => Ok(&Agx),
        #[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
        (backend_id::MALI, dialect::MIDGARD) => Ok(&Mali),
        #[cfg(target_arch = "x86_64")]
        (backend_id::NVCHANNEL, dialect::SASS) => Ok(&Nvidia),
        _ => Err(format!("{} needs backend {} / dialect {}, unavailable in this image", target.app_id, target.hal_backend, target.shader_dialect)),
    }
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", any(feature = "gpu-apple-agx", feature = "gpu-mali"))))]
#[cfg(not(test))]
use makepad_os_jit_host::desktop;
#[cfg(not(test))]
struct Headless;

#[cfg(not(test))]
impl BoardGpuHost for Headless {
    fn bring_up(&self, pal: &'static KernelPalTable, _target: &AppTarget) -> Result<(), String> {
        // A VM with a VirtIO GPU runs its backend, which answers as headless too.
        let backend = makepad_os_jit_host::hal_virtio_gpu::register(pal).unwrap_or(backend_id::HEADLESS);
        let info = makepad_hal::Hal::global().open_host(&makepad_hal::OpenReq {
            backend, ..Default::default()
        });
        if info.backend != backend_id::HEADLESS {
            return Err("Cannot start the headless HAL backend".into());
        }
        #[cfg(any(target_arch = "x86_64", feature = "gpu-apple-agx"))]
        if let Err(e) = crate::net_bridge::init(pal) {
            println!("[jit-boot] headless net bridge skipped: {e}");
        }
        let _ = pal;
        std::env::set_var("MAKEPAD_HAL_BACKEND", "headless");
        std::env::set_var("HOME", "/tmp");
        std::env::set_var("MAKEPAD_WM_ROOT", "/src");
        Ok(())
    }

    fn first_frame(&self, cb: fn(u64)) {
        // Only the backend that was opened ever calls its own.
        makepad_hal::on_headless_first_frame_callback(cb);
        makepad_os_jit_host::hal_virtio_gpu::on_app_first_frame_callback(cb);
    }
}

#[cfg(all(target_arch = "aarch64", feature = "gpu-apple-agx"))]
struct Agx;

#[cfg(all(target_arch = "aarch64", feature = "gpu-apple-agx"))]
impl BoardGpuHost for Agx {
    fn first_light(&self, pal: &'static KernelPalTable) {
        with_pal_fb(pal, |fb, info| {
            // An older embedded kernel may have left its previous artwork on fb0.
            let fmt = PixelFormat::from_u32(info.format);
            if fb[0] != boot_splash::pack_pixel(fmt, boot_splash::COLOR_BG) {
                boot_splash::draw_sky(fb, info);
                boot_splash::update_bar(fb, info, boot_splash::milestone::RUNTIME, "Starting MakepadOS...", false);
            }
            boot_splash::reveal_logo(fb, info, boot_splash::logo_brightness(0));
        });
    }

    fn bring_up(&self, pal: &'static KernelPalTable, _target: &AppTarget) -> Result<(), String> {
        makepad_os_jit_host::apple_bridge::init_apple_agx(pal)?;
        // Open the permanent host session now. The desktop reuses this device
        // and remains the first non-host session to own input and scanout.
        let info = makepad_hal::Hal::global().open_host(&makepad_hal::OpenReq {
            backend: backend_id::AGX, ..Default::default()
        });
        if info.backend != backend_id::AGX {
            return Err("Cannot start the Apple GPU".into());
        }
        crate::net_bridge::init(pal)?;
        if let Err(e) = crate::host_net::start(pal) {
            println!("[jit-boot] host-net not started: {e}");
        }
        std::env::set_var("HOME", "/tmp");
        desktop::configure();
        if std::env::var_os("MAKEPAD_DISPLAY_HZ").is_none()
            && makepad_os_jit_host::hwenc_bridge::caps().is_some()
            && std::env::var_os("MAKEPAD_WM_DESK_LINK_CONF").is_some()
        {
            makepad_os_jit_host::hal_agx::set_display_period_ns(8_333_333);
        }
        Ok(())
    }

    fn first_frame(&self, cb: fn(u64)) {
        makepad_os_jit_host::hal_agx::on_app_pre_first_frame_callback(pre_present_first_frame);
        makepad_os_jit_host::hal_agx::on_app_first_frame_callback(cb);
    }
    fn start_shader_writer(&self) { makepad_os_jit_host::hal_agx::start_shader_writer(); }
    fn ui_busy(&self) -> fn() -> bool { makepad_os_jit_host::hal_agx::is_ui_busy }
    fn configure_jit(&self, tuning: &O3RuntimeTuning) {
        println!(
            "[jit-boot] Apple Silicon O3 tuning: workers={} ahead_o3={} max_code={} MiB start_delay={} ms demand_quiet={} ms",
            tuning.baseline_workers,
            tuning.ahead_o3_enabled,
            tuning.baseline_budget(super::pal_free_ram_bytes()) >> 20,
            tuning.start_delay_ns / 1_000_000,
            tuning.demand_quiet_ns / 1_000_000,
        );
    }
    fn begin_profile(&self, _pal: &'static KernelPalTable) { makepad_os_jit_host::hal_agx::begin_boot_prof(); }
    fn app_enter(&self, _pal: &'static KernelPalTable) { makepad_os_jit_host::hal_agx::boot_app_enter(); }
    fn report_profile(&self) { println!("{}", makepad_os_jit_host::hal_agx::boot_prof_summary()); }
    fn marks(&self) -> GpuMarks {
        let m = makepad_os_jit_host::hal_agx::boot_marks();
        GpuMarks { open_begin_ns: m.open_begin_ns, open_end_ns: m.open_end_ns, app_gpu_ns: m.app_gpu_ns, first_submit_ns: m.first_submit_ns }
    }
    fn first_submit_done(&self) -> bool { makepad_os_jit_host::hal_agx::boot_first_submit_done() }
    fn gpu_open_done(&self) -> bool { makepad_os_jit_host::hal_agx::boot_app_gpu_done() }
}

#[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
struct Mali;

#[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
impl BoardGpuHost for Mali {
    fn bring_up(&self, pal: &'static KernelPalTable, _target: &AppTarget) -> Result<(), String> {
        makepad_os_jit_host::init_mali_and_dho900(pal);
        // The scope keeps measuring without a network.
        if let Err(e) = crate::net_bridge::init(pal) {
            println!("[jit-boot] net bridge skipped: {e}");
        }
        if let Err(e) = crate::host_net::start(pal) {
            println!("[jit-boot] host-net not started: {e}");
        }
        // A WM launched beside the scope takes the desktop head (HDMI-A-1 or the virtual
        // display Desk Link streams); its viewers' input and screen stay its own. (HOME is
        // /tmp since `init_mali_and_dho900`.)
        desktop::configure();
        makepad_os_jit_host::set_input_inject_hook(|event_type, code, value| {
            let base = relax_compiler::domain::relax_domain_base();
            if makepad_os_jit_host::wm_authority::is_caller(base, relax_compiler::domain::default_base()) {
                makepad_os_jit_host::hal_mali::inject_remote_input(event_type, code, value);
            }
        });
        makepad_os_jit_host::mali_video_bridge::register(pal);
        Ok(())
    }

    fn desktop_beside(&self) -> Option<fn() -> Option<&'static str>> {
        // Desk Link streams the desktop with no monitor (the virtual display); HDMI-A-1 shows it.
        Some(|| if desktop::desk_link_enabled() {
            Some("Desk Link is on")
        } else {
            makepad_os_jit_host::hal_mali::hdmi_connected().then_some("a monitor is on HDMI-A-1")
        })
    }

    fn first_frame(&self, cb: fn(u64)) {
        makepad_os_jit_host::hal_mali::on_app_pre_first_frame_callback(pre_present_first_frame);
        makepad_os_jit_host::hal_mali::on_app_first_frame_callback(cb);
    }
    fn start_shader_writer(&self) { makepad_os_jit_host::hal_mali::start_shader_writer(); }
    fn ui_busy(&self) -> fn() -> bool { makepad_os_jit_host::perf_telemetry::is_ui_busy }
    fn configure_jit(&self, _tuning: &O3RuntimeTuning) {
        use makepad_os_core::jit_hud::HudMode;
        use makepad_os_jit_host::{hal_mali, perf_telemetry};

        perf_telemetry::set_jit_enabled(true);
        hal_mali::set_jit_hud_probe(probe_relax_jit_hud);
        hal_mali::set_hud_mode(if std::env::var_os("MAKEPAD_SHOW_FPS").is_some() {
            HudMode::AlwaysLive
        } else {
            HudMode::AutoHide
        });
        relax_compiler::postframe::on_ui_wait(hal_mali::wake_jit_hud);
    }
    fn begin_profile(&self, pal: &'static KernelPalTable) { makepad_os_jit_host::hal_mali::begin_boot_prof(pal); }
    fn app_enter(&self, pal: &'static KernelPalTable) { makepad_os_jit_host::hal_mali::boot_app_enter(pal); }
    fn report_profile(&self) { println!("{}", makepad_os_jit_host::hal_mali::boot_prof_summary()); }
    fn first_submit_done(&self) -> bool { makepad_os_jit_host::hal_mali::boot_first_submit_done() }
    fn gpu_open_done(&self) -> bool { makepad_os_jit_host::hal_mali::boot_mali_open_done() }
}

#[cfg(all(not(test), target_arch = "x86_64"))]
struct Nvidia;

#[cfg(all(not(test), target_arch = "x86_64"))]
static LAST_UI_INPUT_NS: AtomicU64 = AtomicU64::new(0);

/// The desktop receives Desk Link input before routing it to the focused child.
#[cfg(all(not(test), target_arch = "x86_64"))]
pub fn note_ui_input() {
    record_input(clock_ns().max(1));
}

#[cfg(all(not(test), target_arch = "x86_64"))]
fn record_input(now: u64) {
    if LAST_UI_INPUT_NS.fetch_max(now, Ordering::Relaxed) >= now { return }
    #[cfg(feature = "gpu-pci")]
    if let Some(registry) = crate::GPU_REGISTRY.get() {
        registry.notify_compositor_motion(now, 0);
    }
}

#[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
mod pci {
    use crate::nv_bridge::{self, PalNvTransport};
    use makepad_os_jit_host::{
        display_mgr::{NvDisplayAccess, NvDisplayDriver},
        gpu_bridge::{BridgeGpu, NvBridgeGpu},
        gpu_mgr::Resident,
        topology::{GpuId, GpuIdentity},
    };
    use makepad_os_nv::{FirmwareMode, NvDevice, NvTransport};

    struct BootDisplay;

    impl NvDisplayAccess for BootDisplay {
        type Transport = PalNvTransport;

        fn with_device<R>(&mut self, f: impl FnOnce(&mut NvDevice<'_, PalNvTransport>) -> R) -> Option<R> {
            nv_bridge::compute::try_primary(|device| Ok(f(device))).ok().flatten()
        }

        fn transport(&self) -> Option<&'static dyn NvTransport> {
            nv_bridge::transport().map(|tx| tx as _)
        }
    }

    fn visit(id: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        let Some(transport) = nv_bridge::transport() else { return };
        let _ = nv_bridge::compute::try_primary(|device| {
            f(&mut NvBridgeGpu { id, device, transport });
            Ok(())
        });
    }

    impl Resident for crate::hal_nv::Direct3dChannel {
        fn describe(&self, identity: &mut GpuIdentity) {
            if let Some(adapter) = crate::GPU_REGISTRY.get().and_then(|r| r.primary_nvidia()) {
                if adapter.identity.id == identity.id { *identity = adapter.live_identity().clone() }
            }
        }

        fn visit(&mut self, gpu: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
            if crate::GPU_REGISTRY.get().and_then(|r| r.primary_nvidia()).is_some_and(|a| a.identity.id == gpu) {
                visit(gpu, f);
            }
        }
    }

    pub(super) fn bind() -> Result<(), String> {
        let Some(registry) = crate::GPU_REGISTRY.get() else { return Ok(()) };
        let Some(adapter) = registry.primary_nvidia() else { return Ok(()) };
        let id = adapter.identity.id;
        nv_bridge::compute::try_primary(|dev| Ok(adapter.bind_nvidia(dev, visit)))
            .map_err(|e| e.to_string())?.ok_or("boot GPU busy during registration")??;
        makepad_os_jit_host::hwenc_bridge::set_scanout_gpu(id);
        let mode = nv_bridge::bridge().as_ref().and_then(|s| s.screen_mode());
        if let Some((w, h, format)) = mode {
            let mut displays = registry.displays.lock().map_err(|_| "display manager poisoned")?;
            displays.add_driver(NvDisplayDriver::alongside_primary(id, FirmwareMode { w, h, format }, BootDisplay));
            displays.reconcile();
        }
        Ok(())
    }
}

#[cfg(all(not(test), target_arch = "x86_64"))]
impl BoardGpuHost for Nvidia {
    fn bring_up(&self, pal: &'static KernelPalTable, target: &AppTarget) -> Result<(), String> {
        #[cfg(feature = "cpu-gop")]
        let software = pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0;
        #[cfg(not(feature = "cpu-gop"))]
        let software = false;
        if software {
            #[cfg(feature = "cpu-gop")]
            {
                std::env::set_var("MAKEPAD_ROOT", "/src");
                if target.app_id == "makepad-sandbox" {
                    let game = "/src/apps/commercial/sandbox/resources/games/race/game.splash";
                    if !Path::new(game).is_file() {
                        return Err(format!("missing Sandbox game {game}"));
                    }
                    std::env::set_var("SANDBOX_GAME", game);
                    std::env::set_var("SANDBOX_ASSET_DISCOVER", "0");
                    std::env::set_var("SANDBOX_ASSET_EMBED", "never");
                    std::env::set_var("SANDBOX_HOME", "/tmp/sandbox");
                    std::env::set_var("SANDBOX_ASSET_CACHE", "/tmp/sandbox/session");
                    std::env::set_var("SANDBOX_GRAPHICS", "low");
                    std::env::set_var("SANDBOX_RENDER_SCALE", "0.5");
                }
                // Every shaded sample executes on the CPU in this boot mode.
                std::env::set_var("MAKEPAD_WINDOW", "1360x860@0.25");
                crate::nv_bridge::boot_cpu_gop(pal)?;
            }
        } else {
            crate::nv_bridge::boot_display(pal)?;
            crate::nv_bridge::register_hwenc_provider();
            #[cfg(feature = "gpu-pci")]
            pci::bind()?;
            if target.app_id == "makepad-wm" && pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0 {
                desktop::configure();
                makepad_os_jit_host::set_input_inject_hook(|event_type, code, value| {
                    // The resident WM runs in the unit's own static block.
                    // Launched apps have separate domain blocks.
                    let base = relax_compiler::domain::relax_domain_base();
                    if base != 0 && base == relax_compiler::domain::default_base() {
                        use makepad_os_wm::input::{EV_ABS, EV_KEY, EV_REL};
                        if matches!(event_type, EV_ABS | EV_KEY | EV_REL) {
                            note_ui_input();
                        }
                        crate::hal_nv::inject_desktop(event_type, code, value);
                    }
                });
            }
        }
        crate::hal_nv::Direct3dChannel::register_global();
        SASS_CACHE.get_or_init(|| Arc::new(makepad_os_nv_sass::NvSassShaderCache::in_memory(
            sass::ABI, sass::ARCH,
        )));
        makepad_platform::makepad_script::shader_compile::register_global_draw_dialect(
            dialect::SASS, if software { compile_sass_cached } else { sass::compile },
        );
        crate::net_bridge::init(pal)?;
        match crate::host_net::start(pal) {
            Ok(true) => {
                #[cfg(feature = "cpu-gop")]
                if software {
                    if let Err(e) = crate::gop_desklink::start(pal) {
                        eprintln!("[desklink] unavailable: {e}");
                    }
                }
            }
            Ok(false) => {}
            Err(e) => eprintln!("[host-net] unavailable: {e}"),
        }
        std::env::set_var("MAKEPAD_HAL_BACKEND", "nvchannel");
        std::env::set_var("HOME", "/tmp");
        Ok(())
    }

    fn first_frame(&self, cb: fn(u64)) { crate::hal_nv::on_app_first_frame_callback(cb); }
    fn ui_busy(&self) -> fn() -> bool {
        // Initialize the shared frame counters before workers start probing.
        let _ = makepad_os_jit_host::perf_telemetry::global_telemetry();
        || {
            const QUIET_NS: u64 = 1_500_000_000;
            let device = makepad_hal::user_input::last().map_or(0, |event| event.at_ns);
            let last = LAST_UI_INPUT_NS.load(Ordering::Relaxed);
            if device > last { record_input(device) }
            let latest = last.max(device);
            (latest != 0 && clock_ns().saturating_sub(latest) < QUIET_NS)
                || makepad_os_jit_host::perf_telemetry::is_ui_busy()
                || relax_compiler::postframe::ui_idle_ns() < QUIET_NS
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod sass {
    use makepad_os_nv_sass::shader_cache::compute_shader_cache_key;
    use makepad_shader::{shader_ir::IrModule, shader_output::ShaderOutput, shader_types::ShaderTypes};
    use std::path::Path;

    pub(super) const ABI: u32 = ((makepad_os_nv::gfx_bin::MKPGFX_VERSION as u32) << 16)
        | makepad_os_nv_sass::NV_SASS_COMPILER_ABI;
    pub(super) const ARCH: u32 = makepad_os_nv::kernel_bin::MKPSASS_ARCH_SM120 as u32;

    // 1024 store slots of at most 64 KiB each, across *all* ABIs. A collision, a
    // torn record or a larger shader costs a compile. No boot-time directory walk.
    const SLOTS: usize = 1024;
    const MAX_RECORD: usize = 64 << 10;
    const MAGIC: &[u8; 8] = b"MKPSASC1";
    static WRITERS: [std::sync::Mutex<()>; SLOTS] = [const { std::sync::Mutex::new(()) }; SLOTS];

    fn disk_entry(root: &Path, key: [u8; 32], validate: impl FnOnce(&[u8]) -> bool,
        compile: impl FnOnce() -> Result<Vec<u8>, String>) -> Result<Vec<u8>, String>
    {
        use makepad_os_core::sha512::Sha512;
        use std::io::Read;
        let slot = usize::from(u16::from_le_bytes([key[0], key[1]])) % SLOTS;
        let path = root.join(format!("{slot:03x}"));
        let mut record = Vec::new();
        if let Ok(file) = std::fs::File::open(&path) {
            if let Ok(104..=MAX_RECORD) = file.take((MAX_RECORD + 1) as u64).read_to_end(&mut record) {
                let end = record.len() - 64;
                if &record[..8] == MAGIC && record[8..40] == key
                    && Sha512::digest(&record[..end]) == record[end..] && validate(&record[40..end]) {
                    record.truncate(end);
                    record.drain(..40);
                    return Ok(record);
                }
            }
        }
        let bytes = compile()?;
        if bytes.len() <= MAX_RECORD - 104 {
            // The store publishes a transient .tmp on rename. A concurrent
            // compiler filling this slot must never delay the current draw.
            let Ok(_writer) = WRITERS[slot].try_lock() else { return Ok(bytes) };
            record.clear();
            record.extend_from_slice(MAGIC);
            record.extend_from_slice(&key);
            record.extend_from_slice(&bytes);
            record.extend_from_slice(&Sha512::digest(&record));
            let tmp = path.with_extension("tmp");
            let publish = std::fs::create_dir_all(root)
                .and_then(|_| std::fs::write(&tmp, record))
                .and_then(|_| std::fs::rename(&tmp, path));
            if let Err(e) = publish {
                let _ = std::fs::remove_file(tmp);
                eprintln!("[jit-boot] SASS cache write failed: {e}");
            }
        }
        Ok(bytes)
    }

    #[cfg(not(test))]
    pub(super) fn compile(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes)
        -> Result<Vec<u8>, String>
    {
        use makepad_os_nv::gfx_bin::NvDrawBinary;
        // Only a cold process memo lookup touches the persistent store. A hit
        // passes the same binary validation as an upload through the channel.
        super::SASS_CACHE.get().expect("registered SASS compiler").compile_or_lookup(output, ir, types, |o, ir, t| {
            let key = compute_shader_cache_key(ABI, ARCH, o, ir, t);
            disk_entry(Path::new("/cache/nv_sass"), key, |b| NvDrawBinary::decode(b).is_ok(),
                || NvDrawBinary::compile_dialect(o, ir, t))
        }).inspect_err(|err| println!("[jit-boot] SASS shader refused: {err}"))
    }

    #[test]
    fn cold_memo_reads_the_store_and_rejects_stale_or_corrupt_entries() {
        use makepad_shader::{shader_ids::ShaderTypeId, shader_schema::ShaderTypeData};
        struct Empty;
        impl ShaderTypes for Empty {
            fn type_data(&self, _: ShaderTypeId) -> &ShaderTypeData { unreachable!() }
        }
        let root = std::env::temp_dir().join(format!("nv-sass-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let calls = std::cell::Cell::new(0);
        let load = |abi, arch| {
            let memo = makepad_os_nv_sass::NvSassShaderCache::in_memory(abi, arch);
            memo.compile_or_lookup(&ShaderOutput::default(), &mut IrModule::default(), &Empty, |o, ir, t| {
                disk_entry(&root, compute_shader_cache_key(abi, arch, o, ir, t), |_| true, || {
                    calls.set(calls.get() + 1);
                    Ok(vec![calls.get()])
                })
            }).unwrap()
        };
        assert_eq!(load(ABI, ARCH), [1]);
        assert_eq!(load(ABI, ARCH), [1]);
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            let mut record = std::fs::read(&path).unwrap();
            record[40] ^= 1;
            std::fs::write(path, record).unwrap();
        }
        assert_eq!(load(ABI, ARCH), [2]);
        assert_eq!(load(ABI + 1, ARCH), [3]);
        assert_eq!(load(ABI + 1, ARCH + 1), [4]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
