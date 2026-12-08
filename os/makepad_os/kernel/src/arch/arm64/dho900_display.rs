//! Bare-metal RK3399 display bring-up for the Rigol DHO900 1024x600 JD9365 MIPI-DSI panel
//! driven by VOPL (`0xff8f_0000`) + DW-MIPI-DSI0 (`0xff96_0000`) + PWM0 backlight (`0xff42_0000`),
//! and the second head: VOPB (`0xff90_0000`) + DW-HDMI (`0xff94_0000`), hot-plugged
//! (`tick_hdmi_hotplug`, `rk3399_display::multi_head`) on a worker thread off core 0: its PHY
//! I2C and EDID reads block for up to seconds, and core 0 serves Ethernet.

use super::{mm_heap, mmu, rk3399_boot::{pmu_power_up_and_unidle, soc_mmio, STORE}, sched_arm64, timer};
use makepad_os_core::sync::TicketSpinLock;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::VA_MMIO_BASE;
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_rk3399_soc::{
    cru_grf::{
        hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE,
        GRF_GPIO2A_IOMUX, PLL_CON0_FBDIV_MASK, PLL_CON1_MASK, PLL_CON2_FRAC_MASK, PLL_CON2_LOCK,
        PLL_CON3_DSMPD, PLL_CON3_PWRDOWN, PLL_CON3_WORK_MODE_MASK, PMUCRU_BASE,
        PMUCRU_CLKGATE_CON0, PMUGRF_BASE, PMUGRF_GPIO0A_IOMUX, PMU_BASE,
    },
    gpio::{Gpio, Pin as SocPin},
    mmio::{poll_until, MmioSpace},
    pmu::{bus_idle, PD_HDCP, PD_VIO, PD_VO, PMU_BUS_IDLE_ACK, PMU_BUS_IDLE_ST, PMU_PWRDN_ST},
    tsadc_pwm_wdt::{PWM_BASE, PWM_CONTINUOUS, PWM_CTRL, PWM_DUTY, PWM_DUTY_POSITIVE, PWM_ENABLE, PWM_PERIOD},
};
use rk3399_display::{
    board::{DisplayBoard, Pin},
    hdmi::{Hdmi, TmdsPhyConfig, HDMI_BASE},
    mipi_dsi::{panel_on, Dsi, DSI_BASE},
    multi_head::{rk3399_vpll_dclk, HdmiOutputMode, HotplugEvent, Rk3399DualDisplay, HEAD_HDMI, HPD_POLL_NS, VOPB_ID},
    vop::{Framebuffer, Vop, VOPB_BASE, VOPL_BASE},
};

pub const WIDTH: usize = 1024;
pub const HEIGHT: usize = 600;
const FB_BYTES: usize = WIDTH * HEIGHT * 4;
const FB_ALLOC_ORDER: usize = 10; // 4 MiB contiguous DMA32 allocation (> 2,457,600 B)
const VOPL_IOMMU_BASE: u64 = 0xFF8F_3F00;
const VOPB_IOMMU_BASE: u64 = 0xFF90_3F00;
/// 8 MiB contiguous DMA32 for the HDMI head (>= 1920x1080 XRGB8888), allocated on the first
/// attach and kept for every later one.
const HDMI_FB_ALLOC_ORDER: usize = 11;
/// VPLL (`CRU_VPLL_CON0..3`) feeds VOPB's `dclk_vop0`; `CLKSEL_CON49`: [7:0] divider,
/// [9:8] source (0 = VPLL), [11] 0 = divider (not fractional) output.
const CRU_VPLL_CON0: u64 = 0xC0;
const CRU_CLKSEL_DCLK_VOP0: u16 = 49;
/// The DHO924S's DW-HDMI TMDS PHY settings by pixel clock, as `hdmi::tmds_phy_for` reads them.
/// Empty until they are measured on this board's HDMI routing: a sink is then detected and
/// its EDID read and logged, while VOPB, VPLL and the PHY are left untouched.
static DHO_TMDS_PHY: [(u64, TmdsPhyConfig); 0] = [];
/// Power domains PD_VIO (20), PD_VO (21) and PD_HDCP (24, the DW-HDMI's domain, a child of
/// PD_VIO), in `PMU_PWRDN_CON` / `PMU_PWRDN_ST`.
const PD_VIO_VO: u32 = PD_VIO | PD_VO;
/// Bus-idle bits for VIO (17), VOPB (18), VOPL (19) and HDCP (22).
const IDLE_VIO_VOPB_VOPL: u32 = (1 << 17) | (1 << 18) | (1 << 19);
const IDLE_HDCP: u32 = 1 << 22;
/// `CRU_SOFTRST_CON17`: VOPB's axi/ahb/dclk resets (bits 2, 6, 8) and VOPL's (3, 7, 9).
const SOFTRST_VOPB: u16 = (1 << 2) | (1 << 6) | (1 << 8);
const SOFTRST_VOPL: u16 = (1 << 3) | (1 << 7) | (1 << 9);
/// `GRF_SOC_CON20`: bit 6 picks the VOP feeding HDMI (0 = VOPB).
const GRF_SOC_CON20: u64 = 0x6250;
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

