//! CPU-built clustered forward lighting. No geometry prepass, readback or compute
//! dependency. The texture ABI is shared by native and web backends.
//!
//! Flat views use frustum tiles and logarithmic depth. XR currently has no host
//! eye-projection snapshot (the backend late-latches it), so it uses a conservative
//! world-space grid over light influence instead of incorrectly using the flat
//! camera. The same fragment lookup works for both eyes and for MR stage scaling.
use crate::lightmap::{AreaEmitter, LmLight};
use makepad_draw::*;

const TEXTURE_WIDTH: usize = 256;
/// A put-back that leaves the texture's pending upload as it was.
const NO_TEXELS_CHANGED: RectUsize = RectUsize::new(PointUsize::new(0, 0), SizeUsize::new(0, 0));
pub const MAX_CLUSTER_LIGHTS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClusterConfig {
    pub tiles_x: usize,
    pub tiles_y: usize,
    pub slices: usize,
    pub lights_per_cluster: usize,
    pub max_lights: usize,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            tiles_x: 16,
            tiles_y: 9,
            slices: 24,
            lights_per_cluster: 32,
            max_lights: 1024,
        }
    }
}

impl ClusterConfig {
    fn clamped(self) -> Self {
        Self {
            tiles_x: self.tiles_x.clamp(1, 32),
            tiles_y: self.tiles_y.clamp(1, 24),
            slices: self.slices.clamp(2, 32),
            lights_per_cluster: self.lights_per_cluster.clamp(1, MAX_CLUSTER_LIGHTS),
            max_lights: self.max_lights.clamp(1, 4096),
        }
    }
    fn count(self) -> usize {
        self.tiles_x * self.tiles_y * self.slices
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ClusterStats {
    pub shadows: crate::local_shadows::LocalShadowStats,
    pub lights: usize,
    pub occupied_clusters: usize,
    pub references: usize,
    pub max_lights_in_cluster: usize,
    /// Each omitted light/cluster intersection, not just the number of cells.
    pub overflow_references: usize,
    pub rejected_lights: usize,
    pub build_us: u64,
    pub upload_bytes: usize,
    pub world_grid: bool,
}

#[derive(Clone, Copy, Default)]
struct Bounds {
    min: Vec3f,
    max: Vec3f,
}

/// Whether box `b` lies wholly outside the cone at `apex` along unit `axis`
/// with half angle (sin, cos): the box's bounding sphere is tested, so the
/// answer is conservative (a box it keeps may still miss the cone).
fn outside_cone(b: Bounds, apex: Vec3f, axis: Vec3f, sin: f32, cos: f32) -> bool {
    let center = (b.min + b.max) * 0.5;
    let radius = (b.max - b.min).length() * 0.5;
    let v = center - apex;
    let along = v.dot(axis);
    let across = (v.dot(v) - along * along).max(0.0).sqrt();
    along < -radius || cos * across - along * sin > radius
}

fn finite(v: Vec3f) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}
fn valid_light(l: &LmLight) -> bool {
    finite(l.pos)
        && finite(l.color)
        && finite(l.dir)
        && l.radius.is_finite()
        && l.radius > 0.0
        && l.spot.is_finite()
        && l.cone.map_or(true, |(inner,outer)| inner.is_finite() && outer.is_finite()
            && inner >= 0.0 && inner <= outer && outer > 0.0 && outer <= 90.0)
        && l.pos.length().is_finite()
        && (l.radius * l.radius).is_finite()
        && l.color.x.max(l.color.y).max(l.color.z) > 0.0
        && l.area.map_or(true, |area| valid_area(area, l.dir))
}
/// The table keeps a tube's radius and a rectangle's half height as `-5 -
/// size`: one that rounds away there is not a size the shader can read.
fn valid_area(area: AreaEmitter, dir: Vec3f) -> bool {
    let axis = |a: Vec3f| finite(a) && a.length() > 1.0e-6;
    let span = |v: f32| v.is_finite() && v > 0.0;
    let valid = match area {
        AreaEmitter::LegacyRect(a) => axis(a.tangent) && axis(dir) && span(a.half_width) && a.half_height.is_finite() && a.half_height >= 0.0,
        AreaEmitter::Rect(a) => axis(a.tangent) && axis(dir) && span(a.half_width) && span(a.half_height) && -5.0 - a.half_height < -5.0,
        AreaEmitter::Tube { axis: a, half_length, radius } => axis(a) && span(half_length) && span(radius) && -5.0 - radius < -5.0,
    };
    if !valid && first_report(id!(clustered_area_size).0) {
        log!("clustered lighting: an area light with no representable size or axis is omitted");
    }
    valid
}
fn row(m: &Mat4f, i: usize) -> Vec4f {
    vec4(m.v[i], m.v[4 + i], m.v[8 + i], m.v[12 + i])
}
#[cfg(test)]
fn dot_row(r: Vec4f, p: Vec3f) -> f32 {
    r.x * p.x + r.y * p.y + r.z * p.z + r.w
}
fn distance_squared(b: Bounds, p: Vec3f) -> f32 {
    let x = (b.min.x - p.x).max(0.0).max(p.x - b.max.x);
    let y = (b.min.y - p.y).max(0.0).max(p.y - b.max.y);
    let z = (b.min.z - p.z).max(0.0).max(p.z - b.max.z);
    x * x + y * y + z * z
}

fn valid_camera(camera: Option<(Mat4f, Mat4f)>) -> Option<(Mat4f, Mat4f)> {
    camera
        .filter(|(v, p)| v.v.iter().chain(p.v.iter()).all(|x| x.is_finite()))
        .filter(|(_, p)| p.v[0].abs() > 1.0e-6 && p.v[5].abs() > 1.0e-6)
}

/// A lamp's three table texels (position and range, colour and angular
/// term, direction and mode), as `cluster_falloff` and the lit lanes decode them.
pub(crate) fn light_texels(l: &LmLight) -> [f32; 12] {
    let dir = if l.dir.length() > 1.0e-8 {
        l.dir.normalize()
    } else {
        vec3f(0.0, -1.0, 0.0)
    };
    let (angular, mode) = match (l.spot < 0.0, l.cone) {
        (true, None) => (0.0, -2.0),
        (true, Some((inner, outer))) => (outer.to_radians().cos(), inner.to_radians().cos()),
        (false, Some((inner, outer))) => (outer.to_radians().cos(), -3.0-inner.to_radians().cos()),
        (false, None) => (l.spot.clamp(0.0,1.0), -1.0),
    };
    // Area emitters are mode < -4.5 and told apart by the colour's w:
    // below 3.5 a world rectangle (w = its tangent's angle about the
    // normal), 4 a tube, above 4.5 a rectangle (w = 8 + the angle).
    // A rectangle's direction is its normal times the half width and
    // mode = -5 - half height; a tube's is its axis times the half
    // length and mode = -5 - radius (see cluster_area, cluster_emitter).
    let (angular, mode, dir) = match l.area {
        Some(AreaEmitter::LegacyRect(a)) => (a.angle_about(dir), -5.0 - a.half_height, dir * a.half_width),
        Some(AreaEmitter::Rect(a)) => (8.0 + a.angle_about(dir), -5.0 - a.half_height, dir * a.half_width),
        Some(AreaEmitter::Tube { axis, half_length, radius }) => (4.0, -5.0 - radius, axis.normalize() * half_length),
        None => (angular, mode, dir),
    };
    [
        l.pos.x,
        l.pos.y,
        l.pos.z,
        l.radius,
        l.color.x.max(0.0),
        l.color.y.max(0.0),
        l.color.z.max(0.0),
        angular,
        dir.x,
        dir.y,
        dir.z,
        mode,
    ]
}

/// Per-view data. Reuses all list storage; no allocations per object or cluster.
pub(crate) struct ClusterGrid {
    camera: Option<(Mat4f, Mat4f)>,
    config: ClusterConfig,
    bounds: Vec<Bounds>,
    counts: Vec<usize>,
    indices: Vec<usize>,
    scores: Vec<f32>,
    rows: [Vec4f; 4],
    depth_row: Vec4f,
    near: f32,
    far: f32,
    log_scale: f32,
    /// The lens (projection bits) and grid `bounds` holds the view-space
    /// cluster boxes of: they follow nothing else, so a camera that moves
    /// under a steady lens reuses them. None while unbuilt, or holding a
    /// world grid's boxes (those follow the lights).
    bounds_lens: Option<([u32; 16], ClusterConfig)>,
    world_grid: bool,
    texture: Option<Texture>,
    texture_height: usize,
    light_texel: usize,
    /// The lamps' cookie records (one texel each after their three), or
    /// `shadow_texel` when no lamp wears a cookie.
    cookie_texel: usize,
    shadow_texel: usize,
    wrote_shadow_rows: bool,
    /// The buffer the next table is packed into: after an upload it holds the table the
    /// texture held before, so each frame packs without allocating.
    scratch: Vec<f32>,
    stats: ClusterStats,
    /// The texture holds an empty grid (no light in any cluster): a frame
    /// with no lights again has nothing new to pack or upload.
    uploaded_empty: bool,
}

struct ViewGrid {
    pass: DrawPassId,
    drawing: u64,
    grid: ClusterGrid,
}

/// The frame's light list and shadow atlas, shared by all its cameras.
pub struct ClusteredLights {
    pub(crate) shadows: crate::local_shadows::LocalShadows,
    lights: Vec<LmLight>,
    active: Vec<bool>,
    scene: ClusterGrid,
    /// The lights per cluster the host asked for, and the tier's ceiling on them.
    asked_per_cluster: usize,
    tier_per_cluster: usize,
    views: Vec<ViewGrid>,
    /// The view grid `bind` takes (None: the scene's), for one draw.
    bound: Option<usize>,
    /// The drawing whose scene draw last built this set (None before any).
    pub(crate) drawing: Option<u64>,
    /// The lighting convention every lit lane reads (`lin_ctl`; see
    /// `Renderer::lin_ctl`), bound together with the cluster uniforms.
    pub(crate) lin_ctl: [f32; 4],
    /// The surfaces' texture detail (`lod_ctl`), bound with it.
    pub(crate) lod_ctl: [f32; 2],
    /// This frame's keyed atlas levels and last level (zero without a Map key).
    pub(crate) key_spec: [f32; 2],
    /// The bound atlas's key colour and fit (`Renderer::ibl_key_tint`).
    pub(crate) key_tint: [f32; 4],
    /// HDR height fog (`fog_ctl`, `fog_eye`), bound with the cluster uniforms.
    pub(crate) fog_ctl: [f32; 4],
    pub(crate) fog_eye: [f32; 4],
    /// Aerial perspective (scene_fogged): the direction toward the sun and
    /// the forward-scatter strength; the sun's hue (unit max) and the
    /// wavelength spread of the extinction. Zero w = plain fog.
    pub(crate) fog_sun: [f32; 4],
    pub(crate) fog_glow: [f32; 4],
    /// The water every lit surface below it is seen through (`uw_ctl`,
    /// `uw_rect`, `uw_color`; renderer/water.rs `water_column`).
    pub(crate) uw: [[f32; 4]; 3],
    /// The scene's weather (`weather`, `weather_ctl`; shaders/weathering.rs).
    pub(crate) weather: [[f32; 4]; 2],
    /// The light cookie atlas, the sun's and the lamps' cookies and the
    /// water's caustic tile (cookies.rs), bound with the cluster uniforms.
    pub cookies: crate::cookies::Cookies,
}

impl Default for ClusterGrid {
    fn default() -> Self {
        Self {
            camera: None,
            config: ClusterConfig::default(),
            bounds: Vec::new(),
            counts: Vec::new(),
            indices: Vec::new(),
            scores: Vec::new(),
            rows: [Vec4f::default(); 4],
            depth_row: Vec4f::default(),
            near: 2.0,
            far: 1000.0,
            log_scale: 1.0,
            bounds_lens: None,
            world_grid: false,
            texture: None,
            texture_height: 0,
            light_texel: 0,
            cookie_texel: 0,
            shadow_texel: 0,
            wrote_shadow_rows: false,
            scratch: Vec::new(),
            stats: ClusterStats::default(),
            uploaded_empty: false,
        }
    }
}

impl Default for ClusteredLights {
    fn default() -> Self {
        Self {
            shadows: Default::default(),
            lights: Vec::new(),
            active: Vec::new(),
            scene: ClusterGrid::default(),
            asked_per_cluster: ClusterConfig::default().lights_per_cluster,
            tier_per_cluster: MAX_CLUSTER_LIGHTS,
            views: Vec::new(),
            bound: None,
            drawing: None,
            lin_ctl: [0.0, 1.0, 1.0, 1.0],
            lod_ctl: [0.0, 1.0],
            key_spec: [0.0; 2],
            key_tint: [0.0; 4],
            fog_ctl: [0.0; 4],
            fog_eye: [0.0; 4],
            fog_sun: [0.0; 4],
            fog_glow: [0.0; 4],
            uw: [[0.0; 4]; 3],
            weather: [[0.0; 4]; 2],
            cookies: Default::default(),
        }
    }
}

impl ClusteredLights {
    pub(crate) fn gi_light_ids(&self,center:Vec3f)->[f32;8] {
        // Stable top eight, matching the old descending stable sort without
        // allocating or sorting all lights on every GI frame.
        let mut ranked = [(f32::NEG_INFINITY, -1.0); 8];
        for (i, l) in self.lights.iter().enumerate() {
            if !self.shadows.records.get(i).is_some_and(|r| r.count > 0) { continue; }
            let score = l.color.x.max(l.color.y).max(l.color.z) / (1.0 + (l.pos-center).length());
            if let Some(slot) = ranked.iter().position(|&(s, id)| id < 0.0 || score.total_cmp(&s).is_gt()) {
                ranked.copy_within(slot..7, slot+1);
                ranked[slot] = (score, i as f32);
            }
        }
        ranked.map(|(_, id)| id)
    }
    /// The three RGBA texels per lamp that relight reads, in its light-index order.
    pub(crate) fn gi_light_texels<'a>(&self, cx: &'a mut Cx) -> &'a [f32] {
        let Some(texture) = &self.scene.texture else { return &[] };
        match texture.get_format(cx) {
            TextureFormat::VecRGBAf32 { data: Some(table), .. } => {
                table.get(self.scene.light_texel * 4..self.scene.cookie_texel * 4).unwrap_or(&[])
            }
            _ => &[],
        }
    }
    pub(crate) fn parent_shadows(&self,cx:&mut Cx,parent:DrawPassId){self.shadows.parent_to(cx,parent);}
    pub fn set_config(&mut self, config: ClusterConfig) {
        let config = config.clamped();
        self.asked_per_cluster = config.lights_per_cluster;
        self.scene.config = ClusterConfig { lights_per_cluster: config.lights_per_cluster.min(self.tier_per_cluster), ..config };
    }

    /// The tier's ceiling on the lights one cluster lists (`TierBudget::lights_per_cluster`); a
    /// host's own [`ClusterConfig`] may ask for fewer. A cluster over it keeps its strongest
    /// lights (see `assign`), and the frame's budget its most visible (`filter_lights`).
    pub fn set_tier_lights_per_cluster(&mut self, cap: usize) {
        self.tier_per_cluster = cap.clamp(1, MAX_CLUSTER_LIGHTS);
        self.scene.config.lights_per_cluster = self.asked_per_cluster.min(self.tier_per_cluster);
    }
    pub fn config(&self) -> ClusterConfig {
        self.scene.config
    }
    pub fn stats(&self) -> ClusterStats {
        self.scene.stats
    }

    pub fn render_shadows(&mut self,cx:&mut CxDraw,eye:Vec3f,statics:&[crate::gpu_lightmap::GpuBakeMesh],movers:&[crate::gpu_lightmap::GpuLmMover]) {
        self.render_shadow_casters(cx, eye, crate::local_shadows::Casters::Slice(statics), movers);
        let grid = &mut self.scene;
        if grid.texture.is_none() { return; }
        let metadata = self.shadows.metadata();
        if metadata.is_empty() && !grid.wrote_shadow_rows { return; }
        let old_height = grid.texture_height;
        let mut data = grid.take_data();
        grid.copy_table(cx.cx, &mut data);
        grid.write_shadow_metadata(&mut data, metadata);
        grid.upload(cx.cx, data, old_height);
    }

    fn render_shadow_casters(
        &mut self, cx: &mut CxDraw, eye: Vec3f, statics: crate::local_shadows::Casters<'_>,
        movers: &[crate::gpu_lightmap::GpuLmMover],
    ) {
        self.active.clear();
        let grid = &mut self.scene;
        if self.lights.iter().any(|light| light.shadows) {
            self.active.resize(self.lights.len(), false);
            for (cell, &count) in grid.counts.iter().enumerate() {
                for k in 0..count {
                    self.active[grid.indices[cell * grid.config.lights_per_cluster + k]] = true;
                }
            }
        }
        self.shadows.render_casters(cx, &self.lights, &self.active, eye, statics, movers);
        grid.stats.shadows = self.shadows.stats;
    }

    fn filter_lights(&mut self, lights: &[LmLight], camera: Option<(Mat4f, Mat4f)>) -> usize {
        self.lights.clear();
        let mut rejected = 0;
        let max_lights = self.scene.config.max_lights;
        for light in lights {
            // A lamp its photocell switched off is no fault: nothing to draw or report.
            if light.color == Vec3f::default() { continue; }
            if valid_light(light) {
                self.lights.push(light.clone());
            } else {
                rejected += 1;
            }
        }
        if rejected > 0 && first_report(id!(clustered_invalid_lights).0) {
            log!("clustered lighting: {} invalid lights omitted", rejected);
        }
        // Below the GPU bound no ranking or reordering is needed. Only an
        // overflowing frame pays linear partial selection over valid lights.
        if self.lights.len() > max_lights {
            let omitted = self.lights.len() - max_lights;
            let eye = valid_camera(camera).map(|(v, _)| v.invert().transform_vec4(vec4(0.0, 0.0, 0.0, 1.0)).to_vec3f());
            self.lights.select_nth_unstable_by(max_lights, |a, b| {
                b.view_contribution(eye).total_cmp(&a.view_contribution(eye))
            });
            self.lights.truncate(max_lights);
            rejected += omitted;
            if first_report(id!(clustered_frame_light_budget).0) {
                log!("{omitted} lights over the {}-light frame budget: the {} that count most for this view are drawn", max_lights, max_lights);
            }
        }
        rejected
    }

    fn build(&mut self, lights: &[LmLight], camera: Option<(Mat4f, Mat4f)>) {
        let rejected = self.filter_lights(lights, camera);
        self.cookies.match_lights(&self.lights);
        self.scene.assign(&self.lights, camera);
        self.scene.stats.rejected_lights = rejected;
    }

    pub fn update(
        &mut self,
        cx: &mut Cx,
        lights: &[LmLight],
        view: Option<(Mat4f, Mat4f)>,
    ) -> ClusterStats {
        let start = Cx::monotonic_now();
        self.begin_update(cx, lights, view);
        self.finish_update(cx);
        self.scene.stats.build_us = ((Cx::monotonic_now() - start) * 1_000_000.0) as u64;
        self.scene.stats
    }

    /// The scene knows both inputs at once. Pack the grid and this frame's
    /// shadow rows in one pass so a moving lamp never copies the whole table.
    pub(crate) fn update_with_shadows(
        &mut self, cx: &mut CxDraw, lights: &[LmLight], view: Option<(Mat4f, Mat4f)>, eye: Vec3f,
        statics: &crate::local_shadows::StaticCasters, movers: &[crate::gpu_lightmap::GpuLmMover],
    ) -> ClusterStats {
        let start = Cx::monotonic_now();
        self.begin_update(cx.cx, lights, view);
        let assigned = Cx::monotonic_now() - start;
        self.render_shadow_casters(cx, eye, crate::local_shadows::Casters::Indexed(statics), movers);
        let pack = Cx::monotonic_now();
        self.finish_update(cx.cx);
        self.scene.stats.build_us = ((assigned + (Cx::monotonic_now() - pack)) * 1_000_000.0) as u64;
        self.scene.stats
    }

    fn begin_update(&mut self, cx: &mut Cx, lights: &[LmLight], view: Option<(Mat4f, Mat4f)>) {
        self.build(lights, view);
        self.cookies.prepare(cx);
        self.unbind();
        if let Some(previous) = self.drawing.replace(cx.drawing_id()) {
            self.views.retain(|view| view.drawing >= previous);
        }
    }

    fn finish_update(&mut self, cx: &mut Cx) {
        let grid = &mut self.scene;
        // An empty grid packs to zeros whatever the camera: the texture
        // already holds exactly that.
        let empty = self.lights.is_empty();
        if empty && grid.uploaded_empty && grid.texture.is_some() && grid.light_texel == grid.config.count() {
            return;
        }
        grid.uploaded_empty = empty;
        let old_height = grid.texture_height;
        let mut data = grid.take_data();
        grid.pack(&mut data, &self.lights, &self.cookies.rows, self.shadows.metadata());
        grid.upload(cx, data, old_height);
    }

    pub(crate) fn view(
        &mut self,
        cx: &mut CxDraw,
        pass: DrawPassId,
        camera: Option<(Mat4f, Mat4f)>,
    ) -> ClusterStats {
        let same_camera = match (self.scene.camera, camera) {
            (Some((sv, sp)), Some((v, p))) => {
                sv.v.map(f32::to_bits) == v.v.map(f32::to_bits)
                    && sp.v.map(f32::to_bits) == p.v.map(f32::to_bits)
            }
            (None, None) => true,
            _ => false,
        };
        if same_camera {
            self.unbind();
            return self.view_stats();
        }
        let start = Cx::monotonic_now();
        let drawing = cx.drawing_id();
        let index = self.views.iter().position(|v| v.pass == pass).unwrap_or_else(|| {
            self.views.push(ViewGrid { pass, drawing, grid: ClusterGrid::default() });
            self.views.len() - 1
        });
        let view = &mut self.views[index];
        let grid = &mut view.grid;
        grid.config = self.scene.config;
        grid.assign(&self.lights, camera);
        let old_height = grid.texture_height;
        let metadata = self.shadows.metadata();
        let mut data = grid.take_data();
        grid.pack(&mut data, &self.lights, &self.cookies.rows, metadata);
        grid.upload(cx, data, old_height);
        grid.stats.build_us = ((Cx::monotonic_now() - start) * 1_000_000.0) as u64;
        view.drawing = drawing;
        self.bound = Some(index);
        self.view_stats()
    }

    pub(crate) fn unbind(&mut self) {
        self.bound = None;
    }

    fn bound_grid(&self) -> &ClusterGrid {
        self.bound.map_or(&self.scene, |index| &self.views[index].grid)
    }

    /// A secondary draw uses the frame's shadow allocation and records no atlas work.
    pub(crate) fn view_stats(&self) -> ClusterStats {
        let mut stats = self.bound_grid().stats;
        stats.shadows = self.scene.stats.shadows;
        stats.shadows.rendered_faces = 0;
        stats.shadows.caster_draws = 0;
        stats.shadows.encode_us = 0;
        stats
    }

    /// Whether `bind` switches the clustered lights on (`cluster_on`).
    pub fn active(&self, enabled: bool) -> bool {
        enabled && self.scene.texture.is_some()
    }

    /// Whether the lamps' shadow maps are on in a lane `bind` switched on.
    pub fn shadows_active(&self, enabled: bool) -> bool {
        self.active(enabled) && self.shadows.active()
    }

    pub fn bind(&self, cx: &mut Cx, vars: &mut DrawVars, enabled: bool) {
        vars.ensure_compiled(cx);
        self.bind_grid(cx, vars, enabled, self.bound_grid());
    }

    /// The frame's retained lamps, in the order the shadow records index.
    pub(crate) fn final_lights(&self) -> &[LmLight] {
        &self.lights
    }

    /// Whether the bound grid lists every lamp in each cluster its reach
    /// touches out to `depth` metres from the eye: no cluster dropped one
    /// over its budget, and the grid extends that far (a world grid spans
    /// every lamp's reach). A reader walking the lists then misses no lamp.
    pub(crate) fn lists_every_lamp_to(&self, depth: f32) -> bool {
        let grid = self.bound_grid();
        grid.stats.overflow_references == 0 && (grid.world_grid || grid.far >= depth)
    }

    /// The table, its cells and the shadow atlas without the lit lanes'
    /// switches, for a pass that evaluates lamps its own way (volume fog).
    /// `colour` and `depth` are type-matched stand-ins the shader never
    /// reads while the table or the shadows are off.
    pub(crate) fn bind_shadow_table(&self, cx: &mut Cx, vars: &mut DrawVars, enabled: bool, colour: &Texture, depth: &Texture) {
        vars.ensure_compiled(cx);
        let grid = self.bound_grid();
        let table = grid.texture.as_ref().filter(|_| enabled);
        let fallback = if crate::local_shadows::hardware_shadow_maps() { depth } else { colour };
        self.shadows.bind(cx, vars, fallback, grid.shadow_texel);
        grid.bind(cx, vars, table.unwrap_or(colour));
        self.cookies.bind(cx, vars, self.fog_eye);
        if table.is_none() || !self.shadows.has_map() {
            vars.set_uniform(cx, id!(local_shadow_on), &[0.0]);
        }
    }

    pub(crate) fn bind_scene(&self, cx: &Cx, vars: &mut DrawVars, enabled: bool) {
        self.bind_grid(cx, vars, enabled, &self.scene);
    }

    fn bind_grid(&self, cx: &Cx, vars: &mut DrawVars, enabled: bool, grid: &ClusterGrid) {
        let texture = grid.texture.as_ref().filter(|_| enabled);
        vars.set_uniform(cx, id!(lin_ctl), &self.lin_ctl);
        vars.set_uniform(cx, id!(lod_ctl), &self.lod_ctl);
        vars.set_uniform(cx, id!(key_spec), &self.key_spec);
        vars.set_uniform(cx, id!(key_tint), &self.key_tint);
        vars.set_uniform(cx, id!(fog_ctl), &self.fog_ctl);
        vars.set_uniform(cx, id!(fog_eye), &self.fog_eye);
        vars.set_uniform(cx, id!(fog_sun), &self.fog_sun);
        vars.set_uniform(cx, id!(fog_glow), &self.fog_glow);
        vars.set_uniform(cx, id!(uw_ctl), &self.uw[0]);
        vars.set_uniform(cx, id!(uw_rect), &self.uw[1]);
        vars.set_uniform(cx, id!(uw_color), &self.uw[2]);
        vars.set_uniform(cx, id!(weather), &self.weather[0]);
        vars.set_uniform(cx, id!(weather_ctl), &self.weather[1]);
        self.cookies.bind(cx, vars, self.fog_eye);
        vars.set_uniform(cx, id!(cluster_on), &[if texture.is_some() { 1.0 } else { 0.0 }]);
        let Some(texture) = texture else { return };
        self.shadows.bind(cx, vars, texture, grid.shadow_texel);
        grid.bind(cx, vars, texture);
    }
}

