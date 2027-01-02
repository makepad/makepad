#![forbid(unsafe_code)]
//! The RK3399 PMU's power domains and bus-idle handshakes, and the readiness of the USB3
//! controllers and the video codec block.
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
//!
//! A bus-idle request is no way to stop a master for a kexec either. On the DHO900 the GPU and
//! VOP idle handshakes complete, but the next access to an unrelated block (the CRU, the GMAC)
//! stalls until a watchdog reset that can leave the secondary cores powered up behind PSCI, so
//! the next kernel cannot start them.

use crate::cru_grf::{hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE, PMU_BASE};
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
pub const PD_TCPC1: u32 = 1 << 9;
pub const PD_GPU: u32 = 1 << 15;
/// The VPU: video encoder, decoder and their MMU.
pub const PD_VCODEC: u32 = 1 << 16;
pub const PD_VIO: u32 = 1 << 20;
pub const PD_VO: u32 = 1 << 21;
pub const PD_HDCP: u32 = 1 << 24;
pub const PD_GMAC: u32 = 1 << 25;
/// The USB3 controller power domain.
pub const PD_USB3: u32 = 1 << 27;
/// Bus-idle bits in `PMU_BUS_IDLE_REQ` / `_ST` / `_ACK` (1 = idle requested / idle).
pub const IDLE_GPU: u32 = 1 << 0;
pub const IDLE_VCODEC: u32 = 1 << 3;
pub const IDLE_GMAC: u32 = 1 << 23;
pub const IDLE_USB3: u32 = 1 << 12;

/// USB3 NoC, GRF and controller resets in CRU_SOFTRST_CON18.
pub const SRST_CON18_USB3_NOC: u16 = 1 << 4;
pub const SRST_CON18_USB3_GRF: u16 = 1 << 7;
pub const SRST_CON18_USB3_OTG0: u16 = 1 << 5;
pub const SRST_CON18_USB3_OTG1: u16 = 1 << 6;
pub const GRF_USB20_PHY1_CON0: u64 = 0xE460;
pub const CLKGATE_CON6_USB2PHY1_REF: u16 = 1 << 6;
pub const CLKGATE_CON6_UPHY1_TCPDPHY_REF: u16 = 1 << 8;
pub const SRST_CON9_UPHY1_TCPHY: u16 = (1 << 12) | (1 << 13);
pub const SRST_CON20_UPHY1_TCPHY_APB: u16 = 1 << 13;
pub const GRF_USB3OTG1_CON1: u64 = 0x2444;
pub const GRF_USB3OTG1_HOST_DISABLE: u16 = 1 << 0;
pub const GRF_USB3OTG1_HOST_PORT: u16 = 1 << 12;
pub const GRF_USB3PHY1_CON0: u64 = 0xE58C;
pub const GRF_USB3PHY1_USB3TOUSB2_EN: u16 = 1 << 3;
pub const GRF_USB3PHY1_STATUS1: u64 = 0xE5C0;
pub const GRF_USB3PHY1_PIPE_NOT_READY: u32 = 1 << 16;
/// `CLKGATE_CON12`: `aclk_usb3` (0), both controllers' reference clocks (1, 2) and suspend
/// clocks (3, 4) (RK3399 TRM V1.3 part 1, `CRU_CLKGATE_CON12`). A set bit gates the clock.
const USB3_GATES_CON12: u16 = 0x001f;
/// `CLKGATE_CON30`: the USB3 NoC (0), both controllers' AXI clocks (1, 2), the AXI performance
/// monitor (3) and the USB3 GRF (4).
const USB3_GATES_CON30: u16 = 0x001f;

