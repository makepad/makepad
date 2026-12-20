//! Fanatec CSL DD. See usb.fanatec-csl-dd r4, Common input reports, in
//! `os/docs/hw/usb/fanatec-csl-dd.md`.

mod gip;
pub use gip::{GipHello, GipInterface};

use crate::report_desc::{extract_bits, parse_report_descriptor, FieldKind, HidAppKind, HidReportMap, MAX_DESC_BYTES};
use alloc::vec;
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::{self, ConfigItem, InterfaceDesc, SetupPacket},
};

/// PC and PC compatibility identities. Other bases share these IDs, so
/// attachment also checks the interface and the live HID input descriptor.
pub const fn supports(vendor: u16, product: u16) -> bool {
    vendor == 0x0eb7 && matches!(product, 0x0020 | 0x0004)
}

pub const fn matches_interface(vendor: u16, product: u16, interface: InterfaceDesc) -> bool {
    supports(vendor, product) && interface.number == 0 && interface.alt == 0
        && interface.class == usb::CLASS_HID && interface.subclass == 0 && interface.protocol == 0
}

/// The HID usages identify axes but do not distinguish individual pedals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PedalAxis {
    #[default]
    Unassigned,
    Y,
    Z,
    Rz,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PedalMap {
    pub throttle: PedalAxis,
    pub brake: PedalAxis,
    pub clutch: PedalAxis,
}

/// Normalized pedal travel for calibration, independent of the mapping.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PedalAxes {
    pub y: f32,
    pub z: f32,
    pub rz: f32,
}

impl PedalAxes {
    fn value(self, axis: PedalAxis) -> f32 {
        match axis {
            PedalAxis::Unassigned => 0.0,
            PedalAxis::Y => self.y,
            PedalAxis::Z => self.z,
            PedalAxis::Rz => self.rz,
        }
    }
}

/// Steering spans -1..1 and pedals span 0..1. Bit zero is button 1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheelState {
    pub steering: f32,
    pub throttle: f32,
    pub brake: f32,
    pub clutch: f32,
    pub pedal_axes: PedalAxes,
    pub buttons: u32,
    /// There is no measured torque channel. Always zero.
    pub steer_force: f32,
}

const PRIMARY: u8 = 1;
const PACKET_BYTES: usize = 64;

/// Bit offsets relative to the body, excluding the report ID. Resolve
/// usages once at attach time so polling never walks or allocates a map.
struct Controls {
    bytes: usize,
    buttons: u16,
    x: u16,
    y: u16,
    z: u16,
    rz: u16,
}

impl Controls {
    fn from_map(map: &HidReportMap) -> Option<Self> {
        let report = map.layouts.iter().find(|r| r.id == PRIMARY)?;
        let bytes = 1 + usize::from(report.bits[FieldKind::Input as usize].div_ceil(8));
        let (mut buttons, mut x, mut y, mut z, mut rz) = (None, None, None, None, None);
        for field in &map.fields {
            if field.kind != FieldKind::Input || field.report_id != PRIMARY || field.flags & 7 != 2
                || field.logical_min != 0 || map.collections.get(usize::from(field.collection_idx))?.app != HidAppKind::Joystick
            {
                continue;
            }
            if field.bit_size == 1 && field.count >= 32 && field.logical_max == 1
                && (0..32).all(|i| map.usage(field, i, false) == Some(0x90001 + i as u32))
            {
                if buttons.replace(field.bit_offset).is_some() {
                    return None;
                }
            }
            if field.bit_size == 16 && field.logical_max == 65535 {
                for i in 0..field.count {
                    let axis = match map.usage(field, usize::from(i), false) {
                        Some(0x10030) => &mut x,
                        Some(0x10031) => &mut y,
                        Some(0x10032) => &mut z,
                        Some(0x10035) => &mut rz,
                        _ => continue,
                    };
                    if axis.replace(field.bit_offset + 16 * i).is_some() {
                        return None;
                    }
                }
            }
        }
        Some(Self { bytes, buttons: buttons?, x: x?, y: y?, z: z?, rz: rz? })
    }

    fn decode(&self, packet: &[u8], mapping: PedalMap) -> Option<WheelState> {
        let (&id, body) = packet.split_first()?;
        if id != PRIMARY || packet.len() < self.bytes {
            return None;
        }
        let axis = |offset| extract_bits(body, offset, 16, false);
        let pedal = |offset| axis(offset).map(|value| (65535 - value) as f32 / 65535.0);
        let x = axis(self.x)? - 32768;
        let pedal_axes = PedalAxes { y: pedal(self.y)?, z: pedal(self.z)?, rz: pedal(self.rz)? };
        Some(WheelState {
            steering: x as f32 / if x < 0 { 32768.0 } else { 32767.0 },
            throttle: pedal_axes.value(mapping.throttle),
            brake: pedal_axes.value(mapping.brake),
            clutch: pedal_axes.value(mapping.clutch),
            pedal_axes,
            buttons: extract_bits(body, self.buttons, 32, false)? as u32,
            steer_force: 0.0,
        })
    }
}

