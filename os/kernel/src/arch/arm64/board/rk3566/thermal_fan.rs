//! The SoC's temperature, its converter, and the MicroDuck's cooling fan: rk3566.rk3566-soc-io-map
//! "TSADC" and "PWM", rk3566.microduck-face-board-v1 "Button, fan and temperature".
#![forbid(unsafe_code)]

use super::{cru::{hiword, Block, Cru, CRU}, gpio::{Bank, Pin}, pinmux::{Route, SYS_GRF}};
use core::fmt;
use makepad_os_rk3399_soc::{mmio::{poll_until, MmioSpace}, tsadc_pwm_wdt::Pwm, SocError, SocResult};

pub const TSADC: u64 = 0xfe71_0000;
/// From the analogue part's power to a conversion's start, in the converter's clocks [11:6].
pub const USER_CON: u64 = TSADC;
const POWER_TO_START: u32 = 63 << 6;
pub const AUTO_CON: u64 = TSADC + 0x04;
/// What the converter may raise: interrupts and the chip's reset. Only read here, and never set.
pub const INT_EN: u64 = TSADC + 0x08;
/// What it has raised. Only read.
const INT_PD: u64 = TSADC + 0x0c;
/// The codes at which the chip would be shut down, one for each sensor.
const SHUTDOWN: [u64; 2] = [TSADC + 0x40, TSADC + 0x44];
/// How many results in a row must be beyond the interrupt's threshold, and the shutdown's, to count.
pub const DEBOUNCE: u64 = TSADC + 0x60;
pub const DEBOUNCE_SHUTDOWN: u64 = TSADC + 0x64;
const DEBOUNCE_RESULTS: u32 = 4;
/// The time from one conversion to the next, in its own clocks: the normal one, and the one while a result is
/// beyond the interrupt threshold.
pub const PERIOD: u64 = TSADC + 0x68;
pub const PERIOD_HT: u64 = TSADC + 0x6c;
/// The divider of the converter's clock [14:8], and the source [5:4] and divider [2:0] of the sensors' clock
/// ahead of it, each minus 1. Write-masked.
pub const CLOCK_SELECT: u64 = CRU + 0x1cc;
/// The crystal over 2, 12 MHz of at most 17 for the sensors, and that over 24, 500 kHz of at most 700 for
/// the converter.
const CLOCK_500K: u32 = hiword(0x7f37, 23 << 8 | 1);
/// Its three clock gates are bits 4 to 6.
const GATES: u64 = CRU + 0x368;
/// The converter's bus and function, then its analogue part.
const RESETS: [(u64, u32); 2] = [(CRU + 0x460, 0b11 << 1), (CRU + 0x474, 1 << 7)];
const RESET_US: u64 = 20;
/// The switches of the analogue part, write-masked and all off after a reset.
pub const ANALOGUE: u64 = SYS_GRF + 0x600;
const ANALOGUE_SENSOR: u32 = 1 << 8;
/// The bandgap's chopper, buffer and filter bypass.
const ANALOGUE_BANDGAP: u32 = 0b111;
/// From the sensor to the bandgap, from that to the converter, and from the first conversion to the first look.
const SENSOR_SETTLE_US: u64 = 20;
const BANDGAP_SETTLE_US: u64 = 100;
const FIRST_SAMPLE_US: u64 = 100;
pub const DATA0: u64 = TSADC + 0x20;
/// Sensor 1, the GPU's.
pub const DATA1: u64 = TSADC + 0x24;
/// Automatic conversions run.
const CONVERTING: u32 = 1;
/// Sensor 0 is one of them, sensor 1 the bit above.
const SENSOR_0: u32 = 1 << 4;
/// The data registers hold 4096 minus the code.
const INVERTED: u32 = 1 << 1;
/// That a shutdown went to the reset controller or to the pin. Writing a 1 clears it.
const SHUTDOWN_HISTORY: u32 = 0b11 << 24;
const CODE_MASK: u32 = 0xfff;

const FIRST_MC: i32 = -40_000;
const STEP_MC: i32 = 5_000;
/// The manual's codes from -40 to 125 °C in steps of 5. They fall as it gets warmer.
const CODES: [u16; 34] = [2512, 2476, 2444, 2408, 2376, 2340, 2308, 2272, 2240, 2204, 2172, 2140, 2104, 2072, 2036, 2004, 1968,
    1936, 1900, 1868, 1832, 1796, 1764, 1728, 1696, 1660, 1628, 1596, 1560, 1524, 1492, 1460, 1424, 1392];

