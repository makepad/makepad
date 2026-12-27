use crate::makepad_draw::text::{
    font_family::FontFamilyId,
    geom::Point as TextPoint,
    layouter::{is_hangable_white_space, is_short_of_following_room, LaidoutRow, LaidoutText, SelectionRect},
    line_break::{find_first_line_break, FollowingContext, PrecedingContext},
    selection::{Cursor, Selection},
    shaper::ShapedText,
};
use crate::text_input::{mark_band_rect, DrawTextMark, DrawTextMatch, TextMark, TextMarkKind, TextMarkSet};
use crate::{
    animator::*, html::{FollowingRoomFinder, OpenWidget, PendingFollowingRoom, PendingTextAfterRun}, makepad_derive_widget::*,
    makepad_draw::shader::draw_text::TextOverflow, makepad_draw::turtle::{RowAlign, RowAlignRole}, makepad_draw::*,
    widget::*, widget_tree::CxWidgetExt,
};
use std::{cell::Cell, rc::Rc};
use unicode_segmentation::UnicodeSegmentation;

const LPXS_PER_PT: f32 = 96.0 / 72.0;

/// Returns `text` without the `'\n'` and `'\r'` at its end, which we drop from every run.
pub(crate) fn trim_trailing_line_breaks(text: &str) -> &str {
    let mut end = text.len();
    while end > 0 && matches!(text.as_bytes()[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &text[..end]
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.text.*

    let FlowBlockType = set_type_default() do #(FlowBlockType::script_api(vm))

    mod.widgets.DrawFlowBlock = set_type_default() do #(DrawFlowBlock::script_shader(vm)){
        ..mod.draw.DrawQuad

        block_type: instance(FlowBlockType.Quote)
        line_color: #fff
        sep_color: #888
        code_color: #333
        quote_bg_color: #222
        quote_fg_color: #aaa
        selection_color: #FF5C3966
        table_header_bg_color: #FFFFFF22
        table_border_color: #666
        mark_color: #xFFD94D
        joined_sides: vec2(0.0, 0.0)

        space_1: uniform(4.0)
        space_2: uniform(8.0)
        mark_radius: uniform(2.0)

        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            match self.block_type {
                FlowBlockType.Quote => {
                    sdf.box(0. 0. self.rect_size.x self.rect_size.y 2.)
                    sdf.fill(self.quote_bg_color)
                    sdf.box(self.space_1 self.space_1 self.space_1 self.rect_size.y-self.space_2 1.5)
                    sdf.fill(self.quote_fg_color)
                    return sdf.result
                }
                FlowBlockType.Sep => {
                    sdf.box(0. 1. self.rect_size.x-1. self.rect_size.y-2. 2.)
                    sdf.fill(self.sep_color)
                    return sdf.result
                }
                FlowBlockType.Code => {
                    sdf.box(0. 0. self.rect_size.x self.rect_size.y 2.)
                    sdf.fill(self.code_color)
                    return sdf.result
                }
                FlowBlockType.InlineCode => {
                    // Where another part of the box joins this one, the box goes on past our edge, so that side
                    // is straight and meets the other part without a gap.
                    let left = 1. - 8. * self.joined_sides.x
                    let right = self.rect_size.x - 1. + 8. * self.joined_sides.y
                    sdf.box(left, 1., right - left, self.rect_size.y - 2., 2.)
                    sdf.fill(self.code_color)
                    return sdf.result
                }
                FlowBlockType.Mark => {
                    sdf.box(0. 0. self.rect_size.x self.rect_size.y self.mark_radius)
                    sdf.fill(self.mark_color)
                    return sdf.result
                }
                // A line goes on past our edges, so it meets the line of the text next to it without a gap.
                FlowBlockType.Underline => {
                    sdf.box(-2., self.rect_size.y - 2., self.rect_size.x + 4., 2., 0.5)
                    sdf.fill(self.line_color)
                    return sdf.result
                }
                FlowBlockType.Strikethrough => {
                    sdf.box(-2., self.rect_size.y * 0.45, self.rect_size.x + 4., 2., 0.5)
                    sdf.fill(self.line_color)
                    return sdf.result
                }
                FlowBlockType.Selection => {
                    return vec4(self.selection_color.rgb * self.selection_color.a, self.selection_color.a)
                }
                FlowBlockType.TableCell => {
                    sdf.rect(0. 0. self.rect_size.x self.rect_size.y)
                    sdf.fill(self.table_header_bg_color)
                    // Draw the right/bottom 1px borders as hard-edged
                    // lines rather than SDF rects, so they stay crisp and
                    // fully opaque on low-DPI screens where a 1px SDF rect
                    // gets AA'd across both edges and fades.
                    //
                    // Match whichever pixel actually sits in the rightmost
                    // column / bottom row of the rasterized rect (pos > size - 1)
                    // rather than a floor-snapped position. Cell dimensions
                    // can be fractional (total table width isn't always a
                    // multiple of the column count), and in that case the
                    // last shaded pixel's local pos exceeds floor(size) by
                    // a fraction — so floor-snapping would either leave a
                    // seam at that pixel (gap) or place the line inside,
                    // leaving a stub past the junction.
                    let pos = self.pos * self.rect_size
                    if pos.x > self.rect_size.x - 1.0
                        || pos.y > self.rect_size.y - 1.0
                    {
                        return self.table_border_color
                    }
                    return sdf.result
                }
            }
            return #f00
        }
    }

    mod.widgets.FlowBlockType = FlowBlockType

    mod.widgets.TextFlowBase = #(TextFlow::register_widget(vm)){
        font_size: 8
        flow: Flow.Right{wrap: true}
        draw_selection +: {
            draw_call_group: @selection
            color: theme.color_u_3
        }
        /** The marked-span squiggle: drawn under the words, not round the flow. */
        draw_mark +: {
            color_error: theme.color_error
            color_warning: theme.color_warning
            color_note: theme.color_info
        }
    }

    mod.widgets.TextFlowLinkBase = #(TextFlowLink::register_widget(vm)){}

    mod.widgets.TextFlowLink = set_type_default() do mod.widgets.TextFlowLinkBase{
        color: #xa
        color_hover: #xf
        color_down: #x3
        margin: Inset{right: 5}

        animator: Animator{
            hover: {
                default: @off
                off: AnimatorState{
                    redraw: true
                    from: {all: Forward {duration: 0.01}}
                    apply: {
                        hovered: 0.0
                        down: 0.0
                    }
                }

                on: AnimatorState{
                    redraw: true
                    from: {
                        all: Forward {duration: 0.1}
                        down: Forward {duration: 0.01}
                    }
                    apply: {
                        hovered: snap(1.0)
                        down: snap(1.0)
                    }
                }

                down: AnimatorState{
                    redraw: true
                    from: {all: Forward {duration: 0.01}}
                    apply: {
                        hovered: snap(1.0)
                        down: snap(1.0)
                    }
                }
            }
        }
    }

    mod.widgets.TextFlow = set_type_default() do mod.widgets.TextFlowBase{
        width: Fill height: Fit
        flow: Flow.Right{wrap: true}
        padding: 0

        font_size: theme.font_size_p
        font_color: theme.color_text

        draw_text +: {
            color: theme.color_text
            extend_area: true
        }

        text_style_normal: theme.font_regular{
            font_size: theme.font_size_p
        }

        text_style_italic: theme.font_italic{
            font_size: theme.font_size_p
        }

        text_style_bold: theme.font_bold{
            font_size: theme.font_size_p
        }

        text_style_bold_italic: theme.font_bold_italic{
            font_size: theme.font_size_p
        }

        text_style_fixed: theme.font_code{
            font_size: theme.font_size_p
        }

        text_style_serif: theme.font_regular{
            font_family: FontFamily{
                georgia := FontMember{system: "Georgia"}
                liberation := FontMember{system: "Liberation Serif"}
                latin := FontMember{res: crate_resource("makepad_widgets:resources/NewCMMath-Regular.otf")}
            }
        }
        text_style_serif_bold: theme.font_bold{
            font_family: FontFamily{
                georgia := FontMember{system: "Georgia" weight: 700.0}
                liberation := FontMember{system: "Liberation Serif" weight: 700.0}
                latin := FontMember{res: crate_resource("makepad_widgets:resources/NewCMMath-Regular.otf")}
            }
        }
        text_style_serif_italic: theme.font_italic{
            font_family: FontFamily{
                georgia := FontMember{system: "Georgia" italic: true}
                liberation := FontMember{system: "Liberation Serif" italic: true}
                latin := FontMember{res: crate_resource("makepad_widgets:resources/NewCMMath-Regular.otf")}
            }
        }
        text_style_serif_bold_italic: theme.font_bold_italic{
            font_family: FontFamily{
                georgia := FontMember{system: "Georgia" weight: 700.0 italic: true}
                liberation := FontMember{system: "Liberation Serif" weight: 700.0 italic: true}
                latin := FontMember{res: crate_resource("makepad_widgets:resources/NewCMMath-Regular.otf")}
            }
        }

        code_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: Inset{left: theme.space_3, right: theme.space_3, top: theme.space_2, bottom: theme.space_2}
        }
        code_walk: Walk{width: Fill, height: Fit}

        quote_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: Inset{left: theme.space_3, right: theme.space_3, top: theme.space_2, bottom: theme.space_2}
        }
        quote_walk: Walk{width: Fill, height: Fit}

        list_item_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: theme.mspace_1
        }
        list_item_walk: Walk{
            height: Fit width: Fill
        }

        inline_code_padding: theme.mspace_1
        inline_code_margin: theme.mspace_1
        mark_padding: Inset{left: 2. right: 2.}
        mark_text_color: #x222

        sep_walk: Walk{
            width: Fill height: 4.
            margin: theme.mspace_v_1
        }

        table_walk: Walk{width: Fill, height: Fit}
        table_layout: Layout{flow: Flow.Down}
        table_row_walk: Walk{width: Fill, height: Fit}
        table_row_layout: Layout{flow: Flow.Right}
        table_cell_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: Inset{left: 6, right: 6, top: 4, bottom: 4}
        }

        link := mod.widgets.TextFlowLink{}

        draw_block +: {
            line_color: theme.color_text
            sep_color: theme.color_shadow
            quote_bg_color: theme.color_bg_highlight
            quote_fg_color: theme.color_text
            code_color: theme.color_bg_highlight
            selection_color: theme.color_selection_focus
            table_header_bg_color: theme.color_bg_highlight
            table_border_color: theme.color_shadow
            space_1: uniform(theme.space_1)
            space_2: uniform(theme.space_2)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(u32)]
pub enum FlowBlockType {
    #[pick]
    Quote = 1,
    Sep = 2,
    Code = 3,
    InlineCode = 4,
    Underline = 5,
    Strikethrough = 6,
    Selection = 7,
    TableCell = 8,
    Mark = 9,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawFlowBlock {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub line_color: Vec4f,
    #[live]
    pub sep_color: Vec4f,
    #[live]
    pub code_color: Vec4f,
    #[live]
    pub quote_bg_color: Vec4f,
    #[live]
    pub quote_fg_color: Vec4f,
    #[live]
    pub selection_color: Vec4f,
    #[live]
    pub table_header_bg_color: Vec4f,
    #[live]
    pub table_border_color: Vec4f,
    #[live]
    pub mark_color: Vec4f,
    /// The sides of an inline code box where another part of the box joins it: x for the left, y for the right,
    /// 1.0 where one does.
    #[live]
    pub joined_sides: Vec2f,
    #[live]
    pub block_type: FlowBlockType,
}

struct RunDecoration {
    highlight: Option<Vec4f>,
    ink: Vec4f,
    underline: bool,
    strike: bool,
}

impl RunDecoration {
    fn draw(&self, cx: &mut Cx2d, block: &mut DrawFlowBlock, rect: Rect) {
        if rect.size.x <= 0.0 {
            return;
        }
        if let Some(color) = self.highlight {
            // The same rounded background as a code block, with no layout padding.
            let kind = std::mem::replace(&mut block.block_type, FlowBlockType::Code);
            let old = std::mem::replace(&mut block.code_color, color);
            block.draw_abs(cx, Rect {
                pos: rect.pos - dvec2(2.0, 1.0),
                size: rect.size + dvec2(4.0, 2.0),
            });
            block.code_color = old;
            block.block_type = kind;
        }
        if self.underline || self.strike {
            let old = std::mem::replace(&mut block.line_color, self.ink);
            for (enabled, kind) in [(self.underline, FlowBlockType::Underline), (self.strike, FlowBlockType::Strikethrough)] {
                if enabled {
                    let saved = std::mem::replace(&mut block.block_type, kind);
                    block.draw_abs(cx, rect);
                    block.block_type = saved;
                }
            }
            block.line_color = old;
        }
    }
}

/// The box that inline code or a mark draws around each of its runs.
#[derive(Clone, Copy)]
struct InlineBox {
    is_mark: bool,
    padding: Inset,
    margin: Inset,
    /// Whether the box of the run before ours joins it, as one box.
    is_start_joined: bool,
    /// Whether the box of the run after ours joins it.
    is_end_joined: bool,
    /// Our padding where another box joins ours: the mark's, for a part of a code box that a mark colors.
    join_padding: Inset,
}

impl InlineBox {
    /// The padding before our text on its first row.
    fn get_start_padding(&self) -> f64 {
        if self.is_start_joined { self.join_padding.left } else { self.padding.left }
    }

    /// The padding after our text on its last row.
    fn get_end_padding(&self) -> f64 {
        if self.is_end_joined { self.join_padding.right } else { self.padding.right }
    }

    fn get_end_margin(&self) -> f64 {
        if self.is_end_joined { 0.0 } else { self.margin.right }
    }
}

/// The end of the last row of a box that we left open for the next part of the box to join.
struct OpenBoxEnd {
    /// The parts of the box on that row, with the one we left open last.
    areas: SmallVec<[Area; 2]>,
    joined_sides: Vec2f,
    /// How much the box grows when it gets its own end: its padding there, less the one it has where it's joined.
    end_growth: f64,
}

impl OpenBoxEnd {
    /// Gives the box its own end, since nothing joins it on its row.
    fn close(self, cx: &mut Cx, draw_block: &mut DrawFlowBlock) {
        let Some(&open_area) = self.areas.last() else {
            return;
        };
        let rect = open_area.rect(cx);
        open_area.set_rect(cx, &Rect { size: rect.size + dvec2(self.end_growth, 0.0), ..rect });
        let area = std::mem::replace(&mut draw_block.draw_vars.area, open_area);
        draw_block.draw_vars.set_instance_on_area(cx, id!(joined_sides), &[self.joined_sides.x, 0.0]);
        draw_block.draw_vars.area = area;
    }
}

#[derive(Default)]
pub struct StackCounter(usize);
impl StackCounter {
    pub fn push(&mut self) {
        self.0 += 1;
    }
    pub fn pop(&mut self) {
        if self.0 > 0 {
            self.0 -= 1;
        }
    }
    pub fn clear(&mut self) {
        self.0 = 0
    }
    pub fn value(&self) -> usize {
        self.0
    }
}

/// Horizontal alignment of the visual lines of a paragraph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextFlowAlign {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

impl TextFlowAlign {
    fn offset(self, slack: f64) -> f64 {
        match self {
            Self::Left | Self::Justify => 0.0,
            Self::Center => slack * 0.5,
            Self::Right => slack,
        }
    }
}

// Each draw may finish several rows and leave its last open to other styles.
// The glyphs, decoration quads and hit areas share one align range per span.
struct RowSpan {
    entries: std::ops::Range<usize>,
    segment: Option<usize>,
    row: usize,
    end_x: f64,
    gap: f64,
    trailing: f64,
}

#[derive(Default)]
struct PendingRow {
    align: TextFlowAlign,
    right: f64,
    y: f64,
    spans: Vec<RowSpan>,
}

impl PendingRow {
    fn finish(&mut self, cx: &mut Cx2d, tracker: &mut SelectionTracker, wrapped: bool) -> f64 {
        let Some(last) = self.spans.last_mut() else { return 0.0 };
        // Hanging white space after the last word doesn't open a gap.
        last.gap = 0.0;
        let slack = (self.right - last.end_x + if wrapped { last.trailing } else { 0.0 }).max(0.0);
        let mut dx = self.align.offset(slack);
        let extra = if wrapped && self.align == TextFlowAlign::Justify {
            let gaps = self.spans.iter().filter(|span| span.gap > 0.0).count();
            slack / gaps.max(1) as f64
        } else {
            0.0
        };
        for span in self.spans.drain(..) {
            // Limit the full width of a stretched space to 2.5 times its advance.
            let grow = extra.min(1.5 * span.gap);
            if dx == 0.0 && grow == 0.0 {
                continue;
            }
            cx.shift_align_entries(span.entries.start, span.entries.end, dx, 0.0);
            match span.segment.and_then(|index| tracker.segments.get_mut(index)) {
                Some(SelectionSegment::Text { laidout_text, origin, font_scale, .. }) => {
                    if laidout_text.rows.len() == 1 && grow == 0.0 {
                        origin.x += dx;
                    } else {
                        // Never mutate a cached layout. A run that spans several
                        // rows gets its own copy on the first row that moves.
                        let text = Rc::make_mut(laidout_text);
                        let row = &mut text.rows[span.row];
                        row.origin_in_lpxs.x += dx as f32 / *font_scale;
                        row.width_in_lpxs += grow as f32 / *font_scale;
                        text.size_in_lpxs.width = text.size_in_lpxs.width.max(row.origin_in_lpxs.x + row.width_in_lpxs);
                    }
                }
                Some(SelectionSegment::Gap { rect, .. }) => rect.pos.x += dx,
                _ => {}
            }
            dx += grow;
        }
        dx
    }
}

/// Which of TextFlow's text styles a run is drawn with.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TextStyleSlot {
    Normal,
    Bold,
    Italic,
    BoldItalic,
    Fixed,
    Serif,
    SerifBold,
    SerifItalic,
    SerifBoldItalic,
}

const STYLE_COUNT: usize = TextStyleSlot::SerifBoldItalic as usize + 1;

/// The style a run of text gets from TextFlow's style stacks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RunStyle {
    pub is_bold: bool,
    pub is_italic: bool,
    pub is_fixed: bool,
    pub font_size: f32,
}

impl RunStyle {
    fn get_text_style_slot(&self, serif: bool) -> TextStyleSlot {
        if self.is_fixed {
            return TextStyleSlot::Fixed;
        }
        match (serif, self.is_bold, self.is_italic) {
            (true, true, true) => TextStyleSlot::SerifBoldItalic,
            (true, true, false) => TextStyleSlot::SerifBold,
            (true, false, true) => TextStyleSlot::SerifItalic,
            (true, false, false) => TextStyleSlot::Serif,
            (false, true, true) => TextStyleSlot::BoldItalic,
            (false, true, false) => TextStyleSlot::Bold,
            (false, false, true) => TextStyleSlot::Italic,
            (false, false, false) => TextStyleSlot::Normal,
        }
    }
}

/// The largest index at or below `index` that starts a character.
///
/// Byte offsets that come from outside - a spell checker, a validator, a diff -
/// are not guaranteed to fall between characters, and a position asked for at a
/// byte inside one is meaningless rather than merely wrong.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// A segment in the TextFlow selection stream
pub enum SelectionSegment {
    /// Text segment with layout info for selection
    Text {
        /// The laid out text (cached, Rc'd)
        laidout_text: Rc<LaidoutText>,
        /// Origin in screen coordinates
        origin: DVec2,
        /// Font scale used when drawing
        font_scale: f32,
        /// Start index in accumulated text buffer
        text_start: usize,
    },
    /// Non-text gap (widget, image, icon, etc)
    Gap {
        /// Bounding rect in screen coordinates
        rect: Rect,
        /// Start index in accumulated text buffer
        text_start: usize,
    },
    /// A child widget whose text content participates in selection (e.g. CodeView).
    /// The widget draws its own selection highlights; TextFlow skips it in draw_selection.
    WidgetText {
        /// The widget's draw area (queried at event time for its rect)
        area: Area,
        /// Start index in accumulated text buffer
        text_start: usize,
        /// Length of the widget's text in the accumulated buffer
        text_len: usize,
    },
}

/// A tracked run or object in an aligned table cell: its segment, and an
/// aligned area at its first row with that row's draw-time position.
/// Whole cells shown selected (see [`TextFlow::set_cell_selection`]): in
/// the `table`th table the flow draws (from zero), its `rows` (zero the
/// header) and `columns`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellSelection {
    pub table: usize,
    pub rows: std::ops::Range<usize>,
    pub columns: std::ops::Range<usize>,
}

struct CellAnchor {
    segment: usize,
    area: Area,
    drawn: DVec2,
}

/// The run's layout with its rows where they were drawn. A row after the first starts on the
/// turtle's next line, below anything taller than the text on the first row's line (a picture,
/// a display formula), where the layout put it at the text's own pitch. The selection, the
/// caret and the page-break bands read the run's rows, so they take these. `row_tops` holds
/// each row's drawn top; a run drawn as one walk moves no row.
fn rows_as_drawn(text: Rc<LaidoutText>, row_tops: &[f64], font_scale: f32) -> Rc<LaidoutText> {
    if text.rows.len() < 2 || row_tops.len() != text.rows.len() || font_scale <= 0.0 {
        return text;
    }
    let top = |row: &LaidoutRow| f64::from((row.origin_in_lpxs.y - row.ascender_in_lpxs) * font_scale);
    let first = row_tops[0] - top(&text.rows[0]);
    let moved: Vec<f32> = text
        .rows
        .iter()
        .zip(row_tops)
        .map(|(row, drawn)| ((drawn - first - top(row)) / f64::from(font_scale)) as f32)
        .collect();
    if moved.iter().all(|dy| dy.abs() < 0.01) {
        return text;
    }
    let mut text = (*text).clone();
    for (row, dy) in text.rows.iter_mut().zip(&moved) {
        row.origin_in_lpxs.y += dy;
    }
    text.size_in_lpxs.height += moved.last().copied().unwrap_or(0.0);
    Rc::new(text)
}

/// Returns how wide the white space that `row` ends with is, with the part of it that hangs.
fn get_trailing_white_space_width_in_lpxs(row: &LaidoutRow) -> f32 {
    let white_space_start = row.text.trim_end_matches(is_hangable_white_space).len();
    row.glyphs
        .iter()
        .rev()
        .take_while(|glyph| glyph.cluster >= white_space_start && glyph.cluster < row.text.len())
        .map(|glyph| glyph.advance_in_lpxs())
        .sum()
}

/// Notes a run's first row as an aligned area, which the cell's alignment
/// moves with the run's text.
fn anchor_run(cx: &mut Cx2d, anchor: &mut Option<(Area, DVec2)>, rect: Rect) {
    if anchor.is_none() {
        let mut area = Area::Empty;
        cx.add_aligned_rect_area(&mut area, rect);
        *anchor = Some((area, rect.pos));
    }
}

/// Tracks all segments during drawing for selection support
#[derive(Default)]
pub struct SelectionTracker {
    /// All segments in draw order
    pub segments: Vec<SelectionSegment>,
    /// Accumulated text content (for copy operations)
    pub text: String,
}

impl SelectionTracker {
    pub fn clear(&mut self) {
        self.segments.clear();
        self.text.clear();
    }

    pub fn push_text(
        &mut self,
        laidout_text: Rc<LaidoutText>,
        origin: DVec2,
        font_scale: f32,
        text: &str,
    ) {
        let text_start = self.text.len();
        self.text.push_str(text);
        self.segments.push(SelectionSegment::Text {
            laidout_text,
            origin,
            font_scale,
            text_start,
        });
    }

    pub fn push_gap(&mut self, rect: Rect) {
        let text_start = self.text.len();
        // Use object replacement character for gaps
        self.text.push('\u{FFFC}');
        self.segments
            .push(SelectionSegment::Gap { rect, text_start });
    }

    /// Push a child widget's text content as a selectable segment.
    /// The text is stored in the accumulated buffer so it participates in
    /// copy and char-index mapping. The widget draws its own selection highlights.
    pub fn push_widget_text(&mut self, area: Area, text: &str) {
        let text_start = self.text.len();
        let text_len = text.len();
        self.text.push_str(text);
        self.segments.push(SelectionSegment::WidgetText {
            area,
            text_start,
            text_len,
        });
    }

    pub fn push_newline(&mut self) {
        self.text.push('\n');
    }

    /// Separates a table row's cells in the text, as copying a table gives them.
    pub fn push_cell_break(&mut self) {
        self.text.push('\t');
    }

    pub fn total_len(&self) -> usize {
        self.text.len()
    }

    /// UTF-8 byte range of the Unicode word (or punctuation/space segment)
    /// under the cursor. Use the complete selection stream so styling changes
    /// in the middle of a word do not split the selection.
    fn word_range(&self, index: usize) -> (usize, usize) {
        let index = index.min(self.text.len().saturating_sub(1));
        self.text.split_word_bound_indices()
            .find_map(|(start, word)| {
                let end = start + word.len();
                (index < end).then_some((start, end))
            })
            .unwrap_or((0, 0))
    }

    /// Find character index from screen point.
    /// `cx` is needed to query widget areas for WidgetText segments.
    /// `shift` is how far the flow moved since it was drawn (a parent's
    /// alignment, a list scrolled without redrawing it): the text positions
    /// were recorded at draw time, child widget areas are live.
    pub fn point_to_index(&self, cx: &Cx, point: DVec2, shift: DVec2) -> Option<usize> {
        let live = point;
        let point = point - shift;
        for segment in &self.segments {
            match segment {
                SelectionSegment::Text {
                    laidout_text,
                    origin,
                    font_scale,
                    text_start,
                } => {
                    // Convert point to layout-local coords
                    let local_point = TextPoint::new(
                        ((point.x - origin.x) / *font_scale as f64) as f32,
                        ((point.y - origin.y) / *font_scale as f64) as f32,
                    );

                    // Check if point is within text bounds
                    let size = laidout_text.size_in_lpxs;
                    if local_point.x >= 0.0
                        && local_point.x <= size.width
                        && local_point.y >= 0.0
                        && local_point.y <= size.height
                    {
                        // A wrapped run's widest line can reach across the
                        // next run on its shorter, independently aligned last line.
                        if let Some(last) = laidout_text.rows.last() {
                            if local_point.y >= last.origin_in_lpxs.y - last.ascender_in_lpxs
                                && local_point.x > last.origin_in_lpxs.x + last.width_in_lpxs
                            {
                                continue;
                            }
                        }
                        let cursor = laidout_text.point_in_lpxs_to_cursor(local_point);
                        return Some(text_start + cursor.index);
                    }
                }
                SelectionSegment::Gap { rect, text_start } => {
                    if rect.contains(point) {
                        return Some(*text_start);
                    }
                }
                SelectionSegment::WidgetText {
                    area,
                    text_start,
                    text_len,
                } => {
                    if area.is_valid(cx) {
                        let rect = area.rect(cx);
                        if rect.size.y > 0.0 && rect.contains(live) {
                            // Linear interpolation based on y position
                            let local_y = (live.y - rect.pos.y).max(0.0);
                            let fraction = (local_y / rect.size.y).min(1.0);
                            return Some(text_start + (fraction * *text_len as f64) as usize);
                        }
                    }
                }
            }
        }

        // Find nearest segment if point outside all
        self.nearest_index(cx, point, live)
    }

