//! The Usage tab shows the signed-in account's limits and seven-day history directly in
//! each provider card. Other accounts follow in headroom order. Selecting any account adds
//! exact timestamps and a larger trace. Only a fresh, signed-in Codex account with credit
//! can request a reset, and spending it takes a second click on that account's confirmation.

use super::{Hit, HubAppView, ViewState};
use crate::usage::{clock_label, countdown, plan_label, Busy, Limit, Provider, ProviderState, UsageWindow, POLL_SECONDS};
use crate::usage_history::{AccountHistory, Sample, SampleWindow, LOCAL_ACCOUNT};
use makepad_ai_hub_panel::style::{self, Button};
use makepad_shell_kit::graph::{trace, Span};
use makepad_shell_kit::ui::{cut_top, inset, rect, HAlign, Ico};
use makepad_shell_kit::{alpha, ShellTokens};
use makepad_widgets::*;

/// Tighter than the panel's shared card rhythm: every provider shows without scrolling.
const USAGE_CARD_GAP: f64 = 6.0;
const USAGE_INSET: f64 = 11.0;
const CARD_BOTTOM: f64 = 5.0;
const TOOLBAR_H: f64 = 30.0;
const HEAD_H: f64 = 26.0;
const NOTE_H: f64 = 18.0;
const ACCOUNT_H: f64 = 22.0;
const SAVED_H: f64 = 26.0;
const CONFIRM_H: f64 = 30.0;
const METER_H: f64 = 17.0;
const SPARK_H: f64 = 22.0;
const LARGE_SPARK_H: f64 = 60.0;
/// A saved line's limit: a text line right over its bar.
const CELL_TEXT_H: f64 = 13.0;
const CELL_BAR_H: f64 = 3.5;
const CELL_H: f64 = 18.0;
const METER_LABEL_W: f64 = 56.0;
const PCT_W: f64 = 40.0;
/// The account's dot, before its name.
const DOT_W: f64 = 14.0;
/// The account's name keeps at least this much of its line.
const LABEL_MIN: f64 = 64.0;
/// The open/closed chevron that ends a line.
const CHEVRON_W: f64 = 14.0;
/// How long a reset that changed nothing (or failed) says so (s).
const RESET_NOTE_SECS: u64 = 180;

/// On narrow rows the percentage itself carries the bar's colour.
fn level(used: f64, free: bool, tok: &ShellTokens) -> Vec4f {
    let status = tok.status_text();
    if free {
        status.ok
    } else if used >= 90.0 {
        status.err
    } else if used >= 80.0 {
        status.warn
    } else {
        status.req
    }
}

/// The traces show the last week.
const TRACE_SECS: u64 = 7 * 86400;

/// An account's limit as it stands now: a window whose reset passed is free again.
fn effective(w: Option<&SampleWindow>, now: u64) -> Option<f64> {
    let w = w?;
    if w.reset_at.is_some_and(|at| at <= now) {
        return Some(0.0);
    }
    w.used
}

/// Every reset of the account's last reading passed (none unknown): it is fresh again.
pub(super) fn available(sample: &Sample, now: u64) -> bool {
    let mut windows = Limit::ALL.into_iter().filter_map(|limit| sample.window(limit)).peekable();
    windows.peek().is_some() && windows.all(|w| w.reset_at.is_some_and(|at| at <= now))
}

/// The other accounts in the order to switch to: available ones, then the least used week,
/// then the most recently seen.
pub(super) fn switch_order<'a>(accounts: &'a [AccountHistory], current: Option<&str>, now: u64) -> Vec<&'a AccountHistory> {
    let mut others: Vec<&AccountHistory> = accounts.iter().filter(|a| Some(a.email.as_str()) != current).collect();
    let key = |a: &AccountHistory| {
        let latest = a.latest();
        let free = latest.is_some_and(|s| available(s, now));
        let week = latest.and_then(|s| [s.week.as_ref(), s.fable.as_ref(), s.neon.as_ref()].into_iter().filter_map(|w| effective(w, now)).reduce(f64::max)).unwrap_or(f64::INFINITY);
        (!free, week)
    };
    others.sort_by(|a, b| {
        let (ka, kb) = (key(a), key(b));
        ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1)).then(b.last_checked_at.cmp(&a.last_checked_at))
    });
    others
}

/// One limit of an account's line as it stands now.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Cell {
    pub limit: Limit,
    /// The used share (0 once its reset passed; None: the CLI did not say).
    pub used: Option<f64>,
    pub reset_at: Option<u64>,
    pub reset_text: Option<String>,
    /// Its reset passed: free again.
    pub free: bool,
}

impl Cell {
    fn new(limit: Limit, used: Option<f64>, reset_at: Option<u64>, reset_text: Option<String>, now: u64) -> Cell {
        let free = reset_at.is_some_and(|at| at <= now);
        Cell { limit, used: if free { Some(0.0) } else { used }, reset_at, reset_text, free }
    }

    fn window(&self) -> UsageWindow {
        UsageWindow { name: String::new(), limit: Some(self.limit), used_percent: self.used, reset_at: self.reset_at, reset_text: self.reset_text.clone() }
    }
}

/// One account's line.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Row {
    pub email: String,
    pub plan: Option<String>,
    /// The account signed in now.
    pub current: bool,
    /// Its numbers are the latest read's (else an earlier one's: dimmed and dated).
    pub fresh: bool,
    pub read_at: u64,
    pub cells: Vec<Cell>,
    /// Every reset passed: the account is fresh again.
    pub available: bool,
    pub reset_credits: Option<u32>,
    /// One of its free resets can be spent from here: Codex's account signed in now, with
    /// resets left, its CLI answering.
    pub can_reset: bool,
}

fn sample_cells(sample: &Sample, now: u64) -> Vec<Cell> {
    Limit::ALL.iter().filter_map(|l| sample.window(*l).map(|w| Cell::new(*l, w.used, w.reset_at, w.reset_text.clone(), now))).collect()
}

fn history_row(account: &AccountHistory, sample: &Sample, current: bool, now: u64) -> Row {
    let cells = sample_cells(sample, now);
    Row {
        email: account.email.clone(),
        plan: account.plan.clone(),
        current,
        fresh: false,
        read_at: sample.at,
        available: available(sample, now),
        cells,
        reset_credits: account.reset_credits,
        can_reset: false,
    }
}

