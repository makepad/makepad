//! Generic Interrupt Controller support. Apple Silicon installs its AIC FIQ dispatcher separately.
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
#[path = "board/rpi5/gic.rs"]
pub mod gic400;
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
use makepad_os_core::{dtb::DtbView, phys_mmio::PhysMmio};
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/irq_probe.rs"]
mod irq_probe;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub use irq_probe::PlatformIrq;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "gic-v3")]
use makepad_os_core::arm64::{gicd_irouter, gicr_stride, gicr_typer_matches, icc_sgi1r, GICR_TYPER_LAST};
#[cfg(feature = "board-virt")]
pub(super) use super::board::TIMER_PPI_INTID;
#[cfg(not(feature = "board-virt"))]
pub(super) use makepad_os_core::arm64::TIMER_PPI_INTID;
use makepad_os_core::hal::{HalError, IrqController};
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
use makepad_os_core::drv::irq::RouteId;
use makepad_os_core::lockdep::IrqDepthGuard;
use makepad_os_core::safe_hw::drain_bounded;

#[cfg(feature = "gic-v3")]
unsafe fn read32(base: u64, off: u64) -> u32 {
    ((base + off) as *const u32).read_volatile()
}

#[cfg(feature = "gic-v3")]
unsafe fn write32(base: u64, off: u64, value: u32) {
    ((base + off) as *mut u32).write_volatile(value)
}

#[cfg(feature = "gic-v3")]
unsafe fn read64(base: u64, off: u64) -> u64 {
    ((base + off) as *const u64).read_volatile()
}

#[cfg(feature = "gic-v3")]
unsafe fn write64(base: u64, off: u64, value: u64) {
    ((base + off) as *mut u64).write_volatile(value)
}

#[cfg(feature = "gic-v3")]
use v3_regs::*;

#[cfg(feature = "gic-v3")]
mod v3_regs {
    pub(super) const GICD_CTLR: u64 = 0x000;
    pub(super) const GICD_ISENABLER: u64 = 0x100;
    pub(super) const GICD_ICENABLER: u64 = 0x180;
    /// Interrupt ids 1020..=1023 are special; 1023 means "nothing pending".
    pub(super) const GIC_SPURIOUS: u32 = 1020;

    pub(super) const GICD_TYPER: u64 = 0x004;
    pub(super) const GICD_IGROUPR: u64 = 0x080;
    pub(super) const GICD_ICPENDR: u64 = 0x280;
    /// "Interrupt Clear-Active": an interrupt a previous kernel acknowledged and never ended
    /// is not delivered again until this clears it.
    pub(super) const GICD_ICACTIVER: u64 = 0x380;
    pub(super) const GICD_IPRIORITYR: u64 = 0x400;
    pub(super) const GICD_IROUTER: u64 = 0x6000;
    pub(super) const GICD_CTLR_RWP: u32 = 1 << 31;
    pub(super) const GICD_CTLR_ARE_NS: u32 = 1 << 4;
    pub(super) const GICD_CTLR_ENABLE_GRP1NS: u32 = 1 << 1;
    pub(super) const GICR_CTLR: u64 = 0x000;
    /// A write to `ICENABLER0` has not reached every agent yet.
    pub(super) const GICR_CTLR_RWP: u32 = 1 << 3;
    pub(super) const GICR_TYPER: u64 = 0x008;
    /// SGIs and PPIs are configured in a redistributor's second 64 KiB frame.
    pub(super) const GICR_SGI_FRAME: u64 = 0x1_0000;
    pub(super) const GICR_WAKER: u64 = 0x014;
    pub(super) const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
    pub(super) const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
    /// Default priority of every interrupt; the mask lets anything above `GIC_PMR` through.
    pub(super) const GIC_PRIORITY: u8 = 0xA0;
    pub(super) const GIC_PMR: u64 = 0xF0;
    /// Frames scanned when the device tree gives no redistributor region size.
    pub(super) const GICR_MAX_FRAMES: u64 = 64;
    pub(super) const WAKE_SPINS: u32 = 1_000_000;

