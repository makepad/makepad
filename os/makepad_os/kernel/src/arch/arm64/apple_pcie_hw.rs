//! The internal PCIe of the Apple bring-up (`apple,pcie` in the FDT): the root complex and its
//! ports through `apple_pcie`, each port's DART, then the functions found behind them:
//!
//! * Broadcom BCM57762 (the M4 Mac mini's 1 GbE) and Realtek RTL8127 / RTL8126 (10 / 5 GbE):
//!   started polled, each answering ARP and ping on a link-local address made from its MAC
//!   (169.254.x.y, logged), so a cable and `ping` prove the receive and transmit paths;
//! * xHCI controllers (the ASMedia ASM3142 USB-A ports): started and pumped like the USB-C
//!   hosts.
//!
//! Every function gets a DART stream of its own (1, 2, ... per DART: stream 0 is the default
//! of every requester without an entry). No MSI is routed (`msi_count = 0`): everything is
//! polled from the boot loop. A function that fails stays detached; the others carry on.
//!
//! Cost per tick: each NIC's receive ring drained (at most `FRAMES_PER_TICK` frames), each
//! xHCI's event ring drained; once a second, each DART's fault status.
use super::apple_dma::{AppleDma, AppleDmaBuf};
use super::apple_hw::{pmgr_power_on, Regs, TimerClock};
use super::apple_usb_host::{describe, XhciHost};
use alloc::{format, string::String, vec::Vec};
use apple_bcm57762::{Bcm57762, PCI_DEV_BCM57762, PCI_VENDOR_BROADCOM};
use apple_dart::{Dart, DartGen};
use apple_pcie::{ApplePciDmaAlloc, ApplePciDmaBuf, ApplePcie, PcieConfig, PciePlatform, PcieRange, PortState, SharedDart};
use core::fmt::Write;
use makepad_os_core::dtb::DtbView;
use makepad_os_core::net_proto::{auto_reply, parse_frame, Endpoint, NetDevice};
use makepad_os_core::pci::PCI_BAR_UNASSIGNED;
use makepad_os_core::r8125::{self, PCI_DEV_RTL8126, PCI_DEV_RTL8127};

const PCI_VENDOR_REALTEK: u16 = 0x10ec;
const FRAMES_PER_TICK: usize = 32;
const MAX_PORTS: u8 = 8;
const MAX_RANGES: usize = 8;

/// The DART generation of a SoC: M1 (t8103) has T8020's, the M1 Pro/Max/Ultra (t600x) T6000's,
/// everything since T8110's.
pub fn dart_gen(chip: u16) -> DartGen {
    match chip {
        0x8103 => DartGen::T8020,
        0x6000..=0x6002 => DartGen::T6000,
        _ => DartGen::T8110,
    }
}

type PDart = SharedDart<Dart<Regs, AppleDma, TimerClock>>;
type PDma = ApplePciDmaAlloc<PDart, AppleDma>;
type PBuf = ApplePciDmaBuf<AppleDmaBuf>;

enum Chip {
    Bcm(Bcm57762<Regs, PBuf>),
    Rtl(r8125::Nic<Regs, PBuf>),
}

struct Nic {
    ep: usize,
    chip: Chip,
    dma: PDma,
    local: Endpoint,
    ident: u16,
    rx: u64,
    replies: u64,
}

impl Nic {
    fn dev(&mut self) -> &mut dyn NetDevice {
        match &mut self.chip {
            Chip::Bcm(n) => n,
            Chip::Rtl(n) => n,
        }
    }
    fn name(&self) -> &'static str {
        match self.chip {
            Chip::Bcm(_) => "BCM57762",
            Chip::Rtl(_) => "RTL8127",
        }
    }
    /// Answers ARP and ping for its link-local address.
    fn poll(&mut self) {
        let (mut frame, mut out) = ([0u8; 1536], [0u8; 1536]);
        for _ in 0..FRAMES_PER_TICK {
            let Some(n) = self.dev().recv(&mut frame) else { break };
            self.rx += 1;
            let Ok(packet) = parse_frame(&frame[..n.min(frame.len())]) else { continue };
            if let Some(m) = auto_reply(&self.local, &packet, self.ident, &mut out) {
                self.ident = self.ident.wrapping_add(1);
                if self.dev().send(&out[..m]) {
                    self.replies += 1;
                }
            }
        }
    }
    fn stop(&mut self) {
        match &mut self.chip {
            Chip::Bcm(n) => n.stop(&TimerClock),
            Chip::Rtl(n) => n.stop(&TimerClock),
        }
    }
}

struct Platform {
    macs: Vec<(u8, [u8; 6])>,
}
impl PciePlatform for Platform {
    fn adt_mac_for_port(&self, port: u8) -> Option<[u8; 6]> {
        self.macs.iter().find(|m| m.0 == port).map(|m| m.1)
    }
}

