//! Computed style: the values layout and paint read.
//!
//! [`ComputedStyle`] is an [`InheritedStyle`] shared between an element and
//! every descendant that changes none of it, a per-element [`BoxStyle`] and
//! the element's custom properties.

use crate::layout_props::{AspectRatio, BackgroundClip, BorderCollapse, GridArea, GridAutoFlow, GridLine, JustifyItems, JustifySelf, ObjectFit, ObjectPosition, TableLayout, TrackEntry, TrackSize};
use crate::transform::{TransformOp, TransformOrigin};
pub use crate::bg_parse::{BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize, BgPicture, RepeatAxis};
pub use crate::container::ContainerType;
pub use crate::counters::ContentItem;
pub use crate::effects::{ClipPath, Filter, ShapeRadius};
pub use crate::mask::{MaskComposite, MaskMode, MaskStyle};
pub use crate::gradient::{Gradient, GradientShape, GradientStopSpec, RadialExtent};
pub use crate::text_props::{Hyphens, LineClamp, TabSize, TextShadow, TextWrap, MAX_TAB_STOP, MAX_TEXT_SHADOWS};
use crate::tokenizer::Token;
use crate::values::{LengthOrAuto, LengthPercentage};
use makepad_web_types::{BlendMode, BorderStyle, Color, DecorationStyle, EdgeSizes, FontSpec};
use std::collections::HashMap;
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

/// Resolved custom properties (`--name` to its substituted tokens).
pub type CustomProperties = HashMap<String, Arc<Vec<Token>>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComputedStyle {
    pub inherited: Arc<InheritedStyle>,
    pub box_style: BoxStyle,
    pub custom_properties: Arc<CustomProperties>,
}

