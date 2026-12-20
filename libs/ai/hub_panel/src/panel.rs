//! The AI hub control panel: what the hub holds and does, drawn with the shell kit into a
//! body rect, plus the hits that turn clicks into [`HubCommand`]s. The AI Hub app's window
//! draws it (on a Mac, on Windows and as a makepad WM node's hub). The caller owns the window,
//! the snapshot (`hub_control::parse_snapshot` of the hub's `GET /control`) and what it does
//! with a command.

use crate::hub_control::{compute_label, CatalogueModel, ComputeMode, Get, HubCommand, HubSnapshot, KvPrecision, LicenceGate, ModelInfo, ModelKind, ModelState};
use crate::hub_glow::GlowTracker;
use crate::style::{self, Button, CARD_GAP, INSET};
use makepad_shell_kit::ui::{contains, cut_top, inset, rect, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, ShellTokens};
use makepad_widgets::*;
use std::time::Instant;

/// A hit target inside the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubHit {
    /// A model row's button (Load / Unload / Download / Cancel / Retry), by row.
    Model(usize),
    /// A model row's Delete button.
    Delete(usize),
    /// The open confirm's yes (Download anyway / Delete) and no.
    ConfirmYes,
    ConfirmNo,
    /// Show or hide the models that are not for this machine.
    Elsewhere,
    /// The KV precision switch: true is q8.
    Kv(bool),
    /// The context size's step: true is the next size up.
    Context(bool),
    /// A compute mode of the picker (index into `ComputeMode::ALL`).
    Compute(usize),
}

/// The panel's own state: the glow of working models, the hover, the hits of the last draw
/// and the open licence or delete question.
#[derive(Default)]
pub struct HubPanel {
    /// Which hub models light up (see `hub_glow`).
    glow: GlowTracker,
    glow_clock: Option<Instant>,
    /// The frame loop that runs only while something glows.
    glow_frame: NextFrame,
    reduced_motion: bool,
    hot: Option<HubHit>,
    hits: Vec<(HubHit, Rect)>,
    /// The licence or delete question open under a model row.
    confirm: Option<Confirm>,
    /// The models that are not for this machine are listed.
    elsewhere: bool,
}

/// A question the panel asks before a command.
#[derive(Clone, Debug, PartialEq)]
enum Confirm {
    /// Download a model whose licence needs a yes.
    Licence { id: String, class: String },
    /// Delete a model's files, freeing `bytes`.
    Delete { id: String, bytes: u64 },
}

impl Confirm {
    fn id(&self) -> &str {
        match self {
            Confirm::Licence { id, .. } | Confirm::Delete { id, .. } => id,
        }
    }
}

const HEADER: f64 = 36.0;
const NOTE: f64 = 20.0;
const MODEL: f64 = 52.0;
const CONFIRM: f64 = 42.0;
const DISCLOSURE: f64 = 34.0;
const CONTEXT: f64 = 40.0;
const ACTIVITY: f64 = 24.0;

/// One layout for the visible cards, their contents and the dropdown fit.
struct Cards<'a> {
    rows: Vec<Row<'a>>,
    chat: Option<&'a ModelInfo>,
    narrow: bool,
    compute: f64,
    catalogue: f64,
    activity: f64,
}

impl<'a> Cards<'a> {
    fn layout(panel: &HubPanel, hub: &'a HubSnapshot, width: f64) -> Self {
        let rows = model_rows(hub);
        let narrow = width - 2.0 * INSET < 372.0;
        let chat = hub.models.iter().find(|m| hub.available && Some(&m.id) == hub.chat_model.as_ref());
        let mut compute = 0.0;
        if hub.available && (hub.admission.is_some() || chat.is_some() || hub.policy.is_some() || hub.gpu_total_mb > 0) {
            compute = HEADER + 8.0;
            if hub.gpu_total_mb > 0 { compute += 16.0; }
            if hub.policy.is_some() { compute += NOTE; }
            if let Some(a) = &hub.admission {
                compute += 36.0 + 26.0;
                if a.mode == ComputeMode::AiFirst { compute += NOTE; }
            }
            if chat.is_some() { compute += if narrow { 2.0 * CONTEXT } else { CONTEXT }; }
        }
        let row_h = if narrow { MODEL + 32.0 } else { MODEL };
        let mut catalogue = HEADER + 6.0 + rows.len() as f64 * row_h;
        if rows.is_empty() || !hub.available { catalogue += NOTE; }
        if panel.confirm.as_ref().is_some_and(|c| rows.iter().any(|r| r.id == c.id())) {
            catalogue += if narrow { CONFIRM + 24.0 } else { CONFIRM };
        }
        if let Some(c) = &hub.catalogue {
            if c.note.is_some() { catalogue += NOTE; }
            if !c.elsewhere.is_empty() {
                catalogue += DISCLOSURE;
                if panel.elsewhere { catalogue += 16.0 * c.elsewhere.len() as f64; }
            }
        }
        let count = hub.activity.len() + hub.recent.len();
        let activity = if count == 0 { 0.0 } else { HEADER + 8.0 + count as f64 * ACTIVITY };
        Self { rows, chat, narrow, compute, catalogue, activity }
    }

    fn height(&self) -> f64 {
        let optional = |height| if height > 0.0 { height + CARD_GAP } else { 0.0 };
        optional(self.compute) + self.catalogue + optional(self.activity)
    }
}

/// A centered item in a row at a horizontal offset from its left edge.
fn slot(row: Rect, x: f64, w: f64, h: f64) -> Rect {
    rect(row.pos.x + x, row.pos.y + (row.size.y - h) * 0.5, w, h)
}

fn card(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect) -> Rect {
    style::card(cx, d, tok, r);
    rect(r.pos.x + INSET, r.pos.y, r.size.x - 2.0 * INSET, r.size.y)
}


