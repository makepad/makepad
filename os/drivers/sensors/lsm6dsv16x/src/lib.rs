//! ST LSM6DSV16X: six-axis IMU with orientation fused on the chip, over I2C.
//!
//! Written from `os/docs/hw/rk3566/microduck-peripherals.md` (registers, start-up, FIFO words) and
//! `os/docs/hw/rk3566/microduck-face-board-v1.md` (nothing is written before the chip is known).
//!
//! The driver does not own the bus: each call borrows it, so one owner can serialise the IMU with
//! the other devices on the same wires.
//!
//! DOD budget:
//! - Layout: one fixed stack buffer of `MAX_BURST_WORDS * 7` bytes; samples are small and `Copy`.
//! - Alloc/lock: none. The crate does not link `alloc`.
//! - Reuse: one FIFO drain for every kind of sample.
//! - Forbid: sample queues, unbounded waits, per-byte bus transfers.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod math;

#[cfg(test)]
mod tests;

pub use math::{projected_gravity, Quaternion};

/// 7-bit address with SA0 low, and high.
pub const ADDR_LOW: u8 = 0x6a;
pub const ADDR_HIGH: u8 = 0x6b;
pub const CHIP_ID: u8 = 0x70;

pub mod reg {
    pub const FUNC_CFG_ACCESS: u8 = 0x01;
    pub const FIFO_CTRL3: u8 = 0x09;
    pub const FIFO_CTRL4: u8 = 0x0a;
    pub const WHO_AM_I: u8 = 0x0f;
    pub const CTRL1: u8 = 0x10;
    pub const CTRL2: u8 = 0x11;
    pub const CTRL3: u8 = 0x12;
    pub const CTRL6: u8 = 0x15;
    pub const CTRL8: u8 = 0x17;
    pub const FIFO_STATUS1: u8 = 0x1b;
    pub const STATUS: u8 = 0x1e;
    /// Temperature, then the gyroscope from 0x22 and the accelerometer from 0x28.
    pub const TEMP_LOW: u8 = 0x20;
    pub const GYRO_X_LOW: u8 = 0x22;
    pub const FIFO_TAG: u8 = 0x78;

    // On the embedded function page, which hides the registers above while it is open.
    pub const EMB_FUNC_EN_A: u8 = 0x04;
    pub const EMB_FUNC_FIFO_EN_A: u8 = 0x44;
    pub const SFLP_ODR: u8 = 0x5e;
    pub const EMB_FUNC_INIT_A: u8 = 0x66;
}

const PAGE_OPEN: u8 = 0x80;
const PAGE_CLOSED: u8 = 0x00;
const SW_RESET: u8 = 0x01;
/// Block data update and address increment.
const BDU_IF_INC: u8 = 0x44;
const FIFO_CONTINUOUS: u8 = 0x06;
/// The fusion bit of EMB_FUNC_EN_A, EMB_FUNC_FIFO_EN_A and EMB_FUNC_INIT_A.
const FUSION: u8 = 0x02;
const FIFO_GRAVITY: u8 = 0x10;
const FIFO_GYRO_BIAS: u8 = 0x20;

/// STATUS: new data of the accelerometer and the gyroscope.
const MOTION_READY: u8 = 0x03;
/// STATUS: a new temperature.
const TEMP_READY: u8 = 0x04;

const RESET_POLLS: u32 = 100;
const RESET_POLL_US: u32 = 100;
const CLOSE_ATTEMPTS: u32 = 3;

pub const TAG_GAME_ROTATION: u8 = 0x13;
pub const TAG_GYRO_BIAS: u8 = 0x16;
pub const TAG_GRAVITY: u8 = 0x17;

/// From `start` until both sensors can be trusted.
pub const SETTLE_US: u32 = 100_000;

const WORD: usize = 7;
/// FIFO words read in one transfer. Eight take about 1.4 ms at 400 kHz.
pub const MAX_BURST_WORDS: usize = 8;

/// Register access over I2C. The board implements it.
pub trait I2cRegBus {
    type Error;
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), Self::Error>;
    /// Sends `reg`, then a repeated start, then reads `buf`.
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), Self::Error>;
    fn delay_us(&mut self, us: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImuError<E> {
    Bus(E),
    /// WHO_AM_I returned this instead of `CHIP_ID`. Nothing was written.
    WrongChipId(u8),
    ResetTimeout,
    /// The accelerometer or the gyroscope has no new sample.
    NoSample,
    /// Both sensors must run at least as fast as the fusion. Nothing was written.
    SensorSlowerThanFusion,
}

/// Rate of the accelerometer and the gyroscope, by register code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum SensorRate {
    Hz15 = 3,
    Hz30 = 4,
    Hz60 = 5,
    Hz120 = 6,
    Hz240 = 7,
    Hz480 = 8,
    Hz960 = 9,
}

