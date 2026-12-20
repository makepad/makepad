#![forbid(unsafe_code)]
//! Initial CSS values for the inherited and non-inherited style groups.
use crate::layout_props::BorderCollapse;
use crate::style::*;
use crate::values::{LengthOrAuto, LengthPercentage};
use makepad_web_types::{Color, EdgeSizes, FontSpec};
use std::sync::Arc;

impl Default for InheritedStyle {
    fn default() -> Self {
        Self {
            color: Color::BLACK,
            font_family: FontSpec::default_families(),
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
            root_line_height: 16.0 * 1.2,
            root_font_ahem: false,
            ext: None,
        }
    }
}

impl Default for BoxStyle {
    /// The initial values. Every reset group points at its shared initial
    /// value, so this allocates nothing.
    fn default() -> Self {
        Self {
            reads_viewport: false,
            inherits_color: true,
            inherits_font_size: true,
            display: Display::Inline,
            position: Position::Static,
            float: Float::None,
            clear: Clear::None,
            overflow_x: Overflow::Visible,
            overflow_y: Overflow::Visible,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            justify_content_stretch: true,
            align_items: AlignItems::Normal,
            align_self: AlignSelf::Auto,
            align_content: AlignContent::Stretch,
            blockify_children: false,
            width: LengthOrAuto::Auto,
            height: LengthOrAuto::Auto,
            margin: Edges {
                top: LengthOrAuto::px(0.0),
                right: LengthOrAuto::px(0.0),
                bottom: LengthOrAuto::px(0.0),
                left: LengthOrAuto::px(0.0),
            },
            padding: Edges::default(),
            border_width: EdgeSizes::ZERO,
            first_letter: None,
            limits: SizeLimits::initial(),
            pos: PosGroup::initial(),
            paint: PaintGroup::initial(),
            fx: EffectsGroup::initial(),
            grid: GridGroup::initial(),
            misc: MiscGroup::initial(),
            anim: None,
            ext: None,
        }
    }
}