impl ClusterGrid {
    fn slice(&self, depth: f32) -> usize {
        if self.world_grid {
            return (depth.clamp(0.0, 0.999999) * self.config.slices as f32) as usize;
        }
        if depth < self.near {
            return 0;
        }
        (1 + ((depth / self.near).log2() * self.log_scale).max(0.0) as usize)
            .min(self.config.slices - 1)
    }

    fn slice_start(&self, index: usize) -> f32 {
        if index == 0 {
            0.0
        } else {
            self.near * 2.0f32.powf((index - 1) as f32 / self.log_scale)
        }
    }

    /// CPU equivalent of the shader address calculation.
    #[cfg(test)]
    fn cluster_at(&self, p: Vec3f) -> Option<usize> {
        let w = dot_row(self.rows[3], p);
        if w <= 0.0 {
            return None;
        }
        let u = dot_row(self.rows[0], p) / w * 0.5 + 0.5;
        let v = dot_row(self.rows[1], p) / w * 0.5 + 0.5;
        let d = dot_row(self.depth_row, p);
        if !(0.0..=1.0).contains(&u)
            || !(0.0..=1.0).contains(&v)
            || d < 0.0
            || d > if self.world_grid { 1.0 } else { self.far }
        {
            return None;
        }
        let x = ((u * self.config.tiles_x as f32) as usize).min(self.config.tiles_x - 1);
        let y = ((v * self.config.tiles_y as f32) as usize).min(self.config.tiles_y - 1);
        Some(x + self.config.tiles_x * (y + self.config.tiles_y * self.slice(d)))
    }

