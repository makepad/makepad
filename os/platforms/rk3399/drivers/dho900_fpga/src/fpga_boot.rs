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
    /// If non-zero and no link has trained yet, poll up to this long for the factory endpoint to
    /// come online before sending the first `BOOT` (avoids overshooting factory QSPI boot).
    pub factory_wait_ns: u64,
    /// Wait after BOOT before the first link attempt, about when the main image has loaded from
    /// QSPI (the stock system waits 10 s); a slower load is caught by the link retries.
    pub boot_wait_ns: u64,
    /// Between failed link attempts (the host side cannot retrain without a reload).
    pub link_retry_ns: u64,
    /// Give up on the link after this long.
    pub link_timeout_ns: u64,
    pub max_repeats: u32,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self { slot: SLOT_MAIN, expected_version: VERSION_MAIN, factory_wait_ns: 0, boot_wait_ns: 2_000_000_000, link_retry_ns: 200_000_000, link_timeout_ns: 15_000_000_000, max_repeats: MAX_BOOT_REPEATS }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootReport {
    pub version: u32,
    pub boots_sent: u32,
    pub link_attempts: u32,
    pub factory_seen_ns: Option<u64>,
    pub boot_sent_ns: Option<u64>,
    pub main_link_ns: u64,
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

fn link_with_retries<L: FpgaLink, C: Clock>(link: &mut L, clock: &C, retry_ns: u64, timeout_ns: u64, attempts: &mut u32) -> bool {
    let start = clock.now_ns();
    loop {
        *attempts += 1;
        if link.bring_up().is_ok() {
            return true;
        }
        link.teardown();
        let elapsed = clock.now_ns().saturating_sub(start);
        if elapsed >= timeout_ns {
            return false;
        }
        clock.wait(retry_ns.min(timeout_ns - elapsed));
    }
}

/// Polls until a factory endpoint (any non-zero, non-`0xffff_ffff` version other than
/// `expected_version`), `expected_version` itself, or `factory_wait_ns` elapses.
fn wait_for_factory_endpoint<L: FpgaLink, C: Clock>(
    link: &mut L,
    clock: &C,
    cfg: &BootConfig,
    attempts: &mut u32,
) -> (Option<u64>, Option<BootReport>) {
    let start = clock.now_ns();
    link.teardown();
    loop {
        let elapsed = clock.now_ns().saturating_sub(start);
        let remaining = cfg.factory_wait_ns.saturating_sub(elapsed);
        if !link_with_retries(link, clock, cfg.link_retry_ns, remaining, attempts) {
            return (None, None);
        }
        let version = link.read_reg(REG_VERSION);
        let now = clock.now_ns();
        if version == cfg.expected_version {
            return (
                None,
                Some(BootReport {
                    version,
                    boots_sent: 0,
                    link_attempts: *attempts,
                    factory_seen_ns: None,
                    boot_sent_ns: None,
                    main_link_ns: now,
                }),
            );
        }
        // DHO800/DHO900 factory revisions vary (e.g. 0xe106_0816, 0xe108_0313); any valid
        // non-main version means the Zynq monitor is awake and ready for BOOT.
        if version != 0 && version != u32::MAX {
            return (Some(now), None);
        }
        // Unreadable or lost link right after train: tear down and keep polling until deadline.
        link.teardown();
        let elapsed = clock.now_ns().saturating_sub(start);
        if elapsed >= cfg.factory_wait_ns {
            return (None, None);
        }
        clock.wait(cfg.link_retry_ns.min(cfg.factory_wait_ns - elapsed));
    }
}

/// BOOT, link, version check; on a wrong version teardown, BOOT again (at most `max_repeats`).
/// Runs `on_first_boot_wait` during the post-BOOT wait of the first `BOOT` so GPIO-only setup
/// (PLL/AFE) overlaps Zynq bitstream load. On success the link is up and BAR1 mapped.
pub fn boot_with_wait<S: SpiBus, L: FpgaLink, C: Clock>(
    spi: &mut S,
    link: &mut L,
    clock: &C,
    cfg: &BootConfig,
    mut on_first_boot_wait: impl FnMut(&C),
) -> Result<BootReport, BootError> {
    let mut factory_seen_ns = None;
    let mut boots_sent = 0;
    let mut link_attempts = 0;

    if cfg.factory_wait_ns > 0 {
        let (seen, already_main) = wait_for_factory_endpoint(link, clock, cfg, &mut link_attempts);
        if let Some(report) = already_main {
            return Ok(report);
        }
        factory_seen_ns = seen;
    }

    loop {
        // Never reconfigure the FPGA behind a live endpoint.
        link.teardown();
        spi.write(&boot_frame(cfg.slot))?;
        let boot_sent_ns = clock.now_ns();
        boots_sent += 1;
        if boots_sent == 1 {
            on_first_boot_wait(clock);
        }
        let waited = clock.now_ns().saturating_sub(boot_sent_ns);
        if waited < cfg.boot_wait_ns {
            clock.wait(cfg.boot_wait_ns - waited);
        }
        if !link_with_retries(link, clock, cfg.link_retry_ns, cfg.link_timeout_ns, &mut link_attempts) {
            return Err(BootError::LinkTimeout { boots_sent });
        }
        let version = link.read_reg(REG_VERSION);
        if version == cfg.expected_version {
            return Ok(BootReport {
                version,
                boots_sent,
                link_attempts,
                factory_seen_ns,
                boot_sent_ns: Some(boot_sent_ns),
                main_link_ns: clock.now_ns(),
            });
        }
        if boots_sent > cfg.max_repeats {
            return Err(BootError::WrongVersion { version, boots_sent });
        }
    }
}

/// BOOT, link, version check; on a wrong version teardown, BOOT again (at most `max_repeats`).
/// On success the link is up and BAR1 mapped.
pub fn boot<S: SpiBus, L: FpgaLink, C: Clock>(spi: &mut S, link: &mut L, clock: &C, cfg: &BootConfig) -> Result<BootReport, BootError> {
    boot_with_wait(spi, link, clock, cfg, |_| {})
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
        assert_eq!(r, BootReport {
            version: VERSION_MAIN,
            boots_sent: 1,
            link_attempts: 1,
            factory_seen_ns: None,
            boot_sent_ns: Some(0),
            main_link_ns: 2_000_000_000,
        });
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

    #[test]
    fn waits_for_factory_endpoint_before_first_boot_and_overlaps_boot_wait() {
        let sim = Sim::new();
        sim.st().link_fails = 3; // factory image brings up PCIe on the 4th poll
        let (mut spi, mut link, clock) = (sim.spi(), sim.link(), SimClock::default());
        let cfg = BootConfig { factory_wait_ns: 10_000_000_000, ..BootConfig::default() };
        let r = boot_with_wait(&mut spi, &mut link, &clock, &cfg, |clk| clk.wait(2_500_000_000)).unwrap();
        assert_eq!(r.version, VERSION_MAIN);
        assert_eq!(r.boots_sent, 1, "factory endpoint was awake so 1 BOOT succeeded");
        assert_eq!(r.link_attempts, 5, "4 attempts waiting for factory + 1 after BOOT");
        assert_eq!(r.factory_seen_ns, Some(600_000_000));
        assert_eq!(r.boot_sent_ns, Some(600_000_000));
        assert_eq!(r.main_link_ns - r.boot_sent_ns.unwrap(), 2_500_000_000, "boot wait overlapped without extra sleep");
        assert!(!sim.st().boot_while_link_up);

        // Silent factory image (no PCIe link within factory_wait_ns) still gets a BOOT without overshooting deadline.
        let sim = Sim::new();
        sim.st().link_fails = u32::MAX;
        let (mut spi, mut link, clock) = (sim.spi(), sim.link(), SimClock::default());
        let cfg = BootConfig { factory_wait_ns: 350_000_000, link_timeout_ns: 400_000_000, ..BootConfig::default() };
        assert_eq!(boot(&mut spi, &mut link, &clock, &cfg), Err(BootError::LinkTimeout { boots_sent: 1 }));
        assert_eq!(sim.st().spi_frames.len(), 1);

        // If the main image is already running during factory_wait, no BOOT is sent.
        let sim = Sim::new();
        sim.st().image_main = true;
        let (mut spi, mut link, clock) = (sim.spi(), sim.link(), SimClock::default());
        let cfg = BootConfig { factory_wait_ns: 1_000_000_000, ..BootConfig::default() };
        let r = boot(&mut spi, &mut link, &clock, &cfg).unwrap();
        assert_eq!(r.boots_sent, 0);
        assert_eq!(r.boot_sent_ns, None);
        assert_eq!(r.factory_seen_ns, None);
        assert!(sim.st().spi_frames.is_empty());
    }

    #[test]
    fn factory_wait_accepts_other_revisions_and_ignores_invalid_reads() {
        struct VersionSeqLink<I> {
            inner: crate::mock::SimLink,
            sim: alloc::rc::Rc<core::cell::RefCell<crate::mock::SimState>>,
            factory_versions: I,
        }
        impl<I: Iterator<Item = u32>> FpgaLink for VersionSeqLink<I> {
            fn bring_up(&mut self) -> Result<(), LinkError> {
                self.inner.bring_up()
            }
            fn teardown(&mut self) {
                self.inner.teardown();
            }
            fn read_reg(&mut self, reg: u32) -> u32 {
                if reg == REG_VERSION && !self.sim.borrow().image_main {
                    if let Some(v) = self.factory_versions.next() {
                        return v;
                    }
                }
                self.inner.read_reg(reg)
            }
        }

        // 0 and u32::MAX keep polling; 0xe108_0313 immediately triggers 1 BOOT.
        let sim = Sim::new();
        let mut spi = sim.spi();
        let mut link = VersionSeqLink {
            inner: sim.link(),
            sim: sim.0.clone(),
            factory_versions: [0u32, u32::MAX, 0xe108_0313].into_iter(),
        };
        let clock = SimClock::default();
        let cfg = BootConfig { factory_wait_ns: 10_000_000_000, ..BootConfig::default() };
        let r = boot(&mut spi, &mut link, &clock, &cfg).unwrap();
        assert_eq!(r.version, VERSION_MAIN);
        assert_eq!(r.boots_sent, 1);
        assert_eq!(r.link_attempts, 4);
        assert_eq!(r.factory_seen_ns, Some(400_000_000));
        assert_eq!(r.boot_sent_ns, Some(400_000_000));
        assert!(!sim.st().boot_while_link_up);

        // Persistent 0 / u32::MAX never claims factory_seen_ns and waits out factory_wait_ns before BOOT.
        let sim = Sim::new();
        let mut spi = sim.spi();
        let mut link = VersionSeqLink {
            inner: sim.link(),
            sim: sim.0.clone(),
            factory_versions: [0u32, u32::MAX, 0].into_iter(),
        };
        let clock = SimClock::default();
        let cfg = BootConfig { factory_wait_ns: 400_000_000, ..BootConfig::default() };
        let r = boot(&mut spi, &mut link, &clock, &cfg).unwrap();
        assert_eq!(r.version, VERSION_MAIN);
        assert_eq!(r.boots_sent, 1);
        assert_eq!(r.factory_seen_ns, None);
        assert_eq!(r.boot_sent_ns, Some(400_000_000));
    }
}
