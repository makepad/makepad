//! The terminal pane: draws the cell grid of a `Terminal` (the VT100 screen
//! from `agent_vm`) and turns keys and pastes into the bytes the agent reads.
//!
//! The widget owns the screen model. Its host feeds it the agent's output
//! ([`AgentTermView::feed`]), collects what the user typed
//! ([`AgentTermView::take_input`]) and learns of a new grid size
//! ([`AgentTermView::take_resize`]).
//!
//! Cost: a draw walks `cols * rows` cells once (one quad per run of equal
//! background, one glyph instance per visible character) and happens only
//! when the screen, the scroll position or the focus changed.

use crate::keys::{encode_key, encode_paste};
use makepad_agent_vm::terminal::{attr, Color, Terminal};
use makepad_widgets::makepad_draw::shader::draw_text::PreparedGlyph;
use makepad_widgets::text::geom::Point;
use makepad_widgets::*;
use std::collections::HashMap;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    /** One flat quad: a run of cell backgrounds, the cursor, an underline. */
    set_type_default() do #(DrawAgentCell::script_shader(vm)) {
        ..mod.draw.DrawQuad
        draw_call_group: @agent_term_cell
        color: #x0f1216
        pixel: fn() {
            return vec4(self.color.rgb * self.color.a, self.color.a)
        }
    }

    mod.widgets.AgentTermViewBase = #(AgentTermView::register_widget(vm))

    /** The agent's terminal: a monospace cell grid. */
    mod.widgets.AgentTermView = set_type_default() do mod.widgets.AgentTermViewBase {
        width: Fill
        height: Fill
        /** terminal font size in points 6..24 step 0.5 */
        font_size: 10.0
        /** inner padding in pixels 0..32 step 1 */
        pad: 6.0
        draw_bg +: {
            color: uniform(#x0f1216)
            pixel: fn() {
                return vec4(self.color.rgb * self.color.a, self.color.a)
            }
        }
        draw_cell +: {}
        draw_text +: {
            draw_call_group: @agent_term_text
            text_style: TextStyle{
                font_family: FontFamily{
                    latin := FontMember{
                        res: crate_resource("makepad_widgets:resources/jetbrains_mono_variable.ttf")
                        asc: 0.0 desc: 0.0 weight: 400.0
                    }
                    emoji := FontMember{
                        res: crate_resource("makepad_widgets:resources/NotoColorEmoji.ttf")
                        asc: 0.0 desc: 0.0
                    }
                }
                line_spacing: 1.0
            }
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawAgentCell {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

/// The screen's own foreground and background.
const DEFAULT_FG: [u8; 3] = [0xd5, 0xda, 0xe3];
const DEFAULT_BG: [u8; 3] = [0x0f, 0x12, 0x16];

fn rgba(rgb: [u8; 3], alpha: f32) -> Vec4f {
    vec4(rgb[0] as f32 / 255.0, rgb[1] as f32 / 255.0, rgb[2] as f32 / 255.0, alpha)
}

#[derive(Clone, Copy)]
struct CachedGlyph {
    glyph: PreparedGlyph,
    font_size_in_lpxs: f32,
    x_offset_in_lpxs: f32,
}

/// The colours a cell is drawn in, with its attributes applied.
fn cell_colors(fg: Color, bg: Color, attrs: u8) -> ([u8; 3], Option<[u8; 3]>) {
    // Bold brightens the eight base colours, as terminals do.
    let fg = match fg {
        Color::Indexed(index) if index < 8 && attrs & attr::BOLD != 0 => Color::Indexed(index + 8),
        other => other,
    };
    let (mut fg_rgb, mut bg_rgb) = (fg.rgb(DEFAULT_FG), bg.rgb(DEFAULT_BG));
    let mut filled = bg != Color::Default;
    if attrs & attr::INVERSE != 0 {
        std::mem::swap(&mut fg_rgb, &mut bg_rgb);
        filled = true;
    }
    (fg_rgb, filled.then_some(bg_rgb))
}

#[derive(Script, ScriptHook, Widget)]
pub struct AgentTermView {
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
    draw_bg: DrawQuad,
    #[live]
    draw_cell: DrawAgentCell,
    #[live]
    draw_text: DrawText,
    #[live(10.0)]
    font_size: f64,
    #[live(6.0)]
    pad: f64,

    #[rust]
    area: Area,
    #[rust]
    rect: Rect,
    #[rust(Terminal::new(80, 24))]
    terminal: Terminal,
    #[rust]
    cell_w: f64,
    #[rust]
    cell_h: f64,
    #[rust]
    cell_baseline: f64,
    #[rust]
    glyph_cache: HashMap<char, Option<CachedGlyph>>,
    #[rust]
    glyph_cache_key: (u64, u64, u64, u64),
    /// Lines scrolled back from the bottom (0 is the live screen).
    #[rust]
    view_offset: usize,
    /// What the user typed since the host last took it.
    #[rust]
    outbox: Vec<u8>,
    /// The grid changed size since the host last asked.
    #[rust]
    resized: bool,
}

impl AgentTermView {
    /// Shows `bytes` of the agent's output.
    pub fn feed(&mut self, cx: &mut Cx, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let before = self.terminal.generation();
        self.terminal.feed(bytes);
        // Answers to the program's queries (cursor position, device
        // attributes) go back as if typed.
        self.outbox.extend(self.terminal.take_responses());
        if self.terminal.generation() != before {
            self.draw_bg.redraw(cx);
        }
    }

    /// Clears the screen and the scrollback, for a new session.
    pub fn clear(&mut self, cx: &mut Cx) {
        let (cols, rows) = self.terminal.size();
        self.terminal = Terminal::new(cols, rows);
        self.view_offset = 0;
        self.outbox.clear();
        self.draw_bg.redraw(cx);
    }

    /// The bytes typed since the last call.
    pub fn take_input(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outbox)
    }

    /// The grid as `(cols, rows)`.
    pub fn grid(&self) -> (u16, u16) {
        self.terminal.size()
    }

    /// The new grid size, once after each change.
    pub fn take_resize(&mut self) -> Option<(u16, u16)> {
        std::mem::take(&mut self.resized).then(|| self.terminal.size())
    }

    /// The window title the program set.
    pub fn title(&self) -> &str {
        self.terminal.title()
    }

    pub fn take_key_focus(&self, cx: &mut Cx) {
        cx.set_key_focus(self.area);
    }

    fn refresh_metrics(&mut self, cx: &mut Cx2d) {
        self.draw_text.text_style.font_size = self.font_size as f32;
        // Cached glyph slots are void once the atlas starts over or a font
        // family gains a face it lacked.
        let epoch = cx.fonts.borrow().rasterizer().borrow().epoch();
        let families = cx.fonts.borrow().font_family_generation();
        let key = (self.font_size.to_bits(), cx.current_dpi_factor().to_bits(), epoch, families);
        if key != self.glyph_cache_key {
            self.glyph_cache.clear();
            self.glyph_cache_key = key;
        }
        if let Some(run) = self.draw_text.prepare_single_line_run(cx, "M") {
            if let Some(glyph) = run.glyphs.first() {
                self.cell_w = glyph.advance_in_lpxs as f64;
                let glyph_h = (run.ascender_in_lpxs - run.descender_in_lpxs) as f64;
                self.cell_h = (glyph_h * self.draw_text.text_style.line_spacing as f64).ceil();
                self.cell_baseline = (self.cell_h - glyph_h) * 0.5 + run.ascender_in_lpxs as f64;
            }
        }
        if self.cell_w <= 0.0 {
            self.cell_w = self.font_size * 0.6;
        }
        if self.cell_h <= 0.0 {
            self.cell_h = self.font_size * 1.3;
            self.cell_baseline = self.font_size;
        }
    }

    fn cached_glyph(&mut self, cx: &mut Cx2d, ch: char) -> Option<CachedGlyph> {
        if let Some(hit) = self.glyph_cache.get(&ch) {
            return *hit;
        }
        let mut buf = [0u8; 4];
        let prepared = self.draw_text.prepare_single_line_run(cx, ch.encode_utf8(&mut buf));
        let cached = prepared.and_then(|run| {
            run.glyphs.first().map(|g| CachedGlyph {
                glyph: g.glyph,
                font_size_in_lpxs: g.font_size_in_lpxs,
                x_offset_in_lpxs: g.pen_x_in_lpxs + g.offset_x_in_lpxs,
            })
        });
        // A glyph still on its way from the rasterizer is not kept: the
        // redraw it triggers when it lands caches the real one.
        if cached.is_some_and(|g| !g.glyph.is_pending()) {
            self.glyph_cache.insert(ch, cached);
        }
        cached
    }

    /// The grid that fits the widget's rectangle.
    fn fit_grid(&self) -> (u16, u16) {
        let cols = ((self.rect.size.x - self.pad * 2.0) / self.cell_w).floor().clamp(2.0, 1000.0);
        let rows = ((self.rect.size.y - self.pad * 2.0) / self.cell_h).floor().clamp(1.0, 1000.0);
        (cols as u16, rows as u16)
    }

    fn draw_grid(&mut self, cx: &mut Cx2d) {
        let (cols, rows) = self.terminal.size();
        let (cols, rows) = (cols as usize, rows as usize);
        let (cell_w, cell_h) = (self.cell_w, self.cell_h);
        let origin = dvec2(self.rect.pos.x + self.pad, self.rect.pos.y + self.pad);
        let offset = self.view_offset.min(self.terminal.scrollback_len());
        let focused = cx.has_key_focus(self.area);
        let cursor = (offset == 0 && self.terminal.cursor_visible()).then(|| self.terminal.cursor());

        self.draw_bg.draw_abs(cx, self.rect);

        // Layer 1: backgrounds, one quad per run of equal colour, then the
        // cursor and the underlines.
        self.draw_cell.new_draw_call(cx);
        let mut glyphs: Vec<(char, f64, f64, Vec4f)> = Vec::new();
        let mut underlines: Vec<(f64, f64, Vec4f)> = Vec::new();
        for y in 0..rows {
            let row = self.terminal.view_row(y, offset);
            let top = origin.y + y as f64 * cell_h;
            let mut run: Option<(usize, [u8; 3])> = None;
            for x in 0..=cols {
                let cell = row.get(x).filter(|_| x < cols);
                let (fg, bg) = match cell {
                    Some(cell) => cell_colors(cell.fg, cell.bg, cell.attrs),
                    None => (DEFAULT_FG, None),
                };
                // A run ends where the colour changes, and at the row's end.
                if run.map(|(_, color)| color) != bg {
                    if let Some((start, color)) = run.take() {
                        self.draw_cell.color = rgba(color, 1.0);
                        let pos = dvec2(origin.x + start as f64 * cell_w, top);
                        self.draw_cell.draw_abs(cx, Rect { pos, size: dvec2((x - start) as f64 * cell_w, cell_h) });
                    }
                    run = bg.map(|color| (x, color));
                }
                let Some(cell) = cell else { continue };
                if cell.attrs & (attr::WIDE_TAIL | attr::HIDDEN) != 0 {
                    continue;
                }
                let alpha = if cell.attrs & attr::DIM != 0 { 0.6 } else { 1.0 };
                let under_cursor = focused && cursor == Some((x, y));
                let color = if under_cursor { rgba(DEFAULT_BG, 1.0) } else { rgba(fg, alpha) };
                let left = origin.x + x as f64 * cell_w;
                if cell.ch != ' ' && cell.ch != '\0' {
                    glyphs.push((cell.ch, left, top, color));
                }
                if cell.attrs & attr::UNDERLINE != 0 {
                    underlines.push((left, top, color));
                }
            }
        }
        if let Some((x, y)) = cursor {
            // A block with the keyboard, a bar at the cell's foot without.
            let pos = dvec2(origin.x + x as f64 * cell_w, origin.y + y as f64 * cell_h);
            self.draw_cell.color = rgba(DEFAULT_FG, if focused { 1.0 } else { 0.55 });
            let rect = if focused {
                Rect { pos, size: dvec2(cell_w, cell_h) }
            } else {
                Rect { pos: dvec2(pos.x, pos.y + cell_h - 2.0), size: dvec2(cell_w, 2.0) }
            };
            self.draw_cell.draw_abs(cx, rect);
        }
        for (left, top, color) in underlines {
            self.draw_cell.color = color;
            self.draw_cell.draw_abs(cx, Rect { pos: dvec2(left, top + cell_h - 1.5), size: dvec2(cell_w, 1.0) });
        }

        // Layer 2: glyphs, in one instance batch.
        self.draw_text.new_draw_call(cx);
        self.draw_text.begin_many_instances(cx);
        let baseline = self.cell_baseline;
        for (ch, left, top, color) in glyphs {
            if let Some(glyph) = self.cached_glyph(cx, ch) {
                let point = Point::new((left + glyph.x_offset_in_lpxs as f64) as f32, (top + baseline) as f32);
                self.draw_text.draw_prepared_glyph_abs(cx, point, glyph.font_size_in_lpxs, glyph.glyph, color);
            }
        }
        self.draw_text.end_many_instances(cx);
    }

    fn scroll(&mut self, cx: &mut Cx, lines: isize) {
        let max = self.terminal.scrollback_len() as isize;
        let next = (self.view_offset as isize + lines).clamp(0, max) as usize;
        if next != self.view_offset {
            self.view_offset = next;
            self.draw_bg.redraw(cx);
        }
    }

    fn type_bytes(&mut self, cx: &mut Cx, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        // Typing shows the live screen again.
        if self.view_offset != 0 {
            self.view_offset = 0;
            self.draw_bg.redraw(cx);
        }
        self.outbox.extend(bytes);
    }
}

impl Widget for AgentTermView {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        self.rect = cx.turtle().rect();
        self.refresh_metrics(cx);
        let grid = self.fit_grid();
        if grid != self.terminal.size() {
            self.terminal.resize(grid.0, grid.1);
            self.view_offset = 0;
            self.resized = true;
            // The host hears of the new size on the next signal.
            SignalToUI::set_ui_signal();
        }
        self.draw_grid(cx);
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        match event.hits(cx, self.area) {
            Hit::FingerDown(_) => {
                cx.set_key_focus(self.area);
            }
            Hit::FingerScroll(e) => {
                let lines = (e.scroll.y / self.cell_h.max(1.0)).round() as isize;
                // Scrolling up (negative) goes back into the scrollback.
                self.scroll(cx, -lines.clamp(-200, 200));
            }
            Hit::KeyFocus(_) => {
                cx.set_key_focus_takes_text(self.area, true);
                self.draw_bg.redraw(cx);
            }
            Hit::KeyFocusLost(_) => {
                self.draw_bg.redraw(cx);
            }
            Hit::KeyDown(e) => {
                // Shift+PageUp/PageDown page through the scrollback.
                let page = self.terminal.size().1.max(2) as isize - 1;
                match e.key_code {
                    KeyCode::PageUp if e.modifiers.shift => self.scroll(cx, page),
                    KeyCode::PageDown if e.modifiers.shift => self.scroll(cx, -page),
                    code => {
                        if let Some(bytes) = encode_key(code, &e.modifiers, self.terminal.app_cursor_keys()) {
                            self.type_bytes(cx, bytes);
                        }
                    }
                }
            }
            Hit::TextInput(e) => {
                if e.replace_last {
                    return;
                }
                let bytes = if e.was_paste {
                    encode_paste(&e.input, self.terminal.bracketed_paste())
                } else {
                    // The Return key arrives as a key press.
                    e.input.chars().filter(|c| *c != '\n' && *c != '\r').collect::<String>().into_bytes()
                };
                self.type_bytes(cx, bytes);
            }
            _ => {}
        }
    }
}
