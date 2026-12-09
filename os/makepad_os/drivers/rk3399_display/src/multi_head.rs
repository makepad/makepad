//! Both RK3399 heads at once, as the Rigol DHO924S uses them: head 0 is VOPL driving the
//! 1024x600 MIPI-DSI LCD (always on, PWM0 backlight), head 1 is VOPB driving DW-HDMI (hot
//! plugged). The two VOPs are separate blocks with separate shadow registers and pixel clocks,
//! so each head flips on its own frame start and nothing done to head 1 touches VOPL.
//!
//! Head 1's life: the HPD interrupt (or, if one is missed, a 250 ms poll of the HPD level)
//! reports a sink; its EDID is read over the DDC master and parsed by `makepad_os_core::edid`;
//! [`pick_hdmi_mode`] chooses the mode (1920x1080@60 when offered); the board sets VOPB's
//! pixel clock (`set_dclk(0, hz)`); VOPB, the frame composer and the TMDS PHY are programmed
//! and committed; the head joins the [`DisplayLayout`]. On unplug VOPB goes to standby, the
//! head leaves the layout and its frame buffer goes back to the caller. Head 0 is never touched
//! by any of it.
//!
//! What head 1 is for is the user's [`HdmiOutputMode`] (persisted by the system, chosen in the
//! scope's settings): off (VOPB and the TMDS PHY powered down, a plugged sink ignored), the
//! scope re-rendered natively on the HDMI sink (the heads mirrored: both at the desktop origin,
//! each at its own resolution), or the MakepadOS desktop extended onto it (the HDMI head right
//! of the LCD, for the window manager). Switching between the two driven modes reprograms
//! nothing; only the layout changes.
//!
//! Brightness: head 0 by the backlight PWM; head 1 by DDC/CI VCP 0x10 over the head's
//! `DdcBus`. The DW-HDMI DDC master cannot carry DDC/CI messages (see `hdmi`), so on this SoC
//! head 1 answers `Ddc(BusIo)` until a board routes the HDMI DDC lines to a general I2C bus.
#![forbid(unsafe_code)]

use crate::board::{DisplayBoard, Timing, BACKLIGHT_PERIOD_NS};
use crate::hdmi::{timing_from_mode, tmds_phy_for, Hdmi, HdmiError, TmdsPhyConfig};
use crate::vop::{Framebuffer, Output, Vop, VopError};
use makepad_os_core::ddc_ci::{ddcci_set_brightness_pct, DdcError};
use makepad_os_core::display_layout::{ArrangeMode, ConnectorKind, DisplayLayout};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::edid::{DisplayMode, ParsedEdid};

pub const HEAD_LCD: u8 = 0;
pub const HEAD_HDMI: u8 = 1;
/// The VOP numbers of `DisplayBoard::set_dclk`, also the heads' display ids.
pub const VOPB_ID: u8 = 0;
pub const VOPL_ID: u8 = 1;
/// The fastest pixel clock VOPB and the TMDS PHY take here (4K30 / 1080p120 class).
pub const HDMI_MAX_PIXEL_HZ: u64 = 297_000_000;
/// The widest window `Vop::set_window`'s line-buffer modes cover.
pub const HDMI_MAX_HACTIVE: u32 = 1920;
pub const HPD_POLL_NS: u64 = 250_000_000;
/// The DHO924S's 7" panel.
pub const LCD_WIDTH_MM: u16 = 154;
pub const LCD_HEIGHT_MM: u16 = 86;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiHeadError {
    NoHead,
    NotLive,
    Vop(VopError),
    Hdmi(HdmiError),
    Ddc(DdcError),
    /// No mode of the sink fits VOPB, the PHY table and the clock limit.
    NoMode,
    /// The caller had no frame buffer for the chosen mode.
    NoFramebuffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotplugEvent {
    Attached { mode: DisplayMode, fb: Framebuffer },
    /// The HDMI head went away; its frame buffer is the caller's again.
    Detached { fb: Framebuffer },
    /// A sink is there but cannot be driven; VOPB stays in standby. `fb` (if one was
    /// allocated) is the caller's again. Not repeated until the sink is replugged.
    Failed { error: MultiHeadError, fb: Option<Framebuffer> },
}

/// What the HDMI head shows. The discriminants are the persisted byte (`to_u8`/`from_u8`);
/// `as_str`/`from_str` are the persisted and settings-UI word.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdmiOutputMode {
    /// VOPB in standby, the TMDS PHY powered down; a plugged sink is not driven.
    Off = 0,
    /// The scope view rendered natively at the sink's mode (1920x1080@60 when offered),
    /// mirrored with the LCD.
    Scope1080p = 1,
    /// The MakepadOS desktop (the window manager) on the sink, extended right of the LCD.
    MakepadOsDesktop = 2,
}

