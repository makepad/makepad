// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native Makepad Splash Shader Studio Desktop & Window Manager running live on Apple M4
//! (`t8132` / `Apple9` `G16G`) with double-buffered 1080p HDMI swapchain and USB-C HID input.
//!
//! Architecture:
//! - Every single pixel on the 1920x1080 display is rendered in ONE single-pass `TA + 3D` frame
//!   via `build_apple9_hal_draw_pass` using 10 genuine `makepad-script -> ShaderIR -> Apple9 ISA`
//!   compiled Makepad Splash shaders (`SPLASH_BACKDROP`, `SPLASH_CARD`, `SPLASH_PLASMA`,
//!   `SPLASH_SCOPE`, `SPLASH_BUTTON`, `SPLASH_ROTARY`, `SPLASH_SLIDER`, `SPLASH_TOGGLE`,
//!   `SPLASH_TEXT`, `SPLASH_CURSOR`).
//! - All typography is real `IBMPlexSans-Text.ttf` analytical Signed Distance Field (SDF) text
//!   generated in `no_std` by `apple_font_sdf::SdfFontAtlas` into a `512x512` `R8G8B8A8Unorm`
//!   linear texture sampled with `FilterMode::Linear` + screen-space `dFdx`/`dFdy` anti-aliasing.
//! - Translucent floating glass panels and UI widgets composite on-chip via Apple9 tilebuffer
//!   premultiplied alpha blending (`ordered_tile_access = true`).
//! - USB-C HID mouse/keyboard events translate through `makepad_os_wm::input::EvdevTranslator` to
//!   interact live with presets, rotary studio knobs, sliders, pill toggles, draggable floating
//!   glass inspector, dock buttons, and the top-bar `Switch OS` restart button.
use super::super::{mmu::phys_to_virt, timer};
use super::apple_display::HdmiScanoutHandoff;
use super::apple_gpu::{Live, COMMANDS_VA, EXEC_VA, SURFACE1_VA, SURFACE_VA};
use super::apple_hw;
use alloc::{format, vec::Vec};
use apple_agx::fw::FwError;
use apple_agx::payload::RenderPass;
use apple_agx::uat::UAT_PAGE_SIZE;
use apple_agx::{
    build_apple9_hal_draw_pass, Apple9HalDraw, FilterMode, LinearSurfaceTarget, PixelFormat,
    PrimitiveTopology, SamplerDesc, Texture2dDesc, TextureLayoutKind, SPLASH_BACKDROP,
    SPLASH_BUTTON, SPLASH_CARD, SPLASH_CURSOR, SPLASH_PLASMA, SPLASH_ROTARY, SPLASH_SCOPE,
    SPLASH_SLIDER, SPLASH_TEXT, SPLASH_TOGGLE,
};
use core::fmt::Write;
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_core::crc32::crc32_ieee;
use makepad_os_wm::input::{EvdevEvent, EvdevTranslator};
use makepad_os_wm::sdf_font::{SdfFontAtlas, ATLAS_BYTES, ATLAS_HEIGHT, ATLAS_STRIDE, ATLAS_WIDTH};
use makepad_os_wm::surface::{button, WmInputEvent, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE};

/// Embedded `IBM Plex Sans` TrueType font (`widgets/resources/IBMPlexSans-Text.ttf`, OFL).
const IBM_PLEX_SANS_TTF: &[u8] =
    include_bytes!("../../../../../../../widgets/resources/IBMPlexSans-Text.ttf");

macro_rules! wlog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

/// Dedicated `RENDER_ASID` GPU VA for the `512x512` `R8G8B8A8Unorm` analytical SDF font atlas.
const WM_FONT_ATLAS_VA: u64 = 0x21_0000_0000;

/// Live M4 platform telemetry snapshot supplied from `apple_boot.rs`.
#[derive(Clone, Copy, Default)]
pub(super) struct LiveHwTelemetry {
    pub cpu_cores: u32,
    pub ram_free_mib: u32,
    pub ram_total_mib: u32,
    pub temp_milli_c: Option<i64>,
    pub fan_rpm: Option<u32>,
    pub usb_hid_ports: u32,
}

#[derive(Clone, Copy)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    None,
    Slider(usize),
    Knob { idx: usize, start_y_bits: u32, start_val_bits: u32 },
    Inspector { ox_bits: u32, oy_bits: u32 },
}

#[derive(Clone, Copy)]
struct StudioPreset {
    name: &'static str,
    knobs: [f32; 4], // [freq, speed, glow, hue]
    sliders: [f32; 3], // [plasma_speed, scope_gain, grid_opacity]
}

const PRESETS: [StudioPreset; 4] = [
    StudioPreset {
        name: "Cyber Plasma",
        knobs: [0.56, 0.54, 0.72, 0.24],
        sliders: [0.58, 0.74, 0.42],
    },
    StudioPreset {
        name: "Aurora Borealis",
        knobs: [0.34, 0.36, 0.86, 0.62],
        sliders: [0.38, 0.60, 0.50],
    },
    StudioPreset {
        name: "Solar Flare",
        knobs: [0.78, 0.74, 0.92, 0.88],
        sliders: [0.78, 0.88, 0.32],
    },
    StudioPreset {
        name: "Reset Defaults",
        knobs: [0.50, 0.50, 0.68, 0.15],
        sliders: [0.52, 0.70, 0.40],
    },
];

const KNOB_LABELS: [&str; 4] = ["FREQUENCY", "WAVE SPEED", "BLOOM GLOW", "HUE SHIFT"];
const KNOB_ACCENTS: [[f32; 4]; 4] = [
    [0.16, 0.84, 1.00, 1.0], // electric cyan
    [0.66, 0.42, 1.00, 1.0], // studio violet
    [0.20, 0.92, 0.62, 1.0], // emerald mint
    [1.00, 0.42, 0.64, 1.0], // neon rose
];

const SLIDER_LABELS: [&str; 3] = ["Plasma Speed", "Scope Gain", "Studio Grid"];
const SLIDER_ACCENTS: [([f32; 4], [f32; 4]); 3] = [
    ([0.10, 0.62, 0.96, 1.0], [0.54, 0.36, 1.00, 1.0]),
    ([0.12, 0.78, 0.54, 1.0], [0.18, 0.88, 1.00, 1.0]),
    ([0.52, 0.34, 0.98, 1.0], [1.00, 0.38, 0.66, 1.0]),
];

const TOGGLE_LABELS: [(&str, &str); 2] = [
    ("Glass Scanlines", "Subtle CRT aperture"),
    ("Auto-Modulate", "Live 60 FPS sweep"),
];

const DOCK_ITEMS: [(&str, [f32; 4], [f32; 4]); 5] = [
    ("Studio", [0.14, 0.52, 0.86, 1.0], [0.09, 0.28, 0.56, 1.0]),
    ("Scope", [0.12, 0.60, 0.48, 1.0], [0.08, 0.34, 0.30, 1.0]),
    ("Shaders", [0.44, 0.26, 0.82, 1.0], [0.24, 0.14, 0.48, 1.0]),
    ("Silicon", [0.76, 0.42, 0.16, 1.0], [0.44, 0.22, 0.10, 1.0]),
    ("macOS", [0.74, 0.20, 0.28, 1.0], [0.46, 0.12, 0.18, 1.0]),
];

/// Fast `no_std` sine approximation (Bhaskara/parabolic, max error < 0.0012).
#[inline]
fn sin_approx(rad: f32) -> f32 {
    const TAU: f32 = core::f32::consts::TAU;
    const PI: f32 = core::f32::consts::PI;
    let k = (rad / TAU) as i32;
    let mut x = rad - (k as f32) * TAU;
    if x > PI {
        x -= TAU;
    } else if x < -PI {
        x += TAU;
    }
    let y = (4.0 / PI) * x - (4.0 / (PI * PI)) * x * if x < 0.0 { -x } else { x };
    0.225 * (y * if y < 0.0 { -y } else { y } - y) + y
}

#[inline]
fn bytes_of_f32s(words: &[f32]) -> &[u8] {
    // SAFETY: `f32` is 4 bytes with no uninitialized padding on LE ARM64.
    unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 4) }
}

