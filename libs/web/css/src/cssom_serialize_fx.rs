//! Computed-value CSSOM serialization for backgrounds, masks, gradients,
//! clip-paths, and filters (split out from `cssom_serialize.rs`).
#![forbid(unsafe_code)]

use crate::cssom_serialize::{color, keyword, lp_computed, px, sides};
use crate::style::*;
use crate::values::{LengthOrAuto, LengthPercentage};

/// Serializes a per-layer property's own computed list (CSS Backgrounds 3 §3.1).
pub(crate) fn list_layers<T>(list: &[T], f: impl Fn(&T) -> String) -> String {
    list.iter().map(f).collect::<Vec<_>>().join(", ")
}

pub(crate) fn images(list: &[BackgroundImage]) -> String {
    if list.is_empty() { "none".into() } else { list.iter().map(image).collect::<Vec<_>>().join(", ") }
}

pub(crate) fn bg_size(s: &BackgroundSize) -> String {
    match s {
        BackgroundSize::Auto => "auto".into(),
        BackgroundSize::Cover => "cover".into(),
        BackgroundSize::Contain => "contain".into(),
        BackgroundSize::Explicit(LengthOrAuto::Auto, LengthOrAuto::Auto) => "auto".into(),
        BackgroundSize::Explicit(w, h) => format!("{} {}", size_kw(w), size_kw(h)),
    }
}

fn size_kw(v: &LengthOrAuto) -> String {
    match v {
        LengthOrAuto::Length(l) => lp_computed(l),
        _ => "auto".into(),
    }
}

pub(crate) fn bg_repeat(r: &BackgroundRepeat) -> String {
    use RepeatAxis as R;
    match (r.x, r.y) {
        (R::Repeat, R::NoRepeat) => "repeat-x".into(),
        (R::NoRepeat, R::Repeat) => "repeat-y".into(),
        (x, y) if x == y => keyword(x),
        (x, y) => format!("{} {}", keyword(x), keyword(y)),
    }
}

/// A mask longhand or the canonical `mask` shorthand.
pub(crate) fn mask(b: &BoxStyle, m: &MaskStyle, key: &str) -> String {
    let img_s = || {
        b.ext
            .as_ref()
            .and_then(|e| e.extra(PropId::MaskImage))
            .map(str::to_owned)
            .unwrap_or_else(|| images(&m.images))
    };
    let orig_s = || {
        b.ext
            .as_ref()
            .and_then(|e| e.extra(PropId::MaskOrigin))
            .map(str::to_owned)
            .unwrap_or_else(|| list_layers(&m.origins, |o| keyword(*o)))
    };
    let clip_s = || {
        b.ext
            .as_ref()
            .and_then(|e| e.extra(PropId::MaskClip))
            .map(str::to_owned)
            .unwrap_or_else(|| list_layers(&m.clips, |c| c.map_or_else(|| "no-clip".into(), keyword)))
    };
    let comp_s = || {
        b.ext
            .as_ref()
            .and_then(|e| e.mask_composites_css.as_ref())
            .map(|v| v.join(", "))
            .unwrap_or_else(|| list_layers(&m.composites, |c| keyword(*c)))
    };
    match key {
        "mask" => {
            let mut vals = vec![
                img_s(),
                list_layers(&m.positions, position),
                list_layers(&m.sizes, bg_size),
                list_layers(&m.repeats, bg_repeat),
                orig_s(),
                clip_s(),
                comp_s(),
                list_layers(&m.modes, |md| keyword(*md)),
            ];
            let border = crate::mask_border::LONGHANDS.iter().zip(crate::mask_border::INITIAL);
            vals.extend(border.map(|(id, init)| b.ext.as_ref().and_then(|e| e.extra(*id)).unwrap_or(init).to_owned()));
            let s = crate::mask::rebuild_mask(&vals);
            if s.is_empty() { img_s() } else { s }
        }
        "mask-image" => img_s(),
        "mask-size" => list_layers(&m.sizes, bg_size),
        "mask-position" => list_layers(&m.positions, position),
        "mask-repeat" => list_layers(&m.repeats, bg_repeat),
        "mask-origin" => orig_s(),
        "mask-clip" => clip_s(),
        "mask-mode" => list_layers(&m.modes, |md| keyword(*md)),
        _ => comp_s(),
    }
}

pub(crate) fn image(i: &BackgroundImage) -> String {
    match i {
        BackgroundImage::None => "none".into(),
        BackgroundImage::Url(u) => format!("url(\"{u}\")"),
        BackgroundImage::Gradient(g) => gradient(g),
    }
}

pub(crate) fn position(p: &BackgroundPosition) -> String {
    format!("{} {}", lp_computed(&p.x), lp_computed(&p.y))
}