/// The VPU's clocks and resets (`docs/hw-specs/rk3399-vepu-rga2.md` §1.3). `CLKSEL_CON7`: `aclk`
/// is GPLL / 2 = 400 MHz, and `hclk` a quarter of that.
const VCODEC_CLKSEL_CON7: (u16, u16) = (0x1fdf, 0x0341);
/// `CLKGATE_CON4`: the `aclk` and `hclk` sources.
const VCODEC_GATES_CON4: u16 = 0x0003;
/// `CLKGATE_CON17`: `aclk` and `hclk`, each with its NoC side.
const VCODEC_GATES_CON17: u16 = 0x000f;
/// `SOFTRST_CON5`: the block's AXI and AHB resets (1, 3) and their NoC sides (0, 2).
const VCODEC_RESETS_CON5: u16 = 0x000f;
const VCODEC_BLOCK_RESETS_CON5: u16 = 0x000a;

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
        if poll_until(io, PMU_POLL_US, || io.read32(PMU_BASE + PMU_PWRDN_ST) & pd == 0).is_err() {
            return false;
        }
    }
    if idle != 0 {
        io.modify32(PMU_BASE + PMU_BUS_IDLE_REQ, idle, 0);
    }
    poll_until(io, PMU_POLL_US, || bus_idle(io) & idle == 0).is_ok()
}

/// The buses idle or acknowledging an idle request.
pub fn bus_idle<M: MmioSpace + ?Sized>(io: &M) -> u32 {
    io.read32(PMU_BASE + PMU_BUS_IDLE_ST) | io.read32(PMU_BASE + PMU_BUS_IDLE_ACK)
}

fn usb3_reset_mask(ctl: usize) -> Option<u16> {
    match ctl {
        0 => Some(SRST_CON18_USB3_NOC | SRST_CON18_USB3_GRF | SRST_CON18_USB3_OTG1),
        1 => Some(SRST_CON18_USB3_NOC | SRST_CON18_USB3_GRF | SRST_CON18_USB3_OTG0),
        _ => None,
    }
}

/// Readies DWC3 controller `ctl` (0: `0xfe90_0000`, the host socket; 1: `0xfe80_0000`) for its
/// first register access: its clocks ungated, `PD_USB3` powered and out of bus idle, its AXI
/// reset deasserted. True only when [`usb3_reachable`] confirms all of it by reading back. On
/// false only the CRU, GRF and PMU may have been touched, and the controller must not be.
pub fn usb3_prepare_and_reachable<M: MmioSpace + ?Sized>(io: &M, lock: &TicketSpinLock<()>, ctl: usize) -> bool {
    usb3_prepare_and_reachable_with(io, ctl, |pd, idle| power_up_and_unidle(io, lock, pd, idle))
}

pub fn usb3_prepare_and_reachable_with<M: MmioSpace + ?Sized>(io: &M, ctl: usize, power_up: impl FnOnce(u32, u32) -> bool) -> bool {
    usb3_prepare_with(io, ctl, power_up).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usb3PhyMode {
    SuperSpeed,
    Usb2Fallback,
}

/// Check the Type-C PHY's power, clock, resets, routing and PIPE status before using SuperSpeed.
pub fn tcphy1_pipe_ready<M: MmioSpace + ?Sized>(io: &M) -> bool {
    io.read32(PMU_BASE + PMU_PWRDN_ST) & PD_TCPC1 == 0
        && io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 6) & u32::from(CLKGATE_CON6_UPHY1_TCPDPHY_REF) == 0
        && io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 9) & u32::from(SRST_CON9_UPHY1_TCPHY) == 0
        && io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 20) & u32::from(SRST_CON20_UPHY1_TCPHY_APB) == 0
        && io.read32(GRF_BASE + GRF_USB3PHY1_CON0) & u32::from(GRF_USB3PHY1_USB3TOUSB2_EN) == 0
        && io.read32(GRF_BASE + GRF_USB3PHY1_STATUS1) & GRF_USB3PHY1_PIPE_NOT_READY == 0
}

