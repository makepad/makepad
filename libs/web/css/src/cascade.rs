#![forbid(unsafe_code)]
//! The cascade: rule buckets, declaration ordering, custom property
//! resolution and the computation of [`ComputedStyle`].
//!
//! Cost per element: the rules in the buckets of its id, classes and tag
//! plus the universal bucket are matched; every declaration of the matching
//! rules is applied once, in ascending cascade order (see `scoping`).

use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use crate::layout_props::{BackgroundClip, ObjectFit, ObjectPosition};
use crate::values::{
    comp_ident, CalcNode, ColorCtx, parse_length, parse_length_percentage, parse_number, split_components,
    LengthOrAuto, LengthPercentage,
};
use makepad_web_types::BorderStyle;
use std::sync::Arc;

pub use crate::engine::{RuleSet, StyleEngine};

/// A non-negative property's value: a `calc()` that came out negative
/// clamps to zero (Values 4 §10.12) instead of being rejected.
pub(crate) fn non_negative(lp: LengthPercentage) -> LengthPercentage {
    match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        LengthPercentage::Percent(p) => LengthPercentage::Percent(p.max(0.0)),
        LengthPercentage::Calc(n) => {
            LengthPercentage::Calc(Arc::new(CalcNode::Max(vec![(*n).clone(), CalcNode::Value { px: 0.0, percent: 0.0 }])))
        }
    }
}

pub(crate) fn non_negative_size(s: LengthOrAuto) -> LengthOrAuto {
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
            | P::ColumnGap | P::LineHeight | P::FlexBasis | P::FlexGrow | P::FlexShrink
            | P::BorderSpacingH | P::BorderSpacingV | P::FontSize
            | P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth
    );
    let negative = |c: &[Token]| {
        matches!(c, [Token::Number { value, .. } | Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0)
    };
    (non_negative && crate::values::components(v).any(negative))
        || (matches!(id, P::ZIndex | P::Order) && matches!(v, [Token::Number { is_integer: false, .. }]))
}

impl BoxStyle {
    /// Retain the sizing basis in the typed field so normal intrinsic and flex
    /// sizing can measure it before evaluating the calculation.
    pub fn set_calc_size(&mut self, id: PropId, tokens: &[Token], ctx: &crate::LengthCtx) -> bool {
        use crate::CalcSizeBasis as B;
        let Some(calc) = crate::CalcSizeExpr::parse(id, tokens, ctx) else { return false };
        let Some(css) = crate::CalcSizeExpr::serialize(id, tokens, Some(ctx)) else { return false };
        let mut basis = &calc.basis;
        while let B::Nested(inner) = basis { basis = &inner.basis; }
        let value = match basis {
            B::Any if matches!(calc.basis, B::Any) => LengthOrAuto::Length(LengthPercentage::Calc(Arc::new(calc.expr.clone()))),
            B::MinContent => LengthOrAuto::MinContent,
            B::MaxContent => LengthOrAuto::MaxContent,
            B::FitContent => LengthOrAuto::FitContent(None),
            B::FitContentLimit(n) => LengthOrAuto::FitContent(Some(n.clone())),
            B::Content => LengthOrAuto::Content,
            B::Stretch => LengthOrAuto::Stretch(None),
            B::Length(v) => LengthOrAuto::Length(v.clone()),
            _ => LengthOrAuto::Auto,
        };
        let slot = match id {
            PropId::Width => &mut self.width, PropId::Height => &mut self.height,
            PropId::MinWidth => &mut self.min_width, PropId::MinHeight => &mut self.min_height,
            PropId::MaxWidth => &mut self.max_width, PropId::MaxHeight => &mut self.max_height,
            PropId::FlexBasis => &mut self.flex_basis, _ => return false,
        };
        *slot = value;
        self.ext.get_or_insert_with(Default::default).set_extra(id, Some(css));
        true
    }

    /// The computed calculation only exists for explicitly specified or animated calc-size().
    pub fn calc_size_expression(&self, id: PropId) -> Option<crate::CalcSizeExpr> {
        let css = self.ext.as_ref()?.extra(id)?;
        crate::CalcSizeExpr::parse(id, &crate::tokenize(css), &Default::default())
    }
}

