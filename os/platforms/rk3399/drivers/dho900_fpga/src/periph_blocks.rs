//! The smaller FPGA blocks: function generator (AFG), logic analyzer (LA), frequency counter,
//! a software DVM over captured samples, the roll / scan / segmented / average / mask helpers of
//! the sequencer, the FPGA's XADC monitor, and the calibration file container.

use crate::acq_tpu_wpu::{self, scu};
use crate::adc_spu::reg as areg;
use crate::bus::{pins, Fpga, FpgaBus, GpioBus};
use crate::util::{fabs, sin, sqrt, trunc_i64};
use alloc::vec::Vec;
use makepad_os_core::drv::Clock;

// --- AFG ------------------------------------------------------------------------------------------

pub mod afg {
    pub const CTRL: u32 = 0x3000;
    pub const FM_DEV: [u32; 3] = [0x3004, 0x3008, 0x300c];
    pub const MODE_B: u32 = 0x3010;
    pub const MODE_A: u32 = 0x3014;
    pub const WAVE_START: u32 = 0x3030;
    pub const WAVE_END: u32 = 0x3034;
    pub const WAVE_DATA: u32 = 0x3038;
    pub const PHASE: u32 = 0x3040;
    pub const INC: [u32; 4] = [0x3048, 0x304c, 0x3050, 0x3054];
    pub const AMP: u32 = 0x3070;
    pub const OFFSET: u32 = 0x3078;
    /// Bank selects: write 1, the bank's registers, then 0.
    pub const BANK_B: u32 = 0x3ff0;
    pub const BANK_M: u32 = 0x3ff4;
    pub const BANK_A: u32 = 0x3ff8;
    pub const WAVE_LEN: usize = 8192;
    /// Phase accumulator clock: 156.25 MHz in uHz.
    pub const CLOCK_UHZ: f64 = 1.5625e14;
    pub const MOD_CLOCK_UHZ: f64 = 7.8125e13;
    pub const RELAY_SETTLE_NS: u64 = 3_000_000;
}

const TWO_52: f64 = 4_503_599_627_370_496.0;
const TWO_48: f64 = 281_474_976_710_656.0;

/// Phase increment of a frequency in uHz (52-bit accumulator).
pub fn afg_increment(f_uhz: u64) -> u64 {
    trunc_i64(f_uhz as f64 / afg::CLOCK_UHZ * TWO_52) as u64
}

/// The increment that plays one table sample every 1/`rate_hz` seconds: the table repeats at
/// `rate_hz / 8192`. A table sample is 2^39 of the accumulator.
pub fn afg_stream_increment(rate_hz: u32) -> u64 {
    (u64::from(rate_hz) << 39) / 156_250_000
}

pub fn afg_mod_increment(f_uhz: u64) -> u64 {
    trunc_i64(f_uhz as f64 / afg::MOD_CLOCK_UHZ * TWO_48) as u64
}

pub fn afg_phase_word(mdeg: u32) -> u32 {
    trunc_i64(mdeg as f64 * 0.001 * 65536.0 / 360.0) as u32
}

/// FM deviation words for 0x3004/0x3008/0x300c.
pub fn afg_fm_words(dev_uhz: u64) -> [u32; 3] {
    let d = trunc_i64(dev_uhz as f64 / afg::CLOCK_UHZ * TWO_48) as u64;
    [((d & 0x7fff) << 1) as u32, ((d >> 15) & 0xffff) as u32, ((d >> 31) & 0xffff) as u32]
}

/// Output relay code (5 lines AFG_IN) for an amplitude and offset (both peak volts, in mV).
pub fn afg_relay_code(amp_mv: u32, offset_mv: i32, dc: bool) -> u8 {
    let o = offset_mv.unsigned_abs();
    if dc {
        return if o <= 2000 { 0x1b } else { 0x1f };
    }
    if amp_mv > 6000 {
        return 0x14;
    }
    if amp_mv > 2000 {
        return 0x15;
    }
    let steps: [(u32, u8, u8); 6] = [(5, 0x1b, 0x1f), (165, 0x1a, 0x1f), (54, 0x19, 0x1f), (180, 0x18, 0x1e), (590, 0x11, 0x1d), (2000, 0x10, 0x1c)];
    let low_offset = o <= 2000;
    for (i, &(lim, near, far)) in steps.iter().enumerate() {
        // The 16.5 mV step is kept in tenths to avoid floats.
        let within = if i == 1 { amp_mv * 10 <= lim } else { amp_mv <= lim };
        if within {
            return if low_offset { near } else { far };
        }
    }
    0x10
}

pub struct Afg {
    relay: Option<u8>,
}

impl Default for Afg {
    fn default() -> Self {
        Self::new()
    }
}

impl Afg {
    pub fn new() -> Self {
        Self { relay: None }
    }

    fn bank<B: FpgaBus>(f: &mut Fpga<B>, sel: u32, body: impl FnOnce(&mut Fpga<B>)) {
        f.wr(sel, 1);
        body(f);
        f.wr(sel, 0);
    }

    pub fn set_frequency<B: FpgaBus>(&mut self, f: &mut Fpga<B>, f_uhz: u64) {
        self.set_increment(f, afg_increment(f_uhz));
    }

    pub fn set_increment<B: FpgaBus>(&mut self, f: &mut Fpga<B>, inc: u64) {
        Self::bank(f, afg::BANK_A, |f| {
            for (i, &r) in afg::INC.iter().enumerate() {
                f.wr(r, ((inc >> (16 * i)) & 0xffff) as u32);
            }
        });
    }

    pub fn set_phase<B: FpgaBus>(&mut self, f: &mut Fpga<B>, mdeg: u32) {
        Self::bank(f, afg::BANK_A, |f| f.wr(afg::PHASE, afg_phase_word(mdeg)));
    }

    /// Amplitude and offset DAC codes.
    pub fn set_level<B: FpgaBus>(&mut self, f: &mut Fpga<B>, amp_code: u16, offset_code: u16) {
        Self::bank(f, afg::BANK_A, |f| {
            f.wr(afg::AMP, 0xffff - u32::from(amp_code));
            f.wr(afg::OFFSET, u32::from(offset_code));
        });
    }

    pub fn set_fm_deviation<B: FpgaBus>(&mut self, f: &mut Fpga<B>, dev_uhz: u64) {
        let w = afg_fm_words(dev_uhz);
        Self::bank(f, afg::BANK_M, |f| {
            for (r, v) in afg::FM_DEV.iter().zip(w) {
                f.wr(*r, v);
            }
        });
    }

