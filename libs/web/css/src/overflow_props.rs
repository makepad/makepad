#![forbid(unsafe_code)]
//! CSS Overflow 4 §5 line clamping: the `max-lines` longhand and the
//! `line-clamp` grammar with its canonical serialization.
//!
//! `line-clamp: none | [<integer [1,∞]> || auto || <'block-ellipsis'>] -webkit-legacy?`
//! where `block-ellipsis` is `no-ellipsis | ellipsis | <string>`. Cost: one pass
//! over the value's components; no allocation beyond the parsed string.

use crate::props_ext::Val;
use crate::tokenizer::{serialize, Token};
use crate::values::LengthCtx;

/// The `block-ellipsis` part of a `line-clamp` value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ClampEllipsis {
    /// `ellipsis`, also the value when the part is omitted.
    Ellipsis,
    NoEllipsis,
    Text(String),
}

/// A parsed `line-clamp` value other than `none`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClampSpec {
    pub(crate) lines: Option<u32>,
    pub(crate) auto: bool,
    pub(crate) ellipsis: ClampEllipsis,
    pub(crate) legacy: bool,
}

/// `<integer [1,∞]>`: a literal integer token, or a math function that
/// resolves to a number (rounded to the nearest integer and clamped into
/// range, as css-values-4 §10.9 requires of calc() in integer slots).
fn positive_integer(c: &[Token]) -> Option<u32> {
    match c {
        [Token::Number { value, is_integer: true, .. }] if *value >= 1.0 => Some(*value as u32),
        [Token::Function(_), ..] => {
            let n = crate::calc::parse_integer(c, &LengthCtx::default())?;
            Some(n.max(1) as u32)
        }
        _ => None,
    }
}

fn ident<'a>(c: &'a [Token]) -> Option<&'a str> {
    match c {
        [Token::Ident(w)] => Some(w.as_str()),
        _ => None,
    }
}

/// `Some(None)` is `none`; `None` is an invalid value.
pub(crate) fn parse_line_clamp_spec(v: &[Token]) -> Option<Option<ClampSpec>> {
    let comps = crate::values::split_components(v);
    if let [one] = comps.as_slice() {
        if ident(one).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
            return Some(None);
        }
    }
    let (mut body, mut legacy) = (comps.as_slice(), false);
    if let [rest @ .., last] = body {
        if ident(last).is_some_and(|w| w.eq_ignore_ascii_case("-webkit-legacy")) {
            (body, legacy) = (rest, true);
        }
    }
    if body.is_empty() {
        return None;
    }
    let (mut lines, mut auto, mut ellipsis) = (None, false, None);
    for c in body {
        if let Some(n) = positive_integer(c) {
            if lines.replace(n).is_some() { return None; }
            continue;
        }
        let part = match (ident(c).map(str::to_ascii_lowercase).as_deref(), c) {
            (Some("auto"), _) => {
                if std::mem::replace(&mut auto, true) { return None; }
                continue;
            }
            (Some("ellipsis"), _) => ClampEllipsis::Ellipsis,
            (Some("no-ellipsis"), _) => ClampEllipsis::NoEllipsis,
            (None, [Token::String(s)]) => ClampEllipsis::Text(s.to_string()),
            _ => return None,
        };
        if ellipsis.replace(part).is_some() { return None; }
    }
    Some(Some(ClampSpec { lines, auto, ellipsis: ellipsis.unwrap_or(ClampEllipsis::Ellipsis), legacy }))
}

/// The canonical (shortest) serialization: the count, `auto` when given or
/// implied (no count outside `-webkit-legacy`), a non-default ellipsis, then
/// `-webkit-legacy`.
pub(crate) fn serialize_line_clamp(spec: Option<&ClampSpec>) -> String {
    let Some(s) = spec else { return "none".into() };
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if let Some(n) = s.lines {
        parts.push(n.to_string());
    }
    if s.auto || (s.lines.is_none() && !s.legacy) {
        parts.push("auto".into());
    }
    match &s.ellipsis {
        ClampEllipsis::Ellipsis => {}
        ClampEllipsis::NoEllipsis => parts.push("no-ellipsis".into()),
        ClampEllipsis::Text(t) => parts.push(crate::tokenizer::quoted_string(t)),
    }
    if s.legacy {
        parts.push("-webkit-legacy".into());
    }
    parts.join(" ")
}

/// Specified serialization of `line-clamp` for `el.style`.
pub(crate) fn serialize_specified_line_clamp(v: &[Token]) -> Option<String> {
    parse_line_clamp_spec(v).map(|s| serialize_line_clamp(s.as_ref()))
}

