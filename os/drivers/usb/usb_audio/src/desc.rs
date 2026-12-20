//! USB Audio Class topology and stream formats, UAC 1.0 (`bInterfaceProtocol 0x00`) and
//! UAC 2.0 (`0x20`, grouped by an Interface Association Descriptor).
//!
//! The parser takes the first AudioControl interface of a configuration and the AudioStreaming
//! interfaces that belong to it (UAC1: the header's `baInterfaceNr` list; UAC2: the IAD's
//! interface range), and keeps:
//! - the AudioControl entities: Input and Output Terminals, Selector and Feature Units, and the
//!   UAC2 Clock Sources and Clock Selectors;
//! - every alternate setting `> 0` of every streaming interface that carries Type I PCM, with its
//!   isochronous data endpoint and, when present, its explicit feedback endpoint (UAC1:
//!   `bSynchAddress` of the 9-byte data endpoint; UAC2: an isochronous IN endpoint whose usage
//!   type is feedback).
//!
//! Every length, count and index a device names is checked against the bytes that came with it
//! and against the `MAX_*` bounds below before it is used: a hostile descriptor makes a smaller
//! topology or a `DescError`, never a panic or an unbounded allocation.
//!
//! Cost: one pass over the configuration descriptor, `O(len)`; at most `MAX_ENTITIES` entities and
//! `MAX_STREAM_ALTS` alternate settings are allocated.

use alloc::vec::Vec;
use makepad_os_core::usb::{
    parse_iad, parse_ss_ep_companion, EndpointDesc, SsEpCompanionDesc, AUDIO_PROTO_UAC1, AUDIO_PROTO_UAC2, AUDIO_SUBCLASS_CONTROL,
    AUDIO_SUBCLASS_STREAMING, CLASS_AUDIO, DESC_CONFIG, DESC_CS_ENDPOINT, DESC_CS_INTERFACE, DESC_ENDPOINT, DESC_IAD, DESC_INTERFACE,
    DESC_SS_EP_COMPANION,
};

/// AudioControl entities kept per function (terminals, units, clocks).
pub const MAX_ENTITIES: usize = 32;
/// Streaming alternate settings kept per function.
pub const MAX_STREAM_ALTS: usize = 32;
/// Discrete UAC1 sample rates kept per alternate setting.
pub const MAX_DISCRETE_RATES: usize = 16;
/// Input pins kept per Selector Unit or Clock Selector.
pub const MAX_SELECTOR_PINS: usize = 8;
/// Logical channels a stream or Feature Unit may have (the masks are `u32`, bit 0 = master).
pub const MAX_CHANNELS: u8 = 31;

// AudioControl class-specific interface descriptor subtypes.
pub const AC_HEADER: u8 = 0x01;
pub const AC_INPUT_TERMINAL: u8 = 0x02;
pub const AC_OUTPUT_TERMINAL: u8 = 0x03;
pub const AC_SELECTOR_UNIT: u8 = 0x05;
pub const AC_FEATURE_UNIT: u8 = 0x06;
pub const AC_CLOCK_SOURCE: u8 = 0x0A;
pub const AC_CLOCK_SELECTOR: u8 = 0x0B;
// AudioStreaming class-specific interface descriptor subtypes.
pub const AS_GENERAL: u8 = 0x01;
pub const AS_FORMAT_TYPE: u8 = 0x02;
pub const FORMAT_TYPE_I: u8 = 0x01;
/// `wTerminalType` of the USB side of a stream.
pub const TERMINAL_USB_STREAMING: u16 = 0x0101;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UacVersion {
    Uac1,
    Uac2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescError {
    /// No AudioControl interface (`01:01`) in the configuration.
    NoAudioControl,
    /// The AudioControl interface speaks a protocol other than UAC1 or UAC2 (e.g. UAC3 `0x30`).
    UnsupportedProtocol(u8),
    /// No streaming alternate setting with Type I PCM and an isochronous data endpoint.
    NoStreams,
}

/// A Feature Unit's host-programmable controls. Bit 0 of a mask is the master channel, bit `n`
/// logical channel `n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeatureUnit {
    pub id: u8,
    pub source_id: u8,
    /// Logical channels described (not counting the master channel).
    pub channels: u8,
    pub mute_mask: u32,
    pub volume_mask: u32,
}

impl FeatureUnit {
    pub const fn has_mute(&self, ch: u8) -> bool {
        ch < 32 && self.mute_mask & (1 << ch) != 0
    }

