//! USB 2.0 chapter 9, HID 1.11, Audio 1.0, MIDIStreaming 1.0 and CDC PSTN ACM wire descriptors.
use crate::usb2::{GadgetProfile, Hid, Speed};
use alloc::{format, string::String, vec, vec::Vec};

pub const KEY_IN: u8 = 0x81;
pub const MOUSE_IN: u8 = 0x82;
pub const GAMEPAD_IN: u8 = 0x81;
pub const MEDIA_IN: u8 = 0x81;
pub const MIDI_OUT: u8 = 3;
pub const MIDI_IN: u8 = 0x83;
pub const SERIAL_IN: u8 = 0x82;
pub const SERIAL_OUT: u8 = 2;
pub const NOTIFY_IN: u8 = 0x81;
pub const AUDIO_OUT: u8 = 1;
pub const AUDIO_STREAMING: u8 = 1;
/// The streaming interface's settings: 1 has 16-bit samples, 2 has 24-bit ones.
pub const AUDIO_SETTINGS: u8 = 2;
pub const AUDIO_RATES: [u32; 2] = [44_100, 48_000];
const AUDIO_UNIT: u8 = 2;
/// `wIndex` of the feature unit's requests, and the `wValue` of each control.
pub const AUDIO_UNIT_INDEX: u16 = (AUDIO_UNIT as u16) << 8;
pub const AUDIO_MUTE: u16 = 0x0100;
pub const AUDIO_VOLUME: u16 = 0x0200;
pub const AUDIO_RATE: u16 = 0x0100;
/// -60 dB in 1/256 dB.
pub const AUDIO_VOLUME_MIN: i16 = -60 * 256;

/// Development identifiers from the pid.codes private-testing range. A product
/// needs identifiers of its own.
pub const VENDOR: u16 = 0x1209;
pub fn product_id(p: GadgetProfile) -> u16 {
    1 + p as u16
}

// HID short items. Only the media deck numbers its reports.
#[rustfmt::skip]
pub const KEY_REPORT:&[u8]=&[
    0x05,1, 0x09,6, 0xa1,1, // Generic Desktop / Keyboard
    0x05,7, 0x19,0xe0, 0x29,0xe7, 0x15,0, 0x25,1, 0x75,1, 0x95,8, 0x81,2,
    0x95,1, 0x75,8, 0x81,1, // reserved
    0x05,8, 0x19,1, 0x29,5, 0x75,1, 0x95,5, 0x91,2, 0x95,3, 0x91,1,
    0x05,7, 0x19,0, 0x29,0x73, 0x15,0, 0x25,0x73, 0x75,8, 0x95,6, 0x81,0, 0xc0,
];
#[rustfmt::skip]
pub const MOUSE_REPORT:&[u8]=&[
    0x05,1, 0x09,2, 0xa1,1, 0x09,1, 0xa1,0,
    0x05,9, 0x19,1, 0x29,3, 0x15,0, 0x25,1, 0x75,1, 0x95,3, 0x81,2,
    0x75,5, 0x95,1, 0x81,1,
    0x05,1, 0x09,0x30, 0x09,0x31, 0x09,0x38, 0x15,0x81, 0x25,0x7f,
    0x75,8, 0x95,3, 0x81,6,
    0x05,12, 0x0a,0x38,2, 0x95,1, 0x81,6, 0xc0, 0xc0, // AC Pan
];
#[rustfmt::skip]
pub const GAMEPAD_REPORT:&[u8]=&[
    0x05,1, 0x09,5, 0xa1,1,
    0x05,9, 0x19,1, 0x29,16, 0x15,0, 0x25,1, 0x75,1, 0x95,16, 0x81,2,
    // Hat: 0..7 is 0..315 degrees, any other value the null state.
    0x05,1, 0x09,0x39, 0x25,7, 0x35,0, 0x46,0x3b,1, 0x65,0x14, 0x75,4, 0x95,1, 0x81,0x42,
    0x81,1, 0x65,0, 0x45,0,
    0x09,1, 0xa1,0, 0x09,0x30, 0x09,0x31, 0x09,0x33, 0x09,0x34,
    0x15,0x81, 0x25,0x7f, 0x75,8, 0x95,4, 0x81,2, 0xc0, 0xc0,
];
#[rustfmt::skip]
pub const MEDIA_REPORT:&[u8]=&[
    0x05,12, 0x09,1, 0xa1,1, 0x85,1,
    0x15,0, 0x26,0xff,3, 0x19,0, 0x2a,0xff,3, 0x75,16, 0x95,1, 0x81,0, 0xc0,
    0x05,1, 0x09,6, 0xa1,1, 0x85,2,
    0x05,7, 0x19,0xe0, 0x29,0xe7, 0x15,0, 0x25,1, 0x75,1, 0x95,8, 0x81,2,
    0x19,0, 0x29,0x73, 0x25,0x73, 0x75,8, 0x95,6, 0x81,0, 0xc0,
];

