use super::client::{AttachedDevice, IsochDone, PipeId, UsbHostClient};
use super::trb::{
    self, endpoint_context, ep0_context, interrupt_in_context, portsc_write, slot_context, EventRing, Ring, Route, Trb, CC_CONTEXT_STATE, CC_MISSED_SERVICE, CC_NO_SLOTS, CC_PARAMETER_ERROR, CC_RING_OVERRUN,
    CC_RING_UNDERRUN, CC_SHORT_PACKET, CC_SLOT_NOT_ENABLED, CC_STALL, CC_SUCCESS, CC_TRANSACTION, CMD_HCRST, CMD_INTE, CMD_RUN, EP_BULK_IN, EP_BULK_OUT, EP_CONTROL, EP_INTERRUPT_IN, EP_INTERRUPT_OUT,
    EP_ISOCH_IN, EP_ISOCH_OUT, EXT_CAP_LEGACY, EXT_CAP_PROTOCOL, IMAN_IE, IMAN_IP, LEGACY_BIOS_OWNED, LEGACY_OS_OWNED, LEGACY_SMI_ENABLES, LEGACY_SMI_EVENTS, PAGE, PORT_CCS, PORT_CHANGES, PORT_CSC, PORT_PED,
    PORT_PP, PORT_PR, PORT_PRC, PORT_WPR, PORT_WRC, RT_MFINDEX, STS_EINT, STS_HCH, STS_HSE, STS_PCD, TRB_CHAIN, TRB_DIR_IN, TRB_IDT, TRB_IOC, TRB_ISP, TRB_SIA, TRB_TOGGLE,
};
use super::note_log::NoteLog;
use super::transfer::Pipe;
use super::{legacy_handoff, protocol_ports, Controller, Device, Fault, IntIn, Note, Step, Summary, MAX_CLIENT_PIPES, MAX_INT_ENDPOINTS, MAX_SLOTS, MS, RETRY_NS};
use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::hal::HalError;
use crate::safe_hw::{IsochStatus, IsochStreamConfig, UsbDeviceCap, UsbError};
use crate::usb::{
    EndpointDesc, HubDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed, DESC_CONFIG, DESC_DEVICE, LINK_INACTIVE, MAX_REPORT_EVENTS, PORT_CHANGE_CONNECTION, PORT_CHANGE_RESET, PORT_FEAT_BH_RESET, PORT_FEAT_POWER,
    PORT_FEAT_RESET, REL_X, REL_Y,
};
use crate::virtio::{VirtioInputEvent, EV_KEY, EV_REL, EV_SYN};
use core::alloc::Layout;
use core::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::format;
use std::rc::Rc;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

// --- device-visible memory -----------------------------------------------------------------------

const BUS_BASE: u64 = 0x1000_0000;

/// Every DMA buffer, one after the other; bus address = `BUS_BASE` + offset. Whoever reads
/// or writes by bus address (the mock controller) is checked against the live buffers, so
/// a controller told about memory that was given back fails the test.
struct Arena {
    bytes: Vec<u8>,
    live: Vec<(usize, usize)>,
    /// Allocations still allowed (`None`: any number).
    budget: Option<usize>,
}

impl Arena {
    fn at(&self, bus: u64, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let off = bus.wrapping_sub(BUS_BASE) as usize;
        assert!(
            self.live.iter().any(|&(o, l)| off >= o && off + len <= o + l),
            "{} bytes at bus {:#x} are in no live DMA buffer",
            len,
            bus
        );
        off
    }
    fn read(&self, bus: u64, dst: &mut [u8]) {
        if dst.is_empty() {
            return;
        }
        let o = self.at(bus, dst.len());
        dst.copy_from_slice(&self.bytes[o..o + dst.len()]);
    }
    fn r32(&self, bus: u64) -> u32 {
        let o = self.at(bus, 4);
        u32::from_le_bytes(self.bytes[o..o + 4].try_into().unwrap())
    }
    fn r64(&self, bus: u64) -> u64 {
        let o = self.at(bus, 8);
        u64::from_le_bytes(self.bytes[o..o + 8].try_into().unwrap())
    }
    fn write(&mut self, bus: u64, src: &[u8]) {
        if src.is_empty() {
            return;
        }
        let o = self.at(bus, src.len());
        self.bytes[o..o + src.len()].copy_from_slice(src);
    }
    fn w32(&mut self, bus: u64, v: u32) {
        self.write(bus, &v.to_le_bytes())
    }
    fn trb(&self, bus: u64) -> Trb {
        Trb { param: self.r64(bus), status: self.r32(bus + 8), control: self.r32(bus + 12) }
    }
    fn put_trb(&mut self, bus: u64, t: Trb) {
        self.write(bus, &t.param.to_le_bytes());
        self.w32(bus + 8, t.status);
        self.w32(bus + 12, t.control);
    }
}

type Mem = Rc<RefCell<Arena>>;

fn new_mem() -> Mem {
    Rc::new(RefCell::new(Arena { bytes: Vec::new(), live: Vec::new(), budget: None }))
}

struct MockDma(Mem);

struct MockBuf {
    mem: Mem,
    off: usize,
    len: usize,
}

impl MockBuf {
    fn span(&self, off: usize, len: usize) -> usize {
        assert!(off + len <= self.len, "{} bytes at {} in a buffer of {}", len, off, self.len);
        self.off + off
    }
}

impl DmaMem for MockBuf {
    fn bus(&self) -> u64 {
        BUS_BASE + self.off as u64
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let at = self.span(off, dst.len());
        dst.copy_from_slice(&self.mem.borrow().bytes[at..at + dst.len()]);
    }
    fn write(&self, off: usize, src: &[u8]) {
        let at = self.span(off, src.len());
        self.mem.borrow_mut().bytes[at..at + src.len()].copy_from_slice(src);
    }
    fn r32(&self, off: usize) -> u32 {
        let mut b = [0; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes())
    }
    fn r64(&self, off: usize) -> u64 {
        let mut b = [0; 8];
        self.read(off, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, off: usize, v: u64) {
        self.write(off, &v.to_le_bytes())
    }
}

impl DmaAlloc for MockDma {
    type Buf = MockBuf;

    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<MockBuf, HalError> {
        let mut m = self.0.borrow_mut();
        if let Some(left) = m.budget.as_mut() {
            if *left == 0 {
                return Err(HalError::OutOfMemory);
            }
            *left -= 1;
        }
        let len = bytes.max(1).next_multiple_of(PAGE);
        let off = m.bytes.len();
        m.bytes.resize(off + len, 0);
        m.live.push((off, len));
        Ok(MockBuf { mem: self.0.clone(), off, len })
    }

    fn free(&mut self, buf: MockBuf) {
        let mut m = self.0.borrow_mut();
        let at = m.live.iter().position(|&(o, _)| o == buf.off).expect("a buffer is given back once");
        m.live.swap_remove(at);
        m.bytes[buf.off..buf.off + buf.len].fill(0xEE);
    }
}

/// The system heap, which refuses a thread the blocks its `REFUSED` names.
#[allow(unsafe_code)]
mod heap {
    use core::alloc::{GlobalAlloc, Layout};
    use core::cell::Cell;
    use std::alloc::System;

    std::thread_local! {
        pub static REFUSED: Cell<Option<Layout>> = const { Cell::new(None) };
    }

    struct Heap;

    // SAFETY: every block is `System`'s; a refused one is a null pointer, as the contract allows.
    unsafe impl GlobalAlloc for Heap {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if REFUSED.try_with(Cell::get).ok().flatten() == Some(layout) {
                return core::ptr::null_mut();
            }
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    #[global_allocator]
    static HEAP: Heap = Heap;
}

/// Time passes only in `wait`.
struct MockClock(Rc<Cell<u64>>);

impl Clock for MockClock {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
    fn wait(&self, ns: u64) {
        self.0.set(self.0.get() + ns.max(1));
    }
}

// --- mock USB devices ----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Keyboard,
    Mouse,
    Hub,
    Storage,
    Custom,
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
    connection_on_reset: bool,
}

struct UsbDev {
    kind: Kind,
    speed: UsbSpeed,
    at: Place,
    slot: u8,
    configured: u8,
    boot: bool,
    idle: bool,
    depth: Option<u16>,
    reports: VecDeque<Vec<u8>>,
    stall_in: u32,
    error_in: u32,
    refuse: Vec<(u8, u8)>,
    refuse_once: VecDeque<(u8, u8)>,
    halt_clears: u32,
    ports: Vec<HubPort>,
    port_resets: u32,
    // Extended class-device simulation fields:
    custom_config: Vec<u8>,
    alt_settings: [u8; 8],
    control_out_rx: Vec<(SetupPacket, Vec<u8>)>,
    bulk_in_queue: VecDeque<Vec<u8>>,
    bulk_out_rx: Vec<Vec<u8>>,
    bulk_loopback: bool,
    bulk_stall_once: u32,
    zlp_out_count: u32,
    int_out_rx: Vec<Vec<u8>>,
    isoch_in_queue: VecDeque<Vec<u8>>,
    isoch_out_rx: Vec<Vec<u8>>,
    isoch_out_budget: usize,
    isoch_in_errors: VecDeque<u8>,
    isoch_out_errors: VecDeque<u8>,
}

impl UsbDev {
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
        if self.kind == Kind::Custom && !self.custom_config.is_empty() {
            return self.custom_config.clone();
        }
        let interval = if matches!(self.speed, UsbSpeed::Low | UsbSpeed::Full) { 10 } else { 4 };
        let mut body = match self.kind {
            Kind::Keyboard => vec![9, 4, 0, 0, 1, 3, 1, 1, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, 7, 5, 0x81, 3, 8, 0, interval],
            Kind::Mouse => vec![9, 4, 0, 0, 1, 3, 1, 2, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 52, 0, 7, 5, 0x81, 3, 4, 0, interval],
            Kind::Hub => vec![9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 2, 0, 12],
            Kind::Storage | Kind::Custom => vec![9, 4, 0, 0, 2, 8, 6, 0x50, 0, 7, 5, 0x81, 2, 0, 2, 0, 7, 5, 0x02, 2, 0, 2, 0],
        };
        if self.speed.is_super() && !matches!(self.kind, Kind::Storage | Kind::Custom) {
            body.extend([6, 0x30, 0, 0, 8, 0]);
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

    fn change_bitmap(&self) -> Vec<u8> {
        let mut bits = 0u16;
        for (i, port) in self.ports.iter().enumerate() {
            bits |= u16::from(port.change != 0) << (i + 1);
        }
        bits.to_le_bytes()[..(self.ports.len() + 8) / 8].to_vec()
    }
}

// --- the mock controller -------------------------------------------------------------------------

const M_SLOTS: u32 = 16;
const M_OP: u32 = 0x20;
const M_PORTS: u32 = M_OP + 0x400;
const M_RT: u32 = 0x600;
const M_IR: u32 = M_RT + 0x20;
const M_DB: u32 = 0x800;
const M_XECP: u32 = 0x900;
const USB_NAME: u32 = 0x2042_5355;

const EP_OFF: u8 = 0;
const EP_RUN: u8 = 1;
const EP_HALT: u8 = 2;
const EP_STOP: u8 = 3;

#[derive(Clone, Copy, Default)]
struct Ep {
    state: u8,
    ep_type: u8,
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
    resets: u32,
    warm_resets: u32,
    failed_link: bool,
}

struct Hc {
    mem: Mem,
    now: Rc<Cell<u64>>,
    csz: bool,
    pads: u32,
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
    bios_release: Option<u64>,
    asked_at: Option<u64>,
    cmd_at: u64,
    cmd_cycle: bool,
    ev_index: usize,
    ev_cycle: bool,
    ports: Vec<RootPort>,
    slots: Vec<Option<Slot>>,
    devs: Vec<UsbDev>,
    hc_resets: u32,
    mute: bool,
    stuck_reset: bool,
    /// Run/stop alone does not halt it.
    stuck_run: bool,
    faults: Vec<String>,
    log: Vec<String>,
    /// Recorded Configure Endpoint Drop/Add/Entries tuples for verification.
    cfg_history: Vec<(u32, u32, u32)>,
    /// Recorded Bulk/Isoch TD TRB metadata (`(len, td_size, chain, ioc, isp)`) for 64K split checks.
    td_trb_log: Vec<(u32, u32, bool, bool, bool)>,
}

impl Hc {
    fn fault(&mut self, what: String) {
        self.faults.push(what);
    }

    fn ctx_size(&self) -> u64 {
        if self.csz { 64 } else { 32 }
    }

    fn words<const N: usize>(&self, bus: u64) -> [u32; N] {
        let m = self.mem.borrow();
        core::array::from_fn(|i| m.r32(bus + 4 * i as u64))
    }

    fn read(&mut self, off: u32) -> u32 {
        let usb2 = self.ports.iter().filter(|p| !p.usb3).count() as u32;
        let usb3 = self.ports.len() as u32 - usb2;
        match off {
            0x00 => 0x0100_0000 | M_OP,
            0x04 => M_SLOTS | 1 << 8 | (self.ports.len() as u32) << 24,
            0x08 => (self.pads & 0x1F) << 27 | (self.pads >> 5) << 21,
            0x10 => 1 | u32::from(self.csz) << 2 | (M_XECP / 4) << 16,
            0x14 => M_DB,
            0x18 => M_RT,
            0x20 => self.usbcmd,
            0x24 => self.usbsts,
            0x28 => 1,
            0x58 => self.config,
            o if (M_PORTS..M_PORTS + 16 * self.ports.len() as u32).contains(&o) && o % 16 == 0 => self.ports[((o - M_PORTS) / 16) as usize].sc,
            o if o == M_RT + RT_MFINDEX => ((self.now.get() / 125_000) & 0x3FFF) as u32,
            o if o == M_IR => self.iman,
            o if o == M_IR + 0x18 => self.erdp as u32,
            o if o == M_XECP => {
                if let (Some(after), Some(asked)) = (self.bios_release, self.asked_at) {
                    if self.now.get() >= asked + after {
                        self.legsup &= !LEGACY_BIOS_OWNED;
                    }
                }
                self.legsup
            }
            o if o == M_XECP + 4 => self.legctl,
            o if o == M_XECP + 0x10 => EXT_CAP_PROTOCOL | 4 << 8 | 2 << 24,
            o if o == M_XECP + 0x14 || o == M_XECP + 0x24 => USB_NAME,
            o if o == M_XECP + 0x18 => 1 | usb2 << 8,
            o if o == M_XECP + 0x20 => EXT_CAP_PROTOCOL | 3 << 24,
            o if o == M_XECP + 0x28 => (usb2 + 1) | usb3 << 8,
            _ => {
                self.fault(format!("a read of register {:#x}", off));
                0
            }
        }
    }

    fn write(&mut self, off: u32, v: u32) {
        let lo = |old: u64| old & !0xFFFF_FFFF | u64::from(v);
        let hi = |old: u64| old & 0xFFFF_FFFF | u64::from(v) << 32;
        match off {
            0x20 => {
                if v & CMD_HCRST != 0 {
                    if self.stuck_reset {
                        self.usbcmd |= CMD_HCRST;
                    } else {
                        self.reset();
                    }
                    return;
                }
                self.usbcmd = v | self.usbcmd & CMD_HCRST;
                if v & CMD_RUN != 0 {
                    self.usbsts &= !STS_HCH;
                } else if !self.stuck_run {
                    self.usbsts |= STS_HCH;
                }
            }
            0x24 => self.usbsts &= !(v & (STS_EINT | STS_PCD)),
            0x38 | 0x3C => {
                if self.usbcmd & CMD_RUN != 0 {
                    self.fault(format!("the command ring register written while running"));
                }
                self.crcr = if off == 0x38 { lo(self.crcr) } else { hi(self.crcr) };
                self.cmd_at = self.crcr & !0x3F;
                self.cmd_cycle = self.crcr & 1 != 0;
            }
            0x50 => self.dcbaap = lo(self.dcbaap),
            0x54 => self.dcbaap = hi(self.dcbaap),
            0x58 => {
                if v & 0xFF > M_SLOTS {
                    self.fault(format!("{} slots enabled of {}", v & 0xFF, M_SLOTS));
                }
                self.config = v;
            }
            o if (M_PORTS..M_PORTS + 16 * self.ports.len() as u32).contains(&o) && o % 16 == 0 => self.write_portsc(((o - M_PORTS) / 16) as usize, v),
            o if o == M_IR => self.iman = v & IMAN_IE | self.iman & IMAN_IP & !v,
            o if o == M_IR + 0x04 => self.imod = v,
            o if o == M_IR + 0x08 => self.erstsz = v,
            o if o == M_IR + 0x10 => self.erstba = lo(self.erstba),
            o if o == M_IR + 0x14 => self.erstba = hi(self.erstba),
            o if o == M_IR + 0x18 => self.erdp = lo(self.erdp) & !0xF | self.erdp & 8 & !u64::from(v),
            o if o == M_IR + 0x1C => self.erdp = hi(self.erdp),
            o if o == M_DB => {
                if v != 0 {
                    self.fault(format!("the command doorbell written with {}", v));
                }
                self.run_commands();
            }
            o if (M_DB + 4..=M_DB + 4 * M_SLOTS).contains(&o) && o % 4 == 0 => self.doorbell(((o - M_DB) / 4) as u8, v as u8),
            o if o == M_XECP => {
                self.legsup = self.legsup & 0xFFFF | v & (LEGACY_BIOS_OWNED | LEGACY_OS_OWNED);
                if v & LEGACY_OS_OWNED != 0 && self.asked_at.is_none() {
                    self.asked_at = Some(self.now.get());
                }
            }
            o if o == M_XECP + 4 => self.legctl = v & !LEGACY_SMI_EVENTS | self.legctl & LEGACY_SMI_EVENTS & !v,
            _ => self.fault(format!("a write of {:#x} to register {:#x}", v, off)),
        }
    }