    /// The two writes that leave register `reg`'s 32 interrupts neither pending nor active,
    /// once they are masked. The same offsets serve a redistributor's SGI frame, as `reg` 0.
    pub(super) const fn clear_writes(reg: u32) -> [(u64, u32); 2] {
        let off = reg as u64 * 4;
        [(GICD_ICPENDR + off, u32::MAX), (GICD_ICACTIVER + off, u32::MAX)]
    }

    // GICv3 architecture: GICD_ICPENDR<n> at 0x0280 + 4n, GICD_ICACTIVER<n> at 0x0380 + 4n, and
    // GICR_ICPENDR0 and GICR_ICACTIVER0 at the same offsets of the SGI frame.
    const _: () = {
        let [pending, active] = clear_writes(0);
        assert!(pending.0 == 0x280 && active.0 == 0x380 && pending.1 == !0 && active.1 == !0);
        // INTID 146 (the VEPU) is bit 18 of register 4; register 31 is the last there is.
        let [pending, active] = clear_writes(146 / 32);
        assert!(pending.0 == 0x290 && active.0 == 0x390);
        assert!(clear_writes(31)[0].0 < 0x300 && clear_writes(31)[1].0 < 0x400);
    };
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one system-register read"))]
pub(super) fn read_mpidr() -> u64 {
    let mpidr: u64;
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) }
    mpidr & 0xFF_00FF_FFFF
}

/// Use the same slot-to-affinity mapping for PSCI and both SGI interfaces.
pub fn core_mpidr(slot: usize) -> Option<u64> {
    super::psci::CPUS.get(slot).map(|c| c.mpidr.load(Ordering::Acquire)).filter(|&m| m != u64::MAX)
}

#[cfg(feature = "gic-v3")]
/// `reg` of an `arm,gic-v3` node: distributor first, redistributors second, as kernel virtual
/// addresses. The CPU interface is system registers (`ICC_*_EL1`, written here by encoding).
pub struct GicV3Controller {
    pub gicd: u64,
    pub gicr: u64,
    /// Bytes of the redistributor region (0: unknown, scan until `GICR_TYPER.Last`).
    pub gicr_len: u64,
}

#[cfg(feature = "gic-v3")]
impl GicV3Controller {
    /// The redistributor serving the core `mpidr`, matched on `GICR_TYPER[63:32]` against its
    /// full affinity, never a core number: the RK3399's A72 cores are Aff1 = 1, Aff0 = 0..1, and
    /// each Cortex-A55 of the RK3566 has its number in Aff1 with Aff0 = 0.
    pub fn redistributor_for(&self, mpidr: u64) -> Option<u64> {
        self.find_frame(|_, typer| gicr_typer_matches(typer, mpidr))
    }

    /// The first redistributor frame `wanted` takes, given its address and `GICR_TYPER`.
    fn find_frame(&self, mut wanted: impl FnMut(u64, u64) -> bool) -> Option<u64> {
        let limit = if self.gicr_len != 0 { self.gicr_len } else { GICR_MAX_FRAMES * 0x2_0000 };
        let mut off = 0;
        // A frame is at least 128 KiB (`gicr_stride`), which bounds the walk.
        for _ in 0..limit.div_ceil(0x2_0000) {
            if off >= limit {
                break;
            }
            let frame = self.gicr + off;
            let typer = unsafe { read64(frame, GICR_TYPER) };
            if wanted(frame, typer) {
                return Some(frame);
            }
            if typer & GICR_TYPER_LAST != 0 {
                break;
            }
            off += gicr_stride(typer);
        }
        None
    }

    fn local_redistributor(&self) -> Option<u64> {
        self.redistributor_for(read_mpidr())
    }

    fn wait_rwp(&self) {
        for _ in 0..WAKE_SPINS {
            if unsafe { read32(self.gicd, GICD_CTLR) } & GICD_CTLR_RWP == 0 {
                return;
            }
            core::hint::spin_loop();
        }
    }

