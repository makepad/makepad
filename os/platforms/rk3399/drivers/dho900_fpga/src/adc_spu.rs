//! ADC, acquisition unit (SPU), sequencer (SCU) and the runtime calibrations that a cold start
//! needs before the samples are valid, plus [`cold_boot`], the whole start-up in order.
//!
//! The ADC is reached through the FPGA's SPI master: `0x1034 = 0x0100_0000 | reg << 16 | data`
//! (bit 24 start, bit 23 read). A read's answer is in `0x1038` 100 us later. The ADC registers are
//! write-only from here, so [`AdcRegs`] keeps shadows, and some registers take their data XOR a
//! fixed mask.
//!
//! Lane alignment (every cold start): the ADC sync-delay sweep picks the first falling edge of
//! ADC reg 7 bit 1 over delays 0..7; the eye scan steps the IDELAY of all 28 LVDS lanes through
//! taps 0..31 with the ADC on a test pattern and finds each lane's error-free window, using
//! lane 2 as the reference; then the core alignment (0x1020) and the ADC's internal trim.

use crate::afe_rt1642::{AfeBus, Rt1642};
use crate::bus::{Fpga, FpgaBus, GpioBus, SpiBus};
use crate::fpga_boot::{self, BootConfig, BootError, BootReport, FpgaLink};
use crate::pll_lmx2582::{self, ThreeWire};
use crate::util::poll;
use alloc::vec::Vec;
use makepad_os_core::drv::Clock;

pub mod reg {
    pub const SPU_CTRL: u32 = 0x1000;
    pub const DDR_STATUS: u32 = 0x1008;
    pub const FRAME_CTRL: u32 = 0x1010;
    pub const ADC_CTRL: u32 = 0x1014;
    pub const IDELAY: u32 = 0x1018;
    pub const CORE_ALIGN: u32 = 0x1020;
    pub const LANE_ERR_LO: u32 = 0x1024;
    pub const LANE_ERR_HI: u32 = 0x1028;
    pub const PREAMBLE: u32 = 0x1030;
    pub const ADC_SPI: u32 = 0x1034;
    pub const ADC_SPI_RD: u32 = 0x1038;
    pub const SPU_FINE_GAIN: u32 = 0x1058;
    pub const ADC_GAIN: u32 = 0x105c;
    pub const ADC_CLK_COUNT: u32 = 0x1210;
    pub const AFE_OFFSET: u32 = 0x1418;
    pub const DAC_POLL: u32 = 0x1428;
    pub const DDR_TAPS: [u32; 6] = [0x1470, 0x1474, 0x147c, 0x1484, 0x148c, 0x1494];
    /// MIG calibration results, read only: wrlvl_coarse, mpr_cpt, wrlvl_cpt, prbs_final_dqs, dq_idelay.
    pub const MIG_RESULTS: [u32; 5] = [0x14a0, 0x14a4, 0x1498, 0x14ac, 0x14b4];
    pub const SCU_CTRL: u32 = 0x4004;
    pub const SCU_MODE: u32 = 0x4008;
}

pub const DDR_INIT_PASS: u32 = 1 << 29;
pub const LANES: usize = 28;
pub const IDELAY_TAPS: usize = 32;
/// Used when the eye scan fails on a lane.
pub const DEFAULT_LANE_DELAY: u8 = 10;
/// How long the ADC clock counter may take to show a whole window in range after the lane reload.
pub const ADC_CLOCK_SETTLE_NS: u64 = 200_000_000;

pub const fn adc_write_word(reg: u8, data: u16) -> u32 {
    0x0100_0000 | ((reg as u32 & 0x7f) << 16) | data as u32
}

pub const fn adc_read_word(reg: u8) -> u32 {
    0x0180_0000 | ((reg as u32 & 0x7f) << 16)
}

/// RT8847IQ cold-start register words (`0x00..=0x67`), ready for [`adc_init`].
/// Values follow `dho900.dho900-fpga-instrument-map` (RT8847IQ cold-start wire table).
pub const ADC_INIT_WORDS: [u32; 104] = {
    let mut out = [0u32; 104];
    let mut r = 0u8;
    while (r as usize) < 104 {
        let wire: u16 = match r {
            0x00 => 0x0005,
            0x04 => 0x0080,
            0x05 => 0x8080,
            0x06 => 0x01c3,
            0x09 => 0x7700,
            0x0a => 0x8078,
            0x0c => 0x3fff,
            0x0d => 0x520f,
            0x0e => 0x0078,
            0x0f => 0x0201,
            0x16 | 0x1e | 0x26 | 0x2e | 0x36 | 0x3e | 0x46 | 0x4e => 0x0044,
            0x50 => 0x0810,
            0x51 => 0x0010,
            0x52 => 0x0010,
            0x53 => 0x0010,
            0x54 => 0x9460,
            0x55 => 0x0004,
            0x56 => 0x0007,
            0x57 => 0x0080,
            0x5b => 0x07de,
            0x5f => 0x0800,
            0x60 => 0x0008,
            0x61 => 0x6dff,
            0x62 => 0x0060,
            0x66 => 0x0001,
            0x67 => 0x1402,
            _ => 0x0000,
        };
        out[r as usize] = adc_write_word(r, wire);
        r += 1;
    }
    out
};

/// ADC register shadows with their cold start values, and the documented XOR masks.
#[derive(Clone, Debug)]
pub struct AdcRegs {
    pub r: [u16; 0x80],
}

