//! Desktop & Dock: the shelf, the desktop's icons and windows, and the
//! pointer.

use super::{Model, Out};
use makepad_wm_api::os_settings::*;
use makepad_widgets::*;

const POSITIONS: [DockPosition; 3] = [DockPosition::Left, DockPosition::Bottom, DockPosition::Right];
const SORTS: [DesktopSort; 5] = [
    DesktopSort::Name,
    DesktopSort::Kind,
    DesktopSort::DateModified,
    DesktopSort::Size,
    DesktopSort::Manual,
];

const DOCK_SWITCHES: [LiveId; 5] = [
    live_id!(dock_magnify),
    live_id!(dock_hide),
    live_id!(dock_dots),
    live_id!(desk_icons),
    live_id!(desk_snap),
];

fn switch_value(s: &OsSettings, id: LiveId) -> bool {
    let d = &s.desktop_dock;
    match id {
        id if id == live_id!(dock_magnify) => d.dock_magnification,
        id if id == live_id!(dock_hide) => d.dock_auto_hide,
        id if id == live_id!(dock_dots) => d.show_running_dots,
        id if id == live_id!(desk_icons) => d.show_desktop_icons,
        id if id == live_id!(desk_snap) => d.window_snap_enabled,
        id if id == live_id!(motion) => s.appearance.reduce_motion,
        id if id == live_id!(mouse_natural) => s.input.natural_scroll_mouse,
        id if id == live_id!(pad_natural) => s.input.natural_scroll_touchpad,
        _ => s.input.tap_to_click,
    }
}

fn dock_patch(s: &OsSettings) -> Out {
    Out::Command(OsSettingsCommand::Patch(OsSettingsPatch {
        desktop_dock: Some(s.desktop_dock.clone()),
        ..Default::default()
    }))
}

pub fn sync(view: &View, cx: &mut Cx, model: &Model) {
    let d = &model.settings.desktop_dock;
    view.slider(cx, ids!(dock_size)).set_value(cx, d.dock_icon_size as f64);
    view.slider(cx, ids!(icon_size)).set_value(cx, d.desktop_icon_size as f64);
    if let Some(at) = POSITIONS.iter().position(|p| *p == d.dock_position) {
        view.segmented_control(cx, ids!(dock_position)).set_selected(cx, at);
    }
    if let Some(at) = SORTS.iter().position(|p| *p == d.desktop_sort) {
        view.drop_down(cx, ids!(desk_sort)).set_selected_item(cx, at);
    }
    for id in DOCK_SWITCHES.into_iter().chain([live_id!(motion), live_id!(mouse_natural), live_id!(pad_natural), live_id!(tap_click)]) {
        view.widget(cx, &[id]).check_box(cx, ids!(toggle)).set_active(cx, switch_value(&model.settings, id), Animate::No);
    }
}

