#![forbid(unsafe_code)]
//! Float placement: the exclusion shelves of a block formatting context and
//! the placement of boxes beside them.

use crate::bfc::{box_edges, center_with_auto_margins, clamp, content_size, layout_box, min_max, outer_intrinsic_widths, BoxEdges, Constraint, Ctx, WidthMode, EPS};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::Frag;
use makepad_web_css::{Clear, Float, LengthOrAuto, WritingMode};
use makepad_web_types::{Point, Rect};

/// Exclusions are stored in the coordinates of the BFC that owns them.
#[derive(Clone)]
pub(crate) struct FloatContext {
    pub(crate) shelves: Vec<(Float, Rect)>,
    /// Indices with a bottom below the latest ordinary float top. Keep old
    /// rectangles addressable for negative margins and line-breaking retries.
    active: Vec<usize>,
    /// Sunk letters exclude lines and subsequent initials, but do not
    /// participate in the ordering or clearance of ordinary floats.
    initials: Vec<usize>,
    /// Only shaped floats need more than the margin rectangle. Indices
    /// increase in shelf order, and all geometry is relative to that shelf.
    shapes: Vec<(usize, FloatShape)>,
    /// Vertical measurement boxes have only logical dimensions. Keep their
    /// resolved physical contours by tree order across line-breaking trials.
    projected: Option<std::sync::Arc<std::collections::HashMap<u32, FloatShape>>>,
    pub(crate) exclusions: Vec<Exclusion>,
    pub(crate) last_top: f32,
    pub(crate) cleared: Point, // maximum bottom per side, excluding initials
}

impl Default for FloatContext {
    fn default() -> Self {
        Self {
            shelves: Vec::new(),
            active: Vec::new(),
            initials: Vec::new(),
            shapes: Vec::new(),
            projected: None,
            exclusions: Vec::new(),
            last_top: f32::NEG_INFINITY,
            cleared: Point::new(f32::NEG_INFINITY, f32::NEG_INFINITY),
        }
    }
}

/// A float's line-facing side, measured inward from its margin box.
/// Other floats and independent formatting contexts still see the whole shelf.
#[derive(Clone)]
struct FloatShape {
    top: f32,
    bottom: f32,
    contour: FloatContour,
}

#[derive(Clone)]
enum FloatContour {
    Box { side: f32, corners: [FloatCorner; 2] },
    Ellipse { center: f32, quadrant: FloatCorner },
    Polygon { contours: std::sync::Arc<[Vec<Point>]>, grow: f32 },
    Stripes { bands: std::sync::Arc<[(f32, f32)]>, period: f32, side: f32, slope: Point, width: f32 },
}

#[derive(Clone, Copy, Default)]
struct FloatCorner {
    radii: [f32; 2],
    inset: [f32; 2],
    s: f32,
}

impl FloatCorner {
    /// Horizontal cut at a distance from the top or bottom of the shape.
    fn cut(self, depth: f32) -> f32 {
        let Self { radii: [rx, ry], inset: [ix, iy], s } = self;
        if rx <= 0.0 || ry <= 0.0 || s == f32::INFINITY { return 0.0; }
        let y = depth + iy;
        if s == f32::NEG_INFINITY { return if depth < ry { rx } else { 0.0 }; }
        if s == 0.0 {
            // Perpendicular offset of the bevel's straight edge.
            let len = rx.hypot(ry);
            let d = (ix * (ry / len).powi(2) + iy * (rx / len).powi(2)) * len;
            return (rx * (ry - y) / ry + d / ry - ix).max(0.0);
        }
        // A uniform outward offset of a noncircular ellipse needs the
        // normal-based solution below, even for an ordinary round corner.
        if s == 1.0 && (rx == ry || ix != iy || ix >= 0.0) {
            let (x, h) = (rx - ix, ry - iy);
            if x <= 0.0 || depth >= h { return 0.0; }
            return x * (1.0 - (1.0 - (1.0 - depth / h).powi(2)).max(0.0).sqrt());
        }
        if s == -1.0 && rx == ry && ix == iy {
            if depth >= ry { return 0.0; }
            return (((ry + iy).powi(2) - y.powi(2)).max(0.0).sqrt() - ix).max(0.0);
        }
        // Solve the superellipse directly on the border edge. A parallel
        // edge uses the normal to the curve at the point being offset.
        let k = s.abs().exp2();
        let point = |t: f32| {
            let v = if s > 0.0 { 1.0 - t } else { t };
            let u = (1.0 - v.powf(k)).max(0.0).powf(1.0 / k);
            let x = if s > 0.0 { 1.0 - u } else { u } * rx;
            if ix == 0.0 && iy == 0.0 { return (x, t * ry); }
            let (nx, ny) = (ry * u.powf(k - 1.0), rx * v.powf(k - 1.0));
            let len = nx.hypot(ny).max(f32::MIN_POSITIVE);
            let d = ix * (nx / len).powi(2) + iy * (ny / len).powi(2);
            (x + nx / len * d - ix, t * ry + ny / len * d)
        };
        if ix == 0.0 && iy == 0.0 {
            return if depth >= ry { 0.0 } else { point(depth / ry).0 };
        }
        if y >= point(1.0).1 { return 0.0; }
        let (mut lo, mut hi) = (0.0, 1.0);
        while hi - lo > f32::EPSILON {
            let t = (lo + hi) / 2.0;
            if point(t).1 < y { lo = t; } else { hi = t; }
        }
        point(hi).0.max(0.0)
    }
}

/// Intervals along a gradient line whose interpolated alpha exceeds the
/// shape threshold. Coincident stops describe a hard edge.
fn alpha_bands(fill: &makepad_web_types::GradientFill, threshold: f32) -> Vec<(f32, f32)> {
    let stops = &fill.stops;
    let Some(last) = stops.last() else { return Vec::new() };
    let mut bands = Vec::new();
    let alpha = |i: usize| stops[i].color.a as f32 / 255.0;
    let first = if fill.repeating { stops[0].offset } else { 0. };
    let mut start = first;
    for i in 1..stops.len() {
        let (a, b) = (alpha(i - 1), alpha(i));
        if (a > threshold) == (b > threshold) { continue; }
        let (lo, hi) = (stops[i - 1].offset, stops[i].offset);
        let at = (lo + (hi - lo) * ((threshold - a) / (b - a))).max(first);
        if b > threshold { start = at; }
        else if at > start { bands.push((start, at)); }
    }
    let end = if fill.repeating { last.offset } else { f32::INFINITY };
    if start < end && alpha(stops.len() - 1) > threshold { bands.push((start, end)); }
    bands
}

/// Intersect the image rectangle with the two parallel alpha boundaries.
fn gradient_strip(kind: makepad_web_types::GradientKind, size: makepad_web_types::Size, (lo, hi): (f32, f32)) -> Vec<Point> {
    let (w, h) = (size.width, size.height);
    let mut points = vec![Point::ZERO, Point::new(w, 0.), Point::new(w, h), Point::new(0., h)];
    for (edge, lower) in [(lo, true), (hi, false)] {
        if lower && edge <= 0. || !lower && edge >= 1. { continue; }
        let mut next = Vec::new();
        for (&a, &b) in points.iter().zip(points.iter().cycle().skip(1)) {
            let (ta, tb) = (kind.t(a, size), kind.t(b, size));
            let inside = |t| if lower { t >= edge } else { t <= edge };
            if inside(ta) { next.push(a); }
            if inside(ta) != inside(tb) {
                let t = (edge - ta) / (tb - ta);
                next.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
            }
        }
        points = next;
    }
    points
}

