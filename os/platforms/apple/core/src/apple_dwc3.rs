//! DWC3 peripheral-mode wire formats and a CDC ACM function for stage-1.
//! The containing crate is `#![no_std]`. MMIO, DMA publication and transfer
//! completion belong to the hardware caller.
#![forbid(unsafe_code)]

use makepad_os_core::arm64::ImageHeader;
use makepad_os_core::dtb::DtbView;
use makepad_os_core::ota::{OtaAck, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_ACK_LEN, OTA_FLAG_EXPECT_ACK};
use makepad_os_core::usb::SetupPacket;

pub const GCTL: u32 = 0xc110;
pub const GCTL_PRTCAPDIR: u32 = 3 << 12;
pub const GCTL_DEVICE: u32 = 2 << 12;
pub const GSNPSID: u32 = 0xc120;
pub const GEVNTADRLO: u32 = 0xc400;
pub const GEVNTADRHI: u32 = 0xc404;
pub const GEVNTSIZ: u32 = 0xc408;
pub const GEVNTCOUNT: u32 = 0xc40c;
pub const DCFG: u32 = 0xc700;
pub const DCFG_HS: u32 = 0;
pub const DCTL: u32 = 0xc704;
pub const DCTL_CSFTRST: u32 = 1 << 30;
pub const DCTL_RUN_STOP: u32 = 1 << 31;
pub const DEVTEN: u32 = 0xc708;
pub const DSTS: u32 = 0xc70c;
pub const DALEPENA: u32 = 0xc720;
pub const fn known_core(id: u32) -> bool {
    matches!(id >> 16, 0x5533 | 0x3331 | 0x3332)
}

