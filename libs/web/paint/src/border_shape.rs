#![forbid(unsafe_code)]
//! CSS Borders 4 `border-shape`: a box whose border, background, shadows, outline and
//! overflow clip follow one or two basic shapes instead of its corners.
//!
//! One shape is stroked, solid, with the width and colour of the relevant border side; two
//! shapes fill the area between them. An edge that is a rounded rectangle is painted with the
//! rasterizers' own borders, shadows and clips; any other is a set of flattened contours
//! behind a shape clip. Cost per box and paint: linear in the vertices of its shapes (a
//! curve has at most [`STEPS`] per turn).

use crate::background::{paint_background, union_rect, BgContext};
use crate::background_clip::has_special_bg_clip;
use crate::clip_path_fn::{css_clip, path_contours};
use crate::corner_shape::{blurred, bounds_of, grow, moved, rect_points};
use crate::effects::{clip_item, shape_contains};
use makepad_web_css::{BorderShapeLayer, ClipPath, ComputedStyle, LogicalEdge};
use makepad_web_types::{BorderData, BorderRadii, BorderStyle, BoxShadowData, ClipShape, Color, DisplayItem, EdgeSizes, Point, Rect};

/// Segments of a full circle or ellipse.
const STEPS: usize = 180;
/// A join longer than this many half widths is bevelled; only near reversals are.
const MITER_LIMIT: f32 = 1000.0;

/// The closed contours of one edge.
pub(crate) type Contours = Vec<Vec<Point>>;

/// One edge of a shaped box.
#[derive(Clone)]
enum Edge {
    /// A rectangle with circular corners.
    Round { rect: Rect, radii: BorderRadii },
    Oval { center: Point, rx: f32, ry: f32 },
    Path(Contours),
}

impl Edge {
    /// The edge `d` further out (in when negative): corners and ellipses grow their radii,
    /// sharp corners stay sharp.
    fn offset(&self, d: f32) -> Edge {
        match self {
            Edge::Round { rect, radii } => {
                let grown = grow(*rect, d);
                if grown.width <= 0.0 || grown.height <= 0.0 {
                    return Edge::Path(Vec::new());
                }
                let corner = |r: f32| if r > 0.0 { (r + d).max(0.0) } else { 0.0 };
                Edge::Round { rect: grown, radii: BorderRadii { tl: corner(radii.tl), tr: corner(radii.tr), br: corner(radii.br), bl: corner(radii.bl) } }
            }
            Edge::Oval { center, rx, ry } if rx + d > 0.0 && ry + d > 0.0 => Edge::Oval { center: *center, rx: rx + d, ry: ry + d },
            Edge::Oval { .. } => Edge::Path(Vec::new()),
            Edge::Path(contours) => Edge::Path(offset_all(contours, d)),
        }
    }

    fn contours(&self) -> Contours {
        match self {
            Edge::Round { rect, radii } => vec![deduped(rounded_rect(*rect, *radii))],
            Edge::Oval { center, rx, ry } => vec![deduped(ellipse(*center, *rx, *ry, 0.0, std::f32::consts::TAU, STEPS).collect())],
            Edge::Path(contours) => contours.clone(),
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Edge::Path(c) if c.is_empty())
    }

    fn clip(&self) -> DisplayItem {
        match self {
            Edge::Round { rect, radii } => DisplayItem::PushClip { rect: *rect, radii: *radii },
            _ => clip(&self.contours()),
        }
    }

    /// A line of `width` centred on the edge.
    fn stroke(&self, width: f32, color: Color, style: BorderStyle, out: &mut Vec<DisplayItem>) {
        if width <= 0.0 || color.a == 0 || matches!(style, BorderStyle::None | BorderStyle::Hidden) {
            return;
        }
        match self {
            // The rasterizers' `double` rounds only as solid bands.
            Edge::Round { .. } if style != BorderStyle::Double => {
                if let Edge::Round { rect, radii } = self.offset(width / 2.0) {
                    out.push(DisplayItem::from(BorderData { rect, widths: EdgeSizes::all(width), colors: [color; 4], styles: [style; 4], radii }));
                }
            }
            _ => stroke(&self.contours(), width, color, style, out),
        }
    }
}

