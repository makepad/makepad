//! The four analog front ends (RT1642), one per channel, on a bit-banged SPI bus.
//!
//! Bus: SCLK GPIO2_B3, MOSI GPIO2_B2, MISO GPIO2_B1, chip selects CH1..CH4 = GPIO2_B4, A2, A5, A4
//! (idle high). SPI mode 0, MSB first, 5 us half period. A write is 3 bytes under one chip select:
//! 8-bit register, 16-bit value. A read sends `reg | 0x80` and clocks 16 bits in; only register 0
//! carries data (the efuse bit being read).
//!
//! The registers are not read back, so every setter changes a per-channel shadow and writes the
//! whole shadow word. Several setters keep bits from earlier calls, so the shadows live as long as
//! the hardware state does. The init sequence (24-word table, start registers, efuse trim read,
//! trim load) and every primitive follow the board's protocol description; the meaning of most
//! bits is not public, so only these documented values are ever written.
//!
//! The per-channel offset DAC range ("gear") is a GPIO per channel: GPIO4_D1/D2/D5/D6.

use crate::bus::{pins, GpioBus, Pin};
use makepad_os_core::drv::Clock;

/// Written to every channel first, in this order.
pub const INIT_TABLE: [(u8, u16); 24] = [
    (0x20, 0x0008), (0x21, 0x0a91), (0x22, 0x5a00), (0x23, 0x1000), (0x24, 0x0000), (0x25, 0x0000),
    (0x26, 0x3200), (0x27, 0x0044), (0x28, 0x0000), (0x29, 0x0282), (0x2a, 0x3c40), (0x2b, 0x4c00),
    (0x2c, 0x000c), (0x2d, 0x0000), (0x2e, 0x1ff9), (0x2f, 0x5980), (0x30, 0x0000), (0x31, 0x0000),
    (0x32, 0xc000), (0x33, 0x0088), (0x34, 0x0009), (0x35, 0x0000), (0x36, 0x0000), (0x37, 0xc000),
];

/// The factory trim words read from each chip's efuse.
pub const EFUSE_WORDS: [u8; 6] = [0x57, 0x60, 0x61, 0x62, 0x63, 0x64];

/// The efuse index of a trim word (0x0f..=0x14); index 0x14 has 5 bits, the others 16.
pub const fn efuse_index(a: u8) -> u8 {
    let a = a as u16;
    (((((a & 0xf0) + 0x1c0) >> 1) & 0xf8) | (a & 0xf)) as u8
}

#[derive(Clone, Copy, Debug)]
pub struct AfePins {
    pub sclk: Pin,
    pub mosi: Pin,
    pub miso: Pin,
    pub cs: [Pin; 4],
    pub half_period_ns: u64,
}

impl AfePins {
    pub const DHO900: Self = Self { sclk: pins::AFE_SCLK, mosi: pins::AFE_MOSI, miso: pins::AFE_MISO, cs: pins::AFE_CS, half_period_ns: 5_000 };
}

/// The bit-banged bus plus the gear lines.
pub struct AfeBus<'a, G: GpioBus, C: Clock> {
    pub gpio: &'a mut G,
    pub clock: &'a C,
    pub pins: AfePins,
}

impl<'a, G: GpioBus, C: Clock> AfeBus<'a, G, C> {
    pub fn new(gpio: &'a mut G, clock: &'a C) -> Self {
        Self { gpio, clock, pins: AfePins::DHO900 }
    }

    fn clock_bit(&mut self, out: bool) -> bool {
        let h = self.pins.half_period_ns;
        self.gpio.set(self.pins.mosi, out);
        self.clock.wait(h);
        self.gpio.set(self.pins.sclk, true);
        let inb = self.gpio.get(self.pins.miso);
        self.clock.wait(h);
        self.gpio.set(self.pins.sclk, false);
        inb
    }

    fn select(&mut self, ch: usize, on: bool) {
        self.gpio.set(self.pins.sclk, false);
        self.gpio.set(self.pins.cs[ch], !on);
        self.clock.wait(self.pins.half_period_ns);
    }