struct KernelClock;

impl Clock for KernelClock {
    fn now_ns(&self) -> u64 {
        timer::monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        timer::delay_us(ns.div_ceil(1000));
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

fn enable_display_clocks_and_power() {
    let io = soc_mmio();
    power_up_and_unidle(PD_VIO_VO, IDLE_VIO_VOPB_VOPL);

    // PMUCRU: ungate pclk_gpio1 (CON1 bit 4) and pclk_rkpwm_pmu (CON1 bit 7).
    io.write32(PMUCRU_BASE + PMUCRU_CLKGATE_CON0 + 4, hiword((1 << 4) | (1 << 7), 0));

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
    // (CON15 bit 11). VOPB is first programmed only when an HDMI sink attaches.
    let vop_rst = SOFTRST_VOPL | SOFTRST_VOPB;
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 17 * 4, hiword(vop_rst, vop_rst));
    timer::delay_us(20);
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 15 * 4, hiword(1 << 11, 0));
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 17 * 4, hiword(vop_rst, 0));
    timer::delay_us(20);

    // Pinmux: GPIO1_C2 (BACKLIGHT_EN) & GPIO1_C4 (PANEL_RESET) -> GPIO (func 0) in PMUGRF_GPIO1C_IOMUX (0x18).
    let gpio1c_iomux = PMUGRF_BASE + PMUGRF_GPIO0A_IOMUX + 0x10 + 2 * 4;
    io.write32(gpio1c_iomux, hiword((0b11 << 4) | (0b11 << 8), 0));
    // GPIO4_C2 -> PWM0 (func 1) in GRF_GPIO4C_IOMUX (0xE028).
    let gpio4c_iomux = GRF_BASE + GRF_GPIO2A_IOMUX + 2 * 0x10 + 2 * 4;
    io.write32(gpio4c_iomux, hiword(0b11 << 4, 1 << 4));

    // Set dclk_vopl (CRU_CLKSEL_CON50) to CPLL (src=1, 68 MHz on this board) / 1 (div=0) = 68.00 MHz exact!
    let con50_before = io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 50 * 4);
    let cpll0 = io.read32(CRU_BASE + 0x60);
    let gpll0 = io.read32(CRU_BASE + 0x80);
    let vpll0 = io.read32(CRU_BASE + 0xC0);
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 50 * 4, hiword(0x83ff, 1 << 8));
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
            size: FB_BYTES as u64,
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

static KERNEL_DRAW: makepad_os_core::sync::TicketSpinLock<bool> = makepad_os_core::sync::TicketSpinLock::new(true);

static USER_OWNS_FB: AtomicBool = AtomicBool::new(false);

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
    let st = super::dho900_hw::snapshot_ui_state();
    if let Some(fb) = fb_slice_mut() {
        draw_static_chrome(fb, &st);
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }
}

