//! A device on the front port, forwarded to the host behind the rear one.
//!
//! The host's own address request stays here: the front controller chose the device's address.
//! Every other request reaches the device, and a refusal comes back as a STALL. Descriptors
//! are rewritten where USB 2 or this controller needs it (`sanitize_config_desc`).
//!
//! A data endpoint holds one packet at a time. An OUT endpoint is armed again only once the
//! device took the packet before, and an IN one asks the device only once the host took the
//! last, so either side's NAK reaches the other and nothing is dropped. No poll of the device's
//! data endpoints waits, so an idle one costs the control pipe nothing.
//!
//! Isochronous endpoints run from the setting that has them until it is left, and move without
//! handshakes: a packet without room on the other side is dropped and counted, and an interval
//! without a packet passes empty. Neither holds up the other endpoints. The two buses have clocks
//! of their own, so a long stream loses or repeats an interval now and then. They need a front
//! port that forwards them, at the speed of the rear one; otherwise they stay visible in the
//! descriptors but carry no data. Audio streams also reach `BusTelemetryRing::taps`.
//!
//! A high-speed device behind a full-speed host has its packets split; a short OUT packet still
//! ends a transfer.
use crate::{audio_tap::*, gadget::*, telemetry::*, usb2::*, virtual_host::Peripheral};
use alloc::{boxed::Box, vec, vec::Vec};
use core::result::Result;
use makepad_os_core::safe_hw::UsbError;
use makepad_os_core::usb::{
    walk_config, ConfigItem, EndpointDesc, TransferType, DESC_CONFIG, DESC_DEVICE, DESC_ENDPOINT, DESC_SS_EP_COMPANION,
};

const QUALIFIER: u8 = 6;
const OTHER_SPEED: u8 = 7;
/// The largest data stage either controller moves.
const CONTROL_MAX: u16 = crate::dwc3_dev::BUFFER as u16;

/// The claimed device on the front port. Dropping it gives the device back.
pub trait FrontUsbHost {
    /// The speed the rear port offers for it: `Full` for a low-speed device too.
    fn speed(&self) -> Speed;
    fn is_connected(&self) -> bool;
    /// One request on endpoint 0; waits. `data` is `setup.length` bytes.
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8]) -> Result<usize, UsbError>;
    /// Follow a SET_CONFIGURATION the device accepted: every interface of `config` is at its
    /// setting 0. Empty when the device was deconfigured.
    fn configure_endpoints(&mut self, config: &[u8]) -> Result<(), UsbError>;
    /// Send SET_INTERFACE and follow it with that interface's endpoints.
    fn set_interface(&mut self, interface: u8, setting: u8) -> Result<(), UsbError>;
    /// Send CLEAR_FEATURE(ENDPOINT_HALT) and start the endpoint over.
    fn reset_endpoint(&mut self, address: u8) -> Result<(), UsbError>;
    /// The next packet of a bulk or interrupt IN endpoint, `None` while there is none. `buf`
    /// holds the endpoint's largest packet.
    fn poll_in(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError>;
    /// Send one packet to a bulk or interrupt OUT endpoint. `None` while the device has not
    /// taken it: call again with the same packet.
    fn poll_out(&mut self, address: u8, data: &[u8]) -> Result<Option<usize>, UsbError>;
    /// Whether `configure_endpoints` and `set_interface` also open and close the isochronous
    /// endpoints of the settings they select.
    fn carries_iso(&self) -> bool {
        false
    }
    /// The oldest finished packet of an isochronous IN endpoint, `None` while there is none.
    /// `buf` holds an interval's most bytes.
    fn iso_in(&mut self, _address: u8, _buf: &mut [u8]) -> Result<Option<IsoPacket>, UsbError> {
        Ok(None)
    }
    /// Queue one interval's packet for an isochronous OUT endpoint. False when the queue is full.
    fn iso_out(&mut self, _address: u8, _data: &[u8]) -> Result<bool, UsbError> {
        Ok(false)
    }

    /// The device descriptor as the device sends it.
    fn device_desc(&mut self) -> Result<Vec<u8>, UsbError> {
        let mut raw = vec![0; 18];
        let n = self.control_transfer(SetupPacket::get_descriptor(DESC_DEVICE, 0, 18), &mut raw)?;
        if n == 18 { Ok(raw) } else { Err(UsbError::Io) }
    }
    /// A whole configuration, by index; `kind` also names the one for the other speed.
    fn config_desc(&mut self, kind: u8, index: u8) -> Result<Vec<u8>, UsbError> {
        let mut head = [0; 9];
        let n = self.control_transfer(SetupPacket::get_descriptor(kind, index, 9), &mut head)?;
        let total = u16::from_le_bytes([head[2], head[3]]).min(CONTROL_MAX);
        if n < 9 || total < 9 {
            return Err(UsbError::Io);
        }
        let mut raw = vec![0; total.into()];
        let n = self.control_transfer(SetupPacket::get_descriptor(kind, index, total), &mut raw)?;
        raw.truncate(n);
        Ok(raw)
    }
}

