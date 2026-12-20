//! Apple firmware device trees and the flattened tree passed to the kernel.
//! The containing crate is `#![no_std]`. All storage is borrowed or fixed-size.
//!
//! - this module: the ADT parser, the boot summary (interrupt controller, watchdogs, UARTs,
//!   PMGR, the DFU USB-C port, SMC) and the reserved-memory union;
//! - [`hw`]: the hardware brought up past the console (USB-C host ports, the PCIe root
//!   complex, ANS2 NVMe with its SART, CPU wake registers, PMGR power-state registers);
//! - `fdt`: the flattened tree handed to the kernel ([`synthesize_apple_fdt`]).
#![forbid(unsafe_code)]

use crate::apple_silicon::{AicGen, AicNode, FbFormat};
use makepad_os_core::dtb::{DtbMemRegion, DtbRegionList, DTB_MAX_REGIONS};

pub mod display;
mod fdt;
pub mod hw;
pub mod media;
pub mod patch;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_m4;

pub use display::{AdtDartPt, AdtDisplayDart, AdtDisplayGraph, AdtDisplayPipe, AdtDptxPhy, AdtHdmiHpd, DisplayPipeId, MAX_DISPLAY_PIPES};
pub use fdt::{synthesize_apple_fdt, synthesize_apple_fdt_for_stage1, Stage1Chosen, Stage1SmpHandoff};
pub use hw::{
    AdtAnsNvme, AdtCpuWake, AdtPcie, AdtPciePort, AdtSmcGpio, AdtTunable32, PcieRangeSpec,
    MAX_BT_BOARD_LEN, MAX_DART_TUNABLES, MAX_PCIE_PORTS, MAX_PCIE_RANGES, MAX_USB_PORTS,
};
pub use media::{
    AdtAne, AdtAneDart, AdtAvd, AdtAve, AdtDapfEntry, AdtFwSegment, AdtJpeg, AdtMediaDart,
    AdtMediaGraph, AdtPmp, AdtScaler,
};
pub use patch::{hide_usb_port, hide_usb_port_and_paths, rewrite_adt, HiddenUsbSummary, PropOverride};

