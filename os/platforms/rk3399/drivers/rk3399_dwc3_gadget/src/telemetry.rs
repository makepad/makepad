//! A bounded record of bus activity. Entries keep raw bytes and a code; text is
//! made only for a reader, so the same record crosses the kernel boundary.
use crate::{audio_tap::AudioTaps, usb2::*};
use alloc::{collections::VecDeque, format, string::{String, ToString}, sync::Arc};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    Setup = 0,
    In = 1,
    Out = 2,
    Bus = 3,
}
impl Direction {
    fn from_wire(b: u8) -> Option<Self> {
        [Self::Setup, Self::In, Self::Out, Self::Bus].get(usize::from(b)).copied()
    }
}
/// What an entry is. The numbers cross the kernel boundary: append only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Note {
    Data = 0,
    Setup = 1,
    ControlData = 2,
    /// A zero-length packet: a status stage or the end of a transfer.
    Zero = 3,
    Keyboard = 4,
    Mouse = 5,
    Midi = 6,
    Serial = 7,
    Gamepad = 8,
    Media = 9,
    Attached = 10,
    Detached = 11,
    Reset = 12,
    HighSpeed = 13,
    FullSpeed = 14,
    Unplugged = 15,
    Suspend = 16,
    Resume = 17,
    Stall = 18,
    Superseded = 19,
    /// Input dropped because the host or the app was not reading.
    Overflow = 20,
    HardwareError = 21,
    MemoryError = 22,
    TimeoutError = 23,
    ProtocolError = 24,
    /// The forwarded device left the front port.
    FrontUnplugged = 25,
}
impl Note {
    const ALL: [Self; 26] = [
        Self::Data, Self::Setup, Self::ControlData, Self::Zero, Self::Keyboard, Self::Mouse, Self::Midi,
        Self::Serial, Self::Gamepad, Self::Media, Self::Attached, Self::Detached, Self::Reset,
        Self::HighSpeed, Self::FullSpeed, Self::Unplugged, Self::Suspend, Self::Resume, Self::Stall,
        Self::Superseded, Self::Overflow, Self::HardwareError, Self::MemoryError, Self::TimeoutError,
        Self::ProtocolError, Self::FrontUnplugged,
    ];
    fn from_wire(b: u8) -> Option<Self> {
        Self::ALL.get(usize::from(b)).copied()
    }
    pub fn error(self) -> bool {
        matches!(
            self,
            Self::Stall | Self::Overflow | Self::HardwareError | Self::MemoryError | Self::TimeoutError | Self::ProtocolError
        )
    }
    pub fn text(self) -> &'static str {
        match self {
            Self::Data => "Data",
            Self::Setup => "SETUP",
            Self::ControlData => "Control data",
            Self::Zero => "Zero length",
            Self::Keyboard => "Keyboard",
            Self::Mouse => "Pointer",
            Self::Midi => "MIDI",
            Self::Serial => "Serial",
            Self::Gamepad => "Gamepad",
            Self::Media => "Media",
            Self::Attached => "Connected, waiting for a host",
            Self::Detached => "Disconnected",
            Self::Reset => "RESET",
            Self::HighSpeed => "High speed, 480 Mbit/s",
            Self::FullSpeed => "Full speed, 12 Mbit/s",
            Self::Unplugged => "Cable unplugged",
            Self::Suspend => "SUSPEND",
            Self::Resume => "RESUME",
            Self::Stall => "STALL",
            Self::Superseded => "New SETUP ended the transfer",
            Self::Overflow => "Overflow, input dropped",
            Self::HardwareError => "Controller error",
            Self::MemoryError => "Out of memory",
            Self::TimeoutError => "Controller timed out",
            Self::ProtocolError => "Protocol error",
            Self::FrontUnplugged => "Front device unplugged",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BusEvent {
    pub seq: u32,
    pub ms: u32,
    pub dir: Direction,
    pub ep: u8,
    pub note: Note,
    pub payload: [u8; 32],
    pub len: u8,
    pub wire_len: u32,
}
impl BusEvent {
    pub const BYTES: usize = 48;
    pub fn preview(&self) -> &[u8] {
        &self.payload[..usize::from(self.len).min(32)]
    }
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..4].copy_from_slice(&self.seq.to_le_bytes());
        b[4..8].copy_from_slice(&self.ms.to_le_bytes());
        b[8..12].copy_from_slice(&self.wire_len.to_le_bytes());
        b[12..16].copy_from_slice(&[self.dir as u8, self.ep, self.note as u8, self.len]);
        b[16..].copy_from_slice(&self.payload);
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let word = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let mut payload = [0; 32];
        payload.copy_from_slice(&b[16..]);
        Some(Self {
            seq: word(0),
            ms: word(4),
            wire_len: word(8),
            dir: Direction::from_wire(b[12])?,
            ep: b[13],
            note: Note::from_wire(b[14])?,
            len: b[15].min(32),
            payload,
        })
    }
    /// The event column: `SETUP`, `EP81 IN 8B`, `EP03 OUT 4B` or `BUS`.
    pub fn title(&self) -> String {
        match self.dir {
            Direction::Setup => "SETUP".to_string(),
            Direction::In => format!("EP{:02X} IN {}B", self.ep | 0x80, self.wire_len),
            Direction::Out => format!("EP{:02X} OUT {}B", self.ep, self.wire_len),
            Direction::Bus => "BUS".to_string(),
        }
    }
    pub fn describe(&self) -> String {
        match (self.note, self.preview()) {
            (Note::Setup, &[a, b, c, d, e, f, g, h]) => {
                describe_setup(SetupPacket::from_u64(u64::from_le_bytes([a, b, c, d, e, f, g, h])))
            }
            (Note::Midi, bytes) if bytes.len() >= 4 => {
                describe_midi(MidiEventPacket([bytes[0], bytes[1], bytes[2], bytes[3]]))
            }
            (note, _) => note.text().to_string(),
        }
    }
}
/// The packet crossed the port on behalf of a device on the front port.
pub const FLAG_PASSTHROUGH: u16 = 1;
/// The packet matched the trigger rule.
pub const FLAG_TRIGGER_MATCH: u16 = 1 << 1;
/// The entry is a STALL, answered to the host on `ep`.
pub const FLAG_STALLED: u16 = 1 << 2;
/// Made by the driver, not seen as a packet on the wire.
pub const FLAG_SYNTHETIC: u16 = 1 << 3;

