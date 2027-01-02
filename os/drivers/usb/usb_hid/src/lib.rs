//! USB HID report and boot protocol drivers, one instance per HID interface.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod fanatec;
pub mod mapper;
pub mod moza_ab9;
pub mod pid_ffb;
pub mod report_desc;

use alloc::{vec, vec::Vec};
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::{self, ConfigItem, EndpointDesc, KbdState, SetupPacket, SsEpCompanionDesc},
    virtio::VirtioInputEvent,
};
#[cfg(feature = "apple-magic")]
use makepad_os_core::touchpad_gesture::TouchpadGestureEngine;
#[cfg(feature = "apple-magic")]
use makepad_os_apple_core::apple_magic::{
    for_each_trackpad_frame, identify_apple_magic, AppleMagicKeyboard, AppleMagicModel, FnMode, MagicBattery, MAGIC_TRACKPAD_CONFIG,
    APPLE_USB_VID, MAGIC_CONTACT_LEN, MAGIC_MAX_CONTACTS, MAGIC_TP2_USB_MT_ENABLE,
};
use mapper::HidMapper;
use report_desc::{FieldKind, MAX_DESC_BYTES, MAX_REPORT_BITS};

enum Protocol {
    Report(HidMapper),
    Keyboard(KbdState),
    Mouse(u8),
    #[cfg(feature = "apple-magic")]
    /// An Apple Magic Trackpad's multitouch interface, switched to its multitouch reports.
    AppleMagicTrackpad(TouchpadGestureEngine),
    #[cfg(feature = "apple-magic")]
    /// An Apple Magic Keyboard whose report descriptor could not be read.
    AppleMagicKeyboard(AppleMagicKeyboard),
}

/// The longest wired multitouch report: the 12-byte header and 16 contacts.
#[cfg(feature = "apple-magic")]
const MAGIC_USB_REPORT_MAX: usize = 12 + MAGIC_MAX_CONTACTS * MAGIC_CONTACT_LEN;
/// How often a coasting scroll moves, and how much time one `poll` stands for without a clock.
const MOMENTUM_TICK_MS: u32 = 8;

pub struct UsbHidDriver {
    interface: u8,
    input: u8,
    output: Option<u8>,
    protocol: Protocol,
    buf: Vec<u8>,
    /// What came of a report longer than one packet.
    filled: usize,
    /// The longest input report; a packet of it is `packet` bytes.
    report_len: usize,
    packet: usize,
    /// No read stays armed: each poll is a timed read of its own.
    timed: bool,
    /// The time of the last `poll_at` (or `poll`'s estimate), and of the last coasting step.
    now_ms: u32,
    #[cfg(feature = "apple-magic")]
    coast_ms: u32,
}

type Endpoint = (EndpointDesc, Option<SsEpCompanionDesc>);

// A Resolution Multiplier feature applies to axes in its logical collection. Read the
// complete feature first, since other controls may share the same report byte.
fn configure_wheels(
    mapper: &mut HidMapper,
    cap: &mut dyn UsbDeviceCap,
    interface: u8,
    ms: u32,
) -> Result<(), UsbError> {
    let map = mapper.map();
    let mut multipliers = [1; 2];
    for layout in &map.layouts {
        let controls = || {
            map.fields
                .iter()
                .filter(|f| f.kind == FieldKind::Feature && f.report_id == layout.id && f.flags & 3 == 2)
                .flat_map(|f| {
                    (0..f.count).filter_map(move |j| {
                        (map.usage(f, usize::from(j), true) == Some(0x10048)
                            && f.logical_max > f.logical_min
                            && f.logical_min >= 0
                            && f.physical_max > 0
                            && (i64::from(f.logical_max) < 1_i64 << f.bit_size))
                            .then_some((f, f.bit_offset + j * u16::from(f.bit_size)))
                    })
                })
        };
        if controls().next().is_none() {
            continue;
        }
        let prefix = usize::from(map.uses_report_ids);
        let len = usize::from(layout.bits[FieldKind::Feature as usize].div_ceil(8)) + prefix;
        let mut original = vec![0; len];
        let get = SetupPacket::class_interface_in(1, 0x0300 | u16::from(layout.id), interface.into(), len as u16);
        match cap.control_transfer(get, &mut original, ms) {
            Err(UsbError::Disconnected) => return Err(UsbError::Disconnected),
            Ok(n) if n == len && (prefix == 0 || original.first() == Some(&layout.id)) => {}
            _ => continue, // The optional feature is unavailable. Standard wheel reports still work.
        }
        let mut requested = original.clone();
        for (f, offset) in controls() {
            for bit in 0..f.bit_size {
                let pos = usize::from(offset) + usize::from(bit);
                let dst = &mut requested[prefix + pos / 8];
                let mask = 1 << (pos % 8);
                if (f.logical_max >> bit) & 1 != 0 {
                    *dst |= mask;
                } else {
                    *dst &= !mask;
                }
            }
        }
        let effective = if requested != original {
            let set = SetupPacket::hid_set_report(interface, 3, layout.id, len as u16);
            match cap.control_transfer(set, &mut requested, ms) {
                Err(UsbError::Disconnected) => return Err(UsbError::Disconnected),
                Ok(n) if n == len => &requested,
                _ => &original,
            }
        } else {
            &original
        };
        for (f, offset) in controls() {
            let Some(v) = report_desc::extract_bits(&effective[prefix..], offset, f.bit_size, false) else {
                continue;
            };
            let denominator = i64::from(f.logical_max) - i64::from(f.logical_min);
            let numerator = i64::from(v.clamp(f.logical_min, f.logical_max)) - i64::from(f.logical_min);
            let physical = i64::from(f.physical_min)
                + numerator * (i64::from(f.physical_max) - i64::from(f.physical_min)) / denominator;
            let scope =
                map.ancestors(f.collection_idx).find(|&i| matches!(map.collections[usize::from(i)].kind, 1 | 2));
            for axis in map.fields.iter().filter(|a| {
                a.kind == FieldKind::Input
                    && a.flags & 3 == 2
                    && scope.is_none_or(|s| map.ancestors(a.collection_idx).any(|i| i == s))
            }) {
                for j in 0..axis.count {
                    let index = match map.usage(axis, usize::from(j), true) {
                        Some(0x10038) => 0,
                        Some(0xc0238) => 1,
                        _ => continue,
                    };
                    multipliers[index] = physical.clamp(1, u16::MAX.into()) as u16;
                }
            }
        }
    }
    for (i, m) in multipliers.into_iter().enumerate() {
        mapper.set_wheel_multiplier(i == 1, m);
    }
    Ok(())
}

