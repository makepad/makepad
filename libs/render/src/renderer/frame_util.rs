//! Frame helpers: light selection, frustum/chunk culling, terrain tiles, sun and sky uniforms.

use super::*;
use std::rc::Rc;

pub(super) fn perf_us(t0: f64) -> u64 {
    ((Cx::monotonic_now() - t0) * 1_000_000.0) as u64
}

/// Fold a baked shade multiplier into an instance colour.
///
/// Emissive surfaces opt out in proportion to their glow: a beacon in a
/// tunnel is the light source, so darkening it reads as a bug rather than
/// as occlusion. Alpha is never touched — for the alpha batch that would
/// change coverage, not brightness.
pub(super) fn shade_color(color: Vec4f, shade: f32, glow: f32) -> Vec4f {
    let k = shade + (1.0 - shade) * glow.clamp(0.0, 1.0);
    vec4(color.x * k, color.y * k, color.z * k, color.w)
}

/// Hard cap on per-draw dynamic lights — 8 pairs of vec4 uniforms, the
/// Quest budget line. Selection below never returns more.
pub const MAX_DYNAMIC_LIGHTS: usize = 8;

/// Brightest component — the "how strong is this light" scalar the
/// selection ranks by.
pub(super) fn light_intensity(l: &crate::lightmap::LmLight) -> f32 {
    l.color.x.max(l.color.y).max(l.color.z)
}

/// The transient flash a bursting firework shell throws on the world.
///
/// `None` while the shell is climbing (negative age) or after its sparks
/// die. Colour comes from the shell; intensity pops hard at the burst (the
/// same quarter-second "heat" window the spark shader whitens with) and
/// decays quadratically over the shell's life. Radius is generous — a shell
/// bursts 30-46 units up and the pool it throws on the street below is the
/// whole point.
pub fn firework_flash_light(
    f: &crate::firework::FireworkInstance,
) -> Option<crate::lightmap::LmLight> {
    if f.age < 0.0 || f.age >= f.life || f.life <= 0.0 {
        return None;
    }
    let t = (f.age / f.life).clamp(0.0, 1.0);
    let fade = (1.0 - t) * (1.0 - t);
    let heat = (1.0 - f.age * 4.0).clamp(0.0, 1.0);
    let s = fade * (1.2 + 1.8 * heat);
    Some(crate::lightmap::LmLight::omni(
        f.origin,
        vec3f(f.color.x * s, f.color.y * s, f.color.z * s),
        55.0,
    ))
}

/// Rank `lights` by their strongest contribution to ANY anchor point and
/// append up to `max` indices to `out`, strongest first, skipping indices
/// already in `out`. Score is intensity × (1 - d/radius)² at the nearest
/// anchor; lights whose radius reaches no anchor are rejected outright.
/// `range` restricts which light indices compete (so lamps and transients
/// can be ranked separately). No allocation in the steady state — `rank`
/// and `out` are caller-owned scratch.
pub fn select_strongest_lights(
    lights: &[crate::lightmap::LmLight],
    range: std::ops::Range<usize>,
    anchors: &[Vec3f],
    max: usize,
    rank: &mut Vec<(f32, usize)>,
    out: &mut Vec<usize>,
) {
    rank.clear();
    for i in range {
        let l = &lights[i];
        if l.radius <= 0.0 || out.contains(&i) {
            continue;
        }
        let mut best_d2 = f32::MAX;
        for a in anchors {
            let (dx, dy, dz) = (a.x - l.pos.x, a.y - l.pos.y, a.z - l.pos.z);
            best_d2 = best_d2.min(dx * dx + dy * dy + dz * dz);
        }
        if best_d2 >= l.radius * l.radius {
            continue; // early radius reject: reaches no anchor
        }
        let att = 1.0 - best_d2.sqrt() / l.radius;
        rank.push((light_intensity(l) * att * att, i));
    }
    rank.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    for (_, i) in rank.iter().take(max.min(MAX_DYNAMIC_LIGHTS)) {
        out.push(*i);
    }
}

/// Selection for the WORLD-SPANNING batches (cube slabs, terrain): there is
/// no meaningful batch anchor, so lights are kept when their sphere touches
/// the frustum and ranked by intensity with a soft distance-to-camera bias
/// (no hard radius reject — a shell bursting far from the camera still
/// lights the visible ground beneath it). v1 per-frame selection; a chunked
/// world would want per-chunk lists.
pub(super) fn select_lights_for_world(
    lights: &[crate::lightmap::LmLight],
    range: std::ops::Range<usize>,
    camera: Vec3f,
    frustum: Option<&Frustum>,
    rank: &mut Vec<(f32, usize)>,
    out: &mut Vec<usize>,
) {
    rank.clear();
    out.clear();
    for i in range {
        let l = &lights[i];
        if l.radius <= 0.0 {
            continue;
        }
        if let Some(f) = frustum {
            if !f.intersects_sphere(l.pos, l.radius) {
                continue;
            }
        }
        let (dx, dy, dz) = (camera.x - l.pos.x, camera.y - l.pos.y, camera.z - l.pos.z);
        let d = (dx * dx + dy * dy + dz * dz).sqrt();
        rank.push((light_intensity(l) * l.radius / (l.radius + d), i));
    }
    rank.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    for (_, i) in rank.iter().take(MAX_DYNAMIC_LIGHTS) {
        out.push(*i);
    }
}

