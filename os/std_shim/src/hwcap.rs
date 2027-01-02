//! Linux `AT_HWCAP` / `AT_HWCAP2` synthesis from ARM64 EL1 ID registers.
//!
//! MakepadOS's resident image runs at EL1 and links Rust's Linux-target `std`
//! and Relax backend, which query `getauxval(AT_HWCAP / AT_HWCAP2)` for CPU
//! capabilities (notably ARMv8.1 LSE atomics vs ARMv8.0 LL/SC).

pub(crate) const AT_HWCAP: u64 = 16;
pub(crate) const AT_HWCAP2: u64 = 26;

#[cfg(any(test, target_arch = "aarch64"))]
mod arm64 {
    // Linux aarch64 AT_HWCAP bits.
    pub(super) const HWCAP_FP: u64 = 1 << 0;
    pub(super) const HWCAP_ASIMD: u64 = 1 << 1;
    pub(super) const HWCAP_AES: u64 = 1 << 3;
    pub(super) const HWCAP_PMULL: u64 = 1 << 4;
    pub(super) const HWCAP_SHA1: u64 = 1 << 5;
    pub(super) const HWCAP_SHA2: u64 = 1 << 6;
    pub(super) const HWCAP_CRC32: u64 = 1 << 7;
    pub(super) const HWCAP_ATOMICS: u64 = 1 << 8;
    pub(super) const HWCAP_FPHP: u64 = 1 << 9;
    pub(super) const HWCAP_ASIMDHP: u64 = 1 << 10;
    pub(super) const HWCAP_ASIMDRDM: u64 = 1 << 12;
    pub(super) const HWCAP_LRCPC: u64 = 1 << 15;
    pub(super) const HWCAP_DCPOP: u64 = 1 << 16;
    pub(super) const HWCAP_SHA3: u64 = 1 << 17;
    pub(super) const HWCAP_ASIMDDP: u64 = 1 << 20;
    pub(super) const HWCAP_SHA512: u64 = 1 << 21;
    pub(super) const HWCAP_ASIMDFHM: u64 = 1 << 23;
    pub(super) const HWCAP_ILRCPC: u64 = 1 << 26;
    pub(super) const HWCAP_FLAGM: u64 = 1 << 27;
    pub(super) const HWCAP_SB: u64 = 1 << 29;

    // Linux aarch64 AT_HWCAP2 bits.
    pub(super) const HWCAP2_DCPODP: u64 = 1 << 0;
    pub(super) const HWCAP2_FLAGM2: u64 = 1 << 7;
    pub(super) const HWCAP2_I8MM: u64 = 1 << 13;
    pub(super) const HWCAP2_BF16: u64 = 1 << 14;
    pub(super) const HWCAP2_RNG: u64 = 1 << 16;
    pub(super) const HWCAP2_LSE128: u64 = 1 << 47;

    #[inline]
    const fn ufield(reg: u64, shift: u32) -> u8 {
        ((reg >> shift) & 0xf) as u8
    }

    #[inline]
    const fn sfield(reg: u64, shift: u32) -> i8 {
        ((((reg >> shift) & 0xf) as i8) << 4) >> 4
    }

    /// Decodes standard ARMv8.0+ ID registers (`ID_AA64PFR0_EL1`,
    /// `ID_AA64ISAR0_EL1`, `ID_AA64ISAR1_EL1`) into Linux `(AT_HWCAP, AT_HWCAP2)`.
    pub(super) const fn from_id_regs(pfr0: u64, isar0: u64, isar1: u64) -> (u64, u64) {
        let mut hw = 0u64;
        let mut hw2 = 0u64;

        let fp = sfield(pfr0, 16);
        if fp >= 0 {
            hw |= HWCAP_FP;
            if fp >= 1 {
                hw |= HWCAP_FPHP;
            }
        }
        let asimd = sfield(pfr0, 20);
        if asimd >= 0 {
            hw |= HWCAP_ASIMD;
            if asimd >= 1 {
                hw |= HWCAP_ASIMDHP;
            }
        }

        let aes = ufield(isar0, 4);
        if aes >= 1 { hw |= HWCAP_AES; }
        if aes >= 2 { hw |= HWCAP_PMULL; }
        if ufield(isar0, 8) >= 1 { hw |= HWCAP_SHA1; }
        let sha2 = ufield(isar0, 12);
        if sha2 >= 1 { hw |= HWCAP_SHA2; }
        if sha2 >= 2 { hw |= HWCAP_SHA512; }
        if ufield(isar0, 16) >= 1 { hw |= HWCAP_CRC32; }
        let atomic = ufield(isar0, 20);
        if atomic >= 2 { hw |= HWCAP_ATOMICS; }
        if atomic >= 3 { hw2 |= HWCAP2_LSE128; }
        if ufield(isar0, 28) >= 1 { hw |= HWCAP_ASIMDRDM; }
        if ufield(isar0, 32) >= 1 { hw |= HWCAP_SHA3; }
        if ufield(isar0, 44) >= 1 { hw |= HWCAP_ASIMDDP; }
        if ufield(isar0, 48) >= 1 { hw |= HWCAP_ASIMDFHM; }
        let ts = ufield(isar0, 52);
        if ts >= 1 { hw |= HWCAP_FLAGM; }
        if ts >= 2 { hw2 |= HWCAP2_FLAGM2; }
        if ufield(isar0, 60) >= 1 { hw2 |= HWCAP2_RNG; }

        let dpb = ufield(isar1, 0);
        if dpb >= 1 { hw |= HWCAP_DCPOP; }
        if dpb >= 2 { hw2 |= HWCAP2_DCPODP; }
        let lrcpc = ufield(isar1, 20);
        if lrcpc >= 1 { hw |= HWCAP_LRCPC; }
        if lrcpc >= 2 { hw |= HWCAP_ILRCPC; }
        if ufield(isar1, 36) >= 1 { hw |= HWCAP_SB; }
        if ufield(isar1, 44) >= 1 { hw2 |= HWCAP2_BF16; }
        if ufield(isar1, 52) >= 1 { hw2 |= HWCAP2_I8MM; }

        (hw, hw2)
    }
}