/// A tool's lines: the account signed in now first (its latest reading, else the last one it
/// had), then every other account seen, in the order to switch to.
pub(super) fn rows(state: &ProviderState, now: u64) -> Vec<Row> {
    let current = state.latest.account.clone().or_else(|| {
        (state.provider == Provider::Agy && state.latest.stuck.is_none() && state.shown().is_some()).then(|| LOCAL_ACCOUNT.to_owned())
    });
    let mut out = Vec::new();
    if let Some(email) = &current {
        let history = state.accounts.iter().find(|a| &a.email == email);
        if let Some((at, reading)) = state.shown() {
            let fresh = at == state.checked_at && state.latest.error.is_none() && state.latest.stuck.is_none() && !stale(state, now);
            let cells: Vec<Cell> = Limit::ALL.iter().filter_map(|l| reading.window(*l).map(|w| Cell::new(*l, w.used_percent, w.reset_at, w.reset_text.clone(), now))).collect();
            out.push(Row {
                email: email.clone(),
                plan: reading.plan.clone().or_else(|| history.and_then(|h| h.plan.clone())),
                current: true,
                fresh,
                read_at: at,
                available: !cells.is_empty() && cells.iter().all(|c| c.free),
                cells,
                reset_credits: reading.reset_credits,
                can_reset: state.provider == Provider::Codex && fresh && !busy(state) && reading.reset_credits.is_some_and(|n| n > 0),
            });
        } else if let Some((account, sample)) = history.and_then(|h| h.latest().map(|s| (h, s))) {
            out.push(history_row(account, sample, true, now));
        }
    }
    for account in switch_order(&state.accounts, current.as_deref(), now) {
        if let Some(sample) = account.latest() {
            out.push(history_row(account, sample, false, now));
        }
    }
    out
}

/// An account as its line names it, never its whole address: the start of its name, the
/// digits it ends in (what tells `name1@` from `name2@`) and the start of its domain.
pub(super) fn account_label(email: &str) -> String {
    if email == LOCAL_ACCOUNT {
        return "Account".into();
    }
    let (local, domain) = email.split_once('@').unwrap_or((email, ""));
    let digits = local.chars().rev().take_while(char::is_ascii_digit).count();
    let stem: Vec<char> = local.chars().take(local.chars().count() - digits).collect();
    let mut label: String = stem.iter().take(3).collect();
    if stem.len() > 3 {
        label.push('\u{2026}');
    }
    let tail: Vec<char> = local.chars().skip(stem.len()).collect();
    if tail.len() > 3 {
        label.push('\u{2026}');
    }
    label.extend(tail.iter().skip(tail.len().saturating_sub(3)));
    if let Some(head) = domain.split('.').next().filter(|d| !d.is_empty()) {
        label.push('@');
        label.extend(head.chars().take(2));
        label.push('\u{2026}');
    }
    label
}

/// A reset as few characters: `45m`, `5h`, `6d` (`units` 2: `2h 13m`, `6d 2h`, a zero second
/// unit left out).
pub(super) fn short_countdown(secs: u64, units: u8) -> String {
    let m = secs.div_ceil(60);
    let (big, small, b, s) = match m {
        m if m < 60 => return format!("{m}m"),
        m if m < 1440 => (m / 60, m % 60, "h", "m"),
        m => (m / 1440, (m % 1440) / 60, "d", "h"),
    };
    if units == 1 || small == 0 { format!("{big}{b}") } else { format!("{big}{b} {small}{s}") }
}

/// A full meter has a name, percentage and two-unit countdown over its bar. As space
/// shrinks, shorten the countdown, drop it, then keep just the percentage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fit {
    Full,
    Compact,
    Tight,
    Bare,
}

impl Fit {
    const ALL: [Fit; 4] = [Fit::Full, Fit::Compact, Fit::Tight, Fit::Bare];

    /// Widths above the bar for the name, percentage and countdown.
    fn parts(self) -> [f64; 3] {
        match self {
            Fit::Full => [48.0, 30.0, 55.0],
            Fit::Compact => [20.0, 30.0, 27.0],
            Fit::Tight => [13.0, 29.0, 0.0],
            Fit::Bare => [0.0, 28.0, 0.0],
        }
    }

    fn gap(self) -> f64 {
        match self {
            Fit::Full => 16.0,
            Fit::Compact => 12.0,
            Fit::Tight => 10.0,
            Fit::Bare => 6.0,
        }
    }

    /// One limit's width, the gap before it included.
    fn cell_w(self) -> f64 {
        self.parts().iter().sum::<f64>() + self.gap()
    }
}

/// The fullest fit whose limits leave the account's name its minimum width on one line of
/// `row_w`, with `trailing` taken at its end (the reset button).
pub(super) fn fit(row_w: f64, cells: usize, trailing: f64) -> Fit {
    Fit::ALL.into_iter().find(|f| DOT_W + LABEL_MIN + cells as f64 * f.cell_w() + trailing + CHEVRON_W <= row_w).unwrap_or(Fit::Bare)
}

/// The limit columns a tool's lines share, so its accounts' bars line up: each limit any of
/// its lines has, in order, at one fit; a line without a limit leaves its column empty.
pub(super) struct Columns {
    pub limits: Vec<Limit>,
    pub fit: Fit,
    /// The reset button's width (0: no line offers one).
    pub reset_w: f64,
}

impl Columns {
    pub(super) fn of(lines: &[Row], row_w: f64, reset_w: f64) -> Columns {
        let limits: Vec<Limit> = Limit::ALL.into_iter().filter(|l| lines.iter().any(|r| r.cells.iter().any(|c| c.limit == *l))).collect();
        let fit = fit(row_w, limits.len(), Self::trailing(reset_w));
        Columns { limits, fit, reset_w }
    }

    /// What the line keeps between its limits and its chevron.
    fn trailing(reset_w: f64) -> f64 {
        if reset_w > 0.0 { reset_w + 8.0 } else { 2.0 }
    }

    /// Where the limits start on a line ending at `right`.
    fn start(&self, right: f64) -> f64 {
        right - CHEVRON_W - Self::trailing(self.reset_w) - self.fit.cell_w() * self.limits.len() as f64
    }
}

fn stale(state: &ProviderState, now: u64) -> bool {
    state.next_at != 0 && now > state.next_at
}

/// What a tool's header says about its last read.
pub(super) fn status_text(state: &ProviderState, now: u64) -> (String, bool) {
    match state.busy {
        Busy::Reconnecting => return ("reconnecting\u{2026}".into(), false),
        Busy::Resetting => return ("resetting the limits\u{2026}".into(), false),
        Busy::Reading => return ("reading\u{2026}".into(), false),
        _ => {}
    }
    if let Some(stuck) = state.latest.stuck {
        return (stuck.label().into(), true);
    }
    if state.latest.error.is_none() && state.checked_at > 0 {
        return (format!("Updated {}", ago(now.saturating_sub(state.checked_at))), stale(state, now));
    }
    let last_ok = state.last_ok.as_ref().map(|(at, _)| *at);
    match last_ok {
        // no reading for more than one poll interval
        Some(at) if state.checked_at.saturating_sub(at) > POLL_SECONDS => (format!("no answer since {}", clock_label(at, now)), true),
        Some(at) => (format!("not read since {}", clock_label(at, now)), true),
        None if state.checked_at == 0 => ("reading\u{2026}".into(), false),
        None => ("not read".into(), true),
    }
}

