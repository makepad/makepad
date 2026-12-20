#![forbid(unsafe_code)]
//! CSS Borders 4 corner shapes: the `corner-*-shape` longhands (`<corner-shape-value>`), the
//! `corner-shape` shorthands, the `corner` shorthands (radius and shape of some corners) and
//! the `border-<side>-radius` ones. A keyword computes to its `superellipse()` equivalent.
//! Shorthands expand in horizontal LTR order before logical corners are resolved.

use crate::prop_id::PropId;
use crate::props_ext::{Comps, Def, Val};
use crate::shorthand::expand_quad;
use crate::tokenizer::Token;
use crate::values::{comp_function, comp_ident, parse_length_percentage, split_components, LengthCtx, LengthPercentage};
use PropId as P;

impl crate::BoxStyle {
    /// Each corner's used radii `[horizontal, vertical]`, top-left first (CSS Backgrounds 3 §4):
    /// percentages resolve against their own axis, a corner with a zero radius is square, and
    /// radii that would overlap all shrink by one factor.
    pub fn corner_radii(&self, rect: makepad_web_types::Rect) -> [[f32; 2]; 4] {
        let h = &self.paint.border_radius;
        let v = self.ext.as_deref().and_then(|e| e.border_radius_v.as_ref()).unwrap_or(h);
        Self::resolve_radii(h, v, rect)
    }

    pub(crate) fn resolve_radii(h: &[LengthPercentage; 4], v: &[LengthPercentage; 4], rect: makepad_web_types::Rect) -> [[f32; 2]; 4] {
        let used = |len: &LengthPercentage, of: f32| len.resolve(of).max(0.0).min(f32::MAX);
        let mut out: [[f32; 2]; 4] = std::array::from_fn(|i| [used(&h[i], rect.width), used(&v[i], rect.height)]);
        for c in &mut out {
            if c[0] <= 0.0 || c[1] <= 0.0 {
                *c = [0.0; 2];
            }
        }
        let f = makepad_web_types::radius_overlap_factor([(out[0][0], out[1][0], rect.width), (out[3][0], out[2][0], rect.width),
            (out[0][1], out[3][1], rect.height), (out[1][1], out[2][1], rect.height)]);
        out.map(|[x, y]| [(f64::from(x) * f) as f32, (f64::from(y) * f) as f32])
    }

    /// The four computed superellipse parameters in clockwise order.
    pub fn corner_shape_params(&self) -> [f32; 4] {
        SHAPE_IDS.map(|id| {
            let css = self.ext.as_deref().and_then(|e| e.extra(id));
            let arg = css.and_then(|c| c.strip_prefix("superellipse(")?.strip_suffix(')'));
            match arg {
                Some("infinity") => f32::INFINITY,
                Some("-infinity") => f32::NEG_INFINITY,
                Some(v) => v.parse().unwrap_or(1.0),
                None => 1.0,
            }
        })
    }

    /// Horizontal and vertical radii, indexed clockwise from the top left.
    pub fn corner_radius(&self, i: usize) -> [&LengthPercentage; 2] {
        let x = &self.paint.border_radius[i];
        let y = self.ext.as_ref().and_then(|e| e.border_radius_v.as_ref()).map_or(x, |v| &v[i]);
        [x, y]
    }

    /// Set one corner's two radii. Circular corners share storage until the first ellipse.
    pub fn set_corner_radius(&mut self, i: usize, [x, y]: [LengthPercentage; 2]) {
        if let Some(v) = self.ext.as_mut().and_then(|e| e.border_radius_v.as_mut()) {
            v[i] = y;
        } else if x != y {
            let mut vertical = self.paint.border_radius.clone();
            vertical[i] = y;
            self.ext.get_or_insert_with(Default::default).border_radius_v = Some(vertical);
        }
        self.paint_mut().border_radius[i] = x;
    }
}

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::CornerTopLeftShape, "superellipse(1)", shape),
    Def::new(P::CornerTopRightShape, "superellipse(1)", shape),
    Def::new(P::CornerBottomRightShape, "superellipse(1)", shape),
    Def::new(P::CornerBottomLeftShape, "superellipse(1)", shape),
];

/// The keywords and the `superellipse()` parameter each computes to.
const KEYWORDS: [(&str, &str); 6] = [
    ("round", "1"), ("scoop", "-1"), ("bevel", "0"), ("notch", "-infinity"), ("square", "infinity"), ("squircle", "2"),
];

