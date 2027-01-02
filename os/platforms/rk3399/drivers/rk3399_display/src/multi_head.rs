//! Both RK3399 heads at once, as the Rigol DHO924S uses them: head 0 is VOPL driving the
//! 1024x600 MIPI-DSI LCD (PWM0 backlight), head 1 is VOPB driving DW-HDMI (hot
//! plugged). The two VOPs are separate blocks with separate shadow registers and pixel clocks,
//! so each head flips on its own frame start and nothing done to head 1 touches VOPL.
//!
//! Head 1's life: the HPD interrupt (or, if one is missed, a 250 ms poll of the HPD level)
//! reports a sink; its EDID (every block an HF-EEODB announces) is read over the DDC master and
//! parsed by `makepad_os_core::edid`, and kept while the sink stays plugged, also when none of
//! its modes can be driven; [`hdmi_modes`] lists the modes VOPB, the frame buffer and the
//! board's TMDS PHY settings can drive, and [`pick_hdmi_mode`] chooses one (1920x1080@60 when
//! offered); the board sets VOPB's pixel clock (`set_dclk(0, hz)`); VOPB is programmed and
//! committed, its next frame start proves the clock and timing, then the frame composer is set
//! and the TMDS PHY locks to that clock; the head joins the [`DisplayLayout`]. An EDID that does
//! not read (a plug still settling) is tried again on every poll.
//! [`Rk3399DualDisplay::set_hdmi_mode`] changes the mode of a plugged sink and goes back to the mode it had when the new one fails. On unplug VOPB goes to
//! standby, the head leaves the layout and its frame buffer goes back to the caller. None of it
//! touches head 0.
//!
//! Userspace and the kernel exchange reports and mode requests via the shared
//! [`HdmiMailbox`] after the PAL's last framebuffer row. The message slots each have
//! one writer. Neither side shares a heap allocation or holds a lock across the boundary.
//!
//! What head 1 is for is the user's [`HdmiOutputMode`] (persisted by the system, chosen in the
//! scope's settings): off (VOPB and the TMDS transmitter powered down, a plugged sink ignored), the
//! scope re-rendered natively on the HDMI sink (the heads mirrored: both at the desktop origin,
//! each at its own resolution), or the MakepadOS desktop extended onto it (the HDMI head right
//! of the LCD, for the window manager). Switching between the two driven modes reprograms
//! nothing; only the layout changes.
//!
//! Head 0 may be switched off while head 1 shows a picture ([`PanelPower`]): its backlight goes
//! dark and VOPL stops reading memory, its timing running on. Without a picture on a plugged
//! monitor it is always lit, whatever the setting says ([`Rk3399DualDisplay::sync_panel`]).
//!
//! Brightness: head 0 by the backlight PWM; head 1 by DDC/CI VCP 0x10 over the head's
//! `DdcBus`. The DW-HDMI DDC master cannot carry DDC/CI messages (see `hdmi`), so on this SoC
//! head 1 answers `Ddc(BusIo)` until a board routes the HDMI DDC lines to a general I2C bus.
#![forbid(unsafe_code)]

use crate::board::{DisplayBoard, Timing};
use crate::hdmi::{timing_from_mode, tmds_phy_for, Hdmi, HdmiError, TmdsPhyConfig};
use crate::mipi_dsi::set_backlight;
use crate::vop::{Framebuffer, Output, Vop, VopError};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::ddc_ci::{ddcci_set_brightness_pct, DdcError};
use makepad_os_core::display_layout::{ArrangeMode, ConnectorKind, DisplayLayout};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::edid::{match_display_mode, DisplayMode, ModeFilter, ParsedEdid, MAX_EDID_MODES};

pub const HEAD_LCD: u8 = 0;
pub const HEAD_HDMI: u8 = 1;
/// The VOP numbers of `DisplayBoard::set_dclk`, also the heads' display ids.
pub const VOPB_ID: u8 = 0;
pub const VOPL_ID: u8 = 1;
/// The fastest pixel clock VOPB and the TMDS PHY take here (4K30 / 1080p120 class).
pub const HDMI_MAX_PIXEL_HZ: u64 = 297_000_000;
/// The widest window `Vop::set_window`'s line-buffer modes cover.
pub const HDMI_MAX_HACTIVE: u32 = 1920;
/// Capacity of each independently allocated DMA32 buffer on head 1.
pub const HDMI_FB_MAX_BYTES: u64 = 8 << 20;
/// What head 1 can scan out before the PHY table is asked: progressive RGB within VOPB's pixel
/// clock and line buffer, in a frame that fits [`HDMI_FB_MAX_BYTES`].
pub const HDMI_MODE_FILTER: ModeFilter = ModeFilter { max_pixel_hz: HDMI_MAX_PIXEL_HZ, max_hactive: HDMI_MAX_HACTIVE, max_vactive: 0, max_fb_bytes: HDMI_FB_MAX_BYTES, allow_interlaced: false, allow_ycbcr420_only: false };
/// How far the pixel clock the board set may be off the mode's, in parts per million.
pub const HDMI_DCLK_TOLERANCE_PPM: u64 = 5_000;
/// How long a mode set waits for VOPB's frame start on the new timing (two frames at 24 Hz).
pub const HDMI_FRAME_START_NS: u64 = 100_000_000;
pub const HPD_POLL_NS: u64 = 250_000_000;
/// The DHO924S's 7" panel.
pub const LCD_WIDTH_MM: u16 = 154;
pub const LCD_HEIGHT_MM: u16 = 86;
pub const LCD_NAME: &str = "DHO LCD";
/// The panel's backlight, in permille, until [`Rk3399DualDisplay::set_brightness`] sets another.
pub const LCD_BACKLIGHT_PERMILLE: u32 = 900;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiHeadError {
    NoHead,
    NotLive,
    Vop(VopError),
    Hdmi(HdmiError),
    Ddc(DdcError),
    /// No mode of the sink fits VOPB, the PHY table and the clock limit (or the one asked for
    /// is not among them).
    NoMode,
    /// The caller had no frame buffer for the chosen mode.
    NoFramebuffer,
    /// The board set VOPB's pixel clock to `hz` (0: the PLL did not lock), too far from the mode's.
    PixelClock { hz: u64 },
}

impl core::fmt::Display for MultiHeadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoHead => f.write_str("no such head"),
            Self::NotLive => f.write_str("the head is not driven"),
            Self::Vop(VopError::NoVsync) => f.write_str("VOPB showed no frame start on the new timing"),
            Self::Vop(e) => write!(f, "VOPB: {e:?}"),
            Self::Hdmi(HdmiError::PhyNoLock(_)) => f.write_str("the HDMI TMDS PHY did not lock"),
            Self::Hdmi(e) => write!(f, "HDMI: {e:?}"),
            Self::Ddc(e) => write!(f, "DDC/CI: {e:?}"),
            Self::NoMode => f.write_str("no mode of the monitor fits VOPB (1920 wide, 297 MHz, 8 MiB) and the board's TMDS PHY settings"),
            Self::NoFramebuffer => f.write_str("no frame buffer for the mode"),
            Self::PixelClock { hz: 0 } => f.write_str("the pixel clock PLL did not lock"),
            Self::PixelClock { hz } => write!(f, "the pixel clock came out at {hz} Hz"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotplugEvent {
    Attached { mode: DisplayMode, fb: Framebuffer },
    /// The HDMI head went away; its frame buffer is the caller's again.
    Detached { fb: Framebuffer },
    /// A sink is there but cannot be driven; VOPB stays in standby. `fb` (if one was
    /// allocated) is the caller's again. Not repeated until the sink is replugged; one whose EDID
    /// did not read is still tried on every poll, silently.
    Failed { error: MultiHeadError, fb: Option<Framebuffer> },
}

/// What the HDMI head shows. The discriminants are the persisted byte (`to_u8`/`from_u8`);
/// `as_str`/`from_str` are the persisted and settings-UI word.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdmiOutputMode {
    /// VOPB in standby, the TMDS transmitter powered down; a plugged sink is not driven.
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

/// The user's setting for the built-in panel. `Off` holds only while a plugged monitor shows a
/// picture ([`Rk3399DualDisplay::panel_wanted`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelPower {
    #[default]
    On,
    Off,
}

impl PanelPower {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    /// The setting for a persisted word; surrounding whitespace is ignored.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        let s = s.trim();
        [Self::On, Self::Off].into_iter().find(|p| p.as_str() == s)
    }
}

pub const fn mode_from_timing(t: &Timing) -> DisplayMode {
    DisplayMode { pixel_hz: t.pixel_hz, hactive: t.hactive, hfp: t.hfp, hsync: t.hsync, hbp: t.hbp, vactive: t.vactive, vfp: t.vfp, vsync: t.vsync, vbp: t.vbp, hsync_high: t.hsync_high, vsync_high: t.vsync_high, interlaced: false, vic: 0, preferred: true }
}

/// The sink's modes head 1 can drive: [`HDMI_MODE_FILTER`] and PHY settings in `phy`; the
/// largest, then fastest, then the sink's preferred first. Returns how many went into `out`.
pub fn hdmi_modes(edid: &ParsedEdid, phy: &[(u64, TmdsPhyConfig)], out: &mut [DisplayMode]) -> usize {
    edid.filtered_modes(HDMI_MODE_FILTER, |m| tmds_phy_for(phy, m.pixel_hz).is_some(), out)
}

/// The HDMI mode for a sink, one of [`hdmi_modes`]: 1920x1080@60 when offered, else the first.
pub fn pick_hdmi_mode(edid: &ParsedEdid, phy: &[(u64, TmdsPhyConfig)]) -> Option<DisplayMode> {
    let mut modes = [DisplayMode::default(); MAX_EDID_MODES];
    let n = hdmi_modes(edid, phy, &mut modes);
    let modes = &modes[..n];
    match_display_mode(modes, 1920, 1080, Some(60)).or(modes.first().copied())
}

/// A mode as userspace lists it: size, refresh, whether the sink prefers it and whether head 1
/// can drive it (one of [`hdmi_modes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdmiModeSummary {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub preferred: bool,
    pub drivable: bool,
}

const REPORT_MAGIC: [u8; 4] = *b"HDR1";
const REQUEST_MAGIC: [u8; 4] = *b"HDQ1";

/// The kernel's answer to the request `(nonce, id)`; `text` is the mode set or why not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HdmiAnswer {
    pub nonce: u64,
    pub id: u32,
    pub ok: bool,
    pub text: String,
}

/// Snapshot of head 1 published by the kernel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HdmiReport {
    /// Changes with every change of head 1's state.
    pub generation: u64,
    pub output_mode: HdmiOutputMode,
    /// A sink is plugged and its EDID was read.
    pub connected: bool,
    /// VOPB scans out to it.
    pub live: bool,
    /// The built-in panel's setting, and whether it is dark now.
    pub panel: PanelPower,
    pub panel_dark: bool,
    pub fingerprint: u64,
    pub monitor: String,
    /// The sink's preferred mode, drivable or not.
    pub native: Option<HdmiModeSummary>,
    pub active: Option<HdmiModeSummary>,
    /// How many modes the EDID lists, before any filter.
    pub edid_modes: u8,
    /// The modes [`HDMI_MODE_FILTER`] lets through, in [`hdmi_modes`]' order; `drivable` marks
    /// the ones with PHY settings.
    pub modes: Vec<HdmiModeSummary>,
    /// Why a plugged sink is not driven; empty while it is.
    pub status: String,
    /// The answer to the newest request taken.
    pub answer: HdmiAnswer,
}

/// What userspace asks of head 1: `Hello` opens the exchange (it changes nothing), `Mode` sets a
/// mode (width, height, nominal Hz; `None`: automatic), `Output` what head 1 is for and `Panel`
/// the built-in panel's setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdmiAsk {
    Hello,
    Mode(Option<(u32, u32, Option<u32>)>),
    Output(HdmiOutputMode),
    Panel(PanelPower),
}