    pub fn write(&mut self, ch: usize, reg: u8, val: u16) {
        self.select(ch, true);
        let w = (u32::from(reg) << 16) | u32::from(val);
        for i in (0..24).rev() {
            self.clock_bit((w >> i) & 1 != 0);
        }
        self.select(ch, false);
    }

    pub fn read(&mut self, ch: usize, reg: u8) -> u16 {
        self.select(ch, true);
        let cmd = reg | 0x80;
        for i in (0..8).rev() {
            self.clock_bit((cmd >> i) & 1 != 0);
        }
        let mut v = 0u16;
        for _ in 0..16 {
            v = (v << 1) | self.clock_bit(false) as u16;
        }
        self.select(ch, false);
        v
    }

    /// The offset DAC range line of a channel (gear 1 = high, the normal setting).
    pub fn set_gear(&mut self, ch: usize, high: bool) {
        self.gpio.set(pins::DAC_GEAR[ch], high);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coupling {
    Dc,
    Ac,
    /// Done in the FPGA (digital gain 0); the AFE keeps its DC/AC state.
    Gnd,
}

/// One row of the vertical calibration table (`cal_vertical.hex`) for a V/div step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerticalRecord {
    pub ig: u8,
    pub vga: u8,
    pub att: u8,
    pub sga: u8,
    pub sgar: u8,
    pub mux: u8,
    pub muxr: u8,
    /// Offset DAC code of 0 V.
    pub zero: u16,
    /// Digital gain applied by the FPGA read path.
    pub dgain: f64,
}

/// Bandwidth-limit codes of the calibration set-up and their filter triples (a, b, c).
pub fn bandwidth_filter(code: u32) -> (u16, u16, u16) {
    match code {
        2 => (0, 0, 5),   // 20 MHz
        6 => (1, 0, 23),  // 100 MHz
        7 => (2, 0, 23),  // 125 MHz
        10 => (3, 3, 63), // 250 MHz / full
        _ => (0, 0, 23),  // 70 MHz and others
    }
}

/// Shadow state of the four chips.
#[derive(Clone, Debug)]
pub struct Rt1642 {
    pub regs: [[u16; 0x40]; 4],
    pub efuse: [[u16; 6]; 4],
    pub ig: [u8; 4],
}

impl Default for Rt1642 {
    fn default() -> Self {
        Self::new()
    }
}

impl Rt1642 {
    pub fn new() -> Self {
        let mut r = [0u16; 0x40];
        for &(reg, v) in &INIT_TABLE {
            r[reg as usize] = v;
        }
        r[0x06] = 0x1d00;
        r[0x07] = 0x8440;
        Self { regs: [r; 4], efuse: [[0; 6]; 4], ig: [0; 4] }
    }

    fn w<G: GpioBus, C: Clock>(&self, bus: &mut AfeBus<G, C>, ch: usize, reg: u8) {
        bus.write(ch, reg, self.regs[ch][reg as usize]);
    }

    fn put<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, reg: u8, v: u16) {
        self.regs[ch][reg as usize] = v;
        self.w(bus, ch, reg);
    }

    /// Sets bits `hi..=lo` of a shadow to `v` (no write).
    fn field(&mut self, ch: usize, reg: u8, hi: u32, lo: u32, v: u16) {
        let mask = (((1u32 << (hi - lo + 1)) - 1) << lo) as u16;
        let r = &mut self.regs[ch][reg as usize];
        *r = (*r & !mask) | ((v << lo) & mask);
    }