/// Write a selected light list into a shader's `dl_*` uniforms: 8 pairs of
/// vec4 (pos.xyz + radius, rgb + spot), unfilled slots zeroed so the shader
/// rejects them on radius. `split` is how many leading slots hold TRANSIENT
/// lights — DrawSceneSkinned's per-instance static gate reads it as
/// `dl_split`; shaders without that uniform ignore the write.
///
/// The shader-side spot term assumes emission straight DOWN (the harvested
/// street-lamp convention); a spot light with any other `dir` will still
/// light, but its cone will point down. Fine for v1 — lamps are the only
/// spot sources.
/// Write a pre-packed light block (light_grid.rs layout — 8 × pos/col vec4
/// pairs) straight into a shader's `dl_*` uniforms. The per-instance path:
/// the append test compares dyn uniforms, so instances sharing a block still
/// merge into one draw item and instances in different cells split — which
/// is the point (a car must never flicker because a batch-shared ranking
/// churned under it).
pub(super) fn write_light_block(
    cx: &Cx,
    dv: &mut DrawVars,
    packed: &[f32; LIGHT_BLOCK_FLOATS],
    split: usize,
) {
    let pos_ids = [
        live_id!(dl_pos0),
        live_id!(dl_pos1),
        live_id!(dl_pos2),
        live_id!(dl_pos3),
        live_id!(dl_pos4),
        live_id!(dl_pos5),
        live_id!(dl_pos6),
        live_id!(dl_pos7),
    ];
    let col_ids = [
        live_id!(dl_col0),
        live_id!(dl_col1),
        live_id!(dl_col2),
        live_id!(dl_col3),
        live_id!(dl_col4),
        live_id!(dl_col5),
        live_id!(dl_col6),
        live_id!(dl_col7),
    ];
    for slot in 0..MAX_DYNAMIC_LIGHTS {
        dv.set_uniform(cx, pos_ids[slot], &packed[slot * 8..slot * 8 + 4]);
        dv.set_uniform(cx, col_ids[slot], &packed[slot * 8 + 4..slot * 8 + 8]);
    }
    dv.set_uniform(cx, live_id!(dl_split), &[split as f32]);
}

pub(super) fn write_light_uniforms(
    cx: &Cx,
    dv: &mut DrawVars,
    lights: &[crate::lightmap::LmLight],
    sel: &[usize],
    split: usize,
) {
    let pos_ids = [
        live_id!(dl_pos0),
        live_id!(dl_pos1),
        live_id!(dl_pos2),
        live_id!(dl_pos3),
        live_id!(dl_pos4),
        live_id!(dl_pos5),
        live_id!(dl_pos6),
        live_id!(dl_pos7),
    ];
    let col_ids = [
        live_id!(dl_col0),
        live_id!(dl_col1),
        live_id!(dl_col2),
        live_id!(dl_col3),
        live_id!(dl_col4),
        live_id!(dl_col5),
        live_id!(dl_col6),
        live_id!(dl_col7),
    ];
    for slot in 0..MAX_DYNAMIC_LIGHTS {
        let (p, c) = match sel.get(slot).map(|i| &lights[*i]) {
            Some(l) => (
                [l.pos.x, l.pos.y, l.pos.z, l.radius],
                [l.color.x, l.color.y, l.color.z, l.spot],
            ),
            None => ([0.0; 4], [0.0; 4]),
        };
        dv.set_uniform(cx, pos_ids[slot], &p);
        dv.set_uniform(cx, col_ids[slot], &c);
    }
    dv.set_uniform(cx, live_id!(dl_split), &[split as f32]);
}

/// World-unit slack on every cull test. The bounds themselves are measured
/// (mesh min/max, entity half extents), so this only has to absorb float
/// rounding across the frustum math — but a skipped visible object is a real
/// bug and an extra drawn one is not, so it is sized generously.
pub(super) const CULL_MARGIN: f32 = 0.5;

/// Side of a world-space culling cell. The tradeoff: smaller cells cull
/// tighter but cost more per-frame AABB tests and — for the chunked shadow
/// geometry and terrain tiles, which draw one item per visible cell — more
/// draw items on a tiler. 48 keeps the village in a handful of cells and a
/// Zelda-scale map under ~100, while a ground-level camera still rejects
/// most of them. (The static instance SLABS are chunked too but share the
/// per-shape draw item, so their count is unaffected by this value.)
pub const CHUNK_SIZE: f32 = 48.0;

/// Which grid cell a world-space point lives in. Floor, not truncation:
/// negative coordinates must not fold cell -1 onto cell 0.
pub(super) fn chunk_cell(x: f32, z: f32) -> (i32, i32) {
    (
        (x / CHUNK_SIZE).floor() as i32,
        (z / CHUNK_SIZE).floor() as i32,
    )
}

/// The view frustum in world space — the space instance transforms live in,
/// which is why the clip matrix handed to [`Frustum::from_clip_matrix`] must
/// include the stage transform (shaders compute
/// `projection * view * view_transform * transform`).
///
/// Planes come from the rows of the clip matrix (Gribb-Hartmann) and point
/// INWARD: a point is inside a plane when its signed distance is >= 0. Every
/// test below is conservative — it only rejects what is provably beyond ONE
/// plane, so anything straddling or spanning the frustum always draws.
#[derive(Clone, Copy, Debug)]
pub struct Frustum {
    first: Planes,
    /// A stereo view's second eye: what either eye sees draws (`from_clip_matrices`).
    second: Option<Planes>,
}

