#![forbid(unsafe_code)]
//! CSS Borders 4 `border-shape`: `none | [<basic-shape> <geometry-box>?]{1,2}`. One shape is
//! stroked with a border side; two shapes fill the area between them. The computed value is
//! kept as text beside the other extended longhands and read back by [`BoxStyle::border_shape`].

use crate::effects::{parse_clip_path_ext, ClipPath};
use crate::prop_id::PropId;
use crate::props_ext::{one_of, Comps, Def, Val};
use crate::style::BoxStyle;
use crate::tokenizer::{tokenize, Token};
use crate::values::{comp_function, split_components, LengthCtx};

pub(crate) static DEFS: &[Def] = &[Def::new(PropId::BorderShape, "none", border_shape)];

const SHAPES: [&str; 8] = ["inset", "xywh", "rect", "circle", "ellipse", "polygon", "path", "shape"];
const HALF: &str = "half-border-box";

/// The shapes of a box's `border-shape`.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderShape {
    /// The only shape, stroked, or the outer edge of the filled area.
    pub outer: BorderShapeLayer,
    /// The inner edge of the filled area; `None` when one shape is stroked.
    pub inner: Option<BorderShapeLayer>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BorderShapeLayer {
    /// The shape; `ClipPath::None` for `path()`, `shape()` and corner-keyword radii, which
    /// only `css` holds.
    pub path: ClipPath,
    /// The computed text of the shape, without its geometry box.
    pub css: String,
    /// The geometry box the shape's lengths refer to.
    pub reference: &'static str,
}

