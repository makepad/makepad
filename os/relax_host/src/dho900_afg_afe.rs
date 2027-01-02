//! The DHO924S front end's input settings (coupling, bandwidth limit) and its signal generator
//! (`GEN OUT`) for JITted `makepad-dso`.
//!
//! - `__mkp_dho900_set_input_afe`: a channel's DC / AC / GND coupling and bandwidth limit
//! - `__mkp_dho900_afg_configure`: waveform, frequency, level and phase
//! - `__mkp_dho900_afg_load_wave`: the arbitrary waveform's table
//! - `__mkp_dho900_afg_set_level_cal`: the measured DAC scale of one output range
//! - `__mkp_dho900_afg_output`: `GEN OUT` on or off
//! - `__mkp_dho900_afg_safe_off`: `GEN OUT` off, whatever state it is in
//!
//! All of them answer `-EAGAIN` while the FPGA attaches and belong on `dso-acquisition`: they take
//! the acquisition bridge, which a capture holds for up to 150 ms.
//!
//! **Levels.** How many volts an amplitude or offset DAC code gives differs per output range and
//! per instrument, and no public source states it. Until a range's scale has been measured and set,
//! switching the output on in that range answers `-ENODATA`: no voltage is ever guessed.
//!
//! **Shadows.** The RT1642 registers cannot be read back. Coupling (0x07) and the filter (0x2e)
//! are the only two this module writes, because their whole words are the same after every cold
//! start ([`Rt1642::new`]); others hold per-chip trims this side does not know.
//!
//! `acq::set_channel_gain` puts the read-path gain of every enabled channel back to 1 when new
//! acquisition settings are applied, so the app sends its input settings again after each
//! `__mkp_dho900_configure`; a grounded channel stays grounded that way.

// The board simulation of the driver's own tests, which names its siblings through `crate`.
#[cfg(test)]
extern crate alloc;
#[cfg(test)]
use dho900_fpga::{acq_tpu_wpu, bus, fpga_boot};
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../platforms/rk3399/drivers/dho900_fpga/src/mock.rs"]
mod mock;

use dho900_fpga::acq_tpu_wpu as acq;
use dho900_fpga::afe_rt1642::{AfeBus, Rt1642};
use dho900_fpga::bus::{pins, Fpga, FpgaBus, GpioBus, Pin};
use dho900_fpga::periph_blocks::{afg, afg_relay_code, sine_table, Afg};
use makepad_os_core::drv::{Clock, Mmio};

// The C-ABI errors (Linux numbering), returned negated.
const EINVAL: i32 = 22;
const ENODATA: i32 = 61;

// --- GPIO -----------------------------------------------------------------------------------------

const GPIO_BASES: [u64; 5] = [0xff72_0000, 0xff73_0000, 0xff78_0000, 0xff78_8000, 0xff79_0000];
/// GRF pin function selects from GPIO2_A on: 4 bytes per group of 8, 2 bits per pin, the upper
/// half word enabling the bits written.
const GRF_IOMUX: u64 = 0xff77_e000;
const DR: u32 = 0x00;
const DDR: u32 = 0x04;
const EXT_PORT: u32 = 0x50;

/// GPIO2..4, where the front end's and the generator's lines are. Data and direction registers
/// have no write masks. The fan, beeper and touch reset share bank 4: their bits are written back
/// as read, and the kernel changes them only before the app starts.
pub struct SocGpio<M> {
    at: fn(u64) -> M,
}

impl<M: Mmio> SocGpio<M> {
    pub fn new(at: fn(u64) -> M) -> Self {
        Self { at }
    }

    fn modify(&self, pin: Pin, reg: u32, on: bool) {
        let bank = (self.at)(GPIO_BASES[pin.bank as usize]);
        let (old, bit) = (bank.r32(reg), 1 << pin.idx);
        let new = if on { old | bit } else { old & !bit };
        if new != old {
            bank.w32(reg, new);
        }
    }

    fn select_gpio(&self, pin: Pin) {
        debug_assert!((2..=4).contains(&pin.bank), "GPIO0 and GPIO1 are muxed elsewhere");
        let group = u64::from(pin.bank - 2) * 0x10 + u64::from(pin.idx / 8) * 4;
        (self.at)(GRF_IOMUX + group).w32(0, 0b11 << (16 + (pin.idx % 8) * 2));
    }

    /// A pin as an output that starts at `level` without a glitch.
    fn output(&self, pin: Pin, level: bool) {
        self.modify(pin, DR, level);
        self.modify(pin, DDR, true);
        self.select_gpio(pin);
    }

    /// The front ends' SPI lines, idle (after a warm restart nobody has set them up).
    fn open_afe(&self) {
        for cs in pins::AFE_CS {
            self.output(cs, true);
        }
        self.output(pins::AFE_SCLK, false);
        self.output(pins::AFE_MOSI, false);
        self.modify(pins::AFE_MISO, DDR, false);
        self.select_gpio(pins::AFE_MISO);
    }