/// Make a device or qualifier descriptor one a USB 2 host accepts from this port.
pub fn sanitize_device_desc(desc: &mut [u8]) {
    if let Some(version) = desc.get_mut(2..4) {
        if u16::from_le_bytes([version[0], version[1]]) >= 0x0300 {
            version.copy_from_slice(&0x0210u16.to_le_bytes());
        }
    }
    if let Some(max_packet0) = desc.get_mut(7) {
        *max_packet0 = 64;
    }
}
/// The largest packet of an endpoint at `speed`. The high-bandwidth bits go: the
/// controller sends one packet per interval.
fn packet_size(e: &EndpointDesc, speed: Speed) -> u16 {
    match (e.transfer_type(), speed) {
        (TransferType::Isochronous, _) => e.max_packet,
        (TransferType::Interrupt, Speed::High) => e.max_packet_size().min(1024),
        _ => e.max_packet_size().min(speed.bulk()),
    }
}
/// The configuration for a USB 2 host at `speed`: packet sizes within its limits and no
/// SuperSpeed companions. Ends at the first malformed descriptor.
pub fn sanitize_config_desc(raw: &[u8], speed: Speed) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw;
    while let [len, kind, ..] = *rest {
        let len = usize::from(len);
        if len < 2 || len > rest.len() {
            break;
        }
        let (desc, tail) = rest.split_at(len);
        rest = tail;
        if kind == DESC_SS_EP_COMPANION {
            continue;
        }
        let at = out.len();
        out.extend_from_slice(desc);
        if kind == DESC_ENDPOINT && len >= 7 {
            let max_packet = u16::from_le_bytes([desc[4], desc[5]]);
            let e = EndpointDesc { address: desc[2], attributes: desc[3], max_packet, interval: desc[6] };
            out[at + 4..at + 6].copy_from_slice(&packet_size(&e, speed).to_le_bytes());
        }
    }
    let total = out.len() as u16;
    if let Some(field) = out.get_mut(2..4) {
        field.copy_from_slice(&total.to_le_bytes());
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PipeState {
    /// IN: ask the device. OUT: let the host send.
    Idle,
    /// The rear controller owns a transfer. For IN, up to this offset of the packet.
    Queued(usize),
    /// The host's packet waits for the device.
    Forward,
}
struct Pipe {
    interface: u8,
    address: u8,
    /// Packet sizes towards the device and towards the host.
    front_size: u16,
    size: u16,
    state: PipeState,
    halted: bool,
    data: Vec<u8>,
}
enum IsoPipe {
    Out(u8, IsoOut),
    In(u8, IsoIn),
}
/// An isochronous IN endpoint: the front device's packets go to the tap, then to the host.
struct IsoIn {
    address: u8,
    interval_ns: u32,
    tap: Option<TapWriter>,
    buf: Vec<u8>,
}
impl IsoPipe {
    fn interface(&self) -> u8 {
        match self { Self::Out(interface, _) | Self::In(interface, _) => *interface }
    }
    fn address(&self) -> u8 {
        match self { Self::Out(_, out) => out.address, Self::In(_, input) => input.address }
    }
    fn tap(&self) -> Option<&TapWriter> {
        match self { Self::Out(_, out) => out.tap.as_ref(), Self::In(_, input) => input.tap.as_ref() }
    }
    /// Move every finished packet. True when one moved, and for an IN endpoint its last bytes.
    fn pump(&mut self, front: &mut dyn FrontUsbHost, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing) -> Result<(bool, Option<usize>), Error> {
        let input = match self {
            Self::Out(_, out) => {
                let address = out.address;
                // A packet the device refuses is lost, as on a bus of its own.
                let moved = out.pump(t, ring, |data| Ok(answered(front.iso_out(address, data))?.unwrap_or(false)))?;
                return Ok((moved, None));
            }
            Self::In(_, input) => input,
        };
        let (mut moved, mut last, mut now) = (false, None, 0);
        while let Some(p) = answered(front.iso_in(input.address, &mut input.buf))?.flatten() {
            if !moved {
                now = ring.now_ns();
            }
            moved = true;
            let data = &input.buf[..p.len];
            if let Some(tap) = &input.tap {
                tap.packet(p.status, data, now.saturating_sub(u64::from(p.behind) * u64::from(input.interval_ns)));
            }
            if p.status == IsoStatus::Ok {
                ring.stream(Direction::In, input.address, data);
                last = Some(p.len);
            }
            // The host's interval passes too when the device's was empty.
            if !t.iso_in(input.address, data)? {
                if let Some(tap) = &input.tap {
                    tap.dropped(1)
                }
            }
        }
        let empty = t.iso_underruns(input.address);
        if let (Some(tap), true) = (&input.tap, empty != 0) {
            tap.underrun(empty)
        }
        Ok((moved, last))
    }
}
#[derive(Clone, Copy)]
enum Change {
    None,
    Address(u8),
    Configuration(u8),
    Interface(u8, u8),
    Halt(u8, bool),
}
enum Phase {
    Idle,
    DataIn(Vec<u8>, bool),
    DataOut(SetupPacket),
    StatusIn(Change),
    StatusOut,
}
pub struct PassthroughEngine {
    front: Box<dyn FrontUsbHost>,
    pub state: DeviceState,
    pub speed: Speed,
    pub address: u8,
    device: Vec<u8>,
    /// As the device sent them: the front controller needs its own packet sizes.
    configs: Vec<Vec<u8>>,
    active: Option<usize>,
    pipes: Vec<Pipe>,
    iso: Vec<IsoPipe>,
    sniffer: UacSniffer,
    phase: Phase,
    resume: DeviceState,
}
/// A refusal is the host's to hear, as a STALL (`None`); a missing device ends the session.
fn answered<T>(result: Result<T, UsbError>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(UsbError::Disconnected) => Err(Error::Disconnected),
        Err(_) => Ok(None),
    }
}
struct Endpoints {
    pipes: Vec<Pipe>,
    iso: Vec<(u8, EndpointDesc)>,
    /// A configuration of nothing but these endpoints, as the rear transport takes them.
    config: Vec<u8>,
}
fn endpoints_of(raw: &[u8], speed: Speed, iso: bool, wanted: impl Fn(u8, u8) -> bool) -> Endpoints {
    let (mut pipes, mut out) = (Vec::new(), vec![9, DESC_CONFIG, 0, 0, 0, 0, 0, 0, 0]);
    let mut streams = Vec::new();
    let mut interface = None;
    walk_config(raw, |item| match item {
        ConfigItem::Interface(i) => interface = wanted(i.number, i.alt).then_some(i.number),
        ConfigItem::Endpoint(e) => {
            let Some(interface) = interface else { return };
            let size = packet_size(&e, speed);
            let streams_here = e.transfer_type() == TransferType::Isochronous;
            if e.transfer_type() == TransferType::Control || size == 0 || streams_here && !iso {
                return;
            }
            let [lo, hi] = size.to_le_bytes();
            out.extend([7, DESC_ENDPOINT, e.address, e.attributes, lo, hi, e.interval]);
            if streams_here {
                streams.push((interface, e));
                return;
            }
            pipes.push(Pipe {
                interface,
                address: e.address,
                front_size: e.max_packet_size(),
                size,
                state: PipeState::Idle,
                halted: false,
                data: Vec::new(),
            });
        }
        _ => {}
    });
    let total = (out.len() as u16).to_le_bytes();
    out[2..4].copy_from_slice(&total);
    Endpoints { pipes, iso: streams, config: out }
}
impl PassthroughEngine {
    /// Read the device's descriptors. The rear port stays off until `connect`.
    pub fn new(mut front: Box<dyn FrontUsbHost>) -> Result<Self, UsbError> {
        let mut device = front.device_desc()?;
        let configs = (0..device[17]).map(|i| front.config_desc(DESC_CONFIG, i)).collect::<Result<_, _>>()?;
        sanitize_device_desc(&mut device);
        Ok(Self {
            speed: front.speed(),
            front,
            state: DeviceState::Detached,
            address: 0,
            device,
            configs,
            active: None,
            pipes: Vec::new(),
            iso: Vec::new(),
            sniffer: UacSniffer::default(),
            phase: Phase::Idle,
            resume: DeviceState::Default,
        })
    }
    pub fn identity(&self) -> (u16, u16) {
        let half = |at: usize| u16::from_le_bytes([self.device[at], self.device[at + 1]]);
        (half(8), half(10))
    }
    pub fn connect(&mut self, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing) -> Result<(), Error> {
        t.soft_connect(self.front.speed())?;
        self.reset(DeviceState::Attached);
        ring.record(Direction::Bus, 0, Note::Attached, &[]);
        Ok(())
    }
    fn reset(&mut self, state: DeviceState) {
        self.pipes.clear();
        self.iso.clear();
        self.sniffer = UacSniffer::default();
        self.active = None;
        self.phase = Phase::Idle;
        self.address = 0;
        self.state = state;
    }
    fn configured(&self) -> bool {
        matches!(self.state, DeviceState::Configured(_))
    }
    /// Move what is ready and handle one bus event. False when nothing happened, and
    /// `Error::Disconnected` once the front device is gone.
    pub fn step(&mut self, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing) -> Result<bool, Error> {
        if !self.front.is_connected() {
            return Err(Error::Disconnected);
        }
        let mut moved = false;
        if self.configured() {
            for pipe in &mut self.pipes {
                moved |= pipe.pump(&mut *self.front, t, ring)?;
            }
            for i in 0..self.iso.len() {
                let (some, last) = self.iso[i].pump(&mut *self.front, t, ring)?;
                moved |= some;
                self.follow_feedback(i, last);
            }
        }
        let Some(event) = t.poll()? else { return Ok(moved) };
        let bus = |ring: &mut BusTelemetryRing, note| ring.record(Direction::Bus, 0, note, &[]);
        match event {
            Event::Reset => {
                self.reset(DeviceState::Default);
                t.set_address(0)?;
                bus(ring, Note::Reset)
            }
            Event::ConnectDone(speed) => {
                self.speed = speed;
                bus(ring, if speed == Speed::High { Note::HighSpeed } else { Note::FullSpeed })
            }
            Event::Disconnect => {
                self.reset(DeviceState::Attached);
                bus(ring, Note::Unplugged)
            }
            Event::Suspend if self.state != DeviceState::Suspended => {
                self.resume = self.state;
                self.state = DeviceState::Suspended;
                bus(ring, Note::Suspend)
            }
            Event::Resume if self.state == DeviceState::Suspended => {
                self.state = self.resume;
                bus(ring, Note::Resume)
            }
            Event::Suspend | Event::Resume | Event::Iso(_) => {}
            Event::Setup(s) => {
                self.abort_control(t)?;
                ring.record(Direction::Setup, 0, Note::Setup, &s.to_u64().to_le_bytes());
                if self.state == DeviceState::Suspended {
                    self.state = self.resume;
                }
                self.setup(t, ring, s)?
            }
            Event::ControlAborted => {
                self.abort_control(t)?;
                bus(ring, Note::Superseded)
            }
            Event::InComplete(0x80) => match core::mem::replace(&mut self.phase, Phase::Idle) {
                Phase::DataIn(data, terminate) => {
                    ring.control(Direction::In, &data);
                    if terminate {
                        ring.control(Direction::In, &[]);
                    }
                    self.phase = Phase::StatusOut;
                    t.queue_ep0_out(ControlStage::Status3, 0)?
                }
                Phase::StatusIn(change) => {
                    ring.control(Direction::In, &[]);
                    self.apply(t, ring, change)?
                }
                _ => self.stall(t, ring)?,
            },
            Event::Out(0, mut data) => match core::mem::replace(&mut self.phase, Phase::Idle) {
                Phase::StatusOut if data.is_empty() => ring.control(Direction::Out, &[]),
                Phase::DataOut(s) => {
                    ring.control(Direction::Out, &data);
                    let whole = data.len() == usize::from(s.length);
                    if whole && answered(self.front.control_transfer(s, &mut data))?.is_some() {
                        self.sniff(s, &data);
                        self.ack(t, Change::None, ControlStage::Status3)?
                    } else {
                        self.stall(t, ring)?
                    }
                }
                _ => self.stall(t, ring)?,
            },
            Event::InComplete(address) => {
                let pipe = self.pipe(address)?;
                let PipeState::Queued(sent) = pipe.state else { return Err(Error::Invalid) };
                pipe.state = PipeState::Idle;
                if sent < pipe.data.len() {
                    pipe.send(t, sent)?
                }
            }
            Event::Out(address, data) => {
                let pipe = self.pipe(address)?;
                ring.record(Direction::Out, address, if data.is_empty() { Note::Zero } else { Note::Data }, &data);
                pipe.data = data;
                pipe.state = PipeState::Forward;
            }
        }
        Ok(true)
    }
    fn pipe(&mut self, address: u8) -> Result<&mut Pipe, Error> {
        self.pipes.iter_mut().find(|p| p.address == address).ok_or(Error::Invalid)
    }
    fn abort_control(&mut self, t: &mut dyn GadgetTransport) -> Result<(), Error> {
        if matches!(self.phase, Phase::StatusIn(Change::Address(_))) {
            t.set_address(self.address)?;
        }
        self.phase = Phase::Idle;
        Ok(())
    }
    fn stall(&mut self, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing) -> Result<(), Error> {
        self.phase = Phase::Idle;
        ring.record(Direction::Bus, 0, Note::Stall, &[]);
        t.stall_ep0()
    }
    fn ack(&mut self, t: &mut dyn GadgetTransport, change: Change, stage: ControlStage) -> Result<(), Error> {
        t.queue_ep0_in(stage, &[], false)?;
        self.phase = Phase::StatusIn(change);
        Ok(())
    }
    fn setup(&mut self, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing, s: SetupPacket) -> Result<(), Error> {
        if s.device_to_host() && s.length != 0 {
            let Some(mut data) = answered(self.read(s))? else { return self.stall(t, ring) };
            data.truncate(s.length.into());
            self.sniff(s, &data);
            let terminate = data.len() < usize::from(s.length) && !data.is_empty() && data.len() % 64 == 0;
            t.queue_ep0_in(ControlStage::Data, &data, terminate)?;
            self.phase = Phase::DataIn(data, terminate);
            return Ok(());
        }
        if s.length > CONTROL_MAX {
            return self.stall(t, ring);
        }
        if s.length != 0 {
            t.queue_ep0_out(ControlStage::Data, s.length)?;
            self.phase = Phase::DataOut(s);
            return Ok(());
        }
        let address = s.index as u8;
        let ours = self.pipes.iter().any(|p| u16::from(p.address) == s.index);
        let change = match (s.request_type, s.request, s.value) {
            (0, SET_ADDRESS, v) => {
                if self.configured() || v > 127 {
                    return self.stall(t, ring);
                }
                t.prepare_address(v as u8)?;
                Some(Change::Address(v as u8))
            }
            (0, SET_CONFIGURATION, v) => answered(self.select(s))?.map(|()| Change::Configuration(v as u8)),
            (1, SET_INTERFACE, v) if s.index < 256 && v < 256 => {
                answered(self.front.set_interface(address, v as u8))?.map(|()| Change::Interface(address, v as u8))
            }
            (2, CLEAR_FEATURE, 0) if ours => {
                answered(self.front.reset_endpoint(address))?.map(|()| Change::Halt(address, false))
            }
            (2, SET_FEATURE, 0) if ours => {
                answered(self.front.control_transfer(s, &mut []))?.map(|_| Change::Halt(address, true))
            }
            _ => answered(self.front.control_transfer(s, &mut []))?.map(|_| Change::None),
        };
        match change {
            Some(change) => self.ack(t, change, ControlStage::Status2),
            None => self.stall(t, ring),
        }
    }
    /// What the device answers an IN request, fit for the host.
    fn read(&mut self, s: SetupPacket) -> Result<Vec<u8>, UsbError> {
        let (kind, index) = ((s.value >> 8) as u8, s.value as u8);
        if (s.request_type, s.request) == (0x80, GET_DESCRIPTOR) {
            match kind {
                DESC_DEVICE => return Ok(self.device.clone()),
                DESC_CONFIG => {
                    let raw = self.configs.get(usize::from(index)).ok_or(UsbError::Stall)?;
                    return Ok(sanitize_config_desc(raw, self.speed));
                }
                OTHER_SPEED => {
                    let other = if self.speed == Speed::High { Speed::Full } else { Speed::High };
                    return Ok(sanitize_config_desc(&self.front.config_desc(OTHER_SPEED, index)?, other));
                }
                _ => {}
            }
        }
        let length = s.length.min(CONTROL_MAX);
        let mut data = vec![0; length.into()];
        let n = self.front.control_transfer(SetupPacket { length, ..s }, &mut data)?;
        data.truncate(n);
        if (s.request_type, s.request, kind) == (0x80, GET_DESCRIPTOR, QUALIFIER) {
            sanitize_device_desc(&mut data);
        }
        Ok(data)
    }
    fn config(&self, value: u8) -> Option<usize> {
        self.configs.iter().position(|c| value != 0 && c.get(5) == Some(&value))
    }
    fn select(&mut self, s: SetupPacket) -> Result<(), UsbError> {
        self.front.control_transfer(s, &mut [])?;
        let raw = match self.config(s.value as u8) {
            Some(i) => &self.configs[i][..],
            None if s.value == 0 => &[],
            None => return Err(UsbError::InvalidArg),
        };
        self.front.configure_endpoints(raw)
    }
    /// Learn an audio control's value from the request that carried it.
    fn sniff(&mut self, s: SetupPacket, data: &[u8]) {
        if !self.sniffer.control(s, data) {
            return;
        }
        for pipe in &self.iso {
            if let (Some(tap), Some(format)) = (pipe.tap(), self.sniffer.stream(pipe.address())) {
                tap.describe(&format)
            }
        }
    }
    /// The last packet of a feedback endpoint names the pace of the stream it belongs to.
    fn follow_feedback(&self, i: usize, last: Option<usize>) {
        let (IsoPipe::In(_, input), Some(n)) = (&self.iso[i], last) else { return };
        let (Some(paced), Some(pace)) = (self.sniffer.paced_by(input.address), feedback_q16(&input.buf[..n])) else { return };
        if let Some(tap) = self.iso.iter().find(|p| p.address() == paced).and_then(IsoPipe::tap) {
            tap.feedback(pace)
        }
    }
    /// Isochronous packets pass unchanged, so both buses need the same intervals.
    fn iso_ready(&self) -> bool {
        self.front.carries_iso() && self.front.speed() == self.speed
    }
    /// The endpoints of a setting the transport has opened, with a tap on each audio stream.
    fn open_iso(&mut self, endpoints: Vec<(u8, EndpointDesc)>, ring: &mut BusTelemetryRing) {
        for (interface, e) in endpoints {
            let interval_ns = iso_interval_ns(&e, self.speed);
            let format = self.sniffer.stream(e.address);
            let source = if e.is_out() { StreamSource::PassthroughOut } else { StreamSource::PassthroughIn };
            let tap = format.and_then(|f| ring.taps.open(source, &f, interval_ns));
            self.iso.push(if e.is_out() {
                IsoPipe::Out(interface, IsoOut::new(&e, self.speed, tap))
            } else {
                IsoPipe::In(interface, IsoIn { address: e.address, interval_ns, tap, buf: vec![0; iso_bytes(&e)] })
            });
        }
    }
    fn apply(&mut self, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing, change: Change) -> Result<(), Error> {
        match change {
            Change::None => {}
            Change::Address(address) => {
                t.set_address(address)?;
                self.address = address;
                self.state = if address == 0 { DeviceState::Default } else { DeviceState::Addressed(address) }
            }
            Change::Configuration(value) => {
                self.active = self.config(value);
                let raw = self.active.map_or(&[][..], |i| &self.configs[i]);
                let new = endpoints_of(raw, self.speed, self.iso_ready(), |_, setting| setting == 0);
                self.sniffer = UacSniffer::new(raw);
                t.configure_endpoints(&new.config)?;
                self.pipes = new.pipes;
                self.iso.clear();
                self.open_iso(new.iso, ring);
                self.state = if value == 0 {
                    DeviceState::Addressed(self.address)
                } else {
                    DeviceState::Configured(value)
                }
            }
            Change::Interface(interface, setting) => {
                let raw = self.active.map_or(&[][..], |i| &self.configs[i]);
                let new = endpoints_of(raw, self.speed, self.iso_ready(), |i, s| (i, s) == (interface, setting));
                let old: Vec<u8> = self.pipes.iter().filter(|p| p.interface == interface).map(|p| p.address)
                    .chain(self.iso.iter().filter(|p| p.interface() == interface).map(IsoPipe::address)).collect();
                t.switch_endpoints(&old, &new.config)?;
                self.pipes.retain(|p| p.interface != interface);
                self.pipes.extend(new.pipes);
                self.iso.retain(|p| p.interface() != interface);
                self.sniffer.set_interface(interface, setting);
                self.open_iso(new.iso, ring);
            }
            Change::Halt(address, halt) => {
                t.halt_endpoint(address, halt)?;
                self.pipe(address)?.halted = halt;
            }
        }
        Ok(())
    }
}
impl Pipe {
    fn send(&mut self, t: &mut dyn GadgetTransport, at: usize) -> Result<(), Error> {
        let end = self.data.len().min(at + usize::from(self.size));
        t.queue_in(self.address, &self.data[at..end])?;
        self.state = PipeState::Queued(end);
        Ok(())
    }
    /// One look at the endpoint; true when a packet moved.
    fn pump(&mut self, front: &mut dyn FrontUsbHost, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing) -> Result<bool, Error> {
        if self.halted {
            return Ok(false);
        }
        let taken = match self.state {
            PipeState::Queued(_) => return Ok(false),
            PipeState::Idle if self.address & 0x80 == 0 => {
                t.arm_out(self.address, self.size)?;
                self.state = PipeState::Queued(0);
                return Ok(false);
            }
            PipeState::Idle => {
                self.data.resize(self.front_size.into(), 0);
                front.poll_in(self.address, &mut self.data)
            }
            PipeState::Forward => front.poll_out(self.address, &self.data),
        };
        match answered(taken)? {
            Some(None) => return Ok(false),
            Some(Some(_)) if self.state == PipeState::Forward => self.state = PipeState::Idle,
            Some(Some(n)) => {
                self.data.truncate(n);
                ring.record(Direction::In, self.address, if n == 0 { Note::Zero } else { Note::Data }, &self.data);
                self.send(t, 0)?
            }
            None => {
                // The host clears the halt, and the device's with it.
                self.halted = true;
                self.state = PipeState::Idle;
                ring.record(Direction::Bus, self.address, Note::Stall, &[]);
                t.halt_endpoint(self.address, true)?
            }
        }
        Ok(true)
    }
}
/// The engine with the ring it records in, for a simulated host.
pub struct Forwarded<'a> {
    pub engine: &'a mut PassthroughEngine,
    pub ring: &'a mut BusTelemetryRing,
}
impl Peripheral for Forwarded<'_> {
    fn step(&mut self, t: &mut dyn GadgetTransport) -> Result<bool, Error> {
        self.engine.step(t, self.ring)
    }
}
