//! Native host symbol names and signatures included in JIT cache identities.

/// Trusted native service call exported by `os/relax_host/src/service_host.rs` on every board.
pub const SERVICE_HOST_C_ABI_EXPORT: (&str, &str) = (
    "mkp_service_call",
    "unsafe extern \"C\" fn(*const u64, *const u8, usize, *mut u8, usize, *mut u64) -> i32",
);

/// MakepadOS host calls supplied on every board (`std_shim` + `service_host`).
pub const SHIM_HOST_C_ABI_EXPORTS: &[(&str, &str)] = &[
    ("mkp_getrandom_crypto", "extern \"C\" fn(*mut u8, usize) -> u32"),
    SERVICE_HOST_C_ABI_EXPORT,
];

/// The Rigol DHO924S host's C-ABI exports JIT code links by name (`dho900_bridge`), with their
/// canonical signatures: part of the host ABI the boot cache is keyed on.
pub const DHO900_HOST_C_ABI_EXPORTS: &[(&str, &str)] = &[
    ("__mkp_dho900_capture", "extern \"C\" fn(u8, *mut u16, u32, *mut u32, *mut u8) -> i64"),
    ("__mkp_dho900_configure", "extern \"C\" fn(u8, u64, u32, f64, u8, u8, f64, u8) -> i32"),
    ("__mkp_dho900_panel_read", "extern \"C\" fn(*mut u8, usize) -> isize"),
    ("__mkp_dho900_panel_wait", "extern \"C\" fn(u32) -> i32"),
    ("__mkp_dho900_panel_write", "extern \"C\" fn(*const u8, usize) -> isize"),
    ("__mkp_dho900_reboot_to_stock", "extern \"C\" fn(u64) -> i32"),
];

/// `hwenc_bridge::register_symbols` installs these even on machines without a hardware encoder.
const HWENC_HOST_C_ABI_EXPORTS: &[(&str, &str)] = &[
    ("mkp_hwenc_caps", "extern \"C\" fn(*mut u32, *mut u32, *mut u32, *mut u8, usize) -> i32"),
    ("mkp_hwenc_encode_frame", "extern \"C\" fn(*const u32, u32, u32, u32, *mut u8, usize, *mut u32) -> i64"),
    ("mkp_hwenc_encode_surface", "extern \"C\" fn(u64, u32, u32, u32, u32, u32, *mut u8, usize, *mut u32) -> i64"),
    ("mkp_hwenc_encode_surface_at_rate", "extern \"C\" fn(u64, u32, u32, u32, u32, u32, u32, u32, *mut u8, usize, *mut u32) -> i64"),
    ("mkp_hwenc_finish_surface", "extern \"C\" fn(u64, *mut u8, usize, *mut u32) -> i64"),
    ("mkp_hwenc_submit_surface_at_rate", "extern \"C\" fn(u64, u32, u32, u32, u32, u32, u32, u32) -> i64"),
    ("mkp_hwenc_surface_idle", "extern \"C\" fn()"),
    ("mkp_hwenc_surface_size", "extern \"C\" fn(u32) -> u64"),
];

/// The x86_64 workstation host's C-ABI exports JIT code links by name (`net_bridge` + O3 prewarm),
/// with their canonical signatures.
pub const X86_WM_HOST_C_ABI_EXPORTS: &[(&str, &str)] =
    &concat_exports::<{ X86_WM_EXPORTS.len() + HWENC_HOST_C_ABI_EXPORTS.len() }>(X86_WM_EXPORTS, HWENC_HOST_C_ABI_EXPORTS);

