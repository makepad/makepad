//! The SPI-HID transport of the built-in keyboard and trackpad (`apple,spi-hid-transport`).
//!
//! The SPI controller moves fixed 256-byte packets:
//! ```text
//!   0  flags u8      0x20 = read (from the device), 0x40 = write (to the device)
//!   1  device u8     1 = keyboard, 2 = trackpad
//!   2  offset u16    where this packet's data goes in the message
//!   4  remain u16    message bytes after this packet
//!   6  length u16    data bytes in this packet (<= 246)
//!   8  data[246]
//! 254  crc16 u16     CRC-16/ARC over bytes 0..254
//! ```
//! Packets reassemble into a message: an 8-byte header (type u16, device u8, id u8, response
//! length u16, payload length u16), its CRC-16, the payload and the payload's CRC-16. Keyboard
//! and trackpad messages decode into evdev-style `VirtioInputEvent`s (the events MakepadOS
//! hands to applications), with key and contact state kept between reports so only changes
//! are emitted.
//!
//! Cost: O(packet) per packet, O(contacts) per trackpad report; no allocation beyond the
//! message being assembled and the returned events.

use alloc::vec::Vec;
use makepad_os_core::virtio::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};

pub const PACKET_LEN: usize = 256;
pub const PACKET_DATA: usize = 246;
pub const PACKET_READ: u8 = 0x20;
pub const PACKET_WRITE: u8 = 0x40;
pub const DEV_KEYBOARD: u8 = 1;
pub const DEV_TRACKPAD: u8 = 2;
pub const MSG_HEADER: usize = 8;
pub const MSG_KEYBOARD: u16 = 0x0110;
pub const MSG_TRACKPAD: u16 = 0x0210;

/// evdev codes used here.
pub const SYN_REPORT: u16 = 0;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_TOUCH: u16 = 0x14a;
pub const KEY_FN: u16 = 0x1d0;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
pub const ABS_MT_ORIENTATION: u16 = 0x34;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const ABS_MT_PRESSURE: u16 = 0x3a;

/// Keyboard payload: report id, modifier bits, reserved, six key usages, Fn.
pub const KEYBOARD_PAYLOAD: usize = 10;
/// Trackpad payload: a 48-byte header (button at 1, contact count at 30), then 30-byte contacts.
pub const TRACKPAD_HEADER: usize = 48;
pub const TRACKPAD_CLICKED: usize = 1;
pub const TRACKPAD_COUNT: usize = 30;
pub const FINGER_LEN: usize = 30;
pub const MAX_SLOTS: usize = 16;

/// CRC-16/ARC: polynomial 0x8005 reflected (0xA001), initial value 0.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xa001 } else { crc >> 1 };
        }
    }
    crc
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpiHidError {
    PacketCrc,
    MessageCrc,
    /// Offsets or lengths that do not fit the message being assembled.
    Framing,
    /// A message shorter than its kind's report.
    Short,
}

/// One reassembled message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub ty: u16,
    pub device: u8,
    pub id: u8,
    pub payload: Vec<u8>,
}

impl Message {
    /// Header, header CRC, payload, payload CRC.
    pub fn encode(&self) -> Vec<u8> {
        let mut m = Vec::with_capacity(MSG_HEADER + 4 + self.payload.len());
        m.extend_from_slice(&self.ty.to_le_bytes());
        m.push(self.device);
        m.push(self.id);
        m.extend_from_slice(&0u16.to_le_bytes());
        m.extend_from_slice(&(self.payload.len() as u16).to_le_bytes());
        let hc = crc16(&m);
        m.extend_from_slice(&hc.to_le_bytes());
        m.extend_from_slice(&self.payload);
        m.extend_from_slice(&crc16(&self.payload).to_le_bytes());
        m
    }

    pub fn decode(b: &[u8]) -> Result<Self, SpiHidError> {
        if b.len() < MSG_HEADER + 2 {
            return Err(SpiHidError::Short);
        }
        let rd = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        if crc16(&b[..MSG_HEADER]) != rd(MSG_HEADER) {
            return Err(SpiHidError::MessageCrc);
        }
        let len = usize::from(rd(6));
        let start = MSG_HEADER + 2;
        if b.len() < start + len + 2 {
            return Err(SpiHidError::Short);
        }
        let payload = &b[start..start + len];
        if crc16(payload) != rd(start + len) {
            return Err(SpiHidError::MessageCrc);
        }
        Ok(Self { ty: rd(0), device: b[2], id: b[3], payload: payload.to_vec() })
    }
}

