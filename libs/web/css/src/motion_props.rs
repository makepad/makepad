#![forbid(unsafe_code)]
//! Motion Path 1: the `offset-*` longhands and the `offset` shorthand. `offset-path` takes the
//! clip-path basic shapes plus `ray()`, each with an optional `<coord-box>`; positions compute
//! to percentages and lengths, angles to degrees.

use crate::cssom_serialize::{lp_computed, num};
use crate::cssom_specified::{ser_angle_specified, ser_lp, ser_position};
use crate::prop_id::PropId;
use crate::props_ext::{one_of, Comps, Def, Val};
use crate::tokenizer::Token;
use crate::values::{comp_function, comp_ident, split_components, LengthCtx};
use PropId as P;

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::OffsetPosition, "normal", offset_position),
    Def::new(P::OffsetPath, "none", offset_path),
    Def::new(P::OffsetDistance, "0px", offset_distance),
    Def::new(P::OffsetRotate, "auto", offset_rotate),
    Def::new(P::OffsetAnchor, "auto", offset_anchor),
];

/// The `offset` shorthand's longhands, in value order.
pub(crate) static OFFSET: [PropId; 5] = [P::OffsetPosition, P::OffsetPath, P::OffsetDistance, P::OffsetRotate, P::OffsetAnchor];
const INITIAL: [&str; 5] = ["normal", "none", "0px", "auto", "auto"];

const COORD_BOXES: [&str; 6] = ["content-box", "padding-box", "border-box", "fill-box", "stroke-box", "view-box"];
const RAY_SIZES: [&str; 5] = ["closest-side", "closest-corner", "farthest-side", "farthest-corner", "sides"];

fn coord_box(c: &[Token]) -> Option<&'static str> {
    crate::shorthand::keyword_in(c, &COORD_BOXES)
}

/// `<angle>` (a bare zero is a number here), as written and in degrees.
fn angle(c: &[Token], ctx: &LengthCtx) -> Option<(String, f32)> {
    if matches!(c, [Token::Number { .. }]) {
        return None;
    }
    let deg = crate::calc_parse_units::parse_angle_ctx(c, ctx)?;
    Some((ser_angle_specified(c, false)?, deg))
}

fn deg(v: f32) -> String {
    format!("{}deg", num(v))
}

/// `<position>` without the three-value form.
fn position(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let p = crate::bg_parse::parse_position(c, ctx, false)?;
    Some(Val { spec: ser_position(c, false)?, comp: crate::cssom_serialize_fx::position(&p) })
}

fn offset_position(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    one_of(c, &["auto", "normal"]).map(crate::props_ext::same).unwrap_or_else(|| position(c, ctx))
}

fn offset_anchor(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    one_of(c, &["auto"]).map(crate::props_ext::same).unwrap_or_else(|| position(c, ctx))
}

fn offset_distance(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let lp = crate::calc::parse_length_percentage(one, ctx)?;
    Some(Val { spec: ser_lp(one)?, comp: lp_computed(&lp) })
}

/// `[auto | reverse] || <angle>`: `reverse` computes to `auto` plus a half turn.
fn offset_rotate(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let (mut kw, mut ang) = (None, None);
    for p in c {
        match comp_ident(p).map(str::to_ascii_lowercase) {
            Some(w) if kw.is_none() && (w == "auto" || w == "reverse") => kw = Some(w),
            Some(_) => return None,
            None if ang.is_none() => ang = Some(angle(p, ctx)?),
            None => return None,
        }
    }
    let (spec_a, a) = ang.clone().unzip();
    let spec = [kw.clone(), spec_a].into_iter().flatten().collect::<Vec<_>>().join(" ");
    (!spec.is_empty()).then_some(())?;
    let a = a.unwrap_or(0.0);
    let comp = match kw.as_deref() {
        None => rotation(false, a),
        Some("reverse") => rotation(true, a + 180.0),
        _ => rotation(true, a),
    };
    Some(Val { spec, comp })
}

/// A computed `offset-rotate`: `auto` with no turn is plain `auto`.
fn rotation(auto: bool, a: f32) -> String {
    match (auto, a == 0.0) {
        (true, true) => "auto".to_owned(),
        (true, false) => format!("auto {}", deg(a)),
        (false, _) => deg(a),
    }
}

