//! The one owner of the MicroDuck's I2C3, rk3566.microduck-face-board-v1 "I2C devices": the green
//! heartbeat, the face LEDs and the head's IMU take turns here. A chip that is missing or fails
//! is left alone, and the others go on. The PMIC is on I2C0, which nothing here can reach.
#![forbid(unsafe_code)]

use super::{microduck::{self, Aw2023, GreenLed}, wiring};
use lsm6dsv16x::{Config, FusionRate, I2cRegBus, ImuError, Lsm6dsv16x, Motion, Sample, SensorRate, ADDR_LOW, CHIP_ID, SETTLE_US};
use makepad_os_rk3399_soc::{i2c::{I2c, I2cBus}, mmio::MmioSpace, SocError, SocResult};

/// A phase moves up to 35 bytes, which take 0.84 ms.
const PHASE_TIMEOUT_US: u64 = 2_000;
/// The distance sensor's address. Whether one is fitted, and on this bus, is unknown.
const DISTANCE_SENSOR: u8 = 0x29;

/// The red light that is on while the camera streams.
pub const CAMERA_LIGHT: u8 = 9;
/// The blue light that is on while the kernel is on trial, and its level: a quarter of the current limit.
const GLOW: u8 = 6;
const GLOW_LEVEL: u8 = 0x40;

/// The AW21009 with its nine LEDs. Registers from the datasheet of the G variant, V1.3.
mod aw21009 {
    /// Also the address of the PMIC on I2C0: an address means nothing without its bus.
    pub const ADDR: u8 = 0x20;
    /// Bit 0 enables the chip. The rest stays 0: 8-bit brightness.
    pub const GLOBAL_CONTROL: u8 = 0x20;
    /// The low brightness byte of channel 1. Each channel has two.
    pub const BRIGHTNESS: u8 = 0x21;
    /// A write of 0 applies new brightness and current values.
    pub const UPDATE: u8 = 0x45;
    /// The current share of channel 1.
    pub const SCALING: u8 = 0x46;
    pub const GLOBAL_CURRENT: u8 = 0x58;
    /// Reads the ID. A write of 0 resets the chip.
    pub const RESET: u8 = 0x70;
    pub const ID: u8 = 0x12;
    pub const RESET_US: u64 = 2_000;
    pub const ENABLE_US: u64 = 200;
    pub const CHANNELS: u8 = 9;
    /// 32/256 of the maximum, which is 40 mA with the datasheet's 4 kohm resistor: 5 mA, as for
    /// the AW2023. The board's resistor is unknown.
    pub const CURRENT: u8 = 0x20;
}

/// The face LEDs after a reset, and what channels 1 to 9 show.
struct FaceLeds {
    levels: [u8; aw21009::CHANNELS as usize],
}

impl FaceLeds {
    /// Sets the current limit while every LED is dark. Writes nothing to another chip.
    fn start<M: MmioSpace>(io: &M, bus: &mut I2c<M>) -> SocResult<Self> {
        use aw21009::*;
        if bus.read_u8(ADDR, RESET)? != ID { return Err(SocError::NoDevice); }
        bus.write_u8(ADDR, RESET, 0)?;
        io.delay_us(RESET_US);
        bus.write_u8(ADDR, GLOBAL_CONTROL, 1)?;
        io.delay_us(ENABLE_US);
        bus.write_u8(ADDR, GLOBAL_CURRENT, CURRENT)?;
        for n in 0..CHANNELS { bus.write_u8(ADDR, SCALING + n, 0xff)?; }
        bus.write_u8(ADDR, UPDATE, 0)?;
        Ok(Self { levels: [0; CHANNELS as usize] })
    }

    /// Shows `level` on `channel`. Sends nothing if it already does.
    fn set<M: MmioSpace>(&mut self, bus: &mut I2c<M>, channel: u8, level: u8) -> SocResult<()> {
        let index = channel.wrapping_sub(1);
        let shown = self.levels.get_mut(usize::from(index)).ok_or(SocError::InvalidArg)?;
        if *shown == level { return Ok(()); }
        bus.write_u8(aw21009::ADDR, aw21009::BRIGHTNESS + 2 * index, level)?;
        bus.write_u8(aw21009::ADDR, aw21009::UPDATE, 0)?;
        *shown = level;
        Ok(())
    }
}

/// The IMU driver's view of the bus, for one call.
struct ImuBus<'a, M: MmioSpace> {
    io: &'a M,
    bus: &'a mut I2c<M>,
}

impl<M: MmioSpace> I2cRegBus for ImuBus<'_, M> {
    type Error = SocError;
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> SocResult<()> { self.bus.write_reg(addr, reg, data) }
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> SocResult<()> { self.bus.read_reg(addr, reg, buf) }
    fn delay_us(&mut self, us: u32) { self.io.delay_us(u64::from(us)); }
}

/// The head's orientation, w first, and its angular rate in rad/s.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImuSample {
    pub rotation: [f32; 4],
    pub gyro: [f32; 3],
}