impl Default for AdcRegs {
    fn default() -> Self {
        Self::new()
    }
}

impl AdcRegs {
    pub fn new() -> Self {
        let mut r = [0u16; 0x80];
        r[0x00] = 0x00e4;
        r[0x04] = 0x8000;
        r[0x06] = 0x01c3;
        r[0x0d] = 0x620f;
        r[0x0f] = 0x7a01;
        for n in 0..8 {
            r[0x13 + 8 * n] = 0x1b9b;
            r[0x16 + 8 * n] = 0x0044;
        }
        Self { r }
    }

    /// The XOR mask a register's data goes through (0 where none is known / used).
    pub const fn xor_mask(reg: u8) -> u16 {
        match reg {
            0x00 => 0x00e1,
            0x0d => 0x3000,
            0x0f => 0x7000,
            0x54 => 0x1041,
            0x55 => 0x0004,
            _ => 0,
        }
    }

    /// An init-list word: `0x1000000 | reg << 16 | (mask[reg] ^ value) & 0xffff`.
    pub const fn init_word(reg: u8, value: u16, mask: u16) -> u32 {
        adc_write_word(reg, mask ^ value)
    }
}

fn adc_wr<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, word: u32, before_ns: u64, after_ns: u64) {
    clock.wait(before_ns);
    f.wr(reg::ADC_SPI, word);
    clock.wait(after_ns);
}

/// Reads ADC register `r` (value in the low 16 bits of 0x1038).
pub fn adc_read<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, r: u8) -> u16 {
    f.wr(reg::ADC_SPI, adc_read_word(r));
    clock.wait(100_000);
    f.rd(reg::ADC_SPI_RD) as u16
}

/// ADC init: the board's init list (`(reg, value)` through the XOR mask table), written twice,
/// then reg 0x0f = 0x0201 (`0x010f0201`). `words` are the ready 0x1034 words.
pub fn adc_init<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs, words: &[u32]) {
    for _ in 0..2 {
        for &w in words {
            adc_wr(f, clock, w, 1_100_000, 100_000);
        }
    }
    adc.r[0x0f] = 0x7a01 & !0x0c00;
    adc_wr(f, clock, adc_write_word(0x0f, adc.r[0x0f] ^ AdcRegs::xor_mask(0x0f)), 100_000, 100_000);
}

pub fn sync_delay<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs, n: u8) {
    adc.r[0x06] = (adc.r[0x06] & !0x700) | (u16::from(n & 7) << 8);
    adc_wr(f, clock, adc_write_word(0x06, adc.r[0x06]), 100_000, 100_000);
}

pub fn spi_sync<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs, on: bool) {
    adc.r[0x00] = (adc.r[0x00] & !0xc0) | if on { 0x80 } else { 0 };
    adc_wr(f, clock, adc_write_word(0x00, adc.r[0x00] ^ AdcRegs::xor_mask(0x00)), 100_000, 100_000);
}

/// ADC data source: `true` = fixed test pattern (eye scan), `false` = normal samples.
pub fn data_mode<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs, test: bool) {
    adc.r[0x0d] = if test { 0x650f } else { 0x620f };
    adc_wr(f, clock, adc_write_word(0x0d, adc.r[0x0d] ^ AdcRegs::xor_mask(0x0d)), 100_000, 100_000);
}

pub fn output_code_zero<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs) {
    for n in 0..8 {
        let r = 0x16 + 8 * n;
        adc.r[r] &= !0x8000;
        adc_wr(f, clock, adc_write_word(r as u8, adc.r[r]), 100_000, 100_000);
    }
}

/// The ADC input mode words for a channel mask (ADC regs 0x54/0x55, already through the XOR).
pub const fn input_mode_words(mask: u8) -> (u32, u32) {
    let (a, b) = match mask & 0xf {
        0x1 => (0x9460, 0x0004),
        0x2 => (0x1803, 0x0005),
        0x4 => (0x3149, 0x0000),
        0x8 => (0x00c5, 0x0006),
        0x3 => (0x1860, 0x0005),
        0x5 => (0x3060, 0x0000),
        0x9 => (0x0060, 0x0006),
        0x6 => (0x3003, 0x0000),
        0xa => (0x0003, 0x0006),
        0xc => (0x0149, 0x0006),
        _ => (0x0000, 0x0000),
    };
    (0x0154_0000 | a, 0x0155_0000 | b)
}

pub fn set_input_mode<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, mask: u8) {
    let (a, b) = input_mode_words(mask);
    adc_wr(f, clock, a, 100_000, 100_000);
    adc_wr(f, clock, b, 100_000, 100_000);
}

// --- SPU / SCU --------------------------------------------------------------------------------

pub fn spu_init<B: FpgaBus>(f: &mut Fpga<B>) {
    for v in [0x1, 0x0, 0x0, 0x10, 0x0] {
        f.wr(reg::SPU_CTRL, v);
    }
    f.wr(reg::ADC_GAIN, 0x5555_5555);
    f.set_bits(reg::FRAME_CTRL, 0x2000_0000);
    f.rmw(reg::ADC_CTRL, |s| (s & 0xff0f_ffff) | (0xf << 20) | 1);
}

pub fn scu_init<B: FpgaBus>(f: &mut Fpga<B>) {
    f.rmw(reg::SCU_CTRL, |s| s | 0x8000_0000);
    f.rmw(reg::SCU_CTRL, |s| s & 0x7fff_fffb);
}

pub fn spu_adc_sync<B: FpgaBus>(f: &mut Fpga<B>) {
    f.pulse3(reg::SPU_CTRL, 1 << 1);
}

