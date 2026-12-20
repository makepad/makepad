//! The Bluetooth controller of an Apple Silicon Mac, from its Apple device tree (ADT):
//!
//! - PCIe (M1 to M5 Macs): a `bluetooth` (or `bt-pcie`) node of vendor `0x14e4` under
//!   `/arm-io/apcie*/pci-bridge*/`, beside the Wi-Fi function. Recorded: the root complex's
//!   registers and outbound windows (physical), its PMGR device, the Bluetooth function's PCI
//!   ids and class, its board type (which picks the firmware files), its address, and the DART
//!   (registers and stream id) that maps its DMA.
//! - UART (an H4 controller on an S5L UART): a `bluetooth` (or `bt`) child of `/arm-io/uart*`,
//!   with the UART's registers, its baud rate and the address.
//!
//! Everything is read through [`AdtView`]; addresses are translated through every ancestor's
//! `ranges`, and a value of the wrong size is ignored or refused, never read past.
//! Cost: three walks over the tree, no allocation.
#![forbid(unsafe_code)]

use crate::apple_adt::{AdtError, AdtNode, AdtView, ADT_MAX_DEPTH};
use makepad_os_core::dtb::DtbMemRegion as Region;

pub const BROADCOM_VENDOR_ID: u16 = 0x14E4;
pub const MAX_BOARD_TYPE: usize = 32;
/// Root complex register blocks and outbound windows kept.
pub const MAX_APCIE_REGS: usize = 6;
pub const MAX_PCIE_WINDOWS: usize = 3;

type Path<'a> = [Option<AdtNode<'a>>; ADT_MAX_DEPTH];
type Result<T> = core::result::Result<T, AdtError>;

/// One outbound window of the root complex: PCI bus addresses `pci_base..` appear at `cpu`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcieWindow {
    /// The PCI address space code: 1 I/O, 2 32-bit memory, 3 64-bit memory.
    pub space: u8,
    pub prefetchable: bool,
    pub pci_base: u64,
    pub cpu: Region,
}

/// A short string property kept by value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtName {
    bytes: [u8; MAX_BOARD_TYPE],
    len: u8,
}

