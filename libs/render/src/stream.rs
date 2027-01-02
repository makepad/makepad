//! World streaming: a large static world as CHUNKS and HLOD CELLS that load
//! and unload around the viewer, built off the UI thread, drawn with
//! distance LOD, dithered crossfades and a coarse occlusion pass.
//!
//! The renderer knows nothing about what a chunk IS. A host hands it a
//! [`TileSource`] — a city, a forest, a terrain — which answers geometry
//! questions on worker threads:
//!
//! - every chunk has two meshes: NEAR (full detail) and PROXY (a few
//!   hundred triangles whose silhouette matches the near mesh);
//! - chunks are grouped into CELLS, each with one merged HLOD mesh that is
//!   always resident (the skyline you see from across the river);
//! - chunks carry instanced PROPS (repeated models drawn as one instanced
//!   draw per kind, each kind with its own draw distance) and OCCLUDER
//!   boxes for the occlusion raster;
//! - the source may add MOVERS each frame (ambient traffic).
//!
//! This file is the device-free half: the trait, the mesh payload, the
//! per-frame SELECTION (which piece draws, with which dither window), the
//! load/unload policy, and the occlusion raster. The GPU half — workers,
//! uploads, the draw lane, shadow casters — is `renderer/stream_draw.rs`.
//!
//! Law (AGENTS.md): no bound here fails. Upload budgets, worker queues,
//! occluder counts and the memory budget only ever make detail arrive
//! LATER or FARTHER — the cell HLOD is always the fallback, so a slow disk,
//! a slow machine or a huge world shows a coarser skyline, never a hole.

use makepad_draw::*;
use std::sync::Arc;

/// One draw layer of a streamed mesh: packed `MODEL_VERTEX_FLOATS`
/// vertices, triangle indices and the albedo it samples. Textures are
/// shared `Arc`s — every chunk of a city names the same dozen images, and
/// the renderer's content-keyed cache uploads each once.
#[derive(Clone)]
pub struct StreamLayer {
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    pub texture: Arc<crate::material_surface::PreparedTexture>,
    /// A tiling detail overlay (mean-grey, multiplied 2x) and its UV scale:
    /// close-up texel density without a bigger albedo.
    pub detail: Option<(Arc<crate::material_surface::PreparedTexture>, [f32; 2])>,
    /// Renders into the sun's shadow cascades (walls and roofs do; the
    /// ground a shadow falls on does not).
    pub casts: bool,
    /// How the layer shades in the streamed lane (`DrawSceneCity`).
    pub material: StreamMaterial,
}

/// The streamed lane's surface model. `orm` is a per-texel map sampled on
/// the albedo's UVs; what its channels mean depends on `kind`:
///
/// | kind | R | G | B |
/// |---|---|---|---|
/// | `Plain` | instance-tint weight | roughness | metallic |
/// | `Facade` / `Glass` | glass coverage | roughness | frame metallic, or on glass the reflectance (F0 = 0.04..0.5) |
/// | `Paint` | instance-tint weight | base roughness | metallic flake (under a clear coat) |
/// | `Emissive` | instance-tint weight | daytime emission | night emission |
///
/// `Facade` glass shows a room behind each window (interior mapping), plain
/// `Glass` shows its albedo behind the reflection. `None` for `orm` is a
/// white map.
#[derive(Clone, Default)]
pub struct StreamMaterial {
    pub kind: StreamSurface,
    pub orm: Option<Arc<crate::material_surface::PreparedTexture>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamSurface {
    #[default]
    Plain,
    Facade,
    Glass,
    Paint,
    Emissive,
}

impl StreamSurface {
    /// The code `DrawSceneCity` reads (passed in the layer's metallic slot).
    pub fn code(self) -> f32 {
        match self { StreamSurface::Plain => 0.0, StreamSurface::Facade => 1.0, StreamSurface::Glass => 2.0, StreamSurface::Paint => 3.0, StreamSurface::Emissive => 4.0 }
    }
}

#[derive(Clone)]
pub struct StreamMesh {
    pub layers: Vec<StreamLayer>,
    pub min: Vec3f,
    pub max: Vec3f,
}

impl StreamMesh {
    pub fn triangles(&self) -> usize { self.layers.iter().map(|l| l.indices.len() / 3).sum() }
    /// Geometry bytes (textures are shared and counted once, elsewhere).
    pub fn geometry_bytes(&self) -> usize { self.layers.iter().map(|l| (l.vertices.len() + l.indices.len()) * 4).sum() }
}

/// Pack one vertex in the model lanes' layout (`model.rs`): position,
/// octahedral normal, f16 uv, unorm8 colour (alpha = ambient occlusion),
/// and a neutral AO-atlas uv.
pub fn pack_vertex(out: &mut Vec<f32>, p: [f32; 3], n: [f32; 3], uv: [f32; 2], c: [f32; 4]) {
    let (ox, oy) = crate::skin::oct_encode(vec3f(n[0], n[1], n[2]));
    out.extend_from_slice(&[
        p[0], p[1], p[2],
        makepad_draw::pack_pair_f16(ox, oy),
        makepad_draw::pack_pair_f16(uv[0], uv[1]),
        makepad_draw::pack_unorm8x4(c[0], c[1], c[2], c[3]),
        crate::model::pack_ao_uv(0.0, 0.0),
    ]);
}

/// A piece of the world a worker builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamPiece {
    Near(u32),
    Proxy(u32),
    Cell(u32),
    Prop(u16),
}

/// One instanced prop: which kind, where, and its tint (rgb) — alpha is
/// ignored and replaced by the draw's dither window.
#[derive(Clone, Copy, Debug)]
pub struct StreamProp {
    pub kind: u16,
    pub transform: Mat4f,
    pub tint: Vec4f,
}