    fn reset(&mut self) {
        self.hc_resets += 1;
        self.usbcmd = 0;
        self.usbsts = STS_HCH;
        (self.crcr, self.dcbaap, self.config, self.iman, self.imod, self.erstsz, self.erstba, self.erdp) = (0, 0, 0, 0, 0, 0, 0, 0);
        (self.ev_index, self.ev_cycle) = (0, true);
        for slot in self.slots.iter_mut() {
            *slot = None;
        }
        for dev in self.devs.iter_mut() {
            dev.slot = 0;
        }
        for port in self.ports.iter_mut() {
            port.sc = 0;
        }
    }

    fn write_portsc(&mut self, i: usize, v: u32) {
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
            if self.ports[i].dev.is_some() {
                self.root_connect(i);
            }
        }
        if v & (PORT_PR | PORT_WPR) != 0 {
            let warm = v & PORT_WPR != 0;
            let port = &mut self.ports[i];
            if warm {
                port.warm_resets += 1;
            } else {
                port.resets += 1;
            }
            if let Some(d) = port.dev {
                port.failed_link = false;
                port.sc = port.sc & !(0xF << 5 | 0xF << 10) | PORT_PED | PORT_PRC | if warm { PORT_WRC } else { 0 } | (self.devs[d].speed as u32) << 10;
                (self.devs[d].configured, self.devs[d].boot, self.devs[d].idle) = (0, false, false);
                self.port_event(i);
            }
        }
    }

    fn root_connect(&mut self, i: usize) {
        let port = &mut self.ports[i];
        let Some(d) = port.dev else { return };
        port.sc |= PORT_CCS | PORT_CSC;
        if port.usb3 && port.failed_link {
            port.sc |= u32::from(LINK_INACTIVE) << 5;
        } else if port.usb3 {
            port.sc |= PORT_PED | (self.devs[d].speed as u32) << 10;
        }
        self.port_event(i);
    }

    fn port_event(&mut self, i: usize) {
        self.post(Trb { param: (i as u64 + 1) << 24, status: 1 << 24, control: trb::EV_PORT << 10 });
    }

    fn post(&mut self, t: Trb) {
        if self.usbcmd & CMD_RUN == 0 {
            return;
        }
        let mem = self.mem.clone();
        let mut m = mem.borrow_mut();
        let (seg, size) = (m.r64(self.erstba), m.r32(self.erstba + 8) as usize);
        let next = (self.ev_index + 1) % size;
        if seg + 16 * next as u64 == self.erdp & !0xF {
            self.faults.push(format!("the event ring is full"));
            return;
        }
        m.put_trb(seg + 16 * self.ev_index as u64, Trb { control: t.control & !1 | u32::from(self.ev_cycle), ..t });
        self.ev_index = next;
        if next == 0 {
            self.ev_cycle = !self.ev_cycle;
        }
        self.usbsts |= STS_EINT;
        self.iman |= IMAN_IP;
        self.erdp |= 8;
    }

    fn transfer_event(&mut self, slot: u8, dci: u8, at: u64, code: u8, residual: u32) {
        self.post(Trb {
            param: at,
            status: residual | u32::from(code) << 24,
            control: trb::EV_TRANSFER << 10 | u32::from(slot) << 24 | u32::from(dci) << 16,
        });
    }

    fn fetch(&self, at: &mut u64, cycle: &mut bool) -> Option<(Trb, u64)> {
        let m = self.mem.borrow();
        for _ in 0..2 {
            let t = m.trb(*at);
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

    fn run_commands(&mut self) {
        if self.usbcmd & CMD_RUN == 0 || self.mute {
            return;
        }
        loop {
            let (mut at, mut cycle) = (self.cmd_at, self.cmd_cycle);
            let Some((t, addr)) = self.fetch(&mut at, &mut cycle) else { break };
            (self.cmd_at, self.cmd_cycle) = (at, cycle);
            let (code, slot) = self.exec(t);
            self.post(Trb { param: addr, status: u32::from(code) << 24, control: trb::EV_COMMAND << 10 | u32::from(slot) << 24 });
        }
        self.deliver_all();
    }

    fn slot(&mut self, slot: u8) -> Option<&mut Slot> {
        self.slots.get_mut(usize::from(slot).wrapping_sub(1))?.as_mut()
    }

    fn exec(&mut self, t: Trb) -> (u8, u8) {
        let slot = t.slot();
        let dci = usize::from(t.endpoint());
        let size = self.ctx_size();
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
                self.log.push(format!("disable slot={}", slot));
                (CC_SUCCESS, slot)
            }
            trb::ADDRESS_DEVICE => {
                let add = self.mem.borrow().r32(t.param + 4);
                let sc: [u32; 4] = self.words(t.param + size);
                let ep: [u32; 5] = self.words(t.param + 2 * size);
                let (route, speed, root) = (sc[0] & 0xF_FFFF, sc[0] >> 20 & 0xF, (sc[1] >> 16) as u8);
                let Some(d) = self.resolve(root, route).filter(|&d| self.reachable(d)) else { return (CC_TRANSACTION, slot) };
                let tt = self.expected_tt(d);
                if add != 3 || sc[0] >> 27 != 1 || speed != self.devs[d].speed as u32 || sc[2] & 0xFFFF != tt {
                    self.fault(format!("Address Device: add {:#x}, slot context {:x?}, device speed {:?}, translator {:#06x}", add, sc, self.devs[d].speed, tt));
                }
                if ep[1] >> 3 & 7 != EP_CONTROL || ep[1] >> 16 != u32::from(self.devs[d].speed.default_max_packet0()) {
                    self.fault(format!("Address Device: endpoint 0 context {:x?}", ep));
                }
                let ring = u64::from(ep[2]) | u64::from(ep[3]) << 32;
                if let Some(s) = self.slot(slot) {
                    s.dev = Some(d);
                    s.eps[1] = Ep { state: EP_RUN, ep_type: EP_CONTROL as u8, at: ring & !0xF, cycle: ring & 1 != 0 };
                }
                self.devs[d].slot = slot;
                let out = self.mem.borrow().r64(self.dcbaap + 8 * u64::from(slot));
                let mut m = self.mem.borrow_mut();
                for (i, &w) in sc.iter().enumerate() {
                    m.w32(out + 4 * i as u64, w);
                }
                m.w32(out + 12, 2 << 27 | u32::from(slot));
                drop(m);
                self.log.push(format!("address slot={} root={} route={:#x} speed={} tt={:#06x}", slot, root, route, speed, sc[2] & 0xFFFF));
                (CC_SUCCESS, slot)
            }
            trb::EVALUATE_CONTEXT => {
                let add = self.mem.borrow().r32(t.param + 4);
                let ep: [u32; 5] = self.words(t.param + 2 * size);
                if add != 2 {
                    self.fault(format!("Evaluate Context with add flags {:#x}", add));
                }
                self.log.push(format!("evaluate slot={} packet={}", slot, ep[1] >> 16));
                (CC_SUCCESS, slot)
            }
            trb::CONFIGURE_ENDPOINT => {
                let drop_flags = self.mem.borrow().r32(t.param);
                let add = self.mem.borrow().r32(t.param + 4);
                let sc: [u32; 4] = self.words(t.param + size);
                let entries = sc[0] >> 27;
                let Some(d) = self.slot(slot).and_then(|s| s.dev) else { return (CC_CONTEXT_STATE, slot) };
                if drop_flags & 3 != 0 || add & 1 == 0 || self.devs[d].configured == 0 {
                    self.fault(format!("Configure Endpoint: drop {:#x}, add {:#x}, device configuration {}", drop_flags, add, self.devs[d].configured));
                }
                self.cfg_history.push((drop_flags, add, entries));
                let is_super = self.devs[d].speed.is_super();
                for ep_dci in 2..32u64 {
                    if (drop_flags >> ep_dci) & 1 != 0 {
                        if let Some(s) = self.slot(slot) {
                            s.eps[ep_dci as usize] = Ep::default();
                        }
                    }
                }
                for ep_dci in 2..32u64 {
                    if add >> ep_dci & 1 == 0 {
                        continue;
                    }
                    let ep: [u32; 5] = self.words(t.param + (ep_dci + 1) * size);
                    let ep_type = ep[1] >> 3 & 7;
                    let cerr = ep[1] >> 1 & 3;
                    let mult = ep[0] >> 8 & 3;
                    let is_isoch = ep_type == EP_ISOCH_IN || ep_type == EP_ISOCH_OUT;
                    let is_in_type = matches!(ep_type, EP_ISOCH_IN | EP_BULK_IN | EP_INTERRUPT_IN);
                    let is_out_type = matches!(ep_type, EP_ISOCH_OUT | EP_BULK_OUT | EP_INTERRUPT_OUT);
                    let dci_matches_dir = (ep_dci & 1 == 1 && is_in_type) || (ep_dci & 1 == 0 && is_out_type);
                    if !dci_matches_dir || ep_dci > u64::from(entries) {
                        self.fault(format!("Configure Endpoint: endpoint {} context {:x?} with {} context entries", ep_dci, ep, entries));
                        return (CC_PARAMETER_ERROR, slot);
                    }
                    if is_isoch {
                        if cerr != 0 || (!is_super && mult != 0) {
                            self.fault(format!("Configure Endpoint: silicon invariant violated on Isoch ep {} (cerr={}, mult={}, super={})", ep_dci, cerr, mult, is_super));
                            return (CC_PARAMETER_ERROR, slot);
                        }
                    } else if cerr != 3 {
                        self.fault(format!("Configure Endpoint: non-Isoch ep {} has cerr={} != 3", ep_dci, cerr));
                        return (CC_PARAMETER_ERROR, slot);
                    }
                    let ring = u64::from(ep[2]) | u64::from(ep[3]) << 32;
                    if let Some(s) = self.slot(slot) {
                        s.eps[ep_dci as usize] = Ep { state: EP_RUN, ep_type: ep_type as u8, at: ring & !0xF, cycle: ring & 1 != 0 };
                    }
                    self.log.push(format!("endpoint slot={} dci={} interval={} packet={}", slot, ep_dci, ep[0] >> 16 & 0xFF, ep[1] >> 16));
                }
                // Check Context Entries covers all remaining active endpoints.
                let highest_active = self.slot(slot).map_or(1, |s| {
                    (2..32).rev().find(|&i| s.eps[i].state != EP_OFF).unwrap_or(1) as u32
                });
                if entries < highest_active {
                    self.fault(format!("Configure Endpoint: context entries {} < highest active DCI {}", entries, highest_active));
                }
                let (hub, ports, think) = (sc[0] >> 26 & 1, sc[1] >> 24, sc[2] >> 16 & 3);
                if self.devs[d].kind == Kind::Hub {
                    let want = u32::from(self.devs[d].speed == UsbSpeed::High);
                    if hub != 1 || ports != self.devs[d].ports.len() as u32 || think != want {
                        self.fault(format!("Configure Endpoint: a hub's slot context {:x?}", sc));
                    }
                    self.log.push(format!("hub slot={} ports={} ttt={}", slot, ports, think));
                } else if hub != 0 {
                    self.fault(format!("Configure Endpoint: slot {} is no hub", slot));
                }
                (CC_SUCCESS, slot)
            }
            trb::RESET_ENDPOINT | trb::STOP_ENDPOINT | trb::SET_TR_DEQUEUE => {
                let Some(ep) = self.slot(slot).map(|s| &mut s.eps[dci]) else { return (CC_CONTEXT_STATE, slot) };
                let (from, name) = match t.kind() {
                    trb::RESET_ENDPOINT => (EP_HALT, "reset-endpoint"),
                    trb::STOP_ENDPOINT => (EP_RUN, "stop-endpoint"),
                    _ => (EP_STOP, "set-dequeue"),
                };
                if ep.state != from {
                    return (CC_CONTEXT_STATE, slot);
                }
                ep.state = EP_STOP;
                if t.kind() == trb::SET_TR_DEQUEUE {
                    (ep.at, ep.cycle) = (t.param & !0xF, t.param & 1 != 0);
                }
                self.log.push(format!("{} slot={} dci={}", name, slot, dci));
                (CC_SUCCESS, slot)
            }
            other => {
                self.fault(format!("command {} is not one the driver may send", other));
                (5, slot)
            }
        }
    }

    fn resolve(&self, root: u8, route: u32) -> Option<usize> {
        let mut d = self.ports.get(usize::from(root).checked_sub(1)?)?.dev?;
        let mut rest = route;
        while rest != 0 {
            d = self.devs[d].ports.get((rest & 0xF) as usize - 1)?.dev?;
            rest >>= 4;
        }
        Some(d)
    }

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

    fn doorbell(&mut self, slot: u8, dci: u8) {
        let Some(ep) = self.slot(slot).map(|s| &mut s.eps[usize::from(dci) & 31]) else {
            self.fault(format!("a doorbell for slot {}, which is not enabled", slot));
            return;
        };
        match ep.state {
            EP_OFF => return self.fault(format!("a doorbell for slot {} endpoint {}, which is not configured", slot, dci)),
            EP_STOP => ep.state = EP_RUN,
            _ => {}
        }
        self.deliver_all();
    }

    fn deliver_all(&mut self) {
        for slot in 1..=M_SLOTS as u8 {
            if self.slot(slot).is_some() {
                self.run_control(slot);
                for dci in 2..32u8 {
                    let ep_type = self.slot(slot).map_or(0, |s| s.eps[usize::from(dci)].ep_type);
                    match u32::from(ep_type) {
                        EP_INTERRUPT_IN => self.run_interrupt(slot, dci),
                        EP_INTERRUPT_OUT => self.run_bulk_or_int_out(slot, dci, true),
                        EP_BULK_OUT => self.run_bulk_or_int_out(slot, dci, false),
                        EP_BULK_IN => self.run_bulk_in(slot, dci),
                        EP_ISOCH_IN => self.run_isoch(slot, dci, true),
                        EP_ISOCH_OUT => self.run_isoch(slot, dci, false),
                        _ => {}
                    }
                }
            }
        }
    }

