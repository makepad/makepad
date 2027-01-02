//! The halted view: compile errors, a parked panic or a failed run, in the Ignition Field's own
//! world. The field stops turning and cools (ember core and frame); a HUD header names what
//! halted; the errors list beside (wide) or below (narrow) the galaxy, root causes first with
//! repeated errors folded into groups. Logical points (dp on Android).
use crate::{
    document::{Line, Role},
    caption::Caption, groups, Action, Card, Environment, HostUpdate, HostUpdatePhase, Layout, Mode, Renderer, State, TextLine,
};

use makepad_script::{id, LiveId};

/// The HUD's margin inside the frame (the field's corner brackets sit at 10).
const MARGIN: f32 = 22.0;
/// Member rows of a group shown before "+N more".
const ROWS: usize = 4;

const EMBER: [f32; 4] = [1.0, 0.478, 0.361, 1.0];
const DIM: [f32; 4] = [0.431, 0.396, 0.576, 1.0];
const SOFT: [f32; 4] = [0.706, 0.671, 0.839, 1.0];

/// The document's label of a phase.
pub(super) fn phase_key(phase: relax_base::run_state::Phase) -> LiveId {
    match phase {
        relax_base::run_state::Phase::Resolve => id!(resolve),
        relax_base::run_state::Phase::Parse => id!(parse),
        relax_base::run_state::Phase::Typecheck => id!(typecheck),
        relax_base::run_state::Phase::Codegen => id!(codegen),
        relax_base::run_state::Phase::Link => id!(link),
        relax_base::run_state::Phase::FirstFrame => id!(first_frame),
    }
}

fn style(base: Line, size: f32, color: [f32; 4]) -> Line {
    Line {
        size,
        height: (size * 1.4).round(),
        color,
        ..base
    }
}

/// The last two parts of a path (`src/main.rs`).
fn short_path(file: &str) -> &str {
    let mut cut = file.len();
    for _ in 0..2 {
        match file[..cut].rfind('/') {
            Some(i) => cut = i,
            None => return file,
        }
    }
    &file[cut + 1..]
}

