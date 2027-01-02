//! xHCI controller logic over `drv::{Mmio, DmaAlloc, Clock}`: root & hub enumeration, boot-HID
//! fallback, full Control/Bulk/Interrupt/Isochronous transfers, alternate-setting switching, and
//! the generic [`client::UsbHostClient`] seam for class drivers.
//!
//! One `Controller` drives one host controller from one thread. `start` takes the controller
//! from the firmware, resets it and sets up its rings; `pump` / `pump_with` is then called after
//! every interrupt (and on a timer): it drains the event ring, hands reports and Isoch packets
//! to their sinks, and does at most one slow piece of work per call (a port's reset and its
//! device's enumeration, a hub port's, an endpoint's recovery), returning `true` while more
//! is waiting.
//!
//! Memory: what the controller reaches comes from `DmaAlloc` in whole pages. The driver's own tables
//! come from the heap, all in `start` and before its first page. A slot's memory goes back only after
//! the controller confirmed `Disable Slot`, `Stop Endpoint` + `Configure Endpoint(Drop)`, or
//! `halt_controller`, so the controller never writes into a page that was given back.
//!
//! A controller that stops by itself (a host error, a halt nobody asked for, a command without
//! an answer) and confirms its reset is started again by a later `pump`: 100 ms after the stop,
//! then twice as long each time, up to `MAX_RESTARTS` times in a row. Its devices are detached
//! first and enumerated again after. `is_running` stays true meanwhile, so the owner keeps
//! pumping. One that does not confirm the reset is never touched again.
//!
//! Cost: `pump` on an idle controller is one register read and one read of the event ring's
//! next entry. The tables of devices and endpoints are on the heap, so a `Controller` itself is
//! small enough to move on a kernel stack.
#![deny(unsafe_code)]

pub mod backoff;
pub mod client;
pub mod note_log;
mod transfer;
pub mod trb;

#[cfg(test)]
mod tests;

pub use self::client::{AttachedDevice, IsochDone, NoopClient, PipeId, SlotCap, UsbHostClient};
pub use self::transfer::MAX_CLIENT_PIPES;
pub use self::trb::{
    endpoint_context, ep0_context, interrupt_in_context, mock_gate, portsc_write, slot_context, EventRing, Ring, Route, Trb, CC_BABBLE, CC_CONTEXT_STATE, CC_DATA_BUFFER, CC_ISOCH_OVERRUN, CC_MISSED_SERVICE,
    CC_NO_SLOTS, CC_PARAMETER_ERROR, CC_RING_OVERRUN, CC_RING_UNDERRUN, CC_SHORT_PACKET, CC_SLOT_NOT_ENABLED, CC_STALL, CC_SUCCESS, CC_TRANSACTION, CC_TRB, CMD_HCRST, CMD_INTE, CMD_RUN, EP_BULK_IN, EP_BULK_OUT,
    EP_CONTROL, EP_INTERRUPT_IN, EP_INTERRUPT_OUT, EP_ISOCH_IN, EP_ISOCH_OUT, PORT_CCS, PORT_CHANGES, PORT_CSC, PORT_PEC, PORT_PED, PORT_PP, PORT_PR, PORT_PRC, PORT_WPR, PORT_WRC, RING_TRBS, RT_MFINDEX, STS_CNR,
    STS_EINT, STS_HCE, STS_HCH, STS_HSE, STS_PCD, TRB_CHAIN, TRB_CYCLE, TRB_DIR_IN, TRB_IDT, TRB_IOC, TRB_ISP, TRB_SIA, TRB_TOGGLE,
};

use alloc::vec::Vec;

use self::backoff::Backoff;
use self::transfer::{IsochEvent, Pipe, PipeState};
use self::trb::{
    CAP_CAPLENGTH, CAP_DBOFF, CAP_HCCPARAMS1, CAP_HCSPARAMS1, CAP_HCSPARAMS2, CAP_RTSOFF, ERDP_EHB, EXT_CAP_LEGACY, EXT_CAP_PROTOCOL, IMAN_IE, IMAN_IP, IMOD_1MS, IR_ERDP, IR_ERSTBA, IR_ERSTSZ, IR_IMAN, IR_IMOD,
    LEGACY_BIOS_OWNED, LEGACY_OS_OWNED, LEGACY_SMI_ENABLES, LEGACY_SMI_EVENTS, OP_CONFIG, OP_CRCR, OP_DCBAAP, OP_PAGESIZE, OP_PORTSC, OP_USBCMD, OP_USBSTS, PAGE, PORT_LINK_SHIFT, PORT_SPEED_SHIFT, RT_IR0,
};
use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::hal::HalError;
use crate::usb::{
    ep0_max_packet, for_each_change_feature, mouse_release_all, mouse_report, parse_device, parse_hub, parse_port_status, summarize_config, ConfigSummary, DeviceDesc, EndpointDesc, HubDesc, KbdState, PortStatus,
    SetupPacket, UsbSpeed, DESC_CONFIG, DESC_DEVICE, HID_PROTOCOL_KEYBOARD, LINK_COMPLIANCE, LINK_INACTIVE, MAX_BOOT_HID, MAX_REPORT_EVENTS, PORT_CHANGE_CONNECTION, PORT_CHANGE_RESET, PORT_FEAT_BH_RESET,
    PORT_FEAT_POWER, PORT_FEAT_RESET,
};
use crate::virtio::{VirtioInputEvent, EV_KEY, EV_SYN};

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
/// Queued Isoch events buffered between `drain()` and `service()` (lossless via pause/resume).
const ISOCH_EVENT_QUEUE: usize = 16;
/// Key and button codes owed a release: bits 0..288 cover every key and the mouse buttons.
const DEBT_WORDS: usize = 9;
/// What is read of a configuration descriptor (covers complex composite UVC+UAC2 docks).
const CONFIG_BYTES: usize = 4096;
/// What is read of a report: the boot protocol's 8 bytes.
const REPORT_BYTES: usize = 8;
const ENUM_ATTEMPTS: u32 = 2;
/// Endpoint failures in a row that are retried at once; later ones wait `RETRY_NS` each.
const QUICK_RETRIES: u8 = 3;

