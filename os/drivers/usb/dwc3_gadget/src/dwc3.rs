//! The Synopsys DWC3 core as a USB 2.0 device: bring-up, events, endpoint commands and the
//! transfer rings.
//!
//! Every wait has a time limit. The caller owns the powered PHY and the port's wiring, has taken
//! the SuperSpeed side away, and never lets VBUS be driven: nothing here does.
use crate::ep0::MAX_PACKET;
use crate::usb_desc::{Pipe, Speed};
use makepad_os_core::drv::{Clock, DmaMem, Mmio};
use makepad_os_core::usb::SetupPacket;

pub const GCTL: u32 = 0xc110;
pub const GSNPSID: u32 = 0xc120;
/// The core's endpoint counts: bits 17:12 all of them, 22:18 the IN ones.
pub const GHWPARAMS3: u32 = 0xc14c;
pub const GUSB2PHYCFG: u32 = 0xc200;
pub const GUSB3PIPECTL: u32 = 0xc2c0;
pub const GEVNTADRLO: u32 = 0xc400;
pub const GEVNTADRHI: u32 = 0xc404;
pub const GEVNTSIZ: u32 = 0xc408;
pub const GEVNTCOUNT: u32 = 0xc40c;
pub const DCFG: u32 = 0xc700;
pub const DCTL: u32 = 0xc704;
pub const DEVTEN: u32 = 0xc708;
pub const DSTS: u32 = 0xc70c;
pub const DALEPENA: u32 = 0xc720;
/// Parameter 2, 1, 0 and the command, 16 bytes for each physical endpoint.
pub const DEPCMD_BLOCK: u32 = 0xc800;

pub const GCTL_HIBERNATION: u32 = 1 << 1;
pub const GCTL_CORE_RESET: u32 = 1 << 11;
pub const GCTL_ROLE: u32 = 3 << 12;
pub const GCTL_ROLE_DEVICE: u32 = 2 << 12;
/// A 16-bit UTMI bus. Clear, it is 8 bits.
pub const PHY_UTMI_16: u32 = 1 << 3;
pub const PHY_SUSPEND: u32 = 1 << 6;
pub const PHY_SLEEP: u32 = 1 << 8;
pub const PHY_TURNAROUND: u32 = 15 << 10;
/// The turnaround of a 16-bit bus.
pub const PHY_TURNAROUND_16: u32 = 5 << 10;
pub const PHY_RESET: u32 = 1 << 31;
const PIPE_SUSPEND: u32 = 1 << 17;
pub const DCFG_SPEED: u32 = 7;
pub const DCFG_ADDRESS: u32 = 127 << 3;
pub const DCFG_LPM: u32 = 1 << 22;
/// Accept and start U1 and U2.
pub const DCTL_U1_U2: u32 = 15 << 9;
pub const DCTL_L1_HIBERNATION: u32 = 1 << 18;
pub const DCTL_SOFT_RESET: u32 = 1 << 30;
pub const DCTL_RUN: u32 = 1 << 31;
pub const DSTS_HALTED: u32 = 1 << 22;
/// Disconnect, reset, connect done, link change and wake-up.
pub const DEVTEN_USED: u32 = 0x1f;
const EVENTS_MASKED: u32 = 1 << 31;
/// Of `GEVNTCOUNT`, in bytes.
const EVENTS_PENDING: u32 = 0xfffc;

const COMMAND_ACTIVE: u32 = 1 << 10;
/// With `EndTransfer`: drop the transfer's state at once.
const COMMAND_FORCE: u32 = 1 << 11;
/// With `ClearStall`, on an IN endpoint: drop a packet that still waits in the core.
pub const COMMAND_CLEAR_PENDING_IN: u32 = 1 << 11;

const PHY_RESET_NS: u64 = 100_000_000;
const RESET_LIMIT_NS: u64 = 500_000_000;
const COMMAND_LIMIT_NS: u64 = 5_000_000;
/// The core may still use a transfer's buffers for this long after `EndTransfer`.
const END_TRANSFER_NS: u64 = 100_000;
/// Before the port shows up again, so that the host sees it leave.
const DETACH_NS: u64 = 3_000_000;
/// The longest sleep while something is waited for, and the longest of a plain delay.
const POLL_NS: u64 = 1000;
const NAP_NS: u64 = 100_000;
/// A clock that shows the same time this often in a row stands still.
const CLOCK_STALLED: u32 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Command {
    SetConfig = 1,
    SetResource = 2,
    SetStall = 4,
    ClearStall = 5,
    StartTransfer = 6,
    UpdateTransfer = 7,
    EndTransfer = 8,
    StartConfig = 9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `GSNPSID` is not a DWC3 core's.
    NotDwc3(u32),
    TooFewEndpoints,
    /// The DMA memory is too short or not aligned to a page.
    Memory,
    ResetTimeout,
    RunTimeout,
    HaltTimeout,
    /// Time does not pass, so a delay the hardware needs cannot be kept.
    ClockStalled,
    CommandTimeout { endpoint: u8, command: Command },
    CommandFailed { endpoint: u8, command: Command, status: u8 },
    /// More events than the buffer holds: some are lost.
    EventOverrun,
    /// The bus came up at a speed USB 2.0 does not have, by `DSTS`.
    LinkSpeed(u8),
    /// The controller could not move the data of a pipe. Its ring started over, without what it had.
    Transfer { endpoint: u8, status: u8 },
    /// The control pipe's transfer before this one is not over.
    ControlBusy { endpoint: u8 },
}
impl Error {
    /// The first error of two steps, but `Transfer` only when nothing worse happened: after that one
    /// the port goes on.
    pub(crate) fn worse(first: Result<(), Self>, then: Result<(), Self>) -> Result<(), Self> {
        match (first, then) {
            (Err(Self::Transfer { .. }), Err(worse)) if !matches!(worse, Self::Transfer { .. }) => then,
            _ => first.and(then),
        }
    }
}

