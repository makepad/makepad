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

fn is_border_width(c: &[Token]) -> bool {
    match c {
        [Token::Dimension { .. }] => true,
        [Token::Number { value, .. }] => *value == 0.0,
        [Token::Function(name), ..] => {
            crate::calc::is_math_function(name)
        }
        _ => ident_in(c, &["thin", "medium", "thick", "hairline"]),
    }
}

/// One to four values assigned to four sides, in the order of `ids`.
fn four_sides(comps: &[&[Token]], ids: &[PropId], out: &mut Vec<Longhand>) -> bool {
    let Some(sides) = expand_quad(comps.iter().copied()) else { return false };
    out.extend(ids.iter().copied().zip(sides.map(<[Token]>::to_vec)));
    true
}

/// One or two values assigned to the two properties of `ids`.
pub(crate) fn two_values<Id: Copy>(comps: &[&[Token]], ids: &[Id], out: &mut Vec<(Id, Vec<Token>)>) -> bool {
    if comps.is_empty() || comps.len() > 2 || ids.len() != 2 {
        return false;
    }
    out.push((ids[0], comps[0].to_vec()));
    out.push((ids[1], comps[comps.len() - 1].to_vec()));
    true
}

pub(crate) fn expand_border<Id: Copy>(
    comps: &[&[Token]],
    ids: &[Id],
    out: &mut Vec<(Id, Vec<Token>)>,
) -> bool {
    let (mut width, mut style, mut color) = (None, None, None);
    for c in comps {
        if style.is_none() && crate::prepared_fast::line_style(c, false).is_some() {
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
    // A lone auto sets the style. An explicit style leaves auto for the colour.
    let explicit_style = comps.iter().any(|c| crate::prepared_fast::line_style(c, true).is_some_and(|(s, _)| s != "auto"));
    for c in comps {
        let slot = if ident_in(c, &["auto"]) && (explicit_style || style.is_some()) {
            &mut color
        } else if crate::prepared_fast::line_style(c, true).is_some() {
            &mut style
        } else if is_border_width(c) {
            &mut width
        } else if ident_in(c, &["currentcolor"]) || parse_color(c, Color::BLACK).is_some() {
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
    if name.starts_with("page-break-") {
        let v = trim(value);
        let between = ids[0] != P::BreakInside;
        if between && ident_in(v, &["always"]) {
            out.push((ids[0], ident_tok("page")));
        } else if ident_in(v, &["auto", "avoid"]) || between && ident_in(v, &["left", "right"]) || crate::attr::contains_subst(v) {
            out.push((ids[0], v.to_vec()));
        } else {
            return false;
        }
        return true;
    }
    if matches!(name, "background" | "mask") {
        return crate::bg_parse::expand_layers(value, name == "mask", out).is_some();
    }
    if let Some(ok) = crate::gaps_props::expand(name, value, out) {
        return ok;
    }
    if let Some(ok) = crate::fonts_props::expand(name, value, out) {
        return ok;
    }
    if let Some(ok) = crate::corner_props::expand(name, value, out) {
        return ok;
    }
    if let Some(ok) = crate::motion_props::expand(name, value, out) {
        return ok;
    }
    let comps = split_components(value);
    if comps.is_empty() {
        return false;
    }
    match name {
        "margin" | "padding" | "inset" | "border-width" | "border-style" | "border-color" | "scroll-margin" | "scroll-padding" => {
            four_sides(&comps, ids, out)
        }
        "all" => false,
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" | "border-inline" | "border-block" => {
            let sides = ids.strip_suffix(&crate::mask_border::BORDER_LONGHANDS).unwrap_or(ids);
            if !expand_border(&comps, sides, out) {
                return false;
            }
            // `border` also resets `border-image` (CSS Backgrounds 3 §4.4).
            for (&id, initial) in ids[sides.len()..].iter().zip(crate::mask_border::BORDER_INITIAL) {
                out.push((id, crate::tokenizer::tokenize(initial)));
            }
            true
        }
        "outline" => expand_outline(&comps, out),
        "transition" => crate::anim::expand_transition(value,out),
        "animation" => crate::anim::expand_animation(value,out),
        "background-position" => crate::bg_parse::expand_background_position(value, out),
        "mask-border" => crate::mask_border::expand(value, out, false),
        "border-image" => crate::mask_border::expand(value, out, true),
        "flex" => expand_flex(&comps, out),
        "flex-flow" => crate::extra_props::expand_flex_flow(&comps, out),
        "text-decoration" => crate::text_props::expand_text_decoration(&comps, out),
        "text-emphasis" => crate::decor_props::expand_text_emphasis(&comps, out),
        "container" => crate::container::expand_container(value, out),
        "list-style" => crate::counters::expand_list_style(&comps, out),
        "grid-column" | "grid-row" | "grid-area" => {
            let mut lines = [None; 4];
            for (i, part) in value.split(|token| *token == Token::Delim('/')).map(trim).enumerate() {
                if i == ids.len() { return false; }
                let Some(line) = crate::layout_props::grid_line(part) else { return false };
                lines[i] = Some((part, line.is_bare_name()));
            }
            for (i, &id) in ids.iter().enumerate() {
                if lines[i].is_none() {
                    lines[i] = lines[crate::grid_tracks::placement_source(i)].filter(|(_, named)| *named);
                }
                let value = lines[i].map_or_else(|| ident_tok("auto"), |(part, _)| part.to_vec());
                out.push((id, value));
            }
            true
        }
        "grid-template" => crate::grid_shorthand::expand_grid_template(value, out),
        "grid" => crate::grid_shorthand::expand_grid(value, out),
        "grid-lanes" => crate::grid_shorthand::expand_grid_lanes(value, out),
        "place-content" | "place-items" | "place-self" => crate::align::expand_place(name, &comps, out),
        "white-space" => crate::extra_props::expand_white_space(&comps, out),
        "text-wrap" => crate::extra_props::expand_text_wrap(&comps, out),
        "contain-intrinsic-size" | "text-spacing" | "columns" | "position-try" | "text-box" | "block-step" | "marker" | "-webkit-text-stroke" | "animation-range" => {
            crate::props_ext::expand_shorthand(name, &comps, out) == Some(true)
        }
        _ => two_values(&comps, ids, out),
    }
}
