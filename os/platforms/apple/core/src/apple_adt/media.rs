//! Apple Silicon video, media and neural engine discovery from firmware ADT.
//!
//! Discovers `/arm-io/ave` (hardware H.264/H.265 encoder), `/arm-io/avd` (hardware
//! H.264/H.265/AV1 decoder), `/arm-io/scaler0..1` (hardware CSC/scaler), `/arm-io/jpeg0..1`,
//! their paired Gen3 `dart-*` IOMMU descriptors (`vm-base`, `vm-size`, `dart-id`, `bypass-*`,
//! `remap`, `dart-tunables-instance-0/1`), parent-first PMGR power-domain chains, `ARST` reset
//! registers, and `AVE` pre-loaded firmware `segment-ranges`. The separate t8132
//! ANE path checks all three translation instances and their protection metadata.
//!
//! Allocation-free (`#![no_std]`, `#![forbid(unsafe_code)]`).
#![forbid(unsafe_code)]

use super::*;
use crate::apple_adt::hw::MAX_PCIE_PMGR_CHAIN;

pub const MAX_MEDIA_REGS: usize = 6;
pub const MAX_MEDIA_IRQS: usize = 8;
pub const MAX_MEDIA_PMGR_CHAIN: usize = MAX_PCIE_PMGR_CHAIN;
pub const MAX_MEDIA_FW_SEGS: usize = 4;
pub const MAX_MEDIA_DART_TRADS: usize = 3;
pub const MAX_MEDIA_DART_SIDS: usize = 8;
pub const MAX_MEDIA_DART_REMAPS: usize = 4;
pub const MAX_MEDIA_SCALERS: usize = 2;
pub const MAX_MEDIA_JPEGS: usize = 2;

const ADT_TAG_ARST: u32 = u32::from_le_bytes(*b"TSRA"); // 'ARST' little-endian
const ADT_TAG_TRAD: u32 = u32::from_le_bytes(*b"TRAD");
const ADT_TAG_FPAD: u32 = u32::from_le_bytes(*b"FPAD");
const ADT_TAG_FPAG: u32 = u32::from_le_bytes(*b"FPAG");

/// t8132 topology from docs/hw-specs/apple-m4-ane.md §2.2. These are counts of
/// required updates, so dropping even a whole final record must fail discovery.
const ANE_TUNABLE_COUNTS: [usize; 3] = [6, 22, 22];
const ANE_SHARED: Region = Region { base: 0x5_0165_c000, size: 0x4000 };

/// The complete firmware record, including the bytes whose meaning is still unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtDapfEntry(pub [u8; 52]);

impl AdtDapfEntry {
    pub fn start(&self) -> u64 { u64::from_le_bytes(self.0[..8].try_into().unwrap()) }
    pub fn end(&self) -> u64 { u64::from_le_bytes(self.0[8..16].try_into().unwrap()) }
    pub fn r20(&self) -> u32 { u32::from_le_bytes(self.0[16..20].try_into().unwrap()) }
    pub fn r4(&self) -> u32 { u32::from_le_bytes(self.0[24..28].try_into().unwrap()) }
    pub fn control(&self) -> u32 { (u32::from(self.0[49]) << 4) | u32::from(self.0[50]) }
}

/// Kept separate so a video media graph does not carry six copies of the ANE tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdtAneDart {
    pub dart_id: u32,
    /// DARTLLT, DARTBRD and DARTBWR, indexed by the TRAD descriptor.
    pub trads: [Region; 3],
    pub fpad_reg: Region,
    pub dapf_entries: [AdtDapfEntry; 5],
    pub fpag_reg: Region,
    pub fpag_slices: [u32; 3],
    pub page_size: u64,
    pub vm_base: u64,
    pub vm_size: u64,
    pub sids: [u8; 4],
    pub bypass_mask: u32,
    tunables: [[AdtTunable32; MAX_DART_TUNABLES]; 3],
}

impl AdtAneDart {
    pub fn tunables(&self, instance: usize) -> Option<&[AdtTunable32]> {
        Some(&self.tunables.get(instance)?[..ANE_TUNABLE_COUNTS[instance]])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdtAne {
    pub chip_id: u32,
    /// Passive aperture bounds split around the shared SoC page. No sub-window
    /// inside either range is implicitly authorized for probing.
    pub regs: [Region; 2],
    pub dart: AdtAneDart,
}

/// One 32-byte `segment-ranges` entry describing a pre-loaded coprocessor firmware segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtFwSegment {
    pub phys: u64,
    pub iova: u64,
    pub remap: u64,
    pub size: u32,
    pub flags: u32,
}

/// Discovered DART IOMMU descriptor paired with a media engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtMediaDart {
    pub dart_id: u32,
    pub trads: [Option<Region>; MAX_MEDIA_DART_TRADS],
    pub trad_count: u8,
    pub fpag_reg: Option<Region>,
    pub fpag_slices: [u32; 4],
    pub fpag_slice_count: u8,
    pub irq: Option<u32>,
    pub vm_base: u64,
    pub vm_size: u64,
    pub sids: [u8; MAX_MEDIA_DART_SIDS],
    pub sid_count: u8,
    pub bypass_mask: u32,
    pub remaps: [(u8, u8); MAX_MEDIA_DART_REMAPS],
    pub remap_count: u8,
    pub tunables_inst0: [AdtTunable32; MAX_DART_TUNABLES],
    pub tunables_inst0_len: u8,
    pub tunables_inst1: [AdtTunable32; MAX_DART_TUNABLES],
    pub tunables_inst1_len: u8,
}

impl AdtMediaDart {
    /// True when the DART address space exceeds 64 GiB (`1 << 36`) and requires a 3-table
    /// (`TCR_THREE_LEVEL`, 4-level with 16 KiB pages) translation walk.
    pub const fn is_three_table(&self) -> bool {
        self.vm_size > (1u64 << 36) || self.vm_base.saturating_add(self.vm_size) > (1u64 << 36)
    }

    /// Minimal T8110 IOVA width in bits covering `[vm_base, vm_base + vm_size)`.
    pub const fn va_bits(&self) -> u8 {
        let top = self.vm_base.saturating_add(self.vm_size);
        if top <= (1u64 << 36) {
            return 36;
        }
        let highest = 64 - top.saturating_sub(1).leading_zeros();
        if highest < 37 {
            37
        } else if highest > 47 {
            47
        } else {
            highest as u8
        }
    }
}

/// Discovered `/arm-io/ave` (Apple Video Encoder) hardware description.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtAve {
    pub regs: [Option<Region>; MAX_MEDIA_REGS],
    pub reg_count: u8,
    /// Dedicated ASC / RTKit mailbox register block (e.g. `reg[2]` on `t8132`).
    pub asc_mailbox: Option<Region>,
    /// Shared PMGR register aperture listed inside `ave/reg` (excluded from private MMIO traps).
    pub shared_pmgr_reg: Option<Region>,
    pub irqs: [u32; MAX_MEDIA_IRQS],
    pub irq_count: u8,
    pub pmgr_chain: [u64; MAX_MEDIA_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
    pub preloaded_fw: bool,
    pub fw_segments: [AdtFwSegment; MAX_MEDIA_FW_SEGS],
    pub fw_segment_count: u8,
    pub dart: Option<AdtMediaDart>,
}

