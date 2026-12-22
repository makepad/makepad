//! The renderer's input: one flat snapshot of a scene.
//!
//! App-agnostic on purpose. A model format `Scene`, a GLB, or a hand-built Cornell
//! box all reduce to the same triangle soup + material table + camera + sun.
//! Nothing here touches the GPU; `gpu.rs` packs a `SceneInput` into data
//! textures and `makepad-ray-bvh` builds the acceleration structure over it.
//!
//! Coordinate law: whatever the caller uses. The only orientation the tracer
//! needs is `up` (for the sky dome and the sun); a model format scene passes +Z, a
//! glTF passes +Y. Lengths are in scene units; a metre is the intended one.

use makepad_draw::*;

/// Thin sheets are fully hazy at this perceptual roughness.
pub const THIN_GLASS_FULL_HAZE_ROUGHNESS: f32 = 0.5;

/// Smooth window-to-rough-sheet mixture weight; zero roughness is an exact window.
pub fn thin_glass_haze(roughness: f32) -> f32 {
    let s = (roughness / THIN_GLASS_FULL_HAZE_ROUGHNESS).clamp(0.0, 1.0);
    s * s * (3.0 - 2.0 * s)
}

/// One physically based multi-layer material.
///
/// Supports anisotropic GGX microfacet specular (with F82 conductor edge-tint and
/// multi-scattering energy compensation), dielectric clearcoat, grazing microfiber
/// sheen, thin-walled or solid transmitting dielectrics (both smooth Snell/Fresnel
/// and rough microfacet BTDF with Beer-Lambert volume absorption), volumetric
/// random-walk subsurface scattering, stochastic alpha transparency, tangent-space
/// normal/roughness maps, and shadow-catcher compositing.
///
/// With `transmission > 0`, the default is thin glass: roughness mixes a Fresnel
/// window with a rough sheet; `albedo` tints transmission and diffuse scattering.
/// `solid` describes a closed, outward-wound dielectric boundary, with air
/// outside and this material inside. Solids must not overlap. The albedo/texture tint is ignored
/// for their transport; roughness 0 is a smooth boundary, a positive roughness a rough (GGX) one,
/// unless `transmission_roughness` overrides it. `metal` selects the share of hits that reflect as an opaque conductor instead.
#[derive(Clone, Debug, PartialEq)]
pub struct Material {
    /// Linear-space base colour (the tint for thin glass; metal F0 reflectance when `metal = 1`).
    pub albedo: [f32; 3],
    /// Perceptual roughness 0..1 (GGX alpha = r*r); also drives thin-sheet haze and rough solid glass.
    pub roughness: f32,
    /// 0 dielectric, 1 metal.
    pub metal: f32,
    /// Emitted radiance (linear RGB). Non-zero makes every triangle of the
    /// material a light the integrator samples explicitly.
    pub emission: [f32; 3],
    /// One run-time level shared by all materials in the group; 0 means none.
    /// `emission` is the reference emission at gain 1 and is never rewritten.
    /// Grouped materials reserve light records even while dark.
    pub light_group: u32,
    /// Index of refraction for the Fresnel term (1.5 = glass); an opaque dielectric's
    /// reflectance at normal incidence is ((ior - 1) / (ior + 1))^2 (0.04 at 1.5).
    pub ior: f32,
    /// 0 opaque .. 1 dielectric; scales each transmitted interface's weight.
    pub transmission: f32,
    /// Closed solid dielectric when transmitting; false preserves thin sheets.
    pub solid: bool,
    /// Perceptual microfacet roughness for solid dielectric transmission (`0` = smooth Snell glass,
    /// `> 0` = rough microfacet GGX BSDF/BTDF). Negative inherits the mapped surface roughness.
    pub transmission_roughness: f32,
    /// Linear RGB fraction retained after ONE scene unit inside a solid.
    /// Clamped to 0..1; Beer-Lambert transmittance is `absorption^distance`.
    /// `[1.0; 3]` is clear. Thin sheets ignore this field.
    pub absorption: [f32; 3],
    /// Base-colour image (index into `SceneInput::images`), multiplied with `albedo`.
    pub texture: Option<usize>,
    /// Explicit sidedness. Opaque architectural faces are front-facing;
    /// glazing and deliberately thin sheets are two-sided.
    pub two_sided: bool,
    /// Coverage mask: a hit is a hole when `base_alpha * texel alpha < cutoff`
    /// (equality is covered). `None` is an opaque surface.
    pub alpha_cutoff: Option<f32>,
    /// The base colour factor's alpha.
    pub base_alpha: f32,
    /// Tangent-space normal map (index into `SceneInput::images`).
    pub normal_texture: Option<usize>,
    /// Scales the normal map's x and y.
    pub normal_scale: f32,
    /// Metallic-roughness map: G times `roughness`, B times `metal`.
    pub metal_rough_texture: Option<usize>,
    /// Thin sheets only: the share of the diffuse energy sent through the sheet.
    pub subsurface: f32,
    /// Linear RGB of the light sent through; independent of `albedo`.
    pub subsurface_color: [f32; 3],
    /// Dielectric specular reflectance multiplier (`0.5` = exact physical F0 from `ior`).
    pub specular_ior_level: f32,
    /// Specular tint (tints dielectric specular and sets conductor F82 grazing edge-tint).
    pub specular_tint: [f32; 3],
    /// Surface microfacet anisotropy in `0..1` (`0` = isotropic, brushed/machined grain as -> 1).
    pub anisotropy: f32,
    /// Tangent-frame rotation for anisotropic grain in turns (`0..1` = `0..2π`).
    pub anisotropy_rotation: f32,
    /// Dielectric clearcoat layer weight in `0..1` (0 = off).
    pub coat_weight: f32,
    /// Clearcoat perceptual roughness in `0..1`.
    pub coat_roughness: f32,
    /// Clearcoat index of refraction (default `1.5`).
    pub coat_ior: f32,
    /// Linear tint applied to light passing through the clearcoat into the base.
    pub coat_tint: [f32; 3],
    /// Grazing microfiber / velvet sheen weight in `0..1` (0 = off).
    pub sheen_weight: f32,
    /// Sheen roughness in `0..1`.
    pub sheen_roughness: f32,
    /// Linear sheen tint.
    pub sheen_tint: [f32; 3],
    /// Volumetric random-walk subsurface scattering mix on diffuse dielectrics (`0..1`).
    pub subsurface_weight: f32,
    /// Relative RGB scattering mean free path ratios.
    pub subsurface_radius: [f32; 3],
    /// Mean free path scale in scene units (metres); `mfp = subsurface_radius * subsurface_scale`.
    pub subsurface_scale: f32,
    /// Henyey-Greenstein phase asymmetry `g` in `-0.9..0.9` for subsurface scattering.
    pub subsurface_anisotropy: f32,
    /// Stochastic opacity in `0..1` (`1.0` = fully opaque).
    pub alpha: f32,
    /// Shadow-catcher surface (captures direct/indirect shadow ratio onto the backdrop).
    pub shadow_catcher: bool,
    /// Multiplier on the normal map scale (`1.0` = nominal).
    pub normal_strength: f32,
    /// Optional roughness map (green channel multiplied with `roughness`; index into `SceneInput::images`).
    pub roughness_texture: Option<usize>,
}