impl FloatShape {
    fn of(f: &Frag<'_>, side: Float, width: f32) -> Option<Self> {
        Self::resolve(f, side, width, WritingMode::HorizontalTb)
    }

    fn resolve(f: &Frag<'_>, side: Float, width: f32, mode: WritingMode) -> Option<Self> {
        let bs = &f.style.box_style;
        let css = bs.ext.as_ref()?.extra(makepad_web_css::PropId::ShapeOutside)?;
        let is_inset = css.starts_with("inset(");
        let is_path = css.starts_with("path(") || css.starts_with("shape(");
        let gradient = css.split_once('(').is_some_and(|(name, _)| name.ends_with("-gradient"));
        let is_basic = is_path || css.starts_with("circle(") || css.starts_with("ellipse(") || css.starts_with("polygon(");
        let reference = if gradient { "content-box" } else if is_inset || is_basic { css.rsplit_once(") ").map_or("margin-box", |(_, name)| name) } else { css };
        let edges = |e: makepad_web_types::EdgeSizes| [e.top, e.right, e.bottom, e.left];
        let (m, b, p) = (edges(f.margin), edges(f.border), edges(f.padding));
        let mut inset = match reference {
            "margin-box" => m.map(|v| -v),
            "border-box" => [0.0; 4],
            "half-border-box" => b.map(|v| v * 0.5),
            "padding-box" => b,
            "content-box" => std::array::from_fn(|i| b[i] + p[i]),
            _ => return None,
        };
        // The fragment is in layout pixels. Shape functions and shape-margin
        // retain computed CSS lengths, including the lengths inside calc().
        let zoom = (f.style.inherited.effective_zoom() as f32).max(f32::MIN_POSITIVE);
        let grow = bs.shape_margin(width / zoom) * zoom;
        let w = f.size.width - inset[1] - inset[3];
        let h = f.size.height - inset[0] - inset[2];
        // The contour faces the line's inline edge. Its depth runs along
        // block progression. Keep percentages in physical coordinates.
        let (before, after, left, right) = match mode {
            WritingMode::HorizontalTb => (0, 2, 3, 1),
            WritingMode::VerticalRl | WritingMode::SidewaysRl => (1, 3, 0, 2),
            WritingMode::VerticalLr => (3, 1, 0, 2),
            WritingMode::SidewaysLr => (3, 1, 2, 0),
        };
        let edge = if side == Float::Left { right } else { left };
        let height = if mode.is_vertical() { f.size.width } else { f.size.height } + m[before] + m[after];
        let empty = Self { top: height, bottom: 0.0, contour: FloatContour::Box { side: 0.0, corners: Default::default() } };
        if is_basic || gradient {
            use makepad_web_css::{ClipPath, LengthPercentage, ShapeRadius};
            let top = m[before] + inset[before];
            let x = |v: LengthPercentage| v.resolve(w / zoom) * zoom;
            let y = |v: LengthPercentage| v.resolve(h / zoom) * zoom;
            let project = |x: f32, y: f32| {
                let d = [y, w - x, h - y, x];
                Point::new(m[edge] + inset[edge] + d[edge], top + d[before])
            };
            let polygon = |mut contours: Vec<Vec<Point>>| {
                contours.retain(|c| c.len() >= 3);
                let mut lo = f32::INFINITY;
                let mut hi = f32::NEG_INFINITY;
                let mut right = f32::NEG_INFINITY;
                for p in contours.iter_mut().flatten() {
                    *p = project(p.x * zoom, p.y * zoom);
                    lo = lo.min(p.y);
                    hi = hi.max(p.y);
                    right = right.max(p.x);
                }
                if right + grow <= 0.0 { return empty.clone(); }
                Self { top: lo - grow, bottom: height - hi - grow,
                    contour: FloatContour::Polygon { contours: contours.into(), grow } }
            };
            let rect = Rect::new(0., 0., w / zoom, h / zoom);
            let ellipse = |cx, cy, rx, ry| {
                if rx <= 0.0 || ry <= 0.0 { return empty.clone(); }
                let center = project(cx, cy);
                let radii = if mode.is_vertical() { [ry, rx] } else { [rx, ry] };
                let quadrant = FloatCorner { radii, inset: [-grow; 2], s: 1.0 };
                Self { top: center.y - radii[1] - grow, bottom: height - center.y - radii[1] - grow,
                    contour: FloatContour::Ellipse { center: center.x, quadrant } }
            };
            if gradient {
                use makepad_web_types::{GradientKind, Size};
                let tile = Size::new(rect.width, rect.height);
                let (fill, threshold) = bs.shape_gradient(tile)?;
                let mut bands = alpha_bands(&fill, threshold);
                if bands.is_empty() { return Some(empty); }
                if fill.repeating {
                    let GradientKind::Linear { angle_deg } = fill.kind else { return None };
                    if grow > 0. { return None; }
                    let (width, depth) = if mode.is_vertical() { (h, w) } else { (w, h) };
                    if width <= 0. || depth <= 0. { return Some(empty); }
                    // Measure along the gradient line, increasing inward from
                    // the line-facing edge. Keep only a single period of ink.
                    let (dx, dy) = match angle_deg.rem_euclid(360.) {
                        0. => (0., -1.), 90. => (1., 0.), 180. => (0., 1.), 270. => (-1., 0.),
                        a => (a.to_radians().sin(), -a.to_radians().cos()),
                    };
                    let inward = [dy, -dx, -dy, dx];
                    let reverse = inward[edge] < 0.;
                    let slope = Point::new(inward[edge].abs(), if reverse { -inward[before] } else { inward[before] });
                    let len = width * slope.x + depth * slope.y.abs();
                    let period = (fill.stops.last()?.offset - fill.stops[0].offset) * len;
                    let offset = depth * slope.y.min(0.);
                    for (a, b) in &mut bands {
                        if reverse { (*a, *b) = (1. - *b, 1. - *a); }
                        *a = *a * len + offset;
                        *b = *b * len + offset;
                    }
                    let side = m[edge] + inset[edge];
                    return Some(Self { top, bottom: height - top - depth,
                        contour: FloatContour::Stripes { bands: bands.into(), period, side, slope, width } });
                }
                return match fill.kind {
                    GradientKind::Linear { .. } => Some(polygon(bands.into_iter()
                        .map(|band| gradient_strip(fill.kind, tile, band)).collect())),
                    GradientKind::Radial { center, radii } => {
                        let &(_, end) = bands.last()?;
                        if !end.is_finite() { return None; }
                        Some(ellipse(center.x * zoom, center.y * zoom, radii.width * end * zoom, radii.height * end * zoom))
                    }
                    GradientKind::Conic { .. } => None,
                };
            }
            let function = &css[..=css.rfind(')')?];
            if is_path {
                return Some(polygon(crate::shape_geometry::path_contours(function, rect)?));
            }
            if let Some(makepad_web_types::ClipShape::Polygon { points, .. }) = crate::shape_geometry::rounded_polygon(function, rect) {
                return Some(polygon(vec![points]));
            }
            let radius = |r: ShapeRadius, near: f32, far: f32, basis: f32| match r {
                ShapeRadius::ClosestSide => near,
                ShapeRadius::FarthestSide => far,
                ShapeRadius::Length(lp) => lp.resolve(basis / zoom).max(0.0) * zoom,
            };
            let (cx, cy, rx, ry) = match bs.shape_outside_geometry()? {
                ClipPath::Circle { r, at } => {
                    let (cx, cy) = (x(at.x), y(at.y));
                    let sides = [cx.abs(), (w - cx).abs(), cy.abs(), (h - cy).abs()];
                    let r = radius(r, sides.into_iter().fold(f32::INFINITY, f32::min),
                        sides.into_iter().fold(0.0, f32::max), w.hypot(h) * std::f32::consts::FRAC_1_SQRT_2);
                    (cx, cy, r, r)
                }
                ClipPath::Ellipse { rx, ry, at } => {
                    let (cx, cy) = (x(at.x), y(at.y));
                    let axis = |r, c: f32, span: f32| {
                        let (a, b) = (c.abs(), (span - c).abs());
                        radius(r, a.min(b), a.max(b), span)
                    };
                    (cx, cy, axis(rx, cx, w), axis(ry, cy, h))
                }
                ClipPath::Polygon { points, .. } => {
                    return Some(polygon(vec![points.into_iter()
                        .map(|(px, py)| Point::new(px.resolve(rect.width), py.resolve(rect.height))).collect()]));
                }
                ClipPath::None => match crate::shape_geometry::css_clip(function, rect)? {
                    makepad_web_types::ClipShape::Ellipse { center, radii } =>
                        (center.x * zoom, center.y * zoom, radii.width * zoom, radii.height * zoom),
                    _ => return None,
                },
                _ => return None,
            };
            return Some(ellipse(cx, cy, rx, ry));
        }
        let (radii, params) = if is_inset {
            let (edges, radii) = bs.shape_inset(w / zoom, h / zoom)?;
            let edges = edges.map(|d| d * zoom);
            let radii = radii.map(|r| r.map(|d| d * zoom));
            for i in 0..4 { inset[i] += edges[i]; }
            if edges[1] + edges[3] >= w || edges[0] + edges[2] >= h {
                return Some(empty);
            }
            (radii, [1.0; 4])
        } else {
            (bs.corner_radii(Rect::new(0.0, 0.0, f.size.width, f.size.height)), bs.corner_shape_params())
        };
        let corners = [before, after].map(|block| {
            let c = if (edge + 1) % 4 == block { block } else { edge };
            let mut radius = radii[c];
            if mode.is_vertical() { radius.swap(0, 1); }
            let mut offset = [inset[edge], inset[block]];
            if is_inset {
                offset = [0.0; 2];
            } else if reference == "margin-box" {
                for j in 0..2 {
                    let margin = -offset[j];
                    let r = radius[j];
                    let growth = if margin > r { margin * (1.0 + (r / margin - 1.0).powi(3)) } else { margin };
                    radius[j] = (r + growth).max(0.0);
                }
                offset = [0.0; 2];
            }
            FloatCorner { radii: radius, inset: offset.map(|v| v - grow), s: params[c] }
        });
        let contour = FloatContour::Box { side: m[edge] + inset[edge] - grow, corners };
        Some(Self { top: m[before] + inset[before] - grow, bottom: m[after] + inset[after] - grow, contour })
    }

