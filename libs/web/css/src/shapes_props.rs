#![forbid(unsafe_code)]
//! CSS Shapes 1 longhands: `shape-outside`, `shape-margin` and
//! `shape-image-threshold`, declared in a `props_ext` table.

use crate::cssom_serialize::{lp_computed, num};
use crate::cssom_specified::{ser_lp, ser_num_or_pct_as_num};
use crate::prop_id::PropId;
use crate::props_ext::{Comps, Def, Val};
use crate::tokenizer::Token;
use crate::values::LengthCtx;

pub(crate) static DEFS: &[Def] = &[
    Def::new(PropId::ShapeOutside, "none", shape_outside),
    Def::new(PropId::ShapeMargin, "0px", non_negative_lp),
    Def::new(PropId::ShapeImageThreshold, "0", alpha_value),
];

impl crate::BoxStyle {
    /// Resolve the basic shape from the computed shape-outside value.
    pub fn shape_outside_geometry(&self) -> Option<crate::ClipPath> {
        let css = self.ext.as_ref()?.extra(PropId::ShapeOutside)?;
        Self::basic_shape_geometry(css)
    }

    /// Read a computed basic shape, excluding its reference box.
    pub fn basic_shape_geometry(css: &str) -> Option<crate::ClipPath> {
        let tokens = crate::tokenize(css);
        let parts = crate::values::split_components(&tokens);
        let (shape, _) = crate::effects::parse_clip_path_ext(parts.first()?, &LengthCtx::default())?;
        Some(shape)
    }

    /// The generated shape image at its concrete object size and alpha cutoff.
    pub fn shape_gradient(&self, size: makepad_web_types::Size) -> Option<(makepad_web_types::GradientFill, f32)> {
        let ext = self.ext.as_ref()?;
        let tokens = crate::tokenize(ext.extra(PropId::ShapeOutside)?);
        let (name, args) = crate::values::comp_function(&tokens)?;
        let cc = crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
        let image = crate::gradient::parse_gradient(name, args, &LengthCtx::default(), cc)?;
        let threshold = ext.extra(PropId::ShapeImageThreshold).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        Some((image.resolve(size), threshold))
    }

    /// The float's shape margin, with percentages relative to its containing block.
    pub fn shape_margin(&self, inline_size: f32) -> f32 {
        let Some(css) = self.ext.as_ref().and_then(|e| e.extra(PropId::ShapeMargin)) else { return 0.0 };
        crate::calc::parse_length_percentage(&crate::tokenize(css), &LengthCtx::default())
            .map_or(0.0, |v| v.resolve(inline_size).max(0.0))
    }
}

fn shape_box(c: &[Token]) -> Option<&'static str> {
    crate::shorthand::keyword_in(c, &["margin-box", "border-box", "padding-box", "content-box", "half-border-box"])
}

/// `none | [<basic-shape> || <shape-box>] | <image>`. The computed shape has
/// absolute lengths, and the default `margin-box` is left out.
fn shape_outside(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(mut v) = crate::props_ext::image_or_none(c, ctx) {
        let cc = crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
        if let Some(comp) = c.first().and_then(|one| crate::extra_props::serialize_images_computed(one, ctx, cc, true)) {
            v.comp = comp;
        }
        return Some(v);
    }
    let (mut reference, mut shape) = (None, None);
    for p in c {
        match shape_box(p) {
            Some(b) if reference.is_none() => reference = Some(b),
            None if shape.is_none() && matches!(p, [Token::Function(f), ..] if !f.eq_ignore_ascii_case("url")) => shape = Some(*p),
            _ => return None,
        }
    }
    let toks = c.join(&Token::Whitespace);
    crate::cssom::longhand_valid(PropId::ClipPath, &toks).then_some(())?;
    // The reference box left out here is `margin-box`, not `clip-path`'s `border-box`.
    let spec = match shape {
        Some(s) => {
            let spec = crate::clip_shape::ser_clip_path_specified(s)?;
            match reference {
                Some(b) => format!("{spec} {b}"),
                None => spec,
            }
        }
        None => reference?.to_owned(),
    };
    let comp = match shape {
        Some(s) => {
            // Keep path command relativity for interpolation with shape().
            let (cp, css) = crate::effects::parse_clip_path_ext(s, ctx)?;
            let s = css.unwrap_or_else(|| crate::cssom_serialize_fx::clip_path(&cp));
            match reference {
                Some(b) if b != "margin-box" => format!("{s} {b}"),
                _ => s,
            }
        }
        None => reference?.to_owned(),
    };
    Some(Val { spec, comp })
}

/// CSSOM exposes shape-outside paths in absolute coordinates.
pub(crate) fn computed_path(css: &str) -> Option<String> {
    let tokens = crate::tokenize(css);
    let parts = crate::values::split_components(&tokens);
    let (_, args) = crate::values::comp_function(parts.first()?)?;
    let path = crate::clip_shape::parse_path_fn(args, true)?;
    Some(match parts.get(1) {
        Some(reference) => format!("{path} {}", shape_box(reference)?),
        None => path,
    })
}