pub const ADT_MAX_DEPTH: usize = 16;
pub const MAX_FDT_SIZE: usize = 2 << 20;
type Region = DtbMemRegion;
type Path<'a> = [Option<AdtNode<'a>>; ADT_MAX_DEPTH];
type Result<T> = core::result::Result<T, AdtError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdtError {
    Truncated,
    Depth,
    TrailingData,
    InvalidProperty,
    InvalidRange,
    MissingChip,
    OutputFull,
    NoPlacement,
}
#[derive(Clone, Copy, Debug)]
pub struct AdtView<'a> {
    bytes: &'a [u8],
}
#[derive(Clone, Copy, Debug)]
pub struct AdtNode<'a> {
    pub name: &'a str,
    pub depth: usize,
    pub addr_cells: u32,
    pub size_cells: u32,
    props: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtUsbPort {
    pub dwc3: Region,
    /// Controller configuration window at usb-drdN reg 1.
    pub drd_cfg: Option<Region>,
    /// Present only when the controller and its stream ID could be associated: the DART's
    /// first instance (`DARTLLT` on T8110).
    pub dart: Option<Region>,
    /// The same DART's second translation instance (`DARTBLK`), programmed like the first.
    pub dart_blk: Option<Region>,
    pub dart_sid: u32,
    /// Firmware's first DMA address, or zero when absent.
    pub dart_vm_base: u64,
    /// Bitmask of hardware SIDs to program (always includes `1 << dart_sid` plus any `from_sid`
    /// whose 4-byte `dart/remap` entry `[from, to, _, _]` targets `dart_sid`).
    pub dart_sid_mask: u32,
    pub spmi: Option<Region>,
    pub hpm_sid: Option<u8>,
    pub atc_phy: Option<Region>,
    /// The USB2 PHY block at `atc-phyN` reg 0.
    pub usb2_phy: Option<Region>,
    /// ATC common registers and the AXI-to-fabric bridge (atc-phyN reg 1 and 3).
    pub atc_common: Option<Region>,
    pub axi2af: Option<Region>,
    pub atc_common_tunable: Option<(u32, u32, u32)>,
    /// The PIPE handler that muxes the USB3 PIPE (`usb-drdN` reg 3).
    pub pipehandler: Option<Region>,
    pub pmgr_dev_id: Option<u32>,
    pub dart_pmgr_id: Option<u32>,
    pub phy_pmgr_id: Option<u32>,
    /// Decoded (offset, mask, value) from `atc-phyN/tunable_USB2PHY_DEV` (12 bytes: u32 off_and_size, u32 mask, u32 val).
    pub usb2_dev_tunable: Option<(u32, u32, u32)>,
    /// Decoded (offset, mask, value) from `usb-drdN/tunable_PIPE_HANDLER_DEFAULT`, if present.
    pub pipehandler_tunable: Option<(u32, u32, u32)>,
    pub is_dfu: bool,
    /// Firmware excludes this port from USB device mode.
    pub device_disabled: bool,
}
/// The register windows of one `usb-drd*` node, read where its bus path is known.
#[derive(Clone, Copy, Debug)]
struct UsbRegs {
    dwc3: Region,
    drd_cfg: Option<Region>,
    pipehandler: Option<Region>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtHardwareSummary {
    pub chip_id: u32,
    pub board_id: u32,
    pub die_count: u32,
    pub aic: Option<AicNode>,
    pub wdt: [Option<Region>; 2],
    pub wdt_ap_deadline: Option<Region>,
    pub wdt_ap_config: Option<Region>,
    pub s5l_uart: Option<Region>,
    pub dockchannel_uart: Option<Region>,
    pub pmgr: [Option<Region>; 4],
    /// A marked device port, else the one port without `usb-restore-disable` (both is_dfu
    /// true), else the sole candidate with is_dfu false.
    pub usb_dfu: Option<AdtUsbPort>,
    /// The other `usb-drd*` ports that master through a DART, for host mode. Empty unless the
    /// DFU port was identified, so the console's port can never be taken for a host.
    pub usb_hosts: [Option<AdtUsbPort>; MAX_USB_PORTS],
    /// `/arm-io/smc` registers in ADT order: the coprocessor's ASC block first.
    pub smc: [Option<Region>; 4],
    pub smc_asc_v6: bool,
    pub reserved: DtbRegionList,
}
#[derive(Clone, Copy, Debug)]
pub struct AdtBootFb {
    pub phys_base: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: FbFormat,
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = input.split_at_checked(n).ok_or(AdtError::Truncated)?;
    *input = b;
    Ok(a)
}
fn word(bytes: &[u8]) -> Option<u32> { Some(u32::from_le_bytes(bytes.try_into().ok()?)) }
fn number(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        0 => Some(0),
        4 => word(bytes).map(u64::from),
        8 => Some(u64::from_le_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}
fn string(bytes: &[u8]) -> Option<&str> { core::str::from_utf8(bytes.split(|&b| b == 0).next()?).ok() }
fn property<'a>(input: &mut &'a [u8]) -> Result<(&'a str, &'a [u8])> {
    let name = string(take(input, 32)?).filter(|s| !s.is_empty()).ok_or(AdtError::InvalidProperty)?;
    let len = (word(take(input, 4)?).ok_or(AdtError::Truncated)? & 0x7fff_ffff) as usize;
    let value = take(input, len)?;
    take(input, len.wrapping_neg() & 3)?;
    Ok((name, value))
}
impl<'a> AdtNode<'a> {
    pub fn properties(&self) -> impl Iterator<Item = (&'a str, &'a [u8])> {
        let mut input = self.props;
        core::iter::from_fn(move || property(&mut input).ok())
    }
    pub fn prop(&self, key: &str) -> Option<&'a [u8]> { self.properties().find(|&(name, _)| name == key).map(|(_, v)| v) }
    fn u32(&self, key: &str) -> Option<u32> { word(self.prop(key)?) }
    fn text(&self, key: &str) -> Option<&'a str> { string(self.prop(key)?) }
    /// Iterate word-sized ADT tunables in firmware order, including repeated offsets.
    fn tunables32(&self, key: &str) -> impl Iterator<Item = AdtTunable32> + 'a {
        self.prop(key).unwrap_or_default().chunks_exact(24).filter_map(AdtTunable32::decode)
    }
    fn child_cells(&self, key: &str) -> Result<u32> { self.prop(key).map_or(Ok(2), |v| word(v).ok_or(AdtError::InvalidProperty)) }
    fn compats(&self) -> impl Iterator<Item = &'a str> {
        self.prop("compatible").unwrap_or(&[]).split(|&b| b == 0).filter_map(|s| core::str::from_utf8(s).ok())
    }
    fn enabled(&self) -> bool { matches!(self.text("status"), None | Some("okay" | "ok")) }
    fn regs(&self) -> Result<impl Iterator<Item = Region> + 'a> {
        let (a, s) = (self.addr_cells, self.size_cells);
        if !(1..=2).contains(&a) || s > 2 { return Err(AdtError::InvalidRange); }
        let bytes = self.prop("reg").ok_or(AdtError::InvalidRange)?;
        let chunks = bytes.chunks_exact(4 * (a + s) as usize);
        if !chunks.remainder().is_empty() { return Err(AdtError::InvalidRange); }
        Ok(chunks.map(move |v| {
            let (base, size) = v.split_at(4 * a as usize);
            Region { base: number(base).unwrap_or(0), size: number(size).unwrap_or(0) }
        }))
    }
}

