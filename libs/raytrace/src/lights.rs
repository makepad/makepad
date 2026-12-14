//! Analytical studio & physical lights (rectangular softboxes with spherical-rectangle
//! solid-angle sampling, circular beauty dishes, sphere/point lights, spotlights, and
//! distant lights) plus a compact BVH-style spatial Light Tree (Conty Estevez & Kulla 2018)
//! for O(log N) importance sampling with exact root-to-leaf MIS PDF evaluation.
//!
//! All layouts pack into flat `f32` texels mirrored identically in `gpu.rs`.

use crate::pack::DataTex;
use makepad_draw::*;
use std::f32::consts::{PI, TAU};

/// Packed texels per analytical light in `PackedLights::light_tex`.
pub(crate) const LIGHT_ROWS: usize = 6;
/// Packed texels per spatial Light Tree node in `PackedLights::tree_tex`.
pub(crate) const LIGHT_TREE_ROWS: usize = 4;

/// Numeric light kind codes shared with the GPU shader.
pub(crate) const LIGHT_KIND_RECT: f32 = 0.0;
pub(crate) const LIGHT_KIND_DISC: f32 = 1.0;
pub(crate) const LIGHT_KIND_SPHERE: f32 = 2.0;
pub(crate) const LIGHT_KIND_SPOT: f32 = 3.0;
pub(crate) const LIGHT_KIND_DISTANT: f32 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub enum LightKind {
    /// Physical rectangular softbox / scrim centred at `position`.
    /// `u_axis` and `v_axis` are full-width and full-height edge vectors;
    /// emission faces along `normalize(u_axis × v_axis)`.
    Rect {
        position: Vec3f,
        u_axis: Vec3f,
        v_axis: Vec3f,
    },
    /// Circular disc softbox / beauty dish centred at `position`, facing `normal`.
    Disc {
        position: Vec3f,
        normal: Vec3f,
        radius: f32,
    },
    /// Spherical area light (`radius > 0`) or delta point light (`radius == 0`).
    Sphere {
        position: Vec3f,
        radius: f32,
    },
    /// Directional cone spotlight at `position` pointing along unit `direction`.
    Spot {
        position: Vec3f,
        direction: Vec3f,
        radius: f32,
        /// Full outer cone angle in radians.
        outer_angle: f32,
        /// Soft penumbra fraction in `[0, 1]` (`0` = hard edge, `1` = smooth across full cone).
        blend: f32,
    },
    /// Distant directional light arriving FROM unit `direction` with angular half-angle `angular_radius`.
    Distant {
        direction: Vec3f,
        angular_radius: f32,
    },
}

/// One analytical physical light source in a scene.
#[derive(Clone, Debug, PartialEq)]
pub struct Light {
    pub kind: LightKind,
    /// Linear RGB colour.
    pub color: [f32; 3],
    /// Radiance (area / distant) or radiant intensity (point / spot) multiplier.
    pub intensity: f32,
    /// Beam collimation angle in radians (`PI` = full Lambertian hemisphere; smaller values
    /// act like a studio egg-crate / barn-door modifier on `Rect` and `Disc` lights).
    pub spread: f32,
    /// Emit from both faces of `Rect` / `Disc` lights.
    pub two_sided: bool,
    /// Whether primary camera rays see this light directly.
    pub visible_to_camera: bool,
    /// Whether glossy / indirect BSDF rays intersect this light.
    pub visible_to_glossy: bool,
}

impl Default for Light {
    fn default() -> Self {
        Self {
            kind: LightKind::Sphere { position: vec3f(0.0, 2.0, 0.0), radius: 0.1 },
            color: [1.0, 1.0, 1.0],
            intensity: 10.0,
            spread: PI,
            two_sided: false,
            visible_to_camera: false,
            visible_to_glossy: true,
        }
    }
}

impl Light {
    /// Construct a rectangular studio softbox at `position` aimed at `target` with size `(width, height)`.
    pub fn rect_aimed(
        position: Vec3f,
        target: Vec3f,
        world_up: Vec3f,
        width: f32,
        height: f32,
        color: [f32; 3],
        intensity: f32,
    ) -> Self {
        let dir = (target - position).normalize();
        let mut right = Vec3f::cross(dir, world_up);
        if right.length() < 1.0e-5 {
            right = Vec3f::cross(dir, vec3f(1.0, 0.0, 0.0));
        }
        let right = right.normalize();
        let up = Vec3f::cross(right, dir).normalize();
        // u × v = (right * w) × (-up * h) = (right × -up) = dir (points toward target!)
        // Wait: right = dir × world_up, up = right × dir, so up × right = dir!
        Self {
            kind: LightKind::Rect {
                position,
                u_axis: up * height,
                v_axis: right * width,
            },
            color,
            intensity,
            spread: PI,
            two_sided: false,
            visible_to_camera: false,
            visible_to_glossy: true,
        }
    }

    /// Construct a circular studio beauty dish at `position` aimed at `target`.
    pub fn disc_aimed(
        position: Vec3f,
        target: Vec3f,
        radius: f32,
        color: [f32; 3],
        intensity: f32,
    ) -> Self {
        Self {
            kind: LightKind::Disc {
                position,
                normal: (target - position).normalize(),
                radius: radius.max(1.0e-4),
            },
            color,
            intensity,
            spread: PI,
            two_sided: false,
            visible_to_camera: false,
            visible_to_glossy: true,
        }
    }

    /// Construct a spherical / point studio light.
    pub fn sphere(position: Vec3f, radius: f32, color: [f32; 3], intensity: f32) -> Self {
        Self {
            kind: LightKind::Sphere { position, radius: radius.max(0.0) },
            color,
            intensity,
            ..Default::default()
        }
    }

    /// Construct a cone spotlight at `position` aimed at `target`.
    pub fn spot(
        position: Vec3f,
        target: Vec3f,
        radius: f32,
        outer_angle_rad: f32,
        blend: f32,
        color: [f32; 3],
        intensity: f32,
    ) -> Self {
        Self {
            kind: LightKind::Spot {
                position,
                direction: (target - position).normalize(),
                radius: radius.max(0.0),
                outer_angle: outer_angle_rad.clamp(0.02, PI - 0.02),
                blend: blend.clamp(0.0, 1.0),
            },
            color,
            intensity,
            ..Default::default()
        }
    }

