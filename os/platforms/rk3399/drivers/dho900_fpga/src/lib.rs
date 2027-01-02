//! DHO800/DHO900 oscilloscope instrument driver for MakepadOS.
//!
//! The acquisition hardware is a Zynq FPGA on PCIe (XDMA, `10ee:7022`) that owns the ADC, the
//! sample memory, the trigger and the read-out, plus a few parts on the RK3399's GPIOs: the
//! sample-clock PLL (TI LMX2582, 3-wire bus), four analog front ends (RT1642, bit-banged SPI) and
//! the generator's relays. Every module here is written against small seams so it runs on the
//! board and against the simulated board of the host tests (`mock`):
//!
//! - [`bus::FpgaBus`]: 32-bit FPGA registers (BAR1, see `rk3399_pcie_xdma::Bar1Bus`), with
//!   [`bus::Fpga`] keeping the software shadows of write-only registers.
//! - [`bus::GpioBus`], [`bus::SpiBus`], [`fpga_boot::FpgaLink`], [`acq_tpu_wpu::FrameSource`] and
//!   `makepad_os_core::drv::Clock` for time.
//!
//! Modules, in bring-up order: [`fpga_boot`] (SPI1 BOOT + version check + safe retry),
//! [`pll_lmx2582`] (1.25 GHz sample clock), [`afe_rt1642`] (front ends), [`adc_spu`] (ADC, SPU,
//! SCU, lane calibration and the cold-boot sequence), [`acq_tpu_wpu`] (time base, trigger,
//! read-path gain, arm / capture / unpack) and [`periph_blocks`] (generator, logic analyzer,
//! counter, DVM, roll/segmented/average/mask helpers, XADC, calibration files).
//!
//! Safety rules this crate keeps by construction: the only boot-monitor command it can build is
//! `BOOT` (never a flash erase or program), the PCIe link is torn down before every repeated BOOT,
//! and calibration files are only parsed, never written.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod acq_tpu_wpu;
pub mod adc_spu;
pub mod afe_rt1642;
pub mod bus;
pub mod fpga_boot;
#[cfg(test)]
pub(crate) mod mock;
pub mod periph_blocks;
pub mod pll_lmx2582;
pub(crate) mod util;

pub use bus::{Fpga, FpgaBus, GpioBus, MmioFpga, Pin, RegWrite, ShadowRegs, SpiBus};

#[cfg(test)]
mod flow_tests {
    use crate::acq_tpu_wpu::{self as acq, CaptureConfig, Levels, Timebase, Trigger, HEADER_WORDS};
    use crate::adc_spu::{self, AdcRegs, ColdBootHw, ColdBootInputs, LANES};
    use crate::afe_rt1642::Rt1642;
    use crate::fpga_boot::BootConfig;
    use crate::mock::{sample, Sim, SimClock};
    use crate::pll_lmx2582::{self, PLL_TABLE};
    use crate::Fpga;

    /// Power-on to volts: cold boot, time base and trigger, arm, capture, read-out, unpack.
    #[test]
    fn cold_boot_arm_capture_unpack() {
        let sim = Sim::new();
        sim.st().boots_lost = 1;
        let clock = SimClock::default();
        let (mut spi, mut link, mut gpio) = (sim.spi(), sim.link(), sim.gpio());
        let mut f = Fpga::new(sim.fpga());
        let (mut afe, mut adc) = (Rt1642::new(), AdcRegs::new());
        let inputs = ColdBootInputs {
            boot: BootConfig::default(),
            pll_table: &PLL_TABLE,
            pll_word_gap_ns: pll_lmx2582::WORD_GAP_NS,
            adc_init_words: &[],
            adc_cal_mode0: None,
            ddr_taps: None,
            stored_lane_delays: [adc_spu::DEFAULT_LANE_DELAY; LANES],
        };
        let hw = ColdBootHw { fpga: &mut f, spi: &mut spi, link: &mut link, gpio: &mut gpio, clock: &clock, afe: &mut afe, adc: &mut adc };
        let rep = adc_spu::cold_boot(hw, &inputs).expect("cold boot");
        assert_eq!(rep.lane_delays, [12; LANES]);

        let scale = 500_000_000;
        let ratio = acq::set_timebase(&mut f, &clock, &Timebase { ch_mask: 0x3, rate_hz: 625_000_000, depth: 1000, post_points: 500, k: 1 });
        assert_eq!(ratio, 2);
        for ch in 0..2 {
            acq::set_channel_gain(&mut f, 0x3, ch, &acq::wpu_gain(1.0, None));
        }
        acq::set_trigger(&mut f, &Trigger::Edge { ch: 1, rising: true, level_nv: 0 }, &Levels::new(scale));
        acq::set_auto(&mut f, false, 200_000_000, 0);

        let cfg = CaptureConfig { ch_mask: 0x3, first: 0, points: 1000, timeout_ns: 100_000_000, force_after_ns: None, poll_ns: CaptureConfig::POLL_NS };
        let mut src = sim.c2h();
        let cap = acq::capture(&mut f, &clock, &mut src, &cfg).expect("capture");
        assert_eq!(cap.source, acq::TriggerSource::Condition, "the simulated edge triggered");
        assert!(cap.trigger_ns <= makepad_os_core::drv::Clock::now_ns(&clock));
        assert_eq!((cap.count, cap.ratio, cap.frame.len()), (1000, 2, 4000));
        let u = acq::unpack(&cap.frame, cfg.ch_mask, HEADER_WORDS);
        assert_eq!(u[0].len(), 996, "1000 points per channel minus the header's share");
        assert!(u[0].iter().enumerate().all(|(i, &w)| w == sample(0, i)), "CH1 deinterleaved");
        assert!(u[1].iter().enumerate().all(|(i, &w)| w == sample(1, i)), "CH2 deinterleaved");
        assert!(u[2].is_empty() && u[3].is_empty());
        assert_eq!(acq::to_nv(u[1][0], scale), (i64::from(sample(1, 0)) - 32768) * scale / 7500, "volts");
        let st = sim.st();
        assert_eq!(st.reg(0x1100), 1000 + 0x248, "read-out length");
        assert_eq!(st.reg(0x11f0), 1000);
        assert_eq!(st.reg(0x1010) >> 31, 0, "frame strobe released after the read");
    }
}