/// Discovered `/arm-io/avd` (Apple Video Decoder) hardware description.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtAvd {
    pub regs: [Option<Region>; MAX_MEDIA_REGS],
    pub reg_count: u8,
    pub avd_version: u32,
    pub h264_playback_level: u32,
    pub decode_samples_per_sec: u32,
    pub ads_present: bool,
    pub irqs: [u32; MAX_MEDIA_IRQS],
    pub irq_count: u8,
    pub pmgr_chain: [u64; MAX_MEDIA_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
    pub reset_ps_reg: Option<u64>,
    pub dart: Option<AdtMediaDart>,
}

impl AdtAvd {
    /// Hardware AV1 decode debuted in `avd-version >= 4` (M3/M4+ generation).
    pub const fn supports_av1(&self) -> bool {
        self.avd_version >= 4
    }
}

/// Discovered `/arm-io/scalerN` (Hardware Color-Space Converter & Scaler) description.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtScaler {
    pub index: u8,
    pub regs: [Option<Region>; MAX_MEDIA_REGS],
    pub reg_count: u8,
    pub hardware_version: u32,
    pub irqs: [u32; MAX_MEDIA_IRQS],
    pub irq_count: u8,
    pub pmgr_chain: [u64; MAX_MEDIA_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
    pub reset_ps_reg: Option<u64>,
    pub dart: Option<AdtMediaDart>,
}

/// Discovered `/arm-io/jpegN` hardware description.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtJpeg {
    pub index: u8,
    pub regs: [Option<Region>; MAX_MEDIA_REGS],
    pub reg_count: u8,
    pub irqs: [u32; MAX_MEDIA_IRQS],
    pub irq_count: u8,
    pub pmgr_chain: [u64; MAX_MEDIA_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
    pub dart: Option<AdtMediaDart>,
}

/// Discovered `/arm-io/pmp` (Apple Silicon Performance Management Processor) hardware description
/// for safe bare-metal `VDD_SOC` / `VENC-AVE-VMAX` / `MSR-SOC-VMAX` DVFS bring-up (`§9.17`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtPmp {
    pub regs: [Option<Region>; MAX_MEDIA_REGS],
    pub reg_count: u8,
    /// `ASCv6` CPU control (`+0x0044`) and mailbox (`+0x8000`) aperture (`reg[0]`).
    pub asc_reg: Option<Region>,
    /// Pre-loaded PMP SRAM (`reg[2]`: `__TEXT` + `__DATA` + bootargs TLVs).
    pub sram_reg: Option<Region>,
    /// Auto-notifying `PMS_PTS_PTD` update (write) bank (`reg[ptd-update-reg-index]`, e.g. `reg[3]`).
    pub ptd_write_reg: Option<Region>,
    pub irqs: [u32; MAX_MEDIA_IRQS],
    pub irq_count: u8,
    pub pmgr_chain: [u64; MAX_MEDIA_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
    pub preloaded_fw: bool,
    pub fw_segments: [AdtFwSegment; MAX_MEDIA_FW_SEGS],
    pub fw_segment_count: u8,
    pub pio_vm_base: u64,
    pub pio_vm_size: u64,
    pub has_pio_ranges: bool,
    pub board_id: u32,
    pub dram_vendor_id: u32,
    pub dram_size: u64,
    pub dart: Option<AdtMediaDart>,
}

/// Complete chip-generic Apple Silicon hardware media/video engine graph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtMediaGraph {
    pub chip_id: u32,
    pub ave: Option<AdtAve>,
    pub avd: Option<AdtAvd>,
    pub scalers: [Option<AdtScaler>; MAX_MEDIA_SCALERS],
    pub jpegs: [Option<AdtJpeg>; MAX_MEDIA_JPEGS],
}

fn overlaps_any(r: Region, others: &[Region]) -> bool {
    let end = r.base.saturating_add(r.size);
    others.iter().any(|p| {
        let pend = p.base.saturating_add(p.size);
        p.size != 0 && r.base < pend && p.base < end
    })
}

fn collect_u32_array<const N: usize>(bytes: Option<&[u8]>, out: &mut [u32; N]) -> u8 {
    let Some(raw) = bytes else { return 0 };
    let mut n = 0usize;
    for chunk in raw.chunks_exact(4) {
        if n >= N {
            break;
        }
        if let Some(v) = word(chunk) {
            out[n] = v;
            n += 1;
        }
    }
    n as u8
}

fn parse_arst_dev_id(node: &AdtNode<'_>, prop_name: &str) -> Option<u32> {
    let raw = node.prop(prop_name).filter(|b| b.len() >= 12)?;
    let tag = word(&raw[4..8])?;
    let dev_id = word(&raw[8..12])?;
    (tag == ADT_TAG_ARST && dev_id != 0).then_some(dev_id)
}

fn parse_bypass_mask(node: &AdtNode<'_>) -> u32 {
    let mut mask = 0u32;
    for sid in 0u32..32 {
        let mut key = [0u8; 10];
        key[..7].copy_from_slice(b"bypass-");
        let len = if sid < 10 {
            key[7] = b'0' + sid as u8;
            8
        } else {
            key[7] = b'0' + (sid / 10) as u8;
            key[8] = b'0' + (sid % 10) as u8;
            9
        };
        if let Ok(name) = core::str::from_utf8(&key[..len]) {
            if node.prop(name).is_some() {
                mask |= 1u32 << sid;
            }
        }
    }
    mask
}

fn ane_property<'a>(node: &AdtNode<'a>, key: &str) -> Result<&'a [u8]> {
    let mut values = node.properties().filter(|(k, _)| *k == key);
    let (_, bytes) = values.next().ok_or(AdtError::InvalidProperty)?;
    if values.next().is_some() { return Err(AdtError::InvalidProperty); }
    Ok(bytes)
}

fn ane_cells<const N: usize>(node: &AdtNode<'_>, key: &str) -> Result<[u32; N]> {
    let bytes = ane_property(node, key)?;
    if bytes.len() != 4 * N { return Err(AdtError::InvalidProperty); }
    let mut cells = [0; N];
    collect_u32_array(Some(bytes), &mut cells);
    Ok(cells)
}