/// Offsets in PAR2, PAR1, PAR0, CMD write order.
pub const fn depcmd_regs(ep: u8) -> [u32; 4] {
    let base = 0xc800 + 16 * ep as u32;
    [base, base + 4, base + 8, base + 12]
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrbKind {
    Normal = 1,
    ControlSetup = 2,
    ControlStatus2 = 3,
    ControlStatus3 = 4,
    ControlData = 5,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Trb {
    pub buffer: u64,
    pub size: u32,
    pub control: u32,
}
impl Trb {
    /// One last, interrupting, hardware-owned TRB. DMA ownership is published by the caller.
    pub fn transfer(buffer: u64, bytes: u32, kind: TrbKind) -> Option<Self> {
        let control = 1 | 2 | (1 << 11) | ((kind as u32) << 4);
        (bytes <= 0x00ff_ffff).then_some(Self { buffer, size: bytes, control })
    }
    pub fn encode(self) -> [u8; 16] {
        let mut b = [0; 16];
        b[..8].copy_from_slice(&self.buffer.to_le_bytes());
        b[8..12].copy_from_slice(&self.size.to_le_bytes());
        b[12..].copy_from_slice(&self.control.to_le_bytes());
        b
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        Some(Self {
            buffer: u64::from_le_bytes(b.get(..8)?.try_into().ok()?),
            size: u32::from_le_bytes(b.get(8..12)?.try_into().ok()?),
            control: u32::from_le_bytes(b.get(12..16)?.try_into().ok()?),
        })
    }
    pub fn residual(self) -> u32 { self.size & 0x00ff_ffff }
    pub fn status(self) -> u8 { (self.size >> 28) as u8 }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dwc3Event {
    Disconnect,
    UsbReset,
    ConnectDone,
    Complete { ep: u8, status: u8, parameter: u16 },
    NotReady { ep: u8, status: u8 },
    Other(u32),
}
impl Dwc3Event {
    pub fn decode(raw: u32) -> Self {
        if raw & 1 != 0 {
            if raw & 0xfe != 0 {
                return Self::Other(raw);
            }
            return match (raw >> 8) & 15 {
                0 => Self::Disconnect,
                1 => Self::UsbReset,
                2 => Self::ConnectDone,
                _ => Self::Other(raw),
            };
        }
        let ep = ((raw >> 1) & 31) as u8;
        let status = ((raw >> 12) & 15) as u8;
        match (raw >> 6) & 15 {
            1 => Self::Complete { ep, status, parameter: (raw >> 16) as u16 },
            3 => Self::NotReady { ep, status },
            _ => Self::Other(raw),
        }
    }
}

pub const fn device_descriptor(vid: u16, pid: u16) -> [u8; 18] {
    let [vl, vh] = vid.to_le_bytes();
    let [pl, ph] = pid.to_le_bytes();
    [18, 1, 0, 2, 0xef, 2, 1, 64, vl, vh, pl, ph, 0, 1, 1, 2, 3, 1]
}
#[rustfmt::skip]
pub const CDC_CONFIG: [u8;75] = [
    9,2,75,0,2,1,0,0x80,50,       // configuration
    8,11,0,2,2,2,0,0,             // interface association
    9,4,0,0,1,2,2,0,0,            // ACM control
    5,0x24,0,0x10,1,              // CDC 1.10
    5,0x24,1,0,1,                 // call management, data interface 1
    4,0x24,2,2,                   // ACM line coding + control line state
    5,0x24,6,0,1,                 // union, master 0 and slave 1
    7,5,0x82,3,16,0,8,            // interrupt IN
    9,4,1,0,2,0x0a,0,0,0,         // CDC data
    7,5,0x01,2,0,2,0,             // HS bulk OUT
    7,5,0x81,2,0,2,0,             // HS bulk IN
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DepCommand {
    pub ep: u8,
    pub par0: u32,
    pub par1: u32,
    pub par2: u32,
    pub cmd: u32,
}
impl DepCommand {
    fn new(ep: u8, opcode: u32, par0: u32, par1: u32) -> Self {
        Self { ep, par0, par1, par2: 0, cmd: opcode | (1 << 10) }
    }
    pub fn start_transfer(ep: u8, trb_iova: u64) -> Self {
        Self::new(ep, 6, (trb_iova >> 32) as u32, trb_iova as u32)
    }
    pub fn end_transfer(ep: u8, resource: u8) -> Option<Self> {
        (resource < 128).then(|| Self::new(ep, 8 | (1 << 11) | ((resource as u32) << 16), 0, 0))
    }
    fn configure(ep: u8, ep_type: u32, mps: u32, interval: u32, modify: bool) -> Self {
        let fifo = if ep & 1 != 0 { u32::from(ep >> 1) } else { 0 };
        let p0 = (u32::from(modify) << 31) | (fifo << 17) | (mps << 3) | (ep_type << 1);
        let p1 = (u32::from(ep) << 25) | (interval << 16) | (1 << 10) | (1 << 8);
        Self::new(ep, 1, p0, p1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlBuffer<'a> {
    In(&'a [u8]),
    Out(u16),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GadgetOp<'a> {
    Command(DepCommand),
    /// Copy IN bytes to DMA, or prepare the OUT buffer (round DATA OUT capacity
    /// up to EP0 MPS). Publish the TRB, then issue STARTTRANSFER on this ep.
    Transfer { ep: u8, kind: TrbKind, data: ControlBuffer<'a> },
    Address(u8),
    EnableEndpoints(u32),
    /// Finish active transfers by their recorded DWC3 resource IDs.
    CancelTransfers,
    CancelDataTransfers,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    None,
    Address(u8),
    Config(u8),
    Halt(u8, bool),
    ControlLines(u16),
    LineCoding([u8; 7]),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase { Idle, Setup, DataIn, LineOut, WaitStatus, Status }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usb2Speed { High, Full }
impl Usb2Speed {
    pub fn from_dsts(dsts: u32) -> Option<Self> {
        match dsts & 7 {
            0 => Some(Self::High),
            1 | 3 => Some(Self::Full),
            _ => None,
        }
    }
}

pub struct Ep0 {
    vid: u16,
    pid: u16,
    phase: Phase,
    status_ep: u8,
    three_stage: bool,
    change: Change,
    pub address: u8,
    pub configuration: u8,
    pub line_coding: [u8; 7],
    pub control_lines: u16,
    halted: u32,
    reply: [u8; 75],
    /// On CONNECTDONE, set this from DSTS before passing the event to the FSM.
    pub speed: Usb2Speed,
}

impl Ep0 {
    /// The board integration supplies its USB vendor and product IDs.
    pub const fn new(vid: u16, pid: u16) -> Self {
        Self {
            vid, pid,
            phase: Phase::Idle,
            status_ep: 0,
            three_stage: false,
            change: Change::None,
            address: 0,
            configuration: 0,
            line_coding: [0, 0xc2, 1, 0, 0, 0, 8],
            control_lines: 0,
            halted: 0,
            reply: [0; 75],
            speed: Usb2Speed::High,
        }
    }
    pub const fn setup_armed(&self) -> bool { matches!(self.phase, Phase::Setup) }
    fn arm_setup(&mut self, emit: &mut impl FnMut(GadgetOp)) {
        self.phase = Phase::Setup;
        emit(GadgetOp::Transfer { ep: 0, kind: TrbKind::ControlSetup, data: ControlBuffer::Out(8) });
    }
    /// Configure EP0 and arm SETUP before RUN_STOP, once per controller initialization.
    pub fn start(&mut self, mut emit: impl FnMut(GadgetOp)) {
        *self = Self::new(self.vid, self.pid);
        emit(GadgetOp::Command(DepCommand::new(0, 9, 0, 0)));
        for ep in 0..=1 {
            emit(GadgetOp::Command(DepCommand::configure(ep, 0, 64, 0, false)));
            emit(GadgetOp::Command(DepCommand::new(ep, 2, 1, 0)));
        }
        emit(GadgetOp::EnableEndpoints(3));
        self.arm_setup(&mut emit);
    }
    fn stall(&mut self, emit: &mut impl FnMut(GadgetOp)) {
        self.abort(emit);
        emit(GadgetOp::Command(DepCommand::new(0, 4, 0, 0)));
        self.arm_setup(emit);
    }
    fn descriptor(&mut self, value: u16, lang: u16) -> Option<usize> {
        let (kind, index) = ((value >> 8) as u8, value as u8);
        match (kind, index, lang) {
            (1, 0, 0) => {
                self.reply[..18].copy_from_slice(&device_descriptor(self.vid, self.pid));
                Some(18)
            }
            (2, 0, 0) | (7, 0, 0) => {
                self.reply = CDC_CONFIG;
                self.reply[1] = kind;
                if (kind == 7) == (self.speed == Usb2Speed::High) {
                    self.reply[51] = 16;
                    self.reply[65..67].copy_from_slice(&64u16.to_le_bytes());
                    self.reply[72..74].copy_from_slice(&64u16.to_le_bytes());
                }
                Some(self.reply.len())
            }
            (6, 0, 0) => {
                self.reply[..10].copy_from_slice(&[10, 6, 0, 2, 0xef, 2, 1, 64, 1, 0]);
                Some(10)
            }
            (3, 0, 0) => {
                self.reply[..4].copy_from_slice(&[4, 3, 9, 4]);
                Some(4)
            }
            (3, 1..=3, 0x0409) => {
                let text: &[u8] = match index {
                    1 => b"Makepad",
                    2 => b"Makepad Stage-1",
                    _ => b"MAKEPAD1",
                };
                let len = 2 + 2 * text.len();
                self.reply[..2].copy_from_slice(&[len as u8, 3]);
                for (pair, ch) in self.reply[2..len].chunks_exact_mut(2).zip(text) {
                    pair.copy_from_slice(&[*ch, 0]);
                }
                Some(len)
            }
            _ => None,
        }
    }
    fn setup(&mut self, packet: SetupPacket, emit: &mut impl FnMut(GadgetOp)) {
        let SetupPacket { request_type, request, value, index, length } = packet;
        self.change = Change::None;
        self.three_stage = length != 0;
        self.status_ep = u8::from(!packet.device_to_host() || length == 0);
        let configured = self.configuration == 1;
        let endpoint = match index {
            0 | 0x80 => Some(0), // the two directions of the default control pipe
            0x01 if configured => Some(2),
            0x81 if configured => Some(3),
            0x82 if configured => Some(5),
            _ => None,
        };
        let len = match (request_type, request, value, index, length) {
            (0x80, 6, _, _, _) => self.descriptor(value, index),
            (0x00, 5, 0..=127, 0, 0) if !configured => {
                self.change = Change::Address(value as u8);
                Some(0)
            }
            (0x00, 9, 0..=1, 0, 0) if self.address != 0 => {
                self.change = Change::Config(value as u8);
                Some(0)
            }
            (0x80, 8, 0, 0, 1) => {
                self.reply[0] = self.configuration;
                Some(1)
            }
            (0x80, 0, 0, 0, 2) | (0x81, 0, 0, 0..=1, 2) if configured || request_type == 0x80 => {
                self.reply[..2].fill(0);
                Some(2)
            }
            (0x82, 0, 0, _, 2) if endpoint.is_some() => {
                self.reply[..2].copy_from_slice(&((self.halted >> endpoint.unwrap_or(0) & 1) as u16).to_le_bytes());
                Some(2)
            }
            (0x02, 1 | 3, 0, _, 0) if endpoint.is_some_and(|e| e >= 2) => {
                self.change = Change::Halt(endpoint.unwrap_or(0), request == 3);
                Some(0)
            }
            (0x81, 10, 0, 0..=1, 1) if configured => {
                self.reply[0] = 0;
                Some(1)
            }
            (0x01, 11, 0, 0..=1, 0) if configured => Some(0),
            (0x21, 0x20, 0, 0, 7) if configured => {
                self.phase = Phase::LineOut;
                emit(GadgetOp::Transfer { ep: 0, kind: TrbKind::ControlData, data: ControlBuffer::Out(7) });
                return;
            }
            (0xa1, 0x21, 0, 0, 7) if configured => {
                self.reply[..7].copy_from_slice(&self.line_coding);
                Some(7)
            }
            (0x21, 0x22, 0..=3, 0, 0) if configured => {
                self.change = Change::ControlLines(value);
                Some(0)
            }
            _ => None,
        };
        let Some(len) = len else {
            return self.stall(emit);
        };
        if length == 0 {
            self.phase = Phase::WaitStatus;
        } else {
            self.phase = Phase::DataIn;
            let data = ControlBuffer::In(&self.reply[..len.min(length.into())]);
            emit(GadgetOp::Transfer { ep: 1, kind: TrbKind::ControlData, data });
        }
    }
    fn configure_data(&self, old: u8, new: u8, emit: &mut impl FnMut(GadgetOp)) {
        if old != 0 {
            emit(GadgetOp::CancelDataTransfers);
            emit(GadgetOp::EnableEndpoints(3));
        }
        if new == 1 {
            emit(GadgetOp::Command(DepCommand::new(0, 9 | (2 << 16), 0, 0)));
            let (bulk_mps, intr_interval) = if self.speed == Usb2Speed::High { (512, 7) } else { (64, 0) };
            for (ep, ty, mps, interval) in [(2, 2, bulk_mps, 0), (3, 2, bulk_mps, 0), (5, 3, 16, intr_interval)] {
                emit(GadgetOp::Command(DepCommand::configure(ep, ty, mps, interval, false)));
                emit(GadgetOp::Command(DepCommand::new(ep, 2, 1, 0)));
            }
        }
        emit(GadgetOp::EnableEndpoints(if new == 1 { 0x2f } else { 3 }));
    }
    fn abort(&mut self, emit: &mut impl FnMut(GadgetOp)) {
        match (self.phase, self.change) {
            (Phase::Status, Change::Config(c)) => {
                self.configure_data(c, self.configuration, emit);
                for ep in [2, 3, 5] {
                    if self.halted & (1 << ep) != 0 {
                        emit(GadgetOp::Command(DepCommand::new(ep, 4, 0, 0)));
                    }
                }
            }
            (Phase::Status, Change::Address(_)) => emit(GadgetOp::Address(self.address)), // undo early DevAddr
            _ => {}
        }
        self.change = Change::None;
    }
    fn commit(&mut self, emit: &mut impl FnMut(GadgetOp)) {
        match self.change {
            Change::Address(a) => self.address = a, // DCFG.DevAddr already programmed before Status IN
            Change::Config(c) => {
                self.configuration = c;
                self.halted = 0;
            }
            Change::Halt(ep, halt) => {
                self.halted = (self.halted & !(1 << ep)) | (u32::from(halt) << ep);
                emit(GadgetOp::Command(DepCommand::new(ep, if halt { 4 } else { 5 }, 0, 0)));
            }
            Change::ControlLines(s) => self.control_lines = s,
            Change::LineCoding(c) => self.line_coding = c,
            Change::None => {}
        }
        self.change = Change::None;
    }
    /// For an OUT completion, pass only bytes received (programmed length less
    /// TRB residual). An IN completion takes an empty slice. Pass the completed
    /// TRB status nibble for a completion and zero for other events.
    pub fn event(&mut self, event: Dwc3Event, trb_status: u8, received: &[u8], mut emit: impl FnMut(GadgetOp)) {
        match event {
            Dwc3Event::UsbReset => {
                // An armed EP0 SETUP stays armed across a bus reset: cancel only what is in flight.
                let setup_armed = self.setup_armed();
                emit(if setup_armed { GadgetOp::CancelDataTransfers } else { GadgetOp::CancelTransfers });
                *self = Self::new(self.vid, self.pid);
                emit(GadgetOp::Address(0));
                emit(GadgetOp::EnableEndpoints(3));
                if setup_armed {
                    self.phase = Phase::Setup;
                } else {
                    self.arm_setup(&mut emit);
                }
            }
            Dwc3Event::Disconnect => {
                emit(GadgetOp::CancelTransfers);
                *self = Self::new(self.vid, self.pid);
                emit(GadgetOp::Address(0));
                emit(GadgetOp::EnableEndpoints(3));
            }
            Dwc3Event::ConnectDone => {
                for ep in 0..=1 {
                    emit(GadgetOp::Command(DepCommand::configure(ep, 0, 64, 0, true)));
                }
            }
            Dwc3Event::Complete { ep: 0..=1, .. } if trb_status == 2 => {
                // A new SETUP superseded the previous data/status stage.
                self.abort(&mut emit);
                self.arm_setup(&mut emit);
            }
            Dwc3Event::Complete { ep: 0..=1, status, .. } if status & 1 != 0 || trb_status != 0 => {
                self.stall(&mut emit)
            }
            Dwc3Event::Complete { ep, .. } => match (self.phase, ep) {
                (Phase::Setup, 0) => match received.try_into() {
                    Ok(bytes) => self.setup(SetupPacket::from_u64(u64::from_le_bytes(bytes)), &mut emit),
                    Err(_) => self.stall(&mut emit),
                },
                (Phase::DataIn, 1) => self.phase = Phase::WaitStatus,
                (Phase::LineOut, 0) => match <[u8; 7]>::try_from(received) {
                    Ok(c) if c[4] <= 2 && c[5] <= 4 && matches!(c[6], 5..=8 | 16) => {
                        self.change = Change::LineCoding(c);
                        self.phase = Phase::WaitStatus;
                    }
                    _ => self.stall(&mut emit),
                },
                (Phase::Status, _) if ep == self.status_ep => {
                    self.commit(&mut emit);
                    self.arm_setup(&mut emit);
                }
                _ => {}
            },
            Dwc3Event::NotReady { ep, status }
                if self.phase == Phase::WaitStatus && ep == self.status_ep && status & 3 == 2 =>
            {
                // DCFG.DevAddr goes in before the Status stage; DWC3 switches on the host's ACK.
                match self.change {
                    Change::Address(a) => emit(GadgetOp::Address(a)),
                    Change::Config(c) => self.configure_data(self.configuration, c, &mut emit),
                    _ => {}
                }
                self.phase = Phase::Status;
                let kind = if self.three_stage { TrbKind::ControlStatus3 } else { TrbKind::ControlStatus2 };
                let data = if ep == 0 { ControlBuffer::Out(0) } else { ControlBuffer::In(&[]) };
                emit(GadgetOp::Transfer { ep, kind, data });
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterAck<'a> {
    None,
    SendAdt(&'a [u8]),
    Jump,
    Reboot,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkReply<'a> {
    pub ack: [u8; OTA_ACK_LEN],
    /// Execute only after the bulk IN ACK's successful XferComplete.
    pub after_ack: AfterAck<'a>,
}

pub struct Dwc3OtaBridge<'a> {
    parser: OtaStreamParser,
    staging: &'a mut [u8],
    adt: &'a [u8],
    capability: u32,
    epoch: u32,
    seq: u32,
}
impl<'a> Dwc3OtaBridge<'a> {
    /// Ping detail: chip ID in bits 31:16, MMU enable in bit 2 and EL in bits 1:0.
    pub fn new(staging: &'a mut [u8], adt: &'a [u8], chip_id: u16, el: u8, mmu: bool, epoch: u32) -> Self {
        Self {
            parser: OtaStreamParser::new(staging.len()),
            staging,
            adt,
            capability: (u32::from(chip_id) << 16) | (u32::from(mmu) << 2) | u32::from(el & 3),
            epoch,
            seq: 0,
        }
    }
    pub fn reset(&mut self) {
        self.parser.reset();
        self.seq = 0;
    }

    /// Consume through at most one frame. Retain the suffix for the next call.
    /// prepare stages a verified image and optional FDT, returning placement or
    /// validation failures before the ACK is constructed. It must not jump.
    pub fn receive(
        &mut self,
        input: &[u8],
        prepare: impl FnOnce(&[u8], Option<&[u8]>) -> Result<(), OtaStatus>,
    ) -> (usize, Option<BulkReply<'a>>) {
        let mut used = 0;
        while used < input.len() {
            let remaining = self.parser.payload_remaining();
            let step = if remaining == 0 {
                used += 1;
                self.parser.push_header_byte(input[used - 1])
            } else {
                let end = used + (input.len() - used).min(remaining);
                let result = self.parser.push_payload_chunk(&input[used..end], self.staging);
                used = end;
                result
            };
            let result = match step {
                ParseStep::HeaderReady(h) => {
                    self.seq = h.seq;
                    continue;
                }
                ParseStep::NeedMore => continue,
                ParseStep::Error(e) => Err(e),
                ParseStep::FrameComplete(h) => {
                    self.seq = h.seq;
                    let payload = &self.staging[..h.payload_len as usize];
                    if h.flags & !OTA_FLAG_EXPECT_ACK != 0 {
                        Err(OtaStatus::BadPayload)
                    } else {
                        match (h.push_kind(), payload.is_empty()) {
                            (Some(PushKind::Ping), true) => Ok((self.capability, AfterAck::None)),
                            (Some(PushKind::ReadPstore), true) => u32::try_from(self.adt.len())
                                .map(|n| (n, AfterAck::SendAdt(self.adt)))
                                .map_err(|_| OtaStatus::PayloadTooLarge),
                            (Some(PushKind::Reboot), true) => Ok((0, AfterAck::Reboot)),
                            (Some(PushKind::KernelKexec), _) => kernel_payload(payload)
                                .and_then(|(img, dtb)| prepare(img, dtb))
                                .map(|()| (0, AfterAck::Jump)),
                            (Some(PushKind::Ping | PushKind::ReadPstore | PushKind::Reboot), _) => {
                                Err(OtaStatus::BadPayload)
                            }
                            _ => Err(OtaStatus::UnsupportedKind),
                        }
                    }
                }
            };
            let (status, detail, after_ack) = match result {
                Ok((detail, action)) => (OtaStatus::Ok, detail, action),
                Err(e) => (e, 0, AfterAck::None),
            };
            let ack = OtaAck::new(status, self.seq, self.epoch, detail).to_bytes();
            self.reset();
            return (used, Some(BulkReply { ack, after_ack }));
        }
        (used, None)
    }
}

// A bare Image may omit its BSS. With an override, image_size is the
// unambiguous end of the zero-extended Image, followed by exactly one FDT.
fn kernel_payload(bytes: &[u8]) -> Result<(&[u8], Option<&[u8]>), OtaStatus> {
    let h = ImageHeader::parse(bytes).map_err(|_| OtaStatus::BadElf)?;
    if h.flags & 7 != 4
        || h.text_offset % (1 << 14) != 0
        || !h.code0_is_branch()
        || !(64..=makepad_os_core::kernel_verify::KEXEC_MAX_BYTES as u64).contains(&h.image_size)
    {
        return Err(OtaStatus::BadElf);
    }
    let (img, tail) = bytes.split_at(bytes.len().min(h.image_size as usize));
    if !(4..img.len() as i64).contains(&h.branch_target()) {
        return Err(OtaStatus::BadElf);
    }
    if tail.is_empty() {
        return Ok((img, None));
    }
    if tail.len() > crate::apple_adt::MAX_FDT_SIZE
        || !DtbView::parse(tail)
            .is_ok_and(|d| d.total_size() == tail.len() && crate::apple_silicon::is_apple_platform(&d))
    {
        return Err(OtaStatus::BadPayload);
    }
    Ok((img, Some(tail)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::ota::OtaHeader;
    use makepad_os_core::usb::{self, ConfigItem};
    use alloc::{vec, vec::Vec};

    #[test]
    fn cdc_acm_descriptors_parse_with_core_usb_walker() {
        let d = usb::parse_device(&device_descriptor(0x1234, 0xabcd)).unwrap();
        assert_eq!(
            (d.vendor, d.product, d.usb_bcd, d.class, d.max_packet0, d.configs),
            (0x1234, 0xabcd, 0x200, 0xef, 64, 1)
        );
        assert_eq!(u16::from_le_bytes([CDC_CONFIG[2], CDC_CONFIG[3]]) as usize, CDC_CONFIG.len());
        let mut interfaces = Vec::new();
        let mut endpoints = Vec::new();
        let mut union = None;
        usb::walk_config(&CDC_CONFIG, |item| match item {
            ConfigItem::Config { value, interfaces } => assert_eq!((value, interfaces), (1, 2)),
            ConfigItem::Interface(i) => interfaces.push((i.number, i.class, i.subclass, i.protocol)),
            ConfigItem::Endpoint(e) => endpoints.push((e.address, e.attributes, e.max_packet)),
            ConfigItem::Other { kind: 0x24, body } if body[2] == 6 => union = Some(&body[3..]),
            _ => {}
        });
        assert_eq!(interfaces, [(0, 2, 2, 0), (1, 10, 0, 0)]);
        assert_eq!(union, Some(&[0, 1][..]));
        assert_eq!(endpoints, [(0x82, 3, 16), (1, 2, 512), (0x81, 2, 512)]);
        let mut ep = Ep0::new(0x1234, 0xabcd);
        assert_eq!(ep.descriptor(0x303, 0x409), Some(18));
        let mut ascii = [0; 8];
        assert_eq!(usb::decode_string_desc_ascii(&ep.reply[..18], &mut ascii), Some(8));
        assert_eq!(&ascii, b"MAKEPAD1");
        for len in 0..CDC_CONFIG.len() {
            usb::walk_config(&CDC_CONFIG[..len], |_| ());
        }
        let mut bad = CDC_CONFIG;
        bad[45] = 0xff; // truncated endpoint after the valid class descriptors
        usb::walk_config(&bad, |item| assert!(!matches!(item, ConfigItem::Endpoint(_))));
        let t = Trb::transfer(0x123456789, 512, TrbKind::Normal).unwrap();
        assert_eq!(t.encode(), [0x89, 0x67, 0x45, 0x23, 1, 0, 0, 0, 0, 2, 0, 0, 0x13, 8, 0, 0]);
        assert_eq!(Trb::decode(&t.encode()), Some(t));
        assert!(Trb::transfer(0, 1 << 24, TrbKind::Normal).is_none());
        assert!(Trb::decode(&[0; 15]).is_none());
        assert_eq!(depcmd_regs(3), [0xc830, 0xc834, 0xc838, 0xc83c]);
        assert!(known_core(0x5533200a) && !known_core(u32::MAX));
    }

    /// Mock the shell's DMA submission so every transfer also records its actual
    /// STARTTRANSFER command. Keep a copy of borrowed IN bytes before returning.
    #[derive(Default)]
    struct Capture {
        commands: Vec<(u8, u32)>,
        transfers: Vec<(u8, TrbKind, usize)>,
        data: Vec<u8>,
        masks: Vec<u32>,
        addresses: Vec<u8>,
    }
    impl Capture {
        fn op(&mut self, op: GadgetOp) {
            match op {
                GadgetOp::Command(c) => self.commands.push((c.ep, c.cmd)),
                GadgetOp::Transfer { ep, kind, data } => {
                    let len = match data {
                        ControlBuffer::In(b) => {
                            self.data.extend(b);
                            b.len()
                        }
                        ControlBuffer::Out(n) => usize::from(n),
                    };
                    self.transfers.push((ep, kind, len));
                    self.op(GadgetOp::Command(DepCommand::start_transfer(ep, 4096)));
                }
                GadgetOp::Address(a) => self.addresses.push(a),
                GadgetOp::EnableEndpoints(mask) => self.masks.push(mask),
                GadgetOp::CancelTransfers | GadgetOp::CancelDataTransfers => {}
            }
        }
        fn event(ep: &mut Ep0, raw: u32, data: &[u8]) -> Self {
            let mut c = Self::default();
            ep.event(Dwc3Event::decode(raw), 0, data, |op| c.op(op));
            c
        }
        fn setup(ep: &mut Ep0, p: SetupPacket) -> Self {
            Self::event(ep, 0x40, &p.to_u64().to_le_bytes())
        }
        fn status(ep: &mut Ep0, endpoint: u8, three: bool) -> Self {
            let bits = u32::from(endpoint) << 1;
            let waiting = Self::event(ep, 0x20c0 | bits, &[]);
            assert_eq!(waiting.commands, [(endpoint, 0x406)]);
            assert_eq!(
                waiting.transfers,
                [(endpoint, if three { TrbKind::ControlStatus3 } else { TrbKind::ControlStatus2 }, 0)]
            );
            Self::event(ep, 0x40 | bits, &[])
        }
        fn read(ep: &mut Ep0, p: SetupPacket) -> Vec<u8> {
            let c = Self::setup(ep, p);
            assert_eq!(c.commands, [(1, 0x406)]);
            assert_eq!(c.transfers, [(1, TrbKind::ControlData, c.data.len())]);
            assert!(Self::event(ep, 0x42, &[]).commands.is_empty());
            assert_eq!(Self::status(ep, 0, true).transfers, [(0, TrbKind::ControlSetup, 8)]);
            c.data
        }
    }

    #[test]
    fn ep0_setup_armed_tracks_setup_vs_data_and_status() {
        let mut ep = Ep0::new(0x1209, 1);
        ep.start(|_| ());
        assert!(ep.setup_armed(), "start arms SETUP");
        Capture::setup(&mut ep, SetupPacket::get_descriptor(1, 0, 8));
        assert!(!ep.setup_armed(), "DataIn");
        Capture::event(&mut ep, 0x42, &[]);
        assert!(!ep.setup_armed(), "WaitStatus");
        Capture::event(&mut ep, 0x20c0, &[]);
        assert!(!ep.setup_armed(), "Status");
        Capture::event(&mut ep, 0x40, &[]);
        assert!(ep.setup_armed(), "status completion re-arms SETUP");
        ep.configuration = 1;
        Capture::setup(&mut ep, SetupPacket::new(0x21, 0x20, 0, 0, 7));
        assert!(!ep.setup_armed(), "LineOut");
        Capture::event(&mut ep, 0x101, &[]);
        assert!(ep.setup_armed(), "bus reset re-arms SETUP");
    }

    #[test]
    fn ep0_enumeration_and_cdc_line_coding_fsm() {
        let mut ep = Ep0::new(0x4321, 0x1234);
        let mut init = Capture::default();
        ep.start(|op| init.op(op));
        assert_eq!(init.commands, [(0, 0x409), (0, 0x401), (0, 0x402), (1, 0x401), (1, 0x402), (0, 0x406)]);
        assert_eq!(init.masks, [3]);
        assert!(Capture::event(&mut ep, 0x101, &[]).transfers.is_empty(), "the armed SETUP survives the reset");
        assert_eq!(Capture::event(&mut ep, 0x201, &[]).commands, [(0, 0x401), (1, 0x401)]);
        assert_eq!(
            Capture::read(&mut ep, SetupPacket::get_descriptor(1, 0, 8)),
            device_descriptor(0x4321, 0x1234)[..8]
        );
        assert_eq!(Capture::read(&mut ep, SetupPacket::get_descriptor(2, 0, 255)), CDC_CONFIG);
        assert_eq!(Capture::read(&mut ep, SetupPacket::get_descriptor(3, 0, 255)), [4, 3, 9, 4]);
        for (i, s) in [(1, &b"Makepad"[..]), (2, b"Makepad Stage-1"), (3, b"MAKEPAD1")] {
            let b = Capture::read(&mut ep, SetupPacket::new(0x80, 6, 0x300 | i, 0x409, 255));
            let mut ascii = [0; 32];
            let n = usb::decode_string_desc_ascii(&b, &mut ascii).unwrap();
            assert_eq!(&ascii[..n], s);
        }
        let configure = SetupPacket::set_configuration(1);
        assert_eq!(Capture::setup(&mut ep, configure).commands, [(0, 0x404), (0, 0x406)]);
        Capture::setup(&mut ep, SetupPacket::new(0, 5, 19, 0, 0));
        assert_eq!(ep.address, 0);
        assert!(Capture::status(&mut ep, 1, false).addresses.is_empty(), "DevAddr set before the Status stage");
        assert_eq!(ep.address, 19);
        Capture::setup(&mut ep, configure);
        assert_eq!(ep.configuration, 0);
        let c = Capture::event(&mut ep, 0x20c2, &[]);
        assert_eq!(
            c.commands,
            [(0, 0x20409), (2, 0x401), (2, 0x402), (3, 0x401), (3, 0x402), (5, 0x401), (5, 0x402), (1, 0x406)]
        );
        assert_eq!(c.transfers, [(1, TrbKind::ControlStatus2, 0)]);
        assert_eq!(Capture::event(&mut ep, 0x42, &[]).transfers, [(0, TrbKind::ControlSetup, 8)]);
        assert_eq!((ep.configuration, c.masks.as_slice()), (1, &[0x2f][..]));
        Capture::setup(&mut ep, SetupPacket::new(0x02, 3, 0, 0x81, 0));
        assert_eq!(Capture::status(&mut ep, 1, false).commands, [(3, 0x404), (0, 0x406)]);
        assert_eq!(Capture::read(&mut ep, SetupPacket::new(0x82, 0, 0, 0x81, 2)), [1, 0]);
        Capture::setup(&mut ep, SetupPacket::clear_endpoint_halt(0x81));
        assert_eq!(Capture::status(&mut ep, 1, false).commands, [(3, 0x405), (0, 0x406)]);
        let set_line = SetupPacket::new(0x21, 0x20, 0, 0, 7);
        let coding = [0x80, 0x25, 0, 0, 2, 1, 7]; // 9600 7O2
        assert_eq!(Capture::setup(&mut ep, set_line).transfers, [(0, TrbKind::ControlData, 7)]);
        Capture::event(&mut ep, 0x40, &coding);
        assert_ne!(ep.line_coding, coding);
        Capture::status(&mut ep, 1, true);
        assert_eq!(ep.line_coding, coding);
        assert_eq!(Capture::read(&mut ep, SetupPacket::new(0xa1, 0x21, 0, 0, 7)), coding);
        Capture::setup(&mut ep, SetupPacket::new(0x21, 0x22, 3, 0, 0));
        Capture::status(&mut ep, 1, false);
        assert_eq!(ep.control_lines, 3);
        Capture::setup(&mut ep, set_line);
        assert_eq!(Capture::event(&mut ep, 0x40, &[0; 6]).commands, [(0, 0x404), (0, 0x406)]);
        assert_eq!(ep.line_coding, coding);
        Capture::setup(&mut ep, SetupPacket::new(0x21, 0x22, 0, 0, 0));
        Capture::event(&mut ep, 0x20c2, &[]);
        ep.event(Dwc3Event::decode(0x42), 2, &[], |_| ()); // SETUP_PENDING aborts the change
        assert_eq!(ep.control_lines, 3);
        Capture::event(&mut ep, 0x101, &[]);
        assert_eq!((ep.address, ep.configuration, ep.control_lines), (0, 0, 0));
    }

    /// The order of the ops one event emits: addresses, transfers and cancels.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen { Address(u8), Transfer(u8, TrbKind), Cancel { data_only: bool }, Other }
    fn seen(ep: &mut Ep0, raw: u32, trb_status: u8, data: &[u8]) -> Vec<Seen> {
        let mut out = Vec::new();
        ep.event(Dwc3Event::decode(raw), trb_status, data, |op| {
            out.push(match op {
                GadgetOp::Address(a) => Seen::Address(a),
                GadgetOp::Transfer { ep, kind, .. } => Seen::Transfer(ep, kind),
                GadgetOp::CancelTransfers => Seen::Cancel { data_only: false },
                GadgetOp::CancelDataTransfers => Seen::Cancel { data_only: true },
                _ => Seen::Other,
            })
        });
        out
    }

    #[test]
    fn ep0_programs_address_before_status_stage_and_reverts_on_setup_abort() {
        let mut ep = Ep0::new(0x4321, 0x1234);
        ep.start(|_| ());
        let set_address = SetupPacket::new(0, 5, 19, 0, 0).to_u64().to_le_bytes();
        assert!(!seen(&mut ep, 0x40, 0, &set_address).contains(&Seen::Address(19)), "nothing programmed at SETUP");
        let ops = seen(&mut ep, 0x20c2, 0, &[]);
        assert_eq!(ops, [Seen::Address(19), Seen::Transfer(1, TrbKind::ControlStatus2)], "DevAddr before ControlStatus2");
        assert_eq!(ep.address, 0, "the FSM address moves only when the Status stage completes");
        assert_eq!(seen(&mut ep, 0x42, 0, &[]), [Seen::Transfer(0, TrbKind::ControlSetup)], "no DevAddr write after Status");
        assert_eq!(ep.address, 19);

        // A new SETUP (SETUP_PENDING) cancels the Status stage of a SET_ADDRESS.
        let (mut ep, again) = (Ep0::new(0x4321, 0x1234), SetupPacket::new(0, 5, 42, 0, 0).to_u64().to_le_bytes());
        ep.start(|_| ());
        seen(&mut ep, 0x40, 0, &again);
        assert_eq!(seen(&mut ep, 0x20c2, 0, &[]), [Seen::Address(42), Seen::Transfer(1, TrbKind::ControlStatus2)]);
        let aborted = [Seen::Address(0), Seen::Transfer(0, TrbKind::ControlSetup)];
        assert_eq!(seen(&mut ep, 0x42, 2, &[]), aborted, "prior address restored, SETUP re-armed");
        assert_eq!(ep.address, 0);
    }

    #[test]
    fn ep0_usb_reset_preserves_armed_setup_and_cancels_inflight_data() {
        let mut ep = Ep0::new(0x4321, 0x1234);
        ep.start(|_| ());
        let from_setup = [Seen::Cancel { data_only: true }, Seen::Address(0), Seen::Other];
        assert_eq!(seen(&mut ep, 0x101, 0, &[]), from_setup, "EP0 OUT SETUP left armed");
        let get = SetupPacket::get_descriptor(1, 0, 64).to_u64().to_le_bytes();
        assert_eq!(seen(&mut ep, 0x40, 0, &get), [Seen::Transfer(1, TrbKind::ControlData)], "DataIn after the preserved SETUP");

        let mut rearm = vec![Seen::Cancel { data_only: false }, Seen::Address(0), Seen::Other];
        rearm.push(Seen::Transfer(0, TrbKind::ControlSetup));
        assert_eq!(seen(&mut ep, 0x101, 0, &[]), rearm, "a reset during DataIn cancels EP0 and re-arms SETUP");
        assert_eq!(seen(&mut ep, 0x001, 0, &[]), rearm[..3], "Disconnect cancels everything, arms nothing");
    }

    fn frame(kind: PushKind, seq: u32, bytes: &[u8]) -> Vec<u8> {
        [OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, seq, bytes).to_bytes().as_slice(), bytes].concat()
    }
    #[test]
    fn bulk_out_streams_ota_kexec_and_emits_verified_ack() {
        let mut img = ImageHeader { code0: makepad_os_core::arm64::branch_to(64), text_offset: 0, image_size: 16384, flags: 4 }
            .encode()
            .to_vec();
        img.extend(0..=127);
        let mut damaged = frame(PushKind::KernelKexec, 9, &img);
        *damaged.last_mut().unwrap() ^= 4;
        let mut header_crc = frame(PushKind::Reboot, 8, &[]);
        header_crc[20] ^= 1;
        let data = [
            b"noiseMMK".to_vec(),
            frame(PushKind::Ping, 7, &[]),
            frame(PushKind::ReadPstore, 8, &[]),
            header_crc,
            damaged,
            frame(PushKind::KernelKexec, 10, &img),
            frame(PushKind::Reboot, 11, &[]),
        ]
        .concat();
        let mut staged = [0; 512];
        let adt = b"live ADT bytes";
        let mut bridge = Dwc3OtaBridge::new(&mut staged, adt, 0x8132, 2, true, 47);
        let mut replies = Vec::new();
        let mut preparations = 0;
        for mut part in data.chunks(29) {
            while !part.is_empty() {
                let (used, reply) = bridge.receive(part, |image, dtb| {
                    assert_eq!(image, img);
                    assert!(dtb.is_none());
                    preparations += 1;
                    Ok(())
                });
                assert!(used > 0 && used <= part.len());
                part = &part[used..];
                if let Some(reply) = reply {
                    let ack = OtaAck::from_bytes(&reply.ack).unwrap();
                    assert_eq!(ack.boot_epoch, 47);
                    replies.push((ack.seq, OtaStatus::from_u16(ack.status), ack.detail, reply.after_ack));
                }
            }
        }
        assert_eq!(preparations, 1);
        use AfterAck::*;
        assert_eq!(
            replies,
            [
                (7, OtaStatus::Ok, 0x81320006, None),
                (8, OtaStatus::Ok, adt.len() as u32, SendAdt(adt)),
                (0, OtaStatus::BadHeaderCrc, 0, None),
                (9, OtaStatus::BadDigest, 0, None),
                (10, OtaStatus::Ok, 0, Jump),
                (11, OtaStatus::Ok, 0, Reboot)
            ]
        );
        let (_, reply) = bridge.receive(&frame(PushKind::KernelKexec, 12, &img), |_, _| Err(OtaStatus::OutOfMemory));
        let reply = reply.unwrap();
        assert_eq!(
            (OtaAck::from_bytes(&reply.ack).unwrap().status, reply.after_ack),
            (OtaStatus::OutOfMemory as u16, None)
        );

        let mut bundle = img.clone();
        bundle.resize(16384, 0);
        // FDT v17 with an Apple root compatible.
        let mut dtb: Vec<_> = [0xd00dfeed, 107, 56, 96, 40, 17, 16, 0, 11, 40, 0, 0, 0, 0, 1, 0, 3, 12, 0u32]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        dtb.extend(b"apple,t6050\0");
        dtb.extend([2u32, 9].into_iter().flat_map(u32::to_be_bytes));
        dtb.extend(b"compatible\0");
        bundle.extend(&dtb);
        let mut staging = vec![0; bundle.len()];
        let mut bridge = Dwc3OtaBridge::new(&mut staging, adt, 0x6050, 1, false, 48);
        let (_, r) = bridge.receive(&frame(PushKind::KernelKexec, 13, &bundle), |image, tree| {
            assert_eq!(image.len(), 16384);
            assert_eq!(tree, Some(&dtb[..]));
            Ok(())
        });
        assert_eq!(r.unwrap().after_ack, Jump);
        img[24] = 2; // 4 KiB
        for bad in [&img[..], &bundle[..bundle.len() - 1]] {
            let (_, r) = bridge
                .receive(&frame(PushKind::KernelKexec, 14, bad), |_, _| panic!("invalid payload reached staging"));
            let r = r.unwrap();
            assert_ne!(OtaAck::from_bytes(&r.ack).unwrap().status, OtaStatus::Ok as u16);
            assert_eq!(r.after_ack, None);
        }
    }
}
