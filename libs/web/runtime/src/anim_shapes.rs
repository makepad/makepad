//! Sample clip-path while retaining the geometry box and command metadata.
#![forbid(unsafe_code)]

use super::ext_prop;
use crate::anim_interp::{clip_path_interpolable, mix_clip_path, mix_commands, mix_shape_rounding, shape_box};
use makepad_web_css::{ComputedStyle, PropId};

pub(super) fn interpolate(a: &ComputedStyle, b: &ComputedStyle, p: f32, out: &mut ComputedStyle) {
    let pick = if p < 0.5 { a } else { b };
    let prop = PropId::ClipPath;
    let (x, bx) = shape_box(ext_prop(a, prop));
    let (y, by) = shape_box(ext_prop(b, prop));
    let (ca, cb) = (&a.box_style.clip_path, &b.box_style.clip_path);
    let commands = x.zip(y).filter(|_| bx == by).and_then(|(x,y)| mix_commands(x,y,p));
    let css = if let Some(css) = commands {
        out.box_style.clip_path = makepad_web_css::ClipPath::None;
        Some(if bx == "border-box" { css } else { format!("{css} {bx}") })
    } else if bx == by && clip_path_interpolable(ca, cb) {
        out.box_style.clip_path = mix_clip_path(ca, cb, p);
        let rounded = [x, y].into_iter().flatten().any(|s| s.contains(" / ") || s.contains("round ") && s.starts_with("polygon("));
        // Both endpoints left the position of their `circle()` / `ellipse()` out.
        let centered = |s: Option<&str>| s.is_some_and(|s| {
            (s.starts_with("circle(") || s.starts_with("ellipse(")) && !s.contains(" at ") && !s.contains("(at ")
        });
        if centered(x) && centered(y) {
            let css = makepad_web_css::basic_shape_css(&out.box_style.clip_path, true);
            Some(if bx == "border-box" { css } else { format!("{css} {bx}") })
        } else if bx == "border-box" && !rounded { None } else {
            if let Some(e) = &mut out.box_style.ext { e.set_extra(prop, None); }
            let serialize = |style: &ComputedStyle| makepad_web_css::serialize_computed_property(
                style, None, None, Default::default(), prop.name());
            let mut mixed = serialize(out);
            if rounded {
                let ca = x.map(str::to_owned).unwrap_or_else(|| serialize(a));
                let cb = y.map(str::to_owned).unwrap_or_else(|| serialize(b));
                if let Some(css) = mix_shape_rounding(&ca, &cb, &mixed, p) { mixed = css; }
            }
            Some(if bx == "border-box" { mixed } else { format!("{mixed} {bx}") })
        }
    } else {
        out.box_style.clip_path = pick.box_style.clip_path.clone();
        ext_prop(pick, prop).map(str::to_owned)
    };
    if css.is_some() || out.box_style.ext.is_some() {
        out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, css);
    }
}
