#![forbid(unsafe_code)]
//! The cascade: rule buckets, declaration ordering, custom property
//! resolution and the computation of [`ComputedStyle`].
//!
//! Cost per element: the rules in the buckets of its id, classes and tag
//! plus the universal bucket are matched; every declaration of the matching
//! rules is applied once, in ascending cascade order (see `scoping`).

use crate::shorthand::*;
use crate::prepared_fast::{BORDER_WIDTH, BOX_SIZING, CLEAR, FLEX_DIRECTION, FLOAT, OVERFLOW, POSITION};
use crate::style::*;
use crate::tokenizer::Token;
use crate::layout_props::{BackgroundClip, ObjectFit, ObjectPosition};
use crate::values::{
    comp_ident, CalcNode, ColorCtx, parse_length, parse_length_percentage, parse_number, components, split_components,
    LengthOrAuto, LengthPercentage,
};
use makepad_web_types::{BorderStyle, EdgeSizes};
use std::sync::Arc;

pub use crate::engine::{RuleSet, StyleEngine};

/// A non-negative property's value: a `calc()` that came out negative
/// clamps to zero (Values 4 §10.12) instead of being rejected.
pub(crate) fn non_negative(lp: LengthPercentage) -> LengthPercentage {
    match lp {
        LengthPercentage::Calc(n) => {
            let zero = CalcNode::Value { px: 0.0, percent: 0.0 };
            LengthPercentage::Calc(Arc::new(CalcNode::Max(vec![Arc::unwrap_or_clone(n), zero])))
        }
        other => other.clamp_resolved(),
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
            | P::BorderSpacingH | P::BorderSpacingV | P::FontSize | P::OutlineWidth
            | P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth
    );
    (non_negative && components(v).any(crate::values::negative_literal))
        || (matches!(id, P::ZIndex | P::Order) && matches!(v, [Token::Number { is_integer: false, .. }]))
}

// Keep the sizing longhands and their storage together. Width and height
// live directly on the box, while constraints share the limits group.
macro_rules! sizing_longhands {
    (direct { $($direct:ident => $field:ident),+ } limits { $($limit:ident => $bound:ident),+ }) => {
        impl PropId {
            /// Whether this property can have an intrinsic sizing basis.
            #[inline]
            pub fn is_box_size(self) -> bool {
                matches!(self, $(Self::$direct)|+ | $(Self::$limit)|+)
            }
        }

        impl BoxStyle {
            /// The typed value of a physical size, margin or inset.
            #[inline]
            pub fn box_length(&self, id: PropId) -> Option<&LengthOrAuto> {
                use PropId as P;
                Some(match id {
                    $(P::$direct => &self.$field,)+
                    $(P::$limit => &self.limits.$bound,)+
                    P::Top | P::Right | P::Bottom | P::Left => self.pos.inset.side(id as usize - P::Top as usize),
                    P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => self.margin.side(id as usize - P::MarginTop as usize),
                    _ => return None,
                })
            }

            /// Mutate the typed field without changing separately stored CSS text.
            pub fn box_length_mut(&mut self, id: PropId) -> Option<&mut LengthOrAuto> {
                use PropId as P;
                Some(match id {
                    $(P::$direct => &mut self.$field,)+
                    $(P::$limit => &mut self.limits_mut().$bound,)+
                    P::Top | P::Right | P::Bottom | P::Left => self.pos_mut().inset.side_mut(id as usize - P::Top as usize),
                    P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => self.margin.side_mut(id as usize - P::MarginTop as usize),
                    _ => return None,
                })
            }
        }
    };
}

sizing_longhands! {
    direct { Width => width, Height => height }
    limits { MinWidth => min_width, MinHeight => min_height, MaxWidth => max_width, MaxHeight => max_height, FlexBasis => flex_basis }
}

