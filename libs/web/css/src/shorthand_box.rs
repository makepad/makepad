#![forbid(unsafe_code)]
//! Expand box, flex, grid and font shorthands into validated longhand candidates.
use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use crate::values::*;
use makepad_web_types::Color;

fn number_tok(v: f32) -> Vec<Token> {
    vec![Token::Number { value: v, is_integer: true, has_sign: false }]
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

pub(crate) fn expand_border_logical(
    comps: &[&[Token]],
    ids: &[crate::logical::LogicalProp; 3],
    out: &mut Vec<(crate::logical::LogicalProp, Vec<Token>)>,
) -> bool {
    let mut tmp = Vec::with_capacity(3);
    if !expand_border(comps, &[PropId::BorderLeftWidth, PropId::BorderLeftStyle, PropId::BorderLeftColor], &mut tmp) {
        return false;
    }
    out.extend(ids.iter().copied().zip(tmp.into_iter().map(|(_, v)| v)));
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

const OUTLINE_STYLES: &[&str] = &[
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
        let ctx = LengthCtx::default();
        for c in comps {
            if matches!(c, [Token::Number { value, .. }] if *value < 0.0) {
                return false;
            }
            let is_zero_num = matches!(c, [Token::Number { value, .. }] if *value == 0.0);
            let number = matches!(c, [Token::Number { .. }])
                || (matches!(c.first(), Some(Token::Function(_))) && crate::calc::parse_number(c, &ctx).is_some());
            if number && grow.is_none() {
                grow = Some(c.to_vec());
                after_grow = true;
            } else if number && shrink.is_none() && after_grow {
                shrink = Some(c.to_vec());
                after_grow = false;
            } else if (!number || is_zero_num) && basis.is_none() {
                basis = Some(if is_zero_num { vec![Token::Dimension { value: 0.0, unit: "px".into(), is_integer: true, has_sign: false }] } else { c.to_vec() });
                after_grow = false;
            } else {
                return false;
            }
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
        } else if ident_in(c, &["bold", "bolder", "lighter"])
            // A number is a weight only in `1..=1000`: a unitless `0` begins
            // the required size, and other numbers stay invalid sizes.
            || matches!(c, [Token::Number { value, .. }] if (1.0..=1000.0).contains(value))
        {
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
    if name.eq_ignore_ascii_case("-webkit-mask-composite") {
        let mapped: Vec<Token> = value.iter().map(|t| match t {
            Token::Ident(w) if w.eq_ignore_ascii_case("source-over") => Token::Ident("add".into()),
            Token::Ident(w) if w.eq_ignore_ascii_case("source-in") => Token::Ident("intersect".into()),
            Token::Ident(w) if w.eq_ignore_ascii_case("source-out") => Token::Ident("subtract".into()),
            Token::Ident(w) if w.eq_ignore_ascii_case("xor") => Token::Ident("exclude".into()),
            other => other.clone(),
        }).collect();
        out.push((P::MaskComposite, mapped));
        return true;
    }
    let name = canonical_property(name);
    if name == "-webkit-line-clamp" {
        let v = trim(value);
        // CSS Overflow 4 §5.4: the legacy shorthand also sets `max-lines`.
        let (continuation, ellipsis, lines) = if is_css_wide_tokens(v) {
            (v.to_vec(), v.to_vec(), v.to_vec())
        } else if ident_in(v, &["none"]) {
            (ident_tok("normal"), ident_tok("no-ellipsis"), ident_tok("auto"))
        } else if matches!(v, [Token::Number { value, is_integer: true, .. }] if *value >= 1.0) {
            (ident_tok("-webkit-legacy"), ident_tok("ellipsis"), v.to_vec())
        } else {
            return false;
        };
        out.extend([(P::WebkitLineClamp, v.to_vec()), (P::Continue, continuation), (P::BlockEllipsis, ellipsis), (P::MaxLines, lines)]);
        return true;
    }
    if let Some(id) = PropId::from_name(name) {
        out.push((id, value.to_vec()));
        return true;
    }
    let Some(ids) = shorthand_longhands(name) else {
        return false;
    };
    if is_css_wide_tokens(value) {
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
        "background-position" => crate::bg_parse::expand_background_position(value, out),
        "mask" => crate::bg_parse::expand_mask(value, out),
        "mask-border" => crate::mask_border::expand(value, out),
        "flex" => expand_flex(&comps, out),
        "flex-flow" => crate::extra_props::expand_flex_flow(&comps, out),
        "font" => expand_font(&comps, out),
        "text-decoration" => crate::text_props::expand_text_decoration(&comps, out),
        "container" => crate::container::expand_container(value, out),
        "list-style" => crate::counters::expand_list_style(&comps, out),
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
        "grid-template" => crate::grid_shorthand::expand_grid_template(value, out),
        "grid" => crate::grid_shorthand::expand_grid(value, out),
        "grid-lanes" => crate::grid_shorthand::expand_grid_lanes(value, out),
        "place-content" | "place-items" | "place-self" => crate::align::expand_place(name, &comps, out),
        "white-space" => crate::extra_props::expand_white_space(&comps, out),
        "text-wrap" => crate::extra_props::expand_text_wrap(&comps, out),
        "contain-intrinsic-size" | "text-spacing" | "columns" | "column-rule" => {
            crate::props_ext::expand_shorthand(name, &comps, out) == Some(true)
        }
        _ => two_values(&comps, ids, out),
    }
}