/// Requests are uniquely identified by a per-process nonce and a request counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdmiRequest {
    pub nonce: u64,
    pub id: u32,
    pub ask: HdmiAsk,
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let s = &s.as_bytes()[..s.len().min(u16::MAX as usize)];
    out.extend_from_slice(&(s.len() as u16).to_le_bytes());
    out.extend_from_slice(s);
}

fn put_mode(out: &mut Vec<u8>, m: Option<HdmiModeSummary>) {
    let m = m.unwrap_or_default();
    put_u32(out, m.width);
    put_u32(out, m.height);
    put_u32(out, m.refresh_mhz);
    out.push(m.preferred as u8 | (m.drivable as u8) << 1);
}

/// Little-endian fields off the front of a value; `None` once it runs out.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = (self.0.get(..n)?, self.0.get(n..)?);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = usize::from(self.u16()?);
        Some(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    fn mode(&mut self) -> Option<Option<HdmiModeSummary>> {
        let (width, height, refresh_mhz, flags) = (self.u32()?, self.u32()?, self.u32()?, self.u8()?);
        Some((width != 0).then_some(HdmiModeSummary { width, height, refresh_mhz, preferred: flags & 1 != 0, drivable: flags & 2 != 0 }))
    }
}

impl HdmiReport {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(96 + 13 * self.modes.len() + self.status.len() + self.answer.text.len());
        out.extend_from_slice(&REPORT_MAGIC);
        put_u64(&mut out, self.generation);
        out.push(self.output_mode.to_u8());
        // A kernel without the panel's bits leaves them 0: on and lit.
        out.push(self.connected as u8 | (self.live as u8) << 1 | (self.panel_dark as u8) << 2 | u8::from(self.panel == PanelPower::Off) << 3);
        put_u64(&mut out, self.fingerprint);
        put_str(&mut out, &self.monitor);
        put_mode(&mut out, self.native);
        put_mode(&mut out, self.active);
        out.push(self.edid_modes);
        out.push(self.modes.len().min(usize::from(u8::MAX)) as u8);
        for m in self.modes.iter().take(usize::from(u8::MAX)) {
            put_mode(&mut out, Some(*m));
        }
        put_str(&mut out, &self.status);
        put_u64(&mut out, self.answer.nonce);
        put_u32(&mut out, self.answer.id);
        out.push(self.answer.ok as u8);
        put_str(&mut out, &self.answer.text);
        out
    }

    /// `None` for a value that is not a whole report of this version.
    pub fn decode(v: &[u8]) -> Option<Self> {
        let mut f = Fields(v);
        if f.take(4)? != REPORT_MAGIC {
            return None;
        }
        let generation = f.u64()?;
        let output_mode = HdmiOutputMode::from_u8(f.u8()?)?;
        let flags = f.u8()?;
        let (fingerprint, monitor, native, active, edid_modes) = (f.u64()?, f.str()?, f.mode()?, f.mode()?, f.u8()?);
        let n = f.u8()?;
        let mut modes = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            modes.push(f.mode()??);
        }
        let status = f.str()?;
        let answer = HdmiAnswer { nonce: f.u64()?, id: f.u32()?, ok: f.u8()? != 0, text: f.str()? };
        f.0.is_empty().then_some(Self { generation, output_mode, connected: flags & 1 != 0, live: flags & 2 != 0, panel: if flags & 8 != 0 { PanelPower::Off } else { PanelPower::On }, panel_dark: flags & 4 != 0, fingerprint, monitor, native, active, edid_modes, modes, status, answer })
    }
}

impl HdmiRequest {
    pub fn encode(&self) -> [u8; 29] {
        let (kind, (w, h, hz)) = match self.ask {
            HdmiAsk::Hello => (0, (0, 0, None)),
            HdmiAsk::Mode(None) => (1, (0, 0, None)),
            HdmiAsk::Mode(Some(m)) => (2, m),
            HdmiAsk::Output(mode) => (3, (u32::from(mode.to_u8()), 0, None)),
            HdmiAsk::Panel(power) => (4, (u32::from(power == PanelPower::Off), 0, None)),
        };
        let mut out = [0; 29];
        out[..4].copy_from_slice(&REQUEST_MAGIC);
        out[4..12].copy_from_slice(&self.nonce.to_le_bytes());
        out[12..16].copy_from_slice(&self.id.to_le_bytes());
        out[16] = kind;
        out[17..21].copy_from_slice(&w.to_le_bytes());
        out[21..25].copy_from_slice(&h.to_le_bytes());
        out[25..29].copy_from_slice(&hz.unwrap_or(0).to_le_bytes());
        out
    }

    pub fn decode(v: &[u8]) -> Option<Self> {
        let mut f = Fields(v);
        if f.take(4)? != REQUEST_MAGIC {
            return None;
        }
        let (nonce, id, kind, w, h, hz) = (f.u64()?, f.u32()?, f.u8()?, f.u32()?, f.u32()?, f.u32()?);
        let ask = match kind {
            0 => HdmiAsk::Hello,
            1 => HdmiAsk::Mode(None),
            2 if w != 0 && h != 0 => HdmiAsk::Mode(Some((w, h, (hz != 0).then_some(hz)))),
            3 => HdmiAsk::Output(HdmiOutputMode::from_u8(u8::try_from(w).ok()?)?),
            4 if w <= 1 => HdmiAsk::Panel(if w == 1 { PanelPower::Off } else { PanelPower::On }),
            _ => return None,
        };
        f.0.is_empty().then_some(Self { nonce, id, ask })
    }
}

/// Ignore stale mode commands until the resident opens its session. Accept each id once.
#[derive(Debug, Default)]
pub struct HdmiRequestGate {
    last: Option<(u64, u32)>,
    answer: HdmiAnswer,
}

impl HdmiRequestGate {
    /// The answer to the newest request taken, for [`Rk3399DualDisplay::hdmi_report`].
    pub fn answer(&self) -> &HdmiAnswer {
        &self.answer
    }

    /// A Hello establishes the nonce for subsequent mode commands.
    pub fn take(&mut self, request: Option<&HdmiRequest>) -> Option<HdmiRequest> {
        let r = *request?;
        if r.ask != HdmiAsk::Hello && self.last.is_none_or(|(nonce, _)| nonce != r.nonce) {
            return None;
        }
        if self.last.replace((r.nonce, r.id)) == Some((r.nonce, r.id)) {
            return None;
        }
        match r.ask {
            HdmiAsk::Hello => {
                self.answer = HdmiAnswer { nonce: r.nonce, id: r.id, ok: true, text: String::new() };
                None
            }
            HdmiAsk::Mode(_) | HdmiAsk::Output(_) | HdmiAsk::Panel(_) => Some(r),
        }
    }

    pub fn answered(&mut self, answer: HdmiAnswer) {
        self.answer = answer;
    }
}

/// A release transfers the slot to its reader and the matching acknowledgement hands
/// it back. Atomic bytes keep concurrent access well-defined even for malformed messages.
#[repr(C)]
struct Message<const N: usize> {
    len: AtomicU32,
    data: [AtomicU8; N],
}

impl<const N: usize> Message<N> {
    const fn new() -> Self {
        Self { len: AtomicU32::new(0), data: [const { AtomicU8::new(0) }; N] }
    }

    fn occupied(&self) -> bool {
        self.len.load(Ordering::Acquire) != 0
    }

    fn send(&self, bytes: &[u8]) -> bool {
        if self.occupied() || bytes.is_empty() || bytes.len() > N {
            return false;
        }
        for (dst, src) in self.data.iter().zip(bytes) {
            dst.store(*src, Ordering::Relaxed);
        }
        self.len.store(bytes.len() as u32, Ordering::Release);
        true
    }

    fn receive(&self, out: &mut [u8]) -> Option<usize> {
        let len = self.len.load(Ordering::Acquire) as usize;
        if len == 0 { return None; }
        let valid = len <= N && len <= out.len();
        if valid {
            for (dst, src) in out[..len].iter_mut().zip(&self.data) {
                *dst = src.load(Ordering::Relaxed);
            }
        }
        self.len.store(0, Ordering::Release);
        valid.then_some(len)
    }
}

/// A full EDID mode list fits beside both variable-length status messages in the page.
const REPORT_CAPACITY: usize = 13 * MAX_EDID_MODES + 2048;
const DISPLAY_ABI: u32 = u32::from_le_bytes(*b"HDP1");

/// Board-local PAL extension. The kernel initializes this page before publishing the
/// framebuffer. The two wake keys are guest futex addresses checked by the scheduler.
#[repr(C, align(4096))]
pub struct HdmiMailbox {
    magic: u32,
    pub request_key: AtomicU64,
    pub report_key: AtomicU64,
    request: Message<29>,
    report: Message<REPORT_CAPACITY>,
    // One writer per direction. The GPU never writes a scanout address back to the kernel.
    offer: AtomicU64,
    bus: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    claimed: AtomicU64,
    returned: AtomicU64,
    present: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<HdmiMailbox>() == 4096);

impl HdmiMailbox {
    pub const fn new() -> Self {
        Self {
            magic: DISPLAY_ABI,
            request_key: AtomicU64::new(0),
            report_key: AtomicU64::new(0),
            request: Message::new(),
            report: Message::new(),
            offer: AtomicU64::new(0),
            bus: AtomicU32::new(0),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            claimed: AtomicU64::new(0),
            returned: AtomicU64::new(0),
            present: AtomicU32::new(0),
        }
    }

    pub fn compatible(&self) -> bool { self.magic == DISPLAY_ABI }

    pub fn take_request(&self) -> Option<HdmiRequest> {
        let mut bytes = [0; 29];
        let n = self.request.receive(&mut bytes)?;
        HdmiRequest::decode(&bytes[..n])
    }

    pub fn request_pending(&self) -> bool { self.request.occupied() }

    pub fn publish(&self, report: &HdmiReport) -> bool {
        self.report.send(&report.encode())
    }

    pub fn report_pending(&self) -> bool { self.report.occupied() }

    /// The single render worker claims an offered slot without waiting on VOPB. The
    /// claim/revoke handshake uses sequential consistency so a concurrent revocation
    /// either sees the claim or makes the second offer read fail.
    pub fn acquire(&self) -> Option<HdmiFrame> {
        let ticket = self.offer.load(Ordering::Acquire);
        if ticket == 0 || self.claimed.load(Ordering::Relaxed) == ticket { return None; }
        self.claimed.store(ticket, Ordering::SeqCst);
        if self.offer.load(Ordering::SeqCst) != ticket {
            self.release(ticket, false);
            return None;
        }
        let bus = self.bus.load(Ordering::Relaxed);
        let width = self.width.load(Ordering::Relaxed);
        let height = self.height.load(Ordering::Relaxed);
        let fb = hdmi_framebuffer(bus, width, height).filter(|_| bus != 0 && bus % 4096 == 0);
        if fb.is_none() { self.release(ticket, false); }
        Some(HdmiFrame { fb: fb?, ticket })
    }

    /// Call only after GPU writes have retired. A lost GPU holds its slot indefinitely.
    pub fn finish(&self, frame: HdmiFrame, present: bool) {
        self.release(frame.ticket, present);
    }

    fn release(&self, ticket: u64, present: bool) {
        self.present.store(u32::from(present), Ordering::Relaxed);
        self.returned.store(ticket, Ordering::Release);
    }
}

impl Default for HdmiMailbox {
    fn default() -> Self { Self::new() }
}

