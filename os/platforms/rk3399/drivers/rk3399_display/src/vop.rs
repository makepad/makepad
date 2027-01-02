//! RK3399 video output processors. VOPL (0xff8f_0000, up to 2560x1600) and VOPB (0xff90_0000,
//! up to 4K) share one register layout; the board drives the DSI panel from VOPL and HDMI from
//! VOPB.
//!
//! Register writes land in shadow registers and take effect together at the next frame start
//! after `REG_CFG_DONE` is written, so a mode set or a flip is "write everything, then commit".
//! The frame-start interrupt (FS) is the vsync event: a flip committed before it shows from the
//! next frame on.

use crate::board::Timing;
use crate::mmio::hiword;
use makepad_os_core::drv::{Clock, Mmio};

pub const VOPL_BASE: u64 = 0xff8f_0000;
pub const VOPB_BASE: u64 = 0xff90_0000;

pub mod reg {
    pub const REG_CFG_DONE: u32 = 0x0000;
    pub const VERSION_INFO: u32 = 0x0004;
    pub const SYS_CTRL: u32 = 0x0008;
    pub const DSP_CTRL0: u32 = 0x0010;
    pub const DSP_CTRL1: u32 = 0x0014;
    pub const DSP_BG: u32 = 0x0018;
    pub const WIN0_CTRL0: u32 = 0x0030;
    pub const WIN0_CTRL1: u32 = 0x0034;
    pub const WIN0_COLOR_KEY: u32 = 0x0038;
    pub const WIN0_VIR: u32 = 0x003c;
    pub const WIN0_YRGB_MST: u32 = 0x0040;
    pub const WIN0_ACT_INFO: u32 = 0x0048;
    pub const WIN0_DSP_INFO: u32 = 0x004c;
    pub const WIN0_DSP_ST: u32 = 0x0050;
    pub const WIN0_SCL_FACTOR_YRGB: u32 = 0x0054;
    pub const WIN0_SCL_FACTOR_CBR: u32 = 0x0058;
    pub const WIN0_SCL_OFFSET: u32 = 0x005c;
    pub const WIN0_SRC_ALPHA_CTRL: u32 = 0x0060;
    pub const WIN0_DST_ALPHA_CTRL: u32 = 0x0064;
    // RK3399 TRM part 3, §3.5. WIN2 region zero on the little VOP.
    pub const WIN2_CTRL0: u32 = 0x00b0;
    pub const WIN2_VIR0_1: u32 = 0x00b8;
    pub const WIN2_MST0: u32 = 0x00c0;
    pub const WIN2_DSP_INFO0: u32 = 0x00c4;
    pub const WIN2_DSP_ST0: u32 = 0x00c8;
    pub const WIN2_SRC_ALPHA_CTRL: u32 = 0x00dc;
    pub const WIN2_DST_ALPHA_CTRL: u32 = 0x00ec;
    pub const POST_DSP_HACT_INFO: u32 = 0x0170;
    pub const POST_DSP_VACT_INFO: u32 = 0x0174;
    pub const POST_SCL_FACTOR_YRGB: u32 = 0x0178;
    pub const POST_SCL_CTRL: u32 = 0x0180;
    pub const DSP_HTOTAL_HS_END: u32 = 0x0188;
    pub const DSP_HACT_ST_END: u32 = 0x018c;
    pub const DSP_VTOTAL_VS_END: u32 = 0x0190;
    pub const DSP_VACT_ST_END: u32 = 0x0194;
    pub const INTR_EN0: u32 = 0x0280;
    pub const INTR_CLEAR0: u32 = 0x0284;
    pub const INTR_STATUS0: u32 = 0x0288;
    pub const INTR_RAW_STATUS0: u32 = 0x028c;
    pub const LINE_FLAG: u32 = 0x02a0;
}

pub mod bits {
    pub const DP_OUT_EN: u32 = 1 << 11;
    pub const HDMI_OUT_EN: u32 = 1 << 13;
    pub const EDP_OUT_EN: u32 = 1 << 14;
    pub const MIPI_OUT_EN: u32 = 1 << 15;
    pub const STANDBY: u32 = 1 << 22;
    pub const WIN_EN: u32 = 1 << 0;
    /// WIN data format field [3:1]; 0 = ARGB8888 (alpha ignored: XRGB8888).
    pub const WIN_FMT_ARGB8888: u32 = 0 << 1;
    /// Line-buffer mode [7:5]: 4 = LB_RGB_1280X8 (width <= 1280 RGB), 2 = LB_RGB_1920X5.
    pub const WIN_LB_RGB_1280X8: u32 = 4 << 5;
    pub const WIN_LB_RGB_1920X5: u32 = 2 << 5;
    pub const SCL_1X: u32 = 0x1000_1000;
    /// Interrupts (INTR_* registers, hiword masked).
    pub const INTR_FS: u32 = 1 << 0;
    /// Frame start with a changed memory start address.
    pub const INTR_FS_NEW: u32 = 1 << 1;
    pub const INTR_LINE_FLAG: u32 = 1 << 3;
    pub const INTR_BUS_ERROR: u32 = 1 << 5;
    /// A window's line buffer, or the buffer behind the overlay, ran dry: the memory reads did
    /// not keep up with the pixel clock.
    pub const INTR_WIN0_EMPTY: u32 = 1 << 6;
    pub const INTR_WIN2_EMPTY: u32 = 1 << 8;
    pub const INTR_POST_BUF_EMPTY: u32 = 1 << 11;
    /// DSP_CTRL1 [15:8]: layers 0..3 show windows 0..3, the reset order.
    pub const LAYERS_IN_ORDER: u32 = 0xe4 << 8;
    /// DSP_CTRL0 output mode [3:0]: 24-bit RGB packed at the bottom of the output bus, or 10 bits
    /// a colour, each in a lane of its own.
    pub const OUT_MODE_P888: u32 = 0;
    pub const OUT_MODE_RGB_AAA: u32 = 15;
    /// Pin polarity field: bit 0 hsync positive, bit 1 vsync positive, bit 2 data-enable negative.
    pub const POL_HSYNC_POS: u32 = 1;
    pub const POL_VSYNC_POS: u32 = 2;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Mipi,
    Hdmi,
    Edp,
    Dp,
}