/// Splits a message into transport packets.
pub fn encode_packets(flags: u8, device: u8, msg: &[u8]) -> Vec<[u8; PACKET_LEN]> {
    let mut out = Vec::new();
    let mut off = 0;
    loop {
        let n = (msg.len() - off).min(PACKET_DATA);
        let mut p = [0u8; PACKET_LEN];
        p[0] = flags;
        p[1] = device;
        p[2..4].copy_from_slice(&(off as u16).to_le_bytes());
        p[4..6].copy_from_slice(&((msg.len() - off - n) as u16).to_le_bytes());
        p[6..8].copy_from_slice(&(n as u16).to_le_bytes());
        p[8..8 + n].copy_from_slice(&msg[off..off + n]);
        let crc = crc16(&p[..PACKET_LEN - 2]);
        p[PACKET_LEN - 2..].copy_from_slice(&crc.to_le_bytes());
        out.push(p);
        off += n;
        if off >= msg.len() {
            return out;
        }
    }
}

/// HID keyboard usage (page 7) to evdev key code; 0 for usages without one.
pub fn hid_to_evdev(usage: u8) -> u16 {
    const LETTERS: [u16; 26] = [30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44];
    match usage {
        0x04..=0x1d => LETTERS[usize::from(usage - 0x04)],
        0x1e..=0x26 => u16::from(usage - 0x1e) + 2, // 1..9
        0x27 => 11,                                  // 0
        0x28 => 28,                                  // Enter
        0x29 => 1,                                   // Esc
        0x2a => 14,                                  // Backspace
        0x2b => 15,                                  // Tab
        0x2c => 57,                                  // Space
        0x2d => 12,
        0x2e => 13,
        0x2f => 26,
        0x30 => 27,
        0x31 | 0x32 => 43,
        0x33 => 39,
        0x34 => 40,
        0x35 => 41,
        0x36 => 51,
        0x37 => 52,
        0x38 => 53,
        0x39 => 58,                                  // Caps Lock
        0x3a..=0x43 => u16::from(usage - 0x3a) + 59, // F1..F10
        0x44 => 87,                                  // F11
        0x45 => 88,                                  // F12
        0x4a => 102,                                 // Home
        0x4b => 104,                                 // Page Up
        0x4c => 111,                                 // Delete
        0x4d => 107,                                 // End
        0x4e => 109,                                 // Page Down
        0x4f => 106,                                 // Right
        0x50 => 105,                                 // Left
        0x51 => 108,                                 // Down
        0x52 => 103,                                 // Up
        0x64 => 86,                                  // ISO extra key
        _ => 0,
    }
}

/// Modifier bits 0..7: left Ctrl, Shift, Alt, Cmd, right Ctrl, Shift, Alt, Cmd.
pub const MODIFIER_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finger {
    pub id: u16,
    pub x: i16,
    pub y: i16,
    pub touch_major: u16,
    pub orientation: i16,
    pub pressure: u16,
}