/// The temperature of a code in thousandths of a degree, between two entries of the table by a
/// straight line. `None` outside it.
pub fn code_to_mc(code: u32) -> Option<i32> {
    let code = i32::try_from(code).ok()?;
    let i = CODES.windows(2).position(|w| (i32::from(w[1])..=i32::from(w[0])).contains(&code))?;
    let (cold, warm) = (i32::from(CODES[i]), i32::from(CODES[i + 1]));
    Some(FIRST_MC + STEP_MC * i as i32 + STEP_MC * (cold - code) / (cold - warm))
}

/// The temperature in the `data` register of `sensor`, 0 or 1, with `control` from [`AUTO_CON`].
/// `None` for another sensor, if it is not converted, or for a code that is no temperature. Without the chip's own
/// trim values, which this does not apply, it can be some degrees off.
pub fn decode_mc(control: u32, sensor: u32, data: u32) -> Option<i32> {
    if sensor > 1 { return None; }
    let running = CONVERTING | SENSOR_0 << sensor;
    if control & running != running { return None; }
    let code = data & CODE_MASK;
    code_to_mc(if control & INVERTED != 0 { 4096 - code } else { code })
}

/// 0.5 ms. After a reset it is 65536 clocks, longer than the wait below.
const PERIOD_CLOCKS: u32 = 250;
const SENSORS: u32 = SENSOR_0 | SENSOR_0 << 1;
const BOTH_SENSORS: u32 = CONVERTING | SENSORS;
/// How long the first results may take.
const FIRST_RESULT_US: u64 = 50_000;

/// Why the converter does not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotConverting {
    /// Something in `INT_EN` is set. With the shutdown threshold at 0, or any the loader did not mean,
    /// the next conversion could reset the board, so nothing was written, or nothing more after the reset.
    /// One that already ran like this is not trusted either.
    Armed,
    /// A reset was still held after its pulse. Nothing more was written.
    HeldInReset,
    /// The control register did not take the setting.
    Refused,
    /// The clock stood still in a wait of the start, which ended there. No result counts.
    NoTime,
    /// No temperature in both results in time. It keeps running.
    NoResult,
}

/// The converter as `start_converter` found and left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Converter {
    /// [`CLOCK_SELECT`], before and after, and whether the analogue part was held in reset.
    pub clock_select: [u32; 2],
    pub phy_held: bool,
    /// [`GATES`].
    pub gates: u32,
    /// Before and after.
    pub user_con: [u32; 2],
    /// [`ANALOGUE`], before and after.
    pub analogue: [u32; 2],
    pub int_en: u32,
    pub shutdown: [u32; 2],
    /// Before, once started, and after the wait for the results. The last is not read, and [`Self::int_pd`]
    /// neither, after a start that ended with the block in reset or the clock standing still.
    pub auto_con: [u32; 3],
    /// Before and after.
    pub period: [u32; 2],
    pub period_ht: [u32; 2],
    /// After the wait.
    pub int_pd: u32,
    /// The SoC's result, then the GPU's.
    pub data: [u32; 2],
    pub waited_us: u64,
    pub started: Result<(), NotConverting>,
}

/// Has both sensors converted, for good. One that the loader already started is only read. `None`, with
/// nothing read or written in the block, while it has no clock or is held in reset.
///
/// The shutdown thresholds are 0 until somebody sets them, which any result in the inverted form is beyond. So
/// neither the interrupts nor the shutdown nor its polarity is ever turned on or changed here.
pub fn start_converter<M: MmioSpace>(io: &M) -> Option<Converter> {
    if !Cru::new(io).is_running(Block::Tsadc) { return None; }
    let clock_select = io.read32(CLOCK_SELECT);
    let mut seen = Converter {
        clock_select: [clock_select; 2],
        phy_held: io.read32(RESETS[1].0) & RESETS[1].1 != 0,
        gates: io.read32(GATES),
        user_con: [io.read32(USER_CON); 2],
        analogue: [io.read32(ANALOGUE); 2],
        int_en: io.read32(INT_EN),
        shutdown: SHUTDOWN.map(|reg| io.read32(reg)),
        auto_con: [io.read32(AUTO_CON); 3],
        period: [io.read32(PERIOD); 2],
        period_ht: [io.read32(PERIOD_HT); 2],
        int_pd: 0,
        data: [0; 2],
        waited_us: 0,
        started: Ok(()),
    };
    if seen.int_en != 0 {
        seen.started = Err(NotConverting::Armed);
    } else if seen.auto_con[0] & BOTH_SENSORS != BOTH_SENSORS {
        seen.started = power_up(io, &mut seen);
        seen.clock_select[1] = io.read32(CLOCK_SELECT);
        seen.analogue[1] = io.read32(ANALOGUE);
    } else if seen.phy_held {
        seen.started = Err(NotConverting::HeldInReset);
    }
    if seen.started.is_ok() {
        let start = io.now_us();
        let converted = poll_until(io, FIRST_RESULT_US, || {
            seen.data = [DATA0, DATA1].map(|reg| io.read32(reg));
            (0..).zip(seen.data).all(|(sensor, data)| decode_mc(seen.auto_con[1], sensor, data).is_some())
        });
        seen.waited_us = io.now_us().saturating_sub(start);
        seen.started = converted.map_err(|_| NotConverting::NoResult);
    }
    // In reset the block may not be read.
    if !matches!(seen.started, Err(NotConverting::HeldInReset | NotConverting::NoTime)) { (seen.auto_con[2], seen.int_pd) = (io.read32(AUTO_CON), io.read32(INT_PD)); }
    Some(seen)
}