/// What the person's last Reset limits says for a while, when it changed nothing or failed (a
/// reset that went through says nothing: the refreshed limits show it).
pub(super) fn reset_note(state: &ProviderState, now: u64) -> Option<(String, bool)> {
    let note = state.reset.as_ref().filter(|n| now.saturating_sub(n.at) < RESET_NOTE_SECS)?;
    match &note.outcome {
        Ok(outcome) => outcome.note().map(|(text, warn)| (format!("Reset limits: {text}"), warn)),
        Err(error) => Some((format!("Reset limits: {error}"), true)),
    }
}

fn ago(secs: u64) -> String {
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

/// A window's reset: `available` once it passed, else its time and the countdown.
pub(super) fn reset_text(w: &UsageWindow, now: u64) -> (String, bool) {
    match w.reset_at {
        Some(at) if at <= now => (format!("available (reset {})", clock_label(at, now)), true),
        Some(at) => (format!("{} \u{b7} in {}", clock_label(at, now), countdown(at - now)), false),
        None => (w.reset_text.as_deref().map(|t| t.trim_start_matches("Resets ").trim_start_matches("resets ").to_string()).unwrap_or_else(|| "reset unknown".into()), false),
    }
}

fn short_name(limit: Limit) -> &'static str {
    match limit {
        Limit::Session => "S",
        Limit::Week => "W",
        Limit::Fable => "F",
        Limit::Neon => "N",
    }
}

/// A visible account can contribute at most one graph, in its compact or expanded form.
struct Account<'a> {
    line: &'a Row,
    expanded: bool,
    confirming: bool,
    samples: &'a [Sample],
}

impl<'a> Account<'a> {
    fn new(line: &'a Row, state: &'a ProviderState, expanded: Option<&(Provider, String)>, confirm: Option<&(Provider, String)>) -> Self {
        let matches = |(p, email): &(Provider, String)| *p == state.provider && *email == line.email;
        let expanded = expanded.is_some_and(matches);
        let confirming = line.can_reset && confirm.is_some_and(matches);
        // Only look up traces for the signed-in and expanded accounts.
        let samples = if expanded || line.current {
            state.accounts.iter().find(|h| h.email == line.email).map(|h| h.samples.as_slice()).unwrap_or_default()
        } else {
            &[]
        };
        Self { line, expanded, confirming, samples }
    }

    fn title_h(&self) -> f64 {
        if self.line.current { ACCOUNT_H } else { SAVED_H }
    }

    fn graph_h(&self) -> f64 {
        if self.samples.len() < 2 { 0.0 } else if self.expanded { LARGE_SPARK_H } else { SPARK_H }
    }

    fn height(&self) -> f64 {
        let meters = if self.line.current || self.expanded { self.line.cells.len() as f64 * METER_H } else { 0.0 };
        let confirmation = if self.confirming { CONFIRM_H } else { 0.0 };
        let note = if self.expanded { NOTE_H } else { 0.0 };
        self.title_h() + meters + confirmation + note + self.graph_h()
    }
}

/// A provider's card: its header, notes and accounts over the bottom padding.
fn card_height(notes: usize, accounts: &[Account]) -> f64 {
    let body = notes as f64 * NOTE_H + accounts.iter().map(Account::height).sum::<f64>();
    HEAD_H + if body > 0.0 { body + CARD_BOTTOM } else { 0.0 }
}

/// When a saved account was read, longest wording first; the line takes what fits.
fn saved_status(line: &Row, now: u64) -> [String; 2] {
    if line.available {
        return ["Available".into(), "Free".into()];
    }
    let age = short_countdown(now.saturating_sub(line.read_at).max(1), 1);
    [format!("{age} ago"), age]
}

fn centered(row: Rect, x: f64, w: f64, h: f64) -> Rect {
    rect(x, row.pos.y + (row.size.y - h) * 0.5, w, h)
}

fn busy(state: &ProviderState) -> bool {
    matches!(state.busy, Busy::Resetting | Busy::Reconnecting)
}

