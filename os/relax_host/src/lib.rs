//! Reusable MakepadOS ARM Mali-T860 + Rigol DHO924S bare-metal app host library.
//!
//! Static MakepadOS applications (such as `makepad-dso` on the Rigol DHO924S) link this crate
//! with `default-features = false, features = ["gpu-mali"]` (omitting `relax-compiler` and x86 NVIDIA crates) and invoke
//! [`boot_static_app`] from `_start(pal)`.

extern crate alloc;

// The resident image is a standalone workspace. Share the router and ring sources with
// gpu_exec without pulling the VM command decoder into the image.
#[path = "../../gpu_exec/src/topology.rs"]
pub mod topology;
#[path = "../../gpu_exec/src/bridge.rs"]
pub mod bridge;
#[path = "../../gpu_exec/src/qos.rs"]
pub mod qos;
pub mod gpu_exec {
    pub use crate::{bridge, qos, topology};
}

#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub mod hal_amd;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub mod hal_intel;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
mod hal_pci_window;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub mod gpu_registry;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub mod gpu_mgr;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub mod gpu_bridge;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub mod display_mgr;
pub mod gpu_pm;
pub mod gpu_qos;

#[cfg(feature = "gpu-mali")]
pub mod dho900_bridge;
mod apple_aes;
/// The CPU's AES-GCM, lent to JIT code on every board.
pub mod hw_aes;
#[cfg(all(feature = "gpu-apple-agx", target_arch = "aarch64"))]
pub mod apple_bridge;
#[cfg(all(feature = "gpu-apple-agx", target_arch = "aarch64"))]
pub use makepad_os_hal_agx as hal_agx;
#[cfg(feature = "gpu-mali")]
pub mod hal_mali;
#[cfg(all(feature = "relax", feature = "gpu-mali"))]
pub mod mali_video_bridge;
#[cfg(feature = "gpu-mali")]
pub mod wm_scanout;
/// Which domain is the WM: the boot app or a domain launched beside it.
pub mod wm_authority;
#[cfg(all(feature = "relax", feature = "vm-host"))]
pub mod apple_avd_bridge;
#[cfg(all(feature = "relax", feature = "vm-host"))]
pub mod apple_video_bridge;
/// The HAL backend of a VM's VirtIO GPU.
pub mod hal_virtio_gpu;
#[cfg(feature = "relax")]
pub mod hwdec_bridge;
#[cfg(feature = "relax")]
pub mod hwenc_bridge;
#[cfg(all(not(test), feature = "relax", feature = "gpu-pci", target_arch = "x86_64"))]
pub mod hwenc_desklink;
#[cfg(feature = "relax")]
pub mod jit_cache;
#[cfg(feature = "vm-host")]
pub mod pal_hypervisor;
#[cfg(all(not(test), feature = "relax", feature = "vm-host", any(
    all(target_arch = "aarch64", feature = "gpu-apple-agx"),
    all(target_arch = "x86_64", feature = "gpu-pci"),
)))]
mod makepados_vm;
#[cfg(all(not(test), feature = "relax", feature = "gpu-pci", target_arch = "x86_64"))]
pub use makepados_vm::register_nv;
#[cfg(feature = "relax")]
#[path = "app_boot/board_gpu/desktop.rs"]
pub mod desktop;
#[cfg(feature = "relax")]
pub mod devhub_node;
#[cfg(feature = "relax")]
pub mod git_sync;
#[cfg(feature = "relax")]
mod ota_key_host;
#[cfg(feature = "relax")]
pub mod host_net;
#[cfg(feature = "relax")]
pub mod wifi_host;
#[cfg(feature = "relax")]
pub mod retired_apps;
#[cfg(feature = "relax")]
pub mod o3_prewarm;
#[cfg(feature = "relax")]
pub mod sys_snapshot;
pub mod perf_telemetry;
#[cfg(feature = "relax")]
pub mod ui_watchdog;

pub use makepad_os_core::abi::KernelPalTable;
#[cfg(not(test))]
pub use makepad_os_std_shim as std_shim;

use std::sync::atomic::{AtomicUsize, Ordering};

static INPUT_INJECT_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Installs the active board's evdev-style input injection sink behind `mkp_input_inject`.
pub fn set_input_inject_hook(hook: fn(u16, u16, i32)) {
    INPUT_INJECT_HOOK.store(hook as usize, Ordering::Release);
}

/// Generic host C-ABI export letting the privileged WM (e.g. DeskLink remote viewer input)
/// inject Linux evdev-style pointer/button/scroll/key events into the active HAL backend.
#[cfg(not(test))]
#[no_mangle]
extern "C" fn mkp_input_inject(event_type: u16, code: u16, value: i32) {
    // The hook queues the event in host-owned state.
    #[cfg(feature = "relax")]
    let _kept = relax_compiler::zone_alloc::kept();
    let addr = INPUT_INJECT_HOOK.load(Ordering::Acquire);
    if addr != 0 {
        // SAFETY: `addr` was stored only by `set_input_inject_hook` from a `fn(u16, u16, i32)`.
        let hook: fn(u16, u16, i32) = unsafe { core::mem::transmute(addr) };
        hook(event_type, code, value);
    }
}

/// Registers the generic `mkp_input_inject` host C-ABI symbol across all MakepadOS boards.
#[cfg(not(test))]
pub fn register_input_inject_symbol() -> Result<(), String> {
    if !std_shim::register_host_symbol("mkp_input_inject", mkp_input_inject as *const () as usize) {
        return Err("failed to register host symbol `mkp_input_inject`".into());
    }
    Ok(())
}

#[cfg(feature = "gpu-mali")]
mod mali_host;
#[cfg(feature = "gpu-mali")]
pub use mali_host::{boot_static_app, init_mali_and_dho900, shader_cache};