    fn exclusion(&self, shelf: Rect, top: f32, bottom: f32) -> Option<f32> {
        let (top, bottom) = (top.max(shelf.y), bottom.min(shelf.bottom()));
        let (start, end) = (shelf.y + self.top, shelf.bottom() - self.bottom);
        if top >= bottom || start >= bottom || end <= top || start >= end { return None; }
        let amount = match &self.contour {
            FloatContour::Box { side, corners } => {
                side + corners[0].cut(bottom - start).max(corners[1].cut(end - top))
            }
            FloatContour::Ellipse { center, quadrant } => {
                let half = quadrant.radii[0] - quadrant.inset[0] - quadrant.cut((bottom - start).min(end - top));
                if center + half <= 0.0 { return None; }
                center - half
            }
            FloatContour::Stripes { bands, period, side, slope, width } => {
                let a = (top.max(start) - start) * slope.y;
                let b = (bottom.min(end) - start) * slope.y;
                let (lo, hi) = (a.min(b), a.max(b));
                let mut nearest = *width;
                for &(s, e) in bands.iter() {
                    // First copy whose far edge is strictly beyond the
                    // line's near edge. Tiny periods need no extra work.
                    let next = lo + (s - lo).rem_euclid(*period);
                    let near = if next - period + (e - s) > lo { next - period } else { next };
                    if near < hi || near == hi && slope.x > 0. {
                        nearest = 0.;
                        break;
                    }
                    if slope.x > 0. { nearest = nearest.min((near - hi) / slope.x); }
                }
                if nearest >= *width { return None; }
                side + nearest
            }
            FloatContour::Polygon { contours, grow } => {
                let (top, bottom, grow) = (top - shelf.y, bottom - shelf.y, *grow);
                let mut min = shelf.width;
                // Clip each offset edge to the open line band. Shape-margin
                // rounds the joins with circles centered at the vertices.
                let edges = contours.iter().flat_map(|points| points.iter().zip(points.iter().cycle().skip(1)));
                for (&p, &q) in edges {
                    let d = (top - p.y).max(p.y - bottom).max(0.0);
                    if d < grow { min = min.min(p.x - ((grow - d) * (grow + d)).sqrt()); }
                    let (p, q) = if p.y <= q.y { (p, q) } else { (q, p) };
                    let (dx, dy) = (q.x - p.x, q.y - p.y);
                    if dy == 0.0 { continue; }
                    let scale = if grow > 0.0 { grow / dx.hypot(dy) } else { 0.0 };
                    let (x, y) = (p.x - scale * dy, p.y + scale * dx);
                    if y < bottom && y + dy > top {
                        let edge = if dx >= 0.0 { top.max(y) } else { bottom.min(y + dy) };
                        min = min.min(x + dx * ((edge - y) / dy));
                    }
                }
                min
            }
        };
        (amount < shelf.width).then_some(amount.max(0.0))
    }
}

/// Positioned exclusions constrain line fragments but never participate in
/// float placement, clearance or the height of their containing block.
#[derive(Clone, Copy)]
pub(crate) struct Exclusion {
    rect: Rect,
    flow: WrapFlow,
}

#[derive(Clone, Copy)]
enum WrapFlow { Both, Left, Right, Clear, Minimum, Maximum }

impl Exclusion {
    /// An absolute margin box with definite size and insets can be established
    /// before the normal-flow lines, regardless of its position in tree order.
    pub(crate) fn collect(b: &BoxNode<'_>, origin: Point, w: f32, h: Option<f32>, out: &mut Vec<Self>) {
        use makepad_web_css::{Direction, PropId};
        use crate::box_tree::InlineItem;
        let rtl = b.style.inherited.direction == Direction::Rtl;
        let inline = b.inline.iter().filter_map(|item| match item {
            InlineItem::OutOfFlow(c) => Some(c),
            _ => None,
        });
        for child in b.children.iter().chain(inline) {
            if !child.is_out_of_flow() { continue; }
            let bs = &child.style.box_style;
            let flow = match bs.ext.as_ref().and_then(|e| e.extra(PropId::WrapFlow)) {
                Some("both") => WrapFlow::Both,
                Some("start") => if rtl { WrapFlow::Right } else { WrapFlow::Left },
                Some("end") => if rtl { WrapFlow::Left } else { WrapFlow::Right },
                Some("clear") => WrapFlow::Clear,
                Some("maximum") => WrapFlow::Maximum,
                Some("minimum") => WrapFlow::Minimum,
                _ => continue,
            };
            let e = box_edges(&child.style, w);
            let sizing = bs.limits.box_sizing;
            let Some(width) = content_size(&bs.width, Some(w), e.pb_width(), sizing) else { continue };
            let Some(height) = content_size(&bs.height, h, e.pb_height(), sizing) else { continue };
            let (lo, hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(w), e.pb_width(), sizing);
            let width = clamp(width, lo, hi) + e.pb_width() + e.margin.horizontal();
            let (lo, hi) = min_max(&bs.limits.min_height, &bs.limits.max_height, h, e.pb_height(), sizing);
            let height = clamp(height, lo, hi) + e.pb_height() + e.margin.vertical();
            let inset = &bs.pos.inset;
            let left = inset.left.resolve(w);
            let right = inset.right.resolve(w).map(|r| w - r - width);
            let Some(x) = (if rtl { right.or(left) } else { left.or(right) }) else { continue };
            let Some(y) = inset.top.resolve_opt(h).or_else(|| Some(h? - inset.bottom.resolve_opt(h)? - height)) else { continue };
            if width > 0. && height > 0. {
                out.push(Self { rect: Rect::new(origin.x + x, origin.y + y, width, height), flow });
            }
        }
    }
}