impl HubAppView {
    pub(super) fn draw_usage(&mut self, cx: &mut Cx2d, tok: &ShellTokens, fg: Vec4f, rest: Rect, st: &ViewState) -> Rect {
        self.rows.clear();
        let (head, mut rest) = cut_top(rest, TOOLBAR_H);
        let on = st.settings.usage;
        let sw = style::switch(cx, &mut self.d, tok, head, on, self.hot == Some(Hit::Usage));
        self.hits.push((Hit::Usage, inset(sw, -4.0)));
        let now = st.now_ms / 1000;
        let mut end = sw.pos.x - 12.0;
        if on && !st.usage.is_empty() {
            let b = centered(head, end - 86.0, 86.0, 22.0);
            if st.usage.iter().any(|s| busy(s)) {
                self.d.label(cx, b, true, 11.0, style::muted_text(tok), HAlign::Center, "Updating…");
            } else {
                style::button(cx, &mut self.d, tok, b, "Refresh all", Button::Primary, self.hot == Some(Hit::RefreshAll));
                self.hits.push((Hit::RefreshAll, b));
            }
            end = b.pos.x - 10.0;
        }
        let title = "CLI Model Usage";
        let title_w = self.d.measure(cx, true, 13.0, title).ceil().min(end - head.pos.x);
        style::heading(cx, &mut self.d, tok, rect(head.pos.x, head.pos.y, title_w, head.size.y), title);
        let summary_x = head.pos.x + title_w + 10.0;
        let summary = if !on {
            "Paused".into()
        } else if st.usage.is_empty() {
            "Waiting for providers…".into()
        } else {
            let n = st.usage.len();
            format!("{n} provider{}", if n == 1 { "" } else { "s" })
        };
        if end - summary_x >= self.d.measure(cx, false, 11.0, &summary) {
            self.d.label(cx, rect(summary_x, head.pos.y, end - summary_x, head.size.y), false, 11.0, style::muted_text(tok), HAlign::Left, &summary);
        }
        if !on {
            self.confirm = None;
            let (card, rest) = cut_top(rest, 40.0);
            style::card(cx, &mut self.d, tok, card);
            let text = rect(card.pos.x + USAGE_INSET, card.pos.y, card.size.x - 2.0 * USAGE_INSET, card.size.y);
            self.d.label_elided(cx, text, false, 12.0, style::muted_text(tok), HAlign::Left, "Turn on usage to read limits and history from your CLIs.");
            return rest;
        }

        // A confirmation belongs to one account and is discarded if its credit or identity changes.
        let mut confirming = false;
        let mut first = true;
        for provider in Provider::ALL {
            let Some(state) = st.usage.iter().find(|s| s.provider == provider) else { continue };
            if !first {
                rest = cut_top(rest, USAGE_CARD_GAP).1;
            }
            first = false;
            let lines = rows(state, now);
            let accounts: Vec<_> = lines.iter()
                .map(|line| Account::new(line, state, self.expanded.as_ref(), self.confirm.as_ref()))
                .collect();
            let read_error = state.latest.error.as_deref()
                .filter(|_| state.latest.stuck.is_none() && state.checked_at > 0 && state.busy != Busy::Reconnecting)
                .map(|e| (e, true));
            let reset = reset_note(state, now);
            let notes = [read_error, reset.as_ref().map(|(s, warn)| (s.as_str(), *warn)), state.history_error.as_deref().map(|e| (e, true))];
            let (card, next) = cut_top(rest, card_height(notes.iter().flatten().count(), &accounts));
            rest = next;
            style::card(cx, &mut self.d, tok, card);
            let inner = rect(card.pos.x + USAGE_INSET, card.pos.y, card.size.x - 2.0 * USAGE_INSET, card.size.y);
            let (row, mut body) = cut_top(inner, HEAD_H);
            self.provider_header(cx, tok, row, state, now);
            for (note, warn) in notes.into_iter().flatten() {
                let (r, next) = cut_top(body, NOTE_H);
                let ink = if warn { tok.status_text().warn } else { style::muted_text(tok) };
                self.d.label_elided(cx, r, false, 11.0, ink, HAlign::Left, note);
                body = next;
            }

            let columns = Columns::of(&lines, body.size.x, 0.0);
            for account in accounts {
                confirming |= account.confirming;
                let i = self.rows.len();
                self.rows.push((provider, account.line.email.clone()));
                let (row, next) = cut_top(body, account.height());
                body = next;
                if !account.line.current {
                    style::divider(cx, &mut self.d, tok, row);
                }
                let (title, mut details) = cut_top(row, account.title_h());
                let hit = Hit::Row(i);
                self.hits.push((hit, row));
                if self.hot == Some(hit) {
                    self.d.rounded(cx, centered(title, title.pos.x - 5.0, title.size.x + 10.0, title.size.y - 2.0), alpha(fg, 0.045), 7.0);
                }
                self.account_title(cx, tok, title, &account, i, &columns, now);
                if account.confirming {
                    let (banner, next) = cut_top(details, CONFIRM_H);
                    details = next;
                    self.reset_banner(cx, tok, banner, account.line.reset_credits.unwrap_or_default(), i);
                }
                if account.line.current || account.expanded {
                    self.account_detail(cx, tok, details, &account, now);
                }
            }
        }
        if !confirming {
            self.confirm = None;
        }
        rest
    }

    fn provider_header(&mut self, cx: &mut Cx2d, tok: &ShellTokens, row: Rect, state: &ProviderState, now: u64) {
        let (status, trouble) = status_text(state, now);
        let action = if trouble { "Reconnect" } else { "Refresh" };
        let mut end = row.pos.x + row.size.x;
        if !busy(state) {
            let w = self.d.measure(cx, true, 11.0, action).ceil() + 18.0;
            let b = centered(row, end - w, w, 20.0);
            let hit = Hit::Reconnect(state.provider);
            let kind = if trouble { Button::Primary } else { Button::Secondary };
            style::button(cx, &mut self.d, tok, b, action, kind, self.hot == Some(hit));
            self.hits.push((hit, b));
            end = b.pos.x - 8.0;
        }
        let name = state.provider.label();
        let name_w = self.d.measure(cx, true, 13.0, name).ceil().min(end - row.pos.x);
        self.d.label_elided(cx, rect(row.pos.x, row.pos.y, name_w, row.size.y), true, 13.0, tok.popups.text, HAlign::Left, name);
        let x = row.pos.x + name_w + 8.0;
        let badge_w = (self.d.measure(cx, true, 10.5, &status).ceil() + 17.0).min(end - x);
        if badge_w > 24.0 {
            let color = if trouble { tok.status_text().warn } else if state.busy != Busy::Idle { tok.status_text().req } else { style::muted_text(tok) };
            style::badge(cx, &mut self.d, tok, centered(row, x, badge_w, 17.0), &status, color, false);
        }
    }

    fn account_title(&mut self, cx: &mut Cx2d, tok: &ShellTokens, r: Rect, account: &Account, i: usize, columns: &Columns, now: u64) {
        let line = account.line;
        let fg = tok.popups.text;
        let dim = style::muted_text(tok);
        let ink = if line.fresh { fg } else { dim };
        let dot = if line.current && line.fresh || line.available { tok.status_colors().ok } else { style::subtle_text(tok) };
        let right = r.pos.x + r.size.x;
        let chevron = rect(right - CHEVRON_W, r.pos.y, CHEVRON_W, r.size.y);
        self.d.icon_centered(cx, if account.expanded { Ico::ChevronDown } else { Ico::ChevronRight }, chevron, 11.0, dim);
        let mut end = chevron.pos.x - 8.0;
        if line.can_reset && !account.confirming {
            let text = format!("Reset limits ({})", line.reset_credits.unwrap_or_default());
            let w = (self.d.measure(cx, true, 11.0, &text).ceil() + 20.0).min(end - r.pos.x - DOT_W - 24.0);
            let b = centered(r, end - w, w, 19.0);
            let hit = Hit::Reset(i);
            self.d.rounded(cx, b, alpha(style::accent(tok), 0.10), 9.5);
            style::button(cx, &mut self.d, tok, b, &text, Button::Ghost, self.hot == Some(hit));
            self.hits.push((hit, b));
            end = b.pos.x - 8.0;
        }
        if !line.current && !account.expanded {
            let start = columns.start(right);
            let cw = columns.fit.cell_w();
            for cell in &line.cells {
                let Some(k) = columns.limits.iter().position(|l| *l == cell.limit) else { continue };
                let x = start + k as f64 * cw + columns.fit.gap() * 0.5;
                self.cell(cx, tok, rect(x, r.pos.y, cw - columns.fit.gap(), r.size.y), cell, columns.fit, now);
            }
            end = start;
        }
        let x = r.pos.x + DOT_W;
        let cap = (end - x).max(0.0);
        let name = account_label(&line.email);
        let mut w = self.d.measure(cx, line.current, 11.5, &name).ceil().min(cap);
        self.d.rounded(cx, centered(r, r.pos.x + 1.0, 7.0, 7.0), dot, 3.5);
        self.d.label_elided(cx, rect(x, r.pos.y, w, r.size.y), line.current, 11.5, ink, HAlign::Left, &name);
        if !line.current {
            for text in saved_status(line, now) {
                let text_w = self.d.measure(cx, false, 10.5, &text).ceil();
                if w + 7.0 + text_w <= cap {
                    self.d.label(cx, rect(x + w + 7.0, r.pos.y, text_w, r.size.y), false, 10.5, dim, HAlign::Left, &text);
                    w += 7.0 + text_w;
                    break;
                }
            }
        }
        if let Some(plan) = &line.plan {
            let plan = plan_label(plan);
            let plan_w = self.d.measure(cx, true, 10.5, &plan).ceil() + 14.0;
            if w + 8.0 + plan_w <= cap {
                style::badge(cx, &mut self.d, tok, centered(r, x + w + 8.0, plan_w, 16.0), &plan, tok.status_text().req, false);
            }
        }
    }

