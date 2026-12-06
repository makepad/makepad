//! The ADC sample clock: a TI LMX2582 synthesizer on a write-only 3-wire bus.
//!
//! Lines: LE GPIO0_A6, SCLK GPIO0_A3, SDIO GPIO0_A2. One 24-bit word per register,
//! `[R/W=0 | addr(7)] [data 15..8] [data 7..0]`, MSB first, data taken on the rising SCLK edge,
//! LE low during the word and pulsed high after it. The board programs 46 words, highest register
//! first, R0 last (FCAL_EN = 1 starts the VCO calibration), 50 ms apart.
//!
//! The stock table gives 1.25 GHz from a 100 MHz OSCin: reference path bypassed (f_PD = 100 MHz),
//! N prescaler /2, PLL_N = 25, so f_VCO = 5 GHz, and channel divider /4 to output B.
//! [`table_for`] derives tables for other frequencies by changing only the frequency fields
//! (TI SNAS680E: PLL_N R38[12:1], PLL_NUM R44/R45, PLL_DEN R40/R41, the channel divider R35/R36,
//! VTUNE_ADJ R30[7:6]); `table_for(1.25 GHz)` reproduces the stock table exactly.
//!
//! There is no read-back. Lock shows only indirectly, through the FPGA's ADC clock counter 0x1210
//! (62494..=62506 at 1.25 GHz), once the ADC lanes are aligned.

use crate::bus::{pins, GpioBus, Pin};
use makepad_os_core::drv::Clock;

/// The stock 1.25 GHz table, highest register first.
pub const PLL_TABLE: [(u8, u16); 46] = [
    (70, 0x0000), (69, 0x0000), (68, 0x0089), (64, 0x0077), (62, 0x0000), (61, 0x0001), (59, 0x0000), (48, 0x03fc), (47, 0x00df), (46, 0x0f63),
    (45, 0x0000), (44, 0x0000), (43, 0x0000), (42, 0x0000), (41, 0x0004), (40, 0x0000), (39, 0x8204), (38, 0x0032), (37, 0x4000), (36, 0x0c21),
    (35, 0x029b), (34, 0xc3ea), (33, 0x2a0a), (32, 0x210a), (31, 0x0601), (30, 0x0034), (29, 0x0084), (28, 0x2924), (25, 0x0000), (24, 0x0509),
    (23, 0x8842), (22, 0x2300), (20, 0x012c), (19, 0x0965), (14, 0x0420), (13, 0x4000), (12, 0x7001), (11, 0x0018), (10, 0x10d8), (9, 0x0302),
    (8, 0x1084), (7, 0x28b2), (4, 0x1943), (2, 0x0500), (1, 0x0808), (0, 0x221c),
];

pub const STOCK_FREQ_HZ: u64 = 1_250_000_000;
pub const ADC_CLK_REG: u32 = 0x1210;
pub const ADC_CLK_MIN: u32 = 62_494;
pub const ADC_CLK_MAX: u32 = 62_506;
pub const WORD_GAP_NS: u64 = 50_000_000;

/// f_OSC x PLL_N_PRE: the VCO moves 200 MHz per unit of N.
const N_STEP_HZ: u64 = 200_000_000;
const VCO_MIN_HZ: u64 = 3_550_000_000;
const VCO_MAX_HZ: u64 = 7_100_000_000;
/// The stock table runs /4 at 5 GHz, above rev. E's /4 limit; admitted up to exactly that.
const CHDIV4_VCO_MAX_HZ: u64 = 5_000_000_000;
const VTUNE_ADJ_FROM_HZ: u64 = 6_500_000_000;
/// Minimum PLL_N for the third-order modulator (SNAS680E Table 7-2).
const PLL_N_MIN: u64 = 18;

/// The 24-bit bus word of one register write.
pub const fn word(addr: u8, data: u16) -> u32 {
    ((addr as u32 & 0x7f) << 16) | data as u32
}