/// `<length-percentage [0,∞]>`, computed with absolute lengths; a `calc()` below zero clamps to zero.
pub(crate) fn non_negative_lp(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if crate::values::negative_literal(one) {
        return None;
    }
    let lp = crate::calc::parse_length_percentage(one, ctx)?;
    Some(Val { spec: ser_lp(one)?, comp: lp_computed(&crate::cascade::non_negative(lp)) })
}

/// `<opacity-value>`: a percentage reads as its number; the computed value is clamped to [0, 1].
pub(crate) fn alpha_value(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let n = crate::calc::parse_number_or_percentage(one, ctx)?;
    let n = if n.is_nan() { 0.0 } else { n.clamp(0.0, 1.0) };
    Some(Val { spec: ser_num_or_pct_as_num(one)?, comp: num(n) })
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};

    #[test]
    fn shape_interpolation_preserves_command_kinds_and_resolves_arc_defaults() {
        let engine = crate::StyleEngine::new();
        let style = |s: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(
            &format!("shape-outside: {s} padding-box")), Default::default());
        let path = style("path('M2 4 s2 6 8 10 t3 4')");
        let shape = style("shape(from 4px 6px, smooth by 4px 8px with 0px 2px, smooth by 7px 8px)");
        let id = crate::PropId::ShapeOutside;
        let mut sample = path.clone();
        assert_eq!(read(&path, id.name()), r#"path("M 2 4 S 4 10 10 14 T 13 18") padding-box"#);
        assert!(crate::is_interpolable_pair(id, &path, &shape));
        crate::interpolate_property(id, &path, &shape, 0.5, &mut sample);
        assert_eq!(read(&sample, id.name()), "shape(from 3px 5px, smooth by 6px 9px with 1px 4px, smooth by 5px 6px) padding-box");
        let a = style("shape(from 0 0, arc to 10px 20px of 6px large)");
        let b = style("path('M0 0 A10 14 90 0 1 30 40')");
        crate::interpolate_property(id, &a, &b, 0.5, &mut sample);
        assert_eq!(read(&sample, id.name()), "shape(from 0px 0px, arc to 20px 30px of 8px 10px cw large rotate 45deg) padding-box");
        crate::interpolate_property(id, &a, &b, 1., &mut sample);
        assert_eq!(read(&sample, id.name()), "shape(from 0px 0px, arc to 30px 40px of 10px 14px cw rotate 90deg) padding-box");
        assert!(!crate::is_interpolable_pair(id, &a, &style("path('M0 0 a10 14 90 0 1 30 40')")));
        assert!(!crate::is_interpolable_pair(id, &a, &style("path('M0 0 Q10 14 30 40')")));
    }

    #[test]
    fn shapes_compute_absolute_lengths_and_drop_the_default_box() {
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        assert_eq!(style("shape-margin:calc(10% + 2px)").box_style.shape_margin(200.0), 22.0);
        let circle = style("shape-outside:content-box circle(2em)");
        assert!(matches!(circle.box_style.shape_outside_geometry(), Some(crate::ClipPath::Circle { .. })));
        let inset = style("shape-outside:inset(10% 20px round 25% / 50%) border-box");
        assert_eq!(inset.box_style.shape_inset(200., 100.), Some(([10.,20.,10.,20.], [[40.,40.];4])));
        let so = |v: &str| read(&style(&format!("font-size: 40px; shape-outside: {v}")), "shape-outside");
        assert_eq!(so("circle(calc(10px + 0.5em) at -50% 50%) border-box"), "circle(30px at -50% 50%) border-box");
        assert_eq!(so("polygon(1em 2em) margin-box"), "polygon(40px 80px)");
        assert_eq!(so("ellipse(at 50%)"), "ellipse(at 50% 50%)");
        assert_eq!(so("polygon(10cm 20cm)"), "polygon(377.953px 755.906px)");
        assert_eq!(so("inset(10cm round 10cm / 10cm 20cm)"), "inset(377.953px round 377.953px / 377.953px 755.906px)");
        assert_eq!(so("ellipse(10px)"), "none");
        assert_eq!(so("path('m1 2 3 4z h5')"), r#"path("M 1 2 L 4 6 Z H 6")"#);
        assert_eq!(so("content-box"), "content-box");
        assert_eq!(so("path(\"M 10 10 L 20 20 Z\") border-box"), "path(\"M 10 10 L 20 20 Z\") border-box");
        assert_eq!(so("shape(from 5px 5px, line to 10px 10%) border-box"), "shape(from 5px 5px, line to 10px 10%) border-box");
        assert_eq!(read(&style("font-size: 40px; shape-margin: calc(10px - 0.5em)"), "shape-margin"), "0px");
        assert_eq!(read(&style("shape-margin: 50%"), "shape-margin"), "50%");
        assert_eq!(read(&style("shape-image-threshold: 300%"), "shape-image-threshold"), "1");
        assert_eq!(read(&style(""), "shape-image-threshold"), "0");
        let ser = |p: &str, v: &str| crate::cssom::get_inline_property(&format!("{p}: {v}"), p);
        assert_eq!(ser("shape-image-threshold", "50%"), "0.5");
        assert_eq!(ser("shape-margin", "0"), "0px");
        assert_eq!(ser("shape-margin", "-1px"), "");
        assert_eq!(ser("shape-outside", "border-box fill-box"), "");
    }
}
