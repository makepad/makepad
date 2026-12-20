//! The light cookie atlas: one mipmapped RGBA8 texture (`cookie_atlas`) of
//! the patterns light passes through. The PBR and skin lanes bind it in the
//! slot the ORM.r occlusion repack freed (texture_pack.rs), so it costs no
//! texture slot.
//!
//! - The sun's cookie: a tile on a plane in the world (a stained-glass
//!   window, a mullioned window, a canopy repeated overhead) that the sun
//!   projects onto everything behind it, coloured, softening with the
//!   distance behind the plane as the sun's disc blurs it (a coarser level).
//! - A spot lamp's cookie (a gobo): a tile across its cone, its record in
//!   the clustered light table (clustered.rs, one texel per lamp after the
//!   lamps' own three).
//! - The caustic tile (caustics.rs): the water's surface focuses the sun
//!   onto what lies under it and throws it up onto what faces it above.
//!
//! Both the lit lanes and the volume fog march read it, so the shafts take
//! the colour of the glass and the dapple of the leaves.
//!
//! Layout: `ATLAS` texels a side in `CELL`-texel cells; the caustic tile is
//! the 2x2 cells at the origin, the other twelve hold cookies. The patterns
//! are linear transmittance (an image cookie is decoded from sRGB).

use crate::lightmap::LmLight;
use makepad_draw::*;

/// Texels a side of the atlas.
pub const ATLAS: usize = 1024;
/// Texels a side of one cookie cell.
pub const CELL: usize = 256;
const GRID: usize = ATLAS / CELL;
/// The caustic tile's side, in cells and in atlas uv.
const CAUSTIC_CELLS: usize = 2;
pub const CAUSTIC_SPAN: f64 = (CAUSTIC_CELLS * CELL) as f64 / ATLAS as f64;
pub const ATLAS_F: f64 = ATLAS as f64;
/// The coarsest level a cookie is read at (a cell is 16 texels there).
pub const MAX_LOD: f64 = 4.0;
/// Levels the atlas keeps below level 0.
const MIP_LEVELS: usize = 5;
/// Radians a texel may span on screen before a coarser level is taken
/// (about a pixel at 1080 lines and a 60 degree view).
pub const PIXEL_ANGLE: f64 = 0.0011;
/// The sun's angular diameter (radians): how fast its cookie blurs with
/// the distance behind the plane.
pub const SUN_DISC: f64 = 0.0093;

/// A cell of the atlas holding one cookie.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CookieId(u8);

impl CookieId {
    /// The cell's corner and side in atlas uv.
    pub fn rect(self) -> [f32; 3] {
        let i = self.0 as usize;
        let side = CELL as f32 / ATLAS as f32;
        [(i % GRID) as f32 * side, (i / GRID) as f32 * side, side]
    }
}

/// What a cookie lets through.
#[derive(Clone, Debug)]
pub enum CookiePattern {
    /// Vertical bars (a grille, a cell window): `count` across, each `width`
    /// of its period.
    Bars { count: u32, width: f32 },
    /// Venetian blinds: `slats` across, `open` the share of each that lets light by.
    Blinds { slats: u32, open: f32 },
    /// A window: `columns` x `rows` panes in a frame `frame` of a pane wide.
    Mullions { columns: u32, rows: u32, frame: f32 },
    /// Leaves overhead: `cover` 0..1 of the sky blocked, dappled; tiles seamlessly.
    Canopy { cover: f32, seed: u32 },
    /// Stained glass: panes coloured from `panes` (linear transmittance) in
    /// lead lines `frame` of a pane wide.
    StainedGlass { columns: u32, rows: u32, frame: f32, panes: Vec<[f32; 3]> },
    /// A picture (a custom texture, an AI Hub image), sRGB, resampled to a cell.
    Image(ImageBuffer),
}