    /// Find the nearest character index when point is outside all segments
    fn nearest_index(&self, cx: &Cx, point: DVec2, live: DVec2) -> Option<usize> {
        let mut best: Option<(usize, (f64, f64))> = None;

        for segment in &self.segments {
            match segment {
                SelectionSegment::Text {
                    laidout_text,
                    origin,
                    font_scale,
                    text_start,
                } => {
                    // Check distance to this text segment's bounding box
                    let size = laidout_text.size_in_lpxs;
                    let rect = Rect {
                        pos: *origin,
                        size: dvec2(
                            (size.width * font_scale) as f64,
                            (size.height * font_scale) as f64,
                        ),
                    };
                    let dist = Self::point_to_rect_distance(point, rect);

                    if best.map_or(true, |(_, d)| dist < d) {
                        // Find cursor position within this segment
                        let local_point = TextPoint::new(
                            ((point.x - origin.x) / *font_scale as f64) as f32,
                            ((point.y - origin.y) / *font_scale as f64) as f32,
                        );
                        let cursor = laidout_text.point_in_lpxs_to_cursor(local_point);
                        best = Some((text_start + cursor.index, dist));
                    }
                }
                SelectionSegment::Gap { rect, text_start } => {
                    let dist = Self::point_to_rect_distance(point, *rect);
                    if best.map_or(true, |(_, d)| dist < d) {
                        best = Some((*text_start, dist));
                    }
                }
                SelectionSegment::WidgetText {
                    area,
                    text_start,
                    text_len,
                } => {
                    if area.is_valid(cx) {
                        let rect = area.rect(cx);
                        let dist = Self::point_to_rect_distance(live, rect);
                        if best.map_or(true, |(_, d)| dist < d) {
                            // Linear interpolation based on y position
                            let local_y = (live.y - rect.pos.y).max(0.0);
                            let fraction = if rect.size.y > 0.0 {
                                (local_y / rect.size.y).min(1.0)
                            } else {
                                0.0
                            };
                            best =
                                Some((text_start + (fraction * *text_len as f64) as usize, dist));
                        }
                    }
                }
            }
        }

        best.map(|(idx, _)| idx)
    }

    /// How far `point` is from `rect`, vertically then horizontally: the
    /// nearest text is on the nearest line, then the nearest along it (a
    /// point right of a table cell's text finds that cell's row).
    fn point_to_rect_distance(point: DVec2, rect: Rect) -> (f64, f64) {
        let dx = if point.x < rect.pos.x {
            rect.pos.x - point.x
        } else if point.x > rect.pos.x + rect.size.x {
            point.x - (rect.pos.x + rect.size.x)
        } else {
            0.0
        };
        let dy = if point.y < rect.pos.y {
            rect.pos.y - point.y
        } else if point.y > rect.pos.y + rect.size.y {
            point.y - (rect.pos.y + rect.size.y)
        } else {
            0.0
        };
        (dy, dx)
    }

    /// Screen-space bands for one mark: one per row the mark touches, each
    /// hanging from that row's own baseline.
    ///
    /// Not the same shape as [`SelectionTracker::selection_rects`]. A selection
    /// is a box around the words; a mark goes *under* them, so each band starts
    /// at the baseline and is `band_height` tall whatever the row's height is.
    ///
    /// The mark's range is cut down to each text segment in turn - a flow lays
    /// out one run at a time and a mark is given against the whole flow - and
    /// the run's layout then splits its piece again at every wrap, which is why
    /// a mark that crosses a line break comes back as two bands rather than one
    /// box spanning both rows.
    ///
    /// Gaps and child-widget segments are skipped: an inline image has no
    /// baseline to hang a mark from, and a child that draws its own text draws
    /// its own decorations with it.
    pub fn mark_rects(&self, mark: TextMark, band_height: f64) -> Vec<Rect> {
        let mut rects = Vec::new();
        for segment in &self.segments {
            let SelectionSegment::Text {
                laidout_text,
                origin,
                font_scale,
                text_start,
            } = segment
            else {
                continue;
            };
            let Some(range) = mark.clip_to(*text_start, laidout_text.text.len()) else {
                continue;
            };
            // A mark arrives as byte offsets a host computed against its own
            // copy of the text; a spell checker or a diff can land one inside a
            // multi-byte character, and the layout is asked for a position, not
            // a slice, so it would answer nonsense rather than panic.
            let selection = Selection {
                anchor: Cursor {
                    index: floor_char_boundary(&laidout_text.text, range.start),
                    prefer_next_row: false,
                },
                cursor: Cursor {
                    index: floor_char_boundary(&laidout_text.text, range.end),
                    prefer_next_row: false,
                },
            };
            for SelectionRect {
                rect_in_lpxs,
                ascender_in_lpxs,
            } in laidout_text.selection_rects(selection)
            {
                let band = mark_band_rect(
                    *origin,
                    dvec2(rect_in_lpxs.origin.x as f64, rect_in_lpxs.origin.y as f64),
                    rect_in_lpxs.size.width as f64,
                    ascender_in_lpxs as f64,
                    *font_scale as f64,
                    band_height,
                );
                if band.size.x > 0.0 {
                    rects.push(band);
                }
            }
        }
        rects
    }

    /// Get all selection rects for the given character range
    pub fn selection_rects(&self, start: usize, end: usize) -> Vec<Rect> {
        let mut rects = Vec::new();

        // Justified text can have one segment per word. Skip unrelated
        // segments when painting each occurrence of a search term.
        let offset = |s: &SelectionSegment| match s {
            SelectionSegment::Text { text_start, .. }
            | SelectionSegment::Gap { text_start, .. }
            | SelectionSegment::WidgetText { text_start, .. } => *text_start,
        };
        let first = self.segments.partition_point(|s| offset(s) < start).saturating_sub(1);
        for segment in &self.segments[first..] {
            if offset(segment) >= end {
                break;
            }
            match segment {
                SelectionSegment::Text {
                    laidout_text,
                    origin,
                    font_scale,
                    text_start,
                } => {
                    let seg_end = text_start + laidout_text.text.len();

                    // Check overlap
                    if end <= *text_start || start >= seg_end {
                        continue;
                    }

                    // Clamp selection to segment bounds
                    let sel_start = start.saturating_sub(*text_start);
                    let sel_end = (end - text_start).min(laidout_text.text.len());

                    let selection = Selection {
                        anchor: Cursor {
                            index: sel_start,
                            prefer_next_row: false,
                        },
                        cursor: Cursor {
                            index: sel_end,
                            prefer_next_row: false,
                        },
                    };

                    // Add a small padding to selection rects so descenders aren't cut off
                    let padding = 2.0;
                    for sel_rect in laidout_text.selection_rects(selection) {
                        rects.push(Rect {
                            pos: *origin
                                + dvec2(
                                    (sel_rect.rect_in_lpxs.origin.x * font_scale) as f64,
                                    (sel_rect.rect_in_lpxs.origin.y * font_scale) as f64 - padding,
                                ),
                            size: dvec2(
                                (sel_rect.rect_in_lpxs.size.width * font_scale) as f64,
                                (sel_rect.rect_in_lpxs.size.height * font_scale) as f64
                                    + padding * 2.0,
                            ),
                        });
                    }
                }
                SelectionSegment::Gap { rect, text_start } => {
                    // If gap is in selection range, include its rect
                    let seg_end = text_start + 1; // Gap is 1 char
                    if start < seg_end && end > *text_start {
                        rects.push(*rect);
                    }
                }
                SelectionSegment::WidgetText { .. } => {
                    // Widget draws its own selection highlights - skip here
                }
            }
        }

        rects
    }

    /// The caret's line box at flat index `index`, zero wide, in draw-time
    /// coordinates. On the boundary between two runs the left run's end is
    /// taken; where a wrap separates them, `prefer_next_row` takes the next
    /// run's start instead, as a cursor at a wrapped row's end does.
    pub fn caret_rect(&self, index: usize, prefer_next_row: bool) -> Option<Rect> {
        let mut left: Option<Rect> = None;
        for segment in &self.segments {
            let rect = match segment {
                SelectionSegment::Text {
                    laidout_text,
                    origin,
                    font_scale,
                    text_start,
                } => {
                    let end = text_start + laidout_text.text.len();
                    if index < *text_start || index > end || laidout_text.rows.is_empty() {
                        continue;
                    }
                    let cursor = Cursor {
                        index: index - text_start,
                        prefer_next_row,
                    };
                    let position = laidout_text.cursor_to_position(cursor);
                    let row = &laidout_text.rows[position.row_index];
                    let scale = *font_scale as f64;
                    let rect = Rect {
                        pos: *origin
                            + dvec2(
                                position.x_in_lpxs as f64 * scale,
                                (row.origin_in_lpxs.y - row.ascender_in_lpxs) as f64 * scale,
                            ),
                        size: dvec2(
                            0.0,
                            (row.ascender_in_lpxs - row.descender_in_lpxs) as f64 * scale,
                        ),
                    };
                    if index < end {
                        return Some(match left {
                            Some(left) if !prefer_next_row || rect.pos.y <= left.pos.y + 0.5 => left,
                            _ => rect,
                        });
                    }
                    rect
                }
                SelectionSegment::Gap { rect, text_start } => {
                    let end = text_start + '\u{FFFC}'.len_utf8();
                    if index == *text_start {
                        Rect { pos: rect.pos, size: dvec2(0.0, rect.size.y) }
                    } else if index == end {
                        Rect {
                            pos: rect.pos + dvec2(rect.size.x, 0.0),
                            size: dvec2(0.0, rect.size.y),
                        }
                    } else {
                        continue;
                    }
                }
                SelectionSegment::WidgetText { .. } => continue,
            };
            match left {
                // Two runs meet at `index`: the left one, unless a wrap
                // between them and the caret prefers the next row.
                Some(previous) => {
                    return Some(if prefer_next_row && rect.pos.y > previous.pos.y + 0.5 {
                        rect
                    } else {
                        previous
                    });
                }
                None => left = Some(rect),
            }
        }
        left
    }
}

// this widget has a retained and an immediate mode api
#[derive(Script, WidgetRef, WidgetSet, WidgetRegister)]
pub struct TextFlow {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[live]
    pub draw_text: DrawText,
    #[live]
    pub text_style_normal: TextStyle,
    #[live]
    pub text_style_italic: TextStyle,
    #[live]
    pub text_style_bold: TextStyle,
    #[live]
    pub text_style_bold_italic: TextStyle,
    #[live]
    pub text_style_fixed: TextStyle,
    #[live]
    pub text_style_serif: TextStyle,
    #[live]
    pub text_style_serif_bold: TextStyle,
    #[live]
    pub text_style_serif_italic: TextStyle,
    #[live]
    pub text_style_serif_bold_italic: TextStyle,
    #[live]
    pub draw_block: DrawFlowBlock,

    /// The default font size used for all text if not otherwise specified.
    #[live]
    pub font_size: f32,
    /// The default font color used for all text if not otherwise specified.
    #[live]
    pub font_color: Vec4f,

    /// Maximum number of lines to display. 0 means unlimited (default).
    /// Combined with `text_overflow: Ellipsis`, truncated text shows "…".
    #[live(0usize)]
    pub max_lines: usize,
    /// Controls how text overflow is handled when text exceeds the container.
    #[live]
    pub text_overflow: TextOverflow,
    #[walk]
    walk: Walk,

    #[rust]
    area_stack: SmallVec<[Area; 4]>,
    #[rust]
    pub font_sizes: SmallVec<[f32; 8]>,
    /// Per-run vertical baseline shifts, in multiples of the run's font size.
    /// Positive values shift glyphs down; negative values shift them up.
    /// Used to render `<sub>` / `<sup>` at a raised or lowered baseline.
    #[rust]
    pub y_shift_scales: SmallVec<[f32; 4]>,
    #[rust]
    pub font_colors: SmallVec<[Vec4f; 8]>,
    /// Font colors that marked text takes over `font_colors`, from an element whose own color a mark can hide,
    /// like a link.
    #[rust]
    pub mark_font_colors: SmallVec<[Vec4f; 2]>,
    #[rust]
    pub highlight_colors: SmallVec<[Option<Vec4f>; 8]>,
    #[rust]
    pub serif: StackCounter,
    /// Set at the start of a paragraph. A hard break ends its final row.
    #[rust]
    pub align: TextFlowAlign,
    #[rust]
    pending_row: PendingRow,
    #[rust]
    pub bold: StackCounter,
    #[rust]
    pub italic: StackCounter,
    #[rust]
    pub fixed: StackCounter,
    #[rust]
    pub underline: StackCounter,
    #[rust]
    pub strikethrough: StackCounter,
    #[rust]
    pub inline_code: StackCounter,
    /// How many `<mark>`s we're in. Marked text goes in a box like inline code's, with a mark's look.
    /// Marked code stays in its code box, which the mark colors.
    #[rust]
    pub mark: StackCounter,
    #[rust]
    pub code_block: StackCounter,

    /// (Ascender, descender) in ems per style slot, probed lazily via a tiny layout call. Used to
    /// baseline-align mixed runs: a 0.85x inline-code run must sit ON the
    /// line's baseline, not hang from its top.
    #[rust]
    style_metrics_em: [Option<(f32, f32)>; STYLE_COUNT],
    #[rust]
    pub item_counter: u64,
    #[rust]
    pub first_thing_on_a_line: bool,
    /// Number of visual lines drawn so far (across all text runs).
    /// Used for widget-level `max_lines` tracking in rich text.
    #[rust]
    lines_drawn: usize,
    /// Latched once content has been dropped: either a run needed a new visual
    /// line and the `max_lines` budget had none, or the layouter cut a run
    /// short. Gates every later draw. A full budget alone does not latch it —
    /// the last allowed line stays open to runs that continue it.
    #[rust]
    content_truncated: bool,
    /// How many of the blocks we skipped after the content got cut haven't ended yet.
    #[rust]
    skipped_block_depth: usize,
    /// Turtle y position where the most recent text run ended, identifying the
    /// visual line that run last occupied. A later run landing on a different
    /// row means something other than a text run opened that row. NaN until
    /// the first run of a draw pass.
    #[rust]
    last_row_y: f64,
    /// What the line breaking rules see before the next run, if it continues the current line.
    #[rust]
    pub line_break_before: PrecedingContext,
    /// Whether the last run kept room on its row for the next run's first unit.
    #[rust]
    is_start_reserved: bool,
    /// Whether that room includes the margin and padding of the code box or mark the unit starts.
    #[rust]
    is_start_reserved_for_inline_code: bool,
    #[rust]
    line_break_after: FollowingContext,
    #[rust]
    trailing_glue_width_in_lpxs: f32,
    #[rust]
    is_trailing_glue_in_inline_code: bool,
    /// The room that what follows the inline content we hold needs on its row.
    #[rust]
    following_room_in_lpxs: f32,
    /// What Html needs to find what follows a widget's runs, which it does at the first one.
    #[rust]
    pending_text_after_run: Option<PendingTextAfterRun>,
    /// What Html gives us to find the room that what follows our runs needs, for the draw it's doing.
    #[rust]
    following_room_finder: Option<FollowingRoomFinder>,
    /// Where what follows our next runs starts, which we find the room for once one ends on the last line.
    #[rust]
    pending_following_room: Option<PendingFollowingRoom>,
    /// The ellipsis width in each text style, with the font family and generation we measured it in.
    #[rust]
    ellipsis_widths_in_ems: Cell<[Option<(FontFamilyId, u64, f32)>; STYLE_COUNT]>,
    #[rust]
    inline_content_start_pos: DVec2,
    #[rust]
    inline_align_start: Option<(usize, usize)>,
    #[rust]
    was_text_drawn_in_inline_content: bool,
    #[rust]
    is_holding_inline_content: bool,
    /// Whether we turned wrapping off for the inline content we hold, which its runs turn back on.
    #[rust]
    is_wrap_off_for_inline_content: bool,
    /// Where the first run that ran past its row's edge in the inline content we hold starts,
    /// less the white space the run before it ends with.
    #[rust]
    overrun_start_x: Option<f64>,
    /// Where the last run ended and how it was laid out, while `max_lines` is set.
    #[rust]
    last_run_end: Option<(DVec2, Rc<LaidoutText>)>,
    /// The empty space after our content on its last line, which is absolute while we draw
    /// and relative to our area once we've ended.
    #[rust]
    last_line_free_space: Option<Rect>,

    #[rust]
    pub areas_tracker: RectAreasTracker,

    #[layout]
    layout: Layout,

    #[live]
    quote_layout: Layout,
    #[live]
    quote_walk: Walk,
    #[live]
    code_layout: Layout,
    #[live]
    code_walk: Walk,
    #[live]
    sep_walk: Walk,
    #[live]
    list_item_layout: Layout,
    #[live]
    list_item_walk: Walk,
    /// The spacing (in pixels) between the list item marker and the content text.
    #[live(5.0)]
    list_item_marker_pad: f64,
    #[live]
    table_walk: Walk,
    #[live]
    table_layout: Layout,
    #[live]
    table_row_walk: Walk,
    #[live]
    table_row_layout: Layout,
    #[live]
    table_cell_layout: Layout,
    /// The column count of the table we're directly in. It's 0 in a table's cells, where white space is content.
    #[rust]
    pub table_num_columns: usize,
    /// The column counts of the tables whose cells we're in, outermost first.
    #[rust]
    outer_table_num_columns: Vec<usize>,
    /// Horizontal alignment of the currently active table cell, which its
    /// turtle applies to each of its rows. Set by `begin_table_cell`, cleared
    /// by `end_table_cell`. Outside a cell it is always 0.0 (left).
    #[rust]
    pub cell_text_align_x: f64,
    /// The tracked runs of the aligned cell being drawn, with where each
    /// was drawn, until the cell aligns them.
    #[rust]
    cell_anchors: Vec<CellAnchor>,
    /// The table rows drawn (top and bottom, draw-time), while the flow
    /// tracks its text: a page break does not cut them.
    #[rust]
    table_rows: Vec<std::ops::Range<f64>>,
    #[rust]
    pub in_table_header: bool,
    #[rust]
    table_row_cell_rects: Vec<Rect>,
    #[rust]
    table_is_first_row: bool,
    /// The cells shown selected, the tables begun in this draw, the row of
    /// the open table (zero the header), and the selected cells' rects.
    #[rust]
    cell_selection: Option<CellSelection>,
    #[rust]
    tables_begun: usize,
    #[rust]
    table_row: usize,
    #[rust]
    cell_washes: Vec<Rect>,
    /// The row each table we're in has open, whose cells all start on its first line.
    #[rust]
    open_table_rows: SmallVec<[Option<TableRowLines>; 2]>,
    /// Per open row, innermost last: the ground a header row began (`None` for a body row).
    /// A row ends the way it began, whatever a cell or a table nested in one began meanwhile.
    #[rust]
    open_row_grounds: SmallVec<[Option<Area>; 2]>,
    #[live]
    pub inline_code_padding: Inset,
    #[live]
    pub inline_code_margin: Inset,
    /// The room between marked text and the edges of its mark, like `inline_code_padding` for code.
    #[live]
    pub mark_padding: Inset,
    /// The room around a mark, like `inline_code_margin` for code.
    #[live]
    pub mark_margin: Inset,
    /// The color of marked text that has no color of its own, like a link's has. `None` leaves it `font_color`.
    #[live]
    pub mark_text_color: Option<Vec4f>,
    /// The text of the element whose widget Html is drawing, when there's more to it than plain text,
    /// until the widget leaves drawing it to Html (see [`Self::draw_label`]).
    #[rust]
    html_label: Option<String>,
    /// The widgets that left drawing their labels to Html, which is drawing those now, innermost last.
    #[rust]
    open_widgets: Vec<OpenWidget>,
    /// Whether the next run we draw shares its box with the one after it, while Html draws a label in a box.
    #[rust]
    is_box_shared_with_next_run: bool,
    /// The end of the box of the last run we drew, while it waits for the next part of the box to join it.
    #[rust]
    open_box_end: Option<OpenBoxEnd>,
    /// Font-size scale for fixed/code runs relative to the surrounding text.
    #[live(0.85)]
    pub fixed_font_size_scale: f64,
    #[live(Inset{top:0.5,bottom:0.5,left:0.0,right:0.0})]
    pub heading_margin: Inset,
    #[live(Inset{top:0.5,bottom:0.5,left:0.0,right:0.0})]
    pub paragraph_margin: Inset,
    /// Collapses block margins like CSS does: neighboring ones share the larger one, and none
    /// are added at the start or end of the flow, a list item, a quote, a code block or a table cell.
    #[live(false)]
    pub collapse_block_margins: bool,
    /// The collapsed block margin that's applied right before the next content is drawn.
    #[rust]
    pending_block_margin: f64,
    /// The last block margin we applied, and where the turtle was after it.
    #[rust]
    applied_block_margin: Option<(f64, DVec2)>,
    /// Whether no content has been drawn yet in the current flow, list item (past its marker), quote, code block or table cell.
    #[rust]
    is_at_block_start: bool,

    #[rust]
    area: Area,
    #[rust]
    draw_state: DrawStateWrap<DrawState>,
    #[rust(Some(Default::default()))]
    items: Option<ComponentMap<LiveId, (WidgetRef, LiveId)>>,
    #[rust]
    templates: ComponentMap<LiveId, ScriptObjectRef>,

    #[live]
    pub draw_selection: DrawColor,

    /// The wash under found text (a [`TextMarkKind::Match`] mark).
    #[live]
    pub draw_match: DrawTextMatch,

    #[live]
    pub draw_mark: DrawTextMark,

    /// The marked spans this flow is showing, over the text it accumulates as
    /// it draws (the same offsets [`TextFlow::get_full_text`] returns).
    #[rust]
    marks: TextMarkSet,

    /// Enable text selection
    #[live(false)]
    pub selectable: bool,

    /// The host owns the selection: the flow tracks its text and draws the
    /// selection the host sets ([`TextFlow::set_selection`]) as `selectable`
    /// does, but takes no presses or key focus for it. For an editor that
    /// hit-tests the flow and keeps its own caret.
    #[live(false)]
    pub host_selection: bool,

    /// Selection anchor (start) character index
    #[rust]
    selection_anchor: usize,

    /// Selection cursor (end) character index
    #[rust]
    selection_cursor: usize,

    /// Selection tracker (only populated when selectable)
    #[rust]
    selection_tracker: SelectionTracker,

    /// Child widgets participating in selection, with their text ranges.
    /// Kept separate from the tracker so it only holds Areas, not WidgetRefs.
    #[rust]
    widget_text_entries: Vec<(WidgetRef, usize, usize)>,

    /// Original word range while extending a double-click selection.
    #[rust]
    selection_word_anchor: Option<(usize, usize)>,

    /// Where the flow's area was when it was drawn (see `shift`).
    #[rust]
    drawn_pos: DVec2,

    /// Whether currently dragging to select
    #[rust]
    is_selecting: bool,

    // Streaming text animation fields
    #[rust]
    next_frame: NextFrame,
    /// The wipe that fades streamed text in (see `StreamWipe`).
    #[rust]
    wipe: StreamWipe,
    /// Number of chars over which the wipe's edge fades; match the
    /// `get_color` of the text style that reads `total_chars`.
    #[live(50.0)]
    pub fade_chars: f32,
}

/// The streamed-text wipe: an edge (`front`, in chars) that the text's
/// `get_color` fades against (`total_chars`). Driven by frame time, it always
/// runs to its end state -- every drawn char fully shown -- and then asks for
/// no more frames, whether or not more text is coming. New text finishes the
/// previous wipe at once and starts its own, so a char is fully shown within
/// `WIPE_SECS` of being drawn (or sooner, when more text follows).
#[derive(Clone, Copy, Debug, Default)]
pub struct StreamWipe {
    /// A streamed text uses the wipe; a plain one is never touched.
    active: bool,
    front: f32,
    drawn: f32,
    speed: f32,
    last: f64,
}

impl StreamWipe {
    pub const WIPE_SECS: f32 = 0.12;

    pub fn reset(&mut self) {
        *self = StreamWipe { active: true, ..Default::default() };
    }

    pub fn start(&mut self) {
        self.active = true;
    }

    pub fn front(&self) -> f32 {
        self.front
    }

    pub fn done(&self, fade: f32) -> bool {
        !self.active || self.front >= self.drawn + fade
    }

    /// The text was drawn with `chars` chars. True while the wipe needs
    /// frames (and `front` must be applied to the drawn text).
    pub fn drawn(&mut self, chars: f32, fade: f32) -> bool {
        if !self.active {
            return false;
        }
        if chars > self.drawn {
            // What was there already finishes now; the new part wipes in.
            self.front = self.front.max(self.drawn + fade);
            self.drawn = chars;
            self.speed = ((self.drawn + fade - self.front) / Self::WIPE_SECS).max(fade / Self::WIPE_SECS);
        } else if chars < self.drawn {
            self.drawn = chars;
            self.front = self.front.min(chars + fade);
        }
        !self.done(fade)
    }

    /// One frame at `time` seconds. True while more frames are needed.
    pub fn frame(&mut self, time: f64, fade: f32) -> bool {
        let dt = if self.last > 0.0 { (time - self.last).clamp(0.0, 0.1) as f32 } else { 1.0 / 60.0 };
        self.last = time;
        if self.done(fade) {
            return false;
        }
        self.front = (self.front + self.speed * dt).min(self.drawn + fade);
        !self.done(fade)
    }
}

impl TextFlow {
    fn apply_template(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        id: LiveId,
        template_obj: ScriptObject,
    ) {
        // Root the template object
        let template_ref = vm.new_object_ref(template_obj);
        self.templates.insert(id, template_ref);
        // Apply to existing items with matching template
        let template_value: ScriptValue = template_obj.into();
        for (node, templ_id) in self.items.as_mut().unwrap().values_mut() {
            if *templ_id == id {
                node.script_apply(vm, apply, scope, template_value);
            }
        }
    }

    /// Whether the `max_lines` budget is spent, so any further inline content
    /// would render past the line allowance.
    ///
    /// Text drawn through [`Self::draw_text`] honours this automatically.
    /// Callers that draw child widgets straight into the turtle — link pills,
    /// images, fold buttons — bypass that path and must consult this first.
    pub fn is_content_truncated(&self) -> bool {
        self.content_truncated
    }

    /// Prepares the turtle for inline content we don't lay out ourselves. Pair it with [`Self::end_inline_content`].
    ///
    /// Content starting on the last allowed line gets a clip so we can hide it, and with Ellipsis so does content
    /// that could wrap onto it. On the last line we turn wrapping off too, so it can't move to a row we don't have.
    pub fn begin_inline_content(&mut self, cx: &mut Cx2d) -> Option<InlineContentHold> {
        let is_budget_spent = self.max_lines > 0 && self.lines_drawn >= self.max_lines;
        // A new line past the budget can't hold anything, e.g., right after a list or quote ends.
        if is_budget_spent && self.collapse_block_margins && self.is_at_new_line_start(cx) {
            self.content_truncated = true;
            return None;
        }
        self.flush_block_margin(cx);
        self.inline_content_start_pos = cx.turtle().pos();
        self.inline_align_start = self.aligns_rows(cx).then(|| (cx.align_list_len(), self.selection_tracker.segments.len()));
        self.was_text_drawn_in_inline_content = false;
        if self.max_lines == 0 {
            return None;
        }
        // The row the content starts on costs a line too when nothing charged it yet, like a list item's marker row.
        let lines_drawn = self.lines_drawn + self.is_on_new_row(cx) as usize;
        // Content that can wrap onto the last line gets the clip too, so we can hide it there.
        let can_reach_last_line = self.text_overflow == TextOverflow::Ellipsis && lines_drawn + 1 >= self.max_lines;
        if lines_drawn < self.max_lines && !can_reach_last_line {
            return None;
        }
        let is_wrap_off =
            lines_drawn >= self.max_lines && matches!(cx.turtle().layout().flow, Flow::Right { wrap: true, .. });
        if is_wrap_off {
            cx.turtle_mut().set_flow_wrap(false);
        }
        self.is_holding_inline_content = true;
        self.is_wrap_off_for_inline_content = is_wrap_off;
        self.overrun_start_x = None;
        // A covering rect, so the clip is a no-op unless the content overruns
        // and end_inline_content shrinks it.
        let clip_index = cx.push_clip_rect_tracked(Rect {
            pos: dvec2(-1e7, -1e7),
            size: dvec2(2e7, 2e7),
        });
        Some(InlineContentHold {
            clip_index,
            start_x: self.inline_content_start_pos.x,
        })
    }

    /// Whether the turtle is at the left edge of its row, so the next thing drawn opens a new visual line.
    fn is_at_row_start(cx: &Cx2d) -> bool {
        cx.turtle().pos().x - cx.turtle().inner_rect().pos.x <= 0.5
    }

    /// Whether the turtle is past the right edge of its row, after content that didn't fit there.
    fn is_past_row_end(cx: &Cx2d) -> bool {
        cx.turtle().pos().x > Self::get_row_end(cx) + 0.5
    }

    /// Returns where the turtle's rows end on the right, which is NaN when they have no width.
    fn get_row_end(cx: &Cx2d) -> f64 {
        let inner = cx.turtle().inner_rect();
        inner.pos.x + inner.size.x
    }

    fn aligns_rows(&self, cx: &Cx2d) -> bool {
        self.align != TextFlowAlign::Left && self.cell_text_align_x == 0.0
            && Self::get_row_end(cx).is_finite() && self.draw_text.font_scale > 0.0
    }