    fn account_detail(&mut self, cx: &mut Cx2d, tok: &ShellTokens, mut body: Rect, account: &Account, now: u64) {
        for cell in &account.line.cells {
            let (meter, next) = cut_top(body, METER_H);
            self.meter(cx, tok, meter, cell, account, now);
            body = next;
        }
        if account.expanded {
            let (note, next) = cut_top(body, NOTE_H);
            body = next;
            let mut text = format!("Read {}", clock_label(account.line.read_at, now));
            if let Some(n) = account.line.reset_credits {
                let suffix = if n == 1 { "" } else { "s" };
                text.push_str(&format!("  ·  {n} free reset{suffix} left"));
            }
            self.d.label_elided(cx, note, false, 11.0, style::muted_text(tok), HAlign::Left, &text);
        }
        if account.graph_h() > 0.0 {
            self.spark(cx, tok, body, account.samples, now);
        }
    }

    fn reset_banner(&mut self, cx: &mut Cx2d, tok: &ShellTokens, row: Rect, n: u32, i: usize) {
        let r = centered(row, row.pos.x, row.size.x, row.size.y - 4.0);
        self.d.rounded(cx, r, alpha(tok.status_colors().warn, 0.10), 8.0);
        let mut end = r.pos.x + r.size.x - 5.0;
        for (text, hit, kind) in [("Use", Hit::ResetConfirm(i), Button::Primary), ("Cancel", Hit::ResetCancel(i), Button::Secondary)] {
            let w = (self.d.measure(cx, true, 11.0, text).ceil() + 20.0).min(r.size.x * 0.29);
            let b = centered(r, end - w, w, 20.0);
            style::button(cx, &mut self.d, tok, b, text, kind, self.hot == Some(hit));
            self.hits.push((hit, b));
            end = b.pos.x - 6.0;
        }
        let suffix = if n == 1 { "" } else { "s" };
        let room = end - r.pos.x - 10.0;
        let mut question = format!("Use 1 of {n} reset{suffix}?");
        if self.d.measure(cx, true, 11.0, &question) > room {
            question = format!("1 of {n}?");
        }
        self.d.label_elided(cx, rect(r.pos.x + 10.0, r.pos.y, room, r.size.y), true, 11.0, tok.popups.text, HAlign::Left, &question);
    }

    /// A compact meter on a saved account row, aligned with the same limit on other rows.
    fn cell(&mut self, cx: &mut Cx2d, tok: &ShellTokens, r: Rect, c: &Cell, fit: Fit, now: u64) {
        let dim = style::muted_text(tok);
        let [name_w, pct_w, reset_w] = fit.parts();
        let used = c.used.unwrap_or_default();
        let color = level(used, c.free, tok);
        let y = r.pos.y + (r.size.y - CELL_H) * 0.5;
        let label = if fit == Fit::Full { c.limit.label() } else { short_name(c.limit) };
        let (y, h) = if fit != Fit::Bare {
            style::bar(cx, &mut self.d, tok, rect(r.pos.x, y + CELL_H - CELL_BAR_H, r.size.x, CELL_BAR_H), used / 100.0, alpha(color, 0.74));
            self.d.label_elided(cx, rect(r.pos.x, y, name_w, CELL_TEXT_H), false, 10.5, dim, HAlign::Left, label);
            (y, CELL_TEXT_H)
        } else {
            (r.pos.y, r.size.y)
        };
        let pct = c.used.map_or_else(|| "—".into(), |p| format!("{p:.0}%"));
        let ink = if c.free || fit == Fit::Bare { color } else { dim };
        self.d.mono_label_elided(cx, rect(r.pos.x + name_w, y, pct_w, h), false, 10.5, ink, HAlign::Right, &pct);
        if reset_w > 0.0 {
            if let Some(at) = c.reset_at.filter(|at| *at > now) {
                let text = short_countdown(at - now, if fit == Fit::Full { 2 } else { 1 });
                self.d.mono_label_elided(cx, rect(r.pos.x + name_w + pct_w, y, reset_w, h), false, 10.5, dim, HAlign::Right, &text);
            }
        }
    }

    /// The signed-in account and any expanded account use full-width meters. Expansion
    /// makes room for exact reset times by shortening the bars.
    fn meter(&mut self, cx: &mut Cx2d, tok: &ShellTokens, r: Rect, c: &Cell, account: &Account, now: u64) {
        let dim = style::muted_text(tok);
        let ink = if account.line.fresh { tok.popups.text } else { dim };
        let used = c.used.unwrap_or_default();
        let color = level(used, c.free, tok);
        let reset = match c.reset_at {
            Some(at) if !account.expanded && at > now => format!("resets in {}", short_countdown(at - now, 2)),
            Some(_) if !account.expanded => "Available".to_string(),
            _ => reset_text(&c.window(), now).0,
        };
        let reset_w = if account.expanded {
            // Leave room for dates across New Year and the UTC suffix on unzoned hosts.
            193.0_f64.max(self.d.mono_measure(cx, false, 10.5, &reset).ceil() + 10.0)
        } else { 118.0 };
        let reset_w = reset_w.min((r.size.x - METER_LABEL_W - PCT_W - 40.0).max(0.0));
        let bar_x = r.pos.x + METER_LABEL_W;
        let bar_w = (r.size.x - METER_LABEL_W - PCT_W - reset_w).max(0.0);
        let bar = centered(r, bar_x, bar_w, 5.5);
        self.d.label_elided(cx, rect(r.pos.x, r.pos.y, METER_LABEL_W - 5.0, r.size.y), false, 11.0, dim, HAlign::Left, c.limit.label());
        style::bar(cx, &mut self.d, tok, bar, used / 100.0, if account.line.fresh { color } else { alpha(color, 0.62) });
        let pct = c.used.map_or_else(|| "—".into(), |p| format!("{p:.0}%"));
        self.d.mono_label_elided(cx, rect(bar_x + bar_w, r.pos.y, PCT_W, r.size.y), true, 11.0, ink, HAlign::Right, &pct);
        let countdown = rect(r.pos.x + r.size.x - reset_w + 6.0, r.pos.y, reset_w - 6.0, r.size.y);
        self.d.mono_label_elided(cx, countdown, false, 10.5, if c.free { color } else { dim }, HAlign::Right, &reset);
    }

