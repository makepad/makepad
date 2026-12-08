//! Ellipse clip coverage in device pixels, including affine-transformed ellipses.

use super::{intersect, pixel_bounds, Space};
use makepad_web_css::map_point;
use makepad_web_types::{CoverageMask, Point, Rect, Size};

pub(super) fn coverage_mask(view: [i32; 4], sp: Space, center: Point, radii: Size) -> CoverageMask {
    if radii.width <= 0.0 || radii.height <= 0.0 {
        return CoverageMask { bounds: [0; 4], samples: Vec::new() };
    }
    // The centre moves as a box of whole-pixel radii around it snaps, so an ellipse on a
    // box's grid lines up with that box's rounded fill; the radii themselves are not snapped,
    // so one reaching a corner (`closest-corner`) is sampled where it is, as SVG samples it.
    let (wx, wy) = (radii.width.round().max(1.0), radii.height.round().max(1.0));
    let grid = Rect::new(center.x - wx, center.y - wy, 2.0 * wx, 2.0 * wy);
    let snapped = sp.snapped_local(grid);
    let c = map_point(sp.m, Point::new(snapped.x + 0.5 * snapped.width, snapped.y + 0.5 * snapped.height));
    let rx = (sp.m[0] * radii.width).hypot(sp.m[2] * radii.height);
    let ry = (sp.m[1] * radii.width).hypot(sp.m[3] * radii.height);
    let bounds = intersect(view, pixel_bounds(Rect::new(c.x - rx, c.y - ry, 2.0 * rx, 2.0 * ry), 0.0));
    let [l, t, r, b] = bounds;
    // Columns of the device-to-unit-circle map. The gradient of F = u² + v² - 1
    // measures how fast F varies over a device pixel. Bound the quadratic remainder
    // too: the gradient at the centre of even a subpixel ellipse is zero.
    let (ux, uy) = (sp.inv[0] / radii.width, sp.inv[2] / radii.width);
    let (vx, vy) = (sp.inv[1] / radii.height, sp.inv[3] / radii.height);
    let curvature = 0.25 * ((ux.abs() + uy.abs()).powi(2) + (vx.abs() + vy.abs()).powi(2));
    let mut samples = Vec::with_capacity((r - l) as usize * (b - t) as usize);
    for y in t..b {
        let dy = y as f32 + 0.5 - c.y;
        for x in l..r {
            let dx = x as f32 + 0.5 - c.x;
            let (u, v) = (ux * dx + uy * dy, vx * dx + vy * dy);
            let f = u * u + v * v - 1.0;
            let (gx, gy) = (2.0 * (u * ux + v * vx), 2.0 * (u * uy + v * vy));
            // Compare F / |grad F| to the edge band without dividing or taking a square root.
            let band_squared = 2.25 * (gx * gx + gy * gy);
            let n = if f > 0.0 && f * f > band_squared {
                0
            } else if f + curvature < 0.0 && (f + curvature).powi(2) > band_squared {
                16
            } else {
                let mut n = 0;
                for sy in [-0.375, -0.125, 0.125, 0.375] {
                    for sx in [-0.375, -0.125, 0.125, 0.375] {
                        n += u8::from((u + ux * sx + uy * sy).powi(2) + (v + vx * sx + vy * sy).powi(2) <= 1.0);
                    }
                }
                n
            };
            samples.push(n);
        }
    }
    CoverageMask { bounds, samples }
}
