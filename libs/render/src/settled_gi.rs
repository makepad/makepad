//! Settled GI: the fast-GI tracer's light frozen into a dense field of
//! ambient cubes for a settled world (`LightingMode::Settled`).
//!
//! One tracer, two storage policies. The bake places a probe at every cell
//! of a grid over the play area and runs it through fast GI's own trace and
//! relight passes (fast_gi/shaders.rs `DrawGiTrace`, `DrawGiRelight`, over
//! the same voxel clipmap), four batch rows per probe: four rotations of the
//! 64 rays, 256 per probe. `DrawGiGatherAmbientCube` then projects the rays
//! onto six cardinal cosine-squared lobes (+X -X +Y -Y +Z -Z) and writes them
//! as a 2x3 tile into the settled atlas. The first bounce pass lights the
//! rays' hits with sun, lamps and the sky; every next pass also lights them
//! with the field the last pass left, so `bounce_passes` passes carry that
//! many bounces. Amortized: each frame traces what the GI budget allows.
//!
//! The atlas is bound in the receivers' existing `gi_field` slot (no new
//! texture slot) with `gi_on` = 2 + the blend; a receiver reads the three
//! lobes facing its normal at the eight corners around it, skips a probe
//! inside geometry (A == 0) and, inside one of the four rooms nearest the
//! eye, clamps its lookup inside the room's walls so no light leaks through
//! a wall thinner than the probe spacing.
//!
//! Storage: the GPU bake keeps linear RGB in an RGBA16F atlas; the portable
//! form (`bake_blob::ProbeFieldBlob`, any device, WebGL2 without float
//! targets) is RGBA8 with RGB = sqrt(rgb / [`GI_CUBE_CEIL`]). In both, A is
//! `(1 + 254 open) / 255` for a probe and 0 for one inside geometry.
#![forbid(unsafe_code)]

use crate::bake_blob::{f16_to_f32, ProbeFieldBlob};
use crate::fast_gi::{bind_texture, DrawGiGatherAmbientCube};
use crate::quality_tier::GraphicsTier;
use makepad_draw::*;
use makepad_platform::{ReadbackError, ReadbackRequest, ReadbackTicket};
use makepad_scene::RoomBox;

/// RGB of the portable byte atlas decodes as `byte^2 * GI_CUBE_CEIL`.
pub const GI_CUBE_CEIL: f32 = 4.0;
/// The atlas edge every backend (WebGL2 included) can allocate.
pub const SETTLED_ATLAS_MAX: usize = 2048;
/// Batch rows, ray rotations, per probe.
pub const SETTLED_ROTATIONS: usize = 4;
/// Rooms a receiver can be clamped into.
pub const SETTLED_ROOMS: usize = 4;
/// The six lobes in tile order: (0,0) +X, (1,0) -X, (0,1) +Y, (1,1) -Y,
/// (0,2) +Z, (1,2) -Z.
pub const LOBE_DIRS: [[f32; 3]; 6] =
    [[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];

/// The densest field a tier holds; a denser request is coarsened.
pub fn settled_probe_cap(tier: GraphicsTier) -> usize {
    match tier {
        GraphicsTier::Low => 16_384,
        GraphicsTier::Medium => 32_768,
        GraphicsTier::High | GraphicsTier::Ultra => 65_536,
    }
}

/// The probe lattice over a play area and its slice-tiled atlas: y slices
/// side by side, `cols` to an atlas row, each slice `nx` 2x3 tiles across
/// and `nz` down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettledGrid {
    /// The first probe's centre.
    pub origin: Vec3f,
    pub spacing: f32,
    pub dims: [usize; 3],
    pub cols: usize,
}

impl SettledGrid {
    /// A grid covering `min..max` at `spacing`, coarsened until it holds at
    /// most `cap` probes and its atlas fits [`SETTLED_ATLAS_MAX`].
    pub fn plan(min: Vec3f, max: Vec3f, spacing: f32, cap: usize) -> Option<Self> {
        if !(min.is_finite() && max.is_finite() && spacing.is_finite() && spacing > 0.0) || cap == 0 {
            return None;
        }
        let extent = vec3f((max.x - min.x).max(0.0), (max.y - min.y).max(0.0), (max.z - min.z).max(0.0));
        let center = (min + max) * 0.5;
        let mut s = spacing;
        for _ in 0..256 {
            let dims = [extent.x, extent.y, extent.z].map(|e| ((e / s).ceil() as usize).max(1));
            let cols = (SETTLED_ATLAS_MAX / (dims[0] * 2)).min(dims[1]);
            let fits = cols > 0
                && dims[1].div_ceil(cols) * dims[2] * 3 <= SETTLED_ATLAS_MAX
                && dims.iter().product::<usize>() <= cap;
            if fits {
                let half = vec3f(dims[0] as f32 - 1.0, dims[1] as f32 - 1.0, dims[2] as f32 - 1.0) * (0.5 * s);
                return Some(Self { origin: center - half, spacing: s, dims, cols });
            }
            s *= 1.125;
        }
        None
    }

    pub fn count(&self) -> usize {
        self.dims.iter().product()
    }

    pub fn rows(&self) -> usize {
        self.dims[1].div_ceil(self.cols)
    }

    pub fn atlas_size(&self) -> [usize; 2] {
        [self.dims[0] * 2 * self.cols, self.dims[2] * 3 * self.rows()]
    }

