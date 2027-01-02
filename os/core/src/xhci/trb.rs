//! xHCI register offsets, TRB constants, rings, route strings, and Slot/Endpoint context builders.
//!
//! Pure register/descriptor bit-level structures over `drv::DmaMem`: zero allocations, `#![no_std]`.

use crate::drv::DmaMem;
use crate::usb::{EndpointDesc, HubDesc, SsEpCompanionDesc, TransferType, UsbSpeed};

// --- registers -----------------------------------------------------------------------------------

pub(crate) const CAP_CAPLENGTH: u32 = 0x00;
pub(crate) const CAP_HCSPARAMS1: u32 = 0x04;
pub(crate) const CAP_HCSPARAMS2: u32 = 0x08;
pub(crate) const CAP_HCCPARAMS1: u32 = 0x10;
pub(crate) const CAP_DBOFF: u32 = 0x14;
pub(crate) const CAP_RTSOFF: u32 = 0x18;

pub(crate) const OP_USBCMD: u32 = 0x00;
pub(crate) const OP_USBSTS: u32 = 0x04;
pub(crate) const OP_PAGESIZE: u32 = 0x08;
pub(crate) const OP_CRCR: u32 = 0x18;
pub(crate) const OP_DCBAAP: u32 = 0x30;
pub(crate) const OP_CONFIG: u32 = 0x38;
pub(crate) const OP_PORTSC: u32 = 0x400;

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
pub(crate) const PORT_LINK_SHIFT: u32 = 5;
pub(crate) const PORT_SPEED_SHIFT: u32 = 10;
/// What a write must hand back as read: port power, the indicator, the wake enables.
const PORT_KEEP: u32 = PORT_PP | 3 << 14 | 7 << 25;

/// Microframe index register in the runtime registers (bits 13:0, 125 us ticks).
pub const RT_MFINDEX: u32 = 0x00;
/// Interrupter 0 in the runtime registers.
pub(crate) const RT_IR0: u32 = 0x20;
pub(crate) const IR_IMAN: u32 = 0x00;
pub(crate) const IR_IMOD: u32 = 0x04;
pub(crate) const IR_ERSTSZ: u32 = 0x08;
pub(crate) const IR_ERSTBA: u32 = 0x10;
pub(crate) const IR_ERDP: u32 = 0x18;
pub(crate) const IMAN_IP: u32 = 1 << 0;
pub(crate) const IMAN_IE: u32 = 1 << 1;
pub(crate) const ERDP_EHB: u64 = 1 << 3;
/// Interrupts at most every millisecond, in the register's 250 ns units.
pub(crate) const IMOD_1MS: u32 = 4000;

pub(crate) const EXT_CAP_LEGACY: u32 = 1;
pub(crate) const EXT_CAP_PROTOCOL: u32 = 2;
pub(crate) const LEGACY_BIOS_OWNED: u32 = 1 << 16;
pub(crate) const LEGACY_OS_OWNED: u32 = 1 << 24;
/// The legacy control register's SMI enables (USB, host system error, OS ownership, PCI
/// command, BAR) and its three write-1-to-clear event bits.
pub(crate) const LEGACY_SMI_ENABLES: u32 = 1 << 0 | 1 << 4 | 1 << 13 | 1 << 14 | 1 << 15;
pub(crate) const LEGACY_SMI_EVENTS: u32 = 7 << 29;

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
pub(crate) const TRB_BYTES: usize = 16;
pub(crate) const PAGE: usize = 4096;

pub const TRB_CYCLE: u32 = 1 << 0;
/// On a Link: the ring's cycle bit flips here.
pub const TRB_TOGGLE: u32 = 1 << 1;
pub const TRB_ISP: u32 = 1 << 2;
pub const TRB_CHAIN: u32 = 1 << 4;
pub const TRB_IOC: u32 = 1 << 5;
pub const TRB_IDT: u32 = 1 << 6;
pub const TRB_DIR_IN: u32 = 1 << 16;
/// Isoch TRB: Start Isoch ASAP (ignore Frame ID).
pub const TRB_SIA: u32 = 1 << 31;

