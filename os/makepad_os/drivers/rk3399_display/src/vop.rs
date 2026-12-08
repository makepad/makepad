//! RK3399 video output processors. VOPL (0xff8f_0000, up to 2560x1600) and VOPB (0xff90_0000,
//! up to 4K) share one register layout; the board drives the DSI panel from VOPL and HDMI from
//! VOPB.
//!
//! Register writes land in shadow registers and take effect together at the next frame start
//! after `REG_CFG_DONE` is written, so a mode set or a flip is "write everything, then commit".
//! The frame-start interrupt (FS) is the vsync event: a flip committed before it shows from the
//! next frame on.

use crate::board::Timing;
use crate::mmio::{hiword, poll};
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
    pub const LINE_FLAG: u32 = 0x0290;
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
    pub const INTR_LINE_FLAG: u32 = 1 << 3;
    pub const INTR_BUS_ERROR: u32 = 1 << 5;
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
    /// CFG_DONE has been written, but the clock stopped before the FS latch could be armed.
    SettlePending { deadline: u64 },
}

/// The four timing words: (HTOTAL_HS_END, HACT_ST_END, VTOTAL_VS_END, VACT_ST_END).
/// Verified on RK3399 VOPL silicon (`0x014a_000a` reset = `330 << 16 | 10`): `htotal` sits in
/// `[28:16]` and `hsync` in `[12:0]` (likewise `vtotal` / `vsync`).
pub const fn timing_words(t: &Timing) -> [u32; 4] {
    let hact_st = t.hsync + t.hbp;
    let vact_st = t.vsync + t.vbp;
    [t.htotal() << 16 | t.hsync, hact_st << 16 | (hact_st + t.hactive), t.vtotal() << 16 | t.vsync, vact_st << 16 | (vact_st + t.vactive)]
}

pub struct Vop<M: Mmio> {
    pub m: M,
    mode: Option<Timing>,
}

impl<M: Mmio> Vop<M> {
    pub fn new(m: M) -> Self {
        Self { m, mode: None }
    }

    pub fn version(&self) -> u32 {
        self.m.r32(reg::VERSION_INFO)
    }

    /// Display timing, output interface and polarity; leaves the VOP out of standby. Needs a
    /// `commit` to take effect.
    pub fn set_mode(&mut self, t: &Timing, out: Output) {
        let pol = (t.hsync_high as u32) * bits::POL_HSYNC_POS | (t.vsync_high as u32) * bits::POL_VSYNC_POS;
        self.m.w32(reg::DSP_CTRL0, 0); // out mode 0: parallel RGB888
        self.m.w32(reg::DSP_CTRL1, pol << out.pol_shift());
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
        self.m.w32(reg::WIN0_CTRL0, bits::WIN_FMT_ARGB8888 | lb_mode | bits::WIN_EN);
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

    /// Waits for the next frame start (polling, 100 us steps).
    pub fn wait_vsync(&self, clock: &impl Clock, timeout_ns: u64) -> Result<(), VopError> {
        self.take_vsync();
        if poll(clock, timeout_ns, 100_000, || self.take_vsync()) {
            Ok(())
        } else {
            Err(VopError::NoVsync)
        }
    }
}

impl<M: Mmio> Vop<M> {
    /// Post-commit settle time after APB readback before clearing `INTR_FS` (>20x `hclk<->dclk` CDC).
    pub const CDC_SETTLE_NS: u64 = 2_000;

    /// Unconditionally clears any latched frame-start bit in `INTR_RAW_STATUS0`.
    pub fn clear_vsync(&self) {
        self.m.w32(reg::INTR_CLEAR0, hiword(bits::INTR_FS, bits::INTR_FS));
    }