    /// Whether the turtle is on another row than the one the last item we charged ended on.
    fn is_on_new_row(&self, cx: &Cx2d) -> bool {
        self.last_row_y.is_nan() || (cx.turtle().pos().y - self.last_row_y).abs() > 0.5
    }

    /// Whether the turtle is at the start of a row we haven't charged, so the next thing drawn opens a new line.
    fn is_at_new_line_start(&self, cx: &Cx2d) -> bool {
        Self::is_at_row_start(cx) && self.is_on_new_row(cx)
    }

    /// Whether the inline content since [`Self::begin_inline_content`] drew no runs and ends on the last line
    /// `max_lines` allows, so what follows it decides if it ends with the ellipsis.
    pub(crate) fn is_atomic_inline_content_on_last_line(&self, cx: &Cx2d) -> bool {
        !self.was_text_drawn_in_inline_content
            && self.has_ellipsis_at_max_lines()
            && self.lines_drawn + self.has_left_uncharged_row(cx) as usize + self.is_on_new_row(cx) as usize
                == self.max_lines
    }

    /// Whether the inline content since [`Self::begin_inline_content`] drew no runs and wrapped off the row
    /// it started on, which nothing charged yet, like a list item's marker row.
    fn has_left_uncharged_row(&self, cx: &Cx2d) -> bool {
        let start_y = self.inline_content_start_pos.y;
        !self.was_text_drawn_in_inline_content
            && (self.last_row_y.is_nan() || (start_y - self.last_row_y).abs() > 0.5)
            && (cx.turtle().pos().y - start_y).abs() > 0.5
    }

    /// Returns how wide the white space is that the last run ends with, when it ended at `pos`.
    fn get_white_space_width_before(&self, pos: DVec2) -> f64 {
        self.last_run_end.as_ref().filter(|(end, _)| *end == pos).map_or(0.0, |(_, run)| {
            (get_trailing_white_space_width_in_lpxs(run.rows.last().unwrap()) * self.draw_text.font_scale) as f64
        })
    }

    /// The block-start state that `end_inline_widget` puts back if a widget draws nothing.
    pub(crate) fn block_start_state(&self) -> (bool, f64) {
        (self.is_at_block_start, self.pending_block_margin)
    }

    /// Counts a drawn inline widget as content on its line. If it drew nothing, the block
    /// start (and pending margin) that `begin_inline_content` used up are put back.
    pub(crate) fn end_inline_widget(&mut self, cx: &Cx2d, block_start_state: (bool, f64)) {
        if cx.turtle().pos() != self.inline_content_start_pos {
            self.track_last_line_end(cx);
        }
        if !self.collapse_block_margins {
            return;
        }
        if cx.turtle().pos() != self.inline_content_start_pos {
            self.first_thing_on_a_line = false;
        } else if block_start_state.0 {
            (self.is_at_block_start, self.pending_block_margin) = block_start_state;
        }
    }

    /// Tracks `area` of an inline widget without text, like an image, so the widget it's in, like a link, gets the
    /// clicks on it. If it drew text instead, that's tracked already.
    pub(crate) fn track_inline_widget(&mut self, cx: &mut Cx2d, area: Area) {
        if !self.was_text_drawn_in_inline_content && cx.turtle().pos() != self.inline_content_start_pos {
            let rect = area.rect(cx);
            self.areas_tracker.track_rect(cx, rect);
        }
    }

    /// Ends inline content begun with [`Self::begin_inline_content`] and charges it to the line budget.
    ///
    /// When held content overruns the last allowed line, or leaves no room there for what follows, we end the
    /// flow with an ellipsis and hide the content past it. `TextOverflow::Clip` hides it without an ellipsis.
    pub fn end_inline_content(&mut self, cx: &mut Cx2d, hold: Option<InlineContentHold>) {
        if !self.was_text_drawn_in_inline_content {
            // The room the run before kept was for runs, so it's gone after content that draws none.
            self.is_start_reserved = false;
            // Content that moved the turtle without drawing text through us, like a pill or an
            // image, is atomic: a line can break on either side of it.
            if cx.turtle().pos() != self.inline_content_start_pos {
                self.line_break_before = PrecedingContext::AFTER_ATOMIC_INLINE;
                if let Some((start, segment)) = self.inline_align_start.take() {
                    let pos = cx.turtle().pos();
                    if self.pending_row.y != pos.y {
                        self.pending_row.finish(cx, &mut self.selection_tracker, true);
                    }
                    self.pending_row.align = self.align;
                    self.pending_row.right = Self::get_row_end(cx);
                    self.pending_row.y = pos.y;
                    self.pending_row.spans.push(RowSpan {
                        entries: start..cx.align_list_len(),
                        segment: (segment < self.selection_tracker.segments.len()).then_some(segment),
                        row: 0,
                        end_x: pos.x,
                        gap: 0.0,
                        trailing: 0.0,
                    });
                }
                self.close_open_box_end(cx);
            }
        }
        if self.max_lines > 0 && self.has_left_uncharged_row(cx) {
            self.lines_drawn += 1;
        }
        let Some(hold) = hold else {
            self.track_inline_content(cx);
            return;
        };
        self.is_holding_inline_content = false;
        let was_wrap_off = std::mem::take(&mut self.is_wrap_off_for_inline_content);
        let following_room = (std::mem::take(&mut self.following_room_in_lpxs) * self.draw_text.font_scale) as f64;
        // The turtle can end past the edge after text that fits, like after a hanging space, so runs tell us.
        let overrun_start_x = if self.was_text_drawn_in_inline_content {
            self.overrun_start_x.take()
        } else {
            Self::is_past_row_end(cx)
                .then(|| hold.start_x - self.get_white_space_width_before(self.inline_content_start_pos))
        };
        let overran = overrun_start_x.is_some();
        self.charge_inline_content(cx, overran);

        let pos = cx.turtle().pos();
        let inner = cx.turtle().inner_rect();
        let right = inner.pos.x + inner.size.x;
        let is_on_one_row = (pos.y - self.inline_content_start_pos.y).abs() <= 0.5;
        // Text that wrapped onto this row already ended with its own ellipsis where it could.
        let can_hide = is_on_one_row || !self.was_text_drawn_in_inline_content;
        let is_cut_after = following_room > 0.0 && pos.x + following_room > right;
        let has_ellipsis = self.text_overflow == TextOverflow::Ellipsis;
        let ellipsis_x = if self.lines_drawn == self.max_lines && can_hide && (overran || is_cut_after) {
            let ellipsis_width = if has_ellipsis {
                (self.measure_ellipsis_in_lpxs(cx, self.get_run_style()) * self.draw_text.font_scale) as f64
            } else {
                0.0
            };
            // The ellipsis goes right after the content if it fits there, and otherwise where the content starts,
            // or where the run that overran starts, less the white space before it that would hang at a wrap.
            let ellipsis_x = if !overran && pos.x + ellipsis_width <= right {
                pos.x
            } else if !is_on_one_row {
                inner.pos.x
            } else {
                overrun_start_x.unwrap_or(hold.start_x)
            };
            // Like text truncation, we hide whole glyphs rather than slicing one, so we hide a widget whole
            // or from the run in it that overran. When even that spot can't fit the ellipsis, we pull it left.
            Some(ellipsis_x.min(right - ellipsis_width).max(inner.pos.x))
        } else {
            None
        };
        match ellipsis_x {
            Some(ellipsis_x) if ellipsis_x < pos.x => {
                cx.update_clip_rect_at(
                    hold.clip_index,
                    Rect {
                        pos: dvec2(-1e7, -1e7),
                        size: dvec2(ellipsis_x + 1e7, 2e7),
                    },
                );
                cx.pop_clip_rect();
            }
            _ => cx.remove_clip_rect_at(hold.clip_index),
        }
        if let Some(ellipsis_x) = ellipsis_x {
            let row_y = pos.y;
            if has_ellipsis {
                // The ellipsis fits on this row, so it can't open a row the budget has no line for.
                cx.turtle_mut().move_to(dvec2(ellipsis_x, row_y));
                // A run in the content may have cut it already, which would skip our ellipsis.
                self.content_truncated = false;
                self.draw_text(cx, "…");
            }
            self.content_truncated = true;
            self.last_row_y = row_y;
        }
        if was_wrap_off {
            cx.turtle_mut().set_flow_wrap(true);
        }
    }

    /// Ends inline content for a widget whose label Html draws next. When the widget drew nothing itself, that takes
    /// back [`Self::begin_inline_content`], so the label starts like it would have without the widget.
    pub(crate) fn end_inline_content_before_label(&mut self, cx: &mut Cx2d, hold: Option<InlineContentHold>) {
        if self.was_text_drawn_in_inline_content || cx.turtle().pos() != self.inline_content_start_pos {
            self.end_inline_content(cx, hold);
            return;
        }
        if let Some(hold) = hold {
            self.is_holding_inline_content = false;
            if std::mem::take(&mut self.is_wrap_off_for_inline_content) {
                cx.turtle_mut().set_flow_wrap(true);
            }
            cx.remove_clip_rect_at(hold.clip_index);
        }
    }

    /// Charges the `max_lines` budget for inline content that TextFlow does not
    /// lay out itself: a link pill, an image, a fold button.
    ///
    /// The turtle relocates such content whole onto a fresh row when it does
    /// not fit, and that row counts against `max_lines` exactly like a row of
    /// text. Call this immediately after drawing the content. Content sharing
    /// the row of the previously charged item costs nothing, so calling it for
    /// every inline item is correct.
    ///
    /// Whether the content fits is only knowable after it is drawn — makepad
    /// has no measure-without-draw path for widgets — so content that spills
    /// past the last allowed line latches truncation to stop everything after
    /// it rather than being withdrawn.
    pub fn track_inline_content(&mut self, cx: &mut Cx2d) {
        if self.max_lines == 0 {
            return;
        }
        // Content held on the last allowed line runs past the right edge when
        // it did not fit. Nothing after it can be placed without opening a row
        // the budget cannot pay for, so the flow ends here.
        self.charge_inline_content(cx, Self::is_past_row_end(cx));
    }

    /// Charges the row the turtle is on to the `max_lines` budget, and cuts the content that follows
    /// when that's past the budget, or when the content `has_overrun` the last line.
    fn charge_inline_content(&mut self, cx: &Cx2d, has_overrun: bool) {
        if self.is_on_new_row(cx) {
            self.lines_drawn += 1;
        }
        self.last_row_y = cx.turtle().pos().y;
        if self.lines_drawn > self.max_lines || (has_overrun && self.lines_drawn == self.max_lines) {
            self.content_truncated = true;
        }
    }

    /// Sets the default font color used for all text.
    ///
    /// Does nothing if the color is unchanged.
    pub fn set_font_color(&mut self, cx: &mut Cx, color: Vec4f) {
        if self.font_color == color {
            return;
        }
        self.font_color = color;
        self.redraw(cx);
    }

    /// Sets the background color of inline code and code blocks.
    ///
    /// Does nothing if the color is unchanged.
    pub fn set_code_color(&mut self, cx: &mut Cx, color: Vec4f) {
        if self.draw_block.code_color == color {
            return;
        }
        self.draw_block.code_color = color;
        self.redraw(cx);
    }

    /// Sets the background color of quote blocks.
    ///
    /// Does nothing if the color is unchanged.
    pub fn set_quote_bg_color(&mut self, cx: &mut Cx, color: Vec4f) {
        if self.draw_block.quote_bg_color == color {
            return;
        }
        self.draw_block.quote_bg_color = color;
        self.redraw(cx);
    }
}

impl ScriptHook for TextFlow {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        // Only collect during template applies (not eval) to avoid storing temporary objects
        if !apply.is_eval() {
            if let Some(obj) = value.as_object() {
                vm.vec_with(obj, |vm, vec| {
                    for kv in vec {
                        if let Some(id) = kv.key.as_id() {
                            if let Some(template_obj) = kv.value.as_object() {
                                self.apply_template(vm, apply, scope, id, template_obj);
                            }
                        }
                    }
                });
            }
        }
    }
}

#[derive(Default)]
pub struct RectAreasTracker {
    pub areas: SmallVec<[Area; 4]>,
    /// Whether a widget claimed each of `areas`, for the ones we know (see [`Self::claim`]).
    is_claimed: SmallVec<[bool; 4]>,
    pos: usize,
    stack: SmallVec<[usize; 2]>,
}

impl RectAreasTracker {
    fn clear_stack(&mut self) {
        self.pos = 0;
        self.areas.clear();
        self.is_claimed.clear();
        self.stack.clear();
    }

    pub fn push_tracker(&mut self) {
        self.stack.push(self.pos);
    }

    // this returns the range in the area vec
    pub fn pop_tracker(&mut self) -> (usize, usize) {
        return (self.stack.pop().unwrap(), self.pos);
    }

    /// Whether a widget tracks the areas we draw now, like a link does with its label's.
    pub fn is_tracking(&self) -> bool {
        !self.stack.is_empty()
    }

    /// Returns the areas from `start` to `end` that no widget has claimed.
    pub fn get_unclaimed(&self, (start, end): (usize, usize)) -> SmallVec<[Area; 2]> {
        (start..end)
            .filter(|&index| !self.is_claimed.get(index).is_some_and(|is_claimed| *is_claimed))
            .map(|index| self.areas[index])
            .collect()
    }

    /// Like [`Self::get_unclaimed`], but also claims those areas for the widget that asks, like for a link that
    /// handles the clicks on it, so that a widget around it leaves them to it.
    pub fn claim(&mut self, (start, end): (usize, usize)) -> SmallVec<[Area; 2]> {
        let areas = self.get_unclaimed((start, end));
        if self.is_claimed.len() < end {
            self.is_claimed.resize(end, false);
        }
        self.is_claimed[start..end].fill(true);
        areas
    }

    pub fn track_rect(&mut self, cx: &mut Cx2d, rect: Rect) {
        if self.stack.len() > 0 {
            if self.pos >= self.areas.len() {
                self.areas.push(Area::Empty);
            }
            cx.add_aligned_rect_area(&mut self.areas[self.pos], rect);
            self.pos += 1;
        }
    }
}

/// Replaces `drawn_areas`, where a widget drew its text the last time, with `new_areas`, where it did now, so that
/// a press or a hover on one of them goes on. If there are fewer now, the last one stands in for the missing ones.
pub fn update_drawn_areas(cx: &mut Cx, drawn_areas: &mut SmallVec<[Area; 2]>, new_areas: SmallVec<[Area; 2]>) {
    for (index, drawn_area) in drawn_areas.iter().enumerate() {
        if let Some(new_area) = new_areas.get(index).or(new_areas.last()) {
            cx.update_area_refs(*drawn_area, *new_area);
        }
    }
    *drawn_areas = new_areas;
}

#[derive(Clone)]
pub enum DrawState {
    Begin,
    Drawing,
}

impl WidgetNode for TextFlow {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }
    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    fn area(&self) -> Area {
        self.area.area()
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.area.redraw(cx);
    }

    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        if let Some(items) = self.items.as_ref() {
            for (id, (widget, _template)) in items.iter() {
                visit(*id, widget.clone());
            }
        }
    }

    fn find_widgets_from_point(&self, cx: &Cx, point: DVec2, found: &mut dyn FnMut(&WidgetRef)) {
        if let Some(items) = self.items.as_ref() {
            for (_id, (widget, _template)) in items.iter() {
                widget.find_widgets_from_point(cx, point, found);
            }
        }
    }

    fn selection_text_len(&self) -> usize {
        self.text_len()
    }
    fn selection_point_to_char_index(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        self.selection_tracker.point_to_index(cx, abs, self.shift(cx))
    }
    fn selection_set(&mut self, anchor: usize, cursor: usize) {
        self.set_selection(anchor, cursor)
    }
    fn selection_clear(&mut self) {
        self.clear_selection()
    }
    fn selection_select_all(&mut self) {
        self.select_all()
    }
    fn selection_get_text_for_range(&self, start: usize, end: usize) -> String {
        self.get_text_for_range(start, end)
    }
    fn selection_get_full_text(&self) -> String {
        self.get_full_text()
    }
}

impl Widget for TextFlow {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Document;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
    }

    fn is_interactive(&self) -> bool {
        false
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.draw_state.begin(cx, DrawState::Begin) {
            self.begin(cx, walk);
            return DrawStep::make_step();
        }
        if let Some(_) = self.draw_state.get() {
            self.end(cx);
            self.draw_state.end();
        }
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // Handle child item events first
        for (_id, (entry, _)) in self.items.as_mut().unwrap().iter_mut() {
            entry.handle_event(cx, event, scope);
        }

        // Handle streaming animation NextFrame
        if let Some(ev) = self.next_frame.is_event(event) {
            let more = self.wipe.frame(ev.time, self.fade_chars);
            self.draw_text.set_total_chars(cx, self.wipe.front());
            self.draw_text.redraw_areas(cx);
            if more {
                self.next_frame = cx.new_next_frame();
            }
        }

        // Handle selection events when selectable (standalone mode only)
        // When inside a selectable PortalList, PortalList handles events directly
        if !self.selectable {
            return;
        }

        match event.hits(cx, self.area) {
            Hit::FingerHoverIn(_) => {
                cx.set_cursor(MouseCursor::Text);
            }
            Hit::FingerHoverOut(_) => {
                // A link or other child may just have claimed hover and set
                // its own cursor. Leaving the selectable text must not erase it.
                if event.pointer_claimed_area().is_empty() {
                    cx.set_cursor(MouseCursor::Default);
                }
            }
            Hit::FingerDown(fe) if fe.is_primary_hit() => {
                cx.set_key_focus_from_user(self.area);
                if fe.device.is_touch() {
                    cx.hide_clipboard_actions();
                }
                if let Some(idx) = self.selection_tracker.point_to_index(cx, fe.abs, self.shift(cx)) {
                    self.selection_word_anchor = if fe.tap_count == 2 {
                        let (start, end) = self.selection_tracker.word_range(idx);
                        self.set_selection(start, end);
                        Some((start, end))
                    } else {
                        self.set_selection(idx, idx);
                        None
                    };
                    self.is_selecting = true;
                    // A mouse drag selects text, so no scroller around us takes it over. A touch drag still scrolls.
                    if !fe.device.is_touch() {
                        cx.claim_finger_drag(fe.digit_id);
                    }
                    self.redraw(cx);
                }
            }
            Hit::FingerMove(fe) if self.is_selecting => {
                if let Some(idx) = self.selection_tracker.point_to_index(cx, fe.abs, self.shift(cx)) {
                    let (anchor, cursor) = if let Some((start, end)) = self.selection_word_anchor {
                        let (word_start, word_end) = self.selection_tracker.word_range(idx);
                        if idx < start {
                            (end, word_start)
                        } else if idx >= end {
                            (start, word_end)
                        } else {
                            (start, end)
                        }
                    } else {
                        (self.selection_anchor, idx)
                    };
                    if self.selection_anchor != anchor || self.selection_cursor != cursor {
                        self.set_selection(anchor, cursor);
                        self.redraw(cx);
                    }
                }
            }
            Hit::FingerUp(fe) => {
                self.is_selecting = false;
                self.selection_word_anchor = None;
                // A press taken away offers no clipboard actions.
                if fe.device.is_touch() && !fe.cancelled {
                    let has_selection = self.has_selection();
                    if has_selection {
                        let selection_rect = self.selection_clipboard_rect(cx);
                        cx.show_clipboard_actions(true, selection_rect, cx.keyboard_shift);
                    } else {
                        cx.hide_clipboard_actions();
                    }
                }
            }
            Hit::KeyFocusLost(_) => {
                self.clear_selection();
                cx.hide_clipboard_actions();
                self.redraw(cx);
            }
            Hit::TextCopy(event) => {
                let text = self.selected_text();
                if !text.is_empty() {
                    *event.response.borrow_mut() = Some(text);
                }
            }
            Hit::TextCut(event) => {
                let text = self.selected_text();
                if !text.is_empty() {
                    *event.response.borrow_mut() = Some(text);
                }
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyA,
                modifiers,
                ..
            }) if modifiers.is_edit_primary() => {
                self.select_all();
                self.redraw(cx);
            }
            _ => {}
        }
    }
}

impl TextFlow {
    pub fn begin(&mut self, cx: &mut Cx2d, walk: Walk) {
        cx.begin_turtle(walk, self.layout);
        self.draw_state.set(DrawState::Drawing);
        self.draw_block.append_to_draw_call(cx);
        self.draw_text.begin_deferred_slug_flush();
        self.clear_stacks();
        self.lines_drawn = 0;
        self.content_truncated = false;
        self.skipped_block_depth = 0;
        self.last_row_y = f64::NAN;
        self.last_run_end = None;
        self.last_line_free_space = None;
        self.is_holding_inline_content = false;
        self.is_wrap_off_for_inline_content = false;
        self.overrun_start_x = None;
        self.following_room_finder = None;
        if self.tracks_text() {
            self.selection_tracker.clear();
            self.widget_text_entries.clear();
        }
        // Always reset char_index so it doesn't accumulate across redraws.
        // Without this, char_index grows unboundedly and eventually exceeds
        // the shader default total_chars (1 000 000), causing get_color to
        // compute alpha=0 for every glyph — making text invisible.
        self.draw_text.reset_char_index();
    }

    /// The wipe has nothing left to do (or never ran).
    pub fn is_animation_idle(&self) -> bool {
        self.wipe.done(self.fade_chars)
    }

    pub fn clear_stacks(&mut self) {
        self.item_counter = 0;
        self.areas_tracker.clear_stack();
        self.bold.clear();
        self.italic.clear();
        self.fixed.clear();
        self.serif.clear();
        self.highlight_colors.clear();
        self.pending_row.spans.clear();
        self.inline_align_start = None;
        self.underline.clear();
        self.strikethrough.clear();
        self.inline_code.clear();
        self.mark.clear();
        self.code_block.clear();
        self.font_sizes.clear();
        self.y_shift_scales.clear();
        self.font_colors.clear();
        self.mark_font_colors.clear();
        self.area_stack.clear();
        self.html_label = None;
        self.open_widgets.clear();
        self.is_box_shared_with_next_run = false;
        self.open_box_end = None;
        self.mark_as_line_start();
        self.clear_line_break_after();
        self.table_num_columns = 0;
        self.outer_table_num_columns.clear();
        self.in_table_header = false;
        self.table_row_cell_rects.clear();
        self.table_is_first_row = false;
        self.open_table_rows.clear();
        self.open_row_grounds.clear();
        self.tables_begun = 0;
        self.cell_washes.clear();
        self.cell_text_align_x = 0.0;
        self.cell_anchors.clear();
        self.table_rows.clear();
        self.pending_block_margin = 0.0;
        self.applied_block_margin = None;
        self.is_at_block_start = true;
    }

    /// Marks whatever is drawn next as the first thing on its line.
    pub(crate) fn mark_as_line_start(&mut self) {
        self.first_thing_on_a_line = true;
        self.reset_line_breaking();
    }

    /// Makes line breaking start over at whatever is drawn next, as if it began a paragraph.
    pub(crate) fn reset_line_breaking(&mut self) {
        self.line_break_before = PrecedingContext::PARAGRAPH_START;
        self.is_start_reserved = false;
    }

    /// Sets what follows the runs drawn from now on in their line, until [`Self::clear_line_break_after`].
    ///
    /// That lets those runs break like the rest of their paragraph.
    /// Pass `is_trailing_glue_in_inline_code` when the glue's width includes the code box or mark it starts in.
    pub fn set_line_break_after(
        &mut self,
        line_break_after: FollowingContext,
        trailing_glue_width_in_lpxs: f32,
        is_trailing_glue_in_inline_code: bool,
    ) {
        self.line_break_after = line_break_after;
        self.trailing_glue_width_in_lpxs = trailing_glue_width_in_lpxs;
        self.is_trailing_glue_in_inline_code = is_trailing_glue_in_inline_code;
    }

    /// Like [`Self::set_line_break_after`], but `pending` finds what follows only when we lay out a run.
    pub(crate) fn set_line_break_after_lazily(&mut self, pending: PendingTextAfterRun) {
        self.pending_text_after_run = Some(pending);
    }

    /// Sets the room that what follows the inline content we hold needs on its row.
    ///
    /// On the last line `max_lines` allows, it ends with the ellipsis when it leaves less room than that.
    pub(crate) fn set_following_room(&mut self, following_room_in_lpxs: f32) {
        self.following_room_in_lpxs = following_room_in_lpxs;
    }

    /// Sets what finds the room that what follows our runs needs, until the next draw begins.
    pub(crate) fn set_following_room_finder(&mut self, finder: FollowingRoomFinder) {
        self.following_room_finder = Some(finder);
    }

    /// Like [`Self::set_following_room`], but for our next runs, and we find the room only for a run
    /// that ends on the last line `max_lines` allows.
    pub(crate) fn set_following_room_lazily(&mut self, pending: PendingFollowingRoom) {
        self.pending_following_room = Some(pending);
    }

    /// Whether the last line `max_lines` allows ends with an ellipsis when content gets cut.
    pub(crate) fn has_ellipsis_at_max_lines(&self) -> bool {
        self.max_lines > 0 && self.text_overflow == TextOverflow::Ellipsis
    }

    /// Goes back to laying out runs as if nothing followed them.
    pub fn clear_line_break_after(&mut self) {
        self.pending_text_after_run = None;
        self.pending_following_room = None;
        self.set_line_break_after(FollowingContext::END_OF_TEXT, 0.0, false);
    }

    /// Draws `label`, the text of the element whose widget Html is drawing, with all the formatting and images in it.
    /// If this returns a step, return it from `draw_walk`, and take back the label's styles once Html calls that again.
    pub fn draw_label(&mut self, cx: &mut Cx2d, label: &str) -> DrawStep {
        if self.html_label.as_deref() == Some(label) {
            self.html_label = None;
            return DrawStep::make_step();
        }
        self.draw_text(cx, label);
        DrawStep::done()
    }

    /// Sets the text of the element whose widget Html draws next, when there's more to it than plain text.
    pub(crate) fn set_html_label(&mut self, label: Option<String>) {
        self.html_label = label;
    }

    /// Whether the widget that Html is drawing hasn't left drawing its label to Html.
    pub(crate) fn has_html_label(&self) -> bool {
        self.html_label.is_some()
    }

    /// The widgets whose labels Html is drawing now, innermost last.
    pub(crate) fn open_widgets(&self) -> &[OpenWidget] {
        &self.open_widgets
    }

    /// Notes that Html draws the label of `widget` from now on, until [`Self::end_widget_label`].
    pub(crate) fn begin_widget_label(&mut self, widget: OpenWidget) {
        self.open_widgets.push(widget);
    }

    pub(crate) fn end_widget_label(&mut self, cx: &mut Cx) {
        self.open_widgets.pop();
        // The box that a widget is in itself goes on after its label.
        if !self.open_widgets.iter().any(|widget| widget.is_in_box) {
            self.close_open_box_end(cx);
        }
    }

    /// Sets whether the runs we draw from now on share their box with the run after them.
    pub(crate) fn set_is_box_shared_with_next_run(&mut self, is_shared: bool) {
        self.is_box_shared_with_next_run = is_shared;
    }

    /// Gives a box that a run left open its own end, when nothing joins it.
    fn close_open_box_end(&mut self, cx: &mut Cx) {
        if let Some(open_box_end) = self.open_box_end.take() {
            open_box_end.close(cx, &mut self.draw_block);
        }
    }

    pub fn push_size_rel_scale(&mut self, scale: f64) {
        self.font_sizes
            .push(self.font_sizes.last().unwrap_or(&self.font_size) * (scale as f32));
    }

    fn get_text_style(&self, slot: TextStyleSlot) -> &TextStyle {
        match slot {
            TextStyleSlot::Normal => &self.text_style_normal,
            TextStyleSlot::Bold => &self.text_style_bold,
            TextStyleSlot::Italic => &self.text_style_italic,
            TextStyleSlot::BoldItalic => &self.text_style_bold_italic,
            TextStyleSlot::Fixed => &self.text_style_fixed,
            TextStyleSlot::Serif => &self.text_style_serif,
            TextStyleSlot::SerifBold => &self.text_style_serif_bold,
            TextStyleSlot::SerifItalic => &self.text_style_serif_italic,
            TextStyleSlot::SerifBoldItalic => &self.text_style_serif_bold_italic,
        }
    }