impl Default for Material {
    fn default() -> Self {
        Self {
            albedo: [0.8, 0.8, 0.8],
            roughness: 0.6,
            metal: 0.0,
            emission: [0.0; 3],
            light_group: 0,
            ior: 1.5,
            transmission: 0.0,
            solid: false,
            transmission_roughness: -1.0,
            absorption: [1.0; 3],
            texture: None,
            two_sided: false,
            alpha_cutoff: None,
            base_alpha: 1.0,
            normal_texture: None,
            normal_scale: 1.0,
            metal_rough_texture: None,
            subsurface: 0.0,
            subsurface_color: [1.0; 3],
            specular_ior_level: 0.5,
            specular_tint: [1.0; 3],
            anisotropy: 0.0,
            anisotropy_rotation: 0.0,
            coat_weight: 0.0,
            coat_roughness: 0.03,
            coat_ior: 1.5,
            coat_tint: [1.0; 3],
            sheen_weight: 0.0,
            sheen_roughness: 0.5,
            sheen_tint: [1.0; 3],
            subsurface_weight: 0.0,
            subsurface_radius: [1.0, 0.5, 0.25],
            subsurface_scale: 0.0,
            subsurface_anisotropy: 0.0,
            alpha: 1.0,
            shadow_catcher: false,
            normal_strength: 1.0,
            roughness_texture: None,
        }
    }
}