/// Select the front port's UTMI clock and pulse its OTG reset to latch the USB2-only routing.
pub fn usb3_force_usb2_fallback<M: MmioSpace + ?Sized>(io: &M, ctl: usize) -> bool {
    if ctl != 0 {
        return false;
    }
    let phy = GRF_BASE + GRF_USB3PHY1_CON0;
    let otg = GRF_BASE + GRF_USB3OTG1_CON1;
    let reset = CRU_BASE + CRU_SOFTRST_CON0 + 4 * 18;
    let srst = SRST_CON18_USB3_NOC | SRST_CON18_USB3_GRF | SRST_CON18_USB3_OTG1;
    io.write32(phy, hiword(GRF_USB3PHY1_USB3TOUSB2_EN, GRF_USB3PHY1_USB3TOUSB2_EN));
    io.write32(otg, hiword(GRF_USB3OTG1_HOST_PORT | GRF_USB3OTG1_HOST_DISABLE, GRF_USB3OTG1_HOST_DISABLE));
    io.write32(reset, hiword(SRST_CON18_USB3_OTG1, SRST_CON18_USB3_OTG1));
    io.delay_us(20);
    io.write32(reset, hiword(srst, 0));
    io.delay_us(20);
    io.read32(phy) & u32::from(GRF_USB3PHY1_USB3TOUSB2_EN) != 0
        && io.read32(otg) & u32::from(GRF_USB3OTG1_HOST_PORT | GRF_USB3OTG1_HOST_DISABLE) == u32::from(GRF_USB3OTG1_HOST_DISABLE)
        && usb3_reachable(io, 0)
}

/// Prepare the controller using only the PMU, CRU and GRF. Readback gates the first DWC3 access.
pub fn usb3_prepare_with<M: MmioSpace + ?Sized>(
    io: &M, ctl: usize, power_up: impl FnOnce(u32, u32) -> bool,
) -> Option<Usb3PhyMode> {
    let srst = usb3_reset_mask(ctl)?;
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 12, hiword(USB3_GATES_CON12, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 30, hiword(USB3_GATES_CON30, 0));
    if !power_up(PD_USB3, IDLE_USB3) {
        return None;
    }
    if ctl == 0 {
        if !u2phy1_prepare_host(io) {
            return None;
        }
        if !tcphy1_pipe_ready(io) {
            return usb3_force_usb2_fallback(io, ctl).then_some(Usb3PhyMode::Usb2Fallback);
        }
    }
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 18, hiword(srst, 0));
    usb3_reachable(io, ctl).then_some(Usb3PhyMode::SuperSpeed)
}

/// Ungate SCLK_USB2PHY1_REF and release OTG soft-suspend on the front host PHY.
pub fn u2phy1_prepare_host<M: MmioSpace + ?Sized>(io: &M) -> bool {
    let gate = CRU_BASE + CRU_CLKGATE_CON0 + 4 * 6;
    let phy = crate::cru_grf::GRF_BASE + GRF_USB20_PHY1_CON0;
    io.write32(gate, hiword(CLKGATE_CON6_USB2PHY1_REF, 0));
    if io.read32(phy) & 0x01ff != 0 {
        io.write32(phy, hiword(0x01ff, 0));
        io.delay_us(1_500);
    }
    io.read32(gate) & u32::from(CLKGATE_CON6_USB2PHY1_REF) == 0 && io.read32(phy) & 0x01ff == 0
}

/// Whether controller `ctl`'s registers may be accessed, by reads of the PMU and the CRU only:
/// `PD_USB3` on, its bus out of idle, its AXI reset deasserted, its clocks ungated.
pub fn usb3_reachable<M: MmioSpace + ?Sized>(io: &M, ctl: usize) -> bool {
    let Some(srst) = usb3_reset_mask(ctl) else { return false };
    let gate = |con: u64| io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * con);
    io.read32(PMU_BASE + PMU_PWRDN_ST) & PD_USB3 == 0
        && bus_idle(io) & IDLE_USB3 == 0
        && io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 18) & u32::from(srst) == 0
        && gate(12) & u32::from(USB3_GATES_CON12) == 0
        && gate(30) & u32::from(USB3_GATES_CON30) == 0
}

/// Readies the VPU for its first register access: clocks, power, bus idle and a reset pulse.
/// True only when [`vcodec_reachable`] confirms all of it by reading back. On false only the CRU
/// and PMU may have been touched, and the VPU must not be.
pub fn vcodec_prepare_with<M: MmioSpace + ?Sized>(io: &M, power_up: impl FnOnce(u32, u32) -> bool) -> bool {
    // The clocks come first: the bus-idle handshake needs them.
    let (mask, value) = VCODEC_CLKSEL_CON7;
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 4 * 7, hiword(mask, value));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 4, hiword(VCODEC_GATES_CON4, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 17, hiword(VCODEC_GATES_CON17, 0));
    power_up(PD_VCODEC, IDLE_VCODEC) && vcodec_reset(io)
}

