//! xHCI controller logic over `drv::{Mmio, DmaAlloc, Clock}`: USB keyboards and mice, on root
//! ports and behind USB 2 and USB 3 hubs, as input events (lane 5B).
//!
//! One `Controller` drives one host controller from one thread. `start` takes the controller
//! from the firmware, resets it and sets up its rings; `pump` is then called after every
//! interrupt (and on a timer): it drains the event ring, hands boot-protocol reports to the
//! input sink, and does at most one slow piece of work per call (a port's reset and its
//! device's enumeration, a hub port's, an endpoint's recovery), returning `true` while more
//! is waiting. Slow work waits through `Clock::wait` for its command or transfer; while it
//! waits, reports of the other devices keep flowing.
//!
//! Memory: all of it comes from `DmaAlloc` in whole pages. The controller holds the device
//! context array, the scratchpad, the command and event rings, one input context and one
//! control-transfer buffer; a device adds its context and its endpoint 0 ring, and each
//! interrupt endpoint (a hub's status endpoint, a keyboard, a mouse) a ring and a buffer.
//! A slot's memory goes back only after the controller confirmed `Disable Slot` (or was
//! halted and reset), so the controller never writes into a page that was given back.
//!
//! Back-pressure: `set_input_room` says how many events the sink can take. A report that does
//! not fit stays in its buffer with its transfer not queued again, so the device holds its
//! next report back; nothing is dropped, and `input_starved` says a later `pump` has events.
//!
//! Tables are fixed (`MAX_SLOTS` devices, `MAX_INT_ENDPOINTS` interrupt endpoints): the
//! controller is told to enable no more slots than that, and a device past either table is
//! addressed-or-not but never half set up; a `Note` says so.
//!
//! Cost: `pump` on an idle controller is one register read and one read of the event ring's
//! next entry. A report is one event ring entry, at most 8 bytes copied, at most 21 events
//! and one doorbell write. Nothing here runs per frame.
#![deny(unsafe_code)]

use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::hal::HalError;
use crate::usb::{
    ep0_max_packet, for_each_change_feature, mouse_release_all, mouse_report, parse_device, parse_hub, parse_port_status, summarize_config, ConfigSummary, EndpointDesc, HubDesc, KbdState, PortStatus, SetupPacket,
    UsbSpeed, DESC_CONFIG, DESC_DEVICE, HID_PROTOCOL_KEYBOARD, LINK_COMPLIANCE, LINK_INACTIVE, MAX_BOOT_HID, MAX_REPORT_EVENTS, PORT_CHANGE_CONNECTION, PORT_CHANGE_RESET, PORT_FEAT_BH_RESET, PORT_FEAT_POWER,
    PORT_FEAT_RESET,
};
use crate::virtio::{VirtioInputEvent, EV_KEY, EV_SYN};

// --- registers -----------------------------------------------------------------------------------

const CAP_CAPLENGTH: u32 = 0x00;
const CAP_HCSPARAMS1: u32 = 0x04;
const CAP_HCSPARAMS2: u32 = 0x08;
const CAP_HCCPARAMS1: u32 = 0x10;
const CAP_DBOFF: u32 = 0x14;
const CAP_RTSOFF: u32 = 0x18;

const OP_USBCMD: u32 = 0x00;
const OP_USBSTS: u32 = 0x04;
const OP_PAGESIZE: u32 = 0x08;
const OP_CRCR: u32 = 0x18;
const OP_DCBAAP: u32 = 0x30;
const OP_CONFIG: u32 = 0x38;
const OP_PORTSC: u32 = 0x400;

pub const CMD_RUN: u32 = 1 << 0;
pub const CMD_HCRST: u32 = 1 << 1;
pub const CMD_INTE: u32 = 1 << 2;
pub const STS_HCH: u32 = 1 << 0;
pub const STS_HSE: u32 = 1 << 2;
pub const STS_EINT: u32 = 1 << 3;
pub const STS_PCD: u32 = 1 << 4;
pub const STS_CNR: u32 = 1 << 11;
pub const STS_HCE: u32 = 1 << 12;

pub const PORT_CCS: u32 = 1 << 0;
pub const PORT_PED: u32 = 1 << 1;
pub const PORT_PR: u32 = 1 << 4;
pub const PORT_PP: u32 = 1 << 9;
pub const PORT_CSC: u32 = 1 << 17;
pub const PORT_PEC: u32 = 1 << 18;
pub const PORT_WRC: u32 = 1 << 19;
pub const PORT_PRC: u32 = 1 << 21;
/// The seven change bits (17..=23). Each is cleared by writing 1 to it.
pub const PORT_CHANGES: u32 = 0x7F << 17;
pub const PORT_WPR: u32 = 1 << 31;
const PORT_LINK_SHIFT: u32 = 5;
const PORT_SPEED_SHIFT: u32 = 10;
/// What a write must hand back as read: port power, the indicator, the wake enables.
const PORT_KEEP: u32 = PORT_PP | 3 << 14 | 7 << 25;

/// Interrupter 0 in the runtime registers.
const RT_IR0: u32 = 0x20;
const IR_IMAN: u32 = 0x00;
const IR_IMOD: u32 = 0x04;
const IR_ERSTSZ: u32 = 0x08;
const IR_ERSTBA: u32 = 0x10;
const IR_ERDP: u32 = 0x18;
const IMAN_IP: u32 = 1 << 0;
const IMAN_IE: u32 = 1 << 1;
const ERDP_EHB: u64 = 1 << 3;
/// Interrupts at most every millisecond, in the register's 250 ns units.
const IMOD_1MS: u32 = 4000;

const EXT_CAP_LEGACY: u32 = 1;
const EXT_CAP_PROTOCOL: u32 = 2;
const LEGACY_BIOS_OWNED: u32 = 1 << 16;
const LEGACY_OS_OWNED: u32 = 1 << 24;
/// The legacy control register's SMI enables (USB, host system error, OS ownership, PCI
/// command, BAR) and its three write-1-to-clear event bits.
const LEGACY_SMI_ENABLES: u32 = 1 << 0 | 1 << 4 | 1 << 13 | 1 << 14 | 1 << 15;
const LEGACY_SMI_EVENTS: u32 = 7 << 29;

/// The gate machine's mock controller (`makepad-kvm --mock-xhci`): how the kernel's self-test
/// knows it and asks it for scripted input. Its registers lie in BAR 0, past everything a
/// controller has.
pub mod mock_gate {
    pub const PCI_VENDOR: u16 = 0x1B36;
    pub const PCI_DEVICE: u16 = 0x4D58;
    /// Reads as `MAGIC`; the number of a phase written here plays that phase.
    pub const REG_SCRIPT: u32 = 0xF000;
    /// Steps and reports of the script still to come or not yet taken by the driver: 0 when
    /// the phase is through.
    pub const REG_SCRIPT_LEFT: u32 = 0xF004;
    /// Device slots the controller has enabled.
    pub const REG_SLOTS_IN_USE: u32 = 0xF008;
    pub const MAGIC: u32 = 0x4353_584D;
    /// Keys, six keys at once with a roll-over report, a pointer motion of (10, 5) and the
    /// left button; then Shift+G held while the hub is unplugged.
    pub const PHASE_INPUT_THEN_UNPLUG: u32 = 1;
    /// The hub is plugged in again; key H down and up.
    pub const PHASE_REPLUG: u32 = 2;
    /// Ctrl+C held while the controller reports a host system error and stops.
    pub const PHASE_HOST_ERROR: u32 = 3;
    /// What hangs on the controller with the hub plugged in: devices, keyboards, mice,
    /// devices behind hubs.
    pub const SHAPE: [u8; 4] = [4, 1, 1, 2];
}

// --- transfer request blocks ---------------------------------------------------------------------

/// A ring's length: 255 entries and the Link back to the first.
pub const RING_TRBS: usize = 256;
const TRB_BYTES: usize = 16;
const PAGE: usize = 4096;

const TRB_CYCLE: u32 = 1 << 0;
/// On a Link: the ring's cycle bit flips here.
const TRB_TOGGLE: u32 = 1 << 1;
const TRB_ISP: u32 = 1 << 2;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_DIR_IN: u32 = 1 << 16;

const CC_SUCCESS: u8 = 1;
const CC_STALL: u8 = 6;
const CC_SLOT_NOT_ENABLED: u8 = 11;
const CC_SHORT_PACKET: u8 = 13;

const EP_CONTROL: u32 = 4;
const EP_INTERRUPT_IN: u32 = 7;

pub mod trb {
    pub const NORMAL: u32 = 1;
    pub const SETUP: u32 = 2;
    pub const DATA: u32 = 3;
    pub const STATUS: u32 = 4;
    pub const LINK: u32 = 6;
    pub const ENABLE_SLOT: u32 = 9;
    pub const DISABLE_SLOT: u32 = 10;
    pub const ADDRESS_DEVICE: u32 = 11;
    pub const CONFIGURE_ENDPOINT: u32 = 12;
    pub const EVALUATE_CONTEXT: u32 = 13;
    pub const RESET_ENDPOINT: u32 = 14;
    pub const STOP_ENDPOINT: u32 = 15;
    pub const SET_TR_DEQUEUE: u32 = 16;
    pub const EV_TRANSFER: u32 = 32;
    pub const EV_COMMAND: u32 = 33;
    pub const EV_PORT: u32 = 34;
}

/// One entry of a command, transfer or event ring.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trb {
    pub param: u64,
    pub status: u32,
    pub control: u32,
}

impl Trb {
    pub const fn kind(&self) -> u32 {
        self.control >> 10 & 0x3F
    }
    pub const fn cycle(&self) -> bool {
        self.control & TRB_CYCLE != 0
    }
    /// An event's completion code.
    pub const fn completion(&self) -> u8 {
        (self.status >> 24) as u8
    }
    pub const fn slot(&self) -> u8 {
        (self.control >> 24) as u8
    }
    /// A transfer event's endpoint, as its device context index.
    pub const fn endpoint(&self) -> u8 {
        (self.control >> 16 & 0x1F) as u8
    }

    fn read(buf: &impl DmaMem, index: usize) -> Self {
        let at = index * TRB_BYTES;
        Self { param: buf.r64(at), status: buf.r32(at + 8), control: buf.r32(at + 12) }
    }

    /// The control word goes last: it carries the cycle bit that hands the entry over.
    fn write(&self, buf: &impl DmaMem, index: usize) {
        let at = index * TRB_BYTES;
        buf.w64(at, self.param);
        buf.w32(at + 8, self.status);
        buf.w32(at + 12, self.control);
    }
}

/// A command or transfer ring: the driver produces, the controller consumes.
///
/// 256 TRBs, the last is a Link with toggle-cycle. An entry belongs to the controller once its
/// cycle bit equals the ring's; the driver never has more than a few entries out, so the ring
/// cannot fill.
pub struct Ring<B: DmaMem> {
    buf: B,
    enqueue: u16,
    cycle: bool,
}

impl<B: DmaMem> Ring<B> {
    /// `buf` is zeroed and at least `RING_TRBS` entries long.
    pub fn new(buf: B) -> Self {
        Trb { param: buf.bus(), status: 0, control: trb::LINK << 10 | TRB_TOGGLE }.write(&buf, RING_TRBS - 1);
        Self { buf, enqueue: 0, cycle: true }
    }

    /// Where the next entry goes, with the cycle bit it will carry: the value of the command
    /// ring register, an endpoint context's dequeue pointer and `Set TR Dequeue Pointer`.
    pub fn dequeue_ptr(&self) -> u64 {
        self.buf.bus() + (usize::from(self.enqueue) * TRB_BYTES) as u64 | u64::from(self.cycle)
    }

    /// Queues `trb` (its cycle bit is the ring's, whatever it came with) and returns its bus
    /// address, which the event for it names. The controller acts on it at the next doorbell.
    pub fn push(&mut self, trb: Trb) -> u64 {
        let at = usize::from(self.enqueue);
        Trb { control: trb.control & !TRB_CYCLE | u32::from(self.cycle), ..trb }.write(&self.buf, at);
        self.enqueue += 1;
        if usize::from(self.enqueue) == RING_TRBS - 1 {
            // The Link is handed over in this lap's cycle; the next lap runs in the other.
            self.buf.w32((RING_TRBS - 1) * TRB_BYTES + 12, trb::LINK << 10 | TRB_TOGGLE | u32::from(self.cycle));
            self.enqueue = 0;
            self.cycle = !self.cycle;
        }
        self.buf.bus() + (at * TRB_BYTES) as u64
    }

    pub fn into_buf(self) -> B {
        self.buf
    }
}

/// The event ring: the controller produces, the driver consumes. One segment of 256 TRBs,
/// named by a one-entry segment table.
pub struct EventRing<B: DmaMem> {
    seg: B,
    erst: B,
    dequeue: u16,
    cycle: bool,
}

impl<B: DmaMem> EventRing<B> {
    /// Both buffers are zeroed; `seg` is at least `RING_TRBS` entries long.
    pub fn new(seg: B, erst: B) -> Self {
        erst.w64(0, seg.bus());
        erst.w32(8, RING_TRBS as u32);
        erst.w32(12, 0);
        Self { seg, erst, dequeue: 0, cycle: true }
    }

    /// The next event, if the controller has written one.
    pub fn pop(&mut self) -> Option<Trb> {
        let event = Trb::read(&self.seg, usize::from(self.dequeue));
        if event.cycle() != self.cycle {
            return None;
        }
        self.dequeue += 1;
        if usize::from(self.dequeue) == RING_TRBS {
            self.dequeue = 0;
            self.cycle = !self.cycle;
        }
        Some(event)
    }

    /// The dequeue pointer register's value (the caller adds the busy bit to clear it).
    pub fn erdp(&self) -> u64 {
        self.seg.bus() + (usize::from(self.dequeue) * TRB_BYTES) as u64
    }

    pub fn erst_bus(&self) -> u64 {
        self.erst.bus()
    }

    fn into_bufs(self) -> (B, B) {
        (self.seg, self.erst)
    }
}

// --- routes and contexts -------------------------------------------------------------------------

/// Where a device hangs: its root port and the hub ports down to it.
///
/// `string` is the slot context's route string: 4 bits per hub, the hub on the root port in
/// bits 3:0. `depth` counts the hubs above the device (0 on a root port); it is also the
/// depth a USB 3 hub at this route is told with `SET_HUB_DEPTH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub root_port: u8,
    pub string: u32,
    pub depth: u8,
}

impl Route {
    pub const MAX_DEPTH: u8 = 5;

    pub const fn root(root_port: u8) -> Self {
        Self { root_port, string: 0, depth: 0 }
    }

    /// The device on `hub_port` of the hub at this route: `string |= min(port, 15) << 4*depth`.
    /// `None` past 5 tiers, which the route string cannot name (and USB does not allow).
    pub fn child(&self, hub_port: u8) -> Option<Route> {
        if self.depth >= Self::MAX_DEPTH || hub_port == 0 {
            return None;
        }
        let nibble = u32::from(hub_port.min(15));
        Some(Route { root_port: self.root_port, string: self.string | nibble << (4 * self.depth), depth: self.depth + 1 })
    }

    /// `other` is this device or hangs below it.
    pub fn covers(&self, other: &Route) -> bool {
        let mask = (1u32 << (4 * self.depth)) - 1;
        self.root_port == other.root_port && other.depth >= self.depth && other.string & mask == self.string
    }
}

/// PORTSC value safe to write back: keeps PP, never echoes PED or a change bit unless asked.
///
/// A port register mixes bits that are kept as written with bits that act when written as 1
/// (PED disables the port, a change bit clears itself, PR and WPR reset). So a write hands
/// back only the kept bits of what was read, plus what the caller asks to set and to clear.
pub const fn portsc_write(read: u32, set: u32, clear_changes: u32) -> u32 {
    read & PORT_KEEP | set | clear_changes & PORT_CHANGES
}