const X86_WM_EXPORTS: &[(&str, &str)] = &[
    ("mkp_getrandom", "extern \"C\" fn(*mut u8, usize) -> usize"),
    ("mkp_hwdec_caps", "extern \"C\" fn(*mut u32, *mut u32, *mut u32, *mut u32, *mut u32, *mut u8, usize) -> i32"),
    ("mkp_hwdec_close", "extern \"C\" fn(u64) -> i32"),
    ("mkp_hwdec_decode", "extern \"C\" fn(u64, *const u8, usize, i64, *mut u8, usize, *mut HwDecFrameMeta) -> i64"),
    ("mkp_hwdec_flush", "extern \"C\" fn(u64, *mut u8, usize, *mut HwDecFrameMeta) -> i64"),
    ("mkp_hwdec_open", "extern \"C\" fn(u32) -> i64"),
    ("mkp_jit_install", "extern \"C\" fn(u32) -> u64"),
    ("mkp_wm_restart_to_startup_disk", "extern \"C\" fn(u64) -> i32"),
    ("mkp_linux_console", "extern \"C\" fn(u32, *mut u8, usize) -> isize"),
    ("mkp_input_inject", "extern \"C\" fn(u16, u16, i32)"),
    ("mkp_jit_prewarm_control", "extern \"C\" fn(u32) -> i32"),
    ("mkp_jit_prewarm_request", "extern \"C\" fn(*const u8, usize) -> i32"),
    ("mkp_jit_prewarm_status", "extern \"C\" fn(*mut u8, usize) -> i64"),
    ("mkp_monotonic_ns", "extern \"C\" fn() -> u64"),
    ("mkp_net_mac", "extern \"C\" fn(*mut u8) -> i32"),
    ("mkp_net_notify_ready", "extern \"C\" fn(u32, i16)"),
    ("mkp_net_register_ops", "extern \"C\" fn(*const NetSocketOps) -> i32"),
    ("mkp_net_rx_frame", "extern \"C\" fn(*mut u8, usize, i64) -> i64"),
    ("mkp_net_tx_frame", "extern \"C\" fn(*const u8, usize) -> i32"),
    ("mkp_sys_domain_threads", "extern \"C\" fn(u32, *mut u8, usize) -> i64"),
    ("mkp_sys_snapshot", "extern \"C\" fn(*mut u8, usize) -> i64"),
    ("mkp_wall_clock_adjust", "extern \"C\" fn(i64, u64, u32) -> i32"),
    ("mkp_wall_clock_ns", "extern \"C\" fn() -> u64"),
    ("mkp_wall_clock_secs", "extern \"C\" fn() -> u64"),
];

/// The Rigol host running the WM: the front-panel and FPGA exports (`dho900_bridge`, which
/// `makepad-dso` links inside the WM) and the network seam's (`net_bridge`, Desk Link's sockets).
pub const DHO900_WM_HOST_C_ABI_EXPORTS: &[(&str, &str)] =
    &concat_exports::<{ DHO900_HOST_C_ABI_EXPORTS.len() + X86_WM_HOST_C_ABI_EXPORTS.len() }>(DHO900_HOST_C_ABI_EXPORTS, X86_WM_HOST_C_ABI_EXPORTS);

/// The Apple Silicon host running the WM on AGX (`makepad-app-wm` + JIT child domains).
pub const APPLE_WM_HOST_C_ABI_EXPORTS: &[(&str, &str)] =
    &concat_exports::<{ APPLE_WM_EXPORTS.len() + HWENC_HOST_C_ABI_EXPORTS.len() }>(APPLE_WM_EXPORTS, HWENC_HOST_C_ABI_EXPORTS);

const APPLE_WM_EXPORTS: &[(&str, &str)] = &[
    ("mkp_apple_agx_abi", "v2"),
    ("mkp_jit_install", "extern \"C\" fn(u32) -> u64"),
    ("mkp_wm_restart_to_startup_disk", "extern \"C\" fn(u64) -> i32"),
    ("mkp_linux_console", "extern \"C\" fn(u32, *mut u8, usize) -> isize"),
    ("mkp_input_inject", "extern \"C\" fn(u16, u16, i32)"),
    ("mkp_hwdec_caps", "extern \"C\" fn(*mut u32, *mut u32, *mut u32, *mut u32, *mut u32, *mut u8, usize) -> i32"),
    ("mkp_hwdec_close", "extern \"C\" fn(u64) -> i32"),
    ("mkp_hwdec_decode", "extern \"C\" fn(u64, *const u8, usize, i64, *mut u8, usize, *mut HwDecFrameMeta) -> i64"),
    ("mkp_hwdec_flush", "extern \"C\" fn(u64, *mut u8, usize, *mut HwDecFrameMeta) -> i64"),
    ("mkp_hwdec_open", "extern \"C\" fn(u32) -> i64"),
    ("mkp_jit_prewarm_control", "extern \"C\" fn(u32) -> i32"),
    ("mkp_jit_prewarm_request", "extern \"C\" fn(*const u8, usize) -> i32"),
    ("mkp_jit_prewarm_status", "extern \"C\" fn(*mut u8, usize) -> i64"),
    ("mkp_sys_domain_threads", "extern \"C\" fn(u32, *mut u8, usize) -> i64"),
    ("mkp_sys_snapshot", "extern \"C\" fn(*mut u8, usize) -> i64"),
];

const fn concat_exports<const N: usize>(a: &[(&'static str, &'static str)], b: &[(&'static str, &'static str)]) -> [(&'static str, &'static str); N] {
    assert!(a.len() + b.len() == N, "N is the two tables' length");
    let mut out = [("", ""); N];
    let mut i = 0;
    while i < N {
        out[i] = if i < a.len() { a[i] } else { b[i - a.len()] };
        i += 1;
    }
    out
}
