//! GC2093 register access: 16-bit addresses sent high byte first, 8-bit values.

use crate::{CameraError, MclkSource, ReceiverConfig, GPLL_HZ};

pub const GC2093_ADDRESS: u8 = 0x37;
pub const GC2093_CHIP_ID: u16 = 0x2093;
const CHIP_ID_HIGH: u16 = 0x03f0;
const CHIP_ID_LOW: u16 = 0x03f1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum I2cError {
    Nack,
    Bus,
    Timeout,
}

/// The camera's I2C bus, at 400 kHz or below. Called only once the pad voltage is proven.
pub trait CameraI2c {
    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<(), I2cError>;
    /// Writes `out`, then reads `input` after a repeated start.
    fn write_read(&mut self, address: u8, out: &[u8], input: &mut [u8]) -> Result<(), I2cError>;
}

pub(crate) fn read_register(i2c: &mut impl CameraI2c, register: u16) -> Result<u8, CameraError> {
    let mut value = [0];
    i2c.write_read(GC2093_ADDRESS, &register.to_be_bytes(), &mut value).map_err(CameraError::I2c)?;
    Ok(value[0])
}

pub(crate) fn write_register(i2c: &mut impl CameraI2c, register: u16, value: u8) -> Result<(), CameraError> {
    let [high, low] = register.to_be_bytes();
    i2c.write(GC2093_ADDRESS, &[high, low, value]).map_err(CameraError::I2c)
}

/// What a sensor configuration was made for. It holds for these values only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRequirements {
    pub mclk_hz: u32,
    pub receiver: ReceiverConfig,
}

/// A sensor's own registers, behind [`crate::Camera::start_stream`] and [`crate::Camera::stop_stream`].
/// Write only registers whose meaning is established by a permitted source.
pub trait SensorControl {
    /// Fails if this configuration is not established.
    fn requirements(&self) -> Result<StreamRequirements, CameraError>;
    /// Reads the chip ID. Never writes a sensor register.
    fn probe_id(&mut self, i2c: &mut impl CameraI2c) -> Result<u16, CameraError>;
    /// Configures the sensor and starts its stream.
    fn start_stream(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError>;
    /// Stops the stream, also after a start that got only part of the way.
    fn stop_stream(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError>;
}

/// The GC2093 as far as it is known: it can be identified but not streamed, because the meaning of its
/// PLL, timing, window and stream registers is not established.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gc2093;

impl SensorControl for Gc2093 {
    fn requirements(&self) -> Result<StreamRequirements, CameraError> {
        Err(CameraError::StreamUnknown)
    }

    fn probe_id(&mut self, i2c: &mut impl CameraI2c) -> Result<u16, CameraError> {
        Ok(u16::from_be_bytes([read_register(i2c, CHIP_ID_HIGH)?, read_register(i2c, CHIP_ID_LOW)?]))
    }

    fn start_stream(&mut self, _: &mut impl CameraI2c) -> Result<(), CameraError> {
        Err(CameraError::StreamUnknown)
    }

    fn stop_stream(&mut self, _: &mut impl CameraI2c) -> Result<(), CameraError> {
        Err(CameraError::StreamUnknown)
    }
}

// The registers of the specification's table "Expected registers". A word lies high byte first.
const EXPOSURE_LINES: u16 = 0x0003;
const LINE_LENGTH_HALF: u16 = 0x0005;
const ARRAY_HEIGHT: u16 = 0x000d;
const ARRAY_WIDTH: u16 = 0x000f;
const MIRROR_FLIP: u16 = 0x0017;
const STREAM: u16 = 0x003e;
const FRAME_LENGTH_LINES: u16 = 0x0041;
const WINDOW_ENABLE: u16 = 0x0190;
const WINDOW_Y: u16 = 0x0191;
const WINDOW_X: u16 = 0x0193;
const WINDOW_HEIGHT: u16 = 0x0195;
const WINDOW_WIDTH: u16 = 0x0197;
const PLL_MULTIPLIER: u16 = 0x03f8;
/// The exposure that a start sets, in lines: 8 below the frame's length.
pub const START_EXPOSURE: u16 = 1346;
/// What [`Gc2093Minimal::set_exposure`] takes. It stays below the frame's length, or the frame rate drops.
pub const EXPOSURE_MIN: u16 = 100;
pub const EXPOSURE_MAX: u16 = 1340;
const STREAM_ON: u8 = 0x91;
/// What the stock system leaves when it stops the stream: bit 7 alone is cleared.
const STREAM_OFF: u8 = 0x11;

/// The clocks: 27 MHz x 44 = 1188 MHz, which is 594 Mbit/s on each of two lanes. Only the multiplier's
/// meaning is known.
const CLOCKS: [(u16, u8); 7] =
    [(0x03f4, 0x36), (0x03f5, 0xc0), (0x03f6, 0x0a), (0x03f7, 0x01), (PLL_MULTIPLIER, 44), (0x03f9, 0x10), (0x03fc, 0x8e)];
/// Timing, readout and output window in lines and pixels.
const GEOMETRY: [(u16, u16); 9] = [
    (EXPOSURE_LINES, START_EXPOSURE),
    (LINE_LENGTH_HALF, 2200 / 2),
    (FRAME_LENGTH_LINES, 1354),
    (ARRAY_HEIGHT, 1088),
    (ARRAY_WIDTH, 1932),
    (WINDOW_Y, 2),
    (WINDOW_X, 3),
    (WINDOW_HEIGHT, 1080),
    (WINDOW_WIDTH, 1920),
];
/// The two-lane link. What the single bits do is not known.
const LINK: [(u16, u8); 6] = [(0x0181, 0x2f), (0x0183, 0x09), (0x0187, 0x53), (0x0189, 0x03), (0x018a, 0x1e), (0x018c, 0x10)];
/// Neither mirrored nor flipped, and the output window on.
const MODES: [(u16, u8); 2] = [(MIRROR_FLIP, 0x80), (WINDOW_ENABLE, 0x01)];

/// The GC2093 at 1920x1080 RAW10, 2200 x 1354 clocks per frame, from a 27 MHz clock: the experiment of gates
/// 2b and 2c.
///
/// It writes the functional registers of the specification and no others, with the values that were observed on
/// our own robot. That these start a stream out of a reset is **not established**; the bring-up is to show it.
/// The gain and test pattern registers keep their reset values, as the specification has no neutral ones.
///
/// One value is for one time that the sensor is powered: a reset undoes the configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gc2093Minimal {
    receiver: ReceiverConfig,
    is_configured: bool,
}

impl Gc2093Minimal {
    /// `receiver` is what the receiver is to be set to for this sensor.
    pub const fn new(receiver: ReceiverConfig) -> Self {
        Self { receiver, is_configured: false }
    }