    /// Construct a distant directional light arriving from `direction`.
    pub fn distant(direction: Vec3f, angular_radius_rad: f32, color: [f32; 3], intensity: f32) -> Self {
        Self {
            kind: LightKind::Distant {
                direction: direction.normalize(),
                angular_radius: angular_radius_rad.clamp(1.0e-4, 0.5),
            },
            color,
            intensity,
            ..Default::default()
        }
    }
}

/// Precomputed rebased light record used by both CPU and GPU integrators.
#[derive(Clone, Copy, Debug)]
pub struct PackedLight {
    pub kind: f32,
    pub pos: Vec3f,
    pub u: Vec3f,
    pub v: Vec3f,
    pub normal: Vec3f,
    pub radiance: Vec3f,
    pub area: f32,
    /// Spread cosine half-angle (for Rect/Disc) or cos(outer/2) (for Spot) or cos(ang_rad) (for Distant).
    pub param0: f32,
    /// Spread scale (1 / (1 - cos_spread)) or cos(inner/2) (for Spot) or radius (for Disc/Sphere/Spot).
    pub param1: f32,
    /// Radius (for Spot/Sphere/Disc) or 0.
    pub radius: f32,
    /// Bitmask: bit 0 = two_sided, bit 1 = visible_to_camera, bit 2 = visible_to_glossy.
    pub flags: u32,
    /// Total radiant power estimate for Light Tree weighting.
    pub power: f32,
    /// Root-to-leaf bit trail in the spatial Light Tree (LSB = root decision, 0 = left, 1 = right).
    pub tree_trail: u32,
    /// Depth of this light in the spatial Light Tree.
    pub tree_depth: u32,
}

impl PackedLight {
    pub fn two_sided(&self) -> bool { (self.flags & 1) != 0 }
    pub fn visible_to_camera(&self) -> bool { (self.flags & 2) != 0 }
    pub fn visible_to_glossy(&self) -> bool { (self.flags & 4) != 0 }

    fn bounds(&self, scene_scale: f32) -> (Vec3f, Vec3f) {
        match self.kind as u32 {
            0 => {
                // Rect: 4 corners around pos
                let hu = self.u * 0.5;
                let hv = self.v * 0.5;
                let corners = [
                    self.pos - hu - hv,
                    self.pos + hu - hv,
                    self.pos + hu + hv,
                    self.pos - hu + hv,
                ];
                let mut lo = corners[0];
                let mut hi = corners[0];
                for c in corners {
                    lo = vec3f(lo.x.min(c.x), lo.y.min(c.y), lo.z.min(c.z));
                    hi = vec3f(hi.x.max(c.x), hi.y.max(c.y), hi.z.max(c.z));
                }
                (lo, hi)
            }
            1 | 2 | 3 => {
                let r = self.radius.max(1.0e-4);
                let ext = vec3f(r, r, r);
                (self.pos - ext, self.pos + ext)
            }
            _ => {
                let s = scene_scale.max(1.0);
                (vec3f(-s, -s, -s), vec3f(s, s, s))
            }
        }
    }

    fn cone(&self) -> (Vec3f, f32) {
        match self.kind as u32 {
            0 | 1 => {
                if self.two_sided() {
                    (vec3f(0.0, 1.0, 0.0), -1.0)
                } else {
                    (self.normal, 0.0)
                }
            }
            3 => (self.normal, self.param0),
            _ => (vec3f(0.0, 1.0, 0.0), -1.0),
        }
    }
}

/// One node in the compact spatial Light Tree.
#[derive(Clone, Copy, Debug)]
pub struct LightTreeNode {
    pub bmin: Vec3f,
    pub bmax: Vec3f,
    pub axis: Vec3f,
    /// `cos(theta_o)` of the emitter orientation cone (`-1` = omnidirectional).
    pub cos_o: f32,
    pub energy: f32,
    /// For interior nodes: `left >= 0`, `right >= 0`. For leaves: `left = -1 - light_index`.
    pub left: i32,
    pub right: i32,
}

/// Packed analytical lights + spatial Light Tree ready for CPU & GPU traversal.
#[derive(Clone, Debug, Default)]
pub struct PackedLights {
    pub lights: Vec<PackedLight>,
    pub tree: Vec<LightTreeNode>,
    pub light_tex: DataTex,
    pub tree_tex: DataTex,
    pub total_power: f32,
}