    fn spark(&mut self, cx: &mut Cx2d, tok: &ShellTokens, r: Rect, samples: &[Sample], now: u64) {
        let plot = rect(r.pos.x + METER_LABEL_W, r.pos.y + 2.0, r.size.x - METER_LABEL_W, r.size.y - 5.0);
        self.d.label(cx, rect(r.pos.x, r.pos.y, METER_LABEL_W, r.size.y), false, 11.0, style::muted_text(tok), HAlign::Left, "7 days");
        style::divider(cx, &mut self.d, tok, rect(plot.pos.x, plot.pos.y + plot.size.y - 1.0, plot.size.x, 1.0));
        let span = Span { t0: now.saturating_sub(TRACE_SECS) as f64, t1: now as f64, lo: 0.0, hi: 100.0 };
        let colors = tok.status_colors();
        let traces: &[_] = if samples.iter().any(|s| s.week.is_some() || s.fable.is_some() || s.neon.is_some()) {
            &[(Limit::Fable, colors.warn), (Limit::Neon, colors.ok), (Limit::Week, style::accent(tok))]
        } else {
            &[(Limit::Session, colors.req)]
        };
        for &(limit, color) in traces {
            let mut points = samples.iter().filter_map(|s| s.window(limit).map(|w| (s.at as f64, w.used.map_or(f32::NAN, |u| u as f32))));
            trace(&mut self.g, cx, plot, &mut points, span, TRACE_SECS as f64, color, 0.20, 1.7);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{HEADER_GAP, HEADER_H, PAD, TABS_GAP, TABS_H, TOP_GAP};
    use crate::usage::{Reading, ResetNote, ResetOutcome, Stuck, UsageWindow};
    use std::sync::Arc;

    #[test]
    fn usage_colours_follow_the_theme_and_limit_thresholds() {
        for is_dark in [0.0, 1.0] {
            let tok = ShellTokens { is_dark, ..ShellTokens::default() };
            let status = tok.status_text();
            assert_eq!(level(79.9, false, &tok), status.req);
            assert_eq!(level(80.0, false, &tok), status.warn);
            assert_eq!(level(90.0, false, &tok), status.err);
            assert_eq!(level(0.0, true, &tok), status.ok);
        }
    }

    fn week(used: f64, reset_at: u64) -> Reading {
        Reading {
            account: Some("user@example.com".into()),
            windows: vec![UsageWindow { name: "7-day".into(), limit: Some(Limit::Week), used_percent: Some(used), reset_at: Some(reset_at), reset_text: None }],
            ..Default::default()
        }
    }

    /// A read that fails says so with the time of the last good one; past one poll interval
    /// it is "no answer since"; a CLI at a login says it is stuck.
    #[test]
    fn a_failed_or_stuck_read_says_so_and_dates_the_last_numbers() {
        let t0 = 1_800_000_000;
        let mut s = ProviderState { provider: Provider::Codex, checked_at: t0, latest: week(40.0, t0 + 3600), last_ok: Some((t0, week(40.0, t0 + 3600))), ..Default::default() };
        assert_eq!(status_text(&s, t0 + 120), ("Updated 2m ago".into(), false));
        s.latest = Reading::failed(Some("user@example.com".into()), "timed out");
        s.checked_at = t0 + POLL_SECONDS;
        assert!(status_text(&s, t0 + POLL_SECONDS).0.starts_with("not read since "));
        s.checked_at = t0 + 2 * POLL_SECONDS;
        let (text, trouble) = status_text(&s, t0 + 2 * POLL_SECONDS);
        assert!(text.starts_with("no answer since ") && trouble, "{text}");
        s.latest.stuck = Some(Stuck::Login);
        assert_eq!(status_text(&s, t0 + 2 * POLL_SECONDS).0, "stuck: waiting for login");
        s.busy = Busy::Reconnecting;
        assert_eq!(status_text(&s, t0).0, "reconnecting\u{2026}");
    }

    fn account(email: &str, week: f64, reset_at: u64, checked: u64) -> AccountHistory {
        let w = SampleWindow { used: Some(week), reset_at: Some(reset_at), reset_text: None };
        AccountHistory { email: email.into(), last_checked_at: checked, samples: vec![Sample { at: checked, week: Some(w), ..Default::default() }], ..Default::default() }
    }

    #[test]
    fn inline_history_expands_in_place_and_reset_confirmation_tracks_one_fresh_account() {
        let now = 1_800_000_000;
        let mut reading = week(40.0, now + 3600);
        reading.reset_credits = Some(2);
        let mut history = crate::usage_history::History::open(None, Provider::Codex);
        history.observe(&reading, now - 60);
        history.observe(&reading, now);
        let mut state = ProviderState {
            provider: Provider::Codex,
            accounts: Arc::new(history.accounts),
            checked_at: now,
            next_at: now + POLL_SECONDS,
            latest: reading,
            ..Default::default()
        };
        let key = (Provider::Codex, "user@example.com".to_owned());
        let other = (Provider::Codex, "other@example.com".to_owned());
        let line = &rows(&state, now)[0];
        let first = Account::new(line, &state, None, Some(&other));
        assert!(first.line.can_reset && !first.confirming && !first.expanded);
        assert_eq!(first.graph_h(), SPARK_H);
        assert_eq!(first.height(), ACCOUNT_H + METER_H + SPARK_H);
        let detail = Account::new(line, &state, Some(&key), Some(&key));
        assert!(detail.confirming && detail.expanded);
        assert_eq!(detail.height(), ACCOUNT_H + METER_H + NOTE_H + LARGE_SPARK_H + CONFIRM_H);

        let late = state.next_at + 1;
        assert!(status_text(&state, late).1);
        let line = &rows(&state, late)[0];
        assert!(!line.fresh && !line.can_reset);
        assert!(!Account::new(line, &state, None, Some(&key)).confirming);
        state.busy = Busy::Resetting;
        assert!(!rows(&state, now)[0].can_reset);
    }

    /// The accounts to switch to: one whose reset passed is available and comes first, then
    /// the least used week; the account signed in now is not among them.
    #[test]
    fn the_account_with_the_most_headroom_comes_first() {
        let now = 1_800_000_000;
        let mut accounts = vec![
            account("a@example.com", 30.0, now + 3600, now - 600),
            account("b@example.com", 99.0, now - 60, now - 86400),
            account("c@example.com", 10.0, now + 7200, now - 1200),
            account("d@example.com", 5.0, now + 7200, now - 1800),
        ];
        let order: Vec<&str> = switch_order(&accounts, Some("d@example.com"), now).iter().map(|a| a.email.as_str()).collect();
        assert_eq!(order, ["b@example.com", "c@example.com", "a@example.com"], "b's week reset a minute ago: free again");
        assert!(available(accounts[1].latest().unwrap(), now) && !available(accounts[0].latest().unwrap(), now));
        accounts[2].samples[0].neon = Some(SampleWindow { used: Some(60.0), reset_at: Some(now + 3600), reset_text: None });
        let order: Vec<&str> = switch_order(&accounts, Some("d@example.com"), now).into_iter().map(|a| a.email.as_str()).collect();
        assert_eq!(order, ["b@example.com", "a@example.com", "c@example.com"], "c's tighter Neon limit reduces its headroom");
    }

    /// Once a window's reset passed it shows as available, so the account has headroom.
    #[test]
    fn a_passed_reset_shows_available() {
        let w = week(95.0, 1_800_000_000).windows.remove(0);
        assert!(reset_text(&w, 1_800_000_000 + 1).1, "after the reset");
        let (text, available) = reset_text(&w, 1_800_000_000 - 2 * 3600 - 13 * 60);
        assert!(!available && text.ends_with("in 2 h 13 min"), "{text}");
    }

    /// Each account is one line: the one signed in now first with its latest numbers, then
    /// the others to switch to. Only Codex's signed-in account, with resets left and its CLI
    /// answering, offers Reset limits; a failed read keeps its line, dimmed, without it.
    #[test]
    fn one_line_per_account_and_the_reset_only_where_it_can_be_spent() {
        let now = 1_800_000_000;
        let mut reading = week(40.0, now + 3600);
        reading.account = Some("name2@example.com".into());
        reading.reset_credits = Some(3);
        reading.plan = Some("pro".into());
        let accounts = vec![account("name1@example.com", 80.0, now - 60, now - 7200), account("name2@example.com", 35.0, now + 3600, now - 600), account("name3@example.com", 20.0, now + 9000, now - 900)];
        let mut s = ProviderState { provider: Provider::Codex, checked_at: now - 30, latest: reading.clone(), last_ok: Some((now - 30, reading.clone())), accounts: Arc::new(accounts), ..Default::default() };
        let lines = rows(&s, now);
        let names: Vec<&str> = lines.iter().map(|r| r.email.as_str()).collect();
        assert_eq!(names, ["name2@example.com", "name1@example.com", "name3@example.com"], "the signed-in account, then the one whose week reset");
        let me = &lines[0];
        assert!(me.current && me.fresh && me.can_reset && me.reset_credits == Some(3));
        assert_eq!((me.cells.len(), me.cells[0].used, me.plan.as_deref()), (1, Some(40.0), Some("pro")), "the latest reading's numbers, not the history's 35");
        assert!(lines[1].available && lines[1].cells[0].free && lines[1].cells[0].used == Some(0.0), "a passed reset is free again");
        assert!(lines[1..].iter().all(|r| !r.current && !r.can_reset));
        assert_eq!(Columns::of(&lines, 528.0, 30.0).limits, [Limit::Week], "only the limits the lines have take a column");

        // a failed read: the same line from the last good reading, dimmed, no reset offered
        s.latest = Reading::failed(Some("name2@example.com".into()), "timed out");
        s.checked_at = now;
        let me = &rows(&s, now)[0];
        assert!(me.current && !me.fresh && me.read_at == now - 30);
        // the CLI ended, no resets left, or Claude: nothing to press
        s.latest = Reading { stuck: Some(Stuck::Ended), ..reading.clone() };
        assert!(!rows(&s, now)[0].can_reset);
        s.latest = Reading { reset_credits: Some(0), ..reading.clone() };
        s.last_ok = None;
        s.checked_at = now;
        assert!(!rows(&s, now)[0].can_reset);
        s.latest = reading.clone();
        s.provider = Provider::Claude;
        assert!(!rows(&s, now)[0].can_reset);
        // signed out: no line claims to be the account now
        s.latest = Reading::failed(None, "Not signed in");
        s.last_ok = None;
        assert!(rows(&s, now).iter().all(|r| !r.current) && rows(&s, now).len() == 3);
    }

    #[test]
    fn agy_anonymous_row_shows_current_dimmed_and_signed_out_states() {
        let at = 1_800_000_000;
        let good = Reading {
            plan: Some("Google AI Ultra".into()),
            windows: vec![UsageWindow { limit: Some(Limit::Neon), used_percent: Some(35.0), reset_at: Some(at + 3600), ..Default::default() }],
            ..Default::default()
        };
        let mut history = crate::usage_history::History::open(None, Provider::Agy);
        history.observe(&good, at);
        let mut state = ProviderState { provider: Provider::Agy, accounts: Arc::new(history.accounts), ..Default::default() };
        let lines = rows(&state, at);
        assert_eq!(lines.len(), 1, "startup restores the one saved account");
        assert!(!lines[0].current && !lines[0].fresh, "the saved row is historical before the first read");

        state.checked_at = at;
        state.latest = good.clone();
        state.last_ok = Some((at, good));
        let lines = rows(&state, at);
        assert_eq!(lines.len(), 1, "the live anonymous account and its history share one row");
        let row = &lines[0];
        assert_eq!(row.email, LOCAL_ACCOUNT, "the row uses the saved local key");
        assert_eq!(account_label(&row.email), "Account", "the anonymous row has a readable label");
        assert!(row.current && row.fresh && !row.can_reset, "a fresh Antigravity row is current with no reset action");
        assert_eq!(row.plan.as_deref(), Some("Google AI Ultra"), "the live row shows its plan");
        assert_eq!(row.cells[0].used, Some(35.0), "the live Neon bar shows the reported share");
        assert_eq!(short_name(Limit::Neon), "N", "Neon's compact column label is N");
        for row_w in [460.0 - 32.0, 560.0 - 32.0] {
            let columns = Columns::of(&lines, row_w, 0.0);
            assert_eq!(columns.limits, [Limit::Neon], "only Neon takes a column");
            let used = DOT_W + LABEL_MIN + columns.fit.cell_w() + Columns::trailing(columns.reset_w) + CHEVRON_W;
            assert!(used <= row_w, "the Neon row needs {used} px within {row_w} px");
        }

        state.checked_at += POLL_SECONDS;
        state.latest = Reading::failed(None, "timed out");
        let lines = rows(&state, state.checked_at);
        assert_eq!(lines.len(), 1, "a timeout keeps the anonymous row");
        let stale = &lines[0];
        assert!(stale.current && !stale.fresh && stale.read_at == at, "the timeout dims and dates the last successful read");
        assert_eq!(stale.cells, row.cells, "the stale row keeps the last good limits");

        state.latest.stuck = Some(Stuck::Login);
        let lines = rows(&state, state.checked_at);
        assert_eq!(lines.len(), 1, "signing out keeps one history row");
        assert!(!lines[0].current && !lines[0].fresh && lines[0].read_at == at, "the signed-out row shows when history was read");
        assert_eq!(lines[0].cells, row.cells, "the signed-out row loads the same Neon window from history");
        assert_eq!(status_text(&state, state.checked_at), ("stuck: waiting for login".into(), true), "the header asks for login");

        let missing = ProviderState { provider: Provider::Agy, checked_at: at, latest: Reading::failed(None, "CLI missing"), ..Default::default() };
        assert!(rows(&missing, at).is_empty(), "a missing CLI with no history has no row");
        assert_eq!(status_text(&missing, at), ("not read".into(), true), "the header reports a missing first reading");
    }

    /// A line names its account without the whole address, and accounts that differ only in
    /// their trailing digits or their domain stay apart.
    #[test]
    fn an_account_is_named_masked_and_distinct() {
        assert_eq!(account_label("name4@example.io"), "nam\u{2026}4@ex\u{2026}");
        assert_eq!(account_label("jo@mail.example.com"), "jo@ma\u{2026}");
        assert_eq!(account_label("1234567@example.com"), "\u{2026}567@ex\u{2026}");
        let emails = ["name1@example.com", "name2@example.com", "name12@example.com", "name1@other.org", "alice@example.com", "bob@example.com"];
        let labels: Vec<String> = emails.iter().map(|e| account_label(e)).collect();
        for (email, label) in emails.iter().zip(&labels) {
            let (local, domain) = email.split_once('@').unwrap();
            assert!(!label.contains(email) && !(label.contains(local) && label.contains(domain)), "{label}");
        }
        let mut distinct = labels.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), labels.len(), "{labels:?}");
    }