pub const CC_SUCCESS: u8 = 1;
pub const CC_DATA_BUFFER: u8 = 2;
pub const CC_BABBLE: u8 = 3;
pub const CC_TRANSACTION: u8 = 4;
pub const CC_TRB: u8 = 5;
pub const CC_STALL: u8 = 6;
pub const CC_NO_SLOTS: u8 = 9;
pub const CC_SLOT_NOT_ENABLED: u8 = 11;
pub const CC_SHORT_PACKET: u8 = 13;
pub const CC_RING_UNDERRUN: u8 = 14;
pub const CC_RING_OVERRUN: u8 = 15;
pub const CC_PARAMETER_ERROR: u8 = 17;
pub const CC_CONTEXT_STATE: u8 = 19;
pub const CC_MISSED_SERVICE: u8 = 23;
pub const CC_ISOCH_OVERRUN: u8 = 31;

pub const EP_ISOCH_OUT: u32 = 1;
pub const EP_BULK_OUT: u32 = 2;
pub const EP_INTERRUPT_OUT: u32 = 3;
pub const EP_CONTROL: u32 = 4;
pub const EP_ISOCH_IN: u32 = 5;
pub const EP_BULK_IN: u32 = 6;
pub const EP_INTERRUPT_IN: u32 = 7;

