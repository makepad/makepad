//! AMD GPU PCI device registry, architecture family classification, and PCIe BAR decoding.
//!
//! Reference: `os/makepad_os/docs/hw/amd/catalog/pci_ids.toml` and `amd.pci-discovery-and-ip-table r1`.

use makepad_os_core::pci::{PciBar, PciDeviceDesc, PCI_BAR_IO, PCI_BAR_UNASSIGNED, PCI_CLASS_DISPLAY};

use crate::AmdError;

/// PCI Vendor ID for AMD / ATI display & GPU devices.
pub const PCI_VENDOR_AMD: u16 = 0x1002;
/// PCI Vendor ID for AMD root complexes, CPU data fabric, and FCH southbridge peripherals.
pub const PCI_VENDOR_AMD_FCH: u16 = 0x1022;

/// Major AMD GPU architecture generations supported by MakepadOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AmdGpuFamily {
    /// GCN5 / Vega APUs (Raven/Picasso V1000/R1000, Renoir/Lucienne/Cezanne/Barcelo V2000/R2000) & Vega dGPUs.
    Gfx9Vega,
    /// RDNA2 APUs (Van Gogh, Rembrandt V3000/6000, Mendocino, Raphael) & Navi 21/22/23/24 dGPUs.
    Gfx10_3Rdna2,
    /// RDNA3 APUs (Phoenix/Phoenix2/Hawk Point 7000/8000) & Navi 31/32/33 dGPUs.
    Gfx11Rdna3,
    /// RDNA3.5 APUs (Strix Point, Strix Halo, Krackan Point Ryzen AI 300 / Embedded).
    Gfx11_5Rdna3_5,
    /// RDNA4 dGPUs (Navi 44 / Navi 48).
    Gfx12Rdna4,
}

impl AmdGpuFamily {
    /// Default shader wave width for this GPU family (`64` for GCN5, `32` for RDNA2..4).
    pub const fn default_wave_size(self) -> u8 {
        match self {
            Self::Gfx9Vega => 64,
            Self::Gfx10_3Rdna2 | Self::Gfx11Rdna3 | Self::Gfx11_5Rdna3_5 | Self::Gfx12Rdna4 => 32,
        }
    }

    /// True if this family uses the RDNA (`GFX10+`) unified register/descriptor/PM4 model.
    pub const fn is_rdna(self) -> bool {
        !matches!(self, Self::Gfx9Vega)
    }

    /// Canonical `MKPAMD1` architecture code used by `makepad-os-amd-isa`.
    pub const fn isa_arch_code(self) -> u16 {
        match self {
            Self::Gfx9Vega => 0x0900,
            Self::Gfx10_3Rdna2 => 0x1030,
            Self::Gfx11Rdna3 => 0x1100,
            Self::Gfx11_5Rdna3_5 => 0x1150,
            Self::Gfx12Rdna4 => 0x1200,
        }
    }

    /// Derive family from an IP Discovery `GC` `(major, minor)` version.
    pub const fn from_gc_version(major: u8, minor: u8) -> Option<Self> {
        match (major, minor) {
            (9, _) => Some(Self::Gfx9Vega),
            (10, _) => Some(Self::Gfx10_3Rdna2),
            (11, 5) => Some(Self::Gfx11_5Rdna3_5),
            (11, _) => Some(Self::Gfx11Rdna3),
            (12, _) => Some(Self::Gfx12Rdna4),
            _ => None,
        }
    }
}

/// Static profile describing a known AMD GPU PCI device ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdGpuProfile {
    pub device_id: u16,
    pub codename: &'static str,
    pub name: &'static str,
    pub family: AmdGpuFamily,
    pub is_apu: bool,
    pub wave_size: u8,
    pub expected_gc_ver: (u8, u8, u8),
    pub expected_sdma_ver: (u8, u8, u8),
    pub expected_dcn_ver: (u8, u8, u8),
    /// True when firmware publishes the VRAM-top IP Discovery binary table.
    pub uses_ip_discovery: bool,
    /// Default BAR2 doorbell DWORD offset for CP GFX RB0.
    pub default_gfx_doorbell_dw: u32,
    /// Default BAR2 doorbell DWORD offset for SDMA0.
    pub default_sdma0_doorbell_dw: u32,
    /// Default BAR2 doorbell DWORD offset for Compute MEC queue 0.
    pub default_mec_doorbell_dw: u32,
}