impl CookiePattern {
    /// The linear transmittance at (u, v) in 0..1 across the cell.
    fn at(&self, u: f32, v: f32) -> [f32; 3] {
        let grey = |t: f32| [t, t, t];
        let inside = |f: f32, frame: f32| f >= frame * 0.5 && f <= 1.0 - frame * 0.5;
        match self {
            Self::Bars { count, width } => {
                let f = (u * (*count).max(1) as f32).fract();
                grey(if (f - 0.5).abs() < width.clamp(0.0, 1.0) * 0.5 { 0.0 } else { 1.0 })
            }
            Self::Blinds { slats, open } => {
                let f = (v * (*slats).max(1) as f32).fract();
                grey(if f < open.clamp(0.0, 1.0) { 1.0 } else { 0.0 })
            }
            Self::Mullions { columns, rows, frame } => {
                let (fu, fv) = ((u * (*columns).max(1) as f32).fract(), (v * (*rows).max(1) as f32).fract());
                grey(if inside(fu, *frame) && inside(fv, *frame) { 1.0 } else { 0.0 })
            }
            Self::Canopy { cover, seed } => {
                let n = canopy_noise(u, v, *seed);
                let c = cover.clamp(0.0, 1.0);
                grey(smoothstep(c - 0.04, c + 0.04, n))
            }
            Self::StainedGlass { columns, rows, frame, panes } => {
                let (cu, cv) = ((*columns).max(1) as f32, (*rows).max(1) as f32);
                let (fu, fv) = ((u * cu).fract(), (v * cv).fract());
                if !(inside(fu, *frame) && inside(fv, *frame)) || panes.is_empty() {
                    return grey(0.0);
                }
                let (i, j) = ((u * cu) as usize, (v * cv) as usize);
                panes[(i * 7 + j * 13 + i * j) % panes.len()].map(|c| c.clamp(0.0, 1.0))
            }
            Self::Image(image) => image_at(image, u, v),
        }
    }
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn hash(x: u32, y: u32, seed: u32) -> f32 {
    let mut h = x.wrapping_mul(0x8da6_b343) ^ y.wrapping_mul(0xd816_3841) ^ seed.wrapping_mul(0xcb1a_b31f);
    h ^= h >> 13;
    h = h.wrapping_mul(0x5bd1_e995);
    h ^= h >> 15;
    (h & 0xffff) as f32 / 65535.0
}

/// Value noise on a lattice of `period` cells a side that wraps at the
/// cell's edge, so a repeated canopy shows no seam.
fn periodic_noise(u: f32, v: f32, period: u32, seed: u32) -> f32 {
    let (x, y) = (u * period as f32, v * period as f32);
    let (ix, iy) = (x.floor(), y.floor());
    let (fx, fy) = (x - ix, y - iy);
    let (sx, sy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
    let at = |dx: u32, dy: u32| hash((ix as u32 + dx) % period, (iy as u32 + dy) % period, seed);
    let a = at(0, 0) + (at(1, 0) - at(0, 0)) * sx;
    let b = at(0, 1) + (at(1, 1) - at(0, 1)) * sx;
    a + (b - a) * sy
}

fn canopy_noise(u: f32, v: f32, seed: u32) -> f32 {
    periodic_noise(u, v, 6, seed) * 0.55 + periodic_noise(u, v, 14, seed ^ 0x9e37) * 0.3 + periodic_noise(u, v, 32, seed ^ 0x7f4a) * 0.15
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// A picture's linear colour at (u, v), bilinear.
fn image_at(image: &ImageBuffer, u: f32, v: f32) -> [f32; 3] {
    if image.width == 0 || image.height == 0 || image.data.len() < image.width * image.height {
        return [1.0; 3];
    }
    let x = (u * image.width as f32 - 0.5).clamp(0.0, (image.width - 1) as f32);
    let y = (v * image.height as f32 - 0.5).clamp(0.0, (image.height - 1) as f32);
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(image.width - 1), (y0 + 1).min(image.height - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let texel = |x: usize, y: usize, shift: u32| ((image.data[y * image.width + x] >> shift) & 255) as f32 / 255.0;
    [16, 8, 0].map(|shift| {
        let a = texel(x0, y0, shift) + (texel(x1, y0, shift) - texel(x0, y0, shift)) * fx;
        let b = texel(x0, y1, shift) + (texel(x1, y1, shift) - texel(x0, y1, shift)) * fx;
        srgb_to_linear(a + (b - a) * fy)
    })
}

fn pack(c: [f32; 3]) -> u32 {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    0xff00_0000 | (q(c[0]) << 16) | (q(c[1]) << 8) | q(c[2])
}

fn unpack(t: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| ((t >> shift) & 255) as f32 / 255.0)
}

/// Level 0 and `levels` box-filtered levels below it, concatenated.
fn mip_chain(level0: &[u32], side: usize, levels: usize) -> Vec<u32> {
    let mut chain = level0.to_vec();
    let (mut start, mut side) = (0, side);
    for _ in 0..levels {
        let half = side / 2;
        if half == 0 { break; }
        let next = chain.len();
        for y in 0..half {
            for x in 0..half {
                let mut sum = [0u32; 4];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let t = chain[start + (y * 2 + dy) * side + x * 2 + dx];
                    for (i, s) in sum.iter_mut().enumerate() { *s += (t >> (i * 8)) & 255; }
                }
                chain.push(sum.iter().enumerate().fold(0u32, |acc, (i, s)| acc | (((s + 2) / 4) << (i * 8))));
            }
        }
        start = next;
        side = half;
    }
    chain
}

/// The atlas's cookie cells, level 0, and its texture.
#[derive(Default)]
pub struct CookieAtlas {
    level0: Vec<u32>,
    used: [bool; GRID * GRID],
    dirty: bool,
    texture: Option<Texture>,
}

impl CookieAtlas {
    fn caustic_cell(i: usize) -> bool {
        i % GRID < CAUSTIC_CELLS && i / GRID < CAUSTIC_CELLS
    }

    /// Draw `pattern` into a free cell (2x2 samples a texel); None when all
    /// twelve hold cookies.
    pub fn insert(&mut self, pattern: &CookiePattern) -> Option<CookieId> {
        let index = (0..GRID * GRID).find(|&i| !Self::caustic_cell(i) && !self.used[i])?;
        if self.level0.is_empty() {
            self.level0 = vec![0xff00_0000; ATLAS * ATLAS];
        }
        let (x0, y0) = ((index % GRID) * CELL, (index / GRID) * CELL);
        for y in 0..CELL {
            for x in 0..CELL {
                let mut c = [0.0f32; 3];
                for (sx, sy) in [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)] {
                    let t = pattern.at((x as f32 + sx) / CELL as f32, (y as f32 + sy) / CELL as f32);
                    for k in 0..3 { c[k] += t[k] * 0.25; }
                }
                self.level0[(y0 + y) * ATLAS + x0 + x] = pack(c);
            }
        }
        self.used[index] = true;
        self.dirty = true;
        Some(CookieId(index as u8))
    }

    pub fn remove(&mut self, id: CookieId) {
        if let Some(used) = self.used.get_mut(id.0 as usize) {
            *used = false;
        }
    }

    /// Level 0's transmittance at (u, v) across a cell (nearest), as the
    /// texture holds it.
    pub fn sample(&self, id: CookieId, u: f32, v: f32) -> [f32; 3] {
        if self.level0.is_empty() { return [1.0; 3]; }
        let i = id.0 as usize;
        let x = (i % GRID) * CELL + ((u.clamp(0.0, 1.0) * CELL as f32) as usize).min(CELL - 1);
        let y = (i / GRID) * CELL + ((v.clamp(0.0, 1.0) * CELL as f32) as usize).min(CELL - 1);
        unpack(self.level0[y * ATLAS + x])
    }

    fn prepare(&mut self, cx: &mut Cx) {
        if !std::mem::take(&mut self.dirty) || self.level0.is_empty() { return; }
        self.texture = Some(Texture::new_with_format(cx, TextureFormat::VecMipBGRAu8_32 {
            width: ATLAS, height: ATLAS, data: Some(mip_chain(&self.level0, ATLAS, MIP_LEVELS).into()),
            max_level: Some(MIP_LEVELS), wrap: TextureWrap::ClampToEdge, updated: TextureUpdated::Full,
        }));
    }
}

/// The sun's cookie: a cell on a plane in the world, projected along the
/// sun onto everything behind the plane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SunCookie {
    pub cookie: CookieId,
    /// The middle of the tile on its plane (world metres).
    pub origin: Vec3f,
    /// The tile's right and up along the plane: unit, at right angles.
    pub right: Vec3f,
    pub up: Vec3f,
    /// The tile's width and height on the plane, metres.
    pub size: Vec2f,
    /// Repeat the tile over the whole plane (a canopy) or show it once (a window).
    pub repeat: bool,
    /// 0..1 how much of the pattern shows.
    pub strength: f32,
}

