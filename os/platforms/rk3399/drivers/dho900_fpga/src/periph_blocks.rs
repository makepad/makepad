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
        let inc = afg_increment(f_uhz);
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