impl Output {
    const fn enable_bit(self) -> u32 {
        match self {
            Output::Mipi => bits::MIPI_OUT_EN,
            Output::Hdmi => bits::HDMI_OUT_EN,
            Output::Edp => bits::EDP_OUT_EN,
            Output::Dp => bits::DP_OUT_EN,
        }
    }
    /// The HDMI transmitter takes each colour from its own lane of VOPB's 30-bit bus (TRM part 3,
    /// figure 3-15); a 24-bit packed bus would mix the colours.
    const fn out_mode(self) -> u32 {
        match self {
            Output::Hdmi => bits::OUT_MODE_RGB_AAA,
            Output::Mipi | Output::Edp | Output::Dp => bits::OUT_MODE_P888,
        }
    }
    /// Shift of the output's polarity field in DSP_CTRL1.
    const fn pol_shift(self) -> u32 {
        match self {
            Output::Hdmi => 20,
            Output::Edp => 24,
            Output::Mipi => 28,
            Output::Dp => 16,
        }
    }
}

/// The scan-out window: one XRGB8888 frame buffer at a bus address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framebuffer {
    pub bus: u32,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
}

impl Framebuffer {
    pub const fn packed(bus: u32, width: u32, height: u32) -> Self {
        Self { bus, width, height, stride_bytes: width * 4 }
    }
    /// Rows start on a GPU cache line, whatever the width.
    pub const fn gpu_aligned(bus: u32, width: u32, height: u32) -> Self {
        Self { bus, width, height, stride_bytes: (width * 4).next_multiple_of(64) }
    }
    pub const fn len(&self) -> usize {
        (self.stride_bytes * self.height) as usize
    }
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VopError {
    /// The frame buffer's bus address is not 4-byte aligned or its stride is not whole pixels.
    BadFramebuffer,
    /// No frame start within the timeout (the pixel clock is not running?).
    NoVsync,
    /// A previous shadow register set is still waiting for its frame start.
    FlipPending,
}

/// The four timing words: (HTOTAL_HS_END, HACT_ST_END, VTOTAL_VS_END, VACT_ST_END).
/// Verified on RK3399 VOPL silicon (`0x014a_000a` reset = `330 << 16 | 10`): `htotal` sits in
/// `[28:16]` and `hsync` in `[12:0]` (likewise `vtotal` / `vsync`).
pub const fn timing_words(t: &Timing) -> [u32; 4] {
    let hact_st = t.hsync + t.hbp;
    let vact_st = t.vsync + t.vbp;
    [t.htotal() << 16 | t.hsync, hact_st << 16 | (hact_st + t.hactive), t.vtotal() << 16 | t.vsync, vact_st << 16 | (vact_st + t.vactive)]
}

/// `CRU_CLKSEL_CON47` (VOPB) and `CON48` (VOPL), RK3399 TRM part 1: aclk divider - 1 in [4:0],
/// aclk source in [7:6] (0 VPLL, 1 CPLL, 2 GPLL, 3 NPLL), hclk divider - 1 (from aclk) in [12:8].
pub const VOP_CLKSEL_MASK: u16 = 0x1fdf;
const VOP_CLKSEL_DIVIDERS: u16 = 0x1f1f;
const VOP_CLKSEL_GPLL: u16 = 2 << 6;
/// The bus clocks the stock system runs both VOPs at on this board.
pub const VOP_ACLK_MAX_HZ: u64 = 400_000_000;
pub const VOP_HCLK_MAX_HZ: u64 = 100_000_000;

/// `(mask, value)` hiword writes, in order, that put a VOP's bus clocks on GPLL. The reset source
/// is VPLL, which HDMI reprograms to the pixel clock: at 148.5 MHz / 3 the 128-bit bus has little
/// left over a 1080p60 window's 498 MB/s. The dividers go to their slowest around the switch, so
/// neither clock overshoots. `None`: GPLL gives no usable rate.
pub fn vop_bus_clock_writes(gpll_hz: u64) -> Option<[(u16, u16); 3]> {
    if gpll_hz < VOP_HCLK_MAX_HZ { return None; }
    let aclk_div = gpll_hz.div_ceil(VOP_ACLK_MAX_HZ);
    let hclk_div = (gpll_hz / aclk_div).div_ceil(VOP_HCLK_MAX_HZ);
    if aclk_div > 32 { return None; }
    let dividers = (hclk_div - 1) << 8 | (aclk_div - 1);
    Some([(VOP_CLKSEL_DIVIDERS, VOP_CLKSEL_DIVIDERS), (VOP_CLKSEL_MASK & !VOP_CLKSEL_DIVIDERS, VOP_CLKSEL_GPLL), (VOP_CLKSEL_DIVIDERS, dividers as u16)])
}

/// How often a look at the VOP found one of its scan-out faults raised since the look before.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanoutFaults {
    pub post_empty: u32,
    pub win0_empty: u32,
    pub win2_empty: u32,
    pub bus_error: u32,
}

impl Timing {
    pub const fn frame_ns(self) -> u64 {
        (self.htotal() as u64 * self.vtotal() as u64 * 1_000_000_000).div_ceil(self.pixel_hz)
    }
}

pub struct Vop<M: Mmio> {
    pub m: M,
    mode: Option<Timing>,
    synchronous: bool,
    /// WIN0_CTRL0 as `set_window` wrote it.
    win0_ctrl: u32,
}

impl<M: Mmio> Vop<M> {
    pub fn new(m: M) -> Self {
        Self { m, mode: None, synchronous: false, win0_ctrl: 0 }
    }

    /// For an emulated display that applies CFG_DONE synchronously and exposes
    /// only FS. Silicon has separate bus and pixel clocks and uses [`Self::new`].
    pub fn synchronous(m: M) -> Self {
        Self { m, mode: None, synchronous: true, win0_ctrl: 0 }
    }

    pub fn version(&self) -> u32 {
        self.m.r32(reg::VERSION_INFO)
    }

