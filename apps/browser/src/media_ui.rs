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



/// Shows the active tab's media state; `None` under Chromium, which has its own.
pub fn sync(cx: &mut Cx, ui: &WidgetRef, media: Option<&TabMedia>) {
    let default = TabMedia::default();
    let m = media.unwrap_or(&default);
    if m.prompt.is_some() { crate::lazy_panel::ensure(cx, ui, id!(media_prompt_layer)); }
    let prompting = prompt_open(cx, ui);
    let (cam, mic) = (m.capture.camera_active, m.capture.mic_active);
    let pill_text = match (cam, mic) { (true, true) => "● CAM · MIC", (true, false) => "● CAM", (false, true) => "● MIC", _ => "" };
    let ui = &mut ui.ui(cx);
    let (pill, chip) = (!pill_text.is_empty(), m.audio.chip());
    if ui.at(id!(media_capture_pill)).visible() != pill || ui.at(id!(audio_chip)).visible() != chip.is_some() {
        ui.at(id!(omnibox_frame)).redraw(ui.cx);
    }
    ui.show(id!(media_capture_pill), pill).text_or_hide(id!(audio_chip), chip);
    if pill { ui.text(id!(media_capture_label), pill_text); }

    ui.text_or_hide(id!(menu_toggle_audio), m.audio.web_audio_menu());
    ui.text_or_hide(id!(menu_mute_tab), media.map(|_| m.audio.mute_menu()));
    ui.text_or_hide(id!(menu_media_reset), m.reset_site.as_ref().map(|_| "Reset camera & microphone"));

    if let Some(p) = &m.prompt {
        let devices = match (p.video, p.audio) { (true, true) => "Camera · Microphone", (true, false) => "Camera", _ => "Microphone" };
        ui.text(id!(media_prompt_title), p.title()).text(id!(media_prompt_devices), devices);
    }
    if prompting != m.prompt.is_some() {
        ui.show(id!(media_prompt), m.prompt.is_some());
        ui.root().redraw(ui.cx);
    }
}

/// Whether the prompt card is up (Esc dismisses it).
pub fn prompt_open(cx: &Cx, ui: &WidgetRef) -> bool {
    ui.view(cx, ids!(media_prompt)).visible()
}

/// The press in the media chrome, if any.
pub fn command(cx: &mut Cx, ui: &WidgetRef, actions: &Actions) -> Option<MediaUiCommand> {
    ui.clicks(cx, actions).into_iter().find_map(|id| Some(match id {
        id!(media_prompt_block) => MediaUiCommand::Prompt(PromptChoice::Block),
        id!(media_prompt_once) => MediaUiCommand::Prompt(PromptChoice::AllowOnce),
        id!(media_prompt_always) => MediaUiCommand::Prompt(PromptChoice::AlwaysAllow),
        id!(media_capture_stop) => MediaUiCommand::StopCapture,
        id!(menu_mute_tab) => MediaUiCommand::ToggleMute,
        id!(menu_media_reset) => MediaUiCommand::ResetSite,
        // "Muted" unmutes; "Audio on" turns the site's WebAudio off, as the 3D pill does.
        id!(audio_chip) if ui.button(cx, ids!(audio_chip)).text() == "Muted" => MediaUiCommand::ToggleMute,
        id!(menu_toggle_audio) | id!(audio_chip) => MediaUiCommand::ToggleWebAudio,
        _ => return None,
    }))
}
