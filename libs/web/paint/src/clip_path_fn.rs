#![forbid(unsafe_code)]
//! Emit clips using the same shape geometry as float layout.

use makepad_web_css::{BoxStyle, PropId};
use makepad_web_layout::shape_geometry::{path_data, rounded_polygon, rounded_rectangle, scaled_path_polygon};
pub(crate) use makepad_web_layout::shape_geometry::{css_clip, path_contours, path_polygon};
use makepad_web_types::{BorderRadii, ClipShape, DisplayItem, Point, Rect};

/// The `path()` or `shape()` of a box as a polygon over its reference box `rect`.
pub(crate) fn path_clip(bs: &BoxStyle, rect: Rect, zoom: f32) -> Option<ClipShape> {
    let css = bs.ext.as_deref()?.extra(PropId::ClipPath)?.trim();
    // A `<geometry-box>` after the function names the reference box `rect` already is.
    let css = css.rsplit_once(')').map_or(css, |(f, _)| &css[..f.len() + 1]);
    // Computed path strings retain CSS pixels. Resolve percentages against
    // the unzoomed box before scaling both kinds of coordinates together.
    let basis = Rect::new(0., 0., rect.width / zoom, rect.height / zoom);
    if let Some((even_odd, data)) = path_data(css, basis) {
        // A valid path with no enclosed area clips all ink.
        return Some(ClipShape::Polygon { points: scaled_path_polygon(&data, Point::new(rect.x, rect.y), zoom), even_odd });
    }
    css_clip(css, rect)
}

/// True when the box is clipped by a `path()` or `shape()`.
pub(crate) fn has_path_clip(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.extra(PropId::ClipPath)).is_some_and(|c| {
        let c = c.trim_start();
        c.starts_with("path(") || c.starts_with("shape(") || c.starts_with("circle(") || c.starts_with("ellipse(")
            || c.starts_with("polygon(")
    })
}