impl Finger {
    /// One 30-byte contact: origin, abs x, abs y, rel x, rel y, tool major, tool minor,
    /// orientation, touch major, touch minor, 2 unused, pressure, id (all 16-bit).
    pub fn decode(b: &[u8]) -> Self {
        let w = |i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
        Self { x: w(1) as i16, y: w(2) as i16, orientation: w(7) as i16, touch_major: w(8), pressure: w(12), id: w(13) }
    }
    pub fn encode(&self) -> [u8; FINGER_LEN] {
        let mut b = [0u8; FINGER_LEN];
        for (i, v) in [(1, self.x as u16), (2, self.y as u16), (7, self.orientation as u16), (8, self.touch_major), (12, self.pressure), (13, self.id)] {
            b[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

/// The transport and decoder state of one SPI-HID device pair.
#[derive(Default)]
pub struct SpiHid {
    assembling: Vec<u8>,
    modifiers: u8,
    keys: [u8; 6],
    fn_key: bool,
    clicked: bool,
    touching: bool,
    /// Tracking id per slot of the last report (None: slot empty).
    slots: [Option<u16>; MAX_SLOTS],
}

fn ev(ty: u16, code: u16, value: i32) -> VirtioInputEvent {
    VirtioInputEvent::new(ty, code, value)
}

impl SpiHid {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes one packet; returns the message once its last packet arrived.
    pub fn feed_packet(&mut self, p: &[u8; PACKET_LEN]) -> Result<Option<Message>, SpiHidError> {
        if crc16(&p[..PACKET_LEN - 2]) != u16::from_le_bytes([p[PACKET_LEN - 2], p[PACKET_LEN - 1]]) {
            self.assembling.clear();
            return Err(SpiHidError::PacketCrc);
        }
        let rd = |at: usize| usize::from(u16::from_le_bytes([p[at], p[at + 1]]));
        let (off, remain, len) = (rd(2), rd(4), rd(6));
        if len > PACKET_DATA || off != self.assembling.len() {
            self.assembling.clear();
            return Err(SpiHidError::Framing);
        }
        self.assembling.extend_from_slice(&p[8..8 + len]);
        if remain != 0 {
            return Ok(None);
        }
        let msg = core::mem::take(&mut self.assembling);
        Message::decode(&msg).map(Some)
    }

    /// Packet in, events out: keyboard and trackpad messages decode, others give none.
    pub fn feed(&mut self, p: &[u8; PACKET_LEN]) -> Result<Vec<VirtioInputEvent>, SpiHidError> {
        match self.feed_packet(p)? {
            Some(m) => self.decode(&m),
            None => Ok(Vec::new()),
        }
    }

    pub fn decode(&mut self, m: &Message) -> Result<Vec<VirtioInputEvent>, SpiHidError> {
        match m.ty {
            MSG_KEYBOARD => self.keyboard(&m.payload),
            MSG_TRACKPAD => self.trackpad(&m.payload),
            _ => Ok(Vec::new()),
        }
    }

    fn keyboard(&mut self, p: &[u8]) -> Result<Vec<VirtioInputEvent>, SpiHidError> {
        if p.len() < KEYBOARD_PAYLOAD {
            return Err(SpiHidError::Short);
        }
        let (mods, keys, fn_key) = (p[1], [p[3], p[4], p[5], p[6], p[7], p[8]], p[9] != 0);
        let mut out = Vec::new();
        for (bit, &code) in MODIFIER_KEYS.iter().enumerate() {
            let (was, is) = (self.modifiers >> bit & 1, mods >> bit & 1);
            if was != is {
                out.push(ev(EV_KEY, code, i32::from(is)));
            }
        }
        for &k in self.keys.iter().filter(|&&k| k != 0 && !keys.contains(&k)) {
            if hid_to_evdev(k) != 0 {
                out.push(ev(EV_KEY, hid_to_evdev(k), 0));
            }
        }
        for &k in keys.iter().filter(|&&k| k != 0 && !self.keys.contains(&k)) {
            if hid_to_evdev(k) != 0 {
                out.push(ev(EV_KEY, hid_to_evdev(k), 1));
            }
        }
        if fn_key != self.fn_key {
            out.push(ev(EV_KEY, KEY_FN, i32::from(fn_key)));
        }
        (self.modifiers, self.keys, self.fn_key) = (mods, keys, fn_key);
        if !out.is_empty() {
            out.push(ev(EV_SYN, SYN_REPORT, 0));
        }
        Ok(out)
    }

    fn trackpad(&mut self, p: &[u8]) -> Result<Vec<VirtioInputEvent>, SpiHidError> {
        if p.len() < TRACKPAD_HEADER {
            return Err(SpiHidError::Short);
        }
        let n = usize::from(p[TRACKPAD_COUNT]).min(MAX_SLOTS);
        if p.len() < TRACKPAD_HEADER + n * FINGER_LEN {
            return Err(SpiHidError::Short);
        }
        let fingers: Vec<Finger> = (0..n).map(|i| Finger::decode(&p[TRACKPAD_HEADER + i * FINGER_LEN..])).collect();
        let mut out = Vec::new();
        // Contacts that lifted: their slot's tracking id becomes -1.
        for slot in 0..MAX_SLOTS {
            if let Some(id) = self.slots[slot] {
                if !fingers.iter().any(|f| f.id == id) {
                    out.push(ev(EV_ABS, ABS_MT_SLOT, slot as i32));
                    out.push(ev(EV_ABS, ABS_MT_TRACKING_ID, -1));
                    self.slots[slot] = None;
                }
            }
        }
        for f in &fingers {
            let slot = match self.slots.iter().position(|s| *s == Some(f.id)) {
                Some(s) => s,
                None => {
                    let Some(s) = self.slots.iter().position(Option::is_none) else { continue };
                    self.slots[s] = Some(f.id);
                    out.push(ev(EV_ABS, ABS_MT_SLOT, s as i32));
                    out.push(ev(EV_ABS, ABS_MT_TRACKING_ID, i32::from(f.id)));
                    s
                }
            };
            if out.last().is_none_or(|e| e.code != ABS_MT_TRACKING_ID) {
                out.push(ev(EV_ABS, ABS_MT_SLOT, slot as i32));
            }
            out.push(ev(EV_ABS, ABS_MT_POSITION_X, i32::from(f.x)));
            out.push(ev(EV_ABS, ABS_MT_POSITION_Y, i32::from(f.y)));
            out.push(ev(EV_ABS, ABS_MT_TOUCH_MAJOR, i32::from(f.touch_major)));
            out.push(ev(EV_ABS, ABS_MT_ORIENTATION, i32::from(f.orientation)));
            out.push(ev(EV_ABS, ABS_MT_PRESSURE, i32::from(f.pressure)));
        }
        let touching = !fingers.is_empty();
        if touching != self.touching {
            out.push(ev(EV_KEY, BTN_TOUCH, i32::from(touching)));
            self.touching = touching;
        }
        let clicked = p[TRACKPAD_CLICKED] != 0;
        if clicked != self.clicked {
            out.push(ev(EV_KEY, BTN_LEFT, i32::from(clicked)));
            self.clicked = clicked;
        }
        if !out.is_empty() {
            out.push(ev(EV_SYN, SYN_REPORT, 0));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn kb(mods: u8, keys: &[u8], fn_key: bool) -> Vec<[u8; PACKET_LEN]> {
        let mut p = vec![1, mods, 0, 0, 0, 0, 0, 0, 0, u8::from(fn_key)];
        p[3..3 + keys.len()].copy_from_slice(keys);
        encode_packets(PACKET_READ, DEV_KEYBOARD, &Message { ty: MSG_KEYBOARD, device: DEV_KEYBOARD, id: 0, payload: p }.encode())
    }

    fn tp(clicked: bool, fingers: &[Finger]) -> Vec<[u8; PACKET_LEN]> {
        let mut p = vec![0u8; TRACKPAD_HEADER];
        p[TRACKPAD_CLICKED] = u8::from(clicked);
        p[TRACKPAD_COUNT] = fingers.len() as u8;
        for f in fingers {
            p.extend_from_slice(&f.encode());
        }
        encode_packets(PACKET_READ, DEV_TRACKPAD, &Message { ty: MSG_TRACKPAD, device: DEV_TRACKPAD, id: 3, payload: p }.encode())
    }

    fn run(hid: &mut SpiHid, packets: Vec<[u8; PACKET_LEN]>) -> Vec<(u16, u16, i32)> {
        packets.iter().flat_map(|p| hid.feed(p).unwrap()).map(|e| (e.event_type, e.code, e.value)).collect()
    }

    #[test]
    fn crc16_and_packet_framing() {
        assert_eq!(crc16(b"123456789"), 0xbb3d, "CRC-16/ARC check value");
        assert_eq!(crc16(&[]), 0);
        let msg = Message { ty: 0x0310, device: 1, id: 7, payload: (0..600u32).map(|i| i as u8).collect() };
        let packets = encode_packets(PACKET_READ, 1, &msg.encode());
        assert_eq!(packets.len(), 3, "614 bytes need three 246-byte packets");
        let mut hid = SpiHid::new();
        assert_eq!(hid.feed_packet(&packets[0]), Ok(None));
        assert_eq!(hid.feed_packet(&packets[1]), Ok(None));
        assert_eq!(hid.feed_packet(&packets[2]), Ok(Some(msg.clone())), "reassembled across packets");

        let mut bad = packets[0];
        bad[20] ^= 1;
        assert_eq!(hid.feed_packet(&bad), Err(SpiHidError::PacketCrc));
        assert_eq!(hid.feed_packet(&packets[1]), Err(SpiHidError::Framing), "a packet out of sequence is refused");
        for p in &packets {
            hid.feed_packet(p).unwrap();
        }
        let mut wire = msg.encode();
        wire[12] ^= 0x80;
        let p = encode_packets(PACKET_READ, 1, &wire);
        assert_eq!(hid.feed_packet(&p[0]).and(hid.feed_packet(&p[1])).and(hid.feed_packet(&p[2])), Err(SpiHidError::MessageCrc), "the payload CRC catches what the packet CRC cannot");
    }

    #[test]
    fn keyboard_reports_to_key_events() {
        let mut hid = SpiHid::new();
        // Shift + 'a'.
        assert_eq!(run(&mut hid, kb(0x02, &[0x04], false)), [(EV_KEY, 42, 1), (EV_KEY, 30, 1), (EV_SYN, 0, 0)]);
        assert_eq!(run(&mut hid, kb(0x02, &[0x04], false)), [], "the same state again is silent");
        // 'a' held, 'b' added, shift released.
        assert_eq!(run(&mut hid, kb(0x00, &[0x04, 0x05], false)), [(EV_KEY, 42, 0), (EV_KEY, 48, 1), (EV_SYN, 0, 0)]);
        // Fn + Up (arrow), 'a' and 'b' released.
        assert_eq!(run(&mut hid, kb(0x00, &[0x52], true)), [(EV_KEY, 30, 0), (EV_KEY, 48, 0), (EV_KEY, 103, 1), (EV_KEY, KEY_FN, 1), (EV_SYN, 0, 0)]);
        assert_eq!(run(&mut hid, kb(0x88, &[], false)), [(EV_KEY, 125, 1), (EV_KEY, 126, 1), (EV_KEY, 103, 0), (EV_KEY, KEY_FN, 0), (EV_SYN, 0, 0)], "both Cmd keys");
        assert_eq!([hid_to_evdev(0x1e), hid_to_evdev(0x27), hid_to_evdev(0x3a), hid_to_evdev(0x45), hid_to_evdev(0x2c)], [2, 11, 59, 88, 57], "1, 0, F1, F12, Space");
        assert_eq!(hid_to_evdev(0xe8), 0, "unknown usages give nothing");
    }

    #[test]
    fn trackpad_contacts_to_multitouch_events() {
        let mut hid = SpiHid::new();
        let a = Finger { id: 5, x: -1200, y: 3400, touch_major: 600, orientation: 16384, pressure: 40 };
        let b = Finger { id: 9, x: 2500, y: -800, touch_major: 500, orientation: 0, pressure: 25 };
        let mt = |slot: i32, f: &Finger| {
            vec![(EV_ABS, ABS_MT_POSITION_X, i32::from(f.x)), (EV_ABS, ABS_MT_POSITION_Y, i32::from(f.y)), (EV_ABS, ABS_MT_TOUCH_MAJOR, i32::from(f.touch_major)), (EV_ABS, ABS_MT_ORIENTATION, i32::from(f.orientation)), (EV_ABS, ABS_MT_PRESSURE, i32::from(f.pressure))]
                .into_iter()
                .map(move |e| (slot, e))
        };

        let got = run(&mut hid, tp(false, &[a]));
        let mut want = vec![(EV_ABS, ABS_MT_SLOT, 0), (EV_ABS, ABS_MT_TRACKING_ID, 5)];
        want.extend(mt(0, &a).map(|e| e.1));
        want.extend([(EV_KEY, BTN_TOUCH, 1), (EV_SYN, 0, 0)]);
        assert_eq!(got, want, "first contact: slot 0, its tracking id, position, touch down");

        let a2 = Finger { x: -1100, ..a };
        let got = run(&mut hid, tp(true, &[a2, b]));
        let mut want = vec![(EV_ABS, ABS_MT_SLOT, 0)];
        want.extend(mt(0, &a2).map(|e| e.1));
        want.extend([(EV_ABS, ABS_MT_SLOT, 1), (EV_ABS, ABS_MT_TRACKING_ID, 9)]);
        want.extend(mt(1, &b).map(|e| e.1));
        want.extend([(EV_KEY, BTN_LEFT, 1), (EV_SYN, 0, 0)]);
        assert_eq!(got, want, "second finger takes slot 1; the click is BTN_LEFT; signed coordinates survive");

        let got = run(&mut hid, tp(false, &[b]));
        assert_eq!(&got[..2], &[(EV_ABS, ABS_MT_SLOT, 0), (EV_ABS, ABS_MT_TRACKING_ID, -1)], "the lifted finger releases its slot");
        assert!(got.contains(&(EV_KEY, BTN_LEFT, 0)));
        let got = run(&mut hid, tp(false, &[]));
        assert_eq!(got, [(EV_ABS, ABS_MT_SLOT, 1), (EV_ABS, ABS_MT_TRACKING_ID, -1), (EV_KEY, BTN_TOUCH, 0), (EV_SYN, 0, 0)], "all fingers up");

        let short = encode_packets(PACKET_READ, DEV_TRACKPAD, &Message { ty: MSG_TRACKPAD, device: 2, id: 0, payload: vec![0; 10] }.encode());
        assert_eq!(hid.feed(&short[0]), Err(SpiHidError::Short));
    }
}