#[cfg(all(not(test), target_arch = "aarch64"))]
pub(crate) fn read_hwcap() -> (u64, u64) {
    let (pfr0, isar0, isar1): (u64, u64, u64);
    // SAFETY: MakepadOS's resident image runs at EL1, where the mandatory
    // ARMv8.0 feature ID registers are readable without trapping.
    unsafe {
        core::arch::asm!("mrs {}, ID_AA64PFR0_EL1", out(reg) pfr0, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mrs {}, ID_AA64ISAR0_EL1", out(reg) isar0, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mrs {}, ID_AA64ISAR1_EL1", out(reg) isar1, options(nomem, nostack, preserves_flags));
    }
    arm64::from_id_regs(pfr0, isar0, isar1)
}

#[cfg(all(not(test), not(target_arch = "aarch64")))]
pub(crate) fn read_hwcap() -> (u64, u64) {
    (0, 0)
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::{arm64::*, AT_HWCAP, AT_HWCAP2};

    #[test]
    fn auxv_keys_match_linux_abi() {
        assert_eq!((AT_HWCAP, AT_HWCAP2), (16, 26));
    }

    #[test]
    fn armv8_0_without_lse_keeps_atomics_clear() {
        // Cortex-A53/A72 class: FP=0, AdvSIMD=0, AES=2, SHA1=1, SHA2=1, CRC32=1, Atomic=0.
        let pfr0 = 0u64;
        let isar0 = (2 << 4) | (1 << 8) | (1 << 12) | (1 << 16);
        let (hw, hw2) = from_id_regs(pfr0, isar0, 0);
        assert_ne!(hw & HWCAP_FP, 0);
        assert_ne!(hw & HWCAP_ASIMD, 0);
        assert_ne!(hw & HWCAP_AES, 0);
        assert_ne!(hw & HWCAP_PMULL, 0);
        assert_ne!(hw & HWCAP_SHA1, 0);
        assert_ne!(hw & HWCAP_SHA2, 0);
        assert_ne!(hw & HWCAP_CRC32, 0);
        assert_eq!(hw & HWCAP_ATOMICS, 0, "ARMv8.0 must not advertise LSE atomics");
        assert_eq!(hw & (HWCAP_FPHP | HWCAP_ASIMDHP), 0);
        assert_eq!(hw2, 0);
    }

    #[test]
    fn armv8_lse_and_extensions_decode_expected_hwcaps() {
        // Apple Silicon / modern ARM64: FP16, ASIMDHP, LSE, RDM, SHA3, DP, SHA512, FHM, FlagM2, RNG, BF16, I8MM, LRCPC2, SB.
        let pfr0 = (1 << 16) | (1 << 20);
        let isar0 = (2 << 4) | (1 << 8) | (2 << 12) | (1 << 16) | (2 << 20)
            | (1 << 28) | (1 << 32) | (1 << 44) | (1 << 48) | (2 << 52) | (1 << 60);
        let isar1 = (2 << 0) | (2 << 20) | (1 << 36) | (1 << 44) | (1 << 52);
        let (hw, hw2) = from_id_regs(pfr0, isar0, isar1);
        assert_ne!(hw & HWCAP_ATOMICS, 0, "Atomic=2 must advertise LSE HWCAP_ATOMICS");
        assert_ne!(hw & (HWCAP_FP | HWCAP_ASIMD | HWCAP_FPHP | HWCAP_ASIMDHP), 0);
        assert_ne!(hw & (HWCAP_AES | HWCAP_PMULL | HWCAP_SHA1 | HWCAP_SHA2 | HWCAP_SHA512 | HWCAP_CRC32), 0);
        assert_ne!(hw & (HWCAP_ASIMDRDM | HWCAP_SHA3 | HWCAP_ASIMDDP | HWCAP_ASIMDFHM | HWCAP_FLAGM), 0);
        assert_ne!(hw & (HWCAP_DCPOP | HWCAP_LRCPC | HWCAP_ILRCPC | HWCAP_SB), 0);
        assert_ne!(hw2 & (HWCAP2_DCPODP | HWCAP2_FLAGM2 | HWCAP2_I8MM | HWCAP2_BF16 | HWCAP2_RNG), 0);
        assert_eq!(hw2 & HWCAP2_LSE128, 0);
    }

    #[test]
    fn absent_fp_and_asimd_signed_nibble_0xf_stay_clear() {
        let pfr0 = (0xf << 16) | (0xf << 20);
        let (hw, hw2) = from_id_regs(pfr0, 0, 0);
        assert_eq!(hw, 0);
        assert_eq!(hw2, 0);
    }
}
