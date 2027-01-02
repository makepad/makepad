//! The MicroDuck robot's face board V1.0, rk3566.microduck-face-board-v1: how it is recognised,
//! what its firmware holds, its boot-trial arguments and the green heartbeat LED.
#![forbid(unsafe_code)]

use super::{ramoops, wiring};
use makepad_os_core::dtb::{DtbMemRegion as Region, DtbView};
use makepad_os_rk3399_soc::{i2c::{I2c, I2cBus}, mmio::MmioSpace, SocError, SocResult};

/// The page of the SCMI mailbox shared with the secure firmware. No reservation covers it.
pub const SCMI_PAGE: Region = Region { base: 0x0010_f000, size: 0x1000 };
/// What no allocator may ever get, whatever the tree says: that page and, right after it, the
/// stock system's crash log.
pub const HELD: Region = Region { base: SCMI_PAGE.base, size: SCMI_PAGE.size + ramoops::AREA.size };
const _: () = assert!(SCMI_PAGE.base + SCMI_PAGE.size == ramoops::AREA.base);

/// Only the first root string names the board: the ones after it also fit an earlier board with
/// other wiring. An empty or malformed first string names none.
pub fn is_face_board_v1(dtb: &DtbView) -> bool {
    dtb.root().and_then(|r| r.prop("compatible")?.as_str()) == Some("pollen,microduck-face-board-v1")
}

/// What the boot arguments say about the trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrialArgs {
    /// `makepad.trial_secs=N`, at least 1.
    pub secs: u32,
    /// `makepad.test_wdt_hang=1`: hang on purpose, to see the watchdog reset the board.
    pub hang: bool,
}

impl TrialArgs {
    pub const DEFAULT_SECS: u32 = 45;

    pub fn parse(bootargs: &str) -> Self {
        let mut args = Self { secs: Self::DEFAULT_SECS, hang: false };
        for arg in bootargs.split_ascii_whitespace() {
            if let Some(secs) = arg.strip_prefix("makepad.trial_secs=").and_then(|v| v.parse().ok()).filter(|&s| s != 0) { args.secs = secs; }
            if arg == "makepad.test_wdt_hang=1" { args.hang = true; }
        }
        args
    }
}

/// The file in slot A that says whether this kernel stays. Without it a boot is a trial.
pub const MODE_PATH: &str = "/boot/makepados.mode";
pub const MODE_ROOM: usize = 64;
/// How long a boot that is to stay has to show that it works.
pub const HEALTH_SECS: u32 = 90;

/// Whether the mode file's content asks for a boot that stays.
pub fn is_permanent(mode: &[u8]) -> bool { mode.trim_ascii() == b"permanent" }

/// The AW2023 on I2C3.
const ADDR: u8 = 0x45;
const ID: u8 = 0x00;
const CHIP_ID: u8 = 0x09;
const RESET: u8 = 0x55;
const CONTROL: u8 = 0x01;
const GREEN_BRIGHTNESS: u8 = 0x35;
/// The numbered steps 6 to 10 of the specification. The limit of 5 mA comes before any output
/// and the output last: a lost limit would mean 15 mA.
const TURN_ON: [(u8, u8, u8); 5] = [(6, CONTROL, 0x01), (7, 0x04, 0x02), (8, 0x32, 0x0f), (9, GREEN_BRIGHTNESS, 0xff), (10, 0x30, 0x02)];
const RECOVERY_US: u64 = 1_000;
pub const RECOVERY_READS: u32 = 10;
/// A phase of these short transfers takes under 0.1 ms, and the timer interrupt waits for it.
pub const PHASE_TIMEOUT_US: u64 = 1_000;
/// Half a period of the 1 Hz blink.
pub const HALF_PERIOD_NS: u64 = 500_000_000;

/// The step of the specification's list that failed. Nothing was sent after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LedFault {
    pub step: u8,
    pub error: SocError,
}

/// The green LED, blinked by the kernel: the chip's own pattern would outlive it. The bus is its
/// caller's, who sends nothing more to the chip after a failure.
pub struct GreenLed {
    lit: bool,
    due_ns: u64,
}

impl GreenLed {
    /// Lights it at 5 mA, or stops at the first failure.
    pub fn start<M: MmioSpace>(io: &M, bus: &mut I2c<M>) -> Result<Self, LedFault> {
        let at = |step| move |error| LedFault { step, error };
        if bus.read_u8(ADDR, ID).map_err(at(2))? != CHIP_ID { return Err(at(2)(SocError::NoDevice)); }
        bus.write_u8(ADDR, ID, RESET).map_err(at(3))?;
        Self::recover(io, bus).map_err(at(4))?;
        if bus.read_u8(ADDR, CONTROL).map_err(at(5))? != 0 { return Err(at(5)(SocError::Io)); }
        for (step, reg, value) in TURN_ON { bus.write_u8(ADDR, reg, value).map_err(at(step))?; }
        Ok(Self { lit: true, due_ns: io.now_us() * 1000 + HALF_PERIOD_NS })
    }

    /// Waits until the chip answers after its reset. Only here may it refuse a transfer.
    fn recover<M: MmioSpace>(io: &M, bus: &mut I2c<M>) -> SocResult<()> {
        let mut last = SocError::NoDevice;
        for _ in 0..RECOVERY_READS {
            io.delay_us(RECOVERY_US);
            match bus.read_u8(ADDR, ID) {
                Ok(CHIP_ID) => return Ok(()),
                Ok(_) => last = SocError::NoDevice,
                Err(SocError::Nak) => last = SocError::Nak,
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }

    /// Switches the LED when half a period is over.
    pub fn beat<M: MmioSpace>(&mut self, bus: &mut I2c<M>, now_ns: u64) -> SocResult<()> {
        if now_ns < self.due_ns { return Ok(()); }
        self.due_ns = now_ns + HALF_PERIOD_NS;
        self.lit = !self.lit;
        bus.write_u8(ADDR, GREEN_BRIGHTNESS, if self.lit { 0xff } else { 0 })
    }

    /// Darkens it until the next `beat`, if one comes.
    pub fn turn_off<M: MmioSpace>(&mut self, bus: &mut I2c<M>) -> SocResult<()> {
        self.lit = false;
        bus.write_u8(ADDR, GREEN_BRIGHTNESS, 0)
    }
}

/// The green LED with its bus, on the way from one owner to the next.
pub struct Aw2023<M: MmioSpace> {
    bus: I2c<M>,
    led: GreenLed,
}

impl<M: MmioSpace + Copy> Aw2023<M> {
    pub fn start(io: M) -> Result<Self, LedFault> {
        let mut bus = wiring::head_bus(io).map_err(|error| LedFault { step: 1, error })?.with_timeout_us(PHASE_TIMEOUT_US);
        let led = GreenLed::start(&io, &mut bus)?;
        Ok(Self { bus, led })
    }

    /// Switches the LED when half a period is over.
    pub fn beat(&mut self, now_ns: u64) -> SocResult<()> { self.led.beat(&mut self.bus, now_ns) }

    /// Hands the bus on to an owner that serves more chips.
    pub fn into_parts(self) -> (I2c<M>, GreenLed) { (self.bus, self.led) }

    /// Takes back what `into_parts` gave.
    pub fn from_parts(bus: I2c<M>, led: GreenLed) -> Self { Self { bus: bus.with_timeout_us(PHASE_TIMEOUT_US), led } }
}