/// The four words of a slot context. `hub` makes the device a hub (its port count, and for a
/// high-speed hub its think time); `tt` names the high-speed hub's slot and port a low- or
/// full-speed device is reached through.
pub fn slot_context(route: &Route, speed: UsbSpeed, entries: u8, hub: Option<&HubDesc>, tt: Option<(u8, u8)>) -> [u32; 4] {
    let mut c = [route.string & 0xF_FFFF | (speed as u32) << 20 | u32::from(entries & 0x1F) << 27, u32::from(route.root_port) << 16, 0, 0];
    if let Some(hub) = hub {
        c[0] |= 1 << 26;
        c[1] |= u32::from(hub.ports) << 24;
        if speed == UsbSpeed::High {
            c[2] |= u32::from(hub.tt_think_time & 3) << 16;
        }
    }
    if let Some((slot, port)) = tt {
        c[2] |= u32::from(slot) | u32::from(port) << 8;
    }
    c
}

/// Endpoint 0's context. `max_packet` 0 is the speed's default; `ring` is `Ring::dequeue_ptr`.
pub fn ep0_context(speed: UsbSpeed, max_packet: u16, ring: u64) -> [u32; 5] {
    let max_packet = if max_packet == 0 { speed.default_max_packet0() } else { max_packet };
    [0, 3 << 1 | EP_CONTROL << 3 | u32::from(max_packet) << 16, ring as u32, (ring >> 32) as u32, 8]
}

/// An interrupt IN endpoint's context. The interval field is a power of two of 125 us: at
/// high speed and above `bInterval - 1`; at full and low speed `bInterval` is milliseconds,
/// so `log2(8 * ms)` rounded down, within 3..=10.
pub fn interrupt_in_context(speed: UsbSpeed, ep: &EndpointDesc, ring: u64) -> [u32; 5] {
    let packet = u32::from(ep.max_packet & 0x7FF);
    let interval = match speed {
        UsbSpeed::Full | UsbSpeed::Low => (u32::from(ep.interval.max(1)) * 8).ilog2().clamp(3, 10),
        _ => u32::from(ep.interval.clamp(1, 16)) - 1,
    };
    [interval << 16, 3 << 1 | EP_INTERRUPT_IN << 3 | packet << 16, ring as u32, (ring >> 32) as u32, packet | packet << 16]
}

// --- extended capabilities -----------------------------------------------------------------------

/// Calls `each(offset, first word)` for every extended capability from `xecp_off` (bytes from
/// the register block's start) until it returns false. A broken list ends after 256 entries.
fn ext_caps(mmio: &impl Mmio, xecp_off: u32, mut each: impl FnMut(u32, u32) -> bool) {
    let mut off = xecp_off;
    for _ in 0..256 {
        if off == 0 {
            return;
        }
        let head = mmio.r32(off);
        if head == u32::MAX || !each(off, head) {
            return;
        }
        let next = head >> 8 & 0xFF;
        if next == 0 {
            return;
        }
        off += next << 2;
    }
}

/// Takes the controller from the firmware (extended capability 1): set OS-owned (bit 24),
/// wait up to 1 s for BIOS-owned (bit 16) to clear, then switch every SMI enable off so the
/// firmware's handler never runs on this controller's events again.
///
/// A firmware that does not let go in time has the bit cleared for it; the result is then
/// `false` (the caller carries on: the reset that follows takes the controller anyway).
/// `true` when the handoff was clean or there is no such capability.
pub fn legacy_handoff(mmio: &impl Mmio, xecp_off: u32, clock: &impl Clock) -> bool {
    let mut at = None;
    ext_caps(mmio, xecp_off, |off, head| {
        if head & 0xFF == EXT_CAP_LEGACY {
            at = Some(off);
        }
        at.is_none()
    });
    let Some(off) = at else { return true };
    let mut clean = true;
    let mut v = mmio.r32(off);
    if v & LEGACY_OS_OWNED == 0 {
        mmio.w32(off, v | LEGACY_OS_OWNED);
    }
    let deadline = clock.now_ns().saturating_add(HANDOFF_NS);
    loop {
        v = mmio.r32(off);
        if v & LEGACY_BIOS_OWNED == 0 {
            break;
        }
        if clock.now_ns() >= deadline {
            mmio.w32(off, (v | LEGACY_OS_OWNED) & !LEGACY_BIOS_OWNED);
            clean = false;
            break;
        }
        clock.wait(POLL_NS);
    }
    let control = mmio.r32(off + 4);
    mmio.w32(off + 4, control & !LEGACY_SMI_ENABLES | LEGACY_SMI_EVENTS);
    clean
}

/// The root ports of each supported protocol (extended capability 2): `each(major, first,
/// count)`, ports numbered from 1. Major 3 ports are the SuperSpeed halves of the connectors.
pub fn protocol_ports(mmio: &impl Mmio, xecp_off: u32, mut each: impl FnMut(u8, u8, u8)) {
    ext_caps(mmio, xecp_off, |off, head| {
        if head & 0xFF == EXT_CAP_PROTOCOL {
            let ports = mmio.r32(off + 8);
            each((head >> 24) as u8, ports as u8, (ports >> 8) as u8);
        }
        true
    });
}

// --- the controller ------------------------------------------------------------------------------

/// Devices one controller drives at once: the slots it is told to enable.
pub const MAX_SLOTS: usize = 32;
/// Interrupt endpoints one controller listens on: one per hub, keyboard and mouse interface.
pub const MAX_INT_ENDPOINTS: usize = 32;
const SCRATCH_CHUNK_PAGES: usize = 64;
/// 16 chunks of 64 pages cover the 1023 scratchpad pages a controller can ask for.
const SCRATCH_CHUNKS: usize = 16;
const NOTES: usize = 32;
/// Key and button codes owed a release: bits 0..288 cover every key and the mouse buttons.
const DEBT_WORDS: usize = 9;
/// What is read of a configuration descriptor. A keyboard's or a hub's is far shorter.
const CONFIG_BYTES: usize = 2048;
/// What is read of a report: the boot protocol's 8 bytes.
const REPORT_BYTES: usize = 8;
const ENUM_ATTEMPTS: u32 = 2;
/// Endpoint failures in a row that are retried at once; later ones wait `RETRY_NS` each.
const QUICK_RETRIES: u8 = 3;

const MS: u64 = 1_000_000;
const POLL_NS: u64 = MS;
const HANDOFF_NS: u64 = 1000 * MS;
const READY_NS: u64 = 1000 * MS;
const HALT_NS: u64 = 1000 * MS;
const RESET_NS: u64 = 5000 * MS;
const COMMAND_NS: u64 = 5000 * MS;
const CONTROL_NS: u64 = 2000 * MS;
const PORT_RESET_NS: u64 = 1000 * MS;
/// A connection is stable this long before its port is reset.
const DEBOUNCE_NS: u64 = 100 * MS;
const RESET_RECOVERY_NS: u64 = 10 * MS;
const ADDRESS_RECOVERY_NS: u64 = 10 * MS;
const HUB_POLL_NS: u64 = 10 * MS;
const RETRY_NS: u64 = 250 * MS;

/// Why a step did not work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The controller stopped (an error of its own, removed, or it answered no command).
    Stopped,
    Timeout,
    Stall,
    /// Any other completion code.
    Code(u8),
    /// No memory, or a table is full.
    Memory,
    /// The device sent something that is no descriptor.
    Descriptor,
    /// The port did not enable, or names no speed.
    Port,
    /// More than five hubs deep.
    Depth,
}

/// The step of a device's bring-up a `Note::Failed` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Reset,
    EnableSlot,
    Memory,
    Address,
    DeviceDescriptor,
    Evaluate,
    ConfigDescriptor,
    SetConfiguration,
    HubDescriptor,
    HubDepth,
    Endpoints,
}

/// What happened, for the log of whoever runs the controller (`Controller::take_note`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    Addressed { slot: u8, route: Route, speed: UsbSpeed, vendor: u16, product: u16 },
    Hub { slot: u8, ports: u8, usb3: bool },
    Keyboard { slot: u8, interface: u8 },
    Mouse { slot: u8, interface: u8 },
    Gone { slot: u8 },
    /// The device at `route` was not brought up; it is tried again when it is plugged again.
    Failed { route: Route, step: Step, fault: Fault },
    /// An endpoint failed and was reset (the first failure of a run of them).
    EndpointReset { slot: u8, dci: u8, code: u8 },
    /// The controller stopped; `status` is its status register.
    Stopped { status: u32 },
}

/// What is attached right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub devices: u8,
    pub hubs: u8,
    /// Keyboard and mouse interfaces being listened to.
    pub keyboards: u8,
    pub mice: u8,
    /// Devices behind at least one hub.
    pub hub_children: u8,
}

enum Role {
    Hub,
    Keyboard(KbdState),
    Mouse(u8),
}

/// One interrupt IN endpoint with its one transfer: armed, or completed with `event`.
struct IntIn<B: DmaMem> {
    slot: u8,
    dci: u8,
    /// The endpoint's address on the device, for `CLEAR_FEATURE(ENDPOINT_HALT)`.
    address: u8,
    len: u16,
    ring: Ring<B>,
    buf: B,
    role: Role,
    /// Its transfer completed: the code and the bytes that did not arrive. A report waits
    /// here, in `buf`, while the input sink has no room.
    event: Option<(u8, u32)>,
    /// The place of `event` among all transfer completions, so reports of two devices are
    /// handed out in the order they arrived.
    order: u64,
    /// It failed with this code and is to be reset once `retry_at` has passed.
    needs_reset: Option<u8>,
    retry_at: u64,
    /// Failures since the last transfer that worked.
    fails: u8,
}

struct HubState {
    desc: HubDesc,
    usb3: bool,
    /// Ports to look at (bit n = port n).
    pending: u16,
    /// Its status endpoint is to be armed again once `pending` is worked off.
    rearm: bool,
    /// Ports whose device could not be brought up: left alone until their connection changes.
    failed: u16,
}

struct Device<B: DmaMem> {
    route: Route,
    speed: UsbSpeed,
    tt: Option<(u8, u8)>,
    /// The device context the controller writes.
    ctx: B,
    ep0: Ring<B>,
    hub: Option<HubState>,
}

#[derive(Clone, Copy)]
enum Await {
    Nothing,
    /// The command at this address.
    Command(u64),
    /// The control transfer on this slot, by its data and status stage addresses.
    Control { slot: u8, data: u64, status: u64 },
}

#[derive(Clone, Copy)]
struct Done {
    code: u8,
    slot: u8,
    residual: u32,
}

/// What `pump` was given, handed down to everything that waits.
struct Env<'a, A: DmaAlloc, C: Clock, F: FnMut(VirtioInputEvent)> {
    dma: &'a mut A,
    clock: &'a C,
    input: &'a mut F,
}

struct Scratch<B> {
    array: Option<B>,
    chunks: [Option<B>; SCRATCH_CHUNKS],
}

pub struct Controller<M: Mmio, A: DmaAlloc> {
    mmio: M,
    /// Offsets of the operational, runtime and doorbell registers.
    op: u32,
    rt: u32,
    db: u32,
    /// Bytes per context: 32, or 64 with HCCPARAMS1.CSZ.
    ctx_size: usize,
    below_4g: bool,
    ports: u8,
    slots: u8,
    usb3_ports: [u32; 8],
    /// Root ports to look at (bit n = port n).
    root_pending: [u32; 8],
    /// Root ports whose device could not be brought up: left alone until their connection
    /// changes.
    root_failed: [u32; 8],
    dcbaa: A::Buf,
    scratch: Scratch<A::Buf>,
    cmd: Ring<A::Buf>,
    events: EventRing<A::Buf>,
    /// The input context of the one command in flight.
    input_ctx: A::Buf,
    /// The data stage of the one control transfer in flight.
    xfer: A::Buf,
    /// By slot id - 1.
    devices: [Option<Device<A::Buf>>; MAX_SLOTS],
    ints: [Option<IntIn<A::Buf>>; MAX_INT_ENDPOINTS],
    awaiting: Await,
    done: Option<Done>,
    /// Bytes the awaited control transfer's data stage fell short by.
    residual: u32,
    notes: [Option<Note>; NOTES],
    note_head: u8,
    note_len: u8,
    notes_lost: u32,
    room: usize,
    starved: bool,
    /// Transfer completions counted, for `IntIn::order`.
    completions: u64,
    /// This `pump` took an event or handed one out.
    worked: bool,
    /// Keys and buttons of detached devices still to be released (bit n = code n).
    debt: [u32; DEBT_WORDS],
    running: bool,
    /// The last `halt` was confirmed by the controller: halted and reset, it holds no address
    /// of ours. False while it runs, and after a halt it did not confirm.
    quiet: bool,
}

fn bit(map: &[u32; 8], n: u8) -> bool {
    map[usize::from(n) / 32] >> (n % 32) & 1 != 0
}

fn clear_bit(map: &mut [u32; 8], n: u8) {
    map[usize::from(n) / 32] &= !(1 << (n % 32));
}

fn set_bit(map: &mut [u32; 8], n: u8) {
    map[usize::from(n) / 32] |= 1 << (n % 32);
}

fn take_lowest(map: &mut [u32; 8]) -> Option<u8> {
    let word = map.iter().position(|&w| w != 0)?;
    let n = map[word].trailing_zeros();
    map[word] &= !(1 << n);
    Some((word as u32 * 32 + n) as u8)
}

/// A page-aligned buffer of at least `bytes`, as every structure here needs it.
fn grab<A: DmaAlloc>(dma: &mut A, bytes: usize, below_4g: bool) -> Result<A::Buf, HalError> {
    let buf = dma.alloc(bytes, below_4g)?;
    let end = buf.bus().saturating_add(buf.len() as u64);
    if buf.len() < bytes || buf.bus() % PAGE as u64 != 0 {
        dma.free(buf);
        return Err(HalError::UnalignedAddress);
    }
    if below_4g && end > 1 << 32 {
        dma.free(buf);
        return Err(HalError::OutOfMemory);
    }
    Ok(buf)
}

impl<B: DmaMem> Scratch<B> {
    /// `pads` pages for the controller's own use, and the array that lists them.
    fn alloc<A: DmaAlloc<Buf = B>>(dma: &mut A, below_4g: bool, pads: usize) -> Result<Self, HalError> {
        let mut scratch = Self { array: None, chunks: core::array::from_fn(|_| None) };
        if pads == 0 {
            return Ok(scratch);
        }
        let array = grab(dma, pads * 8, below_4g)?;
        let mut listed = 0;
        for chunk in scratch.chunks.iter_mut() {
            if listed == pads {
                break;
            }
            let pages = (pads - listed).min(SCRATCH_CHUNK_PAGES);
            match grab(dma, pages * PAGE, below_4g) {
                Ok(buf) => {
                    for page in 0..pages {
                        array.w64((listed + page) * 8, buf.bus() + (page * PAGE) as u64);
                    }
                    *chunk = Some(buf);
                    listed += pages;
                }
                Err(e) => {
                    dma.free(array);
                    scratch.free(dma);
                    return Err(e);
                }
            }
        }
        if listed != pads {
            dma.free(array);
            scratch.free(dma);
            return Err(HalError::Unsupported);
        }
        scratch.array = Some(array);
        Ok(scratch)
    }

    fn free<A: DmaAlloc<Buf = B>>(self, dma: &mut A) {
        for buf in self.chunks.into_iter().flatten().chain(self.array) {
            dma.free(buf);
        }
    }
}

/// Reads `off` until `value & mask == want`, at most `timeout_ns`. False on a timeout and on
/// a register that reads all ones (the device is gone).
fn wait_reg(mmio: &impl Mmio, clock: &impl Clock, off: u32, mask: u32, want: u32, timeout_ns: u64) -> bool {
    let deadline = clock.now_ns().saturating_add(timeout_ns);
    loop {
        let v = mmio.r32(off);
        if v == u32::MAX {
            return false;
        }
        if v & mask == want {
            return true;
        }
        if clock.now_ns() >= deadline {
            return false;
        }
        clock.wait(POLL_NS);
    }
}

/// Stops a controller by its registers alone: run/stop off, wait for halted, then a reset,
/// after which it holds no address of ours and raises no interrupt. True when both happened.
///
/// For whoever must stop a controller without its `Controller` (a kexec, with the thread
/// that owns it parked): nothing here sleeps unless `clock.wait` does.
pub fn halt_controller(mmio: &impl Mmio, clock: &impl Clock) -> bool {
    let cap = mmio.r32(CAP_CAPLENGTH);
    if cap == u32::MAX {
        return false;
    }
    let op = cap & 0xFF;
    let command = mmio.r32(op + OP_USBCMD);
    mmio.w32(op + OP_USBCMD, command & !(CMD_RUN | CMD_INTE));
    let halted = wait_reg(mmio, clock, op + OP_USBSTS, STS_HCH, STS_HCH, HALT_NS);
    mmio.w32(op + OP_USBCMD, CMD_HCRST);
    let reset = wait_reg(mmio, clock, op + OP_USBCMD, CMD_HCRST, 0, RESET_NS);
    halted && reset
}