    pub const fn has_volume(&self, ch: u8) -> bool {
        ch < 32 && self.volume_mask & (1 << ch) != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pins {
    pub count: u8,
    pub ids: [u8; MAX_SELECTOR_PINS],
}

impl Pins {
    pub fn as_slice(&self) -> &[u8] {
        &self.ids[..usize::from(self.count).min(MAX_SELECTOR_PINS)]
    }

    fn parse(d: &[u8], count_at: usize) -> Self {
        let mut p = Pins { count: 0, ids: [0; MAX_SELECTOR_PINS] };
        let n = usize::from(byte(d, count_at));
        for i in 0..n.min(MAX_SELECTOR_PINS) {
            match d.get(count_at + 1 + i) {
                Some(&id) => {
                    p.ids[i] = id;
                    p.count += 1;
                }
                None => break,
            }
        }
        p
    }
}

/// One AudioControl entity. `clock_id` is 0 on UAC1, which has no clock entities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entity {
    InputTerminal { id: u8, terminal_type: u16, channels: u8, clock_id: u8 },
    OutputTerminal { id: u8, terminal_type: u16, source_id: u8, clock_id: u8 },
    Selector { id: u8, sources: Pins },
    Feature(FeatureUnit),
    ClockSource { id: u8, attributes: u8, controls: u8 },
    ClockSelector { id: u8, sources: Pins, controls: u8 },
}

impl Entity {
    pub const fn id(&self) -> u8 {
        match self {
            Entity::InputTerminal { id, .. } | Entity::OutputTerminal { id, .. } | Entity::Selector { id, .. } => *id,
            Entity::Feature(f) => f.id,
            Entity::ClockSource { id, .. } | Entity::ClockSelector { id, .. } => *id,
        }
    }
}

/// Sample rates one alternate setting supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateSet {
    /// UAC1 `bSamFreqType = n`: a list of rates.
    Discrete { count: u8, rates: [u32; MAX_DISCRETE_RATES] },
    /// UAC1 `bSamFreqType = 0`: any rate in `min..=max`.
    Continuous { min: u32, max: u32 },
    /// UAC2: the rate is a property of the clock domain (`RANGE` request on the Clock Source).
    Clock,
}

impl RateSet {
    pub fn supports(&self, hz: u32) -> bool {
        match self {
            RateSet::Discrete { count, rates } => rates[..usize::from(*count).min(MAX_DISCRETE_RATES)].contains(&hz),
            RateSet::Continuous { min, max } => (*min..=*max).contains(&hz),
            RateSet::Clock => true,
        }
    }
}

/// One AudioStreaming alternate setting carrying Type I PCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamAlt {
    pub interface: u8,
    pub alt: u8,
    /// The terminal at the USB side of this stream (`bTerminalLink`).
    pub terminal_link: u8,
    pub channels: u8,
    /// Bytes per sample in the packet: 2, 3 or 4.
    pub subslot_bytes: u8,
    /// Significant bits per sample (`<= subslot_bytes * 8`).
    pub bit_resolution: u8,
    pub rates: RateSet,
    /// UAC1: the data endpoint takes `SET_CUR(SAMPLING_FREQ)` (class endpoint `bmAttributes` bit 0).
    pub freq_control: bool,
    pub data_ep: EndpointDesc,
    pub data_ss: Option<SsEpCompanionDesc>,
    pub feedback_ep: Option<EndpointDesc>,
    pub feedback_ss: Option<SsEpCompanionDesc>,
}

impl StreamAlt {
    /// Isoch OUT data: host to device.
    pub const fn is_playback(&self) -> bool {
        self.data_ep.is_out()
    }

    /// Bytes of one frame (one sample of every channel).
    pub const fn frame_bytes(&self) -> u32 {
        self.channels as u32 * self.subslot_bytes as u32
    }

    /// Bytes the data endpoint may move per service interval (Max ESIT Payload).
    pub fn max_esit(&self) -> u32 {
        esit_bytes(&self.data_ep, self.data_ss)
    }
}

/// Max ESIT payload of an isochronous endpoint: the SuperSpeed companion's `wBytesPerInterval`
/// (or `max_packet * (burst + 1) * (mult + 1)` when it is 0), else `max_packet * (1 + additional)`.
pub fn esit_bytes(ep: &EndpointDesc, ss: Option<SsEpCompanionDesc>) -> u32 {
    let mp = u32::from(ep.max_packet_size());
    match ss {
        Some(c) if c.bytes_per_interval != 0 => u32::from(c.bytes_per_interval),
        Some(c) => mp * (u32::from(c.max_burst) + 1) * (u32::from(c.attributes & 3) + 1),
        None => mp * (1 + u32::from(ep.hs_additional_tx())),
    }
}