    /// Probe `index` (x fastest, then z, then y) as lattice coordinates.
    pub fn coords(&self, index: usize) -> [usize; 3] {
        let [nx, _, nz] = self.dims;
        [index % nx, index / (nx * nz), (index / nx) % nz]
    }

    pub fn probe_pos(&self, c: [usize; 3]) -> Vec3f {
        self.origin + vec3f(c[0] as f32, c[1] as f32, c[2] as f32) * self.spacing
    }

    /// The atlas texel of lobe `lobe` (0..6, [`LOBE_DIRS`]) of probe `c`.
    pub fn texel(&self, c: [usize; 3], lobe: usize) -> [usize; 2] {
        let [nx, _, nz] = self.dims;
        let (col, row) = (c[1] % self.cols, c[1] / self.cols);
        [col * nx * 2 + c[0] * 2 + (lobe & 1), row * nz * 3 + c[2] * 3 + lobe / 2]
    }

    /// `gi_settled_grid`, `gi_settled_origin`, `gi_settled_atlas`.
    pub fn uniforms(&self, linear: bool) -> [[f32; 4]; 3] {
        let [w, h] = self.atlas_size();
        [
            [self.dims[0] as f32, self.dims[1] as f32, self.dims[2] as f32, self.cols as f32],
            [self.origin.x, self.origin.y, self.origin.z, self.spacing],
            [w as f32, h as f32, if linear { 1.0 } else { 0.0 }, GI_CUBE_CEIL],
        ]
    }

    /// The grid of a decoded [`ProbeFieldBlob`], if its atlas is this grid's.
    pub fn from_blob(blob: &ProbeFieldBlob) -> Option<Self> {
        let dims = blob.grid.map(|d| d as usize);
        if dims.contains(&0) || !(blob.spacing.is_finite() && blob.spacing > 0.0) || !blob.origin.iter().all(|v| v.is_finite()) {
            return None;
        }
        let cols = blob.atlas[0] as usize / (dims[0] * 2);
        let grid = Self { origin: vec3f(blob.origin[0], blob.origin[1], blob.origin[2]), spacing: blob.spacing, dims, cols };
        (cols > 0 && grid.atlas_size() == [blob.atlas[0] as usize, blob.atlas[1] as usize]).then_some(grid)
    }
}

/// One lobe as portable bytes: RGB sqrt-encoded under [`GI_CUBE_CEIL`], A
/// the open share as `1 + round(254 open)` (never 0, which is "invalid").
pub fn encode_lobe(rgb: [f32; 3], open: f32) -> [u8; 4] {
    let q = |v: f32| ((v.max(0.0) / GI_CUBE_CEIL).min(1.0).sqrt() * 255.0).round() as u8;
    let open = if open.is_finite() { open.clamp(0.0, 1.0) } else { 0.0 };
    [q(rgb[0]), q(rgb[1]), q(rgb[2]), 1 + (open * 254.0).round() as u8]
}

/// The bytes of a probe inside geometry.
pub const INVALID_LOBE: [u8; 4] = [0; 4];

/// `(rgb, open)` of a lobe, `None` for a probe inside geometry.
pub fn decode_lobe(t: [u8; 4]) -> Option<([f32; 3], f32)> {
    if t[3] == 0 {
        return None;
    }
    let d = |b: u8| {
        let v = b as f32 / 255.0;
        v * v * GI_CUBE_CEIL
    };
    Some(([d(t[0]), d(t[1]), d(t[2])], (t[3] as f32 - 1.0) / 254.0))
}

/// A texel of the GPU's linear float atlas as portable bytes.
pub fn float_lobe_to_bytes(t: [f32; 4]) -> [u8; 4] {
    if !(t[3] > 0.0) {
        return INVALID_LOBE;
    }
    let open = ((t[3] * 255.0 - 1.0) / 254.0).clamp(0.0, 1.0);
    encode_lobe([t[0], t[1], t[2]], open)
}

/// The ambient cube along unit `n`: each axis lobe facing `n` weighted by
/// the squared component. `(rgb, open)`.
pub fn ambient_cube(lobes: &[([f32; 3], f32); 6], n: Vec3f) -> [f32; 4] {
    let pick = |c: f32, pos: usize| if c >= 0.0 { lobes[pos] } else { lobes[pos + 1] };
    let mut out = [0.0; 4];
    for (c, lobe) in [(n.x, pick(n.x, 0)), (n.y, pick(n.y, 2)), (n.z, pick(n.z, 4))] {
        let w = c * c;
        for i in 0..3 {
            out[i] += lobe.0[i] * w;
        }
        out[3] += lobe.1 * w;
    }
    out
}

/// The rooms a frame clamps its receivers into: those holding the eye
/// (smallest first), the rooms their portals open into, then the nearest
/// others; at most [`SETTLED_ROOMS`].
pub fn select_rooms(rooms: &[RoomBox], eye: Vec3f) -> Vec<usize> {
    let mut holding: Vec<usize> = (0..rooms.len()).filter(|&i| rooms[i].contains(eye)).collect();
    holding.sort_by(|&a, &b| rooms[a].volume().total_cmp(&rooms[b].volume()));
    let mut out = holding.clone();
    for &i in &holding {
        for portal in &rooms[i].portals {
            if let Some(to) = portal.to_room.map(usize::from).filter(|to| *to < rooms.len()) {
                if !out.contains(&to) {
                    out.push(to);
                }
            }
        }
    }
    let distance = |r: &RoomBox| {
        let d = vec3f(
            (r.min.x - eye.x).max(eye.x - r.max.x).max(0.0),
            (r.min.y - eye.y).max(eye.y - r.max.y).max(0.0),
            (r.min.z - eye.z).max(eye.z - r.max.z).max(0.0),
        );
        d.length()
    };
    let mut rest: Vec<usize> = (0..rooms.len()).filter(|i| !out.contains(i)).collect();
    rest.sort_by(|&a, &b| distance(&rooms[a]).total_cmp(&distance(&rooms[b])));
    out.extend(rest);
    out.truncate(SETTLED_ROOMS);
    out
}