impl Material {
    pub fn diffuse(rgb: [f32; 3]) -> Self {
        Self { albedo: rgb, roughness: 1.0, ..Default::default() }
    }
    pub fn emissive(rgb: [f32; 3], strength: f32) -> Self {
        Self {
            albedo: [0.0; 3],
            emission: [rgb[0] * strength, rgb[1] * strength, rgb[2] * strength],
            ..Default::default()
        }
    }
    pub fn glass(tint: [f32; 3]) -> Self {
        Self { albedo: tint, roughness: 0.0, transmission: 1.0, ior: 1.5, two_sided: true, ..Default::default() }
    }
    pub fn solid_glass(absorption: [f32; 3], ior: f32, roughness: f32) -> Self {
        Self {
            albedo: [1.0; 3],
            roughness,
            ior,
            transmission: 1.0,
            solid: true,
            transmission_roughness: roughness,
            absorption,
            two_sided: true,
            ..Default::default()
        }
    }
    pub fn brushed_metal(f0: [f32; 3], roughness: f32, anisotropy: f32) -> Self {
        Self {
            albedo: f0,
            roughness,
            metal: 1.0,
            anisotropy,
            ..Default::default()
        }
    }
    pub fn clearcoat_plastic(albedo: [f32; 3], roughness: f32, coat_weight: f32, coat_roughness: f32) -> Self {
        Self {
            albedo,
            roughness,
            coat_weight,
            coat_roughness,
            ..Default::default()
        }
    }
    pub fn subsurface(albedo: [f32; 3], roughness: f32, weight: f32, scale: f32) -> Self {
        Self {
            albedo,
            roughness,
            subsurface_weight: weight,
            subsurface_scale: scale,
            ..Default::default()
        }
    }
    pub fn shadow_catcher(albedo: [f32; 3], roughness: f32) -> Self {
        Self {
            albedo,
            roughness,
            shadow_catcher: true,
            ..Default::default()
        }
    }
    pub fn is_emissive(&self) -> bool {
        self.emission.iter().any(|&e| e > 0.0)
    }
    /// Whether this material uses any extended principled parameters beyond classic Lambert/GGX.
    pub fn uses_extended_bsdf(&self) -> bool {
        self.anisotropy > 0.0
            || self.coat_weight > 0.0
            || self.sheen_weight > 0.0
            || (self.subsurface_weight > 0.0 && self.subsurface_scale > 0.0)
            || (self.specular_ior_level - 0.5).abs() > 1.0e-5
            || self.specular_tint != [1.0, 1.0, 1.0]
            || self.alpha < 1.0
            || self.shadow_catcher
            || self.normal_texture.is_some()
            || self.roughness_texture.is_some()
    }
}

/// An 8-bit RGBA image for the texture atlas. Pixel layout is makepad's
/// `VecBGRAu8_32` (`a<<24 | r<<16 | g<<8 | b`), i.e. what
/// `makepad_draw::image_cache::ImageBuffer` decodes to.
#[derive(Clone, Debug)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u32>,
}

/// Thin-lens camera. `fov_y` is the vertical field of view in radians;
/// `focal_mm`/`f_stop` size the aperture the way a photographer thinks
/// (`lens_radius = focal / (2 f) / 1000 * bokeh_scale` scene units) and
/// `focus_dist` is where the plane of sharp focus sits, in scene units.
#[derive(Clone, Debug, PartialEq)]
pub struct Camera {
    pub pos: Vec3f,
    pub target: Vec3f,
    pub up: Vec3f,
    pub fov_y: f32,
    pub focal_mm: f32,
    pub f_stop: f32,
    pub focus_dist: f32,
    /// Exaggerates the physical aperture (1.0 = a real lens; buildings
    /// photographed at 24mm f/2.8 show almost no bokeh, the money shot
    /// usually wants 4..10).
    pub bokeh_scale: f32,
    /// 0 = round aperture, 5..9 = a bladed iris (polygonal highlights).
    pub blades: u32,
    /// `Some(height)`: orthographic, `height` scene units tall (aspect from
    /// the target). `None`: perspective.
    pub ortho_height: Option<f32>,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            pos: vec3f(0.0, 1.5, 6.0),
            target: vec3f(0.0, 1.0, 0.0),
            up: vec3f(0.0, 1.0, 0.0),
            fov_y: 45.0f32.to_radians(),
            focal_mm: 35.0,
            f_stop: 2.8,
            focus_dist: 6.0,
            bokeh_scale: 1.0,
            blades: 0,
            ortho_height: None,
        }
    }
}

