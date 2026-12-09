//! The chrome for camera, microphone and sound, following the active tab:
//! - the prompt card under the omnibox when a page asks for the camera or microphone
//!   (Block, Allow once, Always allow; Esc dismisses, a tab switch hides it until the tab is back);
//! - the red `CAM` / `MIC` pill in the omnibox while the page captures, with its Stop button
//!   (ends the capture at once and forgets the site's grant);
//! - the audio chip ("Audio on" / "Muted") and the ⋮ menu's WebAudio, mute and reset entries.
#![forbid(unsafe_code)]

use crate::media_perm::{PromptChoice, TabMedia};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let PromptButton = ButtonFlatter{
        height: 28
        padding: Inset{left: 12 right: 12 top: 0 bottom: 0}
        draw_text +: {
            color: mod.browser_theme.omnibox_ring
            color_hover: mod.browser_theme.omnibox_ring
            text_style: theme.font_regular{font_size: 9.2}
        }
        draw_bg +: {
            border_radius: 14.0
            border_size: 1.0
            border_color: mod.browser_theme.menu_divider
            color: #00000000
            color_hover: mod.browser_theme.menu_hover
            color_down: mod.browser_theme.menu_down
            color_focus: #00000000
        }
    }

    // The red pill in the omnibox while the page uses the camera or microphone.
    mod.widgets.MediaCapturePill = RoundedView{
        visible: false
        width: Fit
        height: 22
        margin: Inset{top: 5}
        flow: Right
        align: Align{x: 0.0 y: 0.5}
        padding: Inset{left: 9 right: 3 top: 0 bottom: 0}
        spacing: 6
        draw_bg +: {color: #xD93025 border_radius: 11.0}
        media_capture_label := Label{
            text: "● CAM"
            draw_text +: {color: #xFFFFFF text_style: theme.font_bold{font_size: 8.5}}
        }
        media_capture_stop := ButtonFlatter{
            text: "Stop"
            height: 16
            padding: Inset{left: 7 right: 7 top: 0 bottom: 0}
            draw_text +: {color: #xFFFFFF color_hover: #xFFFFFF text_style: theme.font_regular{font_size: 8.2}}
            draw_bg +: {
                border_radius: 8.0
                border_size: 0.0
                color: #xFFFFFF33
                color_hover: #xFFFFFF55
                color_down: #xFFFFFF77
                color_focus: #xFFFFFF33
            }
        }
    }

    // The omnibox's audio chip, styled like the 3D pill.
    mod.widgets.MediaAudioChip = ButtonFlatter{
        visible: false width: Fit height: 22 margin: Inset{top: 5} padding: Inset{left: 9 right: 9} text: "Audio on"
        draw_text +: {color: mod.browser_theme.toolbar_icon color_hover: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 8.5}}
        draw_bg +: {border_radius: 11.0 border_size: 0.0 color: mod.browser_theme.omnibox_chip_bg color_hover: mod.browser_theme.omnibox_chip_hover color_down: mod.browser_theme.omnibox_chip_hover color_focus: mod.browser_theme.omnibox_chip_bg}
    }

    // The prompt card, anchored under the omnibox's left end.
    mod.widgets.MediaPromptLayer = View{
        width: Fill
        height: Fill
        flow: Right
        align: Align{x: 0.0 y: 0.0}
        padding: Inset{top: 40 left: 132 right: 0 bottom: 0}
        media_prompt := RoundedShadowView{
            visible: false
            width: 360
            height: Fit
            flow: Down
            spacing: 6
            padding: Inset{top: 16 bottom: 14 left: 18 right: 14}
            draw_bg +: {
                color: mod.browser_theme.menu_bg
                border_radius: 8.0
                border_size: 1.0
                border_color: mod.browser_theme.menu_border
                shadow_color: mod.browser_theme.menu_shadow
                shadow_radius: 16.0
                shadow_offset: vec2(0.0, 4.0)
            }
            media_prompt_title := Label{
                width: Fill
                text: ""
                draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 10.2}}
            }
            View{
                width: Fill
                height: Fit
                flow: Right
                align: Align{x: 0.0 y: 0.5}
                padding: Inset{top: 2 bottom: 8}
                spacing: 6
                media_prompt_dot := RoundedView{width: 8 height: 8 draw_bg +: {color: #xD93025 border_radius: 4.0}}
                media_prompt_devices := Label{
                    text: "Camera · Microphone"
                    draw_text +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_regular{font_size: 9.2}}
                }
            }
            View{
                width: Fill
                height: Fit
                flow: Right
                align: Align{x: 1.0 y: 0.5}
                spacing: 8
                media_prompt_block := PromptButton{text: "Block"}
                media_prompt_once := PromptButton{text: "Allow once"}
                media_prompt_always := PromptButton{
                    text: "Always allow"
                    draw_text +: {color: #xFFFFFF color_hover: #xFFFFFF}
                    draw_bg +: {
                        border_size: 0.0
                        color: mod.browser_theme.omnibox_ring
                        color_hover: mod.browser_theme.omnibox_ring
                        color_down: mod.browser_theme.omnibox_ring
                        color_focus: mod.browser_theme.omnibox_ring
                    }
                }
            }
        }
    }
}

/// What a press in the media chrome asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaUiCommand {
    Prompt(PromptChoice),
    /// Stop & revoke the active tab's camera and microphone.
    StopCapture,
    ToggleWebAudio,
    ToggleMute,
    /// Forget the active tab's site's camera and microphone decisions.
    ResetSite,
}