    /// The generator's relays and output path, in the board's starting state.
    fn open_afg(&self) {
        self.output(pins::FG_M2C, false);
        for relay in pins::AFG_IN {
            self.output(relay, false);
        }
    }
}

impl<M: Mmio> GpioBus for SocGpio<M> {
    fn set(&mut self, pin: Pin, high: bool) {
        self.modify(pin, DR, high);
    }
    fn get(&mut self, pin: Pin) -> bool {
        (self.at)(GPIO_BASES[pin.bank as usize]).r32(EXT_PORT) & (1 << pin.idx) != 0
    }
}

// --- inputs ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputCoupling {
    Dc,
    Ac,
    /// The FPGA's read path at gain 0; the front end keeps its DC/AC relay.
    Gnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputAfe {
    pub coupling: InputCoupling,
    /// The calibration code of the bandwidth limit (`afe_rt1642::bandwidth_filter`).
    pub filter: u32,
}

impl InputAfe {
    /// Coupling 0 DC, 1 AC, 2 GND; the limit in MHz, 0 for none.
    pub fn from_abi(coupling: u8, bandwidth_mhz: u32) -> Option<Self> {
        let coupling = match coupling {
            0 => InputCoupling::Dc,
            1 => InputCoupling::Ac,
            2 => InputCoupling::Gnd,
            _ => return None,
        };
        let filter = match bandwidth_mhz {
            20 => 2,
            70 => 0,
            100 => 6,
            125 => 7,
            0 | 250 => 10,
            _ => return None,
        };
        Some(Self { coupling, filter })
    }
}

/// The four front ends as this side last set them.
pub struct InputStage {
    afe: Rt1642,
    /// What each chip is known to hold: the DC relay and the filter.
    dc: [Option<bool>; 4],
    filter: [Option<u32>; 4],
}

impl InputStage {
    pub fn new() -> Self {
        Self { afe: Rt1642::new(), dc: [None; 4], filter: [None; 4] }
    }

    /// Writes only what changes: a register write takes a quarter of a millisecond, and the DC
    /// switch is a relay.
    pub fn apply<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, ch_mask: u8, ch: usize, input: InputAfe) {
        let mut bus = AfeBus::new(gpio, clock);
        if self.filter[ch] != Some(input.filter) {
            self.afe.set_bandwidth(&mut bus, ch, input.filter);
            self.filter[ch] = Some(input.filter);
        }
        let dc = match input.coupling {
            InputCoupling::Dc => Some(true),
            InputCoupling::Ac => Some(false),
            InputCoupling::Gnd => None,
        };
        if let Some(dc) = dc.filter(|&dc| self.dc[ch] != Some(dc)) {
            self.afe.coupling_dc(&mut bus, ch, dc);
            self.dc[ch] = Some(dc);
        }
        if ch_mask & (1 << ch) != 0 {
            let ground = dc.is_none().then_some((0, 1));
            acq::set_channel_gain(f, ch_mask, ch, &acq::wpu_gain(1.0, ground));
        }
    }
}

// --- generator ------------------------------------------------------------------------------------

/// Into high impedance: 10 Vpp, and signal plus offset within +-5 V.
pub const MAX_VPP: f64 = 10.0;
pub const MAX_VOLTS: f64 = 5.0;
pub const MIN_HZ: f64 = 0.01;
/// How often the noise table repeats: one entry per tick of the phase accumulator.
const NOISE_HZ: f64 = afg::CLOCK_UHZ * 1e-6 / afg::WAVE_LEN as f64;
const FULL_SCALE: f64 = 32767.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wave {
    Sine,
    /// High for this share of the period (0..1).
    Pulse(f64),
    /// Rising for this share of the period (0..=1).
    Ramp(f64),
    Noise,
    Dc,
    Arbitrary,
}

impl Wave {
    /// `makepad-dso`'s waveform order: sine, square, ramp, pulse, noise, DC, arbitrary. `percent`
    /// is a square's or pulse's duty cycle or a ramp's symmetry.
    pub fn from_abi(wave: u32, percent: f64) -> Option<Self> {
        Some(match wave {
            0 => Self::Sine,
            1 | 3 if (1.0..=99.0).contains(&percent) => Self::Pulse(percent / 100.0),
            2 if (0.0..=100.0).contains(&percent) => Self::Ramp(percent / 100.0),
            4 => Self::Noise,
            5 => Self::Dc,
            6 => Self::Arbitrary,
            _ => return None,
        })
    }

    fn max_hz(self) -> f64 {
        match self {
            Self::Sine => 25e6,
            Self::Ramp(_) => 1e6,
            _ => 10e6,
        }
    }

