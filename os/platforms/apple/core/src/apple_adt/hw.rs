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

pub const T8132_ECPU0_DVFS_BASE: u64 = 0x2_10e2_0000;
pub const T8132_PCPU0_DVFS_BASE: u64 = 0x2_11e2_0000;
pub const MAX_USB_PORTS: usize = 8;
pub const MAX_PCIE_PORTS: usize = 8;
pub const MAX_PCIE_RANGES: usize = 8;
/// Message vectors of one root port. The ports' follow each other in port order.
const MSI_VECTORS_PER_PORT: u32 = 32;
/// An AIC event names a line of one die in 16 bits.
const AIC_DIE_LINES: u32 = 1 << 16;
/// Inline capacity of one DART instance's `dart-tunables-instance-N` update list. t8132 lists
/// up to 25 updates (`dart-sio`), 22 to 24 on its media DARTs (`dart-avd`, `dart-ave`, `dart-scaler`).
pub const MAX_DART_TUNABLES: usize = 32;
pub(super) const DART_TUNABLE_KEYS: [&str; 3] = [
    "dart-tunables-instance-0", "dart-tunables-instance-1", "dart-tunables-instance-2",
];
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
pub const ANS_REG_SECURE_BAR: usize = 9;
pub const MAX_ANS_PMGR_CHAIN: usize = 16;
pub const MAX_BT_BOARD_LEN: usize = 32;
const ADT_TAG_GPIO: u32 = u32::from_le_bytes(*b"OIPG"); // 'GPIO' little-endian
const ADT_TAG_PKW4: u32 = u32::from_be_bytes(*b"pKW4"); // SMC 4-byte GPIO key write ('4WKp' LE)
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

impl AdtTunable32 {
    pub(super) fn decode(record: &[u8]) -> Option<Self> {
        let offset = word(record.get(..4)?)?;
        if offset & 3 != 0 || word(record.get(4..8)?)? != 4 { return None; }
        Some(Self {
            offset,
            mask: u32::try_from(number(record.get(8..16)?)?).ok()?,
            value: u32::try_from(number(record.get(16..24)?)?).ok()?,
        })
    }
}

/// Preserve repeated offsets and firmware order. A truncated update list is not replayable.
pub(super) fn checked_dart_tunables<const N: usize>(
    bytes: &[u8], trad: Region, out: &mut [AdtTunable32; N],
) -> Result<usize> {
    let records = bytes.chunks_exact(24);
    if !records.remainder().is_empty() { return Err(AdtError::InvalidProperty); }
    let len = records.len();
    if len > N { return Err(AdtError::OutputFull); }
    for (dst, record) in out.iter_mut().zip(records) {
        let t = AdtTunable32::decode(record).ok_or(AdtError::InvalidProperty)?;
        if u64::from(t.offset) + 4 > trad.size { return Err(AdtError::InvalidRange); }
        *dst = t;
    }
    Ok(len)
}

/// An SMC-backed GPIO control line from a `function-*` property (`'pKW4'`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtSmcGpio {
    /// Four-character SMC key name (e.g. `*b"gP13"` for `/amfm/function-reg_on`).
    pub key: [u8; 4],
    /// Trailing 4-byte base flags payload (little-endian, e.g. `[0, 0, 0x80, 0]`).
    pub base: [u8; 4],
    /// Post-assertion settle delay in milliseconds (e.g. `/arm-io/bluetooth/bootstrap-delay`).
    pub delay_ms: u32,
}

impl AdtSmcGpio {
    /// Four-byte value that drives the line with `arg` (`1` = asserted / powered on).
    pub const fn value(self, arg: u16) -> [u8; 4] {
        let [lo, hi] = arg.to_le_bytes();
        [lo, hi, self.base[2], self.base[3]]
    }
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
    pub has_bt_pcie: bool,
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
    /// Bluetooth controller MAC address (MSB-first, from `/arm-io/bluetooth` or `/chosen`).
    pub bt_mac: Option<[u8; 6]>,
    /// Wireless module / board identifier (e.g. `"sakhalin"` from `/arm-io/wlan/module-instance`).
    pub bt_board: [u8; MAX_BT_BOARD_LEN],
    pub bt_board_len: u8,
    /// Wireless combo chip `REG_ON` SMC GPIO line from `/amfm/function-reg_on`.
    pub bt_reg_on: Option<AdtSmcGpio>,
}

