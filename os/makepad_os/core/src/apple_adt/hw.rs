//! The hardware the kernel brings up past the console, read from the ADT:
//!
//! - USB-C host ports: the summary's [`AdtHardwareSummary::usb_hosts`] (every `usb-drd*` port
//!   but the DFU console's, each with its DART stream);
//! - the PCIe root complex (`/arm-io/apcie`): ECAM, core and per-port blocks, each port's DART
//!   (`dart-apcieN`) and factory MAC (`local-mac-address` / `mac-address` of a function behind
//!   `pci-bridgeN`), the outbound `ranges`, the MSI vector range and the PMGR power state;
//! - ANS2 NVMe (`/arm-io/ans`) and its DMA allowlist (`/arm-io/sart-ans`);
//! - each CPU's implementation-register block (`cpu-impl-reg`, RVBAR at offset 0);
//! - PMGR power-state registers by device id ([`AdtView::resolve_pmgr_ps_reg`]), and the
//!   physical domains a device depends on, parents first ([`AdtView::resolve_pmgr_chain`]).
//!
//! Register layouts: `apcie` reg 0 ECAM, 1 the core block, 6 + N port N; `ans` reg 0 the ASC
//! coprocessor, reg 3 the NVMe controller. ADT
//! numbers are little-endian; two-cell values are little-endian `u64`s, low cell first.
//! Cost: one or two walks of the tree per call, no allocation.
#![forbid(unsafe_code)]

use super::*;

pub const MAX_USB_PORTS: usize = 8;
pub const MAX_PCIE_PORTS: usize = 8;
pub const MAX_PCIE_RANGES: usize = 8;
pub const APCIE_REG_ECAM: usize = 0;
pub const APCIE_REG_RC: usize = 1;
pub const APCIE_REG_PORT0: usize = 6;
pub const ANS_REG_ASC: usize = 0;
pub const ANS_REG_NVME: usize = 3;
/// PMGR device records are 48 bytes; `ps-regs`/`ps-groups` bank entries 12.
const PMGR_DEVICE_LEN: usize = 48;
const PMGR_BANK_LEN: usize = 12;
/// Record flag of a virtual domain: a clock-gate name with no power-state register.
const PMGR_VIRTUAL: u8 = 0x10;
/// Bounds of [`AdtView::resolve_pmgr_chain`]: dependency depth and distinct domains visited.
pub const PMGR_CHAIN_DEPTH: usize = 8;
const PMGR_CHAIN_VISITS: usize = 16;

/// `/arm-io/pmgr` with its device records, in the short (8-bit id at byte 3, parents at 4 and
/// 5) or long (16-bit id at byte 26, parents at 4..6 and 6..8) layout.
struct Pmgr<'a> {
    node: AdtNode<'a>,
    path: Path<'a>,
    devices: &'a [u8],
    short: bool,
}

impl<'a> Pmgr<'a> {
    /// The one record with this id; None when absent or ambiguous.
    fn record(&self, id: u32) -> Option<&'a [u8]> {
        let key = |d: &[u8]| if self.short { u32::from(d[3]) } else { u32::from(u16::from_le_bytes([d[26], d[27]])) };
        let mut matched = self.devices.chunks_exact(PMGR_DEVICE_LEN).filter(|d| key(d) == id);
        let d = matched.next()?;
        matched.next().is_none().then_some(d)
    }

    fn parents(&self, d: &[u8]) -> [u32; 2] {
        if self.short {
            [u32::from(d[4]), u32::from(d[5])]
        } else {
            [u32::from(u16::from_le_bytes([d[4], d[5]])), u32::from(u16::from_le_bytes([d[6], d[7]]))]
        }
    }

    /// The power-state register of a non-virtual record: its bank in `ps-regs` (or
    /// `ps-groups`) and the offset inside it, None outside the bank.
    fn ps_reg(&self, d: &[u8]) -> Option<u64> {
        if d[0] & PMGR_VIRTUAL != 0 {
            return None;
        }
        let n = &self.node;
        let (banks, group, offset) = match n.prop("ps-regs").filter(|b| !b.is_empty()) {
            Some(b) => (b, d[11], u64::from(d[10]) * 8),
            None => (n.prop("ps-groups")?, d[19], u64::from(u32::from_le_bytes([d[16], d[17], d[18], 0]))),
        };
        let entry = banks.chunks_exact(PMGR_BANK_LEN).nth(usize::from(group))?;
        let bank = reg(n, &self.path, word(&entry[..4])? as usize).ok()?;
        let offset = u64::from(word(&entry[4..8])?).checked_add(offset)?;
        (offset.checked_add(4)? <= bank.size).then(|| bank.base + offset)
    }
}