impl HubPanel {
    /// Keep a steady highlight for active inference without a pulse or frame loop.
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.reduced_motion = reduced;
    }

    /// Seconds on the glow clock (it starts with the first read).
    fn glow_now(&mut self) -> f64 {
        self.glow_clock.get_or_insert_with(Instant::now).elapsed().as_secs_f64()
    }

    /// A new hub snapshot: the glow follows it. True when the panel must redraw for the glow
    /// or a "used Ns ago" note (an idle hub asks for nothing); a changed snapshot is the
    /// caller's to see.
    pub fn update(&mut self, _cx: &mut Cx, snap: &HubSnapshot) -> bool {
        let now = self.glow_now();
        self.glow.update(snap, now);
        let notes = self.glow.notes_changed(now);
        notes || self.glow.animating(now)
    }

    /// True when `event` is the glow's next frame: the panel redraws.
    pub fn is_glow_frame(&self, event: &Event) -> bool {
        self.glow_frame.is_event(event).is_some()
    }

    /// The pointer moved: true when the hovered target changed (redraw).
    pub fn hover(&mut self, p: Vec2d) -> bool {
        let hot = self.hit_at(p);
        let changed = hot != self.hot;
        self.hot = hot;
        changed
    }

    /// The hovered target is gone (pointer left the panel).
    pub fn clear_hover(&mut self) -> bool {
        self.hot.take().is_some()
    }

    fn hit_at(&self, p: Vec2d) -> Option<HubHit> {
        self.hits.iter().find(|(_, r)| contains(*r, p)).map(|(h, _)| *h)
    }

    /// A press at `p`: the command it asks for, if any.
    pub fn click(&mut self, p: Vec2d, snap: &HubSnapshot) -> Option<HubCommand> {
        match self.hit_at(p)? {
            HubHit::Model(i) => {
                let rows = model_rows(snap);
                let r = rows.get(i)?;
                let id = r.id.to_string();
                match primary(r).1 {
                    Act::Unload => Some(HubCommand::Unload(id)),
                    Act::Load => Some(HubCommand::Load(id)),
                    Act::Cancel => Some(HubCommand::CancelDownload(id)),
                    Act::Download | Act::Retry => match &r.cat?.gate {
                        LicenceGate::Open => Some(HubCommand::Download { id, confirmed: false }),
                        LicenceGate::Confirm(class) => {
                            self.confirm = Some(Confirm::Licence { id, class: class.clone() });
                            None
                        }
                        LicenceGate::NeedsToken => None,
                    },
                    Act::Busy | Act::None => None,
                }
            }
            HubHit::Delete(i) => {
                let rows = model_rows(snap);
                let r = rows.get(i).filter(|r| deletable(r, snap))?;
                self.confirm = Some(Confirm::Delete { id: r.id.to_string(), bytes: r.cat?.disk_bytes });
                None
            }
            HubHit::ConfirmYes => {
                let confirm = self.confirm.take()?;
                let rows = model_rows(snap);
                let row = rows.iter().find(|r| r.id == confirm.id())?;
                match confirm {
                    Confirm::Licence { id, class } if matches!(primary(row).1, Act::Download | Act::Retry)
                        && matches!(&row.cat?.gate, LicenceGate::Confirm(current) if current == &class) => Some(HubCommand::Download { id, confirmed: true }),
                    Confirm::Delete { id, bytes } if deletable(row, snap) && row.cat?.disk_bytes == bytes => Some(HubCommand::Delete(id)),
                    _ => None,
                }
            }
            HubHit::ConfirmNo => {
                self.confirm = None;
                None
            }
            HubHit::Elsewhere => {
                self.elsewhere = !self.elsewhere;
                None
            }
            HubHit::Context(_) if snap.context == 0 => None,
            HubHit::Context(up) => {
                let now = snap.context;
                let next = if up { hub_context_up(snap) } else { snap.context_options.iter().rev().copied().find(|c| *c < now) };
                next.map(HubCommand::SetContext)
            }
            HubHit::Compute(i) => {
                let mode = ComputeMode::ALL[i];
                snap.admission.as_ref().is_some_and(|a| a.mode != mode).then_some(HubCommand::SetCompute(mode))
            }
            HubHit::Kv(q8) => Some(HubCommand::SetKv(if q8 { KvPrecision::Q8 } else { KvPrecision::F16 })),
        }
    }

    /// Whether `p` is on one of the panel's targets as last drawn.
    pub fn hit_at_point(&self, p: Vec2d) -> bool {
        self.hit_at(p).is_some()
    }

    /// The caller switched tabs. A pending question or a hit from the old layout
    /// must never dispatch a command over another view.
    pub fn leave(&mut self) {
        self.hits.clear();
        self.hot = None;
        self.confirm = None;
        self.glow_frame = NextFrame::default();
    }

    /// The height at the standard dropdown width. Resizable callers can use
    /// the exact height returned by `draw` for their current width.
    pub fn height(&self, snap: &HubSnapshot) -> f64 {
        Cards::layout(self, snap, f64::INFINITY).height()
    }

    /// Draw the Models tab below the app header, returning its fitted height.
    pub fn draw(&mut self, cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, hub: &HubSnapshot, body: Rect) -> f64 {
        self.hits.clear();
        let now = self.glow_now();
        if !self.reduced_motion && self.glow.animating(now) {
            self.glow_frame = cx.new_next_frame();
        }
        let cards = Cards::layout(self, hub, body.size.x);
        let mut rest = rect(body.pos.x, body.pos.y, body.size.x, cards.height());
        if cards.compute > 0.0 {
            let (r, next) = cut_top(rest, cards.compute);
            let area = card(cx, d, tok, r);
            self.draw_compute(cx, d, tok, hub, area, &cards);
            rest = cut_top(next, CARD_GAP).1;
        }
        let (r, next) = cut_top(rest, cards.catalogue);
        let area = card(cx, d, tok, r);
        self.draw_catalogue(cx, d, tok, hub, area, &cards, now);
        if cards.activity > 0.0 {
            let area = card(cx, d, tok, cut_top(next, CARD_GAP).1);
            draw_activity(cx, d, tok, hub, area);
        }
        cards.height()
    }

    fn draw_compute(&mut self, cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, hub: &HubSnapshot, area: Rect, cards: &Cards) {
        let muted = style::muted_text(tok);
        let (head, mut rest) = cut_top(area, HEADER);
        let mut title = head;
        if hub.gpu_total_mb > 0 {
            let gib = |mb: u32| mb as f64 / 1024.0;
            let usage = format!("{:.1} / {:.1} GiB", gib(hub.gpu_used_mb), gib(hub.gpu_total_mb));
            let w = d.mono_measure(cx, false, 11.5, &usage).min(head.size.x * 0.5);
            title.size.x = (title.size.x - w - 8.0).max(0.0);
            d.mono_label_elided(cx, slot(head, head.size.x - w, w, HEADER), false, 11.5, muted, HAlign::Right, &usage);
            let used = hub.gpu_used_mb as f64 / hub.gpu_total_mb as f64;
            let color = if used >= 0.90 { tok.status_colors().warn } else { style::accent(tok) };
            style::bar(cx, d, tok, rect(rest.pos.x, rest.pos.y, rest.size.x, 7.0), used, color);
            rest = cut_top(rest, 16.0).1;
        }
        style::heading(cx, d, tok, title, "Compute & Memory");
        if let Some(note) = &hub.policy {
            let (row, next) = cut_top(rest, NOTE);
            d.label_elided(cx, row, false, 11.0, muted, HAlign::Left, note);
            rest = next;
        }
        if let Some(a) = &hub.admission {
            let (row, next) = cut_top(rest, 36.0);
            let well = slot(row, 0.0, row.size.x, 30.0);
            d.rounded(cx, well, style::well_bg(tok), 15.0);
            let track = inset(well, 3.0);
            let w = track.size.x / ComputeMode::ALL.len() as f64;
            for (i, mode) in ComputeMode::ALL.into_iter().enumerate() {
                let column = match mode {
                    ComputeMode::UiFirst => 0.0,
                    ComputeMode::Automatic => 1.0,
                    ComputeMode::AiFirst => 2.0,
                    ComputeMode::Unavailable => 3.0,
                };
                let r = slot(track, w * column, w, track.size.y);
                let label = if mode == ComputeMode::Automatic { "Balanced" } else { compute_label(mode) };
                let hit = HubHit::Compute(i);
                style::segment(cx, d, tok, r, label, a.mode == mode, self.hot == Some(hit));
                self.hits.push((hit, r));
            }
            let (line, next) = cut_top(next, 26.0);
            let ink = if a.open { tok.status_text().ok } else { tok.status_text().warn };
            d.rounded(cx, slot(line, 1.0, 6.0, 6.0), ink, 3.0);
            let text = if a.open { "Taking compute jobs".to_string() } else { a.line().replacen("Automatic", "Balanced", 1) };
            d.label_elided(cx, slot(line, 14.0, line.size.x - 14.0, 26.0), false, 11.0, muted, HAlign::Left, &text);
            rest = next;
            if a.mode == ComputeMode::AiFirst {
                let (warning, next) = cut_top(rest, NOTE);
                d.label_elided(cx, warning, false, 11.0, tok.status_text().warn, HAlign::Left, AI_FIRST_WARNING);
                rest = next;
            }
        }
        if let Some(chat) = cards.chat {
            style::divider(cx, d, tok, rest);
            let (row, next) = cut_top(rest, CONTEXT);
            let kv = if cards.narrow { cut_top(next, CONTEXT).0 } else { row };
            let kw = 84.0;
            let kv_x = kv.size.x - kw;
            let end = if cards.narrow { row.size.x } else { kv_x - 74.0 };
            d.label_elided(cx, slot(row, 0.0, 54.0, CONTEXT), true, 11.5, tok.popups.text, HAlign::Left, "Context");
            let stepper = slot(row, 58.0, 100.0, 26.0);
            d.rounded(cx, stepper, style::well_bg(tok), 13.0);
            let context = if hub.context == 0 { "auto".to_owned() } else { kilo(hub.context) };
            d.mono_label_elided(cx, slot(stepper, 25.0, 50.0, 26.0), true, 11.5, tok.popups.text, HAlign::Center, &context);
            for (label, up) in [("−", false), ("+", true)] {
                let r = slot(stepper, if up { 76.0 } else { 2.0 }, 22.0, 22.0);
                let enabled = if up { hub_context_up(hub).is_some() } else { hub.context_options.iter().any(|c| *c < hub.context) };
                if enabled {
                    let hit = HubHit::Context(up);
                    style::button(cx, d, tok, r, label, Button::Secondary, self.hot == Some(hit));
                    self.hits.push((hit, r));
                } else {
                    d.label(cx, r, true, 11.0, style::subtle_text(tok), HAlign::Center, label);
                }
            }
            if let Some(fit) = chat.context_fit {
                let label = if fit == 0 { "No room".to_owned() } else { format!("max {}", kilo(fit)) };
                d.label_elided(cx, slot(row, 166.0, end - 166.0, CONTEXT), false, 11.0, muted, HAlign::Left, &label);
            }
            let label_x = if cards.narrow { 0.0 } else { kv_x - 64.0 };
            d.label_elided(cx, slot(kv, label_x, kv_x - label_x - 6.0, CONTEXT), true, 11.5, tok.popups.text, HAlign::Left, "KV Cache");
            let well = slot(kv, kv_x, kw, 26.0);
            d.rounded(cx, well, style::well_bg(tok), 13.0);
            for (k, q8) in [(KvPrecision::F16, false), (KvPrecision::Q8, true)] {
                let r = slot(well, if q8 { 42.0 } else { 2.0 }, 40.0, 22.0);
                let hit = HubHit::Kv(q8);
                style::segment(cx, d, tok, r, k.name(), hub.kv == k, self.hot == Some(hit));
                self.hits.push((hit, r));
            }
        }
    }

    fn draw_catalogue(&mut self, cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, hub: &HubSnapshot, area: Rect, cards: &Cards, now: f64) {
        let muted = style::muted_text(tok);
        let (head, mut rest) = cut_top(area, HEADER);
        style::heading(cx, d, tok, head, "Model Catalogue");
        if cards.rows.is_empty() || !hub.available {
            let text = if !cards.rows.is_empty() {
                "Local serving is off. Downloads are still available."
            } else if hub.available { "No models available" } else { "Start the hub to see its models." };
            let (line, next) = cut_top(rest, NOTE);
            d.label_elided(cx, line, false, 11.0, muted, HAlign::Left, text);
            rest = next;
        }
        if let Some(note) = hub.catalogue.as_ref().and_then(|c| c.note.as_ref()) {
            let (line, next) = cut_top(rest, NOTE);
            d.label_elided(cx, line, false, 11.0, muted, HAlign::Left, note);
            rest = next;
        }
        let pulse = 0.85 - 0.15 * (now * std::f64::consts::TAU / 1.4).cos() as f32;
        for (i, model) in cards.rows.iter().enumerate() {
            let (block, next) = cut_top(rest, if cards.narrow { MODEL + 32.0 } else { MODEL });
            rest = next;
            if cx.turtle().rect_is_visible(block) {
                if i > 0 { style::divider(cx, d, tok, block); }
                let glow = self.glow.row(model.id, now);
                let colors = tok.status_text();
                if glow.strength > 0.0 {
                    let lit = if glow.working && !self.reduced_motion { pulse } else { glow.strength };
                    let r = slot(block, -7.0, block.size.x + 14.0, block.size.y - 4.0);
                    d.rounded(cx, r, alpha(tok.status_colors().ok, 0.12 * lit), 8.0);
                }
                let (row, below) = cut_top(block, MODEL);
                let actions = if cards.narrow { below } else { row };
                let (label, act) = primary(model);
                let button = slot(actions, actions.size.x - 82.0, 82.0, 26.0);
                let main = HubHit::Model(i);
                match act {
                    Act::None => {}
                    Act::Busy => {
                        d.rounded(cx, button, alpha(tok.popups.text, 0.05), 13.0);
                        d.label_elided(cx, button, true, 11.0, style::subtle_text(tok), HAlign::Center, label);
                    }
                    _ => {
                        let kind = if matches!(act, Act::Load | Act::Download) { Button::Primary } else { Button::Secondary };
                        style::button(cx, d, tok, button, label, kind, self.hot == Some(main));
                        self.hits.push((main, button));
                    }
                }
                if deletable(model, hub) {
                    let hit = HubHit::Delete(i);
                    let del = if act == Act::None { button } else { slot(actions, actions.size.x - 142.0, 56.0, 26.0) };
                    style::button(cx, d, tok, del, "Delete", Button::Danger, self.hot == Some(hit));
                    self.hits.push((hit, del));
                }

                // Both text columns share the same center lines. Reserve room for
                // Delete even on a busy row so states and sizes stay aligned.
                let reserve = if cards.narrow { 0.0 } else if hub.catalogue.is_some() { 152.0 } else { 92.0 };
                let right = row.size.x - reserve;
                let status = model_status(model);
                let color = match status.tone {
                    Tone::Good => colors.ok,
                    Tone::Progress => colors.req,
                    Tone::Failed => colors.err,
                    Tone::Muted => muted,
                };
                let bw = (d.measure(cx, true, 10.5, status.label).ceil() + 16.0).min(96.0);
                let badge = rect(row.pos.x + right - bw, row.pos.y + 7.0, bw, 18.0);
                style::badge(cx, d, tok, badge, status.label, color, false);
                let size = rect(row.pos.x + right - 96.0, row.pos.y + 26.0, 96.0, 18.0);
                d.mono_label_elided(cx, size, false, 11.0, muted, HAlign::Right, &status.size);

                let icon = slot(row, 0.0, 28.0, 28.0);
                let tint = if glow.working { colors.ok } else { colors.req };
                d.rounded(cx, icon, alpha(tint, 0.11), 8.0);
                d.icon_centered(cx, hub_icon(model.kind), icon, 16.0, tint);
                let x = row.pos.x + 38.0;
                let title = rect(x, badge.pos.y, badge.pos.x - x - 8.0, 18.0);
                d.label_elided(cx, title, true, 12.5, tok.popups.text, HAlign::Left, model.served.map_or(model.id, |m| m.name.as_str()));
                let detail = rect(x, size.pos.y, row.pos.x + right - x - 76.0, 18.0);
                let (text, ink) = match (glow.live, status.progress) {
                    (Some(live), _) => (live, colors.ok),
                    (_, Some(f)) => {
                        let track = rect(x, row.pos.y + 45.0, detail.size.x, 3.0);
                        style::bar(cx, d, tok, track, f, style::accent(tok));
                        (format!("{:.0}% · {}", f * 100.0, model.kind.what()), muted)
                    }
                    _ => (sub_line(model, glow.used.as_deref()), muted),
                };
                d.label_elided(cx, detail, false, 11.0, ink, HAlign::Left, &text);
            }
            if let Some(c) = self.confirm.as_ref().filter(|c| c.id() == model.id) {
                let (banner, next) = cut_top(rest, if cards.narrow { CONFIRM + 24.0 } else { CONFIRM });
                rest = next;
                let (question, yes, kind, ink) = match c {
                    Confirm::Licence { class, .. } => (format!("Accept the {class} licence?"), "Download", Button::Primary, tok.status_text().warn),
                    Confirm::Delete { id, bytes } => (format!("Delete {id} and free {}?", gb(*bytes)), "Delete", Button::Danger, tok.status_text().err),
                };
                let r = slot(banner, 0.0, banner.size.x, banner.size.y - 4.0);
                d.rounded(cx, r, alpha(ink, 0.09), 8.0);
                let (line, buttons) = if cards.narrow { cut_top(r, 24.0) } else { (r, r) };
                let reserve = if cards.narrow { 0.0 } else { 156.0 };
                d.label_elided(cx, slot(line, 9.0, line.size.x - reserve - 18.0, line.size.y), false, 11.0, ink, HAlign::Left, &question);
                let no = slot(buttons, buttons.size.x - 70.0, 64.0, 26.0);
                let yes_r = slot(buttons, buttons.size.x - 156.0, 82.0, 26.0);
                for (hit, area, label, kind) in [(HubHit::ConfirmYes, yes_r, yes, kind), (HubHit::ConfirmNo, no, "Cancel", Button::Secondary)] {
                    style::button(cx, d, tok, area, label, kind, self.hot == Some(hit));
                    self.hits.push((hit, area));
                }
            }
        }
        if let Some(c) = hub.catalogue.as_ref().filter(|c| !c.elsewhere.is_empty()) {
            let (row, mut rest) = cut_top(rest, DISCLOSURE);
            style::divider(cx, d, tok, row);
            let ink = if self.hot == Some(HubHit::Elsewhere) { tok.status_text().req } else { muted };
            let arrow = if self.elsewhere { Ico::ChevronDown } else { Ico::ChevronRight };
            d.icon_centered(cx, arrow, slot(row, 0.0, 14.0, DISCLOSURE), 14.0, ink);
            let n = c.elsewhere.len();
            let label = format!("{n} more model{} for larger GPUs", if n == 1 { "" } else { "s" });
            d.label_elided(cx, slot(row, 20.0, row.size.x - 20.0, DISCLOSURE), true, 11.0, ink, HAlign::Left, &label);
            self.hits.push((HubHit::Elsewhere, row));
            if self.elsewhere {
                for (id, why) in &c.elsewhere {
                    let (row, next) = cut_top(rest, 16.0);
                    rest = next;
                    if !cx.turtle().rect_is_visible(row) { continue; }
                    let label = format!("{id} · {}", why.lines().next().unwrap_or(""));
                    d.label_elided(cx, slot(row, 20.0, row.size.x - 20.0, 16.0), false, 11.0, muted, HAlign::Left, &label);
                }
            }
        }
    }
}