    fn fput<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, reg: u8, hi: u32, lo: u32, v: u16) {
        self.field(ch, reg, hi, lo, v);
        self.w(bus, ch, reg);
    }

    /// Full init of one channel; returns its efuse trim words (0x57, 0x60..0x64).
    pub fn init_channel<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize) -> [u16; 6] {
        // 1. The 24-word table.
        for &(reg, v) in &INIT_TABLE {
            self.put(bus, ch, reg, v);
        }
        // 2. Start registers.
        self.put(bus, ch, 0x06, 0x1d00);
        self.put(bus, ch, 0x07, 0x8440);
        let r27 = self.regs[ch][0x27] | 0x8080;
        self.put(bus, ch, 0x27, r27);
        self.put(bus, ch, 0x28, 0x8000);
        let r2b = self.regs[ch][0x2b] | 0x300;
        self.put(bus, ch, 0x2b, r2b);

        // 3. Efuse read, bit by bit; every change of r2a/r2b goes to the chip at once.
        for (w, &a) in EFUSE_WORDS.iter().enumerate() {
            let idx = efuse_index(a);
            let r = self.regs[ch][0x2b] | 0x100;
            self.put(bus, ch, 0x2b, r);
            let r = self.regs[ch][0x2b] | 0x200;
            self.put(bus, ch, 0x2b, r);
            let r = self.regs[ch][0x2a] & !0x200;
            self.put(bus, ch, 0x2a, r);
            self.fput(bus, ch, 0x2b, 6, 4, u16::from(a.wrapping_add(1) & 7));
            let bits = if idx == 0x14 { 5 } else { 16 };
            let mut val = 0u16;
            for i in 0..bits {
                if idx == 0x14 {
                    self.fput(bus, ch, 0x2a, 2, 0, i);
                } else {
                    self.fput(bus, ch, 0x2b, 3, 0, i);
                }
                let r = self.regs[ch][0x2b] & !0x1000;
                self.put(bus, ch, 0x2b, r);
                let r = self.regs[ch][0x2a] & !0x200;
                self.put(bus, ch, 0x2a, r);
                val |= (bus.read(ch, 0) & 1) << i;
            }
            self.efuse[ch][w] = val;
            let r = self.regs[ch][0x2b] & !0x100;
            self.put(bus, ch, 0x2b, r);
            let r = self.regs[ch][0x2b] & !0x200;
            self.put(bus, ch, 0x2b, r);
        }

        // 4. Trim load.
        let e = self.efuse[ch];
        let r = self.regs[ch][0x2b] & !0x300;
        self.put(bus, ch, 0x2b, r);
        self.put(bus, ch, 0x2f, e[0] | 0xc);
        self.put(bus, ch, 0x30, e[1] & !0x70);
        self.put(bus, ch, 0x31, e[2]);
        self.put(bus, ch, 0x32, 0x8000 | (e[3] & 0x3fff));
        self.put(bus, ch, 0x33, e[4]);
        self.put(bus, ch, 0x34, e[5]);
        e
    }

    // --- primitives -------------------------------------------------------------------------

    pub fn hz_enable<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, en: bool) {
        let hiz = self.regs[ch][0x07] & 0x4000 != 0;
        match (en, hiz) {
            (true, true) => {
                self.fput(bus, ch, 0x23, 13, 11, 5);
                let r = self.regs[ch][0x29] & !0x300;
                self.put(bus, ch, 0x29, r);
                let r = self.regs[ch][0x2a] & 0x0fff;
                self.put(bus, ch, 0x2a, r);
            }
            (true, false) => {
                self.fput(bus, ch, 0x23, 13, 11, 2);
                self.fput(bus, ch, 0x29, 9, 8, 2);
                let r = 0x2000 | (self.regs[ch][0x2a] & 0xfff);
                self.put(bus, ch, 0x2a, r);
            }
            (false, _) => {
                let r = self.regs[ch][0x23] & !0x3800;
                self.put(bus, ch, 0x23, r);
                let r = self.regs[ch][0x29] | 0x300;
                self.put(bus, ch, 0x29, r);
                let r = self.regs[ch][0x2a] | 0xc000;
                self.put(bus, ch, 0x2a, r);
            }
        }
    }

    pub fn hz_input_gain<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, g: u8) {
        if g == 0 {
            self.fput(bus, ch, 0x07, 14, 13, 2);
            self.fput(bus, ch, 0x23, 13, 11, 5);
            return;
        }
        self.fput(bus, ch, 0x07, 14, 13, 0);
        if g == 1 {
            let r = (self.regs[ch][0x20] & 0x1ff8) | 0xa000;
            self.regs[ch][0x20] = r;
        } else {
            self.field(ch, 0x20, 2, 0, if g == 2 { 4 } else { 6 });
        }
        self.field(ch, 0x23, 13, 11, 2);
        self.w(bus, ch, 0x20);
        self.w(bus, ch, 0x23);
    }

    pub fn hz_vga_gain<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u8) {
        match v {
            0 | 1 => {
                self.fput(bus, ch, 0x07, 14, 13, 2);
                self.field(ch, 0x29, 9, 8, u16::from(v));
            }
            2 => {
                self.fput(bus, ch, 0x07, 14, 13, 0);
                self.field(ch, 0x29, 9, 8, 2);
            }
            _ => self.regs[ch][0x29] |= 0x300,
        }
        self.w(bus, ch, 0x29);
    }

    pub fn hz_att_gain<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u8) {
        self.fput(bus, ch, 0x29, 7, 6, u16::from(v));
    }

    pub fn hz_sga_gain<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u8) {
        self.fput(bus, ch, 0x07, 14, 13, if v >= 2 { 0 } else { 2 });
        self.fput(bus, ch, 0x2a, 13, 12, u16::from(v));
    }

    pub fn hz_sgar_gain<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u8) {
        self.fput(bus, ch, 0x2a, 15, 14, u16::from(v));
    }

    pub fn mux<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u8) {
        self.fput(bus, ch, 0x2e, 13, 11, u16::from(v));
    }

    pub fn muxr<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u8) {
        self.fput(bus, ch, 0x2e, 15, 14, u16::from(v));
    }

    pub fn hz_output<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, which: u8, en: bool) {
        self.fput(bus, ch, 0x2b, 10 + u32::from(which), 10 + u32::from(which), en as u16);
    }

    pub fn coupling_dc<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, dc: bool) {
        self.fput(bus, ch, 0x07, 15, 15, dc as u16);
    }

    /// The offset DAC inside the AFE (register 0x28).
    pub fn set_dac<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, code: u16) {
        self.put(bus, ch, 0x28, code);
    }

    pub fn hz_filter<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, a: u16, b: u16, c: u16) {
        let r = (self.regs[ch][0x2e] & 0xf900) | ((a & 3) << 6) | ((b & 3) << 9) | (c & 0x3f);
        self.put(bus, ch, 0x2e, r);
    }

    pub fn cal_zero_first<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, mode_hiz: bool, a: u16, b: u16) {
        let reg = if mode_hiz { 0x23 } else { 0x26 };
        let r = (self.regs[ch][reg as usize] & 0xf800) | ((a & 1) << 10) | (b & 0x3ff);
        self.put(bus, ch, reg, r);
    }

    pub fn cal_zero_vga_hiz<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, v: u16, sel: u8) {
        if sel == 1 {
            self.fput(bus, ch, 0x35, 8, 0, v);
        } else {
            self.regs[ch][0x29] = (self.regs[ch][0x29] & 0x3ff) | ((v << 7) & 0xfc00);
            self.field(ch, 0x35, 11, 9, v & 7);
            self.w(bus, ch, 0x29);
            self.w(bus, ch, 0x35);
        }
    }

    pub fn cal_zero_sga<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, a: u16, b: u16) {
        let r = (self.regs[ch][0x27] & 0x8080) | ((a & 0x7f) << 8) | (b & 0x7f);
        self.put(bus, ch, 0x27, r);
    }

    pub fn cal_zero_mux<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, a: u16, b: u16) {
        let r = (self.regs[ch][0x06] & 0x8080) | ((b & 0x7f) << 8) | (a & 0x7f);
        self.put(bus, ch, 0x06, r);
    }

    pub fn cal_bw<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, sel: u8, v: u16) {
        let (reg, hi, lo) = match sel {
            0 => (0x22, 7, 0),
            1 => (0x22, 15, 8),
            2 => (0x2f, 6, 5),
            3 => (0x2a, 11, 10),
            4 => (0x20, 2, 0),
            5 => (0x37, 15, 12),
            6 => (0x20, 6, 4),
            7 => (0x21, 11, 7),
            8 => (0x21, 6, 0),
            9 => (0x21, 15, 12),
            10 => (0x24, 9, 0),
            _ => (0x25, 9, 0),
        };
        self.fput(bus, ch, reg, hi, lo, v);
    }

    // --- settings ---------------------------------------------------------------------------

    /// V/div: gains and paths from the calibration record, gear high, zero and bandwidth trims.
    /// `z` = `cal_afe_zero` words of the channel, `b` = `cal_afe_bandwidth` words. Rewrite the
    /// offset afterwards ([`Self::set_offset`]).
    pub fn set_scale<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, rec: &VerticalRecord, z: &[u16; 20], b: &[u16; 20]) {
        self.hz_enable(bus, ch, true);
        self.hz_input_gain(bus, ch, rec.ig);
        self.hz_vga_gain(bus, ch, rec.vga);
        self.hz_att_gain(bus, ch, rec.att);
        self.hz_sga_gain(bus, ch, rec.sga);
        self.hz_sgar_gain(bus, ch, rec.sgar);
        self.mux(bus, ch, rec.mux);
        self.muxr(bus, ch, rec.muxr);
        self.hz_output(bus, ch, 0, true);
        self.hz_output(bus, ch, 1, false);
        self.ig[ch] = rec.ig;
        bus.set_gear(ch, true);
        match (rec.ig, rec.vga) {
            (0, 0) => {
                self.cal_zero_first(bus, ch, true, z[0], z[1]);
                self.cal_zero_vga_hiz(bus, ch, z[2], 1);
                self.cal_zero_sga(bus, ch, z[3], z[4]);
                self.cal_zero_mux(bus, ch, z[5], z[6]);
            }
            (0, 1) => {
                self.cal_zero_first(bus, ch, true, z[7], z[8]);
                self.cal_zero_vga_hiz(bus, ch, z[9], 0);
                self.cal_zero_sga(bus, ch, z[10], z[11]);
                self.cal_zero_mux(bus, ch, z[12], z[13]);
            }
            (1..=3, 2) => {
                self.cal_zero_first(bus, ch, false, z[14], z[15]);
                self.cal_zero_sga(bus, ch, z[16], z[17]);
                self.cal_zero_mux(bus, ch, z[18], z[19]);
            }
            _ => {}
        }
        if rec.ig >= 1 {
            let k = 6 * rec.ig as usize - 5;
            self.cal_bw(bus, ch, 1, b[k]);
            self.cal_bw(bus, ch, 6, b[k + 1]);
            self.cal_bw(bus, ch, 7, 17);
            self.cal_bw(bus, ch, 8, 126);
            self.cal_bw(bus, ch, 9, b[k + 4]);
        } else {
            self.cal_bw(bus, ch, 10, b[18]);
            self.cal_bw(bus, ch, 11, b[19]);
        }
    }

    /// Offset DAC code for an offset and position (nV at the BNC), with `lsb` = V per code of
    /// the channel's input gain (`cal_lsb.hex`) and `zero` the record's 0 V code.
    pub fn offset_code(offset_nv: i64, position_nv: i64, invert: bool, lsb: f64, zero: u16) -> u16 {
        if lsb == 0.0 {
            return zero;
        }
        let sign = if invert { -1.0 } else { 1.0 };
        let code = (-(sign * offset_nv as f64 + position_nv as f64) / 1e9 / lsb + f64::from(zero)) as i64;
        code.clamp(0, 0xffff) as u16
    }

    pub fn set_offset<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, offset_nv: i64, position_nv: i64, invert: bool, lsb: f64, zero: u16) -> u16 {
        let code = Self::offset_code(offset_nv, position_nv, invert, lsb, zero);
        self.set_dac(bus, ch, code);
        code
    }

    /// DC/AC switch the AFE (r07 bit 15); GND writes nothing here (the FPGA flattens the trace).
    pub fn set_coupling<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, c: Coupling) {
        match c {
            Coupling::Dc => self.coupling_dc(bus, ch, true),
            Coupling::Ac => self.coupling_dc(bus, ch, false),
            Coupling::Gnd => {}
        }
    }

    /// The bandwidth-limit filter of a channel (run the scale and offset steps afterwards).
    pub fn set_bandwidth<G: GpioBus, C: Clock>(&mut self, bus: &mut AfeBus<G, C>, ch: usize, code: u32) {
        let (a, b, c) = bandwidth_filter(code);
        self.hz_filter(bus, ch, a, b, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Sim, SimClock};

    #[test]
    fn efuse_indexes() {
        assert_eq!(EFUSE_WORDS.map(efuse_index), [0x0f, 0x10, 0x11, 0x12, 0x13, 0x14]);
    }

    #[test]
    fn init_reads_each_chips_efuse_and_leaves_the_documented_shadows() {
        let sim = Sim::new();
        let efuse = [[0x5a81, 0x0c73, 0x1234, 0xc0de, 0x0088, 0x0015], [0xffff, 0, 0x8001, 0x3fff, 0x7777, 0x1f], [1, 2, 3, 4, 5, 6], [0; 6]];
        sim.st().afe_efuse = efuse;
        let mut gpio = sim.gpio();
        let clock = SimClock::default();
        let mut afe = Rt1642::new();
        let mut bus = AfeBus::new(&mut gpio, &clock);
        for ch in 0..4 {
            assert_eq!(afe.init_channel(&mut bus, ch), efuse[ch], "CH{} efuse words", ch + 1);
        }
        let st = sim.st();
        for ch in 0..4 {
            let r = &afe.regs[ch];
            assert_eq!((r[0x2a], r[0x2b]), (0x3c44, 0x4c5f), "post-init r2a/r2b CH{}", ch + 1);
            assert_eq!((r[0x06], r[0x07], r[0x27], r[0x28]), (0x1d00, 0x8440, 0x80c4, 0x8000));
            assert_eq!(st.afe_regs[ch], afe.regs[ch], "chip holds what the shadow says CH{}", ch + 1);
        }
        let e = efuse[0];
        let chip = &st.afe_regs[0];
        assert_eq!([chip[0x2f], chip[0x30], chip[0x31], chip[0x32], chip[0x33], chip[0x34]], [e[0] | 0xc, e[1] & !0x70, e[2], 0x8000 | (e[3] & 0x3fff), e[4], e[5]], "trim load");
        assert_eq!(st.afe_writes[0][..24], INIT_TABLE[..], "the 24-word table goes first");
    }

    fn fresh() -> (std::rc::Rc<core::cell::RefCell<crate::mock::SimState>>, Rt1642) {
        let sim = Sim::new();
        let mut afe = Rt1642::new();
        // Post-init shadows (efuse select bits left behind), as the init above produces.
        for r in afe.regs.iter_mut() {
            r[0x27] = 0x80c4;
            r[0x28] = 0x8000;
            r[0x2a] = 0x3c44;
            r[0x2b] = 0x4c5f;
        }
        (sim.0, afe)
    }

    #[test]
    fn scale_100mv_writes_the_documented_sequence() {
        let (st, mut afe) = fresh();
        let sim = Sim(st);
        let mut gpio = sim.gpio();
        let clock = SimClock::default();
        let mut bus = AfeBus::new(&mut gpio, &clock);
        let rec = VerticalRecord { ig: 1, vga: 2, att: 2, sga: 3, sgar: 0, mux: 3, muxr: 0, zero: 32790, dgain: 1.0 };
        let mut z = [0u16; 20];
        (z[14], z[15], z[16], z[17], z[18], z[19]) = (1, 270, 11, 0, 0, 16);
        let mut b = [0u16; 20];
        (b[1], b[2], b[5]) = (0, 3, 0);
        afe.hz_filter(&mut bus, 0, 0, 0, 60);
        afe.set_scale(&mut bus, 0, &rec, &z, &b);
        afe.set_offset(&mut bus, 0, 0, 0, false, -3.7e-4, rec.zero);
        let want = [
            (0x2e, 0x193c), (0x23, 0x1000), (0x29, 0x0282), (0x2a, 0x2c44), (0x07, 0x8440), (0x20, 0xa008), (0x23, 0x1000), (0x07, 0x8440), (0x29, 0x0282),
            (0x29, 0x0282), (0x07, 0x8440), (0x2a, 0x3c44), (0x2a, 0x3c44), (0x2e, 0x193c), (0x2e, 0x193c), (0x2b, 0x4c5f), (0x2b, 0x445f), (0x26, 0x350e),
            (0x27, 0x8b80), (0x06, 0x1000), (0x22, 0x0000), (0x20, 0xa038), (0x21, 0x0891), (0x21, 0x08fe), (0x21, 0x08fe), (0x28, 0x8016),
        ];
        assert_eq!(sim.st().afe_writes[0], want.to_vec(), "CH1 100 mV/div, 300M bandwidth, offset 0");
        assert!(sim.st().gpio_level(pins::DAC_GEAR[0]), "gear CH1 high");
    }

    #[test]
    fn scale_5mv_and_coupling_and_bandwidth() {
        let (st, mut afe) = fresh();
        let sim = Sim(st);
        let mut gpio = sim.gpio();
        let clock = SimClock::default();
        let mut bus = AfeBus::new(&mut gpio, &clock);
        let rec = VerticalRecord { ig: 0, vga: 0, att: 1, sga: 1, sgar: 0, mux: 3, muxr: 0, zero: 0, dgain: 1.0 };
        let mut z = [0u16; 20];
        (z[0], z[1], z[2], z[3], z[4], z[5], z[6]) = (0, 0x55, 0xef, 0x2e, 0, 0, 16);
        let mut b = [0u16; 20];
        (b[18], b[19]) = (0x240, 0x24e);
        afe.hz_filter(&mut bus, 0, 0, 0, 60);
        afe.set_scale(&mut bus, 0, &rec, &z, &b);
        let w: Vec<_> = sim.st().afe_writes[0].iter().skip(4).map(|e| e.1).collect();
        assert_eq!(
            w,
            vec![0xc440, 0x2800, 0xc440, 0x0082, 0x0042, 0xc440, 0x1c44, 0x1c44, 0x193c, 0x193c, 0x4c5f, 0x445f, 0x2855, 0x00ef, 0xae80, 0x1000, 0x0240, 0x024e],
            "CH1 5 mV/div sequence after the filter and hz_enable writes"
        );

        sim.st().afe_writes[0].clear();
        afe.set_coupling(&mut bus, 0, Coupling::Ac);
        afe.set_coupling(&mut bus, 0, Coupling::Gnd);
        afe.set_coupling(&mut bus, 0, Coupling::Dc);
        assert_eq!(sim.st().afe_writes[0], vec![(0x07, 0x4440), (0x07, 0xc440)], "AC clears r07 bit 15, GND writes nothing");

        let (st, mut afe) = fresh();
        let sim = Sim(st);
        let mut gpio = sim.gpio();
        let mut bus = AfeBus::new(&mut gpio, &clock);
        afe.set_bandwidth(&mut bus, 1, 10);
        assert_eq!(afe.regs[1][0x2e], 0x1fff, "full bandwidth from the post-init shadow");
        afe.set_bandwidth(&mut bus, 1, 2);
        assert_eq!(afe.regs[1][0x2e], 0x1905, "20 MHz limit");
        assert_eq!(Rt1642::offset_code(10_000_000, 0, false, 6.1e-5, 32760), 32596, "+10 mV at IG 0");
        assert_eq!(Rt1642::offset_code(10_000_000, 0, true, 6.1e-5, 32760), 32923, "inverted mirrors the offset");
    }
}
