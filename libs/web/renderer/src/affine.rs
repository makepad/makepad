//! Two-dimensional affine transforms for display-list painting.

use crate::wt;
use makepad_widgets::{vec4, Vec4f};

/// A 2D affine map: `x' = a x + c y + tx`, `y' = b x + d y + ty`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub tx: f32,
    pub ty: f32,
}

/// A row-major affine transform of straight sRGB and alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ColorMatrix(pub [f32; 20]);

impl ColorMatrix {
    /// Apply `inner` before this matrix, including both bias columns.
    pub fn then_inner(&self, inner: &Self) -> Self {
        Self(std::array::from_fn(|i| {
            let (row, col) = (i / 5 * 5, i % 5);
            let mut value = if col == 4 { self.0[row + 4] } else { 0.0 };
            for k in 0..4 {
                value += self.0[row + k] * inner.0[k * 5 + col];
            }
            value
        }))
    }

    pub fn shader_rows(&self) -> [Vec4f; 5] {
        let m = &self.0;
        let row = |i: usize| vec4(m[i], m[i + 1], m[i + 2], m[i + 3]);
        [row(0), row(5), row(10), row(15), vec4(m[4], m[9], m[14], m[19])]
    }

    pub fn apply(&self, color: Vec4f) -> Vec4f {
        let [r, g, b, a, bias] = self.shader_rows();
        let channel = |row: Vec4f, offset: f32| (row.dot(color) + offset).clamp(0.0, 1.0);
        vec4(channel(r, bias.x), channel(g, bias.y), channel(b, bias.z), channel(a, bias.w))
    }
}

impl Affine {
    pub const IDENTITY: Affine = Affine { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: 0.0, ty: 0.0 };

    pub fn from_array(m: [f32; 6]) -> Affine {
        Affine { a: m[0], b: m[1], c: m[2], d: m[3], tx: m[4], ty: m[5] }
    }

    /// `[a, b, c, d, tx, ty]`, as `from_array` takes it.
    pub fn to_array(&self) -> [f32; 6] {
        [self.a, self.b, self.c, self.d, self.tx, self.ty]
    }

    pub fn translation(x: f32, y: f32) -> Affine {
        Affine { tx: x, ty: y, ..Affine::IDENTITY }
    }

    /// The map that applies `inner` first and `self` after it.
    pub fn then_inner(&self, inner: &Affine) -> Affine {
        Affine {
            a: self.a * inner.a + self.c * inner.b,
            b: self.b * inner.a + self.d * inner.b,
            c: self.a * inner.c + self.c * inner.d,
            d: self.b * inner.c + self.d * inner.d,
            tx: self.a * inner.tx + self.c * inner.ty + self.tx,
            ty: self.b * inner.tx + self.d * inner.ty + self.ty,
        }
    }

    pub fn is_finite(&self) -> bool {
        [self.a, self.b, self.c, self.d, self.tx, self.ty].iter().all(|v| v.is_finite())
    }

    /// Whether rectangles stay rectangles: no rotation and no skew.
    pub fn is_axis_aligned(&self) -> bool {
        self.b.abs() <= 1e-6 && self.c.abs() <= 1e-6
    }

    /// The factor lengths grow by (the square root of the area factor).
    pub fn scale(&self) -> f32 {
        (self.a * self.d - self.b * self.c).abs().sqrt()
    }

    pub fn map_point(&self, p: wt::Point) -> wt::Point {
        wt::Point { x: self.a * p.x + self.c * p.y + self.tx, y: self.b * p.x + self.d * p.y + self.ty }
    }

    /// The bounding box of `r` after the map.
    pub fn map_bounds(&self, r: wt::Rect) -> wt::Rect {
        let corners = [
            self.map_point(wt::Point { x: r.x, y: r.y }),
            self.map_point(wt::Point { x: r.x + r.width, y: r.y }),
            self.map_point(wt::Point { x: r.x, y: r.y + r.height }),
            self.map_point(wt::Point { x: r.x + r.width, y: r.y + r.height }),
        ];
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in corners {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        wt::Rect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
    }

    pub fn is_singular(&self) -> bool {
        !self.is_finite() || (self.a * self.d - self.b * self.c).abs() <= 1e-6
    }

    pub fn scale_axes(&self) -> (f32, f32) {
        (self.a.hypot(self.b), self.c.hypot(self.d))
    }

    pub fn invert(&self) -> Option<Affine> {
        if self.is_singular() { return None; }
        let det = self.a * self.d - self.b * self.c;
        Some(Affine {
            a: self.d / det, b: -self.b / det, c: -self.c / det, d: self.a / det,
            tx: (self.c * self.ty - self.d * self.tx) / det,
            ty: (self.b * self.tx - self.a * self.ty) / det,
        })
    }

    pub(crate) fn raster_scale(&self) -> f32 { self.scale().clamp(0.1, 8.0) }

    pub(crate) fn normalized_axes(&self, scale: f32) -> Vec4f {
        vec4(self.a / scale, self.b / scale, self.c / scale, self.d / scale)
    }

}
