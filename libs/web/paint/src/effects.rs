//! Resolve CSS effects once per box, in its border-box coordinate space.
#![forbid(unsafe_code)]

use makepad_web_css::{
    resolve_transform_matrix, resolve_transform_matrix3d, BackgroundPosition, BoxStyle, ClipPath, Filter, PropId,
    ShapeRadius, TransformOp,
};
use makepad_web_layout::{PaintContent, PaintNode, PaintableTree, StickyClamp, StickyInsets, StickyScrollDep};
use makepad_web_types::{BorderRadii, ClipShape, DisplayItem, FilterOp, Point, Rect, Size};

/// What paint moves the box `index` by: its sticky offset, or for an anchored box the
/// scrolling of its anchor.
pub(crate) fn sticky_offset(tree: &PaintableTree, index: usize) -> Point {
    match tree.nodes[index].style.box_style.position {
        makepad_web_css::Position::Sticky => box_sticky_offset(tree, index),
        _ => tree.sticky_offset(index),
    }
}

/// Computes the visual sticky offset of `index`, skipping anonymous block wrappers around
/// inline runs so `position: sticky` on inline elements constrains against their real
/// containing block (CSS Positioned Layout 3 §3.5).
fn box_sticky_offset(tree: &PaintableTree, index: usize) -> Point {
    let n = &tree.nodes[index];
    let Some(parent) = n.parent else { return Point::ZERO };
    if tree.nodes[parent].id.is_some() {
        return tree.sticky_offset(index);
    }
    let (clamp, port_origin, _, _) = anon_sticky_clamp(tree, parent, n);
    clamp.offset_at(port_origin)
}

/// Classifies the same sticky offset used by the full painter, including anonymous wrappers.
pub(crate) fn sticky_scroll_dep(tree: &PaintableTree, index: usize) -> StickyScrollDep {
    let n = &tree.nodes[index];
    let Some(parent) = n.parent else { return StickyScrollDep::Constant(Point::ZERO) };
    if n.style.box_style.position != makepad_web_css::Position::Sticky {
        return StickyScrollDep::Constant(tree.sticky_offset(index));
    }
    if tree.nodes[parent].id.is_some() {
        return tree.sticky_scroll_dep(index);
    }
    let (clamp, origin, uses_root_viewport, root) = anon_sticky_clamp(tree, parent, n);
    if !uses_root_viewport {
        return StickyScrollDep::Constant(clamp.offset_at(origin));
    }
    if !root {
        return StickyScrollDep::Complex;
    }
    let mut a = Some(parent);
    while let Some(i) = a {
        let an = &tree.nodes[i];
        if an.style.box_style.position == makepad_web_css::Position::Sticky && an.parent.is_some() {
            return StickyScrollDep::Complex;
        }
        a = an.parent;
    }
    StickyScrollDep::RootAxis { clamp, const_offset: Point::ZERO }
}

