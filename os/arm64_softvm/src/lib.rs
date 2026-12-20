#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod audit;
pub mod boot;
pub mod bus;
pub mod cpu;
pub mod dev;
pub mod entropy;
pub mod ram;
pub mod snapshot;
#[cfg(test)]
mod s0_tests;
#[cfg(test)]
mod s1_tests;
#[cfg(test)]
mod s2_dev_tests;
#[cfg(test)]
mod s2_tests;
#[cfg(test)]
mod s5_tests;
#[cfg(any(test, feature = "test-asm"))]
pub mod test_asm;

use alloc::{boxed::Box, string::String};
pub use audit::VmAuditRing;
pub use boot::{compute_image_binding_hash, BootLayout};
pub use snapshot::{CpuSnapshot, SessionCheckpoint, TemplateSnapshot};
pub use bus::MmioBus;
pub use cpu::{insn::CodeCache, mmu::SoftTlb, Cpu, ExclusiveMonitor};
pub use dev::{
    BaseContentProvider, BaseMetaEntry, BaseMetaTree, CowOverlayFs, EmptyBaseProvider, FuseServerState, GenericTimer,
    InMemoryBaseProvider, MountedWorkspace, OverlayDiffEntry, OverlayLimits, PreparedBase, VirtioConsoleDevice, VirtioConsoleSnapshot, VirtioFsDevice,
    VirtioMmio, VirtioTransportState,
};
pub use entropy::{EntropySource, SeededEntropy};
pub use ram::GuestRam;

pub const PAGE_SIZE: u64 = 4096;
pub const RAM_BASE: u64 = 0x4000_0000;
pub const RAM_MIN: u64 = 64 << 20;
pub const RAM_MAX: u64 = 4 << 30;
pub const SLICE_QUANTUM: u64 = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoftVmConfig {
    pub ram_bytes: u64,
    pub code_cache_pages: usize,
    pub cmdline: String,
    pub rng_seed: [u8; 32],
}

impl Default for SoftVmConfig {
    fn default() -> Self {
        Self { ram_bytes: 2 << 30, code_cache_pages: 2048, cmdline: String::new(), rng_seed: [0; 32] }
    }
}

impl SoftVmConfig {
    pub fn for_tests(ram_bytes: u64) -> Self {
        Self { ram_bytes, code_cache_pages: 64, ..Self::default() }
    }