/// What a streamed world provides. Every method is called from worker
/// threads or once at registration; none may block on the UI thread.
pub trait TileSource: Send + Sync {
    fn chunk_count(&self) -> usize;
    fn chunk_bounds(&self, chunk: usize) -> (Vec3f, Vec3f);
    fn cell_count(&self) -> usize;
    fn cell_bounds(&self, cell: usize) -> (Vec3f, Vec3f);
    fn cell_chunks(&self, cell: usize) -> Vec<u32>;
    /// Number of instanced prop kinds, and how far each draws.
    fn prop_kinds(&self) -> usize;
    fn prop_draw_distance(&self, kind: usize) -> f32;
    fn chunk_props(&self, chunk: usize, out: &mut Vec<StreamProp>);
    /// Big, solid, axis-aligned boxes: what the occlusion raster draws.
    fn chunk_occluders(&self, chunk: usize, out: &mut Vec<(Vec3f, Vec3f)>);
    /// A light a prop kind carries after dark (street lamps): its offset in
    /// the prop's frame, colour, and mount height. None for most kinds.
    fn prop_light(&self, _kind: usize) -> Option<(Vec3f, Vec3f, f32)> { None }
    /// Per-frame moving instances (ambient traffic) near `eye` at `time`.
    fn movers(&self, _time: f64, _eye: Vec3f, _radius: f32, _out: &mut Vec<StreamProp>) {}
    /// A forward light a MOVER kind carries after dark (headlights): offset
    /// and direction in the mover's frame, and colour. None for most kinds.
    fn mover_light(&self, _kind: usize) -> Option<(Vec3f, Vec3f, Vec3f)> { None }
    /// How strongly a mover kind's light shines given the night factor
    /// (0 day .. 1 night). Headlights: only after dark (the default). A
    /// room's lamps and its window light follow the time of day.
    fn mover_light_level(&self, _kind: usize, night: f32) -> f32 { night }
    /// Build one piece (worker thread).
    fn build(&self, piece: StreamPiece) -> Result<StreamMesh, String>;
}

/// Distances (metres) and budgets for one streamed world.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamSettings {
    /// Near meshes draw inside this distance (chunk AABB to eye)...
    pub near: f32,
    /// ...crossfading to the proxy over this band.
    pub near_fade: f32,
    /// Chunk-level pieces (near or proxy) draw inside this distance; beyond
    /// it the cell HLOD takes the whole cell.
    pub chunks: f32,
    pub cell_fade: f32,
    /// Load a little before a piece is needed; unload well after.
    pub load_margin: f32,
    pub unload_margin: f32,
    /// Seconds of camera motion to look ahead when prioritising loads.
    pub lookahead: f32,
    /// Bytes uploaded per frame (at least one piece always lands).
    pub upload_bytes_per_frame: usize,
    /// Resident geometry budget. Over it, the farthest near meshes are
    /// evicted (they draw as proxies) — detail degrades, nothing fails.
    pub resident_bytes: usize,
    /// Occlusion: draw occluders from chunks within this distance.
    pub occluder_range: f32,
    pub occlusion: bool,
    /// Draw the cell HLOD only (the "before" of every A/B).
    pub hlod: bool,
    pub dither: bool,
}

impl Default for StreamSettings {
    fn default() -> Self {
        StreamSettings {
            near: 300.0, near_fade: 40.0, chunks: 1100.0, cell_fade: 120.0,
            load_margin: 120.0, unload_margin: 320.0, lookahead: 1.2,
            upload_bytes_per_frame: 24 << 20, resident_bytes: 1536 << 20,
            occluder_range: 600.0, occlusion: true, hlod: true, dither: true,
        }
    }
}

/// Distance from `p` to the box (0 inside).
pub fn aabb_distance(min: Vec3f, max: Vec3f, p: Vec3f) -> f32 {
    let dx = (min.x - p.x).max(0.0).max(p.x - max.x);
    let dy = (min.y - p.y).max(0.0).max(p.y - max.y);
    let dz = (min.z - p.z).max(0.0).max(p.z - max.z);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// A dither WINDOW `[lo, hi)` over a per-pixel noise in [0, 1): a pixel
/// shows when its noise falls inside. Complementary windows of the pieces
/// of one crossfade tile the unit interval, so every pixel shows exactly
/// one of them — no double-draw, no hole, no alpha sorting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dither { pub lo: f32, pub hi: f32 }
impl Dither {
    pub const FULL: Dither = Dither { lo: 0.0, hi: 1.0 };
    pub fn is_empty(self) -> bool { self.hi - self.lo < 1.0 / 255.0 }
    pub fn is_full(self) -> bool { self.lo <= 0.0 && self.hi >= 1.0 }
    /// Shader encoding in `color_adjust_ctl.w`: 0 = no dither, else
    /// `1 + lo8 * 256 + hi8`.
    pub fn encode(self) -> f32 {
        if self.is_full() { return 0.0; }
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round();
        1.0 + q(self.lo) * 256.0 + q(self.hi)
    }
}

fn ramp(d: f32, edge: f32, band: f32) -> f32 {
    // 0 well inside `edge`, 1 well beyond, linear across `band`.
    if band <= 0.0 { return if d < edge { 0.0 } else { 1.0 }; }
    ((d - (edge - band * 0.5)) / band).clamp(0.0, 1.0)
}

/// What one frame draws: pieces with their dither windows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    /// (chunk, near?, window)
    pub chunks: Vec<(u32, bool, Dither)>,
    /// (cell, window)
    pub cells: Vec<(u32, Dither)>,
}

/// Residency as the selection sees it.
pub trait Residency {
    fn near(&self, chunk: usize) -> bool;
    fn proxy(&self, chunk: usize) -> bool;
    fn cell(&self, cell: usize) -> bool;
}

