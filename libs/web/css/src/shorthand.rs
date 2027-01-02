#![forbid(unsafe_code)]
//! Declaration preparation, shorthand expansion, and computed-value parsing.

use crate::parser::Declaration;
use crate::style::*;
use crate::tokenizer::{block_end, Token};
use crate::values::*;
use makepad_compact_str::CompactStr;
use makepad_web_types::{BorderStyle, Color};
use std::sync::{Arc, OnceLock};

pub(crate) use crate::bg_parse::{
    parse_background_boxes, parse_background_axis, parse_background_repeats,
    parse_background_sizes, parse_box_shadow,
};

pub(crate) use crate::shorthand_box::{expand, expand_border};

pub(crate) type Longhand = (PropId, Vec<Token>);

/// One to four values in margin order. Reuse each supplied value and clone
/// only the omitted sides (right from top, bottom from top, left from right).
pub(crate) fn expand_quad<T: Clone>(values: impl IntoIterator<Item = T>) -> Option<[T; 4]> {
    let mut values = values.into_iter().fuse();
    let top = values.next()?;
    let right = values.next().unwrap_or_else(|| top.clone());
    let bottom = values.next().unwrap_or_else(|| top.clone());
    let left = values.next().unwrap_or_else(|| right.clone());
    values.next().is_none().then_some([top, right, bottom, left])
}

pub(crate) fn ident_tok(s: &str) -> Vec<Token> {
    vec![Token::Ident(s.into())]
}

/// Tokenize a canonical space-separated sequence of CSS keywords.
pub(crate) fn keyword_tokens(s: &str) -> Vec<Token> {
    if !s.contains(' ') { return ident_tok(s); }
    let mut out = Vec::new();
    for (i, part) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(Token::Whitespace);
        }
        out.push(Token::Ident(part.into()));
    }
    out
}

pub(crate) fn is_css_wide(word: &str) -> bool {
    crate::prepared_fast::CssWideKeyword::from_word(word).is_some()
}

pub(crate) fn is_css_wide_tokens(v: &[Token]) -> bool {
    comp_ident(v).is_some_and(is_css_wide)
}

/// Return the canonical spelling from the grammar without allocating a lowercase copy.
pub(crate) fn keyword_in<'a>(c: &[Token], words: &[&'a str]) -> Option<&'a str> {
    let name = comp_ident(c)?;
    words.iter().copied().find(|word| name.eq_ignore_ascii_case(word))
}

pub(crate) fn ident_in(c: &[Token], words: &[&str]) -> bool {
    keyword_in(c, words).is_some()
}

/// Two required keywords in either order (CSS `&&`).
pub(crate) fn keyword_pair(c: &[&[Token]], first: &str, second: &str) -> bool {
    let [a, b] = c else { return false };
    let (Some(a), Some(b)) = (comp_ident(a), comp_ident(b)) else { return false };
    (a.eq_ignore_ascii_case(first) && b.eq_ignore_ascii_case(second))
        || (a.eq_ignore_ascii_case(second) && b.eq_ignore_ascii_case(first))
}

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
    if let Some(word) = comp_ident(c) {
        return crate::prepared_fast::size_keyword(id, word);
    }
    if let Some((name, args)) = comp_function(c) {
        let stretch = name.eq_ignore_ascii_case("stretch");
        if stretch || name.eq_ignore_ascii_case("fit-content") {
            let limit = parse_lp(trim(args), ctx)?;
            if matches!(limit, LengthPercentage::Px(n) | LengthPercentage::Percent(n) if n < 0.0) {
                return None;
            }
            return Some(if stretch { LengthOrAuto::Stretch(Some(limit)) } else { LengthOrAuto::FitContent(Some(limit)) });
        }
    }
    parse_length_percentage(c, ctx).map(LengthOrAuto::Length)
}