/// A [`BusEvent`] with the clock the analog captures share, and room for a whole SETUP,
/// HID report or full-speed packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BusEventV2 {
    pub seq: u32,
    /// `monotonic_ns` when the packet completed.
    pub t_ns: u64,
    pub wire_len: u32,
    pub dir: Direction,
    pub ep: u8,
    pub note: Note,
    /// `FLAG_*` bits.
    pub flags: u16,
    pub len: u8,
    /// The first version's coarse time.
    pub ms: u32,
    pub payload: [u8; 64],
}
impl BusEventV2 {
    pub const BYTES: usize = 96;
    pub fn preview(&self) -> &[u8] {
        &self.payload[..usize::from(self.len).min(64)]
    }
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..4].copy_from_slice(&self.seq.to_le_bytes());
        b[4..8].copy_from_slice(&self.wire_len.to_le_bytes());
        b[8..16].copy_from_slice(&self.t_ns.to_le_bytes());
        b[16..20].copy_from_slice(&[self.dir as u8, self.ep, self.note as u8, self.len]);
        b[20..22].copy_from_slice(&self.flags.to_le_bytes());
        b[24..28].copy_from_slice(&self.ms.to_le_bytes());
        b[32..].copy_from_slice(&self.payload);
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let word = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let mut payload = [0; 64];
        payload.copy_from_slice(&b[32..]);
        Some(Self {
            seq: word(0),
            wire_len: word(4),
            t_ns: u64::from(word(8)) | u64::from(word(12)) << 32,
            dir: Direction::from_wire(b[16])?,
            ep: b[17],
            note: Note::from_wire(b[18])?,
            len: b[19].min(64),
            flags: u16::from_le_bytes([b[20], b[21]]),
            ms: word(24),
            payload,
        })
    }
    /// The same entry as the first version of the port shows it; also its `title` and text.
    pub fn v1(&self) -> BusEvent {
        let mut payload = [0; 32];
        payload.copy_from_slice(&self.payload[..32]);
        BusEvent {
            seq: self.seq,
            ms: self.ms,
            dir: self.dir,
            ep: self.ep,
            note: self.note,
            payload,
            len: self.len.min(32),
            wire_len: self.wire_len,
        }
    }
}