impl AdtPcie {
    pub fn bt_board(&self) -> Option<&str> {
        let len = usize::from(self.bt_board_len).min(MAX_BT_BOARD_LEN);
        (len > 0).then(|| core::str::from_utf8(&self.bt_board[..len]).ok()).flatten()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtAnsNvme {
    pub nvme: Region,
    /// Separate secure queue BAR (`reg[9]` or `nvme + 0x4000`) on ANS3 (`t8132`+); `None` when
    /// queue registers live in `nvme` (`main_bar`).
    pub queue_bar: Option<Region>,
    pub asc: Region,
    pub sart: Option<Region>,
    /// Optional SART canary register (`sart-ans` `reg[1]`, e.g. `0x4_85d4_4000` on `t8132`).
    pub sart_canary: Option<Region>,
    /// SARTv3 uses separate size registers. Prefer the controller's explicit version.
    pub sart_v3: bool,
    /// SART `exclusive-bounds`: size register encodes `pages` (`size >> 12`) rather than `pages - 1`.
    pub sart_exclusive_bounds: bool,
    /// ANS3 controller (`t8132`+): separate `queue_bar`, packed NVMMU `TCB_STATUS`, swapped TCB DMA flags.
    pub is_ans3: bool,
    /// ASCv6 mailbox wrapper (`iop,ascwrap-v6`).
    pub asc_v6: bool,
    /// ADT `nvme-tl-wa` workaround property present on `/arm-io/ans`.
    pub nvme_tl_wa: bool,
    pub pmgr_ps_reg: Option<u64>,
    pub pmgr_chain: [u64; MAX_ANS_PMGR_CHAIN],
    pub pmgr_chain_len: u8,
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

fn mac_prop_keys(n: &AdtNode, keys: &[&str]) -> Option<[u8; 6]> {
    let a: [u8; 6] = keys.iter().find_map(|k| n.prop(k)?.try_into().ok())?;
    (a != [0; 6] && a != [0xFF; 6] && a[0] & 1 == 0).then_some(a)
}

fn mac_prop(n: &AdtNode) -> Option<[u8; 6]> {
    mac_prop_keys(n, &["local-mac-address", "mac-address"])
}

fn bt_mac_prop(n: &AdtNode) -> Option<[u8; 6]> {
    mac_prop_keys(n, &["bluetooth-mac-address", "local-mac-address", "mac-address-bluetooth0"])
}

fn parse_board_name(s: &str) -> Option<([u8; MAX_BT_BOARD_LEN], u8)> {
    if s.is_empty() || s.len() > MAX_BT_BOARD_LEN || s.starts_with('.') {
        return None;
    }
    let mut out = [0u8; MAX_BT_BOARD_LEN];
    for (dst, &b) in out.iter_mut().zip(s.as_bytes()) {
        let lo = b.to_ascii_lowercase();
        if !(lo.is_ascii_lowercase() || lo.is_ascii_digit() || matches!(lo, b',' | b'.' | b'_' | b'-')) {
            return None;
        }
        *dst = lo;
    }
    Some((out, s.len() as u8))
}

fn parse_smc_pkw4(node: &AdtNode, prop: &str) -> Option<AdtSmcGpio> {
    let v = node.prop(prop).filter(|b| b.len() >= 16)?;
    let ph = word(&v[0..4])?;
    let tag = word(&v[4..8])?;
    let key_u32 = word(&v[8..12])?;
    let base_u32 = word(&v[12..16])?;
    if ph == 0 || tag != ADT_TAG_PKW4 {
        return None;
    }
    let key = key_u32.to_be_bytes();
    if !key.iter().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    Some(AdtSmcGpio { key, base: base_u32.to_le_bytes(), delay_ms: 100 })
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

    /// Validates and returns the `t8132` `(ECPU0, PCPU0)` ACC/APSC cluster DVFS windows from
    /// `/arm-io/pmgr` `reg` entries (never `/cpus/cpu*/acc-impl-reg`).
    pub(super) fn t8132_cpu_dvfs_regs(&self) -> Option<(Region, Region)> {
        let (node, path) = self.io_child(|name| name == "pmgr").ok()??;
        let regs = node.regs().ok()?;
        let (mut ecpu, mut pcpu) = (None, None);
        for raw in regs {
            let Ok(r) = translate(raw, &path) else { continue };
            if r.size < 0x100 || r.base % 4 != 0 {
                continue;
            }
            if r.base == T8132_ECPU0_DVFS_BASE {
                ecpu = Some(r);
            } else if r.base == T8132_PCPU0_DVFS_BASE {
                pcpu = Some(r);
            }
        }
        Some((ecpu?, pcpu?))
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
                has_bt_pcie: false,
            });
        }
        let host = n.name;
        let mut gpios = [(0u32, Region::default()); 4];
        let mut gpio_count = 0usize;
        let mut gpio_phandle: Option<u32> = None;
        let mut bt_mac: Option<[u8; 6]> = None;
        let mut chosen_bt_mac: Option<[u8; 6]> = None;
        let mut bt_board = [0u8; MAX_BT_BOARD_LEN];
        let mut bt_board_len = 0u8;
        let mut bt_reg_on: Option<AdtSmcGpio> = None;
        let mut bt_bootstrap_delay: Option<u32> = None;
        let parse_gpio_func = |node: &AdtNode, prop: &str| -> Option<(u32, u32, u32)> {
            let v = node.prop(prop).filter(|b| b.len() >= 12)?;
            let ph = word(&v[0..4])?;
            let tag = word(&v[4..8])?;
            let pin = word(&v[8..12])?;
            (tag == ADT_TAG_GPIO && ph != 0).then_some((ph, pin, v.get(12..16).and_then(word).unwrap_or(0)))
        };
        traverse(self.bytes, |m, q| {
            if !m.enabled() {
                return Ok(false);
            }
            if m.depth == 1 {
                if m.name == "amfm" {
                    bt_reg_on = bt_reg_on.or_else(|| parse_smc_pkw4(m, "function-reg_on"));
                } else if m.name == "chosen" {
                    chosen_bt_mac = chosen_bt_mac.or_else(|| bt_mac_prop(m));
                }
                return Ok(false);
            }
            if !under_arm_io(q) {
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
                } else if m.name == "bluetooth" {
                    bt_mac = bt_mac.or_else(|| bt_mac_prop(m));
                    bt_bootstrap_delay = bt_bootstrap_delay.or_else(|| m.u32("bootstrap-delay"));
                } else if m.name == "wlan" && bt_board_len == 0 {
                    if let Some((b, len)) = m.text("module-instance").and_then(parse_board_name) {
                        bt_board = b;
                        bt_board_len = len;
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
                let is_bt = m.name.starts_with("bluetooth") || m.name.starts_with("bt-pcie");
                if is_bt {
                    if let Some(Some(port)) = bridge.and_then(|i| ports.get_mut(i)) {
                        port.has_bt_pcie = true;
                    }
                    bt_mac = bt_mac.or_else(|| bt_mac_prop(m));
                    if bt_board_len == 0 {
                        if let Some((b, len)) = ["brcm,board-type", "board-type", "module-instance"]
                            .iter()
                            .find_map(|k| m.text(k))
                            .and_then(parse_board_name)
                        {
                            bt_board = b;
                            bt_board_len = len;
                        }
                    }
                } else if let (Some(Some(port)), Some(mac)) = (bridge.and_then(|i| ports.get_mut(i)), mac_prop(m)) {
                    port.mac_addr = port.mac_addr.or(Some(mac));
                }
            }
            Ok(false)
        })?;
        bt_mac = bt_mac.or(chosen_bt_mac);
        if let (Some(reg_on), Some(delay)) = (bt_reg_on.as_mut(), bt_bootstrap_delay) {
            reg_on.delay_ms = delay.clamp(1, 5_000);
        }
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
        let (msi_aic_base, msi_count) = msi_lines(&n);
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
            msi_aic_base,
            msi_count,
            pmgr_ps_reg,
            pmgr_chain,
            pmgr_chain_len: pmgr_chain_len as u8,
            bt_mac,
            bt_board,
            bt_board_len,
            bt_reg_on,
        }))
    }

    /// The first AIC line of the root complex's message vectors and their number, of all ports
    /// together. `(0, 0)` without a root complex.
    pub fn pcie_msi_lines(&self) -> Result<(u32, u16)> {
        Ok(self.apcie_node()?.map_or((0, 0), |(n, _)| msi_lines(&n)))
    }

    /// ANS2/ANS3 NVMe and its SART, or None when the ADT has no `ans`.
    pub fn ans_nvme(&self) -> Result<Option<AdtAnsNvme>> {
        let Some((n, p)) = self.io_child(|name| name == "ans")? else { return Ok(None) };
        let chip = self.chip_id()?;
        let sart = self.io_child(|name| name == "sart-ans")?;
        let coastguard = sart.is_some_and(|(s, _)| s.compats().any(|c| c.contains("coastguard")));
        let sart_v3 = match sart.and_then(|(s, _)| s.u32("sart-version")) {
            Some(v) => v >= 3,
            None => !coastguard && chip != 0x8103,
        };
        let sart_exclusive_bounds = sart.is_some_and(|(s, _)| s.prop("exclusive-bounds").is_some());
        let nvme = reg(&n, &p, ANS_REG_NVME)?;
        let asc = reg(&n, &p, ANS_REG_ASC)?;
        let sart_reg = sart.map(|(s, q)| reg(&s, &q, 0)).transpose()?;
        let sart_canary = sart.and_then(|(s, q)| reg(&s, &q, 1).ok());
        let has_sec_sptm = self
            .find_path("/defaults")
            .and_then(|d| d.prop("nvme-iboot-sptm-security"))
            .is_some();
        let queue_bar = if n.prop("nvme-secure-reg-layout").is_some() && nvme.size > 0x4000 {
            Some(Region { base: nvme.base + 0x4000, size: (nvme.size - 0x4000).min(0x10000) })
        } else if has_sec_sptm && (n.prop("nvme-secure-bar").is_some() || chip == 0x8132) {
            reg(&n, &p, ANS_REG_SECURE_BAR).ok()
        } else {
            None
        };
        let nvme_tl_wa = n.prop("nvme-tl-wa").is_some();
        let is_ans3 = chip == 0x8132
            || queue_bar.is_some()
            || n.prop("nvme-secure-bar").is_some()
            || n.prop("nvme-secure-reg-layout").is_some()
            || nvme_tl_wa
            || n.compats().any(|c| c.contains("ans3") || c.contains("t8132") || c.contains("t603"));
        let asc_v6 = n.compats().any(|c| c == "iop,ascwrap-v6" || c == "apple,asc-mailbox-v6")
            || chip == 0x8132;
        let mut pmgr_chain = [0u64; MAX_ANS_PMGR_CHAIN];
        let mut pmgr_chain_len = 0usize;
        let mut push_ids = |ids: &[u8]| {
            let mut sub = [0u64; MAX_ANS_PMGR_CHAIN];
            if let Ok(sub_len) = self.resolve_pmgr_chain_all(ids, &mut sub) {
                for &pa in &sub[..sub_len] {
                    if !pmgr_chain[..pmgr_chain_len].contains(&pa) && pmgr_chain_len < pmgr_chain.len() {
                        pmgr_chain[pmgr_chain_len] = pa;
                        pmgr_chain_len += 1;
                    }
                }
            }
        };
        for node in [sart.map(|(s, _)| s), Some(n)].into_iter().flatten() {
            for prop in ["clock-gates", "power-gates"] {
                if let Some(bytes) = node.prop(prop).filter(|b| b.len() >= 4 && b.len() % 4 == 0) {
                    push_ids(bytes);
                }
            }
            if let Some(id) = node.u32("pmgr-dev-id") {
                push_ids(&id.to_le_bytes());
            }
        }
        if chip == 0x8132 {
            // Spec §9.8.9: on t8132 `/arm-io/ans` uses 0-byte boolean `clock-gates`/`power-gates`;
            // resolve `ps_ans` (0x94, always-on), `ps_apcie_st` (0x95), `ps_apcie_sys_st` (0x96).
            let mut ids = [0u8; 12];
            ids[0..4].copy_from_slice(&0x94u32.to_le_bytes());
            ids[4..8].copy_from_slice(&0x95u32.to_le_bytes());
            ids[8..12].copy_from_slice(&0x96u32.to_le_bytes());
            push_ids(&ids);
        }
        let pmgr_ps_reg = pmgr_dev_id(&n)
            .and_then(|id| self.resolve_pmgr_ps_reg(id))
            .or_else(|| (pmgr_chain_len > 0).then(|| pmgr_chain[pmgr_chain_len - 1]));
        Ok(Some(AdtAnsNvme {
            nvme,
            queue_bar,
            asc,
            sart: sart_reg,
            sart_canary,
            sart_v3,
            sart_exclusive_bounds,
            is_ans3,
            asc_v6,
            nvme_tl_wa,
            pmgr_ps_reg,
            pmgr_chain,
            pmgr_chain_len: pmgr_chain_len as u8,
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

/// The vectors `apcie` describes, as far as the ports this parser keeps and one die's AIC lines go.
fn msi_lines(n: &AdtNode) -> (u32, u16) {
    let base = n.u32("msi-vector-offset").unwrap_or(0);
    let limit = (MSI_VECTORS_PER_PORT * MAX_PCIE_PORTS as u32).min(AIC_DIE_LINES.saturating_sub(base));
    (base, n.u32("#msi-vectors").unwrap_or(0).min(limit) as u16)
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use makepad_os_core::dtb::DtbView;

    fn node(name: &str, props: &[(&str, Vec<u8>)], children: &[Vec<u8>]) -> Vec<u8> {
        let name = ("name", [name.as_bytes(), b"\0"].concat());
        let mut b = [props.len() as u32 + 1, children.len() as u32].map(u32::to_le_bytes).concat();
        for (key, value) in core::iter::once(&name).chain(props) {
            let mut field = [0; 32];
            field[..key.len()].copy_from_slice(key.as_bytes());
            b.extend(field);
            b.extend((value.len() as u32).to_le_bytes());
            b.extend(value);
            b.resize(b.len().next_multiple_of(4), 0);
        }
        b.extend(children.concat());
        b
    }

    /// A `t8132` with three root ports and the given vectors.
    fn tree(base: u32, vectors: u32) -> Vec<u8> {
        let u = |v: u32| v.to_le_bytes().to_vec();
        let words = |v: &[u64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let regs: Vec<u64> = (0..31).flat_map(|i| [0x9000_0000 + i * 0x10_0000, 0x4000]).collect();
        let apcie = node("apcie", &[
            ("compatible", b"apcie,t8132\0".to_vec()), ("reg", words(&regs)), ("#ports", u(3)),
            ("msi-vector-offset", u(base)), ("#msi-vectors", u(vectors)),
        ], &[]);
        node("device-tree", &[("compatible", b"J773gAP\0apple,arm-platform\0".to_vec())], &[
            node("chosen", &[("chip-id", u(0x8132))], &[]),
            node("cpus", &[("#address-cells", u(1)), ("#size-cells", u(0))], &[node("cpu0", &[("reg", u(0))], &[])]),
            node("arm-io", &[("compatible", b"arm-io,t8132\0".to_vec()), ("ranges", words(&[0, 0x3_8000_0000, 0x1_0000_0000]))], &[apcie]),
        ])
    }

    #[test]
    fn every_port_keeps_its_message_vectors() {
        let bytes = tree(0x5e2, 96);
        let adt = AdtView::parse(&bytes).unwrap();
        assert_eq!(adt.pcie_msi_lines(), Ok((0x5e2, 96)));
        let pcie = adt.pcie().unwrap().unwrap();
        assert_eq!((pcie.msi_aic_base, pcie.msi_count), (0x5e2, 96));
        // Port 0 and the ports after it: each has its whole run inside the range, and no two share a line.
        let lines: Vec<_> = pcie.ports.iter().enumerate().filter(|(_, p)| p.is_some())
            .map(|(i, _)| i as u32 * MSI_VECTORS_PER_PORT..(i as u32 + 1) * MSI_VECTORS_PER_PORT).collect();
        assert_eq!(lines, [0..32, 32..64, 64..96]);
        assert!(lines.iter().all(|run| run.end <= u32::from(pcie.msi_count)));

        let mut out = alloc::vec![0; 64 << 10];
        let len = synthesize_apple_fdt(&adt, None, 0x8_0000_0000, 1 << 30, &[], &mut out).unwrap();
        let dtb = DtbView::parse(&out[..len]).unwrap();
        let range = dtb.find_by_compatible("apple,pcie").unwrap().prop("apple,msi-range").unwrap().value;
        assert_eq!(range, [0u32, 0x5e2, 96].map(u32::to_be_bytes).concat());
    }

    #[test]
    fn message_vectors_stop_at_the_ports_and_the_interrupt_controller() {
        for (base, described, kept) in [(0x5e2, 32, 32), (0x5e2, u32::MAX, 256), (0xfff0, 96, 16), (1 << 16, 96, 0), (0x5e2, 0, 0)] {
            let bytes = tree(base, described);
            assert_eq!(AdtView::parse(&bytes).unwrap().pcie_msi_lines(), Ok((base, kept)));
        }
    }
}