impl AdtName {
    fn new(s: &str) -> Option<Self> {
        let mut n = Self::default();
        (s.len() <= MAX_BOARD_TYPE && !s.is_empty()).then(|| {
            n.bytes[..s.len()].copy_from_slice(s.as_bytes());
            n.len = s.len() as u8;
            n
        })
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtPcieBluetooth {
    /// `N` of `/arm-io/apcieN` (0 for a plain `apcie`), and of its `pci-bridgeN`.
    pub port: u8,
    pub bridge: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    /// `class-code`: class, subclass, programming interface.
    pub class_code: Option<u32>,
    board: Option<AdtName>,
    /// `bluetooth-mac-address` / `local-mac-address`, most significant byte first as stored.
    pub bd_addr: Option<[u8; 6]>,
    /// The root complex's `reg` blocks, physical.
    pub apcie_regs: [Option<Region>; MAX_APCIE_REGS],
    pub windows: [Option<PcieWindow>; MAX_PCIE_WINDOWS],
    pub pmgr_dev_id: Option<u32>,
    /// The DART that maps this port's DMA, and the stream id of this function.
    pub dart: Option<Region>,
    pub dart_sid: u32,
}

impl AdtPcieBluetooth {
    /// `brcm,board-type` (or `board-type`, `module-instance`).
    pub fn board_type(&self) -> Option<&str> {
        self.board.as_ref().map(AdtName::as_str)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtUartBluetooth {
    /// `N` of `/arm-io/uartN`.
    pub uart_index: u8,
    pub uart: Region,
    pub baud: Option<u32>,
    pub bd_addr: Option<[u8; 6]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtBluetoothInfo {
    pub pcie: Option<AdtPcieBluetooth>,
    pub uart: Option<AdtUartBluetooth>,
}

fn word(b: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(b.try_into().ok()?))
}
fn number(b: &[u8]) -> Option<u64> {
    match b.len() {
        4 => word(b).map(u64::from),
        8 => Some(u64::from_le_bytes(b.try_into().ok()?)),
        _ => None,
    }
}
fn u32_prop(n: &AdtNode, key: &str) -> Option<u32> {
    word(n.prop(key)?)
}
fn text<'a>(n: &AdtNode<'a>, key: &str) -> Option<&'a str> {
    core::str::from_utf8(n.prop(key)?.split(|&b| b == 0).next()?).ok().filter(|s| !s.is_empty())
}
fn cells(n: &AdtNode, key: &str) -> Result<usize> {
    let v = n.prop(key).map_or(Some(2), word).ok_or(AdtError::InvalidProperty)?;
    if (1..=3).contains(&v) { Ok(v as usize) } else { Err(AdtError::InvalidRange) }
}
fn enabled(n: &AdtNode) -> bool {
    matches!(text(n, "status"), None | Some("okay" | "ok"))
}
/// The number after `prefix` in `name` (`apcie3` -> 3, `apcie` -> 0).
fn suffix(name: &str, prefix: &str) -> Option<u8> {
    let rest = name.strip_prefix(prefix)?;
    if rest.is_empty() { Some(0) } else { rest.parse().ok() }
}
fn mac(n: &AdtNode) -> Option<[u8; 6]> {
    let a: [u8; 6] = ["bluetooth-mac-address", "local-mac-address"].iter().find_map(|k| n.prop(k)?.try_into().ok())?;
    (a != [0; 6] && a != [0xFF; 6]).then_some(a)
}
fn phandle(n: &AdtNode) -> Option<u32> {
    u32_prop(n, "AAPL,phandle").or_else(|| u32_prop(n, "phandle"))
}

/// The `i`th `reg` entry of `n` (an address in its parent's space) as a physical region.
fn reg(n: &AdtNode, path: &Path, i: usize) -> Result<Region> {
    let (a, s) = (n.addr_cells as usize, n.size_cells as usize);
    if !(1..=2).contains(&a) || s > 2 {
        return Err(AdtError::InvalidRange);
    }
    let v = n.prop("reg").ok_or(AdtError::InvalidRange)?;
    let e = v.chunks_exact(4 * (a + s)).nth(i).ok_or(AdtError::InvalidRange)?;
    let r = Region { base: number(&e[..4 * a]).ok_or(AdtError::InvalidRange)?, size: if s == 0 { 0 } else { number(&e[4 * a..]).ok_or(AdtError::InvalidRange)? } };
    translate(r, path, n.depth)
}

/// Moves `r` from the address space of the node at `depth` up to the root's, through the
/// `ranges` of each bus on the way (an empty `ranges` is an identity map).
fn translate(mut r: Region, path: &Path, depth: usize) -> Result<Region> {
    for bus in path[..depth].iter().flatten().rev().filter(|b| b.depth != 0) {
        let ranges = bus.prop("ranges").ok_or(AdtError::InvalidRange)?;
        if ranges.is_empty() {
            continue;
        }
        let (c, p, s) = (cells(bus, "#address-cells")?, bus.addr_cells as usize, cells(bus, "#size-cells")?);
        if c > 2 || !(1..=2).contains(&p) {
            return Err(AdtError::InvalidRange);
        }
        r.base = ranges
            .chunks_exact(4 * (c + p + s))
            .find_map(|e| {
                let (child, parent, len) = (number(&e[..4 * c])?, number(&e[4 * c..4 * (c + p)])?, number(&e[4 * (c + p)..])?);
                let off = r.base.checked_sub(child)?;
                (off.checked_add(r.size)? <= len).then_some(parent.checked_add(off)?)
            })
            .ok_or(AdtError::InvalidRange)?;
    }
    r.base.checked_add(r.size).ok_or(AdtError::InvalidRange)?;
    Ok(r)
}

/// The root complex's outbound windows: PCI `ranges` entries of 3 child cells (`phys.hi`,
/// then the 64-bit PCI address), the parent's address cells and 2 size cells.
fn windows(apcie: &AdtNode, path: &Path) -> Result<[Option<PcieWindow>; MAX_PCIE_WINDOWS]> {
    let mut out = [None; MAX_PCIE_WINDOWS];
    let Some(ranges) = apcie.prop("ranges") else { return Ok(out) };
    let (c, p, s) = (cells(apcie, "#address-cells")?, apcie.addr_cells as usize, cells(apcie, "#size-cells")?);
    if c != 3 || !(1..=2).contains(&p) || s != 2 {
        return Ok(out);
    }
    for (slot, e) in out.iter_mut().zip(ranges.chunks_exact(4 * (c + p + s))) {
        let hi = word(&e[..4]).ok_or(AdtError::InvalidRange)?;
        let pci_base = number(&e[4..12]).ok_or(AdtError::InvalidRange)?;
        let parent = number(&e[12..12 + 4 * p]).ok_or(AdtError::InvalidRange)?;
        let size = number(&e[12 + 4 * p..]).ok_or(AdtError::InvalidRange)?;
        let cpu = translate(Region { base: parent, size }, path, apcie.depth)?;
        *slot = Some(PcieWindow { space: (hi >> 24 & 3) as u8, prefetchable: hi & 1 << 30 != 0, pci_base, cpu });
    }
    Ok(out)
}

fn under_arm_io(path: &Path) -> bool {
    path[1].is_some_and(|n| n.name == "arm-io" && enabled(&n))
}

/// Finds the PCIe and UART Bluetooth controllers. A node that is present but malformed is an
/// error; an absent one is `None`.
pub fn find_bluetooth_hardware(adt: &AdtView) -> Result<AdtBluetoothInfo> {
    let mut info = AdtBluetoothInfo::default();
    let mut err = None;
    adt.walk(|n, path| {
        let r = visit(n, path, &mut info);
        if let Err(e) = r {
            err = Some(e);
        }
        err.is_some()
    });
    if let Some(e) = err {
        return Err(e);
    }
    if let Some(bt) = info.pcie.as_mut() {
        bind_dart(adt, bt)?;
        fill_arm_io_bt_meta(adt, bt);
    }
    Ok(info)
}

/// On M4 (`t8132`), `bluetooth-pcie` under `pci-bridge0` omits `local-mac-address` and
/// `module-instance`; fill them from sibling `/arm-io/bluetooth`, `/arm-io/wlan` and `/chosen`.
fn fill_arm_io_bt_meta(adt: &AdtView, bt: &mut AdtPcieBluetooth) {
    adt.walk(|n, path| {
        if !enabled(n) {
            return false;
        }
        if n.depth == 1 && n.name == "chosen" && bt.bd_addr.is_none() {
            if let Some(a) = n.prop("mac-address-bluetooth0").and_then(|v| <[u8; 6]>::try_from(v).ok()) {
                if a != [0; 6] && a != [0xFF; 6] {
                    bt.bd_addr = Some(a);
                }
            }
        } else if n.depth == 2 && under_arm_io(path) {
            if n.name == "bluetooth" && bt.bd_addr.is_none() {
                bt.bd_addr = mac(n);
            } else if n.name == "wlan" && bt.board.is_none() {
                bt.board = text(n, "module-instance").and_then(AdtName::new);
            }
        }
        false
    });
}

/// The iommu link of the Bluetooth function or its bridge: `iommus = <dart phandle, sid>`.
/// Without one, the port's `dart-apcieN` by name, with the `dart-sid` the nodes name.
fn bind_dart(adt: &AdtView, bt: &mut AdtPcieBluetooth) -> Result<()> {
    let (port, bridge) = (bt.port, bt.bridge);
    let mut link = None;
    let mut sid_prop = None;
    adt.walk(|n, path| {
        let here = n.depth == 4 && path[2].is_some_and(|a| suffix(a.name, "apcie") == Some(port)) && path[3].is_some_and(|b| suffix(b.name, "pci-bridge") == Some(bridge));
        let bridge_node = n.depth == 3 && path[2].is_some_and(|a| suffix(a.name, "apcie") == Some(port)) && suffix(n.name, "pci-bridge") == Some(bridge);
        if (here && is_bt_pcie(n)) || bridge_node {
            if let Some(v) = n.prop("iommus").filter(|v| v.len() == 8) {
                link = link.or(Some((word(&v[..4]).unwrap_or(0), word(&v[4..]).unwrap_or(0))));
            }
            sid_prop = sid_prop.or(u32_prop(n, "dart-sid"));
        }
        false
    });
    let mut err = None;
    adt.walk(|n, path| {
        if n.depth != 2 || !under_arm_io(path) || !enabled(n) || !n.name.starts_with("dart-") {
            return false;
        }
        let by_link = link.map(|(h, sid)| (Some(h) == phandle(n)).then_some(sid)).unwrap_or_else(|| (suffix(n.name, "dart-apcie") == Some(port)).then_some(sid_prop.unwrap_or(0)));
        if let Some(sid) = by_link {
            match reg(n, path, 0) {
                Ok(r) if sid <= u32::from(u8::MAX) => (bt.dart, bt.dart_sid) = (Some(r), sid),
                Ok(_) => err = Some(AdtError::InvalidRange),
                Err(e) => err = Some(e),
            }
            return true;
        }
        false
    });
    err.map_or(Ok(()), Err)
}

fn is_bt_pcie(n: &AdtNode) -> bool {
    if !(n.name.starts_with("bluetooth") || n.name.starts_with("bt-pcie")) {
        return false;
    }
    if u32_prop(n, "vendor-id") == Some(u32::from(BROADCOM_VENDOR_ID)) {
        return true;
    }
    // M4 (`t8132`) ADT uses `bluetooth-pcie` with `compatible = "wlan-pcie,bcm..."` and no PCI IDs.
    n.prop("compatible").is_some_and(|v| v.split(|&b| b == 0).any(|c| c.starts_with(b"wlan-pcie,bcm")))
}

fn visit(n: &AdtNode, path: &Path, info: &mut AdtBluetoothInfo) -> Result<()> {
    if n.depth < 3 || !under_arm_io(path) || !enabled(n) {
        return Ok(());
    }
    let parent = path[n.depth - 1].ok_or(AdtError::InvalidRange)?;
    let host = path[2].ok_or(AdtError::InvalidRange)?;
    if n.depth == 4 && info.pcie.is_none() && is_bt_pcie(n) {
        let (Some(port), Some(bridge)) = (suffix(host.name, "apcie"), suffix(parent.name, "pci-bridge")) else { return Ok(()) };
        let device_id = match u32_prop(n, "device-id") {
            Some(d) => u16::try_from(d).map_err(|_| AdtError::InvalidProperty)?,
            None => 0,
        };
        let board = ["brcm,board-type", "board-type", "module-instance"].iter().find_map(|k| text(n, k).or_else(|| text(&parent, k))).and_then(AdtName::new);
        let mut apcie_regs = [None; MAX_APCIE_REGS];
        let entries = host.prop("reg").map_or(0, |v| v.len() / (4 * (host.addr_cells + host.size_cells).max(1) as usize));
        for (i, slot) in apcie_regs.iter_mut().enumerate().take(entries) {
            *slot = Some(reg(&host, path, i)?).filter(|r| r.size != 0);
        }
        info.pcie = Some(AdtPcieBluetooth {
            port,
            bridge,
            vendor_id: BROADCOM_VENDOR_ID,
            device_id,
            class_code: u32_prop(n, "class-code"),
            board,
            bd_addr: mac(n),
            apcie_regs,
            windows: windows(&host, path)?,
            pmgr_dev_id: u32_prop(&host, "pmgr-dev-id").or_else(|| word(host.prop("clock-gates")?.get(..4)?)),
            dart: None,
            dart_sid: 0,
        });
    } else if n.depth == 3 && info.uart.is_none() && (n.name.starts_with("bluetooth") || n.name == "bt") {
        let Some(uart_index) = suffix(parent.name, "uart") else { return Ok(()) };
        info.uart = Some(AdtUartBluetooth {
            uart_index,
            uart: reg(&parent, path, 0)?,
            baud: u32_prop(n, "baud-rate").or_else(|| u32_prop(n, "current-speed")),
            bd_addr: mac(n),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn node(name: &str, props: &[(&str, Vec<u8>)], children: &[Vec<u8>]) -> Vec<u8> {
        let mut out = ((props.len() + 1) as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&(children.len() as u32).to_le_bytes());
        let name = [name.as_bytes(), &[0]].concat();
        for (key, value) in core::iter::once(("name", &name)).chain(props.iter().map(|(k, v)| (*k, v))) {
            let mut k = [0; 32];
            k[..key.len()].copy_from_slice(key.as_bytes());
            out.extend_from_slice(&k);
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(value);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        children.iter().for_each(|c| out.extend_from_slice(c));
        out
    }
    fn words(ws: &[u32]) -> Vec<u8> {
        ws.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    fn q(v: u64) -> [u32; 2] {
        [v as u32, (v >> 32) as u32]
    }
    fn s(v: &str) -> Vec<u8> {
        [v.as_bytes(), &[0]].concat()
    }

    /// `/arm-io` maps its children's 0-based addresses to physical 0x2_0000_0000.
    fn arm_io(children: &[Vec<u8>]) -> Vec<u8> {
        let ranges = words(&[q(0), q(0x2_0000_0000), q(0x10_0000_0000)].concat());
        let io = node("arm-io", &[("#address-cells", words(&[2])), ("#size-cells", words(&[2])), ("ranges", ranges), ("compatible", s("arm-io,t8132"))], children);
        node("device-tree", &[("#address-cells", words(&[2])), ("#size-cells", words(&[2])), ("target-type", s("J773gAP"))], &[io])
    }

    #[test]
    fn apple_pcie_adt_extracts_m4_t8132_bcm4388_pcie_dart_mac_and_uart_fallback() {
        // The Mac mini M4: BCM4388 Wi-Fi (fn 0) and Bluetooth (fn 1) behind apcie0/pci-bridge1.
        let mac = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let bt = node("bluetooth", &[("vendor-id", words(&[0x14E4])), ("device-id", words(&[0x5F72])), ("class-code", words(&[0x0D1100])), ("brcm,board-type", s("apple,j773-bt")), ("bluetooth-mac-address", mac.to_vec()), ("iommus", words(&[0x77, 2]))], &[]);
        let wlan = node("wlan", &[("vendor-id", words(&[0x14E4])), ("device-id", words(&[0x4434]))], &[]);
        let bridge0 = node("pci-bridge0", &[("#address-cells", words(&[3])), ("#size-cells", words(&[2]))], &[]);
        let bridge1 = node("pci-bridge1", &[("#address-cells", words(&[3])), ("#size-cells", words(&[2]))], &[wlan, bt]);
        let apcie_reg = words(&[q(0x9000_0000), q(0x100_0000), q(0x9400_0000), q(0x4000), q(0x9600_0000), q(0)].concat());
        // A 32-bit non-prefetchable and a 64-bit prefetchable outbound window.
        let ranges = words(&[&[0x0200_0000][..], &q(0xC000_0000), &q(0xC000_0000), &q(0x1000_0000), &[0x4300_0000], &q(0x4_0000_0000), &q(0x4_0000_0000), &q(0x2000_0000)].concat());
        let apcie0 = node("apcie0", &[("reg", apcie_reg), ("#address-cells", words(&[3])), ("#size-cells", words(&[2])), ("ranges", ranges), ("pmgr-dev-id", words(&[0x15A]))], &[bridge0, bridge1]);
        let dart_usb = node("dart-usb0", &[("reg", words(&[q(0x8800_0000), q(0x4000)].concat())), ("AAPL,phandle", words(&[0x66]))], &[]);
        let dart = node("dart-apcie0", &[("reg", words(&[q(0x9300_0000), q(0x4000)].concat())), ("AAPL,phandle", words(&[0x77]))], &[]);
        let uart = node("uart0", &[("reg", words(&[q(0x3520_0000), q(0x4000)].concat()))], &[]);
        let m4 = arm_io(&[uart, dart_usb, apcie0, dart]);
        let adt = AdtView::parse(&m4).unwrap();
        let info = find_bluetooth_hardware(&adt).unwrap();
        assert_eq!(info.uart, None, "the debug UART has no Bluetooth child");
        let p = info.pcie.expect("the PCIe Bluetooth function");
        assert_eq!((p.port, p.bridge, p.vendor_id, p.device_id, p.class_code), (0, 1, 0x14E4, 0x5F72, Some(0x0D1100)));
        assert_eq!((p.board_type(), p.bd_addr, p.pmgr_dev_id), (Some("apple,j773-bt"), Some(mac), Some(0x15A)));
        let phys = |base, size| Some(Region { base, size });
        assert_eq!(p.apcie_regs[..4], [phys(0x2_9000_0000, 0x100_0000), phys(0x2_9400_0000, 0x4000), None, None], "translated through /arm-io; a zero-size block dropped");
        assert_eq!(p.windows[0], Some(PcieWindow { space: 2, prefetchable: false, pci_base: 0xC000_0000, cpu: Region { base: 0x2_C000_0000, size: 0x1000_0000 } }));
        assert_eq!(p.windows[1].map(|w| (w.space, w.prefetchable, w.cpu.base)), Some((3, true, 0x6_0000_0000)));
        assert_eq!((p.dart, p.dart_sid), (phys(0x2_9300_0000, 0x4000), 2), "the iommus phandle picks dart-apcie0, not dart-usb0");

        // Without `iommus`: the port's DART by name, the stream id from `dart-sid`.
        let bt = node("bluetooth", &[("vendor-id", words(&[0x14E4])), ("device-id", words(&[0x5F72])), ("dart-sid", words(&[5]))], &[]);
        let bridge = node("pci-bridge2", &[], &[bt]);
        let apcie1 = node("apcie1", &[("reg", words(&[q(0xA000_0000), q(0x1000)].concat()))], &[bridge]);
        let dart0 = node("dart-apcie0", &[("reg", words(&[q(0x9300_0000), q(0x4000)].concat()))], &[]);
        let dart1 = node("dart-apcie1", &[("reg", words(&[q(0xA300_0000), q(0x4000)].concat()))], &[]);
        let named = arm_io(&[dart0, apcie1, dart1]);
        let p = find_bluetooth_hardware(&AdtView::parse(&named).unwrap()).unwrap().pcie.unwrap();
        assert_eq!((p.port, p.bridge, p.board_type(), p.bd_addr, p.windows[0]), (1, 2, None, None, None));
        assert_eq!((p.dart, p.dart_sid), (phys(0x2_A300_0000, 0x4000), 5));

        // A UART H4 controller and no PCIe one; a Broadcom Wi-Fi-only bridge is not Bluetooth.
        let wifi_only = node("pci-bridge0", &[], &[node("wlan", &[("vendor-id", words(&[0x14E4])), ("device-id", words(&[0x4434]))], &[])]);
        let apcie = node("apcie", &[("reg", words(&[q(0x9000_0000), q(0x1000)].concat()))], &[wifi_only]);
        let h4 = node("bluetooth", &[("baud-rate", words(&[3_000_000])), ("local-mac-address", mac.to_vec())], &[]);
        let uart2 = node("uart2", &[("reg", words(&[q(0x3528_0000), q(0x4000)].concat()))], &[h4]);
        let uart_adt = arm_io(&[apcie, uart2]);
        let info = find_bluetooth_hardware(&AdtView::parse(&uart_adt).unwrap()).unwrap();
        assert_eq!(info.pcie, None);
        assert_eq!(info.uart, Some(AdtUartBluetooth { uart_index: 2, uart: Region { base: 0x2_3528_0000, size: 0x4000 }, baud: Some(3_000_000), bd_addr: Some(mac) }));

        // A Bluetooth node whose UART lies outside every /arm-io range is refused, not guessed.
        let lost = node("uart1", &[("reg", words(&[q(0x10_0000_0000), q(0x4000)].concat()))], &[node("bt", &[], &[])]);
        assert_eq!(find_bluetooth_hardware(&AdtView::parse(&arm_io(&[lost])).unwrap()), Err(AdtError::InvalidRange));
    }
}