fn contains(edge: &Edge, p: Point) -> bool {
    match edge {
        Edge::Round { rect, radii } => rect.contains(p) && crate::rounded_rect_sdf(p, *rect, *radii) <= 0.0,
        _ => shape_contains(&ClipShape::Polygon { points: joined(&edge.contours()), even_odd: false }, p),
    }
}

pub(crate) struct Shaped {
    outer: Edge,
    /// The inner shape of a two-shape value.
    inner: Option<Edge>,
    /// The stroke of a one-shape value; 0 without a drawn side.
    stroke: f32,
    color: Color,
}

impl Shaped {
    /// The shape of the box with border box `rect`, `None` without a `border-shape`.
    pub(crate) fn of(style: &ComputedStyle, rect: Rect, content: Rect) -> Option<Self> {
        let shape = style.box_style.border_shape()?;
        let outer = edge(style, &shape.outer, rect, content)?;
        let inner = match &shape.inner {
            Some(layer) => Some(edge(style, layer, rect, content)?),
            None => None,
        };
        let (stroke, color) = relevant_side(style, inner.is_some());
        Some(Self { outer, inner, stroke, color })
    }

    /// The outer limit of what the border paints.
    fn outer_edge(&self) -> Edge {
        match self.inner {
            Some(_) => self.outer.clone(),
            None => self.outer.offset(self.stroke / 2.0),
        }
    }

    /// The inner limit of the border: what overflow and inset shadows are clipped to.
    fn inner_edge(&self) -> Edge {
        match &self.inner {
            Some(inner) => inner.clone(),
            None => self.outer.offset(-self.stroke / 2.0),
        }
    }

    /// Shadows, background and border.
    pub(crate) fn decor(&self, style: &ComputedStyle, rect: Rect, content: Rect, skip_background: bool,
        ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
        self.outer_shadows(style, rect, out);
        let paint = &style.box_style.paint;
        if !skip_background && has_special_bg_clip(&style.box_style) {
            // `border-area` and `text` mask the background with shapes of their own,
            // and `border-area` reaches wherever the stroke does.
            paint_background(style, rect, content, ctx, out);
        } else if !skip_background && (paint.background_color.a > 0 || !paint.background_images.is_empty()) {
            // The background takes its shape from the clip, so it is painted square.
            let mut square = style.clone();
            square.box_style.paint_mut().border_radius = Default::default();
            if let Some(ext) = square.box_style.ext.as_mut() {
                ext.border_radius_v = None;
            }
            out.push(self.inner.as_ref().unwrap_or(&self.outer).clip());
            paint_background(&square, rect, content, ctx, out);
            out.push(DisplayItem::PopClip);
        }
        self.inset_shadows(style, out);
        self.border(self.color, out);
    }

    /// The area between two shapes, or the stroke of one.
    pub(crate) fn border(&self, color: Color, out: &mut Vec<DisplayItem>) {
        match &self.inner {
            Some(inner) if color.a > 0 => {
                let mut ring = self.outer.contours();
                ring.extend(inner.contours());
                fill(&ring, true, color, out);
            }
            Some(_) => {}
            None => self.outer.stroke(self.stroke, color, BorderStyle::Solid, out),
        }
    }

    /// Holds everything [`Self::border`] paints.
    pub(crate) fn border_bounds(&self) -> Rect {
        bounds_of(&joined(&self.outer_edge().contours()))
    }