/// Clock, resets, the converter's setup, sensors, bandgap and conversions, in this order, with a wait after each
/// step that needs one.
/// `INT_EN` was 0.
fn power_up<M: MmioSpace>(io: &M, seen: &mut Converter) -> Result<(), NotConverting> {
    let wait = |us| io.try_delay_us(us).map_err(|_| NotConverting::NoTime);
    io.write32(CLOCK_SELECT, CLOCK_500K);
    for (reg, bits) in RESETS { io.write32(reg, hiword(bits, bits)); }
    let held = wait(RESET_US);
    // Released also if that took no time: whoever reads the temperature next finds a block that answers.
    for (reg, bits) in RESETS { io.write32(reg, hiword(bits, 0)); }
    let waited = held.and_then(|()| wait(RESET_US));
    if RESETS.into_iter().any(|(reg, bits)| io.read32(reg) & bits != 0) { return Err(NotConverting::HeldInReset); }
    waited?;
    seen.int_en = io.read32(INT_EN);
    if seen.int_en != 0 { return Err(NotConverting::Armed); }
    io.write32(USER_CON, POWER_TO_START);
    for reg in [PERIOD, PERIOD_HT] { io.write32(reg, PERIOD_CLOCKS); }
    for reg in [DEBOUNCE, DEBOUNCE_SHUTDOWN] { io.write32(reg, DEBOUNCE_RESULTS); }
    // The sensors are chosen before anything converts.
    let sensors = io.read32(AUTO_CON) & !(SHUTDOWN_HISTORY | CONVERTING) | INVERTED | SENSORS;
    io.write32(AUTO_CON, sensors);
    (seen.user_con[1], seen.period[1], seen.period_ht[1]) = (io.read32(USER_CON), io.read32(PERIOD), io.read32(PERIOD_HT));
    io.write32(ANALOGUE, hiword(ANALOGUE_SENSOR, ANALOGUE_SENSOR));
    wait(SENSOR_SETTLE_US)?;
    io.write32(ANALOGUE, hiword(ANALOGUE_BANDGAP, ANALOGUE_BANDGAP));
    wait(BANDGAP_SETTLE_US)?;
    io.write32(AUTO_CON, sensors | CONVERTING);
    seen.auto_con[1] = io.read32(AUTO_CON);
    if seen.auto_con[1] & BOTH_SENSORS != BOTH_SENSORS { return Err(NotConverting::Refused); }
    wait(FIRST_SAMPLE_US)
}

impl fmt::Display for Converter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.started {
            Ok(()) => f.write_str("started=ok")?,
            Err(e) => write!(f, "started=err({e:?})")?,
        }
        write!(f, " clk_sel={:08x}->{:08x} phy_reset={} gates={:08x} user_con={:08x}->{:08x} grf_con={:08x}->{:08x} int_en={:08x} int_pd={:08x} shutdown={:x?} auto_con={:08x}->{:08x}->{:08x}",
            self.clock_select[0], self.clock_select[1], self.phy_held, self.gates, self.user_con[0], self.user_con[1], self.analogue[0], self.analogue[1], self.int_en, self.int_pd, self.shutdown,
            self.auto_con[0], self.auto_con[1], self.auto_con[2])?;
        write!(f, " period={}->{} period_ht={}->{} data0={:08x} data1={:08x}", self.period[0], self.period[1], self.period_ht[0], self.period_ht[1], self.data[0], self.data[1])?;
        for (sensor, name) in ["soc", "gpu"].into_iter().enumerate() {
            match decode_mc(self.auto_con[1], sensor as u32, self.data[sensor]) {
                Some(mc) => write!(f, " {name}_temp_mc={mc}")?,
                None => write!(f, " {name}_temp_mc=unknown")?,
            }
        }
        write!(f, " waited_us={}", self.waited_us)
    }
}