    /// Every SPI masked, that in force, and then neither pending nor active.
    fn quiet_distributor(&self) {
        let regs = 1..self.lines().min(1020) / 32;
        // SAFETY: the distributor's registers, within the lines it implements.
        unsafe {
            for reg in regs.clone() {
                write32(self.gicd, GICD_ICENABLER + u64::from(reg) * 4, u32::MAX);
            }
            self.wait_rwp();
            for (off, value) in regs.flat_map(clear_writes) {
                write32(self.gicd, off, value);
            }
        }
    }

    /// The same for the SGIs and PPIs of the core behind the redistributor `rd`.
    fn quiet_redistributor(rd: u64) {
        let sgi = rd + GICR_SGI_FRAME;
        // SAFETY: a frame `find_frame` or `redistributor_for` found.
        unsafe {
            write32(sgi, GICD_ICENABLER, u32::MAX);
            for _ in 0..WAKE_SPINS {
                if read32(rd, GICR_CTLR) & GICR_CTLR_RWP == 0 { break; }
                core::hint::spin_loop();
            }
            for (off, value) in clear_writes(0) {
                write32(sgi, off, value);
            }
        }
    }

    /// Leaves nothing enabled, pending or active for the next kernel, which may be an
    /// older one that clears less itself. The devices are stopped, the other cores parked and
    /// interrupts masked at this one.
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    pub fn quiet_for_handoff(&self) {
        self.quiet_distributor();
        let _ = self.find_frame(|frame, _| { Self::quiet_redistributor(frame); false });
        // SAFETY: a barrier only: the writes are complete before the jump.
        unsafe { asm!("dsb sy", "isb", options(nostack, preserves_flags)) }
    }

    /// Interrupt lines the distributor implements.
    pub fn lines(&self) -> u32 {
        ((unsafe { read32(self.gicd, GICD_TYPER) } & 0x1F) + 1) * 32
    }

    /// The distributor, once, from the boot core: every SPI non-secure group 1, masked, neither
    /// pending nor active, whatever the last kernel left, at the default priority and routed to
    /// the boot core by affinity.
    ///
    /// # Safety
    /// Programs the interrupt hardware; interrupts must be masked at the CPU.
    pub unsafe fn init_distributor(&self) {
        write32(self.gicd, GICD_CTLR, 0);
        self.wait_rwp();
        let lines = self.lines().min(1020);
        let boot = gicd_irouter(read_mpidr());
        for reg in 1..lines / 32 {
            write32(self.gicd, GICD_IGROUPR + u64::from(reg) * 4, 0xFFFF_FFFF);
        }
        self.quiet_distributor();
        let prio = u32::from_ne_bytes([GIC_PRIORITY; 4]);
        for irq in (32..lines).step_by(4) {
            write32(self.gicd, GICD_IPRIORITYR + u64::from(irq), prio);
        }
        for irq in 32..lines {
            write64(self.gicd, GICD_IROUTER + u64::from(irq) * 8, boot);
        }
        write32(self.gicd, GICD_CTLR, GICD_CTLR_ARE_NS | GICD_CTLR_ENABLE_GRP1NS);
        self.wait_rwp();
    }

