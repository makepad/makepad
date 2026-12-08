//! The RK3399's two DesignWare USB 3 controllers (DWC3) in xHCI host mode: 0xfe80_0000 (OTG
//! port) and 0xfe90_0000 (host port; the front USB-A socket).
//!
//! A DWC3 is an xHCI host controller (registers from offset 0) plus the core's global registers
//! at 0xc100. Bring-up: check the core id, reset core and PHY interfaces, set the UTMI+ (16-bit)
//! and PIPE interfaces with their suspend features off, select host mode, then halt and reset
//! the xHCI side and power the ports. From there `makepad_os_core::xhci::Controller` runs the
//! USB stack ([`Dwc3::into_xhci`]); [`Hotplug`] is a light connect / disconnect detector for when
//! the full stack does not own the ports (early boot, diagnostics).

use crate::mmio::poll;
use makepad_os_core::drv::{Clock, DmaAlloc, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::xhci::{self, portsc_write, CMD_HCRST, CMD_RUN, PORT_CCS, PORT_CHANGES, PORT_CSC, PORT_PED, PORT_PP, STS_CNR, STS_HCH};

pub const USB3_OTG_BASE: u64 = 0xfe80_0000;
pub const USB3_HOST_BASE: u64 = 0xfe90_0000;

pub mod g {
    pub const GSBUSCFG0: u32 = 0xc100;
    pub const GCTL: u32 = 0xc110;
    pub const GSTS: u32 = 0xc118;
    pub const GSNPSID: u32 = 0xc120;
    pub const GUSB2PHYCFG: u32 = 0xc200;
    pub const GUSB3PIPECTL: u32 = 0xc2c0;
}

pub mod bits {
    pub const GCTL_DSBLCLKGTNG: u32 = 1 << 0;
    pub const GCTL_CORESOFTRESET: u32 = 1 << 11;
    pub const GCTL_PRTCAPDIR_MASK: u32 = 3 << 12;
    pub const GCTL_PRTCAP_HOST: u32 = 1 << 12;
    pub const GCTL_PRTCAP_DEVICE: u32 = 2 << 12;
    pub const GCTL_PRTCAP_OTG: u32 = 3 << 12;
    pub const GUSB2_PHYIF_16: u32 = 1 << 3;
    pub const GUSB2_SUSPHY: u32 = 1 << 6;
    pub const GUSB2_ENBLSLPM: u32 = 1 << 8;
    pub const GUSB2_USBTRDTIM_MASK: u32 = 0xf << 10;
    /// Turnaround time for a 16-bit UTMI+ interface.
    pub const GUSB2_USBTRDTIM_16: u32 = 5 << 10;
    pub const GUSB2_PHYSOFTRST: u32 = 1 << 31;
    pub const GUSB3_SUSPHY: u32 = 1 << 17;
    pub const GUSB3_PHYSOFTRST: u32 = 1 << 31;
}

/// GSNPSID's upper half on a DWC_usb3 core ("U3").
pub const SNPSID_USB3: u32 = 0x5533;

pub mod cap {
    pub const CAPLENGTH: u32 = 0x00;
    pub const HCSPARAMS1: u32 = 0x04;
}

pub mod op {
    pub const USBCMD: u32 = 0x00;
    pub const USBSTS: u32 = 0x04;
    pub const PORTSC: u32 = 0x400;
    pub const PORT_STRIDE: u32 = 0x10;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbError {
    NotDwc3 { snpsid: u32 },
    HaltTimeout,
    ResetTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostInfo {
    pub snpsid: u32,
    /// Core release, e.g. 0x310a for 3.10a.
    pub release: u16,
    pub caplength: u8,
    pub hci_version: u16,
    pub max_slots: u8,
    pub max_ports: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbSpeed {
    Full,
    Low,
    High,
    Super,
    Unknown(u8),
}

impl UsbSpeed {
    pub const fn from_portsc(p: u32) -> Self {
        match (p >> 10) & 0xf {
            1 => UsbSpeed::Full,
            2 => UsbSpeed::Low,
            3 => UsbSpeed::High,
            4 => UsbSpeed::Super,
            s => UsbSpeed::Unknown(s as u8),
        }
    }
}

const MS: u64 = 1_000_000;

pub struct Dwc3<M: Mmio> {
    pub m: M,
    pub info: Option<HostInfo>,
}

impl<M: Mmio> Dwc3<M> {
    pub fn new(m: M) -> Self {
        Self { m, info: None }
    }

    fn rmw(&self, r: u32, f: impl FnOnce(u32) -> u32) {
        let v = self.m.r32(r);
        self.m.w32(r, f(v));
    }

    fn op_base(&self) -> u32 {
        self.m.r32(cap::CAPLENGTH) & 0xff
    }

    pub fn portsc_reg(&self, port: u8) -> u32 {
        self.op_base() + op::PORTSC + op::PORT_STRIDE * u32::from(port)
    }

    /// DWC3 core in host mode, xHCI halted and reset, every port powered.
    pub fn init_host(&mut self, clock: &impl Clock) -> Result<HostInfo, UsbError> {
        let id = self.m.r32(g::GSNPSID);
        if id >> 16 != SNPSID_USB3 {
            return Err(UsbError::NotDwc3 { snpsid: id });
        }
        // Core and PHY interfaces through reset.
        self.rmw(g::GCTL, |v| v | bits::GCTL_CORESOFTRESET);
        self.rmw(g::GUSB3PIPECTL, |v| v | bits::GUSB3_PHYSOFTRST);
        self.rmw(g::GUSB2PHYCFG, |v| v | bits::GUSB2_PHYSOFTRST);
        clock.wait(100 * MS);
        self.rmw(g::GUSB3PIPECTL, |v| v & !bits::GUSB3_PHYSOFTRST);
        self.rmw(g::GUSB2PHYCFG, |v| v & !bits::GUSB2_PHYSOFTRST);
        clock.wait(100 * MS);
        self.rmw(g::GCTL, |v| v & !bits::GCTL_CORESOFTRESET);

        // UTMI+ 16 bit, no PHY suspend, no L1 sleep; PIPE without suspend.
        self.rmw(g::GUSB2PHYCFG, |v| (v & !(bits::GUSB2_SUSPHY | bits::GUSB2_ENBLSLPM | bits::GUSB2_USBTRDTIM_MASK)) | bits::GUSB2_PHYIF_16 | bits::GUSB2_USBTRDTIM_16);
        self.rmw(g::GUSB3PIPECTL, |v| v & !bits::GUSB3_SUSPHY);
        self.rmw(g::GCTL, |v| (v & !(bits::GCTL_PRTCAPDIR_MASK | bits::GCTL_DSBLCLKGTNG)) | bits::GCTL_PRTCAP_HOST);

        let caplen = self.m.r32(cap::CAPLENGTH);
        let p1 = self.m.r32(cap::HCSPARAMS1);
        let info = HostInfo { snpsid: id, release: id as u16, caplength: caplen as u8, hci_version: (caplen >> 16) as u16, max_slots: p1 as u8, max_ports: (p1 >> 24) as u8 };
        let ob = info.caplength as u32;

        // Halt, then reset.
        self.rmw(ob + op::USBCMD, |v| v & !CMD_RUN);
        if !poll(clock, 20 * MS, 100_000, || self.m.r32(ob + op::USBSTS) & STS_HCH != 0) {
            return Err(UsbError::HaltTimeout);
        }
        self.m.w32(ob + op::USBCMD, CMD_HCRST);
        if !poll(clock, 1000 * MS, 1_000_000, || self.m.r32(ob + op::USBCMD) & CMD_HCRST == 0 && self.m.r32(ob + op::USBSTS) & STS_CNR == 0) {
            return Err(UsbError::ResetTimeout);
        }
        for port in 0..info.max_ports {
            let r = self.portsc_reg(port);
            let v = self.m.r32(r);
            if v & PORT_PP == 0 {
                self.m.w32(r, portsc_write(v, PORT_PP, 0));
            }
        }
        // Ports need up to 20 ms after power before a connect shows.
        clock.wait(20 * MS);
        self.info = Some(info);
        Ok(info)
    }

    /// Hands the controller to MakepadOS's USB stack (keyboards, mice, hubs).
    pub fn into_xhci<A: DmaAlloc>(self, dma: &mut A, clock: &impl Clock) -> Result<xhci::Controller<M, A>, HalError> {
        xhci::Controller::start(self.m, dma, clock)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortEvent {
    Connected { port: u8, speed: UsbSpeed },
    Disconnected { port: u8 },
}

/// Connect / disconnect from PORTSC, with the connect-change bit acknowledged.
#[derive(Clone, Debug, Default)]
pub struct Hotplug {
    connected: u32,
}

impl Hotplug {
    pub fn is_connected(&self, port: u8) -> bool {
        self.connected & (1 << port) != 0
    }

    pub fn poll<M: Mmio>(&mut self, d: &Dwc3<M>, out: &mut impl FnMut(PortEvent)) -> usize {
        let ports = d.info.map_or(0, |i| i.max_ports).min(32);
        let mut n = 0;
        for port in 0..ports {
            let r = d.portsc_reg(port);
            let v = d.m.r32(r);
            if v & PORT_CHANGES != 0 {
                d.m.w32(r, portsc_write(v, 0, v & PORT_CHANGES));
            }
            let now = v & PORT_CCS != 0;
            let was = self.is_connected(port);
            // A quick unplug-replug shows as a change with the connection still there.
            if was && (!now || v & PORT_CSC != 0) {
                self.connected &= !(1 << port);
                out(PortEvent::Disconnected { port });
                n += 1;
            }
            if now && (!was || v & PORT_CSC != 0) {
                self.connected |= 1 << port;
                out(PortEvent::Connected { port, speed: UsbSpeed::from_portsc(v) });
                n += 1;
            }
        }
        n
    }
}

/// Whether a PORTSC value shows an enabled port (reset done by the stack).
pub const fn port_enabled(portsc: u32) -> bool {
    portsc & PORT_PED != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::sim::{FakeClock, RegSim};
    use alloc::vec::Vec;

    const CAPLEN: u32 = 0x20;

    /// A DWC3 3.10a with a 2-port xHCI: reset self-clears, halting sets HCH, PORTSC change bits
    /// clear on writing 1 and PED never takes an echoed 1.
    fn dwc3() -> RegSim {
        let s = RegSim::new();
        s.set(g::GSNPSID, 0x5533_310a);
        s.set(cap::CAPLENGTH, 0x0110_0000 | CAPLEN);
        s.set(cap::HCSPARAMS1, 0x0200_0440);
        s.set(CAPLEN + op::USBCMD, CMD_RUN);
        s.on_write(|r, off, v| {
            match off {
                o if o == CAPLEN + op::USBCMD => {
                    r.set(o, v & !CMD_HCRST);
                    r.set(CAPLEN + op::USBSTS, if v & CMD_RUN == 0 { STS_HCH } else { 0 });
                }
                o if (CAPLEN + op::PORTSC..CAPLEN + op::PORTSC + 2 * op::PORT_STRIDE).contains(&o) => {
                    let old = r.get(o);
                    let changes = old & PORT_CHANGES & !(v & PORT_CHANGES);
                    r.set(o, (old & (PORT_CCS | PORT_PED | 0xf << 10)) | changes | (v & PORT_PP));
                }
                _ => return false,
            }
            true
        });
        s
    }

    #[test]
    fn host_mode_bring_up() {
        let s = dwc3();
        let mut d = Dwc3::new(s.clone());
        let clock = FakeClock::default();
        let info = d.init_host(&clock).unwrap();
        assert_eq!(info, HostInfo { snpsid: 0x5533_310a, release: 0x310a, caplength: 0x20, hci_version: 0x0110, max_slots: 0x40, max_ports: 2 });
        assert_eq!(s.get(g::GCTL) & bits::GCTL_PRTCAPDIR_MASK, bits::GCTL_PRTCAP_HOST);
        assert_eq!(s.get(g::GCTL) & bits::GCTL_CORESOFTRESET, 0, "out of reset");
        assert_eq!(s.get(g::GUSB2PHYCFG), bits::GUSB2_PHYIF_16 | bits::GUSB2_USBTRDTIM_16);
        assert_eq!(s.get(g::GUSB3PIPECTL), 0);
        let resets: Vec<u32> = s.writes().into_iter().filter(|w| w.0 == g::GCTL).map(|w| w.1 & bits::GCTL_CORESOFTRESET).collect();
        assert_eq!(&resets[..2], &[bits::GCTL_CORESOFTRESET, 0], "core reset pulsed");
        assert!(s.writes().contains(&(CAPLEN + op::USBCMD, CMD_HCRST)), "xHCI reset");
        assert_eq!((s.get(d.portsc_reg(0)) & PORT_PP, s.get(d.portsc_reg(1)) & PORT_PP), (PORT_PP, PORT_PP), "ports powered");
        assert!(clock.now.get() >= 220 * MS);
    }

    #[test]
    fn hotplug_connect_disconnect_replug() {
        let s = dwc3();
        let mut d = Dwc3::new(s.clone());
        let clock = FakeClock::default();
        d.init_host(&clock).unwrap();
        let mut hp = Hotplug::default();
        let mut ev = Vec::new();
        assert_eq!(hp.poll(&d, &mut |e| ev.push(e)), 0);
        let p1 = d.portsc_reg(1);
        s.set(p1, PORT_PP | PORT_CCS | PORT_CSC | 3 << 10);
        hp.poll(&d, &mut |e| ev.push(e));
        assert_eq!(ev, vec![PortEvent::Connected { port: 1, speed: UsbSpeed::High }]);
        assert_eq!(s.get(p1) & PORT_CSC, 0, "change acknowledged");
        assert!(hp.is_connected(1) && !hp.is_connected(0));
        assert_eq!(s.writes().last().map(|w| w.1 & PORT_PED), Some(0), "PED never echoed");
        ev.clear();
        s.set(p1, PORT_PP | PORT_CCS | PORT_CSC | 4 << 10);
        hp.poll(&d, &mut |e| ev.push(e));
        assert_eq!(ev, vec![PortEvent::Disconnected { port: 1 }, PortEvent::Connected { port: 1, speed: UsbSpeed::Super }], "replug seen as both");
        ev.clear();
        s.set(p1, PORT_PP | PORT_CSC);
        hp.poll(&d, &mut |e| ev.push(e));
        assert_eq!(ev, vec![PortEvent::Disconnected { port: 1 }]);
        assert!(!port_enabled(s.get(p1)));
    }

    #[test]
    fn wrong_core_and_stuck_controller() {
        let clock = FakeClock::default();
        let s = RegSim::new();
        s.set(g::GSNPSID, 0x4f54_300a);
        assert_eq!(Dwc3::new(s).init_host(&clock), Err(UsbError::NotDwc3 { snpsid: 0x4f54_300a }));
        let s = RegSim::new();
        s.set(g::GSNPSID, 0x5533_310a);
        s.set(cap::CAPLENGTH, CAPLEN);
        assert_eq!(Dwc3::new(s.clone()).init_host(&clock), Err(UsbError::HaltTimeout));
        s.set(CAPLEN + op::USBSTS, STS_HCH | STS_CNR);
        assert_eq!(Dwc3::new(s).init_host(&clock), Err(UsbError::ResetTimeout));
    }
}
