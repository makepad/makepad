use {
    crate::{
        decoration::{Decoration, DecorationType},
        diff::{DiffRowKind, GutterMode},
        draw_selection::DrawSelection,
        history::NewGroup,
        layout::{BlockElement, WrappedElement},
        makepad_widgets_core::*,
        selection::Affinity,
        session::{CodeSession, SelectionMode},
        settings::Settings,
        str::StrExt,
        text::Position,
        token::TokenKind,
        Line, Selection, Token,
    },
    std::fmt::Write,
    std::ops::Range,
    std::{mem, slice::Iter},
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.TokenColorsBase = #(TokenColors::script_component(vm))
    mod.widgets.TokenColors = set_type_default() do mod.widgets.TokenColorsBase {
        whitespace: #6E6E6E
        delimiter: theme.color_syntax_punctuation
        delimiter_highlight: theme.color_text
        error_decoration: #f00
        warning_decoration: #0f0

        // The theme's syntax colours, set for its ground: a light theme's are dark enough to read
        // on white, a dark theme's light enough on its editor.
        unknown: theme.color_syntax_ident
        branch_keyword: theme.color_syntax_keyword_branch
        constant: theme.color_syntax_constant
        identifier: theme.color_syntax_ident
        macro_identifier: theme.color_syntax_macro
        attribute: theme.color_syntax_attribute
        loop_keyword: theme.color_syntax_keyword_loop
        number: theme.color_syntax_literal
        other_keyword: theme.color_syntax_keyword
        punctuator: theme.color_syntax_punctuation
        string: theme.color_syntax_string
        function: theme.color_syntax_fn
        typename: theme.color_syntax_type
        comment: theme.color_syntax_comment
    }

    set_type_default() do #(DrawIndentGuide::script_shader(vm)) {
        ..mod.draw.DrawQuad
        pixel: fn() {
            let thickness = 0.8 + self.draw_pass.dpi_dilate * 0.5
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            sdf.move_to(1., -1.)
            sdf.line_to(1., self.rect_size.y + 1.)
            return sdf.stroke(self.color, thickness)
        }
    }

    set_type_default() do #(DrawDecoration::script_shader(vm)) {
        ..mod.draw.DrawQuad
        pixel: fn() {
            let transformed_pos = vec2(self.pos.x, self.pos.y + 0.03 * sin(self.pos.x * self.rect_size.x))
            let cx = Sdf2d.viewport(transformed_pos * self.rect_size)
            cx.move_to(0.0, self.rect_size.y - 1.0)
            cx.line_to(self.rect_size.x, self.rect_size.y - 1.0)
            return cx.stroke(self.color, 0.8)
        }
    }

    set_type_default() do #(DrawCodeText::script_shader(vm)) {
        ..mod.draw.DrawText
    }

    mod.widgets.CodeEditorBase = #(CodeEditor::script_component(vm))

    mod.widgets.CodeEditor = set_type_default() do mod.widgets.CodeEditorBase {
        height: Fill
        width: Fill
        margin: 0
        pad_left_top: vec2(10.0, 10.0)
        pad_right: 0.0
        scroll_bars: mod.widgets.ScrollBars {}
        draw_bg +: { color: theme.color_bg_container }
        draw_gutter +: {
            text_style: theme.font_code
            color: theme.color_label_outer
        }
        draw_text +: {
            text_style: theme.font_code
            get_brightness: fn() {
                return 1.1
            }

            blend_color: fn(incol: vec4) -> vec4 {
                if self.outline < 0.5 {
                    return incol
                }
                if self.pos.y < 0.12 {
                    return vec4(1.0, 1.0, 1.0, incol.a)
                }
                return incol
            }
        }
        draw_indent_guide +: {
            color: theme.color_u_2
        }
        draw_folded +: {
            color: theme.color_u_2
        }
        draw_diff_added +: {color: theme.color_success}
        draw_diff_removed +: {color: theme.color_error}
        draw_diff_changed +: {color: theme.color_warning}
        // Find: every match a soft wash, the current one a strong one.
        draw_find_match +: {color: theme.color_focus}
        draw_find_current +: {color: theme.color_focus}
        // Lines a host lights for a moment (an outside edit), under the text.
        draw_line_wash +: {color: theme.color_warning}
        // Spans a host washes, each in the colour it gives.
        draw_span_wash +: {}
        draw_decoration +: {
        }
        draw_selection +: {
            content_opacity: instance(1.0)
        pixel: fn() {
            let sdf = Sdf2d.viewport(self.rect_pos + self.pos * self.rect_size)
            sdf.box(
                self.rect_pos.x,
                self.rect_pos.y,
                self.rect_size.x,
                self.rect_size.y,
                self.border_radius
            )
            if self.prev_w > 0.0 {
                sdf.box(
                    self.prev_x,
                    self.rect_pos.y - self.rect_size.y,
                    self.prev_w,
                    self.rect_size.y,
                    self.border_radius
                )
                sdf.gloop(self.gloopiness)
            }
            if self.next_w > 0.0 {
                sdf.box(
                    self.next_x,
                    self.rect_pos.y + self.rect_size.y,
                    self.next_w,
                    self.rect_size.y,
                    self.border_radius
                )
                sdf.gloop(self.gloopiness)
            }
            return sdf.fill(self.color.mix(self.color_focus, self.focus)) * self.content_opacity
        }
        }

        draw_cursor +: {
            content_opacity: instance(1.0)
            focus: instance(0.0)
            blink: instance(1.0)
            pixel: fn() {
                let color = theme.color_u_hidden.mix(self.color.mix(theme.color_u_hidden, self.blink), self.focus)
                return vec4(color.rgb * color.a, color.a) * self.content_opacity
            }
            color: theme.color_white
        }

        draw_cursor_bg +: {
            content_opacity: instance(1.0)
            focus: instance(0.0)
            pixel: fn() {
                let color = theme.color_u_hidden.mix(theme.color_u_1, self.focus)
                return vec4(color.rgb * color.a, color.a) * self.content_opacity
            }
        }

        animator: Animator {
            blink: {
                default: @off
                off: AnimatorState {
                    from: {all: Forward {duration: 0.05}}
                    apply: {
                        draw_cursor: {blink: 0.0}
                    }
                }
                on: AnimatorState {
                    from: {all: Forward {duration: 0.05}}
                    apply: {
                        draw_cursor: {blink: 1.0}
                    }
                }
            }
            focus: {
                default: @off
                off: AnimatorState {
                    from: {all: Forward {duration: 0.05}}
                    apply: {
                        draw_cursor: {focus: 0.0}
                        draw_cursor_bg: {focus: 0.0}
                        draw_selection: {focus: 0.0}
                    }
                }
                on: AnimatorState {
                    from: {all: Forward {duration: 0.05}}
                    apply: {
                        draw_cursor: {focus: 1.0}
                        draw_cursor_bg: {focus: 1.0}
                        draw_selection: {focus: 1.0}
                    }
                }
            }
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawCodeText {
    #[deref]
    draw_super: DrawText,
    #[live]
    outline: f32,
}

/// A line drawn smaller than this (in logical pixels, a folded line) is
/// too small to read: it draws as one bar the length of its text instead
/// of glyph by glyph.
const LEGIBLE_LINE_HEIGHT: f64 = 4.0;

#[derive(Script, ScriptHook, Animator)]
pub struct CodeEditor {
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[live]
    scroll_bars: ScrollBars,
    #[live]
    draw_gutter: DrawText,
    #[live]
    draw_text: DrawCodeText,
    #[live]
    token_colors: TokenColors,
    #[live]
    draw_indent_guide: DrawIndentGuide,
    /// A folded line too small to read: one bar.
    #[live]
    draw_folded: DrawColor,
    #[live]
    draw_decoration: DrawDecoration,
    #[live]
    draw_diff_added: DrawColor,
    #[live]
    draw_diff_removed: DrawColor,
    #[live]
    draw_diff_changed: DrawColor,
    #[live]
    draw_find_match: DrawColor,
    #[live]
    draw_find_current: DrawColor,
    #[live]
    draw_line_wash: DrawColor,
    /// Lines washed in `draw_line_wash`'s colour, each (0-based line range,
    /// opacity 0..1); a host fades them by lowering the opacity and redrawing.
    #[rust]
    pub line_washes: Vec<(Range<usize>, f32)>,
    /// Lines outlined in `draw_line_wash`'s colour, each a 0-based line range boxed as one: a
    /// host marking lines without filling them (a wash fills).
    #[rust]
    pub line_outlines: Vec<Range<usize>>,
    #[live]
    draw_span_wash: DrawColor,
    /// Spans washed under the text, each (start, end, colour) within one line, sorted by start: a
    /// host colouring parts of lines by what it knows of them.
    #[rust]
    pub span_washes: Vec<(Position, Position, Vec4f)>,
    /// Lines whose text draws at `line_dim_opacity` of its colour: 0-based line ranges, ascending
    /// and apart. A host fading what matters less (code that did not run, say).
    #[rust]
    pub line_dims: Vec<Range<usize>>,
    #[live(0.4)]
    line_dim_opacity: f32,
    /// Text inlays (`InlineInlay::Text`) draw in this colour when set, otherwise in the identifier colour.
    #[rust]
    pub inlay_color: Option<Vec4f>,
    /// Lines whose text inlays draw lifted toward the identifier colour: (0-based line, amount
    /// 0..1), ascending by line. A host flashing a value that just changed, then fading it.
    #[rust]
    pub inlay_lifts: Vec<(usize, f32)>,
    /// A line to scroll to the middle of the view (caret untouched).
    #[rust]
    center_line: Option<usize>,
    /// A line to scroll to a height in the view: its top that far below the
    /// view's top (caret untouched).
    #[rust]
    place_line: Option<(usize, f64)>,
    /// Find matches, sorted, each within one line; drawn behind the text.
    #[rust]
    pub find_matches: Vec<(Position, Position)>,
    /// The match navigation is on, drawn stronger than the rest.
    #[rust]
    pub find_current: Option<usize>,
    #[rust]
    document_read_only: bool,
    #[live]
    draw_selection: DrawSelection,
    #[live]
    draw_cursor: DrawColor,
    #[live]
    draw_cursor_bg: DrawColor,
    #[live]
    draw_bg: DrawColor,
    #[rust(KeepCursorInView::Off)]
    pub keep_cursor_in_view: KeepCursorInView,
    #[rust]
    last_cursor_screen_pos: Option<Vec2d>,
    #[live]
    pad_left_top: Vec2d,
    /// Space kept clear to the right of the text, e.g. for an overlaid scroll bar.
    #[live]
    pad_right: f64,
    #[rust]
    cell_size: Vec2d,
    #[rust]
    cell_offset_y: f64,
    #[rust(1.0)]
    base_font_scale: f32,
    #[rust]
    ascent: f64,
    #[rust]
    descent: f64,
    #[rust(1.0)]
    content_opacity: f32,
    #[rust]
    caret_policy: CaretPolicy,
    #[rust]
    retired_blink_timer: Timer,
    #[rust]
    gutter_rect: Rect,
    #[rust]
    gutter_chars: usize,
    #[rust]
    viewport_rect: Rect,
    #[rust]
    unscrolled_rect: Rect,
    /// Where the editor's area was when it was last drawn. A host laid out after a sibling that
    /// fills (a side panel right of a canvas) is drawn first where it does not end up and moved
    /// after; events then see the area where it is, and what was kept from drawing
    /// (`viewport_rect`, `unscrolled_rect`, `gutter_rect`) is moved by the difference, or a press
    /// lands in the wrong column.
    #[rust]
    drawn_origin: Option<DVec2>,
    #[rust]
    line_start: usize,
    #[rust]
    line_end: usize,
    #[rust(1.0)]
    pub height_scale: f64,
    #[live(true)]
    word_wrap: bool,
    #[live(false)]
    read_only: bool,
    #[live(true)]
    show_gutter: bool,
    #[live(2usize)]
    gutter_pad: usize,
    #[live(true)]
    empty_page_at_end: bool,

    #[live(0.5)]
    blink_speed: f64,

    #[apply_default]
    animator: Animator,

    #[rust]
    blink_timer: Timer,

    /// When true, force selection to use "focus" color even without key focus.
    /// Used for cross-child selection where PortalList has key focus but we still
    /// want to show focused selection colors in child editors.
    #[rust(false)]
    external_selection_focus: bool,

    /// A host drives the caret and selection itself and no input reaches the
    /// editor: they are drawn as if it had the keys.
    #[rust(false)]
    driven: bool,
}

/// Editor-local logical pixels; ascent/descent are positive distances from baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CodeMetrics {
    pub line_advance: f64,
    pub column_advance: f64,
    pub gutter_width: f64,
    pub ascent: f64,
    pub descent: f64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CaretPolicy {
    #[default]
    Blink,
    Steady,
}

/// The nearest insertion position and the grapheme actually under the pointer.
/// The token range is document-global and clipped to the view's byte range.
#[derive(Clone, Debug, PartialEq)]
pub struct TextHit {
    pub position: Position,
    pub affinity: Affinity,
    pub grapheme_range: Range<Position>,
    pub token_range: Range<Position>,
    pub token_kind: TokenKind,
    pub rect: Rect,
}

pub enum KeepCursorInView {
    Once,
    Always(Vec2d, NextFrame),
    LockStart,
    Locked(Vec2d),
    LockedCenter(Vec2d, Position, Affinity),
    FontResize(Vec2d),
    JumpToPosition,
    /// Scroll so the cursor's line sits in the middle of the view.
    CenterOnPosition,
    Off,
}

impl KeepCursorInView {
    fn is_once(&self) -> bool {
        match self {
            Self::Once => true,
            _ => false,
        }
    }
    fn is_locked(&self) -> bool {
        match self {
            Self::LockStart | Self::Locked(_) | Self::LockedCenter(_, _, _) => true,
            _ => false,
        }
    }
}

impl CodeEditor {
    /// Set the base glyph/layout scale. Non-finite or non-positive values are ignored.
    /// Request a redraw after changing this; font metrics are exact after drawing.
    pub fn set_font_scale(&mut self, scale: f32) {
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let ratio = scale as f64 / self.base_font_scale as f64;
        self.cell_size *= ratio;
        self.cell_offset_y *= ratio;
        self.ascent *= ratio;
        self.descent *= ratio;
        self.base_font_scale = scale;
        self.reset_draw_font_scale();
    }

    fn reset_draw_font_scale(&mut self) {
        self.draw_text.font_scale = self.base_font_scale;
        self.draw_gutter.font_scale = self.base_font_scale;
    }

    pub fn metrics(&self, session: &CodeSession) -> CodeMetrics {
        CodeMetrics {
            line_advance: self.cell_size.y,
            column_advance: self.cell_size.x,
            gutter_width: if self.show_gutter {
                (self.gutter_columns(session) + self.gutter_pad) as f64 * self.cell_size.x
            } else {
                0.0
            },
            ascent: self.ascent,
            descent: self.descent,
        }
    }

    /// Fade content while leaving the host/editor background unchanged.
    pub fn set_content_opacity(&mut self, opacity: f32) {
        if opacity.is_finite() {
            self.content_opacity = opacity.clamp(0.0, 1.0);
        }
    }

    fn is_read_only(&self) -> bool { self.read_only || self.document_read_only }

    /// Follows the document's read-only state: the key focus takes text only while it can be edited.
    fn sync_document_read_only(&mut self, cx: &mut Cx, read_only: bool) {
        if read_only != self.document_read_only {
            self.document_read_only = read_only;
            cx.set_key_focus_takes_text(self.scroll_bars.area(), !self.is_read_only());
        }
    }

    pub fn set_read_only(&mut self, cx: &mut Cx, read_only: bool) {
        self.read_only = read_only;
        cx.set_key_focus_takes_text(self.scroll_bars.area(), !self.is_read_only());
        if read_only {
            self.stop_input_timers(cx);
            cx.hide_text_ime();
        } else if cx.has_key_focus(self.area()) {
            self.reset_cursor_blinker(cx);
        }
        self.redraw(cx);
    }

    /// Steady never schedules blink work. An already queued timeout is cancelled
    /// on the next draw/event (the first opportunity to access Cx).
    pub fn set_caret_policy(&mut self, policy: CaretPolicy) {
        self.caret_policy = policy;
        if policy == CaretPolicy::Steady && self.blink_timer.0 != 0 {
            self.retired_blink_timer = mem::take(&mut self.blink_timer);
        }
    }

    fn stop_blink_timers(&mut self, cx: &mut Cx) {
        cx.stop_timer(mem::take(&mut self.blink_timer));
        cx.stop_timer(mem::take(&mut self.retired_blink_timer));
    }

    fn stop_input_timers(&mut self, cx: &mut Cx) {
        self.stop_blink_timers(cx);
        if matches!(self.keep_cursor_in_view, KeepCursorInView::Always(..)) {
            self.keep_cursor_in_view = KeepCursorInView::Off;
        }
    }

    /// Glyph advance cell in coordinates relative to the editor's outer rectangle.
    /// Returns None outside the range, at invalid UTF-8/grapheme boundaries, or
    /// before the first measured draw. EOL has a one-column insertion cell.
    pub fn position_rect(&self, session: &CodeSession, position: Position) -> Option<Rect> {
        if self.cell_size.x <= 0.0 || self.cell_size.y <= 0.0 {
            return None;
        }
        let layout = session.layout();
        let text = layout.as_text().as_lines().get(position.line_index)?;
        if !text.is_char_boundary(position.byte_index) {
            return None;
        }
        if !layout.view_line_range().contains(&position.line_index) {
            return None;
        }
        let range = layout.line_byte_range(position.line_index);
        if position.byte_index < range.start
            || position.byte_index > range.end
            || (position.byte_index == range.end && range.end < text.len())
        {
            return None;
        }
        let mut byte = 0;
        let mut grapheme = None;
        for g in text.graphemes() {
            if byte == position.byte_index {
                grapheme = Some(g);
                break;
            }
            byte += g.len();
        }
        if byte != position.byte_index {
            return None;
        }
        let line = layout.line(position.line_index);
        let (row, column) = line.logical_to_grid_position(position.byte_index, Affinity::After);
        let columns = grapheme.map_or(1, |g| g.column_count_at(column, line.tab_column_count));
        Some(self.grid_rect(line, row, column, columns))
    }

    fn grid_rect(&self, line: Line<'_>, row: usize, column: usize, columns: usize) -> Rect {
        let (x, y) = line.grid_to_normalized_position(row, column);
        let (end_x, _) = line.grid_to_normalized_position(row, column + columns);
        Rect {
            pos: dvec2(x, line.y() + y) * self.cell_size + self.viewport_rect.pos
                - self.unscrolled_rect.pos,
            size: dvec2(
                (end_x - x) * self.cell_size.x,
                line.scale() * self.cell_size.y,
            ),
        }
    }

    /// Exact text-only picking in the same local coordinates as position_rect.
    /// Gutter, padding, clipped text and empty cells have no source hit.
    pub fn hit_test(&self, session: &CodeSession, local: DVec2) -> Option<TextHit> {
        if !local.x.is_finite()
            || !local.y.is_finite()
            || self.cell_size.x <= 0.0
            || self.cell_size.y <= 0.0
        {
            return None;
        }
        let absolute = local + self.unscrolled_rect.pos;
        let visible = Rect {
            pos: self.unscrolled_rect.pos
                + self.pad_left_top
                + dvec2(self.metrics(session).gutter_width, 0.0),
            size: self.viewport_rect.size,
        };
        if !visible.contains(absolute) {
            return None;
        }
        let normalized_y = (absolute.y - self.viewport_rect.pos.y) / self.cell_size.y;
        let layout = session.layout();
        if normalized_y < 0.0 || normalized_y >= layout.height() {
            return None;
        }
        let index = layout.find_first_line_ending_after_y(normalized_y);
        let bytes = layout.line_byte_range(index);
        let line = layout.line(index);
        let (mut byte, mut row, mut column) = (0, 0, 0);
        for element in line.wrapped_elements() {
            match element {
                WrappedElement::Text {
                    is_inlay: false,
                    text,
                } => {
                    for grapheme in text.graphemes() {
                        let start = byte;
                        let columns = grapheme.column_count_at(column, line.tab_column_count);
                        let rect = self.grid_rect(line, row, column, columns);
                        byte += grapheme.len();
                        column += columns;
                        if start < bytes.start || byte > bytes.end {
                            continue;
                        }
                        if local.x < rect.pos.x
                            || local.x >= rect.pos.x + rect.size.x
                            || local.y < rect.pos.y
                            || local.y >= rect.pos.y + rect.size.y
                        {
                            continue;
                        }
                        let position = Position {
                            line_index: index,
                            byte_index: start,
                        };
                        let end = Position {
                            line_index: index,
                            byte_index: byte,
                        };
                        let (mut token_start, mut token_end, mut token_kind) =
                            (start, byte, TokenKind::Unknown);
                        let mut offset = 0;
                        for token in &layout.document_layout.tokens[index] {
                            if (offset..offset + token.len).contains(&start) {
                                token_start = offset.max(bytes.start);
                                token_end = (offset + token.len).min(bytes.end);
                                token_kind = token.kind;
                                break;
                            }
                            offset += token.len;
                        }
                        let after_midpoint = local.x >= rect.pos.x + rect.size.x * 0.5;
                        return Some(TextHit {
                            position: if after_midpoint { end } else { position },
                            affinity: if after_midpoint {
                                Affinity::Before
                            } else {
                                Affinity::After
                            },
                            grapheme_range: position..end,
                            token_range: Position {
                                line_index: index,
                                byte_index: token_start,
                            }..Position {
                                line_index: index,
                                byte_index: token_end,
                            },
                            token_kind,
                            rect,
                        });
                    }
                }
                WrappedElement::Text {
                    is_inlay: true,
                    text,
                } => column += text.column_count_at(column, line.tab_column_count),
                WrappedElement::Widget(widget) => column += widget.column_count,
                WrappedElement::Wrap => {
                    row += 1;
                    column = line.wrap_indent_column_count();
                }
            }
        }
        None
    }

    /// The current IME anchor in editor-local layout coordinates. A canvas
    /// host can map this to its screen area after drawing the editor.
    pub fn ime_anchor(&self, cx: &Cx) -> (Area, Vec2d) {
        let area = self.scroll_bars.area();
        let pos = self.viewport_rect.pos - area.clipped_rect(cx).pos
            + self.last_cursor_screen_pos.unwrap_or_default() + dvec2(0.0, self.cell_size.y);
        (area, pos)
    }

    pub fn redraw(&mut self, cx: &mut Cx) {
        self.scroll_bars.redraw(cx);
    }

    pub fn set_visible(&mut self, _cx: &mut Cx, _visible: bool) {}

    pub fn visible(&self) -> bool {
        true
    }

    pub fn area(&self) -> Area {
        self.scroll_bars.area()
    }

    pub fn viewport_rect(&self) -> Rect {
        self.viewport_rect
    }

    pub fn walk(&self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    pub fn find_widgets_from_point(
        &self,
        _cx: &Cx,
        _point: DVec2,
        _found: &mut dyn FnMut(&WidgetRef),
    ) {
    }

    pub fn draw_empty_editor(&mut self, cx: &mut Cx2d, walk: Walk) {
        self.scroll_bars.begin(cx, walk, Layout::default());
        self.draw_bg.draw_abs(cx, cx.turtle().rect_unscrolled());
        self.scroll_bars.end(cx);
    }

    pub fn draw_walk_editor(&mut self, cx: &mut Cx2d, session: &mut CodeSession, walk: Walk) {
        self.sync_document_read_only(cx, session.document().is_read_only());
        // This needs to be called first to ensure the session is up to date.
        session.handle_changes();
        // A fold animation steps before this frame is laid out, so what is
        // drawn and what `position_rect` reports after the draw agree (a
        // host drawing over the text, block widgets, stays in place).
        let folds_moving = session.update_folds();

        self.reset_draw_font_scale();
        if self.is_read_only() || self.caret_policy == CaretPolicy::Steady {
            self.stop_blink_timers(cx);
            if self.is_read_only() { self.stop_input_timers(cx); }
            self.animator_cut(cx, ids!(blink.off));
        }
        let text = self
            .draw_text
            .layout(cx, 0.0, 0.0, None, false, Align::default(), "!");
        let (width_in_lpxs, height_in_lpxs) = if let Some(first_glyph) = text
            .rows
            .first()
            .and_then(|first_row| first_row.glyphs.first())
        {
            (
                first_glyph.advance_in_lpxs(),
                first_glyph.ascender_in_lpxs() - first_glyph.descender_in_lpxs(),
            )
        } else {
            // On wasm the code font can still be loading on the first draw.
            // Fall back to a reasonable monospace cell size instead of aborting.
            let font_size = self.draw_text.text_style.font_size.max(1.0);
            (font_size * 0.6, font_size)
        };
        let (ascent, descent) = text.rows.first().and_then(|row| row.glyphs.first())
            .map(|glyph| (glyph.ascender_in_lpxs(), -glyph.descender_in_lpxs()))
            .unwrap_or((height_in_lpxs * 0.8, height_in_lpxs * 0.2));
        self.ascent = (ascent * self.base_font_scale) as f64;
        self.descent = (descent * self.base_font_scale) as f64;
        let width_in_lpxs = width_in_lpxs * self.base_font_scale;
        let height_in_lpxs = height_in_lpxs * self.base_font_scale;
        let line_spacing_in_lpxs = height_in_lpxs * self.draw_text.text_style.line_spacing;
        self.cell_size = dvec2(width_in_lpxs as f64, line_spacing_in_lpxs as f64);
        self.cell_offset_y = ((line_spacing_in_lpxs - height_in_lpxs) / 2.0) as f64;

        let last_added_selection =
            session.selections()[session.last_added_selection_index().unwrap()];
        let (cursor_x, cursor_y) = session.layout().logical_to_normalized_position(
            last_added_selection.cursor.position,
            last_added_selection.cursor.affinity,
        );
        let cursor_pos = dvec2(cursor_x, cursor_y) * self.cell_size;
        self.last_cursor_screen_pos = Some(cursor_pos - self.scroll_bars.get_scroll_pos());
        match self.keep_cursor_in_view {
            KeepCursorInView::Once | KeepCursorInView::Always(_, _) => {
                // make a cursor bounding box
                let pad_above = dvec2(self.cell_size.x * 8.0, self.cell_size.y);
                let pad_below = dvec2(self.cell_size.x * 8.0, self.cell_size.y * 2.0);
                let rect = Rect {
                    pos: cursor_pos - pad_above,
                    size: pad_above + pad_below,
                };
                // only scroll into
                self.scroll_bars.scroll_into_view(cx, rect);
                if self.keep_cursor_in_view.is_once() {
                    self.keep_cursor_in_view = KeepCursorInView::Off
                }
            }
            KeepCursorInView::LockStart => {
                // lets get the on screen position
                let screen_pos = cursor_pos - self.scroll_bars.get_scroll_pos();
                let rect = Rect {
                    pos: dvec2(0.0, 0.0),
                    size: self.viewport_rect.size,
                };
                if rect.contains(screen_pos) {
                    self.keep_cursor_in_view = KeepCursorInView::Locked(screen_pos);
                } else {
                    let center = rect.size * 0.5 + self.unscrolled_rect.pos;
                    let ((pos, aff), _) = self.pick(session, center);
                    let (cursor_x, cursor_y) =
                        session.layout().logical_to_normalized_position(pos, aff);
                    let screen_pos = dvec2(cursor_x, cursor_y) * self.cell_size
                        - self.scroll_bars.get_scroll_pos();
                    self.keep_cursor_in_view = KeepCursorInView::LockedCenter(screen_pos, pos, aff);
                }
            }
            KeepCursorInView::Locked(pos) => {
                // ok so we want to keep cursor pos at the same screen position
                let new_pos = cursor_pos - self.scroll_bars.get_scroll_pos();
                let delta = pos - new_pos;
                let new_pos = self.scroll_bars.get_scroll_pos() - dvec2(0.0, delta.y);
                self.scroll_bars.set_scroll_pos_no_clip(cx, new_pos);
                //self.keep_cursor_in_view = KeepCursorInView::Locked(cursor_pos);
            }
            KeepCursorInView::LockedCenter(screen_pos, pos, aff) => {
                let (cursor_x, cursor_y) =
                    session.layout().logical_to_normalized_position(pos, aff);
                let new_pos =
                    dvec2(cursor_x, cursor_y) * self.cell_size - self.scroll_bars.get_scroll_pos();
                let delta = screen_pos - new_pos;
                let new_pos = self.scroll_bars.get_scroll_pos() - dvec2(0.0, delta.y);
                self.scroll_bars.set_scroll_pos_no_clip(cx, new_pos);
                //self.keep_cursor_in_view = KeepCursorInView::Locked(cursor_pos);
            }
            KeepCursorInView::JumpToPosition => {
                // alright so we need to make sure that cursor_pos
                // is in view.
                let padd = dvec2(self.cell_size.x * 10.0, self.cell_size.y * 10.0);
                self.scroll_bars.scroll_into_view(
                    cx,
                    Rect {
                        pos: cursor_pos - padd,
                        size: 2.0 * padd,
                    },
                );
                self.keep_cursor_in_view = KeepCursorInView::Off;
            }
            // Before the first draw the view has no size: centre next frame.
            KeepCursorInView::CenterOnPosition if self.viewport_rect.size.y <= 0.0 => {}
            KeepCursorInView::CenterOnPosition => {
                let view = self.viewport_rect.size;
                let scroll = self.scroll_bars.get_scroll_pos();
                let x = if cursor_pos.x < scroll.x || cursor_pos.x > scroll.x + view.x - self.cell_size.x * 4.0 {
                    (cursor_pos.x - self.cell_size.x * 10.0).max(0.0)
                } else {
                    scroll.x
                };
                let y = (cursor_pos.y + self.cell_size.y * 0.5 - view.y * 0.5).max(0.0);
                // Not clipped to the size laid out last: the lines just
                // unfolded to show it make the text longer than it was.
                self.scroll_bars.set_scroll_pos_no_clip(cx, dvec2(x, y));
                self.keep_cursor_in_view = KeepCursorInView::Off;
            }
            KeepCursorInView::FontResize(last_pos) => {
                let new_pos = cursor_pos - self.scroll_bars.get_scroll_pos();
                let delta = last_pos - new_pos;
                let new_pos = self.scroll_bars.get_scroll_pos() - dvec2(0.0, delta.y);
                self.scroll_bars.set_scroll_pos_no_clip(cx, new_pos);
                self.keep_cursor_in_view = KeepCursorInView::Off
            }
            KeepCursorInView::Off => {}
        }
        if let Some((line, view_y)) = self.place_line {
            if self.viewport_rect.size.y > 0.0 {
                let line = line.min(session.document().as_text().as_lines().len().saturating_sub(1));
                let (_, y) = session.layout().logical_to_normalized_position(
                    Position { line_index: line, byte_index: 0 },
                    Affinity::Before,
                );
                let y = (y * self.cell_size.y - view_y).max(0.0);
                let x = self.scroll_bars.get_scroll_pos().x;
                self.scroll_bars.set_scroll_pos_no_clip(cx, dvec2(x, y));
                self.place_line = None;
            }
        }
        if let Some(line) = self.center_line {
            if self.viewport_rect.size.y > 0.0 {
                let line = line.min(session.document().as_text().as_lines().len().saturating_sub(1));
                let (_, y) = session.layout().logical_to_normalized_position(
                    Position { line_index: line, byte_index: 0 },
                    Affinity::Before,
                );
                let y = (y * self.cell_size.y + self.cell_size.y * 0.5 - self.viewport_rect.size.y * 0.5).max(0.0);
                let x = self.scroll_bars.get_scroll_pos().x;
                self.scroll_bars.set_scroll_pos_no_clip(cx, dvec2(x, y));
                self.center_line = None;
            }
        }
        let size_pending = self.viewport_rect.size.y <= 0.0
            && (self.center_line.is_some() || matches!(self.keep_cursor_in_view, KeepCursorInView::CenterOnPosition));

        self.scroll_bars.begin(cx, walk, Layout::default());
        let turtle_rect = cx.turtle().rect();

        let gutter_width = if self.show_gutter {
            self.gutter_chars = self.gutter_columns(session);
            self.gutter_chars as f64 * self.cell_size.x + self.gutter_pad as f64 * self.cell_size.x
        } else {
            self.gutter_chars = 0;
            0.0
        };
        let text_width = turtle_rect.size.x - gutter_width - self.pad_left_top.x - self.pad_right;
        session.set_wrap_column(self.word_wrap.then(|| (text_width / self.cell_size.x) as usize));

        // A Fit editor is bounded by its turtle's max (Size::Fit max or Walk::max_height),
        // and with neither it's as tall as its text, so every line is in view.
        let height_is_fit = walk.height.is_fit();
        let fit_height = if height_is_fit {
            cx.current_turtle_max_height()
                .unwrap_or(session.layout().height() * self.cell_size.y + self.pad_left_top.y)
        } else {
            turtle_rect.size.y
        };
        self.gutter_rect = Rect {
            pos: turtle_rect.pos,
            size: Vec2d {
                x: gutter_width,
                y: if height_is_fit {
                    fit_height
                } else {
                    turtle_rect.size.y
                },
            },
        };
        self.viewport_rect = Rect {
            pos: Vec2d {
                x: turtle_rect.pos.x + gutter_width,
                y: turtle_rect.pos.y,
            },
            size: Vec2d {
                x: turtle_rect.size.x - gutter_width,
                y: if height_is_fit {
                    fit_height
                } else {
                    turtle_rect.size.y
                },
            },
        };

        //let pad_left_top = dvec2(10., 10.);
        self.gutter_rect.pos += self.pad_left_top;
        self.gutter_rect.size -= self.pad_left_top;
        self.viewport_rect.pos += self.pad_left_top;
        self.viewport_rect.size -= self.pad_left_top;
        self.viewport_rect.size.x -= self.pad_right;

        let scroll_pos = self.scroll_bars.get_scroll_pos();

        self.line_start = session
            .layout()
            .find_first_line_ending_after_y(scroll_pos.y / self.cell_size.y - self.cell_size.y);
        self.line_end = session.layout().find_first_line_starting_after_y(
            (scroll_pos.y + self.viewport_rect.size.y) / self.cell_size.y,
        );
        // A Fit editor can be far taller than what the scroll views around it show, so skip what they clip.
        if height_is_fit {
            let (visible_top, visible_bottom) = cx.turtle_visible_y_range();
            let to_lines = |y: f64| (y - self.viewport_rect.pos.y) / self.cell_size.y;
            self.line_start = self.line_start.max(session.layout().find_first_line_ending_after_y(to_lines(visible_top)));
            self.line_end = self.line_end
                .min(session.layout().find_first_line_starting_after_y(to_lines(visible_bottom)))
                // Scrolled entirely out of view, we draw nothing.
                .max(self.line_start);
        }
        self.unscrolled_rect = cx.turtle().rect_unscrolled();

        let bg_rect = Rect {
            pos: self.unscrolled_rect.pos,
            size: Vec2d {
                x: self.unscrolled_rect.size.x,
                y: if height_is_fit {
                    fit_height
                } else {
                    self.unscrolled_rect.size.y
                },
            },
        };
        self.draw_bg.draw_abs(cx, bg_rect);
        self.draw_diff_backgrounds(cx, session);
        self.draw_line_washes(cx, session);
        self.draw_line_outlines(cx, session);
        self.draw_span_washes(cx, session);
        self.draw_find_layer(cx, session);
        for vars in [&mut self.draw_cursor.draw_vars, &mut self.draw_cursor_bg.draw_vars, &mut self.draw_selection.draw_vars] {
            vars.set_dyn_instance(cx, live_id!(content_opacity), &[self.content_opacity]);
        }
        if self.driven {
            for vars in [&mut self.draw_cursor.draw_vars, &mut self.draw_cursor_bg.draw_vars] {
                vars.set_dyn_instance(cx, live_id!(focus), &[1.0]);
            }
            self.draw_cursor.draw_vars.set_dyn_instance(cx, live_id!(blink), &[0.0]);
        }
        if self.document_read_only {
            // Diff documents allow a steady navigation caret, including deletions.
            self.draw_cursor.draw_vars.set_dyn_instance(cx, live_id!(blink), &[0.0]);
        }
        self.draw_cursor.begin_many_instances(cx);

        if self.show_gutter {
            let color = self.draw_gutter.color;
            self.draw_gutter.color.w *= self.content_opacity;
            self.draw_gutter.begin_many_instances(cx);
            self.draw_gutter(cx, session);
            self.draw_gutter.end_many_instances(cx);
            self.draw_gutter.color = color;
        }
        self.draw_selection_layer(cx, session);
        self.draw_text.begin_many_instances(cx);
        self.draw_text_layer(cx, session);
        self.draw_text.end_many_instances(cx);
        self.reset_draw_font_scale();
        let indent_color = self.draw_indent_guide.color;
        self.draw_indent_guide.color.w *= self.content_opacity;
        self.draw_indent_guide_layer(cx, session);
        self.draw_indent_guide.color = indent_color;
        self.draw_decoration_layer(cx, session);
        // Get the last added selection.
        // Get the normalized cursor position. To go from normalized to screen position, multiply by
        // the cell size, then shift by the viewport origin.

        cx.turtle_mut().set_used(
            session.layout().width() * self.cell_size.x + self.pad_left_top.x + self.pad_right,
            self.height_scale * session.layout().height() * self.cell_size.y
                + if height_is_fit || !self.empty_page_at_end {
                    0.0
                } else {
                    self.viewport_rect.size.y
                }
                + self.pad_left_top.y * self.height_scale,
        );

        self.draw_cursor.end_many_instances(cx);

        self.scroll_bars.end(cx);
        self.drawn_origin = Some(self.scroll_bars.area().rect(cx).pos);

        if !self.is_read_only() && cx.has_key_focus(self.scroll_bars.area()) {
            let area_rect = self.scroll_bars.area().clipped_rect(cx);
            let ime_pos = self
                .last_cursor_screen_pos
                .map(|pos| {
                    self.viewport_rect.pos - area_rect.pos + pos + dvec2(0.0, self.cell_size.y)
                })
                .unwrap_or_else(|| {
                    self.viewport_rect.pos - area_rect.pos + dvec2(0.0, self.cell_size.y)
                });
            cx.show_text_ime(self.scroll_bars.area(), ime_pos);
        }

        if folds_moving || size_pending {
            cx.redraw_area_in_draw(self.scroll_bars.area());
        } else if self.keep_cursor_in_view.is_locked() {
            self.keep_cursor_in_view = KeepCursorInView::Off;
        }
    }

    pub fn set_key_focus(&mut self, cx: &mut Cx) {
        cx.set_key_focus(self.scroll_bars.area());
    }

    pub fn set_cursor_and_scroll(&mut self, cx: &mut Cx, pos: Position, session: &mut CodeSession) {
        session.set_selection(
            session.clamp_position(pos),
            Affinity::Before,
            SelectionMode::Simple,
            NewGroup::Yes,
        );
        self.keep_cursor_in_view = KeepCursorInView::JumpToPosition;
        self.redraw(cx);
    }

    /// Put the cursor at `pos` and scroll its line to the middle of the view.
    pub fn set_cursor_and_center(&mut self, cx: &mut Cx, pos: Position, session: &mut CodeSession) {
        session.set_selection(
            session.clamp_position(pos),
            Affinity::Before,
            SelectionMode::Simple,
            NewGroup::Yes,
        );
        self.keep_cursor_in_view = KeepCursorInView::CenterOnPosition;
        self.redraw(cx);
    }

    /// Scroll `line` (0-based) to the middle of the view, leaving the caret.
    pub fn center_line(&mut self, cx: &mut Cx, line: usize) {
        self.center_line = Some(line);
        self.redraw(cx);
    }

    /// Scroll `line` (0-based) so its top is `view_y` below the view's top,
    /// leaving the caret: a host keeping a line where another view showed it.
    pub fn place_line(&mut self, cx: &mut Cx, line: usize, view_y: f64) {
        self.place_line = Some((line, view_y));
        self.redraw(cx);
    }

    /// How far below the view's top `line`'s top is, as last scrolled
    /// (negative above the view). None before the first draw.
    pub fn line_view_y(&self, session: &CodeSession, line: usize) -> Option<f64> {
        if self.viewport_rect.size.y <= 0.0 {
            return None;
        }
        let line = line.min(session.document().as_text().as_lines().len().saturating_sub(1));
        let (_, y) = session.layout().logical_to_normalized_position(
            Position { line_index: line, byte_index: 0 },
            Affinity::Before,
        );
        Some(y * self.cell_size.y - self.scroll_bars.get_scroll_pos().y)
    }

    /// Whether `line` (0-based) lies wholly inside the view as last scrolled; false before the
    /// first draw. `visible_lines` is what was drawn, which reaches past the view's edges.
    pub fn shows_line(&self, session: &CodeSession, line: usize) -> bool {
        self.line_view_y(session, line)
            .is_some_and(|y| y >= 0.0 && y + self.cell_size.y <= self.viewport_rect.size.y)
    }

    /// The lines drawn last frame (0-based, half-open); empty before the
    /// first draw.
    pub fn semantics(&self, cx: &Cx, session: &CodeSession, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::TextArea;
        node.states = a11y_tree::States::FOCUSABLE | a11y_tree::States::MULTILINE;
        node.states
            .set(a11y_tree::States::READ_ONLY, self.is_read_only());
        node.states
            .set(a11y_tree::States::EDITABLE, !self.is_read_only());
        node.actions = a11y_tree::Actions::FOCUS;
        let text = node.text.get_or_insert_with(Default::default);
        let doc = session.document();
        let document_text = doc.as_text();
        let lines = document_text.as_lines();
        let content = document_text.to_string();
        makepad_platform::a11y::set_string(&mut text.content, &content);
        let offset = |pos: Position| {
            lines
                .iter()
                .take(pos.line_index)
                .map(|line| line.len() + 1)
                .sum::<usize>()
                + pos.byte_index
        };
        if let Some(selection) = session.selections().first() {
            text.selection = (
                offset(selection.anchor) as u32,
                offset(selection.cursor.position) as u32,
            );
        }
        text.lines.clear();
        text.glyph_x.clear();
        let glyphs = !self.is_read_only() || cx.has_key_focus(self.area());
        let layout = session.layout();
        let mut byte_offset = 0;
        for (index, content) in lines.iter().enumerate() {
            if self.visible_lines().contains(&index) && layout.view_line_range().contains(&index) {
                let line = layout.line(index);
                let bytes = layout.line_byte_range(index);
                let mut last_row = None;
                // One pass over the line gives every char's grid position.
                for (byte, row, col) in line
                    .grid_positions()
                    .skip_while(|&(byte, _, _)| byte < bytes.start)
                    .take_while(|&(byte, _, _)| byte <= bytes.end)
                {
                    let rect = self
                        .grid_rect(line, row, col, 1)
                        .translate(self.unscrolled_rect.pos);
                    if last_row != Some(row) {
                        if last_row.is_some() && glyphs {
                            text.glyph_x.push(rect.pos.x as f32);
                        }
                        text.lines.push(a11y_tree::LineBox {
                            start: (byte_offset + byte) as u32,
                            rect: makepad_platform::a11y::semantic_rect(rect),
                            baseline: (rect.pos.y + rect.size.y) as f32,
                        });
                        last_row = Some(row);
                    }
                    if let Some(last) = text.lines.last_mut() {
                        last.rect.w = (rect.pos.x + rect.size.x) as f32 - last.rect.x;
                    }
                    if glyphs {
                        text.glyph_x.push(rect.pos.x as f32);
                    }
                }
                // The semantic line includes its terminating newline. It has no advance.
                if glyphs && index + 1 < lines.len() {
                    if let Some(x) = text.glyph_x.last().copied() {
                        text.glyph_x.push(x);
                    }
                }
            }
            byte_offset += content.len() + 1;
        }
        // Bound the last visible line's byte range without claiming geometry for
        // the rest of the document. The mirror falls back to empty bounds there.
        if let Some(last) = text.lines.last() {
            let end = text.content[last.start as usize..]
                .find('\n')
                .map(|i| last.start as usize + i + 1)
                .unwrap_or(text.content.len());
            if end < text.content.len() {
                text.lines.push(a11y_tree::LineBox {
                    start: end as u32,
                    ..Default::default()
                });
            }
        }
    }

    pub fn visible_lines(&self) -> Range<usize> {
        if self.viewport_rect.size.y <= 0.0 {
            return 0..0;
        }
        self.line_start..self.line_end
    }

    pub fn set_selection_and_scroll(
        &mut self,
        cx: &mut Cx,
        start: Position,
        end: Position,
        session: &mut CodeSession,
    ) {
        session.set_selection(
            session.clamp_position(start),
            Affinity::Before,
            SelectionMode::Simple,
            NewGroup::Yes,
        );
        session.move_to(session.clamp_position(end), Affinity::Before, NewGroup::Yes);
        self.keep_cursor_in_view = KeepCursorInView::JumpToPosition;
        self.redraw(cx);
    }

    /// The text size of code and gutter, in the editor's own pixels (before
    /// the base font scale). Request a redraw after changing it.
    pub fn set_font_size(&mut self, size: f32) {
        if size.is_finite() && size > 0.0 {
            self.draw_text.text_style.font_size = size;
            self.draw_gutter.text_style.font_size = size;
        }
    }

    pub fn reset_font_size(&mut self) {
        self.draw_gutter.text_style.font_size = 9.0;
        self.draw_text.text_style.font_size = 9.0;
        if let Some(pos) = self.last_cursor_screen_pos {
            self.keep_cursor_in_view = KeepCursorInView::FontResize(pos);
        }
    }

    pub fn decrease_font_size(&mut self) {
        if self.draw_text.text_style.font_size > 3.0 {
            self.draw_text.text_style.font_size -= 1.0;
            self.draw_gutter.text_style.font_size = self.draw_text.text_style.font_size;
            if let Some(pos) = self.last_cursor_screen_pos {
                self.keep_cursor_in_view = KeepCursorInView::FontResize(pos);
            }
        }
    }

    pub fn increase_font_size(&mut self) {
        if self.draw_text.text_style.font_size < 20.0 {
            self.draw_text.text_style.font_size += 1.0;
            self.draw_gutter.text_style.font_size = self.draw_text.text_style.font_size;
            if let Some(pos) = self.last_cursor_screen_pos {
                self.keep_cursor_in_view = KeepCursorInView::FontResize(pos);
            }
        }
    }

    pub fn reset_cursor_blinker(&mut self, cx: &mut Cx) {
        self.stop_blink_timers(cx);
        self.animator_cut(cx, ids!(blink.off));
        if !self.is_read_only() && self.caret_policy == CaretPolicy::Blink {
            self.blink_timer = cx.start_timeout(self.blink_speed);
        }
    }

    /// Set external selection focus. When true, the selection will use "focus" colors
    /// even when this editor doesn't have key focus. Used for cross-child selection
    /// in PortalList where the list has focus but editors should still show
    /// focused selection highlights.
    pub fn set_external_selection_focus(&mut self, cx: &mut Cx, focus: bool) {
        self.set_external_selection_focus_no_redraw(focus);
        self.redraw(cx);
    }

    /// Set external selection focus without triggering a redraw.
    /// Use this when you know a redraw will happen anyway (e.g., during draw cycle).
    /// Scroll the viewport (a host resetting to the top-left after new text).
    /// Where the view is scrolled to.
    pub fn scroll_pos(&self) -> Vec2d {
        self.scroll_bars.get_scroll_pos()
    }

    pub fn set_scroll_pos(&mut self, cx: &mut Cx, pos: Vec2d) {
        self.scroll_bars.stop_motion();
        self.scroll_bars.set_scroll_pos(cx, pos);
        self.scroll_bars.redraw(cx);
    }

    /// Draw the caret (steady) and the selection as if the editor had the
    /// keys, for a host that moves them itself (a presentation following an
    /// edit being typed); nothing is editable by input.
    pub fn set_driven(&mut self, cx: &mut Cx, driven: bool) {
        self.driven = driven;
        self.read_only = !driven;
        self.set_caret_policy(if driven { CaretPolicy::Steady } else { CaretPolicy::Blink });
        self.set_external_selection_focus_no_redraw(driven);
        self.redraw(cx);
    }

    pub fn set_external_selection_focus_no_redraw(&mut self, focus: bool) {
        self.external_selection_focus = focus;
        if focus {
            // Force selection to use focus color
            self.draw_selection.focus = 1.0;
        }
    }

    /// Check if external selection focus is active
    pub fn external_selection_focus(&self) -> bool {
        self.external_selection_focus
    }

    fn is_mutation_event(event: &Event) -> bool {
        match event {
            Event::TextInput(_) | Event::TextRangeReplace(_) | Event::TextCut(_) | Event::Drop(_) => true,
            Event::KeyDown(key) => matches!(key.key_code, KeyCode::ReturnKey | KeyCode::Tab | KeyCode::Backspace | KeyCode::Delete)
                || ((key.modifiers.control || key.modifiers.logo)
                    && matches!(key.key_code, KeyCode::KeyZ | KeyCode::KeyY | KeyCode::KeyX | KeyCode::KeyV)),
            _ => false,
        }
    }

    pub fn handle_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        session: &mut CodeSession,
    ) -> Vec<CodeEditorAction> {
        let mut actions = Vec::new();
        self.sync_document_read_only(cx, session.document().is_read_only());
        // What was kept from drawing follows the editor to where it ended up (`drawn_origin`).
        if let Some(drawn) = self.drawn_origin {
            let now = self.scroll_bars.area().rect(cx).pos;
            let shift = now - drawn;
            if shift.x != 0.0 || shift.y != 0.0 {
                self.viewport_rect.pos += shift;
                self.unscrolled_rect.pos += shift;
                self.gutter_rect.pos += shift;
                self.drawn_origin = Some(now);
            }
        }

        if self.is_read_only() || self.caret_policy == CaretPolicy::Steady {
            self.stop_blink_timers(cx);
            if self.is_read_only() { self.stop_input_timers(cx); }
            self.animator_cut(cx, ids!(blink.off));
        }
        self.animator_handle_event(cx, event);

        session.handle_changes();
        if self.is_read_only() && Self::is_mutation_event(event) { return actions; }

        let mut scroll_actions = Vec::new();
        self.scroll_bars.handle_main_event(cx, event, scope, &mut scroll_actions);

        if !self.is_read_only() && self.caret_policy == CaretPolicy::Blink && self.blink_timer.is_event(event).is_some() {
            if self.animator_in_state(cx, ids!(blink.off)) {
                self.animator_play(cx, ids!(blink.on));
            } else {
                self.animator_play(cx, ids!(blink.off));
            }
            self.blink_timer = cx.start_timeout(self.blink_speed)
        }
        let mut keyboard_moved_cursor = false;
        // With drag scrolling on, a touch drag scrolls instead of selecting text.
        let can_touch_scroll = self.scroll_bars.has_drag_scrolling();
        let hit = event.hits(cx, self.scroll_bars.area());
        // A press that selects text claims its drag, so nothing scrolls under the selection.
        if let Hit::FingerDown(fe) = &hit {
            if !(can_touch_scroll && fe.device.is_touch()) {
                cx.claim_finger_drag(fe.digit_id);
            }
        }
        match hit {
            Hit::KeyFocusLost(_) => {
                self.stop_input_timers(cx);
                cx.hide_text_ime();
                // Don't dim selection if external_selection_focus is active
                // (cross-child selection where PortalList has focus)
                if !self.external_selection_focus {
                    self.animator_play(cx, ids!(focus.off));
                }
            }
            Hit::KeyFocus(_) => {
                cx.set_key_focus_takes_text(self.scroll_bars.area(), !self.is_read_only());
                self.animator_play(cx, ids!(focus.on));
                // Keyboard and assistive-tech focus arrive without pointer input, so the
                // blink timer must start here too (a no-op when read-only or steady).
                if !self.is_read_only() {
                    self.reset_cursor_blinker(cx);
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Escape,
                is_repeat: false,
                ..
            }) => {
                session.fold();
                if !self.keep_cursor_in_view.is_locked() {
                    self.keep_cursor_in_view = KeepCursorInView::LockStart;
                }
                self.redraw(cx);
            }
            Hit::KeyUp(KeyEvent {
                key_code: KeyCode::Escape,
                ..
            }) => {
                session.unfold();
                if !self.keep_cursor_in_view.is_locked() {
                    self.keep_cursor_in_view = KeepCursorInView::LockStart;
                }
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Minus,
                modifiers: KeyModifiers { control, logo, .. },
                ..
            }) => {
                if control || logo {
                    self.decrease_font_size();
                    self.redraw(cx);
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Key0,
                modifiers: KeyModifiers { control, logo, .. },
                ..
            }) => {
                if control || logo {
                    self.reset_font_size();
                    self.redraw(cx);
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Equals,
                modifiers: KeyModifiers { control, logo, .. },
                ..
            }) => {
                if control || logo {
                    self.increase_font_size();
                    self.redraw(cx);
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyW,
                modifiers: KeyModifiers { control, logo, .. },
                ..
            }) => {
                if control || logo {
                    self.word_wrap = !self.word_wrap;
                    self.redraw(cx);
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyA,
                modifiers: KeyModifiers { control, logo, .. },
                ..
            }) => {
                if control || logo {
                    let ((cursor, affinity), _is_in_gutter) = self.pick(session, dvec2(0.0, 0.0));
                    session.set_selection(cursor, affinity, SelectionMode::All, NewGroup::Yes);
                    self.reset_cursor_blinker(cx);
                    self.keep_cursor_in_view = KeepCursorInView::Off;
                    self.redraw(cx);
                }
            }

            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::ArrowLeft,
                modifiers:
                    KeyModifiers {
                        shift,
                        control,
                        logo,
                        ..
                    },
                ..
            }) => {
                if control || logo {
                    session.home(!shift);
                } else {
                    session.move_left(!shift);
                }
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::ArrowRight,
                modifiers:
                    KeyModifiers {
                        shift,
                        control,
                        logo,
                        ..
                    },
                ..
            }) => {
                if control || logo {
                    session.end(!shift);
                } else {
                    session.move_right(!shift);
                }

                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::ArrowUp,
                modifiers: KeyModifiers { shift, .. },
                ..
            }) => {
                session.move_up(!shift);
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::ArrowDown,
                modifiers: KeyModifiers { shift, .. },
                ..
            }) => {
                session.move_down(!shift);
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Home,
                modifiers: KeyModifiers { shift, .. },
                ..
            }) => {
                session.home(!shift);
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::End,
                modifiers: KeyModifiers { shift, .. },
                ..
            }) => {
                session.end(!shift);
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::PageUp,
                modifiers: KeyModifiers { shift, .. },
                ..
            }) => {
                for _ in 0..self.line_end.saturating_sub(self.line_start).saturating_sub(3) {
                    session.move_up(!shift);
                }
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::PageDown,
                modifiers: KeyModifiers { shift, .. },
                ..
            }) => {
                for _ in 0..self.line_end.saturating_sub(self.line_start).saturating_sub(3) {
                    session.move_down(!shift);
                }
                keyboard_moved_cursor = true;
                self.redraw(cx);
            }
            Hit::TextInput(TextInputEvent {
                ref input,
                was_paste: false,
                ..
            }) if input.len() > 0 && !self.is_read_only() => {
                session.insert(input.into());
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::TextInput(TextInputEvent {
                ref input,
                was_paste: true,
                ..
            }) if input.len() > 0 && !self.is_read_only() => {
                session.paste(input.into());
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::ReturnKey,
                ..
            }) if !self.is_read_only() => {
                session.enter();
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Tab,
                modifiers: KeyModifiers { shift: false, .. },
                ..
            }) if !self.is_read_only() => {
                session.indent();
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Tab,
                modifiers: KeyModifiers { shift: true, .. },
                ..
            }) if !self.is_read_only() => {
                session.outdent();
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Delete,
                ..
            }) if !self.is_read_only() => {
                session.delete();
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Backspace,
                ..
            }) if !self.is_read_only() => {
                session.backspace();
                self.redraw(cx);
                keyboard_moved_cursor = true;
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::TextCopy(ce) => {
                *ce.response.borrow_mut() = Some(session.copy());
                keyboard_moved_cursor = true;
            }
            Hit::TextCut(ce) if !self.is_read_only() => {
                *ce.response.borrow_mut() = Some(session.copy());
                session.delete();
                keyboard_moved_cursor = true;
                self.redraw(cx);
                actions.push(CodeEditorAction::TextDidChange);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyZ,
                modifiers:
                    KeyModifiers {
                        control,
                        logo,
                        shift,
                        ..
                    },
                ..
            }) if (control || logo) && !shift && !self.is_read_only() => {
                if session.undo() {
                    cx.redraw_all();
                    actions.push(CodeEditorAction::TextDidChange);
                    keyboard_moved_cursor = true;
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyZ,
                modifiers:
                    KeyModifiers {
                        control,
                        logo,
                        shift,
                        ..
                    },
                ..
            }) if (control || logo) && shift && !self.is_read_only() => {
                if session.redo() {
                    self.redraw(cx);
                    actions.push(CodeEditorAction::TextDidChange);
                    keyboard_moved_cursor = true;
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyY,
                modifiers: KeyModifiers { control: true, shift: false, alt: false, .. },
                ..
            }) if !self.is_read_only() => {
                if session.redo() {
                    self.redraw(cx);
                    actions.push(CodeEditorAction::TextDidChange);
                    keyboard_moved_cursor = true;
                }
            }
            Hit::KeyDown(ke) => actions.push(CodeEditorAction::UnhandledKeyDown(ke)),
            // A touch that can scroll only acts on the text once it's a tap.
            Hit::FingerDown(FingerDownEvent { device: DigitDevice::Touch { .. }, .. })
            | Hit::FingerMove(FingerMoveEvent { device: DigitDevice::Touch { .. }, .. })
                if can_touch_scroll => {}
            Hit::FingerUp(fe) if can_touch_scroll && fe.device.is_touch() => {
                if fe.was_tap() {
                    self.select_at(cx, session, fe.abs, fe.tap_count);
                }
            }
            Hit::FingerDown(FingerDownEvent {
                abs,
                tap_count,
                modifiers:
                    KeyModifiers {
                        alt: false,
                        shift: false,
                        ..
                    },
                ..
            }) => {
                self.select_at(cx, session, abs, tap_count);
                self.keep_cursor_in_view = KeepCursorInView::Always(abs, cx.new_next_frame());
            }
            Hit::FingerDown(FingerDownEvent {
                abs,
                tap_count,
                modifiers:
                    KeyModifiers {
                        alt: true,
                        shift: false,
                        ..
                    },
                ..
            }) => {
                self.animator_play(cx, ids!(focus.on));
                cx.set_key_focus_from_user(self.scroll_bars.area());
                let ((cursor, affinity), is_in_gutter) = self.pick(session, abs);
                session.add_selection(
                    cursor,
                    affinity,
                    if is_in_gutter {
                        SelectionMode::Line
                    } else {
                        match tap_count {
                            1 => SelectionMode::Simple,
                            2 => SelectionMode::Word,
                            3 => SelectionMode::Line,
                            _ => SelectionMode::All,
                        }
                    },
                );
                self.reset_cursor_blinker(cx);
                self.keep_cursor_in_view = KeepCursorInView::Always(abs, cx.new_next_frame());
                self.redraw(cx);
            }
            Hit::FingerUp(_) => {
                self.reset_cursor_blinker(cx);
                self.keep_cursor_in_view = KeepCursorInView::Off;
            }
            Hit::FingerHoverIn(_) | Hit::FingerHoverOver(_) => {
                cx.set_cursor(MouseCursor::Text);
            }
            Hit::FingerDown(FingerDownEvent {
                abs,
                modifiers: KeyModifiers { shift: true, .. },
                ..
            })
            | Hit::FingerMove(FingerMoveEvent { abs, .. }) => {
                self.reset_cursor_blinker(cx);
                if let KeepCursorInView::Always(old_abs, _) = &mut self.keep_cursor_in_view {
                    *old_abs = abs;
                }
                cx.set_cursor(MouseCursor::Text);
                let ((cursor, affinity), _) = self.pick(session, abs);
                session.move_to(cursor, affinity, NewGroup::Yes);
                // alright how are we going to do scrolling
                self.redraw(cx);
            }
            _ => {}
        }
        // After our own hits, so a mouse press that selects has already claimed its drag.
        self.scroll_bars.handle_scroll_event(cx, event, scope, &mut scroll_actions);
        if !scroll_actions.is_empty() {
            self.redraw(cx);
        }
        if keyboard_moved_cursor {
            self.keep_cursor_in_view = KeepCursorInView::Once;
            self.reset_cursor_blinker(cx);
        }
        if let KeepCursorInView::Always(abs, next) = &mut self.keep_cursor_in_view {
            if next.is_event(event).is_some() {
                if self.read_only || self.document_read_only { self.keep_cursor_in_view = KeepCursorInView::Off; return actions; }
                *next = cx.new_next_frame();
                let abs = *abs;
                let ((cursor, affinity), _) = self.pick(session, abs);
                session.move_to(cursor, affinity, NewGroup::Yes);
                self.redraw(cx);
            }
        }
        actions
    }

    /// Puts the cursor at `abs`, or selects the word or line there on a double or triple press.
    fn select_at(&mut self, cx: &mut Cx, session: &CodeSession, abs: Vec2d, tap_count: u32) {
        self.animator_play(cx, ids!(focus.on));
        cx.set_key_focus_from_user(self.scroll_bars.area());
        let ((cursor, affinity), is_in_gutter) = self.pick(session, abs);
        session.set_selection(
            cursor,
            affinity,
            if is_in_gutter {
                SelectionMode::Line
            } else {
                match tap_count {
                    1 => SelectionMode::Simple,
                    2 => SelectionMode::Word,
                    _ => SelectionMode::Line,
                    //_ => SelectionMode::All,
                }
            },
            NewGroup::Yes,
        );
        self.reset_cursor_blinker(cx);
        self.redraw(cx);
    }

    fn gutter_columns(&self, session: &CodeSession) -> usize {
        if session.document().gutter_mode() == GutterMode::Diff {
            if let Some(diff) = session.document().diff_metadata() {
                return diff.gutter_digits() * 2 + 6;
            }
        }
        session.document().as_text().as_lines().len().to_string().len() + 1
    }

    fn draw_diff_rect(&mut self, cx: &mut Cx2d, ty: DecorationType, rect: Rect, opacity: f32) {
        let draw = match ty {
            DecorationType::DiffAdded => &mut self.draw_diff_added,
            DecorationType::DiffRemoved => &mut self.draw_diff_removed,
            DecorationType::DiffChangedGutter => &mut self.draw_diff_changed,
            _ => return,
        };
        let color = draw.color;
        draw.color.w *= opacity * self.content_opacity;
        draw.draw_abs(cx, rect);
        draw.color = color;
    }

    /// Independent of glyph count: empty and wrapped rows have the same full-width tint.
    fn diff_row_rect(&self, session: &CodeSession, line_index: usize) -> Option<Rect> {
        let layout = session.layout();
        let line = layout.line(line_index);
        let left = self.unscrolled_rect.pos.x + self.metrics(session).gutter_width + self.pad_left_top.x;
        let right = self.unscrolled_rect.pos.x + self.unscrolled_rect.size.x;
        let top = (self.viewport_rect.pos.y + line.y() * self.cell_size.y).max(self.unscrolled_rect.pos.y);
        let bottom = (self.viewport_rect.pos.y + (line.y() + line.height()) * self.cell_size.y)
            .min(self.unscrolled_rect.pos.y + self.viewport_rect.size.y + self.pad_left_top.y);
        (right > left && bottom > top).then_some(Rect {
            pos: dvec2(left, top), size: dvec2(right - left, bottom - top),
        })
    }

    fn draw_line_washes(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        if self.line_washes.is_empty() {
            return;
        }
        let line_count = session.document().as_text().as_lines().len();
        let washes = mem::take(&mut self.line_washes);
        let color = self.draw_line_wash.color;
        for (range, opacity) in &washes {
            let start = range.start.max(self.line_start);
            let end = range.end.min(self.line_end).min(line_count);
            self.draw_line_wash.color.w = color.w * opacity.clamp(0.0, 1.0) * self.content_opacity;
            for row in start..end {
                if let Some(rect) = self.diff_row_rect(session, row) {
                    self.draw_line_wash.draw_abs(cx, rect);
                }
            }
        }
        self.draw_line_wash.color = color;
        self.line_washes = washes;
    }

    fn draw_line_outlines(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        if self.line_outlines.is_empty() {
            return;
        }
        let line_count = session.document().as_text().as_lines().len();
        let outlines = mem::take(&mut self.line_outlines);
        let color = self.draw_line_wash.color;
        self.draw_line_wash.color.w = color.w * self.content_opacity;
        let edge = (self.cell_size.y * 0.08).max(1.0);
        for range in &outlines {
            let start = range.start.max(self.line_start);
            let end = range.end.min(self.line_end).min(line_count);
            if start >= end {
                continue;
            }
            let (Some(first), Some(last)) = (self.diff_row_rect(session, start), self.diff_row_rect(session, end - 1)) else {
                continue;
            };
            let (left, top) = (first.pos.x, first.pos.y);
            let (width, height) = (first.size.x, last.pos.y + last.size.y - top);
            for rect in [
                Rect { pos: dvec2(left, top), size: dvec2(width, edge) },
                Rect { pos: dvec2(left, top + height - edge), size: dvec2(width, edge) },
                Rect { pos: dvec2(left, top), size: dvec2(edge, height) },
                Rect { pos: dvec2(left + width - edge, top), size: dvec2(edge, height) },
            ] {
                self.draw_line_wash.draw_abs(cx, rect);
            }
        }
        self.draw_line_wash.color = color;
        self.line_outlines = outlines;
    }

    fn draw_diff_backgrounds(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let decorations = session.document().decorations();
        let start = decorations.partition_point(|decoration| decoration.end().line_index < self.line_start);
        for decoration in &decorations[start..] {
            if decoration.start().line_index >= self.line_end { break; }
            if !matches!(decoration.ty, DecorationType::DiffAdded | DecorationType::DiffRemoved) { continue; }
            let end = decoration.end().line_index + usize::from(decoration.end().byte_index != 0);
            for row in decoration.start().line_index.max(self.line_start)..end.min(self.line_end) {
                if let Some(rect) = self.diff_row_rect(session, row) {
                    self.draw_diff_rect(cx, decoration.ty, rect, 0.14);
                }
            }
        }
    }

    /// The find matches on the visible lines, as rects in draw space; a match
    /// a wrap splits gets one rect per row.
    fn find_rects(&self, session: &CodeSession) -> Vec<(Rect, bool)> {
        let mut rects = Vec::new();
        if self.find_matches.is_empty() || self.cell_size.x <= 0.0 {
            return rects;
        }
        let first = self.find_matches.partition_point(|m| m.0.line_index < self.line_start);
        for (index, &(start, end)) in self.find_matches.iter().enumerate().skip(first) {
            if start.line_index >= self.line_end {
                break;
            }
            self.span_rects(session, start, end, |rect| rects.push((rect, Some(index) == self.find_current)));
        }
        rects
    }

    /// The rects in draw space of a span within one visible line, one per row a wrap splits it
    /// into; nothing for a span off the view or not within one line.
    fn span_rects(&self, session: &CodeSession, start: Position, end: Position, mut rect: impl FnMut(Rect)) {
        let layout = session.layout();
        let lines = layout.as_text().as_lines();
        if !layout.view_line_range().contains(&start.line_index) || start.line_index >= lines.len() || end.line_index != start.line_index {
            return;
        }
        let range = layout.line_byte_range(start.line_index);
        if start.byte_index < range.start || end.byte_index > range.end || end.byte_index <= start.byte_index {
            return;
        }
        let line = layout.line(start.line_index);
        let (first_row, first_column) = line.logical_to_grid_position(start.byte_index, Affinity::After);
        let (last_row, last_column) = line.logical_to_grid_position(end.byte_index, Affinity::Before);
        for row in first_row..=last_row {
            let from = if row == first_row { first_column } else { line.wrap_indent_column_count() };
            let to = if row == last_row { last_column } else { line.column_count() };
            if to <= from {
                continue;
            }
            let mut r = self.grid_rect(line, row, from, to - from);
            r.pos += self.unscrolled_rect.pos;
            rect(r);
        }
    }

    fn draw_span_washes(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        if self.span_washes.is_empty() || self.cell_size.x <= 0.0 {
            return;
        }
        let washes = mem::take(&mut self.span_washes);
        let first = washes.partition_point(|w| w.0.line_index < self.line_start);
        for &(start, end, color) in &washes[first..] {
            if start.line_index >= self.line_end {
                break;
            }
            self.draw_span_wash.color = color;
            self.draw_span_wash.color.w *= self.content_opacity;
            let mut rects = Vec::new();
            self.span_rects(session, start, end, |rect| rects.push(rect));
            for rect in rects {
                self.draw_span_wash.draw_abs(cx, rect);
            }
        }
        self.span_washes = washes;
    }

    fn draw_find_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        for (rect, current) in self.find_rects(session) {
            let (draw, opacity) = if current {
                (&mut self.draw_find_current, 0.55)
            } else {
                (&mut self.draw_find_match, 0.22)
            };
            let color = draw.color;
            draw.color.w *= opacity * self.content_opacity;
            draw.draw_abs(cx, rect);
            draw.color = color;
        }
    }

    fn draw_gutter(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let mut line_index = self.line_start;
        let mut origin_y = session.layout().block_y(self.line_start);
        let mut buf = String::new();
        for element in session
            .layout()
            .block_elements(self.line_start, self.line_end)
        {
            match element {
                BlockElement::Line { line, .. } => {
                    if line.scale() * self.cell_size.y < LEGIBLE_LINE_HEIGHT {
                        line_index += 1;
                        origin_y += line.height();
                        continue;
                    }
                    self.draw_gutter.font_scale = self.base_font_scale * line.scale() as f32;
                    buf.clear();
                    let diff = session.document().diff_metadata()
                        .filter(|_| session.document().gutter_mode() == GutterMode::Diff);
                    if let Some(diff) = diff {
                        let row = &diff.rows[line_index];
                        let digits = diff.gutter_digits();
                        let old = row.old.as_ref().map(|line| (line.line + 1).to_string()).unwrap_or_default();
                        let new = row.new.as_ref().map(|line| (line.line + 1).to_string()).unwrap_or_default();
                        let mark = match row.kind {
                            Some(DiffRowKind::Added) => "+",
                            Some(DiffRowKind::Removed) => "-",
                            _ => " ",
                        };
                        write!(buf, "{old:>digits$} | {new:>digits$} {mark}").unwrap();
                        if let Some(ty) = row.gutter_mark {
                            self.draw_diff_rect(cx, ty, Rect {
                                pos: dvec2(self.gutter_rect.pos.x + self.gutter_rect.size.x - self.cell_size.x * 0.3,
                                    self.viewport_rect.pos.y + origin_y * self.cell_size.y),
                                size: dvec2(self.cell_size.x * 0.2, line.height() * self.cell_size.y),
                            }, 1.0);
                        }
                    } else {
                        match self.gutter_chars {
                            0 | 1 => write!(buf, "{: >0}", line_index + 1).unwrap(),
                            2 => write!(buf, "{: >1}", line_index + 1).unwrap(),
                            3 => write!(buf, "{: >2}", line_index + 1).unwrap(),
                            4 => write!(buf, "{: >3}", line_index + 1).unwrap(),
                            5 => write!(buf, "{: >4}", line_index + 1).unwrap(),
                            _ => write!(buf, "{: >5}", line_index + 1).unwrap(),
                        }
                    }
                    self.draw_gutter.draw_abs(
                        cx,
                        Vec2d {
                            x: 0.0,
                            y: origin_y,
                        } * self.cell_size
                            + self.gutter_rect.pos
                            + dvec2(
                                (1.0 - line.scale()) * -self.cell_size.x + self.gutter_rect.size.x
                                    - line.scale() * self.gutter_rect.size.x,
                                self.cell_offset_y * line.scale(),
                            ),
                        &buf,
                    );
                    line_index += 1;
                    origin_y += line.height();
                }
                BlockElement::Widget(widget) => {
                    origin_y += widget.height;
                }
            }
        }
    }

    fn draw_text_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let highlighted_delimiter_positions = session.highlighted_delimiter_positions();
        let mut line_index = self.line_start;
        let mut origin_y = session.layout().block_y(self.line_start);
        // Only the columns in view draw: a long line (a list of hundreds of
        // numbers) costs what fits in the viewport, not its whole length.
        let scroll_x = self.scroll_bars.get_scroll_pos().x;
        let (seen_x0, seen_x1) = (scroll_x - self.cell_size.x * 2.0, scroll_x + self.viewport_rect.size.x + self.cell_size.x * 2.0);
        for element in session
            .layout()
            .block_elements(self.line_start, self.line_end)
        {
            match element {
                BlockElement::Line { line, .. } if line.scale() * self.cell_size.y < LEGIBLE_LINE_HEIGHT => {
                    // Too small to read (folded): one bar from its indent to
                    // its end, within the view.
                    let columns = line.text().chars().count();
                    let indent = line.indent_column_count().min(columns);
                    if columns > indent {
                        let (x0, y) = line.grid_to_normalized_position(0, indent);
                        let (x1, _) = line.grid_to_normalized_position(0, columns);
                        let (x0, x1) = ((x0 * self.cell_size.x).max(seen_x0), (x1 * self.cell_size.x).min(seen_x1));
                        if x1 > x0 {
                            let h = (line.scale() * self.cell_size.y * 0.6).max(0.5);
                            self.draw_folded.color.w = 0.5 * self.content_opacity;
                            self.draw_folded.draw_abs(cx, Rect {
                                pos: dvec2(x0 + self.viewport_rect.pos.x, (origin_y + y) * self.cell_size.y + self.viewport_rect.pos.y + (line.scale() * self.cell_size.y - h) * 0.5),
                                size: dvec2(x1 - x0, h),
                            });
                        }
                    }
                    line_index += 1;
                    origin_y += line.height();
                }
                BlockElement::Line { line, .. } => {
                    self.draw_text.font_scale = self.base_font_scale * line.scale() as f32;
                    let dims = self.line_dims.partition_point(|r| r.end <= line_index);
                    let opacity = if self.line_dims.get(dims).is_some_and(|r| r.start <= line_index) {
                        self.content_opacity * self.line_dim_opacity
                    } else {
                        self.content_opacity
                    };
                    let mut token_iter = line.tokens().iter().copied();
                    let mut token_slot = token_iter.next();
                    let mut row_index = 0;
                    let mut byte_index = 0;
                    let mut column_index = 0;
                    for element in line.wrapped_elements() {
                        match element {
                            WrappedElement::Text {
                                is_inlay: false,
                                mut text,
                            } => {
                                while !text.is_empty() {
                                    let token = match token_slot {
                                        Some(token) => {
                                            if text.len() < token.len {
                                                token_slot = Some(Token {
                                                    len: token.len - text.len(),
                                                    kind: token.kind,
                                                });
                                                Token {
                                                    len: text.len(),
                                                    kind: token.kind,
                                                }
                                            } else {
                                                token_slot = token_iter.next();
                                                token
                                            }
                                        }
                                        None => Token {
                                            len: text.len(),
                                            kind: TokenKind::Unknown,
                                        },
                                    };
                                    let (text_0, text_1) = text.split_at(token.len);
                                    text = text_1;
                                    self.draw_text.color = self.token_colors.color(token.kind);
                                    self.draw_text.outline = 0.0;
                                    if let TokenKind::Delimiter = token.kind {
                                        if highlighted_delimiter_positions.contains(&Position {
                                            line_index,
                                            byte_index,
                                        }) {
                                            self.draw_text.outline = 1.0;
                                            self.draw_text.color =
                                                self.token_colors.delimiter_highlight
                                        }
                                    }
                                    self.draw_text.color.w *= opacity;
                                    let visible_bytes = session.layout().line_byte_range(line_index);
                                    for grapheme in text_0.graphemes() {
                                        if byte_index < visible_bytes.start || byte_index + grapheme.len() > visible_bytes.end {
                                            byte_index += grapheme.len();
                                            column_index += grapheme.column_count_at(column_index, line.tab_column_count);
                                            continue;
                                        }
                                        let (x, y) = line
                                            .grid_to_normalized_position(row_index, column_index);
                                        let x_px = x * self.cell_size.x;
                                        if x_px < seen_x0 || x_px > seen_x1 {
                                            byte_index += grapheme.len();
                                            column_index += grapheme.column_count_at(column_index, line.tab_column_count);
                                            continue;
                                        }
                                        self.draw_text.draw_abs(
                                            cx,
                                            Vec2d { x, y: origin_y + y } * self.cell_size
                                                + dvec2(
                                                    self.viewport_rect.pos.x,
                                                    self.viewport_rect.pos.y + self.cell_offset_y * line.scale(),
                                                ),
                                            grapheme,
                                        );
                                        byte_index += grapheme.len();
                                        column_index += grapheme.column_count_at(column_index, line.tab_column_count);
                                    }
                                }
                            }
                            WrappedElement::Text {
                                is_inlay: true,
                                text,
                            } => {
                                let (x, y) =
                                    line.grid_to_normalized_position(row_index, column_index);
                                // (An inlay at the line's end shows too: a
                                // value written after the line.)
                                let shown = session.layout().line_byte_range(line_index);
                                let line_len = session.layout().as_text().as_lines()[line_index].len();
                                if shown.contains(&byte_index) || (byte_index == shown.end && byte_index == line_len) {
                                    let base = self.inlay_color.unwrap_or(self.token_colors.identifier);
                                    let lift = self.inlay_lifts.binary_search_by_key(&line_index, |l| l.0).map_or(0.0, |k| self.inlay_lifts[k].1.clamp(0.0, 1.0));
                                    let lit = self.token_colors.identifier;
                                    self.draw_text.color = vec4(
                                        base.x + (lit.x - base.x) * lift,
                                        base.y + (lit.y - base.y) * lift,
                                        base.z + (lit.z - base.z) * lift,
                                        base.w + (lit.w - base.w) * lift,
                                    );
                                    self.draw_text.color.w *= opacity;
                                    self.draw_text.draw_abs(cx, Vec2d { x, y: origin_y + y } * self.cell_size + self.viewport_rect.pos, text);
                                }
                                column_index += text.column_count_at(column_index, line.tab_column_count);
                            }
                            WrappedElement::Widget(widget) => {
                                column_index += widget.column_count;
                            }
                            WrappedElement::Wrap => {
                                column_index = line.wrap_indent_column_count();
                                row_index += 1;
                            }
                        }
                    }
                    line_index += 1;
                    origin_y += line.height();
                }
                BlockElement::Widget(widget) => {
                    origin_y += widget.height;
                }
            }
        }
    }

    fn draw_indent_guide_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let mut origin_y = session.layout().block_y(self.line_start);
        for element in session
            .layout()
            .block_elements(self.line_start, self.line_end)
        {
            let Settings {
                tab_column_count, ..
            } = **session.settings();
            match element {
                BlockElement::Line { line, .. } => {
                    for row_index in 0..line.row_count() {
                        for column_index in
                            (0..line.indent_column_count()).step_by(tab_column_count)
                        {
                            let (x, y) = line.grid_to_normalized_position(row_index, column_index);
                            self.draw_indent_guide.draw_abs(
                                cx,
                                Rect {
                                    pos: Vec2d { x, y: origin_y + y } * self.cell_size
                                        + self.viewport_rect.pos,
                                    size: Vec2d {
                                        x: 2.0,
                                        y: line.scale() * self.cell_size.y,
                                    },
                                },
                            );
                        }
                    }
                    origin_y += line.height();
                }
                BlockElement::Widget(widget) => {
                    origin_y += widget.height;
                }
            }
        }
    }

    fn draw_decoration_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let mut active_decoration = None;
        let decorations = session.document().decorations();
        let mut decorations = decorations.iter();
        while decorations.as_slice().first().map_or(false, |decoration| {
            decoration.end().line_index < self.line_start
        }) {
            decorations.next().unwrap();
        }
        if decorations.as_slice().first().map_or(false, |decoration| {
            decoration.start().line_index < self.line_start
        }) {
            active_decoration = Some(ActiveDecoration {
                decoration: *decorations.next().unwrap(),
                start_x: 0.0,
            });
        }
        DrawDecorationLayer {
            code_editor: self,
            active_decoration,
            decorations,
        }
        .draw_decoration_layer(cx, session)
    }

    fn draw_selection_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        // If external_selection_focus is active, ensure selection uses focus color
        if self.external_selection_focus {
            self.draw_selection.focus = 1.0;
        }

        let mut active_selection = None;
        let selections = session.selections();
        let mut selections = selections.iter();
        while selections.as_slice().first().map_or(false, |selection| {
            selection.end().line_index < self.line_start
        }) {
            selections.next().unwrap();
        }
        if selections.as_slice().first().map_or(false, |selection| {
            selection.start().line_index < self.line_start
        }) {
            active_selection = Some(ActiveSelection {
                selection: *selections.next().unwrap(),
                start_x: 0.0,
            });
        }
        DrawSelectionLayer {
            code_editor: self,
            active_selection,
            selections,
        }
        .draw_selection_layer(cx, session)
    }

    pub(crate) fn pick(
        &self,
        session: &CodeSession,
        position: Vec2d,
    ) -> ((Position, Affinity), bool) {
        let ((position, affinity), gutter) = self.pick_unclamped(session, position);
        ((session.clamp_position(position), affinity), gutter)
    }

    fn pick_unclamped(&self, session: &CodeSession, position: Vec2d) -> ((Position, Affinity), bool) {
        let position = (position - self.viewport_rect.pos) / self.cell_size;

        if position.y < 0.0 {
            return (
                (
                    Position {
                        line_index: 0,
                        byte_index: 0,
                    },
                    Affinity::Before,
                ),
                false,
            );
        }
        let layout = session.layout();
        if position.y > session.layout().height() {
            let lines = layout.as_text().as_lines();
            return (
                (
                    Position {
                        line_index: lines.len() - 1,
                        byte_index: lines[lines.len() - 1].len(),
                    },
                    Affinity::After,
                ),
                false,
            );
        }
        let mut line_index = layout.find_first_line_ending_after_y(position.y);
        let mut origin_y = layout.block_y(line_index);
        for block in layout.block_elements(line_index, line_index + 1) {
            match block {
                BlockElement::Line {
                    is_inlay: false,
                    line,
                } => {
                    let mut byte_index = 0;
                    let mut row_index = 0;
                    let mut column_index = 0;
                    let mut row_start_byte_index = 0; // Track where current row started
                    for element in line.wrapped_elements() {
                        match element {
                            WrappedElement::Text {
                                is_inlay: false,
                                text,
                            } => {
                                for grapheme in text.graphemes() {
                                    let (start_x, y) =
                                        line.grid_to_normalized_position(row_index, column_index);
                                    let start_y = origin_y + y;
                                    let (end_x, _) = line.grid_to_normalized_position(
                                        row_index,
                                        column_index
                                            + grapheme.column_count_at(
                                                column_index,
                                                line.tab_column_count,
                                            ),
                                    );
                                    let end_y = start_y + line.scale();
                                    if (start_y..=end_y).contains(&position.y) {
                                        let mid_x = (start_x + end_x) / 2.0;
                                        if (start_x..=mid_x).contains(&position.x) {
                                            return (
                                                (
                                                    Position {
                                                        line_index,
                                                        byte_index,
                                                    },
                                                    Affinity::After,
                                                ),
                                                false,
                                            );
                                        }
                                        if (mid_x..=end_x).contains(&position.x) {
                                            return (
                                                (
                                                    Position {
                                                        line_index,
                                                        byte_index: byte_index + grapheme.len(),
                                                    },
                                                    Affinity::Before,
                                                ),
                                                false,
                                            );
                                        }
                                    }
                                    byte_index += grapheme.len();
                                    column_index += grapheme.column_count_at(column_index, line.tab_column_count);
                                }
                            }
                            WrappedElement::Text {
                                is_inlay: true,
                                text,
                            } => {
                                let (start_x, y) =
                                    line.grid_to_normalized_position(row_index, column_index);
                                let start_y = origin_y + y;
                                let (end_x, _) = line.grid_to_normalized_position(
                                    row_index,
                                    column_index
                                        + text.column_count_at(
                                            column_index,
                                            line.tab_column_count,
                                        ),
                                );
                                let end_y = origin_y + line.scale();
                                if (start_y..=end_y).contains(&position.y)
                                    && (start_x..=end_x).contains(&position.x)
                                {
                                    return (
                                        (
                                            Position {
                                                line_index,
                                                byte_index,
                                            },
                                            Affinity::Before,
                                        ),
                                        false,
                                    );
                                }
                                column_index += text.column_count_at(column_index, line.tab_column_count);
                            }
                            WrappedElement::Widget(widget) => {
                                column_index += widget.column_count;
                            }
                            WrappedElement::Wrap => {
                                let (_, y) =
                                    line.grid_to_normalized_position(row_index, column_index);
                                let start_y = origin_y + y;
                                let end_y = start_y + line.scale();
                                if (start_y..=end_y).contains(&position.y) {
                                    return if position.x < 0.0 {
                                        (
                                            (
                                                Position {
                                                    line_index,
                                                    byte_index: 0,
                                                },
                                                Affinity::Before,
                                            ),
                                            true,
                                        )
                                    } else {
                                        (
                                            (
                                                Position {
                                                    line_index,
                                                    byte_index: row_start_byte_index,
                                                },
                                                Affinity::After,
                                            ),
                                            false,
                                        )
                                    };
                                }
                                column_index = line.wrap_indent_column_count();
                                row_index += 1;
                                row_start_byte_index = byte_index;
                            }
                        }
                    }
                    let (_, y) = line.grid_to_normalized_position(row_index, column_index);
                    let start_y = origin_y + y;
                    let end_y = start_y + line.scale();
                    if (start_y..=end_y).contains(&position.y) {
                        // Get x position where text starts on this row (after wrap indent)
                        let (row_text_start_x, _) = line.grid_to_normalized_position(
                            row_index,
                            line.wrap_indent_column_count(),
                        );
                        return if position.x < 0.0 {
                            (
                                (
                                    Position {
                                        line_index,
                                        byte_index: 0,
                                    },
                                    Affinity::Before,
                                ),
                                true,
                            )
                        } else if position.x < row_text_start_x {
                            // Clicked before text starts on this row - go to start of row
                            (
                                (
                                    Position {
                                        line_index,
                                        byte_index: row_start_byte_index,
                                    },
                                    Affinity::After,
                                ),
                                false,
                            )
                        } else {
                            // Clicked past end of text - go to end of line
                            (
                                (
                                    Position {
                                        line_index,
                                        byte_index,
                                    },
                                    Affinity::Before,
                                ),
                                false,
                            )
                        };
                    }
                    line_index += 1;
                    origin_y += line.height();
                }
                BlockElement::Line {
                    is_inlay: true,
                    line,
                } => {
                    let start_y = origin_y;
                    let end_y = start_y + line.height();
                    if (start_y..=end_y).contains(&position.y) {
                        return (
                            (
                                Position {
                                    line_index,
                                    byte_index: 0,
                                },
                                Affinity::Before,
                            ),
                            false,
                        );
                    }
                    origin_y += line.height();
                }
                BlockElement::Widget(widget) => {
                    // A point on a block widget (a host's inline row, e.g.
                    // a visualisation above a line) picks the start of the
                    // line it sits above.
                    if (origin_y..=origin_y + widget.height).contains(&position.y) {
                        return (
                            (
                                Position {
                                    line_index,
                                    byte_index: 0,
                                },
                                Affinity::Before,
                            ),
                            false,
                        );
                    }
                    origin_y += widget.height;
                }
            }
        }
        // Past every element (rounding at the bottom edge): the end.
        let line_count = session.document().as_text().as_lines().len();
        let last = line_count.saturating_sub(1);
        (
            (
                Position {
                    line_index: last,
                    byte_index: usize::MAX,
                },
                Affinity::After,
            ),
            false,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum CodeEditorAction {
    TextDidChange,
    UnhandledKeyDown(KeyEvent),
    #[default]
    None,
}

struct DrawDecorationLayer<'a> {
    code_editor: &'a mut CodeEditor,
    active_decoration: Option<ActiveDecoration>,
    decorations: Iter<'a, Decoration>,
}

impl<'a> DrawDecorationLayer<'a> {
    fn draw_decoration_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let mut line_index = self.code_editor.line_start;
        let mut origin_y = session.layout().block_y(line_index);
        for block in session
            .layout()
            .block_elements(self.code_editor.line_start, self.code_editor.line_end)
        {
            match block {
                BlockElement::Line {
                    is_inlay: false,
                    line,
                } => {
                    let mut byte_index = 0;
                    let mut row_index = 0;
                    let mut column_index = 0;
                    self.handle_event(
                        cx,
                        line_index,
                        line,
                        byte_index,
                        Affinity::Before,
                        origin_y,
                        row_index,
                        column_index,
                    );
                    for element in line.wrapped_elements() {
                        match element {
                            WrappedElement::Text {
                                is_inlay: false,
                                text,
                            } => {
                                for grapheme in text.graphemes() {
                                    self.handle_event(
                                        cx,
                                        line_index,
                                        line,
                                        byte_index,
                                        Affinity::After,
                                        origin_y,
                                        row_index,
                                        column_index,
                                    );
                                    byte_index += grapheme.len();
                                    column_index += grapheme.column_count_at(column_index, line.tab_column_count);
                                    self.handle_event(
                                        cx,
                                        line_index,
                                        line,
                                        byte_index,
                                        Affinity::Before,
                                        origin_y,
                                        row_index,
                                        column_index,
                                    );
                                }
                            }
                            WrappedElement::Text {
                                is_inlay: true,
                                text,
                            } => {
                                column_index += text.column_count_at(column_index, line.tab_column_count);
                            }
                            WrappedElement::Widget(widget) => {
                                column_index += widget.column_count;
                            }
                            WrappedElement::Wrap => {
                                if self.active_decoration.is_some() {
                                    self.draw_decoration(
                                        cx,
                                        line,
                                        origin_y,
                                        row_index,
                                        column_index,
                                    );
                                }
                                column_index = line.wrap_indent_column_count();
                                row_index += 1;
                            }
                        }
                    }
                    self.handle_event(
                        cx,
                        line_index,
                        line,
                        byte_index,
                        Affinity::After,
                        origin_y,
                        row_index,
                        column_index,
                    );
                    if self.active_decoration.is_some() {
                        self.draw_decoration(cx, line, origin_y, row_index, column_index);
                    }
                    line_index += 1;
                    origin_y += line.height();
                }
                BlockElement::Line {
                    is_inlay: true,
                    line,
                } => {
                    origin_y += line.height();
                }
                BlockElement::Widget(widget) => {
                    origin_y += widget.height;
                }
            }
        }
    }

    fn handle_event(
        &mut self,
        cx: &mut Cx2d,
        line_index: usize,
        line: Line<'_>,
        byte_index: usize,
        affinity: Affinity,
        origin_y: f64,
        row_index: usize,
        column_index: usize,
    ) {
        let position = Position {
            line_index,
            byte_index,
        };
        if self.active_decoration.as_ref().map_or(false, |decoration| {
            decoration.decoration.end() == position && affinity == Affinity::Before
        }) {
            self.draw_decoration(cx, line, origin_y, row_index, column_index);
            self.active_decoration = None;
        }
        if self
            .decorations
            .as_slice()
            .first()
            .map_or(false, |decoration| {
                decoration.start() == position && affinity == Affinity::After
            })
        {
            let decoration = *self.decorations.next().unwrap();
            if !decoration.is_empty() {
                let (start_x, _) = line.grid_to_normalized_position(row_index, column_index);
                self.active_decoration = Some(ActiveDecoration {
                    decoration,
                    start_x,
                });
            }
        }
    }

    fn draw_decoration(
        &mut self,
        cx: &mut Cx2d,
        line: Line<'_>,
        origin_y: f64,
        row_index: usize,
        column_index: usize,
    ) {
        let start_x = mem::take(&mut self.active_decoration.as_mut().unwrap().start_x);
        let (x, y) = line.grid_to_normalized_position(row_index, column_index);
        self.code_editor.draw_decoration.color =
            match self.active_decoration.as_mut().unwrap().decoration.ty {
                DecorationType::Warning => self.code_editor.token_colors.warning_decoration,
                DecorationType::Error => self.code_editor.token_colors.error_decoration,
                DecorationType::DiffAdded | DecorationType::DiffRemoved | DecorationType::DiffChangedGutter => return,
            };

        self.code_editor.draw_decoration.color.w *= self.code_editor.content_opacity;
        self.code_editor.draw_decoration.draw_abs(
            cx,
            Rect {
                pos: Vec2d {
                    x: start_x,
                    y: origin_y + y,
                } * self.code_editor.cell_size
                    + self.code_editor.viewport_rect.pos,
                size: Vec2d {
                    x: x - start_x,
                    y: line.scale(),
                } * self.code_editor.cell_size,
            },
        );
    }
}

