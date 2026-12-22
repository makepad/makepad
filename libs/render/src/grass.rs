//! GPU grass: blades grown in the vertex stage from a ground field.
//!
//! A [`GrassField`] is two rasters over the level (1 m texels by default):
//! the ground height the blades stand on, and per texel a DENSITY (0..1,
//! from the terrain's paint masks and the road bands the level marks as
//! grass) plus a DRYNESS that mixes the lush and dry blade colours. The
//! level builds it off the frame (libs/gen `level::grass`), ships it as the
//! bytes of [`GrassField::encode`], and the host hands it to
//! [`crate::renderer::Renderer::set_grass`].
//!
//! Drawing it costs no per-blade CPU work at all. The CPU walks the square
//! patches (PATCH metres) in reach, block by block, drops the ones outside
//! the frustum or with no grass in them, and adds ONE instance per patch;
//! a patch's blades are a fixed geometry (random roots in the unit square,
//! sorted by a keep threshold) that the vertex shader places on the field:
//! height from the height raster, density test against the cover raster,
//! clumps, colour, lean and the world wind.
//!
//! The screen sets the density, not a radius in metres ([`GrassLod`]): out
//! to `full` metres every blade grows, where a blade of the authored width
//! is the tier's `pixels` wide on screen; past it the kept fraction falls
//! with the square of the distance and the kept blades widen to keep the
//! cover, so the blade count follows the image's resolution. LEVELS
//! geometries (every blade, then a half, a quarter, an eighth and a
//! sixteenth, with fewer segments each) are prefixes of one sorted list:
//! a patch draws the smallest that holds every blade it can keep, so a
//! level change never changes the picture, and a blade that the shader
//! starts to keep grows out of the ground instead of appearing. The
//! farthest blades sink into the ground, and the terrain's paint carries
//! the meadow on as a carpet in the blades' colour and light
//! (shaders/splat.rs `grass_carpet`, under the blades from 40 % of the
//! reach, all of the cover from 80 %).
//!
//! Flowers are grown the same way (`level.grass({flowers: [...]})`): a
//! third raster channel, BLOOM, says where they grow (the level builds it
//! from lush, flat ground in drifts), and a patch that blooms draws one
//! more instance, from flower geometries that are prefixes of one sorted
//! list like the blades': a thin stem ending in a six-petal head that the
//! vertex shader places, bends and lights as it does a blade. Their own
//! screen density ([`GrassLod::flowers`]) follows the heads' size; past
//! the last heads the terrain's carpet carries the bloom's colour on.
//!
//! The shader (DrawSceneGrass) is DrawScenePbr's sibling: the same lane
//! binding (sun, fog, cascades, clustered lights), no discard (the blades
//! are opaque geometry, so a tile GPU keeps its hidden-surface removal), and
//! two of the PBR lane's texture slots the blades do not use carry the
//! rasters (slot 0 height, slot 1 cover): the model shaders are at the
//! texture-slot limit.

use makepad_draw::makepad_platform::*;

/// Patch side in metres (one instance each).
pub const PATCH: f32 = 2.0;
/// Blade width per square metre of ground at density 1, metres: narrow
/// blades grow more thickly, so `density` means how much of the ground
/// they cover (5 cm blades: 400 per square metre, a carpet that hides the
/// ground between its tufts at walking distance).
const COVER_PER_M2: f32 = 20.0;
/// The kept-blade prefixes: every blade, a half, a quarter, an eighth and
/// a sixteenth, each with fewer segments per blade.
pub(crate) const LEVELS: usize = 5;
const SEGMENTS: [usize; LEVELS] = [5, 4, 3, 2, 1];
/// The most segments of a turf blade: short and down between the others,
/// it needs no fine bend.
const TURF_SEGMENTS: usize = 2;
/// Patches per block side: the CPU tests a block before its patches.
const BLOCK: usize = 8;
/// Where the farthest blades end, in `GrassLod::full`s.
const REACH: f32 = 3.0;
/// The widest a thinned blade grows, in authored widths (the shader's
/// `grass_lod.z`): past it the cover thins and the carpet takes over.
pub(crate) const WIDTH_CAP: f32 = 4.0;
/// The meadow starts to thin at this share of the distance where a blade is the
/// tier's `pixels` wide: its turf and its widening blades close it from there.
const THIN_FROM: f32 = 0.8;
/// The short turf between the taller blades grows up to this many times as
/// thick as the cover (the shader's `thick`), so thin cover still closes out
/// to `GrassLod::full`; by twice that the terrain's carpet does it alone.
pub(crate) const TURF_COVER: f32 = 1.6;

