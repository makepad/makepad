//! Bounded realtime local shadow atlas (v2).
//!
//! * A spot occupies one square tile, a point six (a cube). Tiles come in
//!   power-of-two sizes from the configured maximum down to an eighth of it,
//!   chosen per light by importance (brightness and apparent size from the
//!   eye), and packed by a buddy allocator into a 4:2 atlas (8 max-size
//!   blocks). A light that does not fit at its size is offered the next
//!   smaller one; only when even the smallest does not fit does it light
//!   UNSHADOWED (never dark), and that happens to the lowest-ranked lights
//!   first because allocation runs in rank order.
//! * Ranking keeps last frame's owners (hysteresis), so the budget boundary
//!   does not flicker, and a light dimmed to nothing (a street lamp at noon)
//!   never takes atlas faces.
//! * Faces keep their cached shadows until the light, tile or casters change.
//!   A dirty face clears its tile with a far-plane quad using a greater depth
//!   test, then draws its casters over the full depth range. An invalid atlas
//!   is cleared as a whole and every resident face is redrawn.
//! * Cube faces are rendered a couple of texels wider than 90 degrees, so a
//!   filter footprint at a face edge reads real depth instead of a clamped
//!   border (the seam between cube faces).
use crate::{
    gpu_lightmap::{GpuLmMover, ShadowPaint, ShadowRows},
    lightmap::LmLight,
    shaders::*,
};
use makepad_draw::*;
use crate::gpu_lightmap::ShadowMask;
use std::hash::{Hash, Hasher};

mod casters;
pub(crate) use casters::{Casters, StaticCasters, StaticKey};

/// Hard cap on faces per frame (metadata rows, draw lists).
const MAX_FACES: usize = 64;
/// Atlas blocks of the maximum tile size: 4 columns x 2 rows.
const ROOT_COLS: usize = 4;
const ROOT_ROWS: usize = 2;
/// Smallest tile: the maximum tile size >> MIN_TIER_SHIFT.
const MIN_TIER_SHIFT: u32 = 3;
/// Scale and offset of projected depth stored in every face.
const LOCAL_DEPTH_WINDOW: (f32, f32) = (1.0, 0.0);
/// Keep the quad inside the depth shader's 0.999 face clip before mapping it to the tile.
const CLEAR_QUAD_EXTENT: f32 = 0.9985;
/// Texels a cube face is widened by on every side (cross-face filtering).
const CUBE_GUARD: f32 = 2.0;

/// Shader layout and atlas format must agree for the lifetime of the app.
pub(crate) fn hardware_shadow_maps() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MAKEPAD_LOCAL_SHADOWS").as_deref() != Ok("legacy")
            && std::env::var("MAKEPAD_CLUSTERED").as_deref() != Ok("off")
            && std::env::var("MAKEPAD_HAL_BACKEND").as_deref() != Ok("headless")
    })
}