    /// Display timing, output interface and polarity; leaves the VOP out of standby. Needs a
    /// `commit` to take effect.
    pub fn set_mode(&mut self, t: &Timing, out: Output) {
        let pol = (t.hsync_high as u32) * bits::POL_HSYNC_POS | (t.vsync_high as u32) * bits::POL_VSYNC_POS;
        self.m.w32(reg::DSP_CTRL0, out.out_mode());
        self.m.w32(reg::DSP_CTRL1, pol << out.pol_shift() | bits::LAYERS_IN_ORDER);
        self.m.w32(reg::DSP_BG, 0);
        let w = timing_words(t);
        self.m.w32(reg::POST_DSP_HACT_INFO, w[1]);
        self.m.w32(reg::POST_DSP_VACT_INFO, w[3]);
        self.m.w32(reg::POST_SCL_FACTOR_YRGB, bits::SCL_1X);
        self.m.w32(reg::POST_SCL_CTRL, 0);
        self.m.w32(reg::DSP_HTOTAL_HS_END, w[0]);
        self.m.w32(reg::DSP_HACT_ST_END, w[1]);
        self.m.w32(reg::DSP_VTOTAL_VS_END, w[2]);
        self.m.w32(reg::DSP_VACT_ST_END, w[3]);
        // Line flag at the first active line.
        self.m.w32(reg::LINE_FLAG, t.vsync + t.vbp);
        self.m.w32(reg::SYS_CTRL, out.enable_bit());
        self.mode = Some(*t);
    }

    /// WIN0 showing `fb` at the top left of the active area.
    pub fn set_window(&mut self, fb: &Framebuffer) -> Result<(), VopError> {
        if fb.bus % 4 != 0 || fb.stride_bytes % 4 != 0 || fb.stride_bytes < fb.width * 4 {
            return Err(VopError::BadFramebuffer);
        }
        let t = self.mode.unwrap_or(Timing::PANEL_1024X600);
        let size = (fb.height - 1) << 16 | (fb.width - 1);
        let lb_mode = if fb.width <= 1280 { bits::WIN_LB_RGB_1280X8 } else { bits::WIN_LB_RGB_1920X5 };
        self.m.w32(reg::WIN0_CTRL1, 0);
        self.m.w32(reg::WIN0_COLOR_KEY, 0);
        self.m.w32(reg::WIN0_VIR, fb.stride_bytes / 4);
        self.m.w32(reg::WIN0_YRGB_MST, fb.bus);
        self.m.w32(reg::WIN0_ACT_INFO, size);
        self.m.w32(reg::WIN0_DSP_INFO, size);
        self.m.w32(reg::WIN0_DSP_ST, (t.vsync + t.vbp) << 16 | (t.hsync + t.hbp));
        self.m.w32(reg::WIN0_SCL_FACTOR_YRGB, bits::SCL_1X);
        self.m.w32(reg::WIN0_SCL_FACTOR_CBR, bits::SCL_1X);
        self.m.w32(reg::WIN0_SCL_OFFSET, 0);
        self.m.w32(reg::WIN0_SRC_ALPHA_CTRL, 0);
        self.m.w32(reg::WIN0_DST_ALPHA_CTRL, 0);
        self.win0_ctrl = bits::WIN_FMT_ARGB8888 | lb_mode | bits::WIN_EN;
        self.m.w32(reg::WIN0_CTRL0, self.win0_ctrl);
        Ok(())
    }

    /// WIN0 on or off from the next frame start, as [`Self::set_window`] left it otherwise. Off, it
    /// reads no memory and the background shows; the display timing runs on.
    pub fn enable_window(&self, on: bool) {
        self.m.w32(reg::WIN0_CTRL0, if on { self.win0_ctrl } else { self.win0_ctrl & !bits::WIN_EN });
        self.commit();
    }

    /// Stage a premultiplied BGRA8 layer on WIN2 above WIN0. All writes are shadowed,
    /// so both planes can be made visible with the same commit.
    pub fn set_overlay(&self, fb: Option<&Framebuffer>, [x, y]: [u32; 2]) -> Result<(), VopError> {
        let Some(fb) = fb else {
            self.m.w32(reg::WIN2_CTRL0, 0);
            return Ok(());
        };
        let t = self.mode.unwrap_or(Timing::PANEL_1024X600);
        if fb.bus == 0 || fb.bus % 8 != 0 || fb.stride_bytes % 8 != 0
            || !(1..=t.hactive.saturating_sub(x).min(4096)).contains(&fb.width)
            || !(1..=t.vactive.saturating_sub(y).min(4096)).contains(&fb.height)
            || !(fb.width..=0xffff).contains(&(fb.stride_bytes / 4))
            || u64::from(fb.bus) + u64::from(fb.stride_bytes) * u64::from(fb.height) > 1 << 32
        {
            return Err(VopError::BadFramebuffer);
        }
        // Keep the output polarities.
        self.m.w32(reg::DSP_CTRL1, (self.m.r32(reg::DSP_CTRL1) & !0xff00) | bits::LAYERS_IN_ORDER);
        self.m.w32(reg::WIN2_VIR0_1, fb.stride_bytes / 4);
        self.m.w32(reg::WIN2_MST0, fb.bus);
        self.m.w32(reg::WIN2_DSP_INFO0, (fb.height - 1) << 16 | (fb.width - 1));
        self.m.w32(reg::WIN2_DSP_ST0, (t.vsync + t.vbp + y) << 16 | (t.hsync + t.hbp + x));
        // Source contribution one, per-pixel alpha, destination one minus source alpha.
        self.m.w32(reg::WIN2_SRC_ALPHA_CTRL, 1 << 6 | 1 << 3 | 1);
        self.m.w32(reg::WIN2_DST_ALPHA_CTRL, 3 << 6);
        self.m.w32(reg::WIN2_CTRL0, 1 << 4 | bits::WIN_EN);
        Ok(())
    }

    /// Latches every shadow register at the next frame start (RK3399 `REG_CFG_DONE` is hiword-masked
    /// across all 16 load-enable bits: global, win0..3, hwc, wb, and dsp timing).
    pub fn commit(&self) {
        self.m.w32(reg::REG_CFG_DONE, 0xffff_ffff);
    }

    /// Page flip: the next frame scans `bus`.
    pub fn flip(&self, bus: u32) -> Result<(), VopError> {
        if bus % 4 != 0 {
            return Err(VopError::BadFramebuffer);
        }
        self.m.w32(reg::WIN0_YRGB_MST, bus);
        self.commit();
        Ok(())
    }

    pub fn standby(&self, on: bool) {
        let s = self.m.r32(reg::SYS_CTRL);
        self.m.w32(reg::SYS_CTRL, if on { s | bits::STANDBY } else { s & !bits::STANDBY });
    }

    /// Frame-start interrupt on (for an IRQ-driven vsync); clears a stale one first.
    pub fn enable_vsync_irq(&self) {
        self.m.w32(reg::INTR_CLEAR0, hiword(bits::INTR_FS, bits::INTR_FS));
        self.m.w32(reg::INTR_EN0, hiword(bits::INTR_FS | bits::INTR_BUS_ERROR, bits::INTR_FS | bits::INTR_BUS_ERROR));
    }

