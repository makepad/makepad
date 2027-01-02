//! Exercise the resident PCI stack without linking the bare-metal allocator or boot image.
#![cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]

pub use makepad_os_core::abi::KernelPalTable;
#[path = "apple_hwenc.rs"]
pub mod encoder;
pub use encoder::{domain, hwenc_bridge, register_host_symbol, wm_authority, zone_alloc};
pub use hwenc_bridge::topology;
#[path = "../src/hwenc_desklink.rs"]
pub mod hwenc_desklink;
#[path = "../../gpu_exec/src/bridge.rs"]
pub mod bridge;
#[path = "../../gpu_exec/src/qos.rs"]
pub mod qos;
pub mod gpu_exec {
    pub use crate::{bridge, qos, topology};
}

#[path = "../src/gpu_qos.rs"]
pub mod gpu_qos;
#[path = "../src/gpu_pm.rs"]
pub mod gpu_pm;
#[path = "../src/perf_telemetry.rs"]
pub mod perf_telemetry;
#[path = "../src/hal_amd.rs"]
pub mod hal_amd;
#[path = "../src/hal_intel.rs"]
pub mod hal_intel;
#[path = "../src/hal_pci_window.rs"]
mod hal_pci_window;
#[path = "../src/gpu_registry.rs"]
pub mod gpu_registry;
#[path = "../src/gpu_bridge.rs"]
pub mod gpu_bridge;
#[path = "../src/display_mgr.rs"]
pub mod display_mgr;
#[path = "../src/gpu_mgr.rs"]
pub mod gpu_mgr;
