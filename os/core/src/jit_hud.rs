//! Fixed-size display state and rasterizer shared by live and static instruments.
#![forbid(unsafe_code)]

use crate::abi::PixelFormat;
use crate::boot_splash::{capsule, mix, pack_pixel, unpack_pixel, Q};
use crate::font8x16::glyph;
use core::fmt::{self, Write};

pub const HUD_W: u32 = 288;
pub const HUD_H: u32 = 44;
pub const HUD_MARGIN: u32 = 8;
pub const HUD_RADIUS: u32 = 8;
pub const HUD_BARS: usize = 48;
pub const HUD_LABEL_CAP: usize = 48;

pub const CAUSE_OK: u8 = 0;
pub const CAUSE_JIT_UI: u8 = 1;
pub const CAUSE_SCHED: u8 = 2;
pub const CAUSE_GPU: u8 = 3;
pub const CAUSE_VOP: u8 = 4;
pub const CAUSE_UI: u8 = 5;
pub const CAUSE_ACQ: u8 = 6;
pub const CAUSE_UNKNOWN: u8 = 7;

pub const STALL_DEBOUNCE_NS: u64 = 35_000_000;
pub const BG_DEBOUNCE_NS: u64 = 120_000_000;
pub const IDLE_HOLD_NS: u64 = 800_000_000;
pub const FADE_OUT_NS: u64 = 200_000_000;
pub const STALL_REFRESH_NS: u64 = 50_000_000;
pub const SPIKE_THRESHOLD_NS: u64 = 25_000_000;
pub const PILL_BG_ALPHA_Q8: u16 = 232;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HudMode {
    #[default]
    AutoHide = 0,
    AlwaysLive = 1,
}