/// A blade's kind from its shape and yaw randoms, 0..1: under a half it is
/// turf, past nine tenths a stalk (the shader's `kin`).
fn kin(shape: f32, yaw: f32) -> f32 {
    (shape * 17.31 + yaw * 5.77).fract()
}
/// How far the shader may move a root toward its clump's centre, metres:
/// the slack around a patch's roots.
pub(crate) const ROOT_SLACK: f32 = 0.4;
/// The kinds of flower a field may grow (the shader's uniform layout).
pub const MAX_FLOWER_KINDS: usize = 4;
/// Stem segments of a flower in each level.
const FLOWER_SEGMENTS: [usize; LEVELS] = [2, 2, 1, 1, 1];
/// Petals of a flower's head.
pub(crate) const PETALS: usize = 6;
/// The widest a thinned flower's head grows, in its own sizes (the
/// shader's `grass_flower_lod.z`).
pub(crate) const HEAD_CAP: f32 = 2.0;
/// The flowers reach at most this many of the blades' radii: past the
/// blades they stand over the carpet, and the carpet takes their colour on.
const FLOWER_RADIUS: f32 = 1.5;

/// Blade look and reach, authored by `level.grass`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrassBlades {
    /// Metres, before the per-blade 0.55..1.25 variation.
    pub height: f32,
    /// Base width in metres (the blade tapers to a point).
    pub width: f32,
    /// Multiplies the blade count (1 = COVER_PER_M2 / width at full cover).
    pub density: f32,
    /// The farthest the blades reach, metres (the screen may end them
    /// nearer: [`GrassLod`]).
    pub radius: f32,
    /// 0..1 sway.
    pub wind: f32,
    /// sRGB of a lush and of a dry blade (mixed by the raster).
    pub lush: [f32; 3],
    pub dry: [f32; 3],
}

/// A flower a field grows (`level.grass({flowers: [...]})`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlowerKind {
    /// sRGB of its petals and of its eye (the head's centre).
    pub color: [f32; 3],
    pub eye: [f32; 3],
    /// Flowers per square metre where the bloom is full.
    pub density: f32,
    /// Stem metres, before the per-flower 0.8..1.2 variation.
    pub height: f32,
    /// Head diameter, metres.
    pub size: f32,
    /// 0: flat petals, 1: a deep bowl.
    pub cup: f32,
}

impl Default for GrassBlades {
    fn default() -> Self {
        Self { height: 0.32, width: 0.05, density: 1.0, radius: 42.0, wind: 0.5, lush: [0.30, 0.45, 0.16], dry: [0.55, 0.53, 0.30] }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GrassField {
    /// World x, z of texel (0, 0)'s corner.
    pub origin: [f32; 2],
    pub cell: f32,
    pub nx: usize,
    pub nz: usize,
    /// Ground height per texel (row-major, z rows).
    pub height: Vec<f32>,
    /// Per texel: density, dryness and bloom (0..255; the flowers' share
    /// of the ground), and a spare byte.
    pub cover: Vec<[u8; 4]>,
    pub blades: GrassBlades,
    /// At most MAX_FLOWER_KINDS; none: no flowers.
    pub flowers: Vec<FlowerKind>,
}

const MAGIC: &[u8; 8] = b"MPGRASS2";
/// Floats per flower kind in the product bytes.
const KIND_FLOATS: usize = 10;

impl GrassField {
    pub fn cover_at(&self, x: f32, z: f32) -> Option<[u8; 4]> {
        let (ix, iz) = (((x - self.origin[0]) / self.cell).floor(), ((z - self.origin[1]) / self.cell).floor());
        if ix < 0.0 || iz < 0.0 || ix as usize >= self.nx || iz as usize >= self.nz { return None; }
        self.cover.get(iz as usize * self.nx + ix as usize).copied()
    }

    /// The level product's bytes: a fixed little-endian layout.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(100 + self.flowers.len() * KIND_FLOATS * 4 + self.height.len() * 8);
        out.extend_from_slice(MAGIC);
        for v in [self.nx as u32, self.nz as u32] { out.extend_from_slice(&v.to_le_bytes()); }
        let b = &self.blades;
        let floats = [self.origin[0], self.origin[1], self.cell, b.height, b.width, b.density, b.radius, b.wind,
            b.lush[0], b.lush[1], b.lush[2], b.dry[0], b.dry[1], b.dry[2]];
        for f in floats { out.extend_from_slice(&f.to_le_bytes()); }
        out.extend_from_slice(&(self.flowers.len() as u32).to_le_bytes());
        for k in &self.flowers {
            let floats = [k.color[0], k.color[1], k.color[2], k.eye[0], k.eye[1], k.eye[2], k.density, k.height, k.size, k.cup];
            for f in floats { out.extend_from_slice(&f.to_le_bytes()); }
        }
        for h in &self.height { out.extend_from_slice(&h.to_le_bytes()); }
        for c in &self.cover { out.extend_from_slice(c); }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 16 + 14 * 4 + 4 || &bytes[..8] != MAGIC { return Err("grass field: not a grass product".into()); }
        let u = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let f = |at: usize| f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let (nx, nz) = (u(8), u(12));
        let n = nx.checked_mul(nz).filter(|n| *n > 0 && *n <= 16 << 20).ok_or("grass field: size")?;
        let kinds = u(16 + 14 * 4);
        if kinds > MAX_FLOWER_KINDS { return Err("grass field: flower kinds".into()); }
        let head = 16 + 14 * 4 + 4 + kinds * KIND_FLOATS * 4;
        if bytes.len() != head + n * 8 { return Err("grass field: length".into()); }
        let v: Vec<f32> = (0..14).map(|i| f(16 + i * 4)).collect();
        let k: Vec<f32> = (0..kinds * KIND_FLOATS).map(|i| f(16 + 14 * 4 + 4 + i * 4)).collect();
        if v.iter().chain(&k).any(|x| !x.is_finite()) || v[2] <= 0.0 { return Err("grass field: values".into()); }
        let flowers = k.chunks_exact(KIND_FLOATS).map(|k| FlowerKind {
            color: [k[0], k[1], k[2]], eye: [k[3], k[4], k[5]], density: k[6], height: k[7], size: k[8], cup: k[9],
        }).collect();
        let height = (0..n).map(|i| f(head + i * 4)).collect();
        let cover = bytes[head + n * 4..].chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
        Ok(Self {
            origin: [v[0], v[1]], cell: v[2], nx, nz, height, cover,
            blades: GrassBlades { height: v[3], width: v[4], density: v[5], radius: v[6], wind: v[7], lush: [v[8], v[9], v[10]], dry: [v[11], v[12], v[13]] },
            flowers,
        })
    }
}

/// The screen's say in a field: how far every blade grows and where the
/// last ones end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GrassLod {
    /// Metres out to which every blade is kept: THIN_FROM of the distance
    /// where a blade of the authored width is `pixels` wide on screen.
    pub full: f32,
    /// Metres at which the last blades have sunk into the ground.
    pub reach: f32,
}