/// Visits each node with its strict ancestors. A true result stops the walk.
fn traverse<'a>(mut input: &'a [u8], mut visit: impl FnMut(&AdtNode<'a>, &Path<'a>) -> Result<bool>) -> Result<()> {
    let mut path: Path = [None; ADT_MAX_DEPTH];
    let mut remaining = [0; ADT_MAX_DEPTH];
    let mut depth: usize = 0;
    let mut inherited = [(2, 2); ADT_MAX_DEPTH];
    remaining[0] = 1;
    loop {
        if remaining[depth] == 0 {
            if depth == 0 { break; }
            depth -= 1;
            path[depth] = None;
            continue;
        }
        remaining[depth] -= 1;
        let props = word(take(&mut input, 4)?).ok_or(AdtError::Truncated)?;
        let children = word(take(&mut input, 4)?).ok_or(AdtError::Truncated)?;
        let start = input;
        let mut name = None;
        for _ in 0..props {
            let (key, value) = property(&mut input)?;
            if key == "name" { name = string(value); }
        }
        let node = AdtNode {
            name: name.ok_or(AdtError::InvalidProperty)?,
            depth,
            addr_cells: inherited[depth].0,
            size_cells: inherited[depth].1,
            props: &start[..start.len() - input.len()],
        };
        if visit(&node, &path)? { return Ok(()); }
        if children != 0 {
            path[depth] = Some(node);
            depth += 1;
            if depth == ADT_MAX_DEPTH { return Err(AdtError::Depth); }
            inherited[depth] = (node.child_cells("#address-cells")?, node.child_cells("#size-cells")?);
            remaining[depth] = children;
        }
    }
    // iBoot pads `device_tree_len` to a page with zeroes.
    if input.iter().all(|&b| b == 0) {
        Ok(())
    } else {
        Err(AdtError::TrailingData)
    }
}

impl<'a> AdtView<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        traverse(bytes, |_, _| Ok(false))?;
        Ok(Self { bytes })
    }
    /// Strict ancestors occupy indices 0..node.depth. Return true to stop.
    pub fn walk(&self, mut visit: impl FnMut(&AdtNode<'a>, &Path<'a>) -> bool) {
        let _ = traverse(self.bytes, |n, p| Ok(visit(n, p)));
    }
    pub fn find_path(&self, path: &str) -> Option<AdtNode<'a>> {
        let relative = path.strip_prefix('/')?;
        let mut found = None;
        self.walk(|n, ancestors| {
            if (n.depth == 0 && relative.is_empty())
                || (n.depth > 0 && ancestors[1..n.depth].iter().flatten().map(|p| p.name).chain(core::iter::once(n.name)).eq(relative.split('/')))
            {
                found = Some(*n);
            }
            found.is_some()
        });
        found
    }

    /// Translates `reg[index]` of the node at `path` through every ancestor bus `ranges`.
    pub fn translate_node_reg(&self, path: &str, index: usize) -> Option<Region> {
        let relative = path.strip_prefix('/')?;
        let mut found = None;
        self.walk(|n, ancestors| {
            if n.depth > 0
                && ancestors[1..n.depth]
                    .iter()
                    .flatten()
                    .map(|p| p.name)
                    .chain(core::iter::once(n.name))
                    .eq(relative.split('/'))
            {
                found = reg(n, ancestors, index).ok();
                return true;
            }
            false
        });
        found
    }

    /// Collects all translated non-empty `reg` windows for the node at `path` into `out`.
    pub fn node_regs(&self, path: &str, out: &mut [Region]) -> usize {
        let Some(relative) = path.strip_prefix('/') else { return 0 };
        let mut count = 0usize;
        self.walk(|n, ancestors| {
            if n.depth > 0
                && ancestors[1..n.depth]
                    .iter()
                    .flatten()
                    .map(|p| p.name)
                    .chain(core::iter::once(n.name))
                    .eq(relative.split('/'))
            {
                if let Ok(iter) = n.regs() {
                    for r in iter {
                        if r.size != 0 && count < out.len() {
                            if let Ok(tr) = translate(r, ancestors) {
                                out[count] = tr;
                                count += 1;
                            }
                        }
                    }
                }
                return true;
            }
            false
        });
        count
    }

    /// Translates `reg[index]` of an already-visited node given its ancestor stack from [`Self::walk`].
    pub fn translate_reg_with_ancestors(&self, node: &AdtNode<'a>, ancestors: &Path<'a>, index: usize) -> Option<Region> {
        reg(node, ancestors, index).ok()
    }

    /// Firmware's root-level diagnostic RAM window, with room for the stage-1 record.
    pub fn socd_trace_ram(&self) -> Option<Region> {
        let node = self.find_path("/socd-trace-ram")?;
        let reg: &[u8; 16] = node.prop("reg")?.try_into().ok()?;
        let base = number(&reg[..8])?;
        let size = number(&reg[8..])?;
        (node.enabled() && base != 0 && base & 3 == 0 && size >= 0x40).then_some(Region { base, size })
    }

    /// Raw bridge tunables for the enabled /arm-io/atc-phy* with this USB2 PHY base.
    pub fn atc_axi2af_tunable(&self, phy_base: u64) -> Option<&'a [u8]> {
        self.arm_io_tunable("atc-phy", phy_base, "tunable_ATCAXI2AF")
    }

    pub fn atc_axi2af_lioa_tunable(&self, phy_base: u64) -> Option<&'a [u8]> {
        self.arm_io_tunable("atc-phy", phy_base, "tunable_ATCAXI2AF_LIOA_IOA")
    }

    /// All instances' properties belong to the node identified by its primary register base.
    pub fn dart_tunables(&self, dart_base: u64, instance: u8) -> Option<&'a [u8]> {
        self.arm_io_tunable("dart-", dart_base, *hw::DART_TUNABLE_KEYS.get(usize::from(instance))?)
    }

    fn arm_io_tunable(&self, prefix: &str, base: u64, key: &str) -> Option<&'a [u8]> {
        let mut prop = None;
        self.walk(|node, p| {
            if node.depth == 2 && under_arm_io(p) && node.enabled() && node.name.starts_with(prefix)
                && reg(node, p, 0).is_ok_and(|r| r.base == base)
            {
                prop = node.prop(key);
                return true;
            }
            false
        });
        prop
    }
}

