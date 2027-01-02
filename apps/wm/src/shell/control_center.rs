//! The macOS Control Center: a frosted card under the corner overlay's switches,
//! with connectivity, the quick toggles, the Display and Sound sliders, the
//! services and the way into System Settings. It is a face of the shell
//! panel: the same hit list, the same actions, the same glass backdrop as
//! the Dock.

use super::*;
use crate::jit_cache::PrewarmCardState;

/// Visible corner radius of the cards inside the sheet (the sheet's own, 16,
/// is its glass widget's).
const INNER_RADIUS: f32 = 11.0;
const PILL: f64 = 24.0;

/// Where everything on the card goes.
pub(super) struct Layout {
    pub card: Rect,
    pub connectivity: Rect,
    /// Wi-Fi, Bluetooth, Desk Link.
    pub links: [Rect; 3],
    /// Do Not Disturb, Dark Mode, Night Light, Voice.
    pub toggles: [Rect; 4],
    pub sliders: [Rect; 2],
    /// AI Hub, devhub, Relax O3.
    pub services: [Rect; 3],
    pub footer: Rect,
}

impl Layout {
    pub const WIDTH: f64 = 336.0;
    pub const HEIGHT: f64 = 540.0;

    /// Under its item in the corner overlay, or at the screen's top right without one.
    pub fn card_rect(mut anchor: Rect, screen: Rect) -> Rect {
        if anchor.size.x <= 0.0 {
            anchor = rect(screen.pos.x + screen.size.x - 1.0, screen.pos.y, 1.0, 28.0);
        }
        let width = Self::WIDTH.min((screen.size.x - 16.0).max(0.0));
        panel_card_rect(anchor, screen, width, Self::HEIGHT, 8.0, 28.0)
    }

    /// Rows shrink together on a screen too short for the card.
    pub fn new(card: Rect) -> Self {
        let scale = (card.size.y / Self::HEIGHT).min(1.0);
        let (x, width) = (card.pos.x + 12.0, (card.size.x - 24.0).max(0.0));
        let at = |top: f64, height: f64| rect(x, (card.pos.y + top * scale).round(), width, (height * scale).round());
        let bento = at(12.0, 148.0);
        let half = ((width - 8.0) * 0.5).floor().max(0.0);
        let connectivity = rect(x, bento.pos.y, half, bento.size.y);
        let row = ((bento.size.y - 8.0) / 3.0).floor();
        let links = std::array::from_fn(|i| rect(x + 4.0, bento.pos.y + 4.0 + row * i as f64, half - 8.0, row));
        let tile = ((bento.size.y - 18.0) / 4.0).floor();
        let toggles = std::array::from_fn(|i| {
            rect(x + half + 8.0, bento.pos.y + (tile + 6.0) * i as f64, width - half - 8.0, tile)
        });
        Self {
            card,
            connectivity,
            links,
            toggles,
            sliders: [at(170.0, 60.0), at(238.0, 60.0)],
            services: [at(308.0, 50.0), at(364.0, 50.0), at(420.0, 50.0)],
            footer: at(480.0, 48.0),
        }
    }

    /// The pill inside a slider card.
    pub fn pill(slider: Rect) -> Rect {
        let height = PILL.min(slider.size.y);
        rect(slider.pos.x + 10.0, slider.pos.y + slider.size.y - height - (slider.size.y * 0.13).round(),
            (slider.size.x - 20.0).max(0.0), height)
    }

    /// The line along a service card's foot that shows how far it is.
    pub fn progress(service: Rect) -> Rect {
        rect(service.pos.x + 12.0, service.pos.y + service.size.y - 4.0, (service.size.x - 24.0).max(0.0), 2.0)
    }

    /// The value a pointer at `x` picks on a pill: the fill's round end
    /// follows the pointer.
    pub fn pill_value(pill: Rect, x: f64) -> f64 {
        ((x - pill.pos.x - pill.size.y * 0.5) / (pill.size.x - pill.size.y).max(1.0)).clamp(0.0, 1.0)
    }
}