    fn run_control(&mut self, slot: u8) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[1]))) else { return };
            if ep.state != EP_RUN {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some((setup_trb, setup_at)) = self.fetch(&mut at, &mut cycle) else { return };
            let setup = SetupPacket::from_u64(setup_trb.param);
            let want = match (setup.length, setup.device_to_host()) {
                (0, _) => 0,
                (_, false) => 2,
                (_, true) => 3,
            };
            if setup_trb.kind() != trb::SETUP || setup_trb.control & TRB_IDT == 0 || setup_trb.status & 0x1_FFFF != 8 || setup_trb.control >> 16 & 3 != want {
                return self.fault(format!("slot {}: a setup stage {:x?}", slot, setup_trb));
            }
            let mut data_trbs: Vec<(Trb, u64)> = Vec::new();
            if setup.length != 0 {
                let Some((first_data, first_at)) = self.fetch(&mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::DATA) else {
                    return self.fault(format!("slot {}: no data stage", slot));
                };
                let mut chain = first_data.control & TRB_CHAIN != 0;
                data_trbs.push((first_data, first_at));
                while chain {
                    let Some((next_t, next_at)) = self.fetch(&mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::NORMAL) else {
                        return self.fault(format!("slot {}: truncated chained data stage", slot));
                    };
                    chain = next_t.control & TRB_CHAIN != 0;
                    data_trbs.push((next_t, next_at));
                }
            }
            let Some((status, status_at)) = self.fetch(&mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::STATUS) else {
                return self.fault(format!("slot {}: no status stage", slot));
            };
            if (status.control & TRB_DIR_IN != 0) != (setup.length == 0 || !setup.device_to_host()) {
                self.fault(format!("slot {}: the status stage runs the wrong way", slot));
            }
            let mut out_payload = Vec::new();
            if !setup.device_to_host() && !data_trbs.is_empty() {
                for &(t, _) in &data_trbs {
                    if t.control & TRB_ISP != 0 {
                        self.fault(format!("slot {}: TRB_ISP must NOT be set on Control OUT Data TRB", slot));
                    }
                    if t.control & TRB_DIR_IN != 0 {
                        self.fault(format!("slot {}: TRB_DIR_IN set on Control OUT Data TRB", slot));
                    }
                    let len = (t.status & 0x1_FFFF) as usize;
                    let start = out_payload.len();
                    out_payload.resize(start + len, 0);
                    self.mem.borrow().read(t.param, &mut out_payload[start..]);
                }
            }
            let answer = if self.reachable(d) { self.request(d, setup, &out_payload) } else { Err(CC_TRANSACTION) };
            match answer {
                Err(code) => {
                    let fail_at = data_trbs.last().map_or(status_at, |&(_, a)| a).max(setup_at);
                    self.transfer_event(slot, 1, fail_at, code, u32::from(setup.length));
                    if let Some(s) = self.slot(slot) {
                        s.eps[1].state = EP_HALT;
                    }
                    return;
                }
                Ok(bytes) => {
                    if setup.device_to_host() && !data_trbs.is_empty() {
                        let mut off = 0usize;
                        for &(t, data_at) in &data_trbs {
                            let room = (t.status & 0x1_FFFF) as usize;
                            let avail = bytes.len().saturating_sub(off);
                            let n = avail.min(room);
                            if n > 0 {
                                self.mem.borrow_mut().write(t.param, &bytes[off..off + n]);
                            }
                            off += n;
                            if n < room && t.control & TRB_ISP != 0 {
                                self.transfer_event(slot, 1, data_at, CC_SHORT_PACKET, (room - n) as u32);
                                break;
                            }
                        }
                    }
                    if status.control & TRB_IOC != 0 {
                        self.transfer_event(slot, 1, status_at, CC_SUCCESS, 0);
                    }
                    if let Some(s) = self.slot(slot) {
                        (s.eps[1].at, s.eps[1].cycle) = (at, cycle);
                    }
                }
            }
        }
    }

    fn request(&mut self, d: usize, setup: SetupPacket, out_payload: &[u8]) -> Result<Vec<u8>, u8> {
        let key = (setup.request_type, setup.request);
        let dev = &mut self.devs[d];
        let hid = matches!(dev.kind, Kind::Keyboard | Kind::Mouse);
        let hub = dev.kind == Kind::Hub;
        let usb3 = dev.speed.is_super();
        let port = usize::from(setup.index).wrapping_sub(1);
        let on_port = hub && port < dev.ports.len();
        if dev.refuse.contains(&key) {
            return Err(CC_STALL);
        }
        if dev.refuse_once.front() == Some(&key) {
            dev.refuse_once.pop_front();
            return Err(CC_STALL);
        }
        match key {
            (0x80, 6) if setup.value >> 8 == u16::from(DESC_DEVICE) => Ok(dev.device_descriptor()),
            (0x80, 6) if setup.value >> 8 == u16::from(DESC_CONFIG) => Ok(dev.config_descriptor()),
            (0x00, 9) => {
                dev.configured = setup.value as u8;
                Ok(Vec::new())
            }
            (0x01, 11) => {
                // SET_INTERFACE
                if usize::from(setup.index) < dev.alt_settings.len() {
                    dev.alt_settings[usize::from(setup.index)] = setup.value as u8;
                }
                Ok(Vec::new())
            }
            (0x02, 1) => {
                dev.halt_clears += 1;
                Ok(Vec::new())
            }
            (0x21, 0x0B) if hid => {
                dev.boot = setup.value == 0;
                Ok(Vec::new())
            }
            (0x21, 0x0A) if hid => {
                dev.idle = true;
                Ok(Vec::new())
            }
            // Class Control OUT (e.g. SET_CUR) on Custom/Storage devices:
            (rt, _) if !setup.device_to_host() && (rt & 0x60 == 0x20) && matches!(dev.kind, Kind::Custom | Kind::Storage) => {
                dev.control_out_rx.push((setup, out_payload.to_vec()));
                Ok(Vec::new())
            }
            // Class Control IN echo of last Control OUT payload on Custom devices:
            (rt, _) if setup.device_to_host() && (rt & 0x60 == 0x20) && matches!(dev.kind, Kind::Custom | Kind::Storage) => {
                Ok(dev.control_out_rx.last().map(|(_, v)| v.clone()).unwrap_or_default())
            }
            (0xA0, 6) if hub && setup.value >> 8 == if usb3 { 0x2A } else { 0x29 } => Ok(dev.hub_descriptor()),
            (0x20, 12) if hub && usb3 => {
                dev.depth = Some(setup.value);
                Ok(Vec::new())
            }
            (0xA3, 0) if on_port => {
                let p = dev.ports[port];
                let child = p.dev.map(|c| self.devs[c].speed);
                let status = if usb3 {
                    u16::from(p.connected) | u16::from(p.enabled) << 1 | u16::from(p.powered) << 9
                } else {
                    u16::from(p.connected) | u16::from(p.enabled) << 1 | u16::from(p.powered) << 8 | u16::from(child == Some(UsbSpeed::Low)) << 9 | u16::from(child == Some(UsbSpeed::High)) << 10
                };
                Ok([status.to_le_bytes(), p.change.to_le_bytes()].concat())
            }
            (0x23, 3) if on_port => {
                match setup.value {
                    PORT_FEAT_POWER if !dev.ports[port].powered => {
                        let p = &mut dev.ports[port];
                        p.powered = true;
                        if p.dev.is_some() {
                            p.connected = true;
                            p.enabled = usb3;
                            p.change |= PORT_CHANGE_CONNECTION;
                        }
                    }
                    PORT_FEAT_RESET | PORT_FEAT_BH_RESET => {
                        dev.port_resets += 1;
                        let p = &mut dev.ports[port];
                        if p.dev.is_some() {
                            p.enabled = true;
                            p.change |= PORT_CHANGE_RESET;
                            if p.connection_on_reset {
                                p.change |= PORT_CHANGE_CONNECTION;
                            }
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
                dev.ports[port].change &= !(1 << change_bit);
                Ok(Vec::new())
            }
            _ => Err(CC_STALL),
        }
    }

    fn run_interrupt(&mut self, slot: u8, dci: u8) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[usize::from(dci)]))) else { return };
            if ep.state != EP_RUN {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some((t, addr)) = self.fetch(&mut at, &mut cycle) else { return };
            if t.kind() != trb::NORMAL || t.control & TRB_IOC == 0 {
                return self.fault(format!("slot {} endpoint {}: transfer {:x?}", slot, dci, t));
            }
            let room = (t.status & 0x1_FFFF) as usize;
            let reachable = self.reachable(d);
            let dev = &mut self.devs[d];
            let hub = dev.kind == Kind::Hub;
            let outcome = if !reachable {
                Err(CC_TRANSACTION)
            } else if dev.stall_in > 0 {
                dev.stall_in -= 1;
                Err(CC_STALL)
            } else if dev.error_in > 0 {
                dev.error_in -= 1;
                Err(CC_TRANSACTION)
            } else if hub {
                let bits = dev.change_bitmap();
                if bits.iter().all(|&b| b == 0) {
                    return;
                }
                Ok(bits)
            } else {
                match dev.reports.pop_front() {
                    Some(report) => Ok(report),
                    None => return,
                }
            };
            match outcome {
                Ok(bytes) => {
                    let n = bytes.len().min(room);
                    self.mem.borrow_mut().write(t.param, &bytes[..n]);
                    self.transfer_event(slot, dci, addr, if n < room { CC_SHORT_PACKET } else { CC_SUCCESS }, (room - n) as u32);
                    if let Some(s) = self.slot(slot) {
                        (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
                    }
                    if hub {
                        return;
                    }
                }
                Err(code) => {
                    self.transfer_event(slot, dci, addr, code, room as u32);
                    if let Some(s) = self.slot(slot) {
                        s.eps[usize::from(dci)].state = EP_HALT;
                    }
                    return;
                }
            }
        }
    }

    fn fetch_td(&mut self, at: &mut u64, cycle: &mut bool, first_kind: u32) -> Option<Vec<(Trb, u64)>> {
        let mut td = Vec::new();
        loop {
            let (t, addr) = self.fetch(at, cycle)?;
            let expected = if td.is_empty() { first_kind } else { trb::NORMAL };
            if t.kind() != expected {
                self.fault(format!("unexpected TRB kind {} (expected {})", t.kind(), expected));
                return None;
            }
            let len = t.status & 0x1_FFFF;
            if len > 0 && ((t.param & 0xFFFF) + u64::from(len) > 0x1_0000) {
                self.fault(format!("TRB crosses 64 KiB physical boundary: param={:#x} len={}", t.param, len));
            }
            let chain = t.control & TRB_CHAIN != 0;
            self.td_trb_log.push((len, (t.status >> 17) & 0x1F, chain, t.control & TRB_IOC != 0, t.control & TRB_ISP != 0));
            td.push((t, addr));
            if !chain {
                return Some(td);
            }
        }
    }

    fn run_bulk_or_int_out(&mut self, slot: u8, dci: u8, is_int: bool) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[usize::from(dci)]))) else { return };
            if ep.state != EP_RUN {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some(td) = self.fetch_td(&mut at, &mut cycle, trb::NORMAL) else { return };
            for &(t, _) in &td {
                if t.control & TRB_ISP != 0 {
                    self.fault(format!("slot {} ep {}: TRB_ISP set on OUT Normal TRB", slot, dci));
                }
            }
            let last_addr = td.last().unwrap().1;
            if !self.reachable(d) {
                self.transfer_event(slot, dci, last_addr, CC_TRANSACTION, 0);
                if let Some(s) = self.slot(slot) {
                    s.eps[usize::from(dci)].state = EP_HALT;
                }
                return;
            }
            let mut payload = Vec::new();
            for &(t, _) in &td {
                let len = (t.status & 0x1_FFFF) as usize;
                let off = payload.len();
                payload.resize(off + len, 0);
                self.mem.borrow().read(t.param, &mut payload[off..]);
            }
            let dev = &mut self.devs[d];
            if is_int {
                dev.int_out_rx.push(payload);
            } else if payload.is_empty() {
                dev.zlp_out_count += 1;
            } else {
                if dev.bulk_loopback {
                    dev.bulk_in_queue.push_back(payload.clone());
                }
                dev.bulk_out_rx.push(payload);
            }
            if td.last().unwrap().0.control & TRB_IOC != 0 {
                self.transfer_event(slot, dci, last_addr, CC_SUCCESS, 0);
            }
            if let Some(s) = self.slot(slot) {
                (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
            }
        }
    }

    fn run_bulk_in(&mut self, slot: u8, dci: u8) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[usize::from(dci)]))) else { return };
            if ep.state != EP_RUN {
                return;
            }
            let reachable = self.reachable(d);
            if reachable && self.devs[d].bulk_stall_once == 0 && self.devs[d].bulk_in_queue.is_empty() {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some(td) = self.fetch_td(&mut at, &mut cycle, trb::NORMAL) else { return };
            let last_idx = td.len() - 1;
            let last_addr = td[last_idx].1;
            if !reachable {
                self.transfer_event(slot, dci, last_addr, CC_TRANSACTION, 0);
                if let Some(s) = self.slot(slot) {
                    s.eps[usize::from(dci)].state = EP_HALT;
                }
                return;
            }
            if self.devs[d].bulk_stall_once > 0 {
                self.devs[d].bulk_stall_once -= 1;
                self.transfer_event(slot, dci, td[0].1, CC_STALL, td[0].0.status & 0x1_FFFF);
                if let Some(s) = self.slot(slot) {
                    s.eps[usize::from(dci)].state = EP_HALT;
                }
                return;
            }
            let bytes = self.devs[d].bulk_in_queue.pop_front().unwrap_or_default();
            let mut off = 0usize;
            let mut short_emitted = false;
            for (i, &(t, addr)) in td.iter().enumerate() {
                let room = (t.status & 0x1_FFFF) as usize;
                let avail = bytes.len().saturating_sub(off);
                let n = avail.min(room);
                if n > 0 {
                    self.mem.borrow_mut().write(t.param, &bytes[off..off + n]);
                }
                off += n;
                if n < room {
                    if i < last_idx {
                        // Two-event short packet (xHCI §4.10.1.1): Event 1 on intermediate TRB,
                        // Event 2 on last TRB (with full last TRB residual).
                        if t.control & TRB_ISP != 0 {
                            self.transfer_event(slot, dci, addr, CC_SHORT_PACKET, (room - n) as u32);
                        }
                        if td[last_idx].0.control & TRB_IOC != 0 {
                            self.transfer_event(slot, dci, last_addr, CC_SHORT_PACKET, td[last_idx].0.status & 0x1_FFFF);
                        }
                    } else {
                        self.transfer_event(slot, dci, last_addr, CC_SHORT_PACKET, (room - n) as u32);
                    }
                    short_emitted = true;
                    break;
                }
            }
            if !short_emitted && td[last_idx].0.control & TRB_IOC != 0 {
                self.transfer_event(slot, dci, last_addr, CC_SUCCESS, 0);
            }
            if let Some(s) = self.slot(slot) {
                (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
            }
        }
    }

    fn run_isoch(&mut self, slot: u8, dci: u8, dir_in: bool) {
        loop {
            let Some((d, ep)) = self.slot(slot).and_then(|s| s.dev.map(|d| (d, s.eps[usize::from(dci)]))) else { return };
            if ep.state != EP_RUN || !self.reachable(d) {
                return;
            }
            // Check injected Isoch errors first (Ring Underrun / Ring Overrun do not consume a TRB).
            let injected = if dir_in {
                self.devs[d].isoch_in_errors.front().copied()
            } else {
                self.devs[d].isoch_out_errors.front().copied()
            };
            if let Some(code @ (CC_RING_UNDERRUN | CC_RING_OVERRUN)) = injected {
                if dir_in {
                    self.devs[d].isoch_in_errors.pop_front();
                } else {
                    self.devs[d].isoch_out_errors.pop_front();
                }
                // Advance hardware ring cursor to match empty ring on underrun/overrun, never halt!
                let (mut at, mut cycle) = (ep.at, ep.cycle);
                while self.fetch(&mut at, &mut cycle).is_some() {}
                if let Some(s) = self.slot(slot) {
                    (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
                }
                self.transfer_event(slot, dci, 0, code, 0);
                return;
            }
            if dir_in && self.devs[d].isoch_in_queue.is_empty() && injected.is_none() {
                return;
            }
            if !dir_in && self.devs[d].isoch_out_budget == 0 && injected.is_none() {
                return;
            }
            let (mut at, mut cycle) = (ep.at, ep.cycle);
            let Some(td) = self.fetch_td(&mut at, &mut cycle, trb::ISOCH) else { return };
            if td[0].0.control & TRB_SIA == 0 && ((td[0].0.control >> 20) & 0x7FF) == 0 {
                self.fault(format!("slot {} ep {}: Isoch TRB has neither TRB_SIA nor Frame ID", slot, dci));
            }
            let last_idx = td.len() - 1;
            let last_addr = td[last_idx].1;
            let total_room: usize = td.iter().map(|&(t, _)| (t.status & 0x1_FFFF) as usize).sum();

            if let Some(code) = injected {
                if dir_in {
                    self.devs[d].isoch_in_errors.pop_front();
                } else {
                    self.devs[d].isoch_out_errors.pop_front();
                }
                if let Some(s) = self.slot(slot) {
                    (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
                }
                self.transfer_event(slot, dci, last_addr, code, total_room as u32);
                continue;
            }

            if dir_in {
                let bytes = self.devs[d].isoch_in_queue.pop_front().unwrap_or_default();
                let mut off = 0usize;
                let mut short_sent = false;
                for &(t, addr) in &td {
                    let room = (t.status & 0x1_FFFF) as usize;
                    let avail = bytes.len().saturating_sub(off);
                    let n = avail.min(room);
                    if n > 0 {
                        self.mem.borrow_mut().write(t.param, &bytes[off..off + n]);
                    }
                    off += n;
                    if n < room {
                        if t.control & (TRB_ISP | TRB_IOC) != 0 {
                            self.transfer_event(slot, dci, addr, CC_SHORT_PACKET, (room - n) as u32);
                        }
                        short_sent = true;
                        break;
                    }
                }
                if !short_sent && td[last_idx].0.control & TRB_IOC != 0 {
                    self.transfer_event(slot, dci, last_addr, CC_SUCCESS, 0);
                }
            } else {
                self.devs[d].isoch_out_budget -= 1;
                let mut payload = Vec::new();
                for &(t, _) in &td {
                    let len = (t.status & 0x1_FFFF) as usize;
                    let off = payload.len();
                    payload.resize(off + len, 0);
                    self.mem.borrow().read(t.param, &mut payload[off..]);
                }
                self.devs[d].isoch_out_rx.push(payload);
                if td[last_idx].0.control & TRB_IOC != 0 {
                    self.transfer_event(slot, dci, last_addr, CC_SUCCESS, 0);
                }
            }
            if let Some(s) = self.slot(slot) {
                (s.eps[usize::from(dci)].at, s.eps[usize::from(dci)].cycle) = (at, cycle);
            }
        }
    }
}

#[derive(Clone)]
struct MockXhci(Rc<RefCell<Hc>>);

impl Mmio for MockXhci {
    fn r8(&self, off: u32) -> u8 {
        (self.r32(off & !3) >> ((off & 3) * 8)) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        (self.r32(off & !3) >> ((off & 2) * 8)) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        self.0.borrow_mut().read(off)
    }
    fn w8(&self, off: u32, _: u8) {
        panic!("a byte written to register {:#x}", off)
    }
    fn w16(&self, off: u32, _: u16) {
        panic!("a half word written to register {:#x}", off)
    }
    fn w32(&self, off: u32, v: u32) {
        self.0.borrow_mut().write(off, v)
    }
}

// --- the test rig --------------------------------------------------------------------------------

type Ctl = Controller<MockXhci, MockDma>;

struct Rig {
    hc: Rc<RefCell<Hc>>,
    mem: Mem,
    dma: MockDma,
    clock: MockClock,
}

impl Rig {
    fn new(usb2: usize, usb3: usize, csz: bool, pads: u32) -> Self {
        let mem = new_mem();
        let now = Rc::new(Cell::new(1));
        let ports = (0..usb2 + usb3).map(|i| RootPort { usb3: i >= usb2, sc: 0, dev: None, resets: 0, warm_resets: 0, failed_link: false }).collect();
        let hc = Hc {
            mem: mem.clone(),
            now: now.clone(),
            csz,
            pads,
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
            bios_release: Some(5 * MS),
            asked_at: None,
            cmd_at: 0,
            cmd_cycle: false,
            ev_index: 0,
            ev_cycle: true,
            ports,
            slots: (0..M_SLOTS).map(|_| None).collect(),
            devs: Vec::new(),
            hc_resets: 0,
            mute: false,
            stuck_reset: false,
            stuck_run: false,
            faults: Vec::new(),
            log: Vec::new(),
            cfg_history: Vec::new(),
            td_trb_log: Vec::new(),
        };
        Self { hc: Rc::new(RefCell::new(hc)), mem: mem.clone(), dma: MockDma(mem), clock: MockClock(now) }
    }

    fn mmio(&self) -> MockXhci {
        MockXhci(self.hc.clone())
    }

    fn start(&mut self) -> Ctl {
        Controller::start(self.mmio(), &mut self.dma, &self.clock).expect("the controller starts")
    }

    fn dev(&self, kind: Kind, speed: UsbSpeed) -> usize {
        let mut hc = self.hc.borrow_mut();
        hc.devs.push(UsbDev {
            kind,
            speed,
            at: Place::Nowhere,
            slot: 0,
            configured: 0,
            boot: false,
            idle: false,
            depth: None,
            reports: VecDeque::new(),
            stall_in: 0,
            error_in: 0,
            refuse: Vec::new(),
            refuse_once: VecDeque::new(),
            halt_clears: 0,
            ports: Vec::new(),
            port_resets: 0,
            custom_config: Vec::new(),
            alt_settings: [0; 8],
            control_out_rx: Vec::new(),
            bulk_in_queue: VecDeque::new(),
            bulk_out_rx: Vec::new(),
            bulk_loopback: false,
            bulk_stall_once: 0,
            zlp_out_count: 0,
            int_out_rx: Vec::new(),
            isoch_in_queue: VecDeque::new(),
            isoch_out_rx: Vec::new(),
            isoch_out_budget: 0,
            isoch_in_errors: VecDeque::new(),
            isoch_out_errors: VecDeque::new(),
        });
        hc.devs.len() - 1
    }

    fn custom_dev(&self, speed: UsbSpeed, config: Vec<u8>) -> usize {
        let d = self.dev(Kind::Custom, speed);
        self.hc.borrow_mut().devs[d].custom_config = config;
        d
    }

    fn hub(&self, speed: UsbSpeed, ports: usize) -> usize {
        let d = self.dev(Kind::Hub, speed);
        self.hc.borrow_mut().devs[d].ports = vec![HubPort::default(); ports];
        d
    }

    fn plug(&self, port: u8, d: usize) {
        let mut hc = self.hc.borrow_mut();
        let i = usize::from(port) - 1;
        hc.ports[i].dev = Some(d);
        hc.devs[d].at = Place::Root(port);
        if hc.ports[i].sc & PORT_PP != 0 {
            hc.root_connect(i);
        }
    }

    fn unplug(&self, port: u8) {
        let mut hc = self.hc.borrow_mut();
        let i = usize::from(port) - 1;
        if let Some(d) = hc.ports[i].dev.take() {
            hc.devs[d].at = Place::Nowhere;
        }
        hc.ports[i].sc = hc.ports[i].sc & !(PORT_CCS | PORT_PED | 0xF << 5 | 0xF << 10) | PORT_CSC;
        hc.port_event(i);
        hc.deliver_all();
    }

    fn plug_hub(&self, hub: usize, port: u8, d: usize) {
        let mut hc = self.hc.borrow_mut();
        let usb3 = hc.devs[hub].speed.is_super();
        hc.devs[d].at = Place::Hub(hub, port);
        let p = &mut hc.devs[hub].ports[usize::from(port) - 1];
        p.dev = Some(d);
        if p.powered {
            p.connected = true;
            p.enabled = usb3;
            p.change |= PORT_CHANGE_CONNECTION;
        }
        hc.deliver_all();
    }

    fn unplug_hub(&self, hub: usize, port: u8) {
        let mut hc = self.hc.borrow_mut();
        let p = &mut hc.devs[hub].ports[usize::from(port) - 1];
        let gone = p.dev.take();
        (p.connected, p.enabled) = (false, false);
        p.change |= PORT_CHANGE_CONNECTION;
        if let Some(d) = gone {
            hc.devs[d].at = Place::Nowhere;
        }
        hc.deliver_all();
    }

    fn report(&self, d: usize, bytes: &[u8]) {
        let mut hc = self.hc.borrow_mut();
        hc.devs[d].reports.push_back(bytes.to_vec());
        hc.deliver_all();
    }

    fn run(&mut self, ctl: &mut Ctl) -> Vec<VirtioInputEvent> {
        let mut events = Vec::new();
        for _ in 0..1000 {
            if !ctl.pump(&mut self.dma, &self.clock, &mut |e| events.push(e)) {
                return events;
            }
        }
        panic!("pump never came to rest");
    }

    fn run_with(&mut self, ctl: &mut Ctl, host: &mut impl UsbHostClient) -> Vec<VirtioInputEvent> {
        let mut events = Vec::new();
        for _ in 0..1000 {
            if !ctl.pump_with(&mut self.dma, &self.clock, &mut |e| events.push(e), host) {
                return events;
            }
        }
        panic!("pump_with never came to rest");
    }

    fn pass(&self, ns: u64) {
        self.clock.wait(ns);
    }

    fn live(&self) -> usize {
        self.mem.borrow().live.len()
    }

    fn slot_of(&self, d: usize) -> u8 {
        self.hc.borrow().devs[d].slot
    }

    fn logged(&self, line: &str) -> bool {
        self.hc.borrow().log.iter().any(|l| l == line)
    }

    fn count(&self, prefix: &str) -> usize {
        self.hc.borrow().log.iter().filter(|l| l.starts_with(prefix)).count()
    }

    fn slots_in_use(&self) -> usize {
        self.hc.borrow().slots.iter().flatten().count()
    }

    fn no_faults(&self) {
        assert_eq!(self.hc.borrow().faults, Vec::<String>::new(), "the driver did what a controller does not accept");
    }
}

fn notes(ctl: &mut Ctl) -> Vec<Note> {
    assert_eq!(ctl.take_notes_lost(), 0, "no note was dropped");
    core::iter::from_fn(|| ctl.take_note()).collect()
}

const SYN: VirtioInputEvent = VirtioInputEvent::new(EV_SYN, 0, 0);

fn key(code: u16, value: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(EV_KEY, code, value)
}

fn rel(code: u16, value: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(EV_REL, code, value)
}

const A_DOWN: [u8; 8] = [0, 0, 0x04, 0, 0, 0, 0, 0];
const B_DOWN: [u8; 8] = [0, 0, 0x05, 0, 0, 0, 0, 0];
const ALL_UP: [u8; 8] = [0; 8];

// --- existing 9 legacy tests (100% preserved) ----------------------------------------------------

#[test]
fn xhci_trb_and_context_layouts_ok() {
    use core::mem::{offset_of, size_of};
    assert_eq!(size_of::<Trb>(), 16, "a TRB is four words");
    assert_eq!((offset_of!(Trb, param), offset_of!(Trb, status), offset_of!(Trb, control)), (0, 8, 12), "parameter, status, control");
    let t = Trb { param: 0, status: 13 << 24 | 5, control: trb::EV_TRANSFER << 10 | 7 << 24 | 3 << 16 | 1 };
    assert_eq!((t.kind(), t.completion(), t.slot(), t.endpoint(), t.cycle()), (32, 13, 7, 3, true), "type in control 15:10, cycle in bit 0");
    assert_eq!(
        [trb::NORMAL, trb::SETUP, trb::DATA, trb::STATUS, trb::ISOCH, trb::LINK, trb::ENABLE_SLOT, trb::DISABLE_SLOT, trb::ADDRESS_DEVICE, trb::CONFIGURE_ENDPOINT, trb::EVALUATE_CONTEXT],
        [1, 2, 3, 4, 5, 6, 9, 10, 11, 12, 13],
        "the transfer and command TRB types"
    );
    assert_eq!([trb::RESET_ENDPOINT, trb::STOP_ENDPOINT, trb::SET_TR_DEQUEUE, trb::EV_TRANSFER, trb::EV_COMMAND, trb::EV_PORT], [14, 15, 16, 32, 33, 34]);

    let route = Route { root_port: 3, string: 0x21, depth: 2 };
    assert_eq!(slot_context(&route, UsbSpeed::Low, 3, None, Some((5, 2))), [0x21 | 2 << 20 | 3 << 27, 3 << 16, 5 | 2 << 8, 0], "a low-speed device behind a translator");
    let hub = HubDesc { ports: 4, tt_think_time: 2, power_on_ms: 100 };
    assert_eq!(slot_context(&Route::root(1), UsbSpeed::High, 3, Some(&hub), None), [3 << 20 | 1 << 26 | 3 << 27, 1 << 16 | 4 << 24, 2 << 16, 0], "a high-speed hub");
    assert_eq!(slot_context(&Route::root(1), UsbSpeed::Super, 3, Some(&hub), None)[2], 0, "only a high-speed hub has a think time");
    assert_eq!(slot_context(&Route::root(1), UsbSpeed::SuperPlus, 1, None, None)[0], 5 << 20 | 1 << 27);

    assert_eq!(ep0_context(UsbSpeed::Low, 0, 0x1001), [0, 3 << 1 | 4 << 3 | 8 << 16, 0x1001, 0, 8], "endpoint 0 at the speed's default size");
    assert_eq!(ep0_context(UsbSpeed::Super, 0, 0x1_0000_2001), [0, 3 << 1 | 4 << 3 | 512 << 16, 0x2001, 1, 8], "a 64-bit ring pointer");
    assert_eq!(ep0_context(UsbSpeed::High, 0, 0)[1] >> 16, 64);
    assert_eq!(ep0_context(UsbSpeed::Full, 64, 0)[1] >> 16, 64, "a size the device named");
    let ep = |interval: u8, max_packet: u16| EndpointDesc { address: 0x81, attributes: 3, max_packet, interval };
    assert_eq!(interrupt_in_context(UsbSpeed::High, &ep(4, 8), 0x3001), [3 << 16, 3 << 1 | 7 << 3 | 8 << 16, 0x3001, 0, 8 | 8 << 16], "an interrupt IN endpoint");
    for (speed, b_interval, field) in [
        (UsbSpeed::High, 1, 0),
        (UsbSpeed::High, 12, 11),
        (UsbSpeed::Super, 16, 15),
        (UsbSpeed::High, 0, 0),
        (UsbSpeed::High, 255, 15),
        (UsbSpeed::Low, 1, 3),
        (UsbSpeed::Full, 2, 4),
        (UsbSpeed::Full, 8, 6),
        (UsbSpeed::Low, 10, 6),
        (UsbSpeed::Full, 255, 10),
        (UsbSpeed::Low, 0, 3),
    ] {
        assert_eq!(interrupt_in_context(speed, &ep(b_interval, 8), 0)[0] >> 16, field, "bInterval {} at {:?}", b_interval, speed);
    }
    assert_eq!(interrupt_in_context(UsbSpeed::High, &ep(1, 1 << 11 | 64), 0)[1] >> 16, 64, "the packet size is bits 10:0 of wMaxPacketSize");
}

#[test]
fn xhci_ring_link_toggle_and_event_ring_wrap() {
    let mem = new_mem();
    let mut dma = MockDma(mem.clone());
    let buf = dma.alloc(PAGE, false).unwrap();
    let base = buf.bus();
    let mut ring = Ring::new(buf);
    let link = base + 255 * 16;
    let at = |bus: u64| mem.borrow().trb(bus);
    assert_eq!((at(link).param, at(link).kind(), at(link).control & TRB_TOGGLE, at(link).cycle()), (base, trb::LINK, TRB_TOGGLE, false));
    assert_eq!(ring.dequeue_ptr(), base | 1);
    for i in 0..254 {
        assert_eq!(ring.push(Trb { param: i, status: 0, control: trb::NORMAL << 10 }), base + i * 16);
    }
    assert!(at(base).cycle() && at(base + 253 * 16).cycle() && !at(base + 254 * 16).cycle() && !at(link).cycle());
    assert_eq!(ring.push(Trb { param: 254, status: 0, control: trb::NORMAL << 10 }), base + 254 * 16);
    assert!(at(link).cycle() && at(link).control & TRB_TOGGLE != 0);
    assert_eq!(ring.dequeue_ptr(), base);
    assert_eq!(ring.push(Trb { param: 0xAA, status: 0, control: trb::NORMAL << 10 | 1 }), base);
    assert_eq!((at(base).param, at(base).cycle(), at(base + 16).cycle()), (0xAA, false, true));

    let mut ring = Ring::new(dma.alloc(PAGE, false).unwrap());
    let (base, mut cursor, mut cycle, mut next) = (ring.dequeue_ptr() & !1, ring.dequeue_ptr() & !1, true, 0u64);
    for n in 0..1000u64 {
        ring.push(Trb { param: n, status: n as u32, control: trb::NORMAL << 10 });
        if n % 7 != 6 {
            continue;
        }
        loop {
            let t = at(cursor);
            if t.cycle() != cycle {
                break;
            }
            if t.kind() == trb::LINK {
                cursor = t.param;
                cycle ^= t.control & TRB_TOGGLE != 0;
                assert_eq!(cursor, base);
                continue;
            }
            assert_eq!((t.param, t.kind()), (next, trb::NORMAL));
            next += 1;
            cursor += 16;
        }
        assert_eq!(next, n + 1);
    }

    let (seg, erst) = (dma.alloc(PAGE, false).unwrap(), dma.alloc(16, false).unwrap());
    let (seg_bus, erst_bus) = (seg.bus(), erst.bus());
    let mut events = EventRing::new(seg, erst);
    assert_eq!((mem.borrow().r64(erst_bus), mem.borrow().r32(erst_bus + 8)), (seg_bus, 256));
    assert_eq!((events.erst_bus(), events.erdp()), (erst_bus, seg_bus));
    assert_eq!(events.pop(), None);
    let (mut index, mut produced, mut cycle) = (0u64, 0u64, true);
    let mut consumed = 0u64;
    for _round in 0..40 {
        for _ in 0..20 {
            mem.borrow_mut().put_trb(seg_bus + index * 16, Trb { param: produced, status: 0, control: trb::EV_PORT << 10 | u32::from(cycle) });
            produced += 1;
            index += 1;
            if index == 256 {
                index = 0;
                cycle = !cycle;
            }
        }
        while let Some(event) = events.pop() {
            assert_eq!((event.param, event.kind()), (consumed, trb::EV_PORT));
            consumed += 1;
            assert_eq!(events.erdp(), seg_bus + consumed % 256 * 16);
        }
        assert_eq!(consumed, produced);
    }
    assert!(consumed > 3 * 256);
}

/// A buffer whose controller writes one event after `wait` more reads of the driver.
struct LateEvent {
    buf: MockBuf,
    event: Trb,
    wait: Cell<u32>,
}

impl LateEvent {
    fn count(&self) {
        let left = self.wait.get();
        self.wait.set(left.wrapping_sub(1));
        if left == 0 {
            self.buf.mem.borrow_mut().put_trb(self.buf.bus(), self.event);
        }
    }
}

impl DmaMem for LateEvent {
    fn bus(&self) -> u64 {
        self.buf.bus()
    }
    fn len(&self) -> usize {
        self.buf.len()
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        self.count();
        self.buf.read(off, dst)
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.buf.write(off, src)
    }
    fn r32(&self, off: usize) -> u32 {
        self.count();
        self.buf.r32(off)
    }
    fn w32(&self, off: usize, v: u32) {
        self.buf.w32(off, v)
    }
    fn r64(&self, off: usize) -> u64 {
        self.count();
        self.buf.r64(off)
    }
    fn w64(&self, off: usize, v: u64) {
        self.buf.w64(off, v)
    }
}

#[test]
fn an_event_written_during_a_look_at_the_ring_is_read_whole() {
    for wait in 0..4 {
        let mut dma = MockDma(new_mem());
        let mut late = || LateEvent { buf: dma.alloc(PAGE, false).unwrap(), event: Trb { param: 0x1234_5670, status: 1 << 24, control: 1 << 24 | trb::EV_COMMAND << 10 | 1 }, wait: Cell::new(wait) };
        let (seg, erst) = (late(), late());
        let event = seg.event;
        let mut events = EventRing::new(seg, erst);
        let seen = (0..5).find_map(|_| events.pop());
        assert_eq!(seen, Some(event), "written after {} reads", wait);
    }
}

#[test]
fn xhci_portsc_write_never_clears_ped_or_changes() {
    let read = PORT_CCS | PORT_PED | PORT_PP | 0xF << 5 | 3 << 10 | 2 << 14 | PORT_CSC | PORT_PRC | 1 << 25;
    let kept = PORT_PP | 2 << 14 | 1 << 25;
    assert_eq!(portsc_write(read, 0, 0), kept);
    assert_eq!(portsc_write(read, PORT_PR, 0), kept | PORT_PR);
    assert_eq!(portsc_write(read, 0, PORT_CSC), kept | PORT_CSC);
    assert_eq!(portsc_write(read, 0, PORT_PED | PORT_PR | PORT_WPR | PORT_PRC), kept | PORT_PRC);
    assert_eq!(portsc_write(0, PORT_PP, 0), PORT_PP);
    assert_eq!(portsc_write(read, PORT_WPR, 0), kept | PORT_WPR);
    let acting = PORT_PED | PORT_PR | 0xF << 5 | 1 << 16 | PORT_CHANGES | PORT_WPR;
    let mut x = 0x9E37_79B9u32;
    for _ in 0..10_000 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        assert_eq!(portsc_write(x, 0, 0) & acting, 0);
        assert_eq!(portsc_write(x, 0, 0) & PORT_PP, x & PORT_PP);
        assert_eq!(portsc_write(x, 0, x) & acting, x & PORT_CHANGES);
    }
}