/// Emits one `SPLASH_CARD` instance (`SassDrawInfo` layout: `rect_pos(2), rect_size(2), style(4),
/// color_top(4), color_bot(4), border_top(4), border_bot(4)`), expanding the quad by `pad` so the
/// visible rounded box aligns cleanly with `(x, y, w, h)`.
#[allow(clippy::too_many_arguments)]
fn push_card(
    out: &mut Vec<f32>,
    r: Rect,
    radius: f32,
    border_w: f32,
    pad: f32,
    shadow_alpha: f32,
    col_top: [f32; 4],
    col_bot: [f32; 4],
    bdr_top: [f32; 4],
    bdr_bot: [f32; 4],
) {
    out.extend_from_slice(&[
        r.x - pad,
        r.y - pad,
        r.w + pad * 2.0,
        r.h + pad * 2.0,
        radius,
        border_w,
        pad,
        shadow_alpha,
        col_top[0], col_top[1], col_top[2], col_top[3],
        col_bot[0], col_bot[1], col_bot[2], col_bot[3],
        bdr_top[0], bdr_top[1], bdr_top[2], bdr_top[3],
        bdr_bot[0], bdr_bot[1], bdr_bot[2], bdr_bot[3],
    ]);
}

/// Emits one `SPLASH_BUTTON` instance (`SassDrawInfo` layout: `rect_pos(2), rect_size(2), state(4),
/// color_top(4), color_bot(4), border_col(4)`), compensating for its built-in 3px contact shadow.
#[allow(clippy::too_many_arguments)]
fn push_button(
    out: &mut Vec<f32>,
    r: Rect,
    radius: f32,
    hover: f32,
    down: f32,
    active: f32,
    col_top: [f32; 4],
    col_bot: [f32; 4],
    border: [f32; 4],
) {
    const PAD: f32 = 3.0;
    out.extend_from_slice(&[
        r.x - PAD,
        r.y - PAD,
        r.w + PAD * 2.0,
        r.h + PAD * 2.0,
        radius,
        hover,
        down,
        active,
        col_top[0], col_top[1], col_top[2], col_top[3],
        col_bot[0], col_bot[1], col_bot[2], col_bot[3],
        border[0], border[1], border[2], border[3],
    ]);
}

/// Emits one `SPLASH_SLIDER` instance (`SassDrawInfo` layout: `rect_pos(2), rect_size(2),
/// params(4), accent_a(4), accent_b(4)`).
fn push_slider(
    out: &mut Vec<f32>,
    r: Rect,
    value: f32,
    hover: f32,
    track_h: f32,
    thumb_r: f32,
    accent_a: [f32; 4],
    accent_b: [f32; 4],
) {
    out.extend_from_slice(&[
        r.x, r.y, r.w, r.h,
        value.clamp(0.0, 1.0), hover, track_h, thumb_r,
        accent_a[0], accent_a[1], accent_a[2], accent_a[3],
        accent_b[0], accent_b[1], accent_b[2], accent_b[3],
    ]);
}

/// Emits one `SPLASH_ROTARY` instance (`SassDrawInfo` layout: `rect_pos(2), rect_size(2),
/// params(4), accent(4)`).
fn push_rotary(
    out: &mut Vec<f32>,
    r: Rect,
    value: f32,
    hover: f32,
    ring_w: f32,
    glow: f32,
    accent: [f32; 4],
) {
    out.extend_from_slice(&[
        r.x, r.y, r.w, r.h,
        value.clamp(0.0, 1.0), hover, ring_w, glow,
        accent[0], accent[1], accent[2], accent[3],
    ]);
}

/// Emits one `SPLASH_TOGGLE` instance (`SassDrawInfo` layout: `rect_pos(2), rect_size(2),
/// params(4), accent(4)`), compensating for its built-in 2px pad.
fn push_toggle(out: &mut Vec<f32>, r: Rect, on: bool, hover: f32, accent: [f32; 4]) {
    const PAD: f32 = 2.0;
    out.extend_from_slice(&[
        r.x - PAD, r.y - PAD, r.w + PAD * 2.0, r.h + PAD * 2.0,
        if on { 1.0 } else { 0.0 }, hover, 0.0, 0.0,
        accent[0], accent[1], accent[2], accent[3],
    ]);
}

/// Layout geometry for the 1920x1080 Makepad Shader Studio Desktop.
struct StudioLayout {
    topbar: Rect,
    switch_btn: Rect,
    win1: Rect,
    plasma: Rect,
    preset_btns: [Rect; 4],
    knobs_card: Rect,
    knobs: [Rect; 4],
    sliders_card: Rect,
    sliders: [Rect; 3],
    toggles_card: Rect,
    toggles: [Rect; 2],
    win2: Rect,
    scope: Rect,
    metrics: [Rect; 4],
    inspector: Rect,
    inspector_hdr: Rect,
    dock: Rect,
    dock_btns: [Rect; 5],
}

impl StudioLayout {
    fn compute(w: f32, h: f32, insp_pos: [f32; 2]) -> Self {
        let topbar = Rect::new(0.0, 0.0, w, 46.0);
        let switch_btn = Rect::new(w - 156.0, 7.0, 134.0, 32.0);

        // Left Main Window: Makepad Shader Studio
        let win1 = Rect::new(28.0, 64.0, 1092.0, (h - 168.0).max(860.0));
        let plasma = Rect::new(win1.x + 24.0, win1.y + 62.0, win1.w - 48.0, 362.0);

        let btn_gap = 14.0;
        let btn_w = (plasma.w - btn_gap * 3.0) / 4.0;
        let btn_y = plasma.y + plasma.h + 18.0;
        let preset_btns = [
            Rect::new(plasma.x, btn_y, btn_w, 40.0),
            Rect::new(plasma.x + (btn_w + btn_gap), btn_y, btn_w, 40.0),
            Rect::new(plasma.x + 2.0 * (btn_w + btn_gap), btn_y, btn_w, 40.0),
            Rect::new(plasma.x + 3.0 * (btn_w + btn_gap), btn_y, btn_w, 40.0),
        ];

        let knobs_card = Rect::new(plasma.x, btn_y + 56.0, plasma.w, 178.0);
        let k_slot = knobs_card.w / 4.0;
        let k_sz = 96.0;
        let k_y = knobs_card.y + 34.0;
        let knobs = [
            Rect::new(knobs_card.x + k_slot * 0.5 - k_sz * 0.5, k_y, k_sz, k_sz),
            Rect::new(knobs_card.x + k_slot * 1.5 - k_sz * 0.5, k_y, k_sz, k_sz),
            Rect::new(knobs_card.x + k_slot * 2.5 - k_sz * 0.5, k_y, k_sz, k_sz),
            Rect::new(knobs_card.x + k_slot * 3.5 - k_sz * 0.5, k_y, k_sz, k_sz),
        ];

        let row2_y = knobs_card.y + knobs_card.h + 16.0;
        let row2_h = (win1.y + win1.h - row2_y - 20.0).max(162.0);
        let sliders_card = Rect::new(plasma.x, row2_y, 646.0, row2_h);
        let toggles_card = Rect::new(
            sliders_card.x + sliders_card.w + 16.0,
            row2_y,
            plasma.w - sliders_card.w - 16.0,
            row2_h,
        );
        let sliders = [
            Rect::new(sliders_card.x + 156.0, sliders_card.y + 42.0, sliders_card.w - 234.0, 28.0),
            Rect::new(sliders_card.x + 156.0, sliders_card.y + 84.0, sliders_card.w - 234.0, 28.0),
            Rect::new(sliders_card.x + 156.0, sliders_card.y + 126.0, sliders_card.w - 234.0, 28.0),
        ];
        let toggles = [
            Rect::new(toggles_card.x + toggles_card.w - 78.0, toggles_card.y + 52.0, 56.0, 30.0),
            Rect::new(toggles_card.x + toggles_card.w - 78.0, toggles_card.y + 110.0, 56.0, 30.0),
        ];

        // Right Upper Window: Apple M4 G16G Silicon Telemetry
        let win2_x = win1.x + win1.w + 22.0;
        let win2_w = (w - win2_x - 28.0).max(660.0);
        let win2 = Rect::new(win2_x, 64.0, win2_w, 650.0);
        let scope = Rect::new(win2.x + 24.0, win2.y + 62.0, win2.w - 48.0, 294.0);
        let m_gap = 14.0;
        let m_w = (scope.w - m_gap) * 0.5;
        let m_h = 122.0;
        let m_y0 = scope.y + scope.h + 18.0;
        let m_y1 = m_y0 + m_h + m_gap;
        let metrics = [
            Rect::new(scope.x, m_y0, m_w, m_h),
            Rect::new(scope.x + m_w + m_gap, m_y0, m_w, m_h),
            Rect::new(scope.x, m_y1, m_w, m_h),
            Rect::new(scope.x + m_w + m_gap, m_y1, m_w, m_h),
        ];

        // Floating Translucent Glass Inspector (overlaps bottom of Window 2 to prove hardware alpha blend!)
        let insp_w = (win2_w - 44.0).min(688.0);
        let insp_h = 276.0;
        let inspector = Rect::new(insp_pos[0], insp_pos[1], insp_w, insp_h);
        let inspector_hdr = Rect::new(inspector.x, inspector.y, inspector.w, 44.0);

        // Bottom Floating Glass Dock
        let dock_w = 660.0;
        let dock_h = 58.0;
        let dock = Rect::new((w - dock_w) * 0.5, h - dock_h - 18.0, dock_w, dock_h);
        let d_gap = 12.0;
        let d_pad = 14.0;
        let d_bw = (dock_w - d_pad * 2.0 - d_gap * 4.0) / 5.0;
        let dock_btns = [
            Rect::new(dock.x + d_pad, dock.y + 10.0, d_bw, 38.0),
            Rect::new(dock.x + d_pad + (d_bw + d_gap), dock.y + 10.0, d_bw, 38.0),
            Rect::new(dock.x + d_pad + 2.0 * (d_bw + d_gap), dock.y + 10.0, d_bw, 38.0),
            Rect::new(dock.x + d_pad + 3.0 * (d_bw + d_gap), dock.y + 10.0, d_bw, 38.0),
            Rect::new(dock.x + d_pad + 4.0 * (d_bw + d_gap), dock.y + 10.0, d_bw, 38.0),
        ];

        Self {
            topbar,
            switch_btn,
            win1,
            plasma,
            preset_btns,
            knobs_card,
            knobs,
            sliders_card,
            sliders,
            toggles_card,
            toggles,
            win2,
            scope,
            metrics,
            inspector,
            inspector_hdr,
            dock,
            dock_btns,
        }
    }
}

