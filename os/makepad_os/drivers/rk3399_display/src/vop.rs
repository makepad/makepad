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
}