    /// Uploads one period of the carrier (8192 signed samples).
    pub fn upload_wave<B: FpgaBus>(&mut self, f: &mut Fpga<B>, wave: &[i16]) {
        Self::bank(f, afg::BANK_B, |f| {
            f.wr(afg::CTRL, 0);
            f.wr(afg::WAVE_START, 0);
            f.wr(afg::WAVE_END, (afg::WAVE_LEN - 1) as u32);
            for &s in wave.iter().take(afg::WAVE_LEN) {
                f.wr_once(afg::WAVE_DATA, s as i32 as u32);
            }
        });
    }

    /// Writes the table from `start_idx` on and leaves CTRL alone, so the output plays on. Samples
    /// past the end of the table are dropped. That the FPGA takes them without a gap is what
    /// [`afg_probe_judge`] tells.
    pub fn write_wave_slice<B: FpgaBus>(&mut self, f: &mut Fpga<B>, start_idx: usize, samples: &[i16]) {
        let n = samples.len().min(afg::WAVE_LEN.saturating_sub(start_idx));
        if n == 0 {
            return;
        }
        Self::bank(f, afg::BANK_B, |f| {
            f.wr(afg::WAVE_START, start_idx as u32);
            f.wr(afg::WAVE_END, (start_idx + n - 1) as u32);
            for &s in &samples[..n] {
                f.wr_once(afg::WAVE_DATA, s as i32 as u32);
            }
        });
    }

    /// No modulation.
    pub fn basic_mode<B: FpgaBus>(&mut self, f: &mut Fpga<B>) {
        Self::bank(f, afg::BANK_M, |f| {
            f.wr(afg::CTRL, 0);
            f.wr(afg::MODE_A, 0x7fde);
            f.wr(afg::MODE_B, 0xffff);
        });
    }

    /// Output relays: when the code changes, the low four lines first, 3 ms, then all five.
    pub fn set_relays<G: GpioBus, C: Clock>(&mut self, gpio: &mut G, clock: &C, code: u8) {
        if self.relay == Some(code) {
            return;
        }
        let put = |gpio: &mut G, c: u8| {
            for (i, &p) in pins::AFG_IN.iter().enumerate() {
                gpio.set(p, c & (1 << i) != 0);
            }
        };
        put(gpio, code & 0x0f);
        clock.wait(afg::RELAY_SETTLE_NS);
        put(gpio, code);
        self.relay = Some(code);
    }

    pub fn enable<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, code: u8, on: bool) {
        if on {
            gpio.set(pins::FG_M2C, true);
            self.set_relays(gpio, clock, code);
        }
        Self::bank(f, afg::BANK_B, |f| f.wr(afg::CTRL, on as u32));
        if !on {
            gpio.set(pins::FG_M2C, false);
        }
    }
}

/// One period of a full-scale sine.
pub fn sine_table() -> Vec<i16> {
    (0..afg::WAVE_LEN).map(|i| trunc_i64(32767.0 * sin(2.0 * core::f64::consts::PI * i as f64 / afg::WAVE_LEN as f64)) as i16).collect()
}

/// How a stream reaches the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfgStreamMode {
    /// The table plays in a loop and the half behind the playhead is filled again.
    PingPong,
    /// Every sample is a write to the offset DAC, with a table of zeros playing.
    Direct,
}

/// A stream's level: the output range and its measured DAC codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AfgStreamLevel {
    pub relay: u8,
    /// The amplitude code of the peak (`PingPong`).
    pub amp: u16,
    /// The offset code of 0 V, and the codes from there to the peak (`Direct`).
    pub offset_zero: u16,
    pub offset_peak: i32,
}

/// Samples a stream refills at a time: half the table.
pub const AFG_HALF: usize = afg::WAVE_LEN / 2;
/// Samples `Direct` asks for at a time.
const AFG_BLOCK: usize = 64;
/// The FPGA's oscillator and the CPU's timer are two crystals, together at most this far apart,
/// and the playhead cannot be read back.
const AFG_CLOCK_PPM: u64 = 100;
/// The playhead's uncertainty, in samples, at which the table starts over: at the first silence,
/// or without one.
const AFG_REANCHOR_QUIET: u64 = 512;
const AFG_REANCHOR: u64 = 1536;
/// One table sample of the phase accumulator, and its clocks per nanosecond (5/32).
const AFG_SAMPLE_BITS: u32 = 39;

/// A stream of samples out of the generator, paced by its own phase accumulator.
///
/// The thread that calls [`Self::service`] owns the generator's registers; nothing on that path
/// allocates, locks or waits. The playhead follows from the time since CTRL went on.
pub struct AfgStream {
    afg: Afg,
    mode: AfgStreamMode,
    level: AfgStreamLevel,
    rate_hz: u32,
    rate_inc: u64,
    inc: u64,
    /// The playhead at `since_ns`, in accumulator units since the start.
    base: u128,
    since_ns: u64,
    started_ns: u64,
    /// Samples handed over since the start.
    written: u64,
    running: bool,
    /// The table or block being filled, and how much of a block is played.
    buf: Vec<i16>,
    at: usize,
    /// Halves or samples that came after their time.
    pub late: u32,
    /// Times the table started over because the two clocks had drifted.
    pub anchors: u32,
}

impl AfgStream {
    /// None for a rate the table cannot follow.
    pub fn new(mode: AfgStreamMode, rate_hz: u32, level: AfgStreamLevel) -> Option<Self> {
        if !(8_000..=192_000).contains(&rate_hz) {
            return None;
        }
        let inc = afg_stream_increment(rate_hz);
        let len = if mode == AfgStreamMode::PingPong { AFG_HALF } else { AFG_BLOCK };
        Some(Self {
            afg: Afg::new(), mode, level, rate_hz, rate_inc: inc, inc, base: 0, since_ns: 0, started_ns: 0, written: 0,
            running: false, buf: alloc::vec![0; len], at: len, late: 0, anchors: 0,
        })
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn increment(&self) -> u64 {
        self.inc
    }

    /// Samples that have left the output by `now`.
    pub fn played(&self, now: u64) -> u64 {
        (self.units(now) >> AFG_SAMPLE_BITS) as u64
    }

    fn units(&self, now: u64) -> u128 {
        self.base + u128::from(self.inc) * u128::from(now.saturating_sub(self.since_ns)) * 5 / 32
    }

    /// When sample `n` is due.
    fn due(&self, n: u64) -> u64 {
        let ahead = (u128::from(n) << AFG_SAMPLE_BITS).saturating_sub(self.base);
        self.since_ns + (ahead * 32).div_ceil(u128::from(self.inc) * 5) as u64
    }

    /// When [`Self::service`] has work again.
    pub fn next_ns(&self) -> u64 {
        match self.mode {
            // The half that was written first is free once the playhead has left it.
            AfgStreamMode::PingPong => self.due(self.written - AFG_HALF as u64),
            AfgStreamMode::Direct => self.due(self.written),
        }
    }

    /// Output on. The levels are at zero while the relays move, and the table is full before the
    /// first sample plays. `fill` gives the next samples.
    pub fn start<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C, fill: &mut dyn FnMut(&mut [i16])) {
        self.quiet(f, gpio, clock);
        self.afg.basic_mode(f);
        self.afg.set_relays(gpio, clock, self.level.relay);
        self.inc = self.rate_inc;
        self.afg.set_increment(f, self.inc);
        self.begin(f, clock, false, fill);
        gpio.set(pins::FG_M2C, true);
        self.running = true;
    }