pub(crate) fn parse_font_family(v: &[Token]) -> Option<makepad_web_types::text::FontFamilies> {
    let mut out: Vec<Arc<str>> = Vec::new();
    for part in comma_items(v) {
        let part = trim(part);
        if let [Token::String(name)] = part {
            out.push(crate::font_face::quoted_family(name));
            continue;
        }
        // A name of one identifier excludes the CSS-wide keywords and `default`; each word of a
        // longer name may be any identifier (CSS Fonts 4 §3.1.1).
        let words: Vec<&Token> = part.iter().filter(|t| **t != Token::Whitespace).collect();
        let mut name = String::new();
        for token in &words {
            let word = match token {
                Token::Ident(w) if words.len() > 1 => w.as_str(),
                _ => crate::effects::custom_ident(std::slice::from_ref(*token), &[])?,
            };
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(word);
        }
        if name.is_empty() || words.len() > 1 && words.iter().all(|t| matches!(t, Token::Ident(w) if crate::fonts_props::is_generic(w))) {
            return None;
        }
        out.push(Arc::from(name));
    }
    Some(out.into())
}

/// `font-size: math` (MathML Core): the inherited size scaled by the script level change,
/// by 0.71 a level as for a font without a `MATH` table.
fn math_font_size(own: &crate::style::InheritedStyle, parent: &crate::style::InheritedStyle) -> f32 {
    let depth = |i: &crate::style::InheritedStyle| i.ext.as_ref().and_then(|e| e.extra(PropId::MathDepth))
        .and_then(|d| d.parse::<i32>().ok()).unwrap_or(0);
    let levels = depth(own).saturating_sub(depth(parent));
    (parent.font_size * 0.71f32.powi(levels)).min(f32::MAX)
}