#[test]
fn xhci_legacy_handoff_waits_then_forces_and_disables_smi() {
    let state = |rig: &Rig| {
        let hc = rig.hc.borrow();
        (hc.legsup & LEGACY_BIOS_OWNED != 0, hc.legsup & LEGACY_OS_OWNED != 0, hc.legctl)
    };
    let rig = Rig::new(2, 2, false, 0);
    rig.hc.borrow_mut().bios_release = Some(300 * MS);
    let t0 = rig.clock.now_ns();
    assert!(legacy_handoff(&rig.mmio(), M_XECP, &rig.clock));
    let waited = rig.clock.now_ns() - t0;
    assert!((300 * MS..310 * MS).contains(&waited));
    assert_eq!(state(&rig), (false, true, 1 << 1));

    let rig = Rig::new(2, 2, false, 0);
    rig.hc.borrow_mut().bios_release = None;
    let t0 = rig.clock.now_ns();
    assert!(!legacy_handoff(&rig.mmio(), M_XECP, &rig.clock));
    let waited = rig.clock.now_ns() - t0;
    assert!((1000 * MS..1010 * MS).contains(&waited));
    assert_eq!(state(&rig), (false, true, 1 << 1));

    let rig = Rig::new(2, 2, false, 0);
    rig.hc.borrow_mut().legsup &= !LEGACY_BIOS_OWNED;
    let t0 = rig.clock.now_ns();
    assert!(legacy_handoff(&rig.mmio(), M_XECP, &rig.clock));
    assert_eq!((rig.clock.now_ns() - t0, state(&rig)), (0, (false, true, 1 << 1)));

    let rig = Rig::new(2, 2, false, 0);
    let before = state(&rig);
    assert!(legacy_handoff(&rig.mmio(), M_XECP + 0x10, &rig.clock) && legacy_handoff(&rig.mmio(), 0, &rig.clock));
    assert_eq!(state(&rig), before);

    let mut found = Vec::new();
    protocol_ports(&rig.mmio(), M_XECP, |major, first, count| found.push((major, first, count)));
    assert_eq!(found, [(2, 1, 2), (3, 3, 2)]);
    rig.no_faults();
}

