//! Intel Forcewake power-domain acquisition and RAII release guard.
//!
//! Intel GT blocks power-gate aggressively into RC6. Any GT/Render/Media MMIO read or write
//! outside display space must hold the matching Forcewake domain so registers do not return
//! `0` or `0xFFFF_FFFF`.
//!
//! Reference: `os/makepad_os/docs/hw/intel/pci-and-gtt-ppgtt.md` (`intel.pci-and-gtt-ppgtt r1`).

use makepad_os_core::drv::{Clock, Mmio};

use crate::regs::fw;
use crate::{poll, IntelError};

/// Bounded Forcewake ACK wait timeout (50 ms).
pub const FORCEWAKE_TIMEOUT_NS: u64 = 50_000_000;
/// Polling granularity while waiting for Forcewake ACK (1 us).
pub const FORCEWAKE_STEP_NS: u64 = 1_000;

/// Intel GT power domains controlled via masked Forcewake request/ACK registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForcewakeDomain {
    /// Render slice domain (`RCS0`, 3D pipeline, EU/XVE state).
    Render,
    /// Common GT domain (`BCS0`, `CCS0`, `GMD_ID`, `GFX_TLB_INV`, GuC).
    Gt,
    /// Media VDBOX domain.
    Media,
}

impl ForcewakeDomain {
    /// `(request_mmio_offset, ack_mmio_offset)` for this Forcewake domain.
    #[inline]
    pub const fn regs(self) -> (u32, u32) {
        match self {
            Self::Render => (fw::FORCEWAKE_RENDER_REQ, fw::FORCEWAKE_RENDER_ACK),
            Self::Gt => (fw::FORCEWAKE_GT_REQ, fw::FORCEWAKE_GT_ACK),
            Self::Media => (fw::FORCEWAKE_MEDIA_REQ, fw::FORCEWAKE_MEDIA_ACK),
        }
    }
}

/// Bitmask of Forcewake domains to hold together in one [`ForcewakeGuard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForcewakeMask(u8);

impl ForcewakeMask {
    pub const RENDER: Self = Self(1 << 0);
    pub const GT: Self = Self(1 << 1);
    pub const MEDIA: Self = Self(1 << 2);
    pub const RENDER_AND_GT: Self = Self((1 << 0) | (1 << 1));
    pub const ALL: Self = Self((1 << 0) | (1 << 1) | (1 << 2));

    #[inline]
    pub const fn contains(self, d: ForcewakeDomain) -> bool {
        let bit = match d {
            ForcewakeDomain::Render => 1 << 0,
            ForcewakeDomain::Gt => 1 << 1,
            ForcewakeDomain::Media => 1 << 2,
        };
        (self.0 & bit) != 0
    }
}

/// Acquire a single Forcewake domain and poll its ACK bit until ready or timeout.
pub fn acquire_domain(
    mmio: &impl Mmio,
    clock: &impl Clock,
    domain: ForcewakeDomain,
) -> Result<(), IntelError> {
    let (req_reg, ack_reg) = domain.regs();
    mmio.w32(req_reg, fw::FW_REQ_SET);
    let ok = poll(clock, FORCEWAKE_TIMEOUT_NS, FORCEWAKE_STEP_NS, || {
        let v = mmio.r32(ack_reg);
        v != u32::MAX && (v & fw::FW_ACK_BIT) != 0
    });
    if !ok {
        // Best-effort clear on timeout so hardware is not left stuck with a dangling request.
        mmio.w32(req_reg, fw::FW_REQ_CLR);
        return Err(IntelError::ForcewakeTimeout(domain));
    }
    Ok(())
}

/// Release a previously acquired Forcewake domain.
pub fn release_domain(mmio: &impl Mmio, domain: ForcewakeDomain) {
    let (req_reg, _ack_reg) = domain.regs();
    mmio.w32(req_reg, fw::FW_REQ_CLR);
}

/// Safe RAII guard holding one or more Intel Forcewake domains, automatically releasing on `Drop`.
pub struct ForcewakeGuard<'a, M: Mmio> {
    mmio: &'a M,
    acquired: [Option<ForcewakeDomain>; 3],
}

impl<'a, M: Mmio> ForcewakeGuard<'a, M> {
    /// Acquire a single Forcewake domain and return an RAII guard that releases it on drop.
    pub fn acquire_one(
        mmio: &'a M,
        clock: &impl Clock,
        domain: ForcewakeDomain,
    ) -> Result<Self, IntelError> {
        acquire_domain(mmio, clock, domain)?;
        Ok(Self { mmio, acquired: [Some(domain), None, None] })
    }

    /// Acquire all domains in `mask`. If a later domain times out, earlier domains are cleanly released.
    pub fn acquire(
        mmio: &'a M,
        clock: &impl Clock,
        mask: ForcewakeMask,
    ) -> Result<Self, IntelError> {
        let mut guard = Self { mmio, acquired: [None, None, None] };
        let domains = [
            ForcewakeDomain::Gt,
            ForcewakeDomain::Render,
            ForcewakeDomain::Media,
        ];
        let mut slot = 0;
        for d in domains {
            if mask.contains(d) {
                acquire_domain(mmio, clock, d)?;
                guard.acquired[slot] = Some(d);
                slot += 1;
            }
        }
        Ok(guard)
    }

    /// Explicit release (equivalent to `drop(guard)`).
    pub fn release(self) {
        drop(self);
    }
}

impl<M: Mmio> Drop for ForcewakeGuard<'_, M> {
    fn drop(&mut self) {
        for slot in self.acquired.iter_mut().rev() {
            if let Some(d) = slot.take() {
                release_domain(self.mmio, d);
            }
        }
    }
}