impl SunCookie {
    /// A window: the tile spans `size` on the wall around `centre`.
    pub fn window(cookie: CookieId, centre: Vec3f, right: Vec3f, up: Vec3f, size: Vec2f) -> Self {
        Self { cookie, origin: centre, right: right.normalize(), up: up.normalize(), size, repeat: false, strength: 1.0 }
    }

    /// A canopy at `height`, its tile repeating every `tile` metres.
    pub fn canopy(cookie: CookieId, height: f32, tile: f32) -> Self {
        Self { cookie, origin: vec3f(0.0, height, 0.0), right: vec3f(1.0, 0.0, 0.0), up: vec3f(0.0, 0.0, 1.0), size: vec2f(tile, tile), repeat: true, strength: 1.0 }
    }

    fn valid(&self) -> bool {
        self.origin.is_finite() && self.right.is_finite() && self.up.is_finite() && self.right.length() > 0.5 && self.up.length() > 0.5
            && self.size.x.is_finite() && self.size.y.is_finite() && self.size.x > 0.0 && self.size.y > 0.0 && self.strength.is_finite()
    }

    /// Where the sun's ray through `wp` (toward the sun, unit `toward`) crosses
    /// the plane: the uv across the tile (wrapped when it repeats) and the
    /// metres from `wp` back to the plane; None where it shows no pattern
    /// (outside a window, or the receiver on the sun's side). The CPU twin
    /// of SceneCookies `cookie_sun_plane`.
    pub fn project(&self, toward: Vec3f, wp: Vec3f) -> Option<([f32; 2], f32)> {
        let (u, v) = (self.right / self.size.x, self.up / self.size.y);
        let normal = Vec3f::cross(u, v);
        let facing = toward.dot(normal);
        if facing.abs() < 1.0e-4 { return None; }
        let t = (self.origin - wp).dot(normal) / facing;
        if t <= 0.0 { return None; }
        let q = wp + toward * t - self.origin;
        let mut uv = [q.dot(u) + 0.5, q.dot(v) + 0.5];
        if self.repeat {
            uv = uv.map(|c| c - c.floor());
        } else if uv.iter().any(|c| !(0.0..=1.0).contains(c)) {
            return None;
        }
        Some((uv, t))
    }

    /// Metres one texel of the tile spans on the plane.
    fn texel(&self) -> f32 {
        self.size.x.max(self.size.y) / CELL as f32
    }
}