/// One raw outbound window: `phys.hi` (space code in bits 25:24, prefetchable bit 30), the PCI
/// bus address, the CPU physical address (translated through `/arm-io`) and the size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcieRangeSpec {
    pub pci_hi: u32,
    pub pci_addr: u64,
    pub cpu_addr: u64,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtPciePort {
    pub index: u8,
    pub regs: Region,
    pub dart: Option<Region>,
    pub mac_addr: Option<[u8; 6]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtPcie {
    pub ecam: Region,
    pub rc: Region,
    pub ports: [Option<AdtPciePort>; MAX_PCIE_PORTS],
    pub ranges: [Option<PcieRangeSpec>; MAX_PCIE_RANGES],
    /// The first AIC interrupt of the MSI vectors, and how many (0: none described).
    pub msi_aic_base: u32,
    pub msi_count: u16,
    pub pmgr_ps_reg: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtAnsNvme {
    pub nvme: Region,
    pub asc: Region,
    pub sart: Option<Region>,
    /// SARTv3 uses separate size registers. Prefer the controller's explicit version.
    pub sart_v3: bool,
    pub pmgr_ps_reg: Option<u64>,
}

/// What waking one CPU needs from the ADT: its `MPIDR` affinity and its implementation
/// registers (RVBAR at offset 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtCpuWake {
    pub mpidr: u64,
    pub impl_reg: Option<Region>,
}

/// `cpu-impl-reg`: one physical `<u64 base, u64 size>` pair.
pub(super) fn cpu_impl_reg(n: &AdtNode) -> Option<Region> {
    let v = n.prop("cpu-impl-reg").filter(|v| v.len() == 16)?;
    let r = Region { base: number(&v[..8])?, size: number(&v[8..])? };
    (r.size != 0 && r.base % 8 == 0 && r.base.checked_add(r.size).is_some()).then_some(r)
}

fn mac_prop(n: &AdtNode) -> Option<[u8; 6]> {
    let a: [u8; 6] = ["local-mac-address", "mac-address"].iter().find_map(|k| n.prop(k)?.try_into().ok())?;
    (a != [0; 6] && a != [0xFF; 6] && a[0] & 1 == 0).then_some(a)
}

pub(super) fn pmgr_dev_id(n: &AdtNode) -> Option<u32> {
    n.u32("pmgr-dev-id").or_else(|| word(n.prop("clock-gates")?.get(..4)?))
}

impl AdtView<'_> {
    /// The first enabled `/arm-io` child the predicate takes, with its ancestors.
    fn io_child(&self, mut pick: impl FnMut(&str) -> bool) -> Result<Option<(AdtNode<'_>, Path<'_>)>> {
        let mut found = None;
        traverse(self.bytes, |n, p| {
            if n.depth == 2 && under_arm_io(p) && n.enabled() && pick(n.name) {
                found = Some((*n, *p));
                return Ok(true);
            }
            Ok(false)
        })?;
        Ok(found)
    }

    fn pmgr(&self) -> Option<Pmgr<'_>> {
        let (node, path) = self.io_child(|name| name == "pmgr").ok()??;
        let devices = node.prop("devices")?;
        if devices.len() < 2 * PMGR_DEVICE_LEN || devices.len() % PMGR_DEVICE_LEN != 0 {
            return None;
        }
        Some(Pmgr { node, path, devices, short: devices[3] != devices[PMGR_DEVICE_LEN + 3] })
    }

    /// The physical address of the PMGR power-state register of device `dev_id`, as stage-1
    /// resolves it: the `/arm-io/pmgr` `devices` record (8-bit ids in the short layout, 16-bit
    /// at byte 26 in the long one), then its bank in `ps-regs` (or `ps-groups`) and the offset
    /// inside it. None for an unknown, ambiguous or virtual device, or a register outside its bank.
    pub fn resolve_pmgr_ps_reg(&self, dev_id: u32) -> Option<u64> {
        let pmgr = self.pmgr().filter(|_| (1..=0xffff).contains(&dev_id))?;
        pmgr.ps_reg(pmgr.record(dev_id)?)
    }

    /// The power-state registers device `dev_id` needs on, in dependency order: a post-order walk
    /// of the record's parents (up to [`PMGR_CHAIN_DEPTH`] deep, each domain once) where every
    /// non-virtual domain follows all of its own parents. A virtual domain (`ATC0-USB-V` on
    /// M4) contributes only its parents. Returns how many of `out` it filled; unknown ids and
    /// unresolvable banks are skipped. Pure; at most 16 records visited, one tree walk.
    pub fn resolve_pmgr_chain(&self, dev_id: u32, out: &mut [u64; PMGR_CHAIN_DEPTH]) -> usize {
        let Some(pmgr) = self.pmgr().filter(|_| (1..=0xffff).contains(&dev_id)) else { return 0 };
        let mut visited = [0u32; PMGR_CHAIN_VISITS];
        let mut seen = 1;
        visited[0] = dev_id;
        // (record id, parents already pushed)
        let mut stack = [(0u32, 0usize); PMGR_CHAIN_DEPTH];
        stack[0] = (dev_id, 0);
        let (mut depth, mut len) = (1, 0);
        while depth > 0 {
            let (id, next) = stack[depth - 1];
            let Some(d) = pmgr.record(id) else {
                depth -= 1;
                continue;
            };
            if next < 2 {
                stack[depth - 1].1 += 1;
                let parent = pmgr.parents(d)[next];
                if parent != 0 && depth < PMGR_CHAIN_DEPTH && seen < PMGR_CHAIN_VISITS && !visited[..seen].contains(&parent) {
                    visited[seen] = parent;
                    seen += 1;
                    stack[depth] = (parent, 0);
                    depth += 1;
                }
                continue;
            }
            depth -= 1;
            if let Some(pa) = pmgr.ps_reg(d).filter(|pa| !out[..len].contains(pa)) {
                if len < out.len() {
                    out[len] = pa;
                    len += 1;
                }
            }
        }
        len
    }

    /// The PCIe root complex, or None when the ADT has none. Ports past the `reg` entries (or
    /// `#ports`) are left out; a port without its `dart-apcieN` has `dart: None`.
    pub fn pcie(&self) -> Result<Option<AdtPcie>> {
        let Some((n, p)) = self.io_child(|name| name.strip_prefix("apcie").is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())))? else {
            return Ok(None);
        };
        let blocks = n.regs()?.count().saturating_sub(APCIE_REG_PORT0);
        let count = n.u32("#ports").map_or(blocks, |v| (v as usize).min(blocks)).min(MAX_PCIE_PORTS);
        let mut ports = [None; MAX_PCIE_PORTS];
        for (i, slot) in ports.iter_mut().enumerate().take(count) {
            *slot = reg(&n, &p, APCIE_REG_PORT0 + i).ok().map(|regs| AdtPciePort { index: i as u8, regs, dart: None, mac_addr: None });
        }
        let host = n.name;
        traverse(self.bytes, |m, q| {
            if !under_arm_io(q) || !m.enabled() {
                return Ok(false);
            }
            if m.depth == 2 {
                if let Some(Some(port)) = m.name.strip_prefix("dart-apcie").and_then(|s| s.parse::<usize>().ok()).and_then(|i| ports.get_mut(i)) {
                    port.dart = Some(reg(m, q, 0)?);
                }
            } else if m.depth == 4 && q[2].is_some_and(|h| h.name == host) {
                let bridge = q[3].and_then(|b| b.name.strip_prefix("pci-bridge")?.parse::<usize>().ok());
                if let (Some(Some(port)), Some(mac)) = (bridge.and_then(|i| ports.get_mut(i)), mac_prop(m)) {
                    port.mac_addr = port.mac_addr.or(Some(mac));
                }
            }
            Ok(false)
        })?;
        Ok(Some(AdtPcie {
            ecam: reg(&n, &p, APCIE_REG_ECAM)?,
            rc: reg(&n, &p, APCIE_REG_RC)?,
            ports,
            ranges: pcie_ranges(&n, &p)?,
            msi_aic_base: n.u32("msi-vector-offset").unwrap_or(0),
            msi_count: n.u32("#msi-vectors").map_or(0, |v| v.min(32) as u16),
            pmgr_ps_reg: pmgr_dev_id(&n).and_then(|id| self.resolve_pmgr_ps_reg(id)),
        }))
    }

    /// ANS2 NVMe and its SART, or None when the ADT has no `ans`.
    pub fn ans_nvme(&self) -> Result<Option<AdtAnsNvme>> {
        let Some((n, p)) = self.io_child(|name| name == "ans")? else { return Ok(None) };
        let sart = self.io_child(|name| name == "sart-ans")?;
        let coastguard = sart.is_some_and(|(s, _)| s.compats().any(|c| c.contains("coastguard")));
        let sart_v3 = match sart.and_then(|(s, _)| s.u32("sart-version")) {
            Some(v) => v >= 3,
            None => !coastguard && self.chip_id()? != 0x8103,
        };
        Ok(Some(AdtAnsNvme {
            nvme: reg(&n, &p, ANS_REG_NVME)?,
            asc: reg(&n, &p, ANS_REG_ASC)?,
            sart: sart.map(|(s, q)| reg(&s, &q, 0)).transpose()?,
            sart_v3,
            pmgr_ps_reg: pmgr_dev_id(&n).and_then(|id| self.resolve_pmgr_ps_reg(id)),
        }))
    }

    /// Visits every enabled CPU in ADT order.
    pub fn cpu_wakes(&self, mut visit: impl FnMut(AdtCpuWake)) -> Result<()> {
        traverse(self.bytes, |n, p| {
            if is_cpu(n, p) {
                let mpidr = n.prop("reg").filter(|v| matches!(v.len(), 4 | 8)).and_then(number).ok_or(AdtError::InvalidRange)?;
                visit(AdtCpuWake { mpidr, impl_reg: cpu_impl_reg(n) });
            }
            Ok(false)
        })
    }
}