/// `<corner-shape-value>`: a keyword or `superellipse(<number> | infinity | -infinity)`.
fn shape(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(word) = comp_ident(one) {
        let &(keyword, k) = KEYWORDS.iter().find(|(name, _)| word.eq_ignore_ascii_case(name))?;
        return Some(Val { spec: keyword.into(), comp: format!("superellipse({k})") });
    }
    let (name, args) = comp_function(one)?;
    name.eq_ignore_ascii_case("superellipse").then_some(())?;
    let arg = crate::values::only_component(args)?;
    let (spec, comp) = match comp_ident(arg).map(str::to_ascii_lowercase) {
        Some(w) if w == "infinity" || w == "-infinity" => (w.clone(), w),
        Some(_) => return None,
        None => {
            let v = crate::calc::parse_number(arg, ctx)?;
            let comp = match v {
                f32::INFINITY => "infinity".to_owned(),
                f32::NEG_INFINITY => "-infinity".to_owned(),
                v => crate::cssom_serialize::num(v),
            };
            let spec = match arg {
                [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(arg)?,
                _ => comp.clone(),
            };
            (spec, comp)
        }
    };
    Some(Val { spec: format!("superellipse({spec})"), comp: format!("superellipse({comp})") })
}

/// What one of these shorthands sets for each of its corners.
#[derive(Clone, Copy, PartialEq)]
enum Sets { Shape, Radius, Both }

/// Physical corners start at the top left and proceed clockwise.
pub(crate) const RADIUS_IDS: [P; 4] =
    [P::BorderTopLeftRadius, P::BorderTopRightRadius, P::BorderBottomRightRadius, P::BorderBottomLeftRadius];
pub(crate) const SHAPE_IDS: [P; 4] =
    [P::CornerTopLeftShape, P::CornerTopRightShape, P::CornerBottomRightShape, P::CornerBottomLeftShape];

/// The radius and shape longhands of each shorthand's corners, radii first.
macro_rules! group {
    ($sets:expr, $($corner:ident),+) => {{
        const RADII: &[PropId] = &[$(RADIUS_IDS[$corner]),+];
        const SHAPES: &[PropId] = &[$(SHAPE_IDS[$corner]),+];
        const ALL: &[PropId] = &[$(RADIUS_IDS[$corner]),+, $(SHAPE_IDS[$corner]),+];
        ($sets, match $sets { Sets::Radius => RADII, Sets::Shape => SHAPES, Sets::Both => ALL })
    }};
}

fn shorthand(name: &str) -> Option<(Sets, &'static [PropId])> {
    let (sets, part) = if let Some(rest) = name.strip_prefix("corner-") {
        match rest.strip_suffix("shape") {
            Some(part) => (Sets::Shape, part.trim_end_matches('-')),
            None => (Sets::Both, rest),
        }
    } else if name == "corner" {
        (Sets::Both, "")
    } else if name == "border-radius" {
        (Sets::Radius, "")
    } else {
        (Sets::Radius, name.strip_prefix("border-")?.strip_suffix("-radius")?)
    };
    const TOP_LEFT: usize = 0;
    const TOP_RIGHT: usize = 1;
    const BOTTOM_RIGHT: usize = 2;
    const BOTTOM_LEFT: usize = 3;
    Some(match part {
        "" => group!(sets, TOP_LEFT, TOP_RIGHT, BOTTOM_RIGHT, BOTTOM_LEFT),
        "top" | "block-start" => group!(sets, TOP_LEFT, TOP_RIGHT),
        "right" | "inline-end" => group!(sets, TOP_RIGHT, BOTTOM_RIGHT),
        "bottom" | "block-end" => group!(sets, BOTTOM_LEFT, BOTTOM_RIGHT),
        "left" | "inline-start" => group!(sets, TOP_LEFT, BOTTOM_LEFT),
        // A single corner's radius and shape are longhands of their own.
        "top-left" | "start-start" if sets == Sets::Both => group!(sets, TOP_LEFT),
        "top-right" | "start-end" if sets == Sets::Both => group!(sets, TOP_RIGHT),
        "bottom-right" | "end-end" if sets == Sets::Both => group!(sets, BOTTOM_RIGHT),
        "bottom-left" | "end-start" if sets == Sets::Both => group!(sets, BOTTOM_LEFT),
        _ => return None,
    })
}

/// The longhands of a corner shorthand, in its value order.
pub(crate) fn longhands(name: &str) -> Option<&'static [PropId]> {
    Some(shorthand(name)?.1)
}

pub(crate) fn logical_longhands(name: &str) -> Option<&'static [PropId]> {
    let rest = name.strip_prefix("corner-").or_else(|| name.strip_prefix("border-"))?;
    let ("block" | "inline" | "start" | "end", _) = rest.split_once('-')? else { return None };
    longhands(name)
}

