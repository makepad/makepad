//! CoW boot templates and overlay-bound session checkpoints.
mod codec;
mod pages;
mod wire;

use crate::{
    cpu::{REG_SINK, REG_SP},
    dev::{GenericTimerState, GicV2State, Pl011State},
    ram::PageSlot,
    *,
};
use alloc::{boxed::Box, vec::Vec};

/// CPU register file with the active SP bank synchronized, the scratch
/// registers cleared and inactive exclusive reservations canonicalized.
pub type CpuSnapshot = Cpu;
type Result<T> = core::result::Result<T, SoftVmError>;
use SoftVmError::InvalidSnapshot as invalid;

#[derive(Clone)]
pub struct TemplateSnapshot {
    pub image_binding_hash: [u8; 32],
    pub config: SoftVmConfig,
    pub ram_base: u64,
    pub valid_pages: usize,
    pub ram_pages: Vec<PageSlot>,
    pub cpu: CpuSnapshot,
    pub timer: GenericTimerState,
    pub gic: GicV2State,
    pub uart: Pl011State,
    pub virtio_console: VirtioConsoleSnapshot,
    pub virtio_fs: VirtioTransportState,
    pub(crate) virtio_cost_pending: u64,
    pub(crate) checkpoint_only: bool,
}

#[derive(Clone)]
pub struct SessionCheckpoint {
    base: TemplateSnapshot,
    pub fuse_state: FuseServerState,
    pub overlay_snapshot_id: [u8; 32],
    overlay_is_durable: bool,
}

impl SessionCheckpoint {
    pub fn image_binding_hash(&self) -> &[u8; 32] { &self.base.image_binding_hash }
    pub fn config(&self) -> &SoftVmConfig { &self.base.config }
    pub fn ram_base(&self) -> u64 { self.base.ram_base }
    pub fn valid_pages(&self) -> usize { self.base.valid_pages }

    /// Checks the overlay binding before the caller moves its workspace into a VM.
    pub fn check_workspace(&self, workspace: &mut CowOverlayFs) -> Result<()> {
        let matches = if self.overlay_is_durable {
            workspace.snapshot_digest()? == self.overlay_snapshot_id
        } else {
            workspace.snapshot_digest().is_err() && workspace.process_local_digest() == self.overlay_snapshot_id
        };
        if !matches { return Err(invalid("overlay mismatch")); }
        Ok(())
    }
}

impl SoftVm {
    fn capture(&mut self, virtio_fs: VirtioTransportState, checkpoint_only: bool) -> Result<TemplateSnapshot> {
        let virtio_console = self.bus.virtio_console.snapshot()?;
        self.bus.virtio_console.check_transport(&virtio_console.transport, &self.ram)
            .and_then(|()| self.bus.virtio_fs.check_transport(&virtio_fs, &self.ram))
            .map_err(|_| SoftVmError::NotQuiescent("corrupt virtio queue"))?;
        if !checkpoint_only && !self.bus.virtio_console.is_quiescent(&self.ram) {
            return Err(SoftVmError::NotQuiescent("virtio-console not quiescent"));
        }
        let config = SoftVmConfig { rng_seed: [0; 32], ..self.config.clone() };
        Ok(TemplateSnapshot {
            config,
            image_binding_hash: self.image_binding_hash,
            ram_base: self.ram.base(),
            valid_pages: self.ram.valid_pages(),
            cpu: self.cpu.snapshot_registers(),
            timer: self.timer.snapshot(&self.cpu),
            gic: self.bus.gic.snapshot(),
            uart: self.bus.uart.snapshot()?,
            virtio_cost_pending: self.bus.virtio_cost_pending,
            virtio_console,
            virtio_fs,
            checkpoint_only,
            ram_pages: self.ram.snapshot_pages(),
        })
    }

    pub fn snapshot_template(&mut self) -> Result<TemplateSnapshot> {
        let fs = &self.bus.virtio_fs;
        if fs.device().is_mounted() {
            return Err(SoftVmError::NotQuiescent("virtio-fs mounted"));
        }
        if fs.has_pending_notify() || fs.device().has_request_in_flight() {
            return Err(SoftVmError::NotQuiescent("virtio-fs pending"));
        }
        self.capture(fs.snapshot_transport()?, false)
    }

    pub fn snapshot_checkpoint(&mut self) -> Result<SessionCheckpoint> {
        let (transport, fuse_state) = self.bus.virtio_fs.snapshot_checkpoint()?;
        let mut workspace = self.workspace_vfs();
        let (overlay_snapshot_id, overlay_is_durable) = match workspace.snapshot_digest() {
            Ok(id) => (id, true),
            Err(_) => (workspace.process_local_digest(), false),
        };
        Ok(SessionCheckpoint { base: self.capture(transport, true)?, fuse_state, overlay_snapshot_id, overlay_is_durable })
    }

    /// Consumes the source VM so its bound overlay, including open-inode
    /// references, can be moved to a VM restored from a session checkpoint.
    pub fn into_workspace(self) -> CowOverlayFs {
        self.bus.virtio_fs.into_workspace()
    }

