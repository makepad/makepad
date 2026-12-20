//! Control Center & Menu Bar: where each status module shows, the clock and
//! how the bar behaves.

use super::{Model, Out};
use makepad_wm_api::os_settings::*;
use makepad_widgets::*;

const CHOICES: [MenuBarVisibility; 4] = [
    MenuBarVisibility::Always,
    MenuBarVisibility::WhenActive,
    MenuBarVisibility::ControlCenterOnly,
    MenuBarVisibility::Hidden,
];

fn modules() -> [(LiveId, MenuBarModule); 16] {
    use MenuBarModule as M;
    [
        (live_id!(mod_network), M::Network),
        (live_id!(mod_bluetooth), M::Bluetooth),
        (live_id!(mod_sound), M::Sound),
        (live_id!(mod_battery), M::Battery),
        (live_id!(mod_displays), M::Displays),
        (live_id!(mod_desk_link), M::DeskLink),
        (live_id!(mod_ai_hub), M::AiHub),
        (live_id!(mod_devhub), M::Devhub),
        (live_id!(mod_temps), M::Temps),
        (live_id!(mod_gamepad), M::Gamepad),
        (live_id!(mod_prewarm), M::O3Prewarm),
        (live_id!(mod_vault), M::VaultLock),
        (live_id!(mod_perf), M::PerfHud),
        (live_id!(mod_weather), M::Weather),
        (live_id!(mod_keyboard), M::KeyboardLayout),
        (live_id!(mod_printers), M::Printers),
    ]
}

type Switch = (LiveId, fn(&OsSettings) -> bool);

fn switches() -> [Switch; 9] {
    [
        (live_id!(clock_24h), |s| s.menu_bar.clock.use_24h),
        (live_id!(clock_weekday), |s| s.menu_bar.clock.show_weekday),
        (live_id!(clock_date), |s| s.menu_bar.clock.show_date),
        (live_id!(clock_seconds), |s| s.menu_bar.clock.show_seconds),
        (live_id!(clock_week), |s| s.menu_bar.clock.show_week_number),
        (live_id!(bar_auto_hide), |s| s.menu_bar.auto_hide_menu_bar),
        (live_id!(battery_percent), |s| s.menu_bar.battery_percentage),
        (live_id!(reduce_transparency), |s| s.appearance.reduce_transparency),
        (live_id!(reduce_motion_bar), |s| s.appearance.reduce_motion),
    ]
}

/// Flips one switch and says what to send.
fn flip(model: &mut Model, id: LiveId, on: bool) -> Option<Out> {
    let s = &mut model.settings;
    let clock = |f: fn(&mut ClockFormatSettings, bool), s: &mut OsSettings| {
        f(&mut s.menu_bar.clock, on);
        OsSettingsCommand::SetClock(s.menu_bar.clock.clone())
    };
    let command = if id == live_id!(clock_24h) {
        clock(|c, on| c.use_24h = on, s)
    } else if id == live_id!(clock_weekday) {
        clock(|c, on| c.show_weekday = on, s)
    } else if id == live_id!(clock_date) {
        clock(|c, on| c.show_date = on, s)
    } else if id == live_id!(clock_seconds) {
        clock(|c, on| c.show_seconds = on, s)
    } else if id == live_id!(clock_week) {
        clock(|c, on| c.show_week_number = on, s)
    } else if id == live_id!(bar_auto_hide) {
        s.menu_bar.auto_hide_menu_bar = on;
        OsSettingsCommand::Patch(OsSettingsPatch { menu_bar: Some(s.menu_bar.clone()), ..Default::default() })
    } else if id == live_id!(battery_percent) {
        s.menu_bar.battery_percentage = on;
        OsSettingsCommand::SetBatteryPercentage(on)
    } else if id == live_id!(reduce_transparency) {
        s.appearance.reduce_transparency = on;
        OsSettingsCommand::SetReduceTransparency(on)
    } else if id == live_id!(reduce_motion_bar) {
        s.appearance.reduce_motion = on;
        OsSettingsCommand::SetReduceMotion(on)
    } else {
        return None;
    };
    Some(Out::Command(command))
}

