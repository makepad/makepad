//! Device-visible memory under `makepad_os_core::drv::dma::DmaLedger`, with this machine's
//! cache maintenance.
//!
//! One ledger records every buffer an attached device may touch. A driver grants each buffer it
//! gives a device ([`grant`]), hands it across with exactly the maintenance its memory needs
//! ([`to_device`], [`to_cpu`]), and takes it back for freeing only when the ledger agrees
//! ([`reclaim`]). A teardown that cannot prove the device stopped
//! quarantines the device's leases ([`quarantine`]); only a reset that stops the device's DMA
//! returns them ([`clear_after_reset`]). Every quarantine and clear writes a flight record.
//!
//! [`ArchCacheOps`] is the architecture's maintenance, statically dispatched: on aarch64
//! `DC CVAC` / `DC IVAC` / `DC CIVAC` by the data cache line `CTR_EL0` reports, then `DSB SY`;
//! on x86_64 `CLFLUSHOPT` (or `CLFLUSH`) by the line `CPUID` reports, then `MFENCE`, and
//! `SFENCE` for write-combined memory. The devices attached today sit behind an interconnect
//! that snoops the CPU's caches, so their handoffs need ordering only.

use super::record;
use crate::arch::CurrentArch;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::drv::dma::{CacheOps, CachePolicy, DmaDirection, DmaError, DmaLease, DmaLedger, DmaOutstanding, DmaRange, DmaState};
use makepad_os_core::drv::lifecycle::{DmaRetired, ResetToken};
use makepad_os_core::drv::resources::{DeviceId, DmaCoherency, DmaIsolation, DmaWindow, Generation};
use makepad_os_core::sync::IrqSpinLock;

/// What a device the kernel maps identity may be given: bus address = physical address up to
/// 48 bits, the CPU's caches snooped, contained only because the machine is trusted (no IOMMU
/// translates for it; x86_64 starts no device driver while one does).
pub const IDENTITY_WINDOW: DmaWindow = DmaWindow {
    bus_base: 0,
    len: 1 << 48,
    address_bits: 48,
    coherency: DmaCoherency::Coherent,
    isolation: DmaIsolation::IdentityTrusted,
};

/// Every buffer an attached device may touch, in one ledger: a reset or a teardown proves its
/// claims against the same record the handoffs move. Held for one ledger operation at a time,
/// never across a wait.
static LEDGER: IrqSpinLock<DmaLedger<16>, CurrentArch> = IrqSpinLock::new(DmaLedger::new());

/// Grants `len` bytes at bus address `bus` to `device`'s `generation` inside `window`. The
/// lease starts CPU-owned.
pub fn grant(device: DeviceId, generation: Generation, window: &DmaWindow, bus: u64, len: u64, direction: DmaDirection) -> Result<DmaLease, DmaError> {
    let policy = match window.coherency {
        DmaCoherency::Coherent => CachePolicy::Coherent,
        DmaCoherency::NonCoherent => CachePolicy::NonCoherentWriteBack,
    };
    LEDGER.lock().grant(device, generation, window, DmaRange { bus, len }, direction, policy, ArchCacheOps::line())
}

/// CPU-owned → device-owned, after the maintenance the lease's memory needs.
pub fn to_device(lease: &DmaLease) -> Result<(), DmaError> {
    let mut ledger = LEDGER.lock();
    let evidence = ledger.prepare_for_device(lease, &mut ArchCacheOps)?;
    ledger.hand_to_device(lease, evidence)
}

/// Device-owned → CPU-owned. Only after the device's completion for this lease.
pub fn to_cpu(lease: &DmaLease) -> Result<(), DmaError> {
    let mut ledger = LEDGER.lock();
    let evidence = ledger.prepare_for_cpu(lease, &mut ArchCacheOps)?;
    ledger.reacquire(lease, evidence)
}

/// Takes a lease back to free its memory: a device-owned one first returns to the CPU, which is
/// only right once the device is known to have stopped. A quarantined lease is refused.
pub fn reclaim(lease: DmaLease) -> Result<DmaRange, DmaError> {
    let device_owned = LEDGER.lock().state(&lease) == Some(DmaState::DeviceOwned);
    if device_owned {
        to_cpu(&lease)?;
    }
    LEDGER.lock().release(lease).map_err(|(_, e)| e)
}

/// The device's stop was never proved: every lease of `through` or older stays owned, whatever
/// its handle says, until a reset that stops its DMA. Returns the leases moved.
pub fn quarantine(device: DeviceId, through: Generation) -> usize {
    let mut ledger = LEDGER.lock();
    let moved = ledger.quarantine(device, through);
    record(ledger.flight(device));
    moved
}

/// The bytes of `device`'s quarantined leases.
pub fn quarantined_bytes(device: DeviceId) -> u64 {
    LEDGER.lock().quarantined_bytes(device)
}

/// The reset of `reset`'s device finished: retires every older lease, quarantined or not, and
/// proves none is left. The memory stays the driver's, to grant again to the new generation. A
/// reset scope that does not stop the device's DMA retires nothing while any of those leases is
/// still with the device.
pub fn clear_after_reset(reset: &ResetToken) -> Result<DmaRetired, DmaOutstanding> {
    let mut ledger = LEDGER.lock();
    let cleared = ledger.clear_after_reset(reset, |_| {});
    record(ledger.flight(reset.device()));
    cleared
}

/// Evidence that `device` released every lease of `through` and older.
pub fn retire(device: DeviceId, through: Generation) -> Result<DmaRetired, DmaOutstanding> {
    LEDGER.lock().retire(device, through)
}