pub fn spu_reset<B: FpgaBus>(f: &mut Fpga<B>) {
    f.pulse(reg::SPU_CTRL, 1 << 0);
}

/// `spi_sync(1)`, SPU ADC sync, `spi_sync(0)`, SPU reset.
pub fn sync_sequence<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs) {
    spi_sync(f, clock, adc, true);
    spu_adc_sync(f);
    spi_sync(f, clock, adc, false);
    spu_reset(f);
}

pub fn cal_select<B: FpgaBus>(f: &mut Fpga<B>, sel: u8) {
    f.rmw(reg::ADC_CTRL, |s| (s & 0xfff0_0fff) | (u32::from(sel) << 12));
}

/// IDELAY of every lane to tap `t`.
pub fn idelay_all<B: FpgaBus>(f: &mut Fpga<B>, t: u8) {
    let t = u32::from(t);
    f.wr(reg::IDELAY, t);
    f.wr(reg::IDELAY, t | 0x3fff_f000);
    f.wr(reg::IDELAY, t);
}

/// IDELAY of one lane (0..28) to `d`.
pub fn idelay_lane<B: FpgaBus>(f: &mut Fpga<B>, lane: usize, d: u8) {
    let d = u32::from(d) & 0x1ff;
    let mask = if lane < 14 { (0x1000 << lane) | 0x1000_0000 } else { (0x1000 << (lane - 14)) | 0x2000_0000 };
    f.wr(reg::IDELAY, d);
    f.wr(reg::IDELAY, d | mask);
    f.wr(reg::IDELAY, (d | mask) & 0xfff);
}

/// Error-free windows of the 28 lanes from a scan: `err[t]` has bit k set if lane k saw bit
/// errors at tap t. Lane 2 is the reference.
pub fn find_lane_delays(err: &[u32; IDELAY_TAPS]) -> Result<[u8; LANES], [Option<u8>; LANES]> {
    let bit = |k: usize, t: usize| (err[t] >> k) & 1;
    // 1. First run on lane 2 longer than 14 taps that a transition ends.
    let mut run = 1usize;
    let mut found = None;
    for t in 1..IDELAY_TAPS {
        if bit(2, t) == bit(2, t - 1) {
            run += 1;
        } else {
            if run > 14 {
                found = Some((run, t));
                break;
            }
            run = 1;
        }
    }
    let Some((l, e)) = found else {
        return Err([None; LANES]);
    };
    let c = e - (l + 1) / 2;
    let p = bit(2, c);
    let s = e - l + 1;

    let mut out = [None; LANES];
    for (k, o) in out.iter_mut().enumerate() {
        let run_up = |from: usize| {
            let mut i = from;
            while i + 1 < IDELAY_TAPS && bit(k, i + 1) == p {
                i += 1;
            }
            i
        };
        *o = if bit(k, c) == p {
            let mut lo = c;
            while lo > 0 && bit(k, lo - 1) == p {
                lo -= 1;
            }
            let hi = run_up(c);
            let n = hi - lo + 1;
            Some(hi.saturating_sub(n / 2) as u8)
        } else if bit(k, s) == p {
            let hi = run_up(s);
            Some(hi.saturating_sub(l / 2) as u8)
        } else if bit(k, e - 1) == p {
            let start = (c + 1..IDELAY_TAPS).find(|&i| bit(k, i) == p).unwrap_or(c + 1);
            let hi = run_up(start);
            let n = hi - start + 1;
            Some(hi.saturating_sub(n / 2) as u8)
        } else {
            None
        };
    }
    if out.iter().all(Option::is_some) {
        Ok(out.map(|o| o.unwrap_or(DEFAULT_LANE_DELAY)))
    } else {
        Err(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncResult {
    /// Bit 1 of ADC reg 7 per delay 0..7.
    pub pattern: [u8; 8],
    /// The chosen delay (first falling edge), `None` if there was none (delay stays 7).
    pub delay: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncStuck;

/// ADC sync-delay sweep (`cold-boot` 3.3): about 170 ms.
pub fn sync_delay_sweep<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs) -> Result<SyncResult, SyncStuck> {
    let mut pattern = [0u8; 8];
    let mut raw = [0u16; 8];
    for n in 0..8u8 {
        sync_delay(f, clock, adc, n);
        clock.wait(20_000_000);
        sync_sequence(f, clock, adc);
        raw[n as usize] = adc_read(f, clock, 7);
        pattern[n as usize] = ((raw[n as usize] >> 1) & 1) as u8;
    }
    if raw.iter().all(|&v| v == raw[0]) {
        return Err(SyncStuck);
    }
    let delay = (0..7).find(|&n| pattern[n] == 1 && pattern[n + 1] == 0).map(|n| n as u8);
    if let Some(n) = delay {
        sync_delay(f, clock, adc, n);
        sync_sequence(f, clock, adc);
    }
    Ok(SyncResult { pattern, delay })
}

/// Eye scan of the 28 lanes (`cold-boot` 3.4); returns the per-tap error words.
pub fn eye_scan<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs) -> [u32; IDELAY_TAPS] {
    data_mode(f, clock, adc, true);
    output_code_zero(f, clock, adc);
    f.clear_bits(reg::ADC_CTRL, 0x8);
    sync_sequence(f, clock, adc);
    cal_select(f, 1);
    let mut err = [0u32; IDELAY_TAPS];
    for (t, e) in err.iter_mut().enumerate() {
        idelay_all(f, t as u8);
        f.pulse3(reg::ADC_CTRL, 1 << 2);
        let a = f.rd(reg::LANE_ERR_LO);
        let b = f.rd(reg::LANE_ERR_HI);
        *e = (a & 0x3fff) | ((b & 0x3fff) << 14);
    }
    err
}

pub fn load_lane_delays<B: FpgaBus>(f: &mut Fpga<B>, delays: &[u8; LANES]) {
    cal_select(f, 1);
    for (lane, &d) in delays.iter().enumerate() {
        idelay_lane(f, lane, d);
    }
}

/// ADC core (preamble) alignment, `cold-boot` 3.5. Returns the preamble word read at code 0.
pub fn core_alignment<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs) -> u32 {
    f.rmw(reg::ADC_CTRL, |s| (s & 0x00ff_ffff) | 0x1400_0000);
    data_mode(f, clock, adc, false);
    sync_sequence(f, clock, adc);
    cal_select(f, 1);
    f.rmw(reg::CORE_ALIGN, |s| s & !0x1010);
    cal_select(f, 1);
    let mut p = [0u32; 4];
    for (i, pi) in p.iter_mut().enumerate() {
        f.rmw(reg::ADC_CTRL, |s| (s & !0x300) | ((i as u32) << 8));
        *pi = f.rd(reg::PREAMBLE);
    }
    let (da, db) = (p[0] & 0xff, (p[0] >> 16) & 0xff);
    cal_select(f, 1);
    f.rmw(reg::CORE_ALIGN, |s| (s & 0xf0f0) | (da & 3) | ((db & 3) << 8));
    f.rmw(reg::CORE_ALIGN, |s| (s & !0x1010) | (1 << 4) | (1 << 12));
    p[0]
}

/// ADC internal trim of the 8 cores (`cold-boot` 3.6). Returns the mask of cores that reported done.
pub fn adc_trim<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, adc: &mut AdcRegs) -> u8 {
    let qi_trim = |f: &mut Fpga<B>, adc: &mut AdcRegs, n: usize, on: bool| {
        let r = 0x13 + 8 * n;
        adc.r[r] = if on { 0x4000 } else { 0 };
        adc_wr(f, clock, adc_write_word(r as u8, adc.r[r]), 200_000, 800_000);
    };
    for n in 0..8 {
        qi_trim(f, adc, n, true);
    }
    let t0 = clock.now_ns();
    let mut done = 0u8;
    for n in 0..8 {
        loop {
            f.wr(reg::ADC_SPI, adc_read_word((0x16 + 8 * n) as u8));
            clock.wait(100_000);
            if f.rd(reg::ADC_SPI_RD) & (1 << 6) != 0 {
                done |= 1 << n;
                break;
            }
            if clock.now_ns() - t0 > 2_000_000_000 {
                break;
            }
        }
        qi_trim(f, adc, n, false);
    }
    done
}

