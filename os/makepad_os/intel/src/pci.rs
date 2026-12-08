//! Intel GPU PCI `0x8086` Device ID registry, `IntelGpuGen` taxonomy, `GMD_ID` decoder,
//! and BAR0 (`GTTMMADR`) / BAR2 (`GMADR` / `LMEM`) decoder.
//!
//! Matches `os/makepad_os/docs/hw/intel/catalog/pci_ids.toml` and `ip_versions.toml`.

use makepad_os_core::pci::{PciDeviceDesc, PCI_BAR_IO, PCI_BAR_UNASSIGNED};

use crate::IntelError;

/// Intel PCI Vendor ID (`0x8086`).
pub const PCI_VENDOR_INTEL: u16 = 0x8086;

/// Intel GPU hardware generation taxonomy supported by MakepadOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntelGpuGen {
    /// Gen12 / Xe-LP (Tiger Lake, Rocket Lake, Alder Lake, Raptor Lake, DG1; IP 12.0 / 12.10).
    Gen12XeLp,
    /// Xe-HPG (Intel Arc Alchemist A310/A380/A580/A750/A770, DG2; IP 12.55).
    XeHpg,
    /// Xe-LPG / Xe-LPG+ (Meteor Lake, Arrow Lake; IP 12.70 / 12.71 / 12.74).
    XeLpg,
    /// Xe2-LPG (Lunar Lake IP 20.04, Panther Lake Xe3 forward-compat IP 30.00).
    Xe2Lpg,
    /// Xe2-HPG (Intel Arc Battlemage B570/B580, BMG-G21; IP 20.01).
    Xe2Hpg,
}

impl IntelGpuGen {
    /// Default EU/XVE SIMD width for this generation (8 on Gen12/Xe-HPG/Xe-LPG, 16 on Xe2).
    pub const fn default_simd_width(self) -> u8 {
        match self {
            Self::Gen12XeLp | Self::XeHpg | Self::XeLpg => 8,
            Self::Xe2Lpg | Self::Xe2Hpg => 16,
        }
    }

    /// Maximum GRFs per hardware thread (128 on Gen12/Xe-HPG/Xe-LPG, 256 on Xe2).
    pub const fn max_grfs(self) -> u16 {
        match self {
            Self::Gen12XeLp | Self::XeHpg | Self::XeLpg => 128,
            Self::Xe2Lpg | Self::Xe2Hpg => 256,
        }
    }

    /// Byte width of one GRF register (32B on Gen12/Xe-HPG/Xe-LPG, 64B on Xe2).
    pub const fn grf_bytes(self) -> u8 {
        match self {
            Self::Gen12XeLp | Self::XeHpg | Self::XeLpg => 32,
            Self::Xe2Lpg | Self::Xe2Hpg => 64,
        }
    }

    /// True if hardware exposes the Load/Store Cache (`LSC`) dataport (`UGM`/`SLM`/`TGM`).
    pub const fn has_lsc(self) -> bool {
        !matches!(self, Self::Gen12XeLp)
    }

    /// True if hardware exposes a dedicated Compute Command Streamer (`CCS0` at `0x1A000`).
    pub const fn has_ccs(self) -> bool {
        !matches!(self, Self::Gen12XeLp)
    }

    /// True if hardware uses the XeHP/Xe2 TLB invalidation register (`0xCEF8`) vs Gen12 (`0xCED8`).
    pub const fn uses_xehp_tlb_inv(self) -> bool {
        matches!(self, Self::XeLpg | Self::Xe2Lpg | Self::Xe2Hpg)
    }

    /// True if hardware exposes live `GMD_ID` (`0x0D8C`) version discovery.
    pub const fn uses_gmd_id(self) -> bool {
        matches!(self, Self::XeLpg | Self::Xe2Lpg | Self::Xe2Hpg)
    }

    /// Infer [`IntelGpuGen`] from a decoded hardware `GMD_ID` (`arch`, `release`).
    pub const fn from_gmd_id(arch: u16, release: u8, is_discrete: bool) -> Option<Self> {
        match (arch, release) {
            (12, 0..=19) => Some(Self::Gen12XeLp),
            (12, 50..=59) => Some(Self::XeHpg),
            (12, 70..=79) => Some(Self::XeLpg),
            (20, 1) => Some(Self::Xe2Hpg),
            (20, 4) => Some(Self::Xe2Lpg),
            (20, _) => Some(if is_discrete { Self::Xe2Hpg } else { Self::Xe2Lpg }),
            (30, _) => Some(if is_discrete { Self::Xe2Hpg } else { Self::Xe2Lpg }),
            _ => None,
        }
    }
}