    /// One full-scale period; None for the arbitrary table, which the app loads.
    fn table(self) -> Option<Vec<i16>> {
        let points = |f: &dyn Fn(f64) -> f64| {
            (0..afg::WAVE_LEN).map(|i| (FULL_SCALE * f(i as f64 / afg::WAVE_LEN as f64)).round() as i16).collect()
        };
        Some(match self {
            Self::Sine => sine_table(),
            Self::Pulse(duty) => points(&|t| if t < duty { 1.0 } else { -1.0 }),
            Self::Ramp(rise) => points(&|t| if t < rise { 2.0 * t / rise - 1.0 } else { 1.0 - 2.0 * (t - rise) / (1.0 - rise) }),
            Self::Noise => {
                let mut x = 0x9e37_79b9u32;
                (0..afg::WAVE_LEN)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        ((x >> 16) as u16 as i16).max(-i16::MAX)
                    })
                    .collect()
            }
            Self::Dc => vec![0; afg::WAVE_LEN],
            Self::Arbitrary => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AfgSettings {
    pub wave: Wave,
    pub hz: f64,
    pub vpp: f64,
    pub offset_v: f64,
    pub phase_deg: f64,
}

impl AfgSettings {
    /// Everything the hardware is told passes through here. NaN and infinity fail every range.
    fn valid(&self) -> bool {
        let (hz, vpp) = self.effective();
        (MIN_HZ..=self.wave.max_hz()).contains(&hz)
            && (0.0..=MAX_VPP).contains(&vpp)
            && self.offset_v.abs() + vpp / 2.0 <= MAX_VOLTS
            && (-360.0..=360.0).contains(&self.phase_deg)
    }

    /// Frequency and Vpp: noise has no frequency of its own, DC neither one nor the other.
    fn effective(&self) -> (f64, f64) {
        match self.wave {
            Wave::Noise => (NOISE_HZ, self.vpp),
            Wave::Dc => (1_000.0, 0.0),
            _ => (self.hz, self.vpp),
        }
    }

    fn relay_code(&self) -> u8 {
        let peak_mv = (self.effective().1 * 500.0).ceil() as u32;
        let offset_mv = (self.offset_v.abs() * 1000.0).ceil() as i32;
        afg_relay_code(peak_mv, offset_mv, self.wave == Wave::Dc)
    }
}

/// The DACs' measured scale in one output range (relay code).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelCal {
    /// Amplitude codes per volt of peak.
    pub amp_per_v: f64,
    /// Offset code of 0 V, and codes per volt (negative on an inverting path).
    pub offset_zero: f64,
    pub offset_per_v: f64,
}

impl LevelCal {
    fn valid(&self) -> bool {
        self.amp_per_v.is_finite() && self.amp_per_v > 0.0
            && self.offset_per_v.is_finite() && self.offset_per_v != 0.0
            && (0.0..=65535.0).contains(&self.offset_zero)
    }

    /// The amplitude and offset codes; None when a DAC cannot reach the level.
    fn codes(&self, s: &AfgSettings) -> Option<(u16, u16)> {
        let code = |v: f64| (0.0..=65535.0).contains(&v.round()).then_some(v.round() as u16);
        code(s.effective().1 / 2.0 * self.amp_per_v).zip(code(self.offset_zero + s.offset_v * self.offset_per_v))
    }
}

/// Every code `afg_relay_code` gives.
const RANGES: [u8; 12] = [0x10, 0x11, 0x14, 0x15, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f];

pub struct Generator {
    afg: Afg,
    settings: Option<AfgSettings>,
    arbitrary: Option<Vec<i16>>,
    cal: [Option<LevelCal>; 32],
    /// The waveform whose table is in the FPGA.
    loaded: Option<Wave>,
    /// The output is on, in this range.
    on: Option<u8>,
}

impl Generator {
    pub fn new() -> Self {
        Self { afg: Afg::new(), settings: None, arbitrary: None, cal: [None; 32], loaded: None, on: None }
    }

    /// The output off, with the amplitude DAC at zero. Writes the registers even when the output
    /// should be off already: a previous boot may have left it on.
    pub fn off<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C) {
        self.afg.enable(f, gpio, clock, 0, false);
        f.wr(afg::BANK_A, 1);
        f.wr(afg::AMP, 0xffff);
        f.wr(afg::BANK_A, 0);
        self.on = None;
    }

