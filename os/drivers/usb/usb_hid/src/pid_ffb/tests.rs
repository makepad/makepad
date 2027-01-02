use super::*;
use crate::report_desc::parse_report_descriptor;
use makepad_os_core::usb::{DeviceDesc, UsbSpeed};

/// How a synthetic flight base declares what real firmware may declare either way.
#[derive(Clone, Copy, Default)]
pub struct Variant {
    /// Device Gain and Device Control as feature reports.
    pub feature: bool,
    /// Device Control as one bit per command.
    pub bits: bool,
    pub no_gain: bool,
    pub cartesian: bool,
}

struct Items(Vec<u8>);

impl Items {
    fn item(&mut self, tag: u8, v: i32) -> &mut Self {
        let b = v.to_le_bytes();
        match v {
            // Usage Page is unsigned.
            0x8000..=0xffff if tag == 0x04 => self.0.extend([tag | 2, b[0], b[1]]),
            -128..=127 => self.0.extend([tag | 1, b[0]]),
            -32768..=32767 => self.0.extend([tag | 2, b[0], b[1]]),
            _ => {
                self.0.push(tag | 3);
                self.0.extend(b);
            }
        }
        self
    }
    fn page(&mut self, v: i32) -> &mut Self {
        self.item(0x04, v)
    }
    fn usages(&mut self, v: &[i32]) -> &mut Self {
        for &u in v {
            self.item(0x08, u);
        }
        self
    }
    fn open(&mut self, usage: i32, kind: i32) -> &mut Self {
        self.item(0x08, usage).item(0xa0, kind)
    }
    fn close(&mut self) -> &mut Self {
        self.0.push(0xc0);
        self
    }
    /// `main` is the tag of an input, output or feature item.
    fn data(&mut self, main: u8, flags: i32, (lo, hi): (i32, i32), size: i32, count: i32) -> &mut Self {
        self.item(0x14, lo).item(0x24, hi).item(0x74, size).item(0x94, count).item(main, flags)
    }
    fn report(&mut self, usage: i32, id: i32) -> &mut Self {
        self.page(15).open(usage, 2).item(0x84, id)
    }
    fn block(&mut self, main: u8) -> &mut Self {
        self.usages(&[0x22]).data(main, 2, (1, 40), 8, 1)
    }
}

const IN: u8 = 0x80;
const OUTPUT: u8 = 0x90;
const FEATURE: u8 = 0xb0;
const TYPE_LIST: [i32; 11] = [0x26, 0x27, 0x30, 0x31, 0x32, 0x33, 0x34, 0x40, 0x41, 0x42, 0x43];

