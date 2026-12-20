#![forbid(unsafe_code)]
//! Computed style: the values layout and paint read.
//!
//! [`ComputedStyle`] is an [`InheritedStyle`] shared between an element and
//! every descendant that changes none of it, a per-element [`BoxStyle`] and
//! the element's custom properties.

use crate::layout_props::{BackgroundClip, BorderCollapse};
pub use crate::bg_parse::{BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize, BgPicture, RepeatAxis};
pub use crate::mask_border::{BorderImage, Side as BorderImageSide};
pub use crate::container::ContainerType;
pub use crate::counters::ContentItem;
pub use crate::effects::{ClipPath, Filter, ShapeRadius};
pub use crate::mask::{MaskComposite, MaskMode, MaskStyle};
pub use crate::gradient::{Gradient, GradientShape, GradientStopSpec, LinearCorner, RadialExtent};
pub use crate::text_props::{Hyphens, LineClamp, TabSize, TextShadow, TextWrap, MAX_TAB_STOP, MAX_TEXT_SHADOWS};
use crate::values::{LengthOrAuto, LengthPercentage};
use makepad_web_types::text::FontFamilies;
use makepad_web_types::{BlendMode, Color, EdgeSizes, FontSpec};
pub use crate::style_groups::{EffectsGroup, GridGroup, MiscGroup, PaintGroup, PosGroup, SizeLimits};
use std::sync::Arc;

pub use crate::prop_id::*;

/// The viewport media queries and viewport units are evaluated against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportCtx {
    pub width: f32,
    pub height: f32,
    /// Device pixels per CSS pixel.
    pub dpi: f32,
    pub dark_mode: bool,
}

impl Default for ViewportCtx {
    fn default() -> Self {
        Self { width: 1024.0, height: 768.0, dpi: 1.0, dark_mode: false }
    }
}

pub use crate::custom_props::CustomProperties;

#[derive(Clone, Debug, Default)]
pub struct ComputedStyle {
    pub inherited: Arc<InheritedStyle>,
    pub box_style: BoxStyle,
    pub custom_properties: Arc<CustomProperties>,
}

impl ComputedStyle {
    /// The style of an anonymous box inside an element with this style:
    /// inherited properties carried over, everything else initial, `display: block`.
    pub fn anonymous_block(&self) -> ComputedStyle {
        let mut box_style = BoxStyle { display: Display::Block, ..BoxStyle::default() };
        // A bidi override or `plaintext` governs the text, whichever box holds it
        // (CSS Writing Modes 4 §2.4.2).
        let bidi = self.box_style.ext.as_deref().and_then(|e| e.extra(crate::PropId::UnicodeBidi));
        if let Some(bidi @ ("bidi-override" | "isolate-override" | "plaintext")) = bidi {
            box_style.ext.get_or_insert_with(Default::default).set_extra(crate::PropId::UnicodeBidi, Some(bidi.to_owned()));
        }
        ComputedStyle { inherited: self.inherited.clone(), box_style, custom_properties: self.custom_properties.clone() }
    }

    pub fn has_transform(&self) -> bool {
        self.box_style.has_transform()
    }

    pub fn is_positioned(&self) -> bool {
        self.box_style.position != Position::Static
    }

    pub fn is_out_of_flow(&self) -> bool {
        matches!(self.box_style.position, Position::Absolute | Position::Fixed)
    }
}

/// Top, right, bottom, left.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edges<T> {
    pub top: T,
    pub right: T,
    pub bottom: T,
    pub left: T,
}

impl<T> Edges<T> {
    /// Side `i`: 0 top, 1 right, 2 bottom, 3 left.
    pub fn side(&self, i: usize) -> &T {
        match i {
            0 => &self.top,
            1 => &self.right,
            2 => &self.bottom,
            _ => &self.left,
        }
    }