    /// This core's redistributor and CPU interface: wake it, drop what the last kernel left
    /// pending or active, SGIs enabled, PPIs masked until a driver enables them, priorities set,
    /// group 1 on.
    ///
    /// # Safety
    /// As `init_distributor`, on the core being set up.
    pub unsafe fn init_cpu(&self) -> Result<(), HalError> {
        let rd = self.local_redistributor().ok_or(HalError::NotFound)?;
        write32(rd, GICR_WAKER, read32(rd, GICR_WAKER) & !GICR_WAKER_PROCESSOR_SLEEP);
        let mut awake = false;
        for _ in 0..WAKE_SPINS {
            if read32(rd, GICR_WAKER) & GICR_WAKER_CHILDREN_ASLEEP == 0 {
                awake = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !awake {
            return Err(HalError::Io);
        }
        let sgi = rd + GICR_SGI_FRAME;
        write32(sgi, GICD_IGROUPR, 0xFFFF_FFFF);
        Self::quiet_redistributor(rd);
        write32(sgi, GICD_ISENABLER, 0x0000_FFFF);
        let prio = u32::from_ne_bytes([GIC_PRIORITY; 4]);
        for i in 0..8 {
            write32(sgi, GICD_IPRIORITYR + i * 4, prio);
        }
        asm!(
            "mrs {t}, S3_0_C12_C12_5", // ICC_SRE_EL1
            "orr {t}, {t}, #1",
            "msr S3_0_C12_C12_5, {t}",
            "isb",
            "msr S3_0_C4_C6_0, {pmr}", // ICC_PMR_EL1
            "msr S3_0_C12_C12_3, xzr", // ICC_BPR1_EL1
            "msr S3_0_C12_C12_4, xzr", // ICC_CTLR_EL1: EOImode 0
            "mov {t}, #1",
            "msr S3_0_C12_C12_7, {t}", // ICC_IGRPEN1_EL1
            "isb",
            t = out(reg) _,
            pmr = in(reg) GIC_PMR,
            options(nomem, nostack),
        );
        Ok(())
    }
}

#[cfg(feature = "gic-v3")]
impl IrqController for GicV3Controller {
    unsafe fn init(&self) -> Result<(), HalError> {
        self.init_distributor();
        self.init_cpu()
    }
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one system-register read"))]
    #[cfg_attr(relax, makepad::irq_context)]
    fn ack(&self) -> Option<u32> {
        let id: u64;
        unsafe { asm!("mrs {}, S3_0_C12_C12_0", out(reg) id, options(nomem, nostack)) } // ICC_IAR1_EL1
        let id = id as u32 & 0xFF_FFFF;
        (id < GIC_SPURIOUS).then_some(id)
    }
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one system-register write"))]
    #[cfg_attr(relax, makepad::irq_context)]
    fn eoi(&self, irq: u32) {
        unsafe { asm!("msr S3_0_C12_C12_1, {}", "isb", in(reg) u64::from(irq), options(nomem, nostack)) } // ICC_EOIR1_EL1
    }
    fn enable(&self, irq: u32) {
        let bit = 1 << (irq % 32);
        unsafe {
            if irq < 32 {
                if let Some(rd) = self.local_redistributor() {
                    write32(rd + GICR_SGI_FRAME, GICD_ISENABLER, bit);
                }
            } else {
                write32(self.gicd, GICD_ISENABLER + u64::from(irq / 32) * 4, bit);
            }
        }
    }
    fn disable(&self, irq: u32) {
        let bit = 1 << (irq % 32);
        unsafe {
            if irq < 32 {
                if let Some(rd) = self.local_redistributor() {
                    write32(rd + GICR_SGI_FRAME, GICD_ICENABLER, bit);
                }
            } else {
                write32(self.gicd, GICD_ICENABLER + u64::from(irq / 32) * 4, bit);
            }
        }
    }
    /// SGI `vector` to core slot `target_core`, addressed by its full affinity (Aff1 in
    /// `ICC_SGI1R_EL1[23:16]`), so an A53 reaches an A72 in the other cluster.
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "barrier, one system-register write, barrier"))]
    fn send_ipi(&self, target_core: u32, vector: u8) {
        let Some(value) = core_mpidr(target_core as usize).and_then(|m| icc_sgi1r(m, vector)) else { return };
        unsafe { asm!("dsb ishst", "msr S3_0_C12_C11_5, {}", "isb", in(reg) value, options(nomem, nostack)) }
    }
}

/// The installed distributor and its CPU interface (v2) or redistributors (v3).
static GIC_D: AtomicU64 = AtomicU64::new(0);
static GIC_R: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "gic-v3")]
static GIC_R_LEN: AtomicU64 = AtomicU64::new(0);
static SGI_COUNT: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];
static SPURIOUS: AtomicU64 = AtomicU64::new(0);

// Best-effort samples, readable even when the interrupted CPU holds the scheduler lock.
pub(super) static LAST_IRQ_ELR: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];
pub(super) static LAST_IRQ_LR: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];
pub(super) static LAST_IRQ_SP: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];
pub(super) static LAST_IRQ_FP: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];
pub(super) static LAST_IRQ_NS: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];

