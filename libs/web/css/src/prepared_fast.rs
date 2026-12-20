#![forbid(unsafe_code)]
//! Declarations the cascade keeps without their tokens.
//!
//! `Prepared::longhand` turns a longhand whose value is one canonical token into a compact
//! `Copy` value when the property's parse of that token reads nothing from the element: a
//! CSS-wide keyword, a literal colour, a keyword, `<n>px`, `<n>%` or a plain number. Applying
//! it does exactly what `Builder::apply_checked` does with the tokens, and the declaration
//! serializes back to the same text, so DevTools shows what was written.
//!
//! Lengths in font, viewport or container units, `calc()` and other math functions,
//! `currentcolor`, `light-dark()`, substitution functions and every value whose result depends
//! on the direction or writing mode keep their tokens.

use crate::cascade_revert::RevertKind;
use crate::layout_props::DISPLAY;
use crate::cascade_text::POINTER_EVENTS;
use crate::shorthand::{set_inh, Builder, Prepared};
use crate::style::*;
use crate::tokenizer::{serialize, Token};
use crate::values::{LengthOrAuto, LengthPercentage};
use makepad_web_types::{BorderStyle, Color};
use std::sync::Arc;

/// A CSS-wide keyword written as the whole value, in lowercase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CssWideKeyword {
    Initial,
    Inherit,
    Unset,
    Revert,
    RevertLayer,
    RevertRule,
}

const CSS_WIDE: [(&str, CssWideKeyword); 6] = [
    ("initial", CssWideKeyword::Initial),
    ("inherit", CssWideKeyword::Inherit),
    ("unset", CssWideKeyword::Unset),
    ("revert", CssWideKeyword::Revert),
    ("revert-layer", CssWideKeyword::RevertLayer),
    ("revert-rule", CssWideKeyword::RevertRule),
];

impl CssWideKeyword {
    /// The keyword when `tokens` is exactly one lowercase CSS-wide identifier.
    pub(crate) fn parse(tokens: &[Token]) -> Option<Self> {
        let [Token::Ident(word)] = tokens else { return None };
        CSS_WIDE.iter().find(|(name, _)| word == name).map(|&(_, kw)| kw)
    }

    /// Lookup for authored CSS. Prepared declarations use exact spelling to
    /// preserve the source text when serializing without the original tokens.
    pub(crate) fn from_word(word: &str) -> Option<Self> {
        CSS_WIDE.iter().find(|(name, _)| word.eq_ignore_ascii_case(name)).map(|&(_, kw)| kw)
    }

    pub(crate) fn name(self) -> &'static str {
        CSS_WIDE.iter().find(|&&(_, kw)| kw == self).map_or("", |&(name, _)| name)
    }

    pub(crate) fn revert_kind(self) -> Option<RevertKind> {
        match self {
            Self::Revert => Some(RevertKind::Origin),
            Self::RevertLayer => Some(RevertKind::Layer),
            Self::RevertRule => Some(RevertKind::Rule),
            Self::Initial | Self::Inherit | Self::Unset => None,
        }
    }
}

/// How a literal colour was written, to serialize it back exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorSrc {
    /// `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`; bit `i` of `upper` marks an uppercase digit.
    Hex { len: u8, upper: u8 },
    /// A colour keyword (`crate::color::color_keyword`); bit `i` of `upper` marks an uppercase letter.
    Named { index: u16, upper: u32 },
}

impl ColorSrc {
    fn serialize(self, color: Color) -> String {
        match self {
            Self::Hex { len, upper } => {
                let nibbles = |c: u8| [c >> 4, c & 15];
                let [r, g, b, a] = [color.r, color.g, color.b, color.a].map(nibbles);
                let digits: Vec<u8> = match len {
                    3 => vec![r[0], g[0], b[0]],
                    4 => vec![r[0], g[0], b[0], a[0]],
                    6 => vec![r[0], r[1], g[0], g[1], b[0], b[1]],
                    _ => vec![r[0], r[1], g[0], g[1], b[0], b[1], a[0], a[1]],
                };
                let mut s = String::from("#");
                for (i, d) in digits.into_iter().enumerate() {
                    let c = char::from_digit(u32::from(d), 16).unwrap_or('0');
                    s.push(if upper >> i & 1 != 0 { c.to_ascii_uppercase() } else { c });
                }
                s
            }
            Self::Named { index, upper } => with_case(crate::color::color_keyword(index), upper),
        }
    }
}

