#![forbid(unsafe_code)]
//! Chrome DevTools-inspired docked console drawer and log readout for the
//! native engine.

use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // Log rows: errors and warnings get a soft tinted row and a crisp 2px
    // left stripe; every row ends on a faint separator hairline.
    let ConsoleLogView = set_type_default() do #(ConsoleLogView::register_widget(vm)){
        width: Fill height: Fit flow: Down
        padding: Inset{bottom: 6}
        draw_text +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.tab_text}
        draw_debug +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.tab_text_inactive}
        draw_warn +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.dt_warn}
        draw_error +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.dt_error}
        draw_echo +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.dt_accent_text}
        warn_bg: mod.browser_theme.dt_warn_bg
        error_bg: mod.browser_theme.dt_error_bg
        row_bg +: {
            line: uniform(mod.browser_theme.dt_row_line)
            pixel: fn() {
                if self.pos.y * self.rect_size.y >= self.rect_size.y - 1.0 {return Pal.premul(self.line)}
                return Pal.premul(self.color)
            }
        }
        repeat_bg +: {
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.rect_size.y * 0.25)
                return sdf.fill(self.color)
            }
        }
    }

    mod.widgets.MpConsolePane = set_type_default() do #(ConsolePane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        DtBar{
            severity_all := DtPillOn{text: "All"}
            severity_errors := DtPill{text: "Errors"} severity_warnings := DtPill{text: "Warnings"}
            severity_info := DtPill{text: "Info"}
            DtVDivider{}
            console_filter := DtField{empty_text: "Filter output"}
        }
        ScrollYView{
            width: Fill
            height: Fill
            flow: Down
            scroll_bars +: {auto_tail: true}
            console_log := ConsoleLogView{}
        }
        // The REPL prompt: a hairline above, an accent `>` and a borderless
        // field, as calm as the log it writes into.
        SolidView{
            width: Fill height: 36 flow: Right align: Align{y: 0.5} spacing: 6
            padding: Inset{left: 10 right: 8 top: 1}
            draw_bg +: {
                color: mod.browser_theme.console_bg
                line: uniform(mod.browser_theme.dt_hairline)
                pixel: fn() {
                    if self.pos.y * self.rect_size.y < 1.0 {return Pal.premul(self.line)}
                    return Pal.premul(self.color)
                }
            }
            Label{text: ">" draw_text +: {color: mod.browser_theme.dt_accent text_style: theme.font_code{font_size: 10}}}
            inspected := DtPillOn{text: "$0" visible: false draw_text +: {text_style: theme.font_code{font_size: 9}}}
            console_input := DtField{
                height: 28 padding: Inset{left: 2 right: 8 top: 4.5 bottom: 6.5}
                empty_text: "Evaluate JavaScript"
                draw_bg +: {
                    color: #0000 color_hover: #0000 color_focus: #0000 color_down: #0000 color_empty: #0000
                    border_color: #0000 border_color_empty: #0000 border_color_hover: #0000
                    border_color_focus: #0000 border_color_down: #0000
                }
                draw_text +: {text_style: theme.font_code{font_size: 9.5}}
            }
        }
    }
}