/// Sensor 0, the SoC's. `None` unless the loader or `start_converter` has it converted.
pub fn soc_temp_mc<M: MmioSpace>(io: &M) -> Option<i32> {
    // A block without its clock or in reset is not asked: the access could hang the bus.
    if !Cru::new(io).is_running(Block::Tsadc) { return None; }
    decode_mc(io.read32(AUTO_CON), 0, io.read32(DATA0))
}

/// The temperature for the fan, that of the hotter sensor. `None` for full duty: unless the converter
/// `started`, as [`start_converter`] says, and both sensors show a temperature.
pub fn cooling_temp_mc<M: MmioSpace>(io: &M, started: bool) -> Option<i32> {
    if !started { return None; }
    let soc = soc_temp_mc(io)?;
    decode_mc(io.read32(AUTO_CON), 1, io.read32(DATA1)).map(|gpu| soc.max(gpu))
}

/// The robot must stop from here on. The chip resets itself at 120 °C, if the loader set that up.
pub const CRITICAL_MC: i32 = 115_000;

/// Once too hot, it counts as cooled only below this.
pub const COOLED_MC: i32 = 105_000;

/// Whether it is too hot, given whether it `was`. An unknown temperature changes nothing.
pub fn is_overheated(was: bool, temp_mc: Option<i32>) -> bool { temp_mc.map_or(was, |t| t >= if was { COOLED_MC } else { CRITICAL_MC }) }

/// PWM8, which is channel 0 of the third block.
pub const PWM2: u64 = 0xfe6f_0000;
/// The fan's speed: 2 falling edges per turn.
pub const TACH: Pin = Pin::new(3, 'B', 0);
const PERIOD_NS: u64 = 40_000;

pub const LOW: u8 = 110;
pub const LOW_MIDDLE: u8 = 145;
pub const MIDDLE: u8 = 180;
pub const FULL: u8 = 255;

/// The duty for a temperature, in 255ths. Full if it could not be read.
pub fn duty_for(temp_mc: Option<i32>) -> u8 {
    match temp_mc {
        Some(..60_000) => LOW,
        Some(60_000..68_000) => LOW_MIDDLE,
        Some(68_000..75_000) => MIDDLE,
        Some(75_000..) | None => FULL,
    }
}

/// The duty until a trial has shown that the temperature can be trusted: the middle one, or full as above.
pub fn bring_up_duty(temp_mc: Option<i32>) -> u8 { duty_for(temp_mc).max(MIDDLE) }

pub struct Fan<M: MmioSpace> {
    pwm: Pwm<M>,
    duty: u8,
}

impl<M: MmioSpace + Copy> Fan<M> {
    /// Runs it at [`bring_up_duty`] until the first `update`. A clock that stands still does not keep it from
    /// turning: only a reset that is still held does.
    pub fn start(io: M, temp_mc: Option<i32>) -> SocResult<Self> {
        let cru = Cru::new(io);
        let hz = cru.set_pwm2_24m();
        cru.enable(Block::Pwm2)?;
        let timed = cru.reset(Block::Pwm2);
        if cru.is_held(Block::Pwm2)? { return Err(timed.err().unwrap_or(SocError::Io)); }
        let fan = Self { pwm: Pwm::new(io, PWM2, hz), duty: bring_up_duty(temp_mc) };
        fan.apply()?;
        Route::Fan.connect(&io)?;
        Ok(fan)
    }

    /// Follows the temperature. Writes only when the duty changes.
    pub fn update(&mut self, temp_mc: Option<i32>) -> SocResult<()> { self.set_duty(duty_for(temp_mc)) }

    /// The same during a trial, at [`bring_up_duty`].
    pub fn hold(&mut self, temp_mc: Option<i32>) -> SocResult<()> { self.set_duty(bring_up_duty(temp_mc)) }

    fn set_duty(&mut self, duty: u8) -> SocResult<()> {
        if duty == self.duty { return Ok(()); }
        self.duty = duty;
        self.apply()
    }

    fn apply(&self) -> SocResult<()> {
        self.pwm.configure(0, PERIOD_NS, PERIOD_NS * u64::from(self.duty) / 255, false).map(|_| ())
    }
}

