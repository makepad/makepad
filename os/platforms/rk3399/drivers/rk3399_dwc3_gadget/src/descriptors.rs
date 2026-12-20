//! USB 2.0 chapter 9, HID 1.11, MIDIStreaming 1.0 and CDC PSTN ACM wire descriptors.
use crate::usb2::{GadgetProfile, Speed};
use alloc::{vec, vec::Vec};

pub const KEY_IN: u8 = 0x81;
pub const MOUSE_IN: u8 = 0x82;
pub const MIDI_OUT: u8 = 3;
pub const MIDI_IN: u8 = 0x83;
pub const SERIAL_IN: u8 = 0x82;
pub const SERIAL_OUT: u8 = 2;
pub const NOTIFY_IN: u8 = 0x81;

// HID short items. Both reports have no report ID.
#[rustfmt::skip]
pub const KEY_REPORT:&[u8]=&[
    0x05,1, 0x09,6, 0xa1,1, // Generic Desktop / Keyboard
    0x05,7, 0x19,0xe0, 0x29,0xe7, 0x15,0, 0x25,1, 0x75,1, 0x95,8, 0x81,2,
    0x95,1, 0x75,8, 0x81,1, // reserved
    0x05,8, 0x19,1, 0x29,5, 0x75,1, 0x95,5, 0x91,2, 0x95,3, 0x91,1,
    0x05,7, 0x19,0, 0x29,0x65, 0x15,0, 0x25,0x65, 0x75,8, 0x95,6, 0x81,0, 0xc0,
];
#[rustfmt::skip]
pub const MOUSE_REPORT:&[u8]=&[
    0x05,1, 0x09,2, 0xa1,1, 0x09,1, 0xa1,0,
    0x05,9, 0x19,1, 0x29,3, 0x15,0, 0x25,1, 0x75,1, 0x95,3, 0x81,2,
    0x75,5, 0x95,1, 0x81,1,
    0x05,1, 0x09,0x30, 0x09,0x31, 0x09,0x38, 0x15,0x81, 0x25,0x7f,
    0x75,8, 0x95,3, 0x81,6, 0xc0, 0xc0,
];

pub fn report(profile: GadgetProfile, interface: u16) -> Option<&'static [u8]> {
    if profile.keyboard() && interface == 0 {
        Some(KEY_REPORT)
    } else if profile.mouse() && interface == u16::from(profile.keyboard()) {
        Some(MOUSE_REPORT)
    } else {
        None
    }
}
fn class(p: GadgetProfile) -> [u8; 3] {
    if p.interfaces() > 1 {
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
fn hid(b: &mut Vec<u8>, n: u8, mouse: bool, speed: Speed) {
    let (proto, ep, size, r) = if mouse {
        (2, MOUSE_IN, 4, MOUSE_REPORT)
    } else {
        (1, KEY_IN, 8, KEY_REPORT)
    };
    interface(b, n, 1, 3, 1, proto);
    b.extend(hid_descriptor(r));
    endpoint(b, ep, 3, size, if speed == Speed::High { 4 } else { 1 }, false)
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
pub fn configuration(p: GadgetProfile, speed: Speed) -> Vec<u8> {
    let mut b = vec![9, 2, 0, 0, p.interfaces(), 1, 0, 0x80, 50];
    if p.keyboard() {
        hid(&mut b, 0, false, speed)
    }
    if p.mouse() {
        hid(&mut b, u8::from(p.keyboard()), true, speed)
    }
    if p.midi() {
        midi(&mut b, if p.keyboard() { 2 } else { 0 }, speed)
    }
    if p == GadgetProfile::CdcSerial {
        serial(&mut b, speed)
    }
    let total = (b.len() as u16).to_le_bytes();
    b[2..4].copy_from_slice(&total);
    b
}

pub fn for_each_endpoint(config: &[u8], mut f: impl FnMut(u8)) {
    use makepad_os_core::usb::{walk_config, ConfigItem};
    walk_config(config, |d| {
        if let ConfigItem::Endpoint(e) = d {
            f(e.address)
        }
    });
}