impl GrassLod {
    /// `focal_px`: the view's focal length in pixels (the image height over
    /// twice the tangent of half the vertical field of view); `pixels`: the
    /// tier's narrowest blade on screen.
    pub fn new(blades: &GrassBlades, focal_px: f32, pixels: f32) -> Self {
        let full = (THIN_FROM * blades.width * focal_px / pixels.max(0.25)).max(0.5);
        Self { full, reach: (full * REACH).min(blades.radius).max(PATCH) }
    }

    /// The flowers' screen density: every flower out to where the
    /// smallest head is `pixels` wide, then thinning as the blades do, out
    /// to at most FLOWER_RADIUS of the blades' radius. None: no flowers.
    pub fn flowers(field: &GrassField, focal_px: f32, pixels: f32) -> Option<Self> {
        let size = field.flowers.iter().map(|k| k.size).fold(f32::MAX, f32::min);
        if field.flowers.is_empty() { return None; }
        let full = (size * focal_px / pixels.max(0.25)).max(0.5);
        Some(Self { full, reach: (full * REACH).min(field.blades.radius * FLOWER_RADIUS).max(PATCH) })
    }

    /// The fraction of the blades kept at `d` metres from the eye (the
    /// shader's `kept`).
    pub fn kept(&self, d: f32) -> f32 {
        let r = self.full / d.max(1.0e-3);
        (r * r).min(1.0)
    }

    /// How many times the cover the turf grows at `d` metres (the shader's
    /// `thicken`).
    fn thicken(&self, d: f32) -> f32 {
        TURF_COVER + (1.0 - TURF_COVER) * (d / self.full - 1.0).clamp(0.0, 1.0)
    }
}

/// Everything [`GrassGpu`] is made of that needs no GPU: the rasters as
/// texture data, the cull summaries and the LEVELS geometries' vertices.
/// Built by [`GrassPrep::new`] on any thread (10 ms for a 1000 x 1000
/// field), so the frame that installs the grass only makes its textures and
/// geometries ([`crate::Renderer::set_grass_prepared`]).
pub struct GrassPrep {
    field: std::sync::Arc<GrassField>,
    height: Vec<f32>,
    /// BGRA8 texels: a texel's u32 is a << 24 | r << 16 | g << 8 | b.
    cover: Vec<u32>,
    cull: GrassCull,
    levels: [(Vec<f32>, Vec<u32>); LEVELS],
    flower_levels: Option<[(Vec<f32>, Vec<u32>); LEVELS]>,
}

impl GrassPrep {
    pub fn new(field: std::sync::Arc<GrassField>) -> Self {
        let height = field.height.clone();
        let cover = field.cover.iter().map(|c| (c[3] as u32) << 24 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).collect();
        let cull = GrassCull::new(&field);
        let full = cull.level_blades[0];
        let levels = std::array::from_fn(|l| patch_vertices(full, cull.level_blades[l], SEGMENTS[l]));
        let flowers = cull.level_flowers[0];
        let flower_levels = (flowers > 0).then(|| std::array::from_fn(|l| flower_vertices(flowers, cull.level_flowers[l], FLOWER_SEGMENTS[l])));
        Self { field, height, cover, cull, levels, flower_levels }
    }

    /// The field it was prepared from.
    pub fn field(&self) -> &std::sync::Arc<GrassField> {
        &self.field
    }
}

/// The resident half: the rasters as textures, the per-patch and per-block
/// cover summaries the CPU culls with, and the LEVELS geometries.
pub(crate) struct GrassGpu {
    pub field: std::sync::Arc<GrassField>,
    /// The ground's height (metres, R32F) and the cover (RGBA8: density in
    /// R, dryness in G, bloom in B), a texel per field cell.
    pub height_tex: Texture,
    pub cover_tex: Texture,
    pub cull: GrassCull,
    /// Every blade, then the first half, quarter, eighth and sixteenth.
    pub levels: [Geometry; LEVELS],
    /// The same for the flowers, when the field grows any.
    pub flower_levels: Option<[Geometry; LEVELS]>,
}