impl AdtAneDart {
    fn parse(node: &AdtNode<'_>, path: &Path) -> Result<Self> {
        let instances = ane_property(node, "instance")?;
        if instances.len() != 5 * 16 || node.regs()?.count() != 5 {
            return Err(AdtError::InvalidProperty);
        }
        let mut trads = [Region::default(); 3];
        let mut fpad_reg = Region::default();
        let mut fpag_reg = Region::default();
        for (i, desc) in instances.chunks_exact(16).enumerate() {
            let tag = word(&desc[..4]).ok_or(AdtError::InvalidProperty)?;
            let index = word(&desc[4..8]).ok_or(AdtError::InvalidProperty)?;
            let slot = match (tag, index) {
                (ADT_TAG_TRAD, 0..=2) => &mut trads[index as usize],
                (ADT_TAG_FPAD, 0) => &mut fpad_reg,
                (ADT_TAG_FPAG, 0) => &mut fpag_reg,
                _ => return Err(AdtError::InvalidProperty),
            };
            if slot.size != 0 { return Err(AdtError::InvalidProperty); }
            *slot = reg(node, path, i)?;
        }
        let regions = [trads[0], trads[1], trads[2], fpad_reg, fpag_reg];
        for (i, &r) in regions.iter().enumerate() {
            if r.base & 3 != 0 || r.size & 3 != 0 || overlaps_any(r, &regions[..i]) || overlaps_any(r, &[ANE_SHARED]) {
                return Err(AdtError::InvalidRange);
            }
        }

        let mut tunables = [[AdtTunable32::default(); MAX_DART_TUNABLES]; 3];
        for (i, key) in hw::DART_TUNABLE_KEYS.iter().enumerate() {
            let len = hw::checked_dart_tunables(ane_property(node, key)?, trads[i], &mut tunables[i])?;
            if len != ANE_TUNABLE_COUNTS[i] { return Err(AdtError::InvalidProperty); }
        }
        let mut dapf_entries = [AdtDapfEntry([0; 52]); 5];
        let bytes = ane_property(node, "dapf-instance-0")?;
        if bytes.len() != dapf_entries.len() * 52 { return Err(AdtError::InvalidProperty); }
        let last_slot = (dapf_entries.len() as u64 - 1) * 0x40;
        if fpad_reg.size < last_slot + 0x24 { return Err(AdtError::InvalidRange); }
        for (entry, raw) in dapf_entries.iter_mut().zip(bytes.chunks_exact(52)) {
            entry.0.copy_from_slice(raw);
            if entry.start() > entry.end() { return Err(AdtError::InvalidRange); }
        }
        let fpag_slices = ane_cells(node, "clock-protection-slice-index")?;
        for (i, &slice) in fpag_slices.iter().enumerate() {
            if slice == 0 || fpag_slices[..i].contains(&slice)
                || 0x140 + u64::from(slice - 1) * 0x40 + 4 > fpag_reg.size {
                return Err(AdtError::InvalidRange);
            }
        }
        let mut sids = [0; 4];
        for (i, sid) in ane_cells::<4>(node, "sid")?.into_iter().enumerate() {
            if sid >= 32 || sids[..i].contains(&(sid as u8)) { return Err(AdtError::InvalidProperty); }
            sids[i] = sid as u8;
        }
        // A remap could alias an excluded stream. This profile has no verified remap policy.
        for (key, value) in node.properties() {
            if (key == "remap" && !value.is_empty())
                || (key.starts_with("dart-tunables-instance-") && !hw::DART_TUNABLE_KEYS.contains(&key))
                || (key.starts_with("dapf-instance-") && key != "dapf-instance-0")
                || (key.starts_with("bypass-") && key != "bypass-10") {
                return Err(AdtError::InvalidProperty);
            }
        }
        ane_property(node, "bypass-10")?;
        let page_size = number(ane_property(node, "page-size")?).ok_or(AdtError::InvalidProperty)?;
        let vm_word = |key| -> Result<u64> {
            let raw = ane_property(node, key)?;
            Ok(u64::from_le_bytes(raw.try_into().map_err(|_| AdtError::InvalidProperty)?))
        };
        let vm_base = vm_word("vm-base")?;
        let vm_size = vm_word("vm-size")?;
        if !page_size.is_power_of_two() || vm_size == 0 || (vm_base | vm_size) % page_size != 0
            || vm_base.checked_add(vm_size).is_none() {
            return Err(AdtError::InvalidRange);
        }
        Ok(Self {
            dart_id: ane_cells::<1>(node, "dart-id")?[0],
            trads, fpad_reg, dapf_entries, fpag_reg, fpag_slices, page_size,
            vm_base, vm_size, sids, bypass_mask: parse_bypass_mask(node), tunables,
        })
    }
}

