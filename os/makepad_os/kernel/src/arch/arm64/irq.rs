//! Interrupt controllers of the three arm64 machines Slice 0 prepares for, each with its
//! register layout behind the `IrqController` trait:
//!
//! * `GicV2Controller`: GIC-400, as in the Raspberry Pi 5 (BCM2712).
//! * `GicV3Controller`: the RK3399 (two clusters: redistributors matched by affinity, SPIs
//!   routed and SGIs sent by full affinity), QEMU `virt` and standard arm64 servers.
//! * `AppleAicController`: Apple Silicon (AICv1; AICv2 moves the event register).

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::arm64::{gicd_irouter, gicr_stride, gicr_typer_matches, icc_sgi1r, GICR_TYPER_LAST, TIMER_PPI_INTID};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hal::{HalError, IrqController};

unsafe fn read32(base: u64, off: u64) -> u32 {
    ((base + off) as *const u32).read_volatile()
}

unsafe fn write32(base: u64, off: u64, value: u32) {
    ((base + off) as *mut u32).write_volatile(value)
}

// --- GICv2 (GIC-400) --------------------------------------------------------------------------

const GICD_CTLR: u64 = 0x000;
const GICD_ISENABLER: u64 = 0x100;
const GICD_ICENABLER: u64 = 0x180;
const GICD_SGIR: u64 = 0xF00;
const GICC_CTLR: u64 = 0x000;
const GICC_PMR: u64 = 0x004;
const GICC_IAR: u64 = 0x00C;
const GICC_EOIR: u64 = 0x010;
/// Interrupt ids 1020..=1023 are special; 1023 means "nothing pending".
const GIC_SPURIOUS: u32 = 1020;

/// `reg` of an `arm,gic-400` node: distributor first, CPU interface second.
pub struct GicV2Controller {
    pub gicd: u64,
    pub gicc: u64,
}

impl IrqController for GicV2Controller {
    unsafe fn init(&self) -> Result<(), HalError> {
        write32(self.gicd, GICD_CTLR, 1);
        write32(self.gicc, GICC_PMR, 0xFF);
        write32(self.gicc, GICC_CTLR, 1);
        Ok(())
    }
    fn ack(&self) -> Option<u32> {
        let id = unsafe { read32(self.gicc, GICC_IAR) } & 0x3FF;
        (id < GIC_SPURIOUS).then_some(id)
    }
    fn eoi(&self, irq: u32) {
        unsafe { write32(self.gicc, GICC_EOIR, irq) }
    }
    fn enable(&self, irq: u32) {
        unsafe { write32(self.gicd, GICD_ISENABLER + u64::from(irq / 32) * 4, 1 << (irq % 32)) }
    }
    fn disable(&self, irq: u32) {
        unsafe { write32(self.gicd, GICD_ICENABLER + u64::from(irq / 32) * 4, 1 << (irq % 32)) }
    }
    fn send_ipi(&self, target_core: u32, vector: u8) {
        // SGI `vector` (0..=15) to the CPU-interface bit of `target_core`.
        unsafe { write32(self.gicd, GICD_SGIR, (1 << (16 + (target_core & 7))) | u32::from(vector & 0xF)) }
    }
}

// --- GICv3 ------------------------------------------------------------------------------------

const GICD_TYPER: u64 = 0x004;
const GICD_IGROUPR: u64 = 0x080;
const GICD_ICPENDR: u64 = 0x280;
const GICD_IPRIORITYR: u64 = 0x400;
const GICD_IROUTER: u64 = 0x6000;
const GICD_CTLR_RWP: u32 = 1 << 31;
const GICD_CTLR_ARE_NS: u32 = 1 << 4;
const GICD_CTLR_ENABLE_GRP1NS: u32 = 1 << 1;
const GICR_TYPER: u64 = 0x008;
/// SGIs and PPIs are configured in a redistributor's second 64 KiB frame.
const GICR_SGI_FRAME: u64 = 0x1_0000;
const GICR_WAKER: u64 = 0x014;
const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
/// Default priority of every interrupt; the mask lets anything above `GIC_PMR` through.
const GIC_PRIORITY: u8 = 0xA0;
const GIC_PMR: u64 = 0xF0;
/// Frames scanned when the device tree gives no redistributor region size.
const GICR_MAX_FRAMES: u64 = 64;
const WAKE_SPINS: u32 = 1_000_000;

fn read_mpidr() -> u64 {
    let mpidr: u64;
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) }
    mpidr & 0xFF_00FF_FFFF
}

unsafe fn read64(base: u64, off: u64) -> u64 {
    ((base + off) as *const u64).read_volatile()
}

unsafe fn write64(base: u64, off: u64, value: u64) {
    ((base + off) as *mut u64).write_volatile(value)
}

/// `MPIDR` of each core slot, so `send_ipi` can address a core by its kernel index. Slot 0 is
/// the boot core; PSCI bring-up fills the rest.
static CORE_MPIDR: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; super::MAX_CPUS];