impl Frustum {
    /// `clip` maps world space to clip space, column-vector convention as
    /// `Mat4f` stores it — row `i` is `v[i], v[i+4], v[i+8], v[i+12]`.
    pub fn from_clip_matrix(clip: &Mat4f) -> Self {
        Self { first: Planes::from_clip_matrix(clip), second: None }
    }

    /// Full-target single-sample rendering. Stereo, MSAA and arbitrary
    /// subviews keep the conservative geometric plane test alone.
    pub(super) fn rasterized(mut self, width: usize, height: usize) -> Self {
        if width != 0 && height != 0 && self.second.is_none() {
            self.first.pixels = Some([width as f32, height as f32]);
        }
        self
    }

    /// A moving vertex can cross a sample even if its rest bounds fit
    /// between two. Keep the plane margins for those models.
    pub(super) fn geometric(mut self) -> Self {
        self.first.pixels = None;
        self
    }

    /// The union of two views (the eyes of a stereo frame): a test rejects only what
    /// both views reject.
    pub fn from_clip_matrices(a: &Mat4f, b: &Mat4f) -> Self {
        Self { first: Planes::from_clip_matrix(a), second: Some(Planes::from_clip_matrix(b)) }
    }

    /// Sphere-vs-frustum; false only when the sphere is fully beyond a plane.
    pub fn intersects_sphere(&self, center: Vec3f, radius: f32) -> bool {
        self.first.intersects_sphere(center, radius) || self.second.is_some_and(|p| p.intersects_sphere(center, radius))
    }

    /// World-axis-aligned box vs the frustum (`Planes::intersects_aabb`).
    pub fn intersects_aabb(&self, min: Vec3f, max: Vec3f) -> bool {
        self.first.intersects_aabb(min, max) || self.second.is_some_and(|p| p.intersects_aabb(min, max))
    }

    /// Model-space AABB under `transform` vs the frustum (`Planes::intersects_obb`).
    pub fn intersects_obb(&self, min: Vec3f, max: Vec3f, transform: &Mat4f) -> bool {
        self.first.intersects_obb(min, max, transform) || self.second.is_some_and(|p| p.intersects_obb(min, max, transform))
    }
}

/// One view's six inward planes.
#[derive(Clone, Copy, Debug)]
struct Planes {
    planes: [Vec4f; 6],
    clip_xy: [Vec4f; 2],
    clip_w: Vec4f,
    pixels: Option<[f32; 2]>,
}

/// A closed NDC interval can miss a single-sample raster even inside
/// the view. Keep 1/16 pixel on both sides for rasterizer rounding.
pub(crate) fn hits_sample(lo: f32, hi: f32, edge: f32) -> bool {
    if (hi - lo) * edge >= 2.0 || !lo.is_finite() || !hi.is_finite() { return true; }
    let scale = edge * 0.5;
    ((lo + 1.0) * scale - 0.5625).ceil() <= (hi + 1.0) * scale - 0.4375
}

impl Planes {
    fn from_clip_matrix(clip: &Mat4f) -> Self {
        let row = |i: usize| vec4(clip.v[i], clip.v[i + 4], clip.v[i + 8], clip.v[i + 12]);
        let (r0, r1, r2, r3) = (row(0), row(1), row(2), row(3));
        // Near uses the GL convention (-w <= z). A backend that clips at
        // 0 <= z has a tighter near plane, so testing against the looser one
        // only ever keeps more — conservative in the direction that matters.
        let mut planes = [r3 + r0, r3 - r0, r3 + r1, r3 - r1, r3 + r2, r3 - r2];
        // Normalised so caller margins are world units.
        for p in planes.iter_mut() {
            let len = vec3f(p.x, p.y, p.z).length();
            if len > 1.0e-8 {
                *p = *p * (1.0 / len);
            }
        }
        Self { planes, clip_xy: [r0, r1], clip_w: r3, pixels: None }
    }

    fn distance(p: Vec4f, v: Vec3f) -> f32 {
        p.x * v.x + p.y * v.y + p.z * v.z + p.w
    }

    /// Sphere-vs-frustum; false only when the sphere is fully beyond a plane.
    fn intersects_sphere(&self, center: Vec3f, radius: f32) -> bool {
        self.planes
            .iter()
            .all(|p| Self::distance(*p, center) >= -(radius + CULL_MARGIN))
    }

    /// World-axis-aligned box vs the frustum, via the positive-vertex trick:
    /// per plane, only the corner most inside can decide "fully outside".
    /// Same conservatism as the corner tests — straddlers always pass.
    fn intersects_aabb(&self, min: Vec3f, max: Vec3f) -> bool {
        self.planes.iter().all(|p| {
            let v = vec3f(
                if p.x >= 0.0 { max.x } else { min.x },
                if p.y >= 0.0 { max.y } else { min.y },
                if p.z >= 0.0 { max.z } else { min.z },
            );
            Self::distance(*p, v) >= -CULL_MARGIN
        })
    }