struct ActiveDecoration {
    decoration: Decoration,
    start_x: f64,
}

struct DrawSelectionLayer<'a> {
    code_editor: &'a mut CodeEditor,
    active_selection: Option<ActiveSelection>,
    selections: Iter<'a, Selection>,
}

impl<'a> DrawSelectionLayer<'a> {
    fn draw_selection_layer(&mut self, cx: &mut Cx2d, session: &CodeSession) {
        let mut line_index = self.code_editor.line_start;
        let mut origin_y = session.layout().block_y(line_index);
        for block in session
            .layout()
            .block_elements(self.code_editor.line_start, self.code_editor.line_end)
        {
            match block {
                BlockElement::Line {
                    is_inlay: false,
                    line,
                } => {
                    let mut byte_index = 0;
                    let mut row_index = 0;
                    let mut column_index = 0;
                    self.draw_selection_event(
                        cx,
                        line_index,
                        line,
                        byte_index,
                        Affinity::Before,
                        origin_y,
                        row_index,
                        column_index,
                    );
                    for element in line.wrapped_elements() {
                        match element {
                            WrappedElement::Text {
                                is_inlay: false,
                                text,
                            } => {
                                for grapheme in text.graphemes() {
                                    self.draw_selection_event(
                                        cx,
                                        line_index,
                                        line,
                                        byte_index,
                                        Affinity::After,
                                        origin_y,
                                        row_index,
                                        column_index,
                                    );
                                    byte_index += grapheme.len();
                                    column_index += grapheme.column_count_at(column_index, line.tab_column_count);
                                    self.draw_selection_event(
                                        cx,
                                        line_index,
                                        line,
                                        byte_index,
                                        Affinity::Before,
                                        origin_y,
                                        row_index,
                                        column_index,
                                    );
                                }
                            }
                            WrappedElement::Text {
                                is_inlay: true,
                                text,
                            } => {
                                column_index += text.column_count_at(column_index, line.tab_column_count);
                            }
                            WrappedElement::Widget(widget) => {
                                column_index += widget.column_count;
                            }
                            WrappedElement::Wrap => {
                                if self.active_selection.is_some() {
                                    self.draw_selection(
                                        cx,
                                        line,
                                        origin_y,
                                        row_index,
                                        column_index,
                                    );
                                }
                                column_index = line.wrap_indent_column_count();
                                row_index += 1;
                            }
                        }
                    }
                    self.draw_selection_event(
                        cx,
                        line_index,
                        line,
                        byte_index,
                        Affinity::After,
                        origin_y,
                        row_index,
                        column_index,
                    );
                    column_index += 1;
                    if self.active_selection.is_some() {
                        self.draw_selection(cx, line, origin_y, row_index, column_index);
                    }
                    line_index += 1;
                    origin_y += line.height();
                }
                BlockElement::Line {
                    is_inlay: true,
                    line,
                } => {
                    origin_y += line.height();
                }
                BlockElement::Widget(widget) => {
                    origin_y += widget.height;
                }
            }
        }
        if self.active_selection.is_some() {
            self.code_editor.draw_selection.end(cx);
        }
    }