/// Bit `i` set when byte `i` of `word` is an ASCII uppercase letter; `None` past 32 bytes.
fn case_mask(word: &str) -> Option<u32> {
    (word.len() <= 32).then(|| word.bytes().enumerate().fold(0, |m, (i, b)| m | u32::from(b.is_ascii_uppercase()) << i))
}

fn with_case(lower: &str, mask: u32) -> String {
    lower.bytes().enumerate().map(|(i, b)| char::from(if mask >> i & 1 != 0 { b.to_ascii_uppercase() } else { b })).collect()
}

/// The light and dark values of a literal colour longhand, and how it was written.
pub(crate) fn literal_color(id: PropId, tokens: &[Token]) -> Option<([Color; 2], ColorSrc)> {
    use PropId as P;
    if !matches!(id, P::Color | P::BackgroundColor | P::BorderTopColor | P::BorderRightColor
        | P::BorderBottomColor | P::BorderLeftColor) {
        return None;
    }
    match tokens {
        [Token::Hash { value, .. }] => {
            let color = crate::color::parse_hex(value)?;
            let upper = value.bytes().enumerate().fold(0u8, |m, (i, b)| m | u8::from(b.is_ascii_uppercase()) << i);
            Some(([color; 2], ColorSrc::Hex { len: value.len() as u8, upper }))
        }
        [Token::Ident(word)] => {
            // The element supplies these system colours at computed-value time.
            if word.eq_ignore_ascii_case("accentcolor") || word.eq_ignore_ascii_case("accentcolortext") {
                return None;
            }
            let colors = if word.eq_ignore_ascii_case("transparent") {
                [Color::TRANSPARENT; 2]
            } else {
                [crate::color::named_color_ctx(word, false)?, crate::color::named_color_ctx(word, true)?]
            };
            let index = crate::color::color_keyword_index(word)?;
            Some((colors, ColorSrc::Named { index, upper: case_mask(word)? }))
        }
        _ => None,
    }
}

/// A longhand value kept as one canonical token's meaning. `Keyword` indexes the property's
/// keyword table; the numbers are the token's value (`Number` also keeps `is_integer`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FastValue {
    Keyword(u8),
    Px(f32),
    Percent(f32),
    Number(f32, bool),
    Integer(i32),
}

type Kw<T> = &'static [(&'static str, T)];

pub(crate) const POSITION: Kw<Position> = &[
    ("static", Position::Static), ("relative", Position::Relative), ("absolute", Position::Absolute),
    ("fixed", Position::Fixed), ("sticky", Position::Sticky), ("-webkit-sticky", Position::Sticky),
];
pub(crate) const FLOAT: Kw<Float> = &[("none", Float::None), ("left", Float::Left), ("right", Float::Right)];
pub(crate) const CLEAR: Kw<Clear> = &[("none", Clear::None), ("left", Clear::Left), ("right", Clear::Right), ("both", Clear::Both)];
pub(crate) const BOX_SIZING: Kw<BoxSizing> = &[("content-box", BoxSizing::ContentBox), ("border-box", BoxSizing::BorderBox)];
pub(crate) const OVERFLOW: Kw<Overflow> = &[
    ("visible", Overflow::Visible), ("hidden", Overflow::Hidden), ("scroll", Overflow::Scroll),
    ("auto", Overflow::Auto), ("overlay", Overflow::Auto), ("clip", Overflow::Clip),
];
pub(crate) const VISIBILITY: Kw<Visibility> =
    &[("visible", Visibility::Visible), ("hidden", Visibility::Hidden), ("collapse", Visibility::Collapse)];