    /// Test only planes outside the centre. Projecting the three local
    /// half-axes gives the same positive vertex as testing all eight corners,
    /// including under shear and reflection.
    fn intersects_obb(&self, min: Vec3f, max: Vec3f, transform: &Mat4f) -> bool {
        let t = &transform.v;
        let (mid, half) = ((min + max) * 0.5, (max - min) * 0.5);
        let center = vec3f(
            t[0] * mid.x + t[4] * mid.y + t[8] * mid.z + t[12],
            t[1] * mid.x + t[5] * mid.y + t[9] * mid.z + t[13],
            t[2] * mid.x + t[6] * mid.y + t[10] * mid.z + t[14],
        );
        let extent = |p: Vec4f| {
            let axis = |k: usize| (p.x * t[k] + p.y * t[k + 1] + p.z * t[k + 2]).abs();
            axis(0) * half.x + axis(4) * half.y + axis(8) * half.z
        };
        for &plane in &self.planes {
            let d = Self::distance(plane, center) + CULL_MARGIN;
            if d < 0.0 && d < -extent(plane) { return false; }
        }
        let Some([width, height]) = self.pixels else { return true };
        let w = Self::distance(self.clip_w, center);
        let dw = extent(self.clip_w);
        if w <= dw { return true; }
        for (&axis, edge) in self.clip_xy.iter().zip([width, height]) {
            let radius = extent(axis);
            // The orthographic or perspective footprint can only miss
            // every sample if it fits between adjacent pixel centres.
            if radius * edge >= w + dw { continue; }
            let at = Self::distance(axis, center);
            let lo = (at - radius) / if at < radius { w - dw } else { w + dw };
            let hi = (at + radius) / if at < -radius { w + dw } else { w - dw };
            if !hits_sample(lo, hi, edge) { return false; }
        }
        true
    }
}

// Traverse the ground plane in Hilbert order. Adjacent squares stay
// neighbours even at quadrant boundaries. Each break in a visible run
// otherwise costs a native draw on backends without multi-draw.
fn hilbert(mut x: u16, mut z: u16) -> u32 {
    let mut key = 0;
    for _ in 0..16 {
        let east = x >> 15;
        let north = z >> 15;
        key = (key << 2) | u32::from((east * 3) ^ north);
        if north == 0 {
            std::mem::swap(&mut x, &mut z);
            if east != 0 {
                x = !x;
                z = !z;
            }
        }
        x <<= 1;
        z <<= 1;
    }
    key
}

pub(super) fn ground_order(min: Vec3f, max: Vec3f) -> impl Fn(Vec3f) -> u32 {
    let span = max - min;
    let scale = u16::MAX as f32 / span.x.max(span.z).max(1.0);
    move |position| {
        let p = (position - min) * scale;
        hilbert(p.x as u16, p.z as u16)
    }
}

#[test]
fn adjacent_rows_stay_neighbours_across_quadrants() {
    let mut cells: Vec<_> = (0..16u16).flat_map(|x| (0..16u16).map(move |z| (x, z))).collect();
    cells.sort_unstable_by_key(|&(x, z)| hilbert(x << 12, z << 12));
    for pair in cells.windows(2) {
        let [(x, z), (u, v)] = pair else { unreachable!() };
        assert_eq!(x.abs_diff(*u) + z.abs_diff(*v), 1);
    }
    for quadrant in cells.chunks_exact(64) {
        let (x, z) = quadrant[0];
        assert!(quadrant.iter().all(|&(u, v)| x / 8 == u / 8 && z / 8 == v / 8));
    }
}

/// Rows in one opaque submission can be visited in any order. Coalesce
/// adjacent rows without padding over culled or retired neighbours.
pub(crate) fn resident_ranges(selected: &mut [u32], ranges: &mut Vec<std::ops::Range<u32>>) {
    ranges.clear();
    selected.sort_unstable();
    for &row in selected.iter() {
        if let Some(run) = ranges.last_mut().filter(|r| r.end == row) {
            run.end += 1;
        } else {
            ranges.push(row..row + 1);
        }
    }
}

/// A parent records only a child ID. Keep the handle alive until that
/// parent records again, even if a different view replaces all the rows.
#[derive(Default)]
pub(crate) struct RowRecordings {
    parents: Vec<(DrawListId, u64, Vec<Rc<DrawList>>)>,
}

impl RowRecordings {
    fn begin(&mut self, cx: &Cx, parent: DrawListId) -> &mut Vec<Rc<DrawList>> {
        let generation = cx.draw_lists[parent].recording_gen;
        let at = self.parents.iter().position(|v| v.0 == parent).unwrap_or_else(|| {
            self.parents.retain(|v| !cx.draw_lists.is_id_freed(v.0));
            self.parents.push((parent, generation, Vec::new()));
            self.parents.len() - 1
        });
        let (_, recorded, children) = &mut self.parents[at];
        if *recorded != generation {
            *recorded = generation;
            children.clear();
        }
        children
    }
}

/// A retained upload is bound to physical draw slots. A change to the
/// order of nearby geometry must not evict the last slot of a publication
/// just before another one reads it. Give the first use in each view a
/// stable slot, leaving subsequent layers free to share its GPU allocation.
pub(crate) struct ResidentRows {
    pub(crate) rows: makepad_platform::retained_instances::RetainedInstances,
    views: Vec<(DrawListId, Rc<DrawList>)>,
}

impl ResidentRows {
    pub(crate) fn new(rows: makepad_platform::retained_instances::RetainedInstances) -> Self {
        Self { rows, views: Vec::new() }
    }