/// Decoded 32-bit `GMD_ID` graphics/media/display IP version register (`0x0D8C`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GmdId {
    /// Major IP architecture (`bits [31:22]`, e.g., `12`, `20`, `30`).
    pub arch: u16,
    /// Minor IP release (`bits [21:14]`, e.g., `0`, `55`, `70`, `71`, `1`, `4`).
    pub release: u8,
    /// Silicon stepping (`bits [5:0]`).
    pub step: u8,
}

impl GmdId {
    pub const fn new(arch: u16, release: u8, step: u8) -> Self {
        Self { arch, release, step }
    }

    /// Decode a raw 32-bit `GMD_ID` MMIO register value.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        if raw == 0 || raw == u32::MAX {
            return None;
        }
        let arch = ((raw >> 22) & 0x3FF) as u16;
        let release = ((raw >> 14) & 0xFF) as u8;
        let step = (raw & 0x3F) as u8;
        if arch == 0 {
            return None;
        }
        Some(Self { arch, release, step })
    }

    /// Encode into the 32-bit `GMD_ID` register format.
    pub const fn to_raw(self) -> u32 {
        (((self.arch & 0x3FF) as u32) << 22)
            | ((self.release as u32) << 14)
            | ((self.step & 0x3F) as u32)
    }
}

/// Static hardware profile keyed by Intel PCI `device_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelGpuProfile {
    pub device_id: u16,
    pub codename: &'static str,
    pub name: &'static str,
    pub gen: IntelGpuGen,
    pub is_integrated: bool,
    pub default_gmd_id: GmdId,
}

const fn prof(
    device_id: u16,
    codename: &'static str,
    name: &'static str,
    gen: IntelGpuGen,
    is_integrated: bool,
    arch: u16,
    release: u8,
) -> IntelGpuProfile {
    IntelGpuProfile {
        device_id,
        codename,
        name,
        gen,
        is_integrated,
        default_gmd_id: GmdId::new(arch, release, 0),
    }
}

