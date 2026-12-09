#![forbid(unsafe_code)]
//! Declaration preparation, shorthand expansion, and computed-value parsing.

use crate::parser::Declaration;
use crate::style::*;
use crate::tokenizer::{block_end, Token};
use crate::values::*;
use makepad_web_types::{Color, EdgeSizes};
use std::sync::{Arc, OnceLock};

pub(crate) use crate::bg_parse::{
    expand_background, parse_background_boxes, parse_background_axis, parse_background_repeats,
    parse_background_sizes, parse_box_shadow,
};

pub(crate) use crate::shorthand_box::{expand, expand_border_logical};

pub(crate) type Longhand = (PropId, Vec<Token>);

pub(crate) fn ident_tok(s: &str) -> Vec<Token> {
    vec![Token::Ident(s.to_string())]
}

pub(crate) fn is_css_wide_tokens(v: &[Token]) -> bool {
    comp_ident(v).is_some_and(|w| {
        ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k))
    })
}

pub(crate) fn ident_in(c: &[Token], words: &[&str]) -> bool {
    comp_ident(c).is_some_and(|w| words.iter().any(|k| w.eq_ignore_ascii_case(k)))
}

pub(crate) use crate::counters::list_style_type;

/// The value when it is exactly one component.
pub(crate) fn single(v: &[Token]) -> Option<&[Token]> {
    match v {
        [] => None,
        [first, ..] if first.is_open() => (block_end(v, 0) + 1 >= v.len()).then_some(v),
        [_] => Some(v),
        _ => None,
    }
}

pub(crate) fn kw<T: Copy>(v: &[Token], table: &[(&str, T)]) -> Option<T> {
    let word = comp_ident(v)?;
    table.iter().find(|(n, _)| word.eq_ignore_ascii_case(n)).map(|(_, t)| *t)
}

pub(crate) fn parse_lp(v: &[Token], ctx: &LengthCtx) -> Option<LengthPercentage> {
    parse_length_percentage(single(v)?, ctx)
}

/// A sizing value of `id` (Sizing 3 §3.1): `auto` (`none` for `max-*`),
/// a length, or an intrinsic keyword (`content` only for `flex-basis`).
pub(crate) fn parse_size(id: PropId, v: &[Token], ctx: &LengthCtx) -> Option<LengthOrAuto> {
    let c = single(v)?;
    let max = matches!(id, PropId::MaxWidth | PropId::MaxHeight);
    let word = comp_ident(c).map(str::to_ascii_lowercase);
    match word.as_deref() {
        Some("auto") if !max => return Some(LengthOrAuto::Auto),
        Some("none") if max => return Some(LengthOrAuto::Auto),
        Some("stretch" | "-webkit-fill-available") => return Some(LengthOrAuto::Stretch(None)),
        Some("min-content") => return Some(LengthOrAuto::MinContent),
        Some("max-content") => return Some(LengthOrAuto::MaxContent),
        Some("fit-content") => return Some(LengthOrAuto::FitContent(None)),
        Some("content") if id == PropId::FlexBasis => return Some(LengthOrAuto::Content),
        Some(_) => return None,
        None => {}
    }
    if let Some((_, args)) = comp_function(c).filter(|(n, _)| n.eq_ignore_ascii_case("stretch")) {
        return parse_lp(trim(args), ctx).filter(|l| !matches!(l, LengthPercentage::Px(n) | LengthPercentage::Percent(n) if *n < 0.0)).map(|l| LengthOrAuto::Stretch(Some(l)));
    }
    if let Some((name, args)) = comp_function(c).filter(|(n, _)| n.eq_ignore_ascii_case("fit-content")) {
        let limit = parse_lp(trim(args), ctx).filter(|l| !matches!(l, LengthPercentage::Px(n) | LengthPercentage::Percent(n) if *n < 0.0));
        return limit.filter(|_| !name.is_empty()).map(|l| LengthOrAuto::FitContent(Some(l)));
    }
    parse_length_percentage(c, ctx).map(LengthOrAuto::Length)
}

pub(crate) fn parse_font_family(v: &[Token]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for part in split_commas(v) {
        let part = trim(part);
        if let [Token::String(name)] = part {
            out.push(name.clone());
            continue;
        }
        let mut name = String::new();
        for token in part.iter().filter(|t| **t != Token::Whitespace) {
            let word = crate::effects::custom_ident(std::slice::from_ref(token), &[])?;
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(word);
        }
        if name.is_empty() {
            return None;
        }
        out.push(name);
    }
    Some(out)
}

fn edge(e: &EdgeSizes, i: usize) -> f32 {
    match i {
        0 => e.top,
        1 => e.right,
        2 => e.bottom,
        _ => e.left,
    }
}