/// Clamp, port origin, whether the clamp uses the viewport, and whether every ancestor
/// (including skipped wrappers) lets the root viewport move the box directly.
fn anon_sticky_clamp(tree: &PaintableTree, parent: usize, n: &PaintNode) -> (StickyClamp, Point, bool, bool) {
    let mut cb_idx = parent;
    while tree.nodes[cb_idx].id.is_none() {
        let Some(up) = tree.nodes[cb_idx].parent else { break };
        cb_idx = up;
    }
    let mut port = Rect::new(
        tree.viewport_scroll.x,
        tree.viewport_scroll.y,
        tree.viewport.width,
        tree.viewport.height,
    );
    let mut scrollport = None;
    let mut uses_root_viewport = true;
    let mut ancestor = Some(cb_idx);
    while let Some(i) = ancestor {
        let a = &tree.nodes[i];
        let bs = &a.style.box_style;
        if i != 0 && bs.is_scroll_container() {
            let s = crate::painter::effective_scroll_offset(a);
            port = Rect::new(a.padding_box.x + s.x, a.padding_box.y + s.y, a.padding_box.width, a.padding_box.height);
            scrollport = Some(i);
            uses_root_viewport = false;
            break;
        }
        if crate::stacking::is_viewport_fixed(tree, i) {
            port.x = 0.0;
            port.y = 0.0;
            uses_root_viewport = false;
            break;
        }
        ancestor = a.parent;
    }
    // Conservative: any scroll container or viewport-fixed box from the parent up (anonymous
    // wrappers included) means the root viewport is not the only thing moving the box.
    let root = std::iter::successors(Some(parent), |&a| tree.nodes[a].parent)
        .all(|a| !(a != 0 && tree.nodes[a].style.box_style.is_scroll_container()) && !crate::stacking::is_viewport_fixed(tree, a));
    let cb = &tree.nodes[cb_idx];
    let containing = if Some(cb_idx) == scrollport {
        let ux = cb.content_box.x.min(cb.overflow_rect.x);
        let uy = cb.content_box.y.min(cb.overflow_rect.y);
        let ur = cb.content_box.right().max(cb.overflow_rect.right());
        let ub = cb.content_box.bottom().max(cb.overflow_rect.bottom());
        let pad_r = (cb.padding_box.right() - cb.content_box.right()).max(0.0);
        let pad_b = (cb.padding_box.bottom() - cb.content_box.bottom()).max(0.0);
        let r = (ur - pad_r).max(cb.content_box.right());
        let bot = (ub - pad_b).max(cb.content_box.bottom());
        Rect::new(ux, uy, (r - ux).max(0.0), (bot - uy).max(0.0))
    } else {
        cb.content_box
    };
    let b = n.border_box;
    let inset = &n.style.box_style.pos.inset;
    let clamp = StickyClamp {
        natural_pos: Point::new(b.x, b.y),
        box_size: Size::new(b.width, b.height),
        cb_rect: containing,
        port_size: Size::new(port.width, port.height),
        insets: StickyInsets {
            top: inset.top.resolve(port.height),
            right: inset.right.resolve(port.width),
            bottom: inset.bottom.resolve(port.height),
            left: inset.left.resolve(port.width),
            end_wins_x: false,
            end_wins_y: false,
        },
    };
    (clamp, Point::new(port.x, port.y), uses_root_viewport, root)
}

/// CSS Transforms 1 §13: reference box for `transform` percentages and `transform-origin`
/// on CSS layout boxes (`content-box` and `fill-box` use `content_box`; others use `border_box`).
pub(crate) fn transform_reference_box(n: &PaintNode) -> Rect {
    n.transform_reference_box()
}

/// Computes the 2D paint/hit-test transform matrix of `n`, honoring `transform-box` and
/// 3D `transform-origin` Z offset (`StyleExt::transform_origin_z`).
pub(crate) fn node_paint_transform(n: &PaintNode) -> Option<[f32; 6]> {
    if n.content == PaintContent::Inline {
        return None;
    }
    let bs = &n.style.box_style;
    if !bs.has_transform() {
        return None;
    }
    let ref_box = transform_reference_box(n);
    let oz = bs.ext.as_deref().map_or(0.0, |e| e.transform_origin_z);
    let list = n.transform_list();
    if oz == 0.0 {
        return resolve_transform_matrix(&list, &bs.fx.transform_origin, ref_box);
    }
    let mut ops = Vec::with_capacity(list.len() + 2);
    ops.push(TransformOp::TranslateZ(oz));
    ops.extend_from_slice(&list);
    ops.push(TransformOp::TranslateZ(-oz));
    resolve_transform_matrix(&ops, &bs.fx.transform_origin, ref_box)
}

/// CSS Transforms 2 §13: a non-invertible 3D transform (e.g. `scale3d(2, 2, 0)`) renders nothing.
pub(crate) fn is_singular_3d_transform(n: &PaintNode) -> bool {
    if n.content == PaintContent::Inline {
        return false;
    }
    let bs = &n.style.box_style;
    if !bs.has_transform() {
        return false;
    }
    let list = n.transform_list();
    let Some(m) = resolve_transform_matrix3d(&list, &bs.fx.transform_origin, transform_reference_box(n)) else {
        return false;
    };
    // The full 4×4 determinant: a projective bottom row counts too.
    crate::software::transform_3d::is_singular_4x4(&m.map(f64::from))
}