    pub fn side_mut(&mut self, i: usize) -> &mut T {
        match i {
            0 => &mut self.top,
            1 => &mut self.right,
            2 => &mut self.bottom,
            _ => &mut self.left,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Display {
    None,
    Block,
    #[default]
    Inline,
    InlineBlock,
    Flex,
    InlineFlex,
    Grid,
    InlineGrid,
    Table,
    InlineTable,
    TableRowGroup,
    TableHeaderGroup,
    TableFooterGroup,
    TableRow,
    TableCell,
    TableCaption,
    TableColumn,
    TableColumnGroup,
    ListItem,
    Contents,
    FlowRoot,
}

impl Display {
    /// True for the displays whose box sits in a line.
    pub fn is_inline_level(self) -> bool {
        matches!(
            self,
            Display::Inline
                | Display::InlineBlock
                | Display::InlineFlex
                | Display::InlineGrid
                | Display::InlineTable
        )
    }

    /// The block-level equivalent (CSS Display 3 §2.7); `none` and `contents` stay.
    pub fn blockify(self) -> Self {
        match self {
            Display::InlineFlex => Display::Flex,
            Display::InlineGrid => Display::Grid,
            Display::InlineTable => Display::Table,
            Display::None | Display::Contents | Display::Flex | Display::Grid | Display::Table => self,
            Display::ListItem | Display::FlowRoot => self,
            _ => Display::Block,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Position {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Float {
    #[default]
    None,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clear {
    #[default]
    None,
    Left,
    Right,
    Both,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoxSizing {
    #[default]
    ContentBox,
    BorderBox,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Overflow {
    #[default]
    Visible,
    Hidden,
    Scroll,
    Auto,
    Clip,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlexDirection {
    #[default]
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

impl FlexDirection {
    pub fn is_row(self) -> bool {
        matches!(self, FlexDirection::Row | FlexDirection::RowReverse)
    }

    pub fn is_reverse(self) -> bool {
        matches!(self, FlexDirection::RowReverse | FlexDirection::ColumnReverse)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlexWrap {
    #[default]
    NoWrap,
    Wrap,
    WrapReverse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JustifyContent {
    #[default]
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlignItems {
    #[default]
    Normal,
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlignSelf {
    #[default]
    Auto,
    Normal,
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
}

impl AlignSelf {
    /// The alignment of an item, falling back to its container's `align-items`.
    pub fn resolve(self, container: AlignItems) -> AlignItems {
        match self {
            AlignSelf::Auto => container,
            AlignSelf::Normal => AlignItems::Normal,
            AlignSelf::Stretch => AlignItems::Stretch,
            AlignSelf::FlexStart => AlignItems::FlexStart,
            AlignSelf::FlexEnd => AlignItems::FlexEnd,
            AlignSelf::Center => AlignItems::Center,
            AlignSelf::Baseline => AlignItems::Baseline,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlignContent {
    #[default]
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

/// `text-overflow` (CSS Overflow 4 §4.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextOverflow {
    #[default]
    Clip,
    Ellipsis,
}

/// `isolation` (Compositing 1 §3.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Isolation {
    #[default]
    Auto,
    Isolate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum VerticalAlign {
    #[default]
    Baseline,
    Top,
    Middle,
    Bottom,
    TextTop,
    TextBottom,
    Sub,
    Super,
    /// Raised by this many pixels.
    Length(f32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextAlign {
    #[default]
    Start,
    End,
    Left,
    Right,
    Center,
    Justify,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhiteSpace {
    #[default]
    Normal,
    NoWrap,
    Pre,
    PreWrap,
    PreLine,
    BreakSpaces,
}

impl WhiteSpace {
    /// True when runs of spaces and tabs collapse to one space.
    pub fn collapses_spaces(self) -> bool {
        matches!(self, WhiteSpace::Normal | WhiteSpace::NoWrap | WhiteSpace::PreLine)
    }

    /// True when a newline in the text breaks the line.
    pub fn preserves_newlines(self) -> bool {
        !matches!(self, WhiteSpace::Normal | WhiteSpace::NoWrap)
    }

    /// True when lines may wrap at soft break opportunities.
    pub fn wraps(self) -> bool {
        !matches!(self, WhiteSpace::NoWrap | WhiteSpace::Pre)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextTransform {
    #[default]
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverflowWrap {
    #[default]
    Normal,
    Anywhere,
    BreakWord,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WordBreak {
    #[default]
    Normal,
    BreakAll,
    KeepAll,
    BreakWord,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    #[default]
    Visible,
    Hidden,
    Collapse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointerEvents {
    #[default]
    Auto,
    None,
    VisiblePainted,
    VisibleFill,
    VisibleStroke,
    Visible,
    Painted,
    Fill,
    Stroke,
    All,
    BoundingBox,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cursor {
    #[default]
    Auto,
    Default,
    Pointer,
    Text,
    Move,
    Crosshair,
    NotAllowed,
}

impl Cursor {
    /// The cursor drawn for a `cursor` keyword.
    pub fn for_keyword(kw: &str) -> Self {
        match kw {
            "auto" => Cursor::Auto,
            "pointer" => Cursor::Pointer,
            "text" | "vertical-text" => Cursor::Text,
            "move" | "grab" | "grabbing" | "all-scroll" => Cursor::Move,
            "crosshair" => Cursor::Crosshair,
            "not-allowed" | "no-drop" => Cursor::NotAllowed,
            _ => Cursor::Default,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ListStyleType {
    #[default]
    Disc,
    Circle,
    Square,
    Decimal,
    DecimalLeadingZero,
    LowerAlpha,
    UpperAlpha,
    LowerRoman,
    UpperRoman,
    LowerGreek,
    Armenian,
    Georgian,
    None,
    DisclosureOpen,
    DisclosureClosed,
    /// A string, anonymous or named marker, by its owning engine’s handle.
    Custom(u64),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Ltr,
    Rtl,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LineHeight {
    /// The font's own line height.
    #[default]
    Normal,
    /// A multiple of the element's font size.
    Number(f32),
    Px(f32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextDecorationLine {
    pub underline: bool,
    pub overline: bool,
    pub line_through: bool,
    /// Kept for serialization; nothing is drawn for it.
    pub blink: bool,
    /// `spelling-error` or `grammar-error`: drawn only over the errors the UA marks.
    pub error: Option<DecorationError>,
}

/// The UA-styled error decorations of `text-decoration-line`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecorationError {
    Spelling,
    Grammar,
}

impl TextDecorationLine {
    /// True when no line is drawn.
    pub fn is_none(self) -> bool {
        !self.underline && !self.overline && !self.line_through
    }

    /// The value in canonical order (`underline overline line-through blink`).
    pub fn css(self) -> String {
        let names: Vec<&str> = [(self.underline, "underline"), (self.overline, "overline"), (self.line_through, "line-through"), (self.blink, "blink")]
            .into_iter().filter(|(on, _)| *on).map(|(_, n)| n).collect();
        match self.error {
            Some(DecorationError::Spelling) => "spelling-error".into(),
            Some(DecorationError::Grammar) => "grammar-error".into(),
            None if names.is_empty() => "none".into(),
            None => names.join(" "),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShadow {
    pub offset_x: f32,
    pub offset_y: f32,
    pub blur: f32,
    pub spread: f32,
    pub color: Color,
    pub inset: bool,
}

/// The `content` of a `::before` or `::after` box.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Content {
    #[default]
    Normal,
    None,
    Text(String),
    /// A value with `counter()` or `counters()`; the tree walk turns it into text.
    Items(Vec<ContentItem>),
}

/// Properties that inherit. Shared by reference down the tree.
#[derive(Clone, Debug, PartialEq)]
pub struct InheritedStyle {
    pub color: Color,
    /// Shared with every [`FontSpec`] built from this style.
    pub font_family: FontFamilies,
    /// In pixels.
    pub font_size: f32,
    /// 100..=900.
    pub font_weight: u16,
    pub font_italic: bool,
    pub line_height: LineHeight,
    pub text_align: TextAlign,
    pub white_space: WhiteSpace,
    pub text_transform: TextTransform,
    pub text_indent: LengthPercentage,
    pub overflow_wrap: OverflowWrap,
    pub word_break: WordBreak,
    pub visibility: Visibility,
    pub cursor: Cursor,
    pub pointer_events: PointerEvents,
    pub list_style_type: ListStyleType,
    pub border_collapse: BorderCollapse,
    pub border_spacing_h: f32,
    pub border_spacing_v: f32,
    pub text_wrap: TextWrap,
    pub hyphens: Hyphens,
    pub color_scheme: crate::registered::ColorScheme,
    /// `letter-spacing` and `word-spacing` in px; `normal` is zero.
    pub letter_spacing: f32,
    pub word_spacing: f32,
    pub tab_size: TabSize,
    pub quotes: crate::counters::Quotes,
    /// `accent-color`; `None` is `auto`.
    pub accent_color: Option<Color>,
    /// `caret-color`; `None` is `auto`, the text colour.
    pub caret_color: Option<Color>,
    /// `text-shadow`, first shadow on top; empty for `none`.
    pub text_shadow: Arc<[TextShadow]>,
    pub direction: Direction,
    /// The root element's font size, which `rem` resolves against.
    pub root_font_size: f32,
    /// The root element's used line height, which `rlh` resolves against.
    pub root_line_height: f32,
    /// True when the root element's primary font is Ahem.
    pub root_font_ahem: bool,
    #[doc(hidden)]
    pub ext: Option<Arc<crate::style_ext::InheritedExt>>,
}

impl InheritedStyle {
    /// Computed CSS weight. Font matching uses the nearest integral weight.
    pub fn computed_font_weight(&self) -> f32 {
        self.ext.as_ref().and_then(|e| e.extra(PropId::FontWeight))
            .and_then(|v| v.parse().ok()).unwrap_or(self.font_weight as f32)
    }

    pub fn set_computed_font_weight(&mut self, weight: f32) {
        self.font_weight = weight.round() as u16;
        let fraction = ((weight - weight.round()).abs() > 0.0001).then(|| weight.to_string());
        if fraction.is_some() || self.ext.as_ref().is_some_and(|e| e.extra(PropId::FontWeight).is_some()) {
            Arc::make_mut(self.ext.get_or_insert_with(Default::default)).set_extra(PropId::FontWeight, fraction);
        }
    }

    /// The font text of this element is measured and drawn with.
    pub fn font(&self) -> FontSpec {
        FontSpec {
            families: Arc::clone(&self.font_family),
            size_px: self.used_font_size(),
            weight: self.font_weight,
            italic: self.font_italic,
            letter_spacing: self.letter_spacing,
            word_spacing: self.word_spacing,
        }
    }

    /// The size the font is measured and drawn at (`font-size-adjust`, CSS Fonts 5 §2).
    pub fn used_font_size(&self) -> f32 {
        self.font_size * self.ext.as_ref().and_then(|e| e.size_scale).unwrap_or(1.0)
    }

    /// The used line height; `normal` is the font's own, given by the caller.
    pub fn line_height_px(&self, font_line_height: f32) -> f32 {
        match self.line_height {
            LineHeight::Normal => font_line_height,
            LineHeight::Number(n) => n * self.font_size,
            LineHeight::Px(v) => v,
        }
    }
}

/// Properties that do not inherit.
///
/// The box model and the flow scalars layout reads for every box sit inline;
/// the rest sit in six shared reset groups ([`crate::style_groups`]) read
/// through `bs.paint.x` and written through `bs.paint_mut().x`.
#[derive(Clone, Debug)]
pub struct BoxStyle {
    /// A matched declaration can change with the viewport, including
    /// lengths introduced by substituting a custom property.
    pub reads_viewport: bool,
    pub inherits_color: bool,
    pub inherits_font_size: bool,
    pub display: Display,
    pub position: Position,
    pub float: Float,
    pub clear: Clear,
    pub overflow_x: Overflow,
    pub overflow_y: Overflow,
    pub flex_direction: FlexDirection,
    pub flex_wrap: FlexWrap,
    pub justify_content: JustifyContent,
    /// Normal and stretch distribute spare space to auto-sized grid tracks.
    pub justify_content_stretch: bool,
    pub align_items: AlignItems,
    pub align_self: AlignSelf,
    pub align_content: AlignContent,
    /// True on a flex or grid container: its children are blockified.
    pub blockify_children: bool,
    pub width: LengthOrAuto,
    pub height: LengthOrAuto,
    pub margin: Edges<LengthOrAuto>,
    pub padding: Edges<LengthPercentage>,
    /// Used border widths: zero on a side whose style is `none` or `hidden`.
    pub border_width: EdgeSizes,
    /// The style of the element's `::first-letter`, when a rule gives it one.
    pub first_letter: Option<Arc<ComputedStyle>>,
    pub limits: Arc<SizeLimits>,
    pub pos: Arc<PosGroup>,
    pub paint: Arc<PaintGroup>,
    pub fx: Arc<EffectsGroup>,
    pub grid: Arc<GridGroup>,
    pub misc: Arc<MiscGroup>,
    pub anim: Option<Arc<crate::anim::AnimProps>>,
    #[doc(hidden)]
    pub ext: Option<Box<crate::style_ext::StyleExt>>,
}

impl BoxStyle {
    #[inline]
    pub fn row_gap_is_normal(&self) -> bool {
        self.limits.row_gap_normal && self.limits.row_gap == LengthPercentage::ZERO
    }

    #[inline]
    pub fn column_gap_is_normal(&self) -> bool {
        self.limits.column_gap_normal && self.limits.column_gap == LengthPercentage::ZERO
    }

    /// The CSS 2 `clip` rectangle when it applies: on an absolutely positioned box.
    pub fn legacy_clip(&self) -> Option<[Option<f32>; 4]> {
        self.fx.clip.filter(|_| matches!(self.position, Position::Absolute | Position::Fixed))
    }

    /// True when content is clipped to the padding box.
    pub fn clips_overflow(&self) -> bool {
        self.overflow_x != Overflow::Visible || self.overflow_y != Overflow::Visible
    }

    /// Which axes clip their overflow: `(x, y)`. `overflow-x: clip` beside
    /// `overflow-y: visible` clips only horizontally (Overflow 3 §3.1).
    pub fn clip_axes(&self) -> (bool, bool) {
        (self.overflow_x != Overflow::Visible, self.overflow_y != Overflow::Visible)
    }

    /// True when the box is the containing block of its absolutely
    /// positioned and fixed descendants whatever its `position`: a
    /// transform, a filter or a backdrop filter (Filter Effects 1 §5), a
    /// `perspective` or `transform-style: preserve-3d` (Transforms 2 §4-5),
    /// or layout or paint containment (Containment 2 §3.2-3.3).
    pub fn establishes_abs_cb(&self) -> bool {
        self.establishes_root_cb() || !self.fx.filter.is_empty() || !self.fx.backdrop_filter.is_empty()
            || self.will_change_filter()
    }

    /// The document root is exempt from the filter containing-block rule.
    pub fn establishes_root_cb(&self) -> bool {
        self.has_transform() || self.will_change_fixed_cb_without_filter()
            || self.has_perspective() || self.transform_style_preserve_3d()
            || self.has_paint_containment() || self.has_layout_containment()
    }

    /// True when the box is a query container (Containment 3 §3.1).
    pub fn is_query_container(&self) -> bool {
        self.is_size_container() || self.fx.scroll_state_container || self.fx.anchored_container
    }

    /// Whether a style pass lists the box among the query containers: a query container, or,
    /// while a sheet asks for containers by name alone (`named`), a box with a `container-name`.
    pub fn holds_query_container(&self, named: bool) -> bool {
        self.display != Display::None && (self.is_query_container() || named && !self.fx.container_names.is_empty())
    }

    /// True for `size` and `inline-size` containers: an independent formatting
    /// context whose intrinsic inline size (and, for `size`, block size) is
    /// computed as if it were empty. `scroll-state` alone contains nothing.
    pub fn is_size_container(&self) -> bool {
        self.fx.container_type != ContainerType::Normal
    }

    /// True when overflow makes a scroll container (and so a BFC):
    /// `hidden`, `scroll` or `auto` on either axis, not `visible` or `clip`.
    pub fn is_scroll_container(&self) -> bool {
        matches!(self.overflow_x, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
            || matches!(self.overflow_y, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
    }

    pub fn has_background_image(&self) -> bool {
        self.paint.background_images.iter().any(|img| !matches!(img, BackgroundImage::None))
    }

    /// Keep a stacking context through identity samples without changing
    /// the computed value of either opacity or will-change.
    pub fn opacity_stacks(&self) -> bool {
        self.fx.opacity < 1. || self.fx.animated_opacity && self.display != Display::Inline
    }

    /// The background clip of the bottom layer, which also clips the colour
    /// (Backgrounds 3 §3.10).
    pub fn background_clip(&self) -> BackgroundClip {
        let paint = &*self.paint;
        let n = paint.background_images.len().max(1);
        paint.background_clips.get((n - 1) % paint.background_clips.len().max(1)).copied().unwrap_or_default()
    }

    pub fn has_border(&self) -> bool {
        let w = self.border_width;
        w.top > 0.0 || w.right > 0.0 || w.bottom > 0.0 || w.left > 0.0
    }
}

/// True when the box establishes a stacking context. Layout and paint share
/// this predicate, so a hoisted positioned box lands in the same context in
/// both.
pub fn forms_stacking_context(style: &ComputedStyle, is_inline: bool, parent_is_flex_or_grid: bool) -> bool {
    if is_inline {
        return style.box_style.will_change_inline_context();
    }
    let bs = &style.box_style;
    style.has_transform()
        || bs.will_change(false)
        || bs.opacity_stacks()
        || bs.fx.isolation == Isolation::Isolate
        || bs.fx.clip_path != ClipPath::None
        || !bs.fx.filter.is_empty()
        || !bs.fx.backdrop_filter.is_empty()
        || bs.mask().is_some()
        || bs.fx.mix_blend_mode != BlendMode::Normal
        || matches!(bs.position, Position::Fixed | Position::Sticky)
        || ((bs.position != Position::Static || parent_is_flex_or_grid)
            && (bs.pos.z_index.is_some() || bs.will_change_any(&["z-index"])))
        || bs.has_perspective()
        || bs.transform_style_preserve_3d()
        || bs.has_paint_containment()
        || bs.has_layout_containment()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ua::tests::El;
    use crate::{parse_inline_style, StyleEngine};

    #[test]
    fn establishes_abs_cb_includes_perspective_and_preserve_3d() {
        let engine = StyleEngine::new();
        let both = |css: &str| {
            let s = engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default());
            (s.box_style.establishes_abs_cb(), forms_stacking_context(&s, false, false))
        };
        assert_eq!(both(""), (false, false), "a plain box");
        assert_eq!(both("perspective: none; transform-style: flat; contain: none"), (false, false), "initial values");
        // Transforms 2 §4-5 and Containment 2 §3.2-3.3: each makes a containing block for
        // absolutely positioned descendants and a stacking context.
        for css in [
            "perspective: 100px", "transform-style: preserve-3d", "contain: paint", "contain: layout",
            "contain: strict", "contain: content", "content-visibility: auto",
        ] {
            assert_eq!(both(css), (true, true), "{css}");
        }
        assert_eq!(both("contain: size"), (false, false), "size containment alone does neither");
    }

    #[test]
    fn inherited_font_family_shares_arc_across_color_and_line_height_changes() {
        let engine = StyleEngine::new();
        let style = |css: &str, parent: Option<&ComputedStyle>| {
            engine.compute_style(El("div"), parent, &parse_inline_style(css), Default::default())
        };
        let parent = style("font-family: Ahem, serif", None);
        let child = style("color: red; line-height: 2", Some(&parent));
        assert!(!Arc::ptr_eq(&parent.inherited, &child.inherited), "colour and line height copy the inherited group");
        assert!(Arc::ptr_eq(&parent.inherited.font_family, &child.inherited.font_family), "the family list is not copied");
        assert!(Arc::ptr_eq(&child.inherited.font().families, &parent.inherited.font_family), "a FontSpec shares it too");
        assert_eq!(child.inherited.font().family_names().collect::<Vec<_>>(), ["Ahem", "serif"]);
        let same = style("font-family: Ahem, serif", Some(&parent));
        assert!(Arc::ptr_eq(&parent.inherited.font_family, &same.inherited.font_family), "an equal list keeps the parent's");
        assert!(Arc::ptr_eq(&style("", None).inherited.font_family, &FontSpec::default().families), "the initial list is shared");
    }

    #[test]
    fn cascade_keeps_untouched_reset_groups_shared() {
        let engine = StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default());
        let (a, b) = (style("color: red"), style("color: red; width: 10px; margin: 2px"));
        let bs = &a.box_style;
        assert!(SizeLimits::is_initial(&bs.limits) && PosGroup::is_initial(&bs.pos) && EffectsGroup::is_initial(&bs.fx)
            && GridGroup::is_initial(&bs.grid) && MiscGroup::is_initial(&bs.misc), "a div touches no reset group");
        assert!(Arc::ptr_eq(&bs.paint, &b.box_style.paint), "one text colour shares one paint group");
        assert_eq!(bs.paint.border_color, [Color::rgb(255, 0, 0); 4], "currentcolor borders take the text colour");
        assert!(PaintGroup::is_initial(&style("").box_style.paint), "black text keeps the initial group");
        let bordered = style("color: red; border: 1px solid");
        assert!(!Arc::ptr_eq(&bordered.box_style.paint, &bs.paint) && bordered.box_style.border_width.top == 1.0);
    }
}
