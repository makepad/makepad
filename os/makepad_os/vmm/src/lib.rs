//! MakepadOS userspace Linux VMM: boots an x86_64 Linux guest (`bzImage` or `vmlinux`) on the
//! kernel hypervisor (`makepad_os_core::hv`, KernelPalTable v6) and gives it its devices.
//!
//! * [`guest_mem`]: the guest-physical memory map and bounds-checked access to guest RAM.
//! * [`boot_linux`]: the direct boot loader (zero page, E820, ACPI, long-mode page tables).
//! * [`irqchip`]: 8259A PIC, IOAPIC, per-vCPU local APICs, PIT and the ACPI PM timer.
//! * [`serial`]: the 16550A UART on COM1.
//! * [`pci`]: a PCI host bridge stub behind config mechanism #1 and ECAM.
//! * [`virtio_mmio`]: the VirtIO-MMIO v2 transport and split virtqueues; the devices are
//!   [`virtio_blk`], [`virtio_console`], [`virtio_vsock`], [`virtio_net`] and [`virtio_fs`].
//! * [`machine`]: the machine that ties them together and the vCPU run loop.
//! * [`vsock_bridge`]: the host services behind the guest's vsock ports (agent protocol,
//!   [`vsock_gate`] browser gate, [`vsock_clip`] clipboard, [`vsock_fs`] workspace).
//!
//! The guest is untrusted. Every guest address, length, descriptor index and register value
//! is checked; a guest that breaks a queue gets `NEEDS_RESET`, never a panic. The crate
//! forbids `unsafe`: guest RAM reaches it as safe slices through [`guest_mem::RamBacking`],
//! and the hypervisor through [`HypervisorBackend`].

#![forbid(unsafe_code)]

pub mod boot_linux;
pub mod guest_mem;
pub mod irqchip;
pub mod machine;
pub mod pci;
pub mod serial;
pub mod virtio_blk;
pub mod virtio_console;
pub mod virtio_fs;
pub mod virtio_mmio;
pub mod virtio_net;
pub mod virtio_vsock;
pub mod vsock_bridge;
pub mod vsock_clip;
pub mod vsock_fs;
pub mod vsock_gate;

use std::collections::VecDeque;

use makepad_os_core::elf::ElfError;
use makepad_os_core::hv::{HvCaps, IrqInject, VcpuRegs, VcpuRunState, VcpuSregs, HV_ABI_VERSION, HV_MAX_VCPUS_PER_VM};

pub use guest_mem::{GuestMemory, MemFault, RamBacking};
pub use makepad_os_core::hv::HvBackendKind;