impl ComputedStyle {
    /// The style of an anonymous box inside an element with this style:
    /// inherited properties carried over, everything else initial, `display: block`.
    pub fn anonymous_block(&self) -> ComputedStyle {
        ComputedStyle {
            inherited: self.inherited.clone(),
            box_style: BoxStyle { display: Display::Block, ..BoxStyle::default() },
            custom_properties: self.custom_properties.clone(),
        }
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
}

impl TextDecorationLine {
    pub fn is_none(self) -> bool {
        !self.underline && !self.overline && !self.line_through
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
    pub font_family: Vec<String>,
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
}

impl Default for InheritedStyle {
    fn default() -> Self {
        Self {
            color: Color::BLACK,
            font_family: vec!["sans-serif".to_string()],
            font_size: 16.0,
            font_weight: 400,
            font_italic: false,
            line_height: LineHeight::Normal,
            text_align: TextAlign::Start,
            white_space: WhiteSpace::Normal,
            text_transform: TextTransform::None,
            text_indent: LengthPercentage::ZERO,
            overflow_wrap: OverflowWrap::Normal,
            word_break: WordBreak::Normal,
            visibility: Visibility::Visible,
            cursor: Cursor::Auto,
            pointer_events: PointerEvents::Auto,
            list_style_type: ListStyleType::Disc,
            border_collapse: BorderCollapse::Separate,
            border_spacing_h: 0.0,
            border_spacing_v: 0.0,
            text_wrap: TextWrap::Wrap,
            hyphens: Hyphens::Manual,
            color_scheme: Default::default(),
            letter_spacing: 0.0,
            word_spacing: 0.0,
            tab_size: Default::default(),
            quotes: Default::default(),
            accent_color: None,
            caret_color: None,
            text_shadow: Arc::from([]),
            direction: Direction::Ltr,
            root_font_size: 16.0,
        }
    }
}

impl InheritedStyle {
    /// The font text of this element is measured and drawn with.
    pub fn font(&self) -> FontSpec {
        FontSpec {
            families: self.font_family.clone(),
            size_px: self.font_size,
            weight: self.font_weight,
            italic: self.font_italic,
            letter_spacing: self.letter_spacing,
            word_spacing: self.word_spacing,
        }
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
#[derive(Clone, Debug, PartialEq)]
pub struct BoxStyle {
    pub inherits_color: bool,
    pub inherits_font_size: bool,
    pub anim: Option<Box<crate::anim::AnimProps>>,
    pub grid_template_columns: Vec<TrackEntry>,
    pub grid_template_rows: Vec<TrackEntry>,
    pub grid_auto_columns: Vec<TrackSize>,
    pub grid_auto_rows: Vec<TrackSize>,
    pub grid_auto_flow: GridAutoFlow,
    pub grid_column_start: GridLine,
    pub grid_column_end: GridLine,
    pub grid_row_start: GridLine,
    pub grid_row_end: GridLine,
    pub justify_items: JustifyItems,
    pub justify_self: JustifySelf,
    pub table_layout: TableLayout,
    pub transform: Vec<TransformOp>,
    pub transform_origin: TransformOrigin,
    /// `translate`: x, y and z; `None` is `none`.
    pub translate: Option<(LengthPercentage, LengthPercentage, f32)>,
    /// `rotate`: the axis and the angle in radians.
    pub rotate: Option<([f32; 3], f32)>,
    pub scale: Option<[f32; 3]>,
    /// `backface-visibility: hidden`.
    pub backface_hidden: bool,
    /// The properties `will-change` names, lowercased; empty for `auto`.
    pub will_change: Vec<String>,
    /// `-webkit-line-clamp`; `None` is `none`. [`BoxStyle::clamp_lines`] says whether it applies.
    pub line_clamp: Option<u32>,
    /// `line-clamp`, the standard property.
    pub std_line_clamp: Option<crate::text_props::LineClamp>,
    /// `-webkit-box-orient: vertical`.
    pub box_orient_vertical: bool,
    /// `display` was given as `-webkit-box` or `-webkit-inline-box`.
    pub legacy_box: bool,
    /// `appearance: none`.
    pub appearance_none: bool,
    /// An author declaration won `background-color`, `background-image` or a border width, style
    /// or colour. Such a button, text field or select loses its native look (CSS UI 4 §7.2).
    pub author_face: bool,
    /// The mask properties; `None` when all are initial. [`BoxStyle::mask`] reads it.
    pub mask: Option<Arc<MaskStyle>>,
    pub mix_blend_mode: BlendMode,
    pub display: Display,
    pub position: Position,
    pub float: Float,
    pub clear: Clear,
    pub box_sizing: BoxSizing,
    pub width: LengthOrAuto,
    pub height: LengthOrAuto,
    pub min_width: LengthOrAuto,
    pub min_height: LengthOrAuto,
    /// `Auto` is `none`.
    pub max_width: LengthOrAuto,
    /// `Auto` is `none`.
    pub max_height: LengthOrAuto,
    pub margin: Edges<LengthOrAuto>,
    pub padding: Edges<LengthPercentage>,
    /// Used border widths: zero on a side whose style is `none` or `hidden`.
    pub border_width: EdgeSizes,
    /// Top, right, bottom, left.
    pub border_style: [BorderStyle; 4],
    /// Top, right, bottom, left; `currentcolor` is resolved.
    pub border_color: [Color; 4],
    /// Top-left, top-right, bottom-right, bottom-left.
    pub border_radius: [LengthPercentage; 4],
    /// `top`, `right`, `bottom`, `left`.
    pub inset: Edges<LengthOrAuto>,
    /// `None` is `auto`.
    pub z_index: Option<i32>,
    pub opacity: f32,
    pub overflow_x: Overflow,
    pub overflow_y: Overflow,
    pub background_color: Color,
    /// One entry per layer, top layer first; empty is a single `none`.
    pub background_images: Vec<BackgroundImage>,
    /// Used pictures by layer, populated on layout's copy of the computed style.
    pub background_pictures: Vec<Option<BgPicture>>,
    /// The per-layer lists below repeat cyclically over the layers.
    pub background_sizes: Vec<BackgroundSize>,
    pub background_positions: Vec<BackgroundPosition>,
    pub background_repeats: Vec<BackgroundRepeat>,
    pub background_origins: Vec<BackgroundClip>,
    pub background_clips: Vec<BackgroundClip>,
    pub object_fit: ObjectFit,
    pub object_position: ObjectPosition,
    pub text_overflow: TextOverflow,
    pub isolation: Isolation,
    /// Used width: zero when `outline-style` is `none`.
    pub outline_width: f32,
    pub outline_style: BorderStyle,
    /// `outline-style: auto`, the UA's own focus look: a solid ring in `outline_style`, except
    /// on a form control drawn with its native face, which shows focus in that face.
    pub outline_auto: bool,
    /// `currentcolor` is resolved.
    pub outline_color: Color,
    /// May be negative.
    pub outline_offset: f32,
    pub box_shadow: Vec<BoxShadow>,
    pub flex_direction: FlexDirection,
    pub flex_wrap: FlexWrap,
    pub justify_content: JustifyContent,
    /// Normal and stretch distribute spare space to auto-sized grid tracks.
    pub justify_content_stretch: bool,
    pub align_items: AlignItems,
    pub align_self: AlignSelf,
    pub align_content: AlignContent,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: LengthOrAuto,
    pub order: i32,
    pub row_gap: LengthPercentage,
    pub column_gap: LengthPercentage,
    pub vertical_align: VerticalAlign,
    pub text_decoration_line: TextDecorationLine,
    /// `None` is `currentcolor`.
    pub text_decoration_color: Option<Color>,
    pub content: Content,
    pub aspect_ratio: AspectRatio,
    /// True on a flex or grid container: its children are blockified.
    pub blockify_children: bool,
    pub grid_template_areas: Vec<GridArea>,
    pub clip_path: ClipPath,
    /// CSS 2 `clip: rect(top, right, bottom, left)`: offsets from the top left of the border
    /// box, `None` for `auto`. It clips an absolutely positioned box only.
    pub clip: Option<[Option<f32>; 4]>,
    /// Empty is `none`.
    pub filter: Vec<Filter>,
    pub backdrop_filter: Vec<Filter>,
    pub container_type: ContainerType,
    pub container_names: Vec<String>,
    /// `(counter name, value)` pairs, in declaration order.
    pub counter_reset: Vec<(String, i32)>,
    pub counter_increment: Vec<(String, i32)>,
    pub counter_set: Vec<(String, i32)>,
    pub text_decoration_style: DecorationStyle,
    /// `None` is `auto`; a percentage is of the font size.
    pub text_decoration_thickness: Option<LengthPercentage>,
    /// `None` is `auto`.
    pub text_underline_offset: Option<f32>,
    /// The style of the element's `::first-letter`, when a rule gives it one.
    pub first_letter: Option<Arc<ComputedStyle>>,
}

impl Default for BoxStyle {
    fn default() -> Self {
        Self {
            inherits_color: true,
            inherits_font_size: true,
            anim: None,
            grid_template_columns: Default::default(),
            grid_template_rows: Default::default(),
            grid_auto_columns: Default::default(),
            grid_auto_rows: Default::default(),
            grid_auto_flow: Default::default(),
            grid_column_start: Default::default(),
            grid_column_end: Default::default(),
            grid_row_start: Default::default(),
            grid_row_end: Default::default(),
            justify_items: Default::default(),
            justify_self: Default::default(),
            table_layout: Default::default(),
            transform: Default::default(),
            transform_origin: Default::default(),
            translate: None,
            rotate: None,
            scale: None,
            backface_hidden: false,
            will_change: Vec::new(),
            line_clamp: None,
            std_line_clamp: None,
            box_orient_vertical: false,
            legacy_box: false,
            appearance_none: false,
            author_face: false,
            mask: None,
            mix_blend_mode: BlendMode::Normal,
            display: Display::Inline,
            position: Position::Static,
            float: Float::None,
            clear: Clear::None,
            box_sizing: BoxSizing::ContentBox,
            width: LengthOrAuto::Auto,
            height: LengthOrAuto::Auto,
            min_width: LengthOrAuto::Auto,
            min_height: LengthOrAuto::Auto,
            max_width: LengthOrAuto::Auto,
            max_height: LengthOrAuto::Auto,
            margin: Edges {
                top: LengthOrAuto::px(0.0),
                right: LengthOrAuto::px(0.0),
                bottom: LengthOrAuto::px(0.0),
                left: LengthOrAuto::px(0.0),
            },
            padding: Edges::default(),
            border_width: EdgeSizes::ZERO,
            border_style: [BorderStyle::None; 4],
            border_color: [Color::BLACK; 4],
            border_radius: Default::default(),
            inset: Edges::default(),
            z_index: None,
            opacity: 1.0,
            overflow_x: Overflow::Visible,
            overflow_y: Overflow::Visible,
            background_color: Color::TRANSPARENT,
            background_images: Vec::new(),
            background_pictures: Vec::new(),
            background_sizes: vec![BackgroundSize::Auto],
            background_positions: vec![BackgroundPosition::default()],
            background_repeats: vec![BackgroundRepeat::default()],
            background_origins: vec![BackgroundClip::PaddingBox],
            background_clips: vec![BackgroundClip::BorderBox],
            object_fit: ObjectFit::Fill,
            object_position: ObjectPosition::default(),
            text_overflow: TextOverflow::Clip,
            isolation: Isolation::Auto,
            outline_width: 0.0,
            outline_style: BorderStyle::None,
            outline_auto: false,
            outline_color: Color::BLACK,
            outline_offset: 0.0,
            box_shadow: Vec::new(),
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            justify_content_stretch: true,
            align_items: AlignItems::Normal,
            align_self: AlignSelf::Auto,
            align_content: AlignContent::Stretch,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: LengthOrAuto::Auto,
            order: 0,
            row_gap: LengthPercentage::ZERO,
            column_gap: LengthPercentage::ZERO,
            vertical_align: VerticalAlign::Baseline,
            text_decoration_line: TextDecorationLine::default(),
            text_decoration_color: None,
            content: Content::Normal,
            aspect_ratio: AspectRatio::AUTO,
            blockify_children: false,
            grid_template_areas: Vec::new(),
            clip_path: ClipPath::None,
            clip: None,
            filter: Vec::new(),
            backdrop_filter: Vec::new(),
            container_type: ContainerType::Normal,
            container_names: Vec::new(),
            counter_reset: Vec::new(),
            counter_increment: Vec::new(),
            counter_set: Vec::new(),
            text_decoration_style: DecorationStyle::Solid,
            text_decoration_thickness: None,
            text_underline_offset: None,
            first_letter: None,
        }
    }
}

impl BoxStyle {
    /// The CSS 2 `clip` rectangle when it applies: on an absolutely positioned box.
    pub fn legacy_clip(&self) -> Option<[Option<f32>; 4]> {
        self.clip.filter(|_| matches!(self.position, Position::Absolute | Position::Fixed))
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
    /// transform, a filter or a backdrop filter (Filter Effects 1 §5).
    pub fn establishes_abs_cb(&self) -> bool {
        self.has_transform() || !self.filter.is_empty() || !self.backdrop_filter.is_empty() || self.will_change(true)
    }

    /// True when the box is a query container (Containment 3 §3.1). Such a
    /// box is an independent formatting context whose intrinsic inline size
    /// (and, for `size`, block size) is computed as if it were empty.
    pub fn is_query_container(&self) -> bool {
        self.container_type != ContainerType::Normal
    }

    /// True when overflow makes a scroll container (and so a BFC):
    /// `hidden`, `scroll` or `auto` on either axis, not `visible` or `clip`.
    pub fn is_scroll_container(&self) -> bool {
        matches!(self.overflow_x, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
            || matches!(self.overflow_y, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
    }

    pub fn has_background_image(&self) -> bool {
        self.background_images.iter().any(|img| !matches!(img, BackgroundImage::None))
    }

    /// The background clip of the bottom layer, which also clips the colour
    /// (Backgrounds 3 §3.10).
    pub fn background_clip(&self) -> BackgroundClip {
        let n = self.background_images.len().max(1);
        self.background_clips.get((n - 1) % self.background_clips.len().max(1)).copied().unwrap_or_default()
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
        return false;
    }
    let bs = &style.box_style;
    style.has_transform()
        || bs.will_change(false)
        || bs.opacity < 1.0
        || bs.isolation == Isolation::Isolate
        || bs.clip_path != ClipPath::None
        || !bs.filter.is_empty()
        || !bs.backdrop_filter.is_empty()
        || bs.mask().is_some()
        || bs.mix_blend_mode != BlendMode::Normal
        || matches!(bs.position, Position::Fixed | Position::Sticky)
        || (bs.z_index.is_some() && (bs.position != Position::Static || parent_is_flex_or_grid))
}