impl Hid {
    pub fn report(self) -> &'static [u8] {
        match self {
            Self::Keyboard => KEY_REPORT,
            Self::Mouse => MOUSE_REPORT,
            Self::Gamepad => GAMEPAD_REPORT,
            Self::Media => MEDIA_REPORT,
        }
    }
    pub fn endpoint(self) -> u8 {
        match self {
            Self::Keyboard => KEY_IN,
            Self::Mouse => MOUSE_IN,
            Self::Gamepad => GAMEPAD_IN,
            Self::Media => MEDIA_IN,
        }
    }
    /// The longest input report, which is also the endpoint's packet size.
    pub fn packet(self) -> u16 {
        match self {
            Self::Keyboard | Self::Media => 8,
            Self::Mouse => 5,
            Self::Gamepad => 7,
        }
    }
}
fn class(p: GadgetProfile) -> [u8; 3] {
    // Only functions grouped by an association descriptor name themselves so.
    if p.interfaces() > 1 && p != GadgetProfile::UsbAudio {
        [0xef, 2, 1]
    } else {
        [0, 0, 0]
    }
}
/// Supply the product's assigned identifiers at the integration boundary.
pub fn device(p: GadgetProfile, vendor: u16, product: u16) -> Vec<u8> {
    let [a, b, c] = class(p);
    let [vl, vh] = vendor.to_le_bytes();
    let [pl, ph] = product.to_le_bytes();
    vec![18, 1, 0, 2, a, b, c, 64, vl, vh, pl, ph, 0, 1, 1, 2, 3, 1]
}
pub fn qualifier(p: GadgetProfile) -> Vec<u8> {
    let [a, b, c] = class(p);
    vec![10, 6, 0, 2, a, b, c, 64, 1, 0]
}
pub fn string(p: GadgetProfile, index: u8, language: u16) -> Option<Vec<u8>> {
    if index == 0 {
        return Some(vec![4, 3, 9, 4]);
    }
    if language != 0x0409 {
        return None;
    }
    let s = match index {
        1 => "Makepad",
        2 => p.product(),
        3 => "DHO-USB-DBG",
        _ => return None,
    };
    let mut b = vec![0, 3];
    for unit in s.encode_utf16() {
        b.extend(unit.to_le_bytes())
    }
    b[0] = b.len() as u8;
    Some(b)
}
fn interface(b: &mut Vec<u8>, n: u8, eps: u8, class: u8, sub: u8, proto: u8) {
    b.extend([9, 4, n, 0, eps, class, sub, proto, 0])
}
fn endpoint(b: &mut Vec<u8>, address: u8, kind: u8, size: u16, interval: u8, midi: bool) {
    let [lo, hi] = size.to_le_bytes();
    b.extend([if midi { 9 } else { 7 }, 5, address, kind, lo, hi, interval]);
    if midi {
        b.extend([0, 0])
    }
}
pub fn hid_descriptor(report: &[u8]) -> [u8; 9] {
    let [lo, hi] = (report.len() as u16).to_le_bytes();
    [9, 0x21, 0x11, 1, 0, 1, 0x22, lo, hi]
}
fn hid(b: &mut Vec<u8>, n: u8, hid: Hid, speed: Speed) {
    let (sub, proto) = match hid {
        Hid::Keyboard => (1, 1),
        Hid::Mouse => (1, 2),
        Hid::Gamepad | Hid::Media => (0, 0),
    };
    interface(b, n, 1, 3, sub, proto);
    b.extend(hid_descriptor(hid.report()));
    endpoint(b, hid.endpoint(), 3, hid.packet(), if speed == Speed::High { 4 } else { 1 }, false)
}
fn midi(b: &mut Vec<u8>, n: u8, speed: Speed) {
    b.extend([8, 11, n, 2, 1, 1, 0, 0]);
    interface(b, n, 0, 1, 1, 0);
    b.extend([9, 0x24, 1, 0, 1, 9, 0, 1, n + 1]);
    interface(b, n + 1, 2, 1, 3, 0);
    // MIDI 1.0 section 6.1.2: header plus the four jack descriptors.
    b.extend([7, 0x24, 1, 0, 1, 37, 0]);
    b.extend([6, 0x24, 2, 1, 1, 0, 6, 0x24, 2, 2, 2, 0]);
    b.extend([9, 0x24, 3, 1, 3, 1, 2, 1, 0, 9, 0x24, 3, 2, 4, 1, 1, 1, 0]);
    for (ep, jack) in [(MIDI_OUT, 1), (MIDI_IN, 3)] {
        endpoint(b, ep, 2, speed.bulk(), 0, true);
        b.extend([5, 0x25, 1, 1, jack])
    }
}
fn serial(b: &mut Vec<u8>, speed: Speed) {
    b.extend([8, 11, 0, 2, 2, 2, 0, 0]);
    interface(b, 0, 1, 2, 2, 0);
    b.extend([
        5, 0x24, 0, 0x20, 1, 5, 0x24, 1, 0, 1, 4, 0x24, 2, 6, 5, 0x24, 6, 0, 1,
    ]);
    endpoint(
        b,
        NOTIFY_IN,
        3,
        16,
        if speed == Speed::High { 7 } else { 8 },
        false,
    );
    interface(b, 1, 2, 10, 0, 0);
    for ep in [SERIAL_OUT, SERIAL_IN] {
        endpoint(b, ep, 2, speed.bulk(), 0, false)
    }
}
/// Audio 1.0: every desktop system has its driver. The host's clock paces the samples, so the
/// endpoint is adaptive and needs no feedback.
fn audio(b: &mut Vec<u8>, speed: Speed) {
    interface(b, 0, 0, 1, 1, 0);
    b.extend([9, 0x24, 1, 0, 1, 40, 0, 1, AUDIO_STREAMING]);
    b.extend([12, 0x24, 2, 1, 1, 1, 0, 2, 3, 0, 0, 0]); // the host's stream, left and right
    b.extend([10, 0x24, 6, AUDIO_UNIT, 1, 1, 3, 0, 0, 0]); // master mute and volume
    b.extend([9, 0x24, 3, 3, 1, 3, 0, AUDIO_UNIT, 0]); // a speaker
    interface(b, AUDIO_STREAMING, 0, 1, 2, 0);
    for setting in 1..=AUDIO_SETTINGS {
        let bytes = 1 + setting;
        b.extend([9, 4, AUDIO_STREAMING, setting, 1, 1, 2, 0, 0]);
        b.extend([7, 0x24, 1, 1, 1, 1, 0]); // PCM from terminal 1
        b.extend([8 + 3 * AUDIO_RATES.len() as u8, 0x24, 2, 1, 2, bytes, 8 * bytes, AUDIO_RATES.len() as u8]);
        for rate in AUDIO_RATES {
            b.extend(&rate.to_le_bytes()[..3])
        }
        // A millisecond of samples and one more, for a host whose clock runs fast.
        let [lo, hi] = (49 * 2 * u16::from(bytes)).to_le_bytes();
        b.extend([9, 5, AUDIO_OUT, 9, lo, hi, if speed == Speed::High { 4 } else { 1 }, 0, 0]);
        b.extend([7, 0x25, 1, 1, 0, 0, 0]);
    }
}
/// A configuration of only the interface settings `wanted`, whole descriptors as they are.
pub fn settings_of(config: &[u8], wanted: impl Fn(u8, u8) -> bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(config.len());
    let mut keep = true;
    let mut rest = config;
    while let [len, kind, ..] = *rest {
        let len = usize::from(len);
        if len < 2 || len > rest.len() {
            break;
        }
        let (desc, tail) = rest.split_at(len);
        rest = tail;
        if let (4, &[_, _, number, setting, ..]) = (kind, desc) {
            keep = wanted(number, setting)
        }
        if keep {
            b.extend_from_slice(desc)
        }
    }
    let total = (b.len() as u16).to_le_bytes();
    if let Some(field) = b.get_mut(2..4) {
        field.copy_from_slice(&total)
    }
    b
}
pub fn configuration(p: GadgetProfile, speed: Speed) -> Vec<u8> {
    let mut b = vec![9, 2, 0, 0, p.interfaces(), 1, 0, 0xc0, 1]; // self-powered
    for n in 0..p.interfaces() {
        if let Some(function) = p.hid(n.into()) {
            hid(&mut b, n, function, speed)
        }
    }
    if p.midi() {
        midi(&mut b, if p.keyboard() { 2 } else { 0 }, speed)
    }
    if p == GadgetProfile::CdcSerial {
        serial(&mut b, speed)
    }
    if p == GadgetProfile::UsbAudio {
        audio(&mut b, speed)
    }
    let total = (b.len() as u16).to_le_bytes();
    b[2..4].copy_from_slice(&total);
    b
}