impl HudMode {
    pub const fn from_u8(v: u8) -> Self {
        if v == 1 { Self::AlwaysLive } else { Self::AutoHide }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudRect {
    pub x: u32, pub y: u32, pub w: u32, pub h: u32, pub scale: u32,
}
impl HudRect {
    pub const fn top_right(fb_w: u32, fb_h: u32) -> Option<Self> {
        hud_rect_for_screen(fb_w, fb_h, 0, 0, HUD_W, HUD_H)
    }
    pub const fn pixel_count(self) -> usize { self.w as usize * self.h as usize }
    pub const fn radius_px(self) -> u32 { HUD_RADIUS * self.scale }
}

/// Where a `hud_w`×`hud_h` pill (unscaled) goes: the top right of what the
/// desktop's bars leave free. `reserved_top` (a menu bar) and
/// `reserved_bottom` (a taskbar) are framebuffer pixels; the pill takes the
/// display's scale, less if it would not fit, and is `None` when even scale 1
/// does not.
pub const fn hud_rect_for_screen(
    screen_w: u32, screen_h: u32, reserved_top: u32, reserved_bottom: u32, hud_w: u32, hud_h: u32,
) -> Option<HudRect> {
    let w = hud_w + 2 * HUD_MARGIN;
    let h = hud_h + 2 * HUD_MARGIN;
    let free_h = screen_h.saturating_sub(reserved_top).saturating_sub(reserved_bottom);
    if screen_w < w || free_h < h { return None; }
    let mut scale = if screen_h >= 1800 { 3 } else if screen_h >= 1000 { 2 } else { 1 };
    while screen_w < w * scale || free_h < h * scale { scale -= 1; }
    Some(HudRect { x: screen_w - (hud_w + HUD_MARGIN) * scale, y: reserved_top + HUD_MARGIN * scale,
        w: hud_w * scale, h: hud_h * scale, scale })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HudPhase { #[default] Hidden, Live, Stalled, ActiveBg, Holding, FadingOut }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JitHudInput {
    pub ui_waiting: bool, pub ui_in_episode: bool, pub ui_stall_ns: u64,
    pub ui_wait_ns_total: u64, pub owner_wait_ns_total: u64,
    pub installed_fns: u32, pub compiled_fns: u64, pub ahead_done: u64, pub ahead_pending: u64,
    pub o2_done: u64, pub o2_pending: u64, pub o3_done: u64, pub o3_pending: u64,
    pub o3b_done: u64, pub o3b_eligible: u64, pub o3b_active: u64, pub settle_active: bool,
    pub label_len: u8, pub label_buf: [u8; HUD_LABEL_CAP],
}
impl Default for JitHudInput {
    fn default() -> Self {
        Self { ui_waiting: false, ui_in_episode: false, ui_stall_ns: 0, ui_wait_ns_total: 0,
            owner_wait_ns_total: 0, installed_fns: 0, compiled_fns: 0, ahead_done: 0, ahead_pending: 0,
            o2_done: 0, o2_pending: 0, o3_done: 0, o3_pending: 0, o3b_done: 0, o3b_eligible: 0,
            o3b_active: 0, settle_active: false, label_len: 0, label_buf: [0; HUD_LABEL_CAP] }
    }
}
impl JitHudInput {
    pub fn active_label(&self) -> &str {
        core::str::from_utf8(&self.label_buf[..usize::from(self.label_len).min(HUD_LABEL_CAP)]).unwrap_or("")
    }
    pub fn set_label(&mut self, s: &str) {
        self.label_buf.fill(0);
        let mut n = 0;
        for (dst, ch) in self.label_buf.iter_mut().zip(s.chars()) {
            *dst = if ch.is_ascii_graphic() { ch as u8 } else { b' ' };
            n += 1;
        }
        self.label_len = n;
    }
    /// Compile work in flight. The settle sweep and rebuild (`settle_active`) reclaim memory
    /// and compile nothing, so they are not counted.
    pub fn has_bg_work(&self) -> bool {
        self.ahead_pending != 0 || self.o2_pending != 0 || self.o3_pending != 0 || self.o3b_active != 0
    }
    /// The O3 baseline sweep is compiling or has scanned slots left. Pool prelink links cached
    /// O3 bodies and moves `o3b_done` and `o3b_eligible` together, which is not sweep work.
    pub fn o3b_sweeping(&self) -> bool {
        self.o3b_active != 0 || self.o3b_done < self.o3b_eligible
    }
    pub fn display_fns(&self) -> u32 {
        self.installed_fns.max(self.compiled_fns.min(u32::MAX as u64) as u32)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudBarSample { pub frame_us: u32, pub cause: u8 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudLiveMetrics {
    pub fps: u16, pub p95_ms_x10: u16, pub acq_hz: u16, pub acq_valid: bool,
    pub ui_on_big: bool, pub ui_core_valid: bool, pub ui_core_id: u8, pub jit_enabled: bool,
    pub bars: [HudBarSample; HUD_BARS],
}
impl Default for HudLiveMetrics {
    fn default() -> Self {
        Self { fps: 0, p95_ms_x10: 0, acq_hz: 0, acq_valid: false, ui_on_big: false,
            ui_core_valid: false, ui_core_id: 0, jit_enabled: false, bars: [HudBarSample::default(); HUD_BARS] }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudFrame {
    pub mode: HudMode, pub phase: HudPhase, pub opacity_q8: u8, pub spinner_phase: u16,
    /// The O3 baseline sweep compiled while the HUD was up: its count stays the label.
    pub o3b_swept: bool,
    pub jit: JitHudInput, pub metrics: HudLiveMetrics,
}
impl HudFrame {
    pub fn visual_eq(&self, other: &Self) -> bool {
        let visual = |mut j: JitHudInput| {
            j.ui_wait_ns_total = 0;
            j.owner_wait_ns_total = 0;
            j.ui_stall_ns /= 100_000_000;
            j
        };
        self.mode == other.mode && self.phase == other.phase && self.opacity_q8 == other.opacity_q8 &&
            self.spinner_phase == other.spinner_phase && self.o3b_swept == other.o3b_swept &&
            self.metrics == other.metrics && visual(self.jit) == visual(other.jit)
    }
}

pub struct HudController {
    mode: HudMode, phase: HudPhase, last_active_ns: u64, bg_since_ns: Option<u64>,
    prev_counts: [u64; 5], o3b_swept: bool,
}
impl HudController {
    pub const fn new(mode: HudMode) -> Self {
        Self { mode, phase: HudPhase::Hidden, last_active_ns: 0, bg_since_ns: None, prev_counts: [0; 5], o3b_swept: false }
    }
    pub fn set_mode(&mut self, mode: HudMode) {
        if mode != self.mode {
            self.mode = mode;
            if self.phase == HudPhase::Live { self.phase = HudPhase::Hidden; }
        }
    }
    pub const fn mode(&self) -> HudMode { self.mode }
    pub const fn phase(&self) -> HudPhase { self.phase }
    pub fn tick(&mut self, now_ns: u64, jit: &JitHudInput, metrics: &HudLiveMetrics) -> HudFrame {
        use HudPhase::*;
        // o3b_done counts as progress only while the sweep runs (prelink moves it too)
        let o3b_done = if jit.o3b_sweeping() { jit.o3b_done } else { self.prev_counts[4] };
        let counts = [jit.compiled_fns, u64::from(jit.installed_fns), jit.o3_done, jit.o2_done, o3b_done];
        let swept = jit.o3b_active != 0 || o3b_done != self.prev_counts[4];
        let bg = jit.has_bg_work() || counts != self.prev_counts;
        self.prev_counts = counts;
        let stalled = jit.ui_waiting && (jit.ui_stall_ns >= STALL_DEBOUNCE_NS ||
            matches!(self.phase, Stalled | ActiveBg | Holding | FadingOut));
        let sustained_bg = if bg {
            now_ns.saturating_sub(*self.bg_since_ns.get_or_insert(now_ns)) >= BG_DEBOUNCE_NS
        } else {
            self.bg_since_ns = None;
            false
        };
        let idle = now_ns.saturating_sub(self.last_active_ns);
        let resume_bg = self.phase == ActiveBg || (self.mode == HudMode::AutoHide && self.phase != Hidden);
        let (phase, opacity_q8) = if stalled {
            self.last_active_ns = now_ns;
            (Stalled, 255)
        } else if bg && (sustained_bg || resume_bg) {
            self.last_active_ns = now_ns;
            (ActiveBg, 255)
        } else if self.mode == HudMode::AlwaysLive {
            (if self.phase == ActiveBg && idle < BG_DEBOUNCE_NS { ActiveBg } else { Live }, 255)
        } else if self.phase == Hidden || idle >= IDLE_HOLD_NS + FADE_OUT_NS {
            (Hidden, 0)
        } else if idle < IDLE_HOLD_NS {
            (Holding, 255)
        } else {
            let rem = IDLE_HOLD_NS + FADE_OUT_NS - idle;
            (FadingOut, ((255 * rem) / FADE_OUT_NS).clamp(1, 255) as u8)
        };
        self.phase = phase;
        self.o3b_swept = phase != Hidden && (self.o3b_swept || swept);
        let spinner_phase = if matches!(phase, Stalled | ActiveBg) { (now_ns / STALL_REFRESH_NS) as u16 } else { 0 };
        HudFrame { mode: self.mode, phase, opacity_q8, spinner_phase, o3b_swept: self.o3b_swept, jit: *jit, metrics: *metrics }
    }
    pub const fn idle_poll_ms(&self, has_probe: bool) -> Option<u64> {
        match self.phase {
            HudPhase::Stalled | HudPhase::ActiveBg | HudPhase::Holding | HudPhase::FadingOut => Some(50),
            _ if has_probe => Some(250),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpikeInputs {
    pub frame_ns: u64, pub ui_turn_ns: u64, pub ui_cpu_ns: u64, pub gpu_ns: u64, pub vop_wait_ns: u64,
    pub jit_ui_wait_ns: u64, pub owner_wait_ns: u64, pub ui_on_little: bool, pub acq_gap_ns: u64,
}
pub const fn classify_spike(s: &SpikeInputs) -> u8 {
    let jit_ns = if s.jit_ui_wait_ns >= s.owner_wait_ns { s.jit_ui_wait_ns } else { s.owner_wait_ns };
    if jit_ns >= 4_000_000 { return CAUSE_JIT_UI; }
    if s.ui_on_little && (s.frame_ns > 11_500_000 || s.ui_turn_ns > 5_000_000) { return CAUSE_SCHED; }
    if s.frame_ns <= 13_000_000 { return CAUSE_OK; }
    if s.ui_cpu_ns > 0 && s.ui_turn_ns.saturating_sub(s.ui_cpu_ns).saturating_sub(jit_ns) >= 4_000_000 { return CAUSE_SCHED; }
    if s.gpu_ns >= 8_000_000 { return CAUSE_GPU; }
    if s.vop_wait_ns >= 12_000_000 { return CAUSE_VOP; }
    if s.ui_cpu_ns >= 9_000_000 || s.ui_turn_ns >= 9_000_000 { return CAUSE_UI; }
    if s.acq_gap_ns >= 25_000_000 { return CAUSE_ACQ; }
    CAUSE_UNKNOWN
}
pub const fn cause_name(c: u8) -> &'static str {
    match c { CAUSE_OK => "OK", CAUSE_JIT_UI => "JIT_UI", CAUSE_SCHED => "SCHED", CAUSE_GPU => "GPU",
        CAUSE_VOP => "VOP", CAUSE_UI => "UI", CAUSE_ACQ => "ACQ", _ => "UNKNOWN" }
}

type Rgb = [u8; 3];
const BG: Rgb = [0x10,0x17,0x19];
const BORDER: Rgb = [0x2d,0x3b,0x42];
const AMBER: Rgb = [0xf5,0x9e,0x0b];
const CORAL: Rgb = [0xff,0x5a,0x36];
const RED: Rgb = [0xef,0x44,0x44];
const GREEN: Rgb = [0x22,0xc5,0x5e];
const TEXT: Rgb = [0xd8,0xe4,0xea];
const MUTED: Rgb = [0x7a,0x90,0x9a];
const TRACK: Rgb = [0x18,0x22,0x26];
pub const fn cause_color(c: u8) -> Rgb {
    match c { CAUSE_OK => GREEN, CAUSE_JIT_UI => CORAL, CAUSE_SCHED => AMBER, CAUSE_GPU => [0xa7,0x8b,0xfa],
        CAUSE_VOP => [0x38,0xbd,0xf8], CAUSE_UI => [0xf4,0x72,0xb6], CAUSE_ACQ => [0x2d,0xd4,0xbf], _ => MUTED }
}

// Format into caller storage. Every byte corresponds to one printable glyph.
struct Line<'a> { buf: &'a mut [u8], len: usize }
impl Write for Line<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for (dst, ch) in self.buf[self.len..].iter_mut().zip(s.chars()) {
            *dst = if ch.is_ascii_graphic() { ch as u8 } else { b' ' };
            self.len += 1;
        }
        Ok(())
    }
}
struct Count(u64);
impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 1000 { return write!(f, "{}", self.0); }
        write!(f, "{},{:03}", Count(self.0 / 1000), self.0 % 1000)
    }
}
pub fn format_hud_label(frame: &HudFrame, out: &mut [u8; HUD_LABEL_CAP]) -> (usize, Option<(usize, usize)>) {
    let mut line = Line { buf: &mut out[..44], len: 0 };
    let mut alert = None;
    let j = &frame.jit;
    let m = &frame.metrics;
    let label = j.active_label();
    let hydrating_bg = frame.phase == HudPhase::ActiveBg && label.starts_with("JIT ");
    if frame.phase == HudPhase::Stalled {
        let loading = label.starts_with("Loading ");
        if loading {
            let _ = line.write_str(label);
        } else {
            let _ = write!(line, "Compiling: {} fns", Count(j.display_fns() as u64));
        }
        if j.ui_stall_ns >= 100_000_000 {
            let tenths = j.ui_stall_ns / 100_000_000;
            let _ = write!(line, " ({}.{}s)", tenths / 10, tenths % 10);
        } else if !loading && !label.is_empty() {
            let _ = write!(line, " {}", label);
        }
    } else if frame.mode == HudMode::AutoHide {
        if hydrating_bg {
            let _ = line.write_str(label);
        } else if (j.o3b_active != 0 || (j.o3_pending == 0 && frame.o3b_swept)) && j.o3b_eligible > 0 {
            let _ = write!(
                line,
                "Optimizing: {}/{} O3",
                Count(j.o3b_done.min(j.o3b_eligible)),
                Count(j.o3b_eligible)
            );
        } else if j.o3_pending != 0 || j.o3_done != 0 || j.o3b_active != 0 {
            let _ = write!(line, "Optimizing: {} O3", Count(j.o3_done));
        } else if j.settle_active {
            let _ = line.write_str("Optimizing cache...");
        } else {
            let _ = write!(line, "Compiling: {} fns", Count(j.display_fns() as u64));
        }
    } else {
        let _ = write!(line, "{:2} FPS", m.fps);
        if m.ui_core_valid {
            let start = line.len + 1;
            let _ = line.write_str(if m.ui_on_big { " A72" } else { " A53!" });
            if !m.ui_on_big { alert = Some((start, line.len)); }
        }
        if m.acq_valid { let _ = write!(line, " ACQ {}", m.acq_hz); }
        let _ = line.write_str(" | ");
        if hydrating_bg { let _ = line.write_str(label); }
        else if !m.jit_enabled { let _ = line.write_str("STATIC"); }
        else if j.o3b_eligible > 0 { let _ = write!(line, "O3B {}/{}", j.o3b_done, j.o3b_eligible); }
        else if j.o3_done > 0 || j.o3_pending > 0 {
            let _ = write!(line, "O3 {}", j.o3_done);
            if j.o3_pending > 0 { let _ = write!(line, " +{}", j.o3_pending); }
        } else if j.o2_done > 0 { let _ = write!(line, "O2 {}", j.o2_done); }
        else { let _ = write!(line, "JIT {}", Count(j.display_fns() as u64)); }
    }
    (line.len, alert)
}

fn ink(text: &[u8], x: u32, row: u32) -> bool {
    let col = x % 6;
    col < 5 && text.get((x / 6) as usize).is_some_and(|&ch| glyph(ch)[1 + 2 * row as usize] & (0x40 >> col) != 0)
}

fn bar_color(us: u32) -> Rgb {
    match us { ..=11_500 => GREEN, ..=16_000 => [0xea,0xb3,0x08], ..=25_000 => [0xf9,0x73,0x16], _ => RED }
}

struct Artwork<'a> {
    frame: &'a HudFrame, label: &'a [u8], alert: Option<(usize, usize)>, p95: &'a [u8], border: Rgb,
}
impl Artwork<'_> {
    fn interior(&self, x: u32, y: u32) -> Rgb {
        let f = self.frame;
        match y {
            3..=9 => {
                if (6..11).contains(&x) && (4..9).contains(&y) && (x as i32-8).pow(2) + (y as i32-6).pow(2) <= 5 {
                    return match f.phase {
                        HudPhase::Stalled => if f.spinner_phase % 8 < 4 { CORAL } else { [0xff,0x96,0x72] },
                        HudPhase::ActiveBg => AMBER,
                        _ if f.metrics.fps < 50 => RED,
                        _ if f.metrics.fps < 85 => AMBER,
                        _ => GREEN,
                    };
                }
                if x >= 14 && ink(self.label, x-14, y-3) {
                    let i = ((x-14)/6) as usize;
                    return if self.alert.is_some_and(|(start,end)| (start..end).contains(&i)) { RED } else { TEXT };
                }
            }
            11 if (6..282).contains(&x) => return [0x24,0x32,0x38],
            13..=37 if (6..246).contains(&x) => {
                let b = f.metrics.bars[((x-6)/5) as usize];
                if (x-6)%5 < 4 && b.frame_us > 0 {
                    if y >= 36 { return cause_color(b.cause); }
                    let h = ((b.frame_us/100 + 10)/20).clamp(1,22);
                    if (35-h..35).contains(&y) { return bar_color(b.frame_us); }
                }
                if y == 22 { return [0x3a,0x26,0x26]; }
                if y == 30 { return [0x22,0x36,0x3e]; }
            }
            15..22 if x >= 249 && ink(b"p95ms", x-249, y-15) => return MUTED,
            25..32 if x >= 249 && ink(self.p95, x-249, y-25) => return TEXT,
            39..42 if (8..280).contains(&x) => {
                let pos = x-8;
                if f.phase != HudPhase::Stalled && f.jit.o3b_eligible > 0 {
                    let width = (272u128 * u128::from(f.jit.o3b_done.min(f.jit.o3b_eligible)) / u128::from(f.jit.o3b_eligible)) as u32;
                    return if pos < width { AMBER } else { TRACK };
                }
                if matches!(f.phase, HudPhase::Stalled | HudPhase::ActiveBg) {
                    let t = (u32::from(f.spinner_phase)*8) % 448;
                    let head = t.min(448-t);
                    if (head..head+48).contains(&pos) {
                        let c = if f.phase == HudPhase::Stalled { CORAL } else { AMBER };
                        return mix(TRACK, c, 48-(2*(pos-head) as i32-47).unsigned_abs(), 48);
                    }
                }
                return TRACK;
            }
            _ => {}
        }
        BG
    }
}

pub fn render_pill(stage: &mut [u32], clean_bg: Option<&[u32]>, rect: HudRect, format: PixelFormat, frame: &HudFrame) {
    let n = rect.pixel_count();
    if rect.scale == 0 || rect.w != HUD_W.saturating_mul(rect.scale) || rect.h != HUD_H.saturating_mul(rect.scale)
        || stage.len() < n || clean_bg.is_some_and(|b| b.len() < n) { return; }
    if frame.opacity_q8 == 0 {
        if let Some(bg) = clean_bg { stage[..n].copy_from_slice(&bg[..n]); }
        return;
    }
    let mut label = [0; HUD_LABEL_CAP];
    let (len, alert) = format_hud_label(frame, &mut label);
    let mut p95 = [b' '; 5];
    let mut value = Line { buf: &mut p95, len: 0 };
    let t = frame.metrics.p95_ms_x10;
    if t >= 1000 { let _ = write!(value, "{:4}", (u32::from(t)+5)/10); }
    else { let _ = write!(value, "{:2}.{}", t/10, t%10); }
    let art = Artwork { frame, label: &label[..len], alert, p95: &p95, border: match frame.phase {
        HudPhase::Stalled => CORAL, HudPhase::ActiveBg => AMBER, _ => BORDER } };
    let r = rect.radius_px();
    let alpha = if frame.mode == HudMode::AutoHide {
        u32::from(PILL_BG_ALPHA_Q8) * u32::from(frame.opacity_q8) / 255
    } else { u32::from(frame.opacity_q8) };
    for (py, row) in stage[..n].chunks_exact_mut(rect.w as usize).enumerate() {
        let y = py as u32;
        let edge_y = y.min(rect.h-1-y);
        for (px, dst) in row.iter_mut().enumerate() {
            let x = px as u32;
            let edge_x = x.min(rect.w-1-x);
            let (outer, inner) = if edge_x < r && edge_y < r {
                let x = i64::from(edge_x)*Q;
                let y = i64::from(edge_y)*Q;
                let center = i64::from(r)*Q;
                (capsule(x,y,center,center,center,center),
                 capsule(x,y,center,center,center,center-i64::from(rect.scale)*Q))
            } else {
                (16, if edge_x.min(edge_y) < rect.scale { 0 } else { 16 })
            };
            let index = py * rect.w as usize + px;
            if outer == 0 {
                if let Some(bg) = clean_bg { *dst = bg[index]; }
                continue;
            }
            let color = match inner {
                0 => art.border,
                16 => art.interior(x/rect.scale,y/rect.scale),
                _ => mix(art.border, art.interior(x/rect.scale,y/rect.scale), inner, outer),
            };
            *dst = if outer == 16 && alpha == 255 { pack_pixel(format,color) }
                else {
                    let bg = clean_bg.map_or_else(|| *dst, |b| b[index]);
                    pack_pixel(format,mix(unpack_pixel(format,bg),color,outer*alpha,16*255))
                };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jit_hud_rect_top_right_scales_and_bounds_check() {
        assert_eq!(HudRect::top_right(128,64), None);
        assert_eq!(HudRect::top_right(304,59), None);
        let r = HudRect::top_right(1024,600).unwrap();
        assert_eq!(r, HudRect { x:728,y:8,w:288,h:44,scale:1 });
        assert_eq!(HudRect::top_right(304,1800).unwrap().scale,1);
        assert_eq!(HudRect::top_right(608,1800).unwrap().radius_px(),16);
        assert_eq!(HudRect::top_right(912,1800).unwrap().pixel_count(), 9*288*44);
    }
    #[test]
    fn jit_hud_rect_stays_clear_of_the_menu_bar_and_the_taskbar() {
        let rect = |w, h, top, bottom| hud_rect_for_screen(w, h, top, bottom, HUD_W, HUD_H);
        // a menu bar on top moves the pill below it
        assert_eq!(rect(1024, 600, 28, 0), Some(HudRect { x: 728, y: 36, w: 288, h: 44, scale: 1 }));
        // a taskbar at the bottom leaves the corner where it was
        assert_eq!(rect(1024, 600, 0, 48), HudRect::top_right(1024, 600));
        for (w, h, top, bottom) in [(1920, 1080, 56, 0), (3840, 2160, 84, 0), (3840, 2160, 0, 144), (608, 240, 28, 48)] {
            let r = rect(w, h, top, bottom).unwrap();
            assert!(r.x + r.w <= w && r.y >= top && r.y + r.h <= h - bottom, "{r:?}");
        }
        // too little room between the bars shrinks it, then drops it
        assert_eq!(rect(1920, 1080, 56, 920).unwrap().scale, 1);
        assert_eq!(rect(1920, 120, 28, 48), None);
    }

    #[test]
    fn jit_hud_state_machine_stall_immediate_bg_debounced_and_800ms_idle_hide() {
        use HudPhase::*;
        let m = HudLiveMetrics::default();
        let mut j = JitHudInput { ahead_pending:1, ..Default::default() };
        let mut c = HudController::new(HudMode::AutoHide);
        assert_eq!(c.idle_poll_ms(false),None);
        assert_eq!(c.tick(0,&j,&m).phase,Hidden);
        assert_eq!(c.tick(BG_DEBOUNCE_NS-1,&j,&m).opacity_q8,0);
        j.ahead_pending = 0;
        assert_eq!(c.tick(BG_DEBOUNCE_NS,&j,&m).phase,Hidden);
        j.ahead_pending = 1;
        c.tick(200_000_000,&j,&m);
        assert_eq!(c.tick(320_000_000,&j,&m).phase,ActiveBg);
        j = JitHudInput::default();
        assert_eq!(c.tick(1_119_999_999,&j,&m).phase,Holding);
        assert_eq!(c.tick(1_220_000_000,&j,&m).opacity_q8,127);
        j.ui_waiting = true;
        assert_eq!(c.tick(1_221_000_000,&j,&m).phase,Stalled);
        j.ui_waiting = false;
        assert_eq!(c.tick(2_221_000_000,&j,&m).phase,Hidden);
        assert_eq!(c.idle_poll_ms(true),Some(250));
        j.ui_waiting = true;
        j.ui_stall_ns = STALL_DEBOUNCE_NS-1;
        assert_eq!(c.tick(3_000_000_000,&j,&m).phase,Hidden);
        j.ui_stall_ns += 1;
        let f = c.tick(3_000_000_001,&j,&m);
        assert_eq!((f.phase,f.opacity_q8,c.idle_poll_ms(true)),(Stalled,255,Some(50)));
        j.ui_stall_ns += 1;
        j.owner_wait_ns_total += 1;
        j.ui_wait_ns_total += 2;
        assert!(f.visual_eq(&c.tick(3_000_000_002,&j,&m)));
        assert!(!f.visual_eq(&c.tick(3_050_000_000,&j,&m)));
        j.ui_stall_ns = 421_000_000;
        j.compiled_fns = 24_180;
        let mut buf = [0; HUD_LABEL_CAP];
        let (n, _) = format_hud_label(&c.tick(4_000_000_000,&j,&m), &mut buf);
        assert_eq!(&buf[..n],b"Compiling: 24,180 fns (0.4s)");
        c.set_mode(HudMode::AlwaysLive);
        let m = HudLiveMetrics { fps:97,ui_core_valid:true, ..m };
        let f = c.tick(5_000_000_000,&JitHudInput::default(),&m);
        let (n,span) = format_hud_label(&f,&mut buf);
        assert_eq!(&buf[..n],b"97 FPS A53! | STATIC");
        let (a,b) = span.unwrap();
        assert_eq!(&buf[a..b], b"A53!");
    }
    #[test]
    fn jit_hud_renders_hydration_bg_and_stalled_loading_spinner() {
        let metrics = HudLiveMetrics {
            fps: 69, ui_core_valid: true, ui_on_big: true, acq_valid: true, acq_hz: 64,
            jit_enabled: true, ..Default::default()
        };
        let mut jit = JitHudInput { ahead_done: 450, ahead_pending: 550, ..Default::default() };
        jit.set_label("JIT 45%");
        let mut controller = HudController::new(HudMode::AutoHide);
        let check_label = |frame: &HudFrame, expected: &[u8]| {
            let mut buf = [0; HUD_LABEL_CAP];
            let (len, _) = format_hud_label(frame, &mut buf);
            assert_eq!(&buf[..len], expected);
        };
        controller.tick(0, &jit, &metrics);
        let bg = controller.tick(BG_DEBOUNCE_NS, &jit, &metrics);
        assert_eq!(bg.phase, HudPhase::ActiveBg);
        check_label(&bg, b"JIT 45%");

        controller.set_mode(HudMode::AlwaysLive);
        let bg = controller.tick(BG_DEBOUNCE_NS, &jit, &metrics);
        assert_eq!(bg.phase, HudPhase::ActiveBg);
        check_label(&bg, b"69 FPS A72 ACQ 64 | JIT 45%");
        let rect = HudRect::top_right(320, 80).unwrap();
        let fmt = PixelFormat::Rgbx8888;
        let mut pixels = [0; HUD_W as usize * HUD_H as usize];
        let mut indicator = |frame: &HudFrame| {
            render_pill(&mut pixels, None, rect, fmt, frame);
            pixels[6 * rect.w as usize + 8]
        };
        assert_eq!(indicator(&bg), pack_pixel(fmt, AMBER));

        jit.set_label("Loading JIT 64%");
        jit.ui_waiting = true;
        jit.ui_stall_ns = 50_000_000;
        let early = controller.tick(BG_DEBOUNCE_NS + jit.ui_stall_ns, &jit, &metrics);
        assert_eq!(early.phase, HudPhase::Stalled);
        check_label(&early, b"Loading JIT 64%");
        let coral = indicator(&early);
        assert_eq!(coral, pack_pixel(fmt, CORAL));
        jit.ui_stall_ns = 900_000_000;
        let stalled = controller.tick(BG_DEBOUNCE_NS + jit.ui_stall_ns, &jit, &metrics);
        assert_eq!(stalled.phase, HudPhase::Stalled);
        check_label(&stalled, b"Loading JIT 64% (0.9s)");
        assert_ne!(indicator(&stalled), coral, "the stalled spinner must pulse");

        let ready = JitHudInput { installed_fns: 21_561, ..Default::default() };
        check_label(&controller.tick(1_100_000_000, &ready, &metrics), b"69 FPS A72 ACQ 64 | JIT 21,561");
    }
    #[test]
    fn jit_hud_render_pill_bgra_rgba_parity_and_clean_restore() {
        const N: usize = HUD_W as usize * HUD_H as usize;
        let r = HudRect::top_right(320,80).unwrap();
        let j = JitHudInput { ui_waiting:true,ui_stall_ns:100_000_000,..Default::default() };
        let mut c = HudController::new(HudMode::AutoHide);
        let mut f = c.tick(0,&j,&HudLiveMetrics::default());
        let mut a = [0u32;N];
        let mut b = [0u32;N];
        let bg_a = core::array::from_fn::<_,N,_>(|i| u32::from_le_bytes([i as u8,17,90,35]));
        let bg_b = bg_a.map(|p| { let [r,g,b,x] = p.to_le_bytes(); u32::from_le_bytes([b,g,r,x]) });
        render_pill(&mut a,Some(&bg_a),r,PixelFormat::Rgbx8888,&f);
        render_pill(&mut b,Some(&bg_b),r,PixelFormat::Bgrx8888,&f);
        assert_eq!(a[0],bg_a[0]);
        assert_ne!(a[20],bg_a[20]);
        for i in 0..N {
            let [r,g,b0,x] = a[i].to_le_bytes();
            assert_eq!(b[i].to_le_bytes(),[b0,g,r,x]);
        }
        f.opacity_q8 = 0;
        render_pill(&mut a,Some(&bg_a),r,PixelFormat::Rgbx8888,&f);
        assert!(a == bg_a, "all channels including the unused byte must be restored");
    }
    #[test]
    fn hud_pill_renders_48_bars_and_color_thresholds() {
        let r = HudRect::top_right(320,80).unwrap();
        let samples = [11_500,11_501,16_000,16_001,25_000,25_001];
        let mut m = HudLiveMetrics::default();
        m.bars = core::array::from_fn(|i| HudBarSample { frame_us:samples[i%6],cause:(i%8) as u8 });
        let f = HudController::new(HudMode::AlwaysLive).tick(0,&JitHudInput::default(),&m);
        let fmt = PixelFormat::Rgbx8888;
        let mut a = [0; HUD_W as usize * HUD_H as usize];
        render_pill(&mut a,None,r,fmt,&f);
        let colors = [GREEN,[0xea,0xb3,8],[0xea,0xb3,8],[0xf9,0x73,0x16],[0xf9,0x73,0x16],RED];
        for i in 0..48 {
            let at = |y:usize, dx:usize| a[y*288+6+5*i+dx];
            assert_eq!(at(34,3),pack_pixel(fmt,colors[i%6]));
            assert_eq!(at(34,4),pack_pixel(fmt,BG));
            assert_eq!(at(36,0),pack_pixel(fmt,cause_color((i%8) as u8)));
        }
    }
    #[test]
    fn classify_spike_attributes_all_causes() {
        let s = SpikeInputs { frame_ns:26_000_000,..Default::default() };
        for (input,cause) in [
            (SpikeInputs { owner_wait_ns:4_000_000,ui_on_little:true,..s },CAUSE_JIT_UI),
            (SpikeInputs { ui_on_little:true,frame_ns:11_500_001,..s },CAUSE_SCHED),
            (SpikeInputs { frame_ns:13_000_000,gpu_ns:9_000_000,..s },CAUSE_OK),
            (SpikeInputs { ui_turn_ns:6_000_000,ui_cpu_ns:2_000_000,..s },CAUSE_SCHED),
            (SpikeInputs { gpu_ns:8_000_000,vop_wait_ns:15_000_000,..s },CAUSE_GPU),
            (SpikeInputs { vop_wait_ns:12_000_000,..s },CAUSE_VOP),
            (SpikeInputs { ui_turn_ns:9_000_000,..s },CAUSE_UI),
            (SpikeInputs { acq_gap_ns:25_000_000,..s },CAUSE_ACQ), (s,CAUSE_UNKNOWN)] {
            assert_eq!(classify_spike(&input),cause);
        }
    }
    #[test]
    fn jit_hud_autohide_shows_live_o3b_progress_and_hot_o3_fallback() {
        let metrics = HudLiveMetrics {
            fps: 89, ui_core_valid: true, ui_on_big: true, acq_valid: true, acq_hz: 62,
            jit_enabled: true, ..Default::default()
        };
        let label_of = |frame: &HudFrame| -> [u8; HUD_LABEL_CAP] {
            let mut buf = [0; HUD_LABEL_CAP];
            let (len, _) = format_hud_label(frame, &mut buf);
            let mut out = [0; HUD_LABEL_CAP];
            out[..len].copy_from_slice(&buf[..len]);
            out
        };
        let check = |frame: &HudFrame, expected: &[u8]| {
            let mut buf = [0; HUD_LABEL_CAP];
            let (len, _) = format_hud_label(frame, &mut buf);
            assert_eq!(&buf[..len], expected);
        };
        let mut c = HudController::new(HudMode::AutoHide);
        let hot = JitHudInput { o3_done: 229, o3_pending: 12, ..Default::default() };
        c.tick(0, &hot, &metrics);
        let f_hot = c.tick(BG_DEBOUNCE_NS, &hot, &metrics);
        assert_eq!(f_hot.phase, HudPhase::ActiveBg);
        check(&f_hot, b"Optimizing: 229 O3");

        // Once background O3 starts, the HUD must show advancing o3b_done/o3b_eligible rather than
        // freezing at hot o3_done.
        let bg1 = JitHudInput { o3_done: 229, o3b_active: 1, o3b_done: 0, o3b_eligible: 16_413, ..Default::default() };
        let f1 = c.tick(BG_DEBOUNCE_NS + 50_000_000, &bg1, &metrics);
        assert_eq!(f1.phase, HudPhase::ActiveBg);
        check(&f1, b"Optimizing: 0/16,413 O3");

        let bg2 = JitHudInput { o3_done: 229, o3b_active: 1, o3b_done: 13_529, o3b_eligible: 16_413, ..Default::default() };
        let f2 = c.tick(BG_DEBOUNCE_NS + 100_000_000, &bg2, &metrics);
        assert_eq!(f2.phase, HudPhase::ActiveBg);
        assert!(!f1.visual_eq(&f2), "advancing o3b_done must redraw the HUD");
        assert_ne!(label_of(&f1), label_of(&f2));
        check(&f2, b"Optimizing: 13,529/16,413 O3");

        // Clamping protects the display if o3b_done transiently exceeds o3b_eligible.
        let bg_over = JitHudInput { o3_done: 229, o3b_active: 1, o3b_done: 17_000, o3b_eligible: 16_413, ..Default::default() };
        let f_over = c.tick(BG_DEBOUNCE_NS + 150_000_000, &bg_over, &metrics);
        check(&f_over, b"Optimizing: 16,413/16,413 O3");

        // When o3b finishes and enters Holding/FadingOut, keep the final o3b count instead of
        // jumping backwards to hot o3_done.
        let bg_done = JitHudInput { o3_done: 229, o3b_active: 0, o3b_done: 16_411, o3b_eligible: 16_413, ..Default::default() };
        let f_hold = c.tick(BG_DEBOUNCE_NS + 200_000_000, &bg_done, &metrics);
        assert_eq!(f_hold.phase, HudPhase::ActiveBg); // count changed on this tick
        let f_hold = c.tick(BG_DEBOUNCE_NS + 250_000_000, &bg_done, &metrics);
        assert_eq!(f_hold.phase, HudPhase::Holding);
        check(&f_hold, b"Optimizing: 16,411/16,413 O3");

        // If hot O3 runs while o3b is inactive (o3b_active == 0, o3_pending > 0), show hot O3.
        let hot_again = JitHudInput { o3_done: 235, o3_pending: 4, o3b_active: 0, o3b_done: 16_411, o3b_eligible: 16_413, ..Default::default() };
        let f_hot2 = c.tick(BG_DEBOUNCE_NS + 300_000_000, &hot_again, &metrics);
        assert_eq!(f_hot2.phase, HudPhase::ActiveBg);
        check(&f_hot2, b"Optimizing: 235 O3");

        // Zero eligible guard: fall back cleanly to hot O3 label instead of printing /0.
        let no_elig = JitHudInput { o3_done: 229, o3b_active: 1, o3b_done: 0, o3b_eligible: 0, ..Default::default() };
        let f_zero = c.tick(BG_DEBOUNCE_NS + 350_000_000, &no_elig, &metrics);
        check(&f_zero, b"Optimizing: 229 O3");

        // AlwaysLive continues to render O3B {done}/{eligible}.
        c.set_mode(HudMode::AlwaysLive);
        let f_live = c.tick(BG_DEBOUNCE_NS + 400_000_000, &bg2, &metrics);
        check(&f_live, b"89 FPS A72 ACQ 62 | O3B 13529/16413");
    }
    #[test]
    fn jit_hud_autohide_stays_hidden_through_pool_prelink_and_settle() {
        use HudPhase::*;
        let m = HudLiveMetrics::default();
        let check = |frame: &HudFrame, expected: &[u8]| {
            let mut buf = [0; HUD_LABEL_CAP];
            let (len, _) = format_hud_label(frame, &mut buf);
            assert_eq!(&buf[..len], expected);
        };
        let linked = |n: u64| JitHudInput { o3b_done: n, o3b_eligible: n, ..Default::default() };
        let mut c = HudController::new(HudMode::AutoHide);
        // Pool prelink links cached O3 bodies: done and eligible climb together, nothing compiles.
        for (i, n) in [24_221, 24_223, 60_000, 120_000, 174_071].into_iter().enumerate() {
            let f = c.tick(i as u64 * BG_DEBOUNCE_NS, &linked(n), &m);
            assert_eq!((f.phase, f.opacity_q8), (Hidden, 0), "prelink at {n}");
        }
        // The settle sweep and rebuild reclaim memory: no banner either.
        let settle = JitHudInput { settle_active: true, ..linked(174_071) };
        for i in 5..12 {
            assert_eq!(c.tick(i * BG_DEBOUNCE_NS, &settle, &m).phase, Hidden);
        }
        // A UI stall during prelink shows; the hold after it claims no O3 work.
        let stall = JitHudInput { ui_waiting: true, ui_stall_ns: STALL_DEBOUNCE_NS, ..linked(174_071) };
        assert_eq!(c.tick(2_000_000_000, &stall, &m).phase, Stalled);
        let hold = c.tick(2_100_000_000, &linked(180_000), &m);
        assert_eq!(hold.phase, Holding);
        check(&hold, b"Compiling: 0 fns");
        check(&c.tick(2_200_000_000, &JitHudInput { settle_active: true, ..linked(181_000) }, &m), b"Optimizing cache...");
        assert_eq!(c.tick(3_000_000_000, &linked(182_000), &m).phase, Hidden);

        // A real sweep (slots scanned past the prelinked count, a compile running) shows, and its
        // final count stays the label while the HUD holds.
        let sweep = JitHudInput { o3b_active: 1, o3b_eligible: 182_002, ..linked(182_000) };
        assert_eq!(c.tick(4_000_000_000, &sweep, &m).phase, Hidden);
        let f = c.tick(4_000_000_000 + BG_DEBOUNCE_NS, &sweep, &m);
        assert_eq!(f.phase, ActiveBg);
        check(&f, b"Optimizing: 182,000/182,002 O3");
        let f = c.tick(4_200_000_000, &linked(182_002), &m);
        assert_eq!(f.phase, Holding);
        check(&f, b"Optimizing: 182,002/182,002 O3");
        assert_eq!(c.tick(5_300_000_000, &linked(182_002), &m).phase, Hidden);
        // Once hidden, the next stall's hold is not that sweep's any more.
        assert_eq!(c.tick(6_000_000_000, &JitHudInput { ui_waiting: true, ui_stall_ns: STALL_DEBOUNCE_NS, ..linked(182_002) }, &m).phase, Stalled);
        check(&c.tick(6_100_000_000, &linked(190_000), &m), b"Compiling: 0 fns");
    }
}
