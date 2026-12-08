//! Declaration preparation, shorthand expansion, and computed-value parsing.

use crate::parser::Declaration;
use crate::registered::Registry;
use crate::style::*;
use crate::tokenizer::{block_end, Token};
use crate::values::*;
use makepad_web_types::{Color, EdgeSizes};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

pub(crate) use crate::bg_parse::{
    expand_background, parse_background_boxes, parse_background_images, parse_background_positions, parse_background_repeats,
    parse_background_sizes, parse_box_shadow, parse_position,
};

pub(crate) type Longhand = (PropId, Vec<Token>);

pub(crate) fn ident_tok(s: &str) -> Vec<Token> {
    vec![Token::Ident(s.to_string())]
}

fn number_tok(v: f32) -> Vec<Token> {
    vec![Token::Number { value: v, is_integer: true, has_sign: false }]
}

fn is_css_wide(v: &[Token]) -> bool {
    comp_ident(v).is_some_and(|w| {
        ["inherit", "initial", "unset", "revert", "revert-layer"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k))
    })
}

pub(crate) fn ident_in(c: &[Token], words: &[&str]) -> bool {
    comp_ident(c).is_some_and(|w| words.iter().any(|k| w.eq_ignore_ascii_case(k)))
}

const BORDER_STYLES: &[&str] = &[
    "none", "hidden", "solid", "dashed", "dotted", "double", "groove", "ridge", "inset", "outset",
];

fn is_border_width(c: &[Token]) -> bool {
    match c {
        [Token::Dimension { .. }] => true,
        [Token::Number { value, .. }] => *value == 0.0,
        [Token::Function(name), ..] => {
            crate::calc::is_math_function(name)
        }
        _ => ident_in(c, &["thin", "medium", "thick"]),
    }
}

/// One to four values assigned to four sides, in the order of `ids`.
fn four_sides(comps: &[&[Token]], ids: &[PropId], out: &mut Vec<Longhand>) -> bool {
    let pick: [usize; 4] = match comps.len() {
        1 => [0, 0, 0, 0],
        2 => [0, 1, 0, 1],
        3 => [0, 1, 2, 1],
        4 => [0, 1, 2, 3],
        _ => return false,
    };
    for (id, i) in ids.iter().zip(pick) {
        out.push((*id, comps[i].to_vec()));
    }
    true
}

/// One or two values assigned to the two properties of `ids`.
fn two_values(comps: &[&[Token]], ids: &[PropId], out: &mut Vec<Longhand>) -> bool {
    if comps.is_empty() || comps.len() > 2 || ids.len() != 2 {
        return false;
    }
    out.push((ids[0], comps[0].to_vec()));
    out.push((ids[1], comps[comps.len() - 1].to_vec()));
    true
}

fn expand_border(comps: &[&[Token]], ids: &[PropId], out: &mut Vec<Longhand>) -> bool {
    let (mut width, mut style, mut color) = (None, None, None);
    for c in comps {
        if style.is_none() && ident_in(c, BORDER_STYLES) {
            style = Some(*c);
        } else if width.is_none() && is_border_width(c) {
            width = Some(*c);
        } else if color.is_none() {
            color = Some(*c);
        } else {
            return false;
        }
    }
    let n = ids.len() / 3;
    let value = |v: Option<&[Token]>| v.map_or_else(|| ident_tok("initial"), <[Token]>::to_vec);
    for i in 0..n {
        out.push((ids[i], value(width)));
        out.push((ids[n + i], value(style)));
        out.push((ids[2 * n + i], value(color)));
    }
    true
}

/// `outline`: width, style and colour in any order, each at most once.
fn expand_outline(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let (mut width, mut style, mut color) = (None, None, None);
    for c in comps {
        let slot = if ident_in(c, OUTLINE_STYLES) {
            &mut style
        } else if is_border_width(c) {
            &mut width
        } else if ident_in(c, &["currentcolor", "invert"]) || parse_color(c, Color::BLACK).is_some() {
            &mut color
        } else {
            return false;
        };
        if slot.replace(*c).is_some() {
            return false;
        }
    }
    let value = |v: Option<&[Token]>| v.map_or_else(|| ident_tok("initial"), <[Token]>::to_vec);
    out.push((PropId::OutlineWidth, value(width)));
    out.push((PropId::OutlineStyle, value(style)));
    out.push((PropId::OutlineColor, value(color)));
    true
}