impl crate::App {
    /// A press of the `Relax O3` card's button, which does what the card last said it would.
    /// False when there was none.
    pub(crate) fn prewarm_card_action(&mut self, cx: &mut Cx, actions: &Actions) -> bool {
        if self.shell_panel_open != Some(BarModule::ControlCenter) { return false; }
        let panel = self.ui.widget(cx, ids!(shell_panel));
        let pressed = actions.filter_widget_actions_cast::<QuickAction>(panel.widget_uid())
            .any(|action| action == QuickAction::Prewarm);
        if !pressed { return false; }
        let card = panel.borrow::<ShellPanel>().map(|p| PrewarmCardState::from_report(p.control.prewarm.as_deref()));
        if let Some(action) = card.and_then(|card| card.action()) { self.run_prewarm(cx, action); }
        true
    }
}

impl ShellPanel {
    pub(super) fn draw_control_center(&mut self, cx: &mut Cx2d, layout: Layout, state: Option<&WmState>) {
        if layout.card.size.x <= 0.0 || layout.card.size.y <= 0.0 { return; }
        let dark = self.tokens.is_dark > 0.5;
        let fg = if dark { rgb(255, 255, 255) } else { rgb(29, 29, 31) };
        let muted = alpha(fg, 0.62);
        let accent = rgb(10, 132, 255);
        let opaque = state.is_some_and(|s| s.accessibility.reduce_transparency);
        self.control_center_sheet(cx, layout.card, dark,
            state.filter(|_| !opaque).and_then(|s| s.dock_backdrop.clone()));
        cx.push_clip_rect(layout.card);

        self.control_card(cx, layout.connectivity, dark, false);
        let network = Hit::Quick(QuickAction::Panel(PanelKind::Network));
        // chip and caption read the same source: the radio where there is one to switch
        let link = self.data.network.clone().unwrap_or_else(|| "Unavailable".into());
        let connected = self.data.network.as_deref().is_some_and(|n| n != "Not connected");
        #[cfg(target_os = "linux")]
        let (wifi, wifi_on, wifi_detail) = wifi_row_state(self.wifi.have_snapshot, &self.wifi.snapshot, network, connected, link);
        #[cfg(not(target_os = "linux"))]
        let (wifi, wifi_on, wifi_detail) = (network, connected, link);
        let bluetooth = Hit::Quick(QuickAction::Panel(PanelKind::Bluetooth));
        let desk_link = Hit::Quick(QuickAction::Panel(PanelKind::DeskLink));
        let viewers = self.data.desk_link.len();
        let links = [
            ("Wi-Fi", wifi_detail, Ico::Wifi, wifi_on, wifi, network),
            ("Bluetooth", match self.data.bluetooth { Some(true) => "On", Some(false) => "Off", None => "Unavailable" }.into(),
                Ico::Bluetooth, self.data.bluetooth == Some(true), bluetooth, bluetooth),
            ("Desk Link", match viewers { 0 => "No viewers".into(), 1 => "1 viewer".into(), n => format!("{n} viewers") },
                Ico::Monitor, viewers > 0, desk_link, desk_link),
        ];
        for (row, (title, detail, icon, on, chip_hit, open)) in layout.links.into_iter().zip(links) {
            if self.hot == Some(open) {
                self.d.rounded(cx, row, alpha(fg, 0.07), 8.0);
            }
            let chip = rect(row.pos.x + 5.0, row.pos.y + ((row.size.y - 28.0) * 0.5).floor(), 28.0, 28.0);
            self.control_chip(cx, chip, icon, on, accent, fg);
            let arrow = rect(row.pos.x + row.size.x - 18.0, row.pos.y, 18.0, row.size.y);
            self.d.icon_centered(cx, Ico::ChevronRight, arrow, 11.0, muted);
            let text = rect(chip.pos.x + 35.0, row.pos.y, (arrow.pos.x - chip.pos.x - 36.0).max(0.0), row.size.y);
            self.control_caption(cx, text, title, &detail, fg, muted);
            // The chip switches the radio where it can; the row opens its page.
            self.hits.push((chip_hit, chip));
            self.hits.push((open, row));
        }

        let quiet = self.control.do_not_disturb;
        let night = self.quick.night_light;
        let toggles = [
            ("Do Not Disturb", Ico::BellOff, quiet, Hit::Quick(QuickAction::DoNotDisturb)),
            ("Dark Mode", Ico::Moon, dark, Hit::Quick(QuickAction::Appearance)),
            ("Night Light", Ico::Sun, night, Hit::NightLight),
            ("Voice", Ico::Mic, self.control.voice_listening, Hit::Quick(QuickAction::Voice)),
        ];
        for (tile, (title, icon, on, hit)) in layout.toggles.into_iter().zip(toggles) {
            self.control_card(cx, tile, dark, self.hot == Some(hit));
            let side = 28.0f64.min(tile.size.y - 8.0);
            let chip = rect(tile.pos.x + 9.0, tile.pos.y + ((tile.size.y - side) * 0.5).floor(), side, side);
            self.control_chip(cx, chip, icon, on, accent, fg);
            let text = rect(chip.pos.x + side + 8.0, tile.pos.y, (tile.pos.x + tile.size.x - chip.pos.x - side - 14.0).max(0.0), tile.size.y);
            self.d.label_elided(cx, text, true, 12.0, fg, HAlign::Left, title);
            self.hits.push((hit, tile));
        }

        let level = self.data.volume;
        let speaker = super::super::bar::volume_icon(level, self.data.muted);
        self.control_slider(cx, layout.sliders[0], "Display", Ico::Sun, Hit::BrightnessSlider, Some(1.0 - self.quick.dimming), dark);
        self.control_slider(cx, layout.sliders[1], "Sound", speaker, Hit::VolumeSlider, level.map(|v| v as f64 / 100.0), dark);

        // Open shows the running service's own window, where its Quit is.
        for (card, title, icon, running, action) in [
            (layout.services[0], "AI Hub", Ico::Chip, self.control.ai_hub_running, QuickAction::AiHub),
            (layout.services[1], "devhub", Ico::Monitor, self.control.devhub_running, QuickAction::Devhub),
        ] {
            let (status, button) = if running { ("Running", "Open") } else { ("Off", "Start") };
            self.control_service(cx, card, icon, title, status, running, Some((button, Hit::Quick(action))), dark);
        }
        let prewarm = PrewarmCardState::from_report(self.control.prewarm.as_deref());
        let running = matches!(prewarm, PrewarmCardState::Available { running: true, .. });
        self.control_service(cx, layout.services[2], Ico::Cpu, "Relax O3", &prewarm.status_line(), running,
            prewarm.action().map(|action| (action.label(), Hit::Quick(QuickAction::Prewarm))), dark);
        if let PrewarmCardState::Available { progress: Some(progress), .. } = prewarm {
            let track = Layout::progress(layout.services[2]);
            self.d.rounded(cx, track, alpha(fg, 0.12), 1.0);
            let done = rect(track.pos.x, track.pos.y, track.size.x * progress as f64, track.size.y);
            self.d.rounded(cx, done, if running { rgb(48, 176, 100) } else { alpha(fg, 0.35) }, 1.0);
        }

        let footer = layout.footer;
        self.d.separator(cx, footer, fg, 0.10);
        let middle = footer.pos.y + (footer.size.y * 0.5).round();
        let badge = rect(footer.pos.x, middle - 14.0, 78.0, 28.0);
        self.d.icon_centered(cx, Ico::Lock, rect(badge.pos.x, badge.pos.y, 22.0, 28.0), 14.0, muted);
        self.d.label_elided(cx, rect(badge.pos.x + 24.0, badge.pos.y, 54.0, 28.0), false, 11.0, muted, HAlign::Left, "No vault");
        let power = rect(footer.pos.x + footer.size.x - 30.0, middle - 15.0, 30.0, 30.0);
        let power_hit = Hit::Quick(QuickAction::Panel(PanelKind::Power));
        self.control_button(cx, power, dark, self.hot == Some(power_hit));
        self.d.icon_centered(cx, Ico::Power, power, 15.0, fg);
        self.hits.push((power_hit, power));
        let settings = rect(badge.pos.x + badge.size.x + 8.0, middle - 15.0,
            (power.pos.x - badge.pos.x - badge.size.x - 16.0).max(0.0), 30.0);
        let settings_hit = Hit::Quick(QuickAction::Settings);
        self.control_button(cx, settings, dark, self.hot == Some(settings_hit));
        self.d.label_elided(cx, settings, false, 12.0, fg, HAlign::Center, "System Settings…");
        self.hits.push((settings_hit, settings));
        cx.pop_clip_rect();
    }