    /// A line never wraps: narrower panels drop words, reset times and bars in turn, and what
    /// is drawn fits the line (Claude's three limits in the tray dropdown keep their bars and
    /// resets; Codex's two beside its reset button get the full words in the window).
    #[test]
    fn a_line_fits_its_width_by_dropping_detail() {
        let reset_button = 34.0;
        let dropdown = 460.0 - 32.0;
        let window = 560.0 - 32.0;
        assert_eq!(fit(dropdown, 3, 0.0), Fit::Compact);
        assert_eq!(fit(window, 2, reset_button), Fit::Full);
        assert_eq!(fit(280.0, 3, 0.0), Fit::Tight);
        assert_eq!(fit(200.0, 3, 0.0), Fit::Bare);
        for w in [180.0, 240.0, 300.0, 360.0, 428.0, 528.0, 700.0] {
            for (cells, trailing) in [(1, 0.0), (2, reset_button), (3, 0.0)] {
                let f = fit(w, cells, trailing);
                let used = DOT_W + LABEL_MIN + cells as f64 * f.cell_w() + trailing + CHEVRON_W;
                assert!(used <= w || f == Fit::Bare, "{w}: {f:?} takes {used}");
                assert!(f.parts().iter().sum::<f64>() < f.cell_w());
            }
        }
        assert_eq!(short_countdown(45 * 60, 1), "45m");
        assert_eq!(short_countdown(5 * 3600 + 59 * 60, 1), "5h");
        assert_eq!(short_countdown(2 * 3600 + 13 * 60, 2), "2h 13m");
        assert_eq!(short_countdown(6 * 86400 + 2 * 3600 + 5, 2), "6d 2h");
        assert_eq!(short_countdown(5 * 86400, 2), "5d");
    }