/// Pick the pieces to draw. Per cell: far → its HLOD; near → its chunks
/// (each near or proxy by distance); in the band between → both, with
/// nested complementary windows. A cell switches to chunks only when every
/// chunk of it has SOMETHING resident; otherwise the HLOD stays — the rule
/// that makes streaming holes impossible.
pub fn select(
    s: &StreamSettings,
    eye: Vec3f,
    chunk_bounds: &[(Vec3f, Vec3f)],
    cells: &[(Vec3f, Vec3f, Vec<u32>)],
    res: &dyn Residency,
    out: &mut Selection,
) {
    out.chunks.clear();
    out.cells.clear();
    for (ci, (cmin, cmax, children)) in cells.iter().enumerate() {
        let dc = aabb_distance(*cmin, *cmax, eye);
        let ready = children.iter().all(|&k| res.near(k as usize) || res.proxy(k as usize));
        // u: how much of the cell is HLOD (1 = all of it).
        let mut u = if s.hlod { ramp(dc, s.chunks, s.cell_fade) } else { 0.0 };
        if !ready { u = 1.0; }
        if !res.cell(ci) {
            // No HLOD yet: children draw whatever they have.
            u = 0.0;
        }
        if u > 0.0 {
            let w = if s.dither { Dither { lo: 1.0 - u, hi: 1.0 } } else { Dither::FULL };
            if u >= 1.0 || !s.dither || !w.is_empty() { out.cells.push((ci as u32, if u >= 1.0 { Dither::FULL } else { w })); }
            if u >= 1.0 || !s.dither { continue; }
        }
        let keep = 1.0 - u;
        for &k in children {
            let ki = k as usize;
            let (lo, hi) = chunk_bounds[ki];
            let d = aabb_distance(lo, hi, eye);
            let (has_near, has_proxy) = (res.near(ki), res.proxy(ki));
            // t: how much of the chunk is proxy.
            let mut t = ramp(d, s.near, s.near_fade);
            if !has_near { t = 1.0; }
            if !has_proxy { t = 0.0; }
            if !has_near && !has_proxy { continue; }
            if !s.dither {
                out.chunks.push((k, t < 0.5, Dither::FULL));
                continue;
            }
            let split = keep * (1.0 - t);
            let near_w = Dither { lo: 0.0, hi: split };
            let proxy_w = Dither { lo: split, hi: keep };
            if !near_w.is_empty() { out.chunks.push((k, true, if near_w.is_full() { Dither::FULL } else { near_w })); }
            if !proxy_w.is_empty() { out.chunks.push((k, false, if proxy_w.is_full() { Dither::FULL } else { proxy_w })); }
        }
    }
}