    fn draw_selection_event(
        &mut self,
        cx: &mut Cx2d,
        line_index: usize,
        line: Line<'_>,
        byte_index: usize,
        affinity: Affinity,
        origin_y: f64,
        row_index: usize,
        column_index: usize,
    ) {
        let position = Position {
            line_index,
            byte_index,
        };
        if self.active_selection.as_ref().map_or(false, |selection| {
            selection.selection.end() == position && selection.selection.end_affinity() == affinity
        }) {
            self.draw_selection(cx, line, origin_y, row_index, column_index);
            self.code_editor.draw_selection.end(cx);
            let selection = self.active_selection.take().unwrap().selection;
            if selection.cursor.position == position && selection.cursor.affinity == affinity {
                self.draw_cursor(cx, line, origin_y, row_index, column_index);
            }
        }
        if self
            .selections
            .as_slice()
            .first()
            .map_or(false, |selection| {
                selection.start() == position && selection.start_affinity() == affinity
            })
        {
            let selection = *self.selections.next().unwrap();
            if selection.cursor.position == position && selection.cursor.affinity == affinity {
                self.draw_cursor_bg(cx, line, origin_y, row_index, column_index);
                self.draw_cursor(cx, line, origin_y, row_index, column_index);
            }
            if !selection.is_empty() {
                let (start_x, _) = line.grid_to_normalized_position(row_index, column_index);
                self.active_selection = Some(ActiveSelection { selection, start_x });
            }
            self.code_editor.draw_selection.begin();
        }
    }