/// Which packets pulse the analog trigger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TriggerRule {
    pub enabled: bool,
    /// Bit `Direction as u8` takes that direction. A STALL has none and is always taken.
    pub dir_mask: u8,
    /// The endpoint address with its direction bit, 0 for the control pipe or [`Self::ANY_EP`].
    pub ep_filter: u8,
    pub only_stall: bool,
    /// How many of `match_bytes` to compare, up to 8. 0 compares none.
    pub match_len: u8,
    pub match_offset: u16,
    pub match_bytes: [u8; 8],
    pub match_mask: [u8; 8],
}
impl TriggerRule {
    pub const BYTES: usize = 24;
    pub const ANY_EP: u8 = 0xff;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..5].copy_from_slice(&[
            u8::from(self.enabled), self.dir_mask, self.ep_filter, u8::from(self.only_stall), self.match_len,
        ]);
        b[6..8].copy_from_slice(&self.match_offset.to_le_bytes());
        b[8..16].copy_from_slice(&self.match_bytes);
        b[16..].copy_from_slice(&self.match_mask);
        b
    }
    /// `None` for a rule that compares more bytes than it carries.
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let mut rule = Self {
            enabled: b[0] != 0,
            dir_mask: b[1],
            ep_filter: b[2],
            only_stall: b[3] != 0,
            match_len: b[4],
            match_offset: u16::from_le_bytes([b[6], b[7]]),
            ..Default::default()
        };
        rule.match_bytes.copy_from_slice(&b[8..16]);
        rule.match_mask.copy_from_slice(&b[16..]);
        (rule.match_len <= 8).then_some(rule)
    }
    /// `data` is the whole packet, not its preview.
    pub fn matches(&self, dir: Direction, ep: u8, stalled: bool, data: &[u8]) -> bool {
        if !self.enabled
            || (self.only_stall && !stalled)
            || (!stalled && self.dir_mask & 1 << dir as u8 == 0)
            || (self.ep_filter != Self::ANY_EP && self.ep_filter != ep)
        {
            return false;
        }
        let (at, n) = (usize::from(self.match_offset), usize::from(self.match_len));
        n == 0 || data.get(at..at + n).is_some_and(|part| {
            part.iter().zip(&self.match_bytes).zip(&self.match_mask).all(|((&v, &want), &mask)| v & mask == want & mask)
        })
    }
}