/// What the CPU walks a field with: cover and ground summaries per patch
/// and per block, and the levels' blade counts.
pub(crate) struct GrassCull {
    /// Per patch: (max density 0..255, max bloom 0..255, min ground, max
    /// ground).
    pub patches: Vec<(u8, u8, f32, f32)>,
    pub px: usize,
    pub pz: usize,
    /// The same per BLOCK x BLOCK patches.
    blocks: Vec<(u8, u8, f32, f32)>,
    bx: usize,
    /// A patch's blades in each level.
    pub level_blades: [usize; LEVELS],
    /// The smallest keep threshold of a patch: a patch whose kept fraction
    /// is no more keeps no blade.
    first_keep: f32,
    /// A patch's flowers in each level (0: the field grows none), and their
    /// smallest keep threshold.
    pub level_flowers: [usize; LEVELS],
    first_flower_keep: f32,
}

/// Floats per vertex in the `geom.GameMeshVertexAo` layout the PBR lane's
/// vertex buffer declares; the grass vertex stage reads its own meaning
/// into them: root x, t along the blade, root z, side, keep threshold,
/// shape random, yaw random.
const VERTEX_FLOATS: usize = 7;

/// How many of `n` roots (keep thresholds `hash(i, salt)`) each level
/// holds: every one the shader can keep in a patch of that level (keep
/// under 0.5^level). A count by halves would miss a few of a patch's roots
/// and they would pop in whole at the next level.
fn level_counts(n: usize, salt: u32) -> [usize; LEVELS] {
    std::array::from_fn(|l| if n == 0 { 0 } else { (0..n as u32).filter(|&i| hash(i, salt) < 0.5f32.powi(l as i32)).count().max(1) })
}

fn hash(i: u32, salt: u32) -> f32 {
    let mut n = i.wrapping_mul(0x9E37_79B9) ^ salt.wrapping_mul(0x85EB_CA6B);
    n ^= n >> 15;
    n = n.wrapping_mul(0x2C1B_3C6D);
    n ^= n >> 12;
    n = n.wrapping_mul(0x297A_2D39);
    n ^= n >> 15;
    (n >> 8) as f32 / (1u32 << 24) as f32
}

/// The first `take` of a patch's `blades`, sorted by keep threshold: each
/// sparser level is EXACTLY the first blades of the denser ones (the same
/// roots and thresholds). A blade is a strip of `segments` quads (it bends)
/// ending in a tip; the sparser levels, drawn farther off, use fewer, and so
/// does the turf.
pub(crate) fn patch_vertices(blades: usize, take: usize, segments: usize) -> (Vec<f32>, Vec<u32>) {
    let mut roots: Vec<(f32, f32, f32, f32, f32)> = (0..blades as u32).map(|i| {
        // Jittered grid roots: even cover without clumps of three.
        let side = (blades as f32).sqrt().ceil() as u32;
        let (gx, gz) = ((i % side) as f32, (i / side) as f32);
        let x = ((gx + hash(i, 1)) / side as f32).fract();
        let z = ((gz + hash(i, 2)) / side as f32).fract();
        (hash(i, 3), x, z, hash(i, 4), hash(i, 5))
    }).collect();
    roots.sort_by(|a, b| a.0.total_cmp(&b.0));
    roots.truncate(take);
    let blades = roots.len();
    let mut verts = Vec::with_capacity(blades * (segments * 2 + 1) * VERTEX_FLOATS);
    let mut idx = Vec::with_capacity(blades * (segments * 2 - 1) * 3);
    for (keep, x, z, shape, yaw) in roots {
        let base = (verts.len() / VERTEX_FLOATS) as u32;
        let segments = if kin(shape, yaw) < 0.5 { segments.min(TURF_SEGMENTS) } else { segments };
        for s in 0..segments {
            let t = s as f32 / segments as f32;
            for side in [-1.0f32, 1.0] { verts.extend_from_slice(&[x, t, z, side, keep, shape, yaw]); }
        }
        verts.extend_from_slice(&[x, 1.0, z, 0.0, keep, shape, yaw]);
        for s in 0..segments as u32 {
            let (a, b) = (base + s * 2, base + s * 2 + 1);
            if s + 1 < segments as u32 {
                let (c, d) = (a + 2, b + 2);
                idx.extend_from_slice(&[a, b, c, b, d, c]);
            } else {
                idx.extend_from_slice(&[a, b, base + segments as u32 * 2]);
            }
        }
    }
    (verts, idx)
}

