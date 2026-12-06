//! MakepadOS micro-HAL core.
//!
//! Everything here is `no_std`, allocation-free and architecture-neutral, so the same code runs in
//! the UEFI loader, the kernel, the KVM VMM and the host unit tests. The one exception is
//! `driver` (source-driver manifests and their trust gate), which allocates: it is there with
//! the `alloc` feature, which only the resident JIT image turns on.
#![no_std]

#[cfg(test)]
extern crate std;
#[cfg(any(test, feature = "alloc"))]
extern crate alloc;

pub mod abi;
pub mod acpi;
pub mod apple_silicon;
pub mod arm64;
pub mod buddy;
#[cfg(any(test, feature = "alloc"))]
pub mod driver;
pub mod drv;
pub mod dtb;
pub mod elf;
pub mod gpt;
pub mod gpu_types;
pub mod hal;
pub mod net_proto;
pub mod nvme;
pub mod ota;
pub mod paging;
pub mod pci;
pub mod r8125;
pub mod rt;
pub mod slab;
pub mod store;
pub mod sync;
pub mod uefi_map;
pub mod usb;
pub mod virtio;
pub mod xhci;
