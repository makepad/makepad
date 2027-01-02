#![forbid(unsafe_code)]
//! Resolved values (CSSOM §9) of the box-edge, border, inset, overflow,
//! background and mask longhands and shorthands, split from `cssom_serialize.rs`.
use crate::cssom_serialize::{color_of, keyword, lp, lp_computed, px, sides, size, size_computed};
use crate::cssom_serialize_fx::{bg_repeat, bg_size, images, list_layers, mask, position};
use crate::style::*;
use crate::writing_mode::side_index;
use crate::prop_id::PropId;
use makepad_web_types::{BorderStyle, Rect, Size};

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
    let four = |f: &dyn Fn(usize) -> String| sides(std::array::from_fn(|s| f(s)));
    let margin = |s: usize| {
        if let Some(rect) = border_box.filter(|_| b.has_block_step()) {
            let mode = style.inherited.writing_mode();
            let (start, end, extent, basis) = if mode.is_block_rtl() { (1, 3, rect.width, h) }
                else if mode.is_vertical() { (3, 1, rect.width, h) } else { (0, 2, rect.height, w) };
            let used = |i| b.margin.side(i).resolve(basis).unwrap_or(0.0);
            if s == start || s == end {
                if let Some((a, z)) = b.block_step_margins(extent, used(start), used(end)) {
                    return px(if s == start { a } else { z });
                }
            }
        }
        size(b.margin.side(s), w, "auto")
    };
    let inset = |side: usize| {
        let v = b.pos.inset.side(side);
        if b.position == Position::Static || border_box.is_none() || b.display == Display::Contents {
            size_computed(v, "auto")
        } else {
            size(v, if side % 2 == 0 { h } else { w }, "auto")
        }
    };
    let border_color = |s: usize| {
        let id = crate::logical::EdgeGroup::BorderColor.sides()[s];
        color_of(style, id, b.paint.border_color[s])
    };
    let border_side = |s: usize| format!("{} {} {}", px(b.border_width.sides()[s]), b.border_style_css(s), border_color(s));
    Some(match key {
    "margin" => four(&margin),
    "padding" => four(&|s| lp(b.padding.side(s), w)),
    "inset" => four(&inset),
    "border-width" => four(&|s| px(b.border_width.sides()[s])),
    "border-style" => four(&|s| b.border_style_css(s)),
    "border-color" => four(&border_color),
    "border-radius" => {
        let h_str = four(&|s| lp_computed(&b.paint.border_radius[s]));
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
    "top" | "right" | "bottom" | "left" => inset(side_index(key).unwrap()),
    "overflow" => {
        let (x, y) = (keyword(b.overflow_x), keyword(b.overflow_y));
        if x == y { x } else { format!("{x} {y}") }
    }
    "overflow-x" => keyword(b.overflow_x),
    "overflow-y" => keyword(b.overflow_y),
    "background-color" => color_of(style, PropId::BackgroundColor, b.paint.background_color),
    "background" => {
        // A shorthand can't express lists of unequal lengths. Preserve image
        // functions and their internal commas when pairing the longhands.
        let p = &b.paint;
        let ext = b.ext.as_deref();
        let images = ext.and_then(|e| e.extra(PropId::BackgroundImage))
            .map(crate::extra_props::split_layer_strings).unwrap_or_else(|| {
                if p.background_images.is_empty() { vec!["none".to_owned()] }
                else { p.background_images.iter().map(crate::cssom_serialize_fx::image).collect() }
            });
        let attachments: Vec<_> = ext.and_then(|e| e.extra(PropId::BackgroundAttachment)).unwrap_or("scroll").split(", ").collect();
        let clips = ext.and_then(|e| e.bg_clips_css.as_ref());
        let n = images.len();
        if [attachments.len(), p.background_repeats.len(), p.background_positions.len(), p.background_sizes.len(),
            p.background_origins.len(), clips.map_or(p.background_clips.len(), Vec::len)].iter().any(|&len| len != n) {
            return Some(String::new());
        }
        let mut layers = Vec::with_capacity(n);
        for (i, image) in images.iter().enumerate() {
            let prefix = if i + 1 == n { color_of(style, PropId::BackgroundColor, p.background_color) + " " } else { String::new() };
            let clip = clips.map_or_else(|| keyword(p.background_clips[i]), |v| v[i].to_owned());
            layers.push(format!("{prefix}{image} {} {} {} / {} {} {clip}", bg_repeat(&p.background_repeats[i]),
                attachments[i], position(&p.background_positions[i]), bg_size(&p.background_sizes[i]), keyword(p.background_origins[i])));
        }
        layers.join(", ")
    }
    "background-image" => b.ext.as_ref().and_then(|e| e.extra(PropId::BackgroundImage))
        .map(str::to_owned).unwrap_or_else(|| images(&b.paint.background_images)),
    "background-size" => list_layers(b.paint.background_sizes.iter(), bg_size),
    "background-position" => list_layers(b.paint.background_positions.iter(), position),
    "background-position-x" | "background-position-y" => {
        let is_y = key == "background-position-y";
        let id = if is_y { PropId::BackgroundPositionY } else { PropId::BackgroundPositionX };
        b.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned)
            .unwrap_or_else(|| list_layers(b.bg_position_axis_iter(is_y), lp_computed))
    }
    "background-repeat" => list_layers(b.paint.background_repeats.iter(), bg_repeat),
    "background-origin" => list_layers(b.paint.background_origins.iter(), |o| keyword(*o)),
    "background-clip" => b.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref())
        .map(|v| v.join(", "))
        .unwrap_or_else(|| list_layers(b.paint.background_clips.iter(), |o| keyword(*o))),
    "mask" | "mask-image" | "mask-size" | "mask-position" | "mask-repeat" | "mask-origin" | "mask-clip" | "mask-mode"
    | "mask-composite" => mask(b, b.mask_layers(), key),
    k => {
        let (group, name) = k.split_once('-').unwrap_or((k, ""));
        let s = name.split('-').next().and_then(side_index);
        match (group, s, name.rsplit('-').next()) {
            ("margin", Some(s), _) => margin(s),
            ("padding", Some(s), _) => lp(b.padding.side(s), w),
            ("border", Some(s), Some("width")) => px(b.border_width.sides()[s]),
            ("border", Some(s), Some("style")) => b.border_style_css(s),
            ("border", Some(s), Some("color")) => border_color(s),
            ("border", Some(s), _) if !name.contains('-') => border_side(s),
            ("border", _, Some("radius")) => {
                let corner = ["top-left", "top-right", "bottom-right", "bottom-left"]
                    .iter().position(|c| name.strip_suffix("-radius") == Some(*c));
                corner.map(|c| {
                    let hs = lp_computed(&b.paint.border_radius[c]);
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

impl BoxStyle {
    /// The computed `border-*-style` of side `s` (top, right, bottom, left), with the 3D
    /// keywords the used style draws as solid.
    pub fn border_style_css(&self, s: usize) -> String {
        self.border_relief(s).map_or_else(|| keyword(self.paint.border_style[s]), str::to_owned)
    }

    /// The computed relief style participates in collapsed-border conflicts
    /// even when the painter represents its stroke as solid.
    pub fn border_relief(&self, s: usize) -> Option<&str> {
        const IDS: [PropId; 4] = [PropId::BorderTopStyle, PropId::BorderRightStyle, PropId::BorderBottomStyle, PropId::BorderLeftStyle];
        self.ext.as_deref().and_then(|e| e.extra(IDS[s])).filter(|_| self.paint.border_style[s] == BorderStyle::Solid)
    }

    /// The 3D keyword of an `outline-style` whose used style is solid.
    pub fn outline_relief(&self) -> Option<&str> {
        self.ext.as_deref().and_then(|e| e.extra(PropId::OutlineStyle)).filter(|_| self.paint.outline_style == BorderStyle::Solid)
    }

    /// The computed `outline-style`.
    pub fn outline_style_css(&self) -> String {
        match self.outline_relief() {
            _ if self.paint.outline_auto => "auto".to_owned(),
            Some(relief) => relief.to_owned(),
            None => keyword(self.paint.outline_style),
        }
    }
}