/// Head 1's buffer at `bus` for a mode of `width` x `height`: how the kernel scans it out and
/// userspace renders it. `None` if it does not fit [`HDMI_FB_MAX_BYTES`] or VOPB's line buffer.
pub fn hdmi_framebuffer(bus: u32, width: u32, height: u32) -> Option<Framebuffer> {
    if !(1..=HDMI_MAX_HACTIVE).contains(&width) || height == 0 { return None; }
    let fb = Framebuffer::gpu_aligned(bus, width, height);
    (u64::from(fb.stride_bytes) * u64::from(height) <= HDMI_FB_MAX_BYTES).then_some(fb)
}

/// A DMA32 back buffer held by the render worker until the GPU fence retires.
#[must_use]
pub struct HdmiFrame {
    pub fb: Framebuffer,
    ticket: u64,
}

/// Head 1's buffers: one scans out, one waits for the frame start that latches it, one is the
/// renderer's. With two, a frame begun before the last one latched finds no buffer.
pub const HDMI_BUFFERS: usize = 3;

/// Kernel-side ownership. Only the renderer's ticket and completion flag cross back
/// through the mailbox. Scanout addresses always come from the board's allocations.
#[derive(Default)]
pub struct HdmiSwapchain {
    ticket: u64,
    offered: Option<Framebuffer>,
    /// Finished while the flip before it was still pending.
    ready: Option<Framebuffer>,
    pending: Option<Framebuffer>,
    saw_fs: bool,
    flips: u64,
    /// Where the search for the next buffer starts: at the one offered, and past it once the
    /// renderer returned it.
    next: usize,
}

impl HdmiSwapchain {
    /// Offer a buffer that is not scanning, pending or ready; 0 in `buses` is a missing one.
    /// They take turns: the encoder may still read the one the renderer just gave back unshown.
    pub fn offer<M: Mmio>(&mut self, display: &Rk3399DualDisplay<M>, page: &HdmiMailbox, buses: [u32; HDMI_BUFFERS]) {
        if self.offered.is_some() || self.ready.is_some() { return; }
        let Some(active) = display.hdmi_framebuffer() else { return };
        if !buses.contains(&active.bus) { return; }
        let pending = self.pending.map(|fb| fb.bus);
        let free = |bus| bus != 0 && bus != active.bus && Some(bus) != pending;
        let Some(i) = (0..HDMI_BUFFERS).map(|n| (self.next + n) % HDMI_BUFFERS).find(|&i| free(buses[i])) else { return };
        let bus = buses[i];
        self.next = i;
        self.ticket = self.ticket.wrapping_add(1).max(1);
        self.offered = Some(Framebuffer { bus, ..active });
        page.bus.store(bus, Ordering::Relaxed);
        page.width.store(active.width, Ordering::Relaxed);
        page.height.store(active.height, Ordering::Relaxed);
        page.offer.store(self.ticket, Ordering::Release);
    }

    /// Moves finished frames towards the screen: takes a latched flip, takes the renderer's
    /// buffer back once it returned it, and flips to a finished one when no flip is pending.
    pub fn service<M: Mmio>(&mut self, display: &mut Rk3399DualDisplay<M>, page: &HdmiMailbox) {
        if let Some(fb) = self.pending.filter(|_| display.vopb.take_flip(&mut self.saw_fs)) {
            self.pending = None;
            if let Some((_, current)) = display.scanout.as_mut() {
                *current = fb;
                display.hdmi_shown = true;
            }
        }
        if let Some(fb) = self.offered.filter(|_| page.returned.load(Ordering::Acquire) == self.ticket) {
            self.offered = None;
            self.next = (self.next + 1) % HDMI_BUFFERS;
            page.offer.store(0, Ordering::SeqCst);
            if page.present.load(Ordering::Relaxed) != 0 { self.ready = Some(fb); }
        }
        if self.pending.is_none() && display.hdmi.connected() {
            let Some(fb) = self.ready.take() else { return };
            display.vopb.clear_frame_events();
            if display.flip(HEAD_HDMI, fb.bus).is_ok() {
                self.saw_fs = false;
                self.pending = Some(fb);
                self.flips += 1;
            }
        }
    }

    /// Drain before reconfiguration, revoking an unused offer. While a frame is being rendered
    /// or awaiting a frame-start latch, no buffer is available for a mode change.
    pub fn quiescent<M: Mmio>(&mut self, display: &mut Rk3399DualDisplay<M>, page: &HdmiMailbox) -> bool {
        self.service(display, page);
        if !display.hdmi.connected() {
            self.ready = None;
            if self.pending.take().is_some() {
                // A sink may disappear without another FS. Keep every allocation
                // pinned and withhold further offers until a new mode is live.
                display.detach_hdmi();
                display.next_poll_ns = 0;
            }
        }
        if self.pending() { return false; }
        if self.offered.is_none() { return true; }
        page.offer.store(0, Ordering::SeqCst);
        // Claimed: `service` takes it back once the renderer returned it.
        if page.claimed.load(Ordering::SeqCst) == self.ticket { return false; }
        self.offered = None;
        true
    }

    /// A finished frame is not on screen yet: come back at the next frame start.
    pub fn pending(&self) -> bool { self.pending.is_some() || self.ready.is_some() }

    /// Flips committed since the start.
    pub fn flips(&self) -> u64 { self.flips }
}

/// Where userspace's side of the exchange takes requests from and hands reports and answers to.
pub trait HdmiSink {
    /// The next mode request to send: ticket and mode (`None`: automatic).
    fn next_request(&self) -> Option<(u32, Option<(u32, u32, Option<u32>)>)>;
    /// The next request of any kind to send, with its ticket.
    fn next_ask(&self) -> Option<(u32, HdmiAsk)> {
        self.next_request().map(|(ticket, mode)| (ticket, HdmiAsk::Mode(mode)))
    }
    fn publish(&self, report: HdmiReport);
    fn answer(&self, ticket: u32, result: Result<(), String>);
}

/// How long a mode request waits for the kernel's answer.
pub const HDMI_ANSWER_NS: u64 = 5_000_000_000;

/// Userspace's side of the exchange with the kernel's HDMI worker. Its nonce (random per
/// process) comes back in every report once the kernel took its `Hello`, so a report of a
/// previous boot or process is never taken; one request is in flight at a time.
pub struct HdmiExchange {
    nonce: u64,
    hello_sent: bool,
    hello_deadline: Option<u64>,
    joined: bool,
    next_id: u32,
    /// Ticket, request id and deadline of the request the kernel has not answered yet.
    in_flight: Option<(u32, u32, u64)>,
    buf: [u8; REPORT_CAPACITY],
}

impl HdmiExchange {
    pub fn new(nonce: u64) -> Self {
        Self { nonce: nonce.max(1), hello_sent: false, hello_deadline: None, joined: false, next_id: 0, in_flight: None, buf: [0; REPORT_CAPACITY] }
    }

    /// The kernel answered this process's `Hello`: its reports are taken.
    pub fn joined(&self) -> bool {
        self.joined
    }

    pub fn deadline_ns(&self) -> Option<u64> {
        self.hello_deadline.or_else(|| self.in_flight.map(|(_, _, deadline)| deadline))
    }

    /// Returns true if the kernel should wake for a request or a freed report slot.
    pub fn turn(&mut self, sink: &impl HdmiSink, mailbox: &HdmiMailbox, now: u64) -> bool {
        let mut changed = false;
        if !self.hello_sent {
            self.hello_sent = mailbox.request.send(&HdmiRequest { nonce: self.nonce, id: 0, ask: HdmiAsk::Hello }.encode());
            changed = self.hello_sent;
        }
        if let Some(n) = mailbox.report.receive(&mut self.buf) {
            changed = true;
            if let Some(report) = HdmiReport::decode(&self.buf[..n]) {
                self.take_report(sink, report);
            }
        }
        if !self.joined {
            let deadline = self.hello_deadline.get_or_insert_with(|| now.saturating_add(HDMI_ANSWER_NS));
            if now >= *deadline {
                self.hello_deadline = None;
                if let Some((ticket, _)) = sink.next_ask() {
                    sink.answer(ticket, Err("HDMI display service did not start".into()));
                }
            }
            return changed;
        }
        if let Some((ticket, _, _)) = self.in_flight.filter(|&(_, _, deadline)| now >= deadline) {
            self.in_flight = None;
            sink.answer(ticket, Err(format!("the HDMI head did not answer within {} s", HDMI_ANSWER_NS / 1_000_000_000)));
        }
        if self.in_flight.is_some() {
            return changed;
        }
        let Some((ticket, ask)) = sink.next_ask() else { return changed };
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let request = HdmiRequest { nonce: self.nonce, id: self.next_id, ask };
        if mailbox.request.send(&request.encode()) {
            self.in_flight = Some((ticket, self.next_id, now.saturating_add(HDMI_ANSWER_NS)));
            changed = true;
        } else {
            sink.answer(ticket, Err("HDMI command slot is busy".into()));
        }
        changed
    }

    fn take_report(&mut self, sink: &impl HdmiSink, report: HdmiReport) {
        if report.answer.nonce != self.nonce {
            return;
        }
        self.joined = true;
        self.hello_deadline = None;
        let answer = report.answer.clone();
        // The state first, so who asked never sees the answer beside the state before it.
        sink.publish(report);
        if let Some((ticket, _, _)) = self.in_flight.filter(|&(_, id, _)| id == answer.id) {
            self.in_flight = None;
            sink.answer(ticket, if answer.ok { Ok(()) } else { Err(answer.text) });
        }
    }
}

fn mode_text(m: &DisplayMode) -> String {
    format!("{}x{}@{}.{:02} Hz", m.hactive, m.vactive, m.refresh_mhz() / 1000, m.refresh_mhz() % 1000 / 10)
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
    /// Head 1's mode and frame buffer while VOPB scans out.
    scanout: Option<(DisplayMode, Framebuffer)>,
    /// The plugged sink's EDID, kept until it is unplugged or head 1 is switched off.
    hdmi_edid: Option<ParsedEdid>,
    /// Why the plugged sink is not driven.
    hdmi_error: Option<MultiHeadError>,
    /// The mode last set on request, by the EDID fingerprint of the sink it was set for: that
    /// sink gets it again when it is replugged.
    hdmi_request: Option<(u64, (u32, u32, Option<u32>))>,
    hdmi_generation: u64,
    hdmi_failed: bool,
    hdmi_mode: HdmiOutputMode,
    /// The monitor has shown a frame since the head went live: until then it is black.
    hdmi_shown: bool,
    lcd_live: bool,
    panel: PanelPower,
    /// What [`Self::sync_panel`] last did to the panel.
    panel_dark: bool,
    lcd_permille: u32,
    next_poll_ns: u64,
}

impl<M: Mmio> Rk3399DualDisplay<M> {
    pub fn new(vopl: Vop<M>, vopb: Vop<M>, hdmi: Hdmi<M>, phy: &'static [(u64, TmdsPhyConfig)]) -> Self {
        Self { vopl, vopb, hdmi, layout: DisplayLayout::empty(), phy, scanout: None, hdmi_edid: None, hdmi_error: None, hdmi_request: None, hdmi_generation: 0, hdmi_failed: false, hdmi_mode: HdmiOutputMode::MakepadOsDesktop, hdmi_shown: false, lcd_live: false, panel: PanelPower::On, panel_dark: false, lcd_permille: LCD_BACKLIGHT_PERMILLE, next_poll_ns: 0 }
    }

    /// The plugged sink's EDID (also when none of its modes can be driven).
    pub fn hdmi_edid(&self) -> Option<&ParsedEdid> {
        self.hdmi_edid.as_ref()
    }

    /// The plugged sink's modes head 1 can drive ([`hdmi_modes`]); 0 without a sink.
    pub fn hdmi_modes(&self, out: &mut [DisplayMode]) -> usize {
        self.hdmi_edid.as_ref().map_or(0, |e| hdmi_modes(e, self.phy, out))
    }

