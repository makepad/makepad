//! A simulated DHO900 acquisition board for the host tests: the boot monitor and PCIe link, the
//! FPGA register file with the behaviour the driver depends on (ADC SPI master, lane eye, DDR
//! status, sequencer, counter, XADC), the PLL's 3-wire bus, the four RT1642 front ends on their
//! bit-banged SPI bus, the generator relays and the C2H frame stream. Time is virtual.

use crate::acq_tpu_wpu::{FrameError, FrameSource, HEADER_WORDS};
use crate::bus::{pins, FpgaBus, GpioBus, Pin, SpiBus, SpiError};
use crate::fpga_boot::{self, FpgaLink, LinkError};
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell, RefMut};
use makepad_os_core::drv::Clock;

#[derive(Default)]
pub struct SimClock {
    now: Cell<u64>,
}

impl Clock for SimClock {
    fn now_ns(&self) -> u64 {
        self.now.get()
    }
    fn wait(&self, ns: u64) {
        self.now.set(self.now.get() + ns);
    }
}

pub const LANE_HALF_EYE: i32 = 9;
pub const DNA: u64 = 0x0123_4567_89ab_cdef;

pub struct SimState {
    // Boot monitor and link.
    pub link_up: bool,
    pub image_main: bool,
    pub boots_lost: u32,
    /// Link attempts that fail before one trains (`u32::MAX`: never).
    pub link_fails: u32,
    pub boot_while_link_up: bool,
    pub spi_frames: Vec<Vec<u8>>,
    // FPGA registers.
    pub regs: BTreeMap<u32, u32>,
    pub writes: Vec<(u32, u32)>,
    pub ddr_ok: bool,
    pub xadc: u32,
    pub counter: [u32; 10],
    pub roll_tx: u32,
    pub roll_full: bool,
    // ADC behind the FPGA's SPI master.
    pub adc_words: Vec<u32>,
    pub adc_regs: [u16; 0x80],
    pub adc_read_reg: u8,
    pub adc_delay: u8,
    /// Bit 1 of ADC reg 7 per sync delay.
    pub sync_pattern: [u8; 8],
    pub trim_on: [bool; 8],
    pub trim_ok: bool,
    // LVDS lanes.
    pub lane_centres: [u8; 28],
    pub scan_tap: u16,
    pub lanes_loaded: [Option<u16>; 28],
    // Sequencer.
    pub done: bool,
    pub forced: bool,
    pub polls_left: u32,
    /// Polls of 0x4080 after arming until the record completes (`u32::MAX`: only a force).
    pub trigger_after_polls: u32,
    // GPIO and the parts on it.
    pub gpio: BTreeMap<Pin, bool>,
    pub pll_shift: u32,
    pub pll_words: Vec<u32>,
    /// PLL words needed before the ADC clock counter runs.
    pub pll_required: usize,
    /// Reads of 0x1210 after each lane reload that still show a partial window.
    pub clk_stale_reads: u32,
    pub clk_stale_left: u32,
    pub afe_efuse: [[u16; 6]; 4],
    pub afe_regs: [[u16; 0x40]; 4],
    pub afe_writes: [Vec<(u8, u16)>; 4],
    pub afe_active: Option<usize>,
    pub afe_shift: u32,
    pub afe_bits: u32,
    pub afg_relay_history: Vec<u8>,
}

impl SimState {
    fn new() -> Self {
        let mut gpio = BTreeMap::new();
        for p in pins::AFE_CS {
            gpio.insert(p, true);
        }
        Self {
            link_up: false,
            image_main: false,
            boots_lost: 0,
            link_fails: 0,
            boot_while_link_up: false,
            spi_frames: Vec::new(),
            regs: BTreeMap::new(),
            writes: Vec::new(),
            ddr_ok: true,
            xadc: 0,
            counter: [0; 10],
            roll_tx: 0,
            roll_full: false,
            adc_words: Vec::new(),
            adc_regs: [0; 0x80],
            adc_read_reg: 0,
            adc_delay: 1,
            sync_pattern: [1, 0, 1, 1, 1, 0, 0, 1],
            trim_on: [false; 8],
            trim_ok: true,
            lane_centres: [12; 28],
            scan_tap: 0,
            lanes_loaded: [None; 28],
            done: false,
            forced: false,
            polls_left: 0,
            trigger_after_polls: 3,
            gpio,
            pll_shift: 0,
            pll_words: Vec::new(),
            pll_required: 46,
            clk_stale_reads: 0,
            clk_stale_left: 0,
            afe_efuse: [[0; 6]; 4],
            afe_regs: [[0; 0x40]; 4],
            afe_writes: Default::default(),
            afe_active: None,
            afe_shift: 0,
            afe_bits: 0,
            afg_relay_history: Vec::new(),
        }
    }