macro_rules! set_inh {
    ($self:ident, ext.$field:ident, $value:expr) => {{
        let value = $value;
        let changed = match &$self.inherited.ext {
            Some(ext) => ext.$field != value,
            None => value != Default::default(),
        };
        if changed {
            $crate::InheritedStyle::ext_mut(&mut $self.inherited).$field = value;
        }
    }};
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
    pub(crate) markers: Option<&'a crate::counters::MarkerArena>,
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
    /// Device pixels per CSS pixel, which line widths snap to.
    pub(crate) dpi: f32,
    /// A non-inherited value was taken from the parent via `inherit`.
    pub(crate) reads_parent_box: bool,
    /// The declaration context of `position-try-fallbacks`.
    pub(crate) try_rules: Option<(&'a crate::TryRules, crate::AnchorTree)>,
    pub(crate) shadow_components: bool,
}

/// A border or outline width snapped to device pixels (CSS Values 4 §7.3): under one
/// device pixel rounds up to one, anything else rounds down. A negative offset keeps its sign.
pub(crate) fn snap_line_width(width: f32, dpi: f32) -> f32 {
    let device = width.abs() * dpi;
    // The tolerance keeps an exact multiple that rounding left just short.
    let pixels = if device > 0.0 && device < 1.0 { 1.0 } else { (device + 1e-4).floor() };
    (pixels / dpi).copysign(width)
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
        let (dx, dy) = inherited.ext.as_ref().map_or((0., 0.), |e| e.viewport_gutters);
        Self {
            markers: None,
            inherited,
            bx: BoxStyle::default(),
            parent,
            initial,
            ctx: LengthCtx {
                font_size: parent.inherited.font_size,
                root_font_size: parent.inherited.root_font_size,
                viewport_width: (vp.width - dx).max(0.),
                viewport_height: (vp.height - dy).max(0.),
                line_height: Some(parent.inherited.line_height_px(parent.inherited.font_size * 1.2)),
            },
            border_width: [3.0; 4],
            border_color: [None; 4],
            outline_width: 3.0,
            outline_color: None,
            dark_mode: parent.inherited.color_scheme.is_dark(vp.dark_mode),
            prefers_dark: vp.dark_mode,
            dpi: if vp.dpi > 0.0 { vp.dpi } else { 1.0 },
            reads_parent_box: false,
            try_rules: None,
            shadow_components: false,
        }
    }

    pub(crate) fn from_base(base: &ComputedStyle,parent: &'a ComputedStyle,initial: &'a ComputedStyle,vp: ViewportCtx) -> Self {
        let mut b = Self::new(parent,initial,vp);
        b.bx = base.box_style.clone();
        b.inherited = base.inherited.clone();
        b.ctx.font_size = base.inherited.font_size;
        b.ctx.root_font_size = base.inherited.root_font_size;
        b.ctx.line_height = Some(base.inherited.line_height_px(base.inherited.font_size * 1.2));
        let w = b.bx.paint.border_width_computed;
        b.border_width = [w.top,w.right,w.bottom,w.left];
        b.border_color = std::array::from_fn(|i| (b.bx.paint.border_color_current & (1 << i) == 0).then_some(b.bx.paint.border_color[i]));
        b.outline_width = b.bx.paint.outline_width_computed;
        b.outline_color = (!b.bx.paint.outline_color_current).then_some(b.bx.paint.outline_color);
        b.dark_mode = b.inherited.color_scheme.is_dark(b.prefers_dark);
        b
    }

    /// One colour component, with `currentcolor` and the element's used colour scheme.
    pub(crate) fn color(&self, c: &[Token], current: Color) -> Option<Color> {
        crate::values::parse_color_ctx(c, crate::values::ColorCtx { current, dark_mode: self.dark_mode })
    }

    pub(crate) fn parse_font_size(&self, v: &[Token]) -> Option<f32> {
        let parent = self.parent.inherited.font_size;
        if ident_in(v, &["math"]) {
            return Some(math_font_size(&self.inherited, &self.parent.inherited));
        }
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
        // A negative literal is invalid; a math function's result clamps to zero.
        match trim(v) {
            [Token::Function(_), ..] => Some(px.max(0.0)),
            _ => (px >= 0.0).then_some(px),
        }
    }

    pub(crate) fn parse_font_weight(&self, v: &[Token]) -> Option<f32> {
        let parent = self.parent.inherited.computed_font_weight();
        if let Some(w) = kw(v, &[("normal", 400.0), ("bold", 700.0)]) {
            return Some(w);
        }
        if ident_in(v, &["bolder"]) {
            return Some(if parent < 350. { 400. } else if parent < 550. { 700. } else { parent.max(900.) });
        }
        if ident_in(v, &["lighter"]) {
            return Some(if parent < 100. { parent } else if parent < 550. { 100. } else if parent < 750. { 400. } else { 700. });
        }
        let one = single(v)?;
        let n = parse_number(one, &self.ctx)?;
        // An out-of-range literal is invalid; a math function's result clamps to `[1, 1000]`.
        match one {
            [Token::Function(_), ..] => Some(if n.is_nan() { 1.0 } else { n.clamp(1.0, 1000.0) }),
            _ => (1.0..=1000.0).contains(&n).then_some(n),
        }
    }

    pub(crate) fn snap_line_width(&self, width: f32) -> f32 {
        snap_line_width(width, self.dpi)
    }

    /// Sets one side's border style. `relief` is the 3D keyword (`groove`, `ridge`, `inset`,
    /// `outset`) of a side that draws as solid.
    pub(crate) fn set_border_style(&mut self, id: PropId, style: BorderStyle, relief: Option<String>) {
        self.bx.paint_mut().border_style[id as usize - PropId::BorderTopStyle as usize] = style;
        self.bx.set_extra(id, relief);
    }

    /// Copies one property from `src`: the parent (`inherit`) or the initial style.
    pub(crate) fn copy_from(&mut self, id: PropId, src: &ComputedStyle, inherit: bool) {
        use PropId as P;
        let (si, sb) = (&src.inherited, &src.box_style);
        if id.is_box_size() || matches!(id, P::TextOverflow | P::Transform | P::TextDecorationThickness) {
            let css = sb.ext.as_ref().and_then(|e| e.extra(id));
            self.bx.set_extra(id, css.map(str::to_owned));
        }
        if let Some(value) = sb.box_length(id) {
            self.bx.box_length_mut(id).expect("box length").clone_from(value);
            return;
        }
        match id {
            P::Color => self.set_foreground(si.color, si.ext.as_ref().and_then(|e| e.color_css.clone()), inherit),
            P::FontFamily => set_inh!(self, font_family, si.font_family.clone()),
            P::FontSize => { self.bx.inherits_font_size = inherit; set_inh!(self, font_size, si.font_size); }
            P::FontWeight => Arc::make_mut(&mut self.inherited).set_computed_font_weight(si.computed_font_weight()),
            P::FontStyle => { set_inh!(self, font_italic, si.font_italic); self.copy_inh_extra(P::FontStyle, si); }
            P::LineHeight => set_inh!(self, line_height, si.line_height),
            P::TextAlign => {
                set_inh!(self, text_align, si.text_align);
                set_inh!(self, ext.text_align_css, si.ext.as_ref().and_then(|e| e.text_align_css));
            }
            P::TextTransform => {
                set_inh!(self, text_transform, si.text_transform);
                set_inh!(self, ext.text_transform_css, si.ext.as_ref().and_then(|e| e.text_transform_css.clone()));
            }
            P::TextIndent => {
                set_inh!(self, text_indent, si.text_indent.clone());
                set_inh!(self, ext.text_indent_flags, si.ext.as_ref().map_or(0, |e| e.text_indent_flags));
            }
            P::OverflowWrap => set_inh!(self, overflow_wrap, si.overflow_wrap),
            P::WordBreak => {
                set_inh!(self, word_break, si.word_break);
                set_inh!(self, ext.word_break_css, si.ext.as_ref().and_then(|e| e.word_break_css));
            }
            P::Visibility => set_inh!(self, visibility, si.visibility),
            P::Cursor => { set_inh!(self, cursor, si.cursor); self.copy_inh_extra(P::Cursor, si); }
            P::PointerEvents => set_inh!(self, pointer_events, si.pointer_events),
            P::ListStyleType => {
                self.copy_inh_extra(id, si);
                set_inh!(self, list_style_type, si.list_style_type)
            }
            P::BorderCollapse => set_inh!(self, border_collapse, si.border_collapse),
            P::BorderSpacingH => set_inh!(self, border_spacing_h, si.border_spacing_h),
            P::BorderSpacingV => set_inh!(self, border_spacing_v, si.border_spacing_v),
            P::Direction => set_inh!(self, direction, si.direction),
            P::Display => {
                let css = sb.ext.as_ref().and_then(|e| e.display_css);
                let name = sb.ext.as_ref().and_then(|e| e.layout_name.clone());
                self.bx.set_display(sb.display, sb.misc.legacy_box, css, name);
            }
            P::Position => self.bx.position = sb.position,
            P::Float => self.bx.set_float(sb.float, sb.ext.as_ref().and_then(|e| e.float_logical)),
            P::Clear => self.bx.set_clear(sb.clear, sb.ext.as_ref().and_then(|e| e.clear_logical)),
            P::BoxSizing => self.bx.limits_mut().box_sizing = sb.limits.box_sizing,
            P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
                let i = id as usize - P::PaddingTop as usize;
                *self.bx.padding.side_mut(i) = sb.padding.side(i).clone();
            }
            P::BorderTopWidth | P::BorderRightWidth | P::BorderBottomWidth | P::BorderLeftWidth => {
                let i = id as usize - P::BorderTopWidth as usize;
                self.border_width[i] = if inherit { sb.paint.border_width_computed.sides()[i] } else { 3.0 };
            }
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
                let i = id as usize - P::BorderTopStyle as usize;
                self.set_border_style(id, sb.paint.border_style[i], sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned));
            }
            P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor | P::BorderLeftColor
            | P::OutlineColor | P::TextDecorationColor | P::BackgroundColor => {
                if inherit {
                    if let Some(tokens) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)) {
                        self.apply(id, tokens);
                        return;
                    }
                }
                let paint = &sb.paint;
                let rgba = match id {
                    P::BackgroundColor => Some(paint.background_color),
                    P::TextDecorationColor => paint.text_decoration_color,
                    P::OutlineColor => (inherit && !paint.outline_color_current).then_some(paint.outline_color),
                    _ => {
                        let i = id as usize - P::BorderTopColor as usize;
                        (inherit && paint.border_color_current & (1 << i) == 0).then_some(paint.border_color[i])
                    }
                };
                let css = if inherit { src.color_css(id).map(str::to_owned) } else { None };
                self.set_box_color(id, rgba, css, None);
            }
            P::BorderTopLeftRadius
            | P::BorderTopRightRadius
            | P::BorderBottomRightRadius
            | P::BorderBottomLeftRadius => {
                let i = id as usize - P::BorderTopLeftRadius as usize;
                self.bx.set_corner_radius(i, sb.corner_radius(i).map(Clone::clone));
            }
            P::ZIndex => self.bx.pos_mut().z_index = sb.pos.z_index,
            P::Opacity => self.bx.fx_mut().opacity = sb.fx.opacity,
            P::OverflowX => self.bx.overflow_x = sb.overflow_x,
            P::OverflowY => self.bx.overflow_y = sb.overflow_y,
            P::BackgroundImage => {
                let deferred = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned();
                if let Some(toks) = deferred.as_ref().filter(|_| inherit) {
                    if self.apply_checked(id, toks) {
                        return;
                    }
                }
                self.bx.paint_mut().background_images = sb.paint.background_images.clone();
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::BackgroundImage)).map(str::to_owned);
                let blends = sb.ext.as_ref().and_then(|e| e.bg_cross_fades.clone());
                if blends.is_some() || css.is_some() || deferred.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.bg_cross_fades = blends;
                    ext.set_extra(id, css);
                    ext.set_deferred_color(id, deferred);
                }
            }
            P::BackgroundSize => self.bx.paint_mut().background_sizes = sb.paint.background_sizes.clone(),
            P::BackgroundPositionX | P::BackgroundPositionY => {
                let is_y = id == P::BackgroundPositionY;
                self.bx.set_bg_position_axis(is_y, sb.bg_position_axis(is_y));
                if let Some(kw) = sb.ext.as_ref().and_then(|e| e.extra(id)) {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(id, Some(kw.to_owned()));
                }
            }
            P::BackgroundRepeat => self.bx.paint_mut().background_repeats = sb.paint.background_repeats.clone(),
            P::BackgroundOrigin => self.bx.paint_mut().background_origins = sb.paint.background_origins.clone(),
            P::ObjectFit => {
                self.bx.misc_mut().object_fit = sb.misc.object_fit;
                let css = sb.ext.as_ref().and_then(|e| e.object_fit_css);
                if css.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.object_fit_css.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).object_fit_css = css;
                }
            }
            P::ObjectPosition => self.bx.misc_mut().object_position = sb.misc.object_position.clone(),
            P::TextOverflow => {
                self.bx.misc_mut().text_overflow = sb.misc.text_overflow;
                let s = sb.ext.as_ref().and_then(|e| e.text_overflow_str.clone());
                if s.is_some() || self.bx.ext.as_ref().is_some_and(|e| e.text_overflow_str.is_some()) {
                    self.bx.ext.get_or_insert_with(Default::default).text_overflow_str = s;
                }
            }
            P::Isolation => self.bx.fx_mut().isolation = sb.fx.isolation,
            P::OutlineWidth => self.outline_width = if inherit { sb.paint.outline_width_computed } else { 3.0 },
            P::OutlineStyle => {
                (self.bx.paint_mut().outline_style, self.bx.paint_mut().outline_auto) = (sb.paint.outline_style, sb.paint.outline_auto);
                let relief = sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
                self.bx.set_extra(id, relief);
            }
            P::OutlineOffset => {
                self.bx.paint_mut().outline_offset = sb.paint.outline_offset;
                let keyword = sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned);
                let dpi = sb.ext.as_ref().and_then(|e| e.outline_offset_dpi);
                if keyword.is_some() || dpi.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.outline_offset_dpi = dpi;
                    ext.set_extra(id, keyword);
                }
            }
            P::BoxShadow => {
                self.reset_shadow_components(Some(sb));
                self.bx.paint_mut().box_shadow = sb.paint.box_shadow.clone();
            }
            P::FlexDirection => self.bx.flex_direction = sb.flex_direction,
            P::FlexWrap => {
                self.bx.flex_wrap = sb.flex_wrap;
                let css = sb.ext.as_ref().and_then(|e| e.extra(P::FlexWrap)).map(str::to_owned);
                self.bx.set_extra(P::FlexWrap, css);
            }
            P::JustifyContent | P::AlignItems | P::AlignSelf | P::AlignContent
            | P::JustifyItems | P::JustifySelf => self.bx.copy_alignment(id, sb),
            P::FlexGrow => self.bx.limits_mut().flex_grow = sb.limits.flex_grow,
            P::FlexShrink => self.bx.limits_mut().flex_shrink = sb.limits.flex_shrink,
            P::Order => self.bx.pos_mut().order = sb.pos.order,
            P::RowGap => self.bx.set_gap(id, sb.limits.row_gap.clone(), sb.limits.row_gap_normal),
            P::ColumnGap => self.bx.set_gap(id, sb.limits.column_gap.clone(), sb.limits.column_gap_normal),
            P::VerticalAlign => {
                let parts = crate::svg_props::VERTICAL.map(|p| sb.ext.as_ref().and_then(|e| e.extra(p)).map(str::to_owned));
                crate::svg_props::set_vertical(&mut self.bx, sb.misc.vertical_align, parts);
            }
            P::TextDecorationLine => self.bx.paint_mut().text_decoration_line = sb.paint.text_decoration_line,
            P::GridTemplateColumns | P::GridTemplateRows => {
                let columns = id == P::GridTemplateColumns;
                let (tracks, names) = sb.template_tracks(columns);
                self.bx.set_template_tracks(columns, tracks.to_vec(), names.map(<[_]>::to_vec));
                crate::grid_shorthand::copy_subgrid(&mut self.bx, sb, usize::from(!columns));
            }
            P::GridAutoColumns => self.bx.grid_mut().grid_auto_columns = sb.grid.grid_auto_columns.clone(),
            P::GridAutoRows => self.bx.grid_mut().grid_auto_rows = sb.grid.grid_auto_rows.clone(),
            P::GridAutoFlow => self.bx.grid_mut().grid_auto_flow = sb.grid.grid_auto_flow,
            P::GridColumnStart => self.bx.grid_mut().grid_column_start = sb.grid.grid_column_start.clone(),
            P::GridColumnEnd => self.bx.grid_mut().grid_column_end = sb.grid.grid_column_end.clone(),
            P::GridRowStart => self.bx.grid_mut().grid_row_start = sb.grid.grid_row_start.clone(),
            P::GridRowEnd => self.bx.grid_mut().grid_row_end = sb.grid.grid_row_end.clone(),
            P::TableLayout => self.bx.misc_mut().table_layout = sb.misc.table_layout,
            P::Transform | P::TransformOrigin | P::Translate | P::Rotate | P::Scale | P::BackfaceVisibility
            | P::WillChange => self.copy_transform_property(id, sb),
            P::TransitionProperty | P::TransitionDuration | P::TransitionTimingFunction | P::TransitionDelay
            | P::AnimationName | P::AnimationDuration | P::AnimationTimingFunction | P::AnimationDelay
            | P::AnimationIterationCount | P::AnimationDirection | P::AnimationFillMode | P::AnimationPlayState => self.copy_anim(id,sb),
            P::Content => crate::counters::Generated {
                content: sb.misc.content.clone(),
                image: sb.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned),
                css: sb.ext.as_ref().and_then(|e| e.content_css.clone()),
            }.apply(&mut self.bx),
            P::Quotes => set_inh!(self, quotes, si.quotes.clone()),
            P::Clip => self.bx.fx_mut().clip = sb.fx.clip,
            P::AspectRatio => self.bx.limits_mut().aspect_ratio = sb.limits.aspect_ratio,
            P::BackgroundClip => self.bx.paint_mut().background_clips = sb.paint.background_clips.clone(),
            P::GridTemplateAreas => self.bx.grid_mut().grid_template_areas = sb.grid.grid_template_areas.clone(),
            P::Hyphens => set_inh!(self, hyphens, si.hyphens),
            P::LetterSpacing | P::WordSpacing | P::TabSize | P::TextShadow | P::WebkitLineClamp | P::LineClamp | P::WebkitBoxOrient => self.copy_text_props(id, sb, si),
            P::ColorScheme => {
                set_inh!(self, color_scheme, si.color_scheme);
                self.copy_inh_extra(id, si);
                self.dark_mode = si.color_scheme.is_dark(self.prefers_dark);
            }
            P::MaskImage | P::MaskMode | P::MaskSize | P::MaskPosition | P::MaskRepeat | P::MaskOrigin | P::MaskClip
            | P::MaskComposite => self.copy_mask(id, sb),
            P::MixBlendMode => self.bx.fx_mut().mix_blend_mode = sb.fx.mix_blend_mode,
            P::AccentColor => {
                set_inh!(self, accent_color, si.accent_color);
                InheritedStyle::set_ui_color_current(&mut self.inherited, id, si.ext.as_ref().is_some_and(|e| e.accent_color_current));
            }
            P::CaretColor => {
                set_inh!(self, caret_color, si.caret_color);
                InheritedStyle::set_ui_color_current(&mut self.inherited, id, si.ext.as_ref().is_some_and(|e| e.caret_color_current));
                self.copy_inh_extra(id, si);
            }
            P::ClipPath | P::Filter | P::BackdropFilter => self.copy_effects(id, sb, inherit),
            P::ContainerType => {
                let fx = self.bx.fx_mut();
                (fx.container_type, fx.scroll_state_container) = (sb.fx.container_type, sb.fx.scroll_state_container);
                fx.anchored_container = sb.fx.anchored_container;
            }
            P::ContainerName => self.bx.fx_mut().container_names = sb.fx.container_names.clone(),
            P::CounterReset => self.bx.misc_mut().counter_reset = sb.misc.counter_reset.clone(),
            P::CounterIncrement => self.bx.misc_mut().counter_increment = sb.misc.counter_increment.clone(),
            P::CounterSet => self.bx.misc_mut().counter_set = sb.misc.counter_set.clone(),
            P::TextDecorationStyle => self.bx.paint_mut().text_decoration_style = sb.paint.text_decoration_style,
            P::TextDecorationThickness => self.bx.paint_mut().text_decoration_thickness = sb.paint.text_decoration_thickness.clone(),
            P::TextUnderlineOffset => crate::InheritedStyle::set_underline_offset(&mut self.inherited, si.underline_offset().cloned()),
            id if crate::extra_props::is_extra_prop(id) => self.copy_extra_prop(id, sb, si, inherit),
            _ => {}
        }
    }

    pub(crate) fn set_inh_extra(&mut self, id: PropId, value: Option<String>) {
        if self.inherited.ext.as_ref().and_then(|e| e.extra(id)) != value.as_deref() {
            InheritedStyle::ext_mut(&mut self.inherited).set_extra(id, value);
        }
    }

    pub(crate) fn copy_inh_extra(&mut self, id: PropId, si: &InheritedStyle) {
        self.set_inh_extra(id, si.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned));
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
    pub(crate) urls: Option<crate::parser::SheetUrls>,
    pub(crate) name: CompactStr,
    pub(crate) canonical: Arc<Vec<Token>>,
    pub(crate) specified: Option<Arc<Vec<Token>>>,
    pub(crate) spelling: Option<Arc<str>>,
}

