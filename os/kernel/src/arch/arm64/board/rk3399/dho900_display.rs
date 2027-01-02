//! Bare-metal RK3399 display bring-up for the Rigol DHO900 1024x600 JD9365 MIPI-DSI panel
//! driven by VOPL (`0xff8f_0000`) + DW-MIPI-DSI0 (`0xff96_0000`) + PWM0 backlight (`0xff42_0000`),
//! and the second head: VOPB (`0xff90_0000`) + DW-HDMI (`0xff94_0000`), hot-plugged
//! (`tick_hdmi_hotplug`, `rk3399_display::multi_head`) on a worker thread off core 0: its PHY
//! DDC transactions run with a shared deadline while core 0 serves Ethernet. Userspace sees the
//! HDMI head through a shared page following the PAL scanout rows.

use super::{mm_heap, mmu, rk3399_boot::{pmu_power_up_and_unidle, soc_mmio}, boot_store::STORE, sched_arm64, timer};
use super::dho900_hw::{DeviceLine, SleepClock, ETIMEDOUT};
use super::vectors::uaccess;
use makepad_os_core::lockdep::rank;
use super::sched_arm64::KMutex;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::VA_MMIO_BASE;
use makepad_os_core::drv::{irq::Progress, resources::Generation, Mmio};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_rk3399_soc::{
    cru_grf::{
        hiword, Cru, Grf, PinFunc, PllId, Pull, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE,
        PLL_CON0_FBDIV_MASK, PLL_CON1_MASK, PLL_CON2_FRAC_MASK, PLL_CON2_LOCK,
        PLL_CON3_DSMPD, PLL_CON3_PWRDOWN, PLL_CON3_WORK_MODE_MASK, PMUCRU_BASE,
        PMUCRU_CLKGATE_CON0, PMUGRF_BASE, PMUGRF_GPIO0A_IOMUX, PMU_BASE,
    },
    gpio::{Gpio, Pin as SocPin},
    mmio::{poll_until, MmioSpace},
    pmu::{bus_idle, PD_HDCP, PD_VIO, PD_VO, PMU_BUS_IDLE_ACK, PMU_BUS_IDLE_ST, PMU_PWRDN_ST},
    tsadc_pwm_wdt::{PWM_BASE, PWM_CONTINUOUS, PWM_CTRL, PWM_DUTY, PWM_DUTY_POSITIVE, PWM_ENABLE, PWM_PERIOD},
};
use makepad_os_core::edid::{DisplayMode, MAX_EDID_MODES};
use rk3399_display::{
    board::{DisplayBoard, Pin},
    hdmi::{bits, reg, timing_from_mode, Hdmi, HdmiError, PhySnapshot, DDC_IOMUX_FUNC, DDC_PINS, HDMI_BASE, RK3399_TMDS_PHY},
    mipi_dsi::{panel_on, Dsi, DSI_BASE},
    multi_head::{
        hdmi_framebuffer, rk3399_vpll_dclk, HdmiAnswer, HdmiMailbox, HdmiOutputMode, HdmiRequestGate, HdmiSwapchain, HotplugEvent, MultiHeadError,
        PanelPower, Rk3399DualDisplay, HDMI_BUFFERS, HDMI_FB_MAX_BYTES, HDMI_MODE_FILTER, HEAD_HDMI, HPD_POLL_NS, LCD_BACKLIGHT_PERMILLE, VOPB_ID,
    },
    vop::{self, Framebuffer, ScanoutFaults, Vop, VOPB_BASE, VOPL_BASE},
};

pub const WIDTH: usize = 1024;
pub const HEIGHT: usize = 600;
const FB_BYTES: usize = WIDTH * HEIGHT * 4;
const FB_ALLOC_ORDER: usize = 10; // 4 MiB contiguous DMA32 allocation (> 2,457,600 B)
const VOPL_IOMMU_BASE: u64 = 0xFF8F_3F00;
const VOPB_IOMMU_BASE: u64 = 0xFF90_3F00;
const DISPLAY_BYTES: usize = FB_BYTES + core::mem::size_of::<HdmiMailbox>();
const _: () = assert!(DISPLAY_BYTES <= 4096 << FB_ALLOC_ORDER && FB_BYTES % core::mem::align_of::<HdmiMailbox>() == 0);
/// Independently allocated DMA32 framebuffers ([`HDMI_BUFFERS`]). Each fits every advertised mode.
const HDMI_FB_ALLOC_ORDER: usize = 11;
const _: () = assert!((1u64 << HDMI_FB_ALLOC_ORDER) * 4096 >= HDMI_FB_MAX_BYTES);
/// VPLL (`CRU_VPLL_CON0..3`) feeds VOPB's `dclk_vop0`; `CLKSEL_CON49`: [7:0] divider,
/// [9:8] source (0 = VPLL), [11] 0 = divider (not fractional) output.
const CRU_VPLL_CON0: u64 = 0xC0;
const CRU_CLKSEL_DCLK_VOP0: u16 = 49;
/// The bus clocks of VOPB and VOPL (`vop::vop_bus_clock_writes`).
const CRU_CLKSEL_VOP_BUS: [u64; 2] = [47, 48];
/// Power domains PD_VIO (20), PD_VO (21) and PD_HDCP (24, the DW-HDMI's domain, a child of
/// PD_VIO), in `PMU_PWRDN_CON` / `PMU_PWRDN_ST`.
const PD_VIO_VO: u32 = PD_VIO | PD_VO;
/// Bus-idle bits for VIO (17), VOPB (18), VOPL (19) and HDCP (22).
const IDLE_VIO_VOPB_VOPL: u32 = (1 << 17) | (1 << 18) | (1 << 19);
const IDLE_HDCP: u32 = 1 << 22;
/// `CRU_SOFTRST_CON17`: VOPB's axi/ahb/dclk resets (bits 2, 6, 8) and VOPL's (3, 7, 9).
const SOFTRST_VOPB: u16 = (1 << 2) | (1 << 6) | (1 << 8);
const SOFTRST_VOPL: u16 = (1 << 3) | (1 << 7) | (1 << 9);
/// `CRU_SOFTRST_CON16`: resetn_hdmi_ctrl (4) and resetn_hdcp_ctrl (5).
const CRU_SOFTRST_CON16: u64 = CRU_BASE + CRU_SOFTRST_CON0 + 16 * 4;
const SOFTRST_HDMI: u16 = (1 << 4) | (1 << 5);
/// `GRF_SOC_CON20`: bit 6 picks the VOP feeding HDMI (0 = VOPB).
const GRF_SOC_CON20: u64 = 0x6250;
const RK_MMU_DTE_ADDR: u64 = 0x00;
const RK_MMU_STATUS: u64 = 0x04;
const RK_MMU_COMMAND: u64 = 0x08;
const RK_MMU_CMD_DISABLE_PAGING: u32 = 1;
const RK_MMU_CMD_ENABLE_STALL: u32 = 2;
const RK_MMU_CMD_ZAP_CACHE: u32 = 3;
const RK_MMU_CMD_DISABLE_STALL: u32 = 4;

struct KernelMmio {
    base_va: u64,
}

impl KernelMmio {
    fn new(pa: u64) -> Self {
        Self { base_va: VA_MMIO_BASE + pa }
    }
}

impl Mmio for KernelMmio {
    fn r8(&self, off: u32) -> u8 {
        unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
    }
    fn r16(&self, off: u32) -> u16 {
        unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
    }
    fn r32(&self, off: u32) -> u32 {
        // SAFETY: `base_va + off` lies inside the RK3399 mapped Device-nGnRnE window.
        unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
    }
    fn w8(&self, off: u32, v: u8) {
        unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, off: u32, v: u16) {
        unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, off: u32, v: u32) {
        // SAFETY: as above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
    }
}

struct Dho900Board;

impl DisplayBoard for Dho900Board {
    fn set_gpio(&mut self, pin: Pin, high: bool) {
        let io = soc_mmio();
        let gpio = Gpio::new(io);
        gpio.set_output(SocPin { bank: pin.bank, index: pin.idx }, high);
    }

    fn set_pwm(&mut self, period_ns: u32, duty_ns: u32) {
        let io = soc_mmio();
        // Configure PWM0 channel 0 with fixed 1000-cycle period so brightness scales cleanly
        // regardless of the PMU PWM clock divider.
        let duty = if period_ns == 0 {
            0
        } else {
            ((u64::from(duty_ns.min(period_ns)) * 1000) / u64::from(period_ns)) as u32
        };
        let cfg = PWM_CONTINUOUS | PWM_DUTY_POSITIVE;
        io.write32(PWM_BASE + PWM_CTRL, cfg);
        io.write32(PWM_BASE + PWM_PERIOD, 1000);
        io.write32(PWM_BASE + PWM_DUTY, duty);
        if duty > 0 {
            io.write32(PWM_BASE + PWM_CTRL, cfg | PWM_ENABLE);
        }
    }

