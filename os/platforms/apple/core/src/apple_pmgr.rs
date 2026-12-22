//! Pure-safe Apple Silicon PMGR power-domain and `ARST` reset sequencing (`M1..M5`).
//!
//! Operates over [`PmgrBus`] and [`makepad_os_core::drv::Clock`] so hardware bring-up code stays `#![no_std]`
//! and `#![forbid(unsafe_code)]` while host unit tests run directly against a mock register bank.
#![forbid(unsafe_code)]

use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;

/// PMGR power-state (`PS`) register fields common to M1..M5 (`apple_hw::pmgr_power_on`).
pub const PMGR_PS_MANUAL_MASK: u32 = 0x0f;
pub const PMGR_PS_ACTUAL_MASK: u32 = 0xf0;
pub const PMGR_PS_ACTIVE: u32 = 0x0f;
pub const PMGR_PS_ACTUAL_ACTIVE: u32 = 0xf0;
pub const PMGR_PS_OFF: u32 = 0x00;
pub const PMGR_PS_DEV_DISABLE_MASK: u32 = 0x300;
pub const PMGR_PS_INHIBITED_MASK: u32 = (1 << 31) | (3 << 10);
pub const PMGR_PS_AUTO_PM_EN: u32 = 1 << 28;
pub const PMGR_PS_RESET: u32 = 1 << 31;

/// FPAG clock-protection slice register offset (`base + 0x140 + (slice - 1) * 0x40`, bit 4).
pub const FPAG_SLICE_BASE_OFF: u64 = 0x140;
pub const FPAG_SLICE_STRIDE: u64 = 0x40;
pub const FPAG_CLOCK_PROTECT_BIT: u32 = 1 << 4;

pub const PMGR_DEFAULT_TIMEOUT_NS: u64 = 50_000_000;
const PMGR_POLL_STEP_NS: u64 = 10_000;
/// `ARST` assert time: the AVD hang-recovery hold (`apple-m4-avd-decode.md` §4.3.5), well past
/// the ≥10 µs reset minimum, so it suits every media domain sharing this pulse.
pub const ARST_HOLD_NS: u64 = 100_000;

/// Safe abstraction over absolute PMGR/FPAG 32-bit physical register accesses.
pub trait PmgrBus {
    fn read_u32(&self, pa: u64) -> Result<u32, HalError>;
    fn write_u32(&self, pa: u64, val: u32) -> Result<(), HalError>;
}

/// Powers on a single PMGR power-state register (target state `0xf`, clearing `AUTO_PM_EN` and
/// disable bits) and waits until `ACTUAL_PS == 0xf`. Rejects firmware-inhibited domains.
pub fn power_on_ps(bus: &impl PmgrBus, clock: &impl Clock, ps_reg_pa: u64) -> Result<(), HalError> {
    let v = bus.read_u32(ps_reg_pa)?;
    if v & PMGR_PS_INHIBITED_MASK != 0 {
        return Err(HalError::Unsupported);
    }
    if v & (PMGR_PS_AUTO_PM_EN | PMGR_PS_ACTUAL_MASK | PMGR_PS_MANUAL_MASK) == (PMGR_PS_ACTUAL_ACTIVE | PMGR_PS_ACTIVE) {
        return Ok(());
    }
    let next = (v & !(PMGR_PS_AUTO_PM_EN | PMGR_PS_DEV_DISABLE_MASK | PMGR_PS_MANUAL_MASK)) | PMGR_PS_ACTIVE;
    bus.write_u32(ps_reg_pa, next)?;
    wait_ps(bus, clock, ps_reg_pa, PMGR_PS_ACTUAL_MASK, PMGR_PS_ACTUAL_ACTIVE)
}

/// Powers off a single PMGR power-state register (target state `0x0`) and waits for `ACTUAL_PS == 0x0`.
pub fn power_off_ps(bus: &impl PmgrBus, clock: &impl Clock, ps_reg_pa: u64) -> Result<(), HalError> {
    let v = bus.read_u32(ps_reg_pa)?;
    if v & PMGR_PS_INHIBITED_MASK != 0 {
        return Err(HalError::Unsupported);
    }
    let next = v & !(PMGR_PS_AUTO_PM_EN | PMGR_PS_MANUAL_MASK);
    bus.write_u32(ps_reg_pa, next)?;
    wait_ps(bus, clock, ps_reg_pa, PMGR_PS_ACTUAL_MASK, 0)
}

/// Powers on a parent-first PMGR dependency chain (as returned by `AdtView::resolve_pmgr_chain_all`).
pub fn power_on_chain(bus: &impl PmgrBus, clock: &impl Clock, chain: &[u64]) -> Result<(), HalError> {
    for &ps_pa in chain {
        if ps_pa != 0 {
            power_on_ps(bus, clock, ps_pa)?;
        }
    }
    Ok(())
}

/// Powers off a PMGR chain in reverse (child-first) order.
pub fn power_off_chain(bus: &impl PmgrBus, clock: &impl Clock, chain: &[u64]) -> Result<(), HalError> {
    for &ps_pa in chain.iter().rev() {
        if ps_pa != 0 {
            power_off_ps(bus, clock, ps_pa)?;
        }
    }
    Ok(())
}

