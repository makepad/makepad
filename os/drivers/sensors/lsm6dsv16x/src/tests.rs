use crate::math::{half_to_f32, sqrt_f32};
use crate::*;
use std::vec::Vec;

#[derive(Debug, PartialEq, Clone, Copy)]
struct Nack;

/// A register file that behaves like the chip: two pages, reset, and a FIFO.
struct Chip {
    main: [u8; 256],
    page: [u8; 256],
    writes: Vec<(u8, u8)>,
    fifo: Vec<[u8; 7]>,
    bursts: Vec<usize>,
    /// Polls of CTRL3 until a reset is done.
    reset_polls: u32,
    /// Fails this write, counted from 0, and the `fail_count` - 1 after it.
    fail_write: Option<usize>,
    fail_count: usize,
    nack_reads: bool,
}

impl Chip {
    fn new() -> Self {
        let mut chip = Self {
            main: [0; 256],
            page: [0; 256],
            writes: Vec::new(),
            fifo: Vec::new(),
            bursts: Vec::new(),
            reset_polls: 3,
            fail_write: None,
            fail_count: 1,
            nack_reads: false,
        };
        chip.main[usize::from(reg::WHO_AM_I)] = CHIP_ID;
        chip.main[usize::from(reg::CTRL3)] = 0x44;
        chip
    }

    fn page_open(&self) -> bool {
        self.main[usize::from(reg::FUNC_CFG_ACCESS)] & 0x80 != 0
    }

    fn start(&mut self, config: &Config) -> Result<Lsm6dsv16x, ImuError<Nack>> {
        Lsm6dsv16x::start(self, ADDR_LOW, config)
    }
}

impl I2cRegBus for Chip {
    type Error = Nack;

    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), Nack> {
        assert_eq!((addr, data.len()), (ADDR_LOW, 1));
        let index = self.writes.len();
        self.writes.push((reg, data[0]));
        if self.fail_write.is_some_and(|first| (first..first + self.fail_count).contains(&index)) {
            return Err(Nack);
        }
        if self.page_open() && reg != reg::FUNC_CFG_ACCESS {
            self.page[usize::from(reg)] = data[0];
        } else {
            self.main[usize::from(reg)] = data[0];
        }
        Ok(())
    }

    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), Nack> {
        assert_eq!(addr, ADDR_LOW);
        assert!(!self.page_open(), "main registers are hidden");
        if self.nack_reads {
            return Err(Nack);
        }
        if reg == reg::FIFO_TAG {
            assert_eq!(buf.len() % 7, 0);
            let words = buf.len() / 7;
            self.bursts.push(words);
            for (out, word) in buf.chunks_exact_mut(7).zip(self.fifo.drain(..words)) {
                out.copy_from_slice(&word);
            }
            return Ok(());
        }
        if reg == reg::CTRL3 && self.main[usize::from(reg)] & 1 != 0 {
            match self.reset_polls {
                0 => self.main[usize::from(reg)] = 0x44,
                _ => self.reset_polls -= 1,
            }
        }
        let first = usize::from(reg);
        buf.copy_from_slice(&self.main[first..first + buf.len()]);
        Ok(())
    }

    fn delay_us(&mut self, _us: u32) {}
}

const EXPECTED_START: [(u8, u8); 14] = [
    (0x12, 0x45),
    (0x12, 0x44),
    (0x15, 0x04),
    (0x17, 0x01),
    (0x10, 0x07),
    (0x11, 0x07),
    (0x01, 0x80),
    (0x5e, 0x5b),
    (0x04, 0x02),
    (0x44, 0x02),
    (0x66, 0x02),
    (0x01, 0x00),
    (0x09, 0x00),
    (0x0a, 0x06),
];

#[test]
fn start_writes_the_documented_sequence() {
    let mut chip = Chip::new();
    chip.start(&Config::default()).unwrap();
    assert_eq!(chip.writes, EXPECTED_START);

    let mut chip = Chip::new();
    // Bits that share a register with a range survive.
    chip.main[usize::from(reg::CTRL6)] = 0x30;
    chip.main[usize::from(reg::CTRL8)] = 0x80;
    let config = Config { gyro_range: GyroRange::Dps4000, fifo_gravity: true, fifo_gyro_bias: true, ..Config::default() };
    chip.start(&config).unwrap();
    assert_eq!(chip.main[usize::from(reg::CTRL6)], 0x3c);
    assert_eq!(chip.main[usize::from(reg::CTRL8)], 0x81);
    assert_eq!(chip.page[usize::from(reg::EMB_FUNC_FIFO_EN_A)], 0x32);
}

#[test]
fn an_unknown_chip_is_never_written() {
    let mut chip = Chip::new();
    chip.main[usize::from(reg::WHO_AM_I)] = 0x6c;
    assert_eq!(chip.start(&Config::default()).unwrap_err(), ImuError::WrongChipId(0x6c));
    assert!(chip.writes.is_empty());

    let mut chip = Chip::new();
    chip.nack_reads = true;
    assert_eq!(chip.start(&Config::default()).unwrap_err(), ImuError::Bus(Nack));
    assert!(chip.writes.is_empty());
}

