#![forbid(unsafe_code)]
//! CSS Borders 4 §corner-shape and elliptical `border-radius`: boxes whose corners are not
//! plain circular arcs.
//!
//! Each edge of such a box (border, padding, outline, shadow) is one polygon, so both
//! rasterizers draw it through their ordinary shape clip. A corner curve is the
//! superellipse `x^k + y^k = 1` with `k = 2^|s|`, convex for `s >= 0` and mirrored into a
//! concave one for `s < 0`. Each corner is inset along its endpoint normals, then the
//! four cutouts are intersected with the target rectangle. Circular corners take the
//! rounded-rectangle fast path.

use crate::painter::visible;
use makepad_web_layout::PaintNode;
use makepad_web_css::{ComputedStyle, LengthPercentage};
use makepad_web_types::{BorderRadii, BorderStyle, ClipShape, Color, DisplayItem, FilterOp, Point, PushFilterData, Rect, Size};

use makepad_web_layout::shape_geometry::corner_curve;

/// Distances inward from the border box, `[top, right, bottom, left]`; negative is outward.
pub(crate) type Insets = [f32; 4];

/// A box with a corner that is elliptical, or rounded but not `round`.
#[derive(Clone, Copy)]
pub(crate) struct Shaped {
    rect: Rect,
    /// Top-left, top-right, bottom-right, bottom-left; each `[horizontal, vertical]`.
    radii: [[f32; 2]; 4],
    params: [f32; 4],
}

impl Shaped {
    pub(crate) fn of(style: &ComputedStyle, rect: Rect) -> Option<Self> {
        if style.box_style.paint.border_radius.iter().all(|r| *r == LengthPercentage::ZERO) {
            return None;
        }
        let radii = style.box_style.corner_radii(rect);
        let params = style.box_style.corner_shape_params();
        let shaped = (0..4).any(|i| radii[i][0] > 0.0 && params[i] != 1.0);
        if !shaped {
            // Dashes and dots are drawn by the rasterizers, along circular corners only.
            let paint = &style.box_style.paint;
            let broken = |s: &BorderStyle| matches!(s, BorderStyle::Dashed | BorderStyle::Dotted);
            if radii.iter().all(|c| (c[0] - c[1]).abs() < 0.01) || paint.border_style.iter().any(broken) || broken(&paint.outline_style) {
                return None;
            }
        }
        let mut shape = Self { rect, radii, params };
        if params.iter().any(|&s| s < 0.0) {
            let h = &style.box_style.paint.border_radius;
            let v = style.box_style.ext.as_deref().and_then(|e| e.border_radius_v.as_ref()).unwrap_or(h);
            shape.keep_opposite_corners_apart(std::array::from_fn(|i| [h[i].resolve(rect.width).max(0.0), v[i].resolve(rect.height).max(0.0)]));
        }
        Some(shape)
    }

