//! Asks the MicroDuck's head camera who it is: rk3566.rk3566-csi-gc2093 "Probe". It gets its clock, leaves
//! reset, tells its chip ID and goes back into reset. None of its registers is written, and the PHY, the
//! CSI host and the capture blocks are not touched.
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru, XIN24M_HZ}, gpio::{Bank, Pin}, pinmux::Route, wiring};
use core::fmt;
use makepad_os_rk3399_soc::{i2c::I2c, mmio::MmioSpace, SocError, SocResult};

/// Low holds the sensor in reset.
pub const RESET: Pin = Pin::new(4, 'C', 1);
/// High while the sensor works, whatever its name says.
pub const PWDN: Pin = Pin::new(3, 'C', 6);
const ADDRESS: u8 = 0x37;
/// The high byte of the ID, then the low one.
const ID_REGISTERS: [u16; 2] = [0x03f0, 0x03f1];
pub const GC2093: u16 = 0x2093;
/// What `set_camera_24m` selects.
const MCLK_HZ: u32 = XIN24M_HZ as u32;

/// The spec's own generous waits: after the clock starts, after PWDN and after the reset.
const CLOCK_US: u64 = 10_000;
const PWDN_US: u64 = 10_000;
const RESET_US: u64 = 20_000;
/// The sensor does not stretch the clock. A bus that is stuck ends the probe sooner this way.
const BUS_TIMEOUT_US: u64 = 2_000;

/// Where the probe ended, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// `VCCIO6` is not confirmed at 1.8 V: nothing was written.
    PadVoltage,
    Pins(SocError),
    /// I2C2 did not start, or is no version this kernel knows.
    Bus(SocError),
    Wait(SocError),
    /// The read of this register failed.
    Read(u16, SocError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraId {
    pub id: Result<u16, Fault>,
    /// The clock the sensor got for the probe, 0 if it was never started.
    pub mclk_hz: u32,
    /// The levels at the reset and PWDN pads right before the first read, if it got there.
    pub pads: Option<[bool; 2]>,
    /// Whether the sensor went back into reset with its clock stopped. `None` if its pins were never known to
    /// be driven low.
    pub off: Option<SocResult<()>>,
}

impl CameraId {
    pub fn is_match(&self) -> bool { self.id == Ok(GC2093) }
}

struct Pins<M: MmioSpace> {
    reset: Bank<M>,
    pwdn: Bank<M>,
}

impl<M: MmioSpace + Copy> Pins<M> {
    /// Both low, which holds the sensor in reset. The level comes before the pad's function.
    fn open(io: M) -> SocResult<Self> {
        let cru = Cru::new(io);
        for pin in [RESET, PWDN] { cru.enable(Block::Gpio(pin.bank()))?; }
        let pins = Self { reset: Bank::open(io, RESET.bank())?, pwdn: Bank::open(io, PWDN.bank())? };
        pins.hold()?;
        Route::CameraControl.connect(&io)?;
        Ok(pins)
    }

    /// Reset goes first. A pin that fails does not keep the other one high.
    fn hold(&self) -> SocResult<()> {
        let reset = self.reset.set_output(RESET, false);
        self.pwdn.set_output(PWDN, false).and(reset)
    }
}

/// Takes 40 ms. Whatever it finds, the sensor ends in reset and without a clock.
pub fn probe<M: MmioSpace + Copy>(io: M) -> CameraId {
    let mut seen = CameraId { id: Err(Fault::PadVoltage), mclk_hz: 0, pads: None, off: None };
    if !wiring::vccio6_is_1v8(&io) { return seen; }
    let cru = Cru::new(io);
    // The loader leaves the gate open on a selector without a meaning.
    cru.stop_camera_clock();
    let pins = match Pins::open(io) {
        Ok(pins) => pins,
        Err(e) => return CameraId { id: Err(Fault::Pins(e)), ..seen },
    };
    seen.id = wiring::camera_bus(io).map_err(Fault::Bus).and_then(|bus| identify(io, &pins, bus.with_timeout_us(BUS_TIMEOUT_US), &mut seen));
    seen.off = Some(pins.hold());
    cru.stop_camera_clock();
    seen
}

fn identify<M: MmioSpace + Copy>(io: M, pins: &Pins<M>, mut bus: I2c<M>, seen: &mut CameraId) -> Result<u16, Fault> {
    let cru = Cru::new(io);
    let wait = |us| io.try_delay_us(us).map_err(Fault::Wait);
    cru.set_camera_24m();
    Route::CameraMclk.connect(&io).map_err(Fault::Pins)?;
    cru.enable(Block::CameraClock).map_err(Fault::Pins)?;
    seen.mclk_hz = MCLK_HZ;
    wait(CLOCK_US)?;
    pins.pwdn.write(PWDN, true).map_err(Fault::Pins)?;
    wait(PWDN_US)?;
    pins.reset.write(RESET, true).map_err(Fault::Pins)?;
    wait(RESET_US)?;
    seen.pads = pins.reset.read(RESET).ok().zip(pins.pwdn.read(PWDN).ok()).map(|(reset, pwdn)| [reset, pwdn]);
    let mut id = [0; 2];
    for (byte, register) in id.iter_mut().zip(ID_REGISTERS) {
        bus.read_reg16(ADDRESS, register, core::slice::from_mut(byte)).map_err(|e| Fault::Read(register, e))?;
    }
    Ok(u16::from_be_bytes(id))
}

impl fmt::Display for CameraId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "vccio6_1v8={}", self.id != Err(Fault::PadVoltage))?;
        match self.id {
            Ok(id) => write!(f, " id={id:#06x}")?,
            Err(Fault::PadVoltage) => return f.write_str(" id=none match=false, not started: VCCIO6 is not confirmed at 1.8 V"),
            Err(e) => write!(f, " id=none failed: {e:?}")?,
        }
        write!(f, " match={} mclk={}", self.is_match(), self.mclk_hz)?;
        if let Some([reset, pwdn]) = self.pads { write!(f, " pads(rst={} pwdn={})", u8::from(reset), u8::from(pwdn))?; }
        match self.off {
            None => f.write_str(" off=unconfirmed"),
            Some(Ok(())) => f.write_str(" off=ok"),
            Some(Err(e)) => write!(f, " off=err({e:?})"),
        }
    }
}