/// A gradient in its computed form: colours as `rgb()`, the default direction of a linear
/// gradient and the default ending shape and extent of a radial gradient left out, positions
/// always written.
pub(crate) fn gradient(g: &Gradient) -> String {
    let conic = matches!(g.shape, GradientShape::Conic { .. });
    let stop_pos = |p: &LengthPercentage| match p {
        LengthPercentage::Px(deg) if conic => format!("{}deg", if *deg == 0.0 { 0.0 } else { *deg }),
        other => lp_computed(other),
    };
    let stops = g.stops.iter().map(|s| {
        let mut out = color(s.color);
        if let Some(p) = &s.pos {
            out = format!("{out} {}", stop_pos(p));
        }
        if let Some(h) = &s.hint {
            out = format!("{out}, {}", stop_pos(h));
        }
        out
    });
    let (name, config) = match &g.shape {
        // The default direction, `to bottom`, is left out.
        GradientShape::Linear { angle_deg } if *angle_deg == 180.0 => ("linear-gradient", String::new()),
        GradientShape::Linear { angle_deg } => ("linear-gradient", format!("{angle_deg}deg")),
        GradientShape::LinearCorner(corner) => ("linear-gradient", corner.css().to_owned()),
        GradientShape::Radial { circle, extent, center } => {
            let size = match extent {
                RadialExtent::FarthestCorner => String::new(),
                RadialExtent::Circle(r) => format!("{} ", px(*r)),
                RadialExtent::Ellipse(rx, ry) => format!("{} {} ", lp_computed(rx), lp_computed(ry)),
                keyword_extent => format!("{} ", keyword(keyword_extent)),
            };
            let shape = if *circle && !matches!(extent, RadialExtent::Circle(_)) { "circle " } else { "" };
            let pos = position(center);
            let cfg = if pos == "50% 50%" {
                format!("{shape}{size}").trim_end().to_owned()
            } else {
                format!("{shape}{size}at {pos}")
            };
            ("radial-gradient", cfg)
        }
        GradientShape::Conic { from_deg, center } => {
            let pos = position(center);
            let mut parts = Vec::new();
            if *from_deg != 0.0 {
                parts.push(format!("from {from_deg}deg"));
            }
            if pos != "50% 50%" {
                parts.push(format!("at {pos}"));
            }
            ("conic-gradient", parts.join(" "))
        }
    };
    let repeating = if g.repeating { "repeating-" } else { "" };
    let config = if config.is_empty() { config } else { config + ", " };
    format!("{repeating}{name}({config}{})", stops.collect::<Vec<_>>().join(", "))
}

pub(crate) fn shape_radius(r: &ShapeRadius) -> String {
    match r {
        ShapeRadius::Length(l) => lp_computed(l),
        other => keyword(other),
    }
}

/// A basic shape in its computed form; with `omit_at`, a `circle()` or `ellipse()`
/// whose author left out the position serializes without it (CSS Shapes 1 §3.2.1:
/// an omitted position is not serialized).
pub fn basic_shape_css(c: &ClipPath, omit_at: bool) -> String {
    use ShapeRadius::ClosestSide;
    match c {
        ClipPath::Circle { r: ClosestSide, .. } if omit_at => "circle()".into(),
        ClipPath::Circle { r, .. } if omit_at => format!("circle({})", shape_radius(r)),
        ClipPath::Ellipse { rx: ClosestSide, ry: ClosestSide, .. } if omit_at => "ellipse()".into(),
        ClipPath::Ellipse { rx, ry, .. } if omit_at => format!("ellipse({} {})", shape_radius(rx), shape_radius(ry)),
        other => clip_path(other),
    }
}

/// A basic shape in its computed form (CSS Shapes 1 §3.2).
pub(crate) fn clip_path(c: &ClipPath) -> String {
    match c {
        ClipPath::None => "none".into(),
        ClipPath::Inset { edges, radii } => {
            let offsets = sides(std::array::from_fn(|s| lp_computed(edges.side(s))));
            if radii.iter().all(|r| *r == LengthPercentage::ZERO) {
                return format!("inset({offsets})");
            }
            // Corners shorten like sides: top-left, top-right, bottom-right, bottom-left.
            format!("inset({offsets} round {})", sides(std::array::from_fn(|s| lp_computed(&radii[s]))))
        }
        ClipPath::Circle { r: ShapeRadius::ClosestSide, at } => format!("circle(at {})", position(at)),
        ClipPath::Circle { r, at } => format!("circle({} at {})", shape_radius(r), position(at)),
        ClipPath::Ellipse { rx: ShapeRadius::ClosestSide, ry: ShapeRadius::ClosestSide, at } => {
            format!("ellipse(at {})", position(at))
        }
        ClipPath::Ellipse { rx, ry, at } => {
            format!("ellipse({} {} at {})", shape_radius(rx), shape_radius(ry), position(at))
        }
        ClipPath::Polygon { even_odd, points } => {
            let list = points.iter().map(|(x, y)| format!("{} {}", lp_computed(x), lp_computed(y)));
            let rule = if *even_odd { "evenodd, " } else { "" };
            format!("polygon({rule}{})", list.collect::<Vec<_>>().join(", "))
        }
    }
}

pub(crate) fn format_filter(f: &Filter) -> String {
    match *f {
        Filter::Blur(v) => format!("blur({})", px(v)),
        Filter::Brightness(v) => format!("brightness({v})"),
        Filter::Contrast(v) => format!("contrast({v})"),
        Filter::Grayscale(v) => format!("grayscale({v})"),
        Filter::Invert(v) => format!("invert({v})"),
        Filter::Opacity(v) => format!("opacity({v})"),
        Filter::Saturate(v) => format!("saturate({v})"),
        Filter::Sepia(v) => format!("sepia({v})"),
        Filter::HueRotate(v) => format!("hue-rotate({v}deg)"),
        Filter::DropShadow { x, y, blur, color: c } => format!("drop-shadow({} {} {} {})", color(c), px(x), px(y), px(blur)),
    }
}

/// A filter list in its computed form (Filter Effects 1 §5): amounts as numbers.
pub(crate) fn filters(list: &[Filter]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    list.iter().map(format_filter).collect::<Vec<_>>().join(" ")
}