#[path = "calc_size_interp.rs"]
mod calc_size_interp;

impl ComputedStyle {
    /// Two sizing functions can share a basis if one uses "any" or both use the same
    /// intrinsic size, after nested bases are expanded or, against a plain length, kept.
    pub fn interpolate_size_css(&self, id: PropId, b: &ComputedStyle,
        allow_keywords: bool, p: f32) -> Option<String> {
        calc_size_interp::interpolate(self, b, id, allow_keywords, p)
    }
}

impl Builder<'_> {
    /// Parses a single color component with full wide-gamut `currentColor` fidelity.
    pub(crate) fn parse_color_origin(&self, v: &[Token], use_parent: bool) -> Option<crate::color_rcs::ParsedColor> {
        let current = if use_parent { self.parent.inherited.color } else { self.inherited.color };
        let cc = ColorCtx { current, dark_mode: self.dark_mode };
        let origin = if crate::color_rcs::contains_currentcolor(v) {
            let ext = if use_parent { &self.parent.inherited.ext } else { &self.inherited.ext };
            ext.as_deref()
                .and_then(|e| e.color_css.as_deref())
                .and_then(|s| {
                    let toks = crate::tokenizer::tokenize(s);
                    let comps = split_components(&toks);
                    match comps.as_slice() {
                        [one] => crate::color_rcs::parse_parsed_color(one, cc),
                        _ => None,
                    }
                })
        } else {
            None
        };
        single(v).and_then(|c| crate::color_rcs::parse_parsed_color_origin(c, cc, origin))
    }

    /// Store a resolved background or border colour and its CSSOM/animation metadata.
    pub(crate) fn set_box_color(&mut self, id: PropId, rgba: makepad_web_types::Color,
        css: Option<String>, deferred: Option<&[Token]>) {
        if id == PropId::BackgroundColor {
            self.bx.background_color = rgba;
        } else {
            self.border_color[id as usize - PropId::BorderTopColor as usize] = Some(rgba);
        }
        if css.is_some() || deferred.is_some() || self.bx.ext.is_some() {
            let ext = self.bx.ext.get_or_insert_with(Default::default);
            ext.set_computed_color(id, css);
            ext.set_deferred_color(id, deferred.map(Arc::from));
        }
    }

    /// Applies one longhand; an invalid value leaves the property as it was.
    pub(crate) fn apply(&mut self, id: PropId, v: &[Token]) {
        let _ = self.apply_checked(id, v);
    }

    /// A CSS-wide keyword: copies `id` from the parent (`inherit`) or the initial style.
    pub(crate) fn apply_css_wide_from(&mut self, id: PropId, inherit: bool) {
        use PropId as P;
        let src = if inherit { self.parent } else { self.initial };
        if id == P::BoxShadow {
            let css = src.box_style.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned);
            if css.is_some() || self.bx.ext.is_some() {
                self.bx.ext.get_or_insert_with(Default::default).set_computed_color(id, css);
            }
        }
        if matches!(id, P::TransitionBehavior | P::AnimationComposition) {
            self.copy_anim(id, &src.box_style);
        } else { self.copy_from(id, src, inherit); }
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
            } else if ["unset", "revert", "revert-layer", "revert-rule"].iter().any(|k| word.eq_ignore_ascii_case(k)) {
                Some(id.is_inherited())
            } else {
                None
            };
            if let Some(inherit) = inherit {
                self.apply_css_wide_from(id, inherit);
                return true;
            }
        }
        let ctx = self.ctx;
        let current = self.inherited.color;
        match id {
            P::Color | P::FontFamily | P::FontSize | P::FontWeight | P::FontStyle
            | P::LineHeight | P::TextAlign | P::TextTransform | P::TextIndent | P::OverflowWrap
            | P::WordBreak | P::Visibility | P::Cursor | P::PointerEvents | P::ListStyleType
            | P::Direction => return self.apply_text(id, v),
            P::Display => {
                let Some((d, css)) = crate::layout_props::parse_display_ext(v) else { return false };
                (self.bx.display, self.bx.legacy_box) = (d, ident_in(v, &["-webkit-box", "-webkit-inline-box"]));
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.display_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).display_css = css;
                }
            }
            P::Position => {
                let table = [
                    ("static", Position::Static), ("relative", Position::Relative), ("absolute", Position::Absolute),
                    ("fixed", Position::Fixed), ("sticky", Position::Sticky), ("-webkit-sticky", Position::Sticky),
                ];
                let Some(p) = kw(v, &table) else { return false };
                self.bx.position = p;
            }
            P::Float => {
                let rtl = self.inherited.direction == Direction::Rtl;
                let table = [
                    ("none", (Float::None, None)), ("left", (Float::Left, None)), ("right", (Float::Right, None)),
                    ("inline-start", (if rtl { Float::Right } else { Float::Left }, Some("inline-start"))),
                    ("inline-end", (if rtl { Float::Left } else { Float::Right }, Some("inline-end"))),
                ];
                let Some((f, log)) = kw(v, &table) else { return false };
                self.bx.float = f;
                if log.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.float_logical.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).float_logical = log;
                }
            }
            P::Clear => {
                let rtl = self.inherited.direction == Direction::Rtl;
                let table = [
                    ("none", (Clear::None, None)), ("left", (Clear::Left, None)), ("right", (Clear::Right, None)),
                    ("both", (Clear::Both, None)),
                    ("inline-start", (if rtl { Clear::Right } else { Clear::Left }, Some("inline-start"))),
                    ("inline-end", (if rtl { Clear::Left } else { Clear::Right }, Some("inline-end"))),
                ];
                let Some((c, log)) = kw(v, &table) else { return false };
                self.bx.clear = c;
                if log.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.clear_logical.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).clear_logical = log;
                }
            }
            P::BoxSizing => {
                let table = [("content-box", BoxSizing::ContentBox), ("border-box", BoxSizing::BorderBox)];
                let Some(b) = kw(v, &table) else { return false };
                self.bx.box_sizing = b;
            }
            P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight | P::FlexBasis => {
                if matches!(v.first(), Some(Token::Function(f)) if f.eq_ignore_ascii_case("calc-size")) {
                    return self.bx.set_calc_size(id, v, &ctx);
                }
                let Some(s) = parse_size(id, v, &ctx).map(non_negative_size) else { return false };
                if let Some(ext) = &mut self.bx.ext { ext.set_extra(id, None); }
                let slot = match id {
                    P::Width => &mut self.bx.width,
                    P::Height => &mut self.bx.height,
                    P::MinWidth => &mut self.bx.min_width,
                    P::MinHeight => &mut self.bx.min_height,
                    P::MaxWidth => &mut self.bx.max_width,
                    P::MaxHeight => &mut self.bx.max_height,
                    _ => &mut self.bx.flex_basis,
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
                let has_cc = crate::color_rcs::contains_currentcolor(v);
                if ident_in(v, &["currentcolor"]) {
                    self.border_color[i] = None;
                    if let Some(ext) = self.bx.ext.as_mut() { ext.set_computed_color(id, None); }
                    self.bx.ext.get_or_insert_with(Default::default).set_deferred_color(id, Some(Arc::from(v)));
                } else if let Some(pc) = self.parse_color_origin(v, false) {
                    let css = (!pc.is_legacy).then(|| pc.serialize_computed());
                    self.set_box_color(id, pc.rgba(), css, has_cc.then_some(v));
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
                let (rx_tok, ry_tok) = match parts.as_slice() {
                    [x] => (*x, None),
                    [x, y] => (*x, Some(*y)),
                    _ => return false,
                };
                let Some(rx) = parse_length_percentage(rx_tok, &ctx).map(non_negative) else { return false };
                let ry = match ry_tok {
                    Some(y) => match parse_length_percentage(y, &ctx).map(non_negative) {
                        Some(r) => r,
                        None => return false,
                    },
                    None => rx.clone(),
                };
                self.bx.border_radius[i] = rx.clone();
                if ry != rx || self.bx.ext.as_ref().is_some_and(|e| e.border_radius_v.is_some()) {
                    let existing = self.bx.border_radius.clone();
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    let vr = ext.border_radius_v.get_or_insert(existing);
                    vr[i] = ry;
                }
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
                } else if let Some(n) = single(v).and_then(|c| crate::calc::parse_integer(c, &ctx)) {
                    self.bx.z_index = Some(n);
                } else {
                    return false;
                }
            }
            P::Opacity => {
                let Some(o) = single(v).and_then(|c| crate::calc::parse_number_or_percentage(c, &ctx)) else { return false };
                self.bx.opacity = if o.is_nan() { 0.0 } else { o.clamp(0.0, 1.0) };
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
                let Some(pc) = self.parse_color_origin(v, false) else { return false };
                let css = (!pc.is_legacy).then(|| pc.serialize_computed());
                let deferred = crate::color_rcs::contains_currentcolor(v).then_some(v);
                self.set_box_color(id, pc.rgba(), css, deferred);
            }
            P::BackgroundImage => {
                let cc = ColorCtx { current, dark_mode: self.dark_mode };
                let Some((i, blends)) = crate::bg_parse::parse_background_layers(v, &ctx, cc) else { return false };
                self.bx.background_images = i;
                let css = crate::extra_props::serialize_bg_images_computed(v, &ctx, cc);
                // `currentcolor` in a gradient computes to itself, so an inheriting child
                // resolves it against its own `color` (CSS Color 4 §6.4).
                let deferred = crate::color_rcs::contains_currentcolor(v).then(|| std::sync::Arc::from(v));
                if blends.is_some() || css.is_some() || deferred.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.bg_cross_fades = blends;
                    ext.set_extra(P::BackgroundImage, css);
                    ext.set_deferred_color(P::BackgroundImage, deferred);
                }
            }
            P::BackgroundSize => {
                let Some(l) = parse_background_sizes(v, &ctx) else { return false };
                self.bx.background_sizes = l;
            }
            P::BackgroundPositionX | P::BackgroundPositionY => {
                let is_y = id == P::BackgroundPositionY;
                let Some(l) = parse_background_axis(v, &ctx, is_y) else { return false };
                self.bx.set_bg_position_axis(is_y, l);
                let logical = if is_y { ["y-start", "y-end"] } else { ["x-start", "x-end"] };
                if let Some(kw) = comp_ident(v).and_then(|w| logical.into_iter().find(|k| w.eq_ignore_ascii_case(k))) {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(id, Some(kw.to_owned()));
                }
            }
            P::BackgroundRepeat => {
                let Some(l) = parse_background_repeats(v) else { return false };
                self.bx.background_repeats = l;
            }
            P::BackgroundOrigin => {
                let Some(l) = parse_background_boxes(v) else { return false };
                self.bx.background_origins = l;
            }
            P::BackgroundClip => {
                let Some(pairs) = crate::bg_parse::layer_list(v, |c| match c {
                    [one] => kw(one, &[
                        ("border-box", (BackgroundClip::BorderBox, "border-box")),
                        ("padding-box", (BackgroundClip::PaddingBox, "padding-box")),
                        ("content-box", (BackgroundClip::ContentBox, "content-box")),
                        ("border-area", (BackgroundClip::BorderBox, "border-area")),
                        ("text", (BackgroundClip::ContentBox, "text")),
                    ]),
                    [a, b] if (ident_in(a, &["border-area"]) && ident_in(b, &["text"]))
                        || (ident_in(a, &["text"]) && ident_in(b, &["border-area"])) => {
                        Some((BackgroundClip::BorderBox, "border-area text"))
                    }
                    _ => None,
                }) else { return false };
                self.bx.background_clips = pairs.iter().map(|(c, _)| *c).collect();
                let ext = pairs.iter().any(|(_, s)| matches!(*s, "border-area" | "text" | "border-area text"))
                    .then(|| pairs.iter().map(|(_, s)| *s).collect());
                if ext.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.bg_clips_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).bg_clips_css = ext;
                }
            }
            P::ObjectFit => {
                let comps = split_components(v);
                let (f, ext) = match comps.as_slice() {
                    [a] => {
                        let Some(of) = kw(a, &[
                            ("fill", ObjectFit::Fill), ("contain", ObjectFit::Contain), ("cover", ObjectFit::Cover),
                            ("none", ObjectFit::None), ("scale-down", ObjectFit::ScaleDown),
                        ]) else { return false };
                        (of, None)
                    }
                    [a, b] if (ident_in(a, &["contain"]) && ident_in(b, &["scale-down"]))
                        || (ident_in(a, &["scale-down"]) && ident_in(b, &["contain"])) => (ObjectFit::ScaleDown, Some("scale-down")),
                    [a, b] if (ident_in(a, &["cover"]) && ident_in(b, &["scale-down"]))
                        || (ident_in(a, &["scale-down"]) && ident_in(b, &["cover"])) => (ObjectFit::Cover, Some("cover scale-down")),
                    _ => return false,
                };
                self.bx.object_fit = f;
                if ext.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.object_fit_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).object_fit_css = ext;
                }
            }
            P::ObjectPosition => {
                let flow = (self.inherited.writing_mode(), self.inherited.direction);
                let Some(p) = crate::bg_parse::parse_position_dir(&split_components(v), &ctx, false, flow) else { return false };
                self.bx.object_position = ObjectPosition { x: p.x, y: p.y };
            }
            P::TextOverflow => {
                let Some((kind, string, pair)) = crate::text_props::text_overflow(v) else { return false };
                self.bx.text_overflow = kind;
                if string.is_some() || pair.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.text_overflow_str = string;
                    ext.set_extra(id, pair);
                }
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
                let has_cc = crate::color_rcs::contains_currentcolor(v);
                if ident_in(v, &["currentcolor", "invert"]) {
                    self.outline_color = None;
                    if let Some(ext) = self.bx.ext.as_mut() { ext.set_computed_color(id, None); }
                    if has_cc {
                        self.bx.ext.get_or_insert_with(Default::default).set_deferred_color(id, Some(Arc::from(v)));
                    }
                } else if let Some(pc) = self.parse_color_origin(v, false) {
                    self.outline_color = Some(pc.rgba());
                    let css_opt = (!pc.is_legacy).then(|| pc.serialize_computed());
                    if css_opt.is_some() || has_cc || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.set_computed_color(id, css_opt);
                        ext.set_deferred_color(id, has_cc.then(|| Arc::from(v)));
                    }
                } else {
                    return false;
                }
            }
            P::OutlineOffset => {
                let Some(o) = single(v).and_then(|c| parse_length(c, &ctx)) else { return false };
                self.bx.outline_offset = o;
            }
            P::BoxShadow => {
                let Some(s) = parse_box_shadow(v, &ctx, ColorCtx { current, dark_mode: self.dark_mode }) else { return false };
                let mut modern = false;
                let colors: Vec<_> = crate::values::split_commas(v).iter().zip(&s).map(|(layer, shadow)| {
                    let parsed = split_components(layer).iter().find_map(|c| self.parse_color_origin(c, false))
                        .or_else(|| self.parse_color_origin(&[Token::Ident("currentcolor".into())], false))
                        .unwrap_or_else(|| crate::color_rcs::ParsedColor::from_legacy_rgba(shadow.color));
                    modern |= !parsed.is_legacy;
                    parsed
                }).collect();
                if modern || self.bx.ext.is_some() {
                    let css = modern.then(|| colors.iter().map(|c| c.serialize_computed()).collect::<Vec<_>>().join(", "));
                    self.bx.ext.get_or_insert_with(Default::default).set_computed_color(id, css);
                }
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
                let Some((w, ext)) = crate::extra_props::parse_flex_wrap(v) else { return false };
                self.bx.flex_wrap = w;
                if ext.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::FlexWrap, ext.map(str::to_owned));
                }
            }
            P::JustifyContent | P::AlignItems | P::AlignSelf | P::AlignContent => {
                return self.apply_alignment(id, v);
            }
            P::FlexGrow | P::FlexShrink => {
                let Some(n) = single(v).and_then(|c| parse_number(c, &ctx)).map(|n| if n.is_nan() { 0.0 } else { n.max(0.0) }) else { return false };
                if id == P::FlexGrow {
                    self.bx.flex_grow = n;
                } else {
                    self.bx.flex_shrink = n;
                }
            }
            P::Order => {
                let Some(n) = single(v).and_then(|c| crate::calc::parse_integer(c, &ctx)) else { return false };
                self.bx.order = n;
            }
            P::RowGap | P::ColumnGap => {
                let normal = ident_in(v, &["normal"]);
                let g = if normal {
                    Some(LengthPercentage::ZERO)
                } else {
                    parse_lp(v, &ctx).map(non_negative)
                };
                let Some(g) = g else { return false };
                if id == P::RowGap {
                    self.bx.row_gap = g;
                    self.bx.row_gap_normal = normal;
                } else {
                    self.bx.column_gap = g;
                    self.bx.column_gap_normal = normal;
                }
            }
            P::VerticalAlign | P::TextDecorationLine | P::TextDecorationColor => return self.apply_text(id, v),
            P::BorderCollapse | P::BorderSpacingH | P::BorderSpacingV | P::TableLayout
            | P::GridTemplateColumns | P::GridTemplateRows | P::GridAutoColumns | P::GridAutoRows
            | P::GridAutoFlow | P::GridColumnStart | P::GridColumnEnd | P::GridRowStart | P::GridRowEnd
            | P::JustifyItems | P::JustifySelf | P::AspectRatio | P::GridTemplateAreas | P::Appearance | P::AccentColor
            | P::CaretColor => {
                return self.apply_layout_property(id, v);
            }
            P::Transform | P::TransformOrigin | P::Translate | P::Rotate | P::Scale | P::BackfaceVisibility
            | P::WillChange => return self.apply_transform_property(id, v),
            P::TransitionBehavior | P::AnimationComposition | P::TransitionProperty | P::TransitionDuration | P::TransitionTimingFunction | P::TransitionDelay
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
                if let Some(c) = crate::counters::parse_content(v) {
                    self.bx.content = c;
                    if let Some(ext) = self.bx.ext.as_mut() { ext.set_extra(P::Content, None); }
                } else {
                    let cc = ColorCtx { current, dark_mode: self.dark_mode };
                    let Some(s) = crate::extra_props::parse_content_image_set(v, &ctx, cc) else { return false };
                    self.bx.content = Content::None;
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::Content, Some(s));
                }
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
            P::TextDecorationStyle | P::TextDecorationThickness | P::TextUnderlineOffset | P::Hyphens
            | P::LetterSpacing | P::WordSpacing | P::TabSize | P::TextShadow | P::WebkitLineClamp | P::LineClamp | P::WebkitBoxOrient => {
                return self.apply_text_props(id, v);
            }
            P::ColorScheme => return self.apply_color_scheme(id, v),
            id if crate::extra_props::is_extra_prop(id) => return self.apply_extra_prop(id, v),
            _ => return false,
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
        self.resolve_line_clamp();
        let out_of_flow = matches!(self.bx.position, Position::Absolute | Position::Fixed);
        if is_doc_root && self.bx.display == Display::Contents {
            self.bx.display = Display::Block;
            if let Some(ext) = self.bx.ext.as_mut() { ext.display_css = None; }
        } else if is_doc_root || self.parent.box_style.blockify_children || out_of_flow || self.bx.float != Float::None {
            if out_of_flow || self.bx.float != Float::None {
                self.bx.orig_display_inline = self.bx.display.is_inline_level();
            }
            self.bx.display = self.bx.display.blockify();
            if let Some(ext) = self.bx.ext.as_mut() {
                ext.display_css = ext.display_css.and_then(|s| match s {
                    "inline list-item" | "run-in list-item" | "run-in" => None,
                    "inline flow-root list-item" | "run-in flow-root list-item" => Some("flow-root list-item"),
                    "ruby" | "run-in ruby" | "block ruby" => Some("block ruby"),
                    "math" | "run-in math" | "block math" => Some("block math"),
                    "-webkit-inline-box" | "-webkit-box" => Some("-webkit-box"),
                    "ruby-base" | "ruby-text" | "ruby-base-container" | "ruby-text-container"
                    | "run-in flow-root" | "run-in flex" | "run-in grid" | "run-in table" => None,
                    "inline grid-lanes" | "inline-grid-lanes" | "run-in grid-lanes" => Some("grid-lanes"),
                    other => Some(other),
                });
            }
        }
        crate::grid_shorthand::finish_subgrid(&mut self.bx, self.parent, &self.inherited, out_of_flow);
        if out_of_flow {
            // CSS 2.1 §9.7: an absolutely positioned box does not float.
            self.bx.float = Float::None;
            if let Some(ext) = self.bx.ext.as_mut() { ext.float_logical = None; }
        }
        if self.bx.legacy_box && self.bx.ext.as_ref().and_then(|e| e.extra(PropId::FlexWrap)).is_some() {
            self.bx.flex_wrap = FlexWrap::NoWrap;
        }
        if self.bx.legacy_box && self.bx.box_orient_vertical && (self.bx.std_line_clamp.is_some()
            || matches!(self.bx.ext.as_ref().and_then(|e| e.extra(PropId::Continue)), Some("discard" | "-webkit-legacy"))) {
            // The legacy line clamp: the box keeps its children in flow, so its lines can be cut.
            self.bx.display = if self.bx.display == Display::InlineFlex { Display::InlineBlock } else { Display::FlowRoot };
            if let Some(ext) = self.bx.ext.as_mut() { ext.display_css = None; }
        } else if self.bx.display == Display::Block && self.bx.standard_clamp().is_some() {
            // A line-clamp container is an independent formatting context (Overflow 4 §5.4).
            self.bx.display = Display::FlowRoot;
            if let Some(ext) = self.bx.ext.as_mut() { ext.display_css = None; }
        }
        self.bx.blockify_children = match self.bx.display {
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid => true,
            Display::Contents => self.parent.box_style.blockify_children,
            _ => false,
        };
        let color = self.inherited.color;
        self.bx.border_color_current = 0;
        for i in 0..4 {
            *edge_mut(&mut self.bx.border_width_computed, i) = self.border_width[i];
            self.bx.border_color_current |= u8::from(self.border_color[i].is_none()) << i;
            let drawn = !matches!(self.bx.border_style[i], BorderStyle::None | BorderStyle::Hidden);
            *edge_mut(&mut self.bx.border_width, i) = if drawn { self.border_width[i] } else { 0.0 };
            self.bx.border_color[i] = self.border_color[i].unwrap_or(color);
        }
        self.bx.outline_width_computed = self.outline_width;
        let outlined = self.bx.outline_style != BorderStyle::None;
        self.bx.outline_width = if outlined { self.outline_width } else { 0.0 };
        self.bx.outline_color = self.outline_color.unwrap_or(color);
        crate::clip_shape::resolve_half_border_box(&mut self.bx);
        crate::sizing_ext::cv_auto_gains_auto(&mut self.bx);
        // Overflow 3 §3.1: next to a scrolling axis (`hidden`, `scroll`,
        // `auto`), `visible` computes to `auto`. `clip` stays `clip` beside a
        // scroller (CSSWG #5572), so one axis can clip while the other scrolls.
        let (x, y) = (self.bx.overflow_x, self.bx.overflow_y);
        let scrolls = |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        let fix = |o: Overflow, other: Overflow| match o {
            Overflow::Visible if scrolls(other) => Overflow::Auto,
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

#[cfg(test)]
#[test]
fn column_gap_normal_bit_tracks_cascade_and_inherit() {
    let engine = StyleEngine::new();
    let style = |css: &str, parent: Option<&ComputedStyle>| engine.compute_style(crate::ua::tests::El("div"),
        parent, &crate::parse_inline_style(css), Default::default());
    for (css, normal) in [("", true), ("column-gap:normal", true), ("column-gap:0", false), ("column-gap:10px", false)] {
        assert_eq!(style(css, None).box_style.column_gap_is_normal(), normal, "{css}");
    }
    let parent = style("gap:10px;gap:normal", None);
    assert!(style("gap:inherit", Some(&parent)).box_style.column_gap_is_normal());
    assert!(!style("gap:inherit", Some(&style("gap:0", None))).box_style.column_gap_is_normal());
}
