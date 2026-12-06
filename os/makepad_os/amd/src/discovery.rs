//! Clean-room AMD VRAM-top **IP Discovery binary table** parser and pre-discovery GFX9 static
//! fallback segment tables.
//!
//! Reference: `os/makepad_os/docs/hw/amd/pci-discovery-and-ip-table.md` (`amd.pci-discovery-and-ip-table r1`).

use alloc::vec::Vec;

use crate::pci::AmdGpuFamily;
use crate::AmdError;

/// Outer `binary_header.binary_signature` magic (`0x00282114`).
pub const BINARY_SIGNATURE: u32 = 0x0028_2114;
/// Inner `ip_discovery_header.signature` (`"IDPI"` little-endian).
pub const IP_DISCOVERY_SIGNATURE: u32 = 0x4950_4449;
/// Distance from the top of VRAM where firmware places the IP Discovery binary (`64 KiB`).
pub const DISCOVERY_TMR_OFFSET_FROM_TOP: u64 = 64 * 1024;
/// Maximum discovery table buffer size (`64 KiB`).
pub const DISCOVERY_TABLE_MAX_BYTES: usize = 64 * 1024;

/// Table list slots in `binary_header.table_list[]`.
pub const TABLE_ID_IP_DISCOVERY: usize = 0;
pub const TABLE_ID_GC: usize = 1;
pub const TABLE_ID_HARVEST_INFO: usize = 2;
pub const TABLE_ID_VCN_INFO: usize = 3;
pub const TABLE_ID_MALL_INFO: usize = 4;
pub const TABLE_LIST_COUNT: usize = 6;

/// Canonical AMD IP Discovery hardware block IDs (`hw_id`).
pub mod hwid {
    pub const GC: u16 = 1;
    pub const SDMA0: u16 = 2;
    pub const SDMA1: u16 = 3;
    pub const SDMA2: u16 = 4;
    pub const SDMA3: u16 = 5;
    pub const HDP: u16 = 13;
    pub const NBIF: u16 = 15;
    pub const DF: u16 = 20;
    pub const MMHUB: u16 = 21;
    pub const MP0: u16 = 22;
    pub const MP1: u16 = 23;
    pub const ATHUB: u16 = 28;
    pub const DCE_DCN: u16 = 30;
    pub const OSSSYS: u16 = 32;
    pub const VCN: u16 = 34;
}

/// Hardware IP version tuple (`major.minor.revision`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IpVersion {
    pub major: u8,
    pub minor: u8,
    pub revision: u8,
}

impl IpVersion {
    pub const fn new(major: u8, minor: u8, revision: u8) -> Self {
        Self { major, minor, revision }
    }
}

/// One discovered IP instance and its BAR5 DWORD register segment base offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpBlockInfo {
    pub die_id: u16,
    pub hw_id: u16,
    pub instance: u8,
    pub version: IpVersion,
    pub harvest: u8,
    /// Segment base addresses in **32-bit DWORD offsets** within BAR5 (multiply by 4 for bytes).
    pub base_dwords: Vec<u32>,
}

/// Graphics Core (`GC_INFO`) topology decoded from `TABLE_ID_GC`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcInfo {
    pub num_se: u32,
    pub num_sa_per_se: u32,
    pub num_cu_per_sh: u32,
    pub max_waves_per_simd: u32,
    pub wave_size: u32,
}

/// Harvested (fused-off) IP record from `TABLE_ID_HARVEST_INFO`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HarvestInfo {
    pub hw_id: u16,
    pub instance: u8,
}

/// Parsed AMD IP Discovery map (from live VRAM table or GFX9 static fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpDiscoveryMap {
    pub from_vram_table: bool,
    pub asic_id: u32,
    pub num_dies: u16,
    pub blocks: Vec<IpBlockInfo>,
    pub gc_info: Option<GcInfo>,
    pub harvested: Vec<HarvestInfo>,
}