impl BoxStyle {
    pub(crate) fn set_display(&mut self, display: Display, legacy: bool, css: Option<&'static str>, layout: Option<Box<str>>) {
        self.display = display;
        self.set_legacy_box(legacy);
        if css.is_some() || layout.is_some() || self.ext.is_some() {
            let ext = self.ext.get_or_insert_with(Default::default);
            ext.display_css = css;
            ext.layout_name = layout;
        }
    }

    pub(crate) fn set_float(&mut self, value: Float, logical: Option<&'static str>) {
        self.float = value;
        if logical.is_some() || self.ext.is_some() {
            self.ext.get_or_insert_with(Default::default).float_logical = logical;
        }
    }

    pub(crate) fn set_clear(&mut self, value: Clear, logical: Option<&'static str>) {
        self.clear = value;
        if logical.is_some() || self.ext.is_some() {
            self.ext.get_or_insert_with(Default::default).clear_logical = logical;
        }
    }

    pub(crate) fn set_gap(&mut self, id: PropId, gap: LengthPercentage, normal: bool) {
        let limits = self.limits_mut();
        if id == PropId::RowGap {
            limits.row_gap = gap;
            limits.row_gap_normal = normal;
        } else {
            limits.column_gap = gap;
            limits.column_gap_normal = normal;
        }
    }

