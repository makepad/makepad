#![forbid(unsafe_code)]
//! Power (CPU profile selector + 2-step guarded Reboot / Safe Slot Reboot / Shutdown)
//! and Security (Browser opt-in origins table + Encrypted Vault controls) tabs.

use makepad_shell_kit::ui::{cut_top, inset, rect, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, darker, rgb, CtrlState, ShellTokens};
use makepad_widgets::*;

use super::backend::SettingsCommand;
use super::model::{
    CpuProfile, PowerActionPending, PowerSettingsState, SecuritySettingsState, VaultLockState,
};
use super::vault::zeroize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSecHit {
    CpuProfile(CpuProfile),
    Reboot,
    RebootSafeSlot,
    Shutdown,
    CancelPowerConfirm,
    RevokeOrigin(usize),
    RevokeAllOrigins,
    VaultPassphraseField,
    VaultSubmit,
    VaultLock,
}

#[derive(Default)]
pub struct PowerSecUiState {
    pub pending_confirm: PowerActionPending,
    pub passphrase_focused: bool,
    passphrase_buf: String,
}

impl Drop for PowerSecUiState {
    fn drop(&mut self) {
        self.clear_passphrase();
    }
}

impl PowerSecUiState {
    pub fn cancel_power_confirm(&mut self) {
        self.pending_confirm = PowerActionPending::None;
    }

    pub fn clear_passphrase(&mut self) {
        // Zeroize UTF-8 buffer in place safely by replacing bytes via Vec.
        let mut raw = core::mem::take(&mut self.passphrase_buf).into_bytes();
        zeroize(&mut raw);
    }

    pub fn on_leave_tab(&mut self) {
        self.cancel_power_confirm();
        self.passphrase_focused = false;
        self.clear_passphrase();
    }

    pub fn wants_keys(&self) -> bool {
        self.passphrase_focused
    }

    pub fn text_input(&mut self, text: &str) -> bool {
        if !self.passphrase_focused {
            return false;
        }
        for ch in text.chars() {
            if !ch.is_control() && self.passphrase_buf.len() < 128 {
                self.passphrase_buf.push(ch);
            }
        }
        true
    }

    pub fn key_down(&mut self, e: &KeyEvent, vault: VaultLockState) -> (bool, Option<SettingsCommand>) {
        if !self.passphrase_focused {
            return (false, None);
        }
        match e.key_code {
            KeyCode::Backspace => {
                self.passphrase_buf.pop();
                (true, None)
            }
            KeyCode::Escape => {
                self.passphrase_focused = false;
                self.clear_passphrase();
                (true, None)
            }
            KeyCode::ReturnKey => {
                let cmd = self.take_vault_submit(vault);
                (true, cmd)
            }
            _ => (true, None),
        }
    }

    fn take_vault_submit(&mut self, vault: VaultLockState) -> Option<SettingsCommand> {
        let pass = core::mem::take(&mut self.passphrase_buf);
        self.passphrase_focused = false;
        if pass.is_empty() {
            return None;
        }
        match vault {
            VaultLockState::Uninitialized => Some(SettingsCommand::VaultInitialize { passphrase: pass }),
            VaultLockState::Locked { .. } => Some(SettingsCommand::VaultUnlock { passphrase: pass }),
            VaultLockState::Unlocked { .. } => {
                let mut raw = pass.into_bytes();
                zeroize(&mut raw);
                None
            }
        }
    }

    /// Two-step guarded power button state machine:
    /// first click arms `pending_confirm`, second matching click executes command.
    pub fn press_power_action(&mut self, target: PowerActionPending) -> Option<SettingsCommand> {
        if self.pending_confirm == target {
            self.pending_confirm = PowerActionPending::None;
            match target {
                PowerActionPending::ConfirmReboot => {
                    Some(SettingsCommand::RequestReboot { safe_slot: false })
                }
                PowerActionPending::ConfirmSafeSlotReboot => {
                    Some(SettingsCommand::RequestReboot { safe_slot: true })
                }
                PowerActionPending::ConfirmShutdown => Some(SettingsCommand::RequestShutdown),
                PowerActionPending::None => None,
            }
        } else {
            self.pending_confirm = target;
            None
        }
    }