pub(crate) const OUTLINE_STYLES: &[&str] = &[
    "none", "auto", "solid", "dashed", "dotted", "double", "groove", "ridge", "inset", "outset",
];

fn expand_flex(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let (grow, shrink, basis) = if comps.len() == 1 && ident_in(comps[0], &["none"]) {
        (number_tok(0.0), number_tok(0.0), ident_tok("auto"))
    } else if comps.len() == 1 && ident_in(comps[0], &["auto"]) {
        (number_tok(1.0), number_tok(1.0), ident_tok("auto"))
    } else {
        // `<grow> <shrink>?` and `<basis>` in either order, the numbers adjacent.
        let (mut grow, mut shrink, mut basis, mut after_grow) = (None, None, None, false);
        for c in comps {
            let number = match c {
                [Token::Number { value, .. }] if *value < 0.0 => return false,
                [Token::Number { .. }] => true,
                _ => false,
            };
            if number && grow.is_none() {
                grow = Some(c.to_vec());
            } else if number && shrink.is_none() && after_grow {
                shrink = Some(c.to_vec());
            } else if !number && basis.is_none() {
                basis = Some(c.to_vec());
            } else {
                return false;
            }
            after_grow = number && shrink.is_none();
        }
        // `flex: <number>` has a `0%` basis; `flex: <basis>` grows and shrinks.
        (
            grow.unwrap_or_else(|| number_tok(1.0)),
            shrink.unwrap_or_else(|| number_tok(1.0)),
            basis.unwrap_or_else(|| vec![Token::Percentage(0.0)]),
        )
    };
    out.push((PropId::FlexGrow, grow));
    out.push((PropId::FlexShrink, shrink));
    out.push((PropId::FlexBasis, basis));
    true
}

fn expand_font(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    if comps.len() == 1
        && ident_in(comps[0], &["caption", "icon", "menu", "message-box", "small-caption", "status-bar"])
    {
        return true;
    }
    let (mut style, mut weight) = (None, None);
    let mut i = 0;
    while i < comps.len() {
        let c = comps[i];
        if ident_in(c, &["italic", "oblique"]) {
            style = Some(c);
        } else if ident_in(c, &["bold", "bolder", "lighter"]) || matches!(c, [Token::Number { .. }]) {
            weight = Some(c);
        } else if !ident_in(
            c,
            &[
                "normal", "small-caps", "condensed", "expanded", "semi-condensed", "semi-expanded",
                "extra-condensed", "extra-expanded", "ultra-condensed", "ultra-expanded",
            ],
        ) {
            break;
        }
        i += 1;
    }
    let Some(size) = comps.get(i) else {
        return false;
    };
    i += 1;
    let mut line_height = None;
    if let Some([Token::Delim('/')]) = comps.get(i) {
        line_height = comps.get(i + 1);
        i += 2;
    }
    let mut family: Vec<Token> = Vec::new();
    for c in comps.iter().skip(i) {
        let comma = matches!(c, [Token::Comma]);
        if !comma && !matches!(family.last(), None | Some(Token::Comma)) {
            family.push(Token::Whitespace);
        }
        family.extend(c.iter().cloned());
    }
    if family.is_empty() {
        return false;
    }
    let value = |v: Option<&[Token]>| v.map_or_else(|| ident_tok("normal"), <[Token]>::to_vec);
    out.push((PropId::FontStyle, value(style)));
    out.push((PropId::FontWeight, value(weight)));
    out.push((PropId::FontSize, size.to_vec()));
    out.push((PropId::LineHeight, value(line_height.copied())));
    out.push((PropId::FontFamily, family));
    true
}