pub fn actions(view: &View, cx: &mut Cx, actions: &Actions, model: &mut Model) -> Vec<Out> {
    let mut out = Vec::new();
    // Sliders are sent once, when let go: every change is written to disk.
    if let Some(value) = view.slider(cx, ids!(dock_size)).end_slide(actions) {
        model.settings.desktop_dock.dock_icon_size = value.round() as u16;
        out.push(dock_patch(&model.settings));
    }
    if let Some(value) = view.slider(cx, ids!(icon_size)).end_slide(actions) {
        model.settings.desktop_dock.desktop_icon_size = value.round() as u16;
        out.push(dock_patch(&model.settings));
    }
    if let Some(&position) = view.segmented_control(cx, ids!(dock_position)).selected(actions).and_then(|at| POSITIONS.get(at)) {
        model.settings.desktop_dock.dock_position = position;
        out.push(dock_patch(&model.settings));
    }
    if let Some(&sort) = view.drop_down(cx, ids!(desk_sort)).changed(actions).and_then(|at| SORTS.get(at)) {
        model.settings.desktop_dock.desktop_sort = sort;
        out.push(dock_patch(&model.settings));
    }
    for id in DOCK_SWITCHES {
        let Some(on) = view.widget(cx, &[id]).check_box(cx, ids!(toggle)).changed(actions) else { continue };
        let d = &mut model.settings.desktop_dock;
        if id == live_id!(dock_hide) {
            d.dock_auto_hide = on;
            out.push(Out::Command(OsSettingsCommand::SetDockAutoHide(on)));
            continue;
        }
        match id {
            id if id == live_id!(dock_magnify) => d.dock_magnification = on,
            id if id == live_id!(dock_dots) => d.show_running_dots = on,
            id if id == live_id!(desk_icons) => d.show_desktop_icons = on,
            _ => d.window_snap_enabled = on,
        }
        out.push(dock_patch(&model.settings));
    }
    if let Some(on) = view.widget(cx, ids!(motion)).check_box(cx, ids!(toggle)).changed(actions) {
        model.settings.appearance.reduce_motion = on;
        out.push(Out::Command(OsSettingsCommand::SetReduceMotion(on)));
    }
    for (id, touchpad) in [(live_id!(mouse_natural), false), (live_id!(pad_natural), true)] {
        if let Some(on) = view.widget(cx, &[id]).check_box(cx, ids!(toggle)).changed(actions) {
            let input = &mut model.settings.input;
            if touchpad {
                input.natural_scroll_touchpad = on;
            } else {
                input.natural_scroll_mouse = on;
            }
            out.push(Out::Command(OsSettingsCommand::SetNaturalScroll { touchpad, on }));
        }
    }
    if let Some(on) = view.widget(cx, ids!(tap_click)).check_box(cx, ids!(toggle)).changed(actions) {
        model.settings.input.tap_to_click = on;
        out.push(Out::Command(OsSettingsCommand::SetTapToClick(on)));
    }
    out
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    mod.widgets.DesktopDockPage = View{
        width: Fill height: Fit
        flow: Down spacing: 8
        card_dock_heading := SettingsHeading{text: "Dock"}
        card_dock := SettingsCard{
            SettingsRow{
                SettingsText{text: "Size"}
                dock_size := Slider{width: 200 min: 36.0 max: 72.0 step: 1.0 text: ""}
            }
            SettingsRule{}
            dock_magnify := SettingsSwitchRow{title.text: "Magnification"}
            SettingsRule{}
            SettingsRow{
                SettingsText{text: "Position on screen"}
                dock_position := SegmentedControl{options: ["Left" "Bottom" "Right"]}
            }
            SettingsRule{}
            dock_hide := SettingsSwitchRow{title.text: "Automatically hide the Dock"}
            SettingsRule{}
            dock_dots := SettingsSwitchRow{title.text: "Show indicators for running apps"}
        }
        card_desktop_heading := SettingsHeading{text: "Desktop & Windows"}
        card_desktop := SettingsCard{
            desk_icons := SettingsSwitchRow{title.text: "Show desktop icons"}
            SettingsRule{}
            SettingsRow{
                SettingsText{text: "Icon size"}
                icon_size := Slider{width: 200 min: 48.0 max: 96.0 step: 1.0 text: ""}
            }
            SettingsRule{}
            SettingsRow{
                SettingsText{text: "Sort icons by"}
                desk_sort := DropDown{width: 176 labels: ["Name" "Kind" "Date Modified" "Size" "Manual"]}
            }
            SettingsRule{}
            desk_snap := SettingsSwitchRow{title.text: "Window snapping"}
            SettingsRule{}
            motion := SettingsSwitchRow{title.text: "Reduce motion in window animations"}
        }
        card_input_heading := SettingsHeading{text: "Mouse & Trackpad"}
        card_input := SettingsCard{
            mouse_natural := SettingsSwitchRow{title.text: "Mouse natural scrolling"}
            SettingsRule{}
            pad_natural := SettingsSwitchRow{title.text: "Trackpad natural scrolling"}
            SettingsRule{}
            tap_click := SettingsSwitchRow{title.text: "Tap to click"}
        }
        dock_note := SettingsNote{
            text: "All of these are saved. Dock size, auto-hide, motion and the pointer apply now; the others apply as the desktop learns them."
        }
    }
}