    /// VOPL (1) keeps the CPLL path `enable_display_clocks_and_power` set. VOPB (0) gets VPLL
    /// programmed in integer mode (slow mode while it relocks) and `dclk_vop0` divided from it.
    fn set_dclk(&mut self, vop: u8, hz: u64) -> u64 {
        if vop != VOPB_ID {
            return hz;
        }
        let Some(p) = rk3399_vpll_dclk(hz) else { return 0 };
        let io = soc_mmio();
        let (con0, con1, con2, con3) = (CRU_BASE + CRU_VPLL_CON0, CRU_BASE + CRU_VPLL_CON0 + 4, CRU_BASE + CRU_VPLL_CON0 + 8, CRU_BASE + CRU_VPLL_CON0 + 12);
        io.write32(con3, hiword(PLL_CON3_WORK_MODE_MASK, 0));
        io.write32(con3, hiword(PLL_CON3_PWRDOWN, PLL_CON3_PWRDOWN));
        io.write32(con3, hiword(PLL_CON3_DSMPD, PLL_CON3_DSMPD));
        io.write32(con0, hiword(PLL_CON0_FBDIV_MASK, p.fbdiv));
        let c1 = u16::from(p.postdiv2) << 12 | u16::from(p.postdiv1) << 8 | u16::from(p.refdiv);
        io.write32(con1, hiword(PLL_CON1_MASK, c1));
        io.write32(con2, io.read32(con2) & !PLL_CON2_FRAC_MASK);
        io.write32(con3, hiword(PLL_CON3_PWRDOWN, 0));
        timer::delay_us(1);
        if poll_until(&io, 1_000, || io.read32(con2) & PLL_CON2_LOCK != 0).is_err() {
            kprintln!("[hdmi] VPLL did not lock for {} Hz", hz);
            return 0;
        }
        io.write32(con3, hiword(PLL_CON3_WORK_MODE_MASK, 0x0100));
        io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 4 * u64::from(CRU_CLKSEL_DCLK_VOP0), hiword(0x0bff, p.div - 1));
        kprintln!("[hdmi] VPLL locked: {} Hz for {} Hz (fbdiv {} refdiv {} postdiv {}x{} div {})", p.hz, hz, p.fbdiv, p.refdiv, p.postdiv1, p.postdiv2, p.div);
        p.hz
    }
}

/// Powers up power domains `pd` and takes `idle` out of bus idle (serialized with every other
/// PMU change, bounded waits). A domain that did not come up is logged; `hdmi_reachable` and the
/// VOP checks keep its registers untouched.
fn power_up_and_unidle(pd: u32, idle: u32) {
    if !pmu_power_up_and_unidle(pd, idle) {
        kprintln!("[disp] PMU: domains {:#x} / bus idle {:#x} did not come up", pd, idle);
    }
}

/// Both VOPs' bus clocks off whatever the loader left them on and onto GPLL. Call with the VOPs
/// held in reset.
fn set_vop_bus_clocks() {
    let io = soc_mmio();
    let gpll = Cru::new(io).pll_status(PllId::Gpll);
    let con = |n: u64| CRU_BASE + CRU_CLKSEL_CON0 + 4 * n;
    let before = CRU_CLKSEL_VOP_BUS.map(|n| io.read32(con(n)));
    match vop::vop_bus_clock_writes(gpll.hz).filter(|_| gpll.locked) {
        Some(writes) => {
            for n in CRU_CLKSEL_VOP_BUS {
                for (mask, value) in writes {
                    io.write32(con(n), hiword(mask, value));
                    timer::delay_us(1);
                }
            }
        }
        None => kprintln!("[disp] GPLL at {} Hz (locked {}): VOP bus clocks left alone", gpll.hz, gpll.locked),
    }
    let after = CRU_CLKSEL_VOP_BUS.map(|n| io.read32(con(n)));
    kprintln!("[disp] VOP bus clocks: CON47={:#x}->{:#x} CON48={:#x}->{:#x} (GPLL {} Hz)", before[0], after[0], before[1], after[1], gpll.hz);
}

fn enable_display_clocks_and_power() {
    let io = soc_mmio();
    power_up_and_unidle(PD_VIO_VO, IDLE_VIO_VOPB_VOPL);

    // PMUCRU: ungate pclk_gpio1 (CON1 bit 4) and pclk_rkpwm_pmu (CON1 bit 10).
    io.write32(PMUCRU_BASE + PMUCRU_CLKGATE_CON0 + 4, hiword((1 << 4) | (1 << 10), 0));

    // CRU: ungate VOPL (CON10 bits 0..15 including dclk_vop1_div/dclk_vop1 at bits 12..14;
    // CON28 bits 0..7), VOPB and HDMI (CON11: clk_hdmi_sfr bit 0, clk_hdmi_cec bit 1,
    // aclk/hclk/pclk_hdcp_pre bits 3..5), MIPI-DSI0 D-PHY (CON21 bits 0..3) and the VIO/HDCP
    // APB/AHB clocks (CON29: pclk_hdmi_ctrl bit 6, the PD_HDCP NoC/AHB/APB clocks bits 3..11,
    // pclk_vio_grf bit 12).
    for (reg, mask) in [
        (10, 0xffff),
        (11, 0xffff),
        (21, 0x000f),
        (28, 0x00ff),
        (29, 0x1fff),
    ] {
        io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * reg, hiword(mask, 0));
    }
    // PD_HDCP (the DW-HDMI's domain) once its clocks run: an HDMI register access in a
    // powered-down or idle domain would stall the bus.
    power_up_and_unidle(PD_HDCP, IDLE_HDCP);

    // Pulse both VOPs' axi/ahb/dclk resets (CON17) cleanly so any prior Linux DRM/IOMMU
    // scanout is quiesced before touching a VOP or its IOMMU, then deassert DSI0 apb reset
    // (CON15 bit 11) and the HDMI and HDCP controllers' resets (CON16 bits 4, 5). VOPB is
    // first programmed only when an HDMI sink attaches.
    let vop_rst = SOFTRST_VOPL | SOFTRST_VOPB;
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 17 * 4, hiword(vop_rst, vop_rst));
    timer::delay_us(20);
    set_vop_bus_clocks();
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 15 * 4, hiword(1 << 11, 0));
    io.write32(CRU_SOFTRST_CON16, hiword(SOFTRST_HDMI, 0));
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 17 * 4, hiword(vop_rst, 0));
    timer::delay_us(20);

    // Pinmux: GPIO1_C2 (BACKLIGHT_EN) & GPIO1_C4 (PANEL_RESET) -> GPIO (func 0) in PMUGRF_GPIO1C_IOMUX (0x18).
    let gpio1c_iomux = PMUGRF_BASE + PMUGRF_GPIO0A_IOMUX + 0x10 + 2 * 4;
    io.write32(gpio1c_iomux, hiword((0b11 << 4) | (0b11 << 8), 0));
    // GPIO4_C2 -> PWM0 (func 1), pull none, matching `pwm0-pin`.
    let grf = Grf::new(io);
    let _ = grf.set_iomux(4, 18, PinFunc(1));
    let _ = grf.set_pull(4, 18, Pull::None);
    // GPIO4_C0/C1 -> the DW-HDMI DDC master's SCL/SDA (func 3) for the EDID. Each write's hiword
    // mask covers only that pin's two bits, so GPIO4_C2's PWM0 function above stays.
    for pin in DDC_PINS {
        let _ = grf.set_iomux(pin.bank, pin.idx, PinFunc(DDC_IOMUX_FUNC));
    }

    // Set dclk_vopl (CRU_CLKSEL_CON50) to CPLL (src=1, 68 MHz on this board) / 1 (div=0) = 68.00 MHz exact!
    let con50_before = io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 50 * 4);
    let cpll0 = io.read32(CRU_BASE + 0x60);
    let gpll0 = io.read32(CRU_BASE + 0x80);
    let vpll0 = io.read32(CRU_BASE + 0xC0);
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 50 * 4, hiword(0x8bff, 1 << 8));
    let con50_after = io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 50 * 4);
    let g10 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 10 * 4);
    let g11 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 11 * 4);
    let g28 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 28 * 4);
    let g29 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 29 * 4);
    let grf20 = io.read32(GRF_BASE + GRF_SOC_CON20);
    let grf22 = io.read32(GRF_BASE + 0x6258);
    kprintln!(
        "[disp] CON50={:#x}->{:#x} plls=({:#x},{:#x},{:#x}) g10={:#x} g11={:#x} g28={:#x} g29={:#x} grf20={:#x} grf22={:#x}",
        con50_before, con50_after, cpll0, gpll0, vpll0, g10, g11, g28, g29, grf20, grf22
    );
}