/// Eight 16-bit axes, a hat, 128 buttons and every PID 1.0 report the engine uses.
pub fn descriptor(v: Variant) -> Vec<u8> {
    let control = if v.feature { FEATURE } else { OUTPUT };
    let mut d = Items(Vec::new());
    d.page(1).open(4, 1).item(0x84, 1);
    d.usages(&[0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37]).data(IN, 2, (0, 65535), 16, 8);
    d.usages(&[0x39]).data(IN, 0x42, (0, 7), 4, 1).data(IN, 3, (0, 7), 4, 1);
    d.page(9).item(0x18, 1).item(0x28, 128).data(IN, 2, (0, 1), 1, 128);

    // A vendor report with a 64-bit item, in an application collection of its own.
    d.page(0xff00).open(0, 1).item(0x84, 0xaf);
    for main in [FEATURE, OUTPUT, IN] {
        d.usages(&[1]).data(main, 2, (0, 4), 8, 1).usages(&[4]).data(main, 2, (0, 4), 64, 1);
    }
    d.close();
    // Input and output reports share an ID, as on the AB9.
    d.report(0x92, 0x12).usages(&[0x9f, 0xa0, 0xa4, 0xa5, 0xa6]).data(IN, 2, (0, 1), 1, 5).data(IN, 3, (0, 1), 1, 3);
    d.usages(&[0x94]).data(IN, 2, (0, 1), 1, 1).usages(&[0x22]).data(IN, 2, (1, 40), 7, 1).close();

    d.report(0x21, 0x11).block(OUTPUT).open(0x25, 2).usages(&TYPE_LIST).data(OUTPUT, 0, (1, 11), 8, 1).close();
    d.item(0x64, 0x1003).item(0x54, 0xd).usages(&[0x50, 0x54, 0x51]).data(OUTPUT, 2, (0, 32767), 16, 3).item(0x64, 0).item(0x54, 0);
    d.usages(&[0x52, 0x53]).data(OUTPUT, 2, (0, 200), 8, 1).data(OUTPUT, 3, (0, 200), 8, 1);
    d.open(0x55, 2).page(1).usages(&[0x30, 0x31]).data(OUTPUT, 2, (0, 1), 1, 2).close();
    d.page(15).usages(&[0x56]).data(OUTPUT, 2, (0, 1), 1, 1).data(OUTPUT, 3, (0, 1), 1, 5).open(0x57, 2);
    if v.cartesian {
        d.page(1).usages(&[0x30, 0x31]).data(OUTPUT, 2, (-10000, 10000), 16, 2);
    } else {
        d.page(10).usages(&[1, 2]).data(OUTPUT, 2, (0, 36000), 16, 2);
    }
    d.close().close();

    d.report(0x5a, 0x12).block(OUTPUT).usages(&[0x5b, 0x5d]).data(OUTPUT, 2, (0, 32767), 16, 2).close();
    d.report(0x5f, 0x13).block(OUTPUT).usages(&[0x23]).data(OUTPUT, 2, (0, 1), 4, 1).data(OUTPUT, 3, (0, 1), 4, 1);
    d.usages(&[0x60, 0x61, 0x62]).data(OUTPUT, 2, (-10000, 10000), 16, 3);
    d.usages(&[0x63, 0x64, 0x65]).data(OUTPUT, 2, (0, 10000), 16, 3).close();
    d.report(0x6e, 0x14).block(OUTPUT).usages(&[0x70]).data(OUTPUT, 2, (0, 10000), 16, 1);
    d.usages(&[0x6f]).data(OUTPUT, 2, (-10000, 10000), 16, 1);
    d.item(0x64, 0x14).item(0x54, 0xe).item(0x44, 35999).usages(&[0x71]).data(OUTPUT, 2, (0, 35999), 16, 1).item(0x44, 0);
    d.item(0x64, 0x1003).item(0x54, 0xd).usages(&[0x72]).data(OUTPUT, 2, (0, 32767), 16, 1).item(0x64, 0).item(0x54, 0).close();
    d.report(0x73, 0x15).block(OUTPUT).usages(&[0x70]).data(OUTPUT, 2, (-10000, 10000), 16, 1).close();
    d.report(0x74, 0x16).block(OUTPUT).usages(&[0x75, 0x76]).data(OUTPUT, 2, (-10000, 10000), 16, 2).close();
    d.report(0x77, 0x1a).block(OUTPUT).open(0x78, 2).usages(&[0x79, 0x7a, 0x7b]).data(OUTPUT, 0, (1, 3), 8, 1).close();
    d.usages(&[0x7c]).data(OUTPUT, 2, (0, 255), 8, 1).close();
    d.report(0x90, 0x1b).block(OUTPUT).close();
    d.report(0x95, 0x1c).open(0x96, 2).usages(&[0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c]);
    if v.bits {
        d.data(control, 2, (0, 1), 1, 6).data(control, 3, (0, 1), 1, 2);
    } else {
        d.data(control, 0, (1, 6), 8, 1);
    }
    d.close().close();
    if !v.no_gain {
        d.report(0x7d, 0x1d).usages(&[0x7e]).data(control, 2, (0, 200), 8, 1).close();
    }
    d.report(0xab, 0x21).open(0x25, 2).usages(&TYPE_LIST).data(FEATURE, 0, (1, 11), 8, 1).close();
    d.page(1).usages(&[0x3b]).data(FEATURE, 2, (0, 511), 16, 1).close();
    d.report(0x89, 0x22).block(FEATURE).open(0x8b, 2).usages(&[0x8c, 0x8d, 0x8e]).data(FEATURE, 0, (1, 3), 8, 1).close();
    d.usages(&[0xac]).data(FEATURE, 2, (0, 65535), 16, 1).close();
    d.close();
    d.0
}