/// Publishes the controller the board found, for every core and the interrupt vector.
#[cfg(all(feature = "gic-v3", not(feature = "board-apple")))]
pub fn install_gic(gic: &GicV3Controller) {
    GIC_D.store(gic.gicd, Ordering::Release);
    GIC_R.store(gic.gicr, Ordering::Release);
    GIC_R_LEN.store(gic.gicr_len, Ordering::Release);
}

#[cfg(feature = "gic-v3")]
pub fn gic() -> Option<GicV3Controller> {
    let gicd = GIC_D.load(Ordering::Acquire);
    (gicd != 0).then(|| GicV3Controller { gicd, gicr: GIC_R.load(Ordering::Acquire), gicr_len: GIC_R_LEN.load(Ordering::Acquire) })
}

/// Masks a device line at the distributor, complete before an end-of-interrupt that follows.
#[cfg(any(all(feature = "board-rk3399", not(feature = "board-apple")), feature = "board-rk3566"))]
pub fn mask_line(intid: u32) {
    if let Some(gic) = gic() {
        gic.disable(intid);
        // SAFETY: a barrier only.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
    }
}

/// Unmasks a device line at the distributor. The write has reached it when this returns, so a
/// look at the device that follows cannot miss a completion the interrupt will not report.
#[cfg(any(all(feature = "board-rk3399", not(feature = "board-apple")), feature = "board-rk3566"))]
pub fn unmask_line(intid: u32) {
    if let Some(gic) = gic() {
        gic.enable(intid);
        // SAFETY: a barrier, and a read of the register just written.
        unsafe {
            asm!("dsb sy", options(nostack, preserves_flags));
            read32(gic.gicd, GICD_ISENABLER + u64::from(intid / 32) * 4);
        }
    }
}

/// Whether this core takes no interrupts now.
#[cfg(feature = "board-rk3566")]
pub fn is_masked() -> bool {
    let daif: u64;
    // SAFETY: reads this core's interrupt masks.
    unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    daif & (1 << 7) != 0
}

#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
unsafe fn gic400_at(dist: u64, cpu: u64) -> gic400::GicV2Controller<PhysMmio> {
    // SAFETY: the caller holds permanent Device mappings for both apertures.
    // Shared configuration is serialized by boot, SGI/PPI and GICC accesses are banked.
    gic400::GicV2Controller {
        dist: unsafe { PhysMmio::new(dist as usize, 0x1000) },
        cpu: unsafe { PhysMmio::new(cpu as usize, 0x1000) },
        target_mask: |slot| core_mpidr(slot).and_then(super::psci::affinity::target_mask),
    }
}

/// # Safety
/// The boot CPU owns the GIC and MIP apertures and has IRQs masked.
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub unsafe fn init_gic400(dtb: &DtbView) -> Result<u32, HalError> {
    let node = dtb.find_by_compatible("arm,gic-400").filter(|n| n.is_enabled()).ok_or(HalError::NotFound)?;
    let map = |index| {
        let (pa, len) = node.reg_translated(index).ok_or(HalError::InvalidArg)?;
        if pa < 0x10_0000_0000 || pa >= 1 << 40 || pa % 4096 != 0 || len < 4096 {
            return Err(HalError::InvalidArg);
        }
        super::mmu::map_mmio(pa, 4096)
    };
    let dist = map(0)?;
    let cpu = map(1)?;
    if dist == cpu { return Err(HalError::InvalidArg); }
    // SAFETY: both pages are mapped Device, and the BSP owns setup.
    let controller = unsafe { gic400_at(dist, cpu) };
    unsafe { controller.init()?; }
    for bridge in gic400::Mip::discover(dtb).into_iter().flatten() {
        let va = super::mmu::map_mmio(bridge.pa, 0xc0)?;
        // SAFETY: each bridge has a distinct Device aperture owned by the boot CPU.
        let regs = unsafe { PhysMmio::new(va as usize, 0xc0) };
        bridge.configure(&regs, &controller, 0)?;
    }
    // SAFETY: finish device writes before releasing the GIC to other CPUs.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
    GIC_R.store(cpu, Ordering::Relaxed);
    GIC_D.store(dist, Ordering::Release);
    Ok(controller.lines())
}

