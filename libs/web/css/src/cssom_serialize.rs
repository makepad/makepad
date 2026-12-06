//! `getComputedStyle` serialization (CSSOM §9): resolved values of every
//! property the cascade computes.

use crate::style::*;
use crate::tokenizer::{serialize, Token};
use crate::values::{LengthOrAuto, LengthPercentage};
use crate::layout_props::{GridAutoFlow, GridLine, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use makepad_web_types::{Color, Rect, Size};

/// `top right bottom left`, collapsed to the shortest form that keeps them.
pub(crate) fn sides([top, right, bottom, left]: [String; 4]) -> String {
    if right != left {
        format!("{top} {right} {bottom} {left}")
    } else if top != bottom {
        format!("{top} {right} {bottom}")
    } else if top != right {
        format!("{top} {right}")
    } else {
        top
    }
}

fn color(c: Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, alpha(c.a))
    }
}

/// CSS Color 4 alpha: two decimals when they round-trip to the same byte, else three.
fn alpha(a: u8) -> f64 {
    let v = a as f64 / 255.0;
    let two = (v * 100.0).round() / 100.0;
    if (two * 255.0).round() as u8 == a { two } else { (v * 1000.0).round() / 1000.0 }
}

/// A unit enum's variant name as a CSS keyword (`InlineBlock` → `inline-block`).
fn keyword(value: impl std::fmt::Debug) -> String {
    let mut css = String::new();
    for c in format!("{value:?}").chars() {
        if c.is_ascii_uppercase() && !css.is_empty() {
            css.push('-');
        }
        css.push(c.to_ascii_lowercase());
    }
    css
}

/// A computed `<length-percentage>`: percentages stay percentages.
fn lp_computed(v: &LengthPercentage) -> String {
    match v {
        LengthPercentage::Px(p) => px(*p),
        LengthPercentage::Percent(p) => format!("{p}%"),
        LengthPercentage::Calc(n) => match &**n {
            crate::values::CalcNode::Value { px: l, percent } if *l < 0.0 => format!("calc({percent}% - {})", px(-l)),
            crate::values::CalcNode::Value { px: l, percent } => format!("calc({percent}% + {})", px(*l)),
            _ => format!("calc({})", px(n.resolve(0.0))),
        },
    }
}

fn size_kw(v: &LengthOrAuto) -> String {
    match v {
        LengthOrAuto::Length(l) => lp_computed(l),
        _ => "auto".into(),
    }
}

/// A per-layer list repeated or cut to the `n` image layers.
fn layers<T>(n: usize, list: &[T], f: impl Fn(&T) -> String) -> String {
    (0..n.max(1)).filter_map(|i| list.get(i % list.len().max(1)).map(&f)).collect::<Vec<_>>().join(", ")
}

fn images(list: &[BackgroundImage]) -> String {
    if list.is_empty() { "none".into() } else { list.iter().map(image).collect::<Vec<_>>().join(", ") }
}

fn bg_size(s: &BackgroundSize) -> String {
    match s {
        BackgroundSize::Auto => "auto".into(),
        BackgroundSize::Cover => "cover".into(),
        BackgroundSize::Contain => "contain".into(),
        BackgroundSize::Explicit(w, LengthOrAuto::Auto) => size_kw(w),
        BackgroundSize::Explicit(w, h) => format!("{} {}", size_kw(w), size_kw(h)),
    }
}

fn bg_repeat(r: &BackgroundRepeat) -> String {
    use RepeatAxis as R;
    match (r.x, r.y) {
        (R::Repeat, R::NoRepeat) => "repeat-x".into(),
        (R::NoRepeat, R::Repeat) => "repeat-y".into(),
        (x, y) if x == y => keyword(x),
        (x, y) => format!("{} {}", keyword(x), keyword(y)),
    }
}