/// Pulses the VPU's resets, which stops whatever it runs. Whether it is reachable afterwards.
pub fn vcodec_reset<M: MmioSpace + ?Sized>(io: &M) -> bool {
    let reset = CRU_BASE + CRU_SOFTRST_CON0 + 4 * 5;
    io.write32(reset, hiword(VCODEC_BLOCK_RESETS_CON5, VCODEC_BLOCK_RESETS_CON5));
    io.delay_us(10);
    io.write32(reset, hiword(VCODEC_RESETS_CON5, 0));
    io.delay_us(10);
    vcodec_reachable(io)
}

/// Whether the VPU's registers may be accessed, by reads of the PMU and the CRU only.
pub fn vcodec_reachable<M: MmioSpace + ?Sized>(io: &M) -> bool {
    io.read32(PMU_BASE + PMU_PWRDN_ST) & PD_VCODEC == 0
        && bus_idle(io) & IDLE_VCODEC == 0
        && io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 4) & u32::from(VCODEC_GATES_CON4) == 0
        && io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 17) & u32::from(VCODEC_GATES_CON17) == 0
        && io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 5) & u32::from(VCODEC_RESETS_CON5) == 0
}

/// The PMU and CRU registers that decide whether the VPU is reachable, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcodecState {
    pub pwrdn_con: u32,
    pub pwrdn_st: u32,
    pub idle_req: u32,
    pub idle_st: u32,
    pub idle_ack: u32,
    pub clksel7: u32,
    pub gate4: u32,
    pub gate17: u32,
    pub reset5: u32,
}

/// Reads [`VcodecState`]: safe whatever state the VPU is in.
pub fn vcodec_state<M: MmioSpace + ?Sized>(io: &M) -> VcodecState {
    let pmu = |offset| io.read32(PMU_BASE + offset);
    VcodecState {
        pwrdn_con: pmu(PMU_PWRDN_CON),
        pwrdn_st: pmu(PMU_PWRDN_ST),
        idle_req: pmu(PMU_BUS_IDLE_REQ),
        idle_st: pmu(PMU_BUS_IDLE_ST),
        idle_ack: pmu(PMU_BUS_IDLE_ACK),
        clksel7: io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 4 * 7),
        gate4: io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 4),
        gate17: io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 17),
        reset5: io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * 5),
    }
}