impl AdtView<'_> {
    /// Discover only the documented t8132 aperture. A present but incomplete pair
    /// is an error. Other media paths do not depend on ANE discovery.
    pub fn ane(&self) -> Result<Option<AdtAne>> {
        let (mut ane, mut dart) = (None, None);
        traverse(self.bytes, |node, path| {
            if node.depth != 2 || !under_arm_io(path) || !node.enabled() { return Ok(false); }
            let slot = match node.name {
                "ane" => &mut ane,
                "dart-ane" => &mut dart,
                _ => return Ok(false),
            };
            if slot.replace((*node, *path)).is_some() { return Err(AdtError::InvalidProperty); }
            Ok(false)
        })?;
        let Some((node, path)) = ane else { return Ok(None) };
        let (dart, dart_path) = dart.ok_or(AdtError::InvalidProperty)?;
        ane_property(&node, "reg")?;
        ane_property(&dart, "reg")?;
        let chip_id = self.chip_id()?;
        let aperture = reg(&node, &path, 0)?;
        if chip_id != 0x8132 || node.regs()?.count() != 1
            || aperture != (Region { base: 0x5_0000_0000, size: 0x200_0000 }) {
            return Err(AdtError::InvalidRange);
        }
        let after = ANE_SHARED.base + ANE_SHARED.size;
        let regs = [
            Region { base: aperture.base, size: ANE_SHARED.base - aperture.base },
            Region { base: after, size: aperture.base + aperture.size - after },
        ];
        Ok(Some(AdtAne { chip_id, regs, dart: AdtAneDart::parse(&dart, &dart_path)? }))
    }

    fn resolve_node_pmgr_chain(&self, node: &AdtNode<'_>, out: &mut [u64; MAX_MEDIA_PMGR_CHAIN]) -> u8 {
        if let Some(gates) = node.prop("power-gates").or_else(|| node.prop("clock-gates")).filter(|b| !b.is_empty()) {
            if let Ok(n) = self.resolve_pmgr_chain_all(gates, out) {
                return n as u8;
            }
        }
        if let Some(id) = node.u32("pmgr-dev-id") {
            if let Ok(n) = self.resolve_pmgr_chain_all(&id.to_le_bytes(), out) {
                return n as u8;
            }
        }
        0
    }

    fn parse_media_dart(
        &self,
        dart_name: &str,
        iommu_parents: Option<&[u8]>,
        pmgr_regs: &[Region],
    ) -> Result<Option<AdtMediaDart>> {
        // Resolve dart node either by direct `/arm-io/dart-*` name or via `iommu-parent` mapper phandles.
        let mut parent_phandles = [0u32; MAX_MEDIA_DART_SIDS];
        let parent_n = collect_u32_array(iommu_parents, &mut parent_phandles) as usize;

        let mut matched_dart: Option<(AdtNode<'_>, Path<'_>)> = None;
        let mut mapper_sids = [0u8; MAX_MEDIA_DART_SIDS];
        let mut mapper_sid_n = 0usize;

        traverse(self.bytes, |n, p| {
            if !under_arm_io(p) || !n.enabled() {
                return Ok(false);
            }
            if n.depth == 2 && n.name == dart_name {
                matched_dart = Some((*n, *p));
            } else if n.depth == 3 && parent_n > 0 {
                if let Some(ph) = n.u32("AAPL,phandle").or_else(|| n.u32("phandle")) {
                    if parent_phandles[..parent_n].contains(&ph) {
                        if let Some(parent_node) = p[2] {
                            let mut parent_path = *p;
                            parent_path[2] = None;
                            parent_path[3] = None;
                            matched_dart = Some((parent_node, parent_path));
                        }
                        if let Some(sid) = n.u32("reg").filter(|&s| s <= 255) {
                            let sb = sid as u8;
                            if mapper_sid_n < MAX_MEDIA_DART_SIDS && !mapper_sids[..mapper_sid_n].contains(&sb) {
                                mapper_sids[mapper_sid_n] = sb;
                                mapper_sid_n += 1;
                            }
                        }
                    }
                }
            }
            Ok(false)
        })?;

        let Some((node, path)) = matched_dart else { return Ok(None) };
        let mut out = AdtMediaDart {
            dart_id: node.u32("dart-id").unwrap_or(0),
            irq: node.u32("interrupts"),
            vm_base: node.prop("vm-base").filter(|v| v.len() == 8).and_then(number).unwrap_or(0),
            vm_size: node.prop("vm-size").filter(|v| v.len() == 8).and_then(number).unwrap_or(0),
            bypass_mask: parse_bypass_mask(&node),
            ..AdtMediaDart::default()
        };

        // Classify `reg[i]` entries using `instance` 16-byte descriptors (`[tag:4][idx:4][name:8]`) when present.
        let mut raw_regs = [Region::default(); 8];
        let mut reg_n = 0usize;
        while reg_n < raw_regs.len() {
            match reg(&node, &path, reg_n) {
                Ok(r) => {
                    raw_regs[reg_n] = r;
                    reg_n += 1;
                }
                Err(_) => break,
            }
        }
        if let Some(inst) = node.prop("instance").filter(|b| b.len() >= 16) {
            for (idx, chunk) in inst.chunks_exact(16).enumerate() {
                if idx >= reg_n {
                    break;
                }
                let tag = word(&chunk[0..4]).unwrap_or(0);
                let r = raw_regs[idx];
                if r.size == 0 {
                    continue;
                }
                if tag == ADT_TAG_TRAD && (out.trad_count as usize) < MAX_MEDIA_DART_TRADS {
                    out.trads[out.trad_count as usize] = Some(r);
                    out.trad_count += 1;
                } else if tag == ADT_TAG_FPAG && out.fpag_reg.is_none() {
                    out.fpag_reg = Some(r);
                }
            }
        }
        if out.trad_count == 0 {
            for &r in &raw_regs[..reg_n] {
                if r.size == 0 || overlaps_any(r, pmgr_regs) {
                    continue;
                }
                if (out.trad_count as usize) < MAX_MEDIA_DART_TRADS {
                    out.trads[out.trad_count as usize] = Some(r);
                    out.trad_count += 1;
                }
            }
        }

        out.fpag_slice_count = collect_u32_array(node.prop("clock-protection-slice-index"), &mut out.fpag_slices);

        // Merge SIDs from `iommu-parent` mappers and the `sid` property on the DART node.
        for &sb in &mapper_sids[..mapper_sid_n] {
            if (out.sid_count as usize) < MAX_MEDIA_DART_SIDS {
                out.sids[out.sid_count as usize] = sb;
                out.sid_count += 1;
            }
        }
        if let Some(sid_prop) = node.prop("sid") {
            for chunk in sid_prop.chunks_exact(4) {
                if let Some(s) = word(chunk).filter(|&v| v <= 255) {
                    let sb = s as u8;
                    if (out.sid_count as usize) < MAX_MEDIA_DART_SIDS && !out.sids[..out.sid_count as usize].contains(&sb) {
                        out.sids[out.sid_count as usize] = sb;
                        out.sid_count += 1;
                    }
                }
            }
        }

        if let Some(remap) = node.prop("remap") {
            for chunk in remap.chunks_exact(4) {
                if (out.remap_count as usize) >= MAX_MEDIA_DART_REMAPS {
                    break;
                }
                out.remaps[out.remap_count as usize] = (chunk[0], chunk[1]);
                out.remap_count += 1;
            }
        }

        for (i, (entries, len)) in [
            (&mut out.tunables_inst0, &mut out.tunables_inst0_len),
            (&mut out.tunables_inst1, &mut out.tunables_inst1_len),
        ].into_iter().enumerate() {
            if let Some(trad) = out.trads[i] {
                let raw = node.prop(hw::DART_TUNABLE_KEYS[i]).unwrap_or_default();
                *len = hw::checked_dart_tunables(raw, trad, entries)? as u8;
            }
        }

        Ok(Some(out))
    }

    /// Discovers Apple Silicon hardware video & media engines (`AVE`, `AVD`, `SCALER0..1`,
    /// `JPEG0..1`) together with their paired DARTs, PMGR power-domain chains, and reset hooks.
    pub fn media_graph(&self) -> Result<AdtMediaGraph> {
        let chip_id = self.chip_id().unwrap_or(0);
        let mut pmgr_regs = [Region::default(); 8];
        let pmgr_n = self.node_regs("/arm-io/pmgr", &mut pmgr_regs);
        let pmgr_slice = &pmgr_regs[..pmgr_n];

        let mut graph = AdtMediaGraph { chip_id, ..AdtMediaGraph::default() };

        // 1. `/arm-io/ave`
        if let Some((node, path)) = self.find_arm_io_child("ave")? {
            let mut ave = AdtAve::default();
            for idx in 0..MAX_MEDIA_REGS {
                let Ok(r) = reg(&node, &path, idx) else { break };
                ave.regs[idx] = Some(r);
                ave.reg_count = (idx + 1) as u8;
                if overlaps_any(r, pmgr_slice) {
                    if ave.shared_pmgr_reg.is_none() {
                        ave.shared_pmgr_reg = Some(r);
                    }
                } else if idx == 2 && r.size == 0x4000 {
                    // `ave` reg[2] is the 16 KiB ASC/RTKit mailbox aperture on M1..M5 (`ave2`).
                    ave.asc_mailbox = Some(r);
                }
            }
            if ave.asc_mailbox.is_none() {
                // Fallback for layouts where the 16 KiB ASC mailbox sits at another non-PMGR index.
                for r in ave.regs[..ave.reg_count as usize].iter().flatten() {
                    if r.size == 0x4000 && !overlaps_any(*r, pmgr_slice) {
                        ave.asc_mailbox = Some(*r);
                        break;
                    }
                }
            }
            ave.irq_count = collect_u32_array(node.prop("interrupts"), &mut ave.irqs);
            ave.pmgr_chain_len = self.resolve_node_pmgr_chain(&node, &mut ave.pmgr_chain);
            ave.preloaded_fw = node.u32("pre-loaded").unwrap_or(0) != 0;
            if let Some(segs) = node.prop("segment-ranges") {
                for chunk in segs.chunks_exact(32) {
                    if (ave.fw_segment_count as usize) >= MAX_MEDIA_FW_SEGS {
                        break;
                    }
                    ave.fw_segments[ave.fw_segment_count as usize] = AdtFwSegment {
                        phys: number(&chunk[0..8]).unwrap_or(0),
                        iova: number(&chunk[8..16]).unwrap_or(0),
                        remap: number(&chunk[16..24]).unwrap_or(0),
                        size: word(&chunk[24..28]).unwrap_or(0),
                        flags: word(&chunk[28..32]).unwrap_or(0),
                    };
                    ave.fw_segment_count += 1;
                }
            }
            ave.dart = self.parse_media_dart("dart-ave", node.prop("iommu-parent"), pmgr_slice)?;
            graph.ave = Some(ave);
        }

        // 2. `/arm-io/avd`
        if let Some((node, path)) = self.find_arm_io_child("avd")? {
            let mut avd = AdtAvd {
                avd_version: node.u32("avd-version").unwrap_or(0),
                h264_playback_level: node.u32("h264-playback-level").unwrap_or(0),
                decode_samples_per_sec: node.u32("decode-samples-per-second").unwrap_or(0),
                ads_present: node.u32("ads-present").unwrap_or(0) != 0,
                ..AdtAvd::default()
            };
            for idx in 0..MAX_MEDIA_REGS {
                let Ok(r) = reg(&node, &path, idx) else { break };
                avd.regs[idx] = Some(r);
                avd.reg_count = (idx + 1) as u8;
            }
            avd.irq_count = collect_u32_array(node.prop("interrupts"), &mut avd.irqs);
            avd.pmgr_chain_len = self.resolve_node_pmgr_chain(&node, &mut avd.pmgr_chain);
            avd.reset_ps_reg = parse_arst_dev_id(&node, "function-avd_reset")
                .or_else(|| parse_arst_dev_id(&node, "function-device_reset"))
                .and_then(|id| self.resolve_pmgr_ps_reg(id));
            avd.dart = self.parse_media_dart("dart-avd", node.prop("iommu-parent"), pmgr_slice)?;
            graph.avd = Some(avd);
        }

        // 3. `/arm-io/scaler0..1`
        for (slot, (name, dart_name)) in [("scaler0", "dart-scaler"), ("scaler1", "dart-scaler1")].into_iter().enumerate() {
            if let Some((node, path)) = self.find_arm_io_child(name)? {
                let mut sc = AdtScaler {
                    index: slot as u8,
                    hardware_version: node.u32("hardware-version").unwrap_or(0),
                    ..AdtScaler::default()
                };
                for idx in 0..MAX_MEDIA_REGS {
                    let Ok(r) = reg(&node, &path, idx) else { break };
                    sc.regs[idx] = Some(r);
                    sc.reg_count = (idx + 1) as u8;
                }
                sc.irq_count = collect_u32_array(node.prop("interrupts"), &mut sc.irqs);
                sc.pmgr_chain_len = self.resolve_node_pmgr_chain(&node, &mut sc.pmgr_chain);
                sc.reset_ps_reg = parse_arst_dev_id(&node, "function-device_reset")
                    .and_then(|id| self.resolve_pmgr_ps_reg(id));
                sc.dart = self.parse_media_dart(dart_name, node.prop("iommu-parent"), pmgr_slice)?;
                graph.scalers[slot] = Some(sc);
            }
        }

        // 4. `/arm-io/jpeg0..1`
        for (slot, (name, dart_name)) in [("jpeg0", "dart-jpeg0"), ("jpeg1", "dart-jpeg1")].into_iter().enumerate() {
            if let Some((node, path)) = self.find_arm_io_child(name)? {
                let mut jp = AdtJpeg { index: slot as u8, ..AdtJpeg::default() };
                for idx in 0..MAX_MEDIA_REGS {
                    let Ok(r) = reg(&node, &path, idx) else { break };
                    jp.regs[idx] = Some(r);
                    jp.reg_count = (idx + 1) as u8;
                }
                jp.irq_count = collect_u32_array(node.prop("interrupts"), &mut jp.irqs);
                jp.pmgr_chain_len = self.resolve_node_pmgr_chain(&node, &mut jp.pmgr_chain);
                jp.dart = self.parse_media_dart(dart_name, node.prop("iommu-parent"), pmgr_slice)?;
                graph.jpegs[slot] = Some(jp);
            }
        }

        Ok(graph)
    }

    /// Discovers `/arm-io/pmp` together with its `dart-pmp` IOMMU, PMGR power-domain chain,
    /// pre-loaded SRAM/firmware segments, and `/chosen` board/DRAM identifiers (`§9.17`).
    pub fn pmp(&self) -> Result<Option<AdtPmp>> {
        let Some((node, path)) = self.find_arm_io_child("pmp")? else {
            return Ok(None);
        };
        let mut pmgr_regs = [Region::default(); 8];
        let pmgr_n = self.node_regs("/arm-io/pmgr", &mut pmgr_regs);
        let pmgr_slice = &pmgr_regs[..pmgr_n];

        let mut pmp = AdtPmp::default();
        for idx in 0..MAX_MEDIA_REGS {
            let Ok(r) = reg(&node, &path, idx) else { break };
            pmp.regs[idx] = Some(r);
            pmp.reg_count = (idx + 1) as u8;
        }
        pmp.asc_reg = pmp.regs[0];
        pmp.sram_reg = pmp.regs[2];
        let ptd_idx = node.u32("ptd-update-reg-index").unwrap_or(3) as usize;
        pmp.ptd_write_reg = pmp.regs.get(ptd_idx).copied().flatten().or(pmp.regs[3]);
        pmp.irq_count = collect_u32_array(node.prop("interrupts"), &mut pmp.irqs);
        pmp.pmgr_chain_len = self.resolve_node_pmgr_chain(&node, &mut pmp.pmgr_chain);
        pmp.pio_vm_base = node.prop("pio-vm-base").filter(|v| v.len() == 8).and_then(number).unwrap_or(0);
        pmp.pio_vm_size = node.prop("pio-vm-size").filter(|v| v.len() == 8).and_then(number).unwrap_or(0);
        pmp.has_pio_ranges = node.prop("pio-ranges").is_some_and(|v| !v.is_empty());

        let nub = self.find_path("/arm-io/pmp/iop-pmp-nub");
        pmp.preloaded_fw = node.u32("pre-loaded").unwrap_or(0) != 0
            || nub.and_then(|n| n.u32("pre-loaded")).unwrap_or(0) != 0;
        let segs_raw = node
            .prop("segment-ranges")
            .or_else(|| nub.and_then(|n| n.prop("segment-ranges")));
        if let Some(segs) = segs_raw {
            for chunk in segs.chunks_exact(32) {
                if (pmp.fw_segment_count as usize) >= MAX_MEDIA_FW_SEGS {
                    break;
                }
                pmp.fw_segments[pmp.fw_segment_count as usize] = AdtFwSegment {
                    phys: number(&chunk[0..8]).unwrap_or(0),
                    iova: number(&chunk[8..16]).unwrap_or(0),
                    remap: number(&chunk[16..24]).unwrap_or(0),
                    size: word(&chunk[24..28]).unwrap_or(0),
                    flags: word(&chunk[28..32]).unwrap_or(0),
                };
                pmp.fw_segment_count += 1;
            }
        }

        if let Some(chosen) = self.find_path("/chosen") {
            pmp.board_id = chosen.u32("board-id").unwrap_or(0);
            pmp.dram_vendor_id = chosen.u32("dram-vendor-id").unwrap_or(0);
            pmp.dram_size = chosen.prop("dram-size").filter(|v| v.len() == 8).and_then(number).unwrap_or(0);
        }
        if pmp.board_id == 0 {
            if let Some(product) = self.find_path("/product") {
                pmp.board_id = product.u32("board-id").unwrap_or(0);
            }
        }
        pmp.dart = self.parse_media_dart("dart-pmp", node.prop("iommu-parent"), pmgr_slice)?;
        Ok(Some(pmp))
    }

    /// Reads a raw property slice from `/arm-io/pmp/iop-pmp-nub/<prop_name>` for serving PMP
    /// `ep = 0x20` `REGISTER_IOREG (0x32)` queries on demand (`§9.17.3`).
    pub fn pmp_nub_prop(&self, prop_name: &str) -> Option<&[u8]> {
        self.find_path("/arm-io/pmp/iop-pmp-nub")?.prop(prop_name)
    }

    /// Reads the optional `/arm-io/pmp/pio-ranges` byte slice (`GET_IOVA_TABLE`, `§9.17.3`).
    pub fn pmp_pio_ranges(&self) -> Option<&[u8]> {
        self.find_path("/arm-io/pmp")?.prop("pio-ranges").filter(|v| !v.is_empty())
    }

    fn find_arm_io_child(&self, target: &str) -> Result<Option<(AdtNode<'_>, Path<'_>)>> {
        let mut found = None;
        traverse(self.bytes, |n, p| {
            if n.depth == 2 && under_arm_io(p) && n.enabled() && n.name == target {
                found = Some((*n, *p));
                return Ok(true);
            }
            Ok(false)
        })?;
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn adt_node(name: &str, props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((props.len() + 1) as u32).to_le_bytes());
        out.extend_from_slice(&(children.len() as u32).to_le_bytes());
        let mut emit = |k: &str, v: &[u8]| {
            let mut kb = [0u8; 32];
            kb[..k.len()].copy_from_slice(k.as_bytes());
            out.extend_from_slice(&kb);
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        };
        let mut nv = name.as_bytes().to_vec();
        nv.push(0);
        emit("name", &nv);
        for (k, v) in props {
            emit(k, v);
        }
        for c in children {
            out.extend_from_slice(c);
        }
        out
    }

    fn u32s(vals: &[u32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn regs(pairs: &[(u64, u64)]) -> Vec<u8> {
        pairs.iter().flat_map(|(b, s)| [b.to_le_bytes(), s.to_le_bytes()].concat()).collect()
    }

    fn ane_tree(edit: impl FnOnce(&mut Vec<(&'static str, Vec<u8>)>)) -> Vec<u8> {
        // Keep BRD and BWR out of index order. Register translation adds the arm-io offset.
        let instances = [
            *b"TRAD\0\0\0\0DARTLLT\0", *b"TRAD\x02\0\0\0DARTBWR\0", *b"TRAD\x01\0\0\0DARTBRD\0",
            *b"FPAD\0\0\0\0DAPFLLT\0", *b"FPAG\0\0\0\0PS_PROT\0",
        ].concat();
        let updates = |instance: u32, count: u32| {
            (0..count).flat_map(|i| u32s(&[0x200 + (i % 4) * 4, 4, 0xffff, 0, instance * 100 + i, 0])).collect()
        };
        let mut dapf = Vec::new();
        for i in 1u32..=5 {
            dapf.extend(u32s(&[i * 0x4000, 1, i * 0x4000 + 0x3fff, 1, 0x20 + i, 0, 4 + i, 0, 0, 0, 0, 0, 0xa502_0100]));
        }
        let mut props = alloc::vec![
            ("dart-id", u32s(&[0x1c])), ("instance", instances),
            ("reg", regs(&[(0x3_0180_0000, 0xc000), (0x3_0184_0000, 0xc000), (0x3_0182_0000, 0xc000),
                           (0x3_0181_0000, 0x4000), (0x1_8079_c000, 0x4000)])),
            ("clock-protection-slice-index", u32s(&[37, 36, 35])), ("dapf-instance-0", dapf),
            ("vm-base", 0x100_0000_0000u64.to_le_bytes().to_vec()), ("vm-size", 0x300_0000_0000u64.to_le_bytes().to_vec()),
            ("page-size", u32s(&[0x4000])), ("sid", u32s(&[0, 10, 11, 15])), ("bypass-10", Vec::new()),
            ("dart-tunables-instance-0", updates(0, 6)), ("dart-tunables-instance-1", updates(1, 22)),
            ("dart-tunables-instance-2", updates(2, 22)),
        ];
        edit(&mut props);
        let props: Vec<_> = props.iter().map(|(key, value)| (*key, value.as_slice())).collect();
        let dart = adt_node("dart-ane", &props, &[]);
        let ane = adt_node("ane", &[("reg", &regs(&[(0x3_0000_0000, 0x200_0000)]))], &[]);
        let ranges = [0u64, 0x2_0000_0000, 0x4_0000_0000].map(u64::to_le_bytes).concat();
        let io = adt_node("arm-io", &[("compatible", b"arm-io,t8132\0"), ("ranges", &ranges)], &[ane, dart]);
        adt_node("device-tree", &[], &[io])
    }

    #[test]
    fn ane_preserves_all_updates_dapf_records_and_shared_exclusion() {
        let tree = ane_tree(|_| {});
        let view = AdtView::parse(&tree).unwrap();
        let ane = view.ane().unwrap().unwrap();
        assert_eq!(ane.chip_id, 0x8132);
        assert_eq!(ane.regs[0].base + ane.regs[0].size, 0x5_0165_c000);
        assert_eq!(ane.regs[1].base, 0x5_0166_0000);
        assert_eq!(ane.regs[1].base + ane.regs[1].size, 0x5_0200_0000);
        let dart = ane.dart;
        assert_eq!(dart.trads.map(|r| r.base), [0x5_0180_0000, 0x5_0182_0000, 0x5_0184_0000]);
        assert_eq!(dart.fpad_reg.base, 0x5_0181_0000);
        assert_eq!(dart.fpag_reg.base, 0x3_8079_c000);
        assert_eq!(dart.fpag_slices, [37, 36, 35]);
        assert_eq!(dart.sids, [0, 10, 11, 15]);
        assert_eq!(dart.bypass_mask, 1 << 10);
        assert_eq!((dart.page_size, dart.vm_base, dart.vm_size), (0x4000, 1 << 40, 3 << 40));
        for (i, count) in [6, 22, 22].into_iter().enumerate() {
            let entries = dart.tunables(i).unwrap();
            assert_eq!(entries.len(), count);
            assert_eq!(view.dart_tunables(dart.trads[0].base, i as u8).unwrap().len(), count * 24);
            for (j, t) in entries.iter().enumerate() {
                assert_eq!(*t, AdtTunable32 { offset: 0x200 + (j as u32 % 4) * 4, mask: 0xffff, value: (i * 100 + j) as u32 });
            }
        }
        assert_eq!(dart.tunables(3), None);
        for (i, entry) in (1u32..=5).zip(dart.dapf_entries) {
            assert_eq!(entry.start(), (1 << 32) + u64::from(i) * 0x4000);
            assert_eq!(entry.end(), entry.start() + 0x3fff);
            assert_eq!((entry.r20(), entry.r4(), entry.control(), entry.0[51]), (0x20 + i, 4 + i, 0x12, 0xa5));
        }
    }

    #[test]
    fn ane_rejects_partial_and_missing_records() {
        for (key, stride) in [
            ("instance", 16), ("reg", 16), ("dapf-instance-0", 52), ("clock-protection-slice-index", 4),
            ("sid", 4), ("dart-tunables-instance-0", 24), ("dart-tunables-instance-1", 24), ("dart-tunables-instance-2", 24),
        ] {
            for remove in [1, stride] {
                let tree = ane_tree(|props| {
                    let (_, raw) = props.iter_mut().find(|p| p.0 == key).unwrap();
                    raw.truncate(raw.len() - remove);
                });
                assert!(AdtView::parse(&tree).unwrap().ane().is_err(), "{key} minus {remove}");
            }
        }
        let tree = ane_tree(|p| p.retain(|(k, _)| *k != "dart-tunables-instance-2"));
        assert_eq!(AdtView::parse(&tree).unwrap().ane(), Err(AdtError::InvalidProperty));
        assert!(AdtView::parse(&tree[..tree.len() - 1]).is_err());
    }

    #[test]
    fn ane_rejects_malformed_entries_even_in_the_last_slot() {
        let reject = |key: &str, change: fn(&mut Vec<u8>), expected| {
            let tree = ane_tree(|props| change(&mut props.iter_mut().find(|p| p.0 == key).unwrap().1));
            assert_eq!(AdtView::parse(&tree).unwrap().ane(), Err(expected), "{key}");
        };
        use AdtError::{InvalidProperty, InvalidRange, OutputFull};
        reject("dart-tunables-instance-2", |v| v[21 * 24 + 4] = 8, InvalidProperty);
        reject("dart-tunables-instance-1", |v| v[21 * 24 + 12] = 1, InvalidProperty);
        reject("dart-tunables-instance-0", |v| v[20] = 1, InvalidProperty);
        reject("dart-tunables-instance-0", |v| v[0] = 1, InvalidProperty);
        reject("dart-tunables-instance-1", |v| v[1] = 0xc0, InvalidRange);
        reject("dart-tunables-instance-2", |v| v.extend_from_within(..11 * 24), OutputFull);
        reject("dapf-instance-0", |v| v[4 * 52 + 7] = 1, InvalidRange);
        reject("dapf-instance-0", |v| v.push(0), InvalidProperty);
        reject("instance", |v| v[20] = 0, InvalidProperty);
        reject("instance", |v| v[3 * 16 + 4] = 1, InvalidProperty);
        reject("reg", |v| v.copy_within(..8, 16), InvalidRange);
        reject("reg", |v| v[3 * 16 + 9] = 1, InvalidRange);
        reject("clock-protection-slice-index", |v| v[4] = 37, InvalidRange);
        reject("sid", |v| v[4] = 0, InvalidProperty);
        reject("vm-base", |v| v.truncate(4), InvalidProperty);
        reject("vm-size", |v| v.fill(0xff), InvalidRange);
    }

    #[test]
    fn ane_rejects_ambiguous_properties_and_unknown_stream_policy() {
        for key in ["reg", "instance", "dart-tunables-instance-1", "dapf-instance-0", "bypass-10",
                    "bypass-11", "remap", "dart-tunables-instance-3"] {
            let tree = ane_tree(|props| props.push((key, u32s(&[1]))));
            assert_eq!(AdtView::parse(&tree).unwrap().ane(), Err(AdtError::InvalidProperty), "{key}");
        }
        let tree = ane_tree(|props| props.retain(|(k, _)| *k != "bypass-10"));
        assert_eq!(AdtView::parse(&tree).unwrap().ane(), Err(AdtError::InvalidProperty));
        let empty = adt_node("device-tree", &[], &[]);
        assert_eq!(AdtView::parse(&empty).unwrap().ane(), Ok(None));
    }

    #[test]
    fn legacy_media_tunables_fill_the_existing_arrays_without_truncation() {
        let parse = |count| {
            let updates = u32s(&[0x100, 4, 0xffff, 0, 0x1234, 0]).repeat(count);
            let dart = adt_node("dart-ave", &[
                ("reg", &regs(&[(0x10000, 0xc000), (0x30000, 0xc000)])),
                ("dart-tunables-instance-0", &updates), ("dart-tunables-instance-1", &updates),
            ], &[]);
            let io = adt_node("arm-io", &[("ranges", &[])], &[dart]);
            let tree = adt_node("device-tree", &[], &[io]);
            AdtView::parse(&tree).unwrap().parse_media_dart("dart-ave", None, &[])
        };
        let dart = parse(MAX_DART_TUNABLES).unwrap().unwrap();
        assert_eq!(usize::from(dart.tunables_inst0_len), MAX_DART_TUNABLES);
        assert_eq!(dart.tunables_inst1_len, dart.tunables_inst0_len);
        assert_eq!(dart.tunables_inst1, dart.tunables_inst0);
        assert_eq!(dart.tunables_inst1[MAX_DART_TUNABLES - 1].value, 0x1234);
        assert_eq!(parse(MAX_DART_TUNABLES + 1), Err(AdtError::OutputFull));
    }

    fn pmgr_dev_long(id: u16, parent0: u16, parent1: u16, bank: u8, off_idx: u8, virt: bool) -> [u8; 48] {
        let mut d = [0u8; 48];
        if virt {
            d[0] = 0x10;
        }
        d[4..6].copy_from_slice(&parent0.to_le_bytes());
        d[6..8].copy_from_slice(&parent1.to_le_bytes());
        d[10] = off_idx;
        d[11] = bank;
        d[26..28].copy_from_slice(&id.to_le_bytes());
        d
    }

    #[test]
    fn discovers_m4_media_graph_with_pmgr_chains_darts_and_ave_firmware() {
        // Synthetic M4-shaped ADT (`#address-cells = 2`, `#size-cells = 2`, `/arm-io` offset `0x2_0000_0000`).
        let ps_regs = u32s(&[0, 0x0000, 0x1000, 0, 0x8000, 0x1000]);
        let mut devices = Vec::new();
        // Long layout (`devices[3] == devices[51] == 0`):
        devices.extend_from_slice(&pmgr_dev_long(0x0023, 0, 0, 0, 0x10, false)); // MEDIA -> +0x80
        devices.extend_from_slice(&pmgr_dev_long(0x004e, 0x23, 0, 0, 0x61, false)); // VENC_SYS -> +0x308
        devices.extend_from_slice(&pmgr_dev_long(0x00ac, 0x4e, 0, 1, 0x00, false)); // VENC_DMA -> +0x8000
        devices.extend_from_slice(&pmgr_dev_long(0x0180, 0xac, 0, 0, 0, true)); // VENC-DMA-V (virtual)
        devices.extend_from_slice(&pmgr_dev_long(0x009d, 0x23, 0, 0, 0xb0, false)); // AVD_SYS -> +0x580
        devices.extend_from_slice(&pmgr_dev_long(0x0099, 0x23, 0, 0, 0xac, false)); // MSR -> +0x560
        devices.extend_from_slice(&pmgr_dev_long(0x009a, 0x99, 0, 0, 0xad, false)); // MSR_ASE_CORE -> +0x568

        let pmgr = adt_node(
            "pmgr",
            &[("reg", &regs(&[(0x1_8070_0000, 0xcc000)])), ("ps-regs", &ps_regs), ("devices", &devices)],
            &[],
        );
        // t8132 update counts: dart-ave 23 + 6, dart-avd 22, dart-scaler 24.
        let updates = |count: u32| -> Vec<u8> {
            (0..count).flat_map(|i| u32s(&[0x100 + (i % 8) * 4, 4, 0xffff, 0, i, 0])).collect()
        };

        let mapper_ave = adt_node("mapper-ave", &[("AAPL,phandle", &u32s(&[0x15b])), ("reg", &u32s(&[0]))], &[]);
        let inst_ave: Vec<u8> = [
            *b"TRAD\0\0\0\0DART\0\0\0\0",
            *b"TRAD\x01\0\0\0CPUDART\0",
            *b"FPAG\0\0\0\0PS_PROT\0",
        ]
        .concat();
        let dart_ave = adt_node(
            "dart-ave",
            &[
                ("dart-id", &u32s(&[0x19])),
                ("reg", &regs(&[(0x2_2108_0000, 0xc000), (0x2_210a_0000, 0xc000), (0x1_8079_c000, 0x4000)])),
                ("instance", &inst_ave),
                ("vm-base", &0x100_0000_0000u64.to_le_bytes()),
                ("vm-size", &0x300_0000_0000u64.to_le_bytes()),
                ("bypass-15", &[]),
                ("remap", &[1, 0, 0, 0]),
                ("clock-protection-slice-index", &u32s(&[10, 11])),
                ("interrupts", &u32s(&[0x3c7])),
                ("dart-tunables-instance-0", &updates(23)),
                ("dart-tunables-instance-1", &updates(6)),
            ],
            &[mapper_ave],
        );

        let mut segs = Vec::new();
        segs.extend_from_slice(&0x100_00b7_8000u64.to_le_bytes());
        segs.extend_from_slice(&0u64.to_le_bytes());
        segs.extend_from_slice(&0x100_0000_0000u64.to_le_bytes());
        segs.extend_from_slice(&0x14_8000u32.to_le_bytes());
        segs.extend_from_slice(&1u32.to_le_bytes());
        let ave = adt_node(
            "ave",
            &[
                (
                    "reg",
                    &regs(&[
                        (0x2_2110_0000, 0x45c000),
                        (0x2_2180_0000, 0x800000),
                        (0x2_2105_0000, 0x4000),
                        (0x1_8070_8000, 0x4000),
                        (0x2_2000_0000, 0x100_0000),
                    ]),
                ),
                ("power-gates", &u32s(&[0x180])),
                ("interrupts", &u32s(&[0x3ca, 0x3c4])),
                ("iommu-parent", &u32s(&[0x15b])),
                ("pre-loaded", &u32s(&[1])),
                ("segment-ranges", &segs),
            ],
            &[],
        );

        let mapper_avd0 = adt_node("mapper-avd", &[("AAPL,phandle", &u32s(&[0x15e])), ("reg", &u32s(&[0]))], &[]);
        let mapper_avd1 = adt_node("mapper-avd-piodma", &[("AAPL,phandle", &u32s(&[0x15f])), ("reg", &u32s(&[1]))], &[]);
        let dart_avd = adt_node(
            "dart-avd",
            &[
                ("dart-id", &u32s(&[0x1a])),
                ("reg", &regs(&[(0x1_a102_0000, 0x20000), (0x1_8079_c000, 0x4000)])),
                ("vm-base", &0x100_0000_0000u64.to_le_bytes()),
                ("vm-size", &0x300_0000_0000u64.to_le_bytes()),
                ("sid", &u32s(&[0, 1, 2])),
                ("dart-tunables-instance-0", &updates(22)),
            ],
            &[mapper_avd0, mapper_avd1],
        );
        let avd = adt_node(
            "avd",
            &[
                ("reg", &regs(&[(0x1_a000_0000, 0x140_4000)])),
                ("avd-version", &u32s(&[4])),
                ("h264-playback-level", &u32s(&[42])),
                ("decode-samples-per-second", &u32s(&[0x1b703])),
                ("ads-present", &u32s(&[1])),
                ("power-gates", &u32s(&[0x9d])),
                ("function-avd_reset", &u32s(&[0xd3, ADT_TAG_ARST, 0x9d])),
                ("iommu-parent", &u32s(&[0x15e, 0x15f])),
                ("interrupts", &u32s(&[0x3b4, 0x3b5])),
            ],
            &[],
        );

        let mapper_sc0 = adt_node("mapper-scaler", &[("AAPL,phandle", &u32s(&[0x151])), ("reg", &u32s(&[0]))], &[]);
        let dart_scaler = adt_node(
            "dart-scaler",
            &[
                ("dart-id", &u32s(&[0x16])),
                ("reg", &regs(&[(0x3_0526_0000, 0x20000)])),
                ("vm-base", &0x100_0000_0000u64.to_le_bytes()),
                ("vm-size", &0x300_0000_0000u64.to_le_bytes()),
                ("sid", &u32s(&[0, 1])),
                ("dart-tunables-instance-0", &updates(24)),
            ],
            &[mapper_sc0],
        );
        let scaler0 = adt_node(
            "scaler0",
            &[
                ("reg", &regs(&[(0x3_0500_0000, 0x38000), (0x3_0521_0000, 0x4000)])),
                ("hardware-version", &u32s(&[20])),
                ("power-gates", &u32s(&[0x9a])),
                ("function-device_reset", &u32s(&[0xd3, ADT_TAG_ARST, 0x99])),
                ("iommu-parent", &u32s(&[0x151])),
                ("interrupts", &u32s(&[0x410, 0x412])),
            ],
            &[],
        );

        let chosen = adt_node("chosen", &[("chip-id", &u32s(&[0x8132]))], &[]);
        let ranges = [0u64.to_le_bytes(), 0x2_0000_0000u64.to_le_bytes(), 0x4_0000_0000u64.to_le_bytes()].concat();
        let u32_2 = u32s(&[2]);
        let arm_io = adt_node(
            "arm-io",
            &[("#address-cells", &u32_2), ("#size-cells", &u32_2), ("ranges", &ranges)],
            &[pmgr, ave, dart_ave, avd, dart_avd, scaler0, dart_scaler],
        );
        let root = adt_node("device-tree", &[("#address-cells", &u32_2), ("#size-cells", &u32_2)], &[chosen, arm_io]);

        let view = AdtView::parse(&root).unwrap();
        let g = view.media_graph().unwrap();
        assert_eq!(g.chip_id, 0x8132);

        let ave = g.ave.expect("AVE discovered");
        assert_eq!(ave.reg_count, 5);
        assert_eq!(ave.asc_mailbox.unwrap().base, 0x4_2105_0000);
        assert_eq!(ave.shared_pmgr_reg.unwrap().base, 0x3_8070_8000);
        assert!(ave.preloaded_fw);
        assert_eq!(ave.fw_segment_count, 1);
        assert_eq!(ave.fw_segments[0].remap, 0x100_0000_0000);
        assert_eq!(ave.fw_segments[0].size, 0x14_8000);
        assert_eq!(
            &ave.pmgr_chain[..ave.pmgr_chain_len as usize],
            &[0x3_8070_0080, 0x3_8070_0308, 0x3_8070_8000],
            "parents first: MEDIA -> VENC_SYS -> VENC_DMA"
        );
        let d_ave = ave.dart.expect("dart-ave paired");
        assert_eq!(d_ave.dart_id, 0x19);
        assert_eq!(d_ave.trad_count, 2);
        assert_eq!(d_ave.trads[0].unwrap().base, 0x4_2108_0000);
        assert_eq!(d_ave.trads[1].unwrap().base, 0x4_210a_0000);
        assert_eq!(d_ave.fpag_reg.unwrap().base, 0x3_8079_c000);
        assert_eq!(&d_ave.fpag_slices[..d_ave.fpag_slice_count as usize], &[10, 11]);
        assert!(d_ave.is_three_table());
        assert_eq!(d_ave.va_bits(), 42);
        assert_eq!(d_ave.bypass_mask, 1 << 15);
        assert_eq!(&d_ave.remaps[..d_ave.remap_count as usize], &[(1, 0)]);
        assert_eq!((d_ave.tunables_inst0_len, d_ave.tunables_inst1_len), (23, 6));
        assert_eq!(d_ave.tunables_inst0[22], AdtTunable32 { offset: 0x118, mask: 0xffff, value: 22 });

        let avd = g.avd.expect("AVD discovered");
        assert!(avd.supports_av1());
        assert_eq!(avd.reset_ps_reg, Some(0x3_8070_0580));
        assert_eq!(avd.regs[0].unwrap().base, 0x3_a000_0000);
        let d_avd = avd.dart.expect("dart-avd paired");
        assert_eq!(&d_avd.sids[..d_avd.sid_count as usize], &[0, 1, 2]);
        assert_eq!(d_avd.tunables_inst0_len, 22);

        let sc = g.scalers[0].expect("SCALER0 discovered");
        assert_eq!(sc.hardware_version, 20);
        assert_eq!(sc.reset_ps_reg, Some(0x3_8070_0560));
        assert_eq!(&sc.pmgr_chain[..sc.pmgr_chain_len as usize], &[0x3_8070_0080, 0x3_8070_0560, 0x3_8070_0568]);
        let d_sc = sc.dart.expect("dart-scaler paired");
        assert_eq!(d_sc.tunables_inst0_len, 24);
        assert_eq!(d_sc.tunables_inst0[23].value, 23);
        assert!(g.scalers[1].is_none());
    }
}