pub fn set_core_mpidr(slot: usize, mpidr: u64) {
    if let Some(s) = CORE_MPIDR.get(slot) {
        s.store(mpidr, Ordering::Release);
    }
}

pub fn core_mpidr(slot: usize) -> Option<u64> {
    CORE_MPIDR.get(slot).map(|s| s.load(Ordering::Acquire)).filter(|&m| m != u64::MAX)
}

/// `reg` of an `arm,gic-v3` node: distributor first, redistributors second, as kernel virtual
/// addresses. The CPU interface is system registers (`ICC_*_EL1`, written here by encoding).
pub struct GicV3Controller {
    pub gicd: u64,
    pub gicr: u64,
    /// Bytes of the redistributor region (0: unknown, scan until `GICR_TYPER.Last`).
    pub gicr_len: u64,
}

impl GicV3Controller {
    /// The redistributor serving the core `mpidr`, matched on `GICR_TYPER[63:32]` against its
    /// full affinity: on the RK3399 the A72 cores are Aff1 = 1, Aff0 = 0..1, so their frames are
    /// not at the flat indices 4 and 5 a core number would give.
    pub fn redistributor_for(&self, mpidr: u64) -> Option<u64> {
        let limit = if self.gicr_len != 0 { self.gicr_len } else { GICR_MAX_FRAMES * 0x2_0000 };
        let mut off = 0;
        while off < limit {
            let frame = self.gicr + off;
            let typer = unsafe { read64(frame, GICR_TYPER) };
            if gicr_typer_matches(typer, mpidr) {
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

    /// Interrupt lines the distributor implements.
    pub fn lines(&self) -> u32 {
        ((unsafe { read32(self.gicd, GICD_TYPER) } & 0x1F) + 1) * 32
    }

    /// The distributor, once, from the boot core: every SPI non-secure group 1, masked, not
    /// pending, at the default priority and routed to the boot core by affinity.
    ///
    /// # Safety
    /// Programs the interrupt hardware; interrupts must be masked at the CPU.
    pub unsafe fn init_distributor(&self) {
        write32(self.gicd, GICD_CTLR, 0);
        self.wait_rwp();
        let lines = self.lines().min(1020);
        let boot = gicd_irouter(read_mpidr());
        for reg in 1..lines / 32 {
            let off = u64::from(reg) * 4;
            write32(self.gicd, GICD_IGROUPR + off, 0xFFFF_FFFF);
            write32(self.gicd, GICD_ICENABLER + off, 0xFFFF_FFFF);
            write32(self.gicd, GICD_ICPENDR + off, 0xFFFF_FFFF);
        }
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

    /// This core's redistributor and CPU interface: wake it, SGIs enabled, PPIs masked until a
    /// driver enables them, priorities set, group 1 on.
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
        write32(sgi, GICD_ICENABLER, 0xFFFF_0000);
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

impl IrqController for GicV3Controller {
    unsafe fn init(&self) -> Result<(), HalError> {
        self.init_distributor();
        self.init_cpu()
    }
    fn ack(&self) -> Option<u32> {
        let id: u64;
        unsafe { asm!("mrs {}, S3_0_C12_C12_0", out(reg) id, options(nomem, nostack)) } // ICC_IAR1_EL1
        let id = id as u32 & 0xFF_FFFF;
        (id < GIC_SPURIOUS).then_some(id)
    }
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
    fn send_ipi(&self, target_core: u32, vector: u8) {
        let Some(value) = core_mpidr(target_core as usize).and_then(|m| icc_sgi1r(m, vector)) else { return };
        unsafe { asm!("dsb ishst", "msr S3_0_C12_C11_5, {}", "isb", in(reg) value, options(nomem, nostack)) }
    }
}

/// The controller the kernel took over at boot (its distributor and redistributor bases).
static GIC_D: AtomicU64 = AtomicU64::new(0);
static GIC_R: AtomicU64 = AtomicU64::new(0);
static GIC_R_LEN: AtomicU64 = AtomicU64::new(0);
static SGI_COUNT: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];
static SPURIOUS: AtomicU64 = AtomicU64::new(0);

pub fn install_gic(gic: &GicV3Controller) {
    GIC_D.store(gic.gicd, Ordering::Release);
    GIC_R.store(gic.gicr, Ordering::Release);
    GIC_R_LEN.store(gic.gicr_len, Ordering::Release);
}

pub fn gic() -> Option<GicV3Controller> {
    let gicd = GIC_D.load(Ordering::Acquire);
    (gicd != 0).then(|| GicV3Controller { gicd, gicr: GIC_R.load(Ordering::Acquire), gicr_len: GIC_R_LEN.load(Ordering::Acquire) })
}

/// SGIs taken by core slot `slot` since boot.
pub fn sgi_count(slot: usize) -> u64 {
    SGI_COUNT.get(slot).map_or(0, |c| c.load(Ordering::Relaxed))
}

/// The IRQ vector: everything pending, acknowledged and ended one by one.
pub const SGI_RESCHED: u8 = 0;
pub const SGI_KICK: u8 = 1;

pub fn handle_irq(frame: &mut super::vectors::TrapFrame) {
    let Some(gic) = gic() else { return };
    let mut handled = 0;
    while let Some(id) = gic.ack() {
        match id {
            0..=15 => {
                if id == u32::from(SGI_RESCHED) { super::sched_arm64::request_resched(); }
                if let Some(c) = SGI_COUNT.get(super::core_index()) {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            }
            TIMER_PPI_INTID => super::timer::on_tick(),
            _ => {}
        }
        gic.eoi(id);
        handled += 1;
    }
    if handled == 0 {
        SPURIOUS.fetch_add(1, Ordering::Relaxed);
    }
    super::sched_arm64::after_irq(frame);
}

// --- Apple AIC --------------------------------------------------------------------------------

const AIC_EVENT_V1: u64 = 0x2004;
const AIC_EVENT_V2: u64 = 0xC000;
const AIC_IPI_SEND: u64 = 0x2008;
const AIC_IPI_ACK: u64 = 0x200C;
const AIC_IPI_MASK_CLR: u64 = 0x2028;
const AIC_MASK_SET: u64 = 0x4100;
const AIC_MASK_CLR: u64 = 0x4180;
const AIC_EVENT_TYPE_HW: u32 = 1;
const AIC_IPI_OTHER: u32 = 1 << 0;

/// `reg` of an `apple,aic` / `apple,aic2` node. Reading the event register acknowledges and
/// masks the interrupt it reports; unmasking it again is the end of interrupt.
pub struct AppleAicController {
    pub base: u64,
    pub version: u8,
}

impl AppleAicController {
    fn event_reg(&self) -> u64 {
        if self.version >= 2 {
            AIC_EVENT_V2
        } else {
            AIC_EVENT_V1
        }
    }
}

impl IrqController for AppleAicController {
    unsafe fn init(&self) -> Result<(), HalError> {
        write32(self.base, AIC_IPI_MASK_CLR, AIC_IPI_OTHER);
        Ok(())
    }
    fn ack(&self) -> Option<u32> {
        let event = unsafe { read32(self.base, self.event_reg()) };
        ((event >> 16) == AIC_EVENT_TYPE_HW).then_some(event & 0xFFFF)
    }
    fn eoi(&self, irq: u32) {
        unsafe {
            write32(self.base, AIC_IPI_ACK, AIC_IPI_OTHER);
            write32(self.base, AIC_MASK_CLR + u64::from(irq / 32) * 4, 1 << (irq % 32));
        }
    }
    fn enable(&self, irq: u32) {
        unsafe { write32(self.base, AIC_MASK_CLR + u64::from(irq / 32) * 4, 1 << (irq % 32)) }
    }
    fn disable(&self, irq: u32) {
        unsafe { write32(self.base, AIC_MASK_SET + u64::from(irq / 32) * 4, 1 << (irq % 32)) }
    }
    fn send_ipi(&self, target_core: u32, _vector: u8) {
        // AIC has one "other" IPI per core; which software vector it carries is the kernel's.
        unsafe { write32(self.base, AIC_IPI_SEND, 1 << (target_core & 31)) }
    }
}

// ----------------------------------------------------------------------------------------------

pub enum PlatformIrq {
    GicV2(GicV2Controller),
    GicV3(GicV3Controller),
    AppleAic(AppleAicController),
}

impl PlatformIrq {
    /// Picks the controller the device tree describes; its registers are reached at
    /// physical address + `va_offset` (the kernel's device window).
    pub fn probe(dtb: &DtbView, va_offset: u64) -> Option<Self> {
        if let Some(node) = dtb.find_by_compatible("arm,gic-v3") {
            let (gicr, gicr_len) = node.reg(1)?;
            return Some(Self::GicV3(GicV3Controller { gicd: node.reg(0)?.0 + va_offset, gicr: gicr + va_offset, gicr_len }));
        }
        if let Some(node) = dtb.find_by_compatible("arm,gic-400") {
            return Some(Self::GicV2(GicV2Controller { gicd: node.reg(0)?.0 + va_offset, gicc: node.reg(1)?.0 + va_offset }));
        }
        if let Some(node) = dtb.find_by_compatible("apple,aic2") {
            return Some(Self::AppleAic(AppleAicController { base: node.reg(0)?.0 + va_offset, version: 2 }));
        }
        let node = dtb.find_by_compatible("apple,aic")?;
        Some(Self::AppleAic(AppleAicController { base: node.reg(0)?.0 + va_offset, version: 1 }))
    }

    pub fn controller(&self) -> &dyn IrqController {
        match self {
            Self::GicV2(c) => c,
            Self::GicV3(c) => c,
            Self::AppleAic(c) => c,
        }
    }
}