/// An update's reason as the view says it: the logs' readers match its "The JIT itself changed".
fn update_headline(why: &str) -> String {
    why.strip_prefix("The JIT itself changed").map_or_else(|| why.to_string(), |rest| format!("Relax itself changed{rest}"))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What a paused view's choice (a resume of the parked panic) is called and what it does, said
/// plainly: (button, what happens). `main`: the UI thread stopped; `keeps_state`: a restart hands
/// the app's own state to the new run (it supports restarts with state and its UI thread is free).
pub(crate) fn choice_text(choice: &str, main: bool, keeps_state: bool) -> (&'static str, &'static str) {
    match choice {
        "retry" => ("Retry", "runs the call that panicked again; what it did before the panic may happen twice"),
        "restart" if keeps_state => ("Restart app (keep state)", "starts the app again (a fresh process) with the state it saves for restarts"),
        "restart" => ("Restart app", "starts the app again (a fresh process); what it holds only in memory is lost"),
        "panic" if main => ("Let it panic", "the panic goes on as without Relax: the event handler unwinds and the app redraws"),
        "panic" => ("Unwind the thread", "the panic goes on to this thread's catch boundary, so the app's own failure path runs (a job ends as failed)"),
        "return" => ("Return a value", "the stopped function returns a value you type"),
        "stop" => ("Stop", "ends the app"),
        _ => ("Resume", ""),
    }
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// The loader's own update in one line: the update view's subtitle and the boot field's status.
pub fn format_host_update(u: &HostUpdate) -> String {
    match u.phase {
        HostUpdatePhase::Building if !u.waiting.is_empty() => format!("Waiting for {} · {} s", u.waiting, u.elapsed_secs),
        HostUpdatePhase::Building if u.total > 0 && !u.building.is_empty() => {
            format!("Building new Relax Compiler {}/{}: {} · {} s", u.done, u.total, cut(&u.building, 32), u.elapsed_secs)
        }
        HostUpdatePhase::Building if u.total > 0 => format!("Building new Relax Compiler {}/{} · {} s", u.done, u.total, u.elapsed_secs),
        HostUpdatePhase::Building => format!("Building new Relax Compiler · {} s", u.elapsed_secs),
        HostUpdatePhase::Restarting => "New Relax Compiler built · restarting…".into(),
        HostUpdatePhase::Failed => "Rebuild failed · fix the error below and retry".into(),
        HostUpdatePhase::CannotBuild => u.detail.clone(),
        HostUpdatePhase::Offered => "Press R or click Restart to rebuild and relaunch".into(),
    }
}

/// The update view's phase (`Offered` when the run gave none).
fn update_phase(state: &State) -> HostUpdatePhase {
    state.host_update.as_ref().map_or(HostUpdatePhase::Offered, |u| u.phase)
}

/// The update view's subtitle: where the loader's update is, ahead of the errors' summary
/// (`errors`, empty without any), so a retry's progress replaces the failure it answers.
fn update_sub(state: &State, errors: String) -> String {
    match &state.host_update {
        Some(update) if errors.is_empty() => format_host_update(update),
        Some(update) => format!("{} · {errors}", format_host_update(update)),
        None => errors,
    }
}

/// The update view's footer: its restart button's label (none while the update builds or
/// restarts, a click then could start nothing; none where this loader cannot build itself), and
/// the status line that stands where the button was.
fn update_footer(state: &State) -> (Option<&'static str>, Option<String>) {
    match update_phase(state) {
        HostUpdatePhase::Offered => (state.can_restart.then_some("Restart to update"), None),
        HostUpdatePhase::Failed => (state.can_restart.then_some("Retry update"), None),
        HostUpdatePhase::Building => (None, state.host_update.as_ref().map(format_host_update)),
        HostUpdatePhase::Restarting => (None, Some("Restarting…".into())),
        HostUpdatePhase::CannotBuild => (None, None),
    }
}

/// The Esc choice of the view over the app.
pub(crate) const DISMISS_TEXT: (&str, &str) = ("Dismiss", "hides this view; a paused thread stays paused until you choose");

impl Renderer {
    fn label(&mut self, value: &str, style: Line, rect: [f32; 4], fixed: bool) -> TextLine {
        let run = self.text.shape(value, style.size, rect[2], style.height);
        let x = rect[0] + (rect[2] - run.width).max(0.0) * style.align;
        TextLine {
            run,
            position: [x, rect[1]],
            style,
            fixed,
        }
    }

    /// Lays out `value` at `y` in the scrolled list and answers its height.
    fn flow(&mut self, layout: &mut Layout, value: &str, style: Line, x: f32, y: f32, width: f32) -> f32 {
        let line = self.label(value, style, [x, y, width.max(1.0), 0.0], false);
        let height = line.run.rows as f32 * style.height;
        layout.text.push(line);
        height
    }

    pub(super) fn layout(&mut self, state: &State, size: [f32; 2], env: Environment, caption: &Caption) {
        let [left, top, right, bottom] = env.insets;
        // the caption strip is the window's: the view starts below it
        let top = top.max(caption.height);
        let program = self.active.as_ref().unwrap();
        let sizes = program.layout(state.mode);
        let app_style = program.line(Role::App);
        let status_style = program.line(Role::Status);
        let button_base = program.line(Role::Current);
        let headline_style = program.line(Role::Domain);
        let location_style = program.line(Role::Location);
        let error_style = program.line(Role::Errors);
        let panic_style = program.line(Role::Panic);
        let hint_style = program.line(Role::Hints);
        let update = state.mode == Mode::Update;
        // (no restart among the key hints while the update view offers none)
        let hints = if update && update_footer(state).0.is_none() {
            program.hints(&State { can_retry: false, can_restart: false, ..state.clone() }, self.input.as_deref())
        } else {
            program.hints(state, self.input.as_deref())
        };
        let labels = [
            id!(tap_restart),
            id!(tap_copy),
            id!(tap_open),
            id!(tap_dismiss),
            id!(tap_submit),
            id!(tap_cancel),
        ]
        .map(|key| program.label(key));
        let paused_label = program.label(id!(paused));
        let halted_label = program.label(id!(halted));
        let root_label = program.label(id!(root_cause));
        let follow_label = program.label(id!(follow_on));
        let input_label = program.label(id!(input_label));
        let has_icon = self.icon_aspect.is_some() && program.icon;
        let overlay = state.mode == Mode::Overlay;

        // ---- the frame: the whole window, over the app too (Overlay), the HUD inside the
        // system's insets
        let safe = [
            left.min(size[0]),
            top.min(size[1]),
            (size[0] - left - right).max(1.0),
            (size[1] - top - bottom).max(1.0),
        ];
        let frame = [0.0, 0.0, size[0], size[1]];
        let inner_box = safe;
        let m = MARGIN.min((inner_box[2].min(inner_box[3]) * 0.25).max(4.0));
        let x0 = inner_box[0] + m;
        let width = (inner_box[2] - 2.0 * m).max(1.0);
        let y_top = inner_box[1] + m - 2.0;
        let y_end = inner_box[1] + inner_box[3] - m;
        let mut layout = Layout {
            panel: frame,
            frame,
            ..Layout::default()
        };
        self.text.begin_layout();
        let tiny = width < 260.0 || inner_box[3] < 240.0;

        // ---- the caption's title (the app, what halted) and window buttons
        let status = if state.parked.is_some() {
            paused_label.clone()
        } else if !state.diagnostics.is_empty() {
            halted_label.clone()
        } else {
            update_headline(&state.domain)
        };
        if caption.height > 0.0 {
            let height = (caption.size * 1.3).round();
            let app = Line { size: caption.size, height, color: caption.ink, ..app_style };
            let what = Line { size: caption.size, height, ..status_style };
            let dot = Line { color: caption.ink, ..what };
            let name = caption.title.clone().unwrap_or_else(|| state.app.clone());
            let parts = [(name, app), ("·".to_string(), dot), (status.clone(), what)];
            layout.fixed_text.extend(crate::caption::title(&mut self.text, caption, size[0], &parts));
            for (action, rect) in &caption.buttons {
                layout.cards.push(Card {
                    rect: *rect,
                    action: *action,
                    accent: crate::CAPTION_BUTTON,
                    members: 0..0,
                    fixed: true,
                });
            }
        }

        // ---- header (fixed): app and what halted (without a caption), the headline, the
        // count line
        let mut y = y_top;
        // the app's icon heads the name; with a caption the name is the caption's title
        let icon_w = if has_icon && !tiny && caption.height <= 0.0 { 22.0 } else { 0.0 };
        if icon_w > 0.0 {
            layout.icon = Some([x0, y, icon_w, icon_w]);
            layout.icon_fixed = true;
        }
        let tx = x0 + if icon_w > 0.0 { icon_w + 8.0 } else { 0.0 };
        let tw = (width - (tx - x0)).max(1.0);
        if caption.height <= 0.0 {
            let app = self.label(&state.app.to_uppercase(), app_style, [tx, y, tw, 0.0], true);
            y += app.run.rows as f32 * app_style.height;
            layout.fixed_text.push(app);
            let line = self.label(&status.to_uppercase(), status_style, [tx, y, tw, 0.0], true);
            y = y.max(y_top + icon_w) + line.run.rows as f32 * status_style.height + status_style.gap;
            layout.fixed_text.push(line);
        }
        let errors = state.diagnostics.len();
        let groups = groups::groups(&state.diagnostics);
        let headline = if let Some(panic) = &state.parked {
            let what = if panic.stale { "stale code ran" } else { panic.message.lines().next().unwrap_or("") };
            let what: String = what.chars().take(160).collect();
            format!("Paused: {what}")
        } else if errors > 0 {
            plural(errors, "error", "errors")
        } else if state.mode == Mode::Update {
            update_headline(&state.domain)
        } else {
            state.app.clone()
        };
        let mut headline_style = headline_style;
        if tiny {
            headline_style = style_size(headline_style, 16.0);
        }
        let line = self.label(&headline, headline_style, [x0, y, width, 0.0], true);
        let rows = line.run.rows.min(2);
        y += rows as f32 * headline_style.height;
        layout.fixed_text.push(line);
        let mut sub = if let Some(panic) = &state.parked {
            let mut parts = Vec::new();
            if !panic.location.is_empty() {
                parts.push(format!("in {}", short_path(&panic.location)));
            }
            if !panic.thread.is_empty() {
                parts.push(format!("thread {}", panic.thread));
            }
            parts.join(" · ")
        } else if errors > 0 {
            let roots: usize = groups.iter().filter(|g| g.root).map(|g| g.members.len()).sum();
            let mut files: Vec<&str> = state.diagnostics.iter().map(|d| d.file.as_str()).filter(|f| !f.is_empty()).collect();
            files.sort_unstable();
            files.dedup();
            let mut parts = vec![format!("{roots} {root_label}{}", if roots == 1 { "" } else { "s" })];
            if errors > roots {
                parts.push(format!("{} {follow_label}", errors - roots));
            }
            if groups.len() < errors {
                parts.push(plural(groups.len(), "group", "groups"));
            }
            if !files.is_empty() {
                parts.push(plural(files.len(), "file", "files"));
            }
            parts.join(" · ")
        } else {
            String::new()
        };
        if update && state.parked.is_none() {
            sub = update_sub(state, sub);
        }
        if !sub.is_empty() && !tiny {
            let s = style(location_style, 11.0, if state.parked.is_some() { location_style.color } else { SOFT });
            let line = self.label(&sub, s, [x0, y + 2.0, width, 0.0], true);
            y += 2.0 + line.run.rows.min(2) as f32 * s.height;
            layout.fixed_text.push(line);
        }
        let header_end = y + 14.0;

        // ---- footer (fixed): key hints on desktop, buttons on touch
        let mut buttons = Vec::new();
        // the update view while it builds or restarts: its status, where the button was
        let mut footer_status = None;
        if env.touch || update {
            if self.input.is_some() {
                buttons.push((Action::Submit, labels[4].clone()));
                buttons.push((Action::Cancel, labels[5].clone()));
            } else {
                if update {
                    let (restart, status) = update_footer(state);
                    if let Some(label) = restart {
                        buttons.push((Action::Restart, label.to_string()));
                    }
                    footer_status = status;
                } else if state.can_retry || state.can_restart {
                    buttons.push((Action::Restart, labels[0].clone()));
                }
                if errors > 0 || state.parked.is_some() {
                    buttons.push((Action::Copy, labels[1].clone()));
                }
                if state.diagnostics.get(self.selected).is_some_and(|d| !d.file.is_empty()) {
                    buttons.push((Action::Open, labels[2].clone()));
                }
                if overlay {
                    buttons.push((Action::Dismiss, labels[3].clone()));
                }
            }
        }
        let gap = sizes.action_gap;
        let columns = (((width + gap) / (sizes.action_width + gap)).floor() as usize).max(1);
        let button_width = ((width - gap * (columns - 1) as f32) / columns as f32).max(1.0);
        let mut button_style = style(button_base, 12.0, button_base.color);
        button_style.align = 0.5;
        let button_rows = buttons.len().div_ceil(columns);
        let footer_height = if !buttons.is_empty() {
            button_rows as f32 * (sizes.action_height + gap)
        } else if !env.touch || footer_status.is_some() {
            let hint = self.label(&footer_status.as_deref().unwrap_or(&hints).to_uppercase(), hint_style, [x0, 0.0, width, 0.0], true);
            let h = hint.run.rows as f32 * hint_style.height + 10.0;
            let mut hint = hint;
            hint.position[1] = y_end - h + 6.0;
            layout.fixed_text.push(hint);
            h
        } else {
            0.0
        };
        let footer_top = y_end - footer_height;
        for (i, (action, label)) in buttons.iter().enumerate() {
            let row = i / columns;
            let at = x0 + (i % columns) as f32 * (button_width + gap);
            let by = footer_top + gap + row as f32 * (sizes.action_height + gap);
            let mut line = self.label(&label.to_uppercase(), button_style, [at, by, button_width, 0.0], true);
            line.position[1] = by + (sizes.action_height - line.run.rows as f32 * button_style.height) * 0.5;
            layout.fixed_text.push(line);
            layout.cards.push(Card {
                rect: [at, by, button_width, sizes.action_height],
                action: *action,
                accent: 3.0,
                members: 0..0,
                fixed: true,
            });
        }

        // ---- the galaxy's region and the list's column
        let body = (footer_top - header_end).max(1.0);
        let wide = width >= 700.0;
        let (galaxy, list_x, list_w, list_top) = if wide {
            let gw = (width * 0.36).min(360.0);
            (
                [frame[0], header_end, x0 - frame[0] + gw, body],
                x0 + gw + 20.0,
                width - gw - 20.0,
                header_end,
            )
        } else if body >= 320.0 {
            let gh = (body * 0.28).min(170.0);
            ([frame[0], header_end, frame[2], gh], x0, width, header_end + gh + 6.0)
        } else {
            // no room for both: the galaxy stays behind the list
            ([frame[0], header_end, frame[2], body], x0, width, header_end)
        };
        layout.galaxy = galaxy;
        let clip = [list_x, list_top, list_w.max(1.0), (footer_top - list_top - 4.0).max(1.0)];

        // ---- the list
        let pad = sizes.card_padding.min((list_w * 0.25).max(4.0));
        let text_x = list_x + pad + 4.0;
        let text_w = (list_w - 2.0 * pad - 4.0).max(1.0);
        let mut y = list_top;
        for group in &groups {
            let start = y;
            let n = group.members.len();
            let selected = group.members.contains(&self.selected);
            let shown = if selected { self.selected } else { group.members.start };
            let d = &state.diagnostics[shown];
            y += pad - 2.0;
            // kind line: ROOT CAUSE · RR0001 UNRESOLVED IMPORT ×4
            let kind = format!(
                "{} · {}{}{}",
                if group.root { &root_label } else { &follow_label }.to_uppercase(),
                group.code,
                if group.title.is_empty() { String::new() } else { format!(" {}", group.title.to_uppercase()) },
                if n > 1 { format!("  ×{n}") } else { String::new() },
            );
            let s = style(status_style, 9.5, if group.root { EMBER } else { DIM });
            y += self.flow(&mut layout, &kind, s, text_x, y, text_w) + 3.0;
            y += self.flow(&mut layout, &group.summary, error_style, text_x, y, text_w) + error_style.gap;
            if !d.file.is_empty() {
                let at = format!("{}:{}:{}", d.file, d.line, d.col);
                y += self.flow(&mut layout, &at, location_style, text_x, y, text_w) + location_style.gap;
            }
            let mut detail = Vec::new();
            if let Some(item) = &d.item {
                detail.push(item.clone());
            }
            for note in &d.notes {
                detail.push(format!("note: {note}"));
            }
            if let Some(help) = &d.suggestion {
                detail.push(format!("help: {}", help.message));
            }
            if !detail.is_empty() {
                let s = style(location_style, 11.0, SOFT);
                y += self.flow(&mut layout, &detail.join("\n"), s, text_x, y, text_w) + 4.0;
            }
            // the members of a folded group, one row each: the first ROWS and the selected one
            let mut rows = Vec::new();
            if n > 1 {
                y += 4.0;
                let row_style = style(location_style, 10.5, SOFT);
                let mut listed = 0;
                for i in group.members.clone() {
                    let first = i - group.members.start < ROWS || n <= ROWS + 1;
                    if !first && i != self.selected {
                        continue;
                    }
                    listed += 1;
                    let m = &state.diagnostics[i];
                    let what = if m.code == "RR0001" {
                        m.message.trim_start_matches("unresolved import ").trim_matches('`').to_string()
                    } else {
                        m.message.lines().next().unwrap_or("").to_string()
                    };
                    let text = if m.file.is_empty() {
                        what
                    } else {
                        format!("{}:{}   {what}", short_path(&m.file), m.line)
                    };
                    let mut s = row_style;
                    if i == self.selected {
                        s.color = error_style.color;
                    }
                    let h = self.flow(&mut layout, &text, s, text_x + 8.0, y + 2.0, text_w - 8.0) + 4.0;
                    rows.push(Card {
                        rect: [text_x - 2.0, y, text_w + 2.0, h],
                        action: Action::Select(i),
                        accent: 2.0,
                        members: i..i + 1,
                        fixed: false,
                    });
                    y += h;
                }
                if listed < n {
                    let s = style(location_style, 10.0, DIM);
                    let more = format!("+{} more · ↑/↓ steps through them", n - listed);
                    y += self.flow(&mut layout, &more, s, text_x + 8.0, y + 2.0, text_w - 8.0) + 2.0;
                }
            }
            y += pad - 2.0;
            layout.cards.push(Card {
                rect: [list_x, start, list_w, y - start],
                action: Action::Select(group.members.start),
                accent: if group.root { 1.0 } else { 0.0 },
                members: group.members.clone(),
                fixed: false,
            });
            layout.cards.extend(rows);
            y += 8.0;
        }
        if let Some(panic) = &state.parked {
            let start = y;
            y += pad - 2.0;
            let s = style(status_style, 9.5, EMBER);
            y += self.flow(&mut layout, "PANIC", s, text_x, y, text_w) + 3.0;
            y += self.flow(&mut layout, &panic.location, location_style, text_x, y, text_w) + location_style.gap;
            y += self.flow(&mut layout, &panic.message, panic_style, text_x, y, text_w) + panic_style.gap;
            y += pad - 2.0;
            let index = state.diagnostics.len();
            layout.cards.push(Card {
                rect: [list_x, start, list_w, y - start],
                action: Action::Select(index),
                accent: 1.0,
                members: index..index + 1,
                fixed: false,
            });
            y += 8.0;
            // the choices, each a button that says what it does (keys 1..9; Esc dismisses)
            if self.input.is_none() {
                let main = panic.thread == "main";
                let mut rows: Vec<(Action, String, &str)> = panic
                    .choices
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let (name, what) = choice_text(c, main, panic.keeps_state);
                        let key = if env.touch { String::new() } else { format!("{}  ", i + 1) };
                        (Action::Resume(i), format!("{key}{}", name.to_uppercase()), what)
                    })
                    .collect();
                if overlay {
                    let key = if env.touch { "" } else { "ESC  " };
                    rows.push((Action::Dismiss, format!("{key}{}", DISMISS_TEXT.0.to_uppercase()), DISMISS_TEXT.1));
                }
                let what_style = style(location_style, 11.0, SOFT);
                for (action, name, what) in rows {
                    let name_w = (list_w * 0.32).clamp(120.0, 240.0).min(list_w);
                    let mut label = self.label(&name, button_style, [list_x, y, name_w, 0.0], false);
                    let note = self.label(what, what_style, [list_x + name_w + 12.0, y, (list_w - name_w - 16.0).max(1.0), 0.0], false);
                    let text_h = (label.run.rows as f32 * button_style.height).max(note.run.rows as f32 * what_style.height);
                    let height = sizes.action_height.max(text_h + 12.0);
                    label.position[1] = y + (height - label.run.rows as f32 * button_style.height) * 0.5;
                    let mut note = note;
                    note.position[1] = y + (height - note.run.rows as f32 * what_style.height) * 0.5;
                    layout.text.push(label);
                    layout.text.push(note);
                    layout.cards.push(Card {
                        rect: [list_x, y, list_w, height],
                        action,
                        accent: 3.0,
                        members: 0..0,
                        fixed: false,
                    });
                    y += height + gap;
                }
            }
        }
        if let Some(input) = self.input.clone() {
            let text = format!("{input_label}\n{input}│");
            y += self.flow(&mut layout, &text, error_style, text_x, y, text_w) + 16.0;
        }
        layout.clip = clip;
        layout.content_height = (y - list_top).max(0.0);
        // fixed cards last; the list's cards in order of their tops (the frame's binary search)
        layout.cards.sort_by(|a, b| a.fixed.cmp(&b.fixed).then(a.rect[1].total_cmp(&b.rect[1])));
        layout
            .text
            .sort_by(|a, b| a.position[1].total_cmp(&b.position[1]));
        let mut end = 0.0_f32;
        layout.text_ends = layout
            .text
            .iter()
            .map(|line| {
                end = end.max(line.position[1] + line.run.rows as f32 * line.style.height);
                end
            })
            .collect();
        if self.reveal_selection {
            if let Some(card) = layout
                .cards
                .iter()
                .rev()
                .find(|c| !c.fixed && c.members.contains(&self.selected))
            {
                self.scroll = (card.rect[1] - list_top - 8.0).max(0.0);
            }
            self.reveal_selection = false;
        }
        if self.input.is_some() {
            self.scroll = (layout.content_height - layout.clip[3]).max(0.0);
        }
        self.text.end_layout();
        self.layout_revision = self.layout_revision.wrapping_add(1);
        self.pressed = None;
        self.layout = layout;
    }
}