/// Live M4 Makepad Splash Shader Studio Desktop runtime on Apple9 (`G16G`).
pub(super) struct WmRuntime {
    atlas: SdfFontAtlas,
    translator: EvdevTranslator,
    /// `[slot0, slot1]` GPU VAs and physical addresses (`slot1` is `None` in private fallback).
    slots: [Option<(u64, u64, u32, u32, u32)>; 2],
    width: u32,
    height: u32,
    boot_ns: u64,
    now_ns: u64,
    flips: (u64, u64),
    telem: LiveHwTelemetry,
    frames_rendered: u64,
    last_gpu_us: u64,
    last_cpu_us: u64,
    burst_min_us: u64,
    burst_avg_us: u64,
    fps_est: u32,
    fps_window_ns: u64,
    fps_window_frames: u32,
    hid_events_total: u64,
    g5_verified: bool,
    swapchain_reported: bool,
    soak_reported: bool,
    // Live interactive studio state
    preset: usize,
    knobs: [f32; 4],
    sliders: [f32; 3],
    toggles: [bool; 2],
    dock_active: usize,
    inspector_pos: [f32; 2],
    cursor: [f32; 2],
    mouse_down: bool,
    drag: DragTarget,
    switch_os_requested: bool,
    // Reusable per-frame buffers (zero per-frame heap churn)
    cards_bg: Vec<f32>,
    cards_fg: Vec<f32>,
    buttons: Vec<f32>,
    sliders_inst: Vec<f32>,
    rotaries: Vec<f32>,
    toggles_inst: Vec<f32>,
    plasma_inst: Vec<f32>,
    scope_inst: Vec<f32>,
    text_bg: Vec<f32>,
    text_fg: Vec<f32>,
    cursor_inst: Vec<f32>,
    translated: Vec<WmInputEvent>,
    raw_input: Vec<VirtioInputEvent>,
}

impl WmRuntime {
    /// Builds the `512x512` `IBMPlexSans-Text.ttf` analytical SDF atlas, uploads it into
    /// `RENDER_ASID`, maps HDMI swapchain slot 1, and prepares the live Makepad Shader Studio.
    pub(super) fn new(
        live: &mut Live,
        swapchain: Option<[HdmiScanoutHandoff; 2]>,
        now_ns: u64,
        telem: LiveHwTelemetry,
    ) -> Result<Self, FwError> {
        let (width, height, slots) = match swapchain {
            Some([s0, s1]) => {
                let bytes1 =
                    (u64::from(s1.stride) * u64::from(s1.height)).next_multiple_of(UAT_PAGE_SIZE);
                live.map_extra_scanout(SURFACE1_VA, s1.phys_addr, bytes1)?;
                (
                    s0.width,
                    s0.height,
                    [
                        Some((SURFACE_VA, s0.phys_addr, s0.width, s0.height, s0.stride)),
                        Some((SURFACE1_VA, s1.phys_addr, s1.width, s1.height, s1.stride)),
                    ],
                )
            }
            None => {
                let s0 = live.primary_surface();
                (s0.2, s0.3, [Some(s0), None])
            }
        };

        let t0 = timer::monotonic_ns();
        let atlas = SdfFontAtlas::from_ttf(IBM_PLEX_SANS_TTF).ok_or(FwError::InvalidState)?;
        let sdf_us = (timer::monotonic_ns().saturating_sub(t0)) / 1000;
        let mut atlas_mapped = 0u64;
        live.ensure_render_rw(
            WM_FONT_ATLAS_VA,
            &mut atlas_mapped,
            (ATLAS_BYTES as u64).next_multiple_of(UAT_PAGE_SIZE),
        )?;
        live.write_render_va(WM_FONT_ATLAS_VA, &atlas.pixels)?;
        wlog!(
            "[wm-agx] IBMPlexSans-Text.ttf 512x512 analytical SDF atlas ready in {sdf_us} us (VA={WM_FONT_ATLAS_VA:#x})"
        );

        let cx = (width as f32 * 0.56).clamp(120.0, width as f32 - 80.0);
        let cy = (height as f32 * 0.42).clamp(120.0, height as f32 - 80.0);
        let insp_x = (width as f32 - 728.0).max(1152.0);
        let insp_y = 674.0f32.min(height as f32 - 360.0);

        Ok(Self {
            atlas,
            translator: EvdevTranslator::new(cx as i32, cy as i32),
            slots,
            width,
            height,
            boot_ns: now_ns,
            now_ns,
            flips: (0, 0),
            telem,
            frames_rendered: 0,
            last_gpu_us: 0,
            last_cpu_us: 0,
            burst_min_us: 0,
            burst_avg_us: 0,
            fps_est: 60,
            fps_window_ns: now_ns,
            fps_window_frames: 0,
            hid_events_total: 0,
            g5_verified: false,
            swapchain_reported: false,
            soak_reported: false,
            preset: 0,
            knobs: PRESETS[0].knobs,
            sliders: PRESETS[0].sliders,
            toggles: [true, true],
            dock_active: 0,
            inspector_pos: [insp_x, insp_y],
            cursor: [cx, cy],
            mouse_down: false,
            drag: DragTarget::None,
            switch_os_requested: false,
            cards_bg: Vec::with_capacity(24 * 24),
            cards_fg: Vec::with_capacity(4 * 24),
            buttons: Vec::with_capacity(24 * 20),
            sliders_inst: Vec::with_capacity(4 * 16),
            rotaries: Vec::with_capacity(4 * 12),
            toggles_inst: Vec::with_capacity(4 * 12),
            plasma_inst: Vec::with_capacity(8),
            scope_inst: Vec::with_capacity(8),
            text_bg: Vec::with_capacity(1024 * 12),
            text_fg: Vec::with_capacity(320 * 12),
            cursor_inst: Vec::with_capacity(4),
            translated: Vec::new(),
            raw_input: Vec::new(),
        })
    }

    pub(super) fn has_swapchain(&self) -> bool {
        self.slots[1].is_some()
    }

    fn layout(&self) -> StudioLayout {
        StudioLayout::compute(self.width as f32, self.height as f32, self.inspector_pos)
    }