/// `max_faces` caps the faces per frame; `resolution` is the LARGEST tile
/// edge. The atlas is `4 * resolution` x `2 * resolution` (4096 x 2048 at
/// the default 1024: 32 MiB of D32 plus the R32F colour target).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalShadowConfig {
    pub max_faces: usize,
    pub resolution: usize,
}
impl Default for LocalShadowConfig {
    fn default() -> Self {
        Self {
            max_faces: MAX_FACES,
            resolution: 1024,
        }
    }
}
impl LocalShadowConfig {
    pub fn clamped(self) -> Self {
        Self {
            max_faces: self.max_faces.min(MAX_FACES),
            resolution: self.resolution.clamp(128, 1024).next_power_of_two(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LocalShadowStats {
    /// Lights and faces allocated for visible clusters.
    pub lights: usize,
    pub faces: usize,
    /// Additional lights with faces in unused atlas space.
    pub offscreen_lights: usize,
    /// Faces re-rendered this frame (the rest came from the cache).
    pub rendered_faces: usize,
    pub omitted_lights: usize,
    /// Lights that got a smaller tile than their importance asked for.
    pub downsized_lights: usize,
    pub caster_draws: usize,
    pub encode_us: u64,
    /// Smoothed GPU time of the atlas pass in ms (Metal command-buffer
    /// timing; 0 on backends that do not report it).
    pub gpu_ms: f32,
}

#[derive(Clone, Copy, Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct ShadowRecord {
    pub first: usize,
    /// 0=no request, -1=omitted, 1=spot, 6=point.
    pub count: i32,
    pub near: f32,
    pub far: f32,
    /// Tile edge in texels of this light's faces.
    pub tile: usize,
}

/// One light's tile request while the frame's atlas is being sized.
#[derive(Clone, Copy)]
struct TilePlan {
    light: usize,
    rank: usize,
    count: usize,
    want: usize,
    tile: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirtyReason {
    NewFace,
    Statics,
    Camera,
    TileOnly,
    Movers,
}

#[derive(Clone, Copy, PartialEq)]
struct Face {
    light: usize,
    static_only: bool,
    dirty_reason: Option<DirtyReason>,
    /// Which face of the light (0 for a spot, 0..6 for a point).
    index: usize,
    key: u64,
    origin: Vec3f,
    radius: f32,
    rx: Vec4f,
    ry: Vec4f,
    rz: Vec4f,
    tile: Vec4f,
    /// Texel rect (x, y, edge) in the atlas.
    rect: (usize, usize, usize),
    /// A skinned/morphed (pose-changing) mover was drawn into this face.
    had_live: bool,
    /// Identity of the rigid movers inside the face when it was rendered
    /// (geometry + exact transform, order-independent).
    movers_hash: u64,
}

/// Score multiplier for a light that held faces last frame: a challenger must
/// clearly out-rank it before the budget changes hands.
const OWNER_BONUS: f32 = 1.5;

/// Frame-stable identity of a light (lists are rebuilt every frame).
fn light_key(l: &LmLight) -> u64 {
    let q = |v: f32| ((v * 10.0).round() as i64 as u64) & 0x1f_ffff;
    q(l.pos.x) | (q(l.pos.y) << 21) | (q(l.pos.z) << 42) ^ (l.radius.to_bits() as u64).rotate_left(7)
}

fn dot(r: Vec4f, p: Vec3f) -> f32 {
    r.x * p.x + r.y * p.y + r.z * p.z + r.w
}
fn camera_rows(pos: Vec3f, dir: Vec3f, focal: f32) -> (Vec4f, Vec4f, Vec4f) {
    let forward = dir.normalize();
    let up = if forward.y.abs() > 0.95 {
        vec3f(0.0, 0.0, 1.0)
    } else {
        vec3f(0.0, 1.0, 0.0)
    };
    let right = Vec3f::cross(forward, up).normalize();
    let up = Vec3f::cross(right, forward).normalize();
    let row = |axis: Vec3f| vec4(axis.x, axis.y, axis.z, -axis.dot(pos));
    (row(right * focal), row(up * focal), row(forward))
}

fn in_face(face: &Face, near: f32, far: f32, min: Vec3f, max: Vec3f) -> bool {
    // The projected far plane is a square. Beyond the lamp sphere even a
    // caster inside one of its corners cannot reach a lit receiver.
    let delta = Vec3f::max_componentwise(face.origin - max, min - face.origin);
    let outside = Vec3f::max_componentwise(delta, Vec3f::default());
    if outside.dot(outside) > far * far { return false; }
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    let extent = |r: Vec4f| r.x.abs() * half.x + r.y.abs() * half.y + r.z.abs() * half.z;
    let z = dot(face.rz, center);
    let ze = extent(face.rz);
    if z + ze < near || z - ze > far {
        return false;
    }
    for r in [face.rx, face.ry] {
        for sign in [-1.0, 1.0] {
            let plane = vec4(
                face.rz.x + sign * r.x,
                face.rz.y + sign * r.y,
                face.rz.z + sign * r.z,
                face.rz.w + sign * r.w,
            );
            if dot(plane, center) + extent(plane) < 0.0 {
                return false;
            }
        }
    }
    true
}

/// A subtexel rail can still shadow a whole row of samples. Reject it only
/// when its entire projected interval misses the single-sample depth grid.
fn casts_into(face: &Face, record: &ShadowRecord, min: Vec3f, max: Vec3f) -> bool {
    if !in_face(face, record.near, record.far, min, max) { return false; }
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    let extent = |r: Vec4f| r.x.abs() * half.x + r.y.abs() * half.y + r.z.abs() * half.z;
    let z = dot(face.rz, center);
    let ze = extent(face.rz);
    if z - ze <= record.near { return true; }
    let half_tile = (face.rect.2 - 2) as f32 * 0.5;
    for r in [face.rx, face.ry] {
        let e = extent(r);
        if (e + ze) * 2.0 * half_tile < z - ze {
            let x = dot(r, center);
            let lo = (x - e) / if x < e { z - ze } else { z + ze };
            let hi = (x + e) / if x < -e { z + ze } else { z - ze };
            if !crate::renderer::hits_sample(lo, hi, half_tile * 2.0) { return false; }
        }
    }
    true
}

/// A mover as the face cache sees it: bounds for culling, an identity
/// (geometry + exact transform) and whether its shape changes by itself.
/// Rigid movers cull by their posed AABB; skinned and morphed ones by the
/// rest AABB grown by its own size plus a metre (a posed limb can leave the
/// rest box, never by that much), and are always "live".
#[derive(Clone, Copy)]
struct MoverBox {
    min: Vec3f,
    max: Vec3f,
    id: u64,
    group: u64,
    live: bool,
}

/// What a masked caster's face depends on besides its geometry.
fn hash_mask(mask: Option<&ShadowMask>, h: &mut std::collections::hash_map::DefaultHasher) {
    let Some(mask) = mask else { return };
    mask.texture.texture_id().hash(h);
    for v in mask.ctl() {
        v.to_bits().hash(h);
    }
}

fn mover_box(m: &GpuLmMover) -> MoverBox {
    let (lo, hi) = crate::lightmap::world_bounds(&m.transform, (m.min, m.max));
    let live = m.skin.is_some() || m.morph.is_some();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    m.geometry.hash(&mut h);
    hash_mask(m.cutout.as_ref(), &mut h);
    let group = h.finish();
    for v in m.transform.v {
        v.to_bits().hash(&mut h);
    }
    let (min, max) = if live {
        let pad = (hi - lo) * 0.5 + vec3f(1.0, 1.0, 1.0);
        (lo - pad, hi + pad)
    } else {
        (lo, hi)
    };
    MoverBox { min, max, id: h.finish(), group, live }
}

/// Buddy allocator over the atlas: ROOT_COLS x ROOT_ROWS blocks of `max`
/// texels, split into quarters on demand. Deterministic for a given request
/// sequence, so an unchanged light set gets unchanged tiles (the cache key).
#[derive(Default)]
struct Buddy {
    max: usize,
    /// Free blocks per level (level 0 = max size), each an (x, y) origin.
    free: Vec<Vec<(usize, usize)>>,
}
impl Buddy {
    fn reset(&mut self, max: usize) {
        self.max = max;
        self.free.resize_with(MIN_TIER_SHIFT as usize + 1, Vec::new);
        for level in &mut self.free {
            level.clear();
        }
        // Reverse push so pop() hands out blocks in reading order.
        for row in (0..ROOT_ROWS).rev() {
            for col in (0..ROOT_COLS).rev() {
                self.free[0].push((col * max, row * max));
            }
        }
    }
    fn alloc(&mut self, size: usize) -> Option<(usize, usize)> {
        let level = (self.max / size).trailing_zeros() as usize;
        if level >= self.free.len() {
            return None;
        }
        let mut from = level;
        while self.free[from].is_empty() {
            if from == 0 {
                return None;
            }
            from -= 1;
        }
        while from < level {
            let (x, y) = self.free[from].pop().unwrap();
            let half = self.max >> (from + 1);
            from += 1;
            for (dx, dy) in [(1, 1), (0, 1), (1, 0)] {
                self.free[from].push((x + dx * half, y + dy * half));
            }
            self.free[from].push((x, y));
        }
        self.free[level].pop()
    }
    /// Count the tiles available by splitting free blocks at least this large.
    fn fits(&self, tile: usize, count: usize) -> bool {
        let level = (self.max / tile).trailing_zeros() as usize;
        let available: usize = self.free[..=level].iter().enumerate()
            .map(|(from, blocks)| blocks.len() << (2 * (level - from)))
            .sum();
        available >= count
    }
    fn release(&mut self, size: usize, at: (usize, usize)) {
        let level = (self.max / size).trailing_zeros() as usize;
        self.free[level].push(at);
    }
}

pub(crate) struct LocalShadows {
    scene_time: Option<f32>,
    pub soft_filter: bool,
    /// Apparent emitter radius in world units for bounded contact-hardening.
    pub source_radius: f32,
    config: LocalShadowConfig,
    pub records: Vec<ShadowRecord>,
    pub data: Vec<f32>,
    faces: Vec<Face>,
    /// Last frame's faces: the cache the new allocation is matched against.
    prev_faces: Vec<Face>,
    ranked: Vec<(f32, usize)>,
    /// Keys of the lights that held faces last frame (sorted), for hysteresis.
    owners: Vec<u64>,
    next_owners: Vec<u64>,
    buddy: Buddy,
    plan: Vec<TilePlan>,
    /// Faces to re-render this frame (indices into `faces`).
    dirty: Vec<usize>,
    /// Whether unchanged tiles can be reused on the next render.
    atlas_valid: bool,
    paint: ShadowPaint,
    /// The last render drew shadowed lamps short of whole.
    drew_unready: bool,
    statics_hash: u64,
    frames: u64,
    acc_rendered: usize,
    acc_full: usize,
    miss_reasons: [usize; 5],
    movers: Vec<MoverBox>,
    visible_movers: Vec<Vec<usize>>,
    visible_statics: Vec<usize>,
    pub(crate) static_rows: ShadowRows,
    pub texture: Option<Texture>,
    metadata: Vec<f32>,
    depth: Option<Texture>,
    allocation_size: (usize, usize),
    pass: Option<DrawPass>,
    list: Option<DrawList>,
    rigid: Option<DrawLmLampDepth>,
    /// `rigid` without the face clip, for draws scissored to their tile.
    inside: Option<DrawLmLampDepthInside>,
    skinned: Option<DrawLocalShadowSkinned>,
    masked: Option<DrawLmLampDepthCutout>,
    masked_skinned: Option<DrawLocalShadowSkinnedCutout>,
    clear: Option<DrawLmLampDepth>,
    clear_quad: Option<Geometry>,
    pub stats: LocalShadowStats,
    gpu_ms: f32,
}
impl Default for LocalShadows {
    fn default() -> Self {
        Self {
            scene_time: None,
            config: LocalShadowConfig::default(),
            soft_filter: false,
            source_radius: 0.4,
            records: Vec::new(),
            data: Vec::new(),
            faces: Vec::new(),
            prev_faces: Vec::new(),
            ranked: Vec::new(),
            owners: Vec::new(),
            next_owners: Vec::new(),
            buddy: Buddy::default(),
            plan: Vec::new(),
            dirty: Vec::new(),
            atlas_valid: false,
            paint: ShadowPaint::default(),
            drew_unready: false,
            statics_hash: 0,
            frames: 0,
            acc_rendered: 0,
            acc_full: 0,
            miss_reasons: [0; 5],
            movers: Vec::new(),
            visible_movers: Vec::new(),
            visible_statics: Vec::new(),
            static_rows: ShadowRows::default(),
            texture: None,
            metadata: Vec::new(),
            depth: None,
            allocation_size: (0, 0),
            pass: None,
            list: None,
            rigid: None,
            inside: None,
            skinned: None,
            masked: None,
            masked_skinned: None,
            clear: None,
            clear_quad: None,
            stats: LocalShadowStats::default(),
            gpu_ms: 0.0,
        }
    }
}

/// Floats per face in the metadata: rx, ry, rz, the atlas uv rect, and the
/// depth window (stored = projected * x + y).
const FACE_FLOATS: usize = 20;

impl LocalShadows {
    /// A replaced device has the atlas allocation but none of its depths.
    pub(crate) fn invalidate(&mut self) {
        self.atlas_valid = false;
    }

    pub(crate) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        if let Some(pass) = &self.pass { pass.set_own_time(cx, time); }
    }

    pub(crate) fn parent_to(&self,cx:&mut Cx,parent:DrawPassId){if let Some(pass)=&self.pass{pass.set_pass_parent(cx,parent);}}
    pub(crate) fn pass_id(&self) -> Option<DrawPassId> {
        self.pass.as_ref().map(DrawPass::draw_pass_id)
    }
    pub(crate) fn has_faces(&self) -> bool {
        !self.faces.is_empty()
    }
    pub fn config(&self) -> LocalShadowConfig {
        self.config
    }
    pub fn set_config(&mut self, config: LocalShadowConfig) {
        let config = config.clamped();
        if self.config != config {
            self.texture = None;
            self.depth = None;
            self.atlas_valid = false;
            self.config = config;
        }
    }
    pub fn size(&self) -> (usize, usize) {
        (ROOT_COLS * self.config.resolution, ROOT_ROWS * self.config.resolution)
    }
    /// Importance -> tile edge: brightness times apparent size from the
    /// eye (radius over distance), a full-size tile for a light whose reach
    /// contains the eye, an eighth for a distant one. Points are capped at half size
    /// (six faces).
    ///
    /// Hysteresis: a light keeps last frame's tile until its ideal size is
    /// three quarters of an octave away, so walking past a lamp does not
    /// flip its tile (and re-render and re-pack the atlas) on every
    /// boundary crossing.
    fn desired_tile(&self, l: &LmLight, eye: Vec3f, count: usize, prev: Option<usize>) -> usize {
        let max = self.config.resolution;
        let d = (l.pos - eye).length();
        let peak = l.color.x.max(l.color.y).max(l.color.z).min(1.0).max(0.25);
        let cover = (l.radius / d.max(0.001) * peak).min(1.0);
        let min = max >> MIN_TIER_SHIFT;
        // Nearest power of two (in log space), not the next one up.
        let ideal = (cover * max as f32).max(1.0);
        let mut t = (ideal.log2().round().exp2() as usize).clamp(min, max);
        if let Some(prev) = prev.filter(|p| (min..=max).contains(p)) {
            if (ideal.log2() - (prev as f32).log2()).abs() < 0.75 {
                t = prev;
            }
        }
        if count == 6 {
            t = t.min(max / 2).max(min);
        }
        t
    }
    pub(crate) fn metadata(&self) -> &[f32] {
        &self.metadata
    }
    /// Whether any face of the lamp had a static miss or a mover-only miss, respectively, and its
    /// camera rows in cube-face order. Both kinds can occur on one lamp. A face whose content is
    /// unchanged and only moved to another tile is neither: relight reads the current UV tile and
    /// depth window from the packed metadata.
    pub(crate) fn gi_faces(&self, light: usize) -> (bool, bool, impl Iterator<Item = &[f32; 12]>) {
        let record = self.records[light];
        let end = record.first + record.count.max(0) as usize;
        let reasons = || self.faces[record.first..end].iter().filter_map(|face| face.dirty_reason);
        let static_dirty = reasons().any(|r| matches!(r, DirtyReason::NewFace | DirtyReason::Statics | DirtyReason::Camera));
        let mover_dirty = reasons().any(|r| r == DirtyReason::Movers);
        let faces = self.data[record.first * FACE_FLOATS..end * FACE_FLOATS].chunks_exact(FACE_FLOATS);
        (static_dirty, mover_dirty, faces.map(|row| row.first_chunk::<12>().expect("three shadow camera rows")))
    }
    pub(crate) fn pack_metadata(&mut self) {
        self.metadata.clear();
        self.metadata.reserve(self.records.len() * 4 + self.data.len());
        for r in &self.records {
            let texel_world_per_depth = if r.count > 0 {
                let row = self.faces[r.first].rx;
                2.0 / ((r.tile - 2) as f32 * (row.x * row.x + row.y * row.y + row.z * row.z).sqrt())
            } else {
                0.0
            };
            self.metadata.extend_from_slice(&[
                r.count as f32,
                r.near,
                (self.records.len() + r.first * (FACE_FLOATS / 4)) as f32,
                texel_world_per_depth,
            ]);
        }
        // Each face already carries the full depth window in its fifth texel.
        self.metadata.extend_from_slice(&self.data);
    }
    /// Whether an atlas of this backend's kind exists to be sampled.
    pub(crate) fn has_map(&self) -> bool {
        if hardware_shadow_maps() { self.depth.is_some() } else { self.texture.is_some() }
    }
    /// For a history-keeping reader of lamp `light`'s shadow: None when it
    /// casts none; else how much of its last frame still holds (1 unchanged,
    /// less while movers redraw it, 0 when its faces were made anew).
    pub(crate) fn lamp_history(&self, light: usize) -> Option<f32> {
        if !self.has_map() || self.records.get(light).map_or(true, |r| r.count <= 0) {
            return None;
        }
        let (anew, moved, _) = self.gi_faces(light);
        Some(if anew { 0.0 } else if moved { 0.65 } else { 1.0 })
    }
    /// Whether `bind` switches the lamps' shadows on (`local_shadow_on`).
    pub fn active(&self) -> bool {
        self.records.iter().any(|r| r.count != 0)
    }

    pub fn bind(&self, cx: &Cx, vars: &mut DrawVars, fallback: &Texture, shadow_texel: usize) {
        vars.set_uniform(cx,live_id!(local_shadow_soft),&[if self.soft_filter{1.0}else{0.0}]);
        vars.set_uniform(cx,live_id!(local_shadow_source_radius),&[self.source_radius]);
        let requested = self.records.iter().any(|r| r.count != 0);
        let (width, height) = self.size();
        vars.set_uniform(
            cx,
            live_id!(local_shadow_tex),
            &[
                shadow_texel as f32,
                0.0,
                1.0 / width as f32,
                1.0 / height as f32,
            ],
        );
        vars.set_uniform(
            cx,
            live_id!(local_shadow_on),
            &[if requested { 1.0 } else { 0.0 }],
        );
        if let Some(id) = vars.draw_shader_id {
            if let Some(slot) = cx.draw_shaders[id.index]
                .mapping
                .textures
                .iter()
                .position(|t| t.id == live_id!(local_shadow_map))
            {
                let map = if hardware_shadow_maps() { &self.depth } else { &self.texture };
                vars.set_texture(slot, map.as_ref().unwrap_or(fallback));
            }
        }
    }
    /// Rank, size and place this frame's faces; mark the ones whose cached
    /// content is stale (`dirty`). `statics_hash` identifies the static
    /// caster set; `mover_boxes` are this frame's mover bounds.
    pub(crate) fn prepare(&mut self, lights: &[LmLight], active: &[bool], eye: Vec3f) {
        self.stats = LocalShadowStats::default();
        self.records.clear();
        self.records.resize(lights.len(), ShadowRecord::default());
        std::mem::swap(&mut self.faces, &mut self.prev_faces);
        self.faces.clear();
        self.data.clear();
        self.ranked.clear();
        for (i, l) in lights.iter().enumerate() {
            if !l.shadows {
                continue;
            }
            self.records[i].count = -1;
            if !active.get(i).copied().unwrap_or(false) {
                continue;
            }
            let peak = l.color.x.max(l.color.y).max(l.color.z);
            if peak <= 1.0e-3 {
                // Dimmed to nothing (daylight): no light, so no shadow to cast.
                self.records[i].count = 0;
                continue;
            }
            let delta = l.pos - eye;
            let mut score = peak * l.radius * l.radius / (delta.dot(delta) + l.radius * l.radius);
            if self.owners.binary_search(&light_key(l)).is_ok() {
                score *= OWNER_BONUS;
            }
            self.ranked.push((score, i));
        }
        self.next_owners.clear();
        self.ranked
            .sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        // Size the tiles: each light's importance asks for a tile; if the
        // asks overflow the atlas, the LOWEST-ranked lights are halved first
        // (down to the smallest tier), and only when every remaining light
        // already sits at the smallest tier is the lowest-ranked dropped
        // (unshadowed). Rank order, so a boundary light never out-sizes a
        // brighter one.
        let res = self.config.resolution;
        let min_tile = res >> MIN_TIER_SHIFT;
        self.plan.clear();
        let mut face_budget = self.config.max_faces;
        for (rank, &(_, i)) in self.ranked.iter().enumerate() {
            let l = &lights[i];
            let count = if l.cone.is_some_and(|(_, outer)| outer < 89.0) { 1 } else { 6 };
            if count > face_budget {
                self.records[i].count = 0;
                self.stats.omitted_lights += 1;
                continue;
            }
            face_budget -= count;
            let key = light_key(l);
            // Only a visible allocation supplies visible tile-size hysteresis.
            let prev = self.prev_faces.iter().find(|f| !f.static_only && f.key == key).map(|f| f.rect.2);
            let want = self.desired_tile(l, eye, count, prev);
            self.plan.push(TilePlan { light: i, rank, count, want, tile: want });
        }
        let capacity = ROOT_COLS * ROOT_ROWS * res * res;
        let mut area: usize = self.plan.iter().map(|p| p.count * p.tile * p.tile).sum();
        while area > capacity {
            if let Some(p) = self.plan.iter_mut().rev().find(|p| p.tile > min_tile) {
                area -= p.count * (p.tile * p.tile - p.tile * p.tile / 4);
                p.tile /= 2;
            } else {
                let p = self.plan.pop().unwrap();
                area -= p.count * p.tile * p.tile;
                self.records[p.light].count = 0;
                self.stats.omitted_lights += 1;
            }
        }
        // Largest tiles first: power-of-two squares whose total area fits
        // always pack into the buddy blocks in that order.
        self.plan.sort_by(|a, b| b.tile.cmp(&a.tile).then(a.rank.cmp(&b.rank)));
        self.buddy.reset(res);
        let mut slots = [(0usize, 0usize); 6];
        for pi in 0..self.plan.len() {
            let TilePlan { light: i, count, want, tile, .. } = self.plan[pi];
            let l = &lights[i];
            let mut got = 0;
            while got < count {
                match self.buddy.alloc(tile) {
                    Some(at) => {
                        slots[got] = at;
                        got += 1;
                    }
                    None => break,
                }
            }
            if got < count {
                // Cannot happen for a plan that fits; stay unshadowed if it does.
                for at in &slots[..got] {
                    self.buddy.release(tile, *at);
                }
                self.records[i].count = 0;
                self.stats.omitted_lights += 1;
                continue;
            }
            if tile < want {
                self.stats.downsized_lights += 1;
            }
            let key = light_key(l);
            self.next_owners.push(key);
            self.append_faces(i, l, key, tile, &slots[..count], false);
            self.stats.lights += 1;
        }
        self.stats.faces = self.faces.len();
        if self.stats.faces < self.config.max_faces {
            self.ranked.clear();
            for (i, l) in lights.iter().enumerate() {
                // Only inactive shadow requests still have count -1.
                if self.records[i].count != -1 { continue; }
                let peak = l.color.x.max(l.color.y).max(l.color.z);
                if peak <= 1.0e-3 { continue; }
                let delta = l.pos - eye;
                let score = peak * l.radius * l.radius / (delta.dot(delta) + l.radius * l.radius);
                self.ranked.push((score, i));
            }
            self.ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            for rank in 0..self.ranked.len() {
                let remaining = self.config.max_faces - self.faces.len();
                if remaining == 0 { break; }
                let i = self.ranked[rank].1;
                let l = &lights[i];
                let count = if l.cone.is_some_and(|(_, outer)| outer < 89.0) { 1 } else { 6 };
                if count > remaining { continue; }
                let key = light_key(l);
                let previous = self.prev_faces.iter().find(|f| f.key == key).map(|f| f.rect.2);
                let tile = if let Some(tile) = previous.filter(|t| {
                    (min_tile..=res).contains(t) && self.buddy.fits(*t, count)
                }) {
                    tile
                } else if self.buddy.fits(min_tile, count) {
                    min_tile
                } else {
                    continue;
                };
                for at in &mut slots[..count] {
                    *at = self.buddy.alloc(tile).expect("space reserved for the whole light");
                }
                self.append_faces(i, l, key, tile, &slots[..count], true);
                self.stats.offscreen_lights += 1;
            }
        }
        self.next_owners.sort_unstable();
        std::mem::swap(&mut self.owners, &mut self.next_owners);
        if (self.stats.omitted_lights > 0 || self.stats.downsized_lights > 0) && first_report(live_id!(local_shadow_light_budget).0) {
            log!("local shadow atlas budget: {} lights use smaller tiles, {} lights draw unshadowed; the strongest contributions for this view retain shadows", self.stats.downsized_lights, self.stats.omitted_lights);
        }
    }

    /// Record one fully allocated light and its face metadata in sampling order.
    fn append_faces(&mut self, i: usize, l: &LmLight, key: u64, tile: usize,
        slots: &[(usize, usize)], static_only: bool,
    ) {
        let (width, height) = self.size();
        let count = slots.len();
        let near = (l.radius * 0.001).clamp(0.001, 0.03);
        self.records[i] = ShadowRecord {
            first: self.faces.len(),
            count: count as i32,
            near,
            far: l.radius,
            tile,
        };
        let focal = if count == 1 {
            1.0 / l.cone.unwrap().1.to_radians().tan()
        } else {
            // A cube face slightly wider than 90 degrees: CUBE_GUARD
            // texels of real depth beyond every edge.
            1.0 - 2.0 * CUBE_GUARD / (tile - 2) as f32
        };
        for (f, &(x, y)) in slots.iter().enumerate() {
            let dir = if count == 1 {
                l.dir
            } else {
                match f {
                    0 => vec3f(1.0, 0.0, 0.0),
                    1 => vec3f(-1.0, 0.0, 0.0),
                    2 => vec3f(0.0, 1.0, 0.0),
                    3 => vec3f(0.0, -1.0, 0.0),
                    4 => vec3f(0.0, 0.0, 1.0),
                    _ => vec3f(0.0, 0.0, -1.0),
                }
            };
            let (rx, ry, rz) = camera_rows(l.pos, dir, focal);
            let uv = vec4(
                (x + 1) as f32 / width as f32,
                (y + 1) as f32 / height as f32,
                (tile - 2) as f32 / width as f32,
                (tile - 2) as f32 / height as f32,
            );
            let clip = vec4(uv.z, uv.w, uv.x * 2.0 + uv.z - 1.0, 1.0 - uv.y * 2.0 - uv.w);
            self.faces.push(Face {
                light: i,
                static_only,
                dirty_reason: None,
                index: f,
                key,
                origin: l.pos,
                radius: l.radius,
                rx,
                ry,
                rz,
                tile: clip,
                rect: (x, y, tile),
                had_live: false,
                movers_hash: 0,
            });
            for row in [rx, ry, rz, uv] {
                self.data.extend_from_slice(&[row.x, row.y, row.z, row.w]);
            }
            let (scale, offset) = LOCAL_DEPTH_WINDOW;
            self.data.extend_from_slice(&[scale, offset, 0.0, 0.0]);
        }
    }

    /// A face keeps its cached content when the same light face sits in the
    /// same tile with the same camera rows, the static set and rigid movers
    /// are unchanged, and neither frame has a live mover inside the face.
    /// Misses redraw their own tiles. An invalid atlas needs a full clear.
    fn plan_cache(&mut self, statics_changed: bool) -> bool {
        self.dirty.clear();
        if self.visible_movers.len() < self.faces.len() {
            self.visible_movers.resize_with(self.faces.len(), Vec::new);
        }
        for f in 0..self.faces.len() {
            let face = self.faces[f];
            let record = self.records[face.light];
            // The movers inside this face: an order-independent identity of
            // the rigid ones, and whether any changes shape by itself. A
            // parked car or a terrain tile passed as a mover keeps the face
            // cached; one that moves (or leaves) re-renders it.
            let mut movers_hash = 0u64;
            let mut live = false;
            let visible = &mut self.visible_movers[f];
            visible.clear();
            // An off-screen face compares an empty mover set with its last
            // render, so leaving view clears previously drawn movers once.
            if !face.static_only {
                for (i, m) in self.movers.iter().enumerate() {
                    if casts_into(&face, &record, m.min, m.max) {
                        visible.push(i);
                        movers_hash = movers_hash.wrapping_add(m.id.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
                        live |= m.live;
                    }
                }
            }
            self.faces[f].movers_hash = movers_hash;
            self.faces[f].had_live = live;
            // Quantized keys can coincide. Prefer the same camera and, when
            // available, the exact cached rect as in the original cache lookup.
            let mut previous = None;
            for p in self.prev_faces.iter().filter(|p| p.key == face.key && p.index == face.index) {
                let same_camera = p.rx == face.rx && p.ry == face.ry && p.rz == face.rz && p.radius == face.radius;
                if previous.is_none() || same_camera {
                    previous = Some((p, same_camera));
                }
                if same_camera && p.rect == face.rect { break; }
            }
            let reason = match previous {
                None => Some(DirtyReason::NewFace),
                _ if !self.atlas_valid => Some(DirtyReason::NewFace),
                _ if statics_changed => Some(DirtyReason::Statics),
                Some((_, false)) => Some(DirtyReason::Camera),
                Some((p, true)) if live || p.had_live || p.movers_hash != movers_hash => Some(DirtyReason::Movers),
                Some((p, true)) if p.rect != face.rect => Some(DirtyReason::TileOnly),
                Some((_, true)) => None,
            };
            self.faces[f].dirty_reason = reason;
            if let Some(reason) = reason {
                self.miss_reasons[reason as usize] += 1;
                self.dirty.push(f);
            }
        }
        if self.dirty.is_empty() {
            return false;
        }
        let full = !self.atlas_valid;
        self.atlas_valid = true;
        full
    }

    /// Face keys describe what was recorded. If the recording missed its
    /// paint, even a face whose last mover just left still needs a clear.
    fn plan_recording(&mut self, cx: &Cx, statics_changed: bool) -> bool {
        if self.atlas_valid && self.pass_id().is_none_or(|pass| !self.paint.intact(cx, pass)) {
            self.atlas_valid = false;
        }
        let full = self.plan_cache(statics_changed);
        if !self.dirty.is_empty() {
            let repaint = ShadowPaint::next_repaint(cx);
            if full {
                self.paint = ShadowPaint::new(repaint, cx.frame_submission_serial());
            } else {
                self.paint.repaint = repaint;
            }
        }
        full
    }

    /// Plan the prepared faces for a frame with unchanged statics.
    #[cfg(test)]
    pub(crate) fn plan_cache_for_test(&mut self, movers: &[GpuLmMover]) {
        self.movers.clear();
        self.movers.extend(movers.iter().map(mover_box));
        self.plan_cache(false);
    }

    /// Make the lamp shadow draws (their depth shaders) before the first render with a
    /// shadowed lamp, which made them otherwise. False while the script VM is held elsewhere.
    pub(crate) fn prepare_draws(&mut self, cx: &mut Cx) -> bool {
        if self.rigid.is_none() {
            let Some((mut rigid, mut inside, mut skinned, mut clear, mut masked, mut masked_skinned)) = cx.try_with_vm(|vm| {
                (
                    DrawLmLampDepth::script_new_with_default(vm),
                    DrawLmLampDepthInside::script_new_with_default(vm),
                    DrawLocalShadowSkinned::script_new_with_default(vm),
                    DrawLmLampDepth::script_new_with_default(vm),
                    DrawLmLampDepthCutout::script_new_with_default(vm),
                    DrawLocalShadowSkinnedCutout::script_new_with_default(vm),
                )
            }) else {
                return false;
            };
            let (scale, offset) = LOCAL_DEPTH_WINDOW;
            clear.draw_vars.options.depth_test_greater = true;
            clear.face_rx = vec4(1.0, 0.0, 0.0, 0.0);
            clear.face_ry = vec4(0.0, 1.0, 0.0, 0.0);
            clear.face_rz = vec4(0.0, 0.0, 0.0, 1.0);
            clear.transform = Mat4f::identity();
            clear.lamp_range = vec4(0.0, 1.0, 1.0 - scale, offset);
            for vars in [
                &mut rigid.draw_vars, &mut inside.depth.draw_vars, &mut skinned.base.draw_vars,
                &mut clear.draw_vars, &mut masked.depth.draw_vars, &mut masked_skinned.base.base.draw_vars,
            ] {
                vars.ensure_compiled(cx);
            }
            self.clear = Some(clear);
            self.rigid = Some(rigid);
            self.inside = Some(inside);
            self.skinned = Some(skinned);
            self.masked = Some(masked);
            self.masked_skinned = Some(masked_skinned);
        }
        true
    }

    pub(crate) fn draws_ready(&self) -> bool {
        self.rigid.is_some()
    }

    /// Whether every depth draw's pipeline has answered (made, or failed for good).
    fn depth_draws_settled(&self, cx: &Cx) -> bool {
        let pass = self.pass_id();
        let settled = |vars: Option<&DrawVars>| {
            vars.and_then(|v| v.draw_shader_id).is_some_and(|id| {
                pass.is_some_and(|pass| cx.draw_shader_ready_in(id, pass)) || cx.draw_shader_failed(id)
            })
        };
        settled(self.rigid.as_ref().map(|d| &d.draw_vars))
            && settled(self.inside.as_ref().map(|d| &d.depth.draw_vars))
            && settled(self.skinned.as_ref().map(|d| &d.base.draw_vars))
            && settled(self.clear.as_ref().map(|d| &d.draw_vars))
            && settled(self.masked.as_ref().map(|d| &d.depth.draw_vars))
            && settled(self.masked_skinned.as_ref().map(|d| &d.base.base.draw_vars))
    }

    /// Whether this frame's shadowed lamps wait for a depth pipeline: until it answers their
    /// faces render without casters.
    pub(crate) fn draws_waiting(&self, cx: &Cx) -> bool {
        !self.faces.is_empty() && !self.depth_draws_settled(cx)
    }

    /// The atlas budget selects its resident faces. Every dirty resident face is recorded
    /// together, so only missing draws or depth pipelines need another recording.
    pub(crate) fn settled(&self) -> bool {
        !self.drew_unready
    }

    /// This frame's planned shadows are not drawn: no faces, and records
    /// that say unshadowed.
    fn omit_shadows(&mut self) {
        self.stats.omitted_lights += self.stats.lights;
        self.stats.lights = 0;
        self.stats.faces = 0;
        self.stats.offscreen_lights = 0;
        for record in &mut self.records {
            if record.count > 0 {
                record.count = -1;
            }
        }
        self.faces.clear();
    }

    #[cfg(test)]
    pub(crate) fn render(
        &mut self,
        cx: &mut CxDraw,
        lights: &[LmLight],
        active: &[bool],
        eye: Vec3f,
        statics: &[crate::gpu_lightmap::GpuBakeMesh],
        movers: &[GpuLmMover],
    ) {
        self.render_casters(cx, lights, active, eye, Casters::Slice(statics), movers);
    }

    pub(crate) fn render_casters(
        &mut self,
        cx: &mut CxDraw,
        lights: &[LmLight],
        active: &[bool],
        eye: Vec3f,
        statics: Casters<'_>,
        movers: &[GpuLmMover],
    ) {
        let start = Cx::monotonic_now();
        self.drew_unready = false;
        if let Some(pass) = &self.pass {
            for ms in pass.gpu_times_ms(cx.cx) {
                self.gpu_ms = crate::gpu_lightmap::ema_ms(self.gpu_ms, ms);
            }
        }
        self.prepare(lights, active, eye);
        self.stats.gpu_ms = self.gpu_ms;
        // Without float targets the legacy atlas, whose colour holds the
        // depth, cannot be rendered: the lamps light unshadowed.
        let float_targets = cx.cx.gpu_info().float_color_targets;
        if !float_targets && !hardware_shadow_maps() {
            self.omit_shadows();
        }
        if self.faces.is_empty() && (!hardware_shadow_maps() || self.depth.is_some()) {
            self.gpu_ms = 0.0;
            self.stats.gpu_ms = 0.0;
            self.pack_metadata();
            return;
        }
        // The draws (their depth shaders) wait for the first shadowed lamp: a world without one
        // only needs the one-texel depth binding below.
        if !self.faces.is_empty() && !self.prepare_draws(cx.cx) {
            // The lamps light unshadowed this frame (the VM is held): not a whole frame either.
            self.drew_unready = true;
            self.omit_shadows();
            self.pack_metadata();
            return;
        }
        // An initialized one-texel depth binding is still required when the
        // shader has no active shadow lights. Do not allocate a full atlas;
        // once a full atlas exists it is kept (no 1x1 <-> full hitch).
        let (width, height) = if self.faces.is_empty() && self.allocation_size.0 <= 1 { (1, 1) } else { self.size() };
        if self.texture.is_none() || self.allocation_size != (width, height) {
            self.allocation_size = (width, height);
            self.atlas_valid = false;
            // Hardware maps only need the colour attachment as scratch.
            self.texture = Some(Texture::new_with_format(
                cx.cx,
                if float_targets { TextureFormat::RenderRf32 {
                    size: TextureSize::Fixed { width, height },
                    initial: true,
                }} else { TextureFormat::RenderBGRAu8 {
                    size: TextureSize::Fixed { width, height },
                    initial: true,
                }},
            ));
            self.depth = Some(Texture::new_with_format(
                cx.cx,
                if hardware_shadow_maps() { TextureFormat::DepthD32Sampled {
                    size: TextureSize::Fixed { width, height },
                    initial: true,
                }} else { TextureFormat::DepthD32 {
                    size: TextureSize::Fixed { width, height },
                    initial: true,
                }},
            ));
        }
        // Cache inputs: the static set's identity and every mover's bounds.
        let statics_hash = statics.signature(cx.cx);
        let statics_changed = statics_hash != self.statics_hash;
        self.statics_hash = statics_hash;
        self.movers.clear();
        self.movers.extend(movers.iter().map(|m| {
            let mut held = mover_box(m);
            held.id ^= cx.cx.geometries[m.geometry].data_generation.rotate_left(31);
            if let Some(generation) = m.cutout.as_ref().and_then(|mask| mask.texture.uploaded_texel_generation(cx.cx)) {
                held.id = held.id.wrapping_add(generation.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            }
            held
        }));
        let full = self.plan_recording(cx.cx, statics_changed);
        self.stats.rendered_faces = self.dirty.len();
        self.frames += 1;
        self.acc_rendered += self.dirty.len();
        self.acc_full += full as usize;
        if self.frames % 120 == 0 && std::env::var_os("MAKEPAD_CLUSTER_STATS").is_some() {
            let mut tiles = [0usize; MIN_TIER_SHIFT as usize + 1];
            for f in &self.faces {
                tiles[(self.config.resolution / f.rect.2).trailing_zeros() as usize] += 1;
            }
            log!(
                "local shadow atlas: {} faces by tile {:?} (from {}px down), {} downsized; last 120 frames: {:.1} faces re-rendered/frame, {} full clears; misses: {} new face/atlas, {} statics, {} camera, {} tile only, {} movers",
                self.faces.len(), tiles, self.config.resolution, self.stats.downsized_lights,
                self.acc_rendered as f32 / 120.0, self.acc_full,
                self.miss_reasons[0], self.miss_reasons[1], self.miss_reasons[2], self.miss_reasons[3], self.miss_reasons[4]
            );
            self.miss_reasons = [0; 5];
            self.acc_rendered = 0;
            self.acc_full = 0;
        }
        if self.dirty.is_empty() {
            // Every face is cached: the atlas pass is not encoded at all and
            // the targets keep their content.
            self.gpu_ms = 0.0;
            self.stats.gpu_ms = 0.0;
            self.pack_metadata();
            self.stats.encode_us = ((Cx::monotonic_now() - start) * 1e6) as u64;
            return;
        }
        let pass = self.pass.get_or_insert_with(|| {
            let pass = crate::renderer::new_scene_pass(cx.cx, "local_shadows", self.scene_time);
            pass.set_gpu_timing_enabled(cx.cx, true);
            // Hardware maps sample the atlas DEPTH; the colour is then scratch.
            pass.set_color_scratch(cx.cx, hardware_shadow_maps());
            pass
        });
        let list = self.list.get_or_insert_with(|| DrawList::new(cx.cx));
        cx.make_child_pass(pass);
        cx.begin_pass(pass, Some(1.0));
        pass.set_size(cx.cx, dvec2(width as f64, height as f64));
        pass.clear_color_textures(cx.cx);
        let clear = vec4(1.0, 1.0, 1.0, 1.0);
        pass.set_color_texture(
            cx.cx,
            self.texture.as_ref().unwrap(),
            if full { DrawPassClearColor::ClearWith(clear) } else { DrawPassClearColor::InitWith(clear) },
        );
        pass.set_depth_texture(
            cx.cx,
            self.depth.as_ref().unwrap(),
            if full { DrawPassClearDepth::ClearWith(1.0) } else { DrawPassClearDepth::InitWith(1.0) },
        );
        list.begin_always(cx);
        let quad = self
            .clear_quad
            .get_or_insert_with(|| {
                let g = Geometry::new(cx.cx);
                let mut v = Vec::with_capacity(4 * crate::skin::SKIN_VERTEX_FLOATS);
                let e = CLEAR_QUAD_EXTENT;
                for (x, y) in [(-e, -e), (e, -e), (e, e), (-e, e)] {
                    v.extend_from_slice(&[x, y, 0.0]);
                    v.resize(v.len() + crate::skin::SKIN_VERTEX_FLOATS - 3, 0.0);
                }
                g.update(cx.cx, vec![0, 1, 2, 0, 2, 3], v);
                g
            })
            .geometry_id();
        let clear = self.clear.as_mut().unwrap();
        clear.draw_vars.geometry_id = Some(quad);
        let clear_scale = 1.0 / CLEAR_QUAD_EXTENT;
        let rigid = self.rigid.as_mut().unwrap();
        let inside = self.inside.as_mut().unwrap();
        let skinned = self.skinned.as_mut().unwrap();
        let masked = self.masked.as_mut().unwrap();
        let masked_skinned = &mut self.masked_skinned.as_mut().unwrap().base;
        // Where the backend applies a per-draw scissor, every draw into a
        // face is confined to the face's tile, so a caster that spans far
        // past the face (a wall beside the lamp) rasterizes only the tile,
        // and rigid casters take the discard-free pipeline. Elsewhere the
        // face clip in the shader does the confining.
        let scissored = cx.cx.gpu_backend().honors_scissor();
        let resident = scissored && matches!(&statics, Casters::Indexed(_)) && self.static_rows.ready(cx);
        let (scale, offset) = LOCAL_DEPTH_WINDOW;
        for &f in &self.dirty {
            let face = self.faces[f];
            let record = self.records[face.light];
            let far = lights[face.light].radius;
            // The face's texels: its tile minus the one-texel border.
            let (x, y, edge) = face.rect;
            let scissor = scissored.then(|| [x as u32 + 1, y as u32 + 1, edge.saturating_sub(2) as u32, edge.saturating_sub(2) as u32]);
            if !full {
                // Greater writes far depth wherever a previous caster wrote nearer depth.
                // The clear shares the rigid casters' shader program and readiness.
                // Map the inset quad to the whole interior, including its outermost texels.
                let tile = face.tile;
                clear.tile_a = vec4(tile.x * clear_scale, tile.y * clear_scale, tile.z, tile.w);
                clear.draw_vars.options.scissor = scissor;
                if clear.draw_vars.can_instance() {
                    cx.add_instance(&mut clear.draw_vars);
                }
            }
            rigid.draw_vars.options.scissor = scissor;
            inside.draw_vars.options.scissor = scissor;
            skinned.base.draw_vars.options.scissor = scissor;
            masked.depth.draw_vars.options.scissor = scissor;
            masked_skinned.base.draw_vars.options.scissor = scissor;
            masked.depth.face_rx = face.rx;
            masked.depth.face_ry = face.ry;
            masked.depth.face_rz = face.rz;
            masked.depth.tile_a = face.tile;
            masked.depth.lamp_range = vec4(record.near, far, 1.0 - scale, offset);
            masked.depth.set_morph(cx.cx, None);
            rigid.tile_a = face.tile;
            rigid.set_morph(cx.cx, None);
            rigid.face_rx = face.rx;
            rigid.face_ry = face.ry;
            rigid.face_rz = face.rz;
            rigid.lamp_range = vec4(record.near, far, 1.0 - scale, offset);
            inside.face_rx = face.rx;
            inside.face_ry = face.ry;
            inside.face_rz = face.rz;
            inside.tile_a = face.tile;
            inside.lamp_range = rigid.lamp_range;
            inside.set_morph(cx.cx, None);
            statics.select(&face, &record, &mut self.visible_statics);
            let meshes = statics.meshes();
            let mut rows = self.visible_statics.as_slice();
            if resident {
                self.static_rows.project(cx.cx, true, [face.rx, face.ry, face.rz, face.tile, rigid.lamp_range], scissor);
            }
            while let Some(&first) = rows.first() {
                let mut count = 1;
                while count < rows.len() && statics.same_group(first, rows[count]) { count += 1; }
                let (group, rest) = rows.split_at(count);
                rows = rest;
                let m = &meshes[first];
                if resident && group.iter().all(|&i| self.static_rows.contains(i))
                    && (m.cutout.is_none() || self.static_rows.accepts_mask(first)) {
                    if let Some(mask) = &m.cutout {
                        for &i in group { self.static_rows.push_mask(cx, m.geometry, i, mask, false); }
                    } else {
                        for &i in group { self.static_rows.push(cx, m.geometry, i); }
                    }
                    self.static_rows.flush(cx);
                    self.stats.caster_draws += 1;
                    continue;
                }
                let draw = if let Some(mask) = &m.cutout {
                    mask.bind(cx.cx, &mut masked.depth.draw_vars);
                    &mut masked.depth
                } else if scissored { &mut inside.depth } else { &mut *rigid };
                draw.draw_vars.geometry_id = Some(m.geometry);
                if !draw.draw_vars.can_instance() { continue; }
                if count == 1 {
                    draw.transform = m.transform;
                    cx.add_instance(&mut draw.draw_vars);
                    self.stats.caster_draws += 1;
                } else if let Some(mut batch) = cx.begin_many_instances(&mut draw.draw_vars) {
                    for &i in group {
                        draw.transform = meshes[i].transform;
                        batch.instances.extend_from_slice(draw.draw_vars.as_slice());
                    }
                    cx.end_many_instances(batch);
                    self.stats.caster_draws += 1;
                }
            }
            if face.static_only { continue; }
            let visible = &mut self.visible_movers[f];
            visible.sort_unstable_by_key(|&i| self.movers[i].group);
            for &i in visible.iter() {
                let m = &movers[i];
                if let Some(skin) = &m.skin {
                    let skinned = match &m.cutout {
                        Some(mask) => {
                            mask.bind(cx.cx, &mut masked_skinned.base.draw_vars);
                            &mut *masked_skinned
                        }
                        None => &mut *skinned,
                    };
                    skinned.base.set_morph(cx.cx,m.morph.as_ref());
                    skinned.base.sun_rx = face.rx;
                    skinned.base.sun_ry = face.ry;
                    skinned.base.sun_rz = face.rz;
                    skinned.base.tile_a = face.tile;
                    skinned.base.transform = m.transform;
                    skinned.lamp_range = rigid.lamp_range;
                    skinned.base.skin_a.x = skin.joint_base;
                    skinned.base.draw_vars.set_texture(0, &skin.joint_tex);
                    skinned.base.draw_vars.geometry_id = Some(m.geometry);
                    if skinned.base.draw_vars.can_instance() {
                        cx.add_instance(&mut skinned.base.draw_vars);
                        self.stats.caster_draws += 1;
                    }
                } else {
                    let draw = if let Some(mask) = &m.cutout {
                        mask.bind(cx.cx, &mut masked.depth.draw_vars);
                        &mut masked.depth
                    } else if scissored { &mut inside.depth } else { &mut *rigid };
                    draw.set_morph(cx.cx,m.morph.as_ref());
                    draw.transform = m.transform;
                    draw.draw_vars.geometry_id = Some(m.geometry);
                    if draw.draw_vars.can_instance() {
                        cx.add_instance(&mut draw.draw_vars);
                        self.stats.caster_draws += 1;
                    }
                }
            }
        }
        list.end(cx);
        cx.end_pass(pass);
        // A depth draw whose pipeline is still being made draws nothing, so the faces this pass
        // rendered hold no casters yet: they are not cached, and the next render draws the atlas
        // whole again (a lamp's first frames made its draws just now).
        if !self.depth_draws_settled(cx.cx) {
            self.drew_unready = true;
            self.atlas_valid = false;
        }
        self.pack_metadata();
        self.stats.encode_us = ((Cx::monotonic_now() - start) * 1e6) as u64;
    }
}

// The cluster texture ends with one shadow header per light, then five texels
// per face (three camera rows, the atlas UV rect and the depth window).
pub(crate) mod sampling {
    use makepad_draw::*;
    script_mod! {
        use mod.prelude.widgets_internal.*
        mod.draw.LocalShadowSampling = {
            local_shadow_map: texture_2d(float)
            local_shadow_on: uniform(0.0)
            local_shadow_soft: uniform(0.0)
            local_shadow_source_radius: uniform(0.4)
            local_shadow_tex: uniform(vec4(0.0,0.0,0.00048828125,0.0009765625))
            local_shadow_fetch: fn(at: float) -> vec4 {
                return self.cluster_fetch(self.local_shadow_tex.x + at)
            }
            // The face of a lamp's record that sees `dir`: 0 for a spot, the
            // dominant axis (+X,-X,+Y,-Y,+Z,-Z) for a cube.
            local_shadow_face: fn(count: float, dir: vec3) -> float {
                if count<=1.5 {return 0.0}
                let a=abs(dir)
                if a.x>=a.y && a.x>=a.z {
                    if dir.x<0.0 {return 1.0}
                    return 0.0
                }
                if a.y>=a.z {
                    if dir.y<0.0 {return 3.0}
                    return 2.0
                }
                if dir.z<0.0 {return 5.0}
                return 4.0
            }
            // One comparison at a point in air (volume fog): no surface to
            // offset from, no slope bias, no blocker search.
            local_shadow_point: fn(index: float, p: vec3, light_pos: vec3, radius: float) -> float {
                let record=self.local_shadow_fetch(index)
                if record.x<0.5 {return 1.0}
                let at=record.z+self.local_shadow_face(record.x,p-light_pos)*5.0
                let h=vec4(p.x,p.y,p.z,1.0)
                let z=dot(self.local_shadow_fetch(at+2.0),h)
                if z<=record.y || radius<=record.y {return 1.0}
                let q=vec2(dot(self.local_shadow_fetch(at),h)/z,dot(self.local_shadow_fetch(at+1.0),h)/z)
                if abs(q.x)>1.0 || abs(q.y)>1.0 {return 0.0}
                let tile=self.local_shadow_fetch(at+3.0)
                let texel=self.local_shadow_tex.zw
                let uv=clamp(tile.xy+vec2(q.x*0.5+0.5,0.5-q.y*0.5)*tile.zw,tile.xy+texel*0.5,tile.xy+tile.zw-texel*0.5)
                return self.local_shadow_point_compare(uv,at,z,record.y,radius)
            }
            local_shadow_point_compare: fn(uv: vec2, at: float, z: float, near: float, radius: float) -> float {
                return step((z-near)/(radius-near),self.local_shadow_map.sample_nearest(uv).x)
            }
            local_shadow_compare: fn(uv:vec2,lo:vec2,hi:vec2,depth:float)->float {
                // Bilinear PCF at an arbitrary sub-texel position. Filtering
                // the comparisons keeps wide kernels continuous as lights
                // move; filtering depth itself would invent blockers.
                let texel=self.local_shadow_tex.zw
                let t=uv/texel-vec2(0.5,0.5)
                let f=fract(t)
                let base=(floor(t)+vec2(0.5,0.5))*texel
                let a=self.local_shadow_map.sample_nearest(clamp(base,lo,hi)).x
                let b=self.local_shadow_map.sample_nearest(clamp(base+vec2(texel.x,0.0),lo,hi)).x
                let c=self.local_shadow_map.sample_nearest(clamp(base+vec2(0.0,texel.y),lo,hi)).x
                let d=self.local_shadow_map.sample_nearest(clamp(base+texel,lo,hi)).x
                return mix(mix(step(depth,a),step(depth,b),f.x),mix(step(depth,c),step(depth,d),f.x),f.y)
            }
            local_shadow_blocker: fn(uv:vec2,lo:vec2,hi:vec2,z:float,near:float,range:float,bias:float)->vec2 {
                let texel=self.local_shadow_tex.zw
                let t=uv/texel-vec2(0.5,0.5)
                let f=fract(t)
                let base=(floor(t)+vec2(0.5,0.5))*texel
                var result=vec2(0.0,0.0)
                var y=0.0
                while y<2.0 {
                    let wy=mix(1.0-f.y,f.y,y)
                    var x=0.0
                    while x<2.0 {
                        let wx=mix(1.0-f.x,f.x,x)
                        let sample=self.local_shadow_map.sample_nearest(clamp(base+vec2(x,y)*texel,lo,hi)).x
                        let distance=near+sample*range
                        // Interpolate classified blockers, never raw depth
                        // across a silhouette. Nearest blocker estimates
                        // made penumbra width jump in visible horizontal bands.
                        let weight=wx*wy*smoothstep(bias,bias*1.5,z-distance)
                        result=result+vec2(distance*weight,weight)
                        x=x+1.0
                    }
                    y=y+1.0
                }
                return result
            }
            local_shadow_visibility: fn(index: float, wp: vec3, normal: vec3, light_pos: vec3, radius: float) -> float {
                if self.local_shadow_on<0.5 {return 1.0}
                let record=self.local_shadow_fetch(index)
                if record.x<0.5 {return 1.0}
                let delta=wp-light_pos
                // Choose a cubemap face AFTER normal bias: the offset can
                // cross a face boundary, particularly on horizontal ground.
                let receiver=wp+normal*max(0.01,length(delta)*record.w*1.5)
                let shadow_delta=receiver-light_pos
                let face=self.local_shadow_face(record.x,shadow_delta)
                let at=record.z+face*5.0
                let p=vec4(receiver.x,receiver.y,receiver.z,1.0)
                let z=dot(self.local_shadow_fetch(at+2.0),p)
                if z<=record.y {return 1.0}
                let q=vec2(dot(self.local_shadow_fetch(at),p)/z,dot(self.local_shadow_fetch(at+1.0),p)/z)
                if abs(q.x)>1.0 || abs(q.y)>1.0 {return 0.0}
                let tile=self.local_shadow_fetch(at+3.0)
                let uv=tile.xy+vec2(q.x*0.5+0.5,0.5-q.y*0.5)*tile.zw
                let texel=self.local_shadow_tex.zw
                let lo=tile.xy+texel*0.5
                let hi=tile.xy+tile.zw-texel*0.5
                // Depth slack must scale with a shadow texel's world size
                // and the filter footprint, not just distance. The old
                // 0.002*z allowance left neighboring floor/wall samples
                // falsely occluding each other: a crawling sawtooth seam.
                // Keep the four-tap footprint smaller to avoid unnecessary
                // contact detachment on the low-cost path.
                let world_texel=max(z*record.w,0.00001)
                let slope=1.0+2.0*(1.0-clamp(dot(normal,delta*(-1.0)/max(length(delta),0.0001)),0.0,1.0))
                var spread=1.5
                if self.local_shadow_soft>0.5 && self.local_shadow_source_radius>0.0 {
                    // Five bilinear blocker queries (20 depth reads). Reject depth variation
                    // within the receiver's footprint, not just at its centre,
                    // so a lit floor/wall corner is not classified as a caster.
                    let search=clamp(self.local_shadow_source_radius/world_texel,2.0,8.0)
                    let search_bias=max(0.015,world_texel*(search+1.0))*slope
                    let range=max(radius-record.y,0.0001)
                    let dx=vec2(texel.x*search,0.0)
                    let dy=vec2(0.0,texel.y*search)
                    // The centre, then +x, -x, +y, -y: one call site in a
                    // loop (a D3D compile inlines every site).
                    var blockers=vec2(0.0,0.0)
                    var k=0.0
                    while k<4.5 {
                        var o=vec2(0.0,0.0)
                        if k>0.5 && k<1.5 {o=dx}
                        if k>1.5 && k<2.5 {o=vec2(0.0,0.0)-dx}
                        if k>2.5 && k<3.5 {o=dy}
                        if k>3.5 {o=vec2(0.0,0.0)-dy}
                        blockers=blockers+self.local_shadow_blocker(uv+o,lo,hi,z,record.y,range,search_bias)
                        k=k+1.0
                    }
                    if blockers.y>0.00001 {
                        let blocker=blockers.x/blockers.y
                        // Similar triangles: separated caster/receiver ->
                        // wider penumbra; contact -> compact filter. Clamp
                        // support and sample count, regardless of light size.
                        let penumbra=self.local_shadow_source_radius*max(z-blocker,0.0)/max(blocker,record.y)
                        spread=mix(1.5,clamp(penumbra/world_texel,1.5,4.0),smoothstep(0.0,0.5,blockers.y))
                    }
                }
                let filter_radius=mix(1.0,spread+0.5,step(0.5,self.local_shadow_soft))
                let bias=max(0.015,world_texel*filter_radius)*slope
                let depth=(z-record.y-bias)/max(radius-record.y,0.0001)
                if self.local_shadow_soft>0.5 {
                    // Dense compact-support filter: unlike a sparse disk it
                    // cannot reveal separate tap silhouettes/bands. Weights
                    // reach zero smoothly at the support boundary, including
                    // when the sample window advances by one texel.
                    // 4–64 filter reads + 20 blocker reads; baseline stays 4.
                    let t=uv/texel-vec2(0.5,0.5)
                    let f=fract(t)
                    let base=(floor(t)+vec2(0.5,0.5))*texel
                    var sum=0.0
                    var weight=0.0
                    var y=0.0
                    while y<8.0 {
                        let dy=(y-3.0-f.y)/spread
                        let wy=pow(max(1.0-dy*dy,0.0),2.0)
                        if wy>0.0 {
                            var x=0.0
                            while x<8.0 {
                                let dx=(x-3.0-f.x)/spread
                                let wx=pow(max(1.0-dx*dx,0.0),2.0)
                                let w=wx*wy
                                if w>0.0 {
                                    let sample=self.local_shadow_map.sample_nearest(clamp(base+vec2(x-3.0,y-3.0)*texel,lo,hi)).x
                                    sum=sum+step(depth,sample)*w
                                    weight=weight+w
                                }
                                x=x+1.0
                            }
                        }
                        y=y+1.0
                    }
                    return sum/max(weight,0.00001)
                }
                return self.local_shadow_compare(uv,lo,hi,depth)
            }
        }
    }
}

// Hardware PCF variant: same atlas/caster geometry, no per-pixel blocker search.
// The legacy module above remains available with MAKEPAD_LOCAL_SHADOWS=legacy.
pub(crate) mod hardware_sampling {
    use makepad_draw::*;
    script_mod! {
        use mod.prelude.widgets_internal.*
        mod.draw.LocalShadowSampling.local_shadow_map = texture_depth(float)
        mod.draw.LocalShadowSampling.local_shadow_point_compare = fn(uv: vec2, at: float, z: float, near: float, radius: float) -> float {
            let projected = radius * (z - near) / max(z * (radius - near), 0.000001)
            let window = self.local_shadow_fetch(at+4.0)
            return self.local_shadow_map.sample_compare(uv, projected * window.x + window.y)
        }
        mod.draw.LocalShadowSampling.local_shadow_pcf = fn(uv: vec2, lo: vec2, hi: vec2, depth: float) -> float {
            // A separable 1:2:1 kernel, regrouped into two bilinear samples
            // per axis. Hardware compares before interpolation.
            let texel = self.local_shadow_tex.zw
            let grid = uv / texel + vec2(0.5, 0.5)
            let phase = fract(grid)
            let origin = (floor(grid) - vec2(0.5, 0.5)) * texel
            let left = vec2(3.0, 3.0) - 2.0 * phase
            let right = vec2(1.0, 1.0) + 2.0 * phase
            let a = (vec2(2.0, 2.0) - phase) / left - vec2(1.0, 1.0)
            let b = phase / right + vec2(1.0, 1.0)
            let p00 = clamp(origin + vec2(a.x, a.y) * texel, lo, hi)
            let p10 = clamp(origin + vec2(b.x, a.y) * texel, lo, hi)
            let p01 = clamp(origin + vec2(a.x, b.y) * texel, lo, hi)
            let p11 = clamp(origin + vec2(b.x, b.y) * texel, lo, hi)
            return (
                self.local_shadow_map.sample_compare(p00, depth) * left.x * left.y
                + self.local_shadow_map.sample_compare(p10, depth) * right.x * left.y
                + self.local_shadow_map.sample_compare(p01, depth) * left.x * right.y
                + self.local_shadow_map.sample_compare(p11, depth) * right.x * right.y
            ) / 16.0
        }
        mod.draw.LocalShadowSampling.local_shadow_visibility = fn(index: float, wp: vec3, normal: vec3, light_pos: vec3, radius: float) -> float {
                if self.local_shadow_on<0.5 {return 1.0}
                let record=self.local_shadow_fetch(index)
                if record.x<0.5 {return 1.0}
                let delta=wp-light_pos
                // Choose a cubemap face AFTER normal bias: the offset can
                // cross a face boundary, particularly on horizontal ground.
                let receiver=wp+normal*max(0.01,length(delta)*record.w*1.5)
                let shadow_delta=receiver-light_pos
                let face=self.local_shadow_face(record.x,shadow_delta)
                let at=record.z+face*5.0
                let p=vec4(receiver.x,receiver.y,receiver.z,1.0)
                let z=dot(self.local_shadow_fetch(at+2.0),p)
                if z<=record.y {return 1.0}
                let q=vec2(dot(self.local_shadow_fetch(at),p)/z,dot(self.local_shadow_fetch(at+1.0),p)/z)
                if abs(q.x)>1.0 || abs(q.y)>1.0 {return 0.0}
                let tile=self.local_shadow_fetch(at+3.0)
                let uv=tile.xy+vec2(q.x*0.5+0.5,0.5-q.y*0.5)*tile.zw
                let texel=self.local_shadow_tex.zw
                let lo=tile.xy+texel*0.5
                let hi=tile.xy+tile.zw-texel*0.5
                // Depth slack must scale with a shadow texel's world size
                // and the filter footprint, not just distance. The old
                // 0.002*z allowance left neighboring floor/wall samples
                // falsely occluding each other: a crawling sawtooth seam.
                // Keep the four-tap footprint smaller to avoid unnecessary
                // contact detachment on the low-cost path.
                let world_texel=max(z*record.w,0.00001)

                let slope = 1.0 + 2.0 * (1.0 - clamp(dot(normal, delta * (-1.0) / max(length(delta), 0.0001)), 0.0, 1.0))
                let biased_z = max(z - max(0.015, world_texel * 2.0) * slope, record.y)
                // The fifth face texel maps projected depth into the atlas
                // for the hardware depth comparison.
                let projected = radius * (biased_z - record.y) / max(biased_z * (radius - record.y), 0.000001)
                let window = self.local_shadow_fetch(at+4.0)
                let depth = projected * window.x + window.y
                return self.local_shadow_pcf(uv, lo, hi, depth)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLocalShadowSkinned {
    #[deref]
    pub base: DrawLmSunDepthSkinned,
    #[live]
    pub lamp_range: Vec4f,
}

script_mod! {
    use mod.prelude.widgets_internal.*
    mod.draw.DrawLocalShadowSkinned = mod.std.set_type_default() do #(DrawLocalShadowSkinned::script_shader(vm)) {
        ..mod.draw.DrawLmSunDepthSkinned
        v_local_view: varying(vec3f)
        vertex: fn() {
            self.vertex_pos=self.local_clip()
        }
        local_clip: fn() -> vec4f {
            let pos=self.skinned_pos()
            let wp=self.transform*vec4(pos.x,pos.y,pos.z,1.0)
            let vx=dot(self.sun_rx,wp)
            let vy=dot(self.sun_ry,wp)
            let vz=dot(self.sun_rz,wp)
            self.v_local_view=vec3(vx,vy,vz)
            // DrawLmLampDepth uses the same full depth window.
            return vec4(vx*self.tile_a.x+vz*self.tile_a.z,vy*self.tile_a.y+vz*self.tile_a.w,
                (vz-self.lamp_range.x)*self.lamp_range.y/max(self.lamp_range.y-self.lamp_range.x,0.0001)*(1.0-self.lamp_range.z)+self.lamp_range.w*vz,vz)
        }
        pixel: fn() {
            let vz=max(self.v_local_view.z,0.0001)
            if abs(self.v_local_view.x/vz)>0.999 || abs(self.v_local_view.y/vz)>0.999 {discard()}
            return vec4((self.v_local_view.z-self.lamp_range.x)/max(self.lamp_range.y-self.lamp_range.x,0.0001),0.0,0.0,1.0)
        }
        fragment: fn() {self.fb0=self.pixel()}
    }
    mod.draw.DrawLocalShadowSkinnedCutout = mod.std.set_type_default() do #(DrawLocalShadowSkinnedCutout::script_shader(vm)) {
        ..mod.draw.DrawLocalShadowSkinned,
        ..mod.draw.ShadowCoverage,
        vertex: fn() {
            self.v_mask=vec3(unpack2f16(self.geom.uv),unpack4u8(self.geom.color).w)
            self.vertex_pos=self.local_clip()
        }
        pixel: fn() {
            self.mask_cut()
            let vz=max(self.v_local_view.z,0.0001)
            if abs(self.v_local_view.x/vz)>0.999 || abs(self.v_local_view.y/vz)>0.999 {discard()}
            return vec4((self.v_local_view.z-self.lamp_range.x)/max(self.lamp_range.y-self.lamp_range.x,0.0001),0.0,0.0,1.0)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLocalShadowSkinnedCutout {
    #[deref]
    pub base: DrawLocalShadowSkinned,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_casters_match_a_full_scan_and_group_by_geometry_and_coverage() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let geometry = [Geometry::new(&mut cx), Geometry::new(&mut cx)];
        let texture = Texture::new_with_format(&mut cx, TextureFormat::VecBGRAu8_32 {
            width: 1, height: 1, data: Some(vec![0xffff_ffff]), updated: TextureUpdated::Full,
        });
        let mut index = StaticCasters::default();
        for i in 0..513 {
            let center = if i < 12 { vec3f(0.0, 0.0, -4.0) } else {
                vec3f((i * 13 % 87) as f32 - 40.0, (i * 17 % 31) as f32 - 13.0, (i * 29 % 101) as f32 - 51.0)
            };
            let cutout = (i % 3 != 0).then(|| ShadowMask {
                texture: texture.clone(), cutoff: if i % 3 == 1 { 0.5 } else { 0.75 },
                factor: 1.0, tex_alpha: 1.0, vertex_alpha: 1.0,
            });
            let half = Vec3f::all(0.25 + (i % 5) as f32);
            index.meshes.push(crate::gpu_lightmap::GpuBakeMesh {
                geometry: geometry[i % 2].geometry_id(), transform: Mat4f::identity(),
                min: center - half, max: center + half, cutout,
                msdf: None, material: None, band: Default::default(),
            });
        }
        index.index(StaticKey { models: 1, world: false, terrain: None, voxels: None });
        let casters = Casters::Indexed(&index);
        assert!(casters.same_group(1, 7));
        assert!(!casters.same_group(1, 5), "different cutoffs");
        assert!(!casters.same_group(1, 4), "different geometry");
        assert!(!casters.same_group(1, 3), "solid versus masked");
        let pending = casters.signature(&cx);
        let TextureFormat::VecBGRAu8_32 { updated, .. } = texture.get_format(&mut cx) else { unreachable!() };
        *updated = TextureUpdated::Empty;
        assert_ne!(pending, casters.signature(&cx), "a late mask upload invalidates cached faces");

        let mut shadows = LocalShadows::default();
        let lights = [spot(Vec3f::default()), LmLight { cone: None, ..spot(vec3f(9.0, 2.0, -8.0)) }];
        shadows.prepare(&lights, &[true, true], Vec3f::default());
        let (mut indexed, mut linear) = (Vec::new(), Vec::new());
        for face in &shadows.faces {
            let record = &shadows.records[face.light];
            casters.select(face, record, &mut indexed);
            Casters::Slice(&index.meshes).select(face, record, &mut linear);
            if face.light == 0 {
                let runs = indexed.windows(2).filter(|pair| !casters.same_group(pair[0], pair[1])).count() + 1;
                assert_eq!(runs, 6, "two geometries by three coverage modes");
            }
            indexed.sort_unstable();
            assert_eq!(indexed, linear, "every visible layer reaches its lamp face exactly once");
        }
    }

    #[test]
    fn lamp_range_and_subtexel_culling_preserve_a_sample_crossing() {
        let mut shadows = LocalShadows::default();
        shadows.prepare(&[spot(Vec3f::default())], &[true], Vec3f::default());
        let face = &shadows.faces[0];
        let record = &shadows.records[0];
        let visible = |center: Vec3f, half: Vec3f| casts_into(face, record, center - half, center + half);
        assert!(!visible(vec3f(12.0, 0.0, -29.8), Vec3f::all(0.1)), "inside the square, outside the lamp");
        let texel = 20.0 / (face.rx.x * (record.tile - 2) as f32);
        let rail = vec3f(texel * 0.1, 1.0, texel * 0.1);
        assert!(!visible(vec3f(0.0, 0.0, -10.0), rail), "entirely between sample centres");
        for x in [-0.5, 0.5, 400.5] {
            assert!(visible(vec3f(x * texel, 0.0, -10.0), rail), "thin but covers texels at {x}");
        }
        assert!(visible(Vec3f::default(), Vec3f::all(1.0)), "spans the near plane");
    }

    #[test]
    fn a_skipped_retirement_repaints_even_when_the_face_keys_match() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut s = LocalShadows::default();
        s.pass = Some(DrawPass::new(&mut cx));
        let pass = s.pass_id().unwrap();
        let lights = [spot(Vec3f::default()), spot(vec3f(50.0, 0.0, 0.0))];
        let prepare = |s: &mut LocalShadows| s.prepare(&lights, &[true, true], Vec3f::default());
        prepare(&mut s);
        s.movers.push(MoverBox {
            min: vec3f(-0.5, -0.5, -5.5), max: vec3f(0.5, 0.5, -4.5),
            id: 1, group: 1, live: false,
        });
        assert!(s.plan_cache(false));
        cx.passes[pass].painted_serial = cx.repaint_id();
        s.movers.clear();
        prepare(&mut s);
        assert!(!s.plan_recording(&cx, false));
        assert_eq!(s.dirty, [s.records[0].first], "the mover left just one spot");
        // A second Draw replaces the first before its clear reaches the atlas.
        prepare(&mut s);
        assert!(s.plan_recording(&cx, false));
        assert_eq!(s.dirty.len(), 2);
        cx.passes[pass].painted_serial = cx.repaint_id() + 1;
        prepare(&mut s);
        assert!(!s.plan_recording(&cx, false));
        assert!(s.dirty.is_empty(), "the replacement landed and can now be reused");
    }

    /// The v2 atlas: a 4:2 target of the configured maximum tile, faces in
    /// power-of-two tiles that stay inside the atlas and never overlap, and
    /// the per-face metadata stride the shader reads (FACE_FLOATS).
    #[test]
    fn atlas_tiles_are_disjoint_and_inside_the_target() {
        let mut shadows = LocalShadows::default();
        shadows.set_config(LocalShadowConfig { max_faces: 64, resolution: 1024 });
        assert_eq!(shadows.size(), (4096, 2048));
        // A mix of near spots and a few points, eye at the origin.
        let mut lights = Vec::new();
        for i in 0..24 {
            lights.push(spot(vec3f(i as f32 * 7.0, 3.0, 0.0)));
        }
        for i in 0..4 {
            lights.push(LmLight { cone: None, ..spot(vec3f(0.0, 3.0, 10.0 + i as f32 * 20.0)) });
        }
        let active = vec![true; lights.len()];
        shadows.prepare(&lights, &active, Vec3f::default());
        assert!(shadows.stats.faces > 24);
        assert_eq!(shadows.data.len(), shadows.faces.len() * FACE_FLOATS);
        for (i, a) in shadows.faces.iter().enumerate() {
            let (x, y, t) = a.rect;
            assert!(t.is_power_of_two() && t >= 128 && t <= 1024);
            assert!(x + t <= 4096 && y + t <= 2048);
            for b in &shadows.faces[i + 1..] {
                let (bx, by, bt) = b.rect;
                assert!(x + t <= bx || bx + bt <= x || y + t <= by || by + bt <= y, "tiles overlap");
            }
        }
        for row in shadows.data.chunks_exact(FACE_FLOATS) {
            assert!(row[12] >= 0.0 && row[13] >= 0.0);
            assert!(row[12] + row[14] <= 1.0 && row[13] + row[15] <= 1.0);
        }
    }

    /// Importance sizes the tile: a near light gets the full tile, a far
    /// one an eighth; a full atlas downsizes lower-ranked lights before any
    /// light goes unshadowed.
    #[test]
    fn tiles_follow_importance_and_downsize_before_omitting() {
        let mut shadows = LocalShadows::default();
        shadows.set_config(LocalShadowConfig { max_faces: 64, resolution: 1024 });
        let near = spot(vec3f(0.0, 3.0, 5.0));
        let far = LmLight { radius: 8.0, ..spot(vec3f(0.0, 3.0, 200.0)) };
        shadows.prepare(&[near.clone(), far], &[true, true], Vec3f::default());
        assert_eq!(shadows.records[0].tile, 1024);
        assert_eq!(shadows.records[1].tile, 128);
        // Twelve near spots want 12 full tiles; the atlas holds 8.
        let lights = vec![near; 12];
        shadows.prepare(&lights, &[true; 12], Vec3f::default());
        assert_eq!(shadows.stats.omitted_lights, 0, "downsize, don't drop");
        assert!(shadows.stats.downsized_lights >= 4);
        assert_eq!(shadows.records[0].tile, 1024, "the top-ranked light keeps its size");
    }

    /// Face caching: an unchanged light set with no movers re-renders
    /// nothing; a mover re-renders only the faces it is inside (and those
    /// again the frame after it leaves); a static change re-renders all.
    #[test]
    fn static_faces_are_cached_and_movers_dirty_only_their_faces() {
        let mut s = LocalShadows::default();
        let lights = vec![
            spot(vec3f(0.0, 3.0, 0.0)),
            LmLight { cone: None, ..spot(vec3f(60.0, 3.0, 0.0)) },
        ];
        let active = [true, true];
        let rigid = |(min, max): (Vec3f, Vec3f), id: u64| MoverBox { min, max, id, group: id, live: false };
        let frame = |s: &mut LocalShadows, movers: Vec<MoverBox>, statics_changed: bool| {
            s.prepare(&lights, &active, Vec3f::default());
            s.movers = movers;
            s.plan_cache(statics_changed);
            s.dirty.len()
        };
        let gi_dirty = |s: &LocalShadows, lamp| {
            let (static_dirty, mover_dirty, _) = s.gi_faces(lamp);
            (static_dirty, mover_dirty)
        };
        assert_eq!(frame(&mut s, vec![], false), 7, "first frame renders every face");
        for lamp in 0..lights.len() {
            assert_eq!(gi_dirty(&s, lamp), (true, false), "an invalid atlas has a static miss for every lamp");
        }
        assert_eq!(frame(&mut s, vec![], false), 0, "nothing changed: all cached");
        // A crate 5 m in front of the spot (it looks down -z).
        let crate_box = (vec3f(-0.5, 2.5, -5.5), vec3f(0.5, 3.5, -4.5));
        assert_eq!(frame(&mut s, vec![rigid(crate_box, 7)], false), 1, "only the spot face");
        assert_eq!(gi_dirty(&s, 0), (false, true), "the entering mover is the spot's only cache miss");
        assert_eq!(frame(&mut s, vec![], false), 1, "and again once it has left");
        assert_eq!(frame(&mut s, vec![], false), 0);
        assert_eq!(frame(&mut s, vec![], true), 7, "a static change re-renders all");
        assert_eq!(gi_dirty(&s, 0), (true, false), "a change to the static caster set invalidates GI");
        // A mover that stays put (a parked car, a terrain tile handed over
        // as a mover) keeps the face cached after its first render...
        let mut s = LocalShadows::default();
        assert_eq!(frame(&mut s, vec![], false), 7);
        assert_eq!(frame(&mut s, vec![rigid(crate_box, 9)], false), 1);
        assert_eq!(frame(&mut s, vec![rigid(crate_box, 9)], false), 0);
        // ...one that moved (new transform = new identity) does not, and a
        // skinned one never does.
        assert_eq!(frame(&mut s, vec![rigid(crate_box, 10)], false), 1);
        let live = MoverBox { live: true, ..rigid(crate_box, 10) };
        assert_eq!(frame(&mut s, vec![live], false), 1);
        assert_eq!(frame(&mut s, vec![live], false), 1, "a live mover's face never caches");
        assert!(s.settled(), "selecting a skinned face every frame queues no deferred faces");
        // Invalidate the atlas with the live mover still in the spot.
        s.invalidate();
        s.prepare(&lights, &active, Vec3f::default());
        assert!(s.plan_cache(false), "an invalid atlas requires a full clear");
        assert_eq!(s.dirty, [0, 1, 2, 3, 4, 5, 6], "an invalid atlas redraws every face");
        for frame in 1..=16 {
            s.prepare(&lights, &active, Vec3f::default());
            assert!(!s.plan_cache(false), "live mover caused a full clear on frame {frame}");
            assert_eq!(s.dirty, [s.records[0].first], "only the spot face should redraw on frame {frame}");
            assert_eq!(gi_dirty(&s, 0), (false, true), "the spot should have only a mover miss on frame {frame}");
            assert_eq!(gi_dirty(&s, 1), (false, false), "the point lamp should stay cached on frame {frame}");
        }
        let mut moved = lights.clone();
        moved[0].pos.x += 0.25;
        s.prepare(&moved, &active, Vec3f::default());
        s.plan_cache(false);
        assert_eq!(gi_dirty(&s, 0), (true, false), "moving a lamp with a live mover still changes its static projection");
        let mut s = LocalShadows::default();
        let eye = Vec3f::default();
        for caster in [rigid(crate_box, 9), live] {
            s.prepare(&lights[..1], &[true], eye);
            s.movers = vec![caster];
            s.plan_cache(false);
            assert_ne!(s.faces[0].movers_hash, 0, "the visible face includes the mover");

            s.prepare(&lights[..1], &[false], eye);
            s.plan_cache(false);
            assert_eq!(s.faces[0].dirty_reason, Some(DirtyReason::Movers), "clear the last visible caster");
            assert_eq!(s.gi_faces(0).0, false, "clearing a caster is not a static miss");
            assert!(s.gi_faces(0).1, "clearing the last visible caster is a mover-only miss");
            assert_eq!((s.faces[0].movers_hash, s.faces[0].had_live), (0, false));
            s.prepare(&lights[..1], &[false], eye);
            s.plan_cache(false);
            assert!(s.dirty.is_empty(), "a mover inside an off-screen face costs no further render");

            s.prepare(&lights[..1], &[true], eye);
            s.plan_cache(false);
            assert_eq!(s.faces[0].dirty_reason, Some(DirtyReason::Movers), "restore the visible caster");
        }

        s.movers.clear();
        s.prepare(&lights[..1], &[true], eye);
        s.plan_cache(false);
        let old_rect = s.faces[0].rect;
        s.prepare(&lights, &[false, true], eye);
        s.plan_cache(false);
        let first = s.records[0].first;
        assert_ne!(s.faces[first].rect, old_rect, "the active light took the old address");
        assert_eq!(s.faces[first].dirty_reason, Some(DirtyReason::TileOnly));
        assert!(s.dirty.contains(&first), "the new address must be rendered");
        let (static_dirty, mover_dirty, _) = s.gi_faces(0);
        assert!(!static_dirty && !mover_dirty, "relocating unchanged content leaves GI settled");

        // With a stable address, a static-only render is reusable on re-entry.
        s.prepare(&lights[..1], &[false], eye);
        s.plan_cache(false);
        s.prepare(&lights[..1], &[true], eye);
        s.plan_cache(false);
        assert!(s.dirty.is_empty(), "returning to view without movers reuses the static render");
    }

    fn soft_weights(f:f32,spread:f32)->[f32;8] {
        let mut weights=std::array::from_fn(|i| {
            let d=(i as f32-3.0-f)/spread;
            (1.0-d*d).max(0.0).powi(2)
        });
        let sum=weights.iter().sum::<f32>();
        for w in &mut weights {*w/=sum;}
        weights
    }
    #[test]
    fn filtered_shadow_does_not_invent_occlusion_at_a_lit_room_corner() {
        // Analytic floor/wall depth samples, using the real spotlight camera
        // rows and pixel-centre footprint. A light above/in front of both
        // planes sees the whole inside corner: there is no contact occluder.
        // Sweep map resolution, filter width and light direction so an
        // axis-aligned map cannot hide the original crawling seam.
        let mut old_bias_failures = 0;
        for resolution in [128, 256, 512, 1024] {
            for soft in [false, true] {
                for phase in [-0.25, -0.13, 0.0, 0.13, 0.25] {
                    let light = LmLight {
                        pos: vec3f(2.0, 4.8, 2.0),
                        dir: vec3f(phase, -0.8, -1.0).normalize(),
                        cone: Some((28.0, 52.0)),
                        ..spot(Vec3f::default())
                    };
                    let mut shadows = LocalShadows::default();
                    shadows.set_config(LocalShadowConfig { max_faces: 1, resolution });
                    shadows.prepare(&[light.clone()], &[true], Vec3f::default());
                    let face = &shadows.faces[0];
                    let axis = |r: Vec4f| vec3f(r.x, r.y, r.z);
                    let rx = axis(face.rx);
                    let ry = axis(face.ry);
                    let rz = axis(face.rz);
                    let focal = rx.length();
                    let pixels = (shadows.records[0].tile - 2) as f32;
                    let texel_world_per_depth = 2.0 / (pixels * focal);
                    for x in [-3.0, -1.17, 0.31, 2.53, 4.0] {
                        for (wp, normal) in [
                            (vec3f(x, 0.002, -5.0), vec3f(0.0, 0.0, 1.0)),
                            (vec3f(x, 0.0, -4.998), vec3f(0.0, 1.0, 0.0)),
                        ] {
                            let delta = wp - light.pos;
                            let receiver = wp + normal * (delta.length() * texel_world_per_depth * 1.5).max(0.01);
                            let z = dot(face.rz, receiver);
                            let q = [dot(face.rx, receiver) / z, dot(face.ry, receiver) / z];
                            let uv = [(q[0] * 0.5 + 0.5) * pixels + 1.0,
                                      (0.5 - q[1] * 0.5) * pixels + 1.0];
                            let slope = 1.0 + 2.0 * (1.0 - normal.dot(delta * (-1.0 / delta.length())).clamp(0.0, 1.0));
                            let bias = (z * texel_world_per_depth * if soft { 2.0 } else { 1.0 }).max(0.015) * slope;
                            let old_bias = (0.002 * z).max(0.015) * slope;
                            let mut visible = 0.0;
                            let mut old_visible = 0.0;
                            let weights = |u: f32| {
                                let f = (u - 0.5).fract();
                                if soft {soft_weights(f,1.5)}else{[0.0,0.0,0.0,1.0-f,f,0.0,0.0,0.0]}
                            };
                            let depth_at = |sx:f32, sy:f32| {
                                let dx = ((sx-1.0)/pixels-0.5)*2.0;
                                let dy = (0.5-(sy-1.0)/pixels)*2.0;
                                // Unit view-Z: t is the atlas's linear depth.
                                let rd = rz + rx*(dx/(focal*focal)) + ry*(dy/(focal*focal));
                                (-light.pos.y/rd.y).min((-5.0-light.pos.z)/rd.z)
                            };
                            if soft {
                                let tw=(z*texel_world_per_depth).max(0.00001);
                                let search=(0.4/tw).clamp(2.0,8.0);
                                let search_bias=(tw*(search+1.0)).max(0.015)*slope;
                                for (ox,oy) in [(0.0,0.0),(-search,0.0),(search,0.0),(0.0,-search),(0.0,search)] {
                                    for iy in 0..2 {for ix in 0..2 {
                                        let d=depth_at((uv[0]+ox-0.5).floor()+0.5+ix as f32,
                                                       (uv[1]+oy-0.5).floor()+0.5+iy as f32);
                                        assert!(z-d<=search_bias,"lit corner misclassified as a blocker");
                                    }}
                                }
                            }
                            for (iy, wy) in weights(uv[1]).into_iter().enumerate() {
                                for (ix, wx) in weights(uv[0]).into_iter().enumerate() {
                                    let d=depth_at((uv[0]-0.5).floor()+0.5+ix as f32-3.0,
                                                   (uv[1]-0.5).floor()+0.5+iy as f32-3.0);
                                    visible += if z-bias <= d { wx*wy } else { 0.0 };
                                    old_visible += if z-old_bias <= d { wx*wy } else { 0.0 };
                                }
                            }
                            assert!(visible > 0.9999, "false corner shadow: {visible}, res={resolution}, soft={soft}, phase={phase}, p={wp:?}");
                            if old_visible < 0.99 { old_bias_failures += 1; }
                        }
                    }
                }
            }
        }
        assert!(old_bias_failures > 0, "fixture must catch the previous seam");
    }
    #[test]
    fn soft_comparison_filter_is_normalized_and_continuous() {
        for spread in [1.5,2.0,3.0,4.0] {
            for step in 0..=100 {
                let f=step as f32/100.0;
                let x=soft_weights(f,spread);
                let y=soft_weights(1.0-f,spread);
                let sum=x.iter().flat_map(|a|y.iter().map(move |b|a*b)).sum::<f32>();
                assert!((sum-1.0).abs()<1e-6);
                assert!(x.iter().all(|&w|w>=0.0));
            }
            // At a texel boundary the support shifts without a brightness
            // jump, even across a black/white depth-comparison silhouette.
            let depths=[0.0,0.0,0.0,0.0,1.0,1.0,1.0,1.0,1.0];
            let left=soft_weights(1.0,spread).iter().zip(&depths[..8]).map(|(a,b)|a*b).sum::<f32>();
            let right=soft_weights(0.0,spread).iter().zip(&depths[1..]).map(|(a,b)|a*b).sum::<f32>();
            assert!((left-right).abs()<1e-6);
        }
    }
    fn spot(pos: Vec3f) -> LmLight {
        LmLight {
            pos,
            color: vec3f(1.0, 1.0, 1.0),
            radius: 30.0,
            dir: vec3f(0.0, 0.0, -1.0),
            cone: Some((10.0, 25.0)),
            shadows: true,
            ..Default::default()
        }
    }
    #[test]
    fn an_over_budget_light_lights_unshadowed_and_owners_keep_their_faces() {
        let mut s = LocalShadows::default();
        s.set_config(LocalShadowConfig {
            max_faces: 2,
            resolution: 256,
        });
        s.prepare(
            &[
                spot(vec3f(0.0, 0.0, 0.0)),
                spot(vec3f(50.0, 0.0, 0.0)),
                spot(vec3f(2.0, 0.0, 0.0)),
            ],
            &[true; 3],
            Vec3f::default(),
        );
        assert_eq!(s.stats.faces, 2);
        assert_eq!(s.stats.omitted_lights, 1);
        assert!(s.settled(), "a light outside the atlas budget stays unshadowed");
        // 0 = no shadow record: the shader lights it unshadowed, never black.
        assert_eq!(s.records[1].count, 0);
        assert_eq!(s.records[0].count, 1);
        assert_eq!(s.records[2].count, 1);
        // Hysteresis: the far light edging slightly closer than an owner
        // does not steal its faces.
        s.prepare(
            &[
                spot(vec3f(0.0, 0.0, 0.0)),
                spot(vec3f(1.9, 0.0, 0.0)),
                spot(vec3f(2.0, 0.0, 0.0)),
            ],
            &[true; 3],
            Vec3f::default(),
        );
        assert_eq!(s.records[1].count, 0, "a newcomer barely ahead does not evict an owner");
        assert_eq!(s.records[2].count, 1);
        s.prepare(&[], &[], Vec3f::default());
        assert!(s.records.is_empty());
        assert!(s.data.is_empty());

        let mut reference = LocalShadows::default();
        let config = LocalShadowConfig { max_faces: 4, resolution: 1024 };
        reference.set_config(config);
        s.set_config(config);
        let eye = Vec3f::default();
        let visible = [
            spot(vec3f(2.0, 0.0, 0.0)), spot(vec3f(40.0, 0.0, 0.0)),
            LmLight { radius: 25.0, ..spot(vec3f(128.0, 0.0, 0.0)) },
            spot(vec3f(60.0, 0.0, 0.0)),
        ];
        let mut mixed = visible[..3].to_vec();
        mixed.push(spot(eye));
        let check_visible = |s: &LocalShadows, reference: &LocalShadows, indices: &[usize]| {
            assert_eq!((s.stats.lights, s.stats.faces), (reference.stats.lights, reference.stats.faces));
            assert_eq!(s.owners, reference.owners, "only visible allocations earn ownership");
            for (&i, r) in indices.iter().zip(&reference.records) {
                assert_eq!(&s.records[i], r, "visible record {i}");
            }
            for (a, b) in s.faces[..s.stats.faces].iter().zip(&reference.faces) {
                assert_eq!(a.rect, b.rect, "visible face rect");
            }
            assert_eq!(&s.data[..reference.data.len()], reference.data.as_slice(), "visible face texels");
        };
        reference.prepare(&visible[..2], &[true; 2], eye);
        s.prepare(&mixed, &[true, true, false, false], eye);
        check_visible(&s, &reference, &[0, 1]);
        assert_eq!(s.stats.offscreen_lights, 2);
        assert_eq!(s.records[3].first, 2, "the brighter off-screen spot ranks first");
        assert_eq!(s.records[2].tile, 128, "first off-screen allocation uses the minimum");

        mixed.push(visible[3].clone());
        reference.prepare(&visible, &[true; 4], eye);
        s.prepare(&mixed, &[true, true, true, false, true], eye);
        check_visible(&s, &reference, &[0, 1, 2, 4]);
        // The 200-texel ideal rounds to 256 but falls inside the 128-tile hysteresis band.
        assert_eq!(s.records[2].tile, 256, "an off-screen tile supplies no visible size history");
        assert_eq!(s.records[3].count, -1, "the extra visible faces displace even the brightest off-screen lamp");
        assert_eq!(s.stats.offscreen_lights, 0);
    }
    #[test]
    fn point_light_reserves_all_six_faces_or_none() {
        let mut s = LocalShadows::default();
        let p = LmLight {
            cone: None,
            ..spot(Vec3f::default())
        };
        s.set_config(LocalShadowConfig {
            max_faces: 5,
            ..Default::default()
        });
        s.prepare(&[p.clone()], &[true], Vec3f::default());
        assert_eq!(s.records[0].count, 0, "all six faces or none: unshadowed");
        let offscreen = [
            p.clone(),
            spot(vec3f(3.0, 0.0, 0.0)),
            LmLight { color: vec3f(0.001, 0.0, 0.0), ..spot(Vec3f::default()) },
            LmLight { shadows: false, ..spot(Vec3f::default()) },
        ];
        s.prepare(&offscreen, &[false; 4], Vec3f::default());
        assert_eq!(s.records[0].count, -1, "five spare faces cannot hold a cube");
        assert_eq!(s.records[1].first, 0, "the cube left its slots for the next spot");
        assert_eq!(s.records[1].count, 1);
        assert_eq!(s.faces.len(), 1, "dim and unrequested off-screen lights have no faces");
        s.set_config(LocalShadowConfig {
            max_faces: 6,
            ..Default::default()
        });
        s.prepare(std::slice::from_ref(&p), &[true], Vec3f::default());
        assert_eq!(s.records[0].count, 6);
        assert_eq!(s.data.len(), 6 * FACE_FLOATS);

        s.set_config(LocalShadowConfig::default());
        let mut lights = vec![p];
        lights.extend((1..=7).map(|i| spot(vec3f(i as f32, 0.0, 0.0))));
        lights.push(spot(vec3f(60.0, 0.0, 0.0)));
        let mut active = [true; 9];
        active[0] = false;
        s.prepare(&lights, &active, Vec3f::default());
        // Seven full tiles and one half-size spot leave only three half-size tiles.
        assert_eq!((s.records[0].count, s.records[0].tile), (6, 128), "the whole cube retries at minimum size");
        lights[8].pos.x = 8.0;
        s.prepare(&lights, &active, Vec3f::default());
        assert_eq!(s.records[0].count, -1, "a full atlas omits the off-screen cube");
        assert_eq!(s.faces.len(), 8, "only the visible spots have faces");
    }
    #[test]
    fn imported_punctual_lights_enter_the_bounded_shadow_atlas() {
        for (kind,faces) in [("spot",1),("point",6)] {
            let json=format!(r#"{{"asset":{{"version":"2.0"}},"nodes":[
                {{"translation":[3,0,0],"scale":[2,2,2],"children":[1]}},
                {{"translation":[0,1,0],"rotation":[0,1,0,0],"extensions":{{"KHR_lights_punctual":{{"light":0}}}}}}
            ],"extensions":{{"KHR_lights_punctual":{{"lights":[{{"type":"{kind}","color":[1,0.5,0.25],"intensity":420,"range":28,"spot":{{"innerConeAngle":0.18,"outerConeAngle":0.48}}}}]}}}}}}"#);
            let document=makepad_gltf::parse_gltf_json(&json).unwrap();
            let imported=crate::asset_lights::parse_asset_lights(&document).unwrap();
            let mut instance=Mat4f::identity();instance.v[12]=10.0;
            let light=imported[0].placed(&instance,None);
            assert_eq!(light.pos,vec3f(13.0,2.0,0.0));
            assert_eq!(light.dir,vec3f(0.0,0.0,1.0));
            assert_eq!(light.color,vec3f(420.0,210.0,105.0));
            assert_eq!(light.radius,28.0,"node scale cannot alter photometric range");
            assert!(light.spot<0.0,"the original inverse-square convention is retained");
            let mut shadows=LocalShadows::default();
            shadows.set_config(LocalShadowConfig{max_faces:faces,resolution:256});
            shadows.prepare(std::slice::from_ref(&light),&[true],light.pos);
            assert_eq!(shadows.records[0].count,faces as i32,"imported fixtures must request real shadow faces");
            assert_eq!(shadows.stats.lights,1);assert_eq!(shadows.stats.faces,faces);
            assert_eq!(shadows.stats.omitted_lights,0);
            let half=vec3f(0.01,0.01,0.01);
            if kind=="spot" {
                let face=&shadows.faces[0];let front=light.pos+light.dir*2.0;let back=light.pos-light.dir*2.0;
                assert!(in_face(face,shadows.records[0].near,light.radius,front-half,front+half));
                assert!(!in_face(face,shadows.records[0].near,light.radius,back-half,back+half));
            } else {
                for dir in [vec3f(1.0,0.0,0.0),vec3f(-1.0,0.0,0.0),vec3f(0.0,1.0,0.0),vec3f(0.0,-1.0,0.0),vec3f(0.0,0.0,1.0),vec3f(0.0,0.0,-1.0)] {
                    let receiver=light.pos+dir*2.0;
                    assert_eq!(shadows.faces.iter().filter(|f|in_face(f,shadows.records[0].near,light.radius,receiver-half,receiver+half)).count(),1,"point fixture covers each cube direction");
                }
            }
            shadows.set_config(LocalShadowConfig{max_faces:faces-1,resolution:256});
            shadows.prepare(std::slice::from_ref(&light),&[true],light.pos);
            assert_eq!(shadows.records[0].count,0,"insufficient atlas space lights it unshadowed instead of going dark");
            assert_eq!(shadows.stats.faces,0);assert_eq!(shadows.stats.omitted_lights,1);
        }
    }
    #[test]
    fn spotlight_projection_culls_behind_and_covers_its_cone() {
        let mut s = LocalShadows::default();
        s.prepare(&[spot(vec3f(1.0, 2.0, 3.0))], &[true], Vec3f::default());
        let f = &s.faces[0];
        let p = vec3f(1.0, 2.0, -7.0);
        assert!(dot(f.rx, p).abs() < 1e-5 && dot(f.ry, p).abs() < 1e-5);
        assert!((dot(f.rz, p) - 10.0).abs() < 1e-5);
        assert!(in_face(
            f,
            0.03,
            30.0,
            p - vec3f(1.0, 1.0, 1.0),
            p + vec3f(1.0, 1.0, 1.0)
        ));
        assert!(!in_face(
            f,
            0.03,
            30.0,
            vec3f(0.0, 0.0, 8.0),
            vec3f(2.0, 4.0, 10.0)
        ));
        assert!(s.data[12] > 0.0 && s.data[14] < 0.25);
    }
}
