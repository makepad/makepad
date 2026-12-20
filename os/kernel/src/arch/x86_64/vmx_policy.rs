//! Pure VMX entry policy, also exercised directly on the host.

use core::sync::atomic::{AtomicU64, Ordering};

// VMCS addresses are page aligned. A sender may cancel a request only
// before its receiver has set this bit.
pub(crate) const CLEAR_BUSY: u64 = 1;

pub(crate) fn claim_clear(mailbox: &AtomicU64) -> Option<u64> {
    let pa = mailbox.load(Ordering::Acquire);
    if pa == 0 || pa & CLEAR_BUSY != 0 {
        return None;
    }
    mailbox.compare_exchange(pa, pa | CLEAR_BUSY, Ordering::AcqRel, Ordering::Acquire).ok()
}

/// This kernel exposes four-level paging, so bit 47 must sign-extend to bit 63.
pub(crate) fn valid_msr_addresses(kernel_gs_base: u64, lstar: u64, cstar: u64, sfmask: u64) -> bool {
    [kernel_gs_base, lstar, cstar].into_iter().all(|addr| matches!(addr >> 47, 0 | 0x1_ffff))
        && sfmask >> 32 == 0
}

/// A VPID is nonzero and unique within an epoch. A CPU entering a different
/// epoch must flush first, including when an older vCPU resumes on that CPU.
pub(crate) fn vpid_epoch(ticket: u64) -> (u16, u64) {
    const COUNT: u64 = u16::MAX as u64;
    ((ticket % COUNT) as u16 + 1, ticket / COUNT)
}

pub(crate) fn host_nmi(reason: u64, info: u64) -> bool {
    const VALID: u64 = 1 << 31;
    const NMI: u64 = (2 << 8) | 2;
    (reason & (VALID | 0xffff)) == 0 && (info & (VALID | 0x7ff)) == (VALID | NMI)
}

#[test]
fn vmx_canonical_msr_validation_test() {
    const LOW_END: u64 = (1 << 47) - 1;
    const HIGH_START: u64 = !LOW_END;
    for valid in [0, LOW_END, HIGH_START, u64::MAX] {
        assert!(valid_msr_addresses(valid, valid, valid, u32::MAX as u64));
    }
    for bad in [LOW_END + 1, 1 << 48, HIGH_START - 1, 1 << 63] {
        assert!(!valid_msr_addresses(bad, 0, 0, 0));
        assert!(!valid_msr_addresses(0, bad, 0, 0));
        assert!(!valid_msr_addresses(0, 0, bad, 0));
    }
    assert!(!valid_msr_addresses(0, 0, 0, 1 << 32));
}

#[test]
fn vpid_wrap_and_host_nmi() {
    assert_eq!(vpid_epoch(0), (1, 0));
    assert_eq!(vpid_epoch(65534), (65535, 0));
    assert_eq!(vpid_epoch(65535), (1, 1));
    assert_eq!(vpid_epoch(131070), (1, 2));
    assert!(host_nmi(0, 0x8000_0202));
    assert!(!host_nmi(0, 0x202));
    assert!(!host_nmi(0, 0x8000_0302));
    assert!(!host_nmi(1, 0x8000_0202));
    assert!(!host_nmi(1 << 31, 0x8000_0202));
}

#[test]
fn vmclear_claim_excludes_timeout_and_nested_service() {
    let mailbox = AtomicU64::new(0);
    assert_eq!(claim_clear(&mailbox), None);
    mailbox.store(0x1000, Ordering::Release);
    assert_eq!(claim_clear(&mailbox), Some(0x1000));
    assert_eq!(claim_clear(&mailbox), None);
    assert!(mailbox.compare_exchange(0x1000, 0, Ordering::AcqRel, Ordering::Acquire).is_err());
    mailbox.store(0, Ordering::Release);
    mailbox.store(0x2000, Ordering::Release);
    assert!(mailbox.compare_exchange(0x1000, 0, Ordering::AcqRel, Ordering::Acquire).is_err());
    assert_eq!(claim_clear(&mailbox), Some(0x2000));
}