fn draw_activity(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, hub: &HubSnapshot, area: Rect) {
    let (head, mut rest) = cut_top(area, HEADER);
    style::heading(cx, d, tok, head, "Live Activity");
    let muted = style::muted_text(tok);
    let mut entry = |model: &str, app: &str, rate: String, ink, live| {
        let (row, next) = cut_top(rest, ACTIVITY);
        rest = next;
        if !cx.turtle().rect_is_visible(row) { return; }
        let w = d.mono_measure(cx, false, 11.0, &rate).min(row.size.x * 0.48);
        d.rounded(cx, slot(row, 1.0, 6.0, 6.0), ink, 3.0);
        let label = if app.is_empty() { model.to_string() } else { format!("{model} · {app}") };
        let text = if live { tok.popups.text } else { muted };
        d.label_elided(cx, slot(row, 14.0, row.size.x - w - 24.0, ACTIVITY), false, 11.5, text, HAlign::Left, &label);
        d.mono_label_elided(cx, slot(row, row.size.x - w, w, ACTIVITY), false, 11.0, ink, HAlign::Right, &rate);
    };
    for a in &hub.activity {
        let rate = match (a.tokens_per_s, a.progress) {
            (Some(t), _) => format!("{t:.0} tok/s"),
            (None, Some(p)) => format!("{:.0}%", p * 100.0),
            _ => a.stage.clone(),
        };
        entry(&a.model, &a.app, rate, tok.status_text().ok, true);
    }
    for q in &hub.recent {
        let rate = if q.ok { format!("{} ms", q.millis) } else { format!("Failed · {} ms", q.millis) };
        entry(&q.model, &q.app, rate, if q.ok { muted } else { tok.status_text().err }, false);
    }
}