/// `gi_room_min0..3` / `gi_room_max0..3`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RoomUniforms {
    pub min: [[f32; 4]; SETTLED_ROOMS],
    pub max: [[f32; 4]; SETTLED_ROOMS],
}

impl RoomUniforms {
    pub fn new(rooms: &[RoomBox], active: &[usize]) -> Self {
        let mut u = Self::default();
        for (slot, &i) in active.iter().take(SETTLED_ROOMS).enumerate() {
            let r = &rooms[i];
            u.min[slot] = [r.min.x, r.min.y, r.min.z, r.clamp_margin];
            u.max[slot] = [r.max.x, r.max.y, r.max.z, 1.0];
        }
        u
    }

    pub fn bind(&self, cx: &Cx, dv: &mut DrawVars) {
        let mins = [live_id!(gi_room_min0), live_id!(gi_room_min1), live_id!(gi_room_min2), live_id!(gi_room_min3)];
        let maxs = [live_id!(gi_room_max0), live_id!(gi_room_max1), live_id!(gi_room_max2), live_id!(gi_room_max3)];
        for i in 0..SETTLED_ROOMS {
            dv.set_uniform(cx, mins[i], &self.min[i]);
            dv.set_uniform(cx, maxs[i], &self.max[i]);
        }
    }

    /// The boxes a receiver at `wp` is held in (fast_gi/shaders.rs
    /// `gi_settled_split`): the smallest active room holding it, inset by its
    /// margin (where its lookup may go) and whole (the probes it may read);
    /// unbounded outdoors.
    pub fn room_boxes(&self, wp: Vec3f) -> [(Vec3f, Vec3f); 2] {
        let mut best = f32::MAX;
        let open = (Vec3f::all(-1.0e6), Vec3f::all(1.0e6));
        let mut out = [open, open];
        for i in 0..SETTLED_ROOMS {
            let (mn, mx) = (self.min[i], self.max[i]);
            let inside = mx[3] > 0.5 && wp.x >= mn[0] && wp.y >= mn[1] && wp.z >= mn[2] && wp.x <= mx[0] && wp.y <= mx[1] && wp.z <= mx[2];
            if !inside {
                continue;
            }
            let size = vec3f(mx[0] - mn[0], mx[1] - mn[1], mx[2] - mn[2]);
            let volume = size.x * size.y * size.z;
            if volume < best {
                best = volume;
                let m = vec3f(mn[3].min(size.x * 0.5), mn[3].min(size.y * 0.5), mn[3].min(size.z * 0.5));
                let (lo, hi) = (vec3f(mn[0], mn[1], mn[2]), vec3f(mx[0], mx[1], mx[2]));
                out = [(lo + m, hi - m), (lo, hi)];
            }
        }
        out
    }
}

/// The receivers' settled lookup on the CPU, step for step as the shader
/// (`gi_settled_split`) does it over a byte atlas: `(bounce, open)`, or
/// `(0, 0, 0, 1)` (the receiver's own ambient) where no probe is valid.
/// Inside a room the lookup point stays off the walls and only the room's
/// own probes count: a corner across a wall thinner than the spacing
/// would otherwise still pull its light through.
pub fn sample_settled(grid: &SettledGrid, rgba8: &[u8], rooms: &RoomUniforms, wp: Vec3f, n: Vec3f) -> [f32; 4] {
    let [w, _] = grid.atlas_size();
    let [(lo, hi), (rlo, rhi)] = rooms.room_boxes(wp);
    let q = wp + n * (grid.spacing * 0.25);
    let p = vec3f(q.x.clamp(lo.x, hi.x), q.y.clamp(lo.y, hi.y), q.z.clamp(lo.z, hi.z));
    let local = (p - grid.origin) / grid.spacing;
    let base = vec3f(local.x.floor(), local.y.floor(), local.z.floor());
    let f = local - base;
    let lobe = |c: [usize; 3], l: usize| {
        let [x, y] = grid.texel(c, l);
        let o = (y * w + x) * 4;
        [rgba8[o], rgba8[o + 1], rgba8[o + 2], rgba8[o + 3]]
    };
    let lobes = [if n.x >= 0.0 { 0 } else { 1 }, if n.y >= 0.0 { 2 } else { 3 }, if n.z >= 0.0 { 4 } else { 5 }];
    let n2 = [n.x * n.x, n.y * n.y, n.z * n.z];
    let (mut sum, mut total) = ([0.0f32; 4], 0.0f32);
    for corner in 0..8 {
        let off = [corner & 1, (corner >> 1) & 1, corner >> 2];
        let cell = [base.x + off[0] as f32, base.y + off[1] as f32, base.z + off[2] as f32];
        let tw = [0, 1, 2].map(|a| if off[a] == 1 { [f.x, f.y, f.z][a] } else { 1.0 - [f.x, f.y, f.z][a] });
        let weight = tw[0] * tw[1] * tw[2];
        if !(weight > 0.0) || (0..3).any(|a| cell[a] < 0.0 || cell[a] >= grid.dims[a] as f32) {
            continue;
        }
        let c = cell.map(|v| v as usize);
        let probe = grid.probe_pos(c);
        let inside = probe.x >= rlo.x && probe.y >= rlo.y && probe.z >= rlo.z && probe.x <= rhi.x && probe.y <= rhi.y && probe.z <= rhi.z;
        let Some(first) = decode_lobe(lobe(c, lobes[0])).filter(|_| inside) else { continue };
        let to_probe = probe - wp;
        let facing = ((n.dot(to_probe) / to_probe.length().max(grid.spacing * 0.25)) * 0.5 + 0.5).clamp(0.0, 1.0).powi(2);
        let pw = weight * facing.max(0.05);
        let mut value = [0.0f32; 4];
        for (k, l) in lobes.iter().enumerate() {
            let (rgb, open) = if k == 0 { first } else { decode_lobe(lobe(c, *l)).unwrap_or(([0.0; 3], 0.0)) };
            for i in 0..3 {
                value[i] += rgb[i] * n2[k];
            }
            value[3] += open * n2[k];
        }
        for i in 0..4 {
            sum[i] += value[i] * pw;
        }
        total += pw;
    }
    if total <= 1.0e-6 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    sum.map(|v| v / total)
}

