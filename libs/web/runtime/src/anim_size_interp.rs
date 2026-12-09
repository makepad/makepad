//! `animation-composition` / `transition-behavior` parsing and the sizing
//! interpolation helpers: `calc-size()` bases and `interpolate-size`
//! (CSS Values 5 §3.4, CSS Sizing 4 §7), split from `anim_extra.rs`.
#![forbid(unsafe_code)]

use super::ext_prop;
use crate::anim_interp::{mix_lp, mix_view_box, positive};
use makepad_web_css::tokenizer::serialize;
use makepad_web_css::{parse_inline_style, CalcNode, ComputedStyle, Declaration, LengthOrAuto, LengthPercentage, PropId};
use std::sync::Arc;
use makepad_web_dom::{Dom, NodeId};
use PropId as P;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompositeOp {
    #[default]
    Replace,
    Add,
    Accumulate,
}

pub(crate) fn parse_composite_str(s: &str) -> Option<CompositeOp> {
    match s.trim().to_ascii_lowercase().as_str() {
        "replace" => Some(CompositeOp::Replace),
        "add" => Some(CompositeOp::Add),
        "accumulate" => Some(CompositeOp::Accumulate),
        _ => None,
    }
}

pub(crate) fn validate_extra_prop(name: &str, value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    if matches!(lower.as_str(), "initial" | "inherit" | "unset" | "revert" | "revert-layer")
        || lower.contains("var(")
    {
        return matches!(name, "transition-behavior" | "animation-composition");
    }
    match name {
        "transition-behavior" => v.split(',').all(|part| {
            matches!(part.trim().to_ascii_lowercase().as_str(), "normal" | "allow-discrete")
        }),
        "animation-composition" => v.split(',').all(|part| parse_composite_str(part).is_some()),
        _ => false,
    }
}

pub(crate) fn inline_extra_value(dom: &Dom, node: NodeId, prop: &str) -> Option<String> {
    let style = dom.get_attr(node, "style")?;
    let decls = parse_inline_style(style);
    decls.iter().rev()
        .find(|d| d.name.eq_ignore_ascii_case(prop))
        .map(|d| serialize(&d.value).trim().to_string())
}

pub(crate) fn computed_extra_prop(dom: &Dom, node: NodeId, key: &str) -> Option<String> {
    match key {
        "transition-behavior" => {
            let list = parse_transition_behaviors(dom, node);
            if list.is_empty() {
                Some("normal".into())
            } else {
                Some(list.into_iter().map(|b| if b { "allow-discrete" } else { "normal" }).collect::<Vec<_>>().join(", "))
            }
        }
        "animation-composition" => {
            let list = parse_animation_compositions(dom, node);
            if list.is_empty() {
                Some("replace".into())
            } else {
                Some(list.into_iter().map(|c| match c {
                    CompositeOp::Replace => "replace",
                    CompositeOp::Add => "add",
                    CompositeOp::Accumulate => "accumulate",
                }).collect::<Vec<_>>().join(", "))
            }
        }
        _ => None,
    }
}

pub(crate) fn parse_transition_behaviors(dom: &Dom, node: NodeId) -> Vec<bool> {
    let Some(val) = inline_extra_value(dom, node, "transition-behavior") else { return Vec::new() };
    let mut out = Vec::new();
    for part in val.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "allow-discrete" => out.push(true),
            "normal" => out.push(false),
            _ => return Vec::new(),
        }
    }
    out
}

pub(crate) fn parse_animation_compositions(dom: &Dom, node: NodeId) -> Vec<CompositeOp> {
    let Some(val) = inline_extra_value(dom, node, "animation-composition") else { return Vec::new() };
    let mut out = Vec::new();
    for part in val.split(',') {
        let Some(op) = parse_composite_str(part) else { return Vec::new() };
        out.push(op);
    }
    out
}

pub(crate) fn keyframe_composite(decls: &[Declaration]) -> Option<CompositeOp> {
    decls.iter().rev()
        .filter(|d| !d.important && d.name.eq_ignore_ascii_case("animation-composition"))
        .find_map(|d| parse_composite_str(&serialize(&d.value)))
}

pub(crate) const SIZE_PROPS: [P; 7] = [P::Width, P::Height, P::MinWidth, P::MinHeight, P::MaxWidth, P::MaxHeight, P::FlexBasis];

pub(crate) fn size_pair_needs_basis(id: P, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    ext_prop(a, id).is_some() || ext_prop(b, id).is_some()
        || ![a, b].iter().all(|s| matches!(match id {
            P::Width => &s.box_style.width, P::Height => &s.box_style.height,
            P::MinWidth => &s.box_style.min_width, P::MinHeight => &s.box_style.min_height,
            P::MaxWidth => &s.box_style.max_width, P::MaxHeight => &s.box_style.max_height,
            _ => &s.box_style.flex_basis,
        }, LengthOrAuto::Length(_)))
}

