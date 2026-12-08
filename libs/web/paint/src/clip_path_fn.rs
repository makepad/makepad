//! `clip-path: path()` and `shape()` (CSS Shapes 1 §3.1, CSS Shapes 2 §3.2) as polygon clips.
//!
//! The style keeps both as their computed text (`path(evenodd, "M 10 10 h 80 ...")`,
//! `shape(nonzero from 10px 10px, hline by 80px, ...)`). A `shape()` is rewritten as SVG path
//! data with its lengths resolved against the reference box (percentages of its width for x,
//! its height for y). The path is flattened, and its subpaths are joined into one contour
//! through bridge edges that cancel out, which keeps both fill rules exact.
//!
//! Cost: one parse and flatten per clipped box and paint, linear in the path's size.

use makepad_svg::geometry::flatten_path;
use makepad_svg::path::VectorPath;
use makepad_svg::path_data::parse_path_data;
use makepad_web_css::{BoxStyle, PropId};
use makepad_web_types::{ClipShape, Point, Rect};

const MAX_VERTICES: usize = 65_536;

/// The `path()` or `shape()` of a box as a polygon over its reference box `rect`.
pub(crate) fn path_clip(bs: &BoxStyle, rect: Rect) -> Option<ClipShape> {
    let css = bs.ext.as_deref()?.extra(PropId::ClipPath)?.trim();
    // A `<geometry-box>` after the function names the reference box `rect` already is.
    let css = css.rsplit_once(')').map_or(css, |(f, _)| &css[..f.len() + 1]);
    let (even_odd, data) = if let Some(args) = css.strip_prefix("path(").and_then(|a| a.strip_suffix(')')) {
        let (rule, d) = match args.split_once(',') {
            Some((r, d)) if matches!(r.trim(), "evenodd" | "nonzero") => (r.trim(), d),
            _ => ("nonzero", args),
        };
        (rule == "evenodd", d.trim().trim_matches(|c| c == '"' || c == '\'').to_owned())
    } else if let Some(args) = css.strip_prefix("shape(").and_then(|a| a.strip_suffix(')')) {
        shape_to_path(args, rect)?
    } else {
        return None;
    };
    let mut path = VectorPath::new();
    parse_path_data(&data, &mut path);
    let mut points = Vec::new();
    for line in flatten_path(&path, 0.1, MAX_VERTICES) {
        let Some(&first) = line.pts.first() else { continue };
        let at = |p: [f32; 2]| Point::new(rect.x + p[0], rect.y + p[1]);
        // Each subpath closes, then a bridge leads to the next and back at the end: those two
        // edges cross every scanline in opposite directions, so they add no winding.
        points.extend(line.pts.iter().map(|&p| at(p)));
        points.push(at(first));
        if let Some(&start) = points.first() {
            points.push(start);
        }
    }
    // A valid path with no enclosed area clips all ink.
    Some(ClipShape::Polygon { points, even_odd })
}

/// True when the box is clipped by a `path()` or `shape()`.
pub(crate) fn has_path_clip(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.extra(PropId::ClipPath)).is_some_and(|c| {
        let c = c.trim_start();
        c.starts_with("path(") || c.starts_with("shape(")
    })
}

/// Splits on `sep` outside parentheses.
fn split_top(s: &str, sep: char) -> Vec<&str> {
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
fn length(v: &str, basis: f32) -> Option<f32> {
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

fn angle(v: &str) -> Option<f32> {
    let v = v.trim();
    let (n, k) = if let Some(n) = v.strip_suffix("deg") { (n, 1.0) } else if let Some(n) = v.strip_suffix("rad") {
        (n, 180.0 / std::f32::consts::PI)
    } else if let Some(n) = v.strip_suffix("turn") { (n, 360.0) } else { (v, 1.0) };
    n.parse::<f32>().ok().map(|n| n * k)
}

/// `shape()` arguments as SVG path data, its lengths resolved against `rect`.
fn shape_to_path(args: &str, rect: Rect) -> Option<(bool, String)> {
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
    let pair = |x: &str, y: &str| Some(format!("{} {}", length(x, w)?, length(y, h)?));
    let mut d = format!("M {}", pair(x, y)?);
    for part in &parts[1..] {
        let t = split_top(part, ' ');
        let rel = t.get(1) == Some(&"by");
        let cmd = |c: char| if rel { c.to_ascii_lowercase() } else { c };
        let s = match t.as_slice() {
            ["close"] => "Z".to_owned(),
            ["move", _, x, y] => format!("{} {}", cmd('M'), pair(x, y)?),
            ["line", _, x, y] => format!("{} {}", cmd('L'), pair(x, y)?),
            ["hline", _, x] => format!("{} {}", cmd('H'), length(x, w)?),
            ["vline", _, y] => format!("{} {}", cmd('V'), length(y, h)?),
            ["curve", _, x, y, "with", x1, y1] => format!("{} {} {}", cmd('Q'), pair(x1, y1)?, pair(x, y)?),
            ["curve", _, x, y, "with", x1, y1, "/", x2, y2] => {
                format!("{} {} {} {}", cmd('C'), pair(x1, y1)?, pair(x2, y2)?, pair(x, y)?)
            }
            ["smooth", _, x, y] => format!("{} {}", cmd('T'), pair(x, y)?),
            ["smooth", _, x, y, "with", x2, y2] => format!("{} {} {}", cmd('S'), pair(x2, y2)?, pair(x, y)?),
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
                format!("{} {rx} {ry} {rot} {} {} {}", cmd('A'), u8::from(large), u8::from(cw), pair(x, y)?)
            }
            _ => return None,
        };
        d.push(' ');
        d.push_str(&s);
    }
    Some((even_odd, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_resolve_against_the_reference_box_and_keep_both_fill_rules() {
        let rect = Rect::new(0.0, 0.0, 100.0, 50.0);
        let (eo, d) = shape_to_path("evenodd from 10px 10%, hline by 80%, vline to calc(100% - 5px), line by -2px 3px, close", rect).unwrap();
        assert!(eo);
        assert_eq!(d, "M 10 5 h 80 V 45 l -2 3 Z", "x against the width, y against the height");
        let (_, arc) = shape_to_path("from 0px 0px, arc to 10px 0px of 5px cw large rotate 0.5turn", rect).unwrap();
        assert_eq!(arc, "M 0 0 A 5 5 180 1 1 10 0");
        assert!(shape_to_path("from 0px 0px, wobble to 1px 1px", rect).is_none(), "an unknown command clips nothing");
        // Two nested squares: nonzero fills both, evenodd leaves a hole, and the bridge adds nothing.
        let ring = "M0,0h40v40h-40zM10,10h20v20h-20z";
        let mut bs = BoxStyle::default();
        let contains = |bs: &BoxStyle, p| crate::effects::shape_contains(&path_clip(bs, Rect::new(0.0, 0.0, 40.0, 40.0)).unwrap(), p);
        for (css, hole) in [(format!("path(\"{ring}\")"), false), (format!("path(evenodd, \"{ring}\")"), true)] {
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, Some(css));
            assert!(has_path_clip(&bs));
            assert_eq!(contains(&bs, Point::new(20.0, 20.0)), !hole);
            assert!(contains(&bs, Point::new(5.0, 20.0)) && !contains(&bs, Point::new(45.0, 20.0)));
        }
    }
}
