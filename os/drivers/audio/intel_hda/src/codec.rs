//! Audio function groups and their directed widget connections. A widget's
//! connection list names its signal sources; selectors index this expanded list.
use crate::{eld::*, regs::StreamFormat, verb::*, HdaError};
use alloc::{collections::VecDeque, format, string::String, vec, vec::Vec};
use makepad_os_core::drv::{Clock, DmaMem, Mmio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointDir {
    Output,
    Input,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JackKind {
    LineOut,
    Speaker,
    Headphone,
    Hdmi,
    DisplayPort,
    MicIn,
    LineIn,
    Other(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioEndpoint {
    pub controller_idx: u8,
    pub cad: u8,
    pub dir: EndpointDir,
    pub pin_nid: u8,
    pub converter_nid: u8,
    /// Signal order: DAC to pin for output, pin to ADC for capture.
    pub path_nids: Vec<u8>,
    pub jack_kind: JackKind,
    pub connected: bool,
    pub unsol_tag: u8,
    pub eld: Option<HdmiEld>,
    pub default_device_name: String,
}

pub(crate) struct CodecIo<'a, M: Mmio, B: DmaMem, C: Clock> {
    pub mmio: &'a M,
    pub rings: &'a mut CorbRirb<B>,
    pub clock: &'a C,
    pub cad: u8,
}

const SET_POWER_STATE: u16 = 0x705;
const GET_POWER_STATE: u16 = 0xf05;
const GET_CONNECT_LIST: u16 = 0xf02;
const TRIGGER_PIN_SENSE: u16 = 0x709;
const GET_DIP_SIZE: u16 = 0xf2e;
const GET_ELD_BYTE: u16 = 0xf2f;
const SET_CONNECT_SELECT: u16 = 0x701;
const GET_EAPD: u16 = 0xf0c;
const SET_EAPD: u16 = 0x70c;
const SET_DIGITAL_CONVERTER: u16 = 0x70d;
const SET_CHANNEL_COUNT: u16 = 0x72d;
const SET_CHANNEL_SLOT: u16 = 0x734;
const SET_DIP_INDEX: u16 = 0x730;
const SET_DIP_TRANSMIT: u16 = 0x732;
const SET_DIP_DATA: u16 = 0x731;
const GET_CONFIG_DEFAULT: u16 = 0xf1c;
const SET_UNSOLICITED: u16 = 0x708;
const VENDOR_ID: u8 = 0x0;
const SUB_NODES: u8 = 0x4;
const FUNCTION_TYPE: u8 = 0x5;
const WIDGET_CAPS: u8 = 0x9;
const PIN_CAPS: u8 = 0xc;
const IN_AMP_CAPS: u8 = 0xd;
const CONNECT_LIST_LEN: u8 = 0xe;
const OUT_AMP_CAPS: u8 = 0x12;
const PARAM: u16 = 0xf00;
const PIN_CTL: u16 = 0x707;
const PIN_SENSE: u16 = 0xf09;
const CONVERTER: u16 = 0x706;
const PIN_HDMI: u32 = 1 << 7;
const PIN_DP: u32 = 1 << 24;
const PIN_PRESENCE: u32 = 1 << 2;
const W_UNSOL: u32 = 1 << 7;

impl<M: Mmio, B: DmaMem, C: Clock> CodecIo<'_, M, B, C> {
    fn cmd(&mut self, n: u8, v: u16, p: u8) -> Result<u32, HdaError> {
        self.rings.exec(self.mmio, self.clock, Verb::short(self.cad, n, v, p))
    }
    fn long(&mut self, n: u8, v: u8, p: u16) -> Result<(), HdaError> {
        self.rings.exec(self.mmio, self.clock, Verb::long(self.cad, n, v, p)).map(|_| ())
    }
    fn power_up(&mut self, n: u8) -> Result<(), HdaError> {
        self.cmd(n, SET_POWER_STATE, 0)?;
        let start = self.clock.now_ns();
        loop {
            let state = self.cmd(n, GET_POWER_STATE, 0)?;
            if state & 0x100 != 0 {
                return Err(HdaError::NoAudioPath);
            }
            if state & 0xf0 == 0 {
                return Ok(());
            }
            if self.clock.now_ns().wrapping_sub(start) >= 100_000_000 {
                return Err(HdaError::ResetTimeout);
            }
            self.clock.wait(100_000);
        }
    }

    fn connections(&mut self, n: u8) -> Result<Vec<u8>, HdaError> {
        let len = self.cmd(n, PARAM, CONNECT_LIST_LEN)?;
        let count = (len & 127) as usize;
        let width = if len & 128 != 0 { 16 } else { 8 };
        let per_word = 32 / width;
        let range = 1u32 << (width - 1);
        let mut sources = Vec::new();
        for base in (0..count).step_by(per_word) {
            let word = self.cmd(n, GET_CONNECT_LIST, base as u8)?;
            for i in 0..per_word.min(count - base) {
                let v = word >> (i * width);
                let node = v & (range - 1);
                if node == 0 || node > 255 {
                    return Ok(Vec::new());
                }
                if v & range != 0 {
                    let Some(&last) = sources.last() else {
                        return Ok(Vec::new());
                    };
                    if last >= node as u8 {
                        return Ok(Vec::new());
                    }
                    sources.extend(last + 1..=node as u8);
                } else {
                    sources.push(node as u8);
                }
                if sources.len() > 256 {
                    return Ok(Vec::new());
                }
            }
        }
        Ok(sources)
    }
}

fn nodes(subnodes: u32) -> impl Iterator<Item = u8> {
    let first = (subnodes >> 16) & 255;
    (first..(first + (subnodes & 255)).min(256)).map(|n| n as u8)
}

#[derive(Default)]
struct Widget {
    caps: u32,
    pin: u32,
    config: u32,
    in_gain: u8,
    out_gain: u8,
    sources: Vec<u8>,
    sinks: Vec<u8>,
}
impl Widget {
    fn kind(&self) -> u32 {
        (self.caps >> 20) & 15
    }
    fn digital_pin(&self) -> bool {
        self.pin & (PIN_HDMI | PIN_DP) != 0
    }
    fn jack(&self, eld: Option<&HdmiEld>) -> JackKind {
        if self.digital_pin() {
            return match eld.map(|e| e.conn_type) {
                Some(EldConnType::DisplayPort) => JackKind::DisplayPort,
                Some(EldConnType::Hdmi) => JackKind::Hdmi,
                _ if self.pin & PIN_HDMI == 0 => JackKind::DisplayPort,
                _ => JackKind::Hdmi,
            };
        }
        match (self.config >> 20) & 15 {
            0 => JackKind::LineOut,
            1 => JackKind::Speaker,
            2 => JackKind::Headphone,
            8 => JackKind::LineIn,
            10 => JackKind::MicIn,
            v => JackKind::Other(v as u8),
        }
    }
}

pub(crate) struct Group {
    vendor: u32,
    first: u8,
    widgets: Vec<Widget>,
}

impl Group {
    fn get(&self, n: u8) -> Option<&Widget> {
        self.widgets.get(usize::from(n.checked_sub(self.first)?))
    }

    /// The graph is built once. Each search visits a node and its edges at most once.
    pub fn path(&self, pin: u8, dir: EndpointDir, busy: &[bool; 256]) -> Option<Vec<u8>> {
        let converter_type = match dir {
            EndpointDir::Output => 0,
            EndpointDir::Input => 1,
        };
        let mut parents = [None; 256];
        parents[pin as usize] = Some(pin);
        let mut queue = VecDeque::from([pin]);
        while let Some(node) = queue.pop_front() {
            if busy[node as usize] {
                continue;
            }
            let w = self.get(node)?;
            if w.kind() == converter_type {
                let mut path = vec![node];
                let mut at = node;
                while at != pin {
                    at = parents[at as usize]?;
                    path.push(at);
                }
                if dir == EndpointDir::Input {
                    path.reverse();
                }
                return Some(path);
            }
            if node != pin && !matches!(w.kind(), 2 | 3) {
                continue;
            }
            let next = if dir == EndpointDir::Output { &w.sources } else { &w.sinks };
            for &n in next {
                if parents[n as usize].is_none() && self.get(n).is_some() {
                    parents[n as usize] = Some(node);
                    queue.push_back(n);
                }
            }
        }
        None
    }

    pub fn refresh<M: Mmio, B: DmaMem, C: Clock>(
        &self,
        io: &mut CodecIo<M, B, C>,
        ep: &mut AudioEndpoint,
    ) -> Result<bool, HdaError> {
        let w = self.get(ep.pin_nid).ok_or(HdaError::NoAudioPath)?;
        let fixed = w.config >> 30 == 2;
        let detect = (w.pin & PIN_PRESENCE != 0 && w.config & (1 << 8) == 0) || w.digital_pin();
        let sense = if detect {
            if w.pin & 2 != 0 {
                io.cmd(ep.pin_nid, TRIGGER_PIN_SENSE, 0)?;
            }
            io.cmd(ep.pin_nid, PIN_SENSE, 0)?
        } else {
            0
        };
        let connected = fixed || !detect || sense & (1 << 31) != 0;
        let eld = if connected && w.digital_pin() && sense & (1 << 30) != 0 {
            let last = io.cmd(ep.pin_nid, GET_DIP_SIZE, 8)? as u8; // zero-based ELD buffer size
            let mut raw = Vec::with_capacity(usize::from(last) + 1);
            for idx in 0..=last {
                let value = io.cmd(ep.pin_nid, GET_ELD_BYTE, idx)?;
                if value & (1 << 31) == 0 {
                    break;
                }
                raw.push(value as u8);
                // The vendor block following the baseline is opaque to the audio driver.
                if raw.len() >= 4 && raw.len() == 4 + usize::from(raw[2]) * 4 {
                    break;
                }
            }
            parse_eld(&raw).ok()
        } else {
            None
        };
        let jack = w.jack(eld.as_ref());
        let changed = ep.connected != connected || ep.eld != eld || ep.jack_kind != jack;
        if changed || ep.default_device_name.is_empty() {
            ep.jack_kind = jack;
            ep.connected = connected;
            ep.eld = eld;
            let label = match jack {
                JackKind::LineOut => "Line out",
                JackKind::Speaker => "Speaker",
                JackKind::Headphone => "Headphones",
                JackKind::Hdmi => "HDMI",
                JackKind::DisplayPort => "DisplayPort",
                JackKind::MicIn => "Microphone",
                JackKind::LineIn => "Line in",
                JackKind::Other(_) => "Audio",
            };
            let name = ep.eld.as_ref().map(|e| e.monitor_name.as_str()).unwrap_or("");
            ep.default_device_name = if name.is_empty() {
                format!("{label} (pin {:02x})", ep.pin_nid)
            } else {
                format!("{name} ({label})")
            };
        }
        Ok(changed)
    }

    pub fn configure<M: Mmio, B: DmaMem, C: Clock>(
        &self,
        io: &mut CodecIo<M, B, C>,
        ep: &AudioEndpoint,
        tag: u8,
    ) -> Result<(), HdaError> {
        let pin = ep.pin_nid;
        let wpin = self.get(pin).ok_or(HdaError::NoAudioPath)?;
        for (i, &n) in ep.path_nids.iter().enumerate() {
            let w = self.get(n).ok_or(HdaError::NoAudioPath)?;
            if w.caps & (1 << 10) != 0 {
                io.power_up(n)?;
            }
            let mut input = 0;
            if i != 0 {
                let source = ep.path_nids[i - 1];
                input = w.sources.iter().position(|s| *s == source).ok_or(HdaError::NoAudioPath)? as u8;
                if w.kind() != 2 && w.sources.len() > 1 {
                    io.cmd(n, SET_CONNECT_SELECT, input)?;
                }
            }
            if w.caps & 2 != 0 {
                // Both mixers and selectors can have an amp on each input.
                let amp = if matches!(w.kind(), 2 | 3) { input } else { 0 };
                if amp > 15 {
                    return Err(HdaError::NoAudioPath);
                }
                io.long(n, 3, 0x7000 | (u16::from(amp) << 8) | u16::from(w.in_gain))?;
            }
            if w.caps & 4 != 0 {
                io.long(n, 3, 0xb000 | u16::from(w.out_gain))?;
            }
        }
        let ctl = match ep.dir {
            EndpointDir::Output => {
                0x40 | if ep.jack_kind == JackKind::Headphone && wpin.pin & 8 != 0 { 0x80 } else { 0 }
            }
            EndpointDir::Input => {
                let bias = if ep.jack_kind != JackKind::MicIn {
                    0
                } else if wpin.pin & (1 << 12) != 0 {
                    4
                } else if wpin.pin & (1 << 9) != 0 {
                    1
                } else {
                    0
                };
                0x20 | bias
            }
        };
        io.cmd(pin, PIN_CTL, ctl)?;
        if ep.dir == EndpointDir::Output && wpin.pin & (1 << 16) != 0 {
            let eapd = io.cmd(pin, GET_EAPD, 0)? as u8;
            io.cmd(pin, SET_EAPD, eapd | 2)?;
        }
        io.long(ep.converter_nid, 2, StreamFormat::PCM_48KHZ_S16_STEREO.encode()?)?;
        io.cmd(ep.converter_nid, CONVERTER, tag << 4)?;
        if wpin.digital_pin() {
            self.digital_setup(io, ep)?;
        }
        Ok(())
    }

    fn digital_setup<M: Mmio, B: DmaMem, C: Clock>(
        &self,
        io: &mut CodecIo<M, B, C>,
        ep: &AudioEndpoint,
    ) -> Result<(), HdaError> {
        let pin = ep.pin_nid;
        io.cmd(ep.converter_nid, SET_DIGITAL_CONVERTER, 1)?;
        io.cmd(ep.converter_nid, SET_CHANNEL_COUNT, 1)?; // two converter channels
        for slot in 0..8 {
            let channel = if slot < 2 { slot } else { 15 };
            io.cmd(pin, SET_CHANNEL_SLOT, (channel << 4) | slot)?;
        }
        io.cmd(pin, SET_DIP_INDEX, 0)?;
        io.cmd(pin, SET_DIP_TRANSMIT, 0)?;
        let mut frame = [0u8; 14];
        let dp = ep.jack_kind == JackKind::DisplayPort;
        let header = if dp { [0x84, 0x1b, 0x44] } else { [0x84, 1, 10] };
        frame[..3].copy_from_slice(&header);
        if dp && self.vendor >> 16 != 0x10de {
            frame[3] = 1; // two channels in a native DisplayPort audio SDP
        } else {
            // NVIDIA uses the DisplayPort header with the HDMI checksum and payload layout.
            frame[4] = 1;
            frame[3] = 0u8.wrapping_sub(frame.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
        }
        for &b in &frame {
            io.cmd(pin, SET_DIP_DATA, b)?;
        }
        io.cmd(pin, SET_DIP_INDEX, 0)?;
        io.cmd(pin, SET_DIP_TRANSMIT, 0xc0)?;
        Ok(())
    }

    pub fn disconnect<M: Mmio, B: DmaMem, C: Clock>(
        &self,
        io: &mut CodecIo<M, B, C>,
        ep: &AudioEndpoint,
    ) -> Result<(), HdaError> {
        io.cmd(ep.converter_nid, CONVERTER, 0)?;
        io.cmd(ep.pin_nid, PIN_CTL, 0)?;
        Ok(())
    }
}

pub(crate) fn discover<M: Mmio, B: DmaMem, C: Clock>(
    io: &mut CodecIo<M, B, C>,
    controller_idx: u8,
    groups: &mut Vec<Group>,
    endpoints: &mut Vec<AudioEndpoint>,
    group_for: &mut Vec<usize>,
) -> Result<(), HdaError> {
    let vendor = io.cmd(0, PARAM, VENDOR_ID)?;
    let mut tag = 0;
    for afg in nodes(io.cmd(0, PARAM, SUB_NODES)?) {
        if io.cmd(afg, PARAM, FUNCTION_TYPE)? & 255 != 1 {
            continue;
        }
        io.power_up(afg)?;
        let subnodes = io.cmd(afg, PARAM, SUB_NODES)?;
        let in_gain = (io.cmd(afg, PARAM, IN_AMP_CAPS)? & 127) as u8;
        let out_gain = (io.cmd(afg, PARAM, OUT_AMP_CAPS)? & 127) as u8;
        let mut group = Group { vendor, first: (subnodes >> 16) as u8, widgets: Vec::new() };
        for n in nodes(subnodes) {
            let caps = io.cmd(n, PARAM, WIDGET_CAPS)?;
            let mut w = Widget { caps, in_gain, out_gain, ..Widget::default() };
            if w.kind() == 4 {
                w.pin = io.cmd(n, PARAM, PIN_CAPS)?;
                w.config = io.cmd(n, GET_CONFIG_DEFAULT, 0)?;
            }
            if caps & (1 << 8) != 0 {
                w.sources = io.connections(n)?;
            }
            if caps & 8 != 0 {
                if caps & 2 != 0 {
                    w.in_gain = (io.cmd(n, PARAM, IN_AMP_CAPS)? & 127) as u8;
                }
                if caps & 4 != 0 {
                    w.out_gain = (io.cmd(n, PARAM, OUT_AMP_CAPS)? & 127) as u8;
                }
            }
            group.widgets.push(w);
        }
        for n in nodes(subnodes) {
            let idx = usize::from(n - group.first);
            for i in 0..group.widgets[idx].sources.len() {
                let src = group.widgets[idx].sources[i];
                if let Some(w) = src.checked_sub(group.first).and_then(|i| group.widgets.get_mut(i as usize))
                {
                    w.sinks.push(n);
                }
            }
        }
        for pin in nodes(subnodes) {
            let w = group.get(pin).unwrap();
            if w.kind() != 4 || w.config >> 30 == 1 {
                continue;
            }
            let default = (w.config >> 20) & 15;
            let dir = match (w.pin & 0x30, default) {
                (0x20, _) | (0x30, 8..=13) => EndpointDir::Input,
                (0x10 | 0x30, _) => EndpointDir::Output,
                _ => continue,
            };
            let Some(path) = group.path(pin, dir, &[false; 256]) else {
                continue;
            };
            let unsol_tag = if w.caps & W_UNSOL != 0 {
                tag = tag % 63 + 1;
                io.cmd(pin, SET_UNSOLICITED, 0x80 | tag)?;
                tag
            } else {
                0
            };
            let converter_nid = if dir == EndpointDir::Output { path[0] } else { *path.last().unwrap() };
            let mut ep = AudioEndpoint {
                controller_idx,
                cad: io.cad,
                dir,
                pin_nid: pin,
                converter_nid,
                path_nids: path,
                jack_kind: w.jack(None),
                connected: false,
                unsol_tag,
                eld: None,
                default_device_name: String::new(),
            };
            group.refresh(io, &mut ep)?;
            group_for.push(groups.len());
            endpoints.push(ep);
        }
        groups.push(group);
    }
    Ok(())
}