    fn world_bounds(lights: &[LmLight]) -> Bounds {
        let mut b = Bounds {
            min: vec3f(-1.0, -1.0, -1.0),
            max: vec3f(1.0, 1.0, 1.0),
        };
        for (i, l) in lights.iter().enumerate() {
            let r = vec3f(l.radius, l.radius, l.radius);
            let (lo, hi) = (l.pos - r, l.pos + r);
            if i == 0 {
                b = Bounds { min: lo, max: hi };
            } else {
                b.min = vec3f(b.min.x.min(lo.x), b.min.y.min(lo.y), b.min.z.min(lo.z));
                b.max = vec3f(b.max.x.max(hi.x), b.max.y.max(hi.y), b.max.z.max(hi.z));
            }
        }
        // Tiny radii at large world coordinates can round both endpoints
        // to the same float. Pad conservatively before building the affine
        // lookup rather than dividing by a zero-sized world-grid axis.
        let pad = vec3f(
            b.min.x.abs().max(b.max.x.abs()) * 1.0e-6 + 0.001,
            b.min.y.abs().max(b.max.y.abs()) * 1.0e-6 + 0.001,
            b.min.z.abs().max(b.max.z.abs()) * 1.0e-6 + 0.001,
        );
        b.min = b.min - pad;
        b.max = b.max + pad;
        b
    }

    /// The camera maps true world coordinates into its frustum. Without a valid
    /// camera, the world grid covers all light influences (including both XR eyes).
    fn assign(&mut self, lights: &[LmLight], camera: Option<(Mat4f, Mat4f)>) {
        self.camera = camera;
        let view = valid_camera(camera);
        let c = self.config;
        self.stats = ClusterStats::default();
        self.stats.lights = lights.len();
        self.bounds.resize(c.count(), Bounds::default());
        self.counts.resize(c.count(), 0);
        self.counts.fill(0);
        self.indices.resize(c.count() * c.lights_per_cluster, 0);
        self.scores.resize(self.indices.len(), 0.0);

        self.world_grid = view.is_none();
        self.stats.world_grid = self.world_grid;
        let mut box_bounds = Bounds::default();
        let mut view_matrix = Mat4f::identity();
        let mut projection = Mat4f::identity();
        if let Some((v, p)) = view {
            view_matrix = v;
            projection = p;
            let clip = Mat4f::mul(&p, &v);
            self.rows = [row(&clip, 0), row(&clip, 1), row(&clip, 2), row(&clip, 3)];
            let vz = row(&v, 2);
            self.depth_row = vec4(-vz.x, -vz.y, -vz.z, -vz.w);
            let inv = p.invert();
            let fp = inv.transform_vec4(vec4(0.0, 0.0, 1.0, 1.0));
            self.far = if fp.w.abs() > 1.0e-8 {
                (-fp.z / fp.w).abs().clamp(1.0, 100000.0)
            } else {
                100000.0
            };
            self.near = 2.0f32.min(self.far * 0.1);
            self.log_scale = (c.slices - 1) as f32 / (self.far / self.near).log2();
            let ortho = p.v[15].abs() > 0.5;
            // Cluster bounds only place lights: none, nothing to place. They
            // are view-space boxes of this lens: a steady one keeps them.
            let lens = Some((p.v.map(f32::to_bits), c));
            let rebuild = !lights.is_empty() && self.bounds_lens != lens;
            if rebuild {
                self.bounds_lens = lens;
            }
            for z in (0..c.slices).filter(|_| rebuild) {
                let (z0, z1) = (self.slice_start(z), self.slice_start(z + 1));
                for y in 0..c.tiles_y {
                    for x in 0..c.tiles_x {
                        let mut lo = vec3f(f32::MAX, f32::MAX, f32::MAX);
                        let mut hi = vec3f(-f32::MAX, -f32::MAX, -f32::MAX);
                        for (tx, ty) in [(x, y), (x + 1, y), (x, y + 1), (x + 1, y + 1)] {
                            let q = inv.transform_vec4(vec4(
                                tx as f32 / c.tiles_x as f32 * 2.0 - 1.0,
                                ty as f32 / c.tiles_y as f32 * 2.0 - 1.0,
                                1.0,
                                1.0,
                            ));
                            for depth in [z0, z1] {
                                let q = if ortho {
                                    vec3f(q.x / q.w, q.y / q.w, -depth)
                                } else {
                                    vec3f(q.x / (-q.z) * depth, q.y / (-q.z) * depth, -depth)
                                };
                                lo = vec3f(lo.x.min(q.x), lo.y.min(q.y), lo.z.min(q.z));
                                hi = vec3f(hi.x.max(q.x), hi.y.max(q.y), hi.z.max(q.z));
                            }
                        }
                        self.bounds[x + c.tiles_x * (y + c.tiles_y * z)] =
                            Bounds { min: lo, max: hi };
                    }
                }
            }
        } else {
            self.bounds_lens = None;
            box_bounds = Self::world_bounds(lights);
            let b = box_bounds;
            let s = b.max - b.min;
            self.rows = [
                vec4(2.0 / s.x, 0.0, 0.0, -1.0 - 2.0 * b.min.x / s.x),
                vec4(0.0, 2.0 / s.y, 0.0, -1.0 - 2.0 * b.min.y / s.y),
                Vec4f::default(),
                vec4(0.0, 0.0, 0.0, 1.0),
            ];
            self.depth_row = vec4(0.0, 0.0, 1.0 / s.z, -b.min.z / s.z);
            for z in (0..c.slices).filter(|_| !lights.is_empty()) {
                for y in 0..c.tiles_y {
                    for x in 0..c.tiles_x {
                        let lo = b.min
                            + vec3f(
                                s.x * x as f32 / c.tiles_x as f32,
                                s.y * y as f32 / c.tiles_y as f32,
                                s.z * z as f32 / c.slices as f32,
                            );
                        let hi = b.min
                            + vec3f(
                                s.x * (x + 1) as f32 / c.tiles_x as f32,
                                s.y * (y + 1) as f32 / c.tiles_y as f32,
                                s.z * (z + 1) as f32 / c.slices as f32,
                            );
                        self.bounds[x + c.tiles_x * (y + c.tiles_y * z)] =
                            Bounds { min: lo, max: hi };
                    }
                }
            }
        }

        // Rasterize each light's conservative projected bounds into the grid,
        // then refine with sphere/AABB tests. Never scan the whole scene or
        // allocate a vector for each cluster. Spot cones use a safe sphere.
        let radius_scale = (0..3)
            .map(|j| {
                (view_matrix.v[j * 4].powi(2)
                    + view_matrix.v[j * 4 + 1].powi(2)
                    + view_matrix.v[j * 4 + 2].powi(2))
                .sqrt()
            })
            .fold(0.0f32, f32::max);
        for (li, l) in lights.iter().enumerate() {
            let q = view_matrix.transform_vec4(vec4(l.pos.x, l.pos.y, l.pos.z, 1.0));
            let p = vec3f(q.x, q.y, q.z);
            let r = l.radius * radius_scale;
            let mut u0 = 0.0f32;
            let mut u1 = 1.0f32;
            let mut v0 = 0.0f32;
            let mut v1 = 1.0f32;
            let (d0, d1);
            if self.world_grid {
                let s = box_bounds.max - box_bounds.min;
                u0 = (p.x - r - box_bounds.min.x) / s.x;
                u1 = (p.x + r - box_bounds.min.x) / s.x;
                v0 = (p.y - r - box_bounds.min.y) / s.y;
                v1 = (p.y + r - box_bounds.min.y) / s.y;
                d0 = (p.z - r - box_bounds.min.z) / s.z;
                d1 = (p.z + r - box_bounds.min.z) / s.z;
            } else {
                d0 = -p.z - r;
                d1 = -p.z + r;
                if d1 < 0.0 || d0 > self.far {
                    continue;
                }
                if d0 > 0.001 || projection.v[15].abs() > 0.5 {
                    u0 = f32::MAX;
                    v0 = f32::MAX;
                    u1 = -f32::MAX;
                    v1 = -f32::MAX;
                    for dx in [-r, r] {
                        for dy in [-r, r] {
                            for dz in [-r, r] {
                                let q = projection.transform_vec4(vec4(
                                    p.x + dx,
                                    p.y + dy,
                                    p.z + dz,
                                    1.0,
                                ));
                                let u = q.x / q.w * 0.5 + 0.5;
                                let v = q.y / q.w * 0.5 + 0.5;
                                u0 = u0.min(u);
                                u1 = u1.max(u);
                                v0 = v0.min(v);
                                v1 = v1.max(v);
                            }
                        }
                    }
                }
            }
            if u1 < 0.0 || u0 > 1.0 || v1 < 0.0 || v0 > 1.0 {
                continue;
            }
            let tile =
                |v: f32, n: usize| ((v.clamp(0.0, 1.0) * n as f32).floor() as usize).min(n - 1);
            let intensity = l.color.x.max(l.color.y).max(l.color.z);
            // A spot with a hard cone lights nothing past its outer angle
            // (the shader's angular term is exactly zero there): clusters
            // outside the cone do not get it. Axis in the grid's space.
            let cone = l.cone.filter(|(_, outer)| *outer < 89.0 && l.dir.length() > 1.0e-8).map(|(_, outer)| {
                let a = view_matrix.transform_vec4(vec4(l.dir.x, l.dir.y, l.dir.z, 0.0));
                let (sin, cos) = outer.to_radians().sin_cos();
                (vec3f(a.x, a.y, a.z).normalize(), sin, cos)
            });
            for z in self.slice(d0)..=self.slice(d1) {
                for y in tile(v0, c.tiles_y)..=tile(v1, c.tiles_y) {
                    for x in tile(u0, c.tiles_x)..=tile(u1, c.tiles_x) {
                        let ci = x + c.tiles_x * (y + c.tiles_y * z);
                        let ds = distance_squared(self.bounds[ci], p);
                        if ds > r * r {
                            continue;
                        }
                        if let Some((axis, sin, cos)) = cone {
                            if outside_cone(self.bounds[ci], p, axis, sin, cos) {
                                continue;
                            }
                        }
                        // Rank by a conservative contribution bound; nearest
                        // bright lights win over faint far ones on overflow.
                        let score = intensity * (1.0 - ds.sqrt() / r).max(0.0).powi(2);
                        let start = ci * c.lights_per_cluster;
                        let count = self.counts[ci];
                        let slot = if count < c.lights_per_cluster {
                            self.counts[ci] += 1;
                            count
                        } else {
                            self.stats.overflow_references += 1;
                            let mut weakest = 0;
                            for k in 1..count {
                                if self.scores[start + k] < self.scores[start + weakest] {
                                    weakest = k;
                                }
                            }
                            if score <= self.scores[start + weakest] {
                                continue;
                            }
                            weakest
                        };
                        self.indices[start + slot] = li;
                        self.scores[start + slot] = score;
                    }
                }
            }
        }
        if self.stats.overflow_references > 0 && first_report(id!(clustered_cell_light_budget).0) {
            log!("clustered lighting: {} light references over the {}-light cluster budget; the strongest contributions in each cluster are drawn", self.stats.overflow_references, c.lights_per_cluster);
        }
        self.stats.occupied_clusters = self.counts.iter().filter(|&&n| n > 0).count();
        self.stats.references = self.counts.iter().sum();
        self.stats.max_lights_in_cluster = self.counts.iter().copied().max().unwrap_or(0);
    }