/// Expands one declaration into longhands. False when the property is unknown
/// or the shorthand's value cannot be split.
pub(crate) fn expand(name: &str, value: &[Token], out: &mut Vec<Longhand>) -> bool {
    use PropId as P;
    let name = canonical_property(name);
    if let Some(id) = PropId::from_name(name) {
        out.push((id, value.to_vec()));
        return true;
    }
    let Some(ids) = shorthand_longhands(name) else {
        return false;
    };
    if is_css_wide(value) {
        for id in ids {
            out.push((*id, value.to_vec()));
        }
        return true;
    }
    let comps = split_components(value);
    if comps.is_empty() {
        return false;
    }
    match name {
        "margin" | "padding" | "inset" | "border-width" | "border-style" | "border-color" => {
            four_sides(&comps, ids, out)
        }
        "border-radius" => {
            // Only the horizontal radii (before `/`) are kept; the vertical
            // ones must still be 1 to 4 non-negative lengths.
            let mut halves = comps.split(|c| matches!(c, [Token::Delim('/')]));
            let horizontal = halves.next().unwrap_or(&[]);
            let vertical_ok = halves.next().is_none_or(|v| {
                (1..=4).contains(&v.len())
                    && v.iter().all(|c| parse_length_percentage(c, &LengthCtx::default()).is_some() && !matches!(c, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0))
            });
            vertical_ok && halves.next().is_none() && four_sides(horizontal, ids, out)
        }
        "all" => false,
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" | "border-inline" | "border-block" => {
            expand_border(&comps, ids, out)
        }
        "outline" => expand_outline(&comps, out),
        "transition" => crate::anim::expand_transition(value,out),
        "animation" => crate::anim::expand_animation(value,out),
        "background" => expand_background(value, out),
        "mask" => crate::bg_parse::expand_mask(value, out),
        "flex" => expand_flex(&comps, out),
        "flex-flow" => {
            let (mut direction, mut wrap) = (None, None);
            for c in &comps {
                let slot = if ident_in(c, &["nowrap", "wrap", "wrap-reverse"]) {
                    &mut wrap
                } else if ident_in(c, &["row", "row-reverse", "column", "column-reverse"]) {
                    &mut direction
                } else {
                    return false;
                };
                if slot.replace(c.to_vec()).is_some() {
                    return false;
                }
            }
            let (direction, wrap) = (direction.unwrap_or_else(|| ident_tok("initial")), wrap.unwrap_or_else(|| ident_tok("initial")));
            out.push((P::FlexDirection, direction));
            out.push((P::FlexWrap, wrap));
            true
        }
        "font" => expand_font(&comps, out),
        "text-decoration" => crate::text_props::expand_text_decoration(&comps, out),
        "container" => crate::container::expand_container(value, out),
        "list-style" => {
            // A type, a position and an image, each at most once (Lists 3 §3).
            let (mut kind, mut position, mut image, mut nones) = (0, 0, 0, 0);
            for c in &comps {
                if ident_in(c, &["none"]) {
                    nones += 1;
                } else if ident_in(c, &["inside", "outside"]) {
                    position += 1;
                } else if crate::cascade::is_url(c) {
                    image += 1;
                } else if comp_ident(c).and_then(list_style_type).is_some() {
                    kind += 1;
                } else {
                    return false;
                }
            }
            if kind > 1 || position > 1 || image > 1 || kind + image + nones > 2 {
                return false;
            }
            let kind = comps.iter().find(|c| {
                comp_ident(c).is_some_and(|w| w.eq_ignore_ascii_case("none") || list_style_type(w).is_some())
            });
            out.push((P::ListStyleType, kind.map_or_else(|| ident_tok("initial"), |c| c.to_vec())));
            true
        }
        "grid-column" | "grid-row" | "grid-area" => {
            let parts: Vec<_> = value.split(|token| *token == Token::Delim('/')).map(trim).collect();
            if parts.len() > ids.len() || parts.iter().any(|part| crate::layout_props::grid_line(part).is_none()) {
                return false;
            }
            // A missing part copies its partner when that is a lone
            // <custom-ident> (Grid 1 §8.4): column-start copies row-start,
            // each end copies its start; otherwise it is auto.
            let mut values: Vec<Vec<Token>> = Vec::with_capacity(ids.len());
            for i in 0..ids.len() {
                let value = match parts.get(i) {
                    Some(part) => part.to_vec(),
                    None => {
                        let from = &values[if ids.len() == 4 && i == 3 { 1 } else { 0 }];
                        let named = matches!(crate::layout_props::grid_line(from), Some(crate::GridLine::Named(_, 0)));
                        if named { from.clone() } else { ident_tok("auto") }
                    }
                };
                values.push(value);
            }
            out.extend(ids.iter().copied().zip(values));
            true
        }
        _ => two_values(&comps, ids, out),
    }
}

