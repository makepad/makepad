//! USB-MIDI 1.0 event packets and per-cable MIDI stream state.
use alloc::vec::Vec;

pub const MAX_SYSEX: usize = 4096;
const LENGTH: [usize; 16] = [0, 0, 2, 3, 3, 1, 2, 3, 3, 3, 3, 3, 2, 2, 3, 1];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiPacket([u8; 4]);

impl MidiPacket {
    pub fn decode(bytes: [u8; 4]) -> Option<Self> {
        let packet = Self(bytes);
        let data = packet.data();
        let valid = match (packet.cin(), data) {
            (2, [0xf1 | 0xf3, 0..=127]) | (3, [0xf2, 0..=127, 0..=127]) => true,
            (4, [0..=127 | 0xf0, 0..=127, 0..=127]) => true,
            (5, [0xf6 | 0xf7]) | (6, [0..=127 | 0xf0, 0xf7]) | (7, [0..=127 | 0xf0, 0..=127, 0xf7]) => true,
            (cin @ 8..=14, [status, rest @ ..]) => status >> 4 == cin && rest.iter().all(|v| *v < 128),
            (15, [_]) => true,
            _ => false,
        };
        valid.then_some(packet)
    }
    pub fn encode(cable: u8, cin: u8, data: &[u8]) -> Option<Self> {
        if cable >= 16 || cin >= 16 || data.is_empty() || data.len() != LENGTH[usize::from(cin)] {
            return None;
        }
        let mut bytes = [0; 4];
        bytes[0] = cable << 4 | cin;
        bytes[1..1 + data.len()].copy_from_slice(data);
        Self::decode(bytes)
    }
    pub fn cable(self) -> u8 {
        self.0[0] >> 4
    }
    pub fn cin(self) -> u8 {
        self.0[0] & 15
    }
    pub fn data(&self) -> &[u8] {
        &self.0[1..1 + LENGTH[usize::from(self.cin())]]
    }
    pub fn wire(self) -> [u8; 4] {
        self.0
    }
    /// Padded three-byte representation for Makepad MidiData.data.
    pub fn midi_data(self) -> [u8; 3] {
        let mut data = [0; 3];
        data[..self.data().len()].copy_from_slice(self.data());
        data
    }
    pub fn from_midi_data(cable: u8, data: [u8; 3]) -> Option<Self> {
        let cin = status_cin(data[0])?;
        Self::encode(cable, cin, &data[..LENGTH[usize::from(cin)]])
    }
}
fn status_cin(status: u8) -> Option<u8> {
    Some(match status {
        0x80..=0xef => status >> 4,
        0xf1 | 0xf3 => 2,
        0xf2 => 3,
        0xf6 | 0xf7 => 5,
        0xf8..=0xff => 15,
        _ => return None,
    })
}

#[derive(Default, Clone)]
pub struct MidiEncoder {
    running: u8,
    pending: [u8; 3],
    len: usize,
    sysex: bool,
}
impl MidiEncoder {
    /// Feed one serial MIDI byte. Real-time messages can interrupt any partial message.
    pub fn push(&mut self, cable: u8, byte: u8) -> Option<MidiPacket> {
        if cable >= 16 {
            return None;
        }
        if byte >= 0xf8 {
            return MidiPacket::encode(cable, 15, &[byte]);
        }
        if self.sysex && byte == 0xf7 {
            self.pending[self.len] = byte;
            self.len += 1;
            let packet = MidiPacket::encode(cable, 4 + self.len as u8, &self.pending[..self.len]);
            self.len = 0;
            self.sysex = false;
            return packet;
        }
        if byte & 0x80 != 0 {
            self.len = 0;
            self.sysex = byte == 0xf0;
            self.running = if byte < 0xf0 { byte } else { 0 };
            if !self.sysex && status_cin(byte).is_none() {
                return None;
            }
        } else if self.len == 0 && !self.sysex {
            if self.running == 0 {
                return None;
            }
            self.pending[0] = self.running;
            self.len = 1;
        }
        self.pending[self.len] = byte;
        self.len += 1;
        let cin = if self.sysex { 4 } else { status_cin(self.pending[0])? };
        if self.len != LENGTH[usize::from(cin)] {
            return None;
        }
        let packet = MidiPacket::encode(cable, cin, &self.pending[..self.len]);
        self.len = 0;
        packet
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum MidiEvent<'a> {
    Message([u8; 3]),
    SysEx(&'a [u8]),
}

/// One decoder per endpoint and cable. Completed SysEx storage is borrowed for the callback.
#[derive(Default)]
pub struct MidiDecoder {
    sysex: Vec<u8>,
    active: bool,
    raw: MidiEncoder,
}
impl MidiDecoder {
    pub fn reset(&mut self) {
        self.active = false;
        self.sysex.clear();
        self.raw = MidiEncoder::default();
    }
    pub fn receive(&mut self, packet: MidiPacket, mut emit: impl FnMut(MidiEvent<'_>)) {
        if packet.cin() == 15 && packet.data()[0] < 0xf8 {
            let b = packet.data()[0];
            if b & 0x80 != 0 && b != 0xf7 {
                self.active = false;
                self.sysex.clear();
            }
            if let Some(parsed) = self.raw.push(packet.cable(), b) {
                self.accept(parsed, &mut emit);
            }
        } else {
            // Keep the raw-byte path synchronized when a device mixes parsed and CIN F packets.
            for &b in packet.data() {
                self.raw.push(packet.cable(), b);
            }
            self.accept(packet, &mut emit);
        }
    }
    fn accept(&mut self, packet: MidiPacket, emit: &mut impl FnMut(MidiEvent<'_>)) {
        let bytes = packet.data();
        if packet.cin() == 15 {
            emit(MidiEvent::Message(packet.midi_data()));
            return;
        }
        if (4..=7).contains(&packet.cin()) && bytes[0] != 0xf6 {
            if bytes[0] == 0xf0 {
                self.sysex.clear();
                self.active = true;
            }
            if !self.active {
                return;
            }
            if self.sysex.len() + bytes.len() > MAX_SYSEX {
                self.reset();
                return;
            }
            self.sysex.extend_from_slice(bytes);
            if packet.cin() != 4 {
                emit(MidiEvent::SysEx(&self.sysex));
                self.sysex.clear();
                self.active = false;
            }
        } else {
            self.sysex.clear();
            self.active = false;
            emit(MidiEvent::Message(packet.midi_data()));
        }
    }
}
