//! The mock xHCI controller of the `makepad-kvm` monitor (`--mock-xhci`), as the kernel's USB
//! driver sees one on the PCIe bus: a function of class `0C:03:30` at 00:04.0 with a 64-bit
//! BAR0 (capability, operational, runtime and doorbell registers, the extended capabilities
//! and the MSI-X table), owned by its firmware until the kernel asks for it.
//!
//! Behind it hangs what a desk has: one external USB 3 hub, which a controller sees as two
//! hubs (its high-speed half on USB 2 root port 1, its SuperSpeed half on USB 3 root port 3),
//! with a low-speed boot keyboard and a full-speed boot mouse on the high-speed half.
//!
//! The bare-metal gate plays input through it. The kernel's self-test asks for a phase of the
//! script by writing its number to a register past everything a controller has
//! (`makepad_os_core::xhci::mock_gate`), and the mock does the steps in order: a report goes
//! out when its device's interrupt transfer is queued, and a plug event or a controller error
//! happens only once the driver has taken every report before it, so no step depends on time.
//!
//! - phase 1: key A down and up, six keys down at once, a roll-over report, the six again,
//!   all up, a pointer motion, the left button down and up, then Shift+G held while the whole
//!   hub is unplugged;
//! - phase 2: the hub is plugged in again and key H goes down and up;
//! - phase 3: Ctrl+C held while the controller reports a host system error and stops.
//!
//! It is also a witness: whatever the driver does that a controller would not take is kept as
//! a fault, and every write into guest memory is counted, apart when the controller is halted
//! or cannot master the bus. The monitor prints both when it ends, and either fails the run.
//!
//! The model (`MockXhci`) is plain data and runs on any host, where its tests drive it with
//! the kernel's driver logic (`makepad_os_core::xhci`). `MockUsb` puts it behind a lock in the
//! monitor and raises its messages with `KVM_SIGNAL_MSI`.
//!
//! What it leaves out: isochronous and bulk endpoints, streams, more than one interrupter,
//! port suspend and the power management of links.

// On a host that cannot run the monitor only the tests use the model.
#![cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]

use crate::mock_nvme::{access_dwords, PciFunction};
use crate::mock_r8125::{GuestMem, MsiSink};
use makepad_os_core::usb::{SetupPacket, UsbSpeed, DESC_CONFIG, DESC_DEVICE, PORT_CHANGE_CONNECTION, PORT_CHANGE_RESET, PORT_FEAT_BH_RESET, PORT_FEAT_POWER, PORT_FEAT_RESET};
use makepad_os_core::xhci::mock_gate::{MAGIC, PCI_DEVICE, PCI_VENDOR, PHASE_HOST_ERROR, PHASE_INPUT_THEN_UNPLUG, PHASE_REPLUG, REG_SCRIPT, REG_SCRIPT_LEFT, REG_SLOTS_IN_USE};
use makepad_os_core::xhci::{trb, Trb, CMD_HCRST, CMD_INTE, CMD_RUN, PORT_CCS, PORT_CHANGES, PORT_CSC, PORT_PED, PORT_PP, PORT_PR, PORT_PRC, PORT_WPR, PORT_WRC, STS_EINT, STS_HCH, STS_HSE, STS_PCD};
use std::collections::VecDeque;

/// Where the controller sits: bus 0, device 4, function 0.
pub const DEVFN: (u8, u8, u8) = (0, 4, 0);
pub const BAR0_PHYS: u64 = 0xC803_0000;
pub const BAR0_LEN: u64 = 0x1_0000;
/// The MSI-X table's offset in BAR0.
const MSIX_AT: u32 = 0x2000;
const CFG_ID: u32 = (PCI_DEVICE as u32) << 16 | PCI_VENDOR as u32;
const CFG_CLASS_REV: u32 = 0x0C03_3001;

const SLOTS: u32 = 16;
const SCRATCHPADS: u32 = 2;
const OP: u32 = 0x20;
const PORTS: u32 = OP + 0x400;
const RT: u32 = 0x600;
const IR: u32 = RT + 0x20;
const DB: u32 = 0x800;
const XECP: u32 = 0x900;
/// "USB " in a supported-protocol capability.
const USB_NAME: u32 = 0x2042_5355;
/// The firmware lets go this long after it is asked.
const FIRMWARE_RELEASE_NS: u64 = 5_000_000;

const EXT_CAP_LEGACY: u32 = 1;
const EXT_CAP_PROTOCOL: u32 = 2;
const LEGACY_BIOS_OWNED: u32 = 1 << 16;
const LEGACY_OS_OWNED: u32 = 1 << 24;
const LEGACY_SMI_ENABLES: u32 = 1 << 0 | 1 << 4 | 1 << 13 | 1 << 14 | 1 << 15;
const LEGACY_SMI_EVENTS: u32 = 7 << 29;
const IMAN_IP: u32 = 1 << 0;
const IMAN_IE: u32 = 1 << 1;
const ERDP_EHB: u64 = 1 << 3;

const TRB_TOGGLE: u32 = 1 << 1;
const TRB_ISP: u32 = 1 << 2;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_DIR_IN: u32 = 1 << 16;

const CC_SUCCESS: u8 = 1;
const CC_TRANSACTION: u8 = 4;
const CC_TRB: u8 = 5;
const CC_STALL: u8 = 6;
const CC_NO_SLOTS: u8 = 9;
const CC_SLOT_NOT_ENABLED: u8 = 11;
const CC_SHORT_PACKET: u8 = 13;
const CC_CONTEXT_STATE: u8 = 19;

const EP_CONTROL: u32 = 4;
const EP_INTERRUPT_IN: u32 = 7;
const EP_OFF: u8 = 0;
const EP_RUN: u8 = 1;
const EP_HALT: u8 = 2;
const EP_STOP: u8 = 3;

// The devices, by their place in `MockXhci::devs`, and the root ports the hub's halves use.
const HUB2: usize = 0;
const KEYBOARD: usize = 1;
const MOUSE: usize = 2;
const HUB3: usize = 3;
const HUB2_ROOT: usize = 0;
const HUB3_ROOT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Keyboard,
    Mouse,
    Hub,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Nowhere,
    Root(u8),
    Hub(usize, u8),
}

#[derive(Clone, Copy, Default)]
struct HubPort {
    dev: Option<usize>,
    powered: bool,
    connected: bool,
    enabled: bool,
    change: u16,
}

struct UsbDev {
    kind: Kind,
    speed: UsbSpeed,
    at: Place,
    /// The slot the controller addressed it in (0: none).
    slot: u8,
    configured: u8,
    reports: VecDeque<Vec<u8>>,
    ports: Vec<HubPort>,
}

impl UsbDev {
    fn new(kind: Kind, speed: UsbSpeed, at: Place, ports: usize) -> Self {
        Self { kind, speed, at, slot: 0, configured: 0, reports: VecDeque::new(), ports: vec![HubPort::default(); ports] }
    }

    fn packet0(&self) -> u8 {
        match self.speed {
            UsbSpeed::Low => 8,
            UsbSpeed::Full | UsbSpeed::High => 64,
            _ => 9,
        }
    }

    fn device_descriptor(&self) -> Vec<u8> {
        let bcd: u16 = if self.speed.is_super() { 0x0300 } else { 0x0200 };
        let class = if self.kind == Kind::Hub { 9 } else { 0 };
        vec![18, 1, bcd as u8, (bcd >> 8) as u8, class, 0, 0, self.packet0(), 0x34, 0x12, self.kind as u8 + 1, 0, 0, 1, 0, 0, 0, 1]
    }

    fn config_descriptor(&self) -> Vec<u8> {
        let interval = if matches!(self.speed, UsbSpeed::Low | UsbSpeed::Full) { 10 } else { 4 };
        let mut body = match self.kind {
            Kind::Keyboard => vec![9, 4, 0, 0, 1, 3, 1, 1, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, 7, 5, 0x81, 3, 8, 0, interval],
            Kind::Mouse => vec![9, 4, 0, 0, 1, 3, 1, 2, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 52, 0, 7, 5, 0x81, 3, 4, 0, interval],
            Kind::Hub => vec![9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 2, 0, 12],
        };
        if self.speed.is_super() {
            body.extend([6, 0x30, 0, 0, 8, 0]); // the endpoint companion
        }
        let total = 9 + body.len();
        let mut d = vec![9, 2, total as u8, (total >> 8) as u8, 1, 1, 0, 0xA0, 50];
        d.extend(body);
        d
    }

    fn hub_descriptor(&self) -> Vec<u8> {
        let ports = self.ports.len() as u8;
        if self.speed.is_super() {
            vec![12, 0x2A, ports, 0, 0, 10, 0, 0, 0, 0, 0, 0]
        } else {
            vec![9, 0x29, ports, 0x29, 0, 50, 100, 0, 0xFF]
        }
    }