/// The level a cookie texel of `texel` metres reads at, seen from `seen`
/// metres away and blurred over `blur` texels: the CPU twin of `cookie_lod`.
pub fn cookie_lod(seen: f32, texel: f32, blur: f32) -> f32 {
    let footprint = seen * PIXEL_ANGLE as f32 / texel.max(1.0e-6);
    footprint.max(blur).max(1.0).log2().clamp(0.0, MAX_LOD as f32)
}

/// A spot lamp's cookie uv at `wp`: the lamp at `pos` along unit `dir`, its
/// cone's outer cosine `cos_outer`, the tile rolled by `roll` about the axis;
/// None behind the lamp. The CPU twin of SceneCookies `cookie_lamp`.
pub fn spot_cookie_uv(pos: Vec3f, dir: Vec3f, cos_outer: f32, roll: f32, wp: Vec3f) -> Option<[f32; 2]> {
    let local = wp - pos;
    let along = local.dot(dir);
    if along <= 1.0e-4 { return None; }
    let c = cos_outer.clamp(0.05, 0.9999);
    let reach = along * (1.0 - c * c).sqrt() / c;
    let (b0, b1) = cookie_basis(dir);
    let (cr, sr) = (roll.cos(), roll.sin());
    let (r0, r1) = (b0 * cr + b1 * sr, b1 * cr - b0 * sr);
    Some([local.dot(r0) / (reach * 2.0) + 0.5, local.dot(r1) / (reach * 2.0) + 0.5])
}

/// The basis across unit `axis` the shader rebuilds from the axis alone.
fn cookie_basis(axis: Vec3f) -> (Vec3f, Vec3f) {
    let helper = if axis.y.abs() > 0.99 { vec3f(1.0, 0.0, 0.0) } else { vec3f(0.0, 1.0, 0.0) };
    let b0 = Vec3f::cross(helper, axis).normalize();
    (b0, Vec3f::cross(axis, b0))
}

/// A lamp's cookie, by where the lamp stands.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LampCookie {
    at: Vec3f,
    cookie: CookieId,
    roll: f32,
}

/// A lamp within this many metres of a cookie's place wears it.
const LAMP_MATCH: f32 = 0.01;

/// The caustic tile's target and where it lies (caustics.rs fills it,
/// renderer/water.rs links it).
pub(crate) struct CausticLink {
    pub(crate) target: Texture,
    /// (x0, z0, 1 / side, water level).
    pub(crate) rect: [f32; 4],
    /// (on, depth a, depth b, ceiling height) as caustics.rs records them.
    pub(crate) ctl: [f32; 4],
    /// (strength, reflected share, 0, 0).
    pub(crate) look: [f32; 4],
}

/// The renderer's cookies: the atlas, the sun's, the lamps' and the
/// caustics' link. Owned by `ClusteredLights`, bound with the cluster
/// uniforms on every lit lane.
#[derive(Default)]
pub struct Cookies {
    pub atlas: CookieAtlas,
    sun: Option<SunCookie>,
    lamps: Vec<LampCookie>,
    frame_lamps: Vec<LampCookie>,
    /// One record a final light (u0, v0, side, roll), or empty when no lamp
    /// wears a cookie: the cluster table's cookie rows.
    pub(crate) rows: Vec<[f32; 4]>,
    fallback: Option<Texture>,
    pub(crate) caustic: Option<CausticLink>,
}

impl Cookies {
    pub fn insert(&mut self, cx: &mut Cx, pattern: &CookiePattern) -> Option<CookieId> {
        let id = self.atlas.insert(pattern);
        self.prepare(cx);
        id
    }

    /// Free a cookie's cell; the sun and the lamps wearing it go without.
    pub fn remove(&mut self, id: CookieId) {
        self.atlas.remove(id);
        if self.sun.is_some_and(|s| s.cookie == id) { self.sun = None; }
        self.lamps.retain(|l| l.cookie != id);
        self.frame_lamps.retain(|l| l.cookie != id);
    }

    pub fn set_sun(&mut self, sun: Option<SunCookie>) {
        self.sun = sun.filter(|s| {
            let ok = s.valid();
            if !ok && first_report(live_id!(cookie_sun_invalid).0) {
                log!("cookies: a sun cookie with no finite plane or size is left out");
            }
            ok
        });
    }

    pub fn sun(&self) -> Option<SunCookie> {
        self.sun
    }

    /// The lamp standing at `at` wears `cookie` rolled by `roll` radians
    /// (None takes it off). Lamps that move set theirs each frame through
    /// `add_frame_lamp`.
    pub fn set_lamp(&mut self, at: Vec3f, cookie: Option<(CookieId, f32)>) {
        self.lamps.retain(|l| (l.at - at).length() > LAMP_MATCH);
        if let Some((cookie, roll)) = cookie {
            self.lamps.push(LampCookie { at, cookie, roll });
        }
    }

    /// This frame's lamp at `at` wears `cookie` (a torch, a swinging lamp).
    pub fn add_frame_lamp(&mut self, at: Vec3f, cookie: CookieId, roll: f32) {
        self.frame_lamps.push(LampCookie { at, cookie, roll });
    }