fn le16(b: &[u8], off: usize) -> Result<u16, AmdError> {
    let s = b.get(off..off + 2).ok_or(AmdError::DiscoveryBad("truncated u16"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn le32(b: &[u8], off: usize) -> Result<u32, AmdError> {
    let s = b.get(off..off + 4).ok_or(AmdError::DiscoveryBad("truncated u32"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// 16-bit unsigned byte-sum checksum used by AMD IP Discovery headers and subtables.
pub fn discovery_checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u16;
    for &b in bytes {
        sum = sum.wrapping_add(u16::from(b));
    }
    sum
}

impl IpDiscoveryMap {
    /// Parse a raw VRAM-top IP Discovery binary blob (`BINARY_SIGNATURE = 0x282114`).
    /// Validates outer signature, size, checksum, inner `IDPI` signature, and every record bound.
    pub fn parse_binary(blob: &[u8]) -> Result<Self, AmdError> {
        const BIN_HDR_LEN: usize = 12 + TABLE_LIST_COUNT * 8;
        if blob.len() < BIN_HDR_LEN {
            return Err(AmdError::DiscoveryBad("binary smaller than outer header"));
        }
        let sig = le32(blob, 0)?;
        if sig != BINARY_SIGNATURE {
            return Err(AmdError::DiscoveryBad("bad binary signature"));
        }
        let expected_cksum = le16(blob, 8)?;
        let binary_size = usize::from(le16(blob, 10)?);
        if binary_size < BIN_HDR_LEN || binary_size > blob.len() {
            return Err(AmdError::DiscoveryBad("invalid binary_size"));
        }
        let actual_cksum = discovery_checksum(&blob[10..binary_size]);
        if actual_cksum != expected_cksum {
            return Err(AmdError::DiscoveryBad("outer checksum mismatch"));
        }

        // Read table_list entries (offset: u16, checksum: u16, size: u16, padding: u16).
        let mut tables = [(0usize, 0u16, 0usize); TABLE_LIST_COUNT];
        for (i, slot) in tables.iter_mut().enumerate() {
            let base = 12 + i * 8;
            *slot = (usize::from(le16(blob, base)?), le16(blob, base + 2)?, usize::from(le16(blob, base + 4)?));
        }

        // 1. Parse TABLE_ID_IP_DISCOVERY.
        let (ip_off, ip_cksum, ip_size) = tables[TABLE_ID_IP_DISCOVERY];
        if ip_size < 16 || ip_off.checked_add(ip_size).is_none_or(|e| e > binary_size) {
            return Err(AmdError::DiscoveryBad("invalid IP_DISCOVERY table bounds"));
        }
        let ip_slice = &blob[ip_off..ip_off + ip_size];
        if discovery_checksum(ip_slice) != ip_cksum {
            return Err(AmdError::DiscoveryBad("IP_DISCOVERY checksum mismatch"));
        }
        if le32(ip_slice, 0)? != IP_DISCOVERY_SIGNATURE {
            return Err(AmdError::DiscoveryBad("bad IP_DISCOVERY inner signature"));
        }
        let ip_ver = le16(ip_slice, 4)?;
        let asic_id = le32(ip_slice, 8)?;
        let num_dies = le16(ip_slice, 12)?;
        if num_dies == 0 || usize::from(num_dies) > 16 {
            return Err(AmdError::DiscoveryBad("invalid num_dies"));
        }

        let mut blocks = Vec::new();
        for die_idx in 0..usize::from(num_dies) {
            let die_info_off = 14 + die_idx * 4;
            let _die_id_hdr = le16(ip_slice, die_info_off)?;
            let die_off = usize::from(le16(ip_slice, die_info_off + 2)?);
            if die_off + 4 > binary_size {
                return Err(AmdError::DiscoveryBad("die_header out of bounds"));
            }
            let die_id = le16(blob, die_off)?;
            let num_ips = le16(blob, die_off + 2)?;
            let mut cur = die_off + 4;
            for _ in 0..num_ips {
                let rec_hdr = if ip_ver >= 3 { 12 } else { 8 };
                if cur + rec_hdr > binary_size {
                    return Err(AmdError::DiscoveryBad("ip record header truncated"));
                }
                let hw_id = le16(blob, cur)?;
                let instance = blob[cur + 2];
                let num_bases = usize::from(blob[cur + 3]);
                let major = blob[cur + 4];
                let minor = blob[cur + 5];
                let revision = blob[cur + 6];
                let harvest = blob[cur + 7] & 0x0F;
                if num_bases > 8 {
                    return Err(AmdError::DiscoveryBad("excessive base_address count"));
                }
                cur += rec_hdr;
                if cur + num_bases * 4 > binary_size {
                    return Err(AmdError::DiscoveryBad("ip record base_address truncated"));
                }
                let mut base_dwords = Vec::with_capacity(num_bases);
                for _ in 0..num_bases {
                    base_dwords.push(le32(blob, cur)?);
                    cur += 4;
                }
                blocks.push(IpBlockInfo {
                    die_id,
                    hw_id,
                    instance,
                    version: IpVersion::new(major, minor, revision),
                    harvest,
                    base_dwords,
                });
            }
        }

        // 2. Optional TABLE_ID_GC (`gc_info`).
        let (gc_off, gc_cksum, gc_size) = tables[TABLE_ID_GC];
        let gc_info = if gc_size >= 24 && gc_off.checked_add(gc_size).is_some_and(|e| e <= binary_size) {
            let gc_slice = &blob[gc_off..gc_off + gc_size];
            if discovery_checksum(gc_slice) != gc_cksum {
                return Err(AmdError::DiscoveryBad("GC_INFO checksum mismatch"));
            }
            // Header (4 bytes: table_id u16, version u16) followed by topology u32s.
            Some(GcInfo {
                num_se: le32(gc_slice, 4)?,
                num_sa_per_se: le32(gc_slice, 8)?,
                num_cu_per_sh: le32(gc_slice, 12)?,
                max_waves_per_simd: le32(gc_slice, 16)?,
                wave_size: le32(gc_slice, 20)?,
            })
        } else {
            None
        };

        // 3. Optional TABLE_ID_HARVEST_INFO.
        let (hv_off, hv_cksum, hv_size) = tables[TABLE_ID_HARVEST_INFO];
        let mut harvested = Vec::new();
        if hv_size >= 4 && hv_off.checked_add(hv_size).is_some_and(|e| e <= binary_size) {
            let hv_slice = &blob[hv_off..hv_off + hv_size];
            if discovery_checksum(hv_slice) != hv_cksum {
                return Err(AmdError::DiscoveryBad("HARVEST_INFO checksum mismatch"));
            }
            let count = usize::from(le16(hv_slice, 2)?);
            let mut cur = 4;
            for _ in 0..count {
                if cur + 4 > hv_slice.len() {
                    break;
                }
                let hw_id = le16(hv_slice, cur)?;
                let instance = hv_slice[cur + 2];
                if hw_id != 0 {
                    harvested.push(HarvestInfo { hw_id, instance });
                }
                cur += 4;
            }
        }

        Ok(Self {
            from_vram_table: true,
            asic_id,
            num_dies,
            blocks,
            gc_info,
            harvested,
        })
    }

    /// Encode a clean-room synthetic IP Discovery binary blob (v3 or v4 format) with valid
    /// checksums, matching the real hardware VRAM-top binary container.
    pub fn build_synthetic_binary(
        asic_id: u32,
        ip_version_fmt: u16,
        blocks: &[IpBlockInfo],
        gc_info: Option<GcInfo>,
        harvested: &[HarvestInfo],
    ) -> Vec<u8> {
        const BIN_HDR_LEN: usize = 12 + TABLE_LIST_COUNT * 8;
        let mut out = Vec::new();
        out.resize(BIN_HDR_LEN, 0);

        // --- Table 0: IP_DISCOVERY header + die_header + records ---
        let ip_off = out.len();
        let die_off = ip_off + 14 + 4; // 1 die entry
        out.extend_from_slice(&IP_DISCOVERY_SIGNATURE.to_le_bytes());
        out.extend_from_slice(&ip_version_fmt.to_le_bytes());
        let info_size_pos = out.len();
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&asic_id.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // num_dies = 1
        // die_info[0]: die_id=0, die_offset
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(die_off as u16).to_le_bytes());

        // die_header
        out.extend_from_slice(&0u16.to_le_bytes()); // die_id = 0
        out.extend_from_slice(&(blocks.len() as u16).to_le_bytes());
        for b in blocks {
            out.extend_from_slice(&b.hw_id.to_le_bytes());
            out.push(b.instance);
            out.push(b.base_dwords.len() as u8);
            out.push(b.version.major);
            out.push(b.version.minor);
            out.push(b.version.revision);
            out.push(b.harvest & 0x0F);
            if ip_version_fmt >= 3 {
                out.extend_from_slice(&0u32.to_le_bytes()); // ip_v4 sub_revision/flags
            }
            for &dw in &b.base_dwords {
                out.extend_from_slice(&dw.to_le_bytes());
            }
        }
        let ip_size = out.len() - ip_off;
        out[info_size_pos..info_size_pos + 2].copy_from_slice(&(ip_size as u16).to_le_bytes());
        let ip_cksum = discovery_checksum(&out[ip_off..ip_off + ip_size]);

        // --- Table 1: GC_INFO ---
        let (gc_off, gc_size, gc_cksum) = if let Some(gc) = gc_info {
            let start = out.len();
            out.extend_from_slice(&(TABLE_ID_GC as u16).to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes()); // version 1
            out.extend_from_slice(&gc.num_se.to_le_bytes());
            out.extend_from_slice(&gc.num_sa_per_se.to_le_bytes());
            out.extend_from_slice(&gc.num_cu_per_sh.to_le_bytes());
            out.extend_from_slice(&gc.max_waves_per_simd.to_le_bytes());
            out.extend_from_slice(&gc.wave_size.to_le_bytes());
            let sz = out.len() - start;
            (start, sz, discovery_checksum(&out[start..start + sz]))
        } else {
            (0, 0, 0)
        };

        // --- Table 2: HARVEST_INFO ---
        let (hv_off, hv_size, hv_cksum) = if !harvested.is_empty() {
            let start = out.len();
            out.extend_from_slice(&(TABLE_ID_HARVEST_INFO as u16).to_le_bytes());
            out.extend_from_slice(&(harvested.len() as u16).to_le_bytes());
            for h in harvested {
                out.extend_from_slice(&h.hw_id.to_le_bytes());
                out.push(h.instance);
                out.push(0);
            }
            let sz = out.len() - start;
            (start, sz, discovery_checksum(&out[start..start + sz]))
        } else {
            (0, 0, 0)
        };

        // Fill outer binary header.
        let total_size = out.len() as u16;
        out[0..4].copy_from_slice(&BINARY_SIGNATURE.to_le_bytes());
        out[4..6].copy_from_slice(&1u16.to_le_bytes()); // version_major = 1
        out[6..8].copy_from_slice(&0u16.to_le_bytes()); // version_minor = 0
        out[10..12].copy_from_slice(&total_size.to_le_bytes());

        let write_table = |buf: &mut [u8], idx: usize, off: usize, cksum: u16, sz: usize| {
            let at = 12 + idx * 8;
            buf[at..at + 2].copy_from_slice(&(off as u16).to_le_bytes());
            buf[at + 2..at + 4].copy_from_slice(&cksum.to_le_bytes());
            buf[at + 4..at + 6].copy_from_slice(&(sz as u16).to_le_bytes());
            buf[at + 6..at + 8].copy_from_slice(&0u16.to_le_bytes());
        };
        write_table(&mut out, TABLE_ID_IP_DISCOVERY, ip_off, ip_cksum, ip_size);
        write_table(&mut out, TABLE_ID_GC, gc_off, gc_cksum, gc_size);
        write_table(&mut out, TABLE_ID_HARVEST_INFO, hv_off, hv_cksum, hv_size);

        let outer_cksum = discovery_checksum(&out[10..]);
        out[8..10].copy_from_slice(&outer_cksum.to_le_bytes());
        out
    }

    /// Static fallback IP segment table for pre-IP-discovery GFX9 APUs (Raven/Picasso/Renoir/Cezanne)
    /// and conservative family defaults when a VRAM discovery table is absent.
    pub fn static_fallback(family: AmdGpuFamily) -> Self {
        let (gc_ver, sdma_ver, dcn_ver, mmhub_ver, mp0_ver, mp1_ver, wave_size) = match family {
            AmdGpuFamily::Gfx9Vega => (
                IpVersion::new(9, 3, 0),
                IpVersion::new(4, 1, 2),
                IpVersion::new(2, 1, 0),
                IpVersion::new(9, 3, 0),
                IpVersion::new(12, 0, 0),
                IpVersion::new(12, 0, 0),
                64,
            ),
            AmdGpuFamily::Gfx10_3Rdna2 => (
                IpVersion::new(10, 3, 3),
                IpVersion::new(5, 2, 3),
                IpVersion::new(3, 1, 2),
                IpVersion::new(2, 4, 0),
                IpVersion::new(13, 0, 1),
                IpVersion::new(13, 0, 1),
                32,
            ),
            AmdGpuFamily::Gfx11Rdna3 => (
                IpVersion::new(11, 0, 1),
                IpVersion::new(6, 0, 1),
                IpVersion::new(3, 1, 4),
                IpVersion::new(3, 0, 1),
                IpVersion::new(13, 0, 4),
                IpVersion::new(13, 0, 4),
                32,
            ),
            AmdGpuFamily::Gfx11_5Rdna3_5 => (
                IpVersion::new(11, 5, 0),
                IpVersion::new(6, 1, 0),
                IpVersion::new(3, 5, 0),
                IpVersion::new(3, 3, 0),
                IpVersion::new(14, 0, 0),
                IpVersion::new(14, 0, 0),
                32,
            ),
            AmdGpuFamily::Gfx12Rdna4 => (
                IpVersion::new(12, 0, 0),
                IpVersion::new(7, 0, 0),
                IpVersion::new(4, 0, 1),
                IpVersion::new(4, 1, 0),
                IpVersion::new(14, 0, 2),
                IpVersion::new(14, 0, 2),
                32,
            ),
        };

        let blk = |hw_id: u16, version: IpVersion, dws: &[u32]| IpBlockInfo {
            die_id: 0,
            hw_id,
            instance: 0,
            version,
            harvest: 0,
            base_dwords: dws.to_vec(),
        };

        // SOC15/RDNA canonical DWORD base offsets within BAR5 (HARDWARE VERIFY on live SKU).
        let blocks = alloc::vec![
            blk(hwid::GC, gc_ver, &[0x0000_2000, 0x0000_A000]),
            blk(hwid::SDMA0, sdma_ver, &[0x0000_1260]),
            blk(hwid::HDP, IpVersion::new(5, 0, 0), &[0x0000_0F20]),
            blk(hwid::NBIF, IpVersion::new(7, 2, 0), &[0x0000_0000]),
            blk(hwid::MMHUB, mmhub_ver, &[0x0001_A000]),
            blk(hwid::MP0, mp0_ver, &[0x0001_6000]),
            blk(hwid::MP1, mp1_ver, &[0x0001_6800]),
            blk(hwid::DCE_DCN, dcn_ver, &[0x0000_00C0]),
            blk(hwid::OSSSYS, IpVersion::new(5, 2, 0), &[0x0000_10A0]),
        ];

        Self {
            from_vram_table: false,
            asic_id: 0,
            num_dies: 1,
            blocks,
            gc_info: Some(GcInfo {
                num_se: 1,
                num_sa_per_se: 1,
                num_cu_per_sh: 8,
                max_waves_per_simd: 16,
                wave_size,
            }),
            harvested: Vec::new(),
        }
    }

    /// Find the first block matching `(hw_id, instance)` on die 0 (or any die if absent on die 0).
    pub fn find_block(&self, hw_id: u16, instance: u8) -> Option<&IpBlockInfo> {
        self.blocks
            .iter()
            .find(|b| b.die_id == 0 && b.hw_id == hw_id && b.instance == instance)
            .or_else(|| self.blocks.iter().find(|b| b.hw_id == hw_id && b.instance == instance))
    }

    /// Return the BAR5 **byte** base address for `(hw_id, instance, segment)`.
    pub fn segment_base_bytes(&self, hw_id: u16, instance: u8, segment: usize) -> Option<u32> {
        let blk = self.find_block(hw_id, instance)?;
        let dw = *blk.base_dwords.get(segment)?;
        dw.checked_mul(4)
    }

    /// Return the discovered IP version of `(hw_id, instance)`.
    pub fn ip_version(&self, hw_id: u16, instance: u8) -> Option<IpVersion> {
        self.find_block(hw_id, instance).map(|b| b.version)
    }
}