/// The `stretch(<length-percentage>)` lengths of a sizing property's two endpoints, which
/// interpolate like the lengths themselves (CSS Sizing 4 §3.1.1).
pub(crate) fn stretch_pair<'a>(id: P, a: &'a ComputedStyle, b: &'a ComputedStyle)
    -> Option<(&'a makepad_web_css::LengthPercentage, &'a makepad_web_css::LengthPercentage)> {
    match (size_value(&a.box_style, id)?, size_value(&b.box_style, id)?) {
        (LengthOrAuto::Stretch(Some(x)), LengthOrAuto::Stretch(Some(y))) => Some((x, y)),
        _ => None,
    }
}

fn size_value(s: &makepad_web_css::BoxStyle, id: P) -> Option<&LengthOrAuto> {
    Some(match id {
        P::Width => &s.width, P::Height => &s.height, P::MinWidth => &s.min_width, P::MinHeight => &s.min_height,
        P::MaxWidth => &s.max_width, P::MaxHeight => &s.max_height, P::FlexBasis => &s.flex_basis,
        _ => return None,
    })
}

pub(crate) fn mix_sizing_extra(id: P, a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Option<String> {
    if id == P::ObjectViewBox {
        return mix_view_box(ext_prop(a, id)?, ext_prop(b, id)?, p);
    }
    use makepad_web_css::ContainIntrinsicAxis::{AutoLength, Length};
    let width = id == P::ContainIntrinsicWidth;
    let (prefix, x, y) = match (a.box_style.contain_intrinsic(width), b.box_style.contain_intrinsic(width)) {
        (Length(x), Length(y)) => ("", x, y),
        (AutoLength(x), AutoLength(y)) => ("auto ", x, y),
        _ => return None,
    };
    Some(format!("{prefix}{}px", positive(x, y, p)))
}

pub(crate) fn mix_size_opt(a: &LengthOrAuto, b: &LengthOrAuto, p: f32, nonnegative: bool) -> LengthOrAuto {
    match (a, b) {
        (LengthOrAuto::Length(x), LengthOrAuto::Length(y)) => LengthOrAuto::Length(mix_lp(x, y, p, nonnegative)),
        _ => if p < 0.5 { a.clone() } else { b.clone() },
    }
}

pub(crate) fn sample_size_basis(prop: P, a: &ComputedStyle, b: &ComputedStyle, p: f32,
    transition: bool, out: &mut ComputedStyle) -> bool {
    if SIZE_PROPS.contains(&prop) && size_pair_needs_basis(prop, a, b) {
        // A transition uses the after-change `interpolate-size`; an animation's keyframes
        // carry the element's own value (CSS Values 5 §8.1.1).
        let _ = transition;
        if let Some((x, y)) = stretch_pair(prop, a, b) {
            let mixed = LengthOrAuto::Stretch(Some(mix_lp(x, y, p, true)));
            let bs = &mut out.box_style;
            match prop {
                P::Width => bs.width = mixed, P::Height => bs.height = mixed,
                P::MinWidth => bs.min_width = mixed, P::MinHeight => bs.min_height = mixed,
                P::MaxWidth => bs.max_width = mixed, P::MaxHeight => bs.max_height = mixed,
                _ => bs.flex_basis = mixed,
            }
            // The stored text would shadow the interpolated value when serialized.
            if let Some(ext) = bs.ext.as_mut() { ext.set_extra(prop, None); }
            return true;
        }
        let allow = ext_prop(b, P::InterpolateSize) == Some("allow-keywords");
        if let Some(css) = a.interpolate_size_css(prop, b, allow, p) {
            if out.box_style.set_calc_size(prop, &makepad_web_css::tokenize(&css), &Default::default()) { return true; }
        }
        let value = ext_prop(if p < 0.5 { a } else { b }, prop).map(str::to_owned);
        if value.is_some() || out.box_style.ext.is_some() {
            out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, value);
        }
    }
    false
}