/// Rate of the on-chip fusion, by register code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FusionRate {
    Hz15 = 0,
    Hz30 = 1,
    Hz60 = 2,
    Hz120 = 3,
    Hz240 = 4,
    Hz480 = 5,
}

impl FusionRate {
    /// The SFLP_ODR value. Bits 6, 1 and 0 must stay 1, bits 7 and 2 must stay 0.
    pub const fn register(self) -> u8 {
        0x43 | (self as u8) << 3
    }

    const fn slowest_sensor(self) -> SensorRate {
        match self {
            Self::Hz15 => SensorRate::Hz15,
            Self::Hz30 => SensorRate::Hz30,
            Self::Hz60 => SensorRate::Hz60,
            Self::Hz120 => SensorRate::Hz120,
            Self::Hz240 => SensorRate::Hz240,
            Self::Hz480 => SensorRate::Hz480,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GyroRange {
    Dps125 = 0,
    Dps250 = 1,
    Dps500 = 2,
    Dps1000 = 3,
    Dps2000 = 4,
    Dps4000 = 12,
}

impl GyroRange {
    pub const fn mdps_per_bit(self) -> f32 {
        match self {
            Self::Dps125 => 4.375,
            Self::Dps250 => 8.75,
            Self::Dps500 => 17.5,
            Self::Dps1000 => 35.0,
            Self::Dps2000 => 70.0,
            Self::Dps4000 => 140.0,
        }
    }

    pub const fn rad_s_per_bit(self) -> f32 {
        (self.mdps_per_bit() as f64 * core::f64::consts::PI / 180_000.0) as f32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AccelRange {
    G2 = 0,
    G4 = 1,
    G8 = 2,
    G16 = 3,
}

impl AccelRange {
    pub const fn g_per_bit(self) -> f32 {
        match self {
            Self::G2 => 0.000_061,
            Self::G4 => 0.000_122,
            Self::G8 => 0.000_244,
            Self::G16 => 0.000_488,
        }
    }
}

/// One reading of both sensors, in the chip's axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Motion {
    pub accel_g: [f32; 3],
    pub gyro_rad_s: [f32; 3],
    /// `None` if the chip has no new one: it measures this less often than motion.
    pub temp_c: Option<f32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub accel_rate: SensorRate,
    pub gyro_rate: SensorRate,
    pub fusion_rate: FusionRate,
    pub accel_range: AccelRange,
    pub gyro_range: GyroRange,
    /// Also put the gravity vector, or the gyroscope bias, in the FIFO.
    pub fifo_gravity: bool,
    pub fifo_gyro_bias: bool,
}

impl Default for Config {
    /// Fusion at 120 Hz with the sensors at twice that.
    fn default() -> Self {
        Self {
            accel_rate: SensorRate::Hz240,
            gyro_rate: SensorRate::Hz240,
            fusion_rate: FusionRate::Hz120,
            accel_range: AccelRange::G4,
            gyro_range: GyroRange::Dps2000,
            fifo_gravity: false,
            fifo_gyro_bias: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FifoStatus {
    /// Words waiting when the status was read.
    pub words: u16,
    pub full: bool,
    /// The oldest words were lost, now or since the last status read. Those that remain are good.
    pub overrun: bool,
    pub watermark: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sample {
    GameRotation(Quaternion),
    /// A game rotation word that is not a rotation: not finite, or its norm is far from 1.
    BadRotation([u8; 6]),
    /// Any other word, undecoded.
    Raw { tag: u8, data: [u8; 6] },
}

const _: () = assert!(core::mem::size_of::<Sample>() <= 20 && !core::mem::needs_drop::<Sample>());

impl Sample {
    pub fn decode(tag_byte: u8, data: [u8; 6]) -> Self {
        let tag = tag_byte >> 3;
        if tag != TAG_GAME_ROTATION {
            return Self::Raw { tag, data };
        }
        let [x0, x1, y0, y1, z0, z1] = data;
        let half = |low, high| math::half_to_f32(u16::from_le_bytes([low, high]));
        match Quaternion::from_imaginary(half(x0, x1), half(y0, y1), half(z0, z1)) {
            Some(rotation) => Self::GameRotation(rotation),
            None => Self::BadRotation(data),
        }
    }
}

/// A chip that was identified and set up.
#[derive(Clone, Copy, Debug)]
pub struct Lsm6dsv16x {
    addr: u8,
    accel_range: AccelRange,
    gyro_range: GyroRange,
}

impl Lsm6dsv16x {
    /// Identifies the chip at `addr`, resets it and starts the fusion. Unless WHO_AM_I matches,
    /// nothing is written: another device may live at this address.
    pub fn start<B: I2cRegBus>(bus: &mut B, addr: u8, config: &Config) -> Result<Self, ImuError<B::Error>> {
        if config.accel_rate.min(config.gyro_rate) < config.fusion_rate.slowest_sensor() {
            return Err(ImuError::SensorSlowerThanFusion);
        }
        let id = read_byte(bus, addr, reg::WHO_AM_I)?;
        if id != CHIP_ID {
            return Err(ImuError::WrongChipId(id));
        }
        reset(bus, addr)?;
        write_byte(bus, addr, reg::CTRL3, BDU_IF_INC)?;
        update(bus, addr, reg::CTRL6, 0x0f, config.gyro_range as u8)?;
        update(bus, addr, reg::CTRL8, 0x03, config.accel_range as u8)?;
        // The mode field above the rate stays 0: high performance.
        write_byte(bus, addr, reg::CTRL1, config.accel_rate as u8)?;
        write_byte(bus, addr, reg::CTRL2, config.gyro_rate as u8)?;

        let mut fifo = FUSION;
        if config.fifo_gravity {
            fifo |= FIFO_GRAVITY;
        }
        if config.fifo_gyro_bias {
            fifo |= FIFO_GYRO_BIAS;
        }
        with_embedded_page(bus, addr, |bus| {
            write_byte(bus, addr, reg::SFLP_ODR, config.fusion_rate.register())?;
            write_byte(bus, addr, reg::EMB_FUNC_EN_A, FUSION)?;
            write_byte(bus, addr, reg::EMB_FUNC_FIFO_EN_A, fifo)?;
            write_byte(bus, addr, reg::EMB_FUNC_INIT_A, FUSION)
        })?;

        // No raw samples in the FIFO: only what the fusion puts there.
        write_byte(bus, addr, reg::FIFO_CTRL3, 0)?;
        write_byte(bus, addr, reg::FIFO_CTRL4, FIFO_CONTINUOUS)?;
        Ok(Self { addr, accel_range: config.accel_range, gyro_range: config.gyro_range })
    }

    pub fn fifo_status<B: I2cRegBus>(&self, bus: &mut B) -> Result<FifoStatus, ImuError<B::Error>> {
        let mut status = [0; 2];
        bus.read_reg(self.addr, reg::FIFO_STATUS1, &mut status).map_err(ImuError::Bus)?;
        let [count, flags] = status;
        Ok(FifoStatus {
            words: u16::from_le_bytes([count, flags & 1]),
            full: flags & 0x20 != 0,
            // Bit 6 is the present state, bit 3 the latched one: AN5763, 9.2.8.
            overrun: flags & 0x48 != 0,
            watermark: flags & 0x80 != 0,
        })
    }

    /// Reads the words that wait now, oldest first, in bursts of up to `MAX_BURST_WORDS`. Words
    /// that arrive meanwhile are left for the next call.
    ///
    /// VERIFY ON HARDWARE: a burst relies on the address going back from 0x7e to 0x78 after each
    /// word. If it does not, the tags after the first in a burst are wrong.
    pub fn drain_fifo<B: I2cRegBus>(&self, bus: &mut B, on_sample: &mut dyn FnMut(Sample)) -> Result<FifoStatus, ImuError<B::Error>> {
        let status = self.fifo_status(bus)?;
        let mut left = usize::from(status.words);
        let mut buf = [0u8; MAX_BURST_WORDS * WORD];
        while left > 0 {
            let words = left.min(MAX_BURST_WORDS);
            let burst = &mut buf[..words * WORD];
            bus.read_reg(self.addr, reg::FIFO_TAG, burst).map_err(ImuError::Bus)?;
            for word in burst.chunks_exact(WORD) {
                if let &[tag, d0, d1, d2, d3, d4, d5] = word {
                    on_sample(Sample::decode(tag, [d0, d1, d2, d3, d4, d5]));
                }
            }
            left -= words;
        }
        Ok(status)
    }

    /// Angular rate about x, y and z in rad/s.
    pub fn read_gyro<B: I2cRegBus>(&self, bus: &mut B) -> Result<[f32; 3], ImuError<B::Error>> {
        let mut raw = [0; 6];
        bus.read_reg(self.addr, reg::GYRO_X_LOW, &mut raw).map_err(ImuError::Bus)?;
        Ok(axes(raw, self.gyro_range.rad_s_per_bit()))
    }

    /// Reads both sensors in one transfer, if both have a new sample, and the temperature with them. Right
    /// after `start` they have not settled yet: see `SETTLE_US`.
    pub fn read_motion<B: I2cRegBus>(&self, bus: &mut B) -> Result<Motion, ImuError<B::Error>> {
        let status = read_byte(bus, self.addr, reg::STATUS)?;
        if status & MOTION_READY != MOTION_READY {
            return Err(ImuError::NoSample);
        }
        let mut raw = [0; 14];
        bus.read_reg(self.addr, reg::TEMP_LOW, &mut raw).map_err(ImuError::Bus)?;
        let [t0, t1, gx0, gx1, gy0, gy1, gz0, gz1, ax0, ax1, ay0, ay1, az0, az1] = raw;
        Ok(Motion {
            accel_g: axes([ax0, ax1, ay0, ay1, az0, az1], self.accel_range.g_per_bit()),
            gyro_rad_s: axes([gx0, gx1, gy0, gy1, gz0, gz1], self.gyro_range.rad_s_per_bit()),
            temp_c: (status & TEMP_READY != 0).then(|| 25.0 + f32::from(i16::from_le_bytes([t0, t1])) / 256.0),
        })
    }
}

fn axes([x0, x1, y0, y1, z0, z1]: [u8; 6], scale: f32) -> [f32; 3] {
    [[x0, x1], [y0, y1], [z0, z1]].map(|axis| f32::from(i16::from_le_bytes(axis)) * scale)
}

fn read_byte<B: I2cRegBus>(bus: &mut B, addr: u8, reg: u8) -> Result<u8, ImuError<B::Error>> {
    let mut value = [0];
    bus.read_reg(addr, reg, &mut value).map_err(ImuError::Bus)?;
    Ok(value[0])
}

fn write_byte<B: I2cRegBus>(bus: &mut B, addr: u8, reg: u8, value: u8) -> Result<(), ImuError<B::Error>> {
    bus.write_reg(addr, reg, &[value]).map_err(ImuError::Bus)
}

fn update<B: I2cRegBus>(bus: &mut B, addr: u8, reg: u8, mask: u8, value: u8) -> Result<(), ImuError<B::Error>> {
    let old = read_byte(bus, addr, reg)?;
    write_byte(bus, addr, reg, old & !mask | value)
}

fn reset<B: I2cRegBus>(bus: &mut B, addr: u8) -> Result<(), ImuError<B::Error>> {
    update(bus, addr, reg::CTRL3, SW_RESET, SW_RESET)?;
    let mut last = Err(ImuError::ResetTimeout);
    for _ in 0..RESET_POLLS {
        bus.delay_us(RESET_POLL_US);
        // A chip in reset may not acknowledge, so a bus error counts only if it lasts.
        last = match read_byte(bus, addr, reg::CTRL3) {
            Ok(value) if value & SW_RESET == 0 => return Ok(()),
            Ok(_) => Err(ImuError::ResetTimeout),
            Err(error) => Err(error),
        };
    }
    last
}

/// Runs `body` with the embedded function page open. Closes the page on every path, also when
/// opening it failed, as that write may have reached the chip. An open page hides WHO_AM_I and
/// all main registers, so a failed close is tried again. The error of `body` comes first.
fn with_embedded_page<B: I2cRegBus>(
    bus: &mut B,
    addr: u8,
    body: impl FnOnce(&mut B) -> Result<(), ImuError<B::Error>>,
) -> Result<(), ImuError<B::Error>> {
    let result = write_byte(bus, addr, reg::FUNC_CFG_ACCESS, PAGE_OPEN).and_then(|()| body(bus));
    let mut closed = write_byte(bus, addr, reg::FUNC_CFG_ACCESS, PAGE_CLOSED);
    for _ in 1..CLOSE_ATTEMPTS {
        if closed.is_ok() {
            break;
        }
        closed = write_byte(bus, addr, reg::FUNC_CFG_ACCESS, PAGE_CLOSED);
    }
    result.and(closed)
}