impl crate::ifc::Lines<'_, '_> {
    /// Intersect the float band with each active exclusion. A two-sided
    /// exclusion can leave several fragments on the same line.
    pub(crate) fn exclusion_band(&mut self, height: f32, need: f32, finishing: bool) {
        let mut top = self.origin.y + self.y;
        let mut blocked = Vec::new();
        loop {
            let (left, width) = self.floats.band_for_line(self.origin, self.y, height, self.full_width, self.line_float_count);
            let mut bottom = f32::INFINITY;
            blocked.clear();
            for ex in &self.floats.exclusions {
                let r = ex.rect;
                if r.y >= top + height.max(EPS) || r.bottom() <= top { continue; }
                let (x, end) = (r.x - self.origin.x, r.right() - self.origin.x);
                if x >= left + width || end <= left { continue; }
                bottom = bottom.min(r.bottom());
                let (before, after) = ((x - left).max(0.), (left + width - end).max(0.));
                let (keep_left, keep_right) = match ex.flow {
                    WrapFlow::Both => (true, true),
                    WrapFlow::Left => (true, false),
                    WrapFlow::Right => (false, true),
                    WrapFlow::Clear => (false, false),
                    WrapFlow::Minimum => (before <= after, after <= before),
                    WrapFlow::Maximum => (before >= after, after >= before),
                };
                let lo = if keep_left { x.max(left) } else { left };
                let hi = if keep_right { end.min(left + width) } else { left + width };
                blocked.push((lo, hi));
            }
            // Merge the holes in reading order. Mirroring RTL makes both
            // directions a single forward walk over disjoint free spans.
            if !self.ltr {
                for (lo, hi) in &mut blocked { (*lo, *hi) = (-*hi, -*lo); }
            }
            blocked.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let (mut cursor, far) = if self.ltr { (left, left + width) } else { (-left - width, -left) };
            self.next_span = None;
            let mut index = 0;
            let mut found = false;
            for (lo, hi) in blocked.iter().copied().chain([(far, far)]) {
                if lo > cursor {
                    if found {
                        self.next_span = Some(index);
                        break;
                    }
                    if index >= self.span_index && lo - cursor + EPS >= need {
                        self.span_index = index;
                        self.left = if self.ltr { cursor } else { -lo };
                        self.avail = lo - cursor;
                        found = true;
                    }
                    index += 1;
                }
                cursor = cursor.max(hi);
            }
            if found { return; }
            if !finishing && need <= EPS {
                (self.left, self.avail) = (left, 0.);
                return;
            }
            if self.span_height > 0. {
                top += self.span_height;
                self.span_height = 0.;
            } else if bottom.is_finite() {
                top = bottom;
            } else {
                (self.left, self.avail) = self.floats.fit(self.origin, &mut self.y, height, self.full_width, need);
                return;
            }
            self.y = top - self.origin.y;
            self.span_index = 0;
        }
    }
}