// ADT cells are little-endian whole numbers, including two-cell addresses.
fn translate(mut r: Region, path: &Path) -> Result<Region> {
    for bus in path.iter().flatten().rev().filter(|n| n.depth != 0) {
        let ranges = bus.prop("ranges").ok_or(AdtError::InvalidRange)?;
        if ranges.is_empty() { continue; }
        let (a, p, s) = (bus.child_cells("#address-cells")?, bus.addr_cells, bus.child_cells("#size-cells")?);
        if [a, p, s].iter().any(|v| !(1..=2).contains(v)) { return Err(AdtError::InvalidRange); }
        let mut entries = ranges.chunks_exact(4 * (a + p + s) as usize);
        if !entries.remainder().is_empty() { return Err(AdtError::InvalidRange); }
        r.base = entries
            .find_map(|e| {
                let (child, rest) = e.split_at(4 * a as usize);
                let (parent, len) = rest.split_at(4 * p as usize);
                let (child, parent, len) = (number(child)?, number(parent)?, number(len)?);
                child.checked_add(len)?;
                parent.checked_add(len)?;
                let offset = r.base.checked_sub(child)?;
                if offset.checked_add(r.size)? > len { return None; }
                parent.checked_add(offset)
            })
            .ok_or(AdtError::InvalidRange)?;
    }
    r.base.checked_add(r.size).ok_or(AdtError::InvalidRange)?;
    Ok(r)
}
fn reg(n: &AdtNode, path: &Path, i: usize) -> Result<Region> {
    translate(n.regs()?.nth(i).filter(|r| r.size != 0).ok_or(AdtError::InvalidRange)?, path)
}
/// An enabled `/cpus` child that describes a CPU.
fn is_cpu(n: &AdtNode, p: &Path) -> bool {
    n.depth == 2
        && p[1].is_some_and(|p| p.name == "cpus" && p.enabled())
        && n.enabled()
        && (n.text("device_type") == Some("cpu")
            || n.name.strip_prefix("cpu").is_some_and(|s| !s.is_empty() && (s.starts_with('@') || s.bytes().all(|b| b.is_ascii_digit()))))
}
fn tunable32_entry(v: &[u8]) -> Option<(u32, u32, u32)> {
    let (head, mask, value) = (word(&v[..4])?, word(&v[4..8])?, word(&v[8..12])?);
    (head >> 24 == 32 && head & 3 == 0).then_some((head & 0x00ff_ffff, mask, value))
}
/// Aligned 32-bit (offset, mask, value) entries. A truncated property is discarded in full.
pub fn tunable32_entries(prop: &[u8]) -> impl Iterator<Item = (u32, u32, u32)> + '_ {
    let slice = if prop.len() % 12 == 0 { prop } else { &[] };
    slice.chunks_exact(12).filter_map(tunable32_entry)
}
/// Decode aligned u32 register updates from whole 24-byte (offset, size, mask, value) entries.
pub fn tunable64_u32_entries(prop: &[u8]) -> impl Iterator<Item = (u32, u32, u32)> + '_ {
    let slice = if prop.len() % 24 == 0 { prop } else { &[] };
    slice.chunks_exact(24).filter_map(AdtTunable32::decode).map(|t| (t.offset, t.mask, t.value))
}
/// Single-register tunables bind only the first entry.
fn tunable32(n: &AdtNode, prop: &str) -> Option<(u32, u32, u32)> {
    let v = n.prop(prop).filter(|v| v.len() % 12 == 0)?;
    tunable32_entry(v.get(..12)?)
}
/// `1 << sid` plus every hardware SID a `dart,t8110` `remap` entry (`[from, to, _, _]`) sends
/// to `sid`: the DART has no remap register, so each such source SID is programmed itself.
fn dart_remap_mask(dart: &AdtNode, sid: u32) -> u32 {
    let mut mask = if sid < 32 { 1u32 << sid } else { 0 };
    if let Some(remap) = dart.prop("remap") {
        for entry in remap.chunks_exact(4) {
            let (from, to) = (u32::from(entry[0]), u32::from(entry[1]));
            if to == sid && from < 32 {
                mask |= 1u32 << from;
            }
        }
    }
    mask
}
/// A direct child of an enabled `/arm-io`.
fn under_arm_io(p: &Path) -> bool { p[1].is_some_and(|b| b.name == "arm-io" && b.enabled()) }

