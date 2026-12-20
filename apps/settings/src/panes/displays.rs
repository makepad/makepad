//! Displays: the monitors, their modes, the desktop's scale, brightness and
//! Night Light, and the question after a mode is tried.

use super::hardware::{Card, Control, Knob, Press, Row, Switch, BLUE, GRAY};
use makepad_wm_api::os_settings::*;

const SCALES: [u32; 8] = [100, 125, 150, 175, 200, 225, 250, 300];

fn mode_of(display: &DisplayRow) -> String {
    let mut text = format!("{}\u{d7}{}", display.width, display.height);
    if display.refresh_hz > 0 {
        text.push_str(&format!(" \u{00b7} {} Hz", display.refresh_hz));
    }
    text
}

fn resolution_row(display: &DisplayRow) -> Row {
    let current = format!("{}x{}@{}", display.width, display.height, display.refresh_hz);
    let selected = display.modes.iter().position(|m| *m == current).unwrap_or(0);
    Row::new("Resolution").control(Control::Choice {
        labels: display.modes.iter().map(|m| m.replace('x', "\u{d7}").replace('@', " \u{00b7} ") + " Hz").collect(),
        selected,
        actions: display.modes.iter().map(|m| HardwareAction::SetDisplayMode { output: display.id.clone(), mode: m.clone() }).collect(),
    })
}

fn scale_row(display: &DisplayStatus) -> Option<Row> {
    let now = display.scale_pct?;
    if !display.can_scale {
        return Some(Row::new("Scale").note("Set by the system this desktop runs on.").pill(format!("{now}%"), GRAY));
    }
    let mut steps = SCALES.to_vec();
    if let Err(at) = steps.binary_search(&now) {
        steps.insert(at, now);
    }
    Some(Row::new("Scale").control(Control::Choice {
        labels: steps.iter().map(|s| format!("{s}%")).collect(),
        selected: steps.iter().position(|s| *s == now).unwrap_or(0),
        actions: steps.iter().map(|s| HardwareAction::SetDisplayScale(*s)).collect(),
    }))
}

pub fn cards(status: &HardwareStatus) -> Vec<Card> {
    // nothing reported reads as a desktop with nothing to adjust
    let none = DisplayStatus::default();
    let display = status.display.as_ref().unwrap_or(&none);
    let mut cards = Vec::new();
    if let Some(seconds) = display.revert_seconds {
        cards.push(Card::new(
            "card_confirm",
            "Confirm",
            vec![Row::new("Keep these display settings?")
                .note(format!("The previous ones come back in {seconds} s."))
                .buttons(vec![
                    ("Keep", Press::Send(HardwareAction::KeepDisplay)),
                    ("Revert", Press::Send(HardwareAction::RevertDisplay)),
                ])],
        ));
    }
    let mut monitors = Vec::new();
    for shown in &display.displays {
        let mut row = Row::new(shown.name.clone()).note(mode_of(shown));
        if !shown.enabled {
            row = row.pill("Off", GRAY);
        } else if shown.primary {
            row = row.pill("Primary", BLUE);
        }
        monitors.push(row);
        if !shown.modes.is_empty() {
            monitors.push(resolution_row(shown));
        }
    }
    if monitors.is_empty() {
        monitors.push(Row::new("No display is reported."));
    }
    monitors.extend(scale_row(display));
    cards.push(Card::new("card_monitors", "Displays", monitors));

    let mut light = Vec::new();
    if let Some(value) = display.brightness_pct {
        light.push(Row::new("Brightness").control(Control::Slider(Knob::Brightness, value)));
    }
    if let Some(on) = display.night_light {
        light.push(Row::new("Night Light").note("Warmer colours in the evening.").control(Control::Switch(Switch::NightLight, on)));
    }
    if let Some(value) = display.night_warmth_pct {
        light.push(Row::new("Warmth").control(Control::Slider(Knob::Warmth, value)));
    }
    if light.is_empty() {
        light.push(Row::new("Brightness and Night Light").note("Not adjustable from here on this desktop yet."));
    }
    cards.push(Card::new("card_light", "Brightness & Night Light", light));
    cards
}