const fn apu_gfx9(
    device_id: u16,
    codename: &'static str,
    name: &'static str,
    gc: (u8, u8, u8),
    sdma: (u8, u8, u8),
    dcn: (u8, u8, u8),
) -> AmdGpuProfile {
    AmdGpuProfile {
        device_id,
        codename,
        name,
        family: AmdGpuFamily::Gfx9Vega,
        is_apu: true,
        wave_size: 64,
        expected_gc_ver: gc,
        expected_sdma_ver: sdma,
        expected_dcn_ver: dcn,
        uses_ip_discovery: false,
        default_gfx_doorbell_dw: 0x040,
        default_sdma0_doorbell_dw: 0x1E0,
        default_mec_doorbell_dw: 0x048,
    }
}

const fn dgpu_gfx9(device_id: u16, codename: &'static str, name: &'static str) -> AmdGpuProfile {
    AmdGpuProfile {
        device_id,
        codename,
        name,
        family: AmdGpuFamily::Gfx9Vega,
        is_apu: false,
        wave_size: 64,
        expected_gc_ver: (9, 0, 0),
        expected_sdma_ver: (4, 0, 0),
        expected_dcn_ver: (1, 0, 0),
        uses_ip_discovery: false,
        default_gfx_doorbell_dw: 0x040,
        default_sdma0_doorbell_dw: 0x1E0,
        default_mec_doorbell_dw: 0x048,
    }
}

const fn rdna2_profile(
    device_id: u16,
    codename: &'static str,
    name: &'static str,
    is_apu: bool,
    gc: (u8, u8, u8),
    sdma: (u8, u8, u8),
    dcn: (u8, u8, u8),
) -> AmdGpuProfile {
    AmdGpuProfile {
        device_id,
        codename,
        name,
        family: AmdGpuFamily::Gfx10_3Rdna2,
        is_apu,
        wave_size: 32,
        expected_gc_ver: gc,
        expected_sdma_ver: sdma,
        expected_dcn_ver: dcn,
        uses_ip_discovery: true,
        default_gfx_doorbell_dw: 0x040,
        default_sdma0_doorbell_dw: 0x1E0,
        default_mec_doorbell_dw: 0x048,
    }
}

const fn rdna3_profile(
    device_id: u16,
    codename: &'static str,
    name: &'static str,
    family: AmdGpuFamily,
    is_apu: bool,
    gc: (u8, u8, u8),
    sdma: (u8, u8, u8),
    dcn: (u8, u8, u8),
) -> AmdGpuProfile {
    AmdGpuProfile {
        device_id,
        codename,
        name,
        family,
        is_apu,
        wave_size: 32,
        expected_gc_ver: gc,
        expected_sdma_ver: sdma,
        expected_dcn_ver: dcn,
        uses_ip_discovery: true,
        default_gfx_doorbell_dw: 0x040,
        default_sdma0_doorbell_dw: 0x1E0,
        default_mec_doorbell_dw: 0x048,
    }
}