#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub fn gic() -> Option<gic400::GicV2Controller<PhysMmio>> {
    let dist = GIC_D.load(Ordering::Acquire);
    // SAFETY: init_gic400 publishes the permanent mappings through GIC_D.
    (dist != 0).then(|| unsafe { gic400_at(dist, GIC_R.load(Ordering::Relaxed)) })
}

/// SGIs taken by core slot `slot` since boot.
pub fn sgi_count(slot: usize) -> u64 {
    SGI_COUNT.get(slot).map_or(0, |c| c.load(Ordering::Relaxed))
}

/// The IRQ vector: everything pending, acknowledged and ended one by one.
pub const SGI_RESCHED: u8 = 0;
pub const SGI_KICK: u8 = 1;

#[cfg_attr(relax, makepad::irq_context)]
pub(super) fn enter_irq(frame: &super::vectors::TrapFrame) -> IrqDepthGuard<super::Arm64> {
    let guard = IrqDepthGuard::enter();
    let c = super::core_index();
    if c < super::MAX_CPUS {
        LAST_IRQ_ELR[c].store(frame.elr, Ordering::Relaxed);
        LAST_IRQ_LR[c].store(frame.x[30], Ordering::Relaxed);
        LAST_IRQ_SP[c].store(frame.sp_el0, Ordering::Relaxed);
        LAST_IRQ_FP[c].store(frame.x[29], Ordering::Relaxed);
        LAST_IRQ_NS[c].store(super::timer::monotonic_ns(), Ordering::Relaxed);
    }
    guard
}

#[cfg_attr(relax, makepad::irq_context)]
pub fn handle_irq(frame: &mut super::vectors::TrapFrame) {
    let guard = enter_irq(frame);
    #[cfg(feature = "board-apple")]
    if super::apple_aic::media::ack() {
        drop(guard);
        super::sched_arm64::dispatch_after_irq(frame);
        return;
    }
    let Some(gic) = gic() else {
        // Without a GIC (e.g. Apple Silicon where timers and IPIs use FIQ), keep IRQ masked in
        // SPSR so an unacknowledged level-triggered external IRQ can never storm across ERET.
        frame.spsr |= 1 << 7;
        return;
    };
    let c = super::core_index();
    // One full set of private interrupts per pass. A pending source will retrigger after ERET.
    let handled = drain_bounded(32, || gic.ack(), |raw| {
        // GICv2 SGIs carry a source CPU in IAR[12:10]. Dispatch only the
        // INTID but preserve the full acknowledgement until EOI.
        #[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
        let id = raw & 0x3ff;
        #[cfg(feature = "gic-v3")]
        let id = raw;
        match id {
            0..=15 => {
                if id == u32::from(SGI_RESCHED) { super::sched_arm64::request_resched(); }
                if let Some(count) = SGI_COUNT.get(c) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
            TIMER_PPI_INTID => {
                super::timer::on_tick();
                #[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
                if c == 0 { super::board::rpi5::heartbeat(); }
                #[cfg(feature = "board-rk3566")]
                if c == 0 { super::board::rk3566::heartbeat(); }
            }
            #[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
            32.. if super::board::rpi5::peripherals::handle_irq(id) => {}
            #[cfg(feature = "board-rk3566")]
            32.. if super::board::rk3566::irq_line::handle_irq(id) => {}
            _ => {
                // An attachment's line goes through its route; anything else is masked.
                #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
                let routed = crate::drv::irq::DEVICES.dispatch(RouteId(id as u16), raw, super::timer::monotonic_ns()).is_some();
                #[cfg(not(all(feature = "board-rk3399", not(feature = "board-apple"))))]
                let routed = false;
                if !routed {
                    gic.disable(id);
                    #[cfg(feature = "gic-v3")]
                    // SAFETY: complete the mask write before EOI can reassert a level interrupt.
                    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
                }
            }
        }
        // A route gives its acknowledgement back unchanged, so every source ends the same way.
        gic.eoi(raw);
    });
    if handled == 0 {
        SPURIOUS.fetch_add(1, Ordering::Relaxed);
    }
    drop(guard);
    super::sched_arm64::dispatch_after_irq(frame);
}
