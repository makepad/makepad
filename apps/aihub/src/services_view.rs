//! Fleet services and the peers using them.
use super::{first_line, Hit, HubAppView, ViewState};
use crate::settings::{Backend, IdleOff};
use makepad_ai_hub_panel::style::{self, CARD_GAP, INSET, SWITCH_W};
use makepad_shell_kit::ui::{inset, rect, HAlign};
use makepad_shell_kit::{alpha, ShellTokens};
use makepad_widgets::*;

const GAP: f64 = 12.0;
const PILL_W: f64 = 148.0;
const PILL_H: f64 = 26.0;
const HEAD_H: f64 = 30.0;
const LINE_H: f64 = 24.0;
const CHIP_H: f64 = 20.0;
/// What a backend's row adds to its block, around the divider.
const ROW_PAD: f64 = 4.0;

fn idle_pill_inline(row_w: f64, label_w: f64, pill_w: f64) -> bool {
    label_w + GAP + pill_w + GAP + SWITCH_W <= row_w
}

/// The two text lines and their controls, inside the row's divider padding.
fn backend_block_height(inline: bool) -> f64 {
    38.0 + if inline { 0.0 } else { PILL_H + 4.0 }
}

impl HubAppView {
    pub(super) fn draw_services(&mut self, cx: &mut Cx2d, tok: &ShellTokens, body: Rect, st: &ViewState, window: Rect) -> f64 {
        let x = body.pos.x + INSET;
        let w = (body.size.x - 2.0 * INSET).max(0.0);
        let fg = tok.popups.text;
        let muted = style::muted_text(tok);
        let services = [
            (Backend::ClaudeLan, "Claude (LAN)"),
            (Backend::CodexLan, "Codex (LAN)"),
            (Backend::ClaudeIntake, "Claude (PR Review)"),
            (Backend::Local, "Local Models"),
        ];
        let name_w = services.iter().map(|(_, label)| self.d.measure(cx, true, 12.5, label)).fold(0.0, f64::max);
        let inline = idle_pill_inline(w, name_w, PILL_W);
        let row_h = backend_block_height(inline) + ROW_PAD;
        let h = HEAD_H + services.len() as f64 * row_h + 4.0;
        style::card(cx, &mut self.d, tok, rect(body.pos.x, body.pos.y, body.size.x, h));
        let pill_x = x + w - SWITCH_W - GAP - PILL_W;
        let title_w = if inline { pill_x - x - GAP } else { w * 0.62 };
        style::heading(cx, &mut self.d, tok, rect(x, body.pos.y, title_w, HEAD_H), "Fleet Services");
        let caption = if inline { rect(pill_x, body.pos.y, PILL_W, HEAD_H) } else { rect(x + title_w, body.pos.y, w - title_w, HEAD_H) };
        self.d.label_elided(cx, caption, false, 11.0, muted, HAlign::Center, "Idle timeout");
        let mut y = body.pos.y + HEAD_H;
        for (backend, label) in services {
            let svc = st.settings.service(backend);
            let block = rect(x, y, w, row_h);
            style::divider(cx, &mut self.d, tok, block);
            let row = rect(x, y, w, backend_block_height(true) + ROW_PAD);
            let hit = Hit::Service(backend);
            let sw = style::switch(cx, &mut self.d, tok, row, svc.on, self.hot == Some(hit));
            self.hits.push((hit, inset(sw, -6.0)));
            let text_w = if inline { title_w } else { w - SWITCH_W - GAP };
            let top = y + (row.size.y - 33.0) * 0.5;
            self.d.label_elided(cx, rect(x, top, text_w, 17.0), true, 12.5, fg, HAlign::Left, label);
            let problem = svc.on && st.published.notes.iter().any(|(b, _)| *b == backend);
            let ink = if problem { tok.status_text().err } else { muted };
            self.d.label_elided(cx, rect(x, top + 17.0, text_w, 16.0), false, 11.0, ink, HAlign::Left, &state_line(st, backend));
            let pill = if inline {
                rect(pill_x, y + (row.size.y - PILL_H) * 0.5, PILL_W, PILL_H)
            } else {
                rect(x, y + row.size.y - ROW_PAD * 0.5, PILL_W.min(w), PILL_H)
            };
            self.d.rounded(cx, pill, style::well_bg(tok), PILL_H as f32 * 0.5);
            let rail = inset(pill, 2.0);
            let seg_w = rail.size.x / IdleOff::ALL.len() as f64;
            for (i, idle) in IdleOff::ALL.into_iter().enumerate() {
                let r = rect(rail.pos.x + i as f64 * seg_w, rail.pos.y, seg_w, rail.size.y);
                let hit = Hit::IdleOff(backend, idle);
                style::segment(cx, &mut self.d, tok, r, idle.short(), idle == svc.idle_off, self.hot == Some(hit));
                self.hits.push((hit, r));
            }
            y += row_h;
        }
        let fleet = rect(body.pos.x, body.pos.y + h + CARD_GAP, body.size.x, body.size.y);
        y = fleet.pos.y + self.draw_fleet(cx, tok, fleet, st);
        if let Some(on) = st.login {
            let card = rect(body.pos.x, y + CARD_GAP, body.size.x, 40.0);
            style::card(cx, &mut self.d, tok, card);
            let row = rect(x, card.pos.y, w, card.size.y);
            self.d.label_elided(cx, rect(x, row.pos.y, w - SWITCH_W - GAP, row.size.y), true, 12.5, fg, HAlign::Left, "Open at login");
            let sw = style::switch(cx, &mut self.d, tok, row, on, self.hot == Some(Hit::Login));
            self.hits.push((Hit::Login, inset(sw, -6.0)));
            let note = format!("login switch at ({}, {}) in the window, {}", sw.pos.x + sw.size.x * 0.5 - window.pos.x, sw.pos.y + sw.size.y * 0.5 - window.pos.y, if on { "on" } else { "off" });
            if self.noted != note {
                crate::selftest_note(&note);
                self.noted = note;
            }
            y = card.pos.y + card.size.y;
        }
        y - body.pos.y
    }