    /// Every register but the stream's, with its value, in the order of the writes.
    pub fn settings() -> impl Iterator<Item = (u16, u8)> {
        let geometry = GEOMETRY.into_iter().flat_map(|(register, value)| {
            let [high, low] = value.to_be_bytes();
            [(register, high), (register + 1, low)]
        });
        CLOCKS.into_iter().chain(geometry).chain(MODES).chain(LINK)
    }

    /// Writes all [`Self::settings`] to a sensor that does not stream. [`SensorControl::start_stream`] does it
    /// if nobody has before.
    pub fn configure(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError> {
        for (register, value) in Self::settings() {
            write_register(i2c, register, value)?;
        }
        self.is_configured = true;
        Ok(())
    }

    /// Exposes for `lines`, kept between [`EXPOSURE_MIN`] and [`EXPOSURE_MAX`], from one of the next frames on.
    /// Returns what was set. The two halves go out one after the other, so one frame may get a mix of old and new.
    pub fn set_exposure(&self, i2c: &mut impl CameraI2c, lines: u16) -> Result<u16, CameraError> {
        let lines = lines.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        let [high, low] = lines.to_be_bytes();
        write_register(i2c, EXPOSURE_LINES, high)?;
        write_register(i2c, EXPOSURE_LINES + 1, low)?;
        Ok(lines)
    }
}

impl SensorControl for Gc2093Minimal {
    fn requirements(&self) -> Result<StreamRequirements, CameraError> {
        Ok(StreamRequirements { mclk_hz: MclkSource::Gpll27Mhz { gpll_hz: GPLL_HZ }.hz(), receiver: self.receiver })
    }

    fn probe_id(&mut self, i2c: &mut impl CameraI2c) -> Result<u16, CameraError> {
        Gc2093.probe_id(i2c)
    }

    fn start_stream(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError> {
        if !self.is_configured {
            self.configure(i2c)?;
        }
        write_register(i2c, STREAM, STREAM_ON)
    }

    fn stop_stream(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError> {
        write_register(i2c, STREAM, STREAM_OFF)
    }
}

/// Fails unless the sensor says that it is a GC2093.
pub(crate) fn identify(sensor: &mut impl SensorControl, i2c: &mut impl CameraI2c) -> Result<(), CameraError> {
    let id = sensor.probe_id(i2c)?;
    if id == GC2093_CHIP_ID { Ok(()) } else { Err(CameraError::WrongChipId(id)) }
}