#[test]
fn xhci_route_string_five_tiers_and_tt_fields() {
    let root = Route::root(7);
    assert_eq!((root.root_port, root.string, root.depth), (7, 0, 0));
    let t1 = root.child(3).unwrap();
    let t2 = t1.child(1).unwrap();
    let t3 = t2.child(15).unwrap();
    let t4 = t3.child(2).unwrap();
    let t5 = t4.child(4).unwrap();
    assert_eq!([t1.string, t2.string, t3.string, t4.string, t5.string], [0x3, 0x13, 0xF13, 0x2F13, 0x4_2F13]);
    assert_eq!([t1.depth, t5.depth, t5.root_port], [1, 5, 7]);
    assert_eq!(t5.child(1), None);
    assert_eq!(root.child(0), None);
    assert_eq!(t1.child(200).unwrap().string, 0xF3);

    assert!(root.covers(&root) && root.covers(&t5) && t2.covers(&t2) && t2.covers(&t3) && t2.covers(&t5));
    assert!(!t2.covers(&t1) && !t3.covers(&t2));
    assert!(!t1.child(2).unwrap().covers(&t2) && !Route::root(6).covers(&t1));
    assert!(!Route::root(7).child(1).unwrap().covers(&t2));

    let ctx = slot_context(&t5, UsbSpeed::Low, 1, None, Some((9, 4)));
    assert_eq!(ctx, [0x4_2F13 | 2 << 20 | 1 << 27, 7 << 16, 9 | 4 << 8, 0]);
    assert_eq!((ctx[2] & 0xFF, ctx[2] >> 8 & 0xFF), (9, 4));
    assert_eq!(slot_context(&t1, UsbSpeed::High, 1, None, None)[2], 0);
    assert_eq!(slot_context(&t1, UsbSpeed::Full, 1, None, Some((255, 15)))[2], 0x0FFF);
    assert_eq!(slot_context(&t5, UsbSpeed::Super, 31, None, None)[0] >> 27, 31);
}

#[test]
fn xhci_mock_enumerates_root_kbd_and_hub_children_and_delivers_events() {
    let mut rig = Rig::new(4, 2, true, 3);
    let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let hub = rig.hub(UsbSpeed::High, 4);
    let hub_kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let hub_mouse = rig.dev(Kind::Mouse, UsbSpeed::Full);
    let old_hub = rig.hub(UsbSpeed::Full, 4);
    let deep_kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let disk = rig.dev(Kind::Storage, UsbSpeed::High);
    rig.hc.borrow_mut().devs[hub_mouse].refuse.push((0x21, 0x0A));
    rig.plug(1, kbd);
    rig.plug(2, hub);
    rig.plug_hub(hub, 1, hub_kbd);
    rig.plug_hub(hub, 2, hub_mouse);
    rig.plug_hub(hub, 4, old_hub);
    rig.plug_hub(old_hub, 3, deep_kbd);
    rig.plug(3, disk);

    let mut ctl = rig.start();
    {
        let hc = rig.hc.borrow();
        let m = rig.mem.borrow();
        assert_eq!((hc.hc_resets, hc.usbcmd, hc.usbsts & STS_HCH), (1, CMD_RUN | CMD_INTE, 0));
        assert_eq!((hc.legsup & (LEGACY_BIOS_OWNED | LEGACY_OS_OWNED), hc.legctl & LEGACY_SMI_ENABLES), (LEGACY_OS_OWNED, 0));
        assert_eq!((hc.config & 0xFF, ctl.slots(), ctl.root_ports()), (16, 16, 6));
        assert_eq!((hc.imod, hc.iman & IMAN_IE, hc.erstsz), (4000, IMAN_IE, 1));
        assert_eq!((m.r64(hc.erstba), m.r32(hc.erstba + 8), hc.erdp & !0xF), (m.r64(hc.erstba), 256, m.r64(hc.erstba)));
        assert_eq!((hc.cmd_at % 4096, hc.cmd_cycle), (0, true));
        let pads = m.r64(hc.dcbaap);
        let pages: Vec<u64> = (0..3).map(|i| m.r64(pads + 8 * i)).collect();
        assert!(pages.iter().all(|&p| p % 4096 == 0 && m.at(p, PAGE) > 0) && pages[0] != pages[1] && pages[1] != pages[2]);
        assert!(hc.ports.iter().all(|p| p.sc & PORT_PP != 0));
    }
    assert!(notes(&mut ctl).is_empty() && rig.live() > 0);

    assert_eq!(rig.run(&mut ctl), []);
    rig.no_faults();
    assert_eq!(ctl.summary(), Summary { devices: 7, hubs: 2, keyboards: 3, mice: 1, hub_children: 4 });
    let hub_slot = rig.slot_of(hub);
    let tt = move |port: u32| u32::from(hub_slot) | port << 8;
    for (d, root, route, speed, tt, what) in [
        (kbd, 1, 0x0, 2, 0, "the root keyboard"),
        (hub, 2, 0x0, 3, 0, "the hub"),
        (hub_kbd, 2, 0x1, 2, tt(1), "the hub's keyboard"),
        (hub_mouse, 2, 0x2, 1, tt(2), "the hub's mouse"),
        (old_hub, 2, 0x4, 1, tt(4), "the full-speed hub"),
        (deep_kbd, 2, 0x34, 2, tt(4), "the deep keyboard"),
        (disk, 3, 0x0, 3, 0, "the disk"),
    ] {
        let line = format!("address slot={} root={} route={:#x} speed={} tt={:#06x}", rig.slot_of(d), root, route, speed, tt);
        assert!(rig.logged(&line), "{}: no `{}` in {:?}", what, line, rig.hc.borrow().log);
    }
    assert!(rig.logged(&format!("hub slot={} ports=4 ttt=1", hub_slot)));
    assert!(rig.logged(&format!("hub slot={} ports=4 ttt=0", rig.slot_of(old_hub))));
    assert!(rig.logged(&format!("evaluate slot={} packet=64", rig.slot_of(hub_mouse))));
    assert_eq!(rig.count("evaluate "), 2);
    assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=6 packet=8", rig.slot_of(kbd))));
    assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=6 packet=4", rig.slot_of(hub_mouse))));
    assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=11 packet=2", hub_slot)));
    assert_eq!(rig.count(&format!("endpoint slot={} ", rig.slot_of(disk))), 0);
    assert!(rig.logged(&format!("reset-endpoint slot={} dci=1", rig.slot_of(hub_mouse))));
    {
        let hc = rig.hc.borrow();
        for d in [kbd, hub_kbd, deep_kbd] {
            assert!(hc.devs[d].boot && hc.devs[d].idle && hc.devs[d].configured == 1);
        }
        assert!(hc.devs[hub_mouse].boot && !hc.devs[hub_mouse].idle);
        assert_eq!((hc.devs[disk].configured, hc.devs[hub].depth), (1, None));
        assert!(hc.devs[hub].ports.iter().chain(&hc.devs[old_hub].ports).all(|p| p.powered));
        assert_eq!([hc.ports[0].resets, hc.ports[1].resets, hc.ports[2].resets, hc.ports[3].resets], [1, 1, 1, 0]);
        assert_eq!((hc.devs[hub].port_resets, hc.devs[old_hub].port_resets), (3, 1));
    }
    let seen = notes(&mut ctl);
    assert_eq!(seen.iter().filter(|n| matches!(n, Note::Addressed { .. })).count(), 7);
    assert!(seen.contains(&Note::Hub { slot: hub_slot, ports: 4, usb3: false }) && seen.contains(&Note::Keyboard { slot: rig.slot_of(deep_kbd), interface: 0 }));
    assert!(seen.contains(&Note::Mouse { slot: rig.slot_of(hub_mouse), interface: 0 }) && !seen.iter().any(|n| matches!(n, Note::Failed { .. })));

    rig.report(kbd, &A_DOWN);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
    rig.report(kbd, &ALL_UP);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
    rig.report(hub_mouse, &[1, 10, 5, 0]);
    assert_eq!(rig.run(&mut ctl), [key(0x110, 1), rel(REL_X, 10), rel(REL_Y, 5), SYN]);
    rig.report(hub_mouse, &[0, 0, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(0x110, 0), SYN]);
    rig.report(deep_kbd, &[0x02, 0, 0x28, 0, 0, 0, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(42, 1), key(28, 1), SYN]);
    rig.report(hub_kbd, &B_DOWN);
    rig.report(hub_kbd, &ALL_UP);
    rig.report(deep_kbd, &ALL_UP);
    assert_eq!(rig.run(&mut ctl), [key(48, 1), SYN, key(42, 0), key(28, 0), SYN, key(48, 0), SYN]);

    ctl.set_input_room(MAX_REPORT_EVENTS - 1);
    rig.report(kbd, &A_DOWN);
    rig.report(kbd, &ALL_UP);
    assert_eq!(rig.run(&mut ctl), []);
    assert!(ctl.input_starved());
    assert_eq!(rig.hc.borrow().devs[kbd].reports.len(), 1);
    ctl.set_input_room(MAX_REPORT_EVENTS + 1);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
    assert!(ctl.input_starved());
    ctl.set_input_room(256);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
    assert!(!ctl.input_starved() && rig.hc.borrow().devs[kbd].reports.is_empty());

    let late_kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let late_mouse = rig.dev(Kind::Mouse, UsbSpeed::Low);
    rig.plug(4, late_kbd);
    rig.plug_hub(hub, 3, late_mouse);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!(ctl.summary(), Summary { devices: 9, hubs: 2, keyboards: 4, mice: 2, hub_children: 5 });
    assert!(rig.logged(&format!("address slot={} root=2 route=0x3 speed=2 tt={:#06x}", rig.slot_of(late_mouse), tt(3))));
    rig.report(late_kbd, &B_DOWN);
    rig.report(late_mouse, &[2, 0xFF, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(48, 1), SYN, key(0x111, 1), rel(REL_X, -1), SYN]);
    rig.no_faults();

    let quiet = ctl.halt(&rig.clock);
    assert!(quiet && ctl.is_quiet() && !ctl.is_running());
    ctl.free(&mut rig.dma, quiet);
    assert_eq!((rig.live(), rig.hc.borrow().hc_resets, rig.hc.borrow().usbsts & STS_HCH), (0, 2, STS_HCH));
}

