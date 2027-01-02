//! Rockchip RK3399 SoC drivers for MakepadOS, as on the Rigol DHO900 oscilloscope.
//!
//! Every block is reached through `mmio::MmioSpace`, so the register sequences, state machines
//! and calculations here run unchanged against the hardware (kernel's `PhysMmio`) and against
//! the deterministic `MockMmio` of the host tests.
//!
//! Written from the RK3399 TRM register maps, the Synopsys DesignWare block documentation, the
//! SD Physical Layer Simplified Specification and the board's device tree.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod boot_control;
pub mod cpu;
pub mod cru_grf;
pub mod dwmmc;
pub mod ext4_pinned;
pub mod gpio;
pub mod i2c;
pub mod irq_line;
pub mod mmio;
pub mod opp;
pub mod pmu;
pub mod rk808_rtc;
pub mod spi;
pub mod trng;
pub mod tsadc_pwm_wdt;
pub mod uart;

use makepad_os_core::hal::HalError;

/// The `compatible` this driver binds to.
pub const DTB_COMPATIBLE: &str = "rockchip,rk3399";

/// What a block driver reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocError {
    /// The hardware did not reach the expected state in time.
    Timeout,
    /// An I2C target did not acknowledge.
    Nak,
    /// A transfer failed (bus error, FIFO over/underrun).
    Io,
    /// A CRC check failed on the wire.
    Crc,
    /// No card, no device, nothing answering.
    NoDevice,
    /// The caller asked for something out of range.
    InvalidArg,
    /// The operation is refused by policy (a write to a protected partition).
    ReadOnly,
    /// On-media data does not have the expected structure.
    Corrupt,
}

impl From<SocError> for HalError {
    fn from(e: SocError) -> Self {
        match e {
            SocError::InvalidArg => HalError::InvalidArg,
            SocError::ReadOnly => HalError::Unsupported,
            SocError::NoDevice => HalError::NotFound,
            SocError::Corrupt => HalError::Corrupt,
            SocError::Timeout | SocError::Nak | SocError::Io | SocError::Crc => HalError::Io,
        }
    }
}

pub type SocResult<T> = Result<T, SocError>;

// Host checks of the actual EL1 instruction sites. A simulated interrupt
// controller cannot observe the ordering of ARM barriers in these paths.
#[cfg(test)]
mod kernel_ordering {
    #[test]
    fn rk3399_mmu_dsb_before_publish_test() {
        let mmu = include_str!("../../../../../kernel/src/arch/arm64/board/rk3399/mmu.rs");
        let body = mmu.split_once("unsafe fn publish(").unwrap().1.split_once("\n}").unwrap().0;
        assert!(body.find("dsb_ishst();").unwrap() < body.find("entry.write_volatile(desc)").unwrap());
        assert!(mmu.split_once("fn dsb_ishst()").unwrap().1.split_once("\n}").unwrap().0.contains("asm!(\"dsb ishst\""));
        // Only invalid or retained descriptors can bypass publication.
        for write in mmu.split(".write_volatile(").skip(1) {
            assert!(write.starts_with("0)") || write.starts_with("retained_desc(") || write.starts_with("desc)"));
        }
        for kind in ["table_desc(next)", "page_desc(pa, flags)", "desc | if owned", "block_desc(p, flags)"] {
            assert!(mmu.contains(&format!("publish(e, {kind}")), "{kind}");
        }
    }

    #[test]
    fn gicv3_unexpected_level_irq_masked_before_eoi_test() {
        let irq = include_str!("../../../../../kernel/src/arch/arm64/irq.rs");
        let handler = irq.split_once("pub fn handle_irq(").unwrap().1;
        let drain = handler.split_once("drain_bounded(").unwrap().1;
        // The shared dispatcher must end the exact token returned by ack, even
        // when it extracts a narrower INTID for the match (GICv2 SGIs).
        let (token, body) = drain.split_once("gic.ack(), |").unwrap().1.split_once('|').unwrap();
        let (before_eoi, args) = body.split_once("gic.eoi(").unwrap();
        assert_eq!(args.split_once(')').unwrap().0.trim(), token.trim());
        let fallback = before_eoi.split_once("TIMER_PPI_INTID =>").unwrap().1.split_once("_ => {").unwrap().1;
        let mask = fallback.find("gic.disable(id)").unwrap();
        assert!(mask < fallback.find("asm!(\"dsb sy\"").unwrap());
        let disable = irq.split_once("fn disable(").unwrap().1.split_once("fn send_ipi(").unwrap().0;
        assert!(disable.contains("GICR_SGI_FRAME, GICD_ICENABLER"));
        assert!(disable.contains("self.gicd, GICD_ICENABLER"));
    }

    #[test]
    fn gic_drain_completes_each_raw_ack_before_the_next() {
        use core::cell::Cell;
        use makepad_os_core::safe_hw::drain_bounded;

        // Same SGI from two different CPUs, followed by a level interrupt.
        let tokens = [(2u32 << 10) | 1, (5 << 10) | 1, 45];
        let mut pending = tokens.into_iter();
        let active = Cell::new(None);
        let mut completed = Vec::new();
        let handled = drain_bounded(32, || {
            assert_eq!(active.get(), None, "next IAR read before EOI");
            let token = pending.next();
            active.set(token);
            token
        }, |raw| {
            assert_eq!(active.take(), Some(raw));
            completed.push(raw);
        });
        assert_eq!(handled, tokens.len());
        assert_eq!(completed, tokens);
    }
}
