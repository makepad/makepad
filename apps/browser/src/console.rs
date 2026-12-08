#![forbid(unsafe_code)]
//! Chrome DevTools-inspired docked console drawer and log readout for the
//! native engine.

use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let ConsoleLogView = set_type_default() do #(ConsoleLogView::register_widget(vm)){
        width: Fill height: Fit flow: Down
        padding: Inset{left: 10 right: 10 top: 4 bottom: 4}
        draw_text +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.tab_text}
        draw_debug +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.tab_text_inactive}
        draw_warn +: {text_style: theme.font_code{font_size: 9.5} color: #xf29900ff}
        draw_error +: {text_style: theme.font_code{font_size: 9.5} color: #xf28b82ff}
        draw_echo +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.omnibox_ring}
    }

    mod.widgets.MpConsolePane = set_type_default() do #(ConsolePane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        View{width: Fill height: 26 flow: Right
            severity_all := DtButton{text: "All" draw_bg +: {color: mod.browser_theme.btn_hover}}
            severity_errors := DtButton{text: "Errors"} severity_warnings := DtButton{text: "Warnings"}
            severity_info := DtButton{text: "Info"}
            console_filter := DtField{empty_text: "Filter output"}
        }
        ScrollYView{
            width: Fill
            height: Fill
            flow: Down
            scroll_bars +: {auto_tail: true}
            console_log := ConsoleLogView{}
        }
        View{
            width: Fill
            height: 36
            padding: Inset{left: 8 right: 8 top: 4 bottom: 4}
            align: Align{x: 0.0 y: 0.0}
            inspected := DtButton{text: "$0" visible: false}
            console_input := TextInputFlat{
                width: Fill
                height: 28
                margin: Inset{}
                padding: Inset{left: 10 right: 10 top: 4.5 bottom: 6.5}
                empty_text: "Evaluate JavaScript"
                draw_bg +: {
                    border_radius: 4.0
                    border_size: 1.0
                    color: mod.browser_theme.console_input_bg
                    color_hover: mod.browser_theme.console_input_bg
                    color_focus: mod.browser_theme.console_input_bg
                    color_empty: mod.browser_theme.console_input_bg
                    border_color: mod.browser_theme.console_input_border
                    border_color_hover: mod.browser_theme.console_input_border
                    border_color_focus: mod.browser_theme.omnibox_ring
                    border_color_empty: mod.browser_theme.console_input_border
                }
                draw_cursor +: {
                    color: mod.browser_theme.omnibox_cursor
                }
                draw_text +: {
                    color: mod.browser_theme.omnibox_text
                    color_hover: mod.browser_theme.omnibox_text
                    color_focus: mod.browser_theme.omnibox_text
                    color_empty: mod.browser_theme.omnibox_placeholder
                    color_empty_hover: mod.browser_theme.omnibox_placeholder
                    text_style: theme.font_code{font_size: 9.5}
                }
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
        for row in &self.shown {
            cx.begin_turtle(Walk::fill_fit(), Layout { flow: Flow::right(), ..Default::default() });
            if row.repeats > 1 {
                let badge = format!("×{}", row.repeats);
                let width = self.draw_echo.layout(cx, 0., 0., None, false, Align::default(), &badge).size_in_lpxs.width
                    as f64
                    + 8.;
                let rect = cx.walk_turtle(Walk::fixed(width + 4., 17.));
                self.repeat_bg.color = vec4(0.35, 0.55, 0.85, 0.22);
                self.repeat_bg.draw_abs(cx, Rect { size: dvec2(width, 17.), ..rect });
                self.draw_echo.draw_abs(cx, rect.pos + dvec2(4., 1.), &badge);
            }
            let draw = match row.level {
                0 => &mut self.draw_debug,
                2 => &mut self.draw_warn,
                3 => &mut self.draw_error,
                4 | 5 => &mut self.draw_echo,
                _ => &mut self.draw_text,
            };
            draw.draw_walk(cx, Walk::fill_fit(), Align::default(), &row.text);
            cx.end_turtle();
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