/// Adds two sizing values when one is an intrinsic keyword (or a `calc-size()`
/// of one) and the other a length, which `interpolate-size: allow-keywords`
/// makes possible: `fit-content` + `100px` is `calc-size(fit-content, 100px + size)`
/// (CSS Values 5 §8.1.1). Returns `false` when ordinary length addition applies.
pub(crate) fn composite_size_value(id: P, underlying: &ComputedStyle, value: &ComputedStyle, out: &mut ComputedStyle) -> bool {
    if !SIZE_PROPS.contains(&id) || ext_prop(value, P::InterpolateSize) != Some("allow-keywords") {
        return false;
    }
    let css = |s: &ComputedStyle| makepad_web_css::serialize_computed_property(s, None, None, Default::default(), id.name());
    // `(basis, sum)` of a keyword or `calc-size()`, or `None` for a plain length.
    let sized = |c: &str| -> Option<(String, String)> {
        if let Some(inner) = c.strip_prefix("calc-size(").and_then(|r| r.strip_suffix(')')) {
            let (basis, sum) = inner.split_once(", ")?;
            return Some((basis.to_owned(), sum.to_owned()));
        }
        matches!(c, "auto" | "fit-content" | "min-content" | "max-content" | "stretch")
            .then(|| (c.to_owned(), "size".to_owned()))
    };
    let (u, v) = (css(underlying), css(value));
    let (basis, sum, length) = match (sized(&u), sized(&v)) {
        (Some((b, s)), None) if !matches!(v.as_str(), "none" | "normal") => (b, s, v),
        (None, Some((b, s))) if !matches!(u.as_str(), "none" | "normal") => (b, s, u),
        _ => return false,
    };
    let sum = if sum == "size" { format!("{length} + size") } else { format!("({sum}) + {length}") };
    out.box_style.set_calc_size(id, &makepad_web_css::tokenize(&format!("calc-size({basis}, {sum})")), &Default::default())
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    /// Loads `html` into a fresh page and returns what `source` evaluates to.
    fn eval_on(html: &str, source: &str) -> Option<String> {
        let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        })
    }

    #[test]
    fn calc_size_interpolate_and_composite_with_allow_keywords() {
        let html = r#"<!doctype html><style>
            #a, #b, #c { interpolate-size: allow-keywords; }
            #b { max-width: 100px; }
            #c { interpolate-size: numeric-only; }
        </style><div id="a"></div><div id="b"></div><div id="c"></div>"#;
        let source = r#"const at = (id, frames, t, prop) => {
                const e = document.getElementById(id);
                const anim = e.animate(frames, { duration: 1000, fill: 'both' });
                anim.pause(); anim.currentTime = t;
                return getComputedStyle(e)[prop];
            };
            [at('a', [{ minWidth: 'initial' }, { minWidth: '20px' }], 300, 'minWidth'),
             at('b', [{ maxWidth: '100px', composite: 'add' }, { maxWidth: 'fit-content', composite: 'add' }], 500, 'maxWidth'),
             at('c', [{ minWidth: 'initial' }, { minWidth: '20px' }], 300, 'minWidth')].join('|')"#;
        let out = eval_on(html, source).expect("evaluates");
        let parts: Vec<&str> = out.split('|').collect();
        // `initial` resolves to `auto` and interpolates through calc-size() (CSS Values 5 §8.1.1).
        assert_eq!(parts[0].replace(' ', ""), "calc-size(auto,6px+(0.7*size))", "{out}");
        // Adding a length to a keyword keeps the keyword as the calc-size() basis.
        assert!(parts[1].starts_with("calc-size(fit-content, ") && parts[1].contains("100px + size"), "{out}");
        // Without allow-keywords the pair is discrete: at 30% it is still the start value,
        // `auto`, which resolves to `0px` on a box that is not a flex or grid item.
        assert_eq!(parts[2], "0px", "{out}");
    }
}

/// `fit-tolerance` (CSS Grid 3 §grid-lanes): its computed `<length-percentage>` text mixes as
/// one (non-negative); `normal` and `infinite` give `None`, so they flip discretely.
pub(crate) fn mix_fit_tolerance(a: &str, b: &str, p: f32) -> Option<String> {
    lp_text(&mix_lp(&lp_of(a)?, &lp_of(b)?, p, true))
}

/// Reads the computed text of a `<length-percentage>`: `Npx`, `N%` or `calc(N% ± Mpx)`.
fn lp_of(s: &str) -> Option<LengthPercentage> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("px") {
        return v.parse().ok().map(LengthPercentage::Px);
    }
    if let Some(v) = s.strip_suffix('%') {
        return v.parse().ok().map(LengthPercentage::Percent);
    }
    let (percent, rest) = s.strip_prefix("calc(")?.strip_suffix(')')?.split_once("% ")?;
    let (sign, len) = rest.split_at_checked(1)?;
    let px: f32 = len.trim().strip_suffix("px")?.parse().ok()?;
    let px = match sign { "+" => px, "-" => -px, _ => return None };
    Some(LengthPercentage::Calc(Arc::new(CalcNode::Value { px, percent: percent.parse().ok()? })))
}

/// The computed text of a mixed `<length-percentage>`, as the style engine writes it.
fn lp_text(v: &LengthPercentage) -> Option<String> {
    let px = |v: f32| format!("{}px", if v == 0.0 { 0.0 } else { v });
    Some(match v {
        LengthPercentage::Px(v) => px(*v),
        LengthPercentage::Percent(v) => format!("{}%", if *v == 0.0 { 0.0 } else { *v }),
        LengthPercentage::Calc(n) => {
            let n = match &**n {
                CalcNode::Max(v) if v.len() == 2 && matches!(v[1], CalcNode::Value { px: 0.0, percent: 0.0 }) => &v[0],
                n => n,
            };
            match *n {
                CalcNode::Value { px: l, percent } if l == 0.0 && percent != 0.0 => format!("{percent}%"),
                CalcNode::Value { px: l, percent } if l < 0.0 => format!("calc({percent}% - {})", px(-l)),
                CalcNode::Value { px: l, percent } => format!("calc({percent}% + {})", px(l)),
                _ => return None,
            }
        }
    })
}