/// A declaration that substitutes `var()`, `env()`, `attr()` or `if()`: property name and value.
pub(crate) struct VarDecl {
    pub(crate) name: CompactStr,
    pub(crate) tokens: Box<[Token]>,
}

pub(crate) const BLOCK_HAS_DIR_WM: u8 = 1 << 0;
pub(crate) const BLOCK_HAS_SIBLING_FN: u8 = 1 << 1;
pub(crate) const BLOCK_HAS_CUSTOM_PROP: u8 = 1 << 2;
pub(crate) const BLOCK_HAS_VAR_REF: u8 = 1 << 3;
pub(crate) const BLOCK_MAY_REVERT: u8 = 1 << 4;
pub(crate) const BLOCK_CALLS_FUNCTION: u8 = 1 << 5;
pub(crate) const BLOCK_VIEWPORT: u8 = 1 << 6;

impl Prepared {
    fn longhand(id: PropId, tokens: impl AsRef<[Token]> + Into<Box<[Token]>>) -> Self {
        #[cfg(test)]
        if crate::prepared_fast::TOKENS_ONLY.with(std::cell::Cell::get) {
            return Self::Longhand(id, tokens.into());
        }
        if let Some(kw) = crate::prepared_fast::CssWideKeyword::parse(tokens.as_ref()) {
            return Self::CssWide(id, kw);
        }
        if let Some((colors, src)) = crate::prepared_fast::literal_color(id, tokens.as_ref()) {
            return Self::Color(id, colors, src);
        }
        if let Some(value) = crate::prepared_fast::FastValue::parse(id, tokens.as_ref()) {
            return Self::Fast(id, value);
        }
        Self::Longhand(id, tokens.into())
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
        if crate::cascade_revert::revert_kind(self.tokens()).is_some() {
            flags |= BLOCK_MAY_REVERT;
        }
        if crate::tree_count::needs_element(self.tokens()) {
            flags |= BLOCK_HAS_SIBLING_FN;
        }
        if flags & (BLOCK_HAS_VAR_REF | BLOCK_HAS_CUSTOM_PROP) != 0
            && self.tokens().iter().any(|t| matches!(t, Token::Function(f) if f.starts_with("--")))
        {
            flags |= BLOCK_CALLS_FUNCTION;
        }
        // Container units fall back to the small viewport. Substitution can
        // introduce a length from an attribute, a conditional or a function.
        use crate::values::RelativeUnit;
        if flags & BLOCK_CALLS_FUNCTION != 0 || self.tokens().iter().any(|t| {
            matches!(RelativeUnit::of_token(t), Some(RelativeUnit::Viewport | RelativeUnit::Container))
                || matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("attr") || f.eq_ignore_ascii_case("if"))
        }) {
            flags |= BLOCK_VIEWPORT;
        }
        flags
    }
}