impl FloatContext {
    pub(crate) fn project_shapes(&mut self, b: &BoxNode<'_>, view: &BoxNode<'_>, inline: f32) {
        use crate::box_tree::InlineItem;
        for (src, dst) in b.inline.iter().zip(&view.inline) {
            let (InlineItem::Float(child), InlineItem::Float(projected)) = (src, dst) else { continue };
            let bs = &child.style.box_style;
            if bs.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::ShapeOutside)).is_none() { continue; }
            let e = box_edges(&child.style, inline);
            let mut f = Frag::new(child);
            (f.border, f.padding, f.margin) = (e.border, e.padding, e.margin);
            let logical = &projected.style.box_style;
            f.size = makepad_web_types::Size::new(logical.height.resolve(inline).unwrap_or(0.), logical.width.resolve(inline).unwrap_or(0.));
            if let Some(shape) = FloatShape::resolve(&f, bs.float, inline, b.style.inherited.writing_mode()) {
                std::sync::Arc::make_mut(self.projected.get_or_insert_with(Default::default)).insert(child.order, shape);
            }
        }
    }

    pub(crate) fn has_shapes(&self) -> bool { !self.shapes.is_empty() }

    pub(crate) fn clear_y(&self, clear: Clear) -> f32 {
        self.clearance(clear, false)
    }

    fn clearance(&self, clear: Clear, for_float: bool) -> f32 {
        if clear == Clear::None { return f32::NEG_INFINITY }
        let mut bottom = match clear {
            Clear::Left => self.cleared.x, Clear::Right => self.cleared.y,
            _ => self.cleared.x.max(self.cleared.y),
        };
        if for_float { return bottom }
        for &i in &self.initials {
            let (side, rect) = self.shelves[i];
            if clear == Clear::Both || matches!((clear, side), (Clear::Left, Float::Left) | (Clear::Right, Float::Right)) {
                bottom = bottom.max(rect.bottom());
            }
        }
        bottom
    }

    pub(crate) fn clear_y_from(&self, clear: Clear, from_idx: usize) -> f32 {
        if clear == Clear::None || from_idx >= self.shelves.len() {
            return f32::NEG_INFINITY;
        }
        let mut bottom = f32::NEG_INFINITY;
        for &(side, rect) in &self.shelves[from_idx..] {
            if clear == Clear::Both || matches!((clear, side), (Clear::Left, Float::Left) | (Clear::Right, Float::Right)) {
                bottom = bottom.max(rect.bottom());
            }
        }
        bottom
    }

    fn candidates(&self, top: f32) -> impl Iterator<Item = (usize, (Float, Rect))> + '_ {
        let forward = top >= self.last_top;
        let old = if forward { 0 } else { self.shelves.len() };
        let active = if forward { self.active.as_slice() } else { &[] };
        (0..old).chain(active.iter().copied()).map(|i| (i, self.shelves[i]))
    }

    fn push_shelf(&mut self, side: Float, rect: Rect, initial: bool) {
        if !initial {
            if rect.y > self.last_top {
                self.active.retain(|&i| self.shelves[i].1.bottom() > rect.y);
            } else if rect.y < self.last_top {
                // A change of local coordinates can round a top backwards.
                self.active.clear();
                self.active.extend((0..self.shelves.len()).filter(|&i| self.shelves[i].1.bottom() > rect.y));
            }
            self.last_top = rect.y;
            let edge = if side == Float::Left { &mut self.cleared.x } else { &mut self.cleared.y };
            *edge = edge.max(rect.bottom());
        }
        self.active.push(self.shelves.len());
        self.shelves.push((side, rect));
    }

    /// [`Self::band`] with `y` in the coordinates of the context.
    /// Zero/negative-width floats (`width <= 0`) do not exclude lines or BFCs;
    /// zero-height positive-width floats still exclude boxes that strictly straddle their `y`.
    fn band_at(&self, origin: Point, y: f32, height: f32, width: f32, line: Option<(usize, f32)>) -> (f32, f32, bool) {
        // An unobstructed line has the exact local width. Taking the
        // difference of its document edges would round with the origin.
        if self.shelves.is_empty() { return (0., width.max(0.), false); }
        let (mut left, mut right) = (origin.x, origin.x + width);
        let mut hit = false;
        for (idx, (side, r)) in self.candidates(y) {
            if line.is_some_and(|(limit, max_y)| idx >= limit && r.y > max_y) {
                continue;
            }
            if r.width > 0.0 && r.y < y + height.max(EPS) && r.bottom() > y {
                let shape = line.and_then(|_| self.shapes.binary_search_by_key(&idx, |s| s.0).ok());
                let cut = if let Some(i) = shape {
                    let shape = &self.shapes[i].1;
                    let Some(cut) = shape.exclusion(r, y, y + height.max(EPS)) else { continue };
                    cut
                } else { 0.0 };
                hit = true;
                if side == Float::Left { left = left.max(r.right() - cut) } else { right = right.min(r.x + cut) }
            }
        }
        (left - origin.x, (right - left).max(0.0), hit)
    }

    /// Raw overlapping left-float right edge and right-float left edge (in BFC coords)
    /// across `[top, top + height)`, ignoring zero-width floats.
    fn raw_edges(&self, top: f32, height: f32) -> (Option<f32>, Option<f32>) {
        let (mut fl, mut fr): (Option<f32>, Option<f32>) = (None, None);
        for (_, (side, r)) in self.candidates(top) {
            if r.width > 0.0 && r.y < top + height.max(EPS) && r.bottom() > top {
                if side == Float::Left {
                    fl = Some(fl.map_or(r.right(), |v| v.max(r.right())));
                } else {
                    fr = Some(fr.map_or(r.x, |v| v.min(r.x)));
                }
            }
        }
        (fl, fr)
    }

    /// Left edge and available width relative to the local content box.
    pub(crate) fn band(&self, origin: Point, y: f32, height: f32, width: f32) -> (f32, f32) {
        let (l, w, _) = self.band_at(origin, origin.y + y, height, width, None);
        (l, w)
    }

    /// Like [`Self::band`], ignoring floats pushed below `y` after `limit` shelves existed.
    pub(crate) fn band_for_line(&self, origin: Point, y: f32, height: f32, width: f32, limit: usize) -> (f32, f32) {
        let top = origin.y + y;
        let (l, w, _) = self.band_at(origin, top, height, width, Some((limit, top + EPS)));
        (l, w)
    }

    /// Find a band that can hold a line or an independent formatting context.
    ///
    /// The walk down the shelves stays in the coordinates of the context: `(bottom -
    /// origin.y) + origin.y` can round to just above `bottom`, and a walk in local
    /// coordinates would then step to the same shelf for ever. Each step here moves to a
    /// lower shelf or shape bottom, so each contributes at most two steps.
    pub(crate) fn fit(&self, origin: Point, y: &mut f32, h: f32, w: f32, need: f32) -> (f32, f32) {
        self.fit_for_line(origin, y, h, w, need, self.shelves.len())
    }

    pub(crate) fn fit_for_line(&self, origin: Point, y: &mut f32, h: f32, w: f32, need: f32, limit: usize) -> (f32, f32) {
        let mut top = origin.y + *y;
        let init_top = top;
        let mut previous = top;
        let band = |at| self.band_at(origin, at, h, w, Some((limit, init_top + EPS)));
        loop {
            let (left, avail, hit) = band(top);
            if avail + EPS >= need || (avail >= w && (w > EPS || !hit)) {
                if self.shapes.is_empty() || previous == top || need > w {
                    return (left, avail);
                }
                // A receding contour can make room before its bottom.
                // Refine only the final shelf interval, to layout precision,
                // keeping the successful band even at a discontinuity.
                let mut fit = (left, avail);
                while top - previous > EPS {
                    let mid = previous * 0.5 + top * 0.5;
                    if mid <= previous || mid >= top { break; }
                    let (x, room, _) = band(mid);
                    if room >= need {
                        fit = (x, room);
                        top = mid;
                    } else {
                        previous = mid;
                    }
                }
                *y = top - origin.y;
                return fit;
            }
            let next = self.candidates(top)
                .filter(|&(idx, (_, r))| r.width > 0.0 && (idx < limit || r.y <= init_top + EPS))
                .map(|(_, (_, r))| r.bottom())
                .chain(self.shapes.iter().map(|(i, shape)| self.shelves[*i].1.bottom() - shape.bottom.max(0.0)))
                .filter(|v| *v > top)
                .min_by(f32::total_cmp);
            let Some(next) = next else { return (left, avail) };
            previous = top;
            top = next;
            *y = top - origin.y;
        }
    }

    /// Places a float according to CSS 2.1 §9.5.1 Rules 1, 2, 3, and 7, including
    /// floats in the same BFC that lie outside the float's containing block.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn place_float(&self, side: Float, origin: Point, y: &mut f32, h: f32, cb_w: f32, w: f32, raw_w: f32) -> f32 {
        let mut top = origin.y + *y;
        let cb_left = origin.x;
        let cb_right = origin.x + cb_w;
        loop {
            let mut left_edge = cb_left;
            let mut right_edge = cb_right;
            let mut left_floats = false;
            let mut right_floats = false;
            let mut min_right_x = f32::INFINITY;
            let mut max_left_right = f32::NEG_INFINITY;
            let mut next_bottom: Option<f32> = None;
            for (_, (s, r)) in self.candidates(top) {
                if r.width <= 0.0 {
                    continue;
                }
                if r.y < top + h.max(EPS) && r.bottom() > top {
                    if r.bottom() > top {
                        next_bottom = Some(next_bottom.map_or(r.bottom(), |b| b.min(r.bottom())));
                    }
                    if s == Float::Left {
                        left_floats = true;
                        left_edge = left_edge.max(r.right());
                        max_left_right = max_left_right.max(r.right());
                    } else {
                        right_floats = true;
                        right_edge = right_edge.min(r.x);
                        min_right_x = min_right_x.min(r.x);
                    }
                }
            }
            let x = if side == Float::Right { right_edge - w } else { left_edge };
            // Rule 3: left float's right outer edge may not be right of any overlapping right float's left edge
            // (and vice versa), even if the opposite float lies outside the containing block.
            let rule3_conflict = if side == Float::Left {
                right_floats && x + raw_w > min_right_x + EPS
            } else {
                left_floats && (x + w - raw_w) < max_left_right - EPS
            };
            // Rule 7: a left float with another left float to its left may not stick out past CB right
            // (and symmetrically for right floats).
            let rule7_conflict = if side == Float::Left {
                x + raw_w > cb_right + EPS && self.candidates(top).any(|(_, (s, r))| {
                    s == Float::Left && r.width > 0.0
                        && r.y < top + h.max(EPS) && r.bottom() > top && r.x < x + EPS
                })
            } else {
                (x + w - raw_w) < cb_left - EPS && self.candidates(top).any(|(_, (s, r))| {
                    s == Float::Right && r.width > 0.0
                        && r.y < top + h.max(EPS) && r.bottom() > top && r.right() > x + w - EPS
                })
            };
            if (rule3_conflict || rule7_conflict) && next_bottom.is_some() {
                top = next_bottom.unwrap();
                *y = top - origin.y;
                continue;
            }
            return x - origin.x;
        }
    }

    pub(crate) fn add(&mut self, side: Float, rect: Rect) {
        // A row of adjacent floats has one exclusion edge.
        if rect.width > 0.0 && rect.height > 0.0 && !self.shapes.last().is_some_and(|(i, _)| i + 1 == self.shelves.len())
            && !self.initials.last().is_some_and(|i| i + 1 == self.shelves.len()) {
            if let Some((s, last)) = self.shelves.last_mut() {
                if *s == side && last.width > 0.0 && last.height > 0.0 && last.y == rect.y && last.height == rect.height &&
                    (last.right() == rect.x || rect.right() == last.x) {
                    last.width += rect.width;
                    last.x = last.x.min(rect.x);
                    return
                }
            }
        }
        self.push_shelf(side, rect, false);
    }

    /// Restrict contour fitting to the lines selected by initial-letter-wrap.
    pub(crate) fn end_initial_contour(&mut self) {
        if let Some(&index) = self.initials.last() {
            if let Ok(i) = self.shapes.binary_search_by_key(&index, |&(i, _)| i) {
                self.shapes.remove(i);
            }
        }
    }

    pub(crate) fn adjust_initial(&mut self, width_delta: f32, height_delta: f32) {
        let Some(&i) = self.initials.last() else { return };
        let (side, rect) = &mut self.shelves[i];
        if *side == Float::Right { rect.x -= width_delta; }
        rect.width += width_delta;
        rect.height += height_delta;
        if rect.bottom() > self.last_top {
            if let Err(pos) = self.active.binary_search(&i) { self.active.insert(pos, i); }
        }
    }
}