fn arm<M: Mmio, B: DmaMem>(mmio: &M, db: u32, int: &mut IntIn<B>) {
    int.ring.push(Trb { param: int.buf.bus(), status: u32::from(int.len), control: trb::NORMAL << 10 | TRB_IOC | TRB_ISP });
    mmio.w32(db + 4 * u32::from(int.slot), u32::from(int.dci));
}

fn put_words(buf: &impl DmaMem, off: usize, words: &[u32]) {
    for (i, &w) in words.iter().enumerate() {
        buf.w32(off + i * 4, w);
    }
}

impl<M: Mmio, A: DmaAlloc> Controller<M, A> {
    /// Takes the controller from the firmware, resets it and starts it with every port
    /// powered. Ports that already have a device are looked at by the first `pump`.
    ///
    /// Bounded: each wait has its own limit (1 s for the firmware, 1 s to halt, 5 s to
    /// reset); a controller normally takes a few milliseconds. On an error nothing stays
    /// allocated and the controller is left halted.
    pub fn start(mmio: M, dma: &mut A, clock: &impl Clock) -> Result<Self, HalError> {
        let cap = mmio.r32(CAP_CAPLENGTH);
        if cap == u32::MAX {
            return Err(HalError::NotFound);
        }
        let op = cap & 0xFF;
        if op < 0x20 {
            return Err(HalError::Unsupported);
        }
        let hcs1 = mmio.r32(CAP_HCSPARAMS1);
        let hcs2 = mmio.r32(CAP_HCSPARAMS2);
        let hcc1 = mmio.r32(CAP_HCCPARAMS1);
        let db = mmio.r32(CAP_DBOFF) & !3;
        let rt = mmio.r32(CAP_RTSOFF) & !0x1F;
        let xecp = (hcc1 >> 16) << 2;

        // 1. the firmware lets go; 2. not ready -> ready, stopped, reset.
        legacy_handoff(&mmio, xecp, clock);
        if !wait_reg(&mmio, clock, op + OP_USBSTS, STS_CNR, 0, READY_NS) {
            return Err(HalError::Io);
        }
        let command = mmio.r32(op + OP_USBCMD);
        mmio.w32(op + OP_USBCMD, command & !(CMD_RUN | CMD_INTE));
        if !wait_reg(&mmio, clock, op + OP_USBSTS, STS_HCH, STS_HCH, HALT_NS) {
            return Err(HalError::Io);
        }
        mmio.w32(op + OP_USBCMD, CMD_HCRST);
        if !wait_reg(&mmio, clock, op + OP_USBCMD, CMD_HCRST, 0, RESET_NS) || !wait_reg(&mmio, clock, op + OP_USBSTS, STS_CNR, 0, READY_NS) {
            return Err(HalError::Io);
        }
        let ports = (hcs1 >> 24) as u8;
        let slots = (hcs1 & 0xFF).min(MAX_SLOTS as u32) as u8;
        if mmio.r32(op + OP_PAGESIZE) & 1 == 0 || ports == 0 || slots == 0 {
            return Err(HalError::Unsupported);
        }
        let below_4g = hcc1 & 1 == 0;
        let pads = ((hcs2 >> 21 & 0x1F) << 5 | hcs2 >> 27 & 0x1F) as usize;

        // Everything the controller is given before it runs.
        let scratch = Scratch::alloc(dma, below_4g, pads)?;
        let mut failed = None;
        let bufs: [Option<A::Buf>; 6] = core::array::from_fn(|i| {
            // The segment table is 16 bytes; the others are a page each.
            let bytes = if i == 3 { 16 } else { PAGE };
            match failed {
                None => grab(dma, bytes, below_4g).map_err(|e| failed = Some(e)).ok(),
                Some(_) => None,
            }
        });
        let [Some(dcbaa), Some(cmd), Some(seg), Some(erst), Some(input_ctx), Some(xfer)] = bufs else {
            for buf in bufs.into_iter().flatten() {
                dma.free(buf);
            }
            scratch.free(dma);
            return Err(failed.unwrap_or(HalError::OutOfMemory));
        };
        let mut this = Self {
            mmio,
            op,
            rt,
            db,
            ctx_size: if hcc1 & 4 != 0 { 64 } else { 32 },
            below_4g,
            ports,
            slots,
            usb3_ports: [0; 8],
            root_pending: [0; 8],
            root_failed: [0; 8],
            dcbaa,
            scratch,
            cmd: Ring::new(cmd),
            events: EventRing::new(seg, erst),
            input_ctx,
            xfer,
            devices: core::array::from_fn(|_| None),
            ints: core::array::from_fn(|_| None),
            awaiting: Await::Nothing,
            done: None,
            residual: 0,
            notes: [None; NOTES],
            note_head: 0,
            note_len: 0,
            notes_lost: 0,
            room: usize::MAX,
            starved: false,
            completions: 0,
            worked: false,
            debt: [0; DEBT_WORDS],
            running: true,
            quiet: false,
        };
        let m = &this.mmio;

        // 3. slots; 4. scratchpad; 5. device contexts and the command ring.
        m.w32(op + OP_CONFIG, m.r32(op + OP_CONFIG) & !0xFF | u32::from(slots));
        this.dcbaa.w64(0, this.scratch.array.as_ref().map_or(0, |a| a.bus()));
        m.w64(op + OP_DCBAAP, this.dcbaa.bus());
        m.w64(op + OP_CRCR, this.cmd.dequeue_ptr());
        // 6. the event ring; 7. one interrupt a millisecond at most, then run.
        let ir = rt + RT_IR0;
        m.w32(ir + IR_ERSTSZ, 1);
        m.w64(ir + IR_ERDP, this.events.erdp());
        m.w64(ir + IR_ERSTBA, this.events.erst_bus());
        m.w32(ir + IR_IMOD, IMOD_1MS);
        m.w32(ir + IR_IMAN, IMAN_IE | IMAN_IP);
        m.w32(op + OP_USBCMD, CMD_RUN | CMD_INTE);
        if !wait_reg(m, clock, op + OP_USBSTS, STS_HCH, 0, HALT_NS) {
            let quiet = this.halt(clock);
            this.free(dma, quiet);
            return Err(HalError::Io);
        }
        // 8. power, and a first look at every port.
        let mut usb3 = [0u32; 8];
        protocol_ports(m, xecp, |major, first, count| {
            if major == 3 {
                for port in u32::from(first)..u32::from(first) + u32::from(count) {
                    if (1..=u32::from(ports)).contains(&port) {
                        set_bit(&mut usb3, port as u8);
                    }
                }
            }
        });
        this.usb3_ports = usb3;
        for port in 1..=ports {
            let reg = this.portsc(port);
            let sc = this.mmio.r32(reg);
            if sc & PORT_PP == 0 {
                this.mmio.w32(reg, portsc_write(sc, PORT_PP, 0));
            }
            set_bit(&mut this.root_pending, port);
        }
        Ok(this)
    }

    /// Drains the event ring: port changes enumerate, transfer events feed HID and hub handlers.
    ///
    /// Reports go to `input` at once. Of the slow work (a port's device brought up or torn
    /// down, an endpoint reset) one piece is done per call. Returns `true` when it did
    /// anything (took an event, handed one out, did such a piece), so more may be waiting:
    /// call again without sleeping. `false`: nothing is left until the next interrupt (or
    /// `set_input_room`, or 100 ms for a retry that waits).
    ///
    /// A stopped controller reads nothing from its devices any more, but what their keyboards
    /// and mice held down when it stopped is still owed to `input`: `pump` hands those
    /// releases out as far as there is room, and `owes_releases` says whether some are left
    /// (then `input_starved` is set: make room and call again).
    pub fn pump(&mut self, dma: &mut A, clock: &impl Clock, input: &mut impl FnMut(VirtioInputEvent)) -> bool {
        let mut env = Env { dma, clock, input };
        self.starved = false;
        self.worked = false;
        let mut stepped = false;
        if self.running {
            self.poll(&mut env);
            stepped = self.running && self.step(&mut env);
        }
        if !self.running {
            // Stopped before this call or during it.
            self.flush_debt(&mut env);
            return self.worked;
        }
        stepped || self.worked
    }

    /// R/S=0, wait HCH, HCRST: the controller forgets every buffer and raises no interrupt.
    /// Afterwards `pump` only hands out the releases of what the devices held down.
    ///
    /// True when the controller confirmed both steps. False: it may still read and write the
    /// memory it was given, so nothing of it may be freed until the caller has cut the device
    /// off (bus mastering) and says so to `free`.
    pub fn halt(&mut self, clock: &impl Clock) -> bool {
        self.running = false;
        self.awaiting = Await::Nothing;
        self.owe_releases(None);
        self.quiet = halt_controller(&self.mmio, clock);
        self.quiet
    }

    /// The last `halt` (the driver's own, after an error, or the caller's) was confirmed.
    pub fn is_quiet(&self) -> bool {
        self.quiet
    }

    /// Key and button releases of detached or stopped devices not handed to `input` yet.
    pub fn owes_releases(&self) -> bool {
        self.debt.iter().any(|&word| word != 0)
    }

    /// Gives all its memory back, after `halt`. `quiet` is the caller's word that the device
    /// can reach none of it any more: `halt` returned true, or the caller took bus mastering
    /// from the function. Without that word nothing is freed: the buffers are forgotten, so
    /// frames a device may still write are never handed out again.
    pub fn free(self, dma: &mut A, quiet: bool) {
        let Self { dcbaa, scratch, cmd, events, input_ctx, xfer, devices, ints, .. } = self;
        if !quiet {
            for int in ints.into_iter().flatten() {
                core::mem::forget(int);
            }
            for device in devices.into_iter().flatten() {
                core::mem::forget(device);
            }
            core::mem::forget((dcbaa, scratch, cmd, events, input_ctx, xfer));
            return;
        }
        for int in ints.into_iter().flatten() {
            dma.free(int.ring.into_buf());
            dma.free(int.buf);
        }
        for device in devices.into_iter().flatten() {
            dma.free(device.ctx);
            dma.free(device.ep0.into_buf());
        }
        let (seg, erst) = events.into_bufs();
        for buf in [dcbaa, cmd.into_buf(), seg, erst, input_ctx, xfer] {
            dma.free(buf);
        }
        scratch.free(dma);
    }

    /// How many events `input` can take from now on; each event handed over counts one down.
    /// Without a call the sink is taken to be unbounded.
    pub fn set_input_room(&mut self, events: usize) {
        self.room = events;
    }

    /// The last `pump` held a report or a key release back for want of room: call
    /// `set_input_room` and `pump` once the sink has room again.
    pub fn input_starved(&self) -> bool {
        self.starved
    }

    /// False once the controller stopped (`halt`, an error of its own, or it was removed).
    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn root_ports(&self) -> u8 {
        self.ports
    }

    pub fn slots(&self) -> u8 {
        self.slots
    }

    /// The oldest note not yet taken.
    pub fn take_note(&mut self) -> Option<Note> {
        if self.note_len == 0 {
            return None;
        }
        let note = self.notes[usize::from(self.note_head)].take();
        self.note_head = (self.note_head + 1) % NOTES as u8;
        self.note_len -= 1;
        note
    }

    /// Notes dropped since the last call because nobody took the earlier ones.
    pub fn take_notes_lost(&mut self) -> u32 {
        core::mem::take(&mut self.notes_lost)
    }

    pub fn summary(&self) -> Summary {
        let mut s = Summary::default();
        for device in self.devices.iter().flatten() {
            s.devices += 1;
            s.hubs += u8::from(device.hub.is_some());
            s.hub_children += u8::from(device.route.depth > 0);
        }
        for int in self.ints.iter().flatten() {
            match int.role {
                Role::Keyboard(_) => s.keyboards += 1,
                Role::Mouse(_) => s.mice += 1,
                Role::Hub => {}
            }
        }
        s
    }

    fn note(&mut self, note: Note) {
        if usize::from(self.note_len) == NOTES {
            self.notes_lost += 1;
            return;
        }
        self.notes[(usize::from(self.note_head) + usize::from(self.note_len)) % NOTES] = Some(note);
        self.note_len += 1;
    }

    fn portsc(&self, port: u8) -> u32 {
        self.op + OP_PORTSC + 0x10 * (u32::from(port) - 1)
    }

    fn device(&self, slot: u8) -> Option<&Device<A::Buf>> {
        self.devices.get(usize::from(slot).wrapping_sub(1))?.as_ref()
    }

    fn slot_at(&self, route: &Route) -> Option<u8> {
        self.devices.iter().position(|d| d.as_ref().is_some_and(|d| d.route == *route)).map(|i| i as u8 + 1)
    }

    /// The controller is of no use any more: it is halted and reset, and what its keyboards
    /// and mice held down is owed as releases. Its memory is ours again only if it confirmed
    /// the halt (`is_quiet`).
    fn stop(&mut self, clock: &impl Clock) {
        if self.running {
            let status = self.mmio.r32(self.op + OP_USBSTS);
            self.halt(clock);
            self.note(Note::Stopped { status });
        }
    }

    /// Moves what the keyboards and mice of `slot` (`None`: of every slot) hold down into
    /// `debt`: their state says nothing is down afterwards, and `flush_debt` releases it.
    fn owe_releases(&mut self, slot: Option<u8>) {
        let debt = &mut self.debt;
        let mut owe = |e: VirtioInputEvent| {
            if e.event_type == EV_KEY && usize::from(e.code) < DEBT_WORDS * 32 {
                debt[usize::from(e.code) / 32] |= 1 << (e.code % 32);
            }
        };
        for int in self.ints.iter_mut().flatten().filter(|i| slot.is_none_or(|slot| i.slot == slot)) {
            match &mut int.role {
                Role::Keyboard(keys) => keys.release_all(&mut owe),
                Role::Mouse(buttons) => mouse_release_all(buttons, &mut owe),
                Role::Hub => {}
            }
        }
    }

    // --- events ----------------------------------------------------------------------------------

    fn dispatch(&mut self, event: Trb) {
        match event.kind() {
            trb::EV_COMMAND => {
                if matches!(self.awaiting, Await::Command(at) if at == event.param) {
                    self.done = Some(Done { code: event.completion(), slot: event.slot(), residual: 0 });
                    self.awaiting = Await::Nothing;
                }
            }
            trb::EV_PORT => {
                let port = (event.param >> 24) as u8;
                if (1..=self.ports).contains(&port) {
                    set_bit(&mut self.root_pending, port);
                }
            }
            trb::EV_TRANSFER => {
                let (slot, dci, code, residual) = (event.slot(), event.endpoint(), event.completion(), event.status & 0xFF_FFFF);
                if let Await::Control { slot: awaited, data, status } = self.awaiting {
                    if awaited == slot && dci == 1 {
                        let fine = code == CC_SUCCESS || code == CC_SHORT_PACKET;
                        if fine && event.param != status {
                            // The data stage came up short; the status stage's event follows.
                            if event.param == data {
                                self.residual = residual;
                            }
                        } else {
                            self.done = Some(Done { code, slot, residual: if fine { self.residual } else { residual } });
                            self.awaiting = Await::Nothing;
                        }
                        return;
                    }
                }
                self.completions += 1;
                if let Some(int) = self.ints.iter_mut().flatten().find(|i| i.slot == slot && i.dci == dci) {
                    int.event = Some((code, residual));
                    int.order = self.completions;
                }
            }
            _ => {}
        }
    }

