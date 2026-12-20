pub use crate::VirtualHostSim;
use crate::{
    descriptors::*,
    telemetry::{setup_summary, BusTelemetryRing, Direction},
    usb2::*,
};
use alloc::{collections::VecDeque, vec, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Hardware,
    OutOfMemory,
    Timeout,
    Busy,
    Invalid,
    Disconnected,
    Stalled,
}
pub type Result<T = ()> = core::result::Result<T, Error>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlStage {
    Data,
    Status2,
    Status3,
}
#[derive(Debug)]
pub enum Event {
    Reset,
    ConnectDone(Speed),
    Disconnect,
    Suspend,
    Resume,
    Setup(SetupPacket),
    InComplete(u8),
    Out(u8, Vec<u8>),
    ControlAborted,
}
/// Endpoint addresses use USB direction bits. A transport reports completion exactly once.
/// Status stages follow the host's direction handshake. Implementations retain DMA ownership
/// until completion, reset or a confirmed controller halt.
pub trait GadgetTransport {
    fn soft_connect(&mut self) -> Result;
    fn soft_disconnect(&mut self) -> Result;
    fn set_address(&mut self, address: u8) -> Result;
    fn prepare_address(&mut self, _address: u8) -> Result {
        Ok(())
    }
    fn configure_endpoints(&mut self, configuration: &[u8]) -> Result;
    fn queue_ep0_in(&mut self, stage: ControlStage, data: &[u8], terminate: bool) -> Result;
    fn queue_ep0_out(&mut self, stage: ControlStage, length: u16) -> Result;
    fn stall_ep0(&mut self) -> Result;
    fn halt_endpoint(&mut self, address: u8, halt: bool) -> Result;
    fn queue_in(&mut self, address: u8, data: &[u8]) -> Result;
    fn arm_out(&mut self, address: u8, length: u16) -> Result;
    fn poll(&mut self) -> Result<Option<Event>>;
}
#[derive(Clone, Copy)]
enum Change {
    None,
    Address(u8),
    Configuration(u8),
    Halt(u8, bool),
    Protocol(usize, u8),
    Idle(usize, u8),
    Leds(u8),
    Coding(CdcLineCoding),
    Lines(u16),
    Break(u16),
}
enum Phase {
    Idle,
    DataIn(Vec<u8>, bool),
    DataOut(SetupPacket),
    StatusIn(Change),
    StatusOut,
}
#[derive(Default)]
struct Pipe {
    pending: VecDeque<Vec<u8>>,
    active: bool,
}
impl Pipe {
    fn enqueue(&mut self, bytes: &[u8]) -> Result {
        let mut packet = Vec::new();
        packet.try_reserve_exact(bytes.len()).map_err(|_| Error::OutOfMemory)?;
        packet.extend_from_slice(bytes);
        self.pending.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        self.pending.push_back(packet);
        Ok(())
    }
}
pub struct GadgetEngine {
    pub profile: GadgetProfile,
    pub state: DeviceState,
    pub speed: Speed,
    pub address: u8,
    pub leds: KeyboardLeds,
    pub coding: CdcLineCoding,
    pub lines: CdcControlLines,
    pub break_ms: u16,
    pub midi_rx: VecDeque<MidiEventPacket>,
    pub serial_rx: VecDeque<u8>,
    pub telemetry: BusTelemetryRing,
    vendor: u16,
    products: [u16; 5],
    phase: Phase,
    resume: DeviceState,
    idle: [u8; 2],
    idle_elapsed: [u32; 2],
    protocol: [u8; 2],
    last_key: [u8; 8],
    last_mouse: [u8; 4],
    pipes: [Pipe; 4],
    halt: u32,
    enabled: u32,
}
impl Default for GadgetEngine {
    fn default() -> Self {
        Self::new(GadgetProfile::HidKeyboard, 0, [1, 2, 3, 4, 5])
    }
}
impl GadgetEngine {
    pub fn new(profile: GadgetProfile, vendor: u16, products: [u16; 5]) -> Self {
        Self {
            profile,
            state: DeviceState::Detached,
            speed: Speed::Full,
            address: 0,
            leds: Default::default(),
            coding: Default::default(),
            lines: Default::default(),
            break_ms: 0,
            midi_rx: Default::default(),
            serial_rx: Default::default(),
            telemetry: Default::default(),
            vendor,
            products,
            phase: Phase::Idle,
            resume: DeviceState::Default,
            idle: [0; 2],
            idle_elapsed: [0; 2],
            protocol: [1; 2],
            last_key: [0; 8],
            last_mouse: [0; 4],
            pipes: Default::default(),
            halt: 0,
            enabled: 0,
        }
    }
    pub fn set_identity(&mut self, vendor: u16, products: [u16; 5]) -> Result {
        if self.state != DeviceState::Detached {
            return Err(Error::Busy);
        }
        self.vendor = vendor;
        self.products = products;
        Ok(())
    }
    fn reset(&mut self, state: DeviceState) {
        self.pipes = Default::default();
        self.phase = Phase::Idle;
        self.address = 0;
        self.leds = Default::default();
        self.coding = Default::default();
        self.lines = Default::default();
        self.break_ms = 0;
        self.idle = [0; 2];
        self.idle_elapsed = [0; 2];
        self.protocol = [1; 2];
        self.last_key = [0; 8];
        self.last_mouse = [0; 4];
        self.halt = 0;
        self.enabled = 0;
        self.midi_rx.clear();
        self.serial_rx.clear();
        self.state = state;
    }
    pub fn connect(&mut self, t: &mut dyn GadgetTransport) -> Result {
        if self.state != DeviceState::Detached {
            self.disconnect(t)?
        }
        t.soft_connect()?;
        self.reset(DeviceState::Attached);
        self.bus("Attached");
        Ok(())
    }
    pub fn disconnect(&mut self, t: &mut dyn GadgetTransport) -> Result {
        t.soft_disconnect()?;
        self.reset(DeviceState::Detached);
        self.bus("Detached");
        Ok(())
    }
    pub fn switch(&mut self, t: &mut dyn GadgetTransport, p: GadgetProfile) -> Result {
        let connected = self.state != DeviceState::Detached;
        if connected {
            self.disconnect(t)?
        }
        self.profile = p;
        if connected {
            self.connect(t)?
        }
        Ok(())
    }
    fn bus(&mut self, s: &'static str) {
        self.telemetry.record(Direction::Bus, 0, s, &[])
    }
    fn enqueue(&mut self, ep: u8, bytes: &[u8]) -> Result {
        if !matches!(self.state, DeviceState::Configured(_)) || self.enabled & mask(ep) == 0 {
            return Err(Error::Disconnected);
        }
        self.pipes[usize::from(ep & 15)].enqueue(bytes)
    }
    pub fn keyboard(&mut self, r: BootKeyboardReport) -> Result {
        if !self.profile.keyboard() {
            return Err(Error::Invalid);
        }
        let data = r.bytes();
        self.enqueue(KEY_IN, &data)?;
        self.last_key = data;
        Ok(())
    }
    pub fn mouse(&mut self, r: MouseReport) -> Result {
        if !self.profile.mouse() {
            return Err(Error::Invalid);
        }
        let data = r.bytes();
        let n = if self.protocol[usize::from(self.profile.keyboard())] == 0 {
            3
        } else {
            4
        };
        self.enqueue(MOUSE_IN, &data[..n])?;
        self.last_mouse = [data[0], 0, 0, 0];
        Ok(())
    }
    pub fn midi(&mut self, r: MidiEventPacket) -> Result {
        if !self.profile.midi() {
            return Err(Error::Invalid);
        }
        self.enqueue(MIDI_IN, &r.0)
    }
    pub fn serial(&mut self, bytes: &[u8]) -> Result {
        if self.profile != GadgetProfile::CdcSerial {
            return Err(Error::Invalid);
        }
        let index = usize::from(SERIAL_IN & 15);
        let before = self.pipes[index].pending.len();
        for part in bytes.chunks(self.speed.bulk() as usize) {
            if let Err(e) = self.enqueue(SERIAL_IN, part) {
                // Retrying the write must not duplicate a partially queued prefix.
                self.pipes[index].pending.truncate(before);
                return Err(e);
            }
        }
        Ok(())
    }
    fn flush(&mut self, t: &mut dyn GadgetTransport) -> Result {
        if !matches!(self.state, DeviceState::Configured(_)) {
            return Ok(());
        }
        for (i, p) in self.pipes.iter_mut().enumerate() {
            let ep = 0x80 | i as u8;
            if !p.active && self.halt & mask(ep) == 0 {
                if let Some(b) = p.pending.front() {
                    t.queue_in(ep, b)?;
                    p.active = true
                }
            }
        }
        Ok(())
    }
    /// Advance HID idle rates in 4 ms units of SET_IDLE duration. A NAKing host
    /// leaves at most one repeat pending per HID pipe.
    pub fn advance_ms(&mut self, elapsed: u32) {
        if !matches!(self.state, DeviceState::Configured(_)) {
            return;
        }
        for (i, ep, present) in [
            (0, KEY_IN, self.profile.keyboard()),
            (
                usize::from(self.profile.keyboard()),
                MOUSE_IN,
                self.profile.mouse(),
            ),
        ] {
            if !present || self.idle[i] == 0 {
                continue;
            }
            self.idle_elapsed[i] = self.idle_elapsed[i].saturating_add(elapsed);
            let pipe = &mut self.pipes[usize::from(ep & 15)];
            if pipe.pending.is_empty() && self.idle_elapsed[i] >= u32::from(self.idle[i]) * 4 {
                let report: &[u8] = if ep == KEY_IN {
                    &self.last_key
                } else {
                    &self.last_mouse[..if self.protocol[i] == 0 { 3 } else { 4 }]
                };
                // On allocation failure the idle timer remains due on the next tick.
                let _ = pipe.enqueue(report);
            }
        }
    }
    fn abort_control(&mut self, t: &mut dyn GadgetTransport) -> Result {
        if matches!(self.phase, Phase::StatusIn(Change::Address(_))) {
            t.set_address(self.address)?;
        }
        self.phase = Phase::Idle;
        Ok(())
    }
    pub fn step(&mut self, t: &mut dyn GadgetTransport) -> Result<bool> {
        self.flush(t)?;
        let Some(e) = t.poll()? else { return Ok(false) };
        match e {
            Event::Reset => {
                self.reset(DeviceState::Default);
                t.set_address(0)?;
                self.bus("USB reset")
            }
            Event::ConnectDone(s) => {
                self.speed = s;
                self.bus(if s == Speed::High {
                    "High speed"
                } else {
                    "Full speed"
                })
            }
            Event::Disconnect => {
                self.reset(DeviceState::Detached);
                self.bus("Cable disconnected")
            }
            Event::Suspend => {
                if self.state != DeviceState::Suspended {
                    self.resume = self.state;
                    self.state = DeviceState::Suspended;
                    self.bus("Suspend")
                }
            }
            Event::Resume => {
                if self.state == DeviceState::Suspended {
                    self.state = self.resume;
                    self.bus("Resume")
                }
            }
            Event::Setup(s) => {
                self.abort_control(t)?;
                self.telemetry
                    .record(Direction::Setup, 0, setup_summary(s), &s.to_u64().to_le_bytes());
                self.setup(t, s)?
            }
            Event::ControlAborted => {
                self.abort_control(t)?;
                self.bus("SETUP superseded transfer")
            }
            Event::InComplete(0x80) => match core::mem::replace(&mut self.phase, Phase::Idle) {
                Phase::DataIn(b, terminate) => {
                    self.control_log(Direction::In, &b);
                    if terminate {
                        self.telemetry.record(Direction::In, 0, "Control ZLP", &[]);
                    }
                    self.phase = Phase::StatusOut;
                    t.queue_ep0_out(ControlStage::Status3, 0)?
                }
                Phase::StatusIn(change) => {
                    self.control_log(Direction::In, &[]);
                    self.apply(t, change)?
                }
                _ => self.stall(t)?,
            },
            Event::Out(0, b) => match core::mem::replace(&mut self.phase, Phase::Idle) {
                Phase::StatusOut if b.is_empty() => self.control_log(Direction::Out, &[]),
                Phase::DataOut(s) => {
                    self.control_log(Direction::Out, &b);
                    let change = match (s.request, b.as_slice()) {
                        (SET_REPORT, [v]) => Some(Change::Leds(v & 31)),
                        (SET_LINE_CODING, _) => CdcLineCoding::parse(&b).map(Change::Coding),
                        _ => None,
                    };
                    if let Some(c) = change {
                        self.ack(t, c, true)?
                    } else {
                        self.stall(t)?
                    }
                }
                _ => self.stall(t)?,
            },
            Event::InComplete(ep) => {
                let Some(pipe) = self.pipes.get_mut(usize::from(ep & 0x7f)) else {
                    return Err(Error::Invalid);
                };
                if !pipe.active {
                    return Err(Error::Invalid);
                }
                pipe.active = false;
                if self.profile.keyboard() && ep == KEY_IN {
                    self.idle_elapsed[0] = 0;
                }
                if self.profile.mouse() && ep == MOUSE_IN {
                    self.idle_elapsed[usize::from(self.profile.keyboard())] = 0;
                }
                let b = pipe.pending.pop_front().ok_or(Error::Invalid)?;
                let label = if self.profile.midi() && ep == MIDI_IN && b.len() == 4 {
                    MidiEventPacket([b[0], b[1], b[2], b[3]]).summary()
                } else if self.profile == GadgetProfile::CdcSerial {
                    "Serial TX"
                } else if ep == KEY_IN {
                    "Keyboard report"
                } else {
                    "Mouse report"
                };
                self.telemetry.record(Direction::In, ep, label, &b);
            }
            Event::Out(ep, b) => {
                if self.enabled & mask(ep) == 0 || b.len() > usize::from(self.speed.bulk()) {
                    return Err(Error::Invalid);
                }
                let mut label = "Serial RX";
                if self.profile.midi() && ep == MIDI_OUT {
                    label = "MIDI OUT";
                    if self.midi_rx.try_reserve(b.len() / 4).is_err() {
                        t.arm_out(ep, self.speed.bulk())?;
                        return Err(Error::OutOfMemory);
                    }
                    for v in b.chunks_exact(4) {
                        let p = MidiEventPacket([v[0], v[1], v[2], v[3]]);
                        label = p.summary();
                        self.midi_rx.push_back(p)
                    }
                } else if self.profile == GadgetProfile::CdcSerial && ep == SERIAL_OUT {
                    if self.serial_rx.try_reserve(b.len()).is_err() {
                        t.arm_out(ep, self.speed.bulk())?;
                        return Err(Error::OutOfMemory);
                    }
                    self.serial_rx.extend(&b)
                } else {
                    return Err(Error::Invalid);
                }
                self.telemetry.record(Direction::Out, ep, label, &b);
                t.arm_out(ep, self.speed.bulk())?;
            }
        }
        Ok(true)
    }
    fn control_log(&mut self, dir: Direction, data: &[u8]) {
        if data.is_empty() {
            self.telemetry.record(dir, 0, "Status / ZLP", &[])
        } else {
            for packet in data.chunks(64) {
                self.telemetry.record(dir, 0, "Control data", packet)
            }
        }
    }
    fn stall(&mut self, t: &mut dyn GadgetTransport) -> Result {
        self.phase = Phase::Idle;
        self.bus("EP0 STALL");
        t.stall_ep0()
    }
    fn ack(&mut self, t: &mut dyn GadgetTransport, c: Change, three: bool) -> Result {
        t.queue_ep0_in(
            if three {
                ControlStage::Status3
            } else {
                ControlStage::Status2
            },
            &[],
            false,
        )?;
        self.phase = Phase::StatusIn(c);
        Ok(())
    }
    fn apply(&mut self, t: &mut dyn GadgetTransport, c: Change) -> Result {
        match c {
            Change::None => {}
            Change::Address(a) => {
                t.set_address(a)?;
                self.address = a;
                self.state = if a == 0 {
                    DeviceState::Default
                } else {
                    DeviceState::Addressed(a)
                }
            }
            Change::Configuration(v) => {
                let b = if v == 0 {
                    Vec::new()
                } else {
                    configuration(self.profile, self.speed)
                };
                t.configure_endpoints(&b)?;
                self.pipes = Default::default();
                self.enabled = 0;
                self.halt = 0;
                let mut out = None;
                makepad_os_core::usb::walk_config(&b, |item| {
                    if let makepad_os_core::usb::ConfigItem::Endpoint(e) = item {
                        self.enabled |= mask(e.address);
                        if e.address & 0x80 == 0 {
                            out = Some(e)
                        }
                    }
                });
                if let Some(e) = out {
                    t.arm_out(e.address, e.max_packet)?
                }
                self.state = if v == 0 {
                    DeviceState::Addressed(self.address)
                } else {
                    DeviceState::Configured(v)
                }
            }
            Change::Halt(ep, v) => {
                t.halt_endpoint(ep, v)?;
                if v {
                    self.halt |= mask(ep)
                } else {
                    self.halt &= !mask(ep)
                }
            }
            Change::Protocol(i, v) => self.protocol[i] = v,
            Change::Idle(i, v) => {
                self.idle[i] = v;
                self.idle_elapsed[i] = 0
            }
            Change::Leds(v) => self.leds = KeyboardLeds(v),
            Change::Coding(v) => self.coding = v,
            Change::Lines(v) => {
                self.lines = CdcControlLines {
                    dtr: v & 1 != 0,
                    rts: v & 2 != 0,
                }
            }
            Change::Break(v) => self.break_ms = v,
        }
        Ok(())
    }
    fn setup(&mut self, t: &mut dyn GadgetTransport, s: SetupPacket) -> Result {
        let configured = matches!(self.state, DeviceState::Configured(_));
        let addressed = self.address != 0;
        let iface = s.index < self.profile.interfaces() as u16;
        let hid = report(self.profile, s.index);
        let cdc = self.profile == GadgetProfile::CdcSerial && s.index == 0;
        let ep = s.index as u8;
        let valid_ep = s.index <= 255 && ep & 0x70 == 0 && self.enabled & mask(ep) != 0;
        let i = usize::from(s.index);
        if s.device_to_host() {
            let data = match (s.request_type, s.request, s.value) {
                (0x80, GET_DESCRIPTOR, v) if v == 0x100 && s.index == 0 => {
                    device(self.profile, self.vendor, self.products[self.profile as usize])
                }
                (0x80, GET_DESCRIPTOR, 0x200) if s.index == 0 => configuration(self.profile, self.speed),
                (0x80, GET_DESCRIPTOR, 0x600) if s.index == 0 => qualifier(self.profile),
                (0x80, GET_DESCRIPTOR, 0x700) if s.index == 0 => {
                    let mut b = configuration(
                        self.profile,
                        if self.speed == Speed::Full {
                            Speed::High
                        } else {
                            Speed::Full
                        },
                    );
                    b[1] = 7;
                    b
                }
                (0x80, GET_DESCRIPTOR, v) if v >> 8 == 3 => match string(self.profile, v as u8, s.index) {
                    Some(b) => b,
                    None => return self.stall(t),
                },
                (0x81, GET_DESCRIPTOR, v) if hid.is_some() && (v == 0x2100 || v == 0x2200) => {
                    let r = hid.unwrap_or_default();
                    if v == 0x2200 {
                        r.to_vec()
                    } else {
                        hid_descriptor(r).to_vec()
                    }
                }
                (0x80, GET_STATUS, 0) if s.index == 0 => vec![0, 0],
                (0x81, GET_STATUS, 0) if configured && iface => vec![0, 0],
                (0x82, GET_STATUS, 0) if valid_ep || s.index == 0 || s.index == 128 => {
                    vec![u8::from(self.halt & mask(ep) != 0), 0]
                }
                (0x80, GET_CONFIGURATION, 0) if addressed && s.index == 0 => vec![u8::from(configured)],
                (0x81, GET_INTERFACE, 0) if configured && iface => vec![0],
                (0xa1, GET_IDLE, 0) if configured && hid.is_some() => vec![self.idle[i]],
                (0xa1, GET_PROTOCOL, 0) if configured && hid.is_some() => vec![self.protocol[i]],
                (0xa1, GET_REPORT, 0x0200) if configured && hid == Some(KEY_REPORT) => vec![self.leds.0],
                (0xa1, GET_REPORT, 0x0100) if configured && hid == Some(KEY_REPORT) => self.last_key.to_vec(),
                (0xa1, GET_REPORT, 0x0100) if configured && hid == Some(MOUSE_REPORT) => {
                    self.last_mouse[..if self.protocol[i] == 0 { 3 } else { 4 }].to_vec()
                }
                (0xa1, GET_LINE_CODING, 0) if configured && cdc => self.coding.bytes().to_vec(),
                _ => return self.stall(t),
            };
            let mut data = data;
            data.truncate(s.length as usize);
            if s.length == 0 {
                return self.ack(t, Change::None, false);
            }
            let terminate = data.len() < usize::from(s.length) && !data.is_empty() && data.len() % 64 == 0;
            t.queue_ep0_in(ControlStage::Data, &data, terminate)?;
            self.phase = Phase::DataIn(data, terminate);
            return Ok(());
        }
        if s.length != 0 {
            if configured
                && ((hid == Some(KEY_REPORT)
                    && (s.request_type, s.request, s.value, s.length) == (0x21, SET_REPORT, 0x0200, 1))
                    || (cdc && (s.request_type, s.request, s.value, s.length) == (0x21, SET_LINE_CODING, 0, 7)))
            {
                t.queue_ep0_out(ControlStage::Data, s.length)?;
                self.phase = Phase::DataOut(s);
                return Ok(());
            }
            return self.stall(t);
        }
        let change = match (s.request_type, s.request, s.value) {
            (0, SET_ADDRESS, v) if !configured && s.index == 0 && v < 128 => Change::Address(v as u8),
            (0, SET_CONFIGURATION, v) if addressed && s.index == 0 && v <= 1 => Change::Configuration(v as u8),
            (1, SET_INTERFACE, 0) if configured && iface => Change::None,
            (2, SET_FEATURE | CLEAR_FEATURE, 0) if configured && valid_ep => {
                Change::Halt(ep, s.request == SET_FEATURE)
            }
            (0x21, SET_PROTOCOL, v) if configured && hid.is_some() && v < 2 => Change::Protocol(i, v as u8),
            (0x21, SET_IDLE, v) if configured && hid.is_some() && v & 255 == 0 => {
                Change::Idle(i, (v >> 8) as u8)
            }
            (0x21, SET_CONTROL_LINE_STATE, v) if configured && cdc && v < 4 => Change::Lines(v),
            (0x21, SEND_BREAK, v) if configured && cdc => Change::Break(v),
            _ => return self.stall(t),
        };
        if let Change::Address(a) = change {
            t.prepare_address(a)?
        }
        self.ack(t, change, false)
    }
}
fn mask(ep: u8) -> u32 {
    1 << (2 * (ep & 15) + (ep >> 7))
}