    fn resize_table(&mut self, data: &mut Vec<f32>, metadata: &[f32]) {
        let texels = self.shadow_texel + metadata.len() / 4;
        let height = texels.max(1).div_ceil(TEXTURE_WIDTH).next_power_of_two();
        self.texture_height = self.texture_height.max(height);
        data.resize(TEXTURE_WIDTH * self.texture_height * 4, 0.0);
    }

    fn write_shadow_metadata(&mut self, data: &mut Vec<f32>, metadata: &[f32]) {
        self.resize_table(data, metadata);
        let (rows, padding) = data[self.shadow_texel * 4..].split_at_mut(metadata.len());
        rows.copy_from_slice(metadata);
        padding.fill(0.0);
        self.wrote_shadow_rows = !metadata.is_empty();
    }

    fn pack(&mut self, data: &mut Vec<f32>, lights: &[LmLight], cookies: &[[f32; 4]], metadata: &[f32]) {
        let c = self.config;
        self.light_texel = c.count() + (self.stats.references + 3) / 4;
        self.cookie_texel = self.light_texel + lights.len() * 3;
        // A record a lamp when any wears a cookie, none otherwise.
        let cookies = if cookies.len() == lights.len() { cookies } else { &[] };
        self.shadow_texel = self.cookie_texel + cookies.len();
        self.resize_table(data, metadata);
        data.fill(0.0);
        let mut offset = 0;
        for ci in 0..c.count() {
            data[ci * 4] = offset as f32;
            data[ci * 4 + 1] = self.counts[ci] as f32;
            for k in 0..self.counts[ci] {
                data[c.count() * 4 + offset] = self.indices[ci * c.lights_per_cluster + k] as f32;
                offset += 1;
            }
        }
        for (i, l) in lights.iter().enumerate() {
            let at = (self.light_texel + i * 3) * 4;
            data[at..at + 12].copy_from_slice(&light_texels(l));
        }
        for (i, record) in cookies.iter().enumerate() {
            let at = (self.cookie_texel + i) * 4;
            data[at..at + 4].copy_from_slice(record);
        }
        self.write_shadow_metadata(data, metadata);
    }