    /// Takes a pending frame start (IRQ handler or poll). Returns whether there was one.
    pub fn take_vsync(&self) -> bool {
        if self.m.r32(reg::INTR_RAW_STATUS0) & bits::INTR_FS == 0 {
            return false;
        }
        self.m.w32(reg::INTR_CLEAR0, hiword(bits::INTR_FS, bits::INTR_FS));
        true
    }

    pub fn wait_vsync(&self, clock: &impl Clock, timeout_ns: u64) -> Result<(), VopError> {
        self.take_vsync();
        if self.wait_frame_event(clock, timeout_ns, || self.take_vsync()) {
            Ok(())
        } else {
            Err(VopError::NoVsync)
        }
    }

    /// Mode changes also restart clocks and recover from failed commits. A late
    /// FS_NEW may describe the abandoned commit, so require two distinct starts
    /// before making the old buffer available again.
    pub(crate) fn commit_mode(&self, clock: &impl Clock, timeout_ns: u64) -> Result<(), VopError> {
        self.clear_frame_events();
        self.commit();
        let mut saw_fs = false;
        if self.wait_frame_event(clock, timeout_ns, || self.take_vsync() && core::mem::replace(&mut saw_fs, true)) {
            Ok(())
        } else {
            Err(VopError::NoVsync)
        }
    }

    /// Sleep for at most a frame at a time. A stopped clock must never hold a worker.
    fn wait_frame_event(&self, clock: &impl Clock, timeout_ns: u64, mut event: impl FnMut() -> bool) -> bool {
        let period = self.mode.unwrap_or(Timing::PANEL_1024X600).frame_ns();
        let start = clock.now_ns();
        while !event() {
            let now = clock.now_ns();
            let left = timeout_ns.saturating_sub(now.wrapping_sub(start));
            if left == 0 { return false; }
            clock.wait(period.min(left));
            if clock.now_ns() == now { return event(); }
        }
        true
    }

    /// Takes the scan-out faults raised since the last call and adds them to `seen`.
    pub fn take_faults(&self, seen: &mut ScanoutFaults) {
        let faults = bits::INTR_POST_BUF_EMPTY | bits::INTR_WIN0_EMPTY | bits::INTR_WIN2_EMPTY | bits::INTR_BUS_ERROR;
        let raised = self.m.r32(reg::INTR_RAW_STATUS0) & faults;
        if raised == 0 { return; }
        self.m.w32(reg::INTR_CLEAR0, hiword(raised, raised));
        seen.post_empty += u32::from(raised & bits::INTR_POST_BUF_EMPTY != 0);
        seen.win0_empty += u32::from(raised & bits::INTR_WIN0_EMPTY != 0);
        seen.win2_empty += u32::from(raised & bits::INTR_WIN2_EMPTY != 0);
        seen.bus_error += u32::from(raised & bits::INTR_BUS_ERROR != 0);
    }

    pub(crate) fn clear_frame_events(&self) {
        let flags = bits::INTR_FS | bits::INTR_FS_NEW;
        self.m.w32(reg::INTR_CLEAR0, hiword(flags, flags));
    }