    /// Records for the frame's final lights (their table order); the
    /// frame's own lamps are used up.
    pub(crate) fn match_lights(&mut self, lights: &[LmLight]) {
        self.rows.clear();
        let worn = self.lamps.iter().chain(&self.frame_lamps);
        if worn.clone().next().is_some() {
            let mut any = false;
            for l in lights {
                let spot = l.area.is_none() && l.cone.is_some();
                let row = worn.clone().filter(|_| spot).find(|c| (c.at - l.pos).length() <= LAMP_MATCH).map_or([0.0; 4], |c| {
                    any = true;
                    let r = c.cookie.rect();
                    [r[0], r[1], r[2], c.roll]
                });
                self.rows.push(row);
            }
            if !any { self.rows.clear(); }
        }
        self.frame_lamps.clear();
    }

    /// Upload a changed atlas and make the white stand-in.
    pub(crate) fn prepare(&mut self, cx: &mut Cx) {
        self.atlas.prepare(cx);
        if self.fallback.is_none() {
            self.fallback = Some(Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
                width: 1, height: 1, data: Some(vec![0xffff_ffff]), updated: TextureUpdated::Full,
            }));
        }
    }

    /// The cookies alone (no caustics): what the caustic target starts from.
    pub(crate) fn static_texture(&self) -> Option<&Texture> {
        self.atlas.texture.as_ref()
    }

    pub(crate) fn set_caustics(&mut self, link: Option<CausticLink>) {
        self.caustic = link;
    }

    /// Bind the atlas and its uniforms on a lane (or the fog march) that
    /// reads it; `eye` is the true world camera.
    pub(crate) fn bind(&self, cx: &Cx, vars: &mut DrawVars, eye: [f32; 4]) {
        let caustic = self.caustic.as_ref();
        let texture = caustic.map(|c| &c.target).or(self.atlas.texture.as_ref()).or(self.fallback.as_ref());
        let Some(texture) = texture else {
            vars.set_uniform(cx, live_id!(cookie_sun_tile), &[0.0; 4]);
            vars.set_uniform(cx, live_id!(caustic_ctl), &[0.0; 4]);
            return;
        };
        crate::fast_gi::bind_texture(cx, vars, live_id!(cookie_atlas), texture);
        let atlas = self.atlas.texture.is_some();
        match self.sun.filter(|_| atlas) {
            Some(s) => {
                let (u, v) = (s.right / s.size.x, s.up / s.size.y);
                let r = s.cookie.rect();
                vars.set_uniform(cx, live_id!(cookie_sun_o), &[s.origin.x, s.origin.y, s.origin.z, s.strength.clamp(0.0, 1.0)]);
                vars.set_uniform(cx, live_id!(cookie_sun_u), &[u.x, u.y, u.z, if s.repeat { 1.0 } else { 0.0 }]);
                vars.set_uniform(cx, live_id!(cookie_sun_v), &[v.x, v.y, v.z, 0.0]);
                vars.set_uniform(cx, live_id!(cookie_sun_tile), &[r[0], r[1], r[2], 1.0]);
                vars.set_uniform(cx, live_id!(cookie_eye), &[eye[0], eye[1], eye[2], s.texel()]);
            }
            None => {
                vars.set_uniform(cx, live_id!(cookie_sun_tile), &[0.0; 4]);
                vars.set_uniform(cx, live_id!(cookie_eye), &[eye[0], eye[1], eye[2], 1.0]);
            }
        }
        match caustic {
            Some(c) => {
                vars.set_uniform(cx, live_id!(caustic_rect), &c.rect);
                vars.set_uniform(cx, live_id!(caustic_ctl), &c.ctl);
                vars.set_uniform(cx, live_id!(caustic_look), &c.look);
            }
            None => vars.set_uniform(cx, live_id!(caustic_ctl), &[0.0; 4]),
        }
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*

    // The cookie atlas's readers. A lane spreads this, declares
    // `cookie_atlas: texture_2d(float)` and installs `cookie_sun`,
    // `cookie_lamp` and `cookie_lift` over ClusteredLighting's
    // `sun_cookie`, `cluster_cookie` and `caustic_lift` (white, white,
    // none). Needs `light_dir` (toward the sun) and the cluster table.
    mod.draw.SceneCookies = {
        // The sun's tile: its plane's middle and strength; right / width
        // and repeat; up / height; its cell (u0, v0, side) and on.
        cookie_sun_o: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        cookie_sun_u: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        cookie_sun_v: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        cookie_sun_tile: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The eye (world) and the metres a sun cookie texel spans.
        cookie_eye: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        // The caustic tile (caustics.rs): (x0, z0, 1 / side, water level),
        // (on, depth a, depth b, ceiling height), (strength, reflected share).
        caustic_rect: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        caustic_ctl: uniform(vec4(0.0, 1.0, 4.0, 2.5))
        caustic_look: uniform(vec4(0.0, 0.0, 0.0, 0.0))

        // The level a texel of `texel` metres reads at: about a pixel on
        // screen, or coarser where `blur` texels soften it.
        cookie_lod: fn(wp: vec3, texel: float, blur: float) -> float {
            let seen = length(wp - self.cookie_eye.xyz) * #(crate::cookies::PIXEL_ANGLE) / max(texel, 0.000001)
            return clamp(log2(max(max(seen, blur), 1.0)), 0.0, #(crate::cookies::MAX_LOD))
        }
        // A cell's (corner, side) transmittance at uv across it, inset half
        // a texel of the level so no neighbour bleeds in.
        cookie_cell: fn(cell: vec3, uv: vec2, lod: float) -> vec3 {
            let inset = exp2(lod) * 0.5 / #(crate::cookies::ATLAS_F)
            let at = cell.xy + clamp(uv * cell.z, vec2(inset, inset), vec2(cell.z - inset, cell.z - inset))
            return self.cookie_atlas.sample_lod(at, lod).xyz
        }
        cookie_sun_plane: fn(wp: vec3) -> vec3 {
            if self.cookie_sun_tile.w < 0.5 { return vec3(1.0, 1.0, 1.0) }
            let toward = normalize(self.light_dir)
            let normal = cross(self.cookie_sun_u.xyz, self.cookie_sun_v.xyz)
            let facing = dot(toward, normal)
            if abs(facing) < 0.0001 { return vec3(1.0, 1.0, 1.0) }
            // Back along the sun's ray from the receiver to the plane.
            let t = dot(self.cookie_sun_o.xyz - wp, normal) / facing
            if t <= 0.0 { return vec3(1.0, 1.0, 1.0) }
            let q = wp + toward * t - self.cookie_sun_o.xyz
            var uv = vec2(dot(q, self.cookie_sun_u.xyz), dot(q, self.cookie_sun_v.xyz)) + vec2(0.5, 0.5)
            if self.cookie_sun_u.w > 0.5 {
                uv = fract(uv)
            } else if uv.x < 0.0 || uv.y < 0.0 || uv.x > 1.0 || uv.y > 1.0 {
                return vec3(1.0, 1.0, 1.0)
            }
            // The sun's disc blurs the pattern with the distance behind the plane.
            let texel = self.cookie_eye.w
            let lod = self.cookie_lod(wp, texel, t * #(crate::cookies::SUN_DISC) / max(texel, 0.000001))
            return mix(vec3(1.0, 1.0, 1.0), self.cookie_cell(self.cookie_sun_tile.xyz, uv, lod), self.cookie_sun_o.w)
        }
        caustic_uv: fn(wp: vec3) -> vec2 {
            return (wp.xz - self.caustic_rect.xy) * self.caustic_rect.z
        }
        caustic_inside: fn(uv: vec2) -> float {
            return step(0.0, uv.x) * step(uv.x, 1.0) * step(0.0, uv.y) * step(uv.y, 1.0)
        }
        // The water's focus of the sun at a point under it: 1 is the light
        // flat water lets through (the tile holds a quarter of it).
        caustic_gain: fn(wp: vec3) -> float {
            if self.caustic_ctl.x < 0.5 { return 1.0 }
            let depth = self.caustic_rect.w - wp.y
            if depth <= 0.0 { return 1.0 }
            let uv = self.caustic_uv(wp)
            if self.caustic_inside(uv) < 0.5 { return 1.0 }
            let c = self.cookie_atlas.sample_lod(uv * #(crate::cookies::CAUSTIC_SPAN), 0.0) * 4.0
            var i = mix(1.0, c.x, clamp(depth / max(self.caustic_ctl.y, 0.001), 0.0, 1.0))
            i = mix(i, c.y, clamp((depth - self.caustic_ctl.y) / max(self.caustic_ctl.z - self.caustic_ctl.y, 0.001), 0.0, 1.0))
            // Deeper still, the focus spreads into an even light.
            i = mix(i, 1.0, clamp((depth - self.caustic_ctl.z) / max(self.caustic_ctl.z * 2.0, 0.001), 0.0, 1.0))
            return mix(1.0, i, self.caustic_look.x)
        }
        // The sun as the sun's cookie and the water let it through.
        cookie_sun: fn(wp: vec3, n: vec3) -> vec3 {
            return self.cookie_sun_plane(wp) * self.caustic_gain(wp)
        }
        // The sun the water's surface throws up onto a surface above it
        // that faces back down the mirrored ray, per unit sun colour.
        cookie_lift: fn(wp: vec3, n: vec3) -> vec3 {
            if self.caustic_ctl.x < 0.5 || self.caustic_look.y <= 0.0 { return vec3(0.0, 0.0, 0.0) }
            let height = wp.y - self.caustic_rect.w
            if height <= 0.02 { return vec3(0.0, 0.0, 0.0) }
            let uv = self.caustic_uv(wp)
            if self.caustic_inside(uv) < 0.5 { return vec3(0.0, 0.0, 0.0) }
            let toward = normalize(self.light_dir)
            let mirrored = vec3(0.0 - toward.x, toward.y, 0.0 - toward.z)
            let facing = max(0.0 - dot(n, mirrored), 0.0)
            let h = self.caustic_ctl.w
            let fade = smoothstep(0.02, 0.4, height) * (1.0 - smoothstep(h, h * 3.0, height))
            let c = self.cookie_atlas.sample_lod(uv * #(crate::cookies::CAUSTIC_SPAN), 0.0).z * 4.0
            let s = c * facing * fade * self.caustic_look.y * self.caustic_look.x
            return vec3(s, s, s)
        }
        // A spot lamp's gobo: its record (u0, v0, side, roll) follows the
        // table's lamps (cluster_tex.w, 0 for none); white for any other light.
        cookie_lamp: fn(index: float, wp: vec3, pos: vec4, color: vec4, direction: vec4) -> vec3 {
            if self.cluster_tex.w < 0.5 { return vec3(1.0, 1.0, 1.0) }
            if direction.w < -4.5 || (direction.w < 0.0 && direction.w > -2.5) { return vec3(1.0, 1.0, 1.0) }
            let rec = self.cluster_fetch(self.cluster_tex.w + index)
            if rec.z <= 0.0 { return vec3(1.0, 1.0, 1.0) }
            let axis = direction.xyz
            let local = wp - pos.xyz
            let along = dot(local, axis)
            if along <= 0.0001 { return vec3(0.0, 0.0, 0.0) }
            let c = clamp(color.w, 0.05, 0.9999)
            let reach = along * sqrt(1.0 - c * c) / c
            var helper = vec3(0.0, 1.0, 0.0)
            if abs(axis.y) > 0.99 { helper = vec3(1.0, 0.0, 0.0) }
            let b0 = normalize(cross(helper, axis))
            let b1 = cross(axis, b0)
            let cr = cos(rec.w)
            let sr = sin(rec.w)
            let r0 = b0 * cr + b1 * sr
            let r1 = b1 * cr - b0 * sr
            let uv = vec2(dot(local, r0), dot(local, r1)) / (reach * 2.0) + vec2(0.5, 0.5)
            let texel = reach * 2.0 / (rec.z * #(crate::cookies::ATLAS_F))
            return self.cookie_cell(rec.xyz, uv, self.cookie_lod(wp, texel, 0.0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_tile_the_atlas_around_the_caustic_tile() {
        let mut atlas = CookieAtlas::default();
        let mut ids = Vec::new();
        while let Some(id) = atlas.insert(&CookiePattern::Bars { count: 4, width: 0.3 }) {
            ids.push(id);
        }
        assert_eq!(ids.len(), GRID * GRID - CAUSTIC_CELLS * CAUSTIC_CELLS, "twelve cookie cells");
        let span = CAUSTIC_SPAN as f32;
        for id in &ids {
            let [u, v, side] = id.rect();
            assert_eq!(side, 0.25);
            assert!(u >= span || v >= span, "{id:?} stays out of the caustic tile");
            assert!(u + side <= 1.0 && v + side <= 1.0);
        }
        atlas.remove(ids[3]);
        assert_eq!(atlas.insert(&CookiePattern::Blinds { slats: 8, open: 0.5 }), Some(ids[3]), "a freed cell is reused");
    }

    #[test]
    fn the_lod_follows_the_screen_footprint_and_the_penumbra() {
        // A centimetre texel a metre away is under a pixel: level 0.
        assert_eq!(cookie_lod(1.0, 0.01, 0.0), 0.0);
        // Eight texels to a pixel read three levels down.
        let seen = 8.0 * 0.01 / PIXEL_ANGLE as f32;
        assert!((cookie_lod(seen, 0.01, 0.0) - 3.0).abs() < 1.0e-4);
        // A penumbra of four texels reads at level 2 however near the eye.
        assert!((cookie_lod(0.1, 0.01, 4.0) - 2.0).abs() < 1.0e-5);
        assert_eq!(cookie_lod(1.0e6, 0.01, 0.0), MAX_LOD as f32, "clamped to the coarsest level a cell keeps");
        // The atlas keeps that level: a cell is 16 texels there.
        let chain = mip_chain(&vec![0xff80_4020; ATLAS * ATLAS], ATLAS, MIP_LEVELS);
        let texels: usize = (0..=MIP_LEVELS).map(|l| (ATLAS >> l) * (ATLAS >> l)).sum();
        assert_eq!(chain.len(), texels);
        assert_eq!(*chain.last().unwrap(), 0xff80_4020, "a flat level stays flat");
        assert!(CELL >> (MAX_LOD as usize) >= 16);
    }

    #[test]
    fn stained_glass_colours_the_floor_behind_the_window() {
        let red = [0.9, 0.1, 0.1];
        let blue = [0.1, 0.2, 0.9];
        let mut cookies = Cookies::default();
        let id = cookies.atlas.insert(&CookiePattern::StainedGlass { columns: 2, rows: 1, frame: 0.1, panes: vec![red, blue] }).unwrap();
        // A 2 m x 1 m window in the wall x = 0 (facing +x), its middle 2 m up;
        // the sun low in the +x sky, 45 degrees up.
        let window = SunCookie::window(id, vec3f(0.0, 2.0, 0.0), vec3f(0.0, 0.0, 1.0), vec3f(0.0, 1.0, 0.0), vec2f(2.0, 1.0));
        let toward = vec3f(1.0, 1.0, 0.0).normalize();
        // On the floor inside (x < 0), the window lands 2 m in: the pane
        // left of the middle (z < 0) is red, the right blue.
        let (uv, t) = window.project(toward, vec3f(-2.0, 0.0, -0.5)).expect("the floor behind the window is lit through it");
        assert!((uv[0] - 0.25).abs() < 1.0e-5 && (uv[1] - 0.5).abs() < 1.0e-5, "{uv:?}");
        assert!((t - 2.0 * 2f32.sqrt()).abs() < 1.0e-4, "the ray back to the glass: {t}");
        let lit = cookies.atlas.sample(id, uv[0], uv[1]);
        for k in 0..3 { assert!((lit[k] - red[k]).abs() < 0.01, "red pane: {lit:?}"); }
        let (uv, _) = window.project(toward, vec3f(-2.0, 0.0, 0.5)).unwrap();
        let lit = cookies.atlas.sample(id, uv[0], uv[1]);
        for k in 0..3 { assert!((lit[k] - blue[k]).abs() < 0.01, "blue pane: {lit:?}"); }
        // The lead between the panes casts black; the floor outside the
        // window's projection and the sun's side of the wall see no cookie.
        let (uv, _) = window.project(toward, vec3f(-2.0, 0.0, 0.0)).unwrap();
        assert_eq!(cookies.atlas.sample(id, uv[0], uv[1]), [0.0; 3]);
        assert!(window.project(toward, vec3f(-2.0, 0.0, 3.0)).is_none());
        assert!(window.project(toward, vec3f(2.0, 0.0, 0.0)).is_none());
        // A canopy repeats: one tile over and the same spot.
        let canopy = SunCookie::canopy(id, 10.0, 4.0);
        let up = vec3f(0.0, 1.0, 0.0);
        let (a, _) = canopy.project(up, vec3f(1.0, 0.0, 1.0)).unwrap();
        let (b, _) = canopy.project(up, vec3f(5.0, 0.0, 1.0)).unwrap();
        assert!((a[0] - b[0]).abs() < 1.0e-5 && (a[1] - b[1]).abs() < 1.0e-5);
    }

    #[test]
    fn a_spot_cookie_spans_its_cone_and_lamps_match_by_place() {
        let (pos, dir) = (vec3f(0.0, 5.0, 0.0), vec3f(0.0, -1.0, 0.0));
        let cos_outer = 45f32.to_radians().cos();
        // Under the lamp: the middle of the tile; at the cone's edge: its edge.
        let mid = spot_cookie_uv(pos, dir, cos_outer, 0.0, vec3f(0.0, 0.0, 0.0)).unwrap();
        assert!((mid[0] - 0.5).abs() < 1.0e-5 && (mid[1] - 0.5).abs() < 1.0e-5);
        let edge = spot_cookie_uv(pos, dir, cos_outer, 0.0, vec3f(5.0, 0.0, 0.0)).unwrap();
        assert!(edge.iter().any(|c| (c - 0.0).abs() < 1.0e-4 || (c - 1.0).abs() < 1.0e-4), "{edge:?}");
        assert!(spot_cookie_uv(pos, dir, cos_outer, 0.0, vec3f(0.0, 6.0, 0.0)).is_none(), "behind the lamp");
        // A quarter roll turns the tile a quarter.
        let a = spot_cookie_uv(pos, dir, cos_outer, 0.0, vec3f(2.0, 0.0, 0.0)).unwrap();
        let b = spot_cookie_uv(pos, dir, cos_outer, std::f32::consts::FRAC_PI_2, vec3f(2.0, 0.0, 0.0)).unwrap();
        assert!(((a[1] - 0.5).abs() - (b[0] - 0.5).abs()).abs() < 1.0e-4 && (a[1] - 0.5).abs() > 0.1, "{a:?} {b:?}");
        let mut cookies = Cookies::default();
        let id = cookies.atlas.insert(&CookiePattern::Mullions { columns: 3, rows: 3, frame: 0.1 }).unwrap();
        cookies.set_lamp(pos, Some((id, 0.25)));
        let spot = |at: Vec3f| LmLight { pos: at, color: vec3f(1.0, 1.0, 1.0), radius: 10.0, dir, spot: -1.0, cone: Some((20.0, 45.0)), shadows: false, volumetric: false, area: None };
        let omni = LmLight { cone: None, ..spot(pos) };
        cookies.match_lights(&[omni, spot(vec3f(9.0, 5.0, 0.0)), spot(pos)]);
        let r = id.rect();
        assert_eq!(cookies.rows, vec![[0.0; 4], [0.0; 4], [r[0], r[1], r[2], 0.25]], "only the spot at the cookie's place wears it");
        cookies.match_lights(&[spot(vec3f(9.0, 5.0, 0.0))]);
        assert!(cookies.rows.is_empty(), "no record rows while no lamp wears one");
        cookies.add_frame_lamp(vec3f(9.0, 5.0, 0.0), id, 0.0);
        cookies.match_lights(&[spot(vec3f(9.0, 5.0, 0.0))]);
        assert_eq!(cookies.rows.len(), 1);
        cookies.match_lights(&[spot(vec3f(9.0, 5.0, 0.0))]);
        assert!(cookies.rows.is_empty(), "a frame's lamp lasts one frame");
    }
}