/// A base with this descriptor. It allocates effects as PID 1.0 section 5.11.2 has it.
pub struct Base {
    pub desc: DeviceDesc,
    pub config: Vec<u8>,
    pub report: Vec<u8>,
    pub input: Result<Vec<u8>, UsbError>,
    /// Every report written, with its ID.
    pub sent: Vec<Vec<u8>>,
    /// How many of them came over the interrupt endpoint, and as feature reports.
    pub interrupts: usize,
    pub features: usize,
    pub room: u8,
    blocks: Vec<u8>,
    loaded: [u8; 2],
    /// Writes of this report fail.
    pub broken: Option<(u8, UsbError)>,
    pub connected: bool,
}

impl Base {
    pub fn new(v: Variant) -> Self {
        let report = descriptor(v);
        let [lo, hi] = (report.len() as u16).to_le_bytes();
        // The stick follows a serial function, as on the AB9.
        let config = vec![
            9, 2, 80, 0, 3, 1, 0, 0xc0, 50,
            9, 4, 0, 0, 1, 2, 2, 0, 0,
            7, 5, 0x81, 3, 8, 0, 16,
            9, 4, 1, 0, 2, 10, 0, 0, 0,
            7, 5, 2, 2, 64, 0, 0,
            7, 5, 0x82, 2, 64, 0, 0,
            9, 4, 2, 0, 2, 3, 0, 0, 0,
            9, 0x21, 0x11, 1, 0, 1, 0x22, lo, hi,
            7, 5, 3, 3, 64, 0, 1,
            7, 5, 0x83, 3, 64, 0, 1,
        ];
        Self {
            desc: DeviceDesc { usb_bcd: 0x200, class: 0, max_packet0: 64, vendor: 0x346e, product: 0x1000, configs: 1 },
            config,
            report,
            input: Err(UsbError::Timeout),
            sent: Vec::new(),
            interrupts: 0,
            features: 0,
            room: 8,
            blocks: Vec::new(),
            loaded: [0, 3],
            broken: None,
            connected: true,
        }
    }

    pub fn take(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.sent)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<usize, UsbError> {
        if let Some((_, e)) = self.broken.filter(|b| b.0 == bytes[0]) {
            return Err(e);
        }
        match bytes[0] {
            0x21 => {
                self.loaded = match (1..=self.room).find(|b| !self.blocks.contains(b)) {
                    Some(b) => {
                        self.blocks.push(b);
                        [b, 1]
                    }
                    None => [0, 2],
                }
            }
            0x1b => self.blocks.retain(|b| *b != bytes[1]),
            _ => {}
        }
        self.sent.push(bytes.to_vec());
        Ok(bytes.len())
    }
}