/// One row of the Models section: a model the hub serves, a catalogue model, or both.
struct Row<'a> {
    id: &'a str,
    kind: ModelKind,
    served: Option<&'a ModelInfo>,
    cat: Option<&'a CatalogueModel>,
}

/// The Models section's rows: what the hub serves, then (merged by id) the catalogue;
/// grouped by what they do, by name within a group.
fn model_rows(snap: &HubSnapshot) -> Vec<Row<'_>> {
    let mut rows: Vec<Row> = if snap.available { snap.models.iter().map(|m| Row { id: &m.id, kind: m.kind, served: Some(m), cat: None }).collect() } else { Vec::new() };
    if let Some(c) = &snap.catalogue {
        let mut positions = std::collections::HashMap::with_capacity(rows.len() + c.models.len());
        for (i, row) in rows.iter().enumerate() {
            positions.insert(row.id, i);
        }
        for cm in &c.models {
            let i = positions.entry(&cm.id).or_insert_with(|| {
                rows.push(Row { id: &cm.id, kind: cm.kind, served: None, cat: None });
                rows.len() - 1
            });
            rows[*i].cat = Some(cm);
        }
        rows.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.id.cmp(b.id)));
    }
    rows
}

/// What a row's main button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Load,
    Unload,
    Download,
    Retry,
    Cancel,
    /// Shown, disabled (loading, getting, a gated model without a token).
    Busy,
    /// No button.
    None,
}