/// One line per interface and endpoint, as a bus debugger shows them.
pub fn outline(p: GadgetProfile, speed: Speed) -> Vec<String> {
    use makepad_os_core::usb::{walk_config, ConfigItem};
    let mut lines = Vec::new();
    walk_config(&configuration(p, speed), |item| match item {
        ConfigItem::Interface(i) => {
            let name = match (i.class, i.subclass, p.hid(i.number.into())) {
                (_, _, Some(Hid::Keyboard)) => "HID keyboard",
                (_, _, Some(Hid::Mouse)) => "HID pointer",
                (_, _, Some(Hid::Gamepad)) => "HID gamepad",
                (_, _, Some(Hid::Media)) => "HID media keys",
                (1, 1, _) => "Audio control",
                (1, 2, _) if i.alt == 0 => "Audio off",
                (1, 2, _) if i.alt == 1 => "Audio 16-bit",
                (1, 2, _) => "Audio 24-bit",
                (1, 3, _) => "MIDI streaming",
                (2, ..) => "CDC ACM control",
                (10, ..) => "CDC data",
                _ => "Interface",
            };
            lines.push(format!("IF{} {name}", i.number));
        }
        ConfigItem::Endpoint(e) => lines.push(format!(
            "  EP{:02X} {} {} {}B",
            e.address,
            if e.address & 0x80 != 0 { "IN" } else { "OUT" },
            match e.attributes & 3 {
                1 => "isochronous",
                2 => "bulk",
                _ => "interrupt",
            },
            e.max_packet
        )),
        _ => {}
    });
    lines
}
