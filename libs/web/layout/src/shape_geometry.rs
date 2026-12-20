#![forbid(unsafe_code)]
//! CSS `path()` and `shape()` (CSS Shapes 1 §3.1, CSS Shapes 2 §3.2) for float wrapping and clipping.
//!
//! The style keeps both as their computed text (`path(evenodd, "M 10 10 h 80 ...")`,
//! `shape(nonzero from 10px 10px, hline by 80px, ...)`). A `shape()` is rewritten as SVG path
//! data with its lengths resolved against the reference box (percentages of its width for x,
//! its height for y). The path is flattened, and its subpaths are joined into one contour
//! through bridge edges that cancel out, which keeps both fill rules exact.
//!
//! Cost: one parse and flatten per shape, linear in the path's size.

use makepad_svg::geometry::flatten_path;
use makepad_svg::path::VectorPath;
use makepad_svg::path_data::parse_path_data;
use makepad_web_types::{ClipShape, Point, Rect};

const MAX_VERTICES: usize = 65_536;

/// The shapes `ClipPath` cannot hold: corner-keyword radii and rounded polygons.
pub fn css_clip(css: &str, rect: Rect) -> Option<ClipShape> {
    corner_radial(css, rect).or_else(|| rounded_polygon(css, rect))
}

/// The subpaths of a `path()` or `shape()` over its reference box `rect`, each flattened.
pub fn path_contours(css: &str, rect: Rect) -> Option<Vec<Vec<Point>>> {
    let (_, data) = path_data(css, rect)?;
    let mut path = VectorPath::new();
    parse_path_data(&data, &mut path);
    let at = |p: [f32; 2]| Point::new(rect.x + p[0], rect.y + p[1]);
    Some(flatten_path(&path, 0.15, MAX_VERTICES).into_iter().map(|line| line.pts.iter().map(|&p| at(p)).collect()).collect())
}

/// The fill rule and SVG path data of a `path()` or `shape()`.
pub fn path_data(css: &str, rect: Rect) -> Option<(bool, String)> {
    Some(if let Some(args) = css.strip_prefix("path(").and_then(|a| a.strip_suffix(')')) {
        let (rule, d) = match args.split_once(',') {
            Some((r, d)) if matches!(r.trim(), "evenodd" | "nonzero") => (r.trim(), d),
            _ => ("nonzero", args),
        };
        (rule == "evenodd", d.trim().trim_matches(|c| c == '"' || c == '\'').to_owned())
    } else if let Some(args) = css.strip_prefix("shape(").and_then(|a| a.strip_suffix(')')) {
        shape_to_path(args, rect)?
    } else {
        return None;
    })
}

/// SVG path data `d`, moved by `origin`, flattened into one contour whose fill (either rule)
/// is the path's.
pub fn path_polygon(d: &str, origin: Point) -> Vec<Point> {
    scaled_path_polygon(d, origin, 1.0)
}

/// Flatten CSS path data at layout-pixel tolerance, keeping the already
/// positioned reference origin in layout coordinates.
pub fn scaled_path_polygon(d: &str, origin: Point, scale: f32) -> Vec<Point> {
    let mut path = VectorPath::new();
    parse_path_data(d, &mut path);
    let mut points = Vec::new();
    for line in flatten_path(&path, 0.15 / scale, MAX_VERTICES) {
        let Some(&first) = line.pts.first() else { continue };
        let at = |p: [f32; 2]| Point::new(origin.x + p[0] * scale, origin.y + p[1] * scale);
        // Each subpath closes, then a bridge leads to the next and back at the end: those two
        // edges cross every scanline in opposite directions, so they add no winding.
        points.extend(line.pts.iter().map(|&p| at(p)));
        points.push(at(first));
        if let Some(&start) = points.first() {
            points.push(start);
        }
    }
    points
}