    /// CTRL off, a new table, CTRL on: the playhead is at sample 0 at a time that is known. `keep`
    /// begins with the half in the buffer.
    fn begin<B: FpgaBus, C: Clock>(&mut self, f: &mut Fpga<B>, clock: &C, keep: bool, fill: &mut dyn FnMut(&mut [i16])) {
        Afg::bank(f, afg::BANK_B, |f| f.wr(afg::CTRL, 0));
        self.afg.set_phase(f, 0);
        let direct = self.mode == AfgStreamMode::Direct;
        if direct {
            self.buf.fill(0);
        }
        for start in (0..afg::WAVE_LEN).step_by(self.buf.len()) {
            if !direct && !(keep && start == 0) {
                fill(&mut self.buf);
            }
            self.afg.write_wave_slice(f, start, &self.buf);
        }
        self.afg.set_level(f, if direct { 0 } else { self.level.amp }, self.level.offset_zero);
        Afg::bank(f, afg::BANK_B, |f| f.wr(afg::CTRL, 1));
        self.since_ns = clock.now_ns();
        self.started_ns = self.since_ns;
        self.base = 0;
        self.at = self.buf.len();
        self.written = if direct { 0 } else { afg::WAVE_LEN as u64 };
    }

    /// Does what is due at this time; true when `fill` gave samples.
    pub fn service<B: FpgaBus, C: Clock>(&mut self, f: &mut Fpga<B>, clock: &C, fill: &mut dyn FnMut(&mut [i16])) -> bool {
        let now = clock.now_ns();
        if !self.running || now < self.next_ns() {
            return false;
        }
        match self.mode {
            AfgStreamMode::PingPong => self.fill_half(f, clock, now, fill),
            AfgStreamMode::Direct => self.put_sample(f, now, fill),
        }
    }

    fn fill_half<B: FpgaBus, C: Clock>(&mut self, f: &mut Fpga<B>, clock: &C, now: u64, fill: &mut dyn FnMut(&mut [i16])) -> bool {
        let played = self.played(now);
        let drift = (now - self.started_ns) / 1000 * u64::from(self.rate_hz) / 1_000_000 * AFG_CLOCK_PPM / 1_000_000;
        let overrun = played + drift + 64 >= self.written;
        if overrun {
            self.late += 1;
        }
        // The buffer still has the half that has just begun to play.
        let quiet = self.buf.iter().all(|s| s.unsigned_abs() < 33);
        if overrun || drift >= AFG_REANCHOR || drift >= AFG_REANCHOR_QUIET && quiet {
            self.anchors += u32::from(!overrun);
            if overrun {
                // What it holds has been heard twice; the source gives one half at a time.
                self.buf.fill(0);
            }
            self.begin(f, clock, true, fill);
            return true;
        }
        fill(&mut self.buf);
        self.afg.write_wave_slice(f, self.written as usize % afg::WAVE_LEN, &self.buf);
        self.written += AFG_HALF as u64;
        true
    }

    fn put_sample<B: FpgaBus>(&mut self, f: &mut Fpga<B>, now: u64, fill: &mut dyn FnMut(&mut [i16])) -> bool {
        let behind = self.played(now).saturating_sub(self.written);
        if behind > 0 {
            self.late = self.late.wrapping_add(1);
        }
        // Samples whose time has passed are skipped, not played late.
        let mut filled = false;
        for _ in 0..=behind.min(AFG_BLOCK as u64) {
            if self.at == self.buf.len() {
                fill(&mut self.buf);
                self.at = 0;
                filled = true;
            }
            self.at += 1;
        }
        self.written = self.written.max(self.played(now)) + 1;
        let v = i32::from(self.level.offset_zero) + i32::from(self.buf[self.at - 1]) * self.level.offset_peak / 32767;
        Afg::bank(f, afg::BANK_A, |f| f.wr_once(afg::OFFSET, v.clamp(0, 0xffff) as u32));
        filled
    }

    /// Plays `ppm` faster or slower than the nominal rate, from `now` on, to follow a source whose
    /// clock is another one.
    pub fn trim<B: FpgaBus>(&mut self, f: &mut Fpga<B>, now: u64, ppm: i32) {
        let inc = (self.rate_inc as i64 + self.rate_inc as i64 * i64::from(ppm.clamp(-1000, 1000)) / 1_000_000) as u64;
        if inc == self.inc {
            return;
        }
        self.base = self.units(now);
        self.since_ns = now;
        self.inc = inc;
        // `Direct` is paced by the CPU: its table of zeros needs no pace.
        if self.mode == AfgStreamMode::PingPong {
            self.afg.set_increment(f, inc);
        }
    }

    /// Output off: CTRL and the output path first, then both DACs to 0 V.
    pub fn stop<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C) {
        self.quiet(f, gpio, clock);
        self.running = false;
    }

    fn quiet<B: FpgaBus, G: GpioBus, C: Clock>(&mut self, f: &mut Fpga<B>, gpio: &mut G, clock: &C) {
        self.afg.enable(f, gpio, clock, 0, false);
        self.afg.set_level(f, 0, self.level.offset_zero);
    }
}

/// What the generator's output says about table writes while it plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfgProbe {
    /// Every half arrived and the output never paused: `PingPong` works.
    Updates,
    /// The first table plays on: writes are ignored, or taken only once.
    Stuck,
    /// The output pauses while the table is written.
    Gaps,
    /// No test tone in the samples: the output is not connected to that input, or the capture
    /// is shorter than nine halves of the table (0.77 s at 48 kHz).
    NoSignal,
}

/// Cycles of the test tone in a half.
const PROBE_CYCLES: usize = 32;

