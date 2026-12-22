//! The ray side of a walk: slab constants and the watertight triangle test.

use crate::tree::FlatNode;
use makepad_draw::*;

/// Triangle vertices, ready for intersection.
#[derive(Clone, Debug)]
pub struct Tri {
    pub v0: Vec3f,
    pub v1: Vec3f,
    pub v2: Vec3f,
}

/// Per-ray constants for Woop's watertight ray/triangle test.
#[derive(Clone, Copy, Debug)]
pub struct RayPrep {
    pub ro: Vec3f,
    pub rd: Vec3f,
    pub inv: Vec3f,
    /// Unit masks selecting the shear axes (kx, ky, kz) by dot product —
    /// the shader has no dynamic vector index, so the CPU twin does it the
    /// same way.
    pub mx: Vec3f,
    pub my: Vec3f,
    pub mz: Vec3f,
    pub sx: f32,
    pub sy: f32,
    pub sz: f32,
}

impl RayPrep {
    pub fn new(ro: Vec3f, rd: Vec3f) -> Self {
        // Zero components: nudge only the reciprocal used by slabs. Keep the
        // actual direction for Woop's shear so the geometric ray is unchanged.
        let fix = |c: f32| if c.abs() < 1.0e-9 { if c < 0.0 { -1.0e-9 } else { 1.0e-9 } } else { c };
        let safe_rd = vec3f(fix(rd.x), fix(rd.y), fix(rd.z));
        let ax = rd.x.abs();
        let ay = rd.y.abs();
        let az = rd.z.abs();
        let (mx, my, mz) = if az >= ax && az >= ay {
            (vec3f(1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0), vec3f(0.0, 0.0, 1.0))
        } else if ax >= ay {
            (vec3f(0.0, 1.0, 0.0), vec3f(0.0, 0.0, 1.0), vec3f(1.0, 0.0, 0.0))
        } else {
            (vec3f(0.0, 0.0, 1.0), vec3f(1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0))
        };
        let dz = rd.dot(mz);
        Self {
            ro,
            rd,
            inv: vec3f(1.0 / safe_rd.x, 1.0 / safe_rd.y, 1.0 / safe_rd.z),
            mx,
            my,
            mz,
            sx: rd.dot(mx) / dz,
            sy: rd.dot(my) / dz,
            sz: 1.0 / dz,
        }
    }

    /// Woop et al. 2013, "Watertight Ray/Triangle Intersection". Returns
    /// (t, u, v, front) or None. Two-sided; `front` is true when the
    /// triangle's geometric normal faces the ray origin (`det * sz > 0`:
    /// `det` carries the projected winding along the dominant axis and `sz`
    /// its sign relative to the ray, so the product is the facing — the GPU
    /// twin computes the identical product).
    #[inline]
    pub fn intersect(&self, tri: &Tri, tmax: f32) -> Option<(f32, f32, f32, bool)> {
        let a = tri.v0 - self.ro;
        let b = tri.v1 - self.ro;
        let c = tri.v2 - self.ro;
        let (az, bz, cz) = (a.dot(self.mz), b.dot(self.mz), c.dot(self.mz));
        let ax = a.dot(self.mx) - self.sx * az;
        let ay = a.dot(self.my) - self.sy * az;
        let bx = b.dot(self.mx) - self.sx * bz;
        let by = b.dot(self.my) - self.sy * bz;
        let cx = c.dot(self.mx) - self.sx * cz;
        let cy = c.dot(self.my) - self.sy * cz;
        let u = cx * by - cy * bx;
        let v = ax * cy - ay * cx;
        let w = bx * ay - by * ax;
        if (u < 0.0 || v < 0.0 || w < 0.0) && (u > 0.0 || v > 0.0 || w > 0.0) {
            return None;
        }
        let det = u + v + w;
        if det == 0.0 {
            return None;
        }
        let t = (u * self.sz * az + v * self.sz * bz + w * self.sz * cz) / det;
        if t <= 0.0 || t > tmax {
            return None;
        }
        Some((t, v / det, w / det, det * self.sz > 0.0))
    }

    /// Whether the ray meets a node's box within `tmin..=limit`.
    #[inline]
    pub fn meets_node(&self, nd: &FlatNode, tmin: f32, limit: f32) -> bool {
        let t0x = (nd.min[0] - self.ro.x) * self.inv.x;
        let t1x = (nd.max[0] - self.ro.x) * self.inv.x;
        let t0y = (nd.min[1] - self.ro.y) * self.inv.y;
        let t1y = (nd.max[1] - self.ro.y) * self.inv.y;
        let t0z = (nd.min[2] - self.ro.z) * self.inv.z;
        let t1z = (nd.max[2] - self.ro.z) * self.inv.z;
        let near = t0x.min(t1x).max(t0y.min(t1y)).max(t0z.min(t1z).max(tmin));
        let mut far = t0x
            .max(t1x)
            .min(t0y.max(t1y))
            .min(t0z.max(t1z).min(limit));
        // Conservative WBW slab expansion: 2*gamma(3), rounded up.
        if far >= 0.0 {
            far *= 1.000_000_72;
        }
        near <= far
    }
}