/// The architecture's cache maintenance for device memory in the kernel's direct map.
pub struct ArchCacheOps;

/// The data cache line, probed once (0: not yet).
static LINE: AtomicU64 = AtomicU64::new(0);

#[cfg(target_arch = "aarch64")]
mod arch {
    use core::arch::asm;

    /// `CTR_EL0.DminLine`: log2 of the smallest data cache line, in 4-byte words.
    pub fn probe_line() -> u64 {
        let ctr: u64;
        // SAFETY: reads the cache type register, which EL1 may always read.
        unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
        4 << ((ctr >> 16) & 0xF)
    }

    pub fn cpu_alias(bus: u64) -> u64 {
        crate::arch::arm64::mmu::phys_to_virt(bus)
    }

    /// SAFETY (callers): `va` is a mapped kernel address of device memory the ledger granted.
    pub unsafe fn clean_line(va: u64) {
        unsafe { asm!("dc cvac, {}", in(reg) va, options(nostack, preserves_flags)) }
    }

    pub unsafe fn invalidate_line(va: u64) {
        unsafe { asm!("dc ivac, {}", in(reg) va, options(nostack, preserves_flags)) }
    }

    pub unsafe fn clean_invalidate_line(va: u64) {
        unsafe { asm!("dc civac, {}", in(reg) va, options(nostack, preserves_flags)) }
    }

    pub fn barrier() {
        // SAFETY: a full-system barrier, completing every maintenance before the device runs.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
    }

    pub fn wc_flush() {
        // SAFETY: drains buffered stores, write-combined ones included.
        unsafe { asm!("dsb st", options(nostack, preserves_flags)) }
    }
}

#[cfg(target_arch = "x86_64")]
mod arch {
    use core::arch::asm;
    use core::sync::atomic::{AtomicU8, Ordering};

    /// 0 unknown, 1 `CLFLUSH` only, 2 `CLFLUSHOPT`.
    static FLUSH: AtomicU8 = AtomicU8::new(0);

    /// `CPUID.1:EBX[15:8]`: the `CLFLUSH` line size in 8-byte units.
    pub fn probe_line() -> u64 {
        let (_, ebx, _, _) = crate::arch::x86_64::cpuid(1, 0);
        u64::from((ebx >> 8) & 0xFF).max(8) * 8
    }

    fn flush_opt() -> bool {
        let known = FLUSH.load(Ordering::Relaxed);
        if known != 0 {
            return known == 2;
        }
        let (_, ebx, _, _) = crate::arch::x86_64::cpuid(7, 0);
        let opt = ebx & (1 << 23) != 0;
        FLUSH.store(if opt { 2 } else { 1 }, Ordering::Relaxed);
        opt
    }

    pub fn cpu_alias(bus: u64) -> u64 {
        crate::mm::phys_to_virt(bus) as u64
    }

    /// x86 writes a dirty line back as it evicts it, and has no invalidate that discards: every
    /// maintenance is a flush. The ledger cleans before a device writes, so nothing dirty is
    /// left to land over the device's data.
    /// SAFETY (callers): `va` is a mapped kernel address of device memory the ledger granted.
    pub unsafe fn flush_line(va: u64) {
        if flush_opt() {
            unsafe { asm!("clflushopt [{}]", in(reg) va, options(nostack, preserves_flags)) }
        } else {
            unsafe { asm!("clflush [{}]", in(reg) va, options(nostack, preserves_flags)) }
        }
    }

    pub unsafe fn clean_line(va: u64) {
        unsafe { flush_line(va) }
    }

    pub unsafe fn invalidate_line(va: u64) {
        unsafe { flush_line(va) }
    }

    pub unsafe fn clean_invalidate_line(va: u64) {
        unsafe { flush_line(va) }
    }

    pub fn barrier() {
        // SAFETY: orders every earlier load, store and `CLFLUSHOPT` before what follows.
        unsafe { asm!("mfence", options(nostack, preserves_flags)) }
    }

    pub fn wc_flush() {
        // SAFETY: drains the write-combining buffers.
        unsafe { asm!("sfence", options(nostack, preserves_flags)) }
    }
}

impl ArchCacheOps {
    /// The maintenance granule: the data cache line.
    pub fn line() -> u64 {
        match LINE.load(Ordering::Relaxed) {
            0 => {
                let line = arch::probe_line();
                LINE.store(line, Ordering::Relaxed);
                line
            }
            line => line,
        }
    }

    /// Runs `op` on every line `range` touches, through the kernel's alias of it.
    fn by_line(range: DmaRange, op: unsafe fn(u64)) {
        let line = Self::line();
        let start = arch::cpu_alias(range.bus);
        let end = start.saturating_add(range.len);
        let mut va = start & !(line - 1);
        while va < end {
            // SAFETY: the ledger granted `range`, which the direct map covers, and every line
            // visited overlaps it.
            unsafe { op(va) };
            va += line;
        }
    }
}

impl CacheOps for ArchCacheOps {
    fn clean(&mut self, range: DmaRange) {
        Self::by_line(range, arch::clean_line);
    }
    fn invalidate(&mut self, range: DmaRange) {
        Self::by_line(range, arch::invalidate_line);
    }
    fn clean_invalidate(&mut self, range: DmaRange) {
        Self::by_line(range, arch::clean_invalidate_line);
    }
    fn barrier(&mut self) {
        arch::barrier();
    }
    fn wc_flush(&mut self) {
        arch::wc_flush();
    }
}