    /// New settings, on the output at once while it is on. Refused settings change nothing.
    pub fn configure<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, s: AfgSettings) -> i32 {
        if !s.valid() || s.wave == Wave::Arbitrary && self.arbitrary.is_none() {
            return -EINVAL;
        }
        if let Err(e) = self.levels(&s) {
            // Fine while the output is off; an output that is on keeps its present settings.
            if self.on.is_some() || e != -ENODATA {
                return e;
            }
        }
        self.settings = Some(s);
        if self.on.is_some() {
            return self.drive(f, gpio, clock);
        }
        0
    }

    pub fn output<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, on: bool) -> i32 {
        if !on {
            self.off(f, gpio, clock);
            return 0;
        }
        self.drive(f, gpio, clock)
    }

    /// One period of 2..=8192 points, stretched over the FPGA's 8192.
    pub fn load_wave<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, samples: &[i16]) -> i32 {
        let n = samples.len();
        if !(2..=afg::WAVE_LEN).contains(&n) {
            return -EINVAL;
        }
        let at = |i: usize| f64::from(samples[i % n].max(-i16::MAX));
        self.arbitrary = Some((0..afg::WAVE_LEN).map(|i| {
            let (k, part) = (i * n / afg::WAVE_LEN, (i * n % afg::WAVE_LEN) as f64 / afg::WAVE_LEN as f64);
            (at(k) + (at(k + 1) - at(k)) * part).round() as i16
        }).collect());
        if self.loaded == Some(Wave::Arbitrary) {
            self.loaded = None;
            if self.on.is_some() {
                return self.drive(f, gpio, clock);
            }
        }
        0
    }

    /// The scale of one range. The output goes off when it is on in that range.
    pub fn set_level_cal<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, range: u32, cal: LevelCal) -> i32 {
        if !RANGES.iter().any(|&r| u32::from(r) == range) || !cal.valid() {
            return -EINVAL;
        }
        if self.on == Some(range as u8) {
            self.off(f, gpio, clock);
        }
        self.cal[range as usize] = Some(cal);
        0
    }

    fn levels(&self, s: &AfgSettings) -> Result<(u8, (u16, u16)), i32> {
        let range = s.relay_code();
        let cal = self.cal[range as usize].ok_or(-ENODATA)?;
        Ok((range, cal.codes(s).ok_or(-EINVAL)?))
    }

    /// Puts the settings on the hardware with the output on. A new table or range goes in with
    /// the output off: the relays never switch a live signal, and the DAC never drives one
    /// range with another's code.
    fn drive<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C) -> i32 {
        let Some(s) = self.settings else { return -EINVAL };
        let (range, (amp, offset)) = match self.levels(&s) {
            Ok(levels) => levels,
            Err(e) => return e,
        };
        let rebuild = self.on != Some(range) || self.loaded != Some(s.wave);
        if rebuild {
            self.off(f, gpio, clock);
            if self.loaded != Some(s.wave) {
                let table = s.wave.table();
                let Some(table) = table.as_ref().or(self.arbitrary.as_ref()) else { return -EINVAL };
                self.afg.upload_wave(f, table);
                self.loaded = Some(s.wave);
            }
            self.afg.basic_mode(f);
        }
        self.afg.set_frequency(f, (s.effective().0 * 1e6).round() as u64);
        self.afg.set_phase(f, (s.phase_deg.rem_euclid(360.0) * 1000.0) as u32);
        if rebuild {
            // Relays first, with the amplitude still at zero.
            self.afg.set_relays(gpio, clock, range);
        }
        self.afg.set_level(f, amp, offset);
        if rebuild {
            self.afg.enable(f, gpio, clock, range, true);
            self.on = Some(range);
        }
        0
    }
}

// --- the host symbols -----------------------------------------------------------------------------

#[cfg(not(test))]
pub use host::*;

#[cfg(not(test))]
mod host {
    use super::super::{apply_pending_config, barred, leased, use_bridge, AcqBridge, BRIDGE_STATE};
    use super::*;
    use crate::hal_mali::{PalClock, PalMmio};
    use std::sync::Mutex;

    const EPERM: i32 = 1;
    const ENODEV: i32 = 19;

    struct FrontEnd {
        gpio: SocGpio<PalMmio>,
        inputs: InputStage,
        generator: Generator,
    }

    /// Taken after `ACQ_BRIDGE`, always.
    static FRONT_END: Mutex<Option<FrontEnd>> = Mutex::new(None);

    /// `run` with the FPGA and the front end, which it sets up at its first use.
    fn with_front_end(run: impl FnOnce(&mut AcqBridge, &mut FrontEnd, &PalClock) -> i32) -> i32 {
        let status = BRIDGE_STATE.get().status();
        if status != 0 {
            return status;
        }
        let mut held = use_bridge();
        let Some(eng) = held.bridge.as_mut() else { return -ENODEV };
        let clock = PalClock::new(eng.pal);
        let mut slot = FRONT_END.lock().unwrap_or_else(|e| e.into_inner());
        let front = slot.get_or_insert_with(|| {
            let mut gpio = SocGpio::new(PalMmio::from_pa);
            let mut generator = Generator::new();
            // Before the relay lines move: a previous boot may have left the output on.
            generator.off(&mut eng.fpga, &mut gpio, &clock);
            gpio.open_afg();
            gpio.open_afe();
            FrontEnd { gpio, inputs: InputStage::new(), generator }
        });
        run(eng, front, &clock)
    }