/// The last trigger match, written by the driver's thread and read without its lock.
#[derive(Default)]
pub struct TriggerCell {
    /// Odd while a match is being written.
    guard: AtomicU32,
    seq: AtomicU64,
    ns: AtomicU64,
    /// Endpoint of the match, and whether a rule is enabled in bit 8.
    state: AtomicU32,
}
impl TriggerCell {
    const ARMED: u32 = 1 << 8;
    pub(crate) fn arm(&self, armed: bool) {
        if armed {
            self.state.fetch_or(Self::ARMED, Ordering::Release);
        } else {
            self.state.fetch_and(!Self::ARMED, Ordering::Release);
        }
    }
    pub(crate) fn fire(&self, ep: u8, ns: u64) {
        self.guard.fetch_add(1, Ordering::AcqRel);
        self.ns.store(ns, Ordering::Release);
        self.state.fetch_and(!0xff, Ordering::Release);
        self.state.fetch_or(ep.into(), Ordering::Release);
        self.seq.fetch_add(1, Ordering::Release);
        self.guard.fetch_add(1, Ordering::Release);
    }
    pub fn status(&self) -> TriggerStatus {
        loop {
            let before = self.guard.load(Ordering::Acquire);
            let seq = self.seq.load(Ordering::Acquire);
            let ns = self.ns.load(Ordering::Acquire);
            let state = self.state.load(Ordering::Acquire);
            if before & 1 == 0 && self.guard.load(Ordering::Acquire) == before {
                return TriggerStatus { seq, ns, armed: state & Self::ARMED != 0, ep: state as u8 };
            }
            core::hint::spin_loop();
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TriggerStatus {
    /// Matches so far.
    pub seq: u64,
    /// `t_ns` of the last matching packet.
    pub ns: u64,
    pub armed: bool,
    pub ep: u8,
}
impl TriggerStatus {
    pub const BYTES: usize = 24;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..8].copy_from_slice(&self.seq.to_le_bytes());
        b[8..16].copy_from_slice(&self.ns.to_le_bytes());
        b[16] = u8::from(self.armed);
        b[20] = self.ep;
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Self {
        let long = |at: usize| (0..8).fold(0, |v, i| v | u64::from(b[at + i]) << (8 * i));
        Self { seq: long(0), ns: long(8), armed: b[16] != 0, ep: b[20] }
    }
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub tx_packets: u32,
    pub rx_packets: u32,
    pub setup_count: u32,
}
pub struct BusTelemetryRing {
    events: VecDeque<BusEventV2>,
    pub counters: Counters,
    /// Stamped on each entry; the owner advances it.
    pub now_ms: u32,
    /// The clock of `t_ns`. Without one it follows `now_ms`.
    pub clock: Option<fn() -> u64>,
    pub rule: TriggerRule,
    pub trigger: Arc<TriggerCell>,
    /// Called after each match, for whoever waits for one.
    pub on_match: Option<fn()>,
    /// `FLAG_PASSTHROUGH` while a front device is forwarded.
    pub mode: u16,
    /// The PCM of the audio streams, whole: an entry keeps only the start of a packet.
    pub taps: AudioTaps,
    seq: u32,
}
impl Default for BusTelemetryRing {
    fn default() -> Self {
        Self {
            events: VecDeque::with_capacity(Self::CAPACITY),
            counters: Counters::default(),
            now_ms: 0,
            clock: None,
            rule: TriggerRule::default(),
            trigger: Default::default(),
            on_match: None,
            mode: 0,
            taps: Default::default(),
            seq: 0,
        }
    }
}
impl BusTelemetryRing {
    pub const CAPACITY: usize = 2048;
    pub fn events(&self) -> impl DoubleEndedIterator<Item = BusEvent> + '_ {
        self.events.iter().map(BusEventV2::v1)
    }
    pub fn sequence(&self) -> u32 {
        self.seq
    }
    /// Entries recorded after `seq`, oldest first. A reader that fell behind the
    /// ring sees a gap in the sequence numbers.
    pub fn since(&self, seq: u32) -> impl Iterator<Item = &BusEventV2> {
        let fresh = (self.seq.wrapping_sub(seq) as usize).min(self.events.len());
        self.events.range(self.events.len() - fresh..)
    }
    pub fn clear(&mut self) {
        self.events.clear();
    }
    /// Keep a copy of an entry another ring recorded.
    pub fn mirror(&mut self, event: BusEventV2) {
        if self.events.len() == Self::CAPACITY {
            self.events.pop_front();
        }
        self.seq = event.seq;
        self.events.push_back(event);
    }
    /// The packets of one control stage; none is a zero-length one.
    pub fn control(&mut self, dir: Direction, data: &[u8]) {
        if data.is_empty() {
            self.record(dir, 0, Note::Zero, &[])
        } else {
            for packet in data.chunks(64) {
                self.record(dir, 0, Note::ControlData, packet)
            }
        }
    }
    pub fn now_ns(&self) -> u64 {
        self.clock.map_or_else(|| u64::from(self.now_ms) * 1_000_000, |now| now())
    }
    /// An isochronous packet: thousands a second would push everything else out of the ring, so
    /// only one that matches the trigger rule becomes an entry.
    pub fn stream(&mut self, dir: Direction, ep: u8, data: &[u8]) {
        if self.rule.matches(dir, ep, false, data) {
            self.record(dir, ep, Note::Data, data)
        } else {
            self.count(dir, data)
        }
    }
    fn count(&mut self, dir: Direction, data: &[u8]) {
        match dir {
            Direction::In => {
                self.counters.tx_bytes += data.len() as u64;
                self.counters.tx_packets = self.counters.tx_packets.wrapping_add(1)
            }
            Direction::Out | Direction::Setup => {
                self.counters.rx_bytes += data.len() as u64;
                self.counters.rx_packets = self.counters.rx_packets.wrapping_add(1);
                if dir == Direction::Setup {
                    self.counters.setup_count = self.counters.setup_count.wrapping_add(1)
                }
            }
            Direction::Bus => {}
        }
    }
    pub fn record(&mut self, dir: Direction, ep: u8, note: Note, data: &[u8]) {
        let t_ns = self.now_ns();
        self.count(dir, data);
        let stalled = note == Note::Stall;
        let mut flags = self.mode;
        if stalled {
            flags |= FLAG_STALLED
        } else if dir == Direction::Bus {
            flags |= FLAG_SYNTHETIC
        }
        if self.rule.matches(dir, ep, stalled, data) {
            flags |= FLAG_TRIGGER_MATCH;
            self.trigger.fire(ep, t_ns);
            if let Some(wake) = self.on_match {
                wake()
            }
        }
        let mut payload = [0; 64];
        let n = data.len().min(payload.len());
        payload[..n].copy_from_slice(&data[..n]);
        self.mirror(BusEventV2 {
            seq: self.seq.wrapping_add(1),
            t_ns,
            wire_len: data.len() as u32,
            dir,
            ep,
            note,
            flags,
            len: n as u8,
            ms: self.now_ms,
            payload,
        });
    }
}
pub fn describe_midi(p: MidiEventPacket) -> String {
    let [cin, status, a, b] = p.0;
    let channel = (status & 15) + 1;
    match cin & 15 {
        8 => format!("Note off {} ch{channel}", note_name(a)),
        9 if b == 0 => format!("Note off {} ch{channel}", note_name(a)),
        9 => format!("Note on {} v{b} ch{channel}", note_name(a)),
        11 => format!("CC {a} = {b} ch{channel}"),
        12 => format!("Program {} ch{channel}", u16::from(a) + 1),
        14 => format!("Pitch bend {:+} ch{channel}", (i32::from(b) << 7 | i32::from(a)) - 8192),
        _ => "MIDI event".to_string(),
    }
}
/// Middle C, note 60, is C4.
pub fn note_name(note: u8) -> String {
    const NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    format!("{}{}", NAMES[usize::from(note % 12)], i32::from(note / 12) - 1)
}
pub fn describe_setup(s: SetupPacket) -> String {
    let (value, index) = (s.value, s.index);
    match (s.request_type, s.request) {
        (0x80 | 0x81, GET_DESCRIPTOR) => {
            let n = value & 255;
            match value >> 8 {
                1 => "GET_DESCRIPTOR(Device)".to_string(),
                2 => "GET_DESCRIPTOR(Config)".to_string(),
                3 => format!("GET_DESCRIPTOR(String {n})"),
                6 => "GET_DESCRIPTOR(Qualifier)".to_string(),
                7 => "GET_DESCRIPTOR(Other speed)".to_string(),
                0x21 => format!("GET_DESCRIPTOR(HID, if{index})"),
                0x22 => format!("GET_DESCRIPTOR(Report, if{index})"),
                kind => format!("GET_DESCRIPTOR(0x{kind:02X})"),
            }
        }
        (0x80, GET_STATUS) => "GET_STATUS(Device)".to_string(),
        (0x81, GET_STATUS) => format!("GET_STATUS(if{index})"),
        (0x82, GET_STATUS) => format!("GET_STATUS(EP{index:02X})"),
        (0x80, GET_CONFIGURATION) => "GET_CONFIGURATION".to_string(),
        (0x81, GET_INTERFACE) => format!("GET_INTERFACE(if{index})"),
        (0, SET_ADDRESS) => format!("SET_ADDRESS({value})"),
        (0, SET_CONFIGURATION) => format!("SET_CONFIGURATION({value})"),
        (1, SET_INTERFACE) => format!("SET_INTERFACE(if{index}, {value})"),
        (0..=2, SET_FEATURE) => format!("SET_FEATURE({value}, {index:02X})"),
        (0..=2, CLEAR_FEATURE) => format!("CLEAR_FEATURE({value}, {index:02X})"),
        (0xa1, GET_REPORT) => format!("GET_REPORT(if{index})"),
        (0xa1, GET_IDLE) => format!("GET_IDLE(if{index})"),
        (0xa1, GET_PROTOCOL) => format!("GET_PROTOCOL(if{index})"),
        (0xa1, GET_LINE_CODING) => "GET_LINE_CODING".to_string(),
        (0x21, SET_REPORT) => format!("SET_REPORT(if{index})"),
        (0x21, SET_IDLE) => format!("SET_IDLE({} ms)", (value >> 8) * 4),
        (0x21, SET_PROTOCOL) => format!("SET_PROTOCOL({})", if value == 0 { "Boot" } else { "Report" }),
        (0x21, SET_LINE_CODING) => "SET_LINE_CODING".to_string(),
        (0x21, SET_CONTROL_LINE_STATE) => {
            format!("SET_CONTROL_LINE_STATE(DTR {} RTS {})", value & 1, value >> 1 & 1)
        }
        (0x21, SEND_BREAK) => format!("SEND_BREAK({value} ms)"),
        (kind, request) => format!("Request {kind:02X}:{request:02X}"),
    }
}