    /// Acknowledges the interrupt and takes every event the controller has written.
    fn drain(&mut self, clock: &impl Clock) {
        let status = self.mmio.r32(self.op + OP_USBSTS);
        if status == u32::MAX || status & (STS_HSE | STS_HCE | STS_HCH) != 0 {
            self.stop(clock);
            return;
        }
        if status & STS_EINT != 0 {
            self.mmio.w32(self.op + OP_USBSTS, STS_EINT);
        }
        let ir = self.rt + RT_IR0;
        let mut any = false;
        while let Some(event) = self.events.pop() {
            self.dispatch(event);
            any = true;
        }
        self.worked |= any;
        if any || status & STS_EINT != 0 {
            // A level interrupt stays asserted until its pending bit is written back; the
            // dequeue pointer goes last, with the busy bit to clear it.
            let iman = self.mmio.r32(ir + IR_IMAN);
            if iman & IMAN_IP != 0 {
                self.mmio.w32(ir + IR_IMAN, iman & IMAN_IE | IMAN_IP);
            }
            self.mmio.w64(ir + IR_ERDP, self.events.erdp() | ERDP_EHB);
        }
    }

    /// Hands out the key releases owed for detached devices, as far as there is room.
    fn flush_debt<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>) {
        let mut sent = false;
        for word in 0..DEBT_WORDS {
            while self.debt[word] != 0 {
                // Room for this release and the SYN that ends the group.
                if self.room < 2 {
                    self.starved = true;
                    break;
                }
                let n = self.debt[word].trailing_zeros();
                self.debt[word] &= !(1 << n);
                (env.input)(VirtioInputEvent::new(EV_KEY, (word as u32 * 32 + n) as u16, 0));
                self.room -= 1;
                sent = true;
            }
        }
        if sent {
            (env.input)(VirtioInputEvent::new(EV_SYN, 0, 0));
            self.room -= 1;
            self.worked = true;
        }
    }

    /// What needs no waiting: reports become events and their transfers are queued again, a
    /// hub's status report marks its ports, a failed transfer marks its endpoint.
    fn service<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>) {
        self.flush_debt(env);
        let mut after = 0;
        loop {
            // The oldest completion not yet looked at in this call: at most 32 endpoints.
            let next = self.ints.iter().enumerate().filter_map(|(i, int)| int.as_ref().filter(|int| int.event.is_some() && int.order > after).map(|int| (int.order, i))).min();
            let Some((order, index)) = next else { return };
            after = order;
            let Some(int) = self.ints[index].as_mut() else { return };
            let Some((code, residual)) = int.event else { continue };
            if code != CC_SUCCESS && code != CC_SHORT_PACKET {
                int.event = None;
                int.fails = int.fails.saturating_add(1);
                int.retry_at = if int.fails > QUICK_RETRIES { env.clock.now_ns().saturating_add(RETRY_NS) } else { 0 };
                int.needs_reset = Some(code);
                continue;
            }
            let got = usize::from(int.len).saturating_sub(residual as usize).min(REPORT_BYTES);
            let mut bytes = [0u8; REPORT_BYTES];
            if let Role::Hub = int.role {
                int.buf.read(0, &mut bytes[..got.min(2)]);
                int.event = None;
                int.fails = 0;
                if let Some(hub) = self.devices[usize::from(int.slot) - 1].as_mut().and_then(|d| d.hub.as_mut()) {
                    hub.pending |= u16::from_le_bytes([bytes[0], bytes[1]]) & hub.port_mask();
                    hub.rearm = true;
                }
                continue;
            }
            if self.room < MAX_REPORT_EVENTS {
                self.starved = true;
                continue;
            }
            int.buf.read(0, &mut bytes[..got]);
            let mut sent = 0;
            let mut out = |e: VirtioInputEvent| {
                sent += 1;
                (env.input)(e)
            };
            match &mut int.role {
                Role::Keyboard(keys) => keys.report(&bytes[..got], &mut out),
                Role::Mouse(buttons) => mouse_report(buttons, &bytes[..got], &mut out),
                Role::Hub => {}
            }
            self.room = self.room.saturating_sub(sent);
            self.worked = true;
            int.event = None;
            int.fails = 0;
            arm(&self.mmio, self.db, int);
        }
    }

    fn poll<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>) {
        self.drain(env.clock);
        if self.running {
            self.service(env);
        }
    }

    /// Lets `ns` pass, with reports flowing meanwhile.
    fn delay<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, ns: u64) {
        let deadline = env.clock.now_ns().saturating_add(ns);
        while self.running {
            let now = env.clock.now_ns();
            if now >= deadline {
                return;
            }
            env.clock.wait((deadline - now).min(POLL_NS));
            self.poll(env);
        }
    }

    /// Waits for the completion `self.awaiting` names.
    fn await_done<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, timeout_ns: u64) -> Result<Done, Fault> {
        let deadline = env.clock.now_ns().saturating_add(timeout_ns);
        loop {
            self.poll(env);
            if let Some(done) = self.done.take() {
                return Ok(done);
            }
            if !self.running {
                return Err(Fault::Stopped);
            }
            let now = env.clock.now_ns();
            if now >= deadline {
                self.awaiting = Await::Nothing;
                return Err(Fault::Timeout);
            }
            env.clock.wait((deadline - now).min(POLL_NS));
        }
    }

    /// One command, to its completion event. A controller that answers none within 5 s is
    /// stopped: nothing can be told to it any more, and its memory must not go back while it
    /// might still run.
    fn command<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, param: u64, control: u32) -> Result<Done, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let at = self.cmd.push(Trb { param, status: 0, control });
        self.awaiting = Await::Command(at);
        self.done = None;
        self.mmio.w32(self.db, 0);
        match self.await_done(env, COMMAND_NS) {
            Ok(done) if done.code == CC_SUCCESS => Ok(done),
            Ok(done) => Err(Fault::Code(done.code)),
            Err(Fault::Timeout) => {
                self.stop(env.clock);
                Err(Fault::Stopped)
            }
            Err(e) => Err(e),
        }
    }

    /// One control transfer on endpoint 0, to its end. Data from the device is in `self.xfer`;
    /// the result is how many bytes of it arrived. A failed transfer leaves the endpoint
    /// usable again: reset (or stopped, after a timeout) and its ring moved past the transfer.
    fn control<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, setup: SetupPacket) -> Result<usize, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let length = usize::from(setup.length).min(self.xfer.len());
        let buffer = self.xfer.bus();
        let Some(device) = self.devices.get_mut(usize::from(slot).wrapping_sub(1)).and_then(Option::as_mut) else { return Err(Fault::Descriptor) };
        let input = setup.device_to_host();
        // Transfer type: none, OUT data, IN data. The status stage runs the other way.
        let kind = match (length, input) {
            (0, _) => 0,
            (_, false) => 2,
            (_, true) => 3,
        };
        device.ep0.push(Trb { param: setup.to_u64(), status: 8, control: trb::SETUP << 10 | TRB_IDT | kind << 16 });
        let data = if length == 0 { 0 } else { device.ep0.push(Trb { param: buffer, status: length as u32, control: trb::DATA << 10 | TRB_ISP | if input { TRB_DIR_IN } else { 0 } }) };
        let status = device.ep0.push(Trb { param: 0, status: 0, control: trb::STATUS << 10 | TRB_IOC | if length == 0 || !input { TRB_DIR_IN } else { 0 } });
        self.awaiting = Await::Control { slot, data, status };
        self.done = None;
        self.residual = 0;
        self.mmio.w32(self.db + 4 * u32::from(slot), 1);
        match self.await_done(env, CONTROL_NS) {
            Ok(done) if done.code == CC_SUCCESS || done.code == CC_SHORT_PACKET => Ok(length.saturating_sub(done.residual as usize)),
            Ok(done) => {
                self.recover_ep0(env, slot, trb::RESET_ENDPOINT);
                Err(if done.code == CC_STALL { Fault::Stall } else { Fault::Code(done.code) })
            }
            Err(Fault::Timeout) => {
                self.recover_ep0(env, slot, trb::STOP_ENDPOINT);
                Err(Fault::Timeout)
            }
            Err(e) => Err(e),
        }
    }

    /// Endpoint 0 after a failed transfer: out of its halt (or stopped), then its dequeue
    /// pointer set to where the next transfer will be queued. A command the endpoint's state
    /// does not need is refused by the controller, which is fine.
    fn recover_ep0<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, first: u32) {
        let target = u32::from(slot) << 24 | 1 << 16;
        let _ = self.command(env, 0, first << 10 | target);
        if let Some(at) = self.device(slot).map(|d| d.ep0.dequeue_ptr()) {
            let _ = self.command(env, at, trb::SET_TR_DEQUEUE << 10 | target);
        }
    }

    // --- one slow piece of work ------------------------------------------------------------------

    fn step<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>) -> bool {
        if let Some(port) = take_lowest(&mut self.root_pending) {
            self.root_port_event(env, port);
            return true;
        }
        for slot in 1..=MAX_SLOTS as u8 {
            let Some(hub) = self.devices[usize::from(slot) - 1].as_mut().and_then(|d| d.hub.as_mut()) else { continue };
            if hub.pending != 0 {
                let port = hub.pending.trailing_zeros() as u8;
                hub.pending &= !(1 << port);
                self.hub_port_event(env, slot, port);
                return true;
            }
            if core::mem::take(&mut hub.rearm) {
                if let Some(int) = self.ints.iter_mut().flatten().find(|i| i.slot == slot && matches!(i.role, Role::Hub)) {
                    arm(&self.mmio, self.db, int);
                }
            }
        }
        let now = env.clock.now_ns();
        if let Some(index) = self.ints.iter().position(|i| i.as_ref().is_some_and(|i| i.needs_reset.is_some() && i.retry_at <= now)) {
            self.recover_int(env, index);
            return true;
        }
        false
    }

    /// A stall or transaction error resets the endpoint and re-queues its transfer. A stall
    /// is also cleared on the device. The failed transfer is skipped, not repeated: its data
    /// never arrived.
    fn recover_int<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, index: usize) {
        let Some(int) = self.ints[index].as_mut() else { return };
        let Some(code) = int.needs_reset.take() else { return };
        let (slot, dci, address, first) = (int.slot, int.dci, int.address, int.fails == 1);
        let target = u32::from(slot) << 24 | u32::from(dci) << 16;
        let _ = self.command(env, 0, trb::RESET_ENDPOINT << 10 | target);
        if code == CC_STALL {
            let _ = self.control(env, slot, SetupPacket::clear_endpoint_halt(address));
        }
        let Some(at) = self.ints[index].as_ref().map(|i| i.ring.dequeue_ptr()) else { return };
        let _ = self.command(env, at, trb::SET_TR_DEQUEUE << 10 | target);
        if !self.running {
            return;
        }
        if let Some(int) = self.ints[index].as_mut() {
            arm(&self.mmio, self.db, int);
        }
        if first {
            self.note(Note::EndpointReset { slot, dci, code });
        }
    }

    // --- root ports ------------------------------------------------------------------------------

    fn root_port_event<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, port: u8) {
        self.root_port_work(env, port);
        // A reset done there raised events of its own, which say nothing new: they are
        // dropped. What came meanwhile is still standing in the register. A connection or
        // enable change makes the port be looked at again; any other change is acknowledged
        // here, because while one stands the controller raises no further event for the port.
        clear_bit(&mut self.root_pending, port);
        let reg = self.portsc(port);
        let sc = self.mmio.r32(reg);
        if !self.running || sc == u32::MAX {
            return;
        }
        if sc & (PORT_CSC | PORT_PEC) != 0 {
            set_bit(&mut self.root_pending, port);
        } else if sc & PORT_CHANGES != 0 {
            self.mmio.w32(reg, portsc_write(sc, 0, sc & PORT_CHANGES));
        }
    }

    fn root_port_work<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, port: u8) {
        let reg = self.portsc(port);
        let sc = self.mmio.r32(reg);
        if sc == u32::MAX {
            return;
        }
        // Acknowledged first, so the port's next change raises an event again.
        if sc & PORT_CHANGES != 0 {
            self.mmio.w32(reg, portsc_write(sc, 0, sc & PORT_CHANGES));
        }
        let route = Route::root(port);
        if self.slot_at(&route).is_some() {
            // Still connected, still enabled and no connection change: the device we have.
            if sc & (PORT_CCS | PORT_PED | PORT_CSC) == PORT_CCS | PORT_PED {
                return;
            }
            self.detach(env, &route);
        }
        if sc & (PORT_CCS | PORT_CSC) != PORT_CCS {
            clear_bit(&mut self.root_failed, port);
        }
        // A device that could not be brought up is tried again when it is plugged again, not
        // on every other change of its port.
        if sc & PORT_CCS == 0 || bit(&self.root_failed, port) {
            return;
        }
        let usb3 = bit(&self.usb3_ports, port);
        let mut last = (Step::Reset, Fault::Port);
        for attempt in 0..ENUM_ATTEMPTS {
            let brought_up = match self.reset_root(env, reg, usb3, attempt != 0) {
                Ok(None) => return,
                Ok(Some(speed)) => self.enumerate(env, route, speed, None),
                Err(fault) => Err((Step::Reset, fault)),
            };
            match brought_up {
                Ok(_) => return,
                Err(e) => last = e,
            }
            if !self.running || last.1 == Fault::Memory {
                break;
            }
        }
        set_bit(&mut self.root_failed, port);
        self.note(Note::Failed { route, step: last.0, fault: last.1 });
    }

    /// Brings the port's device to the default state and names its speed. `Ok(None)`: there
    /// is no device to bring up now (gone again, or a USB 3 link still training: its change
    /// comes as an event).
    ///
    /// A USB 2 port is reset with `PR`. A USB 3 port trains by itself and is enabled when it
    /// is seen; only one in a failed link state gets a warm reset. A second attempt resets
    /// either kind.
    fn reset_root<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, reg: u32, usb3: bool, again: bool) -> Result<Option<UsbSpeed>, Fault> {
        let mut sc = self.mmio.r32(reg);
        if usb3 && !again {
            if sc & PORT_PED == 0 {
                let link = (sc >> PORT_LINK_SHIFT & 0xF) as u8;
                if link != LINK_INACTIVE && link != LINK_COMPLIANCE {
                    return Ok(None);
                }
                self.mmio.w32(reg, portsc_write(sc, PORT_WPR, 0));
                sc = self.wait_root_reset(env, reg)?;
            }
        } else {
            if !again {
                self.delay(env, DEBOUNCE_NS);
                sc = self.mmio.r32(reg);
                if sc & PORT_CCS == 0 {
                    return Ok(None);
                }
            }
            self.mmio.w32(reg, portsc_write(sc, PORT_PR, 0));
            sc = self.wait_root_reset(env, reg)?;
        }
        if sc & PORT_CCS == 0 {
            return Ok(None);
        }
        if sc & PORT_PED == 0 {
            return Err(Fault::Port);
        }
        let speed = UsbSpeed::from_port_speed(sc >> PORT_SPEED_SHIFT & 0xF).ok_or(Fault::Port)?;
        self.delay(env, RESET_RECOVERY_NS);
        Ok(Some(speed))
    }

    /// Waits for a root port's reset to end and acknowledges it. A connection change is left
    /// standing: its event makes the port be looked at again.
    fn wait_root_reset<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, reg: u32) -> Result<u32, Fault> {
        let deadline = env.clock.now_ns().saturating_add(PORT_RESET_NS);
        loop {
            let sc = self.mmio.r32(reg);
            if sc == u32::MAX || !self.running {
                return Err(Fault::Stopped);
            }
            if sc & PORT_CCS == 0 || sc & PORT_PR == 0 && sc & (PORT_PRC | PORT_WRC) != 0 {
                let changes = sc & PORT_CHANGES & !PORT_CSC;
                if changes != 0 {
                    self.mmio.w32(reg, portsc_write(sc, 0, changes));
                }
                return Ok(sc);
            }
            if env.clock.now_ns() >= deadline {
                return Err(Fault::Timeout);
            }
            self.delay(env, POLL_NS);
        }
    }

    // --- hub ports -------------------------------------------------------------------------------

    fn hub_port_status<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, hub: u8, port: u8, usb3: bool) -> Result<PortStatus, Fault> {
        if self.control(env, hub, SetupPacket::hub_port_status(port))? < 4 {
            return Err(Fault::Descriptor);
        }
        let mut b = [0u8; 4];
        self.xfer.read(0, &mut b);
        Ok(parse_port_status(b, usb3))
    }

    fn clear_port_changes<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, hub: u8, port: u8, change: u16, usb3: bool) {
        let mut features = [0u16; 8];
        let mut count = 0;
        for_each_change_feature(change, usb3, |feature| {
            features[count] = feature;
            count += 1;
        });
        for &feature in &features[..count] {
            let _ = self.control(env, hub, SetupPacket::hub_clear_port_feature(port, feature));
        }
    }

    fn hub_port_event<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, hub: u8, port: u8) {
        let Some((route, hub_speed, hub_tt, usb3)) = self.device(hub).and_then(|d| d.hub.as_ref().map(|h| (d.route, d.speed, d.tt, h.usb3))) else { return };
        // A hub that does not answer is on its way out: its own port says so next.
        let Ok(st) = self.hub_port_status(env, hub, port, usb3) else { return };
        self.clear_port_changes(env, hub, port, st.change, usb3);
        let Some(child) = route.child(port) else {
            if st.connected {
                self.note(Note::Failed { route, step: Step::Reset, fault: Fault::Depth });
            }
            return;
        };
        if self.slot_at(&child).is_some() {
            if st.connected && st.enabled && st.change & PORT_CHANGE_CONNECTION == 0 {
                return;
            }
            self.detach(env, &child);
        }
        let mut left_alone = false;
        if let Some(state) = self.devices[usize::from(hub) - 1].as_mut().and_then(|d| d.hub.as_mut()) {
            if !st.connected || st.change & PORT_CHANGE_CONNECTION != 0 {
                state.failed &= !(1 << port);
            }
            left_alone = state.failed >> port & 1 != 0;
        }
        if !st.connected || left_alone {
            return;
        }
        let mut last = (Step::Reset, Fault::Port);
        for attempt in 0..ENUM_ATTEMPTS {
            let brought_up = match self.reset_hub_port(env, hub, port, usb3, attempt != 0) {
                Ok(None) => return,
                Ok(Some(speed)) => {
                    // A low- or full-speed device is reached through the transaction
                    // translator of the nearest high-speed hub above it: this hub, or the
                    // one this (full-speed) hub is itself reached through.
                    let tt = match speed {
                        UsbSpeed::Low | UsbSpeed::Full if hub_speed == UsbSpeed::High => Some((hub, port)),
                        UsbSpeed::Low | UsbSpeed::Full => hub_tt,
                        _ => None,
                    };
                    self.enumerate(env, child, speed, tt)
                }
                Err(fault) => Err((Step::Reset, fault)),
            };
            match brought_up {
                Ok(_) => return,
                Err(e) => last = e,
            }
            if !self.running || last.1 == Fault::Memory || self.device(hub).is_none() {
                break;
            }
        }
        if let Some(state) = self.devices.get_mut(usize::from(hub) - 1).and_then(Option::as_mut).and_then(|d| d.hub.as_mut()) {
            state.failed |= 1 << port;
        }
        self.note(Note::Failed { route: child, step: last.0, fault: last.1 });
    }

    /// `reset_root` for a hub's port, through the hub's requests.
    fn reset_hub_port<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, hub: u8, port: u8, usb3: bool, again: bool) -> Result<Option<UsbSpeed>, Fault> {
        let mut st = self.hub_port_status(env, hub, port, usb3)?;
        if usb3 && !again {
            if !st.enabled {
                if st.link_state != LINK_INACTIVE && st.link_state != LINK_COMPLIANCE {
                    return Ok(None);
                }
                st = self.hub_port_reset(env, hub, port, usb3, PORT_FEAT_BH_RESET)?;
            }
        } else {
            if !again {
                self.delay(env, DEBOUNCE_NS);
                st = self.hub_port_status(env, hub, port, usb3)?;
                if !st.connected {
                    return Ok(None);
                }
            }
            st = self.hub_port_reset(env, hub, port, usb3, PORT_FEAT_RESET)?;
        }
        if !st.connected {
            return Ok(None);
        }
        if !st.enabled {
            return Err(Fault::Port);
        }
        self.delay(env, RESET_RECOVERY_NS);
        Ok(Some(st.speed))
    }

    fn hub_port_reset<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, hub: u8, port: u8, usb3: bool, feature: u16) -> Result<PortStatus, Fault> {
        const RESET_DONE: u16 = PORT_CHANGE_RESET | 1 << 5;
        self.control(env, hub, SetupPacket::hub_set_port_feature(port, feature))?;
        let deadline = env.clock.now_ns().saturating_add(PORT_RESET_NS);
        loop {
            self.delay(env, HUB_POLL_NS);
            let st = self.hub_port_status(env, hub, port, usb3)?;
            if !st.connected || !st.reset && st.change & RESET_DONE != 0 {
                self.clear_port_changes(env, hub, port, st.change & !PORT_CHANGE_CONNECTION, usb3);
                return Ok(st);
            }
            if env.clock.now_ns() >= deadline {
                return Err(Fault::Timeout);
            }
        }
    }

    // --- devices ---------------------------------------------------------------------------------

    /// Tears down the device at `route` and everything below it.
    fn detach<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, route: &Route) {
        for slot in 1..=MAX_SLOTS as u8 {
            if self.device(slot).is_some_and(|d| route.covers(&d.route)) {
                self.release_slot(env, slot, true);
            }
        }
    }

    /// A disconnect disables the slot and frees its buffers. What the device held down is
    /// released first, above the kernel; the memory goes back only once the controller has
    /// let go of the slot.
    fn release_slot<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, announce: bool) {
        let index = usize::from(slot) - 1;
        if self.devices[index].is_none() {
            return;
        }
        self.owe_releases(Some(slot));
        match self.command(env, 0, trb::DISABLE_SLOT << 10 | u32::from(slot) << 24) {
            Ok(_) | Err(Fault::Code(CC_SLOT_NOT_ENABLED)) | Err(Fault::Stopped) => {}
            // It would not let go of the slot: it is stopped and reset.
            Err(_) => self.stop(env.clock),
        }
        if !self.running && !self.quiet {
            // The controller did not confirm that it stopped: it may still write this slot's
            // context and rings. They stay where they are, for `free` and its caller's word
            // that the device is cut off.
            self.flush_debt(env);
            return;
        }
        self.dcbaa.w64(usize::from(slot) * 8, 0);
        for entry in self.ints.iter_mut() {
            if entry.as_ref().is_some_and(|i| i.slot == slot) {
                if let Some(int) = entry.take() {
                    env.dma.free(int.ring.into_buf());
                    env.dma.free(int.buf);
                }
            }
        }
        if let Some(device) = self.devices[index].take() {
            env.dma.free(device.ctx);
            env.dma.free(device.ep0.into_buf());
        }
        if announce {
            self.note(Note::Gone { slot });
        }
        self.flush_debt(env);
    }

    /// A slot, an address and the device's own set-up, or nothing: a failure gives the slot
    /// and every buffer back.
    fn enumerate<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, route: Route, speed: UsbSpeed, tt: Option<(u8, u8)>) -> Result<u8, (Step, Fault)> {
        let slot = self.command(env, 0, trb::ENABLE_SLOT << 10).map_err(|f| (Step::EnableSlot, f))?.slot;
        let disable = trb::DISABLE_SLOT << 10 | u32::from(slot) << 24;
        if slot == 0 || usize::from(slot) > MAX_SLOTS || self.device(slot).is_some() {
            return Err((Step::EnableSlot, Fault::Code(0)));
        }
        let pair = grab(env.dma, PAGE, self.below_4g).and_then(|ctx| match grab(env.dma, PAGE, self.below_4g) {
            Ok(ring) => Ok((ctx, ring)),
            Err(e) => {
                env.dma.free(ctx);
                Err(e)
            }
        });
        let Ok((ctx, ring)) = pair else {
            let _ = self.command(env, 0, disable);
            return Err((Step::Memory, Fault::Memory));
        };
        self.dcbaa.w64(usize::from(slot) * 8, ctx.bus());
        self.devices[usize::from(slot) - 1] = Some(Device { route, speed, tt, ctx, ep0: Ring::new(ring), hub: None });
        match self.bring_up(env, slot, route, speed) {
            Ok(()) => Ok(slot),
            Err(e) => {
                self.release_slot(env, slot, false);
                Err(e)
            }
        }
    }

    fn bring_up<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, route: Route, speed: UsbSpeed) -> Result<(), (Step, Fault)> {
        let target = u32::from(slot) << 24;
        let input = self.input_ctx.bus();
        let first = speed.default_max_packet0();
        self.write_input(slot, 0b11, 1, None, Some(first), &[]);
        self.command(env, input, trb::ADDRESS_DEVICE << 10 | target).map_err(|f| (Step::Address, f))?;
        self.delay(env, ADDRESS_RECOVERY_NS);

        // Eight bytes say endpoint 0's real packet size; then the whole descriptor.
        let mut head = [0u8; 18];
        let n = self.control(env, slot, SetupPacket::get_descriptor(DESC_DEVICE, 0, 8)).map_err(|f| (Step::DeviceDescriptor, f))?.min(8);
        self.xfer.read(0, &mut head[..n]);
        if let Some(real) = ep0_max_packet(&head[..n], speed).filter(|&real| real != first) {
            self.write_input(slot, 0b10, 1, None, Some(real), &[]);
            self.command(env, input, trb::EVALUATE_CONTEXT << 10 | target).map_err(|f| (Step::Evaluate, f))?;
        }
        let n = self.control(env, slot, SetupPacket::get_descriptor(DESC_DEVICE, 0, 18)).map_err(|f| (Step::DeviceDescriptor, f))?.min(18);
        self.xfer.read(0, &mut head[..n]);
        let desc = parse_device(&head[..n]).ok_or((Step::DeviceDescriptor, Fault::Descriptor))?;
        self.note(Note::Addressed { slot, route, speed, vendor: desc.vendor, product: desc.product });

        // The configuration: its head says how long it is.
        let mut config = [0u8; CONFIG_BYTES];
        let failed = |f| (Step::ConfigDescriptor, f);
        let n = self.control(env, slot, SetupPacket::get_descriptor(DESC_CONFIG, 0, 9)).map_err(failed)?;
        if n < 9 {
            return Err(failed(Fault::Descriptor));
        }
        self.xfer.read(0, &mut config[..9]);
        let total = usize::from(u16::from_le_bytes([config[2], config[3]])).clamp(9, CONFIG_BYTES);
        let n = self.control(env, slot, SetupPacket::get_descriptor(DESC_CONFIG, 0, total as u16)).map_err(failed)?.min(total);
        self.xfer.read(0, &mut config[..n]);
        let summary = summarize_config(&config[..n]).ok_or(failed(Fault::Descriptor))?;
        self.control(env, slot, SetupPacket::set_configuration(summary.value)).map_err(|f| (Step::SetConfiguration, f))?;

        if let Some(endpoint) = summary.hub {
            self.setup_hub(env, slot, route, speed, endpoint)
        } else if summary.hid[0].is_some() {
            self.setup_hid(env, slot, &summary)
        } else {
            // Anything else: addressed and left alone.
            Ok(())
        }
    }

    /// A ring and a buffer for one interrupt IN endpoint, entered in the table. `(index,
    /// device context index, ring pointer)`.
    fn new_int<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, ep: EndpointDesc, role: Role) -> Result<(usize, u8, u64), Fault> {
        let dci = (ep.address & 0x0F) * 2 + 1;
        if dci < 3 || self.ints.iter().flatten().any(|i| i.slot == slot && i.dci == dci) {
            return Err(Fault::Descriptor);
        }
        let index = self.ints.iter().position(Option::is_none).ok_or(Fault::Memory)?;
        let len = (ep.max_packet & 0x7FF).max(1);
        let ring = grab(env.dma, PAGE, self.below_4g).map_err(|_| Fault::Memory)?;
        let buf = match grab(env.dma, usize::from(len), self.below_4g) {
            Ok(buf) => buf,
            Err(_) => {
                env.dma.free(ring);
                return Err(Fault::Memory);
            }
        };
        let ring = Ring::new(ring);
        let at = ring.dequeue_ptr();
        self.ints[index] = Some(IntIn { slot, dci, address: ep.address, len, ring, buf, role, event: None, order: 0, needs_reset: None, retry_at: 0, fails: 0 });
        Ok((index, dci, at))
    }

    /// The shared input context for the next command on `slot`: the add flags, the slot
    /// context, and the endpoint contexts named.
    fn write_input(&mut self, slot: u8, add: u32, entries: u8, hub: Option<&HubDesc>, ep0: Option<u16>, endpoints: &[(u8, EndpointDesc, u64)]) {
        let Some(device) = self.devices[usize::from(slot) - 1].as_ref() else { return };
        let size = self.ctx_size;
        for off in (0..size * 33).step_by(8) {
            self.input_ctx.w64(off, 0);
        }
        self.input_ctx.w32(4, add);
        put_words(&self.input_ctx, size, &slot_context(&device.route, device.speed, entries, hub, device.tt));
        if let Some(max_packet) = ep0 {
            put_words(&self.input_ctx, size * 2, &ep0_context(device.speed, max_packet, device.ep0.dequeue_ptr()));
        }
        for &(dci, ep, ring) in endpoints {
            put_words(&self.input_ctx, size * (usize::from(dci) + 1), &interrupt_in_context(device.speed, &ep, ring));
        }
    }

    /// A hub: its descriptor, its slot told that it is one, its depth (USB 3), its ports
    /// powered, and every port marked to be looked at.
    fn setup_hub<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, route: Route, speed: UsbSpeed, endpoint: EndpointDesc) -> Result<(), (Step, Fault)> {
        let usb3 = speed.is_super();
        let n = self.control(env, slot, SetupPacket::hub_descriptor(usb3, 16)).map_err(|f| (Step::HubDescriptor, f))?.min(16);
        let mut b = [0u8; 16];
        self.xfer.read(0, &mut b[..n]);
        let mut desc = parse_hub(&b[..n]).ok_or((Step::HubDescriptor, Fault::Descriptor))?;
        // A route string names ports 1..=15, which is also all a USB 3 hub may have.
        desc.ports = desc.ports.min(15);
        let (index, dci, ring) = self.new_int(env, slot, endpoint, Role::Hub).map_err(|f| (Step::Endpoints, f))?;
        self.write_input(slot, 1 | 1 << dci, dci, Some(&desc), None, &[(dci, endpoint, ring)]);
        self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24).map_err(|f| (Step::Endpoints, f))?;
        if usb3 {
            self.control(env, slot, SetupPacket::hub_set_depth(route.depth)).map_err(|f| (Step::HubDepth, f))?;
        }
        for port in 1..=desc.ports {
            let _ = self.control(env, slot, SetupPacket::hub_set_port_feature(port, PORT_FEAT_POWER));
        }
        self.delay(env, u64::from(desc.power_on_ms.max(20)) * MS);
        let state = HubState { desc, usb3, pending: 0, rearm: false, failed: 0 };
        let all = state.port_mask();
        if let Some(device) = self.devices[usize::from(slot) - 1].as_mut() {
            device.hub = Some(HubState { pending: all, ..state });
        }
        if let Some(int) = self.ints[index].as_mut() {
            arm(&self.mmio, self.db, int);
        }
        self.note(Note::Hub { slot, ports: desc.ports, usb3 });
        Ok(())
    }

    /// Boot keyboards and mice: `SET_PROTOCOL` boot and `SET_IDLE` per interface, then their
    /// endpoints configured in one command and one transfer queued on each. A device may
    /// refuse either request (one that only speaks the boot protocol often does).
    fn setup_hid<C: Clock, F: FnMut(VirtioInputEvent)>(&mut self, env: &mut Env<'_, A, C, F>, slot: u8, summary: &ConfigSummary) -> Result<(), (Step, Fault)> {
        let mut made = [(0usize, 0u8, EndpointDesc { address: 0, attributes: 0, max_packet: 0, interval: 0 }, 0u64); MAX_BOOT_HID];
        let mut roles = [(false, 0u8); MAX_BOOT_HID];
        let mut count = 0;
        for hid in summary.hid.iter().flatten() {
            for request in [SetupPacket::hid_set_protocol(hid.interface, 0), SetupPacket::hid_set_idle(hid.interface)] {
                if self.control(env, slot, request) == Err(Fault::Stopped) {
                    return Err((Step::Endpoints, Fault::Stopped));
                }
            }
            let keyboard = hid.protocol == HID_PROTOCOL_KEYBOARD;
            let role = if keyboard { Role::Keyboard(KbdState::new()) } else { Role::Mouse(0) };
            match self.new_int(env, slot, hid.endpoint, role) {
                Ok((index, dci, ring)) => {
                    made[count] = (index, dci, hid.endpoint, ring);
                    roles[count] = (keyboard, hid.interface);
                    count += 1;
                }
                // Two interfaces naming one endpoint: the first has it.
                Err(Fault::Descriptor) => {}
                Err(f) => return Err((Step::Endpoints, f)),
            }
        }
        let mut add = 1;
        let mut entries = 1;
        let mut endpoints = [(0u8, made[0].2, 0u64); MAX_BOOT_HID];
        for (i, &(_, dci, ep, ring)) in made[..count].iter().enumerate() {
            add |= 1 << dci;
            entries = entries.max(dci);
            endpoints[i] = (dci, ep, ring);
        }
        if count == 0 {
            return Ok(());
        }
        self.write_input(slot, add, entries, None, None, &endpoints[..count]);
        self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24).map_err(|f| (Step::Endpoints, f))?;
        for i in 0..count {
            if let Some(int) = self.ints[made[i].0].as_mut() {
                arm(&self.mmio, self.db, int);
            }
            let (keyboard, interface) = roles[i];
            self.note(if keyboard { Note::Keyboard { slot, interface } } else { Note::Mouse { slot, interface } });
        }
        Ok(())
    }
}

