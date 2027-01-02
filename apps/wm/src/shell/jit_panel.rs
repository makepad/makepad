//! The Relax JIT's flyout, under the menu bar's JIT item: what the O3 pre-warm compiles and how
//! far it is, the apps the JIT is starting, each app's place in the walk, and the pre-warm's
//! buttons. It reads the report Control Center's `Relax O3` card reads (`ControlCenterStatus`),
//! and its buttons ask the host what the card's button asks (`PrewarmAction`). Drawn only while
//! open; the WM looks at the JIT at its quicker pace meanwhile.

use super::*;
use crate::jit_cache::{grouped, JitLaunch, JitRunState, JitStatusSnapshot, PrewarmAction, PrewarmCardState};

/// The card's content width.
pub(super) const WIDTH: f64 = 360.0;
const HEAD: f64 = 32.0;
const LINE: f64 = 9.0;
const SUMMARY: f64 = 22.0;
const PROGRESS: f64 = 14.0;
const STATS: f64 = 40.0;
const SECTION: f64 = 20.0;
const LAUNCH_ROW: f64 = 36.0;
const APP_ROW: f64 = 26.0;
const MORE: f64 = 22.0;
const FOOT: f64 = 36.0;
/// What the card keeps clear of the screen's height: the bar and the margins around the card.
const CHROME: f64 = 120.0;

/// A stop, and what is ready: the shell's orange and Control Center's green.
fn orange() -> Vec4f { rgb(255, 149, 0) }
fn green() -> Vec4f { rgb(48, 176, 100) }

/// The head's word for what the JIT does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    /// An app is starting, or code waits for the JIT.
    Compiling,
    Optimizing,
    Paused,
    Stopped,
    AllCached,
    Idle,
    Unavailable,
}

impl Activity {
    fn of(status: Option<&JitStatusSnapshot>, launches: &[JitLaunch]) -> Self {
        if !launches.is_empty() || status.is_some_and(|s| s.fg_active_compiles > 0) {
            return Self::Compiling;
        }
        let Some(status) = status else { return Self::Unavailable };
        if status.o3_running() {
            Self::Optimizing
        } else if status.paused() {
            Self::Paused
        } else if status.state == JitRunState::Failed {
            Self::Stopped
        } else if status.all_ready() {
            Self::AllCached
        } else {
            Self::Idle
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Compiling => "Compiling",
            Self::Optimizing => "O3 optimizing",
            Self::Paused => "Paused",
            Self::Stopped => "Stopped",
            Self::AllCached => "All cached",
            Self::Idle => "Idle",
            Self::Unavailable => "Unavailable",
        }
    }
}

/// An app's place in the pre-warm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppMark {
    O3,
    Paused,
    Failed,
    Queued,
    Cached,
}

impl AppMark {
    fn label(self) -> &'static str {
        match self {
            Self::O3 => "O3",
            Self::Paused => "Paused",
            Self::Failed => "Failed",
            Self::Queued => "Queued",
            Self::Cached => "Cached",
        }
    }
}

/// The pre-warm's apps: the one it works on first, then those waiting, then those ready.
fn app_rows(status: &JitStatusSnapshot) -> Vec<(String, AppMark)> {
    let active = status.active_app.as_deref().and_then(|app| {
        let mark = if status.o3_running() {
            AppMark::O3
        } else if status.paused() {
            AppMark::Paused
        } else if status.state == JitRunState::Failed {
            AppMark::Failed
        } else {
            return None;
        };
        Some((app, mark))
    });
    let mut rows: Vec<(String, AppMark)> = active.map(|(app, mark)| (app.to_string(), mark)).into_iter().collect();
    let rest = status.queued.iter().map(|app| (app, AppMark::Queued)).chain(status.completed.iter().map(|app| (app, AppMark::Cached)));
    for (app, mark) in rest {
        if !rows.iter().any(|(shown, _)| shown == app) {
            rows.push((app.clone(), mark));
        }
    }
    rows
}