pub(crate) fn place_inline_float<'a>(
    ctx: &mut Ctx, child: &'a BoxNode<'a>, floats: &mut FloatContext, origin: Point,
    width: f32, cb_height: Option<f32>, from: f32, occupied: f32, line_height: f32,
) -> Frag<'a> {
    let c = Constraint { cb_width: width, cb_height, width: WidthMode::FitContent, forced_height: None, independent: true };
    let mut f = layout_box(ctx, child, &c);
    let raw_w = f.size.width + f.margin.horizontal();
    let w = raw_w.max(0.0);
    let h = (f.size.height + f.margin.vertical()).max(0.0);
    let side = child.style.box_style.float;
    let initial = child.id.is_none() && child.style.is_initial_letter();
    let mut y = from.max(floats.clearance(child.style.box_style.clear, !initial) - origin.y);
    if !initial {
        y = y.max(floats.last_top - origin.y);
    }
    if let Some(&(previous, r)) = floats.initials.last().map(|&i| &floats.shelves[i]) {
        // CSS Inline 3 §7.9: each initial clears the previous one. An
        // inline-start float on a later line also clears the sunk letter.
        if initial || (side == previous && origin.y + from > r.y + EPS) {
            y = y.max(r.bottom() - origin.y);
        }
    }
    if occupied > 0.0 && y < from + line_height && occupied + w > floats.band(origin, y, h, width).1 + EPS {
        y = from + line_height;
    }
    let x = floats.place_float(side, origin, &mut y, h, width, w, raw_w);
    let rect = Rect::new(origin.x + x, origin.y + y, w, h);
    let shape = floats.projected.as_ref().and_then(|shapes| shapes.get(&child.order)).cloned()
        .or_else(|| FloatShape::of(&f, side, width));
    if initial || shape.is_some() {
        if let Some(shape) = shape { floats.shapes.push((floats.shelves.len(), shape)); }
        if initial { floats.initials.push(floats.shelves.len()); }
        floats.push_shelf(side, rect, initial);
    } else {
        floats.add(side, rect);
    }
    let pos_x = if side == Float::Right { x + w - f.size.width - f.margin.right } else { x + f.margin.left };
    f.pos = Point::new(pos_x, y + f.margin.top);
    f
}

