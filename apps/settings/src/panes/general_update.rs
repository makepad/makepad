//! General & Updates: the machine, its time zone, software updates, power and crash reports.

use super::hardware::{Card, Control, Press, Row, Switch, BLUE, GRAY};
use makepad_wm_api::os_settings::*;

fn about(about: &AboutStatus) -> Vec<Row> {
    let mut rows = vec![Row::new("MakepadOS").note(format!("Version {}", about.version))];
    rows.push(Row::new("System").note(format!("{} \u{00b7} {}", about.system, about.arch)));
    if let Some(board) = &about.board {
        rows.push(Row::new("Machine").note(board.clone()));
    }
    if let Some(slot) = &about.boot_slot {
        rows.push(Row::new("Boot slot").pill(format!("Slot {slot}"), BLUE));
    }
    rows
}

/// A power button, then the same one asking to be sure.
fn power_row(title: &str, verb: &'static str, sure: &'static str, action: HardwareAction, confirm: Option<&HardwareAction>) -> Row {
    let row = Row::new(title);
    if confirm == Some(&action) {
        row.note("Open apps will close.").buttons(vec![(sure, Press::Send(action)), ("Cancel", Press::Back)])
    } else {
        row.buttons(vec![(verb, Press::Ask(action))])
    }
}

/// The crash reports the desktop keeps, each its full text with its summary on the first
/// line; `open` is the one shown in full.
fn crashes(reports: &Option<Vec<String>>, open: Option<usize>) -> Vec<Row> {
    let head = Row::new("Crash reports");
    let Some(reports) = reports else {
        return vec![head.note("Crash reports are not reported by this desktop.")];
    };
    if reports.is_empty() {
        return vec![head.note("No crash since the last ones were cleared.").pill("0", GRAY)];
    }
    let mut rows = vec![head
        .note("Kept from earlier boots until they are cleared.")
        .pill(reports.len().to_string(), BLUE)
        .buttons(vec![("Clear All", Press::Send(HardwareAction::ClearCrashes))])];
    for (at, text) in reports.iter().enumerate() {
        let (summary, detail) = text.split_once('\n').unwrap_or((text, ""));
        let row = Row::new(summary.trim());
        let copy = ("Copy", Press::Copy(text.clone()));
        rows.push(if open == Some(at) {
            row.note(detail.trim_end()).buttons(vec![("Hide", Press::Show(None)), copy])
        } else {
            row.buttons(vec![("View\u{2026}", Press::Show(Some(at))), copy])
        });
    }
    rows
}

pub fn cards(status: &HardwareStatus, auto_update: bool, confirm: Option<&HardwareAction>, crash: Option<usize>, now: i64) -> Vec<Card> {
    let mut updates = vec![Row::new("Check for updates automatically").control(Control::Switch(Switch::AutoUpdate, auto_update))];
    updates.push(if status.can_check_update {
        Row::new("Software update").buttons(vec![("Check Now", Press::Send(HardwareAction::CheckForUpdate))])
    } else {
        Row::new("Software update").note("This desktop cannot check for an update from here yet.")
    });

    let power = &status.power;
    let mut power_rows = Vec::new();
    if let Some(percent) = power.battery_pct {
        power_rows.push(Row::new("Battery").note(if power.charging { "Charging" } else { "On battery" }).pill(format!("{percent}%"), GRAY));
    }
    power_rows.push(Row::new("Screen dim & sleep").note("This desktop has no dim or sleep timers yet."));
    if power.can_restart {
        power_rows.push(power_row("Restart this machine", "Restart\u{2026}", "Restart Now", HardwareAction::Restart, confirm));
    }
    if power.can_shut_down {
        power_rows.push(power_row("Shut down this machine", "Shut Down\u{2026}", "Shut Down Now", HardwareAction::ShutDown, confirm));
    }
    if !power.can_restart && !power.can_shut_down {
        power_rows.push(Row::new("Restart and shut down").note("Not available from this desktop yet; use the system's own controls."));
    }

    vec![
        Card::new("card_about", "About This Machine", about(&status.about)),
        super::time_zone::card(status.time_zone.as_deref(), now),
        Card::new("card_updates", "Software Update", updates),
        Card::new("card_power", "Power & Sleep", power_rows),
        Card::new("card_crashes", "Crash Reports", crashes(&status.crashes, crash)),
    ]
}