    /// A hub's status-change report: bit n = port n changed.
    fn change_bitmap(&self) -> Vec<u8> {
        let mut bits = 0u16;
        for (i, port) in self.ports.iter().enumerate() {
            bits |= u16::from(port.change != 0) << (i + 1);
        }
        bits.to_le_bytes()[..(self.ports.len() + 8) / 8].to_vec()
    }
}

#[derive(Clone, Copy, Default)]
struct Ep {
    state: u8,
    at: u64,
    cycle: bool,
}

struct Slot {
    dev: Option<usize>,
    eps: [Ep; 32],
}

struct RootPort {
    usb3: bool,
    sc: u32,
    dev: Option<usize>,
}

/// One step of the script.
enum Step {
    /// The device has this report to send.
    Report(usize, Vec<u8>),
    /// The hub's cable is pulled, and put back.
    Unplug,
    Replug,
    /// The controller reports a host system error and stops.
    HostError,
}

/// What the controller did, for the monitor's last line and the gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Controller resets (`HCRST`), and times the firmware handed the controller over.
    pub resets: u64,
    pub handoffs: u64,
    /// Devices addressed, and slots given back.
    pub addressed: u64,
    pub slots_disabled: u64,
    /// Keyboard and mouse reports that went into a transfer, and event ring entries written.
    pub reports: u64,
    pub events: u64,
    /// Host system errors played.
    pub host_errors: u64,
    /// Writes into guest memory, and those of them made while the controller was halted or
    /// the function could not master the bus.
    pub dma_writes: u64,
    pub dma_writes_while_off: u64,
    /// Things the driver did that a controller does not take.
    pub faults: u64,
}

pub struct MockXhci {
    pub pci: PciFunction,
    now_ns: u64,
    usbcmd: u32,
    usbsts: u32,
    crcr: u64,
    dcbaap: u64,
    config: u32,
    iman: u32,
    imod: u32,
    erstsz: u32,
    erstba: u64,
    erdp: u64,
    legsup: u32,
    legctl: u32,
    asked_at: Option<u64>,
    cmd_at: u64,
    cmd_cycle: bool,
    ev_index: usize,
    ev_cycle: bool,
    ports: Vec<RootPort>,
    slots: Vec<Option<Slot>>,
    devs: Vec<UsbDev>,
    script: VecDeque<Step>,
    /// Reports that went out and whose endpoint the driver has not queued again: it has not
    /// finished with them.
    owed: u32,
    pub stats: Stats,
    /// The first faults, in words.
    faults: Vec<String>,
}

impl Default for MockXhci {
    fn default() -> Self {
        Self::new()
    }
}

impl MockXhci {
    /// The controller as a firmware leaves it: running, owned by the firmware with its SMIs
    /// on, two USB 2 root ports (1 and 2) and two USB 3 ones (3 and 4), the hub plugged in.
    pub fn new() -> Self {
        let root = |usb3, dev| RootPort { usb3, sc: 0, dev };
        let mut hub2 = UsbDev::new(Kind::Hub, UsbSpeed::High, Place::Root(HUB2_ROOT as u8 + 1), 4);
        hub2.ports[0].dev = Some(KEYBOARD);
        hub2.ports[1].dev = Some(MOUSE);
        Self {
            pci: PciFunction::new(CFG_ID, CFG_CLASS_REV, BAR0_PHYS, BAR0_LEN, MSIX_AT),
            now_ns: 0,
            usbcmd: CMD_RUN | CMD_INTE,
            usbsts: 0,
            crcr: 0,
            dcbaap: 0,
            config: 0,
            iman: 0,
            imod: 0,
            erstsz: 0,
            erstba: 0,
            erdp: 0,
            legsup: EXT_CAP_LEGACY | 4 << 8 | LEGACY_BIOS_OWNED,
            legctl: LEGACY_SMI_ENABLES | LEGACY_SMI_EVENTS | 1 << 1,
            asked_at: None,
            cmd_at: 0,
            cmd_cycle: false,
            ev_index: 0,
            ev_cycle: true,
            ports: vec![root(false, Some(HUB2)), root(false, None), root(true, Some(HUB3)), root(true, None)],
            slots: (0..SLOTS).map(|_| None).collect(),
            devs: vec![
                hub2,
                UsbDev::new(Kind::Keyboard, UsbSpeed::Low, Place::Hub(HUB2, 1), 0),
                UsbDev::new(Kind::Mouse, UsbSpeed::Full, Place::Hub(HUB2, 2), 0),
                UsbDev::new(Kind::Hub, UsbSpeed::Super, Place::Root(HUB3_ROOT as u8 + 1), 4),
            ],
            script: VecDeque::new(),
            owed: 0,
            stats: Stats::default(),
            faults: Vec::new(),
        }
    }

    /// The time, for the firmware's delay in letting go.
    pub fn set_now(&mut self, now_ns: u64) {
        self.now_ns = now_ns;
    }

    pub fn faults(&self) -> &[String] {
        &self.faults
    }