/// Interpret an expanded longhand in logical order before resolving the writing space.
pub(crate) fn logical_corner(id: PropId) -> crate::logical::LogicalProp {
    use crate::logical::LogicalProp;
    use crate::writing_mode::LogicalEdge::*;
    match id {
        P::BorderTopLeftRadius => LogicalProp::Corner(BlockStart, InlineStart),
        P::BorderTopRightRadius => LogicalProp::Corner(BlockStart, InlineEnd),
        P::BorderBottomLeftRadius => LogicalProp::Corner(BlockEnd, InlineStart),
        P::BorderBottomRightRadius => LogicalProp::Corner(BlockEnd, InlineEnd),
        P::CornerTopLeftShape => LogicalProp::CornerShape(BlockStart, InlineStart),
        P::CornerTopRightShape => LogicalProp::CornerShape(BlockStart, InlineEnd),
        P::CornerBottomLeftShape => LogicalProp::CornerShape(BlockEnd, InlineStart),
        P::CornerBottomRightShape => LogicalProp::CornerShape(BlockEnd, InlineEnd),
        _ => unreachable!("corner longhand"),
    }
}

type Radii<'a> = [[&'a [Token]; 2]; 4];
type Shapes<'a> = [&'a [Token]; 4];

/// Expand in clockwise order. A side or single corner takes the first n entries.
fn split<'a>(sets: Sets, n: usize, comps: &[&'a [Token]]) -> Option<(Option<Radii<'a>>, Option<Shapes<'a>>)> {
    let ctx = LengthCtx::default();
    let is_shape = |c: &&[Token]| shape(&[*c], &ctx).is_some();
    // Each component is one run, in either order.
    let leading = comps.iter().take_while(|c| is_shape(c)).count();
    let (shapes, radii) = if leading > 0 {
        comps.split_at(leading)
    } else {
        let trailing = comps.iter().rev().take_while(|c| is_shape(c)).count();
        let (radii, shapes) = comps.split_at(comps.len() - trailing);
        (shapes, radii)
    };
    if comps.is_empty() || shapes.len() > n || (sets == Sets::Shape && !radii.is_empty()) || (sets == Sets::Radius && !shapes.is_empty()) {
        return None;
    }
    let shapes = expand_quad(shapes.iter().copied());
    if radii.is_empty() {
        return Some((None, shapes));
    }
    let radius = |c: &&[Token]| parse_length_percentage(c, &ctx).is_some()
        && !crate::values::negative_literal(c);
    let mut halves = radii.split(|c| matches!(c, [Token::Delim('/')]));
    let mut h = halves.next().unwrap_or(&[]);
    let mut v = halves.next();
    // A side's radius shorthand names its two corners around the slash, each one or two radii.
    if sets == Sets::Radius && n == 2 {
        let corner = |c: &[&'a [Token]]| ((1..=2).contains(&c.len()) && c.iter().all(radius)).then(|| [c[0], c[c.len() - 1]]);
        let first = corner(h)?;
        let second = v.map_or(Some(first), corner)?;
        return halves.next().is_none().then_some((expand_quad([first, second]), None));
    }
    // One corner also writes its two radii without a slash.
    if let (1, [_, second], None) = (n, h, v) {
        h = &h[..1];
        v = Some(std::slice::from_ref(second));
    }
    let fits = |side: &[&[Token]]| (1..=n).contains(&side.len()) && side.iter().all(radius);
    if halves.next().is_some() || !fits(h) || v.is_some_and(|v| !fits(v)) {
        return None;
    }
    let h = expand_quad(h.iter().copied())?;
    let v = match v {
        Some(values) => expand_quad(values.iter().copied())?,
        None => h,
    };
    Some((Some(std::array::from_fn(|i| [h[i], v[i]])), shapes))
}

/// Expands a corner shorthand; a component left out resets its longhands.
pub(crate) fn expand(name: &str, value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<bool> {
    let (sets, ids) = shorthand(name)?;
    let n = if sets == Sets::Both { ids.len() / 2 } else { ids.len() };
    let comps = split_components(value);
    let Some((radii, shapes)) = split(sets, n, &comps) else { return Some(false) };
    let initial = |text: &str| crate::tokenizer::tokenize(text);
    if sets != Sets::Shape {
        out.extend(ids[..n].iter().enumerate().map(|(k, id)| {
            let tokens = radii.as_ref().map_or_else(|| initial("0px"), |r| {
                // A unitless zero serializes with its unit.
                let [mut x, y] = r[k].map(|t| if matches!(t, [Token::Number { .. }]) { initial("0px") } else { t.to_vec() });
                if x != y {
                    x.push(Token::Whitespace);
                    x.extend(y);
                }
                x
            });
            (*id, tokens)
        }));
    }
    if sets != Sets::Radius {
        out.extend(ids[ids.len() - n..].iter().enumerate().map(|(k, id)| {
            (*id, shapes.as_ref().map_or_else(|| initial("round"), |s| s[k].to_vec()))
        }));
    }
    Some(true)
}

/// One value per corner, shortest form first.
fn collapse<T: AsRef<str>>(v: &[T]) -> String {
    match v {
        [one] => one.as_ref().to_owned(),
        [a, b] => crate::props_ext::format_pair(a.as_ref(), b.as_ref()),
        [tl, tr, br, bl] => crate::cssom_serialize::sides([tl, tr, br, bl].map(|s| s.as_ref())),
        _ => String::new(),
    }
}

/// The horizontal and vertical halves of a serialized radius; `calc()` keeps its spaces.
fn halves(v: &str) -> (&str, &str) {
    let mut depth = 0;
    for (i, c) in v.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ' ' if depth == 0 => return (&v[..i], &v[i + 1..]),
            _ => {}
        }
    }
    (v, v)
}