    pub fn handle_click(
        &mut self,
        hit: PowerSecHit,
        sec: &SecuritySettingsState,
    ) -> Option<SettingsCommand> {
        match hit {
            PowerSecHit::CpuProfile(profile) => {
                self.cancel_power_confirm();
                Some(SettingsCommand::SetCpuProfile(profile))
            }
            PowerSecHit::Reboot => self.press_power_action(PowerActionPending::ConfirmReboot),
            PowerSecHit::RebootSafeSlot => {
                self.press_power_action(PowerActionPending::ConfirmSafeSlotReboot)
            }
            PowerSecHit::Shutdown => self.press_power_action(PowerActionPending::ConfirmShutdown),
            PowerSecHit::CancelPowerConfirm => {
                self.cancel_power_confirm();
                None
            }
            PowerSecHit::RevokeOrigin(idx) => {
                let entry = sec.origins.get(idx)?;
                Some(SettingsCommand::RevokeOrigin {
                    origin: entry.origin.clone(),
                })
            }
            PowerSecHit::RevokeAllOrigins => Some(SettingsCommand::RevokeAllOrigins),
            PowerSecHit::VaultPassphraseField => {
                self.passphrase_focused = true;
                None
            }
            PowerSecHit::VaultSubmit => self.take_vault_submit(sec.vault),
            PowerSecHit::VaultLock => {
                self.passphrase_focused = false;
                self.clear_passphrase();
                Some(SettingsCommand::VaultLock)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_power(
        &self,
        cx: &mut Cx2d,
        d: &mut ShellDraw,
        tok: &ShellTokens,
        body: Rect,
        state: &PowerSettingsState,
        hot: Option<PowerSecHit>,
        hits: &mut Vec<(PowerSecHit, Rect)>,
    ) {
        let fg = tok.popups.text;
        let mut rest = body;

        // Status hero card.
        let (hero, next) = cut_top(rest, 58.0);
        rest = cut_top(next, 12.0).1;
        d.bordered(cx, hero, alpha(fg, 0.03), alpha(fg, 0.16), alpha(fg, 0.16), 0.0, 1.0);
        let h_in = inset(hero, 8.0);
        let temp_txt = state
            .cpu_temp_c
            .map_or("Temp n/a".into(), |t| format!("{:.1} °C", t));
        let pwr_txt = match (state.ac_connected, state.battery_pct) {
            (true, Some(pct)) => format!("AC · Battery {}%", pct),
            (true, None) => "AC Power (Workstation)".into(),
            (false, Some(pct)) => format!("Battery {}%", pct),
            (false, None) => "Battery".into(),
        };
        let slot_txt = if state.active_boot_slot == 0 { "Slot A" } else { "Slot B" };
        let meta = format!("{} MHz · {} · {} · Boot {}", state.cpu_freq_mhz, temp_txt, pwr_txt, slot_txt);
        d.panel_hero(cx, h_in, tok, fg, Ico::Cpu, state.cpu_profile.label(), &meta, 0.0);

        // 3-segment CPU profile selector.
        let (phdr, next) = cut_top(rest, 18.0);
        rest = next;
        d.section_header(cx, phdr, tok, fg, "CPU POWER PROFILE");

        let (prow, next) = cut_top(rest, 34.0);
        rest = cut_top(next, 16.0).1;
        let seg_gap = 8.0;
        let seg_w = ((prow.size.x - seg_gap * 2.0) / 3.0).max(60.0);
        for (i, &profile) in CpuProfile::ALL.iter().enumerate() {
            let r = rect(prow.pos.x + i as f64 * (seg_w + seg_gap), prow.pos.y, seg_w, 32.0);
            let hit = PowerSecHit::CpuProfile(profile);
            let st = if state.cpu_profile == profile {
                CtrlState::Selected
            } else if hot == Some(hit) {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            d.button(cx, r, tok, st, None, profile.label(), tok.font.body_small, fg, true);
            hits.push((hit, r));
        }

        let (sep, next) = cut_top(rest, 12.0);
        rest = next;
        d.separator(cx, sep, fg, 0.14);

        // Guarded 2-step Reboot / Safe-Slot / Shutdown controls.
        let (ahdr, next) = cut_top(rest, 18.0);
        rest = next;
        d.section_header(cx, ahdr, tok, fg, "SYSTEM POWER (2-STEP CONFIRMATION)");

        let actions = [
            (
                PowerSecHit::Reboot,
                PowerActionPending::ConfirmReboot,
                "Reboot",
                "Confirm Reboot?",
            ),
            (
                PowerSecHit::RebootSafeSlot,
                PowerActionPending::ConfirmSafeSlotReboot,
                if state.active_boot_slot == 0 {
                    "Reboot Safe Slot (B)"
                } else {
                    "Reboot Safe Slot (A)"
                },
                "Confirm Safe-Slot Reboot?",
            ),
            (
                PowerSecHit::Shutdown,
                PowerActionPending::ConfirmShutdown,
                "Shut Down",
                "Confirm Shut Down?",
            ),
        ];

        let warn_red = rgb(0xEF, 0x44, 0x44);
        for (hit, pending_kind, idle_lbl, confirm_lbl) in actions {
            if rest.size.y < 36.0 {
                break;
            }
            let (row, next) = cut_top(rest, 34.0);
            rest = cut_top(next, 8.0).1;
            let armed = self.pending_confirm == pending_kind;
            if armed {
                let cancel_w = 90.0;
                let main_r = rect(row.pos.x, row.pos.y, (row.size.x - cancel_w - 8.0).max(100.0), row.size.y);
                let cancel_r = rect(row.pos.x + row.size.x - cancel_w, row.pos.y, cancel_w, row.size.y);
                d.bordered(cx, main_r, alpha(warn_red, 0.24), warn_red, warn_red, 0.0, 1.5);
                d.label(cx, main_r, true, tok.font.body_small, fg, HAlign::Center, confirm_lbl);
                hits.push((hit, main_r));

                let cst = if hot == Some(PowerSecHit::CancelPowerConfirm) {
                    CtrlState::Hover
                } else {
                    CtrlState::Normal
                };
                d.button(cx, cancel_r, tok, cst, None, "Cancel", tok.font.body_small, fg, true);
                hits.push((PowerSecHit::CancelPowerConfirm, cancel_r));
            } else {
                let st = if hot == Some(hit) {
                    CtrlState::Hover
                } else {
                    CtrlState::Normal
                };
                d.button(cx, row, tok, st, Some(Ico::Power), idle_lbl, tok.font.body_small, fg, true);
                hits.push((hit, row));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_security(
        &self,
        cx: &mut Cx2d,
        d: &mut ShellDraw,
        tok: &ShellTokens,
        body: Rect,
        state: &SecuritySettingsState,
        now_ms: u64,
        hot: Option<PowerSecHit>,
        hits: &mut Vec<(PowerSecHit, Rect)>,
    ) {
        let fg = tok.popups.text;
        let mut rest = body;

        // Browser Opt-In Origins header + Revoke All.
        let (ohdr, next) = cut_top(rest, 24.0);
        rest = cut_top(next, 4.0).1;
        d.section_header(cx, ohdr, tok, fg, "BROWSER OPT-IN PERMISSIONS");
        if !state.origins.is_empty() {
            let ra_r = rect(ohdr.pos.x + ohdr.size.x - 94.0, ohdr.pos.y, 94.0, 22.0);
            let ra_st = if hot == Some(PowerSecHit::RevokeAllOrigins) {
                CtrlState::Hover
            } else {
                CtrlState::Normal
            };
            d.button(cx, ra_r, tok, ra_st, None, "Revoke All", tok.font.caption, fg, true);
            hits.push((PowerSecHit::RevokeAllOrigins, ra_r));
        }

        // Table column header.
        let (thdr, next) = cut_top(rest, 18.0);
        rest = next;
        let cols = ["Cam", "Mic", "RTC", "Clip", "GPU", "USB"];
        let col_w = 40.0;
        let rev_w = 60.0;
        let origin_w = (thdr.size.x - col_w * 6.0 - rev_w - 8.0).max(120.0);
        d.label(cx, rect(thdr.pos.x, thdr.pos.y, origin_w, 18.0), true, tok.font.caption, darker(fg, 1.4), HAlign::Left, "Origin");
        for (ci, &col_lbl) in cols.iter().enumerate() {
            let r = rect(thdr.pos.x + origin_w + ci as f64 * col_w, thdr.pos.y, col_w, 18.0);
            d.label(cx, r, true, tok.font.caption, darker(fg, 1.4), HAlign::Center, col_lbl);
        }

        if state.origins.is_empty() {
            let (empty_r, next) = cut_top(rest, 28.0);
            rest = next;
            d.label(cx, empty_r, false, tok.font.body_small, darker(fg, 1.4), HAlign::Left, "No granted browser origins.");
        } else {
            for (idx, entry) in state.origins.iter().take(4).enumerate() {
                if rest.size.y < 140.0 {
                    break;
                }
                let (row, next) = cut_top(rest, 28.0);
                rest = cut_top(next, 4.0).1;
                d.solid(cx, row, alpha(fg, 0.03));
                d.label_elided(
                    cx,
                    rect(row.pos.x + 4.0, row.pos.y, (origin_w - 6.0).max(40.0), row.size.y),
                    false,
                    tok.font.caption,
                    fg,
                    HAlign::Left,
                    &entry.origin,
                );
                let grants = [
                    entry.camera,
                    entry.microphone,
                    entry.webrtc,
                    entry.clipboard,
                    entry.webgpu,
                    entry.usb_midi,
                ];
                for (ci, g) in grants.iter().enumerate() {
                    let r = rect(row.pos.x + origin_w + ci as f64 * col_w, row.pos.y, col_w, row.size.y);
                    d.label(cx, r, false, tok.font.caption, darker(fg, 1.2), HAlign::Center, g.short_label());
                }
                let hit = PowerSecHit::RevokeOrigin(idx);
                let btn_r = rect(row.pos.x + row.size.x - rev_w, row.pos.y + 3.0, rev_w, 22.0);
                let st = if hot == Some(hit) { CtrlState::Hover } else { CtrlState::Normal };
                d.button(cx, btn_r, tok, st, None, "Revoke", tok.font.caption, fg, true);
                hits.push((hit, btn_r));
            }
        }

        let (sep, next) = cut_top(rest, 14.0);
        rest = next;
        d.separator(cx, sep, fg, 0.14);

        // Encrypted Vault card.
        let (vhdr, next) = cut_top(rest, 18.0);
        rest = cut_top(next, 4.0).1;
        d.section_header(cx, vhdr, tok, fg, "ENCRYPTED VAULT (/store/vault.mkpv · ChaCha20-Poly1305)");

        let card_h = rest.size.y.min(136.0).max(96.0);
        let (vcard, _) = cut_top(rest, card_h);
        d.bordered(cx, vcard, alpha(fg, 0.03), alpha(fg, 0.16), alpha(fg, 0.16), 0.0, 1.0);
        let inner = inset(vcard, 8.0);
        let (status_r, next) = cut_top(inner, 24.0);
        let (ctrl_r, next) = cut_top(cut_top(next, 6.0).1, 30.0);
        let (err_r, _) = cut_top(cut_top(next, 6.0).1, 20.0);

        let (badge_txt, badge_col) = match state.vault {
            VaultLockState::Uninitialized => ("Uninitialized".into(), rgb(0xEA, 0xB3, 0x08)),
            VaultLockState::Locked {
                failed_attempts,
                lockout_until_ms,
            } => {
                if now_ms < lockout_until_ms {
                    let rem = (lockout_until_ms - now_ms + 999) / 1000;
                    (format!("Locked out ({}s)", rem), rgb(0xEF, 0x44, 0x44))
                } else if failed_attempts > 0 {
                    (format!("Locked ({} failed)", failed_attempts), rgb(0xEA, 0xB3, 0x08))
                } else {
                    ("Locked".into(), darker(fg, 1.2))
                }
            }
            VaultLockState::Unlocked {
                unlocked_at_ms,
                auto_lock_secs,
                entry_count,
            } => {
                let elapsed = now_ms.saturating_sub(unlocked_at_ms) / 1000;
                let rem = (auto_lock_secs as u64).saturating_sub(elapsed);
                (
                    format!("Unlocked · {} entries · auto-lock {}s", entry_count, rem),
                    rgb(0x22, 0xC5, 0x5E),
                )
            }
        };

        d.icon_centered(cx, Ico::Lock, rect(status_r.pos.x, status_r.pos.y, 18.0, 22.0), 14.0, badge_col);
        d.label_elided(
            cx,
            rect(status_r.pos.x + 22.0, status_r.pos.y, (status_r.size.x - 22.0).max(40.0), 22.0),
            true,
            tok.font.body_small,
            badge_col,
            HAlign::Left,
            &badge_txt,
        );

        match state.vault {
            VaultLockState::Unlocked { .. } => {
                let lock_r = rect(ctrl_r.pos.x, ctrl_r.pos.y, 124.0, 28.0);
                let st = if hot == Some(PowerSecHit::VaultLock) {
                    CtrlState::Hover
                } else {
                    CtrlState::Normal
                };
                d.button(cx, lock_r, tok, st, Some(Ico::Lock), "Lock Vault", tok.font.body_small, fg, true);
                hits.push((PowerSecHit::VaultLock, lock_r));
            }
            VaultLockState::Uninitialized | VaultLockState::Locked { .. } => {
                let btn_w = 112.0;
                let field_r = rect(ctrl_r.pos.x, ctrl_r.pos.y, (ctrl_r.size.x - btn_w - 8.0).max(100.0), 28.0);
                let masked = "•".repeat(self.passphrase_buf.chars().count());
                let placeholder = if matches!(state.vault, VaultLockState::Uninitialized) {
                    "New vault passphrase..."
                } else {
                    "Enter vault passphrase..."
                };
                d.text_field(
                    cx,
                    field_r,
                    tok,
                    &masked,
                    placeholder,
                    self.passphrase_focused,
                    hot == Some(PowerSecHit::VaultPassphraseField),
                    fg,
                );
                hits.push((PowerSecHit::VaultPassphraseField, field_r));

                let btn_r = rect(ctrl_r.pos.x + ctrl_r.size.x - btn_w, ctrl_r.pos.y, btn_w, 28.0);
                let btn_lbl = if matches!(state.vault, VaultLockState::Uninitialized) {
                    "Initialize"
                } else {
                    "Unlock"
                };
                let st = if hot == Some(PowerSecHit::VaultSubmit) {
                    CtrlState::Hover
                } else {
                    CtrlState::Selected
                };
                d.button(cx, btn_r, tok, st, None, btn_lbl, tok.font.body_small, fg, true);
                hits.push((PowerSecHit::VaultSubmit, btn_r));
            }
        }

        if let Some(err) = &state.last_vault_error {
            d.label_elided(cx, err_r, false, tok.font.caption, rgb(0xEF, 0x44, 0x44), HAlign::Left, err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::backend::{MockSettingsBackend, SettingsBackend};
    use super::super::model::SettingsTab;
    use super::super::vault::{
        chacha20_poly1305_open, chacha20_poly1305_seal, pbkdf2_hmac_sha256, VaultError,
        VaultManager,
    };

    #[test]
    fn power_profile_switch_and_two_step_reboot_confirm() {
        let mut backend = MockSettingsBackend::sample_workstation();
        let mut ui = PowerSecUiState::default();
        let sec = backend.snapshot(0).security;

        // Profile switching.
        for profile in [CpuProfile::Quiet, CpuProfile::Performance, CpuProfile::Balanced] {
            let cmd = ui
                .handle_click(PowerSecHit::CpuProfile(profile), &sec)
                .expect("profile cmd");
            backend.execute(cmd, 100).expect("set profile");
            assert_eq!(backend.snapshot(100).power.cpu_profile, profile);
        }

        // Single click arms ConfirmReboot without invoking reboot.
        assert!(ui.handle_click(PowerSecHit::Reboot, &sec).is_none());
        assert_eq!(ui.pending_confirm, PowerActionPending::ConfirmReboot);
        assert!(backend.executed_reboots.is_empty());

        // Second click executes RequestReboot and resets pending_confirm.
        let cmd = ui
            .handle_click(PowerSecHit::Reboot, &sec)
            .expect("second click executes");
        assert_eq!(cmd, SettingsCommand::RequestReboot { safe_slot: false });
        assert_eq!(ui.pending_confirm, PowerActionPending::None);
        backend.execute(cmd, 200).expect("execute reboot");
        assert_eq!(backend.executed_reboots, vec![false]);

        // Cancel button resets pending_confirm without executing.
        assert!(ui.handle_click(PowerSecHit::Shutdown, &sec).is_none());
        assert_eq!(ui.pending_confirm, PowerActionPending::ConfirmShutdown);
        assert!(ui.handle_click(PowerSecHit::CancelPowerConfirm, &sec).is_none());
        assert_eq!(ui.pending_confirm, PowerActionPending::None);
        assert_eq!(backend.executed_shutdowns, 0);

        // Switching tabs resets pending_confirm as well.
        let mut view = super::super::SettingsView::default();
        view.select_tab(SettingsTab::Power);
        assert!(view
            .power_sec
            .press_power_action(PowerActionPending::ConfirmSafeSlotReboot)
            .is_none());
        assert_eq!(
            view.power_sec.pending_confirm,
            PowerActionPending::ConfirmSafeSlotReboot
        );
        view.select_tab(SettingsTab::Display);
        assert_eq!(view.power_sec.pending_confirm, PowerActionPending::None);
    }

    #[test]
    fn security_origin_revoke_and_vault_chacha20_poly1305_vectors() {
        // 1. RFC 8439 §2.8.2 ChaCha20-Poly1305 AEAD Known-Answer Test (Sunscreen).
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
            0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f,
            0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
            0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let aad: [u8; 12] = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct: [u8; 114] = [
            0xd3, 0x1a, 0x8d, 0x34, 0x64, 0x8e, 0x60, 0xdb, 0x7b, 0x86, 0xaf, 0xbc, 0x53, 0xef, 0x7e, 0xc2,
            0xa4, 0xad, 0xed, 0x51, 0x29, 0x6e, 0x08, 0xfe, 0xa9, 0xe2, 0xb5, 0xa7, 0x36, 0xee, 0x62, 0xd6,
            0x3d, 0xbe, 0xa4, 0x5e, 0x8c, 0xa9, 0x67, 0x12, 0x82, 0xfa, 0xfb, 0x69, 0xda, 0x92, 0x72, 0x8b,
            0x1a, 0x71, 0xde, 0x0a, 0x9e, 0x06, 0x0b, 0x29, 0x05, 0xd6, 0xa5, 0xb6, 0x7e, 0xcd, 0x3b, 0x36,
            0x92, 0xdd, 0xbd, 0x7f, 0x2d, 0x77, 0x8b, 0x8c, 0x98, 0x03, 0xae, 0xe3, 0x28, 0x09, 0x1b, 0x58,
            0xfa, 0xb3, 0x24, 0xe4, 0xfa, 0xd6, 0x75, 0x94, 0x55, 0x85, 0x80, 0x8b, 0x48, 0x31, 0xd7, 0xbc,
            0x3f, 0xf4, 0xde, 0xf0, 0x8e, 0x4b, 0x7a, 0x9d, 0xe5, 0x76, 0xd2, 0x65, 0x86, 0xce, 0xc6, 0x4b,
            0x61, 0x16,
        ];
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a,
            0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60, 0x06, 0x91,
        ];
        let (ct, tag) = chacha20_poly1305_seal(&key, &nonce, &aad, pt);
        assert_eq!(ct.as_slice(), expected_ct.as_slice());
        assert_eq!(tag, expected_tag);
        let opened = chacha20_poly1305_open(&key, &nonce, &aad, &ct, &tag).expect("AEAD open");
        assert_eq!(opened.as_slice(), pt);

        // 2. RFC 6070 / RFC 7914 PBKDF2-HMAC-SHA256 KATs.
        let mut dk32 = [0u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 1, &mut dk32);
        assert_eq!(
            dk32,
            [
                0x12, 0x0f, 0xb6, 0xcf, 0xfc, 0xf8, 0xb3, 0x2c,
                0x43, 0xe7, 0x22, 0x52, 0x56, 0xc4, 0xf8, 0x37,
                0xa8, 0x65, 0x48, 0xc9, 0x2c, 0xcc, 0x35, 0x48,
                0x08, 0x05, 0x98, 0x7c, 0xb7, 0x0b, 0xe1, 0x7b,
            ]
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 2, &mut dk32);
        assert_eq!(
            dk32,
            [
                0xae, 0x4d, 0x0c, 0x95, 0xaf, 0x6b, 0x46, 0xd3,
                0x2d, 0x0a, 0xdf, 0xf9, 0x28, 0xf0, 0x6d, 0xd0,
                0x2a, 0x30, 0x3f, 0x8e, 0xf3, 0xc2, 0x51, 0xdf,
                0xd6, 0xe2, 0xd8, 0x5a, 0x95, 0x47, 0x4c, 0x43,
            ]
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 4096, &mut dk32);
        assert_eq!(
            dk32,
            [
                0xc5, 0xe4, 0x78, 0xd5, 0x92, 0x88, 0xc8, 0x41,
                0xaa, 0x53, 0x0d, 0xb6, 0x84, 0x5c, 0x4c, 0x8d,
                0x96, 0x28, 0x93, 0xa0, 0x01, 0xce, 0x4e, 0x11,
                0xa4, 0x96, 0x38, 0x73, 0xaa, 0x98, 0x13, 0x4a,
            ]
        );
        let mut dk40 = [0u8; 40];
        pbkdf2_hmac_sha256(
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            &mut dk40,
        );
        assert_eq!(
            dk40,
            [
                0x34, 0x8c, 0x89, 0xdb, 0xcb, 0xd3, 0x2b, 0x2f,
                0x32, 0xd8, 0x14, 0xb8, 0x11, 0x6e, 0x84, 0xcf,
                0x2b, 0x17, 0x34, 0x7e, 0xbc, 0x18, 0x00, 0x18,
                0x1c, 0x4e, 0x2a, 0x1f, 0xb8, 0xdd, 0x53, 0xe1,
                0xc6, 0x35, 0x51, 0x8c, 0x7d, 0xac, 0x47, 0xe9,
            ]
        );

        // 3. Browser origin revocation.
        let mut backend = MockSettingsBackend::sample_workstation();
        assert_eq!(backend.snapshot(0).security.origins.len(), 2);
        backend
            .execute(
                SettingsCommand::RevokeOrigin {
                    origin: "https://meet.example.org".into(),
                },
                10,
            )
            .expect("revoke one");
        assert_eq!(backend.snapshot(10).security.origins.len(), 1);
        backend
            .execute(SettingsCommand::RevokeAllOrigins, 20)
            .expect("revoke all");
        assert!(backend.snapshot(20).security.origins.is_empty());

        // 4. Vault lifecycle, brute-force lockout, tamper rejection, and auto-lock.
        let mut vm = VaultManager::new(None, 60);
        let salt = [0x42u8; 16];
        let nonce1 = [0x11u8; 12];
        let nonce2 = [0x22u8; 12];
        vm.initialize_with_iterations("correct-horse-battery", salt, nonce1, 1024, 1_000)
            .expect("init vault");
        let blob = vm
            .seal_entries(&[("wifi".into(), "secret123".into())], nonce2)
            .expect("seal entries");
        assert_eq!(
            vm.open_entries().expect("open entries"),
            vec![("wifi".into(), "secret123".into())]
        );

        // Lock clears master_key and rejects reads.
        vm.lock();
        assert_eq!(vm.open_entries(), Err(VaultError::Locked));

        // 3 wrong passphrases increment failed_attempts and trigger lockout (2^(3-2)=2s).
        assert_eq!(vm.unlock("wrong1", 2_000), Err(VaultError::InvalidPassphrase));
        assert_eq!(vm.unlock("wrong2", 2_100), Err(VaultError::InvalidPassphrase));
        assert_eq!(vm.unlock("wrong3", 2_200), Err(VaultError::InvalidPassphrase));
        assert_eq!(
            vm.state(),
            VaultLockState::Locked {
                failed_attempts: 3,
                lockout_until_ms: 4_200,
            }
        );
        assert!(matches!(
            vm.unlock("correct-horse-battery", 3_000),
            Err(VaultError::LockedOut { .. })
        ));

        // After lockout expires, correct passphrase unlocks cleanly.
        vm.unlock("correct-horse-battery", 4_200).expect("unlock after lockout");
        assert_eq!(
            vm.open_entries().expect("read after unlock"),
            vec![("wifi".into(), "secret123".into())]
        );

        // Tampered ciphertext byte fails open_entries.
        let mut bad_ct = blob.clone();
        bad_ct[41] ^= 0x01;
        vm.replace_sealed_blob(bad_ct);
        assert_eq!(vm.open_entries(), Err(VaultError::Tampered));

        // Tampered AAD header byte (salt) fails open_entries.
        let mut bad_aad = blob.clone();
        bad_aad[6] ^= 0x80;
        vm.replace_sealed_blob(bad_aad);
        assert_eq!(vm.open_entries(), Err(VaultError::Tampered));

        // Restore valid blob and verify auto-lock clears master_key after 60s.
        vm.replace_sealed_blob(blob);
        assert!(!vm.tick(4_200 + 59_999));
        assert!(vm.open_entries().is_ok());
        assert!(vm.tick(4_200 + 60_000));
        assert_eq!(vm.open_entries(), Err(VaultError::Locked));
    }
}