fn set_text(cx: &mut Cx, button: &ButtonRef, text: &str) {
    if button.text() != text { button.set_text(cx, text); }
}

/// Shows the active tab's media state; `None` under Chromium, which has its own.
pub fn sync(cx: &mut Cx, ui: &WidgetRef, media: Option<&TabMedia>) {
    let default = TabMedia::default();
    let m = media.unwrap_or(&default);
    let (cam, mic) = (m.capture.camera_active, m.capture.mic_active);
    let pill_text = match (cam, mic) { (true, true) => "● CAM · MIC", (true, false) => "● CAM", (false, true) => "● MIC", _ => "" };
    let pill = ui.view(cx, ids!(media_capture_pill));
    let label = ui.label(cx, ids!(media_capture_label));
    if !pill_text.is_empty() && label.text() != pill_text { label.set_text(cx, pill_text); }
    let chip = ui.button(cx, ids!(audio_chip));
    if let Some(text) = m.audio.chip() { set_text(cx, &chip, text); }
    if pill.visible() != !pill_text.is_empty() || chip.visible() != m.audio.chip().is_some() {
        pill.set_visible(cx, !pill_text.is_empty());
        chip.set_visible(cx, m.audio.chip().is_some());
        ui.view(cx, ids!(omnibox_frame)).redraw(cx);
    }

    let entries = [
        (ids!(menu_toggle_audio), m.audio.web_audio_menu()),
        (ids!(menu_mute_tab), media.map(|_| m.audio.mute_menu().to_string())),
        (ids!(menu_media_reset), m.reset_site.as_ref().map(|_| "Reset camera & microphone".to_string())),
    ];
    for (path, text) in entries {
        let item = ui.button(cx, path);
        if let Some(text) = &text { set_text(cx, &item, text); }
        if item.visible() != text.is_some() { item.set_visible(cx, text.is_some()); }
    }

    let card = ui.view(cx, ids!(media_prompt));
    if let Some(p) = &m.prompt {
        let title = ui.label(cx, ids!(media_prompt_title));
        if title.text() != p.title() { title.set_text(cx, &p.title()); }
        let devices = match (p.video, p.audio) { (true, true) => "Camera · Microphone", (true, false) => "Camera", _ => "Microphone" };
        let line = ui.label(cx, ids!(media_prompt_devices));
        if line.text() != devices { line.set_text(cx, devices); }
    }
    if card.visible() != m.prompt.is_some() {
        card.set_visible(cx, m.prompt.is_some());
        ui.redraw(cx);
    }
}

/// Whether the prompt card is up (Esc dismisses it).
pub fn prompt_open(cx: &Cx, ui: &WidgetRef) -> bool {
    ui.view(cx, ids!(media_prompt)).visible()
}

/// The press in the media chrome, if any.
pub fn command(cx: &mut Cx, ui: &WidgetRef, actions: &Actions) -> Option<MediaUiCommand> {
    let pressed = |cx: &mut Cx, path| ui.button(cx, path).clicked(actions);
    if pressed(cx, ids!(media_prompt_block)) { return Some(MediaUiCommand::Prompt(PromptChoice::Block)); }
    if pressed(cx, ids!(media_prompt_once)) { return Some(MediaUiCommand::Prompt(PromptChoice::AllowOnce)); }
    if pressed(cx, ids!(media_prompt_always)) { return Some(MediaUiCommand::Prompt(PromptChoice::AlwaysAllow)); }
    if pressed(cx, ids!(media_capture_stop)) { return Some(MediaUiCommand::StopCapture); }
    if pressed(cx, ids!(menu_toggle_audio)) { return Some(MediaUiCommand::ToggleWebAudio); }
    if pressed(cx, ids!(menu_mute_tab)) { return Some(MediaUiCommand::ToggleMute); }
    if pressed(cx, ids!(menu_media_reset)) { return Some(MediaUiCommand::ResetSite); }
    if pressed(cx, ids!(audio_chip)) {
        // "Muted" unmutes; "Audio on" turns the site's WebAudio off, as the 3D pill does.
        let muted = ui.button(cx, ids!(audio_chip)).text() == "Muted";
        return Some(if muted { MediaUiCommand::ToggleMute } else { MediaUiCommand::ToggleWebAudio });
    }
    None
}