fn style_size(base: Line, size: f32) -> Line {
    style(base, size, base.color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Diagnostic;

    /// The update view's layout of `state` on a desktop window: its cards.
    fn cards(state: &State) -> Vec<Action> {
        let mut writer = makepad_hal::CmdWriter::new(makepad_hal::session::HOST);
        let dialect = makepad_hal::dialect::MSL;
        let program = crate::Program::compile(&crate::Document::bundled(), dialect, 0, 1)
            .unwrap_or_else(|e| panic!("{:?}", e.iter().map(|d| d.message.clone()).collect::<Vec<_>>()));
        let mut renderer = Renderer {
            active: Some(program),
            pending: None,
            generation: 1,
            text: crate::text::Text::new(&mut writer).unwrap(),
            layout: Layout::default(),
            dirty: true,
            redraw: true,
            began: std::time::Instant::now(),
            input: None,
            selected: 0,
            reveal_selection: false,
            scroll: 0.0,
            dialect,
            bundled: true,
            clear_errors_on_install: false,
            icon_aspect: None,
            pressed: None,
            hovered: None,
            layout_revision: 0,
            presented_revision: 0,
            presented_scroll: 0.0,
            field: crate::field::Field::new(),
            layer: crate::layer::Layer::new(),
            instances: crate::InstanceBuffers::new(),
        };
        let env = Environment { touch: false, ..Environment::default() };
        renderer.layout(state, [900.0, 600.0], env, &Caption::default());
        renderer.layout.cards.iter().map(|c| c.action).collect()
    }

    fn update(phase: HostUpdatePhase) -> State {
        State {
            mode: Mode::Update,
            domain: "The JIT itself changed (makepad_script_std) -- Restart to update".into(),
            can_restart: true,
            host_update: Some(HostUpdate { phase, ..HostUpdate::default() }),
            ..State::default()
        }
    }

    #[test]
    fn update_mode_building_hides_restart_button_and_shows_progress() {
        let mut state = update(HostUpdatePhase::Building);
        state.host_update = Some(HostUpdate { phase: HostUpdatePhase::Building, done: 14, total: 42, building: "makepad-run".into(), elapsed_secs: 8, ..HostUpdate::default() });
        assert!(!cards(&state).contains(&Action::Restart), "a build on its way still offers a restart to click");
        let sub = update_sub(&state, String::new());
        assert!(sub.contains("14/42: makepad-run") && sub.contains("8 s"), "{sub}");
        assert_eq!(update_footer(&state), (None, Some(sub)), "the footer says the build where the button was");
        // every state of a build has its own line, and a long unit name is cut
        let says = |change: fn(&mut HostUpdate)| {
            let mut u = state.host_update.clone().unwrap();
            change(&mut u);
            format_host_update(&u)
        };
        assert_eq!(says(|u| u.waiting = "another restart's build".into()), "Waiting for another restart's build · 8 s");
        assert_eq!(says(|u| u.building.clear()), "Building new Relax Compiler 14/42 · 8 s");
        assert_eq!(says(|u| u.total = 0), "Building new Relax Compiler · 8 s");
        assert_eq!(says(|u| u.building = "x".repeat(40)), format!("Building new Relax Compiler 14/42: {}… · 8 s", "x".repeat(31)));
        assert_eq!(says(|u| u.phase = HostUpdatePhase::Restarting), "New Relax Compiler built · restarting…");
        // a retry's progress stands ahead of the failure it answers
        assert!(update_sub(&state, "1 root cause".into()).starts_with("Building new Relax Compiler 14/42: makepad-run · 8 s · 1 root cause"));
        // the offer, as before any of this: its button
        let offered = update(HostUpdatePhase::Offered);
        assert!(cards(&offered).contains(&Action::Restart), "the offer lost its button");
        assert_eq!(update_footer(&offered), (Some("Restart to update"), None));
        assert_eq!(update_headline(&offered.domain), "Relax itself changed (makepad_script_std) -- Restart to update");
        assert_eq!(update_footer(&State { host_update: None, ..offered }).0, Some("Restart to update"), "a run that says no phase offers the update");
    }

    #[test]
    fn update_mode_cannot_build_hides_restart_button() {
        let mut state = update(HostUpdatePhase::CannotBuild);
        let detail = "This Relax Compiler cannot rebuild itself · rebuild it by hand: cargo run --profile host -p makepad-run --bin makepad -- run x";
        state.host_update.as_mut().unwrap().detail = detail.into();
        assert!(!cards(&state).contains(&Action::Restart), "a loader that cannot build itself shows a button that cannot work");
        assert_eq!(update_sub(&state, String::new()), detail, "the view says how to rebuild by hand");
        assert_eq!(update_footer(&state), (None, None));
    }

    #[test]
    fn update_mode_failed_shows_retry_button() {
        let mut state = update(HostUpdatePhase::Failed);
        state.diagnostics = vec![Diagnostic::new("host rebuild", "", 0, 0, "rebuilding makepad FAILED")].into();
        let cards = cards(&state);
        assert!(cards.contains(&Action::Restart), "a failed rebuild cannot be retried: {cards:?}");
        assert_eq!(update_footer(&state).0.map(str::to_uppercase).as_deref(), Some("RETRY UPDATE"));
        assert!(update_sub(&state, "1 root cause".into()).starts_with("Rebuild failed"));
    }
}