/// The rectangle and corner radius of a rounded `polygon()` of four axis-aligned corners.
pub fn rounded_rectangle(css: &str, rect: Rect) -> Option<(Rect, f32)> {
    let args = css.strip_prefix("polygon(")?.strip_suffix(')')?;
    let mut parts = split_top(args, ',').into_iter();
    let head = parts.next()?;
    let r = *head.split_whitespace().collect::<Vec<_>>().last()?;
    let r = length(r, rect.width.hypot(rect.height) / std::f32::consts::SQRT_2)?.max(0.0);
    let pts: Vec<(f32, f32)> = parts
        .map(|p| {
            let [x, y] = split_top(p, ' ')[..] else { return None };
            Some((rect.x + length(x, rect.width)?, rect.y + length(y, rect.height)?))
        })
        .collect::<Option<_>>()?;
    let [a, b, c, d] = pts[..] else { return None };
    let rectilinear = |p: (f32, f32), q: (f32, f32)| p.0 == q.0 || p.1 == q.1;
    if !(rectilinear(a, b) && rectilinear(b, c) && rectilinear(c, d) && rectilinear(d, a)) || a.0 == c.0 || a.1 == c.1 {
        return None;
    }
    let (x0, y0, x1, y1) = (a.0.min(c.0), a.1.min(c.1), a.0.max(c.0), a.1.max(c.1));
    let (w, h) = (x1 - x0, y1 - y0);
    Some((Rect::new(x0, y0, w, h), r.min(w * 0.5).min(h * 0.5)))
}

/// `polygon([<fill-rule>] round <length>, ...)` (CSS Shapes 2 §3.1), kept as text because
/// the rounding is not in the computed `ClipPath::Polygon`. Each corner becomes a circular arc
/// tangent to its two edges; the arc's tangent points stay within half of each edge, which
/// lowers the radius of a corner too tight for it.
pub fn rounded_polygon(css: &str, rect: Rect) -> Option<ClipShape> {
    let args = css.strip_prefix("polygon(")?.strip_suffix(')')?;
    let mut parts = split_top(args, ',').into_iter();
    let head = parts.next()?;
    let (even_odd, r) = match head.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["round", r] => (false, *r),
        [rule, "round", r] => (*rule == "evenodd", *r),
        _ => return None,
    };
    let r = length(r, rect.width.hypot(rect.height) / std::f32::consts::SQRT_2)?.max(0.0);
    let pts: Vec<(f32, f32)> = parts
        .map(|p| {
            let [x, y] = split_top(p, ' ')[..] else { return None };
            Some((rect.x + length(x, rect.width)?, rect.y + length(y, rect.height)?))
        })
        .collect::<Option<_>>()?;
    let n = pts.len();
    let mut points = Vec::with_capacity(n * 8);
    for i in 0..n {
        let (v, prev, next) = (pts[i], pts[(i + n - 1) % n], pts[(i + 1) % n]);
        let (ax, ay, bx, by) = (prev.0 - v.0, prev.1 - v.1, next.0 - v.0, next.1 - v.1);
        let (la, lb) = (ax.hypot(ay), bx.hypot(by));
        let cos = if la > 0.0 && lb > 0.0 { ((ax * bx + ay * by) / (la * lb)).clamp(-1.0, 1.0) } else { 1.0 };
        let half = cos.acos() * 0.5;
        if r <= 0.0 || la <= 0.0 || lb <= 0.0 || half <= 1e-4 || half >= std::f32::consts::FRAC_PI_2 - 1e-4 {
            points.push(Point::new(v.0, v.1));
            continue;
        }
        // Distance from the vertex to the tangent points, and the radius that gives it.
        let t = (r / half.tan()).min(la * 0.5).min(lb * 0.5);
        let rr = t * half.tan();
        let (ua, ub) = ((ax / la, ay / la), (bx / lb, by / lb));
        let (p0, p1) = ((v.0 + ua.0 * t, v.1 + ua.1 * t), (v.0 + ub.0 * t, v.1 + ub.1 * t));
        let (bis_x, bis_y) = (ua.0 + ub.0, ua.1 + ub.1);
        let bl = bis_x.hypot(bis_y);
        let d = rr / half.sin();
        let c = (v.0 + bis_x / bl * d, v.1 + bis_y / bl * d);
        let (a0, a1) = ((p0.1 - c.1).atan2(p0.0 - c.0), (p1.1 - c.1).atan2(p1.0 - c.0));
        let mut sweep = a1 - a0;
        if sweep > std::f32::consts::PI { sweep -= std::f32::consts::TAU; }
        if sweep < -std::f32::consts::PI { sweep += std::f32::consts::TAU; }
        let steps = ((sweep.abs() * rr.sqrt() * 2.0).ceil() as usize).clamp(2, 64);
        for k in 0..=steps {
            let a = a0 + sweep * k as f32 / steps as f32;
            points.push(Point::new(c.0 + rr * a.cos(), c.1 + rr * a.sin()));
        }
    }
    Some(ClipShape::Polygon { points, even_odd })
}

