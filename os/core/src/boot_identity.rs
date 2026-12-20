//! Typed identities a boot stage compares before it enters the next one.
//!
//! The same fact is numbered differently by different records: BootInfo calls x86-64 `1`
//! (`BootArch`), the resident identity descriptor calls AArch64 `1`. Every comparison goes
//! through [`Architecture`] and [`PageSize`], never through the raw numbers.
#![forbid(unsafe_code)]

use crate::abi::BootArch;

/// The resident identity descriptor's architecture codes (`MkpJitIdentity::arch_id`).
pub const RESIDENT_ARCH_AARCH64: u32 = 1;
pub const RESIDENT_ARCH_X86_64: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    X86_64,
    Aarch64,
}

impl Architecture {
    pub const fn from_boot(arch: BootArch) -> Self {
        match arch {
            BootArch::X86_64 => Self::X86_64,
            BootArch::Aarch64 => Self::Aarch64,
        }
    }

    /// BootInfo's raw `arch` field.
    pub const fn from_boot_code(code: u32) -> Option<Self> {
        match code {
            c if c == BootArch::X86_64 as u32 => Some(Self::X86_64),
            c if c == BootArch::Aarch64 as u32 => Some(Self::Aarch64),
            _ => None,
        }
    }

    pub const fn boot(self) -> BootArch {
        match self {
            Self::X86_64 => BootArch::X86_64,
            Self::Aarch64 => BootArch::Aarch64,
        }
    }

    pub const fn from_resident_code(code: u32) -> Option<Self> {
        match code {
            RESIDENT_ARCH_X86_64 => Some(Self::X86_64),
            RESIDENT_ARCH_AARCH64 => Some(Self::Aarch64),
            _ => None,
        }
    }

    pub const fn resident_code(self) -> u32 {
        match self {
            Self::X86_64 => RESIDENT_ARCH_X86_64,
            Self::Aarch64 => RESIDENT_ARCH_AARCH64,
        }
    }
}

/// A translation granule MakepadOS boots with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageSize {
    shift: u8,
}

impl PageSize {
    pub const K4: Self = Self { shift: 12 };
    pub const K16: Self = Self { shift: 14 };
    pub const K64: Self = Self { shift: 16 };

    pub const fn from_shift(shift: u8) -> Option<Self> {
        match shift {
            12 | 14 | 16 => Some(Self { shift }),
            _ => None,
        }
    }

    /// BootInfo's `page_size` field, in bytes.
    pub const fn from_bytes(bytes: u32) -> Option<Self> {
        if !bytes.is_power_of_two() {
            return None;
        }
        Self::from_shift(bytes.trailing_zeros() as u8)
    }

    pub const fn shift(self) -> u8 { self.shift }
    pub const fn bytes(self) -> u32 { 1 << self.shift }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Digest(pub [u8; 32]);

/// One executable generation's identity: the kernel, the resident with its statically linked
/// shim, and the ABIs and formats they agree on. A manifest states it; the loader measures it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutableIdentity {
    pub kernel_digest: Digest,
    pub resident_digest: Digest,
    pub shim_abi_version: u32,
    pub pal_version: u32,
    pub arch: Architecture,
    pub page_size: PageSize,
    /// The block store's on-disk format (`store::STORE_VERSION`), not the Relax cache epoch.
    pub store_schema: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn architecture_codes_translate_and_never_compare_raw() {
        for arch in [Architecture::X86_64, Architecture::Aarch64] {
            assert_eq!(Architecture::from_boot(arch.boot()), arch);
            assert_eq!(Architecture::from_boot_code(arch.boot() as u32), Some(arch));
            assert_eq!(Architecture::from_resident_code(arch.resident_code()), Some(arch));
        }
        // The same number names different machines in the two records.
        assert_eq!(BootArch::X86_64 as u32, RESIDENT_ARCH_AARCH64);
        assert_ne!(Architecture::from_boot_code(1), Architecture::from_resident_code(1));
        assert_eq!((Architecture::from_boot_code(0), Architecture::from_resident_code(3)), (None, None));
    }

    #[test]
    fn page_sizes_are_the_supported_granules() {
        assert_eq!(PageSize::from_bytes(4096), Some(PageSize::K4));
        assert_eq!(PageSize::from_bytes(16384).map(PageSize::shift), Some(14));
        assert_eq!(PageSize::K64.bytes(), 65536);
        for bytes in [0, 8192, 4097, 1 << 31] {
            assert_eq!(PageSize::from_bytes(bytes), None, "{bytes}");
        }
        assert_eq!(PageSize::from_shift(13), None);
    }
}