/// Complete clean-room AMD GPU PCI ID table (Embedded APUs + discrete Radeon GPUs).
pub const AMD_GPU_PROFILES: &[AmdGpuProfile] = &[
    // --- GFX9 Vega APUs & dGPUs ---
    apu_gfx9(0x15DD, "Raven", "AMD Radeon Vega (Raven / Ryzen Embedded V1000)", (9, 1, 0), (4, 1, 0), (1, 0, 0)),
    apu_gfx9(0x15D8, "Picasso", "AMD Radeon Vega (Picasso / Raven2 / Ryzen Embedded R1000)", (9, 1, 0), (4, 1, 0), (1, 0, 1)),
    apu_gfx9(0x1636, "Renoir", "AMD Radeon Vega (Renoir / Ryzen Embedded V2000)", (9, 3, 0), (4, 1, 2), (2, 1, 0)),
    apu_gfx9(0x164C, "Lucienne", "AMD Radeon Vega (Lucienne)", (9, 3, 0), (4, 1, 2), (2, 1, 0)),
    apu_gfx9(0x1638, "Cezanne", "AMD Radeon Vega (Cezanne / Barcelo / Ryzen Embedded R2000)", (9, 3, 0), (4, 1, 2), (2, 1, 0)),
    dgpu_gfx9(0x687F, "Vega10", "AMD Radeon RX Vega 56/64 (Vega 10)"),
    dgpu_gfx9(0x66AF, "Vega20", "AMD Radeon VII (Vega 20)"),
    // --- GFX10.3 RDNA2 APUs ---
    rdna2_profile(0x163F, "VanGogh", "AMD Radeon RDNA2 (Van Gogh)", true, (10, 3, 1), (5, 2, 1), (3, 0, 1)),
    rdna2_profile(0x1435, "VanGogh", "AMD Radeon RDNA2 (Van Gogh Embedded)", true, (10, 3, 1), (5, 2, 1), (3, 0, 1)),
    rdna2_profile(0x1681, "Rembrandt", "AMD Radeon 680M/660M (Rembrandt / Ryzen Embedded V3000)", true, (10, 3, 3), (5, 2, 3), (3, 1, 2)),
    rdna2_profile(0x1506, "Mendocino", "AMD Radeon 610M (Mendocino)", true, (10, 3, 6), (5, 2, 6), (3, 1, 3)),
    rdna2_profile(0x164E, "Raphael", "AMD Radeon Graphics (Raphael IOD)", true, (10, 3, 6), (5, 2, 6), (3, 1, 5)),
    rdna2_profile(0x13C0, "GraniteRidge", "AMD Radeon Graphics (Granite Ridge IOD)", true, (10, 3, 6), (5, 2, 6), (3, 1, 5)),
    // --- GFX10.3 Navi 2x dGPUs ---
    rdna2_profile(0x73BF, "Navi21", "AMD Radeon RX 6800/6900 XT (Navi 21)", false, (10, 3, 0), (5, 2, 0), (3, 0, 0)),
    rdna2_profile(0x73AF, "Navi21", "AMD Radeon RX 6900 XTXH (Navi 21)", false, (10, 3, 0), (5, 2, 0), (3, 0, 0)),
    rdna2_profile(0x73A5, "Navi21", "AMD Radeon RX 6950 XT (Navi 21)", false, (10, 3, 0), (5, 2, 0), (3, 0, 0)),
    rdna2_profile(0x73DF, "Navi22", "AMD Radeon RX 6700 XT (Navi 22)", false, (10, 3, 2), (5, 2, 2), (3, 0, 2)),
    rdna2_profile(0x73D5, "Navi22", "AMD Radeon RX 6700M (Navi 22)", false, (10, 3, 2), (5, 2, 2), (3, 0, 2)),
    rdna2_profile(0x73FF, "Navi23", "AMD Radeon RX 6600/6650 XT (Navi 23)", false, (10, 3, 4), (5, 2, 4), (3, 0, 2)),
    rdna2_profile(0x73EF, "Navi23", "AMD Radeon RX 6650 XT (Navi 23)", false, (10, 3, 4), (5, 2, 4), (3, 0, 2)),
    rdna2_profile(0x743F, "Navi24", "AMD Radeon RX 6400/6500 XT (Navi 24)", false, (10, 3, 5), (5, 2, 5), (3, 0, 3)),
    rdna2_profile(0x7422, "Navi24", "AMD Radeon RX 6500M (Navi 24)", false, (10, 3, 5), (5, 2, 5), (3, 0, 3)),
    // --- GFX11 RDNA3 APUs ---
    rdna3_profile(0x15BF, "Phoenix", "AMD Radeon 780M/760M (Phoenix / Hawk Point / Ryzen Embedded 8000)", AmdGpuFamily::Gfx11Rdna3, true, (11, 0, 1), (6, 0, 1), (3, 1, 4)),
    rdna3_profile(0x15C8, "Phoenix2", "AMD Radeon 740M (Phoenix2)", AmdGpuFamily::Gfx11Rdna3, true, (11, 0, 4), (6, 0, 1), (3, 1, 4)),
    rdna3_profile(0x1900, "HawkPoint", "AMD Radeon 780M/760M (Hawk Point Embedded)", AmdGpuFamily::Gfx11Rdna3, true, (11, 0, 1), (6, 0, 1), (3, 1, 4)),
    // --- GFX11 Navi 3x dGPUs ---
    rdna3_profile(0x744C, "Navi31", "AMD Radeon RX 7900 XT/XTX (Navi 31)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 0), (6, 0, 0), (3, 2, 0)),
    rdna3_profile(0x7448, "Navi31", "AMD Radeon PRO W7900 (Navi 31)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 0), (6, 0, 0), (3, 2, 0)),
    rdna3_profile(0x747E, "Navi32", "AMD Radeon RX 7700/7800 XT (Navi 32)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 3), (6, 0, 3), (3, 2, 0)),
    rdna3_profile(0x7470, "Navi32", "AMD Radeon PRO W7700 (Navi 32)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 3), (6, 0, 3), (3, 2, 0)),
    rdna3_profile(0x7480, "Navi33", "AMD Radeon RX 7600 (Navi 33)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 2), (6, 0, 2), (3, 2, 1)),
    rdna3_profile(0x7483, "Navi33", "AMD Radeon RX 7600S (Navi 33)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 2), (6, 0, 2), (3, 2, 1)),
    rdna3_profile(0x7489, "Navi33", "AMD Radeon RX 7600 XT (Navi 33)", AmdGpuFamily::Gfx11Rdna3, false, (11, 0, 2), (6, 0, 2), (3, 2, 1)),
    // --- GFX11.5 RDNA3.5 APUs ---
    rdna3_profile(0x150E, "StrixPoint", "AMD Radeon 890M/880M (Strix Point / Ryzen AI Embedded)", AmdGpuFamily::Gfx11_5Rdna3_5, true, (11, 5, 0), (6, 1, 0), (3, 5, 0)),
    rdna3_profile(0x1586, "StrixHalo", "AMD Radeon 8060S/8050S (Strix Halo)", AmdGpuFamily::Gfx11_5Rdna3_5, true, (11, 5, 1), (6, 1, 1), (3, 5, 0)),
    rdna3_profile(0x1114, "KrackanPoint", "AMD Radeon 860M/840M (Krackan Point)", AmdGpuFamily::Gfx11_5Rdna3_5, true, (11, 5, 2), (6, 1, 2), (3, 5, 1)),
    // --- GFX12 RDNA4 dGPUs ---
    rdna3_profile(0x7550, "Navi48", "AMD Radeon RX 9070/9070 XT (Navi 48)", AmdGpuFamily::Gfx12Rdna4, false, (12, 0, 1), (7, 0, 1), (4, 0, 1)),
    rdna3_profile(0x7590, "Navi44", "AMD Radeon RX 9060 XT (Navi 44)", AmdGpuFamily::Gfx12Rdna4, false, (12, 0, 0), (7, 0, 0), (4, 0, 1)),
];

/// Look up a known AMD GPU profile by PCI `device_id`.
pub fn lookup_profile(device_id: u16) -> Option<AmdGpuProfile> {
    AMD_GPU_PROFILES.iter().copied().find(|p| p.device_id == device_id)
}

/// Build a conservative IP-Discovery-first fallback profile for an unrecognized `0x1002` GPU SKU.
/// Once IP Discovery is parsed, `AmdDevice::init` refines `family` and `wave_size` from `GC_HWID`.
pub fn fallback_profile(device_id: u16) -> AmdGpuProfile {
    let is_apu = (device_id & 0xF000) == 0x1000;
    AmdGpuProfile {
        device_id,
        codename: if is_apu { "AmdApuGeneric" } else { "AmdDgpuGeneric" },
        name: if is_apu { "AMD Radeon Integrated Graphics" } else { "AMD Radeon Graphics" },
        family: AmdGpuFamily::Gfx10_3Rdna2,
        is_apu,
        wave_size: 32,
        expected_gc_ver: (10, 3, 0),
        expected_sdma_ver: (5, 2, 0),
        expected_dcn_ver: (3, 0, 0),
        uses_ip_discovery: true,
        default_gfx_doorbell_dw: 0x040,
        default_sdma0_doorbell_dw: 0x1E0,
        default_mec_doorbell_dw: 0x048,
    }
}

/// Decoded AMD PCIe BAR assignment extracted from a `KernelPalTable` `PciDeviceDesc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdPciBars {
    pub vendor_id: u16,
    pub device_id: u16,
    pub rev_id: u8,
    /// BAR0: 64-bit Prefetchable VRAM / UMA framebuffer aperture.
    pub vram_bar0: PciBar,
    /// BAR2: 64-bit Ring Doorbell aperture.
    pub doorbell_bar2: PciBar,
    /// BAR5: 32-bit Non-prefetchable MMIO register aperture.
    pub mmio_bar5: PciBar,
    pub profile: AmdGpuProfile,
}

impl AmdPciBars {
    /// Validate and extract BAR0 (VRAM), BAR2 (Doorbell), and BAR5 (MMIO) from `desc`.
    pub fn from_pci_desc(desc: &PciDeviceDesc) -> Result<Self, AmdError> {
        if desc.vendor_id != PCI_VENDOR_AMD {
            return Err(AmdError::NotAmdDevice { vendor_id: desc.vendor_id });
        }
        if desc.class != PCI_CLASS_DISPLAY {
            return Err(AmdError::InvalidBar("PCI function is not a display controller"));
        }
        let check_mem = |bar: PciBar, label: &'static str| -> Result<PciBar, AmdError> {
            if bar.phys == 0 || bar.size == 0 || (bar.flags & (PCI_BAR_IO | PCI_BAR_UNASSIGNED)) != 0 {
                return Err(AmdError::InvalidBar(label));
            }
            Ok(bar)
        };
        let vram_bar0 = check_mem(desc.bars[0], "BAR0 VRAM missing or unassigned")?;
        let doorbell_bar2 = check_mem(desc.bars[2], "BAR2 Doorbell missing or unassigned")?;
        let mmio_bar5 = check_mem(desc.bars[5], "BAR5 MMIO missing or unassigned")?;
        let profile = lookup_profile(desc.device_id).unwrap_or_else(|| fallback_profile(desc.device_id));
        Ok(Self {
            vendor_id: desc.vendor_id,
            device_id: desc.device_id,
            rev_id: desc.rev_id,
            vram_bar0,
            doorbell_bar2,
            mmio_bar5,
            profile,
        })
    }
}
