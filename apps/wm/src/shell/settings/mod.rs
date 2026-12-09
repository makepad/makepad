#![forbid(unsafe_code)]
//! MakepadOS System Settings Panel (`SettingsPanel` widget + reusable `SettingsView`)
//! combining all 6 settings tabs (Display, Audio, Network, USB & Storage, Power, Security)
//! and the structured Crash & Recovery Panel.

pub mod backend;
pub mod crash_panel;
pub mod display_audio;
pub mod model;
pub mod net_usb;
pub mod power_sec;
pub mod vault;

use makepad_shell_kit::ui::{contains, cut_top, inset, rect, DrawShellFill, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, rgb, CtrlState, ShellTokens};
use makepad_widgets::*;

use backend::{MakepadOsSettingsBackend, SettingsBackend, SettingsCommand};
use crash_panel::{CrashPanelHit, CrashPanelUiState};
use display_audio::{DisplayAudioHit, DisplayAudioUiState};
use model::{SettingsSnapshot, SettingsTab};
use net_usb::NetUsbHit;
use power_sec::{PowerSecHit, PowerSecUiState};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.SettingsPanelBase = #(SettingsPanel::register_widget(vm))
    mod.widgets.SettingsPanel = set_type_default() do mod.widgets.SettingsPanelBase {
        width: Fill
        height: Fill
        draw_bg +: {}
        d +: {}
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum SettingsPanelAction {
    Close,
    CopyToClipboard(String),
    #[default]
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsHit {
    Tab(SettingsTab),
    CrashTab,
    DisplayAudio(DisplayAudioHit),
    NetUsb(NetUsbHit),
    PowerSec(PowerSecHit),
    Crash(CrashPanelHit),
}

/// Pure controller/renderer usable both inside `ShellPanel` (`PanelKind::Settings`)
/// and inside the standalone `SettingsPanel` widget.
pub struct SettingsView {
    pub active_tab: SettingsTab,
    pub viewing_crash: bool,
    pub backend: MakepadOsSettingsBackend,
    snapshot: SettingsSnapshot,
    display_audio: DisplayAudioUiState,
    power_sec: PowerSecUiState,
    crash_panel: CrashPanelUiState,
    hits: Vec<(SettingsHit, Rect)>,
    hot: Option<SettingsHit>,
    last_now_ms: u64,
}

impl Default for SettingsView {
    fn default() -> Self {
        let mut backend = MakepadOsSettingsBackend::new();
        let snapshot = backend.snapshot(0);
        Self {
            active_tab: SettingsTab::Display,
            viewing_crash: false,
            backend,
            snapshot,
            display_audio: DisplayAudioUiState::default(),
            power_sec: PowerSecUiState::default(),
            crash_panel: CrashPanelUiState::default(),
            hits: Vec::new(),
            hot: None,
            last_now_ms: 0,
        }
    }
}

impl SettingsView {
    pub fn select_tab(&mut self, tab: SettingsTab) {
        if self.active_tab != tab || self.viewing_crash {
            self.active_tab = tab;
            self.viewing_crash = false;
            self.display_audio.cancel_drags();
            self.power_sec.on_leave_tab();
        }
    }

    pub fn open_crash_view(&mut self) {
        if self.snapshot.pending_crash.is_some() {
            self.viewing_crash = true;
            self.display_audio.cancel_drags();
            self.power_sec.on_leave_tab();
        }
    }

    pub fn on_close(&mut self) {
        self.display_audio.cancel_drags();
        self.power_sec.on_leave_tab();
        self.hot = None;
    }

    pub fn wants_keys(&self) -> bool {
        self.power_sec.wants_keys()
    }

    pub fn handle_key_overlay(&mut self, event: &Event, now_ms: u64) -> Option<bool> {
        if !self.wants_keys() {
            if let Event::KeyDown(e) = event {
                if e.key_code == KeyCode::Escape {
                    return Some(true); // request close
                }
            }
            return None;
        }
        let consumed = self.handle_event(event, now_ms)
            || matches!(
                event,
                Event::KeyUp(_)
                    | Event::TextRangeReplace(_)
                    | Event::TextCopy(_)
                    | Event::TextCut(_)
                    | Event::ImeAction(_)
            );
        if consumed { Some(false) } else { None }
    }

    /// Handle one `ShellPanel` event; returns `Some(true)` to close, `Some(false)` to redraw,
    /// and forwards any requested clipboard copy directly via `cx.copy_to_clipboard`.
    pub fn handle_panel_event(&mut self, cx: &mut Cx, card: Rect, event: &Event) -> Option<bool> {
        if let Event::MouseDown(e) = event {
            if !contains(card, e.abs) {
                return Some(true);
            }
        }
        let now_ms = (crate::host::now() * 1000.0) as u64;
        if self.handle_event(event, now_ms) {
            if let Some(dump) = self.take_clipboard_copy() {
                cx.copy_to_clipboard(&dump);
            }
            return Some(false);
        }
        None
    }

    pub fn take_clipboard_copy(&mut self) -> Option<String> {
        self.backend.take_pending_clipboard_copy()
    }

    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        d: &mut ShellDraw,
        tok: &ShellTokens,
        body: Rect,
        now_ms: u64,
    ) {
        self.last_now_ms = now_ms;
        self.snapshot = self.backend.snapshot(now_ms);
        if self.viewing_crash && self.snapshot.pending_crash.is_none() {
            self.viewing_crash = false;
        }
        self.hits.clear();

        let fg = tok.popups.text;
        let rail_w = 152.0_f64.min((body.size.x * 0.25).max(116.0));
        let rail_r = rect(body.pos.x, body.pos.y, rail_w, body.size.y);
        let div_r = rect(rail_r.pos.x + rail_r.size.x + 8.0, body.pos.y, 1.0, body.size.y);
        let content_r = rect(
            div_r.pos.x + 12.0,
            body.pos.y,
            (body.size.x - rail_w - 21.0).max(120.0),
            body.size.y,
        );

        // Left navigation rail.
        let mut rrest = rail_r;
        let (hdr, next) = cut_top(rrest, 26.0);
        rrest = cut_top(next, 6.0).1;
        d.label(cx, hdr, true, tok.font.title, fg, HAlign::Left, "System Settings");

        for &tab in &SettingsTab::ALL {
            let (row, next) = cut_top(rrest, 32.0);
            rrest = cut_top(next, 4.0).1;
            let hit = SettingsHit::Tab(tab);
            let selected = !self.viewing_crash && self.active_tab == tab;
            let st = if selected {
                CtrlState::Selected
            } else if self.hot == Some(hit) {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            let ico = match tab {
                SettingsTab::Display => Ico::Monitor,
                SettingsTab::Audio => Ico::Volume2,
                SettingsTab::Network => Ico::Wifi,
                SettingsTab::UsbStorage => Ico::Chip,
                SettingsTab::Power => Ico::Power,
                SettingsTab::Security => Ico::Lock,
            };
            d.control(cx, row, &tok.controls, st);
            d.icon_centered(cx, ico, rect(row.pos.x + 6.0, row.pos.y, 20.0, row.size.y), 14.0, fg);
            d.label_elided(
                cx,
                rect(row.pos.x + 30.0, row.pos.y, (row.size.x - 36.0).max(20.0), row.size.y),
                selected,
                tok.font.body_small,
                fg,
                HAlign::Left,
                tab.label(),
            );
            self.hits.push((hit, row));
        }

        // Crash report alert button when a pending crash exists.
        if self.snapshot.pending_crash.is_some() && rrest.size.y >= 36.0 {
            let (_, next) = cut_top(rrest, 10.0);
            let (crow, _) = cut_top(next, 32.0);
            let crimson = rgb(0xDC, 0x26, 0x26);
            d.bordered(
                cx,
                crow,
                alpha(crimson, if self.viewing_crash { 0.30 } else { 0.16 }),
                crimson,
                crimson,
                0.0,
                1.0,
            );
            d.label(cx, crow, true, tok.font.body_small, fg, HAlign::Center, "Crash Report");
            self.hits.push((SettingsHit::CrashTab, crow));
        }

        // Vertical rail separator.
        d.solid(cx, div_r, alpha(fg, 0.14));

        // Active pane content.
        if self.viewing_crash {
            if let Some(report) = self.snapshot.pending_crash.clone() {
                let mut chits = Vec::new();
                let chot = match self.hot {
                    Some(SettingsHit::Crash(h)) => Some(h),
                    _ => None,
                };
                self.crash_panel
                    .draw(cx, d, tok, content_r, &report, now_ms, chot, &mut chits);
                for (h, r) in chits {
                    self.hits.push((SettingsHit::Crash(h), r));
                }
            }
            return;
        }

        match self.active_tab {
            SettingsTab::Display => {
                let mut dhits = Vec::new();
                let dhot = match self.hot {
                    Some(SettingsHit::DisplayAudio(h)) => Some(h),
                    _ => None,
                };
                self.display_audio.draw_display(
                    cx,
                    d,
                    tok,
                    content_r,
                    &self.snapshot.display,
                    now_ms,
                    dhot,
                    &mut dhits,
                );
                for (h, r) in dhits {
                    self.hits.push((SettingsHit::DisplayAudio(h), r));
                }
            }
            SettingsTab::Audio => {
                let mut ahits = Vec::new();
                let ahot = match self.hot {
                    Some(SettingsHit::DisplayAudio(h)) => Some(h),
                    _ => None,
                };
                self.display_audio.draw_audio(
                    cx,
                    d,
                    tok,
                    content_r,
                    &self.snapshot.audio,
                    ahot,
                    &mut ahits,
                );
                for (h, r) in ahits {
                    self.hits.push((SettingsHit::DisplayAudio(h), r));
                }
            }
            SettingsTab::Network => {
                let mut nhits = Vec::new();
                let nhot = match self.hot {
                    Some(SettingsHit::NetUsb(h)) => Some(h),
                    _ => None,
                };
                net_usb::draw_network(
                    cx,
                    d,
                    tok,
                    content_r,
                    &self.snapshot.network,
                    nhot,
                    &mut nhits,
                );
                for (h, r) in nhits {
                    self.hits.push((SettingsHit::NetUsb(h), r));
                }
            }
            SettingsTab::UsbStorage => {
                let mut uhits = Vec::new();
                let uhot = match self.hot {
                    Some(SettingsHit::NetUsb(h)) => Some(h),
                    _ => None,
                };
                net_usb::draw_usb_storage(
                    cx,
                    d,
                    tok,
                    content_r,
                    &self.snapshot.usb_storage,
                    uhot,
                    &mut uhits,
                );
                for (h, r) in uhits {
                    self.hits.push((SettingsHit::NetUsb(h), r));
                }
            }
            SettingsTab::Power => {
                let mut phits = Vec::new();
                let phot = match self.hot {
                    Some(SettingsHit::PowerSec(h)) => Some(h),
                    _ => None,
                };
                self.power_sec.draw_power(
                    cx,
                    d,
                    tok,
                    content_r,
                    &self.snapshot.power,
                    phot,
                    &mut phits,
                );
                for (h, r) in phits {
                    self.hits.push((SettingsHit::PowerSec(h), r));
                }
            }
            SettingsTab::Security => {
                let mut shits = Vec::new();
                let shot = match self.hot {
                    Some(SettingsHit::PowerSec(h)) => Some(h),
                    _ => None,
                };
                self.power_sec.draw_security(
                    cx,
                    d,
                    tok,
                    content_r,
                    &self.snapshot.security,
                    now_ms,
                    shot,
                    &mut shits,
                );
                for (h, r) in shits {
                    self.hits.push((SettingsHit::PowerSec(h), r));
                }
            }
        }
    }

    fn hit_at(&self, p: Vec2d) -> Option<(SettingsHit, Rect)> {
        self.hits
            .iter()
            .rev()
            .find(|(_, r)| contains(*r, p))
            .copied()
    }

    fn dispatch(&mut self, cmd: SettingsCommand, now_ms: u64) {
        let _ = self.backend.execute(cmd, now_ms);
        self.snapshot = self.backend.snapshot(now_ms);
    }

    /// Handle pointer/scroll/keyboard events inside the panel. Returns `true` if redraw is needed.
    pub fn handle_event(&mut self, event: &Event, now_ms: u64) -> bool {
        self.last_now_ms = now_ms;
        match event {
            Event::MouseMove(e) => {
                let (changed, cmd) = self.display_audio.mouse_move(
                    e.abs,
                    &self.snapshot.display,
                    &self.snapshot.audio,
                );
                if let Some(cmd) = cmd {
                    self.dispatch(cmd, now_ms);
                    return true;
                }
                let hot = self.hit_at(e.abs).map(|(h, _)| h);
                if hot != self.hot || changed {
                    self.hot = hot;
                    return true;
                }
                false
            }
            Event::MouseDown(e) => {
                let Some((hit, hit_rect)) = self.hit_at(e.abs) else {
                    if self.power_sec.passphrase_focused {
                        self.power_sec.passphrase_focused = false;
                        return true;
                    }
                    return false;
                };
                match hit {
                    SettingsHit::Tab(tab) => {
                        self.select_tab(tab);
                        true
                    }
                    SettingsHit::CrashTab => {
                        self.open_crash_view();
                        true
                    }
                    SettingsHit::DisplayAudio(dh) => {
                        if let Some(cmd) = self.display_audio.mouse_down(
                            dh,
                            hit_rect,
                            e.abs,
                            &self.snapshot.display,
                            &self.snapshot.audio,
                        ) {
                            self.dispatch(cmd, now_ms);
                        }
                        true
                    }
                    SettingsHit::NetUsb(nh) => {
                        if let Some(cmd) =
                            net_usb::handle_click(nh, &self.snapshot.network, &self.snapshot.usb_storage)
                        {
                            self.dispatch(cmd, now_ms);
                        }
                        true
                    }
                    SettingsHit::PowerSec(ph) => {
                        if let Some(cmd) = self.power_sec.handle_click(ph, &self.snapshot.security) {
                            self.dispatch(cmd, now_ms);
                        }
                        true
                    }
                    SettingsHit::Crash(ch) => {
                        if let Some(report) = self.snapshot.pending_crash.clone() {
                            if let Some(cmd) = self.crash_panel.handle_click(ch, &report, now_ms) {
                                self.dispatch(cmd, now_ms);
                            }
                        }
                        true
                    }
                }
            }
            Event::MouseUp(_) => {
                if let Some(cmd) = self.display_audio.mouse_up(&self.snapshot.display) {
                    self.dispatch(cmd, now_ms);
                    return true;
                }
                false
            }
            Event::Scroll(e) if self.viewing_crash => {
                if let Some(report) = &self.snapshot.pending_crash {
                    self.crash_panel.scroll(e.scroll.y, report.frame_count as usize);
                    return true;
                }
                false
            }
            Event::KeyDown(e) => {
                let (consumed, cmd) = self.power_sec.key_down(e, self.snapshot.security.vault);
                if let Some(cmd) = cmd {
                    self.dispatch(cmd, now_ms);
                }
                consumed
            }
            Event::TextInput(e) => self.power_sec.text_input(&e.input),
            _ => false,
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct SettingsPanel {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_bg: DrawShellFill,
    #[live]
    d: ShellDraw,
    #[live]
    tokens: ShellTokens,
    #[redraw]
    #[area]
    #[rust]
    area: Area,
    #[rust]
    pub open: bool,
    #[rust]
    pub view: SettingsView,
    #[rust]
    card: Rect,
}

impl Widget for SettingsPanel {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        if self.open {
            let bounds = cx.turtle().rect();
            let w = 780.0_f64.min((bounds.size.x - 32.0).max(320.0));
            let h = 520.0_f64.min((bounds.size.y - 32.0).max(240.0));
            let card = rect(
                bounds.pos.x + (bounds.size.x - w) * 0.5,
                bounds.pos.y + (bounds.size.y - h) * 0.5,
                w,
                h,
            );
            self.card = card;
            self.d.card(cx, card, &self.tokens.popups);
            let body = inset(card, self.tokens.spacing.popup_padding + self.tokens.popups.border_width);
            let now_ms = (crate::host::now() * 1000.0) as u64;
            self.view.draw(cx, &mut self.d, &self.tokens, body, now_ms);
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if !self.open {
            return;
        }
        let now_ms = (crate::host::now() * 1000.0) as u64;
        if let Event::MouseDown(e) = event {
            if !contains(self.card, e.abs) {
                self.open = false;
                self.view.on_close();
                cx.widget_action(self.uid, SettingsPanelAction::Close);
                self.redraw(cx);
                return;
            }
        }
        if self.view.handle_event(event, now_ms) {
            if let Some(copy) = self.view.take_clipboard_copy() {
                cx.widget_action(self.uid, SettingsPanelAction::CopyToClipboard(copy));
            }
            self.redraw(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::backend::{MockSettingsBackend, SettingsBackend, SettingsCommand};
    use super::model::{
        normalize_monitor_layout, snap_monitor_position, AudioBus, AudioDirection, DisplayMode,
        DISPLAY_REVERT_TIMEOUT_MS, DISPLAY_SNAP_THRESHOLD_PX,
    };

    #[test]
    fn display_arrangement_snap_normalize_and_15s_auto_revert() {
        let mut backend = MockSettingsBackend::sample_workstation();
        let initial = backend.snapshot(1_000).display.monitors;
        assert_eq!(initial.len(), 2);

        // Snap monitor 1 within 24px of monitor 0's right edge (2560).
        let (sx, sy) = snap_monitor_position(&initial, 1, 2578, 12, DISPLAY_SNAP_THRESHOLD_PX);
        assert_eq!((sx, sy), (2560, 0));

        // Normalization shifts negative coordinates so bounding box starts at (0, 0).
        let mut proposed = initial.clone();
        proposed[1].logical_x = -1920;
        proposed[1].logical_y = -100;
        proposed[0].current_mode = DisplayMode {
            width: 2560,
            height: 1440,
            refresh_mhz: 144_000,
        };
        normalize_monitor_layout(&mut proposed);
        assert_eq!(proposed[1].logical_x, 0);
        assert_eq!(proposed[1].logical_y, 0);
        assert_eq!(proposed[0].logical_x, 1920);
        assert_eq!(proposed[0].logical_y, 100);

        // Apply layout at t=10_000 -> starts 15s countdown (deadline = 25_000).
        backend
            .execute(SettingsCommand::ApplyDisplayLayout(proposed.clone()), 10_000)
            .expect("apply layout");
        let snap_mid = backend.snapshot(10_000 + DISPLAY_REVERT_TIMEOUT_MS - 1);
        assert_eq!(
            snap_mid.display.pending_revert_deadline_ms,
            Some(10_000 + DISPLAY_REVERT_TIMEOUT_MS)
        );
        assert_eq!(snap_mid.display.monitors[0].current_mode.width, 2560);

        // Ticking at t = 10_000 + 15_000 auto-reverts to initial snapshot!
        let snap_reverted = backend.snapshot(10_000 + DISPLAY_REVERT_TIMEOUT_MS);
        assert_eq!(snap_reverted.display.pending_revert_deadline_ms, None);
        assert_eq!(snap_reverted.display.previous_snapshot, None);
        assert_eq!(snap_reverted.display.monitors, initial);

        // Apply again and KeepDisplayLayout -> commits permanently and clears timer.
        backend
            .execute(SettingsCommand::ApplyDisplayLayout(proposed), 30_000)
            .expect("apply second");
        backend
            .execute(SettingsCommand::KeepDisplayLayout, 32_000)
            .expect("keep layout");
        let snap_kept = backend.snapshot(60_000);
        assert_eq!(snap_kept.display.pending_revert_deadline_ms, None);
        assert_eq!(snap_kept.display.monitors[0].current_mode.width, 2560);
    }

    #[test]
    fn audio_settings_switch_default_volume_clamp_and_mute() {
        let mut backend = MockSettingsBackend::sample_workstation();

        // Switch default output across HDA -> HDMI -> USB UAC; strictly one default per direction.
        for (id, expected_bus) in [
            ("hdmi-out-1", AudioBus::Hdmi),
            ("usb-out-2", AudioBus::UsbUac),
            ("hda-out-0", AudioBus::Hda),
        ] {
            backend
                .execute(
                    SettingsCommand::SetDefaultAudio {
                        direction: AudioDirection::Output,
                        endpoint_id: id.into(),
                    },
                    100,
                )
                .expect("switch default output");
            let snap = backend.snapshot(100);
            let defaults: Vec<_> = snap.audio.outputs.iter().filter(|e| e.is_default).collect();
            assert_eq!(defaults.len(), 1);
            assert_eq!(defaults[0].id, id);
            assert_eq!(defaults[0].bus, expected_bus);
            assert_eq!(snap.audio.inputs.iter().filter(|e| e.is_default).count(), 1);
        }

        // Volume clamps to 0..=100.
        backend
            .execute(
                SettingsCommand::SetAudioVolume {
                    direction: AudioDirection::Output,
                    endpoint_id: "usb-out-2".into(),
                    pct: 185,
                },
                200,
            )
            .expect("clamp high");
        assert_eq!(
            backend
                .snapshot(200)
                .audio
                .outputs
                .iter()
                .find(|e| e.id == "usb-out-2")
                .unwrap()
                .volume_pct,
            100
        );

        backend
            .execute(
                SettingsCommand::SetAudioVolume {
                    direction: AudioDirection::Output,
                    endpoint_id: "usb-out-2".into(),
                    pct: 42,
                },
                210,
            )
            .expect("set 42");

        // Mute toggles independently of saved volume.
        backend
            .execute(
                SettingsCommand::SetAudioMute {
                    direction: AudioDirection::Output,
                    endpoint_id: "usb-out-2".into(),
                    muted: true,
                },
                220,
            )
            .expect("mute");
        let muted_ep = backend
            .snapshot(220)
            .audio
            .outputs
            .into_iter()
            .find(|e| e.id == "usb-out-2")
            .unwrap();
        assert!(muted_ep.muted);
        assert_eq!(muted_ep.volume_pct, 42);

        backend
            .execute(
                SettingsCommand::SetAudioMute {
                    direction: AudioDirection::Output,
                    endpoint_id: "usb-out-2".into(),
                    muted: false,
                },
                230,
            )
            .expect("unmute");
        let unmuted_ep = backend
            .snapshot(230)
            .audio
            .outputs
            .into_iter()
            .find(|e| e.id == "usb-out-2")
            .unwrap();
        assert!(!unmuted_ep.muted);
        assert_eq!(unmuted_ep.volume_pct, 42);
    }
}