/// `ray( <angle> && <ray-size>? && contain? && [at <position>]? )`, as (specified, computed).
fn ray(args: &[Token], ctx: &LengthCtx) -> Option<(String, String)> {
    let comps = split_components(args);
    let (mut ang, mut size, mut contain, mut at) = (None, None, false, None);
    let mut i = 0;
    while i < comps.len() {
        let p = comps[i];
        i += 1;
        if let Some(w) = comp_ident(p).map(str::to_ascii_lowercase) {
            if RAY_SIZES.contains(&w.as_str()) && size.is_none() {
                size = Some(w);
            } else if w == "contain" && !contain {
                contain = true;
            } else if w == "at" && at.is_none() {
                let n = (1..=(comps.len() - i).min(4)).rev().find(|&n| position(&comps[i..i + n], ctx).is_some())?;
                at = Some(position(&comps[i..i + n], ctx)?);
                i += n;
            } else {
                return None;
            }
        } else if ang.is_none() {
            ang = Some(angle(p, ctx)?);
        } else {
            return None;
        }
    }
    let (spec_a, a) = ang?;
    let size = size.filter(|s| s != "closest-side");
    let tail = |a: String, at: Option<&str>| {
        let mut parts = vec![a];
        parts.extend(size.clone());
        if contain {
            parts.push("contain".to_owned());
        }
        parts.extend(at.map(|p| format!("at {p}")));
        format!("ray({})", parts.join(" "))
    };
    Some((tail(spec_a, at.as_ref().map(|v| v.spec.as_str())), tail(deg(a), at.as_ref().map(|v| v.comp.as_str()))))
}

/// `none | <offset-path> || <coord-box>`, where `<offset-path>` is `ray()`, `url()` or a basic
/// shape (`path()` without a fill rule). `border-box` is the default box beside a path.
fn offset_path(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(v) = one_of(c, &["none"]) {
        return crate::props_ext::same(v);
    }
    let (path, gbox) = match c {
        [one] if coord_box(one).is_some() => return crate::props_ext::same(coord_box(one)?.to_owned()),
        [p] => (*p, None),
        [p, b] if coord_box(b).is_some() => (*p, coord_box(b)),
        [b, p] if coord_box(b).is_some() => (*p, coord_box(b)),
        _ => return None,
    };
    let with_box = |s: String| match gbox {
        Some(b) if b != "border-box" => format!("{s} {b}"),
        _ => s,
    };
    let (name, args) = comp_function(path)?;
    if name.eq_ignore_ascii_case("ray") {
        let (spec, comp) = ray(args, ctx)?;
        return Some(Val { spec: with_box(spec), comp: with_box(comp) });
    }
    if name.eq_ignore_ascii_case("path") && args.iter().any(|t| matches!(t, Token::Comma)) {
        return None;
    }
    let toks = c.join(&Token::Whitespace);
    crate::cssom::longhand_valid(P::ClipPath, &toks).then_some(())?;
    let spec = crate::clip_shape::ser_clip_path_specified(&toks)?;
    let (cp, css) = crate::effects::parse_clip_path_ext(path, ctx)?;
    let comp = with_box(css.unwrap_or_else(|| crate::cssom_serialize_fx::clip_path(&cp)));
    Some(Val { spec, comp })
}

fn longhand(id: PropId, c: &Comps<'_>) -> bool {
    let ctx = LengthCtx::default();
    crate::props_ext::def(id).is_some_and(|d| crate::props_ext::parse(d, &c.join(&Token::Whitespace), &ctx).is_some())
}

/// Splits the part of `offset` after the path into `<'offset-distance'> || <'offset-rotate'>`.
fn distance_rotate<'a>(rest: &'a Comps<'a>) -> Option<(Option<&'a Comps<'a>>, Option<&'a Comps<'a>>)> {
    if rest.is_empty() {
        return Some((None, None));
    }
    for n in 0..=rest.len() {
        let (a, b) = rest.split_at(n);
        for (d, r) in [(a, b), (b, a)] {
            let ok = |ids: PropId, c: &Comps<'_>| c.is_empty() || longhand(ids, c);
            if ok(P::OffsetDistance, d) && ok(P::OffsetRotate, r) && d.len() <= 1 {
                return Some(((!d.is_empty()).then_some(d), (!r.is_empty()).then_some(r)));
            }
        }
    }
    None
}