pub struct Wheel {
    input: u8,
    packet_bytes: usize,
    controls: Controls,
    mapping: PedalMap,
}

impl Wheel {
    /// The caller owns a device whose active endpoints are already configured.
    pub fn attach(cap: &mut dyn UsbDeviceCap) -> Result<Self, UsbError> {
        let device = cap.device_desc();
        let mut selected = false;
        let mut matched = false;
        let mut ambiguous = false;
        let mut input = None;
        let mut len = 0;
        usb::walk_config(cap.config_desc(), |item| match item {
            ConfigItem::Interface(i) => {
                selected = matches_interface(device.vendor, device.product, i);
                ambiguous |= matched && selected;
                matched |= selected;
            }
            ConfigItem::Other { kind: usb::DESC_HID, body } if selected && body.len() >= 6 => {
                for entry in body[6..].chunks_exact(3).take(usize::from(body[5])) {
                    if entry[0] == usb::DESC_HID_REPORT {
                        ambiguous |= len != 0;
                        len = u16::from_le_bytes([entry[1], entry[2]]);
                    }
                }
            }
            ConfigItem::Endpoint(ep) if selected && ep.is_interrupt_in() => {
                ambiguous |= input.replace(ep).is_some();
            }
            _ => {}
        });
        let ep = input.ok_or(UsbError::InvalidArg)?;
        let packet_bytes = usize::from(ep.max_packet_size());
        if ambiguous || !(0x81..=0x8f).contains(&ep.address) || !(1..=PACKET_BYTES).contains(&packet_bytes)
            || !(1..=MAX_DESC_BYTES).contains(&usize::from(len))
        {
            return Err(UsbError::InvalidArg);
        }
        let setup = SetupPacket::hid_get_report_descriptor(0, len);
        let mut bytes = vec![0; usize::from(len)];
        if cap.control_transfer(setup, &mut bytes, 1000)? != bytes.len() {
            return Err(UsbError::Io);
        }
        let map = parse_report_descriptor(&bytes).map_err(|_| UsbError::InvalidArg)?;
        let controls = Controls::from_map(&map).filter(|c| c.bytes <= packet_bytes).ok_or(UsbError::InvalidArg)?;
        Ok(Self { input: ep.address, packet_bytes, controls, mapping: PedalMap::default() })
    }

    /// Named pedals stay at rest until assigned. Inspect `WheelState::pedal_axes`
    /// while pressing one pedal at a time to establish the mapping.
    pub fn set_pedal_map(&mut self, mapping: PedalMap) {
        self.mapping = mapping;
    }

