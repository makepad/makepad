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

pub const T8132_PMGR_MISC_CORES_OFF: u64 = 0x34000;
pub const MAX_USB_PORTS: usize = 8;
pub const MAX_PCIE_PORTS: usize = 8;
pub const MAX_PCIE_RANGES: usize = 8;
pub const MAX_DART_TUNABLES: usize = 16;
pub const APCIE_REG_ECAM: usize = 0;
pub const APCIE_REG_RC: usize = 1;
pub const APCIE_REG_PORT0: usize = 6;
/// `apcie,t8132` (M4) reg table: 7 common entries (`ecam`, `rc`, `phy`, `phy-ip`, `axi2af`,
/// `cio3pll`, `clkgen`), then 8 entries per port starting at index 7 (`+0` port config, `+2` PHY glue).
pub const APCIE_T8132_COMMON_REGS: usize = 7;
pub const APCIE_T8132_PORT_STRIDE: usize = 8;
pub const APCIE_T8132_PORT_PHY_GLUE_OFF: usize = 2;
pub const APCIE_T8132_PORT_INTR2AXI_OFF: usize = 4;
pub const APCIE_REG_PHY: usize = 2;
pub const APCIE_REG_PHY_IP: usize = 3;
pub const APCIE_REG_AXI2AF: usize = 4;
pub const APCIE_REG_CIO3PLL: usize = 5;
pub const APCIE_REG_CLKGEN: usize = 6;
pub const ANS_REG_ASC: usize = 0;
pub const ANS_REG_NVME: usize = 3;
const ADT_TAG_GPIO: u32 = u32::from_le_bytes(*b"OIPG"); // 'GPIO' little-endian
/// PMGR device records are 48 bytes; `ps-regs`/`ps-groups` bank entries 12.
const PMGR_DEVICE_LEN: usize = 48;
const PMGR_BANK_LEN: usize = 12;
/// Record flag of a virtual domain: a clock-gate name with no power-state register.
const PMGR_VIRTUAL: u8 = 0x10;
/// Bounds of [`AdtView::resolve_pmgr_chain`]: dependency depth and distinct domains visited.
pub const PMGR_CHAIN_DEPTH: usize = 8;
const PMGR_CHAIN_VISITS: usize = 16;
pub const MAX_PCIE_PMGR_CHAIN: usize = 16;
const PCIE_PMGR_CHAIN_VISITS: usize = 32;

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