/// The stored ADC calibration of one input mode (`cal_adc.hex`), as ready 0x1034 words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdcModeCal {
    /// ADC reg 0x09.
    pub reference: u32,
    /// SPU fine gain, FPGA 0x1058.
    pub fine_gain: u32,
    /// Core order c0 c4 c1 c5 c2 c6 c3 c7.
    pub gains: [u32; 8],
    pub offsets: [u32; 8],
    /// Sample-clock delays (regs 0x04, 0x04, 0x05, 0x05) and the clock delay (reg 0x01).
    pub delays: [u32; 5],
}

impl AdcModeCal {
    /// The delay words with all delays zero (reg 0x04 starts at 0x8000).
    pub const ZERO_DELAYS: [u32; 5] = [0x0104_0080, 0x0104_8080, 0x0105_8080, 0x0105_8080, 0x0101_0000];
}

pub fn write_adc_mode_cal<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, cal: &AdcModeCal) {
    adc_wr(f, clock, cal.reference, 100_000, 100_000);
    f.wr(reg::SPU_FINE_GAIN, cal.fine_gain);
    for &g in &cal.gains {
        adc_wr(f, clock, g, 0, 80_000);
    }
    for &o in &cal.offsets {
        adc_wr(f, clock, o, 100_000, 100_000);
    }
    for &d in &cal.delays {
        adc_wr(f, clock, d, 100_000, 100_000);
    }
}

/// DDR skip taps from `cal_ddr.hex` (payload 48 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DdrTaps {
    pub wrlvl_coarse: u8,
    pub wrlvl_cpt: u16,
    pub mpr_cpt: u16,
    pub prbs_final_dqs: u16,
    pub dq_idelay: u16,
    pub last: u16,
}

impl DdrTaps {
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() < 48 {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
        Some(Self {
            wrlvl_coarse: u32_at(0x00) as u8 & 0x3f,
            wrlvl_cpt: u32_at(0x08) as u16 & 0xfff,
            mpr_cpt: u32_at(0x10) as u16 & 0xfff,
            prbs_final_dqs: u32_at(0x18) as u16 & 0xfff,
            dq_idelay: u32_at(0x20) as u16 & 0x3ff,
            last: u32_at(0x28) as u16 & 0xfff,
        })
    }
}