/// The `(shape, geometry box)` pairs of a value, `None` when it is not one or two of them.
fn pairs<'a>(c: &[&'a [Token]]) -> Option<Vec<(&'a [Token], Option<&'static str>)>> {
    let mut out: Vec<(&[Token], Option<&'static str>)> = Vec::new();
    for &part in c {
        if let Some(b) = crate::clip_shape::geometry_box_kw(part) {
            let last = out.last_mut()?;
            if last.1.replace(b).is_some() {
                return None;
            }
        } else {
            let (name, _) = comp_function(part)?;
            if out.len() == 2 || !SHAPES.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                return None;
            }
            out.push((part, None));
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The shortest text of the pairs: default boxes are left out, and two equal pairs are one.
fn join(shapes: &[(String, Option<&'static str>)]) -> String {
    let one = |shape: &str, reference: &str| match reference {
        HALF => shape.to_owned(),
        r => format!("{shape} {r}"),
    };
    match shapes {
        [(s, b)] => one(s, b.unwrap_or(HALF)),
        [(a, ab), (b, bb)] => {
            let (ab, bb) = (ab.unwrap_or("border-box"), bb.unwrap_or("padding-box"));
            if a == b && ab == bb {
                return one(a, ab);
            }
            let with = |s: &str, r: &str, default: &str| if r == default { s.to_owned() } else { format!("{s} {r}") };
            format!("{} {}", with(a, ab, "border-box"), with(b, bb, "padding-box"))
        }
        _ => String::new(),
    }
}

fn border_shape(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return crate::props_ext::same(w);
    }
    let (mut spec, mut comp) = (Vec::new(), Vec::new());
    for (shape, reference) in pairs(c)? {
        let (path, css) = parse_clip_path_ext(shape, ctx)?;
        spec.push((crate::clip_shape::ser_clip_path_specified(shape)?, reference));
        comp.push((css.unwrap_or_else(|| crate::cssom_serialize_fx::clip_path(&path)), reference));
    }
    Some(Val { spec: join(&spec), comp: join(&comp) })
}

/// Resolve default geometry boxes before comparing or repeating layers.
fn layers(tokens: &[Token]) -> Option<Vec<(&[Token], &'static str)>> {
    let pairs = pairs(&split_components(tokens))?;
    let double = pairs.len() == 2;
    Some(pairs.into_iter().enumerate().map(|(i, (shape, reference))| {
        let default = match (double, i) {
            (false, _) => HALF,
            (true, 0) => "border-box",
            _ => "padding-box",
        };
        (shape, reference.unwrap_or(default))
    }).collect())
}

/// A stroke has identical inner and outer shapes. Either incompatible layer
/// makes the entire property discrete.
pub(crate) fn mix(x: &str, y: &str, p: f32) -> Option<String> {
    let (tx, ty) = (tokenize(x), tokenize(y));
    let (a, b) = (layers(&tx)?, layers(&ty)?);
    let mut result = Vec::with_capacity(a.len().max(b.len()));
    for i in 0..a.len().max(b.len()) {
        let (u, from) = a[i % a.len()];
        let (v, to) = b[i % b.len()];
        if from != to { return None; }
        result.push((crate::anim_text::mix_shape_component(u, v, p)?, Some(from)));
    }
    Some(join(&result))
}

impl BoxStyle {
    /// The computed `border-shape`, `None` when it is `none`. Parsed from the computed text
    /// on each call.
    pub fn border_shape(&self) -> Option<BorderShape> {
        let css = self.ext.as_deref()?.extra(PropId::BorderShape)?;
        if css == "none" {
            return None;
        }
        let tokens = tokenize(css);
        let mut layers = layers(&tokens)?.into_iter().map(|(shape, reference)| {
            let (path, _) = parse_clip_path_ext(shape, &LengthCtx::default())?;
            Some(BorderShapeLayer { path, css: crate::tokenizer::serialize(shape), reference })
        });
        Some(BorderShape { outer: layers.next()??, inner: match layers.next() { Some(l) => Some(l?), None => None } })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn border_shape_interpolates_compatible_layers_together() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |v: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(&format!("border-shape:{v}")), Default::default());
        let id = crate::PropId::BorderShape;
        let a = style("circle(10px at 20px 30px) circle(4px)");
        let b = style("circle(20px at 40px 10px) circle(8px)");
        assert!(crate::animatable_props().contains(&id));
        assert!(crate::prop_differs(id, &a, &b));
        assert!(crate::is_interpolable_pair(id, &a, &b));
        let mut out = a.clone();
        crate::interpolate_property(id, &a, &b, 0.5, &mut out);
        assert_eq!(read(&out, "border-shape"), "circle(15px at 30px 20px) circle(6px)");
        for value in ["none", "circle(30px at 20px 30px) inset(1px)", "circle(30px at 20px 30px) circle(10px) content-box"] {
            let b = style(value);
            assert!(!crate::is_interpolable_pair(id, &a, &b));
            crate::interpolate_property(id, &a, &b, 0.25, &mut out);
            assert_eq!(read(&out, "border-shape"), read(&a, "border-shape"));
            crate::interpolate_property(id, &a, &b, 0.5, &mut out);
            assert_eq!(read(&out, "border-shape"), read(&b, "border-shape"));
        }
        assert_eq!(super::mix("circle(8px)", "circle(16px) half-border-box circle(12px) half-border-box", 0.5).as_deref(),
            Some("circle(12px) half-border-box circle(10px) half-border-box"));
    }

    #[test]
    fn border_shape_serializes_without_default_boxes() {
        let spec = |v: &str| crate::cssom::get_inline_property(&format!("border-shape: {v}"), "border-shape");
        for (given, expected) in [
            ("none", "none"),
            ("circle()", "circle()"),
            ("circle() half-border-box", "circle()"),
            ("circle() half-border-box circle() half-border-box", "circle()"),
            ("circle() border-box circle() border-box", "circle() border-box"),
            ("circle() border-box circle() content-box", "circle() circle() content-box"),
            ("circle() margin-box circle() padding-box", "circle() margin-box circle()"),
            ("circle(farthest-corner at center)", "circle(farthest-corner at center center)"),
        ] {
            assert_eq!(spec(given), expected, "{given}");
        }
        for bad in ["circle() none", "1px", "shape()", "padding-box", "padding-box circle()", "circle() padding-box margin-box",
            "circle() padding-box circle() margin-box circle()", "url(#a)"] {
            assert_eq!(spec(bad), "", "{bad}");
        }
    }
}