/// A mask longhand; the shorthand reads as its images.
fn mask(m: &MaskStyle, key: &str) -> String {
    let n = m.images.len();
    match key {
        "mask" | "mask-image" => images(&m.images),
        "mask-size" => layers(n, &m.sizes, bg_size),
        "mask-position" => layers(n, &m.positions, position),
        "mask-repeat" => layers(n, &m.repeats, bg_repeat),
        "mask-origin" => layers(n, &m.origins, |o| keyword(*o)),
        "mask-clip" => layers(n, &m.clips, |c| c.map_or_else(|| "no-clip".into(), keyword)),
        "mask-mode" => layers(n, &m.modes, |m| keyword(*m)),
        _ => layers(n, &m.composites, |c| keyword(*c)),
    }
}

fn image(i: &BackgroundImage) -> String {
    match i {
        BackgroundImage::None => "none".into(),
        BackgroundImage::Url(u) => format!("url(\"{u}\")"),
        BackgroundImage::Gradient(g) => gradient(g),
    }
}

fn position(p: &BackgroundPosition) -> String {
    format!("{} {}", lp_computed(&p.x), lp_computed(&p.y))
}

/// A gradient in its computed form: colours as `rgb()`, the default direction of a linear
/// gradient and the default ending shape and extent of a radial gradient left out, positions
/// always written.
fn gradient(g: &Gradient) -> String {
    let conic = matches!(g.shape, GradientShape::Conic { .. });
    let stop_pos = |p: &LengthPercentage| match p {
        LengthPercentage::Percent(v) if conic => format!("{}deg", v * 3.6),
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
        GradientShape::Radial { circle, extent, center } => {
            let size = match extent {
                RadialExtent::FarthestCorner => String::new(),
                RadialExtent::Circle(r) => format!("{} ", px(*r)),
                RadialExtent::Ellipse(rx, ry) => format!("{} {} ", lp_computed(rx), lp_computed(ry)),
                keyword_extent => format!("{} ", keyword(keyword_extent)),
            };
            let shape = if *circle && !matches!(extent, RadialExtent::Circle(_)) { "circle " } else { "" };
            ("radial-gradient", format!("{shape}{size}at {}", position(center)))
        }
        GradientShape::Conic { from_deg, center } => {
            ("conic-gradient", format!("from {from_deg}deg at {}", position(center)))
        }
    };
    let repeating = if g.repeating { "repeating-" } else { "" };
    let config = if config.is_empty() { config } else { config + ", " };
    format!("{repeating}{name}({config}{})", stops.collect::<Vec<_>>().join(", "))
}

fn shape_radius(r: &ShapeRadius) -> String {
    match r {
        ShapeRadius::Length(l) => lp_computed(l),
        other => keyword(other),
    }
}