/// A VOP's IOMMU out of the way (paging off), so the VOP scans physical addresses.
fn bypass_vop_iommu(base: u64, name: &str) {
    let io = soc_mmio();
    let st0 = io.read32(base + RK_MMU_STATUS);
    if st0 & 1 != 0 {
        io.write32(base + RK_MMU_COMMAND, RK_MMU_CMD_ENABLE_STALL);
        let _ = poll_until(&io, 10_000, || io.read32(base + RK_MMU_STATUS) & (1 << 2) != 0);
        io.write32(base + RK_MMU_COMMAND, RK_MMU_CMD_DISABLE_PAGING);
        io.write32(base + RK_MMU_COMMAND, RK_MMU_CMD_ZAP_CACHE);
        io.write32(base + RK_MMU_COMMAND, RK_MMU_CMD_DISABLE_STALL);
    }
    let st1 = io.read32(base + RK_MMU_STATUS);
    kprintln!("[disp] {} IOMMU status {:#x} -> {:#x}", name, st0, st1);
}

/// SPI 118 (INTID 150), level high, of `vop@ff900000` in the board's device tree. VOPB's IOMMU
/// shares it, and leaves its interrupts masked while it is bypassed.
pub(super) static HDMI_LINE: DeviceLine = DeviceLine::new("vopb", "ff900000", 118, vopb_irq);
const FRAME_START: u32 = vop::bits::INTR_FS | vop::bits::INTR_FS_NEW;

/// The status stays for the worker, whose swapchain takes its flips from it, so the line goes
/// low by the enables: all of them, as the fault bits are read from the raw status too.
#[cfg_attr(relax, makepad::irq_context)]
fn vopb_irq(_: Generation) -> Progress {
    let vopb = KernelMmio::new(VOPB_BASE);
    let raised = vopb.r32(vop::reg::INTR_STATUS0) & 0xffff != 0;
    vopb.w32(vop::reg::INTR_EN0, hiword(0xffff, 0));
    vopb.r32(vop::reg::INTR_EN0);
    HDMI_LINE.fire();
    if raised { Progress::Useful(1) } else { Progress::Empty }
}

/// Sleeps until VOPB starts a frame, `timeout_ns` at most. False if one had started already.
fn sleep_until_frame_start(timeout_ns: u64) -> bool {
    let vopb = KernelMmio::new(VOPB_BASE);
    HDMI_LINE.park(timeout_ns, || {
        vopb.w32(vop::reg::INTR_EN0, hiword(FRAME_START as u16, FRAME_START as u16));
        // SAFETY: a barrier; the read-back completes the write at VOPB.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        vopb.r32(vop::reg::INTR_EN0);
    }, || vopb.r32(vop::reg::INTR_RAW_STATUS0) & FRAME_START != 0)
}

/// VOPL's, SPI 119 (INTID 151), level high: `vop@ff8f0000`, whose bypassed IOMMU shares it. The
/// guest flips the panel and sleeps on its frame starts through the PAL.
pub(super) static VOPL_LINE: DeviceLine = DeviceLine::new("vopl", "ff8f0000", 119, vopl_irq);

/// As `vopb_irq`: the guest's swapchain takes its flips from the raw status.
#[cfg_attr(relax, makepad::irq_context)]
fn vopl_irq(_: Generation) -> Progress {
    let vopl = KernelMmio::new(VOPL_BASE);
    let raised = vopl.r32(vop::reg::INTR_STATUS0) & 0xffff != 0;
    vopl.w32(vop::reg::INTR_EN0, hiword(0xffff, 0));
    vopl.r32(vop::reg::INTR_EN0);
    VOPL_LINE.fire();
    if raised { Progress::Useful(1) } else { Progress::Empty }
}

/// Lets the panel's next frame start raise its line, one that waits at once.
pub(super) fn arm_panel_frame_start() {
    let vopl = KernelMmio::new(VOPL_BASE);
    vopl.w32(vop::reg::INTR_EN0, hiword(FRAME_START as u16, FRAME_START as u16));
    // SAFETY: a barrier; the read-back completes the write at VOPL.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    vopl.r32(vop::reg::INTR_EN0);
}

pub(super) fn panel_frame_started() -> bool {
    KernelMmio::new(VOPL_BASE).r32(vop::reg::INTR_RAW_STATUS0) & FRAME_START != 0
}

/// The HDMI transmitter's, SPI 23 (INTID 55), level high: `hdmi@ff940000`. Only a hot-plug change
/// raises it (`Hdmi::init_irqs`).
pub(super) static HPD_LINE: DeviceLine = DeviceLine::new("hdmi-hpd", "ff940000", 23, hpd_irq);
/// `hdmi_worker`'s thread, 0 before it runs.
static HDMI_THREAD: AtomicU64 = AtomicU64::new(0);

/// The change stays for the worker, muted until it sleeps again. The worker sleeps on a word of
/// the guest's, which the kernel does not write: the kick keeps for a sleep not begun yet.
#[cfg_attr(relax, makepad::irq_context)]
fn hpd_irq(_: Generation) -> Progress {
    let hdmi = Hdmi::new(KernelMmio::new(HDMI_BASE));
    let changed = hdmi.hotplug_pending();
    hdmi.mute_irqs(true);
    let _ = hdmi.rd(reg::IH_MUTE);
    HPD_LINE.fire();
    sched_arm64::thread_kick(HDMI_THREAD.load(Ordering::Acquire));
    if changed { Progress::Useful(1) } else { Progress::Empty }
}

// --- what a handoff must not overwrite ------------------------------------------------------------
//
// The VOPs scan on through a kexec, so the screen keeps its picture until the next kernel has its
// own. They only read, but an image copied over what they show is on screen as noise, and one
// copied over the translation tables of an IOMMU sends them anywhere.

/// This kernel has begun to set the VOPs up.
static DISPLAY_OWNED: KMutex<bool, { rank::KMUTEX_HW_BUS }> = KMutex::new(false);
/// Head 1's buffers, for as long as the kernel runs.
static HDMI_FB_PA: [AtomicU64; HDMI_BUFFERS] = [const { AtomicU64::new(0) }; HDMI_BUFFERS];
/// The panel's and head 1's buffers, two windows of each VOP, and each IOMMU's directory.
pub(super) const SCANOUT_REGIONS: usize = 1 + HDMI_BUFFERS + 2 * 3;
const NO_REGION: DtbMemRegion = DtbMemRegion { base: 0, size: 0 };

/// What a window scans: `stride_words` 32-bit words a line (`WIN*_VIR`) and the size register's
/// height. Nothing while it is off.
const fn window_region(on: bool, mst: u32, stride_words: u32, size: u32) -> DtbMemRegion {
    if !on { return NO_REGION; }
    let lines = (size >> 16 & 0x1fff) as u64 + 1;
    DtbMemRegion { base: mst as u64, size: (stride_words & 0xffff) as u64 * 4 * lines }
}

const _: () = {
    // The panel's 1024x600 picture at 0x1000_0000, and the last line of a 1080p one.
    let panel = window_region(true, 0x1000_0000, 1024, 599 << 16 | 1023);
    assert!(panel.base == 0x1000_0000 && panel.size == 1024 * 600 * 4);
    let hdmi = window_region(true, 0x2000_0000, 1920, 1079 << 16 | 1919);
    assert!(hdmi.base + hdmi.size == 0x2000_0000 + 1920 * 1080 * 4);
    assert!(window_region(false, 0x1000_0000, 1024, 599 << 16 | 1023).size == 0);
};

/// The registers of both VOPs and their IOMMUs answer: domains and buses up, everything
/// `enable_display_clocks_and_power` ungates for them still ungated, out of reset.
fn vops_reachable() -> bool {
    let io = soc_mmio();
    io.read32(PMU_BASE + PMU_PWRDN_ST) & PD_VIO_VO == 0
        && bus_idle(&io) & IDLE_VIO_VOPB_VOPL == 0
        && clkgate(10) & 0xffff == 0
        && clkgate(28) & 0x00ff == 0
        && io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 17 * 4) & u32::from(SOFTRST_VOPL | SOFTRST_VOPB) == 0
}

/// The memory the VOPs may be reading, which no kexec destination may touch: every buffer this
/// kernel gave them, and what their registers name, whoever set those. A display this kernel has
/// not begun to set up still shows the last one's buffers, at addresses nobody vouches for: it
/// is stopped, by holding the VOPs in the reset the next kernel starts with anyway.
pub(super) fn scanout_for_handoff() -> [DtbMemRegion; SCANOUT_REGIONS] {
    let mut regions = [NO_REGION; SCANOUT_REGIONS];
    {
        let owned = DISPLAY_OWNED.lock();
        if !*owned {
            let vop_rst = SOFTRST_VOPL | SOFTRST_VOPB;
            soc_mmio().write32(CRU_BASE + CRU_SOFTRST_CON0 + 17 * 4, hiword(vop_rst, vop_rst));
            timer::delay_us(20);
            return regions;
        }
    }
    let mut slots = regions.iter_mut();
    let mut add = |region| if let Some(slot) = slots.next() { *slot = region };
    let whole = |pa: u64, order: usize| if pa == 0 { NO_REGION } else { DtbMemRegion { base: pa, size: 4096 << order } };
    add(whole(FB_PA.load(Ordering::Acquire), FB_ALLOC_ORDER));
    for pa in &HDMI_FB_PA {
        add(whole(pa.load(Ordering::Acquire), HDMI_FB_ALLOC_ORDER));
    }
    if vops_reachable() {
        for (base, iommu) in [(VOPL_BASE, VOPL_IOMMU_BASE), (VOPB_BASE, VOPB_IOMMU_BASE)] {
            use vop::{bits::WIN_EN, reg};
            let m = KernelMmio::new(base);
            add(window_region(m.r32(reg::WIN0_CTRL0) & WIN_EN != 0, m.r32(reg::WIN0_YRGB_MST), m.r32(reg::WIN0_VIR), m.r32(reg::WIN0_ACT_INFO)));
            add(window_region(m.r32(reg::WIN2_CTRL0) & WIN_EN != 0, m.r32(reg::WIN2_MST0), m.r32(reg::WIN2_VIR0_1), m.r32(reg::WIN2_DSP_INFO0)));
            let io = soc_mmio();
            let paging = io.read32(iommu + RK_MMU_STATUS) & 1 != 0;
            add(if paging { DtbMemRegion { base: u64::from(io.read32(iommu + RK_MMU_DTE_ADDR)), size: 4096 } } else { NO_REGION });
        }
    }
    regions
}