// TRB type codes (exposed directly under `makepad_os_core::xhci::trb::*`).
pub const NORMAL: u32 = 1;
pub const SETUP: u32 = 2;
pub const DATA: u32 = 3;
pub const STATUS: u32 = 4;
pub const ISOCH: u32 = 5;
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

    /// The control word comes first: its cycle bit says whether the rest is written yet.
    pub(crate) fn read(buf: &impl DmaMem, index: usize) -> Self {
        let at = index * TRB_BYTES;
        let control = buf.r32(at + 12);
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        Self { param: buf.r64(at), status: buf.r32(at + 8), control }
    }

    /// The control word goes last: it carries the cycle bit that hands the entry over.
    pub(crate) fn write(&self, buf: &impl DmaMem, index: usize) {
        let at = index * TRB_BYTES;
        buf.w64(at, self.param);
        buf.w32(at + 8, self.status);
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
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
        Trb { param: buf.bus(), status: 0, control: LINK << 10 | TRB_TOGGLE }.write(&buf, RING_TRBS - 1);
        Self { buf, enqueue: 0, cycle: true }
    }

    /// Empty again, for a controller that was reset and holds no address of it.
    pub(crate) fn rewind(&mut self) {
        for at in (0..(RING_TRBS - 1) * TRB_BYTES).step_by(8) {
            self.buf.w64(at, 0);
        }
        self.buf.w32((RING_TRBS - 1) * TRB_BYTES + 12, LINK << 10 | TRB_TOGGLE);
        (self.enqueue, self.cycle) = (0, true);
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
            self.buf.w32((RING_TRBS - 1) * TRB_BYTES + 12, LINK << 10 | TRB_TOGGLE | u32::from(self.cycle));
            self.enqueue = 0;
            self.cycle = !self.cycle;
        }
        self.buf.bus() + (at * TRB_BYTES) as u64
    }

    pub(crate) fn enqueue_index(&self) -> u16 {
        self.enqueue
    }

    pub(crate) fn trb_bus(&self, index: usize) -> u64 {
        self.buf.bus() + (index * TRB_BYTES) as u64
    }

    pub(crate) fn read_trb(&self, index: usize) -> Trb {
        Trb::read(&self.buf, index)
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

    /// Empty again, for a controller that was reset and holds no address of it.
    pub(crate) fn rewind(&mut self) {
        for at in (0..RING_TRBS * TRB_BYTES).step_by(8) {
            self.seg.w64(at, 0);
        }
        (self.dequeue, self.cycle) = (0, true);
    }

    /// The next event, if the controller has written one.
    pub fn pop(&mut self) -> Option<Trb> {
        let at = usize::from(self.dequeue) * TRB_BYTES;
        let control = self.seg.r32(at + 12);
        if (control & TRB_CYCLE != 0) != self.cycle {
            return None;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let event = Trb { param: self.seg.r64(at), status: self.seg.r32(at + 8), control };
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

    pub(crate) fn into_bufs(self) -> (B, B) {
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

/// Unified xHCI Endpoint Context builder for all six non-zero transfer types (Control, Bulk OUT/IN,
/// Interrupt OUT/IN, Isoch OUT/IN) across all five USB speeds (LS, FS, HS, SS, SSP).
///
/// Enforces xHCI 1.0–1.2 silicon invariants:
/// - `CErr == 0` for Isochronous endpoints (`3` for Control/Bulk/Interrupt).
/// - `Mult == 0` on USB 2.0 (LS/FS/HS); `ss_comp.attributes & 3` on SuperSpeed Isoch.
/// - FS Isoch `Interval = bInterval.clamp(1, 16) + 2` (`3..=18`); HS/SS `bInterval.clamp(1, 16) - 1`.
pub fn endpoint_context(speed: UsbSpeed, ep: &EndpointDesc, ss_comp: Option<&SsEpCompanionDesc>, ring: u64) -> [u32; 5] {
    let ss = ss_comp.filter(|_| speed.is_super());
    let raw_mps = u32::from(ep.max_packet_size());
    let (ep_type, cerr, mult, max_burst, interval, mps, max_esit, avg_trb_len) = match ep.transfer_type() {
        TransferType::Control => {
            let mps = if raw_mps == 0 { u32::from(speed.default_max_packet0()) } else { raw_mps };
            (EP_CONTROL, 3u32, 0u32, 0u32, 0u32, mps, 0u32, 8u32)
        }
        TransferType::Bulk => {
            let ep_type = if ep.is_in() { EP_BULK_IN } else { EP_BULK_OUT };
            let mbs = ss.map_or(0, |c| u32::from(c.max_burst));
            let avg = 3072u32.max(raw_mps);
            (ep_type, 3, 0, mbs, 0, raw_mps, 0, avg)
        }
        TransferType::Interrupt => {
            let ep_type = if ep.is_in() { EP_INTERRUPT_IN } else { EP_INTERRUPT_OUT };
            let mbs = if speed.is_super() {
                ss.map_or(0, |c| u32::from(c.max_burst))
            } else if speed == UsbSpeed::High {
                u32::from(ep.hs_additional_tx())
            } else {
                0
            };
            let interval = match speed {
                UsbSpeed::Full | UsbSpeed::Low => (u32::from(ep.interval.max(1)) * 8).ilog2().clamp(3, 10),
                _ => u32::from(ep.interval.clamp(1, 16)) - 1,
            };
            let max_esit = match ss {
                Some(c) if c.bytes_per_interval > 0 => u32::from(c.bytes_per_interval),
                _ => raw_mps.saturating_mul(mbs + 1).min(0xFFFF),
            };
            (ep_type, 3, 0, mbs, interval, raw_mps, max_esit, max_esit.max(1))
        }
        TransferType::Isochronous => {
            let ep_type = if ep.is_in() { EP_ISOCH_IN } else { EP_ISOCH_OUT };
            let mult = if speed.is_super() {
                ss.map_or(0, |c| u32::from(c.attributes & 3))
            } else {
                0
            };
            let mbs = if speed.is_super() {
                ss.map_or(0, |c| u32::from(c.max_burst))
            } else if speed == UsbSpeed::High {
                u32::from(ep.hs_additional_tx())
            } else {
                0
            };
            let interval = match speed {
                UsbSpeed::Full | UsbSpeed::Low => u32::from(ep.interval.clamp(1, 16)) + 2,
                _ => u32::from(ep.interval.clamp(1, 16)) - 1,
            };
            let max_esit = match ss {
                Some(c) if c.bytes_per_interval > 0 => u32::from(c.bytes_per_interval),
                _ => raw_mps.saturating_mul(mbs + 1).saturating_mul(mult + 1).min(0xFFFF),
            };
            (ep_type, 0, mult, mbs, interval, raw_mps, max_esit, max_esit.max(1))
        }
    };
    let dw0 = (mult & 3) << 8 | (interval & 0xFF) << 16;
    let dw1 = (cerr & 3) << 1 | (ep_type & 7) << 3 | (max_burst & 0xFF) << 8 | (mps & 0xFFFF) << 16;
    let dw4 = (avg_trb_len & 0xFFFF) | (max_esit & 0xFFFF) << 16;
    [dw0, dw1, ring as u32, (ring >> 32) as u32, dw4]
}

/// An interrupt IN endpoint's context. The interval field is a power of two of 125 us: at
/// high speed and above `bInterval - 1`; at full and low speed `bInterval` is milliseconds,
/// so `log2(8 * ms)` rounded down, within 3..=10.
pub fn interrupt_in_context(speed: UsbSpeed, ep: &EndpointDesc, ring: u64) -> [u32; 5] {
    let ep_in = EndpointDesc {
        address: ep.address | 0x80,
        attributes: (ep.attributes & !0x03) | 0x03,
        max_packet: ep.max_packet,
        interval: ep.interval,
    };
    endpoint_context(speed, &ep_in, None, ring)
}