/// The root complex's outbound windows: 3 child cells (`phys.hi`, then the PCI address as a
/// little-endian `u64`), the parent's address cells and 2 size cells. Configuration and I/O
/// windows are kept too (the driver skips them). Another layout reads as no windows.
fn pcie_ranges(n: &AdtNode, p: &Path) -> Result<[Option<PcieRangeSpec>; MAX_PCIE_RANGES]> {
    let mut out = [None; MAX_PCIE_RANGES];
    let Some(ranges) = n.prop("ranges") else { return Ok(out) };
    let (c, parent, s) = (n.child_cells("#address-cells")? as usize, n.addr_cells as usize, n.child_cells("#size-cells")? as usize);
    if c != 3 || !(1..=2).contains(&parent) || s != 2 {
        return Ok(out);
    }
    for (slot, e) in out.iter_mut().zip(ranges.chunks_exact(4 * (c + parent + s))) {
        let at = 12 + 4 * parent;
        let pci_hi = word(&e[..4]).ok_or(AdtError::InvalidRange)?;
        let pci_addr = number(&e[4..12]).ok_or(AdtError::InvalidRange)?;
        let size = number(&e[at..]).ok_or(AdtError::InvalidRange)?;
        let cpu = translate(Region { base: number(&e[12..at]).ok_or(AdtError::InvalidRange)?, size }, p)?;
        pci_addr.checked_add(size).ok_or(AdtError::InvalidRange)?;
        *slot = Some(PcieRangeSpec { pci_hi, pci_addr, cpu_addr: cpu.base, size });
    }
    Ok(out)
}