/// What a settled world asks the field for (renderer/gi.rs `update_settled_gi`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettledRequest {
    pub grid: SettledGrid,
    pub bounce_passes: u8,
    /// The identity of everything the bake reads (the grid and the passes
    /// included): a new one starts a new bake.
    pub token: u64,
    /// Bake when the token changes; a guest that streams its field never does.
    pub auto_bake: bool,
}

/// One frame's slice of the bake: probes `first..first + count` of pass
/// `pass`, written into target `write`, reading the last pass's field from
/// target `1 - write` from the second pass on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettledChunk {
    pub first: usize,
    pub count: usize,
    pub pass: u8,
    pub write: usize,
}

/// Where the bake stands: pure bookkeeping, so it is tested without a GPU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BakeSchedule {
    pub count: usize,
    pub passes: u8,
    pub pass: u8,
    pub next: usize,
}

impl BakeSchedule {
    pub fn new(count: usize, passes: u8) -> Self {
        Self { count, passes: passes.max(1), pass: 0, next: 0 }
    }

    pub fn done(&self) -> bool {
        self.pass >= self.passes
    }

    pub fn progress(&self) -> f32 {
        if self.count == 0 {
            return 1.0;
        }
        let total = self.count * self.passes as usize;
        ((self.pass as usize * self.count + self.next) as f32 / total as f32).min(1.0)
    }

    /// The next chunk of at most `max_probes`, never spanning two passes (a
    /// pass reads only the finished field of the one before).
    pub fn chunk(&self, max_probes: usize) -> Option<SettledChunk> {
        if self.done() || max_probes == 0 {
            return None;
        }
        let count = max_probes.min(self.count - self.next);
        Some(SettledChunk { first: self.next, count, pass: self.pass, write: self.pass as usize % 2 })
    }

    pub fn advance(&mut self, chunk: &SettledChunk) {
        self.next += chunk.count;
        if self.next >= self.count {
            self.next = 0;
            self.pass += 1;
        }
    }

    /// The target holding the finished field.
    pub fn result(&self) -> usize {
        (self.passes as usize - 1) % 2
    }
}

struct Published {
    texture: Texture,
    grid: SettledGrid,
    linear: bool,
    token: u64,
}

struct Bake {
    schedule: BakeSchedule,
    grid: SettledGrid,
    token: u64,
    targets: [Texture; 2],
}

/// The settled field's GPU state inside fast GI.
#[derive(Default)]
pub(crate) struct SettledGi {
    request: Option<SettledRequest>,
    bake: Option<Bake>,
    published: Option<Published>,
    pub(crate) rooms: RoomUniforms,
    rooms_key: Option<(u64, [i32; 3])>,
    pub(crate) gather: Option<DrawGiGatherAmbientCube>,
    pub(crate) stage: Option<(DrawPass, DrawList)>,
    /// The chunk last recorded and the repaint it was recorded in: it moves
    /// the bake on once a later repaint shows it was painted.
    pub(crate) recorded: Option<(u64, SettledChunk)>,
    export: Option<(ReadbackTicket, SettledGrid)>,
    retired: Vec<Texture>,
}

impl SettledGi {
    /// Ask for (or stop) a settled field. A new token restarts the bake;
    /// the field published for the old one stays bound until the new one is
    /// done, so the light never drops out while it bakes.
    pub(crate) fn set_request(&mut self, request: Option<SettledRequest>) {
        if self.request == request {
            return;
        }
        let token_changed = self.request.map(|r| r.token) != request.map(|r| r.token);
        self.request = request;
        if request.is_none() {
            self.abort_bake();
            if let Some(p) = self.published.take() {
                self.retired.push(p.texture);
            }
        } else if token_changed {
            self.abort_bake();
        }
    }

    /// Drop a bake in flight (new voxels, a new request); it starts over.
    pub(crate) fn abort_bake(&mut self) {
        self.recorded = None;
        if let Some(bake) = self.bake.take() {
            self.retired.extend(bake.targets);
        }
    }