impl AdtView<'_> {
    /// Full physical DRAM advertised by firmware, including the firmware carveouts.
    pub fn dram_region(&self) -> Option<Region> {
        let chosen = self.find_path("/chosen")?;
        let base = u64::from_le_bytes(chosen.prop("dram-base")?.try_into().ok()?);
        let size = u64::from_le_bytes(chosen.prop("dram-size")?.try_into().ok()?);
        base.checked_add(size)?;
        (base != 0 && size != 0).then_some(Region { base, size })
    }

    /// OS DRAM from the firmware carveout map, or full DRAM if no unique container is identifiable.
    pub fn os_dram_region(&self) -> Option<Region> {
        let full = self.dram_region()?;
        let full_end = full.base + full.size;
        let mut candidate = None;
        let mut count = 0usize;
        if let Some(map) = self.find_path("/chosen/carveout-memory-map") {
            for (key, v) in map.properties() {
                if !key.starts_with("region-id-") || v.len() != 16 { continue; }
                let base = number(&v[..8])?;
                let size = number(&v[8..])?;
                let Some(end) = base.checked_add(size) else { continue };
                if base >= full.base && end <= full_end && size > full.size / 2 {
                    count += 1;
                    candidate = Some(Region { base, size });
                }
            }
        }
        if count == 1 { candidate } else { Some(full) }
    }

    pub fn summarize(&self) -> Result<AdtHardwareSummary> {
        let mut hw = self.hardware()?;
        hw.reserved = self.reservations(&[], None)?;
        Ok(hw)
    }

    fn chip_id(&self) -> Result<u32> {
        self.find_path("/chosen")
            .and_then(|n| n.u32("chip-id"))
            .or_else(|| self.find_path("/arm-io")?.compats().find_map(|s| u32::from_str_radix(s.strip_prefix("arm-io,t")?, 16).ok()))
            .filter(|&v| v != 0)
            .ok_or(AdtError::MissingChip)
    }

    fn hardware(&self) -> Result<AdtHardwareSummary> {
        let chosen = self.find_path("/chosen");
        let io = self.find_path("/arm-io");
        let chip_id = self.chip_id()?;
        let mut hw = AdtHardwareSummary {
            chip_id,
            board_id: chosen.and_then(|n| n.u32("board-id")).unwrap_or(0),
            die_count: io.and_then(|n| n.u32("die-count")).unwrap_or(1),
            ..Default::default()
        };
        let alias = self.find_path("/aliases").and_then(|n| n.text("usb-drd")).and_then(|s| s.strip_prefix("/arm-io/"));
        let mut ports: [Option<(AdtNode, UsbRegs, bool, bool)>; MAX_USB_PORTS] = [None; MAX_USB_PORTS];
        let mut candidates = 0usize;
        let mut marked = 0usize;
        let mut open = 0usize;
        traverse(self.bytes, |n, p| {
            if n.depth != 2 || !under_arm_io(p) || !n.enabled() { return Ok(false); }
            match n.name {
                "aic" => {
                    let gen = n
                        .compats()
                        .find_map(AicGen::from_compatible)
                        .or_else(|| {
                            crate::apple_silicon::APPLE_SOC_TABLE
                                .iter()
                                .find(|s| s.compatible.strip_prefix("apple,t").and_then(|v| u32::from_str_radix(v, 16).ok()) == Some(chip_id))
                                .map(|s| s.aic)
                        })
                        .ok_or(AdtError::InvalidProperty)?;
                    hw.die_count = n.u32("die-count").or(n.u32("apple,die-count")).unwrap_or(hw.die_count);
                    let registers = reg(n, p, 0)?;
                    let mut event = n.regs()?.nth(1).map(|r| translate(r, p)).transpose()?;
                    if event.is_none() {
                        if let Some(v) = n.prop("aic-iack-offset") {
                            if !matches!(v.len(), 4 | 8) { return Err(AdtError::InvalidProperty); }
                            let off = number(v).ok_or(AdtError::InvalidProperty)?;
                            if off & 3 != 0 || off.checked_add(4).is_none_or(|end| end > registers.size) {
                                return Err(AdtError::InvalidRange);
                            }
                            let base = registers.base.checked_add(off).filter(|b| b & 3 == 0).ok_or(AdtError::InvalidRange)?;
                            event = Some(Region { base, size: 4 });
                        }
                    }
                    hw.aic = Some(AicNode { gen, registers, event, die_count: hw.die_count });
                }
                "wdt" | "wdt0" => {
                    hw.wdt[0] = Some(reg(n, p, 0)?);
                    if n.u32("wdt-version").unwrap_or(0) >= 2 {
                        let ap = |i| reg(n, p, i).ok().filter(|r| r.base != 0 && r.base & 3 == 0 && r.size >= 4);
                        hw.wdt_ap_deadline = ap(2);
                        hw.wdt_ap_config = ap(3);
                    } else {
                        hw.wdt_ap_deadline = None;
                        hw.wdt_ap_config = None;
                    }
                }
                name if name.starts_with("wdt") => hw.wdt[1] = Some(reg(n, p, 0)?),
                "uart0" | "uart" => hw.s5l_uart = Some(reg(n, p, 0)?),
                "dockchannel-uart" | "dockchannel-uart0" => hw.dockchannel_uart = Some(reg(n, p, 0)?),
                "pmgr" => {
                    for (slot, r) in hw.pmgr.iter_mut().zip(n.regs()?) {
                        *slot = Some(translate(r, p)?);
                    }
                }
                "smc" => {
                    hw.smc_asc_v6 = n.compats().any(|c| c == "iop,ascwrap-v6");
                    for (slot, r) in hw.smc.iter_mut().zip(n.regs()?.filter(|r| r.size != 0)) {
                        *slot = Some(translate(r, p)?);
                    }
                }
                name if name.strip_prefix("usb-drd").is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())) => {
                    candidates += 1;
                    let dfu = alias == Some(name)
                        || ["dfu-port", "AAPL,dfu-port"]
                            .iter()
                            .any(|key| n.prop(key).is_some_and(|v| v.is_empty() || word(v).is_some_and(|v| v != 0)));
                    if dfu { marked += 1; }
                    // On M4 only the DFU port lacks `usb-restore-disable`.
                    let restore_disabled = n.prop("usb-restore-disable").is_some();
                    if !restore_disabled { open += 1; }
                    let regs = UsbRegs { dwc3: reg(n, p, 0)?, drd_cfg: reg(n, p, 1).ok(), pipehandler: reg(n, p, 3).ok() };
                    if let Some(slot) = ports.get_mut(candidates - 1) { *slot = Some((*n, regs, dfu, restore_disabled)); }
                }
                _ => {}
            }
            Ok(false)
        })?;
        // A unique marked port, else the unique port without `usb-restore-disable`, else the sole one.
        let dfu = match (marked, open, candidates) {
            (1, _, _) => ports.iter().flatten().find(|p| p.2).map(|p| (p.0, p.1, true)),
            (0, 1, _) => ports.iter().flatten().find(|p| !p.3).map(|p| (p.0, p.1, true)),
            (0, _, 1) => ports[0].map(|p| (p.0, p.1, false)),
            _ => None,
        };
        if let Some((n, regs, is_dfu)) = dfu {
            hw.usb_dfu = Some(self.usb_port(n, regs, is_dfu)?);
            // A host port that cannot be tied to its own DART stream is left alone.
            let dwc3 = regs.dwc3;
            let hosts = ports.iter().flatten().filter(|p| p.1.dwc3 != dwc3).filter_map(|&(n, r, _, _)| self.usb_port(n, r, false).ok()).filter(|u| u.dart.is_some());
            for (slot, port) in hw.usb_hosts.iter_mut().zip(hosts) {
                *slot = Some(port);
            }
        }
        Ok(hw)
    }

    fn usb_port(&self, n: AdtNode, regs: UsbRegs, is_dfu: bool) -> Result<AdtUsbPort> {
        let suffix = n.name.strip_prefix("usb-drd").unwrap_or("");
        let port_number = n.u32("port-number");
        let mut usb = AdtUsbPort {
            spmi: None,
            hpm_sid: None,
            dwc3: regs.dwc3,
            drd_cfg: regs.drd_cfg,
            dart: None,
            dart_blk: None,
            dart_sid: 0,
            dart_vm_base: 0,
            dart_sid_mask: 0,
            atc_phy: None,
            usb2_phy: None,
            atc_common: None,
            axi2af: None,
            atc_common_tunable: None,
            pipehandler: regs.pipehandler,
            pmgr_dev_id: hw::pmgr_dev_id(&n),
            dart_pmgr_id: None,
            phy_pmgr_id: None,
            usb2_dev_tunable: None,
            pipehandler_tunable: tunable32(&n, "tunable_PIPE_HANDLER_DEFAULT"),
            is_dfu,
            device_disabled: n.prop("usb-device-disable").is_some(),
        };
        let iommu = n
            .prop("iommus")
            .map(|v| {
                let pair: &[u8; 8] = v.try_into().map_err(|_| AdtError::InvalidProperty)?;
                Ok((word(&pair[..4]).ok_or(AdtError::InvalidProperty)?, word(&pair[4..]).ok_or(AdtError::InvalidProperty)?))
            })
            .transpose()?;
        let mapper = n.u32("iommu-parent");
        // A DART node's second `reg` is its DARTBLK instance when DART-sized (the GAPF blocks
        // after it are 16 KiB).
        let mut bind = |dart: &AdtNode, path: &Path, sid| {
            let (first, blk) = (reg(dart, path, 0)?, reg(dart, path, 1).ok().filter(|r| r.size >= 0x8000));
            if sid > u32::from(u8::MAX) || usb.dart.is_some_and(|r| r != first || usb.dart_sid != sid) { return Err(AdtError::InvalidRange); }
            usb.dart = Some(first);
            usb.dart_blk = blk;
            usb.dart_sid = sid;
            usb.dart_vm_base = dart.prop("vm-base").and_then(number).unwrap_or(0);
            usb.dart_sid_mask = dart_remap_mask(dart, sid);
            usb.dart_pmgr_id = hw::pmgr_dev_id(dart);
            Ok(())
        };
        traverse(self.bytes, |node, p| {
            if !p[1].is_some_and(|b| b.name == "arm-io") || !node.enabled() { return Ok(false); }
            let handle = node.u32("AAPL,phandle").or(node.u32("phandle"));
            if node.depth == 2 {
                let sid = iommu.filter(|&(h, _)| Some(h) == handle).map(|(_, s)| s).or_else(|| {
                    (iommu.is_none() && mapper.is_none() && node.name.strip_prefix("dart-usb") == Some(suffix))
                        .then(|| n.u32("dart-sid").or(node.u32("stream-id")))
                        .flatten()
                });
                if let Some(sid) = sid { bind(node, p, sid)?; }
                if node.name.strip_prefix("atc-phy") == Some(suffix) {
                    let phy = reg(node, p, 0)?;
                    usb.atc_phy = Some(phy);
                    usb.usb2_phy = Some(phy);
                    usb.atc_common = reg(node, p, 1).ok();
                    usb.axi2af = reg(node, p, 3).ok();
                    usb.atc_common_tunable = tunable32(node, "tunable_ATC_COMMON_CFG");
                    usb.phy_pmgr_id = hw::pmgr_dev_id(node);
                    usb.usb2_dev_tunable = tunable32(node, "tunable_USB2PHY_DEV");
                }
            } else if node.depth == 3 {
                let parent = p[2].ok_or(AdtError::InvalidRange)?;
                let mut buses = *p;
                buses[2] = None;
                if port_number.is_some() && node.u32("port-number") == port_number
                    && node.name.starts_with("hpm") && node.compats().any(|c| c.contains("sn201202x"))
                    && parent.enabled() && parent.compats().any(|c| c == "aapl,spmi")
                {
                    // The first cell of the peripheral descriptor is its SID, even on a zero-address-cell bus.
                    let sid = node.prop("reg").and_then(|v| v.get(..4)).and_then(word).filter(|&s| s <= 15);
                    if let (Some(sid), Ok(controller)) = (sid, reg(&parent, &buses, 0)) {
                        usb.spmi = Some(controller);
                        usb.hpm_sid = Some(sid as u8);
                    }
                }
                if iommu.is_some() { return Ok(false); }
                let linked = mapper.is_some() && mapper == handle;
                let named = mapper.is_none()
                    && parent.name.strip_prefix("dart-usb") == Some(suffix)
                    && ["mapper-usb", "mapper-usb-drd"].iter().any(|key| node.name.strip_prefix(key) == Some(suffix));
                if (linked || named) && parent.name.starts_with("dart-") && parent.enabled() {
                    bind(&parent, &buses, node.u32("reg").ok_or(AdtError::InvalidRange)?)?;
                }
            }
            Ok(false)
        })?;
        Ok(usb)
    }

    fn each_reservation(
        &self, extra: &[Region], fb: Option<Region>, ram: Option<Region>, full_dram: Option<Region>,
        mut visit: impl FnMut(Region),
    ) -> Result<()> {
        let dram_window = full_dram.or(ram);
        let in_dram = |r: Region| {
            dram_window.is_none_or(|d| r.size != 0 && r.base < d.base + d.size && r.base + r.size > d.base)
        };
        let mut add = |r: Region| {
            r.base.checked_add(r.size).ok_or(AdtError::InvalidRange)?;
            if r.size != 0 { visit(r); }
            Ok(())
        };
        for r in extra.iter().copied().chain(fb) {
            add(r)?;
        }
        traverse(self.bytes, |n, p| {
            let chosen = p[1].is_some_and(|b| b.name == "chosen");
            let carveouts = chosen && n.depth == 2 && n.name == "carveout-memory-map";
            let exclaves = chosen && ((n.depth == 2 && n.name == "exclave-memory-map")
                || (n.depth == 3 && p[2].is_some_and(|b| b.name == "exclave-memory-map")));
            if carveouts || exclaves {
                for (key, v) in n.properties() {
                    if carveouts && (!key.starts_with("region-id-") || v.len() != 16) { continue; }
                    if matches!(key, "name" | "AAPL,phandle" | "phandle" | "compatible" | "device_type" | "#address-cells" | "#size-cells")
                        || v.is_empty() || v.len() % 16 != 0 { continue; }
                    for pair in v.chunks_exact(16) {
                        let base = number(&pair[..8]).ok_or(AdtError::InvalidRange)?;
                        let size = number(&pair[8..]).ok_or(AdtError::InvalidRange)?;
                        let Some(end) = base.checked_add(size) else { continue };
                        let region = Region { base, size };
                        if size == 0 || size == u64::MAX || base >= 1 << 63 || !in_dram(region) { continue; }
                        // The OS RAM container appears alongside actual firmware reservations.
                        if carveouts && (ram.is_some_and(|os| base <= os.base && end >= os.base + os.size)
                            || full_dram.is_some_and(|d| size > d.size / 2)) { continue; }
                        add(region)?;
                    }
                }
            } else if n.depth == 1 && n.name == "socd-trace-ram" {
                for r in n.regs()? {
                    let r = translate(r, p)?;
                    if in_dram(r) { add(r)?; }
                }
            } else if n.depth == 2 && chosen && n.name == "memory-map" {
                // Physical `<base, size>` pairs. Scalars (`slide`, `kernel-only`), empty markers,
                // entry points and the `*-virt` kernel addresses are not reservations.
                for (key, v) in n.properties() {
                    if matches!(key, "name" | "AAPL,phandle" | "phandle" | "compatible" | "device_type" | "#address-cells" | "#size-cells")
                        || v.is_empty() || v.len() % 16 != 0 || key.ends_with("-virt") || key.ends_with("-entry") {
                        continue;
                    }
                    for e in v.chunks_exact(16) {
                        let base = number(&e[..8]).ok_or(AdtError::InvalidRange)?;
                        if base < 1 << 63 {
                            add(Region { base, size: number(&e[8..]).ok_or(AdtError::InvalidRange)? })?;
                        }
                    }
                }
            } else if (n.depth == 1 && matches!(n.name, "vram" | "mte" | "mte-tag-store"))
                || (n.depth == 2 && p[1].is_some_and(|b| b.name == "reserved-memory"))
            {
                for r in n.regs()? {
                    add(translate(r, p)?)?;
                }
            }
            Ok(false)
        })
    }

    fn reservations(&self, extra: &[Region], fb: Option<Region>) -> Result<DtbRegionList> {
        self.reservations_for_ram(extra, fb, self.dram_region())
    }

    // Sort by base in fixed-size batches. Unlike merging in firmware order, this
    // produces the exact union whenever it fits, even if a late entry bridges
    // dozens of early ones. A larger final union reserves the smallest gaps too.
    pub(crate) fn reservations_for_ram(&self, extra: &[Region], fb: Option<Region>, ram: Option<Region>) -> Result<DtbRegionList> {
        if ram.is_some_and(|r| r.base.checked_add(r.size).is_none()) { return Err(AdtError::InvalidRange); }
        let full_dram = self.dram_region();
        let mut spans = [Region::default(); DTB_MAX_REGIONS + 1];
        let mut len = 0;
        let mut after = None;
        loop {
            let mut batch = [Region::default(); DTB_MAX_REGIONS];
            let mut count = 0;
            let mut more = false;
            self.each_reservation(extra, fb, ram, full_dram, |r| {
                if after.is_some_and(|base| r.base <= base) { return; }
                let pos = batch[..count].partition_point(|b| b.base < r.base);
                if pos < count && batch[pos].base == r.base {
                    batch[pos].size = batch[pos].size.max(r.size);
                    return;
                }
                if count == batch.len() {
                    more = true;
                } else {
                    count += 1;
                }
                if pos < count {
                    batch.copy_within(pos..count - 1, pos + 1);
                    batch[pos] = r;
                }
            })?;
            for &r in &batch[..count] {
                if len > 0 {
                    let last = &mut spans[len - 1];
                    if r.base <= last.base + last.size {
                        last.size = last.size.max(r.base + r.size - last.base);
                        continue;
                    }
                }
                spans[len] = r;
                len += 1;
                if len > DTB_MAX_REGIONS {
                    let i = (0..len - 1).min_by_key(|&i| spans[i + 1].base - spans[i].base - spans[i].size).unwrap_or(0);
                    spans[i].size = spans[i + 1].base + spans[i + 1].size - spans[i].base;
                    spans.copy_within(i + 2..len, i + 1);
                    len -= 1;
                }
            }
            if !more { break; }
            after = Some(batch[count - 1].base);
        }
        let mut result = DtbRegionList::default();
        for &r in &spans[..len] {
            result.push(r);
        }
        Ok(result)
    }

    /// Raw boot hardware entropy supplied by iBoot in `/chosen/random-seed`, if present.
    pub fn chosen_random_seed(&self) -> Option<&[u8]> {
        self.find_path("/chosen")?.prop("random-seed")
    }
}