    /// Feeds live USB-C HID events through `EvdevTranslator` into the Makepad Shader Studio widgets.
    pub(super) fn ingest_input(&mut self, events: &[VirtioInputEvent]) -> bool {
        if events.is_empty() {
            return false;
        }
        self.hid_events_total += events.len() as u64;
        self.translated.clear();
        for ev in events {
            self.translator.feed(
                EvdevEvent::new(ev.event_type, ev.code, ev.value as i32),
                self.width,
                self.height,
                &mut self.translated,
            );
        }
        let lay = self.layout();
        let events_copy: Vec<WmInputEvent> = self.translated.drain(..).collect();
        for ev in events_copy {
            match ev.kind {
                WM_EV_POINTER_MOVE => {
                    self.cursor = [
                        (ev.a as f32).clamp(0.0, self.width as f32 - 1.0),
                        (ev.b as f32).clamp(0.0, self.height as f32 - 1.0),
                    ];
                    match self.drag {
                        DragTarget::Slider(i) => {
                            let r = lay.sliders[i];
                            let pad = 12.0;
                            let span = (r.w - pad * 2.0).max(4.0);
                            self.sliders[i] = ((self.cursor[0] - (r.x + pad)) / span).clamp(0.0, 1.0);
                        }
                        DragTarget::Knob { idx, start_y_bits, start_val_bits } => {
                            let sy = f32::from_bits(start_y_bits);
                            let sv = f32::from_bits(start_val_bits);
                            self.knobs[idx] = (sv + (sy - self.cursor[1]) / 160.0).clamp(0.0, 1.0);
                        }
                        DragTarget::Inspector { ox_bits, oy_bits } => {
                            let ox = f32::from_bits(ox_bits);
                            let oy = f32::from_bits(oy_bits);
                            self.inspector_pos = [
                                (self.cursor[0] - ox).clamp(16.0, self.width as f32 - lay.inspector.w - 16.0),
                                (self.cursor[1] - oy).clamp(54.0, self.height as f32 - lay.inspector.h - 84.0),
                            ];
                        }
                        DragTarget::None => {}
                    }
                }
                WM_EV_POINTER_BUTTON if ev.a == button::LEFT => {
                    let pressed = ev.b != 0;
                    self.mouse_down = pressed;
                    let (px, py) = (self.cursor[0], self.cursor[1]);
                    if pressed {
                        if lay.switch_btn.contains(px, py) || lay.dock_btns[4].contains(px, py) {
                            self.switch_os_requested = true;
                        } else if lay.inspector_hdr.contains(px, py) {
                            self.drag = DragTarget::Inspector {
                                ox_bits: (px - self.inspector_pos[0]).to_bits(),
                                oy_bits: (py - self.inspector_pos[1]).to_bits(),
                            };
                        } else {
                            for (i, r) in lay.preset_btns.iter().enumerate() {
                                if r.contains(px, py) {
                                    self.preset = i;
                                    self.knobs = PRESETS[i].knobs;
                                    self.sliders = PRESETS[i].sliders;
                                }
                            }
                            for (i, r) in lay.knobs.iter().enumerate() {
                                if r.contains(px, py) {
                                    self.drag = DragTarget::Knob {
                                        idx: i,
                                        start_y_bits: py.to_bits(),
                                        start_val_bits: self.knobs[i].to_bits(),
                                    };
                                }
                            }
                            for (i, r) in lay.sliders.iter().enumerate() {
                                if r.contains(px, py) {
                                    let pad = 12.0;
                                    let span = (r.w - pad * 2.0).max(4.0);
                                    self.sliders[i] = ((px - (r.x + pad)) / span).clamp(0.0, 1.0);
                                    self.drag = DragTarget::Slider(i);
                                }
                            }
                            for (i, r) in lay.toggles.iter().enumerate() {
                                if r.contains(px, py) {
                                    self.toggles[i] = !self.toggles[i];
                                }
                            }
                            for (i, r) in lay.dock_btns.iter().enumerate().take(4) {
                                if r.contains(px, py) {
                                    self.dock_active = i;
                                }
                            }
                        }
                    } else {
                        self.drag = DragTarget::None;
                    }
                }
                _ => {}
            }
        }
        self.switch_os_requested
    }

    /// Updates live telemetry & animation clocks for the next VSync-paced backbuffer frame.
    pub(super) fn tick_content(
        &mut self,
        now_ns: u64,
        flips: (u64, u64),
        telem: LiveHwTelemetry,
    ) -> Result<(), FwError> {
        self.now_ns = now_ns;
        self.flips = flips;
        self.telem = telem;
        Ok(())
    }