/// `max-lines: <integer [1,∞]> || auto` (CSS Overflow 4 §5.3); not inherited.
pub(crate) fn max_lines(c: &[&[Token]], _ctx: &LengthCtx) -> Option<Val> {
    let (mut lines, mut auto) = (None, false);
    let mut spec = Vec::new();
    for comp in c {
        if let Some(n) = positive_integer(comp) {
            if lines.replace(n).is_some() { return None; }
            spec.insert(0, serialize(comp));
        } else if ident(comp).is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            if std::mem::replace(&mut auto, true) { return None; }
        } else {
            return None;
        }
    }
    let comp = match (lines, auto) {
        (Some(n), true) => format!("{n} auto"),
        (Some(n), false) => n.to_string(),
        (None, true) => "auto".into(),
        (None, false) => return None,
    };
    if auto && lines.is_some() { spec.push("auto".into()); }
    let spec = if spec.is_empty() { comp.clone() } else { spec.join(" ") };
    Some(Val { spec, comp })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenize;

    fn clamp(css: &str) -> Option<String> {
        serialize_specified_line_clamp(&tokenize(css))
    }

    #[test]
    fn background_position_axes_preserve_single_logical_keywords() {
        let engine = crate::StyleEngine::new();
        let style = |decl: &str| engine.compute_style(crate::ua::tests::El("div"), None, &crate::parse_inline_style(decl), Default::default());
        for (axis, values) in [("x", ["x-start", "x-end", "left", "right"]), ("y", ["y-start", "y-end", "top", "bottom"])] {
            let prop = format!("background-position-{axis}");
            let get = |css: &str| crate::serialize_computed_property(&style(css), None, None, Default::default(), &prop);
            for (value, want) in values.iter().zip([values[0], values[1], "0%", "100%"]).chain([(&"center", "50%")]) {
                assert_eq!(get(&format!("{prop}:{value}")), want);
            }
            assert_eq!(get(&format!("{prop}:1px,{},{}", values[0], values[1])), "1px, 0%, 100%");
            assert_eq!(get(&format!("{prop}:{};background:none", values[1])), "0%");
        }
    }

    #[test]
    fn bg_position_x_y_and_max_lines_shorthand_roundtrip() {
        use crate::cssom::get_inline_property as get;
        // `background-position` splits into one horizontal and one vertical list.
        let style = "background-position: top 10px right, 5% center";
        assert_eq!(get(style, "background-position-x"), "right, 5%");
        assert_eq!(get(style, "background-position-y"), "top 10px, center");
        assert_eq!(get("background-position-x: right 10px; background-position-y: 20%", "background-position"), "right 10px top 20%",
            "an edge offset anchors the other axis' bare offset");
        assert_eq!(get("background-position-x: 1px; background-position-y: bottom 2px", "background-position"), "left 1px bottom 2px");
        assert_eq!(get("background-position-x: left, right; background-position-y: top", "background-position"), "", "unequal lists do not pair");
        assert_eq!(get("background: none; background-position-x: right 10px", "background"), "right 10px top 0%");
        assert_eq!(get("background-position-x: calc(10px - 0.5em), left -20%", "background-position-x"), "calc(-0.5em + 10px), left -20%");
        for bad in ["top", "center 10px", "20% left", "left, center right"] {
            assert!(crate::validate_declaration("background-position-x", bad).is_none(), "background-position-x: {bad}");
        }
        assert!(crate::validate_declaration("background-position-y", "x-start").is_none());
        // Computed: unequal lists pair over their least common multiple and read back as set.
        let mut s = crate::ComputedStyle::default();
        let px = crate::LengthPercentage::Px;
        s.box_style.set_bg_position_axis(false, vec![px(1.0), px(2.0)]);
        s.box_style.set_bg_position_axis(true, vec![px(3.0), px(4.0), px(5.0)]);
        let computed = |s: &crate::ComputedStyle, p| crate::serialize_computed_property(s, None, None, Default::default(), p);
        assert_eq!(computed(&s, "background-position-x"), "1px, 2px");
        assert_eq!(computed(&s, "background-position-y"), "3px, 4px, 5px");
        assert_eq!(s.box_style.paint.background_positions.len(), 6, "layers pair over lcm(2, 3)");
        assert_eq!(s.box_style.paint.background_positions[5], crate::BackgroundPosition { x: px(2.0), y: px(5.0) });
        s.box_style.set_bg_position_axis(true, vec![px(7.0), px(8.0)]);
        assert!(s.box_style.ext.as_ref().is_none_or(|e| e.bg_pos_x.is_none() && e.bg_pos_y.is_none()), "equal lists keep no side lists");
        assert_eq!(computed(&s, "background-position"), "1px 7px, 2px 8px");

        for (css, want) in [
            ("none", "none"), ("6", "6"), ("auto", "auto"), ("ellipsis", "auto"),
            ("\" etc. \"", "auto \" etc. \""), ("8 ellipsis", "8"), ("no-ellipsis 10", "10 no-ellipsis"),
            ("auto 11", "11 auto"), ("ellipsis auto 3", "3 auto"), ("no-ellipsis -webkit-legacy", "no-ellipsis -webkit-legacy"),
            ("3 ellipsis auto -webkit-legacy", "3 auto -webkit-legacy"), ("1 -webkit-legacy", "1 -webkit-legacy"),
        ] {
            assert_eq!(clamp(css).as_deref(), Some(want), "line-clamp: {css}");
        }
        for bad in ["0", "-5", "none 2", "3 none", "-webkit-legacy", "0 -webkit-legacy", "auto auto", "1 2"] {
            assert_eq!(clamp(bad), None, "line-clamp: {bad} is invalid");
        }
        let lines = |css: &str| {
            let toks = tokenize(css);
            max_lines(&crate::values::split_components(&toks), &LengthCtx::default()).map(|v| v.spec)
        };
        assert_eq!(lines("auto 8").as_deref(), Some("8 auto"));
        assert_eq!(lines("6").as_deref(), Some("6"));
        for bad in ["none", "0", "auto auto", "1 none", "3 4"] {
            assert_eq!(lines(bad), None, "max-lines: {bad} is invalid");
        }
        // A math function in an `<integer>` slot is accepted, keeps its specified form,
        // and computes to the nearest integer, clamped to the property's range.
        let val = |css: &str| {
            let toks = tokenize(css);
            max_lines(&crate::values::split_components(&toks), &LengthCtx::default()).map(|v| (v.spec, v.comp))
        };
        assert_eq!(val("calc(10.4)"), Some(("calc(10.4)".into(), "10".into())));
        assert_eq!(val("auto calc(0)"), Some(("calc(0) auto".into(), "1 auto".into())));
        assert_eq!(clamp("calc(2.6) -webkit-legacy").as_deref(), Some("3 -webkit-legacy"));
    }
}