impl HdmiOutputMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Scope1080p, Self::MakepadOsDesktop];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Scope1080p => "scope-1080p",
            Self::MakepadOsDesktop => "makepados-desktop",
        }
    }

    /// The mode for a persisted word; surrounding whitespace (a trailing newline) is ignored.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Off),
            1 => Some(Self::Scope1080p),
            2 => Some(Self::MakepadOsDesktop),
            _ => None,
        }
    }

    /// How the layout places the HDMI head beside the LCD in this mode.
    pub const fn arrange(self) -> ArrangeMode {
        match self {
            Self::Scope1080p => ArrangeMode::Mirrored,
            Self::Off | Self::MakepadOsDesktop => ArrangeMode::Extended,
        }
    }
}

pub const fn mode_from_timing(t: &Timing) -> DisplayMode {
    DisplayMode { pixel_hz: t.pixel_hz, hactive: t.hactive, hfp: t.hfp, hsync: t.hsync, hbp: t.hbp, vactive: t.vactive, vfp: t.vfp, vsync: t.vsync, vbp: t.vbp, hsync_high: t.hsync_high, vsync_high: t.vsync_high, interlaced: false, vic: 0, preferred: true }
}

/// The HDMI mode for a sink: progressive, within [`HDMI_MAX_PIXEL_HZ`] and
/// [`HDMI_MAX_HACTIVE`], with PHY settings in `phy`. 1920x1080@60 when offered, else the
/// largest, then fastest, then the sink's preferred.
pub fn pick_hdmi_mode(edid: &ParsedEdid, phy: &[(u64, TmdsPhyConfig)]) -> Option<DisplayMode> {
    let fits = |m: &&DisplayMode| !m.interlaced && m.pixel_hz <= HDMI_MAX_PIXEL_HZ && m.hactive <= HDMI_MAX_HACTIVE && tmds_phy_for(phy, m.pixel_hz).is_some();
    let ok = || edid.modes().iter().filter(fits);
    if let Some(m) = ok().find(|m| (m.hactive, m.vactive) == (1920, 1080) && (59_900..=60_100).contains(&m.refresh_mhz())) {
        return Some(*m);
    }
    ok().max_by_key(|m| (u64::from(m.hactive) * u64::from(m.vactive), m.refresh_mhz(), m.preferred)).copied()
}

/// VOPB's pixel clock from the RK3399 VPLL: `24 MHz * fbdiv / refdiv / postdiv1 / postdiv2`
/// into the `dclk_vop0` divider (`div`, 1..=256). `hz` is the rate it gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpllDclk {
    pub refdiv: u8,
    pub fbdiv: u16,
    pub postdiv1: u8,
    pub postdiv2: u8,
    pub div: u16,
    pub hz: u64,
}

/// The VPLL and divider settings closest to `hz` within the PLL's integer-mode limits (VCO
/// 800..=3200 MHz, fbdiv 16..=3200, postdivs 1..=7), smallest divider first; an exact match
/// ends the search. At most 4 * 7 * 7 * 256 candidates, run once per mode set.
pub fn rk3399_vpll_dclk(hz: u64) -> Option<VpllDclk> {
    const XIN: u64 = 24_000_000;
    if hz == 0 || hz > 600_000_000 {
        return None;
    }
    let mut best: Option<(u64, VpllDclk)> = None;
    for div in 1..=256u64 {
        for refdiv in 1..=4u64 {
            for pd1 in 1..=7u64 {
                for pd2 in 1..=pd1 {
                    let vco_target = hz * div * pd1 * pd2;
                    let fbdiv = (vco_target * refdiv + XIN / 2) / XIN;
                    let vco = XIN * fbdiv / refdiv;
                    if !(16..=3200).contains(&fbdiv) || !(800_000_000..=3_200_000_000).contains(&vco) {
                        continue;
                    }
                    let got = vco / (pd1 * pd2 * div);
                    let err = got.abs_diff(hz);
                    if best.map_or(true, |(e, _)| err < e) {
                        best = Some((err, VpllDclk { refdiv: refdiv as u8, fbdiv: fbdiv as u16, postdiv1: pd1 as u8, postdiv2: pd2 as u8, div: div as u16, hz: got }));
                        if err == 0 {
                            return best.map(|(_, v)| v);
                        }
                    }
                }
            }
        }
    }
    best.map(|(_, v)| v)
}

