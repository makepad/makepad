//! Factory-DTB OPP bring-up for the Rigol DHO924S (RK3399):
//! - Cluster L (Cortex-A53): `1416 MHz @ 1125 mV` (RK808 BUCK2, `APLLL`)
//! - Cluster B (Cortex-A72): `1800 MHz @ 1200 mV` (SYR827 `0x40` VSEL0, `APLLB`)
//! - Mali-T860 MP4:          `600 MHz @ 925 mV`   (SYR828 `0x41` VSEL0, `NPLL` / `CLKSEL_CON13`)
//!
//! Safety invariants enforced on every rail:
//! 1. Zero CRU/PMIC writes before read-only pre-flight verifies live `APLLL`/`APLLB`/`GPLL`
//!    (`locked`, `work_mode == 1`, `!pwrdown`, `dsmpd`, `GPLL` in `792..=808 MHz`, identical
//!    `con3_aux` bits in `0x00F6`) plus per-cluster DDR (`CLKSEL_CON6[5:4]`) and cross-cluster
//!    (`CLKSEL_CON0/2[7:6]`) guards.
//! 2. Each rail is brought up independently; voltage is verified via I2C, ramped upward in
//!    `<= 100 mV` steps (`>= 200 us` settle + readback per intermediate step, `>= 600 us` final
//!    settle + readback) strictly before any CRU write for that rail.
//! 3. `CLKSEL_CON13` GPU switching uses ONLY `0x001F` (div) and `0x00E0` (mux) hiword writes in
//!    glitch-free order, never touching `[15:8]` (`aclk_gic_pre`) and never exceeding `600 MHz`.

use crate::cru_grf::{Cru, CruUnit, GateBit, Grf, PinFunc, PllId, PllParams};
use crate::i2c::{self, rk808, syr82x, I2c, I2cBus, I2C0_BASE};
use crate::mmio::MmioSpace;
use crate::{SocError, SocResult};

const PLL_LOCK_TIMEOUT_US: u64 = 5_000;
const MIN_FINAL_SETTLE_US: u64 = 600;
const RAMP_STEP_UV: u32 = 100_000;
const RAMP_STEP_SETTLE_US: u64 = 200;

const CPU_L_MIN_UV: u32 = 750_000;
const CPU_L_MAX_UV: u32 = 1_350_000;
const CPU_B_VERIFY_MIN_UV: u32 = 712_500;
const CPU_B_VERIFY_MAX_UV: u32 = 1_350_000;
const CPU_B_SET_MAX_UV: u32 = 1_250_000;
const GPU_MIN_UV: u32 = 712_500;
const GPU_MAX_UV: u32 = 1_150_000;
const GPU_MAX_HZ: u64 = 600_000_000;
const GPU_MIN_HZ: u64 = 500_000_000;
const USB_480M_HZ: u64 = 480_000_000;

/// Target OPP configuration for DHO924S bring-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OppTarget {
    pub cpu_l_uv: u32,
    pub cpu_l_pll: PllParams,
    pub cpu_b_uv: u32,
    pub cpu_b_pll: PllParams,
    pub gpu_uv: u32,
    pub gpu_target_hz: u64,
    pub settle_us: u64,
}

impl OppTarget {
    /// Factory `live.dtb` operating points for Rigol DHO924S.
    pub const DHO924S: Self = Self {
        cpu_l_uv: 1_125_000,
        cpu_l_pll: PllParams::APLLL_1416M,
        cpu_b_uv: 1_200_000,
        cpu_b_pll: PllParams::APLLB_1800M,
        gpu_uv: 925_000,
        gpu_target_hz: GPU_MAX_HZ,
        settle_us: MIN_FINAL_SETTLE_US,
    };
}

/// Fail-closed decision for Mali-T860 `CLKSEL_CON13` and `NPLL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuClockPlan {
    /// `NPLL` already locked in normal integer mode in `594..=600 MHz` -> switch `CON13` to `NPLL/1`.
    UseExistingNpll600,
    /// `NPLL` locked in normal integer mode at another rate where `NPLL / div_n` is in `500..=600 MHz`.
    UseNpllDiv { div_n: u8, hz: u64 },
    /// NPLL is powered down in normal mode or bypassed in cold-boot slow mode.
    ReprogramNpll600,
    /// Fail closed: leave `NPLL` and `CLKSEL_CON13` untouched.
    KeepBootClock { hz: u64 },
}

/// Pre-write CRU telemetry captured before any OPP register mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct OppTelemetry {
    pub aplll_con3: u32,
    pub apllb_con3: u32,
    pub gpll_con3: u32,
    pub npll_con: [u32; 4],
    pub cpll_hz: u64,
    pub gpll_hz: u64,
    pub clksel_0_3: [u32; 4],
    pub clksel_4: u32,
    pub clksel_5: u32,
    pub clksel_6: u32,
    pub clksel_12: u32,
    pub clksel_13_before: u32,
    pub clksel_13_after: u32,
    pub clksel_15_22: [u32; 8],
    pub clksel_47: u32,
    pub clksel_48: u32,
    pub clkgate_0: u32,
    pub clkgate_1: u32,
    pub clkgate_3: u32,
    pub clkgate_6: u32,
    pub clkgate_13: u32,
    pub clkgate_30: u32,
}

/// Summary of the OPP bring-up attempt, returned on both `Ok` and `Err`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OppReport {
    pub rk808_id: (u8, u8),
    pub syr827_id: (u8, u8),
    pub syr828_id: (u8, u8),
    pub cpu_l_uv_before: u32,
    pub cpu_l_uv_after: u32,
    pub cpu_l_hz: u64,
    pub cpu_l_skipped: bool,
    pub cpu_b_uv_before: u32,
    pub cpu_b_uv_after: u32,
    pub cpu_b_hz: u64,
    pub cpu_b_skipped: bool,
    pub gpu_uv_before: u32,
    pub gpu_uv_after: u32,
    pub gpu_hz: u64,
    pub gpu_plan: GpuClockPlan,
    pub telemetry: OppTelemetry,
}

fn current_cluster_hz<M: MmioSpace>(cru: &Cru<M>, con_val: u32) -> u64 {
    let mux = (con_val >> 6) & 0x3;
    let div = u64::from(con_val & 0x1F) + 1;
    let parent_hz = match mux {
        0 => cru.pll_status(PllId::Aplll).hz,
        1 => cru.pll_status(PllId::Apllb).hz,
        3 => cru.pll_status(PllId::Gpll).hz,
        _ => 0,
    };
    parent_hz / div
}

fn current_gpu_hz<M: MmioSpace>(cru: &Cru<M>) -> u64 {
    let con13 = cru.clksel(13).unwrap_or(0);
    let mux = (con13 >> 5) & 0x7;
    let div = u64::from(con13 & 0x1F) + 1;
    let parent_hz = match mux {
        0 => cru.pll_status(PllId::Ppll).hz,
        1 => cru.pll_status(PllId::Cpll).hz,
        2 => cru.pll_status(PllId::Gpll).hz,
        3 => cru.pll_status(PllId::Npll).hz,
        4 => USB_480M_HZ,
        _ => 0,
    };
    parent_hz / div
}

fn capture_telemetry<M: MmioSpace>(cru: &Cru<M>) -> OppTelemetry {
    let aplll = cru.pll_status(PllId::Aplll);
    let apllb = cru.pll_status(PllId::Apllb);
    let gpll = cru.pll_status(PllId::Gpll);
    let cpll = cru.pll_status(PllId::Cpll);
    let npll_con = cru.pll_raw(PllId::Npll);
    let clksel_13_before = cru.clksel(13).unwrap_or(0);
    OppTelemetry {
        aplll_con3: aplll.con3_raw,
        apllb_con3: apllb.con3_raw,
        gpll_con3: gpll.con3_raw,
        npll_con,
        cpll_hz: cpll.hz,
        gpll_hz: gpll.hz,
        clksel_0_3: [
            cru.clksel(0).unwrap_or(0),
            cru.clksel(1).unwrap_or(0),
            cru.clksel(2).unwrap_or(0),
            cru.clksel(3).unwrap_or(0),
        ],
        clksel_4: cru.clksel(4).unwrap_or(0),
        clksel_5: cru.clksel(5).unwrap_or(0),
        clksel_6: cru.clksel(6).unwrap_or(0),
        clksel_12: cru.clksel(12).unwrap_or(0),
        clksel_13_before,
        clksel_13_after: clksel_13_before,
        clksel_15_22: [
            cru.clksel(15).unwrap_or(0),
            cru.clksel(16).unwrap_or(0),
            cru.clksel(17).unwrap_or(0),
            cru.clksel(18).unwrap_or(0),
            cru.clksel(19).unwrap_or(0),
            cru.clksel(20).unwrap_or(0),
            cru.clksel(21).unwrap_or(0),
            cru.clksel(22).unwrap_or(0),
        ],
        clksel_47: cru.clksel(47).unwrap_or(0),
        clksel_48: cru.clksel(48).unwrap_or(0),
        clkgate_0: cru.clkgate(0).unwrap_or(0),
        clkgate_1: cru.clkgate(1).unwrap_or(0),
        clkgate_3: cru.clkgate(3).unwrap_or(0),
        clkgate_6: cru.clkgate(6).unwrap_or(0),
        clkgate_13: cru.clkgate(13).unwrap_or(0),
        clkgate_30: cru.clkgate(30).unwrap_or(0),
    }
}

