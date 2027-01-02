//! Register addresses, fields and the clock limit, from `docs/hw-specs/rk3566-rknpu2.md`.

use crate::NpuError;

pub const fn bit(n: u32) -> u32 {
    1 << n
}

/// The write that sets the `mask` bits of a write-masked register to `value` and no others.
pub const fn hiword(mask: u32, value: u32) -> u32 {
    assert!(mask <= 0xffff && value & !mask == 0);
    mask << 16 | value
}

// Apertures and interrupt.
pub const RKNPU_BASE: u32 = 0xfde4_0000;
pub const RKNPU_SIZE: u32 = 0x1_0000;
/// The IOMMU sits inside the NPU's own aperture.
pub const IOMMU_OFFSET: u32 = 0xb000;
pub const IOMMU_BASE: u32 = RKNPU_BASE + IOMMU_OFFSET;
pub const IOMMU_SIZE: u32 = 0x40;
pub const QOS_BASE: u32 = 0xfe18_0000;
/// Shared by the NPU core and its IOMMU, level high.
pub const GIC_SPI: u32 = 151;
pub const INTID: u32 = GIC_SPI + 32;

// Power management unit. This driver only reads it: the gate register also holds CENTER.
pub const PMU_BASE: u32 = 0xfdd9_0000;
pub const PMU_BUS_IDLE_REQUEST: u32 = PMU_BASE + 0x50;
pub const PMU_BUS_IDLE_ACK: u32 = PMU_BASE + 0x60;
pub const PMU_BUS_IDLE_STATE: u32 = PMU_BASE + 0x68;
pub const PMU_PWR_DOMAIN_STATUS: u32 = PMU_BASE + 0x98;
pub const PMU_PWR_GATE: u32 = PMU_BASE + 0xa0;
pub const PD_NPU_BIT: u32 = 1;
pub const PD_NPU: u32 = bit(PD_NPU_BIT);

// Clocks and resets, write-masked. A gate bit of 1 stops a clock, a reset bit of 1 holds a block.
pub const CRU_BASE: u32 = 0xfdd2_0000;
pub const CRU_CLKSEL_CON07: u32 = CRU_BASE + 0x11c;
pub const CRU_CLKSEL_CON08: u32 = CRU_BASE + 0x120;
pub const CRU_CLKGATE_CON03: u32 = CRU_BASE + 0x30c;
pub const CRU_CLKGATE_CON04: u32 = CRU_BASE + 0x310;
pub const CRU_SOFTRST_CON02: u32 = CRU_BASE + 0x408;
/// The core runs from its own ring oscillator, whose rate no divider tells.
pub const CLKSEL_PVTPLL: u32 = bit(15);
pub const SRST_A_BIT: u32 = 11;
pub const SRST_H_BIT: u32 = 12;
pub const RESET_CORE: u32 = bit(SRST_A_BIT) | bit(SRST_H_BIT);
/// The bus interface's resets. Read, never asserted.
pub const RESET_BIU: u32 = bit(8) | bit(9) | bit(10);

// Program control: fetches and runs the register command stream.
pub const PC_VERSION: u32 = RKNPU_BASE;
pub const PC_VERSION_NUM: u32 = RKNPU_BASE + 0x04;
pub const PC_OPERATION_ENABLE: u32 = RKNPU_BASE + 0x08;
pub const PC_BASE_ADDRESS: u32 = RKNPU_BASE + 0x10;
pub const PC_REGISTER_AMOUNTS: u32 = RKNPU_BASE + 0x14;
pub const PC_INTERRUPT_MASK: u32 = RKNPU_BASE + 0x20;
pub const PC_INTERRUPT_CLEAR: u32 = RKNPU_BASE + 0x24;
pub const PC_INTERRUPT_STATUS: u32 = RKNPU_BASE + 0x28;
pub const PC_INTERRUPT_RAW_STATUS: u32 = RKNPU_BASE + 0x2c;
pub const PC_TASK_CON: u32 = RKNPU_BASE + 0x30;
pub const PC_TASK_DMA_BASE_ADDR: u32 = RKNPU_BASE + 0x34;
pub const PC_TASK_STATUS: u32 = RKNPU_BASE + 0x3c;
pub const OPERATION_START: u32 = bit(0);