    /// One interrupt transaction. Auxiliary reports do not replace the
    /// primary steering, pedal and button state.
    pub fn poll(&mut self, cap: &mut dyn UsbDeviceCap, _now_ms: u64) -> Result<Option<WheelState>, UsbError> {
        if !cap.is_connected() {
            return Err(UsbError::Disconnected);
        }
        let mut packet = [0; PACKET_BYTES];
        let buf = &mut packet[..self.packet_bytes];
        let len = match cap.interrupt_in(self.input, buf, 1) {
            Ok(len) => len,
            Err(UsbError::Timeout) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(self.controls.decode(buf.get(..len).ok_or(UsbError::Overflow)?, self.mapping))
    }

    /// The extended host descriptor does not establish a physical motor protocol.
    pub fn supports_force(&self) -> bool {
        false
    }

    /// No force is ever armed, even when the descriptor advertises PID controls.
    pub fn set_force(
        &mut self, _cap: &mut dyn UsbDeviceCap, _constant: f32, _spring: f32, _damper: f32, _now_ms: u64,
    ) -> Result<(), UsbError> {
        Err(UsbError::PermissionDenied)
    }

    /// Nothing to disarm. A guessed zero or reset report is unsafe.
    pub fn stop(&mut self, _cap: &mut dyn UsbDeviceCap) -> Result<(), UsbError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::usb::{DeviceDesc, UsbSpeed};

    struct Device {
        desc: DeviceDesc,
        config: Vec<u8>,
        report: Vec<u8>,
        input: Result<Vec<u8>, UsbError>,
    }

    impl Device {
        fn pc() -> Self {
            // Construct a joystick with the wheel's primary input fields.
            let report = vec![
                5, 1, 9, 4, 0xa1, 1, 0x85, 1,
                9, 0x39, 0x15, 0, 0x25, 7, 0x75, 4, 0x95, 1, 0x81, 2,
                5, 9, 0x19, 1, 0x29, 108, 0x25, 1, 0x75, 1, 0x95, 124, 0x81, 2,
                5, 1, 9, 0x30, 9, 0x32, 9, 0x35, 9, 0x31, 0x26, 255, 255,
                0x75, 16, 0x95, 4, 0x81, 2, 0x75, 8, 0x95, 9, 0x81, 3, 0xc0,
            ];
            let config = vec![
                9, 2, 41, 0, 1, 1, 0, 0x80, 50,
                9, 4, 0, 0, 2, 3, 0, 0, 0,
                9, 0x21, 0x11, 1, 0, 1, 0x22, report.len() as u8, 0,
                7, 5, 1, 3, 64, 0, 1,
                7, 5, 0x81, 3, 64, 0, 1,
            ];
            Self {
                desc: DeviceDesc { usb_bcd: 0x200, class: 0, max_packet0: 64, vendor: 0x0eb7, product: 0x0020, configs: 1 },
                config,
                report,
                input: Err(UsbError::Timeout),
            }
        }
    }

    impl UsbDeviceCap for Device {
        fn device_desc(&self) -> DeviceDesc {
            self.desc
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::Full
        }
        fn config_desc(&self) -> &[u8] {
            &self.config
        }
        fn control_transfer(&mut self, setup: SetupPacket, bytes: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(setup, SetupPacket::hid_get_report_descriptor(0, bytes.len() as u16));
            bytes[..self.report.len()].copy_from_slice(&self.report);
            Ok(self.report.len())
        }
        fn interrupt_in(&mut self, ep: u8, bytes: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x81);
            let data = self.input.as_ref().map_err(|e| *e)?;
            bytes[..data.len()].copy_from_slice(data);
            Ok(data.len())
        }
        fn interrupt_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> {
            panic!("input-only device received output")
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
    fn pc_id_alone_does_not_bind_a_device() {
        let mut cap = Device::pc();
        cap.desc.vendor ^= 1;
        assert!(Wheel::attach(&mut cap).is_err());
        cap.desc.vendor ^= 1;
        cap.desc.product = 0x0004;
        assert!(Wheel::attach(&mut cap).is_ok());
        cap.config[14..17].copy_from_slice(&[0xff, 0x47, 0xd0]);
        assert!(Wheel::attach(&mut cap).is_err(), "GIP data is not HID");
        cap.config[14..17].copy_from_slice(&[3, 0, 0]);
        cap.config[29] = 0x82;
        assert!(Wheel::attach(&mut cap).is_err(), "ambiguous input");
        cap.config[29] = 1;
        cap.config[37] = 2;
        assert!(Wheel::attach(&mut cap).is_err(), "bulk input");
        cap.config[37] = 3;
        cap.config[38] = 8;
        assert!(Wheel::attach(&mut cap).is_err(), "input packet too small");
        cap.config[38] = 64;
        let axis = cap.report.iter().position(|&b| b == 0x35).unwrap();
        cap.report[axis] = 0x34;
        assert!(Wheel::attach(&mut cap).is_err(), "missing Rz axis");
        cap.report.pop();
        assert!(matches!(Wheel::attach(&mut cap), Err(UsbError::Io)), "short descriptor");
    }

    #[test]
    fn primary_layout_survives_a_second_joystick_and_a_longer_vendor_report() {
        let mut cap = Device::pc();
        // Model the other input layouts. Report 2 repeats the axis usages in a different order.
        cap.report.extend([
            5, 1, 9, 4, 0xa1, 1, 0x85, 2,
            9, 0x39, 0x25, 7, 0x75, 4, 0x95, 4, 0x81, 2,
            5, 9, 0x19, 1, 0x29, 63, 0x25, 1, 0x75, 1, 0x95, 64, 0x81, 2,
            5, 1, 9, 0x30, 9, 0x31, 9, 0x32, 9, 0x33, 9, 0x34, 9, 0x35, 9, 0x36, 9, 0x36,
            0x26, 255, 255, 0x75, 16, 0x95, 8, 0x81, 2, 0x75, 8, 0x95, 7, 0x81, 3, 0xc0,
            9, 0x3a, 0xa1, 1, 0x85, 0xff, 9, 0x3b, 0x26, 255, 0, 0x95, 63, 0x81, 2, 0xc0,
        ]);
        // A synthetic opaque item exercises both bytes of the advertised descriptor length.
        let len = 296u16;
        cap.report.extend([0xfe, (usize::from(len) - cap.report.len() - 3) as u8, 0x80]);
        cap.report.resize(usize::from(len), 0);
        cap.config[25..27].copy_from_slice(&len.to_le_bytes());
        let mut wheel = Wheel::attach(&mut cap).unwrap();
        for (id, size) in [(2, 34), (0xff, 64)] {
            cap.input = Ok(vec![id; size]);
            assert_eq!(wheel.poll(&mut cap, 0), Ok(None));
        }
        let mut packet = vec![0; 34];
        packet[0] = 1;
        packet[17..25].copy_from_slice(&[0, 0x40, 0, 0, 255, 255, 0x55, 0x55]);
        cap.input = Ok(packet);
        let state = wheel.poll(&mut cap, 1).unwrap().unwrap();
        assert_eq!(state.steering, -0.5);
        assert_eq!(state.pedal_axes, PedalAxes { y: 2.0 / 3.0, z: 1.0, rz: 0.0 });
    }

    #[test]
    fn primary_input_centres_steering_and_skips_the_hat_bits() {
        let mut cap = Device::pc();
        let mut wheel = Wheel::attach(&mut cap).unwrap();
        let mut packet = vec![0; 34];
        packet[0] = 1;
        packet[1..6].copy_from_slice(&[0x17, 0x03, 0, 0, 0xf8]);
        packet[19..25].fill(0xff);
        for (x, steering) in [(0u16, -1.0), (32768, 0.0), (65535, 1.0)] {
            packet[17..19].copy_from_slice(&x.to_le_bytes());
            cap.input = Ok(packet.clone());
            assert_eq!(wheel.poll(&mut cap, 1), Ok(Some(WheelState {
                steering, buttons: 0x80000031, ..Default::default()
            })));
        }
    }

    #[test]
    fn pedal_calibration_follows_usages_and_explicit_assignments() {
        let mut cap = Device::pc();
        let mut wheel = Wheel::attach(&mut cap).unwrap();
        let mut packet = vec![0; 34];
        packet[0] = 1;
        packet[17..25].copy_from_slice(&[0, 0x80, 255, 255, 0, 0, 0x55, 0x55]);
        cap.input = Ok(packet);
        let raw = wheel.poll(&mut cap, 1).unwrap().unwrap();
        assert_eq!(raw.pedal_axes, PedalAxes { y: 2.0 / 3.0, z: 0.0, rz: 1.0 });
        assert_eq!((raw.throttle, raw.brake, raw.clutch), (0.0, 0.0, 0.0));
        wheel.set_pedal_map(PedalMap { throttle: PedalAxis::Y, brake: PedalAxis::Rz, clutch: PedalAxis::Z });
        let mapped = wheel.poll(&mut cap, 2).unwrap().unwrap();
        assert_eq!((mapped.throttle, mapped.brake, mapped.clutch), (2.0 / 3.0, 1.0, 0.0));
    }

    #[test]
    fn primary_input_ignores_auxiliary_and_incomplete_packets() {
        let mut cap = Device::pc();
        let mut wheel = Wheel::attach(&mut cap).unwrap();
        assert_eq!(wheel.poll(&mut cap, 0), Ok(None));
        for id in [2, 0x10, 0xff] {
            cap.input = Ok(vec![id; 64]);
            assert_eq!(wheel.poll(&mut cap, 1), Ok(None));
        }
        for len in 0..34 {
            cap.input = Ok(vec![1; len]);
            assert_eq!(wheel.poll(&mut cap, 2), Ok(None));
        }
        cap.input = Err(UsbError::Disconnected);
        assert_eq!(wheel.poll(&mut cap, 3), Err(UsbError::Disconnected));
    }

    #[test]
    fn output_endpoint_does_not_grant_motor_control() {
        let mut cap = Device::pc();
        // A host descriptor can carry PID control declarations on the same joystick.
        cap.report.pop();
        cap.report.extend([5, 15, 9, 0x95, 0x85, 0x10, 0x95, 1, 0x91, 2, 0xc0]);
        cap.config[25] = cap.report.len() as u8;
        let mut wheel = Wheel::attach(&mut cap).unwrap();
        assert!(!wheel.supports_force());
        assert_eq!(wheel.set_force(&mut cap, 0.1, 0.0, 0.0, 10), Err(UsbError::PermissionDenied));
        assert_eq!(wheel.stop(&mut cap), Ok(()));
    }
}