/// Allocate the early framebuffer and bind VOPL to the boot splash. Call this before spawning `makepad-dso` so `pal.fb` is immediately valid and VOPL
/// stops scanning any prior kernel's framebuffer before `panel_on()` completes in parallel.
pub fn init_fb_early(epoch: u64, boot_ms: u64, cpu_mc: Option<i32>) -> bool {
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
    BOOT_EPOCH.store(epoch, Ordering::Relaxed);
    BOOT_MS.store(boot_ms, Ordering::Relaxed);
    CPU_TEMP_C.store((cpu_mc.unwrap_or(0) / 1000) as u64, Ordering::Relaxed);
    FB_PA.store(pa, Ordering::Release);
    FB_VA.store(va, Ordering::Release);

    if let Some(fb) = fb_slice_mut() {
        let (info, _) = fb_info();
        makepad_os_core::boot_splash::draw_full(fb, &info, 60, "Starting MakepadOS", false);
        // SAFETY: drain Normal-NC stores before VOPL starts scanning this buffer.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }

    // Head 0: VOPL on the panel timing, scanning this buffer; the dual-head state keeps the
    // layout for the HDMI head that may join it.
    let mut dual = Rk3399DualDisplay::new(Vop::new(KernelMmio::new(VOPL_BASE)), Vop::new(KernelMmio::new(VOPB_BASE)), Hdmi::new(KernelMmio::new(HDMI_BASE)), &DHO_TMDS_PHY);
    let fb_desc = Framebuffer::packed(pa as u32, WIDTH as u32, HEIGHT as u32);
    if let Err(e) = dual.start_lcd(&fb_desc) {
        kprintln!("[disp] VOPL start failed: {:?}", e);
        return false;
    }
    *DUAL.lock() = Some(dual);
    true
}

/// Used by the boot loader before spawning the resident JIT, or after a failed load.
pub fn update_boot_splash(permille: u16, status: &str, is_error: bool) {
    let (info, _) = fb_info();
    if info.present != 0 {
        if let Some(fb) = fb_slice_mut() {
            makepad_os_core::boot_splash::update_bar(fb, &info, permille, status, is_error);
            // SAFETY: drain Normal-NC stores to DRAM for VOPL scanout.
            unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        }
    }
}

static DUAL: TicketSpinLock<Option<Rk3399DualDisplay<KernelMmio>>> = TicketSpinLock::new(None);
static HDMI_STARTED: AtomicBool = AtomicBool::new(false);
static HDMI_NEXT_NS: AtomicU64 = AtomicU64::new(0);
static HDMI_FB_PA: AtomicU64 = AtomicU64::new(0);
/// The store key of the HDMI output mode makepad-dso's Screen Settings persist: its
/// `/cache/dho900_hdmi_mode` file, which std_shim writes back under its full path. The value
/// is an `HdmiOutputMode` word (`off`, `scope-1080p`, `makepados-desktop`), maybe with a newline.
const HDMI_MODE_KEY: &[u8] = b"/cache/dho900_hdmi_mode";
/// The store generation `HDMI_MODE_KEY` was last read at (`u64::MAX`: not yet read).
static HDMI_MODE_GEN: AtomicU64 = AtomicU64::new(u64::MAX);

fn clkgate(reg: u64) -> u32 {
    soc_mmio().read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * reg)
}

/// The power, clocks and bus-idle state the HDMI controller's registers need: PD_VIO, PD_VO and
/// PD_HDCP powered; VIO/VOPB/VOPL/HDCP out of bus idle; `clk_hdmi_sfr` and the HDCP pre-clocks
/// (CLKGATE_CON11 bits 0, 3..5), `pclk_hdmi_ctrl` and `pclk_vio_grf` (CLKGATE_CON29 bits 6,
/// 12) ungated. An access to an unclocked or unpowered block would stall the bus, so none is
/// made until then.
fn hdmi_reachable() -> bool {
    let io = soc_mmio();
    let powered = io.read32(PMU_BASE + PMU_PWRDN_ST) & (PD_VIO_VO | PD_HDCP) == 0;
    let idle = bus_idle(&io) & (IDLE_VIO_VOPB_VOPL | IDLE_HDCP) != 0;
    let gated = clkgate(11) & 0x0039 != 0 || clkgate(29) & ((1 << 6) | (1 << 12)) != 0;
    powered && !idle && !gated
}

/// Logs the HDMI path's power, clock and routing state and the TMDS PHY's live registers (PHY
/// I2C slave 0x69), as needed to measure the board's `DHO_TMDS_PHY` settings. Reads only; the
/// PHY registers are skipped while the controller is unreachable. Runs on the HDMI worker only.
fn dump_hdmi_phy_and_clocks() {
    use rk3399_display::hdmi::phy_reg::*;
    let io = soc_mmio();
    // The soft resets of CON15..17 too: which bits hold DW-HDMI and HDCP is still to be read
    // off a live system, so `hdmi_reachable` cannot check them yet.
    let srst = |con: u64| io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * con);
    kprintln!(
        "[hdmi] pwrdn_st={:#x} idle_st={:#x} idle_ack={:#x} g10={:#x} g11={:#x} g28={:#x} g29={:#x} grf_soc_con20={:#x} srst15/16/17={:#x}/{:#x}/{:#x}",
        io.read32(PMU_BASE + PMU_PWRDN_ST),
        io.read32(PMU_BASE + PMU_BUS_IDLE_ST),
        io.read32(PMU_BASE + PMU_BUS_IDLE_ACK),
        clkgate(10),
        clkgate(11),
        clkgate(28),
        clkgate(29),
        io.read32(GRF_BASE + GRF_SOC_CON20),
        srst(15),
        srst(16),
        srst(17)
    );
    if !hdmi_reachable() {
        kprintln!("[hdmi] controller unreachable: PHY registers not read");
        return;
    }
    let hdmi = Hdmi::new(KernelMmio::new(HDMI_BASE));
    for r in [CKCALCTRL, CPCE_CTRL, CKSYMTXCTRL, VLEVCTRL, CURRCTRL, PLLPHBYCTRL, GMPCTRL, TXTERM] {
        match hdmi.phy_i2c_read(&KernelClock, r) {
            Ok(v) => kprintln!("[hdmi] phy[{:#04x}] = {:#06x}", r, v),
            Err(e) => kprintln!("[hdmi] phy[{:#04x}] read failed: {:?}", r, e),
        }
    }
}

