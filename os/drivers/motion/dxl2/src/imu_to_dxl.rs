//! The `imu_to_dxl` board: the body's IMU as one more device on the servo bus.
//!
//! It answers reads of the addresses 0 to 143 and refuses any that goes further. A Sync Read that
//! takes the servos' voltage and temperature along, up to 146, therefore cannot list it.

pub const ID: u8 = 200;
/// Where its newest sample is.
pub const SAMPLE: u16 = 124;

/// A sample as the board has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawSample {
    /// In units of 17.5 mdps.
    pub gyro: [i16; 3],
    /// x, y and z of the attitude, a unit quaternion, as IEEE 754 binary16 numbers. Its w is never
    /// negative, and left out.
    pub rotation: [u16; 3],
    /// In units of 1/8192 g.
    pub accel: [i16; 3],
    /// Counts the samples, some 120 a second.
    pub seq: u16,
}

const _: () = assert!(size_of::<RawSample>() == RawSample::BYTES && !core::mem::needs_drop::<RawSample>());

impl RawSample {
    pub const BYTES: usize = 20;
    /// 17.5 mdps.
    pub const GYRO_RAD_S: f32 = 0.0175 * core::f32::consts::PI / 180.0;
    /// 1/8192 g.
    pub const ACCEL_G: f32 = 1.0 / 8192.0;

    pub fn parse(bytes: &[u8; Self::BYTES]) -> Self {
        let word = |n: usize| u16::from_le_bytes([bytes[2 * n], bytes[2 * n + 1]]);
        let three = |n: usize| [word(n), word(n + 1), word(n + 2)];
        Self { gyro: three(0).map(|v| v as i16), rotation: three(3), accel: three(6).map(|v| v as i16), seq: word(9) }
    }

    pub fn gyro_rad_s(&self) -> [f32; 3] {
        self.gyro.map(|v| f32::from(v) * Self::GYRO_RAD_S)
    }

    pub fn accel_g(&self) -> [f32; 3] {
        self.accel.map(|v| f32::from(v) * Self::ACCEL_G)
    }
}
