//! Sample clip-path while retaining the geometry box and command metadata.
#![forbid(unsafe_code)]

use super::ext_prop;
use crate::anim_interp::{clip_path_interpolable, mix_commands, shape_box, shape_rounding, Blend};
use std::borrow::Cow;
use makepad_web_css::{ComputedStyle, PropId};

/// Pair basic shapes only in the same reference box (CSS Shapes 1 §4.1).
/// An incompatible additive pair leaves the keyframe intact.
pub(crate) fn sample_clip_path(a: &ComputedStyle, b: &ComputedStyle, op: Blend, out: &mut ComputedStyle) {
    let prop = PropId::ClipPath;
    let (x, bx) = shape_box(ext_prop(a, prop));
    let (y, by) = shape_box(ext_prop(b, prop));
    let (ca, cb) = (&a.box_style.fx.clip_path, &b.box_style.fx.clip_path);
    let with_box = |css: String| if bx == "border-box" { css } else { format!("{css} {bx}") };
    let commands = match op {
        Blend::Mix(p) if bx == by => x.zip(y).and_then(|(x, y)| mix_commands(x, y, p, false)),
        _ => None,
    };
    let css = if let Some(css) = commands {
        out.box_style.fx_mut().clip_path = makepad_web_css::ClipPath::None;
        Some(with_box(css))
    } else if bx == by && clip_path_interpolable(ca, cb) {
        out.box_style.fx_mut().clip_path = op.basic_shape(ca, cb);
        let rounded = [x, y].into_iter().flatten().any(|s| s.contains(" / ") || s.contains("round ") && s.starts_with("polygon("));
        // Both endpoints left the position of their `circle()` / `ellipse()` out.
        let centered = |s: Option<&str>| s.is_some_and(|s| {
            (s.starts_with("circle(") || s.starts_with("ellipse(")) && !s.contains(" at ") && !s.contains("(at ")
        });
        if matches!(op, Blend::Mix(_)) && centered(x) && centered(y) {
            let css = makepad_web_css::basic_shape_css(&out.box_style.fx.clip_path, true);
            Some(with_box(css))
        } else if bx == "border-box" && !rounded { None } else {
            // Serialize the new typed shape, then add elliptical inset and polygon radii from the text.
            if let Some(e) = &mut out.box_style.ext { e.set_extra(prop, None); }
            let serialize = |style: &ComputedStyle| makepad_web_css::serialize_computed_property(
                style, None, None, Default::default(), prop.name());
            let mut mixed = serialize(out);
            if rounded {
                let ca = x.map(Cow::Borrowed).unwrap_or_else(|| Cow::Owned(serialize(a)));
                let cb = y.map(Cow::Borrowed).unwrap_or_else(|| Cow::Owned(serialize(b)));
                if let Some(css) = shape_rounding(&ca, &cb, &mixed, op) { mixed = css; }
            }
            Some(with_box(mixed))
        }
    } else {
        if matches!(op, Blend::Add) { return; }
        let pick = op.pick(a, b);
        out.box_style.fx_mut().clip_path = pick.box_style.fx.clip_path.clone();
        ext_prop(pick, prop).map(str::to_owned)
    };
    if css.is_some() || out.box_style.ext.is_some() {
        out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, css);
    }
}