/// The HDMI head's frame buffer for a mode: the one 8 MiB DMA32 buffer (allocated and mapped on
/// first use), cleared to black, with VOPB's IOMMU bypassed.
fn hdmi_fb_for(w: u32, h: u32) -> Option<Framebuffer> {
    if u64::from(w) * u64::from(h) * 4 > (1u64 << HDMI_FB_ALLOC_ORDER) * 4096 {
        return None;
    }
    let mut pa = HDMI_FB_PA.load(Ordering::Acquire);
    if pa == 0 {
        pa = mm_heap::alloc_frames_below(HDMI_FB_ALLOC_ORDER, 1 << 32)?;
        let Ok(va) = mmu::map_dma_nc(pa, (1u64 << HDMI_FB_ALLOC_ORDER) * 4096) else {
            mm_heap::free_frames(pa, HDMI_FB_ALLOC_ORDER);
            return None;
        };
        // SAFETY: `va` maps the 8 MiB Normal-NC buffer just allocated, owned by the HDMI head.
        let fb = unsafe { core::slice::from_raw_parts_mut(va as *mut u32, (1usize << HDMI_FB_ALLOC_ORDER) * 1024) };
        fb.fill(0);
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        HDMI_FB_PA.store(pa, Ordering::Release);
    }
    bypass_vop_iommu(VOPB_IOMMU_BASE, "VOPB");
    Some(Framebuffer::packed(pa as u32, w, h))
}

/// The persisted HDMI output mode, read when the store committed since the last read (its
/// in-RAM superblock generation, so an unchanged store costs one compare); `None` when there is
/// nothing new to apply: no commit, the store busy or not mounted, no key, or a value that is no
/// mode word. Never waits on the store lock: a busy store is read on a later poll.
fn persisted_hdmi_mode_if_changed() -> Option<HdmiOutputMode> {
    let mut guard = STORE.try_lock()?;
    let store = guard.as_mut()?;
    let generation = store.superblock().generation;
    if HDMI_MODE_GEN.swap(generation, Ordering::Relaxed) == generation {
        return None;
    }
    let mut buf = [0u8; 32];
    let read = match store.stat_kv(HDMI_MODE_KEY) {
        Ok(None) => return None,
        Ok(Some(rec)) if rec.byte_len as usize <= buf.len() => store.get_kv(HDMI_MODE_KEY, &mut buf),
        Ok(Some(rec)) => {
            kprintln!("[hdmi] output mode: persisted value of {} bytes ignored", rec.byte_len);
            return None;
        }
        Err(e) => Err(e),
    };
    match read {
        Ok(n) => {
            let mode = core::str::from_utf8(&buf[..n]).ok().and_then(HdmiOutputMode::from_str);
            if mode.is_none() {
                kprintln!("[hdmi] output mode: persisted {:?} is no mode, ignored", core::str::from_utf8(&buf[..n]).unwrap_or("<not UTF-8>").trim());
            }
            mode
        }
        Err(e) => {
            kprintln!("[hdmi] output mode: store read failed: {:?}", e);
            None
        }
    }
}