    pub fn reg(&self, r: u32) -> u32 {
        self.regs.get(&r).copied().unwrap_or(0)
    }

    pub fn gpio_level(&self, p: Pin) -> bool {
        self.gpio.get(&p).copied().unwrap_or(false)
    }

    fn version(&self) -> u32 {
        if self.image_main {
            fpga_boot::VERSION_MAIN
        } else {
            fpga_boot::VERSION_FACTORY
        }
    }

    fn lane_errors(&self, lanes: core::ops::Range<usize>) -> u32 {
        let mut e = 0;
        for (i, k) in lanes.enumerate() {
            if (i32::from(self.scan_tap) - i32::from(self.lane_centres[k])).abs() > LANE_HALF_EYE {
                e |= 1 << i;
            }
        }
        e
    }

    fn fpga_rd(&mut self, r: u32) -> u32 {
        match r {
            fpga_boot::REG_VERSION => self.version(),
            fpga_boot::REG_DNA_LO => DNA as u32,
            fpga_boot::REG_DNA_HI => (DNA >> 32) as u32,
            0x1008 => (self.ddr_ok as u32) << 29,
            0x1024 => self.lane_errors(0..14),
            0x1028 => self.lane_errors(14..28),
            0x1030 => 0,
            0x1038 => {
                let reg = self.adc_read_reg as usize;
                let v = if reg == 7 {
                    u32::from(self.sync_pattern[self.adc_delay as usize]) << 1
                } else if reg >= 0x16 && (reg - 0x16) % 8 == 0 && (reg - 0x16) / 8 < 8 {
                    if self.trim_on[(reg - 0x16) / 8] && self.trim_ok {
                        1 << 6
                    } else {
                        0
                    }
                } else {
                    u32::from(self.adc_regs[reg])
                };
                v | 1 << 26
            }
            0x11e8 => self.roll_tx,
            0x1208 => (self.roll_full as u32) << 31,
            0x1210 => {
                if self.pll_words.len() < self.pll_required {
                    0
                } else if self.clk_stale_left > 0 {
                    self.clk_stale_left -= 1;
                    21_969
                } else {
                    62_500
                }
            }
            0x1438 => self.xadc,
            0x2000..=0x21ff => 0, // TPU: write-only
            0x221c..=0x2240 => self.counter[((r - 0x221c) / 4) as usize],
            0x4010 if self.done => self.reg(0x4018),
            0x4034 => {
                if self.reg(0x4004) & 1 == 0 {
                    1 << 13
                } else if self.done {
                    1 << 7
                } else {
                    1 << 4
                }
            }
            0x4080 => {
                if self.reg(0x4004) & 1 != 0 && !self.done {
                    if self.forced {
                        self.done = true;
                    } else if self.polls_left != u32::MAX {
                        if self.polls_left == 0 {
                            self.done = true;
                        } else {
                            self.polls_left -= 1;
                        }
                    }
                }
                (self.done as u32) << 30
            }
            _ => self.reg(r),
        }
    }

