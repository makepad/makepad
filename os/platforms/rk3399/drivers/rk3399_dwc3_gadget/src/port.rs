//! The mailbox between an app and the thread that runs the controller.
//!
//! Both sides take the port only to copy a few bytes, so the app never waits for the
//! bus and the driver never waits for the app. Every queue is allocated once. When one
//! fills because the other side is not reading, serial data waits in its sender,
//! controls keep their latest state, and MIDI starts over from "all notes off".
use crate::{audio_tap::*, descriptors::*, gadget::*, passthrough::*, telemetry::*, usb2::*};
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use makepad_os_core::safe_hw::UsbError;

/// The version `OP_VERSION` answers. Operations and record fields are only added.
pub const PORT_VERSION: i64 = 2;
/// The most bytes one call carries.
pub const CALL_MAX: usize = 4096;
pub const OP_VERSION: u32 = 0;
/// Fill a [`PortStatus`].
pub const OP_STATUS: u32 = 1;
/// Turn the pull-up on as the profile numbered by the argument.
pub const OP_CONNECT: u32 = 2;
pub const OP_DISCONNECT: u32 = 3;
/// Send input; the argument is an [`Input`].
pub const OP_INPUT: u32 = 4;
/// Take what the host sent; the argument is [`Input::Midi`] or [`Input::Serial`].
pub const OP_RECEIVE: u32 = 5;
/// Copy [`BusEvent`] records newer than the sequence number in the argument.
pub const OP_EVENTS: u32 = 6;
/// Copy a [`FrontDeviceInfo`] for each device on the front port.
pub const OP_FRONT_LIST: u32 = 7;
/// Forward the front device numbered by the argument. A protected one answers `EBUSY`.
pub const OP_PASSTHROUGH_ATTACH: u32 = 8;
/// Stop forwarding and give the device back.
pub const OP_PASSTHROUGH_DETACH: u32 = 9;
/// Copy [`BusEventV2`] records newer than the sequence number in the argument.
pub const OP_EVENTS_V2: u32 = 10;
/// Set the [`TriggerRule`].
pub const OP_TRIGGER_RULE: u32 = 11;
/// Fill a [`TriggerStatus`].
pub const OP_TRIGGER_STATUS: u32 = 12;
/// Protect the front device numbered by the argument for the reason in the first byte; 0
/// lifts it. For the system's own use, never an app's.
pub const OP_PROTECT_DEV: u32 = 13;
/// Wait for a trigger match other than the one a [`TriggerWait`] names: 1 when there is one,
/// 0 when its time is over.
pub const OP_TRIGGER_WAIT: u32 = 14;

/// Copy a [`StreamInfo`] for each audio stream that passes the port.
pub const OP_AUDIO_STREAMS: u32 = 15;
/// Copy the frames of an audio stream after a [`ReadHeader`]; the argument is an [`audio_cursor`].
pub const OP_AUDIO_READ: u32 = 16;

/// [`OP_AUDIO_READ`]'s argument: the low 4 bits of the stream's number, which no two listed streams
/// share, and the low 28 of the first frame wanted. A buffer that answers cannot carry it.
pub fn audio_cursor(id: u32, frame: u64) -> u32 {
    id << 28 | frame as u32 & AUDIO_FRAMES
}
const AUDIO_FRAMES: u32 = (1 << 28) - 1;

/// What [`OP_TRIGGER_WAIT`] takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriggerWait {
    /// `TriggerStatus::seq` of the last match the caller knows.
    pub seen: u64,
    pub timeout_ns: u64,
}
impl TriggerWait {
    pub const BYTES: usize = 16;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..8].copy_from_slice(&self.seen.to_le_bytes());
        b[8..].copy_from_slice(&self.timeout_ns.to_le_bytes());
        b
    }
    pub fn parse(b: &[u8]) -> Option<Self> {
        let (seen, rest) = b.split_first_chunk()?;
        Some(Self { seen: u64::from_le_bytes(*seen), timeout_ns: u64::from_le_bytes(*rest.first_chunk()?) })
    }
}

/// Whether the operation writes its result into the caller's buffer. The others read it.
pub fn answers(op: u32) -> bool {
    matches!(op, OP_STATUS | OP_RECEIVE | OP_EVENTS | OP_FRONT_LIST | OP_EVENTS_V2 | OP_TRIGGER_STATUS | OP_AUDIO_STREAMS | OP_AUDIO_READ)
}

pub const EPERM: i64 = -1;
pub const EAGAIN: i64 = -11;
pub const EBUSY: i64 = -16;
pub const ENODEV: i64 = -19;
pub const EINVAL: i64 = -22;
pub const ENOTCONN: i64 = -107;