static FB_PA: AtomicU64 = AtomicU64::new(0);
static FB_VA: AtomicU64 = AtomicU64::new(0);
static DISP_READY: AtomicBool = AtomicBool::new(false);
static LAST_FRAME_NS: AtomicU64 = AtomicU64::new(0);
static FRAME_PHASE: AtomicU64 = AtomicU64::new(0);
static BOOT_EPOCH: AtomicU64 = AtomicU64::new(0);
static BOOT_MS: AtomicU64 = AtomicU64::new(0);
static CPU_TEMP_C: AtomicU64 = AtomicU64::new(0);

pub fn fb_info() -> (makepad_os_core::abi::FramebufferInfo, u64) {
    let va = FB_VA.load(Ordering::Acquire);
    let pa = FB_PA.load(Ordering::Acquire);
    if va == 0 || pa == 0 {
        return (makepad_os_core::abi::FramebufferInfo::default(), 0);
    }
    (
        makepad_os_core::abi::FramebufferInfo {
            present: 1,
            format: makepad_os_core::abi::PixelFormat::Bgrx8888 as u32,
            phys_base: pa,
            size: DISPLAY_BYTES as u64,
            width: WIDTH as u32,
            height: HEIGHT as u32,
            stride_pixels: WIDTH as u32,
            bpp: 32,
        },
        va,
    )
}

// 256-entry fixed-point sine LUT in [-1024, 1024] for clean no_std oscilloscope rendering.
fn sin_q10(idx: u32) -> i32 {
    const Q: [i16; 65] = [
        0, 25, 50, 75, 100, 125, 150, 175, 200, 224, 249, 273, 297, 321, 344, 368,
        391, 414, 437, 460, 482, 504, 526, 547, 568, 589, 609, 629, 649, 668, 687, 705,
        724, 741, 758, 775, 791, 807, 822, 837, 851, 865, 878, 891, 903, 915, 926, 936,
        946, 955, 964, 972, 979, 986, 992, 998, 1003, 1008, 1012, 1015, 1018, 1020, 1022, 1023, 1024,
    ];
    let i = (idx & 255) as usize;
    match i >> 6 {
        0 => Q[i] as i32,
        1 => Q[128 - i] as i32,
        2 => -(Q[i - 128] as i32),
        _ => -(Q[256 - i] as i32),
    }
}

fn fb_slice_mut() -> Option<&'static mut [u32]> {
    let va = FB_VA.load(Ordering::Acquire);
    if va == 0 {
        return None;
    }
    // SAFETY: `FB_VA` points to our exclusive Normal-NC 1024x600 XRGB8888 DMA framebuffer.
    Some(unsafe { core::slice::from_raw_parts_mut(va as *mut u32, WIDTH * HEIGHT) })
}

fn put_px(fb: &mut [u32], x: usize, y: usize, color: u32) {
    if x < WIDTH && y < HEIGHT {
        fb[y * WIDTH + x] = color;
    }
}

fn fill_rect(fb: &mut [u32], x0: usize, y0: usize, w: usize, h: usize, color: u32) {
    let x1 = (x0 + w).min(WIDTH);
    let y1 = (y0 + h).min(HEIGHT);
    for y in y0..y1 {
        let row = y * WIDTH;
        for x in x0..x1 {
            fb[row + x] = color;
        }
    }
}

fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x1C],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        _ => [0x00; 7],
    }
}

fn draw_text(fb: &mut [u32], mut x: usize, y: usize, scale: usize, color: u32, s: &str) {
    for b in s.bytes() {
        let rows = glyph_5x7(b);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    fill_rect(fb, x + rx * scale, y + ry * scale, scale, scale, color);
                }
            }
        }
        x += 6 * scale;
    }
}

const GRID_X0: usize = 24;
const GRID_Y0: usize = 56;
const GRID_W: usize = 976;
const GRID_H: usize = 480;

fn draw_static_chrome(fb: &mut [u32], st: &super::dho900_hw::ScopeUiState) {
    use alloc::format;
    let epoch = BOOT_EPOCH.load(Ordering::Relaxed);
    let boot_ms = BOOT_MS.load(Ordering::Relaxed);
    let temp_c = CPU_TEMP_C.load(Ordering::Relaxed);

    // Top bar.
    fill_rect(fb, 0, 0, WIDTH, 44, 0x0013_1B29);
    fill_rect(fb, 0, 44, WIDTH, 2, 0x0026_3852);
    // MakepadOS badge.
    fill_rect(fb, 12, 8, 126, 28, 0x001E_6BFF);
    draw_text(fb, 20, 15, 2, 0x00FF_FFFF, "MAKEPADOS");
    // RUN / STOP indicator pill.
    let (run_bg, run_fg, run_txt) = if st.running {
        (0x0018_6E3B, 0x0090_FFB8, "RUN")
    } else {
        (0x008A_1C24, 0x00FF_B0B8, "STOP")
    };
    fill_rect(fb, 146, 8, 66, 28, run_bg);
    draw_text(fb, 156, 15, 2, run_fg, run_txt);

    // Live hardware status strip.
    let fpga_tag = if st.live_acq {
        format!("CH1 LIVE VPP {}MV", st.ch1_vpp_mv)
    } else if st.fpga_ver != 0 {
        format!("FPGA OK")
    } else {
        format!("FPGA --")
    };
    let gpu_tag = if st.gpu_id != 0 { "T860" } else { "GPU-" };
    let ts_tag = if st.touch_chip != 0 { "TS" } else { "--" };
    let mcu_tag = if st.mcu_ver != 0 { "MCU" } else { "---" };
    let ev = st.event_str();
    let info = if !ev.is_empty() {
        format!("E{} {}C {} {} {} {} {}", epoch, temp_c, fpga_tag, gpu_tag, ts_tag, mcu_tag, ev)
    } else {
        format!("E{} {}MS {}C {} {} {} {}", epoch, boot_ms, temp_c, fpga_tag, gpu_tag, ts_tag, mcu_tag)
    };
    draw_text(fb, 224, 15, 2, 0x00D8_E6FF, &info);

    // Bottom channel badges (tap or press CH1-CH4 key to toggle).
    fill_rect(fb, 0, 548, WIDTH, 52, 0x0011_1824);
    fill_rect(fb, 0, 546, WIDTH, 2, 0x0026_3852);
    let badges = [
        (24, 0x00F5_D033, "CH1  1.00V"),
        (268, 0x0033_D9FF, "CH2  1.00V"),
        (512, 0x00FF_4DB8, "CH3  500MV"),
        (756, 0x004D_94FF, "CH4  500MV"),
    ];
    for (i, (x, col, label)) in badges.into_iter().enumerate() {
        let on = st.ch_enabled[i];
        let bg = if on { 0x001A_2436 } else { 0x000E_131C };
        let fg = if on { col } else { 0x0048_5466 };
        fill_rect(fb, x, 556, 224, 34, bg);
        fill_rect(fb, x, 556, 8, 34, fg);
        draw_text(fb, x + 20, 566, 2, fg, label);
    }
}