pub(crate) fn clip_item(path: &ClipPath, rect: Rect) -> Option<DisplayItem> {
    let (w, h) = (rect.width, rect.height);
    let center = |at: &BackgroundPosition| Point::new(rect.x + at.x.resolve(w), rect.y + at.y.resolve(h));
    let radius = |r: &ShapeRadius, near: f32, far: f32, basis: f32| match r {
        ShapeRadius::ClosestSide => near,
        ShapeRadius::FarthestSide => far,
        ShapeRadius::Length(lp) => lp.resolve(basis).max(0.0),
    };
    Some(match path {
        ClipPath::None => return None,
        ClipPath::Inset { edges, radii } => {
            let (x, y) = (edges.left.resolve(w), edges.top.resolve(h));
            let rect = Rect::new(
                rect.x + x,
                rect.y + y,
                (w - x - edges.right.resolve(w)).max(0.0),
                (h - y - edges.bottom.resolve(h)).max(0.0),
            );
            let [tl, tr, br, bl] = radii.each_ref().map(|r| r.resolve(rect.width).max(0.0));
            let radii = crate::software::fit_radii(rect, BorderRadii { tl, tr, br, bl });
            DisplayItem::PushClip { rect, radii }
        }
        ClipPath::Circle { r, at } => {
            let p = center(at);
            let distances =
                [(p.x - rect.x).abs(), (rect.right() - p.x).abs(), (p.y - rect.y).abs(), (rect.bottom() - p.y).abs()];
            let near = distances.into_iter().fold(f32::INFINITY, f32::min);
            let far = distances.into_iter().fold(0.0, f32::max);
            let r = radius(r, near, far, w.hypot(h) * std::f32::consts::FRAC_1_SQRT_2);
            DisplayItem::PushClip { rect: Rect::new(p.x - r, p.y - r, 2.0 * r, 2.0 * r), radii: BorderRadii::all(r) }
        }
        ClipPath::Ellipse { rx, ry, at } => {
            let center = center(at);
            let (l, r) = ((center.x - rect.x).abs(), (rect.right() - center.x).abs());
            let (t, b) = ((center.y - rect.y).abs(), (rect.bottom() - center.y).abs());
            let radii = Size::new(radius(rx, l.min(r), l.max(r), w), radius(ry, t.min(b), t.max(b), h));
            if radii.width == radii.height {
                // A circle: the same clip, and the same edge coverage, as `circle()` and a rounded box.
                let r = radii.width;
                return Some(DisplayItem::PushClip { rect: Rect::new(center.x - r, center.y - r, 2.0 * r, 2.0 * r), radii: BorderRadii::all(r) });
            }
            DisplayItem::push_clip_shape(ClipShape::Ellipse { center, radii })
        }
        ClipPath::Polygon { even_odd, points } => {
            let points = points.iter().map(|(x, y)| Point::new(rect.x + x.resolve(w), rect.y + y.resolve(h))).collect();
            DisplayItem::push_clip_shape(ClipShape::Polygon { points, even_odd: *even_odd })
        }
    })
}

/// The `<geometry-box>` of a `clip-path`, kept in its computed text beside the shape
/// (`circle(10px) padding-box`) or alone (`margin-box`); `None` when it is the default.
pub(crate) fn clip_geometry_box(bs: &BoxStyle) -> Option<&'static str> {
    const BOXES: [&str; 8] =
        ["border-box", "padding-box", "content-box", "margin-box", "fill-box", "stroke-box", "view-box", "half-border-box"];
    let css = bs.ext.as_deref()?.extra(PropId::ClipPath)?.trim();
    let tail = css.rsplit_once(')').map_or(css, |(_, t)| t).trim();
    BOXES.into_iter().find(|b| tail.eq_ignore_ascii_case(b))
}