impl Camera {
    /// Aperture radius in scene units.
    pub fn lens_radius(&self) -> f32 {
        if self.f_stop <= 0.0 {
            return 0.0;
        }
        self.focal_mm / (2.0 * self.f_stop) / 1000.0 * self.bokeh_scale
    }
    /// Orthonormal basis: (right, up, forward).
    pub fn basis(&self) -> (Vec3f, Vec3f, Vec3f) {
        let fwd = (self.target - self.pos).normalize();
        let mut right = Vec3f::cross(fwd, self.up);
        if right.length() < 1.0e-6 {
            right = Vec3f::cross(fwd, vec3f(1.0, 0.0, 0.0));
        }
        let right = right.normalize();
        let up = Vec3f::cross(right, fwd).normalize();
        (right, up, fwd)
    }
}

/// The sun + analytic sky. `dir` points TOWARD the sun (unit, world space).
#[derive(Clone, Debug, PartialEq)]
pub struct Sun {
    pub dir: Vec3f,
    /// Preetham turbidity, 2 = crisp mountain air, 6 = hazy city.
    pub turbidity: f32,
    /// Multiplies the whole sky+sun (radiance scale into scene units).
    pub sky_strength: f32,
    /// Sun disc irradiance relative to the sky's; ~4 is a clear day.
    pub sun_strength: f32,
}

impl Default for Sun {
    fn default() -> Self {
        Self {
            dir: vec3f(0.4, 0.7, 0.3).normalize(),
            turbidity: 2.5,
            sky_strength: 1.0,
            sun_strength: 4.0,
        }
    }
}

impl Sun {
    /// Sun direction from a local time of day (hours) and latitude, with the
    /// sun rising in +X and `up` as the zenith. Azimuth sweeps X→Z (or X→−Y
    /// for a Z-up world) so the shadows walk across the plan over the day.
    pub fn from_time(hours: f32, latitude_deg: f32, up: Vec3f) -> Vec3f {
        let lat = latitude_deg.to_radians();
        let ha = (hours - 12.0) / 12.0 * std::f32::consts::PI; // hour angle
        // Summer-ish declination so the sun gets high at noon.
        let decl = 15.0f32.to_radians();
        let elev = (lat.sin() * decl.sin() + lat.cos() * decl.cos() * ha.cos()).asin();
        let az = ha; // 0 at noon (south), negative = morning (east)
        // Build in a y-up frame: east = +X, up = +Y, south = +Z.
        let d = vec3f(-az.sin() * elev.cos(), elev.sin(), az.cos() * elev.cos());
        // Re-express for the scene's up vector.
        if up.z.abs() > up.y.abs() {
            vec3f(d.x, -d.z, d.y).normalize()
        } else {
            d.normalize()
        }
    }
}

/// One finite homogeneous participating medium, lit by single scattering. It is a
/// world box laid over the scene, independent of any surface's material.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VolumeMedium {
    /// World-space box (low, high); `None` takes the scene's bounds.
    pub bounds: Option<(Vec3f, Vec3f)>,
    /// Extinction per scene unit.
    pub density: f32,
    /// Fraction of the extinction that scatters.
    pub albedo: [f32; 3],
    /// Henyey-Greenstein `g`: positive scatters forward.
    pub anisotropy: f32,
}

impl Default for VolumeMedium {
    fn default() -> Self {
        Self { bounds: None, density: 0.0, albedo: [1.0; 3], anisotropy: 0.0 }
    }
}

