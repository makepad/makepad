#![forbid(unsafe_code)]
//! Resolved values (CSSOM §9) of the box-edge, border, inset, overflow,
//! background and mask longhands and shorthands, split from `cssom_serialize.rs`.
use crate::cssom_serialize::{color, keyword, lp, lp_computed, px, sides, size, size_computed, edge};
use crate::cssom_serialize_fx::{bg_repeat, bg_size, images, list_layers, mask, position};
use crate::style::*;
use makepad_web_types::{Color, Rect, Size};

/// The resolved value of `key` when it names a margin, padding, inset, border,
/// overflow, background or mask property; `None` for every other property.
pub(crate) fn serialize_edges_and_layers(
    style: &ComputedStyle,
    border_box: Option<Rect>,
    cb_size: Size,
    key: &str,
) -> Option<String> {
    let b = &style.box_style;
    let (w, h) = (cb_size.width, cb_size.height);
    let side = |name: &str| ["top", "right", "bottom", "left"].iter().position(|s| *s == name);
    let four = |f: &dyn Fn(usize) -> String| sides(std::array::from_fn(|s| f(s)));
    let color_of = |id: PropId, fallback: Color| -> String {
        b.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned).unwrap_or_else(|| color(fallback))
    };
    let border_color_id = |s: usize| match s {
        0 => PropId::BorderTopColor,
        1 => PropId::BorderRightColor,
        2 => PropId::BorderBottomColor,
        _ => PropId::BorderLeftColor,
    };
    let border_side = |s: usize| format!("{} {} {}", px(edge(b, s)), keyword(b.border_style[s]), color_of(border_color_id(s), b.border_color[s]));
    Some(match key {
    "margin" => four(&|s| size(b.margin.side(s), w, "auto")),
    "padding" => four(&|s| lp(b.padding.side(s), w)),
    "inset" => four(&|s| if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
        size_computed(b.inset.side(s), "auto")
    } else {
        size(b.inset.side(s), if s % 2 == 0 { h } else { w }, "auto")
    }),
    "border-width" => four(&|s| px(edge(b, s))),
    "border-style" => four(&|s| keyword(b.border_style[s])),
    "border-color" => four(&|s| color_of(border_color_id(s), b.border_color[s])),
    "border-radius" => {
        let h_str = four(&|s| lp_computed(&b.border_radius[s]));
        if let Some(vr) = b.ext.as_ref().and_then(|e| e.border_radius_v.as_ref()) {
            let v_str = four(&|s| lp_computed(&vr[s]));
            if v_str != h_str { format!("{h_str} / {v_str}") } else { h_str }
        } else {
            h_str
        }
    }
    "border" => {
        let all: [String; 4] = std::array::from_fn(border_side);
        if all.iter().all(|s| *s == all[0]) { all[0].clone() } else { String::new() }
    }
    "top" | "bottom" => {
        let s = b.inset.side(side(key).unwrap());
        if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
            size_computed(s, "auto")
        } else {
            size(s, h, "auto")
        }
    }
    "left" | "right" => {
        let s = b.inset.side(side(key).unwrap());
        if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
            size_computed(s, "auto")
        } else {
            size(s, w, "auto")
        }
    }
    "overflow" => {
        let (x, y) = (keyword(b.overflow_x), keyword(b.overflow_y));
        if x == y { x } else { format!("{x} {y}") }
    }
    "overflow-x" => keyword(b.overflow_x),
    "overflow-y" => keyword(b.overflow_y),
    "background-color" | "background" => color_of(PropId::BackgroundColor, b.background_color),
    "background-image" => b.ext.as_ref().and_then(|e| e.extra(PropId::BackgroundImage))
        .map(str::to_owned).unwrap_or_else(|| images(&b.background_images)),
    "background-size" => list_layers(&b.background_sizes, bg_size),
    "background-position" => list_layers(&b.background_positions, position),
    "background-position-x" | "background-position-y" => {
        let is_y = key == "background-position-y";
        let id = if is_y { PropId::BackgroundPositionY } else { PropId::BackgroundPositionX };
        b.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned)
            .unwrap_or_else(|| list_layers(&b.bg_position_axis(is_y), lp_computed))
    }
    "background-repeat" => list_layers(&b.background_repeats, bg_repeat),
    "background-origin" => list_layers(&b.background_origins, |o| keyword(*o)),
    "background-clip" => b.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref())
        .map(|v| v.join(", "))
        .unwrap_or_else(|| list_layers(&b.background_clips, |o| keyword(*o))),
    "mask" | "mask-image" | "mask-size" | "mask-position" | "mask-repeat" | "mask-origin" | "mask-clip" | "mask-mode"
    | "mask-composite" => mask(b, b.mask.as_deref().unwrap_or(&MaskStyle::default()), key),
    k => {
        let (group, name) = k.split_once('-').unwrap_or((k, ""));
        let s = name.split('-').next().and_then(side);
        match (group, s, name.rsplit('-').next()) {
            ("margin", Some(s), _) => size(b.margin.side(s), w, "auto"),
            ("padding", Some(s), _) => lp(b.padding.side(s), w),
            ("border", Some(s), Some("width")) => px(edge(b, s)),
            ("border", Some(s), Some("style")) => keyword(b.border_style[s]),
            ("border", Some(s), Some("color")) => color_of(border_color_id(s), b.border_color[s]),
            ("border", Some(s), _) if !name.contains('-') => border_side(s),
            ("border", _, Some("radius")) => {
                let corner = ["top-left", "top-right", "bottom-right", "bottom-left"]
                    .iter().position(|c| name.strip_suffix("-radius") == Some(*c));
                corner.map(|c| {
                    let hs = lp_computed(&b.border_radius[c]);
                    if let Some(vr) = b.ext.as_ref().and_then(|e| e.border_radius_v.as_ref()) {
                        let vs = lp_computed(&vr[c]);
                        if vs != hs { return format!("{hs} {vs}"); }
                    }
                    hs
                }).unwrap_or_default()
            }
            _ => return None,
        }
    }
    })
}