impl HubState {
    fn port_mask(&self) -> u16 {
        ((1u32 << (u32::from(self.desc.ports) + 1)) - 2) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb::{REL_X, REL_Y};
    use crate::virtio::EV_REL;
    use core::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::format;
    use std::rc::Rc;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    // --- device-visible memory -------------------------------------------------------------------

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
            let off = bus.wrapping_sub(BUS_BASE) as usize;
            assert!(self.live.iter().any(|&(o, l)| off >= o && off + len <= o + l), "{} bytes at bus {:#x} are in no live DMA buffer", len, bus);
            off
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

    // --- mock USB devices ------------------------------------------------------------------------

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        Keyboard,
        Mouse,
        Hub,
        Storage,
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
        boot: bool,
        idle: bool,
        /// What `SET_HUB_DEPTH` said.
        depth: Option<u16>,
        reports: VecDeque<Vec<u8>>,
        /// Interrupt transfers still to fail with a stall, and with a transaction error.
        stall_in: u32,
        error_in: u32,
        /// `(bmRequestType, bRequest)` pairs it stalls.
        refuse: Vec<(u8, u8)>,
        halt_clears: u32,
        ports: Vec<HubPort>,
        port_resets: u32,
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
            let interval = if matches!(self.speed, UsbSpeed::Low | UsbSpeed::Full) { 10 } else { 4 };
            let mut body = match self.kind {
                Kind::Keyboard => vec![9, 4, 0, 0, 1, 3, 1, 1, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, 7, 5, 0x81, 3, 8, 0, interval],
                Kind::Mouse => vec![9, 4, 0, 0, 1, 3, 1, 2, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 52, 0, 7, 5, 0x81, 3, 4, 0, interval],
                Kind::Hub => vec![9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 2, 0, 12],
                Kind::Storage => vec![9, 4, 0, 0, 2, 8, 6, 0x50, 0, 7, 5, 0x81, 2, 0, 2, 0, 7, 5, 0x02, 2, 0, 2, 0],
            };
            if self.speed.is_super() && self.kind != Kind::Storage {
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

    // --- the mock controller ---------------------------------------------------------------------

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
        /// A device plugged here comes up with its link inactive.
        failed_link: bool,
    }

    /// An xHCI controller as the driver sees it: the registers, the command ring, the event
    /// ring, slots and endpoints, and the USB devices behind its ports. Whatever the driver
    /// does that a controller would not take is written to `faults`.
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
        /// The firmware lets go this long after it is asked (`None`: never).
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
        /// Answers no command any more.
        mute: bool,
        /// A reset never completes: `HCRST` stays set.
        stuck_reset: bool,
        faults: Vec<String>,
        log: Vec<String>,
    }