fn primary(r: &Row) -> (&'static str, Act) {
    if let Some(m) = r.served {
        return match m.state {
            ModelState::Loaded => ("Unload", Act::Unload),
            ModelState::Unloaded | ModelState::Error => ("Load", Act::Load),
            ModelState::Loading => ("Loading", Act::Busy),
            ModelState::Downloading => ("Getting", Act::Busy),
        };
    }
    let Some(c) = r.cat else { return ("", Act::None) };
    match &c.get {
        Get::NotDownloaded if c.gate == LicenceGate::NeedsToken => ("Download", Act::Busy),
        Get::NotDownloaded => ("Download", Act::Download),
        Get::Queued | Get::Downloading { .. } => ("Cancel", Act::Cancel),
        Get::Failed(_) => ("Retry", Act::Retry),
        Get::OnDisk | Get::NotDownloadable(_) => ("", Act::None),
    }
}

/// Whether a row's files may be deleted now: something of it is on disk, it is not
/// downloading, and it is not loaded, loading or working.
fn deletable(r: &Row, snap: &HubSnapshot) -> bool {
    let Some(c) = r.cat else { return false };
    let idle = r.served.is_none_or(|m| matches!(m.state, ModelState::Unloaded | ModelState::Error));
    let working = snap.activity.iter().any(|a| a.model == r.id);
    c.disk_bytes > 0 && !matches!(c.get, Get::Queued | Get::Downloading { .. }) && idle && !working
}