    /// The sheet itself: the Dock's glass, or an opaque card where
    /// transparency is reduced or there is nothing to blur.
    fn control_center_sheet(&mut self, cx: &mut Cx2d, card: Rect, dark: bool, backdrop: Option<gauss_view::GaussBlurSnapshot>) {
        let tint = if dark { rgb(34, 34, 40) } else { rgb(236, 236, 240) };
        if let (Some(snapshot), Some(mut glass)) = (backdrop, self.control_glass.borrow_mut::<gauss_view::GaussRoundedView>()) {
            let edge = if dark { 1.0 } else { 0.0 };
            let vars = &mut glass.draw_bg.draw_vars;
            vars.set_dyn_instance(cx, id!(tint_color), &[tint.x, tint.y, tint.z, 1.0]);
            vars.set_dyn_instance(cx, id!(fallback_color), &[tint.x, tint.y, tint.z, 1.0]);
            vars.set_dyn_instance(cx, id!(border_color), &[edge, edge, edge, 1.0]);
            vars.set_dyn_instance(cx, id!(border_alpha), &[if dark { 0.14 } else { 0.12 }]);
            vars.set_uniform(cx, id!(tint_alpha), &[if dark { 0.70 } else { 0.66 }]);
            glass.draw_surface_with_backdrop(cx, card, Some(snapshot), 1.0);
            return;
        }
        self.d.rounded(cx, rect(card.pos.x, card.pos.y + 5.0, card.size.x, card.size.y), alpha(rgb(0, 0, 0), 0.18), 18.0);
        self.d.rounded(cx, rect(card.pos.x - 0.5, card.pos.y - 0.5, card.size.x + 1.0, card.size.y + 1.0),
            if dark { rgb(78, 78, 84) } else { rgb(200, 200, 206) }, 16.5);
        self.d.rounded(cx, card, tint, 16.0);
    }

