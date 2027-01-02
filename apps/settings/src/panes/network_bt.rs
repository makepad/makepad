//! Network & Bluetooth: the links and Wi-Fi, Bluetooth devices, and who is
//! viewing this desktop over Desk Link.

use super::hardware::{Card, Control, Press, Row, Switch, BLUE, GRAY, GREEN, ORANGE};
use makepad_wm_api::os_settings::*;

fn network(status: &HardwareStatus) -> Vec<Row> {
    let Some(net) = &status.network else {
        return vec![Row::new("Network").note("The network is not reported.").pill("Unknown", GRAY)];
    };
    let mut rows = Vec::new();
    let head = Row::new("Network");
    rows.push(match net.online {
        Some(true) => head.pill("Connected", GREEN),
        Some(false) => head.pill("Offline", ORANGE),
        None => head.pill("Unknown", GRAY),
    });
    for link in &net.interfaces {
        let kind = if link.wireless { "Wi-Fi" } else { "Ethernet" };
        rows.push(Row::new(format!("{kind} ({})", link.name)).note(if link.ipv4.is_empty() {
            "No IPv4 address".to_string()
        } else {
            format!("IPv4 {}", link.ipv4)
        }));
    }
    if net.wifi_on.is_some() || net.ssid.is_some() {
        let mut note = match &net.ssid {
            Some(ssid) => format!("Joined {ssid}"),
            None => "Not joined to a network".to_string(),
        };
        if let Some(signal) = net.signal_dbm {
            note.push_str(&format!(" \u{00b7} {signal} dBm"));
        }
        let row = Row::new("Wi-Fi").note(note);
        rows.push(match net.wifi_on {
            Some(on) => row.control(Control::Switch(Switch::Wifi, on)),
            None => row.pill("Connected", GREEN),
        });
    }
    rows
}

fn bluetooth(status: &HardwareStatus) -> Vec<Row> {
    let Some(bt) = &status.bluetooth else {
        return vec![Row::new("Bluetooth").note("No Bluetooth adapter is reported.").pill("Unavailable", GRAY)];
    };
    let head = Row::new("Bluetooth");
    let mut rows = vec![if bt.can_toggle {
        head.control(Control::Switch(Switch::Bluetooth, bt.on))
    } else {
        head.note("Switched by the system this desktop runs on.")
            .pill(if bt.on { "On" } else { "Off" }, if bt.on { BLUE } else { GRAY })
    }];
    for device in &bt.devices {
        let (label, on) = if device.connected { ("Disconnect", false) } else { ("Connect", true) };
        let state = if device.connected {
            "Connected"
        } else if device.paired {
            "Paired"
        } else {
            "Found nearby"
        };
        rows.push(Row::new(device.name.clone()).note(state).buttons(vec![(
            label,
            Press::Send(HardwareAction::ConnectBluetooth { id: device.id.clone(), on }),
        )]));
    }
    rows
}

fn desk_link(status: &HardwareStatus) -> Vec<Row> {
    let Some(link) = &status.desk_link else {
        return vec![Row::new("Desk Link").note("Not part of this build.").pill("Unavailable", GRAY)];
    };
    let head = Row::new("Desk Link").note(format!("Port {} \u{00b7} {}", link.port, link.codec));
    let mut rows = vec![if link.can_toggle {
        head.control(Control::Switch(Switch::DeskLink, link.enabled))
    } else {
        head.pill(if link.enabled { "Enabled" } else { "Off" }, if link.enabled { GREEN } else { GRAY })
    }];
    if link.viewers.is_empty() {
        rows.push(Row::new("Active viewers").note("Nobody is viewing this desktop."));
    }
    for viewer in &link.viewers {
        rows.push(Row::new(viewer.name.clone()).note("Viewing this desktop").buttons(vec![(
            "Disconnect",
            Press::Send(HardwareAction::DisconnectViewer(viewer.session)),
        )]));
    }
    rows
}

pub fn cards(status: &HardwareStatus) -> Vec<Card> {
    vec![
        Card::new("card_network", "Network", network(status)),
        Card::new("card_bluetooth", "Bluetooth", bluetooth(status)),
        Card::new("card_desklink", "Remote Desktop", desk_link(status)),
    ]
}