/// Evaluates the fail-closed GPU clock policy against live `GPLL` and `NPLL` status.
///
/// Rules evaluated in strict order:
/// 1. `UseExistingNpll600`: `NPLL` locked, normal integer mode, `con3_aux == gpll.con3_aux`,
///    rate in `594..=600 MHz` (zero writes to `NPLL`).
/// 2. `UseNpllDiv`: `NPLL` locked, normal integer mode, `con3_aux == gpll.con3_aux`, smallest
///    `div_n = ceil(npll.hz / 600 MHz)` in `1..=32` with `npll.hz / div_n >= 500 MHz`.
/// 3. `ReprogramNpll600`: integer mode with matching auxiliary bits, either powered down
///    and unlocked in normal mode, or on 24 MHz bypass with consistent power/lock status.
/// 4. `KeepBootClock`: every other state.
pub fn plan_gpu_clock<M: MmioSpace>(cru: &Cru<M>) -> GpuClockPlan {
    let gpll = cru.pll_status(PllId::Gpll);
    let npll = cru.pll_status(PllId::Npll);
    let boot_hz = current_gpu_hz(cru);

    if npll.con3_aux != gpll.con3_aux {
        return GpuClockPlan::KeepBootClock { hz: boot_hz };
    }

    if npll.work_mode == 1 && !npll.pwrdown && npll.locked && npll.dsmpd {
        if (594_000_000..=GPU_MAX_HZ).contains(&npll.hz) {
            return GpuClockPlan::UseExistingNpll600;
        }
        if npll.hz > 0 {
            let div_n = npll.hz.div_ceil(GPU_MAX_HZ);
            if (1..=32).contains(&div_n) {
                let hz = npll.hz / div_n;
                if hz >= GPU_MIN_HZ {
                    return GpuClockPlan::UseNpllDiv { div_n: div_n as u8, hz };
                }
            }
        }
        return GpuClockPlan::KeepBootClock { hz: boot_hz };
    }

    let npll_dead_normal = npll.work_mode == 1 && npll.pwrdown && !npll.locked && npll.dsmpd;
    let npll_cold_slow = npll.work_mode == 0 && npll.dsmpd && !(npll.pwrdown && npll.locked);
    if npll_dead_normal || npll_cold_slow {
        return GpuClockPlan::ReprogramNpll600;
    }

    GpuClockPlan::KeepBootClock { hz: boot_hz }
}

fn verify_syr82x(bus: &mut impl I2cBus, addr: u8, min_uv: u32, max_uv: u32, require_enabled: bool) -> SocResult<((u8, u8), Option<u32>)> {
    let (id1, id2) = syr82x::id(bus, addr)?;
    if (id1 >> 5) != 0b100 || id1 == 0xFF || id2 == 0xFF {
        return Err(SocError::NoDevice);
    }
    let (uv, enabled) = syr82x::voltage_uv(bus, addr, syr82x::VSEL0)?;
    if (require_enabled && !enabled) || (enabled && !(min_uv..=max_uv).contains(&uv)) {
        return Err(SocError::NoDevice);
    }
    Ok(((id1, id2), enabled.then_some(uv)))
}

/// Ramps a rail upward to `target_uv` in `<= 100 mV` steps (`>= 200 us` + readback per
/// intermediate step, `>= 600 us` + readback on the final step). Never lowers a rail that is
/// already above `target_uv`.
fn ramp_voltage_uv<M: MmioSpace>(
    mmio: &M,
    current_uv: u32,
    target_uv: u32,
    final_settle_us: u64,
    mut set_and_verify: impl FnMut(u32) -> SocResult<u32>,
) -> SocResult<u32> {
    if current_uv > target_uv {
        return Ok(current_uv);
    }
    let mut cur = current_uv;
    while cur.saturating_add(RAMP_STEP_UV) < target_uv {
        let next = cur + RAMP_STEP_UV;
        let got = set_and_verify(next)?;
        mmio.delay_us(RAMP_STEP_SETTLE_US);
        cur = got;
    }
    let final_uv = set_and_verify(target_uv)?;
    mmio.delay_us(final_settle_us.max(MIN_FINAL_SETTLE_US));
    Ok(final_uv)
}

fn ramp_rk808_buck2<M: MmioSpace>(
    mmio: &M,
    bus: &mut impl I2cBus,
    current_uv: u32,
    target_uv: u32,
    final_settle_us: u64,
) -> SocResult<u32> {
    ramp_voltage_uv(mmio, current_uv, target_uv, final_settle_us, |uv| {
        let wrote = rk808::set_buck_voltage_uv(bus, 2, uv, CPU_L_MIN_UV, CPU_L_MAX_UV)?;
        let readback = rk808::buck_voltage_uv(bus, 2)?;
        if readback != wrote {
            return Err(SocError::Io);
        }
        Ok(readback)
    })
}

fn ramp_syr82x_vsel0<M: MmioSpace>(
    mmio: &M,
    bus: &mut impl I2cBus,
    addr: u8,
    current_uv: u32,
    target_uv: u32,
    min_uv: u32,
    max_uv: u32,
    final_settle_us: u64,
) -> SocResult<u32> {
    ramp_voltage_uv(mmio, current_uv, target_uv, final_settle_us, |uv| {
        let wrote = syr82x::set_voltage_uv(bus, addr, syr82x::VSEL0, uv, min_uv, max_uv)?;
        let (readback, enabled) = syr82x::voltage_uv(bus, addr, syr82x::VSEL0)?;
        if !enabled || readback != wrote {
            return Err(SocError::Io);
        }
        Ok(readback)
    })
}

/// Park NPLL consumers before changing the VCO. On lock timeout they stay on GPLL.
fn reprogram_npll_600<M: MmioSpace>(cru: &Cru<M>, vdd_center_uv: Option<u32>) -> SocResult<u64> {
    let io = cru.mmio();
    let con5 = cru.clksel(5)?;
    let cci_was_npll = (con5 >> 6) & 3 == 2;
    let cci_old_div = (con5 & 0x1f) as u16;
    if (con5 >> 14) & 3 == 2 && (con5 >> 8) & 0x1f < 5 {
        cru.clksel_write_hiword(CruUnit::Cru, 5, 0x1f00, 0x0500)?; // CoreSight at most 100 MHz
        io.delay_us(1);
    }
    if cci_was_npll {
        cru.clkgate_write_hiword(CruUnit::Cru, 2, 0x0006, 0)?;
        io.delay_us(1);
        if cci_old_div == 0 {
            cru.clksel_write_hiword(CruUnit::Cru, 5, 0x001f, 1)?;
            io.delay_us(2);
        }
        cru.clksel_write_hiword(CruUnit::Cru, 5, 0x00c0, 0x0040)?;
        io.delay_us(2);
    }
    let con13 = cru.clksel(13)?;
    if (con13 >> 5) & 7 == 3 {
        if con13 & 0x1f == 0 {
            cru.clksel_write_hiword(CruUnit::Cru, 13, 0x001f, 1)?;
            io.delay_us(2);
        }
        cru.clksel_write_hiword(CruUnit::Cru, 13, 0x00e0, 2 << 5)?;
        io.delay_us(2);
    }
    let hz = cru.set_pll_integer(PllId::Npll, PllParams::NPLL_600M, PLL_LOCK_TIMEOUT_US)?;
    if cci_was_npll && vdd_center_uv.is_some_and(|uv| uv >= 900_000) {
        cru.clksel_write_hiword(CruUnit::Cru, 5, 0x00c0, 0x0080)?;
        io.delay_us(2);
        if cci_old_div == 0 {
            cru.clksel_write_hiword(CruUnit::Cru, 5, 0x001f, cci_old_div)?;
        }
    }
    Ok(hz)
}

fn switch_gpu_con13_glitch_free<M: MmioSpace>(cru: &Cru<M>, div_n: u8) -> SocResult<()> {
    if div_n == 0 || div_n > 32 {
        return Err(SocError::InvalidArg);
    }
    let con13 = cru.clksel(13)?;
    let old_mux = (con13 >> 5) & 0x7;
    let old_div = (con13 & 0x1F) as u16;
    let new_div = u16::from(div_n - 1);

    // ONLY write 0x001F (div) and 0x00E0 (mux) separately; NEVER touch [15:8] (aclk_gic_pre).
    if new_div > old_div {
        cru.clksel_write_hiword(CruUnit::Cru, 13, 0x001F, new_div)?;
        cru.mmio().delay_us(2);
        if old_mux != 3 {
            cru.clksel_write_hiword(CruUnit::Cru, 13, 0x00E0, 3 << 5)?;
            cru.mmio().delay_us(1);
        }
    } else if new_div < old_div {
        if old_mux != 3 {
            cru.clksel_write_hiword(CruUnit::Cru, 13, 0x00E0, 3 << 5)?;
            cru.mmio().delay_us(2);
        }
        cru.clksel_write_hiword(CruUnit::Cru, 13, 0x001F, new_div)?;
        cru.mmio().delay_us(1);
    } else if old_mux != 3 {
        cru.clksel_write_hiword(CruUnit::Cru, 13, 0x00E0, 3 << 5)?;
        cru.mmio().delay_us(1);
    }
    Ok(())
}