/// Device-visible memory and the barriers its order against the registers needs. The memory is
/// Normal Non-cacheable with no cacheable alias, page-aligned and zeroed, and the controller may
/// use it until a halt is confirmed.
pub trait GadgetDma: DmaMem {
    /// Everything written is visible to the controller before a later register write: `dsb sy`.
    fn before_doorbell(&self);
    /// Reads of what an ownership bit guards stay behind the read of the bit: `dsb osh`.
    fn after_ownership(&self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TrbKind {
    Normal = 1,
    ControlSetup = 2,
    /// The status stage of a transfer without data.
    ControlStatus2 = 3,
    ControlStatus3 = 4,
    ControlData = 5,
    Link = 8,
}

/// A transfer request block, as it lies in DMA memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(16))]
pub struct Trb {
    pub buffer_low: u32,
    pub buffer_high: u32,
    /// Bits 23:0 the bytes left, 31:28 how it ended.
    pub size: u32,
    pub control: u32,
}
const _: () = assert!(size_of::<Trb>() == 16 && align_of::<Trb>() == 16 && !core::mem::needs_drop::<Trb>());
impl Trb {
    pub const BYTES: usize = size_of::<Self>();
    pub const SIZE: usize = 8;
    pub const CONTROL: usize = 12;
    pub const REMAINING: u32 = 0xff_ffff;
    pub const SETUP_PENDING: u32 = 2;
    /// The controller owns the TRB.
    pub const OWNED: u32 = 1 << 0;
    pub const LAST: u32 = 1 << 1;
    pub const CHAIN: u32 = 1 << 2;
    /// A short packet ends this TRB and not the whole transfer.
    pub const CONTINUE_ON_SHORT: u32 = 1 << 3;
    pub const INTERRUPT_ON_SHORT: u32 = 1 << 10;
    pub const INTERRUPT: u32 = 1 << 11;

    pub const fn new(kind: TrbKind, buffer: u64, len: usize, flags: u32) -> Self {
        Self { buffer_low: buffer as u32, buffer_high: (buffer >> 32) as u32, size: len as u32, control: (kind as u32) << 4 | flags }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointEvent {
    TransferComplete,
    TransferInProgress,
    TransferNotReady,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Disconnect,
    Reset,
    ConnectDone,
    LinkStatus(u8),
    /// The host woke the bus up.
    Resume,
    Endpoint { endpoint: u8, kind: EndpointEvent, status: u8 },
    Other,
}
impl Event {
    pub const LINK_SUSPENDED: u8 = 3;
    pub const NOT_READY_DATA: u8 = 1;
    pub const NOT_READY_STATUS: u8 = 2;
    /// Of a transfer's end or progress: the controller could not reach the memory.
    pub const BUS_ERROR: u8 = 1;
    pub const fn decode(raw: u32) -> Self {
        if raw & 1 == 0 {
            let kind = match raw >> 6 & 15 {
                1 => EndpointEvent::TransferComplete,
                2 => EndpointEvent::TransferInProgress,
                3 => EndpointEvent::TransferNotReady,
                _ => EndpointEvent::Other,
            };
            return Self::Endpoint { endpoint: (raw >> 1 & 31) as u8, kind, status: (raw >> 12 & 15) as u8 };
        }
        match (raw & 0xff, raw >> 8 & 15) {
            (1, 0) => Self::Disconnect,
            (1, 1) => Self::Reset,
            (1, 2) => Self::ConnectDone,
            (1, 3) => Self::LinkStatus((raw >> 16 & 15) as u8),
            (1, 4) => Self::Resume,
            _ => Self::Other,
        }
    }
}

const EVENT_BYTES: usize = 4096;
/// Two TRBs for each direction of the control pipe, then its two buffers.
const EP0_TRBS: usize = EVENT_BYTES;
const EP0_OUT: usize = EP0_TRBS + 4 * Trb::BYTES;
const EP0_IN: usize = EP0_OUT + MAX_PACKET as usize;
/// The most bytes of a control data stage to the host.
pub const EP0_BYTES: usize = 256;
const RINGS: usize = EP0_IN + EP0_BYTES;

/// Where a pipe's ring lies: `trbs` TRBs, a link back to the first, then a buffer for each TRB.
#[derive(Clone, Copy)]
struct Layout {
    trbs: u8,
    buffer: u16,
    first: u32,
    buffers: u32,
}
const LAYOUT: ([Layout; Pipe::COUNT], usize) = {
    let mut rings = [Layout { trbs: 0, buffer: 0, first: 0, buffers: 0 }; Pipe::COUNT];
    let (mut at, mut i) = (RINGS, 0);
    while i < Pipe::COUNT {
        let (trbs, buffer) = match Pipe::ALL[i] {
            Pipe::EcmNotify | Pipe::AcmNotify => (4, 16),
            // A frame each, and whole packets at both speeds: the longest frame ends one buffer.
            Pipe::EcmIn | Pipe::EcmOut => (32, 1536),
            Pipe::AcmIn | Pipe::AcmOut => (8, 512),
        };
        let buffers = (at + (trbs as usize + 1) * Trb::BYTES).next_multiple_of(64);
        rings[i] = Layout { trbs, buffer, first: at as u32, buffers: buffers as u32 };
        at = (buffers + trbs as usize * buffer as usize).next_multiple_of(64);
        i += 1;
    }
    (rings, at)
};
/// The DMA memory the controller needs.
pub const DMA_BYTES: usize = LAYOUT.1;
impl Layout {
    const fn of(pipe: Pipe) -> Self {
        LAYOUT.0[pipe as usize]
    }
    fn trb(self, index: u8) -> usize {
        self.first as usize + usize::from(index) * Trb::BYTES
    }
    fn data(self, index: u8) -> usize {
        self.buffers as usize + usize::from(index) * usize::from(self.buffer)
    }
    fn after(self, index: u8, n: u8) -> u8 {
        (index + n) % self.trbs
    }
}
/// The bytes one queued piece of a pipe can have.
pub const fn buffer_bytes(pipe: Pipe) -> usize {
    Layout::of(pipe).buffer as usize
}
/// The buffers of a pipe's ring.
pub const fn ring_buffers(pipe: Pipe) -> usize {
    Layout::of(pipe).trbs as usize
}

#[derive(Clone, Copy, Default)]
struct Ring {
    /// The oldest TRB the controller has.
    next: u8,
    /// TRBs from `next` on that it has or has finished.
    count: u8,
    /// The bytes an OUT TRB asks for.
    size: u16,
    open: bool,
    /// It has not been told of new TRBs.
    grown: bool,
    /// The running transfer's.
    resource: Option<u8>,
}

/// A running transfer of the control pipe.
#[derive(Clone, Copy)]
struct Ep0Transfer {
    kind: TrbKind,
    resource: u8,
    len: u16,
    /// An empty packet follows, from a second TRB. The transfer ends with that one.
    zlp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ep0End {
    Complete,
    /// The host gave the transfer up: a new setup packet waits.
    SetupPending,
    Failed,
}
/// How a control transfer's stage ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ep0Done {
    /// Bytes of the buffer used.
    pub moved: usize,
    pub end: Ep0End,
}

/// The oldest buffer that came back from the controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filled {
    Bytes(usize),
    /// The TRB says that the transfer failed, or counts more bytes than it has. `short` is
    /// `Some(true)` on a trustworthy short packet, `Some(false)` on a full buffer, and `None`
    /// when the residual count itself is impossible.
    Damaged { short: Option<bool> },
}

/// Endpoints as the controller counts them: two for each number, OUT and then IN.
const fn physical(pipe: Pipe) -> u8 {
    let address = pipe.address();
    (address & 15) << 1 | address >> 7
}
/// The pipe of an endpoint in an event.
pub fn pipe_of(endpoint: u8) -> Option<Pipe> {
    Pipe::from_address(endpoint >> 1 | (endpoint & 1) << 7)
}
const EP0_OUT_INDEX: u8 = 0;
const EP0_IN_INDEX: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Waited {
    Done,
    TimeUp,
    Stalled,
}
/// Waits until `done`, or until `ns` have passed on the clock: `Clock::wait` may return early.
fn wait_until(clock: &impl Clock, ns: u64, nap: u64, mut done: impl FnMut() -> bool) -> Waited {
    let start = clock.now_ns();
    let (mut latest, mut still) = (start, 0);
    loop {
        if done() {
            return Waited::Done;
        }
        let now = clock.now_ns();
        let left = ns.saturating_sub(now.saturating_sub(start));
        if left == 0 {
            return Waited::TimeUp;
        }
        (latest, still) = if now > latest { (now, 0) } else { (latest, still + 1) };
        if still > CLOCK_STALLED {
            return Waited::Stalled;
        }
        clock.wait(left.min(nap));
    }
}
fn wait_for(regs: &impl Mmio, clock: &impl Clock, reg: u32, mask: u32, value: u32, ns: u64) -> bool {
    wait_until(clock, ns, POLL_NS, || regs.r32(reg) & mask == value) == Waited::Done
}
/// A delay of at least `ns`.
fn pause(clock: &impl Clock, ns: u64) -> Result<(), Error> {
    if wait_until(clock, ns, NAP_NS, || false) == Waited::TimeUp { Ok(()) } else { Err(Error::ClockStalled) }
}

/// Holds the interrupt back while events wait, or lets it through. For the interrupt handler,
/// which has the registers and nothing else.
pub fn mask_events(regs: &impl Mmio, masked: bool) {
    regs.w32(GEVNTSIZ, EVENT_BYTES as u32 | if masked { EVENTS_MASKED } else { 0 });
    let _ = regs.r32(GEVNTSIZ);
}
pub fn events_pending(regs: &impl Mmio) -> bool {
    regs.r32(GEVNTCOUNT) & EVENTS_PENDING != 0
}
/// Leaves the bus and stops all DMA, by registers alone. False when the core did not confirm it.
/// The core halts only once its events are acknowledged.
pub fn halt(regs: &impl Mmio, clock: &impl Clock) -> bool {
    regs.w32(DCTL, regs.r32(DCTL) & !DCTL_RUN);
    let halted = wait_until(clock, RESET_LIMIT_NS, POLL_NS, || {
        let pending = regs.r32(GEVNTCOUNT) & EVENTS_PENDING;
        if pending != 0 {
            regs.w32(GEVNTCOUNT, pending)
        }
        regs.r32(DSTS) & DSTS_HALTED != 0
    }) == Waited::Done;
    regs.w32(DEVTEN, 0);
    regs.w32(DALEPENA, 0);
    halted
}

pub struct Dwc3<M: Mmio, D: GadgetDma, C: Clock> {
    regs: M,
    /// There until `into_dma`.
    dma: Option<D>,
    clock: C,
    rings: [Ring; Pipe::COUNT],
    /// The running transfer of each direction of the control pipe.
    ep0: [Option<Ep0Transfer>; 2],
    /// Physical endpoints that have a transfer resource since the last `StartConfig`.
    resources: u32,
    event_offset: usize,
    /// The controller may use the memory.
    running: bool,
    /// A transfer may run that nothing here can end: only a confirmed halt helps.
    lost: bool,
}
impl<M: Mmio, D: GadgetDma, C: Clock> Dwc3<M, D, C> {
    /// Resets the core into its device role. It stays off the bus until `run`.
    pub fn new(regs: M, dma: D, clock: C) -> Result<Self, Error> {
        let id = regs.r32(GSNPSID);
        if id >> 16 != 0x5533 {
            return Err(Error::NotDwc3(id));
        }
        if dma.len() < DMA_BYTES || dma.bus() % EVENT_BYTES as u64 != 0 {
            return Err(Error::Memory);
        }
        let counts = regs.r32(GHWPARAMS3);
        // A core that does not say has them all.
        let enough = |have: u32, need: u32| have == 0 || have >= need;
        let highest = Pipe::ALL.into_iter().map(physical).max().unwrap_or(0);
        if !enough(counts >> 12 & 63, u32::from(highest) + 1) || !enough(counts >> 18 & 31, u32::from(highest / 2) + 1) {
            return Err(Error::TooFewEndpoints);
        }
        // Until the reset worked, the core may be in any state.
        let mut dev = Self {
            regs, dma: Some(dma), clock, rings: Default::default(), ep0: [None; 2], resources: 0, event_offset: 0,
            running: true, lost: false,
        };
        dev.reset()?;
        dev.running = false;
        Ok(dev)
    }
    fn dma(&self) -> &D {
        self.dma.as_ref().expect("only into_dma takes the memory")
    }
    fn modify(&self, reg: u32, clear: u32, set: u32) {
        self.regs.w32(reg, self.regs.r32(reg) & !clear | set)
    }
    fn wait_for(&self, reg: u32, mask: u32, value: u32, ns: u64) -> bool {
        wait_for(&self.regs, &self.clock, reg, mask, value, ns)
    }
    fn reset(&self) -> Result<(), Error> {
        // A loader may have left the port running. If it will not halt, the reset stops it.
        let _ = self.halt();
        // The bus width changes only while the core and the PHY are in reset.
        self.modify(GCTL, 0, GCTL_CORE_RESET);
        self.modify(GUSB2PHYCFG, 0, PHY_RESET);
        self.modify(GUSB2PHYCFG, PHY_SUSPEND | PHY_SLEEP | PHY_TURNAROUND, PHY_UTMI_16 | PHY_TURNAROUND_16);
        // USB 2.0 alone: nothing runs on the PIPE side.
        self.modify(GUSB3PIPECTL, 0, PIPE_SUSPEND);
        pause(&self.clock, PHY_RESET_NS)?;
        self.modify(GUSB2PHYCFG, PHY_RESET, 0);
        pause(&self.clock, PHY_RESET_NS)?;
        self.modify(GCTL, GCTL_CORE_RESET | GCTL_HIBERNATION | GCTL_ROLE, GCTL_ROLE_DEVICE);
        self.modify(DCTL, DCTL_RUN, DCTL_SOFT_RESET);
        if !self.wait_for(DCTL, DCTL_SOFT_RESET, 0, RESET_LIMIT_NS) {
            return Err(Error::ResetTimeout);
        }
        self.modify(DCTL, DCTL_U1_U2 | DCTL_L1_HIBERNATION, 0);
        self.modify(DCFG, DCFG_SPEED | DCFG_ADDRESS | DCFG_LPM, 0); // 0 is high speed
        Ok(())
    }
    pub fn registers(&self) -> &M {
        &self.regs
    }
    pub fn running(&self) -> bool {
        self.running
    }
    /// False once a transfer cannot be ended or a halt is not confirmed: `stop` or `run` is next.
    pub fn healthy(&self) -> bool {
        !self.lost
    }
    /// The state of the endpoints is unknown.
    pub fn give_up(&mut self) {
        self.lost = true
    }
    /// The DMA memory. The port comes back while the controller may still use it.
    pub fn into_dma(mut self) -> Result<D, Self> {
        if self.running {
            return Err(self);
        }
        self.dma.take().ok_or(self)
    }
    /// Shows the device to the host, with only the control pipe. It is off the bus after an error.
    pub fn run(&mut self) -> Result<(), Error> {
        if self.running {
            self.stop()?
        }
        let result = self.start_bus();
        if result.is_err() {
            let _ = self.stop();
        }
        result
    }
    fn start_bus(&mut self) -> Result<(), Error> {
        // From here on the controller may reach the memory, whatever fails.
        self.running = true;
        (self.rings, self.ep0, self.event_offset) = (Default::default(), [None; 2], 0);
        let events = self.dma().bus();
        self.dma().before_doorbell();
        self.regs.w32(GEVNTADRLO, events as u32);
        self.regs.w32(GEVNTADRHI, (events >> 32) as u32);
        mask_events(&self.regs, false);
        self.regs.w32(GEVNTCOUNT, self.regs.r32(GEVNTCOUNT) & EVENTS_PENDING);
        self.modify(DCFG, DCFG_ADDRESS, 0);
        self.regs.w32(DEVTEN, DEVTEN_USED);
        self.command(EP0_OUT_INDEX, Command::StartConfig, 0, 0, 0)?;
        self.resources = 0;
        for endpoint in [EP0_OUT_INDEX, EP0_IN_INDEX] {
            self.configure_ep0(endpoint, false)?
        }
        self.regs.w32(DALEPENA, 3);
        self.start_setup()?;
        self.modify(DCTL, DCTL_U1_U2, DCTL_RUN);
        if self.wait_for(DSTS, DSTS_HALTED, 0, RESET_LIMIT_NS) { Ok(()) } else { Err(Error::RunTimeout) }
    }
    /// `halt` gives the space of events back that may just have been read.
    fn halt(&self) -> bool {
        self.dma().before_doorbell();
        halt(&self.regs, &self.clock)
    }
    /// Leaves the bus. While it answers `HaltTimeout` the controller may still use the memory.
    pub fn stop(&mut self) -> Result<(), Error> {
        // A transfer that will not end is still stopped by the halt.
        let _ = self.end_all();
        if !self.halt() {
            self.lost = true;
            return Err(Error::HaltTimeout);
        }
        (self.running, self.lost) = (false, false);
        (self.rings, self.ep0) = (Default::default(), [None; 2]);
        pause(&self.clock, DETACH_NS)
    }

    // Events.

    /// How many events wait.
    pub fn pending(&self) -> Result<usize, Error> {
        let bytes = (self.regs.r32(GEVNTCOUNT) & EVENTS_PENDING) as usize;
        if bytes > EVENT_BYTES { Err(Error::EventOverrun) } else { Ok(bytes / 4) }
    }
    /// The next one of those `pending` counted.
    pub fn next_event(&mut self) -> Event {
        self.dma().after_ownership();
        let raw = self.dma().r32(self.event_offset);
        self.event_offset = (self.event_offset + 4) % EVENT_BYTES;
        Event::decode(raw)
    }
    /// Gives the space of `n` events back.
    pub fn acknowledge(&self, n: usize) {
        if n != 0 {
            // The controller may write there again: every read of them comes first.
            self.dma().before_doorbell();
            self.regs.w32(GEVNTCOUNT, (n * 4) as u32)
        }
    }

    // Commands.

    fn command(&self, endpoint: u8, command: Command, flags: u32, p0: u32, p1: u32) -> Result<u8, Error> {
        let block = DEPCMD_BLOCK + u32::from(endpoint) * 16;
        self.regs.w32(block, 0);
        self.regs.w32(block + 4, p1);
        self.regs.w32(block + 8, p0);
        self.regs.w32(block + 12, command as u32 | flags | COMMAND_ACTIVE);
        if !self.wait_for(block + 12, COMMAND_ACTIVE, 0, COMMAND_LIMIT_NS) {
            return Err(Error::CommandTimeout { endpoint, command });
        }
        let done = self.regs.r32(block + 12);
        match (done >> 12 & 15) as u8 {
            0 => Ok((done >> 16 & 127) as u8),
            status => Err(Error::CommandFailed { endpoint, command, status }),
        }
    }
    fn configure(&mut self, endpoint: u8, p0: u32, p1: u32) -> Result<(), Error> {
        self.command(endpoint, Command::SetConfig, 0, p0, p1 | u32::from(endpoint) << 25)?;
        if self.resources & 1 << endpoint == 0 {
            self.command(endpoint, Command::SetResource, 0, 1, 0)?;
            self.resources |= 1 << endpoint;
        }
        Ok(())
    }
    /// `again` changes a control pipe that is in use.
    fn configure_ep0(&mut self, endpoint: u8, again: bool) -> Result<(), Error> {
        const EVENTS: u32 = 1 << 8 | 1 << 10; // transfer complete, transfer not ready
        self.configure(endpoint, u32::from(again) << 31 | u32::from(MAX_PACKET) << 3, EVENTS)
    }
    fn start(&mut self, endpoint: u8, trb: usize) -> Result<u8, Error> {
        let at = self.dma().bus() + trb as u64;
        self.dma().before_doorbell();
        let started = self.command(endpoint, Command::StartTransfer, 0, (at >> 32) as u32, at as u32);
        // It may still start, and its resource is not known.
        self.lost |= matches!(started, Err(Error::CommandTimeout { .. }));
        started
    }
    /// The caller forgets `resource` only when this worked.
    fn end(&self, endpoint: u8, resource: u8) -> Result<(), Error> {
        self.command(endpoint, Command::EndTransfer, COMMAND_FORCE | u32::from(resource) << 16, 0, 0)?;
        pause(&self.clock, END_TRANSFER_NS)
    }
    fn publish(&self, at: usize, trb: Trb) {
        self.dma().w32(at, trb.buffer_low);
        self.dma().w32(at + 4, trb.buffer_high);
        self.dma().w32(at + Trb::SIZE, trb.size);
        // The controller may already read ahead: the ownership bit goes last.
        self.dma().before_doorbell();
        self.dma().w32(at + Trb::CONTROL, trb.control | Trb::OWNED);
    }
    fn owned(&self, at: usize) -> bool {
        self.dma().r32(at + Trb::CONTROL) & Trb::OWNED != 0
    }

    // The bus.

    pub fn set_address(&self, address: u8) {
        self.modify(DCFG, DCFG_ADDRESS, u32::from(address) << 3)
    }
    /// The bus is up: takes the control pipe along to its speed.
    pub fn connected(&mut self) -> Result<Speed, Error> {
        let speed = match self.regs.r32(DSTS) & 7 {
            0 => Speed::High,
            1 | 3 => Speed::Full,
            other => return Err(Error::LinkSpeed(other as u8)),
        };
        for endpoint in [EP0_OUT_INDEX, EP0_IN_INDEX] {
            self.configure_ep0(endpoint, true)?
        }
        Ok(speed)
    }
    /// Ends every transfer and takes all pipes but the control one away. All are tried; the first
    /// error counts.
    pub fn end_all(&mut self) -> Result<(), Error> {
        let closed = self.close_all();
        closed.and(self.end_ep0())
    }
    /// Takes all pipes but the control one away.
    pub fn close_all(&mut self) -> Result<(), Error> {
        let mut result = Ok(());
        for pipe in Pipe::ALL {
            result = result.and(self.close(pipe));
        }
        result
    }

    // The control pipe.

    /// The first TRB of a direction of the control pipe.
    const fn ep0_trb(endpoint: u8) -> usize {
        EP0_TRBS + endpoint as usize * 2 * Trb::BYTES
    }
    /// Ends the data and status stages. A TRB that waits for a setup packet stays: the controller
    /// allows no end to it, and it serves the next packet after a bus reset too.
    pub fn end_ep0(&mut self) -> Result<(), Error> {
        let mut result = Ok(());
        for endpoint in [EP0_OUT_INDEX, EP0_IN_INDEX] {
            let slot = usize::from(endpoint);
            let Some(transfer) = self.ep0[slot].filter(|t| t.kind != TrbKind::ControlSetup) else { continue };
            // One that is over has given its resource back; its event may still be on the way.
            let ended = match self.ep0_size(endpoint, transfer.zlp) {
                None => self.end(endpoint, transfer.resource),
                Some(_) => Ok(()),
            };
            if ended.is_ok() || self.ep0_size(endpoint, transfer.zlp).is_some() {
                self.ep0[slot] = None
            } else {
                result = result.and(ended)
            }
        }
        result
    }
    /// A transfer of that direction runs.
    pub fn ep0_armed(&self, endpoint: u8) -> bool {
        self.ep0.get(usize::from(endpoint)).is_some_and(Option::is_some)
    }
    /// The controller owns the TRBs and the buffer of a running transfer.
    fn ep0_free(&self, endpoint: u8) -> Result<(), Error> {
        if self.ep0_armed(endpoint) { Err(Error::ControlBusy { endpoint }) } else { Ok(()) }
    }
    fn start_ep0(&mut self, endpoint: u8, kind: TrbKind, buffer: usize, len: usize, zlp: bool) -> Result<(), Error> {
        self.ep0_free(endpoint)?;
        let at = Self::ep0_trb(endpoint);
        let (buffer, end) = (self.dma().bus() + buffer as u64, Trb::INTERRUPT | Trb::LAST);
        if zlp {
            self.publish(at + Trb::BYTES, Trb::new(kind, buffer, 0, end))
        }
        self.publish(at, Trb::new(kind, buffer, len, if zlp { Trb::CHAIN } else { end }));
        let resource = self.start(endpoint, at)?;
        self.ep0[usize::from(endpoint)] = Some(Ep0Transfer { kind, resource, len: len as u16, zlp });
        Ok(())
    }
    /// Waits for the next setup packet, unless that is under way.
    pub fn start_setup(&mut self) -> Result<(), Error> {
        if self.ep0[usize::from(EP0_OUT_INDEX)].is_some_and(|t| t.kind == TrbKind::ControlSetup) {
            return Ok(());
        }
        self.start_ep0(EP0_OUT_INDEX, TrbKind::ControlSetup, EP0_OUT, 8, false)
    }
    pub fn start_data_in(&mut self, data: &[u8], zlp: bool) -> Result<(), Error> {
        self.ep0_free(EP0_IN_INDEX)?;
        let data = &data[..data.len().min(EP0_BYTES)];
        self.dma().write(EP0_IN, data);
        self.start_ep0(EP0_IN_INDEX, TrbKind::ControlData, EP0_IN, data.len(), zlp)
    }
    /// Takes one packet: the requests with data for the device have no more.
    pub fn start_data_out(&mut self) -> Result<(), Error> {
        self.start_ep0(EP0_OUT_INDEX, TrbKind::ControlData, EP0_OUT, MAX_PACKET.into(), false)
    }
    /// The host asked for the status stage. `three`: a data stage came before it.
    pub fn start_status(&mut self, to_host: bool, three: bool) -> Result<(), Error> {
        let kind = if three { TrbKind::ControlStatus3 } else { TrbKind::ControlStatus2 };
        self.start_ep0(if to_host { EP0_IN_INDEX } else { EP0_OUT_INDEX }, kind, EP0_OUT, 0, false)
    }
    /// How the controller left the transfer: the bytes of the first TRB, and the status of the TRB
    /// that ended it. `None` while it runs.
    fn ep0_size(&self, endpoint: u8, zlp: bool) -> Option<u32> {
        let size = |at| {
            if self.owned(at) {
                return None;
            }
            self.dma().after_ownership();
            Some(self.dma().r32(at + Trb::SIZE))
        };
        let first = size(Self::ep0_trb(endpoint))?;
        // The host may give up before the empty packet, or at it.
        if !zlp || first >> 28 != 0 {
            return Some(first);
        }
        let last = size(Self::ep0_trb(endpoint) + Trb::BYTES)?;
        Some(first & Trb::REMAINING | last & !Trb::REMAINING)
    }
    /// The stage that a completion event with `status` ends; `None` for an event of a transfer
    /// ended before.
    pub fn finish_ep0(&mut self, endpoint: u8, status: u8) -> Option<Ep0Done> {
        let slot = usize::from(endpoint);
        let transfer = self.ep0.get(slot).copied().flatten()?;
        let size = self.ep0_size(endpoint, transfer.zlp)?;
        self.ep0[slot] = None;
        let moved = usize::from(transfer.len).checked_sub((size & Trb::REMAINING) as usize);
        let end = match (size >> 28, moved) {
            (Trb::SETUP_PENDING, _) => Ep0End::SetupPending,
            (0, Some(_)) if status & Event::BUS_ERROR == 0 => Ep0End::Complete,
            _ => Ep0End::Failed,
        };
        Some(Ep0Done { moved: moved.unwrap_or(0), end })
    }
    pub fn setup_packet(&self) -> SetupPacket {
        SetupPacket::from_u64(self.dma().r64(EP0_OUT))
    }
    pub fn read_ep0(&self, out: &mut [u8]) {
        self.dma().read(EP0_OUT, out)
    }
    /// Refuses the host's request and waits for its next one.
    pub fn stall_ep0(&mut self) -> Result<(), Error> {
        self.end_ep0()?;
        self.command(EP0_OUT_INDEX, Command::SetStall, 0, 0, 0)?;
        self.start_setup()
    }

    // The other pipes.

    /// The host chose a configuration: transfer resources are given out again, after the control
    /// pipe's two. No pipe is open.
    pub fn begin_configuration(&mut self) -> Result<(), Error> {
        self.command(EP0_OUT_INDEX, Command::StartConfig, 2 << 16, 0, 0)?;
        self.resources = 3;
        Ok(())
    }
    /// Sets a closed pipe up with an empty ring.
    pub fn open(&mut self, pipe: Pipe, speed: Speed) -> Result<(), Error> {
        // Transfer in progress, and complete: a ring's transfer has no end, so that one is a fault.
        const EVENTS: u32 = 1 << 8 | 1 << 9;
        self.close(pipe)?;
        let endpoint = physical(pipe);
        // Each IN endpoint has a FIFO of its own, by its number.
        let fifo = if pipe.is_in() { u32::from(endpoint / 2) } else { 0 };
        // Bulk is 2 and interrupt 3. Both speeds' notification intervals are 2^8 microframes.
        let (kind, interval) = if pipe.is_notify() { (3, 8) } else { (2, 0) };
        self.configure(endpoint, fifo << 17 | u32::from(pipe.packet(speed)) << 3 | kind << 1, interval << 16 | EVENTS)?;
        let ring = Layout::of(pipe);
        // No short packet need end what a host writes to the port, so each packet counts there.
        let size = if pipe == Pipe::AcmOut { pipe.packet(speed) } else { ring.buffer };
        self.rings[pipe as usize] = Ring { open: true, size, ..Default::default() };
        self.modify(DALEPENA, 0, 1 << endpoint);
        let first = self.dma().bus() + u64::from(ring.first);
        self.publish(ring.trb(ring.trbs), Trb::new(TrbKind::Link, first, 0, 0));
        self.rewind(pipe);
        self.kick(pipe)
    }
    /// After an error the pipe is still open, for another try.
    pub fn close(&mut self, pipe: Pipe) -> Result<(), Error> {
        if self.rings[pipe as usize].open {
            self.end_ring(pipe)?;
            self.modify(DALEPENA, 1 << physical(pipe), 0);
            self.rings[pipe as usize] = Ring::default();
        }
        Ok(())
    }
    /// Ends the pipe's transfer. Its resource is known until that worked.
    fn end_ring(&mut self, pipe: Pipe) -> Result<(), Error> {
        if let Some(resource) = self.rings[pipe as usize].resource {
            self.end(physical(pipe), resource)?;
            self.rings[pipe as usize].resource = None;
        }
        Ok(())
    }
    /// The host halts the pipe, or clears a halt: data starts over then, from an empty ring.
    pub fn set_halt(&mut self, pipe: Pipe, halted: bool) -> Result<(), Error> {
        if halted {
            return self.command(physical(pipe), Command::SetStall, 0, 0, 0).map(drop);
        }
        self.end_ring(pipe)?;
        let flags = if pipe.is_in() { COMMAND_CLEAR_PENDING_IN } else { 0 };
        self.command(physical(pipe), Command::ClearStall, flags, 0, 0)?;
        self.rewind(pipe);
        self.kick(pipe)
    }
    /// Drops what an open pipe's ring holds. The next `kick` starts it again.
    pub fn restart(&mut self, pipe: Pipe) -> Result<(), Error> {
        if self.rings[pipe as usize].open {
            self.end_ring(pipe)?;
            self.rewind(pipe)
        }
        Ok(())
    }
    /// The controller ended the pipe's transfer by itself, and its resource with it. The next
    /// `kick` starts another one where this one stopped.
    pub fn transfer_over(&mut self, pipe: Pipe) {
        let state = &mut self.rings[pipe as usize];
        if state.open {
            (state.resource, state.grown) = (None, true)
        }
    }
    /// No transfer runs. An OUT ring offers all its buffers; an IN ring has nothing to send.
    fn rewind(&mut self, pipe: Pipe) {
        let ring = Layout::of(pipe);
        for index in 0..ring.trbs {
            if pipe.is_in() {
                self.dma().w32(ring.trb(index) + Trb::CONTROL, 0)
            } else {
                self.arm(pipe, index)
            }
        }
        let state = &mut self.rings[pipe as usize];
        (state.next, state.resource) = (0, None);
        (state.count, state.grown) = if pipe.is_in() { (0, false) } else { (ring.trbs, true) };
    }
    /// Offers a buffer for data from the host.
    fn arm(&self, pipe: Pipe, index: u8) {
        const FLAGS: u32 = Trb::CONTINUE_ON_SHORT | Trb::INTERRUPT_ON_SHORT | Trb::INTERRUPT;
        let ring = Layout::of(pipe);
        let buffer = self.dma().bus() + ring.data(index) as u64;
        self.publish(ring.trb(index), Trb::new(TrbKind::Normal, buffer, self.rings[pipe as usize].size.into(), FLAGS))
    }
    /// Tells the controller of the TRBs added since the last time.
    pub fn kick(&mut self, pipe: Pipe) -> Result<(), Error> {
        let ring = self.rings[pipe as usize];
        if !ring.grown {
            return Ok(());
        }
        let resource = match ring.resource {
            // Behind the TRBs that are done and wait to be taken. Without one it has to wait too.
            None => match self.first_owned(pipe) {
                Some(trb) => Some(self.start(physical(pipe), trb)?),
                None => None,
            },
            Some(resource) => {
                self.dma().before_doorbell();
                self.command(physical(pipe), Command::UpdateTransfer, u32::from(resource) << 16, 0, 0)?;
                Some(resource)
            }
        };
        let state = &mut self.rings[pipe as usize];
        (state.resource, state.grown) = (resource, false);
        Ok(())
    }
    fn first_owned(&self, pipe: Pipe) -> Option<usize> {
        let (ring, state) = (Layout::of(pipe), self.rings[pipe as usize]);
        let first = (0..state.count).map(|n| ring.trb(ring.after(state.next, n))).find(|&trb| self.owned(trb));
        self.dma().after_ownership();
        first
    }
    /// Frees the buffers of an IN pipe that the controller is done with, and answers how many of
    /// them it did not send whole.
    pub fn reap_in(&mut self, pipe: Pipe) -> u32 {
        let ring = Layout::of(pipe);
        let mut state = self.rings[pipe as usize];
        let mut failed = 0;
        while state.count != 0 && !self.owned(ring.trb(state.next)) {
            self.dma().after_ownership();
            let size = self.dma().r32(ring.trb(state.next) + Trb::SIZE);
            failed += u32::from(size >> 28 != 0 || size & Trb::REMAINING != 0);
            (state.next, state.count) = (ring.after(state.next, 1), state.count - 1);
        }
        self.rings[pipe as usize] = state;
        failed
    }
    /// Queues `data`, at most `buffer_bytes`, and an empty packet after it with `zlp`. False when
    /// the ring has no room; `reap_in` makes some. `kick` sends it.
    pub fn queue_in(&mut self, pipe: Pipe, data: &[u8], zlp: bool) -> bool {
        let ring = Layout::of(pipe);
        let mut state = self.rings[pipe as usize];
        let need = 1 + u8::from(zlp);
        let fits = state.open && data.len() <= ring.buffer.into() && state.count + need <= ring.trbs;
        if fits {
            for (n, data) in [data, &[]].into_iter().take(need.into()).enumerate() {
                let index = ring.after(state.next, state.count + n as u8);
                if !data.is_empty() {
                    self.dma().write(ring.data(index), data)
                }
                let buffer = self.dma().bus() + ring.data(index) as u64;
                self.publish(ring.trb(index), Trb::new(TrbKind::Normal, buffer, data.len(), Trb::INTERRUPT));
            }
            state.count += need;
            state.grown = true;
        }
        self.rings[pipe as usize] = state;
        fits
    }
    /// The oldest buffer the host filled, or ended with a short packet.
    pub fn out_ready(&self, pipe: Pipe) -> Option<Filled> {
        let (ring, state) = (Layout::of(pipe), &self.rings[pipe as usize]);
        if !state.open || self.owned(ring.trb(state.next)) {
            return None;
        }
        self.dma().after_ownership();
        let size = self.dma().r32(ring.trb(state.next) + Trb::SIZE);
        let left = size & Trb::REMAINING;
        let filled = usize::from(state.size).checked_sub(left as usize);
        Some(filled.filter(|_| size >> 28 == 0).map_or(
            Filled::Damaged { short: filled.map(|_| left != 0) },
            Filled::Bytes,
        ))
    }
    /// Reads from the buffer that `out_ready` answered for.
    pub fn read_out(&self, pipe: Pipe, offset: usize, out: &mut [u8]) {
        self.dma().read(Layout::of(pipe).data(self.rings[pipe as usize].next) + offset, out)
    }
    /// Offers that buffer to the host again. `kick` tells the controller.
    pub fn release_out(&mut self, pipe: Pipe) {
        let index = self.rings[pipe as usize].next;
        self.arm(pipe, index);
        let state = &mut self.rings[pipe as usize];
        (state.next, state.grown) = (Layout::of(pipe).after(index, 1), true);
    }
}
impl<M: Mmio, D: GadgetDma, C: Clock> Drop for Dwc3<M, D, C> {
    fn drop(&mut self) {
        if self.running && !self.halt() {
            // The controller may still write there: nobody else may ever get the memory.
            core::mem::forget(self.dma.take())
        }
    }
}