    pub(crate) fn draw(&mut self, cx: &mut CxDraw, recordings: &mut RowRecordings,
        vars: &mut DrawVars, ranges: &[std::ops::Range<u32>],
    ) -> Area {
        let parent = cx.get_current_draw_list_id().unwrap();
        let at = self.views.iter().position(|(id, _)| *id == parent).unwrap_or_else(|| {
            self.views.retain(|(id, _)| !cx.draw_lists.is_id_freed(*id));
            self.views.push((parent, Rc::new(DrawList::new(cx.cx))));
            self.views.len() - 1
        });
        let children = recordings.begin(cx.cx, parent);
        let handle = &mut self.views[at].1;
        // The first use owns the list exclusively. Later layers in the
        // same recording share its allocation via the parent.
        let mut first = Rc::get_mut(handle);
        if let Some(child) = &mut first {
            child.begin_always(cx);
            cx.draw_lists[child.id()].draw_list_uniforms = cx.draw_lists[parent].draw_list_uniforms;
        }
        // Immediate draws may never append to an immutable slot.
        let group = vars.append_group_id;
        vars.append_group_id = live_id!(retained_scene_rows).0;
        let area = cx.add_retained_instances(vars, &self.rows);
        vars.append_group_id = group;
        if let Area::Instance(ia) = area {
            cx.draw_lists[ia.draw_list_id].draw_items.set_instance_ranges(ia.draw_item_id, ranges);
        }
        if let Some(child) = first {
            child.end(cx);
            children.push(handle.clone());
        }
        area
    }
}

/// The actual union of the chunk's instances, including height and any
/// parts extending beyond the cell that owns their centre.
pub(super) struct SlabChunk {
    pub(super) min: Vec3f,
    pub(super) max: Vec3f,
}

#[derive(Default)]
pub(super) struct SlabStream {
    pub(super) rows: Option<ResidentRows>,
    pub(super) chunks: Vec<(usize, std::ops::Range<u32>)>,
    pub(super) ranges: Vec<std::ops::Range<u32>>,
}

impl SlabStream {
    pub(super) fn select(&mut self, visible: &[bool]) -> bool {
        self.ranges.clear();
        for (i, rows) in &self.chunks {
            if !visible[*i] { continue; }
            if let Some(run) = self.ranges.last_mut().filter(|r| r.end == rows.start) {
                run.end = rows.end;
            } else {
                self.ranges.push(rows.clone());
            }
        }
        !self.ranges.is_empty()
    }