pub struct Rk3399DualDisplay<M: Mmio> {
    pub vopl: Vop<M>,
    pub vopb: Vop<M>,
    pub hdmi: Hdmi<M>,
    pub layout: DisplayLayout,
    /// The board's TMDS PHY settings by pixel clock (`hdmi::tmds_phy_for`).
    phy: &'static [(u64, TmdsPhyConfig)],
    hdmi_fb: Option<Framebuffer>,
    hdmi_failed: bool,
    hdmi_mode: HdmiOutputMode,
    lcd_live: bool,
    next_poll_ns: u64,
}

impl<M: Mmio> Rk3399DualDisplay<M> {
    pub fn new(vopl: Vop<M>, vopb: Vop<M>, hdmi: Hdmi<M>, phy: &'static [(u64, TmdsPhyConfig)]) -> Self {
        Self { vopl, vopb, hdmi, layout: DisplayLayout::empty(), phy, hdmi_fb: None, hdmi_failed: false, hdmi_mode: HdmiOutputMode::MakepadOsDesktop, lcd_live: false, next_poll_ns: 0 }
    }

    pub fn hdmi_output_mode(&self) -> HdmiOutputMode {
        self.hdmi_mode
    }

    /// Switches what head 1 is for. To `Off`: a live head leaves the layout, VOPB goes to
    /// standby and the TMDS PHY powers down; its frame buffer is returned. From `Off`: the next
    /// `poll_hotplug` attaches a plugged sink (no edge needed). Between the two driven modes:
    /// only the layout's arrangement changes. Head 0 is never touched.
    pub fn set_hdmi_output_mode(&mut self, mode: HdmiOutputMode) -> Option<Framebuffer> {
        let was = core::mem::replace(&mut self.hdmi_mode, mode);
        if mode == was {
            return None;
        }
        self.layout.set_arrange(mode.arrange());
        if mode != HdmiOutputMode::Off {
            if was == HdmiOutputMode::Off {
                self.hdmi_failed = false;
                self.next_poll_ns = 0;
            }
            return None;
        }
        self.hdmi_failed = false;
        let fb = self.detach_hdmi();
        self.hdmi.phy_power_down();
        fb
    }

    /// VOPB to standby and head 1 out of the layout; its frame buffer if it was live.
    fn detach_hdmi(&mut self) -> Option<Framebuffer> {
        self.vopb.standby(true);
        let fb = self.hdmi_fb.take();
        if fb.is_some() {
            self.layout.apply_hotplug(HEAD_HDMI, u32::from(VOPB_ID), ConnectorKind::Hdmi, None);
        }
        fb
    }

    /// Head 0: VOPL shows `fb` on the panel timing (the DSI link and panel are brought up
    /// separately, `mipi_dsi::panel_on`), and the panel joins the layout.
    pub fn start_lcd(&mut self, fb: &Framebuffer) -> Result<(), MultiHeadError> {
        self.vopl.set_mode(&Timing::PANEL_1024X600, Output::Mipi);
        self.vopl.set_window(fb).map_err(MultiHeadError::Vop)?;
        self.vopl.commit();
        let panel = ParsedEdid::fixed_panel(mode_from_timing(&Timing::PANEL_1024X600), LCD_WIDTH_MM, LCD_HEIGHT_MM, b"DHO LCD");
        self.layout.apply_hotplug(HEAD_LCD, u32::from(VOPL_ID), ConnectorKind::MipiDsi, Some(&panel));
        self.lcd_live = true;
        Ok(())
    }

    /// HDMI hot-plug detection on: the HPD-change interrupt unmuted, the first poll due now.
    pub fn start_hotplug(&mut self) {
        self.hdmi.init_irqs();
        self.next_poll_ns = 0;
    }

    pub fn hdmi_live(&self) -> bool {
        self.hdmi_fb.is_some()
    }

