//! Booting the acquisition FPGA (Zynq XC7Z015) and checking which image runs.
//!
//! The RK3399 cannot see the FPGA's QSPI flash. It talks over SPI1 (mode 0, 8 bit, 10 MHz) to a
//! boot monitor on the Zynq that takes `\rBOOT\r` followed by the image slot as four bytes, most
//! significant first (`00 40 00 00` = slot 0x400000, the main image). No reply comes back; the
//! proof is the PCIe link that trains afterwards and the version register 0x4000.
//!
//! After a true power-on the Zynq first runs its factory image, whose monitor ignores a BOOT
//! that arrives too early: the endpoint then comes up with version `0xe1060816` instead of
//! `0xe2072115`. [`boot`] repeats BOOT in that case, at most twice, and always tears the PCIe side
//! down first: reconfiguring the FPGA behind a bound endpoint can lock the CPU's bus.
//!
//! This module can only build the `BOOT` command. The monitor's flash commands (erase, program)
//! are deliberately not representable.

use crate::bus::{SpiBus, SpiError};
use makepad_os_core::drv::Clock;

pub const BOOT_CMD: &[u8; 6] = b"\rBOOT\r";
pub const SLOT_FACTORY: u32 = 0x0000_0000;
pub const SLOT_MAIN: u32 = 0x0040_0000;
pub const VERSION_MAIN: u32 = 0xe207_2115;
pub const VERSION_FACTORY: u32 = 0xe106_0816;

pub const REG_VERSION: u32 = 0x4000;
pub const REG_VERSION_EXTRA: u32 = 0x401c;
pub const REG_DNA_LO: u32 = 0x4044;
pub const REG_DNA_HI: u32 = 0x4048;

/// Repeats of BOOT after the first one (a slow factory image can swallow one repeat too).
pub const MAX_BOOT_REPEATS: u32 = 2;