    pub(super) fn draw(&mut self, cx: &mut Cx3d, recordings: &mut RowRecordings, vars: &mut DrawVars) {
        if let Some(rows) = &mut self.rows {
            rows.draw(cx, recordings, vars, &self.ranges);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrimitiveBucket {
    Opaque,
    Alpha,
}

/// `None` = not drawn at all. `Entity::shell` boxes are pure containment:
/// solid to movement, skipped by the camera boom, and INVISIBLE — an
/// interior is an open stage (user, 2026-08-27: "make these indoor spaces
/// without walls — all you see is a little box you're inside of"). The
/// earlier inward-wound "dollhouse" rendering was wrong twice from a thin
/// wall slab: inside the room you saw its far skin, outside you saw the
/// near wall's inner skin — a box either way.
pub(super) fn primitive_bucket(entity: &Entity) -> Option<PrimitiveBucket> {
    if entity.alpha_primitive {
        Some(PrimitiveBucket::Alpha)
    } else if entity.suppress_primitive {
        None
    } else {
        Some(PrimitiveBucket::Opaque)
    }
}

/// A dynamic cube instance whose colour carries fractional alpha. The opaque
/// cube batch replaces the destination (its shader does not blend), so such
/// instances are held back here and drawn in the alpha pass of the same
/// shape through `DrawSceneAlpha`, after all opaque geometry, where blending
/// sees depth. All-opaque batches are unaffected: nothing is deferred.
pub(super) struct DeferredAlphaCube {
    pub(super) transform: Mat4f,
    pub(super) size: Vec3f,
    pub(super) color: Vec4f,
    pub(super) glow: f32,
    pub(super) color_adjust_ctl: Vec4f,
}

/// Settle delay before the world-settle work (receiver refresh + lightmap
/// kick) runs after an edit. A burst of mutations (a game spawning
/// platforms, a dragged kinematic) pays ONE refresh once the world has been
/// still this long — "only re-render the shadows when an object stops
/// moving" — instead of one per mutation.
pub(super) const SHADOW_SETTLE: f64 = 0.2;

/// Coalescing debounce for the settle work. Pure state machine — the caller
/// supplies the clock — so the burst behaviour is testable without threads
/// or sleeps. However many times the key moves while pending, at most one
/// rebuild fires, for the LATEST key, once it has been stable for the
/// settle window; the very first build runs immediately, because there is
/// no stale state to keep showing in its place.
#[derive(Default)]
pub(super) struct ShadowRebuildGate {
    /// The key the current chunks were built for. None = never built.
    pub(super) built: Option<(u64, u64, u64, u32)>,
    /// Latest key seen since `built`, and when it last CHANGED.
    pub(super) pending: Option<((u64, u64, u64, u32), f64)>,
}

impl ShadowRebuildGate {
    /// True when the caller should rebuild for `key` NOW. Call `mark_built`
    /// after doing so, or the gate will keep saying yes.
    pub(super) fn should_rebuild(
        &mut self,
        key: (u64, u64, u64, u32),
        now: f64,
        settle: f64,
    ) -> bool {
        if self.built == Some(key) {
            self.pending = None;
            return false;
        }
        if self.built.is_none() {
            return true;
        }
        match self.pending {
            // A hair of slack: `t + 0.2 - t` is a few ulps under 0.2 in f64,
            // and a settle that never fires is a rebuild that never comes.
            Some((k, since)) if k == key => now - since + 1.0e-9 >= settle,
            // New key (first change, or changed again mid-wait): the settle
            // clock restarts — the world is still being edited.
            _ => {
                self.pending = Some((key, now));
                false
            }
        }
    }

    pub(super) fn mark_built(&mut self, key: (u64, u64, u64, u32)) {
        self.built = Some(key);
        self.pending = None;
    }
}

/// One tile of the terrain mesh: the same triangles the whole-mesh builder
/// emitted for its cell range, regrouped so offscreen tiles skip the draw.
pub(super) struct TerrainTile {
    pub(super) min: Vec3f,
    pub(super) max: Vec3f,
    pub(super) geometry: Geometry,
    pub(super) shadow_geometry: Option<Geometry>,
}

/// One uploaded voxel chunk mesh. The vertex layout is the terrain tiles'
/// PbrVertex (the sim mesher emits it directly), so DrawSceneTerrain draws
/// both without knowing which is which.
pub(super) struct VoxelTile {
    pub(super) key: ChunkKey,
    pub(super) rev: u64,
    pub(super) min: Vec3f,
    pub(super) max: Vec3f,
    pub(super) geometry: Geometry,
    pub(super) shadow_geometry: Option<Geometry>,
}

/// Indexed patch of the smooth heightfield. Shared edges read the same
/// colour and slope from the whole field, including across tile boundaries.
/// Collision still uses the two planes of each cell.
pub(super) fn terrain_tile_data(
    terrain: &Terrain,
    materials: Option<&TerrainMaterials>,
    gx0: usize,
    gx1: usize,
    gz0: usize,
    gz1: usize,
) -> (Vec<f32>, Vec<u32>, Vec3f, Vec3f) {
    let n = terrain.cells;
    let stride = gx1 - gx0 + 1;
    let count = stride * (gz1 - gz0 + 1);
    let mut slots = vec![u32::MAX; count];
    let mut vertices = Vec::with_capacity(count * 16);
    let mut indices = Vec::with_capacity((gx1 - gx0) * (gz1 - gz0) * 6);
    let mut min = vec3f(f32::MAX, f32::MAX, f32::MAX);
    let mut max = vec3f(f32::MIN, f32::MIN, f32::MIN);
    let height = |x: usize, z: usize| terrain.heights[z * n + x];
    let mut corner = |gx: usize, gz: usize| {
        let index = &mut slots[(gz - gz0) * stride + gx - gx0];
        if *index != u32::MAX { return *index; }
        *index = (vertices.len() / 16) as u32;
        let x = terrain.origin + gx as f32 * terrain.cell_size;
        let y = height(gx, gz);
        let z = terrain.origin + gz as f32 * terrain.cell_size;
        let (left, right) = (gx.saturating_sub(1), (gx + 1).min(n - 1));
        let (back, front) = (gz.saturating_sub(1), (gz + 1).min(n - 1));
        // Central differences in the interior, one-sided at the outer rim.
        let normal = vec3f(
            (height(left, gz) - height(right, gz)) / (right - left) as f32,
            terrain.cell_size,
            (height(gx, back) - height(gx, front)) / (front - back) as f32,
        ).normalize();
        let color = terrain.colors[gz * n + gx];
        vertices.extend_from_slice(&[
            x, y, z, normal.x, normal.y, normal.z, 0.0, 0.0,
            color.x, color.y, color.z, 1.0, 1.0, 0.0, 0.0, 1.0,
        ]);
        min = vec3f(min.x.min(x), min.y.min(y), min.z.min(z));
        max = vec3f(max.x.max(x), max.y.max(y), max.z.max(z));
        *index
    };
    for gz in gz0..gz1 {
        for gx in gx0..gx1 {
            // Emit only referenced corners. Voxel holes contribute no bounds.
            if materials.is_some_and(|m| m.indices.get(gz * (n - 1) + gx) == Some(&0xFF)) {
                continue;
            }
            let a = corner(gx, gz);
            let b = corner(gx + 1, gz);
            let c = corner(gx, gz + 1);
            let d = corner(gx + 1, gz + 1);
            // Same diagonal split as Terrain::height_at, CCW seen from +y.
            indices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    (vertices, indices, min, max)
}

/// Write one [`SunLight`] into every game shader. This is the whole of the
/// T7 unification on the game side: before it, cube/terrain/skinned each
/// hardcoded their own ambient/direct split and five script blocks set the
/// light direction by hand. Skinned is applied in `draw_skinned_inner`,
/// which owns that struct.
/// Exact sRGB -> linear, per channel (the HDR lane's Rust-side decode of
/// authored colours).
pub fn srgb_to_linear(c: Vec3f) -> Vec3f {
    let f = |v: f32| {
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    vec3f(f(c.x), f(c.y), f(c.z))
}

pub(crate) fn apply_sun(cx: &Cx, draws: &mut SceneDraws, sun: &SunLight, fog_color: Vec3f) {
    // The cube family batches thousands of instances, so its sun and fog
    // colour ride in uniforms; only the direction stays per-instance (it
    // belongs to DrawCube, shared with consumers outside this crate).
    if let Some(draw) = draws.cube.as_deref_mut() {
        draw.cube.light_dir = sun.dir;
        sun.write_uniforms(cx, &mut draw.cube.draw_vars);
        draw.cube.draw_vars.set_uniform(cx, live_id!(fog_color), &[fog_color.x, fog_color.y, fog_color.z]);
    }
    if let Some(draw) = draws.alpha.as_deref_mut() {
        draw.cube.cube.light_dir = sun.dir;
        sun.write_uniforms(cx, &mut draw.cube.cube.draw_vars);
        draw.cube.cube.draw_vars.set_uniform(cx, live_id!(fog_color), &[fog_color.x, fog_color.y, fog_color.z]);
    }
    // Terrain and skinned draw one instance each, so there is nothing to
    // save by moving their sun off the instance stream.
    if let Some(draw) = draws.terrain.as_deref_mut() {
        sun.write_into(&mut draw.light_dir, &mut draw.sun_color, &mut draw.sun_sky, &mut draw.sun_ground);
    }
}

/// Does this script-configured sky take the ANALYTIC (Preetham) dome? Yes
/// while the DOME colours are the stock defaults — a script that authored
/// its own top/ground palette keeps the gradient it asked for. The horizon
/// colour is deliberately NOT part of the test: it only ever tinted the fog
/// (the village demo customises exactly that), and analytic mode derives
/// its fog from the model instead.
/// This world's analytic sky frame for `sun_dir`, when it draws one.
///
/// A world on a RUNNING clock (`clock`: its `time_of_day` has moved since
/// the realm began) always takes the analytic dome: a painted gradient
/// cannot set, dusk or go dark, and a game that painted its sky blue and
/// then ran a day cycle got a day-blue midnight. Its authored colours
/// become a TINT of the analytic day instead ([`authored_sky_tint`]): the
/// top tints the dome, the horizon tints the fog, both fading out through
/// twilight so every night is the same starry one. A painted sky under a
/// fixed hour keeps its gradient.
pub(super) fn analytic_sky_frame(world: &World, sun_dir: Vec3f, shows_environment: bool, hdr: bool, clock: bool) -> Option<crate::sky::SkyFrame> {
    world
        .sky
        .as_ref()
        .filter(|s| shows_environment && (clock || sky_wants_analytic(s)))
        .map(|sky| {
            let turbidity = if sky.turbidity.is_finite() { sky.turbidity } else { sky_turbidity() };
            let compensation = if sky.exposure_ev.is_finite() {
                2.0f32.powf(sky.exposure_ev.clamp(-12.0, 12.0))
            } else {
                1.0
            };
            let mut frame = crate::sky::preetham_frame(sun_dir, turbidity, sky_exposure() * compensation);
            if !sky_wants_analytic(sky) {
                let day = 1.0 - frame.zenith.w;
                let d = makepad_scene::SkyConfig::default();
                let top = authored_sky_tint(sky.top, d.top, day);
                let horizon = authored_sky_tint(sky.horizon, d.horizon, day);
                let gamma = |t: Vec3f| vec3f(t.x.powf(1.0 / 2.2), t.y.powf(1.0 / 2.2), t.z.powf(1.0 / 2.2));
                frame.dome_tint = if hdr { top } else { gamma(top) };
                frame.fog_linear = frame.fog_linear * horizon;
                frame.fog_rgb = frame.fog_rgb * gamma(horizon);
            }
            frame
        })
}

/// A LINEAR-light tint that moves the analytic default toward an authored
/// sky colour: the hue ratio of `authored` over the stock `default`, its
/// brightness kept within half to one and a half times, faded to neutral
/// by `day` (1 = full day, 0 = night). Bounded so an authored palette
/// colours the sky without breaking the model's sunset.
pub(super) fn authored_sky_tint(authored: Vec4f, default: Vec4f, day: f32) -> Vec3f {
    let a = srgb_to_linear(vec3f(authored.x, authored.y, authored.z));
    let b = srgb_to_linear(vec3f(default.x, default.y, default.z));
    let ratio = vec3f(a.x / b.x.max(1.0e-4), a.y / b.y.max(1.0e-4), a.z / b.z.max(1.0e-4));
    let lum = (ratio.x * 0.2126 + ratio.y * 0.7152 + ratio.z * 0.0722).max(1.0e-4);
    let hue = |v: f32| (v / lum).clamp(0.3, 2.5);
    let bright = lum.clamp(0.5, 1.5);
    let tint = vec3f(hue(ratio.x), hue(ratio.y), hue(ratio.z)) * bright;
    let day = day.clamp(0.0, 1.0);
    vec3f(1.0, 1.0, 1.0) * (1.0 - day) + tint * day
}

pub(super) fn sky_wants_analytic(sky: &makepad_scene::SkyConfig) -> bool {
    let d = makepad_scene::SkyConfig::default();
    let close = |a: Vec4f, b: Vec4f| {
        (a.x - b.x).abs() < 1.0e-3 && (a.y - b.y).abs() < 1.0e-3 && (a.z - b.z).abs() < 1.0e-3
    };
    close(sky.top, d.top) && close(sky.ground, d.ground) && close(sky.ground_bottom, d.ground_bottom)
}

/// Sky turbidity (haze), MAKEPAD_SKY_TURBIDITY overridable; 2.5 is a clear
/// day with enough aerosol for a warm horizon.
pub(super) fn sky_turbidity() -> f32 {
    static V: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MAKEPAD_SKY_TURBIDITY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2.5)
    })
}

/// Sky exposure for the Preetham tone-map (MAKEPAD_SKY_EXPOSURE); tuned so
/// the default noon matches the hand-painted dome's brightness.
pub(super) fn sky_exposure() -> f32 {
    static V: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MAKEPAD_SKY_EXPOSURE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.1)
    })
}