/// A `polygon()` with rounded corners, which the computed `ClipPath::Polygon` does not carry.
/// An axis-aligned rectangle rounds to the same rounded rectangle a `border-radius` clips to.
pub(crate) fn rounded_polygon_clip(bs: &BoxStyle, rect: Rect) -> Option<DisplayItem> {
    let css = bs.ext.as_deref()?.extra(PropId::ClipPath)?.trim();
    let css = css.rsplit_once(')').map_or(css, |(f, _)| &css[..f.len() + 1]);
    let shape = rounded_polygon(css, rect)?;
    if let Some((r, radius)) = rounded_rectangle(css, rect) {
        return Some(DisplayItem::PushClip { rect: r, radii: BorderRadii::all(radius) });
    }
    Some(DisplayItem::push_clip_shape(shape))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_layout::shape_geometry::shape_to_path;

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
        let contains = |bs: &BoxStyle, p| crate::effects::shape_contains(&path_clip(bs, Rect::new(0.0, 0.0, 40.0, 40.0), 1.).unwrap(), p);
        for (css, hole) in [(format!("path(\"{ring}\")"), false), (format!("path(evenodd, \"{ring}\")"), true)] {
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, Some(css));
            assert!(has_path_clip(&bs));
            assert_eq!(contains(&bs, Point::new(20.0, 20.0)), !hole);
            assert!(contains(&bs, Point::new(5.0, 20.0)) && !contains(&bs, Point::new(45.0, 20.0)));
        }
    }

    #[test]
    fn zoom_scales_path_lengths_once_and_preserves_the_reference_origin() {
        let mut bs = BoxStyle::default();
        let rect = Rect::new(17., 11., 160., 120.);
        for css in ["path(\"M 0 0 H 40 V 30 H 0 Z\")", "shape(from 0px 0px, hline to 50%, vline to 30px, hline to 0px, close)"] {
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, Some(css.into()));
            let shape = path_clip(&bs, rect, 2.).unwrap();
            let inside = |x, y| crate::effects::shape_contains(&shape, Point::new(x, y));
            assert!(inside(18., 12.) && inside(96., 70.), "{css}");
            assert!(!inside(98., 70.) && !inside(96., 72.), "{css}");
        }
    }

    #[test]
    fn a_rounded_polygon_rounds_its_corners_and_a_rectangle_is_an_exact_rounded_clip() {
        let rect = Rect::new(0.0, 0.0, 100.0, 50.0);
        let clip = |css: &str| {
            let mut bs = BoxStyle::default();
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, Some(css.into()));
            assert!(has_path_clip(&bs), "{css} is clipped as a shape");
            rounded_polygon_clip(&bs, rect)
        };
        match clip("polygon(round 10px, 0px 0px, 100% 0px, 100% 100%, 0px 100%)") {
            Some(DisplayItem::PushClip { rect: r, radii }) => {
                assert_eq!((r, radii.tl, radii.br), (rect, 10.0, 10.0), "four axis-aligned corners clip as a rounded rect")
            }
            other => panic!("rounded rectangle: {other:?}"),
        }
        match clip("polygon(round 10px, 0px 0px, 100px 0px, 0px 50px)") {
            Some(DisplayItem::PushClipShape(shape)) => {
                let inside = |x, y| crate::effects::shape_contains(&shape, Point::new(x, y));
                assert!(!inside(0.5, 0.5), "the corner itself is cut by its arc");
                assert!(inside(20.0, 10.0), "the middle of the triangle stays");
            }
            other => panic!("rounded triangle: {other:?}"),
        }
        assert!(clip("polygon(0px 0px, 100px 0px, 0px 50px)").is_none(), "a polygon without `round` keeps the plain polygon clip");
    }

    #[test]
    fn clip_path_closest_farthest_corner_and_shape_relative_control_points() {
        let rect = Rect::new(0.0, 0.0, 100.0, 50.0);
        let radial = |css: &str| {
            let mut bs = BoxStyle::default();
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, Some(css.into()));
            assert!(has_path_clip(&bs), "{css} is clipped as a shape");
            match path_clip(&bs, rect, 1.) {
                Some(ClipShape::Ellipse { center, radii }) => (center, radii.width, radii.height),
                other => panic!("{css}: {other:?}"),
            }
        };
        let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
        let (c, rx, ry) = radial("circle(closest-corner at 20px 10px)");
        assert!(c == Point::new(20.0, 10.0) && close(rx, 500f32.sqrt()) && rx == ry, "closest corner is the top left: {rx}");
        let (_, rx, _) = radial("circle(farthest-corner at 20px 10px)");
        assert!(close(rx, 80f32.hypot(40.0)), "farthest corner is the bottom right: {rx}");
        let (_, rx, ry) = radial("ellipse(closest-side farthest-side at 20px 10px)");
        assert_eq!((rx, ry), (20.0, 40.0), "sides resolve per axis");
        let (c, rx, _) = radial("circle(10% at 50% 50%)");
        assert!(c == Point::new(50.0, 25.0) && close(rx, 100f32.hypot(50.0) / std::f32::consts::SQRT_2 * 0.1),
            "a circle's percentage is of the normalized diagonal");

        let (_, d) = shape_to_path("from 10px 10px, curve by 20px 0px with 10px -10px, \
            curve to 90px 40px with 0px 0px from end / 10% 20% from origin, smooth by 5px 5px with -5px 0px from end, close", rect).unwrap();
        assert_eq!(d, "M 10 10 Q 20 0 30 10 C 90 40 10 10 90 40 S 90 45 95 45 Z",
            "a relative curve's control point is from its start by default; `from end` and `from origin` anchor it elsewhere");
        let (_, d) = shape_to_path("from center top, line to right bottom, hline to x-start, vline by 50%, close", rect).unwrap();
        assert_eq!(d, "M 50 0 L 100 50 H 0 v 25 Z", "position keywords resolve against the reference box");
        assert!(shape_to_path("from 0px 0px, curve to 1px 1px with 0px 0px from nowhere", rect).is_none(), "an unknown anchor clips nothing");
    }
}