/// Expands `offset`: `[<'offset-position'>? [<'offset-path'> [<'offset-distance'> ||
/// <'offset-rotate'>]?]?]! [/ <'offset-anchor'>]?`. Unset longhands take their initial values.
pub(crate) fn expand(name: &str, value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<bool> {
    (name == "offset").then_some(())?;
    Some(expand_offset(value, out).is_some())
}

fn expand_offset(value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<()> {
    let comps = split_components(value);
    let slash = comps.iter().position(|c| matches!(c, [Token::Delim('/')]));
    let (main, anchor) = match slash {
        Some(s) => (&comps[..s], Some(&comps[s + 1..])),
        None => (&comps[..], None),
    };
    (!main.is_empty()).then_some(())?;
    if let Some(a) = anchor {
        longhand(P::OffsetAnchor, a).then_some(())?;
    }
    let mut found = None;
    'outer: for np in (0..=main.len().min(4)).rev() {
        let (pos, rest) = main.split_at(np);
        if np > 0 && !longhand(P::OffsetPosition, pos) {
            continue;
        }
        if rest.is_empty() {
            found = Some((pos, &rest[..0], None, None));
            break;
        }
        for npath in [1, 2] {
            if npath > rest.len() || !longhand(P::OffsetPath, &rest[..npath]) {
                continue;
            }
            if let Some((d, r)) = distance_rotate(&rest[npath..]) {
                found = Some((pos, &rest[..npath], d, r));
                break 'outer;
            }
        }
    }
    let (pos, path, dist, rot) = found?;
    let toks = |c: &Comps<'_>| c.join(&Token::Whitespace);
    let initial = |k: usize| crate::tokenizer::tokenize(INITIAL[k]);
    let parts: [Option<Vec<Token>>; 5] = [
        (!pos.is_empty()).then(|| toks(pos)),
        (!path.is_empty()).then(|| toks(path)),
        dist.map(toks),
        rot.map(toks),
        anchor.map(toks),
    ];
    for (k, (id, v)) in OFFSET.iter().zip(parts).enumerate() {
        out.push((*id, v.unwrap_or_else(|| initial(k))));
    }
    Some(())
}

/// A computed `ray()` path: its angle, its other words (size, `contain`, box) and its position.
struct ComputedRay {
    angle: f32,
    words: Vec<String>,
    at: Option<crate::bg_parse::BackgroundPosition>,
    coord_box: Option<String>,
}

fn computed_ray(s: &str) -> Option<ComputedRay> {
    let toks = crate::tokenizer::tokenize(s);
    let comps = split_components(&toks);
    let (ray, coord_box) = match comps.as_slice() {
        [r] => (*r, None),
        [r, b] => (*r, Some(coord_box(b)?.to_owned())),
        _ => return None,
    };
    let (name, args) = comp_function(ray)?;
    name.eq_ignore_ascii_case("ray").then_some(())?;
    let args = split_components(args);
    let ctx = LengthCtx::default();
    let (first, rest) = args.split_first()?;
    let angle = crate::calc_parse_units::parse_angle_ctx(first, &ctx)?;
    let at_idx = rest.iter().position(|c| comp_ident(c) == Some("at")).unwrap_or(rest.len());
    let words = rest[..at_idx].iter().map(|c| comp_ident(c).map(str::to_owned)).collect::<Option<_>>()?;
    let at = match rest.get(at_idx + 1..) {
        Some(pos) => Some(crate::bg_parse::parse_position(pos, &ctx, false)?),
        None => None,
    };
    Some(ComputedRay { angle, words, at, coord_box })
}

fn mix_position(a: &str, b: &str, p: f32) -> Option<String> {
    let ctx = LengthCtx::default();
    let (ta, tb) = (crate::tokenizer::tokenize(a), crate::tokenizer::tokenize(b));
    let x = crate::bg_parse::parse_position(&split_components(&ta), &ctx, false)?;
    let y = crate::bg_parse::parse_position(&split_components(&tb), &ctx, false)?;
    let mix = |u, v| lp_computed(&crate::anim_lerp::length(u, v, p, false));
    Some(format!("{} {}", mix(&x.x, &y.x), mix(&x.y, &y.y)))
}

/// Interpolates two computed `offset-*` values (Motion Path 1 §2 animation types); `None`
/// when the pair only animates discretely.
pub(crate) fn mix(id: PropId, a: &str, b: &str, p: f32) -> Option<String> {
    let ctx = LengthCtx::default();
    match id {
        P::OffsetDistance => {
            let lp = |s: &str| crate::calc::parse_length_percentage(&crate::tokenizer::tokenize(s), &ctx);
            Some(lp_computed(&crate::anim_lerp::length(&lp(a)?, &lp(b)?, p, false)))
        }
        P::OffsetRotate => {
            let parse = |s: &str| -> Option<(bool, f32)> {
                let (auto, rest) = s.strip_prefix("auto").map_or((false, s), |r| (true, r.trim_start()));
                let angle = if rest.is_empty() { 0.0 } else { crate::calc_parse_units::parse_angle_ctx(&crate::tokenizer::tokenize(rest), &ctx)? };
                Some((auto, angle))
            };
            let ((auto_a, x), (auto_b, y)) = (parse(a)?, parse(b)?);
            (auto_a == auto_b).then(|| rotation(auto_a, crate::anim_lerp::lerp(x, y, p)))
        }
        P::OffsetPosition | P::OffsetAnchor => mix_position(a, b, p),
        P::OffsetPath => {
            let (Some(x), Some(y)) = (computed_ray(a), computed_ray(b)) else { return crate::anim_text::mix_shape(a, b, p) };
            (x.words == y.words && x.coord_box == y.coord_box && x.at.is_some() == y.at.is_some()).then_some(())?;
            let mut parts = vec![deg(crate::anim_lerp::lerp(x.angle, y.angle, p))];
            parts.extend(x.words.iter().cloned());
            if let (Some(u), Some(v)) = (&x.at, &y.at) {
                let mix = |u, v| lp_computed(&crate::anim_lerp::length(u, v, p, false));
                parts.push(format!("at {} {}", mix(&u.x, &v.x), mix(&u.y, &v.y)));
            }
            let ray = format!("ray({})", parts.join(" "));
            Some(x.coord_box.map_or(ray.clone(), |b| format!("{ray} {b}")))
        }
        _ => None,
    }
}

/// True for an `offset-rotate` that is `auto` with no turn (`auto`, `auto 0deg`, ...).
fn is_plain_auto(v: &str) -> bool {
    match v.strip_prefix("auto") {
        Some("") => true,
        Some(a) => a.strip_prefix(' ').is_some_and(|a| a.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse::<f32>() == Ok(0.0)),
        None => false,
    }
}

/// The `offset` shorthand from its longhands' serializations, leaving out initial values.
pub(crate) fn format(name: &str, v: &[String]) -> Option<String> {
    let [pos, path, dist, rot, anchor] = v else { return None };
    (name == "offset").then_some(())?;
    let mut parts: Vec<&str> = Vec::new();
    if pos != "normal" {
        parts.push(pos);
    }
    let (show_dist, show_rot) = (dist != "0px", !is_plain_auto(rot));
    if path != "none" || show_dist || show_rot || parts.is_empty() {
        parts.push(path);
    }
    if show_dist {
        parts.push(dist);
    }
    if show_rot {
        parts.push(rot);
    }
    let mut s = parts.join(" ");
    if anchor != "auto" {
        s = format!("{s} / {anchor}");
    }
    Some(s)
}

/// The specified serialization of `offset`.
pub(crate) fn serialize_specified(name: &str, toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    expand(name, toks, &mut out)?.then_some(())?;
    let ctx = LengthCtx::default();
    let values: Vec<String> = out
        .iter()
        .map(|(id, v)| crate::props_ext::def(*id).and_then(|d| crate::props_ext::parse(d, v, &ctx)).map(|v| v.spec))
        .collect::<Option<_>>()?;
    format(name, &values)
}

/// The computed serialization of `offset`.
pub(crate) fn serialize_computed(b: &crate::style::BoxStyle, i: &crate::style::InheritedStyle, name: &str) -> Option<String> {
    (name == "offset").then_some(())?;
    let values: Vec<String> = OFFSET.iter().map(|id| crate::props_ext::computed_str(b, i, *id).to_owned()).collect();
    format(name, &values)
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};

    #[test]
    fn offset_longhands_and_shorthand_parse_serialize_and_compute() {
        let spec = |p: &str, v: &str| crate::cssom::get_inline_property(&format!("{p}: {v}"), p);
        assert_eq!(spec("offset-path", "ray(at 10px 10px 0deg contain)"), "ray(0deg contain at 10px 10px)");
        assert_eq!(spec("offset-path", "ray(0rad closest-side)"), "ray(0rad)");
        assert_eq!(spec("offset-path", "fill-box ellipse(50% 60%)"), "ellipse(50% 60%) fill-box");
        assert_eq!(spec("offset-path", "inset(10% 20% 30% 40%) border-box"), "inset(10% 20% 30% 40%)");
        assert_eq!(spec("offset-rotate", "5turn auto"), "auto 5turn");
        assert_eq!(spec("offset-position", "left bottom"), "left bottom");
        assert_eq!(spec("offset-distance", "0"), "0px");
        assert_eq!(spec("offset", "100px none auto 90deg"), "100px center none auto 90deg");
        assert_eq!(spec("offset", "none 30deg reverse"), "none reverse 30deg");
        assert_eq!(spec("offset", "path('M 0 0 H 1') auto 0rad"), "path(\"M 0 0 H 1\")");
        assert_eq!(spec("offset", "ray(sides 0deg) 50% 90deg auto"), "ray(0deg sides) 50% auto 90deg");
        assert_eq!(spec("offset", "auto"), "auto");
        assert_eq!(spec("offset", "right bottom / left top"), "right bottom / left top");
        assert_eq!(crate::cssom::get_inline_property("offset: top right / top left", "offset-anchor"), "left top");
        for (p, bad) in [
            ("offset-rotate", "0"), ("offset-rotate", "auto reverse"), ("offset-path", "ray(0 sides)"),
            ("offset-path", "path(nonzero, \"M 0 0 H 100\")"), ("offset-path", "margin-box"), ("offset-position", "left 10% top"),
            ("offset", "30deg"), ("offset", "path('m 0 0 h 100') reverse 100px 30deg"), ("offset", "none /"),
        ] {
            assert_eq!(spec(p, bad), "", "{p}: {bad}");
        }
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        assert_eq!(read(&style("offset-rotate: reverse -50grad"), "offset-rotate"), "auto 135deg");
        assert_eq!(read(&style("offset-path: ray(0.25turn closest-corner contain at center top)"), "offset-path"), "ray(90deg closest-corner contain at 50% 0%)");
        assert_eq!(read(&style("offset-anchor: right 10% bottom 20em"), "offset-anchor"), "90% calc(100% - 320px)");
        assert_eq!(read(&style(""), "offset"), "none");
        assert_eq!(read(&style("offset: left bottom ray(0rad) 10px reverse / right top"), "offset"), "0% 100% ray(0deg) 10px auto 180deg / 100% 0%");
        assert_eq!(read(&style("offset-rotate: reverse -180deg"), "offset-rotate"), "auto");
    }

    #[test]
    fn inset_interpolation_keeps_mixed_units_at_both_ends() {
        let engine = crate::StyleEngine::new();
        let style = |path| engine.compute_style(El("div"), None, &crate::parse_inline_style(&format!("offset-path:{path}")), Default::default());
        for (from, to, p, expected) in [
            ("xywh(5px 5px 150% 150%)", "xywh(10px 10px 100% 100%)", 1., "inset(10px calc(0% - 10px) calc(0% - 10px) 10px)"),
            ("xywh(10px 10px 200px 100px)", "inset(50px)", 1., "inset(50px calc(0% + 50px) calc(0% + 50px) 50px)"),
            ("inset(10px)", "rect(50px 70px 80% 20%)", 0., "inset(10px calc(0% + 10px) calc(0% + 10px))"),
        ] {
            let mut out = style(from);
            crate::interpolate_property(crate::PropId::OffsetPath, &style(from), &style(to), p, &mut out);
            assert_eq!(read(&out, "offset-path"), expected);
        }
    }

    #[test]
    fn offset_longhands_interpolate() {
        use crate::prop_id::PropId as P;
        let mix = |id, a: &str, b: &str| super::mix(id, a, b, 0.25);
        assert_eq!(mix(P::OffsetDistance, "10px", "50%").as_deref(), Some("calc(12.5% + 7.5px)"));
        assert_eq!(mix(P::OffsetRotate, "auto 40deg", "auto 80deg").as_deref(), Some("auto 50deg"));
        assert_eq!(mix(P::OffsetRotate, "auto", "40deg"), None);
        assert_eq!(mix(P::OffsetAnchor, "0% 100px", "100% 100px").as_deref(), Some("25% 100px"));
        assert_eq!(mix(P::OffsetPosition, "auto", "0% 0%"), None);
        assert_eq!(mix(P::OffsetPath, "ray(10deg sides contain)", "ray(50deg sides contain)").as_deref(), Some("ray(20deg sides contain)"));
        assert_eq!(mix(P::OffsetPath, "ray(0deg at 0% 0%) view-box", "ray(40deg at 100% 40px) view-box").as_deref(), Some("ray(10deg at 25% calc(0% + 10px)) view-box"));
        assert_eq!(mix(P::OffsetPath, "ray(0deg)", "ray(40deg contain)"), None);
        assert_eq!(mix(P::OffsetPath, "none", "ray(40deg)"), None);
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let (a, b) = (style("offset-rotate: 6rad"), style("offset-rotate: auto"));
        assert!(!crate::is_interpolable_pair(P::OffsetRotate, &a, &b));
        assert!(crate::is_interpolable_pair(P::OffsetRotate, &a, &style("offset-rotate: 20deg")));
        let (a, b) = (style("offset-position: left top"), style("offset-position: left 8px bottom 20%"));
        let mut out = a.clone();
        crate::interpolate_property(P::OffsetPosition, &a, &b, 0.0, &mut out);
        assert_eq!(read(&out, "offset-position"), "0% 0%");
    }
}