pub fn load_ddr_taps<B: FpgaBus>(f: &mut Fpga<B>, t: &DdrTaps) {
    f.set_bits(reg::SPU_CTRL, 0x8);
    let r = reg::DDR_TAPS;
    f.rmw(r[0], |s| (s & 0xc0) | u32::from(t.wrlvl_coarse));
    f.wr(r[1], u32::from(t.wrlvl_cpt));
    f.wr(r[2], u32::from(t.mpr_cpt));
    f.wr(r[3], u32::from(t.prbs_final_dqs));
    f.wr(r[4], u32::from(t.dq_idelay));
    f.wr(r[5], u32::from(t.last));
    f.clear_bits(reg::SPU_CTRL, 0x8);
}

// --- cold boot ----------------------------------------------------------------------------------

/// The 21 start-up steps, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    FpgaBoot = 1,
    SampleClock,
    AfeInit,
    AdcInit,
    SpuInit,
    ScuInit,
    OnceOnly,
    SelfTest,
    AdcCalMode0,
    DdrTaps,
    SyncDelay,
    LaneDelays,
    CoreAlign,
    AdcTrim,
    NormalData,
    CoreAlignAgain,
    AfeOffsetWords,
    BitRange,
    SincRam,
    AfeHzEnable,
    ScuEnables,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Not applicable (no file, or not needed for raw read-out).
    Skipped,
    /// Done with a fallback (stored lane delays, sync delay left at 7, trim timeout).
    Fallback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColdBootError {
    Boot(BootError),
    /// 0x1008 bit 29 never came: the FPGA's DDR did not initialise.
    DdrInit,
    /// ADC reg 7 never changed over the sync sweep.
    SyncStuck,
    /// The ADC clock counter is outside 62494..=62506 after the lane calibration (PLL not locked?).
    AdcClock { count: u32 },
}

pub struct ColdBootInputs<'a> {
    pub boot: BootConfig,
    pub pll_table: &'a [(u8, u16)],
    pub pll_word_gap_ns: u64,
    /// The ADC init list as ready 0x1034 words ([`AdcRegs::init_word`]).
    pub adc_init_words: &'a [u32],
    pub adc_cal_mode0: Option<AdcModeCal>,
    pub ddr_taps: Option<DdrTaps>,
    /// Lane delays from an earlier scan, used when this scan fails.
    pub stored_lane_delays: [u8; LANES],
}

pub struct ColdBootHw<'a, B: FpgaBus, S: SpiBus, L: FpgaLink, G: GpioBus, C: Clock> {
    pub fpga: &'a mut Fpga<B>,
    pub spi: &'a mut S,
    pub link: &'a mut L,
    pub gpio: &'a mut G,
    pub clock: &'a C,
    pub afe: &'a mut Rt1642,
    pub adc: &'a mut AdcRegs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdBootReport {
    pub steps: Vec<(Step, Outcome)>,
    pub boot: Option<BootReport>,
    pub efuse: [[u16; 6]; 4],
    pub mig: [u32; 5],
    pub sync: Option<SyncResult>,
    pub lane_delays: [u8; LANES],
    /// The eye scan: bit `k` of entry `t` is set when lane `k` saw errors at IDELAY tap `t`.
    pub eye_errors: [u32; IDELAY_TAPS],
    pub adc_clock: u32,
    pub trim_done: u8,
    pub preamble: u32,
}

fn init_sample_clock_and_afe<G: GpioBus, C: Clock>(
    gpio: &mut G,
    clock: &C,
    afe: &mut Rt1642,
    inp: &ColdBootInputs,
    efuse: &mut [[u16; 6]; 4],
) {
    ThreeWire::DHO900.program(gpio, clock, inp.pll_table, inp.pll_word_gap_ns);
    let mut bus = AfeBus::new(gpio, clock);
    for ch in 0..4 {
        efuse[ch] = afe.init_channel(&mut bus, ch);
    }
}