/// Validates an iBoot `/chosen/random-seed` buffer before crediting cryptographic entropy.
/// Rejects short buffers, constant byte patterns (including all-zero and all-0xFF), and
/// repeated 32-byte halves.
pub fn chosen_random_seed_healthy(seed: &[u8]) -> bool {
    if seed.len() < 32 { return false; }
    if seed.iter().all(|&b| b == seed[0]) { return false; }
    if seed.len() >= 64 && seed[..32] == seed[32..64] { return false; }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainloadPlacement {
    pub kernel_pa: u64,
    pub fdt_pa: u64,
}

/// First-fit in both possible address orders, skipping whole obstacles. If a
/// solution exists in an order, moving its first object earlier still fits.
pub fn choose_chainload_placement(
    dram: Region,
    kernel_size: u64,
    fdt_size: u64,
    stage1: Region,
    adt: Region,
    framebuffer: Option<Region>,
    reserved: &[Region],
) -> Result<ChainloadPlacement> {
    let end = dram.base.checked_add(dram.size).ok_or(AdtError::InvalidRange)?;
    if !(1..=16 << 20).contains(&kernel_size) || !(1..=MAX_FDT_SIZE as u64).contains(&fdt_size) { return Err(AdtError::InvalidRange); }
    let live = [Some(stage1), Some(adt), framebuffer];
    let obstacles = live.iter().flatten().chain(reserved).filter(|r| r.size != 0);
    for r in obstacles.clone() {
        r.base.checked_add(r.size).ok_or(AdtError::InvalidRange)?;
    }
    let fit = |mut start: u64, size, align| -> Option<u64> {
        loop {
            let base = start.checked_next_multiple_of(align)?;
            let limit = base.checked_add(size)?;
            if limit > end { return None; }
            match obstacles.clone().filter(|r| r.base < limit && r.base + r.size > base).map(|r| r.base + r.size).max() {
                Some(next) => start = next,
                None => return Some(base),
            }
        }
    };
    if let Some(kernel) = fit(dram.base, kernel_size, 2 << 20) {
        if let Some(fdt) = fit(kernel + kernel_size, fdt_size, 1 << 14) { return Ok(ChainloadPlacement { kernel_pa: kernel, fdt_pa: fdt }); }
    }
    let fdt = fit(dram.base, fdt_size, 1 << 14).ok_or(AdtError::NoPlacement)?;
    Ok(ChainloadPlacement { kernel_pa: fit(fdt + fdt_size, kernel_size, 2 << 20).ok_or(AdtError::NoPlacement)?, fdt_pa: fdt })
}