pub(crate) const MS: u64 = 1_000_000;
const POLL_NS: u64 = MS;
const HANDOFF_NS: u64 = 1000 * MS;
const READY_NS: u64 = 1000 * MS;
const HALT_NS: u64 = 1000 * MS;
const RESET_NS: u64 = 5000 * MS;
const COMMAND_NS: u64 = 5000 * MS;
pub(crate) const CONTROL_NS: u64 = 2000 * MS;
const PORT_RESET_NS: u64 = 1000 * MS;
/// A connection is stable this long before its port is reset.
const DEBOUNCE_NS: u64 = 100 * MS;
const RESET_RECOVERY_NS: u64 = 10 * MS;
const ADDRESS_RECOVERY_NS: u64 = 10 * MS;
const HUB_POLL_NS: u64 = 10 * MS;
const RETRY_NS: u64 = 250 * MS;
/// The wait before the first restart of a stopped controller; each further one doubles it.
const RESTART_NS: u64 = 100 * MS;
/// Restarts in a row before the controller is given up: 25 s of waiting in all.
const MAX_RESTARTS: u32 = 8;
/// A controller that ran this long starts counting its restarts from zero.
const STABLE_NS: u64 = 60_000 * MS;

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
    /// Invalid transfer or endpoint parameter.
    InvalidArg,
    /// Target device slot is no longer connected.
    Disconnected,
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
    /// The first failed status read or change acknowledgement on a hub port.
    HubPortError { slot: u8, port: u8, fault: Fault },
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

pub(crate) struct HubState {
    pub(crate) desc: HubDesc,
    usb3: bool,
    /// Ports to look at (bit n = port n).
    pending: u16,
    /// Its status endpoint is to be armed again once `pending` is worked off.
    rearm: bool,
    /// A latched change is level-triggered. Give other devices a turn before
    /// asking for the same bitmap again when a port will not clear it.
    rearm_at: u64,
    port_errors: u16,
    /// Ports whose device could not be brought up: left alone until their connection changes.
    failed: u16,
}

pub(crate) struct Device<B: DmaMem> {
    pub(crate) route: Route,
    pub(crate) speed: UsbSpeed,
    pub(crate) tt: Option<(u8, u8)>,
    /// Bit `dci` set for every active endpoint on this slot (bit 1 = EP0 always set).
    pub(crate) active_ep_mask: u32,
    /// `true` once `UsbHostClient::on_device_attached` was invoked for this slot.
    pub(crate) notified_attach: bool,
    pub(crate) desc: DeviceDesc,
    /// The device context the controller writes.
    pub(crate) ctx: B,
    pub(crate) ep0: Ring<B>,
    pub(crate) hub: Option<HubState>,
}