    pub fn from_checkpoint(cp: &SessionCheckpoint, mut workspace: CowOverlayFs, entropy: Box<dyn EntropySource>) -> Result<Self> {
        cp.check_workspace(&mut workspace)?;
        cp.base.restore(workspace, entropy, Some(&cp.fuse_state))
    }

    pub fn from_template(snap: &TemplateSnapshot, workspace: CowOverlayFs, entropy: Box<dyn EntropySource>) -> Result<Self> {
        snap.require_template()?;
        snap.restore(workspace, entropy, None)
    }
}

impl TemplateSnapshot {
    fn require_template(&self) -> Result<()> {
        if self.checkpoint_only { Err(invalid("checkpoint base cannot be used as template")) } else { Ok(()) }
    }

    fn ram(&self) -> Result<GuestRam> {
        self.config.validate().map_err(|_| invalid("configuration"))?;
        if self.config.rng_seed != [0; 32] || self.ram_base != RAM_BASE
            || self.valid_pages as u64 != self.config.ram_bytes / PAGE_SIZE || self.ram_pages.len() != self.valid_pages {
            return Err(invalid("RAM or seed"));
        }
        GuestRam::from_snapshot_pages(self.ram_base, &self.ram_pages)
    }

    fn restore_cpu(&self) -> Result<(Cpu, GenericTimer)> {
        let mut cpu = self.cpu.clone();
        let sp = if cpu.sp_sel == 0 { cpu.sp_el0 } else { cpu.sp_el1 };
        if cpu.el > 1 || cpu.sp_sel > 1 || (cpu.el == 0 && cpu.sp_sel != 0)
            || cpu.daif & !0x3c0 != 0 || cpu.nzcv & !0xf000_0000 != 0
            || cpu.fpcr & !0x07c0_0000 != 0 || cpu.fpsr & !0x0800_009f != 0 || cpu.tlb_gen == 0
            || cpu.regs[31] != 0 || cpu.x(REG_SP) != sp || cpu.regs[REG_SINK as usize..].iter().any(|&v| v != 0)
            || cpu.vbar_el1 & 0x7ff != 0 || cpu.csselr_el1 > 15 {
            return Err(invalid("CPU state"));
        }
        let monitor = cpu.exclusive;
        if monitor.active {
            // Exclusives can address MMIO below RAM_BASE. RAM ends on a page
            // boundary, so an aligned granule below its end fits in full.
            if !matches!(monitor.size, 1 | 2 | 4 | 8 | 16) || monitor.granule_addr & 63 != 0
                || monitor.granule_addr >= RAM_BASE + self.config.ram_bytes {
                return Err(invalid("exclusive monitor"));
            }
        } else if monitor != ExclusiveMonitor::default() {
            return Err(invalid("inactive exclusive monitor"));
        }
        cpu.recompute_asid();
        if cpu.cur_asid != self.cpu.cur_asid { return Err(invalid("CPU ASID")); }
        let mut timer = GenericTimer { wall_epoch_ns: self.timer.wall_epoch_ns, wall_anchor_ticks: self.timer.wall_anchor_ticks };
        if timer.snapshot(&cpu) != self.timer { return Err(invalid("CPU/timer mismatch")); }
        timer.restore(&mut cpu, &self.timer)?;
        Ok((cpu, timer))
    }

    fn restore_board(&self) -> Result<MmioBus> {
        let mut bus = MmioBus::new();
        let u = &self.uart;
        if u.imsc & !0x7ff != 0 || u.cr > 0xffff || u.lcr_h > 0xff || u.ibrd > 0xffff
            || u.fbrd > 0x3f || u.ifls > 0x3f || u.dmacr > 7 {
            return Err(invalid("PL011 registers"));
        }
        bus.gic.restore(self.gic.clone())?;
        bus.uart.restore(u.clone())?;
        bus.virtio_cost_pending = self.virtio_cost_pending;
        Ok(bus)
    }

    fn restore_console(&self, bus: &mut MmioBus, ram: &GuestRam) -> Result<()> {
        bus.virtio_console.restore(&self.virtio_console, ram)?;
        if !self.checkpoint_only && (self.virtio_fs.notify_pending || !bus.virtio_console.is_quiescent(ram)) {
            return Err(invalid("template not quiescent"));
        }
        Ok(())
    }

    fn restore(&self, mut workspace: CowOverlayFs, entropy: Box<dyn EntropySource>, fuse: Option<&FuseServerState>) -> Result<SoftVm> {
        let ram = self.ram()?;
        let (cpu, timer) = self.restore_cpu()?;
        let mut bus = self.restore_board()?;
        self.restore_console(&mut bus, &ram)?;
        if fuse.is_none() {
            workspace.drop_all_refs();
            workspace.finish_sweep();
        }
        bus.virtio_fs.set_fs(workspace)?;
        if let Some(state) = fuse {
            bus.virtio_fs.restore_checkpoint(&self.virtio_fs, state, &ram)?;
        } else {
            bus.virtio_fs.restore_transport(&self.virtio_fs, &ram)?;
        }
        let cache = CodeCache::new(ram.valid_pages(), self.config.code_cache_pages)?;
        Ok(SoftVm { config: self.config.clone(), image_binding_hash: self.image_binding_hash, cpu, timer, bus, ram,
            cache, mmu: SoftTlb::new()?, audit: VmAuditRing::default(), entropy })
    }

}