    fn outer_shadows(&self, style: &ComputedStyle, rect: Rect, out: &mut Vec<DisplayItem>) {
        let shadows = &style.box_style.paint.box_shadow;
        if shadows.iter().all(|s| s.inset) {
            return;
        }
        let edge = self.outer_edge();
        for s in shadows.iter().rev().filter(|s| !s.inset && s.color.a > 0) {
            if let Edge::Round { rect, radii } = edge {
                out.push(DisplayItem::from(BoxShadowData {
                    rect, offset: Point::new(s.offset_x, s.offset_y), blur: s.blur, spread: s.spread, color: s.color, radii, inset: false,
                }));
                continue;
            }
            let shape: Contours = edge.offset(s.spread).contours().into_iter().map(|c| moved(c, s.offset_x, s.offset_y)).collect();
            if shape.is_empty() {
                continue;
            }
            let points = joined(&shape);
            let bounds = grow(bounds_of(&points), s.blur);
            let under = edge.contours();
            let around = grow(union_rect(union_rect(bounds, rect), bounds_of(&joined(&under))), 1.0);
            let mut outside = vec![rect_points(around)];
            outside.extend(under);
            out.push(polygon(joined(&outside), true));
            blurred(points, false, bounds, s.blur, s.color, out);
            out.push(DisplayItem::PopClip);
        }
    }

    fn inset_shadows(&self, style: &ComputedStyle, out: &mut Vec<DisplayItem>) {
        let shadows = &style.box_style.paint.box_shadow;
        if !shadows.iter().any(|s| s.inset) {
            return;
        }
        let edge = self.inner_edge();
        if edge.is_empty() {
            return;
        }
        for s in shadows.iter().rev().filter(|s| s.inset && s.color.a > 0) {
            if let Edge::Round { rect, radii } = edge {
                out.push(DisplayItem::from(BoxShadowData {
                    rect, offset: Point::new(s.offset_x, s.offset_y), blur: s.blur, spread: s.spread, color: s.color, radii, inset: true,
                }));
                continue;
            }
            let hole = edge.offset(-s.spread).contours().into_iter().map(|c| moved(c, s.offset_x, s.offset_y));
            let reach = s.blur + s.offset_x.abs().max(s.offset_y.abs()) + s.spread.abs() + 1.0;
            let bounds = grow(bounds_of(&joined(&edge.contours())), reach);
            let mut ring = vec![rect_points(bounds)];
            ring.extend(hole);
            out.push(edge.clip());
            blurred(joined(&ring), true, bounds, s.blur, s.color, out);
            out.push(DisplayItem::PopClip);
        }
    }

    /// The outline, outside the outer limit of the border by `outline-offset`.
    pub(crate) fn outline(&self, style: &ComputedStyle, out: &mut Vec<DisplayItem>) {
        let paint = &style.box_style.paint;
        let (width, color) = (paint.outline_width, paint.outline_color);
        let edge = self.outer_edge();
        // Bands filled between two offsets of the edge, as fractions of the width from inside.
        let (light, dark) = (shade(color, 0.33), shade(color, -0.33));
        let bands: &[(f32, f32, Color)] = match style.box_style.outline_relief() {
            Some("groove") => &[(0.0, 0.5, light), (0.5, 1.0, dark)],
            Some("ridge") => &[(0.0, 0.5, dark), (0.5, 1.0, light)],
            Some("inset") => &[(0.0, 1.0, dark)],
            Some("outset") => &[(0.0, 1.0, light)],
            // Between two ellipses, as an elliptical `border-radius` draws it.
            _ if matches!(edge, Edge::Oval { .. }) && paint.outline_style == BorderStyle::Solid => &[(0.0, 1.0, color)],
            _ if matches!(edge, Edge::Oval { .. }) && paint.outline_style == BorderStyle::Double => {
                &[(0.0, 1.0 / 3.0, color), (2.0 / 3.0, 1.0, color)]
            }
            _ => return edge.offset(paint.outline_offset + width / 2.0).stroke(width, color, paint.outline_style, out),
        };
        if color.a == 0 || width <= 0.0 {
            return;
        }
        for &(from, to, color) in bands {
            // A rounded rectangle's band is the rasterizers' border, as `solid` draws it.
            if let Edge::Round { .. } = edge {
                edge.offset(paint.outline_offset + width * (from + to) / 2.0).stroke(width * (to - from), color, BorderStyle::Solid, out);
                continue;
            }
            let mut ring = edge.offset(paint.outline_offset + width * to).contours();
            ring.extend(edge.offset(paint.outline_offset + width * from).contours());
            fill(&ring, true, color, out);
        }
    }

