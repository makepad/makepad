#![forbid(unsafe_code)]
//! Display (2D monitor arrangement + 15s auto-revert banner + mode/DPI/brightness)
//! and Audio (HDA / HDMI / USB UAC output & input picker + sliders) tabs.

use makepad_shell_kit::ui::{cut_top, inset, rect, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, darker, rgb, CtrlState, ShellTokens};
use makepad_widgets::*;

use super::backend::SettingsCommand;
use super::model::{
    normalize_monitor_layout, snap_monitor_position, AudioDirection, AudioEndpoint,
    AudioSettingsState, DisplaySettingsState, MonitorState, DISPLAY_SNAP_THRESHOLD_PX,
    DPI_SCALE_STEPS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayAudioHit {
    MonitorBox(usize),
    ModeChip(usize),
    DpiChip(u16),
    BrightnessSlider,
    MakePrimary,
    KeepLayout,
    RevertLayout,
    AudioDefault(AudioDirection, usize),
    AudioMute(AudioDirection, usize),
    AudioVolume(AudioDirection, usize),
}

#[derive(Clone, Copy, Debug)]
struct CanvasTransform {
    canvas: Rect,
    scale: f64,
    min_x: f64,
    min_y: f64,
    offset_x: f64,
    offset_y: f64,
}

impl CanvasTransform {
    fn for_monitors(canvas: Rect, monitors: &[MonitorState]) -> Self {
        let mut min_x = f64::MAX;
        let mut min_y = f64::MAX;
        let mut max_x = f64::MIN;
        let mut max_y = f64::MIN;
        for m in monitors {
            if !m.enabled {
                continue;
            }
            let x0 = m.logical_x as f64;
            let y0 = m.logical_y as f64;
            let x1 = x0 + m.logical_width() as f64;
            let y1 = y0 + m.logical_height() as f64;
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
        }
        if min_x == f64::MAX {
            min_x = 0.0;
            min_y = 0.0;
            max_x = 1920.0;
            max_y = 1080.0;
        }
        let span_w = (max_x - min_x).max(640.0);
        let span_h = (max_y - min_y).max(360.0);
        let inner = inset(canvas, 14.0);
        let scale = (inner.size.x / span_w).min(inner.size.y / span_h).min(0.18);
        let used_w = span_w * scale;
        let used_h = span_h * scale;
        let offset_x = inner.pos.x + (inner.size.x - used_w) * 0.5;
        let offset_y = inner.pos.y + (inner.size.y - used_h) * 0.5;
        Self {
            canvas,
            scale: scale.max(0.01),
            min_x,
            min_y,
            offset_x,
            offset_y,
        }
    }

    fn monitor_rect(&self, m: &MonitorState) -> Rect {
        rect(
            self.offset_x + (m.logical_x as f64 - self.min_x) * self.scale,
            self.offset_y + (m.logical_y as f64 - self.min_y) * self.scale,
            m.logical_width() as f64 * self.scale,
            m.logical_height() as f64 * self.scale,
        )
    }

    fn delta_logical(&self, dx: f64, dy: f64) -> (i32, i32) {
        ((dx / self.scale).round() as i32, (dy / self.scale).round() as i32)
    }
}

#[derive(Clone, Debug)]
struct MonitorDrag {
    index: usize,
    start_abs: Vec2d,
    orig_x: i32,
    orig_y: i32,
    preview_x: i32,
    preview_y: i32,
    moved: bool,
}

#[derive(Default)]
pub struct DisplayAudioUiState {
    pub selected_monitor: usize,
    drag_monitor: Option<MonitorDrag>,
    last_canvas: Option<CanvasTransform>,
    pub dragging_slider: Option<(DisplayAudioHit, Rect)>,
}

impl DisplayAudioUiState {
    pub fn cancel_drags(&mut self) {
        self.drag_monitor = None;
        self.dragging_slider = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_display(
        &mut self,
        cx: &mut Cx2d,
        d: &mut ShellDraw,
        tok: &ShellTokens,
        body: Rect,
        state: &DisplaySettingsState,
        now_ms: u64,
        hot: Option<DisplayAudioHit>,
        hits: &mut Vec<(DisplayAudioHit, Rect)>,
    ) {
        let fg = tok.popups.text;
        let mut rest = body;

        // 15-second Try / Keep / Revert countdown banner.
        if let Some(deadline_ms) = state.pending_revert_deadline_ms {
            let rem_secs = (deadline_ms.saturating_sub(now_ms) + 999) / 1000;
            let (banner, next) = cut_top(rest, 40.0);
            rest = cut_top(next, 8.0).1;
            let amber = rgb(0xEA, 0xB3, 0x08);
            d.bordered(
                cx,
                banner,
                alpha(amber, 0.16),
                amber,
                amber,
                0.0,
                1.0,
            );
            let inner = inset(banner, 6.0);
            let msg = format!("Keep this display layout? Reverting in {}s", rem_secs);
            let revert_w = 88.0;
            let keep_w = 104.0;
            let text_r = rect(
                inner.pos.x + 4.0,
                inner.pos.y,
                (inner.size.x - revert_w - keep_w - 18.0).max(40.0),
                inner.size.y,
            );
            d.label_elided(cx, text_r, true, tok.font.body_small, fg, HAlign::Left, &msg);

            let keep_r = rect(
                inner.pos.x + inner.size.x - revert_w - keep_w - 8.0,
                inner.pos.y,
                keep_w,
                inner.size.y,
            );
            let keep_state = if hot == Some(DisplayAudioHit::KeepLayout) {
                CtrlState::Hover
            } else {
                CtrlState::Selected
            };
            d.button(cx, keep_r, tok, keep_state, Some(Ico::Check), "Keep", tok.font.body_small, fg, true);
            hits.push((DisplayAudioHit::KeepLayout, keep_r));

            let rev_r = rect(
                inner.pos.x + inner.size.x - revert_w,
                inner.pos.y,
                revert_w,
                inner.size.y,
            );
            let rev_state = if hot == Some(DisplayAudioHit::RevertLayout) {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            d.button(cx, rev_r, tok, rev_state, Some(Ico::Close), "Revert", tok.font.body_small, fg, true);
            hits.push((DisplayAudioHit::RevertLayout, rev_r));
        }

        // Section title.
        let (hdr, next) = cut_top(rest, 20.0);
        rest = next;
        d.section_header(cx, hdr, tok, fg, "MONITOR ARRANGEMENT (DRAG TO SNAP)");

        // 2D arrangement canvas.
        let canvas_h = 152.0_f64.min((rest.size.y * 0.42).max(110.0));
        let (canvas, next) = cut_top(rest, canvas_h);
        rest = cut_top(next, 10.0).1;
        d.bordered(
            cx,
            canvas,
            alpha(fg, 0.03),
            alpha(fg, 0.16),
            alpha(fg, 0.16),
            0.0,
            1.0,
        );

        let xform = CanvasTransform::for_monitors(canvas, &state.monitors);
        self.last_canvas = Some(xform);

        if self.selected_monitor >= state.monitors.len() {
            self.selected_monitor = 0;
        }

        for (i, mon) in state.monitors.iter().enumerate() {
            if !mon.enabled {
                continue;
            }
            let mut preview = mon.clone();
            if let Some(drag) = &self.drag_monitor {
                if drag.index == i {
                    preview.logical_x = drag.preview_x;
                    preview.logical_y = drag.preview_y;
                }
            }
            let r = xform.monitor_rect(&preview);
            let selected = i == self.selected_monitor;
            let hovered = hot == Some(DisplayAudioHit::MonitorBox(i));
            let cstate = if selected {
                CtrlState::Selected
            } else if hovered {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            d.bordered(
                cx,
                r,
                tok.controls.fill(cstate),
                if selected { tok.bar.active } else { alpha(fg, 0.45) },
                if selected { tok.bar.active } else { alpha(fg, 0.45) },
                0.0,
                if selected { 2.0 } else { 1.0 },
            );
            let title = if mon.primary {
                format!("{} (Primary)", mon.id)
            } else {
                mon.id.clone()
            };
            let sub = format!("{}x{} @ {}%", mon.current_mode.width, mon.current_mode.height, mon.dpi_scale_pct);
            let top_r = rect(r.pos.x + 4.0, r.pos.y + 4.0, (r.size.x - 8.0).max(0.0), 16.0);
            let bot_r = rect(r.pos.x + 4.0, r.pos.y + 20.0, (r.size.x - 8.0).max(0.0), 14.0);
            d.label_elided(cx, top_r, true, tok.font.body_small, fg, HAlign::Center, &title);
            d.label_elided(cx, bot_r, false, tok.font.caption, darker(fg, 1.35), HAlign::Center, &sub);
            hits.push((DisplayAudioHit::MonitorBox(i), r));
        }

        // Selected monitor detail controls.
        let Some(mon) = state.monitors.get(self.selected_monitor) else {
            d.label(cx, rest, false, tok.font.body, darker(fg, 1.4), HAlign::Left, "No displays connected.");
            return;
        };

        let (mhdr, next) = cut_top(rest, 24.0);
        rest = next;
        let mon_title = format!("{} — {} ({}, {})", mon.id, mon.name, mon.logical_x, mon.logical_y);
        d.label_elided(
            cx,
            rect(mhdr.pos.x, mhdr.pos.y, (mhdr.size.x - 118.0).max(40.0), mhdr.size.y),
            true,
            tok.font.subtitle,
            fg,
            HAlign::Left,
            &mon_title,
        );
        let prim_r = rect(mhdr.pos.x + mhdr.size.x - 110.0, mhdr.pos.y, 110.0, 22.0);
        let prim_state = if mon.primary {
            CtrlState::Selected
        } else if hot == Some(DisplayAudioHit::MakePrimary) {
            CtrlState::Hover
        } else {
            CtrlState::Normal
        };
        d.button(
            cx,
            prim_r,
            tok,
            prim_state,
            None,
            if mon.primary { "Primary" } else { "Set Primary" },
            tok.font.caption,
            fg,
            true,
        );
        if !mon.primary {
            hits.push((DisplayAudioHit::MakePrimary, prim_r));
        }

        // Mode chips.
        let (mode_lbl, next) = cut_top(cut_top(rest, 6.0).1, 16.0);
        rest = next;
        d.section_header(cx, mode_lbl, tok, fg, "RESOLUTION & REFRESH");
        let (mode_row, next) = cut_top(rest, 28.0);
        rest = cut_top(next, 8.0).1;
        let mut mx = mode_row.pos.x;
        for (mi, mode) in mon.available_modes.iter().take(4).enumerate() {
            let label = mode.format_label();
            let bw = d.button_width(cx, tok, false, &label, tok.font.caption).max(118.0);
            if mx + bw > mode_row.pos.x + mode_row.size.x {
                break;
            }
            let r = rect(mx, mode_row.pos.y, bw, 24.0);
            let is_cur = *mode == mon.current_mode;
            let st = if is_cur {
                CtrlState::Selected
            } else if hot == Some(DisplayAudioHit::ModeChip(mi)) {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            d.button(cx, r, tok, st, None, &label, tok.font.caption, fg, true);
            hits.push((DisplayAudioHit::ModeChip(mi), r));
            mx += bw + 6.0;
        }

        // DPI Scale pills.
        let (dpi_lbl, next) = cut_top(rest, 16.0);
        rest = next;
        d.section_header(cx, dpi_lbl, tok, fg, "DPI SCALE");
        let (dpi_row, next) = cut_top(rest, 28.0);
        rest = cut_top(next, 8.0).1;
        let mut dx = dpi_row.pos.x;
        for &pct in &DPI_SCALE_STEPS {
            let label = format!("{}%", pct);
            let bw = 50.0;
            if dx + bw > dpi_row.pos.x + dpi_row.size.x {
                break;
            }
            let r = rect(dx, dpi_row.pos.y, bw, 24.0);
            let st = if mon.dpi_scale_pct == pct {
                CtrlState::Selected
            } else if hot == Some(DisplayAudioHit::DpiChip(pct)) {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            d.button(cx, r, tok, st, None, &label, tok.font.caption, fg, true);
            hits.push((DisplayAudioHit::DpiChip(pct), r));
            dx += bw + 5.0;
        }

        // Brightness slider.
        if rest.size.y >= 36.0 {
            let (b_lbl, next) = cut_top(rest, 16.0);
            let (b_row, _) = cut_top(next, 24.0);
            let val_txt = if mon.brightness_supported {
                format!("{}%", mon.brightness_pct)
            } else {
                "Unsupported (DDC/CI)".into()
            };
            d.section_header(cx, b_lbl, tok, fg, "BRIGHTNESS");
            d.label(cx, b_lbl, true, tok.font.caption, darker(fg, 1.3), HAlign::Right, &val_txt);
            let slider_fg = if mon.brightness_supported {
                fg
            } else {
                alpha(fg, 0.35)
            };
            d.panel_slider(
                cx,
                b_row,
                tok,
                mon.brightness_pct as f64 / 100.0,
                slider_fg,
                tok.popups.background,
                hot == Some(DisplayAudioHit::BrightnessSlider) && mon.brightness_supported,
            );
            if mon.brightness_supported {
                hits.push((DisplayAudioHit::BrightnessSlider, b_row));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_audio(
        &mut self,
        cx: &mut Cx2d,
        d: &mut ShellDraw,
        tok: &ShellTokens,
        body: Rect,
        state: &AudioSettingsState,
        hot: Option<DisplayAudioHit>,
        hits: &mut Vec<(DisplayAudioHit, Rect)>,
    ) {
        let fg = tok.popups.text;
        let mut rest = body;

        let (out_hdr, next) = cut_top(rest, 20.0);
        rest = next;
        d.section_header(cx, out_hdr, tok, fg, "AUDIO OUTPUTS (HDA / HDMI / USB UAC)");

        for (i, ep) in state.outputs.iter().enumerate() {
            if rest.size.y < 52.0 {
                break;
            }
            let (row, next) = cut_top(rest, 50.0);
            rest = cut_top(next, 6.0).1;
            draw_audio_endpoint_row(cx, d, tok, row, ep, AudioDirection::Output, i, hot, hits);
        }

        let (sep, next) = cut_top(rest, 12.0);
        rest = next;
        d.separator(cx, sep, fg, 0.14);

        let (in_hdr, next) = cut_top(rest, 20.0);
        rest = next;
        d.section_header(cx, in_hdr, tok, fg, "AUDIO INPUTS");

        for (i, ep) in state.inputs.iter().enumerate() {
            if rest.size.y < 52.0 {
                break;
            }
            let (row, next) = cut_top(rest, 50.0);
            rest = cut_top(next, 6.0).1;
            draw_audio_endpoint_row(cx, d, tok, row, ep, AudioDirection::Input, i, hot, hits);
        }
    }

    pub fn mouse_down(
        &mut self,
        hit: DisplayAudioHit,
        hit_rect: Rect,
        abs: Vec2d,
        display: &DisplaySettingsState,
        audio: &AudioSettingsState,
    ) -> Option<SettingsCommand> {
        match hit {
            DisplayAudioHit::MonitorBox(idx) => {
                self.selected_monitor = idx;
                if let Some(m) = display.monitors.get(idx) {
                    self.drag_monitor = Some(MonitorDrag {
                        index: idx,
                        start_abs: abs,
                        orig_x: m.logical_x,
                        orig_y: m.logical_y,
                        preview_x: m.logical_x,
                        preview_y: m.logical_y,
                        moved: false,
                    });
                }
                None
            }
            DisplayAudioHit::ModeChip(mi) => {
                let mut next = display.monitors.clone();
                if let Some(mon) = next.get_mut(self.selected_monitor) {
                    if let Some(&mode) = mon.available_modes.get(mi) {
                        if mon.current_mode != mode {
                            mon.current_mode = mode;
                            return Some(SettingsCommand::ApplyDisplayLayout(next));
                        }
                    }
                }
                None
            }
            DisplayAudioHit::DpiChip(pct) => {
                let mut next = display.monitors.clone();
                if let Some(mon) = next.get_mut(self.selected_monitor) {
                    if mon.dpi_scale_pct != pct {
                        mon.dpi_scale_pct = pct;
                        return Some(SettingsCommand::ApplyDisplayLayout(next));
                    }
                }
                None
            }
            DisplayAudioHit::MakePrimary => {
                let mut next = display.monitors.clone();
                for (i, m) in next.iter_mut().enumerate() {
                    m.primary = i == self.selected_monitor;
                }
                Some(SettingsCommand::ApplyDisplayLayout(next))
            }
            DisplayAudioHit::KeepLayout => Some(SettingsCommand::KeepDisplayLayout),
            DisplayAudioHit::RevertLayout => Some(SettingsCommand::RevertDisplayLayout),
            DisplayAudioHit::BrightnessSlider => {
                self.dragging_slider = Some((hit, hit_rect));
                let pct = slider_pct(hit_rect, abs);
                let mon = display.monitors.get(self.selected_monitor)?;
                Some(SettingsCommand::SetBrightness {
                    monitor_id: mon.id.clone(),
                    pct,
                })
            }
            DisplayAudioHit::AudioDefault(dir, idx) => {
                let ep = endpoint_at(audio, dir, idx)?;
                Some(SettingsCommand::SetDefaultAudio {
                    direction: dir,
                    endpoint_id: ep.id.clone(),
                })
            }
            DisplayAudioHit::AudioMute(dir, idx) => {
                let ep = endpoint_at(audio, dir, idx)?;
                Some(SettingsCommand::SetAudioMute {
                    direction: dir,
                    endpoint_id: ep.id.clone(),
                    muted: !ep.muted,
                })
            }
            DisplayAudioHit::AudioVolume(dir, idx) => {
                self.dragging_slider = Some((hit, hit_rect));
                let ep = endpoint_at(audio, dir, idx)?;
                Some(SettingsCommand::SetAudioVolume {
                    direction: dir,
                    endpoint_id: ep.id.clone(),
                    pct: slider_pct(hit_rect, abs),
                })
            }
        }
    }

    pub fn mouse_move(
        &mut self,
        abs: Vec2d,
        display: &DisplaySettingsState,
        audio: &AudioSettingsState,
    ) -> (bool, Option<SettingsCommand>) {
        if let (Some(drag), Some(xform)) = (self.drag_monitor.as_mut(), self.last_canvas) {
            let dx = abs.x - drag.start_abs.x;
            let dy = abs.y - drag.start_abs.y;
            if dx.abs() > 3.0 || dy.abs() > 3.0 {
                drag.moved = true;
            }
            if drag.moved {
                let (ldx, ldy) = xform.delta_logical(dx, dy);
                let (sx, sy) = snap_monitor_position(
                    &display.monitors,
                    drag.index,
                    drag.orig_x + ldx,
                    drag.orig_y + ldy,
                    DISPLAY_SNAP_THRESHOLD_PX,
                );
                drag.preview_x = sx;
                drag.preview_y = sy;
                return (true, None);
            }
        }

        if let Some((hit, r)) = self.dragging_slider {
            let pct = slider_pct(r, abs);
            match hit {
                DisplayAudioHit::BrightnessSlider => {
                    if let Some(mon) = display.monitors.get(self.selected_monitor) {
                        return (
                            true,
                            Some(SettingsCommand::SetBrightness {
                                monitor_id: mon.id.clone(),
                                pct,
                            }),
                        );
                    }
                }
                DisplayAudioHit::AudioVolume(dir, idx) => {
                    if let Some(ep) = endpoint_at(audio, dir, idx) {
                        return (
                            true,
                            Some(SettingsCommand::SetAudioVolume {
                                direction: dir,
                                endpoint_id: ep.id.clone(),
                                pct,
                            }),
                        );
                    }
                }
                _ => {}
            }
        }

        (false, None)
    }

    pub fn mouse_up(&mut self, display: &DisplaySettingsState) -> Option<SettingsCommand> {
        self.dragging_slider = None;
        if let Some(drag) = self.drag_monitor.take() {
            if drag.moved {
                let mut next = display.monitors.clone();
                if let Some(m) = next.get_mut(drag.index) {
                    m.logical_x = drag.preview_x;
                    m.logical_y = drag.preview_y;
                }
                normalize_monitor_layout(&mut next);
                return Some(SettingsCommand::ApplyDisplayLayout(next));
            }
        }
        None
    }
}

fn endpoint_at(audio: &AudioSettingsState, dir: AudioDirection, idx: usize) -> Option<&AudioEndpoint> {
    match dir {
        AudioDirection::Output => audio.outputs.get(idx),
        AudioDirection::Input => audio.inputs.get(idx),
    }
}

fn slider_pct(r: Rect, abs: Vec2d) -> u8 {
    if r.size.x <= 1.0 {
        return 0;
    }
    let frac = ((abs.x - r.pos.x) / r.size.x).clamp(0.0, 1.0);
    (frac * 100.0).round() as u8
}

#[allow(clippy::too_many_arguments)]
fn draw_audio_endpoint_row(
    cx: &mut Cx2d,
    d: &mut ShellDraw,
    tok: &ShellTokens,
    row: Rect,
    ep: &AudioEndpoint,
    dir: AudioDirection,
    idx: usize,
    hot: Option<DisplayAudioHit>,
    hits: &mut Vec<(DisplayAudioHit, Rect)>,
) {
    let fg = tok.popups.text;
    let border = if ep.is_default {
        tok.bar.active
    } else {
        alpha(fg, 0.16)
    };
    d.bordered(
        cx,
        row,
        if ep.is_default { alpha(fg, 0.08) } else { alpha(fg, 0.03) },
        border,
        border,
        0.0,
        1.0,
    );

    let inner = inset(row, 6.0);
    let (top, bot) = cut_top(inner, 20.0);

    // Default radio button + name + bus badge.
    let def_hit = DisplayAudioHit::AudioDefault(dir, idx);
    let def_r = rect(top.pos.x, top.pos.y, (top.size.x - 130.0).max(80.0), top.size.y);
    let badge_w = 58.0;
    let badge_r = rect(def_r.pos.x, top.pos.y + 1.0, badge_w, 16.0);
    d.solid(
        cx,
        badge_r,
        if ep.is_default {
            alpha(tok.bar.active, 0.35)
        } else {
            alpha(fg, 0.12)
        },
    );
    d.label(cx, badge_r, true, tok.font.caption, fg, HAlign::Center, ep.bus.badge());

    let name_r = rect(
        def_r.pos.x + badge_w + 8.0,
        top.pos.y,
        (def_r.size.x - badge_w - 8.0).max(20.0),
        top.size.y,
    );
    let prefix = if ep.is_default { "● " } else { "○ " };
    let title = format!("{}{}", prefix, ep.name);
    d.label_elided(cx, name_r, ep.is_default, tok.font.body_small, fg, HAlign::Left, &title);
    hits.push((def_hit, def_r));

    let fmt_str = format!("{} kHz · {}ch", ep.sample_rate_hz / 1000, ep.channels);
    let fmt_r = rect(top.pos.x + top.size.x - 122.0, top.pos.y, 122.0, top.size.y);
    d.label(cx, fmt_r, false, tok.font.caption, darker(fg, 1.4), HAlign::Right, &fmt_str);

    // Bottom strip: Mute button + Volume slider + percentage.
    let mute_hit = DisplayAudioHit::AudioMute(dir, idx);
    let mute_r = rect(bot.pos.x, bot.pos.y + 1.0, 62.0, 18.0);
    let mute_st = if ep.muted {
        CtrlState::Selected
    } else if hot == Some(mute_hit) {
        CtrlState::Hover
    } else {
        CtrlState::Normal
    };
    let mute_ico = match (dir, ep.muted) {
        (AudioDirection::Output, true) => Ico::Volume0,
        (AudioDirection::Output, false) => Ico::Volume2,
        (AudioDirection::Input, true) => Ico::MicOff,
        (AudioDirection::Input, false) => Ico::Mic,
    };
    d.button(
        cx,
        mute_r,
        tok,
        mute_st,
        Some(mute_ico),
        if ep.muted { "Muted" } else { "On" },
        tok.font.caption,
        fg,
        true,
    );
    hits.push((mute_hit, mute_r));

    let pct_w = 40.0;
    let vol_hit = DisplayAudioHit::AudioVolume(dir, idx);
    let slider_r = rect(
        mute_r.pos.x + mute_r.size.x + 10.0,
        bot.pos.y,
        (bot.size.x - mute_r.size.x - pct_w - 18.0).max(40.0),
        bot.size.y,
    );
    let s_fg = if ep.muted { alpha(fg, 0.35) } else { fg };
    d.panel_slider(
        cx,
        slider_r,
        tok,
        ep.volume_pct as f64 / 100.0,
        s_fg,
        tok.popups.background,
        hot == Some(vol_hit),
    );
    hits.push((vol_hit, slider_r));

    let pct_r = rect(bot.pos.x + bot.size.x - pct_w, bot.pos.y, pct_w, bot.size.y);
    let pct_txt = format!("{}%", ep.volume_pct);
    d.label(cx, pct_r, true, tok.font.caption, s_fg, HAlign::Right, &pct_txt);
}