/// Why the VMM could not do what it was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmmError {
    /// A PAL call failed with this negative errno.
    Hv(i32),
    /// An access outside guest RAM.
    Mem(MemFault),
    /// The kernel image is not one this loader boots.
    BadKernel(&'static str),
    /// The ELF image failed validation.
    Elf(ElfError),
    /// The guest-physical layout cannot hold what was asked (kernel, initrd, command line).
    Layout(&'static str),
    /// The configuration asks for something unsupported.
    Config(&'static str),
}

impl From<MemFault> for VmmError {
    fn from(fault: MemFault) -> Self {
        VmmError::Mem(fault)
    }
}

impl From<ElfError> for VmmError {
    fn from(err: ElfError) -> Self {
        VmmError::Elf(err)
    }
}

/// The hypervisor as the VMM uses it: one VM, created when the backend is.
///
/// In MakepadOS `jit_host` implements it over the PAL v6 entries (`vm_map_mem`, `vm_vcpu_ctl`,
/// `vm_vcpu_run`, `vm_inject_irq`); host tests use [`MockHypervisor`].
pub trait HypervisorBackend {
    fn caps(&mut self) -> Result<HvCaps, VmmError>;
    /// Maps `len` bytes of zeroed RAM at `gpa` (`VM_MEM_*` flags) and returns the host view.
    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError>;
    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError>;
    fn get_regs(&mut self, vcpu_id: u32) -> Result<VcpuRegs, VmmError>;
    fn set_regs(&mut self, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), VmmError>;
    fn get_sregs(&mut self, vcpu_id: u32) -> Result<VcpuSregs, VmmError>;
    fn set_sregs(&mut self, vcpu_id: u32, sregs: &VcpuSregs) -> Result<(), VmmError>;
    /// Runs the vCPU until an exit userspace handles (`run` is in/out, see `VcpuRunState`).
    fn run(&mut self, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), VmmError>;
    fn inject_irq(&mut self, vcpu_id: u32, irq: &IrqInject) -> Result<(), VmmError>;
    /// Makes a vCPU in guest mode exit with `Interrupted`.
    fn kick(&mut self, vcpu_id: u32) -> Result<(), VmmError>;
}

/// A scripted hypervisor for host tests: RAM is plain `Vec`s, and each `run` returns the next
/// exit queued for that vCPU (`Hlt` when none is left). Everything the VMM hands the
/// hypervisor is recorded for the test to check.
pub struct MockHypervisor {
    pub caps: HvCaps,
    pub mapped: Vec<(u64, u64, u32)>,
    pub vcpus: Vec<MockVcpu>,
}

#[derive(Default)]
pub struct MockVcpu {
    pub regs: VcpuRegs,
    pub sregs: VcpuSregs,
    pub exits: VecDeque<VcpuRunState>,
    /// The `run` state as each `run` call received it (completions, IRQ window requests).
    pub entries: Vec<VcpuRunState>,
    pub injected: Vec<IrqInject>,
    pub kicks: u32,
}

impl MockHypervisor {
    pub fn new(max_vcpus: u32) -> Self {
        let caps = HvCaps {
            abi_version: HV_ABI_VERSION,
            backend: HvBackendKind::AmdSvm as u32,
            max_vcpus: max_vcpus.min(HV_MAX_VCPUS_PER_VM as u32),
            max_asid_or_vpid: 1,
            features: 0b1111,
            phys_addr_bits: 48,
            _pad: 0,
        };
        Self { caps, mapped: Vec::new(), vcpus: Vec::new() }
    }

    pub fn vcpu(&mut self, vcpu_id: u32) -> Result<&mut MockVcpu, VmmError> {
        self.vcpus.get_mut(vcpu_id as usize).ok_or(VmmError::Hv(-22))
    }

    /// Queues an exit `run` returns for `vcpu_id`.
    pub fn push_exit(&mut self, vcpu_id: u32, exit: VcpuRunState) {
        if let Ok(vcpu) = self.vcpu(vcpu_id) {
            vcpu.exits.push_back(exit);
        }
    }
}

impl HypervisorBackend for MockHypervisor {
    fn caps(&mut self) -> Result<HvCaps, VmmError> {
        Ok(self.caps)
    }

    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError> {
        let len = usize::try_from(len).map_err(|_| VmmError::Hv(-12))?;
        self.mapped.push((gpa, len as u64, flags));
        Ok(Box::new(vec![0u8; len]))
    }

    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        if vcpu_id as usize != self.vcpus.len() || vcpu_id >= self.caps.max_vcpus {
            return Err(VmmError::Hv(-22));
        }
        self.vcpus.push(MockVcpu::default());
        Ok(())
    }

    fn get_regs(&mut self, vcpu_id: u32) -> Result<VcpuRegs, VmmError> {
        Ok(self.vcpu(vcpu_id)?.regs)
    }

    fn set_regs(&mut self, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.regs = *regs;
        Ok(())
    }

    fn get_sregs(&mut self, vcpu_id: u32) -> Result<VcpuSregs, VmmError> {
        Ok(self.vcpu(vcpu_id)?.sregs)
    }

    fn set_sregs(&mut self, vcpu_id: u32, sregs: &VcpuSregs) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.sregs = *sregs;
        Ok(())
    }

    fn run(&mut self, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), VmmError> {
        let vcpu = self.vcpu(vcpu_id)?;
        vcpu.entries.push(*run);
        // The script sets each exit's `ready_for_irq` as the guest's interrupt flag would.
        *run = vcpu.exits.pop_front().unwrap_or(VcpuRunState {
            exit_reason: makepad_os_core::hv::VcpuExitReason::Hlt as u32,
            ready_for_irq: 1,
            ..VcpuRunState::default()
        });
        Ok(())
    }

    fn inject_irq(&mut self, vcpu_id: u32, irq: &IrqInject) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.injected.push(*irq);
        Ok(())
    }

    fn kick(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.kicks += 1;
        Ok(())
    }
}