/// Align an independent box (new BFC, table, or block replaced element) in the
/// exclusion band that spans its height (CSS 2.1 §9.5). Returns `(border_box_x, frag)`
/// relative to `origin.x`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn beside_floats<'a>(
    ctx: &mut Ctx, child: &'a BoxNode<'a>, constraint: Constraint, floats: &FloatContext,
    origin: Point, top: &mut f32, edge: &BoxEdges, rtl: bool, parent_is_bfc: bool,
) -> (f32, Frag<'a>) {
    let bs = &child.style.box_style;
    let cb = constraint.cb_width;
    let pb = edge.pb_width();
    let (min, max) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(cb), pb, bs.limits.box_sizing);
    let specified = content_size(&bs.width, Some(cb), pb, bs.limits.box_sizing);
    let (lo, hi) = outer_intrinsic_widths(ctx, child);
    // A `width: stretch` box fills the band beside the floats like an auto-width block, replaced or not.
    let replaced = matches!(child.kind, BoxKind::Replaced(_)) && !matches!(bs.width, LengthOrAuto::Stretch(None));
    // So does a `stretch` limit: it is resolved against the band, not the containing block.
    let stretch_min = matches!(bs.limits.min_width, LengthOrAuto::Stretch(None));
    let stretch_max = matches!(bs.limits.max_width, LengthOrAuto::Stretch(None));
    let stretch_limit = stretch_min || stretch_max;
    let min_border = if matches!(child.kind, BoxKind::Table) {
        specified.map_or((lo - edge.margin.horizontal()).max(0.0), |w| clamp(w, min, max) + pb)
    } else if stretch_limit {
        min + pb
    } else if replaced {
        (lo - edge.margin.horizontal()).max(0.0)
    } else {
        specified.map_or(min + pb, |w| clamp(w, min, max) + pb)
    };
    let mut height = EPS;
    let mut cur_top = origin.y + *top;
    loop {
        let (fl, fr) = floats.raw_edges(cur_top, height);
        let next = floats.candidates(cur_top)
            .filter(|(_, (_, r))| r.width > 0.0 && r.y < cur_top + height.max(EPS) && r.bottom() > cur_top)
            .map(|(_, (_, r))| r.bottom())
            .min_by(f32::total_cmp);
        let ml = if edge.auto[3] { 0.0 } else { edge.margin.left };
        let mr = if edge.auto[1] { 0.0 } else { edge.margin.right };
        let cb_l = origin.x;
        let cb_r = origin.x + cb;
        let (bx0, bx1, overlaps) = if (specified.is_some() || replaced) && !stretch_limit {
            let bw = min_border;
            if rtl {
                let mut x1 = cb_r - mr;
                if let Some(rf) = fr {
                    x1 = x1.min(rf);
                }
                let x0 = x1 - bw;
                let cb_l_eff = cb_l + ml.min(0.0);
                let bad = fl.is_some_and(|lf| x0 < lf - EPS)
                    || (fr.is_some() && x0 < cb_l_eff - EPS);
                (x0, x1, bad)
            } else {
                let mut x0 = cb_l + ml;
                if let Some(lf) = fl {
                    x0 = x0.max(lf);
                }
                let x1 = x0 + bw;
                let cb_r_eff = cb_r - mr.min(0.0);
                let bad = fr.is_some_and(|rf| x1 > rf + EPS)
                    || (fl.is_some() && x1 > cb_r_eff + EPS);
                (x0, x1, bad)
            }
        } else {
            // Auto-width BFC or table beside floats (CSS 2.1 §9.5 & §10.3.3):
            // negative margins prop up the minimum border-box width to `-(ml + mr)`
            // without pulling the border-box outside the clear float band, and an
            // overconstrained line-end margin runs off the line-end edge rather than
            // colliding with a line-start float.
            // At the formatting-context root the exclusion band ends at the
            // root's own content edges. An intervening normal-flow wrapper can
            // use its negative margins on the side without a float.
            let (fl, fr) = if parent_is_bfc && (fl.is_some() || fr.is_some()) {
                (Some(fl.map_or(cb_l, |lf| lf.max(cb_l))), Some(fr.map_or(cb_r, |rf| rf.min(cb_r))))
            } else { (fl, fr) };
            let (mut zfl, mut zfr) = (fl, fr);
            for (_, (side, r)) in floats.candidates(cur_top) {
                if r.width == 0.0 && r.height > 0.0 && r.y < cur_top + height.max(EPS) && r.bottom() > cur_top {
                    if side == Float::Left {
                        zfl = Some(zfl.map_or(r.right(), |v| v.max(r.right())));
                    } else {
                        zfr = Some(zfr.map_or(r.x, |v| v.min(r.x)));
                    }
                }
            }
            let x0 = zfl.map_or(cb_l + ml, |lf| (cb_l + ml).max(lf));
            let x1 = zfr.map_or(cb_r - mr, |rf| (cb_r - mr).min(rf));
            let req = min_border.max((-ml - mr).max(0.0));
            let bad = if fl.is_none() && fr.is_none() {
                false
            } else if rtl {
                let end_edge = zfl.map_or(cb_l + ml.min(0.0), |lf| (cb_l + ml.min(0.0)).max(lf));
                x1 - req < end_edge - EPS
            } else {
                let end_edge = zfr.map_or(cb_r - mr.min(0.0), |rf| (cb_r - mr.min(0.0)).min(rf));
                x0 + req > end_edge + EPS
            };
            (x0, x1, bad)
        };
        if overlaps {
            if let Some(n) = next {
                cur_top = n;
                *top = cur_top - origin.y;
                continue;
            }
        }
        let mut c = constraint;
        let band_w = (bx1 - bx0).max(0.0);
        if (fl.is_some() || fr.is_some()) && stretch_limit {
            let fill = (band_w - pb).max(0.0);
            let preferred = specified.unwrap_or(if replaced { (lo - edge.margin.horizontal() - pb).max(0.0) } else { fill });
            let (min, max) = (if stretch_min { fill } else { min }, if stretch_max { fill } else { max });
            c.width = WidthMode::Forced(clamp(preferred, min, max) + pb);
        } else if (fl.is_some() || fr.is_some()) && specified.is_none() && !replaced {
            let mut width = band_w.max(min_border);
            if matches!(child.kind, BoxKind::Table) {
                width = width.min((hi - edge.margin.horizontal()).max(0.0));
            }
            c.width = WidthMode::Forced(clamp(width - pb, min, max) + pb);
        }
        let mut f = layout_box(ctx, child, &c);
        if f.size.height > height && floats.raw_edges(cur_top, f.size.height) != (fl, fr) {
            height = f.size.height;
            continue;
        }
        let x = if (fl.is_some() || fr.is_some()) && (edge.auto[3] || edge.auto[1]) {
            let mut margins = box_edges(&child.style, cb);
            let band_l = fl.map_or(cb_l, |lf| cb_l.max(lf));
            let band_r = fr.map_or(cb_r, |rf| cb_r.min(rf));
            center_with_auto_margins(&mut margins, (band_r - band_l).max(0.0), f.size.width);
            f.margin = margins.margin;
            (band_l - origin.x) + f.margin.left
        } else if fl.is_none() && fr.is_none() {
            if rtl && !(cb - f.size.width - edge.margin.horizontal() > 0.0 && (edge.auto[1] || edge.auto[3])) {
                f.margin.left = cb - f.size.width - edge.margin.right;
                f.margin.right = edge.margin.right;
            }
            f.margin.left
        } else if rtl {
            (bx1 - f.size.width) - origin.x
        } else {
            bx0 - origin.x
        };
        return (x, f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_band_preserves_the_local_width_at_any_offset() {
        let floats = FloatContext::default();
        let width = 211.3;
        let origin = Point::new(32768.25, 0.);
        assert_ne!((origin.x + width) - origin.x, width);
        assert_eq!(floats.band(origin, 0., 12., width), (0., width));
    }

    #[test]
    fn tall_float_survives_thousands_of_retired_shelves_and_negative_margins() {
        use makepad_web_css::{ComputedStyle, LengthOrAuto};
        use makepad_web_types::{FixedTextMeasurer, Size};
        let mut style = ComputedStyle::default();
        style.box_style.float = Float::Left;
        style.box_style.width = LengthOrAuto::px(10.);
        style.box_style.height = LengthOrAuto::px(3000.);
        let mut m = FixedTextMeasurer;
        let mut ctx = Ctx { measurer: &mut m, viewport: Size::new(100., 500.), clamp: Default::default(),
            orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
        let mut floats = FloatContext::default();
        let tall = BoxNode::new(BoxKind::Block, std::sync::Arc::new(style.clone()), None, 1, false);
        place_inline_float(&mut ctx, &tall, &mut floats, Point::ZERO, 100., None, 0., 0., 0.);
        style.box_style.width = LengthOrAuto::px(90.);
        style.box_style.height = LengthOrAuto::px(1.);
        let small = BoxNode::new(BoxKind::Block, std::sync::Arc::new(style), None, 2, false);
        for row in 0..2600 {
            let f = place_inline_float(&mut ctx, &small, &mut floats, Point::ZERO, 100., None, 0., 0., 0.);
            assert_eq!(f.pos, Point::new(10., row as f32));
        }
        assert_eq!(floats.active.len(), 2);
        assert_eq!(floats.clear_y(Clear::Both), 3000.);
        assert_eq!(floats.band(Point::ZERO, 15., 1., 100.), (100., 0.));
        assert_eq!(floats.band(Point::ZERO, 2600., 1., 100.), (10., 90.));
    }

    #[test]
    fn a_wide_line_fits_partway_down_a_shaped_float() {
        use makepad_web_css::{ComputedStyle, PropId};
        for css in ["circle(50px at 0px 0px)", "polygon(0px 0px, 60px 0px, 0px 80px)",
            "inset(0px 50px 50px 0px round 0px 0px 50px 0px)"] {
            let mut style = ComputedStyle::default();
            style.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::ShapeOutside, Some(css.into()));
            let mut f = Frag::bare(None, 0, std::sync::Arc::new(style));
            f.size = makepad_web_types::Size::new(100., 100.);
            let mut floats = FloatContext::default();
            floats.add(Float::Left, Rect::new(0., 10., 100., 100.));
            floats.shapes.push((0, FloatShape::of(&f, Float::Left, 200.).unwrap()));
            let mut y = 10.;
            let (left, room) = floats.fit(Point::ZERO, &mut y, 15., 200., 170.);
            assert!((y - 50.).abs() <= EPS, "{css}: {y}");
            assert!(room >= 170. && (left - 30.).abs() <= EPS, "{css}: {left} / {room}");
        }
    }

    #[test]
    fn basic_shapes_use_the_extreme_edge_across_each_line() {
        use makepad_web_css::{ComputedStyle, PropId};
        let shelf = Rect::new(0., 10., 100., 100.);
        let shape = |css: &str, side, margin: &str| {
            let mut style = ComputedStyle::default();
            let ext = style.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::ShapeOutside, Some(css.into()));
            ext.set_extra(PropId::ShapeMargin, Some(margin.into()));
            let mut f = Frag::bare(None, 0, std::sync::Arc::new(style));
            f.size = makepad_web_types::Size::new(100., 100.);
            f.border = makepad_web_types::EdgeSizes::all(10.);
            FloatShape::of(&f, side, 200.).unwrap()
        };
        let circle = shape("circle(50%)", Float::Left, "0px");
        assert!((circle.exclusion(shelf, 10., 30.).unwrap() - 10.).abs() < 0.001);
        assert_eq!(shape("circle(10px at 120px 50px)", Float::Left, "0px").exclusion(shelf, 50., 70.), None);
        let ellipse = "ellipse(25% closest-side at 30px 50%) padding-box";
        assert_eq!(shape(ellipse, Float::Left, "0px").exclusion(shelf, 50., 70.), Some(40.));
        assert_eq!(shape(ellipse, Float::Right, "5%").exclusion(shelf, 50., 70.), Some(10.));
        let steps = "polygon(0px 20%, 80% 20%, 80% 40%, 30% 40%, 30% 100%, 0px 100%)";
        let polygon = shape(steps, Float::Left, "0px");
        assert_eq!(polygon.exclusion(shelf, 10., 30.), None);
        assert_eq!(polygon.exclusion(shelf, 30., 50.), Some(20.));
        assert_eq!(polygon.exclusion(shelf, 50., 70.), Some(70.));
        for path in [r#"path("M0 20 H80 V40 H30 V100 H0 Z")"#,
            "shape(from 0px 20%, hline to 80%, vline to 40%, hline to 30%, vline to 100%, hline to 0px, close)"] {
            let other = shape(path, Float::Left, "0px");
            assert_eq!(other.exclusion(shelf, 30., 50.), Some(20.));
            assert_eq!(other.exclusion(shelf, 50., 70.), Some(70.));
        }
        let rounded = shape(steps, Float::Left, "10px");
        assert_eq!(rounded.exclusion(shelf, 56., 76.), Some(12.));
    }

    #[test]
    fn gradient_and_vertical_exclusions_use_physical_image_axes() {
        use makepad_web_css::{ComputedStyle, PropId};
        let shape = |css: &str, mode| {
            let mut style = ComputedStyle::default();
            let ext = style.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::ShapeOutside, Some(css.into()));
            ext.set_extra(PropId::ShapeImageThreshold, Some("0.25".into()));
            let mut f = Frag::bare(None, 0, std::sync::Arc::new(style));
            f.size = makepad_web_types::Size::new(120., 80.);
            FloatShape::resolve(&f, Float::Left, 200., mode).unwrap()
        };
        let fade = shape("linear-gradient(to right, black, transparent)", WritingMode::HorizontalTb);
        assert!((fade.exclusion(Rect::new(0., 0., 120., 80.), 10., 20.).unwrap() - 30.).abs() < 0.001);
        let horizontal = Rect::new(0., 0., 120., 80.);
        let stripes = shape("repeating-linear-gradient(transparent 0px, transparent 20px, black 20px, black 40px)", WritingMode::HorizontalTb);
        assert_eq!(stripes.exclusion(horizontal, 0., 20.), None);
        assert_eq!(stripes.exclusion(horizontal, 20., 40.), Some(0.));
        assert_eq!(stripes.exclusion(horizontal, 40., 60.), None);
        assert_eq!(stripes.exclusion(horizontal, 60., 80.), Some(0.));
        let reverse = shape("repeating-linear-gradient(to right, black 0px, black 15px, transparent 15px, transparent 30px)", WritingMode::HorizontalTb);
        assert_eq!(reverse.exclusion(horizontal, 0., 20.), Some(15.));
        let shelf = Rect::new(0., 0., 80., 120.);
        for css in ["inset(0px 50% 25% 0px)", "polygon(0px 0px, 50% 0px, 50% 75%, 0px 75%)"] {
            let rl = shape(css, WritingMode::VerticalRl);
            let lr = shape(css, WritingMode::VerticalLr);
            assert_eq!(rl.exclusion(shelf, 0., 40.), None);
            assert_eq!(rl.exclusion(shelf, 80., 120.), Some(20.));
            assert_eq!(lr.exclusion(shelf, 0., 40.), Some(20.));
            assert_eq!(lr.exclusion(shelf, 80., 120.), None);
        }
    }

    #[test]
    fn inset_and_margin_mix_percentages_with_zoomed_lengths() {
        use makepad_web_css::{ComputedStyle, PropId};
        for (zoom, inset, margin) in [(1., "inset(20% 60px round 40px)", "calc(5% + 6px)"),
            (2., "inset(20% 30px round 20px)", "calc(5% + 3px)")] {
            let mut style = ComputedStyle::default();
            let ext = style.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::ShapeOutside, Some(inset.into()));
            ext.set_extra(PropId::ShapeMargin, Some(margin.into()));
            style.zoom_for_layout(zoom);
            let mut f = Frag::bare(None, 0, std::sync::Arc::new(style));
            f.size = makepad_web_types::Size::new(200., 200.);
            let shape = FloatShape::of(&f, Float::Left, 200.).unwrap();
            let FloatContour::Box { side, corners } = shape.contour else { panic!("expected inset") };
            assert_eq!((shape.top, side), (24., 44.));
            assert_eq!(corners[0].radii, [40., 40.]);
        }
    }

    #[test]
    fn line_exclusions_follow_the_selected_box_and_its_facing_corners() {
        use makepad_web_css::{ComputedStyle, LengthPercentage, PropId};
        use makepad_web_types::{EdgeSizes, Size};
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        bs.paint_mut().border_radius = std::array::from_fn(|_| LengthPercentage::Px(40.0));
        let ext = bs.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::ShapeOutside, Some("padding-box".into()));
        ext.set_extra(PropId::CornerTopRightShape, Some("superellipse(0)".into()));
        ext.set_extra(PropId::CornerBottomRightShape, Some("superellipse(-infinity)".into()));
        let mut f = Frag::bare(None, 0, std::sync::Arc::new(style));
        f.size = Size::new(100., 100.);
        f.margin = EdgeSizes::all(10.);
        f.border = EdgeSizes::all(5.);
        let mut floats = FloatContext::default();
        floats.add(Float::Left, Rect::new(0., 0., 120., 120.));
        floats.shapes.push((0, FloatShape::of(&f, Float::Left, 200.).unwrap()));
        let edge = |y, h| floats.band_for_line(Point::ZERO, y, h, 200., 1).0;
        assert_eq!(edge(0., 15.), 0.);
        assert!((edge(15., 20.) - (95. - 5. * std::f32::consts::SQRT_2)).abs() < 0.001);
        assert_eq!(edge(50., 20.), 105.);
        assert_eq!(edge(85., 20.), 65.);
        assert_eq!(floats.band(Point::ZERO, 0., 15., 200.), (120., 80.));
        assert_eq!(floats.clear_y(Clear::Both), 120.);
        let round = FloatCorner { radii: [50., 50.], inset: [0.; 2], s: 1. };
        assert!((round.cut(20.) - 10.).abs() < 0.001);
        assert!((FloatCorner { s: -1., ..round }.cut(30.) - 40.).abs() < 0.001);
        assert!(FloatCorner { s: 2., ..round }.cut(20.) < round.cut(20.));
        assert_eq!(FloatCorner { s: f32::INFINITY, ..round }.cut(1.), 0.);
    }

    #[test]
    fn fit_steps_past_a_shelf_whose_bottom_does_not_round_trip() {
        // A full-width float that ends at 0.23 in a context whose content box starts at 0.1.
        // In f32, (0.23 - 0.1) + 0.1 is just above 0.23's bottom edge: a walk that converts
        // to local coordinates and back never leaves the shelf (CSS2 units-005 hung on this).
        let origin = Point::new(0.0, 0.1);
        let bottom = 0.23f32;
        assert!((bottom - origin.y) + origin.y < bottom, "the case needs a bottom that does not round-trip");
        let mut floats = FloatContext::default();
        floats.add(Float::Left, Rect::new(0.0, 0.0, 100.0, bottom));
        let mut y = 0.0;
        assert_eq!(floats.fit(origin, &mut y, 10.0, 100.0, 50.0), (0.0, 100.0), "the band below the float is free");
        assert_eq!(y, bottom - origin.y, "the line starts at the float's bottom edge");
        let mut y = 0.0;
        assert_eq!(floats.fit(origin, &mut y, 10.0, 100.0, 0.0), (100.0, 0.0), "what needs no room stays beside the float");
        assert_eq!(y, 0.0);
    }
}