pub fn format_ops(ops: u64) -> String {
    if ops >= 1_000_000 {
        format!("{:.1}M", ops as f64 / 1e6)
    } else if ops >= 1000 {
        format!("{:.1}k", ops as f64 / 1e3)
    } else {
        ops.to_string()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Severity {
    #[default]
    All,
    Errors,
    Warnings,
    Info,
}

impl Severity {
    fn accepts(self, level: u8) -> bool {
        match self {
            Self::All => true,
            Self::Errors => level == 3,
            Self::Warnings => level == 2,
            Self::Info => matches!(level, 0 | 1 | 4 | 5),
        }
    }
}

#[derive(Default)]
struct History {
    commands: Vec<String>,
    index: Option<usize>,
    draft: String,
}

impl History {
    fn submit(&mut self, command: String) {
        if self.commands.last() != Some(&command) {
            self.commands.push(command);
        }
        self.index = None;
        self.draft.clear();
    }
    fn step(&mut self, up: bool, text: &str) -> Option<&str> {
        let i = match (up, self.index) {
            (true, None) if !self.commands.is_empty() => {
                self.draft = text.into();
                self.commands.len() - 1
            }
            (true, Some(i)) => i.saturating_sub(1),
            (false, Some(i)) if i + 1 < self.commands.len() => i + 1,
            (false, Some(_)) => {
                self.index = None;
                return Some(&self.draft);
            }
            _ => return None,
        };
        self.index = Some(i);
        Some(&self.commands[i])
    }
}

const FILTERS: [(&[LiveId], Severity); 4] = [
    (ids!(severity_all), Severity::All),
    (ids!(severity_errors), Severity::Errors),
    (ids!(severity_warnings), Severity::Warnings),
    (ids!(severity_info), Severity::Info),
];

#[derive(Script, ScriptHook, Widget)]
pub struct ConsolePane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    history: History,
}

impl ConsolePane {
    pub fn actions(&mut self, cx: &mut Cx, actions: &Actions, w: &mut crate::WebView) {
        let log = self.view.widget(cx, ids!(console_log));
        if let Some(mut log) = log.borrow_mut::<ConsoleLogView>() {
            let mut changed = false;
            for (p, s) in FILTERS {
                if self.view.button(cx, p).clicked(actions) {
                    log.severity = s;
                    changed = true;
                }
            }
            if let Some(q) = self.view.text_input(cx, ids!(console_filter)).changed(actions) {
                log.query = q.to_lowercase();
                changed = true;
            }
            if changed {
                for (p, s) in FILTERS {
                    crate::devtools::mark_button(cx, self.view.button(cx, p), s == log.severity);
                }
                log.filter(cx);
            }
        }
        let input = self.view.text_input(cx, ids!(console_input));
        if let Some((text, _)) = input.returned(actions) {
            if !text.trim().is_empty() {
                self.history.submit(text.clone());
                w.eval_js(cx, text);
            }
            input.set_text(cx, "");
            input.set_key_focus(cx);
        }
        if self.view.button(cx, ids!(inspected)).clicked(actions) {
            input.set_text(cx, "$0");
            input.set_key_focus(cx);
        }
    }
    pub fn history_key(&mut self, cx: &mut Cx, key: &KeyEvent) -> bool {
        let input = self.view.text_input(cx, ids!(console_input));
        if !matches!(key.key_code, KeyCode::ArrowUp | KeyCode::ArrowDown) || key.modifiers.any() || !input.key_focus(cx)
        {
            return false;
        }
        if let Some(text) = self.history.step(key.key_code == KeyCode::ArrowUp, &input.text()) {
            input.set_text(cx, text);
            if let Some(mut field) = input.borrow_mut() {
                field.move_cursor_text_end(cx, false);
            }
        }
        true
    }
}

impl Widget for ConsolePane {
    fn handle_event(&mut self, cx: &mut Cx, e: &Event, s: &mut Scope) {
        self.view.handle_event(cx, e, s);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, s: &mut Scope, w: Walk) -> DrawStep {
        self.view.draw_walk(cx, s, w)
    }
}

struct DisplayLine {
    level: u8,
    text: String,
    repeats: usize,
}

fn display_message(text: &str) -> String {
    use makepad_strict_json::{parse, Value};
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        match parse(trimmed.as_bytes()) {
            Ok(Value::Obj(fields)) if !fields.is_empty() => {
                let rows = fields
                    .into_iter()
                    .map(|(k, v)| format!("  {}: {}", Value::Str(k).to_json(), v.to_json()))
                    .collect::<Vec<_>>();
                return format!("{{\n{}\n}}", rows.join(",\n"));
            }
            Ok(Value::Arr(a)) => return format!("[{}]", a.iter().map(Value::to_json).collect::<Vec<_>>().join(", ")),
            _ => {}
        }
    }
    text.lines()
        .map(|s| if s.trim_start().starts_with("at ") { format!("    {}", s.trim_start()) } else { s.to_owned() })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Script, ScriptHook, Widget)]