pub(crate) const TEXT_ALIGN: Kw<TextAlign> = &[
    ("start", TextAlign::Start), ("end", TextAlign::End), ("left", TextAlign::Left), ("right", TextAlign::Right),
    ("center", TextAlign::Center), ("justify", TextAlign::Justify), ("-webkit-center", TextAlign::Center),
    ("-moz-center", TextAlign::Center), ("-webkit-left", TextAlign::Left), ("-webkit-right", TextAlign::Right),
];
pub(crate) const FLEX_DIRECTION: Kw<FlexDirection> = &[
    ("row", FlexDirection::Row), ("row-reverse", FlexDirection::RowReverse),
    ("column", FlexDirection::Column), ("column-reverse", FlexDirection::ColumnReverse),
];
pub(crate) const FLEX_WRAP: Kw<FlexWrap> = &[("nowrap", FlexWrap::NoWrap), ("wrap", FlexWrap::Wrap), ("wrap-reverse", FlexWrap::WrapReverse)];
const FONT_STYLE: Kw<bool> = &[("normal", false), ("italic", true)];
const FONT_WEIGHT: Kw<f32> = &[("normal", 400.0), ("bold", 700.0)];
const BORDER_STYLE: Kw<BorderStyle> = &[
    ("none", BorderStyle::None), ("hidden", BorderStyle::Hidden), ("solid", BorderStyle::Solid),
    ("dashed", BorderStyle::Dashed), ("dotted", BorderStyle::Dotted), ("double", BorderStyle::Double),
    ("groove", BorderStyle::Solid), ("ridge", BorderStyle::Solid), ("inset", BorderStyle::Solid),
    ("outset", BorderStyle::Solid),
];
pub(crate) fn line_style(tokens: &[Token], outline: bool) -> Option<(&'static str, BorderStyle)> {
    let word = crate::values::comp_ident(tokens)?;
    // The UA focus style is a solid ring or a native face's own.
    if outline && word.eq_ignore_ascii_case("auto") {
        return Some(("auto", BorderStyle::Solid));
    }
    let pair = BORDER_STYLE.iter().copied().find(|(name, _)| word.eq_ignore_ascii_case(name))?;
    (!outline || pair.1 != BorderStyle::Hidden).then_some(pair)
}

pub(crate) const BORDER_WIDTH: Kw<f32> = &[("thin", 1.0), ("medium", 3.0), ("thick", 5.0)];
/// A shared table for standalone and prepared sizing keywords.
static SIZE: Kw<LengthOrAuto> = &[
    ("auto", LengthOrAuto::Auto), ("none", LengthOrAuto::Auto),
    ("stretch", LengthOrAuto::Stretch(None)), ("-webkit-fill-available", LengthOrAuto::Stretch(None)),
    ("min-content", LengthOrAuto::MinContent), ("max-content", LengthOrAuto::MaxContent),
    ("fit-content", LengthOrAuto::FitContent(None)), ("content", LengthOrAuto::Content),
];

fn accepts_size(id: PropId, name: &str) -> bool {
    let max = matches!(id, PropId::MaxWidth | PropId::MaxHeight);
    match name {
        "auto" => !max,
        "none" => max,
        "content" => id == PropId::FlexBasis,
        _ => true,
    }
}

pub(crate) fn size_keyword(id: PropId, word: &str) -> Option<LengthOrAuto> {
    let (name, value) = SIZE.iter().find(|(name, _)| word.eq_ignore_ascii_case(name))?;
    accepts_size(id, name).then(|| value.clone())
}

fn names<T>(table: Kw<T>) -> impl Iterator<Item = &'static str> {
    table.iter().map(|(name, _)| *name)
}