fn draw_grid_and_traces(fb: &mut [u32], phase: u32, st: &super::dho900_hw::ScopeUiState) {
    // Clear waveform area.
    fill_rect(fb, GRID_X0, GRID_Y0, GRID_W, GRID_H, 0x0007_0C14);
    // Outer graticule border.
    let border = 0x002D_405C;
    fill_rect(fb, GRID_X0, GRID_Y0, GRID_W, 1, border);
    fill_rect(fb, GRID_X0, GRID_Y0 + GRID_H - 1, GRID_W, 1, border);
    fill_rect(fb, GRID_X0, GRID_Y0, 1, GRID_H, border);
    fill_rect(fb, GRID_X0 + GRID_W - 1, GRID_Y0, 1, GRID_H, border);

    // 10x8 dotted divisions.
    let grid_dot = 0x0024_344A;
    for d in 1..10 {
        let x = GRID_X0 + d * GRID_W / 10;
        for y in (GRID_Y0..GRID_Y0 + GRID_H).step_by(6) {
            put_px(fb, x, y, grid_dot);
        }
    }
    for d in 1..8 {
        let y = GRID_Y0 + d * GRID_H / 8;
        for x in (GRID_X0..GRID_X0 + GRID_W).step_by(6) {
            put_px(fb, x, y, grid_dot);
        }
    }
    // Center crosshairs.
    let cx = GRID_X0 + GRID_W / 2;
    let cy = GRID_Y0 + GRID_H / 2;
    for x in GRID_X0..GRID_X0 + GRID_W {
        put_px(fb, x, cy, 0x0034_4966);
    }
    for y in GRID_Y0..GRID_Y0 + GRID_H {
        put_px(fb, cx, y, 0x0034_4966);
    }

    // Trigger level line.
    let trig_py = (cy as i32 + st.trig_y).clamp(GRID_Y0 as i32 + 4, (GRID_Y0 + GRID_H - 5) as i32) as usize;
    for x in (GRID_X0..GRID_X0 + GRID_W).step_by(8) {
        fill_rect(fb, x, trig_py, 4, 1, 0x00FF_9922);
    }
    fill_rect(fb, GRID_X0 - 10, trig_py.saturating_sub(4), 10, 9, 0x00FF_9922);

    // Plot REAL live XDMA C2H CH1 ADC waveform when acquisition is live (with auto-centered baseline!),
    // plus CH2..CH4 reference traces (or all 4 demo traces if FPGA acquisition is offline).
    let mut real_ch1 = [32768u16; 1024];
    let (real_n, _cap_seq) = super::dho900_hw::copy_live_ch1(&mut real_ch1);
    let amp_num = st.vert_scale.clamp(1, 6);
    let freq_mul = st.horiz_step.clamp(1, 8) as u32;
    let mut prev = [0i32; 4];
    for dx in 0..GRID_W {
        let x = GRID_X0 + dx;
        let y1 = if real_n >= 16 {
            let idx = dx * real_n / GRID_W;
            let s = i32::from(real_ch1[idx]) - 32768;
            // 7500 counts per div, 60 px per div -> scale cleanly with vert_scale!
            (cy as i32) - (s * 60 * amp_num) / (7500 * 3)
        } else {
            let a1 = ((dx as u32) * freq_mul / 3).wrapping_add(phase);
            (GRID_Y0 as i32 + 100) + (sin_q10(a1) * 20 * amp_num) / 1024
        };
        let a2 = ((dx as u32) * freq_mul / 2).wrapping_sub(phase * 2);
        let y2 = (GRID_Y0 as i32 + 210) + ((sin_q10(a2) * 15 + sin_q10(a2 * 3) * 5) * amp_num) / 1024;
        let sq_amp = 12 * amp_num;
        let sq = if ((dx as u32 * freq_mul / 2).wrapping_add(phase * 2) & 63) < 32 { -sq_amp } else { sq_amp };
        let y3 = (GRID_Y0 as i32 + 325) + sq;
        let a4 = ((dx as u32) * freq_mul).wrapping_add(phase);
        let y4 = (GRID_Y0 as i32 + 425) + (sin_q10(a4) * 13 * amp_num) / 1024;
        let ys = [y1, y2, y3, y4];
        let cols = [0x00FF_DF40, 0x0033_E6FF, 0x00FF_52C1, 0x0052_9BFF];
        for ch in 0..4 {
            if !st.ch_enabled[ch] {
                continue;
            }
            if real_n >= 16 && ch > 0 {
                // When real CH1 FPGA capture is active, keep screen focused on live CH1!
                continue;
            }
            let y = ys[ch].clamp(GRID_Y0 as i32 + 2, (GRID_Y0 + GRID_H - 3) as i32);
            if dx > 0 {
                let lo = y.min(prev[ch]);
                let hi = y.max(prev[ch]);
                for py in lo..=hi {
                    put_px(fb, x, py as usize, cols[ch]);
                    put_px(fb, x, (py + 1) as usize, cols[ch]);
                }
            }
            prev[ch] = y;
        }
    }

    // Live touchscreen reticle if finger is down.
    if st.touch_active {
        let tx = usize::from(st.touch_x).clamp(GRID_X0 + 16, GRID_X0 + GRID_W - 17);
        let ty = usize::from(st.touch_y).clamp(GRID_Y0 + 16, GRID_Y0 + GRID_H - 17);
        fill_rect(fb, tx.saturating_sub(14), ty, 29, 2, 0x00FF_FFFF);
        fill_rect(fb, tx, ty.saturating_sub(14), 2, 29, 0x00FF_FFFF);
    }

    // SAFETY: drain Normal-NC stores to DRAM for VOP DMA scanout.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

static KERNEL_DRAW: KMutex<bool, { rank::KMUTEX_HW_BUS }> = KMutex::new(true);

static USER_OWNS_FB: AtomicBool = AtomicBool::new(false);
/// The boot splash bar's permille on screen, held while the boot and loader threads draw the
/// splash: their pixels never interleave and the bar never moves back.
static SPLASH_SHOWN: KMutex<u16, { rank::KMUTEX_HW_BUS }> = KMutex::new(0);

pub fn release_to_userspace() {
    *KERNEL_DRAW.lock() = false;
    USER_OWNS_FB.store(true, Ordering::Release);
}

pub fn refresh_chrome() {
    let owner = KERNEL_DRAW.lock();
    if !*owner { return; }
    if !DISP_READY.load(Ordering::Acquire) {
        return;
    }
    let Some(st) = super::dho900_hw::snapshot_ui_state() else { return };
    if let Some(fb) = fb_slice_mut() {
        draw_static_chrome(fb, &st);
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }
}

/// Allocate the early framebuffer and bind VOPL to the boot splash. Call this before spawning `makepad-dso` so `pal.fb` is immediately valid and VOPL
/// stops scanning any prior kernel's framebuffer before `panel_on()` completes in parallel.
pub fn init_fb_early(epoch: u64, boot_ms: u64, cpu_mc: Option<i32>) -> bool {
    *DISPLAY_OWNED.lock() = true;
    enable_display_clocks_and_power();
    bypass_vop_iommu(VOPL_IOMMU_BASE, "VOPL");

    let Some(pa) = mm_heap::alloc_frames_below(FB_ALLOC_ORDER, 1 << 32) else {
        kprintln!("[disp] failed to allocate 4 MiB DMA32 framebuffer");
        return false;
    };
    let Ok(va) = mmu::map_dma_nc(pa, (1u64 << FB_ALLOC_ORDER) * 4096) else {
        mm_heap::free_frames(pa, FB_ALLOC_ORDER);
        kprintln!("[disp] failed to map Normal-NC framebuffer");
        return false;
    };
    // SAFETY: the boot framebuffer is page-aligned. The page following the last visible
    // pixel belongs to the allocation, is disjoint from fb_slice_mut, and is unpublished.
    unsafe { ((va + FB_BYTES as u64) as *mut HdmiMailbox).write(HdmiMailbox::new()) };
    BOOT_EPOCH.store(epoch, Ordering::Relaxed);
    BOOT_MS.store(boot_ms, Ordering::Relaxed);
    CPU_TEMP_C.store((cpu_mc.unwrap_or(0) / 1000) as u64, Ordering::Relaxed);
    {
        let mut shown = SPLASH_SHOWN.lock();
        FB_PA.store(pa, Ordering::Release);
        FB_VA.store(va, Ordering::Release);
        if let Some(fb) = fb_slice_mut() {
            let (info, _) = fb_info();
            use makepad_os_core::boot_splash;
            // Keep the first scanout at the same brightness as frame zero of the JIT animation.
            if boot_splash::draw_sky(fb, &info) {
                boot_splash::reveal_logo(fb, &info, boot_splash::logo_brightness(0));
                boot_splash::update_bar(fb, &info, 60, "Starting MakepadOS", false);
            }
            // SAFETY: drain Normal-NC stores before VOPL starts scanning this buffer.
            unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
            *shown = 60;
            super::boot_prof::splash(60);
        }
    }

    // Head 0: VOPL on the panel timing, scanning this buffer; the dual-head state keeps the
    // layout for the HDMI head that may join it.
    let mut dual = Rk3399DualDisplay::new(Vop::new(KernelMmio::new(VOPL_BASE)), Vop::new(KernelMmio::new(VOPB_BASE)), Hdmi::new(KernelMmio::new(HDMI_BASE)), &RK3399_TMDS_PHY);
    let fb_desc = Framebuffer::packed(pa as u32, WIDTH as u32, HEIGHT as u32);
    if let Err(e) = dual.start_lcd(&fb_desc) {
        kprintln!("[disp] VOPL start failed: {:?}", e);
        return false;
    }
    *DUAL.lock() = Some(dual);
    true
}

/// Used by the boot loader before spawning the resident JIT, or after a failed load. The bar
/// stays where it is if it is past `permille` already.
pub fn update_boot_splash(permille: u16, status: &str, is_error: bool) {
    let mut shown = SPLASH_SHOWN.lock();
    let (info, _) = fb_info();
    if info.present == 0 {
        return;
    }
    let Some(fb) = fb_slice_mut() else { return };
    let permille = permille.max(*shown);
    makepad_os_core::boot_splash::update_bar(fb, &info, permille, status, is_error);
    // SAFETY: drain Normal-NC stores to DRAM for VOPL scanout.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    *shown = permille;
    super::boot_prof::splash(permille);
}

/// Draws the strike-mode notice below the progress line under `SPLASH_SHOWN` so concurrent boot
/// progress updates never create an aliasing mutable slice over the framebuffer.
pub fn draw_safe_mode_notice(strikes: u8) {
    use makepad_os_core::{
        abi::PixelFormat,
        boot_splash::{pack_pixel, SplashLayout},
        font8x16::{glyph, GLYPH_HEIGHT, GLYPH_WIDTH},
    };
    let _shown = SPLASH_SHOWN.lock();
    let (info, _) = fb_info();
    let Some(layout) = SplashLayout::compute(info.width, info.height) else { return };
    let Some(fb) = fb_slice_mut() else { return };
    let msg = alloc::format!("Strike {strikes}/3 - turn off again to revert to Stock Rigol");
    let width = msg.chars().count() * GLYPH_WIDTH;
    let y = (layout.text_y + layout.text_h + 8) as usize;
    if width > info.width as usize || y + GLYPH_HEIGHT > info.height as usize {
        return;
    }
    let x = (info.width as usize - width) / 2;
    let amber = pack_pixel(PixelFormat::from_u32(info.format), [0xff, 0xbf, 0x40]);
    for (i, ch) in msg.chars().enumerate() {
        let bitmap = glyph(ch as u8);
        for (row, bits) in bitmap.iter().enumerate() {
            let at = (y + row) * info.stride_pixels as usize + x + i * GLYPH_WIDTH;
            for col in 0..GLYPH_WIDTH {
                if bits & (0x80 >> col) != 0 {
                    fb[at + col] = amber;
                }
            }
        }
    }
    // SAFETY: publish Normal-NC pixel writes to scanout under `SPLASH_SHOWN`.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

static DUAL: KMutex<Option<Rk3399DualDisplay<KernelMmio>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
/// Persistent board preferences, separate from the live display protocol. The running system
/// writes them.
const HDMI_MODE_KEY: &[u8] = b"/cache/dho900_hdmi_mode";
const PANEL_KEY: &[u8] = b"/cache/dho900_panel";

fn clkgate(reg: u64) -> u32 {
    soc_mmio().read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * reg)
}

/// The power, clocks and bus-idle state the HDMI controller's registers need: PD_VIO, PD_VO and
/// PD_HDCP powered; VIO/VOPB/VOPL/HDCP out of bus idle; `clk_hdmi_sfr` and the HDCP pre-clocks
/// (CLKGATE_CON11 bits 0, 3..5), `pclk_hdmi_ctrl` and `pclk_vio_grf` (CLKGATE_CON29 bits 6,
/// 12) ungated; the HDMI and HDCP controllers out of reset (SOFTRST_CON16 bits 4, 5). An access
/// to an unclocked or unpowered block would stall the bus, so none is made until then.
fn hdmi_reachable() -> bool {
    let io = soc_mmio();
    let powered = io.read32(PMU_BASE + PMU_PWRDN_ST) & (PD_VIO_VO | PD_HDCP) == 0;
    let idle = bus_idle(&io) & (IDLE_VIO_VOPB_VOPL | IDLE_HDCP) != 0;
    let gated = clkgate(11) & 0x0039 != 0 || clkgate(29) & ((1 << 6) | (1 << 12)) != 0;
    let reset = io.read32(CRU_SOFTRST_CON16) & u32::from(SOFTRST_HDMI) != 0;
    powered && !idle && !gated && !reset
}

/// Logs the HDMI path's power, clock, reset and routing state, once, before its first access.
fn log_hdmi_clocks() {
    let io = soc_mmio();
    kprintln!(
        "[hdmi] pwrdn_st={:#x} idle_st={:#x} idle_ack={:#x} g11={:#x} g29={:#x} srst16={:#x} srst17={:#x} grf_soc_con20={:#x}",
        io.read32(PMU_BASE + PMU_PWRDN_ST),
        io.read32(PMU_BASE + PMU_BUS_IDLE_ST),
        io.read32(PMU_BASE + PMU_BUS_IDLE_ACK),
        clkgate(11),
        clkgate(29),
        io.read32(CRU_SOFTRST_CON16),
        io.read32(CRU_SOFTRST_CON16 + 4),
        io.read32(GRF_BASE + GRF_SOC_CON20)
    );
}

/// Logs what the HDMI transmitter and its PHY report; `when` names the state change.
fn log_hdmi_state(dual: &Rk3399DualDisplay<KernelMmio>, when: &str) {
    let h = &dual.hdmi;
    let stat = h.rd(reg::PHY_STAT0);
    kprintln!(
        "[hdmi] {}: hpd={} phy_lock={} PHY_STAT0={:#04x} PHY_CONF0={:#04x} IH_PHY_STAT0={:#04x} MC_PHYRSTZ={:#x} MC_CLKDIS={:#04x} MC_LOCKONCLOCK={:#04x}",
        when,
        u32::from(stat) & bits::PHY_HPD != 0,
        u32::from(stat) & bits::PHY_TX_LOCK != 0,
        stat,
        h.rd(reg::PHY_CONF0),
        h.rd(reg::IH_PHY_STAT0),
        h.rd(reg::MC_PHYRSTZ),
        h.rd(reg::MC_CLKDIS),
        h.rd(reg::MC_LOCKONCLOCK)
    );
}

/// Logs the PHY's registers read back after a mode set, on one line.
fn log_hdmi_phy(dual: &Rk3399DualDisplay<KernelMmio>) {
    use core::fmt::Write;
    use rk3399_display::hdmi::phy_reg::*;
    let mut line = alloc::string::String::new();
    for r in [CKCALCTRL, CPCE_CTRL, CKSYMTXCTRL, VLEVCTRL, CURRCTRL, PLLPHBYCTRL, GMPCTRL, TXTERM] {
        let _ = match dual.hdmi.phy_i2c_read(&SleepClock, r) {
            Ok(v) => write!(line, " {r:#04x}={v:#06x}"),
            Err(e) => write!(line, " {r:#04x}:{e:?}"),
        };
    }
    kprintln!("[hdmi] PHY registers:{}", line);
}

/// Logs why the PHY's PLL did not lock: its state while still powered, and the pixel clock's path
/// from VPLL through VOPB (now in standby again, SYS_CTRL bit 22).
fn log_hdmi_no_lock(dual: &Rk3399DualDisplay<KernelMmio>, s: &PhySnapshot) {
    use core::fmt::Write;
    let clocks = u32::from(s.clocks);
    kprintln!(
        "[hdmi] no lock, powered: phy_type={:#04x} PHY_STAT0={:#04x} PHY_CONF0={:#04x} PHY_TST0={:#04x} MC_PHYRSTZ={:#x} MC_CLKDIS={:#04x} MC_LOCKONCLOCK={:#04x} (pixel clock {}, TMDS clock {})",
        s.phy_type, s.phy_stat0, s.phy_conf0, s.phy_tst0, s.phyrstz, s.clkdis, s.clocks,
        clocks & bits::CLOCK_PIXEL != 0,
        clocks & bits::CLOCK_TMDS != 0
    );
    let mut line = alloc::string::String::new();
    for (r, v) in s.regs.iter().enumerate() {
        let _ = match v {
            Some(v) => write!(line, " {r:02x}={v:04x}"),
            None => write!(line, " {r:02x}=?"),
        };
    }
    kprintln!("[hdmi] no lock, PHY registers:{}", line);
    let io = soc_mmio();
    let vpll = |n: u64| io.read32(CRU_BASE + CRU_VPLL_CON0 + 4 * n);
    kprintln!(
        "[hdmi] no lock, pixel clock path: VPLL_CON0..3={:#x},{:#x},{:#x},{:#x} CLKSEL_CON49={:#x} CLKGATE_CON10={:#x} GRF_SOC_CON20={:#x} VOPB SYS_CTRL={:#x} DSP_CTRL0={:#x} DSP_CTRL1={:#x}",
        vpll(0), vpll(1), vpll(2), vpll(3),
        io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 4 * u64::from(CRU_CLKSEL_DCLK_VOP0)),
        clkgate(10),
        io.read32(GRF_BASE + GRF_SOC_CON20),
        dual.vopb.m.r32(vop::reg::SYS_CTRL),
        dual.vopb.m.r32(vop::reg::DSP_CTRL0),
        dual.vopb.m.r32(vop::reg::DSP_CTRL1)
    );
}