/// The fan gets up to speed, then its pulses are counted. Together 2.4 s, all that `check` waits.
const SPIN_UP_US: u64 = 1_400_000;
const WINDOW_US: u64 = 1_000_000;
const POLL_US: u64 = 20;
/// By how many looks a level must outweigh the other to count, 0.2 ms at least. The fan's own half pulse
/// takes 1.5 ms even at 10,000 turns a minute, while the 25 kHz of its supply can show on the signal.
const STEADY: u32 = 10;

/// What the speed signal did in a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spin {
    /// Falls to a low level that outweighed the high one.
    pub pulses: u32,
    /// All falls that were seen. Many more than `pulses` mean a disturbed signal.
    pub falls: u32,
    pub window_us: u64,
}

impl Spin {
    /// Turns a minute, at 2 pulses a turn. 0 without a pulse, or without any time.
    pub fn rpm(&self) -> u32 {
        // 32 bits of pulses times 25 bits fit.
        let rpm = (u64::from(self.pulses) * (60_000_000 / 2)).checked_div(self.window_us).unwrap_or(0);
        u32::try_from(rpm).unwrap_or(u32::MAX)
    }
}

/// Connects the speed signal, lets the fan get up to speed and counts, servicing cooling throughout.
fn measure<M: MmioSpace + Copy>(io: M, fan: &mut Fan<M>, started: bool) -> SocResult<Spin> {
    const COOL_STEP_US: u64 = 100_000;
    Cru::new(io).enable(Block::Gpio(TACH.bank()))?;
    let bank = Bank::open(io, TACH.bank())?;
    bank.set_input(TACH)?;
    Route::Tach.connect(&io)?;
    let mut spun = 0u64;
    while spun < SPIN_UP_US {
        let step = COOL_STEP_US.min(SPIN_UP_US - spun);
        io.try_delay_us(step)?;
        spun += step;
        let _ = fan.hold(cooling_temp_mc(&io, started));
    }
    let start = io.now_us();
    let mut level = bank.read(TACH)?;
    let (mut steady, mut weight) = (level, if level { STEADY } else { 0 });
    let mut spin = Spin { pulses: 0, falls: 0, window_us: 0 };
    let mut next_cool = COOL_STEP_US;
    while spin.window_us < WINDOW_US {
        // Ends the loop if the clock stands still.
        io.try_delay_us(POLL_US)?;
        let seen = bank.read(TACH)?;
        spin.falls += u32::from(level && !seen);
        level = seen;
        weight = if seen { STEADY.min(weight + 1) } else { weight.saturating_sub(1) };
        if weight == if steady { 0 } else { STEADY } {
            spin.pulses += u32::from(steady);
            steady = !steady;
        }
        spin.window_us = io.now_us().saturating_sub(start);
        if spin.window_us >= next_cool {
            let _ = fan.hold(cooling_temp_mc(&io, started));
            next_cool += COOL_STEP_US;
        }
    }
    Ok(spin)
}

/// What `check` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanCheck {
    pub started: SocResult<()>,
    pub spin: SocResult<Spin>,
    /// The duty it was measured at, 0 if it did not start.
    pub measured_at: u8,
    /// The duty it was left at, 0 if it did not start.
    pub left_at: u8,
}

/// Starts the fan, measures its speed and leaves it running at [`bring_up_duty`]. Unless the converter
/// `started` and both sensors can be read, it runs at full duty from the start.
pub fn check<M: MmioSpace + Copy>(io: M, started: bool) -> (Option<Fan<M>>, FanCheck) {
    let mut fan = match Fan::start(io, cooling_temp_mc(&io, started)) {
        Ok(fan) => fan,
        Err(e) => return (None, FanCheck { started: Err(e), spin: Err(e), measured_at: 0, left_at: 0 }),
    };
    let measured_at = fan.duty;
    let spin = measure(io, &mut fan, started);
    let updated = fan.hold(cooling_temp_mc(&io, started));
    let left_at = fan.duty;
    (Some(fan), FanCheck { started: updated, spin, measured_at, left_at })
}

impl fmt::Display for FanCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.started {
            Ok(()) => f.write_str("started=ok")?,
            Err(e) => write!(f, "started=err({e:?})")?,
        }
        match self.spin {
            Ok(spin) => write!(f, " duty={}/255 pulses={} window_ms={} rpm={} falls={}", self.measured_at, spin.pulses, spin.window_us / 1000, spin.rpm(), spin.falls)?,
            Err(e) => write!(f, " not measured: {e:?}")?,
        }
        write!(f, " left_at={}/255", self.left_at)
    }
}