/// Brings up DHO924S factory-DTB OPP clocks and rails (`A53`, `A72`, `Mali-T860`).
///
/// Always captures pre-write CRU telemetry before touching hardware, and runs each rail
/// independently so a single-rail failure leaves the other rails functional and parked safely.
pub fn bring_up_dho924s<M: MmioSpace>(mmio: M, target: OppTarget) -> Result<OppReport, (OppReport, SocError)> {
    let cru = Cru::new(&mmio);
    let telemetry = capture_telemetry(&cru);
    let boot_gpu_hz = current_gpu_hz(&cru);
    let mut report = OppReport {
        rk808_id: (0, 0),
        syr827_id: (0, 0),
        syr828_id: (0, 0),
        cpu_l_uv_before: 0,
        cpu_l_uv_after: 0,
        cpu_l_hz: current_cluster_hz(&cru, telemetry.clksel_0_3[0]),
        cpu_l_skipped: false,
        cpu_b_uv_before: 0,
        cpu_b_uv_after: 0,
        cpu_b_hz: current_cluster_hz(&cru, telemetry.clksel_0_3[2]),
        cpu_b_skipped: false,
        gpu_uv_before: 0,
        gpu_uv_after: 0,
        gpu_hz: boot_gpu_hz,
        gpu_plan: GpuClockPlan::KeepBootClock { hz: boot_gpu_hz },
        telemetry,
    };

    // 1. Pre-flight target & live PLL sanity check (ZERO writes!).
    if target.cpu_l_pll.validate().is_err()
        || target.cpu_b_pll.validate().is_err()
        || !(GPU_MIN_HZ..=GPU_MAX_HZ).contains(&target.gpu_target_hz)
    {
        return Err((report, SocError::InvalidArg));
    }

    let aplll = cru.pll_status(PllId::Aplll);
    let apllb = cru.pll_status(PllId::Apllb);
    let gpll = cru.pll_status(PllId::Gpll);
    let pll_ok = |s: crate::cru_grf::PllStatus| s.locked && s.work_mode == 1 && !s.pwrdown && s.dsmpd;
    // Live DHO924S boots with Cluster B (A72) offline and APLLB in 24 MHz slow-mode bypass
    // (CON3 = 0x008: work_mode=0, dsmpd=1, pwrdown=0, con3_aux=0). Accept slow-mode APLLB
    // because Cluster B is parked on GPLL and programmed via PWRDOWN=1 -> lock -> WORK_MODE=1.
    let apllb_ok = pll_ok(apllb) || (apllb.work_mode == 0 && !apllb.pwrdown && apllb.dsmpd);
    if !pll_ok(aplll)
        || !apllb_ok
        || !pll_ok(gpll)
        || !(792_000_000..=808_000_000).contains(&gpll.hz)
        || aplll.con3_aux != gpll.con3_aux
        || apllb.con3_aux != gpll.con3_aux
    {
        return Err((report, SocError::Io));
    }

    // Per-cluster DDR (CLKSEL_CON6[5:4]) and cross-cluster (CON0/CON2[7:6]) guards.
    let con0_mux = (telemetry.clksel_0_3[0] >> 6) & 0x3;
    let con2_mux = (telemetry.clksel_0_3[2] >> 6) & 0x3;
    let con6_ddr_mux = (telemetry.clksel_6 >> 4) & 0x3;
    let allow_a53 = (con0_mux == 0 || con0_mux == 3) && con2_mux != 0 && con6_ddr_mux != 0;
    let allow_a72 = (con2_mux == 1 || con2_mux == 3) && con0_mux != 1 && con6_ddr_mux != 1;
    let gpu_plan = plan_gpu_clock(&cru);

    report.cpu_l_skipped = !allow_a53;
    report.cpu_b_skipped = !allow_a72;
    report.gpu_plan = gpu_plan;

    if !allow_a53 && !allow_a72 && matches!(gpu_plan, GpuClockPlan::KeepBootClock { .. }) {
        return Ok(report);
    }

    // 2. Ungate I2C0 (PMUCRU), configure GPIO1_B7 / GPIO1_C0 IOMUX = 2, init at 100 kHz only if CLKDIV == 0.
    let i2c_clk_gate = GateBit { unit: CruUnit::PmuCru, con: 0, bit: 9 };
    let i2c_pclk_gate = GateBit { unit: CruUnit::PmuCru, con: 1, bit: 7 };
    if let Err(e) = cru.clk_enable(i2c_clk_gate).and_then(|()| cru.clk_enable(i2c_pclk_gate)) {
        return Err((report, e));
    }
    let grf = Grf::new(&mmio);
    if let Err(e) = grf.set_iomux(1, 15, PinFunc(2)).and_then(|()| grf.set_iomux(1, 16, PinFunc(2))) {
        return Err((report, e));
    }
    let mut i2c = I2c::new(&mmio, I2C0_BASE);
    if mmio.read32(I2C0_BASE + i2c::CLKDIV) == 0 {
        if let Err(e) = i2c.init(200_000_000, 100_000) {
            return Err((report, e));
        }
    }

    let settle_us = target.settle_us.max(MIN_FINAL_SETTLE_US);
    let mut first_err: Option<SocError> = None;
    let mut vdd_center_uv = None;

    // 3. Cluster L (Cortex-A53: 1416 MHz @ 1125 mV via RK808 BUCK2).
    if allow_a53 {
        let res = (|| -> SocResult<u64> {
            let (id, buck1_uv, buck2_uv) = rk808::verify_live(&mut i2c)?;
            vdd_center_uv = Some(buck1_uv);
            report.rk808_id = id;
            report.cpu_l_uv_before = buck2_uv;
            report.cpu_l_uv_after = buck2_uv;

            let after_uv = ramp_rk808_buck2(&mmio, &mut i2c, buck2_uv, target.cpu_l_uv, settle_us)?;
            report.cpu_l_uv_after = after_uv;

            // Pre-park safe dividers while voltage is settled: atclk=/7, pclk_dbg=/7, aclkm=/2.
            cru.clksel_write_hiword(CruUnit::Cru, 1, 0x1F1F, 0x0606)?;
            cru.clksel_write_hiword(CruUnit::Cru, 0, 0x1F00, 0x0100)?;
            // Ungate A53 parent gates (lpll_src bit 0, gpll_src bit 3).
            cru.clkgate_write_hiword(CruUnit::Cru, 0, 0x0009, 0x0000)?;
            mmio.delay_us(1);
            // Park on GPLL (800 MHz), then set core_div = /1.
            cru.clksel_write_hiword(CruUnit::Cru, 0, 0x00C0, 0x00C0)?;
            mmio.delay_us(2);
            cru.clksel_write_hiword(CruUnit::Cru, 0, 0x001F, 0x0000)?;

            match cru.set_pll_integer(PllId::Aplll, target.cpu_l_pll, PLL_LOCK_TIMEOUT_US) {
                Ok(hz) => {
                    cru.clksel_write_hiword(CruUnit::Cru, 0, 0x00C0, 0x0000)?;
                    mmio.delay_us(1);
                    Ok(hz)
                }
                Err(e) => {
                    // Leave parked on GPLL (800 MHz) safely.
                    report.cpu_l_hz = gpll.hz;
                    Err(e)
                }
            }
        })();
        match res {
            Ok(hz) => report.cpu_l_hz = hz,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    // 4. Cluster B (Cortex-A72: 1800 MHz @ 1200 mV via SYR827 0x40 VSEL0).
    if allow_a72 {
        let res = (|| -> SocResult<u64> {
            let (id, uv_before) = verify_syr82x(&mut i2c, syr82x::ADDR_SYR827, CPU_B_VERIFY_MIN_UV, CPU_B_VERIFY_MAX_UV, true)?;
            let uv_before = uv_before.ok_or(SocError::NoDevice)?;
            report.syr827_id = id;
            report.cpu_b_uv_before = uv_before;
            report.cpu_b_uv_after = uv_before;

            let after_uv = ramp_syr82x_vsel0(
                &mmio,
                &mut i2c,
                syr82x::ADDR_SYR827,
                uv_before,
                target.cpu_b_uv,
                CPU_B_VERIFY_MIN_UV,
                CPU_B_SET_MAX_UV,
                settle_us,
            )?;
            report.cpu_b_uv_after = after_uv;

            // Pre-park safe dividers while voltage is settled: atclk=/9, pclk_dbg=/9, aclkm=/2.
            cru.clksel_write_hiword(CruUnit::Cru, 3, 0x1F1F, 0x0808)?;
            cru.clksel_write_hiword(CruUnit::Cru, 2, 0x1F00, 0x0100)?;
            // Ungate A72 parent gates (bpll_src bit 1, gpll_src bit 3).
            cru.clkgate_write_hiword(CruUnit::Cru, 1, 0x000A, 0x0000)?;
            mmio.delay_us(1);
            // Park on GPLL (800 MHz), then set core_div = /1.
            cru.clksel_write_hiword(CruUnit::Cru, 2, 0x00C0, 0x00C0)?;
            mmio.delay_us(2);
            cru.clksel_write_hiword(CruUnit::Cru, 2, 0x001F, 0x0000)?;

            match cru.set_pll_integer(PllId::Apllb, target.cpu_b_pll, PLL_LOCK_TIMEOUT_US) {
                Ok(hz) => {
                    cru.clksel_write_hiword(CruUnit::Cru, 2, 0x00C0, 0x0040)?;
                    mmio.delay_us(1);
                    Ok(hz)
                }
                Err(e) => {
                    // Leave parked on GPLL (800 MHz) safely.
                    report.cpu_b_hz = gpll.hz;
                    Err(e)
                }
            }
        })();
        match res {
            Ok(hz) => report.cpu_b_hz = hz,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    // 5. Mali-T860 GPU (600 MHz @ 925 mV via SYR828 0x41 VSEL0 + NPLL / CLKSEL_CON13).
    if !matches!(gpu_plan, GpuClockPlan::KeepBootClock { .. }) {
        let res = (|| -> SocResult<u64> {
            let (id, uv_before) = verify_syr82x(&mut i2c, syr82x::ADDR_SYR828, GPU_MIN_UV, GPU_MAX_UV, false)?;
            report.syr828_id = id;
            report.gpu_uv_before = uv_before.unwrap_or(0);
            let gpu_uv = if let Some(uv) = uv_before {
                uv
            } else {
                let wrote = syr82x::set_voltage_and_enable_uv(
                    &mut i2c, syr82x::ADDR_SYR828, syr82x::VSEL0, 800_000.min(target.gpu_uv), GPU_MIN_UV, GPU_MAX_UV,
                )?;
                if syr82x::voltage_uv(&mut i2c, syr82x::ADDR_SYR828, syr82x::VSEL0)? != (wrote, true) {
                    return Err(SocError::Io);
                }
                mmio.delay_us(1_000);
                wrote
            };
            report.gpu_uv_after = gpu_uv;

            let after_uv = ramp_syr82x_vsel0(
                &mmio,
                &mut i2c,
                syr82x::ADDR_SYR828,
                gpu_uv,
                target.gpu_uv,
                GPU_MIN_UV,
                GPU_MAX_UV,
                settle_us,
            )?;
            report.gpu_uv_after = after_uv;

            let (div_n, achieved_hz) = match gpu_plan {
                GpuClockPlan::UseExistingNpll600 => (1u8, cru.pll_status(PllId::Npll).hz),
                GpuClockPlan::UseNpllDiv { div_n, hz } => (div_n, hz),
                GpuClockPlan::ReprogramNpll600 => {
                    if !allow_a53 {
                        vdd_center_uv = rk808::verify_live(&mut i2c).ok().map(|(_, buck1, _)| buck1);
                    }
                    match reprogram_npll_600(&cru, vdd_center_uv) {
                        Ok(hz) => (1u8, hz),
                        Err(e) => {
                            let cur_hz = current_gpu_hz(&cru);
                            report.gpu_plan = GpuClockPlan::KeepBootClock { hz: cur_hz };
                            report.gpu_hz = cur_hz;
                            return Err(e);
                        }
                    }
                }
                GpuClockPlan::KeepBootClock { hz } => return Ok(hz),
            };

            switch_gpu_con13_glitch_free(&cru, div_n)?;
            Ok(achieved_hz)
        })();
        match res {
            Ok(hz) => report.gpu_hz = hz,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    report.telemetry.clksel_13_after = cru.clksel(13).unwrap_or(0);
    match first_err {
        None => Ok(report),
        Some(e) => Err((report, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cru_grf::{
        hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, PLL_CON2_LOCK, PLL_CON3_AUX_MASK,
        PLL_CON3_DSMPD, PLL_CON3_PWRDOWN, PMUCRU_BASE, PMUGRF_BASE,
    };
    use crate::i2c::{
        ADDR_VALID_LOW, CLKDIV, CON, CON_MOD_TRX, CON_START, CON_STOP, IPD, IPD_MBRF, IPD_MBTF,
        IPD_NAKRCV, IPD_START, IPD_STOP, MRXADDR, MRXCNT, MRXRADDR, MTXCNT, RXDATA0, TXDATA0,
    };
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct OppMockDev {
        targets: BTreeMap<u8, [u8; 256]>,
        tx: Option<(u8, u8)>,
        rx_ptr: Option<(u8, u8)>,
        /// PLL bases (e.g. `CRU_BASE + 0x20`) that refuse to assert `CON2[31]` on lock.
        stuck_pll: Option<u64>,
        /// Timestamped log of I2C regulator VSEL writes: `(write_idx, addr, reg, value)`.
        i2c_writes: Vec<(usize, u8, u8, u8)>,
    }

    impl OppMockDev {
        fn new() -> Self {
            Self {
                targets: BTreeMap::new(),
                tx: None,
                rx_ptr: None,
                stuck_pll: None,
                i2c_writes: Vec::new(),
            }
        }

        fn add_standard_pmics(&mut self) {
            let mut rk = [0u8; 256];
            rk[rk808::ID_MSB as usize] = 0x00;
            rk[rk808::ID_LSB as usize] = 0x00;
            rk[rk808::DCDC_EN_REG as usize] = 0x6F;
            rk[rk808::LDO_EN_REG as usize] = 0xFF;
            rk[rk808::BUCK1_ON_VSEL as usize] = 0xC0 | 15; // 900 mV
            rk[rk808::BUCK2_ON_VSEL as usize] = 0x80 | 11; // 850 mV
            self.targets.insert(rk808::ADDR, rk);

            let mut s827 = [0u8; 256];
            s827[syr82x::ID1 as usize] = 0x88;
            s827[syr82x::ID2 as usize] = 0x09;
            s827[syr82x::VSEL0 as usize] = 0x80 | 9; // 825 mV
            self.targets.insert(syr82x::ADDR_SYR827, s827);

            let mut s828 = [0u8; 256];
            s828[syr82x::ID1 as usize] = 0x88;
            s828[syr82x::ID2 as usize] = 0x01;
            s828[syr82x::VSEL0 as usize] = 0x80 | 7; // 800 mV
            self.targets.insert(syr82x::ADDR_SYR828, s828);
        }
    }

    impl MockDevice for OppMockDev {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            // CRU PLL_CON2 (plain 32-bit, bit 31 RO PLL_LOCK).
            if addr >= CRU_BASE && addr < CRU_BASE + 0xE0 && (addr - CRU_BASE) % 0x20 == 0x08 {
                let old_lock = regs.get(addr) & PLL_CON2_LOCK;
                regs.set(addr, (v & !PLL_CON2_LOCK) | old_lock);
                return true;
            }
            // CRU PLL_CON3: hiword update + emulate PWRDOWN clearing/setting PLL_LOCK.
            if addr >= CRU_BASE && addr < CRU_BASE + 0xE0 && (addr - CRU_BASE) % 0x20 == 0x0C {
                let mask = v >> 16;
                let old = regs.get(addr);
                let next = (old & !mask) | (v & mask & 0xFFFF);
                regs.set(addr, next);
                let pll_base = addr - 0x0C;
                let con2 = pll_base + 0x08;
                if (mask & u32::from(PLL_CON3_PWRDOWN)) != 0 {
                    if (next & u32::from(PLL_CON3_PWRDOWN)) != 0 {
                        regs.set(con2, regs.get(con2) & !PLL_CON2_LOCK);
                    } else if self.stuck_pll != Some(pll_base) {
                        regs.set(con2, regs.get(con2) | PLL_CON2_LOCK);
                    }
                }
                return true;
            }
            // I2C0 controller.
            if addr >= I2C0_BASE && addr < I2C0_BASE + 0x300 {
                let ipd = I2C0_BASE + IPD;
                match addr - I2C0_BASE {
                    IPD => {
                        regs.set(ipd, regs.get(ipd) & !v);
                        return true;
                    }
                    CON => {
                        if v & CON_START != 0 {
                            regs.set(ipd, regs.get(ipd) | IPD_START);
                            self.tx = None;
                            self.rx_ptr = None;
                        }
                        if v & CON_STOP != 0 {
                            regs.set(ipd, regs.get(ipd) | IPD_STOP);
                        }
                    }
                    MTXCNT => {
                        let n = v as usize;
                        let bytes: Vec<u8> = (0..n)
                            .map(|i| (regs.get(I2C0_BASE + TXDATA0 + (i / 4) as u64 * 4) >> ((i % 4) * 8)) as u8)
                            .collect();
                        let mut it = bytes.into_iter();
                        if self.tx.is_none() {
                            let target = it.next().unwrap() >> 1;
                            if !self.targets.contains_key(&target) {
                                regs.set(ipd, regs.get(ipd) | IPD_NAKRCV);
                                return false;
                            }
                            let reg = it.next().unwrap();
                            self.tx = Some((target, reg));
                        }
                        let (target, mut reg) = self.tx.unwrap();
                        let write_idx = regs.writes.len().saturating_sub(1);
                        for b in it {
                            self.targets.get_mut(&target).unwrap()[reg as usize] = b;
                            self.i2c_writes.push((write_idx, target, reg, b));
                            reg = reg.wrapping_add(1);
                        }
                        self.tx = Some((target, reg));
                        regs.set(ipd, regs.get(ipd) | IPD_MBTF);
                    }
                    MRXCNT => {
                        let (target, mut reg) = match self.rx_ptr {
                            Some(p) => p,
                            None => {
                                let mrxaddr = regs.get(I2C0_BASE + MRXADDR);
                                let con = regs.get(I2C0_BASE + CON);
                                if (con & (3 << 1)) == CON_MOD_TRX {
                                    assert_eq!(mrxaddr & 1, 0, "CON_MOD_TRX MRXADDR bit 0 must be 0");
                                    assert_ne!(mrxaddr & ADDR_VALID_LOW, 0);
                                }
                                ((mrxaddr >> 1) as u8 & 0x7F, regs.get(I2C0_BASE + MRXRADDR) as u8)
                            }
                        };
                        let Some(file) = self.targets.get(&target) else {
                            regs.set(ipd, regs.get(ipd) | IPD_NAKRCV);
                            return false;
                        };
                        let mut words = [0u32; 8];
                        for i in 0..v as usize {
                            words[i / 4] |= u32::from(file[reg as usize]) << ((i % 4) * 8);
                            reg = reg.wrapping_add(1);
                        }
                        for (i, w) in words.iter().enumerate() {
                            regs.set(I2C0_BASE + RXDATA0 + i as u64 * 4, *w);
                        }
                        self.rx_ptr = Some((target, reg));
                        regs.set(ipd, regs.get(ipd) | IPD_MBRF);
                    }
                    _ => {}
                }
            }
            false
        }
    }

    fn seed_pll(m: &MockMmio<OppMockDev>, base: u64, params: PllParams, locked: bool, con3: u32) {
        m.set(base + 0x00, u32::from(params.fbdiv));
        m.set(
            base + 0x04,
            (u32::from(params.postdiv2) << 12) | (u32::from(params.postdiv1) << 8) | u32::from(params.refdiv),
        );
        m.set(base + 0x08, if locked { PLL_CON2_LOCK } else { 0 });
        m.set(base + 0x0C, con3);
    }

    /// Creates a realistic DHO924S boot mock: A53/A72 @ 816 MHz, GPLL @ 800 MHz, CPLL @ 68 MHz,
    /// NPLL @ 600 MHz, CON13 = 0x8341 (GPLL/2 = 400 MHz, GIC bits 0x83xx), CLKGATE_CON0/1[3]=1
    /// (GPLL parent gated by Linux cpufreq post_rate_change), DDR on DPLL (CON6[5:4]=2).
    fn boot_mock() -> MockMmio<OppMockDev> {
        let mut dev = OppMockDev::new();
        dev.add_standard_pmics();
        let m = MockMmio::with_device(dev);
        m.hiword_range(CRU_BASE, 0x1000);
        m.hiword_range(PMUCRU_BASE, 0x1000);
        m.hiword_range(PMUGRF_BASE, 0x1000);

        let pll_816 = PllParams { refdiv: 1, fbdiv: 68, postdiv1: 2, postdiv2: 1 };
        let pll_800 = PllParams { refdiv: 3, fbdiv: 200, postdiv1: 2, postdiv2: 1 };
        let pll_68 = PllParams { refdiv: 1, fbdiv: 34, postdiv1: 6, postdiv2: 2 };
        seed_pll(&m, CRU_BASE + 0x000, pll_816, true, 0x0108); // APLLL 816 MHz
        seed_pll(&m, CRU_BASE + 0x020, pll_816, true, 0x0108); // APLLB 816 MHz
        seed_pll(&m, CRU_BASE + 0x060, pll_68, true, 0x0108); // CPLL 68 MHz
        seed_pll(&m, CRU_BASE + 0x080, pll_800, true, 0x0108); // GPLL 800 MHz
        seed_pll(&m, CRU_BASE + 0x0A0, PllParams::NPLL_600M, true, 0x0108); // NPLL 600 MHz

        // Boot cluster selects & gates (Linux cpufreq leaves gpll_src bit 3 gated).
        m.set(CRU_BASE + CRU_CLKSEL_CON0 + 0 * 4, 0x0100); // A53 on APLLL /1, aclkm /2
        m.set(CRU_BASE + CRU_CLKSEL_CON0 + 1 * 4, 0x0101); // low-OPP atclk/pclk_dbg = /2
        m.set(CRU_BASE + CRU_CLKSEL_CON0 + 2 * 4, 0x0140); // A72 on APLLB /1, aclkm /2
        m.set(CRU_BASE + CRU_CLKSEL_CON0 + 3 * 4, 0x0101);
        m.set(CRU_BASE + CRU_CLKSEL_CON0 + 6 * 4, 0x0020); // DDR on DPLL (mux = 2)
        m.set(CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4, 0x8341); // GIC=0x83, GPU=GPLL(2)/2=400MHz
        m.set(CRU_BASE + CRU_CLKGATE_CON0 + 0 * 4, 0x0008); // A53 gpll_src gated
        m.set(CRU_BASE + CRU_CLKGATE_CON0 + 1 * 4, 0x0008); // A72 gpll_src gated
        m.set(CRU_BASE + CRU_CLKGATE_CON0 + 13 * 4, 0x0000);
        m.set(I2C0_BASE + CON, 0x3500);
        m
    }

    #[test]
    fn pll_params_exact_dho924s_rates() {
        for &(p, expected_hz) in &[
            (PllParams::APLLL_1416M, 1_416_000_000u64),
            (PllParams::APLLB_1800M, 1_800_000_000u64),
            (PllParams::NPLL_600M, 600_000_000u64),
        ] {
            assert_eq!(p.validate(), Ok(()));
            assert!((800_000_000..=3_200_000_000).contains(&p.vco_hz()), "VCO out of range: {}", p.vco_hz());
            assert_eq!(p.out_hz(), expected_hz);
        }
    }

    use core::cell::RefCell;

    struct TimedMmio<'a, M: MmioSpace> {
        inner: &'a M,
        timed_writes: RefCell<Vec<(u64, u64, u32)>>,
    }
    impl<M: MmioSpace> MmioSpace for TimedMmio<'_, M> {
        fn read32(&self, addr: u64) -> u32 {
            self.inner.read32(addr)
        }
        fn write32(&self, addr: u64, value: u32) {
            self.timed_writes.borrow_mut().push((self.inner.now_us(), addr, value));
            self.inner.write32(addr, value);
        }
        fn delay_us(&self, us: u64) {
            self.inner.delay_us(us);
        }
        fn now_us(&self) -> u64 {
            self.inner.now_us()
        }
    }

    #[test]
    fn voltage_written_and_settled_before_any_cru_write() {
        let m = boot_mock();
        let tm = TimedMmio { inner: &m, timed_writes: RefCell::new(Vec::new()) };
        // Leave I2C0 CLKDIV == 0 to verify conservative 100 kHz init path.
        assert_eq!(m.get(I2C0_BASE + CLKDIV), 0);

        let report = bring_up_dho924s(&tm, OppTarget::DHO924S).expect("full DHO924S bring-up");
        assert_eq!(report.rk808_id, (0x00, 0x00));
        assert_eq!(report.syr827_id, (0x88, 0x09));
        assert_eq!(report.syr828_id, (0x88, 0x01));
        assert_eq!((report.cpu_l_uv_before, report.cpu_l_uv_after, report.cpu_l_hz), (850_000, 1_125_000, 1_416_000_000));
        assert_eq!((report.cpu_b_uv_before, report.cpu_b_uv_after, report.cpu_b_hz), (825_000, 1_200_000, 1_800_000_000));
        assert_eq!((report.gpu_uv_before, report.gpu_uv_after, report.gpu_hz), (800_000, 925_000, 600_000_000));
        assert_eq!(report.gpu_plan, GpuClockPlan::UseExistingNpll600);
        assert_eq!(report.telemetry.clksel_13_before, 0x8341);
        assert_eq!(report.telemetry.clksel_13_after, 0x8360);

        // I2C0 initialized at 100 kHz when CLKDIV was 0, and CON[15:8]=0x3500 survived intact.
        let (l100, h100) = i2c::clk_divisors(200_000_000, 100_000).unwrap();
        assert_eq!(m.get(I2C0_BASE + CLKDIV), (u32::from(h100) << 16) | u32::from(l100));
        assert_eq!(m.get(I2C0_BASE + CON), 0x3500);

        let writes = m.writes();
        let timed = tm.timed_writes.borrow();
        assert_eq!(writes.len(), timed.len());
        let i2c_writes = m.dev.borrow().i2c_writes.clone();

        // Check <= 100 mV upward voltage ramp steps and >= 200 us inter-step settle for ALL three rails.
        let check_ramp = |addr: u8, reg: u8, expected: &[u32], min_uv: u32, step_uv: u32| {
            let entries: Vec<(usize, u32)> = i2c_writes
                .iter()
                .filter(|&&(_, a, r, _)| a == addr && r == reg)
                .map(|&(idx, _, _, v)| (idx, min_uv + u32::from(v & 0x3F) * step_uv))
                .collect();
            let volts: Vec<u32> = entries.iter().map(|&(_, uv)| uv).collect();
            assert_eq!(volts, expected);
            for w in entries.windows(2) {
                assert!(w[1].1 - w[0].1 <= RAMP_STEP_UV, "step > 100 mV: {} -> {}", w[0].1, w[1].1);
                let dt = timed[w[1].0].0 - timed[w[0].0].0;
                assert!(dt >= RAMP_STEP_SETTLE_US, "inter-step settle {} us < 200 us", dt);
            }
            entries.last().unwrap().0
        };
        let last_a53_vsel = check_ramp(
            rk808::ADDR,
            rk808::BUCK2_ON_VSEL,
            &[950_000, 1_050_000, 1_125_000],
            rk808::BUCK_MIN_UV,
            rk808::BUCK_STEP_UV,
        );
        assert_eq!(m.dev.borrow().targets[&rk808::ADDR][rk808::BUCK2_ON_VSEL as usize] & 0xC0, 0x80);

        let last_a72_vsel = check_ramp(
            syr82x::ADDR_SYR827,
            syr82x::VSEL0,
            &[925_000, 1_025_000, 1_125_000, 1_200_000],
            syr82x::MIN_UV,
            syr82x::STEP_UV,
        );
        let last_gpu_vsel = check_ramp(
            syr82x::ADDR_SYR828,
            syr82x::VSEL0,
            &[900_000, 925_000],
            syr82x::MIN_UV,
            syr82x::STEP_UV,
        );

        // Strict ordering AND >= 600 us settle between each rail's final VSEL write and first CRU write.
        let first_a53_cru = writes.iter().position(|&(a, _)| {
            a == CRU_BASE + CRU_CLKSEL_CON0
                || a == CRU_BASE + CRU_CLKSEL_CON0 + 4
                || a == CRU_BASE + CRU_CLKGATE_CON0
                || (a >= CRU_BASE && a < CRU_BASE + 0x10)
        }).unwrap();
        assert!(last_a53_vsel < first_a53_cru, "A53 voltage must be written before any A53 CRU write");
        assert!(timed[first_a53_cru].0 - timed[last_a53_vsel].0 >= MIN_FINAL_SETTLE_US, "A53 final settle >= 600 us");

        let first_a72_cru = writes.iter().position(|&(a, _)| {
            a == CRU_BASE + CRU_CLKSEL_CON0 + 8
                || a == CRU_BASE + CRU_CLKSEL_CON0 + 12
                || a == CRU_BASE + CRU_CLKGATE_CON0 + 4
                || (a >= CRU_BASE + 0x20 && a < CRU_BASE + 0x30)
        }).unwrap();
        assert!(last_a72_vsel < first_a72_cru, "A72 voltage must be written before any A72 CRU write");
        assert!(timed[first_a72_cru].0 - timed[last_a72_vsel].0 >= MIN_FINAL_SETTLE_US, "A72 final settle >= 600 us");

        let first_gpu_cru = writes.iter().position(|&(a, _)| a == CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4).unwrap();
        assert!(last_gpu_vsel < first_gpu_cru, "GPU voltage must be written before any GPU CRU write");
        assert!(timed[first_gpu_cru].0 - timed[last_gpu_vsel].0 >= MIN_FINAL_SETTLE_US, "GPU final settle >= 600 us");

        // Verify exact A53 pre-park divider -> ungate CLKGATE_CON0 -> park GPLL -> core_div=0 -> PWRDOWN=1->CON0/1/2->PWRDOWN=0 -> select APLLL order.
        let a53_con1_div = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 + 4 && v == hiword(0x1F1F, 0x0606)).unwrap();
        let a53_aclkm = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 && v == hiword(0x1F00, 0x0100)).unwrap();
        let a53_ungate = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKGATE_CON0 && v == hiword(0x0009, 0x0000)).unwrap();
        let a53_park = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 && v == hiword(0x00C0, 0x00C0)).unwrap();
        let a53_core0 = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 && v == hiword(0x001F, 0x0000)).unwrap();
        let a53_pwrdn = writes.iter().position(|&(a, v)| a == CRU_BASE + 0x0C && v == hiword(PLL_CON3_PWRDOWN, PLL_CON3_PWRDOWN)).unwrap();
        let a53_con0 = writes.iter().position(|&(a, _)| a == CRU_BASE + 0x00).unwrap();
        let a53_pwrup = writes.iter().position(|&(a, v)| a == CRU_BASE + 0x0C && v == hiword(PLL_CON3_PWRDOWN, 0)).unwrap();
        let a53_sel = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 && v == hiword(0x00C0, 0x0000)).unwrap();
        assert!(
            last_a53_vsel < a53_con1_div
                && a53_con1_div < a53_aclkm
                && a53_aclkm < a53_ungate
                && a53_ungate < a53_park
                && a53_park < a53_core0
                && a53_core0 < a53_pwrdn
                && a53_pwrdn < a53_con0
                && a53_con0 < a53_pwrup
                && a53_pwrup < a53_sel,
            "A53 clock transition sequence out of order"
        );
        assert_eq!(m.get(CRU_BASE + CRU_CLKGATE_CON0) & 0x0009, 0, "A53 parent gates ungated");

        // Verify exact A72 pre-park divider -> ungate CLKGATE_CON1 -> park GPLL -> core_div=0 -> PWRDOWN=1->CON0/1/2->PWRDOWN=0 -> select APLLB order.
        let a72_con3_div = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 + 12 && v == hiword(0x1F1F, 0x0808)).unwrap();
        let a72_aclkm = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 + 8 && v == hiword(0x1F00, 0x0100)).unwrap();
        let a72_ungate = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKGATE_CON0 + 4 && v == hiword(0x000A, 0x0000)).unwrap();
        let a72_park = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 + 8 && v == hiword(0x00C0, 0x00C0)).unwrap();
        let a72_core0 = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 + 8 && v == hiword(0x001F, 0x0000)).unwrap();
        let a72_pwrdn = writes.iter().position(|&(a, v)| a == CRU_BASE + 0x2C && v == hiword(PLL_CON3_PWRDOWN, PLL_CON3_PWRDOWN)).unwrap();
        let a72_con0 = writes.iter().position(|&(a, _)| a == CRU_BASE + 0x20).unwrap();
        let a72_pwrup = writes.iter().position(|&(a, v)| a == CRU_BASE + 0x2C && v == hiword(PLL_CON3_PWRDOWN, 0)).unwrap();
        let a72_sel = writes.iter().position(|&(a, v)| a == CRU_BASE + CRU_CLKSEL_CON0 + 8 && v == hiword(0x00C0, 0x0040)).unwrap();
        assert!(
            last_a72_vsel < a72_con3_div
                && a72_con3_div < a72_aclkm
                && a72_aclkm < a72_ungate
                && a72_ungate < a72_park
                && a72_park < a72_core0
                && a72_core0 < a72_pwrdn
                && a72_pwrdn < a72_con0
                && a72_con0 < a72_pwrup
                && a72_pwrup < a72_sel,
            "A72 clock transition sequence out of order"
        );
        assert_eq!(m.get(CRU_BASE + CRU_CLKGATE_CON0 + 4) & 0x000A, 0, "A72 parent gates ungated");

        // Zero writes to CPLL/GPLL/CLKGATE_CON13/CLKGATE_CON30, and zero PLL_CON3_AUX_MASK writes.
        assert!(writes.iter().all(|&(a, _)| !(CRU_BASE + 0x60..CRU_BASE + 0xA0).contains(&a)));
        assert!(m.writes_to(CRU_BASE + CRU_CLKGATE_CON0 + 13 * 4).is_empty());
        assert!(m.writes_to(CRU_BASE + CRU_CLKGATE_CON0 + 30 * 4).is_empty());
        for con3_addr in [CRU_BASE + 0x0C, CRU_BASE + 0x2C, CRU_BASE + 0xAC] {
            for w in m.writes_to(con3_addr) {
                assert_eq!((w >> 16) as u16 & PLL_CON3_AUX_MASK, 0);
            }
        }

        // Pre-existing non-zero CLKDIV must not be overwritten.
        let m2 = boot_mock();
        m2.set(I2C0_BASE + CLKDIV, (30 << 16) | 33);
        bring_up_dho924s(&m2, OppTarget::DHO924S).unwrap();
        assert!(m2.writes_to(I2C0_BASE + CLKDIV).is_empty(), "existing CLKDIV must be preserved");
    }

    #[test]
    fn gpu_switch_never_transients_800mhz_and_preserves_con13_upper_byte() {
        // Case 1: new_div < old_div (GPLL 800/2=400 -> NPLL 600/1=600):
        // Must switch mux FIRST (0x8341 -> 0x8361 = 300 MHz), THEN drop divider (0x8361 -> 0x8360 = 600 MHz).
        let m1 = boot_mock();
        let r1 = bring_up_dho924s(&m1, OppTarget::DHO924S).unwrap();
        assert_eq!(r1.gpu_plan, GpuClockPlan::UseExistingNpll600);
        assert_eq!(r1.gpu_hz, 600_000_000);
        let con13_addr = CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4;
        assert_eq!(
            m1.writes_to(con13_addr),
            [hiword(0x00E0, 0x0060), hiword(0x001F, 0x0000)],
            "must switch to NPLL/2 (300 MHz) before NPLL/1 (600 MHz), never 800 MHz"
        );
        assert_eq!(m1.get(con13_addr), 0x8360, "upper byte 0x83xx (aclk_gic_pre) untouched");
        assert!(m1.writes_to(CRU_BASE + CRU_CLKGATE_CON0 + 13 * 4).is_empty());

        // Case 2: new_div > old_div (GPLL 800/2=400 -> NPLL 1800/3=600):
        // Must raise divider FIRST (0x8341 -> 0x8342 = 266.7 MHz), THEN switch mux (0x8342 -> 0x8362 = 600 MHz).
        let m2 = boot_mock();
        let npll_1800 = PllParams { refdiv: 1, fbdiv: 75, postdiv1: 1, postdiv2: 1 };
        seed_pll(&m2, CRU_BASE + 0x0A0, npll_1800, true, 0x0108);
        let r2 = bring_up_dho924s(&m2, OppTarget::DHO924S).unwrap();
        assert_eq!(r2.gpu_plan, GpuClockPlan::UseNpllDiv { div_n: 3, hz: 600_000_000 });
        assert_eq!(r2.gpu_hz, 600_000_000);
        assert_eq!(
            m2.writes_to(con13_addr),
            [hiword(0x001F, 0x0002), hiword(0x00E0, 0x0060)],
            "must raise divider to /3 before switching to 1800 MHz NPLL"
        );
        assert_eq!(m2.get(con13_addr), 0x8362, "upper byte 0x83xx (aclk_gic_pre) untouched");
        // Zero writes to NPLL in both UseExistingNpll600 and UseNpllDiv.
        assert!(m1.writes().iter().all(|&(a, _)| !(CRU_BASE + 0xA0..CRU_BASE + 0xB0).contains(&a)));
        assert!(m2.writes().iter().all(|&(a, _)| !(CRU_BASE + 0xA0..CRU_BASE + 0xB0).contains(&a)));
    }

    #[test]
    fn npll_plan_uses_existing_or_div_and_fails_closed_on_slow_or_unknown() {
        let m = boot_mock();
        let cru = Cru::new(&m);

        // Rule 1: 600 MHz -> UseExistingNpll600.
        seed_pll(&m, CRU_BASE + 0x0A0, PllParams::NPLL_600M, true, 0x0108);
        assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::UseExistingNpll600);

        // Above factory 600 MHz cap (e.g. 606 MHz -> div_n=2 -> 303 MHz < 500 MHz) -> KeepBootClock.
        let npll_606 = PllParams { refdiv: 4, fbdiv: 101, postdiv1: 1, postdiv2: 1 };
        assert_eq!(npll_606.out_hz(), 606_000_000);
        seed_pll(&m, CRU_BASE + 0x0A0, npll_606, true, 0x0108);
        assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::KeepBootClock { hz: 400_000_000 });

        // Rule 2: 1000 MHz -> div_n=2 (500 MHz); 800 MHz -> div_n=2 (400 MHz < 500 MHz) -> KeepBootClock.
        let npll_1000 = PllParams { refdiv: 3, fbdiv: 125, postdiv1: 1, postdiv2: 1 };
        seed_pll(&m, CRU_BASE + 0x0A0, npll_1000, true, 0x0108);
        assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::UseNpllDiv { div_n: 2, hz: 500_000_000 });

        let npll_800 = PllParams { refdiv: 3, fbdiv: 200, postdiv1: 2, postdiv2: 1 };
        seed_pll(&m, CRU_BASE + 0x0A0, npll_800, true, 0x0108);
        assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::KeepBootClock { hz: 400_000_000 });

        // Rule 3: pwrdown && !locked && work_mode == 1 && con3_aux == gpll.con3_aux -> ReprogramNpll600.
        seed_pll(&m, CRU_BASE + 0x0A0, npll_800, false, 0x0109); // work_mode=1, dsmpd=1, pwrdown=1
        assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::ReprogramNpll600);
        // Verify ReprogramNpll600 actually programs NPLL to 600 MHz and switches GPU cleanly.
        let m_reprog = boot_mock();
        seed_pll(&m_reprog, CRU_BASE + 0x0A0, npll_800, false, 0x0109);
        let r_reprog = bring_up_dho924s(&m_reprog, OppTarget::DHO924S).unwrap();
        assert_eq!(r_reprog.gpu_plan, GpuClockPlan::ReprogramNpll600);
        assert_eq!(r_reprog.gpu_hz, 600_000_000);
        assert_eq!(m_reprog.get(CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4), 0x8360);

        for (con3, locked) in [(0x0008, false), (0x0009, false), (0x0008, true)] {
            seed_pll(&m, CRU_BASE + 0x0a0, npll_800, locked, con3);
            assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::ReprogramNpll600);
        }

        // Rule 4 fail-closed cases: ZERO NPLL_CON* and ZERO CLKSEL_CON13 writes!
        let fail_closed_cases: &[(&str, bool, u32)] = &[
            ("slow mode powered down yet locked", true, 0x0009),
            ("slow mode fractional", false, 0x0000),
            ("work_mode=2 (deep slow)", false, 0x0208),
            ("pwrdown && locked inconsistent", true, 0x0109),
            ("fractional mode (!dsmpd)", true, 0x0100),
            ("con3_aux mismatch (bit 1 set)", true, 0x010A),
            ("active unlocked (!pwrdown && !locked)", false, 0x0108),
        ];
        for &(label, locked, con3) in fail_closed_cases {
            let mc = boot_mock();
            seed_pll(&mc, CRU_BASE + 0x0A0, PllParams::NPLL_600M, locked, con3);
            let cruc = Cru::new(&mc);
            assert_eq!(plan_gpu_clock(&cruc), GpuClockPlan::KeepBootClock { hz: 400_000_000 }, "case: {}", label);

            let rc = bring_up_dho924s(&mc, OppTarget::DHO924S).unwrap();
            assert_eq!(rc.gpu_plan, GpuClockPlan::KeepBootClock { hz: 400_000_000 }, "case: {}", label);
            assert_eq!(rc.gpu_hz, 400_000_000, "case: {}", label);
            assert!(
                mc.writes().iter().all(|&(a, _)| !(CRU_BASE + 0xA0..CRU_BASE + 0xB0).contains(&a)),
                "must not touch NPLL on {}",
                label
            );
            assert!(
                mc.writes_to(CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4).is_empty(),
                "must not touch CLKSEL_CON13 on {}",
                label
            );
        }
    }

    #[test]
    fn npll_cold_boot_slow_mode_reprograms_600mhz_and_guards_con5() {
        let npll = CRU_BASE + 0xa0;
        let cs5 = CRU_BASE + CRU_CLKSEL_CON0 + 5 * 4;
        let cs13 = CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4;
        let gate = CRU_BASE + CRU_CLKGATE_CON0 + 2 * 4;
        for (con3, buck_sel, expected_cs5) in [(0x0008, 15, 0x8580), (0x0009, 7, 0x8541)] {
            let m = boot_mock();
            let cru = Cru::new(&m);
            seed_pll(&m, npll, PllParams::NPLL_600M, false, con3);
            m.set(cs13, 0x8361);
            m.set(cs5, 0x8080);
            m.set(gate, 6);
            m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap()[rk808::BUCK1_ON_VSEL as usize] = buck_sel;
            assert_eq!(current_gpu_hz(&cru), 12_000_000);
            assert_eq!(plan_gpu_clock(&cru), GpuClockPlan::ReprogramNpll600);
            let report = bring_up_dho924s(&m, OppTarget::DHO924S).unwrap();
            let writes = m.writes();
            let pos = |reg, val| writes.iter().position(|&w| w == (reg, val)).unwrap();
            let cs_clamp = pos(cs5, hiword(0x1f00, 0x0500));
            let ungate = pos(gate, hiword(6, 0));
            let divide = pos(cs5, hiword(0x1f, 1));
            let park = pos(cs5, hiword(0xc0, 0x40));
            let gpu_park = pos(cs13, hiword(0xe0, 0x40));
            let power_down = pos(npll + 12, hiword(PLL_CON3_PWRDOWN, PLL_CON3_PWRDOWN));
            assert!(ungate < divide && divide < park && park < power_down);
            assert!(cs_clamp < power_down && gpu_park < power_down);
            assert_eq!(m.get(gate), 0);
            assert!(cru.pll_status(PllId::Npll).locked);
            assert_eq!((cru.pll_status(PllId::Npll).hz, report.gpu_hz), (600_000_000, 600_000_000));
            assert_eq!((m.get(cs5), m.get(cs13)), (expected_cs5, 0x8360));
            if buck_sel == 15 {
                let normal = pos(npll + 12, hiword(0x0300, 0x0100));
                let restore = pos(cs5, hiword(0xc0, 0x80));
                assert!(normal < restore && restore < pos(cs5, hiword(0x1f, 0)));
            } else {
                assert!(!m.writes_to(cs5).contains(&hiword(0xc0, 0x80)));
            }
        }

        // A failed lock leaves both consumers at their existing safe divisors on GPLL.
        let m = boot_mock();
        seed_pll(&m, npll, PllParams::NPLL_600M, false, 0x0008);
        m.dev.borrow_mut().stuck_pll = Some(npll);
        m.set(cs5, 0x8082);
        m.set(cs13, 0x8363);
        let (report, err) = bring_up_dho924s(&m, OppTarget::DHO924S).unwrap_err();
        assert_eq!(err, SocError::Timeout);
        assert_eq!((m.get(cs5), m.get(cs13)), (0x8542, 0x8343));
        assert_eq!(report.gpu_plan, GpuClockPlan::KeepBootClock { hz: 200_000_000 });
        assert_eq!(m.writes_to(cs13), [hiword(0xe0, 0x40)]);
    }

    #[test]
    fn syr828_disabled_on_cold_boot_soft_starts_before_npll_and_con13() {
        let m = boot_mock();
        let npll = CRU_BASE + 0xa0;
        let cs13 = CRU_BASE + CRU_CLKSEL_CON0 + 13 * 4;
        seed_pll(&m, npll, PllParams::NPLL_600M, false, 0x0008);
        m.set(cs13, 0x8361);
        m.dev.borrow_mut().targets.get_mut(&syr82x::ADDR_SYR828).unwrap()[0] = 0x3f;
        let tm = TimedMmio { inner: &m, timed_writes: RefCell::new(Vec::new()) };
        let report = bring_up_dho924s(&tm, OppTarget::DHO924S).unwrap();
        assert_eq!((report.gpu_uv_before, report.gpu_uv_after), (0, 925_000));
        let timed = tm.timed_writes.borrow();
        let rail: Vec<_> = m.dev.borrow().i2c_writes.iter()
            .filter(|&&(_, addr, reg, _)| addr == syr82x::ADDR_SYR828 && reg == syr82x::VSEL0)
            .map(|&(idx, _, _, val)| (timed[idx].0, val)).collect();
        assert_eq!(rail.iter().map(|&(_, val)| val).collect::<Vec<_>>(), [0x87, 0x8f, 0x91]); // 800, 900, 925 mV
        assert!(rail[1].0 >= rail[0].0 + 1_000);
        assert!(rail[2].0 >= rail[1].0 + 200);
        let first_clock = timed.iter().find(|&&(_, addr, _)| addr == cs13 || (npll..npll + 16).contains(&addr)).unwrap();
        assert!(first_clock.0 >= rail[2].0 + 600);
        assert_eq!(report.gpu_hz, 600_000_000);
    }

    #[test]
    fn i2c_nak_or_pll_lock_timeout_falls_back_cleanly() {
        // Sub-case 1: Absent SYR827 (0x40 NAKs) -> Err(Nak), zero A72 CRU writes, A53 & Mali still succeed!
        let m_nak = boot_mock();
        m_nak.dev.borrow_mut().targets.remove(&syr82x::ADDR_SYR827);
        let (r_nak, err_nak) = bring_up_dho924s(&m_nak, OppTarget::DHO924S).expect_err("absent SYR827 must error");
        assert_eq!(err_nak, SocError::Nak);
        assert_eq!(r_nak.cpu_l_hz, 1_416_000_000, "A53 still brought up independently");
        assert_eq!(r_nak.gpu_hz, 600_000_000, "Mali still brought up independently");
        assert_eq!(r_nak.cpu_b_hz, 816_000_000, "A72 stayed at boot clock");
        assert!(m_nak.writes_to(CRU_BASE + CRU_CLKSEL_CON0 + 8).is_empty(), "no CON2 writes on SYR827 NAK");
        assert!(m_nak.writes_to(CRU_BASE + CRU_CLKSEL_CON0 + 12).is_empty(), "no CON3 writes on SYR827 NAK");
        assert!(m_nak.writes_to(CRU_BASE + CRU_CLKGATE_CON0 + 4).is_empty(), "no CLKGATE_CON1 writes on SYR827 NAK");
        assert!(m_nak.writes().iter().all(|&(a, _)| !(CRU_BASE + 0x20..CRU_BASE + 0x30).contains(&a)));

        // Sub-case 2: Stuck APLLB_CON2[31] == 0 (lock timeout) -> Err(Timeout) in bounded ticks,
        // leaving Cluster B safely parked on GPLL 800 MHz while A53 & Mali succeed.
        let m_to = boot_mock();
        m_to.dev.borrow_mut().stuck_pll = Some(CRU_BASE + 0x20);
        let (r_to, err_to) = bring_up_dho924s(&m_to, OppTarget::DHO924S).expect_err("APLLB timeout must error");
        assert_eq!(err_to, SocError::Timeout);
        assert_eq!(r_to.cpu_l_hz, 1_416_000_000);
        assert_eq!(r_to.gpu_hz, 600_000_000);
        assert_eq!(r_to.cpu_b_hz, 800_000_000, "A72 stays parked on GPLL 800 MHz");
        assert_eq!((m_to.get(CRU_BASE + CRU_CLKSEL_CON0 + 8) >> 6) & 3, 3, "CON2 mux must remain parked on GPLL (3)");
        assert_eq!((m_to.get(CRU_BASE + 0x2C) >> 8) & 3, 0, "failed APLLB left in slow mode");
        assert!(m_to.now_us() < 50_000, "timeout must be tightly bounded");
    }

    #[test]
    fn ddr_and_cross_cluster_guards_skip_unsafe_clusters() {
        // 1. CLKSEL_CON6[5:4] == 0 (DDR on APLLL): skip A53 without touching APLLL or BUCK2; A72 & Mali succeed.
        let m_ddr_l = boot_mock();
        m_ddr_l.set(CRU_BASE + CRU_CLKSEL_CON0 + 6 * 4, 0x0000); // DDR mux = 0 (APLLL)
        let r_ddr_l = bring_up_dho924s(&m_ddr_l, OppTarget::DHO924S).unwrap();
        assert!(r_ddr_l.cpu_l_skipped);
        assert!(!r_ddr_l.cpu_b_skipped);
        assert_eq!(r_ddr_l.cpu_l_hz, 816_000_000);
        assert_eq!(r_ddr_l.cpu_b_hz, 1_800_000_000);
        assert_eq!(r_ddr_l.gpu_hz, 600_000_000);
        assert!(m_ddr_l.writes().iter().all(|&(a, _)| !(CRU_BASE..CRU_BASE + 0x10).contains(&a)));
        assert!(m_ddr_l.writes_to(CRU_BASE + CRU_CLKSEL_CON0).is_empty());
        assert!(m_ddr_l.dev.borrow().i2c_writes.iter().all(|&(_, a, _, _)| a != rk808::ADDR));

        // 2. CLKSEL_CON6[5:4] == 1 (DDR on APLLB): skip A72 without touching APLLB or SYR827; A53 & Mali succeed.
        let m_ddr_b = boot_mock();
        m_ddr_b.set(CRU_BASE + CRU_CLKSEL_CON0 + 6 * 4, 0x0010); // DDR mux = 1 (APLLB)
        let r_ddr_b = bring_up_dho924s(&m_ddr_b, OppTarget::DHO924S).unwrap();
        assert!(!r_ddr_b.cpu_l_skipped);
        assert!(r_ddr_b.cpu_b_skipped);
        assert_eq!(r_ddr_b.cpu_l_hz, 1_416_000_000);
        assert_eq!(r_ddr_b.cpu_b_hz, 816_000_000);
        assert_eq!(r_ddr_b.gpu_hz, 600_000_000);
        assert!(m_ddr_b.writes().iter().all(|&(a, _)| !(CRU_BASE + 0x20..CRU_BASE + 0x30).contains(&a)));
        assert!(m_ddr_b.writes_to(CRU_BASE + CRU_CLKSEL_CON0 + 8).is_empty());
        assert!(m_ddr_b.dev.borrow().i2c_writes.iter().all(|&(_, a, _, _)| a != syr82x::ADDR_SYR827));

        // 3. CON0[7:6] == 0 && CON2[7:6] == 0 (A72 cross-parented onto APLLL): skip BOTH clusters; Mali succeeds.
        let m_cross = boot_mock();
        m_cross.set(CRU_BASE + CRU_CLKSEL_CON0 + 0 * 4, 0x0100); // CON0 mux = 0 (APLLL)
        m_cross.set(CRU_BASE + CRU_CLKSEL_CON0 + 2 * 4, 0x0100); // CON2 mux = 0 (APLLL!)
        let r_cross = bring_up_dho924s(&m_cross, OppTarget::DHO924S).unwrap();
        assert!(r_cross.cpu_l_skipped);
        assert!(r_cross.cpu_b_skipped);
        assert_eq!(r_cross.gpu_hz, 600_000_000);
        assert!(m_cross.writes().iter().all(|&(a, _)| !(CRU_BASE..CRU_BASE + 0x30).contains(&a)));
        assert!(m_cross.writes_to(CRU_BASE + CRU_CLKSEL_CON0).is_empty());
        assert!(m_cross.writes_to(CRU_BASE + CRU_CLKSEL_CON0 + 8).is_empty());
        assert!(m_cross
            .dev
            .borrow()
            .i2c_writes
            .iter()
            .all(|&(_, a, _, _)| a != rk808::ADDR && a != syr82x::ADDR_SYR827));

        // 4. Global pre-flight con3_aux mismatch fails closed with ZERO writes anywhere.
        let m_aux = boot_mock();
        m_aux.set(CRU_BASE + 0x0C, 0x0108 | 0x0002); // APLLL aux bit 1 differs from GPLL
        let (_, err_aux) = bring_up_dho924s(&m_aux, OppTarget::DHO924S).expect_err("aux mismatch must abort");
        assert_eq!(err_aux, SocError::Io);
        assert!(m_aux.writes().is_empty(), "failed pre-flight must issue zero writes");
        assert_eq!(PLL_CON3_DSMPD, 1 << 3);

        // 5. Live DHO924S silicon starts with APLLB in 24 MHz slow mode (CON3 = 0x008).
        let m_slow = boot_mock();
        m_slow.set(CRU_BASE + 0x2C, 0x0008); // APLLB: work_mode=0, dsmpd=1, pwrdown=0
        let rep_slow = bring_up_dho924s(&m_slow, OppTarget::DHO924S)
            .expect("slow-mode APLLB on offline A72 cluster must bring up all three rails");
        assert_eq!(rep_slow.cpu_l_hz, 1_416_000_000);
        assert_eq!(rep_slow.cpu_b_hz, 1_800_000_000);
        assert_eq!(rep_slow.gpu_hz, 600_000_000);
    }
}
