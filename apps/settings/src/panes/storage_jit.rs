//! Storage & JIT: what is on the drives, the compile cache and its
//! pre-warm, and the encrypted vault.

use super::hardware::{Card, Control, Press, Row, BLUE, GRAY, GREEN, ORANGE};
use makepad_wm_api::os_settings::*;

pub fn bytes(n: u64) -> String {
    let (value, unit) = match n {
        n if n >= 1_000_000_000_000 => (n as f64 / 1e12, "TB"),
        n if n >= 1_000_000_000 => (n as f64 / 1e9, "GB"),
        n => (n as f64 / 1e6, "MB"),
    };
    format!("{value:.1} {unit}")
}

fn storage(status: &HardwareStatus) -> Vec<Row> {
    let mut rows = Vec::new();
    for volume in status.volumes.iter().flatten() {
        let note = match (volume.used_bytes, volume.total_bytes) {
            (Some(used), Some(total)) => format!("{} \u{00b7} {} of {} used", volume.path, bytes(used), bytes(total)),
            _ => format!("{} \u{00b7} size not reported", volume.path),
        };
        let mut row = Row::new(volume.label.clone()).note(note);
        if volume.can_eject {
            row = row.buttons(vec![("Safe Eject", Press::Send(HardwareAction::Eject(volume.path.clone())))]);
        }
        rows.push(row);
        if let (Some(used), Some(total @ 1..)) = (volume.used_bytes, volume.total_bytes) {
            rows.push(Row::new("").control(Control::Progress(used as f64 / total as f64)));
        }
    }
    if rows.is_empty() {
        rows.push(Row::new("Drives").note("No drive is reported."));
    }
    if let Some(jit) = &status.jit {
        rows.push(cache(jit));
    }
    rows
}

fn cache(jit: &JitStatus) -> Row {
    let size = jit.cache_size.clone().unwrap_or_else(|| "Measuring\u{2026}".into());
    let row = Row::new("Relax cache");
    let row = match &jit.clear {
        None => return row.note(size),
        Some(CacheClear::Running) => return row.note("Clearing\u{2026}").pill("Clearing", BLUE),
        Some(CacheClear::Ready) => row.note(size),
        Some(CacheClear::Done) => row.note(format!("{size} \u{00b7} cleared: apps compile again when opened. The desktop keeps its own code.")),
        Some(CacheClear::Reclaiming) => row.note(format!("{size} \u{00b7} cleared: apps compile again when opened. Files in use by the desktop and open apps go later.")),
        Some(CacheClear::Failed(why)) => row.note(format!("{size} \u{00b7} not cleared: {why}")),
    };
    row.buttons(vec![("Clear Cache", Press::Send(HardwareAction::ClearCache))])
}

fn prewarm(status: &HardwareStatus) -> Vec<Row> {
    let Some(warm) = status.jit.as_ref().and_then(|j| j.prewarm.as_ref()) else {
        return vec![Row::new("Full-O3 pre-warm").note("Only MakepadOS running under Relax pre-warms apps.").pill("Unavailable", GRAY)];
    };
    let send = |c| Press::Send(HardwareAction::Prewarm(c));
    let (badge, color, buttons) = match warm.state {
        PrewarmState::Idle => ("Idle", GRAY, vec![("Pre-warm All Apps", send(PrewarmControl::Start))]),
        PrewarmState::Running => ("Running", BLUE, vec![("Pause", send(PrewarmControl::Pause)), ("Cancel", send(PrewarmControl::Cancel))]),
        PrewarmState::Paused => ("Paused", ORANGE, vec![("Resume", send(PrewarmControl::Resume)), ("Cancel", send(PrewarmControl::Cancel))]),
    };
    let mut rows = vec![Row::new("Full-O3 pre-warm")
        .note(format!("{} of {} compiled \u{00b7} {} cached", warm.done, warm.total, warm.cached))
        .pill(badge, color)
        .buttons(buttons)];
    if warm.total > 0 {
        rows.push(Row::new("").control(Control::Progress(warm.done as f64 / warm.total as f64)));
    }
    rows
}

fn vault(status: &HardwareStatus) -> Row {
    let row = Row::new("Encrypted vault (/secrets)");
    match status.vault {
        None => row.note("This desktop has no vault.").pill("Unavailable", GRAY),
        Some(VaultStatus::Uninitialized) => row
            .note("No vault has been created yet: choose its passphrase.")
            .pill("Not set up", GRAY)
            .control(Control::Passphrase("Set Up")),
        Some(VaultStatus::Locked) => row
            .note("Type its passphrase to read its secrets.")
            .pill("Locked", GREEN)
            .control(Control::Passphrase("Unlock")),
        Some(VaultStatus::Unlocked) => row
            .note("Secrets can be read until it is locked.")
            .pill("Unlocked", ORANGE)
            .buttons(vec![("Lock Now", Press::Send(HardwareAction::LockVault))]),
    }
}

pub fn cards(status: &HardwareStatus) -> Vec<Card> {
    vec![
        Card::new("card_storage", "Storage", storage(status)),
        Card::new("card_prewarm", "Relax O3 Pre-warm", prewarm(status)),
        Card::new("card_vault", "Vault", vec![vault(status)]),
    ]
}
