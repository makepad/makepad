//! `DbRow`: one line of any of codedb's lists (tree, source, relations,
//! tables). Text runs sit on one optical centre line; runs may be chips and
//! may be clickable.

use crate::theme::Palette;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    set_type_default() do #(DrawDbBox::script_shader(vm)){
        ..mod.draw.DrawQuad
        color: #0000
        radius: 0.0
        pixel: fn() {
            let p = self.pos * self.rect_size
            let half = self.rect_size * 0.5
            let r = min(self.radius, min(half.x, half.y))
            let q = abs(p - half) - half + vec2(r, r)
            let d = length(max(q, vec2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r
            let a = clamp(0.5 - d * self.draw_pass.dpi_factor, 0.0, 1.0) * self.color.a
            return vec4(self.color.rgb * a, a)
        }
    }

    mod.widgets.DbRowBase = #(DbRow::register_widget(vm))
    mod.widgets.DbRow = set_type_default() do mod.widgets.DbRowBase{
        width: Fill
        height: 22
        draw_ui +: {text_style: theme.font_regular{font_size: 9.5}}
        draw_bold +: {text_style: theme.font_bold{font_size: 9.5}}
        draw_mono +: {text_style: theme.font_code{font_size: 9.5}}
        draw_small +: {text_style: theme.font_bold{font_size: 8.0}}
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawDbBox {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live]
    pub radius: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tone {
    #[default]
    Text,
    Dim,
    Accent,
    Ok,
    Error,
    Warning,
    Info,
    Tertiary,
}

impl Tone {
    fn color(self, p: &Palette) -> Vec4f {
        match self {
            Tone::Text => p.text,
            Tone::Dim => p.dim,
            Tone::Accent => p.accent,
            Tone::Ok => p.ok,
            Tone::Error => p.error,
            Tone::Warning => p.warning,
            Tone::Info => p.info,
            Tone::Tertiary => p.tertiary,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Face {
    #[default]
    Ui,
    Bold,
    Mono,
    /// A small pill: badges, kind tags, counts.
    Chip,
}

/// What a click on a row or one of its runs means.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Click {
    #[default]
    None,
    Toggle(usize),
    Select(usize),
    /// An item named by path, as relation rows do.
    Path(String),
    Package(String),
    RunTests,
}

#[derive(Clone, Debug, Default)]
pub struct Run {
    pub text: String,
    pub face: Face,
    pub tone: Tone,
    pub click: Click,
}

impl Run {
    pub fn new(text: impl Into<String>, face: Face, tone: Tone) -> Self {
        Self { text: text.into(), face, tone, click: Click::None }
    }

    pub fn on(mut self, click: Click) -> Self {
        self.click = click;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct RowData {
    pub indent: f64,
    /// `Some(open)` draws a disclosure triangle that toggles.
    pub chevron: Option<(bool, usize)>,
    pub runs: Vec<Run>,
    pub selected: bool,
    /// Clicking anywhere else on the row.
    pub click: Click,
}

#[derive(Clone, Debug, Default)]
pub enum RowAction {
    #[default]
    None,
    Click(Click),
}

#[derive(Script, ScriptHook, Widget)]
pub struct DbRow {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_box: DrawDbBox,
    #[live]
    draw_ui: DrawText,
    #[live]
    draw_bold: DrawText,
    #[live]
    draw_mono: DrawText,
    #[live]
    draw_small: DrawText,
    #[rust]
    data: RowData,
    #[rust]
    palette: Palette,
    #[rust]
    hits: Vec<(Rect, Click)>,
    #[rust]
    hover: bool,
}

impl DbRow {
    pub fn set_data(&mut self, data: RowData, palette: Palette) {
        self.data = data;
        self.palette = palette;
    }

    fn click_at(&self, abs: DVec2) -> Click {
        self.hits.iter().find(|(r, _)| r.contains(abs)).map_or_else(|| self.data.click.clone(), |h| h.1.clone())
    }
}

impl Widget for DbRow {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        match event.hits(cx, self.draw_box.area()) {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                if self.click_at(e.abs) != Click::None {
                    cx.set_cursor(MouseCursor::Hand);
                    if !self.hover {
                        self.hover = true;
                        self.draw_box.redraw(cx);
                    }
                }
            }
            Hit::FingerHoverOut(_) => {
                self.hover = false;
                self.draw_box.redraw(cx);
            }
            Hit::FingerUp(e) if e.is_over && e.is_primary_hit() && e.was_tap() => {
                let click = self.click_at(e.abs);
                if click != Click::None {
                    cx.widget_action(self.uid, RowAction::Click(click));
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        let palette = self.palette;
        self.hits.clear();
        self.draw_box.radius = 5.0;
        self.draw_box.color = if self.data.selected {
            palette.select
        } else if self.hover {
            palette.hover
        } else {
            Vec4f { x: 0.0, y: 0.0, z: 0.0, w: 0.0 }
        };
        // Always drawn: it is the row's hit area.
        self.draw_box.draw_abs(cx, Rect { pos: rect.pos + dvec2(3.0, 0.0), size: dvec2((rect.size.x - 6.0).max(0.0), rect.size.y) });
        let mid = rect.pos.y + rect.size.y * 0.5;
        let mut x = rect.pos.x + 8.0 + self.data.indent;
        let right = rect.pos.x + rect.size.x - 6.0;
        if let Some((open, item)) = self.data.chevron {
            self.draw_ui.color = palette.dim;
            let glyph = if open { "▾" } else { "▸" };
            let size = self.draw_ui.layout(cx, 0.0, 0.0, None, false, Align::default(), glyph).size_in_lpxs;
            self.draw_ui.draw_abs(cx, dvec2(x, mid - size.height as f64 * 0.5), glyph);
            self.hits.push((Rect { pos: dvec2(x - 4.0, rect.pos.y), size: dvec2(16.0, rect.size.y) }, Click::Toggle(item)));
            x += 14.0;
        } else if self.data.indent > 0.0 {
            x += 14.0;
        }
        for run in &self.data.runs {
            if x >= right {
                break;
            }
            let color = run.tone.color(&palette);
            let draw = match run.face {
                Face::Ui => &mut self.draw_ui,
                Face::Bold => &mut self.draw_bold,
                Face::Mono => &mut self.draw_mono,
                Face::Chip => &mut self.draw_small,
            };
            draw.color = color;
            let measure = |draw: &mut DrawText, cx: &mut Cx2d, s: &str| {
                let size = draw.layout(cx, 0.0, 0.0, None, false, Align::default(), s).size_in_lpxs;
                (size.width as f64, size.height as f64)
            };
            let chip = run.face == Face::Chip;
            let pad = if chip { 5.0 } else { 0.0 };
            let mut text = run.text.as_str();
            // Code sits on a column grid: a run's own layout may drop the
            // spaces at its ends.
            let cell = if run.face == Face::Mono { measure(draw, cx, "0000000000").0 / 10.0 } else { 0.0 };
            let (mut width, mut height) = measure(draw, cx, text);
            if run.face == Face::Mono {
                width = cell * text.chars().count() as f64;
                height = measure(draw, cx, "0").1;
            }
            let clipped;
            if x + width + pad * 2.0 > right {
                // Cut at the row's edge, by the run's average advance.
                let count = text.chars().count().max(1);
                let fit = (((right - x - pad * 2.0) / (width / count as f64)) as usize).saturating_sub(1);
                clipped = text.chars().take(fit).chain(['…']).collect::<String>();
                text = &clipped;
                width = if run.face == Face::Mono { cell * text.chars().count() as f64 } else { measure(draw, cx, text).0 };
            }
            let cut = text.len() < run.text.len();
            let area = Rect { pos: dvec2(x, rect.pos.y), size: dvec2(width + pad * 2.0, rect.size.y) };
            if chip {
                self.draw_box.radius = 7.0;
                self.draw_box.color = Vec4f { w: 0.16, ..color };
                self.draw_box.draw_abs(cx, Rect { pos: dvec2(x, mid - 7.5), size: dvec2(width + pad * 2.0, 15.0) });
            }
            draw.draw_abs(cx, dvec2(x + pad, mid - height * 0.5), text);
            if run.click != Click::None {
                self.hits.push((area, run.click.clone()));
            }
            // Nothing follows a cut run.
            if cut {
                break;
            }
            x += width + pad * 2.0 + if chip { 4.0 } else if run.face == Face::Mono { 0.0 } else { 6.0 };
        }
        DrawStep::done()
    }
}
