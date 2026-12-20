//! AI OS & Privacy: the AI Hub, what sites and apps may use, and the Linux
//! virtual machine's isolation.

use super::hardware::{Card, Press, Row, BLUE, GRAY, GREEN, ORANGE};
use makepad_wm_api::os_settings::*;

fn hub(status: &HardwareStatus) -> Vec<Row> {
    let Some(hub) = &status.ai_hub else {
        return vec![Row::new("AI Hub").note("Not reported.").pill("Unknown", GRAY)];
    };
    let head = Row::new("AI Hub").note("Local and fleet image models.");
    let mut rows = vec![if hub.connected {
        head.pill("Connected", GREEN)
    } else {
        head.pill("Offline", ORANGE)
    }];
    if hub.models.is_empty() {
        rows.push(Row::new("Installed models").note("No installed model has been reported."));
    }
    rows.extend(hub.models.iter().map(|m| Row::new(m.clone()).note("Installed")));
    rows
}

fn permissions(status: &HardwareStatus) -> Vec<Row> {
    match &status.permissions {
        None => vec![Row::new("Camera, microphone, location and AI access")
            .note("This desktop does not report saved permissions yet.")],
        Some(list) if list.is_empty() => vec![Row::new("No site or app has been given access.")],
        Some(list) => list
            .iter()
            .map(|p| {
                Row::new(p.origin.clone())
                    .note(p.grants.join(" \u{00b7} "))
                    .buttons(vec![("Revoke", Press::Send(HardwareAction::RevokeOrigin(p.origin.clone())))])
            })
            .collect(),
    }
}

fn sandbox(status: &HardwareStatus) -> Row {
    let row = Row::new("Linux virtual machine");
    match &status.sandbox {
        None => row.note("No virtual machine is reported.").pill("Unavailable", GRAY),
        Some(vm) => row.note(vm.isolation.clone()).pill(
            if vm.active { "Active" } else { "Idle" },
            if vm.active { BLUE } else { GRAY },
        ),
    }
}

pub fn cards(status: &HardwareStatus) -> Vec<Card> {
    vec![
        Card::new("card_hub", "AI Hub", hub(status)),
        Card::new("card_permissions", "App & Browser Permissions", permissions(status)),
        Card::new("card_sandbox", "Linux Sandbox", vec![sandbox(status)]),
    ]
}