    /// Head 1's mode while it scans out.
    pub fn hdmi_active_mode(&self) -> Option<DisplayMode> {
        self.scanout.map(|(m, _)| m)
    }

    pub fn hdmi_framebuffer(&self) -> Option<Framebuffer> {
        self.scanout.map(|(_, fb)| fb)
    }

    /// Why the plugged sink is not driven.
    pub fn hdmi_error(&self) -> Option<MultiHeadError> {
        self.hdmi_error
    }

    /// Changes with every change of head 1's state (sink, EDID, mode, output mode, error).
    pub fn hdmi_generation(&self) -> u64 {
        self.hdmi_generation
    }

    /// Head 1's state for userspace, with `answer` echoed.
    pub fn hdmi_report(&self, answer: &HdmiAnswer) -> HdmiReport {
        let edid = self.hdmi_edid.as_ref();
        let mut fit = [DisplayMode::default(); MAX_EDID_MODES];
        let n = edid.map_or(0, |e| e.filtered_modes(HDMI_MODE_FILTER, |_| true, &mut fit));
        let fit = &fit[..n];
        let summary = |m: &DisplayMode| HdmiModeSummary {
            width: m.hactive,
            height: m.vactive,
            refresh_mhz: m.refresh_mhz(),
            preferred: m.preferred,
            drivable: fit.iter().any(|f| f.same_timing(m)) && tmds_phy_for(self.phy, m.pixel_hz).is_some(),
        };
        let status = match self.hdmi_error {
            Some(MultiHeadError::NoMode) if self.phy.is_empty() => "no TMDS PHY settings are known for this board yet".to_string(),
            Some(e) => e.to_string(),
            None => String::new(),
        };
        HdmiReport {
            generation: self.hdmi_generation,
            output_mode: self.hdmi_mode,
            connected: edid.is_some(),
            live: self.scanout.is_some(),
            panel: self.panel,
            panel_dark: self.panel_dark,
            fingerprint: edid.map_or(0, |e| e.edid_fingerprint),
            monitor: edid.map_or("", |e| e.display_name()).to_string(),
            native: edid.map(|e| summary(&e.preferred_mode)).filter(|m| m.width != 0),
            active: self.scanout.map(|(m, _)| summary(&m)),
            edid_modes: edid.map_or(0, |e| e.modes().len().min(usize::from(u8::MAX)) as u8),
            modes: fit.iter().map(summary).collect(),
            status,
            answer: answer.clone(),
        }
    }

    /// Applies a request [`HdmiRequestGate::take`] gave; the answer says what head 1 shows now.
    /// After an output switched on the next [`Self::poll_hotplug`] is due at once.
    pub fn apply_hdmi_request(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, req: &HdmiRequest, fb_for: impl FnOnce(&DisplayMode) -> Option<Framebuffer>) -> HdmiAnswer {
        let (ok, text) = match req.ask {
            HdmiAsk::Hello => (true, String::new()),
            HdmiAsk::Mode(ask) => match self.set_hdmi_mode(board, clock, ask, fb_for) {
                Ok(m) => (true, mode_text(&m)),
                Err(e) => match self.hdmi_active_mode() {
                    Some(m) => (false, format!("{e}; still {}", mode_text(&m))),
                    None => (false, e.to_string()),
                },
            },
            // The board keeps head 1's buffers.
            HdmiAsk::Output(mode) => {
                let _ = self.set_hdmi_output_mode(mode);
                (true, mode.as_str().into())
            }
            HdmiAsk::Panel(power) => {
                self.set_panel_power(power);
                (true, power.as_str().into())
            }
        };
        self.sync_panel(board);
        HdmiAnswer { nonce: req.nonce, id: req.id, ok, text }
    }

    pub fn hdmi_output_mode(&self) -> HdmiOutputMode {
        self.hdmi_mode
    }

    /// Switches what head 1 is for. To `Off`: a live head leaves the layout, VOPB goes to
    /// standby and the TMDS transmitter powers down; its frame buffer is returned. From `Off`:
    /// the next `poll_hotplug` attaches a plugged sink (no edge needed). Between the two driven modes:
    /// only the layout's arrangement changes. Head 0 is never touched.
    pub fn set_hdmi_output_mode(&mut self, mode: HdmiOutputMode) -> Option<Framebuffer> {
        let was = core::mem::replace(&mut self.hdmi_mode, mode);
        if mode == was {
            return None;
        }
        self.layout.set_arrange(mode.arrange());
        self.hdmi_generation += 1;
        if mode != HdmiOutputMode::Off {
            if was == HdmiOutputMode::Off {
                self.hdmi_failed = false;
                self.next_poll_ns = 0;
            }
            return None;
        }
        self.hdmi_failed = false;
        self.detach_hdmi()
    }

    pub fn panel_power(&self) -> PanelPower {
        self.panel
    }

    pub fn panel_dark(&self) -> bool {
        self.panel_dark
    }

    /// The user's setting for the built-in panel; [`Self::sync_panel`] acts on it.
    pub fn set_panel_power(&mut self, power: PanelPower) {
        if core::mem::replace(&mut self.panel, power) != power {
            self.hdmi_generation += 1;
        }
    }

    /// Whether the built-in panel must be lit. Only a monitor that is plugged in now and has shown
    /// a frame lets the setting switch it off, so there is always a screen to see. The plug's
    /// level is read here: a head that cannot be detached yet does not keep the panel dark.
    pub fn panel_wanted(&self) -> bool {
        self.panel == PanelPower::On || !self.hdmi_live() || !self.hdmi_shown || !self.hdmi.connected()
    }

    /// Lights or darkens the panel as [`Self::panel_wanted`] says; whether that changed anything.
    /// Call it on every turn, before anything that can wait. Dark: the backlight is off and WIN0
    /// reads no memory. VOPL's timing runs on, so the DSI link keeps its sync, a flip on its way
    /// still latches, and the way back needs no panel bring-up.
    pub fn sync_panel(&mut self, board: &mut impl DisplayBoard) -> bool {
        let dark = self.lcd_live && !self.panel_wanted();
        if dark == self.panel_dark { return false; }
        self.panel_dark = dark;
        self.hdmi_generation += 1;
        if dark {
            set_backlight(board, 0);
            self.vopl.enable_window(false);
        } else {
            self.vopl.enable_window(true);
            set_backlight(board, self.lcd_permille);
        }
        true
    }

    /// VOPB to standby, the TMDS transmitter off (the HPD comparator stays on).
    fn stop_hdmi(&self) {
        self.hdmi.phy_idle();
        self.vopb.standby(true);
    }

    /// VOPB to standby, head 1 out of the layout and the sink forgotten; its frame buffer if it
    /// was live.
    fn detach_hdmi(&mut self) -> Option<Framebuffer> {
        self.stop_hdmi();
        self.hdmi_edid = None;
        self.hdmi_error = None;
        self.hdmi_generation += 1;
        let fb = self.scanout.take().map(|(_, fb)| fb);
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
        let panel = ParsedEdid::fixed_panel(mode_from_timing(&Timing::PANEL_1024X600), LCD_WIDTH_MM, LCD_HEIGHT_MM, LCD_NAME.as_bytes());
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
        self.scanout.is_some()
    }

    /// Head 1 is live, its sink still there and no hot-plug change waits: [`Self::poll_hotplug`]
    /// has nothing to do, so frames need not be drained for it.
    pub fn hdmi_settled(&self) -> bool {
        self.hdmi_live() && self.hdmi.connected() && !self.hdmi.hotplug_pending()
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
        match (self.hdmi.connected(), self.scanout.is_some()) {
            (true, false) if edge.is_some() || !self.hdmi_failed || self.edid_unread() => self.attach_hdmi(board, clock, alloc_fb),
            (false, true) => self.detach_hdmi().map(|fb| HotplugEvent::Detached { fb }),
            (false, false) => {
                if self.hdmi_edid.is_some() || self.hdmi_error.is_some() {
                    self.detach_hdmi();
                }
                self.hdmi_failed = false;
                None
            }
            _ => None,
        }
    }

    /// How long [`Self::poll_hotplug`] has nothing to do while the HPD interrupt is delivered:
    /// `None` until it fires. A sink that is there but neither shown nor given up is tried again.
    pub fn hotplug_wait_ns(&self) -> Option<u64> {
        if self.hdmi.hotplug_pending() { return Some(0); }
        let settled = self.hdmi_mode == HdmiOutputMode::Off
            || if self.hdmi.connected() { self.scanout.is_some() || self.hdmi_failed && !self.edid_unread() } else { self.scanout.is_none() };
        (!settled).then_some(HPD_POLL_NS)
    }

    /// A sink is there and the last try to read its EDID failed.
    fn edid_unread(&self) -> bool {
        self.hdmi_error.is_some() && self.hdmi_edid.is_none()
    }

    /// The mode for a freshly read sink: the one last set on request for it, if it can still be
    /// driven, else [`pick_hdmi_mode`].
    fn wanted_mode(&self, edid: &ParsedEdid) -> Option<DisplayMode> {
        let mut modes = [DisplayMode::default(); MAX_EDID_MODES];
        let n = hdmi_modes(edid, self.phy, &mut modes);
        let modes = &modes[..n];
        let asked = self.hdmi_request.filter(|&(fp, _)| fp == edid.edid_fingerprint);
        asked.and_then(|(_, (w, h, hz))| match_display_mode(modes, w, h, hz)).or_else(|| pick_hdmi_mode(edid, self.phy))
    }

    fn attach_hdmi(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, alloc_fb: impl FnOnce(&DisplayMode) -> Option<Framebuffer>) -> Option<HotplugEvent> {
        let read = self.hdmi.read_edid(clock);
        // Still no EDID: nothing changed since it was reported.
        if read.is_err() && self.edid_unread() { return None; }
        self.hdmi_generation += 1;
        let edid = match read {
            Ok(edid) => edid,
            Err(e) => {
                self.hdmi_edid = None;
                return Some(self.attach_failed(MultiHeadError::Hdmi(e), None));
            }
        };
        let mode = self.wanted_mode(&edid);
        self.hdmi_edid = Some(edid);
        let Some(mode) = mode else { return Some(self.attach_failed(MultiHeadError::NoMode, None)) };
        let Some(fb) = alloc_fb(&mode) else { return Some(self.attach_failed(MultiHeadError::NoFramebuffer, None)) };
        if let Err(e) = self.program_hdmi(board, clock, &mode, &fb) {
            return Some(self.attach_failed(e, Some(fb)));
        }
        self.layout.apply_hotplug(HEAD_HDMI, u32::from(VOPB_ID), ConnectorKind::Hdmi, self.hdmi_edid.as_ref());
        self.go_live(mode, fb);
        Some(HotplugEvent::Attached { mode, fb })
    }

    fn attach_failed(&mut self, error: MultiHeadError, fb: Option<Framebuffer>) -> HotplugEvent {
        self.stop_hdmi();
        self.hdmi_failed = true;
        self.hdmi_error = Some(error);
        HotplugEvent::Failed { error, fb }
    }

    fn go_live(&mut self, mode: DisplayMode, fb: Framebuffer) {
        self.layout.set_head_mode(HEAD_HDMI, mode, None);
        // A mode change keeps the picture for all but a frame or two; a new head is black.
        self.hdmi_shown &= self.scanout.is_some();
        self.scanout = Some((mode, fb));
        self.hdmi_failed = false;
        self.hdmi_error = None;
    }