    fn fpga_wr(&mut self, r: u32, v: u32) {
        let old = self.reg(r);
        self.writes.push((r, v));
        self.regs.insert(r, v);
        match r {
            0x1034 => {
                self.adc_words.push(v);
                let reg = ((v >> 16) & 0x7f) as u8;
                if v & 0x0080_0000 != 0 {
                    self.adc_read_reg = reg;
                } else {
                    let data = v as u16;
                    self.adc_regs[reg as usize] = data;
                    if reg == 6 {
                        self.adc_delay = ((data >> 8) & 7) as u8;
                    }
                    let r = reg as usize;
                    if r >= 0x13 && (r - 0x13) % 8 == 0 && (r - 0x13) / 8 < 8 {
                        self.trim_on[(r - 0x13) / 8] = data & 0x4000 != 0;
                    }
                }
            }
            0x1018 => {
                let d = (v & 0x1ff) as u16;
                match v & 0x3000_0000 {
                    0x3000_0000 => self.scan_tap = d,
                    0x1000_0000 | 0x2000_0000 => {
                        let base = if v & 0x1000_0000 != 0 { 0 } else { 14 };
                        self.clk_stale_left = self.clk_stale_reads;
                        for k in 0..14 {
                            if v & (0x1000 << k) != 0 {
                                self.lanes_loaded[base + k] = Some(d);
                            }
                        }
                    }
                    _ => {}
                }
            }
            0x4004 => {
                if v & 1 != 0 && old & 1 == 0 {
                    self.done = false;
                    self.forced = false;
                    self.polls_left = self.trigger_after_polls;
                }
            }
            0x205c => {
                if v & 0x20 != 0 {
                    self.forced = true;
                }
            }
            _ => {}
        }
    }

    fn afe_efuse_bit(&self, ch: usize) -> u16 {
        let (r2a, r2b) = (self.afe_regs[ch][0x2a], self.afe_regs[ch][0x2b]);
        let w = ((r2b >> 4) & 7) as usize;
        let bit = if w == 5 { r2a & 7 } else { r2b & 0xf };
        if w < 6 {
            (self.afe_efuse[ch][w] >> bit) & 1
        } else {
            0
        }
    }

    fn gpio_set(&mut self, p: Pin, high: bool) {
        let prev = self.gpio_level(p);
        self.gpio.insert(p, high);
        let rising = high && !prev;
        // LMX2582 3-wire bus.
        if p == pins::PLL_SCLK && rising && !self.gpio_level(pins::PLL_LE) {
            self.pll_shift = (self.pll_shift << 1) | self.gpio_level(pins::PLL_SDIO) as u32;
        }
        if p == pins::PLL_LE && rising {
            self.pll_words.push(self.pll_shift & 0xff_ffff);
            self.pll_shift = 0;
        }
        // RT1642 SPI.
        if let Some(ch) = pins::AFE_CS.iter().position(|&c| c == p) {
            if !high && prev {
                self.afe_active = Some(ch);
                self.afe_shift = 0;
                self.afe_bits = 0;
            } else if rising {
                if self.afe_active == Some(ch) && self.afe_bits == 24 {
                    let reg = (self.afe_shift >> 16) as u8;
                    if reg & 0x80 == 0 && reg < 0x40 {
                        let val = self.afe_shift as u16;
                        self.afe_regs[ch][reg as usize] = val;
                        self.afe_writes[ch].push((reg, val));
                    }
                }
                self.afe_active = None;
            }
        }
        if p == pins::AFE_SCLK && rising {
            if let Some(ch) = self.afe_active {
                self.afe_shift = (self.afe_shift << 1) | self.gpio_level(pins::AFE_MOSI) as u32;
                self.afe_bits += 1;
                let cmd = (self.afe_shift >> (self.afe_bits.saturating_sub(8))) & 0xff;
                let miso = if self.afe_bits > 8 && self.afe_bits <= 24 && cmd & 0x80 != 0 {
                    let j = self.afe_bits - 9;
                    (self.afe_efuse_bit(ch) >> (15 - j)) & 1 != 0
                } else {
                    false
                };
                self.gpio.insert(pins::AFE_MISO, miso);
            }
        }
        // Generator relays: the code is complete when the last line is set.
        if p == pins::AFG_IN[4] {
            let code = pins::AFG_IN.iter().enumerate().fold(0u8, |c, (i, &q)| c | (self.gpio_level(q) as u8) << i);
            self.afg_relay_history.push(code);
        }
    }