/// A basic shape in its computed form (CSS Shapes 1 §3.2).
fn clip_path(c: &ClipPath) -> String {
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
        ClipPath::Circle { r, at } => format!("circle({} at {})", shape_radius(r), position(at)),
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

/// A filter list in its computed form (Filter Effects 1 §5): amounts as numbers.
fn filters(list: &[Filter]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    let one = |f: &Filter| match *f {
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
    };
    list.iter().map(one).collect::<Vec<_>>().join(" ")
}

fn counter_list(list: &[(String, i32)]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    list.iter().map(|(n, v)| format!("{n} {v}")).collect::<Vec<_>>().join(" ")
}

fn content_items(items: &[ContentItem]) -> String {
    let style = |s: &ListStyleType| if *s == ListStyleType::Decimal { String::new() } else { format!(", {}", keyword(s)) };
    let one = |i: &ContentItem| match i {
        ContentItem::Text(s) => serialize(&[Token::String(s.clone())]),
        ContentItem::Counter { name, style: s } => format!("counter({name}{})", style(s)),
        ContentItem::Counters { name, sep, style: s } => {
            format!("counters({name}, {}{})", serialize(&[Token::String(sep.clone())]), style(s))
        }
        ContentItem::Attr(name) => format!("attr({name})"),
        ContentItem::Quote { open, visible, .. } => {
            format!("{}{}-quote", if *visible { "" } else { "no-" }, if *open { "open" } else { "close" })
        }
    };
    items.iter().map(one).collect::<Vec<_>>().join(" ")
}

fn px(v: f32) -> String {
    format!("{}px", if v == 0.0 { 0.0 } else { v })
}

fn lp(v: &LengthPercentage, base: f32) -> String {
    px(v.resolve(base))
}

fn size(v: &LengthOrAuto, base: f32, auto: &str) -> String {
    match v {
        LengthOrAuto::Length(l) => lp(l, base),
        LengthOrAuto::Auto => auto.to_owned(),
        LengthOrAuto::FitContent(Some(l)) => format!("fit-content({})", breadth(&TrackBreadth::Length(l.clone()))),
        k => keyword(k),
    }
}

fn breadth(b: &TrackBreadth) -> String {
    match b {
        TrackBreadth::Length(l) => match l {
            LengthPercentage::Percent(p) => format!("{p}%"),
            l => lp(l, 0.0),
        },
        TrackBreadth::Fr(f) => format!("{f}fr"),
        TrackBreadth::Auto => "auto".into(),
        TrackBreadth::MinContent => "min-content".into(),
        TrackBreadth::MaxContent => "max-content".into(),
    }
}

fn track(t: &TrackSize) -> String {
    match t {
        TrackSize::Single(b) => breadth(b),
        TrackSize::MinMax(a, b) => format!("minmax({}, {})", breadth(a), breadth(b)),
        TrackSize::FitContent(l) => format!("fit-content({})", breadth(&TrackBreadth::Length(l.clone()))),
    }
}

/// `[a b]`.
fn line_names(n: &[String]) -> String {
    format!("[{}]", n.join(" "))
}

/// A grid container's resolved track list (CSSOM §9): used sizes of the
/// explicit tracks with their line names.
/// The track list with used sizes: `sizes` holds one entry per explicit
/// track, the tracks of an auto repeat being all those the fixed entries
/// leave over; line names stay where they were declared.
fn used_tracks(entries: &[TrackEntry], sizes: &[f32]) -> String {
    let fixed: usize = entries.iter().map(|e| match e {
        TrackEntry::Size(_) => 1,
        TrackEntry::Repeat(TrackRepeat::Count(n), s) => *n as usize * s.len(),
        _ => 0,
    }).sum();
    let auto = sizes.len().saturating_sub(fixed);
    let mut sizes = sizes.iter();
    let mut out = Vec::new();
    for e in entries {
        let n = match e {
            TrackEntry::LineNames(n) => {
                out.push(line_names(n));
                continue;
            }
            TrackEntry::Size(_) => 1,
            TrackEntry::Repeat(TrackRepeat::Count(c), s) => *c as usize * s.len(),
            TrackEntry::Repeat(..) => auto,
        };
        out.extend(sizes.by_ref().take(n).map(|v| px(*v)));
    }
    out.join(" ")
}

fn areas(list: &[crate::layout_props::GridArea]) -> String {
    let rows = list.iter().map(|a| a.row_end).max().unwrap_or(0);
    let cols = list.iter().map(|a| a.col_end).max().unwrap_or(0);
    let mut grid = vec![vec!["."; cols]; rows];
    for a in list {
        for row in &mut grid[a.row_start..a.row_end] {
            row[a.col_start..a.col_end].fill(&a.name);
        }
    }
    if grid.is_empty() { "none".into() } else { grid.iter().map(|r| format!("\"{}\"", r.join(" "))).collect::<Vec<_>>().join(" ") }
}

fn tracks(entries: &[TrackEntry]) -> String {
    if entries.is_empty() {
        return "none".into();
    }
    let list: Vec<String> = entries.iter().map(|e| match e {
        TrackEntry::LineNames(n) => line_names(n),
        TrackEntry::Size(t) => track(t),
        TrackEntry::Repeat(count, sizes) => {
            let count = match count {
                TrackRepeat::Count(n) => n.to_string(),
                TrackRepeat::AutoFill => "auto-fill".into(),
                TrackRepeat::AutoFit => "auto-fit".into(),
            };
            format!("repeat({count}, {})", sizes.iter().map(track).collect::<Vec<_>>().join(" "))
        }
    }).collect();
    list.join(" ")
}

fn grid_line(l: &GridLine) -> String {
    match l {
        GridLine::Auto => "auto".into(),
        GridLine::Line(n) => n.to_string(),
        GridLine::Span(n) => format!("span {n}"),
        GridLine::Named(name, 0) => name.to_string(),
        GridLine::Named(name, n) => format!("{n} {name}"),
        GridLine::SpanNamed(1, name) => format!("span {name}"),
        GridLine::SpanNamed(n, name) => format!("span {n} {name}"),
    }
}

/// Serializes the resolved value of `prop` (CSSOM §9) for `getComputedStyle`.
/// Lengths come out in `px`, colours as `rgb()`/`rgba()`, keywords lowercase.
/// `border_box`/`content_box` are the element's boxes when it is laid out;
/// `cb_size` is its containing block, which percentages resolve against.
pub fn serialize_computed_property(
    style: &ComputedStyle,
    border_box: Option<Rect>,
    content_box: Option<Rect>,
    cb_size: Size,
    prop: &str,
) -> String {
    serialize_computed_property_with_grid(style, border_box, content_box, cb_size, None, prop)
}

/// [`serialize_computed_property`] for a laid-out grid container:
/// `used_grid` holds the used sizes of its explicit `(columns, rows)`, which
/// `grid-template-columns`/`-rows` report.
pub fn serialize_computed_property_with_grid(
    style: &ComputedStyle,
    border_box: Option<Rect>,
    content_box: Option<Rect>,
    cb_size: Size,
    used_grid: Option<(&[f32], &[f32])>,
    prop: &str,
) -> String {
    let b = &style.box_style;
    let i = &style.inherited;
    if prop.starts_with("--") {
        return style.custom_properties.get(prop).map(|t| serialize(t).trim().to_owned()).unwrap_or_default();
    }
    let key = prop.to_ascii_lowercase();
    let key = canonical_property(&key);
    let (w, h) = (cb_size.width, cb_size.height);
    let side = |name: &str| ["top", "right", "bottom", "left"].iter().position(|s| *s == name);
    let four = |f: &dyn Fn(usize) -> String| sides(std::array::from_fn(|s| f(s)));
    let border_side = |s: usize| format!("{} {} {}", px(edge(b, s)), keyword(b.border_style[s]), color(b.border_color[s]));
    match key {
        "display" => keyword(b.display),
        "-webkit-line-clamp" => b.line_clamp.map_or_else(|| "none".into(), |n| n.to_string()),
        "line-clamp" => match &b.std_line_clamp {
            None => "none".into(),
            Some(clamp) => {
                let lines = clamp.lines.map_or_else(|| "auto".to_string(), |n| n.to_string());
                match clamp.ellipsis.as_deref() {
                    Some("\u{2026}") => lines,
                    Some(text) => format!("{lines} {}", serialize(&[Token::String(text.to_string())])),
                    None => format!("{lines} no-ellipsis"),
                }
            }
        },
        "-webkit-box-orient" => if b.box_orient_vertical { "vertical" } else { "horizontal" }.into(),
        "position" => keyword(b.position),
        "float" => keyword(b.float),
        "clear" => keyword(b.clear),
        "box-sizing" => keyword(b.box_sizing),
        "visibility" => keyword(i.visibility),
        "direction" => keyword(i.direction),
        "text-align" => keyword(i.text_align),
        "white-space" => keyword(i.white_space),
        "text-transform" => keyword(i.text_transform),
        "overflow-wrap" => keyword(i.overflow_wrap),
        "word-break" => keyword(i.word_break),
        "cursor" => keyword(i.cursor),
        "pointer-events" => keyword(i.pointer_events),
        "list-style-type" | "list-style" => keyword(i.list_style_type),
        "border-collapse" => keyword(i.border_collapse),
        "table-layout" => keyword(b.table_layout),
        "border-spacing" => {
            let (x, y) = (px(i.border_spacing_h), px(i.border_spacing_v));
            if x == y { x } else { format!("{x} {y}") }
        }
        "color" => color(i.color),
        "color-scheme" => i.color_scheme.css(),
        "accent-color" => i.accent_color.map_or_else(|| "auto".into(), color),
        // The resolved value is the used colour (CSS UI 4 §5.1).
        "caret-color" => color(i.caret_color.unwrap_or(i.color)),
        "appearance" => if b.appearance_none { "none" } else { "auto" }.into(),
        "font-family" => i.font_family.join(", "),
        "font-size" => px(i.font_size),
        "font-weight" => i.font_weight.to_string(),
        "font-style" => (if i.font_italic { "italic" } else { "normal" }).into(),
        "line-height" => match i.line_height {
            LineHeight::Normal => "normal".into(),
            LineHeight::Number(n) => px(n * i.font_size),
            LineHeight::Px(v) => px(v),
        },
        "font" => format!(
            "{}{} {} / {} {}",
            if i.font_italic { "italic " } else { "" },
            i.font_weight,
            px(i.font_size),
            serialize_computed_property(style, border_box, content_box, cb_size, "line-height"),
            i.font_family.join(", ")
        ),
        "text-indent" => lp(&i.text_indent, w),
        "width" | "height" => match (border_box, content_box) {
            (Some(bb), Some(cb)) if b.display != Display::Inline => {
                let r = if b.box_sizing == BoxSizing::BorderBox { bb } else { cb };
                px(if key == "width" { r.width } else { r.height })
            }
            _ => size(if key == "width" { &b.width } else { &b.height }, if key == "width" { w } else { h }, "auto"),
        },
        "min-width" => size(&b.min_width, w, "auto"),
        "min-height" => size(&b.min_height, h, "auto"),
        "max-width" => size(&b.max_width, w, "none"),
        "max-height" => size(&b.max_height, h, "none"),
        "margin" => four(&|s| size(b.margin.side(s), w, "auto")),
        "padding" => four(&|s| lp(b.padding.side(s), w)),
        "inset" => four(&|s| size(b.inset.side(s), if s % 2 == 0 { h } else { w }, "auto")),
        "border-width" => four(&|s| px(edge(b, s))),
        "border-style" => four(&|s| keyword(b.border_style[s])),
        "border-color" => four(&|s| color(b.border_color[s])),
        "border-radius" => four(&|s| lp(&b.border_radius[s], border_box.map_or(0.0, |r| r.width))),
        "border" => {
            let all: [String; 4] = std::array::from_fn(border_side);
            if all.iter().all(|s| *s == all[0]) { all[0].clone() } else { String::new() }
        }
        "top" | "bottom" => size(b.inset.side(side(key).unwrap()), h, "auto"),
        "left" | "right" => size(b.inset.side(side(key).unwrap()), w, "auto"),
        "z-index" => b.z_index.map_or_else(|| "auto".into(), |z| z.to_string()),
        "opacity" => b.opacity.to_string(),
        "overflow" => {
            let (x, y) = (keyword(b.overflow_x), keyword(b.overflow_y));
            if x == y { x } else { format!("{x} {y}") }
        }
        "overflow-x" => keyword(b.overflow_x),
        "overflow-y" => keyword(b.overflow_y),
        "background-color" | "background" => color(b.background_color),
        "background-image" => images(&b.background_images),
        "background-size" => layers(b.background_images.len(), &b.background_sizes, bg_size),
        "background-position" => layers(b.background_images.len(), &b.background_positions, position),
        "background-repeat" => layers(b.background_images.len(), &b.background_repeats, bg_repeat),
        "background-origin" => layers(b.background_images.len(), &b.background_origins, |o| keyword(*o)),
        "background-clip" => layers(b.background_images.len(), &b.background_clips, |o| keyword(*o)),
        "mask" | "mask-image" | "mask-size" | "mask-position" | "mask-repeat" | "mask-origin" | "mask-clip" | "mask-mode"
        | "mask-composite" => mask(b.mask.as_deref().unwrap_or(&MaskStyle::default()), key),
        "mix-blend-mode" => keyword(b.mix_blend_mode),
        "object-fit" => keyword(b.object_fit),
        "object-position" => format!("{} {}", lp_computed(&b.object_position.x), lp_computed(&b.object_position.y)),
        "text-overflow" => keyword(b.text_overflow),
        "isolation" => keyword(b.isolation),
        "outline-width" => px(b.outline_width),
        "outline-style" if b.outline_auto => "auto".into(),
        "outline-style" => keyword(b.outline_style),
        "outline-color" => color(b.outline_color),
        "outline-offset" => px(b.outline_offset),
        "outline" => format!("{} {} {}", color(b.outline_color), if b.outline_auto { "auto".into() } else { keyword(b.outline_style) }, px(b.outline_width)),
        "box-shadow" if b.box_shadow.is_empty() => "none".into(),
        "box-shadow" => b.box_shadow.iter().map(|s| format!(
            "{} {} {} {} {}{}", color(s.color), px(s.offset_x), px(s.offset_y), px(s.blur), px(s.spread),
            if s.inset { " inset" } else { "" }
        )).collect::<Vec<_>>().join(", "),
        "flex-direction" => keyword(b.flex_direction),
        "flex-wrap" => keyword(b.flex_wrap),
        "flex-flow" => format!("{} {}", keyword(b.flex_direction), keyword(b.flex_wrap)),
        "justify-content" => keyword(b.justify_content),
        "align-items" => keyword(b.align_items),
        "align-self" => keyword(b.align_self),
        "align-content" => keyword(b.align_content),
        "justify-items" => keyword(b.justify_items),
        "justify-self" => keyword(b.justify_self),
        "flex-grow" => b.flex_grow.to_string(),
        "flex-shrink" => b.flex_shrink.to_string(),
        "flex-basis" | "flex" => {
            // A percentage basis stays a percentage (Flexbox 1 §7.2).
            let basis = match &b.flex_basis {
                LengthOrAuto::Length(LengthPercentage::Percent(p)) => format!("{p}%"),
                v => size(v, w, "auto"),
            };
            if key == "flex" { format!("{} {} {basis}", b.flex_grow, b.flex_shrink) } else { basis }
        }
        "aspect-ratio" => crate::layout_props::serialize_aspect_ratio(b.aspect_ratio),
        "grid-template-areas" => areas(&b.grid_template_areas),
        "order" => b.order.to_string(),
        "row-gap" => lp(&b.row_gap, h),
        "column-gap" => lp(&b.column_gap, w),
        "gap" => {
            let (r, c) = (lp(&b.row_gap, h), lp(&b.column_gap, w));
            if r == c { r } else { format!("{r} {c}") }
        }
        "vertical-align" => match b.vertical_align {
            VerticalAlign::Length(v) => px(v),
            v => keyword(v),
        },
        "text-decoration-line" | "text-decoration" => {
            let line = b.text_decoration_line;
            let names: Vec<&str> = [(line.underline, "underline"), (line.overline, "overline"), (line.line_through, "line-through")]
                .iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect();
            let names = if names.is_empty() { "none".to_owned() } else { names.join(" ") };
            if key == "text-decoration" {
                format!("{names} {} {}", keyword(b.text_decoration_style), color(b.text_decoration_color.unwrap_or(i.color)))
            } else {
                names
            }
        }
        "text-decoration-color" => color(b.text_decoration_color.unwrap_or(i.color)),
        "content" => match &b.content {
            Content::Normal => "normal".into(),
            Content::None => "none".into(),
            Content::Text(s) => serialize(&[Token::String(s.clone())]),
            Content::Items(items) => content_items(items),
        },
        "clip-path" => clip_path(&b.clip_path),
        "filter" => filters(&b.filter),
        "backdrop-filter" => filters(&b.backdrop_filter),
        "container-type" => keyword(b.container_type),
        "container-name" => if b.container_names.is_empty() { "none".into() } else { b.container_names.join(" ") },
        "container" => {
            let names = if b.container_names.is_empty() { "none".into() } else { b.container_names.join(" ") };
            if b.container_type == crate::ContainerType::Normal { names } else { format!("{names} / {}", keyword(b.container_type)) }
        }
        "counter-reset" => counter_list(&b.counter_reset),
        "counter-increment" => counter_list(&b.counter_increment),
        "counter-set" => counter_list(&b.counter_set),
        "quotes" => match &i.quotes {
            crate::counters::Quotes::Auto => "auto".into(),
            crate::counters::Quotes::None => "none".into(),
            crate::counters::Quotes::Pairs(pairs) => {
                let mark = |s: &String| serialize(&[Token::String(s.clone())]);
                pairs.iter().map(|(o, c)| format!("{} {}", mark(o), mark(c))).collect::<Vec<_>>().join(" ")
            }
        },
        "clip" => match b.clip {
            None => "auto".into(),
            Some(edges) => format!("rect({})", edges.map(|e| e.map_or_else(|| "auto".into(), px)).join(", ")),
        },
        "text-decoration-style" => keyword(b.text_decoration_style),
        "text-decoration-thickness" => b.text_decoration_thickness.as_ref().map_or_else(|| "auto".into(), lp_computed),
        "text-underline-offset" => b.text_underline_offset.map_or_else(|| "auto".into(), px),
        "text-wrap" => if i.text_wrap == crate::TextWrap::NoWrap { "nowrap".into() } else { keyword(i.text_wrap) },
        "hyphens" => keyword(i.hyphens),
        "letter-spacing" => if i.letter_spacing == 0.0 { "normal".into() } else { px(i.letter_spacing) },
        "word-spacing" => px(i.word_spacing),
        "text-shadow" if i.text_shadow.is_empty() => "none".into(),
        "text-shadow" => i.text_shadow.iter().map(|s| {
            format!("{} {} {} {}", color(s.color.unwrap_or(i.color)), px(s.x), px(s.y), px(s.blur))
        }).collect::<Vec<_>>().join(", "),
        "tab-size" => match i.tab_size {
            crate::TabSize::Spaces(n) => n.to_string(),
            crate::TabSize::Px(v) => px(v),
        },
        "transform" => {
            let origin = crate::TransformOrigin { x: LengthPercentage::Px(0.0), y: LengthPercentage::Px(0.0) };
            let (bw, bh) = border_box.map_or((0.0, 0.0), |r| (r.width, r.height));
            let rect = Rect::new(0.0, 0.0, bw, bh);
            match crate::resolve_transform_matrix3d(&b.transform, &origin, rect) {
                Some(m) => format!("matrix3d({})", m.map(|v| v.to_string()).join(", ")),
                None => crate::resolve_transform_matrix(&b.transform, &origin, rect)
                    .map_or_else(|| "none".into(), |m| format!("matrix({})", m.map(|v| v.to_string()).join(", "))),
            }
        }
        // CSS Transforms 2 §5: the shortest form that keeps every given component.
        "translate" => b.translate.as_ref().map_or_else(|| "none".into(), |(x, y, z)| match (y, *z != 0.0) {
            (_, true) => format!("{} {} {}", lp_computed(x), lp_computed(y), px(*z)),
            (LengthPercentage::Px(y), _) if *y == 0.0 => lp_computed(x),
            _ => format!("{} {}", lp_computed(x), lp_computed(y)),
        }),
        "rotate" => b.rotate.map_or_else(|| "none".into(), |(axis, angle)| {
            let deg = (f64::from(angle).to_degrees() * 1e4).round() / 1e4;
            match axis {
                [x, y, z] if x == 0.0 && y == 0.0 && z > 0.0 => format!("{deg}deg"),
                [x, y, z] if y == 0.0 && z == 0.0 && x > 0.0 => format!("x {deg}deg"),
                [x, y, z] if x == 0.0 && z == 0.0 && y > 0.0 => format!("y {deg}deg"),
                [x, y, z] => format!("{x} {y} {z} {deg}deg"),
            }
        }),
        "scale" => b.scale.map_or_else(|| "none".into(), |[x, y, z]| match (x == y, z == 1.0) {
            (_, false) => format!("{x} {y} {z}"),
            (true, _) => x.to_string(),
            _ => format!("{x} {y}"),
        }),
        "backface-visibility" => if b.backface_hidden { "hidden" } else { "visible" }.into(),
        "will-change" => if b.will_change.is_empty() { "auto".into() } else { b.will_change.join(", ") },
        "transform-origin" => {
            let (bw, bh) = border_box.map_or((0.0, 0.0), |r| (r.width, r.height));
            format!("{} {}", lp(&b.transform_origin.x, bw), lp(&b.transform_origin.y, bh))
        }
        "grid-template-columns" | "grid-template-rows" => {
            let cols = key == "grid-template-columns";
            let entries = if cols { &b.grid_template_columns } else { &b.grid_template_rows };
            match content_box {
                Some(cb) if matches!(b.display, Display::Grid | Display::InlineGrid) && !entries.is_empty() => match used_grid {
                    // The sizes layout gave the explicit tracks.
                    Some((c, r)) => used_tracks(entries, if cols { c } else { r }),
                    None => {
                        let (avail, gap) = if cols { (cb.width, &b.column_gap) } else { (cb.height, &b.row_gap) };
                        let stretch = if cols { b.justify_content_stretch } else { b.align_content == AlignContent::Stretch };
                        used_tracks(entries, &crate::layout_props::resolve_template_tracks_px(entries, avail, gap.resolve(avail), stretch))
                    }
                },
                _ => tracks(entries),
            }
        }
        "grid-auto-columns" => b.grid_auto_columns.iter().map(track).collect::<Vec<_>>().join(" "),
        "grid-auto-rows" => b.grid_auto_rows.iter().map(track).collect::<Vec<_>>().join(" "),
        "grid-auto-flow" => match b.grid_auto_flow {
            GridAutoFlow::Row => "row", GridAutoFlow::Column => "column",
            GridAutoFlow::RowDense => "row dense", GridAutoFlow::ColumnDense => "column dense",
        }.into(),
        "grid-column-start" => grid_line(&b.grid_column_start),
        "grid-column-end" => grid_line(&b.grid_column_end),
        "grid-row-start" => grid_line(&b.grid_row_start),
        "grid-row-end" => grid_line(&b.grid_row_end),
        "grid-column" => format!("{} / {}", grid_line(&b.grid_column_start), grid_line(&b.grid_column_end)),
        "grid-row" => format!("{} / {}", grid_line(&b.grid_row_start), grid_line(&b.grid_row_end)),
        k if k.starts_with("animation") || k.starts_with("transition") => {
            let initial = crate::AnimProps::default();
            let a = b.anim.as_deref().unwrap_or(&initial);
            if matches!(k, "transition" | "animation") {
                a.shorthand_value(k)
            } else {
                PropId::from_name(k).and_then(|id| a.css_value(id)).unwrap_or_default()
            }
        }
        k => {
            let (group, name) = k.split_once('-').unwrap_or((k, ""));
            let s = name.split('-').next().and_then(side);
            match (group, s, name.rsplit('-').next()) {
                ("margin", Some(s), _) => size(b.margin.side(s), w, "auto"),
                ("padding", Some(s), _) => lp(b.padding.side(s), w),
                ("border", Some(s), Some("width")) => px(edge(b, s)),
                ("border", Some(s), Some("style")) => keyword(b.border_style[s]),
                ("border", Some(s), Some("color")) => color(b.border_color[s]),
                ("border", Some(s), _) if !name.contains('-') => border_side(s),
                ("border", _, Some("radius")) => {
                    let corner = ["top-left", "top-right", "bottom-right", "bottom-left"]
                        .iter().position(|c| name.strip_suffix("-radius") == Some(*c));
                    corner.map(|c| lp(&b.border_radius[c], border_box.map_or(0.0, |r| r.width))).unwrap_or_default()
                }
                _ => String::new(),
            }
        }
    }
}

fn edge(b: &BoxStyle, s: usize) -> f32 {
    let e = b.border_width;
    [e.top, e.right, e.bottom, e.left][s]
}