    /// An inner card: a soft fill inside a hairline rim.
    fn control_card(&mut self, cx: &mut Cx2d, r: Rect, dark: bool, hot: bool) {
        let (fill, rim) = if dark {
            (alpha(rgb(255, 255, 255), if hot { 0.14 } else { 0.08 }), alpha(rgb(255, 255, 255), 0.11))
        } else {
            (alpha(rgb(255, 255, 255), if hot { 0.82 } else { 0.58 }), alpha(rgb(255, 255, 255), 0.95))
        };
        self.d.rounded(cx, rect(r.pos.x, r.pos.y + 1.0, r.size.x, r.size.y), alpha(rgb(0, 0, 0), 0.07), INNER_RADIUS);
        let chrome = &mut self.d.chrome;
        chrome.color = fill;
        chrome.radius = INNER_RADIUS;
        chrome.bevel = 0.0;
        chrome.border_color = rim;
        chrome.border_color_end = alpha(rim, rim.w * 0.5);
        chrome.border_angle = 90.0;
        chrome.border_width = 0.75;
        chrome.draw_abs(cx, r);
    }

    fn control_button(&mut self, cx: &mut Cx2d, r: Rect, dark: bool, hot: bool) {
        let strength = match (dark, hot) {
            (true, false) => 0.10, (true, true) => 0.18,
            (false, false) => 0.65, (false, true) => 0.95,
        };
        self.d.rounded(cx, r, alpha(rgb(255, 255, 255), strength), 8.0);
    }

