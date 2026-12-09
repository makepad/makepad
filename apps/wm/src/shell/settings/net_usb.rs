#![forbid(unsafe_code)]
//! Network (Ethernet / Wi-Fi / WireGuard / DHCP / DNS) and USB & Storage
//! (`/mnt/usb*` safe-eject + live MIDI / Gamepad / Webcam inventory) tabs.

use makepad_shell_kit::ui::{cut_top, inset, rect, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, darker, rgb, CtrlState, ShellTokens};
use makepad_widgets::*;

use super::backend::SettingsCommand;
use super::model::{
    EjectState, MountedUsbDrive, NetInterfaceState, NetKind, NetworkSettingsState, UsbPeripheral,
    UsbStorageSettingsState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetUsbHit {
    RefreshNetwork,
    ToggleWireGuard(usize),
    RefreshUsb,
    EjectDrive(usize),
}

#[allow(clippy::too_many_arguments)]
pub fn draw_network(
    cx: &mut Cx2d,
    d: &mut ShellDraw,
    tok: &ShellTokens,
    body: Rect,
    state: &NetworkSettingsState,
    hot: Option<NetUsbHit>,
    hits: &mut Vec<(NetUsbHit, Rect)>,
) {
    let fg = tok.popups.text;
    let mut rest = body;

    // Header: Hostname + active DNS + Refresh button.
    let (top, next) = cut_top(rest, 28.0);
    rest = cut_top(next, 8.0).1;
    let dns_str = if state.active_dns.is_empty() {
        "none".into()
    } else {
        state.active_dns.join(", ")
    };
    let summary = format!("Host: {}  ·  DNS: {}", state.hostname, dns_str);
    d.label_elided(
        cx,
        rect(top.pos.x, top.pos.y, (top.size.x - 92.0).max(40.0), top.size.y),
        true,
        tok.font.body_small,
        fg,
        HAlign::Left,
        &summary,
    );
    let ref_r = rect(top.pos.x + top.size.x - 84.0, top.pos.y + 2.0, 84.0, 24.0);
    let ref_st = if hot == Some(NetUsbHit::RefreshNetwork) {
        CtrlState::Hover
    } else {
        CtrlState::Normal
    };
    d.button(cx, ref_r, tok, ref_st, Some(Ico::Refresh), "Refresh", tok.font.caption, fg, true);
    hits.push((NetUsbHit::RefreshNetwork, ref_r));

    let (hdr, next) = cut_top(rest, 18.0);
    rest = next;
    d.section_header(cx, hdr, tok, fg, "INTERFACES");

    for (idx, nic) in state.interfaces.iter().enumerate() {
        if rest.size.y < 76.0 {
            break;
        }
        let (card, next) = cut_top(rest, 76.0);
        rest = cut_top(next, 8.0).1;
        draw_nic_card(cx, d, tok, card, nic, idx, hits);
    }
}

fn draw_nic_card(
    cx: &mut Cx2d,
    d: &mut ShellDraw,
    tok: &ShellTokens,
    card: Rect,
    nic: &NetInterfaceState,
    idx: usize,
    hits: &mut Vec<(NetUsbHit, Rect)>,
) {
    let fg = tok.popups.text;
    let ok_green = rgb(0x22, 0xC5, 0x5E);
    let accent = if nic.link_up { ok_green } else { darker(fg, 1.8) };

    d.bordered(cx, card, alpha(fg, 0.03), alpha(fg, 0.16), alpha(fg, 0.16), 0.0, 1.0);
    let inner = inset(card, 8.0);
    let (row1, next) = cut_top(inner, 22.0);
    let (row2, row3) = cut_top(next, 18.0);

    // Row 1: status dot + iface name + kind + link speed/SSID/WG toggle.
    let dot_r = rect(row1.pos.x, row1.pos.y + 6.0, 8.0, 8.0);
    d.solid(cx, dot_r, accent);

    let title = format!("{} ({})", nic.name, nic.kind.label());
    d.label_elided(
        cx,
        rect(row1.pos.x + 14.0, row1.pos.y, 180.0, row1.size.y),
        true,
        tok.font.body,
        fg,
        HAlign::Left,
        &title,
    );

    if nic.kind == NetKind::WireGuard {
        let toggle_at = dvec2(row1.pos.x + row1.size.x - 44.0, row1.pos.y);
        let tr = d.toggle_switch(cx, toggle_at, tok, nic.link_up, fg);
        hits.push((NetUsbHit::ToggleWireGuard(idx), tr));
    } else {
        let status = match (nic.kind, nic.link_up) {
            (NetKind::Ethernet, true) => nic
                .link_speed_mbps
                .map_or("Link Up".into(), |s| format!("{} Mbps", s)),
            (NetKind::Wifi, true) => {
                let ssid = nic.wifi_ssid.as_deref().unwrap_or("Connected");
                match nic.wifi_signal_dbm {
                    Some(dbm) => format!("{} ({} dBm)", ssid, dbm),
                    None => ssid.into(),
                }
            }
            _ => "Link Down".into(),
        };
        d.label_elided(
            cx,
            rect(row1.pos.x + 196.0, row1.pos.y, (row1.size.x - 196.0).max(40.0), row1.size.y),
            false,
            tok.font.body_small,
            accent,
            HAlign::Right,
            &status,
        );
    }

    // Row 2: IPv4/prefix + gateway + DHCP lease.
    let ip_txt = match &nic.ipv4 {
        Some(ip) => format!("{}/{}", ip, nic.prefix_len),
        None => "No IPv4".into(),
    };
    let gw_txt = nic
        .gateway
        .as_deref()
        .map(|g| format!(" · GW {}", g))
        .unwrap_or_default();
    let net_line = format!("{}{} · {}", ip_txt, gw_txt, nic.dhcp.describe());
    d.label_elided(cx, row2, false, tok.font.caption, darker(fg, 1.25), HAlign::Left, &net_line);

    // Row 3: MAC / WG endpoint + RX/TX counters.
    let left_meta = if nic.kind == NetKind::WireGuard {
        let ep = nic.wg_endpoint.as_deref().unwrap_or("none");
        let hs = nic
            .wg_last_handshake_secs
            .map_or("no handshake".into(), |s| format!("{}s ago", s));
        format!("{} · {} peer(s) · {}", ep, nic.wg_peers_connected, hs)
    } else {
        nic.mac
            .as_deref()
            .map(|m| format!("MAC {}", m))
            .unwrap_or_else(|| "MAC n/a".into())
    };
    let traffic = format!("RX {} · TX {}", fmt_bytes(nic.rx_bytes), fmt_bytes(nic.tx_bytes));
    d.label_elided(
        cx,
        rect(row3.pos.x, row3.pos.y, (row3.size.x - 150.0).max(40.0), row3.size.y),
        false,
        tok.font.caption,
        darker(fg, 1.45),
        HAlign::Left,
        &left_meta,
    );
    d.label(
        cx,
        rect(row3.pos.x + row3.size.x - 148.0, row3.pos.y, 148.0, row3.size.y),
        false,
        tok.font.caption,
        darker(fg, 1.45),
        HAlign::Right,
        &traffic,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_usb_storage(
    cx: &mut Cx2d,
    d: &mut ShellDraw,
    tok: &ShellTokens,
    body: Rect,
    state: &UsbStorageSettingsState,
    hot: Option<NetUsbHit>,
    hits: &mut Vec<(NetUsbHit, Rect)>,
) {
    let fg = tok.popups.text;
    let mut rest = body;

    let (hdr, next) = cut_top(rest, 24.0);
    rest = cut_top(next, 4.0).1;
    d.section_header(cx, hdr, tok, fg, "MOUNTED USB DRIVES (/mnt/usb*)");
    let ref_r = rect(hdr.pos.x + hdr.size.x - 84.0, hdr.pos.y, 84.0, 22.0);
    let ref_st = if hot == Some(NetUsbHit::RefreshUsb) {
        CtrlState::Hover
    } else {
        CtrlState::Normal
    };
    d.button(cx, ref_r, tok, ref_st, Some(Ico::Refresh), "Refresh", tok.font.caption, fg, true);
    hits.push((NetUsbHit::RefreshUsb, ref_r));

    if state.drives.is_empty() {
        let (empty_r, next) = cut_top(rest, 26.0);
        rest = next;
        d.label(cx, empty_r, false, tok.font.body_small, darker(fg, 1.4), HAlign::Left, "No USB drives mounted.");
    } else {
        for (i, drv) in state.drives.iter().enumerate() {
            if rest.size.y < 54.0 {
                break;
            }
            let (card, next) = cut_top(rest, 54.0);
            rest = cut_top(next, 6.0).1;
            draw_usb_drive_card(cx, d, tok, card, drv, i, hot, hits);
        }
    }

    let (sep, next) = cut_top(rest, 12.0);
    rest = next;
    d.separator(cx, sep, fg, 0.14);

    let (phdr, next) = cut_top(rest, 20.0);
    rest = next;
    d.section_header(cx, phdr, tok, fg, "CONNECTED USB PERIPHERALS (MIDI / GAMEPAD / WEBCAM)");

    if state.peripherals.is_empty() {
        d.label(cx, rest, false, tok.font.body_small, darker(fg, 1.4), HAlign::Left, "No USB peripherals detected.");
    } else {
        for dev in &state.peripherals {
            if rest.size.y < 30.0 {
                break;
            }
            let (row, next) = cut_top(rest, 28.0);
            rest = cut_top(next, 4.0).1;
            draw_usb_peripheral_row(cx, d, tok, row, dev);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_usb_drive_card(
    cx: &mut Cx2d,
    d: &mut ShellDraw,
    tok: &ShellTokens,
    card: Rect,
    drv: &MountedUsbDrive,
    idx: usize,
    hot: Option<NetUsbHit>,
    hits: &mut Vec<(NetUsbHit, Rect)>,
) {
    let fg = tok.popups.text;
    d.bordered(cx, card, alpha(fg, 0.03), alpha(fg, 0.16), alpha(fg, 0.16), 0.0, 1.0);
    let inner = inset(card, 7.0);
    let (top, bot) = cut_top(inner, 22.0);

    let ro = if drv.read_only { " · RO" } else { "" };
    let title = format!("{} ({} · {}{})", drv.label, drv.mount_path, drv.fs_kind, ro);
    d.label_elided(
        cx,
        rect(top.pos.x, top.pos.y, (top.size.x - 122.0).max(60.0), top.size.y),
        true,
        tok.font.body_small,
        fg,
        HAlign::Left,
        &title,
    );

    let btn_r = rect(top.pos.x + top.size.x - 114.0, top.pos.y, 114.0, 22.0);
    let hit = NetUsbHit::EjectDrive(idx);
    match &drv.eject_state {
        EjectState::Mounted => {
            let st = if hot == Some(hit) { CtrlState::Hover } else { CtrlState::Normal };
            d.button(cx, btn_r, tok, st, None, "Safe Eject", tok.font.caption, fg, true);
            hits.push((hit, btn_r));
        }
        EjectState::Syncing => {
            d.button(cx, btn_r, tok, CtrlState::Disabled, None, "Syncing...", tok.font.caption, fg, true);
        }
        EjectState::SafeToRemove => {
            let green = rgb(0x22, 0xC5, 0x5E);
            d.bordered(cx, btn_r, alpha(green, 0.16), green, green, 0.0, 1.0);
            d.label(cx, btn_r, true, tok.font.caption, green, HAlign::Center, "Safe to Remove");
        }
        EjectState::Busy(reason) => {
            let red = rgb(0xEF, 0x44, 0x44);
            d.bordered(cx, btn_r, alpha(red, 0.18), red, red, 0.0, 1.0);
            let txt = format!("Busy: {}", reason);
            d.label_elided(cx, inset(btn_r, 3.0), true, tok.font.caption, red, HAlign::Center, &txt);
            hits.push((hit, btn_r));
        }
    }

    // Usage bar + capacity label.
    let cap_w = 136.0;
    let bar_r = rect(bot.pos.x, bot.pos.y + 6.0, (bot.size.x - cap_w - 8.0).max(40.0), 6.0);
    let ratio = if drv.total_bytes > 0 {
        (drv.used_bytes as f64 / drv.total_bytes as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    d.solid(cx, bar_r, alpha(fg, 0.14));
    d.solid(cx, rect(bar_r.pos.x, bar_r.pos.y, bar_r.size.x * ratio, bar_r.size.y), tok.bar.active);
    let cap_txt = format!("{} / {}", fmt_bytes(drv.used_bytes), fmt_bytes(drv.total_bytes));
    d.label(
        cx,
        rect(bot.pos.x + bot.size.x - cap_w, bot.pos.y, cap_w, bot.size.y),
        false,
        tok.font.caption,
        darker(fg, 1.4),
        HAlign::Right,
        &cap_txt,
    );
}

fn draw_usb_peripheral_row(
    cx: &mut Cx2d,
    d: &mut ShellDraw,
    tok: &ShellTokens,
    row: Rect,
    dev: &UsbPeripheral,
) {
    let fg = tok.popups.text;
    d.solid(cx, row, alpha(fg, 0.03));
    let inner = inset(row, 4.0);
    let badge_w = 64.0;
    let badge_r = rect(inner.pos.x, inner.pos.y + 1.0, badge_w, inner.size.y - 2.0);
    d.solid(cx, badge_r, alpha(fg, 0.12));
    d.label(cx, badge_r, true, tok.font.caption, fg, HAlign::Center, dev.kind.badge());

    let meta = format!("{:04x}:{:04x} · port {}", dev.vid, dev.pid, dev.bus_port);
    let meta_w = 152.0;
    let name_r = rect(
        inner.pos.x + badge_w + 8.0,
        inner.pos.y,
        (inner.size.x - badge_w - meta_w - 26.0).max(40.0),
        inner.size.y,
    );
    d.label_elided(cx, name_r, false, tok.font.body_small, fg, HAlign::Left, &dev.name);

    let meta_r = rect(inner.pos.x + inner.size.x - meta_w - 14.0, inner.pos.y, meta_w, inner.size.y);
    d.label(cx, meta_r, false, tok.font.caption, darker(fg, 1.4), HAlign::Right, &meta);

    let dot_color = if dev.active {
        rgb(0x22, 0xC5, 0x5E)
    } else {
        darker(fg, 1.8)
    };
    d.solid(
        cx,
        rect(inner.pos.x + inner.size.x - 8.0, inner.pos.y + (inner.size.y - 6.0) * 0.5, 6.0, 6.0),
        dot_color,
    );
}

pub fn handle_click(
    hit: NetUsbHit,
    net: &NetworkSettingsState,
    usb: &UsbStorageSettingsState,
) -> Option<SettingsCommand> {
    match hit {
        NetUsbHit::RefreshNetwork => Some(SettingsCommand::RefreshNetwork),
        NetUsbHit::ToggleWireGuard(idx) => {
            let nic = net.interfaces.get(idx)?;
            Some(SettingsCommand::ToggleWireGuard {
                iface: nic.name.clone(),
                up: !nic.link_up,
            })
        }
        NetUsbHit::RefreshUsb => Some(SettingsCommand::RefreshUsb),
        NetUsbHit::EjectDrive(idx) => {
            let drv = usb.drives.get(idx)?;
            Some(SettingsCommand::EjectUsbDrive {
                mount_path: drv.mount_path.clone(),
            })
        }
    }
}

fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let v = b as f64;
    if v >= GB {
        format!("{:.1} GB", v / GB)
    } else if v >= MB {
        format!("{:.1} MB", v / MB)
    } else if v >= KB {
        format!("{:.0} KB", v / KB)
    } else {
        format!("{} B", b)
    }
}

#[cfg(test)]
mod tests {
    use super::super::backend::{
        MockSettingsBackend, SettingsBackend, SettingsCommand, USB_EJECT_SYNC_MS,
    };
    use super::super::model::EjectState;

    #[test]
    fn usb_storage_safe_eject_state_machine_and_path_guard() {
        let mut backend = MockSettingsBackend::sample_workstation();

        // Path traversal and non-/mnt/usb paths must be rejected.
        for bad in ["/etc", "/mnt/usb0/../../", "/mnt/usb0/..", "/", "/mnt/root", "/mnt/usb0//x"] {
            let err = backend.execute(
                SettingsCommand::EjectUsbDrive {
                    mount_path: bad.into(),
                },
                1_000,
            );
            assert!(err.is_err(), "expected error rejecting path {bad}");
        }

        // Clean eject transitions Mounted -> Syncing -> SafeToRemove.
        assert_eq!(
            backend.snapshot(1_000).usb_storage.drives[0].eject_state,
            EjectState::Mounted
        );
        backend
            .execute(
                SettingsCommand::EjectUsbDrive {
                    mount_path: "/mnt/usb0".into(),
                },
                1_000,
            )
            .expect("start eject usb0");
        assert_eq!(
            backend.snapshot(1_100).usb_storage.drives[0].eject_state,
            EjectState::Syncing
        );
        assert_eq!(
            backend
                .snapshot(1_000 + USB_EJECT_SYNC_MS)
                .usb_storage
                .drives[0]
                .eject_state,
            EjectState::SafeToRemove
        );

        // Busy eject transitions Mounted -> Syncing -> Busy(reason).
        backend
            .busy_mounts
            .insert("/mnt/usb1".into(), "2 open file handles".into());
        backend
            .execute(
                SettingsCommand::EjectUsbDrive {
                    mount_path: "/mnt/usb1".into(),
                },
                2_000,
            )
            .expect("start eject usb1");
        assert_eq!(
            backend.snapshot(2_050).usb_storage.drives[1].eject_state,
            EjectState::Syncing
        );
        assert_eq!(
            backend
                .snapshot(2_000 + USB_EJECT_SYNC_MS)
                .usb_storage
                .drives[1]
                .eject_state,
            EjectState::Busy("2 open file handles".into())
        );
    }
}