pub(crate) fn edge_mut(e: &mut EdgeSizes, i: usize) -> &mut f32 {
    match i {
        0 => &mut e.top,
        1 => &mut e.right,
        2 => &mut e.bottom,
        _ => &mut e.left,
    }
}

macro_rules! set_inh {
    ($self:ident, $field:ident, $value:expr) => {{
        let value = $value;
        if $self.inherited.$field != value {
            Arc::make_mut(&mut $self.inherited).$field = value;
        }
    }};
}

pub(crate) use set_inh;

/// Applies longhand declarations, in cascade order, onto one element's style.
pub(crate) struct Builder<'a> {
    pub(crate) inherited: Arc<InheritedStyle>,
    pub(crate) bx: BoxStyle,
    pub(crate) parent: &'a ComputedStyle,
    pub(crate) initial: &'a ComputedStyle,
    pub(crate) ctx: LengthCtx,
    /// Specified border widths; `finish` zeroes the sides without a style.
    pub(crate) border_width: [f32; 4],
    /// `None` is `currentcolor`.
    pub(crate) border_color: [Option<Color>; 4],
    /// Specified outline width; `finish` zeroes it without an outline style.
    pub(crate) outline_width: f32,
    /// `None` is `currentcolor`.
    pub(crate) outline_color: Option<Color>,
    /// The used colour scheme, for `light-dark()`: `color-scheme` against the user's preference.
    pub(crate) dark_mode: bool,
    pub(crate) prefers_dark: bool,
}