pub struct ConsoleLogView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_debug: DrawText,
    #[live]
    draw_warn: DrawText,
    #[live]
    draw_error: DrawText,
    #[live]
    draw_echo: DrawText,
    #[rust]
    rows: Vec<crate::native_backend::ConsoleEntry>,
    #[rust]
    shown: Vec<DisplayLine>,
    #[rust]
    severity: Severity,
    #[rust]
    query: String,
    #[live]
    repeat_bg: DrawColor,
    #[live]
    row_bg: DrawColor,
    #[live]
    stripe: DrawColor,
    #[live]
    warn_bg: Vec4f,
    #[live]
    error_bg: Vec4f,
}

impl ConsoleLogView {
    pub fn set_rows(&mut self, cx: &mut Cx, rows: Vec<crate::native_backend::ConsoleEntry>) {
        self.rows = rows;
        self.filter(cx);
    }
    fn filter(&mut self, cx: &mut Cx) {
        self.shown.clear();
        let mut previous = None;
        for row in &self.rows {
            let key = (row.level, row.from_page, &*row.text);
            if !self.severity.accepts(row.level)
                || !self.query.is_empty() && !row.text.to_lowercase().contains(&self.query)
            {
                previous = None;
                continue;
            }
            if previous == Some(key) {
                if let Some(d) = self.shown.last_mut() {
                    d.repeats += 1;
                }
            } else {
                self.shown.push(DisplayLine { level: row.level, text: display_message(&row.text), repeats: 1 });
            }
            previous = Some(key);
        }
        self.redraw(cx);
    }
}

impl Widget for ConsoleLogView {
    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let clear = vec4(0., 0., 0., 0.);
        for row in &self.shown {
            let (bg, accent) = match row.level {
                2 => (self.warn_bg, self.draw_warn.color),
                3 => (self.error_bg, self.draw_error.color),
                _ => (clear, clear),
            };
            self.row_bg.color = bg;
            let layout = Layout {
                flow: Flow::right(),
                spacing: 6.,
                padding: Inset { left: 12., right: 10., top: 3., bottom: 4. },
                ..Default::default()
            };
            self.row_bg.begin(cx, Walk::fill_fit(), layout);
            let draw = match row.level {
                0 => &mut self.draw_debug,
                2 => &mut self.draw_warn,
                3 => &mut self.draw_error,
                4 | 5 => &mut self.draw_echo,
                _ => &mut self.draw_text,
            };
            if row.repeats > 1 {
                // A rounded count pill in the row's own ink, Chrome-style.
                let badge = format!("×{}", row.repeats);
                let size = draw.layout(cx, 0., 0., None, false, Align::default(), &badge).size_in_lpxs;
                let rect = cx.walk_turtle(Walk::fixed(size.width as f64 + 12., 15.));
                let ink = draw.color;
                self.repeat_bg.color = vec4(ink.x, ink.y, ink.z, 0.2);
                self.repeat_bg.draw_abs(cx, rect);
                draw.draw_abs(cx, rect.pos + dvec2(6., (15. - size.height as f64) * 0.5), &badge);
            }
            draw.draw_walk(cx, Walk::fill_fit(), Align::default(), &row.text);
            self.row_bg.end(cx);
            if accent.w > 0. {
                let r = self.row_bg.draw_vars.area.rect(cx);
                self.stripe.color = accent;
                self.stripe.draw_abs(cx, Rect { pos: r.pos, size: dvec2(2., (r.size.y - 1.).max(0.)) });
            }
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn console_history_up_down_preserves_draft_and_severity_filters() {
        let mut h = History::default();
        for cmd in ["one", "two", "two"] {
            h.submit(cmd.into());
        }
        assert_eq!(h.step(true, "draft"), Some("two"));
        assert_eq!(h.step(true, "two"), Some("one"));
        assert_eq!(h.step(false, "one"), Some("two"));
        assert_eq!(h.step(false, "two"), Some("draft"));
        for level in 0..=5 {
            assert!(Severity::All.accepts(level));
            assert_eq!(Severity::Errors.accepts(level), level == 3);
            assert_eq!(Severity::Warnings.accepts(level), level == 2);
            assert_eq!(Severity::Info.accepts(level), level != 2 && level != 3);
        }
        assert!(display_message(r#"{"ok":true}"#).contains("\n  \"ok\": true\n"));
        assert_eq!(display_message("TypeError\nat run"), "TypeError\n    at run");
    }
}