/// A corner shorthand from its longhands' serializations. An initial component is left out.
pub(crate) fn format(name: &str, v: &[String]) -> Option<String> {
    let (sets, ids) = shorthand(name)?;
    (v.len() == ids.len()).then_some(())?;
    let n = if sets == Sets::Both { ids.len() / 2 } else { ids.len() };
    let radius = || {
        if sets == Sets::Radius && n == 2 {
            return if v[0] == v[1] { v[0].clone() } else { format!("{} / {}", v[0], v[1]) };
        }
        let (h, v): (Vec<_>, Vec<_>) = v[..n].iter().map(|r| halves(r)).unzip();
        let (h, v) = (collapse(&h), collapse(&v));
        match (h == v, n) {
            (true, _) => h,
            (false, 1) => format!("{h} {v}"),
            _ => format!("{h} / {v}"),
        }
    };
    let shapes = || collapse(&v[v.len() - n..]);
    Some(match sets {
        Sets::Shape => shapes(),
        Sets::Radius => radius(),
        Sets::Both => {
            let round = v[n..].iter().all(|s| s == "round" || s == "superellipse(1)");
            if round {
                radius()
            } else if v[..n].iter().all(|r| r == "0px") {
                shapes()
            } else {
                format!("{} {}", shapes(), radius())
            }
        }
    })
}

/// The specified serialization of a corner shorthand.
pub(crate) fn serialize_specified(name: &str, toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    expand(name, toks, &mut out)?.then_some(())?;
    let values: Vec<String> = out.iter().map(|(id, v)| {
        crate::cssom_specified::serialize_specified_property(id.name(), v)
            .or_else(|| crate::calc_serialize::canonicalize_math_in_tokens(v))
            .unwrap_or_else(|| crate::tokenizer::serialize(v))
    }).collect();
    format(name, &values)
}