/// The test tone's next half: every third one is at half level, so with two halves in the table
/// no fixed content looks like it.
pub fn afg_probe_half(index: u64, out: &mut [i16]) {
    let level = if index % 3 == 2 { 12_000.0 } else { 24_000.0 };
    let n = out.len();
    for (i, s) in out.iter_mut().enumerate() {
        let turn = (i * PROBE_CYCLES % n) as f64 / n as f64;
        *s = trunc_i64(level * sin(2.0 * core::f64::consts::PI * turn)) as i16;
    }
}

/// Judges a capture of the test tone, taken at `capture_hz` while the tone streams at `rate_hz`.
pub fn afg_probe_judge(samples: &[u16], capture_hz: u32, rate_hz: u32) -> AfgProbe {
    let cycle = (u64::from(capture_hz) * AFG_HALF as u64 / u64::from(rate_hz.max(1))) as usize / PROBE_CYCLES;
    if cycle < 16 || samples.len() / cycle < 9 * PROBE_CYCLES {
        return AfgProbe::NoSignal;
    }
    let swings: Vec<u32> = samples.chunks_exact(cycle).map(|c| {
        let (lo, hi) = c.iter().fold((u16::MAX, 0), |(lo, hi), &v| (v.min(lo), v.max(hi)));
        u32::from(hi - lo)
    }).collect();
    let top = swings.iter().copied().max().unwrap_or(0);
    if top < 1000 {
        return AfgProbe::NoSignal;
    }
    if swings.iter().any(|&s| s * 4 < top) {
        return AfgProbe::Gaps;
    }
    // A cycle on the edge between two halves can look like either.
    let mut low = swings.iter().enumerate().filter(|s| s.1 * 4 < top * 3).map(|s| s.0);
    let Some(mut last) = low.next() else { return AfgProbe::Stuck };
    let (mut first, mut distances) = (last, Vec::new());
    for at in low {
        if at > last + PROBE_CYCLES / 2 {
            distances.push(at - first);
            first = at;
        }
        last = at;
    }
    // The capture may begin inside a low half, so the first distance says little.
    let steady = distances.len() > 1 && distances[1..].iter().all(|d| d.abs_diff(3 * PROBE_CYCLES) <= 3);
    if steady { AfgProbe::Updates } else { AfgProbe::Stuck }
}

// --- logic analyzer -------------------------------------------------------------------------------

pub mod la {
    pub const DEPTH_MODE: u32 = 0x128c;
    pub const THRESHOLD: u32 = 0x12d4;
    pub const LIVE: u32 = 0x12dc;
    pub const DEFAULT_THRESHOLD: u32 = 0x21b7_21b4;
    pub const CODES_PER_VOLT: f64 = 310.07;
    pub const LIMIT_MV: i32 = 15_000;
}

pub fn la_threshold_code(zero: u16, mv: i32) -> u16 {
    let v = mv.clamp(-la::LIMIT_MV, la::LIMIT_MV) as f64 / 1000.0;
    trunc_i64(zero as f64 + v * la::CODES_PER_VOLT).clamp(0, 0xffff) as u16
}

/// Logic analyzer on/off with its stream, depth mode (`single` = one segment) and thresholds of
/// D0-7 and D8-15.
pub fn la_enable<B: FpgaBus>(f: &mut Fpga<B>, on: bool, single: bool, thresholds: (u16, u16)) {
    let bits = (1 << 26) | (1 << 24);
    if on {
        f.wr(la::DEPTH_MODE, if single { 424 } else { 145 });
        f.wr(la::THRESHOLD, u32::from(thresholds.0) | u32::from(thresholds.1) << 16);
        f.set_bits(scu::MODE, bits);
    } else {
        f.clear_bits(scu::MODE, bits);
    }
}

pub fn la_live<B: FpgaBus>(f: &mut Fpga<B>) -> u16 {
    f.rd(la::LIVE) as u16
}

pub fn la_probe_present<G: GpioBus>(gpio: &mut G) -> bool {
    gpio.get(pins::LA_PROBE_DETECT)
}

// --- frequency counter ------------------------------------------------------------------------------

pub mod counter {
    pub const CFG_A: u32 = 0x2200;
    pub const CFG_B: u32 = 0x2204;
    pub const CFG_C: u32 = 0x2208;
    pub const MASK: u32 = 0x220c;
    pub const CTRL: u32 = 0x2210;
    pub const GATE: u32 = 0x2214;
    pub const LATCH: u32 = 0x2218;
    pub const START: u32 = 0x221c;
    pub const END: u32 = 0x2224;
    pub const EDGES: u32 = 0x222c;
    pub const PERIOD: u32 = 0x2234;
    pub const TOTAL: u32 = 0x223c;
    pub const RUN: u32 = 1;
    pub const TOTALIZE: u32 = 2;
    pub const CLEAR: u32 = 4;
    /// Gate tick 6.4 ns; result tick 0.8 ns.
    pub const GATE_TICK_PS: u64 = 6_400;
    pub const RESULT_TICK_PS: u64 = 800;
    pub const MIN_SINGLE_PERIOD: u64 = 2_000_000;
}

/// Starts the counter on source `src` (1..4 = CH1..4) over `gate_ps`.
pub fn counter_start<B: FpgaBus>(f: &mut Fpga<B>, src: u8, gate_ps: u64, totalize: bool) {
    let s = u32::from(src & 0x1f);
    let ctrl = s << 5 | s << 10 | if totalize { counter::TOTALIZE } else { 0 };
    f.wr(counter::CFG_A, 0x8080);
    f.wr(counter::CFG_B, 0x8080);
    f.wr(counter::CFG_C, 1);
    f.wr(counter::MASK, 1 << (src.saturating_sub(1) & 3));
    f.wr(counter::CTRL, ctrl);
    f.wr(counter::GATE, (gate_ps / counter::GATE_TICK_PS) as u32);
    f.wr(counter::CTRL, ctrl | counter::CLEAR);
    f.wr(counter::CTRL, ctrl | counter::RUN);
}