/// 60 Hz of fused orientation, as the stock system reads it.
const IMU: Config = Config {
    accel_rate: SensorRate::Hz120, gyro_rate: SensorRate::Hz120, fusion_rate: FusionRate::Hz60,
    accel_range: lsm6dsv16x::AccelRange::G4, gyro_range: lsm6dsv16x::GyroRange::Dps2000, fifo_gravity: false, fifo_gyro_bias: false,
};
/// An older sample is no longer reported.
pub const IMU_STALE_NS: u64 = 100_000_000;
/// So many failed reads in a row end the traffic to it.
pub const IMU_FAULTS: u8 = 5;

struct HeadImu {
    chip: Lsm6dsv16x,
    faults: u8,
    /// The newest sample and its time.
    newest: Option<(ImuSample, u64)>,
}

impl HeadImu {
    fn read<M: MmioSpace>(&mut self, bus: &mut ImuBus<M>, now_ns: u64) -> Result<(), ImuError<SocError>> {
        let mut rotation = None;
        self.chip.drain_fifo(bus, &mut |sample| if let Sample::GameRotation(q) = sample { rotation = Some([q.w, q.x, q.y, q.z]) })?;
        let gyro = self.chip.read_gyro(bus)?;
        if let Some(rotation) = rotation { self.newest = Some((ImuSample { rotation, gyro }, now_ns)); }
        Ok(())
    }
}

/// What the head's IMU said when asked once.
pub struct ImuProbe(pub Result<Motion, ImuError<SocError>>);

impl core::fmt::Display for ImuProbe {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match &self.0 {
            Ok(m) => {
                write!(f, "LSM6DSV16X who_am_i={CHIP_ID:#04x} addr={ADDR_LOW:#04x} accel={:.3?} g gyro={:.3?} rad/s temp=", m.accel_g, m.gyro_rad_s)?;
                match m.temp_c { Some(temp) => write!(f, "{temp:.1} C"), None => f.write_str("not ready") }
            }
            Err(ImuError::WrongChipId(id)) => write!(f, "none, who_am_i={id:#04x} addr={ADDR_LOW:#04x}, not written to"),
            Err(e) => write!(f, "no sample, addr={ADDR_LOW:#04x}: {e:?}"),
        }
    }
}

/// Whether the face glows.
pub struct FaceGlow(pub SocResult<()>);

impl core::fmt::Display for FaceGlow {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self.0 {
            Ok(()) => write!(f, "AW21009G ok (gb_blue={GLOW_LEVEL:#04x})"),
            Err(e) => write!(f, "err({e:?})"),
        }
    }
}

/// Who else is on the bus, asked by reads alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadIds {
    /// What the ID register of the face LEDs' chip reads.
    pub aw21009: SocResult<u8>,
    /// Whether something acknowledges the distance sensor's address. `Err` if the bus failed.
    pub distance_sensor: SocResult<bool>,
}

impl HeadIds {
    fn read<M: MmioSpace>(bus: &mut I2c<M>) -> Self {
        let aw21009 = bus.read_u8(aw21009::ADDR, aw21009::RESET);
        let distance_sensor = match bus.read_plain(DISTANCE_SENSOR, &mut [0]) {
            Ok(()) => Ok(true),
            Err(SocError::Nak) => Ok(false),
            Err(e) => Err(e),
        };
        Self { aw21009, distance_sensor }
    }
}

impl core::fmt::Display for HeadIds {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self.aw21009 {
            Ok(id) => write!(f, "aw21009=Ok({id:#04x})")?,
            Err(e) => write!(f, "aw21009=Err({e:?})")?,
        }
        match self.distance_sensor {
            Ok(answers) => write!(f, " distance_{DISTANCE_SENSOR:#04x}={answers}"),
            Err(e) => write!(f, " distance_{DISTANCE_SENSOR:#04x}=Err({e:?})"),
        }
    }
}

/// Identifies the head's IMU, starts it and reads it once, asks who else is there without writing to
/// them, then lights the face a little if its chip is the right one. It runs between two beats of the
/// heartbeat, which goes on in the bus it returns. `None` if the bus cannot be opened. Takes about 0.1 s.
pub fn probe_head<M: MmioSpace + Copy>(io: M, heartbeat: Option<Aw2023<M>>) -> (Option<HeadBus<M>>, ImuProbe, HeadIds, FaceGlow) {
    let (bus, green) = match heartbeat.map(Aw2023::into_parts) {
        Some((bus, led)) => (bus, Some(led)),
        None => match wiring::head_bus(io) {
            Ok(bus) => (bus, None),
            Err(e) => return (None, ImuProbe(Err(ImuError::Bus(e))), HeadIds { aw21009: Err(e), distance_sensor: Err(e) }, FaceGlow(Err(e))),
        },
    };
    let mut bus = bus.with_timeout_us(PHASE_TIMEOUT_US);
    let mut imu_bus = ImuBus { io: &io, bus: &mut bus };
    let read = Lsm6dsv16x::start(&mut imu_bus, ADDR_LOW, &IMU).and_then(|chip| {
        imu_bus.delay_us(SETTLE_US);
        chip.read_motion(&mut imu_bus)
    });
    let ids = HeadIds::read(&mut bus);
    let face = FaceLeds::start(&io, &mut bus);
    let started = face.as_ref().map(|_| ()).map_err(|&e| e);
    // From here on the timer interrupt waits for each transfer.
    let mut head = HeadBus { io, bus: bus.with_timeout_us(microduck::PHASE_TIMEOUT_US), green, face: face.ok(), imu: None };
    let glow = started.and_then(|()| head.set_face_led(GLOW, GLOW_LEVEL));
    (Some(head), ImuProbe(read), ids, FaceGlow(glow))
}