/// "6.9 GB", "230 MB", "0.2 MB".
fn gb(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e7 {
        format!("{:.0} MB", b / 1e6)
    } else {
        format!("{:.1} MB", b / 1e6)
    }
}

/// The line under a row's name: what it does, its licence when it is not plain, and
/// what keeps it from downloading.
fn sub_line(r: &Row, used: Option<&str>) -> String {
    let mut line = r.cat.map_or(r.kind.what(), |c| c.what).to_string();
    if let Some(c) = r.cat {
        match &c.get {
            Get::Failed(why) => return why.lines().next().unwrap_or("").to_string(),
            Get::NotDownloadable(why) => return why.clone(),
            Get::Queued if r.served.is_none() => line = "Waiting to download".to_string(),
            Get::NotDownloaded if c.gate == LicenceGate::NeedsToken => return "Needs HF_TOKEN".into(),
            Get::NotDownloaded if c.disk_bytes > 0 => line = format!("Resume from {}", gb(c.disk_bytes)),
            _ => {}
        }
        if c.licence != "none" {
            line.push_str(&format!(" \u{b7} {} licence", c.licence));
        }
    }
    if let Some(used) = used {
        line.push_str(&format!(" \u{b7} {used}"));
    }
    line
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tone { Good, Progress, Failed, Muted }

struct ModelStatus {
    label: &'static str,
    tone: Tone,
    size: String,
    progress: Option<f64>,
}

fn model_status(r: &Row) -> ModelStatus {
    let mut progress = None;
    let (label, tone, size) = if let Some(m) = r.served {
        let (label, tone) = match m.state {
            ModelState::Loaded => ("Loaded", Tone::Good),
            ModelState::Loading => ("Loading", Tone::Progress),
            ModelState::Downloading => ("Downloading", Tone::Progress),
            ModelState::Error => ("Failed", Tone::Failed),
            ModelState::Unloaded => ("On disk", Tone::Muted),
        };
        let size = if m.state == ModelState::Loaded && m.gpu_mb > 0 {
            format!("{:.1} GiB", m.gpu_mb as f64 / 1024.0)
        } else {
            r.cat.map(|c| gb(c.disk_bytes)).unwrap_or_default()
        };
        (label, tone, size)
    } else if let Some(c) = r.cat {
        match &c.get {
            Get::NotDownloaded => ("Available", Tone::Muted, gb(c.download_bytes)),
            Get::Queued => ("Queued", Tone::Progress, gb(c.download_bytes)),
            Get::Downloading { done, total } => {
                if *total > 0 { progress = Some((*done as f64 / *total as f64).clamp(0.0, 1.0)); }
                ("Downloading", Tone::Progress, gb(*total))
            }
            Get::OnDisk => ("On disk", Tone::Muted, gb(c.disk_bytes)),
            Get::Failed(_) => ("Failed", Tone::Failed, gb(c.download_bytes)),
            Get::NotDownloadable(_) => ("Manual", Tone::Muted, String::new()),
        }
    } else {
        ("", Tone::Muted, String::new())
    };
    ModelStatus { label, tone, size, progress }
}

/// The panel's icon for what a hub model does.
fn hub_icon(kind: ModelKind) -> Ico {
    match kind {
        ModelKind::Chat => Ico::Prompt,
        ModelKind::Vision => Ico::Photo,
        ModelKind::SpeechToText => Ico::Mic,
        ModelKind::TextToSpeech => Ico::Speaker,
        ModelKind::Image => Ico::Palette,
        ModelKind::Music => Ico::Pulse,
        ModelKind::Stems => Ico::Headphone,
        ModelKind::Video => Ico::Play,
        ModelKind::Mesh | ModelKind::Other => Ico::Chip,
    }
}

/// The next larger context the hub offers that still fits next to the UI (the chat
/// model's `context_fit`; unknown = not capped).
fn hub_context_up(hub: &HubSnapshot) -> Option<u32> {
    if hub.context == 0 { return None; }
    let fit = hub.models.iter().find(|m| Some(&m.id) == hub.chat_model.as_ref()).and_then(|m| m.context_fit);
    hub.context_options.iter().copied().find(|c| *c > hub.context && fit.is_none_or(|f| *c <= f))
}

/// Under the AI First option: it never gives GPU memory back to the desktop.
const AI_FIRST_WARNING: &str = "AI keeps its GPU memory: the desktop and games may slow down or fail.";

/// 49152 -> "48k".
fn kilo(tokens: u32) -> String {
    if tokens >= 1024 && tokens % 1024 == 0 { format!("{}k", tokens / 1024) } else { tokens.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_control::ModelInfo;

    fn hub(fit: Option<u32>) -> HubSnapshot {
        HubSnapshot {
            available: true,
            models: vec![ModelInfo { id: "q".into(), name: "q".into(), kind: ModelKind::Chat, state: ModelState::Loaded, context_fit: fit, gpu_mb: 0, device: String::new() }],
            context: 32768,
            chat_model: Some("q".into()),
            context_options: vec![16384, 32768, 49152, 65536],
            ..Default::default()
        }
    }

    #[test]
    fn panel_handles_null_context_and_262k_context_options() {
        let parse = |text: &str| crate::hub_control::parse_snapshot(&makepad_strict_json::parse(text.as_bytes()).unwrap());
        let empty = parse(r#"{"llm":{"context":null,"context_options":[]}}"#);
        let fitted = parse(r#"{"llm":{"model":"q","context":114688,"context_options":[16384,32768,65536,114688,131072,262144]},"models":[{"id":"q","kind":"chat","context_fit":114688}]}"#);
        assert_eq!(empty.context, 0);
        assert_eq!(fitted.context_options.last(), Some(&262144));
        let mut panel = HubPanel::default();
        for up in [true, false] {
            panel.hits = vec![(HubHit::Context(up), rect(0.0, 0.0, 10.0, 10.0))];
            assert_eq!(panel.click(dvec2(5.0, 5.0), &empty), None);
            assert_eq!(panel.click(dvec2(5.0, 5.0), &fitted), (!up).then_some(HubCommand::SetContext(65536)));
        }
        assert_eq!(hub_context_up(&HubSnapshot { context: 0, ..fitted }), None);
    }

    #[test]
    fn the_context_steps_up_only_as_far_as_the_budget_allows() {
        assert_eq!(hub_context_up(&hub(Some(57344))), Some(49152));
        assert_eq!(hub_context_up(&hub(Some(40000))), None);
        assert_eq!(hub_context_up(&hub(None)), Some(49152), "not known yet: not capped");
        assert_eq!(kilo(49152), "48k");
        assert_eq!(hub_icon(ModelKind::SpeechToText), Ico::Mic);
    }

    fn catalogue_snap() -> HubSnapshot {
        use crate::hub_control::{Catalogue, CatalogueModel, Get};
        let m = |id: &str, kind, gate, get, disk| CatalogueModel { id: id.into(), kind, what: "x", download_bytes: 3_100_000_000, disk_bytes: disk, licence: "none".into(), gate, get };
        HubSnapshot {
            available: true,
            // Served: the chat model on disk and loaded.
            models: vec![ModelInfo { id: "chat-on".into(), name: "chat-on".into(), kind: ModelKind::Chat, state: ModelState::Loaded, context_fit: None, gpu_mb: 4000, device: String::new() }],
            catalogue: Some(Catalogue {
                models: vec![
                    m("song-nc", ModelKind::Music, LicenceGate::Confirm("non-commercial".into()), Get::NotDownloaded, 0),
                    m("chat-on", ModelKind::Chat, LicenceGate::Open, Get::OnDisk, 3_000_000_000),
                    m("chat-new", ModelKind::Chat, LicenceGate::Open, Get::NotDownloaded, 0),
                    m("img-gated", ModelKind::Image, LicenceGate::NeedsToken, Get::NotDownloaded, 0),
                    m("stt-dl", ModelKind::SpeechToText, LicenceGate::Open, Get::Downloading { done: 1_550_000_000, total: 3_100_000_000 }, 1_550_000_000),
                    m("tts-disk", ModelKind::TextToSpeech, LicenceGate::Open, Get::OnDisk, 350_000_000),
                ],
                elsewhere: vec![("flux2-dev".into(), "requires 30 GB".into())],
                note: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_catalogue_merges_with_what_is_served_grouped_by_kind() {
        let snap = catalogue_snap();
        let rows = model_rows(&snap);
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), ["chat-new", "chat-on", "stt-dl", "tts-disk", "img-gated", "song-nc"]);
        assert!(rows[1].served.is_some() && rows[1].cat.is_some(), "a served model keeps its catalogue entry");
        assert_eq!(primary(&rows[0]), ("Download", Act::Download));
        assert_eq!(primary(&rows[1]), ("Unload", Act::Unload));
        assert_eq!(primary(&rows[2]), ("Cancel", Act::Cancel));
        assert_eq!(primary(&rows[3]).1, Act::None, "on disk, not served: Delete only");
        assert_eq!(primary(&rows[4]), ("Download", Act::Busy), "gated without a token: shown, disabled");
        assert!(!deletable(&rows[1], &snap), "loaded: never deleted");
        assert!(!deletable(&rows[2], &snap), "downloading: cancel first");
        assert!(deletable(&rows[3], &snap));
        assert!(!deletable(&rows[0], &snap), "nothing on disk");
        let download = model_status(&rows[2]);
        assert_eq!((download.label, download.tone), ("Downloading", Tone::Progress));
        assert_eq!((download.progress, download.size), (Some(0.5), "3.1 GB".to_string()));
        assert_eq!(model_status(&rows[0]).label, "Available");
        assert!(sub_line(&rows[4], None).contains("HF_TOKEN"));
        assert_eq!(gb(230_444), "0.2 MB");
        // Without a catalogue (the WM) the rows are exactly what the hub serves.
        let wm = HubSnapshot { catalogue: None, ..snap };
        assert_eq!(model_rows(&wm).len(), 1);
    }

    #[test]
    fn licences_and_deletes_ask_first() {
        let snap = catalogue_snap();
        let mut p = HubPanel::default();
        let at = dvec2(5.0, 5.0);
        let only = |h| vec![(h, rect(0.0, 0.0, 10.0, 10.0))];
        p.hits = only(HubHit::Model(0));
        assert_eq!(p.click(at, &snap), Some(HubCommand::Download { id: "chat-new".into(), confirmed: false }), "none: on click");
        p.hits = only(HubHit::Model(5));
        assert_eq!(p.click(at, &snap), None, "non-commercial: a question first");
        assert_eq!(p.confirm, Some(Confirm::Licence { id: "song-nc".into(), class: "non-commercial".into() }));
        p.hits = only(HubHit::ConfirmYes);
        assert_eq!(p.click(at, &snap), Some(HubCommand::Download { id: "song-nc".into(), confirmed: true }));
        assert_eq!(p.confirm, None);
        p.hits = only(HubHit::Model(4));
        assert_eq!(p.click(at, &snap), None, "gated without a token: nothing");
        p.hits = only(HubHit::Delete(3));
        assert_eq!(p.click(at, &snap), None);
        assert_eq!(p.confirm, Some(Confirm::Delete { id: "tts-disk".into(), bytes: 350_000_000 }));
        p.hits = only(HubHit::ConfirmNo);
        assert_eq!(p.click(at, &snap), None);
        assert_eq!(p.confirm, None, "no: nothing deleted");
        p.hits = only(HubHit::Delete(3));
        p.click(at, &snap);
        p.hits = only(HubHit::ConfirmYes);
        assert_eq!(p.click(at, &snap), Some(HubCommand::Delete("tts-disk".into())));
        p.hits = only(HubHit::Delete(1));
        assert_eq!(p.click(at, &snap), None);
        assert_eq!(p.confirm, None, "a loaded model asks nothing: it is not deletable");
        p.hits = only(HubHit::Model(2));
        assert_eq!(p.click(at, &snap), Some(HubCommand::CancelDownload("stt-dl".into())));
        p.hits = only(HubHit::Elsewhere);
        let closed = p.height(&snap);
        p.click(at, &snap);
        assert_eq!(p.height(&snap), closed + 16.0, "the list of models not for this machine opens");
    }

    #[test]
    fn tab_switch_drops_a_pending_delete_and_its_targets() {
        let snap = catalogue_snap();
        let mut p = HubPanel::default();
        let at = dvec2(5.0, 5.0);
        let height = p.height(&snap);
        p.hits.push((HubHit::Delete(3), rect(0.0, 0.0, 10.0, 10.0)));
        assert!(p.hover(at));
        assert_eq!(p.click(at, &snap), None);
        assert_eq!(p.height(&snap), height + CONFIRM);
        p.leave();
        assert!(!p.hit_at_point(at));
        assert_eq!(p.hot, None);
        assert_eq!(p.confirm, None);
        assert_eq!(p.height(&snap), height);
    }

    #[test]
    fn delete_confirmation_cannot_remove_a_model_now_in_use() {
        let mut snap = catalogue_snap();
        let mut p = HubPanel::default();
        let at = dvec2(5.0, 5.0);
        p.hits.push((HubHit::Delete(3), rect(0.0, 0.0, 10.0, 10.0)));
        assert_eq!(p.click(at, &snap), None);
        assert!(p.confirm.is_some());
        snap.activity.push(crate::hub_control::Activity {
            model: "tts-disk".into(), app: "Reader".into(), tokens_per_s: None, progress: None, stage: String::new(),
        });
        p.hits[0].0 = HubHit::ConfirmYes;
        assert_eq!(p.click(at, &snap), None);
        assert_eq!(p.confirm, None);
    }

    #[test]
    fn model_card_fit_and_compute_modes_follow_the_snapshot() {
        let mut snap = hub(Some(65536));
        snap.admission = Some(crate::hub_control::Admission { mode: ComputeMode::Automatic, open: true, reason: String::new() });
        let mut p = HubPanel::default();
        let wide = Cards::layout(&p, &snap, 468.0);
        let narrow = Cards::layout(&p, &snap, 300.0);
        assert_eq!(wide.activity, 0.0);
        assert_eq!(narrow.compute, wide.compute + CONTEXT);
        assert_eq!(narrow.catalogue, wide.catalogue + 32.0);
        assert_eq!(wide.height(), wide.compute + CARD_GAP + wide.catalogue);
        for (i, mode) in ComputeMode::ALL.into_iter().enumerate() {
            p.hits = vec![(HubHit::Compute(i), rect(0.0, 0.0, 10.0, 10.0))];
            assert_eq!(p.click(dvec2(5.0, 5.0), &snap), (mode != ComputeMode::Automatic).then_some(HubCommand::SetCompute(mode)));
        }
    }

    #[test]
    fn a_press_becomes_the_command_of_its_target() {
        let mut p = HubPanel::default();
        let snap = hub(None);
        let at = dvec2(5.0, 5.0);
        p.hits.push((HubHit::Model(0), rect(0.0, 0.0, 10.0, 10.0)));
        assert_eq!(p.click(at, &snap), Some(HubCommand::Unload("q".into())));
        p.hits = vec![(HubHit::Context(true), rect(0.0, 0.0, 10.0, 10.0))];
        assert_eq!(p.click(at, &snap), Some(HubCommand::SetContext(49152)));
        assert!(p.hover(at) && !p.hover(at), "hover reports a change once");
        assert_eq!(p.click(dvec2(50.0, 50.0), &snap), None, "outside every target");
    }
}
