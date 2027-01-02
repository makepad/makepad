use super::*;
use crate::pid_ffb::tests::{le, Base, Variant};

const ENABLE: [u8; 2] = [0x1c, 1];
const DISABLE: [u8; 2] = [0x1c, 2];
const STOP_ALL: [u8; 2] = [0x1c, 3];
const RESET: [u8; 2] = [0x1c, 4];
const ZERO: [u8; 4] = [0x15, 1, 0, 0];

fn push(roll: f32, pitch: f32) -> FfbCommand {
    FfbCommand { roll, pitch, ..Default::default() }
}

fn attached(v: Variant) -> (FlightStick, Base) {
    let mut cap = Base::new(v);
    let stick = FlightStick::attach(&mut cap).unwrap();
    assert_eq!(stick.force_error(), None);
    cap.take();
    (stick, cap)
}

/// The magnitudes of the constant force reports sent.
fn magnitudes(sent: &[Vec<u8>]) -> Vec<i32> {
    sent.iter().filter(|r| r[0] == 0x15).map(|r| le(r, 2)).collect()
}

#[test]
fn moza_attach_checks_identity_interface_and_descriptor() {
    assert!(supports(0x346e, 0x1000) && supports(0x346e, 0x1080));
    // Sister bases, and another vendor.
    for (vendor, product) in [(0x346e, 0x1001), (0x346e, 0x1002), (0x346e, 0x1009), (0x346f, 0x1000)] {
        let mut cap = Base::new(Variant::default());
        (cap.desc.vendor, cap.desc.product) = (vendor, product);
        assert_eq!(FlightStick::attach(&mut cap).err(), Some(UsbError::InvalidArg));
        assert!(cap.sent.is_empty());
    }
    let mut cap = Base::new(Variant::default());
    let hid = cap.config.windows(3).position(|w| w == [9, 4, 2]).unwrap();
    let packet = cap.config.len() - 3;
    for (at, value) in [(hid + 5, 0xff), (hid + 3, 1), (packet, 32), (packet - 1, 2)] {
        let old = core::mem::replace(&mut cap.config[at], value);
        assert!(FlightStick::attach(&mut cap).is_err(), "vendor class, other setting, short packet, bulk input");
        cap.config[at] = old;
    }
    assert!(FlightStick::attach(&mut cap).unwrap().supports_force());
    let y = cap.report.windows(2).position(|w| w == [9, 0x31]).unwrap();
    cap.report[y + 1] = 0x40;
    assert!(FlightStick::attach(&mut cap).is_err(), "no pitch axis");
}

#[test]
fn moza_decodes_eight_axes_128_buttons_and_the_hat() {
    let (mut stick, mut cap) = attached(Variant::default());
    let mut packet = vec![0; 34];
    packet[0] = 1;
    for i in 0..8 {
        packet[1 + i * 2..3 + i * 2].copy_from_slice(&[0x00, 0x80]);
    }
    packet[17] = 8;
    cap.input = Ok(packet.clone());
    assert_eq!(stick.poll(&mut cap, 0), Ok(Some(FlightStickState::default())), "at rest");

    // X, Y, Z, Rx, Ry, Rz, Slider, Dial.
    for (i, raw) in [0u16, 65535, 49152, 16384, 65535, 16384, 0, 65535].into_iter().enumerate() {
        packet[1 + i * 2..3 + i * 2].copy_from_slice(&raw.to_le_bytes());
    }
    cap.input = Ok(packet.clone());
    let s = stick.poll(&mut cap, 1).unwrap().unwrap();
    assert_eq!((s.roll, s.pitch, s.twist_z), (-1.0, 1.0, -0.5));
    assert!((s.aux[0] - 0.5).abs() < 1e-4);
    assert_eq!(s.aux[1..], [-0.5, 1.0, -1.0, 1.0]);
    assert!(stick.has_twist() && stick.has_aux(AuxAxis::Z) && stick.has_aux(AuxAxis::Dial));

    for button in 0..128 {
        let mut packet = packet.clone();
        packet[18 + button / 8] = 1 << (button % 8);
        cap.input = Ok(packet);
        let s = stick.poll(&mut cap, 2).unwrap().unwrap();
        assert_eq!(u128::from(s.buttons_hi) << 64 | u128::from(s.buttons_lo), 1 << button);
    }
    for raw in 0..16 {
        packet[17] = 0xf0 | raw;
        cap.input = Ok(packet.clone());
        let hat = if raw < 8 { raw } else { HAT_CENTERED };
        assert_eq!(stick.poll(&mut cap, 3).unwrap().unwrap().hat, hat);
    }

    cap.input = Ok(vec![0x12, 0b0_0110, 0]);
    let s = stick.poll(&mut cap, 4).unwrap().unwrap();
    assert!(s.pid_state.actuators_enabled && s.pid_state.safety_switch && !s.pid_state.actuator_power);
    assert_eq!(s.pitch, 1.0, "a state report leaves the stick where it was");
    for other in [vec![1; 33], vec![9; 34], vec![]] {
        cap.input = Ok(other);
        assert_eq!(stick.poll(&mut cap, 5), Ok(None));
    }
    cap.input = Err(UsbError::Timeout);
    assert_eq!(stick.poll(&mut cap, 6), Ok(None));
    assert!(cap.sent.is_empty(), "input alone never writes");
    cap.connected = false;
    assert_eq!(stick.poll(&mut cap, 7), Err(UsbError::Disconnected));
}