    /// Call from the HDMI interrupt and at least every [`HPD_POLL_NS`]: takes a pending HPD
    /// change (or polls the level when the poll is due) and attaches or detaches head 1.
    /// `alloc_fb` is asked for a frame buffer of the chosen mode's size, only when one is needed.
    pub fn poll_hotplug(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, alloc_fb: impl FnOnce(&DisplayMode) -> Option<Framebuffer>) -> Option<HotplugEvent> {
        let now = clock.now_ns();
        let edge = self.hdmi.take_hotplug();
        if edge.is_none() && now < self.next_poll_ns {
            return None;
        }
        self.next_poll_ns = now.saturating_add(HPD_POLL_NS);
        if self.hdmi_mode == HdmiOutputMode::Off {
            return None;
        }
        match (self.hdmi.connected(), self.hdmi_fb) {
            (true, None) if edge.is_some() || !self.hdmi_failed => Some(self.attach_hdmi(board, clock, alloc_fb)),
            (false, Some(_)) => self.detach_hdmi().map(|fb| HotplugEvent::Detached { fb }),
            (false, None) => {
                self.hdmi_failed = false;
                None
            }
            _ => None,
        }
    }

    fn attach_hdmi(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, alloc_fb: impl FnOnce(&DisplayMode) -> Option<Framebuffer>) -> HotplugEvent {
        let mut fb = None;
        let r = (|| {
            let edid = self.hdmi.read_edid(clock).map_err(MultiHeadError::Hdmi)?;
            let mode = pick_hdmi_mode(&edid, self.phy).ok_or(MultiHeadError::NoMode)?;
            let phy = tmds_phy_for(self.phy, mode.pixel_hz).ok_or(MultiHeadError::NoMode)?;
            let f = *fb.insert(alloc_fb(&mode).ok_or(MultiHeadError::NoFramebuffer)?);
            let t = timing_from_mode(&mode);
            board.set_dclk(VOPB_ID, mode.pixel_hz);
            self.vopb.set_mode(&t, Output::Hdmi);
            self.vopb.set_window(&f).map_err(MultiHeadError::Vop)?;
            self.hdmi.set_mode(clock, &t, &phy).map_err(MultiHeadError::Hdmi)?;
            self.vopb.commit();
            self.layout.apply_hotplug(HEAD_HDMI, u32::from(VOPB_ID), ConnectorKind::Hdmi, Some(&edid));
            self.layout.set_head_mode(HEAD_HDMI, mode, None);
            Ok((mode, f))
        })();
        match r {
            Ok((mode, fb)) => {
                self.hdmi_fb = Some(fb);
                self.hdmi_failed = false;
                HotplugEvent::Attached { mode, fb }
            }
            Err(error) => {
                self.vopb.standby(true);
                self.hdmi_failed = true;
                HotplugEvent::Failed { error, fb }
            }
        }
    }

    /// Page flip on one head: the next frame start of that head's VOP scans `bus`.
    pub fn flip(&self, head: u8, bus: u32) -> Result<(), MultiHeadError> {
        let vop = match head {
            HEAD_LCD if self.lcd_live => &self.vopl,
            HEAD_HDMI if self.hdmi_live() => &self.vopb,
            HEAD_LCD | HEAD_HDMI => return Err(MultiHeadError::NotLive),
            _ => return Err(MultiHeadError::NoHead),
        };
        vop.flip(bus).map_err(MultiHeadError::Vop)
    }

    /// Sets a head's brightness in percent; returns the percentage now set.
    pub fn set_brightness(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, head: u8, pct: u8) -> Result<u8, MultiHeadError> {
        let pct = pct.min(100);
        let set = match head {
            HEAD_LCD if self.lcd_live => {
                board.set_pwm(BACKLIGHT_PERIOD_NS, BACKLIGHT_PERIOD_NS / 100 * u32::from(pct));
                pct
            }
            HEAD_HDMI if self.hdmi_live() => {
                let v = ddcci_set_brightness_pct(&mut self.hdmi.ddc(clock), pct).map_err(MultiHeadError::Ddc)?;
                (u32::from(v.current) * 100 / u32::from(v.maximum.max(1))) as u8
            }
            HEAD_LCD | HEAD_HDMI => return Err(MultiHeadError::NotLive),
            _ => return Err(MultiHeadError::NoHead),
        };
        if let Some(h) = self.layout.head_mut(head) {
            h.brightness_pct = Some(set);
        }
        Ok(set)
    }