/// One audio function: its AudioControl interface, entities and streaming alternate settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFunction {
    pub version: UacVersion,
    pub ac_interface: u8,
    /// `bcdADC` of the AudioControl header (0x0100 or 0x0200).
    pub adc_bcd: u16,
    pub entities: Vec<Entity>,
    pub alts: Vec<StreamAlt>,
}

impl AudioFunction {
    pub fn entity(&self, id: u8) -> Option<&Entity> {
        if id == 0 {
            return None;
        }
        self.entities.iter().find(|e| e.id() == id)
    }

    /// The clock entity (UAC2) of the terminal a stream links to.
    pub fn clock_of(&self, alt: &StreamAlt) -> Option<u8> {
        match self.entity(alt.terminal_link)? {
            Entity::InputTerminal { clock_id, .. } | Entity::OutputTerminal { clock_id, .. } if *clock_id != 0 => Some(*clock_id),
            _ => None,
        }
    }

    /// Follows Clock Selectors (pin 1, up to 4 deep) to the Clock Source that is rate-queried
    /// and set. Returns `(source_id, selector_id)`; a clock id naming another kind of clock
    /// entity (a multiplier) is returned as its own source.
    pub fn resolve_clock(&self, clock_id: u8) -> (u8, Option<u8>) {
        let mut id = clock_id;
        let mut first_selector = None;
        for _ in 0..4 {
            match self.entity(id) {
                Some(Entity::ClockSelector { sources, .. }) => {
                    first_selector.get_or_insert(id);
                    match sources.as_slice().first() {
                        Some(&next) => id = next,
                        None => break,
                    }
                }
                _ => break,
            }
        }
        (id, first_selector)
    }

    /// The Feature Unit on the path of a stream: for playback the first one downstream of the
    /// USB streaming Input Terminal, for capture the first one upstream of the USB streaming
    /// Output Terminal. The walk is bounded to 8 hops, so a cyclic topology ends.
    pub fn feature_unit_for(&self, alt: &StreamAlt) -> Option<FeatureUnit> {
        let mut id = alt.terminal_link;
        for _ in 0..8 {
            if alt.is_playback() {
                let next = self.entities.iter().find(|e| match e {
                    Entity::Feature(f) => f.source_id == id,
                    Entity::Selector { sources, .. } => sources.as_slice().contains(&id),
                    _ => false,
                })?;
                if let Entity::Feature(f) = next {
                    return Some(*f);
                }
                id = next.id();
            } else {
                id = match self.entity(id)? {
                    Entity::OutputTerminal { source_id, .. } => *source_id,
                    Entity::Feature(f) => return Some(*f),
                    Entity::Selector { sources, .. } => *sources.as_slice().first()?,
                    _ => return None,
                };
            }
        }
        None
    }
}

pub(crate) fn byte(d: &[u8], at: usize) -> u8 {
    d.get(at).copied().unwrap_or(0)
}

pub(crate) fn le16(d: &[u8], at: usize) -> u16 {
    u16::from(byte(d, at)) | u16::from(byte(d, at + 1)) << 8
}

pub(crate) fn le24(d: &[u8], at: usize) -> u32 {
    u32::from(le16(d, at)) | u32::from(byte(d, at + 2)) << 16
}

pub(crate) fn le32(d: &[u8], at: usize) -> u32 {
    u32::from(le16(d, at)) | u32::from(le16(d, at + 2)) << 16
}

/// Calls `f` with every descriptor of a configuration, bounded by `wTotalLength` and the bytes
/// present; the walk ends at the first descriptor shorter than 2 bytes or running past the end.
pub(crate) fn for_each_desc<'a>(cfg: &'a [u8], mut f: impl FnMut(&'a [u8])) {
    if cfg.len() < 9 || byte(cfg, 1) != DESC_CONFIG {
        return;
    }
    let end = usize::from(le16(cfg, 2)).min(cfg.len());
    let mut at = 0usize;
    while at + 2 <= end {
        let len = usize::from(byte(cfg, at));
        if len < 2 || at + len > end {
            return;
        }
        if let Some(d) = cfg.get(at..at + len) {
            f(d);
        }
        at += len;
    }
}