    /// Coupling 0 DC, 1 AC, 2 GND; bandwidth limit 20, 70, 100 or 125 MHz, 250 or 0 for all of it.
    /// Send it for every channel after `__mkp_dho900_configure`.
    #[no_mangle]
    pub extern "C" fn __mkp_dho900_set_input_afe(ch: u8, coupling: u8, bandwidth_mhz: u32) -> i32 {
        if barred() { return -EPERM; }
        let Some(input) = InputAfe::from_abi(coupling, bandwidth_mhz).filter(|_| (1..=4).contains(&ch)) else { return -EINVAL };
        with_front_end(|eng, front, clock| {
            // Settings still waiting would put the channel's gain back to 1.
            apply_pending_config(eng);
            front.inputs.apply(&mut eng.fpga, &mut front.gpio, clock, eng.ch_mask, usize::from(ch - 1), input);
            0
        })
    }

    /// Waveform in `makepad-dso`'s order ([`Wave::from_abi`]), Hz, Vpp and offset into high
    /// impedance. `-EINVAL` for anything out of range, `-ENODATA` when the output is on and the
    /// new level needs a range without a scale; the output then keeps its settings.
    #[no_mangle]
    pub extern "C" fn __mkp_dho900_afg_configure(wave: u32, hz: f64, vpp: f64, offset_v: f64, phase_deg: f64, percent: f64) -> i32 {
        if barred() { return -EPERM; }
        let Some(wave) = Wave::from_abi(wave, percent) else { return -EINVAL };
        with_front_end(|eng, front, clock| {
            front.generator.configure(&mut eng.fpga, &mut front.gpio, clock, AfgSettings { wave, hz, vpp, offset_v, phase_deg })
        })
    }

    /// One period of `len` (2..=8192) signed samples.
    #[no_mangle]
    pub extern "C" fn __mkp_dho900_afg_load_wave(samples: *const i16, len: usize) -> i32 {
        if barred() { return -EPERM; }
        if samples.is_null() || !samples.is_aligned() || !(2..=afg::WAVE_LEN).contains(&len) { return -EINVAL; }
        // SAFETY: the caller passes `len` readable samples; null, alignment and size are checked.
        let samples = unsafe { core::slice::from_raw_parts(samples, len) };
        with_front_end(|eng, front, clock| front.generator.load_wave(&mut eng.fpga, &mut front.gpio, clock, samples))
    }

    /// The measured scale of one range (`afg_relay_code`), until the next restart.
    #[no_mangle]
    pub extern "C" fn __mkp_dho900_afg_set_level_cal(range: u32, amp_per_v: f64, offset_zero: f64, offset_per_v: f64) -> i32 {
        if barred() { return -EPERM; }
        with_front_end(|eng, front, clock| {
            front.generator.set_level_cal(&mut eng.fpga, &mut front.gpio, clock, range, LevelCal { amp_per_v, offset_zero, offset_per_v })
        })
    }

    /// `-ENODATA` when switched on in a range without a scale.
    #[no_mangle]
    pub extern "C" fn __mkp_dho900_afg_output(on: u8) -> i32 {
        if barred() { return -EPERM; }
        with_front_end(|eng, front, clock| front.generator.output(&mut eng.fpga, &mut front.gpio, clock, on != 0))
    }