    fn frame(&self, buf: &mut [u8]) {
        let mask = (self.reg(0x4008) & 0xf) as u8;
        let chans: Vec<usize> = (0..4).filter(|c| mask & (1 << c) != 0).collect();
        let ratio = crate::acq_tpu_wpu::ratio_for_mask(mask) as usize;
        for (w, out) in buf.chunks_exact_mut(2).enumerate() {
            let v = if w < HEADER_WORDS {
                0xa5a5
            } else {
                let s = w - HEADER_WORDS;
                let (slot, i) = (s % ratio, s / ratio);
                let ch = match ratio {
                    1 => chans.first().copied(),
                    2 => chans.get(slot).copied(),
                    _ => Some(slot).filter(|c| mask & (1 << c) != 0),
                };
                ch.map_or(0, |c| sample(c, i))
            };
            out.copy_from_slice(&v.to_le_bytes());
        }
    }
}

/// The waveform the simulated ADC sees on channel `c` (0..4) at sample `i`.
pub fn sample(c: usize, i: usize) -> u16 {
    (32768 + 1000 * (c as u32 + 1) + (i % 50) as u32) as u16
}

pub struct Sim(pub Rc<RefCell<SimState>>);

impl Default for Sim {
    fn default() -> Self {
        Self::new()
    }
}

impl Sim {
    pub fn new() -> Self {
        Self(Rc::new(RefCell::new(SimState::new())))
    }
    pub fn st(&self) -> RefMut<'_, SimState> {
        self.0.borrow_mut()
    }
    pub fn spi(&self) -> SimSpi {
        SimSpi(self.0.clone())
    }
    pub fn link(&self) -> SimLink {
        SimLink(self.0.clone())
    }
    pub fn gpio(&self) -> SimGpio {
        SimGpio(self.0.clone())
    }
    pub fn fpga(&self) -> SimFpga {
        SimFpga(self.0.clone())
    }
    pub fn c2h(&self) -> SimC2h {
        SimC2h(self.0.clone())
    }
}

pub struct SimSpi(Rc<RefCell<SimState>>);
pub struct SimLink(Rc<RefCell<SimState>>);
pub struct SimGpio(Rc<RefCell<SimState>>);
pub struct SimFpga(Rc<RefCell<SimState>>);
pub struct SimC2h(Rc<RefCell<SimState>>);

impl SpiBus for SimSpi {
    fn write(&mut self, bytes: &[u8]) -> Result<(), SpiError> {
        let mut st = self.0.borrow_mut();
        st.spi_frames.push(bytes.to_vec());
        if st.link_up {
            st.boot_while_link_up = true;
        }
        if bytes.starts_with(fpga_boot::BOOT_CMD) {
            if st.boots_lost > 0 {
                st.boots_lost -= 1;
            } else {
                st.image_main = bytes[6..] == fpga_boot::SLOT_MAIN.to_be_bytes();
            }
        }
        Ok(())
    }
}

impl FpgaLink for SimLink {
    fn bring_up(&mut self) -> Result<(), LinkError> {
        let mut st = self.0.borrow_mut();
        if st.link_fails > 0 {
            if st.link_fails != u32::MAX {
                st.link_fails -= 1;
            }
            return Err(LinkError);
        }
        st.link_up = true;
        Ok(())
    }
    fn teardown(&mut self) {
        self.0.borrow_mut().link_up = false;
    }
    fn read_reg(&mut self, reg: u32) -> u32 {
        self.0.borrow_mut().fpga_rd(reg)
    }
}

impl GpioBus for SimGpio {
    fn set(&mut self, pin: Pin, high: bool) {
        self.0.borrow_mut().gpio_set(pin, high)
    }
    fn get(&mut self, pin: Pin) -> bool {
        self.0.borrow().gpio_level(pin)
    }
}

impl FpgaBus for SimFpga {
    fn rd(&mut self, reg: u32) -> u32 {
        self.0.borrow_mut().fpga_rd(reg)
    }
    fn wr(&mut self, reg: u32, v: u32) {
        self.0.borrow_mut().fpga_wr(reg, v)
    }
}

impl FrameSource for SimC2h {
    fn read_frame(&mut self, buf: &mut [u8]) -> Result<(), FrameError> {
        self.0.borrow().frame(buf);
        Ok(())
    }
}