    fn control_chip(&mut self, cx: &mut Cx2d, chip: Rect, icon: Ico, on: bool, accent: Vec4f, fg: Vec4f) {
        let radius = (chip.size.y * 0.5) as f32;
        self.d.rounded(cx, chip, if on { accent } else { alpha(fg, 0.11) }, radius);
        self.d.icon_centered(cx, icon, chip, 15.0f64.min(chip.size.y), if on { rgb(255, 255, 255) } else { fg });
    }

    /// A title over its status, centred together in `r`.
    fn control_caption(&mut self, cx: &mut Cx2d, r: Rect, title: &str, detail: &str, fg: Vec4f, muted: Vec4f) {
        let top = r.pos.y + ((r.size.y - 29.0) * 0.5).floor();
        self.d.label_elided(cx, rect(r.pos.x, top, r.size.x, 16.0), true, 12.0, fg, HAlign::Left, title);
        self.d.label_elided(cx, rect(r.pos.x, top + 15.0, r.size.x, 14.0), false, 10.0, muted, HAlign::Left, detail);
    }

    #[allow(clippy::too_many_arguments)]
    fn control_slider(&mut self, cx: &mut Cx2d, card: Rect, title: &str, icon: Ico, hit: Hit, value: Option<f64>, dark: bool) {
        self.control_card(cx, card, dark, false);
        let fg = if dark { rgb(255, 255, 255) } else { rgb(29, 29, 31) };
        let pill = Layout::pill(card);
        let title_row = rect(pill.pos.x + 2.0, card.pos.y + 3.0, pill.size.x, (pill.pos.y - card.pos.y - 5.0).max(0.0));
        self.d.label_elided(cx, title_row, true, 12.0, fg, HAlign::Left, title);
        let radius = (pill.size.y * 0.5) as f32;
        self.d.rounded(cx, pill, alpha(fg, if dark { 0.16 } else { 0.11 }), radius);
        if let Some(value) = value {
            let width = pill.size.y + (pill.size.x - pill.size.y).max(0.0) * value.clamp(0.0, 1.0);
            let face = if dark { rgb(235, 235, 240) } else { rgb(255, 255, 255) };
            self.d.rounded(cx, rect(pill.pos.x, pill.pos.y, width, pill.size.y), alpha(rgb(0, 0, 0), 0.12), radius);
            self.d.rounded(cx, rect(pill.pos.x + 0.5, pill.pos.y + 0.5, width - 1.0, pill.size.y - 1.0), face, radius);
        }
        let slot = rect(pill.pos.x, pill.pos.y, pill.size.y, pill.size.y);
        let ink = if value.is_some() { rgb(70, 70, 76) } else { alpha(fg, 0.45) };
        self.d.icon_centered(cx, icon, slot, 14.0, ink);
        if value.is_some() {
            if hit == Hit::VolumeSlider { self.hits.push((Hit::MuteToggle, slot)); }
            self.hits.push((hit, pill));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn control_service(&mut self, cx: &mut Cx2d, card: Rect, icon: Ico, title: &str, status: &str, on: bool,
        button: Option<(&str, Hit)>, dark: bool) {
        self.control_card(cx, card, dark, false);
        let fg = if dark { rgb(255, 255, 255) } else { rgb(29, 29, 31) };
        let side = 28.0f64.min(card.size.y - 8.0);
        let chip = rect(card.pos.x + 9.0, card.pos.y + ((card.size.y - side) * 0.5).floor(), side, side);
        self.control_chip(cx, chip, icon, on, rgb(48, 176, 100), fg);
        let mut right = card.pos.x + card.size.x - 8.0;
        if let Some((label, hit)) = button {
            let r = rect(right - 72.0, card.pos.y + ((card.size.y - 26.0) * 0.5).floor(), 72.0, 26.0);
            self.control_button(cx, r, dark, self.hot == Some(hit));
            self.d.label_elided(cx, r, false, 12.0, fg, HAlign::Center, label);
            self.hits.push((hit, r));
            right = r.pos.x - 8.0;
        }
        let text = rect(chip.pos.x + side + 8.0, card.pos.y, (right - chip.pos.x - side - 8.0).max(0.0), card.size.y);
        self.control_caption(cx, text, title, status, fg, alpha(fg, 0.62));
    }
}

#[cfg(target_os = "linux")]
fn wifi_row_state(
    have_snapshot: bool,
    snap: &crate::shell::wifi_linux::WifiSnapshot,
    network: Hit,
    connected: bool,
    link: String,
) -> (Hit, bool, String) {
    if !have_snapshot || snap.is_unmanaged() {
        return (network, connected, link);
    }
    match snap.usable_radio() {
        Some(on) if snap.can_power => (
            Hit::Wifi(WifiHit::Power),
            on,
            if on { "On".to_string() } else { "Off".to_string() },
        ),
        // A radio without a switch: which network it is on.
        Some(_) => (
            network,
            snap.connected.is_some(),
            snap.connected_name().unwrap_or("Not connected").to_string(),
        ),
        None => {
            let detail = if snap.unavailable.is_none()
                && snap.radio == crate::shell::wifi_linux::RadioState::NoDevice
            {
                "No adapter"
            } else {
                "Unavailable"
            };
            (network, false, detail.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn unavailable_wifi_does_not_show_ethernet_as_lit_wifi() {
        use crate::shell::wifi_linux::{RadioState, WifiSnapshot};
        let network = Hit::Quick(QuickAction::Panel(PanelKind::Network));
        let no_adapter = WifiSnapshot { radio: RadioState::NoDevice, ..Default::default() };
        assert_eq!(
            wifi_row_state(true, &no_adapter, network, true, "Connected".into()),
            (network, false, "No adapter".into()),
        );
        let missing_fw = WifiSnapshot {
            unavailable: Some("Missing firmware".into()),
            radio: RadioState::NoDevice,
            ..Default::default()
        };
        assert_eq!(
            wifi_row_state(true, &missing_fw, network, true, "Connected".into()),
            (network, false, "Unavailable".into()),
        );
        let unmanaged = WifiSnapshot::unmanaged();
        assert_eq!(
            wifi_row_state(true, &unmanaged, network, true, "Connected".into()),
            (network, true, "Connected".into()),
        );
    }

    #[test]
    fn the_card_hangs_under_its_item_and_its_parts_stay_inside() {
        let screen = rect(0.0, 0.0, 1440.0, 900.0);
        let card = Layout::card_rect(rect(1330.0, 0.0, 30.0, 28.0), screen);
        assert_eq!((card.size.x, card.size.y, card.pos.y), (336.0, 540.0, 36.0));
        assert!(card.pos.x + card.size.x <= 1432.0);
        for screen in [screen, rect(0.0, 0.0, 640.0, 360.0)] {
            let l = Layout::new(Layout::card_rect(Rect::default(), screen));
            let inside = |r: Rect| r.pos.x >= l.card.pos.x && r.pos.y >= l.card.pos.y
                && r.pos.x + r.size.x <= l.card.pos.x + l.card.size.x
                && r.pos.y + r.size.y <= l.card.pos.y + l.card.size.y;
            assert!(l.links.into_iter().chain(l.toggles).chain(l.sliders).chain(l.services)
                .chain([l.connectivity, l.footer, Layout::progress(l.services[2])]).all(inside));
        }
        let pill = Layout::pill(Layout::new(card).sliders[0]);
        assert_eq!(pill.size.y, 24.0);
        assert_eq!(Layout::pill_value(pill, pill.pos.x), 0.0);
        assert_eq!(Layout::pill_value(pill, pill.pos.x + pill.size.x), 1.0);
    }
}