pub fn counter_stop<B: FpgaBus>(f: &mut Fpga<B>) {
    f.wr(counter::CTRL, 0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterResult {
    pub start: u64,
    pub end: u64,
    pub edges: u64,
    pub period: u64,
    pub total: u64,
    pub freq_valid: bool,
    pub period_valid: bool,
}

pub fn counter_read<B: FpgaBus>(f: &mut Fpga<B>) -> CounterResult {
    f.wr(counter::LATCH, 1);
    let mut rd64 = |r: u32| (u64::from(f.rd(r)), u64::from(f.rd(r + 4)));
    let (s0, s1) = rd64(counter::START);
    let (e0, e1) = rd64(counter::END);
    let (n0, n1) = rd64(counter::EDGES);
    let (p0, p1) = rd64(counter::PERIOD);
    let (t0, t1) = rd64(counter::TOTAL);
    let v = 1 << 31;
    CounterResult {
        start: s0 | (s1 & !v) << 32,
        end: e0 | e1 << 32,
        edges: n0 | n1 << 32,
        period: p0 | (p1 & !v) << 32,
        total: t0 | t1 << 32,
        freq_valid: s1 & v != 0,
        period_valid: p1 & v != 0,
    }
}

/// The measured period in picoseconds over a gate of `gate_ps`.
pub fn counter_period_ps(r: &CounterResult, gate_ps: u64) -> Option<f64> {
    let g = (gate_ps / counter::RESULT_TICK_PS) as f64;
    if r.freq_valid && r.edges >= 2 {
        let span = g - r.start as f64 - r.end as f64;
        if span > 0.0 {
            return Some(span / (r.edges - 1) as f64 * counter::RESULT_TICK_PS as f64);
        }
    }
    if r.period_valid && r.period >= counter::MIN_SINGLE_PERIOD {
        return Some(r.period as f64 * counter::RESULT_TICK_PS as f64);
    }
    None
}

// --- DVM (software, over captured samples) ----------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DvmReading {
    pub dc_v: f64,
    pub ac_rms_v: f64,
    pub dc_rms_v: f64,
    pub pk_pk_v: f64,
}

pub fn dvm(samples: &[u16], scale_nv: i64) -> Option<DvmReading> {
    if samples.is_empty() {
        return None;
    }
    let to_v = |w: u16| (f64::from(w) - acq_tpu_wpu::ZERO_CODE as f64) * scale_nv as f64 / acq_tpu_wpu::COUNTS_PER_DIV as f64 * 1e-9;
    let n = samples.len() as f64;
    let (mut sum, mut sq, mut lo, mut hi) = (0.0, 0.0, f64::MAX, f64::MIN);
    for &w in samples {
        let v = to_v(w);
        sum += v;
        sq += v * v;
        lo = lo.min(v);
        hi = hi.max(v);
    }
    let dc = sum / n;
    let dc_rms = sqrt(sq / n);
    let var = fabs(sq / n - dc * dc);
    Some(DvmReading { dc_v: dc, ac_rms_v: sqrt(var), dc_rms_v: dc_rms, pk_pk_v: hi - lo })
}

// --- sequencer helpers ------------------------------------------------------------------------------

pub mod seq {
    pub const ROLL_TX: u32 = 0x11e8;
    pub const AVG_CLEAR: u32 = 0x10b4;
    pub const ROLL_STATUS: u32 = 0x1208;
    pub const SCAN_POS: u32 = 0x1204;
    pub const SCAN_CTRL: u32 = 0x40d0;
    pub const MASK_CTRL: u32 = 0x119c;
    pub const MASK_SEL: u32 = 0x1184;
    pub const ZONE: u32 = 0x11d0;
    /// Roll chunk: 108 words.
    pub const ROLL_CHUNK_BYTES: usize = 216;
}

/// Roll mode: SCU stream bits for a continuous record.
pub fn roll_setup<B: FpgaBus>(f: &mut Fpga<B>) {
    f.clear_bits(scu::MODE, 1 << 25);
    f.clear_bits(scu::REC, 0x4206_0000);
    f.clear_bits(scu::MODE, 0x0072_0000);
    f.clear_bits(scu::MODE, 1 << 22);
    f.set_bits(scu::MODE, 1 << 17);
}

pub fn roll_start<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C) {
    acq_tpu_wpu::stop(f, clock);
    f.set_bits(scu::CTRL, 1);
}

/// Bytes ready in the roll stream (whole chunks).
pub fn roll_ready<B: FpgaBus>(f: &mut Fpga<B>) -> usize {
    f.pulse3(areg::FRAME_CTRL, 1 << 28);
    let bytes = f.rd(seq::ROLL_TX) as usize * 8;
    bytes - bytes % seq::ROLL_CHUNK_BYTES
}

/// Stops roll mode; returns whether the record had filled.
pub fn roll_stop<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C) -> bool {
    acq_tpu_wpu::stop(f, clock);
    average_clear(f);
    f.rd(seq::ROLL_STATUS) & (1 << 31) != 0
}

pub fn average_clear<B: FpgaBus>(f: &mut Fpga<B>) {
    f.wr(seq::AVG_CLEAR, 1);
    f.wr(seq::AVG_CLEAR, 0);
}

pub fn scan_mode<B: FpgaBus>(f: &mut Fpga<B>, on: bool, pos: u32) {
    if on {
        f.set_bits(scu::MODE, 1 << 22);
    } else {
        f.clear_bits(scu::MODE, 1 << 22);
    }
    f.wr(scu::SCAN, (pos & 0x7fff_ffff) | (on as u32) << 31);
}

pub fn segmented<B: FpgaBus>(f: &mut Fpga<B>, on: bool) {
    if on {
        f.set_bits(scu::REC, 1 << 31);
    } else {
        f.clear_bits(scu::REC, 1 << 31);
    }
}

pub fn mask_test_off<B: FpgaBus>(f: &mut Fpga<B>) {
    f.clear_bits(scu::AUTO, 1 << 15);
    f.clear_bits(seq::MASK_CTRL, 1 << 29);
    f.wr(seq::MASK_SEL, 0x4000_0001);
}

pub fn zone<B: FpgaBus>(f: &mut Fpga<B>, v: u32) {
    f.wr(seq::ZONE, v);
}

// --- XADC ---------------------------------------------------------------------------------------------

pub const XADC: u32 = 0x1438;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct XadcReading {
    pub temp_c: f64,
    pub vccint_v: f64,
}

pub fn xadc_decode(raw: u32) -> Option<XadcReading> {
    if raw == 0 {
        return None;
    }
    Some(XadcReading { temp_c: (raw & 0xfff) as f64 * 503.975 / 4096.0 - 273.15, vccint_v: ((raw >> 16) & 0xfff) as f64 / 4096.0 * 3.0 })
}

pub fn xadc_read<B: FpgaBus>(f: &mut Fpga<B>) -> Option<XadcReading> {
    xadc_decode(f.rd(XADC))
}

// --- calibration files ----------------------------------------------------------------------------------

/// CRC-32 (zlib: reflected 0xedb88320, init and final xor 0xffffffff).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
        }
    }
    !c
}

pub const CAL_HEADER_LEN: usize = 0x1c;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalFile<'a> {
    pub version: u32,
    pub time: u32,
    pub date: u32,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalError {
    Short,
    HeaderLen,
    HeaderCrc,
    PayloadLen,
    PayloadCrc,
}