    fn draw_selection(
        &mut self,
        cx: &mut Cx2d,
        line: Line<'_>,
        origin_y: f64,
        row_index: usize,
        column_index: usize,
    ) {
        let start_x = mem::take(&mut self.active_selection.as_mut().unwrap().start_x);
        let (x, y) = line.grid_to_normalized_position(row_index, column_index);
        if start_x == x {
            return;
        }
        self.code_editor.draw_selection.draw(
            cx,
            Rect {
                pos: Vec2d {
                    x: start_x,
                    y: origin_y + y,
                } * self.code_editor.cell_size
                    + self.code_editor.viewport_rect.pos,
                size: Vec2d {
                    x: x - start_x,
                    y: line.scale(),
                } * self.code_editor.cell_size,
            },
        );
    }

    fn draw_cursor(
        &mut self,
        cx: &mut Cx2d,
        line: Line,
        origin_y: f64,
        row_index: usize,
        column_index: usize,
    ) {
        if self.code_editor.read_only { return; }
        let (x, y) = line.grid_to_normalized_position(row_index, column_index);

        self.code_editor.draw_cursor.draw_abs(
            cx,
            Rect {
                pos: Vec2d { x, y: origin_y + y } * self.code_editor.cell_size
                    + self.code_editor.viewport_rect.pos,
                size: Vec2d {
                    x: 2.0 * self.code_editor.base_font_scale as f64 * line.scale(),
                    y: line.scale() * self.code_editor.cell_size.y,
                },
            },
        );
    }