impl core::fmt::Display for VcodecState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f, "pwrdn={:#x}/{:#x} idle={:#x}/{:#x}/{:#x} clksel7={:#x} gate4={:#x} gate17={:#x} reset5={:#x}",
            self.pwrdn_con, self.pwrdn_st, self.idle_req, self.idle_st, self.idle_ack, self.clksel7, self.gate4, self.gate17, self.reset5,
        )
    }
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
        m.hiword_range(crate::cru_grf::GRF_BASE, 0x1_0000);
        m.set(crate::cru_grf::GRF_BASE + GRF_USB20_PHY1_CON0, 0x1d1);
        m.set(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 6, 0xffff);
        m.set(PMU_BASE + PMU_PWRDN_CON, PD_USB3 | PD_GPU);
        m.set(PMU_BASE + PMU_BUS_IDLE_REQ, IDLE_USB3 | IDLE_GPU);
        m.set(SOFTRST18, u32::from(SRST_CON18_USB3_NOC | SRST_CON18_USB3_GRF | SRST_CON18_USB3_OTG0 | SRST_CON18_USB3_OTG1));
        m.set(GATE12, 0x01ff); // bit 6 and up: PCIe and others, not USB3's
        m.set(GATE30, 0x0f1f);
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
            if m.dev.borrow().stuck_pd != 0 {
                assert!(m.writes_to(PMU_BASE + PMU_BUS_IDLE_REQ).is_empty(), "a dead domain stays idle");
            }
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

    #[test]
    fn usb3_prepare_deasserts_noc_grf_otg1_and_preserves_gpu_gates() {
        let m = soc(Soc::default());
        let lock = TicketSpinLock::new(());
        assert!(usb3_prepare_and_reachable(&m, &lock, 0));
        assert_eq!(m.get(GATE30), 0x0f00);
        assert_eq!(m.get(SOFTRST18), u32::from(SRST_CON18_USB3_OTG0));
        assert_eq!(m.get(CRU_BASE + CRU_CLKGATE_CON0 + 4 * 6), 0xffbf);
        assert_eq!(m.get(crate::cru_grf::GRF_BASE + GRF_USB20_PHY1_CON0) & 0x01ff, 0);
        for bit in [SRST_CON18_USB3_NOC, SRST_CON18_USB3_GRF] {
            let m = soc(Soc { stuck_srst: u32::from(bit), ..Soc::default() });
            assert!(!usb3_prepare_and_reachable(&m, &lock, 0));
        }
    }

    #[test]
    fn usb3_idle_bit_matches_live_rk3399_v14c_and_android_diff() {
        assert_eq!(IDLE_USB3, 1 << 12);
        let m = soc(Soc::default());
        m.set(PMU_BASE + PMU_PWRDN_CON, 0x9ccf_0000);
        m.set(PMU_BASE + PMU_BUS_IDLE_REQ, 0x2140_16f8);
        m.set(GATE12, 0x10);
        m.set(GATE30, 0x0c0a);
        m.set(GRF_BASE + GRF_USB20_PHY1_CON0, 0x1d1);
        m.set(GRF_BASE + GRF_USB3PHY1_STATUS1, 1 << 16);
        let mode = usb3_prepare_with(&m, 0, |pd, idle| power_up_and_unidle_unlocked(&m, pd, idle));
        assert_eq!(mode, Some(Usb3PhyMode::Usb2Fallback));
        assert_eq!(m.get(PMU_BASE + PMU_PWRDN_CON), 0x94cf_0000);
        assert_eq!(m.get(PMU_BASE + PMU_BUS_IDLE_REQ), 0x2140_06f8);
        assert_ne!(m.get(GRF_BASE + GRF_USB3PHY1_CON0) & (1 << 3), 0);
        assert_ne!(m.get(GRF_BASE + GRF_USB3OTG1_CON1) & 1, 0);
        assert_eq!(m.get(GRF_BASE + GRF_USB3OTG1_CON1) & (1 << 12), 0);
        // A later quiesce can encounter the worker parked with OTG1 in reset.
        m.set(SOFTRST18, m.get(SOFTRST18) | u32::from(SRST_CON18_USB3_OTG1));
        assert!(!usb3_reachable(&m, 0));
        assert_eq!(m.dev.borrow().dwc3_accesses, 0);
    }

    #[test]
    fn usb3_prepare_uses_superspeed_when_tcphy1_pipe_ready_and_usb2_when_not() {
        let gate6 = CRU_BASE + CRU_CLKGATE_CON0 + 4 * 6;
        let reset9 = CRU_BASE + CRU_SOFTRST_CON0 + 4 * 9;
        let reset20 = CRU_BASE + CRU_SOFTRST_CON0 + 4 * 20;
        let phy = GRF_BASE + GRF_USB3PHY1_CON0;
        let otg = GRF_BASE + GRF_USB3OTG1_CON1;
        let pipe = GRF_BASE + GRF_USB3PHY1_STATUS1;
        let srst = SRST_CON18_USB3_NOC | SRST_CON18_USB3_GRF | SRST_CON18_USB3_OTG1;
        for fault in [None, Some((PMU_BASE + PMU_PWRDN_CON, 1 << 9)), Some((gate6, 1 << 8)),
            Some((reset9, 1 << 12)), Some((reset9, 1 << 13)), Some((reset20, 1 << 13)),
            Some((phy, 1 << 3)), Some((pipe, 1 << 16))] {
            let m = soc(Soc::default());
            m.set(gate6, 0x19);
            m.set(reset9, 0x4070);
            m.set(reset20, 0x1000);
            m.set(phy, 0x99e0);
            m.set(otg, 0x1100);
            m.set(pipe, 0x1);
            if let Some((addr, mask)) = fault {
                m.set(addr, m.get(addr) | mask);
            }
            assert_eq!(tcphy1_pipe_ready(&m), fault.is_none(), "readiness for {fault:?}");
            assert!(m.writes().is_empty(), "PIPE probe is read-only");
            let mode = usb3_prepare_with(&m, 0, |pd, idle| power_up_and_unidle_unlocked(&m, pd, idle));
            if fault.is_some() {
                assert_eq!(mode, Some(Usb3PhyMode::Usb2Fallback), "fallback for {fault:?}");
                assert_eq!((m.get(phy), m.get(otg)), (0x99e8, 0x0101));
                assert_eq!(m.writes_to(SOFTRST18), [hiword(SRST_CON18_USB3_OTG1, SRST_CON18_USB3_OTG1), hiword(srst, 0)]);
            } else {
                assert_eq!(mode, Some(Usb3PhyMode::SuperSpeed));
                assert!(m.writes_to(phy).is_empty() && m.writes_to(otg).is_empty());
                assert_eq!(m.writes_to(SOFTRST18), [hiword(srst, 0)]);
            }
            assert_eq!(m.dev.borrow().dwc3_accesses, 0);
        }
    }

    #[test]
    fn vcodec_is_prepared_by_the_cards_sequence_or_left_alone() {
        const VPU: core::ops::Range<u64> = 0xff65_0000..0xff65_1000;
        let (clksel, gate4, gate17, reset) = (CRU_BASE + 0x11c, CRU_BASE + 0x310, CRU_BASE + 0x344, CRU_BASE + 0x414);
        // The board's recorded state: the VPU off, idled and gated.
        let vpu = |dev| {
            let m = soc(dev);
            m.set(PMU_BASE + PMU_PWRDN_CON, 0x9ccf_0000);
            m.set(PMU_BASE + PMU_BUS_IDLE_REQ, 0x2140_16f8);
            m.set(gate4, 0xffff);
            m.set(gate17, 0xffff);
            m.set(reset, 0x00ff);
            m
        };
        let m = vpu(Soc::default());
        assert!(!vcodec_reachable(&m) && m.writes().is_empty());
        assert!(vcodec_prepare_with(&m, |pd, idle| power_up_and_unidle_unlocked(&m, pd, idle)));
        assert_eq!(m.writes(), [
            (clksel, 0x1fdf_0341), (gate4, 0x0003_0000), (gate17, 0x000f_0000),
            (PMU_BASE + PMU_PWRDN_CON, 0x9cce_0000), (PMU_BASE + PMU_BUS_IDLE_REQ, 0x2140_16f0),
            (reset, 0x000a_000a), (reset, 0x000f_0000),
        ]);
        assert_eq!((m.get(gate4), m.get(gate17), m.get(reset)), (0xfffc, 0xfff0, 0x00f0), "other blocks' bits stand");
        assert_eq!(vcodec_state(&m).to_string(),
            "pwrdn=0x9cce0000/0x9cce0000 idle=0x214016f0/0x214016f0/0x214016f0 clksel7=0x341 gate4=0xfffc gate17=0xfff0 reset5=0xf0");
        for (addr, bit) in [(gate4, 2), (gate17, 8), (reset, 8), (reset, 1)] {
            m.set(addr, m.get(addr) | bit);
            assert!(!vcodec_reachable(&m), "{addr:#x} bit {bit}");
            m.set(addr, m.get(addr) & !bit);
        }
        assert!(vcodec_reachable(&m));
        for dev in [Soc { stuck_pd: PD_VCODEC, ..Soc::default() }, Soc { stuck_idle: IDLE_VCODEC, ..Soc::default() }] {
            let m = vpu(dev);
            assert!(!vcodec_prepare_with(&m, |pd, idle| power_up_and_unidle_unlocked(&m, pd, idle)));
            assert!(m.writes().iter().all(|(a, _)| !VPU.contains(a)));
            assert!(m.writes_to(reset).is_empty(), "a block without power is not reset");
        }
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
