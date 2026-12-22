//! `SceneInput` → the GPU's data: float texels for triangles, per-vertex
//! attributes, BVH4 nodes, materials and emissive lights; an 8-bit texture
//! atlas; and the unindexed vertex stream the G-buffer rasterizer draws.
//!
//! Every data texture is `DATA_W` texels wide (a power of two, so the shader
//! addresses texel `i` with `i & (DATA_W-1)` / `i >> log2`) and as tall as it
//! needs to be. Layouts:
//!
//! ```text
//! tri   (3/tri):  (v0.xyz, material) (v1.xyz, original id)
//!                 (v2.xyz, light group; 0 = none)
//! attr  (4/tri):  (n0.xyz, u0) (n1.xyz, v0) (n2.xyz, u1)
//!                 (v1, u2, v2, coplanar-group/priority code)
//! bvh   (2/node): see makepad-ray-bvh (threaded skip-link layout)
//! mat  (17/mat):  (albedo.rgb, roughness) (emission.rgb, metal)
//!                 (ior, transmission, base map present +1/-1, two_sided)
//!                 (base atlas rect x, y, w, h) (absorption.rgb, solid)
//!                 (normal map rect) (metal-rough map rect)
//!                 (alpha cutoff or -1, base alpha, normal scale, subsurface)
//!                 (subsurface colour.rgb, 0)
//!                 (specular tint.rgb, IOR level) (anisotropy, rotation, alpha, 0)
//!                 (coat tint.rgb, weight) (coat roughness, IOR, sheen weight, roughness)
//!                 (sheen tint.rgb, SSS weight) (SSS mean free path.rgb, anisotropy)
//!                 (roughness map rect) (shadow catcher, extended BSDF, transmission roughness, 0)
//!                 Booleans are 0/1; absorption is clamped to [0,1]. An absent
//!                 map's rect is all zero; a present one has x > 0.
//! light (1/emissive or grouped tri): (triangle, area, selection pdf, cdf)
//!       (then 6 normal-conditioned sky CDFs/cell):
//!                 (direction bin, solid angle, selection pdf, cdf)
//! ```
//!
//! Triangles are in BVH order; `tri_material`/attributes follow.

use makepad_ray_bvh::{coplanar::Bvh, Tri};
use crate::scene::{thin_glass_haze, Image, Material, SceneInput, VolumeMedium};
use makepad_draw::*;

pub const DATA_W: usize = 2048;
pub const DATA_SHIFT: u32 = 11;
pub(crate) const MATERIAL_ROWS: usize = 17;
pub(crate) const MATERIAL_FLOATS: usize = MATERIAL_ROWS * 4;
pub const ATLAS_MAX: usize = 4096;
const ATLAS_GUTTER: usize = 1;
pub const ENV_THETA_BINS: usize = 8;
pub const ENV_PHI_BINS: usize = 16;
pub const ENV_DIR_BINS: usize = ENV_THETA_BINS * ENV_PHI_BINS;
/// Eight interfaces allow four solid walls (two interfaces each). The ninth
/// trace may only prove escape; a ninth boundary is conservatively occluded.
pub(crate) const MAX_SHADOW_GLASS_HITS: usize = 8;
/// A medium segment takes its next event at `scatter * MEDIUM_NEE_GAIN` odds (one at most):
/// a segment whose scattering chance is 1/16 or more always does (the shader's literal 16.0).
pub(crate) const MEDIUM_NEE_GAIN: f32 = 16.0;

#[derive(Clone, Debug, Default)]
pub struct DataTex {
    pub data: Vec<f32>,
    pub width: usize,
    pub height: usize,
}

impl DataTex {
    pub(crate) fn from_texels(mut data: Vec<f32>) -> Self {
        let texels = (data.len() + 3) / 4;
        let height = ((texels + DATA_W - 1) / DATA_W).max(1);
        data.resize(height * DATA_W * 4, 0.0);
        Self { data, width: DATA_W, height }
    }
    pub fn inv(&self) -> Vec2f {
        vec2f(1.0 / self.width as f32, 1.0 / self.height as f32)
    }
}

#[derive(Clone, Debug, Default)]
pub struct PackedScene {
    pub tri: DataTex,
    pub attr: DataTex,
    pub bvh: DataTex,
    pub mat: DataTex,
    pub light: DataTex,
    /// Analytical studio & physical lights plus their spatial Light Tree.
    pub area_lights: crate::lights::PackedLights,
    /// Emissive and reserved grouped triangles, including dark ones.
    pub n_lights: usize,
    /// Scene ids in material-table order. Triangle group k names entry k - 1.
    pub light_groups: Vec<u32>,
    /// At least one thin-glass material has a rough-sheet lobe.
    pub rough_thin_glass: bool,
    /// Number of decoded transmissive triangles (environment-guide evidence,
    /// not a light-record count).
    pub n_portals: usize,
    /// Spatial/normal-conditioned upper-hemisphere guide appended to `light`.
    pub env_grid_dim: u32,
    pub env_min: Vec3f,
    pub env_inv_extent: Vec3f,
    pub atlas: Option<Image>,
    /// The validated medium, its bounds always present and rebased by `origin`.
    pub volume: Option<VolumeMedium>,
    /// Some triangle is coverage-masked, so every walk tests its candidates.
    pub has_masks: bool,
    /// `DepthMeshVertex` stream: (x,y,z,priority) (b0,b1,b2,tri) per vertex,
    /// 3 per triangle.
    pub raster_verts: Vec<f32>,
    pub raster_indices: Vec<u32>,
    pub accel: Bvh,
    pub tri_material: Vec<u32>,
    pub tri_priority: Vec<u16>,
    pub tri_coplanar_group: Vec<u32>,
    /// BVH order: an opaque triangle in no coplanar group, or in one whose members are all
    /// opaque. A shadow ray may end at the first one it meets (`Bvh::trace_shadow`); the ray
    /// shader reads the same bit as the sign of the attribute's coplanar code.
    pub tri_certain_blocker: Vec<bool>,
    pub tri_count: usize,
    pub bounds: (Vec3f, Vec3f),
    /// Bounds diagonal in scene units, computed once before rebasing.
    pub scene_scale: f32,
    /// Cached square of `scene_scale` for area-valued numerical guards.
    pub scene_area: f32,
    /// World-space origin subtracted from all ray-traced geometry. Keeping
    /// traversal near zero preserves f32 precision in georeferenced models.
    pub origin: Vec3f,
    pub light_power: f32,
    /// Zero when every light is dark; shared by light selection and hit MIS.
    pub inv_light_power: f32,
}