impl<'a> Builder<'a> {
    /// Scratch style for validating declarations before an element's style is computed.
    /// Uses a thread-local `Arc<InheritedStyle>` to avoid cross-core `Arc` contention during `var()` validation.
    pub(crate) fn for_validation() -> Builder<'static> {
        static BASE: OnceLock<ComputedStyle> = OnceLock::new();
        thread_local! { static LOCAL_INH: Arc<InheritedStyle> = Arc::new(InheritedStyle::default()); }
        let base = BASE.get_or_init(ComputedStyle::default);
        Builder::with_inherited(LOCAL_INH.with(Arc::clone), base, base, ViewportCtx::default())
    }

    pub(crate) fn new(parent: &'a ComputedStyle, initial: &'a ComputedStyle, vp: ViewportCtx) -> Self {
        Self::with_inherited(parent.inherited.clone(), parent, initial, vp)
    }

    fn with_inherited(inherited: Arc<InheritedStyle>, parent: &'a ComputedStyle, initial: &'a ComputedStyle, vp: ViewportCtx) -> Self {
        Self {
            inherited,
            bx: BoxStyle::default(),
            parent,
            initial,
            ctx: LengthCtx {
                font_size: parent.inherited.font_size,
                root_font_size: parent.inherited.root_font_size,
                viewport_width: vp.width,
                viewport_height: vp.height,
                line_height: Some(parent.inherited.line_height_px(parent.inherited.font_size * 1.2)),
            },
            border_width: [3.0; 4],
            border_color: [None; 4],
            outline_width: 3.0,
            outline_color: None,
            dark_mode: parent.inherited.color_scheme.is_dark(vp.dark_mode),
            prefers_dark: vp.dark_mode,
        }
    }

    pub(crate) fn from_base(base: &ComputedStyle,parent: &'a ComputedStyle,initial: &'a ComputedStyle,vp: ViewportCtx) -> Self {
        let mut b = Self::new(parent,initial,vp);
        b.bx = base.box_style.clone();
        b.inherited = base.inherited.clone();
        b.ctx.font_size = base.inherited.font_size;
        b.ctx.root_font_size = base.inherited.root_font_size;
        b.ctx.line_height = Some(base.inherited.line_height_px(base.inherited.font_size * 1.2));
        let w = b.bx.border_width_computed;
        b.border_width = [w.top,w.right,w.bottom,w.left];
        b.border_color = std::array::from_fn(|i| (b.bx.border_color_current & (1 << i) == 0).then_some(b.bx.border_color[i]));
        b.outline_width = b.bx.outline_width_computed;
        b.outline_color = Some(b.bx.outline_color);
        b.dark_mode = b.inherited.color_scheme.is_dark(b.prefers_dark);
        b
    }

    /// One colour component, with `currentcolor` and the element's used colour scheme.
    pub(crate) fn color(&self, c: &[Token], current: Color) -> Option<Color> {
        crate::values::parse_color_ctx(c, crate::values::ColorCtx { current, dark_mode: self.dark_mode })
    }

    pub(crate) fn parse_font_size(&self, v: &[Token]) -> Option<f32> {
        let parent = self.parent.inherited.font_size;
        let absolute = kw(
            v,
            &[
                ("xx-small", 9.0),
                ("x-small", 10.0),
                ("small", 13.0),
                ("medium", 16.0),
                ("large", 18.0),
                ("x-large", 24.0),
                ("xx-large", 32.0),
                ("xxx-large", 48.0),
            ],
        );
        if absolute.is_some() {
            return absolute;
        }
        if let Some(factor) = kw(v, &[("smaller", 1.0 / 1.2), ("larger", 1.2)]) {
            return Some(parent * factor);
        }
        let px = parse_lp(v, &self.ctx)?.resolve(parent);
        (px >= 0.0).then_some(px)
    }

    pub(crate) fn parse_font_weight(&self, v: &[Token]) -> Option<f32> {
        let parent = self.parent.inherited.computed_font_weight();
        if let Some(w) = kw(v, &[("normal", 400.0), ("bold", 700.0)]) {
            return Some(w);
        }
        if ident_in(v, &["bolder"]) {
            return Some(if parent < 350. { 400. } else if parent < 550. { 700. } else { 900. });
        }
        if ident_in(v, &["lighter"]) {
            return Some(if parent < 550. { 100. } else if parent < 750. { 400. } else { 700. });
        }
        let n = parse_number(single(v)?, &self.ctx)?;
        (1.0..=1000.0).contains(&n).then_some(n)
    }

    /// Copies one property from `src`: the parent (`inherit`) or the initial style.
    pub(crate) fn copy_from(&mut self, id: PropId, src: &ComputedStyle, inherit: bool) {
        use PropId as P;
        let (si, sb) = (&src.inherited, &src.box_style);
        if matches!(id, P::Width | P::Height | P::MinWidth | P::MinHeight | P::MaxWidth | P::MaxHeight
            | P::FlexBasis | P::TextOverflow | P::Transform) {
            let css = sb.ext.as_ref().and_then(|e| e.extra(id));
            if css.is_some() || self.bx.ext.is_some() {
                self.bx.ext.get_or_insert_with(Default::default).set_extra(id, css.map(str::to_owned));
            }
        }
        match id {
            P::Color => {
                self.bx.inherits_color = inherit;
                set_inh!(self, color, si.color);
                let css = si.ext.as_ref().and_then(|e| e.color_css.clone());
                if css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.color_css.is_some()) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.color_css = css;
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
            }
            P::FontFamily => set_inh!(self, font_family, si.font_family.clone()),
            P::FontSize => { self.bx.inherits_font_size = inherit; set_inh!(self, font_size, si.font_size); }
            P::FontWeight => Arc::make_mut(&mut self.inherited).set_computed_font_weight(si.computed_font_weight()),
            P::FontStyle => { set_inh!(self, font_italic, si.font_italic); self.copy_inh_extra(P::FontStyle, si); }
            P::LineHeight => set_inh!(self, line_height, si.line_height),
            P::TextAlign => {
                set_inh!(self, text_align, si.text_align);
                self.copy_inh_ext(si, |e| e.text_align_css, |e, v| e.text_align_css = v);
            }
            P::TextTransform => {
                set_inh!(self, text_transform, si.text_transform);
                self.copy_inh_ext(si, |e| e.text_transform_css.clone(), |e, v| e.text_transform_css = v);
            }
            P::TextIndent => {
                set_inh!(self, text_indent, si.text_indent.clone());
                let f = si.ext.as_ref().map_or(0, |e| e.text_indent_flags);
                if f != 0 || self.inherited.ext.as_ref().is_some_and(|e| e.text_indent_flags != 0) {
                    let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                    e.text_indent_flags = f;
                    set_inh!(self, ext, Some(Arc::new(e)));
                }
            }
            P::OverflowWrap => set_inh!(self, overflow_wrap, si.overflow_wrap),
            P::WordBreak => {
                set_inh!(self, word_break, si.word_break);
                self.copy_inh_ext(si, |e| e.word_break_css, |e, v| e.word_break_css = v);
            }
            P::Visibility => set_inh!(self, visibility, si.visibility),
            P::Cursor => { set_inh!(self, cursor, si.cursor); self.copy_inh_extra(P::Cursor, si); }
            P::PointerEvents => set_inh!(self, pointer_events, si.pointer_events),
            P::ListStyleType => set_inh!(self, list_style_type, si.list_style_type),
            P::BorderCollapse => set_inh!(self, border_collapse, si.border_collapse),
            P::BorderSpacingH => set_inh!(self, border_spacing_h, si.border_spacing_h),
            P::BorderSpacingV => set_inh!(self, border_spacing_v, si.border_spacing_v),
            P::Direction => set_inh!(self, direction, si.direction),
            P::Display => {
                (self.bx.display, self.bx.legacy_box) = (sb.display, sb.legacy_box);
                let css = sb.ext.as_ref().and_then(|e| e.display_css);
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.display_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).display_css = css;
                }
            }
            P::Position => self.bx.position = sb.position,
            P::Float => {
                self.bx.float = sb.float;
                let css = sb.ext.as_ref().and_then(|e| e.float_logical);
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.float_logical.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).float_logical = css;
                }
            }
            P::Clear => {
                self.bx.clear = sb.clear;
                let css = sb.ext.as_ref().and_then(|e| e.clear_logical);
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.clear_logical.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).clear_logical = css;
                }
            }
            P::BoxSizing => self.bx.box_sizing = sb.box_sizing,
            P::Width => self.bx.width = sb.width.clone(),
            P::Height => self.bx.height = sb.height.clone(),
            P::MinWidth => self.bx.min_width = sb.min_width.clone(),
            P::MinHeight => self.bx.min_height = sb.min_height.clone(),
            P::MaxWidth => self.bx.max_width = sb.max_width.clone(),
            P::MaxHeight => self.bx.max_height = sb.max_height.clone(),
            P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => {
                let i = id as usize - P::MarginTop as usize;
                *self.bx.margin.side_mut(i) = sb.margin.side(i).clone();
            }
            P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
                let i = id as usize - P::PaddingTop as usize;
                *self.bx.padding.side_mut(i) = sb.padding.side(i).clone();
            }
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth => {
                let i = id as usize - P::BorderTopWidth as usize;
                self.border_width[i] = if inherit { edge(&sb.border_width_computed, i) } else { 3.0 };
            }
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
                let i = id as usize - P::BorderTopStyle as usize;
                self.bx.border_style[i] = sb.border_style[i];
            }
            P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor | P::BorderLeftColor => {
                let i = id as usize - P::BorderTopColor as usize;
                if inherit {
                    if let Some(toks) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned() {
                        let _ = self.apply_checked(id, &toks);
                        return;
                    }
                    self.border_color[i] = (sb.border_color_current & (1 << i) == 0).then_some(sb.border_color[i]);
                    let css = sb.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned);
                    if css.is_some() || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.set_computed_color(id, css);
                        ext.set_deferred_color(id, None);
                    }
                } else {
                    self.border_color[i] = None;
                    if let Some(ext) = self.bx.ext.as_mut() {
                        ext.set_computed_color(id, None);
                        ext.set_deferred_color(id, None);
                    }
                }
            }
            P::BorderTopLeftRadius
            | P::BorderTopRightRadius
            | P::BorderBottomRightRadius
            | P::BorderBottomLeftRadius => {
                let i = id as usize - P::BorderTopLeftRadius as usize;
                self.bx.border_radius[i] = sb.border_radius[i].clone();
                if let Some(sv) = sb.ext.as_ref().and_then(|e| e.border_radius_v.as_ref()) {
                    let existing = self.bx.border_radius.clone();
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.border_radius_v.get_or_insert(existing)[i] = sv[i].clone();
                } else if let Some(ext) = self.bx.ext.as_mut() {
                    if let Some(vr) = ext.border_radius_v.as_mut() {
                        vr[i] = sb.border_radius[i].clone();
                    }
                }
            }
            P::Top | P::Right | P::Bottom | P::Left => {
                let i = id as usize - P::Top as usize;
                *self.bx.inset.side_mut(i) = sb.inset.side(i).clone();
            }
            P::ZIndex => self.bx.z_index = sb.z_index,
            P::Opacity => self.bx.opacity = sb.opacity,
            P::OverflowX => self.bx.overflow_x = sb.overflow_x,
            P::OverflowY => self.bx.overflow_y = sb.overflow_y,
            P::BackgroundColor => {
                if inherit {
                    if let Some(toks) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned() {
                        let _ = self.apply_checked(id, &toks);
                        return;
                    }
                }
                self.bx.background_color = sb.background_color;
                let css = if inherit { sb.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned) } else { None };
                if css.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.set_computed_color(id, css);
                    ext.set_deferred_color(id, None);
                }
            }
            P::BackgroundImage => {
                let deferred = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned();
                if let Some(toks) = deferred.as_ref().filter(|_| inherit) {
                    if self.apply_checked(id, toks) {
                        return;
                    }
                }
                self.bx.background_images = sb.background_images.clone();
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::BackgroundImage)).map(str::to_owned);
                let blends = sb.ext.as_ref().and_then(|e| e.bg_cross_fades.clone());
                if blends.is_some() || css.is_some() || deferred.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.bg_cross_fades = blends;
                    ext.set_extra(id, css);
                    ext.set_deferred_color(id, deferred);
                }
            }
            P::BackgroundSize => self.bx.background_sizes = sb.background_sizes.clone(),
            P::BackgroundPositionX | P::BackgroundPositionY => {
                let is_y = id == P::BackgroundPositionY;
                self.bx.set_bg_position_axis(is_y, sb.bg_position_axis(is_y));
                if let Some(kw) = sb.ext.as_ref().and_then(|e| e.extra(id)) {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(id, Some(kw.to_owned()));
                }
            }
            P::BackgroundRepeat => self.bx.background_repeats = sb.background_repeats.clone(),
            P::BackgroundOrigin => self.bx.background_origins = sb.background_origins.clone(),
            P::ObjectFit => {
                self.bx.object_fit = sb.object_fit;
                let css = sb.ext.as_ref().and_then(|e| e.object_fit_css);
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.object_fit_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).object_fit_css = css;
                }
            }
            P::ObjectPosition => self.bx.object_position = sb.object_position.clone(),
            P::TextOverflow => {
                self.bx.text_overflow = sb.text_overflow;
                let s = sb.ext.as_ref().and_then(|e| e.text_overflow_str.clone());
                if s.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.text_overflow_str.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).text_overflow_str = s;
                }
            }
            P::Isolation => self.bx.isolation = sb.isolation,
            P::OutlineWidth => self.outline_width = if inherit { sb.outline_width_computed } else { 3.0 },
            P::OutlineStyle => (self.bx.outline_style, self.bx.outline_auto) = (sb.outline_style, sb.outline_auto),
            P::OutlineColor => {
                if inherit {
                    if let Some(toks) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned() {
                        let _ = self.apply_checked(id, &toks);
                        return;
                    }
                    self.outline_color = Some(sb.outline_color);
                    let css = sb.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned);
                    if css.is_some() || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.set_computed_color(id, css);
                        ext.set_deferred_color(id, None);
                    }
                } else {
                    self.outline_color = None;
                    if let Some(ext) = self.bx.ext.as_mut() {
                        ext.set_computed_color(id, None);
                        ext.set_deferred_color(id, None);
                    }
                }
            }
            P::OutlineOffset => self.bx.outline_offset = sb.outline_offset,
            P::BoxShadow => self.bx.box_shadow = sb.box_shadow.clone(),
            P::FlexDirection => self.bx.flex_direction = sb.flex_direction,
            P::FlexWrap => {
                self.bx.flex_wrap = sb.flex_wrap;
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::FlexWrap)).map(str::to_owned);
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(P::FlexWrap, css);
                }
            }
            P::JustifyContent | P::AlignItems | P::AlignSelf | P::AlignContent
            | P::JustifyItems | P::JustifySelf => self.copy_alignment(id, sb),
            P::FlexGrow => self.bx.flex_grow = sb.flex_grow,
            P::FlexShrink => self.bx.flex_shrink = sb.flex_shrink,
            P::FlexBasis => self.bx.flex_basis = sb.flex_basis.clone(),
            P::Order => self.bx.order = sb.order,
            P::RowGap => {
                self.bx.row_gap = sb.row_gap.clone();
                self.bx.row_gap_normal = sb.row_gap_normal;
            }
            P::ColumnGap => {
                self.bx.column_gap = sb.column_gap.clone();
                self.bx.column_gap_normal = sb.column_gap_normal;
            }
            P::VerticalAlign => self.bx.vertical_align = sb.vertical_align,
            P::TextDecorationLine => self.bx.text_decoration_line = sb.text_decoration_line,
            P::TextDecorationColor => {
                if inherit {
                    if let Some(toks) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned() {
                        let _ = self.apply_checked(id, &toks);
                        return;
                    }
                }
                self.bx.text_decoration_color = sb.text_decoration_color;
                let css = if inherit { sb.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned) } else { None };
                if css.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.set_computed_color(id, css);
                    ext.set_deferred_color(id, None);
                }
            }
            P::GridTemplateColumns | P::GridTemplateRows => {
                let cols = id == P::GridTemplateColumns;
                let rn = sb.ext.as_ref().and_then(|e| if cols { e.grid_col_repeat_names.clone() } else { e.grid_row_repeat_names.clone() });
                if cols {
                    self.bx.grid_template_columns = sb.grid_template_columns.clone();
                    if rn.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.grid_col_repeat_names.is_some()) {
                        self.bx.ext.get_or_insert_with(Default::default).grid_col_repeat_names = rn;
                    }
                } else {
                    self.bx.grid_template_rows = sb.grid_template_rows.clone();
                    if rn.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.grid_row_repeat_names.is_some()) {
                        self.bx.ext.get_or_insert_with(Default::default).grid_row_repeat_names = rn;
                    }
                }
                crate::grid_shorthand::copy_subgrid(&mut self.bx, sb, usize::from(!cols));
            }
            P::GridAutoColumns => self.bx.grid_auto_columns = sb.grid_auto_columns.clone(),
            P::GridAutoRows => self.bx.grid_auto_rows = sb.grid_auto_rows.clone(),
            P::GridAutoFlow => self.bx.grid_auto_flow = sb.grid_auto_flow,
            P::GridColumnStart => self.bx.grid_column_start = sb.grid_column_start.clone(),
            P::GridColumnEnd => self.bx.grid_column_end = sb.grid_column_end.clone(),
            P::GridRowStart => self.bx.grid_row_start = sb.grid_row_start.clone(),
            P::GridRowEnd => self.bx.grid_row_end = sb.grid_row_end.clone(),
            P::TableLayout => self.bx.table_layout = sb.table_layout,
            P::Transform | P::TransformOrigin | P::Translate | P::Rotate | P::Scale | P::BackfaceVisibility
            | P::WillChange => self.copy_transform_property(id, sb),
            P::TransitionProperty | P::TransitionDuration | P::TransitionTimingFunction | P::TransitionDelay
            | P::AnimationName | P::AnimationDuration | P::AnimationTimingFunction | P::AnimationDelay
            | P::AnimationIterationCount | P::AnimationDirection | P::AnimationFillMode | P::AnimationPlayState => self.copy_anim(id,sb),
            P::Content => self.bx.content = sb.content.clone(),
            P::Quotes => set_inh!(self, quotes, si.quotes.clone()),
            P::Clip => self.bx.clip = sb.clip,
            P::AspectRatio => self.bx.aspect_ratio = sb.aspect_ratio,
            P::BackgroundClip => self.bx.background_clips = sb.background_clips.clone(),
            P::GridTemplateAreas => self.bx.grid_template_areas = sb.grid_template_areas.clone(),
            P::Hyphens => set_inh!(self, hyphens, si.hyphens),
            P::LetterSpacing | P::WordSpacing | P::TabSize | P::TextShadow | P::WebkitLineClamp | P::LineClamp | P::WebkitBoxOrient => self.copy_text_props(id, sb, si),
            P::ColorScheme => {
                set_inh!(self, color_scheme, si.color_scheme);
                self.dark_mode = si.color_scheme.is_dark(self.prefers_dark);
            }
            P::MaskImage | P::MaskMode | P::MaskSize | P::MaskPosition | P::MaskRepeat | P::MaskOrigin | P::MaskClip
            | P::MaskComposite => self.copy_mask(id, sb),
            P::MixBlendMode => self.bx.mix_blend_mode = sb.mix_blend_mode,
            P::Appearance => self.bx.appearance_none = sb.appearance_none,
            P::AccentColor => set_inh!(self, accent_color, si.accent_color),
            P::CaretColor => set_inh!(self, caret_color, si.caret_color),
            P::ClipPath | P::Filter | P::BackdropFilter => self.copy_effects(id, sb, inherit),
            P::ContainerType => self.bx.container_type = sb.container_type,
            P::ContainerName => self.bx.container_names = sb.container_names.clone(),
            P::CounterReset => self.bx.counter_reset = sb.counter_reset.clone(),
            P::CounterIncrement => self.bx.counter_increment = sb.counter_increment.clone(),
            P::CounterSet => self.bx.counter_set = sb.counter_set.clone(),
            P::TextDecorationStyle => self.bx.text_decoration_style = sb.text_decoration_style,
            P::TextDecorationThickness => self.bx.text_decoration_thickness = sb.text_decoration_thickness.clone(),
            P::TextUnderlineOffset => self.bx.text_underline_offset = sb.text_underline_offset,
            id if crate::extra_props::is_extra_prop(id) => self.copy_extra_prop(id, sb, si, inherit),
            _ => {}
        }
    }

    fn copy_inh_extra(&mut self, id: PropId, si: &InheritedStyle) {
        let v = si.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
        if v.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
            let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
            e.set_extra(id, v);
            Arc::make_mut(&mut self.inherited).ext = Some(Arc::new(e));
        }
    }

    fn copy_inh_ext<T>(&mut self, si: &InheritedStyle, get: impl Fn(&crate::style_ext::InheritedExt) -> Option<T>, set: impl Fn(&mut crate::style_ext::InheritedExt, Option<T>)) {
        let v = si.ext.as_deref().and_then(&get);
        if v.is_some() || self.inherited.ext.as_deref().is_some_and(|e| get(e).is_some()) {
            let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
            set(&mut e, v);
            Arc::make_mut(&mut self.inherited).ext = Some(Arc::new(e));
        }
    }
}

