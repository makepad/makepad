//! Day-1 HAL traits and value types. x86_64 implements them in Slice 0; Apple Silicon (16 KiB
//! pages, AIC, DART), Raspberry Pi 5 (GIC-400) and others plug in behind the same traits.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhysAddr(pub u64);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct VirtAddr(pub u64);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DmaAddr(pub u64);

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreRole {
    OsJit = 0,
    HardRt = 1,
}

impl CoreRole {
    pub const fn from_u8(v: u8) -> Self {
        if v == 1 {
            Self::HardRt
        } else {
            Self::OsJit
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeProt {
    None = 0,     // P=0
    ReadOnly = 1, // P=1, RW=0, NX=1
    ReadExec = 2, // P=1, RW=0, NX=0
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtFaultReason {
    None = 0,
    HeapAllocInRtMode = 1,
    BlockingLockInRtMode = 2,
    JitCompileInRtMode = 3,
    WatchdogDeadlineMissed = 4,
    PageFaultInRtMode = 5,
    StackOverflowInRtMode = 6,
}

pub use makepad_os_abi::hal::*;

/// Status returned by the host's `mkp_getrandom_crypto`. Check the flag before
/// calling the PAL, which can also serve timer-seeded bytes to non-crypto users.
/// A separate success bit keeps empty reads unambiguous.
pub fn getrandom_crypto_status(boot_flags: u32, len: usize, getrandom: impl FnOnce() -> usize) -> u32 {
    u32::from(boot_flags & crate::abi::BOOT_FLAG_HW_CSPRNG != 0 && getrandom() == len)
}

/// Request hardware-seeded bytes from the resident MakepadOS host.
#[cfg(makepad_os)]
pub fn try_fill_crypto(dst: &mut [u8]) -> bool {
    extern "C" {
        fn mkp_getrandom_crypto(dst: *mut u8, len: usize) -> u32;
    }
    // SAFETY: the host writes at most len bytes synchronously to this exclusive slice.
    unsafe { mkp_getrandom_crypto(dst.as_mut_ptr(), dst.len()) == 1 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaPerms {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

/// Page permissions and cache mode. `validate_wx` is the one place the W^X rule is decided.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageFlags(pub u32);

impl PageFlags {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXEC: Self = Self(1 << 2);
    pub const HUGE_2M: Self = Self(1 << 3);
    pub const GLOBAL: Self = Self(1 << 4);
    pub const CACHE_MASK: u32 = 0b11 << 5;
    pub const CACHE_WB: Self = Self(0 << 5);
    pub const CACHE_WC: Self = Self(1 << 5);
    pub const CACHE_UC: Self = Self(2 << 5);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    pub const fn cache_mode(self) -> u32 {
        (self.0 & Self::CACHE_MASK) >> 5
    }
    pub const fn validate_wx(self) -> Result<Self, HalError> {
        if self.contains(Self::WRITE) && self.contains(Self::EXEC) {
            Err(HalError::WxViolation)
        } else {
            Ok(self)
        }
    }
}

pub trait Arch {
    const PAGE_SIZE: usize; // 4096 on x86_64 / standard ARM64; 16384 on Apple Silicon
    const PAGE_SHIFT: usize; // 12 or 14

    fn read_timestamp_ticks() -> u64;
    /// Runs on each contended IRQ-lock spin with local interrupts disabled. x86_64 services
    /// pending TLB shootdowns here. ARM64 broadcasts its invalidations in hardware.
    #[inline(always)]
    fn spin_wait_hook() {}
    /// This CPU's lock validator, once its per-CPU state has been installed.
    /// A ranked guard must finish within the same phase of per-CPU initialization.
    #[inline(always)]
    fn lock_state() -> Option<&'static crate::lockdep::LockCheckState> {
        None
    }
    /// Whether this CPU is executing Hard-RT work. Kernels can install the global
    /// RT-mode hook or read their per-CPU flag directly.
    #[inline(always)]
    fn in_rt_mode() -> bool {
        crate::sync::in_rt_mode()
    }
    fn pause();
    fn halt();
    fn disable_irqs() -> usize;
    fn restore_irqs(saved: usize);
    fn enable_irqs();
    fn local_core_id() -> u32;
    /// # Safety
    /// `va` must be an address whose translation the caller owns.
    unsafe fn tlb_invalidate_page(va: VirtAddr);
    /// # Safety
    /// `va..va+len` must be mapped.
    unsafe fn icache_sync_range(va: VirtAddr, len: usize);
}

pub trait IrqController {
    /// # Safety
    /// Programs interrupt hardware; call once per core with interrupts disabled.
    unsafe fn init(&self) -> Result<(), HalError>;
    fn ack(&self) -> Option<u32>;
    fn eoi(&self, irq: u32);
    fn enable(&self, irq: u32);
    fn disable(&self, irq: u32);
    fn send_ipi(&self, target_core: u32, vector: u8);
}

pub trait IommuDomain {
    fn map_dma(&self, phys: PhysAddr, len: usize, perms: DmaPerms) -> Result<DmaAddr, HalError>;
    fn unmap_dma(&self, dma: DmaAddr, len: usize) -> Result<(), HalError>;
}

/// Pass-through IOMMU used on x86_64 in Slice 0; replaced by Apple DART / VT-d later.
pub struct IdentityIommu;

impl IommuDomain for IdentityIommu {
    fn map_dma(&self, phys: PhysAddr, len: usize, _perms: DmaPerms) -> Result<DmaAddr, HalError> {
        if len == 0 {
            return Err(HalError::InvalidArg);
        }
        Ok(DmaAddr(phys.0))
    }
    fn unmap_dma(&self, _dma: DmaAddr, len: usize) -> Result<(), HalError> {
        if len == 0 {
            return Err(HalError::InvalidArg);
        }
        Ok(())
    }
}

pub trait SafetyWatchdog {
    fn arm_deadline_ns(&self, core_id: u32, timeout_ns: u64);
    fn kick(&self, core_id: u32);
    fn disarm(&self, core_id: u32);
    fn trigger_safe_stop(&self, reason: RtFaultReason) -> !;
}

/// Transactional live-patch slot for a driver entry point.
///
/// `fallback_entry` always holds the last entry known to be healthy. A candidate published by
/// `stage_and_activate` runs at once; until `confirm_healthy`, `rollback_to_previous` puts the
/// fallback back atomically. One writer stages, confirms or rolls back at a time; any number of
/// readers call `current_entry`.
#[repr(C, align(64))]
pub struct RollbackSlot {
    pub epoch: AtomicU64,
    pub active_entry: AtomicU64,
    pub fallback_entry: AtomicU64,
    pub state: AtomicU32, // 0=Stable, 1=PendingConfirm, 2=RolledBack
}

impl RollbackSlot {
    pub const STATE_STABLE: u32 = 0;
    pub const STATE_PENDING: u32 = 1;
    pub const STATE_ROLLED_BACK: u32 = 2;

    pub const fn new(initial_entry: u64) -> Self {
        Self {
            epoch: AtomicU64::new(0),
            active_entry: AtomicU64::new(initial_entry),
            fallback_entry: AtomicU64::new(initial_entry),
            state: AtomicU32::new(Self::STATE_STABLE),
        }
    }

    /// Publishes `candidate_entry`, keeping the current entry as the fallback. Fails while an
    /// earlier candidate is still unconfirmed.
    pub fn stage_and_activate(&self, candidate_entry: u64) -> Result<u64, HalError> {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            if state == Self::STATE_PENDING {
                return Err(HalError::AlreadyMapped);
            }
            match self.state.compare_exchange(state, Self::STATE_PENDING, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(s) => state = s,
            }
        }
        let current = self.active_entry.load(Ordering::Acquire);
        self.fallback_entry.store(current, Ordering::Release);
        self.active_entry.store(candidate_entry, Ordering::Release);
        Ok(self.epoch.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Commits the active candidate: it becomes the fallback.
    pub fn confirm_healthy(&self, expected_epoch: u64) -> Result<(), HalError> {
        if self.epoch.load(Ordering::Acquire) != expected_epoch || self.state.load(Ordering::Acquire) != Self::STATE_PENDING {
            return Err(HalError::InvalidArg);
        }
        self.fallback_entry.store(self.active_entry.load(Ordering::Acquire), Ordering::Release);
        self.state.store(Self::STATE_STABLE, Ordering::Release);
        Ok(())
    }

    /// Puts the fallback back and advances the epoch. Returns the restored entry.
    pub fn rollback_to_previous(&self) -> u64 {
        let restored = self.fallback_entry.load(Ordering::Acquire);
        self.active_entry.store(restored, Ordering::Release);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.state.store(Self::STATE_ROLLED_BACK, Ordering::Release);
        restored
    }

    pub fn current_entry(&self) -> u64 {
        self.active_entry.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_flags_enforces_wx_invariant() {
        let rx = PageFlags::READ.union(PageFlags::EXEC);
        let rw = PageFlags::READ.union(PageFlags::WRITE);
        let wx = PageFlags::WRITE.union(PageFlags::EXEC);
        assert_eq!(rx.validate_wx(), Ok(rx), "READ|EXEC is allowed");
        assert_eq!(rw.validate_wx(), Ok(rw), "READ|WRITE is allowed");
        assert_eq!(wx.validate_wx(), Err(HalError::WxViolation), "WRITE|EXEC is refused");
        assert_eq!(rx.union(PageFlags::WRITE).validate_wx(), Err(HalError::WxViolation), "READ|WRITE|EXEC is refused");
        assert_eq!(rw.union(PageFlags::CACHE_WC).cache_mode(), 1);
        assert_eq!(rw.union(PageFlags::CACHE_UC).cache_mode(), 2);
        assert!(rw.union(PageFlags::HUGE_2M).contains(PageFlags::HUGE_2M));
        assert!(!rw.contains(PageFlags::EXEC));

        let iommu = IdentityIommu;
        assert_eq!(iommu.map_dma(PhysAddr(0x1000), 4096, DmaPerms::ReadWrite), Ok(DmaAddr(0x1000)));
        assert_eq!(iommu.map_dma(PhysAddr(0x1000), 0, DmaPerms::ReadOnly), Err(HalError::InvalidArg));
        assert_eq!(iommu.unmap_dma(DmaAddr(0x1000), 4096), Ok(()));
    }

    #[test]
    fn rollback_slot_commit_and_rollback_lifecycle() {
        let slot = RollbackSlot::new(0x1000);
        assert_eq!(slot.current_entry(), 0x1000);

        // Stage a candidate: it is live, the old entry is the fallback.
        let e1 = slot.stage_and_activate(0x2000).unwrap();
        assert_eq!(e1, 1);
        assert_eq!(slot.current_entry(), 0x2000, "the candidate is active at once");
        assert_eq!(slot.fallback_entry.load(Ordering::Acquire), 0x1000, "the old entry is kept");
        assert_eq!(slot.stage_and_activate(0x3000), Err(HalError::AlreadyMapped), "no nested unconfirmed stage");

        // Roll back: the old entry is active again and the epoch moved.
        assert_eq!(slot.rollback_to_previous(), 0x1000);
        assert_eq!(slot.current_entry(), 0x1000);
        assert_eq!(slot.epoch.load(Ordering::Acquire), 2);
        assert_eq!(slot.state.load(Ordering::Acquire), RollbackSlot::STATE_ROLLED_BACK);
        assert_eq!(slot.confirm_healthy(2), Err(HalError::InvalidArg), "nothing is pending after a rollback");

        // Stage again and confirm: the candidate becomes the fallback.
        let e3 = slot.stage_and_activate(0x3000).unwrap();
        assert_eq!(e3, 3);
        assert_eq!(slot.confirm_healthy(e3 - 1), Err(HalError::InvalidArg), "a stale epoch cannot confirm");
        assert_eq!(slot.confirm_healthy(e3), Ok(()));
        assert_eq!(slot.state.load(Ordering::Acquire), RollbackSlot::STATE_STABLE);
        assert_eq!(slot.fallback_entry.load(Ordering::Acquire), 0x3000, "confirm locks in the new fallback");
        assert_eq!(slot.rollback_to_previous(), 0x3000, "a rollback after a confirm keeps the confirmed entry");
        assert_eq!(core::mem::align_of::<RollbackSlot>(), 64);
    }
}