/// Desktop-class default; see [`Renderer::set_shadow_budget`].
/// Default bloom share of the HDR composite: a restrained glow around the
/// brightest light, not a veil over the frame.
pub(super) const DEFAULT_BLOOM: f32 = 0.04;

pub const DEFAULT_SHADOW_BUDGET: usize = 24;

/// Palette-texture width in texels. Power of two: `(i + 0.5) / width` is then
/// exact in f32, so nearest sampling at texel centres cannot land on a
/// neighbouring matrix row. 128 texels = 42 joints per row; palettes wrap
/// rows freely because the shader addresses texels by flat index.
pub(super) const JOINT_TEX_WIDTH: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorldModelLane {
    Placed,
    Attachment,
}

impl WorldModelLane {
    pub(super) fn is_dynamic(self, inst: &ModelInstance) -> bool {
        self == Self::Attachment || inst.dynamic
    }

    pub(super) fn light_key(self, slot: usize) -> u64 {
        // Top-bit namespaces are deliberately disjoint from skinned actors
        // (0x8000...) and from each other. Stable slot keys let the light
        // grid's dead-band remember an attached prop without allowing it to
        // disturb a placed car's light selection.
        match self {
            Self::Placed => 0x4000_0000_0000_0000 | slot as u64,
            Self::Attachment => 0xC000_0000_0000_0000 | slot as u64,
        }
    }
}