fn endpoint(d: &[u8]) -> EndpointDesc {
    EndpointDesc { address: byte(d, 2), attributes: byte(d, 3), max_packet: le16(d, 4), interval: byte(d, 6) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    None,
    Control,
    Stream,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastEp {
    None,
    Data,
    Feedback,
}

/// An alternate setting being collected.
#[derive(Clone, Copy)]
struct Building {
    interface: u8,
    alt: u8,
    pcm: bool,
    terminal_link: u8,
    general_channels: u8,
    format: Option<(u8, u8, u8)>,
    rates: RateSet,
    freq_control: bool,
    sync_address: u8,
    data_ep: Option<EndpointDesc>,
    data_ss: Option<SsEpCompanionDesc>,
    feedback_ep: Option<EndpointDesc>,
    feedback_ss: Option<SsEpCompanionDesc>,
    last: LastEp,
}

impl Building {
    fn new(interface: u8, alt: u8, version: UacVersion) -> Self {
        Building {
            interface,
            alt,
            pcm: false,
            terminal_link: 0,
            general_channels: 0,
            format: None,
            rates: if version == UacVersion::Uac2 { RateSet::Clock } else { RateSet::Discrete { count: 0, rates: [0; MAX_DISCRETE_RATES] } },
            freq_control: false,
            sync_address: 0,
            data_ep: None,
            data_ss: None,
            feedback_ep: None,
            feedback_ss: None,
            last: LastEp::None,
        }
    }

    fn finish(self) -> Option<StreamAlt> {
        let (channels, subslot_bytes, bit_resolution) = self.format?;
        let data_ep = self.data_ep?;
        let empty_rates = matches!(self.rates, RateSet::Discrete { count: 0, .. });
        if !self.pcm || empty_rates || !(2..=4).contains(&subslot_bytes) || bit_resolution < 8 || bit_resolution > subslot_bytes * 8 {
            return None;
        }
        if channels == 0 || channels > MAX_CHANNELS || data_ep.max_packet_size() == 0 {
            return None;
        }
        Some(StreamAlt {
            interface: self.interface,
            alt: self.alt,
            terminal_link: self.terminal_link,
            channels,
            subslot_bytes,
            bit_resolution,
            rates: self.rates,
            freq_control: self.freq_control,
            data_ep,
            data_ss: self.data_ss,
            feedback_ep: self.feedback_ep,
            feedback_ss: self.feedback_ss,
        })
    }
}

struct Parser {
    version: UacVersion,
    ac_interface: Option<u8>,
    ac_done: bool,
    adc_bcd: u16,
    /// Interfaces of the function: bit `n` for interface `n` (UAC1 header list, UAC2 IAD).
    members: [u64; 4],
    pending_iad: Option<(u8, u8)>,
    role: Role,
    entities: Vec<Entity>,
    alts: Vec<StreamAlt>,
    cur: Option<Building>,
}

impl Parser {
    fn add_member(&mut self, iface: u8) {
        self.members[usize::from(iface >> 6)] |= 1 << (iface & 63);
    }

    /// A streaming interface belongs to the function when the header or IAD lists it, or when
    /// neither named any interface (a UAC2 function without an IAD).
    fn is_member(&self, iface: u8) -> bool {
        self.members == [0; 4] || self.members[usize::from(iface >> 6)] & (1 << (iface & 63)) != 0
    }

    fn flush(&mut self) {
        if let Some(b) = self.cur.take() {
            if let Some(a) = b.finish() {
                if self.alts.len() < MAX_STREAM_ALTS {
                    self.alts.push(a);
                }
            }
        }
    }

    fn interface(&mut self, d: &[u8]) -> Result<(), DescError> {
        self.flush();
        self.role = Role::None;
        if d.len() < 9 {
            return Ok(());
        }
        let (number, alt, class, subclass, protocol) = (byte(d, 2), byte(d, 3), byte(d, 5), byte(d, 6), byte(d, 7));
        if class != CLASS_AUDIO {
            return Ok(());
        }
        if subclass == AUDIO_SUBCLASS_CONTROL {
            match self.ac_interface {
                None => {
                    self.version = match protocol {
                        AUDIO_PROTO_UAC1 => UacVersion::Uac1,
                        AUDIO_PROTO_UAC2 => UacVersion::Uac2,
                        p => return Err(DescError::UnsupportedProtocol(p)),
                    };
                    self.ac_interface = Some(number);
                    if let Some((first, count)) = self.pending_iad.take() {
                        for i in 0..count {
                            self.add_member(first.wrapping_add(i));
                        }
                    }
                    self.role = Role::Control;
                }
                Some(n) if n == number => self.role = Role::Control,
                Some(_) => self.ac_done = true,
            }
        } else if subclass == AUDIO_SUBCLASS_STREAMING && self.ac_interface.is_some() && !self.ac_done && self.is_member(number) {
            self.role = Role::Stream;
            if alt > 0 {
                self.cur = Some(Building::new(number, alt, self.version));
            }
        }
        Ok(())
    }

    fn control(&mut self, d: &[u8]) {
        let v2 = self.version == UacVersion::Uac2;
        let entity = match byte(d, 2) {
            AC_HEADER => {
                self.adc_bcd = le16(d, 3);
                if !v2 && d.len() >= 8 {
                    for i in 0..usize::from(byte(d, 7)) {
                        match d.get(8 + i) {
                            Some(&n) => self.add_member(n),
                            None => break,
                        }
                    }
                }
                None
            }
            AC_INPUT_TERMINAL if v2 && d.len() >= 17 => {
                Some(Entity::InputTerminal { id: byte(d, 3), terminal_type: le16(d, 4), channels: byte(d, 8), clock_id: byte(d, 7) })
            }
            AC_INPUT_TERMINAL if !v2 && d.len() >= 12 => {
                Some(Entity::InputTerminal { id: byte(d, 3), terminal_type: le16(d, 4), channels: byte(d, 7), clock_id: 0 })
            }
            AC_OUTPUT_TERMINAL if (v2 && d.len() >= 12) || (!v2 && d.len() >= 9) => Some(Entity::OutputTerminal {
                id: byte(d, 3),
                terminal_type: le16(d, 4),
                source_id: byte(d, 7),
                clock_id: if v2 { byte(d, 8) } else { 0 },
            }),
            AC_SELECTOR_UNIT if d.len() >= 6 => Some(Entity::Selector { id: byte(d, 3), sources: Pins::parse(d, 4) }),
            AC_FEATURE_UNIT => feature_unit(d, v2).map(Entity::Feature),
            AC_CLOCK_SOURCE if v2 && d.len() >= 8 => Some(Entity::ClockSource { id: byte(d, 3), attributes: byte(d, 4), controls: byte(d, 5) }),
            AC_CLOCK_SELECTOR if v2 && d.len() >= 7 => {
                let sources = Pins::parse(d, 4);
                Some(Entity::ClockSelector { id: byte(d, 3), sources, controls: byte(d, 5 + usize::from(byte(d, 4))) })
            }
            _ => None,
        };
        if let Some(e) = entity {
            if e.id() != 0 && self.entities.len() < MAX_ENTITIES && !self.entities.iter().any(|x| x.id() == e.id()) {
                self.entities.push(e);
            }
        }
    }

    fn stream_cs(&mut self, d: &[u8]) {
        let v2 = self.version == UacVersion::Uac2;
        let Some(b) = self.cur.as_mut() else { return };
        match byte(d, 2) {
            AS_GENERAL if v2 && d.len() >= 16 => {
                b.terminal_link = byte(d, 3);
                b.pcm = byte(d, 5) == FORMAT_TYPE_I && le32(d, 6) & 1 != 0;
                b.general_channels = byte(d, 10);
            }
            AS_GENERAL if !v2 && d.len() >= 7 => {
                b.terminal_link = byte(d, 3);
                b.pcm = le16(d, 5) == 0x0001;
            }
            AS_FORMAT_TYPE if byte(d, 3) == FORMAT_TYPE_I => {
                if v2 && d.len() >= 6 {
                    b.format = Some((b.general_channels, byte(d, 4), byte(d, 5)));
                } else if !v2 && d.len() >= 8 {
                    b.format = Some((byte(d, 4), byte(d, 5), byte(d, 6)));
                    let n = usize::from(byte(d, 7));
                    b.rates = if n == 0 {
                        if d.len() >= 14 {
                            RateSet::Continuous { min: le24(d, 8), max: le24(d, 11) }
                        } else {
                            RateSet::Discrete { count: 0, rates: [0; MAX_DISCRETE_RATES] }
                        }
                    } else {
                        let mut rates = [0u32; MAX_DISCRETE_RATES];
                        let mut count = 0u8;
                        for i in 0..n.min(MAX_DISCRETE_RATES) {
                            if 8 + 3 * i + 3 > d.len() {
                                break;
                            }
                            rates[i] = le24(d, 8 + 3 * i);
                            count += 1;
                        }
                        RateSet::Discrete { count, rates }
                    };
                }
            }
            _ => {}
        }
    }

    fn endpoint(&mut self, d: &[u8]) {
        let v2 = self.version == UacVersion::Uac2;
        let Some(b) = self.cur.as_mut() else { return };
        if d.len() < 7 {
            return;
        }
        let ep = endpoint(d);
        b.last = LastEp::None;
        if ep.attributes & 3 != 1 || ep.max_packet_size() == 0 {
            return;
        }
        let feedback_like = ep.is_in() && (ep.isoch_usage_type() == 1 || (!v2 && b.sync_address != 0 && ep.address == b.sync_address));
        if b.data_ep.is_none() && !feedback_like {
            b.data_ep = Some(ep);
            if !v2 && d.len() >= 9 {
                b.sync_address = byte(d, 8);
            }
            b.last = LastEp::Data;
        } else if b.data_ep.is_some_and(|data| data.is_out()) && b.feedback_ep.is_none() && feedback_like {
            b.feedback_ep = Some(ep);
            b.last = LastEp::Feedback;
        }
    }

    fn other(&mut self, d: &[u8]) {
        let Some(b) = self.cur.as_mut() else { return };
        match byte(d, 1) {
            DESC_SS_EP_COMPANION => match b.last {
                LastEp::Data => b.data_ss = parse_ss_ep_companion(d),
                LastEp::Feedback => b.feedback_ss = parse_ss_ep_companion(d),
                LastEp::None => {}
            },
            DESC_CS_ENDPOINT if b.last == LastEp::Data && self.version == UacVersion::Uac1 && byte(d, 2) == 0x01 => {
                b.freq_control = byte(d, 3) & 0x01 != 0;
            }
            _ => {}
        }
    }
}

fn feature_unit(d: &[u8], v2: bool) -> Option<FeatureUnit> {
    let (id, source_id) = (byte(d, 3), byte(d, 4));
    let mut f = FeatureUnit { id, source_id, channels: 0, mute_mask: 0, volume_mask: 0 };
    let (base, size, tail) = if v2 { (5usize, 4usize, 1usize) } else { (6, usize::from(byte(d, 5)), 1) };
    if size == 0 || d.len() < base + size + tail {
        return None;
    }
    let entries = ((d.len() - base - tail) / size).min(usize::from(MAX_CHANNELS) + 1);
    for i in 0..entries {
        let at = base + i * size;
        let (mute, volume) = if v2 {
            let c = le32(d, at);
            (c & 0b11 == 0b11, (c >> 2) & 0b11 == 0b11)
        } else {
            let c = byte(d, at);
            (c & 0b01 != 0, c & 0b10 != 0)
        };
        f.mute_mask |= u32::from(mute) << i;
        f.volume_mask |= u32::from(volume) << i;
    }
    f.channels = entries.saturating_sub(1) as u8;
    Some(f)
}

/// Parses the first audio function of a configuration descriptor.
pub fn parse_audio_function(cfg: &[u8]) -> Result<AudioFunction, DescError> {
    let mut p = Parser {
        version: UacVersion::Uac1,
        ac_interface: None,
        ac_done: false,
        adc_bcd: 0,
        members: [0; 4],
        pending_iad: None,
        role: Role::None,
        entities: Vec::new(),
        alts: Vec::new(),
        cur: None,
    };
    let mut result = Ok(());
    for_each_desc(cfg, |d| {
        if result.is_err() {
            return;
        }
        match byte(d, 1) {
            DESC_INTERFACE => result = p.interface(d),
            DESC_IAD => {
                if let Some(iad) = parse_iad(d) {
                    if iad.function_class == CLASS_AUDIO && p.ac_interface.is_none() {
                        p.pending_iad = Some((iad.first_interface, iad.interface_count.min(64)));
                    }
                }
            }
            DESC_CS_INTERFACE if p.role == Role::Control => p.control(d),
            DESC_CS_INTERFACE if p.role == Role::Stream => p.stream_cs(d),
            DESC_ENDPOINT if p.role == Role::Stream => p.endpoint(d),
            _ if p.role == Role::Stream => p.other(d),
            _ => {}
        }
    });
    result?;
    p.flush();
    let ac_interface = p.ac_interface.ok_or(DescError::NoAudioControl)?;
    if p.alts.is_empty() {
        return Err(DescError::NoStreams);
    }
    Ok(AudioFunction { version: p.version, ac_interface, adc_bcd: p.adc_bcd, entities: p.entities, alts: p.alts })
}