    /// VOPB, its pixel clock and the TMDS PHY on `mode`, scanning `fb`, confirmed
    /// by VOPB frame starts and the PHY's lock. VOPL is not touched.
    fn program_hdmi(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, mode: &DisplayMode, fb: &Framebuffer) -> Result<(), MultiHeadError> {
        // No picture while the pixel clock changes.
        self.hdmi.phy_idle();
        let set = self.program_hdmi_mode(board, clock, mode, fb);
        if set.is_err() {
            // Powering the PHY down and up can toggle HPD: that edge is not a replug.
            self.hdmi.phy_idle();
            clock.wait(1_000_000);
            self.hdmi.take_hotplug();
        }
        set
    }

    fn program_hdmi_mode(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, mode: &DisplayMode, fb: &Framebuffer) -> Result<(), MultiHeadError> {
        let phy = tmds_phy_for(self.phy, mode.pixel_hz).ok_or(MultiHeadError::NoMode)?;
        let hz = board.set_dclk(VOPB_ID, mode.pixel_hz);
        if u128::from(hz.abs_diff(mode.pixel_hz)) * 1_000_000 > u128::from(mode.pixel_hz) * u128::from(HDMI_DCLK_TOLERANCE_PPM) {
            return Err(MultiHeadError::PixelClock { hz });
        }
        let t = timing_from_mode(mode);
        self.vopb.set_mode(&t, Output::Hdmi);
        self.vopb.set_window(fb).map_err(MultiHeadError::Vop)?;
        self.vopb.commit_mode(clock, HDMI_FRAME_START_NS).map_err(MultiHeadError::Vop)?;
        self.hdmi.set_mode(clock, &t, &phy).map_err(MultiHeadError::Hdmi)
    }