/// Parses a calibration container (`cal_*.hex`): header CRC over 0x08..0x1c, header length 0x14,
/// payload length and CRC. Read only.
pub fn parse_cal(b: &[u8]) -> Result<CalFile<'_>, CalError> {
    if b.len() < CAL_HEADER_LEN {
        return Err(CalError::Short);
    }
    let u = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if u(0x04) != 0x14 {
        return Err(CalError::HeaderLen);
    }
    if crc32(&b[0x08..CAL_HEADER_LEN]) != u(0x00) {
        return Err(CalError::HeaderCrc);
    }
    let len = u(0x14) as usize;
    let payload = b.get(CAL_HEADER_LEN..CAL_HEADER_LEN + len).ok_or(CalError::PayloadLen)?;
    if crc32(payload) != u(0x18) {
        return Err(CalError::PayloadCrc);
    }
    Ok(CalFile { version: u(0x08), time: u(0x0c), date: u(0x10), payload })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Sim, SimClock};

    fn container(payload: &[u8]) -> Vec<u8> {
        let mut h = Vec::new();
        for v in [0u32, 0x14, 0, 0x1234, 0x2026_1206, payload.len() as u32, crc32(payload)] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        let c = crc32(&h[0x08..]);
        h[..4].copy_from_slice(&c.to_le_bytes());
        h.extend_from_slice(payload);
        h
    }

    #[test]
    fn afg_words() {
        assert_eq!(afg_increment(1_000_000_000), 28_823_037_615, "1 kHz");
        assert_eq!(afg_phase_word(90_000), 16384);
        assert_eq!(afg_fm_words(0), [0, 0, 0]);
        let d = trunc_i64(1e9 / afg::CLOCK_UHZ * TWO_48) as u64;
        assert_eq!(afg_fm_words(1_000_000_000), [((d & 0x7fff) << 1) as u32, ((d >> 15) & 0xffff) as u32, 0]);
        assert_eq!(afg_mod_increment(0), 0);
        assert_eq!([afg_relay_code(1000, 0, true), afg_relay_code(1000, 3000, true)], [0x1b, 0x1f]);
        assert_eq!([7000, 3000, 5, 16, 50, 100, 500, 2000].map(|a| afg_relay_code(a, 0, false)), [0x14, 0x15, 0x1b, 0x1a, 0x19, 0x18, 0x11, 0x10]);
        assert_eq!([5, 50, 100, 500, 2000].map(|a| afg_relay_code(a, 2500, false)), [0x1f, 0x1f, 0x1e, 0x1d, 0x1c]);
        let s = sine_table();
        assert_eq!((s.len(), s[0]), (8192, 0));
        assert!(s[2048] >= 32766 && s[6144] <= -32766 && (s[1024] - 23169).abs() <= 1, "quarter points of the sine");
    }

    #[test]
    fn afg_bank_writes_and_relay_order() {
        let sim = Sim::new();
        let clock = SimClock::default();
        let (mut f, mut gpio) = (Fpga::new(sim.fpga()), sim.gpio());
        let mut g = Afg::new();
        g.set_frequency(&mut f, 1_000_000_000);
        let inc = 28_823_037_615u64;
        let want: Vec<(u32, u32)> = [(0x3ff8, 1), (0x3048, inc as u32 & 0xffff), (0x304c, (inc >> 16) as u32 & 0xffff), (0x3050, (inc >> 32) as u32 & 0xffff), (0x3054, 0), (0x3ff8, 0)].to_vec();
        assert_eq!(sim.st().writes, want);
        sim.st().writes.clear();
        g.upload_wave(&mut f, &[-1, 2]);
        assert_eq!(sim.st().writes, vec![(0x3ff0, 1), (0x3000, 0), (0x3030, 0), (0x3034, 0x1fff), (0x3038, 0xffff_ffff), (0x3038, 2), (0x3ff0, 0)]);
        sim.st().writes.clear();
        g.basic_mode(&mut f);
        g.set_level(&mut f, 0x1000, 0x8000);
        assert_eq!(&sim.st().writes[..5], &[(0x3ff4, 1), (0x3000, 0), (0x3014, 0x7fde), (0x3010, 0xffff), (0x3ff4, 0)]);
        assert_eq!(f.sh.get(0x3070), 0xefff);
        g.enable(&mut f, &mut gpio, &clock, 0x1b, true);
        let t = clock.now_ns();
        g.set_relays(&mut gpio, &clock, 0x1b);
        assert_eq!(clock.now_ns(), t, "same code: no relay write, no wait");
        let st = sim.st();
        assert!(st.gpio_level(pins::FG_M2C));
        assert_eq!(pins::AFG_IN.map(|p| st.gpio_level(p)), [true, true, false, true, true]);
        assert_eq!(st.afg_relay_history, vec![0x0b, 0x1b], "low four lines first, then all five");
        assert_eq!(f.sh.get(0x3000), 1, "output on");
    }

    const LEVEL: AfgStreamLevel = AfgStreamLevel { relay: 0x10, amp: 0x4000, offset_zero: 0x8000, offset_peak: -10_000 };

    /// A stream whose samples count up from 1, by register writes `(reg, value)`.
    struct Stream {
        sim: Sim,
        clock: SimClock,
        f: Fpga<crate::mock::SimFpga>,
        gpio: crate::mock::SimGpio,
        s: AfgStream,
        next: i16,
        silent: bool,
    }

    impl Stream {
        fn start(mode: AfgStreamMode) -> Self {
            let sim = Sim::new();
            let s = AfgStream::new(mode, 48_000, LEVEL).unwrap();
            let mut t = Self { f: Fpga::new(sim.fpga()), gpio: sim.gpio(), sim, clock: SimClock::default(), s, next: 1, silent: false };
            let next = &mut t.next;
            t.s.start(&mut t.f, &mut t.gpio, &t.clock, &mut |out| count(out, next, false));
            t
        }
        fn service_at(&mut self, ns: u64) -> bool {
            self.clock.wait(ns.saturating_sub(self.clock.now_ns()));
            self.sim.st().writes.clear();
            let (next, silent) = (&mut self.next, self.silent);
            self.s.service(&mut self.f, &self.clock, &mut |out| count(out, next, silent))
        }
        fn wrote(&self, reg: u32) -> Vec<u32> {
            self.sim.st().writes.iter().filter(|w| w.0 == reg).map(|w| w.1).collect()
        }
    }

    fn count(out: &mut [i16], next: &mut i16, silent: bool) {
        for s in out {
            *s = if silent { 0 } else { *next };
            *next = next.wrapping_add(1);
        }
    }

    #[test]
    fn wave_slices_leave_the_output_on_and_the_increment_is_exact() {
        let sim = Sim::new();
        let mut f = Fpga::new(sim.fpga());
        Afg::new().write_wave_slice(&mut f, 4096, &[-1, 2, 3]);
        assert_eq!(sim.st().writes, vec![(0x3ff0, 1), (0x3030, 4096), (0x3034, 4098), (0x3038, 0xffff_ffff), (0x3038, 2), (0x3038, 3), (0x3ff0, 0)]);
        sim.st().writes.clear();
        Afg::new().write_wave_slice(&mut f, 8191, &[7, 8]);
        assert_eq!(sim.st().writes, vec![(0x3ff0, 1), (0x3030, 8191), (0x3034, 8191), (0x3038, 7), (0x3ff0, 0)], "cut at the end");
        sim.st().writes.clear();
        Afg::new().write_wave_slice(&mut f, 8192, &[7]);
        assert!(sim.st().writes.is_empty());
        // 48000 / 8192 Hz is 5.859375 Hz: 2^52 * 5.859375 / 156.25 MHz.
        assert_eq!((afg_stream_increment(48_000), afg_increment(5_859_375)), (168_884_986, 168_884_986));
        assert_eq!(AfgStream::new(AfgStreamMode::Direct, 200_000, LEVEL).map(|s| s.increment()), None);
    }

    #[test]
    fn a_ping_pong_stream_refills_the_half_behind_the_playhead_without_stopping() {
        let mut t = Stream::start(AfgStreamMode::PingPong);
        {
            let st = t.sim.st();
            let at = |reg, v| st.writes.iter().rposition(|&w| w == (reg, v)).unwrap();
            assert!(at(0x3000, 0) < at(0x3034, 8191) && at(0x3034, 8191) < at(0x3070, 0xffff - 0x4000), "the level rises over a full table");
            assert_eq!(st.writes[at(0x3070, 0xffff - 0x4000)..].iter().filter(|w| w.0 == 0x3000).collect::<Vec<_>>(), [&(0x3000, 1)]);
            assert!(st.gpio_level(pins::FG_M2C) && st.afg_relay_history == [0, 0x10]);
        }
        let start = t.clock.now_ns();
        let half_ns = 4096 * 1_000_000_000 / 48_000;
        assert!(!t.service_at(start + half_ns - 1000), "the playhead is still in the first half");
        for half in 0..5u64 {
            let due = t.s.next_ns();
            assert!(due.abs_diff(start + (half + 1) * half_ns) < 2_000, "half {half}");
            assert!(t.service_at(due));
            assert_eq!(t.s.played(due), (half + 1) * 4096);
            let first = (half as u32 % 2) * 4096;
            assert_eq!((t.wrote(0x3030), t.wrote(0x3034)), (vec![first], vec![first + 4095]));
            let data = t.wrote(0x3038);
            assert_eq!((data.len(), data[0] as i16), (4096, (8193 + half as i64 * 4096) as i16));
            assert!(t.wrote(0x3000).is_empty(), "CTRL is not touched");
            assert!(!t.service_at(due + 1000), "once a half");
        }
        assert_eq!((t.s.late, t.s.anchors), (0, 0));

        // 100 ppm faster: the playhead does not jump, the next half is due 8.5 us earlier.
        let (now, due) = (t.clock.now_ns(), t.s.next_ns());
        let played = t.s.played(now);
        t.sim.st().writes.clear();
        t.s.trim(&mut t.f, now, 100);
        assert_eq!((t.s.played(now), t.s.increment(), t.wrote(0x3048).len()), (played, 168_884_986 + 16_888, 1));
        assert!((8_000..9_000).contains(&(due - t.s.next_ns())));

        // The thread came a whole table late: it starts over with fresh samples.
        t.service_at(due + 3 * half_ns);
        assert_eq!((t.s.late, t.wrote(0x3000), t.wrote(0x3038).len()), (1, vec![0, 1], 8192));
        let now = t.clock.now_ns();
        assert_eq!(t.s.played(now), 0);

        t.s.stop(&mut t.f, &mut t.gpio, &t.clock);
        assert_eq!((t.f.sh.get(0x3000), t.f.sh.get(0x3070), t.f.sh.get(0x3078)), (0, 0xffff, 0x8000));
        assert!(!t.sim.st().gpio_level(pins::FG_M2C) && !t.s.running());
        assert!(!t.service_at(u64::MAX / 4), "nothing plays after the stop");
    }

    #[test]
    fn a_long_stream_starts_over_in_a_silence_before_the_clocks_drift_a_half_apart() {
        for silent in [true, false] {
            let mut t = Stream::start(AfgStreamMode::PingPong);
            t.silent = silent;
            let start = t.clock.now_ns();
            while t.s.anchors == 0 {
                let due = t.s.next_ns();
                assert!(t.service_at(due));
            }
            let s = (t.clock.now_ns() - start) / 1_000_000_000;
            assert_eq!(s / 10, if silent { 10 } else { 32 }, "{s} s");
            // Nothing is lost: the half that had just begun goes in again, then the next one.
            let data = t.wrote(0x3038);
            assert_eq!((data.len(), t.s.late), (8192, 0));
            assert!(silent || data.windows(2).all(|w| w[1] as i16 == (w[0] as i16).wrapping_add(1)));
        }
    }

    #[test]
    fn a_direct_stream_writes_the_offset_dac_at_the_sample_rate() {
        let mut t = Stream::start(AfgStreamMode::Direct);
        assert_eq!(t.f.sh.get(0x3070), 0xffff, "the table and its amplitude stay at zero");
        assert!(t.wrote(0x3038).iter().all(|&v| v == 0) && t.wrote(0x3038).len() == 8192);
        let start = t.clock.now_ns();
        let mut codes = Vec::new();
        for n in 0..100 {
            let due = t.s.next_ns();
            assert!(due.abs_diff(start + n * 1_000_000_000 / 48_000) <= 1);
            t.service_at(due);
            codes.extend(t.wrote(0x3078));
            assert_eq!(t.sim.st().writes.len(), 3, "bank, code, bank");
            assert!(!t.service_at(due + 100));
        }
        let code = |n: i32| (0x8000 - n * 10_000 / 32767) as u32;
        assert_eq!(codes, (1..=100).map(code).collect::<Vec<_>>());
        // Held up for ten samples: they are skipped and the pace stays.
        let due = t.s.next_ns() + 10 * 1_000_000_000 / 48_000 + 100;
        t.service_at(due);
        assert_eq!((t.wrote(0x3078), t.s.late), (vec![code(111)], 1));
        t.s.stop(&mut t.f, &mut t.gpio, &t.clock);
        assert_eq!((t.f.sh.get(0x3078), t.f.sh.get(0x3000)), (0x8000, 0));
    }

    #[test]
    fn the_probe_tells_live_updates_from_a_stuck_table_gaps_and_no_cable() {
        // One second at 100 kHz of what the output plays, by the half that is in the table.
        let capture = |half: &dyn Fn(u64) -> u64, gap: bool| -> Vec<u16> {
            let mut tables = [vec![0i16; AFG_HALF], vec![0; AFG_HALF]];
            afg_probe_half(0, &mut tables[0]);
            afg_probe_half(2, &mut tables[1]);
            (0..100_000u64).map(|i| {
                let at = 1500 + i * 48_000 / 100_000;
                let (n, in_half) = (at / AFG_HALF as u64, at as usize % AFG_HALF);
                let v = if gap && in_half < 300 { 0 } else { tables[usize::from(half(n) % 3 == 2)][in_half] };
                (32768 + i32::from(v) / 2) as u16
            }).collect()
        };
        let judge = |samples: &[u16]| afg_probe_judge(samples, 100_000, 48_000);
        assert_eq!(judge(&capture(&|n| n, false)), AfgProbe::Updates);
        assert_eq!(judge(&capture(&|n| n % 2, false)), AfgProbe::Stuck, "the first table for ever");
        assert_eq!(judge(&capture(&|n| 2 * (n % 2), false)), AfgProbe::Stuck, "taken once");
        assert_eq!(judge(&capture(&|n| n, true)), AfgProbe::Gaps);
        assert_eq!(judge(&[32768; 100_000]), AfgProbe::NoSignal);
        assert_eq!(judge(&capture(&|n| n, false)[..50_000]), AfgProbe::NoSignal, "too short");
    }

    #[test]
    fn la_counter_and_seq_helpers() {
        let sim = Sim::new();
        let clock = SimClock::default();
        let mut f = Fpga::new(sim.fpga());
        assert_eq!(la_threshold_code(8194, 1400), 8628);
        assert_eq!(la_threshold_code(8194, 99_000), la_threshold_code(8194, 15_000), "clamped to 15 V");
        la_enable(&mut f, true, true, (0x21b4, 0x21b7));
        assert_eq!((f.sh.get(0x128c), f.sh.get(0x12d4), f.sh.get(0x4008)), (424, la::DEFAULT_THRESHOLD, 0x0500_0000));
        la_enable(&mut f, false, false, (0, 0));
        assert_eq!(f.sh.get(0x4008), 0);
        assert!(!la_probe_present(&mut sim.gpio()));

        sim.st().writes.clear();
        counter_start(&mut f, 1, 1_000_000_000_000, false);
        let w: Vec<_> = sim.st().writes.iter().copied().filter(|w| w.0 >= 0x220c).collect();
        assert_eq!(w, vec![(0x220c, 1), (0x2210, 0x0420), (0x2214, 0x0950_2f90), (0x2210, 0x0424), (0x2210, 0x0421)]);
        // 1 MHz over 1 s: 1e6 edges, offsets of 100 and 200 ticks.
        sim.st().counter = [100, 1 << 31, 200, 0, 1_000_000, 0, 1250, 1 << 31, 0, 0];
        let r = counter_read(&mut f);
        assert!(r.freq_valid && r.period_valid && r.edges == 1_000_000);
        let p = counter_period_ps(&r, 1_000_000_000_000).unwrap();
        assert!((p - 1_000_000.0).abs() < 1.0, "period {p} ps");
        assert_eq!(counter_period_ps(&CounterResult { edges: 1, period: 2_500_000, ..r }, 0), Some(2_000_000_000.0), "slow signal: single period");
        counter_stop(&mut f);

        roll_setup(&mut f);
        assert_eq!(f.sh.get(0x4008), 1 << 17);
        sim.st().roll_tx = 60;
        assert_eq!(roll_ready(&mut f), 432);
        roll_start(&mut f, &clock);
        assert_eq!(f.sh.get(0x4004) & 1, 1);
        sim.st().roll_full = true;
        assert!(roll_stop(&mut f, &clock));
        scan_mode(&mut f, true, 100);
        segmented(&mut f, true);
        mask_test_off(&mut f);
        zone(&mut f, 3);
        assert_eq!((f.sh.get(0x4058), f.sh.get(0x400c) >> 31, f.sh.get(0x1184), f.sh.get(0x11d0)), (0x8000_0064, 1, 0x4000_0001, 3));
    }

    #[test]
    fn dvm_xadc_and_cal_container() {
        let samples: Vec<u16> = (0..1000).map(|i| if i % 2 == 0 { 32768 + 7500 } else { 32768 - 7500 }).collect();
        let r = dvm(&samples, 1_000_000_000).unwrap();
        assert!(fabs(r.dc_v) < 1e-9 && fabs(r.ac_rms_v - 1.0) < 1e-9 && fabs(r.pk_pk_v - 2.0) < 1e-9, "{r:?}");
        assert_eq!(dvm(&[], 1), None);

        let x = xadc_decode(0x0555_0a5e).unwrap();
        assert!(fabs(x.temp_c - (0xa5e as f64 * 503.975 / 4096.0 - 273.15)) < 1e-9 && fabs(x.vccint_v - 0x555 as f64 / 4096.0 * 3.0) < 1e-9);
        assert_eq!(xadc_decode(0), None, "unloaded");
        let sim = Sim::new();
        sim.st().xadc = 0x0555_0a5e;
        assert_eq!(xadc_read(&mut Fpga::new(sim.fpga())), Some(x));

        assert_eq!(crc32(b"123456789"), 0xcbf4_3926, "CRC-32 check value");
        let c = container(&[1, 2, 3, 4]);
        let p = parse_cal(&c).unwrap();
        assert_eq!((p.version, p.time, p.date, p.payload), (0, 0x1234, 0x2026_1206, &[1u8, 2, 3, 4][..]));
        let mut bad = c.clone();
        bad[0x1c] ^= 1;
        assert_eq!(parse_cal(&bad), Err(CalError::PayloadCrc));
        bad = c.clone();
        bad[0x0c] ^= 1;
        assert_eq!(parse_cal(&bad), Err(CalError::HeaderCrc));
        assert_eq!(parse_cal(&c[..0x1e]), Err(CalError::PayloadLen));
        assert_eq!(parse_cal(&c[..4]), Err(CalError::Short));
    }
}