/// The one monitor frame this driver sends: `\rBOOT\r` + slot, big-endian.
pub const fn boot_frame(slot: u32) -> [u8; 10] {
    let s = slot.to_be_bytes();
    [b'\r', b'B', b'O', b'O', b'T', b'\r', s[0], s[1], s[2], s[3]]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkError;

/// The PCIe side of the FPGA as the boot sequence needs it (the board glue implements it with
/// `rk3399_pcie_xdma::PcieRc` + `Xdma` + `Bar1Bus`).
pub trait FpgaLink {
    /// Brings the root complex up, probes the endpoint and maps BAR1. Err if no link trained.
    fn bring_up(&mut self) -> Result<(), LinkError>;
    /// Unmaps BAR1, stops the XDMA binding and quiets the root complex. Idempotent.
    fn teardown(&mut self);
    /// Reads a BAR1 register; only valid between `bring_up` and `teardown`.
    fn read_reg(&mut self, reg: u32) -> u32;
}

#[derive(Clone, Copy, Debug)]
pub struct BootConfig {
    pub slot: u32,
    pub expected_version: u32,
    /// Fixed wait after BOOT for the image to load (3 s works; the stock system waits 10 s).
    pub boot_wait_ns: u64,
    /// Between failed link attempts (the host side cannot retrain without a reload).
    pub link_retry_ns: u64,
    /// Give up on the link after this long.
    pub link_timeout_ns: u64,
    pub max_repeats: u32,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self { slot: SLOT_MAIN, expected_version: VERSION_MAIN, boot_wait_ns: 3_000_000_000, link_retry_ns: 500_000_000, link_timeout_ns: 15_000_000_000, max_repeats: MAX_BOOT_REPEATS }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootReport {
    pub version: u32,
    pub boots_sent: u32,
    pub link_attempts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootError {
    Spi,
    /// No PCIe link within the timeout after `boots_sent` BOOT commands.
    LinkTimeout { boots_sent: u32 },
    /// Still the wrong image after all repeats (factory image: BOOT was not heard).
    WrongVersion { version: u32, boots_sent: u32 },
}

impl From<SpiError> for BootError {
    fn from(_: SpiError) -> Self {
        BootError::Spi
    }
}

fn send_boot<S: SpiBus, L: FpgaLink, C: Clock>(spi: &mut S, link: &mut L, clock: &C, cfg: &BootConfig) -> Result<(), BootError> {
    // Never reconfigure the FPGA behind a live endpoint.
    link.teardown();
    spi.write(&boot_frame(cfg.slot))?;
    clock.wait(cfg.boot_wait_ns);
    Ok(())
}

fn link_with_retries<L: FpgaLink, C: Clock>(link: &mut L, clock: &C, cfg: &BootConfig, attempts: &mut u32) -> bool {
    let start = clock.now_ns();
    loop {
        *attempts += 1;
        if link.bring_up().is_ok() {
            return true;
        }
        link.teardown();
        if clock.now_ns().wrapping_sub(start) >= cfg.link_timeout_ns {
            return false;
        }
        clock.wait(cfg.link_retry_ns);
    }
}

/// BOOT, link, version check; on a wrong version teardown, BOOT again (at most `max_repeats`).
/// On success the link is up and BAR1 mapped.
pub fn boot<S: SpiBus, L: FpgaLink, C: Clock>(spi: &mut S, link: &mut L, clock: &C, cfg: &BootConfig) -> Result<BootReport, BootError> {
    let mut boots_sent = 0;
    let mut link_attempts = 0;
    loop {
        send_boot(spi, link, clock, cfg)?;
        boots_sent += 1;
        if !link_with_retries(link, clock, cfg, &mut link_attempts) {
            return Err(BootError::LinkTimeout { boots_sent });
        }
        let version = link.read_reg(REG_VERSION);
        if version == cfg.expected_version {
            return Ok(BootReport { version, boots_sent, link_attempts });
        }
        if boots_sent > cfg.max_repeats {
            return Err(BootError::WrongVersion { version, boots_sent });
        }
    }
}

/// The FPGA's device DNA (57 bits; 0x4044 low word, 0x4048 high word).
pub fn read_dna<L: FpgaLink>(link: &mut L) -> u64 {
    u64::from(link.read_reg(REG_DNA_LO)) | u64::from(link.read_reg(REG_DNA_HI)) << 32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Sim, SimClock};

    #[test]
    fn boot_frame_is_boot_plus_big_endian_slot() {
        assert_eq!(boot_frame(SLOT_MAIN), *b"\rBOOT\r\x00\x40\x00\x00");
        assert_eq!(&boot_frame(0x0080_0000)[6..], &[0x00, 0x80, 0x00, 0x00]);
    }

    #[test]
    fn first_boot_heard_needs_no_repeat() {
        let sim = Sim::new();
        let (mut spi, mut link, clock) = (sim.spi(), sim.link(), SimClock::default());
        let r = boot(&mut spi, &mut link, &clock, &BootConfig::default()).unwrap();
        assert_eq!(r, BootReport { version: VERSION_MAIN, boots_sent: 1, link_attempts: 1 });
        assert!(sim.st().link_up, "link left up for the driver");
        assert_eq!(read_dna(&mut link), 0x0123_4567_89ab_cdef & 0x01ff_ffff_ffff_ffff);
    }

    #[test]
    fn lost_boot_is_repeated_after_teardown() {
        let sim = Sim::new();
        sim.st().boots_lost = 1; // cold start: the factory image misses the first BOOT
        sim.st().link_fails = 2; // and the host side needs three tries the first time
        let (mut spi, mut link, clock) = (sim.spi(), sim.link(), SimClock::default());
        let r = boot(&mut spi, &mut link, &clock, &BootConfig::default()).unwrap();
        assert_eq!((r.version, r.boots_sent), (VERSION_MAIN, 2), "second BOOT loads the main image");
        assert_eq!(r.link_attempts, 4, "3 attempts, then 1 after the repeat");
        let st = sim.st();
        assert!(!st.boot_while_link_up, "BOOT is never sent behind a live endpoint");
        assert!(st.spi_frames.iter().all(|f| f == &boot_frame(SLOT_MAIN)), "only BOOT frames, nothing else");
    }

    #[test]
    fn gives_up_after_two_repeats_and_on_no_link() {
        let sim = Sim::new();
        sim.st().boots_lost = 5;
        let (mut spi, mut link, clock) = (sim.spi(), sim.link(), SimClock::default());
        assert_eq!(boot(&mut spi, &mut link, &clock, &BootConfig::default()), Err(BootError::WrongVersion { version: VERSION_FACTORY, boots_sent: 3 }));
        assert!(!sim.st().boot_while_link_up);

        let sim = Sim::new();
        sim.st().link_fails = u32::MAX;
        let (mut spi, mut link) = (sim.spi(), sim.link());
        assert_eq!(boot(&mut spi, &mut link, &clock, &BootConfig::default()), Err(BootError::LinkTimeout { boots_sent: 1 }));
    }
}