/// A declaration as the cascade stores it. 24 bytes: a value that is one canonical token
/// keeps no tokens (`Color`, `CssWide`, `Fast`; see `prepared_fast`), and the rarer
/// custom-property and `var()` declarations live behind one box.
pub(crate) enum Prepared {
    Longhand(PropId, Box<[Token]>),
    /// Literal foreground, background or border colour in light and dark schemes.
    Color(PropId, [Color; 2], crate::prepared_fast::ColorSrc),
    /// `initial`, `inherit`, `unset`, `revert`, `revert-layer` or `revert-rule`.
    CssWide(PropId, crate::prepared_fast::CssWideKeyword),
    /// A keyword, `<n>px`, `<n>%` or number the property reads without context.
    Fast(PropId, crate::prepared_fast::FastValue),
    Logical(crate::logical::LogicalProp, Box<[Token]>),
    Custom(Box<CustomDecl>),
    /// A property whose value holds `var()`: substituted and expanded per element.
    WithVar(Box<VarDecl>),
}

/// A custom property declaration: its canonical tokens and, unregistered, its specified ones.
pub(crate) struct CustomDecl {
    pub(crate) name: String,
    pub(crate) canonical: Arc<Vec<Token>>,
    pub(crate) specified: Option<Arc<Vec<Token>>>,
}