/// When VOPB's scan-out is reported after a mode goes live, and from then on.
const HDMI_HEALTH_FIRST_NS: u64 = 5_000_000_000;
const HDMI_HEALTH_NS: u64 = 60_000_000_000;

/// VOPB's scan-out since the last report: a line soon after each mode set, then once a minute
/// while frames flip or faults show.
#[derive(Default)]
struct HdmiHealth {
    generation: Option<u64>,
    faults: ScanoutFaults,
    flips: u64,
    since: u64,
    due: u64,
    first: bool,
}

impl HdmiHealth {
    fn check(&mut self, dual: &Rk3399DualDisplay<KernelMmio>, flips: u64) {
        if !dual.hdmi_live() { return; }
        dual.vopb.take_faults(&mut self.faults);
        let now = timer::monotonic_ns();
        let generation = Some(dual.hdmi_generation());
        if self.generation != generation {
            // What the mode set itself raised is not the picture's.
            *self = Self { generation, flips, since: now, due: now + HDMI_HEALTH_FIRST_NS, first: true, ..Self::default() };
            return;
        }
        if now < self.due { return; }
        let f = self.faults;
        if self.first || flips != self.flips || f != ScanoutFaults::default() {
            kprintln!(
                "[hdmi] scan-out over {} ms: {} flips; polls seeing fault: POST_BUF_EMPTY {}, WIN0_EMPTY {}, WIN2_EMPTY {}, BUS_ERROR {}",
                (now - self.since) / 1_000_000, flips - self.flips, f.post_empty, f.win0_empty, f.win2_empty, f.bus_error
            );
        }
        *self = Self { generation, flips, since: now, due: now + HDMI_HEALTH_NS, ..Self::default() };
    }
}