    pub(crate) fn set_flex_factor(&mut self, id: PropId, value: f32) {
        let n = if value.is_nan() { 0.0 } else { value.max(0.0) };
        if id == PropId::FlexGrow {
            self.limits_mut().flex_grow = n;
        } else {
            self.limits_mut().flex_shrink = n;
        }
    }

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
        self.set_size(id, value, Some(css))
    }

    pub(crate) fn set_size(&mut self, id: PropId, value: LengthOrAuto, css: Option<String>) -> bool {
        if !id.is_box_size() { return false; }
        *self.box_length_mut(id).expect("sizing longhand") = value;
        self.set_extra(id, css);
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

/// Preserve logical float/clear keywords after resolving the physical side.
fn side_keyword<T: Copy>(v: &[Token], direction: Direction, physical: &[(&str, T)], left: T, right: T)
    -> Option<(T, Option<&'static str>)> {
    if let Some(value) = kw(v, physical) { return Some((value, None)); }
    let word = comp_ident(v)?;
    let logical = ["inline-start", "inline-end"].into_iter().find(|s| word.eq_ignore_ascii_case(s))?;
    let is_left = (logical == "inline-start") == (direction == Direction::Ltr);
    Some((if is_left { left } else { right }, Some(logical)))
}

impl Builder<'_> {
    /// The paint contract draws relief styles as solid. Keep their keyword for CSSOM.
    pub(crate) fn apply_line_style(&mut self, id: PropId, (name, style): (&str, BorderStyle)) {
        let relief = matches!(name, "groove" | "ridge" | "inset" | "outset").then(|| name.to_owned());
        if id == PropId::OutlineStyle {
            let paint = self.bx.paint_mut();
            paint.outline_style = style;
            paint.outline_auto = name == "auto";
            self.bx.set_extra(id, relief);
        } else {
            self.set_border_style(id, style, relief);
        }
    }

    /// Parses a single color component with full wide-gamut `currentColor` fidelity.
    pub(crate) fn parse_color_origin(&self, v: &[Token], use_parent: bool) -> Option<crate::color_rcs::ParsedColor> {
        let current = if use_parent { self.parent.inherited.color } else { self.inherited.color };
        let cc = ColorCtx { current, dark_mode: self.dark_mode };
        let origin = if crate::color_rcs::contains_currentcolor(v) {
            let ext = if use_parent { &self.parent.inherited.ext } else { &self.inherited.ext };
            ext.as_deref()
                .and_then(|e| e.color_css.as_deref())
                .and_then(|s| {
                    let tokens = crate::tokenizer::tokenize(s);
                    crate::color_rcs::parse_parsed_color(crate::values::only_component(&tokens)?, cc)
                })
        } else {
            None
        };
        single(v).and_then(|c| crate::color_rcs::parse_parsed_color_origin(c, cc, origin))
    }

    /// A missing color tracks the foreground. Backgrounds store resolved RGBA even
    /// for currentcolor, and the original expression for inheritance and animation.
    pub(crate) fn set_box_color(
        &mut self,
        id: PropId,
        rgba: Option<makepad_web_types::Color>,
        css: Option<String>,
        deferred: Option<&[Token]>,
    ) {
        match id {
            PropId::BackgroundColor => self.bx.paint_mut().background_color = rgba.unwrap_or(self.inherited.color),
            PropId::OutlineColor => self.outline_color = rgba,
            PropId::TextDecorationColor => self.bx.paint_mut().text_decoration_color = rgba,
            _ => self.border_color[id as usize - PropId::BorderTopColor as usize] = rgba,
        }
        self.bx.set_color_metadata(id, css, deferred);
    }

    /// Applies one longhand; an invalid value leaves the property as it was.
    pub(crate) fn apply(&mut self, id: PropId, v: &[Token]) {
        let _ = self.apply_checked(id, v);
    }

    /// A CSS-wide keyword: copies `id` from the parent (`inherit`) or the initial style.
    pub(crate) fn apply_css_wide_from(&mut self, id: PropId, inherit: bool) {
        use PropId as P;
        let src = if inherit { self.parent } else { self.initial };
        self.reads_parent_box |= inherit && !id.is_inherited();
        if id == P::JustifyItems && !inherit {
            self.initial_justify_items();
            return;
        }
        if id == P::Color && !inherit {
            let color = crate::color::named_color_ctx("canvastext", self.dark_mode).unwrap_or(src.inherited.color);
            self.set_foreground(color, None, false);
            return;
        }
        if id == P::BoxShadow {
            let css = src.color_css(id).map(str::to_owned);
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
        // CSS Values 4 §6.1.1: font-relative units in the font-* properties resolve
        // against the parent's font (`font-size` itself reads the parent directly).
        if matches!(id, P::FontWeight | P::FontStyle | P::FontWidth | P::FontSizeAdjust | P::FontPalette
            | P::FontFeatureSettings | P::FontVariationSettings | P::FontVariantAlternates)
        {
            let parent = &self.parent.inherited;
            let (size, line_height) = (parent.font_size, Some(parent.line_height_px(parent.font_size * 1.2)));
            if self.ctx.font_size != size || self.ctx.line_height != line_height {
                let own = (self.ctx.font_size, self.ctx.line_height);
                (self.ctx.font_size, self.ctx.line_height) = (size, line_height);
                let accepted = self.apply_checked(id, v);
                (self.ctx.font_size, self.ctx.line_height) = own;
                return accepted;
            }
        }
        if let Some(kw) = comp_ident(v).and_then(crate::prepared_fast::CssWideKeyword::from_word) {
            return Prepared::apply_css_wide(self, id, kw);
        }
        if crate::anchor_fn::contains_anchor_fn(v) {
            return self.apply_anchor_fns(id, v);
        }
        let ctx = self.ctx;
        let current = self.inherited.color;
        match id {
            P::Color | P::FontFamily | P::FontSize | P::FontWeight | P::FontStyle
            | P::LineHeight | P::TextAlign | P::TextTransform | P::TextIndent | P::OverflowWrap
            | P::WordBreak | P::Visibility | P::Cursor | P::PointerEvents | P::ListStyleType
            | P::Direction => return self.apply_text(id, v),
            P::Display => {
                let (d, css, name) = if let Some((d, css)) = crate::layout_props::parse_display_ext(v) {
                    (d, css, None)
                } else if let Some((d, name)) = crate::layout_props::custom_display(v) {
                    (d, None, Some(name.into()))
                } else { return false };
                self.bx.set_display(d, ident_in(v, &["-webkit-box", "-webkit-inline-box"]), css, name);
            }
            P::Position => {
                let Some(p) = kw(v, POSITION) else { return false };
                self.bx.position = p;
            }
            P::Float => {
                let Some((f, logical)) = side_keyword(v, self.inherited.direction, FLOAT, Float::Left, Float::Right) else { return false };
                self.bx.set_float(f, logical);
            }
            P::Clear => {
                let Some((c, logical)) = side_keyword(v, self.inherited.direction, CLEAR, Clear::Left, Clear::Right) else { return false };
                self.bx.set_clear(c, logical);
            }
            P::BoxSizing => {
                let Some(b) = kw(v, BOX_SIZING) else { return false };
                self.bx.limits_mut().box_sizing = b;
            }
            P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight | P::FlexBasis => {
                if matches!(v.first(), Some(Token::Function(f)) if f.eq_ignore_ascii_case("calc-size")) {
                    return self.bx.set_calc_size(id, v, &ctx);
                }
                let Some(size) = parse_size(id, v, &ctx) else { return false };
                return self.bx.set_size(id, non_negative_size(size), None);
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
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth | P::OutlineWidth => {
                let w = kw(v, BORDER_WIDTH).or_else(|| ident_in(v, &["hairline"]).then(|| 1.0 / self.dpi))
                    .or_else(|| single(v).and_then(|c| parse_length(c, &ctx)));
                let Some(w) = w else { return false };
                let width = self.snap_line_width(w.max(0.0));
                if id == P::OutlineWidth {
                    self.outline_width = width;
                } else {
                    self.border_width[id as usize - P::BorderTopWidth as usize] = width;
                }
            }
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle | P::OutlineStyle => {
                let Some(line) = crate::prepared_fast::line_style(v, id == P::OutlineStyle) else { return false };
                self.apply_line_style(id, line);
            }
            P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor | P::BorderLeftColor
            | P::OutlineColor | P::TextDecorationColor | P::BackgroundColor => {
                if (id != P::BackgroundColor && ident_in(v, &["currentcolor"]))
                    || (id == P::OutlineColor && ident_in(v, &["auto"]))
                {
                    self.set_box_color(id, None, None, Some(v));
                } else {
                    let Some(pc) = self.parse_color_origin(v, false) else { return false };
                    let css = (!pc.is_legacy).then(|| pc.serialize_computed());
                    let deferred = crate::color_rcs::contains_currentcolor(v).then_some(v);
                    self.set_box_color(id, Some(pc.rgba()), css, deferred);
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
                self.bx.set_corner_radius(i, [rx, ry]);
            }
            P::Top | P::Right | P::Bottom | P::Left => {
                let i = id as usize - P::Top as usize;
                let o = if ident_in(v, &["auto"]) {
                    Some(LengthOrAuto::Auto)
                } else {
                    parse_lp(v, &ctx).map(LengthOrAuto::Length)
                };
                let Some(o) = o else { return false };
                *self.bx.pos_mut().inset.side_mut(i) = o;
            }
            P::ZIndex => {
                if ident_in(v, &["auto"]) {
                    self.bx.pos_mut().z_index = None;
                } else if let Some(n) = single(v).and_then(|c| crate::calc::parse_integer(c, &ctx)) {
                    self.bx.pos_mut().z_index = Some(n);
                } else {
                    return false;
                }
            }
            P::Opacity => {
                let Some(o) = single(v).and_then(|c| crate::calc::parse_number_or_percentage(c, &ctx)) else { return false };
                self.bx.fx_mut().opacity = if o.is_nan() { 0.0 } else { o.clamp(0.0, 1.0) };
            }
            P::OverflowX | P::OverflowY => {
                let Some(o) = kw(v, OVERFLOW) else { return false };
                if id == P::OverflowX {
                    self.bx.overflow_x = o;
                } else {
                    self.bx.overflow_y = o;
                }
            }
            P::BackgroundImage => {
                let cc = ColorCtx { current, dark_mode: self.dark_mode };
                let Some((i, blends)) = crate::bg_parse::parse_background_layers(v, &ctx, cc) else { return false };
                self.bx.paint_mut().background_images = i;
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
                self.bx.paint_mut().background_sizes = l.into();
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
                self.bx.paint_mut().background_repeats = l.into();
            }
            P::BackgroundOrigin => {
                let Some(l) = parse_background_boxes(v) else { return false };
                self.bx.paint_mut().background_origins = l.into();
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
                    pair if keyword_pair(pair, "border-area", "text") => {
                        Some((BackgroundClip::BorderBox, "border-area text"))
                    }
                    _ => None,
                }) else { return false };
                self.bx.paint_mut().background_clips = pairs.iter().map(|(c, _)| *c).collect::<Vec<_>>().into();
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
                    pair if keyword_pair(pair, "contain", "scale-down") => (ObjectFit::ScaleDown, Some("scale-down")),
                    pair if keyword_pair(pair, "cover", "scale-down") => (ObjectFit::Cover, Some("cover scale-down")),
                    _ => return false,
                };
                self.bx.misc_mut().object_fit = f;
                if ext.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.object_fit_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).object_fit_css = ext;
                }
            }
            P::ObjectPosition => {
                let flow = (self.inherited.writing_mode(), self.inherited.direction);
                let Some(p) = crate::bg_parse::parse_position_dir(&split_components(v), &ctx, false, flow) else { return false };
                self.bx.misc_mut().object_position = ObjectPosition { x: p.x, y: p.y };
            }
            P::TextOverflow => {
                let Some((kind, string, pair)) = crate::text_props::text_overflow(v, Some(&ctx)) else { return false };
                self.bx.misc_mut().text_overflow = kind;
                if string.is_some() || pair.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.text_overflow_str = string;
                    ext.set_extra(id, pair);
                }
            }
            P::Isolation => {
                let Some(i) = kw(v, &[("auto", Isolation::Auto), ("isolate", Isolation::Isolate)]) else { return false };
                self.bx.fx_mut().isolation = i;
            }
            P::OutlineOffset => {
                if ident_in(v, &["inset"]) {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(id, Some("inset".into()));
                } else {
                    let Some(o) = single(v).and_then(|c| parse_length(c, &ctx)) else { return false };
                    self.bx.paint_mut().outline_offset = self.snap_line_width(o);
                    if let Some(ext) = self.bx.ext.as_mut() { ext.set_extra(id, None); }
                    if self.dpi != 1.0 {
                        self.bx.ext.get_or_insert_with(Default::default).outline_offset_dpi = Some(self.dpi);
                    }
                }
            }
            P::BoxShadow => {
                let Some(s) = parse_box_shadow(v, &ctx, ColorCtx { current, dark_mode: self.dark_mode }) else { return false };
                let mut modern = false;
                let colors: Vec<_> = crate::values::comma_items(v).zip(&s).map(|(layer, shadow)| {
                    let parsed = components(layer).find_map(|c| self.parse_color_origin(c, false))
                        .or_else(|| self.parse_color_origin(&[Token::Ident("currentcolor".into())], false))
                        .unwrap_or_else(|| crate::color_rcs::ParsedColor::from_legacy_rgba(shadow.color));
                    modern |= !parsed.is_legacy;
                    parsed
                }).collect();
                if modern || self.bx.ext.is_some() {
                    let css = modern.then(|| colors.iter().map(|c| c.serialize_computed()).collect::<Vec<_>>().join(", "));
                    self.bx.ext.get_or_insert_with(Default::default).set_computed_color(id, css);
                }
                self.reset_shadow_components(None);
                self.bx.paint_mut().box_shadow = s;
            }
            P::FlexDirection => {
                let Some(d) = kw(v, FLEX_DIRECTION) else { return false };
                self.bx.flex_direction = d;
            }
            P::FlexWrap => {
                let Some((w, ext)) = crate::extra_props::parse_flex_wrap(&split_components(v)) else { return false };
                self.bx.flex_wrap = w;
                self.bx.set_extra(P::FlexWrap, ext.map(str::to_owned));
            }
            P::JustifyContent | P::AlignItems | P::AlignSelf | P::AlignContent => {
                return self.apply_alignment(id, v);
            }
            P::FlexGrow | P::FlexShrink => {
                let Some(n) = single(v).and_then(|c| parse_number(c, &ctx)) else { return false };
                self.bx.set_flex_factor(id, n);
            }
            P::Order => {
                let Some(n) = single(v).and_then(|c| crate::calc::parse_integer(c, &ctx)) else { return false };
                self.bx.pos_mut().order = n;
            }
            P::RowGap | P::ColumnGap => {
                let normal = ident_in(v, &["normal"]);
                let g = if normal {
                    Some(LengthPercentage::ZERO)
                } else {
                    parse_lp(v, &ctx).map(non_negative)
                };
                let Some(g) = g else { return false };
                self.bx.set_gap(id, g, normal);
            }
            P::VerticalAlign | P::TextDecorationLine => return self.apply_text(id, v),
            P::BorderCollapse | P::BorderSpacingH | P::BorderSpacingV | P::TableLayout
            | P::GridTemplateColumns | P::GridTemplateRows | P::GridAutoColumns | P::GridAutoRows
            | P::GridAutoFlow | P::GridColumnStart | P::GridColumnEnd | P::GridRowStart | P::GridRowEnd
            | P::JustifyItems | P::JustifySelf | P::AspectRatio | P::GridTemplateAreas | P::AccentColor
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
                let cc = ColorCtx { current, dark_mode: self.dark_mode };
                let temporary;
                let arena = match self.markers { Some(a) => a, None => { temporary = Default::default(); &temporary } };
                let Some(value) = crate::counters::parse_content(v, arena, Some((&ctx, cc))) else { return false };
                value.apply(&mut self.bx);
            }
            P::ClipPath | P::Filter | P::BackdropFilter | P::MixBlendMode => return self.apply_effects(id, v),
            P::MaskImage | P::MaskMode | P::MaskSize | P::MaskPosition | P::MaskRepeat | P::MaskOrigin | P::MaskClip
            | P::MaskComposite => return self.apply_mask(id, v),
            P::ContainerType | P::ContainerName => return self.apply_container(id, v),
            P::CounterReset | P::CounterIncrement | P::CounterSet | P::Quotes => return self.apply_counters(id, v),
            P::Clip => {
                let Some(clip) = crate::effects::parse_clip(v, &self.ctx) else { return false };
                self.bx.fx_mut().clip = clip;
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

    /// Resolves the used border widths and the `currentcolor` of borders and outline.
    /// The paint group is written only when a value changes; an element whose borders
    /// and outline are all initial shares the initial group of its text colour.
    fn resolve_border_paint(&mut self) {
        let color = self.inherited.color;
        let paint = &*self.bx.paint;
        let computed = EdgeSizes::from_sides(self.border_width);
        let mut widths = self.border_width;
        let (mut colors, mut current) = (paint.border_color, 0u8);
        for (i, width) in widths.iter_mut().enumerate() {
            if matches!(paint.border_style[i], BorderStyle::None | BorderStyle::Hidden) { *width = 0.0; }
            current |= u8::from(self.border_color[i].is_none()) << i;
            colors[i] = self.border_color[i].unwrap_or(color);
        }
        self.bx.border_width = EdgeSizes::from_sides(widths);
        let outline_width = if paint.outline_style != BorderStyle::None { self.outline_width } else { 0.0 };
        let outline_color = self.outline_color.unwrap_or(color);
        let outline_current = self.outline_color.is_none();
        if paint.border_color_current == current && paint.border_width_computed == computed && paint.border_color == colors
            && paint.outline_width_computed == self.outline_width && paint.outline_width == outline_width
            && paint.outline_color == outline_color && paint.outline_color_current == outline_current
        {
            return;
        }
        if PaintGroup::is_initial(&self.bx.paint) && current == 0b1111 && self.outline_color.is_none()
            && computed == paint.border_width_computed && self.outline_width == paint.outline_width_computed
            && outline_width == paint.outline_width
        {
            self.bx.paint = PaintGroup::initial_for_color(color);
            return;
        }
        let paint = self.bx.paint_mut();
        (paint.border_color_current, paint.border_width_computed, paint.border_color) = (current, computed, colors);
        (paint.outline_width_computed, paint.outline_width, paint.outline_color) = (self.outline_width, outline_width, outline_color);
        paint.outline_color_current = outline_current;
    }

    pub(crate) fn finish(self, custom_properties: Arc<CustomProperties>, is_root: bool) -> ComputedStyle {
        self.finish_element(custom_properties, is_root, false)
    }

    /// `is_root` takes the root font size; `is_doc_root` (the document
    /// element, not a pseudo) is blockified, as are floats, absolutely
    /// positioned boxes and flex and grid items (Display 3 §2.7).
    pub(crate) fn finish_element(self, custom_properties: Arc<CustomProperties>, is_root: bool, is_doc_root: bool) -> ComputedStyle {
        self.finish_element_reads(custom_properties, is_root, is_doc_root).0
    }

    /// `finish_element`, with whether a non-inherited value came from the parent (`reads_parent_box`).
    pub(crate) fn finish_element_reads(mut self, custom_properties: Arc<CustomProperties>, is_root: bool, is_doc_root: bool)
        -> (ComputedStyle, bool) {
        self.resolve_line_clamp();
        let offset = self.inherited.underline_offset().map(|lp| lp.resolve(self.inherited.font_size));
        if self.bx.paint.text_underline_offset != offset {
            self.bx.paint_mut().text_underline_offset = offset;
        }
        if self.shadow_components { self.finish_shadow_components(); }
        let out_of_flow = matches!(self.bx.position, Position::Absolute | Position::Fixed);
        if is_doc_root && self.bx.display == Display::Contents {
            self.bx.display = Display::Block;
            if let Some(ext) = self.bx.ext.as_mut() { ext.display_css = None; }
        } else if is_doc_root || self.parent.box_style.blockify_children || out_of_flow || self.bx.float != Float::None {
            let inline = self.bx.display.is_inline_level();
            if (out_of_flow || self.bx.float != Float::None) && self.bx.pos.orig_display_inline != inline {
                self.bx.pos_mut().orig_display_inline = inline;
            }
            self.bx.display = self.bx.display.blockify();
            if let Some(ext) = self.bx.ext.as_mut() {
                if ext.layout_name.is_some() { self.bx.display = Display::FlowRoot; }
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
        let inlinify = self.parent.box_style.ext.as_ref().is_some_and(|e| e.inlinify_children)
            && !out_of_flow && self.bx.float == Float::None && !is_doc_root;
        if inlinify {
            // CSS Display §2.7. A flow block becomes an independent inline formatting root.
            let css = self.bx.ext.as_ref().and_then(|e| e.display_css);
            let (display, keyword) = match (self.bx.display, css) {
                (_, Some("block ruby" | "run-in ruby")) => (Display::Inline, Some("ruby")),
                (_, Some("block math" | "run-in math")) => (Display::Inline, Some("math")),
                (Display::Block | Display::FlowRoot, _) => (Display::InlineBlock, None),
                (Display::ListItem, Some("inline list-item")) => (Display::Inline, css),
                (Display::ListItem, _) => (Display::InlineBlock, Some("inline flow-root list-item")),
                (Display::Flex, Some("-webkit-box")) => (Display::InlineFlex, Some("-webkit-inline-box")),
                (Display::Flex, _) => (Display::InlineFlex, None),
                (Display::Grid, Some("grid-lanes" | "run-in grid-lanes")) => (Display::InlineGrid, Some("inline grid-lanes")),
                (Display::Grid, _) => (Display::InlineGrid, None),
                (Display::Table, _) => (Display::InlineTable, None),
                other => other,
            };
            self.bx.display = display;
            if keyword != css {
                self.bx.ext.get_or_insert_with(Default::default).display_css = keyword;
            }
        }
        // Writing Modes 4 §3.2: an inline box whose writing mode differs from its parent's
        // cannot share the parent's lines; it is an inline-block.
        if self.bx.display == Display::Inline && !is_doc_root
            && self.inherited.writing_mode() != self.parent.inherited.writing_mode()
            && self.bx.ext.as_ref().and_then(|e| e.display_css).is_none()
        {
            self.bx.display = Display::InlineBlock;
        }
        if (inlinify && matches!(self.bx.display, Display::Inline | Display::Contents))
            || matches!(self.bx.ext.as_ref().and_then(|e| e.display_css),
                Some("ruby" | "block ruby" | "run-in ruby" | "ruby-base" | "ruby-text" | "ruby-base-container" | "ruby-text-container"))
        {
            self.bx.ext.get_or_insert_with(Default::default).inlinify_children = true;
        }
        crate::grid_shorthand::finish_subgrid(&mut self.bx, self.parent, &self.inherited, out_of_flow);
        if out_of_flow {
            // CSS 2.1 §9.7: an absolutely positioned box does not float.
            self.bx.float = Float::None;
            if let Some(ext) = self.bx.ext.as_mut() { ext.float_logical = None; }
        }
        if self.bx.misc.legacy_box && self.bx.ext.as_ref().and_then(|e| e.extra(PropId::FlexWrap)).is_some() {
            self.bx.flex_wrap = FlexWrap::NoWrap;
        }
        if self.bx.misc.legacy_box && self.bx.misc.box_orient_vertical && (self.bx.misc.std_line_clamp.is_some()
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
            _ => self.bx.ext.as_ref().is_some_and(|e| e.layout_name.is_some()),
        };
        self.resolve_border_paint();
        // Keep the keyword for CSSOM and inheritance. Its length depends on
        // this box's final outline width, regardless of declaration order.
        if self.bx.ext.as_ref().and_then(|e| e.extra(PropId::OutlineOffset)).is_some() {
            self.bx.paint_mut().outline_offset = -self.bx.paint.outline_width;
        }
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
        if out_of_flow {
            self.attach_position_tries(&custom_properties);
        }
        self.finish_anchor(out_of_flow);
        let zoom = self.bx.zoom();
        if zoom != 1.0 {
            let effective = self.parent.inherited.effective_zoom() * zoom;
            let i = Arc::make_mut(&mut self.inherited);
            Arc::make_mut(i.ext.get_or_insert_with(Default::default)).effective_zoom = Some(effective);
        }
        (ComputedStyle { inherited: self.inherited, box_style: self.bx, custom_properties }, self.reads_parent_box)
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

#[cfg(test)]
#[test]
fn font_properties_resolve_relative_units_against_the_parent() {
    let engine = StyleEngine::new();
    let style = |css: &str, parent: Option<&ComputedStyle>| engine.compute_style(crate::ua::tests::El("div"),
        parent, &crate::parse_inline_style(css), Default::default());
    let parent = style("font-size:10px", None);
    let child = style("font-size:100px;font-size-adjust:calc(1em / 1px);width:1em", Some(&parent));
    assert_eq!(crate::ua::tests::read(&child, "font-size-adjust"), "10");
    assert_eq!(crate::ua::tests::read(&child, "width"), "100px");
}
