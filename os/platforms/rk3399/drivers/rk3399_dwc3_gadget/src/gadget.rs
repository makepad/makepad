pub use crate::VirtualHostSim;
use crate::{
    audio_tap::{StreamFormat, StreamSource, TapWriter, UacSniffer},
    descriptors::*,
    telemetry::{BusTelemetryRing, Direction, Note},
    usb2::*,
    virtual_host::Peripheral,
};
use alloc::{collections::VecDeque, vec, vec::Vec};
use makepad_os_core::usb::EndpointDesc;
use usb_audio::clock::{UAC1_GET_CUR, UAC1_GET_MAX, UAC1_GET_MIN, UAC1_GET_RES, UAC_SET_CUR};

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
    /// Packets of this isochronous endpoint finished: `iso_out` or `iso_in` has work.
    Iso(u8),
}
/// What became of one isochronous interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsoStatus {
    Ok,
    /// Nothing was on the bus in it.
    Missed,
    Error,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoPacket {
    pub len: usize,
    pub status: IsoStatus,
    /// Packets that finished after this one and wait behind it.
    pub behind: u32,
}
/// The bytes an isochronous endpoint may carry in one interval.
pub fn iso_bytes(e: &EndpointDesc) -> usize {
    usize::from(e.max_packet & 0x7ff) * (1 + usize::from(e.max_packet >> 11 & 3))
}
/// The time between two packets of an isochronous endpoint.
pub fn iso_interval_ns(e: &EndpointDesc, speed: Speed) -> u32 {
    let unit: u32 = if speed == Speed::High { 125_000 } else { 1_000_000 };
    unit << e.interval.saturating_sub(1).min(9)
}
/// Endpoint addresses use USB direction bits. A transport reports completion exactly once.
/// Status stages follow the host's direction handshake. Implementations retain DMA ownership
/// until completion, reset or a confirmed controller halt.
pub trait GadgetTransport {
    /// `speed` is the fastest the port may offer the host.
    fn soft_connect(&mut self, speed: Speed) -> Result;
    fn soft_disconnect(&mut self) -> Result;
    fn set_address(&mut self, address: u8) -> Result;
    fn prepare_address(&mut self, _address: u8) -> Result {
        Ok(())
    }
    fn configure_endpoints(&mut self, configuration: &[u8]) -> Result;
    /// Take the endpoints `old` away and add those of `configuration`. The others keep their
    /// transfers and data toggles, as USB asks when one interface changes its setting.
    fn switch_endpoints(&mut self, old: &[u8], configuration: &[u8]) -> Result;
    fn queue_ep0_in(&mut self, stage: ControlStage, data: &[u8], terminate: bool) -> Result;
    fn queue_ep0_out(&mut self, stage: ControlStage, length: u16) -> Result;
    fn stall_ep0(&mut self) -> Result;
    fn halt_endpoint(&mut self, address: u8, halt: bool) -> Result;
    fn queue_in(&mut self, address: u8, data: &[u8]) -> Result;
    fn arm_out(&mut self, address: u8, length: u16) -> Result;
    fn poll(&mut self) -> Result<Option<Event>>;
    /// Take the oldest finished packet of an isochronous OUT endpoint; its buffer goes back to the
    /// controller. Isochronous endpoints run from the setting that has them until it is left.
    fn iso_out(&mut self, _address: u8, _buf: &mut [u8]) -> Result<Option<IsoPacket>> {
        Ok(None)
    }
    /// Queue a packet for an isochronous IN endpoint. False when the queue is full.
    fn iso_in(&mut self, _address: u8, _data: &[u8]) -> Result<bool> {
        Ok(false)
    }
    /// Intervals of an isochronous IN endpoint that passed without a packet since the last call.
    fn iso_underruns(&mut self, _address: u8) -> u32 {
        0
    }
}
/// An isochronous OUT endpoint on the way from the transport: what arrives goes to the tap, then
/// to whoever takes the packet.
pub(crate) struct IsoOut {
    pub address: u8,
    pub tap: Option<TapWriter>,
    interval_ns: u32,
    buf: Vec<u8>,
}
impl IsoOut {
    pub fn new(e: &EndpointDesc, speed: Speed, tap: Option<TapWriter>) -> Self {
        Self { address: e.address, tap, interval_ns: iso_interval_ns(e, speed), buf: vec![0; iso_bytes(e)] }
    }
    /// The packets that finished; true when there were any.
    pub fn pump(
        &mut self, t: &mut dyn GadgetTransport, ring: &mut BusTelemetryRing,
        mut take: impl FnMut(&[u8]) -> Result<bool>,
    ) -> Result<bool> {
        let mut any = false;
        let mut now = 0;
        while let Some(p) = t.iso_out(self.address, &mut self.buf)? {
            if !any {
                now = ring.now_ns();
            }
            any = true;
            let data = &self.buf[..p.len];
            let at = now.saturating_sub(u64::from(p.behind) * u64::from(self.interval_ns));
            if let Some(tap) = &self.tap {
                tap.packet(p.status, data, at);
            }
            if p.status == IsoStatus::Ok {
                ring.stream(Direction::Out, self.address, data);
                if !take(data)? {
                    if let Some(tap) = &self.tap {
                        tap.dropped(1)
                    }
                }
            }
        }
        Ok(any)
    }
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
    /// The setting of the audio streaming interface.
    Stream(u8),
    Audio(SetupPacket, [u8; 3]),
}
/// The sound card's controls and its open stream.
struct SoundCard {
    setting: u8,
    muted: bool,
    /// 1/256 dB.
    volume: i16,
    rate: u32,
    sniffer: UacSniffer,
    playback: Option<IsoOut>,
}
impl Default for SoundCard {
    fn default() -> Self {
        Self { setting: 0, muted: false, volume: 0, rate: AUDIO_RATES[1], sniffer: Default::default(), playback: None }
    }
}
impl SoundCard {
    /// What an IN request reads.
    fn get(&self, s: SetupPacket) -> Option<Vec<u8>> {
        let volume = |v: i16| Some(v.to_le_bytes().to_vec());
        match (s.request_type, s.request, s.value, s.index) {
            (0xa1, UAC1_GET_CUR, AUDIO_MUTE, AUDIO_UNIT_INDEX) => Some(vec![u8::from(self.muted)]),
            (0xa1, UAC1_GET_CUR, AUDIO_VOLUME, AUDIO_UNIT_INDEX) => volume(self.volume),
            (0xa1, UAC1_GET_MIN, AUDIO_VOLUME, AUDIO_UNIT_INDEX) => volume(AUDIO_VOLUME_MIN),
            (0xa1, UAC1_GET_MAX, AUDIO_VOLUME, AUDIO_UNIT_INDEX) => volume(0),
            (0xa1, UAC1_GET_RES, AUDIO_VOLUME, AUDIO_UNIT_INDEX) => volume(256),
            (0xa2, UAC1_GET_CUR, AUDIO_RATE, ep) if ep == u16::from(AUDIO_OUT) => Some(self.rate.to_le_bytes()[..3].to_vec()),
            _ => None,
        }
    }
    /// An open stream's format: the setting's, with the values that the host reads back here.
    fn format(&self, address: u8) -> Option<StreamFormat> {
        let format = self.sniffer.stream(address)?;
        Some(StreamFormat { sample_rate: self.rate, rate_known: true, muted: self.muted, volume_q8: Some(self.volume), ..format })
    }
    /// Whether the data stage of this OUT request is one to take.
    fn takes(&self, s: SetupPacket) -> bool {
        matches!(
            (s.request_type, s.request, s.value, s.index, s.length),
            (0x21, UAC_SET_CUR, AUDIO_MUTE, AUDIO_UNIT_INDEX, 1) | (0x21, UAC_SET_CUR, AUDIO_VOLUME, AUDIO_UNIT_INDEX, 2)
        ) || (s.request_type, s.request, s.value, s.index, s.length) == (0x22, UAC_SET_CUR, AUDIO_RATE, u16::from(AUDIO_OUT), 3)
    }
    /// The change a taken request asks for, `None` for a value the sound card does not have.
    fn parse(&self, s: SetupPacket, data: &[u8]) -> Option<Change> {
        let mut raw = [0; 3];
        raw.get_mut(..data.len())?.copy_from_slice(data);
        let rate = u32::from_le_bytes([raw[0], raw[1], raw[2], 0]);
        (data.len() == usize::from(s.length) && (s.value != AUDIO_RATE || s.request_type != 0x22 || AUDIO_RATES.contains(&rate)))
            .then_some(Change::Audio(s, raw))
    }
    fn set(&mut self, s: SetupPacket, raw: [u8; 3]) {
        match (s.request_type, s.value) {
            (0x21, AUDIO_MUTE) => self.muted = raw[0] != 0,
            (0x21, _) => self.volume = i16::from_le_bytes([raw[0], raw[1]]).clamp(AUDIO_VOLUME_MIN, 0),
            _ => self.rate = u32::from_le_bytes([raw[0], raw[1], raw[2], 0]),
        }
        if let Some(IsoOut { tap: Some(tap), address, .. }) = &self.playback {
            if let Some(format) = self.format(*address) {
                tap.describe(&format)
            }
        }
    }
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
/// The last input report of one HID interface, for GET_REPORT and idle repeats.
#[derive(Clone, Copy, Default)]
struct LastReport {
    bytes: [u8; 8],
    len: usize,
}
impl LastReport {
    fn new(bytes: &[u8]) -> Self {
        let mut last = Self { bytes: [0; 8], len: bytes.len().min(8) };
        last.bytes[..last.len].copy_from_slice(&bytes[..last.len]);
        last
    }
    fn get(&self) -> &[u8] {
        &self.bytes[..self.len]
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
    product: Option<u16>,
    phase: Phase,
    resume: DeviceState,
    idle: [u8; 2],
    idle_elapsed: [u32; 2],
    protocol: [u8; 2],
    last: [LastReport; 2],
    serial_zero: bool,
    held_out: Option<u8>,
    pipes: [Pipe; 4],
    sound: SoundCard,
    halt: u32,
    enabled: u32,
}
impl Default for GadgetEngine {
    fn default() -> Self {
        Self::new(GadgetProfile::HidKeyboard)
    }
}
impl GadgetEngine {
    /// Received bytes the engine holds before it stops accepting OUT packets. The
    /// host then sees NAKs, so serial data waits instead of being lost.
    pub const RX_HOLD: usize = 2048;
    pub fn new(profile: GadgetProfile) -> Self {
        let mut engine = Self {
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
            vendor: VENDOR,
            product: None,
            phase: Phase::Idle,
            resume: DeviceState::Default,
            idle: [0; 2],
            idle_elapsed: [0; 2],
            protocol: [1; 2],
            last: Default::default(),
            serial_zero: false,
            held_out: None,
            pipes: Default::default(),
            sound: Default::default(),
            halt: 0,
            enabled: 0,
        };
        engine.reset(DeviceState::Detached);
        engine
    }
    pub fn identity(&self) -> (u16, u16) {
        (self.vendor, self.product.unwrap_or_else(|| product_id(self.profile)))
    }
    pub fn set_identity(&mut self, vendor: u16, product: u16) -> Result {
        if self.state != DeviceState::Detached {
            return Err(Error::Busy);
        }
        self.vendor = vendor;
        self.product = Some(product);
        Ok(())
    }
    fn reset(&mut self, state: DeviceState) {
        self.pipes = Default::default();
        self.sound = Default::default();
        self.phase = Phase::Idle;
        self.address = 0;
        self.leds = Default::default();
        self.coding = Default::default();
        self.lines = Default::default();
        self.break_ms = 0;
        self.idle = [0; 2];
        self.idle_elapsed = [0; 2];
        self.protocol = [1; 2];
        self.release_reports();
        self.serial_zero = false;
        self.held_out = None;
        self.halt = 0;
        self.enabled = 0;
        self.midi_rx.clear();
        self.serial_rx.clear();
        self.state = state;
    }
    /// Every control released: what a host sees before the first input.
    fn release_reports(&mut self) {
        for (i, last) in self.last.iter_mut().enumerate() {
            *last = match self.profile.hid(i as u16) {
                Some(Hid::Keyboard) => LastReport::new(&BootKeyboardReport::default().bytes()),
                Some(Hid::Mouse) => LastReport::new(&MouseReport::default().bytes()),
                Some(Hid::Gamepad) => LastReport::new(&GamepadReport::default().bytes()),
                Some(Hid::Media) => LastReport::new(&[MediaReport::CONSUMER_ID, 0, 0]),
                None => LastReport::default(),
            };
        }
    }
    pub fn connect(&mut self, t: &mut dyn GadgetTransport) -> Result {
        if self.state != DeviceState::Detached {
            self.disconnect(t)?
        }
        t.soft_connect(Speed::High)?;
        self.reset(DeviceState::Attached);
        self.bus(Note::Attached);
        Ok(())
    }
    pub fn disconnect(&mut self, t: &mut dyn GadgetTransport) -> Result {
        t.soft_disconnect()?;
        self.reset(DeviceState::Detached);
        self.bus(Note::Detached);
        Ok(())
    }
    /// The controller did not confirm its halt: keep no state that depends on it.
    pub(crate) fn lost(&mut self) {
        self.reset(DeviceState::Detached);
    }
    pub fn switch(&mut self, t: &mut dyn GadgetTransport, p: GadgetProfile) -> Result {
        let connected = self.state != DeviceState::Detached;
        if connected {
            self.disconnect(t)?
        }
        self.profile = p;
        self.reset(DeviceState::Detached);
        if connected {
            self.connect(t)?
        }
        Ok(())
    }
    pub fn bus(&mut self, note: Note) {
        self.telemetry.record(Direction::Bus, 0, note, &[])
    }
    fn enqueue(&mut self, ep: u8, bytes: &[u8]) -> Result {
        if !matches!(self.state, DeviceState::Configured(_)) || self.enabled & mask(ep) == 0 {
            return Err(Error::Disconnected);
        }
        self.pipes[usize::from(ep & 15)].enqueue(bytes)
    }
    /// Whether the endpoint can take another packet without building a backlog.
    pub fn ready(&self, ep: u8) -> bool {
        matches!(self.state, DeviceState::Configured(_))
            && self.enabled & mask(ep) != 0
            && self.pipes[usize::from(ep & 15)].pending.len() < 2
    }
    fn hid_report(&mut self, hid: Hid, data: &[u8], last: LastReport) -> Result {
        let Some(i) = (0..2).find(|&i| self.profile.hid(i) == Some(hid)) else {
            return Err(Error::Invalid);
        };
        let i = usize::from(i);
        let boot = hid == Hid::Mouse && self.protocol[i] == 0;
        self.enqueue(hid.endpoint(), &data[..if boot { MouseReport::BOOT_BYTES } else { data.len() }])?;
        self.last[i] = last;
        Ok(())
    }
    pub fn keyboard(&mut self, r: BootKeyboardReport) -> Result {
        let data = r.bytes();
        self.hid_report(Hid::Keyboard, &data, LastReport::new(&data))
    }
    pub fn mouse(&mut self, r: MouseReport) -> Result {
        // Motion is relative: a repeated report must not move the pointer again.
        let still = MouseReport { buttons: r.buttons, ..Default::default() };
        self.hid_report(Hid::Mouse, &r.bytes(), LastReport::new(&still.bytes()))
    }
    pub fn gamepad(&mut self, r: GamepadReport) -> Result {
        let data = r.bytes();
        self.hid_report(Hid::Gamepad, &data, LastReport::new(&data))
    }
    pub fn media(&mut self, r: MediaReport) -> Result {
        let (data, n) = r.bytes();
        self.hid_report(Hid::Media, &data[..n], LastReport::new(&data[..n]))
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
        if !bytes.is_empty() {
            // A host read ends at a short packet, so a full last one needs a zero-length one after it.
            self.serial_zero = bytes.len() % self.speed.bulk() as usize == 0;
        }
        Ok(())
    }
    pub(crate) fn rx_room(&self) -> bool {
        self.serial_rx.len() < Self::RX_HOLD && self.midi_rx.len() * 4 < Self::RX_HOLD
    }
    fn flush(&mut self, t: &mut dyn GadgetTransport) -> Result {
        if !matches!(self.state, DeviceState::Configured(_)) {
            return Ok(());
        }
        if self.held_out.is_some() && self.rx_room() {
            if let Some(ep) = self.held_out.take() {
                t.arm_out(ep, self.speed.bulk())?
            }
        }
        let serial = &mut self.pipes[usize::from(SERIAL_IN & 15)];
        if self.serial_zero && serial.pending.is_empty() {
            serial.enqueue(&[])?;
            self.serial_zero = false;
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
        for i in 0..2 {
            let Some(hid) = self.profile.hid(i as u16) else { continue };
            if self.idle[i] == 0 {
                continue;
            }
            self.idle_elapsed[i] = self.idle_elapsed[i].saturating_add(elapsed);
            let pipe = &mut self.pipes[usize::from(hid.endpoint() & 15)];
            if pipe.pending.is_empty() && self.idle_elapsed[i] >= u32::from(self.idle[i]) * 4 {
                let boot = hid == Hid::Mouse && self.protocol[i] == 0;
                let report = self.last[i].get();
                // On allocation failure the idle timer remains due on the next tick.
                let _ = pipe.enqueue(if boot { &report[..MouseReport::BOOT_BYTES] } else { report });
            }
        }
    }
    /// Milliseconds until [`Self::advance_ms`] repeats a report; `None` when no host asked for repeats.
    pub fn repeat_due_ms(&self) -> Option<u32> {
        if !matches!(self.state, DeviceState::Configured(_)) {
            return None;
        }
        (0..2)
            .filter(|&i| self.idle[i] != 0)
            // A repeat the host has not read yet leaves with its interrupt.
            .filter(|&i| self.profile.hid(i as u16).is_some_and(|hid| self.pipes[usize::from(hid.endpoint() & 15)].pending.is_empty()))
            .map(|i| (u32::from(self.idle[i]) * 4).saturating_sub(self.idle_elapsed[i]).max(1))
            .min()
    }
    /// An endpoint waits for the app to take what the host sent.
    pub fn holds_input(&self) -> bool {
        self.held_out.is_some()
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
        let mut moved = false;
        if let (DeviceState::Configured(_), Some(playback)) = (self.state, &mut self.sound.playback) {
            moved = playback.pump(t, &mut self.telemetry, |_| Ok(true))?;
        }
        let Some(e) = t.poll()? else { return Ok(moved) };
        match e {
            Event::Iso(_) => {}
            Event::Reset => {
                self.reset(DeviceState::Default);
                t.set_address(0)?;
                self.bus(Note::Reset)
            }
            Event::ConnectDone(s) => {
                self.speed = s;
                self.bus(if s == Speed::High {
                    Note::HighSpeed
                } else {
                    Note::FullSpeed
                })
            }
            Event::Disconnect => {
                // The pull-up stays on, so the next host finds the device.
                self.reset(DeviceState::Attached);
                self.bus(Note::Unplugged)
            }
            Event::Suspend => {
                if self.state != DeviceState::Suspended {
                    self.resume = self.state;
                    self.state = DeviceState::Suspended;
                    self.bus(Note::Suspend)
                }
            }
            Event::Resume => {
                if self.state == DeviceState::Suspended {
                    self.state = self.resume;
                    self.bus(Note::Resume)
                }
            }
            Event::Setup(s) => {
                self.abort_control(t)?;
                self.telemetry.record(Direction::Setup, 0, Note::Setup, &s.to_u64().to_le_bytes());
                self.setup(t, s)?
            }
            Event::ControlAborted => {
                self.abort_control(t)?;
                self.bus(Note::Superseded)
            }
            Event::InComplete(0x80) => match core::mem::replace(&mut self.phase, Phase::Idle) {
                Phase::DataIn(b, terminate) => {
                    self.telemetry.control(Direction::In, &b);
                    if terminate {
                        self.telemetry.record(Direction::In, 0, Note::Zero, &[]);
                    }
                    self.phase = Phase::StatusOut;
                    t.queue_ep0_out(ControlStage::Status3, 0)?
                }
                Phase::StatusIn(change) => {
                    self.telemetry.control(Direction::In, &[]);
                    self.apply(t, change)?
                }
                _ => self.stall(t)?,
            },
            Event::Out(0, b) => match core::mem::replace(&mut self.phase, Phase::Idle) {
                Phase::StatusOut if b.is_empty() => self.telemetry.control(Direction::Out, &[]),
                Phase::DataOut(s) => {
                    self.telemetry.control(Direction::Out, &b);
                    let change = match (s.request, b.as_slice()) {
                        (SET_REPORT, [v]) => Some(Change::Leds(v & 31)),
                        (SET_LINE_CODING, _) => CdcLineCoding::parse(&b).map(Change::Coding),
                        (UAC_SET_CUR, _) => self.sound.parse(s, &b),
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
                let hid = (0..2).find_map(|i| self.profile.hid(i).filter(|h| h.endpoint() == ep).map(|h| (i, h)));
                if let Some((i, _)) = hid {
                    self.idle_elapsed[usize::from(i)] = 0;
                }
                let b = pipe.pending.pop_front().ok_or(Error::Invalid)?;
                let note = match hid {
                    _ if b.is_empty() => Note::Zero,
                    Some((_, Hid::Keyboard)) => Note::Keyboard,
                    Some((_, Hid::Mouse)) => Note::Mouse,
                    Some((_, Hid::Gamepad)) => Note::Gamepad,
                    Some((_, Hid::Media)) => Note::Media,
                    None if self.profile.midi() => Note::Midi,
                    None => Note::Serial,
                };
                self.telemetry.record(Direction::In, ep, note, &b);
            }
            Event::Out(ep, b) => {
                if self.enabled & mask(ep) == 0 || b.len() > usize::from(self.speed.bulk()) {
                    return Err(Error::Invalid);
                }
                let (note, room) = if self.profile.midi() && ep == MIDI_OUT {
                    (Note::Midi, self.midi_rx.try_reserve(b.len() / 4))
                } else if self.profile == GadgetProfile::CdcSerial && ep == SERIAL_OUT {
                    (Note::Serial, self.serial_rx.try_reserve(b.len()))
                } else {
                    return Err(Error::Invalid);
                };
                if room.is_err() {
                    t.arm_out(ep, self.speed.bulk())?;
                    return Err(Error::OutOfMemory);
                }
                if note == Note::Midi {
                    // Unused 4-byte slots in a packet are zero.
                    self.midi_rx.extend(
                        b.chunks_exact(4).filter(|v| v[0] & 15 != 0).map(|v| MidiEventPacket([v[0], v[1], v[2], v[3]])),
                    )
                } else {
                    self.serial_rx.extend(&b)
                }
                self.telemetry.record(Direction::Out, ep, note, &b);
                if self.rx_room() {
                    t.arm_out(ep, self.speed.bulk())?
                } else {
                    self.held_out = Some(ep)
                }
            }
        }
        Ok(true)
    }
    fn stall(&mut self, t: &mut dyn GadgetTransport) -> Result {
        self.phase = Phase::Idle;
        self.bus(Note::Stall);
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
                    settings_of(&configuration(self.profile, self.speed), |_, setting| setting == 0)
                };
                t.configure_endpoints(&b)?;
                self.pipes = Default::default();
                self.enabled = 0;
                self.halt = 0;
                self.serial_zero = false;
                self.held_out = None;
                self.sound = SoundCard { sniffer: UacSniffer::new(&configuration(self.profile, self.speed)), ..Default::default() };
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
            Change::Stream(setting) => self.open_stream(t, setting)?,
            Change::Audio(s, raw) => self.sound.set(s, raw),
        }
        Ok(())
    }
    /// The audio interface's new setting: 0 stops the stream, the others are its sample sizes.
    fn open_stream(&mut self, t: &mut dyn GadgetTransport, setting: u8) -> Result {
        let old: &[u8] = if self.sound.playback.take().is_some() { &[AUDIO_OUT] } else { &[] };
        let config = settings_of(&configuration(self.profile, self.speed), |i, s| (i, s) == (AUDIO_STREAMING, setting));
        t.switch_endpoints(old, &config)?;
        self.sound.setting = setting;
        self.sound.sniffer.set_interface(AUDIO_STREAMING, setting);
        self.enabled &= !mask(AUDIO_OUT);
        let speed = self.speed;
        let mut endpoint = None;
        makepad_os_core::usb::walk_config(&config, |item| {
            if let makepad_os_core::usb::ConfigItem::Endpoint(e) = item {
                endpoint = Some(e)
            }
        });
        if let Some(e) = endpoint {
            self.enabled |= mask(e.address);
            let format = self.sound.format(e.address);
            let tap = format.and_then(|f| self.telemetry.taps.open(StreamSource::GadgetPlayback, &f, iso_interval_ns(&e, speed)));
            self.sound.playback = Some(IsoOut::new(&e, speed, tap));
        }
        Ok(())
    }
    fn setup(&mut self, t: &mut dyn GadgetTransport, s: SetupPacket) -> Result {
        let configured = matches!(self.state, DeviceState::Configured(_));
        let addressed = self.address != 0;
        let iface = s.index < self.profile.interfaces() as u16;
        let hid = self.profile.hid(s.index);
        let boot = hid.is_some_and(Hid::boot);
        let cdc = self.profile == GadgetProfile::CdcSerial && s.index == 0;
        let ep = s.index as u8;
        let valid_ep = s.index <= 255 && ep & 0x70 == 0 && self.enabled & mask(ep) != 0;
        let i = usize::from(s.index);
        let sound = self.profile == GadgetProfile::UsbAudio && configured;
        let streaming = sound && s.index == u16::from(AUDIO_STREAMING);
        if s.device_to_host() {
            let data = match (s.request_type, s.request, s.value) {
                (0x80, GET_DESCRIPTOR, v) if v == 0x100 && s.index == 0 => {
                    let (vendor, product) = self.identity();
                    device(self.profile, vendor, product)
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
                    let r = hid.map_or(&[][..], Hid::report);
                    if v == 0x2200 {
                        r.to_vec()
                    } else {
                        hid_descriptor(r).to_vec()
                    }
                }
                (0x80, GET_STATUS, 0) if s.index == 0 => vec![1, 0], // self-powered
                (0x81, GET_STATUS, 0) if configured && iface => vec![0, 0],
                (0x82, GET_STATUS, 0) if valid_ep || s.index == 0 || s.index == 128 => {
                    vec![u8::from(self.halt & mask(ep) != 0), 0]
                }
                (0x80, GET_CONFIGURATION, 0) if addressed && s.index == 0 => vec![u8::from(configured)],
                (0x81, GET_INTERFACE, 0) if streaming => vec![self.sound.setting],
                (0x81, GET_INTERFACE, 0) if configured && iface => vec![0],
                (0xa1, GET_IDLE, 0) if configured && hid.is_some() => vec![self.idle[i]],
                (0xa1, GET_PROTOCOL, 0) if configured && boot => vec![self.protocol[i]],
                (0xa1, GET_REPORT, 0x0200) if configured && hid == Some(Hid::Keyboard) => vec![self.leds.0],
                (0xa1, GET_REPORT, 0x0100) if configured && hid.is_some_and(|h| h != Hid::Media) => {
                    let report = self.last[i].get();
                    let short = hid == Some(Hid::Mouse) && self.protocol[i] == 0;
                    report[..if short { MouseReport::BOOT_BYTES } else { report.len() }].to_vec()
                }
                (0xa1, GET_REPORT, 0x0101 | 0x0102) if configured && hid == Some(Hid::Media) => {
                    let last = self.last[i].get();
                    let released: &[u8] = if s.value == 0x0101 { &[1, 0, 0] } else { &[2, 0, 0, 0, 0, 0, 0, 0] };
                    if last[0] == released[0] { last.to_vec() } else { released.to_vec() }
                }
                (0xa1, GET_LINE_CODING, 0) if configured && cdc => self.coding.bytes().to_vec(),
                _ => match self.sound.get(s).filter(|_| sound) {
                    Some(b) => b,
                    None => return self.stall(t),
                },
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
                && ((hid == Some(Hid::Keyboard)
                    && (s.request_type, s.request, s.value, s.length) == (0x21, SET_REPORT, 0x0200, 1))
                    || (cdc && (s.request_type, s.request, s.value, s.length) == (0x21, SET_LINE_CODING, 0, 7))
                    || (sound && self.sound.takes(s)))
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
            (1, SET_INTERFACE, v) if streaming && v <= u16::from(AUDIO_SETTINGS) => Change::Stream(v as u8),
            (1, SET_INTERFACE, 0) if configured && iface => Change::None,
            // Isochronous endpoints have no halt.
            (2, SET_FEATURE | CLEAR_FEATURE, 0) if configured && valid_ep && !sound => {
                Change::Halt(ep, s.request == SET_FEATURE)
            }
            (0x21, SET_PROTOCOL, v) if configured && boot && v < 2 => Change::Protocol(i, v as u8),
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
impl Peripheral for GadgetEngine {
    fn step(&mut self, t: &mut dyn GadgetTransport) -> Result<bool> {
        GadgetEngine::step(self, t)
    }
}
fn mask(ep: u8) -> u32 {
    1 << (2 * (ep & 15) + (ep >> 7))
}