    /// The field takes the cascades' place this frame: it is bound, or a
    /// bake for it is owed.
    pub(crate) fn active(&self) -> bool {
        self.ready() || self.wants_bake()
    }

    /// Nothing to record: the settled pass draws nothing until it records again.
    pub(crate) fn withdraw(&self, cx: &mut Cx) {
        if let Some((pass, _)) = &self.stage {
            pass.withdraw(cx);
        }
    }

    /// The bound field's token (`None`: none bound): the settled lightmap
    /// bakes again when it changes.
    pub(crate) fn published_token(&self) -> Option<u64> {
        self.published.as_ref().filter(|_| self.request.is_some()).map(|p| p.token)
    }

    /// The bound field for the settled lightmap's gather
    /// (`GpuLightmapBaker::set_bounce_field`), lit by the hemisphere
    /// `sky`/`ground`. Rooms are off there: the bake covers every region,
    /// not the eye's.
    pub(crate) fn bounce_field(&self, sky: Vec3f, ground: Vec3f) -> Option<crate::gpu_lightmap::BounceField> {
        let p = self.published.as_ref().filter(|_| self.request.is_some())?;
        let (texture, grid, linear) = (p.texture.clone(), p.grid, p.linear);
        let bind = move |cx: &Cx, dv: &mut DrawVars| {
            if !dv.can_instance() {
                return false;
            }
            dv.set_uniform(cx, live_id!(gi_on), &[3.0]);
            Self::bind_field(cx, dv, &texture, &grid, linear);
            RoomUniforms::default().bind(cx, dv);
            true
        };
        Some(crate::gpu_lightmap::BounceField { bind: std::rc::Rc::new(bind), sky, ground })
    }

    /// The current request's token: what a loaded field is adopted for.
    pub(crate) fn request_token(&self) -> Option<u64> {
        self.request.map(|r| r.token)
    }

    /// Where the voxel windows centre while the field is active: its middle.
    pub(crate) fn center(&self) -> Option<Vec3f> {
        let r = self.request.filter(|_| self.active())?;
        let g = r.grid;
        Some(g.origin + vec3f(g.dims[0] as f32 - 1.0, g.dims[1] as f32 - 1.0, g.dims[2] as f32 - 1.0) * (0.5 * g.spacing))
    }

    /// A bake is owed: the request wants auto-baking and nothing published
    /// or baking matches it.
    pub(crate) fn wants_bake(&self) -> bool {
        let Some(r) = self.request else { return false };
        r.auto_bake && self.published.as_ref().is_none_or(|p| p.token != r.token)
    }

    /// The field is (being) baked: `0..1`, 1 once published for the
    /// request; `None` without a settled request.
    pub(crate) fn progress(&self) -> Option<f32> {
        let r = self.request?;
        if self.published.as_ref().is_some_and(|p| p.token == r.token) {
            return Some(1.0);
        }
        Some(self.bake.as_ref().filter(|b| b.token == r.token).map_or(0.0, |b| b.schedule.progress()))
    }