/// A declaration that substitutes `var()`, `env()`, `attr()` or `if()`: property name and value.
pub(crate) struct VarDecl {
    pub(crate) name: String,
    pub(crate) tokens: Box<[Token]>,
}

pub(crate) const BLOCK_HAS_DIR_WM: u8 = 1 << 0;
pub(crate) const BLOCK_HAS_SIBLING_FN: u8 = 1 << 1;
pub(crate) const BLOCK_HAS_CUSTOM_PROP: u8 = 1 << 2;
pub(crate) const BLOCK_HAS_VAR_REF: u8 = 1 << 3;
pub(crate) const BLOCK_MAY_REVERT: u8 = 1 << 4;

pub(crate) fn has_sibling_fn(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(f)
        if f.eq_ignore_ascii_case("sibling-index") || f.eq_ignore_ascii_case("sibling-count")
            || f.eq_ignore_ascii_case("random") || f.eq_ignore_ascii_case("random-item")))
}

impl Prepared {
    fn longhand(id: PropId, tokens: Vec<Token>) -> Self {
        #[cfg(test)]
        if crate::prepared_fast::TOKENS_ONLY.with(std::cell::Cell::get) {
            return Self::Longhand(id, tokens.into_boxed_slice());
        }
        if let Some(kw) = crate::prepared_fast::CssWideKeyword::parse(&tokens) {
            return Self::CssWide(id, kw);
        }
        if let Some((colors, src)) = crate::prepared_fast::literal_color(id, &tokens) {
            return Self::Color(id, colors, src);
        }
        if let Some(value) = crate::prepared_fast::FastValue::parse(id, &tokens) {
            return Self::Fast(id, value);
        }
        Self::Longhand(id, tokens.into_boxed_slice())
    }