/// The footer's two buttons: what the card's button does, then Cancel while there is work to
/// drop. A button without an action is drawn disabled.
fn controls(card: &PrewarmCardState) -> [(&'static str, Option<PrewarmAction>); 2] {
    let label = |action: PrewarmAction| if action == PrewarmAction::Start { "Pre-warm all" } else { action.label() };
    let cancel = PrewarmAction::Cancel;
    match card {
        PrewarmCardState::Available { running, paused, action, .. } => {
            [(label(*action), Some(*action)), (cancel.label(), (*running || *paused).then_some(cancel))]
        }
        PrewarmCardState::Unavailable { .. } => [(label(PrewarmAction::Start), None), (cancel.label(), None)],
    }
}

/// Everything but the app rows.
fn fixed_height(card: &PrewarmCardState, status: Option<&JitStatusSnapshot>, launches: usize) -> f64 {
    let progress = matches!(card, PrewarmCardState::Available { progress: Some(_), .. });
    let launches = if launches > 0 { LINE + SECTION + LAUNCH_ROW * launches as f64 } else { 0.0 };
    HEAD + LINE + SUMMARY + if progress { PROGRESS } else { 0.0 } + if status.is_some() { STATS } else { 0.0 }
        + launches + LINE + FOOT
}

/// The app rows that fit under the rest on a screen `screen_height` tall; the others are
/// counted on one line.
fn fit_rows(screen_height: f64, fixed: f64, rows: usize) -> usize {
    let room = screen_height - CHROME - fixed - LINE - SECTION - MORE;
    rows.min((room / APP_ROW).floor().max(1.0) as usize)
}

fn apps_height(rows: usize, shown: usize) -> f64 {
    if rows == 0 { return 0.0; }
    LINE + SECTION + APP_ROW * shown as f64 + if shown < rows { MORE } else { 0.0 }
}

impl ShellPanel {
    /// The card and the report behind it, read once per use.
    fn jit_report(&self) -> (PrewarmCardState, Option<JitStatusSnapshot>) {
        let report = self.control.prewarm.as_deref();
        (PrewarmCardState::from_report(report), report.and_then(JitStatusSnapshot::parse))
    }

    pub(super) fn jit_height(&self, screen_height: f64) -> f64 {
        let (card, status) = self.jit_report();
        let rows = status.as_ref().map_or(0, |s| app_rows(s).len());
        let fixed = fixed_height(&card, status.as_ref(), self.control.jit_launches.len());
        fixed + apps_height(rows, fit_rows(screen_height, fixed, rows))
    }

    fn jit_rule(&mut self, cx: &mut Cx2d, rest: Rect) -> Rect {
        let (sep, rest) = cut_top(rest, LINE);
        self.d.separator(cx, rect(sep.pos.x, sep.pos.y + 4.0, sep.size.x, 1.0), self.tokens.popups.text, 0.12);
        rest
    }

    /// A word in a pill at the right of `row`, centred on it; returns the pill's left edge.
    fn jit_tag(&mut self, cx: &mut Cx2d, row: Rect, right: f64, word: &str, fill: Vec4f, ink: Vec4f) -> f64 {
        let px = self.tokens.font.caption;
        let width = (self.d.measure(cx, true, px, word) + 14.0).ceil();
        let pill = rect(right - width, row.pos.y + ((row.size.y - 18.0) * 0.5).floor(), width, 18.0);
        self.d.rounded(cx, pill, fill, 9.0);
        self.d.label(cx, pill, true, px, ink, HAlign::Center, word);
        pill.pos.x
    }

    pub(super) fn draw_jit(&mut self, cx: &mut Cx2d, body: Rect) {
        let tok = self.tokens;
        let fg = tok.popups.text;
        let muted = alpha(fg, 0.6);
        let accent = tok.bar.active;
        let (card, status) = self.jit_report();
        let launches = self.control.jit_launches.clone();
        let activity = Activity::of(status.as_ref(), &launches);
        let rows = status.as_ref().map(app_rows).unwrap_or_default();
        let shown = fit_rows(self.screen.size.y, fixed_height(&card, status.as_ref(), launches.len()), rows.len());

        // the head: the chip, the title, what the JIT does and who works on it
        let (head, rest) = cut_top(body, HEAD);
        self.d.icon_centered(cx, Ico::Cpu, rect(head.pos.x, head.pos.y, 22.0, head.size.y), 18.0, fg);
        let title = rect(head.pos.x + 30.0, head.pos.y, (head.size.x - 30.0).max(0.0), head.size.y);
        self.d.label(cx, title, true, tok.font.body, fg, HAlign::Left, "Relax Compiler");
        let fill = match activity {
            Activity::Compiling | Activity::Optimizing => alpha(accent, 0.24),
            Activity::Stopped => alpha(orange(), 0.24),
            Activity::AllCached => alpha(green(), 0.22),
            _ => alpha(fg, 0.10),
        };
        let left = self.jit_tag(cx, head, head.pos.x + head.size.x, activity.label(), fill, fg);
        if let Some(workers) = status.as_ref().map(|s| s.workers).filter(|&n| n > 0) {
            let text = if workers == 1 { "1 worker".to_string() } else { format!("{workers} workers") };
            self.jit_tag(cx, head, left - 6.0, &text, alpha(fg, 0.07), muted);
        }
        let rest = self.jit_rule(cx, rest);

        // what the pre-warm does, in the card's words, and how far it is
        let (line, mut rest) = cut_top(rest, SUMMARY);
        match &card {
            PrewarmCardState::Available { label, detail, .. } => {
                let width = if detail.is_empty() { 0.0 } else { self.d.measure(cx, false, tok.font.caption, detail).min(line.size.x * 0.5) };
                self.d.label_elided(cx, rect(line.pos.x + line.size.x - width, line.pos.y, width, line.size.y), false, tok.font.caption, muted, HAlign::Right, detail);
                let room = (line.size.x - width - 8.0).max(0.0);
                self.d.label_elided(cx, rect(line.pos.x, line.pos.y, room, line.size.y), true, tok.font.body_small, fg, HAlign::Left, label);
            }
            PrewarmCardState::Unavailable { reason } => {
                self.d.label_elided(cx, line, false, tok.font.body_small, muted, HAlign::Left, reason);
            }
        }
        if let PrewarmCardState::Available { progress: Some(progress), running, .. } = &card {
            let (row, next) = cut_top(rest, PROGRESS);
            rest = next;
            let track = rect(row.pos.x, row.pos.y + 4.0, row.size.x, 6.0);
            self.d.rounded(cx, track, alpha(fg, 0.12), 3.0);
            let done = rect(track.pos.x, track.pos.y, (track.size.x * *progress as f64).max(track.size.y), track.size.y);
            self.d.rounded(cx, done, if *running { accent } else { alpha(fg, 0.35) }, 3.0);
        }
        if let Some(status) = &status {
            let (row, next) = cut_top(rest, STATS);
            rest = next;
            let apps = if status.apps_total > 0 { format!("{}/{}", status.apps_ready, status.apps_total) } else { "--".into() };
            let stats = [
                ("Built", grouped(status.compiled)),
                ("From cache", grouped(status.linked_from_cache)),
                ("Apps ready", apps),
                ("Queued", status.queued.len().to_string()),
            ];
            let column = row.size.x / stats.len() as f64;
            for (i, (name, value)) in stats.iter().enumerate() {
                let cell = rect(row.pos.x + column * i as f64, row.pos.y + 2.0, column - 6.0, row.size.y - 4.0);
                let (top, under) = cut_top(cell, 16.0);
                self.d.label_elided(cx, top, false, tok.font.caption, muted, HAlign::Left, name);
                self.d.label_elided(cx, under, true, tok.font.body, fg, HAlign::Left, value);
            }
        }

        // the apps the JIT is starting: their words and how far
        if !launches.is_empty() {
            rest = self.jit_rule(cx, rest);
            let (head, next) = cut_top(rest, SECTION);
            rest = next;
            self.d.section_header(cx, head, &tok, fg, "STARTING");
            for launch in &launches {
                let (row, next) = cut_top(rest, LAUNCH_ROW);
                rest = next;
                let (top, under) = cut_top(row, 22.0);
                let width = self.d.measure(cx, false, tok.font.caption, &launch.phase).min(top.size.x * 0.6);
                self.d.label_elided(cx, rect(top.pos.x + top.size.x - width, top.pos.y, width, top.size.y), false, tok.font.caption, muted, HAlign::Right, &launch.phase);
                self.d.label_elided(cx, rect(top.pos.x, top.pos.y, (top.size.x - width - 8.0).max(0.0), top.size.y), true, tok.font.body_small, fg, HAlign::Left, &launch.app);
                let track = rect(under.pos.x, under.pos.y + 2.0, under.size.x, 4.0);
                self.d.rounded(cx, track, alpha(fg, 0.12), 2.0);
                // waiting for the JIT has no measure: the whole track in the accent's light
                let (span, ink) = match launch.progress {
                    Some(p) => (p as f64, accent),
                    None => (1.0, alpha(accent, 0.45)),
                };
                let done = rect(track.pos.x, track.pos.y, (track.size.x * span).max(track.size.y), track.size.y);
                self.d.rounded(cx, done, ink, 2.0);
            }
        }

        // every app's place in the pre-warm
        if !rows.is_empty() {
            rest = self.jit_rule(cx, rest);
            let (head, next) = cut_top(rest, SECTION);
            rest = next;
            self.d.section_header(cx, head, &tok, fg, "APPS");
            for (app, mark) in rows.iter().take(shown) {
                let (row, next) = cut_top(rest, APP_ROW);
                rest = next;
                let (fill, ink) = match mark {
                    AppMark::O3 => (alpha(accent, 0.24), fg),
                    AppMark::Failed => (alpha(orange(), 0.24), fg),
                    AppMark::Cached => (alpha(green(), 0.22), fg),
                    AppMark::Paused | AppMark::Queued => (alpha(fg, 0.08), muted),
                };
                let left = self.jit_tag(cx, row, row.pos.x + row.size.x, mark.label(), fill, ink);
                let name = rect(row.pos.x, row.pos.y, (left - row.pos.x - 8.0).max(0.0), row.size.y);
                self.d.label_elided(cx, name, false, tok.font.body_small, fg, HAlign::Left, app);
            }
            if shown < rows.len() {
                let (row, next) = cut_top(rest, MORE);
                rest = next;
                let more = format!("{} more", rows.len() - shown);
                self.d.label(cx, row, false, tok.font.caption, muted, HAlign::Left, &more);
            }
        }

        // the pre-warm's buttons: the card's, and Cancel
        let rest = self.jit_rule(cx, rest);
        let (foot, _) = cut_top(rest, FOOT);
        let gap = 8.0;
        let half = ((foot.size.x - gap) * 0.5).max(0.0);
        for (i, (label, action)) in controls(&card).into_iter().enumerate() {
            let cell = rect(foot.pos.x + (half + gap) * i as f64, foot.pos.y + ((foot.size.y - 28.0) * 0.5).floor(), half, 28.0);
            let hit = action.map(Hit::Prewarm);
            let state = match hit {
                None => CtrlState::Disabled,
                Some(hit) if self.hot == Some(hit) => CtrlState::Hover,
                Some(_) => CtrlState::Normal,
            };
            self.d.button(cx, cell, &tok, state, None, label, tok.font.body_small, fg, true);
            if let Some(hit) = hit { self.hits.push((hit, cell)); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(json: &str) -> JitStatusSnapshot {
        JitStatusSnapshot::parse(json).unwrap()
    }

    const WALK: &str = r#"{"state":"running","app":"browser","done":1240,"total":2950,"compiled_o3":96,"linked_from_cache":312,"workers":4,
        "queued":["code","browser","msh"],"completed":["makepad-wm","settings"],"last_error":null,"pause_reason":null,"apps_ready":2,"apps_total":5}"#;

    #[test]
    fn the_buttons_ask_what_the_card_offers_and_cancel_only_drops_work() {
        let buttons = |report: Option<&str>| controls(&PrewarmCardState::from_report(report));
        use PrewarmAction as A;
        assert_eq!(buttons(Some(WALK)), [("Pause", Some(A::Pause)), ("Cancel", Some(A::Cancel))]);
        assert_eq!(buttons(Some(r#"{"state":"paused","pause_reason":"user_paused","app":"browser"}"#)), [("Resume", Some(A::Resume)), ("Cancel", Some(A::Cancel))]);
        // the host's own pause ends by itself: its button can only hold it
        assert_eq!(buttons(Some(r#"{"state":"running","pause_reason":"ui_busy","app":"browser"}"#)), [("Pause", Some(A::Pause)), ("Cancel", Some(A::Cancel))]);
        assert_eq!(buttons(Some(r#"{"state":"idle","apps_ready":2,"apps_total":5}"#)), [("Pre-warm all", Some(A::Start)), ("Cancel", None)]);
        assert_eq!(buttons(Some(r#"{"state":"done"}"#)), [("Pre-warm all", Some(A::Start)), ("Cancel", None)]);
        for report in [None, Some("Pre-warm is not running")] {
            assert_eq!(buttons(report), [("Pre-warm all", None), ("Cancel", None)], "{report:?}");
        }
    }

    #[test]
    fn the_head_says_what_the_jit_does_and_the_rows_each_apps_place() {
        let launch = [JitLaunch::compiling("Terminal", 30.0, "load")];
        let activity = |json: Option<&str>, launches: &[JitLaunch]| Activity::of(json.map(status).as_ref(), launches).label();
        assert_eq!(activity(Some(WALK), &[]), "O3 optimizing");
        assert_eq!(activity(Some(r#"{"state":"idle"}"#), &launch), "Compiling", "an app starting is Relax at work");
        assert_eq!(activity(None, &launch), "Compiling");
        assert_eq!(activity(Some(r#"{"state":"running","pause_reason":"memory_pressure"}"#), &[]), "Paused");
        assert_eq!(activity(Some(r#"{"state":"failed","last_error":"no store"}"#), &[]), "Stopped");
        assert_eq!(activity(Some(r#"{"state":"idle","apps_ready":5,"apps_total":5}"#), &[]), "All cached");
        assert_eq!(activity(Some(r#"{"state":"idle","apps_ready":2,"apps_total":5}"#), &[]), "Idle");
        assert_eq!(activity(None, &[]), "Unavailable");

        let rows = |json| app_rows(&status(json)).into_iter().map(|(app, mark)| (app, mark.label())).collect::<Vec<_>>();
        let row = |app: &str, mark| (app.to_string(), mark);
        assert_eq!(rows(WALK), [row("browser", "O3"), row("code", "Queued"), row("msh", "Queued"), row("makepad-wm", "Cached"), row("settings", "Cached")]);
        assert_eq!(rows(r#"{"state":"paused","pause_reason":"user_paused","app":"code","queued":["msh"]}"#), [row("code", "Paused"), row("msh", "Queued")]);
        assert_eq!(rows(r#"{"state":"failed","app":"code","last_error":"no store"}"#), [row("code", "Failed")]);
        assert_eq!(rows(r#"{"state":"done","app":"msh","completed":["msh"]}"#), [row("msh", "Cached")]);
        assert!(rows(r#"{"state":"idle"}"#).is_empty());
    }

    #[test]
    fn the_card_fits_its_screen_and_counts_the_apps_it_has_no_room_for() {
        let card = PrewarmCardState::from_report(Some(WALK));
        let walk = status(WALK);
        let fixed = fixed_height(&card, Some(&walk), 1);
        assert_eq!(fixed, HEAD + LINE + SUMMARY + PROGRESS + STATS + LINE + SECTION + LAUNCH_ROW + LINE + FOOT);
        assert_eq!(fit_rows(1080.0, fixed, 5), 5, "a tall screen shows every app");
        let short = 480.0;
        let shown = fit_rows(short, fixed, 30);
        assert!(shown >= 1 && shown < 30);
        assert!(fixed + apps_height(30, shown) <= short - CHROME + APP_ROW, "{shown} rows on a short screen");
        assert_eq!(apps_height(0, 0), 0.0);
        assert_eq!(apps_height(5, 5), LINE + SECTION + APP_ROW * 5.0);
        let unavailable = PrewarmCardState::from_report(None);
        assert_eq!(fixed_height(&unavailable, None, 0), HEAD + LINE + SUMMARY + LINE + FOOT);
    }
}