/// CSS Masking 1 §8.1: the reference box of the `clip-path` of box `i`, whose border box is
/// `rect` (its own, or an inline's fragment), with the corner radii of that box. A CSS box
/// uses its content box for `fill-box` and its border box for `stroke-box` and `view-box`.
/// Inner edges shrink the border radii by the widths crossed; the margin box grows them as
/// `shape-outside` does (CSS Shapes 1 §3.1.1): `r + m·(1 + (r/m − 1)³)` while `r < m`.
pub(crate) fn clip_reference_box(tree: &PaintableTree, i: usize, rect: Rect) -> (Rect, BorderRadii) {
    let n = &tree.nodes[i];
    let outer = crate::background::radii(&n.style, rect);
    let bb = n.border_box;
    // Top, right, bottom and left distances inward from the border edge.
    let inset = |r: Rect| [r.y - bb.y, bb.right() - r.right(), bb.bottom() - r.bottom(), r.x - bb.x];
    let edges = match clip_geometry_box(&n.style.box_style) {
        Some("padding-box") => inset(n.padding_box),
        // Alone, the style already lowers it to an `inset()` of the border box.
        Some("half-border-box") if n.style.box_style.fx.clip_path != ClipPath::None
            && n.style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::ClipPath)).is_some_and(|c| c.contains(')')) =>
        {
            inset(n.padding_box).map(|w| w * 0.5)
        }
        Some("content-box" | "fill-box") => inset(n.content_rect()),
        Some("margin-box") => {
            let cb = n.parent.map(|p| &tree.nodes[p]);
            let basis = match cb {
                Some(c) if n.style.is_out_of_flow() => c.padding_box.width,
                Some(c) => c.content_box.width,
                None => tree.viewport.width,
            };
            let m = &n.style.box_style.margin;
            [&m.top, &m.right, &m.bottom, &m.left].map(|v| -v.resolve(basis).unwrap_or(0.0))
        }
        _ => return (rect, outer),
    };
    let [t, r, b, l] = edges;
    let boxed = Rect::new(rect.x + l, rect.y + t, (rect.width - l - r).max(0.0), (rect.height - t - b).max(0.0));
    let corner = |radius: f32, a: f32, c: f32| {
        let d = if a.abs() > c.abs() { a } else { c };
        if d <= 0.0 { outset_radius(radius, -d, rect.width.min(rect.height)) } else { (radius - d).max(0.0) }
    };
    let radii = BorderRadii {
        tl: corner(outer.tl, t, l),
        tr: corner(outer.tr, t, r),
        br: corner(outer.br, b, r),
        bl: corner(outer.bl, b, l),
    };
    (boxed, crate::software::fit_radii(boxed, radii))
}

/// A corner radius `r` of a box whose shorter side is `min_side`, its edge pushed out by
/// `m >= 0` (CSS Shapes 1 §3.1.1, used by the margin box and by `overflow-clip-margin`, as by
/// a `box-shadow` spread): a square corner stays square, and a radius below the outset grows
/// by `m·(1 + (r/m − 1)³)` instead of `m`, unless it rounds a whole side (a pill or a circle
/// stays one, CSSWG #7103).
pub(crate) fn outset_radius(r: f32, m: f32, min_side: f32) -> f32 {
    if r <= 0.0 {
        0.0
    } else if r < m && !(min_side > 0.0 && r * 2.0 >= min_side - 1e-3) {
        r + m * (1.0 + (r / m - 1.0).powi(3))
    } else {
        r + m
    }
}

/// The clip of box `i` over `rect` (its border box, or an inline's fragment) without an SVG
/// reference: the shape, `path()` or `shape()` of its `clip-path` in its reference box, the
/// reference box alone, or its CSS 2 `clip`.
pub(crate) fn node_clip_item(tree: &PaintableTree, i: usize, rect: Rect) -> Option<DisplayItem> {
    let bs = &tree.nodes[i].style.box_style;
    let (reference, radii) = clip_reference_box(tree, i, rect);
    // A `<geometry-box>` alone follows the box's corner shapes.
    let boxed = bs.ext.as_deref().and_then(|e| e.extra(PropId::ClipPath)).is_some_and(|c| !c.contains('('));
    if boxed && clip_geometry_box(bs).is_some() {
        let style = &tree.nodes[i].style;
        if let Some(shape) = crate::corner_shape::Shaped::of(style, rect) {
            return Some(shape.clip(shape.insets(reference)));
        }
    }
    if let Some(item) = crate::clip_path_fn::rounded_polygon_clip(bs, reference) {
        return Some(item);
    }
    if let Some(item) = clip_item(&bs.fx.clip_path, reference) {
        return Some(item);
    }
    let zoom = (tree.nodes[i].style.inherited.effective_zoom() as f32).clamp(f32::MIN_POSITIVE, f32::MAX);
    if let Some(shape) = crate::clip_path_fn::path_clip(bs, reference, zoom) {
        return Some(DisplayItem::push_clip_shape(shape));
    }
    if crate::clip_path_fn::has_path_clip(bs) {
        return None;
    }
    if clip_geometry_box(bs).is_some() {
        return Some(DisplayItem::PushClip { rect: reference, radii });
    }
    box_clip_item(bs, rect)
}

