use crate::{dho900_bridge, hal_mali, perf_telemetry, std_shim, KernelPalTable};
use hal_mali::{LiveMaliBackend, SHADER_CACHE};
use makepad_hal::{dialect, Hal};
use makepad_os_mali_midgard::{binary::COMPILER_ABI_VERSION, shader_cache::MidgardShaderCache};
use makepad_shader::{shader_ir::IrModule, shader_output::ShaderOutput, shader_types::ShaderTypes};
use makepad_platform::makepad_script::shader_compile::register_global_draw_dialect;
use std::io::Write;
use std::sync::Once;

static MALI_REGISTERED: Once = Once::new();

/// The first compiler or writer joins an in-flight open through the same OnceLock.
/// If the worker could not start, the first user opens the cache itself.
pub fn shader_cache() -> &'static MidgardShaderCache {
    SHADER_CACHE.get_or_init(|| MidgardShaderCache::open(
        COMPILER_ABI_VERSION, makepad_os_mali::GPU_ID_T860_R2P0,
        std::path::Path::new("/cache/mali_midgard"),
    ))
}

fn compile_midgard_cached(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
    let cache = shader_cache();
    if !hal_mali::profiling_shaders() { return cache.compile_or_lookup(output, ir, types); }
    // A validated hit leaves the IR untouched. Every successful compile emits the vertex
    // and fragment entry functions into it. Errors are misses too. Time includes the lookup.
    let functions = ir.functions.len();
    let start = std::time::Instant::now();
    let result = cache.compile_or_lookup(output, ir, types);
    hal_mali::note_boot_shader(result.is_ok() && ir.functions.len() == functions, start);
    result
}

type InitFn = unsafe extern "C" fn(i32, *const *const u8, *const *const u8);

extern "C" {
    static __init_array_start: [InitFn; 0];
    static __init_array_end: [InitFn; 0];
}

/// Register hardware `MaliBackend` (`backend_id::MALI`) on `Hal::global()`, register the global
/// `dialect::MIDGARD` Midgard VLIW shader compiler, disable const-table mode for Midgard, and
/// initialize the bare-metal DHO924S FPGA/XDMA/UART0 bridge.
pub fn init_mali_and_dho900(pal: &'static KernelPalTable) {
    MALI_REGISTERED.call_once(|| {
        hal_mali::set_telemetry_hooks(hal_mali::TelemetryHooks {
            on_touch_active: perf_telemetry::note_touch_active,
            on_ui_turn_begin: perf_telemetry::note_ui_turn_begin,
            on_ui_turn_end: perf_telemetry::note_ui_turn_end,
            on_gpu_frame: perf_telemetry::record_gpu_frame,
            snapshot_hud_metrics: perf_telemetry::hud_metrics,
        });
        LiveMaliBackend::register(Hal::global(), pal);
        register_global_draw_dialect(dialect::MIDGARD, compile_midgard_cached);
        std::env::set_var("MAKEPAD_HAL_BACKEND", "mali");
        std::env::set_var("MAKEPAD_SHADER_CONST_TABLE", "0");
        std::env::set_var("HOME", "/tmp");
        if let Err(e) = std::thread::Builder::new().name("shader-cache-open".into()).spawn(shader_cache) {
            eprintln!("[shader-cache] opening on first use: {e}");
        }
        dho900_bridge::init(pal);
    });
}

/// Static ELF entry bootstrap for standalone MakepadOS ARM64 applications (`makepad-dso`, etc.):
/// initializes `std_shim`, runs `.init_array` constructors so `std::env::args` works, brings up
/// Mali-T860 + DHO924S hardware bridge, runs `app`, flushes stdout, and exits via `std_shim`.
///
/// # Safety
/// Called once by the MakepadOS kernel on the image's first thread with its `KernelPalTable`.
pub unsafe fn boot_static_app(pal: *const KernelPalTable, app: fn()) -> ! {
    std_shim::init(pal);
    let mut init = (&raw const __init_array_start) as *const InitFn;
    let end = (&raw const __init_array_end) as *const InitFn;
    while init < end {
        (*init)(1, std_shim::argv(), std_shim::environ_ptr());
        init = init.add(1);
    }
    let table: &'static KernelPalTable = &*pal;
    let passed = std::panic::catch_unwind(|| {
        let t0_ms = (table.monotonic_ns)() / 1_000_000;
        println!(
            "makepad-os-app: static image at {:#x}, {} KiB; {} cores, {} MiB of RAM (t={}ms)",
            table.jit_image_base,
            table.jit_image_len >> 10,
            table.cpu_count,
            table.total_ram_bytes >> 20,
            t0_ms,
        );
        init_mali_and_dho900(table);
        hal_mali::on_app_first_frame_callback(|_| shader_cache().start_writer());
        perf_telemetry::set_jit_enabled(false);
        let hud_mode = if std::env::var_os("MAKEPAD_SHOW_FPS").is_some() {
            makepad_os_core::jit_hud::HudMode::AlwaysLive
        } else {
            makepad_os_core::jit_hud::HudMode::AutoHide
        };
        hal_mali::set_hud_mode(hud_mode);
        #[cfg(feature = "perf-trace")]
        {
            let t1_ms = (table.monotonic_ns)() / 1_000_000;
            println!("[boot-ts] mali+dho900 ready at t={}ms (+{}ms)", t1_ms, t1_ms.saturating_sub(t0_ms));
        }
        app();
        true
    })
    .unwrap_or_else(|payload| {
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        println!("[FAIL] makepad-os-app panicked: {msg}");
        false
    });
    let _ = std::io::stdout().flush();
    std_shim::exit(if passed { 0 } else { 1 })
}
