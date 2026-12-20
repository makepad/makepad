//! Cortex-A76 topology and PSCI calls from docs/hw-specs/rpi5-bcm2712-soc.md §2.3–2.5.
#![forbid(unsafe_code)]

use makepad_os_core::arm64::{psci_result, PsciError, PSCI_FEATURES};

const CORES: [u64; 4] = [0, 0x100, 0x200, 0x300];

/// The GIC target list uses CPU interface bits. A logical slot may have
/// been assigned in a different order by the firmware's CPU list.
pub fn target_mask(mpidr: u64) -> Option<u8> {
    let id = (mpidr >> 8) as usize;
    (CORES.get(id) == Some(&mpidr)).then(|| 1 << id)
}

/// Retain the DT order, even when firmware exposes only some cores.
pub fn cpu_list(out: &mut [u64], listed: usize) -> usize {
    if listed == 0 {
        let n = CORES.len().min(out.len());
        out[..n].copy_from_slice(&CORES[..n]);
        return n;
    }
    let mut n = 0;
    let mut seen = 0u8;
    for i in 0..listed.min(out.len()) {
        let Some(bit) = target_mask(out[i]) else { continue };
        if seen & bit == 0 {
            seen |= bit;
            out[n] = out[i];
            n += 1;
        }
    }
    n
}

const PSCI_SYSTEM_RESET2_64: u32 = 0xc400_0012;
const PSCI_SYSTEM_RESET2_32: u32 = 0x8400_0012;

/// Check the specific calling convention before passing the cookie. PSCI_FEATURES
/// and RESET2 status are signed 32-bit results, even with a 64-bit cookie.
pub fn reset2(reset_type: u32, cookie: u64, mut call: impl FnMut(u32, u64, u64, u64) -> i64) -> Result<(), PsciError> {
    for fid in [PSCI_SYSTEM_RESET2_64, PSCI_SYSTEM_RESET2_32] {
        if fid == PSCI_SYSTEM_RESET2_32 && cookie > u64::from(u32::MAX) {
            break;
        }
        let supported = call(PSCI_FEATURES, u64::from(fid), 0, 0) as i32;
        if supported == -1 { continue; }
        psci_result(i64::from(supported))?;
        let status = call(fid, u64::from(reset_type), cookie, 0) as i32;
        return psci_result(i64::from(status)).map(|_| ());
    }
    Err(PsciError::NotSupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aff1_controls_ipi_routing_independently_of_dtb_order() {
        let mut ids = [0x300, 0, 0x200, 0x200, 1, 0x400, 0x10100, u64::MAX];
        let n = cpu_list(&mut ids, 8);
        assert_eq!(&ids[..n], &[0x300, 0, 0x200]);
        assert_eq!(ids[..n].iter().copied().map(target_mask).collect::<Vec<_>>(), [Some(8), Some(1), Some(4)]);
        assert_eq!(cpu_list(&mut ids, 0), 4);
        assert_eq!(&ids[..4], &[0, 0x100, 0x200, 0x300]);
    }

    #[test]
    fn reset2_prefers_wide_abi_and_propagates_denied() {
        let mut calls = Vec::new();
        let status = reset2(0x8000_0000, 0x1_1234_5678, |fid, a, b, c| {
            calls.push((fid, a, b, c));
            if fid == PSCI_FEATURES { 0 } else { 0xffff_fffd }
        });
        assert_eq!(status, Err(PsciError::Denied));
        assert_eq!(calls, [(0x8400_000a, 0xc400_0012, 0, 0), (0xc400_0012, 0x8000_0000, 0x1_1234_5678, 0)]);
    }

    #[test]
    fn reset2_falls_back_only_when_cookie_fits() {
        let mut calls = Vec::new();
        let mut smc = |fid, a, b, c| {
            calls.push((fid, a, b, c));
            if a == 0xc400_0012 { 0xffff_ffff } else { 0 }
        };
        assert_eq!(reset2(0, 1 << 32, &mut smc), Err(PsciError::NotSupported));
        assert_eq!(reset2(0, 42, &mut smc), Ok(()));
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[2..], [(0x8400_000a, 0x8400_0012, 0, 0), (0x8400_0012, 0, 42, 0)]);
    }
}