    /// CSS Borders 4 §corner-shape-constrain-radii: concave corners on a diagonal could cross,
    /// so all radii shrink, unless the side sums already shrank them more, until the two
    /// corners' hulls no longer overlap.
    fn keep_opposite_corners_apart(&mut self, computed: [[f32; 2]; 4]) {
        let rounded = |i: usize| computed[i][0] > 0.0 && computed[i][1] > 0.0;
        let adjacent = (0..4).filter(|&i| rounded(i)).map(|i| self.radii[i][0] / computed[i][0]).fold(1.0f32, f32::min);
        let apart = |i: usize, j: usize, f: f32| !overlap(&self.hull(i, computed[i].map(|r| r * f)), &self.hull(j, computed[j].map(|r| r * f)));
        let factor = [(0, 2), (1, 3)].into_iter().fold(adjacent, |best, (i, j)| {
            if !rounded(i) || !rounded(j) || apart(i, j, best) {
                return best;
            }
            let (mut low, mut high) = (0.0, best);
            for _ in 0..24 {
                let mid = (low + high) / 2.0;
                if apart(i, j, mid) {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            low
        });
        self.radii = std::array::from_fn(|i| if rounded(i) { computed[i].map(|r| r * factor) } else { [0.0; 2] });
    }

    /// The convex hull of corner `i` at `radius`, from the box corner inwards.
    fn hull(&self, i: usize, [rx, ry]: [f32; 2]) -> Vec<Point> {
        let r = self.rect;
        let (x, y, dx, dy) = [(r.x, r.y, 1.0, 1.0), (r.right(), r.y, -1.0, 1.0), (r.right(), r.bottom(), -1.0, -1.0), (r.x, r.bottom(), 1.0, -1.0)][i];
        // `a` and `b` are distances from the box corner in radius units.
        let at = |a: f32, b: f32| Point::new(x + dx * a * rx, y + dy * b * ry);
        let s = self.params[i];
        if s >= 0.0 {
            return vec![at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0)];
        }
        // Twice the distance from the radius box's inner corner to the curve's midpoint,
        // where the tangent to the curve meets that box's sides.
        let reach = 2.0 * (1.0 - 0.5f32.powf(1.0 / s.abs().exp2()));
        vec![at(0.0, 0.0), at(1.0, 0.0), at(1.0, 1.0 - reach), at(1.0 - reach, 1.0), at(0.0, 1.0)]
    }

    /// The edge `insets` from the border box, clockwise from the top-left corner. Empty when
    /// nothing is left inside it.
    pub(crate) fn contour(&self, insets: Insets) -> Vec<Point> {
        let [top, right, bottom, left] = insets;
        let r = self.rect;
        let inner = Rect::new(r.x + left, r.y + top, r.width - left - right, r.height - top - bottom);
        if inner.width <= 0.0 || inner.height <= 0.0 {
            return Vec::new();
        }
        let sides = [[left, top], [right, top], [right, bottom], [left, bottom]];
        let runs = std::array::from_fn(|i| {
            let mut run = corner_cutout(self.radii[i], self.params[i], spread_adjusted(r, self.radii[i], sides[i]));
            for p in &mut run {
                p.x = if i == 0 || i == 3 { inner.x + p.x } else { inner.right() - p.x };
                p.y = if i < 2 { inner.y + p.y } else { inner.bottom() - p.y };
            }
            run
        });
        between(inner, &runs)
    }

    /// The insets of the edge whose straight sides are those of `rect`.
    pub(crate) fn insets(&self, rect: Rect) -> Insets {
        let b = self.rect;
        [rect.y - b.y, b.right() - rect.right(), b.bottom() - rect.bottom(), rect.x - b.x]
    }

    /// Offsets and shallow concave arcs use their painted contour. Elsewhere
    /// hit the superellipse directly on the border edge.
    pub(crate) fn contains(&self, rect: Rect, p: Point) -> bool {
        if !rect.contains(p) { return false; }
        if rect != self.rect || self.params.iter().any(|&s| s > -1.0 && s < 0.0) {
            let points = self.contour(self.insets(rect));
            return crate::effects::shape_contains(&ClipShape::Polygon { points, even_odd: false }, p);
        }
        let (l, t, r, b) = (p.x - rect.x, p.y - rect.y, rect.right() - p.x, rect.bottom() - p.y);
        for (i, (x, y)) in [(l, t), (r, t), (r, b), (l, b)].into_iter().enumerate() {
            let ([rx, ry], s) = (self.radii[i], self.params[i]);
            if x >= rx || y >= ry || s == f32::INFINITY { continue; }
            let (u, v) = (x / rx, y / ry);
            let k = s.abs().exp2();
            if s < 0.0 {
                if u.powf(k) + v.powf(k) < 1.0 { return false; }
            } else if (1.0 - u).powf(k) + (1.0 - v).powf(k) > 1.0 {
                return false;
            }
        }
        true
    }

    /// The clip to the edge `insets` from the border box.
    pub(crate) fn clip(&self, insets: Insets) -> DisplayItem {
        let shape = self.ellipse().filter(|_| insets == [0.0; 4])
            .unwrap_or_else(|| ClipShape::Polygon { points: self.contour(insets), even_odd: false });
        DisplayItem::push_clip_shape(shape)
    }

    /// Round corners that each take half the box make an ellipse: it clips, snaps and
    /// antialiases as `clip-path: ellipse()` does.
    fn ellipse(&self) -> Option<ClipShape> {
        let r = self.rect;
        let half = Size::new(r.width / 2.0, r.height / 2.0);
        let full = (0..4).all(|i| {
            self.params[i] == 1.0 && (self.radii[i][0] - half.width).abs() < 0.01 && (self.radii[i][1] - half.height).abs() < 0.01
        });
        full.then(|| ClipShape::Ellipse { center: Point::new(r.x + half.width, r.y + half.height), radii: half })
    }

    /// Fills between the edges `outer` and `inner` insets from the border box.
    fn ring(&self, outer: Insets, inner: Insets, color: Color, out: &mut Vec<DisplayItem>) {
        let points = self.contour(outer);
        if points.is_empty() {
            return;
        }
        let bounds = bounds_of(&points);
        out.push(DisplayItem::push_clip_shape(ClipShape::Polygon { points: with_hole(points, self.contour(inner)), even_odd: true }));
        out.push(DisplayItem::FillRect { rect: bounds, color, radii: BorderRadii::ZERO });
        out.push(DisplayItem::PopClip);
    }

    /// One border or outline: its sides lie between `edge` and `edge + widths`.
    /// `double` is two rings; every other drawn style is solid.
    pub(crate) fn border(&self, edge: Insets, widths: Insets, colors: [Color; 4], styles: [BorderStyle; 4], out: &mut Vec<DisplayItem>) {
        let drawn: [bool; 4] = std::array::from_fn(|i| widths[i] > 0.0 && !matches!(styles[i], BorderStyle::None | BorderStyle::Hidden));
        let widths: Insets = std::array::from_fn(|i| if drawn[i] { widths[i] } else { 0.0 });
        let at = |f: f32| -> Insets { std::array::from_fn(|i| edge[i] + widths[i] * f) };
        let paint = |color: Color, out: &mut Vec<DisplayItem>| {
            if styles.contains(&BorderStyle::Double) {
                self.ring(at(0.0), at(1.0 / 3.0), color, out);
                self.ring(at(2.0 / 3.0), at(1.0), color, out);
            } else {
                self.ring(at(0.0), at(1.0), color, out);
            }
        };
        let mut shown = (0..4).filter(|&i| drawn[i]).map(|i| colors[i]);
        let Some(first) = shown.next() else { return };
        if shown.all(|c| c == first) {
            if first.a > 0 {
                paint(first, out);
            }
            return;
        }
        // Sides of different colours meet on the line through their outer and inner corners.
        let r = self.rect;
        let (x0, y0, x1, y1) = (r.x + edge[3], r.y + edge[0], r.right() - edge[1], r.bottom() - edge[2]);
        let [t, rt, b, l] = widths;
        let sides = [
            (Point::new(x0, y0), Point::new(x1, y0), (l, t), (-rt, t), x1 - x0, l + rt, y1 - y0, t),
            (Point::new(x1, y0), Point::new(x1, y1), (-rt, t), (-rt, -b), y1 - y0, t + b, x1 - x0, rt),
            (Point::new(x1, y1), Point::new(x0, y1), (-rt, -b), (l, -b), x1 - x0, l + rt, y1 - y0, b),
            (Point::new(x0, y1), Point::new(x0, y0), (l, -b), (l, t), y1 - y0, t + b, x1 - x0, l),
        ];
        for (i, (a, c, da, dc, length, closing, depth, width)) in sides.into_iter().enumerate() {
            if !drawn[i] || colors[i].a == 0 {
                continue;
            }
            // To half the box, or to where the two miter lines meet.
            let reach = (depth / 2.0 / width).min(if closing > 0.0 { length / closing } else { f32::MAX });
            let inward = |p: Point, d: (f32, f32)| Point::new(p.x + d.0 * reach, p.y + d.1 * reach);
            let points = vec![a, c, inward(c, dc), inward(a, da)];
            out.push(DisplayItem::push_clip_shape(ClipShape::Polygon { points, even_odd: false }));
            paint(colors[i], out);
            out.push(DisplayItem::PopClip);
        }
    }

    /// The box grown by the spread, moved and blurred. Opaque backgrounds
    /// already cover the inside edge and need no second clip there.
    pub(crate) fn outer_shadows(&self, style: &ComputedStyle, opaque: bool, out: &mut Vec<DisplayItem>) {
        for s in style.box_style.paint.box_shadow.iter().rev().filter(|s| !s.inset) {
            if opaque && s.spread > 0.0 && s.blur == 0.0 {
                let mut bounds = grow(self.rect, s.spread);
                bounds.x += s.offset_x;
                bounds.y += s.offset_y;
                let clip = if self.ellipse().is_some() {
                    ClipShape::Ellipse {
                        center: Point::new(bounds.x + bounds.width * 0.5, bounds.y + bounds.height * 0.5),
                        radii: Size::new(bounds.width * 0.5, bounds.height * 0.5),
                    }
                } else {
                    ClipShape::Polygon { points: moved(self.contour([-s.spread; 4]), s.offset_x, s.offset_y), even_odd: false }
                };
                out.push(DisplayItem::push_clip_shape(clip));
                out.push(DisplayItem::FillRect { rect: bounds, color: s.color, radii: BorderRadii::ZERO });
                out.push(DisplayItem::PopClip);
                continue;
            }
            let shape = moved(self.contour([-s.spread; 4]), s.offset_x, s.offset_y);
            if shape.is_empty() || s.color.a == 0 {
                continue;
            }
            let bounds = grow(bounds_of(&shape), s.blur);
            let around = grow(bounds_of(&[Point::new(bounds.x, bounds.y), Point::new(bounds.right(), bounds.bottom()),
                Point::new(self.rect.x, self.rect.y), Point::new(self.rect.right(), self.rect.bottom())]), 1.0);
            out.push(DisplayItem::push_clip_shape(ClipShape::Polygon {
                points: with_hole(rect_points(around), self.contour([0.0; 4])), even_odd: true,
            }));
            blurred(shape, false, bounds, s.blur, s.color, out);
            out.push(DisplayItem::PopClip);
        }
    }

    /// Inset shadows: the padding box outside its own copy shrunk by the spread and moved.
    pub(crate) fn inset_shadows(&self, style: &ComputedStyle, out: &mut Vec<DisplayItem>) {
        let w = style.box_style.border_width;
        for s in style.box_style.paint.box_shadow.iter().rev().filter(|s| s.inset) {
            let padding = [w.top, w.right, w.bottom, w.left];
            if self.contour(padding).is_empty() || s.color.a == 0 {
                continue;
            }
            let hole = moved(self.contour(padding.map(|v| v + s.spread)), s.offset_x, s.offset_y);
            let bounds = grow(self.rect, s.blur + s.offset_x.abs().max(s.offset_y.abs()) + s.spread.abs());
            out.push(self.clip(padding));
            blurred(with_hole(rect_points(bounds), hole), true, bounds, s.blur, s.color, out);
            out.push(DisplayItem::PopClip);
        }
    }

    pub(crate) fn outline(&self, style: &ComputedStyle, out: &mut Vec<DisplayItem>) {
        if !visible(style) {
            return;
        }
        let paint = &style.box_style.paint;
        let outset = paint.outline_offset + paint.outline_width;
        self.border([-outset; 4], [paint.outline_width; 4], [paint.outline_color; 4], [paint.outline_style; 4], out);
    }
}

/// CSS Borders 4 §3.9.4. When a corner is small relative to an outset, grow it
/// more slowly. Both dimensions use the coverage of the original corner.
fn spread_adjusted(rect: Rect, radius: [f32; 2], inset: [f32; 2]) -> [f32; 2] {
    if inset[0] >= 0.0 && inset[1] >= 0.0 {
        return inset;
    }
    let coverage = if rect.width > 0.0 && rect.height > 0.0 {
        2.0 * (radius[0] / rect.width).min(radius[1] / rect.height)
    } else {
        f32::INFINITY
    };
    std::array::from_fn(|axis| {
        let d = inset[axis];
        if radius[axis] < -d && coverage < 1.0 {
            d * (1.0 - (1.0 + radius[axis] / d).powi(3) * (1.0 - coverage.powi(3)))
        } else {
            d
        }
    })
}

pub(crate) fn spread_radii(rect: Rect, radii: BorderRadii, spread: f32) -> BorderRadii {
    let grow = |r: f32| {
        if r <= 0.0 || !r.is_finite() { return 0.0; }
        (r - spread_adjusted(rect, [r; 2], [-spread; 2])[0]).max(0.0)
    };
    BorderRadii { tl: grow(radii.tl), tr: grow(radii.tr), br: grow(radii.br), bl: grow(radii.bl) }
}

/// The boundary of a corner cutout in coordinates measured inward from the two
/// target sides. Work in a single quadrant, then reflect into the four corners.
fn corner_cutout([rx, ry]: [f32; 2], s: f32, [left, top]: [f32; 2]) -> Vec<Point> {
    if rx <= 0.0 || ry <= 0.0 || s == f32::INFINITY {
        return Vec::new();
    }
    if s == 1.0 {
        if rx <= left || ry <= top { return Vec::new(); }
        return corner_curve(s).into_iter().map(|(a, b)| Point::new(b * (rx - left), a * (ry - top))).collect();
    }
    let delta = (top - left).clamp(-rx, ry);
    if s <= 0.0 && (delta == -rx || delta == ry) {
        return Vec::new();
    }

    // The bisector gives the mean normal direction. Unequal side widths
    // rotate the bevel normal and skew the two endpoint normals about it.
    let half = 0.5f32.powf(1.0 / s.abs().exp2());
    let control = if s >= 1.0 { 1.0 } else if s <= -1.0 { 0.0 } else {
        let mid = if s < 0.0 { 1.0 - half } else { half };
        (0.5 + (mid - 0.5) * (1.0 + std::f32::consts::SQRT_2)).clamp(0.0, 1.0)
    };
    let skew = if delta == 0.0 || control == 1.0 || control == 0.0 {
        0.0
    } else {
        let diag = (rx * rx + ry * ry - delta * delta).max(0.0).sqrt();
        let a = rx * (ry * diag - rx * delta);
        let b = ry * (rx * diag + ry * delta);
        (a - b) / (a + b) * control.min(1.0 - control)
    };
    let normal = |t: f32| {
        let (x, y) = (t * ry, (1.0 - t) * rx);
        let len = x.hypot(y);
        Point::new(x / len, y / len)
    };
    let (u, v) = (normal(control + skew), normal(1.0 - control + skew));
    let mut a = Point::new((u.x - 1.0) * left, ry + u.y * left - top);
    let mut b = Point::new(rx + v.x * top - left, (v.y - 1.0) * top);
    let mut first = a;
    let mut last = b;
    if left < 0.0 && u.y > 0.0 {
        first = Point::new(0.0, a.y + a.x * u.x / u.y);
        if s >= 0.0 { a = first; }
    }
    if top < 0.0 && v.x > 0.0 {
        last = Point::new(b.x + b.y * v.y / v.x, 0.0);
        if s >= 0.0 { b = last; }
    }

    // For shallow scoops, the two tangents define the axes of a quarter
    // ellipse. A large outset can make the miter segments meet before the arc.
    let mut run = vec![Point::ZERO, first];
    let det = u.x * v.y - u.y * v.x;
    let tangent = if s < 0.0 && det.abs() > f32::EPSILON {
        let scale = ((b.x - a.x) * v.x + (b.y - a.y) * v.y) / det;
        Point::new(a.x - scale * u.y, a.y + scale * u.x)
    } else {
        a
    };
    if s < 0.0 && left < 0.0 && top < 0.0 &&
        ((-top >= rx && tangent.x >= 0.0 && tangent.x <= a.x) ||
         (-left >= ry && tangent.y >= 0.0 && tangent.y <= b.y)) {
        run.push(tangent);
    } else if s > -1.0 && s < 0.0 {
        for (f, g) in corner_curve(1.0) {
            let h = 1.0 - f - g;
            run.push(Point::new(a.x * f + b.x * g + tangent.x * h, a.y * f + b.y * g + tangent.y * h));
        }
    } else {
        for (f, g) in corner_curve(s) {
            run.push(Point::new(a.x + (b.x - a.x) * g, b.y + (a.y - b.y) * f));
        }
    }
    run.push(last);
    // Clip only at the two adjacent sides. The opposite corners and edges
    // are handled together by the scan across the four runs.
    if a.x < 0.0 { run = clip_half_plane(&run, 1.0, 0.0, 0.0); }
    if b.y < 0.0 { run = clip_half_plane(&run, 0.0, 1.0, 0.0); }
    run.retain(|p| p.x > 0.0 || p.y > 0.0);
    run
}

/// The clip to `rect` with `radii`, an edge of `n`'s box: that box's shaped padding or
/// content edge when it has corner shapes, else the rounded rectangle.
pub(crate) fn box_clip(n: &PaintNode, rect: Rect, clip_radii: BorderRadii) -> DisplayItem {
    let b = n.border_box;
    // A single-axis `overflow: clip` rectangle is unbounded on the other axis, and no edge.
    if rect.width < 1.0e6 && rect.height < 1.0e6 {
        if let Some(shape) = crate::border_shape::Shaped::of(&n.style, b, n.content_rect()) {
            return shape.clip_inner();
        }
        if let Some(shape) = Shaped::of(&n.style, b) {
            return shape.clip(shape.insets(rect));
        }
    }
    DisplayItem::PushClip { rect, radii: clip_radii }
}

/// `color` inside `points`, blurred as `box-shadow` blurs (a sigma of half the radius).
pub(crate) fn blurred(points: Vec<Point>, even_odd: bool, bounds: Rect, blur: f32, color: Color, out: &mut Vec<DisplayItem>) {
    if blur > 0.0 {
        out.push(DisplayItem::from(PushFilterData { bounds, ops: vec![FilterOp::Blur(blur / 2.0)] }));
    }
    out.push(DisplayItem::push_clip_shape(ClipShape::Polygon { points, even_odd }));
    out.push(DisplayItem::FillRect { rect: bounds, color, radii: BorderRadii::ZERO });
    out.push(DisplayItem::PopClip);
    if blur > 0.0 {
        out.push(DisplayItem::PopFilter);
    }
}

/// Whether two convex polygons share some area: no edge of either separates them.
fn overlap(a: &[Point], b: &[Point]) -> bool {
    [a, b].into_iter().all(|edges| {
        (0..edges.len()).all(|i| {
            let (p, q) = (edges[i], edges[(i + 1) % edges.len()]);
            let (nx, ny) = (q.y - p.y, p.x - q.x);
            let span = |poly: &[Point]| poly.iter().map(|v| nx * v.x + ny * v.y).fold((f32::MAX, f32::MIN), |(lo, hi), d| (lo.min(d), hi.max(d)));
            let ((a0, a1), (b0, b1)) = (span(a), span(b));
            nx == 0.0 && ny == 0.0 || a1 > b0 + 1e-3 && b1 > a0 + 1e-3
        })
    })
}

/// The part of `rect` right of the left corners' edges and left of the right corners'
/// (`runs` is in corner order). Each run is monotone, so this holds however far the corners
/// reach into each other; a box they part in two gives two pieces.
fn between(rect: Rect, runs: &[Vec<Point>; 4]) -> Vec<Point> {
    let segments = |i: usize| runs[i].windows(2).map(|w| (w[0], w[1]));
    // The heights at which a side's edge can bend, jump or change which corner makes it.
    let mut ys = vec![rect.y, rect.bottom()];
    ys.extend(runs.iter().flatten().map(|p| p.y));
    for i in 0..4 {
        // An inset can push a corner past the opposite side. Include the
        // crossing so the first surviving slab starts exactly at that edge.
        let x = if i == 0 || i == 3 { rect.right() } else { rect.x };
        for (a, b) in segments(i) {
            if (a.x - x) * (b.x - x) < 0.0 {
                ys.push(a.y + (b.y - a.y) * ((x - a.x) / (b.x - a.x)));
            }
        }
        for j in i + 1..4 {
            for (a, b) in segments(i) {
                ys.extend(segments(j).filter_map(|(c, d)| crossing_height(a, b, c, d)));
            }
        }
    }
    ys.retain(|&y| y >= rect.y && y <= rect.bottom());
    ys.sort_by(f32::total_cmp);
    ys.dedup_by(|a, b| (*a - *b).abs() < 1e-3);

    let mut pieces: Vec<Vec<Point>> = Vec::new();
    let (mut left, mut right) = (Vec::new(), Vec::new());
    let close = |left: &mut Vec<Point>, right: &mut Vec<Point>, pieces: &mut Vec<Vec<Point>>| {
        if !right.is_empty() {
            right.extend(left.drain(..).rev());
            right.dedup_by(|a, b| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3);
            if right.len() > 1 && right.first() == right.last() {
                right.pop();
            }
            pieces.push(std::mem::take(right));
        }
    };
    for slab in ys.windows(2) {
        let (top, bottom) = (slab[0], slab[1]);
        let mid = (top + bottom) / 2.0;
        // A side's x at `mid`, `top` and `bottom`: the innermost of its box edge and corners.
        let side = |corners: [usize; 2], edge: f32, inward: f32| {
            let mut at = [edge; 3];
            for (a, b) in corners.into_iter().flat_map(segments) {
                if (a.y - mid) * (b.y - mid) >= 0.0 {
                    continue;
                }
                let x = |y: f32| a.x + (b.x - a.x) * (y - a.y) / (b.y - a.y);
                if (x(mid) - at[0]) * inward > 0.0 {
                    at = [x(mid), x(top), x(bottom)];
                }
            }
            at
        };
        let l = side([0, 3], rect.x, 1.0);
        let r = side([1, 2], rect.right(), -1.0);
        if l[0] >= r[0] {
            close(&mut left, &mut right, &mut pieces);
            continue;
        }
        left.extend([Point::new(l[1], top), Point::new(l[2], bottom)]);
        right.extend([Point::new(r[1], top), Point::new(r[2], bottom)]);
    }
    close(&mut left, &mut right, &mut pieces);
    // Several pieces share one outline, joined by bridges walked there and back.
    if pieces.len() < 2 {
        return pieces.pop().unwrap_or_default();
    }
    let starts: Vec<Point> = pieces.iter().map(|p| p[0]).collect();
    let mut out = Vec::new();
    for piece in pieces {
        let first = piece[0];
        out.extend(piece);
        out.push(first);
    }
    out.extend(starts.into_iter().rev().skip(1));
    out
}

/// The height at which segments `ab` and `cd` cross.
fn crossing_height(a: Point, b: Point, c: Point, d: Point) -> Option<f32> {
    let (ux, uy, vx, vy) = (b.x - a.x, b.y - a.y, d.x - c.x, d.y - c.y);
    let cross = ux * vy - uy * vx;
    if cross.abs() < 1e-6 {
        return None;
    }
    let t = ((c.x - a.x) * vy - (c.y - a.y) * vx) / cross;
    let u = ((c.x - a.x) * uy - (c.y - a.y) * ux) / cross;
    ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then(|| a.y + uy * t)
}

/// Sutherland-Hodgman: the part of `poly` where `nx * x + ny * y >= offset`.
fn clip_half_plane(poly: &[Point], nx: f32, ny: f32, offset: f32) -> Vec<Point> {
    let side = |p: Point| nx * p.x + ny * p.y - offset;
    let mut out = Vec::with_capacity(poly.len() + 1);
    for (i, &a) in poly.iter().enumerate() {
        let b = poly[(i + 1) % poly.len()];
        let (da, db) = (side(a), side(b));
        if da >= -1e-4 {
            out.push(a);
        }
        if (da > 1e-4 && db < -1e-4) || (da < -1e-4 && db > 1e-4) {
            let t = da / (da - db);
            out.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
        }
    }
    out
}

/// `outer` with `inner` cut out of it, for an even-odd fill: the two bridge edges between
/// them cancel.
fn with_hole(mut outer: Vec<Point>, inner: Vec<Point>) -> Vec<Point> {
    let (Some(&a), Some(&b)) = (outer.first(), inner.first()) else { return outer };
    outer.push(a);
    outer.extend(inner);
    outer.push(b);
    outer
}

pub(crate) fn moved(mut points: Vec<Point>, dx: f32, dy: f32) -> Vec<Point> {
    for p in &mut points {
        *p = Point::new(p.x + dx, p.y + dy);
    }
    points
}

pub(crate) fn rect_points(r: Rect) -> Vec<Point> {
    vec![Point::new(r.x, r.y), Point::new(r.right(), r.y), Point::new(r.right(), r.bottom()), Point::new(r.x, r.bottom())]
}

pub(crate) fn grow(r: Rect, by: f32) -> Rect {
    Rect::new(r.x - by, r.y - by, (r.width + 2.0 * by).max(0.0), (r.height + 2.0 * by).max(0.0))
}

pub(crate) fn bounds_of(points: &[Point]) -> Rect {
    let mut min = Point::new(f32::MAX, f32::MAX);
    let mut max = Point::new(f32::MIN, f32::MIN);
    for p in points {
        min = Point::new(min.x.min(p.x), min.y.min(p.y));
        max = Point::new(max.x.max(p.x), max.y.max(p.y));
    }
    Rect::new(min.x, min.y, (max.x - min.x).max(0.0), (max.y - min.y).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shaped(s: f32) -> Shaped {
        Shaped { rect: Rect::new(0.0, 0.0, 100.0, 100.0), radii: [[25.0; 2]; 4], params: [s; 4] }
    }

    fn has(points: &[Point], x: f32, y: f32) -> bool {
        points.iter().any(|p| (p.x - x).abs() < 0.01 && (p.y - y).abs() < 0.01)
    }

    #[test]
    fn bevel_and_notch_edges_are_parallel_offsets_with_sharp_joins() {
        let bevel = shaped(0.0);
        let outer = bevel.contour([0.0; 4]);
        assert!(has(&outer, 25.0, 0.0) && has(&outer, 0.0, 25.0) && has(&outer, 100.0, 75.0), "{outer:?}");
        let inner = bevel.contour([5.0; 4]);
        for (x, y) in [(27.071, 5.0), (72.929, 5.0), (95.0, 27.071), (72.929, 95.0), (5.0, 72.929)] {
            assert!(has(&inner, x, y), "({x}, {y}) in {inner:?}");
        }
        let notch = shaped(f32::NEG_INFINITY).contour([5.0; 4]);
        for (x, y) in [(70.0, 5.0), (70.0, 30.0), (95.0, 30.0), (30.0, 5.0), (30.0, 30.0), (5.0, 30.0)] {
            assert!(has(&notch, x, y), "({x}, {y}) in {notch:?}");
        }
        assert!(!has(&notch, 5.0, 5.0) && !has(&notch, 25.0, 25.0), "{notch:?}");
    }

    #[test]
    fn a_full_bevel_keeps_both_endpoints_on_the_adjacent_corners() {
        let bevel = Shaped { radii: [[100.0; 2], [0.0; 2], [0.0; 2], [0.0; 2]], ..shaped(0.0) };
        let outer = bevel.contour([0.0; 4]);
        assert_eq!(outer.len(), 3);
        assert!(has(&outer, 0.0, 100.0) && has(&outer, 100.0, 0.0) && has(&outer, 100.0, 100.0));
        let inner = bevel.contour([10.0; 4]);
        assert!(has(&inner, 90.0, 24.142) && has(&inner, 24.142, 90.0), "{inner:?}");
    }

    #[test]
    fn asymmetric_notch_follows_the_two_adjacent_border_widths() {
        let notch = shaped(f32::NEG_INFINITY);
        let inner = notch.contour([15.0, 5.0, 15.0, 5.0]);
        assert!(has(&inner, 40.0, 30.0) && has(&inner, 60.0, 70.0), "{inner:?}");
        let collapsed = notch.contour([30.0, 5.0, 30.0, 5.0]);
        assert_eq!(collapsed.len(), 4);
        assert!(has(&collapsed, 5.0, 30.0) && has(&collapsed, 95.0, 70.0));
    }

    #[test]
    fn elliptical_outset_preserves_small_radii_using_both_axes() {
        let rect = Rect::new(0.0, 0.0, 80.0, 40.0);
        let adjusted = spread_adjusted(rect, [20.0, 4.0], [-10.0; 2]);
        assert_eq!(adjusted[0], -10.0);
        assert!((adjusted[1] + 7.85728).abs() < 1e-4);
    }

    #[test]
    fn scoops_are_circles_about_the_corner_and_squares_are_sharp() {
        let scoop = shaped(-1.0).contour([0.0; 4]);
        assert!(scoop.iter().filter(|p| p.x < 25.0 && p.y < 25.0).all(|p| (p.x.hypot(p.y) - 25.0).abs() < 0.1), "{scoop:?}");
        let square = shaped(f32::INFINITY).contour([0.0; 4]);
        assert!(square.len() == 4 && [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)].iter().all(|&(x, y)| has(&square, x, y)), "{square:?}");
        assert!(shaped(0.0).contour([50.0; 4]).is_empty());
    }

    #[test]
    fn corners_reaching_into_each_other_leave_only_what_all_of_them_keep() {
        // Two 100px scoops about the top corners of a 100px box cross at x = 50.
        let crossed = Shaped { radii: [[100.0; 2], [100.0; 2], [0.0; 2], [0.0; 2]], ..shaped(-1.0) };
        let outline = crossed.contour([0.0; 4]);
        assert!(has(&outline, 50.0, 86.6), "{outline:?}");
        assert!(outline.iter().all(|p| p.x.hypot(p.y) > 99.8 && (100.0 - p.x).hypot(p.y) > 99.8), "{outline:?}");
    }

    #[test]
    fn a_box_of_half_size_round_corners_clips_as_an_ellipse() {
        let full = Shaped { rect: Rect::new(10.0, 20.0, 150.0, 100.0), radii: [[75.0, 50.0]; 4], params: [1.0; 4] };
        assert_eq!(full.ellipse(), Some(ClipShape::Ellipse { center: Point::new(85.0, 70.0), radii: Size::new(75.0, 50.0) }));
        assert_eq!(shaped(1.0).ellipse(), None);
    }

    #[test]
    fn concave_corners_on_a_diagonal_shrink_until_their_hulls_part() {
        // Two notches of 80 in a 100px box meet at its middle: radius 50.
        let diagonal = [[80.0; 2], [0.0; 2], [80.0; 2], [0.0; 2]];
        let mut notched = Shaped { radii: diagonal, params: [f32::NEG_INFINITY; 4], ..shaped(0.0) };
        notched.keep_opposite_corners_apart(diagonal);
        assert!(notched.radii.iter().step_by(2).all(|r| (r[0] - 50.0).abs() < 0.01), "{:?}", notched.radii);
    }
}