    /// With a v3 VOP the APB writes and display clock are asynchronous. FS_NEW proves a
    /// changed address was latched. If the address did not change (e.g. hiding WIN2), the
    /// first FS can straddle the commit and only the following FS is unambiguous.
    pub(crate) fn take_flip(&self, saw_fs: &mut bool) -> bool {
        let status = self.m.r32(reg::INTR_RAW_STATUS0) & (bits::INTR_FS | bits::INTR_FS_NEW);
        if status == 0 { return false; }
        self.m.w32(reg::INTR_CLEAR0, hiword(status, status));
        status & bits::INTR_FS_NEW != 0 || core::mem::replace(saw_fs, true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipOutcome {
    Flipped { presented_idx: usize, next_draw_idx: usize },
    DeferredTimeout { kept_draw_idx: usize, pending_idx: usize },
}

/// Strict single-pending-flip triple-buffer swapchain for RK3399 VOPL.
///
/// The draw index is always distinct from both scanning and pending. An overlay-only
/// commit keeps WIN0 unchanged and records its scanning index as pending.
/// Neither `scanning` nor `pending` is ever handed back as `draw` until a post-commit `FS`
/// proves `pending` has latched into VOPL's active scanout register.
pub struct VopSwapchain {
    bus: [u32; 3],
    scanning: usize,
    pending: Option<usize>,
    draw: usize,
    draw_ready: bool,
    saw_fs: bool,
    timeouts: u64,
}

impl VopSwapchain {
    pub const FLIP_TIMEOUT_NS: u64 = 3 * Timing::PANEL_1024X600.frame_ns();

    pub fn new(bus: [u32; 3]) -> Result<Self, VopError> {
        if bus.iter().any(|&a| a == 0 || a % 4 != 0)
            || bus[0] == bus[1]
            || bus[1] == bus[2]
            || bus[0] == bus[2]
        {
            return Err(VopError::BadFramebuffer);
        }
        Ok(Self { bus, scanning: 0, pending: None, draw: 1, draw_ready: false, saw_fs: false, timeouts: 0 })
    }

    pub const fn draw_idx(&self) -> usize { self.draw }
    pub const fn draw_bus(&self) -> u32 { self.bus[self.draw] }
    pub const fn scanning_idx(&self) -> usize { self.scanning }
    pub const fn pending_idx(&self) -> Option<usize> { self.pending }
    pub const fn last_presented_idx(&self) -> usize {
        match self.pending {
            Some(p) => p,
            None => self.scanning,
        }
    }
    pub fn clear_draw_ready(&mut self) { self.draw_ready = false; }
    pub const fn timeouts(&self) -> u64 { self.timeouts }

    /// Reap at most one flip. A frame event with no outstanding commit owns no buffer.
    pub fn poll_latched<M: Mmio>(&mut self, vop: &Vop<M>) -> bool {
        let Some(p) = self.pending else { return false };
        if !vop.take_flip(&mut self.saw_fs) { return false; }
        self.scanning = p;
        self.pending = None;
        true
    }

    fn arm<M: Mmio>(&mut self, vop: &Vop<M>, presented: usize) {
        self.saw_fs = vop.synchronous;
        vop.clear_frame_events();
        vop.commit();
        self.pending = Some(presented);
    }

    /// Commit only WIN2. The caller retains the old plane until poll_latched succeeds.
    pub fn arm_overlay<M: Mmio>(&mut self, vop: &Vop<M>, fb: Option<&Framebuffer>, origin: [u32; 2]) -> Result<(), VopError> {
        if self.pending.is_some() { return Err(VopError::FlipPending); }
        vop.set_overlay(fb, origin)?;
        self.arm(vop, self.scanning);
        Ok(())
    }

    /// Presents the finished frame in `fb[self.draw]` (call ONLY after Mali JS0 L2-flushed it).
    pub fn present_frame<M: Mmio>(
        &mut self,
        vop: &Vop<M>,
        clock: &impl Clock,
        timeout_ns: u64,
    ) -> Result<FlipOutcome, VopError> {
        if self.pending.is_some() && !vop.wait_frame_event(clock, timeout_ns, || self.poll_latched(vop)) {
            self.draw_ready = true;
            if timeout_ns != 0 { self.timeouts += 1; }
            return Ok(FlipOutcome::DeferredTimeout {
                kept_draw_idx: self.draw,
                pending_idx: self.pending.unwrap(),
            });
        }
        Ok(self.commit_draw(vop))
    }

    /// Optional worker-idle non-blocking promotion if a previous `DeferredTimeout` left `fb[draw]`
    /// completed and VOPL later resumed producing `FS`. Call ONLY when JS0 is not writing `fb[draw]`.
    pub fn try_flush_deferred<M: Mmio>(
        &mut self,
        vop: &Vop<M>,
        _clock: &impl Clock,
    ) -> Result<Option<FlipOutcome>, VopError> {
        if !self.draw_ready || self.pending.is_some() && !self.poll_latched(vop) {
            return Ok(None);
        }
        Ok(Some(self.commit_draw(vop)))
    }

    fn commit_draw<M: Mmio>(&mut self, vop: &Vop<M>) -> FlipOutcome {
        let presented = self.draw;
        vop.m.w32(reg::WIN0_YRGB_MST, self.bus[presented]);
        self.arm(vop, presented);
        self.draw = 3 - self.scanning - presented;
        self.draw_ready = false;
        FlipOutcome::Flipped { presented_idx: presented, next_draw_idx: self.draw }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::sim::{FakeClock, RegSim};

    #[test]
    fn panel_and_hdmi_timing_words() {
        assert_eq!(timing_words(&Timing::PANEL_1024X600), [1084 << 16 | 20, 40 << 16 | 1064, 644 << 16 | 4, 14 << 16 | 614]);
        assert_eq!(timing_words(&Timing::CEA_1080P60), [2200 << 16 | 44, 192 << 16 | 2112, 1125 << 16 | 5, 41 << 16 | 1121]);
    }

    #[test]
    fn mode_window_commit_and_flip() {
        let s = RegSim::new();
        let mut v = Vop::new(s.clone());
        v.set_mode(&Timing::PANEL_1024X600, Output::Mipi);
        let fb = Framebuffer::packed(0x3000_0000, 1024, 600);
        v.set_window(&fb).unwrap();
        v.commit();
        assert_eq!(s.get(reg::SYS_CTRL), bits::MIPI_OUT_EN, "MIPI out, not in standby");
        assert_eq!(s.get(reg::DSP_CTRL0), 0, "24-bit RGB to the panel");
        assert_eq!(s.get(reg::DSP_CTRL1), 0xe400, "panel syncs are active low, each layer its own window");
        assert_eq!((s.get(reg::WIN0_VIR), s.get(reg::WIN0_ACT_INFO), s.get(reg::WIN0_DSP_ST)), (1024, 599 << 16 | 1023, 14 << 16 | 40));
        assert_eq!(s.get(reg::WIN0_CTRL0), bits::WIN_LB_RGB_1280X8 | 1, "WIN0 on, XRGB8888, LB_RGB_1280X8");
        assert_eq!(s.writes().last(), Some(&(reg::REG_CFG_DONE, 0xffff_ffff)), "commit is the last write");
        assert_eq!(fb.len(), 1024 * 600 * 4);

        s.clear_log();
        v.flip(0x3100_0000).unwrap();
        assert_eq!(s.writes(), vec![(reg::WIN0_YRGB_MST, 0x3100_0000), (reg::REG_CFG_DONE, 0xffff_ffff)]);
        assert_eq!(v.flip(0x3100_0002), Err(VopError::BadFramebuffer));
        assert_eq!(v.set_window(&Framebuffer { bus: 0, width: 10, height: 10, stride_bytes: 20 }), Err(VopError::BadFramebuffer));

        let mut h = Vop::new(RegSim::new());
        h.set_mode(&Timing::CEA_1080P60, Output::Hdmi);
        assert_eq!(h.m.get(reg::DSP_CTRL1), 3 << 20 | 0xe400, "HDMI with positive syncs");
        assert_eq!(h.m.get(reg::DSP_CTRL0), 15, "a lane a colour to the HDMI transmitter");
        h.set_window(&Framebuffer::gpu_aligned(0x2000_0000, 1366, 768)).unwrap();
        assert_eq!((h.m.get(reg::WIN0_VIR), h.m.get(reg::WIN0_ACT_INFO)), (1376, 767 << 16 | 1365), "rows padded, the padding not shown");
        assert_eq!(Framebuffer::gpu_aligned(0, 1920, 1080), Framebuffer::packed(0, 1920, 1080));
        h.standby(true);
        assert_eq!(h.m.get(reg::SYS_CTRL), bits::HDMI_OUT_EN | bits::STANDBY);
    }

    #[test]
    fn win2_commits_premultiplied_pixels_without_touching_win0() {
        let v = Vop::new(RegSim::new());
        v.m.set(reg::DSP_CTRL1, 1 << 28);
        let mut sc = VopSwapchain::new(FBS).unwrap();
        let fb = Framebuffer::packed(0x3400_0000, 1024, 600);
        assert_eq!(v.set_overlay(Some(&Framebuffer { bus: fb.bus + 4, ..fb }), [0, 0]), Err(VopError::BadFramebuffer));
        assert_eq!(v.set_overlay(Some(&Framebuffer { width: 0, ..fb }), [0, 0]), Err(VopError::BadFramebuffer));
        assert!(v.m.writes().is_empty());
        assert_eq!(v.set_overlay(Some(&fb), [1, 0]), Err(VopError::BadFramebuffer));
        let panel = Framebuffer { width: 80, height: 51, ..fb };
        v.set_overlay(Some(&panel), [31, 12]).unwrap();
        assert_eq!(v.m.get(reg::WIN2_DSP_ST0), 26 << 16 | 71);
        assert_eq!(v.m.get(reg::WIN2_DSP_INFO0), 50 << 16 | 79);
        sc.arm_overlay(&v, Some(&fb), [0, 0]).unwrap();
        assert_eq!(sc.pending_idx(), Some(0));
        assert_eq!(v.m.get(reg::DSP_CTRL1), 1 << 28 | 0xe400);
        assert_eq!(v.m.get(reg::WIN2_CTRL0), 0x11);
        assert_eq!(v.m.get(reg::WIN2_VIR0_1), 1024);
        assert_eq!(v.m.get(reg::WIN2_MST0), fb.bus);
        assert_eq!(v.m.get(reg::WIN2_DSP_INFO0), 599 << 16 | 1023);
        assert_eq!(v.m.get(reg::WIN2_DSP_ST0), 14 << 16 | 40);
        assert_eq!(v.m.get(reg::WIN2_SRC_ALPHA_CTRL), 0x49);
        assert_eq!(v.m.get(reg::WIN2_DST_ALPHA_CTRL), 0xc0);
        assert!(v.m.writes().iter().all(|(reg, _)| *reg != reg::WIN0_YRGB_MST));
        assert_eq!(v.m.writes().last(), Some(&(reg::REG_CFG_DONE, 0xffff_ffff)));
        assert_eq!(sc.arm_overlay(&v, None, [0, 0]), Err(VopError::FlipPending));
        v.m.set(reg::INTR_RAW_STATUS0, bits::INTR_FS_NEW | bits::INTR_FS);
        assert!(sc.poll_latched(&v));
        assert_eq!((sc.scanning_idx(), sc.draw_idx()), (0, 1));
        sc.arm_overlay(&v, None, [0, 0]).unwrap();
        assert_eq!(v.m.get(reg::WIN2_CTRL0), 0);
        v.m.set(reg::INTR_RAW_STATUS0, bits::INTR_FS);
        assert!(!sc.poll_latched(&v), "unqualified FS can straddle the commit");
        v.m.set(reg::INTR_RAW_STATUS0, bits::INTR_FS);
        assert!(sc.poll_latched(&v));
    }

    #[test]
    fn vop_bus_clocks_leave_the_pixel_clock_pll_without_overshooting() {
        // The reset value on a VPLL at 148.5 MHz, stock's value, and one on the 68 MHz CPLL.
        for start in [0x0102u32, 0x0381, 0x0140] {
            let mut con = start;
            for (mask, value) in vop_bus_clock_writes(800_000_000).unwrap() {
                con = crate::mmio::apply_hiword(con, hiword(u32::from(mask), u32::from(value)));
                let source = [148_500_000u64, 68_000_000, 800_000_000, 600_000_000][(con >> 6 & 3) as usize];
                let aclk = source / u64::from((con & 0x1f) + 1);
                let hclk = aclk / u64::from((con >> 8 & 0x1f) + 1);
                assert!(aclk <= VOP_ACLK_MAX_HZ && hclk <= VOP_HCLK_MAX_HZ, "{start:#x}: {con:#x}");
            }
            assert_eq!(con, 0x0381, "GPLL / 2 = 400 MHz, / 4 = 100 MHz");
        }
        assert_eq!(vop_bus_clock_writes(594_000_000).unwrap()[2].1, 0x0201, "297 MHz, 99 MHz");
        assert_eq!((vop_bus_clock_writes(0), vop_bus_clock_writes(24_000_000)), (None, None), "GPLL off or in slow mode");
    }

    #[test]
    fn scanout_faults_are_counted_once_and_leave_the_frame_events() {
        let v = Vop::new(RegSim::new());
        v.m.on_write(|r, off, w| {
            if off == reg::INTR_CLEAR0 {
                r.set(reg::INTR_RAW_STATUS0, r.get(reg::INTR_RAW_STATUS0) & !(w >> 16 & w));
            }
            false
        });
        let mut seen = ScanoutFaults::default();
        v.m.set(reg::INTR_RAW_STATUS0, bits::INTR_FS | 1 << 4 | 1 << 6 | 1 << 8 | 1 << 11);
        v.take_faults(&mut seen);
        v.take_faults(&mut seen);
        assert_eq!(seen, ScanoutFaults { post_empty: 1, win0_empty: 1, win2_empty: 1, bus_error: 0 });
        assert_eq!(v.m.get(reg::INTR_RAW_STATUS0), bits::INTR_FS | 1 << 4, "a frame start and line flag 1 stay");
        v.m.set(reg::INTR_RAW_STATUS0, bits::INTR_BUS_ERROR);
        v.take_faults(&mut seen);
        assert_eq!(seen.bus_error, 1);
    }

    #[test]
    fn vsync_is_taken_once_and_times_out_without_a_clock() {
        let s = RegSim::new();
        // Frame start raised every 3rd status read; INTR_CLEAR0 clears with its hiword mask.
        s.on_read(|r, off| {
            if off == reg::INTR_RAW_STATUS0 {
                let n = r.get(0x1000) + 1;
                r.set(0x1000, n);
                if n % 3 == 0 {
                    r.set(off, r.get(off) | bits::INTR_FS);
                }
            }
            None
        });
        s.on_write(|r, off, v| {
            if off == reg::INTR_CLEAR0 {
                let m = v >> 16;
                r.set(reg::INTR_RAW_STATUS0, r.get(reg::INTR_RAW_STATUS0) & !(m & v));
            }
            false
        });
        let v = Vop::new(s.clone());
        v.enable_vsync_irq();
        assert_eq!(s.get(reg::INTR_EN0), 0x0021_0021);
        let clock = FakeClock::default();
        assert_eq!(v.wait_vsync(&clock, 20_000_000), Ok(()));
        assert_eq!(s.get(reg::INTR_RAW_STATUS0) & 1, 0, "cleared");
        let dead = Vop::new(RegSim::new());
        assert_eq!(dead.wait_vsync(&clock, 20_000_000), Err(VopError::NoVsync));
    }
    use alloc::rc::Rc;
    use core::cell::RefCell;

    const PANEL_PERIOD_NS: u64 = Timing::PANEL_1024X600.frame_ns();
    const FBS: [u32; 3] = [0x3000_0000, 0x3100_0000, 0x3200_0000];

    struct VopHwState {
        now_ns: u64,
        frame_period_ns: Option<u64>,
        next_fs_ns: u64,
        shadow_mst: u32,
        active_mst: u32,
        cfg_done_armed: bool,
        cfg_done_visible_at_ns: u64,
        intr_raw: u32,
        pending_flags: u32,
        pending_fs_irq_at_ns: Option<u64>,
        mst_writes: u64,
        cfg_done_writes: u64,
        /// Injects an FS right after WIN0_YRGB_MST write, strictly BEFORE REG_CFG_DONE.
        inject_fs_on_mst_write: bool,
        /// Injects an FS at +50 ns after REG_CFG_DONE write, BEFORE the +100 ns dclk CDC visibility.
        inject_fs_during_cdc: bool,
        /// Injects a latching FS at +500 ns (after CDC visibility).
        inject_fs_after_commit: bool,
        max_wait_ns: u64,
    }

    impl VopHwState {
        fn new(initial_active: u32, period_ns: Option<u64>) -> Rc<RefCell<Self>> {
            Rc::new(RefCell::new(Self {
                now_ns: 0,
                frame_period_ns: period_ns,
                next_fs_ns: period_ns.unwrap_or(u64::MAX),
                shadow_mst: initial_active,
                active_mst: initial_active,
                cfg_done_armed: false,
                cfg_done_visible_at_ns: 0,
                intr_raw: 0,
                pending_flags: 0,
                pending_fs_irq_at_ns: None,
                mst_writes: 0,
                cfg_done_writes: 0,
                inject_fs_on_mst_write: false,
                inject_fs_during_cdc: false,
                inject_fs_after_commit: false,
                max_wait_ns: u64::MAX,
            }))
        }

        fn flush_due_irq(&mut self) {
            if self.pending_fs_irq_at_ns.is_some_and(|t| t <= self.now_ns) {
                self.intr_raw |= self.pending_flags;
                self.pending_fs_irq_at_ns = None;
            }
        }

        fn fire_fs_at(&mut self, t: u64, immediate_irq: bool) {
            let mut flags = bits::INTR_FS;
            if self.cfg_done_armed && t >= self.cfg_done_visible_at_ns {
                if self.active_mst != self.shadow_mst { flags |= bits::INTR_FS_NEW; }
                self.active_mst = self.shadow_mst;
                self.cfg_done_armed = false;
            }
            if immediate_irq {
                self.intr_raw |= flags;
                self.pending_fs_irq_at_ns = None;
            } else {
                if self.pending_fs_irq_at_ns.is_some() {
                    self.intr_raw |= self.pending_flags;
                }
                self.pending_flags = flags;
                self.pending_fs_irq_at_ns = Some(t + 50); // 50 ns dclk -> hclk CDC
            }
        }

        fn advance_to(&mut self, target: u64) {
            loop {
                let irq_t = self.pending_fs_irq_at_ns.unwrap_or(u64::MAX);
                let fs_t = self.next_fs_ns;
                let earliest = irq_t.min(fs_t);
                if earliest > target {
                    break;
                }
                if irq_t <= fs_t {
                    self.intr_raw |= self.pending_flags;
                    self.pending_fs_irq_at_ns = None;
                } else {
                    self.fire_fs_at(fs_t, false);
                    self.next_fs_ns = match self.frame_period_ns {
                        Some(p) => fs_t.saturating_add(p),
                        None => u64::MAX,
                    };
                }
            }
            self.now_ns = target;
        }
    }

    #[derive(Clone)]
    struct MockVopHw(Rc<RefCell<VopHwState>>);

    impl Mmio for MockVopHw {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 {
            let mut st = self.0.borrow_mut();
            st.flush_due_irq();
            match off {
                reg::REG_CFG_DONE => 0,                  // WO on silicon
                reg::WIN0_YRGB_MST => st.shadow_mst,     // adversarial: shadow, NOT active
                reg::INTR_RAW_STATUS0 => st.intr_raw,
                _ => 0,
            }
        }
        fn w8(&self, off: u32, v: u8) { self.w32(off, u32::from(v)) }
        fn w16(&self, off: u32, v: u16) { self.w32(off, u32::from(v)) }
        fn w32(&self, off: u32, v: u32) {
            let mut st = self.0.borrow_mut();
            st.flush_due_irq();
            match off {
                reg::WIN0_YRGB_MST => {
                    st.shadow_mst = v;
                    st.mst_writes += 1;
                    if st.inject_fs_on_mst_write {
                        st.inject_fs_on_mst_write = false;
                        let t = st.now_ns;
                        st.fire_fs_at(t, true); // FS strictly BEFORE REG_CFG_DONE!
                    }
                }
                reg::REG_CFG_DONE => {
                    if ((v >> 16) & v & 0x3) != 0 {
                        st.cfg_done_armed = true;
                        st.cfg_done_visible_at_ns = st.now_ns + 100; // 100 ns hclk -> dclk CDC
                        st.cfg_done_writes += 1;
                        if st.inject_fs_during_cdc {
                            st.inject_fs_during_cdc = false;
                            st.next_fs_ns = st.now_ns + 50; // fires BEFORE cfg_done reaches dclk
                        } else if st.inject_fs_after_commit {
                            st.inject_fs_after_commit = false;
                            st.next_fs_ns = st.now_ns + 500;
                        }
                    }
                }
                reg::INTR_CLEAR0 => {
                    st.intr_raw &= !((v >> 16) & v);
                }
                _ => {}
            }
        }
    }

    impl Clock for MockVopHw {
        fn now_ns(&self) -> u64 { self.0.borrow().now_ns }
        fn wait(&self, ns: u64) {
            let mut st = self.0.borrow_mut();
            let target = st.now_ns.saturating_add(ns.min(st.max_wait_ns));
            st.advance_to(target);
        }
    }

    fn assert_draw_safe(sc: &VopSwapchain, hw: &MockVopHw) {
        let st = hw.0.borrow();
        let draw = sc.draw_bus();
        assert_ne!(draw, st.active_mst, "JS0 target must never alias active VOPL scanout");
        if st.cfg_done_armed {
            assert_ne!(draw, st.shadow_mst, "JS0 target must never alias armed VOPL shadow");
        }
    }

    #[test]
    fn race_fs_before_cfg_done_never_releases_active_fb_early() {
        let hw = MockVopHw(VopHwState::new(FBS[0], Some(PANEL_PERIOD_NS)));
        hw.0.borrow_mut().inject_fs_on_mst_write = true;
        let vop = Vop::new(hw.clone());
        let mut sc = VopSwapchain::new(FBS).unwrap();

        // Frame 1 renders into fb[1] while VOPL scans fb[0].
        assert_eq!(sc.draw_bus(), FBS[1]);
        assert_draw_safe(&sc, &hw);

        // Present fb[1]: injected FS fires BETWEEN WIN0_YRGB_MST and REG_CFG_DONE!
        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 1, next_draw_idx: 2 })
        );
        // VOPL is STILL scanning fb[0]; pre-commit FS was cleared and must NOT latch fb[1].
        assert_eq!(hw.0.borrow().active_mst, FBS[0]);
        assert!(hw.0.borrow().cfg_done_armed);
        assert!(!sc.poll_latched(&vop), "spurious pre-REG_CFG_DONE FS must not be consumed");
        // Next JS0 target is fb[2] — strictly disjoint from active fb[0] and pending fb[1].
        assert_eq!(sc.draw_bus(), FBS[2]);
        assert_draw_safe(&sc, &hw);

        // Frame 2 finishes into fb[2]; present waits for the true post-commit FS to latch fb[1].
        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 2, next_draw_idx: 0 })
        );
        // Only AFTER VOPL latched fb[1] is fb[0] returned to JS0!
        assert_eq!(hw.0.borrow().active_mst, FBS[1]);
        assert_eq!(sc.draw_bus(), FBS[0]);
        assert_draw_safe(&sc, &hw);
    }

    #[test]
    fn frame_start_across_the_clock_boundary_requires_an_actual_latch() {
        // Part A: FS fires in dclk 50 ns after REG_CFG_DONE write (misses 100 ns CDC),
        // IRQ reaches hclk at 100 ns. The address-change event is still absent.
        let hw = MockVopHw(VopHwState::new(FBS[0], Some(PANEL_PERIOD_NS)));
        hw.0.borrow_mut().inject_fs_during_cdc = true;
        hw.0.borrow_mut().max_wait_ns = 40;
        let vop = Vop::new(hw.clone());
        let mut sc = VopSwapchain::new(FBS).unwrap();

        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 1, next_draw_idx: 2 })
        );
        assert_eq!(hw.0.borrow().active_mst, FBS[0], "CDC-missed FS did not latch fb[1]");
        assert_eq!(hw.now_ns(), 0, "commit must not wait");
        hw.0.borrow_mut().max_wait_ns = u64::MAX;
        hw.wait(100);
        assert!(!sc.poll_latched(&vop), "late pre-commit FS cannot free the scanning FB");
        assert_draw_safe(&sc, &hw);

        // Part B: a latching FS at +500 ns must be observed without waiting another frame.
        hw.0.borrow_mut().inject_fs_after_commit = true;
        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 2, next_draw_idx: 0 })
        );
        hw.wait(550);
        assert_eq!(hw.0.borrow().active_mst, FBS[2]);
        assert!(sc.poll_latched(&vop), "the first valid FS was preserved");
        assert!(!sc.poll_latched(&vop));
        assert_draw_safe(&sc, &hw);

        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 0, next_draw_idx: 1 })
        );
        assert_eq!(sc.timeouts(), 0);
        assert_draw_safe(&sc, &hw);

        hw.0.borrow_mut().max_wait_ns = 0;
        let next_frame = hw.now_ns() + PANEL_PERIOD_NS + 50;
        hw.0.borrow_mut().advance_to(next_frame);
        assert!(sc.poll_latched(&vop));
        let armed = sc.draw_idx();
        sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS).unwrap();
        assert_eq!(sc.pending_idx(), Some(armed), "a stalled clock cannot undo CFG_DONE");
        assert!(!sc.poll_latched(&vop));
        assert_draw_safe(&sc, &hw);
        hw.0.borrow_mut().max_wait_ns = u64::MAX;
        hw.wait(PANEL_PERIOD_NS + 50);
        assert_eq!(hw.0.borrow().active_mst, FBS[armed]);
        assert!(sc.poll_latched(&vop), "resuming retains the address change event");
        assert!(!sc.poll_latched(&vop));
    }

    #[test]
    fn timeout_keeps_owned_draw_buffer_without_clobbering_pending_and_recovers() {
        let hw = MockVopHw(VopHwState::new(FBS[0], None)); // halted VOPL: zero FS pulses
        let vop = Vop::new(hw.clone());
        let mut sc = VopSwapchain::new(FBS).unwrap();

        // Frame 1 commits fb[1], leaving fb[2] exclusively owned.
        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 1, next_draw_idx: 2 })
        );
        let (mst_w, cfg_w) = {
            let st = hw.0.borrow();
            (st.mst_writes, st.cfg_done_writes)
        };

        assert_eq!(sc.present_frame(&vop, &hw, 0),
            Ok(FlipOutcome::DeferredTimeout { kept_draw_idx: 2, pending_idx: 1 }));
        assert_eq!(sc.timeouts(), 0, "a nonblocking offer has no deadline");
        // 3 consecutive frames time out: VOPL is untouched and draw stays safely on fb[2].
        for n in 1..=3 {
            assert_draw_safe(&sc, &hw);
            assert_eq!(
                sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
                Ok(FlipOutcome::DeferredTimeout { kept_draw_idx: 2, pending_idx: 1 })
            );
            assert_eq!(sc.draw_bus(), FBS[2]);
            assert_eq!(sc.timeouts(), n);
            let st = hw.0.borrow();
            assert_eq!((st.mst_writes, st.cfg_done_writes), (mst_w, cfg_w));
            assert_eq!(st.active_mst, FBS[0]);
        }

        // VOPL resumes and emits FS -> latches fb[1]; deferred fb[2] promotes cleanly, fb[0] freed.
        {
            let mut st = hw.0.borrow_mut();
            let t = st.now_ns;
            st.fire_fs_at(t, true);
        }
        assert_eq!(hw.0.borrow().active_mst, FBS[1]);
        assert_eq!(
            sc.try_flush_deferred(&vop, &hw),
            Ok(Some(FlipOutcome::Flipped { presented_idx: 2, next_draw_idx: 0 }))
        );
        assert_eq!(sc.scanning_idx(), 1);
        assert_eq!(sc.pending_idx(), Some(2));
        assert_eq!(sc.draw_bus(), FBS[0]);
        assert_draw_safe(&sc, &hw);
    }
}
