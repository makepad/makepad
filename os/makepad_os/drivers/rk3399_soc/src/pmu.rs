//! The RK3399 PMU's power domains and bus-idle handshakes, and the USB3 controllers' readiness.
//!
//! `PMU_PWRDN_CON` and `PMU_BUS_IDLE_REQ` are plain 32-bit registers, not hiword-masked: every
//! change is a read-modify-write, so two drivers powering up their domains at once can put back
//! a bit the other just cleared. Every change goes through [`power_up_and_unidle`] under one
//! lock the caller owns (the kernel's `PMU_LOCK`).
//!
//! An access to a block whose domain is off, whose bus is idled, whose clock is gated or which is
//! held in reset stalls the bus without an exception: the core hangs until the watchdog. So a
//! driver reads back power, bus idle, clocks and reset before its first register access, and
//! leaves the block alone when any of them did not take.

use crate::cru_grf::{hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_SOFTRST_CON0, PMU_BASE};
use crate::mmio::{poll_until, MmioSpace};
use makepad_os_core::sync::TicketSpinLock;

/// PMU register offsets: power-domain control and status, bus-idle request, status and ack.
pub const PMU_PWRDN_CON: u64 = 0x14;
pub const PMU_PWRDN_ST: u64 = 0x18;
pub const PMU_BUS_IDLE_REQ: u64 = 0x60;
pub const PMU_BUS_IDLE_ST: u64 = 0x64;
pub const PMU_BUS_IDLE_ACK: u64 = 0x68;
/// The longest a domain may take to power up, and its bus to leave idle: 20 ms each.
pub const PMU_POLL_US: u64 = 20_000;

/// Power domains in `PMU_PWRDN_CON` / `PMU_PWRDN_ST` (1 = off).
pub const PD_GPU: u32 = 1 << 15;
pub const PD_VIO: u32 = 1 << 20;
pub const PD_VO: u32 = 1 << 21;
pub const PD_HDCP: u32 = 1 << 24;
pub const PD_GMAC: u32 = 1 << 25;
/// The USB3 domain (`RK3399_PD_USB3`); to be confirmed against a live readback.
pub const PD_USB3: u32 = 1 << 27;
/// Bus-idle bits in `PMU_BUS_IDLE_REQ` / `_ST` / `_ACK` (1 = idle requested / idle).
pub const IDLE_GPU: u32 = 1 << 0;
pub const IDLE_GMAC: u32 = 1 << 23;
/// The USB3 bus; to be confirmed against a live readback.
pub const IDLE_USB3: u32 = 1 << 25;

/// `CRU_SOFTRST_CON18`: the AXI resets of the USB3 controllers (`SRST_A_USB3_OTG0` at
/// `0xfe80_0000`, `SRST_A_USB3_OTG1` at `0xfe90_0000`).
pub const SRST_CON18_USB3_OTG0: u16 = 1 << 5;
pub const SRST_CON18_USB3_OTG1: u16 = 1 << 6;
/// `CLKGATE_CON12`: `aclk_usb3` (0), both controllers' reference clocks (1, 2) and suspend
/// clocks (3, 4), as mainline `clk-rk3399.c` has them. A set bit gates the clock.
const USB3_GATES_CON12: u16 = 0x001f;
/// `CLKGATE_CON30`: the USB3 NoC (0), both controllers' AXI clocks (1, 2), the AXI performance
/// monitor (3) and the USB3 GRF (4).
const USB3_GATES_CON30: u16 = 0x001f;

/// Powers up the domains `pd` and takes the buses `idle` out of idle, each waited for at most
/// `PMU_POLL_US`, all under `lock`. True iff afterwards `PMU_PWRDN_ST & pd == 0` and
/// `(PMU_BUS_IDLE_ST | PMU_BUS_IDLE_ACK) & idle == 0`.
pub fn power_up_and_unidle<M: MmioSpace + ?Sized>(io: &M, lock: &TicketSpinLock<()>, pd: u32, idle: u32) -> bool {
    let _pmu = lock.lock();
    power_up_and_unidle_unlocked(io, pd, idle)
}

/// Caller serializes the shared PMU read-modify-write registers.
pub fn power_up_and_unidle_unlocked<M: MmioSpace + ?Sized>(io: &M, pd: u32, idle: u32) -> bool {
    if pd != 0 {
        io.modify32(PMU_BASE + PMU_PWRDN_CON, pd, 0);
    }
    let powered = poll_until(io, PMU_POLL_US, || io.read32(PMU_BASE + PMU_PWRDN_ST) & pd == 0).is_ok();
    if idle != 0 {
        io.modify32(PMU_BASE + PMU_BUS_IDLE_REQ, idle, 0);
    }
    let active = poll_until(io, PMU_POLL_US, || bus_idle(io) & idle == 0).is_ok();
    powered && active
}