pub fn sync(view: &View, cx: &mut Cx, model: &Model) {
    for (id, module) in modules() {
        let at = CHOICES.iter().position(|c| *c == model.settings.menu_bar.visibility(module)).unwrap_or(0);
        view.widget(cx, &[id]).drop_down(cx, ids!(choice)).set_selected_item(cx, at);
    }
    for (id, get) in switches() {
        view.widget(cx, &[id]).check_box(cx, ids!(toggle)).set_active(cx, get(&model.settings), Animate::No);
    }
}

pub fn actions(view: &View, cx: &mut Cx, actions: &Actions, model: &mut Model) -> Vec<Out> {
    let mut out = Vec::new();
    for (id, module) in modules() {
        if let Some(at) = view.widget(cx, &[id]).drop_down(cx, ids!(choice)).changed(actions) {
            let Some(&visibility) = CHOICES.get(at) else { continue };
            model.settings.menu_bar.set_visibility(module, visibility);
            out.push(Out::Command(OsSettingsCommand::SetMenuBar { module, visibility }));
        }
    }
    for (id, _) in switches() {
        if let Some(on) = view.widget(cx, &[id]).check_box(cx, ids!(toggle)).changed(actions) {
            out.extend(flip(model, id, on));
        }
    }
    out
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let ModuleRow = SettingsRow{
        title := SettingsText{}
        choice := DropDown{
            width: 176
            labels: ["Always" "When Active" "Control Center Only" "Hidden"]
        }
    }

    mod.widgets.MenuBarPage = View{
        width: Fill height: Fit
        flow: Down spacing: 8
        card_modules_heading := SettingsHeading{text: "Show in Menu Bar"}
        card_modules := SettingsCard{
            mod_network := ModuleRow{title.text: "Wi-Fi & Network"}
            SettingsRule{}
            mod_bluetooth := ModuleRow{title.text: "Bluetooth"}
            SettingsRule{}
            mod_sound := ModuleRow{title.text: "Sound"}
            SettingsRule{}
            mod_battery := ModuleRow{title.text: "Battery"}
            SettingsRule{}
            mod_displays := ModuleRow{title.text: "Displays"}
            SettingsRule{}
            mod_desk_link := ModuleRow{title.text: "Desk Link"}
            SettingsRule{}
            mod_ai_hub := ModuleRow{title.text: "AI Hub"}
            SettingsRule{}
            mod_devhub := ModuleRow{title.text: "Devhub"}
            SettingsRule{}
            mod_temps := ModuleRow{title.text: "Thermals"}
            SettingsRule{}
            mod_gamepad := ModuleRow{title.text: "Gamepads & Peripherals"}
            SettingsRule{}
            mod_prewarm := ModuleRow{title.text: "Relax O3 Pre-warm"}
            SettingsRule{}
            mod_vault := ModuleRow{title.text: "Vault Lock"}
            SettingsRule{}
            mod_perf := ModuleRow{title.text: "Performance HUD"}
            SettingsRule{}
            mod_weather := ModuleRow{title.text: "Weather"}
            SettingsRule{}
            mod_keyboard := ModuleRow{title.text: "Keyboard Layout"}
            SettingsRule{}
            mod_printers := ModuleRow{title.text: "Printers"}
        }
        card_clock_heading := SettingsHeading{text: "Clock"}
        card_clock := SettingsCard{
            clock_24h := SettingsSwitchRow{title.text: "24-hour clock"}
            SettingsRule{}
            clock_weekday := SettingsSwitchRow{title.text: "Show weekday"}
            SettingsRule{}
            clock_date := SettingsSwitchRow{title.text: "Show date"}
            SettingsRule{}
            clock_seconds := SettingsSwitchRow{title.text: "Show seconds"}
            SettingsRule{}
            clock_week := SettingsSwitchRow{title.text: "Show week number"}
        }
        card_access_heading := SettingsHeading{text: "Menu Bar"}
        card_access := SettingsCard{
            bar_auto_hide := SettingsSwitchRow{title.text: "Auto-hide Menu Bar"}
            SettingsRule{}
            battery_percent := SettingsSwitchRow{title.text: "Show battery percentage"}
            SettingsRule{}
            reduce_transparency := SettingsSwitchRow{title.text: "Reduce transparency"}
            SettingsRule{}
            reduce_motion_bar := SettingsSwitchRow{title.text: "Reduce motion"}
        }
    }
}