pub struct PcieHw {
    pcie: ApplePcie<Regs, TimerClock>,
    nics: Vec<Nic>,
    xhcis: Vec<(usize, XhciHost<Regs, PDma>)>,
    links: usize,
    ports: usize,
    errors: Vec<String>,
}

fn map_bar(pcie: &ApplePcie<Regs, TimerClock>, ep: usize, bar: usize) -> Result<Regs, &'static str> {
    let b = pcie.endpoints()[ep].bars[bar];
    if b.size == 0 || b.flags & PCI_BAR_UNASSIGNED != 0 {
        return Err("BAR not assigned");
    }
    Regs::map(b.cpu_phys, u32::try_from(b.size).map_err(|_| "BAR larger than 4 GiB")?)
}

impl PcieHw {
    pub fn probe(dtb: &DtbView, chip: u16, log: &mut dyn Write) -> Result<Self, String> {
        let n = dtb.find_by_compatible("apple,pcie").filter(|n| n.is_enabled()).ok_or("no PCIe node")?;
        if let Some(ps) = n.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()) {
            pmgr_power_on(ps).map_err(|e| format!("power: {e}"))?;
        }
        let (ecam_base, ecam_len) = n.reg_by_name("ecam").ok_or("no ECAM")?;
        let (rc_base, rc_len) = n.reg_by_name("rc").ok_or("no root-complex registers")?;
        let window = |len: u64| u32::try_from(len).map_err(|_| String::from("register window too large"));
        let ecam = Regs::map(ecam_base, window(ecam_len)?)?;
        let rc = Regs::map(rc_base, window(rc_len)?)?;
        let mut ports = Vec::new();
        let mut darts: Vec<(u8, PDart, u16)> = Vec::new();
        for i in 0..MAX_PORTS {
            let Some((base, len)) = n.reg_by_name(&format!("port{i}")) else { continue };
            ports.push((i, Regs::map(base, window(len)?)?));
            let Some((base, len)) = n.reg_by_name(&format!("dart{i}")) else { continue };
            match Dart::new(Regs::map(base, window(len.min(0x10000))?)?, AppleDma, TimerClock, dart_gen(chip)) {
                Ok(d) => darts.push((i, SharedDart::new(d), 1)),
                Err(e) => {
                    let _ = writeln!(log, "[pcie] port {i} DART: {e:?}");
                }
            }
        }
        let mut ranges = [None; MAX_RANGES];
        let count = n.prop("ranges").map_or(0, |p| PcieRange::parse_fdt_ranges(p.value, &mut ranges));
        let ranges: Vec<PcieRange> = ranges[..count.min(MAX_RANGES)].iter().flatten().copied().collect();
        let mut macs = Vec::new();
        if let Some(p) = n.prop("apple,port-macs") {
            for r in p.value.chunks_exact(8) {
                macs.push((r[0], [r[2], r[3], r[4], r[5], r[6], r[7]]));
            }
        }
        let cfg = PcieConfig {
            bus_end: ((ecam_len >> 20).clamp(1, 256) - 1) as u8,
            ecam_len,
            msi_count: 0,
            ..PcieConfig::default()
        };
        let port_count = ports.len();
        let pcie = ApplePcie::probe(cfg, ecam, rc, ports, &ranges, &mut Platform { macs }, TimerClock).map_err(|e| format!("root complex: {e:?}"))?;
        let mut hw = Self { pcie, nics: Vec::new(), xhcis: Vec::new(), links: 0, ports: port_count, errors: Vec::new() };
        for i in 0..MAX_PORTS {
            if let PortState::LinkUp { secondary_bus, pre_trained, .. } = hw.pcie.port_state(i) {
                hw.links += 1;
                let _ = writeln!(log, "[pcie] port {i} link up, bus {secondary_bus}{}", if pre_trained { " (firmware trained)" } else { "" });
            }
        }
        for ep in 0..hw.pcie.endpoints().len() {
            let e = hw.pcie.endpoints()[ep];
            let (vendor, device) = (e.desc.vendor_id, e.desc.device_id);
            let _ = writeln!(log, "[pcie] {:?} {vendor:04x}:{device:04x} class {:02x}{:02x}{:02x}", e.desc.addr, e.desc.class, e.desc.subclass, e.desc.prog_if);
            let kind = match (vendor, device, e.desc.class, e.desc.subclass, e.desc.prog_if) {
                (PCI_VENDOR_BROADCOM, PCI_DEV_BCM57762, ..) => 0,
                (PCI_VENDOR_REALTEK, PCI_DEV_RTL8127 | PCI_DEV_RTL8126, ..) => 1,
                (_, _, 0x0c, 0x03, 0x30) => 2,
                _ => continue,
            };
            let Some(slot) = darts.iter_mut().find(|d| d.0 == e.port_index) else {
                hw.errors.push(format!("{vendor:04x}:{device:04x} has no DART"));
                continue;
            };
            let sid = slot.2;
            slot.2 += 1;
            let dma = match hw.pcie.attach_dma(ep, slot.1.clone(), AppleDma, sid) {
                Ok(d) => d,
                Err(err) => {
                    hw.errors.push(format!("{vendor:04x}:{device:04x} DMA: {err:?}"));
                    continue;
                }
            };
            if let Err(err) = hw.start(ep, kind, dma, log) {
                let _ = writeln!(log, "[pcie] {vendor:04x}:{device:04x}: {err}");
                hw.errors.push(err);
                hw.pcie.detach_endpoint(ep);
            }
        }
        Ok(hw)
    }

    fn start(&mut self, ep: usize, kind: u8, mut dma: PDma, log: &mut dyn Write) -> Result<(), String> {
        let adt_mac = self.pcie.endpoints()[ep].adt_mac;
        let chip = match kind {
            0 => Chip::Bcm(Bcm57762::start(map_bar(&self.pcie, ep, 0)?, &mut dma, &TimerClock, adt_mac).map_err(|e| format!("BCM57762: {e:?}"))?),
            1 => Chip::Rtl(r8125::Nic::start_with_mac(map_bar(&self.pcie, ep, 2)?, &mut dma, &TimerClock, adt_mac).map_err(|e| format!("RTL8127: {e:?}"))?),
            _ => {
                let host = XhciHost::start(map_bar(&self.pcie, ep, 0)?, dma, 16 + ep as u8).map_err(|e| format!("xHCI: {e:?}"))?;
                let _ = writeln!(log, "[pcie] xHCI up");
                self.xhcis.push((ep, host));
                return Ok(());
            }
        };
        let mut nic = Nic { ep, chip, dma, local: Endpoint::new([0; 6], [0; 4], 0), ident: 1, rx: 0, replies: 0 };
        let mac = nic.dev().mac();
        // Link-local, never .0 or .255 in the third byte.
        nic.local = Endpoint::new(mac, [169, 254, 1 + mac[4] % 254, mac[5]], 0);
        let ip = nic.local.ip;
        let _ = writeln!(
            log,
            "[eth] {} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} answers ping at {}.{}.{}.{}",
            nic.name(), mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], ip[0], ip[1], ip[2], ip[3]
        );
        self.nics.push(nic);
        Ok(())
    }

    /// One tick: receive rings and xHCI event rings. `check_faults` (once a second) also reads
    /// each DART's fault status and refreshes the BCM57762's link; a faulting function stops.
    pub fn poll(&mut self, check_faults: bool, log: &mut dyn Write) {
        let mut i = 0;
        while i < self.nics.len() {
            let nic = &mut self.nics[i];
            if check_faults {
                if let Chip::Bcm(n) = &mut nic.chip {
                    n.poll_link(&TimerClock);
                }
                if let Some(f) = nic.dma.take_fault() {
                    let _ = writeln!(log, "[eth] {} stopped: DART fault {f:?}", nic.name());
                    let mut nic = self.nics.remove(i);
                    nic.stop();
                    self.pcie.detach_endpoint(nic.ep);
                    self.errors.push(format!("{} DART fault", nic.name()));
                    continue;
                }
            }
            nic.poll();
            i += 1;
        }
        let mut i = 0;
        while i < self.xhcis.len() {
            let fault = if check_faults { self.xhcis[i].1.dma.take_fault() } else { None };
            if self.xhcis[i].1.poll() && fault.is_none() {
                i += 1;
                continue;
            }
            let (ep, host) = self.xhcis.remove(i);
            let _ = writeln!(log, "[pcie] xHCI stopped{}", fault.map(|f| format!(": DART fault {f:?}")).unwrap_or_default());
            let (_, quiet) = host.stop();
            if quiet {
                self.pcie.detach_endpoint(ep);
            }
        }
    }

    /// The dashboard line.
    pub fn status(&mut self) -> String {
        let mut text = format!("PCIe {}/{} links", self.links, self.ports);
        for nic in &mut self.nics {
            let link = nic.dev().link();
            let ip = nic.local.ip;
            let state = if link.up { format!("{} Mb/s", link.speed_mbps) } else { String::from("no link") };
            text += &format!("  {} {state} {}.{}.{}.{} rx {} re {}", nic.name(), ip[0], ip[1], ip[2], ip[3], nic.rx, nic.replies);
        }
        for (_, x) in &self.xhcis {
            text += &format!("  xHCI {}", describe(&x.summary(), x.input_events));
        }
        if let Some(e) = self.errors.last() {
            text += &format!("  ({} failed: {e})", self.errors.len());
        }
        text
    }

    /// Stops every NIC (no more DMA), then every xHCI, then turns bus mastering off.
    pub fn quiesce_net(&mut self) {
        for mut nic in self.nics.drain(..) {
            nic.stop();
            self.pcie.detach_endpoint(nic.ep);
        }
    }
    pub fn quiesce_usb(&mut self) {
        for (ep, host) in self.xhcis.drain(..) {
            let _ = host.stop();
            self.pcie.detach_endpoint(ep);
        }
    }
}