#[test]
fn the_embedded_page_closes_whatever_fails() {
    // Every write of the start-up in turn, from opening the page to closing it.
    for failing in 0..EXPECTED_START.len() {
        let mut chip = Chip::new();
        chip.fail_write = Some(failing);
        let result = chip.start(&Config::default());
        assert!(!chip.page_open(), "write {failing}");
        if (6..=10).contains(&failing) {
            assert_eq!(result.unwrap_err(), ImuError::Bus(Nack));
            assert_eq!(chip.writes[failing + 1..], [(reg::FUNC_CFG_ACCESS, 0)]);
        } else {
            // A single failed close is repaired; any other failed write is reported.
            assert_eq!(result.is_ok(), failing == 11, "write {failing}");
        }
    }
    // A close that keeps failing is an error, also when everything else worked.
    let mut chip = Chip::new();
    (chip.fail_write, chip.fail_count) = (Some(11), 3);
    assert_eq!(chip.start(&Config::default()).unwrap_err(), ImuError::Bus(Nack));
}

#[test]
fn a_reset_that_never_ends_times_out() {
    let mut chip = Chip::new();
    chip.reset_polls = u32::MAX;
    assert_eq!(chip.start(&Config::default()).unwrap_err(), ImuError::ResetTimeout);
    assert_eq!(chip.writes, [(reg::CTRL3, 0x45)]);
}

#[test]
fn fusion_rates() {
    use FusionRate::*;
    assert_eq!([Hz15, Hz30, Hz60, Hz120, Hz240, Hz480].map(FusionRate::register), [0x43, 0x4b, 0x53, 0x5b, 0x63, 0x6b]);

    let slow = Config { accel_rate: SensorRate::Hz60, ..Config::default() };
    for config in [slow, Config { accel_rate: slow.gyro_rate, gyro_rate: SensorRate::Hz60, ..slow }] {
        let mut chip = Chip::new();
        assert_eq!(chip.start(&config).unwrap_err(), ImuError::SensorSlowerThanFusion);
        assert!(chip.writes.is_empty());
    }
    let equal = Config { accel_rate: SensorRate::Hz60, gyro_rate: SensorRate::Hz60, fusion_rate: Hz60, ..Config::default() };
    Chip::new().start(&equal).unwrap();
}

fn word(tag: u8, x: u16, y: u16, z: u16) -> [u8; 7] {
    let ([x0, x1], [y0, y1], [z0, z1]) = (x.to_le_bytes(), y.to_le_bytes(), z.to_le_bytes());
    // The low bits of the tag byte count words and must not matter.
    [tag << 3 | 0x05, x0, x1, y0, y1, z0, z1]
}

#[test]
fn fifo_drains_in_bounded_bursts() {
    let mut chip = Chip::new();
    let imu = chip.start(&Config::default()).unwrap();
    let mut samples = Vec::new();
    assert_eq!(imu.drain_fifo(&mut chip, &mut |s| samples.push(s)).unwrap(), FifoStatus::default());
    assert!(samples.is_empty() && chip.bursts.is_empty());

    chip.fifo = (0..259).map(|i| word(TAG_GRAVITY, i, 0, 0)).collect();
    chip.fifo[0] = word(TAG_GAME_ROTATION, 0x3800, 0xb400, 0x0000);
    chip.fifo[1] = word(TAG_GAME_ROTATION, 0x7e00, 0, 0);
    // 259 words need the ninth count bit; full and overrun are set.
    chip.main[usize::from(reg::FIFO_STATUS1)] = 3;
    chip.main[usize::from(reg::FIFO_STATUS1) + 1] = 0x61;
    let status = imu.drain_fifo(&mut chip, &mut |s| samples.push(s)).unwrap();
    assert_eq!(status, FifoStatus { words: 259, full: true, overrun: true, watermark: false });
    assert_eq!((samples.len(), chip.fifo.len()), (259, 0));
    // An overrun that is over by now shows only in the latched bit.
    chip.main[usize::from(reg::FIFO_STATUS1)] = 0;
    chip.main[usize::from(reg::FIFO_STATUS1) + 1] = 0x08;
    assert_eq!(imu.fifo_status(&mut chip).unwrap(), FifoStatus { overrun: true, ..FifoStatus::default() });
    assert_eq!((chip.bursts.len(), chip.bursts[0], chip.bursts[32]), (33, 8, 3));

    let Sample::GameRotation(q) = samples[0] else { panic!("{:?}", samples[0]) };
    assert_near(&[q.x, q.y, q.z, q.w], &[0.5, -0.25, 0.0, 0.6875f32.sqrt()]);
    assert_eq!(samples[1], Sample::BadRotation([0, 0x7e, 0, 0, 0, 0]));
    assert_eq!(samples[258], Sample::Raw { tag: TAG_GRAVITY, data: [2, 1, 0, 0, 0, 0] });
}