    fn with_var(d: &Declaration) -> Self {
        Self::WithVar(Box::new(VarDecl { name: d.name.clone(), tokens: d.value.clone().into_boxed_slice() }))
    }

    /// The declared tokens; empty for the token-free `Color`, `CssWide` and `Fast`.
    pub(crate) fn tokens(&self) -> &[Token] {
        match self {
            Self::Longhand(_, t) | Self::Logical(_, t) => t,
            Self::WithVar(v) => &v.tokens,
            Self::Custom(c) => &c.canonical,
            Self::Color(..) | Self::CssWide(..) | Self::Fast(..) => &[],
        }
    }

    fn flags(&self) -> u8 {
        let mut flags = match self {
            Self::Color(..) | Self::Fast(..) => return 0,
            Self::CssWide(id, kw) => {
                let dir_wm = if matches!(id, PropId::Direction | PropId::WritingMode) { BLOCK_HAS_DIR_WM } else { 0 };
                return dir_wm | if kw.revert_kind().is_some() { BLOCK_MAY_REVERT } else { 0 };
            }
            Self::Custom(..) => BLOCK_HAS_CUSTOM_PROP,
            Self::WithVar(v) => BLOCK_HAS_VAR_REF | BLOCK_MAY_REVERT | match canonical_property(&v.name) {
                "direction" | "writing-mode" => BLOCK_HAS_DIR_WM,
                _ => 0,
            },
            Self::Longhand(PropId::Direction | PropId::WritingMode, _) => BLOCK_HAS_DIR_WM,
            _ => 0,
        };
        if let Some(word) = comp_ident(trim(self.tokens())) {
            if ["revert", "revert-rule", "revert-layer"].iter().any(|v| word.eq_ignore_ascii_case(v)) {
                flags |= BLOCK_MAY_REVERT;
            }
        }
        if has_sibling_fn(self.tokens()) { flags |= BLOCK_HAS_SIBLING_FN; }
        flags
    }
}