    /// Returns the text style that runs in `slot` are drawn with, and our DrawText.
    ///
    /// We borrow both at once so a probe can swap the style into the DrawText instead of cloning it.
    fn get_text_style_and_draw_text(&mut self, slot: TextStyleSlot) -> (&mut TextStyle, &mut DrawText) {
        let text_style = match slot {
            TextStyleSlot::Normal => &mut self.text_style_normal,
            TextStyleSlot::Bold => &mut self.text_style_bold,
            TextStyleSlot::Italic => &mut self.text_style_italic,
            TextStyleSlot::BoldItalic => &mut self.text_style_bold_italic,
            TextStyleSlot::Fixed => &mut self.text_style_fixed,
            TextStyleSlot::Serif => &mut self.text_style_serif,
            TextStyleSlot::SerifBold => &mut self.text_style_serif_bold,
            TextStyleSlot::SerifItalic => &mut self.text_style_serif_italic,
            TextStyleSlot::SerifBoldItalic => &mut self.text_style_serif_bold_italic,
        };
        (text_style, &mut self.draw_text)
    }

    /// (Ascender, descender) in ems (descender positive) of one of the
    /// run styles, probed once via a tiny layout call and cached.
    fn style_metrics_em(&mut self, cx: &mut Cx2d, slot: TextStyleSlot) -> (f32, f32) {
        if let Some(v) = self.style_metrics_em[slot as usize] {
            return v;
        }
        const PROBE_PT: f32 = 100.0;
        let (asc_lpxs, desc_lpxs) = self
            .layout_probe(cx, slot, PROBE_PT, "Ag")
            .rows
            .first()
            .map(|row| (row.ascender_in_lpxs, -row.descender_in_lpxs))
            .unwrap_or((PROBE_PT * LPXS_PER_PT * 0.9, PROBE_PT * LPXS_PER_PT * 0.3));
        let em = (
            asc_lpxs / (PROBE_PT * LPXS_PER_PT),
            desc_lpxs / (PROBE_PT * LPXS_PER_PT),
        );
        self.style_metrics_em[slot as usize] = Some(em);
        em
    }

    /// The font size (in points) of the current line. A code or sub/superscript run
    /// pushes its own scaled size; the entry below it (or the base size) is the line's.
    pub fn line_font_size(&self) -> f32 {
        let scaled_run = self.fixed.value() > 0
            || self.y_shift_scales.last().is_some_and(|scale| *scale != 0.0);
        if scaled_run {
            self.font_sizes.iter().rev().nth(1).copied().unwrap_or(self.font_size)
        } else {
            self.font_sizes.last().copied().unwrap_or(self.font_size)
        }
    }

    /// Returns the height and baseline of a line of text in the current line's style.
    fn get_line_height_and_baseline_in_lpxs(&mut self, cx: &mut Cx2d) -> (f32, f32) {
        let line_size = self.line_font_size();
        let (line_asc, line_desc) = self.style_metrics_em(cx, TextStyleSlot::Normal);
        ((line_asc + line_desc) * line_size * LPXS_PER_PT, line_asc * line_size * LPXS_PER_PT)
    }

    /// Makes the current line at least as tall as a line of text, even with no text on it.
    fn make_line_as_tall_as_text(&mut self, cx: &mut Cx2d) {
        let (height_in_lpxs, baseline_in_lpxs) = self.get_line_height_and_baseline_in_lpxs(cx);
        let font_scale = self.draw_text.font_scale as f64;
        let height = height_in_lpxs as f64 * font_scale;
        let align_list_start = cx.align_list_len();
        let pos = cx.turtle().pos();
        let turtle = cx.turtle_mut();
        turtle.allocate_height(height);
        turtle.set_wrap_spacing((baseline_in_lpxs * (self.text_style_normal.line_spacing - 1.0)) as f64);
        cx.emit_turtle_walk_with_role(
            Rect { pos, size: dvec2(0.0, height) },
            align_list_start,
            Metrics::default(),
            Some(height),
            Some(baseline_in_lpxs as f64 * font_scale),
            RowAlignRole::Shiftable,
        );
    }

    /// Lays out a probe in the current line's own style (the normal style at the
    /// line's size), so an inline widget can read the metrics it has to line up with.
    pub fn line_probe(&mut self, cx: &mut Cx2d) -> Rc<LaidoutText> {
        let line_size = self.line_font_size();
        self.layout_probe(cx, TextStyleSlot::Normal, line_size, "Ag")
    }

    /// Returns the style our style stacks give the next run.
    fn get_run_style(&self) -> RunStyle {
        RunStyle {
            is_bold: self.bold.value() > 0,
            is_italic: self.italic.value() > 0,
            is_fixed: self.fixed.value() > 0,
            font_size: *self.font_sizes.last().unwrap_or(&self.font_size),
        }
    }

    /// Measures `text` the way a run in `style` draws it, without wrapping.
    pub(crate) fn measure_text_in_lpxs(&mut self, cx: &mut Cx2d, text: &str, style: RunStyle) -> f32 {
        self.draw_text.max_lines = 0;
        self.draw_text.text_overflow = TextOverflow::Clip;
        self.layout_probe(cx, style.get_text_style_slot(self.serif.value() > 0), style.font_size, text).size_in_lpxs.width
    }

    /// Shapes `text` the way a run in `style` draws it, and returns it with the run's font size in lpxs.
    pub(crate) fn shape_text(&self, cx: &mut Cx2d, text: &str, style: RunStyle) -> (Rc<ShapedText>, f32) {
        let shaped_text = self.get_text_style(style.get_text_style_slot(self.serif.value() > 0)).get_or_shape(cx, text);
        (shaped_text, style.font_size * LPXS_PER_PT)
    }

    /// Measures the ellipsis that a run in `style` ends with when it gets cut.
    pub(crate) fn measure_ellipsis_in_lpxs(&self, cx: &mut Cx2d, style: RunStyle) -> f32 {
        let slot = style.get_text_style_slot(self.serif.value() > 0);
        let text_style = self.get_text_style(slot);
        let font_family_id = text_style.font_family_id();
        // We read this before measuring, since measuring can load a fallback font and change it.
        let font_family_generation = cx.fonts.borrow().font_family_generation();
        let mut ellipsis_widths_in_ems = self.ellipsis_widths_in_ems.get();
        let width_in_ems = match ellipsis_widths_in_ems[slot as usize] {
            Some((measured_font_family_id, measured_generation, width_in_ems))
                if (measured_font_family_id, measured_generation) == (font_family_id, font_family_generation) =>
            {
                width_in_ems
            }
            _ => {
                let width_in_ems = text_style.get_or_shape(cx, "…").width_in_ems;
                // A font that's still on its way would change the width, so we measure again until it's here.
                if !cx.fonts.borrow().is_font_family_loading(font_family_id) {
                    ellipsis_widths_in_ems[slot as usize] = Some((font_family_id, font_family_generation, width_in_ems));
                    self.ellipsis_widths_in_ems.set(ellipsis_widths_in_ems);
                }
                width_in_ems
            }
        };
        width_in_ems * (style.font_size * LPXS_PER_PT)
    }

    /// Lays out `text` without wrapping, in the style of `slot` at `font_size`.
    fn layout_probe(
        &mut self,
        cx: &mut Cx2d,
        slot: TextStyleSlot,
        font_size: f32,
        text: &str,
    ) -> Rc<LaidoutText> {
        let (text_style, draw_text) = self.get_text_style_and_draw_text(slot);
        std::mem::swap(&mut draw_text.text_style, text_style);
        let orig_font_size = std::mem::replace(&mut draw_text.text_style.font_size, font_size);
        let probe = draw_text.layout(cx, 0.0, 0.0, None, false, Align::default(), text);
        draw_text.text_style.font_size = orig_font_size;
        std::mem::swap(&mut draw_text.text_style, text_style);
        probe
    }

    /// Measures the hyphen a run in `style` draws where a row wraps after a soft hyphen.
    pub(crate) fn measure_hyphen_in_lpxs(&mut self, cx: &mut Cx2d, style: RunStyle) -> f32 {
        let hyphen = self.get_text_style(style.get_text_style_slot(self.serif.value() > 0)).get_hyphen(cx);
        self.measure_text_in_lpxs(cx, hyphen, style)
    }

    pub fn push_size_abs_scale(&mut self, scale: f64) {
        self.font_sizes.push(self.font_size * (scale as f32));
    }

    pub fn end(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        self.draw_text.end_deferred_slug_flush(cx);

        // Draw found text and the selection before finishing the turtle,
        // then the other marks over them: a mark under a selected word must
        // stay visible.
        self.draw_found_rects(cx);
        self.draw_selection_rects(cx);
        self.draw_mark_rects(cx);

        cx.end_turtle_with_area(&mut self.area);
        self.drawn_pos = self.area.rect(cx).pos;
        self.items.as_mut().unwrap().retain_visible();
        if let Some(free_space) = &mut self.last_line_free_space {
            free_space.pos -= self.drawn_pos;
        }

        // The wipe: text drawn while it runs gets its edge, and it asks for
        // frames until it is done. A finished wipe leaves the text alone.
        if self.wipe.drawn(self.draw_text.char_index, self.fade_chars) {
            self.draw_text.set_total_chars(cx, self.wipe.front());
            self.next_frame = cx.new_next_frame();
        }
    }

    /// Returns the empty space after our content on its last line (relative to our area), where a widget drawn
    /// after us can sit, or `None` if the content ends in a box like a quote or a code block.
    pub fn last_line_free_space(&self) -> Option<Rect> {
        self.last_line_free_space
    }

    /// Notes that our content so far ends where the turtle is.
    fn track_last_line_end(&mut self, cx: &Cx2d) {
        let turtle = cx.turtle();
        let pos = turtle.pos();
        let inner = turtle.inner_rect();
        self.last_line_free_space = Some(Rect {
            pos,
            size: dvec2(inner.pos.x + inner.size.x - pos.x, turtle.row_height()),
        });
    }

    /// Streamed text: new chars wipe in. Call before drawing.
    pub fn start_streaming_animation(&mut self) {
        self.wipe.start();
    }

    /// A reused widget starts a new stream.
    pub fn reset_streaming_animation(&mut self) {
        self.wipe.reset();
    }

    /// The stream ended. The wipe finishes on its own (it never waits for
    /// this); kept so callers can say so.
    pub fn stop_streaming_animation(&mut self) {}

    /// The wipe has finished (or never ran).
    pub fn is_streaming_animation_done(&self) -> bool {
        self.is_animation_idle()
    }

    /// Reset all streaming animations (text fade).
    pub fn reset_all_streaming_animations(&mut self) {
        self.reset_streaming_animation();
    }

    /// Whether this draw pass has to record its laid-out text.
    ///
    /// Selection needs it and so do marks: both turn a byte range into rects
    /// after the glyphs are placed, and neither can do that from the drawn
    /// glyphs alone. A flow with neither pays for none of it.
    fn tracks_text(&self) -> bool {
        self.selectable || self.host_selection || !self.marks.is_empty()
    }

    /// Mark a stretch of this flow's text as wrong, doubtful or noteworthy,
    /// keeping the marks already set.
    ///
    /// `start` and `end` are byte offsets into the text the flow accumulates as
    /// it draws - what [`TextFlow::get_full_text`] returns - and may arrive
    /// either way round. The mark draws under the words themselves, so a host
    /// can say *which* word it means rather than colouring the whole block.
    ///
    /// Setting a mark makes the flow record its layout as it draws, the same
    /// work `selectable` asks for; a flow with no marks pays nothing.
    pub fn add_mark(&mut self, cx: &mut Cx, start: usize, end: usize, kind: TextMarkKind) {
        self.marks.push(TextMark::new(start, end, kind));
        self.redraw(cx);
    }

    /// Replace every mark on this flow.
    pub fn set_marks(&mut self, cx: &mut Cx, marks: impl IntoIterator<Item = TextMark>) {
        self.marks.set(marks);
        self.redraw(cx);
    }

    /// Drop every mark on this flow.
    pub fn clear_marks(&mut self, cx: &mut Cx) {
        if self.marks.clear_on_edit() {
            self.redraw(cx);
        }
    }

    /// The marks this flow is showing, in the order they were given.
    pub fn marks(&self) -> &[TextMark] {
        self.marks.as_slice()
    }

    /// Draw a mark under the words of every marked range.
    ///
    /// Overlapping marks all draw, in the order they were given, so a word
    /// flagged twice carries both squiggles rather than silently losing one.
    fn draw_mark_rects(&mut self, cx: &mut Cx2d) {
        if self.marks.is_empty() {
            return;
        }
        let band_height = self.draw_mark.band_height();
        for mark in self.marks.as_slice() {
            if mark.kind == TextMarkKind::Match {
                continue;
            }
            self.draw_mark.mark_kind = mark.kind;
            for rect in self.selection_tracker.mark_rects(*mark, band_height) {
                self.draw_mark.draw_abs(cx, rect);
            }
        }
    }

    /// Wash the text of every Match mark, the rows it covers full height.
    ///
    /// The wash's layer opens here, after the flow's blocks: a table header's
    /// or a code block's own background, drawn between the glyphs, would
    /// cover a layer opened before them. It washes over the text as the
    /// flow's selection does. A flow with no match opens none.
    fn draw_found_rects(&mut self, cx: &mut Cx2d) {
        if !self.marks.as_slice().iter().any(|mark| mark.kind == TextMarkKind::Match) {
            return;
        }
        self.draw_match.new_draw_call(cx);
        for mark in self.marks.as_slice() {
            if mark.kind == TextMarkKind::Match {
                for rect in self.selection_tracker.selection_rects(mark.start, mark.end) {
                    self.draw_match.draw_abs(cx, rect);
                }
            }
        }
    }

    /// Draw selection highlight rectangles
    fn draw_selection_rects(&mut self, cx: &mut Cx2d) {
        if !self.selectable && !self.host_selection {
            return;
        }
        for index in 0..self.cell_washes.len() {
            let rect = self.cell_washes[index];
            self.draw_selection.draw_abs(cx, rect);
        }

        let start = self.selection_anchor.min(self.selection_cursor);
        let end = self.selection_anchor.max(self.selection_cursor);

        if start == end {
            return;
        }

        for rect in self.selection_tracker.selection_rects(start, end) {
            self.draw_selection.draw_abs(cx, rect);
        }
    }

    /// Get the currently selected text
    pub fn selected_text(&self) -> String {
        if !self.selectable {
            return String::new();
        }
        let start = self.selection_anchor.min(self.selection_cursor);
        let end = self.selection_anchor.max(self.selection_cursor);
        if start == end {
            return String::new();
        }
        // Filter out object replacement characters from gaps
        self.selection_tracker
            .text
            .get(start..end)
            .unwrap_or("")
            .chars()
            .filter(|c| *c != '\u{FFFC}')
            .collect()
    }

    /// Select all text in this TextFlow
    pub fn select_all(&mut self) {
        if self.selectable {
            self.selection_word_anchor = None;
            self.selection_anchor = 0;
            self.selection_cursor = self.selection_tracker.total_len();
            for (widget, _, _) in &self.widget_text_entries {
                widget.selection_select_all();
            }
        }
    }

    /// Clear selection
    pub fn clear_selection(&mut self) {
        self.selection_word_anchor = None;
        self.selection_anchor = 0;
        self.selection_cursor = 0;
        self.is_selecting = false;
        for (widget, _, _) in &self.widget_text_entries {
            widget.selection_clear();
        }
    }

    /// Check if there is a selection
    pub fn has_selection(&self) -> bool {
        self.selectable && self.selection_anchor != self.selection_cursor
    }

    /// How far the flow moved since it was drawn: its text positions are
    /// recorded at draw time, before a parent aligns it or a list scrolls it
    /// without drawing it again.
    fn shift(&self, cx: &Cx) -> DVec2 {
        if self.area.is_valid(cx) {
            self.area.rect(cx).pos - self.drawn_pos
        } else {
            DVec2::default()
        }
    }

    /// Selection anchor rect for clipboard/action popups.
    fn selection_clipboard_rect(&self, cx: &Cx) -> Rect {
        let start = self.selection_anchor.min(self.selection_cursor);
        let end = self.selection_anchor.max(self.selection_cursor);
        let shift = self.shift(cx);
        let rects = self.selection_tracker.selection_rects(start, end);

        let mut out: Option<Rect> = None;
        for mut rect in rects {
            rect.pos += shift;
            out = Some(if let Some(acc) = out {
                let x0 = acc.pos.x.min(rect.pos.x);
                let y0 = acc.pos.y.min(rect.pos.y);
                let x1 = (acc.pos.x + acc.size.x).max(rect.pos.x + rect.size.x);
                let y1 = (acc.pos.y + acc.size.y).max(rect.pos.y + rect.size.y);
                Rect {
                    pos: dvec2(x0, y0),
                    size: dvec2((x1 - x0).max(1.0), (y1 - y0).max(1.0)),
                }
            } else {
                rect
            });
        }

        out.unwrap_or_else(|| self.area.rect(cx))
    }

    /// Set selection range (for external control, e.g., cross-TextFlow selection).
    /// Propagates sub-ranges to child WidgetText widgets so they draw their own selection.
    pub fn set_selection(&mut self, anchor: usize, cursor: usize) {
        if self.selectable || self.host_selection {
            self.selection_anchor = anchor;
            self.selection_cursor = cursor;
            self.propagate_selection_to_children();
        }
    }

    /// Shows whole cells of a table selected, washed as a selection is (a
    /// host that selects cells sets no text selection over them); None
    /// shows none. It holds until changed.
    pub fn set_cell_selection(&mut self, cells: Option<CellSelection>) {
        self.cell_selection = cells;
    }

    /// Propagate the current selection range to child widgets (e.g., CodeView).
    /// Called both from external `set_selection` and internal mouse selection handling.
    fn propagate_selection_to_children(&self) {
        let start = self.selection_anchor.min(self.selection_cursor);
        let end = self.selection_anchor.max(self.selection_cursor);

        for (widget, text_start, text_len) in &self.widget_text_entries {
            let seg_end = text_start + text_len;
            if start < seg_end && end > *text_start {
                let sub_start = start.saturating_sub(*text_start);
                let sub_end = (end - text_start).min(*text_len);
                widget.selection_set(sub_start, sub_end);
            } else {
                widget.selection_clear();
            }
        }
    }

    /// Get the full text content (for cross-boundary copy)
    pub fn get_full_text(&self) -> String {
        // Filter out object replacement characters from gaps
        self.selection_tracker
            .text
            .chars()
            .filter(|c| *c != '\u{FFFC}')
            .collect()
    }

    /// Get text for a specific character range (for cross-boundary copy)
    pub fn get_text_for_range(&self, start: usize, end: usize) -> String {
        self.selection_tracker
            .text
            .get(start..end)
            .unwrap_or("")
            .chars()
            .filter(|c| *c != '\u{FFFC}')
            .collect()
    }

    /// The caret's line box at flat index `index` of this flow's text, zero
    /// wide, in the coordinates the flow was drawn at (see
    /// [`SelectionTracker::caret_rect`]). Needs the flow to track its text.
    pub fn caret_rect(&self, index: usize, prefer_next_row: bool) -> Option<Rect> {
        self.selection_tracker.caret_rect(index, prefer_next_row)
    }

    /// The boxes flat range `start..end` of this flow's text fills, one per
    /// row it touches, in the coordinates the flow was drawn at (see
    /// [`SelectionTracker::selection_rects`]). Needs the flow to track its text.
    pub fn selection_rects(&self, start: usize, end: usize) -> Vec<Rect> {
        self.selection_tracker.selection_rects(start, end)
    }

    /// How far the flow moved since it was drawn (a scroll that did not
    /// redraw it); add it to a draw-time rect to get where it is now.
    pub fn drawn_shift(&self, cx: &Cx) -> DVec2 {
        self.shift(cx)
    }

    /// Takes a line of text's height where the next run would start and
    /// returns that place as a zero-wide rect, in draw-time coordinates: where
    /// a caret stands on a line with no text (an empty paragraph or item).
    pub fn draw_caret_anchor(&mut self, cx: &mut Cx2d) -> Rect {
        self.flush_block_margin(cx);
        let (height_in_lpxs, _) = self.get_line_height_and_baseline_in_lpxs(cx);
        let height = height_in_lpxs as f64 * self.draw_text.font_scale as f64;
        let mut pos = cx.turtle().pos();
        pos.x += self.align.offset((Self::get_row_end(cx) - pos.x).max(0.0));
        self.make_line_as_tall_as_text(cx);
        Rect {
            pos,
            size: dvec2(0.0, height),
        }
    }

    /// Holds a place in the flow's text where it drew nothing (an empty
    /// table cell): an object character a caret stands before and after, at
    /// where the next run would start, which a press near it finds.
    pub fn draw_caret_place(&mut self, cx: &mut Cx2d) {
        let rect = self.draw_caret_anchor(cx);
        self.track_object(cx, rect);
    }

    /// Holds one object character in the flow's text for something drawn in
    /// place of text (a picture): a caret stands before and after it, a press
    /// on `rect` finds it, and a selection over it covers `rect`. `rect` is
    /// where it was drawn, in this draw's coordinates.
    pub fn track_object(&mut self, cx: &mut Cx2d, rect: Rect) {
        if self.tracks_text() {
            self.selection_tracker.push_gap(rect);
            // In an aligned cell the cell's end moves it as far as it
            // aligned what it holds.
            if self.cell_text_align_x != 0.0 {
                let mut area = Area::Empty;
                cx.add_aligned_rect_area(&mut area, rect);
                let segment = self.selection_tracker.segments.len() - 1;
                self.cell_anchors.push(CellAnchor { segment, area, drawn: rect.pos });
            }
        }
    }

    /// The object (`track_object`, or a held place) drawn under `abs`: where
    /// it stands in the flow's text. Only a press on the object itself finds
    /// it, never one merely nearest to it.
    pub fn object_at(&self, cx: &Cx, abs: DVec2) -> Option<usize> {
        let point = abs - self.shift(cx);
        self.selection_tracker.segments.iter().find_map(|segment| match segment {
            SelectionSegment::Gap { rect, text_start } if rect.contains(point) => Some(*text_start),
            _ => None,
        })
    }

    /// Bands across what the flow drew last that a page break must not cut:
    /// each line of text, each object in the text (a picture, a widget, a
    /// held place) and each table row, from the flow's top, in no particular
    /// order. Empty unless the flow tracks its text.
    pub fn break_hints(&self, cx: &Cx) -> Vec<std::ops::Range<f64>> {
        let top = self.drawn_pos.y;
        let mut bands = Vec::new();
        for segment in &self.selection_tracker.segments {
            match segment {
                SelectionSegment::Text { laidout_text, origin, font_scale, .. } => {
                    let scale = *font_scale as f64;
                    for row in &laidout_text.rows {
                        let y = origin.y + (row.origin_in_lpxs.y - row.ascender_in_lpxs) as f64 * scale - top;
                        bands.push(y..y + (row.ascender_in_lpxs - row.descender_in_lpxs) as f64 * scale);
                    }
                }
                SelectionSegment::Gap { rect, .. } => bands.push(rect.pos.y - top..rect.pos.y + rect.size.y - top),
                SelectionSegment::WidgetText { area, .. } => {
                    // Where the widget is now, less how far the flow moved.
                    let rect = area.rect(cx);
                    let y = rect.pos.y - self.shift(cx).y - top;
                    bands.push(y..y + rect.size.y);
                }
            }
        }
        bands.extend(self.table_rows.iter().map(|row| row.start - top..row.end - top));
        bands
    }

    /// The text the flow tracks, as drawn (its flat indices index it), for a
    /// host that steps a caret through it. Empty unless the flow tracks text.
    pub fn tracked_text(&self) -> &str {
        &self.selection_tracker.text
    }

    /// Get the total text length
    pub fn text_len(&self) -> usize {
        self.selection_tracker.total_len()
    }

    /// Register a child widget's text content in the selection tracker.
    /// Call after drawing a child widget whose text should participate
    /// in cross-child selection (e.g. CodeView code blocks).
    /// The widget's Area is stored in the tracker for hit testing;
    /// the WidgetRef is stored separately for selection propagation.
    pub fn push_widget_text_for_selection(&mut self, widget: WidgetRef, text: &str) {
        if self.tracks_text() {
            let text_start = self.selection_tracker.text.len();
            let text_len = text.len();
            self.selection_tracker.push_widget_text(widget.area(), text);
            self.widget_text_entries
                .push((widget, text_start, text_len));
        }
    }

    pub fn begin_code(&mut self, cx: &mut Cx2d) {
        if self.skip_block_if_cut() {
            return;
        }
        self.draw_block.block_type = FlowBlockType::Code;
        let walk = self.begin_block_box(cx, self.code_walk);
        self.draw_block.begin(cx, walk, self.code_layout);
        self.area_stack.push(self.draw_block.draw_vars.area);
        self.code_block.push();
        self.mark_as_line_start();
        self.is_at_block_start = true;
    }