/// The buses idle or acknowledging an idle request.
pub fn bus_idle<M: MmioSpace + ?Sized>(io: &M) -> u32 {
    io.read32(PMU_BASE + PMU_BUS_IDLE_ST) | io.read32(PMU_BASE + PMU_BUS_IDLE_ACK)
}

fn usb3_reset_bit(ctl: usize) -> Option<u16> {
    match ctl {
        0 => Some(SRST_CON18_USB3_OTG1),
        1 => Some(SRST_CON18_USB3_OTG0),
        _ => None,
    }
}

/// Readies DWC3 controller `ctl` (0: `0xfe90_0000`, the host socket; 1: `0xfe80_0000`) for its
/// first register access: its clocks ungated, `PD_USB3` powered and out of bus idle, its AXI
/// reset deasserted. True only when [`usb3_reachable`] confirms all of it by reading back. On
/// false nothing but the CRU and the PMU was touched, and the controller must not be.
pub fn usb3_prepare_and_reachable<M: MmioSpace + ?Sized>(io: &M, lock: &TicketSpinLock<()>, ctl: usize) -> bool {
    usb3_prepare_and_reachable_with(io, ctl, |pd, idle| power_up_and_unidle(io, lock, pd, idle))
}

pub fn usb3_prepare_and_reachable_with<M: MmioSpace + ?Sized>(io: &M, ctl: usize, power_up: impl FnOnce(u32, u32) -> bool) -> bool {
    let Some(srst) = usb3_reset_bit(ctl) else { return false };
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 12, hiword(USB3_GATES_CON12, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 30, hiword(USB3_GATES_CON30, 0));
    if !power_up(PD_USB3, IDLE_USB3) {
        return false;
    }
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 18, hiword(srst, 0));
    usb3_reachable(io, ctl)
}