/// `circle()` / `ellipse()` whose radius names a corner (CSS Shapes 1 §3.1.1), kept as text
/// because a corner needs the reference box: each radius is the distance from the centre to
/// the closest or farthest corner of `rect`; side keywords and lengths resolve per axis as usual.
fn corner_radial(css: &str, rect: Rect) -> Option<ClipShape> {
    let (ellipse, args) = if let Some(a) = css.strip_prefix("circle(") {
        (false, a)
    } else {
        (true, css.strip_prefix("ellipse(")?)
    };
    let args = args.strip_suffix(')')?;
    let (radii, pos) = args.split_once(" at ").or_else(|| args.strip_prefix("at ").map(|p| ("", p)))?;
    // The position is computed as two `<length-percentage>`s, either of which may be a `calc()`.
    let pos = pos.trim();
    let split = if pos.starts_with("calc(") { pos.find(')')? + 1 } else { pos.find(' ')? };
    let (px, py) = pos.split_at(split);
    let c = Point::new(rect.x + length(px, rect.width)?, rect.y + length(py, rect.height)?);
    radial_radii(ellipse, radii, rect, c)
}

pub(crate) fn radial_radii(ellipse: bool, radii: &str, rect: Rect, c: Point) -> Option<ClipShape> {
    let (dx, dy) = ((c.x - rect.x).abs(), (c.y - rect.y).abs());
    let (ex, ey) = ((rect.right() - c.x).abs(), (rect.bottom() - c.y).abs());
    let corners = [(dx, dy), (ex, dy), (dx, ey), (ex, ey)].map(|(x, y)| x.hypot(y));
    let radius = |word: &str, side: f32, near: f32, far: f32| -> Option<f32> {
        Some(match word {
            "closest-corner" => corners.iter().copied().fold(f32::INFINITY, f32::min),
            "farthest-corner" => corners.iter().copied().fold(0.0, f32::max),
            "closest-side" => near,
            "farthest-side" => far,
            other => length(other, side)?.max(0.0),
        })
    };
    let words = split_top(radii, ' ');
    let words: &[&str] = if !words.is_empty() { &words } else if ellipse {
        &["closest-side", "closest-side"]
    } else {
        &["closest-side"]
    };
    let (rx, ry) = if ellipse {
        let [wx, wy] = words else { return None };
        (radius(wx, rect.width, dx.min(ex), dx.max(ex))?, radius(wy, rect.height, dy.min(ey), dy.max(ey))?)
    } else {
        let [w] = words else { return None };
        let diag = rect.width.hypot(rect.height) / std::f32::consts::SQRT_2;
        let r = radius(w, diag, dx.min(ex).min(dy.min(ey)), dx.max(ex).max(dy.max(ey)))?;
        (r, r)
    };
    Some(ClipShape::Ellipse { center: c, radii: makepad_web_types::Size::new(rx, ry) })
}