pub fn check_adc_clock(count: u32) -> bool {
    (ADC_CLK_MIN..=ADC_CLK_MAX).contains(&count)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PllError {
    /// Outside 888 MHz ..= 3.55 GHz (dividers 2, 3, 4; other dividers / VCO-direct are not tabled).
    OutOfRange,
    /// No divider puts the VCO in its range with PLL_N >= 18.
    NoDivider,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PllSolution {
    pub chdiv: u8,
    pub vco_hz: u64,
    pub n: u16,
    pub num: u32,
    pub den: u32,
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Picks the divider and N/NUM/DEN for `freq_hz`: integer-N first, then the VCO closest to the
/// proven 5 GHz, then the smaller divider.
pub fn solve(freq_hz: u64) -> Result<PllSolution, PllError> {
    if !(888_000_000..=3_550_000_000).contains(&freq_hz) {
        return Err(PllError::OutOfRange);
    }
    let mut best: Option<(bool, u64, u8, PllSolution)> = None;
    for chdiv in [2u8, 3, 4] {
        let vco = freq_hz * u64::from(chdiv);
        let vco_max = if chdiv == 4 { CHDIV4_VCO_MAX_HZ } else { VCO_MAX_HZ };
        if !(VCO_MIN_HZ..=vco_max).contains(&vco) {
            continue;
        }
        let n = vco / N_STEP_HZ;
        let rem = vco % N_STEP_HZ;
        if n < PLL_N_MIN {
            continue;
        }
        let (mut num, mut den) = if rem == 0 { (0, 4) } else { let g = gcd(rem, N_STEP_HZ); (rem / g, N_STEP_HZ / g) };
        if 4 % den == 0 {
            num *= 4 / den;
            den = 4;
        }
        let sol = PllSolution { chdiv, vco_hz: vco, n: n as u16, num: num as u32, den: den as u32 };
        let key = (rem != 0, vco.abs_diff(5_000_000_000), chdiv);
        if best.map_or(true, |b| key < (b.0, b.1, b.2)) {
            best = Some((key.0, key.1, key.2, sol));
        }
    }
    best.map(|b| b.3).ok_or(PllError::NoDivider)
}

fn set(table: &mut [(u8, u16); 46], addr: u8, f: impl FnOnce(u16) -> u16) {
    let e = table.iter_mut().find(|e| e.0 == addr).expect("register in table");
    e.1 = f(e.1);
}

/// The full 46-word table for `freq_hz` (only the frequency fields differ from [`PLL_TABLE`]).
pub fn table_for(freq_hz: u64) -> Result<[(u8, u16); 46], PllError> {
    let s = solve(freq_hz)?;
    let mut t = PLL_TABLE;
    set(&mut t, 38, |v| (v & !0x1ffe) | (s.n << 1));
    set(&mut t, 44, |_| (s.num >> 16) as u16);
    set(&mut t, 45, |_| s.num as u16);
    set(&mut t, 40, |_| (s.den >> 16) as u16);
    set(&mut t, 41, |_| s.den as u16);
    // R35: SEG1 [2] (0 = /2, 1 = /3), SEG1_EN [1], SEG2_EN [7], SEG3_EN [8], SEG2 [12:9] (1 = /2).
    // R36: SEG_SEL [6:4] (1 = seg 1, 2 = seg 1+2), SEG3 [3:0].
    let (seg1_div3, seg2_en, seg_sel) = match s.chdiv {
        2 => (false, false, 1),
        3 => (true, false, 1),
        _ => (false, true, 2),
    };
    set(&mut t, 35, |v| {
        let mut v = v & !((1 << 2) | (1 << 1) | (1 << 7) | (1 << 8));
        v |= 1 << 1;
        if seg1_div3 {
            v |= 1 << 2;
        }
        if seg2_en {
            v = (v & !(0xf << 9)) | (1 << 9) | (1 << 7);
        }
        v
    });
    set(&mut t, 36, |v| (v & !0x70) | (seg_sel << 4));
    let vtune = if s.vco_hz >= VTUNE_ADJ_FROM_HZ { 3 } else { 0 };
    set(&mut t, 30, |v| (v & !0xc0) | (vtune << 6));
    Ok(t)
}

/// The 3-wire bus, bit-banged.
#[derive(Clone, Copy, Debug)]
pub struct ThreeWire {
    pub le: Pin,
    pub sclk: Pin,
    pub sdio: Pin,
    pub half_period_ns: u64,
}

impl ThreeWire {
    pub const DHO900: Self = Self { le: pins::PLL_LE, sclk: pins::PLL_SCLK, sdio: pins::PLL_SDIO, half_period_ns: 1_000 };

    pub fn write_word<G: GpioBus, C: Clock>(&self, gpio: &mut G, clock: &C, w: u32) {
        gpio.set(self.le, false);
        gpio.set(self.sclk, false);
        for i in (0..24).rev() {
            gpio.set(self.sdio, (w >> i) & 1 != 0);
            clock.wait(self.half_period_ns);
            gpio.set(self.sclk, true);
            clock.wait(self.half_period_ns);
            gpio.set(self.sclk, false);
        }
        clock.wait(self.half_period_ns);
        gpio.set(self.le, true);
        clock.wait(self.half_period_ns);
        gpio.set(self.le, false);
    }

    /// Writes a whole table in its order, `gap_ns` after each word.
    pub fn program<G: GpioBus, C: Clock>(&self, gpio: &mut G, clock: &C, table: &[(u8, u16)], gap_ns: u64) {
        for &(addr, data) in table {
            self.write_word(gpio, clock, word(addr, data));
            clock.wait(gap_ns);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Sim, SimClock};

    fn changed(t: &[(u8, u16); 46]) -> Vec<(u8, u16)> {
        t.iter().zip(PLL_TABLE.iter()).filter(|(a, b)| a != b).map(|(a, _)| *a).collect()
    }

    #[test]
    fn stock_frequency_reproduces_the_table_byte_for_byte() {
        assert_eq!(table_for(STOCK_FREQ_HZ).unwrap(), PLL_TABLE);
        assert_eq!(solve(STOCK_FREQ_HZ).unwrap(), PllSolution { chdiv: 4, vco_hz: 5_000_000_000, n: 25, num: 0, den: 4 });
    }

    #[test]
    fn other_frequencies_change_only_their_frequency_words() {
        // (freq, changed words) as derived from SNAS680E for f_PD = 100 MHz.
        let cases: [(u64, &[(u8, u16)]); 5] = [
            (1_375_000_000, &[(45, 0x0005), (41, 0x0008), (38, 0x0028), (36, 0x0c11), (35, 0x021f)]),
            (1_500_000_000, &[(45, 0x0002), (38, 0x002c), (36, 0x0c11), (35, 0x021f)]),
            (1_625_000_000, &[(45, 0x0003), (41, 0x0008), (38, 0x0030), (36, 0x0c11), (35, 0x021f)]),
            (1_750_000_000, &[(45, 0x0001), (38, 0x0034), (36, 0x0c11), (35, 0x021f)]),
            (2_000_000_000, &[(38, 0x0028), (36, 0x0c11), (35, 0x021b)]),
        ];
        for (f, want) in cases {
            assert_eq!(changed(&table_for(f).unwrap()), want.to_vec(), "{f} Hz");
            assert_eq!(table_for(f).unwrap()[45], (0, 0x221c), "{f} Hz still ends with R0 (FCAL)");
        }
        assert_eq!(solve(2_000_000_000).unwrap().chdiv, 2, "tie at 1 GHz from 5 GHz goes to the smaller divider");
        assert_eq!(table_for(100_000_000), Err(PllError::OutOfRange));
        assert_eq!(table_for(4_000_000_000), Err(PllError::OutOfRange));
    }

    #[test]
    fn three_wire_bus_sends_46_words_msb_first_with_le_pulses() {
        let sim = Sim::new();
        let mut gpio = sim.gpio();
        ThreeWire::DHO900.program(&mut gpio, &SimClock::default(), &PLL_TABLE, WORD_GAP_NS);
        let words = sim.st().pll_words.clone();
        assert_eq!(words.len(), 46);
        assert_eq!(words[0], 0x46_0000, "R70 first");
        assert_eq!(words[17], 0x26_0032, "R38 = PLL_N 25");
        assert_eq!(*words.last().unwrap(), 0x00_221c, "R0 last");
        assert!(check_adc_clock(62_500) && !check_adc_clock(62_493) && !check_adc_clock(62_507) && !check_adc_clock(0));
    }
}