    fn draw_fleet(&mut self, cx: &mut Cx2d, tok: &ShellTokens, card: Rect, st: &ViewState) -> f64 {
        let fleet = &st.published;
        let x = card.pos.x + INSET;
        let w = (card.size.x - 2.0 * INSET).max(0.0);
        let muted = style::muted_text(tok);
        let mut chips = Vec::new();
        let mut y = card.pos.y + HEAD_H;
        let mut next = x;
        for node in &fleet.nodes {
            let host = node.trim_start_matches("https://");
            let width = (self.d.measure(cx, true, 10.5, host) + 20.0).min(w);
            if next > x && next + width > x + w {
                y += LINE_H;
                next = x;
            }
            chips.push((host, rect(next, y + (LINE_H - CHIP_H) * 0.5, width, CHIP_H)));
            next += width + 6.0;
        }
        let clients_y = y + LINE_H + 6.0;
        let clients_end = clients_y + LINE_H * (1 + fleet.clients.len().max(1)) as f64;
        let errors_h = if fleet.failed.is_empty() { 0.0 } else { LINE_H * (1 + fleet.failed.len()) as f64 + 12.0 };
        let h = clients_end - card.pos.y + errors_h + 6.0;
        style::card(cx, &mut self.d, tok, rect(card.pos.x, card.pos.y, card.size.x, h));
        style::heading(cx, &mut self.d, tok, rect(x, card.pos.y, w, HEAD_H), "Fleet & Clients");
        if chips.is_empty() {
            self.d.label_elided(cx, rect(x, y, w, LINE_H), false, 11.5, muted, HAlign::Left, "No other hubs on LAN");
        }
        for (host, chip) in chips {
            style::badge(cx, &mut self.d, tok, chip, host, tok.status_text().req, false);
        }
        let row = rect(x, clients_y, w, LINE_H);
        style::divider(cx, &mut self.d, tok, row);
        self.d.label_elided(cx, row, true, 11.0, muted, HAlign::Left, "Connected clients");
        y = clients_y + LINE_H;
        if fleet.clients.is_empty() {
            self.d.label_elided(cx, rect(x, y, w, LINE_H), false, 11.5, muted, HAlign::Left, "No requests in the last 10 minutes");
        }
        for c in &fleet.clients {
            let time = ago(c.ago_ms);
            let name = if c.client.is_empty() { &c.addr } else { &c.client };
            let app = if c.app.is_empty() { String::new() } else { format!("  ·  {}", c.app) };
            let line = format!("{name}{app}");
            let count = if c.requests == 1 { "1 request".to_owned() } else { format!("{} requests", c.requests) };
            let stamp_w = 82.0_f64.min(w * 0.28);
            let count_w = 104.0_f64.min(w * 0.36);
            self.d.rounded(cx, rect(x, y + (LINE_H - 6.0) * 0.5, 6.0, 6.0), tok.status_colors().ok, 3.0);
            self.d.label_elided(cx, rect(x + 14.0, y, w - count_w - stamp_w - 22.0, LINE_H), false, 12.0, tok.popups.text, HAlign::Left, &line);
            self.d.label_elided(cx, rect(x + w - count_w - stamp_w, y, count_w, LINE_H), false, 11.0, muted, HAlign::Right, &count);
            self.d.mono_label_elided(cx, rect(x + w - stamp_w + 6.0, y, stamp_w - 6.0, LINE_H), false, 11.0, muted, HAlign::Right, &time);
            y += LINE_H;
        }
        if !fleet.failed.is_empty() {
            let err = tok.status_text().err;
            self.d.rounded(cx, rect(x, clients_end + 6.0, w, errors_h - 6.0), alpha(err, 0.08), 8.0);
            y = clients_end + 9.0;
            self.d.label_elided(cx, rect(x + GAP, y, w - GAP * 2.0, LINE_H), true, 11.5, err, HAlign::Left, "Recent errors");
            for f in &fleet.failed {
                y += LINE_H;
                let time = ago(st.now_ms.saturating_sub(f.finished_ms));
                let aw = self.d.mono_measure(cx, false, 11.0, &time).min(w * 0.3);
                let line = format!("{} · {} · {}", f.model, f.client, first_line(&f.error));
                self.d.label_elided(cx, rect(x + GAP, y, w - 3.0 * GAP - aw, LINE_H), false, 11.5, err, HAlign::Left, &line);
                self.d.mono_label_elided(cx, rect(x + w - aw - GAP, y, aw, LINE_H), false, 11.0, muted, HAlign::Right, &time);
            }
        }
        h
    }
}