/// Why a front device cannot be forwarded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Protection {
    #[default]
    None = 0,
    /// The system's Wi-Fi adapter.
    Wifi = 1,
    /// The disk the system runs from.
    OsStore = 2,
    /// The Ethernet adapter that carries the network.
    UplinkNet = 3,
    Hub = 4,
}
impl Protection {
    pub fn from_wire(b: u8) -> Option<Self> {
        [Self::None, Self::Wifi, Self::OsStore, Self::UplinkNet, Self::Hub].get(usize::from(b)).copied()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontDeviceInfo {
    /// Never used twice while the system runs.
    pub dev_id: u32,
    pub vendor: u16,
    pub product: u16,
    /// Of the device, or of its first interface when the device leaves it to them.
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// 1 full, 2 low, 3 high, 4 and 5 SuperSpeed.
    pub speed: u8,
    pub root_port: u8,
    /// Hubs between the port and the device; `route` has each one's port, 4 bits a hub.
    pub depth: u8,
    pub route: u32,
    /// `USB_BOUND_*` bits: the system's drivers that use it now.
    pub bound: u32,
    pub protected: Protection,
    /// Text, padded with zeros.
    pub name: [u8; 48],
}
impl FrontDeviceInfo {
    pub const BYTES: usize = 72;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..4].copy_from_slice(&self.dev_id.to_le_bytes());
        b[4..6].copy_from_slice(&self.vendor.to_le_bytes());
        b[6..8].copy_from_slice(&self.product.to_le_bytes());
        b[8..15].copy_from_slice(&[
            self.class, self.subclass, self.protocol, self.speed, self.root_port, self.depth, self.protected as u8,
        ]);
        b[16..20].copy_from_slice(&self.route.to_le_bytes());
        b[20..24].copy_from_slice(&self.bound.to_le_bytes());
        b[24..].copy_from_slice(&self.name);
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let half = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let word = |at: usize| u32::from(half(at)) | u32::from(half(at + 2)) << 16;
        let mut name = [0; 48];
        name.copy_from_slice(&b[24..]);
        Some(Self {
            dev_id: word(0),
            vendor: half(4),
            product: half(6),
            class: b[8],
            subclass: b[9],
            protocol: b[10],
            speed: b[11],
            root_port: b[12],
            depth: b[13],
            protected: Protection::from_wire(b[14])?,
            route: word(16),
            bound: word(20),
            name,
        })
    }
    pub fn name(&self) -> &str {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}
/// The front port as the board reaches it.
pub trait FrontHub {
    fn list(&self) -> Vec<FrontDeviceInfo>;
    /// 0, or a negative errno.
    fn protect(&self, dev_id: u32, reason: Protection) -> i64;
    /// Take the device from the system's drivers; dropping the result gives it back.
    fn claim(&self, dev_id: u32) -> Result<Box<dyn FrontUsbHost>>;
}
/// [`GadgetPort::call`] on a board with a front port. The hub is never asked while the port
/// is held.
pub fn call(port: &impl PortAccess, hub: &dyn FrontHub, op: u32, arg: u32, data: &mut [u8]) -> i64 {
    match op {
        OP_FRONT_LIST => {
            let mut n = 0;
            for (out, info) in data.chunks_exact_mut(FrontDeviceInfo::BYTES).zip(hub.list()) {
                out.copy_from_slice(&info.bytes());
                n += FrontDeviceInfo::BYTES as i64;
            }
            n
        }
        OP_PASSTHROUGH_ATTACH => match hub.list().iter().find(|d| d.dev_id == arg) {
            None => ENODEV,
            Some(d) if d.protected != Protection::None => EBUSY,
            Some(_) => port.with(|p| {
                p.request(Some(Wanted::Front(arg)));
                0
            }),
        },
        OP_PROTECT_DEV => match data.first().and_then(|&b| Protection::from_wire(b)) {
            Some(reason) => hub.protect(arg, reason),
            None => EINVAL,
        },
        _ => port.with(|p| p.call(op, arg, data)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Input {
    Keyboard = 0,
    Mouse = 1,
    Midi = 2,
    Serial = 3,
    Gamepad = 4,
    Media = 5,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum LinkState {
    /// The pull-up is off.
    #[default]
    Detached = 0,
    /// The pull-up is on and no host has reset the bus.
    Attached = 1,
    Default = 2,
    Addressed = 3,
    Configured = 4,
    Suspended = 5,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    pub state: LinkState,
    pub profile: GadgetProfile,
    pub speed: Speed,
    pub address: u8,
    pub leds: KeyboardLeds,
    pub lines: CdcControlLines,
    /// Whether the PHY sees a host's VBUS, where the board can tell.
    pub cable: Option<bool>,
    /// The error that turned the port off.
    pub error: Option<Error>,
    pub coding: CdcLineCoding,
    pub break_ms: u16,
    pub vendor: u16,
    pub product: u16,
    pub sequence: u32,
    pub overflows: u32,
    pub counters: Counters,
    /// The front device being forwarded; `profile` means nothing then. 0 for none.
    pub passthrough: u32,
}
impl Default for PortStatus {
    fn default() -> Self {
        Self {
            state: LinkState::Detached,
            profile: GadgetProfile::default(),
            speed: Speed::Full,
            address: 0,
            leds: Default::default(),
            lines: Default::default(),
            cable: None,
            error: None,
            coding: Default::default(),
            break_ms: 0,
            vendor: VENDOR,
            product: product_id(GadgetProfile::default()),
            sequence: 0,
            overflows: 0,
            counters: Default::default(),
            passthrough: 0,
        }
    }
}
const ERRORS: [Error; 7] = [
    Error::Hardware, Error::OutOfMemory, Error::Timeout, Error::Busy, Error::Invalid, Error::Disconnected,
    Error::Stalled,
];
impl PortStatus {
    pub const BYTES: usize = 64;
    pub fn configured(&self) -> bool {
        self.state == LinkState::Configured
    }
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..8].copy_from_slice(&[
            self.state as u8,
            self.profile as u8,
            u8::from(self.speed == Speed::High),
            self.address,
            self.leds.0,
            u8::from(self.lines.dtr) | u8::from(self.lines.rts) << 1,
            self.cable.map_or(2, u8::from),
            self.error.and_then(|e| ERRORS.iter().position(|&v| v == e)).map_or(0, |i| i as u8 + 1),
        ]);
        b[8..15].copy_from_slice(&self.coding.bytes());
        b[16..18].copy_from_slice(&self.break_ms.to_le_bytes());
        b[18..20].copy_from_slice(&self.vendor.to_le_bytes());
        b[20..22].copy_from_slice(&self.product.to_le_bytes());
        b[24..28].copy_from_slice(&self.sequence.to_le_bytes());
        b[28..32].copy_from_slice(&self.overflows.to_le_bytes());
        b[32..40].copy_from_slice(&self.counters.tx_bytes.to_le_bytes());
        b[40..48].copy_from_slice(&self.counters.rx_bytes.to_le_bytes());
        b[48..52].copy_from_slice(&self.counters.tx_packets.to_le_bytes());
        b[52..56].copy_from_slice(&self.counters.rx_packets.to_le_bytes());
        b[56..60].copy_from_slice(&self.counters.setup_count.to_le_bytes());
        b[60..].copy_from_slice(&self.passthrough.to_le_bytes());
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let half = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let word = |at: usize| u32::from(half(at)) | u32::from(half(at + 2)) << 16;
        let long = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
        use LinkState::*;
        Some(Self {
            state: *[Detached, Attached, Default, Addressed, Configured, Suspended].get(usize::from(b[0]))?,
            profile: GadgetProfile::from_index(b[1].into())?,
            speed: if b[2] == 0 { Speed::Full } else { Speed::High },
            address: b[3],
            leds: KeyboardLeds(b[4]),
            lines: CdcControlLines { dtr: b[5] & 1 != 0, rts: b[5] & 2 != 0 },
            cable: (b[6] < 2).then_some(b[6] == 1),
            error: b[7].checked_sub(1).and_then(|i| ERRORS.get(usize::from(i)).copied()),
            coding: CdcLineCoding::parse(&b[8..15])?,
            break_ms: half(16),
            vendor: half(18),
            product: half(20),
            sequence: word(24),
            overflows: word(28),
            counters: Counters {
                tx_bytes: long(32),
                rx_bytes: long(40),
                tx_packets: word(48),
                rx_packets: word(52),
                setup_count: word(56),
            },
            passthrough: word(60),
        })
    }
}

/// Control states wait here for the endpoint. A full queue keeps its newest entry
/// current, so a release is never the report that gets lost.
struct Reports<T>(VecDeque<T>);
impl<T: Copy> Reports<T> {
    const CAPACITY: usize = 64;
    fn new() -> Self {
        Self(VecDeque::with_capacity(Self::CAPACITY))
    }
    /// False when an older state was replaced to make room.
    fn push(&mut self, value: T) -> bool {
        let room = self.0.len() < Self::CAPACITY;
        if !room {
            self.0.pop_back();
        }
        self.0.push_back(value);
        room
    }
}
/// What the rear port is to be.
#[derive(Clone, Copy)]
enum Wanted {
    Profile(GadgetProfile),
    /// The front device of this number.
    Front(u32),
}
pub struct GadgetPort {
    pub status: PortStatus,
    /// What the app wants connected, and a count of its requests.
    wanted: Option<Wanted>,
    requests: u32,
    keyboard: Reports<BootKeyboardReport>,
    mouse: Reports<MouseReport>,
    gamepad: Reports<GamepadReport>,
    media: Reports<MediaReport>,
    midi_tx: VecDeque<MidiEventPacket>,
    midi_rx: VecDeque<MidiEventPacket>,
    serial_tx: VecDeque<u8>,
    serial_rx: VecDeque<u8>,
    events: BusTelemetryRing,
    taps: AudioTaps,
    rule: TriggerRule,
    trigger: Arc<TriggerCell>,
}
impl Default for GadgetPort {
    fn default() -> Self {
        Self {
            status: Default::default(),
            wanted: None,
            requests: 0,
            keyboard: Reports::new(),
            mouse: Reports::new(),
            gamepad: Reports::new(),
            media: Reports::new(),
            midi_tx: VecDeque::with_capacity(Self::MIDI),
            midi_rx: VecDeque::with_capacity(Self::MIDI),
            serial_tx: VecDeque::with_capacity(Self::SERIAL),
            serial_rx: VecDeque::with_capacity(Self::SERIAL),
            events: Default::default(),
            taps: Default::default(),
            rule: Default::default(),
            trigger: Default::default(),
        }
    }
}
impl GadgetPort {
    const MIDI: usize = 256;
    const SERIAL: usize = 8192;

    /// Serve one operation: a byte or record count, or a negative errno.
    pub fn call(&mut self, op: u32, arg: u32, data: &mut [u8]) -> i64 {
        match op {
            OP_VERSION => PORT_VERSION,
            OP_STATUS => {
                let Some(out) = data.get_mut(..PortStatus::BYTES) else { return EINVAL };
                out.copy_from_slice(&self.status.bytes());
                PortStatus::BYTES as i64
            }
            OP_CONNECT => {
                let Some(profile) = GadgetProfile::from_index(arg) else { return EINVAL };
                self.request(Some(Wanted::Profile(profile)));
                0
            }
            OP_DISCONNECT => {
                self.request(None);
                0
            }
            OP_INPUT => self.input(arg, data),
            OP_RECEIVE if arg == Input::Midi as u32 => {
                let mut n = 0;
                for out in data.chunks_exact_mut(4) {
                    let Some(packet) = self.midi_rx.pop_front() else { break };
                    out.copy_from_slice(&packet.0);
                    n += 4;
                }
                n
            }
            OP_RECEIVE if arg == Input::Serial as u32 => {
                let n = data.len().min(self.serial_rx.len());
                for (out, byte) in data.iter_mut().zip(self.serial_rx.drain(..n)) {
                    *out = byte
                }
                n as i64
            }
            OP_EVENTS => {
                let mut n = 0;
                for (out, event) in data.chunks_exact_mut(BusEvent::BYTES).zip(self.events.since(arg)) {
                    out.copy_from_slice(&event.v1().bytes());
                    n += BusEvent::BYTES as i64;
                }
                n
            }
            OP_EVENTS_V2 => {
                let mut n = 0;
                for (out, event) in data.chunks_exact_mut(BusEventV2::BYTES).zip(self.events.since(arg)) {
                    out.copy_from_slice(&event.bytes());
                    n += BusEventV2::BYTES as i64;
                }
                n
            }
            OP_PASSTHROUGH_DETACH => {
                if matches!(self.wanted, Some(Wanted::Front(_))) {
                    self.request(None);
                }
                0
            }
            OP_TRIGGER_RULE => {
                let Some(rule) = data.first_chunk().and_then(TriggerRule::parse) else { return EINVAL };
                self.rule = rule;
                self.trigger.arm(rule.enabled);
                0
            }
            OP_TRIGGER_STATUS => {
                let Some(out) = data.get_mut(..TriggerStatus::BYTES) else { return EINVAL };
                out.copy_from_slice(&self.trigger.status().bytes());
                TriggerStatus::BYTES as i64
            }
            OP_AUDIO_STREAMS => {
                let mut n = 0;
                for (out, stream) in data.chunks_exact_mut(StreamInfo::BYTES).zip(self.taps.iter()) {
                    out.copy_from_slice(&stream.info().bytes());
                    n += StreamInfo::BYTES as i64;
                }
                n
            }
            OP_AUDIO_READ => match self.taps.iter().find(|s| s.id << 28 == arg & !AUDIO_FRAMES) {
                Some(stream) => read_stream(stream, arg, data),
                None => ENODEV,
            },
            // One look: the port's owner does the waiting, without the port's lock.
            OP_TRIGGER_WAIT => match TriggerWait::parse(data) {
                Some(wait) => i64::from(self.trigger.status().seq != wait.seen),
                None => EINVAL,
            },
            // A port without a front one (`call`).
            OP_FRONT_LIST | OP_PASSTHROUGH_ATTACH | OP_PROTECT_DEV => ENODEV,
            _ => EINVAL,
        }
    }
    fn request(&mut self, wanted: Option<Wanted>) {
        self.wanted = wanted;
        self.requests = self.requests.wrapping_add(1);
        self.clear_input(true);
        self.midi_rx.clear();
        self.serial_rx.clear();
        // Input sent for the new function must not reach the old one.
        self.status.state = LinkState::Detached;
    }
    fn input(&mut self, kind: u32, data: &[u8]) -> i64 {
        if !self.status.configured() || self.status.passthrough != 0 {
            return ENOTCONN;
        }
        let profile = self.status.profile;
        let has = |hid| (0..2).any(|i| profile.hid(i) == Some(hid));
        let kept = match kind {
            k if k == Input::Keyboard as u32 && has(Hid::Keyboard) => {
                let Ok(b) = data.try_into() else { return EINVAL };
                self.keyboard.push(BootKeyboardReport::parse(b))
            }
            k if k == Input::Mouse as u32 && has(Hid::Mouse) => {
                let Ok(b) = data.try_into() else { return EINVAL };
                self.push_mouse(MouseReport::parse(b))
            }
            k if k == Input::Gamepad as u32 && has(Hid::Gamepad) => {
                let Ok(b) = data.try_into() else { return EINVAL };
                self.gamepad.push(GamepadReport::parse(b))
            }
            k if k == Input::Media as u32 && has(Hid::Media) => {
                let Some(report) = MediaReport::parse(data) else { return EINVAL };
                self.media.push(report)
            }
            k if k == Input::Midi as u32 && profile.midi() => {
                if data.is_empty() || data.len() % 4 != 0 {
                    return EINVAL;
                }
                let mut kept = true;
                for v in data.chunks_exact(4) {
                    kept &= self.push_midi(MidiEventPacket([v[0], v[1], v[2], v[3]]));
                }
                kept
            }
            k if k == Input::Serial as u32 && profile == GadgetProfile::CdcSerial => {
                let n = data.len().min(Self::SERIAL - self.serial_tx.len());
                if n == 0 && !data.is_empty() {
                    return EAGAIN;
                }
                self.serial_tx.extend(&data[..n]);
                return n as i64;
            }
            _ => return EINVAL,
        };
        if !kept {
            self.status.overflows = self.status.overflows.wrapping_add(1);
        }
        data.len() as i64
    }
    /// Motion that has not been sent yet adds up; a button change keeps its place in time.
    fn push_mouse(&mut self, new: MouseReport) -> bool {
        if let Some(last) = self.mouse.0.back_mut() {
            let sum = |a: i8, b: i8| a.checked_add(b).filter(|&v| v != i8::MIN);
            if let (true, Some(dx), Some(dy), Some(wheel), Some(pan)) = (
                last.buttons == new.buttons,
                sum(last.dx, new.dx),
                sum(last.dy, new.dy),
                sum(last.wheel, new.wheel),
                sum(last.pan, new.pan),
            ) {
                *last = MouseReport { buttons: new.buttons, dx, dy, wheel, pan };
                return true;
            }
        }
        self.mouse.push(new)
    }
    fn push_midi(&mut self, packet: MidiEventPacket) -> bool {
        let room = self.midi_tx.len() < Self::MIDI;
        if !room {
            // Dropping events one by one could lose a note-off and leave the note sounding.
            self.midi_tx.clear();
            for channel in 0..16 {
                self.midi_tx.push_back(MidiEventPacket::control_change(channel, 123, 0));
            }
        }
        self.midi_tx.push_back(packet);
        room
    }
    fn clear_input(&mut self, serial: bool) {
        self.keyboard.0.clear();
        self.mouse.0.clear();
        self.gamepad.0.clear();
        self.media.0.clear();
        self.midi_tx.clear();
        if serial {
            self.serial_tx.clear();
        }
    }
    /// Hand the engine what its endpoints can take now.
    fn feed(&mut self, engine: &mut GadgetEngine) -> Result {
        fn drain<T: Copy>(
            engine: &mut GadgetEngine, ep: u8, queue: &mut VecDeque<T>,
            send: impl Fn(&mut GadgetEngine, T) -> Result,
        ) -> Result {
            while engine.ready(ep) {
                let Some(&value) = queue.front() else { break };
                send(engine, value)?;
                queue.pop_front();
            }
            Ok(())
        }
        match engine.profile {
            GadgetProfile::HidGamepad => drain(engine, GAMEPAD_IN, &mut self.gamepad.0, GadgetEngine::gamepad)?,
            GadgetProfile::HidMedia => drain(engine, MEDIA_IN, &mut self.media.0, GadgetEngine::media)?,
            GadgetProfile::CdcSerial => {
                while !self.serial_tx.is_empty() && engine.ready(SERIAL_IN) {
                    let n = self.serial_tx.len().min(engine.speed.bulk().into());
                    let mut packet = [0; 512];
                    for (out, &byte) in packet[..n].iter_mut().zip(&self.serial_tx) {
                        *out = byte
                    }
                    engine.serial(&packet[..n])?;
                    self.serial_tx.drain(..n);
                }
            }
            _ => {
                if engine.profile.keyboard() {
                    drain(engine, KEY_IN, &mut self.keyboard.0, GadgetEngine::keyboard)?
                }
                if engine.profile.mouse() {
                    drain(engine, MOUSE_IN, &mut self.mouse.0, GadgetEngine::mouse)?
                }
                if engine.profile.midi() {
                    drain(engine, MIDI_IN, &mut self.midi_tx, GadgetEngine::midi)?
                }
            }
        }
        Ok(())
    }
    /// Publish the engine's state, received data and new bus events.
    fn publish(
        &mut self, engine: &mut GadgetEngine, front: Option<&(u32, PassthroughEngine)>, cable: Option<bool>,
        error: Option<Error>,
    ) {
        let state = match front.map_or(engine.state, |(_, front)| front.state) {
            DeviceState::Detached => LinkState::Detached,
            DeviceState::Attached => LinkState::Attached,
            DeviceState::Default => LinkState::Default,
            DeviceState::Addressed(_) => LinkState::Addressed,
            DeviceState::Configured(_) => LinkState::Configured,
            DeviceState::Suspended => LinkState::Suspended,
        };
        if self.status.configured() && state != LinkState::Configured {
            self.clear_input(state != LinkState::Suspended);
        }
        if self.status.state == LinkState::Suspended && state == LinkState::Configured {
            // Whatever was held when the host slept has been let go since.
            match engine.profile {
                GadgetProfile::HidGamepad => drop(self.gamepad.push(Default::default())),
                GadgetProfile::HidMedia => drop(self.media.push(MediaReport::Consumer(0))),
                p => {
                    if p.keyboard() {
                        self.keyboard.push(Default::default());
                    }
                    if p.mouse() {
                        self.mouse.push(Default::default());
                    }
                }
            }
        }
        for packet in engine.midi_rx.drain(..) {
            if self.midi_rx.len() == Self::MIDI {
                self.midi_rx.pop_front();
                self.status.overflows = self.status.overflows.wrapping_add(1);
            }
            self.midi_rx.push_back(packet);
        }
        let room = (Self::SERIAL - self.serial_rx.len()).min(engine.serial_rx.len());
        self.serial_rx.extend(engine.serial_rx.drain(..room));
        for &event in engine.telemetry.since(self.events.sequence()) {
            self.events.mirror(event)
        }
        if engine.telemetry.taps.sweep() {
            self.taps = engine.telemetry.taps.clone()
        }
        let (vendor, product) = front.map_or_else(|| engine.identity(), |(_, front)| front.identity());
        self.status = PortStatus {
            state,
            profile: engine.profile,
            speed: front.map_or(engine.speed, |(_, front)| front.speed),
            address: front.map_or(engine.address, |(_, front)| front.address),
            leds: engine.leds,
            lines: engine.lines,
            cable,
            error,
            coding: engine.coding,
            break_ms: engine.break_ms,
            vendor,
            product,
            sequence: engine.telemetry.sequence(),
            overflows: self.status.overflows,
            counters: engine.telemetry.counters,
            passthrough: front.map_or(0, |&(dev_id, _)| dev_id),
        };
    }
}
fn read_stream(stream: &AudioMonitorStream, arg: u32, data: &mut [u8]) -> i64 {
    let Some((head, body)) = data.split_first_chunk_mut::<{ ReadHeader::BYTES }>() else { return EINVAL };
    let channels = usize::from(stream.channels);
    // The newest frame that ends in the cursor's bits.
    let tail = stream.tail();
    let mut cursor = tail - u64::from((tail as u32).wrapping_sub(arg) & AUDIO_FRAMES).min(tail);
    let mut block = [0; 256];
    let whole = block.len() / channels * channels;
    let mut answer: Option<ReadHeader> = None;
    let mut used = 0;
    loop {
        let room = (body.len() - used) / 4;
        let part = &mut block[..whole.min(room / channels * channels)];
        let read = stream.read(&mut cursor, part);
        let head = answer.get_or_insert_with(|| ReadHeader {
            start: read.start,
            t_ns: stream.time_of(read.start),
            skipped: read.skipped,
            frames: 0,
            channels: channels as u32,
        });
        // A gap inside one answer is for the next call to report.
        if read.frames == 0 || read.start != head.start + u64::from(head.frames) {
            break;
        }
        for (out, sample) in body[used..].chunks_exact_mut(4).zip(&part[..read.frames * channels]) {
            out.copy_from_slice(&sample.to_le_bytes())
        }
        head.frames += read.frames as u32;
        used += read.frames * channels * 4;
    }
    *head = answer.unwrap_or_default().bytes();
    (ReadHeader::BYTES + used) as i64
}
/// How the driver reaches the port it shares with the app. `f` only copies memory.
pub trait PortAccess {
    fn with<R>(&self, f: impl FnOnce(&mut GadgetPort) -> R) -> R;
}
impl PortAccess for core::cell::RefCell<GadgetPort> {
    fn with<R>(&self, f: impl FnOnce(&mut GadgetPort) -> R) -> R {
        f(&mut self.borrow_mut())
    }
}
/// Owns the engine and moves data between the port and a transport.
pub struct GadgetWorker {
    /// Its ring records what a forwarded device does too.
    pub engine: GadgetEngine,
    /// Reaches the devices a request may forward, on a board that has a front port.
    pub hub: Option<Box<dyn FrontHub + Send>>,
    /// The device being forwarded. The engine is detached meanwhile.
    pub(crate) front: Option<(u32, PassthroughEngine)>,
    /// What the board reports about VBUS, for the status.
    pub cable: Option<bool>,
    /// The transport's interrupt, the app's calls and the forwarded device all end the wait
    /// between two turns, so a turn is due only for what none of them reports.
    pub event_driven: bool,
    /// The last turn ended with work left.
    more: bool,
    requests: u32,
    overflows: u32,
    error: Option<Error>,
    quiet_ms: u32,
}
impl Default for GadgetWorker {
    fn default() -> Self {
        Self {
            engine: GadgetEngine::default(),
            hub: None,
            front: None,
            cable: None,
            event_driven: false,
            more: false,
            requests: 0,
            overflows: 0,
            error: None,
            quiet_ms: 0,
        }
    }
}
impl GadgetWorker {
    /// Events handled in one turn, so a busy host cannot keep the thread from the app.
    const BURST: usize = 64;
    /// Between two looks at what raises no interrupt: the cable, for the status.
    const EVENT_IDLE_MS: u32 = 1000;

    /// One pass over requests, input, the bus and results. Answers how many
    /// milliseconds may pass before the next, or `None` while the port is off. 0 asks for
    /// one as soon as others had the core: a forwarded device is in the middle of traffic, or
    /// with `event_driven` the last turn left work.
    pub fn turn(&mut self, port: &impl PortAccess, t: &mut dyn GadgetTransport, elapsed_ms: u32) -> Option<u32> {
        self.engine.telemetry.now_ms = self.engine.telemetry.now_ms.wrapping_add(elapsed_ms);
        let (wanted, requests, overflows) = port.with(|p| {
            let ring = &mut self.engine.telemetry;
            ring.rule = p.rule;
            if !Arc::ptr_eq(&ring.trigger, &p.trigger) {
                ring.trigger = p.trigger.clone();
            }
            (p.wanted, p.requests, p.status.overflows)
        });
        if overflows != self.overflows {
            self.overflows = overflows;
            self.engine.bus(Note::Overflow);
        }
        if requests != self.requests {
            self.requests = requests;
            self.error = None;
            self.quiet_ms = 0;
            if let Err(e) = self.follow(wanted, t) {
                self.fail(t, e)
            }
        }
        self.more = false;
        // An isochronous packet counts without an event.
        let activity = |ring: &BusTelemetryRing| (ring.sequence(), ring.counters.rx_packets, ring.counters.tx_packets);
        let before = activity(&self.engine.telemetry);
        if self.state() != DeviceState::Detached {
            if let Err(e) = self.run(port, t, elapsed_ms) {
                self.fail(t, e)
            }
        }
        self.publish(port);
        // The app's side took what the endpoint waited for.
        self.more |= self.engine.holds_input() && self.engine.rx_room();
        self.quiet_ms = if activity(&self.engine.telemetry) == before {
            self.quiet_ms.saturating_add(elapsed_ms)
        } else {
            0
        };
        match self.state() {
            DeviceState::Detached => None,
            _ if self.event_driven && self.more => Some(0),
            _ if self.event_driven => Some(self.engine.repeat_due_ms().map_or(Self::EVENT_IDLE_MS, |ms| ms.min(Self::EVENT_IDLE_MS))),
            DeviceState::Configured(_) if self.front.is_some() && self.quiet_ms == 0 => Some(0),
            DeviceState::Attached if self.quiet_ms > 1000 => Some(20),
            _ if self.quiet_ms > 500 => Some(4),
            _ => Some(1),
        }
    }
    /// Skipped while a newer request waits, so the app never sees the old function's state.
    pub fn publish(&mut self, port: &impl PortAccess) {
        port.with(|p| {
            if p.requests == self.requests {
                p.publish(&mut self.engine, self.front.as_ref(), self.cable, self.error)
            }
        });
    }
    fn state(&self) -> DeviceState {
        self.front.as_ref().map_or(self.engine.state, |(_, front)| front.state)
    }
    fn follow(&mut self, wanted: Option<Wanted>, t: &mut dyn GadgetTransport) -> Result {
        if self.front.is_some() {
            self.stop_forwarding(t, Note::Detached)?
        } else if self.engine.state != DeviceState::Detached {
            self.engine.disconnect(t)?
        }
        match wanted {
            None => Ok(()),
            Some(Wanted::Profile(profile)) => {
                self.engine.profile = profile;
                self.engine.connect(t)
            }
            Some(Wanted::Front(dev_id)) => {
                let device = self.hub.as_ref().ok_or(Error::Invalid)?.claim(dev_id)?;
                let mut front = PassthroughEngine::new(device).map_err(|e| match e {
                    UsbError::Disconnected => Error::Disconnected,
                    UsbError::Stall => Error::Stalled,
                    UsbError::Timeout => Error::Timeout,
                    _ => Error::Hardware,
                })?;
                self.engine.telemetry.mode = FLAG_PASSTHROUGH;
                self.engine.telemetry.taps.device_id = dev_id;
                let connected = front.connect(t, &mut self.engine.telemetry);
                self.front = Some((dev_id, front));
                connected
            }
        }
    }
    /// The host sees an unplug first; the device returns to the system after it.
    fn stop_forwarding(&mut self, t: &mut dyn GadgetTransport, note: Note) -> Result {
        let stopped = t.soft_disconnect();
        self.engine.bus(note);
        self.engine.telemetry.mode = 0;
        self.engine.telemetry.taps.device_id = 0;
        self.front = None;
        stopped
    }
    fn run(&mut self, port: &impl PortAccess, t: &mut dyn GadgetTransport, elapsed_ms: u32) -> Result {
        self.more = true;
        if let Some((_, front)) = &mut self.front {
            for _ in 0..Self::BURST {
                match front.step(t, &mut self.engine.telemetry) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.more = false;
                        break;
                    }
                    Err(Error::Disconnected) => return self.stop_forwarding(t, Note::FrontUnplugged),
                    Err(e) => return Err(e),
                }
            }
            return Ok(());
        }
        self.engine.advance_ms(elapsed_ms);
        for _ in 0..Self::BURST {
            port.with(|p| if p.requests == self.requests { p.feed(&mut self.engine) } else { Ok(()) })?;
            match self.engine.step(t) {
                Ok(true) => {}
                Ok(false) => {
                    self.more = false;
                    break;
                }
                Err(Error::OutOfMemory) => {
                    self.engine.bus(Note::MemoryError);
                    self.more = false;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    /// Turn the port off and say why. The app decides whether to connect again.
    fn fail(&mut self, t: &mut dyn GadgetTransport, e: Error) {
        self.engine.bus(match e {
            Error::OutOfMemory => Note::MemoryError,
            Error::Timeout => Note::TimeoutError,
            Error::Hardware => Note::HardwareError,
            _ => Note::ProtocolError,
        });
        self.error = Some(e);
        if self.front.is_some() {
            // The transport reports its own failure; the port is off either way.
            let _ = self.stop_forwarding(t, Note::Detached);
        } else if self.engine.disconnect(t).is_err() {
            self.engine.lost();
        }
    }
}
/// The app's side of the port, wherever the driver runs.
pub trait GadgetLink {
    fn call(&mut self, op: u32, arg: u32, data: &mut [u8]) -> i64;

    fn status(&mut self) -> Option<PortStatus> {
        let mut b = [0; PortStatus::BYTES];
        (self.call(OP_STATUS, 0, &mut b) == b.len() as i64).then(|| PortStatus::parse(&b))?
    }
    fn connect(&mut self, profile: GadgetProfile) -> i64 {
        self.call(OP_CONNECT, profile as u32, &mut [])
    }
    fn disconnect(&mut self) -> i64 {
        self.call(OP_DISCONNECT, 0, &mut [])
    }
    fn send(&mut self, input: Input, bytes: &[u8]) -> i64 {
        let mut b = [0; 8];
        let Some(part) = b.get_mut(..bytes.len()) else { return EINVAL };
        part.copy_from_slice(bytes);
        self.call(OP_INPUT, input as u32, part)
    }
    /// How many bytes were taken; the rest is the caller's to send later.
    fn write_serial(&mut self, bytes: &mut [u8]) -> usize {
        let n = bytes.len().min(CALL_MAX);
        self.call(OP_INPUT, Input::Serial as u32, &mut bytes[..n]).max(0) as usize
    }
    fn receive_midi(&mut self, out: &mut Vec<MidiEventPacket>) {
        let mut b = [0; 256];
        loop {
            let n = (self.call(OP_RECEIVE, Input::Midi as u32, &mut b).max(0) as usize).min(b.len());
            out.extend(b[..n].chunks_exact(4).map(|v| MidiEventPacket([v[0], v[1], v[2], v[3]])));
            if n < b.len() {
                break;
            }
        }
    }
    fn receive_serial(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(CALL_MAX);
        (self.call(OP_RECEIVE, Input::Serial as u32, &mut out[..n]).max(0) as usize).min(n)
    }
    /// Bus events after `seq`, oldest first.
    fn events(&mut self, seq: u32, out: &mut Vec<BusEvent>) {
        let mut b = [0; 40 * BusEvent::BYTES];
        let mut seq = seq;
        loop {
            let n = (self.call(OP_EVENTS, seq, &mut b).max(0) as usize).min(b.len());
            let (records, _) = b[..n].as_chunks::<{ BusEvent::BYTES }>();
            for event in records.iter().filter_map(BusEvent::parse) {
                seq = event.seq;
                out.push(event);
            }
            if n < b.len() {
                break;
            }
        }
    }
}
/// The front port, the timed event log and the trigger, for the app's side.
pub trait PassthroughLink: GadgetLink {
    fn front_devices(&mut self) -> Vec<FrontDeviceInfo> {
        let mut b = [0; CALL_MAX / FrontDeviceInfo::BYTES * FrontDeviceInfo::BYTES];
        let n = (self.call(OP_FRONT_LIST, 0, &mut b).max(0) as usize).min(b.len());
        let (records, _) = b[..n].as_chunks::<{ FrontDeviceInfo::BYTES }>();
        records.iter().filter_map(FrontDeviceInfo::parse).collect()
    }
    fn forward(&mut self, dev_id: u32) -> i64 {
        self.call(OP_PASSTHROUGH_ATTACH, dev_id, &mut [])
    }
    fn stop_forwarding(&mut self) -> i64 {
        self.call(OP_PASSTHROUGH_DETACH, 0, &mut [])
    }
    /// Bus events after `seq`, oldest first.
    fn timed_events(&mut self, seq: u32, out: &mut Vec<BusEventV2>) {
        let mut b = [0; CALL_MAX / BusEventV2::BYTES * BusEventV2::BYTES];
        let mut seq = seq;
        loop {
            let n = (self.call(OP_EVENTS_V2, seq, &mut b).max(0) as usize).min(b.len());
            let (records, _) = b[..n].as_chunks::<{ BusEventV2::BYTES }>();
            for event in records.iter().filter_map(BusEventV2::parse) {
                seq = event.seq;
                out.push(event);
            }
            if n < b.len() {
                break;
            }
        }
    }
    fn set_trigger(&mut self, rule: TriggerRule) -> i64 {
        self.call(OP_TRIGGER_RULE, 0, &mut rule.bytes())
    }
    fn trigger(&mut self) -> Option<TriggerStatus> {
        let mut b = [0; TriggerStatus::BYTES];
        (self.call(OP_TRIGGER_STATUS, 0, &mut b) == b.len() as i64).then(|| TriggerStatus::parse(&b))
    }
}
impl<L: GadgetLink + ?Sized> PassthroughLink for L {}
/// The audio streams of the port, for the app's side. Nothing here allocates.
pub trait AudioLink: GadgetLink {
    /// Fill `out` with the streams that run; answers how many.
    fn audio_streams(&mut self, out: &mut [StreamInfo]) -> usize {
        let mut b = [0; STREAMS * StreamInfo::BYTES];
        let n = (self.call(OP_AUDIO_STREAMS, 0, &mut b).max(0) as usize).min(b.len());
        let (records, _) = b[..n].as_chunks::<{ StreamInfo::BYTES }>();
        let mut count = 0;
        for (out, info) in out.iter_mut().zip(records.iter().filter_map(StreamInfo::parse)) {
            *out = info;
            count += 1;
        }
        count
    }
    /// Copy S32 frames of stream `id` from `cursor` on, interleaved, and move the cursor behind
    /// them. `None` once the stream is gone.
    fn read_audio(&mut self, id: u32, cursor: &mut u64, out: &mut [i32]) -> Option<ReadHeader> {
        let mut b = [0; CALL_MAX];
        let len = (ReadHeader::BYTES + out.len() * 4).min(CALL_MAX);
        let n = self.call(OP_AUDIO_READ, audio_cursor(id, *cursor), &mut b[..len]);
        let (head, body) = b[..usize::try_from(n).ok()?.min(len)].split_first_chunk()?;
        let head = ReadHeader::parse(head);
        for (out, v) in out.iter_mut().zip(body.as_chunks().0) {
            *out = i32::from_le_bytes(*v)
        }
        *cursor = head.start + u64::from(head.frames);
        Some(head)
    }
}
impl<L: GadgetLink + ?Sized> AudioLink for L {}
/// A transport brought up at the first connect and given back at a disconnect.
pub struct OnDemand<T, F> {
    open: F,
    device: Option<T>,
}
impl<T: GadgetTransport, F: FnMut() -> Result<T>> OnDemand<T, F> {
    pub fn new(open: F) -> Self {
        Self { open, device: None }
    }
    fn device(&mut self) -> Result<&mut T> {
        self.device.as_mut().ok_or(Error::Disconnected)
    }
}
impl<T: GadgetTransport, F: FnMut() -> Result<T>> GadgetTransport for OnDemand<T, F> {
    fn soft_connect(&mut self, speed: Speed) -> Result {
        if self.device.is_none() {
            self.device = Some((self.open)()?);
        }
        self.device()?.soft_connect(speed)
    }
    fn soft_disconnect(&mut self) -> Result {
        match self.device.take() {
            Some(mut device) => device.soft_disconnect(),
            None => Ok(()),
        }
    }
    fn set_address(&mut self, address: u8) -> Result {
        self.device()?.set_address(address)
    }
    fn prepare_address(&mut self, address: u8) -> Result {
        self.device()?.prepare_address(address)
    }
    fn configure_endpoints(&mut self, configuration: &[u8]) -> Result {
        self.device()?.configure_endpoints(configuration)
    }
    fn switch_endpoints(&mut self, old: &[u8], configuration: &[u8]) -> Result {
        self.device()?.switch_endpoints(old, configuration)
    }
    fn queue_ep0_in(&mut self, stage: ControlStage, data: &[u8], terminate: bool) -> Result {
        self.device()?.queue_ep0_in(stage, data, terminate)
    }
    fn queue_ep0_out(&mut self, stage: ControlStage, length: u16) -> Result {
        self.device()?.queue_ep0_out(stage, length)
    }
    fn stall_ep0(&mut self) -> Result {
        self.device()?.stall_ep0()
    }
    fn halt_endpoint(&mut self, address: u8, halt: bool) -> Result {
        self.device()?.halt_endpoint(address, halt)
    }
    fn queue_in(&mut self, address: u8, data: &[u8]) -> Result {
        self.device()?.queue_in(address, data)
    }
    fn arm_out(&mut self, address: u8, length: u16) -> Result {
        self.device()?.arm_out(address, length)
    }
    fn iso_out(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<IsoPacket>> {
        self.device()?.iso_out(address, buf)
    }
    fn iso_in(&mut self, address: u8, data: &[u8]) -> Result<bool> {
        self.device()?.iso_in(address, data)
    }
    fn iso_underruns(&mut self, address: u8) -> u32 {
        self.device.as_mut().map_or(0, |device| device.iso_underruns(address))
    }
    fn poll(&mut self) -> Result<Option<Event>> {
        self.device.as_mut().map_or(Ok(None), GadgetTransport::poll)
    }
}
