//! Acquisition: time base and sample rate, the read-path gain unit (WPU), the trigger unit (TPU),
//! the sequencer's arm / wait / read-out (SCU) and unpacking a frame into per-channel samples.
//!
//! The FPGA interleaves the ADC's cores over the enabled channels: with one channel all of them
//! sample it (1.25 GSa/s), with two each gets half (625 MSa/s) and with three or four each gets a
//! quarter (312.5 MSa/s). That divisor is the "ratio" below.
//!
//! The TPU registers are write-only (they read 0), so every TPU write goes through the shadows
//! of [`Fpga`]. Times are in femtoseconds unless a name says otherwise; levels and scales in
//! nanovolts.

use crate::adc_spu::{self, reg as areg};
use crate::bus::{Fpga, FpgaBus};
use crate::util::{poll, trunc_i64};
use alloc::vec::Vec;
use makepad_os_core::drv::Clock;

// --- time base ----------------------------------------------------------------------------------

pub const ADC_RATE_HZ: u64 = 1_250_000_000;
pub const DECIMATION_BASE_HZ: u64 = 62_500_000;
/// Words of frame header in front of the samples.
pub const HEADER_WORDS: usize = 8;
/// ADC counts per division (the screen's 8 divisions span 60000 counts).
pub const COUNTS_PER_DIV: i64 = 7500;
pub const ZERO_CODE: i64 = 32768;

pub mod reg {
    pub const DECIM_A: u32 = 0x10d0;
    pub const DECIM_B: u32 = 0x10d4;
    pub const DECIM_C: u32 = 0x10d8;
    pub const SEGMENT: u32 = 0x10e0;
    pub const MEMSEL: u32 = 0x10e4;
    pub const SAMPLE_DELAY_A: u32 = 0x1080;
    pub const SAMPLE_DELAY_B: u32 = 0x1084;
    pub const INVERT: u32 = 0x1004;
    pub const TRIG_AVG: u32 = 0x404c;
    pub const PRE: u32 = 0x4050;
    pub const POST: u32 = 0x4054;
}

/// Channel count → ratio: 1 → 1, 2 → 2, 3 or 4 → 4.
pub const fn ratio_for_mask(mask: u8) -> u32 {
    match (mask & 0xf).count_ones() {
        0 | 1 => 1,
        2 => 2,
        _ => 4,
    }
}

pub const fn max_rate_hz(ratio: u32) -> u64 {
    ADC_RATE_HZ / ratio as u64
}

/// The three decimation registers 0x10d0/0x10d4/0x10d8 for a per-channel sample rate.
pub fn decimation(rate_hz: u64, ratio: u32) -> [u32; 3] {
    let rate = rate_hz.max(1);
    if rate > DECIMATION_BASE_HZ {
        // Fast-mode decimation (> 62.5 MSa/s) requires a non-zero power-of-two divider;
        // non-power-of-two dividers (e.g. 3 for 100 MSa/s at ratio=4) stall triggering on silicon.
        let raw_div = (max_rate_hz(ratio) / rate).clamp(1, 128) as u32;
        let div = 1u32 << (31 - raw_div.leading_zeros());
        [0x8000 | (div & 0xff), 0, 1]
    } else {
        [0, 0, (DECIMATION_BASE_HZ / rate).max(1) as u32]
    }
}

/// Points before / after the trigger: `post = ceil(t / k)`, `pre = depth - post`.
pub fn pre_post(depth: u32, post_points: u32, k: u32) -> (u32, u32) {
    let post = post_points.div_ceil(k.max(1));
    (depth.saturating_sub(post), post)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timebase {
    pub ch_mask: u8,
    pub rate_hz: u64,
    pub depth: u32,
    pub post_points: u32,
    pub k: u32,
}

/// Sets the channel interleave, sample rate, ADC input mode, sample delays and trigger position.
pub fn set_timebase<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, tb: &Timebase) -> u32 {
    let ratio = ratio_for_mask(tb.ch_mask);
    let d = decimation(tb.rate_hz, ratio);
    f.wr(reg::DECIM_A, d[0]);
    f.wr(reg::DECIM_B, d[1]);
    f.wr(reg::DECIM_C, d[2]);
    adc_spu::set_input_mode(f, clock, tb.ch_mask);
    match ratio {
        1 => {
            f.rmw(reg::SAMPLE_DELAY_A, |s| 0x01e0_0000 | (s & 0xffff));
            f.rmw(reg::SAMPLE_DELAY_B, |s| s);
        }
        2 => {
            f.wr(reg::SAMPLE_DELAY_A, 0x00f0_00f0);
            f.wr(reg::SAMPLE_DELAY_B, 0x00f0_00f0);
        }
        _ => {
            f.wr(reg::SAMPLE_DELAY_A, 0x0078_0078);
            f.wr(reg::SAMPLE_DELAY_B, 0x0078_0078);
        }
    }
    let (pre, post) = pre_post(tb.depth, tb.post_points, tb.k);
    f.wr(reg::PRE, pre);
    f.wr(reg::POST, post);
    f.wr(reg::TRIG_AVG, 5);
    ratio
}

pub fn set_segment<B: FpgaBus>(f: &mut Fpga<B>, memsel: u32, segment: u32) {
    f.wr(reg::MEMSEL, memsel);
    f.wr(reg::SEGMENT, segment);
}

// --- WPU: read-path gain and offset -------------------------------------------------------------

pub mod wpu {
    pub const GAIN: [u32; 4] = [0x14c8, 0x14d4, 0x14e0, 0x14ec];
    pub const OFFSET: [u32; 4] = [0x14d0, 0x14dc, 0x14e8, 0x14f4];
    pub const ZOOM_GAIN: [u32; 4] = [0x1508, 0x150c, 0x1510, 0x1514];
    pub const ZOOM_OFFSET: [u32; 4] = [0x14f8, 0x14fc, 0x1500, 0x1504];
}

/// The read-path lanes (0..4) that carry channel `ch` (0..4) under `mask`.
pub fn lanes_of(mask: u8, ch: usize) -> u8 {
    if mask & (1 << ch) == 0 {
        return 0;
    }
    match ratio_for_mask(mask) {
        1 => 0b1111,
        2 => {
            let low = mask.trailing_zeros() as usize;
            if ch == low {
                0b0101
            } else {
                0b1010
            }
        }
        _ => 1 << ch,
    }
}