fn state_line(st: &ViewState, backend: Backend) -> String {
    let svc = st.settings.service(backend);
    let p = &st.published;
    if !svc.on {
        if let Some(at) = svc.auto_off_at {
            return format!("Off after {} idle · {}", svc.idle_off.label(), ago(st.now_ms.saturating_sub(at)));
        }
        return if backend == Backend::Local {
            format!("Off · {} on disk", p.local_models.len())
        } else {
            "Off".into()
        };
    }
    if let Some((_, note)) = p.notes.iter().find(|(b, _)| *b == backend) {
        return first_line(note).to_string();
    }
    if !st.settings.enabled {
        return "Waiting for AI Hub".into();
    }
    if !p.serving.contains(&backend) {
        return "Starting".into();
    }
    let mut line = match backend {
        Backend::CodexLan => {
            use makepad_ai_hub::codex_hub::{CHAT_MODEL, EFFORT};
            format!("{CHAT_MODEL} · {EFFORT}")
        }
        Backend::ClaudeLan | Backend::ClaudeIntake => "Sandboxed · Chat only".into(),
        Backend::Local => p.local_models.join(", "),
    };
    if let Some((_, at)) = st.off_at.iter().find(|(b, _)| *b == backend) {
        let mins = at.saturating_sub(st.now_ms).div_ceil(60_000);
        let left = match (mins / 60, mins % 60) {
            (0, m) => format!("{m}m"),
            (h, 0) => format!("{h}h"),
            (h, m) => format!("{h}h {m}m"),
        };
        line.push_str(&format!(" · idle off in {left}"));
    }
    line
}

fn ago(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=4 => "Just now".into(),
        5..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        _ => format!("{}h ago", secs / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::PAD;

    /// The user asked for less height here: a backend was 84 px (its switch row 30, the state
    /// line 18, the "Turn off when idle for" row 28, a gap 8).
    #[test]
    fn a_backend_takes_about_half_its_old_height_and_a_narrow_panel_wraps_its_pill() {
        const OLD: f64 = 84.0;
        // The dropdown's content (460 px less its padding) holds the longest name ("Claude for PR
        // reviews", about 125 px in the body font), the pill (about 150 px) and the switch.
        let (name, pill) = (130.0, 155.0);
        assert!(idle_pill_inline(460.0 - 2.0 * PAD, name, pill), "the pill sits on the switch row");
        assert!(backend_block_height(true) <= 0.55 * OLD, "{} px against {OLD}", backend_block_height(true));
        // A narrow window: the pill takes a row of its own rather than running under the name or
        // the switch, and the block still stays under the old height.
        assert!(!idle_pill_inline(300.0, name, pill));
        assert!(backend_block_height(false) < OLD);
    }
}
