#![forbid(unsafe_code)]

//! Motion Path 1. Resolve the path once for the fragment, in its containing block,
//! and retain only the transform relative to its transform origin.

use crate::shape_geometry::{angle, corner_curve, length, path_data, radial_radii, split_top};
use crate::{PaintContent, PaintNode, PaintableTree};
use makepad_svg::{geometry::flatten_path, path::VectorPath, path_data::parse_path_data};
use makepad_web_css::{BoxStyle, ClipPath, Position, PropId as P};
use makepad_web_types::{ClipShape, Point, Rect};
use std::f32::consts::FRAC_PI_2;

fn position(css: &str, r: Rect) -> Option<Point> {
    let [x, y] = split_top(css, ' ')[..] else { return None };
    Some(Point::new(r.x + length(x, r.width)?, r.y + length(y, r.height)?))
}

fn direction(a: f32) -> (f32, f32) {
    let (s, c) = a.sin_cos();
    let snap = |x: f32| if x.abs() < 1e-6 { 0.0 } else { x };
    (snap(c), snap(s))
}

fn ray(args: &str, r: Rect, start: Point, target: Rect, distance: &str) -> Option<(Point, f32)> {
    let (args, p) = match args.split_once(" at ") {
        Some((a, pos)) => (a, position(pos, r)?),
        None => (args, start),
    };
    let mut parts = args.split_whitespace();
    let a = (angle(parts.next()?)? - 90.).to_radians();
    let (dx, dy) = direction(a);
    let (x, y) = (p.x - r.x, p.y - r.y);
    let (u, v) = (r.right() - p.x, r.bottom() - p.y);
    let (near_x, far_x) = (x.abs().min(u.abs()), x.abs().max(u.abs()));
    let (near_y, far_y) = (y.abs().min(v.abs()), y.abs().max(v.abs()));
    let mut size = near_x.min(near_y);
    let mut contain = false;
    for word in parts {
        match word {
            "contain" => contain = true,
            "closest-corner" => size = near_x.hypot(near_y),
            "farthest-corner" => size = far_x.hypot(far_y),
            "farthest-side" => size = far_x.max(far_y),
            "sides" => {
                let edge = |d: f32, lo: f32, hi: f32| {
                    if d > 0. { hi / d } else if d < 0. { -lo / d } else { f32::INFINITY }
                };
                size = if x.min(y).min(u).min(v) < 0. { 0. } else { edge(dx, x, u).min(edge(dy, y, v)) };
            }
            _ => {}
        }
    }
    if contain { size = (size - target.width.max(target.height) * 0.5).max(0.); }
    let d = length(distance, size)?;
    Some((Point::new(p.x + dx * d, p.y + dy * d), a))
}

/// A clockwise quarter of an ellipse. Simpson integration is only needed for
/// unequal radii. Parameterize alternating quadrants in opposite directions.
fn arc_length(rx: f32, ry: f32, end: f32) -> f32 {
    if rx == ry { return end * rx; }
    let speed = |t: f32| (rx * t.sin()).hypot(ry * t.cos());
    let step = end / 32.;
    let mut sum = speed(0.) + speed(end);
    for i in 1..32 {
        sum += speed(i as f32 * step) * if i % 2 == 0 { 2. } else { 4. };
    }
    sum * step / 3.
}

fn arc(c: Point, [rx, ry]: [f32; 2], quadrant: usize, d: f32, total: f32) -> (Point, f32) {
    let t = if rx == ry {
        d / rx
    } else {
        let d = if quadrant % 2 == 0 { d } else { total - d };
        let (mut lo, mut hi) = (0., FRAC_PI_2);
        while hi - lo > f32::EPSILON {
            let mid = (lo + hi) * 0.5;
            if arc_length(rx, ry, mid) < d { lo = mid; } else { hi = mid; }
        }
        if quadrant % 2 == 0 { lo } else { FRAC_PI_2 - lo }
    };
    let (x, y) = direction(quadrant as f32 * FRAC_PI_2 + t);
    (Point::new(c.x + rx * x, c.y + ry * y), (ry * x).atan2(-rx * y))
}