    fn draw_cursor_bg(
        &mut self,
        cx: &mut Cx2d,
        line: Line<'_>,
        origin_y: f64,
        row_index: usize,
        column_index: usize,
    ) {
        if self.code_editor.is_read_only() { return; }
        let (_x, y) = line.grid_to_normalized_position(row_index, column_index);

        self.code_editor.draw_cursor_bg.draw_abs(
            cx,
            Rect {
                pos: Vec2d {
                    x: self.code_editor.unscrolled_rect.pos.x,
                    y: (origin_y + y) * self.code_editor.cell_size.y
                        + self.code_editor.viewport_rect.pos.y,
                },
                size: Vec2d {
                    x: self.code_editor.unscrolled_rect.size.x,
                    y: line.scale() * self.code_editor.cell_size.y,
                },
            },
        );
    }
}

struct ActiveSelection {
    selection: Selection,
    start_x: f64,
}

/// The colour of each kind of token, as the editor draws them; a view that
/// shows code outside an editor colours it the same way.
#[derive(Script, ScriptHook)]
pub struct TokenColors {
    #[live]
    unknown: Vec4f,
    #[live]
    branch_keyword: Vec4f,
    #[live]
    comment: Vec4f,
    #[live]
    constant: Vec4f,
    #[live]
    delimiter: Vec4f,
    #[live]
    delimiter_highlight: Vec4f,
    #[live]
    identifier: Vec4f,
    #[live]
    macro_identifier: Vec4f,
    #[live]
    attribute: Vec4f,
    #[live]
    loop_keyword: Vec4f,
    #[live]
    number: Vec4f,
    #[live]
    other_keyword: Vec4f,
    #[live]
    function: Vec4f,
    #[live]
    punctuator: Vec4f,
    #[live]
    string: Vec4f,
    #[live]
    typename: Vec4f,
    #[live]
    whitespace: Vec4f,
    #[live]
    error_decoration: Vec4f,
    #[live]
    warning_decoration: Vec4f,
}

impl TokenColors {
    /// The colour a token of `kind` draws in.
    pub fn color(&self, kind: TokenKind) -> Vec4f {
        match kind {
            TokenKind::Unknown => self.unknown,
            TokenKind::BranchKeyword => self.branch_keyword,
            TokenKind::Comment => self.comment,
            TokenKind::Constant => self.constant,
            TokenKind::Delimiter => self.delimiter,
            TokenKind::Identifier => self.identifier,
            TokenKind::Macro => self.macro_identifier,
            TokenKind::Attribute => self.attribute,
            TokenKind::LoopKeyword => self.loop_keyword,
            TokenKind::Number => self.number,
            TokenKind::OtherKeyword => self.other_keyword,
            TokenKind::Punctuator => self.punctuator,
            TokenKind::String => self.string,
            TokenKind::Function => self.function,
            TokenKind::Typename => self.typename,
            TokenKind::Whitespace => self.whitespace,
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawIndentGuide {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawDecoration {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

#[cfg(test)]
#[path = "../tests/editor_apis/mod.rs"]
mod editor_api_tests;
