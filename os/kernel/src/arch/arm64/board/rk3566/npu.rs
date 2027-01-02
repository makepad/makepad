//! What the loader left of the RK3566's NPU, by reads of the power and clock controllers alone. The
//! NPU itself is not read: without power, a clock or a locked PLL behind it, an access can hang the
//! bus, and docs/hw-specs/rk3566-rknpu2.md does not settle yet which bits show that. The driver's
//! `BusGate` stays locked for the same reason.
#![forbid(unsafe_code)]

use makepad_os_rk3399_soc::mmio::MmioSpace;
use rk3566_rknpu2::{regs::*, CruSnapshot, PmuSnapshot};

/// The power and clock controllers' registers that concern the NPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NpuState {
    pub pmu: PmuSnapshot,
    pub cru: CruSnapshot,
}

/// Reads the PMU and the CRU, and writes nothing.
pub fn survey(io: &impl MmioSpace) -> NpuState {
    let read = |reg| io.read32(u64::from(reg));
    NpuState {
        pmu: PmuSnapshot {
            idle_request: read(PMU_BUS_IDLE_REQUEST),
            idle_ack: read(PMU_BUS_IDLE_ACK),
            idle_state: read(PMU_BUS_IDLE_STATE),
            power_state: read(PMU_PWR_DOMAIN_STATUS),
            power_gate: read(PMU_PWR_GATE),
        },
        cru: CruSnapshot {
            clock_select: [CRU_CLKSEL_CON07, CRU_CLKSEL_CON08].map(read),
            clock_gates: [CRU_CLKGATE_CON03, CRU_CLKGATE_CON04].map(read),
            resets: read(CRU_SOFTRST_CON02),
        },
    }
}

impl NpuState {
    /// The domain is on and nobody has asked to gate it.
    pub fn powered(&self) -> bool { (self.pmu.power_state | self.pmu.power_gate) & PD_NPU == 0 }

    /// The core or its bus interface is held in reset.
    pub fn reset_asserted(&self) -> bool { self.cru.resets & (RESET_CORE | RESET_BIU) != 0 }
}

/// Decodes only the bits whose place is known. The idle bits, gates and selects stay raw.
impl core::fmt::Display for NpuState {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let Self { pmu, cru } = self;
        let [con03, con04] = cru.clock_gates;
        write!(f, "powered={} reset_asserted={} power_raw={:x?} bus_idle_raw={:x?} clk_sel_raw={:x?} clk_gate_con03_raw={con03:#x} \
            clk_gate_con04_raw={con04:#x} softrst_con02_raw={:#x} version: skipped (PMU+CRU-only Trial 8; BusGate locked)",
            self.powered(), self.reset_asserted(), [pmu.power_state, pmu.power_gate], [pmu.idle_request, pmu.idle_ack, pmu.idle_state],
            cru.clock_select, cru.resets)
    }
}