// IOMMU.
pub const MMU_DTE_ADDR: u32 = IOMMU_BASE;
pub const MMU_STATUS: u32 = IOMMU_BASE + 0x04;
pub const MMU_COMMAND: u32 = IOMMU_BASE + 0x08;
pub const MMU_PAGE_FAULT_ADDR: u32 = IOMMU_BASE + 0x0c;
pub const MMU_ZAP_ONE_LINE: u32 = IOMMU_BASE + 0x10;
pub const MMU_INT_RAWSTAT: u32 = IOMMU_BASE + 0x14;
pub const MMU_INT_CLEAR: u32 = IOMMU_BASE + 0x18;
pub const MMU_INT_MASK: u32 = IOMMU_BASE + 0x1c;
pub const MMU_INT_STATUS: u32 = IOMMU_BASE + 0x20;
pub const MMU_AUTO_GATING: u32 = IOMMU_BASE + 0x24;

pub const STATUS_PAGING: u32 = bit(0);
pub const STATUS_FAULT: u32 = bit(1);
pub const STATUS_STALLED: u32 = bit(2);
pub const STATUS_IDLE: u32 = bit(3);
/// Provisional.
pub const STATUS_FAULT_IS_WRITE: u32 = bit(5);
/// Provisional: the faulting bus master, in bits [10:6].
pub const STATUS_FAULT_BUS_SHIFT: u32 = 6;
pub const STATUS_FAULT_BUS_MASK: u32 = 0x1f;

pub const MMU_INT_PAGE_FAULT: u32 = bit(0);
pub const MMU_INT_BUS_ERROR: u32 = bit(1);
pub const MMU_INT_ALL: u32 = MMU_INT_PAGE_FAULT | MMU_INT_BUS_ERROR;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmuCommand {
    EnablePaging = 0,
    DisablePaging = 1,
    EnableStall = 2,
    DisableStall = 3,
    ZapCache = 4,
    PageFaultDone = 5,
    ForceReset = 6,
}

/// The fastest core clock that the boot voltage carries on the slowest silicon with margin.
pub const MAX_SAFE_BRINGUP_HZ: u32 = 600_000_000;
/// The boot voltage of `vdd_npu`, and the lowest that this driver runs at for any clock.
pub const MIN_SAFE_VDD_UV: u32 = 900_000;
/// The highest voltage that the device tree allows the NPU.
pub const MAX_VDD_UV: u32 = 1_000_000;
/// Below this temperature a clock needs [`COLD_EXTRA_UV`] more. The device tree asks for that below
/// 0 C; the rest is for a sensor that is off and a chip that cools after the reading.
pub const COLD_MC: i32 = 20_000;
pub const COLD_EXTRA_UV: u32 = 50_000;

/// Each operating point's highest rate and the voltage that the slowest silicon needs for it.
/// 1 GHz is disabled in the device tree, so it is not here.
const OPERATING_POINTS: [(u32, u32); 4] = [
    (600_000_000, 850_000),
    (700_000_000, 875_000),
    (800_000_000, 925_000),
    (900_000_000, 975_000),
];

/// Whether someone can prove what `vdd_npu` is. This driver never talks to the PMIC itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoltageScaling {
    /// The rail is assumed to be at its boot voltage, and the bring-up limit holds.
    #[default]
    Disabled,
    /// The PMIC's owner set the rail and read `vdd_uv` back, with the chip at `die_mc` millicelsius.
    PmicVerified { die_mc: i32 },
}

/// The core's clock and voltage, as the caller measured them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatingPoint {
    pub core_hz: u32,
    pub vdd_uv: u32,
    pub scaling: VoltageScaling,
}

impl OperatingPoint {
    pub const BRINGUP: Self =
        Self { core_hz: MAX_SAFE_BRINGUP_HZ, vdd_uv: MIN_SAFE_VDD_UV, scaling: VoltageScaling::Disabled };

    /// Refuses a clock that the voltage may not carry.
    pub fn check(self) -> Result<(), NpuError> {
        let safe = match self.scaling {
            VoltageScaling::Disabled => {
                self.core_hz <= MAX_SAFE_BRINGUP_HZ && (MIN_SAFE_VDD_UV..=MAX_VDD_UV).contains(&self.vdd_uv)
            }
            VoltageScaling::PmicVerified { die_mc } => {
                let extra = if die_mc < COLD_MC { COLD_EXTRA_UV } else { 0 };
                OPERATING_POINTS
                    .iter()
                    .find(|(hz, _)| self.core_hz <= *hz)
                    .is_some_and(|(_, uv)| (MIN_SAFE_VDD_UV.max(uv + extra)..=MAX_VDD_UV).contains(&self.vdd_uv))
            }
        };
        if safe && self.core_hz != 0 {
            Ok(())
        } else {
            Err(NpuError::UnsafeClock { core_hz: self.core_hz, vdd_uv: self.vdd_uv })
        }
    }
}
