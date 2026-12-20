//! Sound: the output and input devices with their levels.

use super::hardware::{Card, Control, Knob, Row, Switch};
use makepad_wm_api::os_settings::*;

fn device_row(title: &str, devices: &[AudioRow], pick: fn(String) -> HardwareAction) -> Row {
    if devices.is_empty() {
        return Row::new(title).note("This desktop does not list the devices; the system's choice is used.");
    }
    Row::new(title).control(Control::Choice {
        labels: devices.iter().map(|d| d.name.clone()).collect(),
        selected: devices.iter().position(|d| d.selected).unwrap_or(0),
        actions: devices.iter().map(|d| pick(d.id.clone())).collect(),
    })
}

fn level(rows: &mut Vec<Row>, title: &str, knob: Knob, value: Option<u32>) {
    if let Some(value) = value {
        rows.push(Row::new(title).control(Control::Slider(knob, value)));
    }
}

pub fn cards(status: &HardwareStatus) -> Vec<Card> {
    let none = AudioStatus::default();
    let audio = status.audio.as_ref().unwrap_or(&none);
    let mut output = vec![device_row("Output device", &audio.outputs, HardwareAction::SelectOutput)];
    level(&mut output, "Output volume", Knob::OutputVolume, audio.output_volume);
    if let Some(muted) = audio.output_muted {
        output.push(Row::new("Mute output").control(Control::Switch(Switch::OutputMute, muted)));
    }
    let mut input = vec![device_row("Input device", &audio.inputs, HardwareAction::SelectInput)];
    level(&mut input, "Input level", Knob::InputVolume, audio.input_volume);
    if let Some(muted) = audio.input_muted {
        input.push(Row::new("Mute microphone").control(Control::Switch(Switch::InputMute, muted)));
    }
    let mut alerts = Vec::new();
    level(&mut alerts, "Alert volume", Knob::AlertVolume, audio.alert_volume);
    if alerts.is_empty() {
        alerts.push(Row::new("Alert volume").note("Alerts play at the output volume."));
    }
    vec![
        Card::new("card_output", "Output", output),
        Card::new("card_input", "Input", input),
        Card::new("card_alerts", "Alerts", alerts),
    ]
}