/// Non-round coordinate boxes follow the same contour as the painted border.
/// Start on the upper edge immediately after the top-left corner.
fn shaped_box(r: Rect, radii: [[f32; 2]; 4], params: [f32; 4], distance: &str) -> Option<(Point, f32)> {
    let mut pts = Vec::new();
    for i in [1, 2, 3, 0] {
        let [rx, ry] = radii[i];
        let x = if i == 1 || i == 2 { r.right() } else { r.x };
        let y = if i >= 2 { r.bottom() } else { r.y };
        if params[i] == f32::INFINITY || rx == 0. || ry == 0. {
            pts.push([x, y]);
            continue;
        }
        for (a, b) in corner_curve(params[i]) {
            let (dx, dy) = match i { 1 => (-a, b), 2 => (-b, -a), 3 => (a, -b), _ => (b, a) };
            pts.push([x + dx * rx, y + dy * ry]);
        }
    }
    pts.rotate_right(1);
    along(&[makepad_svg::geometry::Polyline { pts, closed: true }], Point::ZERO, distance)
}

fn rounded_rect(r: Rect, radii: [[f32; 2]; 4], distance: &str) -> Option<(Point, f32)> {
    let [tl, tr, br, bl] = radii;
    let sides = [r.width - tl[0] - tr[0], r.height - tr[1] - br[1],
        r.width - br[0] - bl[0], r.height - bl[1] - tl[1]].map(|s| s.max(0.));
    let arcs = radii.map(|[x, y]| if x > 0. && y > 0. { arc_length(x, y, FRAC_PI_2) } else { 0. });
    let total = sides.iter().chain(&arcs).sum::<f32>();
    let mut p = Point::new(r.x + tl[0], r.y);
    if total == 0. { return Some((p, 0.)); }
    let mut d = length(distance, total)?.rem_euclid(total);
    for i in 0..4 {
        let a = i as f32 * FRAC_PI_2;
        let (x, y) = direction(a);
        if d <= sides[i] && sides[i] > 0. {
            return Some((Point::new(p.x + d * x, p.y + d * y), a));
        }
        p.x += x * sides[i];
        p.y += y * sides[i];
        d -= sides[i];
        let k = (i + 1) % 4;
        let [rx, ry] = radii[k];
        let center = Point::new(p.x - y * rx, p.y + x * ry);
        if d <= arcs[k] && arcs[k] > 0. {
            return Some(arc(center, radii[k], (i + 3) % 4, d, arcs[k]));
        }
        p = Point::new(center.x + x * rx, center.y + y * ry);
        d -= arcs[k];
    }
    Some((p, 0.))
}

/// Moves between subpaths have no length. At a join use the incoming tangent.
fn along(lines: &[makepad_svg::geometry::Polyline], origin: Point, distance: &str) -> Option<(Point, f32)> {
    let first = *lines.first()?.pts.first()?;
    let edges = || lines.iter().flat_map(|line| {
        let close = line.closed.then(|| line.pts.last().copied().zip(line.pts.first().copied())).flatten();
        line.pts.windows(2).map(|w| (w[0], w[1])).chain(close)
    }).filter_map(|(p, q)| {
        let (dx, dy) = (q[0] - p[0], q[1] - p[1]);
        let len = dx.hypot(dy);
        (len > 0.).then_some((p, dx, dy, len))
    });
    let total = edges().map(|e| e.3).sum::<f32>();
    let mut hit = (Point::new(origin.x + first[0], origin.y + first[1]), 0.);
    if total > 0. {
        let d = length(distance, total)?;
        let mut d = if lines.last()?.closed { d.rem_euclid(total) } else { d.clamp(0., total) };
        for (p, dx, dy, len) in edges() {
            let t = (d / len).min(1.);
            hit = (Point::new(origin.x + p[0] + dx * t, origin.y + p[1] + dy * t), dy.atan2(dx));
            if d <= len { break; }
            d -= len;
        }
    }
    Some(hit)
}