    pub fn end_code(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        if self.skip_end_of_skipped_block() {
            return;
        }
        // Tolerate unbalanced HTML: a stray close tag with no matching `begin_code`
        // (untrusted input, e.g. a chat message containing `</pre>`) must not panic
        // here or unbalance the turtle stack by ending a block that never began.
        let Some(area) = self.area_stack.pop() else {
            return;
        };
        self.code_block.pop();
        self.draw_block.draw_vars.area = area;
        self.draw_block.end(cx);
        self.end_block_box(cx, self.code_walk);
        self.last_line_free_space = None;
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    /// Finishes paragraph alignment before a hard break, a block boundary,
    /// or a host that needs final caret positions before ending the flow.
    pub fn finish_line(&mut self, cx: &mut Cx2d) {
        let dx = self.pending_row.finish(cx, &mut self.selection_tracker, false);
        if dx != 0.0 {
            if let Some(space) = &mut self.last_line_free_space {
                space.pos.x += dx;
                space.size.x = (space.size.x - dx).max(0.0);
            }
        }
    }

    /// Applies the pending block margin right before content is drawn,
    /// or drops it if nothing's been drawn yet in the current container.
    pub fn flush_block_margin(&mut self, cx: &mut Cx2d) {
        if !self.collapse_block_margins {
            return;
        }
        let margin = std::mem::take(&mut self.pending_block_margin);
        if self.is_at_block_start {
            self.is_at_block_start = false;
        } else if margin > 0.0 {
            // A margin right after another one collapses into it, e.g., when a link starts with a paragraph.
            let pos = cx.turtle().pos();
            let applied_margin = self.applied_block_margin.filter(|(_, end)| *end == pos).map_or(0.0, |(margin, _)| margin);
            if margin > applied_margin {
                cx.turtle_new_line_with_spacing(margin - applied_margin);
                self.applied_block_margin = Some((margin, cx.turtle().pos()));
            }
        }
    }

    /// Collapses a block's top margin into the pending one, then applies or drops it.
    fn begin_block_margin(&mut self, cx: &mut Cx2d, top: f64) {
        self.pending_block_margin = self.pending_block_margin.max(top);
        self.flush_block_margin(cx);
    }

    /// Ends a block: whatever comes next starts below it, after its bottom margin.
    fn end_block_margin(&mut self, cx: &mut Cx2d, bottom: f64) {
        self.finish_line(cx);
        cx.turtle_new_line();
        self.mark_as_line_start();
        self.is_at_block_start = false;
        self.pending_block_margin = self.pending_block_margin.max(bottom);
    }

    /// Returns the walk to begin a block box with. When collapsing,
    /// its vertical margins are handled as block margins instead.
    fn begin_block_box(&mut self, cx: &mut Cx2d, walk: Walk) -> Walk {
        self.finish_line(cx);
        if !self.collapse_block_margins {
            return walk;
        }
        // A box only lines up with a list item's marker on a baseline-aligned row,
        // so otherwise it starts on the row below the marker.
        let is_after_marker = self.is_at_block_start && !self.first_thing_on_a_line;
        if is_after_marker && !matches!(cx.turtle().flow(), Flow::Right { row_align: RowAlign::Baseline, .. }) {
            cx.turtle_new_line();
            self.mark_as_line_start();
            if self.tracks_text() {
                self.selection_tracker.push_newline();
            }
        }
        self.begin_block_margin(cx, walk.margin.top);
        Walk {
            margin: Inset { top: 0.0, bottom: 0.0, ..walk.margin },
            ..walk
        }
    }

    /// Ends a block box begun with `begin_block_box`, dropping any trailing margin inside it.
    fn end_block_box(&mut self, cx: &mut Cx2d, walk: Walk) {
        if !self.collapse_block_margins {
            return;
        }
        self.pending_block_margin = 0.0;
        self.end_block_margin(cx, walk.margin.bottom);
    }

    /// Skips a block that starts after the content got cut, so it draws nothing, and returns whether we skipped it.
    fn skip_block_if_cut(&mut self) -> bool {
        if self.content_truncated {
            self.skipped_block_depth += 1;
        }
        self.content_truncated
    }

    /// Returns whether the block that ends now is one we skipped, so we skip its end too.
    fn skip_end_of_skipped_block(&mut self) -> bool {
        if self.skipped_block_depth == 0 {
            return false;
        }
        self.skipped_block_depth -= 1;
        true
    }

    pub fn begin_list_item(&mut self, cx: &mut Cx2d, dot: &str, pad: f64) {
        self.finish_line(cx);
        if self.skip_block_if_cut() {
            return;
        }
        let fs = *self.font_sizes.last().unwrap_or(&self.font_size);
        let font_based_padding = fs as f64 * pad;

        let mut walk = self.list_item_walk;
        let mut padding = Inset {
            left: self.list_item_layout.padding.left + font_based_padding,
            ..self.list_item_layout.padding
        };
        if self.collapse_block_margins {
            // A list item doesn't draw a box, so its vertical padding acts as margin too.
            self.begin_block_margin(cx, walk.margin.top + padding.top);
            walk.margin.top = 0.0;
            walk.margin.bottom = 0.0;
            padding.top = 0.0;
            padding.bottom = 0.0;
        }
        cx.begin_turtle(walk, Layout { padding, ..self.list_item_layout });

        cx.turtle_mut()
            .move_right_down(dvec2(-font_based_padding, 0.0));

        // The marker and the item's first content run share one visual line,
        // but the padding adjustment below puts the content run back at the
        // line's left edge, where it reads as starting a line of its own. Let
        // the content run be the one that charges the line to the `max_lines`
        // budget, so a one-line list item costs one line rather than two.
        // A marker that exhausts the budget outright still truncates: only the
        // count is rolled back, never the truncation itself.
        let lines_before_marker = self.lines_drawn;
        self.draw_text(cx, dot);
        if !self.content_truncated {
            // Widgets only charge a row they see as new, so the row the marker charged has to look new to them too.
            if self.lines_drawn > lines_before_marker {
                self.last_row_y = f64::NAN;
            }
            self.lines_drawn = lines_before_marker;
        }
        TextFlow::walk_margin(cx, self.list_item_marker_pad);

        // Adjust the left padding to match the actual cursor position after the
        // bullet marker and its trailing pad, so that wrapped lines align with
        // the text after the marker rather than being over-indented.
        let actual_indent = cx.turtle().pos().x - cx.turtle().origin().x;
        cx.turtle_mut().set_padding_left(actual_indent);
        // Note: deliberately NOT pushed onto `area_stack` — `end_list_item` never pops,
        // so a push here would leak an entry per list item and let a stray close tag
        // (unbalanced HTML) pop the wrong block's area in `end_code`/`end_quote`.
        self.is_at_block_start = true;
        // The item's content breaks as a line of its own, so the marker isn't before it.
        self.reset_line_breaking();
    }

    pub fn end_list_item(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        if self.skip_end_of_skipped_block() {
            return;
        }
        cx.end_turtle();
        self.mark_as_line_start();
        if self.collapse_block_margins {
            // No box here either, so the last child's bottom margin collapses with the item's own.
            self.end_block_margin(cx, self.list_item_walk.margin.bottom + self.list_item_layout.padding.bottom);
        }
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    pub fn new_line_collapsed(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        // Nothing's been drawn in this container yet, so there's no line to end.
        // Right after a list item's marker, that keeps the block on the marker's row.
        if self.collapse_block_margins && self.is_at_block_start {
            return;
        }
        cx.turtle_new_line();
        self.mark_as_line_start();
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    /// Starts a new line using the current wrap spacing, so that the vertical
    /// gap matches the line spacing of the most recently drawn text.
    /// This is intended for `<br>` tags in HTML rendering.
    pub fn new_line_with_wrap_spacing(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        if self.content_truncated {
            return;
        }
        // Like in a browser, a line break on an empty line leaves a blank line as tall as text.
        let is_blank_line = self.first_thing_on_a_line && Self::is_at_row_start(cx);
        // A blank line past the `max_lines` budget cuts what follows, just like a run would.
        if is_blank_line && self.max_lines > 0 && self.lines_drawn >= self.max_lines && self.is_on_new_row(cx) {
            self.content_truncated = true;
            return;
        }
        self.flush_block_margin(cx);
        if is_blank_line {
            self.make_line_as_tall_as_text(cx);
            if self.max_lines > 0 {
                self.charge_inline_content(cx, false);
            }
        }
        let spacing = cx.turtle().wrap_spacing();
        cx.turtle_new_line_with_spacing(spacing);
        self.mark_as_line_start();
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    pub fn new_line_collapsed_with_spacing(&mut self, cx: &mut Cx2d, spacing: f64) {
        self.finish_line(cx);
        if self.collapse_block_margins {
            self.new_line_collapsed(cx);
            self.pending_block_margin = self.pending_block_margin.max(spacing);
            return;
        }
        cx.turtle_new_line_with_spacing(spacing);
        self.mark_as_line_start();
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    pub fn sep(&mut self, cx: &mut Cx2d) {
        if self.content_truncated {
            return;
        }
        self.draw_block.block_type = FlowBlockType::Sep;
        let walk = self.begin_block_box(cx, self.sep_walk);
        self.draw_block.draw_walk(cx, walk);
        self.end_block_box(cx, self.sep_walk);
        self.last_line_free_space = None;
    }

    pub fn begin_quote(&mut self, cx: &mut Cx2d) {
        if self.skip_block_if_cut() {
            return;
        }
        self.draw_block.block_type = FlowBlockType::Quote;
        let walk = self.begin_block_box(cx, self.quote_walk);
        self.draw_block
            .begin(cx, walk, self.quote_layout);
        self.area_stack.push(self.draw_block.draw_vars.area);
        self.mark_as_line_start();
        self.is_at_block_start = true;
    }

    pub fn end_quote(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        if self.skip_end_of_skipped_block() {
            return;
        }
        // Tolerate unbalanced HTML (see `end_code`): never panic on a stray close tag.
        let Some(area) = self.area_stack.pop() else {
            return;
        };
        self.draw_block.draw_vars.area = area;
        self.draw_block.end(cx);
        self.end_block_box(cx, self.quote_walk);
        self.last_line_free_space = None;
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    pub fn begin_table(&mut self, cx: &mut Cx2d, num_columns: usize) {
        self.tables_begun += 1;
        self.table_row = 0;
        if self.skip_block_if_cut() {
            return;
        }
        self.table_num_columns = num_columns;
        self.table_is_first_row = true;
        if self.max_lines > 0 {
            self.open_table_rows.push(None);
        }
        let walk = self.begin_block_box(cx, self.table_walk);
        cx.begin_turtle(walk, self.table_layout);
    }

    pub fn end_table(&mut self, cx: &mut Cx2d) {
        if self.skip_end_of_skipped_block() {
            return;
        }
        if self.max_lines > 0 {
            self.open_table_rows.pop();
        }
        cx.end_turtle();
        self.table_num_columns = 0;
        self.in_table_header = false;
        self.end_block_box(cx, self.table_walk);
        self.last_line_free_space = None;
        if self.tracks_text() {
            self.selection_tracker.push_newline();
        }
    }

    pub fn begin_table_header_row(&mut self, cx: &mut Cx2d) {
        self.in_table_header = true;
        self.begin_any_table_row(cx, true);
    }

    pub fn begin_table_row(&mut self, cx: &mut Cx2d) {
        self.begin_any_table_row(cx, false);
    }

    /// Begins a row with a ground (a header row) or without one.
    pub(crate) fn begin_any_table_row(&mut self, cx: &mut Cx2d, is_header: bool) {
        if self.skip_block_if_cut() {
            return;
        }
        self.table_row_cell_rects.clear();
        // Rows after the first start a line of the text.
        if !self.table_is_first_row && self.tracks_text() {
            self.selection_tracker.push_newline();
        }
        if let Some(row) = self.open_table_rows.last_mut() {
            *row = Some(TableRowLines { start_lines_drawn: self.lines_drawn, max_lines_drawn: self.lines_drawn });
        }
        if !is_header {
            self.open_row_grounds.push(None);
            cx.begin_turtle(self.table_row_walk, self.table_row_layout);
            return;
        }
        // The header's ground goes down BEFORE its cells, not after them.
        // Drawn after, it covered its own text wherever the theme's highlight
        // is opaque -- which is every style sheet the library ships. Only the
        // three base themes escaped it, by making that highlight translucent,
        // which is why the header read fine in them and was blank under every
        // style. `begin` puts the quad in the background draw group and `end`
        // sizes it to the finished row, so it cannot cover what sits on it.
        // Its border is suppressed: the per-cell pass below still draws the
        // rules, on top, where they belong.
        let border = self.draw_block.table_border_color;
        self.draw_block.block_type = FlowBlockType::TableCell;
        self.draw_block.table_border_color = Vec4f::default();
        self.draw_block.begin(cx, self.table_row_walk, self.table_row_layout);
        self.draw_block.table_border_color = border;
        self.open_row_grounds.push(Some(self.draw_block.draw_vars.area));
    }

    pub fn end_table_row(&mut self, cx: &mut Cx2d) {
        if self.skip_end_of_skipped_block() {
            return;
        }
        if let Some(row) = self.open_table_rows.last_mut().and_then(Option::take) {
            self.lines_drawn = row.max_lines_drawn;
        }
        // The rules take the finished row's height: before the row ends a
        // fitted turtle's height is NaN, and rules drawn with it never show.
        let ended = if let Some(Some(ground)) = self.open_row_grounds.pop() {
            // A code box or a nested table's header in a cell began blocks of its own since.
            self.draw_block.draw_vars.area = ground;
            self.draw_block.end(cx);
            self.draw_block.draw_vars.area.rect(cx)
        } else {
            cx.end_turtle()
        };
        self.draw_row_cell_borders(cx, ended);
        if let Some(selection) = &self.cell_selection {
            if selection.table + 1 == self.tables_begun && selection.rows.contains(&self.table_row) {
                for (column, cell) in self.table_row_cell_rects.iter().enumerate() {
                    if selection.columns.contains(&column) {
                        self.cell_washes.push(Rect { pos: dvec2(cell.pos.x, ended.pos.y), size: dvec2(cell.size.x, ended.size.y) });
                    }
                }
            }
        }
        self.table_row += 1;
        if self.tracks_text() {
            self.selection_tracker.push_newline();
            self.table_rows.push(ended.pos.y..ended.pos.y + ended.size.y);
        }
    }

    /// Draw cell borders/backgrounds after the row has been laid out,
    /// so all cells use the row's height for uniform borders.
    fn draw_row_cell_borders(&mut self, cx: &mut Cx2d, row_rect: Rect) {
        let row_height = row_rect.size.y;
        let is_first_row = self.table_is_first_row;
        let cell_count = self.table_row_cell_rects.len();
        let saved_bg = self.draw_block.table_header_bg_color;
        let transparent = Vec4f::default();
        self.draw_block.block_type = FlowBlockType::TableCell;

        for i in 0..cell_count {
            let cell_rect = self.table_row_cell_rects[i];

            // Always transparent here: a header's ground was already laid
            // down underneath its text by `begin_table_header_row`, and a
            // body row never had one. This pass is for the rules alone.
            self.draw_block.table_header_bg_color = transparent;
            self.draw_block.draw_abs(
                cx,
                Rect {
                    pos: cell_rect.pos,
                    size: dvec2(cell_rect.size.x, row_height),
                },
            );

            if is_first_row {
                self.draw_block.table_header_bg_color = transparent;
                self.draw_block.draw_abs(
                    cx,
                    Rect {
                        pos: cell_rect.pos,
                        size: dvec2(cell_rect.size.x, 1.0),
                    },
                );
            }

            if i == 0 {
                self.draw_block.table_header_bg_color = transparent;
                self.draw_block.draw_abs(
                    cx,
                    Rect {
                        pos: cell_rect.pos,
                        size: dvec2(1.0, row_height),
                    },
                );
            }
        }
        self.draw_block.table_header_bg_color = saved_bg;
        self.table_is_first_row = false;
    }

    /// Begin a table cell with horizontal alignment of its contents.
    ///
    /// `align_x` follows `Layout::align.x` semantics: 0.0 = left, 0.5 = center,
    /// 1.0 = right. For wrapped multi-row content, the whole content block is
    /// shifted by the same amount (not aligned per-row).
    pub fn begin_table_cell(&mut self, cx: &mut Cx2d, align_x: f64) {
        // Every cell of a row we draw draws its box, so the row keeps its shape after a cut.
        let is_in_drawn_row = self.skipped_block_depth == 0 && matches!(self.open_table_rows.last(), Some(Some(_)));
        if !is_in_drawn_row && self.skip_block_if_cut() {
            return;
        }
        // Cells stay apart in the text, so the end of one and the start of
        // the next are different places.
        if !self.table_row_cell_rects.is_empty() && self.tracks_text() {
            self.selection_tracker.push_cell_break();
        }
        let cell_width = if self.table_num_columns > 0 {
            cx.turtle().inner_width() / self.table_num_columns as f64
        } else {
            100.0
        };
        let walk = Walk {
            width: Size::Fixed(cell_width),
            height: Size::Fit {
                min: None,
                max: None,
            },
            ..Walk::default()
        };
        let mut layout = self.table_cell_layout;
        layout.align.x = align_x;
        cx.begin_turtle(walk, layout);
        if let Some(Some(row)) = self.open_table_rows.last() {
            self.lines_drawn = row.start_lines_drawn;
            self.last_row_y = f64::NAN;
        }
        self.mark_as_line_start();
        self.outer_table_num_columns.push(std::mem::take(&mut self.table_num_columns));
        self.cell_text_align_x = align_x;
        self.is_at_block_start = true;
    }

    pub fn end_table_cell(&mut self, cx: &mut Cx2d) {
        self.finish_line(cx);
        if self.skip_end_of_skipped_block() {
            return;
        }
        let cell_rect = cx.end_turtle();
        // The cell aligned its rows as it ended: its runs' text positions,
        // recorded as they were drawn, move with them.
        for CellAnchor { segment, area, drawn } in self.cell_anchors.drain(..) {
            let moved = area.rect(cx).pos - drawn;
            match self.selection_tracker.segments.get_mut(segment) {
                Some(SelectionSegment::Text { origin, .. }) => *origin += moved,
                Some(SelectionSegment::Gap { rect, .. }) => rect.pos += moved,
                _ => {}
            }
        }
        self.table_row_cell_rects.push(cell_rect);
        if let Some(Some(row)) = self.open_table_rows.last_mut() {
            row.max_lines_drawn = row.max_lines_drawn.max(self.lines_drawn);
        }
        self.table_num_columns = self.outer_table_num_columns.pop().unwrap_or(0);
        self.cell_text_align_x = 0.0;
        // Drop any trailing block margin inside the cell; the cell itself counts as content.
        self.pending_block_margin = 0.0;
        self.is_at_block_start = false;
    }

    pub fn draw_item_counted(&mut self, cx: &mut Cx2d, template: LiveId) -> LiveId {
        let entry_id = self.new_counted_id();
        let start_pos = if self.tracks_text() {
            Some(cx.turtle().pos())
        } else {
            None
        };

        self.item_with(cx, entry_id, template, |cx, item, tf| {
            item.draw_all(cx, &mut Scope::with_data(tf));
        });

        // Track gap for selection when selectable
        if let Some(start) = start_pos {
            let end_pos = cx.turtle().pos();
            let row_height = cx.turtle().row_height().max(10.0); // Ensure minimum height
            let rect = Rect {
                pos: start,
                size: dvec2((end_pos.x - start.x).max(1.0), row_height),
            };
            self.selection_tracker.push_gap(rect);
        }

        entry_id
    }

    pub fn new_counted_id(&mut self) -> LiveId {
        self.item_counter += 1;
        LiveId(self.item_counter)
    }

    pub fn draw_item(&mut self, cx: &mut Cx2d, entry_id: LiveId, template: LiveId) {
        self.item_with(cx, entry_id, template, |cx, item, tf| {
            item.draw_all(cx, &mut Scope::with_data(tf));
        });
    }

    pub fn draw_item_counted_ref(&mut self, cx: &mut Cx2d, template: LiveId) -> WidgetRef {
        let entry_id = self.new_counted_id();
        let start_pos = if self.tracks_text() {
            Some(cx.turtle().pos())
        } else {
            None
        };

        let result = self.item_with(cx, entry_id, template, |cx, item, tf| {
            item.draw_all(cx, &mut Scope::with_data(tf));
            item.clone()
        });

        // Track gap for selection when selectable
        if let Some(start) = start_pos {
            let end_pos = cx.turtle().pos();
            let row_height = cx.turtle().row_height().max(10.0);
            let rect = Rect {
                pos: start,
                size: dvec2((end_pos.x - start.x).max(1.0), row_height),
            };
            self.selection_tracker.push_gap(rect);
        }

        result
    }

    pub fn draw_item_ref(
        &mut self,
        cx: &mut Cx2d,
        entry_id: LiveId,
        template: LiveId,
    ) -> WidgetRef {
        self.item_with(cx, entry_id, template, |cx, item, tf| {
            item.draw_all(cx, &mut Scope::with_data(tf));
            item.clone()
        })
    }

    pub fn item_with<F, R: Default>(
        &mut self,
        cx: &mut Cx2d,
        entry_id: LiveId,
        template: LiveId,
        f: F,
    ) -> R
    where
        F: FnOnce(&mut Cx2d, &WidgetRef, &mut TextFlow) -> R,
    {
        let mut items = self.items.take().unwrap();
        let r = if let Some(template_ref) = self.templates.get(&template) {
            let template_value: ScriptValue = template_ref.as_object().into();
            let entry = items.get_or_insert(cx, entry_id, |cx| {
                let widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                (widget, template)
            });
            // If the template changed (e.g. streaming markdown switched code block type),
            // recreate the widget from the new template.
            if entry.1 != template {
                let widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                *entry = (widget, template);
            }
            cx.widget_tree_mark_dirty(self.uid);
            f(cx, &entry.0, self)
        } else {
            R::default()
        };
        self.items = Some(items);
        r
    }

    pub fn item(&mut self, cx: &mut Cx, entry_id: LiveId, template: LiveId) -> WidgetRef {
        if let Some(template_ref) = self.templates.get(&template) {
            let template_value: ScriptValue = template_ref.as_object().into();
            let entry = self
                .items
                .as_mut()
                .unwrap()
                .get_or_insert(cx, entry_id, |cx| {
                    let widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                    (widget, template)
                });
            if entry.1 != template {
                let widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                *entry = (widget, template);
            }
            cx.widget_tree_mark_dirty(self.uid);
            return entry.0.clone();
        }
        WidgetRef::empty()
    }

    pub fn item_counted(&mut self, cx: &mut Cx, template: LiveId) -> WidgetRef {
        let entry_id = self.new_counted_id();
        if let Some(template_ref) = self.templates.get(&template) {
            let template_value: ScriptValue = template_ref.as_object().into();
            let entry = self
                .items
                .as_mut()
                .unwrap()
                .get_or_insert(cx, entry_id, |cx| {
                    let widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                    (widget, template)
                });
            if entry.1 != template {
                let widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, template_value));
                *entry = (widget, template);
            }
            cx.widget_tree_mark_dirty(self.uid);
            return entry.0.clone();
        }
        WidgetRef::empty()
    }

    pub fn existing_item(&mut self, entry_id: LiveId) -> WidgetRef {
        if let Some(item) = self.items.as_mut().unwrap().get(&entry_id) {
            item.0.clone()
        } else {
            WidgetRef::empty()
        }
    }

    pub fn clear_items(&mut self) {
        self.items.as_mut().unwrap().clear();
    }

    /// Returns whether we can draw items from the template with this id.
    pub(crate) fn has_template(&self, template: LiveId) -> bool {
        self.templates.contains_key(&template)
    }

    pub fn item_with_scope(
        &mut self,
        cx: &mut Cx,
        scope: &mut Scope,
        entry_id: LiveId,
        template: LiveId,
    ) -> Option<WidgetRef> {
        if let Some(template_ref) = self.templates.get(&template) {
            let template_value: ScriptValue = template_ref.as_object().into();
            let entry = self
                .items
                .as_mut()
                .unwrap()
                .get_or_insert(cx, entry_id, |cx| {
                    let widget = cx.with_vm(|vm| {
                        WidgetRef::script_from_value_scoped(vm, scope, template_value)
                    });
                    (widget, template)
                });
            // If the template changed, recreate the widget from the new
            // template, as item_with does.
            if entry.1 != template {
                let widget = cx.with_vm(|vm| {
                    WidgetRef::script_from_value_scoped(vm, scope, template_value)
                });
                *entry = (widget, template);
            }
            cx.widget_tree_mark_dirty(self.uid);
            return Some(entry.0.clone());
        }
        None
    }

    pub fn draw_text(&mut self, cx: &mut Cx2d, text: &str) {
        self.draw_text_range(cx, text);
    }

    /// Draws a run of text as [`Self::draw_text`] does, and returns the part
    /// of `text` the flow drew and added to its text (a line's leading white
    /// space and a run's trailing line breaks are not content), or `None`
    /// when it drew nothing. A host that maps the flow's text back to where
    /// the run came from records this, not the text it passed.
    pub fn draw_text_range(&mut self, cx: &mut Cx2d, text: &str) -> Option<std::ops::Range<usize>> {
        if self.align != TextFlowAlign::Justify || self.get_inline_box().is_some() || text.is_empty() {
            return self.draw_run(cx, text);
        }
        // Justification needs independently movable words. Keep the space
        // on the preceding word so line breaking can still hang it at wrap.
        let mut start = None;
        let mut end = 0;
        let mut offset = 0;
        for part in text.split_inclusive(is_hangable_white_space) {
            if let Some(range) = self.draw_run(cx, part) {
                start.get_or_insert(offset + range.start);
                end = offset + range.end;
            }
            if self.content_truncated {
                break;
            }
            offset += part.len();
        }
        start.map(|start| start..end)
    }

    fn draw_run(&mut self, cx: &mut Cx2d, text: &str) -> Option<std::ops::Range<usize>> {
        let whole = text;
        let mut drawn = None;
        if let Some(DrawState::Drawing) = self.draw_state.get() {
            // If we've already exceeded max_lines, skip all further text.
            if self.content_truncated {
                return None;
            }

            let is_at_line_start = self.first_thing_on_a_line || (self.collapse_block_margins && self.is_at_block_start);
            let text = trim_trailing_line_breaks(if !is_at_line_start {
                text
            } else if self.collapse_block_margins {
                // Only html whitespace collapses, so `&nbsp;` and full-width spaces stay as content.
                text.trim_start_matches(crate::makepad_html::is_html_whitespace)
            } else {
                text.trim_start()
            });
            let drawn_start = text.as_ptr() as usize - whole.as_ptr() as usize;
            let drawn_range = drawn_start..drawn_start + text.len();
            // Whitespace that starts a line or follows a list item's marker isn't content,
            // and neither is a run that was empty or only a line break.
            if text.is_empty() {
                // An empty run past the line's start still makes a line of widgets as tall as text.
                if !is_at_line_start {
                    self.make_line_as_tall_as_text(cx);
                }
                return None;
            }
            // A run that would start a new line past the budget is dropped before its margin applies.
            if self.collapse_block_margins && self.max_lines > 0 && self.lines_drawn >= self.max_lines && self.is_at_new_line_start(cx) {
                self.content_truncated = true;
                return None;
            }
            if let Some(pending) = self.pending_text_after_run.take() {
                pending.resolve(cx, self);
            }
            self.flush_block_margin(cx);

            // Select the appropriate text style based on bold/italic/fixed state
            let style = self.get_run_style();
            let style_slot = style.get_text_style_slot(self.serif.value() > 0);
            let text_style = self.get_text_style(style_slot).clone();

            let run_size = style.font_size;
            let y_shift_scale = self.y_shift_scales.last().copied().unwrap_or(0.0);
            let line_size = self.line_font_size();

            // Baseline-align mixed runs: a fixed/code run scaled to 0.85x of
            // the surrounding text must sit ON the line's baseline — without
            // this shift it hangs from the row top and inline code floats
            // above the prose. Shift = (line ascender − run ascender), in
            // multiples of the run's own font size (temp_y_shift units).
            // Probe BEFORE the run style is applied (the probe clobbers it).
            let baseline_shift = if (style.is_fixed || self.serif.value() > 0) && run_size > 0.0 {
                let (line_asc, _) = self.style_metrics_em(cx, TextStyleSlot::Normal);
                let (run_asc, _) = self.style_metrics_em(cx, style_slot);
                (line_asc * line_size - run_asc * run_size) / run_size
            } else {
                0.0
            };

            // RowAlign::Center centers each walk by its own height, which would undo
            // baseline_shift for shorter runs; hand every run the line's height (and its
            // baseline, for RowAlign::Baseline) so they all get the same shift.
            let (line_height_in_lpxs, line_baseline_in_lpxs) = self.get_line_height_and_baseline_in_lpxs(cx);
            self.draw_text.align_row_height = Some(line_height_in_lpxs);
            self.draw_text.align_row_baseline = Some(line_baseline_in_lpxs);
            // Our runs' rows wrap at the flow's pitch, not the font's line gap. Read once here
            // so the selection capture, the wrap probes and the draw share one layout.
            self.draw_text.flow_wrap_spacing_in_lpxs = Some(
                (cx.turtle().wrap_spacing() / self.draw_text.font_scale.max(0.0001) as f64) as f32,
            );

            // Apply the text style to the single draw_text instance
            let top_drop = text_style.top_drop;
            self.draw_text.text_style = text_style;
            let font_size = self.font_sizes.last().unwrap_or(&self.font_size);
            // Marked text has its own color in a mark (see `mark_font_colors`), or else `mark_text_color`
            // when it has none of its own.
            let is_marked = self.mark.value() > 0;
            let font_color = match (self.mark_font_colors.last(), self.font_colors.last()) {
                (Some(color), _) if is_marked => *color,
                (_, Some(color)) => *color,
                (_, None) if is_marked => self.mark_text_color.unwrap_or(self.font_color),
                (_, None) => self.font_color,
            };
            self.draw_text.text_style.font_size = *font_size as _;
            self.draw_text.color = font_color;
            self.draw_text.temp_y_shift = top_drop + y_shift_scale + baseline_shift;

            // Widget-level max_lines: compute how many layouter rows this run is allowed. A "continuation"
            // run starts mid-line or on a row something already charged, so its first row shares that line.
            let mut is_continuation = self.max_lines > 0 && !self.is_at_new_line_start(cx);

            // A continuation run joins a visual line that something else
            // already opened. When the opener was not a text run — an inline
            // widget such as a link pill or an image, a list bullet, a margin
            // walk — nothing has charged that line to the budget yet, so
            // charge it here. Rows are identified by the turtle's y position:
            // a continuation landing on the row the previous run ended on is
            // already paid for, any other row is not.
            if is_continuation && self.is_on_new_row(cx) {
                self.lines_drawn += 1;
            }

            // Visual lines the widget may still start. Meaningless when
            // `max_lines` is 0 (unlimited), so every use is guarded by it.
            let remaining_new_lines = self.max_lines.saturating_sub(self.lines_drawn);

            if self.max_lines > 0 {
                if remaining_new_lines == 0 && !is_continuation {
                    // No visual lines left and this run would start a new one.
                    self.content_truncated = true;
                    return None;
                }
                // Continuation runs get +1 because their first row doesn't
                // consume a new visual line (it shares the current one).
                let run_max_rows = remaining_new_lines + if is_continuation { 1 } else { 0 };
                self.draw_text.max_lines = run_max_rows;
                self.draw_text.text_overflow = self.text_overflow;
                // The content we hold on the last line keeps our wrapping off, but a run cuts itself at the edge.
                if self.is_wrap_off_for_inline_content {
                    cx.turtle_mut().set_flow_wrap(true);
                }
            } else {
                self.draw_text.max_lines = 0;
                self.draw_text.text_overflow = TextOverflow::Clip;
            };

            // A code box's right margin sits between its text and the text glued to it.
            self.draw_text.trailing_glue_width_in_lpxs = self.add_code_margin_end(self.trailing_glue_width_in_lpxs);
            // A run in an aligned cell notes where it was drawn; the cell's
            // end moves its tracked position as far as it aligned it.
            let anchored = self.cell_text_align_x != 0.0 && self.tracks_text();
            let align = self.aligns_rows(cx);
            let decoration = RunDecoration {
                highlight: self.highlight_colors.last().copied().flatten(),
                ink: font_color,
                underline: self.underline.value() > 0,
                strike: self.strikethrough.value() > 0,
            };
            let inline_box = self.get_inline_box();
            let dt = &mut self.draw_text;
            dt.line_break_before = self.line_break_before;
            dt.line_break_after = self.line_break_after;
            // Room kept for text outside a code box has none for the box's margin and padding.
            dt.is_start_reserved = self.is_start_reserved
                && (inline_box.is_none() || self.is_start_reserved_for_inline_code);

            let areas_tracker = &mut self.areas_tracker;
            // The selection gets the draw's own layout, so this is where that layout starts.
            let mut layout_origin = dvec2(cx.turtle().inner_rect().pos.x, cx.turtle().pos().y);
            // While we hold inline content, where the run starts and the edge it's laid out against.
            let mut held_run_bounds = self.is_holding_inline_content.then(|| (cx.turtle().pos(), Self::get_row_end(cx)));
            let mut anchor = None;
            // Where each of the run's rows was drawn (its top).
            let mut row_tops: SmallVec<[f64; 1]> = SmallVec::new();
            let mut row_starts: SmallVec<[(usize, Rect); 1]> = SmallVec::new();
            let mut start_row = |cx: &mut Cx2d, rect: Rect| {
                row_tops.push(rect.pos.y);
                if align {
                    row_starts.push((cx.align_list_len(), rect));
                }
                if anchored {
                    anchor_run(cx, &mut anchor, rect);
                }
            };
            let laidout_text = if let Some(mut inline_box) = inline_box {
                let db = &mut self.draw_block;
                db.block_type = if inline_box.is_mark { FlowBlockType::Mark } else { FlowBlockType::InlineCode };
                let row_y = cx.turtle().pos().y;
                let wrap_enabled =
                    matches!(cx.turtle().layout().flow, Flow::Right { wrap: true, .. });
                // A forced wrap starts a new visual line, so it is only
                // permissible while the widget-level `max_lines` budget still
                // has a line to give. Without this guard the wrap smuggles in
                // an extra line that the budget never accounted for.
                let may_force_wrap = self.max_lines == 0 || remaining_new_lines > 0;
                // The box's left margin is invisible, so at the end of a row it hangs
                // like white space instead of wrapping, and only the box itself moves on.
                cx.turtle_mut().set_flow_wrap(false);
                if !self.first_thing_on_a_line && !inline_box.is_start_joined {
                    let rect = TextFlow::walk_margin(cx, inline_box.margin.left);
                    areas_tracker.track_rect(cx, rect);
                }

                // Reserve space on both edges for the inline code box's
                // padding by temporarily inflating the turtle's left and
                // right padding. Without these, wrapped continuation rows
                // start flush at the parent's left edge and the layouter
                // wraps text right at the line's rightmost pixel, so the
                // box's padding on the wrap-side spills past the parent's
                // draw bounds and the inner rounded corners get clipped.
                let pad_l = inline_box.padding.left;
                let pad_r = inline_box.padding.right;
                let old_padding_left = cx.turtle().padding().left;
                let old_padding_right = cx.turtle().padding().right;
                cx.turtle_mut().set_padding_left(old_padding_left + pad_l);
                cx.turtle_mut().set_padding_right(old_padding_right + pad_r);

                // If, even with the reduced wrap width, the `<code>` text
                // still wouldn't admit any glyphs at the current cursor
                // position (the layouter would emit an empty continuation
                // row before the actual content), wrap to a new line first.
                // Otherwise that empty row renders as a stranded mini-box
                // at the end of the previous line.
                //
                // Mid-text splits (`tofu` on one row, `apply` on the next)
                // are still allowed — this only kicks in when row 0 would
                // be glyph-empty.
                let turtle_pos = cx.turtle().pos();
                let turtle_rect = cx.turtle().inner_rect();
                let max_width = if !turtle_rect.size.x.is_nan() {
                    Some(turtle_rect.size.x as f32)
                } else {
                    None
                };
                let mut needs_wrap = false;
                // Whether the run joins a box, but has only white space before its first break. That white space
                // hangs at the end of the row like in any text, and our part of the box starts on the next row.
                let mut is_first_row_white_space = false;
                if wrap_enabled && !self.first_thing_on_a_line && may_force_wrap {
                    if let Some(max_width) = max_width {
                        // The eventual layout will start at cursor + pad_l
                        // (because we walk pad_l below). Predict against
                        // that effective indent.
                        let first_row_indent =
                            (turtle_pos.x - turtle_rect.pos.x) as f32 + inline_box.get_start_padding() as f32;
                        // Must match the value the draw pass hands to the
                        // layouter so the probe shares its layout-cache entry
                        // and predicts the same row structure.
                        let row_offset = dt.resumable_first_row_min_spacing(cx);
                        let layout_align = dt.layout_align;
                        // These two layouts only measure how the run would
                        // break; they must see the run's natural row count, so
                        // the `max_lines` clamp is lifted for the probe. With
                        // the clamp applied, a run limited to one row always
                        // reports "fits on one line" and never wraps.
                        let clamped_max_lines = dt.max_lines;
                        let clamped_overflow = dt.text_overflow;
                        dt.max_lines = 0;
                        dt.text_overflow = TextOverflow::Clip;
                        let measured = dt.layout(
                            cx,
                            first_row_indent,
                            row_offset,
                            Some(max_width),
                            true,
                            layout_align,
                            text,
                        );
                        // A first row with only white space strands an empty box too.
                        let is_blank = |row: &LaidoutRow| row.text.chars().all(is_hangable_white_space);
                        let row0_empty = measured.rows.first().is_some_and(is_blank);
                        let has_more_rows = measured.rows.len() > 1;
                        is_first_row_white_space = inline_box.is_start_joined
                            && has_more_rows
                            && measured.rows.first().is_some_and(|row| is_blank(row) && (row.newline || !row.text.is_empty()));
                        // Also measure on a fresh line (indent=0) to see if wrapping first gives
                        // row 0 some text, or, with a break opportunity before it, fits it on one row.
                        let fresh = if has_more_rows
                            && (row0_empty
                                || find_first_line_break(text, dt.line_break_before, dt.line_break_after)
                                    .is_some_and(|line_break| line_break.byte_index == 0))
                        {
                            let orig_line_break_before = std::mem::replace(
                                &mut dt.line_break_before,
                                PrecedingContext::PARAGRAPH_START,
                            );
                            let was_start_reserved = std::mem::replace(&mut dt.is_start_reserved, false);
                            let fresh = dt.layout(
                                cx,
                                0.0,
                                row_offset,
                                Some(max_width),
                                true,
                                layout_align,
                                text,
                            );
                            dt.line_break_before = orig_line_break_before;
                            dt.is_start_reserved = was_start_reserved;
                            Some(fresh)
                        } else {
                            None
                        };
                        let fits_on_fresh_line = !row0_empty && fresh.as_ref().is_some_and(|fresh| fresh.rows.len() == 1);
                        let has_text_on_fresh_line = fresh.is_some_and(|fresh| !is_blank(&fresh.rows[0]));
                        dt.max_lines = clamped_max_lines;
                        dt.text_overflow = clamped_overflow;
                        // Wrap to a new line if EITHER:
                        //   (a) row 0 would be empty (continuation didn't
                        //       admit any glyphs) — leaving a stranded
                        //       mini-box on the previous row, OR
                        //   (b) the text would split across multiple rows
                        //       here but would fit on a single fresh line.
                        //       Splitting here forces draw_walk_resumable_with
                        //       into its per-row glyph batching path, which
                        //       puts row 1+ glyphs into a different draw_item
                        //       than row 0 (because the box draws between
                        //       them) — and that race-conditions in
                        //       parent-heavy contexts (PortalList recycling,
                        //       many concurrent draws) so wrapped row glyphs
                        //       can fail to paint at all.
                        // A part of a box stays with the part it joins, unless nothing of it fits by that part.
                        needs_wrap = (row0_empty && has_text_on_fresh_line && !is_first_row_white_space)
                            || (fits_on_fresh_line && !inline_box.is_start_joined);
                    }
                }

                // Without our extra left padding, a wrap here starts the box flush with the
                // parent's edge. The padding walk only wraps while `max_lines` has a line to give.
                cx.turtle_mut().set_padding_left(old_padding_left);
                cx.turtle_mut().set_flow_wrap(wrap_enabled && may_force_wrap);
                if needs_wrap {
                    // Match the spacing the layouter would have
                    // used had it wrapped naturally — otherwise
                    // the forced new line sits tight against the
                    // previous row while naturally-wrapped lines
                    // get the configured `wrap_spacing` gap.
                    let ws = cx.turtle().wrap_spacing();
                    cx.turtle_new_line_with_spacing(ws);
                    // A part of a box that starts a line has its own start there.
                    inline_box.is_start_joined = false;
                }
                // A part of a box stays on the row of the part it joins.
                if inline_box.is_start_joined {
                    cx.turtle_mut().set_flow_wrap(false);
                }

                // Walk the box's left padding so the actual text glyphs
                // start `pad_l` past the cursor — this leaves room inside
                // the box for the visible left padding (text never sits
                // flush with the box's rounded left edge).
                let pad_l_rect = TextFlow::walk_margin(cx, inline_box.get_start_padding());
                areas_tracker.track_rect(cx, pad_l_rect);
                cx.turtle_mut().set_padding_left(old_padding_left + pad_l);
                cx.turtle_mut().set_flow_wrap(wrap_enabled);

                // After a wrap before the text, ours or a walk's, the run starts a line.
                if cx.turtle().pos().y != row_y {
                    dt.line_break_before = PrecedingContext::PARAGRAPH_START;
                    dt.is_start_reserved = false;
                    // Both the budget handed to the layouter and the post-draw line
                    // accounting come from `is_continuation`, so it has to follow the wrap.
                    is_continuation = false;
                    if self.max_lines > 0 {
                        dt.max_lines = remaining_new_lines;
                    }
                }
                layout_origin = dvec2(cx.turtle().inner_rect().pos.x, cx.turtle().pos().y);

                let code_pad_h = (inline_box.padding.top
                    + inline_box.padding.bottom
                    + inline_box.margin.top
                    + inline_box.margin.bottom) as f64;
                if let Some((_, row_end)) = &mut held_run_bounds {
                    *row_end = Self::get_row_end(cx);
                }
                let mut laidout_text = self.pending_following_room.and_then(|pending| self.lay_out_run(cx, text, pending));
                // We lay the run out first to know which row is its last, which the next part of the box joins.
                if inline_box.is_end_joined && laidout_text.is_none() {
                    laidout_text = Some(self.draw_text.layout_resumable(cx, text));
                }
                let last_row_index = laidout_text.as_ref().map(|laidout_text| laidout_text.rows.len().saturating_sub(1));
                let last_row = laidout_text.as_ref().and_then(|laidout_text| laidout_text.rows.last());
                // The white space our last row ends with would hang if the row ended its line, so the box's own
                // end leaves it out.
                let last_row_white_space_width = last_row.map_or(0.0, |row| {
                    let width_in_lpxs = get_trailing_white_space_width_in_lpxs(row) - row.hanging_width_in_lpxs;
                    (width_in_lpxs.max(0.0) * self.draw_text.font_scale) as f64
                });
                let (dt, db, areas_tracker, open_box_end) =
                    (&mut self.draw_text, &mut self.draw_block, &mut self.areas_tracker, &mut self.open_box_end);
                // A mark colors its part of a code box.
                let code_color = db.code_color;
                if self.mark.value() > 0 {
                    db.code_color = db.mark_color;
                }
                let mut row_index = 0;
                let result = dt.draw_laidout_resumable_with_background(cx, text, laidout_text, |cx, text_rect, _| {
                    // Each row has the box's padding on both sides, except where another part of the box joins it.
                    let is_first_row = row_index == 0;
                    let is_last_row = Some(row_index) == last_row_index;
                    row_index += 1;
                    let joins_start = is_first_row && inline_box.is_start_joined;
                    let joins_end = is_last_row && inline_box.is_end_joined;
                    let padding_left = if is_first_row { inline_box.get_start_padding() } else { inline_box.padding.left };
                    let padding_right = if is_last_row { inline_box.get_end_padding() } else { inline_box.padding.right };
                    let mut rect = Rect {
                        pos: text_rect.pos - dvec2(padding_left, inline_box.padding.top),
                        size: text_rect.size
                            + dvec2(padding_left + padding_right, inline_box.padding.top + inline_box.padding.bottom),
                    };
                    start_row(cx, rect);
                    // The part before ours gets its own end once a row of ours doesn't join it.
                    if let Some(open_box_end) = open_box_end.take_if(|_| !joins_start) {
                        open_box_end.close(cx, db);
                    }
                    // A blank line has no box.
                    if text_rect.size.x <= 0.0 || (is_first_row && is_first_row_white_space) {
                        return;
                    }
                    let joined_box_end = open_box_end.take();
                    // The part that joins the box gets as tall as the box on this row, and the box as tall as
                    // that part, since e.g., code is less tall than the text around it.
                    if let Some((areas, open_rect)) = joined_box_end.as_ref()
                        .and_then(|end| Some((&end.areas, end.areas.last().filter(|area| area.is_valid(cx))?.rect(cx))))
                    {
                        let top = rect.pos.y.min(open_rect.pos.y);
                        let bottom = (rect.pos.y + rect.size.y).max(open_rect.pos.y + open_rect.size.y);
                        let set_height = |rect: Rect| Rect { pos: dvec2(rect.pos.x, top), size: dvec2(rect.size.x, bottom - top) };
                        if bottom - top > open_rect.size.y + 0.01 {
                            for area in areas {
                                let area_rect = area.rect(cx);
                                area.set_rect(cx, &set_height(area_rect));
                            }
                        }
                        rect = set_height(rect);
                    }
                    db.joined_sides = vec2(joins_start as u8 as f32, joins_end as u8 as f32);
                    db.draw_abs(cx, rect);
                    *open_box_end = joins_end.then(|| {
                        let mut areas = joined_box_end.map_or_else(SmallVec::new, |joined_box_end| joined_box_end.areas);
                        areas.push(db.draw_vars.area);
                        OpenBoxEnd {
                            areas,
                            joined_sides: db.joined_sides,
                            end_growth: inline_box.padding.right - inline_box.get_end_padding() - last_row_white_space_width,
                        }
                    });
                    db.joined_sides = Vec2f::default();
                    // A line spans a whole mark and meets the next part of its box, so it has no gaps.
                    let line_start = if inline_box.is_mark || joins_start { rect.pos.x } else { text_rect.pos.x };
                    let line_end =
                        if inline_box.is_mark || joins_end { rect.pos.x + rect.size.x } else { text_rect.pos.x + text_rect.size.x };
                    let line_rect = Rect {
                        pos: dvec2(line_start, text_rect.pos.y),
                        size: dvec2(line_end - line_start, text_rect.size.y),
                    };
                    decoration.draw(cx, db, line_rect);
                    areas_tracker.track_rect(cx, rect);
                });
                db.code_color = code_color;

                // Restore the turtle's padding before walking the right
                // side; we want the trailing pad/margin walks to advance
                // the cursor normally without being constrained by the
                // inflated padding we used for layout.
                cx.turtle_mut().set_padding_left(old_padding_left);
                cx.turtle_mut().set_padding_right(old_padding_right);
                // The box's right side stays on its text's row, so at the row's end
                // it hangs like trailing white space instead of wrapping.
                cx.turtle_mut().set_flow_wrap(false);

                // Walk the box's right padding so the cursor advances past
                // the visible right edge of the box.
                let pad_r_rect = TextFlow::walk_margin(cx, inline_box.get_end_padding());
                areas_tracker.track_rect(cx, pad_r_rect);

                // The inline_code padding/margin extends the visual rect
                // beyond what draw_walk_resumable_with allocated in the
                // turtle. Grow used_height so the next row starts below the
                // padded area instead of overlapping it.
                cx.turtle_mut().allocate_height(code_pad_h);
                let rect = TextFlow::walk_margin(cx, inline_box.get_end_margin());
                areas_tracker.track_rect(cx, rect);
                cx.turtle_mut().set_flow_wrap(wrap_enabled);
                result
            } else {
                let laidout_text = self.pending_following_room.and_then(|pending| self.lay_out_run(cx, text, pending));
                let (dt, db, areas_tracker) = (&mut self.draw_text, &mut self.draw_block, &mut self.areas_tracker);
                dt.draw_laidout_resumable_with_background(cx, text, laidout_text, |cx, rect, _| {
                    start_row(cx, rect);
                    decoration.draw(cx, db, rect);
                    areas_tracker.track_rect(cx, rect);
                })
            };
            let laidout_text = rows_as_drawn(laidout_text, &row_tops, self.draw_text.font_scale);
            if let Some((run_start, row_end)) = held_run_bounds.filter(|_| self.overrun_start_x.is_none()) {
                let last_row = laidout_text.rows.last().unwrap();
                let end_in_lpxs = last_row.origin_in_lpxs.x + last_row.width_without_hanging_in_lpxs();
                let run_end = layout_origin.x + (end_in_lpxs * self.draw_text.font_scale) as f64;
                // Clip cuts a run without an ellipsis, so a box with nothing that fits in it would show alone.
                let is_cut_to_nothing = laidout_text.is_truncated
                    && last_row.glyphs.iter().all(|glyph| last_row.text[glyph.cluster..].starts_with(char::is_whitespace));
                if run_end > row_end + 0.5 || is_cut_to_nothing {
                    self.overrun_start_x = Some(run_start.x - self.get_white_space_width_before(run_start));
                }
            }

            if self.tracks_text() {
                self.selection_tracker
                    .push_text(laidout_text.clone(), layout_origin, self.draw_text.font_scale, text);
                if let Some((area, drawn)) = anchor {
                    let segment = self.selection_tracker.segments.len() - 1;
                    self.cell_anchors.push(CellAnchor { segment, area, drawn });
                }
            }
            if align {
                let segment = self.tracks_text().then(|| self.selection_tracker.segments.len() - 1);
                for (i, &(start, rect)) in row_starts.iter().enumerate() {
                    if i > 0 || self.pending_row.y != layout_origin.y {
                        let wrapped = i == 0 || !laidout_text.rows[i - 1].newline;
                        self.pending_row.finish(cx, &mut self.selection_tracker, wrapped);
                    }
                    if rect.size.x <= 0.0 {
                        continue;
                    }
                    let row = &laidout_text.rows[i];
                    let gap = get_trailing_white_space_width_in_lpxs(row);
                    let end = row_starts.get(i + 1).map_or_else(|| cx.align_list_len(), |next| next.0);
                    self.pending_row.align = self.align;
                    self.pending_row.right = Self::get_row_end(cx);
                    self.pending_row.y = cx.turtle().pos().y;
                    let mut span = RowSpan {
                        entries: start..end,
                        segment,
                        row: i,
                        end_x: rect.pos.x + rect.size.x,
                        gap: (gap * self.draw_text.font_scale) as f64,
                        trailing: ((gap - row.hanging_width_in_lpxs).max(0.0) * self.draw_text.font_scale) as f64,
                    };
                    // The next part of the box goes right after this one, or on the next row, and then this one
                    // gets its own end.
                    if let Some(open_box_end) = self.open_box_end.as_ref().filter(|_| i + 1 == row_starts.len()) {
                        span.end_x += open_box_end.end_growth;
                        (span.gap, span.trailing) = (0.0, 0.0);
                    }
                    self.pending_row.spans.push(span);
                }
            }
            self.line_break_before = laidout_text.line_break_before_next_run;
            self.is_start_reserved = laidout_text.is_trailing_glue_reserved;
            self.is_start_reserved_for_inline_code = self.is_trailing_glue_in_inline_code;
            self.was_text_drawn_in_inline_content = true;
            // Probes between runs, like `line_probe`, keep laying out with the defaults.
            let dt = &mut self.draw_text;
            dt.line_break_before = PrecedingContext::PARAGRAPH_START;
            dt.line_break_after = FollowingContext::END_OF_TEXT;
            dt.trailing_glue_width_in_lpxs = 0.0;
            dt.is_start_reserved = false;

            // Update widget-level line tracking.
            if self.max_lines > 0 {
                if self.is_wrap_off_for_inline_content {
                    cx.turtle_mut().set_flow_wrap(false);
                }
                let new_lines = laidout_text.rows.len().saturating_sub(if is_continuation { 1 } else { 0 });
                self.lines_drawn += new_lines;
                // If this run was truncated (ellipsis was appended), stop here.
                if laidout_text.is_truncated {
                    self.content_truncated = true;
                }
                // What follows a run in a code box comes after the box's padding, not after the run's white space.
                self.last_run_end = inline_box.is_none().then(|| (cx.turtle().pos(), laidout_text.clone()));
            }

            // Remember the row this run ended on, so the next run can tell
            // whether it is joining this same visual line or one that inline
            // content opened in between.
            self.last_row_y = cx.turtle().pos().y;
            self.track_last_line_end(cx);
            drawn = Some(drawn_range);
        }
        self.first_thing_on_a_line = false;
        drawn
    }

    /// Lays out a run of `text` where the turtle is, since what follows it at `pending` may need room on its last row.
    fn lay_out_run(&mut self, cx: &mut Cx2d, text: &str, mut pending: PendingFollowingRoom) -> Option<Rc<LaidoutText>> {
        let finder = self.following_room_finder.as_ref()?;
        finder.begin_run(&mut pending, text);
        self.pending_following_room = Some(pending);
        let max_lines = self.draw_text.max_lines;
        let mut laidout_text = self.draw_text.layout_resumable(cx, text);
        // Only a run that ends on the last line `max_lines` allows can leave too little room after it.
        if laidout_text.rows.len() != max_lines || laidout_text.is_truncated {
            return Some(laidout_text);
        }
        let cached_room = finder.get_cached_room(cx, self, &pending);
        let following_room_in_lpxs = cached_room.unwrap_or_else(|| finder.find_room(cx, self, &pending, text));
        let following_room_in_lpxs = self.add_code_margin_end(following_room_in_lpxs);
        let max_width_in_lpxs = DrawText::get_max_width_in_lpxs(cx.turtle().inner_rect().size.x);
        let is_cut = is_short_of_following_room(&laidout_text.rows, max_lines, max_width_in_lpxs, following_room_in_lpxs);
        let is_font_changed =
            cached_room.is_none() && cx.fonts.borrow().font_family_generation() != pending.font_family_generation;
        // The room only changes the layout when it cuts the run, or after a font came that changes how the run looks.
        if following_room_in_lpxs > 0.0 && (is_cut || is_font_changed) {
            self.draw_text.following_room_in_lpxs = following_room_in_lpxs;
            laidout_text = self.draw_text.layout_resumable(cx, text);
            self.draw_text.following_room_in_lpxs = 0.0;
        }
        Some(laidout_text)
    }

    /// Adds the right margin of the code box or mark we're in to `width_in_lpxs`, the room a run needs after it.
    fn add_code_margin_end(&self, width_in_lpxs: f32) -> f32 {
        match self.get_inline_box() {
            Some(inline_box) if width_in_lpxs > 0.0 => {
                width_in_lpxs + (inline_box.get_end_margin() / self.draw_text.font_scale.max(0.0001) as f64) as f32
            }
            _ => width_in_lpxs,
        }
    }

    /// Returns the box that the runs we draw now go in: inline code's, or a mark's.
    ///
    /// Marked code stays in its code box, which the mark colors.
    fn get_inline_box(&self) -> Option<InlineBox> {
        let is_marked = self.mark.value() > 0;
        if self.inline_code.value() > 0 {
            Some(InlineBox {
                is_mark: false,
                padding: self.inline_code_padding,
                margin: self.inline_code_margin,
                // Nothing joins a run that starts a line, like after a `<br>` in the box.
                is_start_joined: self.open_box_end.is_some() && !self.first_thing_on_a_line,
                is_end_joined: self.is_box_shared_with_next_run,
                // A mark keeps its padding where it joins the rest of the box.
                join_padding: if is_marked { self.mark_padding } else { Inset::default() },
            })
        } else if is_marked {
            Some(InlineBox {
                is_mark: true,
                padding: self.mark_padding,
                margin: self.mark_margin,
                is_start_joined: false,
                is_end_joined: false,
                join_padding: Inset::default(),
            })
        } else {
            None
        }
    }

    pub fn walk_margin(cx: &mut Cx2d, margin: f64) -> Rect {
        cx.walk_turtle(Walk {
            width: Size::Fixed(margin),
            height: Size::Fixed(0.0),
            ..Default::default()
        })
    }

    pub fn draw_link(
        &mut self,
        cx: &mut Cx2d,
        template: LiveId,
        data: impl ActionTrait + PartialEq,
        label: &str,
    ) {
        let entry_id = self.new_counted_id();
        self.item_with(cx, entry_id, template, |cx, item, tf| {
            item.set_text(cx, label);
            item.set_action_data(data);
            item.draw_all(cx, &mut Scope::with_data(tf));
        })
    }
}

/// What [`TextFlow::end_inline_content`] needs to hide inline content held on or near the last allowed line.
pub struct InlineContentHold {
    /// The align list index of the tracked clip around the content's draw.
    clip_index: usize,
    /// The turtle x where the content's walk begins, so we can hide the content from there.
    start_x: f64,
}

/// How many lines were drawn before a table row, and up to the end of its tallest cell so far.
#[derive(Clone, Copy)]
struct TableRowLines {
    start_lines_drawn: usize,
    max_lines_drawn: usize,
}

/// Actions emitted by TextFlow for cross-boundary selection in PortalList
#[derive(Debug, Clone, Default)]
pub enum TextFlowAction {
    #[default]
    None,
}

#[derive(Debug, Clone, Default)]
pub enum TextFlowLinkAction {
    Clicked {
        key_modifiers: KeyModifiers,
    },
    #[default]
    None,
}

#[derive(Script, ScriptHook, WidgetRef, WidgetSet, WidgetRegister, Animator)]
pub struct TextFlowLink {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[apply_default]
    animator: Animator,

    #[rust]
    area: Area,

    #[live(true)]
    click_on_down: bool,
    #[rust]
    pub drawn_areas: SmallVec<[Area; 2]>,
    #[live(true)]
    grab_key_focus: bool,
    #[live]
    margin: Inset,
    #[live]
    hovered: f32,
    #[live]
    down: f32,

    /// The default font color for the link when not hovered on or down.
    #[live]
    color: Option<Vec4f>,
    /// The font color used when the link is hovered on.
    #[live]
    color_hover: Option<Vec4f>,
    /// The font color used when the link is down.
    #[live]
    color_down: Option<Vec4f>,

    #[live]
    pub text: ArcStringMut,

    #[rust]
    action_data: WidgetActionData,
}

impl WidgetNode for TextFlowLink {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }
    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        Walk::default()
    }

    fn area(&self) -> Area {
        self.area.area()
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.area.redraw(cx);
    }

    fn set_action_data(&mut self, data: std::sync::Arc<dyn ActionTrait>) {
        self.action_data.set_box(data)
    }

    fn action_data(&self) -> Option<std::sync::Arc<dyn ActionTrait>> {
        self.action_data.clone_data()
    }

    fn point_hits_area(&self, cx: &Cx, point: DVec2) -> bool {
        // Clipped rects throughout, matching `Event::hits`: a link scrolled out
        // of its container is drawn off-viewport and must not answer point
        // queries there (see `Widget::point_hits_area`).
        let area = self.area();
        if area.is_valid(cx) && area.clipped_rect(cx).contains(point) {
            return true;
        }
        // Links span multiple text rects via drawn_areas
        for area in self.drawn_areas.iter() {
            if area.is_valid(cx) && area.clipped_rect(cx).contains(point) {
                return true;
            }
        }
        false
    }
}

impl Widget for TextFlowLink {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Link;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
        node.states = a11y_tree::States::FOCUSABLE;
        node.states
            .set(a11y_tree::States::DISABLED, self.disabled(cx));
        node.actions = a11y_tree::Actions::FOCUS | a11y_tree::Actions::PRESS;
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if self.animator_handle_event(cx, event).must_redraw() {
            if let Some(tf) = scope.data_mut().get_mut::<TextFlow>() {
                tf.redraw(cx);
            } else {
                self.drawn_areas.iter().for_each(|area| area.redraw(cx));
            }
        }

        for i in 0..self.drawn_areas.len() {
            let area = self.drawn_areas[i];
            match event.hits(cx, area) {
                Hit::FingerDown(fe) if fe.is_primary_hit() => {
                    // A touch waits until it's a tap, so a drag that scrolls from here keeps the keyboard up.
                    if self.grab_key_focus && !fe.device.is_touch() {
                        cx.set_key_focus_from_user(self.area());
                    }
                    self.animator_play(cx, ids!(hover.down));
                    if self.click_on_down {
                        cx.widget_action_with_data(
                            &self.action_data,
                            self.widget_uid(),
                            TextFlowLinkAction::Clicked {
                                key_modifiers: fe.modifiers,
                            },
                        );
                    }
                }
                Hit::FingerHoverIn(_) => {
                    cx.set_cursor(MouseCursor::Hand);
                    self.animator_play(cx, ids!(hover.on));
                }
                Hit::FingerHoverOut(_) => {
                    self.animator_play(cx, ids!(hover.off));
                }
                Hit::FingerUp(fe) if fe.is_primary_hit() => {
                    if self.grab_key_focus && fe.device.is_touch() && fe.is_over && fe.was_tap() {
                        cx.set_key_focus_from_user(self.area());
                    }
                    if fe.is_over {
                        if !self.click_on_down {
                            cx.widget_action_with_data(
                                &self.action_data,
                                self.widget_uid(),
                                TextFlowLinkAction::Clicked {
                                    key_modifiers: fe.modifiers,
                                },
                            );
                        }

                        if fe.device.has_hovers() {
                            self.animator_play(cx, ids!(hover.on));
                        } else {
                            self.animator_play(cx, ids!(hover.off));
                        }
                    } else {
                        self.animator_play(cx, ids!(hover.off));
                    }
                }
                _ => (),
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, _walk: Walk) -> DrawStep {
        let Some(tf) = scope.data_mut().get_mut::<TextFlow>() else {
            return DrawStep::done();
        };

        // Here: the text flow has already began drawing, so we just need to draw the text.
        tf.underline.push();
        tf.areas_tracker.push_tracker();
        let mut pushed_color = false;
        if self.hovered > 0.0 {
            if let Some(color) = self.color_hover {
                tf.font_colors.push(color);
                pushed_color = true;
            }
        } else if self.down > 0.0 {
            if let Some(color) = self.color_down {
                tf.font_colors.push(color);
                pushed_color = true;
            }
        } else {
            if let Some(color) = self.color {
                tf.font_colors.push(color);
                pushed_color = true;
            }
        }
        TextFlow::walk_margin(cx, self.margin.left);
        tf.draw_text(cx, self.text.as_ref());
        TextFlow::walk_margin(cx, self.margin.right);

        if pushed_color {
            tf.font_colors.pop();
        }
        tf.underline.pop();

        let (start, end) = tf.areas_tracker.pop_tracker();
        update_drawn_areas(cx, &mut self.drawn_areas, SmallVec::from(&tf.areas_tracker.areas[start..end]));

        DrawStep::done()
    }

    fn text(&self) -> String {
        self.text.as_ref().to_string()
    }

    fn set_text(&mut self, cx: &mut Cx, v: &str) {
        if self.text.as_ref() == v { return }
        self.text.as_mut_empty().push_str(v);
        self.redraw(cx);
    }
}

#[cfg(test)]
mod table_structure_tests {
    use super::*;
    use crate::script_eval;

    /// `Markdown`, `Html` and `RichTextEditor` reach TextFlow through a Rust
    /// `#[deref]`, not through the prototype chain, so a field their own DSL
    /// block does not name is reset on every reload -- and a theme switch is
    /// a reload -- to its FIELD TYPE's default rather than to what TextFlow's
    /// block says. The `Layout` default flows Right, so a table's rows were
    /// laid side by side: the header took the whole width and every body row
    /// was left zero wide. Tables drew their box, their header, and none of
    /// their content, on every theme switch, on a third of the documentation.
    ///
    /// Each of the three blocks now restates them. This holds them to it.
    #[test]
    fn a_table_still_runs_downward_after_a_reload() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let mut md = {
                let value = script_eval!(vm, {use mod.widgets.* Markdown{}});
                crate::markdown::Markdown::script_from_value(vm, value)
            };
            assert_eq!(md.text_flow.table_layout.flow, Flow::Down, "markdown at startup");
            vm.with_reload(crate::script_mod);
            let value = script_eval!(vm, {use mod.widgets.* Markdown{}});
            md.script_apply(vm, &Apply::Reload, &mut Scope::empty(), value);
            assert_eq!(md.text_flow.table_layout.flow, Flow::Down, "markdown after a reload");
            assert!(matches!(md.text_flow.table_row_layout.flow, Flow::Right { .. }), "row flow after a reload");
            assert_eq!(md.text_flow.table_walk.height, Size::fit(), "table height after a reload");
            assert!(md.text_flow.heading_margin.top > 0.0, "heading margin after a reload");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fold_button::FoldButton,
        html::Html,
        makepad_draw::{cx_draw::CxDraw, text::line_break::find_line_breaks},
        makepad_platform::script::res::CxScriptResourceData,
    };

    fn draw_flow(cx: &mut Cx, width: f64, draw_runs: impl FnOnce(&mut TextFlow, &mut Cx2d)) -> TextFlow {
        let mut flow = cx.with_vm(|vm| TextFlow::script_new_with_default(vm));
        flow.host_selection = true;
        let pass = DrawPass::new(cx);
        let mut list = DrawList2d::new(cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut frame = Cx2d::new(&mut draw);
        frame.begin_pass(&pass, None);
        list.begin_always(&mut frame);
        frame.begin_root_turtle(dvec2(width, 600.0), Layout::flow_down());
        flow.begin(&mut frame, Walk { width: Size::Fixed(width), height: Size::fit(), ..Walk::default() });
        draw_runs(&mut flow, &mut frame);
        flow.end(&mut frame);
        frame.end_pass_sized_turtle();
        list.end(&mut frame);
        frame.end_pass(&pass);
        flow
    }

    #[test]
    fn paragraph_alignment_moves_runs_and_carets_together() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let flow = draw_flow(&mut cx, 180.0, |flow, frame| {
                assert_eq!(flow.align, TextFlowAlign::Left);
                flow.align = TextFlowAlign::Center;
                flow.draw_text(frame, "one ");
                flow.bold.push();
                flow.draw_text(frame, "two");
                flow.bold.pop();
                flow.new_line_collapsed(frame);
                flow.align = TextFlowAlign::Right;
                let hold = flow.begin_inline_content(frame);
                let rect = frame.walk_turtle(Walk::fixed(40.0, 20.0));
                flow.track_object(frame, rect);
                flow.end_inline_content(frame, hold);
                flow.new_line_collapsed(frame);
                flow.draw_text(frame, "three four five six seven eight nine ten eleven twelve");
            });
            let start = flow.caret_rect(0, false).unwrap().pos.x;
            let end = flow.caret_rect(7, false).unwrap().pos.x;
            assert!(start > 0.0 && (start + end - 180.0).abs() < 0.05);
            assert!((flow.caret_rect(8, false).unwrap().pos.x - 140.0).abs() < 0.05);
            let SelectionSegment::Text { laidout_text, origin, font_scale, .. } =
                flow.selection_tracker.segments.last().unwrap() else { panic!("missing text") };
            assert!(laidout_text.rows.len() > 1);
            for row in &laidout_text.rows {
                let right = origin.x + ((row.origin_in_lpxs.x + row.width_without_hanging_in_lpxs()) * font_scale) as f64;
                assert!((right - 180.0).abs() < 0.05, "right edge {right}");
            }
        });
    }