/// The buffers stay mapped until shutdown, including across mode changes. The worker
/// only prepares a new mode once the renderer has returned its offer.
#[derive(Default)]
struct HdmiWorker {
    buses: [u32; HDMI_BUFFERS],
    health: HdmiHealth,
    swap: HdmiSwapchain,
    gate: HdmiRequestGate,
    published: Option<(u64, HdmiAnswer)>,
    started: bool,
    preference_loaded: bool,
    /// Read but not applied yet.
    preference: Option<HdmiOutputMode>,
}

/// A new black buffer for head 1, as VOPB and the GPU address it.
fn hdmi_buffer() -> Option<u32> {
    let pa = mm_heap::alloc_frames_below(HDMI_FB_ALLOC_ORDER, 1 << 32)?;
    let Ok(va) = mmu::map_dma_nc(pa, HDMI_FB_MAX_BYTES) else {
        mm_heap::free_frames(pa, HDMI_FB_ALLOC_ORDER);
        return None;
    };
    // SAFETY: this new, exclusively owned NC allocation is not yet visible to either device.
    unsafe { core::ptr::write_bytes(va as *mut u8, 0, HDMI_FB_MAX_BYTES as usize) };
    Some(pa as u32)
}

fn kv_str(len: Option<usize>, buf: &[u8]) -> Option<&str> {
    core::str::from_utf8(buf.get(..len?)?).ok()
}

/// Lights or darkens the built-in screen as the monitor's state asks.
fn sync_panel(dual: &mut Rk3399DualDisplay<KernelMmio>) {
    if dual.sync_panel(&mut Dho900Board) {
        kprintln!("[disp] built-in screen {}", if dual.panel_dark() { "off" } else { "on" });
    }
}

impl HdmiWorker {
    fn framebuffer(&mut self, mode: &DisplayMode, active: Option<Framebuffer>) -> Option<Framebuffer> {
        let fb = hdmi_framebuffer(0, mode.hactive, mode.vactive)?;
        for (i, bus) in self.buses.iter_mut().enumerate() {
            if *bus != 0 { continue; }
            *bus = match hdmi_buffer() {
                Some(bus) => {
                    HDMI_FB_PA[i].store(u64::from(bus), Ordering::Release);
                    bus
                }
                None if i < 2 => return None,
                // Two buffers still flip, at a lower rate.
                None => {
                    kprintln!("[hdmi] no memory for buffer {} of {}", i + 1, HDMI_BUFFERS);
                    break;
                }
            };
        }
        // SAFETY: retire NC stores before arming scanout.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        bypass_vop_iommu(VOPB_IOMMU_BASE, "VOPB");
        let index = usize::from(active.is_some_and(|fb| fb.bus == self.buses[0]));
        Some(Framebuffer { bus: self.buses[index], ..fb })
    }

    /// The persisted settings are read once when the store becomes ready; the panel's applies
    /// here. All live requests and reports use the mailbox, including when the store is read-only.
    fn initial_preference(&mut self, dual: &mut Rk3399DualDisplay<KernelMmio>) -> Option<HdmiOutputMode> {
        if self.preference_loaded { return None; }
        let mut guard = STORE.try_lock()?;
        let store = guard.as_mut()?;
        self.preference_loaded = true;
        let mut buf = [0; 32];
        if let Some(power) = kv_str(store.get_kv(PANEL_KEY, &mut buf).ok(), &buf).and_then(PanelPower::from_str) {
            dual.set_panel_power(power);
            kprintln!("[disp] built-in screen beside a monitor: {}", power.as_str());
        }
        let mut buf = [0; 32];
        kv_str(store.get_kv(HDMI_MODE_KEY, &mut buf).ok(), &buf).and_then(HdmiOutputMode::from_str)
    }

    fn publish(&mut self, dual: &Rk3399DualDisplay<KernelMmio>, page: &HdmiMailbox) {
        let generation = dual.hdmi_generation();
        let answer = self.gate.answer();
        if self.published.as_ref().is_some_and(|(g, a)| *g == generation && a == answer) || page.report_pending() {
            return;
        }
        if page.publish(&dual.hdmi_report(answer)) {
            self.published = Some((generation, answer.clone()));
        } else {
            kprintln!("[hdmi] head report exceeds mailbox capacity");
        }
    }
}

/// Logs a freshly read sink: its name, how many modes its EDID lists, how many of them VOPB
/// could scan out, and the ones the board can drive.
fn log_hdmi_sink(dual: &Rk3399DualDisplay<KernelMmio>) {
    let Some(edid) = dual.hdmi_edid() else { return };
    let mut modes = [DisplayMode::default(); MAX_EDID_MODES];
    let vopb_fit = edid.filtered_modes(HDMI_MODE_FILTER, |_| true, &mut modes);
    let n = dual.hdmi_modes(&mut modes);
    let p = edid.preferred_mode;
    kprintln!(
        "[hdmi] sink {:?}: {} EDID modes, preferred {}x{} @ {} mHz, {} within VOPB, {} drivable",
        edid.display_name(), edid.modes().len(), p.hactive, p.vactive, p.refresh_mhz(), vopb_fit, n
    );
    for m in &modes[..n] {
        kprintln!("[hdmi]   {}x{} @ {} mHz ({} kHz pixel clock)", m.hactive, m.vactive, m.refresh_mhz(), m.pixel_hz / 1000);
    }
}

/// The sole VOPB owner, woken for GPU returns, mode commands and an HPD watchdog.
fn tick_hdmi_hotplug(dual: &mut Rk3399DualDisplay<KernelMmio>, link: &mut HdmiWorker, page: &HdmiMailbox) {
    if !link.started {
        if !hdmi_reachable() {
            return;
        }
        log_hdmi_clocks();
        // GRF_SOC_CON20 bit 6: HDMI fed by VOPB (0), not VOPL.
        soc_mmio().write32(GRF_BASE + GRF_SOC_CON20, hiword(1 << 6, 0));
        dual.start_hotplug();
        link.started = true;
        let id = dual.hdmi.id();
        kprintln!("[hdmi] DW-HDMI id {:02x?}, hot-plug by interrupt or every {} ms", id, HPD_POLL_NS / 1_000_000);
        log_hdmi_state(dual, "detection on");
    }
    // Before anything that waits: an unplugged monitor lights the panel in the turn that sees it.
    sync_panel(dual);
    // A live head with nothing to change only passes frames on. Anything else waits until the
    // renderer and VOPB have let go of every buffer but the one on screen.
    if link.preference.is_none() {
        link.preference = link.initial_preference(dual);
    }
    if link.preference.is_none() && dual.hdmi_settled() && !page.request_pending() {
        link.swap.service(dual, page);
        link.health.check(dual, link.swap.flips());
        link.publish(dual, page);
        link.swap.offer(dual, page, link.buses);
        return;
    }
    if !link.swap.quiescent(dual, page) {
        link.publish(dual, page);
        return;
    }
    if let Some(mode) = link.preference.take() {
        let _ = dual.set_hdmi_output_mode(mode);
        kprintln!("[hdmi] output mode: {}", mode.as_str());
    }
    let mut board = Dho900Board;
    match dual.poll_hotplug(&mut board, &SleepClock, |mode| link.framebuffer(mode, None)) {
        Some(HotplugEvent::Attached { mode, fb }) => {
            log_hdmi_sink(dual);
            log_hdmi_state(dual, "attached, VOPB frame starts seen");
            log_hdmi_phy(dual);
            let b = dual.layout.virtual_bounds();
            kprintln!("[hdmi] head {} live: {}x{} @ {} mHz, fb {:#x}, desktop {}x{}", HEAD_HDMI, mode.hactive, mode.vactive, mode.refresh_mhz(), fb.bus, b.w, b.h);
        }
        Some(HotplugEvent::Detached { .. }) => {
            kprintln!("[hdmi] head {} unplugged, VOPB in standby", HEAD_HDMI);
            log_hdmi_state(dual, "detached");
        }
        Some(HotplugEvent::Failed { error, .. }) => {
            log_hdmi_sink(dual);
            kprintln!("[hdmi] sink not driven: {}", error);
            log_hdmi_state(dual, "failed");
            // Past the frame start check, the PHY's own settings are the question.
            match &error {
                MultiHeadError::Hdmi(HdmiError::PhyNoLock(s)) => log_hdmi_no_lock(dual, s),
                MultiHeadError::Hdmi(_) if dual.hdmi_edid().is_some() => log_hdmi_phy(dual),
                _ => {}
            }
        }
        None => {}
    }
    if let Some(request) = link.gate.take(page.take_request().as_ref()) {
        let active = dual.hdmi_framebuffer();
        let answer = dual.apply_hdmi_request(&mut board, &SleepClock, &request, |m| link.framebuffer(m, active));
        kprintln!("[hdmi] mode request {:?}: {} {}", request.ask, if answer.ok { "set" } else { "refused:" }, answer.text);
        log_hdmi_state(dual, "after the request");
        link.gate.answered(answer);
    }
    sync_panel(dual);
    link.publish(dual, page);
    link.swap.offer(dual, page, link.buses);
}