/// Whether controller `ctl`'s registers may be accessed, by reads of the PMU and the CRU only:
/// `PD_USB3` on, its bus out of idle, its AXI reset deasserted, its clocks ungated.
pub fn usb3_reachable<M: MmioSpace + ?Sized>(io: &M, ctl: usize) -> bool {
    let Some(srst) = usb3_reset_bit(ctl) else { return false };
    let gate = |con: u64| io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * con);
    io.read32(PMU_BASE + PMU_PWRDN_ST) & PD_USB3 == 0
        && bus_idle(io) & IDLE_USB3 == 0
        && io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 18) & u32::from(srst) == 0
        && gate(12) & u32::from(USB3_GATES_CON12) == 0
        && gate(30) & u32::from(USB3_GATES_CON30) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use std::collections::BTreeMap;
    use std::sync::{Barrier, Mutex};
    use std::time::{Duration, Instant};

    const SOFTRST18: u64 = CRU_BASE + CRU_SOFTRST_CON0 + 4 * 18;
    const GATE12: u64 = CRU_BASE + CRU_CLKGATE_CON0 + 4 * 12;
    const GATE30: u64 = CRU_BASE + CRU_CLKGATE_CON0 + 4 * 30;
    /// Both DWC3 controllers' register windows.
    const DWC3: core::ops::Range<u64> = 0xfe80_0000..0xfea0_0000;

    /// The PMU as the hardware behaves (status follows control) except for bits that stay stuck,
    /// a soft reset that will not release, and a count of every DWC3 access.
    #[derive(Default)]
    struct Soc {
        stuck_pd: u32,
        stuck_idle: u32,
        stuck_srst: u32,
        dwc3_accesses: usize,
    }

    impl MockDevice for Soc {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if DWC3.contains(&addr) {
                self.dwc3_accesses += 1;
            }
            match addr {
                a if a == PMU_BASE + PMU_PWRDN_ST => Some(regs.get(PMU_BASE + PMU_PWRDN_CON) | self.stuck_pd),
                a if a == PMU_BASE + PMU_BUS_IDLE_ST || a == PMU_BASE + PMU_BUS_IDLE_ACK => {
                    Some(regs.get(PMU_BASE + PMU_BUS_IDLE_REQ) | self.stuck_idle)
                }
                SOFTRST18 => Some(regs.get(SOFTRST18) | self.stuck_srst),
                _ => None,
            }
        }
        fn write(&mut self, _regs: &mut MockRegs, addr: u64, _value: u32) -> bool {
            if DWC3.contains(&addr) {
                self.dwc3_accesses += 1;
            }
            false
        }
    }

    /// USB3 off, idled, held in reset and gated, as Linux leaves an unused port.
    fn soc(dev: Soc) -> MockMmio<Soc> {
        let m = MockMmio::with_device(dev);
        m.hiword_range(CRU_BASE, 0x1000);
        m.set(PMU_BASE + PMU_PWRDN_CON, PD_USB3 | PD_GPU);
        m.set(PMU_BASE + PMU_BUS_IDLE_REQ, IDLE_USB3 | IDLE_GPU);
        m.set(SOFTRST18, u32::from(SRST_CON18_USB3_OTG0 | SRST_CON18_USB3_OTG1));
        m.set(GATE12, 0x01ff); // bit 6 and up: PCIe and others, not USB3's
        m.set(GATE30, 0x001f);
        m
    }

    #[test]
    fn dwc3_usb_refuses_mmio_when_pd_usb3_off() {
        let lock = TicketSpinLock::new(());
        let cases = [
            ("PD_USB3 stays off", Soc { stuck_pd: PD_USB3, ..Soc::default() }),
            ("the USB3 bus stays idle", Soc { stuck_idle: IDLE_USB3, ..Soc::default() }),
            ("the AXI reset stays asserted", Soc { stuck_srst: u32::from(SRST_CON18_USB3_OTG1), ..Soc::default() }),
        ];
        for (what, dev) in cases {
            let m = soc(dev);
            assert!(!usb3_prepare_and_reachable(&m, &lock, 0), "{what}: must fail closed");
            assert_eq!(m.dev.borrow().dwc3_accesses, 0, "{what}: no DWC3 register was read or written");
            assert!(m.writes().iter().all(|(a, _)| !DWC3.contains(a)), "{what}: the write log has no DWC3 address");
            assert!(!lock.is_locked(), "{what}: the PMU lock is released");
        }
        assert!(!usb3_prepare_and_reachable(&soc(Soc::default()), &lock, 2), "an unknown controller is refused");

        let m = soc(Soc::default());
        assert!(usb3_prepare_and_reachable(&m, &lock, 0), "a domain that powers up is reachable");
        assert_eq!(m.get(PMU_BASE + PMU_PWRDN_CON), PD_GPU, "only PD_USB3 was powered up");
        assert_eq!(m.get(PMU_BASE + PMU_BUS_IDLE_REQ), IDLE_GPU, "only the USB3 bus left idle");
        assert_eq!(m.get(SOFTRST18), u32::from(SRST_CON18_USB3_OTG0), "only OTG1's reset was released");
        assert_eq!(m.writes_to(GATE12), [hiword(0x001f, 0)], "CLKGATE_CON12: only the USB3 clocks (bits 0..4) are ungated");
        assert_eq!(m.get(GATE12), 0x01e0, "CLKGATE_CON12 bits 5.. are left as they were");
        assert_eq!(m.dev.borrow().dwc3_accesses, 0, "preparing never touches the controller itself");
    }

    /// A PMU shared by threads: status follows control at once, and a read of a control register
    /// stalls so that two unserialized read-modify-writes overlap.
    struct SharedPmu {
        regs: Mutex<BTreeMap<u64, u32>>,
        start: Instant,
    }

    impl MmioSpace for SharedPmu {
        fn read32(&self, addr: u64) -> u32 {
            let ctl = match addr {
                a if a == PMU_BASE + PMU_PWRDN_ST => PMU_BASE + PMU_PWRDN_CON,
                a if a == PMU_BASE + PMU_BUS_IDLE_ST || a == PMU_BASE + PMU_BUS_IDLE_ACK => PMU_BASE + PMU_BUS_IDLE_REQ,
                a => a,
            };
            let v = self.regs.lock().unwrap().get(&ctl).copied().unwrap_or(0);
            if ctl == addr {
                std::thread::sleep(Duration::from_millis(2));
            }
            v
        }
        fn write32(&self, addr: u64, value: u32) {
            self.regs.lock().unwrap().insert(addr, value);
        }
        fn delay_us(&self, us: u64) {
            std::thread::sleep(Duration::from_micros(us));
        }
        fn now_us(&self) -> u64 {
            self.start.elapsed().as_micros() as u64
        }
    }

    #[test]
    fn pmu_power_up_serialized() {
        let pmu = SharedPmu { regs: Mutex::new(BTreeMap::new()), start: Instant::now() };
        let all_pd = PD_VIO | PD_VO | PD_HDCP | PD_USB3 | PD_GPU;
        let all_idle = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 22) | IDLE_USB3 | IDLE_GPU;
        pmu.write32(PMU_BASE + PMU_PWRDN_CON, all_pd);
        pmu.write32(PMU_BASE + PMU_BUS_IDLE_REQ, all_idle);
        let lock = TicketSpinLock::new(());
        let both = Barrier::new(2);
        let display = (PD_VIO | PD_VO | PD_HDCP, (1 << 17) | (1 << 18) | (1 << 19) | (1 << 22));
        let usb = (PD_USB3, IDLE_USB3);
        let ok = std::thread::scope(|s| {
            let run = |(pd, idle): (u32, u32)| {
                both.wait();
                power_up_and_unidle(&pmu, &lock, pd, idle)
            };
            let a = s.spawn(move || run(display));
            let b = s.spawn(move || run(usb));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_eq!(ok, (true, true), "both power-ups report their domains on");
        assert_eq!(pmu.read32(PMU_BASE + PMU_PWRDN_ST), PD_GPU, "both domains' bits stay cleared; PD_GPU untouched");
        assert_eq!(bus_idle(&pmu), IDLE_GPU, "both buses stay out of idle; the GPU's untouched");
    }
}