#[test]
fn half_precision() {
    for (half, value) in [
        (0x3800, 0.5f32),
        (0xb400, -0.25),
        (0x0000, 0.0),
        (0x8000, -0.0),
        (0x3c00, 1.0),
        (0x7bff, 65504.0),
        (0x0400, 1.0 / 16384.0),
        (0x0001, 1.0 / 16_777_216.0),
        (0x83ff, -1023.0 / 16_777_216.0),
        (0x7c00, f32::INFINITY),
        (0xfc00, f32::NEG_INFINITY),
    ] {
        assert_eq!(half_to_f32(half).to_bits(), value.to_bits(), "{half:#x}");
    }
    assert!(half_to_f32(0x7e00).is_nan());
}

#[test]
fn rotations_are_checked_and_normalised() {
    // Rounding can push the sum of squares just above 1; the real part is then 0.
    let q = Quaternion::from_imaginary(0.70751953, 0.70751953, 0.0).unwrap();
    assert_eq!(q.w, 0.0);
    assert_near(&[q.x * q.x + q.y * q.y], &[1.0]);
    for bad in [1.1, f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
        assert_eq!(Quaternion::from_imaginary(0.0, bad, 0.0), None);
    }
}

#[test]
fn square_root_matches_std() {
    for exponent in 0..255u32 {
        for fraction in [0, 1, 0x2a_aaaa, 0x40_0000, 0x7f_ffff] {
            let value = f32::from_bits(exponent << 23 | fraction);
            assert_eq!(sqrt_f32(value).to_bits(), value.sqrt().to_bits(), "{value:e}");
        }
    }
    assert_eq!(sqrt_f32(f32::INFINITY), f32::INFINITY);
    assert!(sqrt_f32(-1.0).is_nan() && sqrt_f32(f32::NAN).is_nan());
}

#[test]
fn gyro_in_rad_per_second() {
    for (range, full_scale_dps) in [(GyroRange::Dps125, 4.375f32), (GyroRange::Dps2000, 70.0), (GyroRange::Dps4000, 140.0)] {
        let mut chip = Chip::new();
        let imu = chip.start(&Config { gyro_range: range, ..Config::default() }).unwrap();
        // 1000, -1000 and 1.
        chip.main[0x22..0x28].copy_from_slice(&[0xe8, 0x03, 0x18, 0xfc, 1, 0]);
        let rad = full_scale_dps.to_radians();
        assert_near(&imu.read_gyro(&mut chip).unwrap(), &[rad, -rad, rad / 1000.0]);
    }
}

#[test]
fn one_reading_of_both_sensors() {
    let mut chip = Chip::new();
    let imu = chip.start(&Config::default()).unwrap();
    // 1 degree above 25, then 1000, -1000, 1 and 8192, -8192, 0.
    chip.main[0x20..0x2e].copy_from_slice(&[0x00, 0x01, 0xe8, 0x03, 0x18, 0xfc, 1, 0, 0x00, 0x20, 0x00, 0xe0, 0, 0]);
    for status in [0, 1, 2, 4, 5, 6] {
        chip.main[0x1e] = status;
        assert_eq!(imu.read_motion(&mut chip), Err(ImuError::NoSample), "status {status}");
    }
    // The motion is good without a new temperature, which is then not reported.
    chip.main[0x1e] = 3;
    let motion = imu.read_motion(&mut chip).unwrap();
    assert_eq!(motion.temp_c, None);
    chip.main[0x1e] = 7;
    assert_eq!(imu.read_motion(&mut chip), Ok(Motion { temp_c: Some(26.0), ..motion }));
    let rad = 70.0f32.to_radians();
    assert_near(&motion.gyro_rad_s, &[rad, -rad, rad / 1000.0]);
    assert_near(&motion.accel_g, &[0.999424, -0.999424, 0.0]);
    chip.nack_reads = true;
    assert_eq!(imu.read_motion(&mut chip), Err(ImuError::Bus(Nack)));
}

#[test]
fn gravity_in_the_sensor_frame() {
    let half = core::f32::consts::FRAC_1_SQRT_2;
    let at = |x, y, z| projected_gravity(Quaternion::from_imaginary(x, y, z).unwrap());
    assert_near(&at(0.0, 0.0, 0.0), &[0.0, 0.0, -1.0]);
    // Heading does not matter.
    assert_near(&at(0.0, 0.0, half), &[0.0, 0.0, -1.0]);
    // Rolled by +90 degrees about x, the sensor's y axis points up; by -90 degrees, down.
    assert_near(&at(half, 0.0, 0.0), &[0.0, -1.0, 0.0]);
    assert_near(&at(-half, 0.0, 0.0), &[0.0, 1.0, 0.0]);
    // Pitched by +90 degrees about y, the x axis points down.
    assert_near(&at(0.0, half, 0.0), &[1.0, 0.0, 0.0]);
    assert_near(&at(1.0, 0.0, 0.0), &[0.0, 0.0, 1.0]);
}

fn assert_near(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    for (a, b) in actual.iter().zip(expected) {
        assert!((a - b).abs() < 1e-5, "{actual:?} != {expected:?}");
    }
}