    #[test]
    fn justified_wraps_stretch_only_internal_gaps() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let probe = draw_flow(&mut cx, 500.0, |flow, frame| flow.draw_text(frame, "word word"));
            let x = |flow: &TextFlow, i| flow.caret_rect(i, false).unwrap().pos.x;
            let space = x(&probe, 5) - x(&probe, 4);
            let width = x(&probe, 9) + 0.5 * space;
            let flow = draw_flow(&mut cx, width, |flow, frame| {
                flow.align = TextFlowAlign::Justify;
                flow.draw_text(frame, "word word word word");
            });
            assert_eq!(flow.tracked_text(), "word word word word");
            assert!((x(&flow, 9) - width).abs() < 0.05);
            assert!((x(&flow, 19) - x(&probe, 9)).abs() < 0.05);
            assert!(flow.caret_rect(19, false).unwrap().pos.y > flow.caret_rect(9, false).unwrap().pos.y);
            let point = flow.caret_rect(17, false).unwrap().center();
            assert_eq!(flow.selection_tracker.point_to_index(&cx, point, DVec2::default()), Some(17));
        });
    }

    #[test]
    fn serif_runs_emit_a_padded_highlight_and_both_decorations() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let color = vec4(0.5, 0.25, 0.0, 1.0);
            let flow = draw_flow(&mut cx, 240.0, |flow, frame| {
                flow.align = TextFlowAlign::Center;
                flow.serif.push();
                flow.bold.push();
                flow.italic.push();
                flow.underline.push();
                flow.strikethrough.push();
                flow.highlight_colors.push(Some(color));
                flow.draw_text(frame, "sample");
                assert_eq!(flow.draw_text.text_style.font_family_id(), flow.text_style_serif_bold_italic.font_family_id());
                assert_ne!(flow.draw_text.text_style.font_family_id(), flow.text_style_normal.font_family_id());
                flow.highlight_colors.push(None);
                flow.strikethrough.pop();
                flow.underline.pop();
                flow.draw_text(frame, " plain");
            });
            let area = flow.draw_block.draw_vars.area;
            let inst = area.valid_instance(&cx).unwrap();
            let item = &cx.draw_lists[inst.draw_list_id].draw_items[inst.draw_item_id];
            let shader = flow.draw_block.draw_vars.draw_shader_id.unwrap();
            let layout = &cx.draw_shaders[shader.index].mapping.instances;
            let quads: Vec<_> = item.instances.as_ref().unwrap().chunks_exact(layout.total_slots).collect();
            assert_eq!(quads.len(), 3);
            let kind = layout.find(id!(block_type)).unwrap().offset;
            assert_eq!(quads[0][kind].to_bits(), FlowBlockType::Code as u32);
            assert_eq!(quads[1][kind].to_bits(), FlowBlockType::Underline as u32);
            assert_eq!(quads[2][kind].to_bits(), FlowBlockType::Strikethrough as u32);
            let bg = layout.find(id!(code_color)).unwrap().offset;
            assert_eq!(&quads[0][bg..bg + 4], &[color.x, color.y, color.z, color.w]);
            let pos = layout.find(id!(rect_pos)).unwrap().offset;
            let size = layout.find(id!(rect_size)).unwrap().offset;
            let start = flow.caret_rect(0, false).unwrap().pos.x;
            assert!((quads[0][pos] as f64 + 2.0 - start).abs() < 0.05);
            assert!((quads[0][size] - quads[1][size] - 4.0).abs() < 0.05);
            assert!((quads[0][size + 1] - quads[1][size + 1] - 2.0).abs() < 0.05);
        });
    }

    script_mod! {
        use mod.prelude.widgets_internal.*
        use mod.widgets.*

        mod.widgets.HighlightSpan = #(HighlightSpan::register_widget(vm)) {}
        mod.widgets.GroundProbe = #(GroundProbe::register_widget(vm)) {}
    }

    /// Notes the block TextFlow has open where it is drawn: in a header row's cell, before
    /// anything else in it, that is the row's ground.
    #[derive(Script, ScriptHook, Widget)]
    pub struct GroundProbe {
        #[uid]
        uid: WidgetUid,
        #[source]
        source: ScriptObjectRef,
        #[redraw]
        #[area]
        area: Area,
        #[walk]
        walk: Walk,
        #[layout]
        layout: Layout,
        #[rust]
        ground: Area,
    }

    impl Widget for GroundProbe {
        fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}

        fn draw_walk(&mut self, _cx: &mut Cx2d, scope: &mut Scope, _walk: Walk) -> DrawStep {
            if let Some(tf) = scope.data.get_mut::<TextFlow>() {
                self.ground = tf.draw_block.draw_vars.area;
            }
            DrawStep::done()
        }
    }

    /// Draws its text through TextFlow in a code box, like a span with a background color.
    ///
    /// With a `reason`, it draws that in italics first, as a chat app draws a hidden spoiler.
    #[derive(Script, ScriptHook, Widget)]
    pub struct HighlightSpan {
        #[uid]
        uid: WidgetUid,
        #[source]
        source: ScriptObjectRef,
        #[redraw]
        #[area]
        area: Area,
        #[walk]
        walk: Walk,
        #[layout]
        layout: Layout,
        #[live]
        text: ArcStringMut,
        #[live]
        reason: ArcStringMut,
    }

    impl Widget for HighlightSpan {
        fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}

        fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, _walk: Walk) -> DrawStep {
            let Some(tf) = scope.data.get_mut::<TextFlow>() else {
                return DrawStep::done();
            };
            if !self.reason.as_ref().is_empty() {
                tf.italic.push();
                tf.draw_text(cx, self.reason.as_ref());
                tf.italic.pop();
            }
            tf.inline_code.push();
            tf.draw_text(cx, self.text.as_ref());
            tf.inline_code.pop();
            DrawStep::done()
        }

        fn text(&self) -> String {
            self.text.as_ref().to_string()
        }

        fn set_text(&mut self, _cx: &mut Cx, v: &str) {
            self.text.as_mut_empty().push_str(v);
        }
    }

    /// Draws an Html widget without a window.
    struct HtmlDrawer {
        cx: Cx,
        html: Html,
        pass: DrawPass,
        draw_list: DrawList2d,
    }

    /// A run of text we drew, with the layout the selection got from the draw.
    struct DrawnRun {
        text: String,
        text_start: usize,
        origin: DVec2,
        font_scale: f32,
        laidout_text: Rc<LaidoutText>,
    }

    impl DrawnRun {
        /// Returns the x that's `x_in_lpxs` into row `index`.
        fn get_x(&self, index: usize, x_in_lpxs: f32) -> f64 {
            let row = &self.laidout_text.rows[index];
            self.origin.x + ((row.origin_in_lpxs.x + x_in_lpxs) * self.font_scale) as f64
        }

        /// Returns where the text of row `index` starts and where its visible part ends.
        fn get_row_x_bounds(&self, index: usize) -> (f64, f64) {
            let row = &self.laidout_text.rows[index];
            let start_in_lpxs = row.glyphs.first().map_or(row.width_in_lpxs, |glyph| glyph.origin_in_lpxs.x);
            (self.get_x(index, start_in_lpxs), self.get_x(index, row.width_without_hanging_in_lpxs()))
        }

        /// Returns where the last glyph of row `index` that isn't white space ends.
        fn get_ink_end_x(&self, index: usize) -> f64 {
            let row = &self.laidout_text.rows[index];
            let end_in_lpxs = row
                .glyphs
                .iter()
                .filter(|glyph| !row.text[glyph.cluster..].starts_with(char::is_whitespace))
                .map(|glyph| glyph.origin_in_lpxs.x + glyph.advance_in_lpxs())
                .fold(0.0, f32::max);
            self.get_x(index, end_in_lpxs)
        }
    }

    impl HtmlDrawer {
        fn new() -> Self {
            Self::with_font_set(FontSet::target_default())
        }

        /// Like `new`, but draws with the fonts of `font_set`.
        fn with_font_set(font_set: FontSet) -> Self {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.set_font_set(font_set);
            cx.with_vm(crate::script_mod);
            cx.with_vm(script_mod);
            let html = cx.with_vm(|vm| {
                let value = vm.eval(script! {
                    use mod.prelude.widgets.*
                    Html{
                        padding: 0
                        selectable: true
                        img := View{width: 24 height: 10}
                        pill := View{width: 40 height: 10}
                        wide := View{width: 400 height: 10}
                        highlight := mod.widgets.HighlightSpan{}
                        spoiler := mod.widgets.HighlightSpan{reason: " [Spoiler]  "}
                        probe := mod.widgets.GroundProbe{}
                    }
                });
                Html::script_from_value(vm, value)
            });
            let pass = DrawPass::new(&mut cx);
            let draw_list = DrawList2d::new(&mut cx);
            Self { cx, html, pass, draw_list }
        }

        /// Draws `body` `width` wide, and returns its runs of text.
        fn draw(&mut self, body: &str, width: f64) -> Vec<DrawnRun> {
            self.html.set_text(&mut self.cx, body);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut self.cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(width, 1000.0), Layout::flow_down());
            let walk = Walk { width: Size::Fixed(width), height: Size::fit(), ..Walk::default() };
            let _ = self.html.draw_walk(&mut cx, &mut Scope::empty(), walk);
            cx.end_pass_sized_turtle();
            self.draw_list.end(&mut cx);
            cx.end_pass(&self.pass);
            let tracker = &self.html.text_flow.selection_tracker;
            tracker
                .segments
                .iter()
                .filter_map(|segment| match segment {
                    SelectionSegment::Text { laidout_text, origin, font_scale, text_start } => Some(DrawnRun {
                        text: laidout_text.text.as_str().to_string(),
                        text_start: *text_start,
                        origin: *origin,
                        font_scale: *font_scale,
                        laidout_text: laidout_text.clone(),
                    }),
                    _ => None,
                })
                .collect()
        }

        /// Draws `body` `width` wide, and returns its text and where its rows after the first start.
        fn get_row_starts(&mut self, body: &str, width: f64) -> (String, Vec<usize>) {
            let row_starts = self
                .draw(body, width)
                .iter()
                .flat_map(|run| {
                    run.laidout_text.rows[1..]
                        .iter()
                        .map(move |row| run.text_start + row.text.start_in_parent())
                })
                .collect();
            (self.html.text_flow.selection_tracker.text.clone(), row_starts)
        }

        /// Draws `body` `width` wide, and checks that no run's rows end past `right`.
        ///
        /// Only the runs that `is_checked` picks count.
        fn check_rows_end_before(&mut self, body: &str, width: f64, right: f64, is_checked: impl Fn(&str) -> bool) {
            for run in self.draw(body, width).iter().filter(|run| is_checked(&run.text)) {
                for row in 0..run.laidout_text.rows.len() {
                    let end = run.get_row_x_bounds(row).1;
                    assert!(end <= right + 0.01, "{body:?} at {width}: {:?} ends at {end}", run.text);
                }
            }
        }

        /// Draws `body` on one row, and returns the x where `text` ends in the first run that starts with it.
        fn get_x_after(&mut self, body: &str, text: &str) -> f64 {
            let runs = self.draw(body, 1000.0);
            let run = runs.iter().find(|run| run.text.starts_with(text)).unwrap();
            run.get_x(0, run.laidout_text.rows[0].index_to_x_in_lpxs(text.len()))
        }

        /// Draws `body` `width` wide, and returns each run's text with how many glyphs each of its rows shows.
        ///
        /// That includes an ellipsis, and whether we cut what came after.
        fn get_shown_glyph_counts(&mut self, body: &str, width: f64) -> (Vec<(String, Vec<usize>)>, bool) {
            let runs = self.draw(body, width);
            let glyph_counts = runs
                .iter()
                .map(|run| (run.text.clone(), run.laidout_text.rows.iter().map(|row| row.glyphs.len()).collect()))
                .collect();
            (glyph_counts, self.html.text_flow.is_content_truncated())
        }

        /// Opens or closes every `<details>` we drew, like a click on its summary does.
        fn set_details_open(&mut self, is_open: bool) {
            for (widget, _) in self.html.text_flow.items.as_ref().unwrap().values() {
                if let Some(mut fold_button) = widget.borrow_mut::<FoldButton>() {
                    fold_button.set_is_open(&mut self.cx, is_open, Animate::No);
                }
            }
        }
    }

    #[test]
    fn styled_runs_wrap_like_one_text() {
        let mut drawer = HtmlDrawer::new();
        // The tags only underline or strike through their text, so it keeps its width.
        for (body, plain) in [
            (
                "Hello foo<u>bar</u>. Then <u>(</u>quux) and \"<a href='x'>a link</a>\" here, ok.",
                "Hello foobar. Then (quux) and \"a link\" here, ok.",
            ),
            (
                "See (<a href='x'>https://example.com/some/path</a>) or <del>this</del>, maybe<u>!</u>",
                "See (https://example.com/some/path) or this, maybe!",
            ),
            (
                "<u>un</u>believable <u>Note</u>: x, y and <del>z</del>. foo <u>bar</u> baz",
                "unbelievable Note: x, y and z. foo bar baz",
            ),
            (
                "a hyphen<u>\u{AD}ation exam</u>\u{AD}ple with <del>soft\u{AD}hy</del>phens",
                "a hyphen\u{AD}ation exam\u{AD}ple with soft\u{AD}hyphens",
            ),
            (
                "<p>one <u>two</u>.</p><p>(<u>three</u>) four</p>fi<u>ve</u><br>(<del>six</del>)\
                 <ul><li><u>se</u>ven, <u><del>ei</del>ght</u>!</li></ul>",
                "<p>one two.</p><p>(three) four</p>five<br>(six)<ul><li>seven, eight!</li></ul>",
            ),
        ] {
            let mut compared_width_count = 0;
            for width in (40..400).step_by(5).map(f64::from) {
                let (text, plain_row_starts) = drawer.get_row_starts(plain, width);
                // Kerning across runs shifts things a little, so we skip widths where that matters.
                if drawer.get_row_starts(plain, width - 1.0).1 != plain_row_starts
                    || drawer.get_row_starts(plain, width + 1.0).1 != plain_row_starts
                {
                    continue;
                }
                // A unit wider than a row breaks between graphemes, which runs do one by one.
                let line_breaks: Vec<usize> = find_line_breaks(
                    &text,
                    PrecedingContext::PARAGRAPH_START,
                    FollowingContext::END_OF_TEXT,
                )
                .map(|line_break| line_break.byte_index)
                .collect();
                if !plain_row_starts.iter().all(|row_start| line_breaks.contains(row_start)) {
                    continue;
                }
                assert_eq!(drawer.get_row_starts(body, width), (text, plain_row_starts), "{body:?} at {width}");
                compared_width_count += 1;
            }
            assert!(compared_width_count > 0, "{body:?}");
        }
    }

    #[test]
    fn rows_keep_inline_code_padding_and_soft_hyphens_inside() {
        let mut drawer = HtmlDrawer::new();
        let pad_r = drawer.html.text_flow.inline_code_padding.right;
        // The text before each code box has to keep room for all of it, and the
        // text before the link for the hyphen after `yy`.
        for (body, code) in [
            ("some words foo<code>bar</code> qux", "bar"),
            ("some words (<code>bar baz</code>)", "bar baz"),
            ("a b c d e f<code>gh</code>", "gh"),
            ("aaaa bbbb x<a href='x'>yy<b>\u{AD}</b>zzzzzzzz</a>", ""),
        ] {
            for width in (110..300).map(|width| f64::from(width) / 2.0) {
                for run in drawer.draw(body, width) {
                    let right = if run.text == code { width - pad_r } else { width };
                    for row in 0..run.laidout_text.rows.len() {
                        let end = run.get_row_x_bounds(row).1;
                        assert!(end <= right + 0.01, "{body:?} at {width}: {:?} ends at {end}", run.text);
                    }
                }
            }
        }
    }

    #[test]
    fn code_boxes_that_wrap_start_at_the_edge() {
        let mut drawer = HtmlDrawer::new();
        let pad_l = drawer.html.text_flow.inline_code_padding.left;
        // The first box wraps after its own left margin, the second after its left padding.
        for (body, code) in [("see the <code>foo</code> call", "foo"), ("<b>world;3.5<code> \"</code>!$words</b>", " \"")] {
            let mut moved_count = 0;
            for width in (80..400).map(|width| f64::from(width) / 2.0) {
                let runs = drawer.draw(body, width);
                let index = runs.iter().position(|run| run.text == code).unwrap();
                let (before, run) = (&runs[index - 1], &runs[index]);
                if before.laidout_text.rows.len() == 1 && run.origin.y > before.origin.y {
                    assert!((run.get_row_x_bounds(0).0 - pad_l).abs() < 0.01, "{body:?} at {width}");
                    moved_count += 1;
                }
            }
            assert!(moved_count > 0, "{body:?}");
        }
    }

    #[test]
    fn text_after_a_code_box_goes_on_in_its_row() {
        let mut drawer = HtmlDrawer::new();
        // Even when the box ends right at the edge, so the space after it hangs there.
        for body in ["some words foo<code>bar</code> qux", "see the <code>foo</code> call"] {
            for width in (80..400).map(|width| f64::from(width) / 2.0) {
                let runs = drawer.draw(body, width);
                let index = runs.iter().position(|run| run.text.starts_with(' ')).unwrap();
                let (code, after) = (&runs[index - 1], &runs[index]);
                if code.laidout_text.rows.len() == 1 {
                    assert!((after.origin.y - code.origin.y).abs() < 0.01, "{body:?} at {width}");
                }
            }
        }
    }

    #[test]
    fn selection_gets_the_drawn_layout_of_code() {
        let mut drawer = HtmlDrawer::new();
        let body = "some words foo<code>bar</code> qux and <code>more code here</code>, ok";
        for width in (30..120).map(f64::from) {
            for run in drawer.draw(body, width) {
                // We draw a code run on a fresh row rather than leave its first row empty.
                if run.text == "more code here" {
                    assert!(!run.laidout_text.rows[0].glyphs.is_empty(), "at {width}");
                }
            }
        }
    }

    #[test]
    fn empty_runs_draw_nothing() {
        let mut drawer = HtmlDrawer::new();
        let margin_l = drawer.html.text_flow.inline_code_margin.left;
        let pad_l = drawer.html.text_flow.inline_code_padding.left;
        // The parser puts an empty text before the `<b>`, which is inside the code.
        let runs = drawer.draw("see <code><b>x</b>y</code> z", 300.0);
        assert!(runs.iter().all(|run| !run.text.is_empty()));
        let (see, x) = (&runs[0], &runs[1]);
        let pen_x = see.get_x(0, see.laidout_text.rows[0].width_in_lpxs);
        assert!((x.get_row_x_bounds(0).0 - pen_x - (margin_l + pad_l)).abs() < 0.01);
    }

    #[test]
    fn text_before_an_image_breaks_before_it() {
        let mut drawer = HtmlDrawer::new();
        for width in (40..200).map(f64::from) {
            let rows_alone = drawer.get_row_starts("aaaa bbbb", width).1;
            let runs = drawer.draw("aaaa bbbb<img>cccccccccccc dd", width);
            let rows_before_image: Vec<usize> =
                runs[0].laidout_text.rows[1..].iter().map(|row| row.text.start_in_parent()).collect();
            assert_eq!(rows_before_image, rows_alone, "at {width}");
        }
    }

    #[test]
    fn text_after_a_summary_breaks_like_a_new_paragraph() {
        let mut drawer = HtmlDrawer::new();
        // After a number, `,` would go on with it.
        let runs = drawer.draw("<details open><summary>1</summary>,</details>", 300.0);
        let comma = runs.iter().find(|run| run.text == ",").unwrap();
        let mut line_break_before_next_run = PrecedingContext::PARAGRAPH_START;
        line_break_before_next_run.append(",");
        assert_eq!(comma.laidout_text.line_break_before_next_run, line_break_before_next_run);
        let mut after_number = PrecedingContext::PARAGRAPH_START;
        after_number.append("1,");
        assert_ne!(after_number, line_break_before_next_run);
    }

    #[test]
    fn lookahead_follows_a_new_document() {
        let mut drawer = HtmlDrawer::new();
        let mut fresh_drawer = HtmlDrawer::new();
        // The two texts are just as long and have their nodes in the same places.
        let (old_body, new_body) = ("aaaa<b>bbbbbbbbbbbb</b>c", "aaaa<b>b</b>cccccccccccc");
        for width in (40..150).map(f64::from) {
            drawer.get_row_starts(old_body, width);
            assert_eq!(
                drawer.get_row_starts(new_body, width),
                fresh_drawer.get_row_starts(new_body, width),
                "at {width}",
            );
        }
    }

    /// Text whose `(` has to stay with the `中` after it, which is narrower as a missing glyph.
    const CJK_IN_BRACKETS: &str = "aaaa bbbb (<b>\u{4E2D}\u{6587}</b>) cc";

    #[test]
    fn lookahead_measures_again_once_a_fallback_font_arrives() {
        // With the Latin font set, the CJK fonts only load once some text needs them.
        let mut drawer = HtmlDrawer::with_font_set(FontSet::Latin);
        let mut fresh_drawer = HtmlDrawer::with_font_set(FontSet::Latin);
        let width = fresh_drawer.get_x_after(CJK_IN_BRACKETS, "\u{4E2D}") - 0.5;
        // We load the fonts of these styles first, so the CJK font is the only one that arrives next.
        drawer.draw("aaaa <b>bbbb</b> cc", width);
        // It arrives while we measure what follows `(`: the text is laid out again at once, so even
        // the first draw keeps the room a drawer that already had the font keeps.
        for width in [width].into_iter().chain((60..300).step_by(5).map(f64::from)) {
            fresh_drawer.draw("x", width);
            assert_eq!(
                drawer.get_row_starts(CJK_IN_BRACKETS, width),
                fresh_drawer.get_row_starts(CJK_IN_BRACKETS, width),
                "at {width}",
            );
        }
    }

    #[test]
    fn lookahead_measures_again_once_a_downloaded_font_arrives() {
        let mut drawer = HtmlDrawer::new();
        let mut fresh_drawer = HtmlDrawer::new();
        // Bold text asks for this CJK font after a glyph miss, and its file isn't there.
        for HtmlDrawer { cx, html, .. } in [&mut drawer, &mut fresh_drawer] {
            script_apply_eval!(cx, html, {
                text_style_bold +: {
                    font_family: mod.text.FontFamily{
                        latin := mod.text.FontMember{res: mod.res.crate_resource("makepad_widgets:resources/IBMPlexSans-SemiBold.ttf")}
                        cjk := mod.text.FontMember{res: mod.res.crate_resource("makepad_widgets:resources/downloading/LXGWWenKaiBold.ttf") lazy: 1}
                    }
                }
            });
        }
        // On the web its data comes over HTTP like this, so it shows up between two frames.
        let font_data = Rc::new(std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/LXGWWenKaiBold.ttf")).unwrap());
        let set_font_data = |cx: &Cx, data: CxScriptResourceData| {
            for resource in cx.script_data.resources.resources.borrow_mut().iter_mut() {
                if resource.abs_path.ends_with("/downloading/LXGWWenKaiBold.ttf") {
                    resource.data = data.clone();
                }
            }
            cx.script_data.resources.bump_generation();
        };
        set_font_data(&fresh_drawer.cx, CxScriptResourceData::Loaded(font_data.clone()));
        let width = fresh_drawer.get_x_after(CJK_IN_BRACKETS, "\u{4E2D}") - 0.5;
        // The first draw asks for the font, and the ones after it lay out without it until it arrives.
        set_font_data(&drawer.cx, CxScriptResourceData::Loading);
        drawer.draw(CJK_IN_BRACKETS, width);
        let row_starts_without_font = drawer.get_row_starts(CJK_IN_BRACKETS, width);
        set_font_data(&drawer.cx, CxScriptResourceData::Loaded(font_data.clone()));
        fresh_drawer.draw("x", width);
        let row_starts = drawer.get_row_starts(CJK_IN_BRACKETS, width);
        // (Windows lays CJK out with its system fonts while the download is on its way)
        if cfg!(target_os = "linux") {
            assert_ne!(row_starts, row_starts_without_font);
        }
        assert_eq!(row_starts, fresh_drawer.get_row_starts(CJK_IN_BRACKETS, width));
    }

    #[test]
    fn lookahead_measures_again_when_styles_change() {
        let body = "some words foo<b>barbazquux</b>, then (<code>code()</code>) and \"<a href='x'>a link</a>\" here";
        let mut drawer = HtmlDrawer::new();
        let mut fresh_drawer = HtmlDrawer::new();
        // Code boxes with wide left sides, so the room they keep in lpxs changes a lot with the font scale.
        for tf in [&mut drawer.html.text_flow, &mut fresh_drawer.html.text_flow] {
            tf.inline_code_margin.left = 10.0;
            tf.inline_code_padding.left = 10.0;
        }
        let font_size = drawer.html.text_flow.font_size;
        // These change without an apply, which would clear what the lookahead found.
        let set_style = |drawer: &mut HtmlDrawer, (font_size, font_scale): (f32, f32)| {
            drawer.html.text_flow.font_size = font_size;
            drawer.html.text_flow.draw_text.font_scale = font_scale;
        };
        for width in (80..400).step_by(7).map(f64::from) {
            for style in [(font_size * 1.3, 1.0), (font_size, 1.5)] {
                set_style(&mut drawer, (font_size, 1.0));
                drawer.get_row_starts(body, width);
                set_style(&mut drawer, style);
                set_style(&mut fresh_drawer, style);
                fresh_drawer.draw("x", width);
                assert_eq!(drawer.get_row_starts(body, width), fresh_drawer.get_row_starts(body, width), "{style:?} at {width}");
            }
        }
        set_style(&mut drawer, (font_size, 1.0));
        set_style(&mut fresh_drawer, (font_size, 1.0));
        // An apply can change any style, like the font of bold text.
        drawer.get_row_starts(body, 200.0);
        for HtmlDrawer { cx, html, .. } in [&mut drawer, &mut fresh_drawer] {
            script_apply_eval!(cx, html, { text_style_bold +: { font_family: mod.theme.font_italic.font_family } });
        }
        let tf = &drawer.html.text_flow;
        assert_eq!(tf.text_style_bold.font_family_id(), tf.text_style_italic.font_family_id());
        for width in (80..400).step_by(7).map(f64::from) {
            fresh_drawer.draw("x", width);
            assert_eq!(drawer.get_row_starts(body, width), fresh_drawer.get_row_starts(body, width), "at {width}");
        }
    }

    #[test]
    fn lookahead_measures_again_when_code_boxes_or_fonts_change() {
        let body = "aaaa (<code>x</code>) bbbb (<b>cc</b>) dd<code>ee</code>ff gg";
        let mut drawer = HtmlDrawer::new();
        let mut fresh_drawer = HtmlDrawer::new();
        let tf = &drawer.html.text_flow;
        let (code_margin, bold, fixed) = (tf.inline_code_margin, tf.text_style_bold.clone(), tf.text_style_fixed.clone());
        let wide_code_margin = Inset { left: 9.0, right: 6.0, ..code_margin };
        // Each of these changes one thing from the one before. We set them without an apply,
        // which would clear what the lookahead found.
        let styles = [(wide_code_margin, &bold), (code_margin, &bold), (code_margin, &fixed), (code_margin, &bold)];
        for width in (60..300).step_by(3).map(f64::from) {
            for (code_margin, text_style_bold) in styles {
                drawer.get_row_starts(body, width);
                for tf in [&mut drawer.html.text_flow, &mut fresh_drawer.html.text_flow] {
                    tf.inline_code_margin = code_margin;
                    tf.text_style_bold = text_style_bold.clone();
                }
                fresh_drawer.draw("x", width);
                assert_eq!(drawer.get_row_starts(body, width), fresh_drawer.get_row_starts(body, width), "at {width}");
            }
        }
    }

    #[test]
    fn lookahead_follows_width_changes() {
        let mut drawer = HtmlDrawer::new();
        let mut fresh_drawer = HtmlDrawer::new();
        // Code boxes move to a new row at some widths, so what's before the runs after them changes.
        let body = "aaaaaaaaaaaa<code>\u{201C}</code> <b>word</b> x<code>abc</code>(y) and \"<a href='x'>a link</a>\" here";
        for width in (40..300).chain((40..300).rev()).map(f64::from) {
            fresh_drawer.draw("x", width);
            assert_eq!(drawer.get_row_starts(body, width), fresh_drawer.get_row_starts(body, width), "at {width}");
        }
    }

    #[test]
    fn last_line_gets_truncated_after_a_link() {
        let mut drawer = HtmlDrawer::new();
        let (body, plain) = ("aaaa bbbb <a href='x'>cccc</a>dddddd", "aaaa bbbb ccccdddddd");
        let full_width = drawer.draw(plain, 1000.0)[0].get_row_x_bounds(0).1;
        drawer.html.text_flow.max_lines = 1;
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        // The link is drawn without wrapping on the last line, so what comes after it has to wrap.
        for width in (60..200).map(f64::from).filter(|width| (width - full_width).abs() > 1.0) {
            drawer.draw(body, width);
            assert_eq!(drawer.html.text_flow.is_content_truncated(), width < full_width, "at {width}");
        }
    }

    /// Returns whether a run ends with the ellipsis, whether it's the layouter's or a widget's.
    fn ends_with_ellipsis(run: &DrawnRun) -> bool {
        let last_row = run.laidout_text.rows.last().unwrap();
        run.text == "\u{2026}" || last_row.glyphs.last().is_some_and(|glyph| glyph.cluster == last_row.text.len())
    }

    #[test]
    fn the_last_line_ends_with_an_ellipsis_inside_its_edge() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        for body in [
            "aaaa bbbb <b>cccc</b> dddd",
            "aaaa bbbb <code>cccc</code> dddd",
            "aaaa bbbb <a href='x'>cccc</a> dddd",
            "aaaa bbbb <highlight>cccc</highlight> dddd",
            "aaaa <img> bbbb <img> cccc",
        ] {
            for max_lines in [1, 2] {
                drawer.html.text_flow.max_lines = max_lines;
                for width in (30..160).map(f64::from) {
                    drawer.check_rows_end_before(body, width, width, |_| true);
                    let runs = drawer.draw(body, width);
                    let is_truncated = drawer.html.text_flow.is_content_truncated();
                    assert_eq!(runs.last().is_some_and(ends_with_ellipsis), is_truncated, "{body:?} at {width}");
                }
            }
        }
    }

    #[test]
    fn lines_cut_after_a_block_or_break_end_with_an_ellipsis() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.max_lines = 1;
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        for (body, is_cut) in [
            ("<p>aaaa</p><p>bbbb</p>", true),
            ("aaaa<br>bbbb", true),
            ("<ul><li>aaaa</li><li>bbbb</li></ul>", true),
            ("aaaa<blockquote>bbbb</blockquote>", true),
            // These show up below the line even without text.
            ("aaaa<hr>", true),
            ("aaaa<blockquote></blockquote>", true),
            ("aaaa<table><tr><td></td></tr></table>", true),
            ("aaaa<br>", false),
            ("<p>aaaa</p><p></p>", false),
            ("aaaa<a href='x'></a>", false),
        ] {
            let runs = drawer.draw(body, 300.0);
            assert_eq!(runs.last().is_some_and(ends_with_ellipsis), is_cut, "{body:?}");
            assert_eq!(drawer.html.text_flow.is_content_truncated(), is_cut, "{body:?}");
        }
    }

    #[test]
    fn a_collapsed_summary_is_only_cut_by_what_follows_its_details() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.max_lines = 1;
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        // The long body would leave no room after the image or the link if it went on in the summary's row.
        let long_body = "cccccccccccccccccccccccccccccccccccccccccccccccccc";
        for (body, is_cut) in [
            (format!("<details><summary>aaaa <img></summary>{long_body}</details>"), false),
            (format!("<details><summary>aaaa <a href='x'>bbbb</a></summary>{long_body}</details>"), false),
            ("<details><summary>aaaa <img></summary>cccc</details>dddd".to_string(), true),
            ("<details><summary>aaaa <a href='x'>bbbb</a></summary>cccc</details>dddd".to_string(), true),
        ] {
            drawer.draw(&body, 300.0);
            assert_eq!(drawer.html.text_flow.is_content_truncated(), is_cut, "{body:?}");
            // Once it's open, its body goes on in the summary's row, and gets cut.
            drawer.set_details_open(true);
            drawer.draw(&body, 300.0);
            assert!(drawer.html.text_flow.is_content_truncated(), "{body:?} when open");
            drawer.set_details_open(false);
            drawer.draw(&body, 300.0);
            assert_eq!(drawer.html.text_flow.is_content_truncated(), is_cut, "{body:?} when closed again");
        }
    }

    /// A header row's ground spans that row and keeps its size, wherever a header row is
    /// decided: in a thead, or by cells all th. A table nested in a later row, or a code box
    /// in the row itself, begins and ends blocks of its own, and none of them resizes it.
    #[test]
    fn a_header_rows_ground_spans_that_row_alone() {
        let mut drawer = HtmlDrawer::new();
        for body in [
            "<table><tr><th><probe></probe>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
            "<table><thead><tr><th><probe></probe>H</th></tr></thead><tr><td>x<table><tr><th>n</th></tr></table></td></tr></table>",
            "<table><thead><tr><th><probe></probe>H<pre>code</pre></th></tr></thead><tr><td>1</td></tr></table>",
        ] {
            drawer.draw(body, 300.0);
            let ground = drawer
                .html
                .text_flow
                .items
                .as_ref()
                .unwrap()
                .values()
                .find_map(|(widget, _)| widget.borrow::<GroundProbe>().map(|probe| probe.ground))
                .expect("the probe was drawn");
            let ground = ground.rect(&drawer.cx);
            // Rows are noted as they end, so the header row, which ends first, comes first.
            let row = drawer.html.text_flow.table_rows[0].clone();
            assert!(ground.size.x > 0.0, "{body:?}: no ground under the header row");
            assert_eq!((ground.pos.y, ground.pos.y + ground.size.y), (row.start, row.end), "{body:?}");
        }
    }

    #[test]
    fn tables_keep_to_the_line_budget() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        for (body, max_lines, shown) in [
            // A nested table after the cut is skipped whole.
            ("aaaa<table><tr><td><table><tr><td>x</td></tr></table></td><td>y</td></tr></table>", 1, ["aaaa"].as_slice()),
            // Cells without a row stack up, like rows.
            ("<table><td>aaaa</td><td>bbbb</td></table>", 1, ["aaaa"].as_slice()),
            // A table in a cell doesn't make the row forget its taller first cell.
            (
                "<table><tr><td>aaaa<br>bbbb</td><td><table><tr><td>x</td></tr></table></td></tr></table>cccc",
                2,
                ["aaaa", "bbbb", "x"].as_slice(),
            ),
        ] {
            drawer.html.text_flow.max_lines = max_lines;
            let runs = drawer.draw(body, 300.0);
            let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
            assert_eq!(texts, shown, "{body:?}");
            assert!(drawer.html.text_flow.is_content_truncated(), "{body:?}");
        }
    }

    #[test]
    fn lookahead_follows_max_lines_and_text_overflow() {
        let body = "aaaa bbbb <b>cccc</b> dddd <img> eeee <a href='x'>ffff gggg</a> hhhh<br>iiii";
        let mut drawer = HtmlDrawer::new();
        let mut fresh_drawer = HtmlDrawer::new();
        // These change without an apply, like when a preview expands and collapses again.
        let limits = [
            (0, TextOverflow::Ellipsis),
            (1, TextOverflow::Ellipsis),
            (2, TextOverflow::Clip),
            (2, TextOverflow::Ellipsis),
            (0, TextOverflow::Clip),
            (1, TextOverflow::Ellipsis),
        ];
        for width in (60..300).step_by(7).map(f64::from) {
            for (max_lines, text_overflow) in limits {
                for tf in [&mut drawer.html.text_flow, &mut fresh_drawer.html.text_flow] {
                    tf.max_lines = max_lines;
                    tf.text_overflow = text_overflow;
                }
                fresh_drawer.draw("x", width);
                assert_eq!(
                    drawer.get_shown_glyph_counts(body, width),
                    fresh_drawer.get_shown_glyph_counts(body, width),
                    "{max_lines} lines, {text_overflow:?}, at {width}",
                );
            }
        }
    }

    #[test]
    fn finding_the_room_after_a_run_takes_time_linear_in_what_follows() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.max_lines = 1;
        // `aaaa` has no room for the long word's first letter and the ellipsis, so only the room after it reads the word.
        let mut get_room_time = |length: usize| {
            (0..3)
                .map(|round| {
                    let body = format!("aaaa <b>{length}{round}{}</b>", "x".repeat(length));
                    // Clip needs no room, so this draw only shapes the word, which the layouter does either way.
                    drawer.html.text_flow.text_overflow = TextOverflow::Clip;
                    drawer.draw(&body, 30.0);
                    drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
                    let start_time = Cx::monotonic_now();
                    drawer.draw(&body, 30.0);
                    let room_time = Cx::monotonic_now() - start_time;
                    assert!(drawer.html.text_flow.is_content_truncated());
                    room_time
                })
                .fold(f64::INFINITY, f64::min)
        };
        let (short_time, long_time) = (get_room_time(1000), get_room_time(16000));
        // Sixteen times the text takes about sixteen times as long, where a quadratic search takes about 256 times.
        assert!(long_time < short_time * 48.0, "{short_time} s for 1000 chars, but {long_time} s for 16000");
    }

    #[test]
    fn only_the_last_run_of_a_widget_ends_with_what_follows_it() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.max_lines = 1;
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        let runs = drawer.draw("the answer is <spoiler>42</spoiler><br>next line", 300.0);
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, ["the answer is ", " [Spoiler]  ", "42"]);
        assert!(!ends_with_ellipsis(&runs[1]) && ends_with_ellipsis(&runs[2]));
        // A spoiler that doesn't fit after its reason is hidden from there, so the reason stays.
        let mut hidden_count = 0;
        for width in (60..300).map(f64::from) {
            let runs = drawer.draw("the answer is <spoiler>42</spoiler>", width);
            let Some(reason) = runs.iter().find(|run| run.text == " [Spoiler]  ") else {
                continue;
            };
            if let Some(ellipsis) = runs.iter().find(|run| run.text == "\u{2026}") {
                assert!(ellipsis.get_row_x_bounds(0).0 >= reason.get_ink_end_x(0) - 0.5, "at {width}");
                hidden_count += 1;
            }
        }
        assert!(hidden_count > 0);
    }

    #[test]
    fn clip_cuts_widgets_without_an_ellipsis() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.text_overflow = TextOverflow::Clip;
        for body in [
            "aaaa bbbb <pill></pill> cccc",
            "aaaa bbbb <a href='x'>cccc dddd</a> eeee",
            "aaaa bbbb <highlight>cccc dddd</highlight> eeee",
            "aaaa <spoiler>42</spoiler> bbbb",
        ] {
            for max_lines in [1, 2] {
                drawer.html.text_flow.max_lines = max_lines;
                for width in (30..200).map(f64::from) {
                    let runs = drawer.draw(body, width);
                    assert!(!runs.iter().any(ends_with_ellipsis), "{body:?} at {width}");
                }
            }
        }
    }

    #[test]
    fn list_items_that_start_with_a_widget_take_their_lines() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.max_lines = 1;
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        let runs = drawer.draw("<ul><li><img> aaaa</li><li><img> bbbb</li></ul>", 300.0);
        assert!(!runs.iter().any(|run| run.text.contains("bbbb")));
        assert!(drawer.html.text_flow.is_content_truncated());
        // A widget too wide for the marker's row can only go below it while there are lines left for both.
        for max_lines in [1, 2] {
            drawer.html.text_flow.max_lines = max_lines;
            let runs = drawer.draw("<ul><li><wide></wide> aaaa</li><li>bbbb</li></ul>", 300.0);
            let mut row_tops: Vec<f64> = runs.iter().map(|run| run.origin.y).collect();
            row_tops.dedup_by(|top, other_top| (*top - *other_top).abs() < 1.0);
            assert_eq!(row_tops.len(), max_lines, "{max_lines} lines");
            assert!(!runs.iter().any(|run| run.text.contains("bbbb")), "{max_lines} lines");
        }
    }

    #[test]
    fn what_gets_cut_adds_no_height() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        let mut get_height = |body: &str, max_lines| {
            drawer.html.text_flow.max_lines = max_lines;
            drawer.draw(body, 300.0);
            drawer.html.text_flow.area.rect(&drawer.cx).size.y
        };
        for (body, max_lines, shown) in [
            ("aaaa<br>bbbb<br>cccc<br>dddd", 1, "aaaa"),
            ("aaaa<br>bbbb<br>cccc<br>dddd", 2, "aaaa<br>bbbb"),
            ("aaaa<ul><li>bbbb</li><li>cccc</li><li>dddd</li></ul>", 1, "aaaa"),
            ("<ul><li>aaaa</li><li>bbbb</li><li>cccc</li></ul>", 1, "<ul><li>aaaa</li></ul>"),
        ] {
            let (height, shown_height) = (get_height(body, max_lines), get_height(shown, 0));
            assert!((height - shown_height).abs() < 0.01, "{body:?}: {height} vs {shown_height}");
        }
    }

    #[test]
    fn empty_widgets_keep_room_for_the_ellipsis_before_them() {
        let mut drawer = HtmlDrawer::new();
        drawer.html.text_flow.max_lines = 1;
        drawer.html.text_flow.text_overflow = TextOverflow::Ellipsis;
        // The pill draws with no text in it, so the text before it keeps room for the ellipsis in its place.
        for width in (60..200).map(f64::from) {
            let runs = drawer.draw("aaaa bbbb cccc<pill></pill>", width);
            let Some(ellipsis) = runs.iter().find(|run| run.text == "\u{2026}") else {
                continue;
            };
            for run in runs.iter().filter(|run| run.text != "\u{2026}") {
                assert!(ellipsis.get_row_x_bounds(0).0 >= run.get_ink_end_x(0) - 0.5, "at {width}");
            }
        }
        // And the line it's on comes after the cut.
        drawer.draw("aaaa<br><pill></pill>", 300.0);
        assert!(drawer.html.text_flow.is_content_truncated());
    }

    #[test]
    fn empty_elements_keep_no_room_for_the_text_after_them() {
        let mut drawer = HtmlDrawer::new();
        // Nothing can break around the word joiners, so the empty links stay glued to the text.
        for body in ["xx yy aaaa\u{2060}<a href='x'></a>bbbbbb cc", "xx yy 1\u{2060}<a href='x'></a>000000 cc"] {
            for width in (60..200).map(f64::from) {
                drawer.check_rows_end_before(body, width, width, |_| true);
            }
        }
    }

    #[test]
    fn zero_width_text_takes_no_room_past_the_edge() {
        let mut drawer = HtmlDrawer::new();
        // A code box's margin can end past the edge, and so does the zero width space after it.
        for width in (120..400).map(|width| f64::from(width) / 2.0) {
            drawer.check_rows_end_before("aaaa <code>cccc</code>\u{200B}dd ee", width, width, |_| true);
        }
    }

    #[test]
    fn lines_with_only_widgets_are_as_tall_as_text() {
        let mut drawer = HtmlDrawer::new();
        let mut get_height = |body: &str| {
            drawer.draw(body, 300.0);
            drawer.html.text_flow.area.rect(&drawer.cx).size.y
        };
        // The zero width spaces give these lines the height of a line of text.
        for (body, body_with_text) in [
            ("<img>", "<img>\u{200B}"),
            ("<p><img></p>", "<p><img>\u{200B}</p>"),
            ("aaa<br><img><br>bbb", "aaa<br><img>\u{200B}<br>bbb"),
        ] {
            let (height, height_with_text) = (get_height(body), get_height(body_with_text));
            assert!((height - height_with_text).abs() < 0.01, "{body:?}: {height} vs {height_with_text}");
        }
    }

    #[test]
    fn code_boxes_dont_start_with_only_white_space() {
        let mut drawer = HtmlDrawer::new();
        let pad_l = drawer.html.text_flow.inline_code_padding.left;
        // Nothing can break before these code runs, and their first unit is the white space.
        for (body, code) in [("aaaa bbbb<code> cc</code> dd", " cc"), ("word<code>  spaced</code> after", "  spaced")] {
            let mut moved_count = 0;
            for width in (70..250).map(f64::from) {
                let runs = drawer.draw(body, width);
                let run = runs.iter().find(|run| run.text == code).unwrap();
                assert!(!run.laidout_text.rows[0].text.chars().all(is_hangable_white_space), "{body:?} at {width}");
                if (run.get_row_x_bounds(0).0 - pad_l).abs() < 0.01 {
                    moved_count += 1;
                }
            }
            assert!(moved_count > 0, "{body:?}");
        }
    }

    #[test]
    fn highlighted_text_keeps_its_box_inside() {
        let mut drawer = HtmlDrawer::new();
        let pad_r = drawer.html.text_flow.inline_code_padding.right;
        // Html can't know that a `highlight` draws a box, so the text before it keeps room for its text only.
        for (body, highlighted) in [
            ("foo<highlight>barbazquux</highlight> qux and more words here", ["barbazquux"].as_slice()),
            ("word<highlight>joined</highlight> word another<highlight>(paren)</highlight>.", ["joined", "(paren)"].as_slice()),
        ] {
            for width in (100..300).map(f64::from) {
                drawer.check_rows_end_before(body, width, width - pad_r, |text| highlighted.contains(&text));
            }
        }
    }

    #[test]
    fn a_mark_landing_inside_a_character_is_floored_to_its_start() {
        // "cafe" with an acute on the e: that character is two bytes, at 3..5.
        let text = "caf\u{e9}";
        assert_eq!(floor_char_boundary(text, 3), 3);
        assert_eq!(floor_char_boundary(text, 4), 3);
        assert_eq!(floor_char_boundary(text, 5), 5);
    }

    #[test]
    fn a_mark_past_the_end_is_floored_to_the_end() {
        let text = "caf\u{e9}";
        assert_eq!(floor_char_boundary(text, 900), 5);
        assert_eq!(floor_char_boundary("", 4), 0);
    }
}