/// The flat snapshot. Triangle `i` is `indices[3i..3i+3]`, uses
/// `tri_material[i]`. `normals`/`uvs` are per vertex and optional (empty
/// means flat normals / no uvs).
#[derive(Clone, Debug, Default)]
pub struct SceneInput {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    pub tri_material: Vec<u32>,
    /// Render-time coplanar priority. Inside the numeric/authoring tie
    /// window a candidate facing the ray beats one facing away (the exposed
    /// side of a stacked assembly is the one the viewer sees); among equal
    /// facings the higher priority wins. Zero disables prioritization.
    pub tri_priority: Vec<u16>,
    /// Measured overlap component. Priority is compared only for equal,
    /// non-zero groups, so unrelated nearby surfaces remain nearest-hit.
    pub tri_coplanar_group: Vec<u32>,
    pub materials: Vec<Material>,
    pub images: Vec<Image>,
    pub camera: Camera,
    pub sun: Sun,
    /// Analytical studio & physical light sources (rect softboxes, discs, spheres,
    /// spotlights, distant lights), importance-sampled via a spatial Light Tree.
    pub lights: Vec<crate::lights::Light>,
    /// World up (unit) — sky dome and sun elevation reference.
    pub up: Vec3f,
    pub volume: Option<VolumeMedium>,
}

impl SceneInput {
    pub fn tri_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn bounds(&self) -> (Vec3f, Vec3f) {
        let mut lo = vec3f(f32::MAX, f32::MAX, f32::MAX);
        let mut hi = vec3f(f32::MIN, f32::MIN, f32::MIN);
        for p in &self.positions {
            lo = vec3f(lo.x.min(p[0]), lo.y.min(p[1]), lo.z.min(p[2]));
            hi = vec3f(hi.x.max(p[0]), hi.y.max(p[1]), hi.z.max(p[2]));
        }
        if self.positions.is_empty() {
            return (Vec3f::default(), Vec3f::default());
        }
        (lo, hi)
    }

    /// Append a mesh with one material; returns nothing, indices are rebased.
    pub fn push_mesh(
        &mut self,
        positions: &[[f32; 3]],
        normals: Option<&[[f32; 3]]>,
        uvs: Option<&[[f32; 2]]>,
        indices: &[u32],
        material: u32,
    ) {
        let base = self.positions.len() as u32;
        // Keep the per-vertex arrays either fully present or fully absent.
        if !self.positions.is_empty() && self.normals.is_empty() && normals.is_some() {
            self.normals = vec![[0.0; 3]; self.positions.len()];
        }
        if !self.positions.is_empty() && self.uvs.is_empty() && uvs.is_some() {
            self.uvs = vec![[0.0; 2]; self.positions.len()];
        }
        self.positions.extend_from_slice(positions);
        match normals {
            Some(n) => self.normals.extend_from_slice(n),
            None if !self.normals.is_empty() => {
                self.normals.extend(std::iter::repeat([0.0; 3]).take(positions.len()))
            }
            None => {}
        }
        match uvs {
            Some(u) => self.uvs.extend_from_slice(u),
            None if !self.uvs.is_empty() => {
                self.uvs.extend(std::iter::repeat([0.0; 2]).take(positions.len()))
            }
            None => {}
        }
        for tri in indices.chunks_exact(3) {
            self.indices.extend([tri[0] + base, tri[1] + base, tri[2] + base]);
            self.tri_material.push(material);
            self.tri_priority.push(0);
            self.tri_coplanar_group.push(0);
        }
    }

    /// A quad from four corners (counter-clockwise seen from the front).
    pub fn push_quad(&mut self, c: [[f32; 3]; 4], material: u32) {
        self.push_mesh(&c, None, None, &[0, 1, 2, 0, 2, 3], material);
    }

    /// Re-express a Y-up scene as Z-up (x, y, z) → (x, -z, y): positions,
    /// normals, camera and sun, `up` = +Z. A diagnostic for the Z-up path.
    pub fn to_z_up(&mut self) {
        let f = |v: [f32; 3]| [v[0], -v[2], v[1]];
        for p in self.positions.iter_mut() {
            *p = f(*p);
        }
        for n in self.normals.iter_mut() {
            *n = f(*n);
        }
        let fv = |v: Vec3f| vec3f(v.x, -v.z, v.y);
        self.camera.pos = fv(self.camera.pos);
        self.camera.target = fv(self.camera.target);
        self.camera.up = fv(self.camera.up);
        self.sun.dir = fv(self.sun.dir);
        if let Some((lo, hi)) = self.volume.as_mut().and_then(|v| v.bounds.as_mut()) {
            // The negated axis swaps its extrema.
            (*lo, *hi) = (vec3f(lo.x, -hi.z, lo.y), vec3f(hi.x, -lo.z, hi.y));
        }
        for l in &mut self.lights {
            match &mut l.kind {
                crate::lights::LightKind::Rect { position, u_axis, v_axis } => {
                    *position = fv(*position);
                    *u_axis = fv(*u_axis);
                    *v_axis = fv(*v_axis);
                }
                crate::lights::LightKind::Disc { position, normal, .. } => {
                    *position = fv(*position);
                    *normal = fv(*normal);
                }
                crate::lights::LightKind::Sphere { position, .. } => {
                    *position = fv(*position);
                }
                crate::lights::LightKind::Spot { position, direction, .. } => {
                    *position = fv(*position);
                    *direction = fv(*direction);
                }
                crate::lights::LightKind::Distant { direction, .. } => {
                    *direction = fv(*direction);
                }
            }
        }
        self.up = vec3f(0.0, 0.0, 1.0);
    }

