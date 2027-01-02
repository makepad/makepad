//! Kernel device support shared by the boot images and their host tests.
#![cfg_attr(not(test), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;

#[path = "dev/usb_class.rs"]
mod usb_class;
pub use usb_class::*;

#[cfg(all(test, feature = "gb202-host-rehearsal"))]
#[path = "dev/gb202_host.rs"]
mod gb202_host;

#[cfg(all(test, feature = "gb202-fsp-probe"))]
#[path = "dev/gb202_resources.rs"]
mod gb202_resources;

#[cfg(test)]
#[path = "arch/arm64/jit_trace.rs"]
mod jit_trace;
#[cfg(test)]
#[path = "arch/arm64/hv_pal.rs"]
mod hv_pal;
#[cfg(test)]
#[path = "arch/x86_64/vmm/frames.rs"]
mod hv_frames;
#[cfg(test)]
#[path = "arch/x86_64/vmm/events.rs"]
mod hv_events;
#[cfg(test)]
#[path = "arch/arm64/sched_arm64/threads.rs"]
mod arm64_threads;
#[cfg(test)]
#[path = "mm/admission.rs"]
mod frame_admission;
#[cfg(test)]
#[path = "mm/vma.rs"]
mod kernel_vma;
#[cfg(test)]
#[path = "arch/x86_64/dmar.rs"]
mod dmar;
#[cfg(test)]
#[path = "arch/x86_64/iommu.rs"]
mod iommu;
#[cfg(test)]
#[path = "arch/x86_64/cpu_power.rs"]
mod cpu_power;
pub mod telemetry;

#[cfg(all(target_arch = "aarch64", feature = "board-rk3399"))]
#[path = "arch/arm64/board/rk3399/devices.rs"]
pub mod rk3399;
