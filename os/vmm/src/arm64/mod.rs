//! The arm64 guest core both arm64 VMMs share: the Linux machine on the MakepadOS hypervisor
//! ([`crate::machine::LinuxMachineArm64`]) and the host runner on Hypervisor.framework
//! (`os/vm_runner`).
//!
//! * [`image`]: where the arm64 `Image` boot protocol puts a kernel, its device tree and initrd.
//! * [`fdt`]: the flattened device tree writer and the nodes of the virtual platform.
//! * [`psci`]: PSCI 1.0 over SMCCC (`HVC #0` or a trapped `SMC #0`).
//! * [`gic`]: the emulated GICv3: distributor, redistributors and the `ICC_*_EL1` CPU interface.
//! * [`esr`]: the `ESR_EL2` syndrome of a scalar MMIO access.
//! * [`pci`]: optional single-bus ECAM, INTx and the host-visible GPU aperture.
//! * [`vma2_boot`], [`vma2_adt`] and [`vma2_aic`]: a gated ARM64 Mach-O handoff,
//!   in-place Apple device tree edits and a model of the legacy Apple interrupt controller.
//!
//! vCPU `n` has the affinity [`mpidr`]`(n)`: 16 cores per Aff1 cluster, so the 16-bit target
//! list of `ICC_SGI1R_EL1` reaches every core.

pub mod esr;
pub mod fdt;
pub mod gic;
pub mod image;
pub mod pci;
pub mod psci;
pub mod vma2_adt;
pub mod vma2_aic;
pub mod vma2_boot;

pub use esr::Mmio;
pub use fdt::Fdt;
pub use gic::{Effect, Gic, VTIMER};
pub use psci::{psci, Psci};

/// The affinity fields (Aff1.Aff0) of vCPU `id`'s `MPIDR_EL1`: what the device tree, the
/// redistributors and `GICD_IROUTER` name it by. The guest also reads the RES1 bit 31.
pub fn mpidr(id: usize) -> u64 {
    makepad_os_core::hv::vcpu_mpidr(id as u32) & !(1 << 31)
}

/// The vCPU whose affinity is `affinity`.
pub fn cpu_index(affinity: u64) -> Option<usize> {
    let id = ((affinity >> 8) * 16 + (affinity & 15)) as usize;
    (mpidr(id) == affinity).then_some(id)
}