    pub(crate) fn clip_inner(&self) -> DisplayItem {
        self.inner_edge().clip()
    }

    /// Whether `p` is inside the outer edge of the border.
    pub(crate) fn contains(&self, p: Point) -> bool {
        contains(&self.outer_edge(), p)
    }

    pub(crate) fn inner_contains(&self, p: Point) -> bool {
        contains(&self.inner_edge(), p)
    }
}

/// `color` with its brightest channel raised or lowered by `by` (of one), hue kept: the two
/// tones of the 3D line styles.
fn shade(color: Color, by: f32) -> Color {
    let value = f32::from(color.r.max(color.g).max(color.b)) / 255.0;
    if value == 0.0 {
        let gray = (by.max(0.0) * 255.0).round() as u8;
        return Color { r: gray, g: gray, b: gray, ..color };
    }
    let scale = (value + by).clamp(0.0, 1.0) / value;
    let to = |c: u8| (f32::from(c) * scale).round() as u8;
    Color { r: to(color.r), g: to(color.g), b: to(color.b), ..color }
}

/// The first logical side whose style is not `none` determines the stroke.
/// A hidden or zero-width side still selects a zero-width stroke.
fn relevant_side(style: &ComputedStyle, filled: bool) -> (f32, Color) {
    let space = style.inherited.writing_space();
    let w = style.box_style.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    let paint = &style.box_style.paint;
    let order = [LogicalEdge::BlockStart, LogicalEdge::InlineStart, LogicalEdge::BlockEnd, LogicalEdge::InlineEnd]
        .map(|edge| space.physical_side(edge));
    match order.into_iter().find(|&i| paint.border_style[i] != BorderStyle::None) {
        Some(i) => (widths[i], paint.border_color[i]),
        None => (0.0, if filled { paint.border_color[order[0]] } else { Color::TRANSPARENT }),
    }
}

#[test]
fn shaped_stroke_changes_sides_only_when_the_style_becomes_none() {
    let mut style = ComputedStyle::default();
    style.box_style.border_width.top = 0.;
    style.box_style.border_width.left = 12.;
    style.box_style.paint_mut().border_style[3] = BorderStyle::Solid;
    for (top, width) in [(BorderStyle::Hidden, 0.), (BorderStyle::Solid, 0.), (BorderStyle::None, 12.)] {
        style.box_style.paint_mut().border_style[0] = top;
        assert_eq!(relevant_side(&style, false).0, width);
    }
}

/// The edge of one shape, resolved against its geometry box.
fn edge(style: &ComputedStyle, layer: &BorderShapeLayer, rect: Rect, content: Rect) -> Option<Edge> {
    let w = style.box_style.border_width;
    let inset = |[t, r, b, l]: [f32; 4]| Rect::new(rect.x + l, rect.y + t, (rect.width - l - r).max(0.0), (rect.height - t - b).max(0.0));
    let border = [w.top, w.right, w.bottom, w.left];
    let area = match layer.reference {
        "half-border-box" => inset(border.map(|v| v * 0.5)),
        "padding-box" => inset(border),
        "content-box" | "fill-box" => content,
        "margin-box" => {
            let m = &style.box_style.margin;
            inset([&m.top, &m.right, &m.bottom, &m.left].map(|v| -v.resolve(rect.width).unwrap_or(0.0)))
        }
        _ => rect,
    };
    let path = |contours: Contours| Edge::Path(contours.into_iter().map(deduped).filter(|c| c.len() >= 3).collect());
    let shaped = |shape: &ClipShape| match shape {
        ClipShape::Ellipse { center, radii } => Edge::Oval { center: *center, rx: radii.width, ry: radii.height },
        ClipShape::Polygon { points, .. } => path(vec![points.clone()]),
    };
    if layer.css.starts_with("path(") || layer.css.starts_with("shape(") {
        return Some(path(path_contours(&layer.css, area)?));
    }
    // Corner-keyword radii and rounded polygons are only in the text.
    if matches!(layer.path, ClipPath::None) || layer.css.starts_with("polygon(") {
        if let Some(shape) = css_clip(&layer.css, area) {
            return Some(shaped(&shape));
        }
    }
    Some(match clip_item(&layer.path, area)? {
        DisplayItem::PushClip { rect, radii } => Edge::Round { rect, radii },
        DisplayItem::PushClipShape(shape) => shaped(&shape),
        _ => return None,
    })
}

