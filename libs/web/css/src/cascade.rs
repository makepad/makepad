//! The cascade: rule buckets, declaration ordering, custom property
//! resolution and the computation of [`ComputedStyle`].
//!
//! Cost per element: the rules in the buckets of its id, classes and tag
//! plus the universal bucket are matched; every declaration of the matching
//! rules is applied once, in ascending cascade order (see `scoping`).

use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use crate::layout_props::{ObjectFit, ObjectPosition};
use crate::values::{
    comp_ident, CalcNode, ColorCtx, parse_length, parse_length_percentage, parse_number, split_components,
    LengthOrAuto, LengthPercentage,
};
use makepad_web_types::BorderStyle;
use std::sync::Arc;

pub use crate::engine::{RuleSet, StyleEngine};
pub(crate) use crate::engine::{Origin, Rule};

const CURSORS: &[&str] = &[
    "auto", "default", "none", "context-menu", "help", "pointer", "progress", "wait", "cell", "crosshair",
    "text", "vertical-text", "alias", "copy", "move", "no-drop", "not-allowed", "grab", "grabbing",
    "e-resize", "n-resize", "ne-resize", "nw-resize", "s-resize", "se-resize", "sw-resize", "w-resize",
    "ew-resize", "ns-resize", "nesw-resize", "nwse-resize", "col-resize", "row-resize", "all-scroll",
    "zoom-in", "zoom-out",
];

const POINTER_EVENTS: &[&str] = &[
    "auto", "none", "visiblepainted", "visiblefill", "visiblestroke", "visible", "painted", "fill", "stroke",
    "all", "bounding-box",
];

/// A non-negative property's value: a `calc()` that came out negative
/// clamps to zero (Values 4 §10.12) instead of being rejected.
fn non_negative(lp: LengthPercentage) -> LengthPercentage {
    match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        LengthPercentage::Percent(p) => LengthPercentage::Percent(p.max(0.0)),
        LengthPercentage::Calc(n) => {
            LengthPercentage::Calc(Arc::new(CalcNode::Max(vec![(*n).clone(), CalcNode::Value { px: 0.0, percent: 0.0 }])))
        }
    }
}

fn non_negative_size(s: LengthOrAuto) -> LengthOrAuto {
    match s {
        LengthOrAuto::Length(l) => LengthOrAuto::Length(non_negative(l)),
        LengthOrAuto::FitContent(Some(l)) => LengthOrAuto::FitContent(Some(non_negative(l))),
        other => other,
    }
}

pub(crate) fn is_url(c: &[Token]) -> bool {
    matches!(c, [Token::Url(_)]) || matches!(c.first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("url"))
}