#[cfg(test)]
mod wipe_tests {
    use super::StreamWipe;

    /// Tokens arrive with pauses; every char must be fully shown within
    /// 200 ms of being drawn, and the wipe must stop asking for frames.
    #[test]
    fn every_char_finishes_fast_and_the_wipe_idles() {
        let fade = 24.0;
        let mut w = StreamWipe::default();
        w.reset();
        let frame = 1.0 / 60.0;
        let mut t = 1.0;
        let mut chars = 0.0;
        // (chars added, pause after in seconds): bursts, a token stream,
        // a long stall, a final burst.
        let script: Vec<(f32, f64)> = vec![(4.0, 0.05), (6.0, 0.04), (5.0, 0.6), (120.0, 0.03), (3.0, 1.5), (40.0, 0.0)];
        let mut pending: Vec<(f32, f64)> = Vec::new(); // (char index, drawn at)
        for (add, pause) in script {
            chars += add;
            let mut wants = w.drawn(chars, fade);
            pending.push((chars, t));
            // Frames come only while the wipe asks; the clock runs regardless.
            let end = t + pause.max(0.3);
            while t < end {
                t += frame;
                if wants {
                    wants = w.frame(t, fade);
                }
                pending.retain(|(i, at)| {
                    let full = w.front() >= i + fade;
                    assert!(full || t - at <= 0.2, "char {i} drawn at {at} still fading after {:.3}s", t - at);
                    !full
                });
                if t - (end - pause.max(0.3)) >= pause && pause > 0.0 && pause < 0.3 {
                    break;
                }
            }
            assert!(pause < 0.3 || !wants, "still animating after a {pause}s pause");
        }
        assert!(pending.is_empty());
        // Run on until it says stop; it must, and quickly.
        let mut n = 0;
        while w.frame(t, fade) {
            t += frame;
            n += 1;
            assert!(n < 30, "wipe never finished");
        }
        assert!(w.done(fade));
        assert!(!w.drawn(chars, fade), "a redraw of the same text needs no frames");
    }

    #[test]
    fn plain_text_is_never_touched() {
        let mut w = StreamWipe::default();
        assert!(!w.drawn(500.0, 24.0));
        assert!(w.done(24.0));
    }
}