pub(crate) fn list_style_type(word: &str) -> Option<ListStyleType> {
    Some(match word.to_ascii_lowercase().as_str() {
        "disc" => ListStyleType::Disc,
        "circle" => ListStyleType::Circle,
        "square" => ListStyleType::Square,
        "decimal" => ListStyleType::Decimal,
        "decimal-leading-zero" => ListStyleType::DecimalLeadingZero,
        "lower-alpha" | "lower-latin" => ListStyleType::LowerAlpha,
        "upper-alpha" | "upper-latin" => ListStyleType::UpperAlpha,
        "lower-roman" => ListStyleType::LowerRoman,
        "upper-roman" => ListStyleType::UpperRoman,
        "lower-greek" => ListStyleType::LowerGreek,
        "armenian" | "upper-armenian" => ListStyleType::Armenian,
        "georgian" => ListStyleType::Georgian,
        "none" => ListStyleType::None,
        _ => return None,
    })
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
    let max = matches!(id, PropId::MaxWidth | PropId::MaxHeight);
    let word = comp_ident(c).map(str::to_ascii_lowercase);
    match word.as_deref() {
        Some("auto") if !max => return Some(LengthOrAuto::Auto),
        Some("none") if max => return Some(LengthOrAuto::Auto),
        Some("stretch" | "-webkit-fill-available") => return Some(LengthOrAuto::Auto),
        Some("min-content") => return Some(LengthOrAuto::MinContent),
        Some("max-content") => return Some(LengthOrAuto::MaxContent),
        Some("fit-content") => return Some(LengthOrAuto::FitContent(None)),
        Some("content") if id == PropId::FlexBasis => return Some(LengthOrAuto::Content),
        Some(_) => return None,
        None => {}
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
    pub(crate) fn for_validation() -> Builder<'static> {
        static BASE: OnceLock<ComputedStyle> = OnceLock::new();
        let base = BASE.get_or_init(ComputedStyle::default);
        Builder::new(base, base, ViewportCtx::default())
    }

    pub(crate) fn new(parent: &'a ComputedStyle, initial: &'a ComputedStyle, vp: ViewportCtx) -> Self {
        Self {
            inherited: parent.inherited.clone(),
            bx: BoxStyle::default(),
            parent,
            initial,
            ctx: LengthCtx {
                font_size: parent.inherited.font_size,
                root_font_size: parent.inherited.root_font_size,
                viewport_width: vp.width,
                viewport_height: vp.height,
                line_height: None,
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
        let w = b.bx.border_width;
        b.border_width = [w.top,w.right,w.bottom,w.left];
        b.border_color = b.bx.border_color.map(Some);
        if b.bx.outline_style != makepad_web_types::BorderStyle::None {
            b.outline_width = b.bx.outline_width;
        }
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

    pub(crate) fn parse_font_weight(&self, v: &[Token]) -> Option<u16> {
        let parent = self.parent.inherited.font_weight;
        if let Some(w) = kw(v, &[("normal", 400u16), ("bold", 700)]) {
            return Some(w);
        }
        if ident_in(v, &["bolder"]) {
            return Some(if parent < 350 { 400 } else if parent < 550 { 700 } else { 900 });
        }
        if ident_in(v, &["lighter"]) {
            return Some(if parent < 550 { 100 } else if parent < 750 { 400 } else { 700 });
        }
        let n = parse_number(single(v)?, &self.ctx)?;
        (1.0..=1000.0).contains(&n).then_some(n.round() as u16)
    }

    /// Copies one property from `src`: the parent (`inherit`) or the initial style.
    pub(crate) fn copy_from(&mut self, id: PropId, src: &ComputedStyle, inherit: bool) {
        use PropId as P;
        let (si, sb) = (&src.inherited, &src.box_style);
        match id {
            P::Color => { self.bx.inherits_color = inherit; set_inh!(self, color, si.color); }
            P::FontFamily => set_inh!(self, font_family, si.font_family.clone()),
            P::FontSize => { self.bx.inherits_font_size = inherit; set_inh!(self, font_size, si.font_size); }
            P::FontWeight => set_inh!(self, font_weight, si.font_weight),
            P::FontStyle => set_inh!(self, font_italic, si.font_italic),
            P::LineHeight => set_inh!(self, line_height, si.line_height),
            P::TextAlign => set_inh!(self, text_align, si.text_align),
            P::WhiteSpace => set_inh!(self, white_space, si.white_space),
            P::TextTransform => set_inh!(self, text_transform, si.text_transform),
            P::TextIndent => set_inh!(self, text_indent, si.text_indent.clone()),
            P::OverflowWrap => set_inh!(self, overflow_wrap, si.overflow_wrap),
            P::WordBreak => set_inh!(self, word_break, si.word_break),
            P::Visibility => set_inh!(self, visibility, si.visibility),
            P::Cursor => set_inh!(self, cursor, si.cursor),
            P::PointerEvents => set_inh!(self, pointer_events, si.pointer_events),
            P::ListStyleType => set_inh!(self, list_style_type, si.list_style_type),
            P::BorderCollapse => set_inh!(self, border_collapse, si.border_collapse),
            P::BorderSpacingH => set_inh!(self, border_spacing_h, si.border_spacing_h),
            P::BorderSpacingV => set_inh!(self, border_spacing_v, si.border_spacing_v),
            P::Direction => set_inh!(self, direction, si.direction),
            P::Display => (self.bx.display, self.bx.legacy_box) = (sb.display, sb.legacy_box),
            P::Position => self.bx.position = sb.position,
            P::Float => self.bx.float = sb.float,
            P::Clear => self.bx.clear = sb.clear,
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
                self.border_width[i] = if inherit { edge(&sb.border_width, i) } else { 3.0 };
            }
            P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
                let i = id as usize - P::BorderTopStyle as usize;
                self.bx.border_style[i] = sb.border_style[i];
            }
            P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor | P::BorderLeftColor => {
                let i = id as usize - P::BorderTopColor as usize;
                self.border_color[i] = inherit.then_some(sb.border_color[i]);
            }
            P::BorderTopLeftRadius
            | P::BorderTopRightRadius
            | P::BorderBottomRightRadius
            | P::BorderBottomLeftRadius => {
                let i = id as usize - P::BorderTopLeftRadius as usize;
                self.bx.border_radius[i] = sb.border_radius[i].clone();
            }
            P::Top | P::Right | P::Bottom | P::Left => {
                let i = id as usize - P::Top as usize;
                *self.bx.inset.side_mut(i) = sb.inset.side(i).clone();
            }
            P::ZIndex => self.bx.z_index = sb.z_index,
            P::Opacity => self.bx.opacity = sb.opacity,
            P::OverflowX => self.bx.overflow_x = sb.overflow_x,
            P::OverflowY => self.bx.overflow_y = sb.overflow_y,
            P::BackgroundColor => self.bx.background_color = sb.background_color,
            P::BackgroundImage => self.bx.background_images = sb.background_images.clone(),
            P::BackgroundSize => self.bx.background_sizes = sb.background_sizes.clone(),
            P::BackgroundPosition => self.bx.background_positions = sb.background_positions.clone(),
            P::BackgroundRepeat => self.bx.background_repeats = sb.background_repeats.clone(),
            P::BackgroundOrigin => self.bx.background_origins = sb.background_origins.clone(),
            P::ObjectFit => self.bx.object_fit = sb.object_fit,
            P::ObjectPosition => self.bx.object_position = sb.object_position.clone(),
            P::TextOverflow => self.bx.text_overflow = sb.text_overflow,
            P::Isolation => self.bx.isolation = sb.isolation,
            P::OutlineWidth => self.outline_width = if inherit { sb.outline_width } else { 3.0 },
            P::OutlineStyle => (self.bx.outline_style, self.bx.outline_auto) = (sb.outline_style, sb.outline_auto),
            P::OutlineColor => self.outline_color = inherit.then_some(sb.outline_color),
            P::OutlineOffset => self.bx.outline_offset = sb.outline_offset,
            P::BoxShadow => self.bx.box_shadow = sb.box_shadow.clone(),
            P::FlexDirection => self.bx.flex_direction = sb.flex_direction,
            P::FlexWrap => self.bx.flex_wrap = sb.flex_wrap,
            P::JustifyContent => {
                self.bx.justify_content = sb.justify_content;
                self.bx.justify_content_stretch = sb.justify_content_stretch;
            }
            P::AlignItems => self.bx.align_items = sb.align_items,
            P::AlignSelf => self.bx.align_self = sb.align_self,
            P::AlignContent => self.bx.align_content = sb.align_content,
            P::FlexGrow => self.bx.flex_grow = sb.flex_grow,
            P::FlexShrink => self.bx.flex_shrink = sb.flex_shrink,
            P::FlexBasis => self.bx.flex_basis = sb.flex_basis.clone(),
            P::Order => self.bx.order = sb.order,
            P::RowGap => self.bx.row_gap = sb.row_gap.clone(),
            P::ColumnGap => self.bx.column_gap = sb.column_gap.clone(),
            P::VerticalAlign => self.bx.vertical_align = sb.vertical_align,
            P::TextDecorationLine => self.bx.text_decoration_line = sb.text_decoration_line,
            P::TextDecorationColor => self.bx.text_decoration_color = sb.text_decoration_color,
            P::GridTemplateColumns => self.bx.grid_template_columns = sb.grid_template_columns.clone(),
            P::GridTemplateRows => self.bx.grid_template_rows = sb.grid_template_rows.clone(),
            P::GridAutoColumns => self.bx.grid_auto_columns = sb.grid_auto_columns.clone(),
            P::GridAutoRows => self.bx.grid_auto_rows = sb.grid_auto_rows.clone(),
            P::GridAutoFlow => self.bx.grid_auto_flow = sb.grid_auto_flow,
            P::GridColumnStart => self.bx.grid_column_start = sb.grid_column_start.clone(),
            P::GridColumnEnd => self.bx.grid_column_end = sb.grid_column_end.clone(),
            P::GridRowStart => self.bx.grid_row_start = sb.grid_row_start.clone(),
            P::GridRowEnd => self.bx.grid_row_end = sb.grid_row_end.clone(),
            P::JustifyItems => self.bx.justify_items = sb.justify_items,
            P::JustifySelf => self.bx.justify_self = sb.justify_self,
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
            P::TextWrap => set_inh!(self, text_wrap, si.text_wrap),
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
            P::ClipPath => self.bx.clip_path = sb.clip_path.clone(),
            P::Filter => self.bx.filter = sb.filter.clone(),
            P::BackdropFilter => self.bx.backdrop_filter = sb.backdrop_filter.clone(),
            P::ContainerType => self.bx.container_type = sb.container_type,
            P::ContainerName => self.bx.container_names = sb.container_names.clone(),
            P::CounterReset => self.bx.counter_reset = sb.counter_reset.clone(),
            P::CounterIncrement => self.bx.counter_increment = sb.counter_increment.clone(),
            P::CounterSet => self.bx.counter_set = sb.counter_set.clone(),
            P::TextDecorationStyle => self.bx.text_decoration_style = sb.text_decoration_style,
            P::TextDecorationThickness => self.bx.text_decoration_thickness = sb.text_decoration_thickness.clone(),
            P::TextUnderlineOffset => self.bx.text_underline_offset = sb.text_underline_offset,
        }
    }

}

/// A declaration as the cascade stores it.
pub(crate) enum Prepared {
    Longhand(PropId, Vec<Token>),
    Custom(String, Arc<Vec<Token>>),
    /// A property whose value holds `var()`: substituted and expanded per element.
    WithVar(String, Vec<Token>),
}

#[derive(Default)]
pub(crate) struct Block {
    pub(crate) normal: Vec<Prepared>,
    pub(crate) important: Vec<Prepared>,
}

pub(crate) fn prepare_block(decls: &[Declaration]) -> Block {
    let mut block = Block::default();
    let mut tmp = Vec::new();
    for d in decls {
        let list = if d.important { &mut block.important } else { &mut block.normal };
        if d.name.starts_with("--") {
            list.push(Prepared::Custom(d.name.clone(), Arc::new(d.value.clone())));
        } else if contains_var(&d.value) {
            if is_supported_property(&d.name) {
                list.push(Prepared::WithVar(d.name.clone(), d.value.clone()));
            }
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
            list.extend(tmp.drain(..).map(|(id, v)| Prepared::Longhand(id, v)));
        }
    }
    block
}

/// The custom properties of an element whose parent has `parent`. Registered names take their
/// initial value and their inheritance first (`Registry::base`), so a `var()` in a declared
/// value never reads a parent's value of a name that does not inherit.
pub(crate) fn custom_properties<'p>(seq: impl Iterator<Item = &'p Prepared>, parent: &Arc<CustomProperties>, registry: &Registry) -> Arc<CustomProperties> {
    let base = &registry.base(parent);
    let mut declared: Option<HashMap<String, Arc<Vec<Token>>>> = None;
    for p in seq {
        if let Prepared::Custom(name, tokens) = p {
            declared.get_or_insert_with(HashMap::new).insert(name.clone(), tokens.clone());
        }
    }
    match declared {
        None => base.clone(),
        Some(declared) => {
            let mut resolver = VarResolver {
                base,
                parent,
                registry,
                declared: &declared,
                done: HashMap::new(),
                visiting: Vec::new(),
                cyclic: Vec::new(),
            };
            let mut map: CustomProperties = (**base).clone();
            for name in declared.keys() {
                match resolver.resolve(name) {
                    Some(v) => map.insert(name.clone(), v),
                    None => map.remove(name),
                };
            }
            Arc::new(map)
        }
    }
}

