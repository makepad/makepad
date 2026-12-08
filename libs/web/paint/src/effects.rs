//! Resolve CSS effects once per box, in its border-box coordinate space.

use makepad_web_css::{BackgroundPosition, BoxStyle, ClipPath, Filter, ShapeRadius};
use makepad_web_types::{BorderRadii, ClipShape, DisplayItem, FilterOp, Point, Rect, Size};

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
            DisplayItem::PushClipShape(ClipShape::Ellipse { center, radii })
        }
        ClipPath::Polygon { even_odd, points } => {
            let points = points.iter().map(|(x, y)| Point::new(rect.x + x.resolve(w), rect.y + y.resolve(h))).collect();
            DisplayItem::PushClipShape(ClipShape::Polygon { points, even_odd: *even_odd })
        }
    })
}

/// The clip of a box in its border-box space: its `clip-path`, or else its CSS 2 `clip`
/// rectangle, whose edges are offsets from the top left corner.
pub(crate) fn box_clip_item(bs: &BoxStyle, rect: Rect) -> Option<DisplayItem> {
    clip_item(&bs.clip_path, rect).or_else(|| {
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

pub(crate) fn shape_contains(shape: &ClipShape, p: Point) -> bool {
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
        let bs = BoxStyle { position: Position::Absolute, clip: Some([Some(5.), None, Some(30.), Some(10.)]), ..Default::default() };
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
        let bs = BoxStyle {
            display: Display::Block,
            width: LengthOrAuto::px(80.),
            height: LengthOrAuto::px(60.),
            opacity: 0.5,
            background_color: Color::BLACK,
            clip_path: path,
            filter: vec![
                Filter::Invert(1.),
                Filter::Brightness(0.5),
                Filter::Blur(2.),
                Filter::DropShadow { x: 8., y: -4., blur: 1., color: Color::BLACK },
            ],
            backdrop_filter: vec![Filter::Grayscale(1.)],
            ..Default::default()
        };
        let child = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![child]);
        let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        let list = crate::build_display_list(&tree, tree.viewport);
        let [DisplayItem::PushScroll { .. }, DisplayItem::PushFilter { bounds, ops }, DisplayItem::PushOpacity(0.5), DisplayItem::PushClip { rect, radii }, DisplayItem::BackdropFilter { .. }, DisplayItem::FillRect { .. }, DisplayItem::PopClip, DisplayItem::PopOpacity, DisplayItem::PopFilter, DisplayItem::PopScroll] =
            list.items.as_slice()
        else {
            panic!("unexpected effect order: {:?}", list.items)
        };
        assert_eq!((*rect, *radii), (Rect::new(0., 10., 40., 40.), BorderRadii::all(20.)));
        assert_eq!(*bounds, Rect::new(-6., -13., 103., 79.));
        let [FilterOp::ColorMatrix(m), FilterOp::Blur(2.), FilterOp::DropShadow { .. }] = ops.as_slice() else {
            panic!("adjacent matrices must fuse, preserving spatial ops")
        };
        assert_eq!((m[0], m[4], m[18]), (-0.5, 0.5, 1.));
    }
}