#[derive(Default)]
pub(crate) struct Block {
    pub(crate) flags: u8,
    pub(crate) normal: Vec<Prepared>,
    pub(crate) important: Vec<Prepared>,
}

pub(crate) fn prepare_block(decls: &[Declaration]) -> Block {
    let mut block = Block::default();
    let mut tmp = Vec::new();
    let mut log_tmp = Vec::new();
    for d in decls {
        let list = if d.important { &mut block.important } else { &mut block.normal };
        if d.name.starts_with("--") {
            let specified = d.raw.as_ref().filter(|_| !crate::attr::contains_subst(&d.value))
                .map(|text| Arc::new(crate::tokenizer::tokenize_custom_value(text)));
            list.push(Prepared::Custom(Box::new(CustomDecl { name: d.name.clone(), canonical: Arc::new(d.value.clone()), specified })));
        } else if crate::attr::contains_subst(&d.value) {
            if is_supported_property(&d.name) && crate::attr::valid_subst_calls(&d.value, false) {
                list.push(Prepared::with_var(d));
            }
        } else if let Some(valid) = anchor_sized(&d.name, &d.value) {
            if valid {
                list.push(Prepared::with_var(d));
            }
        } else if crate::logical::is_logical(&d.name) {
            log_tmp.clear();
            if crate::logical::expand_prepared_logical(&d.name, &d.value, &mut log_tmp) != Some(true) {
                continue;
            }
            if crate::logical::LogicalProp::from_name(&d.name).is_none() {
                let mut check = Builder::for_validation();
                if !log_tmp.iter().all(|(lp, v)| check.apply_checked(lp.resolve(Default::default()), trim(v))) {
                    continue;
                }
            }
            list.extend(log_tmp.drain(..).map(|(lp, v)| Prepared::Logical(lp, v.into_boxed_slice())));
        } else {
            tmp.clear();
            if !expand(&d.name, &d.value, &mut tmp) {
                continue;
            }
            // A shorthand is valid only when every longhand it sets is (atomic).
            if PropId::from_name(canonical_property(&d.name)).is_none() {
                let mut check = Builder::for_validation();
                if !tmp.iter().all(|(id, v)| check.apply_checked(*id, trim(v))) {
                    continue;
                }
            }
            list.extend(tmp.drain(..).map(|(id, v)| Prepared::longhand(id, v)));
        }
    }
    for p in block.normal.iter().chain(&block.important) { block.flags |= p.flags(); }
    block
}