/// A declaration block prepared for the cascade (a rule's, or a parsed `style` attribute's).
#[derive(Default)]
pub struct Block {
    pub(crate) flags: u8,
    pub(crate) normal: Vec<Prepared>,
    pub(crate) important: Vec<Prepared>,
}

impl Block {
    /// True when no valid declaration was kept.
    pub fn is_empty(&self) -> bool {
        self.normal.is_empty() && self.important.is_empty()
    }
}

pub(crate) fn prepare_block(decls: &[Declaration]) -> Block {
    let mut block = Block::default();
    let mut tmp = Vec::new();
    let mut log_tmp = Vec::new();
    for d in decls {
        log_tmp.clear();
        let list = if d.important { &mut block.important } else { &mut block.normal };
        if d.name.starts_with("--") {
            let specified = d.raw.as_ref().filter(|_| !crate::attr::contains_subst(&d.value))
                .map(|text| Arc::new(crate::tokenizer::tokenize_custom_value(text)));
            let spelling = d.raw.as_ref().filter(|s| specified.is_some() && (s.contains("/*") || s.contains('\''))).cloned();
            list.push(Prepared::Custom(Box::new(CustomDecl {
                urls: None, name: d.name.clone(), canonical: Arc::new(d.value.clone()), specified, spelling,
            })));
        } else if crate::attr::contains_subst(&d.value) {
            if is_supported_property(&d.name) && crate::attr::valid_subst_calls(&d.value, false) {
                list.push(Prepared::with_var(d));
            }
        } else if let Some(valid) = anchor_sized(&d.name, &d.value) {
            if valid {
                list.push(Prepared::with_var(d));
            }
        } else if let Some(id) = PropId::direct(&d.name) {
            list.push(Prepared::longhand(id, d.value.as_slice()));
        } else if let Some(valid) = crate::logical::expand_prepared_logical(&d.name, &d.value, &mut log_tmp) {
            if !valid {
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

#[cfg(test)]
#[test]
fn four_sides_expand_and_serialize_in_margin_order() {
    for (input, quad, output) in [
        (vec!["a"], ["a", "a", "a", "a"], "a"),
        (vec!["a", "b"], ["a", "b", "a", "b"], "a b"),
        (vec!["a", "b", "c"], ["a", "b", "c", "b"], "a b c"),
        (vec!["a", "b", "c", "d"], ["a", "b", "c", "d"], "a b c d"),
    ] {
        assert_eq!(expand_quad(input), Some(quad));
        assert_eq!(crate::cssom_serialize::sides(quad), output);
    }
    assert!(expand_quad([0u8; 0]).is_none());
    assert!(expand_quad([0u8; 5]).is_none());
}