/// Look up the position or name in the property's canonical keyword list.
/// Typed lists provide their names without allocating a parallel table.
macro_rules! keyword_names {
    ($id:expr, $lookup:ident($arg:expr)) => {{
        use PropId as P;
        match $id {
            P::Display => names(DISPLAY).$lookup($arg),
            P::Position => names(POSITION).$lookup($arg),
            P::Float => names(FLOAT).$lookup($arg),
            P::Clear => names(CLEAR).$lookup($arg),
            P::BoxSizing => names(BOX_SIZING).$lookup($arg),
            P::OverflowX | P::OverflowY => names(OVERFLOW).$lookup($arg),
            P::Visibility => names(VISIBILITY).$lookup($arg),
            P::TextAlign => names(TEXT_ALIGN).$lookup($arg),
            P::FlexDirection => names(FLEX_DIRECTION).$lookup($arg),
            P::FlexWrap => names(FLEX_WRAP).$lookup($arg),
            P::PointerEvents => names(POINTER_EVENTS).$lookup($arg),
            P::FontStyle => names(FONT_STYLE).$lookup($arg),
            P::FontWeight => names(FONT_WEIGHT).$lookup($arg),
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
                names(BORDER_STYLE).$lookup($arg)
            }
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth => {
                names(BORDER_WIDTH).$lookup($arg)
            }
            P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight | P::FlexBasis => {
                names(SIZE).$lookup($arg)
            }
            P::ZIndex | P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft
            | P::Top | P::Right | P::Bottom | P::Left => ["auto"].into_iter().$lookup($arg),
            P::RowGap | P::ColumnGap => ["normal"].into_iter().$lookup($arg),
            P::WhiteSpaceCollapse | P::TextWrapMode => $id.extra_keywords().iter().copied().$lookup($arg),
            _ => None,
        }
    }};
}

fn keyword_index(id: PropId, word: &str) -> Option<u8> {
    let index = keyword_names!(id, position(|name| name == word))? as u8;
    if matches!(id, PropId::Width | PropId::Height | PropId::MinWidth | PropId::MinHeight | PropId::MaxWidth
        | PropId::MaxHeight | PropId::FlexBasis) {
        return accepts_size(id, word).then_some(index);
    }
    Some(index)
}

impl FastValue {
    /// The value when `tokens` is one canonical token `id` accepts and reads without context.
    pub(crate) fn parse(id: PropId, tokens: &[Token]) -> Option<Self> {
        // A sign token serializes as `+`: kept only where the value shows it (`-1px`).
        let plain = |value: f32, has_sign: bool| !(has_sign && value >= 0.0);
        let value = match tokens {
            [Token::Ident(word)] => Self::Keyword(keyword_index(id, word)?),
            [Token::Dimension { value, unit, has_sign, .. }] if unit == "px" && plain(*value, *has_sign) => Self::Px(*value),
            [Token::Percentage(value)] => Self::Percent(*value),
            [Token::Integer { value, has_sign, .. }] if *value < 0 || !has_sign => Self::Integer(*value),
            [Token::Number { value, is_integer, has_sign }] if plain(*value, *has_sign) => Self::Number(*value, *is_integer),
            _ => return None,
        };
        value.accepted_by(id).then_some(value)
    }

    /// Whether `id` takes this numeric value as `apply_checked` would, rejections included.
    fn accepted_by(self, id: PropId) -> bool {
        use PropId as P;
        let (px, pct, number) = match self {
            Self::Keyword(_) => return true,
            Self::Px(v) => (Some(v), None, None),
            Self::Percent(v) => (None, Some(v), None),
            Self::Number(v, is_integer) => (None, None, Some((v, is_integer))),
            Self::Integer(_) => return matches!(id, P::ZIndex | P::Order),
        };
        let zero = number.is_some_and(|(v, _)| v == 0.0);
        let non_negative = |v: Option<f32>| v.is_some_and(|v| v >= 0.0);
        match id {
            P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight | P::FlexBasis
            | P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft | P::RowGap | P::ColumnGap => {
                non_negative(px) || non_negative(pct) || zero
            }
            P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft | P::Top | P::Right | P::Bottom | P::Left => {
                px.is_some() || pct.is_some() || zero
            }
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth => non_negative(px) || zero,
            P::FlexGrow | P::FlexShrink => number.is_some_and(|(v, _)| v >= 0.0),
            P::Opacity => number.is_some() || pct.is_some(),
            P::FontWeight => number.is_some_and(|(v, _)| (1.0..=1000.0).contains(&v)),
            P::ZIndex | P::Order => number.is_some_and(|(_, is_integer)| is_integer),
            _ => false,
        }
    }