    /// Flat normals for every vertex that has none (zero length): the face
    /// normal, un-averaged, so a `SceneInput` built from quads shades right.
    pub fn ensure_normals(&mut self) {
        if self.normals.len() != self.positions.len() {
            self.normals = vec![[0.0; 3]; self.positions.len()];
        }
        let mut acc = vec![Vec3f::default(); self.positions.len()];
        for tri in self.indices.chunks_exact(3) {
            let p = |i: u32| {
                let v = self.positions[i as usize];
                vec3f(v[0], v[1], v[2])
            };
            let n = Vec3f::cross(p(tri[1]) - p(tri[0]), p(tri[2]) - p(tri[0]));
            for &i in tri {
                acc[i as usize] = acc[i as usize] + n;
            }
        }
        for (i, n) in self.normals.iter_mut().enumerate() {
            if n[0] == 0.0 && n[1] == 0.0 && n[2] == 0.0 {
                let a = acc[i];
                let l = a.length();
                if l > 0.0 {
                    *n = [a.x / l, a.y / l, a.z / l];
                }
            }
        }
    }

    /// The classic Cornell box (Y up, 2 units wide, camera at the open front),
    /// with an emissive ceiling panel. `glass_sphere` swaps the tall block
    /// for a thin-glass sphere so the window path gets exercised.
    pub fn cornell_box(glass_sphere: bool) -> SceneInput {
        let mut s = SceneInput { up: vec3f(0.0, 1.0, 0.0), ..Default::default() };
        s.materials = vec![
            Material::diffuse([0.73, 0.73, 0.73]), // 0 white
            Material::diffuse([0.65, 0.05, 0.05]), // 1 red
            Material::diffuse([0.12, 0.45, 0.15]), // 2 green
            Material::emissive([1.0, 0.85, 0.6], 18.0), // 3 light
            Material::glass([0.9, 0.95, 1.0]),     // 4 glass
        ];
        // floor, ceiling, back, left(red), right(green)
        s.push_quad([[-1.0, 0.0, -1.0], [-1.0, 0.0, 1.0], [1.0, 0.0, 1.0], [1.0, 0.0, -1.0]], 0);
        s.push_quad([[-1.0, 2.0, -1.0], [1.0, 2.0, -1.0], [1.0, 2.0, 1.0], [-1.0, 2.0, 1.0]], 0);
        s.push_quad([[-1.0, 0.0, -1.0], [1.0, 0.0, -1.0], [1.0, 2.0, -1.0], [-1.0, 2.0, -1.0]], 0);
        s.push_quad([[-1.0, 0.0, 1.0], [-1.0, 0.0, -1.0], [-1.0, 2.0, -1.0], [-1.0, 2.0, 1.0]], 1);
        s.push_quad([[1.0, 0.0, -1.0], [1.0, 0.0, 1.0], [1.0, 2.0, 1.0], [1.0, 2.0, -1.0]], 2);
        // light panel just under the ceiling
        let (l, y) = (0.3, 1.995);
        s.push_quad([[-l, y, -l], [l, y, -l], [l, y, l], [-l, y, l]], 3);
        // short block
        push_box(&mut s, vec3f(0.35, 0.0, 0.3), vec3f(0.5, 0.6, 0.5), -18.0f32.to_radians(), 0);
        if glass_sphere {
            push_sphere(&mut s, vec3f(-0.4, 0.45, -0.2), 0.45, 24, 4);
        } else {
            push_box(&mut s, vec3f(-0.4, 0.0, -0.3), vec3f(0.5, 1.2, 0.5), 17.0f32.to_radians(), 0);
        }
        s.ensure_normals();
        s.camera = Camera {
            pos: vec3f(0.0, 1.0, 3.9),
            target: vec3f(0.0, 1.0, 0.0),
            up: vec3f(0.0, 1.0, 0.0),
            fov_y: 39.0f32.to_radians(),
            focus_dist: 3.9,
            f_stop: 16.0,
            ..Default::default()
        };
        // No sun: the box is closed, the panel is the only light.
        s.sun = Sun { sky_strength: 0.0, sun_strength: 0.0, ..Default::default() };
        s
    }