/// Resolves the custom properties an element declares, with a cycle guard.
struct VarResolver<'a> {
    /// What a name computes to without a declaration, and with `unset`.
    base: &'a CustomProperties,
    /// The parent's values: what `inherit` takes, whatever the registration.
    parent: &'a CustomProperties,
    registry: &'a Registry,
    declared: &'a HashMap<String, Arc<Vec<Token>>>,
    done: HashMap<String, Option<Arc<Vec<Token>>>>,
    visiting: Vec<String>,
    /// Names found on a reference cycle; they compute to no value.
    cyclic: Vec<String>,
}

impl<'a> VarResolver<'a> {
    fn resolve(&mut self, name: &str) -> Option<Arc<Vec<Token>>> {
        if let Some(r) = self.done.get(name) {
            return r.clone();
        }
        let declared = self.declared;
        let Some(raw) = declared.get(name) else {
            return self.base.get(name).cloned();
        };
        let rule = self.registry.get(name);
        let initial = || rule.and_then(|rule| rule.initial.clone());
        // `initial` is the registered initial value, or the guaranteed-invalid value.
        match comp_ident(trim(raw)).map(str::to_ascii_lowercase).as_deref() {
            Some("initial") => return initial(),
            Some("inherit") => return self.parent.get(name).cloned().or_else(initial),
            Some("unset" | "revert" | "revert-layer") => return self.base.get(name).cloned(),
            _ => {}
        }
        if let Some(at) = self.visiting.iter().position(|n| n == name) {
            let on_cycle: Vec<String> = self.visiting[at..].to_vec();
            for n in on_cycle {
                if !self.cyclic.contains(&n) {
                    self.cyclic.push(n);
                }
            }
            return None;
        }
        let result = if contains_var(raw) {
            self.visiting.push(name.to_string());
            let substituted = substitute_vars(raw, &mut |n| self.resolve(n), 0);
            self.visiting.pop();
            if self.cyclic.iter().any(|n| n == name) {
                None
            } else {
                substituted.map(|v| Arc::new(trim(&v).to_vec()))
            }
        } else {
            Some(raw.clone())
        };
        // A registered value that fails its syntax is invalid at computed-value time: as if
        // `unset` (CSS Variables 1 §3.1). So is a registered name on a cycle.
        let result = match rule {
            Some(rule) => result.filter(|v| crate::registered::matches_syntax(&rule.syntax, v)).or_else(|| self.base.get(name).cloned()),
            None => result,
        };
        self.done.insert(name.to_string(), result.clone());
        result
    }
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