    /// Open to an app that a newer one replaced too: its shutdown must still end its output.
    #[no_mangle]
    pub extern "C" fn __mkp_dho900_afg_safe_off() -> i32 {
        if leased() { return -EPERM; }
        with_front_end(|eng, front, clock| {
            front.generator.off(&mut eng.fpga, &mut front.gpio, clock);
            0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mock::{Sim, SimClock};
    use std::{cell::RefCell, collections::BTreeMap};

    #[test]
    fn coupling_and_bandwidth_write_their_two_registers_and_only_changes() {
        let sim = Sim::new();
        let clock = SimClock::default();
        let (mut f, mut gpio, mut inputs) = (Fpga::new(sim.fpga()), sim.gpio(), InputStage::new());
        let mut apply = |ch: usize, coupling: u8, mhz: u32| {
            sim.st().afe_writes[ch].clear();
            sim.st().writes.clear();
            inputs.apply(&mut f, &mut gpio, &clock, 0b0011, ch, InputAfe::from_abi(coupling, mhz).unwrap());
            sim.st().afe_writes[ch].clone()
        };
        assert_eq!(apply(0, 0, 0), [(0x2e, 0x1fff), (0x07, 0x8440)], "the first call states both");
        assert_eq!(apply(0, 0, 250), [], "250 MHz is all of it: nothing changes");
        assert_eq!(apply(0, 1, 0), [(0x07, 0x0440)], "AC clears the DC bit alone");
        assert_eq!(apply(0, 1, 20), [(0x2e, 0x1905)], "20 MHz");
        assert_eq!(apply(0, 1, 70), [(0x2e, 0x1917)], "70 MHz");
        assert_eq!(apply(0, 1, 100), [(0x2e, 0x1957)], "100 MHz");
        assert_eq!(apply(0, 1, 125), [(0x2e, 0x1997)], "125 MHz");
        assert_eq!(apply(0, 0, 250), [(0x2e, 0x1fff), (0x07, 0x8440)], "back to DC and 250 MHz");
        assert_eq!(sim.st().afe_regs[1], [0; 0x40], "the other chips hear nothing");

        // Ground: the relay stays, the read path answers 0 V whatever the ADC says.
        let path = || {
            let st = sim.st();
            (st.reg(acq::wpu::GAIN[0]), st.reg(acq::wpu::OFFSET[0]))
        };
        assert_eq!(apply(0, 2, 250), [], "GND moves no relay");
        assert_eq!(path(), (0, 32768));
        assert_eq!(apply(0, 0, 250), []);
        assert_eq!(path(), (1024, 0));
        apply(2, 0, 0);
        assert!(sim.st().writes.is_empty(), "a channel that is off has no read path to set");
        for (coupling, mhz) in [(3, 0), (0, 21), (255, 250)] {
            assert_eq!(InputAfe::from_abi(coupling, mhz), None);
        }
    }

    const CAL: LevelCal = LevelCal { amp_per_v: 20_000.0, offset_zero: 32_768.0, offset_per_v: -6_000.0 };

    fn sine(hz: f64, vpp: f64, offset_v: f64) -> AfgSettings {
        AfgSettings { wave: Wave::Sine, hz, vpp, offset_v, phase_deg: 90.0 }
    }

    struct Bench {
        sim: Sim,
        clock: SimClock,
        f: Fpga<mock::SimFpga>,
        gpio: mock::SimGpio,
        gen: Generator,
    }

    impl Bench {
        fn new() -> Self {
            let sim = Sim::new();
            Self { f: Fpga::new(sim.fpga()), gpio: sim.gpio(), sim, clock: SimClock::default(), gen: Generator::new() }
        }
        fn calibrated() -> Self {
            let mut b = Self::new();
            for range in [0x10, 0x11] {
                assert_eq!(b.gen.set_level_cal(&mut b.f, &mut b.gpio, &b.clock, range, CAL), 0);
            }
            b
        }
        fn configure(&mut self, s: AfgSettings) -> i32 {
            self.gen.configure(&mut self.f, &mut self.gpio, &self.clock, s)
        }
        fn output(&mut self, on: bool) -> i32 {
            self.gen.output(&mut self.f, &mut self.gpio, &self.clock, on)
        }
        fn load(&mut self, samples: &[i16]) -> i32 {
            self.gen.load_wave(&mut self.f, &mut self.gpio, &self.clock, samples)
        }
        fn live(&self) -> bool {
            let st = self.sim.st();
            st.reg(afg::CTRL) == 1 || st.gpio_level(pins::FG_M2C)
        }
        /// The table the FPGA holds: its samples since the last start of an upload.
        fn table(&self) -> Vec<i16> {
            let st = self.sim.st();
            let start = st.writes.iter().rposition(|w| w.0 == afg::WAVE_START).unwrap();
            st.writes[start..].iter().filter(|w| w.0 == afg::WAVE_DATA).map(|w| w.1 as i16).collect()
        }
    }

    #[test]
    fn output_sets_table_frequency_phase_level_and_range_before_it_goes_on() {
        let mut b = Bench::calibrated();
        assert_eq!(b.configure(sine(1_000.0, 2.0, 0.5)), 0);
        assert!(!b.live() && b.sim.st().afg_relay_history.is_empty(), "configuring alone moves nothing");
        assert_eq!(b.output(true), 0);
        assert!(b.live());
        assert_eq!(b.table(), sine_table());
        {
            let st = b.sim.st();
            let inc = 28_823_037_615u64;
            assert_eq!(afg::INC.map(|r| st.reg(r)), [0, 1, 2, 3].map(|i| ((inc >> (16 * i)) & 0xffff) as u32), "1 kHz");
            assert_eq!(st.reg(afg::PHASE), 16_384, "90 degrees");
            assert_eq!((st.reg(afg::AMP), st.reg(afg::OFFSET)), (0xffff - 20_000, 32_768 - 3_000), "1 V peak, +0.5 V");
            assert_eq!(st.afg_relay_history.last(), Some(&0x10), "the 2 V peak range");
            let on = st.writes.iter().rposition(|w| *w == (afg::CTRL, 1)).unwrap();
            assert!(st.writes[on + 1..].iter().all(|w| *w == (afg::BANK_B, 0)), "the output goes on last");
        }

        // Within the range a change reaches the live output without an interruption.
        b.sim.st().writes.clear();
        assert_eq!(b.configure(sine(2_000.0, 1.5, 0.0)), 0);
        assert!(b.live() && b.sim.st().writes.iter().all(|w| w.0 != afg::CTRL && w.0 != afg::WAVE_DATA));

        // A new range switches its relays with the output off and the amplitude at zero.
        b.sim.st().writes.clear();
        assert_eq!(b.configure(sine(2_000.0, 1.0, 0.0)), 0);
        let writes = b.sim.st().writes.clone();
        let ctrl: Vec<_> = writes.iter().filter(|w| w.0 == afg::CTRL).map(|w| w.1).collect();
        assert_eq!((ctrl.first(), ctrl.last()), (Some(&0), Some(&1)));
        assert_eq!(writes.iter().find(|w| w.0 == afg::AMP), Some(&(afg::AMP, 0xffff)));
        assert_eq!(b.sim.st().afg_relay_history.last(), Some(&0x11));

        assert_eq!(b.output(false), 0);
        assert!(!b.live() && b.sim.st().reg(afg::AMP) == 0xffff);
    }

    #[test]
    fn standard_and_arbitrary_tables_fill_the_ram() {
        let mut b = Bench::calibrated();
        let shape = |wave| AfgSettings { wave, ..sine(1_000.0, 2.0, 0.0) };
        assert_eq!(b.configure(shape(Wave::Arbitrary)), -EINVAL, "no table loaded yet");
        assert_eq!(b.configure(shape(Wave::from_abi(1, 25.0).unwrap())), 0);
        assert_eq!(b.output(true), 0);
        let t = b.table();
        assert_eq!((t.len(), t.iter().filter(|v| **v == 32767).count(), t[8191]), (8192, 2048, -32767), "25 % duty");
        assert_eq!(b.configure(shape(Wave::Ramp(1.0))), 0);
        let t = b.table();
        assert!(t[0] == -32767 && t[4096] == 0 && t[8191] > 32750, "a rising sawtooth");
        assert!([0.0, 0.5, 1.0].iter().all(|r| Wave::Ramp(*r).table().unwrap().iter().all(|v| *v != i16::MIN)));
        let noise = Wave::Noise.table().unwrap();
        let mean = noise.iter().map(|v| f64::from(*v)).sum::<f64>() / 8192.0;
        assert!(mean.abs() < 1_000.0 && noise.iter().any(|v| *v > 32_000) && noise.iter().any(|v| *v < -32_000));

        let mine: Vec<i16> = (0..8192).map(|i| (i * 7 % 65_535 - 32_767) as i16).collect();
        assert_eq!(b.load(&mine), 0);
        assert_eq!(b.configure(shape(Wave::Arbitrary)), 0);
        assert_eq!(b.table(), mine, "8192 points go in as they are");
        assert_eq!(b.load(&[0, 32767, 0, i16::MIN]), 0);
        assert!(b.live(), "a new table replaces the one on the output");
        let t = b.table();
        assert_eq!((t[0], t[1024], t[2048], t[6144], t[7168]), (0, 16384, 32767, -32767, -16384), "stretched, and never past full scale");
        assert_eq!((b.load(&[1]), b.load(&vec![0; 8193])), (-EINVAL, -EINVAL));
    }

    #[test]
    fn refuses_bad_settings_and_unmeasured_ranges_without_touching_the_output() {
        let mut b = Bench::calibrated();
        assert_eq!(b.output(true), -EINVAL, "nothing configured");
        assert_eq!(b.configure(sine(1_000.0, 2.0, 0.0)), 0);
        assert_eq!(b.output(true), 0);
        let before = b.sim.st().regs.clone();
        let count = b.sim.st().writes.len();
        let nan = f64::NAN;
        let inf = f64::INFINITY;
        for s in [
            sine(nan, 1.0, 0.0), sine(1e3, nan, 0.0), sine(1e3, 1.0, nan), sine(inf, 1.0, 0.0), sine(1e3, inf, 0.0), sine(1e3, 1.0, -inf),
            sine(0.0, 1.0, 0.0), sine(-1.0, 1.0, 0.0), sine(25.1e6, 1.0, 0.0), sine(1e3, 10.1, 0.0), sine(1e3, -1.0, 0.0),
            sine(1e3, 6.0, 2.1), sine(1e3, 0.0, 5.1), AfgSettings { phase_deg: nan, ..sine(1e3, 1.0, 0.0) },
            AfgSettings { wave: Wave::Pulse(0.5), ..sine(11e6, 1.0, 0.0) },
        ] {
            assert_eq!(b.configure(s), -EINVAL, "{s:?}");
        }
        assert_eq!(b.configure(sine(1e3, 6.0, 0.0)), -ENODATA, "3 V peak needs range 0x15, which has no scale");
        assert_eq!(b.sim.st().writes.len(), count, "the live output never noticed");
        assert_eq!(b.sim.st().regs, before);
        for (wave, percent) in [(1, 0.5), (1, nan), (2, 101.0), (3, 100.0), (7, 50.0)] {
            assert_eq!(Wave::from_abi(wave, percent), None);
        }

        // Without any scale the settings are taken and the output stays off.
        let mut b = Bench::new();
        assert_eq!(b.configure(sine(1e3, 1.0, 0.0)), 0);
        assert_eq!(b.output(true), -ENODATA);
        assert!(!b.live() && b.sim.st().afg_relay_history.is_empty());
        for (range, cal) in [(0x20, CAL), (0x12, CAL), (0x10, LevelCal { amp_per_v: 0.0, ..CAL }), (0x10, LevelCal { offset_per_v: nan, ..CAL }), (0x10, LevelCal { offset_zero: 70_000.0, ..CAL })] {
            assert_eq!(b.gen.set_level_cal(&mut b.f, &mut b.gpio, &b.clock, range, cal), -EINVAL);
        }
        // A scale that would need more than the DAC has is refused, not clamped.
        let steep = LevelCal { amp_per_v: 200_000.0, ..CAL };
        assert_eq!(b.gen.set_level_cal(&mut b.f, &mut b.gpio, &b.clock, 0x11, steep), 0);
        assert_eq!(b.output(true), -EINVAL);
        assert!(!b.live());
    }

    #[test]
    fn safe_off_ends_any_output_even_one_it_did_not_start() {
        let mut b = Bench::calibrated();
        b.configure(sine(1_000.0, 2.0, 1.0));
        b.output(true);
        b.gen.off(&mut b.f, &mut b.gpio, &b.clock);
        assert!(!b.live());

        // Left on by the boot before: this side's state knows nothing of it.
        b.sim.st().regs.insert(afg::CTRL, 1);
        b.gpio.set(pins::FG_M2C, true);
        let mut fresh = Generator::new();
        fresh.off(&mut b.f, &mut b.gpio, &b.clock);
        assert!(!b.live() && b.sim.st().reg(afg::AMP) == 0xffff);

        // A new scale for the range in use needs a new decision to switch on.
        b.output(true);
        assert_eq!(b.gen.set_level_cal(&mut b.f, &mut b.gpio, &b.clock, 0x10, CAL), 0);
        assert!(!b.live());
    }

    thread_local! { static REGS: RefCell<BTreeMap<u64, u32>> = const { RefCell::new(BTreeMap::new()) }; }

    struct FakeSoc(u64);
    impl Mmio for FakeSoc {
        fn r8(&self, _: u32) -> u8 { unreachable!() }
        fn r16(&self, _: u32) -> u16 { unreachable!() }
        fn r32(&self, off: u32) -> u32 { REGS.with_borrow(|r| r.get(&(self.0 + u64::from(off))).copied().unwrap_or(0)) }
        fn w8(&self, _: u32, _: u8) { unreachable!() }
        fn w16(&self, _: u32, _: u16) { unreachable!() }
        fn w32(&self, off: u32, v: u32) { REGS.with_borrow_mut(|r| { r.insert(self.0 + u64::from(off), v); }) }
    }

    #[test]
    fn gpio_setup_leaves_the_fan_running() {
        let fan = 1 << pins::FAN_POWER.idx;
        REGS.with_borrow_mut(|r| r.extend([(0xff79_0000, fan), (0xff79_0004, fan)]));
        let reg = |a: u64| REGS.with_borrow(|r| r.get(&a).copied().unwrap_or(0));
        let mut gpio = SocGpio::new(FakeSoc);
        gpio.open_afg();
        gpio.open_afe();
        let path = 1 << pins::FG_M2C.idx;
        assert_eq!((reg(0xff79_0000), reg(0xff79_0004)), (fan, fan | path));
        assert_eq!((reg(0xff78_8000), reg(0xff78_8004)), (0, 0x1f << 26), "GPIO3_D2..D6 low");
        let cs = pins::AFE_CS.iter().fold(0, |m, p| m | 1 << p.idx);
        assert_eq!((reg(0xff78_0000), reg(0xff78_0004)), (cs, cs | 1 << pins::AFE_SCLK.idx | 1 << pins::AFE_MOSI.idx));
        assert_eq!(reg(0xff77_e000 + 0x28), 0b11 << 26, "GPIO4_C5 is a GPIO");
        gpio.set(pins::FG_M2C, true);
        assert_eq!(reg(0xff79_0000), fan | path);
        gpio.set(pins::FG_M2C, false);
        assert_eq!(reg(0xff79_0000), fan);
        REGS.with_borrow_mut(|r| r.insert(0xff78_0050, 1 << pins::AFE_MISO.idx));
        assert!(gpio.get(pins::AFE_MISO));
    }
}