/// The corner curve in radius units, `(a, b)`: distances from the corner along the arriving
/// and the leaving edge, from `(1, 0)` to `(0, 1)`.
pub fn corner_curve(s: f32) -> Vec<(f32, f32)> {
    const STEPS: usize = 48;
    if s == f32::NEG_INFINITY {
        return vec![(1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    }
    if s == 0.0 {
        return vec![(1.0, 0.0), (0.0, 1.0)];
    }
    let power = 2.0 / s.abs().exp2();
    (0..=STEPS)
        .map(|i| {
            let (sin, cos) = (i as f32 / STEPS as f32 * std::f32::consts::FRAC_PI_2).sin_cos();
            let (x, y) = (if i == STEPS { 1.0 } else { sin.powf(power) }, if i == STEPS { 0.0 } else { cos.powf(power) });
            // Convex curves turn about the box's side of the corner box, concave ones about the corner.
            if s >= 0.0 { (1.0 - x, 1.0 - y) } else { (y, x) }
        })
        .collect()
}

/// Splits on `sep` outside parentheses.
pub(crate) fn split_top(s: &str, sep: char) -> Vec<&str> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out.into_iter().map(str::trim).filter(|p| !p.is_empty()).collect()
}

/// A computed `<length-percentage>` along an axis of `basis` px: `px`, `%`, a bare number, or a
/// `calc()` of those added and subtracted.
pub(crate) fn length(v: &str, basis: f32) -> Option<f32> {
    let v = v.trim();
    if let Some(inner) = v.strip_prefix("calc(").and_then(|i| i.strip_suffix(')')) {
        let (mut sum, mut sign) = (0.0, 1.0);
        for term in split_top(inner, ' ') {
            match term {
                "+" => sign = 1.0,
                "-" => sign = -1.0,
                t => sum += sign * length(t, basis)?,
            }
        }
        return Some(sum);
    }
    if let Some(p) = v.strip_suffix('%') {
        return p.parse::<f32>().ok().map(|p| p / 100.0 * basis);
    }
    v.strip_suffix("px").unwrap_or(v).parse::<f32>().ok().filter(|n| n.is_finite())
}

pub(crate) fn angle(v: &str) -> Option<f32> {
    let v = v.trim();
    let (n, k) = if let Some(n) = v.strip_suffix("deg") { (n, 1.0) } else if let Some(n) = v.strip_suffix("rad") {
        (n, 180.0 / std::f32::consts::PI)
    } else if let Some(n) = v.strip_suffix("turn") { (n, 360.0) } else { (v, 1.0) };
    n.parse::<f32>().ok().map(|n| n * k)
}

/// A `<length-percentage>` or, for `hline`/`vline`, a side keyword (CSS Shapes 2 §3.2.1).
fn coord(v: &str, basis: f32) -> Option<f32> {
    match v {
        "left" | "top" | "x-start" | "y-start" => Some(0.0),
        "center" => Some(0.5 * basis),
        "right" | "bottom" | "x-end" | "y-end" => Some(basis),
        v => length(v, basis),
    }
}

/// A `shape()` control point (CSS Shapes 2 §3.2.1): an offset from the segment's `start`, its
/// `end`, or the reference box's `origin`. Without an anchor it is from the start of a relative
/// (`by`) segment and from the origin of an absolute (`to`) one.
fn control_point(t: &[&str], w: f32, h: f32, start: (f32, f32), end: (f32, f32), rel: bool) -> Option<(f32, f32)> {
    let (x, y, anchor) = match t {
        [x, y] => (x, y, if rel { "start" } else { "origin" }),
        [x, y, "from", a] => (x, y, *a),
        _ => return None,
    };
    let (ax, ay) = match anchor {
        "start" => start,
        "end" => end,
        "origin" => (0.0, 0.0),
        _ => return None,
    };
    Some((ax + length(x, w)?, ay + length(y, h)?))
}

/// `shape()` arguments as SVG path data, its lengths resolved against `rect`. Curves come out
/// absolute (their control points may hang off either end of the segment); the current point
/// and the start of the subpath are tracked for that.
pub fn shape_to_path(args: &str, rect: Rect) -> Option<(bool, String)> {
    let (w, h) = (rect.width, rect.height);
    let parts = split_top(args, ',');
    let head = split_top(parts.first()?, ' ');
    let (even_odd, head) = match head.first() {
        Some(&"evenodd") => (true, &head[1..]),
        Some(&"nonzero") => (false, &head[1..]),
        _ => (false, &head[..]),
    };
    let [from, x, y] = head else { return None };
    if *from != "from" {
        return None;
    }
    let pt = |x: &str, y: &str| Some((coord(x, w)?, coord(y, h)?));
    let (mut cur, mut sub) = (pt(x, y)?, pt(x, y)?);
    let mut d = format!("M {} {}", cur.0, cur.1);
    for part in &parts[1..] {
        let t = split_top(part, ' ');
        let rel = t.get(1) == Some(&"by");
        let cmd = |c: char| if rel { c.to_ascii_lowercase() } else { c };
        let target = |x: &str, y: &str, cur: (f32, f32)| -> Option<(f32, f32)> {
            let (px, py) = pt(x, y)?;
            Some(if rel { (cur.0 + px, cur.1 + py) } else { (px, py) })
        };
        let s = match t.as_slice() {
            ["close"] => {
                cur = sub;
                "Z".to_owned()
            }
            ["move", _, x, y] => {
                let (px, py) = pt(x, y)?;
                (cur, sub) = (target(x, y, cur)?, target(x, y, cur)?);
                format!("{} {px} {py}", cmd('M'))
            }
            ["line", _, x, y] => {
                let (px, py) = pt(x, y)?;
                cur = target(x, y, cur)?;
                format!("{} {px} {py}", cmd('L'))
            }
            ["hline", _, x] => {
                let px = coord(x, w)?;
                cur.0 = if rel { cur.0 + px } else { px };
                format!("{} {px}", cmd('H'))
            }
            ["vline", _, y] => {
                let py = coord(y, h)?;
                cur.1 = if rel { cur.1 + py } else { py };
                format!("{} {py}", cmd('V'))
            }
            ["curve", _, x, y, "with", rest @ ..] => {
                let end = target(x, y, cur)?;
                let slash = rest.iter().position(|&r| r == "/");
                let (c1, c2) = match slash {
                    Some(k) => (&rest[..k], Some(&rest[k + 1..])),
                    None => (rest, None),
                };
                let p1 = control_point(c1, w, h, cur, end, rel)?;
                let out = match c2 {
                    Some(c2) => {
                        let p2 = control_point(c2, w, h, cur, end, rel)?;
                        format!("C {} {} {} {} {} {}", p1.0, p1.1, p2.0, p2.1, end.0, end.1)
                    }
                    None => format!("Q {} {} {} {}", p1.0, p1.1, end.0, end.1),
                };
                cur = end;
                out
            }
            ["smooth", _, x, y] => {
                let end = target(x, y, cur)?;
                cur = end;
                format!("T {} {}", end.0, end.1)
            }
            ["smooth", _, x, y, "with", c2 @ ..] => {
                let end = target(x, y, cur)?;
                let p2 = control_point(c2, w, h, cur, end, rel)?;
                cur = end;
                format!("S {} {} {} {}", p2.0, p2.1, end.0, end.1)
            }
            ["arc", _, x, y, "of", rest @ ..] => {
                let (mut radii, mut cw, mut large, mut rot, mut i) = (Vec::new(), false, false, 0.0, 0);
                while i < rest.len() {
                    match rest[i] {
                        "cw" => cw = true,
                        "ccw" => cw = false,
                        "large" => large = true,
                        "small" => large = false,
                        "rotate" => {
                            i += 1;
                            rot = angle(rest.get(i)?)?;
                        }
                        r => radii.push(r),
                    }
                    i += 1;
                }
                let (rx, ry) = match radii.as_slice() {
                    // One radius is of the direction-agnostic size `sqrt(w² + h²) / sqrt(2)`.
                    [r] => {
                        let r = length(r, w.hypot(h) * std::f32::consts::FRAC_1_SQRT_2)?;
                        (r, r)
                    }
                    [rx, ry] => (length(rx, w)?, length(ry, h)?),
                    _ => return None,
                };
                let (px, py) = pt(x, y)?;
                cur = target(x, y, cur)?;
                format!("{} {rx} {ry} {rot} {} {} {px} {py}", cmd('A'), u8::from(large), u8::from(cw))
            }
            _ => return None,
        };
        d.push(' ');
        d.push_str(&s);
    }
    Some((even_odd, d))
}