/// Values the grammar of `id` excludes before any parsing: a literal negative
/// length where only non-negative ones are allowed (`calc()` clamps instead)
/// and a non-integer `z-index` or `order`.
fn out_of_range(id: PropId, v: &[Token]) -> bool {
    use PropId as P;
    let non_negative = matches!(
        id,
        P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight | P::PaddingTop
            | P::PaddingRight | P::PaddingBottom | P::PaddingLeft | P::BorderTopLeftRadius
            | P::BorderTopRightRadius | P::BorderBottomRightRadius | P::BorderBottomLeftRadius | P::RowGap
            | P::ColumnGap | P::LineHeight | P::FlexBasis | P::BorderSpacingH | P::BorderSpacingV | P::FontSize
            | P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth
    );
    let negative = |c: &&[Token]| {
        matches!(c, [Token::Number { value, .. } | Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0)
    };
    (non_negative && split_components(v).iter().any(negative))
        || (matches!(id, P::ZIndex | P::Order) && matches!(v, [Token::Number { is_integer: false, .. }]))
}

impl Builder<'_> {
    /// Applies one longhand; an invalid value leaves the property as it was.
    pub(crate) fn apply(&mut self, id: PropId, v: &[Token]) {
        let _ = self.apply_checked(id, v);
    }

    /// Returns whether the value was accepted, even when it equals the current value.
    pub(crate) fn apply_checked(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        if out_of_range(id, v) {
            return false;
        }
        if let Some(word) = comp_ident(v) {
            let inherit = if word.eq_ignore_ascii_case("inherit") {
                Some(true)
            } else if word.eq_ignore_ascii_case("initial") {
                Some(false)
            } else if ["unset", "revert", "revert-layer"].iter().any(|k| word.eq_ignore_ascii_case(k)) {
                Some(id.is_inherited())
            } else {
                None
            };
            if let Some(inherit) = inherit {
                let src = if inherit { self.parent } else { self.initial };
                self.copy_from(id, src, inherit);
                return true;
            }
        }
        let ctx = self.ctx;
        let current = self.inherited.color;
        match id {
            P::Color => {
                let inherited = self.parent.inherited.color;
                let Some(c) = single(v).and_then(|c| self.color(c, inherited)) else { return false };
                self.bx.inherits_color = ident_in(v,&["currentcolor"]);
                set_inh!(self, color, c);
            }
            P::FontFamily => {
                let Some(f) = parse_font_family(v) else { return false };
                set_inh!(self, font_family, f);
            }
            P::FontSize => {
                let Some(s) = self.parse_font_size(v) else { return false };
                self.bx.inherits_font_size = false;
                set_inh!(self, font_size, s);
            }
            P::FontWeight => {
                let Some(w) = self.parse_font_weight(v) else { return false };
                set_inh!(self, font_weight, w);
            }
            P::FontStyle => {
                let i = match split_components(v).as_slice() {
                    [word] if ident_in(word, &["normal"]) => false,
                    [word] if ident_in(word, &["italic", "oblique"]) => true,
                    [word, angle] if ident_in(word, &["oblique"]) && !matches!(angle, [Token::Number { .. }]) => {
                        let Some(deg) = crate::values::parse_angle(angle) else { return false };
                        if !(-90.0..=90.0).contains(&deg) { return false }
                        deg != 0.0
                    }
                    _ => return false,
                };
                set_inh!(self, font_italic, i);
            }
            P::LineHeight => {
                let lh = if ident_in(v, &["normal"]) {
                    Some(LineHeight::Normal)
                } else if let Some(n) = single(v).and_then(|c| parse_number(c, &ctx)) {
                    (n >= 0.0).then_some(LineHeight::Number(n))
                } else {
                    parse_lp(v, &ctx).map(|l| LineHeight::Px(l.resolve(ctx.font_size)))
                };
                let Some(lh) = lh else { return false };
                set_inh!(self, line_height, lh);
            }
            P::TextAlign => {
                let table = [
                    ("start", TextAlign::Start),
                    ("end", TextAlign::End),
                    ("left", TextAlign::Left),
                    ("right", TextAlign::Right),
                    ("center", TextAlign::Center),
                    ("justify", TextAlign::Justify),
                    ("-webkit-center", TextAlign::Center),
                    ("-moz-center", TextAlign::Center),
                    ("-webkit-left", TextAlign::Left),
                    ("-webkit-right", TextAlign::Right),
                    ("match-parent", TextAlign::Start),
                ];
                let Some(a) = kw(v, &table) else { return false };
                set_inh!(self, text_align, a);
            }
            P::WhiteSpace => {
                let table = [
                    ("normal", WhiteSpace::Normal),
                    ("nowrap", WhiteSpace::NoWrap),
                    ("pre", WhiteSpace::Pre),
                    ("pre-wrap", WhiteSpace::PreWrap),
                    ("pre-line", WhiteSpace::PreLine),
                    ("break-spaces", WhiteSpace::BreakSpaces),
                ];
                let Some(w) = kw(v, &table) else { return false };
                set_inh!(self, white_space, w);
            }
            P::TextTransform => {
                let table = [
                    ("none", TextTransform::None),
                    ("uppercase", TextTransform::Uppercase),
                    ("lowercase", TextTransform::Lowercase),
                    ("capitalize", TextTransform::Capitalize),
                ];
                let Some(t) = kw(v, &table) else { return false };
                set_inh!(self, text_transform, t);
            }
            P::TextIndent => {
                let Some(l) = parse_lp(v, &ctx) else { return false };
                set_inh!(self, text_indent, l);
            }
            P::OverflowWrap => {
                let table = [
                    ("normal", OverflowWrap::Normal),
                    ("anywhere", OverflowWrap::Anywhere),
                    ("break-word", OverflowWrap::BreakWord),
                ];
                let Some(w) = kw(v, &table) else { return false };
                set_inh!(self, overflow_wrap, w);
            }
            P::WordBreak => {
                let table = [
                    ("normal", WordBreak::Normal),
                    ("break-all", WordBreak::BreakAll),
                    ("keep-all", WordBreak::KeepAll),
                    ("break-word", WordBreak::BreakWord),
                ];
                let Some(w) = kw(v, &table) else { return false };
                set_inh!(self, word_break, w);
            }
            P::Visibility => {
                let table = [
                    ("visible", Visibility::Visible),
                    ("hidden", Visibility::Hidden),
                    ("collapse", Visibility::Collapse),
                ];
                let Some(x) = kw(v, &table) else { return false };
                set_inh!(self, visibility, x);
            }
            P::Cursor => {
                // The last component is the keyword; `url()` fallbacks precede it.
                let parts = crate::values::split_commas(v);
                let (last, images) = parts.split_last().expect("split_commas is never empty");
                let images_ok = images.iter().all(|p| match split_components(p).as_slice() {
                    [url] => crate::bg_parse::url_value(url).is_some(),
                    [url, x, y] => crate::bg_parse::url_value(url).is_some()
                        && parse_number(x, &ctx).is_some() && parse_number(y, &ctx).is_some(),
                    _ => false,
                });
                let word = comp_ident(trim(last)).filter(|w| images_ok && CURSORS.iter().any(|k| w.eq_ignore_ascii_case(k)));
                let Some(word) = word else { return false };
                let c = match word.to_ascii_lowercase().as_str() {
                    "auto" => Cursor::Auto,
                    "pointer" => Cursor::Pointer,
                    "text" | "vertical-text" => Cursor::Text,
                    "move" | "grab" | "grabbing" | "all-scroll" => Cursor::Move,
                    "crosshair" => Cursor::Crosshair,
                    "not-allowed" | "no-drop" => Cursor::NotAllowed,
                    _ => Cursor::Default,
                };
                set_inh!(self, cursor, c);
            }
            P::PointerEvents => {
                let Some(word) = comp_ident(v).filter(|w| POINTER_EVENTS.iter().any(|k| w.eq_ignore_ascii_case(k))) else { return false };
                let p = if word.eq_ignore_ascii_case("none") {
                    PointerEvents::None
                } else {
                    PointerEvents::Auto
                };
                set_inh!(self, pointer_events, p);
            }
            P::ListStyleType => {
                let Some(t) = comp_ident(v).and_then(list_style_type) else { return false };
                set_inh!(self, list_style_type, t);
            }
            P::Direction => {
                let Some(d) = kw(v, &[("ltr", Direction::Ltr), ("rtl", Direction::Rtl)]) else { return false };
                set_inh!(self, direction, d);
            }
            P::Display => {
                let Some(d) = crate::layout_props::parse_display(v) else { return false };
                (self.bx.display, self.bx.legacy_box) = (d, ident_in(v, &["-webkit-box", "-webkit-inline-box"]));
            }
            P::Position => {
                let table = [
                    ("static", Position::Static),
                    ("relative", Position::Relative),
                    ("absolute", Position::Absolute),
                    ("fixed", Position::Fixed),
                    ("sticky", Position::Sticky),
                    ("-webkit-sticky", Position::Sticky),
                ];
                let Some(p) = kw(v, &table) else { return false };
                self.bx.position = p;
            }
            P::Float => {
                let table = [
                    ("none", Float::None),
                    ("left", Float::Left),
                    ("right", Float::Right),
                    ("inline-start", Float::Left),
                    ("inline-end", Float::Right),
                ];
                let Some(f) = kw(v, &table) else { return false };
                self.bx.float = f;
            }
            P::Clear => {
                let table = [
                    ("none", Clear::None),
                    ("left", Clear::Left),
                    ("right", Clear::Right),
                    ("both", Clear::Both),
                    ("inline-start", Clear::Left),
                    ("inline-end", Clear::Right),
                ];
                let Some(c) = kw(v, &table) else { return false };
                self.bx.clear = c;
            }
            P::BoxSizing => {
                let table = [("content-box", BoxSizing::ContentBox), ("border-box", BoxSizing::BorderBox)];
                let Some(b) = kw(v, &table) else { return false };
                self.bx.box_sizing = b;
            }
            P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight => {
                let Some(s) = parse_size(id, v, &ctx).map(non_negative_size) else { return false };
                let slot = match id {
                    P::Width => &mut self.bx.width,
                    P::Height => &mut self.bx.height,
                    P::MinWidth => &mut self.bx.min_width,
                    P::MinHeight => &mut self.bx.min_height,
                    P::MaxWidth => &mut self.bx.max_width,
                    _ => &mut self.bx.max_height,
                };
                *slot = s;
            }
            P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => {
                let i = id as usize - P::MarginTop as usize;
                let m = if ident_in(v, &["auto"]) {
                    Some(LengthOrAuto::Auto)
                } else {
                    parse_lp(v, &ctx).map(LengthOrAuto::Length)
                };
                let Some(m) = m else { return false };
                *self.bx.margin.side_mut(i) = m;
            }
            P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
                let i = id as usize - P::PaddingTop as usize;
                let Some(p) = parse_lp(v, &ctx) else { return false };
                *self.bx.padding.side_mut(i) = non_negative(p);
            }
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth => {
                let i = id as usize - P::BorderTopWidth as usize;
                let w = kw(v, &[("thin", 1.0), ("medium", 3.0), ("thick", 5.0)])
                    .or_else(|| single(v).and_then(|c| parse_length(c, &ctx)));
                let Some(w) = w else { return false };
                self.border_width[i] = w.max(0.0);
            }
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
                let i = id as usize - P::BorderTopStyle as usize;
                // The contract has no 3D styles; they draw as solid.
                let table = [
                    ("none", BorderStyle::None),
                    ("hidden", BorderStyle::Hidden),
                    ("solid", BorderStyle::Solid),
                    ("dashed", BorderStyle::Dashed),
                    ("dotted", BorderStyle::Dotted),
                    ("double", BorderStyle::Double),
                    ("groove", BorderStyle::Solid),
                    ("ridge", BorderStyle::Solid),
                    ("inset", BorderStyle::Solid),
                    ("outset", BorderStyle::Solid),
                ];
                let Some(s) = kw(v, &table) else { return false };
                self.bx.border_style[i] = s;
            }
            P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor | P::BorderLeftColor => {
                let i = id as usize - P::BorderTopColor as usize;
                if ident_in(v, &["currentcolor"]) {
                    self.border_color[i] = None;
                } else if let Some(c) = single(v).and_then(|c| self.color(c, current)) {
                    self.border_color[i] = Some(c);
                } else {
                    return false;
                }
            }
            P::BorderTopLeftRadius
            | P::BorderTopRightRadius
            | P::BorderBottomRightRadius
            | P::BorderBottomLeftRadius => {
                let i = id as usize - P::BorderTopLeftRadius as usize;
                let parts = split_components(v);
                let first = match parts.as_slice() {
                    [x] => x,
                    [x, y] if parse_length_percentage(y, &ctx).is_some() => x,
                    _ => return false,
                };
                let Some(r) = parse_length_percentage(first, &ctx) else { return false };
                self.bx.border_radius[i] = non_negative(r);
            }
            P::Top | P::Right | P::Bottom | P::Left => {
                let i = id as usize - P::Top as usize;
                let o = if ident_in(v, &["auto"]) {
                    Some(LengthOrAuto::Auto)
                } else {
                    parse_lp(v, &ctx).map(LengthOrAuto::Length)
                };
                let Some(o) = o else { return false };
                *self.bx.inset.side_mut(i) = o;
            }
            P::ZIndex => {
                if ident_in(v, &["auto"]) {
                    self.bx.z_index = None;
                } else if let Some(n) = single(v).and_then(|c| parse_number(c, &ctx)).filter(|n| n.is_finite()) {
                    // `calc()` rounds to the nearest integer (Values 4 §10.9).
                    self.bx.z_index = Some((n + 0.5).floor() as i32);
                } else {
                    return false;
                }
            }
            P::Opacity => {
                let o = match single(v) {
                    Some([Token::Percentage(p)]) => Some(p / 100.0),
                    Some(c) => parse_number(c, &ctx),
                    None => None,
                };
                let Some(o) = o else { return false };
                self.bx.opacity = o.clamp(0.0, 1.0);
            }
            P::OverflowX | P::OverflowY => {
                let table = [
                    ("visible", Overflow::Visible),
                    ("hidden", Overflow::Hidden),
                    ("scroll", Overflow::Scroll),
                    ("auto", Overflow::Auto),
                    ("overlay", Overflow::Auto),
                    ("clip", Overflow::Clip),
                ];
                let Some(o) = kw(v, &table) else { return false };
                if id == P::OverflowX {
                    self.bx.overflow_x = o;
                } else {
                    self.bx.overflow_y = o;
                }
            }
            P::BackgroundColor => {
                let Some(c) = single(v).and_then(|c| self.color(c, current)) else { return false };
                self.bx.background_color = c;
            }
            P::BackgroundImage => {
                let cc = ColorCtx { current, dark_mode: self.dark_mode };
                let Some(i) = parse_background_images(v, &ctx, cc) else { return false };
                self.bx.background_images = i;
            }
            P::BackgroundSize => {
                let Some(l) = parse_background_sizes(v, &ctx) else { return false };
                self.bx.background_sizes = l;
            }
            P::BackgroundPosition => {
                let Some(l) = parse_background_positions(v, &ctx) else { return false };
                self.bx.background_positions = l;
            }
            P::BackgroundRepeat => {
                let Some(l) = parse_background_repeats(v) else { return false };
                self.bx.background_repeats = l;
            }
            P::BackgroundOrigin | P::BackgroundClip => {
                let Some(l) = parse_background_boxes(v) else { return false };
                if id == P::BackgroundOrigin {
                    self.bx.background_origins = l;
                } else {
                    self.bx.background_clips = l;
                }
            }
            P::ObjectFit => {
                let table = [
                    ("fill", ObjectFit::Fill),
                    ("contain", ObjectFit::Contain),
                    ("cover", ObjectFit::Cover),
                    ("none", ObjectFit::None),
                    ("scale-down", ObjectFit::ScaleDown),
                ];
                let Some(f) = kw(v, &table) else { return false };
                self.bx.object_fit = f;
            }
            P::ObjectPosition => {
                let Some(p) = parse_position(&split_components(v), &ctx, false) else { return false };
                self.bx.object_position = ObjectPosition { x: p.x, y: p.y };
            }
            P::TextOverflow => {
                let Some(t) = kw(v, &[("clip", TextOverflow::Clip), ("ellipsis", TextOverflow::Ellipsis)]) else { return false };
                self.bx.text_overflow = t;
            }
            P::Isolation => {
                let Some(i) = kw(v, &[("auto", Isolation::Auto), ("isolate", Isolation::Isolate)]) else { return false };
                self.bx.isolation = i;
            }
            P::OutlineWidth => {
                let w = kw(v, &[("thin", 1.0), ("medium", 3.0), ("thick", 5.0)])
                    .or_else(|| single(v).and_then(|c| parse_length(c, &ctx)).filter(|w| *w >= 0.0));
                let Some(w) = w else { return false };
                self.outline_width = w;
            }
            P::OutlineStyle => {
                // `auto` draws as the UA's focus style: a solid ring here, or a native face's own.
                let table = [
                    ("none", BorderStyle::None),
                    ("auto", BorderStyle::Solid),
                    ("solid", BorderStyle::Solid),
                    ("dashed", BorderStyle::Dashed),
                    ("dotted", BorderStyle::Dotted),
                    ("double", BorderStyle::Double),
                    ("groove", BorderStyle::Solid),
                    ("ridge", BorderStyle::Solid),
                    ("inset", BorderStyle::Solid),
                    ("outset", BorderStyle::Solid),
                ];
                let Some(s) = kw(v, &table) else { return false };
                (self.bx.outline_style, self.bx.outline_auto) = (s, ident_in(v, &["auto"]));
            }
            P::OutlineColor => {
                if ident_in(v, &["currentcolor", "invert"]) {
                    self.outline_color = None;
                } else if let Some(c) = single(v).and_then(|c| self.color(c, current)) {
                    self.outline_color = Some(c);
                } else {
                    return false;
                }
            }
            P::OutlineOffset => {
                let Some(o) = single(v).and_then(|c| parse_length(c, &ctx)) else { return false };
                self.bx.outline_offset = o;
            }
            P::BoxShadow => {
                let Some(s) = parse_box_shadow(v, &ctx, current) else { return false };
                self.bx.box_shadow = s;
            }
            P::FlexDirection => {
                let table = [
                    ("row", FlexDirection::Row),
                    ("row-reverse", FlexDirection::RowReverse),
                    ("column", FlexDirection::Column),
                    ("column-reverse", FlexDirection::ColumnReverse),
                ];
                let Some(d) = kw(v, &table) else { return false };
                self.bx.flex_direction = d;
            }
            P::FlexWrap => {
                let table = [
                    ("nowrap", FlexWrap::NoWrap),
                    ("wrap", FlexWrap::Wrap),
                    ("wrap-reverse", FlexWrap::WrapReverse),
                ];
                let Some(w) = kw(v, &table) else { return false };
                self.bx.flex_wrap = w;
            }
            P::JustifyContent => {
                let table = [
                    ("normal", JustifyContent::FlexStart),
                    ("flex-start", JustifyContent::FlexStart),
                    ("start", JustifyContent::FlexStart),
                    ("left", JustifyContent::FlexStart),
                    ("stretch", JustifyContent::FlexStart),
                    ("flex-end", JustifyContent::FlexEnd),
                    ("end", JustifyContent::FlexEnd),
                    ("right", JustifyContent::FlexEnd),
                    ("center", JustifyContent::Center),
                    ("space-between", JustifyContent::SpaceBetween),
                    ("space-around", JustifyContent::SpaceAround),
                    ("space-evenly", JustifyContent::SpaceEvenly),
                ];
                let word = alignment_keyword(v);
                let Some(j) = kw(word, &table) else { return false };
                self.bx.justify_content = j;
                self.bx.justify_content_stretch = ident_in(word, &["normal", "stretch"]);
            }
            P::AlignItems => {
                let table = [
                    ("normal", AlignItems::Normal),
                    ("stretch", AlignItems::Stretch),
                    ("flex-start", AlignItems::FlexStart),
                    ("start", AlignItems::FlexStart),
                    ("self-start", AlignItems::FlexStart),
                    ("flex-end", AlignItems::FlexEnd),
                    ("end", AlignItems::FlexEnd),
                    ("self-end", AlignItems::FlexEnd),
                    ("center", AlignItems::Center),
                    ("baseline", AlignItems::Baseline),
                ];
                let Some(a) = kw(alignment_keyword(v), &table) else { return false };
                self.bx.align_items = a;
            }
            P::AlignSelf => {
                let table = [
                    ("auto", AlignSelf::Auto),
                    ("normal", AlignSelf::Normal),
                    ("stretch", AlignSelf::Stretch),
                    ("flex-start", AlignSelf::FlexStart),
                    ("start", AlignSelf::FlexStart),
                    ("self-start", AlignSelf::FlexStart),
                    ("flex-end", AlignSelf::FlexEnd),
                    ("end", AlignSelf::FlexEnd),
                    ("self-end", AlignSelf::FlexEnd),
                    ("center", AlignSelf::Center),
                    ("baseline", AlignSelf::Baseline),
                ];
                let Some(a) = kw(alignment_keyword(v), &table) else { return false };
                self.bx.align_self = a;
            }
            P::AlignContent => {
                let table = [
                    ("normal", AlignContent::Stretch),
                    // The layout model uses the fallback position for baseline content alignment.
                    ("baseline", if matches!(v.first(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("last")) {
                        AlignContent::FlexEnd
                    } else { AlignContent::FlexStart }),
                    ("stretch", AlignContent::Stretch),
                    ("flex-start", AlignContent::FlexStart),
                    ("start", AlignContent::FlexStart),
                    ("flex-end", AlignContent::FlexEnd),
                    ("end", AlignContent::FlexEnd),
                    ("center", AlignContent::Center),
                    ("space-between", AlignContent::SpaceBetween),
                    ("space-around", AlignContent::SpaceAround),
                    ("space-evenly", AlignContent::SpaceEvenly),
                ];
                let Some(a) = kw(alignment_keyword(v), &table) else { return false };
                self.bx.align_content = a;
            }
            P::FlexGrow | P::FlexShrink => {
                let Some(n) = single(v).and_then(|c| parse_number(c, &ctx)).filter(|n| *n >= 0.0) else { return false };
                if id == P::FlexGrow {
                    self.bx.flex_grow = n;
                } else {
                    self.bx.flex_shrink = n;
                }
            }
            P::FlexBasis => {
                let Some(b) = parse_size(id, v, &ctx).map(non_negative_size) else { return false };
                self.bx.flex_basis = b;
            }
            P::Order => {
                let Some(n) = single(v).and_then(|c| parse_number(c, &ctx)).filter(|n| n.is_finite()) else { return false };
                self.bx.order = (n + 0.5).floor() as i32;
            }
            P::RowGap | P::ColumnGap => {
                let g = if ident_in(v, &["normal"]) {
                    Some(LengthPercentage::ZERO)
                } else {
                    parse_lp(v, &ctx).map(non_negative)
                };
                let Some(g) = g else { return false };
                if id == P::RowGap {
                    self.bx.row_gap = g;
                } else {
                    self.bx.column_gap = g;
                }
            }
            P::VerticalAlign => {
                let table = [
                    ("baseline", VerticalAlign::Baseline),
                    ("top", VerticalAlign::Top),
                    ("middle", VerticalAlign::Middle),
                    ("bottom", VerticalAlign::Bottom),
                    ("text-top", VerticalAlign::TextTop),
                    ("text-bottom", VerticalAlign::TextBottom),
                    ("sub", VerticalAlign::Sub),
                    ("super", VerticalAlign::Super),
                ];
                let a = kw(v, &table).or_else(|| {
                    // A percentage is of the line height.
                    parse_lp(v, &ctx).map(|l| VerticalAlign::Length(l.resolve(ctx.font_size * 1.2)))
                });
                let Some(a) = a else { return false };
                self.bx.vertical_align = a;
            }
            P::TextDecorationLine => {
                let mut line = TextDecorationLine::default();
                let mut blink = false;
                for c in split_components(v) {
                    match comp_ident(c).map(str::to_ascii_lowercase).as_deref() {
                        Some("none") if ident_in(v, &["none"]) => {}
                        Some("blink") if !blink => blink = true,
                        Some("underline") if !line.underline => line.underline = true,
                        Some("overline") if !line.overline => line.overline = true,
                        Some("line-through") if !line.line_through => line.line_through = true,
                        _ => return false,
                    }
                }
                self.bx.text_decoration_line = line;
            }
            P::TextDecorationColor => {
                if ident_in(v, &["currentcolor"]) {
                    self.bx.text_decoration_color = None;
                } else if let Some(c) = single(v).and_then(|c| self.color(c, current)) {
                    self.bx.text_decoration_color = Some(c);
                } else {
                    return false;
                }
            }
            P::BorderCollapse | P::BorderSpacingH | P::BorderSpacingV | P::TableLayout
            | P::GridTemplateColumns | P::GridTemplateRows | P::GridAutoColumns | P::GridAutoRows
            | P::GridAutoFlow | P::GridColumnStart | P::GridColumnEnd | P::GridRowStart | P::GridRowEnd
            | P::JustifyItems | P::JustifySelf | P::AspectRatio | P::GridTemplateAreas | P::Appearance | P::AccentColor
            | P::CaretColor => {
                return self.apply_layout_property(id, v);
            }
            P::Transform | P::TransformOrigin | P::Translate | P::Rotate | P::Scale | P::BackfaceVisibility
            | P::WillChange => return self.apply_transform_property(id, v),
            P::TransitionProperty | P::TransitionDuration | P::TransitionTimingFunction | P::TransitionDelay
            | P::AnimationName | P::AnimationDuration | P::AnimationTimingFunction | P::AnimationDelay
            | P::AnimationIterationCount | P::AnimationDirection | P::AnimationFillMode | P::AnimationPlayState => {
                // Animation parsers create the optional group only after the whole list parses.
                let saved = self.bx.anim.take();
                self.apply_anim_property(id, v);
                let fresh = std::mem::replace(&mut self.bx.anim, saved);
                let Some(anim) = fresh else { return false };
                self.copy_anim(id, &BoxStyle { anim: Some(anim), ..Default::default() });
            }
            P::Content => {
                let Some(c) = crate::counters::parse_content(v) else { return false };
                self.bx.content = c;
            }
            P::ClipPath | P::Filter | P::BackdropFilter | P::MixBlendMode => return self.apply_effects(id, v),
            P::MaskImage | P::MaskMode | P::MaskSize | P::MaskPosition | P::MaskRepeat | P::MaskOrigin | P::MaskClip
            | P::MaskComposite => return self.apply_mask(id, v),
            P::ContainerType | P::ContainerName => return self.apply_container(id, v),
            P::CounterReset | P::CounterIncrement | P::CounterSet | P::Quotes => return self.apply_counters(id, v),
            P::Clip => {
                let Some(clip) = crate::effects::parse_clip(v, &self.ctx) else { return false };
                self.bx.clip = clip;
            }
            P::TextDecorationStyle | P::TextDecorationThickness | P::TextUnderlineOffset | P::TextWrap | P::Hyphens
            | P::LetterSpacing | P::WordSpacing | P::TabSize | P::TextShadow | P::WebkitLineClamp | P::LineClamp | P::WebkitBoxOrient => {
                return self.apply_text_props(id, v);
            }
            P::ColorScheme => return self.apply_color_scheme(id, v),
        }
        true
    }

    pub(crate) fn finish(self, custom_properties: Arc<CustomProperties>, is_root: bool) -> ComputedStyle {
        self.finish_element(custom_properties, is_root, false)
    }

    /// `is_root` takes the root font size; `is_doc_root` (the document
    /// element, not a pseudo) is blockified, as are floats, absolutely
    /// positioned boxes and flex and grid items (Display 3 §2.7).
    pub(crate) fn finish_element(mut self, custom_properties: Arc<CustomProperties>, is_root: bool, is_doc_root: bool) -> ComputedStyle {
        let out_of_flow = matches!(self.bx.position, Position::Absolute | Position::Fixed);
        if is_doc_root && self.bx.display == Display::Contents {
            self.bx.display = Display::Block;
        } else if is_doc_root || self.parent.box_style.blockify_children || out_of_flow || self.bx.float != Float::None {
            self.bx.display = self.bx.display.blockify();
        }
        if out_of_flow {
            // CSS 2.1 §9.7: an absolutely positioned box does not float.
            self.bx.float = Float::None;
        }
        if self.bx.legacy_box && self.bx.clamp_lines().is_some() {
            // The legacy line clamp: the box keeps its children in flow, so its lines can be cut.
            self.bx.display = if self.bx.display == Display::InlineFlex { Display::InlineBlock } else { Display::FlowRoot };
        } else if self.bx.display == Display::Block && self.bx.standard_clamp().is_some() {
            // A line-clamp container is an independent formatting context (Overflow 4 §5.4).
            self.bx.display = Display::FlowRoot;
        }
        self.bx.blockify_children = match self.bx.display {
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid => true,
            Display::Contents => self.parent.box_style.blockify_children,
            _ => false,
        };
        let color = self.inherited.color;
        for i in 0..4 {
            let drawn = !matches!(self.bx.border_style[i], BorderStyle::None | BorderStyle::Hidden);
            *edge_mut(&mut self.bx.border_width, i) = if drawn { self.border_width[i] } else { 0.0 };
            self.bx.border_color[i] = self.border_color[i].unwrap_or(color);
        }
        let outlined = self.bx.outline_style != BorderStyle::None;
        self.bx.outline_width = if outlined { self.outline_width } else { 0.0 };
        self.bx.outline_color = self.outline_color.unwrap_or(color);
        // Overflow 3 §3.1: next to a scrolling axis (`hidden`, `scroll`,
        // `auto`), `visible` computes to `auto` and `clip` to `hidden`.
        // `visible` beside `clip` stays `visible`: only one axis clips.
        let (x, y) = (self.bx.overflow_x, self.bx.overflow_y);
        let scrolls = |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        let fix = |o: Overflow, other: Overflow| match o {
            Overflow::Visible if scrolls(other) => Overflow::Auto,
            Overflow::Clip if scrolls(other) => Overflow::Hidden,
            o => o,
        };
        self.bx.overflow_x = fix(x, y);
        self.bx.overflow_y = fix(y, x);
        if is_root {
            let size = self.inherited.font_size;
            set_inh!(self, root_font_size, size);
        }
        ComputedStyle { inherited: self.inherited, box_style: self.bx, custom_properties }
    }
}

/// Strip a grammatical alignment prefix. The property's own table further
/// restricts which positions and baseline values it accepts.
fn alignment_keyword(v: &[Token]) -> &[Token] {
    let Some((word @ Token::Ident(_), before)) = v.split_last() else { return &[] };
    let word = std::slice::from_ref(word);
    let prefix = trim(before);
    if prefix.is_empty()
        || (ident_in(prefix, &["first", "last"]) && ident_in(word, &["baseline"]))
        || (ident_in(prefix, &["safe", "unsafe"])
            && ident_in(word, &["center", "start", "end", "self-start", "self-end", "flex-start", "flex-end", "left", "right"]))
    {
        word
    } else {
        &[]
    }
}