    /// Builds and executes the complete 10-shader Makepad Splash Shader Studio Desktop into `slot`.
    pub(super) fn render_slot(&mut self, live: &mut Live, slot: usize) -> Result<u64, FwError> {
        let cpu_t0 = timer::monotonic_ns();
        let Some((fb_va, fb_pa, fb_w, fb_h, fb_stride)) = self.slots[slot] else {
            return Err(FwError::InvalidState);
        };
        let fw = fb_w as f32;
        let fh = fb_h as f32;
        let t_sec = (self.now_ns.saturating_sub(self.boot_ns)) as f32 * 1e-9;
        let uptime_s = self.now_ns / 1_000_000_000;
        let lay = self.layout();
        let (mx, my) = (self.cursor[0], self.cursor[1]);

        // Smooth optional studio auto-modulation so knobs & shader uniforms stay alive at 60 FPS.
        let mut live_knobs = self.knobs;
        if self.toggles[1] && self.drag == DragTarget::None {
            live_knobs[0] = (self.knobs[0] + 0.08 * sin_approx(t_sec * 0.45)).clamp(0.08, 0.95);
            live_knobs[3] = (self.knobs[3] + 0.14 * sin_approx(t_sec * 0.30 + 1.1)).clamp(0.05, 0.95);
        }

        self.cards_bg.clear();
        self.cards_fg.clear();
        self.buttons.clear();
        self.sliders_inst.clear();
        self.rotaries.clear();
        self.toggles_inst.clear();
        self.plasma_inst.clear();
        self.scope_inst.clear();
        self.text_bg.clear();
        self.text_fg.clear();
        self.cursor_inst.clear();

        // Shared palette colors
        let text_hi = [0.94, 0.97, 1.00, 1.0];
        let text_mid = [0.68, 0.77, 0.90, 1.0];
        let text_dim = [0.46, 0.56, 0.72, 1.0];
        let cyan = [0.22, 0.88, 1.00, 1.0];
        let emerald = [0.26, 0.94, 0.66, 1.0];
        let violet = [0.76, 0.56, 1.00, 1.0];
        let amber = [1.00, 0.78, 0.32, 1.0];

        // ── 1. Top Glass Menu Bar ───────────────────────────────────────────────────────────
        push_card(
            &mut self.cards_bg,
            lay.topbar,
            0.0,
            1.0,
            0.0,
            0.0,
            [0.055, 0.075, 0.125, 0.88],
            [0.040, 0.055, 0.095, 0.88],
            [0.24, 0.36, 0.54, 0.35],
            [0.18, 0.28, 0.44, 0.45],
        );
        // Brand pill badge in top bar
        push_card(
            &mut self.cards_bg,
            Rect::new(22.0, 9.0, 146.0, 28.0),
            8.0,
            1.0,
            2.0,
            0.25,
            [0.10, 0.46, 0.76, 0.92],
            [0.18, 0.24, 0.62, 0.92],
            [0.42, 0.86, 1.00, 0.80],
            [0.34, 0.48, 0.92, 0.45],
        );
        self.atlas.push_text_centered(&mut self.text_bg, 22.0, 9.0, 146.0, 28.0, 15.0, text_hi, "MAKEPADOS");
        self.atlas.push_text(
            &mut self.text_bg,
            184.0,
            13.0,
            16.0,
            text_hi,
            "Apple M4 (t8132)  |  Apple9 G16G Native Shader Studio",
        );
        let status_pill = Rect::new(762.0, 9.0, 488.0, 28.0);
        push_card(
            &mut self.cards_bg,
            status_pill,
            14.0,
            1.0,
            0.0,
            0.0,
            [0.08, 0.12, 0.20, 0.90],
            [0.06, 0.09, 0.15, 0.90],
            [0.22, 0.50, 0.72, 0.55],
            [0.12, 0.24, 0.38, 0.40],
        );
        self.atlas.push_text_centered(
            &mut self.text_bg,
            status_pill.x,
            status_pill.y,
            status_pill.w,
            status_pill.h,
            14.0,
            cyan,
            "10 Splash Shaders  *  IBMPlexSans SDF  *  60 FPS Swapchain",
        );
        let up_str = format!("UPTIME {}m {:02}s   |   {}x{} HDMI", uptime_s / 60, uptime_s % 60, fb_w, fb_h);
        self.atlas.push_text(&mut self.text_bg, fw - 446.0, 14.0, 14.0, text_mid, &up_str);
        // Switch OS button
        let sw_hov = if lay.switch_btn.contains(mx, my) { 1.0 } else { 0.0 };
        let sw_dn = if sw_hov > 0.5 && self.mouse_down { 1.0 } else { 0.0 };
        push_button(
            &mut self.buttons,
            lay.switch_btn,
            10.0,
            sw_hov,
            sw_dn,
            0.0,
            [0.74, 0.18, 0.28, 1.0],
            [0.48, 0.10, 0.18, 1.0],
            [1.00, 0.48, 0.56, 1.0],
        );
        self.atlas.push_text_centered(
            &mut self.text_bg,
            lay.switch_btn.x,
            lay.switch_btn.y,
            lay.switch_btn.w,
            lay.switch_btn.h,
            14.0,
            text_hi,
            "Switch OS",
        );

        // ── 2. Window 1: Makepad Shader Studio ──────────────────────────────────────────────
        push_card(
            &mut self.cards_bg,
            lay.win1,
            16.0,
            1.4,
            18.0,
            0.52,
            [0.082, 0.110, 0.175, 0.94],
            [0.052, 0.070, 0.118, 0.96],
            [0.42, 0.62, 0.88, 0.55],
            [0.14, 0.20, 0.34, 0.35],
        );
        // Window 1 traffic-light SDF dots
        let dots = [
            ([0.96, 0.36, 0.34, 1.0], [0.76, 0.20, 0.20, 1.0]),
            ([0.98, 0.74, 0.22, 1.0], [0.78, 0.52, 0.10, 1.0]),
            ([0.24, 0.84, 0.44, 1.0], [0.14, 0.62, 0.28, 1.0]),
        ];
        for (i, &(ct, cb)) in dots.iter().enumerate() {
            let dr = Rect::new(lay.win1.x + 22.0 + i as f32 * 22.0, lay.win1.y + 18.0, 13.0, 13.0);
            push_button(&mut self.buttons, dr, 6.5, 0.0, 0.0, 0.0, ct, cb, ct);
        }
        self.atlas.push_text(
            &mut self.text_bg,
            lay.win1.x + 98.0,
            lay.win1.y + 15.0,
            18.0,
            text_hi,
            "Makepad Shader Studio",
        );
        self.atlas.push_text(
            &mut self.text_bg,
            lay.win1.x + 312.0,
            lay.win1.y + 17.0,
            14.0,
            text_dim,
            "ShaderIR -> Apple9 ISA Live Pipeline",
        );
        // Window 1 header badge
        let w1_badge = Rect::new(lay.win1.x + lay.win1.w - 196.0, lay.win1.y + 12.0, 172.0, 26.0);
        push_card(
            &mut self.cards_bg,
            w1_badge,
            13.0,
            1.0,
            0.0,
            0.0,
            [0.08, 0.24, 0.34, 0.90],
            [0.05, 0.14, 0.24, 0.90],
            [0.22, 0.84, 1.00, 0.70],
            [0.12, 0.44, 0.64, 0.45],
        );
        self.atlas.push_text_centered(
            &mut self.text_bg,
            w1_badge.x,
            w1_badge.y,
            w1_badge.w,
            w1_badge.h,
            13.0,
            cyan,
            "LIVE GPU PLASMA",
        );

        // Live DrawPlasma viewport instance (`rect_pos(2), rect_size(2), palette(4)`)
        let freq_scale = 0.65 + live_knobs[0] * 1.60;
        let plasma_speed = 0.35 + (self.sliders[0] * 0.65 + live_knobs[1] * 0.35) * 2.20;
        let glow_gain = 0.25 + live_knobs[2] * 1.45;
        let hue_shift = live_knobs[3] * core::f32::consts::TAU;
        let scanlines = if self.toggles[0] { 1.0 } else { 0.0 };
        self.plasma_inst.extend_from_slice(&[
            lay.plasma.x,
            lay.plasma.y,
            lay.plasma.w,
            lay.plasma.h,
            hue_shift,
            freq_scale,
            glow_gain,
            scanlines,
        ]);

        // Preset buttons
        for (i, r) in lay.preset_btns.iter().enumerate() {
            let active = if self.preset == i { 1.0 } else { 0.0 };
            let hov = if r.contains(mx, my) { 1.0 } else { 0.0 };
            let dn = if hov > 0.5 && self.mouse_down { 1.0 } else { 0.0 };
            let (ct, cb, bdr) = if self.preset == i {
                ([0.14, 0.38, 0.64, 1.0], [0.09, 0.22, 0.42, 1.0], [0.38, 0.88, 1.00, 1.0])
            } else {
                ([0.13, 0.17, 0.26, 1.0], [0.08, 0.11, 0.18, 1.0], [0.30, 0.40, 0.58, 1.0])
            };
            push_button(&mut self.buttons, *r, 10.0, hov, dn, active, ct, cb, bdr);
            self.atlas.push_text_centered(
                &mut self.text_bg,
                r.x,
                r.y,
                r.w,
                r.h,
                15.0,
                if self.preset == i { text_hi } else { text_mid },
                PRESETS[i].name,
            );
        }

        // Studio Rotary Knobs inner card
        push_card(
            &mut self.cards_bg,
            lay.knobs_card,
            12.0,
            1.0,
            3.0,
            0.25,
            [0.052, 0.072, 0.120, 0.94],
            [0.038, 0.052, 0.090, 0.96],
            [0.24, 0.34, 0.52, 0.45],
            [0.10, 0.15, 0.26, 0.35],
        );
        self.atlas.push_text(
            &mut self.text_bg,
            lay.knobs_card.x + 18.0,
            lay.knobs_card.y + 10.0,
            13.0,
            text_dim,
            "STUDIO ROTARY CONTROLS   *   REAL-TIME GPU SHADER UNIFORMS",
        );
        for (i, r) in lay.knobs.iter().enumerate() {
            let hov = if r.contains(mx, my) { 1.0 } else { 0.0 };
            push_rotary(&mut self.rotaries, *r, live_knobs[i], hov, 6.5, 1.15, KNOB_ACCENTS[i]);
            let val_txt = match i {
                0 => format!("{:.2}x", freq_scale),
                1 => format!("{:.2}x", 0.4 + live_knobs[1] * 2.0),
                2 => format!("{:.0}%", live_knobs[2] * 100.0),
                _ => format!("{:.0} deg", live_knobs[3] * 360.0),
            };
            self.atlas.push_text_centered(
                &mut self.text_bg,
                r.x - 40.0,
                r.y + r.h + 4.0,
                r.w + 80.0,
                18.0,
                13.0,
                text_mid,
                KNOB_LABELS[i],
            );
            self.atlas.push_text_centered(
                &mut self.text_bg,
                r.x - 40.0,
                r.y + r.h + 22.0,
                r.w + 80.0,
                18.0,
                14.0,
                KNOB_ACCENTS[i],
                &val_txt,
            );
        }

        // Sliders inner card
        push_card(
            &mut self.cards_bg,
            lay.sliders_card,
            12.0,
            1.0,
            3.0,
            0.25,
            [0.052, 0.072, 0.120, 0.94],
            [0.038, 0.052, 0.090, 0.96],
            [0.24, 0.34, 0.52, 0.45],
            [0.10, 0.15, 0.26, 0.35],
        );
        self.atlas.push_text(
            &mut self.text_bg,
            lay.sliders_card.x + 18.0,
            lay.sliders_card.y + 12.0,
            13.0,
            text_dim,
            "SIGNAL & MIXER SLIDERS",
        );
        for (i, r) in lay.sliders.iter().enumerate() {
            let hov = if r.contains(mx, my) { 1.0 } else { 0.0 };
            push_slider(
                &mut self.sliders_inst,
                *r,
                self.sliders[i],
                hov,
                8.0,
                9.0,
                SLIDER_ACCENTS[i].0,
                SLIDER_ACCENTS[i].1,
            );
            self.atlas.push_text(
                &mut self.text_bg,
                lay.sliders_card.x + 18.0,
                r.y + 5.0,
                15.0,
                text_mid,
                SLIDER_LABELS[i],
            );
            let pct = format!("{:3.0}%", self.sliders[i] * 100.0);
            self.atlas.push_text(
                &mut self.text_bg,
                r.x + r.w + 14.0,
                r.y + 5.0,
                15.0,
                SLIDER_ACCENTS[i].1,
                &pct,
            );
        }

        // Toggles inner card
        push_card(
            &mut self.cards_bg,
            lay.toggles_card,
            12.0,
            1.0,
            3.0,
            0.25,
            [0.052, 0.072, 0.120, 0.94],
            [0.038, 0.052, 0.090, 0.96],
            [0.24, 0.34, 0.52, 0.45],
            [0.10, 0.15, 0.26, 0.35],
        );
        self.atlas.push_text(
            &mut self.text_bg,
            lay.toggles_card.x + 18.0,
            lay.toggles_card.y + 12.0,
            13.0,
            text_dim,
            "SHADER MODES",
        );
        let tog_accents = [cyan, violet];
        for (i, r) in lay.toggles.iter().enumerate() {
            let hov = if r.contains(mx, my) { 1.0 } else { 0.0 };
            push_toggle(&mut self.toggles_inst, *r, self.toggles[i], hov, tog_accents[i]);
            self.atlas.push_text(
                &mut self.text_bg,
                lay.toggles_card.x + 18.0,
                r.y - 2.0,
                15.0,
                text_hi,
                TOGGLE_LABELS[i].0,
            );
            self.atlas.push_text(
                &mut self.text_bg,
                lay.toggles_card.x + 18.0,
                r.y + 17.0,
                13.0,
                text_dim,
                TOGGLE_LABELS[i].1,
            );
        }

        // ── 3. Window 2: Apple M4 G16G Silicon Telemetry ────────────────────────────────────
        push_card(
            &mut self.cards_bg,
            lay.win2,
            16.0,
            1.4,
            18.0,
            0.52,
            [0.082, 0.110, 0.175, 0.94],
            [0.052, 0.070, 0.118, 0.96],
            [0.42, 0.62, 0.88, 0.55],
            [0.14, 0.20, 0.34, 0.35],
        );
        for (i, &(ct, cb)) in dots.iter().enumerate() {
            let dr = Rect::new(lay.win2.x + 22.0 + i as f32 * 22.0, lay.win2.y + 18.0, 13.0, 13.0);
            push_button(&mut self.buttons, dr, 6.5, 0.0, 0.0, 0.0, ct, cb, ct);
        }
        self.atlas.push_text(
            &mut self.text_bg,
            lay.win2.x + 98.0,
            lay.win2.y + 15.0,
            18.0,
            text_hi,
            "Apple M4 Silicon Telemetry",
        );

        // Live GPU Dual-Trace Oscilloscope & 24-Bar Harmonic Spectrum (`rect_pos(2), rect_size(2), style(4)`)
        self.scope_inst.extend_from_slice(&[
            lay.scope.x,
            lay.scope.y,
            lay.scope.w,
            lay.scope.h,
            12.0,
            8.0 + live_knobs[0] * 14.0,
            0.65 + self.sliders[1] * 0.65,
            0.0,
        ]);

        // 4 Live Hardware Telemetry Metric Cards
        let gpu_us_str = if self.last_gpu_us == 0 {
            format!("ACTIVE")
        } else {
            format!("{} us", self.last_gpu_us)
        };
        let gpu_sub = if self.burst_min_us > 0 {
            let fps_1080 = 1_000_000 / self.burst_min_us.max(1);
            format!("peak {} us ({fps_1080} FPS @1080p) * cpu {} us", self.burst_min_us, self.last_cpu_us)
        } else {
            format!("10 pipelines * cpu {} us * {} faults", self.last_cpu_us, live.fault_count())
        };
        let fps_str = format!("{} FPS", self.fps_est);
        let fps_sub = if self.burst_min_us > 0 {
            let fps_4k = (1_000_000 / self.burst_min_us.max(1)) / 4;
            format!("VSync locked * ~{fps_4k} Hz @4K headroom")
        } else {
            format!("flips {}  *  frames {}", self.flips.1, self.frames_rendered)
        };
        let temp_str = match self.telem.temp_milli_c {
            Some(m) => format!("{}.{} C", m / 1000, (m % 1000).abs() / 100),
            None => format!("SMC LIVE"),
        };
        let fan_sub = match self.telem.fan_rpm {
            Some(rpm) => format!("Fan {} rpm  *  {} M4 cores", rpm, self.telem.cpu_cores.max(1)),
            None => format!("{} M4 cores online", self.telem.cpu_cores.max(1)),
        };
        let ram_str = format!(
            "{:.1} / {:.1} GiB",
            self.telem.ram_free_mib as f32 / 1024.0,
            self.telem.ram_total_mib.max(1024) as f32 / 1024.0
        );
        let hid_sub = format!("USB-C hosts={}  *  HID={}", self.telem.usb_hid_ports, self.hid_events_total);

        let cards_meta: [(&str, &str, &str, [f32; 4]); 4] = [
            ("APPLE9 GPU PASS", &gpu_us_str, &gpu_sub, cyan),
            ("HDMI SWAPCHAIN", &fps_str, &fps_sub, emerald),
            ("M4 SILICON TEMP", &temp_str, &fan_sub, amber),
            ("FREE RAM & INPUT", &ram_str, &hid_sub, violet),
        ];
        for (i, r) in lay.metrics.iter().enumerate() {
            let (title, hero, sub, col) = cards_meta[i];
            push_card(
                &mut self.cards_bg,
                *r,
                12.0,
                1.0,
                3.0,
                0.28,
                [0.056, 0.080, 0.132, 0.95],
                [0.040, 0.056, 0.098, 0.96],
                [col[0] * 0.45, col[1] * 0.45, col[2] * 0.45, 0.55],
                [0.12, 0.18, 0.30, 0.35],
            );
            self.atlas.push_text(&mut self.text_bg, r.x + 18.0, r.y + 14.0, 13.0, text_dim, title);
            self.atlas.push_text(&mut self.text_bg, r.x + 18.0, r.y + 42.0, 30.0, col, hero);
            self.atlas.push_text(&mut self.text_bg, r.x + 18.0, r.y + 88.0, 14.0, text_mid, sub);
        }

        // ── 4. Bottom Floating Glass Dock ───────────────────────────────────────────────────
        push_card(
            &mut self.cards_bg,
            lay.dock,
            20.0,
            1.3,
            14.0,
            0.48,
            [0.095, 0.125, 0.205, 0.86],
            [0.055, 0.075, 0.135, 0.90],
            [0.52, 0.72, 0.96, 0.58],
            [0.18, 0.26, 0.44, 0.35],
        );
        for (i, r) in lay.dock_btns.iter().enumerate() {
            let (label, ct, cb) = DOCK_ITEMS[i];
            let hov = if r.contains(mx, my) { 1.0 } else { 0.0 };
            let dn = if hov > 0.5 && self.mouse_down { 1.0 } else { 0.0 };
            let active = if self.dock_active == i { 1.0 } else { 0.0 };
            push_button(
                &mut self.buttons,
                *r,
                12.0,
                hov,
                dn,
                active,
                ct,
                cb,
                [ct[0] + 0.25, ct[1] + 0.25, ct[2] + 0.25, 1.0],
            );
            self.atlas.push_text_centered(&mut self.text_bg, r.x, r.y, r.w, r.h, 15.0, text_hi, label);
        }

        // ── 5. Floating Translucent Glass Inspector (Layered ABOVE Window 2 via Tilebuffer Alpha!) ─
        push_card(
            &mut self.cards_fg,
            lay.inspector,
            16.0,
            1.5,
            22.0,
            0.58,
            [0.135, 0.095, 0.235, 0.80],
            [0.068, 0.092, 0.168, 0.82],
            [0.64, 0.56, 1.00, 0.72],
            [0.24, 0.68, 0.92, 0.45],
        );
        self.atlas.push_text(
            &mut self.text_fg,
            lay.inspector.x + 22.0,
            lay.inspector.y + 15.0,
            17.0,
            text_hi,
            "Apple9 Hardware Glass Inspector  (Alpha 0.80)",
        );
        let insp_lines: [(&str, &str, [f32; 4]); 5] = [
            ("HAL Backend", "makepad_hal::backend_id::AGX (dialect::AGX = 9)", cyan),
            ("ISA Compiler", "makepad-script -> ShaderIR -> Apple9 G16G ISA", emerald),
            ("Typography", "IBMPlexSans-Text.ttf 512x512 Analytical SDF", text_hi),
            ("Compositing", "Single-pass TA+3D + On-chip Tilebuffer Premul", violet),
            ("Interaction", "Drag knobs/sliders/glass, click presets or Switch OS", amber),
        ];
        for (i, &(k, v, vc)) in insp_lines.iter().enumerate() {
            let ly = lay.inspector.y + 62.0 + i as f32 * 39.0;
            self.atlas.push_text(&mut self.text_fg, lay.inspector.x + 22.0, ly, 14.0, text_dim, k);
            self.atlas.push_text(&mut self.text_fg, lay.inspector.x + 148.0, ly, 14.0, vc, v);
        }

        // ── 6. SDF Vector Arrow Cursor ──────────────────────────────────────────────────────
        self.cursor_inst.extend_from_slice(&[mx - 2.0, my - 2.0, 28.0, 32.0]);

        // ── 7. Pack All 12 Batched HAL Draws into ONE Single-Pass Apple9 TA+3D Frame ────────
        let quad_geom: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let geom_bytes = bytes_of_f32s(&quad_geom);
        let indices: [u16; 6] = [0, 1, 2, 2, 1, 3];

        let screen_unif: [f32; 2] = [fw, fh];
        let screen_bytes = bytes_of_f32s(&screen_unif);
        let backdrop_unif: [f32; 4] = [fw, fh, t_sec, 0.14 + self.sliders[2] * 0.45];
        let backdrop_bytes = bytes_of_f32s(&backdrop_unif);
        let plasma_unif: [f32; 4] = [fw, fh, t_sec, plasma_speed];
        let plasma_bytes = bytes_of_f32s(&plasma_unif);
        let scope_unif: [f32; 4] = [fw, fh, t_sec, 0.55 + self.sliders[1] * 0.80];
        let scope_bytes = bytes_of_f32s(&scope_unif);
        // `SPLASH_TEXT` has `uni_w = 5` (`params: vec4f` + 1 implicit word); `1.5` scales AA width
        // for `SDF_SPREAD = 4.0` (1.5x steeper SDF gradient than 6.0 -> +50% 8-bit SDF precision).
        let text_unif: [f32; 5] = [fw, fh, 1.5, 0.0, 0.0];
        let text_bytes = bytes_of_f32s(&text_unif);

        let atlas_tex = Texture2dDesc::new(
            WM_FONT_ATLAS_VA,
            ATLAS_WIDTH,
            ATLAS_HEIGHT,
            PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: ATLAS_STRIDE },
            ATLAS_BYTES as u64,
        )
        .map_err(|_| FwError::InvalidState)?;
        let linear_samp = SamplerDesc {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            ..SamplerDesc::default()
        };