impl PackedScene {
    /// Shadow-ray self-occlusion skin, scaled to the scene: a next-event
    /// (shadow) ray ignores blockers closer than this to the surface it
    /// leaves. Building models stack nearly coincident construction layers;
    /// those layers black out each other's sun/sky rays
    /// (measured on the woodside roof: 99% of all sun blockers on roof
    /// pixels sat within 5 cm of the surface) which converges to a dirty,
    /// half-shadowed surface where a rasterizer shows a clean one. A real
    /// shadow caster (dormer, eave, furniture) lies beyond that band
    /// and is unaffected. Deliberate, documented bias; the CPU twin
    /// applies the identical value.
    pub fn auto_shadow_skin(&self) -> f32 {
        self.scene_scale * 3.0e-4
    }

    /// Finite sky/continuation ray sentinel, matching PtTrace's far limit.
    pub fn ray_tmax(&self) -> f32 {
        self.scene_scale * 5.0e6
    }

    /// One material row's four floats.
    pub(crate) fn material_row(&self, material: usize, row: usize) -> [f32; 4] {
        let at = (material * MATERIAL_ROWS + row) * 4;
        match self.mat.data.get(at..at + 4) {
            Some(r) => [r[0], r[1], r[2], r[3]],
            None => [0.0; 4],
        }
    }

    /// Texture coordinates at barycentrics (u, v) of triangle `ti` (BVH order).
    pub(crate) fn tri_uv(&self, ti: usize, u: f32, v: f32) -> Vec2f {
        let a = &self.attr.data[ti * 16..ti * 16 + 16];
        let w0 = 1.0 - u - v;
        vec2f(a[3] * w0 + a[11] * u + a[13] * v, a[7] * w0 + a[12] * u + a[14] * v)
    }

    /// The nearest atlas texel of map `rect` at `uv`, repeating; `None` for an
    /// absent map. The shader's `sample_nearest` of `rect.xy + fract(uv) * rect.zw`.
    pub(crate) fn map_texel(&self, rect: [f32; 4], uv: Vec2f) -> Option<u32> {
        let atlas = self.atlas.as_ref()?;
        if !(rect[0] > 0.0) {
            return None;
        }
        let fu = uv.x - uv.x.floor();
        let fv = uv.y - uv.y.floor();
        let x = ((rect[0] + fu * rect[2]) * atlas.width as f32).floor() as usize;
        let y = ((rect[1] + fv * rect[3]) * atlas.height as f32).floor() as usize;
        Some(atlas.data[y.min(atlas.height - 1) * atlas.width + x.min(atlas.width - 1)])
    }

    /// Whether barycentrics (u, v) of triangle `ti` (BVH order) are covered. Every walk of a
    /// masked scene rejects the holes as though the ray had missed (shader `covers`).
    pub fn covers(&self, ti: u32, u: f32, v: f32) -> bool {
        if !self.has_masks {
            return true;
        }
        let ti = ti as usize;
        let material = self.tri_material[ti] as usize;
        let mask = self.material_row(material, 7);
        if mask[0] < 0.0 {
            return true;
        }
        let alpha = self
            .map_texel(self.material_row(material, 3), self.tri_uv(ti, u, v))
            .map_or(1.0, |texel| (texel >> 24) as f32 / 255.0);
        mask[1] * alpha >= mask[0]
    }

    /// Every data texture and the atlas fit a device whose longest side is `limit`.
    pub fn fits_textures(&self, limit: usize) -> bool {
        [&self.tri, &self.attr, &self.bvh, &self.mat, &self.light, &self.area_lights.light_tex, &self.area_lights.tree_tex]
            .iter().all(|t| t.width <= limit && t.height <= limit)
            && self.atlas.as_ref().is_none_or(|a| a.width <= limit && a.height <= limit)
    }

    pub fn pack(scene: &SceneInput) -> PackedScene {
        Self::pack_with_limit(scene, ATLAS_MAX)
    }