#[test]
fn xhci_usb2_hub_reset_connection_latch_does_not_replace_a_live_slot() {
    let mut rig = Rig::new(2, 0, true, 0);
    let hub = rig.hub(UsbSpeed::High, 7);
    let child = rig.dev(Kind::Keyboard, UsbSpeed::Full);
    rig.hc.borrow_mut().devs[hub].ports[6].connection_on_reset = true;
    rig.plug(2, hub);
    rig.plug_hub(hub, 7, child);
    let mut ctl = rig.start();
    assert!(rig.run(&mut ctl).is_empty());
    let slot = rig.slot_of(child);
    assert_eq!(rig.hc.borrow().devs[hub].ports[6].change, 0);
    assert_eq!(rig.hc.borrow().devs[hub].port_resets, 1);
    assert_eq!(rig.count("disable slot="), 0);
    assert_eq!(notes(&mut ctl).iter().filter(|n| matches!(n, Note::Addressed { .. })).count(), 2);

    // A replacement before the first status read is still connected, but
    // disabled. It must release the old keyboard and enumerate the new one.
    rig.report(child, &A_DOWN);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
    let replacement = rig.dev(Kind::Mouse, UsbSpeed::Full);
    rig.unplug_hub(hub, 7);
    rig.plug_hub(hub, 7, replacement);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
    assert!(notes(&mut ctl).contains(&Note::Gone { slot }));
    assert_eq!((ctl.summary().keyboards, ctl.summary().mice), (0, 1));
    assert_eq!(rig.hc.borrow().devs[hub].port_resets, 2);
    rig.no_faults();
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_stuck_hub_change_yields_and_keeps_sibling_input_live() {
    let mut rig = Rig::new(1, 0, false, 0);
    let hub = rig.hub(UsbSpeed::High, 2);
    let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let child = rig.dev(Kind::Storage, UsbSpeed::Full);
    rig.plug(1, hub);
    rig.plug_hub(hub, 1, kbd);
    rig.plug_hub(hub, 2, child);
    let mut ctl = rig.start();
    rig.run(&mut ctl);
    notes(&mut ctl);
    let live = rig.live();
    let slot = rig.slot_of(child);
    {
        let mut hc = rig.hc.borrow_mut();
        hc.devs[hub].refuse.push((0x23, 1));
        hc.devs[hub].ports[1].change = PORT_CHANGE_CONNECTION;
        hc.deliver_all();
    }
    assert!(rig.run(&mut ctl).is_empty());
    assert_eq!(notes(&mut ctl), [Note::HubPortError { slot: rig.slot_of(hub), port: 2, fault: Fault::Stall }]);
    rig.report(kbd, &A_DOWN);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
    rig.pass(RETRY_NS);
    assert!(rig.run(&mut ctl).is_empty());
    assert!(notes(&mut ctl).is_empty());
    assert_eq!((rig.live(), rig.count("disable slot=")), (live, 0));
    rig.hc.borrow_mut().devs[hub].refuse.clear();
    rig.unplug_hub(hub, 2);
    rig.pass(RETRY_NS);
    rig.run(&mut ctl);
    assert!(notes(&mut ctl).contains(&Note::Gone { slot }));
    assert_eq!(ctl.summary().hub_children, 1);
    rig.no_faults();
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_mock_usb3_hub_sets_depth_and_enumerates_child() {
    let mut rig = Rig::new(2, 3, false, 0);
    let hub = rig.hub(UsbSpeed::Super, 4);
    let inner = rig.hub(UsbSpeed::Super, 2);
    let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Super);
    let mouse = rig.dev(Kind::Mouse, UsbSpeed::Super);
    rig.plug(3, hub);
    rig.plug_hub(hub, 2, inner);
    rig.plug_hub(inner, 1, kbd);
    rig.plug_hub(hub, 4, mouse);
    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    rig.no_faults();
    assert_eq!(ctl.summary(), Summary { devices: 4, hubs: 2, keyboards: 1, mice: 1, hub_children: 3 });
    {
        let hc = rig.hc.borrow();
        assert_eq!((hc.devs[hub].depth, hc.devs[inner].depth), (Some(0), Some(1)));
        assert_eq!((hc.ports[2].resets, hc.ports[2].warm_resets, hc.devs[hub].port_resets, hc.devs[inner].port_resets), (0, 0, 0, 0));
        assert!(hc.devs[kbd].boot && hc.devs[kbd].idle && hc.devs[mouse].boot);
    }
    for (d, route) in [(hub, 0x0), (inner, 0x2), (kbd, 0x12), (mouse, 0x4)] {
        let line = format!("address slot={} root=3 route={:#x} speed=4 tt=0x0000", rig.slot_of(d), route);
        assert!(rig.logged(&line));
    }
    assert!(rig.logged(&format!("hub slot={} ports=4 ttt=0", rig.slot_of(hub))) && rig.logged(&format!("hub slot={} ports=2 ttt=0", rig.slot_of(inner))));
    assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=3 packet=8", rig.slot_of(kbd))));
    assert_eq!(rig.count("evaluate "), 0);
    assert!(notes(&mut ctl).contains(&Note::Hub { slot: rig.slot_of(hub), ports: 4, usb3: true }));

    rig.report(kbd, &A_DOWN);
    rig.report(mouse, &[0, 3, 0xFD, 0]);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN, rel(REL_X, 3), rel(REL_Y, -3), SYN]);

    let stuck = rig.dev(Kind::Keyboard, UsbSpeed::Super);
    rig.hc.borrow_mut().ports[3].failed_link = true;
    rig.plug(4, stuck);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!((rig.hc.borrow().ports[3].warm_resets, rig.hc.borrow().ports[3].resets, ctl.summary().keyboards), (1, 0, 2));
    rig.report(stuck, &B_DOWN);
    assert_eq!(rig.run(&mut ctl), [key(48, 1), SYN]);

    rig.unplug_hub(hub, 2);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
    assert_eq!(ctl.summary(), Summary { devices: 3, hubs: 1, keyboards: 1, mice: 1, hub_children: 1 });
    assert_eq!(rig.slots_in_use(), 3);
    rig.no_faults();
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_stall_and_disconnect_recover_without_leak() {
    let mut rig = Rig::new(4, 2, true, 2);
    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    let idle = rig.live();
    let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let hub = rig.hub(UsbSpeed::High, 4);
    let mouse = rig.dev(Kind::Mouse, UsbSpeed::Full);
    rig.plug(1, kbd);
    rig.plug(2, hub);
    rig.plug_hub(hub, 1, mouse);
    assert_eq!(rig.run(&mut ctl), []);
    let full = rig.live();
    assert_eq!(full - idle, 3 * 4);
    let slot = rig.slot_of(kbd);
    notes(&mut ctl);

    rig.hc.borrow_mut().devs[kbd].stall_in = 1;
    rig.report(kbd, &A_DOWN);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
    assert!(rig.logged(&format!("reset-endpoint slot={} dci=3", slot)) && rig.logged(&format!("set-dequeue slot={} dci=3", slot)));
    assert_eq!(rig.hc.borrow().devs[kbd].halt_clears, 1);
    assert_eq!(notes(&mut ctl), [Note::EndpointReset { slot, dci: 3, code: CC_STALL }]);

    rig.hc.borrow_mut().devs[kbd].error_in = 1;
    rig.report(kbd, &ALL_UP);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
    assert_eq!((rig.hc.borrow().devs[kbd].halt_clears, rig.count(&format!("reset-endpoint slot={} dci=3", slot))), (1, 2));

    rig.hc.borrow_mut().devs[kbd].error_in = 6;
    rig.report(kbd, &B_DOWN);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!(rig.count(&format!("reset-endpoint slot={} dci=3", slot)), 2 + 3);
    let mut rounds = 0;
    let events = loop {
        rig.pass(RETRY_NS);
        let events = rig.run(&mut ctl);
        rounds += 1;
        if !events.is_empty() || rounds == 10 {
            break events;
        }
    };
    assert_eq!((events, rounds), (vec![key(48, 1), SYN], 3));
    rig.report(kbd, &ALL_UP);
    assert_eq!(rig.run(&mut ctl), [key(48, 0), SYN]);
    rig.no_faults();
    notes(&mut ctl);

    rig.report(kbd, &A_DOWN);
    assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
    rig.unplug(1);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
    assert_eq!((rig.live(), rig.slots_in_use(), ctl.summary().keyboards), (full - 4, 2, 0));
    assert!(rig.logged(&format!("disable slot={}", slot)) && notes(&mut ctl).contains(&Note::Gone { slot }));

    rig.plug(1, kbd);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!((rig.live(), ctl.summary().keyboards), (full, 1));
    rig.report(kbd, &[0x01, 0, 0x04, 0, 0, 0, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(29, 1), key(30, 1), SYN]);
    ctl.set_input_room(1);
    rig.unplug(1);
    assert_eq!(rig.run(&mut ctl), []);
    assert!(ctl.input_starved() && rig.live() == full - 4);
    ctl.set_input_room(256);
    assert_eq!(rig.run(&mut ctl), [key(29, 0), key(30, 0), SYN]);
    assert!(!ctl.input_starved());

    rig.report(mouse, &[1, 0, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(0x110, 1), SYN]);
    rig.unplug(2);
    assert_eq!(rig.run(&mut ctl), [key(0x110, 0), SYN]);
    assert_eq!((rig.live(), rig.slots_in_use(), ctl.summary()), (idle, 0, Summary::default()));
    notes(&mut ctl);

    let broken = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    rig.hc.borrow_mut().devs[broken].refuse.push((0x80, 6));
    rig.plug(3, broken);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!((rig.live(), rig.slots_in_use(), rig.hc.borrow().ports[2].resets), (idle, 0, 2));
    let mut lines = Vec::new();
    assert!(!NoteLog::default().write(0, &mut ctl, &mut |line| lines.push(line.to_string())));
    assert_eq!(lines, ["[xhci] 0: root port 3 route 0x0: no device brought up, DeviceDescriptor failed: Stall"]);
    rig.unplug(3);
    assert_eq!(rig.run(&mut ctl), []);

    let second = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    rig.mem.borrow_mut().budget = Some(3);
    rig.plug(4, second);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!((rig.live(), rig.slots_in_use()), (idle, 0));
    let seen = notes(&mut ctl);
    assert!(seen.contains(&Note::Failed { route: Route::root(4), step: Step::Endpoints, fault: Fault::Memory }));
    rig.mem.borrow_mut().budget = None;
    rig.unplug(4);
    rig.run(&mut ctl);
    rig.plug(4, second);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!((rig.live(), ctl.summary().keyboards), (idle + 4, 1));
    rig.no_faults();

    rig.hc.borrow_mut().mute = true;
    rig.unplug(4);
    assert_eq!(rig.run(&mut ctl), []);
    assert!(!ctl.running && ctl.is_running(), "stopped, with a restart to come");
    assert_eq!((rig.hc.borrow().hc_resets, rig.hc.borrow().usbcmd & CMD_RUN, rig.live()), (2, 0, idle));
    assert!(notes(&mut ctl).iter().any(|n| matches!(n, Note::Stopped { .. })));
    assert!(!ctl.pump(&mut rig.dma, &rig.clock, &mut |_| panic!("a stopped controller has no events")));
    rig.no_faults();
    assert!(ctl.is_quiet());
    ctl.free(&mut rig.dma, true);
    assert_eq!(rig.live(), 0);
}

fn rig_with_held_keys() -> (Rig, Ctl, usize, usize) {
    let mut rig = Rig::new(4, 2, false, 0);
    let mut ctl = rig.start();
    let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    let mouse = rig.dev(Kind::Mouse, UsbSpeed::Low);
    rig.plug(1, kbd);
    rig.plug(2, mouse);
    assert_eq!(rig.run(&mut ctl), []);
    rig.report(kbd, &[0x01, 0, 0x04, 0, 0, 0, 0, 0]);
    rig.report(mouse, &[1, 0, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(29, 1), key(30, 1), SYN, key(0x110, 1), SYN]);
    notes(&mut ctl);
    (rig, ctl, kbd, mouse)
}