/// The clip of a box in its border-box space: its `clip-path`, or else its CSS 2 `clip`
/// rectangle, whose edges are offsets from the top left corner.
pub(crate) fn box_clip_item(bs: &BoxStyle, rect: Rect) -> Option<DisplayItem> {
    clip_item(&bs.fx.clip_path, rect).or_else(|| {
        let [top, right, bottom, left] = bs.legacy_clip()?;
        let (x0, y0) = (left.unwrap_or(0.0), top.unwrap_or(0.0));
        let (x1, y1) = (right.unwrap_or(rect.width), bottom.unwrap_or(rect.height));
        let rect = Rect::new(rect.x + x0, rect.y + y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
        Some(DisplayItem::PushClip { rect, radii: BorderRadii::default() })
    })
}

const IDENTITY: [f32; 20] = [
    1., 0., 0., 0., 0.,
    0., 1., 0., 0., 0.,
    0., 0., 1., 0., 0.,
    0., 0., 0., 1., 0.,
];

/// Crossing of a half-open edge by a horizontal scanline. Horizontal edges
/// never cross, and a shared vertex is counted by exactly one incident edge.
pub(crate) fn crossing(a: Point, b: Point, y: f32) -> Option<(f32, i32)> {
    if (a.y > y) == (b.y > y) {
        return None;
    }
    let t = (y - a.y) / (b.y - a.y);
    Some((a.x + t * (b.x - a.x), if b.y > a.y { 1 } else { -1 }))
}

pub fn shape_contains(shape: &ClipShape, p: Point) -> bool {
    match shape {
        ClipShape::Ellipse { center, radii } => {
            radii.width > 0.
                && radii.height > 0.
                && ((p.x - center.x) / radii.width).hypot((p.y - center.y) / radii.height) <= 1.
        }
        ClipShape::Polygon { points, even_odd } => {
            let mut winding = 0;
            let Some(&last) = points.last() else { return false };
            let mut a = last;
            for &b in points {
                if let Some((x, step)) = crossing(a, b, p.y) {
                    if x > p.x {
                        winding += step;
                    }
                }
                a = b;
            }
            if *even_odd {
                winding % 2 != 0
            } else {
                winding != 0
            }
        }
    }
}

/// Apply `first`, then `next`, including the affine offset in column four.
fn compose(next: &[f32; 20], first: &[f32; 20]) -> [f32; 20] {
    std::array::from_fn(|i| {
        let (row, col) = (i / 5 * 5, i % 5);
        let mut v = if col == 4 { next[row + 4] } else { 0. };
        for k in 0..4 {
            v += next[row + k] * first[k * 5 + col];
        }
        v
    })
}

fn filter_op(filter: Filter) -> FilterOp {
    let mut m = IDENTITY;
    // Filter Effects 1: feComponentTransfer and feColorMatrix in straight sRGB.
    match filter {
        Filter::Blur(sigma) => return FilterOp::Blur(sigma),
        Filter::DropShadow { x, y, blur, color } => {
            return FilterOp::DropShadow { offset: Point::new(x, y), blur, color }
        }
        Filter::Opacity(a) => m[18] = a,
        Filter::Brightness(_) | Filter::Contrast(_) | Filter::Invert(_) => {
            let (slope, intercept) = match filter {
                Filter::Brightness(a) => (a, 0.),
                Filter::Contrast(a) => (a, 0.5 * (1. - a)),
                Filter::Invert(a) => (1. - 2. * a, a),
                _ => unreachable!(),
            };
            for i in 0..3 {
                m[i * 6] = slope;
                m[i * 5 + 4] = intercept;
            }
        }
        Filter::Sepia(a) | Filter::Grayscale(a) | Filter::Saturate(a) => {
            let (amount, rgb) = match filter {
                Filter::Sepia(_) => (a, [0.393, 0.769, 0.189, 0.349, 0.686, 0.168, 0.272, 0.534, 0.131]),
                Filter::Grayscale(_) => (a, [0.2126, 0.7152, 0.0722, 0.2126, 0.7152, 0.0722, 0.2126, 0.7152, 0.0722]),
                _ => (1. - a, [0.213, 0.715, 0.072, 0.213, 0.715, 0.072, 0.213, 0.715, 0.072]),
            };
            for i in 0..9 {
                let v = &mut m[i / 3 * 5 + i % 3];
                *v += amount * (rgb[i] - *v);
            }
        }
        Filter::HueRotate(degrees) => {
            let (sin, cos) = degrees.to_radians().sin_cos();
            let luma = [0.213, 0.715, 0.072];
            let skew = [-0.213, -0.715, 0.928, 0.143, 0.140, -0.283, -0.787, 0.715, 0.072];
            for i in 0..9 {
                let v = &mut m[i / 3 * 5 + i % 3];
                let l = luma[i % 3];
                *v = l + cos * (*v - l) + sin * skew[i];
            }
        }
    }
    FilterOp::ColorMatrix(m)
}

pub(crate) fn filter_ops(filters: &[Filter]) -> Vec<FilterOp> {
    let mut ops = Vec::new();
    for &filter in filters {
        let op = filter_op(filter);
        if let (Some(FilterOp::ColorMatrix(first)), FilterOp::ColorMatrix(next)) = (ops.last_mut(), op) {
            *first = compose(&next, first);
        } else {
            ops.push(op);
        }
    }
    ops
}

/// Every op sees the preceding op's output, including any shadow or blur halo.
pub(crate) fn filter_bounds(mut r: Rect, ops: &[FilterOp]) -> Rect {
    for op in ops {
        let (offset, pad) = match op {
            FilterOp::ColorMatrix(_) => continue,
            FilterOp::Blur(sigma) => (Point::ZERO, sigma * 3.),
            FilterOp::DropShadow { offset, blur, .. } => (*offset, blur * 3.),
        };
        let (x, y) = ((offset.x - pad).min(0.), (offset.y - pad).min(0.));
        r.x += x;
        r.y += y;
        r.width += (offset.x + pad).max(0.) - x;
        r.height += (offset.y + pad).max(0.) - y;
    }
    r
}

/// Bounds of local ink after a chain of CSS filter functions.
pub fn filtered_bounds(rect: Rect, filters: &[Filter]) -> Rect {
    filter_bounds(rect, &filter_ops(filters))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto, LengthPercentage};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{Color, FixedTextMeasurer};

    #[test]
    fn inset_round_allows_one_corner_to_cross_the_midline() {
        let path = ClipPath::Inset { edges: Default::default(), radii: [LengthPercentage::Px(80.),
            LengthPercentage::ZERO, LengthPercentage::ZERO, LengthPercentage::ZERO] };
        let Some(DisplayItem::PushClip { rect, radii }) = clip_item(&path, Rect::new(0.,0.,100.,100.)) else {
            panic!("inset lowers to a rounded rectangle");
        };
        assert!(crate::rounded_rect_sdf(Point::new(55.,1.), rect, radii) > 0.);
        assert!(crate::rounded_rect_sdf(Point::new(55.,5.), rect, radii) < 0.);
    }

    #[test]
    fn circles_and_the_css2_clip_lower_to_rectangle_clips() {
        use makepad_web_css::Position;
        let at = || BackgroundPosition { x: LengthPercentage::Percent(50.), y: LengthPercentage::Percent(50.) };
        let half = || ShapeRadius::Length(LengthPercentage::Percent(50.));
        let ellipse = ClipPath::Ellipse { rx: half(), ry: half(), at: at() };
        let item = clip_item(&ellipse, Rect::new(10., 20., 200., 200.));
        assert_eq!(item, clip_item(&ClipPath::Circle { r: half(), at: at() }, Rect::new(10., 20., 200., 200.)),
            "an ellipse with equal radii clips, and antialiases, as the circle it is");
        assert!(matches!(item, Some(DisplayItem::PushClip { rect, .. }) if rect == Rect::new(10., 20., 200., 200.)));
        assert!(matches!(clip_item(&ellipse, Rect::new(0., 0., 200., 100.)), Some(DisplayItem::PushClipShape(_))));
        let bs = BoxStyle { position: Position::Absolute, ..Default::default() }.with_fx(|g| g.clip = Some([Some(5.), None, Some(30.), Some(10.)]));
        let Some(DisplayItem::PushClip { rect, .. }) = box_clip_item(&bs, Rect::new(100., 100., 80., 60.)) else {
            panic!("clip: rect() lowers to a rectangle clip");
        };
        assert_eq!(rect, Rect::new(110., 105., 70., 25.), "offsets from the top left corner; auto is the box edge");
        assert!(box_clip_item(&BoxStyle { position: Position::Relative, ..bs }, Rect::new(0., 0., 80., 60.)).is_none());
    }

    #[test]
    fn filter_chain_wraps_opacity_clip_backdrop_and_background() {
        let path = ClipPath::Circle {
            r: ShapeRadius::ClosestSide,
            at: BackgroundPosition { x: LengthPercentage::Percent(25.), y: LengthPercentage::Percent(50.) },
        };
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(80.), height: LengthOrAuto::px(60.), ..Default::default() }.with_paint(|g| g.background_color = Color::BLACK).with_fx(|g| {
            g.opacity = 0.5;
            g.clip_path = path;
            g.filter = vec![
                Filter::Invert(1.),
                Filter::Brightness(0.5),
                Filter::Blur(2.),
                Filter::DropShadow { x: 8., y: -4., blur: 1., color: Color::BLACK },
            ];
            g.backdrop_filter = vec![Filter::Grayscale(1.)];
        });
        let child = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![child]);
        let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        let list = crate::build_display_list(&tree, tree.viewport);
        let [DisplayItem::PushScroll { .. }, DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: false }, DisplayItem::PushOpacity(0.5), DisplayItem::PushClip { rect, radii }, DisplayItem::PushFilter(filter), DisplayItem::BackdropFilter(_), DisplayItem::FillRect { .. }, DisplayItem::PopFilter, DisplayItem::PopClip, DisplayItem::PopOpacity, DisplayItem::PopGroup, DisplayItem::PopScroll] =
            list.items.as_slice()
        else {
            panic!("unexpected effect order: {:?}", list.items)
        };
        assert_eq!((*rect, *radii), (Rect::new(0., 10., 40., 40.), BorderRadii::all(20.)));
        assert_eq!(filter.bounds, Rect::new(-6., -13., 103., 79.));
        let [FilterOp::ColorMatrix(m), FilterOp::Blur(2.), FilterOp::DropShadow { .. }] = filter.ops.as_slice() else {
            panic!("adjacent matrices must fuse, preserving spatial ops")
        };
        assert_eq!((m[0], m[4], m[18]), (-0.5, 0.5, 1.));
    }

    #[test]
    fn transform_box_origin_z_and_singular_3d_culling() {
        use makepad_web_css::{Edges, TransformOrigin};
        let mut bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(100.0), height: LengthOrAuto::px(100.0), padding: Edges { left: LengthPercentage::Px(20.0), top: LengthPercentage::Px(10.0), ..Default::default() }, ..Default::default() }.with_fx(|g| {
            g.transform = vec![TransformOp::Rotate(std::f32::consts::FRAC_PI_2)];
            g.transform_origin = TransformOrigin { x: LengthPercentage::ZERO, y: LengthPercentage::ZERO };
        });
        bs.ext.get_or_insert_with(Default::default).set_extra(PropId::TransformBox, Some("content-box".into()));
        let child = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![child]);
        let tree = compute_layout(&root, Size::new(200.0, 200.0), &mut FixedTextMeasurer);
        let node = tree.find(makepad_web_layout::LayoutNodeId(2)).unwrap();
        assert_eq!(transform_reference_box(node), node.content_box);
        let m = node_paint_transform(node).unwrap();
        let mapped = makepad_web_css::map_point(m, Point::new(node.content_box.x, node.content_box.y));
        assert!((mapped.x - node.content_box.x).abs() < 1e-3 && (mapped.y - node.content_box.y).abs() < 1e-3);

        let mut sing_bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(50.0), height: LengthOrAuto::px(50.0), ..Default::default() }.with_paint(|g| g.background_color = Color::BLACK).with_fx(|g| g.transform = vec![TransformOp::Scale3(2.0, 2.0, 0.0)]);
        sing_bs.ext.get_or_insert_with(Default::default).transform_origin_z = -10.0;
        let sing = LayoutInputNode::element(3, "div", ComputedStyle { box_style: sing_bs, ..Default::default() }, vec![]);
        let root2 = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![sing]);
        let tree2 = compute_layout(&root2, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        assert!(is_singular_3d_transform(tree2.find(makepad_web_layout::LayoutNodeId(3)).unwrap()));
        let fb = crate::rasterize_display_list(&crate::build_display_list(&tree2, tree2.viewport), &Default::default());
        assert_eq!(fb.pixel(10, 10), Color::WHITE, "singular 3D transform culls the element");
    }
}