    /// `pack` with the atlas kept within a device's `max_texture_size`.
    pub fn pack_with_limit(scene: &SceneInput, max_texture_size: usize) -> PackedScene {
        let tri_count = scene.tri_count();
        assert!(tri_count < (1 << 24), "path tracer supports fewer than 2^24 triangles (f32 exact-index limit)");
        let bounds = scene.bounds();
        let mut scene_scale = (bounds.1 - bounds.0).length();
        let origin = bounds.0 + (bounds.1 - bounds.0) * 0.5;
        let volume = scene.volume.and_then(|v| validate_volume(v, bounds)).map(|v| {
            let (lo, hi) = v.bounds.unwrap();
            if scene_scale <= 0.0 {
                // No geometry extent: the box scales the ray sentinel and error bounds.
                scene_scale = (hi - lo).length();
            }
            VolumeMedium { bounds: Some((lo - origin, hi - origin)), ..v }
        });
        let scene_area = scene_scale * scene_scale;
        let p = |i: u32| {
            let v = scene.positions[i as usize];
            vec3f(v[0], v[1], v[2]) - origin
        };
        let tris: Vec<Tri> = scene
            .indices
            .chunks_exact(3)
            .map(|t| Tri { v0: p(t[0]), v1: p(t[1]), v2: p(t[2]) })
            .collect();
        let accel = Bvh::build_with_scene_scale(
            &tris,
            &scene.tri_priority,
            &scene.tri_coplanar_group,
            Some(scene_scale),
        );
        let has_n = scene.normals.len() == scene.positions.len();
        let has_uv = scene.uvs.len() == scene.positions.len();

        // First occurrence determines the dense id, independent of BVH reordering.
        let mut light_groups = Vec::new();
        let mut dense_ids = std::collections::HashMap::new();
        let material_groups: Vec<u32> = scene.materials.iter().map(|material| {
            let id = material.light_group;
            if id == 0 { return 0; }
            *dense_ids.entry(id).or_insert_with(|| {
                light_groups.push(id);
                light_groups.len() as u32
            })
        }).collect();
        let light_weights: Vec<f32> = accel
            .tri_order
            .iter()
            .enumerate()
            .map(|(new_i, &old_i)| {
                let mat_id = scene.tri_material.get(old_i as usize).copied().unwrap_or(0) as usize;
                let e = scene.materials.get(mat_id).map(|m| m.emission).unwrap_or([0.0; 3]);
                let t = &accel.tris[new_i];
                let area = Vec3f::cross(t.v1 - t.v0, t.v2 - t.v0).length() * 0.5;
                emission_pdf(e, area, 1.0)
            })
            .collect();
        let light_power: f32 = light_weights.iter().sum();
        let inv_light_power = if light_power > 0.0 { light_power.recip() } else { 0.0 };
        let portal_weights: Vec<f32> = accel
            .tri_order
            .iter()
            .enumerate()
            .map(|(new_i, &old_i)| {
                let mat_id = scene.tri_material.get(old_i as usize).copied().unwrap_or(0) as usize;
                let transmission = scene.materials.get(mat_id).map(|m| m.transmission).unwrap_or(0.0);
                if transmission <= 0.0 {
                    return 0.0;
                }
                let t = &accel.tris[new_i];
                Vec3f::cross(t.v1 - t.v0, t.v2 - t.v0).length() * 0.5
            })
            .collect();
        // Certain blockers: opaque in every member of their coplanar group, whether the group is
        // keyed as the CPU walk keys it or clamped as the ray shader's code holds it.
        let opaque = |m: u32| {
            scene.materials.get(m as usize).is_some_and(|mm| {
                mm.alpha_cutoff.is_none() && !(mm.transmission.clamp(0.0, 1.0) > 0.0) && mm.alpha.clamp(0.0, 1.0) >= 1.0
            })
        };
        let mut mixed_groups = std::collections::HashSet::new();
        for (old_i, &group) in scene.tri_coplanar_group.iter().enumerate() {
            if group != 0 && !opaque(scene.tri_material.get(old_i).copied().unwrap_or(0)) {
                mixed_groups.insert((false, group));
                mixed_groups.insert((true, group.min(4095)));
            }
        }
        // ...and no glass within 32 ray errors (by bounding boxes): a walk's hop off glass starts
        // a ray error or two past it, so it never meets a face that close behind the glass.
        let glass = |k: usize| !opaque(scene.tri_material.get(accel.tri_order[k] as usize).copied().unwrap_or(0));
        let near_glass = |k: usize| {
            let t = &accel.tris[k];
            let lo = vec3f(t.v0.x.min(t.v1.x).min(t.v2.x), t.v0.y.min(t.v1.y).min(t.v2.y), t.v0.z.min(t.v1.z).min(t.v2.z));
            let hi = vec3f(t.v0.x.max(t.v1.x).max(t.v2.x), t.v0.y.max(t.v1.y).max(t.v2.y), t.v0.z.max(t.v1.z).max(t.v2.z));
            let far = vec3f(lo.x.abs().max(hi.x.abs()), lo.y.abs().max(hi.y.abs()), lo.z.abs().max(hi.z.abs()));
            let pad = 32.0 * makepad_ray_bvh::coplanar::ray_error(far, scene_scale);
            accel.any_tri_in_box(lo - vec3f(pad, pad, pad), hi + vec3f(pad, pad, pad), glass)
        };
        let mut tri_certain_blocker = Vec::with_capacity(tri_count);
        let mut light_cdf = 0.0f32;
        let mut tri = Vec::with_capacity(tri_count * 12);
        let mut attr = Vec::with_capacity(tri_count * 16);
        let mut light = Vec::new();
        let mut tri_material = Vec::with_capacity(tri_count);
        let mut tri_priority = Vec::with_capacity(tri_count);
        let mut tri_coplanar_group = Vec::with_capacity(tri_count);
        let mut raster_verts = Vec::with_capacity(tri_count * 24);
        let mut raster_indices = Vec::with_capacity(tri_count * 3);
        for (new_i, &old_i) in accel.tri_order.iter().enumerate() {
            let idx = &scene.indices[old_i as usize * 3..old_i as usize * 3 + 3];
            let m = scene.tri_material.get(old_i as usize).copied().unwrap_or(0);
            let priority = scene.tri_priority.get(old_i as usize).copied().unwrap_or(0);
            let coplanar_group = scene
                .tri_coplanar_group
                .get(old_i as usize)
                .copied()
                .unwrap_or(0);
            tri_material.push(m);
            tri_priority.push(priority);
            tri_coplanar_group.push(coplanar_group);
            let t = &accel.tris[new_i];
            let select_pdf = light_weights[new_i] * inv_light_power;
            tri.extend([t.v0.x, t.v0.y, t.v0.z, m as f32]);
            tri.extend([t.v1.x, t.v1.y, t.v1.z, old_i as f32]);
            let light_group = material_groups.get(m as usize).copied().unwrap_or(0);
            tri.extend([t.v2.x, t.v2.y, t.v2.z, light_group as f32]);
            let ng = Vec3f::cross(t.v1 - t.v0, t.v2 - t.v0);
            let ngl = ng.length();
            let ng = if ngl > 0.0 { ng / ngl } else { vec3f(0.0, 1.0, 0.0) };
            let n = |k: usize| -> [f32; 3] {
                if has_n {
                    let v = scene.normals[idx[k] as usize];
                    if v[0] != 0.0 || v[1] != 0.0 || v[2] != 0.0 {
                        return v;
                    }
                }
                [ng.x, ng.y, ng.z]
            };
            let uv = |k: usize| -> [f32; 2] { if has_uv { scene.uvs[idx[k] as usize] } else { [0.0, 0.0] } };
            let (n0, n1, n2) = (n(0), n(1), n(2));
            let (u0, u1, u2) = (uv(0), uv(1), uv(2));
            attr.extend([n0[0], n0[1], n0[2], u0[0]]);
            attr.extend([n1[0], n1[1], n1[2], u0[1]]);
            attr.extend([n2[0], n2[1], n2[2], u1[0]]);
            // Last lane is an exact 24-bit render-only group/priority code;
            // UV consumers use xyz. The measured component gates priority so
            // unrelated nearby geometry remains ordinary nearest-hit.
            let coplanar_code = ((coplanar_group.min(4095) << 12)
                | u32::from(priority.min(4095))) as f32;
            let certain = opaque(m)
                && (coplanar_group == 0
                    || !(mixed_groups.contains(&(false, coplanar_group)) || mixed_groups.contains(&(true, coplanar_group.min(4095)))))
                && !near_glass(new_i);
            tri_certain_blocker.push(certain);
            // A certain blocker stores -(code + 1): still exact, the sign is the bit.
            attr.extend([u1[1], u2[0], u2[1], if certain { -1.0 - coplanar_code } else { coplanar_code }]);
            if scene.materials.get(m as usize).is_some_and(|mm| light_group != 0 || (select_pdf > 0.0 && mm.is_emissive())) {
                light_cdf += select_pdf;
                light.extend([new_i as f32, ngl * 0.5, select_pdf, light_cdf]);
            }
            let base = raster_verts.len() / 8;
            let world = |k: usize| {
                let q = scene.positions[idx[k] as usize];
                vec3f(q[0], q[1], q[2])
            };
            let (r0, r1, r2) = (world(0), world(1), world(2));
            // `pos.w` is ignored as a homogeneous coordinate by PtGbuf and
            // carries the same render-only priority into its depth bias.
            raster_verts.extend([r0.x, r0.y, r0.z, priority as f32, 1.0, 0.0, 0.0, new_i as f32]);
            raster_verts.extend([r1.x, r1.y, r1.z, priority as f32, 0.0, 1.0, 0.0, new_i as f32]);
            raster_verts.extend([r2.x, r2.y, r2.z, priority as f32, 0.0, 0.0, 1.0, new_i as f32]);
            raster_indices.extend([base as u32, base as u32 + 1, base as u32 + 2]);
        }
        let n_lights = light.len() / 4;
        if let Some(cdf) = light.last_mut() {
            *cdf = cdf.min(1.0);
        }
        let portal_indices: Vec<usize> = portal_weights
            .iter()
            .enumerate()
            .filter_map(|(i, &area)| (area > 0.0).then_some(i))
            .collect();
        let n_portals = portal_indices.len();
        // 216 cells × 6 normal bins × 128 directions = 165,888 texels
        // (2.53 MiB). The guide is built once with the scene and never adds a
        // ray or bounce to a rendered path.
        let env_grid_dim = if tri_count > 0 { 6 } else { 0 };
        // Grid the occupied glazing bounds, not the full model bounds. Site
        // meshes often extend far below the building and would put
        // every inhabited point in one high, poorly represented cell.
        let (env_min, env_max) = if n_portals > 0 {
            let mut lo = vec3f(f32::INFINITY, f32::INFINITY, f32::INFINITY);
            let mut hi = vec3f(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
            for &ti in &portal_indices {
                let tri = &accel.tris[ti];
                for p in [tri.v0, tri.v1, tri.v2] {
                    lo.x = lo.x.min(p.x);
                    lo.y = lo.y.min(p.y);
                    lo.z = lo.z.min(p.z);
                    hi.x = hi.x.max(p.x);
                    hi.y = hi.y.max(p.y);
                    hi.z = hi.z.max(p.z);
                }
            }
            (lo, hi)
        } else {
            (bounds.0 - origin, bounds.1 - origin)
        };
        let env_extent = env_max - env_min;
        let inv_extent = |extent: f32| {
            if scene_scale > 0.0 { 1.0 / extent.max(scene_scale * 5.0e-9) } else { 0.0 }
        };
        let env_inv_extent = vec3f(inv_extent(env_extent.x), inv_extent(env_extent.y), inv_extent(env_extent.z));
        if env_grid_dim > 0 {
            let d = env_grid_dim as usize;
            let solid_angle = std::f32::consts::TAU / ENV_DIR_BINS as f32;
            for z in 0..d {
                for y in 0..d {
                    for x in 0..d {
                        let cell = env_min
                            + vec3f(
                                (x as f32 + 0.5) * env_extent.x / d as f32,
                                (y as f32 + 0.5) * env_extent.y / d as f32,
                                (z as f32 + 0.5) * env_extent.z / d as f32,
                            );
                        let directions: Vec<(Vec3f, f32)> = (0..ENV_DIR_BINS)
                            .map(|bin| {
                                let direction = environment_bin_direction(scene.up, bin, 0.5, 0.5);
                                let visible = ray_reaches_environment(&accel, scene, cell, direction, -1);
                                (direction, if visible { 1.0 } else { 0.002 })
                            })
                            .collect();
                        for axis in [
                            vec3f(1.0, 0.0, 0.0),
                            vec3f(-1.0, 0.0, 0.0),
                            vec3f(0.0, 1.0, 0.0),
                            vec3f(0.0, -1.0, 0.0),
                            vec3f(0.0, 0.0, 1.0),
                            vec3f(0.0, 0.0, -1.0),
                        ] {
                            let weights: Vec<f32> = directions
                                .iter()
                                .map(|&(direction, visibility)| {
                                    visibility * (0.002 + axis.dot(direction).max(0.0))
                                })
                                .collect();
                            let total = weights.iter().sum::<f32>();
                            // Defensive mixture: (1-a) guided + a uniform,
                            // folded into the stored per-bin probability so
                            // the sampled CDF and the reported pdf stay one
                            // object and no shader changes. The cell guide is
                            // built at cell CENTRES: where a shading point's
                            // visibility disagrees with its cell (a reveal, a
                            // balcony underside) a purely guided pdf can be
                            // four orders of magnitude below uniform and one
                            // lucky sample becomes a firefly that takes
                            // thousands of frames to fade — the measured
                            // non-converging speckle in shadowed areas. The
                            // uniform component floors the solid-angle pdf
                            // at a/(2*PI) (about 0.008 at a = 0.05 — a 100x
                            // tighter bound on the worst sample weight) for
                            // the cost of ~5% of env samples spent probing
                            // officially-blocked bins. 0.1 measurably slowed
                            // the sunlit-quad 1/N variance decay; 0.05 keeps
                            // it (ratio 0.70 against the 1.1 gate).
                            const DEFENSIVE_UNIFORM: f32 = 0.05;
                            let uniform_bin = 1.0 / ENV_DIR_BINS as f32;
                            let mut cdf = 0.0f32;
                            for (bin, weight) in weights.into_iter().enumerate() {
                                let guided = if total > 0.0 {
                                    weight / total
                                } else {
                                    1.0 / ENV_DIR_BINS as f32
                                };
                                let select_pdf = (1.0 - DEFENSIVE_UNIFORM) * guided
                                    + DEFENSIVE_UNIFORM * uniform_bin;
                                cdf += select_pdf;
                                light.extend([bin as f32, solid_angle, select_pdf, cdf.min(1.0)]);
                            }
                            if let Some(last) = light.last_mut() {
                                *last = 1.0;
                            }
                        }
                    }
                }
            }
        }

        // Atlas + materials.
        let (atlas, rects) = build_atlas(&scene.images, max_texture_size);
        let mut mat = Vec::with_capacity(scene.materials.len().max(1) * MATERIAL_FLOATS);
        let mut rough_thin_glass = false;
        for m in &scene.materials {
            rough_thin_glass |= m.transmission > 0.0 && !m.solid && thin_glass_haze(m.roughness) > 0.0;
            mat.extend(material_rows(m, &rects).into_iter().flatten());
        }
        if mat.is_empty() {
            mat.extend(material_rows(&Material::diffuse([0.8; 3]), &rects).into_iter().flatten());
        }
        let has_masks = tri_material.iter().any(|&m| scene.materials.get(m as usize).is_some_and(|mm| mm.alpha_cutoff.is_some()));

        let area_lights = crate::lights::PackedLights::build(&scene.lights, origin, scene_scale);

        PackedScene {
            tri: DataTex::from_texels(tri),
            attr: DataTex::from_texels(attr),
            bvh: DataTex::from_texels(accel.texels()),
            mat: DataTex::from_texels(mat),
            light: DataTex::from_texels(if light.is_empty() { vec![0.0; 4] } else { light }),
            area_lights,
            n_lights,
            light_groups,
            rough_thin_glass,
            n_portals,
            env_grid_dim,
            env_min,
            env_inv_extent,
            atlas,
            volume,
            has_masks,
            raster_verts,
            raster_indices,
            accel,
            tri_material,
            tri_priority,
            tri_coplanar_group,
            tri_certain_blocker,
            tri_count,
            bounds,
            scene_scale,
            scene_area,
            origin,
            light_power,
            inv_light_power,
        }
    }
}

/// A medium the tracer can integrate, its box resolved: finite positive extents, finite
/// positive density, unit albedo and |g| below one. Anything else is reported and dropped.
fn validate_volume(volume: VolumeMedium, scene_bounds: (Vec3f, Vec3f)) -> Option<VolumeMedium> {
    let (lo, hi) = volume.bounds.unwrap_or(scene_bounds);
    let extent = hi - lo;
    let finite = [lo.x, lo.y, lo.z, hi.x, hi.y, hi.z, volume.density, volume.anisotropy]
        .iter()
        .chain(&volume.albedo)
        .all(|v| v.is_finite());
    if !finite || !(extent.x > 0.0 && extent.y > 0.0 && extent.z > 0.0) || !extent.length().is_finite() || !(volume.density > 0.0) {
        if volume.density != 0.0 {
            log!("raytrace: volume disabled, it needs a finite box of positive extent, a positive density and finite albedo and anisotropy: {volume:?}");
        }
        return None;
    }
    Some(VolumeMedium {
        bounds: Some((lo, hi)),
        density: volume.density,
        albedo: volume.albedo.map(|a| a.clamp(0.0, 1.0)),
        anisotropy: volume.anisotropy.clamp(-0.999, 0.999),
    })
}

/// The shared CPU and GPU material layout.
fn material_rows(m: &Material, rects: &[Option<[f32; 4]>]) -> [[f32; 4]; MATERIAL_ROWS] {
    let rect = |image: Option<usize>| image.and_then(|t| rects.get(t).copied().flatten());
    let unit = |v: f32, or: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { or };
    let base = rect(m.texture);
    let sss_scale = m.subsurface_scale.max(0.0);
    let normal_scale = if m.normal_scale.is_finite() { m.normal_scale } else { 1.0 };
    let strength = if m.normal_strength.is_finite() { m.normal_strength.clamp(0.0, 4.0) } else { 1.0 };
    let cutoff = match m.alpha_cutoff {
        Some(c) if c.is_finite() => c.max(0.0),
        _ => -1.0,
    };
    [
        [m.albedo[0], m.albedo[1], m.albedo[2], m.roughness.clamp(0.0, 1.0)],
        [m.emission[0], m.emission[1], m.emission[2], m.metal.clamp(0.0, 1.0)],
        [m.ior.max(1.0), m.transmission.clamp(0.0, 1.0), if base.is_some() { 1.0 } else { -1.0 }, if m.two_sided { 1.0 } else { 0.0 }],
        base.unwrap_or([0.0; 4]),
        [
            m.absorption[0].clamp(0.0, 1.0),
            m.absorption[1].clamp(0.0, 1.0),
            m.absorption[2].clamp(0.0, 1.0),
            if m.solid { 1.0 } else { 0.0 },
        ],
        rect(m.normal_texture).unwrap_or([0.0; 4]),
        rect(m.metal_rough_texture).unwrap_or([0.0; 4]),
        [cutoff, unit(m.base_alpha, 1.0), normal_scale * strength, unit(m.subsurface, 0.0)],
        [unit(m.subsurface_color[0], 1.0), unit(m.subsurface_color[1], 1.0), unit(m.subsurface_color[2], 1.0), 0.0],
        [
            m.specular_tint[0].clamp(0.0, 1.0),
            m.specular_tint[1].clamp(0.0, 1.0),
            m.specular_tint[2].clamp(0.0, 1.0),
            m.specular_ior_level.clamp(0.0, 2.0),
        ],
        [
            m.anisotropy.clamp(0.0, 0.99),
            m.anisotropy_rotation,
            m.alpha.clamp(0.0, 1.0),
            0.0,
        ],
        [
            m.coat_tint[0].clamp(0.0, 1.0),
            m.coat_tint[1].clamp(0.0, 1.0),
            m.coat_tint[2].clamp(0.0, 1.0),
            m.coat_weight.clamp(0.0, 1.0),
        ],
        [
            m.coat_roughness.clamp(0.0, 1.0),
            m.coat_ior.clamp(1.0, 3.0),
            m.sheen_weight.clamp(0.0, 1.0),
            m.sheen_roughness.clamp(0.0, 1.0),
        ],
        [
            m.sheen_tint[0].clamp(0.0, 1.0),
            m.sheen_tint[1].clamp(0.0, 1.0),
            m.sheen_tint[2].clamp(0.0, 1.0),
            m.subsurface_weight.clamp(0.0, 1.0),
        ],
        [
            (m.subsurface_radius[0].max(0.0) * sss_scale),
            (m.subsurface_radius[1].max(0.0) * sss_scale),
            (m.subsurface_radius[2].max(0.0) * sss_scale),
            m.subsurface_anisotropy.clamp(-0.9, 0.9),
        ],
        rect(m.roughness_texture).unwrap_or([0.0; 4]),
        [
            if m.shadow_catcher { 1.0 } else { 0.0 },
            if m.uses_extended_bsdf() { 1.0 } else { 0.0 },
            m.transmission_roughness.clamp(-1.0, 1.0),
            0.0,
        ],
    ]
}

/// Hit-time selection density, mirrored literally in the GPU shader. A
/// reciprocal multiply can differ by one rounding from the former division.
pub(crate) fn emission_pdf(emission: [f32; 3], area: f32, inv_light_power: f32) -> f32 {
    let lum = 0.2126 * emission[0] + 0.7152 * emission[1] + 0.0722 * emission[2];
    (lum * area).max(0.0) * inv_light_power
}

fn environment_bin_direction(up: Vec3f, bin: usize, theta_u: f32, phi_u: f32) -> Vec3f {
    let theta_bin = bin / ENV_PHI_BINS;
    let phi_bin = bin % ENV_PHI_BINS;
    let cos_theta = (theta_bin as f32 + theta_u) / ENV_THETA_BINS as f32;
    let sin_theta = (1.0 - cos_theta * cos_theta).sqrt();
    let phi = std::f32::consts::TAU * (phi_bin as f32 + phi_u) / ENV_PHI_BINS as f32;
    let local = vec3f(sin_theta * phi.cos(), sin_theta * phi.sin(), cos_theta);
    let n = up.normalize();
    let sign = if n.z >= 0.0 { 1.0 } else { -1.0 };
    let a = -1.0 / (sign + n.z);
    let b = n.x * n.y * a;
    let tangent = vec3f(1.0 + sign * n.x * n.x * a, sign * b, -sign * n.x);
    let bitangent = vec3f(b, sign + n.y * n.y * a, -n.y);
    tangent * local.x + bitangent * local.y + n * local.z
}

fn ray_reaches_environment(
    accel: &Bvh,
    scene: &SceneInput,
    mut origin: Vec3f,
    direction: Vec3f,
    mut skip: i32,
) -> bool {
    // The extra trace proves that the ray escaped after the last allowed hit.
    for _ in 0..=MAX_SHADOW_GLASS_HITS {
        let hit = accel.trace_skip(origin, direction, 0.0, accel.scene_scale * 5.0e6, false, skip);
        if hit.truncated {
            return false;
        }
        if !hit.is_hit() {
            return true;
        }
        let hit_tri = hit.tri as usize;
        let old_tri = accel.tri_order[hit_tri] as usize;
        let material = scene.tri_material.get(old_tri).copied().unwrap_or(0) as usize;
        // Importance only: a mask counts as a portal, never as proof of occlusion.
        if scene.materials.get(material).map_or(true, |m| m.transmission <= 0.0 && m.alpha_cutoff.is_none() && m.alpha >= 1.0) {
            return false;
        }
        origin = origin + direction * (hit.t + accel.scene_scale * 5.0e-7);
        skip = hit.tri;
    }
    false
}

/// Shelf-pack the images into one atlas (downscaling by 2 until it fits the
/// limit: `ATLAS_MAX` or the device's, a power of two). Every image gets a
/// duplicated one-texel gutter; returned rects address texel centres from the
/// first through the last source texel. An image of the wrong size is reported
/// and left out.
fn build_atlas(images: &[Image], max_texture_size: usize) -> (Option<Image>, Vec<Option<[f32; 4]>>) {
    let none = vec![None; images.len()];
    let valid: Vec<usize> = (0..images.len())
        .filter(|&i| {
            let im = &images[i];
            let ok = im.width > 0 && im.height > 0 && im.width.checked_mul(im.height) == Some(im.data.len());
            if !ok {
                log!("raytrace: image {i} left out, {}x{} with {} pixels", im.width, im.height, im.data.len());
            }
            ok
        })
        .collect();
    if valid.is_empty() {
        return (None, none);
    }
    let mut limit = 1usize;
    while limit * 2 <= max_texture_size.min(ATLAS_MAX) {
        limit *= 2;
    }
    let mut imgs: Vec<Image> = valid.iter().map(|&i| images[i].clone()).collect();
    let mut reductions = 0u32;
    loop {
        // Sort by height for shelves, remembering original indices.
        let mut order: Vec<usize> = (0..imgs.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(imgs[i].height + 2 * ATLAS_GUTTER));
        let mut placed: Vec<Option<(usize, usize)>> = vec![None; imgs.len()];
        let (mut x, mut y, mut shelf_h) = (0usize, 0usize, 0usize);
        let mut fits = true;
        for &i in &order {
            let im = &imgs[i];
            let outer_w = im.width + 2 * ATLAS_GUTTER;
            let outer_h = im.height + 2 * ATLAS_GUTTER;
            if outer_w > limit || outer_h > limit {
                fits = false;
                break;
            }
            if x + outer_w > limit {
                x = 0;
                y += shelf_h;
                shelf_h = 0;
            }
            if y + outer_h > limit {
                fits = false;
                break;
            }
            placed[i] = Some((x, y));
            x += outer_w;
            shelf_h = shelf_h.max(outer_h);
        }
        if fits {
            let total_h = (y + shelf_h).max(1);
            let w = limit.min(next_pow2(
                order
                    .iter()
                    .map(|&i| placed[i].unwrap().0 + imgs[i].width + 2 * ATLAS_GUTTER)
                    .max()
                    .unwrap_or(1),
            ));
            let h = next_pow2(total_h).min(limit);
            let mut data = vec![0u32; w * h];
            let mut rects = none;
            for (i, im) in imgs.iter().enumerate() {
                let (px, py) = placed[i].unwrap();
                for oy in 0..im.height + 2 * ATLAS_GUTTER {
                    let sy = oy.saturating_sub(ATLAS_GUTTER).min(im.height - 1);
                    for ox in 0..im.width + 2 * ATLAS_GUTTER {
                        let sx = ox.saturating_sub(ATLAS_GUTTER).min(im.width - 1);
                        data[(py + oy) * w + px + ox] = im.data[sy * im.width + sx];
                    }
                }
                // The outer top-left gutter corner (rect.xy minus one texel)
                // carries the image's LINEAR-space mean, sRGB-encoded so the
                // shader's decode recovers it exactly. Under heavy
                // minification a nearest fetch is a per-sample texel lottery
                // (a tiled roof at 760 repeats reads a random texel every
                // sample and never converges pixel-to-pixel); the shader
                // blends toward this mean as the pixel footprint grows —
                // the same value the accumulation would converge to anyway,
                // reached with zero variance.
                let mut sum = [0.0f64; 3];
                for texel in &im.data {
                    sum[0] += (((texel >> 16) & 255) as f64 / 255.0).powf(2.2);
                    sum[1] += (((texel >> 8) & 255) as f64 / 255.0).powf(2.2);
                    sum[2] += ((texel & 255) as f64 / 255.0).powf(2.2);
                }
                let n = im.data.len().max(1) as f64;
                let enc = |v: f64| ((v / n).powf(1.0 / 2.2) * 255.0 + 0.5) as u32;
                data[py * w + px] =
                    0xff00_0000 | (enc(sum[0]) << 16) | (enc(sum[1]) << 8) | enc(sum[2]);
                rects[valid[i]] = Some([
                    (px + ATLAS_GUTTER) as f32 / w as f32 + 0.5 / w as f32,
                    (py + ATLAS_GUTTER) as f32 / h as f32 + 0.5 / h as f32,
                    im.width.saturating_sub(1) as f32 / w as f32,
                    im.height.saturating_sub(1) as f32 / h as f32,
                ]);
            }
            if reductions > 0 {
                log!("raytrace: {} images halved {reductions} times to fit a {limit} px atlas", imgs.len());
            }
            return (Some(Image { width: w, height: h, data }), rects);
        }
        if imgs.iter().all(|im| im.width <= 1 && im.height <= 1) {
            log!("raytrace: {} images do not fit a {limit} px atlas; textures are off", imgs.len());
            return (None, none);
        }
        // Halve everything and retry.
        for im in imgs.iter_mut() {
            *im = downscale2(im);
        }
        reductions += 1;
    }
}

fn next_pow2(v: usize) -> usize {
    let mut p = 1;
    while p < v {
        p <<= 1;
    }
    p
}

fn downscale2(im: &Image) -> Image {
    let w = (im.width / 2).max(1);
    let h = (im.height / 2).max(1);
    let mut data = vec![0u32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0u32; 4];
            let mut n = 0;
            for dy in 0..2 {
                for dx in 0..2 {
                    let sx = (x * 2 + dx).min(im.width - 1);
                    let sy = (y * 2 + dy).min(im.height - 1);
                    let p = im.data[sy * im.width + sx];
                    acc[0] += p & 0xff;
                    acc[1] += (p >> 8) & 0xff;
                    acc[2] += (p >> 16) & 0xff;
                    acc[3] += p >> 24;
                    n += 1;
                }
            }
            data[y * w + x] = (acc[0] / n) | ((acc[1] / n) << 8) | ((acc[2] / n) << 16) | ((acc[3] / n) << 24);
        }
    }
    Image { width: w, height: h, data }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_pdf_matches_the_former_triangle_lane() {
        use crate::scene::Material;
        let mut scene = SceneInput::default();
        scene.materials = vec![Material::emissive([1.0; 3], 1.0), Material::emissive([0.2, 0.7, 0.4], 3.0)];
        scene.push_quad([[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]], 0);
        scene.push_quad([[0.0, 0.0, 1.0], [2.0, 0.0, 1.0], [2.0, 1.0, 1.0], [0.0, 1.0, 1.0]], 1);
        for mixed in [false, true] {
            scene.materials[1].emission = if mixed { [0.6, 2.1, 1.2] } else { [0.5; 3] };
            let packed = PackedScene::pack(&scene);
            for row in packed.light.data[..packed.n_lights * 4].chunks_exact(4) {
                let ti = row[0] as usize;
                let tri = &packed.accel.tris[ti];
                let area = Vec3f::cross(tri.v1 - tri.v0, tri.v2 - tri.v0).length() * 0.5;
                let e = scene.materials[packed.tri_material[ti] as usize].emission;
                let weight = ((0.2126 * e[0] + 0.7152 * e[1] + 0.0722 * e[2]) * area).max(0.0);
                let old_lane = weight / packed.light_power;
                let hit_pdf = emission_pdf(e, area, packed.inv_light_power);
                assert_eq!(hit_pdf, row[2], "triangle {ti}: hit MIS agrees with light selection");
                assert!(hit_pdf.to_bits().abs_diff(old_lane.to_bits()) <= 1,
                    "triangle {ti}: reciprocal multiplication is within one rounding of old t2.w");
                if !mixed {
                    assert_eq!(hit_pdf.to_bits(), old_lane.to_bits(),
                        "triangle {ti}: exact reciprocal preserves old t2.w bit for bit");
                }
            }
        }
    }

    #[test]
    fn cornell_packs_with_one_light_and_contiguous_leaves() {
        let s = SceneInput::cornell_box(false);
        let p = PackedScene::pack(&s);
        assert_eq!(p.tri_count, s.tri_count());
        assert_eq!(p.n_lights, 2, "the panel is two emissive triangles");
        assert_eq!(p.tri.width, DATA_W);
        assert_eq!(p.raster_verts.len(), p.tri_count * 24);
        // Every triangle texel's material id round-trips.
        for i in 0..p.tri_count {
            assert_eq!(p.tri.data[i * 12 + 3] as u32, p.tri_material[i]);
        }
        let pdf_sum: f32 = p.light.data[..p.n_lights * 4].chunks_exact(4).map(|l| l[2]).sum();
        assert!((pdf_sum - 1.0).abs() < 1.0e-6, "power-selection pdf sum {pdf_sum}");
    }

    #[test]
    fn atlas_has_duplicated_gutters_and_centre_rects() {
        let red = 0xffff_0000;
        let blue = 0xff00_00ff;
        let images = vec![
            Image { width: 1, height: 1, data: vec![red] },
            Image { width: 1, height: 1, data: vec![blue] },
        ];
        let (atlas, rects) = build_atlas(&images, ATLAS_MAX);
        let atlas = atlas.unwrap();
        for (i, expected) in [red, blue].into_iter().enumerate() {
            let r = rects[i].unwrap();
            let x = (r[0] * atlas.width as f32).floor() as usize;
            let y = (r[1] * atlas.height as f32).floor() as usize;
            for yy in y - 1..=y + 1 {
                for xx in x - 1..=x + 1 {
                    if (xx, yy) == (x - 1, y - 1) {
                        // The outer corner is the image's mean texel; for a
                        // one-colour image that IS the colour.
                        assert_eq!(atlas.data[yy * atlas.width + xx] & 0x00ff_ffff, expected & 0x00ff_ffff);
                        continue;
                    }
                    assert_eq!(atlas.data[yy * atlas.width + xx], expected);
                }
            }
        }
    }

    #[test]
    fn atlas_mean_corner_is_the_linear_mean() {
        // Half black, half white: the linear mean is 0.5, whose sRGB
        // encoding is (0.5)^(1/2.2) = 186.
        let images = vec![Image {
            width: 2,
            height: 1,
            data: vec![0xff00_0000, 0xffff_ffff],
        }];
        let (atlas, rects) = build_atlas(&images, ATLAS_MAX);
        let atlas = atlas.unwrap();
        let r = rects[0].unwrap();
        let x = (r[0] * atlas.width as f32).floor() as usize;
        let y = (r[1] * atlas.height as f32).floor() as usize;
        let corner = atlas.data[(y - 1) * atlas.width + x - 1];
        let g = (corner >> 8) & 255;
        assert!((g as i32 - 186).abs() <= 1, "mean corner green {g}");
    }

    #[test]
    fn georeferenced_scene_is_rebased_before_bvh_build() {
        let mut s = SceneInput::default();
        s.materials.push(crate::scene::Material::default());
        s.push_mesh(
            &[[1_000_000.0, 2_000_000.0, 10.0], [1_000_010.0, 2_000_000.0, 10.0], [1_000_000.0, 2_000_010.0, 10.0]],
            None,
            None,
            &[0, 1, 2],
            0,
        );
        let p = PackedScene::pack(&s);
        assert!(p.accel.tris[0].v0.x.abs() < 6.0 && p.accel.tris[0].v0.y.abs() < 6.0);
        let ro = vec3f(1_000_001.0, 2_000_001.0, 20.0) - p.origin;
        assert!(p.accel.trace(ro, vec3f(0.0, 0.0, -1.0), 100.0, false).is_hit());
    }

    #[test]
    fn coplanar_priority_reorders_with_the_bvh_and_reaches_both_gpu_paths() {
        let mut s = SceneInput::default();
        s.materials.push(crate::scene::Material::default());
        s.push_mesh(
            &[[-1.0, -1.0, 0.0], [1.0, -1.0, 0.0], [0.0, 1.0, 0.0]],
            None,
            None,
            &[0, 1, 2],
            0,
        );
        s.tri_priority[0] = 37;
        s.tri_coplanar_group[0] = 23;
        let p = PackedScene::pack(&s);
        assert_eq!(p.tri_priority, vec![37]);
        assert_eq!(p.tri_coplanar_group, vec![23]);
        assert_eq!(p.accel.priorities, vec![37]);
        assert_eq!(p.accel.coplanar_groups, vec![23]);
        assert_eq!(p.tri_certain_blocker, vec![true], "an opaque triangle in an all-opaque group");
        assert_eq!(p.attr.data[15], -1.0 - (23 * 4096 + 37) as f32, "ray shader group/priority lane, its sign the blocker bit");
        assert_eq!(p.raster_verts[3], 37.0, "hybrid primary priority lane");
    }

    #[test]
    fn emissive_selection_is_power_weighted() {
        let mut s = SceneInput::default();
        s.materials = vec![
            crate::scene::Material::emissive([1.0; 3], 1.0),
            crate::scene::Material::emissive([1.0; 3], 9.0),
        ];
        s.push_mesh(&[[-1.0, 0.0, 0.0], [0.0, 0.0, 0.0], [-1.0, 1.0, 0.0]], None, None, &[0, 1, 2], 0);
        s.push_mesh(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], None, None, &[0, 1, 2], 1);
        let p = PackedScene::pack(&s);
        let mut pdfs: Vec<f32> = p.light.data[..8].chunks_exact(4).map(|l| l[2]).collect();
        pdfs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!((pdfs[0] - 0.1).abs() < 1.0e-6 && (pdfs[1] - 0.9).abs() < 1.0e-6, "{pdfs:?}");
    }

    #[test]
    fn material_rows_hold_every_map_and_factor() {
        let flat = |w: usize, h: usize, c: u32| Image { width: w, height: h, data: vec![c; w * h] };
        let second = Material {
            albedo: [0.1, 0.2, 0.3], roughness: 0.4, emission: [1.0, 2.0, 3.0], metal: 0.5, ior: 1.25,
            transmission: 0.75, two_sided: true, texture: Some(0), absorption: [0.5, 0.25, 0.125], solid: true,
            normal_texture: Some(1), metal_rough_texture: Some(2), alpha_cutoff: Some(0.5), base_alpha: 0.875,
            normal_scale: 4.0, normal_strength: 0.5, roughness_texture: Some(2),
            transmission_roughness: 0.25, alpha: 0.75, coat_weight: 0.5, subsurface: 0.625, subsurface_color: [0.25, 0.5, 0.75], ..Default::default()
        };
        let mut scene = SceneInput {
            materials: vec![Material { texture: Some(0), ..Default::default() }, second],
            images: vec![flat(1, 1, 0x80ff_0000), flat(2, 2, 0xff00_ff00), flat(3, 1, 0xff00_00ff)],
            ..Default::default()
        };
        scene.push_mesh(&[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], None, Some(&[[-0.25, 0.0], [-0.25, 0.0], [-0.25, 0.0]]), &[0, 1, 2], 1);
        let p = PackedScene::pack(&scene);
        let row = |m: usize, r: usize| p.material_row(m, r);
        assert_eq!(row(1, 0), [0.1, 0.2, 0.3, 0.4]);
        assert_eq!(row(1, 1), [1.0, 2.0, 3.0, 0.5]);
        assert_eq!(row(1, 2), [1.25, 0.75, 1.0, 1.0]);
        assert_eq!(row(1, 3), row(0, 3), "one image, one rect");
        assert_eq!(row(1, 4), [0.5, 0.25, 0.125, 1.0]);
        assert_eq!(row(1, 7), [0.5, 0.875, 2.0, 0.625]);
        assert_eq!(row(1, 8), [0.25, 0.5, 0.75, 0.0]);
        assert_eq!(row(1, 10), [0.0, 0.0, 0.75, 0.0]);
        assert_eq!(row(1, 11), [1.0, 1.0, 1.0, 0.5]);
        assert_eq!(row(1, 15), row(1, 6));
        assert_eq!(row(1, 16), [0.0, 1.0, 0.25, 0.0]);
        assert_eq!(row(0, 16), [0.0, 0.0, -1.0, 0.0]);
        assert_eq!(row(0, 5), [0.0; 4]);
        assert_eq!(row(0, 6), [0.0; 4]);
        assert_eq!(row(0, 7), [-1.0, 1.0, 1.0, 0.0]);
        assert_eq!(row(0, 8), [1.0, 1.0, 1.0, 0.0]);
        // Every map's rect reads its own image, repeating, negative coordinates included.
        for (r, colour) in [(3, 0x80ff_0000), (5, 0xff00_ff00), (6, 0xff00_00ff)] {
            for uv in [vec2f(0.0, 0.0), vec2f(-0.25, 1.5), vec2f(0.999, -3.0)] {
                assert_eq!(p.map_texel(row(1, r), uv), Some(colour), "row {r} at {uv:?}");
            }
        }
        assert!(!p.covers(0, 0.2, 0.2), "alpha 128/255 times 0.875 is under the 0.5 cutoff");
    }

    #[test]
    fn atlas_respects_the_device_limit_and_leaves_bad_images_out() {
        let flat = |w: usize, h: usize| Image { width: w, height: h, data: vec![0xffff_ffff; w * h] };
        let bad = Image { width: 4, height: 4, data: vec![0; 3] };
        for limit in [64, 2048, 4096] {
            // Two images that only fit after halving, and a last shelf of 1x1 images.
            let images = vec![flat(limit, limit / 2), flat(limit, limit / 2), bad.clone(), flat(1, 1)];
            let (atlas, rects) = build_atlas(&images, limit);
            let atlas = atlas.unwrap();
            assert!(atlas.width <= limit && atlas.height <= limit, "{}x{} within {limit}", atlas.width, atlas.height);
            assert!(rects[0].is_some() && rects[1].is_some() && rects[3].is_some());
            assert_eq!(rects[2], None);
        }
        let ones = vec![flat(1, 1); 4];
        assert!(build_atlas(&ones, 8).0.is_some(), "2 x 2 shelves of 1x1 images fit 8 px");
        assert!(build_atlas(&ones, 4).0.is_none(), "four do not fit 4 px");
    }
}