#[test]
fn xhci_stop_releases_held_keys() {
    let (mut rig, mut ctl, _, _) = rig_with_held_keys();
    let full = rig.live();
    rig.hc.borrow_mut().usbsts |= STS_HSE;
    ctl.set_input_room(2);
    assert_eq!(rig.run(&mut ctl), [key(29, 0), SYN]);
    assert!(!ctl.running && ctl.is_quiet());
    assert!(ctl.owes_releases() && ctl.input_starved());
    assert!(notes(&mut ctl).iter().any(|n| matches!(n, Note::Stopped { status } if status & STS_HSE != 0)));
    assert_eq!(rig.run(&mut ctl), []);
    assert!(ctl.owes_releases());
    ctl.set_input_room(1);
    assert_eq!(rig.run(&mut ctl), []);
    ctl.set_input_room(256);
    assert_eq!(rig.run(&mut ctl), [key(30, 0), key(0x110, 0), SYN]);
    assert!(!ctl.owes_releases() && !ctl.input_starved());
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!(rig.live(), full);
    rig.no_faults();
    ctl.free(&mut rig.dma, true);
    assert_eq!(rig.live(), 0);

    let (mut rig, mut ctl, _, _) = rig_with_held_keys();
    assert!(ctl.halt(&rig.clock));
    assert_eq!(rig.run(&mut ctl), [key(29, 0), key(30, 0), key(0x110, 0), SYN]);
    ctl.free(&mut rig.dma, true);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_stopped_controller_restarts_with_backoff_and_brings_its_devices_back() {
    #[derive(Default)]
    struct Seen(Vec<u8>, Vec<u8>);
    impl UsbHostClient for Seen {
        fn on_device_detached(&mut self, slot: u8) {
            self.1.push(slot);
        }
        fn on_device_attached(&mut self, dev: AttachedDevice<'_>, _: &mut dyn UsbDeviceCap) -> bool {
            self.0.push(dev.slot);
            false
        }
    }
    for status in [STS_HSE, STS_HCH] {
        let mut rig = Rig::new(4, 2, false, 2);
        let mut ctl = rig.start();
        let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
        let hub = rig.hub(UsbSpeed::High, 4);
        let mouse = rig.dev(Kind::Mouse, UsbSpeed::Full);
        rig.plug(1, kbd);
        rig.plug(2, hub);
        rig.plug_hub(hub, 1, mouse);
        let mut seen = Seen::default();
        assert_eq!(rig.run_with(&mut ctl, &mut seen), []);
        let (full, attached) = (rig.live(), seen.0.clone());
        rig.report(kbd, &A_DOWN);
        assert_eq!(rig.run_with(&mut ctl, &mut seen), [key(30, 1), SYN]);
        for round in 1..=3u32 {
            rig.hc.borrow_mut().usbsts |= status;
            let released = rig.run_with(&mut ctl, &mut seen);
            assert_eq!(released, if round == 1 { vec![key(30, 0), SYN] } else { vec![] });
            assert_eq!(seen.1.len(), attached.len() * round as usize, "every class driver hears of it once");
            // The hub loses its power with its port; its children connect again after.
            for port in rig.hc.borrow_mut().devs[hub].ports.iter_mut() {
                (port.powered, port.connected, port.enabled, port.change) = (false, false, false, 0);
            }
            rig.pass((super::RESTART_NS << (round - 1)) / 2);
            assert_eq!(rig.run_with(&mut ctl, &mut seen), []);
            assert!(!ctl.running && ctl.is_running(), "restart {round} waits its time");
            rig.pass(super::RESTART_NS << (round - 1));
            assert_eq!(rig.run_with(&mut ctl, &mut seen), []);
            assert!(ctl.running);
            assert_eq!((rig.live(), ctl.summary().keyboards, ctl.summary().mice, ctl.summary().hubs), (full, 1, 1, 1));
        }
        rig.report(kbd, &A_DOWN);
        rig.report(kbd, &ALL_UP);
        assert_eq!(rig.run_with(&mut ctl, &mut seen), [key(30, 1), SYN, key(30, 0), SYN]);
        assert_eq!(ctl.restarts.tries(), 3);
        rig.pass(super::STABLE_NS);
        rig.hc.borrow_mut().usbsts |= status;
        rig.run(&mut ctl);
        assert_eq!(ctl.restarts.tries(), 0, "a stable run is forgiven its earlier restarts");
        rig.no_faults();
        assert!(ctl.halt(&rig.clock) && !ctl.is_running(), "a halt that was asked for is final");
        ctl.free(&mut rig.dma, true);
        assert_eq!(rig.live(), 0);
    }
}

#[test]
fn xhci_gives_up_on_a_controller_that_keeps_failing() {
    let mut rig = Rig::new(4, 2, false, 0);
    let kbd = rig.dev(Kind::Keyboard, UsbSpeed::Low);
    rig.plug(1, kbd);
    let mut ctl = rig.start();
    rig.hc.borrow_mut().mute = true;
    // Only its reset halts it, which is no reason to give up sooner.
    rig.hc.borrow_mut().stuck_run = true;
    let mut turns = 0;
    while ctl.is_running() {
        rig.run(&mut ctl);
        rig.pass(100 * MS);
        turns += 1;
        assert!(turns < 1000);
    }
    // One reset at the start, one for each stop and one for each restart.
    let resets = 2 + 2 * super::MAX_RESTARTS;
    assert_eq!(rig.hc.borrow().hc_resets, resets);
    rig.pass(super::STABLE_NS);
    assert_eq!(rig.run(&mut ctl), []);
    assert_eq!(rig.hc.borrow().hc_resets, resets);
    assert!(ctl.is_quiet());
    ctl.free(&mut rig.dma, true);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_stuck_reset_keeps_dma_until_device_is_cut_off() {
    let stuck = || {
        let (mut rig, mut ctl, _, _) = rig_with_held_keys();
        let full = rig.live();
        {
            let mut hc = rig.hc.borrow_mut();
            hc.mute = true;
            hc.stuck_reset = true;
        }
        rig.unplug(1);
        assert_eq!(rig.run(&mut ctl), [key(29, 0), key(30, 0), SYN, key(0x110, 0), SYN]);
        assert!(!ctl.is_running() && !ctl.is_quiet());
        assert_eq!(rig.hc.borrow().hc_resets, 1);
        assert_eq!(rig.live(), full);
        assert!(!ctl.halt(&rig.clock) && !ctl.is_quiet());
        (rig, ctl, full)
    };
    let (mut rig, ctl, full) = stuck();
    ctl.free(&mut rig.dma, false);
    assert_eq!(rig.live(), full);
    let (mut rig, ctl, _) = stuck();
    ctl.free(&mut rig.dma, true);
    assert_eq!(rig.live(), 0);
}

// --- Slice 1 New Named Tests (6 xHCI tests + 1 in usb.rs = 7 total) ------------------------------

#[test]
fn xhci_endpoint_context_all_six_types_and_speeds() {
    let unpack = |ctx: [u32; 5]| {
        let mult = (ctx[0] >> 8) & 3;
        let interval = (ctx[0] >> 16) & 0xFF;
        let cerr = (ctx[1] >> 1) & 3;
        let ep_type = (ctx[1] >> 3) & 7;
        let mbs = (ctx[1] >> 8) & 0xFF;
        let mps = ctx[1] >> 16;
        let avg = ctx[4] & 0xFFFF;
        let max_esit = ctx[4] >> 16;
        (ep_type, cerr, mult, mbs, interval, mps, max_esit, avg)
    };

    // 1. Control EP0
    let ep0 = EndpointDesc { address: 0x00, attributes: 0, max_packet: 0, interval: 0 };
    assert_eq!(unpack(endpoint_context(UsbSpeed::Super, &ep0, None, 0x2001)), (EP_CONTROL, 3, 0, 0, 0, 512, 0, 8));

    // 2. Bulk OUT & Bulk IN across FS/HS/SS/SSP
    let bulk_out = EndpointDesc { address: 0x02, attributes: 2, max_packet: 512, interval: 0 };
    let bulk_in = EndpointDesc { address: 0x81, attributes: 2, max_packet: 1024, interval: 0 };
    let ss_bulk = SsEpCompanionDesc { max_burst: 15, attributes: 0, bytes_per_interval: 0 };
    assert_eq!(unpack(endpoint_context(UsbSpeed::High, &bulk_out, None, 0x3001)), (EP_BULK_OUT, 3, 0, 0, 0, 512, 0, 3072));
    assert_eq!(unpack(endpoint_context(UsbSpeed::Super, &bulk_in, Some(&ss_bulk), 0x3001)), (EP_BULK_IN, 3, 0, 15, 0, 1024, 0, 3072));
    assert_eq!(unpack(endpoint_context(UsbSpeed::SuperPlus, &bulk_in, Some(&ss_bulk), 0x3001)), (EP_BULK_IN, 3, 0, 15, 0, 1024, 0, 3072));

    // 3. Interrupt OUT & IN across LS/FS/HS/SS
    let int_out = EndpointDesc { address: 0x03, attributes: 3, max_packet: (1 << 11) | 64, interval: 4 };
    let int_in = EndpointDesc { address: 0x83, attributes: 3, max_packet: 64, interval: 10 };
    let ss_int = SsEpCompanionDesc { max_burst: 2, attributes: 0, bytes_per_interval: 192 };
    assert_eq!(unpack(endpoint_context(UsbSpeed::High, &int_out, None, 0x4001)), (EP_INTERRUPT_OUT, 3, 0, 1, 3, 64, 128, 128));
    assert_eq!(unpack(endpoint_context(UsbSpeed::Low, &int_in, None, 0x4001)), (EP_INTERRUPT_IN, 3, 0, 0, 6, 64, 64, 64));
    assert_eq!(unpack(endpoint_context(UsbSpeed::Full, &int_in, None, 0x4001)), (EP_INTERRUPT_IN, 3, 0, 0, 6, 64, 64, 64));
    assert_eq!(unpack(endpoint_context(UsbSpeed::Super, &int_in, Some(&ss_int), 0x4001)), (EP_INTERRUPT_IN, 3, 0, 2, 9, 64, 192, 192));

    // 4. Isoch OUT & IN across FS/HS/SS/SSP — critical silicon invariants!
    // FS Isoch: CErr=0, Mult=0, MaxBurst=0, Interval = bInterval + 2 (3..=18)
    let isoch_fs = EndpointDesc { address: 0x04, attributes: 0x05, max_packet: 192, interval: 1 };
    assert_eq!(unpack(endpoint_context(UsbSpeed::Full, &isoch_fs, None, 0x5001)), (EP_ISOCH_OUT, 0, 0, 0, 3, 192, 192, 192));
    let isoch_fs16 = EndpointDesc { address: 0x84, attributes: 0x05, max_packet: 192, interval: 16 };
    assert_eq!(unpack(endpoint_context(UsbSpeed::Full, &isoch_fs16, None, 0x5001)), (EP_ISOCH_IN, 0, 0, 0, 18, 192, 192, 192));

    // HS Isoch: CErr=0, Mult=0 (EVEN IF ss_comp was passed!), MaxBurst = hs_additional_tx (0..=2), Interval = bInterval - 1
    let isoch_hs = EndpointDesc { address: 0x85, attributes: 0x05, max_packet: (2 << 11) | 1024, interval: 1 };
    let bogus_ss = SsEpCompanionDesc { max_burst: 7, attributes: 2, bytes_per_interval: 9999 };
    assert_eq!(
        unpack(endpoint_context(UsbSpeed::High, &isoch_hs, Some(&bogus_ss), 0x6001)),
        (EP_ISOCH_IN, 0, 0, 2, 0, 1024, 3072, 3072),
        "USB 2.0 HS Isoch MUST have CErr=0, Mult=0, MaxBurst=2, MaxESIT=3072"
    );

    // SS & SSP Isoch: CErr=0, Mult = ss.attributes & 3, MaxBurst = ss.max_burst, Interval = bInterval - 1, MaxESIT = ss.bytes_per_interval
    let isoch_ss = EndpointDesc { address: 0x86, attributes: 0x05, max_packet: 1024, interval: 2 };
    let ss_isoch = SsEpCompanionDesc { max_burst: 5, attributes: 2, bytes_per_interval: 18432 };
    assert_eq!(
        unpack(endpoint_context(UsbSpeed::Super, &isoch_ss, Some(&ss_isoch), 0x7001)),
        (EP_ISOCH_IN, 0, 2, 5, 1, 1024, 18432, 18432)
    );
    assert_eq!(
        unpack(endpoint_context(UsbSpeed::SuperPlus, &isoch_ss, Some(&ss_isoch), 0x7001)),
        (EP_ISOCH_IN, 0, 2, 5, 1, 1024, 18432, 18432)
    );
}

#[test]
fn xhci_control_out_data_stage_and_stall_recovery() {
    let mut rig = Rig::new(2, 0, false, 0);
    let dev_idx = rig.dev(Kind::Custom, UsbSpeed::High);
    // Inject one EP0 STALL on the second class Control OUT (`SET_CUR`) request.
    rig.hc.borrow_mut().devs[dev_idx].refuse_once.push_back((0x21, 0x02));
    rig.plug(1, dev_idx);

    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    let slot = rig.slot_of(dev_idx);
    assert_ne!(slot, 0);

    let payload: [u8; 34] = core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(0x11));
    let mut tx = payload;
    let setup_out = SetupPacket::class_interface_out(0x01, 0x0100, 1, 34);
    let mut dummy_in = |_e: VirtioInputEvent| {};
    {
        let mut cap = ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut dummy_in).expect("slot attached");
        let sent = cap.control_transfer(setup_out, &mut tx, 500).expect("34-byte Control OUT SET_CUR succeeds");
        assert_eq!(sent, 34);
        // Verify mismatched length is rejected safely.
        assert_eq!(cap.control_transfer(setup_out, &mut tx[..16], 500), Err(UsbError::InvalidArg));

        // Now trigger EP0 STALL on (0x21, 0x02) and verify EP0 recovers so the next Control IN succeeds!
        let stall_setup = SetupPacket::class_interface_out(0x02, 0x0100, 1, 4);
        let mut small = [1u8, 2, 3, 4];
        assert_eq!(cap.control_transfer(stall_setup, &mut small, 500), Err(UsbError::Stall));

        // Next Control IN reads back the 34-byte payload that reached the mock device.
        let mut rx = [0u8; 34];
        let got = cap.control_transfer(SetupPacket::class_interface_in(0x81, 0x0100, 1, 34), &mut rx, 500).expect("Control IN after EP0 STALL recovery succeeds");
        assert_eq!(got, 34);
        assert_eq!(rx, payload);
    }

    // Mock controller verifies NO TRB_ISP was set on Control OUT Data TRB and exact payload arrived.
    rig.no_faults();
    assert_eq!(rig.hc.borrow().devs[dev_idx].control_out_rx.len(), 1);
    assert_eq!(rig.hc.borrow().devs[dev_idx].control_out_rx[0].1, payload);
    assert!(rig.logged(&format!("reset-endpoint slot={} dci=1", slot)), "EP0 Reset Endpoint ran after STALL");
    assert!(rig.logged(&format!("set-dequeue slot={} dci=1", slot)), "EP0 Set TR Dequeue ran after STALL");

    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

fn interrupt_client() -> (Rig, Ctl, usize, u8) {
    let cfg = vec![9, 2, 25, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, 0, 0, 0, 7, 5, 0x81, 3, 64, 0, 1];
    let mut rig = Rig::new(2, 0, false, 0);
    let dev = rig.custom_dev(UsbSpeed::Full, cfg.clone());
    rig.plug(1, dev);
    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    let slot = rig.slot_of(dev);
    let ep = EndpointDesc { address: 0x81, attributes: 3, max_packet: 64, interval: 1 };
    ctl.slot_cap(slot, &cfg, &mut rig.dma, &rig.clock, &mut |_| {}).unwrap().configure_endpoints(&[(ep, None)]).unwrap();
    (rig, ctl, dev, slot)
}

#[test]
fn xhci_interrupt_poll_keeps_one_packet_armed_and_copies_once() {
    let (mut rig, mut ctl, dev, slot) = interrupt_client();
    let mut data = [0xaa; 64];
    let start = rig.clock.now_ns();
    let live = rig.live();
    {
        let mut input = |_| {};
        let mut cap = ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut input).unwrap();
        assert_eq!(cap.poll_interrupt_in(1, &mut data), Err(UsbError::InvalidArg));
        for _ in 0..1000 {
            assert_eq!(cap.poll_interrupt_in(0x81, &mut data), Ok(None));
        }
        assert_eq!(cap.interrupt_in(0x81, &mut data, 1), Err(UsbError::InvalidArg));
    }
    assert_eq!(rig.clock.now_ns(), start);
    assert_eq!(ctl.pipes.iter().flatten().next().unwrap().ring.enqueue_index(), 1);
    assert_eq!(data, [0xaa; 64]);
    rig.pass(50 * MS);
    rig.report(dev, &[1; 34]);
    rig.report(dev, &[2; 64]);
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data[..33]), Err(Fault::InvalidArg));
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(34)));
    assert_eq!(&data[..34], &[1; 34]);
    assert_eq!(&data[34..], &[0xaa; 30]);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(64)));
    assert_eq!(data, [2; 64]);
    rig.report(dev, &[]);
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(0)));
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    for i in 0..=255 {
        rig.report(dev, &[i]);
        rig.run(&mut ctl);
        assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(1)));
        assert_eq!(data[0], i);
    }
    assert_eq!(rig.live(), live);
    assert_eq!(rig.count("stop-endpoint"), 0);
    assert_eq!(rig.count("set-dequeue"), 0);
    rig.unplug(1);
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Err(Fault::Disconnected));
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
    rig.no_faults();
}

#[test]
fn xhci_interrupt_poll_survives_control_and_rejects_replaced_ring() {
    let (mut rig, mut ctl, dev, slot) = interrupt_client();
    let mut data = [0; 64];
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    rig.report(dev, &[9]);
    // The control request drains the pending report while waiting for EP0.
    let setup = SetupPacket::get_descriptor(DESC_DEVICE, 0, 18);
    let mut descriptor = [0; 18];
    let mut input = |_| {};
    {
        let mut cap = ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut input).unwrap();
        assert_eq!(cap.control_transfer(setup, &mut descriptor, 10), Ok(18));
        assert_eq!(cap.poll_interrupt_in(0x81, &mut data), Ok(Some(1)));
        assert_eq!(data[0], 9);
    }
    let old = ctl.pipes.iter().flatten().next().unwrap().ring.trb_bus(1);
    let ep = EndpointDesc { address: 0x81, attributes: 3, max_packet: 64, interval: 1 };
    ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut input).unwrap().configure_endpoints(&[(ep, None)]).unwrap();
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    rig.hc.borrow_mut().transfer_event(slot, 3, old, CC_STALL, 64);
    rig.report(dev, &[10]);
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(1)));
    assert_eq!(data[0], 10);
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
    rig.no_faults();
}

#[test]
fn xhci_interrupt_poll_discards_stale_events_and_preserves_stall() {
    let (mut rig, mut ctl, dev, slot) = interrupt_client();
    let mut data = [0xaa; 64];
    let old = ctl.pipes.iter().flatten().next().unwrap().ring.trb_bus(0);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut |_| {}).unwrap().reset_endpoint(0x81).unwrap();
    assert_eq!(rig.count("stop-endpoint"), 1);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    rig.hc.borrow_mut().transfer_event(slot, 3, old, CC_SUCCESS, 0);
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    rig.hc.borrow_mut().devs[dev].stall_in = 1;
    rig.report(dev, &[5]);
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Err(Fault::Stall));
    assert_eq!(data, [0xaa; 64]);
    ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut |_| {}).unwrap().reset_endpoint(0x81).unwrap();
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None));
    rig.run(&mut ctl);
    assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(1)));
    assert_eq!(data[0], 5);
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
    rig.no_faults();
}