/// One 32-bit read-modify-write tunable entry extracted from a 24-byte ADT tunable array.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtTunable32 {
    pub offset: u32,
    pub mask: u32,
    pub value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtPciePort {
    pub index: u8,
    pub regs: Region,
    pub phy_glue: Option<Region>,
    pub intr2axi: Option<Region>,
    pub dart: Option<Region>,
    pub dart_vm_base: u64,
    pub dart_vm_size: u64,
    pub dart_tunables: [AdtTunable32; MAX_DART_TUNABLES],
    pub dart_tunables_len: u8,
    pub mac_addr: Option<[u8; 6]>,
    pub perst_pin: Option<u32>,
    pub clkreq_pin: Option<u32>,
    pub max_link_speed: u8,
    pub manual_enable: bool,
    pub appclk_auto_dis: bool,
    pub perst_active_high: bool,
    pub t_refclk_to_perst_us: u32,
    pub perst_to_config_ms: u32,
    pub clkreq_wait_ms: u32,
    pub has_bridge: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtPcie {
    pub ecam: Region,
    pub rc: Region,
    pub phy: Option<Region>,
    pub phy_ip: Option<Region>,
    pub axi2af: Option<Region>,
    pub clkgen: Option<Region>,
    pub cio3pll: Option<Region>,
    pub gpio0: Option<Region>,
    pub is_t8132: bool,
    pub lane_cfg: u32,
    pub ports: [Option<AdtPciePort>; MAX_PCIE_PORTS],
    pub ranges: [Option<PcieRangeSpec>; MAX_PCIE_RANGES],
    /// The first AIC interrupt of the MSI vectors, and how many (0: none described).
    pub msi_aic_base: u32,
    pub msi_count: u16,
    pub pmgr_ps_reg: Option<u64>,
    pub pmgr_chain: [u64; MAX_PCIE_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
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

pub(super) fn cpu_enable_core_bit(n: &AdtNode) -> Option<u32> {
    let v = n.prop("function-enable_core").filter(|v| v.len() == 12)?;
    let mask = word(&v[8..])?;
    (word(&v[4..8]) == Some(0x436f_7265) && mask.is_power_of_two()).then(|| mask.trailing_zeros())
}

pub(super) fn cpu_cluster_id(n: &AdtNode, reg_id: u64) -> Option<u32> {
    let cluster = n.u32("cluster-id").unwrap_or(((reg_id >> 8) & 0xff) as u32);
    (cluster < 4).then_some(cluster)
}

fn mac_prop(n: &AdtNode) -> Option<[u8; 6]> {
    let a: [u8; 6] = ["local-mac-address", "mac-address"].iter().find_map(|k| n.prop(k)?.try_into().ok())?;
    (a != [0; 6] && a != [0xFF; 6] && a[0] & 1 == 0).then_some(a)
}

pub(super) fn pmgr_dev_id(n: &AdtNode) -> Option<u32> {
    n.u32("pmgr-dev-id").or_else(|| word(n.prop("clock-gates")?.get(..4)?))
}

pub(super) fn bridge_port_index(b: &AdtNode) -> Option<usize> {
    b.u32("apcie-port").map(|v| v as usize)
        .or_else(|| b.name.strip_prefix("pci-bridge")?.parse().ok())
}

impl AdtView<'_> {
    pub(super) fn apcie_node(&self) -> Result<Option<(AdtNode<'_>, Path<'_>)>> {
        self.io_child(|name| name.strip_prefix("apcie").is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())))
    }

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

    pub(super) fn pmgr_reg0(&self) -> Option<Region> {
        let (node, path) = self.io_child(|name| name == "pmgr").ok()??;
        reg(&node, &path, 0).ok()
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

    /// Resolves and deduplicates the parent-first PMGR power-state chain for every 32-bit device
    /// ID in `ids` (e.g. `clock-gates`), preserving dependency order across all listed domains.
    /// Returns [`AdtError::OutputFull`] rather than truncating a child domain when the chain
    /// exceeds `out.len()` or the traversal bounds.
    pub fn resolve_pmgr_chain_all(&self, ids: &[u8], out: &mut [u64]) -> Result<usize> {
        let Some(pmgr) = self.pmgr() else { return Ok(0) };
        let mut visited = [0u32; PCIE_PMGR_CHAIN_VISITS];
        let mut seen = 0usize;
        let mut len = 0usize;
        for chunk in ids.chunks_exact(4) {
            let Some(root_id) = word(chunk).filter(|&id| (1..=0xffff).contains(&id)) else { continue };
            if visited[..seen].contains(&root_id) {
                continue;
            }
            if seen >= visited.len() {
                return Err(AdtError::OutputFull);
            }
            visited[seen] = root_id;
            seen += 1;
            let mut stack = [(0u32, 0usize); MAX_PCIE_PMGR_CHAIN];
            stack[0] = (root_id, 0);
            let mut depth = 1usize;
            while depth > 0 {
                let (id, next) = stack[depth - 1];
                let Some(d) = pmgr.record(id) else {
                    depth -= 1;
                    continue;
                };
                if next < 2 {
                    stack[depth - 1].1 += 1;
                    let parent = pmgr.parents(d)[next];
                    if parent != 0 && !visited[..seen].contains(&parent) {
                        if depth >= stack.len() || seen >= visited.len() {
                            return Err(AdtError::OutputFull);
                        }
                        visited[seen] = parent;
                        seen += 1;
                        stack[depth] = (parent, 0);
                        depth += 1;
                    }
                    continue;
                }
                depth -= 1;
                if let Some(pa) = pmgr.ps_reg(d).filter(|pa| !out[..len].contains(pa)) {
                    if len >= out.len() {
                        return Err(AdtError::OutputFull);
                    }
                    out[len] = pa;
                    len += 1;
                }
            }
        }
        Ok(len)
    }

    /// The PCIe root complex, or None when the ADT has none. Detects `apcie,t8132`'s 31-entry
    /// stride-8 layout (7 common + 8 entries per port) vs M1/M2's legacy `APCIE_REG_PORT0 + i`
    /// layout, resolves the full deduplicated PMGR chain across all `clock-gates` IDs, and
    /// extracts per-port `dart-apcieN` windows/tunables, `gpio0` PERST#/CLKREQ# pins, and MACs.
    pub fn pcie(&self) -> Result<Option<AdtPcie>> {
        let Some((n, p)) = self.apcie_node()? else {
            return Ok(None);
        };
        let reg_count = n.regs()?.count();
        let is_t8132 = n.compats().any(|c| c == "apcie,t8132");
        let blocks = if is_t8132 {
            reg_count.saturating_sub(APCIE_T8132_COMMON_REGS) / APCIE_T8132_PORT_STRIDE
        } else {
            reg_count.saturating_sub(APCIE_REG_PORT0)
        };
        let count = n.u32("#ports").map_or(blocks, |v| (v as usize).min(blocks)).min(MAX_PCIE_PORTS);
        let mut ports = [None; MAX_PCIE_PORTS];
        for (i, slot) in ports.iter_mut().enumerate().take(count) {
            let (cfg_idx, phy_glue) = if is_t8132 {
                let base = APCIE_T8132_COMMON_REGS + APCIE_T8132_PORT_STRIDE * i;
                (base, reg(&n, &p, base + APCIE_T8132_PORT_PHY_GLUE_OFF).ok())
            } else {
                (APCIE_REG_PORT0 + i, None)
            };
            *slot = reg(&n, &p, cfg_idx).ok().map(|regs| AdtPciePort {
                index: i as u8,
                regs,
                phy_glue,
                intr2axi: is_t8132.then(|| reg(&n, &p, cfg_idx + APCIE_T8132_PORT_INTR2AXI_OFF).ok()).flatten(),
                dart: None,
                dart_vm_base: 0,
                dart_vm_size: 0,
                dart_tunables: [AdtTunable32::default(); MAX_DART_TUNABLES],
                dart_tunables_len: 0,
                mac_addr: None,
                perst_pin: None,
                clkreq_pin: None,
                max_link_speed: 0,
                manual_enable: false,
                appclk_auto_dis: false,
                perst_active_high: false,
                t_refclk_to_perst_us: 100,
                perst_to_config_ms: 100,
                clkreq_wait_ms: 0,
                has_bridge: false,
            });
        }
        let host = n.name;
        let mut gpios = [(0u32, Region::default()); 4];
        let mut gpio_count = 0usize;
        let mut gpio_phandle: Option<u32> = None;
        let parse_gpio_func = |node: &AdtNode, prop: &str| -> Option<(u32, u32, u32)> {
            let v = node.prop(prop).filter(|b| b.len() >= 12)?;
            let ph = word(&v[0..4])?;
            let tag = word(&v[4..8])?;
            let pin = word(&v[8..12])?;
            (tag == ADT_TAG_GPIO && ph != 0).then_some((ph, pin, v.get(12..16).and_then(word).unwrap_or(0)))
        };
        traverse(self.bytes, |m, q| {
            if !under_arm_io(q) || !m.enabled() {
                return Ok(false);
            }
            if m.depth == 2 {
                if let Some(Some(port)) = m.name.strip_prefix("dart-apcie").and_then(|s| s.parse::<usize>().ok()).and_then(|i| ports.get_mut(i)) {
                    let dart_reg = reg(m, q, 0)?;
                    port.dart = Some(dart_reg);
                    port.dart_vm_base = m.prop("vm-base").filter(|v| v.len() == 8).and_then(number).unwrap_or(0);
                    port.dart_vm_size = m.prop("vm-size").filter(|v| v.len() == 8).and_then(number).unwrap_or(0);
                    let table = m.tunables32("dart-tunables-instance-0").filter(|t| u64::from(t.offset) + 4 <= dart_reg.size);
                    port.dart_tunables_len = 0;
                    for (dst, t) in port.dart_tunables.iter_mut().zip(table) {
                        *dst = t;
                        port.dart_tunables_len += 1;
                    }
                } else if m.compats().any(|c| c == "gpio,t8101") && gpio_count < gpios.len() {
                    if let (Some(ph), Ok(r)) = (m.u32("AAPL,phandle").or_else(|| m.u32("phandle")), reg(m, q, 0)) {
                        gpios[gpio_count] = (ph, r);
                        gpio_count += 1;
                    }
                }
            } else if m.depth == 3 && q[2].is_some_and(|h| h.name == host) {
                if let Some(Some(port)) = bridge_port_index(m).and_then(|i| ports.get_mut(i)) {
                    port.has_bridge = true;
                    port.appclk_auto_dis = m.prop("appclk-auto-dis").is_some();
                    port.t_refclk_to_perst_us = m.u32("t-refclk-to-perst").unwrap_or(100);
                    port.perst_to_config_ms = m.u32("perst-to-config").unwrap_or(100);
                    port.clkreq_wait_ms = m.u32("clkreq-wait-time").unwrap_or(0);
                    port.manual_enable = m.prop("manual-enable").is_some();
                    port.max_link_speed = m.u32("maximum-link-speed").unwrap_or(0).min(255) as u8;
                    if let Some((ph, pin, flags)) = parse_gpio_func(m, "function-perst") {
                        port.perst_active_high = flags & 1 != 0;
                        port.perst_pin = Some(pin);
                        gpio_phandle = gpio_phandle.or(Some(ph));
                    }
                    if let Some((ph, pin, _)) = parse_gpio_func(m, "function-clkreq") {
                        port.clkreq_pin = Some(pin);
                        gpio_phandle = gpio_phandle.or(Some(ph));
                    }
                }
            } else if m.depth == 4 && q[2].is_some_and(|h| h.name == host) {
                let bridge = q[3].and_then(|b| bridge_port_index(&b));
                if let (Some(Some(port)), Some(mac)) = (bridge.and_then(|i| ports.get_mut(i)), mac_prop(m)) {
                    port.mac_addr = port.mac_addr.or(Some(mac));
                }
            }
            Ok(false)
        })?;
        let gpio0 = gpio_phandle.and_then(|ph| gpios[..gpio_count].iter().find(|&&(h, _)| h == ph).map(|&(_, r)| r));
        if let Some(g) = gpio0 {
            for port in ports.iter_mut().flatten() {
                if port.perst_pin.is_some_and(|pin| u64::from(pin).saturating_mul(4).saturating_add(4) > g.size) {
                    port.perst_pin = None;
                }
                if port.clkreq_pin.is_some_and(|pin| u64::from(pin).saturating_mul(4).saturating_add(4) > g.size) {
                    port.clkreq_pin = None;
                }
            }
        } else {
            for port in ports.iter_mut().flatten() {
                port.perst_pin = None;
                port.clkreq_pin = None;
            }
        }
        let mut pmgr_chain = [0u64; MAX_PCIE_PMGR_CHAIN];
        let pmgr_chain_len = if is_t8132 {
            if let Some(gates) = n.prop("clock-gates").or_else(|| n.prop("power-gates")).filter(|b| !b.is_empty()) {
                self.resolve_pmgr_chain_all(gates, &mut pmgr_chain)?
            } else if let Some(id) = n.u32("pmgr-dev-id") {
                self.resolve_pmgr_chain_all(&id.to_le_bytes(), &mut pmgr_chain)?
            } else {
                0
            }
        } else {
            0
        };
        let pmgr_ps_reg = if is_t8132 {
            (pmgr_chain_len > 0).then(|| pmgr_chain[pmgr_chain_len - 1])
        } else {
            pmgr_dev_id(&n).and_then(|id| self.resolve_pmgr_ps_reg(id))
        };
        Ok(Some(AdtPcie {
            ecam: reg(&n, &p, APCIE_REG_ECAM)?,
            rc: reg(&n, &p, APCIE_REG_RC)?,
            phy: is_t8132.then(|| reg(&n, &p, APCIE_REG_PHY).ok()).flatten(),
            phy_ip: is_t8132.then(|| reg(&n, &p, APCIE_REG_PHY_IP).ok()).flatten(),
            axi2af: is_t8132.then(|| reg(&n, &p, APCIE_REG_AXI2AF).ok()).flatten(),
            clkgen: is_t8132.then(|| reg(&n, &p, APCIE_REG_CLKGEN).ok()).flatten(),
            cio3pll: is_t8132.then(|| reg(&n, &p, APCIE_REG_CIO3PLL).ok()).flatten(),
            gpio0,
            is_t8132,
            lane_cfg: n.u32("lane-cfg").unwrap_or(0),
            ports,
            ranges: pcie_ranges(&n, &p)?,
            msi_aic_base: n.u32("msi-vector-offset").unwrap_or(0),
            msi_count: n.u32("#msi-vectors").map_or(0, |v| v.min(32) as u16),
            pmgr_ps_reg,
            pmgr_chain,
            pmgr_chain_len: pmgr_chain_len as u8,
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