fn ellipse(center: Point, rx: f32, ry: f32, from: f32, to: f32, steps: usize) -> impl Iterator<Item = Point> {
    (0..=steps).map(move |i| {
        let a = from + (to - from) * i as f32 / steps as f32;
        Point::new(center.x + rx * a.cos(), center.y + ry * a.sin())
    })
}

/// `rect` with circular corners, clockwise from the end of the top-left corner.
fn rounded_rect(r: Rect, radii: BorderRadii) -> Vec<Point> {
    use std::f32::consts::FRAC_PI_2;
    let corners = [
        (radii.tr, r.right(), r.y, -1.0, 1.0, 3.0),
        (radii.br, r.right(), r.bottom(), -1.0, -1.0, 0.0),
        (radii.bl, r.x, r.bottom(), 1.0, -1.0, 1.0),
        (radii.tl, r.x, r.y, 1.0, 1.0, 2.0),
    ];
    let mut out = Vec::new();
    for (radius, x, y, dx, dy, quarter) in corners {
        if radius <= 0.0 {
            out.push(Point::new(x, y));
        } else {
            let center = Point::new(x + dx * radius, y + dy * radius);
            out.extend(ellipse(center, radius, radius, quarter * FRAC_PI_2, (quarter + 1.0) * FRAC_PI_2, STEPS / 4));
        }
    }
    out
}

/// `points` without repeated neighbours, the closing one included.
fn deduped(mut points: Vec<Point>) -> Vec<Point> {
    let same = |a: &Point, b: &Point| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3;
    points.dedup_by(|a, b| same(a, b));
    while points.len() > 1 && same(&points[0], &points[points.len() - 1]) {
        points.pop();
    }
    points
}

/// Twice the signed area: positive for a clockwise contour on screen.
fn area(points: &[Point]) -> f32 {
    (0..points.len()).map(|i| {
        let (a, b) = (points[i], points[(i + 1) % points.len()]);
        a.x * b.y - b.x * a.y
    }).sum()
}

/// The unit normal right of the walking direction `a` to `b` on screen.
fn normal(a: Point, b: Point) -> (f32, f32) {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len = dx.hypot(dy).max(1e-6);
    (dy / len, -dx / len)
}

/// The point or points `d` from `p` where edges with normals `a` and `b` meet.
fn join_at(p: Point, a: (f32, f32), b: (f32, f32), d: f32, out: &mut Vec<Point>) {
    let cos = a.0 * b.0 + a.1 * b.1;
    // A miter is `sqrt(2 / (1 + cos))` half widths long.
    if 1.0 + cos < 2.0 / (MITER_LIMIT * MITER_LIMIT) {
        out.push(Point::new(p.x + a.0 * d, p.y + a.1 * d));
        out.push(Point::new(p.x + b.0 * d, p.y + b.1 * d));
    } else {
        let scale = d / (1.0 + cos);
        out.push(Point::new(p.x + (a.0 + b.0) * scale, p.y + (a.1 + b.1) * scale));
    }
}