    /// Commits a page flip and arms post-commit `INTR_FS` detection without racing an earlier FS:
    /// 1. Writes `WIN0_YRGB_MST` and `REG_CFG_DONE`.
    /// 2. Reads `VERSION_INFO` as an APB posted-write retirement barrier.
    /// 3. Waits `CDC_SETTLE_NS` so `REG_CFG_DONE` crosses into `dclk` and any pre-commit `FS`
    ///    has latched into `INTR_RAW_STATUS0`.
    /// 4. Unconditionally clears `INTR_FS`.
    ///
    /// Any subsequent `take_vsync() == true` is guaranteed to come from a Frame Start strictly
    /// after `REG_CFG_DONE` took effect in `dclk`.
    pub fn flip_and_arm_vsync(&self, bus: u32, clock: &impl Clock) -> Result<(), VopError> {
        self.flip(bus)?;
        let _ = self.m.r32(reg::VERSION_INFO);
        let start = clock.now_ns();
        let deadline = start.saturating_add(Self::CDC_SETTLE_NS);
        let mut now = start;
        let mut stagnant = 0;
        while now < deadline {
            clock.wait(deadline - now);
            let next = clock.now_ns();
            if next == now {
                stagnant += 1;
                if stagnant == 1024 {
                    return Err(VopError::SettlePending { deadline });
                }
            } else {
                stagnant = 0;
            }
            now = next;
        }
        self.clear_vsync();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipOutcome {
    Flipped { presented_idx: usize, next_draw_idx: usize },
    DeferredTimeout { kept_draw_idx: usize, pending_idx: usize },
}

/// Strict single-pending-flip triple-buffer swapchain for RK3399 VOPL.
///
/// Invariant: `scanning`, `pending`, and `draw` are pairwise distinct indices in `0..3`.
/// Neither `scanning` nor `pending` is ever handed back as `draw` until a post-commit `FS`
/// proves `pending` has latched into VOPL's active scanout register.
pub struct VopSwapchain {
    bus: [u32; 3],
    scanning: usize,
    pending: Option<usize>,
    draw: usize,
    draw_ready: bool,
    settle_deadline: Option<u64>,
    timeouts: u64,
}

impl VopSwapchain {
    /// > 2 * 10.266 ms (97.4 Hz) so Case B3 (FS during the 2 us settle window) never times out.
    pub const FLIP_TIMEOUT_NS: u64 = 30_000_000;
    pub const POLL_STEP_NS: u64 = 100_000;

    pub fn new(bus: [u32; 3]) -> Result<Self, VopError> {
        if bus.iter().any(|&a| a == 0 || a % 4 != 0)
            || bus[0] == bus[1]
            || bus[1] == bus[2]
            || bus[0] == bus[2]
        {
            return Err(VopError::BadFramebuffer);
        }
        Ok(Self { bus, scanning: 0, pending: None, draw: 1, draw_ready: false, settle_deadline: None, timeouts: 0 })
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

    /// Non-blocking reap: retires `pending` into `scanning` iff a post-commit `INTR_FS` fired.
    pub fn poll_latched<M: Mmio>(&mut self, vop: &Vop<M>) -> bool {
        if self.settle_deadline.is_some() {
            return false;
        }
        if let Some(p) = self.pending {
            if vop.take_vsync() {
                self.scanning = p;
                self.pending = None;
                return true;
            }
        }
        false
    }

    /// Finish arming an already committed flip when a stalled monotonic clock resumes.
    pub fn resume_arm<M: Mmio>(&mut self, vop: &Vop<M>, clock: &impl Clock) {
        if self.settle_deadline.is_some_and(|deadline| clock.now_ns() >= deadline) {
            vop.clear_vsync();
            self.settle_deadline = None;
        }
    }

    /// Presents the finished frame in `fb[self.draw]` (call ONLY after Mali JS0 L2-flushed it).
    pub fn present_frame<M: Mmio>(
        &mut self,
        vop: &Vop<M>,
        clock: &impl Clock,
        timeout_ns: u64,
    ) -> Result<FlipOutcome, VopError> {
        self.resume_arm(vop, clock);
        if self.pending.is_some() && !self.poll_latched(vop) {
            if self.settle_deadline.is_some() || !poll(clock, timeout_ns, Self::POLL_STEP_NS, || self.poll_latched(vop)) {
                self.draw_ready = true;
                self.timeouts += 1;
                return Ok(FlipOutcome::DeferredTimeout {
                    kept_draw_idx: self.draw,
                    pending_idx: self.pending.unwrap(),
                });
            }
        }
        self.commit_draw(vop, clock)
    }

    /// Optional worker-idle non-blocking promotion if a previous `DeferredTimeout` left `fb[draw]`
    /// completed and VOPL later resumed producing `FS`. Call ONLY when JS0 is not writing `fb[draw]`.
    pub fn try_flush_deferred<M: Mmio>(
        &mut self,
        vop: &Vop<M>,
        clock: &impl Clock,
    ) -> Result<Option<FlipOutcome>, VopError> {
        if !self.draw_ready {
            return Ok(None);
        }
        self.resume_arm(vop, clock);
        if self.pending.is_some() && !self.poll_latched(vop) {
            return Ok(None);
        }
        self.commit_draw(vop, clock).map(Some)
    }

    fn commit_draw<M: Mmio>(
        &mut self,
        vop: &Vop<M>,
        clock: &impl Clock,
    ) -> Result<FlipOutcome, VopError> {
        let presented = self.draw;
        match vop.flip_and_arm_vsync(self.bus[presented], clock) {
            Ok(()) => {}
            Err(VopError::SettlePending { deadline }) => self.settle_deadline = Some(deadline),
            Err(e) => return Err(e),
        }
        self.pending = Some(presented);
        self.draw = 3 - self.scanning - presented;
        self.draw_ready = false;
        Ok(FlipOutcome::Flipped { presented_idx: presented, next_draw_idx: self.draw })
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
        assert_eq!(s.get(reg::DSP_CTRL1), 0, "panel syncs are active low");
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
        assert_eq!(h.m.get(reg::DSP_CTRL1), 3 << 20, "HDMI with positive syncs");
        h.standby(true);
        assert_eq!(h.m.get(reg::SYS_CTRL), bits::HDMI_OUT_EN | bits::STANDBY);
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

    const PANEL_PERIOD_NS: u64 = 10_266_000; // 97.407 Hz
    const FBS: [u32; 3] = [0x3000_0000, 0x3100_0000, 0x3200_0000];

    struct VopHwState {
        now_ns: u64,
        frame_period_ns: Option<u64>,
        next_fs_ns: u64,
        shadow_mst: u32,
        active_mst: u32,
        cfg_done_armed: bool,
        cfg_done_visible_at_ns: u64,
        intr_raw_fs: bool,
        pending_fs_irq_at_ns: Option<u64>,
        mst_writes: u64,
        cfg_done_writes: u64,
        /// Injects an FS right after WIN0_YRGB_MST write, strictly BEFORE REG_CFG_DONE (Codex's race).
        inject_fs_on_mst_write: bool,
        /// Injects an FS at +50 ns after REG_CFG_DONE write, BEFORE the +100 ns dclk CDC visibility.
        inject_fs_during_cdc: bool,
        /// Injects a latching FS at +500 ns (after CDC visibility, before the 2 us clear — Case B3).
        inject_fs_after_commit_before_clear: bool,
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
                intr_raw_fs: false,
                pending_fs_irq_at_ns: None,
                mst_writes: 0,
                cfg_done_writes: 0,
                inject_fs_on_mst_write: false,
                inject_fs_during_cdc: false,
                inject_fs_after_commit_before_clear: false,
                max_wait_ns: u64::MAX,
            }))
        }

        fn flush_due_irq(&mut self) {
            if self.pending_fs_irq_at_ns.is_some_and(|t| t <= self.now_ns) {
                self.intr_raw_fs = true;
                self.pending_fs_irq_at_ns = None;
            }
        }

        fn fire_fs_at(&mut self, t: u64, immediate_irq: bool) {
            if self.cfg_done_armed && t >= self.cfg_done_visible_at_ns {
                self.active_mst = self.shadow_mst;
                self.cfg_done_armed = false;
            }
            if immediate_irq {
                self.intr_raw_fs = true;
                self.pending_fs_irq_at_ns = None;
            } else {
                if self.pending_fs_irq_at_ns.is_some() {
                    self.intr_raw_fs = true;
                }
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
                    self.intr_raw_fs = true;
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
                reg::VERSION_INFO => 0x0307_0000,        // RK3399 VOP v3.7
                reg::WIN0_YRGB_MST => st.shadow_mst,     // adversarial: shadow, NOT active
                reg::INTR_RAW_STATUS0 => if st.intr_raw_fs { bits::INTR_FS } else { 0 },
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
                        } else if st.inject_fs_after_commit_before_clear {
                            st.inject_fs_after_commit_before_clear = false;
                            st.next_fs_ns = st.now_ns + 500; // latches, then cleared at +2000 ns
                        }
                    }
                }
                reg::INTR_CLEAR0 => {
                    if ((v >> 16) & v & bits::INTR_FS) != 0 {
                        st.intr_raw_fs = false;
                    }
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
    fn race_fs_during_cdc_and_case_b3_both_hold_invariants() {
        // Part A: FS fires in dclk 50 ns after REG_CFG_DONE write (misses 100 ns CDC),
        // IRQ reaches hclk at 100 ns -> must be wiped by the 2 us settle + clear_vsync.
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
        assert_eq!(hw.now_ns(), Vop::<MockVopHw>::CDC_SETTLE_NS, "early wakes must not shorten the settling interval");
        hw.0.borrow_mut().max_wait_ns = u64::MAX;
        assert!(!sc.poll_latched(&vop), "late pre-commit FS must be cleared by settle");
        assert_draw_safe(&sc, &hw);

        // Part B (Case B3): next flip hits a latching FS at +500 ns, cleared at +2000 ns;
        // subsequent present recovers cleanly on FS_2 within 30 ms with zero timeouts.
        hw.0.borrow_mut().inject_fs_after_commit_before_clear = true;
        assert_eq!(
            sc.present_frame(&vop, &hw, VopSwapchain::FLIP_TIMEOUT_NS),
            Ok(FlipOutcome::Flipped { presented_idx: 2, next_draw_idx: 0 })
        );
        assert_eq!(hw.0.borrow().active_mst, FBS[2], "Case B3 FS already latched fb[2]");
        assert!(!sc.poll_latched(&vop), "Case B3 FS was cleared before poll");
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
        sc.resume_arm(&vop, &hw);
        assert!(!sc.poll_latched(&vop), "resuming must clear any stale frame start");
        hw.wait(PANEL_PERIOD_NS);
        assert!(sc.poll_latched(&vop));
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
