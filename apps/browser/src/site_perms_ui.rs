//! The site permissions card: a press on the omnibox's page-info chip shows, for the active
//! tab's site, what it may use (3D graphics, WebAudio, camera, microphone, clipboard read) and
//! lets the person change each or reset them all. Native engine only; Chromium has its own.
//!
//! A press on a row's state: 3D and WebAudio switch between Allowed and Blocked (the tab reloads,
//! as with the omnibox pills); camera and microphone go back to Ask (a live capture ends at
//! once); clipboard read switches between Allowed and Ask. "Reset permissions" puts every row
//! back to its default.
#![forbid(unsafe_code)]

use crate::native_chrome_ux::{classify_url_security, http_host, PageSecurity};
use crate::media_perm::PromptChoice;
use crate::native_backend::NativeBackend;
use crate::tabs::TabId;
use makepad_web_renderer::wt::rtc::{MediaDeviceKind, PermissionScope};
use makepad_web_renderer::{wt, WebSurface};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let PermRow = View{
        visible: false
        width: Fill
        height: 32
        flow: Right
        align: Align{x: 0.0 y: 0.5}
        padding: Inset{left: 16 right: 10 top: 0 bottom: 0}
    }
    let PermName = Label{
        width: Fill
        text: ""
        draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 9.6}}
    }
    let PermButton = ButtonFlatter{
        height: 24
        padding: Inset{left: 10 right: 10 top: 0 bottom: 0}
        draw_text +: {
            color: mod.browser_theme.omnibox_ring
            color_hover: mod.browser_theme.omnibox_ring
            text_style: theme.font_regular{font_size: 9.0}
        }
        draw_bg +: {
            border_radius: 12.0
            border_size: 1.0
            border_color: mod.browser_theme.menu_divider
            color: #00000000
            color_hover: mod.browser_theme.menu_hover
            color_down: mod.browser_theme.menu_down
            color_focus: #00000000
        }
    }

    // The card, anchored under the omnibox's page-info chip.
    mod.widgets.SitePermsLayer = View{
        width: Fill
        height: Fill
        flow: Right
        align: Align{x: 0.0 y: 0.0}
        padding: Inset{top: 40 left: 96 right: 0 bottom: 0}
        site_perms := RoundedShadowView{
            visible: false
            width: 320
            height: Fit
            flow: Down
            padding: Inset{top: 12 bottom: 10 left: 0 right: 0}
            draw_bg +: {
                color: mod.browser_theme.menu_bg
                border_radius: 8.0
                border_size: 1.0
                border_color: mod.browser_theme.menu_border
                shadow_color: mod.browser_theme.menu_shadow
                shadow_radius: 16.0
                shadow_offset: vec2(0.0, 4.0)
            }
            View{
                width: Fill
                height: Fit
                padding: Inset{left: 16 right: 16 top: 0 bottom: 4}
                site_perms_title := Label{
                    width: Fill
                    text: ""
                    draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_bold{font_size: 10.2}}
                }
            }
            MpMenuDivider{}
            PermRow{
                visible: true
                site_security := PermName{}
            }
            PermRow{
                visible: true
                site_cookie_count := PermName{}
                site_clear_cookies := PermButton{text: "Clear site cookies"}
            }
            perm_web3d := PermRow{
                PermName{text: "3D graphics"}
                perm_web3d_state := PermButton{text: "Blocked"}
            }
            perm_web_audio := PermRow{
                PermName{text: "WebAudio"}
                perm_web_audio_state := PermButton{text: "Blocked"}
            }
            perm_camera := PermRow{
                PermName{text: "Camera"}
                perm_camera_state := PermButton{text: "Ask"}
            }
            perm_mic := PermRow{
                PermName{text: "Microphone"}
                perm_mic_state := PermButton{text: "Ask"}
            }
            perm_clipboard := PermRow{
                PermName{text: "Clipboard read"}
                perm_clipboard_state := PermButton{text: "Ask"}
            }
            MpMenuDivider{}
            View{
                width: Fill
                height: Fit
                flow: Right
                align: Align{x: 1.0 y: 0.5}
                padding: Inset{left: 16 right: 10 top: 2 bottom: 0}
                site_perms_reset := PermButton{text: "Reset permissions"}
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermKind {
    Web3d,
    WebAudio,
    Camera,
    Microphone,
    ClipboardRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermState {
    Allowed,
    Blocked,
    Ask,
}

impl PermState {
    pub fn label(self) -> &'static str {
        match self { Self::Allowed => "Allowed", Self::Blocked => "Blocked", Self::Ask => "Ask" }
    }
}

/// The state a row starts in, and goes back to on "Reset permissions".
pub fn default_state(kind: PermKind) -> PermState {
    match kind { PermKind::Web3d | PermKind::WebAudio => PermState::Blocked, _ => PermState::Ask }
}

/// What a press on a row in `state` changes it to; `None` when there is nothing to change.
pub fn pressed(kind: PermKind, state: PermState) -> Option<PermState> {
    match (kind, state) {
        (PermKind::Web3d | PermKind::WebAudio, PermState::Allowed) => Some(PermState::Blocked),
        (PermKind::Web3d | PermKind::WebAudio, _) => Some(PermState::Allowed),
        (PermKind::Camera | PermKind::Microphone, PermState::Ask) => None,
        (PermKind::Camera | PermKind::Microphone, _) => Some(PermState::Ask),
        (PermKind::ClipboardRead, PermState::Allowed) => Some(PermState::Ask),
        (PermKind::ClipboardRead, _) => Some(PermState::Allowed),
    }
}

/// One site's permissions, the rows its engine and flags let the person change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SitePerms {
    pub host: String,
    pub security: PageSecurity,
    pub cookie_count: usize,
    pub rows: Vec<(PermKind, PermState)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SitePermsCommand {
    Press(PermKind),
    ResetAll,
    ClearCookies,
}

fn media_kind(kind: PermKind) -> Option<MediaDeviceKind> {
    match kind { PermKind::Camera => Some(MediaDeviceKind::VideoInput), PermKind::Microphone => Some(MediaDeviceKind::AudioInput), _ => None }
}

impl NativeBackend {
    /// The active tab's site permissions; `None` for a page without a real origin.
    pub fn site_perms(&self, id: TabId) -> Option<SitePerms> {
        let origin = self.tab_origin(id)?;
        let on_off = |on: bool| if on { PermState::Allowed } else { PermState::Blocked };
        let mut rows = Vec::new();
        if cfg!(feature = "web-3d") && self.web3d.policy == wt::WebGpuPolicy::PromptPerOrigin {
            rows.push((PermKind::Web3d, on_off(self.web3d.is_allowed(&origin))));
        }
        let (audio_policy, audio_store) = &self.web_audio;
        if cfg!(feature = "audio") && *audio_policy == wt::WebAudioPolicy::PromptPerOrigin {
            rows.push((PermKind::WebAudio, on_off(audio_store.is_allowed(*audio_policy, &origin))));
        }
        if cfg!(feature = "rtc") && self.rtc.0.capture {
            for kind in [PermKind::Camera, PermKind::Microphone] {
                let state = match media_kind(kind).and_then(|k| self.rtc.1.get(&origin, k)) {
                    Some(PermissionScope::AllowOrigin) => PermState::Allowed,
                    Some(PermissionScope::Denied) => PermState::Blocked,
                    _ => PermState::Ask,
                };
                rows.push((kind, state));
            }
        }
        rows.push((PermKind::ClipboardRead, if self.clipboard.is_granted(&origin) { PermState::Allowed } else { PermState::Ask }));
        let host = http_host(&origin)?;
        Some(SitePerms { host: host.to_owned(), security: classify_url_security(&origin),
            cookie_count: self.cookie_count_for_host(host), rows })
    }

    /// A press on the card, for the active tab's site.
    pub fn site_perm_command(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, command: SitePermsCommand) {
        let Some(origin) = self.tab_origin(id) else { return };
        if command == SitePermsCommand::ClearCookies {
            if let Some(host) = http_host(&origin) { self.clear_cookies_for_host(host); }
            self.mark_changed();
            return;
        }
        // A request that waits was made under the decisions the reset takes back.
        if command == SitePermsCommand::ResetAll { self.respond_media_permission(cx, surface, id, PromptChoice::Dismiss); }
        let Some(perms) = self.site_perms(id) else { return };
        let changes: Vec<(PermKind, PermState)> = perms.rows.iter().filter_map(|&(kind, state)| match command {
            SitePermsCommand::Press(k) if k == kind => pressed(kind, state).map(|to| (kind, to)),
            SitePermsCommand::ResetAll => (state != default_state(kind)).then(|| (kind, default_state(kind))),
            SitePermsCommand::Press(_) | SitePermsCommand::ClearCookies => None,
        }).collect();
        let mut reload = false;
        for (kind, to) in changes {
            match kind {
                PermKind::Web3d => { self.web3d.toggle(&origin); reload = true; }
                PermKind::WebAudio => {
                    if to == PermState::Allowed { self.web_audio.1.allow_origin(origin.clone()) } else { self.web_audio.1.revoke_origin(&origin) }
                    reload = true;
                }
                PermKind::Camera => self.revoke_capture_to_ask(cx, surface, id, true, false),
                PermKind::Microphone => self.revoke_capture_to_ask(cx, surface, id, false, true),
                PermKind::ClipboardRead => self.clipboard.set_granted(&origin, to == PermState::Allowed),
            }
        }
        if reload { self.command(cx, surface, id, wt::PageCommand::Reload); }
        self.mark_changed();
    }
}

/// Each permission's row on the card and the button in it.
const ROWS: [(PermKind, LiveId, LiveId); 5] = [
    (PermKind::Web3d, id!(perm_web3d), id!(perm_web3d_state)),
    (PermKind::WebAudio, id!(perm_web_audio), id!(perm_web_audio_state)),
    (PermKind::Camera, id!(perm_camera), id!(perm_camera_state)),
    (PermKind::Microphone, id!(perm_mic), id!(perm_mic_state)),
    (PermKind::ClipboardRead, id!(perm_clipboard), id!(perm_clipboard_state)),
];

pub fn is_open(cx: &Cx, ui: &WidgetRef) -> bool {
    ui.view(cx, ids!(site_perms)).visible()
}

pub fn close(cx: &mut Cx, ui: &WidgetRef) {
    let card = ui.view(cx, ids!(site_perms));
    if card.visible() { card.set_visible(cx, false); ui.redraw(cx); }
}

/// Whether `abs` is on the page-info chip or on the address warning beside it.
pub fn on_page_info(cx: &Cx, ui: &WidgetRef, abs: Vec2d) -> bool {
    let warning = ui.widget(cx, ids!(address_warning));
    let inside = |area: Area| area.is_valid(cx) && area.rect(cx).contains(abs);
    inside(ui.view(cx, ids!(omnibox_badge)).area()) || warning.visible() && inside(warning.area())
}

/// A press at `abs`: on the page-info chip or the address warning it opens the card (when the tab has a site) or closes
/// it; anywhere else outside the card it closes it. Whether the card opened or closed.
pub fn handle_press(cx: &mut Cx, ui: &WidgetRef, abs: Vec2d, available: bool) -> bool {
    let inside = |cx: &Cx, area: Area| area.is_valid(cx) && area.rect(cx).contains(abs);
    let on_badge = on_page_info(cx, ui, abs);
    let mut card = ui.view(cx, ids!(site_perms));
    let open = card.visible();
    let want = if on_badge { !open && available } else if open && !inside(cx, card.area()) { false } else { return false };
    if want == open { return false; }
    if want {
        crate::lazy_panel::ensure(cx, ui, id!(site_perms_layer));
        card = ui.view(cx, ids!(site_perms));
    }
    card.set_visible(cx, want);
    ui.redraw(cx);
    true
}

/// Shows `perms` on the card while it is open; a tab without a site closes it.
pub fn sync(cx: &mut Cx, ui: &WidgetRef, perms: Option<&SitePerms>) {
    if !is_open(cx, ui) { return; }
    let Some(perms) = perms else { return close(cx, ui) };
    let ui = &mut ui.ui(cx);
    ui.text(id!(site_perms_title), &perms.host).text(id!(site_security), perms.security.label());
    ui.text(id!(site_cookie_count), format_args!("Site cookies · {}", perms.cookie_count)).enable(id!(site_clear_cookies), perms.cookie_count != 0);
    for (kind, row, state) in ROWS {
        let shown = perms.rows.iter().find(|(k, _)| *k == kind).map(|(_, s)| *s);
        if ui.at(row).visible() != shown.is_some() { ui.show(row, shown.is_some()); ui.root().redraw(ui.cx); }
        if let Some(shown) = shown { ui.text(state, shown.label()); }
    }
}

/// The press on the card, if any.
pub fn command(cx: &mut Cx, ui: &WidgetRef, actions: &Actions) -> Option<SitePermsCommand> {
    ui.clicks(cx, actions).into_iter().find_map(|id| match id {
        id!(site_clear_cookies) => Some(SitePermsCommand::ClearCookies),
        id!(site_perms_reset) => Some(SitePermsCommand::ResetAll),
        _ => ROWS.iter().find(|row| row.2 == id).map(|row| SitePermsCommand::Press(row.0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_perm_presses_and_reset_targets() {
        use PermKind::*;
        use PermState::*;
        assert_eq!((pressed(Web3d, Blocked), pressed(Web3d, Allowed)), (Some(Allowed), Some(Blocked)), "3D switches");
        assert_eq!((pressed(WebAudio, Blocked), pressed(WebAudio, Allowed)), (Some(Allowed), Some(Blocked)), "WebAudio switches");
        assert_eq!((pressed(Camera, Allowed), pressed(Camera, Blocked), pressed(Camera, Ask)), (Some(Ask), Some(Ask), None),
            "camera goes back to Ask, never to a lasting block");
        assert_eq!(pressed(Microphone, Blocked), Some(Ask));
        assert_eq!((pressed(ClipboardRead, Ask), pressed(ClipboardRead, Allowed)), (Some(Allowed), Some(Ask)), "clipboard read switches");
        assert_eq!(ROWS.map(|row| default_state(row.0)), [Blocked, Blocked, Ask, Ask, Ask], "defaults: off and asking");
        assert_eq!(Allowed.label(), "Allowed");
    }
}