    impl Hc {
        fn fault(&mut self, what: String) {
            self.faults.push(what);
        }

        fn ctx_size(&self) -> u64 {
            if self.csz {
                64
            } else {
                32
            }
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
                0x08 => self.pads << 27,
                0x10 => 1 | u32::from(self.csz) << 2 | (M_XECP / 4) << 16,
                0x14 => M_DB,
                0x18 => M_RT,
                0x20 => self.usbcmd,
                0x24 => self.usbsts,
                0x28 => 1,
                0x58 => self.config,
                o if (M_PORTS..M_PORTS + 16 * self.ports.len() as u32).contains(&o) && o % 16 == 0 => self.ports[((o - M_PORTS) / 16) as usize].sc,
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
                    } else {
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
                // The busy bit is cleared by writing it as 1.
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

        /// HCRST: everything the driver programmed is forgotten; the ports lose power.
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

        /// A device shows on a powered port. A USB 3 link trains by itself and is enabled at
        /// once (or ends inactive); a USB 2 port waits for its reset.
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
            self.post(Trb { param: at, status: residual | u32::from(code) << 24, control: trb::EV_TRANSFER << 10 | u32::from(slot) << 24 | u32::from(dci) << 16 });
        }

        /// The next TRB of a ring the driver produced, following its Link.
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
                    None => (9, 0),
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
                    let Some(d) = self.resolve(root, route).filter(|&d| self.reachable(d)) else { return (4, slot) };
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
                        s.eps[1] = Ep { state: EP_RUN, at: ring & !0xF, cycle: ring & 1 != 0 };
                    }
                    self.devs[d].slot = slot;
                    // The output context: the slot as the controller holds it, addressed.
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
                    let add = self.mem.borrow().r32(t.param + 4);
                    let sc: [u32; 4] = self.words(t.param + size);
                    let Some(d) = self.slot(slot).and_then(|s| s.dev) else { return (19, slot) };
                    if add & 1 == 0 || self.devs[d].configured == 0 {
                        self.fault(format!("Configure Endpoint: add flags {:#x}, device configuration {}", add, self.devs[d].configured));
                    }
                    for dci in 2..32u64 {
                        if add >> dci & 1 == 0 {
                            continue;
                        }
                        let ep: [u32; 5] = self.words(t.param + (dci + 1) * size);
                        if ep[1] >> 3 & 7 != EP_INTERRUPT_IN || ep[1] >> 1 & 3 != 3 || dci > u64::from(sc[0] >> 27) {
                            self.fault(format!("Configure Endpoint: endpoint {} context {:x?} with {} context entries", dci, ep, sc[0] >> 27));
                        }
                        let ring = u64::from(ep[2]) | u64::from(ep[3]) << 32;
                        if let Some(s) = self.slot(slot) {
                            s.eps[dci as usize] = Ep { state: EP_RUN, at: ring & !0xF, cycle: ring & 1 != 0 };
                        }
                        self.log.push(format!("endpoint slot={} dci={} interval={} packet={}", slot, dci, ep[0] >> 16 & 0xFF, ep[1] >> 16));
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
                    let Some(ep) = self.slot(slot).map(|s| &mut s.eps[dci]) else { return (19, slot) };
                    let (from, name) = match t.kind() {
                        trb::RESET_ENDPOINT => (EP_HALT, "reset-endpoint"),
                        trb::STOP_ENDPOINT => (EP_RUN, "stop-endpoint"),
                        _ => (EP_STOP, "set-dequeue"),
                    };
                    if ep.state != from {
                        return (19, slot); // context state error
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

        /// The device a slot context's root port and route string name.
        fn resolve(&self, root: u8, route: u32) -> Option<usize> {
            let mut d = self.ports.get(usize::from(root).checked_sub(1)?)?.dev?;
            let mut rest = route;
            while rest != 0 {
                d = self.devs[d].ports.get((rest & 0xF) as usize - 1)?.dev?;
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

        /// The slot context's translator fields a low- or full-speed device must carry: the
        /// slot and port of the nearest high-speed hub above it, 0 when there is none.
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

        /// Runs every endpoint that has both a transfer queued and something to say.
        fn deliver_all(&mut self) {
            for slot in 1..=M_SLOTS as u8 {
                if self.slot(slot).is_some() {
                    self.run_control(slot);
                    for dci in 2..32 {
                        self.run_interrupt(slot, dci);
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
                let data = if setup.length == 0 { None } else { self.fetch(&mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::DATA) };
                if setup.length != 0 && data.is_none() {
                    return self.fault(format!("slot {}: no data stage", slot));
                }
                let Some((status, status_at)) = self.fetch(&mut at, &mut cycle).filter(|(t, _)| t.kind() == trb::STATUS) else {
                    return self.fault(format!("slot {}: no status stage", slot));
                };
                if (status.control & TRB_DIR_IN != 0) != (setup.length == 0 || !setup.device_to_host()) {
                    self.fault(format!("slot {}: the status stage runs the wrong way", slot));
                }
                let answer = if self.reachable(d) { self.request(d, setup) } else { Err(4) };
                match answer {
                    Err(code) => {
                        // The endpoint halts with its dequeue pointer still at this transfer.
                        self.transfer_event(slot, 1, data.map_or(status_at, |(_, at)| at).max(setup_at), code, u32::from(setup.length));
                        if let Some(s) = self.slot(slot) {
                            s.eps[1].state = EP_HALT;
                        }
                        return;
                    }
                    Ok(bytes) => {
                        if let Some((t, data_at)) = data.filter(|_| setup.device_to_host()) {
                            let room = (t.status & 0x1_FFFF) as usize;
                            let n = bytes.len().min(room);
                            self.mem.borrow_mut().write(t.param, &bytes[..n]);
                            if n < room && t.control & TRB_ISP != 0 {
                                self.transfer_event(slot, 1, data_at, CC_SHORT_PACKET, (room - n) as u32);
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

        /// A device's answer to a control request: the data it returns, or the code it fails with.
        fn request(&mut self, d: usize, setup: SetupPacket) -> Result<Vec<u8>, u8> {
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
            match key {
                (0x80, 6) if setup.value >> 8 == u16::from(DESC_DEVICE) => Ok(dev.device_descriptor()),
                (0x80, 6) if setup.value >> 8 == u16::from(DESC_CONFIG) => Ok(dev.config_descriptor()),
                (0x00, 9) => {
                    dev.configured = setup.value as u8;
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

        /// An interrupt IN endpoint: its queued transfer completes when the device has a
        /// report (a hub: a changed port) or an error to give.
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
                    Err(4)
                } else if dev.stall_in > 0 {
                    dev.stall_in -= 1;
                    Err(CC_STALL)
                } else if dev.error_in > 0 {
                    dev.error_in -= 1;
                    Err(4)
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
                            return; // the same changes are not reported into a second transfer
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

    // --- the test rig ----------------------------------------------------------------------------

    type Ctl = Controller<MockXhci, MockDma>;

    struct Rig {
        hc: Rc<RefCell<Hc>>,
        mem: Mem,
        dma: MockDma,
        clock: MockClock,
    }

    impl Rig {
        /// A controller with `usb2` USB 2 root ports (numbered first) and `usb3` USB 3 ones,
        /// 64-byte contexts with `csz`, and `pads` scratchpad pages. Its firmware owns it and
        /// lets go 5 ms after it is asked.
        fn new(usb2: usize, usb3: usize, csz: bool, pads: u32) -> Self {
            let mem = new_mem();
            let now = Rc::new(Cell::new(1));
            let ports = (0..usb2 + usb3).map(|i| RootPort { usb3: i >= usb2, sc: 0, dev: None, resets: 0, warm_resets: 0, failed_link: false }).collect();
            let hc = Hc {
                mem: mem.clone(),
                now: now.clone(),
                csz,
                pads,
                usbcmd: CMD_RUN | CMD_INTE, // as a firmware leaves it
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
                faults: Vec::new(),
                log: Vec::new(),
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
                halt_clears: 0,
                ports: Vec::new(),
                port_resets: 0,
            });
            hc.devs.len() - 1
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

        /// The device has a report to send.
        fn report(&self, d: usize, bytes: &[u8]) {
            let mut hc = self.hc.borrow_mut();
            hc.devs[d].reports.push_back(bytes.to_vec());
            hc.deliver_all();
        }

        /// Pumps until the controller has nothing left to do; the events that came out.
        fn run(&mut self, ctl: &mut Ctl) -> Vec<VirtioInputEvent> {
            let mut events = Vec::new();
            for _ in 0..1000 {
                if !ctl.pump(&mut self.dma, &self.clock, &mut |e| events.push(e)) {
                    return events;
                }
            }
            panic!("pump never came to rest");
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

    // --- tests -----------------------------------------------------------------------------------

    #[test]
    fn xhci_trb_and_context_layouts_ok() {
        use core::mem::{offset_of, size_of};
        assert_eq!(size_of::<Trb>(), 16, "a TRB is four words");
        assert_eq!((offset_of!(Trb, param), offset_of!(Trb, status), offset_of!(Trb, control)), (0, 8, 12), "parameter, status, control");
        let t = Trb { param: 0, status: 13 << 24 | 5, control: trb::EV_TRANSFER << 10 | 7 << 24 | 3 << 16 | 1 };
        assert_eq!((t.kind(), t.completion(), t.slot(), t.endpoint(), t.cycle()), (32, 13, 7, 3, true), "type in control 15:10, cycle in bit 0");
        assert_eq!(
            [trb::NORMAL, trb::SETUP, trb::DATA, trb::STATUS, trb::LINK, trb::ENABLE_SLOT, trb::DISABLE_SLOT, trb::ADDRESS_DEVICE, trb::CONFIGURE_ENDPOINT, trb::EVALUATE_CONTEXT],
            [1, 2, 3, 4, 6, 9, 10, 11, 12, 13],
            "the transfer and command TRB types"
        );
        assert_eq!([trb::RESET_ENDPOINT, trb::STOP_ENDPOINT, trb::SET_TR_DEQUEUE, trb::EV_TRANSFER, trb::EV_COMMAND, trb::EV_PORT], [14, 15, 16, 32, 33, 34]);

        // Slot context: route 19:0, speed 23:20, hub 26, entries 31:27; root port 23:16, ports
        // 31:24; translator slot 7:0, port 15:8, think time 17:16.
        let route = Route { root_port: 3, string: 0x21, depth: 2 };
        assert_eq!(slot_context(&route, UsbSpeed::Low, 3, None, Some((5, 2))), [0x21 | 2 << 20 | 3 << 27, 3 << 16, 5 | 2 << 8, 0], "a low-speed device behind a translator");
        let hub = HubDesc { ports: 4, tt_think_time: 2, power_on_ms: 100 };
        assert_eq!(slot_context(&Route::root(1), UsbSpeed::High, 3, Some(&hub), None), [3 << 20 | 1 << 26 | 3 << 27, 1 << 16 | 4 << 24, 2 << 16, 0], "a high-speed hub");
        assert_eq!(slot_context(&Route::root(1), UsbSpeed::Super, 3, Some(&hub), None)[2], 0, "only a high-speed hub has a think time");
        assert_eq!(slot_context(&Route::root(1), UsbSpeed::SuperPlus, 1, None, None)[0], 5 << 20 | 1 << 27);

        // Endpoint contexts: error count 2:1 = 3, type 5:3, packet size 31:16, then the ring.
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
        assert_eq!((at(link).param, at(link).kind(), at(link).control & TRB_TOGGLE, at(link).cycle()), (base, trb::LINK, TRB_TOGGLE, false), "the last entry links back, not yet handed over");
        assert_eq!(ring.dequeue_ptr(), base | 1, "an empty ring starts at its first entry in cycle 1");
        for i in 0..254 {
            assert_eq!(ring.push(Trb { param: i, status: 0, control: trb::NORMAL << 10 }), base + i * 16, "entries are filled in order");
        }
        assert!(at(base).cycle() && at(base + 253 * 16).cycle() && !at(base + 254 * 16).cycle() && !at(link).cycle(), "the first lap runs in cycle 1");
        assert_eq!(ring.push(Trb { param: 254, status: 0, control: trb::NORMAL << 10 }), base + 254 * 16);
        assert!(at(link).cycle() && at(link).control & TRB_TOGGLE != 0, "filling the lap hands the Link over, toggle set");
        assert_eq!(ring.dequeue_ptr(), base, "the second lap starts at the first entry in cycle 0");
        assert_eq!(ring.push(Trb { param: 0xAA, status: 0, control: trb::NORMAL << 10 | 1 }), base);
        assert_eq!((at(base).param, at(base).cycle(), at(base + 16).cycle()), (0xAA, false, true), "its entries carry cycle 0, whatever the caller's bit; the next is still last lap's");

        // A consumer that follows the cycle bit and the Link sees every entry once, in order,
        // over several laps.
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
                    assert_eq!(cursor, base, "the Link leads to the first entry");
                    continue;
                }
                assert_eq!((t.param, t.kind()), (next, trb::NORMAL), "entry {} in order", next);
                next += 1;
                cursor += 16;
            }
            assert_eq!(next, n + 1, "everything queued was seen by the consumer");
        }

        // The event ring: the producer here is the controller.
        let (seg, erst) = (dma.alloc(PAGE, false).unwrap(), dma.alloc(16, false).unwrap());
        let (seg_bus, erst_bus) = (seg.bus(), erst.bus());
        let mut events = EventRing::new(seg, erst);
        assert_eq!((mem.borrow().r64(erst_bus), mem.borrow().r32(erst_bus + 8)), (seg_bus, 256), "the segment table names one segment of 256 entries");
        assert_eq!((events.erst_bus(), events.erdp()), (erst_bus, seg_bus));
        assert_eq!(events.pop(), None, "an empty ring has no event");
        let (mut index, mut produced, mut cycle) = (0u64, 0u64, true);
        let mut consumed = 0u64;
        for round in 0..40 {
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
                assert_eq!((event.param, event.kind()), (consumed, trb::EV_PORT), "event {} in order (round {})", consumed, round);
                consumed += 1;
                assert_eq!(events.erdp(), seg_bus + consumed % 256 * 16, "the dequeue pointer follows, wrapping to the segment's start");
            }
            assert_eq!(consumed, produced, "every event written was taken, none twice: stale entries of the last lap are not events");
        }
        assert!(consumed > 3 * 256, "the ring wrapped several times");
    }

    #[test]
    fn xhci_portsc_write_never_clears_ped_or_changes() {
        let read = PORT_CCS | PORT_PED | PORT_PP | 0xF << 5 | 3 << 10 | 2 << 14 | PORT_CSC | PORT_PRC | 1 << 25;
        let kept = PORT_PP | 2 << 14 | 1 << 25;
        assert_eq!(portsc_write(read, 0, 0), kept, "only power, the indicator and the wake enables are handed back");
        assert_eq!(portsc_write(read, PORT_PR, 0), kept | PORT_PR, "a reset sets PR and nothing else");
        assert_eq!(portsc_write(read, 0, PORT_CSC), kept | PORT_CSC, "only the change bit asked for is cleared");
        assert_eq!(portsc_write(read, 0, PORT_PED | PORT_PR | PORT_WPR | PORT_PRC), kept | PORT_PRC, "the clear mask carries nothing but change bits");
        assert_eq!(portsc_write(0, PORT_PP, 0), PORT_PP, "powering a port");
        assert_eq!(portsc_write(read, PORT_WPR, 0), kept | PORT_WPR);
        // Whatever a port reads as, writing it back with nothing asked acts on nothing: PED
        // (disable), a change bit (clear), PR and WPR (reset), the link state and its strobe.
        let acting = PORT_PED | PORT_PR | 0xF << 5 | 1 << 16 | PORT_CHANGES | PORT_WPR;
        let mut x = 0x9E37_79B9u32;
        for _ in 0..10_000 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            assert_eq!(portsc_write(x, 0, 0) & acting, 0, "a write-back of {:#x} acts on the port", x);
            assert_eq!(portsc_write(x, 0, 0) & PORT_PP, x & PORT_PP, "power stays as it was");
            assert_eq!(portsc_write(x, 0, x) & acting, x & PORT_CHANGES, "clearing what was read clears exactly its change bits");
        }
    }

    #[test]
    fn xhci_legacy_handoff_waits_then_forces_and_disables_smi() {
        let state = |rig: &Rig| {
            let hc = rig.hc.borrow();
            (hc.legsup & LEGACY_BIOS_OWNED != 0, hc.legsup & LEGACY_OS_OWNED != 0, hc.legctl)
        };
        // The firmware lets go 300 ms after it is asked: the handoff waits for it.
        let rig = Rig::new(2, 2, false, 0);
        rig.hc.borrow_mut().bios_release = Some(300 * MS);
        let t0 = rig.clock.now_ns();
        assert!(legacy_handoff(&rig.mmio(), M_XECP, &rig.clock), "a firmware that lets go is a clean handoff");
        let waited = rig.clock.now_ns() - t0;
        assert!((300 * MS..310 * MS).contains(&waited), "it waited {} ns for the firmware", waited);
        assert_eq!(state(&rig), (false, true, 1 << 1), "OS-owned, every SMI enable off, the event bits cleared, the other bits kept");

        // The firmware never lets go: after 1 s the bit is cleared for it.
        let rig = Rig::new(2, 2, false, 0);
        rig.hc.borrow_mut().bios_release = None;
        let t0 = rig.clock.now_ns();
        assert!(!legacy_handoff(&rig.mmio(), M_XECP, &rig.clock), "a forced handoff says so");
        let waited = rig.clock.now_ns() - t0;
        assert!((1000 * MS..1010 * MS).contains(&waited), "it waited {} ns before forcing", waited);
        assert_eq!(state(&rig), (false, true, 1 << 1), "forced: BIOS-owned cleared, OS-owned set, SMIs off");

        // The firmware does not own it: no wait, and the SMIs still go off.
        let rig = Rig::new(2, 2, false, 0);
        rig.hc.borrow_mut().legsup &= !LEGACY_BIOS_OWNED;
        let t0 = rig.clock.now_ns();
        assert!(legacy_handoff(&rig.mmio(), M_XECP, &rig.clock));
        assert_eq!((rig.clock.now_ns() - t0, state(&rig)), (0, (false, true, 1 << 1)), "nothing to wait for");

        // No such capability in the list: nothing is written.
        let rig = Rig::new(2, 2, false, 0);
        let before = state(&rig);
        assert!(legacy_handoff(&rig.mmio(), M_XECP + 0x10, &rig.clock) && legacy_handoff(&rig.mmio(), 0, &rig.clock));
        assert_eq!(state(&rig), before, "a controller without the capability is left alone");

        // The protocol capabilities behind it in the same list.
        let mut found = Vec::new();
        protocol_ports(&rig.mmio(), M_XECP, |major, first, count| found.push((major, first, count)));
        assert_eq!(found, [(2, 1, 2), (3, 3, 2)], "USB 2 on ports 1 and 2, USB 3 on ports 3 and 4");
        rig.no_faults();
    }

    #[test]
    fn xhci_route_string_five_tiers_and_tt_fields() {
        let root = Route::root(7);
        assert_eq!((root.root_port, root.string, root.depth), (7, 0, 0), "a device on a root port has an empty route");
        let t1 = root.child(3).unwrap();
        let t2 = t1.child(1).unwrap();
        let t3 = t2.child(15).unwrap();
        let t4 = t3.child(2).unwrap();
        let t5 = t4.child(4).unwrap();
        assert_eq!([t1.string, t2.string, t3.string, t4.string, t5.string], [0x3, 0x13, 0xF13, 0x2F13, 0x4_2F13], "four bits per hub, the hub on the root port lowest");
        assert_eq!([t1.depth, t5.depth, t5.root_port], [1, 5, 7]);
        assert_eq!(t5.child(1), None, "a sixth tier has no route");
        assert_eq!(root.child(0), None, "hub ports are numbered from 1");
        assert_eq!(t1.child(200).unwrap().string, 0xF3, "a port above 15 is written as 15");

        assert!(root.covers(&root) && root.covers(&t5) && t2.covers(&t2) && t2.covers(&t3) && t2.covers(&t5), "a route covers itself and what hangs below");
        assert!(!t2.covers(&t1) && !t3.covers(&t2), "but not what is above it");
        assert!(!t1.child(2).unwrap().covers(&t2) && !Route::root(6).covers(&t1), "nor a sibling, nor another root port");
        assert!(!Route::root(7).child(1).unwrap().covers(&t2), "port 1 of the first hub is not port 3's subtree");

        // The slot context of the deepest device: the route string is 20 bits, the translator
        // is named by the high-speed hub's slot and port.
        let ctx = slot_context(&t5, UsbSpeed::Low, 1, None, Some((9, 4)));
        assert_eq!(ctx, [0x4_2F13 | 2 << 20 | 1 << 27, 7 << 16, 9 | 4 << 8, 0]);
        assert_eq!((ctx[2] & 0xFF, ctx[2] >> 8 & 0xFF), (9, 4), "translator hub slot in bits 7:0, its port in 15:8");
        assert_eq!(slot_context(&t1, UsbSpeed::High, 1, None, None)[2], 0, "a high-speed device names no translator");
        assert_eq!(slot_context(&t1, UsbSpeed::Full, 1, None, Some((255, 15)))[2], 0x0FFF, "the fields are a byte each");
        assert_eq!(slot_context(&t5, UsbSpeed::Super, 31, None, None)[0] >> 27, 31, "context entries in bits 31:27");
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
        rig.hc.borrow_mut().devs[hub_mouse].refuse.push((0x21, 0x0A)); // this mouse stalls SET_IDLE
        rig.plug(1, kbd);
        rig.plug(2, hub);
        rig.plug_hub(hub, 1, hub_kbd);
        rig.plug_hub(hub, 2, hub_mouse);
        rig.plug_hub(hub, 4, old_hub);
        rig.plug_hub(old_hub, 3, deep_kbd);
        rig.plug(3, disk);

        // start: the handoff, the reset, and what the controller was programmed with.
        let mut ctl = rig.start();
        {
            let hc = rig.hc.borrow();
            let m = rig.mem.borrow();
            assert_eq!((hc.hc_resets, hc.usbcmd, hc.usbsts & STS_HCH), (1, CMD_RUN | CMD_INTE, 0), "reset once, then running with interrupts on");
            assert_eq!((hc.legsup & (LEGACY_BIOS_OWNED | LEGACY_OS_OWNED), hc.legctl & LEGACY_SMI_ENABLES), (LEGACY_OS_OWNED, 0), "taken from the firmware first");
            assert_eq!((hc.config & 0xFF, ctl.slots(), ctl.root_ports()), (16, 16, 6), "every slot the controller has, up to the driver's table");
            assert_eq!((hc.imod, hc.iman & IMAN_IE, hc.erstsz), (4000, IMAN_IE, 1), "one interrupt a millisecond at most, one event ring segment");
            assert_eq!((m.r64(hc.erstba), m.r32(hc.erstba + 8), hc.erdp & !0xF), (m.r64(hc.erstba), 256, m.r64(hc.erstba)), "the dequeue pointer starts at the segment");
            assert_eq!((hc.cmd_at % 4096, hc.cmd_cycle), (0, true), "the command ring in cycle 1");
            let pads = m.r64(hc.dcbaap);
            let pages: Vec<u64> = (0..3).map(|i| m.r64(pads + 8 * i)).collect();
            assert!(pages.iter().all(|&p| p % 4096 == 0 && m.at(p, PAGE) > 0) && pages[0] != pages[1] && pages[1] != pages[2], "entry 0 of the context array lists 3 scratchpad pages");
            assert!(hc.ports.iter().all(|p| p.sc & PORT_PP != 0), "every port powered");
        }
        assert!(notes(&mut ctl).is_empty() && rig.live() > 0);

        // Enumeration: nothing happened in start, everything in pump.
        assert_eq!(rig.run(&mut ctl), [], "bringing devices up makes no input event");
        rig.no_faults();
        assert_eq!(ctl.summary(), Summary { devices: 7, hubs: 2, keyboards: 3, mice: 1, hub_children: 4 }, "a keyboard and a disk on root ports; a hub with a keyboard, a mouse and an old hub; a keyboard behind that");
        let hub_slot = rig.slot_of(hub);
        let tt = move |port: u32| u32::from(hub_slot) | port << 8;
        for (d, root, route, speed, tt, what) in [
            (kbd, 1, 0x0, 2, 0, "the root keyboard: low speed, no translator"),
            (hub, 2, 0x0, 3, 0, "the hub: high speed"),
            (hub_kbd, 2, 0x1, 2, tt(1), "the hub's keyboard: port 1, through the hub's translator"),
            (hub_mouse, 2, 0x2, 1, tt(2), "the hub's mouse: full speed on port 2"),
            (old_hub, 2, 0x4, 1, tt(4), "the full-speed hub on port 4"),
            (deep_kbd, 2, 0x34, 2, tt(4), "the keyboard behind it: two tiers, the translator still the high-speed hub's port 4"),
            (disk, 3, 0x0, 3, 0, "the disk"),
        ] {
            let line = format!("address slot={} root={} route={:#x} speed={} tt={:#06x}", rig.slot_of(d), root, route, speed, tt);
            assert!(rig.logged(&line), "{}: no `{}` in {:?}", what, line, rig.hc.borrow().log);
        }
        assert!(rig.logged(&format!("hub slot={} ports=4 ttt=1", hub_slot)), "the high-speed hub's slot carries its ports and think time");
        assert!(rig.logged(&format!("hub slot={} ports=4 ttt=0", rig.slot_of(old_hub))), "a full-speed hub has no think time");
        assert!(rig.logged(&format!("evaluate slot={} packet=64", rig.slot_of(hub_mouse))), "a full-speed endpoint 0 of 64 bytes is evaluated");
        assert_eq!(rig.count("evaluate "), 2, "only the two full-speed devices needed it");
        assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=6 packet=8", rig.slot_of(kbd))), "a 10 ms low-speed endpoint: 2^6 * 125 us");
        assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=6 packet=4", rig.slot_of(hub_mouse))));
        assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=11 packet=2", hub_slot)), "the hub's status endpoint: bInterval 12 at high speed");
        assert_eq!(rig.count(&format!("endpoint slot={} ", rig.slot_of(disk))), 0, "the disk is addressed and left alone");
        assert!(rig.logged(&format!("reset-endpoint slot={} dci=1", rig.slot_of(hub_mouse))), "the stalled SET_IDLE left endpoint 0 usable");
        {
            let hc = rig.hc.borrow();
            for d in [kbd, hub_kbd, deep_kbd] {
                assert!(hc.devs[d].boot && hc.devs[d].idle && hc.devs[d].configured == 1, "keyboard {}: configured, boot protocol, idle set", d);
            }
            assert!(hc.devs[hub_mouse].boot && !hc.devs[hub_mouse].idle, "the mouse took SET_PROTOCOL and refused SET_IDLE");
            assert_eq!((hc.devs[disk].configured, hc.devs[hub].depth), (1, None), "the disk is configured; a USB 2 hub is told no depth");
            assert!(hc.devs[hub].ports.iter().chain(&hc.devs[old_hub].ports).all(|p| p.powered), "every hub port powered");
            assert_eq!([hc.ports[0].resets, hc.ports[1].resets, hc.ports[2].resets, hc.ports[3].resets], [1, 1, 1, 0], "one reset per connected root port");
            assert_eq!((hc.devs[hub].port_resets, hc.devs[old_hub].port_resets), (3, 1), "and one per connected hub port");
        }
        let seen = notes(&mut ctl);
        assert_eq!(seen.iter().filter(|n| matches!(n, Note::Addressed { .. })).count(), 7);
        assert!(seen.contains(&Note::Hub { slot: hub_slot, ports: 4, usb3: false }) && seen.contains(&Note::Keyboard { slot: rig.slot_of(deep_kbd), interface: 0 }));
        assert!(seen.contains(&Note::Mouse { slot: rig.slot_of(hub_mouse), interface: 0 }) && !seen.iter().any(|n| matches!(n, Note::Failed { .. })), "{:?}", seen);

        // Events, from the root port and from both hub tiers.
        rig.report(kbd, &A_DOWN);
        assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN], "A down on the root keyboard");
        rig.report(kbd, &ALL_UP);
        assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN], "and up");
        rig.report(hub_mouse, &[1, 10, 5, 0]);
        assert_eq!(rig.run(&mut ctl), [key(0x110, 1), rel(REL_X, 10), rel(REL_Y, 5), SYN], "the hub's mouse: left button and motion");
        rig.report(hub_mouse, &[0, 0, 0, 0]);
        assert_eq!(rig.run(&mut ctl), [key(0x110, 0), SYN]);
        rig.report(deep_kbd, &[0x02, 0, 0x28, 0, 0, 0, 0, 0]);
        assert_eq!(rig.run(&mut ctl), [key(42, 1), key(28, 1), SYN], "Shift+Enter two hubs down");
        rig.report(hub_kbd, &B_DOWN);
        rig.report(hub_kbd, &ALL_UP);
        rig.report(deep_kbd, &ALL_UP);
        assert_eq!(rig.run(&mut ctl), [key(48, 1), SYN, key(42, 0), key(28, 0), SYN, key(48, 0), SYN], "a device's reports in its order; across devices, in the order their transfers completed");

        // Back-pressure: no room for a whole report leaves it in its buffer, its transfer not
        // queued again, so the keyboard keeps the next one.
        ctl.set_input_room(MAX_REPORT_EVENTS - 1);
        rig.report(kbd, &A_DOWN);
        rig.report(kbd, &ALL_UP);
        assert_eq!(rig.run(&mut ctl), [], "nothing comes out without room");
        assert!(ctl.input_starved(), "and the controller says it holds something back");
        assert_eq!(rig.hc.borrow().devs[kbd].reports.len(), 1, "the second report is still in the keyboard");
        ctl.set_input_room(MAX_REPORT_EVENTS + 1);
        assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN], "room for one report lets one through: each event counts");
        assert!(ctl.input_starved());
        ctl.set_input_room(256);
        assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN], "nothing was dropped and nothing came twice");
        assert!(!ctl.input_starved() && rig.hc.borrow().devs[kbd].reports.is_empty());

        // Hot plug, on a root port and on a hub port.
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
        assert!(quiet && ctl.is_quiet() && !ctl.is_running(), "the controller confirms its halt");
        ctl.free(&mut rig.dma, quiet);
        assert_eq!((rig.live(), rig.hc.borrow().hc_resets, rig.hc.borrow().usbsts & STS_HCH), (0, 2, STS_HCH), "halted and reset, the controller gives everything back");
    }

    #[test]
    fn xhci_mock_usb3_hub_sets_depth_and_enumerates_child() {
        // Ports 1 and 2 are USB 2, ports 3 to 5 USB 3; 32-byte contexts.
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
            assert_eq!((hc.devs[hub].depth, hc.devs[inner].depth), (Some(0), Some(1)), "SET_HUB_DEPTH: 0 on the root port, 1 behind one hub");
            assert_eq!((hc.ports[2].resets, hc.ports[2].warm_resets, hc.devs[hub].port_resets, hc.devs[inner].port_resets), (0, 0, 0, 0), "a trained SuperSpeed link is not reset");
            assert!(hc.devs[kbd].boot && hc.devs[kbd].idle && hc.devs[mouse].boot);
        }
        for (d, route, what) in [(hub, 0x0, "the hub on root port 3"), (inner, 0x2, "the hub on its port 2"), (kbd, 0x12, "the keyboard on that hub's port 1"), (mouse, 0x4, "the mouse on port 4")] {
            let line = format!("address slot={} root=3 route={:#x} speed=4 tt=0x0000", rig.slot_of(d), route);
            assert!(rig.logged(&line), "{}: no `{}` in {:?}", what, line, rig.hc.borrow().log);
        }
        assert!(rig.logged(&format!("hub slot={} ports=4 ttt=0", rig.slot_of(hub))) && rig.logged(&format!("hub slot={} ports=2 ttt=0", rig.slot_of(inner))), "USB 3 hubs: ports, no think time");
        assert!(rig.logged(&format!("endpoint slot={} dci=3 interval=3 packet=8", rig.slot_of(kbd))), "bInterval 4 at SuperSpeed");
        assert_eq!(rig.count("evaluate "), 0, "endpoint 0 is 512 bytes at SuperSpeed from the start");
        assert!(notes(&mut ctl).contains(&Note::Hub { slot: rig.slot_of(hub), ports: 4, usb3: true }));

        rig.report(kbd, &A_DOWN);
        rig.report(mouse, &[0, 3, 0xFD, 0]);
        assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN, rel(REL_X, 3), rel(REL_Y, -3), SYN], "events from two tiers of USB 3 hubs");

        // A USB 3 root port whose link came up inactive gets a warm reset, nothing else does.
        let stuck = rig.dev(Kind::Keyboard, UsbSpeed::Super);
        rig.hc.borrow_mut().ports[3].failed_link = true;
        rig.plug(4, stuck);
        assert_eq!(rig.run(&mut ctl), []);
        assert_eq!((rig.hc.borrow().ports[3].warm_resets, rig.hc.borrow().ports[3].resets, ctl.summary().keyboards), (1, 0, 2), "one warm reset brought it up");
        rig.report(stuck, &B_DOWN);
        assert_eq!(rig.run(&mut ctl), [key(48, 1), SYN]);

        // The inner hub goes: its keyboard with it, the held key released.
        rig.unplug_hub(hub, 2);
        assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN], "A was down on the keyboard behind the hub that went");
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
        assert_eq!(full - idle, 3 * 4, "per device: its context, its endpoint 0 ring, and a ring and a buffer for its interrupt endpoint");
        let slot = rig.slot_of(kbd);
        notes(&mut ctl);