    pub fn slots_in_use(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// The counts that must stay zero.
    pub fn violations(&self) -> u64 {
        self.stats.faults + self.stats.dma_writes_while_off
    }

    fn fault(&mut self, what: String) {
        self.stats.faults += 1;
        if self.faults.len() < 8 {
            self.faults.push(what);
        }
    }

    /// Script steps not done, reports not sent and reports the driver has not finished with.
    fn script_left(&self) -> u32 {
        self.script.len() as u32 + self.devs.iter().map(|d| d.reports.len() as u32).sum::<u32>() + self.owed
    }

    // ---- guest memory -----------------------------------------------------------------------------

    fn rd(&mut self, mem: &impl GuestMem, gpa: u64, dst: &mut [u8]) {
        if !(self.pci.bus_master() && mem.read(gpa, dst)) {
            dst.fill(0);
            self.fault(format!("{} bytes at {gpa:#x} that the controller cannot read", dst.len()));
        }
    }

    fn r32(&mut self, mem: &impl GuestMem, gpa: u64) -> u32 {
        let mut le = [0u8; 4];
        self.rd(mem, gpa, &mut le);
        u32::from_le_bytes(le)
    }

    fn r64(&mut self, mem: &impl GuestMem, gpa: u64) -> u64 {
        let mut le = [0u8; 8];
        self.rd(mem, gpa, &mut le);
        u64::from_le_bytes(le)
    }

    fn words<const N: usize>(&mut self, mem: &impl GuestMem, gpa: u64) -> [u32; N] {
        core::array::from_fn(|i| self.r32(mem, gpa + 4 * i as u64))
    }

    fn trb_at(&mut self, mem: &impl GuestMem, gpa: u64) -> Trb {
        Trb { param: self.r64(mem, gpa), status: self.r32(mem, gpa + 8), control: self.r32(mem, gpa + 12) }
    }

    /// One write into guest memory, counted. A halted controller, or one that cannot master
    /// the bus, writes nothing: such a write is counted apart and not made.
    fn wr(&mut self, mem: &impl GuestMem, gpa: u64, src: &[u8]) {
        self.stats.dma_writes += 1;
        if self.usbcmd & CMD_RUN == 0 || !self.pci.bus_master() {
            self.stats.dma_writes_while_off += 1;
        } else if !mem.write(gpa, src) {
            self.fault(format!("{} bytes at {gpa:#x} that the controller cannot write", src.len()));
        }
    }

    // ---- BAR0 -----------------------------------------------------------------------------------

    /// A guest read of `data.len()` (at most 8) bytes at `off` of BAR0.
    pub fn bar0_read(&mut self, off: u32, data: &mut [u8], irq: &impl MsiSink) {
        if !self.pci.mem_decoded() {
            data.fill(0xFF);
            return;
        }
        access_dwords(u64::from(off), data, false, |at, _| self.read32(at as u32, irq));
    }

    /// A guest write of `data.len()` (at most 8) bytes at `off` of BAR0.
    pub fn bar0_write(&mut self, off: u32, data: &[u8], mem: &impl GuestMem, irq: &impl MsiSink) {
        if !self.pci.mem_decoded() {
            return;
        }
        let mut bytes = [0u8; 8];
        let len = data.len().min(8);
        bytes[..len].copy_from_slice(&data[..len]);
        access_dwords(u64::from(off), &mut bytes[..len], true, |at, value| match value {
            None => self.read32(at as u32, irq),
            Some(v) => {
                self.write32(at as u32, v, mem, irq);
                0
            }
        });
        self.interrupt(irq);
    }

    /// Sends the interrupter's message when it is pending and enabled. With MSI-X the pending
    /// bit clears itself as the message goes out.
    fn interrupt(&mut self, irq: &impl MsiSink) {
        if self.iman & IMAN_IP != 0 && self.iman & IMAN_IE != 0 && self.usbcmd & CMD_INTE != 0 {
            self.iman &= !IMAN_IP;
            self.pci.raise(0, irq);
        }
    }

    fn read32(&mut self, off: u32, irq: &impl MsiSink) -> u32 {
        if let Some(value) = self.pci.msix_access(off, None, irq) {
            return value;
        }
        let usb2 = self.ports.iter().filter(|p| !p.usb3).count() as u32;
        let usb3 = self.ports.len() as u32 - usb2;
        match off {
            0x00 => 0x0100_0000 | OP,
            0x04 => SLOTS | 1 << 8 | (self.ports.len() as u32) << 24,
            0x08 => SCRATCHPADS << 27,
            0x0C => 0,
            0x10 => 1 | (XECP / 4) << 16, // 64-bit addresses, 32-byte contexts
            0x14 => DB,
            0x18 => RT,
            0x20 => self.usbcmd,
            0x24 => self.usbsts,
            0x28 => 1, // 4 KiB pages
            0x38 | 0x3C => 0,
            0x50 => self.dcbaap as u32,
            0x54 => (self.dcbaap >> 32) as u32,
            0x58 => self.config,
            o if (PORTS..PORTS + 16 * self.ports.len() as u32).contains(&o) && o % 16 == 0 => self.ports[((o - PORTS) / 16) as usize].sc,
            o if o == IR => self.iman,
            o if o == IR + 0x04 => self.imod,
            o if o == IR + 0x08 => self.erstsz,
            o if o == IR + 0x10 => self.erstba as u32,
            o if o == IR + 0x14 => (self.erstba >> 32) as u32,
            o if o == IR + 0x18 => self.erdp as u32,
            o if o == IR + 0x1C => (self.erdp >> 32) as u32,
            o if (DB..=DB + 4 * SLOTS).contains(&o) => 0,
            o if o == XECP => {
                if self.legsup & LEGACY_BIOS_OWNED != 0 && self.asked_at.is_some_and(|asked| self.now_ns >= asked + FIRMWARE_RELEASE_NS) {
                    self.legsup &= !LEGACY_BIOS_OWNED;
                    self.stats.handoffs += 1;
                }
                self.legsup
            }
            o if o == XECP + 4 => self.legctl,
            o if o == XECP + 0x10 => EXT_CAP_PROTOCOL | 4 << 8 | 2 << 24,
            o if o == XECP + 0x14 || o == XECP + 0x24 => USB_NAME,
            o if o == XECP + 0x18 => 1 | usb2 << 8,
            o if o == XECP + 0x20 => EXT_CAP_PROTOCOL | 3 << 24,
            o if o == XECP + 0x28 => (usb2 + 1) | usb3 << 8,
            REG_SCRIPT => MAGIC,
            REG_SCRIPT_LEFT => self.script_left(),
            REG_SLOTS_IN_USE => self.slots_in_use() as u32,
            _ => {
                self.fault(format!("a read of register {off:#x}"));
                0
            }
        }
    }

    fn write32(&mut self, off: u32, v: u32, mem: &impl GuestMem, irq: &impl MsiSink) {
        if self.pci.msix_access(off, Some(v), irq).is_some() {
            return;
        }
        let lo = |old: u64| old & !0xFFFF_FFFF | u64::from(v);
        let hi = |old: u64| old & 0xFFFF_FFFF | u64::from(v) << 32;
        match off {
            0x20 => {
                if v & CMD_HCRST != 0 {
                    return self.reset();
                }
                self.usbcmd = v;
                if v & CMD_RUN != 0 {
                    self.usbsts &= !STS_HCH;
                } else {
                    self.usbsts |= STS_HCH;
                }
            }
            0x24 => self.usbsts &= !(v & (STS_EINT | STS_PCD | STS_HSE)),
            0x38 | 0x3C => {
                if self.usbcmd & CMD_RUN != 0 {
                    self.fault("the command ring register written while running".to_string());
                }
                self.crcr = if off == 0x38 { lo(self.crcr) } else { hi(self.crcr) };
                self.cmd_at = self.crcr & !0x3F;
                self.cmd_cycle = self.crcr & 1 != 0;
            }
            0x50 => self.dcbaap = lo(self.dcbaap),
            0x54 => self.dcbaap = hi(self.dcbaap),
            0x58 => {
                if v & 0xFF > SLOTS {
                    self.fault(format!("{} slots enabled of {SLOTS}", v & 0xFF));
                }
                self.config = v;
            }
            o if (PORTS..PORTS + 16 * self.ports.len() as u32).contains(&o) && o % 16 == 0 => self.write_portsc(mem, ((o - PORTS) / 16) as usize, v),
            o if o == IR => self.iman = v & IMAN_IE | self.iman & IMAN_IP & !v,
            o if o == IR + 0x04 => self.imod = v,
            o if o == IR + 0x08 => self.erstsz = v,
            o if o == IR + 0x10 => self.erstba = lo(self.erstba),
            o if o == IR + 0x14 => self.erstba = hi(self.erstba),
            o if o == IR + 0x18 => {
                // The busy bit is cleared by writing it as 1. Events the driver has not taken
                // by then are announced again, so none waits for the next one to be seen.
                self.erdp = lo(self.erdp) & !0xF | self.erdp & ERDP_EHB & !u64::from(v);
                if self.erdp & ERDP_EHB == 0 && self.usbcmd & CMD_RUN != 0 && self.erstba != 0 {
                    let segment = self.r64(mem, self.erstba);
                    if segment + 16 * self.ev_index as u64 != self.erdp & !0xF {
                        self.erdp |= ERDP_EHB;
                        self.iman |= IMAN_IP;
                    }
                }
            }
            o if o == IR + 0x1C => self.erdp = hi(self.erdp),
            o if o == DB => {
                if v != 0 {
                    self.fault(format!("the command doorbell written with {v}"));
                }
                self.run_commands(mem);
            }
            o if (DB + 4..=DB + 4 * SLOTS).contains(&o) && o % 4 == 0 => self.doorbell(mem, ((o - DB) / 4) as u8, v as u8),
            o if o == XECP => {
                self.legsup = self.legsup & 0xFFFF | v & (LEGACY_BIOS_OWNED | LEGACY_OS_OWNED);
                if v & LEGACY_OS_OWNED != 0 && self.asked_at.is_none() {
                    self.asked_at = Some(self.now_ns);
                }
            }
            o if o == XECP + 4 => self.legctl = v & !LEGACY_SMI_EVENTS | self.legctl & LEGACY_SMI_EVENTS & !v,
            REG_SCRIPT => self.play(mem, v),
            _ => self.fault(format!("a write of {v:#x} to register {off:#x}")),
        }
    }

    /// `HCRST`: everything the driver programmed is forgotten; the ports lose power.
    fn reset(&mut self) {
        self.stats.resets += 1;
        self.usbcmd = 0;
        self.usbsts = STS_HCH;
        (self.crcr, self.dcbaap, self.config, self.iman, self.imod, self.erstsz, self.erstba, self.erdp) = (0, 0, 0, 0, 0, 0, 0, 0);
        (self.cmd_at, self.cmd_cycle, self.ev_index, self.ev_cycle) = (0, false, 0, true);
        self.owed = 0;
        self.pci.clear_pending();
        for slot in self.slots.iter_mut() {
            *slot = None;
        }
        for dev in self.devs.iter_mut() {
            dev.slot = 0;
        }
        for i in 0..self.ports.len() {
            self.ports[i].sc = 0;
            if let Some(d) = self.ports[i].dev {
                self.reset_device(d);
            }
        }
    }

    /// A device loses its bus (its port was reset or lost power, or its cable was pulled): it
    /// is unconfigured, and a hub's ports are without power again, so everything below it
    /// loses its bus too.
    fn reset_device(&mut self, d: usize) {
        let dev = &mut self.devs[d];
        dev.configured = 0;
        let mut below = Vec::new();
        for port in dev.ports.iter_mut() {
            *port = HubPort { dev: port.dev, ..HubPort::default() };
            below.extend(port.dev);
        }
        for child in below {
            self.reset_device(child);
        }
    }

    fn write_portsc(&mut self, mem: &impl GuestMem, i: usize, v: u32) {
        if v & PORT_PED != 0 {
            self.fault(format!("port {} disabled by a 1 written to PED", i + 1));
            self.ports[i].sc &= !PORT_PED;
        }
        if v & PORT_CHANGES & !self.ports[i].sc != 0 {
            self.fault(format!("port {}: change bits {:#x} cleared that were not set", i + 1, v & PORT_CHANGES & !self.ports[i].sc));
        }
        self.ports[i].sc &= !(v & PORT_CHANGES);
        let powered = self.ports[i].sc & PORT_PP != 0;
        if powered && v & PORT_PP == 0 {
            self.fault(format!("port {} lost its power", i + 1));
        }
        if !powered && v & PORT_PP != 0 {
            self.ports[i].sc |= PORT_PP;
            self.root_connect(mem, i);
        }
        if v & (PORT_PR | PORT_WPR) != 0 {
            if let Some(d) = self.ports[i].dev {
                let speed = (self.devs[d].speed as u32) << 10;
                self.ports[i].sc = self.ports[i].sc & !(0xF << 5 | 0xF << 10) | PORT_PED | PORT_PRC | if v & PORT_WPR != 0 { PORT_WRC } else { 0 } | speed;
                self.reset_device(d);
                self.port_event(mem, i);
            }
        }
    }

    /// A device shows on a powered port. A USB 3 link trains by itself and is enabled at once;
    /// a USB 2 port waits for its reset.
    fn root_connect(&mut self, mem: &impl GuestMem, i: usize) {
        let Some(d) = self.ports[i].dev else { return };
        self.ports[i].sc |= PORT_CCS | PORT_CSC;
        if self.ports[i].usb3 {
            self.ports[i].sc |= PORT_PED | (self.devs[d].speed as u32) << 10;
        }
        self.port_event(mem, i);
    }

    fn plug_root(&mut self, mem: &impl GuestMem, i: usize, d: usize) {
        self.ports[i].dev = Some(d);
        self.devs[d].at = Place::Root(i as u8 + 1);
        if self.ports[i].sc & PORT_PP != 0 {
            self.root_connect(mem, i);
        }
    }

    fn unplug_root(&mut self, mem: &impl GuestMem, i: usize) {
        if let Some(d) = self.ports[i].dev.take() {
            self.devs[d].at = Place::Nowhere;
            self.reset_device(d);
        }
        self.ports[i].sc = self.ports[i].sc & !(PORT_CCS | PORT_PED | 0xF << 5 | 0xF << 10) | PORT_CSC;
        self.port_event(mem, i);
    }

    fn port_event(&mut self, mem: &impl GuestMem, i: usize) {
        self.usbsts |= STS_PCD;
        self.post(mem, Trb { param: (i as u64 + 1) << 24, status: 1 << 24, control: trb::EV_PORT << 10 });
    }

    /// One entry on the event ring. The word with the cycle bit, which hands the entry to the
    /// driver, is written last.
    fn post(&mut self, mem: &impl GuestMem, t: Trb) {
        if self.usbcmd & CMD_RUN == 0 {
            return;
        }
        let (segment, size) = (self.r64(mem, self.erstba), self.r32(mem, self.erstba + 8) as usize);
        if size == 0 {
            return self.fault("an event with no event ring".to_string());
        }
        let next = (self.ev_index + 1) % size;
        if segment + 16 * next as u64 == self.erdp & !0xF {
            return self.fault("the event ring is full".to_string());
        }
        let at = segment + 16 * self.ev_index as u64;
        self.wr(mem, at, &t.param.to_le_bytes());
        self.wr(mem, at + 8, &t.status.to_le_bytes());
        self.wr(mem, at + 12, &(t.control & !1 | u32::from(self.ev_cycle)).to_le_bytes());
        self.stats.events += 1;
        self.ev_index = next;
        if next == 0 {
            self.ev_cycle = !self.ev_cycle;
        }
        self.usbsts |= STS_EINT;
        if self.erdp & ERDP_EHB == 0 {
            self.erdp |= ERDP_EHB;
            self.iman |= IMAN_IP;
        }
    }

    fn transfer_event(&mut self, mem: &impl GuestMem, slot: u8, dci: u8, at: u64, code: u8, residual: u32) {
        self.post(mem, Trb { param: at, status: residual | u32::from(code) << 24, control: trb::EV_TRANSFER << 10 | u32::from(slot) << 24 | u32::from(dci) << 16 });
    }

    /// The next TRB of a ring the driver produced, following its Link.
    fn fetch(&mut self, mem: &impl GuestMem, at: &mut u64, cycle: &mut bool) -> Option<(Trb, u64)> {
        for _ in 0..2 {
            let t = self.trb_at(mem, *at);
            if t.cycle() != *cycle {
                return None;
            }
            if t.kind() != trb::LINK {
                let addr = *at;
                *at += 16;
                return Some((t, addr));
            }
            *at = t.param & !0xF;
            if t.control & TRB_TOGGLE != 0 {
                *cycle = !*cycle;
            }
        }
        None
    }

    // ---- commands ---------------------------------------------------------------------------------

    fn run_commands(&mut self, mem: &impl GuestMem) {
        if self.usbcmd & CMD_RUN == 0 {
            return;
        }
        loop {
            let (mut at, mut cycle) = (self.cmd_at, self.cmd_cycle);
            let Some((t, addr)) = self.fetch(mem, &mut at, &mut cycle) else { break };
            (self.cmd_at, self.cmd_cycle) = (at, cycle);
            let (code, slot) = self.exec(mem, t);
            self.post(mem, Trb { param: addr, status: u32::from(code) << 24, control: trb::EV_COMMAND << 10 | u32::from(slot) << 24 });
        }
        self.deliver_all(mem);
    }

    fn slot(&mut self, slot: u8) -> Option<&mut Slot> {
        self.slots.get_mut(usize::from(slot).wrapping_sub(1))?.as_mut()
    }

    fn exec(&mut self, mem: &impl GuestMem, t: Trb) -> (u8, u8) {
        let slot = t.slot();
        let dci = usize::from(t.endpoint());
        let size = 32u64;
        if t.kind() != trb::ENABLE_SLOT && self.slot(slot).is_none() {
            return (CC_SLOT_NOT_ENABLED, slot);
        }
        match t.kind() {
            trb::ENABLE_SLOT => match (0..(self.config & 0xFF) as usize).find(|&i| self.slots[i].is_none()) {
                Some(i) => {
                    self.slots[i] = Some(Slot { dev: None, eps: [Ep::default(); 32] });
                    (CC_SUCCESS, i as u8 + 1)
                }
                None => (CC_NO_SLOTS, 0),
            },
            trb::DISABLE_SLOT => {
                if let Some(d) = self.slots[usize::from(slot) - 1].take().and_then(|s| s.dev) {
                    self.devs[d].slot = 0;
                }
                self.stats.slots_disabled += 1;
                (CC_SUCCESS, slot)
            }
            trb::ADDRESS_DEVICE => {
                let add = self.r32(mem, t.param + 4);
                let sc: [u32; 4] = self.words(mem, t.param + size);
                let ep: [u32; 5] = self.words(mem, t.param + 2 * size);
                let (route, speed, root) = (sc[0] & 0xF_FFFF, sc[0] >> 20 & 0xF, (sc[1] >> 16) as u8);
                let Some(d) = self.resolve(root, route).filter(|&d| self.reachable(d)) else { return (CC_TRANSACTION, slot) };
                let tt = self.expected_tt(d);
                if add != 3 || sc[0] >> 27 != 1 || speed != self.devs[d].speed as u32 || sc[2] & 0xFFFF != tt {
                    self.fault(format!("Address Device: add {add:#x}, slot context {sc:x?}, device speed {:?}, translator {tt:#06x}", self.devs[d].speed));
                }
                if ep[1] >> 3 & 7 != EP_CONTROL || ep[1] >> 16 != u32::from(self.devs[d].speed.default_max_packet0()) {
                    self.fault(format!("Address Device: endpoint 0 context {ep:x?}"));
                }
                let ring = u64::from(ep[2]) | u64::from(ep[3]) << 32;
                if let Some(s) = self.slot(slot) {
                    s.dev = Some(d);
                    s.eps[1] = Ep { state: EP_RUN, at: ring & !0xF, cycle: ring & 1 != 0 };
                }
                self.devs[d].slot = slot;
                self.stats.addressed += 1;
                // The output context: the slot as the controller holds it, addressed.
                let out = self.r64(mem, self.dcbaap + 8 * u64::from(slot));
                for (i, &w) in sc.iter().enumerate() {
                    self.wr(mem, out + 4 * i as u64, &w.to_le_bytes());
                }
                self.wr(mem, out + 12, &(2 << 27 | u32::from(slot)).to_le_bytes());
                (CC_SUCCESS, slot)
            }
            trb::EVALUATE_CONTEXT => {
                let add = self.r32(mem, t.param + 4);
                if add != 2 {
                    self.fault(format!("Evaluate Context with add flags {add:#x}"));
                }
                (CC_SUCCESS, slot)
            }
            trb::CONFIGURE_ENDPOINT => {
                let add = self.r32(mem, t.param + 4);
                let sc: [u32; 4] = self.words(mem, t.param + size);
                let Some(d) = self.slot(slot).and_then(|s| s.dev) else { return (CC_CONTEXT_STATE, slot) };
                if add & 1 == 0 || self.devs[d].configured == 0 {
                    self.fault(format!("Configure Endpoint: add flags {add:#x}, device configuration {}", self.devs[d].configured));
                }
                for dci in 2..32u64 {
                    if add >> dci & 1 == 0 {
                        continue;
                    }
                    let ep: [u32; 5] = self.words(mem, t.param + (dci + 1) * size);
                    if ep[1] >> 3 & 7 != EP_INTERRUPT_IN || ep[1] >> 1 & 3 != 3 || dci > u64::from(sc[0] >> 27) {
                        self.fault(format!("Configure Endpoint: endpoint {dci} context {ep:x?} with {} context entries", sc[0] >> 27));
                    }
                    let ring = u64::from(ep[2]) | u64::from(ep[3]) << 32;
                    if let Some(s) = self.slot(slot) {
                        s.eps[dci as usize] = Ep { state: EP_RUN, at: ring & !0xF, cycle: ring & 1 != 0 };
                    }
                }
                let (hub, ports, think) = (sc[0] >> 26 & 1, sc[1] >> 24, sc[2] >> 16 & 3);
                if self.devs[d].kind == Kind::Hub {
                    let want = u32::from(self.devs[d].speed == UsbSpeed::High);
                    if hub != 1 || ports != self.devs[d].ports.len() as u32 || think != want {
                        self.fault(format!("Configure Endpoint: a hub's slot context {sc:x?}"));
                    }
                } else if hub != 0 {
                    self.fault(format!("Configure Endpoint: slot {slot} is no hub"));
                }
                (CC_SUCCESS, slot)
            }
            trb::RESET_ENDPOINT | trb::STOP_ENDPOINT | trb::SET_TR_DEQUEUE => {
                let Some(ep) = self.slot(slot).map(|s| &mut s.eps[dci]) else { return (CC_CONTEXT_STATE, slot) };
                let from = match t.kind() {
                    trb::RESET_ENDPOINT => EP_HALT,
                    trb::STOP_ENDPOINT => EP_RUN,
                    _ => EP_STOP,
                };
                if ep.state != from {
                    return (CC_CONTEXT_STATE, slot);
                }
                ep.state = EP_STOP;
                if t.kind() == trb::SET_TR_DEQUEUE {
                    (ep.at, ep.cycle) = (t.param & !0xF, t.param & 1 != 0);
                }
                (CC_SUCCESS, slot)
            }
            other => {
                self.fault(format!("command {other} is not one the driver may send"));
                (CC_TRB, slot)
            }
        }
    }

    /// The device a slot context's root port and route string name.
    fn resolve(&self, root: u8, route: u32) -> Option<usize> {
        let mut d = self.ports.get(usize::from(root).checked_sub(1)?)?.dev?;
        let mut rest = route;
        while rest != 0 {
            d = self.devs[d].ports.get(((rest & 0xF) as usize).checked_sub(1)?)?.dev?;
            rest >>= 4;
        }
        Some(d)
    }

    /// Plugged in, and every port between it and the controller enabled.
    fn reachable(&self, d: usize) -> bool {
        match self.devs[d].at {
            Place::Nowhere => false,
            Place::Root(port) => self.ports[usize::from(port) - 1].dev == Some(d) && self.ports[usize::from(port) - 1].sc & PORT_PED != 0,
            Place::Hub(hub, port) => {
                let p = self.devs[hub].ports[usize::from(port) - 1];
                p.dev == Some(d) && p.enabled && self.reachable(hub)
            }
        }
    }

    /// The slot context's translator fields a low- or full-speed device must carry: the slot
    /// and port of the nearest high-speed hub above it, 0 when there is none.
    fn expected_tt(&self, d: usize) -> u32 {
        if !matches!(self.devs[d].speed, UsbSpeed::Low | UsbSpeed::Full) {
            return 0;
        }
        let mut at = d;
        while let Place::Hub(hub, port) = self.devs[at].at {
            if self.devs[hub].speed == UsbSpeed::High {
                return u32::from(self.devs[hub].slot) | u32::from(port) << 8;
            }
            at = hub;
        }
        0
    }

    // ---- transfers --------------------------------------------------------------------------------

    fn doorbell(&mut self, mem: &impl GuestMem, slot: u8, dci: u8) {
        if self.usbcmd & CMD_RUN == 0 {
            return; // a halted controller does nothing
        }
        let index = usize::from(dci) & 31;
        let Some((state, dev)) = self.slot(slot).map(|s| (s.eps[index].state, s.dev)) else {
            return self.fault(format!("a doorbell for slot {slot}, which is not enabled"));
        };
        match state {
            EP_OFF => return self.fault(format!("a doorbell for slot {slot} endpoint {dci}, which is not configured")),
            EP_STOP => {
                if let Some(s) = self.slot(slot) {
                    s.eps[index].state = EP_RUN;
                }
            }
            _ => {}
        }
        // A keyboard's or a mouse's transfer queued again: the driver is done with its last report.
        if index >= 2 && dev.is_some_and(|d| self.devs[d].kind != Kind::Hub) {
            self.owed = self.owed.saturating_sub(1);
        }
        self.deliver_all(mem);
        self.advance_script(mem);
    }

    /// Runs every endpoint that has both a transfer queued and something to say.
    fn deliver_all(&mut self, mem: &impl GuestMem) {
        if self.usbcmd & CMD_RUN == 0 {
            return;
        }
        for slot in 1..=SLOTS as u8 {
            if self.slot(slot).is_some() {
                self.run_control(mem, slot);
                for dci in 2..32 {
                    self.run_interrupt(mem, slot, dci);
                }
            }
        }
    }

    fn run_control(&mut self, mem: &impl GuestMem, slot: u8) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[1]))) else { return };
            if ep.state != EP_RUN {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some((setup_trb, setup_at)) = self.fetch(mem, &mut at, &mut cycle) else { return };
            let setup = SetupPacket::from_u64(setup_trb.param);
            let want = match (setup.length, setup.device_to_host()) {
                (0, _) => 0,
                (_, false) => 2,
                (_, true) => 3,
            };
            if setup_trb.kind() != trb::SETUP || setup_trb.control & TRB_IDT == 0 || setup_trb.status & 0x1_FFFF != 8 || setup_trb.control >> 16 & 3 != want {
                self.halt_endpoint(slot, 1);
                return self.fault(format!("slot {slot}: a setup stage {setup_trb:x?}"));
            }
            let data = if setup.length == 0 { None } else { self.fetch(mem, &mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::DATA) };
            if setup.length != 0 && data.is_none() {
                self.halt_endpoint(slot, 1);
                return self.fault(format!("slot {slot}: no data stage"));
            }
            let Some((status, status_at)) = self.fetch(mem, &mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::STATUS) else {
                self.halt_endpoint(slot, 1);
                return self.fault(format!("slot {slot}: no status stage"));
            };
            if (status.control & TRB_DIR_IN != 0) != (setup.length == 0 || !setup.device_to_host()) {
                self.fault(format!("slot {slot}: the status stage runs the wrong way"));
            }
            let answer = if self.reachable(d) { self.request(d, setup) } else { Err(CC_TRANSACTION) };
            match answer {
                Err(code) => {
                    // The endpoint halts with its dequeue pointer still at this transfer.
                    self.transfer_event(mem, slot, 1, data.map_or(status_at, |(_, at)| at).max(setup_at), code, u32::from(setup.length));
                    return self.halt_endpoint(slot, 1);
                }
                Ok(bytes) => {
                    if let Some((t, data_at)) = data.filter(|_| setup.device_to_host()) {
                        let room = (t.status & 0x1_FFFF) as usize;
                        let n = bytes.len().min(room);
                        self.wr(mem, t.param, &bytes[..n]);
                        if n < room && t.control & TRB_ISP != 0 {
                            self.transfer_event(mem, slot, 1, data_at, CC_SHORT_PACKET, (room - n) as u32);
                        }
                    }
                    if status.control & TRB_IOC != 0 {
                        self.transfer_event(mem, slot, 1, status_at, CC_SUCCESS, 0);
                    }
                    if let Some(s) = self.slot(slot) {
                        (s.eps[1].at, s.eps[1].cycle) = (at, cycle);
                    }
                }
            }
        }
    }

    fn halt_endpoint(&mut self, slot: u8, dci: usize) {
        if let Some(s) = self.slot(slot) {
            s.eps[dci].state = EP_HALT;
        }
    }

    /// A device's answer to a control request: the data it returns, or the code it fails with.
    fn request(&mut self, d: usize, setup: SetupPacket) -> Result<Vec<u8>, u8> {
        let key = (setup.request_type, setup.request);
        let kind = self.devs[d].kind;
        let hid = kind != Kind::Hub;
        let hub = kind == Kind::Hub;
        let usb3 = self.devs[d].speed.is_super();
        let port = usize::from(setup.index).wrapping_sub(1);
        let on_port = hub && port < self.devs[d].ports.len();
        match key {
            (0x80, 6) if setup.value >> 8 == u16::from(DESC_DEVICE) => Ok(self.devs[d].device_descriptor()),
            (0x80, 6) if setup.value >> 8 == u16::from(DESC_CONFIG) => Ok(self.devs[d].config_descriptor()),
            (0x00, 9) => {
                self.devs[d].configured = setup.value as u8;
                Ok(Vec::new())
            }
            // Clear an endpoint's halt; a HID's protocol and idle rate; a USB 3 hub's depth.
            (0x02, 1) => Ok(Vec::new()),
            (0x21, 0x0B) | (0x21, 0x0A) if hid => Ok(Vec::new()),
            (0x20, 12) if hub && usb3 => Ok(Vec::new()),
            (0xA0, 6) if hub && setup.value >> 8 == if usb3 { 0x2A } else { 0x29 } => Ok(self.devs[d].hub_descriptor()),
            (0xA3, 0) if on_port => {
                let p = self.devs[d].ports[port];
                let child = p.dev.map(|c| self.devs[c].speed);
                let status = if usb3 {
                    u16::from(p.connected) | u16::from(p.enabled) << 1 | u16::from(p.powered) << 9
                } else {
                    u16::from(p.connected) | u16::from(p.enabled) << 1 | u16::from(p.powered) << 8 | u16::from(child == Some(UsbSpeed::Low)) << 9 | u16::from(child == Some(UsbSpeed::High)) << 10
                };
                Ok([status.to_le_bytes(), p.change.to_le_bytes()].concat())
            }
            (0x23, 3) if on_port => {
                let p = &mut self.devs[d].ports[port];
                match setup.value {
                    PORT_FEAT_POWER if !p.powered => {
                        p.powered = true;
                        if p.dev.is_some() {
                            p.connected = true;
                            p.enabled = usb3;
                            p.change |= PORT_CHANGE_CONNECTION;
                        }
                    }
                    PORT_FEAT_RESET | PORT_FEAT_BH_RESET => {
                        if let Some(child) = p.dev {
                            p.enabled = true;
                            p.change |= PORT_CHANGE_RESET;
                            self.reset_device(child);
                        }
                    }
                    _ => {}
                }
                Ok(Vec::new())
            }
            (0x23, 1) if on_port => {
                let change_bit = match setup.value {
                    16 => 0,
                    17 => 1,
                    18 => 2,
                    19 => 3,
                    20 => 4,
                    29 => 5,
                    25 => 6,
                    26 => 7,
                    _ => return Err(CC_STALL),
                };
                self.devs[d].ports[port].change &= !(1 << change_bit);
                Ok(Vec::new())
            }
            _ => Err(CC_STALL),
        }
    }

    /// An interrupt IN endpoint: its queued transfer completes when the device has a report
    /// (a hub: a changed port) to give.
    fn run_interrupt(&mut self, mem: &impl GuestMem, slot: u8, dci: u8) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[usize::from(dci)]))) else { return };
            if ep.state != EP_RUN {
                return;
            }
            let hub = self.devs[d].kind == Kind::Hub;
            let reachable = self.reachable(d);
            // Nothing to say: the transfer, if one is queued, waits.
            if reachable && if hub { self.devs[d].change_bitmap().iter().all(|&b| b == 0) } else { self.devs[d].reports.is_empty() } {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some((t, addr)) = self.fetch(mem, &mut at, &mut cycle) else { return };
            if t.kind() != trb::NORMAL || t.control & TRB_IOC == 0 {
                self.halt_endpoint(slot, usize::from(dci));
                return self.fault(format!("slot {slot} endpoint {dci}: transfer {t:x?}"));
            }
            let room = (t.status & 0x1_FFFF) as usize;
            if !reachable {
                self.transfer_event(mem, slot, dci, addr, CC_TRANSACTION, room as u32);
                return self.halt_endpoint(slot, usize::from(dci));
            }
            let bytes = if hub { self.devs[d].change_bitmap() } else { self.devs[d].reports.pop_front().unwrap_or_default() };
            let n = bytes.len().min(room);
            self.wr(mem, t.param, &bytes[..n]);
            self.transfer_event(mem, slot, dci, addr, if n < room { CC_SHORT_PACKET } else { CC_SUCCESS }, (room - n) as u32);
            if let Some(s) = self.slot(slot) {
                (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
            }
            if hub {
                return; // the same changes are not reported into a second transfer
            }
            self.stats.reports += 1;
            self.owed += 1;
        }
    }

    // ---- the script -------------------------------------------------------------------------------

    /// Queues the steps of one phase of the gate's script.
    fn play(&mut self, mem: &impl GuestMem, phase: u32) {
        const A: u8 = 0x04;
        const SHIFT: u8 = 0x02;
        const CTRL: u8 = 0x01;
        let keys = |modifiers: u8, usages: [u8; 6]| Step::Report(KEYBOARD, [&[modifiers, 0][..], &usages[..]].concat());
        let mouse = |buttons: u8, dx: i8, dy: i8| Step::Report(MOUSE, vec![buttons, dx as u8, dy as u8, 0]);
        let six = [A, A + 1, A + 2, A + 3, A + 4, A + 5];
        match phase {
            PHASE_INPUT_THEN_UNPLUG => self.script.extend([
                keys(0, [A, 0, 0, 0, 0, 0]),
                keys(0, [0; 6]),
                keys(0, six),
                keys(0, [1; 6]), // a seventh key: the keyboard cannot say which are down
                keys(0, six),
                keys(0, [0; 6]),
                mouse(0, 10, 5),
                mouse(1, 0, 0),
                mouse(0, 0, 0),
                keys(SHIFT, [A + 6, 0, 0, 0, 0, 0]), // Shift+G, never released by the keyboard
                Step::Unplug,
            ]),
            PHASE_REPLUG => self.script.extend([Step::Replug, keys(0, [A + 7, 0, 0, 0, 0, 0]), keys(0, [0; 6])]),
            PHASE_HOST_ERROR => self.script.extend([keys(CTRL, [A + 2, 0, 0, 0, 0, 0]), Step::HostError]), // Ctrl+C, never released
            other => self.fault(format!("script phase {other} does not exist")),
        }
        self.advance_script(mem);
    }

    /// Does the steps that can be done now. A report joins its device's queue at once; a plug
    /// event or an error waits until the driver has taken and finished every report before it.
    fn advance_script(&mut self, mem: &impl GuestMem) {
        loop {
            let report = match self.script.front() {
                None => return,
                Some(step) => matches!(step, Step::Report(..)),
            };
            if !report && (self.owed != 0 || self.devs.iter().any(|d| !d.reports.is_empty())) {
                return;
            }
            match self.script.pop_front() {
                Some(Step::Report(d, bytes)) => {
                    self.devs[d].reports.push_back(bytes);
                    self.deliver_all(mem);
                }
                Some(Step::Unplug) => {
                    self.unplug_root(mem, HUB2_ROOT);
                    self.unplug_root(mem, HUB3_ROOT);
                    self.deliver_all(mem);
                }
                Some(Step::Replug) => {
                    self.plug_root(mem, HUB2_ROOT, HUB2);
                    self.plug_root(mem, HUB3_ROOT, HUB3);
                }
                Some(Step::HostError) => {
                    self.stats.host_errors += 1;
                    self.usbcmd &= !CMD_RUN;
                    self.usbsts |= STS_HSE | STS_HCH;
                }
                None => return,
            }
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use host::MockUsb;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod host {
    use super::*;
    use crate::mock_nv::ECAM_PHYS;
    use crate::mock_r8125::Msi;
    use crate::virtio_mmio::GuestRam;
    use makepad_os_core::pci::ecam_offset;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Instant;

    /// The mock controller in a running machine. Every guest access is served in its own
    /// exit, under the device's lock.
    pub struct MockUsb {
        model: Mutex<MockXhci>,
        ram: GuestRam,
        irq: Msi,
        started: Instant,
    }

    impl MockUsb {
        /// The controller's page of the ECAM window.
        pub const ECAM_PAGE: u64 = ECAM_PHYS + ecam_offset(0, DEVFN.0, DEVFN.1, DEVFN.2);

        pub fn new(ram: GuestRam, vm_fd: i32) -> Self {
            Self { model: Mutex::new(MockXhci::new()), ram, irq: Msi { vm_fd }, started: Instant::now() }
        }

        fn model(&self) -> MutexGuard<'_, MockXhci> {
            let mut model = self.model.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            model.set_now(self.started.elapsed().as_nanos() as u64);
            model
        }

        /// One guest access in the controller's windows; false when `addr` is in neither.
        pub fn mmio(&self, addr: u64, is_write: bool, data: &mut [u8]) -> bool {
            let within = |base: u64, size: u64| addr.checked_sub(base).filter(|&off| off < size);
            if let Some(off) = within(BAR0_PHYS, BAR0_LEN) {
                let mut usb = self.model();
                if is_write {
                    usb.bar0_write(off as u32, data, &self.ram, &self.irq);
                } else {
                    usb.bar0_read(off as u32, data, &self.irq);
                }
            } else if let Some(off) = within(Self::ECAM_PAGE, 0x1000) {
                let mut usb = self.model();
                access_dwords(off, data, is_write, |at, value| match value {
                    None => usb.pci.cfg_read32(at as u16),
                    Some(v) => {
                        usb.pci.cfg_write32(at as u16, v, &self.irq);
                        0
                    }
                });
            } else {
                return false;
            }
            true
        }

        /// The controller's last line, and whether the driver did nothing a controller does
        /// not take, nothing was written while it was halted, and BAR0 is where the monitor
        /// routes it.
        pub fn report(&self) -> (String, bool) {
            let usb = self.model();
            let s = usb.stats;
            let faults = if usb.faults().is_empty() { String::new() } else { format!(" ({})", usb.faults().join("; ")) };
            let line = format!(
                "resets={} handoffs={} addressed={} slots_disabled={} slots_in_use={} reports={} events={} host_errors={} script_left={} dma_writes_while_off={} driver_faults={}{faults} msi={}",
                s.resets,
                s.handoffs,
                s.addressed,
                s.slots_disabled,
                usb.slots_in_use(),
                s.reports,
                s.events,
                s.host_errors,
                usb.script_left(),
                s.dma_writes_while_off,
                s.faults,
                usb.pci.msis
            );
            (line, usb.violations() == 0 && usb.pci.bar0_in_place())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::VirtioInputEvent;
    use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
    use makepad_os_core::hal::HalError;
    use makepad_os_core::pci::{describe, ConfigAccess, PciAddr, PciBar, MSIX_CTRL_ENABLE, MSIX_ENTRY_ADDR_LO, MSIX_ENTRY_DATA, MSIX_ENTRY_VECTOR_CTRL, PCI_BAR_64BIT, PCI_CMD_BUS_MASTER, PCI_CMD_MEM_SPACE, PCI_COMMAND};
    use makepad_os_core::usb::{BTN_LEFT, REL_X, REL_Y};
    use makepad_os_core::virtio::{EV_KEY, EV_REL, EV_SYN};
    use makepad_os_core::xhci::mock_gate::SHAPE;
    use makepad_os_core::xhci::{halt_controller, Controller};
    use std::cell::{Cell, RefCell};

    const RAM_BASE: u64 = 0x10_0000;
    const MS: u64 = 1_000_000;
    const KEY_E: u16 = 18;
    const KEY_LEFTCTRL: u16 = 29;
    const KEY_A: u16 = 30;
    const KEY_D: u16 = 32;
    const KEY_F: u16 = 33;
    const KEY_G: u16 = 34;
    const KEY_H: u16 = 35;
    const KEY_LEFTSHIFT: u16 = 42;
    const KEY_C: u16 = 46;
    const KEY_B: u16 = 48;

    /// The machine around the model: 8 MiB of guest memory, the messages raised, a clock that
    /// moves only when the driver waits, and a count of the DMA buffers the driver holds.
    struct Bench {
        usb: RefCell<MockXhci>,
        ram: RefCell<Vec<u8>>,
        msis: Cell<u32>,
        dma_next: Cell<u64>,
        dma_live: Cell<i32>,
        now: Cell<u64>,
    }

    impl GuestMem for Bench {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            let ram = self.ram.borrow();
            let span = gpa.checked_sub(RAM_BASE).and_then(|at| ram.get(at as usize..)?.get(..dst.len()));
            span.map(|bytes| dst.copy_from_slice(bytes)).is_some()
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            let mut ram = self.ram.borrow_mut();
            let span = gpa.checked_sub(RAM_BASE).and_then(|at| ram.get_mut(at as usize..)?.get_mut(..src.len()));
            span.map(|bytes| bytes.copy_from_slice(src)).is_some()
        }
    }

    impl MsiSink for Bench {
        fn msi(&self, _addr: u64, _data: u32) {
            self.msis.set(self.msis.get() + 1);
        }
    }

    impl ConfigAccess for Bench {
        fn read32(&self, offset: u16) -> u32 {
            self.usb.borrow().pci.cfg_read32(offset)
        }
        fn write32(&self, offset: u16, value: u32) {
            self.usb.borrow_mut().pci.cfg_write32(offset, value, self)
        }
    }

    impl Bench {
        fn new() -> Self {
            Self { usb: RefCell::new(MockXhci::new()), ram: RefCell::new(vec![0u8; 8 << 20]), msis: Cell::new(0), dma_next: Cell::new(RAM_BASE), dma_live: Cell::new(0), now: Cell::new(1) }
        }

        /// What the kernel's PCI code does before the driver starts.
        fn powered() -> Self {
            let bench = Self::new();
            bench.write16(PCI_COMMAND, PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER);
            (&bench).w32(MSIX_AT + MSIX_ENTRY_ADDR_LO, 0xFEE0_0000);
            (&bench).w32(MSIX_AT + MSIX_ENTRY_DATA, 0x41);
            (&bench).w32(MSIX_AT + MSIX_ENTRY_VECTOR_CTRL, 0);
            bench.write16(crate::mock_nvme::CAP_MSIX as u16 + 2, MSIX_CTRL_ENABLE);
            bench
        }

        fn usb(&self) -> std::cell::RefMut<'_, MockXhci> {
            let mut usb = self.usb.borrow_mut();
            usb.set_now(self.now.get());
            usb
        }

        fn start(&self) -> Ctl<'_> {
            Controller::start(self, &mut Dma(self), &self).expect("the driver starts on the mock")
        }

        /// Pumps the driver as its kernel thread does (until it has nothing left, then again
        /// 100 ms later) until `done` says so; the events that came out.
        fn run<'a>(&'a self, ctl: &mut Ctl<'a>, mut done: impl FnMut(&Ctl<'a>, &[VirtioInputEvent]) -> bool) -> Vec<VirtioInputEvent> {
            let mut events = Vec::new();
            for _ in 0..200 {
                for spin in 0.. {
                    assert!(spin < 10_000, "pump never came to rest");
                    if !ctl.pump(&mut Dma(self), &self, &mut |e| events.push(e)) {
                        break;
                    }
                }
                if done(ctl, &events) {
                    return events;
                }
                self.now.set(self.now.get() + 100 * MS);
            }
            panic!("the driver did not get there in 20 s; events so far: {events:?}, faults: {:?}", self.usb.borrow().faults());
        }

        fn shape(ctl: &Ctl<'_>) -> [u8; 4] {
            let s = ctl.summary();
            [s.devices, s.keyboards, s.mice, s.hub_children]
        }

        fn left(&self) -> u32 {
            (&self).r32(REG_SCRIPT_LEFT)
        }

        fn clean(&self) {
            let usb = self.usb.borrow();
            assert_eq!((usb.faults(), usb.stats.faults, usb.stats.dma_writes_while_off), (&[][..], 0, 0), "the driver did nothing a controller does not take, and a halted controller wrote nothing");
        }
    }

    impl Mmio for &Bench {
        fn r8(&self, off: u32) -> u8 {
            let mut b = [0u8; 1];
            self.usb().bar0_read(off, &mut b, *self);
            b[0]
        }
        fn r16(&self, off: u32) -> u16 {
            let mut b = [0u8; 2];
            self.usb().bar0_read(off, &mut b, *self);
            u16::from_le_bytes(b)
        }
        fn r32(&self, off: u32) -> u32 {
            let mut b = [0u8; 4];
            self.usb().bar0_read(off, &mut b, *self);
            u32::from_le_bytes(b)
        }
        fn w8(&self, off: u32, v: u8) {
            self.usb().bar0_write(off, &[v], *self, *self)
        }
        fn w16(&self, off: u32, v: u16) {
            self.usb().bar0_write(off, &v.to_le_bytes(), *self, *self)
        }
        fn w32(&self, off: u32, v: u32) {
            self.usb().bar0_write(off, &v.to_le_bytes(), *self, *self)
        }
    }

    /// A span of the bench's guest memory, as the driver's DMA buffer.
    struct Buf<'a> {
        bench: &'a Bench,
        bus: u64,
        len: usize,
    }

    impl DmaMem for Buf<'_> {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            assert!(off + dst.len() <= self.len && GuestMem::read(self.bench, self.bus + off as u64, dst), "a DMA read outside the buffer");
        }
        fn write(&self, off: usize, src: &[u8]) {
            assert!(off + src.len() <= self.len && GuestMem::write(self.bench, self.bus + off as u64, src), "a DMA write outside the buffer");
        }
        fn r32(&self, off: usize) -> u32 {
            let mut le = [0u8; 4];
            self.read(off, &mut le);
            u32::from_le_bytes(le)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            let mut le = [0u8; 8];
            self.read(off, &mut le);
            u64::from_le_bytes(le)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }

    struct Dma<'a>(&'a Bench);

    impl<'a> DmaAlloc for Dma<'a> {
        type Buf = Buf<'a>;
        fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<Buf<'a>, HalError> {
            let len = bytes.max(1).next_multiple_of(4096);
            let bus = self.0.dma_next.get();
            self.0.dma_next.set(bus + len as u64);
            self.0.dma_live.set(self.0.dma_live.get() + 1);
            Ok(Buf { bench: self.0, bus, len })
        }
        fn free(&mut self, buf: Buf<'a>) {
            // Poisoned, so a controller that still reads it finds no valid ring.
            assert!(GuestMem::write(self.0, buf.bus, &vec![0xEE; buf.len]));
            self.0.dma_live.set(self.0.dma_live.get() - 1);
        }
    }

    impl Clock for &Bench {
        fn now_ns(&self) -> u64 {
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns.max(1));
        }
    }

    type Ctl<'a> = Controller<&'a Bench, Dma<'a>>;

    /// The key events (code, value) of the keyboard, and the events of the mouse.
    fn split(events: &[VirtioInputEvent]) -> (Vec<(u16, i32)>, Vec<(u16, u16, i32)>) {
        let keys = events.iter().filter(|e| e.event_type == EV_KEY && e.code < 0x100).map(|e| (e.code, e.value)).collect();
        let mouse = events.iter().filter(|e| e.event_type == EV_REL || e.event_type == EV_KEY && e.code >= 0x100).map(|e| (e.event_type, e.code, e.value)).collect();
        (keys, mouse)
    }

    #[test]
    fn mock_xhci_config_space_and_firmware_handoff_ok() {
        let bench = Bench::new();
        let d = describe(&bench, PciAddr::new(0, DEVFN.0, DEVFN.1, DEVFN.2));
        assert_eq!((d.vendor_id, d.device_id, d.class, d.subclass, d.prog_if), (PCI_VENDOR, PCI_DEVICE, 0x0C, 0x03, 0x30), "an xHCI controller with the gate's id");
        assert_eq!(d.bars[0], PciBar { phys: BAR0_PHYS, size: BAR0_LEN, flags: PCI_BAR_64BIT, _pad: 0 }, "BAR0: 64 KiB of 64-bit memory where the firmware put it");
        assert_eq!((d.msix_table_size, d.msix_table_bir, d.msix_table_offset), (8, 0, MSIX_AT), "MSI-X: 8 messages, the table in BAR0");
        assert_eq!((&bench).r32(0x20), u32::MAX, "the registers read as all ones without memory decoding");

        let bench = Bench::powered();
        assert_eq!(((&bench).r32(XECP) & LEGACY_BIOS_OWNED, (&bench).r32(XECP + 4) & LEGACY_SMI_ENABLES, (&bench).r32(REG_SCRIPT)), (LEGACY_BIOS_OWNED, LEGACY_SMI_ENABLES, MAGIC), "owned by its firmware, SMIs on; the script register answers");
        let before = bench.now.get();
        let mut ctl = bench.start();
        assert!(bench.now.get() - before >= FIRMWARE_RELEASE_NS, "the driver waited for the firmware to let go");
        let legsup = (&bench).r32(XECP);
        assert_eq!((legsup & LEGACY_BIOS_OWNED, legsup & LEGACY_OS_OWNED, (&bench).r32(XECP + 4) & LEGACY_SMI_ENABLES), (0, LEGACY_OS_OWNED, 0), "the kernel owns the controller and its SMIs are off");
        assert_eq!((ctl.root_ports(), bench.usb.borrow().stats.handoffs, bench.usb.borrow().stats.resets), (4, 1, 1), "four root ports, one hand-over, one reset");
        assert_eq!(bench.dma_live.get(), 6 + 2, "the controller's own buffers, with the scratchpad array and its pages");
        bench.run(&mut ctl, |ctl, _| Bench::shape(ctl) == SHAPE);
        assert!(bench.msis.get() > 0, "events raise the interrupter's message");
        assert_eq!((bench.usb.borrow().slots_in_use(), bench.usb.borrow().stats.addressed), (4, 4), "both halves of the hub, the keyboard and the mouse are addressed");
        bench.clean();
    }

    #[test]
    fn mock_xhci_script_input_unplug_replug_and_host_error_reach_the_driver() {
        let bench = Bench::powered();
        let mut ctl = bench.start();
        let idle = bench.dma_live.get();
        bench.run(&mut ctl, |ctl, _| Bench::shape(ctl) == SHAPE);
        let full = bench.dma_live.get();

        // Phase 1: keys, six at once and a roll-over, the mouse, then the hub is pulled with
        // Shift+G held.
        (&bench).w32(REG_SCRIPT, PHASE_INPUT_THEN_UNPLUG);
        let events = bench.run(&mut ctl, |ctl, _| bench.left() == 0 && Bench::shape(ctl) == [0; 4] && !ctl.input_starved());
        let (keys, mouse) = split(&events);
        let six = [KEY_A, KEY_B, KEY_C, KEY_D, KEY_E, KEY_F];
        let mut want = vec![(KEY_A, 1), (KEY_A, 0)];
        want.extend(six.map(|k| (k, 1)));
        want.extend(six.map(|k| (k, 0)));
        want.extend([(KEY_LEFTSHIFT, 1), (KEY_G, 1), (KEY_G, 0), (KEY_LEFTSHIFT, 0)]);
        assert_eq!(keys, want, "A; six keys down once (the roll-over report and the repeat change nothing) and up; Shift+G, released by the driver when the hub went");
        assert_eq!(mouse, [(EV_REL, REL_X, 10), (EV_REL, REL_Y, 5), (EV_KEY, BTN_LEFT, 1), (EV_KEY, BTN_LEFT, 0)], "the motion and the button");
        assert_eq!(events.last().map(|e| e.event_type), Some(EV_SYN), "every group of events ends in a SYN");
        assert_eq!(((&bench).r32(REG_SLOTS_IN_USE), bench.dma_live.get()), (0, idle), "the unplug left no slot enabled and no DMA buffer held");

        // Phase 2: the hub is back, and its keyboard types.
        (&bench).w32(REG_SCRIPT, PHASE_REPLUG);
        let events = bench.run(&mut ctl, |ctl, _| bench.left() == 0 && Bench::shape(ctl) == SHAPE);
        assert_eq!(split(&events), (vec![(KEY_H, 1), (KEY_H, 0)], vec![]), "key H from the keyboard that was plugged in again");
        assert_eq!(((&bench).r32(REG_SLOTS_IN_USE), bench.dma_live.get()), (4, full), "four slots again, and exactly the buffers of the first time");

        // Phase 3: the controller fails with Ctrl+C held.
        (&bench).w32(REG_SCRIPT, PHASE_HOST_ERROR);
        let events = bench.run(&mut ctl, |ctl, _| !ctl.is_running() && !ctl.owes_releases());
        assert_eq!(split(&events).0, [(KEY_LEFTCTRL, 1), (KEY_C, 1), (KEY_LEFTCTRL, 0), (KEY_C, 0)], "Ctrl+C, released by the driver when the controller stopped");
        assert!(ctl.is_quiet(), "the stopped controller confirmed its halt and reset");
        ctl.free(&mut Dma(&bench), true);
        assert_eq!(bench.dma_live.get(), 0, "every buffer went back");
        let stats = bench.usb.borrow().stats;
        assert_eq!((stats.reports, stats.host_errors, stats.addressed, stats.slots_disabled, bench.left()), (13, 1, 8, 4, 0), "13 reports, one error, two enumerations of four devices, four slots given back at the unplug");
        bench.clean();
    }

    #[test]
    fn mock_xhci_halted_controller_writes_nothing_and_the_next_kernel_takes_it() {
        let bench = Bench::powered();
        let mut ctl = bench.start();
        bench.run(&mut ctl, |ctl, _| Bench::shape(ctl) == SHAPE);
        // A kexec: the controller is stopped through its registers alone, with its devices
        // attached and their transfers queued.
        assert!(halt_controller(&&bench, &&bench), "the controller confirms halt and reset");
        let snapshot = (bench.ram.borrow().clone(), bench.usb.borrow().stats.dma_writes);
        (&bench).w32(REG_SCRIPT, PHASE_INPUT_THEN_UNPLUG);
        for slot in 0..=4 {
            (&bench).w32(DB + 4 * slot, if slot == 0 { 0 } else { 3 });
        }
        assert!(*bench.ram.borrow() == snapshot.0 && bench.usb.borrow().stats.dma_writes == snapshot.1, "halted, it writes nothing into memory: not for a doorbell, not for input");
        assert_eq!(((&bench).r32(REG_SLOTS_IN_USE), (&bench).r32(OP) & CMD_RUN, (&bench).r32(OP + 4) & STS_HCH), (0, 0, STS_HCH), "no slot, not running, halted");
        drop(ctl); // the old kernel's memory is the new kernel's now

        // The next kernel: the firmware is long gone, the devices are found again, and the
        // input that waited arrives.
        let mut ctl = bench.start();
        let events = bench.run(&mut ctl, |ctl, _| bench.left() == 0 && Bench::shape(ctl) == [0; 4]);
        assert_eq!(split(&events).0.len(), 2 + 12 + 4, "the script played through the new driver");
        let stats = bench.usb.borrow().stats;
        assert_eq!((stats.handoffs, stats.resets, stats.addressed), (1, 3, 8), "one hand-over by the firmware, three resets (start, kexec, start), two enumerations");
        bench.clean();
    }
}