    /// The tray dropdown shows every provider with its saved accounts without scrolling.
    #[test]
    fn every_provider_and_its_saved_accounts_fit_the_dropdown() {
        const DROPDOWN_H: f64 = 720.0;
        let st = crate::demo::state();
        let now = st.now_ms / 1000;
        let height = |extra: Option<usize>| {
            let cards: Vec<f64> = st.usage.iter().map(|state| {
                let mut lines = rows(state, now);
                match extra {
                    None => lines.retain(|l| l.current),
                    Some(n) if state.provider == Provider::Codex => lines.extend(vec![lines[1].clone(); n]),
                    Some(_) => {}
                }
                let accounts: Vec<_> = lines.iter().map(|l| Account::new(l, state, None, None)).collect();
                card_height(0, &accounts)
            }).collect();
            let chrome = TOP_GAP + HEADER_H + HEADER_GAP + TABS_H + TABS_GAP + PAD;
            // the card's one-pixel edge, above and below
            2.0 + chrome + TOOLBAR_H + cards.iter().sum::<f64>() + USAGE_CARD_GAP * (cards.len() - 1) as f64
        };
        let saved: usize = st.usage.iter().map(|s| rows(s, now).iter().filter(|l| !l.current).count()).sum();
        assert_eq!((st.usage.len(), saved), (3, 6));
        assert!(height(None) <= 470.0, "{} px without saved accounts", height(None));
        assert!(height(Some(0)) < 680.0, "{} px with 6 saved accounts", height(Some(0)));
        assert!(height(Some(2)) <= 680.0 && 680.0 < DROPDOWN_H, "{} px with 8 saved accounts", height(Some(2)));
    }

    #[test]
    fn a_saved_line_says_available_or_its_age() {
        let now = 1_800_000_000;
        let mut line = history_row(&account("a@example.com", 30.0, now + 3600, now - 7200), &account("a@example.com", 30.0, now + 3600, now - 7200).samples[0], false, now);
        assert_eq!(saved_status(&line, now), ["2h ago", "2h"]);
        line.available = true;
        assert_eq!(saved_status(&line, now)[0], "Available");
    }

    /// A reset that went through says nothing (the bars show it); one that changed nothing or
    /// failed says so under the header for a few minutes.
    #[test]
    fn a_reset_that_changed_nothing_says_so_for_a_while() {
        let now = 1_800_000_000;
        let note = |outcome| ProviderState { provider: Provider::Codex, reset: Some(ResetNote { at: now, account: "user@example.com".into(), outcome }), ..Default::default() };
        assert_eq!(reset_note(&note(Ok(ResetOutcome::Reset)), now), None);
        assert_eq!(reset_note(&note(Ok(ResetOutcome::AlreadyRedeemed)), now), None);
        assert_eq!(reset_note(&note(Ok(ResetOutcome::NothingToReset)), now).map(|n| n.1), Some(false));
        let (text, warn) = reset_note(&note(Err("Codex refused the reset".into())), now + 60).unwrap();
        assert!(warn && text.contains("refused"));
        assert_eq!(reset_note(&note(Ok(ResetOutcome::NoCredit)), now + RESET_NOTE_SECS), None, "gone after a while");
        let mut s = note(Ok(ResetOutcome::Reset));
        s.busy = Busy::Resetting;
        assert_eq!(status_text(&s, now).0, "resetting the limits\u{2026}");
    }
}