/// The first `take` of a patch's `flowers`, sorted by keep threshold like
/// the blades of [`patch_vertices`] (their own roots and thresholds). A
/// flower is a stem of `segments` quads (side -1 and 1, t 0..1) that ends in
/// its head: the centre (t lane 2), then PETALS petals of three vertices
/// (t lane 3, 4, 5: left base, tip, right base; the side lane holds the
/// petal's index). Every vertex carries its yaw plus 2, the vertex shader's
/// mark of a flower (a blade's yaw lane is 0..1).
pub(crate) fn flower_vertices(flowers: usize, take: usize, segments: usize) -> (Vec<f32>, Vec<u32>) {
    let mut roots: Vec<(f32, f32, f32, f32, f32)> = (0..flowers as u32).map(|i| {
        let side = (flowers as f32).sqrt().ceil() as u32;
        let (gx, gz) = ((i % side) as f32, (i / side) as f32);
        let x = ((gx + hash(i, 11)) / side as f32).fract();
        let z = ((gz + hash(i, 12)) / side as f32).fract();
        (hash(i, 13), x, z, hash(i, 14), hash(i, 15))
    }).collect();
    roots.sort_by(|a, b| a.0.total_cmp(&b.0));
    roots.truncate(take);
    let per = segments * 2 + 1 + PETALS * 3;
    let mut verts = Vec::with_capacity(roots.len() * per * VERTEX_FLOATS);
    let mut idx = Vec::with_capacity(roots.len() * (segments * 2 - 1 + PETALS * 2) * 3);
    for (keep, x, z, shape, yaw) in roots {
        let base = (verts.len() / VERTEX_FLOATS) as u32;
        let yaw = yaw + 2.0;
        for s in 0..segments {
            let t = s as f32 / segments as f32;
            for side in [-1.0f32, 1.0] { verts.extend_from_slice(&[x, t, z, side, keep, shape, yaw]); }
        }
        let centre = base + segments as u32 * 2;
        verts.extend_from_slice(&[x, 2.0, z, 0.0, keep, shape, yaw]);
        for petal in 0..PETALS {
            for role in [3.0f32, 4.0, 5.0] { verts.extend_from_slice(&[x, role, z, petal as f32, keep, shape, yaw]); }
        }
        for s in 0..segments as u32 {
            let (a, b) = (base + s * 2, base + s * 2 + 1);
            if s + 1 < segments as u32 {
                idx.extend_from_slice(&[a, b, a + 2, b, b + 2, a + 2]);
            } else {
                idx.extend_from_slice(&[a, b, centre]);
            }
        }
        for petal in 0..PETALS as u32 {
            let (l, t, r) = (centre + 1 + petal * 3, centre + 2 + petal * 3, centre + 3 + petal * 3);
            idx.extend_from_slice(&[centre, l, t, centre, t, r]);
        }
    }
    (verts, idx)
}

impl GrassGpu {
    /// The textures and geometries of a prepared field: the part that needs the GPU.
    pub fn new(cx: &mut Cx, prep: GrassPrep) -> Self {
        let GrassPrep { field, height, cover, cull, levels, flower_levels } = prep;
        let (nx, nz) = (field.nx, field.nz);
        let height_tex = Texture::new_with_format(cx, TextureFormat::VecRf32 {
            width: nx, height: nz, data: Some(height), updated: TextureUpdated::Full,
        });
        let cover_tex = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
            width: nx, height: nz, data: Some(cover), updated: TextureUpdated::Full,
        });
        let geometry = |cx: &mut Cx, (v, i): (Vec<f32>, Vec<u32>)| {
            let g = Geometry::new(cx);
            g.update(cx, i, v);
            g
        };
        let levels = levels.map(|l| geometry(cx, l));
        let flower_levels = flower_levels.map(|levels| levels.map(|l| geometry(cx, l)));
        Self { field, height_tex, cover_tex, cull, levels, flower_levels }
    }
}

impl GrassCull {
    pub fn new(field: &GrassField) -> Self {
        let (nx, nz) = (field.nx, field.nz);
        // Per-patch summary: the densest texel (an empty patch is never
        // drawn), the fullest bloom and the ground range (the patch's
        // culling box). A texel counts for every patch it reaches into: the
        // cell need not divide the patch.
        let count = |n: usize| ((n as f32 * field.cell / PATCH - 1e-3).ceil() as usize).max(1);
        let (px, pz) = (count(nx), count(nz));
        let reach = |i: usize, n: usize| {
            let at = |v: f32| ((v * field.cell / PATCH).max(0.0) as usize).min(n - 1);
            at(i as f32 + 1e-3)..=at((i + 1) as f32 - 1e-3)
        };
        let mut patches = vec![(0u8, 0u8, f32::MAX, f32::MIN); px * pz];
        for z in 0..nz {
            for x in 0..nx {
                let i = z * nx + x;
                for tz in reach(z, pz) {
                    for tx in reach(x, px) {
                        let p = &mut patches[tz * px + tx];
                        p.0 = p.0.max(field.cover[i][0]);
                        p.1 = p.1.max(field.cover[i][2]);
                        p.2 = p.2.min(field.height[i]);
                        p.3 = p.3.max(field.height[i]);
                    }
                }
            }
        }
        // Blocks of BLOCK x BLOCK patches, the same summary.
        let (bx, bz) = (px.div_ceil(BLOCK), pz.div_ceil(BLOCK));
        let mut blocks = vec![(0u8, 0u8, f32::MAX, f32::MIN); bx * bz];
        for z in 0..pz {
            for x in 0..px {
                let (d, bloom, lo, hi) = patches[z * px + x];
                let b = &mut blocks[(z / BLOCK) * bx + x / BLOCK];
                b.0 = b.0.max(d);
                b.1 = b.1.max(bloom);
                b.2 = b.2.min(lo);
                b.3 = b.3.max(hi);
            }
        }
        let b = &field.blades;
        let per_m2 = COVER_PER_M2 * b.density.clamp(0.1, 4.0) / b.width.max(0.005);
        let full = ((per_m2 * PATCH * PATCH).round() as usize).max(16);
        let level_blades = level_counts(full, 3);
        let first_keep = (0..full as u32).map(|i| hash(i, 3)).fold(1.0f32, f32::min);
        // Flowers: every kind's density at full bloom, together.
        let flowers = if field.flowers.is_empty() {
            0
        } else {
            ((field.flowers.iter().map(|k| k.density.max(0.0)).sum::<f32>() * PATCH * PATCH).round() as usize).max(1)
        };
        let level_flowers = level_counts(flowers, 13);
        let first_flower_keep = (0..flowers as u32).map(|i| hash(i, 13)).fold(1.0f32, f32::min);
        Self { patches, px, pz, blocks, bx, level_blades, first_keep, level_flowers, first_flower_keep }
    }