#[derive(Clone, Copy)]
pub(crate) enum Await {
    Nothing,
    /// The command at this address.
    Command(u64),
    /// The control transfer on this slot, by its data and status stage addresses.
    Control { slot: u8, data: u64, status: u64 },
    /// Synchronous Bulk/Interrupt client transfer with up to 4 chained TRBs.
    Transfer {
        slot: u8,
        dci: u8,
        total: u32,
        trb_count: u8,
        trbs: [(u64, u32); 4],
        short_got: Option<u32>,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct Done {
    pub(crate) code: u8,
    pub(crate) slot: u8,
    pub(crate) residual: u32,
}

/// What `pump` / `pump_with` was given, handed down to everything that waits.
pub(crate) struct Env<'a, A: DmaAlloc, C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient> {
    pub(crate) dma: &'a mut A,
    pub(crate) clock: &'a C,
    pub(crate) input: &'a mut F,
    pub(crate) host: &'a mut H,
}

struct Scratch<B> {
    array: Option<B>,
    /// At most `SCRATCH_CHUNKS`.
    chunks: Vec<B>,
}

pub struct Controller<M: Mmio, A: DmaAlloc> {
    pub(crate) mmio: M,
    /// Offsets of the operational, runtime and doorbell registers.
    pub(crate) op: u32,
    pub(crate) rt: u32,
    pub(crate) db: u32,
    /// Bytes per context: 32, or 64 with HCCPARAMS1.CSZ.
    pub(crate) ctx_size: usize,
    pub(crate) below_4g: bool,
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
    pub(crate) input_ctx: A::Buf,
    /// The data stage of the one control transfer in flight (8 KiB = 2 pages, 1 allocation).
    pub(crate) xfer: A::Buf,
    /// By slot id - 1, `MAX_SLOTS` of them.
    pub(crate) devices: Vec<Option<Device<A::Buf>>>,
    /// `MAX_INT_ENDPOINTS` of them.
    ints: Vec<Option<IntIn<A::Buf>>>,
    /// `MAX_CLIENT_PIPES` of them.
    pub(crate) pipes: Vec<Option<Pipe<A::Buf>>>,
    isoch_events: [IsochEvent; ISOCH_EVENT_QUEUE],
    isoch_ev_head: u8,
    isoch_ev_len: u8,
    drain_paused: bool,
    pub(crate) awaiting: Await,
    pub(crate) done: Option<Done>,
    /// Bytes the awaited control transfer's data stage fell short by.
    pub(crate) residual: u32,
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
    /// This `pump` took an event off the ring.
    drained: bool,
    /// Keys and buttons of detached devices still to be released (bit n = code n).
    debt: [u32; DEBT_WORDS],
    pub(crate) running: bool,
    /// When a controller that stopped by itself is started again.
    restarts: Backoff,
    /// Offset of the extended capabilities.
    xecp: u32,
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
pub(crate) fn grab<A: DmaAlloc>(dma: &mut A, bytes: usize, below_4g: bool) -> Result<A::Buf, HalError> {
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

/// An empty list with room for `n`.
fn room_for<T>(n: usize) -> Result<Vec<T>, HalError> {
    let mut list = Vec::new();
    list.try_reserve_exact(n).map_err(|_| HalError::OutOfMemory)?;
    Ok(list)
}

/// `n` free places, made where they stay: the full tables do not fit a kernel stack.
fn places<T>(n: usize) -> Result<Vec<Option<T>>, HalError> {
    let mut places = room_for(n)?;
    places.extend((0..n).map(|_| None));
    Ok(places)
}

impl<B: DmaMem> Scratch<B> {
    /// `pads` pages for the controller's own use, and the array that lists them.
    fn alloc<A: DmaAlloc<Buf = B>>(dma: &mut A, below_4g: bool, pads: usize) -> Result<Self, HalError> {
        let mut scratch = Self { array: None, chunks: room_for(pads.div_ceil(SCRATCH_CHUNK_PAGES).min(SCRATCH_CHUNKS))? };
        if pads == 0 {
            return Ok(scratch);
        }
        let array = grab(dma, pads * 8, below_4g)?;
        let mut listed = 0;
        for _ in 0..SCRATCH_CHUNKS {
            if listed == pads {
                break;
            }
            let pages = (pads - listed).min(SCRATCH_CHUNK_PAGES);
            match grab(dma, pages * PAGE, below_4g) {
                Ok(buf) => {
                    for page in 0..pages {
                        array.w64((listed + page) * 8, buf.bus() + (page * PAGE) as u64);
                    }
                    scratch.chunks.push(buf);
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
        for buf in self.chunks.into_iter().chain(self.array) {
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
/// after which it holds no address of ours and raises no interrupt. True once it is reset and halted.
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
    // One stuck in a transfer does not halt by itself. After its reset it is halted (5.4.1).
    reset && (halted || wait_reg(mmio, clock, op + OP_USBSTS, STS_HCH, STS_HCH, HALT_NS))
}

/// Ready, stopped and reset, from any state. False when a step was not confirmed.
fn reset_controller(mmio: &impl Mmio, clock: &impl Clock, op: u32) -> bool {
    if !wait_reg(mmio, clock, op + OP_USBSTS, STS_CNR, 0, READY_NS) {
        return false;
    }
    let command = mmio.r32(op + OP_USBCMD);
    mmio.w32(op + OP_USBCMD, command & !(CMD_RUN | CMD_INTE));
    if !wait_reg(mmio, clock, op + OP_USBSTS, STS_HCH, STS_HCH, HALT_NS) {
        return false;
    }
    mmio.w32(op + OP_USBCMD, CMD_HCRST);
    wait_reg(mmio, clock, op + OP_USBCMD, CMD_HCRST, 0, RESET_NS) && wait_reg(mmio, clock, op + OP_USBSTS, STS_CNR, 0, READY_NS)
}

fn arm<M: Mmio, B: DmaMem>(mmio: &M, db: u32, int: &mut IntIn<B>) {
    int.ring.push(Trb { param: int.buf.bus(), status: u32::from(int.len), control: trb::NORMAL << 10 | TRB_IOC | TRB_ISP });
    mmio.w32(db + 4 * u32::from(int.slot), u32::from(int.dci));
}

pub(crate) fn put_words(buf: &impl DmaMem, off: usize, words: &[u32]) {
    for (i, &w) in words.iter().enumerate() {
        buf.w32(off + i * 4, w);
    }
}

const EMPTY_DEVICE_DESC: DeviceDesc = DeviceDesc {
    usb_bcd: 0,
    class: 0,
    max_packet0: 0,
    vendor: 0,
    product: 0,
    configs: 0,
};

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
        if !reset_controller(&mmio, clock, op) {
            return Err(HalError::Io);
        }
        let ports = (hcs1 >> 24) as u8;
        let slots = (hcs1 & 0xFF).min(MAX_SLOTS as u32) as u8;
        if mmio.r32(op + OP_PAGESIZE) & 1 == 0 || ports == 0 || slots == 0 {
            return Err(HalError::Unsupported);
        }
        let below_4g = hcc1 & 1 == 0;
        let pads = ((hcs2 >> 21 & 0x1F) << 5 | hcs2 >> 27 & 0x1F) as usize;

        let (devices, ints, pipes) = (places(MAX_SLOTS)?, places(MAX_INT_ENDPOINTS)?, places(MAX_CLIENT_PIPES)?);
        // Everything the controller is given before it runs.
        // Index 3 = ERST (16 B), Index 5 = xfer (8 KiB = 2 * PAGE, still 1 allocation), others = PAGE.
        let scratch = Scratch::alloc(dma, below_4g, pads)?;
        let mut failed = None;
        let bufs: [Option<A::Buf>; 6] = core::array::from_fn(|i| {
            let bytes = match i {
                3 => 16,
                5 => 2 * PAGE,
                _ => PAGE,
            };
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
            devices,
            ints,
            pipes,
            isoch_events: [IsochEvent::default(); ISOCH_EVENT_QUEUE],
            isoch_ev_head: 0,
            isoch_ev_len: 0,
            drain_paused: false,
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
            drained: false,
            debt: [0; DEBT_WORDS],
            running: false,
            restarts: Backoff::new(RESTART_NS, STABLE_NS, MAX_RESTARTS),
            xecp,
            quiet: false,
        };
        if !this.launch(clock) {
            let quiet = this.halt(clock);
            this.free(dma, quiet);
            return Err(HalError::Io);
        }
        Ok(this)
    }

    /// Gives a reset controller its memory, runs it and marks every port to be looked at.
    fn launch(&mut self, clock: &impl Clock) -> bool {
        self.quiet = false;
        let (op, rt, m) = (self.op, self.rt, &self.mmio);

        // 3. slots; 4. scratchpad; 5. device contexts and the command ring.
        m.w32(op + OP_CONFIG, m.r32(op + OP_CONFIG) & !0xFF | u32::from(self.slots));
        self.dcbaa.w64(0, self.scratch.array.as_ref().map_or(0, |a| a.bus()));
        m.w64(op + OP_DCBAAP, self.dcbaa.bus());
        m.w64(op + OP_CRCR, self.cmd.dequeue_ptr());
        // 6. the event ring; 7. one interrupt a millisecond at most, then run.
        let ir = rt + RT_IR0;
        m.w32(ir + IR_ERSTSZ, 1);
        m.w64(ir + IR_ERDP, self.events.erdp());
        m.w64(ir + IR_ERSTBA, self.events.erst_bus());
        m.w32(ir + IR_IMOD, IMOD_1MS);
        m.w32(ir + IR_IMAN, IMAN_IE | IMAN_IP);
        m.w32(op + OP_USBCMD, CMD_RUN | CMD_INTE);
        if !wait_reg(m, clock, op + OP_USBSTS, STS_HCH, 0, HALT_NS) {
            return false;
        }
        // 8. power, and a first look at every port.
        let mut usb3 = [0u32; 8];
        protocol_ports(m, self.xecp, |major, first, count| {
            if major == 3 {
                for port in u32::from(first)..u32::from(first) + u32::from(count) {
                    if (1..=u32::from(self.ports)).contains(&port) {
                        set_bit(&mut usb3, port as u8);
                    }
                }
            }
        });
        self.usb3_ports = usb3;
        self.root_failed = [0; 8];
        for port in 1..=self.ports {
            let reg = self.portsc(port);
            let sc = self.mmio.r32(reg);
            if sc & PORT_PP == 0 {
                self.mmio.w32(reg, portsc_write(sc, PORT_PP, 0));
            }
            set_bit(&mut self.root_pending, port);
        }
        self.running = true;
        self.restarts.started(clock.now_ns());
        true
    }

    /// Starts a controller that stopped by itself again, in the memory it has: its halt was
    /// confirmed, so it reaches none of it. What its devices had goes back, and every port is
    /// enumerated anew. When it does not start, the next, longer wait begins.
    fn restart(&mut self, dma: &mut A, clock: &impl Clock) {
        self.restarts.begin();
        for pipe in self.pipes.iter_mut().filter_map(Option::take) {
            dma.free(pipe.ring.into_buf());
            dma.free(pipe.buf);
        }
        for int in self.ints.iter_mut().filter_map(Option::take) {
            dma.free(int.ring.into_buf());
            dma.free(int.buf);
        }
        for device in self.devices.iter_mut().filter_map(Option::take) {
            dma.free(device.ctx);
            dma.free(device.ep0.into_buf());
        }
        (self.isoch_ev_head, self.isoch_ev_len) = (0, 0);
        (self.awaiting, self.done) = (Await::Nothing, None);
        for slot in 0..=MAX_SLOTS {
            self.dcbaa.w64(slot * 8, 0);
        }
        self.cmd.rewind();
        self.events.rewind();
        if !(reset_controller(&self.mmio, clock, self.op) && self.launch(clock)) {
            self.quiet = halt_controller(&self.mmio, clock);
            if self.quiet {
                self.restarts.failed(clock.now_ns());
            }
        }
    }

    /// Drains the event ring: port changes enumerate, transfer events feed HID and hub handlers.
    ///
    /// Preserves the exact legacy signature; delegates to [`Self::pump_with`] with [`NoopClient`].
    pub fn pump(&mut self, dma: &mut A, clock: &impl Clock, input: &mut impl FnMut(VirtioInputEvent)) -> bool {
        self.pump_with(dma, clock, input, &mut NoopClient)
    }

    /// Drains the event ring and drives class drivers via `host` alongside built-in hubs and
    /// fallback boot-HID keyboards/mice.
    pub fn pump_with(
        &mut self,
        dma: &mut A,
        clock: &impl Clock,
        input: &mut impl FnMut(VirtioInputEvent),
        host: &mut impl UsbHostClient,
    ) -> bool {
        let mut env = Env { dma, clock, input, host };
        self.starved = false;
        (self.worked, self.drained) = (false, false);
        let mut stepped = false;
        if self.running {
            self.poll(&mut env);
            stepped = self.running && self.step(&mut env);
        }
        if !self.running {
            // Stopped before this call or during it. A class driver's own transfer can stop the
            // controller too, and has no way to tell the class drivers.
            self.detach_all_host(env.host);
            self.flush_debt(&mut env);
            if self.restarts.is_due(env.clock.now_ns()) {
                self.restart(env.dma, env.clock);
                return self.running || self.worked;
            }
            return self.worked;
        }
        stepped || self.worked
    }

    /// R/S=0, wait HCH, HCRST: the controller forgets every buffer and raises no interrupt.
    /// Afterwards `pump` only hands out the releases of what the devices held down.
    pub fn halt(&mut self, clock: &impl Clock) -> bool {
        self.halt_with(clock, &mut NoopClient)
    }

    /// Like [`Self::halt`], notifying `host.on_device_detached(slot)` for every active attached
    /// device before halting and resetting the controller.
    pub fn halt_with(&mut self, clock: &impl Clock, host: &mut impl UsbHostClient) -> bool {
        self.detach_all_host(host);
        self.shut_down(clock);
        self.restarts.cancel();
        self.quiet
    }

    fn shut_down(&mut self, clock: &impl Clock) {
        self.running = false;
        self.awaiting = Await::Nothing;
        self.owe_releases(None);
        self.quiet = halt_controller(&self.mmio, clock);
    }

    /// The last `pump` took events off the ring. A message-signalled interrupt clears its pending
    /// bit as it is sent, so there only the ring tells that it had a reason.
    pub fn took_events(&self) -> bool {
        self.drained
    }

    /// Current 14-bit xHCI microframe index (`MFINDEX`, 125 us ticks).
    pub fn mfindex(&self) -> u16 {
        (self.mmio.r32(self.rt + RT_MFINDEX) & 0x3FFF) as u16
    }

    /// Returns `true` if `slot` currently holds an attached device.
    pub fn is_slot_connected(&self, slot: u8) -> bool {
        self.device(slot).is_some()
    }

    /// Constructs a safe [`SlotCap`] capability handle scoped to an already-attached `slot`.
    pub fn slot_cap<'a, C: Clock>(
        &'a mut self,
        slot: u8,
        config_desc: &'a [u8],
        dma: &'a mut A,
        clock: &'a C,
        input: &'a mut dyn FnMut(VirtioInputEvent),
    ) -> Option<SlotCap<'a, M, A, C>> {
        let (desc, speed) = self.device(slot).map(|d| (d.desc, d.speed))?;
        Some(SlotCap::new(self, slot, desc, speed, config_desc, dma, clock, input))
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
        let Self { dcbaa, scratch, cmd, events, input_ctx, xfer, devices, ints, pipes, .. } = self;
        if !quiet {
            for pipe in pipes.into_iter().flatten() {
                core::mem::forget(pipe);
            }
            for int in ints.into_iter().flatten() {
                core::mem::forget(int);
            }
            for device in devices.into_iter().flatten() {
                core::mem::forget(device);
            }
            core::mem::forget((dcbaa, scratch, cmd, events, input_ctx, xfer));
            return;
        }
        for pipe in pipes.into_iter().flatten() {
            dma.free(pipe.ring.into_buf());
            dma.free(pipe.buf);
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

    /// The controller is in use: it runs, or stopped by itself and a later `pump` restarts it.
    /// False after `halt`, when it was removed or did not confirm its halt, and once it was
    /// restarted too often.
    pub fn is_running(&self) -> bool {
        self.running || self.restarts.due().is_some()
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

    pub(crate) fn device(&self, slot: u8) -> Option<&Device<A::Buf>> {
        self.devices.get(usize::from(slot).wrapping_sub(1))?.as_ref()
    }

    fn slot_at(&self, route: &Route) -> Option<u8> {
        self.devices.iter().position(|d| d.as_ref().is_some_and(|d| d.route == *route)).map(|i| i as u8 + 1)
    }

    fn detach_all_host(&mut self, host: &mut impl UsbHostClient) {
        for slot in 1..=MAX_SLOTS as u8 {
            if let Some(dev) = self.devices[usize::from(slot) - 1].as_mut() {
                if core::mem::take(&mut dev.notified_attach) {
                    host.on_device_detached(slot);
                }
            }
        }
    }

    /// The controller failed: it is halted and reset, and what its keyboards and mice held
    /// down is owed as releases. Its memory is ours again only if it confirmed the halt
    /// (`is_quiet`); then a restart is planned. `pump_with` tells the class drivers.
    fn stop(&mut self, clock: &impl Clock) {
        if self.running {
            let status = self.mmio.r32(self.op + OP_USBSTS);
            self.shut_down(clock);
            self.note(Note::Stopped { status });
            if self.quiet {
                self.restarts.stopped(clock.now_ns());
            }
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

    // --- Isoch event FIFO helpers ----------------------------------------------------------------

    fn push_isoch_event(&mut self, ev: IsochEvent) {
        if usize::from(self.isoch_ev_len) >= ISOCH_EVENT_QUEUE {
            return;
        }
        let at = (usize::from(self.isoch_ev_head) + usize::from(self.isoch_ev_len)) % ISOCH_EVENT_QUEUE;
        self.isoch_events[at] = ev;
        self.isoch_ev_len += 1;
    }

    pub(crate) fn pop_isoch_event(&mut self) -> Option<IsochEvent> {
        if self.isoch_ev_len == 0 {
            return None;
        }
        let ev = self.isoch_events[usize::from(self.isoch_ev_head)];
        self.isoch_ev_head = ((usize::from(self.isoch_ev_head) + 1) % ISOCH_EVENT_QUEUE) as u8;
        self.isoch_ev_len -= 1;
        Some(ev)
    }

    pub(crate) fn drop_slot_isoch_events(&mut self, slot: u8) {
        self.drop_slot_mask_isoch_events(slot, u32::MAX);
    }

    pub(crate) fn drop_slot_mask_isoch_events(&mut self, slot: u8, dci_mask: u32) {
        let count = usize::from(self.isoch_ev_len);
        for _ in 0..count {
            if let Some(ev) = self.pop_isoch_event() {
                let drop_it = self.pipes[usize::from(ev.pipe_idx)]
                    .as_ref()
                    .is_some_and(|p| p.slot == slot && (dci_mask >> p.dci) & 1 != 0);
                if !drop_it {
                    self.push_isoch_event(ev);
                }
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
                if let Await::Transfer { slot: aw_slot, dci: aw_dci, total, trb_count, trbs, short_got } = self.awaiting {
                    if aw_slot == slot && aw_dci == dci {
                        let last_trb = trbs[usize::from(trb_count.saturating_sub(1))].0;
                        let fine = code == CC_SUCCESS || code == CC_SHORT_PACKET;
                        if fine && event.param != last_trb {
                            // Two-event short-packet state machine (xHCI §4.10.1.1): record short count and keep waiting for last_trb.
                            if let Some(&(_, cum_end)) = trbs[..usize::from(trb_count)].iter().find(|&&(addr, _)| addr == event.param) {
                                let got = cum_end.saturating_sub(residual);
                                self.awaiting = Await::Transfer {
                                    slot: aw_slot,
                                    dci: aw_dci,
                                    total,
                                    trb_count,
                                    trbs,
                                    short_got: Some(got),
                                };
                            }
                        } else if fine {
                            let got = short_got.unwrap_or_else(|| total.saturating_sub(residual));
                            let final_code = if short_got.is_some() { CC_SHORT_PACKET } else { code };
                            self.done = Some(Done { code: final_code, slot, residual: total.saturating_sub(got) });
                            self.awaiting = Await::Nothing;
                        } else {
                            // Error (STALL, babble, transaction error): halts immediately, no second event.
                            self.done = Some(Done { code, slot, residual });
                            self.awaiting = Await::Nothing;
                        }
                        return;
                    }
                }
                if let Some((pipe_idx, pipe)) = self.pipes.iter_mut().enumerate().find_map(|(i, entry)| {
                    let pipe = entry.as_mut()?;
                    (pipe.slot == slot && pipe.dci == dci).then_some((i, pipe))
                }) {
                    if let PipeState::InterruptPending(index) = pipe.state {
                        // Late or repeated events must never publish another packet.
                        if event.param == pipe.ring.trb_bus(usize::from(index)) {
                            pipe.state = PipeState::InterruptReady { code, residual: u16::try_from(residual).unwrap_or(u16::MAX) };
                        }
                        return;
                    }
                    if !pipe.isoch_active {
                        return;
                    }
                    let mfindex = self.mfindex();
                    self.push_isoch_event(IsochEvent {
                        pipe_idx: pipe_idx as u8,
                        code,
                        mfindex,
                        residual,
                        trb_param: event.param,
                    });
                    return;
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
        self.drain_paused = false;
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
        loop {
            if usize::from(self.isoch_ev_len) >= ISOCH_EVENT_QUEUE {
                self.drain_paused = true;
                break;
            }
            let Some(event) = self.events.pop() else { break };
            self.dispatch(event);
            any = true;
        }
        self.worked |= any;
        self.drained |= any;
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
    fn flush_debt<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>) {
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

    /// What needs no waiting: Isoch packets replenish, reports become events and their transfers
    /// are queued again, a hub's status report marks its ports, a failed transfer marks its endpoint.
    fn service<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>) {
        self.flush_debt(env);
        self.service_isoch(env);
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

    pub(crate) fn poll<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>) {
        loop {
            self.drain(env.clock);
            if !self.running {
                return;
            }
            self.service(env);
            if !self.drain_paused {
                return;
            }
        }
    }

    /// Lets `ns` pass, with reports flowing meanwhile.
    fn delay<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, ns: u64) {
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
    pub(crate) fn await_done<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        timeout_ns: u64,
    ) -> Result<Done, Fault> {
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
    pub(crate) fn command<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        param: u64,
        control: u32,
    ) -> Result<Done, Fault> {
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

    // --- one slow piece of work ------------------------------------------------------------------

    fn step<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>) -> bool {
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
            if hub.rearm && env.clock.now_ns() >= hub.rearm_at {
                hub.rearm = false;
                if let Some(int) = self.ints.iter_mut().flatten().find(|i| i.slot == slot && matches!(i.role, Role::Hub)) {
                    arm(&self.mmio, self.db, int);
                    self.worked = true;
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
    fn recover_int<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, index: usize) {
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

    fn root_port_event<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, port: u8) {
        self.root_port_work(env, port);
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

    fn root_port_work<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, port: u8) {
        let reg = self.portsc(port);
        let sc = self.mmio.r32(reg);
        if sc == u32::MAX {
            return;
        }
        if sc & PORT_CHANGES != 0 {
            self.mmio.w32(reg, portsc_write(sc, 0, sc & PORT_CHANGES));
        }
        let route = Route::root(port);
        if self.slot_at(&route).is_some() {
            if sc & (PORT_CCS | PORT_PED | PORT_CSC) == PORT_CCS | PORT_PED {
                return;
            }
            self.detach(env, &route);
        }
        if sc & (PORT_CCS | PORT_CSC) != PORT_CCS {
            clear_bit(&mut self.root_failed, port);
        }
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

    fn reset_root<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        reg: u32,
        usb3: bool,
        again: bool,
    ) -> Result<Option<UsbSpeed>, Fault> {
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

    fn wait_root_reset<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, reg: u32) -> Result<u32, Fault> {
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

    fn hub_port_status<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        hub: u8,
        port: u8,
        usb3: bool,
    ) -> Result<PortStatus, Fault> {
        if self.control(env, hub, SetupPacket::hub_port_status(port))? < 4 {
            return Err(Fault::Descriptor);
        }
        let mut b = [0u8; 4];
        self.xfer.read(0, &mut b);
        Ok(parse_port_status(b, usb3))
    }

    fn clear_port_changes<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        hub: u8,
        port: u8,
        change: u16,
        usb3: bool,
    ) -> Result<(), Fault> {
        let mut features = [0u16; 8];
        let mut count = 0;
        for_each_change_feature(change, usb3, |feature| {
            features[count] = feature;
            count += 1;
        });
        let mut result = Ok(());
        for &feature in &features[..count] {
            if let Err(fault) = self.control(env, hub, SetupPacket::hub_clear_port_feature(port, feature)) {
                result = result.and(Err(fault));
            }
        }
        result
    }

    fn hub_port_error(&mut self, slot: u8, port: u8, fault: Fault, now: u64) {
        let Some(state) = self.devices[usize::from(slot) - 1].as_mut().and_then(|d| d.hub.as_mut()) else { return };
        state.rearm_at = now.saturating_add(RETRY_NS);
        if state.port_errors & (1 << port) == 0 {
            state.port_errors |= 1 << port;
            self.note(Note::HubPortError { slot, port, fault });
        }
    }

    fn hub_port_event<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, hub: u8, port: u8) {
        let Some((route, hub_speed, hub_tt, usb3)) = self.device(hub).and_then(|d| d.hub.as_ref().map(|h| (d.route, d.speed, d.tt, h.usb3))) else { return };
        let st = match self.hub_port_status(env, hub, port, usb3) {
            Ok(st) => st,
            Err(fault) => {
                self.hub_port_error(hub, port, fault, env.clock.now_ns());
                return;
            }
        };
        if let Err(fault) = self.clear_port_changes(env, hub, port, st.change, usb3) {
            self.hub_port_error(hub, port, fault, env.clock.now_ns());
        } else if let Some(state) = self.devices[usize::from(hub) - 1].as_mut().and_then(|d| d.hub.as_mut()) {
            state.port_errors &= !(1 << port);
        }
        let Some(child) = route.child(port) else {
            if st.connected {
                self.note(Note::Failed { route, step: Step::Reset, fault: Fault::Depth });
            }
            return;
        };
        if let Some(slot) = self.slot_at(&child) {
            let changed = st.change & PORT_CHANGE_CONNECTION != 0;
            // After a real USB 2 disconnect the port stays disabled until the
            // host resets it. A still-enabled port at the same speed may be
            // reporting the connection latch from that reset. USB 3 ports
            // can enable themselves on reconnect.
            let still_enabled = !usb3 && !st.reset && self.device(slot).is_some_and(|d| d.speed == st.speed);
            if st.connected && changed {
                if let Some(state) = self.devices[usize::from(hub) - 1].as_mut().and_then(|d| d.hub.as_mut()) {
                    state.rearm_at = env.clock.now_ns().saturating_add(RETRY_NS);
                }
            }
            if st.connected && st.enabled && (!changed || still_enabled) {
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

    fn reset_hub_port<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        hub: u8,
        port: u8,
        usb3: bool,
        again: bool,
    ) -> Result<Option<UsbSpeed>, Fault> {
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

    fn hub_port_reset<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        hub: u8,
        port: u8,
        usb3: bool,
        feature: u16,
    ) -> Result<PortStatus, Fault> {
        const RESET_DONE: u16 = PORT_CHANGE_RESET | 1 << 5;
        self.control(env, hub, SetupPacket::hub_set_port_feature(port, feature))?;
        let deadline = env.clock.now_ns().saturating_add(PORT_RESET_NS);
        loop {
            self.delay(env, HUB_POLL_NS);
            let st = self.hub_port_status(env, hub, port, usb3)?;
            if !st.connected || !st.reset && st.change & RESET_DONE != 0 {
                // A USB 2 reset establishes the connection we are about to
                // address. Acknowledge a connection change latched during it
                // together with C_PORT_RESET, before arming the hub again.
                let change = if !usb3 && st.connected && st.enabled { st.change } else { st.change & !PORT_CHANGE_CONNECTION };
                if let Err(fault) = self.clear_port_changes(env, hub, port, change, usb3) {
                    self.hub_port_error(hub, port, fault, env.clock.now_ns());
                }
                return Ok(st);
            }
            if env.clock.now_ns() >= deadline {
                return Err(Fault::Timeout);
            }
        }
    }

    // --- devices ---------------------------------------------------------------------------------

    /// Tears down the device at `route` and everything below it.
    fn detach<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, route: &Route) {
        for slot in 1..=MAX_SLOTS as u8 {
            if self.device(slot).is_some_and(|d| route.covers(&d.route)) {
                self.release_slot(env, slot, true);
            }
        }
    }

    /// A disconnect notifies class drivers and queues key releases first, then disables the slot
    /// and frees its DMA buffers strictly after the controller confirms `Disable Slot`.
    fn release_slot<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(&mut self, env: &mut Env<'_, A, C, F, H>, slot: u8, announce: bool) {
        let index = usize::from(slot) - 1;
        let Some(notified) = self.devices[index].as_mut().map(|d| core::mem::take(&mut d.notified_attach)) else {
            return;
        };
        if notified {
            env.host.on_device_detached(slot);
        }
        self.owe_releases(Some(slot));
        self.drop_slot_isoch_events(slot);
        match self.command(env, 0, trb::DISABLE_SLOT << 10 | u32::from(slot) << 24) {
            Ok(_) | Err(Fault::Code(CC_SLOT_NOT_ENABLED)) | Err(Fault::Stopped) => {}
            Err(_) => self.stop(env.clock),
        }
        if !self.running && !self.quiet {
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
        for entry in self.pipes.iter_mut() {
            if entry.as_ref().is_some_and(|p| p.slot == slot) {
                if let Some(pipe) = entry.take() {
                    env.dma.free(pipe.ring.into_buf());
                    env.dma.free(pipe.buf);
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

    fn enumerate<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        route: Route,
        speed: UsbSpeed,
        tt: Option<(u8, u8)>,
    ) -> Result<u8, (Step, Fault)> {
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
        self.devices[usize::from(slot) - 1] = Some(Device {
            route,
            speed,
            tt,
            active_ep_mask: 1 << 1, // EP0 active
            notified_attach: false,
            desc: EMPTY_DEVICE_DESC,
            ctx,
            ep0: Ring::new(ring),
            hub: None,
        });
        match self.bring_up(env, slot, route, speed) {
            Ok(()) => Ok(slot),
            Err(e) => {
                self.release_slot(env, slot, false);
                Err(e)
            }
        }
    }

    fn bring_up<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        route: Route,
        speed: UsbSpeed,
    ) -> Result<(), (Step, Fault)> {
        let target = u32::from(slot) << 24;
        let input = self.input_ctx.bus();
        let first = speed.default_max_packet0();
        self.write_input(slot, 0b11, 1, None, Some(first), &[]);
        self.command(env, input, trb::ADDRESS_DEVICE << 10 | target).map_err(|f| (Step::Address, f))?;
        self.delay(env, ADDRESS_RECOVERY_NS);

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
        if let Some(device) = self.devices[usize::from(slot) - 1].as_mut() {
            device.desc = desc;
        }
        self.note(Note::Addressed { slot, route, speed, vendor: desc.vendor, product: desc.product });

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
        } else {
            if let Some(device) = self.devices[usize::from(slot) - 1].as_mut() {
                device.notified_attach = true;
            }
            let claimed = {
                let attached = AttachedDevice { slot, route, speed, desc, config_desc: &config[..n] };
                let mut cap = SlotCap::new(self, slot, desc, speed, &config[..n], env.dma, env.clock, env.input);
                env.host.on_device_attached(attached, &mut cap)
            };
            if !claimed && summary.hid[0].is_some() {
                self.setup_hid(env, slot, &summary)
            } else {
                Ok(())
            }
        }
    }

    fn new_int<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: EndpointDesc,
        role: Role,
    ) -> Result<(usize, u8, u64), Fault> {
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

    fn setup_hub<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        route: Route,
        speed: UsbSpeed,
        endpoint: EndpointDesc,
    ) -> Result<(), (Step, Fault)> {
        let usb3 = speed.is_super();
        let n = self.control(env, slot, SetupPacket::hub_descriptor(usb3, 16)).map_err(|f| (Step::HubDescriptor, f))?.min(16);
        let mut b = [0u8; 16];
        self.xfer.read(0, &mut b[..n]);
        let mut desc = parse_hub(&b[..n]).ok_or((Step::HubDescriptor, Fault::Descriptor))?;
        desc.ports = desc.ports.min(15);
        let (index, dci, ring) = self.new_int(env, slot, endpoint, Role::Hub).map_err(|f| (Step::Endpoints, f))?;
        self.write_input(slot, 1 | 1 << dci, dci, Some(&desc), None, &[(dci, endpoint, ring)]);
        self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24).map_err(|f| (Step::Endpoints, f))?;
        if let Some(device) = self.devices[usize::from(slot) - 1].as_mut() {
            device.active_ep_mask |= 1 << dci;
        }
        if usb3 {
            self.control(env, slot, SetupPacket::hub_set_depth(route.depth)).map_err(|f| (Step::HubDepth, f))?;
        }
        for port in 1..=desc.ports {
            let _ = self.control(env, slot, SetupPacket::hub_set_port_feature(port, PORT_FEAT_POWER));
        }
        self.delay(env, u64::from(desc.power_on_ms.max(20)) * MS);
        let state = HubState { desc, usb3, pending: 0, rearm: false, rearm_at: 0, port_errors: 0, failed: 0 };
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

    fn setup_hid<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        summary: &ConfigSummary,
    ) -> Result<(), (Step, Fault)> {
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
        if let Some(device) = self.devices[usize::from(slot) - 1].as_mut() {
            device.active_ep_mask |= add & !1;
        }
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