impl UsbDeviceCap for Base {
    fn device_desc(&self) -> DeviceDesc {
        self.desc
    }
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn config_desc(&self) -> &[u8] {
        &self.config
    }
    fn control_transfer(&mut self, s: SetupPacket, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
        assert_eq!((s.index, usize::from(s.length)), (2, data.len()));
        match (s.request_type, s.request, s.value >> 8) {
            (0x81, 6, 0x22) => {
                data.copy_from_slice(&self.report);
                Ok(data.len())
            }
            (0x21, 9, kind @ (2 | 3)) => {
                assert_eq!(s.value as u8, data[0]);
                self.features += usize::from(kind == 3);
                self.write(data)
            }
            (0xa1, 1, 3) => {
                assert_eq!((s.value as u8, data.len()), (0x22, 5));
                data.copy_from_slice(&[0x22, self.loaded[0], self.loaded[1], 0, 1]);
                Ok(5)
            }
            _ => panic!("unexpected request {s:?}"),
        }
    }
    fn interrupt_in(&mut self, ep: u8, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
        assert_eq!(ep, 0x83);
        let input = self.input.as_ref().map_err(|e| *e)?;
        data[..input.len()].copy_from_slice(input);
        Ok(input.len())
    }
    fn interrupt_out(&mut self, ep: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
        assert_eq!(ep, 3);
        self.interrupts += 1;
        self.write(data)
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

pub fn le(bytes: &[u8], at: usize) -> i32 {
    i16::from_le_bytes([bytes[at], bytes[at + 1]]).into()
}

fn engine(v: Variant) -> (PidEngine, Base) {
    let map = parse_report_descriptor(&descriptor(v)).unwrap();
    (PidEngine::from_map(&map, 2, Some((3, 64))).unwrap(), Base::new(v))
}

#[test]
fn pid_effect_lifecycle_round_trips() {
    let (mut e, mut cap) = engine(Variant::default());
    cap.room = 2;
    let push = e.create_effect(&mut cap, EffectType::Constant).unwrap();
    let spring = e.create_effect(&mut cap, EffectType::Condition(Condition::Spring)).unwrap();
    assert_eq!((push.index(), spring.index()), (1, 2));
    assert_eq!(cap.features, 2, "effects are created with a feature report");
    assert_eq!(cap.take(), [vec![0x21, 1, 0, 0], vec![0x21, 8, 0, 0]]);
    assert_eq!(e.create_effect(&mut cap, EffectType::Ramp), Err(PidError::Full));
    cap.take();

    e.upload_constant_force(&mut cap, push, 0.3, 0.4, Duration::Infinite, 0.5).unwrap();
    let sent = cap.take();
    assert_eq!(sent[0][..3], [0x11, 1, 1]);
    assert_eq!(sent[0][3..5], [0xff, 0xff], "infinite is Null, never 0");
    assert_eq!(sent[0][5..7], [0xff, 0xff], "no trigger repeat");
    assert_eq!(sent[0][9], 100, "half of 200, in the Gain field");
    assert_eq!(sent[0][11] & 7, 7, "both axes and Direction Enable");
    // Right and toward the user: 90 degrees plus atan(4/3).
    assert!((le(&sent[0], 12) - 14313).abs() <= 1, "{}", le(&sent[0], 12));
    assert_eq!((sent[1][0], sent[1][1], le(&sent[1], 2)), (0x15, 1, 5000));

    for (op, value) in [(EffectOp::Start, 1), (EffectOp::StartSolo, 2), (EffectOp::Stop, 3)] {
        e.effect_operation(&mut cap, push, op, 7).unwrap();
        assert_eq!(cap.take(), [vec![0x1a, 1, value, 7]]);
    }
    e.free_effect(&mut cap, push).unwrap();
    assert_eq!(cap.take(), [vec![0x1b, 1]]);
    assert_eq!(e.effect_operation(&mut cap, push, EffectOp::Start, 1), Err(PidError::InvalidArg), "freed");
    assert_eq!(e.free_effect(&mut cap, push), Err(PidError::InvalidArg));
    assert_eq!(cap.take().len(), 0);
    assert_eq!(e.create_effect(&mut cap, EffectType::Ramp).unwrap().index(), 1);
    e.device_control(&mut cap, DeviceControl::DeviceReset).unwrap();
    assert_eq!(e.effect_operation(&mut cap, spring, EffectOp::Start, 1), Err(PidError::InvalidArg), "a reset clears effects");
    cap.loaded = [0, 3];
    cap.broken = Some((0x21, UsbError::Stall));
    assert_eq!(e.create_effect(&mut cap, EffectType::Ramp), Err(PidError::Usb(UsbError::Stall)));
}

#[test]
fn pid_durations_never_encode_zero_or_a_false_infinity() {
    let (mut e, mut cap) = engine(Variant::default());
    let push = e.create_effect(&mut cap, EffectType::Constant).unwrap();
    for (ms, raw) in [(1, 1), (250, 250), (40_000, 32767), (u32::MAX, 32767)] {
        cap.take();
        e.upload_constant_force(&mut cap, push, 0.0, 1.0, Duration::Ms(ms), 1.0).unwrap();
        assert_eq!(le(&cap.sent[0], 3), raw);
    }
    cap.take();
    assert_eq!(e.upload_constant_force(&mut cap, push, 0.0, 1.0, Duration::Ms(0), 1.0), Err(PidError::InvalidArg));
    assert_eq!(cap.sent.len(), 0);

    // The same time in other units: 100 us and 10 ms. An unlabelled field is in milliseconds.
    let mut field = parse_report_descriptor(&descriptor(Variant::default())).unwrap().fields[0];
    (field.logical_min, field.logical_max, field.physical_max) = (0, 65535, 0);
    for (unit, exponent, raw) in [(0x1003, -4, 2500), (0x1003, -2, 25), (0x1001, -3, 250), (0, 0, 250)] {
        (field.unit, field.unit_exponent) = (unit, exponent);
        let mut b = [0; 2];
        Slot { bit: 0, size: 16, field }.time(&mut b, 250);
        assert_eq!(u16::from_le_bytes(b), raw, "unit {unit:#x} exponent {exponent}");
    }
    let mut b = [0; 2];
    Slot { bit: 0, size: 16, field }.time(&mut b, u32::MAX);
    assert_eq!(u16::from_le_bytes(b), 0xfffe, "the largest finite time");
}

#[test]
fn pid_direction_turns_clockwise_from_straight_ahead() {
    for cartesian in [false, true] {
        let (mut e, mut cap) = engine(Variant { cartesian, ..Default::default() });
        let push = e.create_effect(&mut cap, EffectType::Constant).unwrap();
        for (x, y, degrees) in [(0.0, -1.0, 0), (1.0, 0.0, 90), (0.0, 1.0, 180), (-1.0, 0.0, 270)] {
            cap.take();
            e.upload_constant_force(&mut cap, push, x, y, Duration::Infinite, 1.0).unwrap();
            let effect = &cap.sent[0];
            if cartesian {
                assert_eq!((le(effect, 12), le(effect, 14)), ((x * 1e4) as i32, (y * 1e4) as i32));
            } else {
                assert!((i32::from(u16::from_le_bytes([effect[12], effect[13]])) - degrees * 100).abs() <= 1);
            }
            assert_eq!(le(&cap.sent[1], 2), 10000);
        }
        // Past full scale only the direction counts.
        cap.take();
        e.upload_constant_force(&mut cap, push, 9.0, 9.0, Duration::Infinite, 1.0).unwrap();
        assert_eq!(le(&cap.sent[1], 2), 10000);
        cap.take();
        e.upload_constant_force(&mut cap, push, f32::NAN, 1.0, Duration::Infinite, 1.0).unwrap();
        assert_eq!(cap.sent, [vec![0x15, 1, 0, 0]], "no number is no force, in the last direction");
    }
    for i in 0..720 {
        let (sin, cos) = (i as f32 * 0.5).to_radians().sin_cos();
        let (length, degrees) = polar(sin * 0.7, -cos * 0.7);
        assert!((length - 0.7).abs() < 1e-5, "{length}");
        let off = (degrees.unwrap() - i as f32 * 0.5).abs();
        assert!(off < 0.01 || off > 359.99, "{i}: {degrees:?}");
    }
}

#[test]
fn pid_conditions_periodic_and_ramp_encode_their_parameters() {
    let (mut e, mut cap) = engine(Variant::default());
    let spring = e.create_effect(&mut cap, EffectType::Condition(Condition::Spring)).unwrap();
    let sine = e.create_effect(&mut cap, EffectType::Periodic(Wave::Sine)).unwrap();
    let ramp = e.create_effect(&mut cap, EffectType::Ramp).unwrap();
    cap.take();
    let p = ConditionParams {
        center: -0.25, positive_coefficient: 0.5, negative_coefficient: -0.5, positive_saturation: 1.0, negative_saturation: 2.0, dead_band: 0.01,
    };
    e.upload_condition(&mut cap, spring, Condition::Spring, 1, p, Duration::Infinite, 1.0).unwrap();
    let sent = cap.take();
    assert_eq!((sent[0][0], sent[0][2], sent[0][11] & 7), (0x11, 8, 3), "both axes, no common direction");
    assert_eq!(sent[1], [&[0x13, 1, 0][..], &[0; 12]].concat(), "the other axis starts without force");
    assert_eq!(sent[2][..3], [0x13, 1, 1]);
    assert_eq!([3, 5, 7, 9, 11, 13].map(|at| le(&sent[2], at)), [-2500, 5000, -5000, 10000, 10000, 100]);
    e.upload_condition(&mut cap, spring, Condition::Spring, 0, p, Duration::Infinite, 1.0).unwrap();
    assert_eq!(cap.take().len(), 1, "an unchanged effect report is not repeated");
    for (kind, axis) in [(Condition::Damper, 0), (Condition::Spring, 2)] {
        assert_eq!(e.upload_condition(&mut cap, spring, kind, axis, p, Duration::Infinite, 1.0), Err(PidError::InvalidArg));
    }

    let wave = PeriodicParams { magnitude: 0.1, offset: -0.2, phase: 0.25, period_ms: 40, duration: Duration::Ms(500), gain: 1.0 };
    e.upload_periodic(&mut cap, sine, Wave::Sine, -90.0, wave).unwrap();
    let sent = cap.take();
    assert_eq!((sent[0][2], u16::from_le_bytes([sent[0][12], sent[0][13]])), (4, 27000));
    assert_eq!([2, 4, 6, 8].map(|at| le(&sent[1], at)), [1000, -2000, 9000, 40]);
    assert_eq!(e.upload_periodic(&mut cap, sine, Wave::Square, 0.0, wave), Err(PidError::InvalidArg));

    e.upload_ramp(&mut cap, ramp, -0.5, 1.0, 0.0, 800, 1.0).unwrap();
    let sent = cap.take();
    assert_eq!((sent[0][2], le(&sent[0], 3)), (2, 800));
    assert_eq!((sent[1][0], le(&sent[1], 2), le(&sent[1], 4)), (0x16, -5000, 10000));
    assert_eq!(e.upload_ramp(&mut cap, ramp, 0.0, 1.0, 0.0, 0, 1.0), Err(PidError::InvalidArg));
}

#[test]
fn pid_device_reports_follow_the_descriptors_transport() {
    use DeviceControl::*;
    let all = [EnableActuators, DisableActuators, StopAllEffects, DeviceReset, Pause, Continue];
    for (feature, bits) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut e, mut cap) = engine(Variant { feature, bits, ..Default::default() });
        for (i, op) in all.into_iter().enumerate() {
            e.device_control(&mut cap, op).unwrap();
            assert_eq!(cap.take(), [vec![0x1c, if bits { 1 << i } else { i as u8 + 1 }]]);
        }
        for (gain, ceiling, raw) in [(1.0, 1.0, 200), (1.0, 0.25, 50), (0.1, 0.25, 20), (0.999, 1.0, 199), (-1.0, 1.0, 0), (f32::NAN, 1.0, 0), (1.0, f32::NAN, 0)] {
            e.set_device_gain(&mut cap, gain, ceiling).unwrap();
            assert_eq!(cap.take(), [vec![0x1d, raw]]);
        }
        assert_eq!((cap.features, cap.interrupts), if feature { (13, 0) } else { (0, 13) });
        // Without an endpoint an output report takes the control pipe.
        e.output = None;
        e.device_control(&mut cap, StopAllEffects).unwrap();
        assert_eq!((cap.features, cap.interrupts), if feature { (14, 0) } else { (0, 13) });
    }
}