/// The cold start from power-on to an FPGA ready for its first configuration (steps 1-21 of the
/// start-up). Stops at the first step that fails and says which.
pub fn cold_boot<B: FpgaBus, S: SpiBus, L: FpgaLink, G: GpioBus, C: Clock>(hw: ColdBootHw<B, S, L, G, C>, inp: &ColdBootInputs) -> Result<ColdBootReport, (Step, ColdBootError)> {
    let ColdBootHw { fpga: f, spi, link, gpio, clock, afe, adc } = hw;
    let mut rep = ColdBootReport { steps: Vec::new(), boot: None, efuse: [[0; 6]; 4], mig: [0; 5], sync: None, lane_delays: [0; LANES], eye_errors: [0; IDELAY_TAPS], adc_clock: 0, trim_done: 0, preamble: 0 };
    let done = |rep: &mut ColdBootReport, s: Step, o: Outcome| rep.steps.push((s, o));

    // 1-3. FPGA image, PCIe link, version; overlap GPIO-only PLL + AFE setup with the first BOOT wait.
    let mut pll_afe_done = false;
    let efuse = &mut rep.efuse;
    let boot_rep = fpga_boot::boot_with_wait(spi, link, clock, &inp.boot, |clk| {
        init_sample_clock_and_afe(gpio, clk, afe, inp, efuse);
        pll_afe_done = true;
    })
    .map_err(|e| (Step::FpgaBoot, ColdBootError::Boot(e)))?;
    rep.boot = Some(boot_rep);
    done(&mut rep, Step::FpgaBoot, Outcome::Done);

    if !pll_afe_done {
        init_sample_clock_and_afe(gpio, clock, afe, inp, &mut rep.efuse);
    }
    done(&mut rep, Step::SampleClock, Outcome::Done);
    done(&mut rep, Step::AfeInit, Outcome::Done);

    // 4-6. ADC, SPU, SCU.
    adc_init(f, clock, adc, inp.adc_init_words);
    done(&mut rep, Step::AdcInit, Outcome::Done);
    spu_init(f);
    done(&mut rep, Step::SpuInit, Outcome::Done);
    scu_init(f);
    done(&mut rep, Step::ScuInit, Outcome::Done);

    // 7. Once-only writes: DAC polling, MIG results (log), memory reset off.
    f.rmw(reg::DAC_POLL, |s| (s & 0xffff_0000) | 0x646e);
    for (i, &r) in reg::MIG_RESULTS.iter().enumerate() {
        rep.mig[i] = f.rd(r);
    }
    f.clear_bits(reg::SPU_CTRL, 0xc);
    done(&mut rep, Step::OnceOnly, Outcome::Done);

    // 8. DDR init pass (20 ms period, 4 s); the ADC clock counter is only logged here.
    if !poll(clock, 4_000_000_000, 20_000_000, || f.rd(reg::DDR_STATUS) & DDR_INIT_PASS != 0) {
        return Err((Step::SelfTest, ColdBootError::DdrInit));
    }
    rep.adc_clock = f.rd(reg::ADC_CLK_COUNT);
    done(&mut rep, Step::SelfTest, Outcome::Done);

    // 9. Stored ADC calibration of mode 0.
    if let Some(cal) = &inp.adc_cal_mode0 {
        write_adc_mode_cal(f, clock, cal);
        done(&mut rep, Step::AdcCalMode0, Outcome::Done);
    } else {
        done(&mut rep, Step::AdcCalMode0, Outcome::Skipped);
    }

    // 10. DDR skip taps (only with cal_ddr.hex), then the DDR check again (500 ms, 51 times).
    if let Some(t) = &inp.ddr_taps {
        load_ddr_taps(f, t);
        if !poll(clock, 51 * 500_000_000, 500_000_000, || f.rd(reg::DDR_STATUS) & DDR_INIT_PASS != 0) {
            return Err((Step::DdrTaps, ColdBootError::DdrInit));
        }
        done(&mut rep, Step::DdrTaps, Outcome::Done);
    } else {
        done(&mut rep, Step::DdrTaps, Outcome::Skipped);
    }

    // 11. Sync delay.
    let sync = sync_delay_sweep(f, clock, adc).map_err(|_| (Step::SyncDelay, ColdBootError::SyncStuck))?;
    rep.sync = Some(sync);
    done(&mut rep, Step::SyncDelay, if sync.delay.is_some() { Outcome::Done } else { Outcome::Fallback });

    // 12. Lane eye scan, delays (stored list if a lane fails), then the ADC clock check.
    let err = eye_scan(f, clock, adc);
    rep.eye_errors = err;
    let (delays, outcome) = match find_lane_delays(&err) {
        Ok(d) => (d, Outcome::Done),
        Err(_) => (inp.stored_lane_delays, Outcome::Fallback),
    };
    data_mode(f, clock, adc, false);
    load_lane_delays(f, &delays);
    rep.lane_delays = delays;
    // The counter's measuring window straddles the lane reload, so its first reading after it
    // can be partial (21969 seen on the DHO924S, in range 20 ms later): wait for a whole window.
    let mut count = 0;
    let locked = poll(clock, ADC_CLOCK_SETTLE_NS, 10_000_000, || {
        count = f.rd(reg::ADC_CLK_COUNT);
        pll_lmx2582::check_adc_clock(count)
    });
    rep.adc_clock = count;
    if !locked {
        return Err((Step::LaneDelays, ColdBootError::AdcClock { count }));
    }
    done(&mut rep, Step::LaneDelays, outcome);

    // 13. Core alignment.
    rep.preamble = core_alignment(f, clock, adc);
    done(&mut rep, Step::CoreAlign, Outcome::Done);

    // 14. ADC internal trim (ADC 0, 2 s), carries on after a timeout.
    rep.trim_done = adc_trim(f, clock, adc);
    let trim = if rep.trim_done == 0xff { Outcome::Done } else { Outcome::Fallback };
    done(&mut rep, Step::AdcTrim, trim);

    // 15. Normal data. 16. Core alignment again, then 1 ms.
    data_mode(f, clock, adc, false);
    done(&mut rep, Step::NormalData, Outcome::Done);
    core_alignment(f, clock, adc);
    clock.wait(1_000_000);
    done(&mut rep, Step::CoreAlignAgain, Outcome::Done);

    // 17. AFE offset words.
    for ch in 0..4 {
        f.wr(reg::AFE_OFFSET + 4 * ch, 0x8000);
    }
    done(&mut rep, Step::AfeOffsetWords, Outcome::Done);

    // 18. ADC bit range (value unchanged).
    f.rmw(reg::ADC_CTRL, |s| (s & 0xff0f_ffff) | (0xf << 20) | 1);
    done(&mut rep, Step::BitRange, Outcome::Done);

    // 19. Sinc coefficient RAM: only the FPGA's display-trace interpolation uses it; the raw
    // read-out does not, and no coefficients ship with this driver.
    done(&mut rep, Step::SincRam, Outcome::Skipped);

    // 20. AFE high-impedance path on, all channels.
    {
        let mut bus = AfeBus::new(gpio, clock);
        for ch in 0..4 {
            afe.hz_enable(&mut bus, ch, true);
        }
    }
    done(&mut rep, Step::AfeHzEnable, Outcome::Done);

    // 21. SCU stream enables: LA off (26), LA stream off (24), analog stream on (23).
    f.clear_bits(reg::SCU_MODE, 1 << 26);
    f.clear_bits(reg::SCU_MODE, 1 << 24);
    f.set_bits(reg::SCU_MODE, 1 << 23);
    done(&mut rep, Step::ScuEnables, Outcome::Done);

    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fpga_boot::VERSION_MAIN;
    use crate::mock::{Sim, SimClock};
    use crate::pll_lmx2582::PLL_TABLE;

    /// Lane eyes as the unit measured them (centres), half width 9 taps.
    const CENTRES: [u8; LANES] = [12, 12, 13, 12, 13, 12, 12, 12, 12, 13, 11, 11, 13, 13, 12, 11, 13, 13, 13, 13, 13, 13, 12, 11, 12, 12, 12, 13];

    fn scan_for(centres: &[u8; LANES], half: u8) -> [u32; IDELAY_TAPS] {
        let mut err = [0u32; IDELAY_TAPS];
        for (t, e) in err.iter_mut().enumerate() {
            for (k, &c) in centres.iter().enumerate() {
                if (t as i32 - c as i32).unsigned_abs() > half as u32 {
                    *e |= 1 << k;
                }
            }
        }
        err
    }

    #[test]
    fn adc_words_match_the_documented_encodings() {
        let sim = Sim::new();
        let clock = SimClock::default();
        let mut f = Fpga::new(sim.fpga());
        let mut adc = AdcRegs::new();
        sync_delay(&mut f, &clock, &mut adc, 0);
        sync_delay(&mut f, &clock, &mut adc, 7);
        spi_sync(&mut f, &clock, &mut adc, true);
        spi_sync(&mut f, &clock, &mut adc, false);
        data_mode(&mut f, &clock, &mut adc, true);
        data_mode(&mut f, &clock, &mut adc, false);
        assert_eq!(sim.st().adc_words, vec![0x0106_00c3, 0x0106_07c3, 0x0100_0045, 0x0100_00c5, 0x010d_550f, 0x010d_520f]);
        assert_eq!(adc_read_word(7), 0x0187_0000);
        assert_eq!(AdcRegs::init_word(0x0f, 0x7201, 0x7000), 0x010f_0201, "final init word");
        assert_eq!(input_mode_words(0xa), (0x0154_0003, 0x0155_0006), "CH2+CH4");
        assert_eq!(input_mode_words(0x7), (0x0154_0000, 0x0155_0000), "3 channels run as 4");
    }

    #[test]
    fn window_search_reproduces_the_measured_delays() {
        assert_eq!(find_lane_delays(&scan_for(&CENTRES, 9)), Ok(CENTRES));
        // A lane with no eye fails alone; the others keep their result.
        let mut err = scan_for(&CENTRES, 9);
        for e in err.iter_mut() {
            *e |= 1 << 5;
        }
        let r = find_lane_delays(&err).unwrap_err();
        assert_eq!(r[5], None);
        assert_eq!(r[4], Some(13));
        // No reference window at all.
        assert!(find_lane_delays(&[0x0fff_ffff; IDELAY_TAPS]).is_err());
    }

    #[test]
    fn sync_sweep_picks_the_first_falling_edge() {
        let sim = Sim::new();
        sim.st().sync_pattern = [1, 0, 1, 1, 1, 0, 0, 1];
        let clock = SimClock::default();
        let mut f = Fpga::new(sim.fpga());
        let mut adc = AdcRegs::new();
        let r = sync_delay_sweep(&mut f, &clock, &mut adc).unwrap();
        assert_eq!(r, SyncResult { pattern: [1, 0, 1, 1, 1, 0, 0, 1], delay: Some(0) });
        assert_eq!(adc.r[0x06], 0x00c3, "delay 0 set at the end");

        sim.st().sync_pattern = [0, 0, 0, 1, 1, 1, 1, 1];
        assert_eq!(sync_delay_sweep(&mut f, &clock, &mut adc).unwrap().delay, None, "no falling edge: stays at 7");
        assert_eq!(adc.r[0x06], 0x07c3);
        sim.st().sync_pattern = [0; 8];
        assert_eq!(sync_delay_sweep(&mut f, &clock, &mut adc), Err(SyncStuck));
    }

    #[test]
    fn ddr_taps_parse_and_load() {
        let mut p = [0u8; 48];
        p[0x00] = 0x05;
        p[0x08..0x0a].copy_from_slice(&0x0123u16.to_le_bytes());
        p[0x10..0x12].copy_from_slice(&0x0456u16.to_le_bytes());
        p[0x18..0x1a].copy_from_slice(&0x0789u16.to_le_bytes());
        p[0x20..0x22].copy_from_slice(&0x03ffu16.to_le_bytes());
        let t = DdrTaps::parse(&p).unwrap();
        assert_eq!(t, DdrTaps { wrlvl_coarse: 5, wrlvl_cpt: 0x123, mpr_cpt: 0x456, prbs_final_dqs: 0x789, dq_idelay: 0x3ff, last: 0 });
        assert_eq!(DdrTaps::parse(&p[..47]), None);
        let sim = Sim::new();
        let mut f = Fpga::new(sim.fpga());
        load_ddr_taps(&mut f, &t);
        let w = sim.st().writes.clone();
        assert_eq!(w, vec![(0x1000, 8), (0x1470, 5), (0x1474, 0x123), (0x147c, 0x456), (0x1484, 0x789), (0x148c, 0x3ff), (0x1494, 0), (0x1000, 0)]);
    }

    #[test]
    fn cold_boot_runs_all_21_steps_on_the_mock_board() {
        let sim = Sim::new();
        sim.st().boots_lost = 1;
        sim.st().sync_pattern = [1, 0, 1, 1, 1, 0, 0, 1];
        sim.st().lane_centres = CENTRES;
        let clock = SimClock::default();
        let (mut spi, mut link, mut gpio) = (sim.spi(), sim.link(), sim.gpio());
        let mut f = Fpga::new(sim.fpga());
        let mut afe = Rt1642::new();
        let mut adc = AdcRegs::new();
        let init = [AdcRegs::init_word(0x00, 0x00e4, 0xe1), AdcRegs::init_word(0x0d, 0x620f, 0x3000)];
        let inputs = ColdBootInputs {
            boot: BootConfig::default(),
            pll_table: &PLL_TABLE,
            pll_word_gap_ns: pll_lmx2582::WORD_GAP_NS,
            adc_init_words: &init,
            adc_cal_mode0: None,
            ddr_taps: None,
            stored_lane_delays: [DEFAULT_LANE_DELAY; LANES],
        };
        let hw = ColdBootHw { fpga: &mut f, spi: &mut spi, link: &mut link, gpio: &mut gpio, clock: &clock, afe: &mut afe, adc: &mut adc };
        let rep = cold_boot(hw, &inputs).expect("cold boot");
        assert_eq!(rep.steps.len(), 21, "21 steps reported");
        assert_eq!(rep.steps.iter().map(|s| s.0 as u8).collect::<Vec<_>>(), (1..=21).collect::<Vec<_>>(), "in order");
        assert_eq!(rep.boot.unwrap().version, VERSION_MAIN);
        assert_eq!(rep.boot.unwrap().boots_sent, 2, "the lost first BOOT was repeated");
        assert_eq!(rep.sync.unwrap().delay, Some(0));
        assert_eq!(rep.lane_delays, CENTRES, "lanes from the scan");
        assert_eq!(rep.adc_clock, 62_500);
        assert_eq!(rep.trim_done, 0xff, "all eight cores trimmed");
        let st = sim.st();
        assert_eq!(st.pll_words.len(), 46, "PLL programmed");
        assert_eq!(st.reg(0x1014), 0x14f0_1301, "ADC control as measured on the unit");
        assert_eq!(st.reg(0x1020), 0x1010, "core alignment enabled");
        assert_eq!(st.reg(0x1000), 0, "SPU control back to 0, memory reset off");
        assert_eq!(st.reg(0x1428), 0x646e);
        assert_eq!((st.reg(0x1010), st.reg(0x105c)), (0x2000_0000, 0x5555_5555));
        assert_eq!((st.reg(0x1418), st.reg(0x1424)), (0x8000, 0x8000));
        assert_eq!(st.reg(0x4008), 1 << 23, "analog stream on, LA off");
        assert_eq!(st.reg(0x4004), 0, "SCU stopped and released");
        assert_eq!(st.lanes_loaded.map(|l| l.unwrap_or(0xff) as u8), CENTRES, "every lane's IDELAY loaded");
        assert!(!st.boot_while_link_up);
        assert!(st.afe_regs.iter().all(|r| r[0x23] == 0x1000), "hz enable on all four AFEs");
        assert!(rep.steps.contains(&(Step::SincRam, Outcome::Skipped)) && rep.steps.contains(&(Step::DdrTaps, Outcome::Skipped)));
    }

    #[test]
    fn cold_boot_stops_on_ddr_failure_and_a_dead_adc_clock() {
        let run = |sim: &Sim| {
            let clock = SimClock::default();
            let (mut spi, mut link, mut gpio) = (sim.spi(), sim.link(), sim.gpio());
            let mut f = Fpga::new(sim.fpga());
            let (mut afe, mut adc) = (Rt1642::new(), AdcRegs::new());
            let inputs = ColdBootInputs {
                boot: BootConfig::default(),
                pll_table: &PLL_TABLE,
                pll_word_gap_ns: 0,
                adc_init_words: &[],
                adc_cal_mode0: Some(AdcModeCal { reference: 0x0109_0000, fine_gain: 0x4000, gains: [0x0130_0000; 8], offsets: [0x0131_0000; 8], delays: AdcModeCal::ZERO_DELAYS }),
                ddr_taps: None,
                stored_lane_delays: [DEFAULT_LANE_DELAY; LANES],
            };
            cold_boot(ColdBootHw { fpga: &mut f, spi: &mut spi, link: &mut link, gpio: &mut gpio, clock: &clock, afe: &mut afe, adc: &mut adc }, &inputs).map(|r| r.steps.len())
        };
        let sim = Sim::new();
        sim.st().ddr_ok = false;
        assert_eq!(run(&sim), Err((Step::SelfTest, ColdBootError::DdrInit)));
        let sim = Sim::new();
        sim.st().sync_pattern = [1, 0, 1, 1, 1, 0, 0, 1];
        sim.st().pll_required = 47; // PLL never locks: the counter stays 0
        assert_eq!(run(&sim), Err((Step::LaneDelays, ColdBootError::AdcClock { count: 0 })));
        assert!(sim.st().adc_words.contains(&0x0105_8080), "mode-0 calibration was written");
        let sim = Sim::new();
        sim.st().clk_stale_reads = 2; // partial windows right after the lane reload
        assert_eq!(run(&sim), Ok(21), "the clock check waits for a whole window");
    }
}