/// What should be resident, by priority (nearest first). A chunk's near
/// mesh is wanted inside `near + load_margin` of any focus, its proxy
/// inside `chunks + load_margin`; every cell always.
pub fn wanted(s: &StreamSettings, foci: &[Vec3f], chunk_bounds: &[(Vec3f, Vec3f)], cells: &[(Vec3f, Vec3f, Vec<u32>)], out: &mut Vec<(f32, StreamPiece)>) {
    out.clear();
    let dist = |lo: Vec3f, hi: Vec3f| foci.iter().map(|f| aabb_distance(lo, hi, *f)).fold(f32::MAX, f32::min);
    for (i, (lo, hi, _)) in cells.iter().enumerate() {
        // Cells first at equal distance: they are the no-hole fallback.
        out.push((dist(*lo, *hi) * 0.25, StreamPiece::Cell(i as u32)));
    }
    for (i, (lo, hi)) in chunk_bounds.iter().enumerate() {
        let d = dist(*lo, *hi);
        if d < s.chunks + s.load_margin { out.push((d * 0.5, StreamPiece::Proxy(i as u32))); }
        if d < s.near + s.load_margin { out.push((d, StreamPiece::Near(i as u32))); }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
}

/// Should a resident piece go? Only well outside the load radius
/// (hysteresis), and never a cell.
pub fn evictable(s: &StreamSettings, foci: &[Vec3f], bounds: (Vec3f, Vec3f), piece: StreamPiece) -> bool {
    let d = foci.iter().map(|f| aabb_distance(bounds.0, bounds.1, *f)).fold(f32::MAX, f32::min);
    match piece {
        StreamPiece::Near(_) => d > s.near + s.unload_margin,
        StreamPiece::Proxy(_) => d > s.chunks + s.unload_margin,
        StreamPiece::Cell(_) | StreamPiece::Prop(_) => false,
    }
}

// ── occlusion raster ────────────────────────────────────────────────────

/// A coarse software depth buffer of the nearest big occluders (building
/// boxes, walls), and a conservative hi-Z test for boxes behind them.
///
/// Every pixel holds one over the FARTHEST view depth (clip w) an occluder
/// has inside it, and only pixels an occluder covers whole are written: a
/// pixel is ten or so of the picture's, and whatever shows past a wall's
/// edge shows in a pixel the wall does not fill. Uncovered pixels stay 0. A
/// box is hidden only when every pixel of its screen rect holds an occluder
/// nearer than the box's nearest corner: 8×8 tile minima answer whole tiles
/// at once, edge tiles are read pixel by pixel. Missed occluders only ever
/// keep things visible.
pub struct OcclusionRaster {
    pub width: usize,
    pub height: usize,
    /// One over the depth; 0 where nothing covers the pixel.
    depth: Vec<f32>,
    tiles: Vec<f32>,
    clip: Mat4f,
    eye: Vec3f,
    /// Faces drawn since [`Self::begin`].
    pub occluders: usize,
}

const OCC_TILE: usize = 8;
const OCC_NEAR_W: f32 = 0.25;
/// A tested box grows by this many raster pixels each way: over twice the
/// sub-pixel offset a temporal resolve moves the drawn camera by.
const OCC_MARGIN: f32 = 0.25;
/// ...and stands this much nearer, so nothing hides behind its own surface.
const OCC_BIAS: f32 = 1.0005;

/// A linear function over the raster: `x * px + y * py + c`.
#[derive(Clone, Copy, Default)]
struct Slope { x: f64, y: f64, c: f64 }

impl Slope {
    /// The least value inside the pixel whose corner is given, as a
    /// function of that corner.
    fn least(self) -> Self { Self { c: self.c + self.x.min(0.0) + self.y.min(0.0), ..self } }
    fn at(self, x: f64, y: f64) -> f64 { self.x * x + self.y * y + self.c }
}

/// One flat convex occluder on screen, with nothing clipped: the edges and
/// the depth come from homogeneous coordinates, which hold behind the eye.
#[derive(Clone, Copy)]
pub struct ScreenQuad {
    corners: [[f64; 3]; 4],
    /// Inside where all are >= 0; edge `i` runs from corner `i` to the next.
    edges: [Slope; 4],
    /// One over the view depth.
    iw: Slope,
    /// Clip z over w: drawn within 0..1 only.
    zw: Slope,
}

impl Default for OcclusionRaster {
    fn default() -> Self { Self::new(192, 112) }
}

impl OcclusionRaster {
    pub fn new(width: usize, height: usize) -> Self {
        let (w, h) = (width.max(OCC_TILE), height.max(OCC_TILE));
        OcclusionRaster {
            width: w, height: h, depth: vec![0.0; w * h],
            tiles: vec![0.0; w.div_ceil(OCC_TILE) * h.div_ceil(OCC_TILE)],
            clip: Mat4f::identity(), eye: Vec3f::default(), occluders: 0,
        }
    }

    pub fn begin(&mut self, clip: &Mat4f, eye: Vec3f) {
        self.clip = *clip;
        self.eye = eye;
        if self.occluders != 0 { self.depth.fill(0.0); }
        self.occluders = 0;
    }

    fn to_clip(&self, p: Vec3f) -> Vec4f { self.clip.transform_vec4(vec4(p.x, p.y, p.z, 1.0)) }

    /// Rasterize one solid box: only its camera-facing faces (at most
    /// three), the back ones can never be nearest.
    pub fn add_box(&mut self, min: Vec3f, max: Vec3f) {
        let c = |i: usize| vec3f(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        );
        // Faces as corner loops, each with the test that the eye is on its
        // outer side.
        const FACES: [[usize; 4]; 6] = [[0, 1, 3, 2], [4, 5, 7, 6], [0, 1, 5, 4], [2, 3, 7, 6], [0, 2, 6, 4], [1, 3, 7, 5]];
        let e = self.eye;
        let facing = [e.z < min.z, e.z > max.z, e.y < min.y, e.y > max.y, e.x < min.x, e.x > max.x];
        let mut seen = [(FACES[0], None); 3];
        let mut n = 0;
        for (face, front) in FACES.iter().zip(facing) {
            if !front { continue; }
            seen[n] = (*face, self.add_quad(&face.map(c)));
            n += 1;
        }
        // The faces meet without a gap: the pixels astride a shared edge,
        // and those around a corner all three share, are covered too.
        let shared = |a: &[usize; 4], b: &[usize; 4]| {
            let of = |q: &[usize; 4], i: usize| (q[i].min(q[(i + 1) % 4]), q[i].max(q[(i + 1) % 4]));
            (0..4).find_map(|i| (0..4).find(|&j| of(a, i) == of(b, j)).map(|j| (i, j)))
        };
        for a in 0..n {
            for b in a + 1..n {
                let (Some(qa), Some(qb), Some((i, j))) = (seen[a].1, seen[b].1, shared(&seen[a].0, &seen[b].0)) else { continue };
                self.add_seam(&qa, i, &qb, j);
            }
        }
        if let [(fa, Some(a)), (fb, Some(b)), (fc, Some(c))] = &seen {
            if let Some(at) = fa.iter().position(|i| fb.contains(i) && fc.contains(i)) {
                let corner = a.corners[at];
                let mut edges = [Slope::default(); 6];
                let mut k = 0;
                for (q, face, others) in [(a, fa, [fb, fc]), (b, fb, [fa, fc]), (c, fc, [fa, fb])] {
                    for i in 0..4 {
                        if others.iter().any(|o| o.contains(&face[i]) && o.contains(&face[(i + 1) % 4])) { continue; }
                        edges[k] = q.edges[i];
                        k += 1;
                    }
                }
                // The six are the box's outline: inside them any pixel will
                // do, and near the corner two seams may both miss one.
                if k == 6 { self.fill(&edges, &[*a, *b, *c], &[corner], 8.0); }
            }
        }
    }

    /// One flat convex face, its corners in order. `None` when it stands on
    /// edge to the eye or wholly behind it, and covers nothing.
    pub fn add_quad(&mut self, corners: &[Vec3f; 4]) -> Option<ScreenQuad> {
        let quad = self.screen_quad(corners)?;
        self.fill(&quad.edges, &[quad], &quad.corners, 0.0);
        self.occluders += 1;
        Some(quad)
    }

    /// The pixels astride the edge two faces share (`i` of `a`, `j` of `b`):
    /// each lies partly in one and partly in the other, so neither writes
    /// it. A point inside all their OTHER edges is in the face on its side.
    pub fn add_seam(&mut self, a: &ScreenQuad, i: usize, b: &ScreenQuad, j: usize) {
        let edges: [Slope; 6] = std::array::from_fn(|k| {
            if k < 3 { a.edges[(i + 1 + k) % 4] } else { b.edges[(j + 1 + k - 3) % 4] }
        });
        self.fill(&edges, &[*a, *b], &[a.corners[i], a.corners[(i + 1) % 4]], 1.0);
    }

    fn screen_quad(&self, corners: &[Vec3f; 4]) -> Option<ScreenQuad> {
        let (w, h) = (self.width as f64, self.height as f64);
        let clip = corners.map(|p| self.to_clip(p));
        if clip.iter().all(|c| c.w < OCC_NEAR_W) { return None; }
        // Raster coordinates times w.
        let p = clip.map(|c| [(c.x as f64 + c.w as f64) * 0.5 * w, (c.w as f64 - c.y as f64) * 0.5 * h, c.w as f64]);
        let cross = |a: [f64; 3], b: [f64; 3]| Slope { x: a[1] * b[2] - a[2] * b[1], y: a[2] * b[0] - a[0] * b[2], c: a[0] * b[1] - a[1] * b[0] };
        let along = |s: Slope, v: [f64; 3]| s.x * v[0] + s.y * v[1] + s.c * v[2];
        // The corners span the face's plane through the eye: what is linear
        // over the face is linear over the screen (the last corner lies in
        // the plane of the other three).
        let (bc, ca, ab) = (cross(p[1], p[2]), cross(p[2], p[0]), cross(p[0], p[1]));
        let det = along(ab, p[2]);
        let size = p[..3].iter().map(|v| v.iter().fold(0.0f64, |m, c| m.max(c.abs()))).product::<f64>();
        if !det.is_finite() || det.abs() <= size * 1.0e-7 { return None; }
        let over = |v: [f64; 3]| {
            let of = |f: fn(&Slope) -> f64| (f(&bc) * v[0] + f(&ca) * v[1] + f(&ab) * v[2]) / det;
            Slope { x: of(|s| s.x), y: of(|s| s.y), c: of(|s| s.c) }
        };
        let edges = std::array::from_fn(|i| {
            let e = cross(p[i], p[(i + 1) % 4]);
            // Unit normals: an edge value is a distance in pixels.
            let scale = det.signum() / (e.x * e.x + e.y * e.y).sqrt().max(1.0e-12);
            Slope { x: e.x * scale, y: e.y * scale, c: e.c * scale }
        });
        Some(ScreenQuad { corners: p, edges, iw: over([1.0; 3]), zw: over([clip[0].z as f64, clip[1].z as f64, clip[2].z as f64]) })
    }

    /// Write the pixels that lie wholly inside `edges`, at the farthest any
    /// of `faces` is in each. Only the rect around `around` (grown by `grow`)
    /// is visited.
    fn fill(&mut self, edges: &[Slope], faces: &[ScreenQuad], around: &[[f64; 3]], grow: f64) {
        let (w, h) = (self.width as f64, self.height as f64);
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0.0f64, 0.0f64);
        for v in around {
            if v[2] < OCC_NEAR_W as f64 {
                // Past the near plane the projection flips: any pixel may do.
                (x0, y0, x1, y1) = (0.0, 0.0, w, h);
                break;
            }
            let (x, y) = (v[0] / v[2], v[1] / v[2]);
            (x0, x1, y0, y1) = (x0.min(x - grow), x1.max(x + grow), y0.min(y - grow), y1.max(y + grow));
        }
        let (x0, x1) = (x0.max(0.0).floor(), x1.min(w).ceil());
        let (y0, y1) = (y0.max(0.0).floor(), y1.min(h).ceil());
        if !(x1 > x0 && y1 > y0) { return; }
        // What a pixel must satisfy: inside each edge, and drawn there (past
        // the near plane, short of the far one, before the eye).
        let mut limits = [Slope::default(); 16];
        let mut n = 0;
        let mut limit = |s: Slope| { limits[n] = s.least(); n += 1; };
        for &e in edges { limit(Slope { c: e.c - 1.0e-3, ..e }); }
        for f in faces {
            limit(f.zw);
            limit(Slope { x: -f.zw.x, y: -f.zw.y, c: 1.0 - f.zw.c });
            limit(f.iw);
        }
        let limits = &limits[..n];
        let far: [Slope; 3] = std::array::from_fn(|i| faces.get(i).unwrap_or(&faces[0]).iw.least());
        for y in y0 as usize..y1 as usize {
            let (mut lo, mut hi) = (x0, x1 - 1.0);
            for l in limits {
                let c = l.y * y as f64 + l.c;
                if l.x > 0.0 { lo = lo.max(-c / l.x); } else if l.x < 0.0 { hi = hi.min(-c / l.x); } else if c < 0.0 { hi = -1.0; }
            }
            let (lo, hi) = (lo.ceil(), hi.floor());
            if !(hi >= lo) { continue; }
            let row = y * self.width;
            let span = &mut self.depth[row + lo as usize..=row + hi as usize];
            let first: [f32; 3] = std::array::from_fn(|i| far[i].at(lo, y as f64) as f32);
            let step: [f32; 3] = std::array::from_fn(|i| far[i].x as f32);
            if faces.len() == 1 {
                for (k, slot) in span.iter_mut().enumerate() { *slot = slot.max(first[0] + step[0] * k as f32); }
            } else {
                for (k, slot) in span.iter_mut().enumerate() {
                    let at = |i: usize| first[i] + step[i] * k as f32;
                    *slot = slot.max(at(0).min(at(1)).min(at(2)));
                }
            }
        }
    }

    /// Build the tile minima after the last occluder.
    pub fn finish(&mut self) {
        if self.occluders == 0 { return; }
        let tw = self.width.div_ceil(OCC_TILE);
        self.tiles.fill(f32::INFINITY);
        for (y, row) in self.depth.chunks_exact(self.width).enumerate() {
            let tiles = &mut self.tiles[y / OCC_TILE * tw..][..tw];
            for (tile, run) in tiles.iter_mut().zip(row.chunks(OCC_TILE)) {
                *tile = run.iter().fold(*tile, |m, v| m.min(*v));
            }
        }
    }

    /// True when the box is certainly hidden behind the rasterized occluders.
    pub fn occluded(&self, min: Vec3f, max: Vec3f) -> bool {
        self.hides((min + max) * 0.5, [vec3f((max.x - min.x) * 0.5, 0.0, 0.0), vec3f(0.0, (max.y - min.y) * 0.5, 0.0), vec3f(0.0, 0.0, (max.z - min.z) * 0.5)], 1.0)
    }

    /// [`Self::occluded`] for the model-space box under `transform`, drawn at
    /// `depth` times its true depth (1 for as it stands, 0 for never hidden).
    pub fn occluded_obb(&self, min: Vec3f, max: Vec3f, transform: &Mat4f, depth: f32) -> bool {
        let half = (max - min) * 0.5;
        let t = &transform.v;
        let axis = |k: usize, s: f32| vec3f(t[k] * s, t[k + 1] * s, t[k + 2] * s);
        self.hides(transform.transform_vec4(((min + max) * 0.5).to_vec4()).to_vec3f(), [axis(0, half.x), axis(4, half.y), axis(8, half.z)], depth)
    }

    /// The box (or sheared box) of all points within `half` axes of `centre`.
    fn hides(&self, centre: Vec3f, half: [Vec3f; 3], depth: f32) -> bool {
        if self.occluders == 0 { return false; }
        let c = self.to_clip(centre);
        let axes = half.map(|h| self.clip.transform_vec4(vec4(h.x, h.y, h.z, 0.0)));
        let near = c.w - axes[0].w.abs() - axes[1].w.abs() - axes[2].w.abs();
        // Reaches the near plane: never hidden. (Not a number: neither.)
        if !(near >= OCC_NEAR_W && depth > 0.0) { return false; }
        let (w, h) = (self.width as f32, self.height as f32);
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for i in 0..8 {
            let s = |k: usize| if i >> k & 1 == 0 { -1.0f32 } else { 1.0 };
            let p = c + axes[0] * s(0) + axes[1] * s(1) + axes[2] * s(2);
            let iw = 1.0 / p.w;
            let (sx, sy) = ((p.x * iw * 0.5 + 0.5) * w, (0.5 - p.y * iw * 0.5) * h);
            x0 = x0.min(sx); x1 = x1.max(sx); y0 = y0.min(sy); y1 = y1.max(sy);
        }
        (x0, y0, x1, y1) = (x0 - OCC_MARGIN, y0 - OCC_MARGIN, x1 + OCC_MARGIN, y1 + OCC_MARGIN);
        // Off screen entirely is the frustum's call, not ours.
        if !(x1 >= 0.0 && y1 >= 0.0 && x0 < w && y0 < h) { return false; }
        // Pixel rect, clamped to the screen.
        let (px0, py0) = (x0.max(0.0) as usize, y0.max(0.0) as usize);
        let (px1, py1) = (x1.min(w - 1.0) as usize, y1.min(h - 1.0) as usize);
        let behind = OCC_BIAS / (near * depth);
        let tw = self.width.div_ceil(OCC_TILE);
        for ty in py0 / OCC_TILE..=py1 / OCC_TILE {
            for tx in px0 / OCC_TILE..=px1 / OCC_TILE {
                // Whole tile inside the rect: its minimum decides. A tile
                // the rect only clips is tested pixel by pixel, so the
                // uncovered half of an edge tile cannot veto a hidden box.
                if self.tiles[ty * tw + tx] > behind { continue; }
                let (ax, bx) = ((tx * OCC_TILE).max(px0), ((tx + 1) * OCC_TILE - 1).min(px1));
                let (ay, by) = ((ty * OCC_TILE).max(py0), ((ty + 1) * OCC_TILE - 1).min(py1));
                for y in ay..=by {
                    if self.depth[y * self.width + ax..=y * self.width + bx].iter().any(|d| *d <= behind) { return false; }
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct All(bool, bool, bool);
    impl Residency for All {
        fn near(&self, _: usize) -> bool { self.0 }
        fn proxy(&self, _: usize) -> bool { self.1 }
        fn cell(&self, _: usize) -> bool { self.2 }
    }

    fn grid() -> (Vec<(Vec3f, Vec3f)>, Vec<(Vec3f, Vec3f, Vec<u32>)>) {
        // 8x1 chunks of 128 m in two cells of 4.
        let chunks: Vec<(Vec3f, Vec3f)> = (0..8).map(|i| (vec3f(i as f32 * 128.0, 0.0, 0.0), vec3f((i + 1) as f32 * 128.0, 50.0, 128.0))).collect();
        let cells = vec![
            (vec3f(0.0, 0.0, 0.0), vec3f(512.0, 50.0, 128.0), vec![0, 1, 2, 3]),
            (vec3f(512.0, 0.0, 0.0), vec3f(1024.0, 50.0, 128.0), vec![4, 5, 6, 7]),
        ];
        (chunks, cells)
    }

    #[test]
    fn windows_tile_the_unit_interval_for_every_distance() {
        let (chunks, cells) = grid();
        let s = StreamSettings { near: 200.0, near_fade: 60.0, chunks: 500.0, cell_fade: 100.0, ..Default::default() };
        let mut sel = Selection::default();
        for x in (-900..1900).step_by(7) {
            select(&s, vec3f(x as f32, 10.0, 64.0), &chunks, &cells, &All(true, true, true), &mut sel);
            for (ci, (_, _, kids)) in cells.iter().enumerate() {
                let cell_w: f32 = sel.cells.iter().filter(|(c, _)| *c as usize == ci).map(|(_, w)| w.hi - w.lo).sum();
                for k in kids {
                    let kw: f32 = sel.chunks.iter().filter(|(c, _, _)| c == k).map(|(_, _, w)| w.hi - w.lo).sum();
                    assert!((cell_w + kw - 1.0).abs() < 1e-4, "x {x} cell {ci} chunk {k}: {cell_w} + {kw}");
                }
            }
        }
    }

    #[test]
    fn a_cell_holds_its_hlod_until_every_chunk_has_something() {
        let (chunks, cells) = grid();
        let s = StreamSettings::default();
        let mut sel = Selection::default();
        select(&s, vec3f(10.0, 2.0, 60.0), &chunks, &cells, &All(false, false, true), &mut sel);
        assert!(sel.chunks.is_empty());
        assert_eq!(sel.cells.len(), 2);
        assert!(sel.cells.iter().all(|(_, w)| w.is_full()));
        // Nothing resident at all draws nothing and does not panic.
        select(&s, vec3f(10.0, 2.0, 60.0), &chunks, &cells, &All(false, false, false), &mut sel);
        assert!(sel.chunks.is_empty() && sel.cells.is_empty());
    }

    #[test]
    fn wanted_puts_cells_and_nearby_detail_first() {
        let (chunks, cells) = grid();
        let s = StreamSettings { near: 150.0, load_margin: 50.0, chunks: 400.0, ..Default::default() };
        let mut w = Vec::new();
        wanted(&s, &[vec3f(0.0, 2.0, 64.0)], &chunks, &cells, &mut w);
        assert!(matches!(w[0].1, StreamPiece::Cell(0) | StreamPiece::Proxy(0) | StreamPiece::Near(0)));
        assert!(w.iter().any(|(_, p)| *p == StreamPiece::Near(1)));
        assert!(!w.iter().any(|(_, p)| *p == StreamPiece::Near(4)));
        assert!(w.iter().filter(|(_, p)| matches!(p, StreamPiece::Cell(_))).count() == 2);
        assert!(evictable(&s, &[vec3f(5000.0, 0.0, 0.0)], chunks[0], StreamPiece::Near(0)));
        assert!(!evictable(&s, &[vec3f(5000.0, 0.0, 0.0)], cells[0].0.min_max(), StreamPiece::Cell(0)));
    }

    trait MinMax { fn min_max(&self) -> (Vec3f, Vec3f); }
    impl MinMax for Vec3f { fn min_max(&self) -> (Vec3f, Vec3f) { (*self, *self) } }

    #[test]
    fn dither_encoding_round_trips_in_the_shader_convention() {
        let d = Dither { lo: 0.25, hi: 0.75 };
        let v = d.encode() - 1.0;
        let lo = (v / 256.0).floor();
        let hi = v - lo * 256.0;
        assert!((lo / 255.0 - 0.25).abs() < 0.003 && (hi / 255.0 - 0.75).abs() < 0.003);
        assert_eq!(Dither::FULL.encode(), 0.0);
    }

    fn look(eye: Vec3f, target: Vec3f) -> Mat4f {
        let view = Mat4f::look_at(eye, target, vec3f(0.0, 1.0, 0.0));
        let proj = Mat4f::perspective(60.0, 16.0 / 9.0, 0.5, 5000.0);
        Mat4f::mul(&proj, &view)
    }

    #[test]
    fn a_wall_hides_what_stands_behind_it_and_nothing_else() {
        let mut r = OcclusionRaster::default();
        r.begin(&look(vec3f(0.0, 2.0, 0.0), vec3f(0.0, 2.0, -100.0)), vec3f(0.0, 2.0, 0.0));
        // A 200 m wide, 20 m tall wall 60 m ahead (its top 17 degrees up,
        // inside the 30 degree half field of view).
        r.add_box(vec3f(-100.0, 0.0, -62.0), vec3f(100.0, 20.0, -60.0));
        r.finish();
        assert!(r.occluded(vec3f(-10.0, 0.0, -200.0), vec3f(10.0, 40.0, -180.0)), "box behind the wall");
        assert!(!r.occluded(vec3f(-10.0, 0.0, -20.0), vec3f(10.0, 40.0, -10.0)), "box in front of the wall");
        assert!(!r.occluded(vec3f(-10.0, 0.0, -200.0), vec3f(10.0, 120.0, -180.0)), "a tower rising above the wall");
        // A wall running past the camera (clipped at the near plane) still occludes.
        let mut r = OcclusionRaster::default();
        r.begin(&look(vec3f(0.0, 2.0, 0.0), vec3f(-100.0, 2.0, -100.0)), vec3f(0.0, 2.0, 0.0));
        r.add_box(vec3f(-5.0, 0.0, -500.0), vec3f(-4.0, 300.0, 500.0));
        r.finish();
        assert!(r.occluded(vec3f(-60.0, 0.0, -60.0), vec3f(-40.0, 20.0, -40.0)));
    }

    /// Against the exact answer: rays through a dense grid of a box's own
    /// points must all meet an occluder first whenever the raster calls it
    /// hidden, whatever the eye and wherever the walls cut the near plane.
    #[test]
    fn a_box_called_hidden_never_shows_a_point() {
        let mut seed = 0x9e37_79b9u32;
        let mut rnd = |lo: f32, hi: f32| { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; lo + (hi - lo) * (seed as f32 / u32::MAX as f32) };
        let mut r = OcclusionRaster::default();
        let (mut hidden, mut shown) = (0, 0);
        for _ in 0..60 {
            let eye = vec3f(rnd(-20.0, 20.0), rnd(1.0, 60.0), rnd(-20.0, 20.0));
            let clip = look(eye, eye + vec3f(rnd(-1.0, 1.0), rnd(-0.6, 0.3), rnd(-1.0, 1.0)));
            let walls: Vec<(Vec3f, Vec3f)> = (0..10).map(|_| {
                let at = vec3f(rnd(-60.0, 60.0), 0.0, rnd(-60.0, 60.0));
                (at, at + vec3f(rnd(0.5, 50.0), rnd(5.0, 70.0), rnd(0.5, 50.0)))
            }).filter(|(lo, hi)| aabb_distance(*lo, *hi, eye) > 0.0).collect();
            r.begin(&clip, eye);
            for (lo, hi) in &walls { r.add_box(*lo, *hi); }
            r.finish();
            for _ in 0..40 {
                let lo = vec3f(rnd(-250.0, 250.0), rnd(0.0, 30.0), rnd(-250.0, 250.0));
                let hi = lo + vec3f(rnd(0.2, 25.0), rnd(0.2, 40.0), rnd(0.2, 25.0));
                if !r.occluded(lo, hi) { shown += 1; continue; }
                hidden += 1;
                for i in 0..125 {
                    let f = |k: i32| k as f32 * 0.25;
                    let p = lo + vec3f((hi.x - lo.x) * f(i % 5), (hi.y - lo.y) * f(i / 5 % 5), (hi.z - lo.z) * f(i / 25));
                    let c = clip.transform_vec4(p.to_vec4());
                    if c.x.abs() > c.w || c.y.abs() > c.w { continue; }
                    let d = p - eye;
                    let blocked = walls.iter().any(|(a, b)| {
                        let (mut t0, mut t1) = (0.0f32, 1.0f32);
                        for (o, d, a, b) in [(eye.x, d.x, a.x, b.x), (eye.y, d.y, a.y, b.y), (eye.z, d.z, a.z, b.z)] {
                            let (s, e) = ((a - o) / d, (b - o) / d);
                            (t0, t1) = (t0.max(s.min(e)), t1.min(s.max(e)));
                        }
                        t0 <= t1
                    });
                    assert!(blocked, "eye {eye:?} sees {p:?} of {lo:?}..{hi:?}");
                }
            }
        }
        assert!(hidden > 200 && shown > 200, "{hidden} hidden, {shown} shown");
    }

    #[test]
    fn what_peeks_out_or_reaches_the_eye_is_never_hidden() {
        let eye = vec3f(0.0, 2.0, 0.0);
        let clip = look(eye, vec3f(0.0, 2.0, -100.0));
        let mut r = OcclusionRaster::default();
        r.begin(&clip, eye);
        r.add_box(vec3f(-20.0, 0.0, -80.0), vec3f(20.0, 60.0, -60.0));
        r.finish();
        // The wall's right edge is at x = 20 / 60 of the depth: at 120 m, 40 m.
        let behind = |x: f32| (vec3f(x - 4.0, 0.0, -124.0), vec3f(x, 8.0, -120.0));
        let (lo, hi) = behind(37.0);
        assert!(r.occluded(lo, hi) && r.occluded_obb(lo, hi, &Mat4f::identity(), 1.0));
        // 5 cm past the edge: a small part of one raster pixel.
        let (lo, hi) = behind(40.05);
        assert!(!r.occluded(lo, hi) && !r.occluded_obb(lo, hi, &Mat4f::identity(), 1.0));
        // Around the eye, across the near plane, and behind the camera.
        assert!(!r.occluded(vec3f(-1.0, 0.0, -200.0), vec3f(1.0, 4.0, 1.0)));
        assert!(!r.occluded(vec3f(-1.0, 0.0, -200.0), vec3f(1.0, 4.0, -0.1)));
        assert!(!r.occluded(vec3f(-5.0, 0.0, 100.0), vec3f(5.0, 5.0, 110.0)));
        // The wall itself, and what touches its face.
        assert!(!r.occluded(vec3f(-20.0, 0.0, -80.0), vec3f(20.0, 60.0, -60.0)));
        assert!(!r.occluded(vec3f(-2.0, 0.0, -61.0), vec3f(2.0, 4.0, -60.0)));
        // A wall wholly behind the camera, or past the near plane, hides nothing.
        r.begin(&clip, eye);
        r.add_box(vec3f(-90.0, -90.0, 60.0), vec3f(90.0, 90.0, 62.0));
        r.add_quad(&[vec3f(-9.0, -9.0, -0.3), vec3f(9.0, -9.0, -0.3), vec3f(9.0, 9.0, -0.3), vec3f(-9.0, 9.0, -0.3)]);
        r.finish();
        assert!(!r.occluded(vec3f(-5.0, 0.0, -110.0), vec3f(5.0, 5.0, -100.0)));
        assert!(!r.occluded(vec3f(-5.0, 0.0, 100.0), vec3f(5.0, 5.0, 110.0)));
    }

    /// Two faces of a tower meet on screen: what stands across the corner is
    /// hidden, and an open gap between two walls hides nothing seen through it.
    #[test]
    fn a_corner_has_no_crack_and_a_gap_stays_open() {
        let eye = vec3f(0.0, 40.0, 0.0);
        let mut r = OcclusionRaster::new(768, 448);
        r.begin(&look(eye, vec3f(0.0, 10.0, -100.0)), eye);
        // Its near corner points at the eye, its roof below it: three faces.
        r.add_box(vec3f(3.0, 0.0, -90.0), vec3f(40.0, 30.0, -50.0));
        r.add_box(vec3f(-40.0, 0.0, -90.0), vec3f(-3.0, 30.0, -50.0));
        r.finish();
        assert!(r.occluded(vec3f(4.5, 1.0, -88.0), vec3f(30.0, 27.0, -80.0)), "astride the edges of three faces");
        assert!(!r.occluded(vec3f(-20.0, 0.0, -130.0), vec3f(20.0, 5.0, -120.0)), "through the gap");
        r.add_box(vec3f(-3.0, 0.0, -90.0), vec3f(-0.05, 30.0, -50.0));
        r.add_box(vec3f(0.05, 0.0, -90.0), vec3f(3.0, 30.0, -50.0));
        r.finish();
        assert!(!r.occluded(vec3f(-20.0, 0.0, -130.0), vec3f(20.0, 5.0, -120.0)), "through ten centimetres of it");
    }
}