    /// The text of the token this value came from.
    pub(crate) fn serialize(self, id: PropId) -> String {
        let token = match self {
            Self::Keyword(k) => return keyword_names!(id, nth(k as usize)).unwrap_or("").to_owned(),
            Self::Px(value) => Token::Dimension { value, unit: "px".into(), is_integer: false, has_sign: false },
            Self::Percent(value) => Token::Percentage(value),
            Self::Integer(value) => return value.to_string(),
            Self::Number(value, is_integer) => Token::Number { value, is_integer, has_sign: false },
        };
        serialize(std::slice::from_ref(&token))
    }

    /// `<length-percentage>`: a unitless value is the literal zero.
    fn length_percentage(self) -> LengthPercentage {
        match self {
            Self::Px(v) => LengthPercentage::Px(v),
            Self::Percent(v) => LengthPercentage::Percent(v),
            Self::Number(..) | Self::Integer(_) | Self::Keyword(_) => LengthPercentage::Px(0.0),
        }
    }

    fn integer(self) -> i32 {
        if let Self::Integer(v) = self { v } else { self.number() as i32 }
    }

    fn number(self) -> f32 {
        match self {
            Self::Px(v) | Self::Percent(v) | Self::Number(v, _) => v,
            Self::Integer(v) => v as f32,
            Self::Keyword(_) => 0.0,
        }
    }
}

impl Prepared {
    /// Applies a CSS-wide keyword exactly as `Builder::apply_checked` applies its token.
    pub(crate) fn apply_css_wide(builder: &mut Builder<'_>, id: PropId, kw: CssWideKeyword) -> bool {
        let inherit = match kw {
            CssWideKeyword::Inherit => true,
            CssWideKeyword::Initial => false,
            CssWideKeyword::Unset | CssWideKeyword::Revert | CssWideKeyword::RevertLayer | CssWideKeyword::RevertRule => {
                id.is_inherited()
            }
        };
        builder.apply_css_wide_from(id, inherit);
        true
    }