    pub fn validate(&self) -> Result<(), SoftVmError> {
        if !(RAM_MIN..=RAM_MAX).contains(&self.ram_bytes) || self.ram_bytes & (PAGE_SIZE - 1) != 0 {
            return Err(SoftVmError::InvalidConfig("RAM size"));
        }
        if !(64..=4096).contains(&self.code_cache_pages) {
            return Err(SoftVmError::InvalidConfig("code cache size"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    BudgetExhausted { retired: u64 },
    WaitingForInterrupt { wake_in_ns: Option<u64> },
    Stopped,
    Shutdown,
    Reset,
    Halted,
    Trapped { ec: u8, iss: u32, pc: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoftVmError {
    InvalidConfig(&'static str),
    InvalidImage(&'static str),
    InvalidSnapshot(&'static str),
    NotQuiescent(&'static str),
    OutOfMemory,
    BusFault { pa: u64, len: usize, write: bool },
}

pub struct SoftVm {
    pub image_binding_hash: [u8; 32],
    pub config: SoftVmConfig,
    pub cpu: Cpu,
    pub ram: GuestRam,
    pub cache: CodeCache,
    pub mmu: SoftTlb,
    pub bus: MmioBus,
    pub timer: GenericTimer,
    pub audit: VmAuditRing,
    pub entropy: Box<dyn EntropySource>,
}

impl SoftVm {
    pub fn new(config: SoftVmConfig) -> Result<Self, SoftVmError> {
        let entropy = SeededEntropy::new(config.rng_seed);
        Self::new_with_entropy(config, Box::new(entropy))
    }

    pub fn new_with_entropy(config: SoftVmConfig, entropy: Box<dyn EntropySource>) -> Result<Self, SoftVmError> {
        config.validate()?;
        let ram = GuestRam::new(RAM_BASE, config.ram_bytes)?;
        let cache = CodeCache::new(ram.valid_pages(), config.code_cache_pages)?;
        Ok(Self {
            image_binding_hash: [0; 32],
            config,
            cpu: Cpu::new(),
            ram,
            cache,
            mmu: SoftTlb::new()?,
            bus: MmioBus::new(),
            timer: GenericTimer::default(),
            audit: VmAuditRing::default(),
            entropy,
        })
    }

    /// Serves the VirtIO queues the guest notified within one
    /// `SLICE_QUANTUM` of budget (the cost goes to `bus.virtio_cost_pending`
    /// for the run loop to charge), then drives the timer PPIs, the UART SPI
    /// and both VirtIO SPIs into the GIC.
    pub fn sync_irqs(&mut self) {
        if self.bus.virtio_work_pending() {
            let mut budget = SLICE_QUANTUM;
            let cost = self.service_notified_virtio(&mut budget);
            self.bus.virtio_cost_pending = self.bus.virtio_cost_pending.saturating_add(cost);
        }
        self.sync_irq_lines();
    }

    fn sync_irq_lines(&mut self) {
        let virt = self.timer.virt_irq_asserted(&self.cpu);
        let phys = self.timer.phys_irq_asserted(&self.cpu);
        self.bus.gic.set_irq_level(bus::TIMER_VIRT_IRQ, virt);
        self.bus.gic.set_irq_level(bus::TIMER_PHYS_IRQ, phys);
        let uart = self.bus.uart.irq_asserted();
        self.bus.gic.set_irq_level(bus::PL011_IRQ, uart);
        self.bus.sync_virtio_irqs();
    }

    /// Serves the VirtIO slots the guest notified (or left with work), at
    /// most `MAX_CHAINS_PER_POLL` chains for the bus and until `budget` is
    /// spent; charges `budget` and returns the cost. The run-loop hook: a
    /// caller that charges `budget` itself needs no `take_virtio_cost`.
    pub fn service_notified_virtio(&mut self, budget: &mut u64) -> u64 {
        let wall_ns = self.virtual_wall_ns();
        let cost = self.bus.service_notified_virtio(&mut self.ram, &mut self.audit, wall_ns, budget);
        self.after_virtio_dma(cost);
        cost
    }

    /// Lets both VirtIO devices place host data and serve waiting chains
    /// within the bus allowance, charging `budget`; wakes WFI when an
    /// interrupt is now pending. Returns the budget units spent.
    pub fn poll_virtio(&mut self, budget: &mut u64) -> u64 {
        let wall_ns = self.virtual_wall_ns();
        let cost = self.bus.poll_virtio(&mut self.ram, &mut self.audit, wall_ns, budget);
        self.after_virtio_dma(cost);
        if self.bus.gic.irq_pending() {
            self.cpu.wfi = false;
        }
        cost
    }

    /// Device writes to guest RAM end any exclusive reservation (served
    /// chains wrote used rings at least), so a racing `STXR` fails.
    fn after_virtio_dma(&mut self, cost: u64) {
        if cost > 0 {
            self.cpu.exclusive.active = false;
        }
    }

    /// VirtIO work is waiting for a service: the host should keep the VM
    /// runnable (or `poll_virtio`) even while it waits for an interrupt.
    pub fn has_pending_virtio(&self) -> bool {
        self.bus.virtio_work_pending()
    }

    /// Binds `fs` as the `virtio-fs` workspace (slot 1); refused while the
    /// guest has it mounted, a request is in flight or a notify waits.
    pub fn set_workspace(&mut self, fs: CowOverlayFs) -> Result<(), SoftVmError> {
        self.bus.virtio_fs.set_fs(fs)
    }

    /// Drops every overlay change; refused like [`Self::set_workspace`].
    pub fn rollback_workspace(&mut self) -> Result<(), SoftVmError> {
        self.bus.virtio_fs.rollback_workspace()
    }

    pub fn workspace(&self) -> &CowOverlayFs {
        self.bus.virtio_fs.device().fs()
    }

    /// The workspace to read and diff, mounted or not (host reads are not
    /// charged to the guest).
    pub fn workspace_vfs(&mut self) -> MountedWorkspace<'_> {
        self.bus.virtio_fs.workspace_vfs()
    }

    /// The workspace to change; refused like [`Self::set_workspace`], since
    /// the guest caches what it saw of the tree.
    pub fn workspace_mut_unmounted(&mut self) -> Result<&mut CowOverlayFs, SoftVmError> {
        self.bus.virtio_fs.fs_mut_unmounted()
    }

    /// Advances idle virtual time in whole milliseconds and returns the ticks
    /// actually advanced. Retired instructions are not touched.
    pub fn advance_idle_clock(&mut self, ticks: u64) -> u64 {
        let quantized = dev::timer::quantize_idle_ticks(ticks);
        self.advance_idle_clock_exact(quantized);
        quantized
    }

    /// Advances idle virtual time by exactly `ticks` (deterministic hosts and tests).
    pub fn advance_idle_clock_exact(&mut self, ticks: u64) {
        self.cpu.virtual_ticks = self.cpu.virtual_ticks.wrapping_add(ticks);
        self.sync_irqs();
        if self.bus.gic.irq_pending() {
            self.cpu.wfi = false;
        }
    }

    pub fn virtual_wall_ns(&self) -> u64 {
        self.timer.virtual_wall_ns(self.cpu.virtual_ticks)
    }
}