/// Pulses PMGR `ARST` (`bit 31` RESET) on an active power domain (`function-avd_reset`,
/// `function-device_reset`), then waits for the domain to settle back to `ACTUAL_PS == 0xf`.
pub fn pulse_arst_reset(bus: &impl PmgrBus, clock: &impl Clock, ps_reg_pa: u64) -> Result<(), HalError> {
    power_on_ps(bus, clock, ps_reg_pa)?;
    let cur = bus.read_u32(ps_reg_pa)?;
    bus.write_u32(ps_reg_pa, cur | PMGR_PS_RESET)?;
    clock.wait(ARST_HOLD_NS);
    bus.write_u32(ps_reg_pa, (cur & !PMGR_PS_RESET) | PMGR_PS_ACTIVE)?;
    wait_ps(bus, clock, ps_reg_pa, PMGR_PS_ACTUAL_MASK, PMGR_PS_ACTUAL_ACTIVE)
}

/// Sets or clears bit 4 of an FPAG clock-protection slice register for a media DART.
pub fn set_fpag_clock_protect(bus: &impl PmgrBus, fpag_base: u64, slice: u32, enable: bool) -> Result<(), HalError> {
    if fpag_base == 0 || slice == 0 {
        return Ok(());
    }
    let reg_pa = fpag_base + FPAG_SLICE_BASE_OFF + u64::from(slice - 1) * FPAG_SLICE_STRIDE;
    let cur = bus.read_u32(reg_pa)?;
    if matches!(cur, 0xdead_beef | 0xabad_1dea | 0xffff_ffff) {
        return Ok(());
    }
    let next = if enable { cur | FPAG_CLOCK_PROTECT_BIT } else { cur & !FPAG_CLOCK_PROTECT_BIT };
    if next == cur {
        return Ok(());
    }
    bus.write_u32(reg_pa, next)
}

fn wait_ps(bus: &impl PmgrBus, clock: &impl Clock, ps_reg_pa: u64, mask: u32, expected: u32) -> Result<(), HalError> {
    let start = clock.now_ns();
    loop {
        if (bus.read_u32(ps_reg_pa)? & mask) == expected {
            return Ok(());
        }
        if clock.now_ns().wrapping_sub(start) >= PMGR_DEFAULT_TIMEOUT_NS {
            return if (bus.read_u32(ps_reg_pa)? & mask) == expected {
                Ok(())
            } else {
                Err(HalError::Io)
            };
        }
        clock.wait(PMGR_POLL_STEP_NS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct MockPmgr {
        regs: RefCell<BTreeMap<u64, u32>>,
        log: RefCell<Vec<(u64, u32)>>,
        auto_ack: bool,
    }

    impl MockPmgr {
        fn new(auto_ack: bool) -> Self {
            Self { regs: RefCell::new(BTreeMap::new()), log: RefCell::new(Vec::new()), auto_ack }
        }
        fn set(&self, pa: u64, val: u32) {
            self.regs.borrow_mut().insert(pa, val);
        }
    }

    impl PmgrBus for MockPmgr {
        fn read_u32(&self, pa: u64) -> Result<u32, HalError> {
            Ok(self.regs.borrow().get(&pa).copied().unwrap_or(0))
        }
        fn write_u32(&self, pa: u64, val: u32) -> Result<(), HalError> {
            self.log.borrow_mut().push((pa, val));
            let stored = if self.auto_ack {
                (val & !PMGR_PS_ACTUAL_MASK) | ((val & PMGR_PS_MANUAL_MASK) << 4)
            } else {
                val
            };
            self.regs.borrow_mut().insert(pa, stored);
            Ok(())
        }
    }

    struct MockClock(Cell<u64>);
    impl Clock for MockClock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait(&self, ns: u64) {
            self.0.set(self.0.get().saturating_add(ns));
        }
    }

    #[test]
    fn powers_chain_parent_first_and_pulses_arst() {
        let pmgr = MockPmgr::new(true);
        let clk = MockClock(Cell::new(0));
        let chain = [0x3_8070_0308, 0x3_8070_8000, 0x3_8070_8008];
        pmgr.set(chain[0], PMGR_PS_AUTO_PM_EN);

        power_on_chain(&pmgr, &clk, &chain).unwrap();
        let writes = pmgr.log.borrow().clone();
        assert_eq!(writes, std::vec![(chain[0], 0xf), (chain[1], 0xf), (chain[2], 0xf)]);

        pmgr.log.borrow_mut().clear();
        let t0 = clk.now_ns();
        pulse_arst_reset(&pmgr, &clk, 0x3_8070_0580).unwrap();
        let rw = pmgr.log.borrow().clone();
        assert_eq!(rw[0], (0x3_8070_0580, 0xf));
        assert_eq!(rw[1].1 & PMGR_PS_RESET, PMGR_PS_RESET);
        assert_eq!(rw[2].1 & (PMGR_PS_RESET | PMGR_PS_MANUAL_MASK), 0xf);
        assert_eq!(ARST_HOLD_NS, 100_000);
        assert!(clk.now_ns() - t0 >= ARST_HOLD_NS);

        // Inhibited domain must fail cleanly without touching the register.
        pmgr.set(0x3_8070_0900, 1 << 10);
        assert_eq!(power_on_ps(&pmgr, &clk, 0x3_8070_0900), Err(HalError::Unsupported));

        // FPAG slice 10 -> base + 0x140 + 9*0x40 = base + 0x380.
        pmgr.log.borrow_mut().clear();
        set_fpag_clock_protect(&pmgr, 0x3_8079_c000, 10, true).unwrap();
        assert_eq!(pmgr.log.borrow()[0], (0x3_8079_c380, FPAG_CLOCK_PROTECT_BIT));
    }
}