/// Runs the MIPI-DSI panel bring-up sequence (~360 ms datasheet sleeps) without blocking app boot.
pub fn finish_panel_on() {
    let vop = Vop::new(KernelMmio::new(VOPL_BASE));
    let vop_ver = vop.version();
    let mut dsi = Dsi::new(KernelMmio::new(DSI_BASE), KernelMmio::new(GRF_BASE));
    let dsi_ver = dsi.version();
    let mut board = Dho900Board;
    let clock = SleepClock;
    let pa = FB_PA.load(Ordering::Acquire);
    match panel_on(&mut dsi, &mut board, &clock, LCD_BACKLIGHT_PERMILLE) {
        Ok(pll) => {
            vop.commit();
            DISP_READY.store(true, Ordering::Release);
            start_hdmi_worker();
            LAST_FRAME_NS.store(timer::monotonic_ns(), Ordering::Release);
            kprintln!(
                "[disp] LCD 1024x600 LIVE: VOPL={:#x} DSI={:#x} pll={}MHz fb={:#x} ({} KiB)",
                vop_ver, dsi_ver, pll.lane_mbps, pa, FB_BYTES >> 10
            );
        }
        Err(e) => {
            let phy_st = soc_mmio().read32(DSI_BASE + 0xb0);
            kprintln!("[disp] panel_on failed: {:?} (VOPL={:#x} DSI={:#x} PHY_ST={:#x})", e, vop_ver, dsi_ver, phy_st);
        }
    }
}

static HDMI_WORKER: AtomicBool = AtomicBool::new(false);
/// Fallback deadline sleep before the resident has registered its notification word.
static HDMI_SLEEP: AtomicU32 = AtomicU32::new(0);

impl HdmiWorker {
    /// How long the worker may sleep once a turn is done, unless the renderer wakes it or, with
    /// `hpd`, the hot-plug interrupt.
    fn wait_ns(&self, dual: &Rk3399DualDisplay<KernelMmio>, page: &HdmiMailbox, hpd: bool) -> u64 {
        if self.swap.pending() {
            return dual.hdmi_active_mode().map_or(HPD_POLL_NS, |mode| timing_from_mode(&mode).frame_ns());
        }
        // The settings wait for the store, and a report not taken yet for its reader.
        if !hpd || !self.started || !self.preference_loaded || self.preference.is_some() || page.report_pending() { return HPD_POLL_NS; }
        let health = if dual.hdmi_live() { self.health.due.saturating_sub(timer::monotonic_ns()).max(1) } else { u64::MAX };
        dual.hotplug_wait_ns().unwrap_or(HPD_LINE.idle_ns()).min(health)
    }
}

/// Starts the HDMI hot-plug worker once, pinned to an OS core other than core 0.
fn start_hdmi_worker() {
    if HDMI_WORKER.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(core) = sched_arm64::off_boot_core() else {
        kprintln!("[hdmi] no OS core besides core 0: hot-plug off");
        return;
    };
    if sched_arm64::spawn_kernel_thread(hdmi_worker, core::ptr::null_mut(), Some(core)).is_none() {
        kprintln!("[hdmi] no thread for hot-plug polling");
    }
}

extern "C" fn hdmi_worker(_: *mut u8) {
    let Some(mut dual) = DUAL.lock().take() else { return };
    HDMI_THREAD.store(sched_arm64::thread_current(), Ordering::Release);
    let va = FB_VA.load(Ordering::Acquire);
    // SAFETY: init_fb_early published this permanent page before starting the worker.
    let page = unsafe { &*((va + FB_BYTES as u64) as *const HdmiMailbox) };
    let mut link = HdmiWorker::default();
    // The last turn waited for a frame start that was there already: `tick_hdmi_hotplug` may
    // have left it, and the timed wait below keeps that from spinning.
    let mut stale = false;
    loop {
        let key = page.request_key.load(Ordering::Acquire);
        // SAFETY: the static guest notification word is read only through the lower-half
        // checked accessor. No spinlock spans a demand fault.
        let expected = unsafe { uaccess::try_read_user_u32(key as usize, true) }.ok();
        tick_hdmi_hotplug(&mut dual, &mut link, page);
        // A report remains pending until consumed. Repeat a missed wake on the HPD
        // deadline, without writing through the guest-provided key.
        if page.report_pending() {
            sched_arm64::futex_wake_user(page.report_key.load(Ordering::Acquire) as *const u32, 1);
        }
        let hpd = link.started && HPD_LINE.can_park();
        let timeout = link.wait_ns(&dual, page, hpd);
        if timeout == 0 { continue; }
        // A flip on its way lands at the next frame start, and only then is there a buffer to
        // move, so that is all this turn waits for.
        if link.swap.pending() && !stale && HDMI_LINE.can_park() {
            stale = !sleep_until_frame_start(timeout);
            continue;
        }
        stale = false;
        let fired = HPD_LINE.fired();
        if hpd {
            dual.hdmi.mute_irqs(false);
            // A change the line was muted for; the turn above took any before it.
            if dual.hdmi.hotplug_pending() { continue; }
        }
        let slept = expected.map(|seq| sched_arm64::futex_wait_user(key as *const u32, seq, timeout as i64));
        let slept = slept.filter(|&r| r != uaccess::EFAULT).unwrap_or_else(|| sched_arm64::futex_wait(HDMI_SLEEP.as_ptr(), 0, timeout as i64));
        if hpd { HPD_LINE.waited(fired, slept == ETIMEDOUT, dual.hdmi.hotplug_pending()); }
    }
}

pub fn init(epoch: u64, boot_ms: u64, cpu_mc: Option<i32>) {
    if init_fb_early(epoch, boot_ms, cpu_mc) {
        finish_panel_on();
    }
}

/// The pace of the kernel's own diagnostic UI.
pub(super) const FRAME_NS: u64 = 33_000_000;

/// Whether the kernel's own diagnostic UI is on the panel, which `tick_frame` animates.
pub(super) fn draws_frames() -> bool {
    !USER_OWNS_FB.load(Ordering::Acquire) && DISP_READY.load(Ordering::Acquire)
}

/// Animates the live oscilloscope traces at ~30 FPS without blocking Ethernet OTA polling. Runs
/// on core 0: no HDMI here (`hdmi_worker`).
pub fn tick_frame() {
    if !draws_frames() {
        return;
    }
    let now = timer::monotonic_ns();
    let last = LAST_FRAME_NS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < FRAME_NS {
        return;
    }
    let Some(owner) = KERNEL_DRAW.try_lock() else { return };
    if !*owner { return; }
    LAST_FRAME_NS.store(now, Ordering::Relaxed);
    let Some(st) = super::dho900_hw::snapshot_ui_state() else { return };
    let phase = if st.running {
        FRAME_PHASE.fetch_add(st.horiz_step.clamp(1, 8) as u64, Ordering::Relaxed) as u32
    } else {
        FRAME_PHASE.load(Ordering::Relaxed) as u32
    };
    if let Some(fb) = fb_slice_mut() {
        if st.chrome_dirty {
            draw_static_chrome(fb, &st);
        }
        draw_grid_and_traces(fb, phase, &st);
    }
}