    pub fn brightness(&self, head: u8) -> Option<u8> {
        self.layout.head(head)?.brightness_pct
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdmi::tests::{edid_1080p, sim};
    use crate::hdmi::{bits as hbits, reg as hreg};
    use crate::mmio::sim::{FakeClock, RegSim};
    use crate::vop::{bits, reg, timing_words};
    use crate::Pin;
    use alloc::vec::Vec;
    use makepad_os_core::display_layout::DisplayRect;
    use makepad_os_core::edid::parse_edid_blocks;

    static PHY: [(u64, TmdsPhyConfig); 1] = [(165_000_000, TmdsPhyConfig { cpce_ctrl: 0x51, gmp_ctrl: 3, curr_ctrl: 0x38, txterm: 4, cksymtx_ctrl: 0x802b, vlev_ctrl: 0x28d })];

    #[derive(Default)]
    struct Board {
        dclk: Vec<(u8, u64)>,
        pwm: Option<(u32, u32)>,
    }

    impl DisplayBoard for Board {
        fn set_gpio(&mut self, _: Pin, _: bool) {}
        fn set_pwm(&mut self, period_ns: u32, duty_ns: u32) {
            self.pwm = Some((period_ns, duty_ns));
        }
        fn set_dclk(&mut self, vop: u8, hz: u64) -> u64 {
            self.dclk.push((vop, hz));
            hz
        }
    }

    fn hpd(s: &RegSim, plugged: bool, irq: bool) {
        s.set(hreg::PHY_STAT0 * 4, if plugged { hbits::PHY_HPD } else { 0 });
        if irq {
            s.set(hreg::IH_PHY_STAT0 * 4, hbits::IH_PHY_HPD);
        }
    }

    #[test]
    fn rk3399_dual_head_vopl_lcd_vopb_hdmi_hotplug_and_ddcci() {
        let (vopl, vopb, (hdmi, _)) = (RegSim::new(), RegSim::new(), sim(edid_1080p(), false));
        let mut d = Rk3399DualDisplay::new(Vop::new(vopl.clone()), Vop::new(vopb.clone()), Hdmi::new(hdmi.clone()), &PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        let lcd_fb = Framebuffer::packed(0x1000_0000, 1024, 600);
        let hdmi_fb = Framebuffer::packed(0x2000_0000, 1920, 1080);
        let mut alloc_calls = 0;
        let mut alloc = |m: &DisplayMode| {
            alloc_calls += 1;
            Some(Framebuffer::packed(hdmi_fb.bus, m.hactive, m.vactive))
        };

        // Head 0: the LCD, alone.
        d.start_lcd(&lcd_fb).unwrap();
        d.start_hotplug();
        assert_eq!(vopl.get(reg::SYS_CTRL), bits::MIPI_OUT_EN);
        assert_eq!(vopl.get(reg::DSP_HTOTAL_HS_END), timing_words(&Timing::PANEL_1024X600)[0]);
        assert_eq!(d.layout.virtual_bounds(), DisplayRect { x: 0, y: 0, w: 1024, h: 600 });
        assert_eq!(d.poll_hotplug(&mut board, &clock, &mut alloc), None, "nothing plugged");

        // HDMI plugged (interrupt): EDID -> 1080p60 -> dclk -> VOPB + frame composer + PHY.
        vopl.clear_log();
        hpd(&hdmi, true, true);
        let ev = d.poll_hotplug(&mut board, &clock, &mut alloc);
        let mode = mode_from_timing(&Timing::CEA_1080P60);
        let Some(HotplugEvent::Attached { mode: got, fb }) = ev else { panic!("attached: {ev:?}") };
        assert_eq!((timing_from_mode(&got), fb), (Timing::CEA_1080P60, hdmi_fb));
        assert_eq!(board.dclk, [(VOPB_ID, 148_500_000)], "VOPB's pixel clock, VOPL's untouched");
        assert_eq!(vopb.get(reg::SYS_CTRL), bits::HDMI_OUT_EN, "VOPB out of standby, HDMI output");
        assert_eq!([vopb.get(reg::DSP_HTOTAL_HS_END), vopb.get(reg::DSP_VTOTAL_VS_END)], [timing_words(&Timing::CEA_1080P60)[0], timing_words(&Timing::CEA_1080P60)[2]]);
        assert_eq!((vopb.get(reg::WIN0_YRGB_MST), vopb.get(reg::WIN0_ACT_INFO)), (hdmi_fb.bus, 1079 << 16 | 1919), "window committed");
        assert_eq!(vopb.get(reg::REG_CFG_DONE), 0xffff_ffff);
        assert_eq!([hdmi.get(hreg::FC_INHACTV0 * 4), hdmi.get(hreg::FC_INHACTV1 * 4)], [0x80, 0x07], "frame composer 1920");
        assert_eq!(hdmi.get(hreg::PHY_STAT0 * 4) & hbits::PHY_TX_LOCK, hbits::PHY_TX_LOCK, "TMDS PHY locked");
        assert!(vopl.writes().is_empty(), "VOPL untouched by the HDMI bring-up");
        assert_eq!((d.layout.head(HEAD_HDMI).unwrap().rect, d.layout.head(HEAD_HDMI).unwrap().mode), (DisplayRect { x: 1024, y: 0, w: 1920, h: 1080 }, DisplayMode { preferred: true, ..mode }));
        assert_eq!(d.layout.virtual_bounds(), DisplayRect { x: 0, y: 0, w: 2944, h: 1080 });
        assert_eq!(d.poll_hotplug(&mut board, &clock, &mut alloc), None, "no change, poll not due");

        // Independent page flips.
        d.flip(HEAD_LCD, 0x1100_0000).unwrap();
        d.flip(HEAD_HDMI, 0x2100_0000).unwrap();
        assert_eq!((vopl.get(reg::WIN0_YRGB_MST), vopb.get(reg::WIN0_YRGB_MST)), (0x1100_0000, 0x2100_0000));
        assert_eq!(d.flip(2, 0x1000), Err(MultiHeadError::NoHead));
        assert_eq!(d.flip(HEAD_HDMI, 0x2100_0002), Err(MultiHeadError::Vop(VopError::BadFramebuffer)));

        // Brightness: LCD by PWM; HDMI DDC/CI refused by the DW-HDMI master before any wire traffic.
        assert_eq!(d.set_brightness(&mut board, &clock, HEAD_LCD, 60), Ok(60));
        assert_eq!((board.pwm, d.brightness(HEAD_LCD)), (Some((25_000, 15_000)), Some(60)));
        hdmi.clear_log();
        assert_eq!(d.set_brightness(&mut board, &clock, HEAD_HDMI, 75), Err(MultiHeadError::Ddc(DdcError::BusIo)));
        assert!(hdmi.writes().iter().all(|&(r, _)| r != hreg::I2CM_OPERATION * 4), "no DDC/CI transaction attempted");
        assert_eq!(d.brightness(HEAD_HDMI), None);

        // Unplug: VOPB to standby, head 1 out of the layout, the LCD live and unchanged.
        vopl.clear_log();
        hpd(&hdmi, false, true);
        assert_eq!(d.poll_hotplug(&mut board, &clock, &mut alloc), Some(HotplugEvent::Detached { fb: hdmi_fb }));
        assert_eq!(vopb.get(reg::SYS_CTRL) & bits::STANDBY, bits::STANDBY);
        assert_eq!(vopl.get(reg::SYS_CTRL) & bits::STANDBY, 0);
        assert!(vopl.writes().is_empty(), "VOPL untouched by the unplug");
        assert_eq!((d.layout.head(HEAD_HDMI), d.layout.virtual_bounds()), (None, DisplayRect { x: 0, y: 0, w: 1024, h: 600 }));
        assert_eq!(d.flip(HEAD_HDMI, 0x2000_0000), Err(MultiHeadError::NotLive));
        d.flip(HEAD_LCD, 0x1000_0000).unwrap();

        // A missed interrupt: the 250 ms level poll finds the replugged sink.
        hpd(&hdmi, true, false);
        assert_eq!(d.poll_hotplug(&mut board, &clock, &mut alloc), None, "poll not due yet");
        clock.now.set(clock.now.get() + HPD_POLL_NS);
        assert!(matches!(d.poll_hotplug(&mut board, &clock, &mut alloc), Some(HotplugEvent::Attached { .. })));
        assert_eq!(vopb.get(reg::SYS_CTRL), bits::HDMI_OUT_EN, "out of standby again");
        assert_eq!(alloc_calls, 2);
    }

    #[test]
    fn hdmi_output_mode_persists_and_switches_off_scope_desktop() {
        for (m, byte, word) in [(HdmiOutputMode::Off, 0, "off"), (HdmiOutputMode::Scope1080p, 1, "scope-1080p"), (HdmiOutputMode::MakepadOsDesktop, 2, "makepados-desktop")] {
            assert_eq!((m.to_u8(), m as u8, m.as_str()), (byte, byte, word));
            assert_eq!((HdmiOutputMode::from_u8(byte), HdmiOutputMode::from_str(word)), (Some(m), Some(m)), "lossless round trip");
            assert_eq!(HdmiOutputMode::from_str(&alloc::format!("{word}\n")), Some(m), "a persisted file's newline");
        }
        assert_eq!((HdmiOutputMode::from_u8(3), HdmiOutputMode::from_str("Scope"), HdmiOutputMode::from_str("")), (None, None, None));

        let (vopl, vopb, (hdmi, _)) = (RegSim::new(), RegSim::new(), sim(edid_1080p(), false));
        let mut d = Rk3399DualDisplay::new(Vop::new(vopl.clone()), Vop::new(vopb.clone()), Hdmi::new(hdmi.clone()), &PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        let hdmi_fb = Framebuffer::packed(0x2000_0000, 1920, 1080);
        let mut alloc = |m: &DisplayMode| Some(Framebuffer::packed(hdmi_fb.bus, m.hactive, m.vactive));
        assert_eq!(d.hdmi_output_mode(), HdmiOutputMode::MakepadOsDesktop, "the default extends the desktop");
        d.start_lcd(&Framebuffer::packed(0x1000_0000, 1024, 600)).unwrap();
        d.start_hotplug();
        let lcd = DisplayRect { x: 0, y: 0, w: 1024, h: 600 };

        // Off: VOPB and the PHY down; a plugged sink is ignored.
        assert_eq!(d.set_hdmi_output_mode(HdmiOutputMode::Off), None, "nothing was live");
        assert_eq!(hdmi.get(hreg::PHY_CONF0 * 4), hbits::CONF0_SELDATAENPOL | hbits::CONF0_PDDQ, "PHY powered down");
        assert_eq!(vopb.get(reg::SYS_CTRL) & bits::STANDBY, bits::STANDBY);
        hpd(&hdmi, true, true);
        assert_eq!(d.poll_hotplug(&mut board, &clock, &mut alloc), None, "off: not driven");
        assert!(board.dclk.is_empty() && !d.hdmi_live());
        assert_eq!(d.layout.virtual_bounds(), lcd);

        // Scope 1080p: the next poll drives the sink without a new edge; the heads mirror.
        assert_eq!(d.set_hdmi_output_mode(HdmiOutputMode::Scope1080p), None);
        let ev = d.poll_hotplug(&mut board, &clock, &mut alloc);
        let Some(HotplugEvent::Attached { mode, fb }) = ev else { panic!("attached: {ev:?}") };
        assert_eq!((timing_from_mode(&mode), fb, board.dclk.as_slice()), (Timing::CEA_1080P60, hdmi_fb, &[(VOPB_ID, 148_500_000)][..]));
        assert_eq!(vopb.get(reg::SYS_CTRL), bits::HDMI_OUT_EN, "VOPB live on HDMI");
        assert_eq!(hdmi.get(hreg::PHY_STAT0 * 4) & hbits::PHY_TX_LOCK, hbits::PHY_TX_LOCK, "PHY powered and locked");
        let hdmi_rect = |d: &Rk3399DualDisplay<RegSim>| d.layout.head(HEAD_HDMI).map(|h| h.rect);
        assert_eq!((d.layout.arrange, hdmi_rect(&d), d.layout.head(HEAD_LCD).unwrap().rect), (ArrangeMode::Mirrored, Some(DisplayRect { x: 0, y: 0, w: 1920, h: 1080 }), lcd), "native 1080p scope head");

        // MakepadOS desktop: same scanout, nothing reprogrammed; the head extends the desktop.
        vopb.clear_log();
        hdmi.clear_log();
        vopl.clear_log();
        assert_eq!(d.set_hdmi_output_mode(HdmiOutputMode::MakepadOsDesktop), None);
        assert!(vopb.writes().is_empty() && hdmi.writes().is_empty() && d.hdmi_live(), "no VOPB/HDMI writes");
        assert_eq!((d.layout.arrange, hdmi_rect(&d)), (ArrangeMode::Extended, Some(DisplayRect { x: 1024, y: 0, w: 1920, h: 1080 })));
        assert_eq!(d.layout.virtual_bounds(), DisplayRect { x: 0, y: 0, w: 2944, h: 1080 });

        // Off again: the head leaves, its buffer comes back, VOPB and the PHY go down.
        assert_eq!(d.set_hdmi_output_mode(HdmiOutputMode::Off), Some(hdmi_fb));
        assert_eq!(vopb.get(reg::SYS_CTRL) & bits::STANDBY, bits::STANDBY);
        assert_eq!(hdmi.get(hreg::PHY_CONF0 * 4), hbits::CONF0_SELDATAENPOL | hbits::CONF0_PDDQ);
        assert_eq!((hdmi_rect(&d), d.layout.virtual_bounds()), (None, lcd));
        assert_eq!(d.flip(HEAD_HDMI, 0x2000_0000), Err(MultiHeadError::NotLive));
        assert!(vopl.writes().is_empty(), "VOPL untouched by every switch");
        clock.now.set(clock.now.get() + HPD_POLL_NS);
        hpd(&hdmi, true, true);
        assert_eq!(d.poll_hotplug(&mut board, &clock, &mut alloc), None, "off ignores a replug");
        assert_eq!(d.set_hdmi_output_mode(HdmiOutputMode::MakepadOsDesktop), None);
        assert!(matches!(d.poll_hotplug(&mut board, &clock, &mut alloc), Some(HotplugEvent::Attached { .. })), "back on: attached");
        assert_eq!(hdmi_rect(&d), Some(DisplayRect { x: 1024, y: 0, w: 1920, h: 1080 }));
    }

    #[test]
    fn hdmi_mode_pick_and_undrivable_sink() {
        let e = parse_edid_blocks(&[edid_1080p()]).unwrap();
        assert_eq!(pick_hdmi_mode(&e, &PHY).map(|m| timing_from_mode(&m)), Some(Timing::CEA_1080P60));
        assert_eq!(pick_hdmi_mode(&e, &[]), None, "no PHY settings for 148.5 MHz");
        let mut big = e.clone();
        big.modes[0] = DisplayMode { hactive: 3840, vactive: 2160, pixel_hz: 594_000_000, ..e.modes[0] };
        big.modes[1] = makepad_os_core::edid::cta861_vic_mode(4).unwrap();
        big.mode_count = 2;
        assert_eq!(pick_hdmi_mode(&big, &PHY).map(|m| m.vic), Some(4), "4K60 is beyond VOPB here; 720p is what fits");

        // A sink with no usable mode fails once, VOPB stays in standby, and it is not retried
        // every poll; replugging tries again.
        static NO_PHY: [(u64, TmdsPhyConfig); 0] = [];
        let (hdmi, _) = sim(edid_1080p(), true);
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(RegSim::new()), Hdmi::new(hdmi.clone()), &NO_PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        d.start_hotplug();
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| None), Some(HotplugEvent::Failed { error: MultiHeadError::NoMode, fb: None }));
        assert_eq!(d.vopb.m.get(reg::SYS_CTRL) & bits::STANDBY, bits::STANDBY);
        clock.now.set(HPD_POLL_NS);
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| None), None, "not retried by the level poll");
        hpd(&hdmi, true, true);
        assert!(matches!(d.poll_hotplug(&mut board, &clock, |_| None), Some(HotplugEvent::Failed { .. })), "an edge retries");
        assert!(board.dclk.is_empty());
    }

    #[test]
    fn vpll_dclk_hits_cea_clocks() {
        for hz in [148_500_000, 74_250_000, 27_000_000, 297_000_000] {
            let v = rk3399_vpll_dclk(hz).unwrap();
            let vco = 24_000_000 * u64::from(v.fbdiv) / u64::from(v.refdiv);
            assert_eq!((v.hz, vco / u64::from(v.postdiv1) / u64::from(v.postdiv2) / u64::from(v.div)), (hz, hz), "{hz} exact: {v:?}");
            assert!((800_000_000..=3_200_000_000).contains(&vco) && v.postdiv1 >= v.postdiv2, "{v:?}");
        }
        let vga = rk3399_vpll_dclk(25_175_000).unwrap();
        assert!(vga.hz.abs_diff(25_175_000) * 1000 < 25_175_000, "VGA within 0.1 %: {vga:?}");
        assert_eq!((rk3399_vpll_dclk(0), rk3399_vpll_dclk(1_000_000_000)), (None, None));
    }
}