/// A closed contour grown by `d` (shrunk when negative); empty when nothing is left of it.
fn offset(points: &[Point], d: f32) -> Vec<Point> {
    if d == 0.0 {
        return points.to_vec();
    }
    let bounds = bounds_of(points);
    if d < 0.0 && -d * 2.0 >= bounds.width.min(bounds.height) {
        return Vec::new();
    }
    let outward = if area(points) >= 0.0 { d } else { -d };
    let n = points.len();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let (prev, p, next) = (points[(i + n - 1) % n], points[i], points[(i + 1) % n]);
        join_at(p, normal(prev, p), normal(p, next), outward, &mut out);
    }
    out
}

fn offset_all(contours: &[Vec<Point>], d: f32) -> Contours {
    contours.iter().map(|c| offset(c, d)).filter(|c| !c.is_empty()).collect()
}

/// Several contours as one polygon: bridges lead to each and back, adding no winding.
fn joined(contours: &[Vec<Point>]) -> Vec<Point> {
    let mut out = Vec::new();
    let mut starts = Vec::new();
    for c in contours {
        let Some(&first) = c.first() else { continue };
        starts.push(first);
        out.extend_from_slice(c);
        out.push(first);
    }
    out.extend(starts.into_iter().rev().skip(1));
    out
}

fn polygon(points: Vec<Point>, even_odd: bool) -> DisplayItem {
    DisplayItem::push_clip_shape(ClipShape::Polygon { points, even_odd })
}

fn clip(contours: &[Vec<Point>]) -> DisplayItem {
    polygon(joined(contours), false)
}

fn fill(contours: &[Vec<Point>], even_odd: bool, color: Color, out: &mut Vec<DisplayItem>) {
    let points = joined(contours);
    if points.len() < 3 {
        return;
    }
    let bounds = bounds_of(&points);
    out.push(polygon(points, even_odd));
    out.push(DisplayItem::FillRect { rect: bounds, color, radii: BorderRadii::ZERO });
    out.push(DisplayItem::PopClip);
}

/// A line of `width` centred on closed `contours`. `double` is two thin lines; dashes and
/// dots keep the rasterizers' periods of six and two widths.
fn stroke(contours: &[Vec<Point>], width: f32, color: Color, style: BorderStyle, out: &mut Vec<DisplayItem>) {
    let mut pieces = Vec::new();
    for contour in contours {
        match style {
            BorderStyle::Double => {
                for side in [-1.0, 1.0] {
                    band(&offset(contour, side * width / 3.0), width / 3.0, &mut pieces);
                }
            }
            BorderStyle::Dashed => dashes(contour, width, 3.0 * width, 6.0 * width, false, &mut pieces),
            BorderStyle::Dotted => dashes(contour, width, width, 2.0 * width, true, &mut pieces),
            _ => band(contour, width, &mut pieces),
        }
    }
    fill(&pieces, false, color, out);
}

/// The stroke of a closed contour as the union of a quad per edge and a wedge per join, all
/// of one orientation, so crossing and doubling back add up under the nonzero rule.
fn band(contour: &[Point], width: f32, out: &mut Contours) {
    let n = contour.len();
    let half = width / 2.0;
    let mut add = |mut piece: Vec<Point>| {
        if area(&piece) < 0.0 {
            piece.reverse();
        }
        out.push(piece);
    };
    let at = |p: Point, (x, y): (f32, f32), d: f32| Point::new(p.x + x * d, p.y + y * d);
    for i in 0..n {
        let (prev, p, next) = (contour[(i + n - 1) % n], contour[i], contour[(i + 1) % n]);
        let (a, b) = (normal(prev, p), normal(p, next));
        add(vec![at(p, b, half), at(next, b, half), at(next, b, -half), at(p, b, -half)]);
        // The join fills the gap on the outside of the turn.
        let turn = (p.x - prev.x) * (next.y - p.y) - (p.y - prev.y) * (next.x - p.x);
        if turn.abs() > 1e-6 {
            let d = if turn > 0.0 { half } else { -half };
            let mut wedge = vec![p, at(p, a, d)];
            join_at(p, a, b, d, &mut wedge);
            wedge.push(at(p, b, d));
            add(wedge);
        }
    }
}