    /// The patches to draw from `eye` this frame, by level: (x, z) of each
    /// patch's corner. A patch draws the sparsest level that still holds
    /// every blade the shader can keep in it (its densest cover, as the
    /// turf grows on it, at its nearest point); one that can keep none is not drawn. With `flowers`
    /// (their screen density and their levels) a patch that blooms is
    /// sorted into the flower levels the same way, by its fullest bloom.
    pub fn visible(
        &self, f: &GrassField, eye: Vec3f, frustum: Option<&crate::renderer::Frustum>, lod: &GrassLod,
        out: &mut [Vec<(f32, f32)>; LEVELS], mut flowers: Option<(&GrassLod, &mut [Vec<(f32, f32)>; LEVELS])>,
    ) {
        for level in out.iter_mut() { level.clear(); }
        if let Some((_, out)) = flowers.as_mut() {
            for level in out.iter_mut() { level.clear(); }
        }
        let flower_reach = flowers.as_ref().map_or(0.0, |(l, _)| l.reach);
        let reach = lod.reach.max(flower_reach);
        // The tallest blade or flower, and how far past its patch a blade
        // can lean or be pulled into a clump.
        let tallest = f.flowers.iter().map(|k| k.height).fold(f.blades.height, f32::max);
        let rise = tallest * 2.1;
        let spread = rise + ROOT_SLACK;
        // Metres from the eye to the nearest point of a box.
        let near = |lo: Vec3f, hi: Vec3f| {
            let d = vec3f((lo.x - eye.x).max(eye.x - hi.x).max(0.0), (lo.y - eye.y).max(eye.y - hi.y).max(0.0), (lo.z - eye.z).max(eye.z - hi.z).max(0.0));
            d.length()
        };
        let seen = |lo: Vec3f, hi: Vec3f| frustum.is_none_or(|fr| fr.intersects_aabb(lo, hi));
        let level_of = |kept: f32| (0..LEVELS - 1).find(|l| kept > 0.5f32.powi(*l as i32 + 1)).unwrap_or(LEVELS - 1);
        let span = PATCH * BLOCK as f32;
        let to = |v: f32, o: f32, s: f32| ((v - o) / s).floor().max(0.0) as usize;
        let (bx0, bz0) = (to(eye.x - reach - spread, f.origin[0], span), to(eye.z - reach - spread, f.origin[1], span));
        let (bx1, bz1) = (to(eye.x + reach + spread, f.origin[0], span) + 1, to(eye.z + reach + spread, f.origin[1], span) + 1);
        let bz_n = self.blocks.len() / self.bx.max(1);
        for bz in bz0..bz1.min(bz_n) {
            for bx in bx0..bx1.min(self.bx) {
                let (dens, bloom, lo, hi) = self.blocks[bz * self.bx + bx];
                let blooms = flowers.is_some() && bloom >= 8;
                if dens < 8 && !blooms { continue; }
                let (x, z) = (f.origin[0] + bx as f32 * span, f.origin[1] + bz as f32 * span);
                let d = near(vec3f(x - ROOT_SLACK, lo - ROOT_SLACK, z - ROOT_SLACK), vec3f(x + span + ROOT_SLACK, hi + ROOT_SLACK, z + span + ROOT_SLACK));
                let limit = if blooms { reach } else { lod.reach };
                if d > limit { continue; }
                if !seen(vec3f(x - spread, lo - 0.2, z - spread), vec3f(x + span + spread, hi + rise, z + span + spread)) { continue; }
                for pz in bz * BLOCK..((bz + 1) * BLOCK).min(self.pz) {
                    for px in bx * BLOCK..((bx + 1) * BLOCK).min(self.px) {
                        let (dens, bloom, lo, hi) = self.patches[pz * self.px + px];
                        if dens < 8 { continue; }
                        let (x, z) = (f.origin[0] + px as f32 * PATCH, f.origin[1] + pz as f32 * PATCH);
                        // The roots' box: the ground under them may sit a
                        // texel's interpolation past the patch's range.
                        let d = near(vec3f(x - ROOT_SLACK, lo - ROOT_SLACK, z - ROOT_SLACK), vec3f(x + PATCH + ROOT_SLACK, hi + ROOT_SLACK, z + PATCH + ROOT_SLACK));
                        let kept = if d > lod.reach { 0.0 } else { lod.kept(d) * (dens as f32 / 255.0 * lod.thicken(d)).min(1.0) };
                        let blossom = match flowers.as_ref() {
                            Some((fl, _)) if bloom >= 8 && d <= fl.reach => fl.kept(d) * bloom as f32 / 255.0,
                            _ => 0.0,
                        };
                        let (grows, blooms) = (kept > self.first_keep, blossom > self.first_flower_keep);
                        if !grows && !blooms { continue; }
                        if !seen(vec3f(x - spread, lo - 0.2, z - spread), vec3f(x + PATCH + spread, hi + rise, z + PATCH + spread)) { continue; }
                        if grows { out[level_of(kept)].push((x, z)); }
                        if let (true, Some((_, out))) = (blooms, flowers.as_mut()) { out[level_of(blossom)].push((x, z)); }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_round_trips_through_its_product_bytes() {
        let poppy = FlowerKind { color: [0.9, 0.1, 0.1], eye: [0.1, 0.1, 0.1], density: 3.0, height: 0.4, size: 0.06, cup: 0.6 };
        let field = GrassField {
            origin: [-10.0, -20.0], cell: 1.0, nx: 3, nz: 2,
            height: vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.5],
            cover: vec![[0, 0, 0, 0], [255, 10, 7, 0], [128, 200, 30, 0], [1, 2, 3, 0], [3, 4, 5, 0], [5, 6, 7, 0]],
            blades: GrassBlades { height: 0.4, radius: 30.0, ..Default::default() },
            flowers: vec![poppy, FlowerKind { density: 1.5, cup: 0.0, ..poppy }],
        };
        let back = GrassField::decode(&field.encode()).unwrap();
        assert_eq!(back, field);
        assert_eq!(back.cover_at(-7.5, -19.5), Some([128, 200, 30, 0]));
        assert_eq!(back.cover_at(-11.0, -19.5), None);
        assert!(GrassField::decode(&field.encode()[..40]).is_err());
    }

    /// The blade budget follows the image, not a radius in metres: twice
    /// the focal length (an image twice as wide) draws four times the
    /// blades, within 10%, so a 4K view spends what its pixels ask and a
    /// small one less.
    #[test]
    fn the_blade_budget_follows_the_resolution() {
        let n = 400;
        let field = GrassField {
            origin: [-200.0, -200.0], cell: 1.0, nx: n, nz: n, height: vec![0.0; n * n], cover: vec![[255, 0, 0, 0]; n * n],
            blades: GrassBlades { radius: 1000.0, ..Default::default() }, flowers: vec![],
        };
        let cull = GrassCull::new(&field);
        let eye = vec3f(0.3, 1.5, 0.7);
        let blades = |focal: f32| {
            let lod = GrassLod::new(&field.blades, focal, 2.5);
            let mut out: [Vec<(f32, f32)>; LEVELS] = Default::default();
            cull.visible(&field, eye, None, &lod, &mut out, None);
            out.iter().enumerate().map(|(l, p)| p.len() * cull.level_blades[l]).sum::<usize>() as f32
        };
        let (small, large) = (blades(900.0), blades(1800.0));
        assert!((large / small - 4.0).abs() < 0.4, "a twice as wide image draws {large} blades, {small} at half: x{}", large / small);
    }

    /// A patch is culled by the ground it stands on whatever the field's
    /// cell: one planted corner far from the origin draws there and nowhere
    /// else, with the hill's own height.
    #[test]
    fn a_patch_reads_its_own_ground_at_any_cell() {
        for cell in [0.5f32, 0.65, 1.0, 1.7, 3.0] {
            let n = (120.0 / cell) as usize;
            let at = |i: usize| (i % n) as f32 * cell > 100.0 && (i / n) as f32 * cell > 100.0;
            let field = GrassField {
                origin: [0.0, 0.0], cell, nx: n, nz: n,
                height: (0..n * n).map(|i| if at(i) { 9.0 } else { 0.0 }).collect(),
                cover: (0..n * n).map(|i| [if at(i) { 255 } else { 0 }, 0, 0, 0]).collect(),
                blades: GrassBlades { radius: 60.0, ..Default::default() }, flowers: vec![],
            };
            let cull = GrassCull::new(&field);
            let lod = GrassLod::new(&field.blades, 900.0, 2.5);
            let mut out: [Vec<(f32, f32)>; LEVELS] = Default::default();
            cull.visible(&field, vec3f(110.0, 10.5, 110.0), None, &lod, &mut out, None);
            let drawn: Vec<_> = out.iter().flatten().copied().collect();
            for x in (102..116).step_by(2) {
                assert!(drawn.contains(&(x as f32, x as f32)), "cell {cell}: bare at {x} m");
            }
            assert!(drawn.iter().all(|p| p.0 > 100.0 - PATCH - cell && p.1 > 100.0 - PATCH - cell), "cell {cell}: {drawn:?}");
        }
    }

    #[test]
    fn sparser_rings_are_prefixes_of_the_near_patch() {
        let (near, ni) = patch_vertices(64, 64, 3);
        let (mid, mi) = patch_vertices(64, 32, 2);
        // A blade's tip carries its root, keep threshold and kind.
        let tips = |v: &[f32]| v.chunks_exact(VERTEX_FLOATS).filter(|v| v[1] == 1.0).map(|v| (v[0], v[2], v[4], kin(v[5], v[6]) < 0.5)).collect::<Vec<_>>();
        let (near_tips, mid_tips) = (tips(&near), tips(&mid));
        assert_eq!((near_tips.len(), mid_tips.len()), (64, 32));
        assert!(near_tips.windows(2).all(|w| w[0].2 <= w[1].2), "sorted by keep");
        // Blade k of every ring has the same root and keep threshold.
        assert_eq!(near_tips[..32], mid_tips[..]);
        // Three segments a blade, two for the turf (some of each grow).
        let turf = near_tips.iter().filter(|t| t.3).count();
        assert!((16..48).contains(&turf), "{turf} of 64 are turf");
        assert_eq!(ni.len(), (turf * 3 + (64 - turf) * 5) * 3);
        assert_eq!(mi.len(), 32 * 3 * 3);
        let root = |v: &[f32], per: usize, k: usize| (v[k * per * VERTEX_FLOATS], v[k * per * VERTEX_FLOATS + 2], v[k * per * VERTEX_FLOATS + 4]);
        // Flowers: the same, with their head after the stem, and every
        // vertex marked (yaw lane past 2).
        let per = |segments: usize| segments * 2 + 1 + PETALS * 3;
        let (near, ni) = flower_vertices(12, 12, 2);
        let (far, fi) = flower_vertices(12, 3, 1);
        assert_eq!((near.len(), ni.len()), (12 * per(2) * VERTEX_FLOATS, 12 * (3 + PETALS * 2) * 3));
        assert_eq!((far.len(), fi.len()), (3 * per(1) * VERTEX_FLOATS, 3 * (1 + PETALS * 2) * 3));
        assert!(near.chunks_exact(VERTEX_FLOATS).all(|v| v[6] >= 2.0 && v[6] < 3.0), "every flower vertex is marked");
        for k in 0..3 { assert_eq!(root(&near, per(2), k), root(&far, per(1), k)); }
        let keeps: Vec<f32> = (0..12).map(|k| root(&near, per(2), k).2).collect();
        assert!(keeps.windows(2).all(|w| w[0] <= w[1]), "flowers sorted by keep");
    }

    /// Flowers grow where the field blooms and only there, out to their own
    /// reach (past the blades'), thinning by the screen as the blades do;
    /// a field without kinds walks no flower at all.
    #[test]
    fn flowers_grow_where_the_field_blooms() {
        let n = 200;
        // Bloom on the half x >= 0 only; cover everywhere.
        let cover = (0..n * n).map(|i| [255, 0, if i % n >= n / 2 { 255 } else { 0 }, 0]).collect();
        let kind = FlowerKind { color: [1.0, 0.0, 1.0], eye: [1.0, 0.0, 1.0], density: 4.0, height: 0.4, size: 0.05, cup: 0.3 };
        let field = GrassField {
            origin: [-100.0, -100.0], cell: 1.0, nx: n, nz: n, height: vec![0.0; n * n], cover,
            blades: GrassBlades { radius: 40.0, ..Default::default() }, flowers: vec![kind],
        };
        let cull = GrassCull::new(&field);
        assert_eq!(cull.level_flowers[0], 16, "4 per m2 on a 2 m patch");
        let eye = vec3f(0.3, 1.5, 0.7);
        let lod = GrassLod::new(&field.blades, 1800.0, 1.5);
        let flod = GrassLod::flowers(&field, 1800.0, 1.5).unwrap();
        assert!(flod.reach > lod.reach, "flowers reach past the blades: {} vs {}", flod.reach, lod.reach);
        let (mut blades, mut flowers): ([Vec<(f32, f32)>; LEVELS], [Vec<(f32, f32)>; LEVELS]) = Default::default();
        cull.visible(&field, eye, None, &lod, &mut blades, Some((&flod, &mut flowers)));
        let all: Vec<(f32, f32)> = flowers.iter().flatten().copied().collect();
        assert!(!all.is_empty() && all.iter().all(|p| p.0 >= 0.0), "flowers only on the blooming half");
        let far = all.iter().map(|p| ((p.0 + 1.0 - eye.x).powi(2) + (p.1 + 1.0 - eye.z).powi(2)).sqrt()).fold(0.0f32, f32::max);
        assert!(far > lod.reach, "flower patches past the blades' reach: {far}");
        // No kinds: no flower walk.
        let bare = GrassField { flowers: vec![], ..field };
        assert!(GrassLod::flowers(&bare, 1800.0, 1.5).is_none());
        assert_eq!(GrassCull::new(&bare).level_flowers, [0; LEVELS]);
    }
}