/// Registry of 50 Intel Gen12/Xe-LP, Xe-HPG (Alchemist), Xe-LPG (MTL/ARL), and Xe2 (LNL/PTL/BMG) PCI IDs.
pub const INTEL_GPU_TABLE: &[IntelGpuProfile] = &[
    // --- Gen12 Xe-LP: Tiger Lake, DG1, Rocket Lake, Alder Lake, Raptor Lake ---
    prof(0x9A40, "TigerLake", "Intel Iris Xe Graphics (Tiger Lake-LP GT2)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x9A49, "TigerLake", "Intel Iris Xe Graphics (Tiger Lake-LP 96EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x9A60, "TigerLake", "Intel UHD Graphics (Tiger Lake-H GT1)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x9A68, "TigerLake", "Intel UHD Graphics (Tiger Lake-H 32EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x9A70, "TigerLake", "Intel UHD Graphics (Tiger Lake-H 16EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x9A78, "TigerLake", "Intel UHD Graphics (Tiger Lake-LP 48EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x4905, "DG1", "Intel Iris Xe MAX (DG1 Discrete)", IntelGpuGen::Gen12XeLp, false, 12, 10),
    prof(0x4906, "DG1", "Intel Iris Xe Pod (DG1 Discrete)", IntelGpuGen::Gen12XeLp, false, 12, 10),
    prof(0x4C8A, "RocketLake", "Intel UHD Graphics 750 (Rocket Lake-S)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x4C8B, "RocketLake", "Intel UHD Graphics 730 (Rocket Lake-S)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x4680, "AlderLakeS", "Intel UHD Graphics 770 (Alder Lake-S)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x4682, "AlderLakeS", "Intel UHD Graphics 730 (Alder Lake-S)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x4690, "AlderLakeS", "Intel UHD Graphics 770 (Alder Lake-S Refresh)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x4692, "AlderLakeS", "Intel UHD Graphics 730 (Alder Lake-S Refresh)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46A0, "AlderLakeP", "Intel Iris Xe Graphics (Alder Lake-P GT2)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46A6, "AlderLakeP", "Intel Iris Xe Graphics (Alder Lake-P 96EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46A8, "AlderLakeP", "Intel Iris Xe Graphics (Alder Lake-P 80EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46AA, "AlderLakeP", "Intel UHD Graphics (Alder Lake-P 64EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46B3, "AlderLakeP", "Intel UHD Graphics (Alder Lake-P 48EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46D0, "AlderLakeN", "Intel UHD Graphics (Alder Lake-N 32EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46D1, "AlderLakeN", "Intel UHD Graphics (Alder Lake-N 24EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0x46D2, "AlderLakeN", "Intel UHD Graphics (Alder Lake-N 16EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0xA780, "RaptorLakeS", "Intel UHD Graphics 770 (Raptor Lake-S)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0xA788, "RaptorLakeS", "Intel UHD Graphics (Raptor Lake-HX)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0xA7A0, "RaptorLakeP", "Intel Iris Xe Graphics (Raptor Lake-P 96EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0xA7A1, "RaptorLakeP", "Intel Iris Xe Graphics (Raptor Lake-U 96EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0xA7A8, "RaptorLakeP", "Intel Iris Xe Graphics (Raptor Lake-P 80EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    prof(0xA7A9, "RaptorLakeP", "Intel UHD Graphics (Raptor Lake-U 64EU)", IntelGpuGen::Gen12XeLp, true, 12, 0),
    // --- Xe-HPG: Intel Arc Alchemist (DG2) ---
    prof(0x56A0, "DG2-G10", "Intel Arc A770 (Alchemist Xe-HPG)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x56A1, "DG2-G10", "Intel Arc A750 (Alchemist Xe-HPG)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x56A2, "DG2-G10", "Intel Arc A580 (Alchemist Xe-HPG)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x56A5, "DG2-G11", "Intel Arc A380 (Alchemist Xe-HPG)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x56A6, "DG2-G11", "Intel Arc A310 (Alchemist Xe-HPG)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x5690, "DG2-G10M", "Intel Arc A770M (Alchemist Mobile)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x5691, "DG2-G10M", "Intel Arc A730M (Alchemist Mobile)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x5692, "DG2-G10M", "Intel Arc A550M (Alchemist Mobile)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x5693, "DG2-G11M", "Intel Arc A370M (Alchemist Mobile)", IntelGpuGen::XeHpg, false, 12, 55),
    prof(0x5694, "DG2-G11M", "Intel Arc A350M (Alchemist Mobile)", IntelGpuGen::XeHpg, false, 12, 55),
    // --- Xe-LPG / Xe-LPG+: Meteor Lake & Arrow Lake ---
    prof(0x7D40, "MeteorLake", "Intel Graphics (Meteor Lake-U Xe-LPG)", IntelGpuGen::XeLpg, true, 12, 70),
    prof(0x7D45, "MeteorLake", "Intel Graphics (Meteor Lake-P Xe-LPG)", IntelGpuGen::XeLpg, true, 12, 70),
    prof(0x7D55, "MeteorLake", "Intel Arc Graphics (Meteor Lake-H Xe-LPG)", IntelGpuGen::XeLpg, true, 12, 70),
    prof(0x7DD5, "MeteorLake", "Intel Arc Graphics (Meteor Lake Embedded)", IntelGpuGen::XeLpg, true, 12, 70),
    prof(0x7D51, "ArrowLake", "Intel Arc 140T/130T (Arrow Lake-H Xe-LPG+)", IntelGpuGen::XeLpg, true, 12, 74),
    prof(0x7D67, "ArrowLake", "Intel Graphics (Arrow Lake-S Xe-LPG)", IntelGpuGen::XeLpg, true, 12, 71),
    prof(0x7DD1, "ArrowLake", "Intel Graphics (Arrow Lake-U Xe-LPG+)", IntelGpuGen::XeLpg, true, 12, 74),
    // --- Xe2-LPG: Lunar Lake & Panther Lake ---
    prof(0x64A0, "LunarLake", "Intel Arc 140V/130V (Lunar Lake Xe2-LPG)", IntelGpuGen::Xe2Lpg, true, 20, 4),
    prof(0x6420, "LunarLake", "Intel Arc Graphics (Lunar Lake-M Xe2-LPG)", IntelGpuGen::Xe2Lpg, true, 20, 4),
    prof(0x64B0, "LunarLake", "Intel Arc Graphics (Lunar Lake-V Xe2-LPG)", IntelGpuGen::Xe2Lpg, true, 20, 4),
    prof(0xB080, "PantherLake", "Intel Arc Graphics (Panther Lake Xe3/Xe2-compat)", IntelGpuGen::Xe2Lpg, true, 30, 0),
    prof(0xB081, "PantherLake", "Intel Graphics (Panther Lake-U Xe3/Xe2-compat)", IntelGpuGen::Xe2Lpg, true, 30, 0),
    // --- Xe2-HPG: Intel Arc Battlemage (BMG-G21) ---
    prof(0xE20B, "BMG-G21", "Intel Arc B580 (Battlemage Xe2-HPG)", IntelGpuGen::Xe2Hpg, false, 20, 1),
    prof(0xE20C, "BMG-G21", "Intel Arc B570 (Battlemage Xe2-HPG)", IntelGpuGen::Xe2Hpg, false, 20, 1),
    prof(0xE202, "BMG-G21", "Intel Arc Battlemage (BMG-G21 Engineering)", IntelGpuGen::Xe2Hpg, false, 20, 1),
    prof(0xE212, "BMG-G21", "Intel Arc Pro Battlemage (BMG-G21 Workstation)", IntelGpuGen::Xe2Hpg, false, 20, 1),
];

/// Look up an Intel GPU profile by PCI `device_id`.
pub fn lookup_profile(device_id: u16) -> Option<IntelGpuProfile> {
    INTEL_GPU_TABLE.iter().copied().find(|p| p.device_id == device_id)
}

/// Fallback profile for an unrecognized Intel `0x8086` display controller (refined by `GMD_ID` at init).
pub fn fallback_profile(device_id: u16) -> IntelGpuProfile {
    IntelGpuProfile {
        device_id,
        codename: "IntelXeUnknown",
        name: "Intel Graphics (Unknown Gen12/Xe SKU)",
        gen: IntelGpuGen::XeLpg,
        is_integrated: true,
        default_gmd_id: GmdId::new(12, 70, 0),
    }
}

/// Decoded Intel GPU PCIe BAR layout (`BAR0` = `GTTMMADR`, `BAR2` = `GMADR` / `LMEM`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelPciBars {
    /// Physical base of BAR0 `GTTMMADR` (lower half MMIO, upper half GGTT PTEs).
    pub gttmmadr_phys: u64,
    /// Total BAR0 size in bytes (typically 16 MiB).
    pub gttmmadr_size: u64,
    /// Byte offset inside BAR0 where the 64-bit GGTT PTE array starts (`gttmmadr_size / 2`).
    pub ggtt_offset: u64,
    /// Byte size of the GGTT PTE array (`gttmmadr_size / 2`, 8 bytes per 4 KiB page).
    pub ggtt_size: u64,
    /// Physical base of BAR2 (`GMADR` aperture on iGPU or `LMEM` VRAM on discrete Arc).
    pub gmadr_phys: u64,
    /// Size of BAR2 in bytes (`0` if unassigned).
    pub gmadr_size: u64,
}

impl IntelPciBars {
    /// Validate and decode BAR0 (`GTTMMADR`) and BAR2 (`GMADR`/`LMEM`) from `PciDeviceDesc`.
    pub fn from_desc(desc: &PciDeviceDesc) -> Result<Self, IntelError> {
        if desc.vendor_id != PCI_VENDOR_INTEL {
            return Err(IntelError::NotIntelDevice { vendor_id: desc.vendor_id });
        }
        let bar0 = desc.bars[0];
        if bar0.phys == 0
            || bar0.size < (2 << 20)
            || (bar0.flags & (PCI_BAR_IO | PCI_BAR_UNASSIGNED)) != 0
        {
            return Err(IntelError::InvalidBar("Intel BAR0 (GTTMMADR) missing or < 2 MiB"));
        }
        let half = bar0.size / 2;
        let bar2 = desc.bars[2];
        let (gmadr_phys, gmadr_size) = if bar2.phys != 0
            && bar2.size != 0
            && (bar2.flags & (PCI_BAR_IO | PCI_BAR_UNASSIGNED)) == 0
        {
            (bar2.phys, bar2.size)
        } else {
            (0, 0)
        };
        Ok(Self {
            gttmmadr_phys: bar0.phys,
            gttmmadr_size: bar0.size,
            ggtt_offset: half,
            ggtt_size: half,
            gmadr_phys,
            gmadr_size,
        })
    }
}