/// The dashes (or round dots) along a closed contour, as polygons of one orientation. The
/// period stretches so a whole number of them goes round.
fn dashes(contour: &[Point], width: f32, on: f32, period: f32, dots: bool, out: &mut Contours) {
    let mut line = contour.to_vec();
    let Some(&first) = contour.first() else { return };
    line.push(first);
    let lengths: Vec<f32> = line.windows(2).map(|s| (s[1].x - s[0].x).hypot(s[1].y - s[0].y)).collect();
    let total: f32 = lengths.iter().sum();
    let count = (total / period).round().max(1.0);
    let (period, on) = (total / count, on * total / count / period);
    let at = |s: f32| {
        let mut left = s;
        for (i, &len) in lengths.iter().enumerate() {
            if left <= len && len > 0.0 {
                let t = left / len;
                return (i, Point::new(line[i].x + (line[i + 1].x - line[i].x) * t, line[i].y + (line[i + 1].y - line[i].y) * t));
            }
            left -= len;
        }
        (lengths.len() - 1, first)
    };
    for k in 0..count as usize {
        let start = k as f32 * period;
        if dots {
            let (_, center) = at(start + on / 2.0);
            out.push(ellipse(center, width / 2.0, width / 2.0, 0.0, std::f32::consts::TAU, 16).collect());
            continue;
        }
        let ((i, a), (j, b)) = (at(start), at(start + on));
        let mut run = vec![a];
        run.extend_from_slice(&line[i + 1..=j.max(i)]);
        run.push(b);
        out.push(ribbon(&deduped(run), width));
    }
}

/// The polygon `width` wide along an open line.
fn ribbon(line: &[Point], width: f32) -> Vec<Point> {
    let side = |half: f32| {
        let mut out = Vec::new();
        let last = line.len() - 1;
        for i in 0..=last {
            let before = (i > 0).then(|| normal(line[i - 1], line[i]));
            let after = (i < last).then(|| normal(line[i], line[i + 1]));
            let (Some(a), Some(b)) = (before.or(after), after.or(before)) else { continue };
            join_at(line[i], a, b, half, &mut out);
        }
        out
    };
    if line.len() < 2 {
        return Vec::new();
    }
    let mut out = side(width / 2.0);
    out.extend(side(-width / 2.0).into_iter().rev());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_3d_tones_keep_the_hue() {
        let green = Color { r: 0, g: 128, b: 0, a: 255 };
        assert_eq!((shade(green, 0.33).g, shade(green, -0.33).g), (212, 44));
    }

    #[test]
    fn a_stroke_covers_crossing_edges_and_offsets_keep_their_kind() {
        let at = |x, y| Point::new(x, y);
        let mut pieces = Vec::new();
        // A bow tie: its diagonals cross in the middle.
        band(&[at(0.0, 0.0), at(60.0, 100.0), at(60.0, 0.0), at(0.0, 100.0)], 20.0, &mut pieces);
        let stroke = ClipShape::Polygon { points: joined(&pieces), even_odd: false };
        for p in [at(30.0, 50.0), at(-8.0, 50.0), at(-8.0, -8.0)] {
            assert!(shape_contains(&stroke, p), "{p:?}");
        }
        assert!(!shape_contains(&stroke, at(15.0, 50.0)));
        let round = Edge::Round { rect: Rect::new(0.0, 0.0, 100.0, 100.0), radii: BorderRadii { tl: 50.0, tr: 0.0, br: 50.0, bl: 50.0 } };
        let Edge::Round { rect, radii } = round.offset(10.0) else { panic!("a rounded rectangle stays one") };
        assert_eq!((rect, radii.tl, radii.tr), (Rect::new(-10.0, -10.0, 120.0, 120.0), 60.0, 0.0));
        assert!(round.offset(-50.0).is_empty());
    }
}