    /// Head 1 of a plugged sink to `request` (width, height, nominal Hz; `None`: automatic, as on
    /// attach), one of [`Self::hdmi_modes`]. `fb_for` gives the head's frame buffer laid out for
    /// the new mode: the board keeps one buffer large enough for every listed mode
    /// ([`HDMI_FB_MAX_BYTES`]), so the one it replaces needs no handing back. When the new mode
    /// fails (pixel clock, PHY lock, no frame start), head 1 goes back to the mode it had; if
    /// that fails too, VOPB goes to standby and the head leaves the layout. Asking for the mode
    /// already shown changes nothing. VOPL is never touched.
    pub fn set_hdmi_mode(&mut self, board: &mut impl DisplayBoard, clock: &impl Clock, request: Option<(u32, u32, Option<u32>)>, fb_for: impl FnOnce(&DisplayMode) -> Option<Framebuffer>) -> Result<DisplayMode, MultiHeadError> {
        let Some(edid) = self.hdmi_edid.as_ref().filter(|_| self.hdmi_mode != HdmiOutputMode::Off) else {
            return Err(MultiHeadError::NotLive);
        };
        let fingerprint = edid.edid_fingerprint;
        let mut modes = [DisplayMode::default(); MAX_EDID_MODES];
        let n = hdmi_modes(edid, self.phy, &mut modes);
        let modes = &modes[..n];
        let mode = match request {
            Some((w, h, hz)) => match_display_mode(modes, w, h, hz),
            None => pick_hdmi_mode(edid, self.phy),
        };
        let mode = mode.ok_or(MultiHeadError::NoMode)?;
        let remember = |d: &mut Self| d.hdmi_request = request.map(|r| (fingerprint, r));
        if self.scanout.is_some_and(|(live, _)| live.same_timing(&mode)) {
            remember(self);
            return Ok(mode);
        }
        let fb = fb_for(&mode).ok_or(MultiHeadError::NoFramebuffer)?;
        self.hdmi_generation += 1;
        let before = self.scanout;
        let Err(error) = self.program_hdmi(board, clock, &mode, &fb) else {
            if before.is_none() {
                self.layout.apply_hotplug(HEAD_HDMI, u32::from(VOPB_ID), ConnectorKind::Hdmi, self.hdmi_edid.as_ref());
            }
            self.go_live(mode, fb);
            remember(self);
            return Ok(mode);
        };
        if let Some((m, f)) = before {
            if self.program_hdmi(board, clock, &m, &f).is_ok() {
                return Err(error);
            }
            self.layout.apply_hotplug(HEAD_HDMI, u32::from(VOPB_ID), ConnectorKind::Hdmi, None);
        }
        self.stop_hdmi();
        self.scanout = None;
        self.hdmi_failed = true;
        self.hdmi_error = Some(error);
        Err(error)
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
                self.lcd_permille = u32::from(pct) * 10;
                if !self.panel_dark { set_backlight(board, self.lcd_permille); }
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
    use crate::hdmi::tests::{cta_block, edid_1080p, seal, sim, sim_rom};
    use crate::hdmi::{bits as hbits, reg as hreg};
    use crate::mmio::sim::{FakeClock, RegSim};
    use crate::vop::{bits, reg, timing_words};
    use crate::Pin;
    use alloc::vec::Vec;
    use makepad_os_core::display_layout::DisplayRect;
    use makepad_os_core::edid::parse_edid_blocks;

    /// Made-up PHY settings: the model locks on any.
    const CFG: TmdsPhyConfig = TmdsPhyConfig { cpce_ctrl: 1, gmp_ctrl: 2, curr_ctrl: 3, txterm: 4, cksymtx_ctrl: 5, vlev_ctrl: 6 };
    static PHY: [(u64, TmdsPhyConfig); 1] = [(165_000_000, CFG)];

    #[derive(Default)]
    struct Board {
        dclk: Vec<(u8, u64)>,
        pwm: Option<(u32, u32)>,
        /// Clocks whose PLL does not lock (`set_dclk` answers 0); `u64::MAX`: none locks.
        no_lock: Vec<u64>,
    }

    impl DisplayBoard for Board {
        fn set_gpio(&mut self, _: Pin, _: bool) {}
        fn set_pwm(&mut self, period_ns: u32, duty_ns: u32) {
            self.pwm = Some((period_ns, duty_ns));
        }
        fn set_dclk(&mut self, vop: u8, hz: u64) -> u64 {
            self.dclk.push((vop, hz));
            if self.no_lock.iter().any(|&n| n == hz || n == u64::MAX) { 0 } else { hz }
        }
    }

    /// A VOP whose pixel clock runs: a frame start is always pending.
    fn vop_running() -> RegSim {
        let s = RegSim::new();
        s.on_read(|_, off| (off == reg::INTR_RAW_STATUS0).then_some(bits::INTR_FS));
        s
    }

    /// The 1080p60 sink with a CTA block adding 720p60 (VIC 4), 4K60 (VIC 97) and 1080p120
    /// (VIC 63, 297 MHz).
    fn edid_with_cta() -> [[u8; 128]; 2] {
        let mut base = edid_1080p();
        base[126] = 1;
        seal(&mut base);
        [base, cta_block(&[0x44, 16, 4, 97, 63])]
    }

    fn hpd(s: &RegSim, plugged: bool, irq: bool) {
        s.set(hreg::PHY_STAT0 * 4, if plugged { hbits::PHY_HPD } else { 0 });
        if irq {
            s.set(hreg::IH_PHY_STAT0 * 4, hbits::IH_PHY_HPD);
        }
    }

    #[test]
    fn rk3399_dual_head_vopl_lcd_vopb_hdmi_hotplug_and_ddcci() {
        let (vopl, vopb, (hdmi, _)) = (RegSim::new(), vop_running(), sim(edid_1080p(), false));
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
        assert_eq!((d.hdmi_edid().map(|e| e.manufacturer), d.hdmi_active_mode(), d.hdmi_error()), (Some(*b"MKP"), Some(got), None), "the sink's EDID kept");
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
        assert_eq!(hdmi.get(hreg::PHY_CONF0 * 4), hbits::CONF0_IDLE, "transmitter off, ready to see the next sink");
        assert!(d.hdmi_edid().is_none() && d.hdmi_active_mode().is_none(), "the unplugged sink forgotten");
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

        let (vopl, vopb, (hdmi, _)) = (RegSim::new(), vop_running(), sim(edid_1080p(), false));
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
        assert_eq!(hdmi.get(hreg::PHY_CONF0 * 4), hbits::CONF0_IDLE, "transmitter off, a sink still seen");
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
        assert_eq!(hdmi.get(hreg::PHY_CONF0 * 4), hbits::CONF0_IDLE);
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
        // every poll; replugging tries again. Its EDID is kept and reported all the while.
        static NO_PHY: [(u64, TmdsPhyConfig); 0] = [];
        let (hdmi, _) = sim(edid_1080p(), true);
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(RegSim::new()), Hdmi::new(hdmi.clone()), &NO_PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        d.start_hotplug();
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| None), Some(HotplugEvent::Failed { error: MultiHeadError::NoMode, fb: None }));
        assert_eq!(d.vopb.m.get(reg::SYS_CTRL) & bits::STANDBY, bits::STANDBY);
        let r = d.hdmi_report(&HdmiAnswer::default());
        assert_eq!((r.connected, r.live, r.edid_modes, r.monitor.as_str()), (true, false, 1, "MKP 1234"), "the EDID kept");
        assert_eq!(r.modes.iter().map(|m| (m.width, m.height, m.drivable)).collect::<Vec<_>>(), [(1920, 1080, false)], "listed, not drivable");
        assert_eq!((r.native.map(|m| (m.width, m.height, m.refresh_mhz)), r.status.as_str()), (Some((1920, 1080, 60_000)), "no TMDS PHY settings are known for this board yet"));
        assert_eq!(d.set_hdmi_mode(&mut board, &clock, None, |_| None), Err(MultiHeadError::NoMode), "no mode to ask for");
        clock.now.set(HPD_POLL_NS);
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| None), None, "not retried by the level poll");
        hpd(&hdmi, true, true);
        assert_eq!(d.hotplug_wait_ns(), Some(0), "the change is there to take");
        assert!(matches!(d.poll_hotplug(&mut board, &clock, |_| None), Some(HotplugEvent::Failed { .. })), "an edge retries");
        assert_eq!(d.hotplug_wait_ns(), None, "given up until the sink changes");
        assert!(board.dclk.is_empty());
        let generation = d.hdmi_generation();
        hpd(&hdmi, false, true);
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| None), None);
        assert!(d.hdmi_edid().is_none() && d.hdmi_generation() > generation, "unplugged: forgotten, and that is a change");
        assert!(!d.hdmi_report(&HdmiAnswer::default()).connected);

        // A VOPB that shows no frame start (its pixel clock not running) fails the attach.
        let (hdmi, _) = sim(edid_1080p(), true);
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(RegSim::new()), Hdmi::new(hdmi), &PHY);
        let fb = Framebuffer::packed(0x2000_0000, 1920, 1080);
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| Some(fb)), Some(HotplugEvent::Failed { error: MultiHeadError::Vop(VopError::NoVsync), fb: Some(fb) }));
        assert_eq!((d.vopb.m.get(reg::SYS_CTRL) & bits::STANDBY, d.hdmi_live()), (bits::STANDBY, false));
    }

    #[test]
    fn an_edid_that_does_not_read_at_plug_time_is_tried_again_and_reported_once() {
        // The sink pulls HPD up before its DDC answers.
        let (hdmi, _) = sim(edid_1080p(), true);
        let ready = alloc::rc::Rc::new(core::cell::Cell::new(false));
        let answers = ready.clone();
        hdmi.on_read(move |_, off| (off == hreg::IH_I2CM_STAT0 * 4 && !answers.get()).then_some(hbits::I2CM_ERROR));
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(vop_running()), Hdmi::new(hdmi.clone()), &PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        let fb_for = |m: &DisplayMode| hdmi_framebuffer(0x2000_0000, m.hactive, m.vactive);
        d.start_hotplug();
        let nack = MultiHeadError::Hdmi(HdmiError::DdcNack { offset: 0 });
        assert_eq!(d.poll_hotplug(&mut board, &clock, fb_for), Some(HotplugEvent::Failed { error: nack, fb: None }));
        let generation = d.hdmi_generation();
        for _ in 0..3 {
            clock.now.set(clock.now.get() + HPD_POLL_NS);
            assert_eq!(d.poll_hotplug(&mut board, &clock, fb_for), None);
        }
        assert_eq!((d.hdmi_generation(), d.hdmi_error()), (generation, Some(nack)), "one report");
        assert_eq!(d.hotplug_wait_ns(), Some(HPD_POLL_NS), "no interrupt says that the DDC answers now");
        ready.set(true);
        clock.now.set(clock.now.get() + HPD_POLL_NS);
        assert!(matches!(d.poll_hotplug(&mut board, &clock, fb_for), Some(HotplugEvent::Attached { .. })));
        assert_eq!((d.hdmi_error(), hdmi.get(hreg::PHY_CONF0 * 4)), (None, 0x2e));
        assert_eq!(d.hotplug_wait_ns(), None, "shown: only an unplug matters");
        hpd(&hdmi, false, true);
        assert_eq!(d.hotplug_wait_ns(), Some(0));
        // Muted, the change keeps and the line is low; unmuted, it raises it again.
        d.hdmi.mute_irqs(true);
        assert!(d.hdmi.hotplug_pending());
        assert_eq!(hdmi.get(hreg::IH_MUTE * 4), hbits::IH_MUTE_ALL);
        d.hdmi.mute_irqs(false);
        assert_eq!(hdmi.get(hreg::IH_MUTE * 4), 0);
    }

    #[test]
    fn a_failed_mode_set_is_not_retried_for_the_hpd_edge_it_causes() {
        let (hdmi, _) = sim(edid_1080p(), true);
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(RegSim::new()), Hdmi::new(hdmi.clone()), &PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        d.start_hotplug();
        assert!(matches!(d.poll_hotplug(&mut board, &clock, |m| {
            hdmi.set(hreg::IH_PHY_STAT0 * 4, hbits::IH_PHY_HPD);
            hdmi_framebuffer(0x2000_0000, m.hactive, m.vactive)
        }), Some(HotplugEvent::Failed { error: MultiHeadError::Vop(VopError::NoVsync), .. })));
        clock.now.set(clock.now.get() + HPD_POLL_NS);
        assert_eq!(d.poll_hotplug(&mut board, &clock, |_| None), None);
    }

    #[test]
    fn hdmi_buffers_have_rows_the_gpu_can_write() {
        assert_eq!(hdmi_framebuffer(4096, 1366, 768).map(|f| (f.width, f.stride_bytes)), Some((1366, 5504)));
        assert_eq!(hdmi_framebuffer(4096, 1920, 1080), Some(Framebuffer::packed(4096, 1920, 1080)));
        assert_eq!([(0, 1080), (1920, 0), (1921, 1080), (1920, 1200), (1920, u32::MAX)].map(|(w, h)| hdmi_framebuffer(4096, w, h)), [None; 5]);
    }

    #[test]
    fn hdmi_mode_filter_takes_1080p60_and_720p60_and_refuses_4k60() {
        static PHY_297: [(u64, TmdsPhyConfig); 2] = [(165_000_000, CFG), (297_000_000, CFG)];
        let e = parse_edid_blocks(&edid_with_cta()).unwrap();
        let size_rate = |m: &DisplayMode| (m.hactive, m.vactive, m.refresh_hz_rounded());
        assert!(e.modes().iter().any(|m| m.vic == 97), "the sink offers 4K60");
        let mut out = [DisplayMode::default(); MAX_EDID_MODES];
        let n = hdmi_modes(&e, &PHY, &mut out);
        assert_eq!(out[..n].iter().map(size_rate).collect::<Vec<_>>(), [(1920, 1080, 60), (1280, 720, 60)], "PHY up to 165 MHz");
        let n = hdmi_modes(&e, &PHY_297, &mut out);
        assert_eq!(out[..n].iter().map(size_rate).collect::<Vec<_>>(), [(1920, 1080, 120), (1920, 1080, 60), (1280, 720, 60)], "VOPB's 297 MHz: 1080p120, never 4K60");
        assert_eq!(pick_hdmi_mode(&e, &PHY_297).map(|m| size_rate(&m)), Some((1920, 1080, 60)), "1080p60 first when offered");
        assert_eq!(tmds_phy_for(&PHY_297, 594_000_000), None, "no PHY settings past 297 MHz");
        assert_eq!(hdmi_modes(&e, &[], &mut out), 0, "an empty PHY table drives nothing");

        // The frame buffer bounds the height: 1920x1200 does not fit 8 MiB, 1920x1080 does.
        let mut tall = e.clone();
        tall.modes[0] = DisplayMode { vactive: 1200, vfp: 3, vsync: 6, vbp: 26, pixel_hz: 154_000_000, vic: 0, ..e.modes[0] };
        assert!(!HDMI_MODE_FILTER.allows(&tall.modes[0], tall.mode_info[0]));
        assert!(HDMI_MODE_FILTER.allows(&e.preferred_mode, e.mode_info[0]));
        assert!(1920 * 1200 * 4 > HDMI_FB_MAX_BYTES && 1920 * 1080 * 4 <= HDMI_FB_MAX_BYTES);
    }

    #[test]
    fn hdmi_mode_change_goes_back_to_the_working_mode_without_touching_vopl() {
        let (vopl, vopb, (hdmi, _)) = (RegSim::new(), vop_running(), sim_rom(edid_with_cta().to_vec(), true));
        let mut d = Rk3399DualDisplay::new(Vop::new(vopl.clone()), Vop::new(vopb.clone()), Hdmi::new(hdmi.clone()), &PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        let fb_for = |m: &DisplayMode| Some(Framebuffer::packed(0x2000_0000, m.hactive, m.vactive));
        d.start_lcd(&Framebuffer::packed(0x1000_0000, 1024, 600)).unwrap();
        d.start_hotplug();
        vopl.clear_log();
        assert!(matches!(d.poll_hotplug(&mut board, &clock, fb_for), Some(HotplugEvent::Attached { .. })));
        let p720 = makepad_os_core::edid::cta861_vic_mode(4).unwrap();
        let hdmi_rect = |d: &Rk3399DualDisplay<RegSim>| d.layout.head(HEAD_HDMI).map(|h| h.rect);
        let vopb_htotal = || vopb.get(reg::DSP_HTOTAL_HS_END);

        // 720p60 on request: VPLL, VOPB and the layout follow.
        assert_eq!(d.set_hdmi_mode(&mut board, &clock, Some((1280, 720, Some(60))), fb_for).map(|m| m.vic), Ok(4));
        assert_eq!((board.dclk.last(), vopb_htotal(), d.hdmi_framebuffer().map(|f| (f.width, f.height))), (Some(&(VOPB_ID, 74_250_000)), timing_words(&timing_from_mode(&p720))[0], Some((1280, 720))));
        assert_eq!(hdmi_rect(&d), Some(DisplayRect { x: 1024, y: 0, w: 1280, h: 720 }));

        // The same mode again, or one the sink does not offer: nothing is written.
        vopb.clear_log();
        assert_eq!(d.set_hdmi_mode(&mut board, &clock, Some((1280, 720, None)), fb_for).map(|m| m.vic), Ok(4));
        assert_eq!(d.set_hdmi_mode(&mut board, &clock, Some((3840, 2160, Some(60))), fb_for), Err(MultiHeadError::NoMode));
        assert!(vopb.writes().is_empty());

        // 1080p60 whose PLL does not lock: back on 720p60, still in the layout.
        board.no_lock = alloc::vec![148_500_000];
        let n = board.dclk.len();
        let req = HdmiRequest { nonce: 7, id: 3, ask: HdmiAsk::Mode(Some((1920, 1080, Some(60)))) };
        let answer = d.apply_hdmi_request(&mut board, &clock, &req, fb_for);
        assert_eq!(answer, HdmiAnswer { nonce: 7, id: 3, ok: false, text: "the pixel clock PLL did not lock; still 1280x720@60.00 Hz".into() });
        assert_eq!(&board.dclk[n..], [(VOPB_ID, 148_500_000), (VOPB_ID, 74_250_000)], "tried, then the working clock again");
        assert_eq!((vopb_htotal(), d.hdmi_active_mode().map(|m| m.vic), hdmi_rect(&d)), (timing_words(&timing_from_mode(&p720))[0], Some(4), Some(DisplayRect { x: 1024, y: 0, w: 1280, h: 720 })));
        assert_eq!((d.hdmi_error(), vopb.get(reg::SYS_CTRL)), (None, bits::HDMI_OUT_EN), "driven, out of standby");

        // Automatic: 1080p60 again once its clock locks.
        board.no_lock.clear();
        let auto = HdmiRequest { nonce: 7, id: 4, ask: HdmiAsk::Mode(None) };
        assert_eq!(d.apply_hdmi_request(&mut board, &clock, &auto, fb_for), HdmiAnswer { nonce: 7, id: 4, ok: true, text: "1920x1080@60.00 Hz".into() });

        // Neither the new mode nor the old one comes up: VOPB to standby, head 1 out.
        board.no_lock = alloc::vec![u64::MAX];
        assert_eq!(d.set_hdmi_mode(&mut board, &clock, Some((1280, 720, Some(60))), fb_for), Err(MultiHeadError::PixelClock { hz: 0 }));
        assert_eq!((vopb.get(reg::SYS_CTRL) & bits::STANDBY, d.hdmi_live(), hdmi_rect(&d)), (bits::STANDBY, false, None));
        let r = d.hdmi_report(&HdmiAnswer::default());
        assert_eq!((r.connected, r.live, r.status.as_str(), r.modes.iter().filter(|m| m.drivable).count()), (true, false, "the pixel clock PLL did not lock", 2), "the sink still listed with its modes");
        assert_eq!(d.poll_hotplug(&mut board, &clock, fb_for), None, "not retried by the poll");

        // A request brings it up again; a replug of the same sink keeps the mode asked for.
        board.no_lock.clear();
        assert_eq!(d.set_hdmi_mode(&mut board, &clock, Some((1280, 720, Some(60))), fb_for).map(|m| m.vic), Ok(4));
        assert_eq!(hdmi_rect(&d), Some(DisplayRect { x: 1024, y: 0, w: 1280, h: 720 }));
        hpd(&hdmi, false, true);
        assert!(matches!(d.poll_hotplug(&mut board, &clock, fb_for), Some(HotplugEvent::Detached { .. })));
        hpd(&hdmi, true, true);
        assert!(matches!(d.poll_hotplug(&mut board, &clock, fb_for), Some(HotplugEvent::Attached { mode, .. }) if mode.vic == 4));
        assert!(vopl.writes().is_empty(), "VOPL untouched by every mode set and rollback");
    }

    #[test]
    fn hdmi_report_and_request_round_trip_and_a_stale_request_is_not_applied() {
        let (hdmi, _) = sim_rom(edid_with_cta().to_vec(), true);
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(vop_running()), Hdmi::new(hdmi), &PHY);
        let (mut board, clock) = (Board::default(), FakeClock::default());
        assert!(matches!(d.poll_hotplug(&mut board, &clock, |m| Some(Framebuffer::packed(0x2000_0000, m.hactive, m.vactive))), Some(HotplugEvent::Attached { .. })));
        let answer = HdmiAnswer { nonce: 0x1234_5678_9abc, id: 9, ok: false, text: "no".into() };
        let r = d.hdmi_report(&answer);
        let summary = |w, h, refresh_mhz, preferred, drivable| HdmiModeSummary { width: w, height: h, refresh_mhz, preferred, drivable };
        assert_eq!((r.output_mode, r.connected, r.live, r.fingerprint != 0, r.edid_modes), (HdmiOutputMode::MakepadOsDesktop, true, true, true, 4));
        let modes = [summary(1920, 1080, 120_000, false, false), summary(1920, 1080, 60_000, true, true), summary(1280, 720, 60_000, false, true)];
        assert_eq!((r.active, r.native, r.modes.as_slice()), (Some(modes[1]), Some(modes[1]), &modes[..]), "1080p120 is within VOPB, past the PHY table; 4K60 is not listed");
        let bytes = r.encode();
        assert_eq!(HdmiReport::decode(&bytes), Some(r.clone()), "lossless");
        for (panel, panel_dark) in [(PanelPower::Off, true), (PanelPower::Off, false), (PanelPower::On, false)] {
            let r = HdmiReport { panel, panel_dark, ..r.clone() };
            assert_eq!(HdmiReport::decode(&r.encode()), Some(r));
        }
        assert_eq!(HdmiReport::decode(&bytes[..bytes.len() - 1]), None, "truncated");
        assert_eq!(HdmiReport::decode(&[bytes.as_slice(), &[0u8]].concat()), None, "trailing bytes");
        assert_eq!(HdmiReport::decode(&HdmiRequest { nonce: 1, id: 1, ask: HdmiAsk::Hello }.encode()), None, "not a report");

        for ask in [HdmiAsk::Hello, HdmiAsk::Mode(None), HdmiAsk::Mode(Some((1280, 720, None))), HdmiAsk::Mode(Some((1920, 1080, Some(50)))),
            HdmiAsk::Output(HdmiOutputMode::Off), HdmiAsk::Output(HdmiOutputMode::Scope1080p), HdmiAsk::Output(HdmiOutputMode::MakepadOsDesktop),
            HdmiAsk::Panel(PanelPower::On), HdmiAsk::Panel(PanelPower::Off)] {
            let q = HdmiRequest { nonce: u64::MAX - 1, id: 77, ask };
            assert_eq!(HdmiRequest::decode(&q.encode()), Some(q));
        }
        let mut bad = HdmiRequest { nonce: 1, id: 1, ask: HdmiAsk::Mode(Some((1280, 720, None))) }.encode();
        bad[17..21].fill(0);
        assert_eq!(HdmiRequest::decode(&bad), None, "a mode without a width");
        for (kind, value) in [(3, 3), (3, 256), (4, 2), (5, 0)] {
            bad[16] = kind;
            bad[17..21].copy_from_slice(&u32::to_le_bytes(value));
            assert_eq!(HdmiRequest::decode(&bad), None, "kind {kind} value {value}");
        }

        // The first value read is a previous boot's: its mode is not applied, its Hello answered.
        let (stale, hello) = (HdmiRequest { nonce: 5, id: 2, ask: HdmiAsk::Mode(None) }, HdmiRequest { nonce: 6, id: 0, ask: HdmiAsk::Hello });
        let mut gate = HdmiRequestGate::default();
        assert_eq!(gate.take(Some(&stale)), None);
        assert_eq!(*gate.answer(), HdmiAnswer::default());
        assert_eq!(gate.take(Some(&stale)), None, "still the same value");
        assert_eq!(gate.take(Some(&hello)), None);
        assert_eq!(*gate.answer(), HdmiAnswer { nonce: 6, id: 0, ok: true, text: String::new() });
        let ask = HdmiRequest { nonce: 6, id: 1, ask: HdmiAsk::Mode(Some((1280, 720, Some(60)))) };
        assert_eq!(gate.take(Some(&ask)), Some(ask), "a new request of this boot");
        assert_eq!(gate.take(Some(&ask)), None, "taken once");
        gate.answered(d.apply_hdmi_request(&mut board, &clock, &ask, |m| Some(Framebuffer::packed(0x2000_0000, m.hactive, m.vactive))));
        assert_eq!(*gate.answer(), HdmiAnswer { nonce: 6, id: 1, ok: true, text: "1280x720@60.00 Hz".into() });
        let mut fresh = HdmiRequestGate::default();
        assert_eq!((fresh.take(Some(&hello)), fresh.answer().nonce), (None, 6), "a Hello read first is answered");
        let mut empty = HdmiRequestGate::default();
        assert_eq!((empty.take(None), empty.take(Some(&ask))), (None, None), "an empty slot does not open a session");
        assert_eq!((empty.take(Some(&hello)), empty.take(Some(&ask))), (None, Some(ask)));
    }

    #[test]
    fn hdmi_exchange_joins_by_nonce_and_carries_mode_requests_to_the_head() {
        use alloc::collections::VecDeque;
        use core::cell::RefCell;
        #[derive(Default)]
        struct Sink {
            asks: RefCell<VecDeque<(u32, Option<(u32, u32, Option<u32>)>)>>,
            reports: RefCell<Vec<HdmiReport>>,
            answers: RefCell<Vec<(u32, Result<(), String>)>>,
        }
        impl HdmiSink for Sink {
            fn next_request(&self) -> Option<(u32, Option<(u32, u32, Option<u32>)>)> {
                self.asks.borrow_mut().pop_front()
            }
            fn publish(&self, report: HdmiReport) {
                self.reports.borrow_mut().push(report);
            }
            fn answer(&self, ticket: u32, result: Result<(), String>) {
                self.answers.borrow_mut().push((ticket, result));
            }
        }

        // A live second head behind the shared page.
        let (hdmi, _) = sim_rom(edid_with_cta().to_vec(), true);
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(vop_running()), Hdmi::new(hdmi), &PHY);
        let (mut board, clock, mut gate) = (Board::default(), FakeClock::default(), HdmiRequestGate::default());
        let fb_for = |m: &DisplayMode| Some(Framebuffer::packed(0x2000_0000, m.hactive, m.vactive));
        assert!(matches!(d.poll_hotplug(&mut board, &clock, fb_for), Some(HotplugEvent::Attached { .. })));
        let mailbox = HdmiMailbox::new();
        assert!(mailbox.compatible());
        let mut kernel = |board: &mut Board| {
            let request = mailbox.take_request();
            if let Some(r) = gate.take(request.as_ref()) {
                let answer = d.apply_hdmi_request(board, &clock, &r, fb_for);
                gate.answered(answer);
            }
            assert!(mailbox.publish(&d.hdmi_report(gate.answer())));
        };
        let active = |sink: &Sink| sink.reports.borrow().last().and_then(|r| r.active).map(|m| (m.width, m.height));

        // The driver ignores a stray command until a session is established.
        assert!(mailbox.request.send(&HdmiRequest { nonce: 41, id: 4, ask: HdmiAsk::Mode(Some((1280, 720, None))) }.encode()));
        assert!(!mailbox.request.send(&[1; 29]), "unread commands cannot be overwritten");
        kernel(&mut board);
        let (sink, mut x) = (Sink::default(), HdmiExchange::new(42));
        sink.asks.borrow_mut().push_back((1, Some((1280, 720, Some(60)))));
        x.turn(&sink, &mailbox, 0);
        assert!(!x.joined() && sink.reports.borrow().is_empty(), "the state of before the hello is not taken");
        assert_eq!(sink.asks.borrow().len(), 1, "nothing sent before joining");

        // The kernel answers the hello: joined, the report taken, the request sent and set.
        kernel(&mut board);
        x.turn(&sink, &mailbox, 0);
        assert!(x.joined());
        assert_eq!(active(&sink), Some((1920, 1080)), "the stale 720p request was not applied");
        kernel(&mut board);
        x.turn(&sink, &mailbox, 0);
        assert_eq!((sink.answers.borrow_mut().pop(), active(&sink)), (Some((1, Ok(()))), Some((1280, 720))));

        // A mode whose clock does not lock: the head goes back, the ticket gets the reason.
        board.no_lock = alloc::vec![148_500_000];
        sink.asks.borrow_mut().push_back((2, Some((1920, 1080, Some(60)))));
        x.turn(&sink, &mailbox, 0);
        kernel(&mut board);
        x.turn(&sink, &mailbox, 0);
        assert_eq!(sink.answers.borrow_mut().pop(), Some((2, Err("the pixel clock PLL did not lock; still 1280x720@60.00 Hz".into()))));
        assert_eq!(active(&sink), Some((1280, 720)));

        // No answer within the deadline: the ticket is answered all the same.
        sink.asks.borrow_mut().push_back((3, None));
        x.turn(&sink, &mailbox, 0);
        assert_eq!(x.deadline_ns(), Some(HDMI_ANSWER_NS));
        x.turn(&sink, &mailbox, HDMI_ANSWER_NS);
        assert_eq!(sink.answers.borrow_mut().pop(), Some((3, Err("the HDMI head did not answer within 5 s".into()))));

        // A missing kernel worker must not leave the UI waiting for the initial Hello.
        let mut offline = HdmiExchange::new(43);
        sink.asks.borrow_mut().push_back((4, None));
        offline.turn(&sink, &mailbox, 0);
        assert_eq!(offline.deadline_ns(), Some(HDMI_ANSWER_NS));
        offline.turn(&sink, &mailbox, HDMI_ANSWER_NS);
        assert_eq!(sink.answers.borrow_mut().pop(), Some((4, Err("HDMI display service did not start".into()))));
        assert_eq!(offline.deadline_ns(), None);
    }

    /// The kernel's turn, as the board's worker takes it.
    struct Kernel {
        d: Rk3399DualDisplay<RegSim>,
        board: Board,
        clock: FakeClock,
        gate: HdmiRequestGate,
        swap: HdmiSwapchain,
        id: u32,
    }

    impl Kernel {
        /// A lit LCD and a monitor's cable, not plugged in yet.
        fn new() -> (Self, RegSim, RegSim, RegSim) {
            let (vopl, vopb, (hdmi, _)) = (RegSim::new(), vop_running(), sim(edid_1080p(), false));
            let mut d = Rk3399DualDisplay::new(Vop::new(vopl.clone()), Vop::new(vopb.clone()), Hdmi::new(hdmi.clone()), &PHY);
            d.start_lcd(&Framebuffer::packed(0x1000_0000, 1024, 600)).unwrap();
            d.start_hotplug();
            let mut gate = HdmiRequestGate::default();
            gate.take(Some(&HdmiRequest { nonce: 7, id: 0, ask: HdmiAsk::Hello }));
            (Self { d, board: Board::default(), clock: FakeClock::default(), gate, swap: HdmiSwapchain::default(), id: 0 }, vopl, vopb, hdmi)
        }

        fn turn(&mut self, page: &HdmiMailbox) -> Option<HotplugEvent> {
            self.clock.now.set(self.clock.now.get() + HPD_POLL_NS);
            self.d.sync_panel(&mut self.board);
            if !self.swap.quiescent(&mut self.d, page) { return None; }
            let fb_for = |m: &DisplayMode| Some(Framebuffer::packed(BUSES[0], m.hactive, m.vactive));
            let event = self.d.poll_hotplug(&mut self.board, &self.clock, fb_for);
            if let Some(r) = self.gate.take(page.take_request().as_ref()) {
                let answer = self.d.apply_hdmi_request(&mut self.board, &self.clock, &r, fb_for);
                self.gate.answered(answer);
            }
            self.d.sync_panel(&mut self.board);
            self.swap.offer(&self.d, page, BUSES);
            event
        }

        /// Sends `ask` through the mailbox and takes the turn that answers it.
        fn ask(&mut self, page: &HdmiMailbox, ask: HdmiAsk) {
            self.id += 1;
            assert!(page.request.send(&HdmiRequest { nonce: 7, id: self.id, ask }.encode()));
            self.turn(page);
            assert_eq!((self.gate.answer().id, self.gate.answer().ok), (self.id, true), "{ask:?}");
        }

        /// The renderer draws a frame, and the monitor shows it.
        fn show(&mut self, page: &HdmiMailbox) {
            page.finish(page.acquire().expect("a buffer to draw in"), true);
            // Flipped, then two frame starts: the second one is surely the new frame's.
            for _ in 0..3 { self.turn(page); }
        }
    }

    /// Off, the scope and the desktop, each from each, by a request of the running system.
    #[test]
    fn the_output_mode_changes_live_through_the_mailbox() {
        use HdmiOutputMode::{MakepadOsDesktop, Off, Scope1080p};
        let (mut k, _, vopb, hdmi) = Kernel::new();
        let page = HdmiMailbox::new();
        hpd(&hdmi, true, true);
        assert!(matches!(k.turn(&page), Some(HotplugEvent::Attached { .. })));
        for mode in [Scope1080p, MakepadOsDesktop, Off, Scope1080p, Off, MakepadOsDesktop, Scope1080p] {
            let was_live = k.d.hdmi_live();
            vopb.clear_log();
            k.ask(&page, HdmiAsk::Output(mode));
            let report = k.d.hdmi_report(k.gate.answer());
            assert_eq!((report.output_mode, report.answer.text.as_str()), (mode, mode.as_str()));
            if mode == Off {
                assert!(!report.live && !report.connected && page.acquire().is_none(), "nothing left to draw");
                assert_eq!(vopb.get(reg::SYS_CTRL) & bits::STANDBY, bits::STANDBY);
                assert_eq!(hdmi.get(hreg::PHY_CONF0 * 4), hbits::CONF0_IDLE, "transmitter off");
                assert_eq!(k.turn(&page), None, "off stays off");
                continue;
            }
            if was_live {
                assert!(vopb.writes().iter().all(|w| w.0 != reg::SYS_CTRL), "{mode:?}: the picture stays up");
            } else {
                assert!(matches!(k.turn(&page), Some(HotplugEvent::Attached { .. })), "{mode:?}: on without a replug");
            }
            assert!(k.d.hdmi_live());
            assert_eq!(k.d.layout.arrange, mode.arrange());
            k.show(&page);
        }
    }

    /// The setting switches the panel off only beside a monitor that shows a picture; without one
    /// it is lit whatever the setting says.
    #[test]
    fn the_panel_is_always_lit_without_a_monitor_that_shows_a_picture() {
        let (mut k, vopl, _, hdmi) = Kernel::new();
        let page = HdmiMailbox::new();
        let lit = Some((25_000, 22_500));
        let window = |vopl: &RegSim| vopl.get(reg::WIN0_CTRL0) & bits::WIN_EN != 0;
        let is_dark = |k: &Kernel| {
            let r = k.d.hdmi_report(k.gate.answer());
            assert_eq!((window(&vopl), k.board.pwm.is_some_and(|p| p.1 == 0)), (!r.panel_dark, r.panel_dark), "one state");
            assert_eq!(vopl.get(reg::SYS_CTRL), bits::MIPI_OUT_EN, "the panel's timing never stops");
            r.panel_dark
        };

        // Off with nothing plugged in: remembered, not obeyed.
        k.ask(&page, HdmiAsk::Panel(PanelPower::Off));
        assert!(!is_dark(&k) && k.d.panel_power() == PanelPower::Off);
        // A monitor that has shown nothing yet does not count.
        hpd(&hdmi, true, true);
        k.turn(&page);
        k.turn(&page);
        assert!(k.d.hdmi_live() && !is_dark(&k), "head 1 is black");
        k.show(&page);
        assert!(is_dark(&k));

        // Unplugged: lit in the turn that sees it, though the renderer still holds a buffer.
        let held = page.acquire().unwrap();
        hpd(&hdmi, false, true);
        k.turn(&page);
        assert!(k.d.hdmi_live() && !is_dark(&k), "lit before the head could be detached");
        assert_eq!(k.board.pwm, lit);
        page.finish(held, true);
        k.turn(&page);
        assert!(!k.d.hdmi_live() && !is_dark(&k));

        // Plugged in again: the setting holds again, once the monitor shows something.
        hpd(&hdmi, true, true);
        k.turn(&page);
        k.turn(&page);
        assert!(!is_dark(&k));
        k.show(&page);
        assert!(is_dark(&k));

        // The output switched off lights it, and the next output darkens it.
        k.ask(&page, HdmiAsk::Output(HdmiOutputMode::Off));
        assert!(!is_dark(&k) && k.board.pwm == lit);
        k.ask(&page, HdmiAsk::Output(HdmiOutputMode::Scope1080p));
        k.turn(&page);
        k.show(&page);
        assert!(is_dark(&k));

        // The brightness waits for the panel; the setting lights it at once.
        assert_eq!(k.d.set_brightness(&mut k.board, &k.clock, HEAD_LCD, 40), Ok(40));
        assert!(is_dark(&k));
        k.ask(&page, HdmiAsk::Panel(PanelPower::On));
        assert!(!is_dark(&k));
        assert_eq!(k.board.pwm, Some((25_000, 10_000)));

        // A mode change that fails altogether leaves no monitor.
        k.ask(&page, HdmiAsk::Panel(PanelPower::Off));
        assert!(is_dark(&k));
        k.d.attach_failed(MultiHeadError::NoMode, None);
        k.d.scanout = None;
        k.turn(&page);
        assert!(!is_dark(&k));
        assert_eq!([PanelPower::from_str("off\n"), PanelPower::from_str("on"), PanelPower::from_str("dim")], [Some(PanelPower::Off), Some(PanelPower::On), None]);
    }

    const BUSES: [u32; HDMI_BUFFERS] = [0x2000_0000, 0x2100_0000, 0x2200_0000];

    /// Head 1 live at 1080p60 on `BUSES[0]`, with its HDMI and VOPB registers.
    fn live_head() -> (Rk3399DualDisplay<RegSim>, RegSim, RegSim) {
        let (hdmi, _) = sim_rom(edid_with_cta().to_vec(), true);
        let vopb = vop_running();
        let mut d = Rk3399DualDisplay::new(Vop::new(RegSim::new()), Vop::new(vopb.clone()), Hdmi::new(hdmi.clone()), &PHY);
        let fb_for = |m: &DisplayMode| Some(Framebuffer::packed(BUSES[0], m.hactive, m.vactive));
        assert!(matches!(d.poll_hotplug(&mut Board::default(), &FakeClock::default(), fb_for), Some(HotplugEvent::Attached { .. })));
        (d, hdmi, vopb)
    }

    /// What VOPB reports from now on; 0: no frame start since the last commit.
    fn frame_event(vopb: &RegSim, event: u32) {
        vopb.on_read(move |_, off| (off == reg::INTR_RAW_STATUS0).then_some(event));
    }

    #[test]
    fn the_next_hdmi_buffer_is_offered_before_the_last_flip_latched() {
        let (mut d, hdmi, vopb) = live_head();
        assert!(d.hdmi_settled());
        frame_event(&vopb, 0);
        let mut swap = HdmiSwapchain::default();
        let page = HdmiMailbox::new();
        swap.offer(&d, &page, BUSES);
        let first = page.acquire().unwrap();
        assert_eq!(first.fb, Framebuffer::packed(BUSES[1], 1920, 1080));
        page.finish(first, true);
        swap.service(&mut d, &page);
        swap.offer(&d, &page, BUSES);
        assert_eq!((vopb.get(reg::WIN0_YRGB_MST), swap.pending()), (BUSES[1], true));
        let second = page.acquire().expect("a frame begun right after the flip gets a buffer");
        assert_eq!(second.fb.bus, BUSES[2], "not the one scanning nor the one pending");
        swap.service(&mut d, &page);
        swap.offer(&d, &page, BUSES);
        assert!(page.acquire().is_none(), "one offer at a time");

        // The second frame is done before the first latched: it waits, and nothing is free.
        page.finish(second, true);
        swap.service(&mut d, &page);
        swap.offer(&d, &page, BUSES);
        assert_eq!((vopb.get(reg::WIN0_YRGB_MST), swap.flips()), (BUSES[1], 1));
        assert!(page.acquire().is_none());

        // One frame start: the first frame scans, the second is committed, the old front is free.
        frame_event(&vopb, bits::INTR_FS_NEW);
        swap.service(&mut d, &page);
        swap.offer(&d, &page, BUSES);
        assert_eq!((d.hdmi_framebuffer().unwrap().bus, vopb.get(reg::WIN0_YRGB_MST), swap.flips()), (BUSES[1], BUSES[2], 2));
        let third = page.acquire().unwrap();
        assert_eq!(third.fb.bus, BUSES[0]);
        page.finish(third, false);
        swap.service(&mut d, &page);
        assert_eq!((d.hdmi_framebuffer().unwrap().bus, swap.pending(), swap.flips()), (BUSES[2], false, 2), "a failed frame is not shown");

        // The third allocation failed: two buffers wait for the latch.
        let two = [BUSES[1], BUSES[2], 0];
        swap.offer(&d, &page, two);
        page.finish(page.acquire().unwrap(), true);
        frame_event(&vopb, 0);
        swap.service(&mut d, &page);
        swap.offer(&d, &page, two);
        assert!(swap.pending() && page.acquire().is_none());

        hpd(&hdmi, true, true);
        assert!(!d.hdmi_settled(), "a hot-plug edge wants the buffers drained");
    }

    /// The encoder reads one free buffer for as long as it likes: the renderer gives that one
    /// back unshown and gets the other.
    #[test]
    fn a_buffer_the_encoder_reads_does_not_keep_the_other_from_the_renderer() {
        let (mut d, _hdmi, vopb) = live_head();
        let mut swap = HdmiSwapchain::default();
        let page = HdmiMailbox::new();
        // The monitor shows the last buffer: the first two are free, and the first is pinned.
        let buses = [BUSES[1], BUSES[2], BUSES[0]];
        frame_event(&vopb, 0);
        let mut offered = || {
            swap.offer(&d, &page, buses);
            let frame = page.acquire().unwrap();
            let bus = frame.fb.bus;
            page.finish(frame, bus != buses[0]);
            swap.service(&mut d, &page);
            bus
        };
        assert_eq!([offered(), offered()], [buses[0], buses[1]]);
        assert_eq!((swap.flips(), vopb.get(reg::WIN0_YRGB_MST)), (1, buses[1]));
    }

    #[test]
    fn hdmi_drains_before_a_mode_change_and_on_unplug() {
        let (mut d, hdmi, vopb) = live_head();
        let mut swap = HdmiSwapchain::default();
        let page = HdmiMailbox::new();
        swap.offer(&d, &page, BUSES);
        assert!(swap.quiescent(&mut d, &page), "can revoke an unclaimed offer");
        assert!(page.acquire().is_none());

        swap.offer(&d, &page, BUSES);
        let frame = page.acquire().unwrap();
        assert!(!swap.quiescent(&mut d, &page), "the renderer holds it");
        assert_eq!(vopb.get(reg::WIN0_YRGB_MST), BUSES[0]);
        frame_event(&vopb, 0);
        page.finish(frame, true);
        assert!(!swap.quiescent(&mut d, &page), "the flip has not latched");
        assert_eq!(d.hdmi_framebuffer().unwrap().bus, BUSES[0]);
        frame_event(&vopb, bits::INTR_FS_NEW);
        assert!(swap.quiescent(&mut d, &page));
        assert_eq!(d.hdmi_framebuffer().unwrap().bus, BUSES[1]);

        frame_event(&vopb, 0);
        swap.offer(&d, &page, BUSES);
        page.finish(page.acquire().unwrap(), true);
        assert!(!swap.quiescent(&mut d, &page));
        hpd(&hdmi, false, false);
        assert!(!d.hdmi_settled());
        assert!(swap.quiescent(&mut d, &page), "no frame start comes any more");
        assert!(!swap.pending() && !d.hdmi_live());
        swap.offer(&d, &page, BUSES);
        assert!(page.acquire().is_none());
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