        // A stall: the endpoint is reset, the halt cleared on the device, the ring moved on,
        // and the transfer queued again. The report the stall delayed then arrives.
        rig.hc.borrow_mut().devs[kbd].stall_in = 1;
        rig.report(kbd, &A_DOWN);
        assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN], "the report comes through after the recovery");
        assert!(rig.logged(&format!("reset-endpoint slot={} dci=3", slot)) && rig.logged(&format!("set-dequeue slot={} dci=3", slot)), "Reset Endpoint, then Set TR Dequeue Pointer");
        assert_eq!(rig.hc.borrow().devs[kbd].halt_clears, 1, "CLEAR_FEATURE(ENDPOINT_HALT) reached the device");
        assert_eq!(notes(&mut ctl), [Note::EndpointReset { slot, dci: 3, code: CC_STALL }]);

        // A transaction error: the same, without the request to the device.
        rig.hc.borrow_mut().devs[kbd].error_in = 1;
        rig.report(kbd, &ALL_UP);
        assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN]);
        assert_eq!((rig.hc.borrow().devs[kbd].halt_clears, rig.count(&format!("reset-endpoint slot={} dci=3", slot))), (1, 2));

        // Errors in a row: three are retried at once, then one every 250 ms, and the report
        // still arrives. The driver never spins on a broken endpoint and never gives it up.
        rig.hc.borrow_mut().devs[kbd].error_in = 6;
        rig.report(kbd, &B_DOWN);
        assert_eq!(rig.run(&mut ctl), [], "still failing");
        assert_eq!(rig.count(&format!("reset-endpoint slot={} dci=3", slot)), 2 + 3, "three quick retries, then it waits");
        let mut rounds = 0;
        let events = loop {
            rig.pass(RETRY_NS);
            let events = rig.run(&mut ctl);
            rounds += 1;
            if !events.is_empty() || rounds == 10 {
                break events;
            }
        };
        assert_eq!((events, rounds), (vec![key(48, 1), SYN], 3), "one retry per 250 ms until the endpoint works again");
        rig.report(kbd, &ALL_UP);
        assert_eq!(rig.run(&mut ctl), [key(48, 0), SYN]);
        rig.no_faults();
        notes(&mut ctl);

        // A disconnect with a key down: the key is released, the slot disabled, the memory back.
        rig.report(kbd, &A_DOWN);
        assert_eq!(rig.run(&mut ctl), [key(30, 1), SYN]);
        rig.unplug(1);
        assert_eq!(rig.run(&mut ctl), [key(30, 0), SYN], "the key the keyboard held is released");
        assert_eq!((rig.live(), rig.slots_in_use(), ctl.summary().keyboards), (full - 4, 2, 0), "its four buffers and its slot are free");
        assert!(rig.logged(&format!("disable slot={}", slot)) && notes(&mut ctl).contains(&Note::Gone { slot }));

        // Plugged again it works again, in the memory it had. Unplugged with a key down while
        // the sink is full: the memory still goes back at once, the release waits for room.
        rig.plug(1, kbd);
        assert_eq!(rig.run(&mut ctl), []);
        assert_eq!((rig.live(), ctl.summary().keyboards), (full, 1));
        rig.report(kbd, &[0x01, 0, 0x04, 0, 0, 0, 0, 0]);
        assert_eq!(rig.run(&mut ctl), [key(29, 1), key(30, 1), SYN]);
        ctl.set_input_room(1);
        rig.unplug(1);
        assert_eq!(rig.run(&mut ctl), [], "no room for the releases");
        assert!(ctl.input_starved() && rig.live() == full - 4, "the device is gone all the same");
        ctl.set_input_room(256);
        assert_eq!(rig.run(&mut ctl), [key(29, 0), key(30, 0), SYN], "both keys are released once there is room");
        assert!(!ctl.input_starved());

        // A hub goes with what hangs on it.
        rig.report(mouse, &[1, 0, 0, 0]);
        assert_eq!(rig.run(&mut ctl), [key(0x110, 1), SYN]);
        rig.unplug(2);
        assert_eq!(rig.run(&mut ctl), [key(0x110, 0), SYN], "the button held on the hub's mouse is released");
        assert_eq!((rig.live(), rig.slots_in_use(), ctl.summary()), (idle, 0, Summary::default()), "hub and mouse are gone without a buffer or a slot left");
        notes(&mut ctl);

        // A device that fails its bring-up leaves nothing behind either.
        let broken = rig.dev(Kind::Keyboard, UsbSpeed::Low);
        rig.hc.borrow_mut().devs[broken].refuse.push((0x80, 6));
        rig.plug(3, broken);
        assert_eq!(rig.run(&mut ctl), []);
        assert_eq!((rig.live(), rig.slots_in_use(), rig.hc.borrow().ports[2].resets), (idle, 0, 2), "tried twice, then left alone with nothing held");
        assert_eq!(notes(&mut ctl), [Note::Failed { route: Route::root(3), step: Step::DeviceDescriptor, fault: Fault::Stall }]);
        rig.unplug(3);
        assert_eq!(rig.run(&mut ctl), []);

        // Nor does running out of memory half way: three buffers are granted, the fourth is not.
        let second = rig.dev(Kind::Keyboard, UsbSpeed::Low);
        rig.mem.borrow_mut().budget = Some(3);
        rig.plug(4, second);
        assert_eq!(rig.run(&mut ctl), []);
        assert_eq!((rig.live(), rig.slots_in_use()), (idle, 0), "the three buffers and the slot went back");
        let seen = notes(&mut ctl);
        assert!(seen.contains(&Note::Failed { route: Route::root(4), step: Step::Endpoints, fault: Fault::Memory }), "{:?}", seen);
        rig.mem.borrow_mut().budget = None;
        rig.unplug(4);
        rig.run(&mut ctl);
        rig.plug(4, second);
        assert_eq!(rig.run(&mut ctl), []);
        assert_eq!((rig.live(), ctl.summary().keyboards), (idle + 4, 1), "with memory it comes up");
        rig.no_faults();

        // A controller that stops answering commands is halted and reset before the memory of
        // the slot it would not disable is given back.
        rig.hc.borrow_mut().mute = true;
        rig.unplug(4);
        assert_eq!(rig.run(&mut ctl), []);
        assert!(!ctl.is_running(), "the controller is given up");
        assert_eq!((rig.hc.borrow().hc_resets, rig.hc.borrow().usbcmd & CMD_RUN, rig.live()), (2, 0, idle), "halted and reset, so the slot's memory is ours again");
        assert!(notes(&mut ctl).iter().any(|n| matches!(n, Note::Stopped { .. })), "and says so");
        assert!(!ctl.pump(&mut rig.dma, &rig.clock, &mut |_| panic!("a stopped controller has no events")));
        rig.no_faults();
        assert!(ctl.is_quiet(), "the halt was confirmed");
        ctl.free(&mut rig.dma, true);
        assert_eq!(rig.live(), 0, "everything the driver ever allocated was given back");
    }

    /// A controller with a keyboard on root port 1 and a mouse on root port 2, Ctrl+A and
    /// the left button held down.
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
        assert_eq!(rig.run(&mut ctl), [key(29, 1), key(30, 1), SYN, key(0x110, 1), SYN], "Ctrl+A and the left button go down");
        notes(&mut ctl);
        (rig, ctl, kbd, mouse)
    }

    #[test]
    fn xhci_stop_releases_held_keys() {
        // The controller reports a host system error with keys held: it is stopped, and
        // everything that was down comes up, also when the sink has little room.
        let (mut rig, mut ctl, _, _) = rig_with_held_keys();
        let full = rig.live();
        rig.hc.borrow_mut().usbsts |= STS_HSE;
        ctl.set_input_room(2);
        assert_eq!(rig.run(&mut ctl), [key(29, 0), SYN], "room for one release and its SYN");
        assert!(!ctl.is_running() && ctl.is_quiet(), "the controller was stopped, and confirmed it");
        assert!(ctl.owes_releases() && ctl.input_starved(), "two releases are still owed and the driver says it waits for room");
        assert!(notes(&mut ctl).iter().any(|n| matches!(n, Note::Stopped { status } if status & STS_HSE != 0)), "it says why it stopped");
        assert_eq!(rig.run(&mut ctl), [], "without room nothing comes out, and the pump comes to rest");
        assert!(ctl.owes_releases(), "nothing was dropped either");
        ctl.set_input_room(1);
        assert_eq!(rig.run(&mut ctl), [], "one event is no room for a release and its SYN");
        ctl.set_input_room(256);
        assert_eq!(rig.run(&mut ctl), [key(30, 0), key(0x110, 0), SYN], "with room the stopped controller hands out the rest");
        assert!(!ctl.owes_releases() && !ctl.input_starved());
        assert_eq!(rig.run(&mut ctl), [], "and nothing comes twice");
        assert_eq!(rig.live(), full, "a stopped controller keeps its memory until `free`");
        rig.no_faults();
        ctl.free(&mut rig.dma, true);
        assert_eq!(rig.live(), 0, "everything was given back");

        // The caller halts it (a shutdown): the same releases are owed.
        let (mut rig, mut ctl, _, _) = rig_with_held_keys();
        assert!(ctl.halt(&rig.clock), "the halt is confirmed");
        assert_eq!(rig.run(&mut ctl), [key(29, 0), key(30, 0), key(0x110, 0), SYN], "a halt from outside releases what was held");
        ctl.free(&mut rig.dma, true);
        assert_eq!(rig.live(), 0);
    }

    #[test]
    fn xhci_stuck_reset_keeps_dma_until_device_is_cut_off() {
        // The controller answers no command and its reset never completes: the driver gives
        // it up, but it may still write the memory it was given.
        let stuck = || {
            let (mut rig, mut ctl, _, _) = rig_with_held_keys();
            let full = rig.live();
            {
                let mut hc = rig.hc.borrow_mut();
                hc.mute = true;
                hc.stuck_reset = true;
            }
            rig.unplug(1);
            assert_eq!(rig.run(&mut ctl), [key(29, 0), key(30, 0), SYN, key(0x110, 0), SYN], "what was held is released all the same: the keyboard's keys while its slot is given up, the mouse's button once the controller is");
            assert!(!ctl.is_running() && !ctl.is_quiet(), "the controller is given up, and did not confirm its halt");
            assert_eq!(rig.hc.borrow().hc_resets, 1, "no reset completed after the one at start");
            assert_eq!(rig.live(), full, "the unplugged keyboard's slot keeps its context and rings: the controller may still write them");
            assert!(!ctl.halt(&rig.clock) && !ctl.is_quiet(), "another halt is not confirmed either");
            (rig, ctl, full)
        };
        // Nobody vouches for the device: nothing goes back to the allocator.
        let (mut rig, ctl, full) = stuck();
        ctl.free(&mut rig.dma, false);
        assert_eq!(rig.live(), full, "not one buffer of a controller that may still run was freed");
        // The caller cut the device off (bus mastering): now the memory is ours.
        let (mut rig, ctl, _) = stuck();
        ctl.free(&mut rig.dma, true);
        assert_eq!(rig.live(), 0, "cut off from memory, the controller's buffers all go back");
    }
}