    /// This frame's chunk, allocating the bake's targets on first use.
    pub(crate) fn next_chunk(&mut self, cx: &mut Cx, max_probes: usize) -> Option<(SettledChunk, SettledGrid)> {
        if !self.wants_bake() {
            return None;
        }
        let r = self.request?;
        if self.bake.as_ref().is_none_or(|b| b.token != r.token) {
            self.abort_bake();
            let [w, h] = r.grid.atlas_size();
            let target = |cx: &mut Cx| {
                let t = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Fixed { width: w, height: h }, initial: true });
                t.set_retained_render_target(cx, true);
                t
            };
            self.bake = Some(Bake { schedule: BakeSchedule::new(r.grid.count(), r.bounce_passes), grid: r.grid, token: r.token, targets: [target(cx), target(cx)] });
        }
        let bake = self.bake.as_ref()?;
        Some((bake.schedule.chunk(max_probes)?, bake.grid))
    }

    /// The bake's write target and, from the second pass on, the field the
    /// last pass left.
    pub(crate) fn targets(&self, chunk: &SettledChunk) -> Option<(Texture, Option<Texture>)> {
        let bake = self.bake.as_ref()?;
        let read = (chunk.pass > 0).then(|| bake.targets[1 - chunk.write].clone());
        Some((bake.targets[chunk.write].clone(), read))
    }

    /// The chunk was recorded: move on, and publish the field once its last
    /// pass is through.
    pub(crate) fn advance(&mut self, chunk: &SettledChunk) {
        let Some(bake) = self.bake.as_mut() else { return };
        bake.schedule.advance(chunk);
        if bake.schedule.done() {
            let bake = self.bake.take().unwrap();
            let result = bake.schedule.result();
            let [a, b] = bake.targets;
            let (keep, spare) = if result == 0 { (a, b) } else { (b, a) };
            self.retired.push(spare);
            if let Some(old) = self.published.replace(Published { texture: keep, grid: bake.grid, linear: true, token: bake.token }) {
                self.retired.push(old.texture);
            }
        }
    }

    /// Adopt a streamed field (a bake loaded from `probes.bin`) for `token`.
    pub(crate) fn load(&mut self, cx: &mut Cx, blob: &ProbeFieldBlob, token: u64) -> Result<(), String> {
        let grid = SettledGrid::from_blob(blob).ok_or("probes.bin: the atlas does not match its grid")?;
        let [w, h] = grid.atlas_size();
        if blob.rgba8.len() != w * h * 4 {
            return Err("probes.bin: texel count does not match the atlas".into());
        }
        let data = blob.rgba8.chunks_exact(4).map(|p| (p[3] as u32) << 24 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32).collect();
        let texture = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 { width: w, height: h, data: Some(data), updated: TextureUpdated::Full });
        if let Some(old) = self.published.replace(Published { texture, grid, linear: false, token }) {
            self.retired.push(old.texture);
        }
        if self.bake.as_ref().is_some_and(|b| b.token == token) {
            self.abort_bake();
        }
        Ok(())
    }

    /// The published field, if one matches the request.
    pub(crate) fn ready(&self) -> bool {
        self.published.is_some() && self.request.is_some()
    }

    /// Choose this frame's rooms around the eye (only when the eye changes
    /// cell or the rooms change).
    pub(crate) fn set_rooms(&mut self, rooms: &[RoomBox], rooms_rev: u64, eye: Vec3f) {
        if !eye.is_finite() {
            return;
        }
        let key = (rooms_rev, [eye.x, eye.y, eye.z].map(|v| (v * 4.0).floor() as i32));
        if self.rooms_key == Some(key) {
            return;
        }
        self.rooms_key = Some(key);
        self.rooms = RoomUniforms::new(rooms, &select_rooms(rooms, eye));
    }

    /// Bind the published field on a receiver; false when there is none.
    pub(crate) fn bind(&self, cx: &Cx, dv: &mut DrawVars, strength: f32) -> bool {
        let Some(p) = self.published.as_ref().filter(|_| self.request.is_some()) else { return false };
        dv.set_uniform(cx, live_id!(gi_on), &[2.0 + strength.clamp(0.0, 1.0)]);
        Self::bind_field(cx, dv, &p.texture, &p.grid, p.linear);
        self.rooms.bind(cx, dv);
        true
    }

    pub(crate) fn bind_field(cx: &Cx, dv: &mut DrawVars, texture: &Texture, grid: &SettledGrid, linear: bool) {
        let [g, o, a] = grid.uniforms(linear);
        dv.set_uniform(cx, live_id!(gi_settled_grid), &g);
        dv.set_uniform(cx, live_id!(gi_settled_origin), &o);
        dv.set_uniform(cx, live_id!(gi_settled_atlas), &a);
        bind_texture(cx, dv, live_id!(gi_field), texture);
    }

    /// Queue the readback of a GPU-baked field for export.
    pub(crate) fn request_export(&mut self, cx: &mut Cx) -> Result<(), ReadbackError> {
        let p = self.published.as_ref().ok_or(ReadbackError::NotRendered)?;
        if !p.linear {
            return Err(ReadbackError::UnsupportedFormat);
        }
        let ticket = p.texture.read_back(cx, ReadbackRequest { next_render: false })?;
        self.export = Some((ticket, p.grid));
        Ok(())
    }

    /// The exported field once its readback lands: the portable byte form.
    pub(crate) fn poll_export(&mut self, cx: &mut Cx) -> Option<Result<ProbeFieldBlob, ReadbackError>> {
        let (ticket, grid) = self.export?;
        let result = cx.try_take_texture_readbacks_for(&[ticket]).into_iter().next()?;
        self.export = None;
        let bytes = match result.data {
            Ok(bytes) => bytes,
            Err(e) => return Some(Err(e)),
        };
        let [w, h] = grid.atlas_size();
        if result.width != w || result.height != h || bytes.len() != w * h * 8 {
            return Some(Err(ReadbackError::InvalidSize));
        }
        let rgba8 = bytes
            .chunks_exact(8)
            .flat_map(|t| {
                let half = |i: usize| f16_to_f32(u16::from_le_bytes([t[2 * i], t[2 * i + 1]]));
                float_lobe_to_bytes([half(0), half(1), half(2), half(3)])
            })
            .collect();
        Some(Ok(ProbeFieldBlob {
            grid: grid.dims.map(|d| d as u32),
            origin: [grid.origin.x, grid.origin.y, grid.origin.z],
            spacing: grid.spacing,
            atlas: [w as u32, h as u32],
            rgba8,
        }))
    }

    /// Everything goes (a replaced GPU device: the field lived only there).
    pub(crate) fn release(&mut self) {
        self.abort_bake();
        if let Some(p) = self.published.take() {
            self.retired.push(p.texture);
        }
        self.stage = None;
        self.gather = None;
    }

    pub(crate) fn take_retired(&mut self) -> std::vec::Drain<'_, Texture> {
        self.retired.drain(..)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lobe(rgb: f32, open: f32) -> [u8; 4] {
        encode_lobe([rgb, rgb, rgb], open)
    }

    #[test]
    fn a_lobe_round_trips_and_a_solid_probe_is_the_zero_sentinel() {
        for open in [0.0, 1.0 / 254.0, 0.5, 1.0] {
            for rgb in [0.0, 0.01, 0.25, 1.0, 3.9] {
                let (back, o) = decode_lobe(encode_lobe([rgb, rgb * 0.5, 0.0], open)).unwrap();
                assert!((o - open).abs() <= 0.5 / 254.0, "open {open} -> {o}");
                // sqrt encoding: the step at v is about 2 sqrt(v * ceil) / 255.
                let tol = 2.0 * (rgb * GI_CUBE_CEIL).sqrt() / 255.0 + 1.0e-4;
                assert!((back[0] - rgb).abs() <= tol, "{rgb} -> {}", back[0]);
            }
        }
        assert_eq!(encode_lobe([0.0; 3], 0.0)[3], 1, "a valid black, closed probe is still valid");
        assert_eq!(decode_lobe(INVALID_LOBE), None);
        assert_eq!(encode_lobe([9.0, f32::NAN, -1.0], f32::NAN), [255, 0, 0, 1], "out of range clamps");
        assert_eq!(float_lobe_to_bytes([1.0, 1.0, 1.0, 0.0]), INVALID_LOBE);
        assert_eq!(float_lobe_to_bytes([1.0, 0.0, 0.0, (1.0 + 127.0) / 255.0])[3], 128);
        // Dark interiors keep their steps: the first byte above black is
        // far below a linear byte's 1/255 of the ceiling.
        let first = decode_lobe([1, 1, 1, 1]).unwrap().0[0];
        assert!(first < GI_CUBE_CEIL / 255.0 / 100.0);
    }

    #[test]
    fn a_grid_plans_inside_the_atlas_and_the_tier_cap() {
        let g = SettledGrid::plan(vec3f(0.0, 0.0, 0.0), vec3f(32.0, 8.0, 32.0), 0.35, 65_536).unwrap();
        let [w, h] = g.atlas_size();
        assert!(g.count() <= 65_536 && w <= SETTLED_ATLAS_MAX && h <= SETTLED_ATLAS_MAX, "{g:?} {w}x{h}");
        assert!(g.spacing >= 0.35 && g.spacing < 0.6, "coarsened only as far as needed: {}", g.spacing);
        assert!(g.dims[0] as f32 * g.spacing >= 32.0 - 1e-3 && g.dims[1] as f32 * g.spacing >= 8.0 - 1e-3);
        let low = SettledGrid::plan(vec3f(0.0, 0.0, 0.0), vec3f(32.0, 8.0, 32.0), 0.35, settled_probe_cap(GraphicsTier::Low)).unwrap();
        assert!(low.count() <= 16_384 && low.spacing > g.spacing);
        assert!(SettledGrid::plan(vec3f(0.0, 0.0, 0.0), vec3f(f32::NAN, 1.0, 1.0), 0.35, 100).is_none());
        // Every probe's six texels are its own.
        let small = SettledGrid::plan(vec3f(0.0, 0.0, 0.0), vec3f(3.0, 5.0, 2.0), 1.0, 1000).unwrap();
        let mut seen = std::collections::HashSet::new();
        for i in 0..small.count() {
            let c = small.coords(i);
            assert_eq!(c[0] + small.dims[0] * (c[2] + small.dims[2] * c[1]), i);
            for l in 0..6 {
                let t = small.texel(c, l);
                assert!(t[0] < small.atlas_size()[0] && t[1] < small.atlas_size()[1]);
                assert!(seen.insert(t), "texel {t:?} shared");
            }
        }
        assert_eq!(seen.len(), small.count() * 6);
    }

    #[test]
    fn the_ambient_cube_reads_the_lobes_facing_the_normal() {
        let mut lobes = [([0.0; 3], 0.0); 6];
        lobes[0] = ([1.0, 0.0, 0.0], 0.0);
        lobes[2] = ([0.0, 1.0, 0.0], 1.0);
        lobes[3] = ([0.0, 0.0, 1.0], 0.0);
        assert_eq!(ambient_cube(&lobes, vec3f(1.0, 0.0, 0.0)), [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(ambient_cube(&lobes, vec3f(0.0, 1.0, 0.0)), [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(ambient_cube(&lobes, vec3f(0.0, -1.0, 0.0)), [0.0, 0.0, 1.0, 0.0]);
        let d = (0.5f32).sqrt();
        let mix = ambient_cube(&lobes, vec3f(d, d, 0.0));
        assert!((mix[0] - 0.5).abs() < 1e-6 && (mix[1] - 0.5).abs() < 1e-6 && (mix[3] - 0.5).abs() < 1e-6);
    }

    /// A field of two rooms side by side through a wall thinner than the
    /// probe spacing: the right room lit bright, the left one dark. Without
    /// rooms the left receiver by the wall reads the bright probes across
    /// it; clamped into its room it reads only its own.
    #[test]
    fn rooms_stop_light_leaking_through_a_thin_wall_and_solid_probes_are_skipped() {
        let grid = SettledGrid::plan(vec3f(0.0, 0.0, 0.0), vec3f(8.0, 2.0, 2.0), 1.0, 1000).unwrap();
        let [w, h] = grid.atlas_size();
        let mut atlas = vec![0u8; w * h * 4];
        for i in 0..grid.count() {
            let c = grid.coords(i);
            let bright = grid.probe_pos(c).x > 4.0;
            for l in 0..6 {
                let [x, y] = grid.texel(c, l);
                atlas[(y * w + x) * 4..][..4].copy_from_slice(&lobe(if bright { 2.0 } else { 0.0 }, 0.0));
            }
        }
        let wall_side = vec3f(3.95, 1.0, 1.0);
        let n = vec3f(1.0, 0.0, 0.0);
        let leaky = sample_settled(&grid, &atlas, &RoomUniforms::default(), wall_side, n);
        assert!(leaky[0] > 0.5, "without rooms the wall leaks: {leaky:?}");
        let rooms = [
            RoomBox::new("dark", vec3f(0.0, 0.0, 0.0), vec3f(3.95, 2.0, 2.0)),
            RoomBox::new("bright", vec3f(4.05, 0.0, 0.0), vec3f(8.0, 2.0, 2.0)),
        ];
        let u = RoomUniforms::new(&rooms, &select_rooms(&rooms, vec3f(2.0, 1.0, 1.0)));
        let clamped = sample_settled(&grid, &atlas, &u, wall_side, n);
        assert!(clamped[0] < 0.01, "clamped into its room the receiver stays dark: {clamped:?}");
        let across = sample_settled(&grid, &atlas, &u, vec3f(6.0, 1.0, 1.0), n);
        assert!((across[0] - 2.0).abs() < 0.1, "the bright room reads its own light: {across:?}");
        // Mark every bright probe solid: receivers on that side fall back to
        // their own ambient instead of reading black.
        for i in 0..grid.count() {
            let c = grid.coords(i);
            if grid.probe_pos(c).x > 4.0 {
                for l in 0..6 {
                    let [x, y] = grid.texel(c, l);
                    atlas[(y * w + x) * 4..][..4].copy_from_slice(&INVALID_LOBE);
                }
            }
        }
        assert_eq!(sample_settled(&grid, &atlas, &RoomUniforms::default(), vec3f(7.0, 1.0, 1.0), n), [0.0, 0.0, 0.0, 1.0]);
        let edge = sample_settled(&grid, &atlas, &RoomUniforms::default(), vec3f(4.2, 1.0, 1.0), n);
        assert!(edge[0] < 0.01 && edge[3] < 0.01, "only the valid dark probes count: {edge:?}");
    }

    #[test]
    fn rooms_are_chosen_holding_the_eye_then_through_portals_then_nearest() {
        let mut rooms = vec![
            RoomBox::new("hall", vec3f(0.0, 0.0, 0.0), vec3f(20.0, 5.0, 20.0)),
            RoomBox::new("closet", vec3f(1.0, 0.0, 1.0), vec3f(3.0, 3.0, 3.0)),
            RoomBox::new("far", vec3f(100.0, 0.0, 0.0), vec3f(104.0, 3.0, 4.0)),
            RoomBox::new("near", vec3f(21.0, 0.0, 0.0), vec3f(25.0, 3.0, 4.0)),
            RoomBox::new("annex", vec3f(-30.0, 0.0, 0.0), vec3f(-25.0, 3.0, 4.0)),
            RoomBox::new("next", vec3f(40.0, 0.0, 0.0), vec3f(44.0, 3.0, 4.0)),
        ];
        rooms[1].portals.push(makepad_scene::RoomPortal { to_room: Some(2), ..Default::default() });
        assert_eq!(select_rooms(&rooms, vec3f(2.0, 1.0, 2.0)), vec![1, 0, 2, 3]);
        assert_eq!(select_rooms(&rooms, vec3f(10.0, 1.0, 10.0)), vec![0, 1, 3, 5], "then the nearest");
        let u = RoomUniforms::new(&rooms, &[1, 0]);
        assert_eq!(u.min[0], [1.0, 0.0, 1.0, 0.15]);
        assert_eq!((u.max[0][3], u.max[1][3], u.max[2][3]), (1.0, 1.0, 0.0));
        let [(lo, _), (whole, _)] = u.room_boxes(vec3f(2.0, 1.0, 2.0));
        assert_eq!((lo, whole), (vec3f(1.15, 0.15, 1.15), vec3f(1.0, 0.0, 1.0)), "the smallest holding room wins");
    }

    #[test]
    fn the_bake_schedule_runs_every_probe_through_every_pass_and_ping_pongs() {
        let mut s = BakeSchedule::new(10, 2);
        let mut seen = Vec::new();
        while let Some(chunk) = s.chunk(4) {
            assert!(chunk.first + chunk.count <= 10);
            seen.push((chunk.pass, chunk.first, chunk.count, chunk.write));
            s.advance(&chunk);
        }
        assert_eq!(seen, vec![(0, 0, 4, 0), (0, 4, 4, 0), (0, 8, 2, 0), (1, 0, 4, 1), (1, 4, 4, 1), (1, 8, 2, 1)]);
        assert!(s.done() && s.progress() == 1.0 && s.result() == 1);
        let mut one = BakeSchedule::new(3, 1);
        assert_eq!(one.progress(), 0.0);
        one.advance(&one.chunk(2).unwrap());
        assert!((one.progress() - 2.0 / 3.0).abs() < 1e-6);
        assert_eq!(one.chunk(0), None);
        assert_eq!(BakeSchedule::new(3, 1).result(), 0);
    }

    #[test]
    fn a_request_bakes_once_per_token_and_keeps_the_old_field_until_the_new_one_lands() {
        let grid = SettledGrid::plan(vec3f(0.0, 0.0, 0.0), vec3f(2.0, 2.0, 2.0), 1.0, 100).unwrap();
        let mut gi = SettledGi::default();
        assert_eq!(gi.progress(), None);
        let request = SettledRequest { grid, bounce_passes: 2, token: 7, auto_bake: true };
        gi.set_request(Some(request));
        assert!(gi.wants_bake());
        assert_eq!(gi.progress(), Some(0.0));
        gi.set_request(Some(SettledRequest { auto_bake: false, ..request }));
        assert!(!gi.wants_bake(), "a guest never bakes");
        gi.set_request(None);
        assert_eq!(gi.progress(), None);
    }
}