/// The 2-bit ADC gain fields of 0x105c that belong to channel `ch`.
pub fn gain_fields_of(mask: u8, ch: usize) -> u8 {
    if mask & (1 << ch) == 0 {
        return 0;
    }
    match ratio_for_mask(mask) {
        1 => 0xff,
        2 => {
            if ch == mask.trailing_zeros() as usize {
                0x0f
            } else {
                0xf0
            }
        }
        _ => [0b0000_0101, 0b0000_1010, 0b0101_0000, 0b1010_0000][ch],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WpuGain {
    pub adc_x2: bool,
    pub gain: u32,
    pub offset: u32,
}

/// Digital gain `dgo` (from the vertical table) → ADC x2, WPU gain and offset words.
/// With `gnd_offset` (coupling GND) the gain is 0 and the offset is the offset voltage's code.
pub fn wpu_gain(dgo: f64, gnd_offset: Option<(i64, i64)>) -> WpuGain {
    let adc_x2 = dgo >= 2.0;
    let dg = if adc_x2 { dgo / 2.0 } else { dgo };
    let g = if dg > 508.0 { 508.0 } else { dg };
    match gnd_offset {
        None => WpuGain { adc_x2, gain: trunc_i64(g * 1024.0) as u32, offset: trunc_i64(32768.0 - 32768.0 * g) as i32 as u32 },
        Some((offset_nv, scale_nv)) => {
            let code = trunc_i64(offset_nv as f64 / scale_nv as f64 * COUNTS_PER_DIV as f64 + ZERO_CODE as f64);
            WpuGain { adc_x2, gain: 0, offset: code as i32 as u32 }
        }
    }
}

pub fn set_channel_gain<B: FpgaBus>(f: &mut Fpga<B>, mask: u8, ch: usize, g: &WpuGain) {
    let lanes = lanes_of(mask, ch);
    for lane in 0..4 {
        if lanes & (1 << lane) != 0 {
            f.wr(wpu::GAIN[lane], g.gain);
            f.wr(wpu::OFFSET[lane], g.offset);
        }
    }
    let fields = gain_fields_of(mask, ch);
    let code = if g.adc_x2 { 2 } else { 1 };
    f.rmw(areg::ADC_GAIN, |mut s| {
        for k in 0..8 {
            if fields & (1 << k) != 0 {
                s = (s & !(3 << (2 * k))) | (code << (2 * k));
            }
        }
        s
    });
}

pub fn set_invert<B: FpgaBus>(f: &mut Fpga<B>, ch: usize, on: bool) {
    let bit = 1 << (16 + ch);
    if on {
        f.set_bits(reg::INVERT, bit)
    } else {
        f.clear_bits(reg::INVERT, bit)
    }
}

// --- TPU ------------------------------------------------------------------------------------------

pub mod tpu {
    /// Level pairs (comparator A, comparator B) per channel.
    pub const LEVEL: [(u32, u32); 4] = [(0x2004, 0x2008), (0x200c, 0x2010), (0x20b8, 0x20bc), (0x20c0, 0x20c4)];
    pub const LOGIC: [u32; 2] = [0x2014, 0x2018];
    /// The three trigger engines: control, then t1 low, t2 low, t1/t2 bits 47:32.
    pub const ENGINE: [u32; 3] = [0x201c, 0x2034, 0x204c];
    pub const MODE: u32 = 0x205c;
    pub const R_TIMEOUT_LO: u32 = 0x2068;
    pub const R_TIMEOUT_HI: u32 = 0x206c;
    pub const ABR_COUNT: u32 = 0x2070;
    pub const HOLDOFF_LO: u32 = 0x2084;
    pub const HOLDOFF_HI: u32 = 0x2088;
    pub const IIR: u32 = 0x208c;
    pub const VIDEO: [u32; 3] = [0x21a4, 0x21a8, 0x21ac];
    pub const MODE_BYPASS: u32 = 1 << 12;
    pub const MODE_FORCE: u32 = 1 << 5;
    /// Trigger engine time base: 1.6 ns.
    pub const TICK_FS: u64 = 1_600_000;
    /// Holdoff and Nth-edge timeout base: 6.4 ns.
    pub const SLOW_TICK_FS: u64 = 6_400_000;
    /// Video timing clock: 4 ns.
    pub const VIDEO_TICK_PS: u64 = 4_000;
    pub const NOISE_NORMAL: f32 = 0.3;
    pub const NOISE_REJECT: f32 = 0.7;
    pub const WHEN_GREATER: u8 = 0;
    pub const WHEN_LESS: u8 = 1;
    pub const WHEN_TIME: u8 = 4;
}

/// Comparator codes of the trigger sources.
pub const fn cmp_a(ch: u8) -> u8 {
    2 * ch - 2
}
pub const fn cmp_b(ch: u8) -> u8 {
    2 * ch - 1
}
pub const fn src_digital(k: u8) -> u8 {
    k + 32
}
pub const SRC_AC_LINE: u8 = 48;
pub const SRC_EXT: u8 = 49;

/// A level's comparator code: `trunc(v * 7500 / scale / g + 32768)`, clamped to 1..=0xfffe.
pub fn level_code(v_nv: i64, scale_nv: i64, g: f64) -> u32 {
    let x = trunc_i64(v_nv as f64 * COUNTS_PER_DIV as f64 / scale_nv as f64 / g + ZERO_CODE as f64);
    x.clamp(1, 0xfffe) as u32
}

/// Hysteresis in nV, computed in `f32` as the comparator tables are.
pub fn hysteresis_nv(noise: f32, scale_nv: i64) -> i64 {
    (noise * scale_nv as f32) as i64
}

/// A comparator's word: `upper | lower << 16`. `dir1` (the A side of a rising edge) puts the
/// level on top and the hysteresis below it; `dir0` the other way round.
pub fn level_word(v_nv: i64, dir1: bool, scale_nv: i64, g: f64, noise: f32) -> u32 {
    let h = hysteresis_nv(noise, scale_nv);
    let (upper, lower) = if dir1 { (v_nv, v_nv - h) } else { (v_nv + h, v_nv) };
    level_code(upper, scale_nv, g) | level_code(lower, scale_nv, g) << 16
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Levels {
    pub scale_nv: i64,
    pub gain: f64,
    pub noise: f32,
}

impl Levels {
    pub fn new(scale_nv: i64) -> Self {
        Self { scale_nv, gain: 1.0, noise: tpu::NOISE_NORMAL }
    }
}

/// Encoders of one engine's control word.
pub const fn source(a: u8, ea: u8, b: u8, eb: u8) -> u32 {
    (a as u32 & 0x3f) | (ea as u32 & 3) << 6 | (b as u32 & 0x3f) << 8 | (eb as u32 & 3) << 14
}
pub const fn pattern(p0: u8, p1: u8, p2: u8, p3: u8) -> u32 {
    (p0 as u32 & 7) << 16 | (p1 as u32 & 1) << 19 | (p2 as u32 & 7) << 20 | (p3 as u32 & 1) << 23
}
pub const fn when(w: u8) -> u32 {
    (w as u32 & 7) << 24
}

pub fn ticks(t_fs: u64) -> u64 {
    t_fs / tpu::TICK_FS
}

pub struct Tpu<'a, B: FpgaBus> {
    pub f: &'a mut Fpga<B>,
}

impl<'a, B: FpgaBus> Tpu<'a, B> {
    pub fn new(f: &'a mut Fpga<B>) -> Self {
        Self { f }
    }

    pub fn level(&mut self, ch: u8, b_side: bool, v_nv: i64, dir1: bool, l: &Levels) {
        let (ra, rb) = tpu::LEVEL[(ch - 1) as usize];
        self.f.wr(if b_side { rb } else { ra }, level_word(v_nv, dir1, l.scale_nv, l.gain, l.noise));
    }

    pub fn engine(&mut self, e: usize, ctrl: u32) {
        self.f.wr(tpu::ENGINE[e], ctrl);
    }

    /// t1 / t2 of an engine in ticks (48 bits each).
    pub fn times(&mut self, e: usize, t1: u64, t2: u64) {
        let base = tpu::ENGINE[e];
        self.f.wr(base + 4, t1 as u32);
        self.f.wr(base + 8, t2 as u32);
        self.f.wr(base + 0xc, ((t1 >> 32) as u32 & 0xffff) | ((t2 >> 32) as u32 & 0xffff) << 16);
    }

    pub fn mode(&mut self, mode: u8, bypass: bool, abr: u8) {
        self.f.wr(tpu::MODE, (mode as u32 & 0x1f) | (abr as u32 & 0x1f) << 6 | if bypass { tpu::MODE_BYPASS } else { 0 });
    }

    /// Pattern logic word `i`: two bits per channel (0 don't care, 2 high, 3 low), operator in
    /// bits 11:10 (AND 0, OR 1, NOR 2).
    pub fn logic(&mut self, i: usize, v: u32, op: u8) {
        self.f.wr(tpu::LOGIC[i], (v & 0x3ff) | (op as u32 & 3) << 10);
    }

    /// Trigger coupling of source channel `src` (1..4): DC 0, HF reject 1, LF reject 2, AC 3.
    pub fn coupling(&mut self, src: u8, code: u8) {
        self.f.rmw(tpu::IIR, |s| (s & 0xfffc_0000) | (code as u32 & 3) | ((src as u32 - 1) & 3) << 2 | 0x800 << 4);
        if code == 0 {
            self.f.clear_bits(tpu::MODE, tpu::MODE_BYPASS)
        } else {
            self.f.set_bits(tpu::MODE, tpu::MODE_BYPASS)
        }
    }

    /// Nth-edge re-arm timeout (6.4 ns ticks) and edge count.
    pub fn nth(&mut self, timeout_fs: u64, n: u32) {
        let t = timeout_fs / tpu::SLOW_TICK_FS;
        self.f.wr(tpu::R_TIMEOUT_LO, t as u32);
        self.f.wr(tpu::R_TIMEOUT_HI, (t >> 32) as u32);
        self.f.wr(tpu::ABR_COUNT, n);
    }

    pub fn holdoff(&mut self, t_fs: u64) {
        let t = (t_fs / tpu::SLOW_TICK_FS).max(1);
        self.f.wr(tpu::HOLDOFF_LO, t as u32);
        self.f.rmw(tpu::HOLDOFF_HI, |s| (s & !0x7_ffff) | 4 << 16 | ((t >> 32) as u32 & 0xffff));
    }

    pub fn force(&mut self) {
        self.f.pulse(tpu::MODE, tpu::MODE_FORCE);
    }

    pub fn video(&mut self, m: u32, line: u32, std: &VideoStd) {
        self.f.wr(tpu::VIDEO[0], (m & 3) | line << 2);
        let t1 = std.sync_ps / tpu::VIDEO_TICK_PS;
        let t2 = std.line_ps / tpu::VIDEO_TICK_PS;
        self.f.wr(tpu::VIDEO[1], (t1 as u32 & 0xffff) | (t2 as u32 & 0xffff) << 16);
        self.f.wr(tpu::VIDEO[2], (std.a & 0x7ff) | (std.lines & 0x7ff) << 11 | (std.c & 1) << 22 | (std.d & 1) << 23);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoStd {
    pub sync_ps: u64,
    pub line_ps: u64,
    pub a: u32,
    pub lines: u32,
    pub c: u32,
    pub d: u32,
}

impl VideoStd {
    pub const PAL: Self = Self { sync_ps: 4_700_000, line_ps: 59_300_000, a: 2, lines: 625, c: 0, d: 1 };
    pub const NTSC: Self = Self { sync_ps: 4_700_000, line_ps: 58_788_000, a: 5, lines: 525, c: 0, d: 1 };
}

/// The twelve trigger types with the parameters the board's protocol description covers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trigger {
    Edge { ch: u8, rising: bool, level_nv: i64 },
    /// Pulse wider than `t_fs`.
    Pulse { ch: u8, positive: bool, level_nv: i64, t_fs: u64 },
    /// Rising slope faster than `t_fs` between the two levels.
    Slope { ch: u8, high_nv: i64, low_nv: i64, t_fs: u64 },
    /// Positive runt: crosses `low` but not `high`.
    Runt { ch: u8, high_nv: i64, low_nv: i64 },
    /// Entering the window on a rising edge; with `t_fs` staying inside for that time.
    Window { ch: u8, high_nv: i64, low_nv: i64, t_fs: Option<u64> },
    /// No rising edge for `t_fs`.
    Timeout { ch: u8, level_nv: i64, t_fs: u64 },
    /// Rising edge on `a` followed by a falling edge on `b` later than `t_fs`.
    Delay { a: u8, b: u8, level_a_nv: i64, level_b_nv: i64, t_fs: u64 },
    /// Logic pattern (two bits per channel) ANDed with an edge on `edge_ch`.
    Pattern { logic: u32, edge_ch: u8 },
    /// Logic pattern held longer than `t_fs`.
    Duration { logic: u32, t_fs: u64 },
    /// Data `data` against rising clock `clk`.
    SetupHold { clk: u8, data: u8, setup_fs: u64, hold_fs: u64 },
    /// Nth edge after an idle of `idle_fs`.
    NthEdge { ch: u8, rising: bool, level_nv: i64, n: u32, idle_fs: u64 },
    Video { ch: u8, std: VideoStd, line: u32 },
}

/// Programs a trigger. `levels` holds the vertical scale of the source channels.
pub fn set_trigger<B: FpgaBus>(f: &mut Fpga<B>, t: &Trigger, levels: &Levels) {
    use tpu::{WHEN_GREATER, WHEN_LESS, WHEN_TIME};
    let mut p = Tpu::new(f);
    match *t {
        Trigger::Edge { ch, rising, level_nv } => {
            p.level(ch, false, level_nv, true, levels);
            p.level(ch, true, level_nv, false, levels);
            let (a, b) = (cmp_a(ch), cmp_b(ch));
            p.engine(0, if rising { source(a, 0, b, 1) | pattern(2, 1, 2, 1) } else { source(b, 1, a, 0) | pattern(2, 0, 2, 0) });
            p.mode(0, false, 0);
        }
        Trigger::Pulse { ch, positive, level_nv, t_fs } => {
            p.level(ch, false, level_nv, true, levels);
            p.level(ch, true, level_nv, false, levels);
            let (a, b) = (cmp_a(ch), cmp_b(ch));
            p.engine(0, if positive { source(b, 1, a, 0) | pattern(2, 0, 1, 0) } else { source(a, 0, b, 1) | pattern(2, 1, 1, 0) } | when(WHEN_GREATER));
            p.times(0, ticks(t_fs), 0);
            p.mode(0, false, 0);
        }
        Trigger::Slope { ch, high_nv, low_nv, t_fs } => {
            p.level(ch, false, high_nv, true, levels);
            p.level(ch, true, low_nv, true, levels);
            p.engine(0, source(cmp_a(ch), 0, cmp_b(ch), 0) | pattern(2, 1, 1, 0) | when(WHEN_LESS));
            p.times(0, 0, ticks(t_fs));
            p.mode(0, false, 0);
        }
        Trigger::Runt { ch, high_nv, low_nv } => {
            p.level(ch, false, high_nv, true, levels);
            p.level(ch, true, low_nv, false, levels);
            p.engine(0, source(cmp_a(ch), 0, cmp_b(ch), 0) | pattern(3, 0, 6, 0));
            p.mode(0, false, 0);
        }
        Trigger::Window { ch, high_nv, low_nv, t_fs } => {
            p.level(ch, false, high_nv, true, levels);
            p.level(ch, true, low_nv, false, levels);
            match t_fs {
                None => {
                    p.engine(0, source(cmp_a(ch), 0, cmp_b(ch), 0) | pattern(2, 1, 2, 1));
                    p.engine(1, source(cmp_b(ch), 0, cmp_a(ch), 0));
                }
                Some(t) => {
                    p.engine(0, source(cmp_a(ch), 0, cmp_b(ch), 0) | pattern(2, 0, 2, 0) | when(WHEN_TIME));
                    p.engine(1, source(cmp_b(ch), 0, cmp_a(ch), 0) | pattern(2, 1, 2, 1) | when(WHEN_TIME));
                    p.times(0, ticks(t), 0);
                }
            }
            p.mode(1, false, 0);
        }
        Trigger::Timeout { ch, level_nv, t_fs } => {
            p.level(ch, false, level_nv, true, levels);
            p.level(ch, true, level_nv, false, levels);
            p.engine(0, source(cmp_a(ch), 0, cmp_b(ch), 0) | pattern(2, 0, 2, 0) | when(WHEN_TIME));
            p.engine(1, source(cmp_b(ch), 0, cmp_a(ch), 0) | when(WHEN_TIME));
            p.times(0, ticks(t_fs), 0);
            p.mode(1, false, 0);
        }
        Trigger::Delay { a, b, level_a_nv, level_b_nv, t_fs } => {
            p.level(a, false, level_a_nv, true, levels);
            p.level(b, true, level_b_nv, false, levels);
            p.engine(0, source(cmp_b(b), 1, cmp_a(a), 0) | pattern(1, 0, 1, 0) | when(WHEN_GREATER));
            p.times(0, ticks(t_fs), 0);
            p.mode(0, false, 0);
            p.coupling(b, 0);
        }
        Trigger::Pattern { logic, edge_ch } => {
            p.logic(0, logic, 0);
            let a = cmp_a(edge_ch);
            p.engine(0, source(a, 0, a, 2) | pattern(2, 1, 0, 0));
            p.mode(0, true, 0);
        }
        Trigger::Duration { logic, t_fs } => {
            p.logic(0, logic, 0);
            p.engine(0, when(WHEN_GREATER));
            p.times(0, ticks(t_fs), 0);
        }
        Trigger::SetupHold { clk, data, setup_fs, hold_fs } => {
            p.engine(0, source(cmp_a(clk), 0, cmp_a(data), 0) | pattern(2, 1, 3, 0) | when(WHEN_LESS));
            p.times(0, 0, ticks(setup_fs));
            p.engine(1, source(cmp_b(data), 1, cmp_a(clk), 0) | pattern(2, 0, 6, 0) | when(WHEN_LESS));
            p.times(1, 0, ticks(hold_fs));
            p.mode(1, false, 0);
        }
        Trigger::NthEdge { ch, rising, level_nv, n, idle_fs } => {
            p.level(ch, false, level_nv, true, levels);
            p.level(ch, true, level_nv, false, levels);
            let (a, b) = (cmp_a(ch), cmp_b(ch));
            p.engine(0, if rising { source(a, 0, b, 0) | pattern(2, 1, 2, 1) } else { source(b, 1, a, 1) | pattern(2, 0, 2, 0) });
            p.nth(idle_fs, n);
            p.mode(3, false, 0x17);
        }
        Trigger::Video { ch, std, line } => {
            p.engine(0, source(cmp_a(ch), 0, cmp_a(ch), 0) | pattern(2, 0, 2, 0));
            p.engine(2, pattern(0, 0, 2, 0));
            p.video(1, line, &std);
            p.mode(14, false, 0);
        }
    }
}

// --- SCU: arm, wait, read-out ---------------------------------------------------------------------

pub mod scu {
    pub const CTRL: u32 = 0x4004;
    pub const MODE: u32 = 0x4008;
    pub const REC: u32 = 0x400c;
    pub const FIRST: u32 = 0x4010;
    pub const READ: u32 = 0x4014;
    pub const LAST: u32 = 0x4018;
    pub const AUTO: u32 = 0x4020;
    pub const STATUS: u32 = 0x4034;
    pub const SCAN: u32 = 0x4058;
    pub const AUTO_T1: u32 = 0x4060;
    pub const AUTO_T2: u32 = 0x4064;
    pub const R68: u32 = 0x4068;
    pub const R6C: u32 = 0x406c;
    pub const INFO: u32 = 0x4080;
    pub const INFO_DONE: u32 = 1 << 30;
    pub const STATUS_STOPPED: u32 = 1 << 13;
    pub const TX_LEN: u32 = 0x1100;
    pub const TX_START: u32 = 0x1108;
    pub const TX_WORDS: u32 = 0x11f0;
    pub const TX_EXTRA: u32 = 0x248;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Run = 0,
    Stop = 1,
    Td = 2,
    Wait = 3,
    Auto = 4,
}

/// 0x4034 → run state (bit 6 auto, 7 triggered, 5 run, 4 wait, in that priority).
pub fn decode_status(s: u32) -> RunState {
    if s & (1 << 6) != 0 {
        RunState::Auto
    } else if s & (1 << 7) != 0 {
        RunState::Td
    } else if s & (1 << 5) != 0 {
        RunState::Run
    } else if s & (1 << 4) != 0 {
        RunState::Wait
    } else {
        RunState::Stop
    }
}

/// Auto trigger with the times the time base asks for (`timebase_ps` per division).
pub fn set_auto<B: FpgaBus>(f: &mut Fpga<B>, on: bool, timebase_ps: u64, holdoff_ps: u64) {
    if on {
        f.set_bits(scu::AUTO, 1);
    } else {
        f.clear_bits(scu::AUTO, 1);
    }
    let t1 = (20 * timebase_ps).clamp(10_000_000_000_000, 500_000_000_000_000) / 4_000_000;
    let t2 = holdoff_ps.max((10 * timebase_ps).clamp(100_000_000_000_000, 250_000_000_000_000)) / 4_000_000;
    f.wr(scu::AUTO_T1, t1 as u32);
    f.wr(scu::AUTO_T2, t2 as u32);
}

fn set_stop<B: FpgaBus>(f: &mut Fpga<B>, on: bool) {
    f.rmw(scu::CTRL, |s| s & 0x7fff_fffe);
    let s = f.sh.get(scu::CTRL);
    if on {
        f.wr_once(scu::CTRL, s | 0x8000_0000);
    } else {
        f.wr(scu::CTRL, s);
    }
    f.rmw(scu::CTRL, |s| s & 0x7fff_fffb);
}

/// The 17-write stop sequence, then up to 10 ms for 0x4034 bit 13. Returns whether it stopped.
pub fn stop<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C) -> bool {
    set_stop(f, false);
    set_stop(f, true);
    f.rmw(scu::INFO, |s| s & 0x7fff_ffff);
    f.rmw(scu::INFO, |s| s | 0x8000_0000);
    f.rmw(scu::INFO, |s| s & 0x7fff_ffff);
    adc_spu::spu_reset(f);
    f.pulse3(areg::SPU_CTRL, 1 << 4);
    set_stop(f, false);
    poll(clock, 10_000_000, 1_000_000, || f.rd(scu::STATUS) & scu::STATUS_STOPPED != 0)
}

fn fsm_window<B: FpgaBus>(f: &mut Fpga<B>, first: u32, n: u32, rec_bits: u32) {
    f.clear_bits(scu::MODE, 1 << 17);
    f.clear_bits(scu::MODE, 1 << 22);
    f.wr(scu::R6C, 0);
    f.wr(scu::R68, 0);
    f.rmw(scu::REC, |s| (s & 0x89ff_ffff) | 0x3000_0000);
    f.wr(scu::FIRST, first);
    f.wr(scu::READ, first);
    f.wr(scu::LAST, first + n.max(1) - 1);
    f.clear_bits(scu::REC, 1 << 28);
    f.rmw(scu::REC, |s| s | rec_bits);
}

/// Arms one acquisition of `n` points from `first` (29 writes).
pub fn arm<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, first: u32, n: u32, chmask: u8) -> bool {
    let stopped = stop(f, clock);
    fsm_window(f, first, n, 0x2200_0000);
    f.rmw(scu::MODE, |s| (s & !0xf) | u32::from(chmask & 0xf));
    f.set_bits(scu::CTRL, 1);
    stopped
}

/// Fixed pass-through state of the read path (no zoom, no mask, full range).
pub const PASSTHROUGH: [(u32, u32); 11] =
    [(0x1170, 0x4000_0001), (0x1174, 0x4000_0001), (0x1130, 0x0001_0101), (0x1134, 0x0001_0101), (0x1154, 1), (0x1158, 0), (0x115c, 0xffff_ffff), (0x1154, 3), (0x1160, 0), (0x1164, 0xffff_ffff), (0x1184, 0x4000_0001)];

pub fn passthrough<B: FpgaBus>(f: &mut Fpga<B>) {
    for &(r, v) in &PASSTHROUGH[..10] {
        f.wr(r, v);
    }
}

pub fn roundup8(n: u32) -> u32 {
    (n + 7) & !7
}

/// The read-out window: `points` from `start`, then replay into the transmit path.
pub fn readout<B: FpgaBus, C: Clock>(f: &mut Fpga<B>, clock: &C, start: u32, count: u32, points: u32, chmask: u8) -> bool {
    f.set_bits(scu::MODE, 1 << 23);
    f.clear_bits(scu::MODE, 1 << 24);
    f.wr(scu::TX_LEN, points + scu::TX_EXTRA);
    f.wr(scu::TX_START, start);
    f.wr(scu::TX_WORDS, roundup8(points));
    f.set_bits(areg::FRAME_CTRL, 1 << 31);
    f.clear_bits(scu::REC, 1 << 25);
    let stopped = stop(f, clock);
    // play4: replay the record into the transmit path.
    f.clear_bits(scu::MODE, 1 << 17);
    f.clear_bits(scu::MODE, 1 << 22);
    f.wr(scu::R68, 0);
    f.wr(scu::R6C, 0);
    f.rmw(scu::REC, |s| (s & 0x89ff_ffff) | 0x3000_0000);
    f.wr(scu::FIRST, start);
    f.wr(scu::READ, start);
    f.wr(scu::LAST, start + count.max(1) - 1);
    f.clear_bits(scu::REC, 1 << 28);
    f.rmw(scu::REC, |s| (s & !(1 << 26)) | 0x6000_0000);
    f.rmw(scu::MODE, |s| (s & !0xf) | u32::from(chmask & 0xf));
    f.set_bits(scu::CTRL, 1);
    stopped
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameError;

/// The C2H stream (XDMA channel 0) the read-out lands in.
pub trait FrameSource {
    fn read_frame(&mut self, buf: &mut [u8]) -> Result<(), FrameError>;
}

/// Force after two ten-division sweeps, bounded for responsive auto triggering.
pub const fn adaptive_force_after_ns(timebase_ps: u64) -> u64 {
    let sweep_ns = timebase_ps / 100;
    let two_sweeps = sweep_ns.saturating_mul(2);
    if two_sweeps < 14_000_000 { 14_000_000 }
    else if two_sweeps > 30_000_000 { 30_000_000 }
    else { two_sweeps }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    pub ch_mask: u8,
    pub first: u32,
    pub points: u32,
    pub timeout_ns: u64,
    /// Force a trigger after this long (auto mode without an edge).
    pub force_after_ns: Option<u64>,
    /// Time between two looks at the hardware: how exact `Capture::trigger_ns` is.
    pub poll_ns: u64,
}

impl CaptureConfig {
    /// Easy on a core that only waits for a frame.
    pub const POLL_NS: u64 = 1_000_000;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureError {
    NoTrigger,
    Frame,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerSource {
    /// The condition the TPU is set to.
    Condition,
    /// None came in `force_after_ns`.
    Auto,
    /// The caller's `force`.
    External,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    pub count: u32,
    pub source: TriggerSource,
    /// The clock when the trigger was first seen, or forced: before the record was complete
    /// where the status showed it, and always before the read-out.
    pub trigger_ns: u64,
    pub ratio: u32,
    pub frame: Vec<u8>,
}

/// Arm, wait for the record, read it out and fetch the frame.
pub fn capture<B: FpgaBus, C: Clock, S: FrameSource>(f: &mut Fpga<B>, clock: &C, src: &mut S, cfg: &CaptureConfig) -> Result<Capture, CaptureError> {
    capture_with_force(f, clock, src, cfg, |ns| {
        clock.wait(ns);
        false
    })
}

/// `capture`, with a trigger from outside: until something triggered, `outside` waits the
/// nanoseconds between two looks, and returns `true` as soon as the scope is to trigger.
pub fn capture_with_force<B: FpgaBus, C: Clock, S: FrameSource>(
    f: &mut Fpga<B>,
    clock: &C,
    src: &mut S,
    cfg: &CaptureConfig,
    mut outside: impl FnMut(u64) -> bool,
) -> Result<Capture, CaptureError> {
    passthrough(f);
    arm(f, clock, cfg.first, cfg.points, cfg.ch_mask);
    let t0 = clock.now_ns();
    let mut trigger = None;
    // The status may still tell of the record before this one until it was seen waiting.
    let mut waited = false;
    loop {
        let done = f.rd(scu::INFO) & scu::INFO_DONE != 0;
        let now = clock.now_ns();
        if trigger.is_none() {
            match decode_status(f.rd(scu::STATUS)) {
                RunState::Td | RunState::Auto if waited => trigger = Some((TriggerSource::Condition, now)),
                RunState::Wait | RunState::Run => waited = true,
                _ => {}
            }
        }
        if done {
            trigger = trigger.or(Some((TriggerSource::Condition, now)));
            break;
        }
        // A triggered record gets the whole limit to complete.
        if now - trigger.map_or(t0, |(_, at)| at) >= cfg.timeout_ns {
            return Err(CaptureError::NoTrigger);
        }
        if trigger.is_none() {
            let source = if cfg.force_after_ns.is_some_and(|t| now - t0 >= t) {
                TriggerSource::Auto
            } else if outside(cfg.poll_ns) {
                TriggerSource::External
            } else {
                continue;
            };
            Tpu::new(f).force();
            trigger = Some((source, clock.now_ns()));
        }
        clock.wait(cfg.poll_ns);
    }
    let (source, trigger_ns) = trigger.ok_or(CaptureError::NoTrigger)?;
    let count = f.rd(scu::FIRST).wrapping_sub(f.rd(scu::READ)).wrapping_add(1);
    readout(f, clock, cfg.first, count, cfg.points, cfg.ch_mask);
    let ratio = ratio_for_mask(cfg.ch_mask);
    let mut frame = alloc::vec![0u8; (2 * ratio * roundup8(cfg.points)) as usize];
    src.read_frame(&mut frame).map_err(|_| CaptureError::Frame)?;
    f.clear_bits(areg::FRAME_CTRL, 1 << 31);
    Ok(Capture { count, source, trigger_ns, ratio, frame })
}

/// Splits a frame into per-channel sample words (index = channel 0..4, empty if not enabled).
pub fn unpack(frame: &[u8], ch_mask: u8, header_words: usize) -> [Vec<u16>; 4] {
    let words: Vec<u16> = frame.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).skip(header_words).collect();
    let mut out: [Vec<u16>; 4] = Default::default();
    let chans: Vec<usize> = (0..4).filter(|c| ch_mask & (1 << c) != 0).collect();
    match ratio_for_mask(ch_mask) {
        1 => {
            if let Some(&c) = chans.first() {
                out[c] = words;
            }
        }
        2 => {
            for pair in words.chunks_exact(2) {
                out[chans[0]].push(pair[0]);
                out[chans[1]].push(pair[1]);
            }
        }
        _ => {
            for quad in words.chunks_exact(4) {
                for (k, &w) in quad.iter().enumerate() {
                    if ch_mask & (1 << k) != 0 {
                        out[k].push(w);
                    }
                }
            }
        }
    }
    out
}

/// A sample word in nanovolts at `scale_nv` per division.
pub fn to_nv(word: u16, scale_nv: i64) -> i64 {
    (i64::from(word) - ZERO_CODE) * scale_nv / COUNTS_PER_DIV
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Sim, SimClock};

    const MV: i64 = 1_000_000;
    const V: i64 = 1_000_000_000;
    const NS: u64 = 1_000_000;
    const US: u64 = 1_000_000_000;

    #[test]
    fn adaptive_force_after_clamps_fast_and_slow_timebases() {
        for ps in [100_000_000, 500_000_000, 700_000_000] { assert_eq!(adaptive_force_after_ns(ps), 14_000_000); }
        assert_eq!(adaptive_force_after_ns(1_000_000_000), 20_000_000);
        for ps in [1_500_000_000, 5_000_000_000, 100_000_000_000] { assert_eq!(adaptive_force_after_ns(ps), 30_000_000); }
    }

    fn tpu_regs(t: &Trigger, scale_nv: i64) -> crate::bus::ShadowRegs {
        let sim = Sim::new();
        let mut f = Fpga::new(sim.fpga());
        set_trigger(&mut f, t, &Levels::new(scale_nv));
        f.sh
    }

    #[test]
    fn time_base_words() {
        assert_eq!([0x1, 0x3, 0x7, 0xf, 0].map(ratio_for_mask), [1, 2, 4, 4, 1]);
        assert_eq!(decimation(1_250_000_000, 1), [0x8001, 0, 1]);
        assert_eq!(decimation(625_000_000, 1), [0x8002, 0, 1]);
        assert_eq!(decimation(100_000_000, 4), [0x8002, 0, 1], "fast mode snaps non-power-of-two divider to power of two");
        assert_eq!(decimation(1_000_000_000, 4), [0x8001, 0, 1], "fast mode clamps above max_rate_hz to div=1");
        assert_eq!(decimation(156_250_000, 4), [0x8002, 0, 1]);
        assert_eq!(decimation(78_125_000, 4), [0x8004, 0, 1]);
        assert_eq!(decimation(62_500_000, 4), [0, 0, 1]);
        assert_eq!(decimation(1_000_000, 4), [0, 0, 62]);
        assert_eq!(pre_post(1000, 250, 4), (937, 63));
        let sim = Sim::new();
        let mut f = Fpga::new(sim.fpga());
        let clock = SimClock::default();
        set_segment(&mut f, 0, 1000);
        assert_eq!(&sim.st().writes[..], &[(0x10e4, 0), (0x10e0, 1000)], "MEMSEL then SEGMENT");
        let r = set_timebase(&mut f, &clock, &Timebase { ch_mask: 0x5, rate_hz: 625_000_000, depth: 1000, post_points: 500, k: 1 });
        assert_eq!(r, 2);
        assert_eq!((f.sh.get(0x10d0), f.sh.get(0x1080), f.sh.get(0x1084)), (0x8001, 0x00f0_00f0, 0x00f0_00f0));
        assert_eq!(&sim.st().adc_words[..], &[0x0154_3060, 0x0155_0000], "CH1+CH3 input mode");
        assert_eq!((f.sh.get(0x4050), f.sh.get(0x4054), f.sh.get(0x404c)), (500, 500, 5));
    }

    #[test]
    fn wpu_gain_and_lane_mapping() {
        assert_eq!(wpu_gain(1.0, None), WpuGain { adc_x2: false, gain: 1024, offset: 0 });
        assert_eq!(wpu_gain(3.0, None), WpuGain { adc_x2: true, gain: 1536, offset: (-16384i32) as u32 });
        assert_eq!(wpu_gain(1.0, Some((500 * MV, 500 * MV))).offset, 40268, "GND: offset code only");
        assert_eq!((lanes_of(0x1, 0), lanes_of(0x6, 1), lanes_of(0x6, 2), lanes_of(0xf, 3)), (0xf, 0b0101, 0b1010, 0b1000));
        let sim = Sim::new();
        let mut f = Fpga::new(sim.fpga());
        f.wr(0x105c, 0x5555_5555);
        set_channel_gain(&mut f, 0xf, 1, &wpu_gain(4.0, None));
        assert_eq!(f.sh.get(0x105c), 0x5555_5599, "CH2 fields 1,3 at x2");
        assert_eq!((f.sh.get(0x14d4), f.sh.get(0x14dc)), (2048, (-32768i32) as u32));
        // 3-channel unity gain preserves upper 16 bits and disabled CH4 gain field when seeded to 0x5555_5555.
        f.wr(0x105c, 0x5555_5555);
        for ch in 0..3 {
            set_channel_gain(&mut f, 0x7, ch, &wpu_gain(1.0, None));
        }
        assert_eq!(f.sh.get(0x105c), 0x5555_5555, "3-ch unity preserves CH4 & upper ADC_GAIN fields");
        set_invert(&mut f, 2, true);
        assert_eq!(f.sh.get(0x1004), 1 << 18);
    }

    #[test]
    fn levels_match_the_documented_words() {
        let l = Levels::new(500 * MV);
        assert_eq!(level_word(V, true, l.scale_nv, 1.0, l.noise), 0xb1ce_ba98);
        assert_eq!(level_word(V, false, l.scale_nv, 1.0, l.noise), 0xba98_c362);
        assert_eq!(level_code(-100 * V, 500 * MV, 1.0), 1, "clamped low");
        assert_eq!(level_code(100 * V, 500 * MV, 1.0), 0xfffe, "clamped high");
    }

    #[test]
    fn trigger_types_reproduce_the_documented_registers() {
        let s = 500 * MV;
        let r = tpu_regs(&Trigger::Edge { ch: 1, rising: true, level_nv: V }, s);
        assert_eq!((r.get(0x201c), r.get(0x2004), r.get(0x2008)), (0x00aa_4100, 0xb1ce_ba98, 0xba98_c362), "edge rising");
        assert_eq!(tpu_regs(&Trigger::Edge { ch: 1, rising: false, level_nv: V }, s).get(0x201c), 0x0022_0041, "edge falling");
        let r = tpu_regs(&Trigger::Pulse { ch: 1, positive: true, level_nv: 0, t_fs: 100 * NS }, s);
        assert_eq!((r.get(0x201c), r.get(0x2020)), (0x0012_0041, 62), "pulse +");
        assert_eq!(tpu_regs(&Trigger::Pulse { ch: 1, positive: false, level_nv: 0, t_fs: 100 * NS }, s).get(0x201c), 0x001a_4100, "pulse -");
        let r = tpu_regs(&Trigger::Slope { ch: 1, high_nv: V, low_nv: 200 * MV, t_fs: 20 * NS }, s);
        assert_eq!((r.get(0x201c), r.get(0x2024), r.get(0x2008)), (0x011a_0100, 12, 0x82ee_8bb8), "slope");
        let r = tpu_regs(&Trigger::Runt { ch: 1, high_nv: 2 * V, low_nv: 800 * MV }, s);
        assert_eq!((r.get(0x201c), r.get(0x2004), r.get(0x2008)), (0x0063_0100, 0xec66_f530, 0xaee0_b7aa), "runt");
        let r = tpu_regs(&Trigger::Window { ch: 1, high_nv: V, low_nv: -V, t_fs: None }, s);
        assert_eq!((r.get(0x201c), r.get(0x2034) & 0xffff, r.get(0x2008)), (0x00aa_0100, 0x0001, 0x4568_4e32), "window enter");
        let r = tpu_regs(&Trigger::Window { ch: 1, high_nv: V, low_nv: -V, t_fs: Some(US) }, s);
        assert_eq!((r.get(0x201c), r.get(0x2034), r.get(0x2020), r.get(0x205c)), (0x0422_0100, 0x04aa_0001, 625, 1), "window time");
        let r = tpu_regs(&Trigger::Timeout { ch: 1, level_nv: 0, t_fs: US }, s);
        assert_eq!((r.get(0x201c), r.get(0x2034), r.get(0x2020)), (0x0422_0100, 0x0400_0001, 0x271), "timeout");
        let r = tpu_regs(&Trigger::Delay { a: 1, b: 2, level_a_nv: 0, level_b_nv: 0, t_fs: 50 * NS }, s);
        assert_eq!((r.get(0x201c), r.get(0x2020), r.get(0x208c)), (0x0011_0043, 31, 0x8004), "delay");
        let r = tpu_regs(&Trigger::Pattern { logic: 0xe, edge_ch: 3 }, s);
        assert_eq!((r.get(0x2014), r.get(0x201c), r.get(0x205c)), (0xe, 0x000a_8404, 0x1000), "pattern");
        let r = tpu_regs(&Trigger::Duration { logic: 0xa, t_fs: US }, s);
        assert_eq!((r.get(0x2014), r.get(0x2020)), (0xa, 625), "duration");
        let r = tpu_regs(&Trigger::SetupHold { clk: 1, data: 2, setup_fs: 5 * NS, hold_fs: 2 * NS }, s);
        assert_eq!((r.get(0x201c), r.get(0x2024), r.get(0x2034), r.get(0x203c), r.get(0x205c)), (0x013a_0200, 3, 0x0162_0043, 1, 1), "setup/hold");
        let r = tpu_regs(&Trigger::NthEdge { ch: 1, rising: true, level_nv: 0, n: 3, idle_fs: US }, s);
        assert_eq!((r.get(0x201c), r.get(0x2070), r.get(0x2068), r.get(0x205c)), (0x00aa_0100, 3, 156, 0x5c3), "Nth rising");
        let r = tpu_regs(&Trigger::NthEdge { ch: 1, rising: false, level_nv: 0, n: 5, idle_fs: 2 * US }, s);
        assert_eq!((r.get(0x201c), r.get(0x2068)), (0x0022_4041, 312), "Nth falling");
        let r = tpu_regs(&Trigger::Video { ch: 1, std: VideoStd::PAL, line: 100 }, s);
        assert_eq!((r.get(0x204c), r.get(0x201c) >> 16 & 0xff, r.get(0x205c), r.get(0x21a8), r.get(0x21ac), r.get(0x21a4)), (0x0020_0000, 0x22, 14, 0x39e9_0497, 0x0093_8802, 0x191), "video PAL");
        let r = tpu_regs(&Trigger::Video { ch: 1, std: VideoStd::NTSC, line: 100 }, s);
        assert_eq!(r.get(0x21a8), 0x3969_0497, "video NTSC");
    }

    #[test]
    fn holdoff_force_auto_and_status() {
        let sim = Sim::new();
        let mut f = Fpga::new(sim.fpga());
        Tpu::new(&mut f).holdoff(8 * NS);
        assert_eq!((f.sh.get(0x2084), f.sh.get(0x2088)), (1, 0x0004_0000));
        Tpu::new(&mut f).force();
        assert_eq!(sim.st().writes.iter().filter(|w| w.0 == 0x205c).map(|w| w.1).collect::<Vec<_>>(), vec![0x20, 0]);
        set_auto(&mut f, true, 200_000_000, 0);
        assert_eq!((f.sh.get(0x4020), f.sh.get(0x4060), f.sh.get(0x4064)), (1, 0x0026_25a0, 0x017d_7840));
        assert_eq!([0x40, 0xc0, 0x80, 0x20, 0x10, 0x2000].map(decode_status), [RunState::Auto, RunState::Auto, RunState::Td, RunState::Run, RunState::Wait, RunState::Stop]);
    }

    #[test]
    fn stop_and_arm_write_the_documented_counts() {
        let sim = Sim::new();
        let clock = SimClock::default();
        let mut f = Fpga::new(sim.fpga());
        assert!(stop(&mut f, &clock));
        assert_eq!(sim.st().writes.len(), 17, "stop sequence");
        sim.st().writes.clear();
        arm(&mut f, &clock, 0, 1000, 0x3);
        let w = sim.st().writes.clone();
        assert_eq!(w.len(), 29, "arm");
        assert_eq!(&w[17..], &[(0x4008, 0), (0x4008, 0), (0x406c, 0), (0x4068, 0), (0x400c, 0x3000_0000), (0x4010, 0), (0x4014, 0), (0x4018, 999), (0x400c, 0x2000_0000), (0x400c, 0x2200_0000), (0x4008, 3), (0x4004, 1)]);
        assert!(w[..17].contains(&(0x4004, 0x8000_0000)), "set_stop(1) strobe");
    }

    #[test]
    fn unpack_layouts_and_volts() {
        let mk = |w: &[u16]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let f = mk(&[9, 9, 1, 2, 3, 4, 5, 6]);
        assert_eq!(unpack(&f, 0x2, 2)[1], vec![1, 2, 3, 4, 5, 6]);
        let u = unpack(&f, 0x9, 2);
        assert_eq!((u[0].clone(), u[3].clone()), (vec![1, 3, 5], vec![2, 4, 6]));
        let u = unpack(&mk(&[1, 2, 3, 4, 5, 6, 7, 8]), 0x7, 0);
        assert_eq!((u[0].clone(), u[2].clone(), u[3].clone()), (vec![1, 5], vec![3, 7], vec![]), "3 channels in 4 slots");
        assert_eq!(to_nv(32768 + 7500, 100 * MV), 100 * MV);
        assert_eq!(to_nv(32768 - 3750, 2 * V), -V);
    }

    #[test]
    fn capture_times_out_or_forces_without_trigger() {
        let sim = Sim::new();
        sim.st().trigger_after_polls = u32::MAX;
        let clock = SimClock::default();
        let mut f = Fpga::new(sim.fpga());
        let mut src = sim.c2h();
        let cfg = CaptureConfig { ch_mask: 1, first: 0, points: 64, timeout_ns: 50_000_000, force_after_ns: None, poll_ns: CaptureConfig::POLL_NS };
        assert_eq!(capture(&mut f, &clock, &mut src, &cfg), Err(CaptureError::NoTrigger));
        let cfg = CaptureConfig { force_after_ns: Some(10_000_000), ..cfg };
        let t0 = clock.now_ns();
        let c = capture(&mut f, &clock, &mut src, &cfg).unwrap();
        assert_eq!((c.source, c.count, c.frame.len()), (TriggerSource::Auto, 64, 128));
        assert!((t0 + 10_000_000..t0 + 12_000_000).contains(&c.trigger_ns), "when it was forced");
    }

    #[test]
    fn external_force_pulses_the_trigger_once_and_dates_the_frame() {
        let sim = Sim::new();
        sim.st().trigger_after_polls = u32::MAX;
        let clock = SimClock::default();
        let mut f = Fpga::new(sim.fpga());
        let mut src = sim.c2h();
        let cfg = CaptureConfig { ch_mask: 1, first: 0, points: 64, timeout_ns: 50_000_000, force_after_ns: Some(30_000_000), poll_ns: CaptureConfig::POLL_NS };
        let pulses = |sim: &Sim| sim.st().writes.iter().filter(|w| w.0 == tpu::MODE).map(|w| w.1 & tpu::MODE_FORCE).collect::<Vec<_>>();
        let (mut looks, mut fired) = (0, 0);
        let c = capture_with_force(&mut f, &clock, &mut src, &cfg, |ns| {
            clock.wait(ns);
            looks += 1;
            fired = clock.now_ns();
            looks == 20
        }).unwrap();
        assert_eq!((c.source, c.trigger_ns, looks), (TriggerSource::External, fired, 20), "asked no more once it fired");
        assert_eq!(pulses(&sim), [tpu::MODE_FORCE, 0]);
        assert!(clock.now_ns() - fired <= 2 * cfg.poll_ns, "the record followed at once");

        // Late in the wait the record still gets its time, and an edge of its own comes first.
        let end = clock.now_ns() + cfg.timeout_ns;
        let late = CaptureConfig { force_after_ns: None, ..cfg };
        let c = capture_with_force(&mut f, &clock, &mut src, &late, |ns| {
            clock.wait(ns);
            clock.now_ns() + cfg.poll_ns >= end
        }).unwrap();
        assert_eq!(c.source, TriggerSource::External);
        sim.st().trigger_after_polls = 3;
        sim.st().writes.clear();
        let t0 = clock.now_ns();
        let c = capture_with_force(&mut f, &clock, &mut src, &cfg, |ns| {
            clock.wait(ns);
            false
        }).unwrap();
        assert_eq!((c.source, pulses(&sim).len()), (TriggerSource::Condition, 0));
        assert_eq!((c.trigger_ns - t0) / cfg.poll_ns, 3, "dated at the look that saw it");
    }
}