    /// Applies a fast value exactly as `Builder::apply_checked` applies the token it came from.
    pub(crate) fn apply_fast(b: &mut Builder<'_>, id: PropId, v: FastValue) -> bool {
        use PropId as P;
        let k = match v {
            FastValue::Keyword(k) => Some(k as usize),
            _ => None,
        };
        match id {
            P::Display => {
                let Some(k) = k else { return false };
                b.bx.set_display(DISPLAY[k].1, false, None, None);
            }
            P::Position => b.bx.position = POSITION[k.unwrap_or(0)].1,
            P::Float => b.bx.set_float(FLOAT[k.unwrap_or(0)].1, None),
            P::Clear => b.bx.set_clear(CLEAR[k.unwrap_or(0)].1, None),
            P::BoxSizing => b.bx.limits_mut().box_sizing = BOX_SIZING[k.unwrap_or(0)].1,
            P::OverflowX => b.bx.overflow_x = OVERFLOW[k.unwrap_or(0)].1,
            P::OverflowY => b.bx.overflow_y = OVERFLOW[k.unwrap_or(0)].1,
            P::Visibility => set_inh!(b, visibility, VISIBILITY[k.unwrap_or(0)].1),
            P::TextAlign => {
                set_inh!(b, text_align, TEXT_ALIGN[k.unwrap_or(0)].1);
                set_inh!(b, ext.text_align_css, None);
            }
            P::FlexDirection => b.bx.flex_direction = FLEX_DIRECTION[k.unwrap_or(0)].1,
            P::FlexWrap => {
                b.bx.flex_wrap = FLEX_WRAP[k.unwrap_or(0)].1;
                b.bx.set_extra(P::FlexWrap, None);
            }
            P::PointerEvents => set_inh!(b, pointer_events, POINTER_EVENTS[k.unwrap_or(0)].1),
            P::FontStyle => {
                set_inh!(b, font_italic, FONT_STYLE[k.unwrap_or(0)].1);
                b.set_inh_extra(id, None);
            }
            P::FontWeight => {
                let w = k.map_or_else(|| v.number(), |k| FONT_WEIGHT[k].1);
                Arc::make_mut(&mut b.inherited).set_computed_font_weight(w);
            }
            P::Opacity => {
                let o = if let FastValue::Percent(p) = v { p / 100.0 } else { v.number() };
                b.bx.fx_mut().opacity = if o.is_nan() { 0.0 } else { o.clamp(0.0, 1.0) };
            }
            P::ZIndex => b.bx.pos_mut().z_index = if k.is_some() { None } else { Some(v.integer()) },
            P::Order => b.bx.pos_mut().order = v.integer(),
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
                b.apply_line_style(id, BORDER_STYLE[k.unwrap_or(0)]);
            }
            P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight | P::FlexBasis => {
                let size = k.map_or_else(|| LengthOrAuto::Length(v.length_percentage()), |k| SIZE[k].1.clone());
                return b.bx.set_size(id, crate::cascade::non_negative_size(size), None);
            }
            P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => {
                let m = if k.is_some() { LengthOrAuto::Auto } else { LengthOrAuto::Length(v.length_percentage()) };
                *b.bx.margin.side_mut(id as usize - P::MarginTop as usize) = m;
            }
            P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
                let p = crate::cascade::non_negative(v.length_percentage());
                *b.bx.padding.side_mut(id as usize - P::PaddingTop as usize) = p;
            }
            P::Top | P::Right | P::Bottom | P::Left => {
                let o = if k.is_some() { LengthOrAuto::Auto } else { LengthOrAuto::Length(v.length_percentage()) };
                *b.bx.pos_mut().inset.side_mut(id as usize - P::Top as usize) = o;
            }
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth => {
                // `parse_length` reads a unitless zero as the literal `0.0`.
                let w = match v {
                    FastValue::Keyword(k) => BORDER_WIDTH[k as usize].1,
                    FastValue::Px(px) => px,
                    FastValue::Percent(_) | FastValue::Number(..) | FastValue::Integer(_) => 0.0,
                };
                b.border_width[id as usize - P::BorderTopWidth as usize] = b.snap_line_width(w.max(0.0));
            }
            P::RowGap | P::ColumnGap => {
                let normal = k.is_some();
                let g = if normal { LengthPercentage::ZERO } else { crate::cascade::non_negative(v.length_percentage()) };
                b.bx.set_gap(id, g, normal);
            }
            P::FlexGrow | P::FlexShrink => b.bx.set_flex_factor(id, v.number()),
            P::WhiteSpaceCollapse | P::TextWrapMode => b.set_extra_keyword(id, id.extra_keywords()[k.unwrap_or(0)]),
            _ => return false,
        }
        true
    }

    /// The declaration's value as text, as DevTools lists it: the written tokens, serialized.
    pub(crate) fn serialize_value(&self) -> String {
        match self {
            Self::Color(_, colors, src) => src.serialize(colors[0]),
            Self::CssWide(_, kw) => kw.name().to_owned(),
            Self::Fast(id, v) => v.serialize(*id),
            _ => serialize(crate::shorthand::trim(self.tokens())),
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// Test switch: `Prepared::longhand` keeps every value as tokens, for differential checks.
    pub(crate) static TOKENS_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