#[test]
fn moza_bring_up_stops_limits_and_leaves_the_motors_off() {
    let mut cap = Base::new(Variant::default());
    let mut stick = FlightStick::attach(&mut cap).unwrap();
    // A reset enables the motors, so they are disabled after it. 50 of 200 is a quarter.
    let sent = cap.take();
    assert_eq!(sent[..4], [STOP_ALL.to_vec(), RESET.to_vec(), DISABLE.to_vec(), vec![0x1d, 50]]);
    assert!(sent[4..].iter().all(|r| r[0] == 0x21), "then only effects are created");
    assert_eq!(stick.force_limit(), DEFAULT_FORCE_LIMIT);
    for bad in [-0.1, 1.1, f32::NAN, f32::INFINITY] {
        assert_eq!(stick.set_force_limit(&mut cap, bad), Err(UsbError::InvalidArg));
    }
    assert!(cap.sent.is_empty());
    stick.set_force_limit(&mut cap, 1.0).unwrap();
    assert_eq!(cap.take(), [vec![0x1d, 200]]);

    // Without a torque limit the base is read, and never driven.
    let mut cap = Base::new(Variant { no_gain: true, ..Default::default() });
    let mut stick = FlightStick::attach(&mut cap).unwrap();
    assert_eq!(stick.force_error(), Some(PidError::Unsupported));
    assert_eq!(stick.command(&mut cap, push(0.1, 0.0), 0), Err(UsbError::PermissionDenied));
    assert!(cap.sent.is_empty());

    // A host that grants input only, and a bring-up that fails after the reset.
    let mut cap = Base::new(Variant::default());
    cap.broken = Some((0x1c, UsbError::PermissionDenied));
    assert!(!FlightStick::attach(&mut cap).unwrap().supports_force());
    cap.broken = Some((0x21, UsbError::Stall));
    assert!(!FlightStick::attach(&mut cap).unwrap().supports_force());
    assert_eq!(cap.sent[cap.sent.len() - 2..], [STOP_ALL, DISABLE]);
}

#[test]
fn moza_force_clamps_inverts_and_voids_what_is_no_number() {
    let (mut stick, mut cap) = attached(Variant::default());
    stick.command(&mut cap, push(0.0, 5.0), 0).unwrap();
    let sent = cap.take();
    assert_eq!(sent[0], ENABLE, "the first force enables the motors");
    assert_eq!((sent[1][0], le(&sent[1], 3), le(&sent[1], 12)), (0x11, EFFECT_MS as i32, 18000));
    assert_eq!(magnitudes(&sent), [10000], "clamped to full scale, which the gain limits");
    assert_eq!(sent.last().unwrap()[..], [0x1a, 1, 1, 1]);

    stick.command(&mut cap, push(0.0, 5.0), 10).unwrap();
    assert!(cap.take().is_empty(), "a repeated command costs no transfer");
    stick.command(&mut cap, push(0.0, 5.0), REFRESH_MS).unwrap();
    assert_eq!(cap.take(), [[0x1a, 1, 1, 1]], "but the effect is kept from running out");

    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let voids = [
            push(bad, 0.5), push(0.5, bad), FfbCommand { spring: bad, ..push(0.5, 0.5) }, FfbCommand { damper: bad, ..push(0.5, 0.5) },
        ];
        for void in voids {
            stick.command(&mut cap, push(0.0, 0.5), 200).unwrap();
            cap.take();
            stick.command(&mut cap, void, 201).unwrap();
            assert_eq!(cap.take(), [ZERO.to_vec(), STOP_ALL.to_vec()]);
        }
    }

    stick.command(&mut cap, push(0.0, 0.5), 300).unwrap();
    cap.take();
    stick.set_inversion(&mut cap, false, true).unwrap();
    assert_eq!(cap.take(), [ZERO.to_vec(), STOP_ALL.to_vec()], "no push flips while it runs");
    stick.command(&mut cap, push(0.0, 0.5), 301).unwrap();
    let sent = cap.take();
    assert_eq!((le(&sent[0], 12), magnitudes(&sent)), (0, vec![5000]), "pitch reversed");
    stick.command(&mut cap, push(0.5, 0.0), 302).unwrap();
    assert_eq!(le(&cap.take()[0], 12), 9000, "roll not");
}