fn sample(path: &str, r: Rect, start: Point, target: Rect, distance: &str) -> Option<(Point, f32)> {
    if let Some(args) = path.strip_prefix("ray(") {
        return ray(args.strip_suffix(')')?, r, start, target, distance);
    }
    if path.starts_with("path(") || path.starts_with("shape(") {
        let (_, data) = path_data(path, r)?;
        let mut vector = VectorPath::new();
        parse_path_data(&data, &mut vector);
        let origin = if path.starts_with("path(") { Point::new(target.x, target.y) } else { Point::new(r.x, r.y) };
        return along(&flatten_path(&vector, 0.01, usize::MAX), origin, distance);
    }
    if path.starts_with("inset(") {
        let ([t, right, b, l], radii) = BoxStyle::inset_geometry(path, r.width, r.height)?;
        return rounded_rect(Rect::new(r.x + l, r.y + t, r.width - l - right, r.height - t - b), radii, distance);
    }
    if path.starts_with("polygon(") {
        let ClipPath::Polygon { points, .. } = BoxStyle::basic_shape_geometry(path)? else { return None };
        let pts = points.into_iter().map(|(x, y)| [x.resolve(r.width), y.resolve(r.height)]).collect();
        return along(&[makepad_svg::geometry::Polyline { pts, closed: true }], Point::new(r.x, r.y), distance);
    }
    let (name, args) = path.strip_suffix(')')?.split_once('(')?;
    if !matches!(name, "ellipse" | "circle") { return None; }
    let (radii, c) = match args.split_once(" at ").or_else(|| args.strip_prefix("at ").map(|p| ("", p))) {
        Some((rad, pos)) => (rad, position(pos, r)?),
        None => (args, start),
    };
    let ClipShape::Ellipse { center, radii } = radial_radii(name == "ellipse", radii, r, c)? else { return None };
    let (rx, ry) = (radii.width, radii.height);
    if rx == 0. || ry == 0. { return Some((center, 0.)); }
    let q = arc_length(rx, ry, FRAC_PI_2);
    let d = length(distance, q * 4.)?.rem_euclid(q * 4.);
    let i = (d / q).floor() as usize;
    Some(arc(center, [rx, ry], i, d - i as f32 * q, q))
}

pub(crate) fn update(tree: &PaintableTree, node: &mut PaintNode) {
    let Some(path) = node.style.box_style.motion_path() else { return };
    let op = resolve(tree, node, path).map(makepad_web_css::TransformOp::Matrix);
    if op.as_ref() != node.rare.as_deref().and_then(|r| r.motion.as_deref()) {
        node.edit_rare(|rare| rare.motion = op.map(std::sync::Arc::new));
    }
}

fn resolve(tree: &PaintableTree, n: &PaintNode, css: &str) -> Option<[f32; 6]> {
    if n.content == PaintContent::Inline { return None; }
    let bs = &n.style.box_style;
    let ext = bs.ext.as_deref()?;
    let (path, coord_box) = match css.rfind(')') {
        Some(i) => (&css[..=i], css[i+1..].trim()),
        None => ("", css),
    };
    let parent = n.parent.map(|p| &tree.nodes[p]).filter(|p| {
        !matches!(bs.position, Position::Absolute | Position::Fixed) || p.parent.is_some()
            || p.style.box_style.establishes_root_cb()
            || (bs.position == Position::Absolute && p.style.box_style.positioned_containing_block())
    });
    let r = match parent {
        None => Rect::new(0., 0., tree.viewport.width, tree.viewport.height),
        Some(p) => match coord_box {
            "content-box" | "fill-box" => p.content_rect(),
            "padding-box" => p.padding_box,
            _ => p.border_box,
        },
    };
    let target = n.transform_reference_box();
    let start = match ext.extra(P::OffsetPosition) {
        None | Some("normal") => Point::new(r.x + r.width * 0.5, r.y + r.height * 0.5),
        Some("auto") => Point::new(target.x, target.y),
        Some(s) => position(s, r)?,
    };
    let distance = ext.extra(P::OffsetDistance).unwrap_or("0px");
    let (point, tangent) = if path.is_empty() {
        let radii = parent.map_or([[0.; 2]; 4], |p| p.style.box_style.corner_radii(r));
        let params = parent.map_or([1.; 4], |p| p.style.box_style.corner_shape_params());
        if (0..4).any(|i| params[i] != 1. && radii[i][0] > 0.) {
            shaped_box(r, radii, params, distance)?
        } else {
            rounded_rect(r, radii, distance)?
        }
    } else {
        sample(path, r, start, target, distance)?
    };
    let a = match ext.extra(P::OffsetRotate).unwrap_or("auto") {
        "auto" => tangent,
        s if s.starts_with("auto ") => tangent + angle(&s[5..])?.to_radians(),
        s => angle(s)?.to_radians(),
    };
    let (c, s) = direction(a);
    let origin = &bs.fx.transform_origin;
    let o = Point::new(target.x + origin.x.resolve(target.width), target.y + origin.y.resolve(target.height));
    let anchor = match ext.extra(P::OffsetAnchor) {
        None | Some("auto") => o,
        Some(p) => position(p, target)?,
    };
    let (x, y) = (o.x - anchor.x, o.y - anchor.y);
    let m = [c, s, -s, c, point.x - o.x + c * x - s * y, point.y - o.y + s * x + c * y];
    m.iter().all(|v| v.is_finite()).then_some(m)
}