#[test]
fn pid_state_and_incomplete_descriptors() {
    let (e, _) = engine(Variant::default());
    let state = PidDeviceState { actuators_enabled: true, safety_switch: true, effect_playing: true, effect_block_index: 5, ..Default::default() };
    assert_eq!(e.decode_pid_state(&[0x12, 0b0_0110, 5 << 1 | 1]), Some(state));
    let state = PidDeviceState { paused: true, actuator_override: true, actuator_power: true, ..Default::default() };
    assert_eq!(e.decode_pid_state(&[0x12, 0b1_1001, 0]), Some(state));
    for packet in [&[0x12, 0][..], &[1, 0, 0], &[]] {
        assert_eq!(e.decode_pid_state(packet), None);
    }
    // A device that cannot stop, start, create or load effects gets none. Each report is
    // hidden by changing its collection's usage to an unassigned one.
    let raw = descriptor(Variant::default());
    for usage in [0x99, 0x21, 0x77, 0xab, 0x89] {
        let mut raw = raw.clone();
        // Usages past 0x7f take the two-byte form.
        let old: &[u8] = &if usage < 0x80 { vec![9, usage] } else { vec![10, usage, 0] };
        for at in 0..raw.len() - old.len() {
            if raw[at..].starts_with(old) {
                raw[at + 1] = 0x1f;
            }
        }
        let map = parse_report_descriptor(&raw).unwrap();
        assert!(PidEngine::from_map(&map, 2, None).is_none(), "{usage:#x}");
    }
}