        let mut draws: Vec<Apple9HalDraw<'_>> = Vec::with_capacity(12);
        fn push_draw<'a>(
            draws: &mut Vec<Apple9HalDraw<'a>>,
            shader: &'a apple_agx::Apple9CompiledShader,
            geom: &'a [u8],
            indices: &'a [u16],
            inst: &'a [f32],
            stride_w: usize,
            unif: &'a [u8],
            textures: &'a [Texture2dDesc],
            samplers: &'a [SamplerDesc],
        ) {
            let count = if stride_w == 0 { 1 } else { inst.len() / stride_w };
            if count == 0 {
                return;
            }
            draws.push(Apple9HalDraw {
                shader,
                geometry: geom,
                instances: bytes_of_f32s(inst),
                uniforms: unif,
                textures,
                samplers,
                indices_u16: Some(indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: count as u32,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: None,
                scissor_rect: None,
            });
        }

        let tex_slice = core::slice::from_ref(&atlas_tex);
        let samp_slice = core::slice::from_ref(&linear_samp);
        push_draw(&mut draws, &SPLASH_BACKDROP, geom_bytes, &indices, &[], 0, backdrop_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_CARD, geom_bytes, &indices, &self.cards_bg, 24, screen_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_PLASMA, geom_bytes, &indices, &self.plasma_inst, 8, plasma_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_SCOPE, geom_bytes, &indices, &self.scope_inst, 8, scope_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_BUTTON, geom_bytes, &indices, &self.buttons, 20, screen_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_ROTARY, geom_bytes, &indices, &self.rotaries, 12, screen_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_SLIDER, geom_bytes, &indices, &self.sliders_inst, 16, screen_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_TOGGLE, geom_bytes, &indices, &self.toggles_inst, 12, screen_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_TEXT, geom_bytes, &indices, &self.text_bg, 12, text_bytes, tex_slice, samp_slice);
        push_draw(&mut draws, &SPLASH_CARD, geom_bytes, &indices, &self.cards_fg, 24, screen_bytes, &[], &[]);
        push_draw(&mut draws, &SPLASH_TEXT, geom_bytes, &indices, &self.text_fg, 12, text_bytes, tex_slice, samp_slice);
        push_draw(&mut draws, &SPLASH_CURSOR, geom_bytes, &indices, &self.cursor_inst, 4, screen_bytes, &[], &[]);

        let target = LinearSurfaceTarget::new(fb_va, fb_w, fb_h, fb_stride, PixelFormat::B8G8R8A8Unorm)
            .map_err(|_| FwError::InvalidState)?;
        let scene = build_apple9_hal_draw_pass(
            &target,
            [0.03, 0.04, 0.07, 1.0],
            &draws,
            COMMANDS_VA,
            EXEC_VA,
        )
        .map_err(|_| FwError::InvalidState)?;
        let rp = RenderPass::from_apple9_wm_scene(&scene);
        let cpu_us = (timer::monotonic_ns().saturating_sub(cpu_t0)) / 1000;
        let us = live.render_pass_raw(&rp, &scene.bytes, 0, 0)?;

        self.frames_rendered += 1;
        self.last_cpu_us = cpu_us;
        self.last_gpu_us = us;
        self.fps_window_frames += 1;
        let dt_ns = self.now_ns.saturating_sub(self.fps_window_ns);
        if dt_ns >= 1_000_000_000 {
            self.fps_est = ((u64::from(self.fps_window_frames) * 1_000_000_000 + dt_ns / 2) / dt_ns) as u32;
            self.fps_window_ns = self.now_ns;
            self.fps_window_frames = 0;
        }

        if !self.g5_verified {
            self.g5_verified = true;
            let glyphs_total = (self.text_bg.len() + self.text_fg.len()) / 12;
            self.verify_frame1_splash_ui(
                fb_pa,
                fb_w,
                fb_h,
                fb_stride,
                slot,
                us,
                cpu_us,
                scene.draw_count,
                glyphs_total,
                scene.bytes.len(),
                live.fault_count(),
                &lay,
            );
            // Run a 32-frame back-to-back sustained GPU burst into the offscreen backbuffer so
            // Apple9 DVFS ramps out of idle P1 and reports true unlocked 1080p / 4K-equiv FPS!
            const BURST: u32 = 32;
            let mut sum_us = 0u64;
            let mut min_us = u64::MAX;
            let mut last_us = us;
            for _ in 0..BURST {
                let bu = live.render_pass_raw(&rp, &scene.bytes, 0, 0)?;
                sum_us += bu;
                if bu < min_us {
                    min_us = bu;
                }
                last_us = bu;
            }
            let avg_us = sum_us / u64::from(BURST);
            self.burst_min_us = min_us;
            self.burst_avg_us = avg_us;
            let fps_1080 = 1_000_000 / min_us.max(1);
            let fps_4k = fps_1080 / 4;
            wlog!(
                "[wm-agx] G5-SPLASH-UI burst ({BURST}x back-to-back 1080p): min={min_us} us avg={avg_us} us tail={last_us} us cpu_prep={cpu_us} us -> {fps_1080} FPS @1080p (~{fps_4k} Hz @4K) power={:x?}",
                live.power_words()
            );
        }
        Ok(us)
    }

    /// Quantitative `Gate G5-SPLASH-UI` pixel verification on Frame #1 across all 10 Splash shaders,
    /// `IBMPlexSans` analytical SDF typography, and Apple9 hardware tilebuffer alpha blending.
    #[allow(clippy::too_many_arguments)]
    fn verify_frame1_splash_ui(
        &self,
        fb_pa: u64,
        w: u32,
        h: u32,
        stride: u32,
        slot: usize,
        gpu_us: u64,
        cpu_us: u64,
        draws: u32,
        glyphs: usize,
        payload_bytes: usize,
        faults: u32,
        lay: &StudioLayout,
    ) {
        let va = phys_to_virt(fb_pa);
        let bytes = stride as usize * h as usize;
        apple_hw::dma_sync(va, bytes);
        // SAFETY: `va` covers the retired GPU render target mapped write-back in direct map.
        let data = unsafe { core::slice::from_raw_parts(va as *const u8, bytes) };
        let px = |x: f32, y: f32| -> [u8; 3] {
            let ux = (x as i32).clamp(0, w as i32 - 1) as usize;
            let uy = (y as i32).clamp(0, h as i32 - 1) as usize;
            let at = uy * stride as usize + ux * 4;
            // BGRA8888 -> [R, G, B]
            [data[at + 2], data[at + 1], data[at]]
        };
        let crc = crc32_ieee(data);

        // 1. Backdrop aurora pixel (gap between windows)
        let bg = px(lay.win1.x + lay.win1.w + 11.0, 220.0);
        let bg_ok = bg[2] > bg[0] && bg[2] >= 18 && bg[2] <= 120;

        // 2. Window 1 dark slate card interior
        let card = px(lay.win1.x + 8.0, lay.win1.y + 200.0);
        let card_ok = card[0] >= 10 && card[0] <= 40 && card[2] >= 25 && card[2] <= 70;

        // 3. Window 1 top specular bevel rim brighter than interior
        let bevel = px(lay.win1.x + 260.0, lay.win1.y + 0.5);
        let bevel_ok = bevel[2] > card[2] + 15;

        // 4. SPLASH_PLASMA vibrancy & spatial variation across multiple points
        let p0 = px(lay.plasma.x + 120.0, lay.plasma.y + 90.0);
        let p1 = px(lay.plasma.x + 480.0, lay.plasma.y + 180.0);
        let p2 = px(lay.plasma.x + 820.0, lay.plasma.y + 270.0);
        let plasma_diff = p0[0].abs_diff(p1[0]) as u32
            + p0[1].abs_diff(p1[1]) as u32
            + p0[2].abs_diff(p1[2]) as u32
            + p1[0].abs_diff(p2[0]) as u32
            + p1[2].abs_diff(p2[2]) as u32;
        let plasma_ok = plasma_diff >= 40 && (p0[2] > 20 || p1[2] > 20 || p2[2] > 20);

        // 5. SPLASH_SCOPE glowing trace + dark instrument background
        let mut scope_bright = 0u32;
        let mut scope_dark = 0u32;
        let sx0 = (lay.scope.x + 20.0) as i32;
        let sx1 = (lay.scope.x + lay.scope.w - 20.0) as i32;
        let sy0 = (lay.scope.y + 20.0) as i32;
        let sy1 = (lay.scope.y + lay.scope.h - 20.0) as i32;
        for sy in (sy0..sy1).step_by(3) {
            for sx in (sx0..sx1).step_by(8) {
                let c = px(sx as f32, sy as f32);
                if c[1] > 160 || c[2] > 180 || c[0] > 160 {
                    scope_bright += 1;
                } else if c[0] < 35 && c[1] < 45 {
                    scope_dark += 1;
                }
            }
        }
        let scope_ok = scope_bright >= 40 && scope_dark >= 200;

        // 6. SPLASH_BUTTON active cyan preset button
        let btn0 = px(lay.preset_btns[0].x + 12.0, lay.preset_btns[0].y + 20.0);
        let btn_ok = btn0[2] > btn0[0] + 40 && btn0[2] >= 100;

        // 7. SPLASH_ROTARY glowing cyan arc + dark metallic dial body inside Knob 0
        let k0 = lay.knobs[0];
        let k_ctr = px(k0.x + k0.w * 0.5, k0.y + k0.h * 0.5);
        let mut k_arc_bright = 0u32;
        for dy in -46i32..=46 {
            for dx in -46i32..=46 {
                let c = px(k0.x + k0.w * 0.5 + dx as f32, k0.y + k0.h * 0.5 + dy as f32);
                if c[2] > 180 && c[1] > 150 {
                    k_arc_bright += 1;
                }
            }
        }
        let rotary_ok = k_ctr[0] < 95 && k_arc_bright >= 80;

        // 8. SPLASH_SLIDER glowing bar fill + white circular thumb
        let s0 = lay.sliders[0];
        let s_bar = px(s0.x + 48.0, s0.y + s0.h * 0.5);
        let slider_ok = s_bar[2] > 140 && s_bar[1] > 100;

        // 9. SPLASH_TOGGLE active ON pill + white thumb
        let t0 = lay.toggles[0];
        let t_on = px(t0.x + 14.0, t0.y + t0.h * 0.5);
        let t_thumb = px(t0.x + t0.w - 15.0, t0.y + t0.h * 0.5);
        let toggle_ok = t_on[2] > 150 && t_thumb[0] > 180 && t_thumb[1] > 180 && t_thumb[2] > 180;

        // 10. Floating translucent glass Inspector alpha blend over Window 2
        let flt_over_w2 = px(lay.inspector.x + 120.0, lay.inspector.y + 10.0);
        let flt_over_bg = px(lay.inspector.x + 120.0, lay.inspector.y + lay.inspector.h - 14.0);
        let float_ok = flt_over_w2[2] > 35 && flt_over_bg[2] > 30 && flt_over_w2[0] >= 18;

        // 11. SPLASH_TEXT real IBMPlexSans analytical SDF glyph strokes inside Metric 0 hero text!
        let m0 = lay.metrics[0];
        let mut text_bright = 0u32;
        let mut text_bg_dark = 0u32;
        for ty in (m0.y as i32 + 40)..(m0.y as i32 + 76) {
            for tx in (m0.x as i32 + 16)..(m0.x as i32 + 180) {
                let c = px(tx as f32, ty as f32);
                if c[1] > 150 && c[2] > 180 {
                    text_bright += 1;
                } else if c[0] < 35 && c[1] < 45 && c[2] < 65 {
                    text_bg_dark += 1;
                }
            }
        }
        let text_ok = text_bright >= 120 && text_bg_dark >= 500;

        // 12. SPLASH_CURSOR white SDF vector arrow fill
        let cur_fill = px(self.cursor[0] + 4.0, self.cursor[1] + 9.0);
        let cursor_ok = cur_fill[0] > 200 && cur_fill[1] > 200 && cur_fill[2] > 200;

        let checks = [
            ("backdrop_aurora", bg_ok),
            ("card_interior", card_ok),
            ("card_bevel", bevel_ok),
            ("plasma_shader", plasma_ok),
            ("scope_shader", scope_ok),
            ("button_shader", btn_ok),
            ("rotary_atan2", rotary_ok),
            ("slider_glow", slider_ok),
            ("toggle_pill", toggle_ok),
            ("floating_glass", float_ok),
            ("sdf_text_ibm_plex", text_ok),
            ("cursor_sdf", cursor_ok),
        ];
        let passed = checks.iter().filter(|c| c.1).count();
        for (name, ok) in checks {
            if !ok {
                wlog!("[wm-agx] G5 check FAIL {name}");
            }
        }
        let verdict = if passed == checks.len() && faults == 0 { "PASS" } else { "FAIL" };
        wlog!(
            "[wm-agx] G5-SPLASH-UI {verdict} frame=1 (gpu={gpu_us} us cpu={cpu_us} us, draws={draws} glyphs={glyphs} payload={}KiB slot={slot}): checks={passed}/{} crc32={crc:#010x} bg={bg:?} plasma={p0:?}/{p1:?} scope={scope_bright}/{scope_dark} rotary={k_arc_bright} text={text_bright}/{text_bg_dark} cursor={cur_fill:?} faults={faults}",
            payload_bytes / 1024,
            checks.len(),
        );
    }

    pub(super) fn maybe_report_swapchain(&mut self, flips: (u64, u64), faults: u32) {
        if !self.swapchain_reported && flips.1 >= 4 {
            self.swapchain_reported = true;
            let verdict = if faults == 0 && apple_hw::seam_faults() == 0 && !apple_hw::serror_pending() {
                "PASS"
            } else {
                "FAIL"
            };
            wlog!(
                "[wm-agx] G5-SPLASH-UI swapchain {verdict}: frames={} flips_sub={} flips_done={} last_gpu_us={} last_cpu_us={} burst_min_us={} burst_avg_us={} faults={faults} seam_faults={} serror={}",
                self.frames_rendered,
                flips.0,
                flips.1,
                self.last_gpu_us,
                self.last_cpu_us,
                self.burst_min_us,
                self.burst_avg_us,
                apple_hw::seam_faults(),
                apple_hw::serror_pending()
            );
        }
        if !self.soak_reported && self.frames_rendered >= 600 {
            self.soak_reported = true;
            let verdict = if faults == 0 && apple_hw::seam_faults() == 0 && !apple_hw::serror_pending() {
                "PASS"
            } else {
                "FAIL"
            };
            wlog!(
                "[wm-agx] G5-SPLASH-UI soak-600 {verdict}: frames={} fps={} flips_done={} last_gpu_us={} last_cpu_us={} faults={faults} seam_faults={} serror={}",
                self.frames_rendered,
                self.fps_est,
                flips.1,
                self.last_gpu_us,
                self.last_cpu_us,
                apple_hw::seam_faults(),
                apple_hw::serror_pending()
            );
        }
    }

    pub(super) fn raw_input_buf(&mut self) -> &mut Vec<VirtioInputEvent> {
        self.raw_input.clear();
        &mut self.raw_input
    }
}

/// Convenience helper for `apple_gpu.rs` to pull queued HID events from `Bringup` without extra allocs.
pub(super) fn drain_and_ingest(wm: &mut WmRuntime, bringup: &mut super::apple_bringup::Bringup) -> bool {
    let mut events = core::mem::take(wm.raw_input_buf());
    bringup.drain_input_events(&mut events);
    let restart = wm.ingest_input(&events);
    *wm.raw_input_buf() = events;
    restart
}