/// One settled bake's atlas signature, and — for every bake after the
/// first — its DIFF against that first one. Re-baking a world nothing has
/// edited must land on the same bytes; a bake that only ever grows the lit
/// set is an accumulator that was not cleared (gpu_lightmap.rs, section 1,
/// carries the measurement this instrument produced).
///
/// Driven by MAKEPAD_GPU_LM_REBAKE. macOS only: it needs a texture readback.
#[cfg(target_os = "macos")]
pub(super) fn lm_probe_report(
    k: usize,
    w: usize,
    h: usize,
    regions: usize,
    lamps: usize,
    bytes: &[u8],
    rects: &[(crate::lightmap::LmRect, bool)],
) {
    // Readback callbacks run serially on the worker pool and may use different workers.
    static REFERENCE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let mut hash = 0xcbf29ce484222325u64;
    let mut sum = [0u64; 4];
    let mut mx = [0u8; 4];
    for px in bytes.chunks_exact(4) {
        for c in 0..4 {
            hash = (hash ^ px[c] as u64).wrapping_mul(0x100000001b3);
            sum[c] += px[c] as u64;
            mx[c] = mx[c].max(px[c]);
        }
    }
    let px_count = (bytes.len() / 4).max(1) as f64;
    log!(
        "lm probe: bake {k} — {w}x{h}, {regions} regions, {lamps} lamp(s), hash {hash:016x}, \
         mean RGBA {:.3} {:.3} {:.3} {:.1}, max {:?}",
        sum[0] as f64 / px_count,
        sum[1] as f64 / px_count,
        sum[2] as f64 / px_count,
        sum[3] as f64 / px_count,
        mx
    );
    (|| {
        let Some(prev) = REFERENCE.get() else {
            let _ = REFERENCE.set(bytes.to_vec());
            return;
        };
        if prev.len() != bytes.len() {
            log!("lm probe: bake {k} — atlas resized, no diff against bake 0");
            return;
        }
        let (mut diff, mut up, mut down) = (0u64, 0u64, 0u64);
        let mut worst = 0i32;
        let mut worst_at = (0usize, 0usize, 0usize);
        let mut sum_delta = 0i64;
        for (i, (a, b)) in prev.chunks_exact(4).zip(bytes.chunks_exact(4)).enumerate() {
            let mut any = false;
            for c in 0..4 {
                let d = b[c] as i32 - a[c] as i32;
                if d != 0 {
                    any = true;
                    sum_delta += d as i64;
                    if d.abs() > worst.abs() {
                        worst = d;
                        worst_at = (i % w, i / w, c);
                    }
                }
            }
            if any {
                diff += 1;
                let sa: i32 = a[..3].iter().map(|v| *v as i32).sum();
                let sb: i32 = b[..3].iter().map(|v| *v as i32).sum();
                if sb > sa {
                    up += 1;
                } else if sb < sa {
                    down += 1;
                }
            }
        }
        let owner = rects
            .iter()
            .position(|(rc, _)| {
                worst_at.0 >= rc.x
                    && worst_at.0 < rc.x + rc.w
                    && worst_at.1 >= rc.y
                    && worst_at.1 < rc.y + rc.h
            })
            .map(|i| i as i64)
            .unwrap_or(-1);
        log!(
            "lm probe: bake {k} vs 0 — {diff} texels differ (rgb up {up}, down {down}), \
             worst delta {worst} at ({},{}) chan {} region {owner}, sum delta {sum_delta}",
            worst_at.0,
            worst_at.1,
            worst_at.2
        );
    })();
}