/// HDMI hot-plug on the second head (VOPB + DW-HDMI), polled every `HPD_POLL_NS` from the
/// display tick: attach on plug (EDID, mode, VPLL dclk, VOPB, PHY) and VOPB to standby on
/// unplug. Never touches VOPL or the LCD, whoever owns its frame buffer. The persisted
/// `HdmiOutputMode` is applied once the controller is reachable and again whenever it changes.
/// Runs on the HDMI worker only, never on core 0.
fn tick_hdmi_hotplug() {
    if !DISP_READY.load(Ordering::Acquire) {
        return;
    }
    let now = timer::monotonic_ns();
    if now < HDMI_NEXT_NS.load(Ordering::Relaxed) {
        return;
    }
    HDMI_NEXT_NS.store(now + HPD_POLL_NS, Ordering::Relaxed);
    let Some(mut guard) = DUAL.try_lock() else { return };
    let Some(dual) = guard.as_mut() else { return };
    let mut started_now = false;
    if !HDMI_STARTED.load(Ordering::Relaxed) {
        if !hdmi_reachable() {
            return;
        }
        // The PHY as the firmware left it, before any mode set resets it.
        dump_hdmi_phy_and_clocks();
        // GRF_SOC_CON20 bit 6: HDMI fed by VOPB (0), not VOPL.
        soc_mmio().write32(GRF_BASE + GRF_SOC_CON20, hiword(1 << 6, 0));
        dual.start_hotplug();
        HDMI_STARTED.store(true, Ordering::Relaxed);
        let id = dual.hdmi.id();
        kprintln!("[hdmi] DW-HDMI id {:02x?}, hot-plug polling every {} ms", id, HPD_POLL_NS / 1_000_000);
        started_now = true;
    }
    // Applied only after the start above: switching to `Off` writes VOPB and the PHY. The
    // returned frame buffer is the one kept `HDMI_FB_PA` buffer, reused by the next attach.
    let changed = match persisted_hdmi_mode_if_changed() {
        Some(mode) if mode != dual.hdmi_output_mode() => {
            let _ = dual.set_hdmi_output_mode(mode);
            true
        }
        _ => false,
    };
    if started_now || changed {
        kprintln!("[hdmi] output mode: {}", dual.hdmi_output_mode().as_str());
    }
    let mut board = Dho900Board;
    match dual.poll_hotplug(&mut board, &KernelClock, |m| hdmi_fb_for(m.hactive, m.vactive)) {
        Some(HotplugEvent::Attached { mode, fb }) => {
            let b = dual.layout.virtual_bounds();
            kprintln!("[hdmi] head {} live: {}x{} @ {} mHz, fb {:#x}, desktop {}x{}", HEAD_HDMI, mode.hactive, mode.vactive, mode.refresh_mhz(), fb.bus, b.w, b.h);
        }
        Some(HotplugEvent::Detached { .. }) => kprintln!("[hdmi] head {} unplugged, VOPB in standby", HEAD_HDMI),
        // The attach already read the EDID: a second read would block up to 1.28 s again.
        Some(HotplugEvent::Failed { error, .. }) => kprintln!("[hdmi] sink not driven: {:?}", error),
        None => {}
    }
}

/// Runs the MIPI-DSI panel bring-up sequence (~360 ms datasheet sleeps) without blocking app boot.
pub fn finish_panel_on() {
    let vop = Vop::new(KernelMmio::new(VOPL_BASE));
    let vop_ver = vop.version();
    let mut dsi = Dsi::new(KernelMmio::new(DSI_BASE), KernelMmio::new(GRF_BASE));
    let dsi_ver = dsi.version();
    let mut board = Dho900Board;
    let clock = KernelClock;
    let pa = FB_PA.load(Ordering::Acquire);
    match panel_on(&mut dsi, &mut board, &clock, 900) {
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
/// Nobody wakes it: the HDMI worker sleeps on this word for one `HPD_POLL_NS` at a time.
static HDMI_SLEEP: AtomicU32 = AtomicU32::new(0);

/// Starts the HDMI hot-plug poller once, pinned to an OS core other than core 0.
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
    loop {
        {
            let _kernel = sched_arm64::critical_section();
            tick_hdmi_hotplug();
        }
        sched_arm64::futex_wait(HDMI_SLEEP.as_ptr(), 0, HPD_POLL_NS as i64);
    }
}

pub fn init(epoch: u64, boot_ms: u64, cpu_mc: Option<i32>) {
    if init_fb_early(epoch, boot_ms, cpu_mc) {
        finish_panel_on();
    }
}

/// Animates the live oscilloscope traces at ~30 FPS without blocking Ethernet OTA polling. Runs
/// on core 0: no HDMI here (`hdmi_worker`).
pub fn tick_frame() {
    if USER_OWNS_FB.load(Ordering::Acquire) || !DISP_READY.load(Ordering::Acquire) {
        return;
    }
    let now = timer::monotonic_ns();
    let last = LAST_FRAME_NS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 33_000_000 {
        return;
    }
    let owner = KERNEL_DRAW.lock();
    if !*owner { return; }
    LAST_FRAME_NS.store(now, Ordering::Relaxed);
    let st = super::dho900_hw::snapshot_ui_state();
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