    /// The furnace: a white diffuse sphere alone under a uniform white sky.
    /// Every pixel of the sphere must converge to exactly the sky radiance.
    pub fn furnace() -> SceneInput {
        let mut s = SceneInput { up: vec3f(0.0, 1.0, 0.0), ..Default::default() };
        s.materials = vec![Material::diffuse([1.0, 1.0, 1.0])];
        push_sphere(&mut s, vec3f(0.0, 0.0, 0.0), 1.0, 32, 0);
        s.ensure_normals();
        s.camera = Camera {
            pos: vec3f(0.0, 0.0, 4.0),
            target: vec3f(0.0, 0.0, 0.0),
            fov_y: 40.0f32.to_radians(),
            f_stop: 0.0,
            ..Default::default()
        };
        s
    }
}

/// Axis-aligned box rotated about Y around its base centre.
pub fn push_box(s: &mut SceneInput, base: Vec3f, size: Vec3f, rot_y: f32, material: u32) {
    let (c, sn) = (rot_y.cos(), rot_y.sin());
    let corner = |x: f32, y: f32, z: f32| {
        let (lx, lz) = ((x - 0.5) * size.x, (z - 0.5) * size.z);
        [base.x + lx * c - lz * sn, base.y + y * size.y, base.z + lx * sn + lz * c]
    };
    let faces: [[[f32; 3]; 4]; 6] = [
        [corner(0.0, 0.0, 1.0), corner(1.0, 0.0, 1.0), corner(1.0, 1.0, 1.0), corner(0.0, 1.0, 1.0)], // +z
        [corner(1.0, 0.0, 0.0), corner(0.0, 0.0, 0.0), corner(0.0, 1.0, 0.0), corner(1.0, 1.0, 0.0)], // -z
        [corner(1.0, 0.0, 1.0), corner(1.0, 0.0, 0.0), corner(1.0, 1.0, 0.0), corner(1.0, 1.0, 1.0)], // +x
        [corner(0.0, 0.0, 0.0), corner(0.0, 0.0, 1.0), corner(0.0, 1.0, 1.0), corner(0.0, 1.0, 0.0)], // -x
        [corner(0.0, 1.0, 1.0), corner(1.0, 1.0, 1.0), corner(1.0, 1.0, 0.0), corner(0.0, 1.0, 0.0)], // +y
        [corner(0.0, 0.0, 0.0), corner(1.0, 0.0, 0.0), corner(1.0, 0.0, 1.0), corner(0.0, 0.0, 1.0)], // -y
    ];
    for f in faces {
        s.push_quad(f, material);
    }
}

/// UV sphere with smooth normals.
pub fn push_sphere(s: &mut SceneInput, center: Vec3f, radius: f32, segs: u32, material: u32) {
    let rings = segs / 2;
    let mut pos = Vec::new();
    let mut nrm = Vec::new();
    let mut idx = Vec::new();
    for r in 0..=rings {
        let v = r as f32 / rings as f32;
        let theta = v * std::f32::consts::PI;
        for sg in 0..=segs {
            let u = sg as f32 / segs as f32;
            let phi = u * std::f32::consts::TAU;
            let n = vec3f(theta.sin() * phi.cos(), theta.cos(), theta.sin() * phi.sin());
            nrm.push([n.x, n.y, n.z]);
            pos.push([center.x + n.x * radius, center.y + n.y * radius, center.z + n.z * radius]);
        }
    }
    let w = segs + 1;
    for r in 0..rings {
        for sg in 0..segs {
            let a = r * w + sg;
            let b = a + w;
            // Counter-clockwise from outside; geometric and smooth normals
            // agree so one-sided opaque spheres remain visible.
            idx.extend([a, a + 1, b, a + 1, b + 1, b]);
        }
    }
    s.push_mesh(&pos, Some(&nrm), None, &idx, material);
}