/// What answered at the start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Found {
    /// The boot heartbeat worked until now, and its LED is off. If it had failed, its chip was not asked again.
    pub green_led: bool,
    pub face_leds: SocResult<()>,
    pub imu: Result<(), ImuError<SocError>>,
    /// Something acknowledges the distance sensor's address. Nothing was written to it.
    pub distance_sensor: bool,
}

pub struct HeadBus<M: MmioSpace> {
    io: M,
    bus: I2c<M>,
    green: Option<GreenLed>,
    face: Option<FaceLeds>,
    imu: Option<HeadImu>,
}

impl<M: MmioSpace + Copy> HeadBus<M> {
    /// Takes the bus over from the boot heartbeat, or opens it if that failed, then looks for the
    /// other chips. The green LED is the bright one on the forehead, so it goes dark here: the boot is
    /// over. Its chip gets one try per boot, and the heartbeat was it. Only a bus that cannot be
    /// opened is an error, so a heartbeat that works is never lost.
    pub fn start(io: M, heartbeat: Option<Aw2023<M>>) -> SocResult<(Self, Found)> {
        let (bus, green) = match heartbeat.map(Aw2023::into_parts) {
            Some((bus, led)) => (bus, Some(led)),
            None => (wiring::head_bus(io)?, None),
        };
        let mut bus = bus.with_timeout_us(PHASE_TIMEOUT_US);
        let green = green.and_then(|mut led| led.turn_off(&mut bus).is_ok().then_some(led));
        let face = FaceLeds::start(&io, &mut bus);
        let imu = Lsm6dsv16x::start(&mut ImuBus { io: &io, bus: &mut bus }, ADDR_LOW, &IMU);
        let found = Found {
            green_led: green.is_some(),
            face_leds: face.as_ref().map(|_| ()).map_err(|&e| e),
            imu: imu.as_ref().map(|_| ()).map_err(|&e| e),
            distance_sensor: bus.read_plain(DISTANCE_SENSOR, &mut [0]).is_ok(),
        };
        let imu = imu.ok().map(|chip| HeadImu { chip, faults: 0, newest: None });
        Ok((Self { io, bus, green, face: face.ok(), imu }, found))
    }

    /// Gives the bus back to the boot heartbeat, unless its LED failed.
    pub fn into_heartbeat(self) -> Option<Aw2023<M>> { Some(Aw2023::from_parts(self.bus, self.green?)) }

    /// Blinks the heartbeat. The first failure is returned and ends the traffic to its chip.
    pub fn beat(&mut self, now_ns: u64) -> SocResult<()> {
        let Some(led) = &mut self.green else { return Ok(()) };
        let sent = led.beat(&mut self.bus, now_ns);
        if sent.is_err() { self.green = None; }
        sent
    }

    /// Turns every face LED off, for a reset: the chip keeps its power and would go on shining. `None`
    /// if the chip is not in use.
    pub fn darken_face(&mut self) -> Option<SocResult<()>> {
        self.face.as_ref()?;
        Some((1..=aw21009::CHANNELS).try_for_each(|channel| self.set_face_led(channel, 0)))
    }

    /// Sets face LED `channel`, 1 to 9. The first failure ends the traffic to the chip.
    pub fn set_face_led(&mut self, channel: u8, level: u8) -> SocResult<()> {
        if !(1..=aw21009::CHANNELS).contains(&channel) { return Err(SocError::InvalidArg); }
        let set = self.face.as_mut().ok_or(SocError::NoDevice)?.set(&mut self.bus, channel, level);
        if set.is_err() { self.face = None; }
        set
    }

    /// Switches the camera's red light. An error means that it may not be as asked.
    pub fn set_camera_light(&mut self, on: bool) -> SocResult<()> { self.set_face_led(CAMERA_LIGHT, if on { 0xff } else { 0 }) }

    /// Reads what the IMU has and returns its newest sample, unless that is too old.
    pub fn read_imu(&mut self, now_ns: u64) -> Option<ImuSample> {
        let imu = self.imu.as_mut()?;
        match imu.read(&mut ImuBus { io: &self.io, bus: &mut self.bus }, now_ns) {
            Ok(()) => imu.faults = 0,
            Err(_) => imu.faults += 1,
        }
        let newest = imu.newest;
        if imu.faults >= IMU_FAULTS { self.imu = None; }
        newest.filter(|&(_, at)| now_ns.saturating_sub(at) < IMU_STALE_NS).map(|(sample, _)| sample)
    }
}