/// The computed serialization of a corner shorthand.
pub(crate) fn serialize_computed(b: &crate::style::BoxStyle, i: &crate::style::InheritedStyle, name: &str) -> Option<String> {
    let ids = longhands(name)?;
    let logical = logical_longhands(name).is_some();
    let values: Vec<String> = ids.iter().map(|&id| {
        let id = if logical { logical_corner(id).resolve(i.used_writing_space()) } else { id };
        let corner = RADIUS_IDS.iter().position(|r| *r == id);
        let Some(c) = corner else { return crate::props_ext::computed_str(b, i, id).to_owned() };
        let [x, y] = b.corner_radius(c);
        let h = crate::cssom_serialize::lp_computed(x);
        if x == y { return h; }
        let v = crate::cssom_serialize::lp_computed(y);
        if h == v { h } else { format!("{h} {v}") }
    }).collect();
    format(name, &values)
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};

    #[test]
    fn logical_corners_use_both_writing_axes() {
        let engine = crate::StyleEngine::new();
        for (mode, first, second) in [
            ("direction: rtl", "top-right", "top-left"),
            ("writing-mode: vertical-rl", "top-right", "bottom-right"),
            ("writing-mode: vertical-lr; direction:rtl", "bottom-left", "top-left"),
        ] {
            let css = crate::parse_inline_style(&format!("corner-block-start: bevel scoop 10px 20px; {mode}"));
            let s = engine.compute_style(El("div"), None, &css, Default::default());
            assert_eq!(read(&s, &format!("border-{first}-radius")), "10px");
            assert_eq!(read(&s, &format!("corner-{second}-shape")), "superellipse(-1)");
            assert_eq!(read(&s, "corner-start-start-shape"), "superellipse(0)");
            assert_eq!(read(&s, "corner-block-start"), "superellipse(0) superellipse(-1) 10px 20px");
        }
    }

    #[test]
    fn corner_shapes_parse_serialize_and_compute_to_superellipses() {
        let spec = |p: &str, v: &str| crate::cssom::get_inline_property(&format!("{p}: {v}"), p);
        assert_eq!(spec("corner-top-left-shape", "superellipse(.5)"), "superellipse(0.5)");
        assert_eq!(spec("corner-end-start-shape", "superellipse(calc(0.5 * 4))"), "superellipse(calc(2))");
        assert_eq!(spec("corner-shape", "round scoop round scoop"), "round scoop");
        assert_eq!(spec("corner-inline-end-shape", "bevel notch"), "bevel notch");
        assert_eq!(crate::cssom::get_inline_property("corner-top-shape: superellipse(-2) squircle", "corner-top-right-shape"), "squircle");
        for bad in ["superellipse()", "superellipse(1, 2)", "superellipse(foo)", "round round round round round"] {
            assert_eq!(spec("corner-shape", bad), "", "{bad}");
        }
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let s = style("corner-shape: bevel superellipse(0.1) round squircle");
        assert_eq!(read(&s, "corner-shape"), "superellipse(0) superellipse(0.1) superellipse(1) superellipse(2)");
        assert_eq!(read(&s, "corner-top-left-shape"), "superellipse(0)");
        assert_eq!(read(&style(""), "corner-bottom-left-shape"), "superellipse(1)");
        assert_eq!(read(&style("corner-left-shape: notch square"), "corner-left-shape"), "superellipse(-infinity) superellipse(infinity)");
    }

    #[test]
    fn a_side_radius_shorthand_takes_one_radius_pair_per_corner() {
        let spec = |p: &str, v: &str| crate::cssom::get_inline_property(&format!("border-bottom-radius: {v}"), p);
        assert_eq!(spec("border-bottom-left-radius", "1px 2px / 3px"), "1px 2px");
        assert_eq!(spec("border-bottom-right-radius", "1px 2px / 3px"), "3px");
        assert_eq!(spec("border-bottom-radius", "4px 4px / 5px"), "4px / 5px");
        assert_eq!(spec("border-bottom-radius", "1px 2px 3px"), "");
    }

    #[test]
    fn a_pill_radius_near_the_largest_length_rounds_its_box_fully() {
        // Tailwind v4 compiles `rounded-full` to `calc(infinity * 1px)`, serialized as 3.40282e38px.
        let engine = crate::StyleEngine::new();
        let rect = makepad_web_types::Rect::new(0.0, 0.0, 120.0, 40.0);
        for css in ["border-radius: 3.40282e38px", "border-radius: calc(infinity * 1px)"] {
            let s = engine.compute_style(El("a"), None, &crate::parse_inline_style(css), Default::default());
            assert_eq!(s.box_style.corner_radii(rect), [[20.0; 2]; 4], "{css}");
        }
    }

    #[test]
    fn corner_shorthands_set_radii_and_shapes_in_either_order() {
        let spec = |p: &str, v: &str| crate::cssom::get_inline_property(&format!("{p}: {v}"), p);
        for (name, value, expected) in [
            ("corner", "3px round", "3px"), ("corner", "bevel scoop 2px", "bevel scoop 2px"),
            ("corner", "10px 20px / 5px bevel", "bevel 10px 20px / 5px"), ("corner", "round", "0px"),
            ("corner-top-left", "10px / 5px notch", "notch 10px 5px"), ("border-left-radius", "10px 10px / 5px 5px", "10px / 5px"),
        ] {
            assert_eq!(spec(name, value), expected, "{name}: {value}");
        }
        for bad in ["10px round 5px", "round / 10px", "10px 5px / 3px", "1px 2px 3px", "-1px"] {
            assert_eq!(spec("corner-top-left", bad), "", "{bad}");
        }
        assert_eq!(spec("border-top-radius", "bevel"), "");
        let engine = crate::StyleEngine::new();
        let css = crate::parse_inline_style("corner-top: bevel scoop 10px 20px / 5px");
        let s = engine.compute_style(El("div"), None, &css, Default::default());
        assert_eq!(read(&s, "border-top-right-radius"), "20px 5px");
        assert_eq!(read(&s, "corner-top-right-shape"), "superellipse(-1)");
        assert_eq!(read(&s, "corner-top"), "superellipse(0) superellipse(-1) 10px 20px / 5px");
    }
}