    fn take_data(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.scratch)
    }

    /// The table the texture holds (or is about to upload), copied into `into`.
    fn copy_table(&self, cx: &mut Cx, into: &mut Vec<f32>) {
        into.clear();
        let Some(texture) = &self.texture else { return };
        let held = texture.take_vec_f32(cx);
        into.extend_from_slice(&held);
        texture.put_back_vec_f32(cx, held, Some(NO_TEXELS_CHANGED));
    }

    /// Replace the texture's table with `data` when it differs: a camera and lights that did not
    /// move pack the same table, which costs no upload. A reallocated texture (a lost context)
    /// is marked for a full upload by the platform whatever is skipped here.
    fn upload(&mut self, cx: &mut Cx, data: Vec<f32>, old_height: usize) {
        if let Some(texture) = self.texture.as_ref().filter(|_| old_height == self.texture_height) {
            let held = texture.take_vec_f32(cx);
            if held.len() == data.len() && held.iter().zip(&data).all(|(a, b)| a.to_bits() == b.to_bits()) {
                texture.put_back_vec_f32(cx, held, Some(NO_TEXELS_CHANGED));
                self.stats.upload_bytes = 0;
                self.scratch = data;
            } else {
                self.stats.upload_bytes = data.len() * 4;
                texture.put_back_vec_f32(cx, data, None);
                self.scratch = held;
            }
            return;
        }
        self.stats.upload_bytes = data.len() * 4;
        if self.texture.is_none() || old_height != self.texture_height {
            self.texture = Some(Texture::new_with_format(
                cx,
                TextureFormat::VecRGBAf32 {
                    width: TEXTURE_WIDTH,
                    height: self.texture_height,
                    data: Some(data),
                    updated: TextureUpdated::Full,
                },
            ));
        } else {
            self.texture
                .as_ref()
                .unwrap()
                .put_back_vec_f32(cx, data, None);
        }
    }

    fn bind_table(&self, cx: &Cx, vars: &mut DrawVars, texture: &Texture) {
        if let Some(id) = vars.draw_shader_id {
            if let Some(slot) = cx.draw_shaders[id.index]
                .mapping
                .textures
                .iter()
                .position(|t| t.id == id!(cluster_data))
            {
                vars.set_texture(slot, texture);
            }
        }
        vars.set_uniform(
            cx,
            id!(cluster_tex),
            &[
                1.0 / TEXTURE_WIDTH as f32,
                1.0 / self.texture_height as f32,
                self.config.count() as f32,
                // The lamps' cookie records, 0 when none wears one.
                if self.shadow_texel > self.cookie_texel { self.cookie_texel as f32 } else { 0.0 },
            ],
        );
    }

    fn bind(&self, cx: &Cx, vars: &mut DrawVars, texture: &Texture) {
        self.bind_table(cx, vars, texture);
        for (id, r) in [
            (id!(cluster_x), self.rows[0]),
            (id!(cluster_y), self.rows[1]),
            (id!(cluster_w), self.rows[3]),
            (id!(cluster_d), self.depth_row),
        ] {
            vars.set_uniform(cx, id, &[r.x, r.y, r.z, r.w]);
        }
        let c = self.config;
        vars.set_uniform(
            cx,
            id!(cluster_grid),
            &[
                c.tiles_x as f32,
                c.tiles_y as f32,
                c.slices as f32,
                if self.world_grid { 2.0 } else { 1.0 },
            ],
        );
        vars.set_uniform(
            cx,
            id!(cluster_z),
            &[self.near, self.far, self.log_scale, self.light_texel as f32],
        );
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    // The atlas keeps the key below its cut; each directional lobe takes
    // the complementary gain at its own environment lookup roughness.
    mod.draw.KeyLobe = {
        key_spec: uniform(vec2(0.0, 0.0))
        key_tint: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        key_lobe_gain: fn(rough: f32) -> f32 {
            return 1.0 - clamp(self.key_spec.x - rough * self.key_spec.y, 0.0, 1.0)
        }
    }
    // Spread AFTER each family's existing texture declarations to preserve
    // their binding ABI. Derived materials bind their own later textures.
    // Texel addressing of the cluster table; the reader declares
    // `cluster_data` among its own textures.
    mod.draw.ClusterTable = {
        cluster_tex: uniform(vec4(0.00390625,1.0,0.0,0.0))
        cluster_fetch: fn(at: float) -> vec4 {
            let row = floor(at * self.cluster_tex.x)
            let col = at - row / self.cluster_tex.x
            return self.cluster_data.sample_nearest(vec2((col+0.5)*self.cluster_tex.x,(row+0.5)*self.cluster_tex.y))
        }
    }
    // The grid's cells and the lamp decode, for every reader of the table
    // (the lit lanes, the fog march); the reader also spreads ClusterTable.
    mod.draw.ClusterCells = {
        cluster_x: uniform(vec4(1.0,0.0,0.0,0.0))
        cluster_y: uniform(vec4(0.0,1.0,0.0,0.0))
        cluster_w: uniform(vec4(0.0,0.0,0.0,1.0))
        cluster_d: uniform(vec4(0.0,0.0,-1.0,0.0))
        cluster_grid: uniform(vec4(16.0,9.0,24.0,1.0))
        cluster_z: uniform(vec4(2.0,1000.0,1.0,0.0))
        // The header (index list offset, light count) of the cluster
        // holding `wp`; zero outside the grid.
        cluster_header: fn(wp: vec3) -> vec4 {
            let p=vec4(wp.x,wp.y,wp.z,1.0)
            let w=dot(self.cluster_w,p)
            if w <= 0.0 { return vec4(0.0,0.0,0.0,0.0) }
            let u=dot(self.cluster_x,p)/w*0.5+0.5
            let v=dot(self.cluster_y,p)/w*0.5+0.5
            let depth=dot(self.cluster_d,p)
            if u<0.0 || u>1.0 || v<0.0 || v>1.0 || depth<0.0 { return vec4(0.0,0.0,0.0,0.0) }
            var z=0.0
            if self.cluster_grid.w>1.5 {
                if depth>1.0 { return vec4(0.0,0.0,0.0,0.0) }
                z=floor(depth*self.cluster_grid.z)
            } else {
                if depth>self.cluster_z.y { return vec4(0.0,0.0,0.0,0.0) }
                if depth>=self.cluster_z.x { z=1.0+floor(log2(depth/self.cluster_z.x)*self.cluster_z.z) }
            }
            let x=min(floor(u*self.cluster_grid.x),self.cluster_grid.x-1.0)
            let y=min(floor(v*self.cluster_grid.y),self.cluster_grid.y-1.0)
            z=clamp(z,0.0,self.cluster_grid.z-1.0)
            return self.cluster_fetch(x+self.cluster_grid.x*(y+self.cluster_grid.y*z))
        }
        // A point or spot lamp's attenuation times its cone at `distance`,
        // `light` the unit vector toward it (the modes ClusterGrid::pack writes).
        cluster_falloff: fn(pos: vec4, color: vec4, direction: vec4, distance: float, light: vec3) -> float {
            var attenuation=pow(max(1.0-distance/pos.w,0.0),2.0)
            var cone=1.0
            if direction.w>=0.0 || (direction.w < -1.5 && direction.w > -2.5) {
                let ratio=distance/pos.w
                let cutoff=max(1.0-ratio*ratio*ratio*ratio,0.0)
                attenuation=cutoff*cutoff/max(distance*distance,0.0001)
            }
            if direction.w>=0.0 || direction.w < -2.5 {
                var inner=direction.w
                if direction.w < -2.5 { inner=(0.0-3.0)-direction.w }
                let cosine=dot(direction.xyz,light*(-1.0))
                let angular=clamp((cosine-color.w)/max(inner-color.w,0.00001),0.0,1.0)
                cone=angular*angular
            } else if direction.w > -1.5 && color.w>0.001 {
                let cosine=max(dot(direction.xyz,light*(-1.0)),0.0)
                cone=mix(1.0,cosine*cosine,color.w)
            }
            return attenuation*cone
        }
        // A rectangle's or tube's irradiance proxy from its centre (no
        // rectangle roll, no closest point) for readers without a surface:
        // the emitters' area / (d^2 + area) and range window. Only for
        // `direction.w < -4.5 && color.w > 3.5`; a world rectangle keeps
        // cluster_falloff.
        cluster_emitter_proxy: fn(pos: vec4, color: vec4, direction: vec4, distance: float, light: vec3) -> float {
            let size=(0.0-5.0)-direction.w
            let half=length(direction.xyz)
            let axis=direction.xyz/max(half,0.000001)
            var area=4.0*half*size
            var facing=1.0
            if color.w<4.5 {
                let axial=dot(axis,light)
                area=4.0*half*size*sqrt(max(1.0-axial*axial,0.0))+3.14159265*size*size
            } else {
                facing=max(0.0-dot(axis,light),0.0)
            }
            let ratio=distance/pos.w
            let window=max(1.0-ratio*ratio*ratio*ratio,0.0)
            return facing*area/(distance*distance+area)*window*window
        }
    }
    mod.draw.ClusteredLighting = {
        cluster_data: texture_2d(float),
        ..mod.draw.ClusterTable,
        ..mod.draw.ClusterCells,
        ..mod.draw.LocalShadowSampling,
        ..mod.draw.KeyLobe
        cluster_on: uniform(0.0)
        // The lighting convention (Renderer::set_hdr_output): x = 1 for the
        // linear HDR lane (sRGB texels/colours decoded, no in-lane tone map),
        // y = exposure, z = 1/exposure, w = emission gain.
        lin_ctl: uniform(vec4(0.0, 1.0, 1.0, 1.0))
        // Texture detail of a view the temporal resolve rebuilds at a higher
        // resolution (taa.rs): x = the mip bias, log2(scale), and y = the scale
        // itself, for reads that spell their gradients out. 0 and 1 are none.
        lod_ctl: uniform(vec2(0.0, 1.0))
        // sRGB -> linear for the HDR lane (a close cubic fit of the exact
        // piecewise curve); the identity for the legacy display-space lane.
        to_lin: fn(c: vec3) -> vec3 {
            if self.lin_ctl.x < 0.5 { return c }
            return c * (c * (c * 0.305306011 + vec3(0.682171111, 0.682171111, 0.682171111)) + vec3(0.012522878, 0.012522878, 0.012522878))
        }
        // HDR lane fog (Renderer::set_hdr_output), evaluated per pixel.
        // fog_ctl.z picks the kind: 0 = exponential HEIGHT fog, fog_ctl =
        // (base height, 1/scale height, 0, on), the game's fog density
        // being the density AT the base height, so a view from above looks
        // through far less haze than one along the ground; 1 = linear with
        // distance, fog_ctl = (start, end, 1, on); 2 = exp2 with distance
        // (the density). fog_eye.xyz = the true world camera, .w = the
        // current view's density for retained primitives.
        fog_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Aerial perspective over the fog above (Renderer frame setup):
        // fog_sun = (toward the sun, forward-scatter strength), fog_glow =
        // (the sun's hue, wavelength spread of the extinction).
        fog_sun: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_glow: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The water a surface below it is seen through (renderer/water.rs):
        // uw_ctl = (still level, on, clarity m, swell amplitude), uw_rect =
        // (min x, min z, max x, max z), uw_color = lit in-scatter colour.
        // Every lit surface under the level absorbs along its path up to
        // the surface, so the seabed, a hull or a swimmer's legs show
        // through the water tinted and fading with depth — the surface
        // itself only reflects. An eye under water gets the water as its
        // fog instead (the renderer swaps it), so this is off then.
        uw_ctl: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        uw_rect: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        uw_color: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // A lit colour seen through the water (if under it), then fogged.
        scene_fogged: fn(c: vec3, legacy: float, wp: vec3, density: float) -> vec3 {
            var col = c
            if self.uw_ctl.y > 0.5 {
                let sub = self.uw_ctl.x - wp.y
                let inside = step(self.uw_rect.x, wp.x) * step(wp.x, self.uw_rect.z) * step(self.uw_rect.y, wp.z) * step(wp.z, self.uw_rect.w)
                if sub > 0.0 && inside > 0.5 {
                    let up = max((self.fog_eye.y - wp.y) / max(length(self.fog_eye.xyz - wp), 0.001), 0.08)
                    let t = exp(0.0 - sub / (up * self.uw_ctl.z))
                    let w = smoothstep(0.0, self.uw_ctl.w + 0.05, sub)
                    col = mix(c * 0.6, self.uw_color.xyz, (1.0 - t) * w)
                }
            }
            return self.air_fogged(col, self.scene_fog(legacy, wp, density), wp)
        }
        air_fogged: fn(col: vec3, f: float, wp: vec3) -> vec3 {
            if self.fog_sun.w <= 0.0 || self.lin_ctl.x < 0.5 { return mix(col, self.fog_color, f) }
            // Aerial perspective, at the cost of a few ALU per pixel: the
            // same optical depth, but short wavelengths scatter more, so a
            // far ridge sinks into the haze blue first and keeps its warm
            // tones longest, and the haze toward the sun is brighter and
            // takes the sun's hue (a cheap forward-scatter lobe, the
            // Schlick form of Henyey-Greenstein, normalised to
            // 1 at 90 degrees from the sun).
            let tau = 0.0 - log(max(1.0 - f, 0.0001))
            let spread = self.fog_glow.w
            let t = exp(vec3(0.0 - tau * (1.0 - spread * 0.3), 0.0 - tau, 0.0 - tau * (1.0 + spread * 0.35)))
            let mu = dot(normalize(wp - self.fog_eye.xyz), self.fog_sun.xyz)
            let k = 0.7
            let lobe = (1.0 - k * k) / ((1.0 - k * mu) * (1.0 - k * mu)) * (1.0 / (1.0 - k * k))
            let inscatter = self.fog_color * (vec3(1.0, 1.0, 1.0) + self.fog_glow.xyz * (self.fog_sun.w * (lobe - 1.0)))
            return col * t + inscatter * (vec3(1.0, 1.0, 1.0) - t)
        }
        scene_fog: fn(legacy: float, wp: vec3, density: float) -> float {
            if self.lin_ctl.x < 0.5 || self.fog_ctl.w < 0.5 { return legacy }
            let d = wp - self.fog_eye.xyz
            if self.fog_ctl.z > 0.5 {
                let dist = length(d)
                if self.fog_ctl.z < 1.5 {
                    return clamp((dist - self.fog_ctl.x) / max(self.fog_ctl.y - self.fog_ctl.x, 0.001), 0.0, 1.0)
                }
                let kd = density * dist
                return 1.0 - exp(0.0 - kd * kd)
            }
            let k = self.fog_ctl.y
            // Optical depth of exp(-(h - h0) k) along the segment: with a and
            // b = a - dy the exponents at the eye and at the point, it is
            // (e^a - e^b)/dy = e^hi (1 - e^-|dy|)/|dy|, hi = max(a, b). Every
            // exponential is bounded: e^hi <= e^30 and e^-|dy| <= 1. (Not
            // e^a (1 - e^-dy)/dy: looking down from above ~3.5 km, dy < -88
            // overflows e^-dy to inf while e^a underflows to 0, and the NaN
            // drew the far ground and sea black.) The difference of two
            // exponentials would cancel catastrophically on near-level rays
            // under fast math (rings round the camera): the series covers them.
            let a = (self.fog_ctl.x - self.fog_eye.y) * k
            let dy = d.y * k
            let x = abs(dy)
            var slope = 1.0 - x * 0.5 + x * x * 0.1666667
            if x > 0.05 { slope = (1.0 - exp(0.0 - x)) / x }
            let layer = exp(min(max(a, a - dy), 30.0)) * slope
            return 1.0 - exp(0.0 - length(d) * density * layer)
        }
        // One light's contribution at `wp` (index into the light texels).
        // `view`, `f0` and `dalb` (the diffuse albedo over pi) and `pa`
        // (ndv, the geometry term's k, the view half of that term, the HDR
        // lobe scale) depend on the pixel only: cluster_lights computes them
        // once, not once per light.
        // `front` scales the diffuse a lit side keeps and `back` is what a
        // sheet lets through from the far side, per unit radiance
        // (see sheet_response).
        // What a lamp's gobo, the sun's cookie and the water let through,
        // and the sun the water throws up: none here. A lane that binds the
        // cookie atlas installs SceneCookies' (cookies.rs) over these.
        cluster_cookie: fn(index: float, wp: vec3, pos: vec4, color: vec4, direction: vec4) -> vec3 { return vec3(1.0, 1.0, 1.0) }
        sun_cookie: fn(wp: vec3, n: vec3) -> vec3 { return vec3(1.0, 1.0, 1.0) }
        caustic_lift: fn(wp: vec3, n: vec3) -> vec3 { return vec3(0.0, 0.0, 0.0) }
        cluster_light: fn(index: float, wp: vec3, n: vec3, view: vec3, f0: vec3, dalb: vec3, a2: float, pa: vec4, pbr: float, front: float, back: vec3) -> vec3 {
            let pos=self.cluster_fetch(self.cluster_z.w+index*3.0)
            let delta=pos.xyz-wp
            let distance=length(delta)
            // The cluster is a conservative box: many of its lights
            // miss this pixel, and those need no colour or direction.
            if distance<pos.w {
                let color=self.cluster_fetch(self.cluster_z.w+index*3.0+1.0)
                let light=delta/max(distance,0.0001)
                let direction=self.cluster_fetch(self.cluster_z.w+index*3.0+2.0)
                if direction.w < -4.5 {
                    // An opaque surface under a world rectangle keeps that
                    // light's own evaluator.
                    if color.w<3.5 && front>0.999999 && max(back.x,max(back.y,back.z))<=0.0 {
                        return self.cluster_area(pos,color,direction,wp,n,view,f0,dalb,a2,pa,pbr)
                    }
                    return self.cluster_emitter(index,pos,color,direction,wp,n,view,f0,dalb,a2,pa,pbr,front,back)
                }
                let falloff=self.cluster_falloff(pos,color,direction,distance,light)
                let x=dot(n,light)
                let ndl=max(x,0.0)
                let through=x<0.0 && max(back.x,max(back.y,back.z))>0.0
                // Every term below carries ndl and the falloff: a light
                // behind an opaque surface or outside its cone adds
                // exactly zero, so it skips the BRDF and, above all, the
                // shadow lookup.
                if (ndl>0.0 || through) && falloff>0.0 {
                var bias_n=n
                var response=vec3(ndl,ndl,ndl)*front
                if pbr>0.5 {
                    let halfdir=normalize(light+view)
                    let ndh=max(dot(n,halfdir),0.0)
                    let vdh=max(dot(view,halfdir),0.0)
                    let f=f0+(vec3(1.0,1.0,1.0)-f0)*pow(1.0-vdh,5.0)
                    let den=ndh*ndh*(a2-1.0)+1.0
                    let distribution=a2/max(3.14159265*den*den,0.000001)
                    let k=pa.y
                    let geometry=pa.z*(ndl/max(ndl*(1.0-k)+k,0.0001))
                    let spec=f*(distribution*geometry/max(4.0*pa.x*ndl,0.0001))
                    let diffuse=(vec3(1.0,1.0,1.0)-f)*dalb*front
                    // Light colours are irradiance/pi units; the HDR
                    // lane restores the pi the 1/pi BRDF divides out.
                    response=(diffuse+spec)*(ndl*pa.w)
                }
                if through {
                    // The far side: Fresnel at the light folded into the
                    // near hemisphere, no specular.
                    let half_sum=light-n*(2.0*x)+view
                    let halfdir=half_sum/max(length(half_sum),0.0001)
                    let vdh=clamp(dot(view,halfdir),0.0,1.0)
                    let f=f0+(vec3(1.0,1.0,1.0)-f0)*pow(1.0-vdh,5.0)
                    response=(vec3(1.0,1.0,1.0)-f)*back*((0.0-x)*pa.w)
                    bias_n=vec3(0.0,0.0,0.0)-n
                }
                // The material's `light` hook (render-material); the stock
                // body is radiance * response, this very product.
                return self.mat_light(color.xyz*self.cluster_cookie(index,wp,pos,color,direction)*(falloff*self.local_shadow_visibility(index,wp,bias_n,pos.xyz,pos.w)),light,n,view,response)
                }
            }
            return vec3(0.0,0.0,0.0)
        }
        // A rectangular area light (lightmap.rs AreaRect): diffuse from the
        // point of the rectangle nearest the surface, specular from the
        // point nearest the reflected ray with the lobe widened by the
        // rectangle's angular size (the representative-point method), a
        // one-sided emitter, and the same finite range as every lamp.
        cluster_area: fn(pos: vec4, color: vec4, direction: vec4, wp: vec3, n: vec3, view: vec3, f0: vec3, dalb: vec3, a2: float, pa: vec4, pbr: float) -> vec3 {
            let hw=length(direction.xyz)
            let hh=-5.0-direction.w
            let rn=direction.xyz/max(hw,0.000001)
            var helper=vec3(1.0,0.0,0.0)
            if abs(rn.y)<0.9 { helper=vec3(0.0,1.0,0.0) }
            let b0=normalize(cross(helper,rn))
            let b1=cross(rn,b0)
            let t=b0*cos(color.w)+b1*sin(color.w)
            let b=cross(rn,t)
            let d0=wp-pos.xyz
            // Behind the emitting side: no light.
            if dot(d0,rn)<=0.0 { return vec3(0.0,0.0,0.0) }
            let q=pos.xyz+t*clamp(dot(d0,t),0.0-hw,hw)+b*clamp(dot(d0,b),0.0-hh,hh)
            let dl=q-wp
            let dist=max(length(dl),0.0001)
            let light=dl/dist
            let ndl=max(dot(n,light),0.0)
            let area=4.0*hw*hh
            let ratio=dist/pos.w
            let window=max(1.0-ratio*ratio*ratio*ratio,0.0)
            let irr=max(dot(rn,light*(-1.0)),0.0)*area/(dist*dist+area)*window*window
            if ndl<=0.0 || irr<=0.0 { return vec3(0.0,0.0,0.0) }
            var response=vec3(ndl,ndl,ndl)
            if pbr>0.5 {
                let r=n*(2.0*dot(n,view))-view
                let denom=dot(r,rn)
                var sp=q
                if denom < -0.0001 {
                    let hit=wp+r*(dot(pos.xyz-wp,rn)/denom)
                    let hd=hit-pos.xyz
                    sp=pos.xyz+t*clamp(dot(hd,t),0.0-hw,hw)+b*clamp(dot(hd,b),0.0-hh,hh)
                }
                let sl=normalize(sp-wp)
                let sdist=max(length(sp-wp),0.0001)
                let alpha=sqrt(a2)
                let alpha2=clamp(alpha+max(hw,hh)/(2.0*sdist),0.0,1.0)
                let norm=(alpha/max(alpha2,0.0001))*(alpha/max(alpha2,0.0001))
                let halfdir=normalize(sl+view)
                let ndh=max(dot(n,halfdir),0.0)
                let vdh=max(dot(view,halfdir),0.0)
                let sndl=max(dot(n,sl),0.0)
                let f=f0+(vec3(1.0,1.0,1.0)-f0)*pow(1.0-vdh,5.0)
                let den=ndh*ndh*(a2-1.0)+1.0
                let distribution=a2/max(3.14159265*den*den,0.000001)
                let k=pa.y
                let geometry=pa.z*(sndl/max(sndl*(1.0-k)+k,0.0001))
                let spec=f*(distribution*geometry*norm/max(4.0*pa.x*sndl,0.0001))*sndl
                response=((vec3(1.0,1.0,1.0)-f)*dalb*ndl+spec)*pa.w
            }
            return self.mat_light(color.xyz*irr,light,n,view,response)
        }
        // The positive part of a cosine that varies linearly across a
        // projected half span `w` around `x`.
        horizon: fn(x: f32, w: f32) -> f32 {
            if w<0.00001 { return max(x,0.0) }
            if x>=w { return x }
            if x<=0.0-w { return 0.0 }
            return (x+w)*(x+w)/(4.0*w)
        }
        // Rectangles and tubes: irradiance from the point of the emitter
        // nearest the surface over its whole projected area, the diffuse
        // integrated across the horizon, the specular from the point nearest
        // the reflected ray (both finite approximations), one shadow lookup
        // toward the centre. A tube (colour w = 4) is a capsule with its half
        // length along `direction` and its radius in the mode.
        cluster_emitter: fn(index: float, pos: vec4, color: vec4, direction: vec4, wp: vec3, n: vec3, view: vec3, f0: vec3, dalb: vec3, a2: float, pa: vec4, pbr: float, front: float, back: vec3) -> vec3 {
            let h=length(direction.xyz)
            let s=(0.0-5.0)-direction.w
            let u=direction.xyz/max(h,0.000001)
            let d=pos.xyz-wp
            let r=n*(2.0*dot(n,view))-view
            var q=d
            var sp=d
            var span=0.0
            var area=4.0*h*s
            var facing=1.0
            if color.w>3.5 && color.w<4.5 {
                let c=dot(r,u)
                let e=dot(u,d)
                var t=clamp(0.0-e,0.0-h,h)
                q=d+u*t
                let denom=1.0-c*c
                if denom>0.00001 {
                    let trial=clamp((c*dot(r,d)-e)/denom,0.0-h,h)
                    if dot(r,d+u*trial)>0.0 { t=trial }
                }
                let centre=d+u*t
                let shift=r*max(dot(r,centre),0.0)-centre
                sp=centre+shift*min(s/max(length(shift),0.000001),1.0)
                let axial=dot(u,q)/max(length(q),0.0001)
                area=4.0*h*s*sqrt(max(1.0-axial*axial,0.0))+3.14159265*s*s
                span=h*abs(dot(n,u))+s
            } else {
                // Behind the emitting side: no light.
                if dot(u,d)>=0.0 { return vec3(0.0,0.0,0.0) }
                var helper=vec3(1.0,0.0,0.0)
                if abs(u.y)<0.9 { helper=vec3(0.0,1.0,0.0) }
                let b0=normalize(cross(helper,u))
                var angle=color.w
                if angle>4.5 { angle=angle-8.0 }
                let t=b0*cos(angle)+cross(u,b0)*sin(angle)
                let b=cross(u,t)
                q=d-t*clamp(dot(d,t),0.0-h,h)-b*clamp(dot(d,b),0.0-s,s)
                sp=q
                if dot(r,u)<(0.0-0.0001) {
                    let hit=r*(dot(d,u)/dot(r,u))-d
                    sp=d+t*clamp(dot(hit,t),0.0-h,h)+b*clamp(dot(hit,b),0.0-s,s)
                }
                facing=max((0.0-dot(u,q))/max(length(q),0.0001),0.0)
                span=h*abs(dot(n,t))+s*abs(dot(n,b))
            }
            let dist=max(length(q),0.0001)
            let light=q/dist
            let x=dot(n,light)
            let width=min(span/max(length(d),0.0001),1.0)
            var nd=self.horizon(x,width)
            var nb=self.horizon(0.0-x,width)
            var ratio=length(d)/pos.w
            let back_peak=max(back.x,max(back.y,back.z))
            if color.w<3.5 {
                ratio=dist/pos.w
                nd=max(x,0.0)
                nb=max(0.0-x,0.0)
            }
            let window=max(1.0-ratio*ratio*ratio*ratio,0.0)
            let irr=facing*area/(dist*dist+area)*window*window
            if irr<=0.0 { return vec3(0.0,0.0,0.0) }
            let sd=max(length(sp),0.0001)
            let sl=sp/sd
            let nl=max(dot(n,sl),0.0)
            if nd<=0.0 && nb*back_peak<=0.0 && (pbr<=0.5 || nl<=0.0) { return vec3(0.0,0.0,0.0) }
            var response=vec3(nd,nd,nd)*front
            if pbr>0.5 {
                let half_sum=sl+view
                let hv=half_sum/max(length(half_sum),0.0001)
                let nh=clamp(dot(n,hv),0.0,1.0)
                let vh=clamp(dot(view,hv),0.0,1.0)
                let alpha=sqrt(a2)
                let norm=alpha/max(min(alpha+max(h,s)/(2.0*sd),1.0),0.0001)
                let den=nh*nh*(a2-1.0)+1.0
                let dist_ggx=a2/max(3.14159265*den*den,0.000001)
                let geom=pa.z*nl/max(nl*(1.0-pa.y)+pa.y,0.0001)
                let f=f0+(vec3(1.0,1.0,1.0)-f0)*pow(1.0-vh,5.0)
                let spec=f*(dist_ggx*geom*norm*norm*nl/max(4.0*pa.x*nl,0.0001))
                let diffuse=(vec3(1.0,1.0,1.0)-f)*(dalb*(front*nd)+back*nb)
                response=(diffuse+spec)*pa.w
            }
            var bias_n=n
            if dot(n,d)<0.0 { bias_n=vec3(0.0,0.0,0.0)-n }
            let vis=self.local_shadow_visibility(index,wp,bias_n,pos.xyz,pos.w)
            return self.mat_light(color.xyz*(irr*vis),light,n,view,response)
        }
        // The sheet this pixel is: rgb what it transmits, w the share of its
        // diffuse light that leaves by the far side. Lanes without one: zero.
        sheet_response: fn() -> vec4 { return vec4(0.0,0.0,0.0,0.0) }
        // The share of this pixel's nonmetal light that shows what is behind
        // it (realtime glass): the diffuse lobe loses it.
        glass_share: fn() -> f32 { return 0.0 }
        // One light's contribution: the material `light` hook's stock body.
        // `radiance` arrives with falloff, cone and shadow applied; `brdf`
        // is the lane's response per unit radiance (N.L included).
        mat_light: fn(radiance: vec3, l: vec3, n: vec3, v: vec3, brdf: vec3) -> vec3 {
            return radiance*brdf
        }
        cluster_lights_f0: fn(wp: vec3, normal: vec3, eye: vec3, albedo: vec3, roughness: float, metallic: float, pbr: float, f0: vec3) -> vec3 {
            if self.cluster_on < 0.5 { return vec3(0.0,0.0,0.0) }
            let header=self.cluster_header(wp)
            // Most pixels sit in clusters no light reaches.
            if header.y < 0.5 { return vec3(0.0,0.0,0.0) }
            let n=normalize(normal)
            // The BRDF's per-pixel half, hoisted out of the light loop.
            let view=normalize(eye-wp)
            let ndv=max(dot(n,view),0.0001)
            let rough=clamp(roughness,0.03,1.0)
            let metal=clamp(metallic,0.0,1.0)
            let a2=rough*rough*rough*rough
            let k=(rough+1.0)*(rough+1.0)*0.125
            let pa=vec4(ndv,k,ndv/max(ndv*(1.0-k)+k,0.0001),mix(1.0,3.14159265,self.lin_ctl.x))
            let dalb=albedo*((1.0-metal)/3.14159265)
            let sheet=self.sheet_response()
            let glass=self.glass_share()
            let front=(1.0-glass)*(1.0-sheet.w)
            let back=sheet.xyz*((1.0-metal)*(1.0-glass)*sheet.w/3.14159265)
            var total=vec3(0.0,0.0,0.0)
            var i=0.0
            // Four light indices per texel: fetched once per four lights.
            var packed=vec4(0.0,0.0,0.0,0.0)
            while i<min(header.y,64.0) {
                let address=header.x+i
                let lane=address-floor(address*0.25)*4.0
                if i<0.5 || lane<0.5 {
                    packed=self.cluster_fetch(self.cluster_tex.z+floor(address*0.25))
                }
                var index=packed.x
                if lane>0.5 { index=packed.y }
                if lane>1.5 { index=packed.z }
                if lane>2.5 { index=packed.w }
                total=total+self.cluster_light(index,wp,n,view,f0,dalb,a2,pa,pbr,front,back)
                i=i+1.0
            }
            return total
        }
        // Ordinary callers retain their original roughness floor and F0.
        cluster_lights: fn(wp: vec3, normal: vec3, eye: vec3, albedo: vec3, roughness: float, metallic: float, pbr: float) -> vec3 {
            let metal = clamp(metallic, 0.0, 1.0)
            return self.cluster_lights_f0(wp, normal, eye, albedo, max(roughness, 0.045), metal, pbr, mix(vec3(0.04, 0.04, 0.04), albedo, metal))
        }
        cluster_sum: fn(wp: vec3, normal: vec3) -> vec3 {
            return self.cluster_lights(wp,normal,vec3(0.0,0.0,0.0),vec3(1.0,1.0,1.0),1.0,0.0,0.0)
        }
        cluster_pbr: fn(wp: vec3, normal: vec3, eye: vec3, albedo: vec3, roughness: float, metallic: float) -> vec3 {
            return self.cluster_lights(wp,normal,eye,albedo,roughness,metallic,1.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn light(p: Vec3f, r: f32) -> LmLight {
        LmLight::omni(p, vec3f(0.1, 0.2, 0.3), r)
    }
    fn camera() -> Option<(Mat4f, Mat4f)> {
        Some((Mat4f::identity(), Mat4f::perspective(70.0, 1.5, 0.1, 200.0)))
    }
    fn contains(c: &ClusterGrid, p: Vec3f, light: usize) -> bool {
        let Some(i) = c.cluster_at(p) else {
            return false;
        };
        c.indices[i * c.config.lights_per_cluster..i * c.config.lights_per_cluster + c.counts[i]]
            .contains(&light)
    }
    #[test]
    fn spot_cones_cull_clusters_behind_and_beside_them() {
        let b = |c: Vec3f| Bounds { min: c - vec3f(0.5, 0.5, 0.5), max: c + vec3f(0.5, 0.5, 0.5) };
        let (sin, cos) = 30.0f32.to_radians().sin_cos();
        let down = vec3f(0.0, -1.0, 0.0);
        let apex = vec3f(0.0, 10.0, 0.0);
        assert!(!outside_cone(b(vec3f(0.0, 0.0, 0.0)), apex, down, sin, cos), "on the axis");
        assert!(!outside_cone(b(vec3f(5.0, 0.0, 0.0)), apex, down, sin, cos), "inside the cone (26.6 deg)");
        assert!(outside_cone(b(vec3f(12.0, 0.0, 0.0)), apex, down, sin, cos), "beside it (50 deg)");
        assert!(outside_cone(b(vec3f(0.0, 14.0, 0.0)), apex, down, sin, cos), "behind the lamp");
        // A box straddling the edge is kept.
        assert!(!outside_cone(Bounds { min: vec3f(4.0, -1.0, -1.0), max: vec3f(8.0, 1.0, 1.0) }, apex, down, sin, cos));
    }
    #[test]
    fn more_than_eight_lights_reach_one_surface() {
        let mut c = ClusteredLights::default();
        c.build(&vec![light(vec3f(0.0, 1.0, -8.0), 5.0); 20], camera());
        for i in 0..20 {
            assert!(contains(&c.scene, vec3f(0.0, 0.0, -8.0), i));
        }
        assert_eq!(c.stats().overflow_references, 0);
    }
    #[test]
    fn a_steady_lens_keeps_its_boxes_and_lists_what_a_fresh_grid_lists() {
        let lights = [
            light(vec3f(0.0, 0.0, -6.0), 3.0),
            light(vec3f(5.0, 1.0, -20.0), 6.0),
            light(vec3f(-8.0, -2.0, -45.0), 12.0),
            light(vec3f(30.0, 0.0, 10.0), 4.0),
        ];
        let lens = Mat4f::perspective(70.0, 1.5, 0.1, 200.0);
        let wide = Mat4f::perspective(95.0, 1.5, 0.1, 200.0);
        let moved = Mat4f::look_at(vec3f(4.0, 1.0, 3.0), vec3f(10.0, 0.5, -30.0), vec3f(0.0, 1.0, 0.0));
        let lists = |g: &ClusterGrid| -> Vec<Vec<usize>> {
            (0..g.config.count()).map(|i| {
                let start = i * g.config.lights_per_cluster;
                g.indices[start..start + g.counts[i]].to_vec()
            }).collect()
        };
        let mut warm = ClusterGrid::default();
        warm.assign(&lights, Some((Mat4f::identity(), lens)));
        assert!(warm.bounds_lens.is_some());
        for (view, projection) in [(moved, lens), (moved, wide), (Mat4f::identity(), lens)] {
            warm.assign(&lights, Some((view, projection)));
            let mut fresh = ClusterGrid::default();
            fresh.assign(&lights, Some((view, projection)));
            assert_eq!(lists(&warm), lists(&fresh));
            assert_eq!(warm.stats.references, fresh.stats.references);
            assert!(warm.stats.references > 0);
        }
        // A world grid's boxes follow its lights: the next lens builds its own.
        warm.assign(&lights, None);
        assert!(warm.bounds_lens.is_none());
        warm.assign(&lights, Some((moved, lens)));
        let mut fresh = ClusterGrid::default();
        fresh.assign(&lights, Some((moved, lens)));
        assert_eq!(lists(&warm), lists(&fresh));
    }
    #[test]
    fn depth_slices_separate_near_and_far_lights() {
        let mut c = ClusteredLights::default();
        c.build(
            &[
                light(vec3f(0.0, 0.0, -4.0), 1.0),
                light(vec3f(0.0, 0.0, -80.0), 1.0),
            ],
            camera(),
        );
        assert!(contains(&c.scene, vec3f(0.0, 0.0, -4.0), 0));
        assert!(!contains(&c.scene, vec3f(0.0, 0.0, -4.0), 1));
        assert!(contains(&c.scene, vec3f(0.0, 0.0, -80.0), 1));
    }
    #[test]
    fn sphere_coverage_is_conservative_across_tile_and_depth_boundaries() {
        let mut c = ClusteredLights::default();
        let lights = [
            light(vec3f(0.0, 0.0, -0.5), 3.0),
            light(vec3f(4.0, 2.0, -12.0), 7.0),
            light(vec3f(-10.0, 4.0, -50.0), 20.0),
        ];
        c.build(&lights, camera());
        for (i, l) in lights.iter().enumerate() {
            for x in -6..=6 {
                for y in -6..=6 {
                    for z in -6..=6 {
                        let offset = vec3f(x as f32, y as f32, z as f32) * (l.radius / 6.0);
                        let p = l.pos + offset;
                        if offset.length() < l.radius && c.scene.cluster_at(p).is_some() {
                            assert!(contains(&c.scene, p, i), "missing light {i} at {p:?}");
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn xr_world_grid_covers_both_eyes_and_lights_behind_flat_camera() {
        let mut c = ClusteredLights::default();
        let lights = [
            light(vec3f(0.0, 0.0, 8.0), 4.0),
            light(vec3f(-8.0, 12.0, -3.0), 6.0),
        ];
        c.build(&lights, None);
        for (i, l) in lights.iter().enumerate() {
            for dx in [-0.04, 0.04] {
                assert!(contains(&c.scene, l.pos + vec3f(dx, 0.0, 0.0), i));
            }
        }
        assert!(c.stats().world_grid);
    }
    #[test]
    fn area_emitters_pack_their_kind_in_the_colour_and_mode_lanes() {
        use crate::lightmap::{AreaEmitter, AreaRect};
        let rect = AreaRect { tangent: vec3f(1.0, 0.0, 0.0), half_width: 2.0, half_height: 0.5 };
        let tube = AreaEmitter::Tube { axis: vec3f(3.0, 0.0, 0.0), half_length: 1.5, radius: 0.25 };
        let lights: Vec<_> = [AreaEmitter::LegacyRect(rect), AreaEmitter::Rect(rect), tube]
            .into_iter()
            .map(|area| LmLight { area: Some(area), dir: vec3f(0.0, -1.0, 0.0), ..light(vec3f(0.0, 0.0, -8.0), 5.0) })
            .collect();
        let mut c = ClusteredLights::default();
        c.build(&lights, camera());
        let mut data = Vec::new();
        c.scene.pack(&mut data, &c.lights, &[], &[]);
        let row = |i: usize| -> &[f32] { &data[(c.scene.light_texel + i * 3) * 4..][..12] };
        let angle = rect.angle_about(vec3f(0.0, -1.0, 0.0));
        for (i, (kind, mode, extent)) in [(angle, -5.5, 2.0), (8.0 + angle, -5.5, 2.0), (4.0, -5.25, 1.5)].into_iter().enumerate() {
            let row = row(i);
            assert_eq!((row[7], row[11]), (kind, mode), "light {i}");
            assert!((vec3f(row[8], row[9], row[10]).length() - extent).abs() < 1e-6, "light {i}");
        }
        assert!(row(0)[7] < 3.5 && row(1)[7] > 4.5, "a legacy rectangle never decodes as a tube or a new one");
    }

    #[test]
    fn a_spot_wearing_a_cookie_packs_its_record_between_the_lights_and_the_shadows() {
        let at = vec3f(0.0, 0.0, -8.0);
        let spot = LmLight { dir: vec3f(0.0, 0.0, -1.0), cone: Some((10.0, 25.0)), ..light(at, 5.0) };
        let lights = vec![spot, light(vec3f(1.0, 0.0, -8.0), 5.0)];
        let id = crate::cookies::CookieAtlas::default().insert(&crate::cookies::CookiePattern::Bars { count: 4, width: 0.3 }).unwrap();
        let mut c = ClusteredLights::default();
        c.cookies.set_lamp(at, Some((id, 0.5)));
        // A gobo on the omni's place is ignored: only a spot projects one.
        c.cookies.add_frame_lamp(vec3f(1.0, 0.0, -8.0), id, 0.0);
        c.build(&lights, camera());
        let mut data = Vec::new();
        c.scene.pack(&mut data, &c.lights, &c.cookies.rows, &[]);
        assert_eq!(c.scene.cookie_texel, c.scene.light_texel + c.lights.len() * 3, "the records follow the light rows");
        assert_eq!(c.scene.shadow_texel, c.scene.cookie_texel + c.lights.len(), "one record a light, then the shadow rows");
        let record = |i: usize| -> &[f32] { &data[(c.scene.cookie_texel + i) * 4..][..4] };
        let worn = c.lights.iter().position(|l| l.cone.is_some()).expect("the spot is kept");
        let r = id.rect();
        assert_eq!(record(worn), &[r[0], r[1], r[2], 0.5]);
        assert_eq!(record(1 - worn), &[0.0; 4], "an omni wears no gobo");
        // No lamp wearing one: no records, and the table's offset reads none.
        c.cookies.set_lamp(at, None);
        c.build(&lights, camera());
        c.scene.pack(&mut data, &c.lights, &c.cookies.rows, &[]);
        assert_eq!(c.scene.shadow_texel, c.scene.cookie_texel);
    }

    #[test]
    fn overflow_is_bounded_reported_and_prefers_stronger_lights() {
        let mut c = ClusteredLights::default();
        c.set_config(ClusterConfig {
            lights_per_cluster: 8,
            ..Default::default()
        });
        let mut lights = vec![light(vec3f(0.0, 0.0, -8.0), 5.0); 20];
        lights[19].color = vec3f(5.0, 5.0, 5.0);
        c.build(&lights, camera());
        assert!(c.stats().overflow_references > 0);
        assert_eq!(c.stats().max_lights_in_cluster, 8);
        assert!(contains(&c.scene, vec3f(0.0, 0.0, -8.0), 19));
    }
    /// A reader walking the lists for its lamps (the fog march's flagged
    /// ones) may do so only where no cluster dropped one and the grid
    /// reaches as far as it reads.
    #[test]
    fn the_lists_hold_every_lamp_without_overflow_and_inside_the_grid() {
        let mut c = ClusteredLights::default();
        c.build(&vec![light(vec3f(0.0, 1.0, -8.0), 5.0); 20], camera());
        assert!(c.lists_every_lamp_to(76.0) && c.lists_every_lamp_to(150.0));
        assert!(!c.lists_every_lamp_to(400.0), "past the camera's far plane");
        c.set_config(ClusterConfig { lights_per_cluster: 8, ..Default::default() });
        c.build(&vec![light(vec3f(0.0, 0.0, -8.0), 5.0); 20], camera());
        assert!(!c.lists_every_lamp_to(76.0), "an overflowing cluster dropped lamps");
        c.set_config(ClusterConfig::default());
        c.build(&[light(vec3f(0.0, 0.0, 8.0), 4.0)], None);
        assert!(c.lists_every_lamp_to(1.0e6), "a world grid spans every lamp's reach");
    }
    #[test]
    fn frame_budget_keeps_the_strongest_lights_for_the_view() {
        let eye = vec3f(100.0, 0.0, 0.0);
        let mut view = Mat4f::identity();
        view.v[12] = -eye.x;
        let lights = [
            LmLight::omni(vec3f(0.0, 0.0, -2.0), vec3f(1.0, 1.0, 1.0), 200.0),
            LmLight::omni(eye + vec3f(0.0, 0.0, -2.0), vec3f(2.0, 2.0, 2.0), 0.1),
            LmLight::omni(eye + vec3f(0.0, 0.0, -1.0), vec3f(1.0, 1.0, 1.0), 20.0),
            LmLight::omni(eye + vec3f(0.0, 0.0, -3.0), vec3f(1.0, 1.0, 1.0), 20.0),
            LmLight::omni(eye + vec3f(0.0, 0.0, -4.0), vec3f(1.0, 1.0, 1.0), 20.0),
            LmLight::omni(eye + vec3f(0.0, 0.0, -10.0), vec3f(100.0, 100.0, 100.0), 20.0),
        ];
        let mut c = ClusteredLights::default();
        c.set_config(ClusterConfig { tiles_x: 1, tiles_y: 1, slices: 2, max_lights: 4, ..Default::default() });
        c.build(&lights, Some((view, camera().unwrap().1)));
        assert_eq!(c.stats().rejected_lights, 2);
        assert_eq!(c.lights.len(), 4);
        for light in &lights[2..] {
            assert!(c.lights.iter().any(|kept| kept.pos == light.pos), "near or bright light kept: {:?}", light.pos);
        }
        c.set_config(ClusterConfig { max_lights: 1, ..c.config() });
        c.build(&lights, None);
        assert_eq!(c.lights[0].color, lights[5].color, "without a view intensity wins");
        c.set_config(ClusterConfig { max_lights: 6, ..c.config() });
        c.build(&lights, camera());
        assert_eq!(c.lights.iter().map(|l| l.pos).collect::<Vec<_>>(), lights.iter().map(|l| l.pos).collect::<Vec<_>>(), "under budget preserves input order");
    }

    #[test]
    fn empty_frame_removes_old_lights_and_packed_references_are_valid() {
        let mut c = ClusteredLights::default();
        // The grid and light fit in one texture row, but the spot's face crosses into the next.
        c.set_config(ClusterConfig { tiles_x: 25, tiles_y: 5, slices: 2, ..Default::default() });
        let spot = LmLight {
            dir: vec3f(0.0, 0.0, -1.0), cone: Some((10.0, 25.0)), shadows: true,
            ..light(vec3f(0.0, 0.0, -8.0), 0.5)
        };
        c.build(&[spot], camera());
        assert!(c.stats().references > 0, "the spot has packed cluster references");
        c.shadows.prepare(&c.lights, &[true], Vec3f::default());
        c.shadows.pack_metadata();
        let mut data = Vec::new();
        c.scene.pack(&mut data, &c.lights, &[], c.shadows.metadata());
        assert_eq!(c.scene.shadow_texel, c.scene.light_texel + c.lights.len() * 3, "shadow headers follow the light rows");
        let start = c.scene.shadow_texel * 4;
        let end = start + c.shadows.metadata().len();
        assert_eq!(end - start, 6 * 4, "one spot header and five face texels");
        assert!(start < TEXTURE_WIDTH * 4 && end > TEXTURE_WIDTH * 4, "shadow rows cross the texture row boundary");
        assert!(data.len() >= end, "pack reserves the shadow rows");
        data[start..].fill(f32::NAN);
        c.scene.write_shadow_metadata(&mut data, c.shadows.metadata());
        assert_eq!(&data[start..end], c.shadows.metadata(), "shadow rows land at the shader's base texel");
        assert_eq!(data[start + 2], 1.0, "the face offset is relative to the shadow headers");
        assert!(data[end..].iter().all(|&v| v == 0.0), "unused texels after the face are cleared");
        for i in 0..c.config().count() {
            let start = data[i * 4] as usize;
            let count = data[i * 4 + 1] as usize;
            assert!(start + count <= c.stats().references);
            for j in start..start + count {
                assert!((data[c.config().count() * 4 + j] as usize) < c.lights.len());
            }
        }
        c.build(&[], camera());
        c.scene.pack(&mut data, &c.lights, &[], c.shadows.metadata());
        c.shadows.prepare(&c.lights, &[], Vec3f::default());
        c.shadows.pack_metadata();
        c.scene.write_shadow_metadata(&mut data, c.shadows.metadata());
        assert!(c.shadows.metadata().is_empty(), "an empty frame has no shadow rows");
        assert!(data[start..end].iter().all(|&v| v == 0.0), "the previous spot's rows are cleared");
        assert_eq!(c.stats().references, 0);
        assert_eq!(c.stats().lights, 0);
        assert!(c.scene.counts.iter().all(|&n| n == 0));
    }
    #[test]
    fn views_assign_the_frames_budgeted_lights_and_share_its_shadow_rows() {
        fn texture_bits(cx: &mut Cx, grid: &ClusterGrid) -> Vec<u32> {
            let texture = grid.texture.as_ref().expect("the grid uploaded its table");
            let TextureFormat::VecRGBAf32 { data: Some(data), .. } = texture.get_format(cx) else {
                panic!("the cluster texture must retain its packed float table");
            };
            data.iter().map(|v| v.to_bits()).collect()
        }

        let mut cx = crate::renderer::variants::tests::shader_cx();
        let mut material = cx.with_vm(|vm| crate::shaders::DrawSceneCube::script_new_with_default(vm));
        let scene = DrawPass::new(&mut cx);
        let view = DrawPass::new(&mut cx);
        let event = DrawEvent::default();
        let mut c = ClusteredLights::default();
        c.set_config(ClusterConfig { tiles_x: 25, tiles_y: 5, slices: 2, max_lights: 1, ..Default::default() });
        c.shadows.set_config(crate::local_shadows::LocalShadowConfig { max_faces: 1, resolution: 128 });
        let eye = vec3f(20.0, 0.0, 0.0);
        let point = eye + vec3f(0.0, 0.0, -8.0);
        let spot = LmLight {
            dir: vec3f(0.0, 0.0, -1.0), cone: Some((10.0, 25.0)), shadows: true,
            ..light(point, 0.5)
        };
        let other = light(eye + vec3f(0.0, 0.0, -1.0), 0.1);
        assert!(other.view_contribution(Some(eye)) > spot.view_contribution(Some(eye)),
            "budgeting by the view would choose the other lamp");
        let lamps = [other, spot];
        let mut camera_view = Mat4f::identity();
        camera_view.v[12] = -eye.x;

        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&scene, Some(1.0));
        c.update(draw.cx, &lamps, camera());
        c.render_shadows(&mut draw, Vec3f::default(), &[], &[]);
        assert_eq!(c.stats().rejected_lights, 1, "the scene budget drops one lamp");
        assert_eq!(c.lights[0].pos, point, "the scene assigns index zero to the spot");
        assert!(c.scene.cluster_at(point).is_none(), "the spot lies outside the scene frustum");
        assert_eq!(c.stats().shadows.rendered_faces, 1, "the scene records the offscreen spot face");
        let scene_bits = texture_bits(draw.cx, &c.scene);
        let mut joined = ClusteredLights::default();
        joined.set_config(c.config());
        joined.shadows.set_config(c.shadows.config());
        let statics = crate::local_shadows::StaticCasters::default();
        joined.update_with_shadows(&mut draw, &lamps, camera(), Vec3f::default(), &statics, &[]);
        assert_eq!(texture_bits(draw.cx, &joined.scene), scene_bits,
            "packing current shadow rows with the grid matches the separate API calls");
        draw.end_pass(&scene);

        draw.begin_pass(&view, Some(1.0));
        c.view(&mut draw, view.draw_pass_id(), camera());
        assert!(c.views.is_empty() && c.bound.is_none(), "a matching camera binds the scene without allocating a grid");
        let stats = c.view(&mut draw, view.draw_pass_id(), Some((camera_view, camera().unwrap().1)));
        let grid = c.bound_grid();
        assert!(contains(grid, point, 0), "the view finds the scene's index for the spot at its world position");
        assert_ne!(grid.texture.as_ref().unwrap().texture_id(), c.scene.texture.as_ref().unwrap().texture_id(),
            "the view uploads to a separate texture");
        assert_eq!(texture_bits(draw.cx, &c.scene), scene_bits, "assigning the view preserves every scene texture bit");
        let view_bits = texture_bits(draw.cx, grid);
        assert_ne!(grid.light_texel, c.scene.light_texel, "the view's cluster references shift its light and shadow rows");
        assert_eq!(&view_bits[grid.light_texel * 4..grid.shadow_texel * 4],
            &scene_bits[c.scene.light_texel * 4..c.scene.shadow_texel * 4], "view light indices address the frame's light table");
        let shadow = grid.shadow_texel * 4;
        let size = c.shadows.metadata().len();
        assert_eq!(size, 6 * 4, "the spot contributes one shadow header and five face texels");
        assert!(shadow < TEXTURE_WIDTH * 4 && shadow + size > TEXTURE_WIDTH * 4,
            "the view's spot face crosses a texture row");
        assert_eq!(&view_bits[shadow..shadow + size],
            &scene_bits[c.scene.shadow_texel * 4..c.scene.shadow_texel * 4 + size], "the view copies the frame's shadow rows at its own offset");
        let vars = &mut material.cube.draw_vars;
        vars.ensure_compiled(draw.cx);
        let shader = vars.draw_shader_id.expect("the cube has its lighting shader");
        let slot = draw.draw_shaders[shader.index].mapping.textures.iter()
            .position(|input| input.id == id!(cluster_data)).expect("the cube samples a cluster table");
        for (scene_bind, expected) in [(false, grid), (true, &c.scene)] {
            if scene_bind {
                c.bind_scene(draw.cx, vars, true);
            } else {
                c.bind(draw.cx, vars, true);
            }
            assert_eq!(vars.texture_slots[slot].as_ref().map(Texture::texture_id),
                expected.texture.as_ref().map(Texture::texture_id), "scene bind {scene_bind} selects the matching texture");
            let mut base = [f32::NAN];
            vars.get_uniform(draw.cx, id!(local_shadow_tex), &mut base);
            assert_eq!(base[0], expected.shadow_texel as f32, "scene bind {scene_bind} selects that texture's shadow rows");
        }
        assert_eq!(stats.shadows.offscreen_lights, 1, "the view reports the frame's offscreen allocation");
        assert_eq!((stats.shadows.rendered_faces, stats.shadows.caster_draws, stats.shadows.encode_us),
            (0, 0, 0), "the view reports no shadow rendering");
        c.unbind();
        draw.end_pass(&view);
        drop(draw);

        let mut draw = CxDraw::new(&mut cx, &event);
        c.update(draw.cx, &lamps, None);
        assert_eq!(c.views.len(), 1, "the previous scene drawing's view grid is retained");
        c.view(&mut draw, view.draw_pass_id(), None);
        assert!(c.bound.is_none(), "two XR cameras share the scene world grid");
        drop(draw);
        let mut draw = CxDraw::new(&mut cx, &event);
        c.update(&mut draw, &lamps, camera());
        assert!(c.views.is_empty(), "a view grid unused since the previous scene draw is pruned");
    }

    #[test]
    fn invalid_lights_are_rejected_and_config_is_clamped() {
        let mut c = ClusteredLights::default();
        c.set_config(ClusterConfig {
            tiles_x: 0,
            tiles_y: 0,
            slices: 0,
            max_lights: 0,
            lights_per_cluster: usize::MAX,
        });
        c.build(
            &[
                light(vec3f(f32::NAN, 0.0, 0.0), 2.0),
                light(vec3f(0.0, 0.0, -5.0), -1.0),
                LmLight { color: Vec3f::default(), ..light(vec3f(0.0, 0.0, -5.0), 5.0) },
            ],
            None,
        );
        assert_eq!(c.stats().rejected_lights, 2, "a lamp that is off is left out, not rejected");
        assert_eq!(c.stats().references, 0);
        assert_eq!(c.config().lights_per_cluster, MAX_CLUSTER_LIGHTS);
    }

    #[test]
    fn transformed_and_orthographic_views_keep_sphere_coverage() {
        let view = Mat4f::look_at(
            vec3f(18.0, 11.0, 20.0),
            vec3f(0.0, 0.0, 0.0),
            vec3f(0.0, 1.0, 0.0),
        );
        for projection in [
            camera().unwrap().1,
            Mat4f::ortho(-30.0, 30.0, 20.0, -20.0, 0.1, 200.0, 1.0, 1.0),
        ] {
            let mut c = ClusteredLights::default();
            let lights = [
                light(vec3f(0.0, 0.0, 0.0), 8.0),
                light(vec3f(-9.0, 4.0, 2.0), 5.0),
            ];
            c.build(&lights, Some((view, projection)));
            for (i, l) in lights.iter().enumerate() {
                for x in -4..=4 {
                    for y in -4..=4 {
                        for z in -4..=4 {
                            let offset = vec3f(x as f32, y as f32, z as f32) * (l.radius / 4.0);
                            let p = l.pos + offset;
                            if offset.length() < l.radius && c.scene.cluster_at(p).is_some() {
                                assert!(
                                    contains(&c.scene, p, i),
                                    "missing transformed light {i} at {p:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tiny_world_grid_lights_have_finite_lookup() {
        let mut c = ClusteredLights::default();
        let p = vec3f(100000.0, 100000.0, 100000.0);
        c.build(&[light(p, 0.00001)], None);
        assert!(contains(&c.scene, p, 0));
        assert!(c.scene
            .rows
            .iter()
            .all(|r| r.x.is_finite() && r.y.is_finite() && r.z.is_finite() && r.w.is_finite()));
    }

    #[test]
    fn the_tier_caps_the_lights_a_cluster_lists_below_the_hosts_own_ask() {
        let mut c = ClusteredLights::default();
        let mut lights = vec![light(vec3f(0.0, 0.0, -8.0), 5.0); 20];
        lights[19].color = vec3f(5.0, 5.0, 5.0);
        c.set_tier_lights_per_cluster(4);
        assert_eq!(c.config().lights_per_cluster, 4, "the default 32 is capped");
        c.build(&lights, camera());
        assert_eq!(c.stats().max_lights_in_cluster, 4);
        assert!(c.stats().overflow_references > 0);
        assert!(contains(&c.scene, vec3f(0.0, 0.0, -8.0), 19), "the strongest light survives the cap");
        c.set_config(ClusterConfig { lights_per_cluster: 2, ..Default::default() });
        assert_eq!(c.config().lights_per_cluster, 2, "a host may ask for fewer");
        c.set_config(ClusterConfig { lights_per_cluster: 32, ..Default::default() });
        c.set_tier_lights_per_cluster(8);
        assert_eq!(c.config().lights_per_cluster, 8);
        c.set_tier_lights_per_cluster(MAX_CLUSTER_LIGHTS);
        assert_eq!(c.config().lights_per_cluster, 32, "lifting the cap restores the host's ask");
    }

    #[test]
    fn an_unchanged_table_is_not_uploaded_again() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut c = ClusteredLights::default();
        let lights = [light(vec3f(0.0, 0.0, -8.0), 5.0), light(vec3f(3.0, 0.0, -9.0), 4.0)];
        let pending = |c: &ClusteredLights, cx: &mut Cx| {
            let texture = c.scene.texture.clone().expect("the table exists");
            let pending = texture.upload_pending(cx);
            // The platform would upload it before the next frame.
            let TextureFormat::VecRGBAf32 { updated, .. } = texture.get_format(cx) else { unreachable!() };
            *updated = TextureUpdated::Empty;
            pending
        };
        c.update(&mut cx, &lights, camera());
        assert!(pending(&c, &mut cx) && c.stats().upload_bytes > 0, "the first table goes up");
        c.update(&mut cx, &lights, camera());
        assert!(!pending(&c, &mut cx) && c.stats().upload_bytes == 0, "the same camera and lights pack the same table");
        let mut moved = lights.clone();
        moved[1].pos.x += 0.5;
        c.update(&mut cx, &moved, camera());
        assert!(pending(&c, &mut cx) && c.stats().upload_bytes > 0, "a moved light");
        let mut view = camera().unwrap();
        view.0.v[12] += 20.0;
        c.update(&mut cx, &moved, Some(view));
        assert!(pending(&c, &mut cx), "a moved camera");
        c.update(&mut cx, &moved, Some(view));
        assert!(!pending(&c, &mut cx), "and still again");
        c.set_config(ClusterConfig { lights_per_cluster: 16, ..c.config() });
        c.update(&mut cx, &moved, Some(view));
        assert!(!pending(&c, &mut cx), "the table's texels follow what it lists, not the cap's room for more");
    }

}