/// CSS Anchor Positioning 1 §5.1: `anchor-size()` is valid in the sizing, inset and margin
/// longhands. `None` when `value` has none; else whether the value parses with each
/// `anchor-size()` read as a length. With no anchor to measure it is invalid at computed-value
/// time, so the declaration takes the substitution path, where a failed value is `unset`.
fn anchor_sized(name: &str, value: &[Token]) -> Option<bool> {
    let is_anchor_size = |t: &Token| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("anchor-size"));
    if !value.iter().any(is_anchor_size) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let canon = canonical_property(&lower);
    let accepts = matches!(canon, "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height" | "top" | "right" | "bottom" | "left")
        || canon.starts_with("margin-");
    let Some(id) = PropId::from_name(canon).filter(|_| accepts) else { return Some(false) };
    let mut probe = Vec::with_capacity(value.len());
    let mut i = 0;
    while i < value.len() {
        if is_anchor_size(&value[i]) {
            probe.extend(crate::tokenizer::tokenize("0px"));
            i = block_end(value, i) + 1;
        } else {
            probe.push(value[i].clone());
            i += 1;
        }
    }
    Some(Builder::for_validation().apply_checked(id, trim(&probe)))
}

pub(crate) fn trim(mut t: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] = t {
        t = rest;
    }
    while let [rest @ .., Token::Whitespace] = t {
        t = rest;
    }
    t
}

#[cfg(test)]
mod anchor_size_tests {
    use crate::ua::tests::{read, El};
    use crate::{parse_stylesheet, StyleEngine};

    #[test]
    fn anchor_size_without_an_anchor_is_invalid_at_computed_value_time() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "div { width: 50px; width: random(0px, anchor-size(width), 100px);
                   height: 5px; height: anchor-size(width) foo;
                   flex-basis: 7px; flex-basis: anchor-size(width);
                   margin-left: 3px; margin-left: calc(anchor-size(height) + 1px); }",
        ));
        let s = engine.compute_style(El("div"), None, &[], Default::default());
        assert_eq!(read(&s, "width"), "auto", "a valid declaration falls back to the initial value");
        assert_eq!(read(&s, "margin-left"), "0px", "also inside calc() in a margin");
        assert_eq!(read(&s, "height"), "5px", "a value that does not parse is dropped");
        assert_eq!(read(&s, "flex-basis"), "7px", "flex-basis does not accept anchor-size()");
    }
}