#[test]
fn moza_springs_and_dampers_act_on_both_axes() {
    let (mut stick, mut cap) = attached(Variant::default());
    stick.command(&mut cap, FfbCommand { spring: 0.5, damper: 0.2, ..Default::default() }, 0).unwrap();
    let sent = cap.take();
    assert!(magnitudes(&sent).is_empty());
    for (block, value) in [(2, 5000), (3, 2000)] {
        for axis in 0..2 {
            let last = sent.iter().rfind(|r| r[..3] == [0x13, block, axis]).unwrap();
            assert_eq!((le(last, 5), le(last, 7)), (value, value));
        }
        assert!(sent.contains(&vec![0x1a, block, 1, 1]));
    }
    // One that goes to zero gets no force, and no more time.
    stick.command(&mut cap, FfbCommand { damper: 0.2, ..Default::default() }, REFRESH_MS).unwrap();
    let sent = cap.take();
    assert_eq!(sent.iter().filter(|r| r[0] == 0x13 && r[1] == 2 && le(r, 5) == 0).count(), 2);
    assert_eq!(sent.iter().filter(|r| r[0] == 0x1a).collect::<Vec<_>>(), [&vec![0x1a, 3, 1, 1]]);
}

#[test]
fn moza_watchdog_ends_a_force_nobody_repeats() {
    let (mut stick, mut cap) = attached(Variant::default());
    stick.command(&mut cap, push(0.3, 0.0), 1000).unwrap();
    cap.take();
    stick.poll(&mut cap, 1000 + DEFAULT_HOLD_MS - 1).unwrap();
    assert!(cap.sent.is_empty());
    stick.poll(&mut cap, 1000 + DEFAULT_HOLD_MS).unwrap();
    assert_eq!(cap.take(), [ZERO.to_vec(), STOP_ALL.to_vec()]);
    stick.poll(&mut cap, 9000).unwrap();
    assert!(cap.take().is_empty(), "once");

    // Repeating it holds it, and the same force after a stop is sent anew.
    for now in (2000..3000).step_by(100) {
        stick.command(&mut cap, push(0.3, 0.0), now).unwrap();
        stick.poll(&mut cap, now + 99).unwrap();
    }
    let sent = cap.take();
    assert_eq!(magnitudes(&sent), [3000]);
    assert!(!sent.contains(&STOP_ALL.to_vec()));

    // A stop the device did not take is sent again, also when the caller asked for it.
    cap.broken = Some((0x1c, UsbError::Timeout));
    assert_eq!(stick.command(&mut cap, FfbCommand::default(), 3000), Err(UsbError::Timeout));
    assert_eq!(stick.poll(&mut cap, 3001), Err(UsbError::Timeout));
    cap.broken = None;
    cap.take();
    stick.poll(&mut cap, 3002).unwrap();
    assert_eq!(cap.take().last().unwrap()[..], STOP_ALL);
}

#[test]
fn moza_shutdown_stops_and_disables_whatever_fails() {
    for v in [Variant::default(), Variant { feature: true, ..Default::default() }] {
        let (mut stick, mut cap) = attached(v);
        stick.command(&mut cap, push(0.3, -0.3), 0).unwrap();
        cap.take();
        stick.shutdown(&mut cap).unwrap();
        assert_eq!(cap.take(), [ZERO.to_vec(), STOP_ALL.to_vec(), DISABLE.to_vec()]);
        stick.command(&mut cap, push(0.3, 0.0), 1).unwrap();
        assert_eq!(cap.take()[0], ENABLE, "a new force enables them again");

        cap.broken = Some((0x15, UsbError::Stall));
        assert_eq!(stick.shutdown(&mut cap), Err(UsbError::Stall));
        assert_eq!(cap.take(), [STOP_ALL, DISABLE]);
    }
}