impl PackedLights {
    pub fn build(lights: &[Light], origin: Vec3f, scene_scale: f32) -> Self {
        if lights.is_empty() {
            return Self {
                lights: Vec::new(),
                tree: Vec::new(),
                light_tex: DataTex::from_texels(vec![0.0; 4]),
                tree_tex: DataTex::from_texels(vec![0.0; 4]),
                total_power: 0.0,
            };
        }
        let mut packed = Vec::with_capacity(lights.len());
        for l in lights {
            let rad = vec3f(
                (l.color[0] * l.intensity).max(0.0),
                (l.color[1] * l.intensity).max(0.0),
                (l.color[2] * l.intensity).max(0.0),
            );
            let lum = 0.2126 * rad.x + 0.7152 * rad.y + 0.0722 * rad.z;
            if lum <= 0.0 {
                continue;
            }
            let flags = u32::from(l.two_sided)
                | (u32::from(l.visible_to_camera) << 1)
                | (u32::from(l.visible_to_glossy) << 2);
            let spread_half = (l.spread.clamp(0.02, PI) * 0.5).clamp(0.01, PI * 0.5);
            let cos_spread = spread_half.cos().max(0.0);
            let inv_spread = if cos_spread > 1.0e-5 { 1.0 / (1.0 - cos_spread).max(1.0e-4) } else { 0.0 };

            let rec = match l.kind {
                LightKind::Rect { position, u_axis, v_axis } => {
                    let cr = Vec3f::cross(u_axis, v_axis);
                    let area = cr.length();
                    if area <= 1.0e-10 {
                        continue;
                    }
                    let normal = cr / area;
                    let sides = if l.two_sided { 2.0 } else { 1.0 };
                    PackedLight {
                        kind: LIGHT_KIND_RECT,
                        pos: position - origin,
                        u: u_axis,
                        v: v_axis,
                        normal,
                        radiance: rad,
                        area,
                        param0: cos_spread,
                        param1: inv_spread,
                        radius: 0.0,
                        flags,
                        power: lum * area * PI * sides,
                        tree_trail: 0,
                        tree_depth: 0,
                    }
                }
                LightKind::Disc { position, normal, radius } => {
                    let r = radius.max(1.0e-4);
                    let area = PI * r * r;
                    let n = if normal.length() > 0.0 { normal.normalize() } else { vec3f(0.0, 0.0, -1.0) };
                    let sides = if l.two_sided { 2.0 } else { 1.0 };
                    PackedLight {
                        kind: LIGHT_KIND_DISC,
                        pos: position - origin,
                        u: Vec3f::default(),
                        v: Vec3f::default(),
                        normal: n,
                        radiance: rad,
                        area,
                        param0: cos_spread,
                        param1: inv_spread,
                        radius: r,
                        flags,
                        power: lum * area * PI * sides,
                        tree_trail: 0,
                        tree_depth: 0,
                    }
                }
                LightKind::Sphere { position, radius } => {
                    let r = radius.max(0.0);
                    let area = if r > 0.0 { 4.0 * PI * r * r } else { 1.0 };
                    let power = if r > 0.0 { lum * area * PI } else { lum * 4.0 * PI };
                    PackedLight {
                        kind: LIGHT_KIND_SPHERE,
                        pos: position - origin,
                        u: Vec3f::default(),
                        v: Vec3f::default(),
                        normal: vec3f(0.0, 1.0, 0.0),
                        radiance: rad,
                        area,
                        param0: 0.0,
                        param1: 0.0,
                        radius: r,
                        flags,
                        power,
                        tree_trail: 0,
                        tree_depth: 0,
                    }
                }
                LightKind::Spot { position, direction, radius, outer_angle, blend } => {
                    let d = if direction.length() > 0.0 { direction.normalize() } else { vec3f(0.0, 0.0, -1.0) };
                    let half_outer = (outer_angle.clamp(0.02, PI - 0.02) * 0.5).clamp(0.01, PI * 0.5 - 0.01);
                    let half_inner = half_outer * (1.0 - blend.clamp(0.0, 1.0));
                    let cos_outer = half_outer.cos();
                    let cos_inner = half_inner.cos().max(cos_outer + 1.0e-4);
                    let omega = TAU * (1.0 - cos_outer);
                    PackedLight {
                        kind: LIGHT_KIND_SPOT,
                        pos: position - origin,
                        u: Vec3f::default(),
                        v: Vec3f::default(),
                        normal: d,
                        radiance: rad,
                        area: (PI * radius.max(0.0).powi(2)).max(1.0e-6),
                        param0: cos_outer,
                        param1: cos_inner,
                        radius: radius.max(0.0),
                        flags,
                        power: lum * omega.max(0.1),
                        tree_trail: 0,
                        tree_depth: 0,
                    }
                }
                LightKind::Distant { direction, angular_radius } => {
                    let d = if direction.length() > 0.0 { direction.normalize() } else { vec3f(0.0, 0.0, 1.0) };
                    let cos_a = angular_radius.clamp(1.0e-4, 0.5).cos();
                    let omega = TAU * (1.0 - cos_a);
                    let scene_area = (scene_scale * scene_scale).max(1.0);
                    PackedLight {
                        kind: LIGHT_KIND_DISTANT,
                        pos: Vec3f::default(),
                        u: Vec3f::default(),
                        v: Vec3f::default(),
                        normal: d,
                        radiance: rad,
                        area: omega,
                        param0: cos_a,
                        param1: 1.0 / omega.max(1.0e-9),
                        radius: 0.0,
                        flags,
                        power: lum * omega * scene_area,
                        tree_trail: 0,
                        tree_depth: 0,
                    }
                }
            };
            packed.push(rec);
        }

        if packed.is_empty() {
            return Self {
                lights: Vec::new(),
                tree: Vec::new(),
                light_tex: DataTex::from_texels(vec![0.0; 4]),
                tree_tex: DataTex::from_texels(vec![0.0; 4]),
                total_power: 0.0,
            };
        }

        let total_power: f32 = packed.iter().map(|l| l.power).sum();
        let mut indices: Vec<usize> = (0..packed.len()).collect();
        let mut tree = Vec::with_capacity(packed.len() * 2);
        build_tree(&mut packed, &mut indices, scene_scale, &mut tree, 0, 0);

        // Pack lights into DataTex (`LIGHT_ROWS = 6` texels per light):
        // T0: (pos.xyz, kind)
        // T1: (u.xyz, area)
        // T2: (v.xyz, radius)
        // T3: (normal.xyz, param0)
        // T4: (radiance.xyz, param1)
        // T5: (flags, tree_trail, tree_depth, power)
        let mut ldata = Vec::with_capacity(packed.len() * LIGHT_ROWS * 4);
        for l in &packed {
            ldata.extend([l.pos.x, l.pos.y, l.pos.z, l.kind]);
            ldata.extend([l.u.x, l.u.y, l.u.z, l.area]);
            ldata.extend([l.v.x, l.v.y, l.v.z, l.radius]);
            ldata.extend([l.normal.x, l.normal.y, l.normal.z, l.param0]);
            ldata.extend([l.radiance.x, l.radiance.y, l.radiance.z, l.param1]);
            ldata.extend([l.flags as f32, l.tree_trail as f32, l.tree_depth as f32, l.power]);
        }

        // Pack tree nodes (`LIGHT_TREE_ROWS = 4` texels per node):
        // N0: (bmin.xyz, energy)
        // N1: (bmax.xyz, cos_o)
        // N2: (axis.xyz, left as f32)
        // N3: (right as f32, 0.0, 0.0, 0.0)
        let mut tdata = Vec::with_capacity(tree.len() * LIGHT_TREE_ROWS * 4);
        for n in &tree {
            tdata.extend([n.bmin.x, n.bmin.y, n.bmin.z, n.energy]);
            tdata.extend([n.bmax.x, n.bmax.y, n.bmax.z, n.cos_o]);
            tdata.extend([n.axis.x, n.axis.y, n.axis.z, n.left as f32]);
            tdata.extend([n.right as f32, 0.0, 0.0, 0.0]);
        }

        Self {
            lights: packed,
            tree,
            light_tex: DataTex::from_texels(ldata),
            tree_tex: DataTex::from_texels(tdata),
            total_power,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lights.is_empty()
    }

    /// Importance of a Light Tree node as seen from shading point `p` with normal `n`.
    #[inline]
    pub fn node_importance(node: &LightTreeNode, p: Vec3f, n: Vec3f) -> f32 {
        if node.energy <= 0.0 {
            return 0.0;
        }
        let center = (node.bmin + node.bmax) * 0.5;
        let extent = (node.bmax - node.bmin) * 0.5;
        let r2 = extent.x * extent.x + extent.y * extent.y + extent.z * extent.z;
        let to_c = center - p;
        let d2 = to_c.x * to_c.x + to_c.y * to_c.y + to_c.z * to_c.z;
        let dist_sq = d2.max(r2 * 0.25).max(1.0e-4);
        let dir = if d2 > 1.0e-8 { to_c / d2.sqrt() } else { n };
        // Conservative shading-side cosine factor (expanded by bounding sphere angle).
        let sin_u = (r2 / d2.max(r2 + 1.0e-6)).min(1.0).sqrt();
        let cos_i = (n.dot(dir) + sin_u).clamp(0.05, 1.0);
        // Conservative emitter orientation cone factor.
        let cos_e = if node.cos_o <= -0.99 {
            1.0
        } else {
            let emit_cos = (-dir).dot(node.axis) + sin_u;
            if emit_cos >= node.cos_o - 0.1 { emit_cos.clamp(0.05, 1.0) } else { 0.02 }
        };
        node.energy * cos_i * cos_e / dist_sq
    }

    /// Importance-sample one light from the spatial Light Tree at `(p, n)`.
    /// Returns `(light_index, selection_pdf)`.
    pub fn sample_tree(&self, p: Vec3f, n: Vec3f, mut u: f32) -> (usize, f32) {
        let mut idx = 0usize;
        let mut pdf = 1.0f32;
        for _ in 0..32 {
            let node = &self.tree[idx];
            if node.left < 0 {
                return ((-1 - node.left) as usize, pdf);
            }
            let li = node.left as usize;
            let ri = node.right as usize;
            let wl = Self::node_importance(&self.tree[li], p, n);
            let wr = Self::node_importance(&self.tree[ri], p, n);
            let sum = wl + wr;
            let pl = if sum > 0.0 { (wl / sum).clamp(0.02, 0.98) } else { 0.5 };
            if u < pl {
                u = (u / pl).clamp(0.0, 0.999_999_94);
                pdf *= pl;
                idx = li;
            } else {
                let pr = 1.0 - pl;
                u = ((u - pl) / pr).clamp(0.0, 0.999_999_94);
                pdf *= pr;
                idx = ri;
            }
        }
        (0, pdf)
    }

    /// Exact probability `sample_tree` chooses `light_index` from `(p, n)`, computed
    /// in O(log N) via the precomputed root-to-leaf bit trail.
    pub fn pdf_tree(&self, p: Vec3f, n: Vec3f, light_index: usize) -> f32 {
        let l = &self.lights[light_index];
        let mut idx = 0usize;
        let mut pdf = 1.0f32;
        for bit in 0..l.tree_depth {
            let node = &self.tree[idx];
            if node.left < 0 {
                break;
            }
            let li = node.left as usize;
            let ri = node.right as usize;
            let wl = Self::node_importance(&self.tree[li], p, n);
            let wr = Self::node_importance(&self.tree[ri], p, n);
            let sum = wl + wr;
            let pl = if sum > 0.0 { (wl / sum).clamp(0.02, 0.98) } else { 0.5 };
            let go_right = ((l.tree_trail >> bit) & 1) != 0;
            if go_right {
                pdf *= 1.0 - pl;
                idx = ri;
            } else {
                pdf *= pl;
                idx = li;
            }
        }
        pdf
    }
}

fn build_tree(
    lights: &mut [PackedLight],
    indices: &mut [usize],
    scene_scale: f32,
    nodes: &mut Vec<LightTreeNode>,
    trail: u32,
    depth: u32,
) -> usize {
    let my_idx = nodes.len();
    if indices.len() == 1 {
        let li = indices[0];
        let (bmin, bmax) = lights[li].bounds(scene_scale);
        let (axis, cos_o) = lights[li].cone();
        lights[li].tree_trail = trail;
        lights[li].tree_depth = depth;
        nodes.push(LightTreeNode {
            bmin,
            bmax,
            axis,
            cos_o,
            energy: lights[li].power,
            left: -1 - (li as i32),
            right: -1,
        });
        return my_idx;
    }

    // Compute bounds of centroids to pick split axis (longest axis, median split).
    let mut cmin = vec3f(f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let mut cmax = vec3f(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for &li in indices.iter() {
        let (lo, hi) = lights[li].bounds(scene_scale);
        let c = (lo + hi) * 0.5;
        cmin = vec3f(cmin.x.min(c.x), cmin.y.min(c.y), cmin.z.min(c.z));
        cmax = vec3f(cmax.x.max(c.x), cmax.y.max(c.y), cmax.z.max(c.z));
    }
    let ext = cmax - cmin;
    let axis = if ext.x >= ext.y && ext.x >= ext.z { 0 } else if ext.y >= ext.z { 1 } else { 2 };
    indices.sort_by(|&a, &b| {
        let ca = {
            let (lo, hi) = lights[a].bounds(scene_scale);
            let c = (lo + hi) * 0.5;
            match axis { 0 => c.x, 1 => c.y, _ => c.z }
        };
        let cb = {
            let (lo, hi) = lights[b].bounds(scene_scale);
            let c = (lo + hi) * 0.5;
            match axis { 0 => c.x, 1 => c.y, _ => c.z }
        };
        ca.total_cmp(&cb)
    });
    let mid = indices.len() / 2;
    nodes.push(LightTreeNode {
        bmin: Vec3f::default(),
        bmax: Vec3f::default(),
        axis: vec3f(0.0, 1.0, 0.0),
        cos_o: -1.0,
        energy: 0.0,
        left: 0,
        right: 0,
    });
    let (left_slice, right_slice) = indices.split_at_mut(mid);
    let left_node = build_tree(lights, left_slice, scene_scale, nodes, trail, depth + 1);
    let right_node = build_tree(lights, right_slice, scene_scale, nodes, trail | (1u32 << depth), depth + 1);

    let l = nodes[left_node];
    let r = nodes[right_node];
    let bmin = vec3f(l.bmin.x.min(r.bmin.x), l.bmin.y.min(r.bmin.y), l.bmin.z.min(r.bmin.z));
    let bmax = vec3f(l.bmax.x.max(r.bmax.x), l.bmax.y.max(r.bmax.y), l.bmax.z.max(r.bmax.z));
    let energy = l.energy + r.energy;
    let (merged_axis, merged_cos) = if l.cos_o <= -0.99 || r.cos_o <= -0.99 {
        (vec3f(0.0, 1.0, 0.0), -1.0)
    } else {
        let sum_ax = l.axis * l.energy + r.axis * r.energy;
        let len = sum_ax.length();
        if len <= 1.0e-5 {
            (vec3f(0.0, 1.0, 0.0), -1.0)
        } else {
            let ax = sum_ax / len;
            let a_l = l.cos_o.clamp(-1.0, 1.0).acos() + ax.dot(l.axis).clamp(-1.0, 1.0).acos();
            let a_r = r.cos_o.clamp(-1.0, 1.0).acos() + ax.dot(r.axis).clamp(-1.0, 1.0).acos();
            let theta = a_l.max(a_r);
            if theta >= PI { (vec3f(0.0, 1.0, 0.0), -1.0) } else { (ax, theta.cos()) }
        }
    };
    nodes[my_idx] = LightTreeNode {
        bmin,
        bmax,
        axis: merged_axis,
        cos_o: merged_cos,
        energy,
        left: left_node as i32,
        right: right_node as i32,
    };
    my_idx
}

/// One sampled point / direction toward an analytical light.
#[derive(Clone, Copy, Debug)]
pub struct LightSample {
    /// Unit direction from shading point `p` toward the sampled light point.
    pub dir: Vec3f,
    /// Distance to the light point (`tmax` for distant lights).
    pub dist: f32,
    /// Emitted radiance along `-dir` (with spread / spotlight falloff applied).
    pub radiance: Vec3f,
    /// Solid-angle PDF of sampling `dir` from this specific light (multiply by tree PDF for total).
    pub pdf: f32,
    /// True for delta point lights (no BSDF hit MIS).
    pub is_delta: bool,
}

/// Beam spread modulation for `Rect` and `Disc` lights (`cos_l = dot(light_normal, -dir)`).
#[inline]
pub fn spread_attenuation(cos_l: f32, cos_spread: f32, inv_spread: f32) -> f32 {
    if inv_spread <= 0.0 {
        return 1.0;
    }
    let t = ((cos_l - cos_spread) * inv_spread).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Spherical rectangle solid-angle sampling (Ureña et al. 2013) for a quad at `pos`
/// with full edge vectors `u_axis`, `v_axis` seen from shading point `p`.
/// Returns `Some((sampled_point, solid_angle))`, or `None` if degenerate/coplanar.
pub fn sample_spherical_rect(
    p: Vec3f,
    pos: Vec3f,
    u_axis: Vec3f,
    v_axis: Vec3f,
    r: (f32, f32),
) -> Option<(Vec3f, f32)> {
    let exl = u_axis.length();
    let eyl = v_axis.length();
    if exl <= 1.0e-7 || eyl <= 1.0e-7 {
        return None;
    }
    let x = u_axis / exl;
    let y = v_axis / eyl;
    let mut z = Vec3f::cross(x, y);
    let s0 = pos - u_axis * 0.5 - v_axis * 0.5;
    let d = s0 - p;
    let mut z0 = d.dot(z);
    if z0 > 0.0 {
        z = -z;
        z0 = -z0;
    }
    if z0.abs() <= 1.0e-6 {
        return None;
    }
    let x0 = d.dot(x);
    let y0 = d.dot(y);
    let x1 = x0 + exl;
    let y1 = y0 + eyl;
    let z0_sq = z0 * z0;

    // Corner normal directions for the 4 edges of the projected spherical quad.
    let v00 = vec3f(x0, y0, z0);
    let v01 = vec3f(x0, y1, z0);
    let v10 = vec3f(x1, y0, z0);
    let v11 = vec3f(x1, y1, z0);
    let n0 = Vec3f::cross(v00, v10).normalize();
    let n1 = Vec3f::cross(v10, v11).normalize();
    let n2 = Vec3f::cross(v11, v01).normalize();
    let n3 = Vec3f::cross(v01, v00).normalize();

    let g0 = (-n0.dot(n1)).clamp(-1.0, 1.0).acos();
    let g1 = (-n1.dot(n2)).clamp(-1.0, 1.0).acos();
    let g2 = (-n2.dot(n3)).clamp(-1.0, 1.0).acos();
    let g3 = (-n3.dot(n0)).clamp(-1.0, 1.0).acos();
    let solid_angle = g0 + g1 + g2 + g3 - TAU;
    if solid_angle <= 1.0e-6 || !solid_angle.is_finite() {
        return None;
    }

    let b0 = n0.z;
    let b1 = n2.z;
    let b0_sq = b0 * b0;
    let k = TAU - g2 - g3;

    // 1. Choose u-slice preserving spherical area.
    let au = r.0 * solid_angle + k;
    let sin_au = au.sin();
    let denom = if sin_au >= 0.0 { sin_au.max(1.0e-7) } else { sin_au.min(-1.0e-7) };
    let fu = (au.cos() * b0 - b1) / denom;
    let cu = (1.0 / (fu * fu + b0_sq).sqrt()).copysign(fu).clamp(-1.0, 1.0);
    let xu = (-(cu * z0) / (1.0 - cu * cu).max(1.0e-7).sqrt()).clamp(x0, x1);

    // 2. Choose v along the vertical arc at `xu`.
    let d_sub = (xu * xu + z0_sq).sqrt();
    let h0 = y0 / (d_sub * d_sub + y0 * y0).sqrt();
    let h1 = y1 / (d_sub * d_sub + y1 * y1).sqrt();
    let hv = h0 + r.1 * (h1 - h0);
    let hv2 = hv * hv;
    let yv = if hv2 < 0.999_999 { ((hv * d_sub) / (1.0 - hv2).sqrt()).clamp(y0, y1) } else { y1 };

    let pt = p + x * xu + y * yv + z * z0;
    Some((pt, solid_angle))
}

/// Exact solid angle subtended by a rectangular light from point `p` (for MIS PDF).
pub fn spherical_rect_solid_angle(p: Vec3f, pos: Vec3f, u_axis: Vec3f, v_axis: Vec3f) -> f32 {
    let exl = u_axis.length();
    let eyl = v_axis.length();
    if exl <= 1.0e-7 || eyl <= 1.0e-7 {
        return 0.0;
    }
    let x = u_axis / exl;
    let y = v_axis / eyl;
    let z = Vec3f::cross(x, y);
    let s0 = pos - u_axis * 0.5 - v_axis * 0.5;
    let d = s0 - p;
    let mut z0 = d.dot(z);
    if z0 > 0.0 {
        z0 = -z0;
    }
    if z0.abs() <= 1.0e-6 {
        return 0.0;
    }
    let x0 = d.dot(x);
    let y0 = d.dot(y);
    let x1 = x0 + exl;
    let y1 = y0 + eyl;
    let v00 = vec3f(x0, y0, z0);
    let v01 = vec3f(x0, y1, z0);
    let v10 = vec3f(x1, y0, z0);
    let v11 = vec3f(x1, y1, z0);
    let n0 = Vec3f::cross(v00, v10).normalize();
    let n1 = Vec3f::cross(v10, v11).normalize();
    let n2 = Vec3f::cross(v11, v01).normalize();
    let n3 = Vec3f::cross(v01, v00).normalize();
    let g0 = (-n0.dot(n1)).clamp(-1.0, 1.0).acos();
    let g1 = (-n1.dot(n2)).clamp(-1.0, 1.0).acos();
    let g2 = (-n2.dot(n3)).clamp(-1.0, 1.0).acos();
    let g3 = (-n3.dot(n0)).clamp(-1.0, 1.0).acos();
    (g0 + g1 + g2 + g3 - TAU).max(0.0)
}

/// Sample an analytical light from shading point `p` using 2D uniform `r`.
pub fn sample_light(light: &PackedLight, p: Vec3f, r: (f32, f32), ray_tmax: f32) -> Option<LightSample> {
    match light.kind as u32 {
        0 => {
            // Rect softbox: spherical-rectangle solid-angle sampling with uniform-area fallback.
            let (lp, sa_opt) = match sample_spherical_rect(p, light.pos, light.u, light.v, r) {
                Some((pt, sa)) => (pt, Some(sa)),
                None => (light.pos + light.u * (r.0 - 0.5) + light.v * (r.1 - 0.5), None),
            };
            let to_l = lp - p;
            let dist = to_l.length();
            if dist <= 1.0e-5 {
                return None;
            }
            let dir = to_l / dist;
            let raw_cos = light.normal.dot(-dir);
            let cos_l = if light.two_sided() { raw_cos.abs() } else { raw_cos };
            if cos_l <= 1.0e-5 {
                return None;
            }
            let atten = spread_attenuation(cos_l, light.param0, light.param1);
            if atten <= 0.0 {
                return None;
            }
            let pdf = match sa_opt {
                Some(sa) => 1.0 / sa,
                None => (dist * dist) / (cos_l * light.area).max(1.0e-12),
            };
            Some(LightSample { dir, dist, radiance: light.radiance * atten, pdf, is_delta: false })
        }
        1 => {
            // Disc beauty dish: uniform disc sampling.
            let frame = crate::bsdf::ShadingFrame::from_normal(light.normal, 0.0);
            let rr = r.0.sqrt() * light.radius;
            let phi = TAU * r.1;
            let lp = light.pos + frame.t * (rr * phi.cos()) + frame.b * (rr * phi.sin());
            let to_l = lp - p;
            let dist = to_l.length();
            if dist <= 1.0e-5 {
                return None;
            }
            let dir = to_l / dist;
            let raw_cos = light.normal.dot(-dir);
            let cos_l = if light.two_sided() { raw_cos.abs() } else { raw_cos };
            if cos_l <= 1.0e-5 {
                return None;
            }
            let atten = spread_attenuation(cos_l, light.param0, light.param1);
            if atten <= 0.0 {
                return None;
            }
            let pdf = (dist * dist) / (cos_l * light.area).max(1.0e-12);
            Some(LightSample { dir, dist, radiance: light.radiance * atten, pdf, is_delta: false })
        }
        2 => {
            // Sphere / Point light.
            let to_c = light.pos - p;
            let d2 = to_c.x * to_c.x + to_c.y * to_c.y + to_c.z * to_c.z;
            let d = d2.sqrt();
            if d <= 1.0e-5 {
                return None;
            }
            if light.radius <= 1.0e-5 || d <= light.radius * 1.001 {
                let dir = to_c / d;
                return Some(LightSample {
                    dir,
                    dist: d,
                    radiance: light.radiance / d2.max(1.0e-6),
                    pdf: 1.0,
                    is_delta: true,
                });
            }
            let sin_max2 = (light.radius * light.radius / d2).min(0.999_999);
            let cos_max = (1.0 - sin_max2).max(0.0).sqrt();
            let cos_t = 1.0 - r.0 * (1.0 - cos_max);
            let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt();
            let phi = TAU * r.1;
            let frame = crate::bsdf::ShadingFrame::from_normal(to_c / d, 0.0);
            let dir = frame.to_world(vec3f(sin_t * phi.cos(), sin_t * phi.sin(), cos_t)).normalize();
            let b_term = d * cos_t;
            let disc = (light.radius * light.radius - d2 * (1.0 - cos_t * cos_t)).max(0.0);
            let dist = (b_term - disc.sqrt()).max(1.0e-5);
            let pdf = 1.0 / (TAU * (1.0 - cos_max)).max(1.0e-9);
            Some(LightSample { dir, dist, radiance: light.radiance, pdf, is_delta: false })
        }
        3 => {
            // Spot light (soft cone + optional finite source radius).
            let lp = if light.radius > 1.0e-5 {
                let frame = crate::bsdf::ShadingFrame::from_normal(light.normal, 0.0);
                let rr = r.0.sqrt() * light.radius;
                let phi = TAU * r.1;
                light.pos + frame.t * (rr * phi.cos()) + frame.b * (rr * phi.sin())
            } else {
                light.pos
            };
            let to_l = lp - p;
            let d2 = to_l.x * to_l.x + to_l.y * to_l.y + to_l.z * to_l.z;
            let dist = d2.sqrt();
            if dist <= 1.0e-5 {
                return None;
            }
            let dir = to_l / dist;
            let cos_spot = light.normal.dot(-dir);
            if cos_spot <= light.param0 {
                return None;
            }
            let falloff = ((cos_spot - light.param0) / (light.param1 - light.param0).max(1.0e-4)).clamp(0.0, 1.0);
            let falloff = falloff * falloff * (3.0 - 2.0 * falloff);
            Some(LightSample {
                dir,
                dist,
                radiance: light.radiance * (falloff / d2.max(1.0e-6)),
                pdf: 1.0,
                is_delta: true,
            })
        }
        _ => {
            // Distant directional light: uniform cone sampling.
            let cos_max = light.param0;
            let cos_t = 1.0 - r.0 * (1.0 - cos_max);
            let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt();
            let phi = TAU * r.1;
            let frame = crate::bsdf::ShadingFrame::from_normal(light.normal, 0.0);
            let dir = frame.to_world(vec3f(sin_t * phi.cos(), sin_t * phi.sin(), cos_t)).normalize();
            Some(LightSample {
                dir,
                dist: ray_tmax,
                radiance: light.radiance,
                pdf: light.param1,
                is_delta: false,
            })
        }
    }
}

/// Ray hit against an analytical area/distant light (for direct camera visibility & BSDF MIS).
#[derive(Clone, Copy, Debug)]
pub struct LightHit {
    pub index: usize,
    pub t: f32,
    pub radiance: Vec3f,
    /// Solid-angle PDF of sampling this light direction from `ro` (excluding tree selection PDF).
    pub pdf: f32,
}

/// Intersect ray `(ro, rd)` up to `tmax` against all finite analytical area lights
/// (Rect, Disc, Sphere) visible to this ray kind. `pdf_origin` is the shading point
/// from which MIS solid-angle PDF is measured (usually `ro`, or the last scattering
/// point when crossing thin glass).
pub fn intersect_area_lights(
    packed: &PackedLights,
    ro: Vec3f,
    rd: Vec3f,
    tmax: f32,
    is_camera_ray: bool,
    pdf_origin: Vec3f,
) -> Option<LightHit> {
    let mut best: Option<LightHit> = None;
    let mut best_t = tmax;
    for (index, l) in packed.lights.iter().enumerate() {
        if is_camera_ray && !l.visible_to_camera() {
            continue;
        }
        if !is_camera_ray && !l.visible_to_glossy() {
            continue;
        }
        match l.kind as u32 {
            0 => {
                // Rect intersection
                let denom = l.normal.dot(rd);
                if denom.abs() <= 1.0e-6 {
                    continue;
                }
                if !l.two_sided() && denom >= 0.0 {
                    continue;
                }
                let t = (l.pos - ro).dot(l.normal) / denom;
                if t <= 1.0e-5 || t >= best_t {
                    continue;
                }
                let hit_p = ro + rd * t;
                let rel = hit_p - l.pos;
                let u_len2 = l.u.dot(l.u);
                let v_len2 = l.v.dot(l.v);
                let cu = rel.dot(l.u) / u_len2;
                let cv = rel.dot(l.v) / v_len2;
                if cu.abs() <= 0.5 && cv.abs() <= 0.5 {
                    let cos_l = if l.two_sided() { (-denom).abs() } else { -denom };
                    let atten = spread_attenuation(cos_l, l.param0, l.param1);
                    if atten > 0.0 {
                        let sa = spherical_rect_solid_angle(pdf_origin, l.pos, l.u, l.v);
                        let dist_pdf = (hit_p - pdf_origin).length();
                        let pdf = if sa > 1.0e-6 {
                            1.0 / sa
                        } else {
                            (dist_pdf * dist_pdf) / (cos_l * l.area).max(1.0e-12)
                        };
                        best_t = t;
                        best = Some(LightHit { index, t, radiance: l.radiance * atten, pdf });
                    }
                }
            }
            1 => {
                // Disc intersection
                let denom = l.normal.dot(rd);
                if denom.abs() <= 1.0e-6 {
                    continue;
                }
                if !l.two_sided() && denom >= 0.0 {
                    continue;
                }
                let t = (l.pos - ro).dot(l.normal) / denom;
                if t <= 1.0e-5 || t >= best_t {
                    continue;
                }
                let hit_p = ro + rd * t;
                let rel = hit_p - l.pos;
                if rel.dot(rel) <= l.radius * l.radius {
                    let cos_l = if l.two_sided() { (-denom).abs() } else { -denom };
                    let atten = spread_attenuation(cos_l, l.param0, l.param1);
                    if atten > 0.0 {
                        let dist_pdf = (hit_p - pdf_origin).length();
                        let pdf = (dist_pdf * dist_pdf) / (cos_l * l.area).max(1.0e-12);
                        best_t = t;
                        best = Some(LightHit { index, t, radiance: l.radiance * atten, pdf });
                    }
                }
            }
            2 => {
                // Sphere intersection (`radius > 0`)
                if l.radius <= 1.0e-5 {
                    continue;
                }
                let oc = ro - l.pos;
                let b = oc.dot(rd);
                let c = oc.dot(oc) - l.radius * l.radius;
                let disc = b * b - c;
                if disc <= 0.0 {
                    continue;
                }
                let t = -b - disc.sqrt();
                if t <= 1.0e-5 || t >= best_t {
                    continue;
                }
                let d_vec = pdf_origin - l.pos;
                let d2 = d_vec.dot(d_vec);
                let sin_max2 = (l.radius * l.radius / d2.max(1.0e-6)).min(0.999_999);
                let cos_max = (1.0 - sin_max2).max(0.0).sqrt();
                let pdf = 1.0 / (TAU * (1.0 - cos_max)).max(1.0e-9);
                best_t = t;
                best = Some(LightHit { index, t, radiance: l.radiance, pdf });
            }
            _ => {}
        }
    }
    best
}

/// Evaluate all distant directional analytical lights hit by an escaping ray `rd`,
/// applying MIS when `!no_mis`.
pub fn eval_distant_lights(
    packed: &PackedLights,
    rd: Vec3f,
    is_camera_ray: bool,
    no_mis: bool,
    prev_pt: Vec3f,
    prev_ng: Vec3f,
    prev_pdf: f32,
) -> Vec3f {
    let mut sum = Vec3f::default();
    for (index, l) in packed.lights.iter().enumerate() {
        if l.kind as u32 != 4 {
            continue;
        }
        if is_camera_ray && !l.visible_to_camera() {
            continue;
        }
        if !is_camera_ray && !l.visible_to_glossy() {
            continue;
        }
        if rd.dot(l.normal) >= l.param0 {
            let wgt = if no_mis {
                1.0
            } else {
                let pl = packed.pdf_tree(prev_pt, prev_ng, index) * l.param1;
                prev_pdf * prev_pdf / (prev_pdf * prev_pdf + pl * pl)
            };
            sum = sum + l.radiance * wgt;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::sobol_2d;

    #[test]
    fn spherical_rect_sampler_integrates_solid_angle_accurately() {
        let p = vec3f(0.0, 0.0, 0.0);
        let pos = vec3f(0.2, 1.0, -0.3);
        let u = vec3f(1.2, 0.0, 0.0);
        let v = vec3f(0.0, 0.0, 0.8);
        let exact_sa = spherical_rect_solid_angle(p, pos, u, v);
        assert!(exact_sa > 0.3 && exact_sa < 1.5, "solid angle {exact_sa}");
        // Verify sampled points lie on the quad and Monte Carlo irradiance matches exact form factor.
        let light = Light {
            kind: LightKind::Rect { position: pos, u_axis: u, v_axis: v },
            color: [1.0; 3],
            intensity: 1.0,
            two_sided: true,
            ..Default::default()
        };
        let packed = PackedLights::build(&[light], Vec3f::default(), 2.0);
        let pl = &packed.lights[0];
        let mut irrad_sr = 0.0f64;
        let mut irrad_area = 0.0f64;
        let n = 4096u32;
        let normal = vec3f(0.0, 1.0, 0.0);
        for i in 0..n {
            let r = sobol_2d(i, 42, 0);
            let s = sample_light(pl, p, r, 1000.0).unwrap();
            irrad_sr += (normal.dot(s.dir).max(0.0) / s.pdf) as f64;
            // Reference uniform-area estimate
            let lp = pos + u * (r.0 - 0.5) + v * (r.1 - 0.5);
            let d = lp - p;
            let dist = d.length();
            let dir = d / dist;
            let cos_l = pl.normal.dot(-dir).abs();
            let area_pdf = (dist * dist) / (cos_l * pl.area);
            irrad_area += (normal.dot(dir).max(0.0) / area_pdf) as f64;
        }
        irrad_sr /= n as f64;
        irrad_area /= n as f64;
        assert!(
            (irrad_sr - irrad_area).abs() < 0.01,
            "spherical rect irradiance {irrad_sr} must match area reference {irrad_area}"
        );
    }

    #[test]
    fn light_tree_probabilities_sum_to_one_and_favor_nearby_lights() {
        let lights: Vec<Light> = (0..16)
            .map(|i| {
                let x = (i as f32 - 7.5) * 2.0;
                Light::sphere(vec3f(x, 1.0, 0.0), 0.2, [1.0; 3], 10.0)
            })
            .collect();
        let packed = PackedLights::build(&lights, Vec3f::default(), 32.0);
        let p = vec3f(-15.0, 0.0, 0.0);
        let n = vec3f(0.0, 1.0, 0.0);
        let mut sum_pdf = 0.0f32;
        for i in 0..packed.lights.len() {
            let pdf = packed.pdf_tree(p, n, i);
            assert!(pdf > 0.0, "light {i} must have non-zero pdf");
            sum_pdf += pdf;
        }
        assert!((sum_pdf - 1.0).abs() < 1.0e-4, "tree pdfs must sum to 1, got {sum_pdf}");
        let near_pdf = packed.pdf_tree(p, n, 0);
        let far_pdf = packed.pdf_tree(p, n, 15);
        assert!(near_pdf > far_pdf * 5.0, "nearby light ({near_pdf}) must strongly outweigh distant light ({far_pdf})");

        // Verify sample_tree returns the exact pdf reported by pdf_tree.
        for i in 0..64u32 {
            let u = sobol_2d(i, 7, 0).0;
            let (chosen, sampled_pdf) = packed.sample_tree(p, n, u);
            let eval_pdf = packed.pdf_tree(p, n, chosen);
            assert!(
                (sampled_pdf - eval_pdf).abs() < 1.0e-5,
                "sample_tree pdf ({sampled_pdf}) != pdf_tree ({eval_pdf}) for light {chosen}"
            );
        }
    }
}