/// Probe an interface on attach. The capability is borrowed only during USB operations.
pub fn driver_probe(
    cap: &mut dyn UsbDeviceCap,
    number: u8,
    alt: u8,
    timeout_ms: u32,
) -> Result<UsbHidDriver, UsbError> {
    let mut interface = None;
    let mut active = false;
    let mut input: Option<Endpoint> = None;
    let mut output: Option<Endpoint> = None;
    let mut previous = None;
    let mut report_len = None;
    usb::walk_config(cap.config_desc(), |item| {
        let last = previous.take();
        match item {
            ConfigItem::Interface(i) => {
                active = i.number == number && i.alt == alt && i.class == usb::CLASS_HID;
                if active {
                    interface = Some(i);
                }
            }
            ConfigItem::Endpoint(ep)
                if active && ep.ep_num() != 0 && ep.address & 0x70 == 0 && ep.max_packet_size() != 0 =>
            {
                if ep.is_interrupt_in() && input.is_none() {
                    input = Some((ep, None));
                    previous = Some(true);
                }
                if ep.is_interrupt_out() && output.is_none() {
                    output = Some((ep, None));
                    previous = Some(false);
                }
            }
            ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } if active => {
                let endpoint = match last {
                    Some(true) => input.as_mut(),
                    Some(false) => output.as_mut(),
                    None => None,
                };
                if let Some(ep) = endpoint {
                    ep.1 = usb::parse_ss_ep_companion(body);
                }
            }
            ConfigItem::Other { kind: usb::DESC_HID, body } if active => {
                if let [_, _, _, _, _, count, entries @ ..] = body {
                    for d in entries.chunks_exact(3).take(usize::from(*count)) {
                        if d[0] == usb::DESC_HID_REPORT {
                            report_len = Some(u16::from_le_bytes([d[1], d[2]]));
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    });
    let iface = interface.ok_or(UsbError::InvalidArg)?;
    let input = input.ok_or(UsbError::InvalidArg)?;
    if alt != 0 {
        cap.set_interface(number, alt)?;
    } else if let Some(out) = output {
        cap.configure_endpoints(&[input, out])?;
    } else {
        cap.configure_endpoints(&[input])?;
    }
    let driver = |protocol, len: usize| UsbHidDriver {
        interface: number,
        input: input.0.address,
        output: output.map(|e| e.0.address),
        protocol,
        // An armed read needs room for a whole packet wherever in the report it starts.
        buf: vec![0; len.next_multiple_of(input.0.max_packet_size().into()).max(input.0.max_packet_size().into())],
        filled: 0,
        report_len: len,
        packet: input.0.max_packet_size().into(),
        timed: true,
        now_ms: 0,
        #[cfg(feature = "apple-magic")]
        coast_ms: 0,
    };
    #[cfg(feature = "apple-magic")]
    let apple: Option<AppleMagicModel> = {
        let desc = cap.device_desc();
        if desc.vendor == APPLE_USB_VID { identify_apple_magic(desc.vendor, desc.product) } else { None }
    };
    // A Magic Trackpad's multitouch interface (the one beside its boot mouse) sends contacts
    // only once Feature report 2 says so. When that fails the interface gets the generic path.
    #[cfg(feature = "apple-magic")]
    if apple.is_some_and(|m| m.is_trackpad()) && !iface.is_boot_hid() {
        let mut enable = MAGIC_TP2_USB_MT_ENABLE;
        let set = SetupPacket::hid_set_report(number, 3, enable[0], enable.len() as u16);
        match cap.control_transfer(set, &mut enable, timeout_ms) {
            Err(UsbError::Disconnected) => return Err(UsbError::Disconnected),
            Ok(n) if n == enable.len() => {
                let engine = TouchpadGestureEngine::new(MAGIC_TRACKPAD_CONFIG);
                return Ok(driver(Protocol::AppleMagicTrackpad(engine), MAGIC_USB_REPORT_MAX));
            }
            _ => {}
        }
    }
    let read_map = |cap: &mut dyn UsbDeviceCap| {
        let len = report_len.filter(|&n| n > 0 && usize::from(n) <= MAX_DESC_BYTES).ok_or(UsbError::InvalidArg)?;
        let mut bytes = vec![0; usize::from(len)];
        let n = UsbDeviceCap::control_transfer(
            cap,
            SetupPacket::hid_get_report_descriptor(number, len),
            &mut bytes,
            timeout_ms,
        )?;
        if n != bytes.len() {
            return Err(UsbError::Io);
        }
        let map = report_desc::parse_report_descriptor(&bytes).map_err(|_| UsbError::InvalidArg)?;
        if !map.fields.iter().any(|f| f.kind == FieldKind::Input && f.flags & 1 == 0) {
            return Err(UsbError::InvalidArg);
        }
        Ok(map)
    };
    let (protocol, len) = match read_map(cap) {
        Ok(map) => {
            if iface.is_boot_hid() {
                cap.control_transfer(SetupPacket::hid_set_protocol(number, 1), &mut [], timeout_ms)?;
            }
            let len = usize::from(map.max_input_bytes);
            let mut mapper = HidMapper::new(map);
            configure_wheels(&mut mapper, cap, number, timeout_ms)?;
            (Protocol::Report(mapper), len)
        }
        Err(UsbError::Disconnected) => return Err(UsbError::Disconnected),
        // A Magic Keyboard stays in the report protocol: its own reports carry Fn and media.
        #[cfg(feature = "apple-magic")]
        Err(_) if apple.is_some_and(|m| !m.is_trackpad()) => {
            let kind = apple.map(|m| m.kind).ok_or(UsbError::InvalidArg)?;
            (Protocol::AppleMagicKeyboard(AppleMagicKeyboard::new(kind, FnMode::MediaDefault)), 16)
        }
        Err(_) if iface.is_boot_hid() => {
            cap.control_transfer(SetupPacket::hid_set_protocol(number, 0), &mut [], timeout_ms)?;
            if iface.protocol == usb::HID_PROTOCOL_KEYBOARD {
                (Protocol::Keyboard(KbdState::new()), 8)
            } else {
                (Protocol::Mouse(0), 3)
            }
        }
        Err(e) => return Err(e),
    };
    Ok(driver(protocol, len))
}

impl UsbHidDriver {
    pub fn mapper(&self) -> Option<&HidMapper> {
        match &self.protocol {
            Protocol::Report(m) => Some(m),
            _ => None,
        }
    }
    /// The trackpad's gesture state (last frame, settings), when this is a Magic Trackpad.
    #[cfg(feature = "apple-magic")]
    pub fn touchpad(&self) -> Option<&TouchpadGestureEngine> {
        match &self.protocol {
            Protocol::AppleMagicTrackpad(e) => Some(e),
            _ => None,
        }
    }
    #[cfg(feature = "apple-magic")]
    pub fn touchpad_mut(&mut self) -> Option<&mut TouchpadGestureEngine> {
        match &mut self.protocol {
            Protocol::AppleMagicTrackpad(e) => Some(e),
            _ => None,
        }
    }
    /// A Magic Keyboard's last battery report (on the fallback decoder).
    #[cfg(feature = "apple-magic")]
    pub fn battery(&self) -> Option<MagicBattery> {
        match &self.protocol {
            Protocol::AppleMagicKeyboard(k) => Some(k.battery()),
            _ => None,
        }
    }
    /// One coasting step of a trackpad's two-finger scroll after lift; `true` while it coasts.
    #[cfg(feature = "apple-magic")]
    pub fn tick_momentum(&mut self, dt_ms: u32, out: &mut impl FnMut(VirtioInputEvent)) -> bool {
        match &mut self.protocol {
            Protocol::AppleMagicTrackpad(e) => e.tick_momentum(dt_ms, out),
            _ => false,
        }
    }
    /// The driver needs `poll_at` on a timer: its reads are timed ones, or a scroll coasts.
    /// Otherwise a read stays armed, and `poll_at` has nothing to do until it completes.
    pub fn needs_polling(&self) -> bool {
        #[cfg(feature = "apple-magic")]
        if self.touchpad().is_some_and(TouchpadGestureEngine::momentum_active) {
            return true;
        }
        self.timed
    }
    /// The next whole report's length in `buf`; `None` while there is none.
    fn read_report(&mut self, cap: &mut dyn UsbDeviceCap, timeout_ms: u32) -> Result<Option<usize>, UsbError> {
        let polled = cap.poll_interrupt_in(self.input, &mut self.buf[self.filled..]);
        self.timed = matches!(polled, Err(UsbError::PermissionDenied | UsbError::InvalidArg));
        if self.timed {
            return cap.interrupt_in(self.input, &mut self.buf, timeout_ms).map(Some);
        }
        let n = match polled {
            Ok(Some(n)) => n,
            Ok(None) => return Ok(None),
            Err(e) => {
                self.filled = 0;
                return Err(e);
            }
        };
        self.filled += n;
        // A short packet ends the report, and so does its full length.
        if n == self.packet && self.filled < self.expected_len() {
            return Ok(None);
        }
        Ok(Some(core::mem::take(&mut self.filled)))
    }
    /// The length of the report that starts `buf`; the longest one's where its id does not say.
    fn expected_len(&self) -> usize {
        self.mapper()
            .map(HidMapper::map)
            .filter(|map| map.uses_report_ids)
            .and_then(|map| map.layouts.iter().find(|l| l.id == self.buf[0]))
            .map_or(self.report_len, |l| 1 + usize::from(l.bits[FieldKind::Input as usize].div_ceil(8)))
    }
    /// `poll_at` for callers without a clock: each call stands for 8 ms.
    pub fn poll(
        &mut self,
        cap: &mut dyn UsbDeviceCap,
        timeout_ms: u32,
        out: &mut impl FnMut(VirtioInputEvent),
    ) -> Result<(), UsbError> {
        let now_ms = self.now_ms.wrapping_add(MOMENTUM_TICK_MS);
        self.poll_at(cap, timeout_ms, now_ms, out)
    }
    /// At most one input report at monotonic time `now_ms`, which times trackpad taps and clicks
    /// and moves a coasting scroll (every 8 ms or more, also when no report comes). `timeout_ms`
    /// is for a host that cannot keep a read armed.
    pub fn poll_at(
        &mut self,
        cap: &mut dyn UsbDeviceCap,
        timeout_ms: u32,
        now_ms: u32,
        out: &mut impl FnMut(VirtioInputEvent),
    ) -> Result<(), UsbError> {
        self.now_ms = now_ms;
        #[cfg(feature = "apple-magic")]
        if let Protocol::AppleMagicTrackpad(e) = &mut self.protocol {
            let since = now_ms.wrapping_sub(self.coast_ms);
            if e.momentum_active() && since >= MOMENTUM_TICK_MS {
                e.tick_momentum(since, out);
                self.coast_ms = now_ms;
            }
        }
        if !cap.is_connected() {
            self.release_all(out);
            return Err(UsbError::Disconnected);
        }
        let n = match self.read_report(cap, timeout_ms) {
            Err(UsbError::Disconnected) => {
                self.release_all(out);
                return Err(UsbError::Disconnected);
            }
            other => match other? {
                Some(n) => n,
                None => return Ok(()),
            },
        };
        let report = self.buf.get(..n).ok_or(UsbError::Overflow)?;
        match &mut self.protocol {
            Protocol::Report(m) => {
                if !m.report(report, out) {
                    return Err(UsbError::InvalidArg);
                }
            }
            Protocol::Keyboard(k) => k.report(report, out),
            Protocol::Mouse(b) => usb::mouse_report(b, report, out),
            #[cfg(feature = "apple-magic")]
            Protocol::AppleMagicTrackpad(e) => {
                for_each_trackpad_frame(report, &mut |f| e.process_frame(&f.into(), now_ms, out));
                self.coast_ms = now_ms;
            }
            #[cfg(feature = "apple-magic")]
            Protocol::AppleMagicKeyboard(k) => {
                k.report(report, out);
            }
        }
        Ok(())
    }
    pub fn release_all(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        match &mut self.protocol {
            Protocol::Report(m) => m.release_all(out),
            Protocol::Keyboard(k) => k.release_all(out),
            Protocol::Mouse(b) => usb::mouse_release_all(b, out),
            #[cfg(feature = "apple-magic")]
            Protocol::AppleMagicTrackpad(e) => e.release_all(out),
            #[cfg(feature = "apple-magic")]
            Protocol::AppleMagicKeyboard(k) => k.release_all(out),
        }
    }
    pub fn set_leds(
        &self,
        cap: &mut dyn UsbDeviceCap,
        num: bool,
        caps: bool,
        scroll: bool,
        timeout_ms: u32,
    ) -> Result<(), UsbError> {
        let mut buf = [0; MAX_REPORT_BITS as usize / 8 + 1];
        let (id, len) = match &self.protocol {
            Protocol::Keyboard(_) => {
                buf[0] = u8::from(num) | (u8::from(caps) << 1) | (u8::from(scroll) << 2);
                (0, 1)
            }
            Protocol::Report(m) => {
                (m.led_report_id().ok_or(UsbError::InvalidArg)?, m.build_kbd_led_report(num, caps, scroll, &mut buf))
            }
            _ => return Err(UsbError::InvalidArg),
        };
        if let Some(ep) = self.output {
            match cap.interrupt_out(ep, &buf[..len], timeout_ms) {
                Ok(n) if n == len => return Ok(()),
                Ok(_) => return Err(UsbError::Io),
                Err(UsbError::Stall | UsbError::PermissionDenied) => {}
                Err(e) => return Err(e),
            }
        }
        let setup = SetupPacket::hid_set_report(self.interface, 2, id, len as u16);
        if cap.control_transfer(setup, &mut buf[..len], timeout_ms)? != len {
            return Err(UsbError::Io);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{
        usb::{DeviceDesc, UsbSpeed},
        virtio::{EV_KEY, EV_SYN},
    };

    // Report 1: modifiers + 232-key NKRO. Report 2: LEDs preceded by two padding bits.
    #[rustfmt::skip]
    pub(crate) const NKRO:&[u8]=&[
        5,1,9,6,0xa1,1,0x85,1,5,7,0x19,0xe0,0x29,0xe7,0x15,0,0x25,1,0x75,1,0x95,8,0x81,2,
        0x19,0,0x29,231,0x95,232,0x81,2,0x85,2,0x95,2,0x91,1,5,8,0x19,1,0x29,3,0x95,3,0x91,2,0xc0,
    ];
    #[rustfmt::skip]
    pub(crate) const MOUSE:&[u8]=&[
        5,1,9,2,0xa1,1,9,1,0xa1,0,5,9,0x19,1,0x29,5,0x15,0,0x25,1,0x75,1,0x95,5,0x81,2,
        0x75,3,0x95,1,0x81,1,5,1,9,0x30,9,0x31,0x16,0,0x80,0x26,0xff,0x7f,0x75,16,0x95,2,0x81,6,
        0xa4,9,0x48,0x15,0,0x25,1,0x35,1,0x45,4,0x75,2,0x95,1,0xb1,2,0xb4,
        9,0x38,0x15,0x81,0x25,127,0x75,8,0x95,1,0x81,6,5,12,0x0a,0x38,2,0x81,6,0xc0,0xc0,
    ];
    pub(crate) fn touch() -> Vec<u8> {
        let mut d = vec![5, 13, 9, 4, 0xa1, 1, 0x85, 7];
        #[rustfmt::skip]
        let finger=&[5,13,9,0x22,0xa1,2,9,0x42,0x15,0,0x25,1,0x75,1,0x95,1,0x81,2,
            0x75,7,0x81,1,9,0x51,0x25,127,0x75,8,0x81,2,
            5,1,9,0x30,9,0x31,0x26,0xff,0x0f,0x75,16,0x95,2,0x81,2,0xc0];
        d.extend(finger);
        d.extend(finger);
        d.push(0xc0);
        d
    }
    #[rustfmt::skip]
    pub(crate) const PAD:&[u8]=&[
        5,1,9,5,0xa1,1,9,0x30,9,0x31,9,0x33,9,0x34,0x15,0,0x25,255,0x75,8,0x95,4,0x81,2,
        9,0x32,9,0x35,0x95,2,0x81,2,9,0x39,0x25,7,0x75,4,0x95,1,0x81,0x42,
        5,9,0x19,1,0x29,12,0x25,1,0x75,1,0x95,12,0x81,2,0xc0,
    ];
    #[rustfmt::skip]
    pub(crate) const MEDIA:&[u8]=&[
        5,12,9,1,0xa1,1,0x15,0,0x25,1,9,0xe2,9,0xe9,9,0xea,9,0xcd,9,0xb5,9,0xb6,9,0xb7,
        0x75,1,0x95,7,0x81,2,0xc0,
    ];

    /// A host that keeps one read armed: `packets` are what the device sends.
    #[derive(Default)]
    struct Armed {
        config: Vec<u8>,
        descriptor: Vec<u8>,
        packets: Vec<Vec<u8>>,
        timed_reads: usize,
    }
    impl UsbDeviceCap for Armed {
        fn config_desc(&self) -> &[u8] {
            &self.config
        }
        fn device_desc(&self) -> DeviceDesc {
            GENERIC
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::Full
        }
        fn configure_endpoints(&mut self, _: &[Endpoint]) -> Result<(), UsbError> {
            Ok(())
        }
        fn control_transfer(&mut self, s: SetupPacket, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            if (s.request_type, s.request) == (0x81, 6) {
                if self.descriptor.is_empty() {
                    return Err(UsbError::Stall);
                }
                d.copy_from_slice(&self.descriptor);
            }
            Ok(d.len())
        }
        fn poll_interrupt_in(&mut self, ep: u8, d: &mut [u8]) -> Result<Option<usize>, UsbError> {
            assert_eq!(ep, 0x81);
            let packet = usize::from(self.config[31]);
            assert!(d.len() >= packet, "room for a whole packet");
            if self.packets.is_empty() {
                return Ok(None);
            }
            let p = self.packets.remove(0);
            d[..p.len()].copy_from_slice(&p);
            Ok(Some(p.len()))
        }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            self.timed_reads += 1;
            Err(UsbError::Timeout)
        }
        fn bulk_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            unreachable!()
        }
        fn bulk_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> {
            unreachable!()
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            unreachable!()
        }
    }

    #[test]
    fn an_armed_read_needs_no_timer_and_joins_the_packets_of_a_long_report() {
        #[rustfmt::skip]
        let config = |packet, len| vec![9,2,34,0,1,1,0,0x80,50, 9,4,2,0,1,3,1,1,0, 9,0x21,0x11,1,0,1,0x22,len,0, 7,5,0x81,3,packet,0,1];
        let key = |code, v| VirtioInputEvent::new(EV_KEY, code, v);
        let syn = VirtioInputEvent::new(EV_SYN, 0, 0);
        let mut events = vec![];
        let mut cap = Armed { config: config(8, 1), ..Default::default() };
        let mut d = driver_probe(&mut cap, 2, 0, 50).unwrap();
        assert!(d.needs_polling(), "nothing is armed yet");
        for now in 0..3 {
            d.poll_at(&mut cap, 1, now, &mut |e| events.push(e)).unwrap();
            assert!(!d.needs_polling(), "the armed read waits by itself");
        }
        assert!(events.is_empty());
        // The key goes down, is held (the keyboard says nothing), and comes up.
        cap.packets = vec![vec![0, 0, 4, 0, 0, 0, 0, 0]];
        d.poll_at(&mut cap, 1, 3, &mut |e| events.push(e)).unwrap();
        assert!(!d.needs_polling(), "a held key needs no timer here");
        cap.packets = vec![vec![0; 8]];
        d.poll_at(&mut cap, 1, 900, &mut |e| events.push(e)).unwrap();
        assert_eq!(events, [key(30, 1), syn, key(30, 0), syn]);

        // The mouse's 7-byte report over 4-byte packets.
        events.clear();
        let mut cap = Armed { config: config(4, MOUSE.len() as u8), descriptor: MOUSE.to_vec(), ..Default::default() };
        let mut d = driver_probe(&mut cap, 2, 0, 50).unwrap();
        cap.packets = vec![vec![0; 4], vec![0, 1, 0]];
        d.poll_at(&mut cap, 1, 0, &mut |e| events.push(e)).unwrap();
        assert!(events.is_empty(), "half a report");
        d.poll_at(&mut cap, 1, 1, &mut |e| events.push(e)).unwrap();
        assert_eq!(events, [VirtioInputEvent::new(makepad_os_core::virtio::EV_REL, 11, 30), syn]);
        assert_eq!(cap.timed_reads, 0);
    }

    struct Device {
        config: Vec<u8>,
        descriptor: Result<Vec<u8>, UsbError>,
        protocol: Vec<u16>,
        input: Vec<u8>,
        leds: Vec<u8>,
        connected: bool,
        desc: DeviceDesc,
        features: Vec<(u16, Vec<u8>)>,
    }
    const GENERIC: DeviceDesc =
        DeviceDesc { usb_bcd: 0x200, class: 0, max_packet0: 64, vendor: 0x1209, product: 0x0001, configs: 1 };
    impl UsbDeviceCap for Device {
        fn config_desc(&self) -> &[u8] {
            &self.config
        }
        fn device_desc(&self) -> DeviceDesc {
            self.desc
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::Full
        }
        fn configure_endpoints(&mut self, eps: &[Endpoint]) -> Result<(), UsbError> {
            assert_eq!(eps.len(), 1);
            assert_eq!(eps[0].0.address, 0x81);
            Ok(())
        }
        fn control_transfer(&mut self, s: SetupPacket, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            match (s.request_type, s.request) {
                (0x81, 6) => {
                    assert_eq!(s, SetupPacket::hid_get_report_descriptor(2, d.len() as u16));
                    let raw = self.descriptor.as_ref().map_err(|e| *e)?;
                    d.copy_from_slice(raw);
                    Ok(d.len())
                }
                (0x21, 0x0b) => {
                    assert_eq!(s.index, 2);
                    self.protocol.push(s.value);
                    Ok(0)
                }
                (0xa1, 1) if s.value == 0x300 => {
                    assert_eq!(d.len(), 1);
                    d[0] = 0xa0;
                    Ok(1)
                }
                (0x21, 9) if s.value == 0x302 => {
                    assert_eq!(s.index, 2);
                    self.features.push((s.value, d.to_vec()));
                    Ok(d.len())
                }
                (0x21, 9) if s.value == 0x300 => {
                    assert_eq!(d, [0xa1], "preserve unrelated feature bits");
                    Ok(1)
                }
                (0x21, 9) => {
                    assert_eq!(s.index, 2);
                    assert_eq!(s.value, if d.len() > 1 { 0x202 } else { 0x200 });
                    self.leds = d.to_vec();
                    Ok(d.len())
                }
                _ => unreachable!(),
            }
        }
        fn interrupt_in(&mut self, ep: u8, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x81);
            d[..self.input.len()].copy_from_slice(&self.input);
            Ok(self.input.len())
        }
        fn bulk_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            unreachable!()
        }
        fn bulk_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> {
            unreachable!()
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            unreachable!()
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
    }

    #[test]
    fn hid_driver_falls_back_to_boot_protocol_when_report_desc_stalls() {
        let manifest =
            makepad_os_core::driver::parse_driver_manifest(include_str!("../driver.toml"), "/drivers/usb_hid").unwrap();
        assert!(manifest.is_usb_driver() && !manifest.allow_unsafe);
        #[rustfmt::skip]
        let config=vec![9,2,34,0,1,1,0,0x80,50, 9,4,2,0,1,3,1,1,0, 9,0x21,0x11,1,0,1,0x22,1,0, 7,5,0x81,3,64,0,1];
        let mut cap = Device {
            config,
            descriptor: Err(UsbError::Stall),
            protocol: vec![],
            input: vec![0, 0, 4, 0, 0, 0, 0, 0],
            leds: vec![],
            connected: true,
            desc: GENERIC,
            features: vec![],
        };
        let mut d = driver_probe(&mut cap, 2, 0, 50).unwrap();
        assert_eq!(cap.protocol, [0]);
        let mut events = vec![];
        d.poll(&mut cap, 50, &mut |e| events.push(e)).unwrap();
        assert!(d.needs_polling(), "this host only has timed reads");
        assert_eq!(events, [VirtioInputEvent::new(EV_KEY, 30, 1), VirtioInputEvent::new(EV_SYN, 0, 0)]);
        d.set_leds(&mut cap, false, true, false, 50).unwrap();
        assert_eq!(cap.leds, [2]);
        cap.connected = false;
        assert_eq!(d.poll(&mut cap, 50, &mut |e| events.push(e)), Err(UsbError::Disconnected));
        assert_eq!(events[2], VirtioInputEvent::new(EV_KEY, 30, 0));

        cap.connected = true;
        cap.config[16] = 2;
        cap.descriptor = Ok(vec![0x54]);
        cap.input = vec![1, 255, 3];
        let mut mouse = driver_probe(&mut cap, 2, 0, 50).unwrap();
        mouse.poll(&mut cap, 50, &mut |e| events.push(e)).unwrap();
        assert!(events.contains(&VirtioInputEvent::new(EV_KEY, usb::BTN_LEFT, 1)));
        assert_eq!(cap.protocol, [0, 0]);

        cap.config[16] = 1;
        cap.descriptor = Ok(NKRO.to_vec());
        cap.config[25] = NKRO.len() as u8;
        let d = driver_probe(&mut cap, 2, 0, 50).unwrap();
        assert!(d.mapper().is_some());
        assert_eq!(cap.protocol, [0, 0, 1]);
        d.set_leds(&mut cap, true, false, true, 50).unwrap();
        assert_eq!(cap.leds, [2, 0b10100]);

        cap.config[16] = 2;
        cap.descriptor = Ok(MOUSE.to_vec());
        cap.config[25] = MOUSE.len() as u8;
        let mut mouse = driver_probe(&mut cap, 2, 0, 50).unwrap();
        cap.input = vec![0, 0, 0, 0, 0, 1, 0];
        events.clear();
        mouse.poll(&mut cap, 50, &mut |e| events.push(e)).unwrap();
        assert_eq!(
            events,
            [VirtioInputEvent::new(makepad_os_core::virtio::EV_REL, 11, 30), VirtioInputEvent::new(EV_SYN, 0, 0)]
        );
    }

    /// A 9-byte Magic Trackpad contact, touching (the inverse of `MagicContact::decode`).
    #[cfg(feature = "apple-magic")]
    fn contact(id: u8, x: i16, y: i16) -> [u8; 9] {
        let (rx, ry) = ((x as u16) & 0x1fff, (y.wrapping_neg() as u16) & 0x1fff);
        let b1 = ((rx >> 8) as u8 & 0x1f) | ((ry as u8 & 7) << 5);
        [rx as u8, b1, (ry >> 3) as u8, ((ry >> 11) as u8 & 3) | 0x80, 30, 15, 20, 60, id | 0x80]
    }
    #[cfg(feature = "apple-magic")]
    fn wired(clicked: bool, fingers: &[(u8, i16, i16)]) -> Vec<u8> {
        let mut r = vec![0x44, u8::from(clicked), 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        for &(id, x, y) in fingers {
            r.extend(contact(id, x, y));
        }
        r
    }

    #[cfg(feature = "apple-magic")]
    #[test]
    fn usb_hid_apple_magic_trackpad2_enables_mt_feature_and_emits_gestures() {
        use makepad_os_core::driver::{parse_driver_manifest, verify_driver_safety, DriverExecutionMode, SandboxPolicy};
        use makepad_os_core::virtio::EV_REL;
        let manifest = parse_driver_manifest(include_str!("../driver.toml"), "/drivers/usb_hid").unwrap();
        // The shipped code, without the test modules (which read fixtures from the host).
        let shipped = |text: &'static str| text.split("#[cfg(test)]").next().unwrap().as_bytes();
        let sources: [(&str, &[u8]); 5] = [
            ("src/lib.rs", shipped(include_str!("lib.rs"))),
            ("src/mapper.rs", shipped(include_str!("mapper.rs"))),
            ("src/moza_ab9.rs", shipped(include_str!("moza_ab9.rs"))),
            ("src/pid_ffb.rs", shipped(include_str!("pid_ffb.rs"))),
            ("src/report_desc.rs", shipped(include_str!("report_desc.rs"))),
        ];
        assert_eq!(
            verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &sources),
            Ok(DriverExecutionMode::SandboxedSafe)
        );
        // Interface 2: the multitouch interface, HID without a boot subclass (03:00:00).
        #[rustfmt::skip]
        let config = vec![9,2,34,0,1,1,0,0x80,50, 9,4,2,0,1,3,0,0,0, 9,0x21,0x11,1,0,1,0x22,1,0, 7,5,0x81,3,64,0,1];
        let rel = |code, v| VirtioInputEvent::new(EV_REL, code, v);
        let key = |code, v| VirtioInputEvent::new(EV_KEY, code, v);
        let syn = VirtioInputEvent::new(EV_SYN, 0, 0);
        for product in [0x0265, 0x0324] {
            let mut cap = Device {
                config: config.clone(),
                descriptor: Err(UsbError::Stall),
                protocol: vec![],
                input: vec![],
                leds: vec![],
                connected: true,
                desc: DeviceDesc { vendor: 0x05ac, product, ..GENERIC },
                features: vec![],
            };
            let mut d = driver_probe(&mut cap, 2, 0, 50).unwrap();
            assert_eq!(cap.features, [(0x0302, vec![0x02, 0x01])], "SET_REPORT Feature 2 = [2, 1]");
            assert!(cap.protocol.is_empty() && d.touchpad().is_some() && d.mapper().is_none());
            assert_eq!(d.set_leds(&mut cap, true, true, true, 50), Err(UsbError::InvalidArg));
            let mut events = vec![];
            let frames: [(u32, Vec<u8>); 6] = [
                (0, wired(false, &[(1, 0, 0)])),
                (11, wired(false, &[(1, 150, 0)])), // 1 finger: 150 counts at 2.75x = 29 px, no tap
                (22, wired(false, &[])),
                (33, wired(false, &[(1, 0, 0), (2, 500, 0)])),
                (44, wired(false, &[(1, 0, 60), (2, 500, 60)])), // 2 fingers down 60: one notch
                (55, wired(true, &[(1, 0, 60), (2, 500, 60)])), // 2-finger click: right
            ];
            for (t, report) in frames {
                cap.input = report;
                d.poll_at(&mut cap, 50, t, &mut |e| events.push(e)).unwrap();
            }
            assert_eq!(d.touchpad().unwrap().last_frame().count, 2, "raw contacts stay inspectable");
            cap.connected = false;
            assert_eq!(d.poll_at(&mut cap, 50, 66, &mut |e| events.push(e)), Err(UsbError::Disconnected));
            assert_eq!(
                events,
                [
                    rel(0, 29),
                    syn,
                    rel(11, 120),
                    rel(8, 1),
                    syn,
                    key(usb::BTN_LEFT + 1, 1),
                    syn,
                    key(usb::BTN_LEFT + 1, 0),
                    syn
                ],
                "pointer, hi-res scroll with its notch, right click released on unplug"
            );
        }

        // A Magic Keyboard without a readable report descriptor keeps the report protocol and
        // decodes Apple's own reports: Fn + Backspace is Delete.
        let mut cap = Device {
            config: config.clone(),
            descriptor: Err(UsbError::Stall),
            protocol: vec![],
            input: vec![1, 0, 0, 0x2a, 0, 0, 0, 0, 0, 0x02],
            leds: vec![],
            connected: true,
            desc: DeviceDesc { vendor: 0x05ac, product: 0x029c, ..GENERIC },
            features: vec![],
        };
        cap.config[16] = 1;
        cap.config[17] = 1; // a boot keyboard interface
        let mut d = driver_probe(&mut cap, 2, 0, 50).unwrap();
        assert!(cap.protocol.is_empty() && cap.features.is_empty() && d.touchpad().is_none());
        let mut events = vec![];
        d.poll(&mut cap, 50, &mut |e| events.push(e)).unwrap();
        assert_eq!(events, [key(111, 1), key(0x1d0, 1), syn]);
        assert_eq!(d.battery(), Some(MagicBattery::default()));
    }
}