#[test]
fn xhci_polled_bulk_pipes_move_one_packet_and_dropped_endpoints_come_back() {
    #[rustfmt::skip]
    let cfg: Vec<u8> = vec![
        9, 2, 32, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 2, 0xff, 0, 0, 0,
        7, 5, 0x81, 2, 0, 2, 0,
        7, 5, 0x02, 2, 0, 2, 0,
    ];
    let mut rig = Rig::new(2, 0, false, 0);
    let dev = rig.custom_dev(UsbSpeed::High, cfg.clone());
    rig.plug(1, dev);
    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    let slot = rig.slot_of(dev);
    let idle = rig.live();
    let eps = [0x81, 0x02].map(|address| (EndpointDesc { address, attributes: 2, max_packet: 512, interval: 0 }, None));
    let mut data = [0; 512];
    for round in 1..3 {
        ctl.slot_cap(slot, &cfg, &mut rig.dma, &rig.clock, &mut |_| {}).unwrap().configure_endpoints(&eps).unwrap();
        let packets = [&[round; 512][..], &[round; 9], &[]];
        rig.hc.borrow_mut().devs[dev].bulk_in_queue.extend(packets.map(<[u8]>::to_vec));
        assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(None), "armed");
        for packet in packets {
            assert_eq!(ctl.poll_out(slot, 2, packet), Ok(None), "queued");
            rig.run(&mut ctl);
            assert_eq!(ctl.poll_out(slot, 2, packet), Ok(Some(packet.len())), "taken once");
            assert_eq!(ctl.poll_interrupt_in(slot, 0x81, &mut data), Ok(Some(packet.len())));
            assert_eq!(&data[..packet.len()], packet);
        }
        assert_eq!(rig.hc.borrow_mut().devs[dev].bulk_out_rx.drain(..).collect::<Vec<_>>(), packets[..2], "each packet reached the device once");
        assert_eq!(ctl.poll_out(slot, 2, &[0; 513]), Err(Fault::InvalidArg));
        assert_eq!(ctl.poll_out(slot, 0x81, &[]), Err(Fault::InvalidArg));
        ctl.slot_cap(slot, &cfg, &mut rig.dma, &rig.clock, &mut |_| {}).unwrap().drop_endpoints().unwrap();
        assert_eq!(ctl.poll_out(slot, 2, &[]), Err(Fault::InvalidArg), "no pipe is left");
        assert_eq!(rig.live(), idle, "nor its memory");
    }
    assert_eq!(rig.hc.borrow().devs[dev].zlp_out_count, 2);
    rig.no_faults();
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_dropped_boot_keyboard_releases_its_keys_and_leaves_the_mouse() {
    let (mut rig, mut ctl, kbd, mouse) = rig_with_held_keys();
    let slot = rig.slot_of(kbd);
    let mut out = Vec::new();
    ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut |e| out.push(e)).unwrap().drop_endpoints().unwrap();
    assert_eq!(out, [key(29, 0), key(30, 0), SYN]);
    rig.report(mouse, &[0, 0, 0, 0]);
    assert_eq!(rig.run(&mut ctl), [key(0x110, 0), SYN]);
    let ep = EndpointDesc { address: 0x81, attributes: 3, max_packet: 8, interval: 10 };
    ctl.slot_cap(slot, &[], &mut rig.dma, &rig.clock, &mut |_| {}).unwrap().configure_endpoints(&[(ep, None)]).expect("a client may take the endpoint");
    rig.no_faults();
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_bulk_in_out_short_packet_zlp_64k_split_and_stall() {
    #[rustfmt::skip]
    let bulk_cfg: Vec<u8> = vec![
        9, 2, 32, 0, 1, 1, 0, 0xA0, 50,
        9, 4, 0, 0, 2, 0x08, 0x06, 0x50, 0,
        7, 5, 0x81, 0x02, 0x00, 0x02, 0, // Bulk IN 512B (DCI 3)
        7, 5, 0x02, 0x02, 0x00, 0x02, 0, // Bulk OUT 512B (DCI 4)
    ];

    let mut rig = Rig::new(2, 0, false, 0);
    let dev_idx = rig.custom_dev(UsbSpeed::High, bulk_cfg.clone());
    rig.hc.borrow_mut().devs[dev_idx].bulk_loopback = true;
    rig.plug(1, dev_idx);

    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    let slot = rig.slot_of(dev_idx);
    let ep_in = EndpointDesc { address: 0x81, attributes: 0x02, max_packet: 512, interval: 0 };
    let ep_out = EndpointDesc { address: 0x02, attributes: 0x02, max_packet: 512, interval: 0 };

    // Position arena offset so the Bulk IN 16 KiB buffer starts at 0x...E000 and crosses a 64 KiB boundary at +8192!
    {
        let mut m = rig.mem.borrow_mut();
        let cur = m.bytes.len();
        let target = ((cur + 0x1_0000) & !0xFFFF) + 0xD000;
        m.bytes.resize(target, 0);
    }

    let mut dummy_in = |_e: VirtioInputEvent| {};
    {
        let mut cap = ctl.slot_cap(slot, &bulk_cfg, &mut rig.dma, &rig.clock, &mut dummy_in).unwrap();
        cap.configure_endpoints(&[(ep_in, None), (ep_out, None)]).expect("configure bulk endpoints");

        // 1. Bulk OUT + Bulk IN echo of 12,288 bytes (crosses 64 KiB boundary on Bulk IN buffer!).
        rig.hc.borrow_mut().td_trb_log.clear();
        let tx_big: Vec<u8> = (0..12_288).map(|i| ((i * 13 + 5) & 0xFF) as u8).collect();
        assert_eq!(cap.bulk_out(0x02, &tx_big, 500), Ok(12_288));
        let mut rx_big = vec![0u8; 12_288];
        assert_eq!(cap.bulk_in(0x81, &mut rx_big, 500), Ok(12_288));
        assert_eq!(rx_big, tx_big, "12 KiB Bulk OUT/IN echo matches byte-for-byte");

        // Verify the 64 KiB split occurred with TRB_CHAIN=true, TD Size=8 (4096/512) on TRB 0 and TRB_CHAIN=false, TD Size=0, TRB_IOC=true on TRB 1!
        let trbs = rig.hc.borrow().td_trb_log.clone();
        assert!(
            trbs.windows(2).any(|w| {
                w[0] == (8192, 8, true, false, true) && w[1] == (4096, 0, false, true, true)
            }),
            "expected 64 KiB split Bulk IN TD (8192B td_size=8 chain=1 -> 4096B td_size=0 ioc=1), got {:?}",
            trbs
        );

        // 2. Explicit 0-byte ZLP on Bulk OUT.
        assert_eq!(cap.bulk_out(0x02, &[], 500), Ok(0));
        assert_eq!(rig.hc.borrow().devs[dev_idx].zlp_out_count, 1, "ZLP received by device");

        // 3. Two-event short packet across the 64 KiB split Bulk IN TD:
        // Queue a 3,000-byte reply (ends inside TRB 0 of the 12,288-byte 2-TRB TD!).
        let short_data: Vec<u8> = (0..3000).map(|i| (i ^ 0xA5) as u8).collect();
        rig.hc.borrow_mut().devs[dev_idx].bulk_in_queue.push_back(short_data.clone());
        let mut rx_short = vec![0u8; 12_288];
        let got = cap.bulk_in(0x81, &mut rx_short, 500).expect("two-event short packet succeeds");
        assert_eq!(got, 3000, "two-event short-packet state machine returns exact 3000 bytes");
        assert_eq!(&rx_short[..3000], &short_data[..]);

        // 4. Bulk IN STALL -> Reset Endpoint + CLEAR_FEATURE(ENDPOINT_HALT) + Set TR Dequeue -> recovery!
        rig.hc.borrow_mut().devs[dev_idx].bulk_stall_once = 1;
        rig.hc.borrow_mut().devs[dev_idx].bulk_in_queue.push_back(b"recovered-ok".to_vec());
        let mut buf = [0u8; 64];
        assert_eq!(cap.bulk_in(0x81, &mut buf, 500), Err(UsbError::Stall));
        // Second call while halted fails immediately without ringing doorbell.
        assert_eq!(cap.bulk_in(0x81, &mut buf, 500), Err(UsbError::Stall));
        cap.reset_endpoint(0x81).expect("reset_endpoint recovers stalled Bulk IN");
        let n = cap.bulk_in(0x81, &mut buf, 500).expect("Bulk IN works immediately after reset_endpoint");
        assert_eq!(&buf[..n], b"recovered-ok");
    }

    assert!(rig.logged(&format!("reset-endpoint slot={} dci=3", slot)));
    assert!(rig.logged(&format!("set-dequeue slot={} dci=3", slot)));
    assert_eq!(rig.hc.borrow().devs[dev_idx].halt_clears, 1, "CLEAR_FEATURE(ENDPOINT_HALT) sent");
    rig.no_faults();

    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_alt_setting_switch_drop_add_and_zero_dma_leak() {
    // Composite audio-style config:
    // IF 0 Alt 0: control only (0 EPs)
    // IF 1 Alt 0: zero-bandwidth (0 EPs)
    // IF 1 Alt 2: Isoch IN EP 0x81 (DCI 3, 512B, bInterval=1) + Isoch OUT EP 0x02 (DCI 4, 512B, bInterval=1)
    #[rustfmt::skip]
    let audio_cfg: Vec<u8> = vec![
        9, 2, 50, 0, 2, 1, 0, 0xA0, 50,
        9, 4, 0, 0, 0, 0x01, 0x01, 0x00, 0,
        9, 4, 1, 0, 0, 0x01, 0x02, 0x00, 0,
        9, 4, 1, 2, 2, 0x01, 0x02, 0x00, 0,
        7, 5, 0x81, 0x05, 0x00, 0x02, 1,
        7, 5, 0x02, 0x05, 0x00, 0x02, 1,
    ];

    let mut rig = Rig::new(2, 0, false, 0);
    let dev_idx = rig.custom_dev(UsbSpeed::High, audio_cfg.clone());
    rig.plug(1, dev_idx);

    let mut ctl = rig.start();
    assert_eq!(rig.run(&mut ctl), []);
    let slot = rig.slot_of(dev_idx);
    let pre_open_live = rig.live();

    let mut dummy_in = |_e: VirtioInputEvent| {};
    let mem_handle = rig.mem.clone();
    let hc_handle = rig.hc.clone();
    {
        let mut cap = ctl.slot_cap(slot, &audio_cfg, &mut rig.dma, &rig.clock, &mut dummy_in).unwrap();

        // Alt 0 -> Alt 2: adds DCI 3 and DCI 4 (4 new DMA buffers: 2 rings + 2 data bufs).
        cap.set_interface(1, 2).expect("switch IF 1 to Alt 2");
        assert_eq!(mem_handle.borrow().live.len(), pre_open_live + 4, "two Isoch pipes allocate 4 DMA buffers");
        assert_eq!(hc_handle.borrow().devs[dev_idx].alt_settings[1], 2);

        // Alt 2 -> Alt 0: drops DCI 3 and DCI 4; DMA live returns to exact pre_open_live!
        cap.set_interface(1, 0).expect("switch IF 1 back to Alt 0");
        assert_eq!(mem_handle.borrow().live.len(), pre_open_live, "zero DMA leak after dropping Alt 2 endpoints");
        assert_eq!(hc_handle.borrow().devs[dev_idx].alt_settings[1], 0);
    }

    // Verify exact Drop Flags, Add Flags, and Context Entries on both Configure Endpoint commands!
    let history = rig.hc.borrow().cfg_history.clone();
    assert_eq!(history.len(), 2, "two Configure Endpoint commands issued");
    assert_eq!(history[0], (0, 1 | (1 << 3) | (1 << 4), 4), "Alt 0 -> Alt 2: Drop=0, Add=Slot|DCI3|DCI4, Entries=4");
    assert_eq!(history[1], ((1 << 3) | (1 << 4), 1, 1), "Alt 2 -> Alt 0: Drop=DCI3|DCI4, Add=Slot, Entries=1");
    rig.no_faults();

    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_isoch_in_out_stream_underrun_missed_service_and_unplug() {
    // High-speed Isoch IN (0x81, DCI 3, 256B, bInterval=1) + Isoch OUT (0x02, DCI 4, 256B, bInterval=1) on IF 1 Alt 1.
    #[rustfmt::skip]
    let isoch_cfg: Vec<u8> = vec![
        9, 2, 41, 0, 2, 1, 0, 0xA0, 50,
        9, 4, 0, 0, 0, 0x01, 0x01, 0x00, 0,
        9, 4, 1, 1, 2, 0x01, 0x02, 0x00, 0,
        7, 5, 0x81, 0x05, 0x00, 0x01, 1,
        7, 5, 0x02, 0x05, 0x00, 0x01, 1,
    ];

    struct IsochClient {
        hc: Rc<RefCell<Hc>>,
        attached_slot: Option<u8>,
        in_stream: Option<PipeId>,
        out_stream: Option<PipeId>,
        in_ok_packets: usize,
        in_statuses: Vec<IsochStatus>,
        out_seq: u32,
        out_refills: usize,
        detached_before_disable: bool,
    }

    impl UsbHostClient for IsochClient {
        fn on_device_attached(&mut self, dev: AttachedDevice<'_>, cap: &mut dyn UsbDeviceCap) -> bool {
            assert!(cap.is_connected());
            cap.set_interface(1, 1).expect("select Isoch Alt 1");
            let in_id = cap
                .open_isoch_stream(
                    0x81,
                    IsochStreamConfig {
                        max_packet: 256,
                        max_burst: 0,
                        mult: 0,
                        bytes_per_interval: 256,
                        interval: 1,
                        ring_packets: 16,
                        dir_in: true,
                    },
                )
                .expect("open Isoch IN stream");
            let out_id = cap
                .open_isoch_stream(
                    0x02,
                    IsochStreamConfig {
                        max_packet: 256,
                        max_burst: 0,
                        mult: 0,
                        bytes_per_interval: 256,
                        interval: 1,
                        ring_packets: 16,
                        dir_in: false,
                    },
                )
                .expect("open Isoch OUT stream");
            self.attached_slot = Some(dev.slot);
            self.in_stream = Some(PipeId::from_isoch_stream_id(in_id));
            self.out_stream = Some(PipeId::from_isoch_stream_id(out_id));
            true
        }

        fn on_device_detached(&mut self, slot: u8) {
            assert_eq!(self.attached_slot, Some(slot));
            // CRITICAL INVARIANT (§0.4): on_device_detached MUST fire strictly BEFORE Disable Slot!
            let disable_logged = self.hc.borrow().log.iter().any(|l| l == &format!("disable slot={}", slot));
            assert!(!disable_logged, "on_device_detached must fire BEFORE Disable Slot");
            self.detached_before_disable = true;
        }

        fn on_isoch_in(&mut self, done: IsochDone<'_>) -> bool {
            assert_eq!(Some(done.pipe), self.in_stream);
            match done.status {
                IsochStatus::Ok | IsochStatus::ShortPacket => {
                    self.in_ok_packets += 1;
                }
                other => {
                    self.in_statuses.push(other);
                }
            }
            true
        }

        fn on_isoch_out_refill(&mut self, _slot: u8, pipe: PipeId, dst: &mut [u8]) -> Option<usize> {
            assert_eq!(Some(pipe), self.out_stream);
            self.out_seq += 1;
            self.out_refills += 1;
            let n = 64.min(dst.len());
            dst[..n].fill((self.out_seq & 0xFF) as u8);
            Some(n)
        }
    }

    let mut rig = Rig::new(2, 0, false, 0);
    let mut ctl = rig.start();
    let idle = rig.live();

    let dev_idx = rig.custom_dev(UsbSpeed::High, isoch_cfg);
    rig.plug(1, dev_idx);

    let mut client = IsochClient {
        hc: rig.hc.clone(),
        attached_slot: None,
        in_stream: None,
        out_stream: None,
        in_ok_packets: 0,
        in_statuses: Vec::new(),
        out_seq: 0,
        out_refills: 0,
        detached_before_disable: false,
    };

    rig.run_with(&mut ctl, &mut client);
    assert!(client.attached_slot.is_some());
    assert!(rig.live() > idle, "Isoch streams hold DMA buffers while active");

    // Stream 288 continuous Isoch IN & OUT packets (wrapping both the 16-slot circular DMA slab
    // and the 256-entry TRB transfer ring Link!)
    for round in 0..36u16 {
        rig.pass(1_000_000); // advances MFINDEX by 8 microframes
        {
            let mut hc = rig.hc.borrow_mut();
            for p in 0..8u16 {
                let seq = ((round * 8 + p) & 0xFF) as u8;
                hc.devs[dev_idx].isoch_in_queue.push_back(vec![seq; 128]);
            }
            hc.devs[dev_idx].isoch_out_budget += 8;
            hc.deliver_all();
        }
        rig.run_with(&mut ctl, &mut client);
    }
    assert_eq!(client.in_ok_packets, 288, "all 288 continuous Isoch IN packets streamed across slab & TRB ring wrap");
    assert_eq!(client.out_refills, 288, "Isoch OUT continuously replenished across slab & TRB ring wrap");
    assert_eq!(rig.hc.borrow().devs[dev_idx].isoch_out_rx.len(), 288, "device received all 288 Isoch OUT packets");
    assert!(ctl.mfindex() > 0, "MFINDEX advances with runtime clock");

    // Inject CC_RING_OVERRUN on IN, CC_RING_UNDERRUN on OUT, and CC_MISSED_SERVICE on IN;
    // verify automatic replenishment without halting, then stream 8 more packets cleanly!
    {
        let mut hc = rig.hc.borrow_mut();
        hc.devs[dev_idx].isoch_in_errors.push_back(CC_RING_OVERRUN);
        hc.devs[dev_idx].isoch_out_errors.push_back(CC_RING_UNDERRUN);
        hc.deliver_all();
    }
    rig.run_with(&mut ctl, &mut client);
    {
        let mut hc = rig.hc.borrow_mut();
        hc.devs[dev_idx].isoch_in_errors.push_back(CC_MISSED_SERVICE);
        for p in 0..8u8 {
            hc.devs[dev_idx].isoch_in_queue.push_back(vec![0xE0 + p; 128]);
        }
        hc.devs[dev_idx].isoch_out_budget += 8;
        hc.deliver_all();
    }
    rig.run_with(&mut ctl, &mut client);

    assert!(client.in_statuses.contains(&IsochStatus::Overrun), "CC_RING_OVERRUN observed: {:?}", client.in_statuses);
    assert!(client.in_statuses.contains(&IsochStatus::MissedService), "CC_MISSED_SERVICE observed: {:?}", client.in_statuses);
    assert_eq!(client.in_ok_packets, 296, "streaming resumed cleanly after overrun & missed service without halting");
    assert_eq!(rig.hc.borrow().devs[dev_idx].isoch_out_rx.len(), 296, "Isoch OUT resumed cleanly after underrun");
    rig.no_faults();

    // Hot-unplug mid-stream!
    rig.unplug(1);
    rig.run_with(&mut ctl, &mut client);
    assert!(client.detached_before_disable, "on_device_detached fired BEFORE Disable Slot");
    assert_eq!(rig.slots_in_use(), 0, "slot disabled on unplug");
    assert_eq!(rig.live(), idle, "zero leaked DMA buffers after mid-stream hot-unplug");
    rig.no_faults();

    let quiet = ctl.halt_with(&rig.clock, &mut client);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!(rig.live(), 0);
}

#[test]
fn xhci_start_without_memory_is_an_error_and_keeps_nothing() {
    // Three chunks of scratchpads, their array, and the six buffers every controller has.
    const PADS: u32 = 130;
    const BUFFERS: usize = 3 + 1 + 6;
    let mut rig = Rig::new(2, 1, true, PADS);
    let tables = [
        Layout::array::<Option<Device<MockBuf>>>(MAX_SLOTS),
        Layout::array::<Option<IntIn<MockBuf>>>(MAX_INT_ENDPOINTS),
        Layout::array::<Option<Pipe<MockBuf>>>(MAX_CLIENT_PIPES),
        Layout::array::<MockBuf>(3),
    ];
    for table in tables.map(Result::unwrap) {
        heap::REFUSED.set(Some(table));
        let started = Controller::start(rig.mmio(), &mut rig.dma, &rig.clock);
        heap::REFUSED.set(None);
        assert_eq!(started.err(), Some(HalError::OutOfMemory), "without room for {table:?}");
        assert!(rig.mem.borrow().bytes.is_empty(), "a DMA buffer was taken before {table:?}");
    }
    for budget in 0..BUFFERS {
        rig.mem.borrow_mut().budget = Some(budget);
        let started = Controller::start(rig.mmio(), &mut rig.dma, &rig.clock);
        assert_eq!((started.err(), rig.live()), (Some(HalError::OutOfMemory), 0), "with {budget} DMA buffers");
    }
    rig.mem.borrow_mut().budget = Some(BUFFERS);
    let mut ctl = rig.start();
    assert_eq!(rig.live(), BUFFERS);
    let quiet = ctl.halt(&rig.clock);
    ctl.free(&mut rig.dma, quiet);
    assert_eq!((quiet, rig.live()), (true, 0));
    rig.no_faults();
}

#[test]
fn xhci_controller_is_small_enough_to_move_on_a_kernel_stack() {
    // Mirror exact sizes of kernel's `Bar` (16B) and `KDmaBuf` (24B) from `kernel/src/dev/{xhci,mmio}.rs`.
    #[allow(dead_code)]
    struct KernelBar {
        base: u64,
        size: u32,
    }
    impl Mmio for KernelBar {
        fn r8(&self, _: u32) -> u8 { 0 }
        fn r16(&self, _: u32) -> u16 { 0 }
        fn r32(&self, _: u32) -> u32 { 0 }
        fn w8(&self, _: u32, _: u8) {}
        fn w16(&self, _: u32, _: u16) {}
        fn w32(&self, _: u32, _: u32) {}
    }

    #[allow(dead_code)]
    struct KernelDmaBuf {
        va: u64,
        bus: u64,
        len: usize,
    }
    impl DmaMem for KernelDmaBuf {
        fn bus(&self) -> u64 { self.bus }
        fn len(&self) -> usize { self.len }
        fn read(&self, _: usize, _: &mut [u8]) {}
        fn write(&self, _: usize, _: &[u8]) {}
        fn r32(&self, _: usize) -> u32 { 0 }
        fn w32(&self, _: usize, _: u32) {}
        fn r64(&self, _: usize) -> u64 { 0 }
        fn w64(&self, _: usize, _: u64) {}
    }
    struct KernelDma;
    impl DmaAlloc for KernelDma {
        type Buf = KernelDmaBuf;
        fn alloc(&mut self, _: usize, _: bool) -> Result<KernelDmaBuf, HalError> { Err(HalError::OutOfMemory) }
        fn free(&mut self, _: KernelDmaBuf) {}
    }

    // Drivers move a controller by value on 64 KiB kernel stacks, where a compiler may keep a copy
    // in each frame it passes.
    let sizes = [core::mem::size_of::<Controller<KernelBar, KernelDma>>(), core::mem::size_of::<Ctl>()];
    assert!(sizes.iter().all(|&size| size <= 2 << 10), "Controller sizes {sizes:?} exceed 2 KiB");
}
