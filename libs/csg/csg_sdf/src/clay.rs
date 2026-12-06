//! Sparse narrow-band clay in the part's local millimetre frame.
use crate::shape::{smin, P3};
use std::collections::BTreeSet;
use std::sync::Arc;

pub const BRICK_DIM: usize = 8;
pub const DEFAULT_PITCH_MM: f32 = 0.20;
/// The pitches (mm) a part's clay can be baked at.
pub const CLAY_PITCHES_MM: [f32; 4] = [0.10, 0.20, 0.40, 0.80];
/// The finish of clay no stroke gave one: the viewport's filament roughness, no metal.
pub const DEFAULT_ROUGHNESS_U8: u8 = 140;
pub const DEFAULT_METALLIC_U8: u8 = 0;
/// That finish as a clay vertex holds it ([`ClayVertex::uv`]).
const DEFAULT_FINISH_UV: [u16; 2] = [DEFAULT_ROUGHNESS_U8 as u16 * 257, DEFAULT_METALLIC_U8 as u16 * 257];

/// The nearest of [`CLAY_PITCHES_MM`] (the default for a pitch that is no length).
pub fn valid_clay_pitch(pitch: f32) -> f32 {
    if !pitch.is_finite() || pitch <= 0.0 {
        return DEFAULT_PITCH_MM;
    }
    *CLAY_PITCHES_MM.iter().min_by(|a, b| (*a - pitch).abs().total_cmp(&(*b - pitch).abs())).unwrap()
}
pub const BAND_HALF_CELLS: f32 = 4.0;
pub const QUANT_MAX: i16 = 32000;
pub const CHUNK_BRICKS: usize = 8;
pub const CHUNK_CELLS: usize = CHUNK_BRICKS * BRICK_DIM;
pub const MAX_REDISTANCE_PASSES: usize = 12;
pub const UNITS: f64 = QUANT_MAX as f64 / BAND_HALF_CELLS as f64;
pub type Coord = [i32; 3];
type Base<'a> = dyn Fn(P3) -> f64 + 'a;

pub fn quantize_sdf(d_mm: f32, pitch: f32) -> i16 {
    quantize(d_mm as f64, pitch as f64)
}
pub(crate) fn quantize(d: f64, h: f64) -> i16 {
    (d / h * UNITS).round().clamp(-f64::from(QUANT_MAX), f64::from(QUANT_MAX)) as i16
}
pub fn dequantize_sdf(q: i16, pitch: f32) -> f32 {
    (q as f64 * (pitch as f64 / UNITS)) as f32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AbsentBrick {
    DelegateToBase,
    SolidInterior,
    EmptyExterior,
    Pending,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ClayBrick {
    pub sdf: [i16; 512],
    pub max_grad: f32,
    pub rev: u64,
}
#[derive(Clone, Debug, PartialEq)]
pub enum ClayBrickEntry {
    Data(Arc<ClayBrick>),
    Absent(AbsentBrick),
}
impl ClayBrickEntry {
    pub fn voxel(&self, idx: usize) -> Option<i16> {
        match self {
            Self::Data(b) => Some(b.sdf[idx]),
            Self::Absent(AbsentBrick::SolidInterior) => Some(-QUANT_MAX),
            Self::Absent(AbsentBrick::EmptyExterior) => Some(QUANT_MAX),
            _ => None,
        }
    }
    fn gradient(&self) -> f32 {
        match self {
            Self::Data(b) => b.max_grad,
            _ => 1.0,
        }
    }
}
const LIMIT: i32 = 1 << 20;
fn valid(c: Coord) -> bool {
    c.iter().all(|&x| (-LIMIT..LIMIT).contains(&x))
}
pub fn pack_coord(c: Coord) -> u64 {
    assert!(valid(c), "clay brick coordinate exceeds 21 signed bits");
    let [x, y, z] = c.map(|v| (v + LIMIT) as u64);
    (x << 42) | (y << 21) | z
}
pub fn unpack_coord(k: u64) -> Coord {
    [k >> 42, k >> 21, k].map(|v| (v & 0x1fffff) as i32 - LIMIT)
}
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}
fn signature(key: u64, entry: &ClayBrickEntry) -> u64 {
    let mut h = mix(key ^ 0xd64af180953fc739);
    match entry {
        ClayBrickEntry::Data(b) => {
            for four in b.sdf.chunks_exact(4) {
                let word = four[0] as u16 as u64
                    | (four[1] as u16 as u64) << 16
                    | (four[2] as u16 as u64) << 32
                    | (four[3] as u16 as u64) << 48;
                h = mix(h ^ word);
            }
            h
        }
        ClayBrickEntry::Absent(a) => mix(h ^ (1 + *a as u64)),
    }
}

// Bitmap-indexed HAMT. Cached subtree maxima let the root decrease after a local
// redistance. A mutation touches at most thirteen nodes and their immediate children.
#[derive(Clone, Debug)]
enum Node {
    Leaf { key: u64, value: ClayBrickEntry, signature: u64 },
    Branch { bits: u32, kids: Vec<Arc<Node>>, gradient: f32 },
}
fn bit(hash: u64, shift: u32) -> u32 {
    1 << ((hash >> shift) & 31)
}
fn rank(bits: u32, one: u32) -> usize {
    (bits & (one - 1)).count_ones() as usize
}
impl Node {
    fn gradient(&self) -> f32 {
        match self {
            Self::Leaf { value, .. } => value.gradient(),
            Self::Branch { gradient, .. } => *gradient,
        }
    }
    fn put(node: &mut Arc<Node>, key: u64, hash: u64, shift: u32, leaf: Arc<Node>) -> Option<u64> {
        match Arc::make_mut(node) {
            Self::Leaf { key: stored, signature, .. } if *stored == key => {
                let old = *signature;
                *node = leaf;
                Some(old)
            }
            Self::Leaf { key: stored, .. } => {
                let old_bit = bit(mix(*stored), shift);
                *node = Arc::new(Self::Branch { bits: old_bit, gradient: node.gradient(), kids: vec![node.clone()] });
                Self::put(node, key, hash, shift, leaf)
            }
            Self::Branch { bits, kids, gradient } => {
                let b = bit(hash, shift);
                let i = rank(*bits, b);
                let old = if *bits & b == 0 {
                    *bits |= b;
                    kids.insert(i, leaf);
                    None
                } else {
                    Self::put(&mut kids[i], key, hash, shift + 5, leaf)
                };
                *gradient = kids.iter().map(|n| n.gradient()).fold(1.0, f32::max);
                old
            }
        }
    }
    fn remove(node: &mut Arc<Node>, key: u64, hash: u64, shift: u32) -> (bool, Option<u64>) {
        match Arc::make_mut(node) {
            Self::Leaf { key: k, signature, .. } => (*k == key, (*k == key).then_some(*signature)),
            Self::Branch { bits, kids, gradient } => {
                let b = bit(hash, shift);
                if *bits & b == 0 {
                    return (false, None);
                }
                let i = rank(*bits, b);
                let (dead, old) = Self::remove(&mut kids[i], key, hash, shift + 5);
                if dead {
                    kids.remove(i);
                    *bits ^= b;
                }
                if kids.is_empty() {
                    return (true, old);
                }
                *gradient = kids.iter().map(|n| n.gradient()).fold(1.0, f32::max);
                if kids.len() == 1 && matches!(*kids[0], Self::Leaf { .. }) {
                    *node = kids[0].clone();
                }
                (false, old)
            }
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct PBrickMap {
    root: Option<Arc<Node>>,
    len: usize,
    signature: u64,
}
impl PBrickMap {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// What the map holds: equal maps, equal signatures (a brick's `rev` and gradient are not in it).
    pub fn signature(&self) -> u64 {
        self.signature
    }
    pub fn get(&self, coord: Coord) -> Option<&ClayBrickEntry> {
        if !valid(coord) {
            return None;
        }
        let key = pack_coord(coord);
        let mut hash = mix(key);
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf { key: k, value, .. } => return (*k == key).then_some(value),
                Node::Branch { bits, kids, .. } => {
                    let b = bit(hash, 0);
                    if bits & b == 0 {
                        return None;
                    }
                    node = &kids[rank(*bits, b)];
                    hash >>= 5;
                }
            }
        }
    }
    pub fn insert(&mut self, coord: Coord, entry: ClayBrickEntry) {
        let key = pack_coord(coord);
        let sig = signature(key, &entry);
        let leaf = Arc::new(Node::Leaf { key, value: entry, signature: sig });
        let old = if let Some(root) = &mut self.root {
            Node::put(root, key, mix(key), 0, leaf)
        } else {
            self.root = Some(leaf);
            None
        };
        self.len += usize::from(old.is_none());
        self.signature ^= old.unwrap_or(0) ^ sig;
    }
    pub fn remove(&mut self, coord: Coord) {
        let Some(root) = &mut self.root else { return };
        let key = pack_coord(coord);
        let (empty, old) = Node::remove(root, key, mix(key), 0);
        if empty {
            self.root = None;
        }
        if let Some(sig) = old {
            self.len -= 1;
            self.signature ^= sig;
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = (Coord, &ClayBrickEntry)> {
        let mut stack: Vec<_> = self.root.as_deref().into_iter().collect();
        std::iter::from_fn(move || {
            while let Some(node) = stack.pop() {
                match node {
                    Node::Leaf { key, value, .. } => return Some((unpack_coord(*key), value)),
                    Node::Branch { kids, .. } => stack.extend(kids.iter().rev().map(Arc::as_ref)),
                }
            }
            None
        })
    }
}

/// The colour an unpainted clay vertex is baked with when its caller names none.
pub const CLAY_BASE_RGBA: [u8; 4] = [192, 166, 146, 255];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoftColorBrick {
    /// Per-voxel sRGB RGB + coverage alpha (0 = base part color, 255 = full painted color).
    pub rgba: [[u8; 4]; 512],
    pub rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClayColorEntry {
    /// Uniform RGBA across all 512 voxels (0 texel heap allocation).
    Solid([u8; 4]),
    /// Per-voxel RGBA8 narrow-band color brick (2 KB).
    Soft(Arc<SoftColorBrick>),
}
impl ClayColorEntry {
    pub(crate) fn voxel(&self, idx: usize) -> [u8; 4] {
        match self {
            Self::Solid(c) => *c,
            Self::Soft(b) => b.rgba[idx],
        }
    }
    pub(crate) fn texels(&self) -> [[u8; 4]; 512] {
        match self {
            Self::Solid(c) => [*c; 512],
            Self::Soft(b) => b.rgba,
        }
    }
}
fn color_signature(key: u64, entry: &ClayColorEntry) -> u64 {
    let mut h = mix(key ^ 0x51ed_270b_1c0f_fee5);
    match entry {
        ClayColorEntry::Solid(c) => mix(h ^ (1 << 32) ^ u64::from(u32::from_le_bytes(*c))),
        ClayColorEntry::Soft(b) => {
            for two in b.rgba.chunks_exact(2) {
                h = mix(h ^ u64::from(u32::from_le_bytes(two[0])) ^ (u64::from(u32::from_le_bytes(two[1])) << 32));
            }
            h
        }
    }
}

#[derive(Clone, Debug)]
enum ColorNode {
    Leaf { key: u64, value: ClayColorEntry, signature: u64 },
    Branch { bits: u32, kids: Vec<Arc<ColorNode>> },
}
impl ColorNode {
    fn put(node: &mut Arc<ColorNode>, key: u64, hash: u64, shift: u32, leaf: Arc<ColorNode>) -> Option<u64> {
        match Arc::make_mut(node) {
            Self::Leaf { key: stored, signature, .. } if *stored == key => {
                let old = *signature;
                *node = leaf;
                Some(old)
            }
            Self::Leaf { key: stored, .. } => {
                let old_bit = bit(mix(*stored), shift);
                *node = Arc::new(Self::Branch { bits: old_bit, kids: vec![node.clone()] });
                Self::put(node, key, hash, shift, leaf)
            }
            Self::Branch { bits, kids } => {
                let b = bit(hash, shift);
                let i = rank(*bits, b);
                if *bits & b == 0 {
                    *bits |= b;
                    kids.insert(i, leaf);
                    None
                } else {
                    Self::put(&mut kids[i], key, hash, shift + 5, leaf)
                }
            }
        }
    }
    fn remove(node: &mut Arc<ColorNode>, key: u64, hash: u64, shift: u32) -> (bool, Option<u64>) {
        match Arc::make_mut(node) {
            Self::Leaf { key: k, signature, .. } => (*k == key, (*k == key).then_some(*signature)),
            Self::Branch { bits, kids } => {
                let b = bit(hash, shift);
                if *bits & b == 0 {
                    return (false, None);
                }
                let i = rank(*bits, b);
                let (dead, old) = Self::remove(&mut kids[i], key, hash, shift + 5);
                if dead {
                    kids.remove(i);
                    *bits ^= b;
                }
                if kids.is_empty() {
                    return (true, old);
                }
                if kids.len() == 1 && matches!(*kids[0], Self::Leaf { .. }) {
                    *node = kids[0].clone();
                }
                (false, old)
            }
        }
    }
}

/// Clay colour by brick, persistent like [`PBrickMap`]: a clone shares every node, and a
/// write copies only the path to its brick.
#[derive(Clone, Default, Debug)]
pub struct PColorBrickMap {
    root: Option<Arc<ColorNode>>,
    len: usize,
    signature: u64,
}
impl PColorBrickMap {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// What the map holds: equal maps, equal signatures (a brick's `rev` is not in it).
    pub fn signature(&self) -> u64 {
        self.signature
    }
    pub fn get(&self, coord: Coord) -> Option<&ClayColorEntry> {
        if !valid(coord) {
            return None;
        }
        let key = pack_coord(coord);
        let mut hash = mix(key);
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                ColorNode::Leaf { key: k, value, .. } => return (*k == key).then_some(value),
                ColorNode::Branch { bits, kids } => {
                    let b = bit(hash, 0);
                    if bits & b == 0 {
                        return None;
                    }
                    node = &kids[rank(*bits, b)];
                    hash >>= 5;
                }
            }
        }
    }
    pub fn insert(&mut self, coord: Coord, entry: ClayColorEntry) {
        let key = pack_coord(coord);
        let sig = color_signature(key, &entry);
        let leaf = Arc::new(ColorNode::Leaf { key, value: entry, signature: sig });
        let old = if let Some(root) = &mut self.root {
            ColorNode::put(root, key, mix(key), 0, leaf)
        } else {
            self.root = Some(leaf);
            None
        };
        self.len += usize::from(old.is_none());
        self.signature ^= old.unwrap_or(0) ^ sig;
    }
    pub fn remove(&mut self, coord: Coord) {
        let Some(root) = &mut self.root else { return };
        let key = pack_coord(coord);
        let (empty, old) = ColorNode::remove(root, key, mix(key), 0);
        if empty {
            self.root = None;
        }
        if let Some(sig) = old {
            self.len -= 1;
            self.signature ^= sig;
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = (Coord, &ClayColorEntry)> {
        let mut stack: Vec<_> = self.root.as_deref().into_iter().collect();
        std::iter::from_fn(move || {
            while let Some(node) = stack.pop() {
                match node {
                    ColorNode::Leaf { key, value, .. } => return Some((unpack_coord(*key), value)),
                    ColorNode::Branch { kids, .. } => stack.extend(kids.iter().rev().map(Arc::as_ref)),
                }
            }
            None
        })
    }
}

/// The tables clay colour blends through ([`blend_over`]): sRGB byte to linear, and linear (in
/// 4095 steps) back to the byte. A GPU replay uploads them as they are.
pub fn clay_color_tables() -> &'static ([f32; 256], [u8; 4096]) {
    color_tables()
}

/// sRGB byte to linear, and linear (in 4095 steps) back to the byte.
fn color_tables() -> &'static ([f32; 256], [u8; 4096]) {
    static TABLES: std::sync::OnceLock<([f32; 256], [u8; 4096])> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let linear = std::array::from_fn(|i| {
            let s = i as f32 / 255.;
            if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        });
        (linear, std::array::from_fn(|i| crate::strokes::srgb_u8(i as f32 / 4095.)))
    })
}

/// `src`'s colour laid over `dst` with weight `w`, in premultiplied linear light: coverage
/// grows as Porter-Duff over, and a full weight takes the swatch exactly.
fn blend_over(dst: [u8; 4], src: [u8; 4], w: f32) -> [u8; 4] {
    if w >= 0.999 {
        return [src[0], src[1], src[2], 255];
    }
    let da = f32::from(dst[3]) / 255.;
    let keep = da * (1. - w);
    let alpha = w + keep;
    let coverage = (alpha * 255.).round() as u8;
    if dst[3] == 0 || dst[..3] == src[..3] {
        return [src[0], src[1], src[2], coverage];
    }
    let (linear, srgb) = color_tables();
    let channel = |k: usize| {
        let c = (linear[src[k] as usize] * w + linear[dst[k] as usize] * keep) / alpha;
        srgb[(c * 4095.).round().clamp(0., 4095.) as usize]
    };
    [channel(0), channel(1), channel(2), coverage]
}

/// `src` (`[roughness, metallic]`) laid over a finish texel (`[roughness, metallic, 0, coverage]`)
/// with weight `w`: coverage grows as Porter-Duff over, the values mix as they are (no gamma).
fn blend_finish(dst: [u8; 4], src: [u8; 2], w: f32) -> [u8; 4] {
    if w >= 0.999 {
        return [src[0], src[1], 0, 255];
    }
    let keep = f32::from(dst[3]) / 255. * (1. - w);
    let alpha = w + keep;
    let channel = |k: usize| ((f32::from(src[k]) * w + f32::from(dst[k]) * keep) / alpha).round() as u8;
    [channel(0), channel(1), 0, (alpha * 255.).round() as u8]
}

/// A sampled clay finish (`[roughness, metallic, 0, coverage]`) over the part's own, by its
/// coverage, as a clay vertex holds it: `[roughness, metallic]` in 0..=65535.
pub fn composite_clay_finish(finish_rgba: [u8; 4], base_finish: [u8; 2]) -> [u16; 2] {
    let a = i32::from(finish_rgba[3]);
    [0, 1].map(|k| ((i32::from(base_finish[k]) * (255 - a) + i32::from(finish_rgba[k]) * a + 127) / 255) as u16 * 257)
}

/// A texel map at canonical `p`: trilinear over the lattice, each texel weighted by its
/// coverage (`[0; 4]` where none has any).
fn sample_texels(map: &PColorBrickMap, h: f64, p: P3) -> [u8; 4] {
    if map.is_empty() {
        return [0; 4];
    }
    let grid = p.map(|c| c / h);
    let v = grid.map(|c| c.floor() as i32);
    let t: [f32; 3] = std::array::from_fn(|k| (grid[k] - f64::from(v[k])) as f32);
    let primary_coord = brick_at(v);
    let primary = map.get(primary_coord);
    let mut sum = [0f32; 4];
    for i in 0..8 {
        let off = corner(i);
        let point = add(v, off);
        let coord = brick_at(point);
        let entry = if coord == primary_coord { primary } else { map.get(coord) };
        let Some(c) = entry.map(|e| e.voxel(local_index(point))).filter(|c| c[3] != 0) else { continue };
        let weight = (0..3).map(|k| if off[k] == 0 { 1. - t[k] } else { t[k] }).product::<f32>() * f32::from(c[3]) / 255.;
        for k in 0..3 {
            sum[k] += weight * f32::from(c[k]);
        }
        sum[3] += weight;
    }
    let alpha = (sum[3] * 255.).round() as u8;
    if alpha == 0 {
        return [0; 4];
    }
    [0, 1, 2, 3].map(|k| if k == 3 { alpha } else { (sum[k] / sum[3]).round() as u8 })
}

/// One brick's texels into `map`: a uniform brick as its one value, one with no coverage not
/// at all.
fn put_texels(map: &mut PColorBrickMap, b: Coord, rgba: [[u8; 4]; 512], rev: u64) {
    if rgba.iter().all(|c| *c == rgba[0]) {
        if rgba[0][3] == 0 {
            map.remove(b);
        } else {
            map.insert(b, ClayColorEntry::Solid(rgba[0]));
        }
    } else {
        map.insert(b, ClayColorEntry::Soft(Arc::new(SoftColorBrick { rgba, rev })));
    }
}

/// A sampled clay colour over an opaque base, by its coverage.
pub fn composite_clay_color(color: [u8; 4], base: [u8; 4]) -> [u8; 4] {
    match color[3] {
        0 => base,
        255 => [color[0], color[1], color[2], base[3]],
        a => {
            let lerp = |k: usize| ((i32::from(base[k]) * (255 - i32::from(a)) + i32::from(color[k]) * i32::from(a) + 127) / 255) as u8;
            [lerp(0), lerp(1), lerp(2), base[3]]
        }
    }
}

/// Right-handed orthonormal rigid frame in part-local mm (`u x v = normal`): a B-rep face's
/// frame as plain data, the same four vectors as the graph's `RigidFaceFrame`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidPose {
    pub origin: P3,
    pub u: P3,
    pub v: P3,
    pub normal: P3,
}

/// The rigid map that moves nothing, as three rows `[r0 r1 r2 t]`.
pub const IDENTITY_RIGID: [[f64; 4]; 3] = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];

impl RigidPose {
    pub const IDENTITY: Self = Self { origin: [0.0; 3], u: [1.0, 0.0, 0.0], v: [0.0, 1.0, 0.0], normal: [0.0, 0.0, 1.0] };

    /// The rigid map carrying a point anchored to `self` along to `next`, as three rows
    /// `[r0 r1 r2 t]`: `next.from_local(self.to_local(p)) == apply_rigid(&self.delta_to(next), p)`.
    pub fn delta_to(&self, next: &RigidPose) -> [[f64; 4]; 3] {
        let mut m = [[0.0; 4]; 3];
        for i in 0..3 {
            for j in 0..3 {
                m[i][j] = next.u[i] * self.u[j] + next.v[i] * self.v[j] + next.normal[i] * self.normal[j];
            }
        }
        for i in 0..3 {
            m[i][3] = next.origin[i] - (m[i][0] * self.origin[0] + m[i][1] * self.origin[1] + m[i][2] * self.origin[2]);
        }
        m
    }

    /// Whether `self.delta_to(other)` is within `eps` (mm, and radians) of the identity.
    pub fn approx_eq(&self, other: &RigidPose, eps: f64) -> bool {
        let m = self.delta_to(other);
        (0..3).all(|i| (0..4).all(|j| (m[i][j] - IDENTITY_RIGID[i][j]).abs() <= eps))
    }

    /// A hash of the twelve coordinates (`-0.0` as `0.0`).
    pub fn hash_u64(&self) -> u64 {
        hash_f64s(self.origin.iter().chain(&self.u).chain(&self.v).chain(&self.normal).copied())
    }

    /// Whether every coordinate is finite.
    pub fn is_finite(&self) -> bool {
        self.origin.iter().chain(&self.u).chain(&self.v).chain(&self.normal).all(|c| c.is_finite())
    }
}

fn hash_f64s(values: impl Iterator<Item = f64>) -> u64 {
    values.fold(0xcbf2_9ce4_8422_2325u64, |h, c| {
        let c = if c == 0.0 { 0.0 } else { c };
        c.to_bits().to_le_bytes().iter().fold(h, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3))
    })
}

/// `m * [p, 1]`.
pub fn apply_rigid(m: &[[f64; 4]; 3], p: P3) -> P3 {
    std::array::from_fn(|i| m[i][0] * p[0] + m[i][1] * p[1] + m[i][2] * p[2] + m[i][3])
}

/// `m`'s rotation alone on a direction.
pub fn apply_rigid_dir(m: &[[f64; 4]; 3], d: P3) -> P3 {
    std::array::from_fn(|i| m[i][0] * d[0] + m[i][1] * d[1] + m[i][2] * d[2])
}

/// The box of a box's eight corners under `m`.
pub fn transform_aabb(bounds: Option<(P3, P3)>, m: &[[f64; 4]; 3]) -> Option<(P3, P3)> {
    let (lo, hi) = bounds?;
    let (mut min, mut max) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for c in 0..8 {
        let q = apply_rigid(m, std::array::from_fn(|k| if c & (1 << k) == 0 { lo[k] } else { hi[k] }));
        for k in 0..3 {
            min[k] = min[k].min(q[k]);
            max[k] = max[k].max(q[k]);
        }
    }
    Some((min, max))
}

/// A modelling feature as plain data (the graph's `FeatureRef`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AnchorFeature {
    pub id: String,
    pub instance: u32,
}

/// A generator's face as plain data (the graph's `Face`, in its order).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnchorFace {
    Top = 0,
    Bottom = 1,
    Left = 2,
    Right = 3,
    Front = 4,
    Back = 5,
    Wall = 6,
    Start = 7,
    End = 8,
    Cut = 9,
    Floor = 10,
}

impl AnchorFace {
    pub const ALL: [AnchorFace; 11] = [
        AnchorFace::Top,
        AnchorFace::Bottom,
        AnchorFace::Left,
        AnchorFace::Right,
        AnchorFace::Front,
        AnchorFace::Back,
        AnchorFace::Wall,
        AnchorFace::Start,
        AnchorFace::End,
        AnchorFace::Cut,
        AnchorFace::Floor,
    ];
}

/// A face's role as plain data: the graph's `Role` without the step keys an edit changes
/// (what its `matches_durable` compares).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnchorRole {
    Named(AnchorFace),
    Side(u32),
    Inner(Option<Box<AnchorRole>>),
    Blend(Box<AnchorRole>, Box<AnchorRole>),
    Corner(Vec<AnchorRole>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ClayAnchor {
    PartLocal,
    RigidFaceFrame {
        feature: AnchorFeature,
        role: AnchorRole,
        /// The face's frame (part-local mm) when the island was baked: the canonical frame.
        bake_pose: RigidPose,
        /// The face's frame after the latest regeneration.
        current_pose: RigidPose,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReanchorReason {
    /// The face was split into two or more (a slot cut through it).
    FaceSplit,
    /// The feature or its face is no longer on the body.
    FaceDeleted,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnchorStatus {
    Bound,
    /// The island stays at its last valid pose and never moves to another face. `candidates`
    /// are the faces it could go to, each with its frame; nothing waits on a choice.
    NeedsReanchor { reason: ReanchorReason, candidates: Vec<(u32, RigidPose)> },
}

#[derive(Clone, Debug)]
pub struct ClayIsland {
    pub pitch: f32,
    pub anchor: ClayAnchor,
    pub anchor_status: AnchorStatus,
    /// The field by brick, in the canonical frame (the part's own until its anchor moves).
    pub bricks: PBrickMap,
    /// Each brick's base field as sampled before any dab wrote it (a regeneration's transfer
    /// writes the new base into its dirty bricks): the same bricks as `bricks`.
    pub base_at_bake: PBrickMap,
    /// The canonical lattice domain, including the interpolation cells before the first brick.
    pub local_bounds: Option<(P3, P3)>,
    /// That domain in the part's frame (`from_canonical` of `local_bounds`): what bounds,
    /// extents and [`Self::sample`] read.
    pub bounds: Option<(P3, P3)>,
    /// The rigid map from the canonical frame to the part's (the anchor's bake pose to its
    /// current one); the identity for a part-local or unmoved island.
    pub from_canonical: [[f64; 4]; 3],
    /// Its inverse.
    pub to_canonical: [[f64; 4]; 3],
    pub is_identity_transport: bool,
    pub max_grad: f32,
    pub content_hash: u64,
    pub revision: u64,
    /// Colour by voxel on the field's lattice, sparse: a brick is here once painted.
    pub colors: PColorBrickMap,
    /// Counts the dabs that changed a colour.
    pub color_revision: u64,
    /// The finish by voxel, sparse like `colors`: `[roughness, metallic, 0, coverage]`, a brick
    /// here once a stroke gave it one.
    pub finishes: PColorBrickMap,
    /// Counts the dabs that changed a finish.
    pub finish_revision: u64,
}
pub(crate) fn box_coords(lo: Coord, hi: Coord) -> impl Iterator<Item = Coord> {
    (lo[2]..=hi[2]).flat_map(move |z| (lo[1]..=hi[1]).flat_map(move |y| (lo[0]..=hi[0]).map(move |x| [x, y, z])))
}
/// Canonical brick coordinates covering `[lo, hi]` with the 1-brick collar that
/// [`ClayIsland::materialize_region`] samples.
pub fn region_brick_coords(pitch: f32, lo: P3, hi: P3) -> Vec<Coord> {
    let h = f64::from(pitch);
    let lower = lo.map(|x| (x / (8. * h)).floor() as i32 - 1);
    let upper = hi.map(|x| (x / (8. * h)).floor() as i32 + 1);
    box_coords(lower, upper).collect()
}
fn corner(i: usize) -> Coord {
    [(i & 1) as i32, ((i >> 1) & 1) as i32, ((i >> 2) & 1) as i32]
}
fn add(a: Coord, b: Coord) -> Coord {
    std::array::from_fn(|k| a[k] + b[k])
}
pub(crate) fn brick_at(v: Coord) -> Coord {
    v.map(|c| c.div_euclid(8))
}
fn local_index(v: Coord) -> usize {
    let [x, y, z] = v.map(|c| c.rem_euclid(8) as usize);
    x + 8 * y + 64 * z
}
pub(crate) fn voxel_at(b: Coord, i: usize) -> Coord {
    add(b.map(|c| c * 8), [(i & 7) as i32, ((i >> 3) & 7) as i32, (i >> 6) as i32])
}
fn unit(v: P3) -> P3 {
    let n = v.iter().map(|x| x * x).sum::<f64>().sqrt();
    if n > 0.0 {
        v.map(|x| x / n)
    } else {
        [0., 0., 1.]
    }
}
impl ClayIsland {
    pub fn new(pitch: f32) -> Self {
        assert!(pitch.is_finite() && pitch > 0.);
        Self {
            pitch,
            anchor: ClayAnchor::PartLocal,
            anchor_status: AnchorStatus::Bound,
            bricks: PBrickMap::default(),
            base_at_bake: PBrickMap::default(),
            local_bounds: None,
            bounds: None,
            from_canonical: IDENTITY_RIGID,
            to_canonical: IDENTITY_RIGID,
            is_identity_transport: true,
            max_grad: 1.,
            content_hash: mix(pitch.to_bits() as u64),
            revision: 0,
            colors: PColorBrickMap::default(),
            color_revision: 0,
            finishes: PColorBrickMap::default(),
            finish_revision: 0,
        }
    }
    pub fn slope(&self, base: f64) -> f64 {
        if self.bricks.is_empty() {
            base
        } else {
            (base + 3f64.sqrt() * 2. * BAND_HALF_CELLS as f64).max(self.max_grad as f64).max(1.)
        }
    }
    fn put(&mut self, b: Coord, entry: ClayBrickEntry) {
        let h = self.pitch as f64;
        let lo = b.map(|v| (8 * v - 1) as f64 * h);
        let hi = b.map(|v| (8 * v + 8) as f64 * h);
        let grown = match self.local_bounds {
            None => (lo, hi),
            Some((a, z)) => (std::array::from_fn(|k| lo[k].min(a[k])), std::array::from_fn(|k| hi[k].max(z[k]))),
        };
        if self.local_bounds != Some(grown) {
            self.local_bounds = Some(grown);
            self.bounds = if self.is_identity_transport { Some(grown) } else { transform_aabb(Some(grown), &self.from_canonical) };
        }
        self.bricks.insert(b, entry);
        self.content_hash = self.compute_content_hash();
        self.max_grad = self.bricks.root.as_ref().unwrap().gradient();
        self.revision += 1;
    }
    fn lattice_q(&self, v: Coord, base: &Base<'_>) -> i16 {
        let h = self.pitch as f64;
        self.bricks
            .get(brick_at(v))
            .and_then(|b| b.voxel(local_index(v)))
            .unwrap_or_else(|| quantize(base(v.map(|c| c as f64 * h)), h))
    }
    fn lattice(&self, v: Coord, base: &Base<'_>) -> f64 {
        self.lattice_q(v, base) as f64 * (self.pitch as f64 / UNITS)
    }
    /// The field at part-local `p` over the part-local `base`. Bricks lie in the canonical
    /// frame: a transported island maps `p` into it; the base is always read at `p` itself.
    pub fn sample(&self, p: P3, base: &Base<'_>) -> f64 {
        if self.is_identity_transport {
            return self.sample_canonical(p, base);
        }
        let Some((lo, hi)) = self.bounds else { return base(p) };
        if (0..3).any(|k| p[k] < lo[k] || p[k] > hi[k]) {
            let band = BAND_HALF_CELLS as f64 * self.pitch as f64;
            let e = (0..3).map(|k| (lo[k] - p[k]).max(p[k] - hi[k]).max(0.).powi(2)).sum::<f64>().sqrt();
            return base(p).clamp(-band - e, band + e);
        }
        self.sample_canonical(apply_rigid(&self.to_canonical, p), &|_| base(p))
    }

    /// [`Self::sample`] in the canonical frame: `p` and `base` are both canonical.
    pub fn sample_canonical(&self, p: P3, base: &Base<'_>) -> f64 {
        let Some((lo, hi)) = self.local_bounds else { return base(p) };
        let h = self.pitch as f64;
        let band = BAND_HALF_CELLS as f64 * h;
        if (0..3).any(|k| p[k] < lo[k] || p[k] > hi[k]) {
            let e = (0..3).map(|k| (lo[k] - p[k]).max(p[k] - hi[k]).max(0.).powi(2)).sum::<f64>().sqrt();
            return base(p).clamp(-band - e, band + e);
        }
        let grid = p.map(|c| c / h);
        let v = grid.map(|c| c.floor() as i32);
        let t: P3 = std::array::from_fn(|k| grid[k] - v[k] as f64);
        let primary_coord = brick_at(v);
        let primary = self.bricks.get(primary_coord);
        let mut sum = 0.;
        let mut delegated = 0.;
        let mut material = false;
        for i in 0..8 {
            let off = corner(i);
            let weight = (0..3).map(|k| if off[k] == 0 { 1. - t[k] } else { t[k] }).product::<f64>();
            if weight == 0. {
                continue;
            }
            let point = add(v, off);
            let coord = brick_at(point);
            let entry = if coord == primary_coord { primary } else { self.bricks.get(coord) };
            if let Some(q) = entry.and_then(|b| b.voxel(local_index(point))) {
                material = true;
                sum += weight * (q as f64 * (h / UNITS));
            } else {
                delegated += weight;
            }
        }
        if !material {
            base(p).clamp(-band, band)
        } else if delegated == 0. {
            sum
        } else {
            sum + delegated * base(p).clamp(-band, band)
        }
    }
    pub fn materialize_region(&mut self, lo: P3, hi: P3, base: &Base<'_>) -> Vec<Coord> {
        let created = self.materialize(lo, hi, base, None, None);
        self.refresh_gradients(&mut created.iter().copied().collect(), None);
        created
    }
    /// Sample a new cursor neighbourhood, carrying over its overlap with the last
    /// one. These pristine bricks are never part of a gesture's replay or hash.
    pub fn prewarm_region(&mut self, lo: P3, hi: P3, base: &Base<'_>) {
        let old = std::mem::replace(self, Self::new(self.pitch));
        self.materialize(lo, hi, base, Some(&old.bricks), None);
    }
    /// Sample the bricks round the canonical box that the island lacks, each also kept as its
    /// base in `base_at_bake` (the same allocation until a dab writes the brick). With
    /// `allowed`, only those bricks.
    fn materialize(&mut self, lo: P3, hi: P3, base: &Base<'_>, warmed: Option<&PBrickMap>, allowed: Option<&BTreeSet<Coord>>) -> Vec<Coord> {
        let h = self.pitch as f64;
        let band = BAND_HALF_CELLS as f64 * h;
        let mut dirty = Vec::new();
        let lower = lo.map(|x| (x / (8. * h)).floor() as i32 - 1);
        let upper = hi.map(|x| (x / (8. * h)).floor() as i32 + 1);
        for b in box_coords(lower, upper) {
            if matches!(
                self.bricks.get(b),
                Some(
                    ClayBrickEntry::Data(_)
                        | ClayBrickEntry::Absent(AbsentBrick::EmptyExterior | AbsentBrick::SolidInterior)
                )
            ) || allowed.is_some_and(|a| !a.contains(&b))
            {
                continue;
            }
            if let Some(entry) = warmed.and_then(|m| m.get(b)) {
                self.base_at_bake.insert(b, entry.clone());
                self.put(b, entry.clone());
                dirty.push(b);
                continue;
            }
            let mut inside = true;
            let mut outside = true;
            let axis_mm: [[f64; 8]; 3] = b.map(|n| std::array::from_fn(|i| f64::from(n * 8 + i as i32) * h));
            let mut sdf = [0; 512];
            for (yz, row) in sdf.chunks_exact_mut(8).enumerate() {
                let y = axis_mm[1][yz % 8];
                let z = axis_mm[2][yz / 8];
                for (voxel, x) in row.iter_mut().zip(axis_mm[0]) {
                    let d = base([x, y, z]);
                    *voxel = if d < -band {
                        outside = false;
                        -QUANT_MAX
                    } else if d > band {
                        inside = false;
                        QUANT_MAX
                    } else {
                        inside = false;
                        outside = false;
                        quantize(d, h)
                    };
                }
            }
            let entry = if inside {
                ClayBrickEntry::Absent(AbsentBrick::SolidInterior)
            } else if outside {
                ClayBrickEntry::Absent(AbsentBrick::EmptyExterior)
            } else {
                ClayBrickEntry::Data(Arc::new(ClayBrick { sdf, max_grad: 1., rev: self.revision + 1 }))
            };
            self.base_at_bake.insert(b, entry.clone());
            self.put(b, entry);
            dirty.push(b);
        }
        dirty
    }

    /// Insert pre-sampled pristine bricks into a warm-cache island (such as the viewport
    /// worker's hover cache). Ignores `DelegateToBase` and `Pending`. Does not touch
    /// `base_at_bake` or recompute gradients.
    pub fn install_warm_bricks(&mut self, entries: impl IntoIterator<Item = (Coord, ClayBrickEntry)>) {
        let mut inserted = false;
        for (b, entry) in entries {
            if matches!(entry, ClayBrickEntry::Data(_) | ClayBrickEntry::Absent(AbsentBrick::SolidInterior | AbsentBrick::EmptyExterior)) {
                self.bricks.insert(b, entry);
                inserted = true;
            }
        }
        if inserted {
            self.revision += 1;
        }
    }

    /// Bulk-install pre-sampled pristine bricks (e.g. from GPU `ClayMaterialize`) into both
    /// `base_at_bake` and `bricks`, maintaining `local_bounds`, `bounds`, `content_hash`,
    /// `max_grad`, and `revision` identically to [`Self::materialize_region`]. Existing
    /// materialized bricks are untouched. Returns the created brick coordinates.
    pub fn install_materialized_bricks(&mut self, entries: impl IntoIterator<Item = (Coord, ClayBrickEntry)>) -> Vec<Coord> {
        let mut created = Vec::new();
        for (b, entry) in entries {
            if matches!(
                self.bricks.get(b),
                Some(ClayBrickEntry::Data(_) | ClayBrickEntry::Absent(AbsentBrick::EmptyExterior | AbsentBrick::SolidInterior))
            ) {
                continue;
            }
            if !matches!(entry, ClayBrickEntry::Data(_) | ClayBrickEntry::Absent(AbsentBrick::SolidInterior | AbsentBrick::EmptyExterior)) {
                continue;
            }
            self.base_at_bake.insert(b, entry.clone());
            self.put(b, entry);
            created.push(b);
        }
        if !created.is_empty() {
            let mut dirty: BTreeSet<Coord> = created.iter().copied().collect();
            self.refresh_gradients(&mut dirty, None);
        }
        created
    }

    /// Install the bricks of a bulk replay (a GPU replay's readback, or its CPU twin's): each
    /// brick's pristine base into `base_at_bake`, its replayed field into `bricks`, and its
    /// colour and finish texels (`None`: none). A brick here already is replaced, its colour
    /// and finish with it. Bounds, content hash, revisions and gradients follow as the dabs
    /// themselves leave them. Returns the bricks written and those whose colour or finish
    /// changed.
    ///
    /// Cost: one map write a brick, then one gradient pass over the bricks and their face
    /// neighbours.
    pub fn install_replay_bricks(&mut self, entries: impl IntoIterator<Item = ClayReplayBrick>) -> ClayDabDirty {
        let saturated = |e: &ClayBrickEntry| matches!(e, ClayBrickEntry::Data(_) | ClayBrickEntry::Absent(AbsentBrick::SolidInterior | AbsentBrick::EmptyExterior));
        let (color_rev, finish_rev) = (self.color_revision + 1, self.finish_revision + 1);
        let (mut dirty, mut styled) = (BTreeSet::new(), Vec::new());
        for brick in entries {
            let b = brick.coord;
            if !saturated(&brick.base) || !saturated(&brick.sdf) {
                continue;
            }
            // An untouched brick shares its base's allocation, as a dab leaves it.
            let sdf = match brick.sdf {
                ClayBrickEntry::Data(data) if !matches!(&brick.base, ClayBrickEntry::Data(base) if base.sdf == data.sdf) => {
                    ClayBrickEntry::Data(Arc::new(ClayBrick { sdf: data.sdf, max_grad: 1., rev: self.revision + 1 }))
                }
                ClayBrickEntry::Data(_) => brick.base.clone(),
                absent => absent,
            };
            self.base_at_bake.insert(b, brick.base);
            self.put(b, sdf);
            dirty.insert(b);
            let restyled = self.put_replay_texels(b, brick.color, brick.finish, color_rev, finish_rev);
            if restyled[0] || restyled[1] {
                styled.push(b);
            }
        }
        self.refresh_gradients(&mut dirty, None);
        ClayDabDirty { sdf: dirty.into_iter().collect(), color: styled }
    }
}

impl ClayIsland {
    /// Colour and finish texels of bricks a replay's sprays painted without making their field
    /// (`None`: none): only the maps change. Returns the bricks whose colour or finish changed.
    pub fn install_replay_colors(&mut self, entries: impl IntoIterator<Item = (Coord, Option<Box<[[u8; 4]; 512]>>, Option<Box<[[u8; 4]; 512]>>)>) -> Vec<Coord> {
        let (color_rev, finish_rev) = (self.color_revision + 1, self.finish_revision + 1);
        let mut styled = Vec::new();
        for (b, color, finish) in entries {
            let restyled = self.put_replay_texels(b, color, finish, color_rev, finish_rev);
            if restyled[0] || restyled[1] {
                styled.push(b);
            }
        }
        styled
    }

    /// Brick `b`'s colour and finish replaced: which of the two changed.
    fn put_replay_texels(&mut self, b: Coord, color: Option<Box<[[u8; 4]; 512]>>, finish: Option<Box<[[u8; 4]; 512]>>, color_rev: u64, finish_rev: u64) -> [bool; 2] {
        let mut restyled = [false; 2];
        for (k, (map, texels, rev)) in [(&mut self.colors, color, color_rev), (&mut self.finishes, finish, finish_rev)].into_iter().enumerate() {
            let before = map.get(b).cloned();
            match texels {
                Some(texels) => put_texels(map, b, *texels, rev),
                None => map.remove(b),
            }
            restyled[k] = before.as_ref() != map.get(b);
        }
        if restyled[0] {
            self.color_revision = color_rev;
        }
        if restyled[1] {
            self.finish_revision = finish_rev;
        }
        restyled
    }
}

/// One brick of a bulk replay ([`ClayIsland::install_replay_bricks`]).
#[derive(Clone, Debug)]
pub struct ClayReplayBrick {
    pub coord: Coord,
    /// The base field as sampled before any dab.
    pub base: ClayBrickEntry,
    /// The field after the replay.
    pub sdf: ClayBrickEntry,
    /// sRGB and coverage by voxel (`None`: unpainted).
    pub color: Option<Box<[[u8; 4]; 512]>>,
    /// `[roughness, metallic, 0, coverage]` by voxel (`None`: the part's own finish).
    pub finish: Option<Box<[[u8; 4]; 512]>>,
}

impl ClayIsland {
    fn compute_content_hash(&self) -> u64 {
        mix(self.pitch.to_bits() as u64) ^ self.bricks.signature ^ self.transport_hash()
    }

    /// 0 for an island where it was baked, else a hash of `from_canonical`: moving the island
    /// changes its content hash and its paint's keys.
    pub fn transport_hash(&self) -> u64 {
        if self.is_identity_transport {
            0
        } else {
            hash_f64s(self.from_canonical.iter().flatten().copied()) | 1
        }
    }

    fn refresh_transport(&mut self) {
        let (from, to, identity) = match &self.anchor {
            ClayAnchor::RigidFaceFrame { bake_pose, current_pose, .. } if !bake_pose.approx_eq(current_pose, 1e-9) => {
                (bake_pose.delta_to(current_pose), current_pose.delta_to(bake_pose), false)
            }
            _ => (IDENTITY_RIGID, IDENTITY_RIGID, true),
        };
        (self.from_canonical, self.to_canonical, self.is_identity_transport) = (from, to, identity);
        self.bounds = if identity { self.local_bounds } else { transform_aabb(self.local_bounds, &from) };
        self.content_hash = self.compute_content_hash();
        self.revision += 1;
    }

    /// Anchor the island (a bake names its face before the first stroke, or after a load).
    pub fn set_anchor(&mut self, anchor: ClayAnchor, status: AnchorStatus) {
        self.anchor = anchor;
        self.anchor_status = status;
        self.refresh_transport();
    }

    /// Move the anchor's face to `next_pose`: the bricks, their bases and colours stay as they
    /// are in the canonical frame, and the maps to and from it, the part-local bounds and the
    /// content hash follow. A part-local island only takes the status. O(1).
    pub fn set_anchor_pose(&mut self, next_pose: RigidPose, status: AnchorStatus) {
        if let ClayAnchor::RigidFaceFrame { current_pose, .. } = &mut self.anchor {
            *current_pose = next_pose;
        }
        self.anchor_status = status;
        self.refresh_transport();
    }

    /// Brick `b` back to `reset_base`, field and base, and its colour and finish gone: where a
    /// partial replay starts.
    pub fn remove_brick_for_replay(&mut self, b: Coord, reset_base: ClayBrickEntry) {
        self.base_at_bake.insert(b, reset_base.clone());
        self.put(b, reset_base);
        if self.colors.get(b).is_some() {
            self.colors.remove(b);
            self.color_revision += 1;
        }
        if self.finishes.get(b).is_some() {
            self.finishes.remove(b);
            self.finish_revision += 1;
        }
    }

    /// Brick `b`'s base and field written together (a regeneration's transfer).
    pub(crate) fn put_base_and_sdf(&mut self, b: Coord, base_entry: ClayBrickEntry, sdf_entry: ClayBrickEntry) {
        self.base_at_bake.insert(b, base_entry);
        self.put(b, sdf_entry);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClayBrushOp {
    ClayAdd,
    ClayCarve,
    Raise,
    Lower,
    Crease,
    Smooth,
    Flatten,
    /// Colour only ([`ClayIsland::apply_spraypaint_dab`]).
    Spraypaint,
    /// Drags the field, its colour and its finish along the dab's segment.
    Grab,
    /// Lifts the surface the stroke began on by one even layer.
    SurfaceFollow,
}

pub fn stroke_op_to_clay(op: crate::strokes::StrokeOp) -> Option<ClayBrushOp> {
    use crate::strokes::StrokeOp;
    Some(match op {
        StrokeOp::ClayAdd => ClayBrushOp::ClayAdd,
        StrokeOp::ClayCarve => ClayBrushOp::ClayCarve,
        StrokeOp::Raise => ClayBrushOp::Raise,
        StrokeOp::Lower => ClayBrushOp::Lower,
        StrokeOp::Crease => ClayBrushOp::Crease,
        StrokeOp::Smooth => ClayBrushOp::Smooth,
        StrokeOp::Flatten => ClayBrushOp::Flatten,
        StrokeOp::Spraypaint { .. } => ClayBrushOp::Spraypaint,
        StrokeOp::Grab => ClayBrushOp::Grab,
        StrokeOp::SurfaceFollow => ClayBrushOp::SurfaceFollow,
        StrokeOp::Paint { .. } | StrokeOp::Erase => return None,
    })
}
#[derive(Clone, Copy, Debug)]
pub struct ClayDab {
    pub op: ClayBrushOp,
    pub a: P3,
    pub b: P3,
    pub radius: f64,
    pub strength: f64,
    /// Flatten's plane; for a spray the brush's contact point and the surface normal there.
    pub plane: Option<(P3, P3)>,
    /// sRGB and coverage the dab's clay takes (`None`: the part's own colour).
    pub color: Option<[u8; 4]>,
    /// The finish the dab's clay takes, `[roughness, metallic]` (`None`: the part's own).
    pub finish: Option<[u8; 2]>,
}
/// The bricks one dab changed: the field's (remesh, redistance) and the colour's or the
/// finish's (rebake the vertices: [`ClayIsland::recolor_brick_mesh`]).
#[derive(Clone, Debug, Default)]
pub struct ClayDabDirty {
    pub sdf: Vec<Coord>,
    pub color: Vec<Coord>,
}
/// The distance from `p` to segment `a b` and the nearest point on it.
fn nearest_on_segment(p: P3, a: P3, b: P3) -> (f64, P3) {
    let ab: P3 = std::array::from_fn(|k| b[k] - a[k]);
    let l = ab.iter().map(|x| x * x).sum::<f64>();
    let t = if l > 1e-18 { ((0..3).map(|k| (p[k] - a[k]) * ab[k]).sum::<f64>() / l).clamp(0., 1.) } else { 0. };
    let c: P3 = std::array::from_fn(|k| a[k] + ab[k] * t);
    ((0..3).map(|k| (p[k] - c[k]).powi(2)).sum::<f64>().sqrt(), c)
}
fn shift(mut v: Coord, axis: usize, delta: i32) -> Coord {
    v[axis] += delta;
    v
}
impl ClayIsland {
    /// Each gradient component of a trilinear cell is multi-affine. Its norm
    /// attains its maximum at a corner. At each lattice point the eight
    /// incident cells use the forward or backward edge on each axis.
    fn brick_gradient(&self, b: Coord, brick: &ClayBrick) -> f32 {
        let faces: [[Option<&ClayBrickEntry>; 2]; 3] =
            std::array::from_fn(|k| [self.bricks.get(shift(b, k, -1)), self.bricks.get(shift(b, k, 1))]);
        let mut largest = 0i64;
        for i in 0..512 {
            let v = brick.sdf[i] as i32;
            let mut norm = 0i64;
            for k in 0..3 {
                let step = 1usize << (3 * k);
                let local = (i / step) & 7;
                // Delegated corners belong to a mixed cell, whose slope is
                // bounded analytically by slope() including the base field.
                let a = if local > 0 {
                    brick.sdf[i - step]
                } else {
                    faces[k][0].and_then(|e| e.voxel(i + 7 * step)).unwrap_or(brick.sdf[i])
                };
                let z = if local < 7 {
                    brick.sdf[i + step]
                } else {
                    faces[k][1].and_then(|e| e.voxel(i - 7 * step)).unwrap_or(brick.sdf[i])
                };
                let d = (v - a as i32).abs().max((v - z as i32).abs()) as i64;
                norm += d * d;
            }
            largest = largest.max(norm);
        }
        let bound = (largest as f64).sqrt() / UNITS;
        let f = bound.max(1.) as f32;
        if (f as f64) < bound {
            f32::from_bits(f.to_bits() + 1)
        } else {
            f
        }
    }

    fn refresh_gradients(&mut self, changed: &mut BTreeSet<Coord>, allowed: Option<&BTreeSet<Coord>>) {
        let mut touched = changed.clone();
        for &b in changed.iter() {
            for axis in 0..3 {
                touched.insert(shift(b, axis, -1));
                touched.insert(shift(b, axis, 1));
            }
        }
        for b in touched {
            if allowed.is_some_and(|a| !a.contains(&b)) {
                continue;
            }
            let Some(ClayBrickEntry::Data(brick)) = self.bricks.get(b) else { continue };
            let grad = self.brick_gradient(b, brick);
            if brick.max_grad != grad {
                let mut next = (**brick).clone();
                next.max_grad = grad;
                next.rev = self.revision + 1;
                self.put(b, ClayBrickEntry::Data(Arc::new(next)));
                changed.insert(b);
            }
        }
    }

    pub fn apply_stroke_segment(&mut self, segment: &ClayDab, base: &Base<'_>) -> Vec<Coord> {
        self.apply_dab(segment, base)
    }

    /// Replay one gesture. Neighbouring dabs share the modified field until release.
    pub fn apply_stroke(&mut self, stroke: &crate::strokes::Stroke, points: &[P3], base: &Base<'_>) -> Vec<Coord> {
        let plane = stroke.gesture_plane.map(|(p, n)| (p.map(f64::from), n.map(f64::from)));
        self.apply_stroke_in(stroke, points, plane, base)
    }

    /// [`Self::apply_stroke`] with the gesture's points and plane given in the canonical frame
    /// (a stroke drawn after its face moved is mapped back by its caller).
    pub fn apply_stroke_in(&mut self, stroke: &crate::strokes::Stroke, points: &[P3], plane: Option<(P3, P3)>, base: &Base<'_>) -> Vec<Coord> {
        let Some(op) = stroke_op_to_clay(stroke.op) else { return Vec::new() };
        let Some(&first) = points.first() else { return Vec::new() };
        // A surface follow lifts the surface as it was when the gesture began (a clone shares
        // every brick).
        let start = (op == ClayBrushOp::SurfaceFollow).then(|| self.clone());
        let mut dirty = BTreeSet::new();
        let mut dab = |a, b| {
            let dab = ClayDab { op, a, b, radius: stroke.radius, strength: stroke.strength, plane, color: stroke.rgba, finish: stroke.finish };
            dirty.extend(self.apply_dab_inner(&dab, base, None, None, start.as_ref()).sdf);
        };
        if points.len() == 1 {
            dab(first, first);
        } else {
            for segment in points.windows(2) {
                dab(segment[0], segment[1]);
            }
        }
        let dirty: Vec<_> = dirty.into_iter().collect();
        self.redistance_bricks(&dirty, base);
        dirty
    }

    pub fn from_strokes(pitch: f32, strokes: &crate::strokes::Strokes, base: &Base<'_>) -> Self {
        let mut island = Self::new(pitch);
        for (i, stroke) in strokes.applied() {
            island.apply_stroke(stroke, strokes.stroke_points(i), base);
        }
        island
    }

    pub fn apply_dab(&mut self, dab: &ClayDab, base: &Base<'_>) -> Vec<Coord> {
        self.apply_dab_cached(dab, base, None)
    }

    /// Reuse pristine bricks sampled from this base at this pitch. Import only the
    /// bricks cold replay would create, and include them in the same redistance set.
    pub fn apply_dab_cached(&mut self, dab: &ClayDab, base: &Base<'_>, warmed: Option<&PBrickMap>) -> Vec<Coord> {
        self.apply_dab_full(dab, base, warmed).sdf
    }

    /// Store one brick's colours: a uniform brick as its one value, an unpainted one not at all.
    pub(crate) fn put_color(&mut self, b: Coord, rgba: [[u8; 4]; 512], rev: u64) {
        put_texels(&mut self.colors, b, rgba, rev);
    }

    /// Store one brick's finish, as [`Self::put_color`] its colour.
    pub(crate) fn put_finish(&mut self, b: Coord, texels: [[u8; 4]; 512], rev: u64) {
        put_texels(&mut self.finishes, b, texels, rev);
    }

    /// The same dab, also naming the bricks whose colour it changed. A coloured add blends
    /// its swatch in by the smooth union's own factor; a coloured carve, raise, lower or crease
    /// tints the band of the surface it leaves. An uncoloured add or carve leaves its new
    /// surface the part's own colour. The field never depends on the colour.
    pub fn apply_dab_full(&mut self, dab: &ClayDab, base: &Base<'_>, warmed: Option<&PBrickMap>) -> ClayDabDirty {
        self.apply_dab_inner(dab, base, warmed, None, None)
    }

    /// [`Self::apply_dab_full`] for one dab of a gesture, with the island as it was when the
    /// gesture began: a surface follow lifts that surface, so a dab over one the gesture already
    /// laid adds nothing. Without it a surface follow lifts the surface under each dab.
    pub fn apply_dab_with_start(&mut self, dab: &ClayDab, base: &Base<'_>, warmed: Option<&PBrickMap>, stroke_start: Option<&ClayIsland>) -> ClayDabDirty {
        self.apply_dab_inner(dab, base, warmed, None, stroke_start)
    }

    /// [`Self::apply_dab_masked`] with the gesture's start, as [`Self::apply_dab_with_start`].
    pub fn apply_dab_masked_with_start(&mut self, dab: &ClayDab, base: &Base<'_>, allowed_bricks: &BTreeSet<Coord>, stroke_start: Option<&ClayIsland>) -> ClayDabDirty {
        self.apply_dab_inner(dab, base, None, Some(allowed_bricks), stroke_start)
    }

    /// The same dab, its field and colour written only in the bricks of `allowed`: a partial
    /// replay. Bricks outside it are read as they are (a smooth's neighbours, a spray's
    /// occlusion) and never created, written or given a new gradient.
    pub fn apply_dab_masked(&mut self, dab: &ClayDab, base: &Base<'_>, allowed_bricks: &BTreeSet<Coord>) -> ClayDabDirty {
        self.apply_dab_inner(dab, base, None, Some(allowed_bricks), None)
    }

    fn apply_dab_inner(&mut self, dab: &ClayDab, base: &Base<'_>, warmed: Option<&PBrickMap>, allowed: Option<&BTreeSet<Coord>>, stroke_start: Option<&ClayIsland>) -> ClayDabDirty {
        use ClayBrushOp::*;
        if dab.op == Spraypaint {
            return ClayDabDirty { sdf: Vec::new(), color: self.spraypaint_inner(dab, base, allowed) };
        }
        let h = self.pitch as f64;
        let r = dab.radius;
        if !(r > 0. && r.is_finite()) {
            return ClayDabDirty::default();
        }
        if dab.op == Grab {
            return self.grab_inner(dab, base, warmed, allowed);
        }
        let styles = matches!(dab.op, ClayAdd | ClayCarve | Raise | Lower | Crease | SurfaceFollow);
        let tint = dab.color.filter(|c| c[3] > 0 && styles);
        let gloss = dab.finish.filter(|_| styles);
        let clears = matches!(dab.op, ClayAdd | ClayCarve);
        let coverage = tint.map_or(0., |c| f32::from(c[3]) / 255.);
        let color_rev = self.color_revision + 1;
        let finish_rev = self.finish_revision + 1;
        let mut finish_dirty = false;
        let mut color_dirty = Vec::new();
        let band = BAND_HALF_CELLS as f64 * h;
        let follow_height = dab.strength.clamp(0., 1.) * r * 0.35;
        let cap_r = r * (0.35 + 0.65 * dab.strength.clamp(0.05, 1.));
        let blend = r * 0.45;
        let reach = if matches!(dab.op, ClayAdd | ClayCarve) { cap_r + blend + band } else { r };
        let extent = reach.max(r + band);
        let lo = std::array::from_fn(|k| dab.a[k].min(dab.b[k]) - extent);
        let hi = std::array::from_fn(|k| dab.a[k].max(dab.b[k]) + extent);
        let created = self.materialize(lo, hi, base, warmed, allowed);
        let old = self.clone();
        let plane = if dab.op == Flatten {
            Some(dab.plane.map(|(o, n)| (o, unit(n))).unwrap_or_else(|| {
                let n = std::array::from_fn(|k| {
                    let mut a = dab.a;
                    let mut b = dab.a;
                    a[k] -= h;
                    b[k] += h;
                    old.sample_canonical(b, base) - old.sample_canonical(a, base)
                });
                let n = unit(n);
                let d = old.sample_canonical(dab.a, base);
                (std::array::from_fn(|k| dab.a[k] - d * n[k]), n)
            }))
        } else {
            None
        };
        let lower: Coord = std::array::from_fn(|k| ((dab.a[k].min(dab.b[k]) - reach) / h).ceil() as i32);
        let upper: Coord = std::array::from_fn(|k| ((dab.a[k].max(dab.b[k]) + reach) / h).floor() as i32);
        let mut dirty: BTreeSet<_> = created.into_iter().collect();
        for b in box_coords(brick_at(lower), brick_at(upper)) {
            if allowed.is_some_and(|a| !a.contains(&b)) {
                continue;
            }
            let Some(entry) = old.bricks.get(b) else { continue };
            let mut written = None;
            let painted = old.colors.get(b);
            // An uncoloured add or carve only has colour to clear where a brick holds some.
            let colours = tint.is_some() || (painted.is_some() && clears);
            let mut recoloured: Option<[[u8; 4]; 512]> = None;
            // The finish goes as the colour does: blended in with a finished dab, cleared under
            // an unfinished add or carve.
            let finished = old.finishes.get(b);
            let glosses = gloss.is_some() || (finished.is_some() && clears);
            let mut refinished: Option<[[u8; 4]; 512]> = None;
            let origin = b.map(|c| c * 8);
            let start = std::array::from_fn(|k| lower[k].max(origin[k]));
            let end = std::array::from_fn(|k| upper[k].min(origin[k] + 7));
            for v in box_coords(start, end) {
                let p = v.map(|c| c as f64 * h);
                let dist = crate::strokes::capsule(p, dab.a, dab.b);
                if dist >= reach {
                    continue;
                }
                let i = local_index(v);
                let Some(q) = entry.voxel(i) else { continue };
                let d = q as f64 * (h / UNITS);
                let t = (dist / r).min(1.);
                let w = (1. - t).powi(2) * (1. + 2. * t);
                let strength = dab.strength;
                // Where a surface follow's layer lies under the field it found.
                let mut follows = false;
                let next = match dab.op {
                    ClayAdd => smin(d, dist - cap_r, blend),
                    ClayCarve => -smin(-d, dist - cap_r, blend),
                    Raise => d - strength * r * 0.35 * w,
                    Lower => d + strength * r * 0.35 * w,
                    Crease => d + strength * r * 0.45 * w * w,
                    Smooth => {
                        let avg = (0..3)
                            .map(|k| old.lattice(shift(v, k, -1), base) + old.lattice(shift(v, k, 1), base))
                            .sum::<f64>()
                            / 6.;
                        d + (avg - d) * strength.clamp(0., 1.) * 0.5 * w
                    }
                    Flatten => {
                        let (o, n) = plane.unwrap();
                        let target = (0..3).map(|k| (p[k] - o[k]) * n[k]).sum::<f64>();
                        d + (target - d) * strength.clamp(0., 1.) * 0.5 * w
                    }
                    SurfaceFollow => {
                        let lift = follow_height * w;
                        let mut d0 = stroke_start.unwrap_or(&old).lattice(v, base);
                        // A voxel at the band's end only knows it is far. Under a layer about
                        // as thick as the band it would read as inside: there the base's own
                        // distance stands in (exact over a surface no stroke moved).
                        if lift >= band - h && d0 >= band - 1e-9 {
                            d0 = d0.max(base(p));
                        }
                        let target = d0 - lift;
                        follows = target < d - 1e-6;
                        d.min(target)
                    }
                    Spraypaint | Grab => d,
                };
                if colours || glosses {
                    // The factor by which the capsule wins the smooth union (or subtraction).
                    // Past the band the old field is only known to be far: the capsule's own.
                    let wins = |d: f64, far: bool| {
                        if far && dist - cap_r < band { 1. } else { (0.5 + 0.5 * (d - (dist - cap_r)) / blend).clamp(0., 1.) }
                    };
                    let weight = match dab.op {
                        ClayAdd => wins(d, q == QUANT_MAX),
                        ClayCarve if next.abs() <= 2.5 * h => wins(-d, false),
                        Raise | Lower | Crease if next.abs() <= 2.5 * h => w,
                        SurfaceFollow if follows && next.abs() <= 2.5 * h => w,
                        _ => 0.,
                    } as f32;
                    if colours {
                        let was = recoloured.as_ref().map_or_else(|| painted.map_or([0; 4], |e| e.voxel(i)), |c| c[i]);
                        let now = match tint {
                            Some(c) if weight * coverage > 1. / 512. => blend_over(was, c, weight * coverage),
                            None if was[3] != 0 => [was[0], was[1], was[2], (f32::from(was[3]) * (1. - weight)).round() as u8],
                            _ => was,
                        };
                        if now != was {
                            recoloured.get_or_insert_with(|| painted.map_or([[0; 4]; 512], ClayColorEntry::texels))[i] = now;
                        }
                    }
                    if glosses {
                        let was = refinished.as_ref().map_or_else(|| finished.map_or([0; 4], |e| e.voxel(i)), |c| c[i]);
                        let now = match gloss {
                            Some(f) if weight > 1. / 512. => blend_finish(was, f, weight),
                            None if was[3] != 0 => [was[0], was[1], 0, (f32::from(was[3]) * (1. - weight)).round() as u8],
                            _ => was,
                        };
                        if now != was {
                            refinished.get_or_insert_with(|| finished.map_or([[0; 4]; 512], ClayColorEntry::texels))[i] = now;
                        }
                    }
                }
                let value = quantize(next, h);
                if value != q {
                    let sdf = written.get_or_insert_with(|| match entry {
                        ClayBrickEntry::Data(b) => b.sdf,
                        _ => [q; 512],
                    });
                    sdf[i] = value;
                }
            }
            if let Some(sdf) = written {
                self.put(b, ClayBrickEntry::Data(Arc::new(ClayBrick { sdf, max_grad: 1., rev: self.revision + 1 })));
                dirty.insert(b);
            }
            let recoloured = recoloured.map(|rgba| self.put_color(b, rgba, color_rev)).is_some();
            let refinished = refinished.map(|texels| self.put_finish(b, texels, finish_rev)).is_some();
            if recoloured || refinished {
                color_dirty.push(b);
            }
            if recoloured {
                self.color_revision = color_rev;
            }
            finish_dirty |= refinished;
        }
        if finish_dirty {
            self.finish_revision = finish_rev;
        }
        self.refresh_gradients(&mut dirty, allowed);
        ClayDabDirty { sdf: dirty.into_iter().collect(), color: color_dirty }
    }

    /// A grab: the field, its colour and its finish within `dab.radius` of the brush dragged
    /// from `dab.a` to `dab.b`, strongest at the centre and still at the rim. Each voxel reads
    /// the island at the point the drag brings to it (a semi-Lagrangian step). The drag goes
    /// in steps of at most a quarter radius, so the map never folds: with the falloff
    /// `w(t) = (1 - t)^2 (1 + 2 t)`, whose slope is at most 1.5, a step moves two points apart
    /// by at most `1.5 * 0.25 < 1` of their distance. The field is a distance again after the
    /// gesture's redistance.
    ///
    /// Cost: for each step the voxels in the brush's ball, each one trilinear field read, and a
    /// colour and a finish read on an island that holds any.
    fn grab_inner(&mut self, dab: &ClayDab, base: &Base<'_>, warmed: Option<&PBrickMap>, allowed: Option<&BTreeSet<Coord>>) -> ClayDabDirty {
        let h = self.pitch as f64;
        let r = dab.radius;
        let band = BAND_HALF_CELLS as f64 * h;
        let delta: P3 = std::array::from_fn(|k| dab.b[k] - dab.a[k]);
        let length = delta.iter().map(|x| x * x).sum::<f64>().sqrt();
        if length < 1e-9 {
            return ClayDabDirty::default();
        }
        let steps = ((length / (0.25 * r)).ceil() as usize).clamp(1, 32);
        let pull = dab.strength.clamp(0., 1.);
        let step = delta.map(|x| x / steps as f64);
        let centre = |i: usize| -> P3 { std::array::from_fn(|k| dab.a[k] + delta[k] * (i as f64 / steps as f64)) };
        let mut dirty = BTreeSet::new();
        let mut styled = BTreeSet::new();
        for k in 0..steps {
            let (c0, c) = (centre(k), centre(k + 1));
            let lo = std::array::from_fn(|j| c0[j].min(c[j]) - (r + band));
            let hi = std::array::from_fn(|j| c0[j].max(c[j]) + (r + band));
            dirty.extend(self.materialize(lo, hi, base, warmed, allowed));
            let old = self.clone();
            let (color_rev, finish_rev) = (self.color_revision + 1, self.finish_revision + 1);
            let lower: Coord = std::array::from_fn(|j| ((c[j] - r) / h).ceil() as i32);
            let upper: Coord = std::array::from_fn(|j| ((c[j] + r) / h).floor() as i32);
            for b in box_coords(brick_at(lower), brick_at(upper)) {
                if allowed.is_some_and(|a| !a.contains(&b)) {
                    continue;
                }
                let Some(entry) = old.bricks.get(b) else { continue };
                let (painted, finished) = (old.colors.get(b), old.finishes.get(b));
                let mut written = None;
                let mut recoloured: Option<[[u8; 4]; 512]> = None;
                let mut refinished: Option<[[u8; 4]; 512]> = None;
                let origin = b.map(|v| v * 8);
                let start = std::array::from_fn(|j| lower[j].max(origin[j]));
                let end = std::array::from_fn(|j| upper[j].min(origin[j] + 7));
                for v in box_coords(start, end) {
                    let p = v.map(|x| f64::from(x) * h);
                    let dist = (0..3).map(|j| (p[j] - c[j]).powi(2)).sum::<f64>().sqrt();
                    if dist >= r {
                        continue;
                    }
                    let i = local_index(v);
                    let Some(q) = entry.voxel(i) else { continue };
                    let t = dist / r;
                    let w = pull * (1. - t).powi(2) * (1. + 2. * t);
                    let from: P3 = std::array::from_fn(|j| p[j] - w * step[j]);
                    let value = quantize(old.sample_canonical(from, base), h);
                    if value != q {
                        let sdf = written.get_or_insert_with(|| match entry {
                            ClayBrickEntry::Data(b) => b.sdf,
                            _ => [q; 512],
                        });
                        sdf[i] = value;
                    }
                    if !old.colors.is_empty() {
                        let now = old.sample_color_canonical(from);
                        if now != painted.map_or([0; 4], |e| e.voxel(i)) {
                            recoloured.get_or_insert_with(|| painted.map_or([[0; 4]; 512], ClayColorEntry::texels))[i] = now;
                        }
                    }
                    if !old.finishes.is_empty() {
                        let now = old.sample_finish_canonical(from);
                        if now != finished.map_or([0; 4], |e| e.voxel(i)) {
                            refinished.get_or_insert_with(|| finished.map_or([[0; 4]; 512], ClayColorEntry::texels))[i] = now;
                        }
                    }
                }
                if let Some(sdf) = written {
                    self.put(b, ClayBrickEntry::Data(Arc::new(ClayBrick { sdf, max_grad: 1., rev: self.revision + 1 })));
                    dirty.insert(b);
                }
                if let Some(rgba) = recoloured {
                    self.put_color(b, rgba, color_rev);
                    self.color_revision = color_rev;
                    styled.insert(b);
                }
                if let Some(texels) = refinished {
                    self.put_finish(b, texels, finish_rev);
                    self.finish_revision = finish_rev;
                    styled.insert(b);
                }
            }
        }
        self.refresh_gradients(&mut dirty, allowed);
        ClayDabDirty { sdf: dirty.into_iter().collect(), color: styled.into_iter().collect() }
    }

    /// Spray `dab.color` onto the surface the brush faces: a feathered disc of the band
    /// voxels within `dab.radius` of the segment. With `dab.plane` (the brush's contact point
    /// and the surface normal there) only the front counts: a voxel whose own normal turns
    /// away, or that the brush reaches only through the solid, keeps its colour, so a thin
    /// wall's far side stays as it was. The field is only read. Returns the bricks whose
    /// colour changed.
    ///
    /// Cost: the voxels of the brush's box, each a distance read; a band voxel also reads six
    /// lattice neighbours and three field samples. An unmaterialised brick reads the base.
    pub fn apply_spraypaint_dab(&mut self, dab: &ClayDab, base: &Base<'_>) -> Vec<Coord> {
        self.spraypaint_inner(dab, base, None)
    }

    fn spraypaint_inner(&mut self, dab: &ClayDab, base: &Base<'_>, allowed: Option<&BTreeSet<Coord>>) -> Vec<Coord> {
        let Some(color) = dab.color.filter(|c| c[3] > 0) else { return Vec::new() };
        let r = dab.radius;
        if !(r > 0. && r.is_finite()) {
            return Vec::new();
        }
        let h = self.pitch as f64;
        let band = BAND_HALF_CELLS as f64 * h;
        let gain = dab.strength.clamp(0., 1.) * f64::from(color[3]) / 255.;
        let facing = dab.plane.map(|(_, n)| unit(n));
        let lower: Coord = std::array::from_fn(|k| ((dab.a[k].min(dab.b[k]) - r) / h).ceil() as i32);
        let upper: Coord = std::array::from_fn(|k| ((dab.a[k].max(dab.b[k]) + r) / h).floor() as i32);
        let mut writes = Vec::new();
        for b in box_coords(brick_at(lower), brick_at(upper)) {
            if allowed.is_some_and(|a| !a.contains(&b)) {
                continue;
            }
            let entry = self.bricks.get(b);
            let origin = b.map(|c| c * 8);
            match entry {
                // Saturated bricks hold no band voxel.
                Some(ClayBrickEntry::Absent(AbsentBrick::SolidInterior | AbsentBrick::EmptyExterior)) => continue,
                Some(ClayBrickEntry::Data(_)) => {}
                // A brick of the base alone: skip it when its centre is far past its corners
                // and the band, at twice the distance a unit-slope field would need.
                _ => {
                    let centre = origin.map(|c| (f64::from(c) + 3.5) * h);
                    if base(centre).abs() > 2. * (3.5 * 3f64.sqrt() + 2.) * h {
                        continue;
                    }
                }
            }
            let painted = self.colors.get(b);
            let mut recoloured: Option<[[u8; 4]; 512]> = None;
            let finished = self.finishes.get(b);
            let mut refinished: Option<[[u8; 4]; 512]> = None;
            let start = std::array::from_fn(|k| lower[k].max(origin[k]));
            let end = std::array::from_fn(|k| upper[k].min(origin[k] + 7));
            for v in box_coords(start, end) {
                let p = v.map(|c| f64::from(c) * h);
                let (dist, nearest) = nearest_on_segment(p, dab.a, dab.b);
                if dist >= r {
                    continue;
                }
                let i = local_index(v);
                let d = entry.and_then(|e| e.voxel(i)).map_or_else(|| base(p).clamp(-band, band), |q| f64::from(q) * (h / UNITS));
                if d.abs() > 2. * h {
                    continue;
                }
                if let Some(n) = facing {
                    let g = unit(std::array::from_fn(|k| self.lattice(shift(v, k, 1), base) - self.lattice(shift(v, k, -1), base)));
                    if (0..3).map(|k| g[k] * n[k]).sum::<f64>() <= 0.15 {
                        continue;
                    }
                    // From just off the surface at the brush to the voxel. A band voxel under
                    // the surface is reached at its own depth; a path that runs deeper than
                    // that has gone through the solid.
                    let from: P3 = std::array::from_fn(|k| nearest[k] + n[k] * 2. * h);
                    if [0.25, 0.5, 0.75].into_iter().any(|t| {
                        let q: P3 = std::array::from_fn(|k| from[k] + (p[k] - from[k]) * t);
                        self.sample_canonical(q, base) < d.min(0.) * t - 0.6 * h
                    }) {
                        continue;
                    }
                }
                let t = dist / r;
                let falloff = ((1. - t * t).powi(2) * gain) as f32;
                if falloff <= 1. / 512. {
                    continue;
                }
                let was = recoloured.as_ref().map_or_else(|| painted.map_or([0; 4], |e| e.voxel(i)), |c| c[i]);
                let now = blend_over(was, color, falloff);
                if now != was {
                    recoloured.get_or_insert_with(|| painted.map_or([[0; 4]; 512], ClayColorEntry::texels))[i] = now;
                }
                // The spray's finish lands where its colour does, by the same feather.
                if let Some(finish) = dab.finish {
                    let was = refinished.as_ref().map_or_else(|| finished.map_or([0; 4], |e| e.voxel(i)), |c| c[i]);
                    let now = blend_finish(was, finish, falloff * 255. / f32::from(color[3]));
                    if now != was {
                        refinished.get_or_insert_with(|| finished.map_or([[0; 4]; 512], ClayColorEntry::texels))[i] = now;
                    }
                }
            }
            if recoloured.is_some() || refinished.is_some() {
                writes.push((b, recoloured, refinished));
            }
        }
        if writes.is_empty() {
            return Vec::new();
        }
        let (color_rev, finish_rev) = (self.color_revision + 1, self.finish_revision + 1);
        writes
            .into_iter()
            .map(|(b, recoloured, refinished)| {
                if let Some(rgba) = recoloured {
                    self.put_color(b, rgba, color_rev);
                    self.color_revision = color_rev;
                }
                if let Some(texels) = refinished {
                    self.put_finish(b, texels, finish_rev);
                    self.finish_revision = finish_rev;
                }
                b
            })
            .collect()
    }

    /// The clay colour at `p`: sRGB and coverage, trilinear over the lattice in premultiplied
    /// form (`[0; 4]` where nothing is painted, at once on an unpainted island).
    pub fn sample_color(&self, p: P3) -> [u8; 4] {
        if self.colors.is_empty() {
            return [0; 4];
        }
        if self.is_identity_transport {
            self.sample_color_canonical(p)
        } else {
            self.sample_color_canonical(apply_rigid(&self.to_canonical, p))
        }
    }

    /// [`Self::sample_color`] at a canonical point (a clay mesh's vertex).
    pub fn sample_color_canonical(&self, p: P3) -> [u8; 4] {
        sample_texels(&self.colors, self.pitch as f64, p)
    }

    /// The clay finish at `p`: `[roughness, metallic, 0, coverage]`, trilinear over the lattice
    /// by coverage (`[0; 4]` where no stroke gave one).
    pub fn sample_finish(&self, p: P3) -> [u8; 4] {
        if self.finishes.is_empty() {
            return [0; 4];
        }
        self.sample_finish_canonical(if self.is_identity_transport { p } else { apply_rigid(&self.to_canonical, p) })
    }

    /// [`Self::sample_finish`] at a canonical point (a clay mesh's vertex).
    pub fn sample_finish_canonical(&self, p: P3) -> [u8; 4] {
        sample_texels(&self.finishes, self.pitch as f64, p)
    }

    /// A lower bound (mm) of the distance from `p` to any point [`Self::sample_color`] colours:
    /// 0 with a painted brick among `p`'s and its 26 neighbours, else the seven cells that
    /// leaves (a brick's eight, less the one a painted voxel's interpolation reaches past it).
    pub fn color_clearance(&self, p: P3) -> f64 {
        if self.colors.is_empty() {
            return f64::INFINITY;
        }
        let h = self.pitch as f64;
        let p = if self.is_identity_transport { p } else { apply_rigid(&self.to_canonical, p) };
        let b = brick_at(p.map(|c| (c / h).floor() as i32));
        if box_coords(add(b, [-1; 3]), add(b, [1; 3])).any(|c| self.colors.get(c).is_some()) {
            0.
        } else {
            7. * h
        }
    }

    /// Bake `mesh`'s vertex colours anew from the clay colour over `base_color`, and their
    /// finish (`uv`: roughness and metallic) from the clay finish over the default. Positions,
    /// normals and triangles are not read past the positions and never written.
    pub fn recolor_brick_mesh(&self, base_color: [u8; 4], mesh: &mut ClayBrickMesh) {
        for v in &mut mesh.vertices {
            let p = v.pos.map(f64::from);
            v.rgba = composite_clay_color(self.sample_color_canonical(p), base_color);
            v.uv = composite_clay_finish(self.sample_finish_canonical(p), [DEFAULT_ROUGHNESS_U8, DEFAULT_METALLIC_U8]);
        }
    }

    /// Face neighbors on one axis, in lattice units, including the halo.
    fn axis_neighbors(&self, brick: &ClayBrick, i: usize, v: Coord, axis: usize, base: &Base<'_>) -> [f64; 2] {
        let step = 1usize << (3 * axis);
        let local = (i / step) & 7;
        [
            if local > 0 { brick.sdf[i - step] as f64 / UNITS } else { self.lattice_q(shift(v, axis, -1), base) as f64 / UNITS },
            if local < 7 { brick.sdf[i + step] as f64 / UNITS } else { self.lattice_q(shift(v, axis, 1), base) as f64 / UNITS },
        ]
    }

    /// Russo–Smereka subcell boundary values from the original field. Zero marks
    /// a voxel without a prescribed nonzero value. Original zeros stay fixed.
    fn interface_targets(&self, b: Coord, brick: &ClayBrick, base: &Base<'_>) -> Option<Box<[i16; 512]>> {
        let mut targets = [0; 512];
        for (i, target) in targets.iter_mut().enumerate() {
            let d0 = brick.sdf[i] as f64 / UNITS;
            if d0 == 0. {
                continue;
            }
            let v = voxel_at(b, i);
            let mut inv_d_sq = 0.;
            for axis in 0..3 {
                let [a, z] = self.axis_neighbors(brick, i, v, axis, base);
                let crossing = |n: f64| {
                    if d0 * n <= 0. {
                        d0.abs() / (d0.abs() + n.abs())
                    } else {
                        f64::INFINITY
                    }
                };
                let s = crossing(a).min(crossing(z)).max(1e-6);
                inv_d_sq += 1. / (s * s);
            }
            if inv_d_sq > 0. {
                let dist = inv_d_sq.sqrt().recip().clamp(1. / UNITS, 1.);
                *target = quantize(d0.signum() * dist, 1.);
            }
        }
        targets.iter().any(|&q| q != 0).then(|| Box::new(targets))
    }

    /// Fix the interface from the frozen field, then reinitialize the remaining
    /// voxels with Godunov upwinding. Each pass reads the previous field.
    pub fn redistance_bricks(&mut self, dirty: &[Coord], base: &Base<'_>) {
        self.redistance_inner(dirty, base, None)
    }

    /// [`Self::redistance_bricks`] writing only the bricks of `allowed`: the rest of the halo
    /// is read as it is.
    pub fn redistance_bricks_masked(&mut self, dirty: &[Coord], base: &Base<'_>, allowed: &BTreeSet<Coord>) {
        self.redistance_inner(dirty, base, Some(allowed))
    }

    fn redistance_inner(&mut self, dirty: &[Coord], base: &Base<'_>, allowed: Option<&BTreeSet<Coord>>) {
        let mut active = BTreeSet::new();
        for &b in dirty {
            for c in box_coords(b.map(|v| v - 1), b.map(|v| v + 1)) {
                if allowed.is_some_and(|a| !a.contains(&c)) {
                    continue;
                }
                if matches!(self.bricks.get(c), Some(ClayBrickEntry::Data(_))) {
                    active.insert(c);
                }
            }
        }
        if active.is_empty() {
            return;
        }
        let original = self.clone();
        let active: Vec<_> = active
            .into_iter()
            .map(|b| {
                let Some(ClayBrickEntry::Data(initial)) = original.bricks.get(b) else { unreachable!() };
                (b, initial, original.interface_targets(b, initial, base))
            })
            .collect();
        for pass in 1..=MAX_REDISTANCE_PASSES {
            let old = self.clone();
            let mut changed = BTreeSet::new();
            for &(b, initial, ref targets) in &active {
                let Some(ClayBrickEntry::Data(last)) = old.bricks.get(b) else { unreachable!() };
                let mut sdf = last.sdf;
                for (i, out) in sdf.iter_mut().enumerate() {
                    let d0 = initial.sdf[i] as f64 / UNITS;
                    if d0 == 0. {
                        continue;
                    }
                    if let Some(target) = targets.as_ref().map(|q| q[i]).filter(|&q| q != 0) {
                        *out = target;
                        continue;
                    }
                    let d = last.sdf[i] as f64 / UNITS;
                    let sign = d0 / (d0 * d0 + 1.).sqrt();
                    let v = voxel_at(b, i);
                    let mut norm = 0.;
                    for k in 0..3 {
                        let [a, z] = old.axis_neighbors(last, i, v, k, base);
                        let up = ((d - a) * sign.signum()).max((d - z) * sign.signum()).max(0.);
                        norm += up * up;
                    }
                    *out = quantize(d - 0.35 * sign * (norm.sqrt() - 1.), 1.);
                }
                if sdf != last.sdf {
                    self.put(
                        b,
                        ClayBrickEntry::Data(Arc::new(ClayBrick {
                            sdf,
                            max_grad: last.max_grad,
                            rev: self.revision + 1,
                        })),
                    );
                    changed.insert(b);
                }
            }
            self.refresh_gradients(&mut changed, allowed);
            if pass >= 3 && active.iter().all(|(b, _, _)| self.bricks.get(*b).unwrap().gradient() <= 1.15) {
                break;
            }
        }
    }
}

pub fn chunk_of_brick(b: Coord) -> Coord {
    b.map(|c| c.div_euclid(CHUNK_BRICKS as i32))
}
pub fn dirty_chunks(dirty_bricks: &[Coord]) -> Vec<Coord> {
    let mut chunks = BTreeSet::new();
    for &b in dirty_bricks {
        let c = chunk_of_brick(b);
        // Positions read the positive halo. Central-difference normals also
        // read one sample on the negative side of an owned cell.
        let lo = std::array::from_fn(|k| c[k] - i32::from(b[k].rem_euclid(8) == 0));
        let hi = std::array::from_fn(|k| c[k] + i32::from(b[k].rem_euclid(8) == 7));
        chunks.extend(box_coords(lo, hi));
    }
    chunks.into_iter().collect()
}
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClayVertex {
    pub pos: [f32; 3],
    pub oct_normal: [i16; 2],
    pub rgba: [u8; 4],
    /// The finish: roughness and metallic, each over 0..=65535.
    pub uv: [u16; 2],
}
const _: [(); 24] = [(); std::mem::size_of::<ClayVertex>()];
pub fn encode_oct_normal(n: [f32; 3]) -> [i16; 2] {
    let l = n[0].abs() + n[1].abs() + n[2].abs();
    if l == 0. {
        return [0, 0];
    }
    let [x, y, z] = n.map(|v| v / l);
    let xy = if z < 0. { [(1. - y.abs()).copysign(x), (1. - x.abs()).copysign(y)] } else { [x, y] };
    xy.map(|v| (v * 32767.).round() as i16)
}
pub fn decode_oct_normal(o: [i16; 2]) -> [f32; 3] {
    let [mut x, mut y] = o.map(|v| v as f32 / 32767.);
    let z = 1. - x.abs() - y.abs();
    if z < 0. {
        [x, y] = [(1. - y.abs()).copysign(x), (1. - x.abs()).copysign(y)];
    }
    unit([x as f64, y as f64, z as f64]).map(|v| v as f32)
}
#[derive(Clone, Debug)]
pub struct ClayChunkMesh {
    pub chunk: Coord,
    pub vertices: Vec<ClayVertex>,
    pub indices: Vec<u32>,
    pub bounds: Option<([f32; 3], [f32; 3])>,
}
/// Bricks whose owned quads or central-difference normals can read a changed voxel.
pub fn affected_mesh_bricks(dirty_bricks: &[Coord]) -> Vec<Coord> {
    let mut affected = BTreeSet::new();
    for &b in dirty_bricks {
        affected.extend(box_coords(add(b, [-1; 3]), add(b, [1; 3])));
    }
    affected.into_iter().collect()
}

#[derive(Clone, Debug)]
pub struct ClayBrickMesh {
    pub brick: Coord,
    pub vertices: Vec<ClayVertex>,
    pub indices: Vec<u32>,
    pub bounds: Option<([f32; 3], [f32; 3])>,
}

fn extend_bounds(bounds: &mut Option<([f32; 3], [f32; 3])>, lo: [f32; 3], hi: [f32; 3]) {
    *bounds = Some(match *bounds {
        Some((a, b)) => (std::array::from_fn(|k| a[k].min(lo[k])), std::array::from_fn(|k| b[k].max(hi[k]))),
        None => (lo, hi),
    });
}

type MeshEntries<'a> = [Option<&'a ClayBrickEntry>; 27];

fn mesh_entries(island: &ClayIsland, brick: Coord) -> MeshEntries<'_> {
    std::array::from_fn(|i| {
        island
            .bricks
            .get(add(brick, [(i % 3) as i32 - 1, (i / 3 % 3) as i32 - 1, (i / 9) as i32 - 1]))
    })
}

/// The six trilinear normal taps of owned and halo cells share this small lattice.
/// Two padding samples cover roundoff when a tap lands exactly on a lattice plane.
struct MeshSampler<'a> {
    voxels: [f64; 14 * 14 * 14],
    layers: Option<(usize, [f64; 14])>,
    bounds: Option<(P3, P3)>,
    interior: bool,
    origin: Coord,
    h: f64,
    base: &'a Base<'a>,
}

impl<'a> MeshSampler<'a> {
    fn new(entries: &MeshEntries<'_>, bounds: Option<(P3, P3)>, origin: Coord, h: f64, base: &'a Base<'a>) -> Self {
        let interior =
            bounds.is_some_and(|(lo, hi)| (0..3).all(|k| f64::from(origin[k] - 2) * h >= lo[k] && f64::from(origin[k] + 11) * h <= hi[k]));
        let mut sampler = Self {
            voxels: [f64::NAN; 14 * 14 * 14],
            layers: None,
            bounds,
            interior,
            origin,
            h,
            base,
        };
        for (yz, row) in sampler.voxels.chunks_exact_mut(14).enumerate() {
            let y = (yz % 14) as i32 - 2;
            let z = (yz / 14) as i32 - 2;
            let index = (13 + 3 * y.div_euclid(8) + 9 * z.div_euclid(8)) as usize;
            let row_start = local_index([0, y, z]);
            for (dx, lo, hi, x) in [(0, 0, 2, 6), (1, 2, 10, 0), (2, 10, 14, 0)] {
                match entries[index + dx - 1] {
                    Some(ClayBrickEntry::Data(b)) => {
                        for (dst, &q) in row[lo..hi].iter_mut().zip(&b.sdf[row_start + x..]) {
                            *dst = f64::from(q) * (h / UNITS);
                        }
                    }
                    Some(e) => {
                        if let Some(q) = e.voxel(0) {
                            row[lo..hi].fill(f64::from(q) * (h / UNITS));
                        }
                    }
                    None => {}
                }
            }
        }
        sampler
    }

    #[inline]
    fn weights([x, y, z]: P3) -> [f64; 8] {
        let xy = [(1. - x) * (1. - y), x * (1. - y), (1. - x) * y, x * y];
        [
            xy[0] * (1. - z),
            xy[1] * (1. - z),
            xy[2] * (1. - z),
            xy[3] * (1. - z),
            xy[0] * z,
            xy[1] * z,
            xy[2] * z,
            xy[3] * z,
        ]
    }

    /// If four consecutive lattice planes are uniform and monotone, a normal
    /// through them points exactly along their axis. Classify layers once per
    /// brick. A missing tap or a variation anywhere in a plane rules it out.
    fn layered_normal(&mut self, pos: P3, axis: usize) -> Option<[f32; 3]> {
        if !self.interior {
            return None;
        }
        let steps = [1, 14, 196];
        let (stored_axis, layers) = self.layers.get_or_insert_with(|| {
            let u = steps[(axis + 1) % 3];
            let v = steps[(axis + 2) % 3];
            let layers = std::array::from_fn(|i| {
                let first = i * steps[axis];
                let q = self.voxels[first];
                if q.is_finite() && (0..14).all(|y| (0..14).all(|x| self.voxels[first + x * u + y * v] == q)) {
                    q
                } else {
                    f64::NAN
                }
            });
            (axis, layers)
        });
        if axis != *stored_axis {
            return None;
        }
        let center = pos[axis] / self.h;
        let lattice = center.floor();
        let k = (lattice as i32 - self.origin[axis] + 2) as usize;
        let (a, b, c, d) = (layers[k - 1], layers[k], layers[k + 1], layers[k + 2]);
        let direction = if a <= b && b < c && c <= d {
            1.
        } else if a >= b && b > c && c >= d {
            -1.
        } else {
            return None;
        };
        // At a roundoff boundary a tap can address a different plane. Along a
        // tangent, equality of fractions makes the two weighted sums bit-identical.
        let low = (pos[axis] - self.h) / self.h;
        let high = (pos[axis] + self.h) / self.h;
        if low < lattice - 1. || high > lattice + 2. {
            return None;
        }
        for k in 0..3 {
            if k != axis {
                let l = (pos[k] - self.h) / self.h;
                let r = (pos[k] + self.h) / self.h;
                if l - l.floor() != r - r.floor() {
                    return None;
                }
            }
        }
        let mut normal = [0.; 3];
        normal[axis] = direction;
        Some(normal)
    }

    /// The six normal samples usually differ by exactly one lattice step.
    /// Share the interpolation weights only when all six divisions actually
    /// produce that result. At roundoff and domain boundaries use the full sampler.
    fn normal(&self, pos: P3) -> [f32; 3] {
        let grid = pos.map(|v| v / self.h);
        if self.interior
            && (0..3).all(|k| {
                let below = (pos[k] - self.h) / self.h;
                let above = (pos[k] + self.h) / self.h;
                let fraction = grid[k] - grid[k].floor();
                below.floor() == grid[k].floor() - 1.
                    && above.floor() == grid[k].floor() + 1.
                    && below - below.floor() == fraction
                    && above - above.floor() == fraction
            })
        {
            let v = grid.map(|x| x.floor() as i32);
            let weights = Self::weights(std::array::from_fn(|k| grid[k] - f64::from(v[k])));
            let start = self.index(v);
            return unit(std::array::from_fn(|k| {
                let step = [1, 14, 196][k];
                let mut a = pos;
                let mut b = pos;
                a[k] -= self.h;
                b[k] += self.h;
                self.interpolate(b, start + step, weights) - self.interpolate(a, start - step, weights)
            }))
            .map(|x| x as f32);
        }
        unit(std::array::from_fn(|k| {
            let mut a = pos;
            let mut b = pos;
            a[k] -= self.h;
            b[k] += self.h;
            self.sample_local(b) - self.sample_local(a)
        }))
        .map(|x| x as f32)
    }

    fn index(&self, v: Coord) -> usize {
        let local: Coord = std::array::from_fn(|k| v[k] - self.origin[k] + 2);
        (local[0] + 14 * local[1] + 196 * local[2]) as usize
    }

    fn sample_local(&self, p: P3) -> f64 {
        let band = BAND_HALF_CELLS as f64 * self.h;
        if !self.interior {
            let Some((lo, hi)) = self.bounds else { return (self.base)(p) };
            if (0..3).any(|k| p[k] < lo[k] || p[k] > hi[k]) {
                let e = (0..3).map(|k| (lo[k] - p[k]).max(p[k] - hi[k]).max(0.).powi(2)).sum::<f64>().sqrt();
                return (self.base)(p).clamp(-band - e, band + e);
            }
        }
        let grid = p.map(|x| x / self.h);
        let v = grid.map(|x| x.floor() as i32);
        let weights = Self::weights(std::array::from_fn(|k| grid[k] - f64::from(v[k])));
        self.interpolate(p, self.index(v), weights)
    }

    #[inline]
    fn interpolate(&self, p: P3, start: usize, weights: [f64; 8]) -> f64 {
        let taps = &self.voxels[start..start + 212];
        let qs = [taps[0], taps[1], taps[14], taps[15], taps[196], taps[197], taps[210], taps[211]];
        let sum = (0..8).fold(0., |s, i| s + weights[i] * qs[i]);
        if sum.is_finite() {
            return sum;
        }
        let band = BAND_HALF_CELLS as f64 * self.h;
        // NaN marks a delegated tap. The base is evaluated once at the physical
        // sample point, matching ClayIsland::sample even across the island rim.
        let mut sum = 0.;
        let mut delegated = 0.;
        let mut material = false;
        for (w, q) in weights.into_iter().zip(qs) {
            if w == 0. {
                continue;
            }
            if q.is_nan() {
                delegated += w;
            } else {
                sum += w * q;
                material = true;
            }
        }
        if !material {
            (self.base)(p).clamp(-band, band)
        } else if delegated == 0. {
            sum
        } else {
            sum + delegated * (self.base)(p).clamp(-band, band)
        }
    }
}

/// Parallel crossings of the four edges on one axis are common on CAD faces.
/// In that case the other two averages are exactly one half. Accumulate the
/// four intersections in the same corner order as the general surface net.
fn parallel_edges(mask: u8) -> Option<(usize, [usize; 4])> {
    match mask {
        0x55 | 0xaa => Some((0, [0, 2, 4, 6])),
        0x33 | 0xcc => Some((1, [0, 1, 4, 5])),
        0x0f | 0xf0 => Some((2, [0, 1, 2, 3])),
        _ => None,
    }
}

fn net_offset(ds: &[f64; 8], mask: u8) -> P3 {
    if let Some((axis, corners)) = parallel_edges(mask) {
        let mut p = [0.5; 3];
        let sum = corners.into_iter().fold(0., |s, i| s + ds[i] / (ds[i] - ds[i | (1 << axis)]));
        p[axis] = (sum * 0.25).clamp(0., 1.);
        return p;
    }
    let mut sum = [0.; 3];
    let mut count = 0;
    for i in 0..8 {
        for k in 0..3 {
            let j = i | (1 << k);
            if (ds[i] < 0.) == (ds[j] < 0.) {
                continue;
            }
            let mut q = corner(i).map(f64::from);
            q[k] += ds[i] / (ds[i] - ds[j]);
            for a in 0..3 {
                sum[a] += q[a];
            }
            count += 1;
        }
    }
    sum.map(|v| (v / f64::from(count)).clamp(0., 1.))
}

impl ClayIsland {
    pub fn mesh_brick(&self, brick: Coord, base: &Base<'_>) -> ClayBrickMesh {
        self.mesh_brick_colored(brick, base, CLAY_BASE_RGBA)
    }

    /// The brick's surface, each vertex baked with the clay colour over `base_color`: no
    /// colour is fetched when it is drawn.
    pub fn mesh_brick_colored(&self, brick: Coord, base: &Base<'_>, base_color: [u8; 4]) -> ClayBrickMesh {
        let mut mesh = ClayBrickMesh {
            brick,
            vertices: Vec::new(),
            indices: Vec::new(),
            bounds: None,
        };
        let entries = mesh_entries(self, brick);
        const POSITIVE: [usize; 8] = [13, 14, 16, 17, 22, 23, 25, 26];
        if !POSITIVE.iter().any(|&i| matches!(entries[i], Some(ClayBrickEntry::Data(_)))) {
            return mesh;
        }
        let origin = brick.map(|x| x * 8);
        let h = f64::from(self.pitch);
        let mut sampler = None;
        let mut field = [0.; 1000];
        let mut has_data = [false; 1000];
        let mut signs = [0u16; 100];
        let mut data_rows = [0u16; 100];
        for (yz, row) in has_data.chunks_exact_mut(10).enumerate() {
            let i = 13 + 3 * ((yz % 10) >> 3) + 9 * ((yz / 10) >> 3);
            row[..8].fill(matches!(entries[i], Some(ClayBrickEntry::Data(_))));
            row[8..].fill(matches!(entries[i + 1], Some(ClayBrickEntry::Data(_))));
            data_rows[yz] = if row[0] { 255 } else { 0 } | if row[8] { 768 } else { 0 };
        }
        let band = h * f64::from(BAND_HALF_CELLS);
        let quantized_band = f64::from(QUANT_MAX) * (h / UNITS);
        for z in 0usize..10 {
            for y in 0usize..10 {
                let row = y + 10 * z;
                let dst = &mut field[10 * row..10 * row + 10];
                for (start, end) in [(0, 8), (8, 10)] {
                    let entry = entries[13 + (start >> 3) + 3 * (y >> 3) + 9 * (z >> 3)];
                    match entry {
                        Some(ClayBrickEntry::Data(b)) => {
                            let at = 8 * (y & 7) + 64 * (z & 7);
                            for (v, &q) in dst[start..end].iter_mut().zip(&b.sdf[at..]) {
                                *v = f64::from(q) * (h / UNITS);
                            }
                        }
                        Some(ClayBrickEntry::Absent(AbsentBrick::SolidInterior)) => dst[start..end].fill(-quantized_band),
                        Some(ClayBrickEntry::Absent(AbsentBrick::EmptyExterior)) => dst[start..end].fill(quantized_band),
                        _ => {
                            // A delegated corner is only observable if a data corner belongs
                            // to the same cell. Avoid base SDF evaluations elsewhere in the halo.
                            let mut near = 0u16;
                            for zz in z.saturating_sub(1)..=(z + 1).min(9) {
                                for yy in y.saturating_sub(1)..=(y + 1).min(9) {
                                    near |= data_rows[yy + 10 * zz];
                                }
                            }
                            let mut needed = (near | near >> 1 | near << 1) & if start == 0 { 255 } else { 768 };
                            while needed != 0 {
                                let x = needed.trailing_zeros() as usize;
                                needed &= needed - 1;
                                dst[x] = base(add(origin, [x as i32, y as i32, z as i32]).map(|v| f64::from(v) * h)).clamp(-band, band);
                            }
                        }
                    }
                }
                signs[row] = dst.iter().enumerate().fold(0, |mask, (x, v)| mask | (u16::from(*v < 0.) << x));
            }
        }
        let mut crossing_rows = [0u16; 81];
        let mut vertex_count = 0;
        for (yz, row) in crossing_rows.iter_mut().enumerate() {
            let i = (yz % 9) + 10 * (yz / 9);
            let rows = [i, i + 1, i + 10, i + 11];
            let negative = rows.iter().fold(0, |v, &r| v | signs[r]);
            let positive = rows.iter().fold(0, |v, &r| v | !signs[r]);
            let data = rows.iter().fold(0, |v, &r| v | data_rows[r]);
            // Nine cells at once: at least one negative, nonnegative and data corner.
            *row = (negative | negative >> 1) & (positive | positive >> 1) & (data | data >> 1) & 511;
            vertex_count += row.count_ones() as usize;
        }
        // A brick with crossings only on its three positive halo faces owns no quad.
        if !(0..8).any(|z| crossing_rows[9 * z..9 * z + 8].iter().any(|row| row & 255 != 0)) {
            return mesh;
        }
        mesh.vertices.reserve_exact(vertex_count);
        mesh.indices.reserve(6 * vertex_count);
        let mut cells = [(u32::MAX, 0u8); 729];
        for z in 0..9 {
            for y in 0..9 {
                let mut crossing = crossing_rows[y + 9 * z];
                while crossing != 0 {
                    let x = crossing.trailing_zeros() as usize;
                    crossing &= crossing - 1;
                    let from = x + 10 * y + 100 * z;
                    let ds = [0, 1, 10, 11, 100, 101, 110, 111].map(|i| field[from + i]);
                    let mask = ds.iter().enumerate().fold(0u8, |bits, (i, &d)| bits | (u8::from(d < 0.) << i));
                    let offset = net_offset(&ds, mask);
                    let c = add(origin, [x as i32, y as i32, z as i32]);
                    let pos: P3 = std::array::from_fn(|k| (f64::from(c[k]) + offset[k]) * h);
                    let sampler = sampler.get_or_insert_with(|| MeshSampler::new(&entries, self.local_bounds, origin, h, base));
                    let normal = parallel_edges(mask)
                        .and_then(|(axis, _)| sampler.layered_normal(pos, axis))
                        .unwrap_or_else(|| sampler.normal(pos));
                    let pos = pos.map(|x| x as f32);
                    cells[x + 9 * y + 81 * z] = (mesh.vertices.len() as u32, mask);
                    mesh.vertices.push(ClayVertex {
                        pos,
                        oct_normal: encode_oct_normal(normal),
                        rgba: base_color,
                        uv: DEFAULT_FINISH_UV,
                    });
                    extend_bounds(&mut mesh.bounds, pos, pos);
                }
            }
        }
        for z in 0..8 {
            for y in 0..8 {
                let mut owned = crossing_rows[y + 9 * z] & 255;
                while owned != 0 {
                    let x = owned.trailing_zeros() as usize;
                    owned &= owned - 1;
                    let i = x + 9 * y + 81 * z;
                    let (first, mask) = cells[i];
                    for (axis, (u, v)) in [(9, 81), (81, 1), (1, 9)].into_iter().enumerate() {
                        let inside = mask & (1 << (7 ^ (1 << axis))) != 0;
                        if inside == (mask & 128 != 0) {
                            continue;
                        }
                        let (a, b, d) = (cells[i + u].0, cells[i + u + v].0, cells[i + v].0);
                        if a == u32::MAX || b == u32::MAX || d == u32::MAX {
                            continue;
                        }
                        if inside {
                            mesh.indices.extend([first, a, b, first, b, d]);
                        } else {
                            mesh.indices.extend([first, d, b, first, b, a]);
                        }
                    }
                }
            }
        }
        if mesh.indices.is_empty() {
            mesh.vertices.clear();
            mesh.bounds = None;
        } else if !self.colors.is_empty() || !self.finishes.is_empty() {
            self.recolor_brick_mesh(base_color, &mut mesh);
        }
        mesh
    }

    pub fn mesh_chunk(&self, chunk: Coord, base: &Base<'_>) -> ClayChunkMesh {
        let start = chunk.map(|v| v * CHUNK_BRICKS as i32);
        let mut mesh = ClayChunkMesh {
            chunk,
            vertices: Vec::new(),
            indices: Vec::new(),
            bounds: None,
        };
        for b in box_coords(start, add(start, [CHUNK_BRICKS as i32 - 1; 3])) {
            let brick = self.mesh_brick(b, base);
            if let Some((lo, hi)) = brick.bounds {
                let offset = mesh.vertices.len() as u32;
                mesh.indices.extend(brick.indices.iter().map(|&i| offset + i));
                mesh.vertices.extend(brick.vertices);
                extend_bounds(&mut mesh.bounds, lo, hi);
            }
        }
        mesh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use ClayBrushOp::*;
    fn dab(op: ClayBrushOp, a: P3, r: f64) -> ClayDab {
        ClayDab { op, a, b: a, radius: r, strength: 1., plane: None, color: None, finish: None }
    }
    fn wall(p: P3) -> f64 {
        p[2]
    }

    #[test]
    fn clay_from_strokes_replays_all_seven_ops_including_flatten_plane() {
        use crate::shape::{distance, SdfNode, SdfShape};
        use crate::strokes::{StrokeOp, Strokes};
        use makepad_csg_math::Vec3d;

        let pitch = 0.25;
        let shape = SdfShape { root: SdfNode::Box { size: [4.; 3], radius: 0. }, min: [-2.; 3], max: [2.; 3], materials: vec![] };
        let base = |p: P3| distance(&shape.root, Vec3d::new(p[0], p[1], p[2]));
        let points = [[0.5, 0.5, 2.], [0.75, 0.5, 2.], [0.75, 0.75, 2.]];
        let plane = ([0.75, 0.5, 2.25], [0., 0., 1.]);
        let mut reference = ClayIsland::new(pitch);
        let mut log = Strokes::new();
        let ops = [(StrokeOp::ClayAdd, ClayAdd), (StrokeOp::ClayCarve, ClayCarve), (StrokeOp::Raise, Raise),
            (StrokeOp::Lower, Lower), (StrokeOp::Crease, Crease), (StrokeOp::Smooth, Smooth), (StrokeOp::Flatten, Flatten)];
        for (i, (record, brush)) in ops.into_iter().enumerate() {
            let plane = (brush == Flatten).then_some(plane);
            log.begin_anchored(record, 0.5, 0.75, plane, 0);
            let points = if i == 0 { &points[..] } else { &points[..1] };
            log.extend(points);
            let mut dirty = BTreeSet::new();
            for j in 0..points.len().saturating_sub(1).max(1) {
                let dab = ClayDab { op: brush, a: points[j], b: points[(j + 1).min(points.len() - 1)], radius: 0.5, strength: 0.75,
                    plane: plane.map(|(p, n)| (p.map(f64::from), n.map(f64::from))), color: None, finish: None };
                dirty.extend(reference.apply_dab(&dab, &base));
            }
            reference.redistance_bricks(&dirty.into_iter().collect::<Vec<_>>(), &base);
        }
        log.push(StrokeOp::Erase, 1., 1., &[[10.; 3]]);
        log.push(StrokeOp::ClayAdd, 1., 1., &[[8.; 3]]);
        log.set_cursor(log.len() - 1);
        let bytes = log.to_bytes();
        assert_eq!(&bytes[..8], b"FABSTRK2");
        let loaded = Arc::new(Strokes::from_bytes(&bytes).unwrap());
        assert_eq!(loaded.stroke(6).gesture_plane, Some(plane));
        assert_eq!(stroke_op_to_clay(StrokeOp::Paint { slot: 1 }), None);
        let mut no_shape = Strokes::new();
        no_shape.push(StrokeOp::Erase, 1., 1., &points);
        no_shape.begin(StrokeOp::ClayAdd, 1., 1.);
        assert_eq!(shape.clone().clay_sculpted(Arc::new(no_shape), pitch).key(), shape.key());
        let island = ClayIsland::from_strokes(pitch, &loaded, &base);
        assert_eq!(island.content_hash, reference.content_hash);
        assert_eq!(island.bounds, reference.bounds);
        let clay = shape.clone().clay_sculpted(loaded.clone(), pitch);
        let SdfNode::Clay { island, .. } = &clay.root else { panic!("missing clay") };
        assert_eq!(island.content_hash, reference.content_hash);
        assert!(clay.max[2] > shape.max[2]);
        assert_eq!(crate::bounds::changed(&shape.root, &clay.root), island.bounds);
        // A subsequent draft starts from the committed snapshot, including under a stretch.
        let mut next = (*loaded).clone();
        next.push(StrokeOp::Raise, 0.5, 0.5, &points[..1]);
        let next = Arc::new(next);
        let stretch = |s: &SdfShape| crate::stretched(s, &[[2., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]]).unwrap().0.unwrap();
        assert_eq!(stretch(&clay).sculpt_preview(next.clone(), loaded.len()).key(), stretch(&shape.clay_sculpted(next, pitch)).key());
    }
    #[test]
    fn clay_vertex_is_24_bytes_and_oct_normal_roundtrips() {
        assert_eq!(std::mem::size_of::<ClayVertex>(), 24);
        for coord in box_coords([-2; 3], [2; 3]) {
            if coord == [0; 3] {
                continue;
            }
            let n = unit(coord.map(f64::from)).map(|v| v as f32);
            let d = decode_oct_normal(encode_oct_normal(n));
            assert!((0..3).map(|k| (d[k] - n[k]).powi(2)).sum::<f32>().sqrt() < 2e-3, "{n:?} -> {d:?}");
        }
    }

    #[test]
    fn clay_pbrickmap_cow_undo_is_isolated_and_o1() {
        let mut m = PBrickMap::default();
        for c in [[-LIMIT; 3], [LIMIT - 1; 3], [1, -3, 7], [32, 2, -1]] {
            assert_eq!(unpack_coord(pack_coord(c)), c);
            m.insert(c, ClayBrickEntry::Absent(AbsentBrick::Pending));
        }
        let copy = m.clone();
        assert!(Arc::ptr_eq(m.root.as_ref().unwrap(), copy.root.as_ref().unwrap()));
        m.remove([1, -3, 7]);
        m.remove([1, -3, 7]);
        assert_eq!(m.len(), 3);
        assert!(m.get([1, -3, 7]).is_none() && copy.get([1, -3, 7]).is_some());
        assert_eq!(m.iter().count(), 3);

        let mut live = ClayIsland::new(0.2);
        live.apply_dab(&dab(Raise, [0.; 3], 0.5), &wall);
        let snap = live.clone();
        let key = snap.content_hash;
        let sample = snap.sample([0.03, 0.01, 0.02], &wall);
        let entries: Vec<_> = snap.bricks.iter().map(|(b, e)| (b, e.clone())).collect();
        for op in [Smooth, Flatten, ClayAdd] {
            live.apply_dab(&dab(op, [0.1, 0., 0.], 0.7), &wall);
        }
        assert_ne!(key, live.content_hash);
        live = snap;
        assert_eq!(sample.to_bits(), live.sample([0.03, 0.01, 0.02], &wall).to_bits());
        assert_eq!(key, live.content_hash);
        assert_eq!(entries.len(), live.bricks.len());
        for (c, e) in entries {
            assert_eq!(live.bricks.get(c), Some(&e));
        }
    }

    #[test]
    fn clay_outside_island_delegates_exact_base_zero_error() {
        let base = |p: P3| {
            let q = p.map(|c| c.abs() - 50.);
            q.iter().map(|c| c.max(0.).powi(2)).sum::<f64>().sqrt()
                + q.into_iter().fold(f64::NEG_INFINITY, f64::max).min(0.)
        };
        let mut island = ClayIsland::new(0.2);
        assert_eq!(island.sample([80.; 3], &base), base([80.; 3]));
        assert!(island.bricks.is_empty());
        island.apply_dab(&dab(ClayCarve, [50., 0., 0.], 0.5), &base);
        let len = island.bricks.len();
        for p in [[50.07, 30.23, 1.], [-53.25, 19., 1.], [32., 27., -50.12]] {
            assert_eq!(island.sample(p, &base).to_bits(), base(p).to_bits());
            assert!(island.bricks.get(brick_at(p.map(|x| (x / island.pitch as f64).floor() as i32))).is_none());
        }
        assert_eq!(island.bricks.len(), len);
    }

    #[test]
    fn clay_collar_outside_band_is_c0_continuous_and_lipschitz() {
        let mut island = ClayIsland::new(0.2);
        let h = island.pitch as f64;
        for offset in [2., 0.70] {
            let base = |p: P3| offset + p[1];
            island.materialize_region([0.; 3], [0.; 3], &base);
            let face = island.bounds.unwrap().0[0];
            let y = if offset == 2. { 0. } else { 0.05 };
            let target = base([face, y, 0.]).clamp(-4. * h, 4. * h);
            assert_eq!(island.sample([face, y, 0.], &base), target);
            for eps in [h / 32., h / 65536., h * 1e-10] {
                for side in [-1., 1.] {
                    let p = [face + side * eps, y, 0.];
                    let calls = std::cell::Cell::new(0);
                    let d = island.sample(p, &|q| {
                        calls.set(calls.get() + 1);
                        base(q)
                    });
                    assert!(calls.get() <= 1);
                    assert!((d - target).abs() <= island.slope(1.) * eps, "{p:?} {d} {target}");
                }
            }
            island = ClayIsland::new(0.2);
        }
    }

    #[test]
    fn clay_all_seven_ops_modify_surface_as_expected() {
        let h = 0.25;
        for (op, delta) in [(Raise, -0.35), (Lower, 0.35), (Crease, 0.45)] {
            let mut island = ClayIsland::new(h);
            island.apply_dab(&dab(op, [0.; 3], 1.), &wall);
            assert!((island.sample([0.; 3], &wall) - delta).abs() < 0.00004, "{op:?}");
        }
        for (op, air, expected) in [(ClayAdd, 20., -0.6), (ClayCarve, -20., 0.6)] {
            let mut island = ClayIsland::new(h);
            let base = |_: P3| air;
            island.materialize_region([0.; 3], [0.; 3], &base);
            assert!(matches!(island.bricks.get([0; 3]), Some(ClayBrickEntry::Absent(_))));
            island.apply_dab(&dab(op, [0.; 3], 0.6), &base);
            assert!((island.sample([0.; 3], &base) - expected).abs() < 0.00004);
        }
        // An impulse straddles brick faces at the origin. Both halo reads
        // must see the same pre-pass peak, regardless of iteration order.
        let mut island = ClayIsland::new(h);
        island.apply_dab(&dab(Lower, [0.; 3], h as f64), &wall);
        let before = island.sample([0.; 3], &wall);
        island.apply_dab(&dab(Smooth, [0.; 3], 1.), &wall);
        assert!((island.sample([0.; 3], &wall) - 0.5 * before).abs() < 0.00004);
        let left = island.sample([-0.25, 0., 0.], &wall);
        assert!(left > 0.);
        assert_eq!(left, island.sample([0.25, 0., 0.], &wall));
        let mut flat = ClayIsland::new(h);
        let mut f = dab(Flatten, [0.; 3], 0.75);
        f.plane = Some(([0., 0., 0.4], [0., 0., 1.]));
        flat.apply_dab(&f, &wall);
        assert!((flat.sample([0.; 3], &wall) + 0.2).abs() < 0.00004);
    }

    #[test]
    fn clay_redistance_restores_unit_gradient_and_preserves_zero_level() {
        for offset in [0.0, 0.5] {
            let mut island = ClayIsland::new(0.25);
            let h = island.pitch as f64;
            let surface = |p: P3| p[2] - offset * h;
            let mut touched = BTreeSet::new();
            for y in -3..=3 {
                for (op, z) in [(Lower, h), (Raise, -h)] {
                    let mut d = dab(op, [-3. * h, y as f64 * h, z], h);
                    d.b[0] = 3. * h;
                    for _ in 0..6 {
                        touched.extend(island.apply_dab(&d, &surface));
                    }
                }
            }
            // Locate the actual zero of the piecewise-linear field, including
            // when the surface lies between grid points.
            let crossing = |island: &ClayIsland| {
                for z in -2..2 {
                    let lo = z as f64 * h;
                    let a = island.sample([0., 0., lo], &surface);
                    let b = island.sample([0., 0., lo + h], &surface);
                    if a <= 0. && b > 0. {
                        return lo - h * a / (b - a);
                    }
                }
                panic!("flat wall lost its zero crossing")
            };
            let before = crossing(&island);
            assert!(island.max_grad >= 3.09);
            island.redistance_bricks(&touched.into_iter().collect::<Vec<_>>(), &surface);
            let after = crossing(&island);
            eprintln!(
                "redistance offset {offset}h: drift {:.8}h, max gradient {:.6}",
                (before - after).abs() / h,
                island.max_grad
            );
            assert!(
                (before - after).abs() <= h / UNITS,
                "wall offset {offset}h, crossing {before} -> {after} mm at pitch {h}, max gradient {}",
                island.max_grad
            );
            assert!(island.max_grad <= 1.25, "post-stroke gradient {}", island.max_grad);
        }

        // All three crossing edges leave this brick through its upper corner.
        // Each crosses halfway along the edge, so the distance to the plane
        // is half a cell divided by the length of its [1, 1, 1] normal.
        let mut island = ClayIsland::new(0.25);
        let h = island.pitch as f64;
        let corner = [7. * h; 3];
        let plane = |p: P3| p.iter().sum::<f64>() - 21.5 * h;
        let dirty = island.materialize_region(corner, corner, &plane);
        island.redistance_bricks(&dirty, &plane);
        let expected = quantize(-0.5 / 3f64.sqrt(), 1.);
        assert_eq!(quantize(island.sample(corner, &plane), h), expected, "three-axis subcell boundary");
    }

    #[test]
    fn clay_chunk_surface_nets_is_crack_free_across_64_cell_boundary() {
        let mut island = ClayIsland::new(DEFAULT_PITCH_MM);
        let h = island.pitch as f64;
        let c = [64. * h, 22.3 * h, 19.7 * h];
        let dirty = island.apply_dab(&dab(ClayAdd, c, 4.7 * h), &|_| 30.);
        let chunks = dirty_chunks(&dirty);
        assert!(chunks.contains(&[0, 0, 0]) && chunks.contains(&[1, 0, 0]));
        assert!(dirty_chunks(&[[0; 3]]).contains(&[-1, -1, -1]));
        let mut edges = BTreeMap::<([u32; 3], [u32; 3]), i32>::new();
        let mut rims = Vec::new();
        for x in 0..2 {
            let mesh = island.mesh_chunk([x, 0, 0], &|_| 30.);
            assert!(!mesh.indices.is_empty());
            let mut rim = BTreeSet::new();
            for tri in mesh.indices.chunks_exact(3) {
                let p: [P3; 3] = std::array::from_fn(|k| mesh.vertices[tri[k] as usize].pos.map(f64::from));
                let a: P3 = std::array::from_fn(|k| p[1][k] - p[0][k]);
                let b: P3 = std::array::from_fn(|k| p[2][k] - p[0][k]);
                let n = [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
                assert!((0..3).map(|k| n[k] * (p[0][k] - c[k])).sum::<f64>() > 0., "inward or degenerate triangle");
                for j in 0..3 {
                    let v = mesh.vertices[tri[j] as usize].pos;
                    if f64::from(v[0]) >= 64. * h && f64::from(v[0]) < 65. * h {
                        rim.insert(v.map(f32::to_bits));
                    }
                    let a = v.map(f32::to_bits);
                    let b = mesh.vertices[tri[(j + 1) % 3] as usize].pos.map(f32::to_bits);
                    *edges.entry((a.min(b), a.max(b))).or_default() += 1;
                }
            }
            rims.push(rim);
        }
        assert!(edges.values().all(|&count| count == 2), "every welded edge must have two incident triangles");
        assert!(!rims[0].is_empty() && rims[0].is_subset(&rims[1]), "halo vertices must agree bit for bit");
    }

    #[test]
    fn clay_mesh_bricks_match_chunk_bounds_welds_and_local_normals() {
        let mut island = ClayIsland::new(0.25);
        let base = |p: P3| (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt() + 10.;
        let dirty = island.apply_dab(&dab(ClayAdd, [-2., 2., 2.], 0.9), &base);
        let mut owned_edges = BTreeMap::new();
        let mut assembled = None;
        let mut shared = BTreeMap::new();
        let mut duplicates = 0;
        let edges = |vertices: &[ClayVertex], indices: &[u32], counts: &mut BTreeMap<_, usize>| {
            for triangle in indices.chunks_exact(3) {
                for j in 0..3 {
                    let a = vertices[triangle[j] as usize].pos.map(f32::to_bits);
                    let b = vertices[triangle[(j + 1) % 3] as usize].pos.map(f32::to_bits);
                    *counts.entry((a.min(b), a.max(b))).or_default() += 1;
                }
            }
        };
        for b in affected_mesh_bricks(&dirty) {
            let m = island.mesh_brick(b, &base);
            assert_eq!(m.brick, b);
            if m.indices.is_empty() {
                assert!(m.vertices.is_empty() && m.bounds.is_none());
                continue;
            }
            edges(&m.vertices, &m.indices, &mut owned_edges);
            for v in m.vertices {
                if let Some(other) = shared.insert(v.pos.map(f32::to_bits), v.oct_normal) {
                    duplicates += 1;
                    assert_eq!(other, v.oct_normal, "halo normals must agree across bricks");
                }
                extend_bounds(&mut assembled, v.pos, v.pos);
            }
        }
        let m = island.mesh_chunk([-1, 0, 0], &base);
        let mut chunk_edges = BTreeMap::new();
        edges(&m.vertices, &m.indices, &mut chunk_edges);
        assert!(duplicates > 0 && !owned_edges.is_empty());
        assert!(owned_edges.values().all(|&n| n == 2));
        assert_eq!(chunk_edges, owned_edges);
        assert_eq!(assembled, m.bounds);
        for axis in 0..3 {
            for sign in [-1., 1.] {
                let field = |p: P3| (p[axis] - 0.63) * sign;
                let mut plane = ClayIsland::new(0.25);
                plane.materialize_region([-1.; 3], [3.; 3], &field);
                let mut sampler = MeshSampler::new(&mesh_entries(&plane, [0; 3]), plane.bounds, [0; 3], 0.25, &field);
                let mut p = [0.875; 3];
                p[axis] = 0.63;
                assert_eq!(sampler.layered_normal(p, axis), Some(sampler.normal(p)));
            }
        }
        // Probe the same interpolation as central differences across the full brick halo,
        // including delegated and out-of-bounds samples.
        for b in affected_mesh_bricks(&dirty) {
            let entries = mesh_entries(&island, b);
            let origin = b.map(|x| 8 * x);
            let h = f64::from(island.pitch);
            let sampler = MeshSampler::new(&entries, island.bounds, origin, h, &base);
            for i in -1..11 {
                let p = [f64::from(i) + 0.13, 9.17 - f64::from(i), 4.65];
                let p = std::array::from_fn(|k| (f64::from(origin[k]) + p[k]) * h);
                assert_eq!(island.sample(p, &base).to_bits(), sampler.sample_local(p).to_bits());
                if (0..9).contains(&i) {
                    let pos = std::array::from_fn(|k| (f64::from(origin[k] + i) + 0.5) * h);
                    let normal = unit(std::array::from_fn(|k| {
                        let mut a = pos;
                        let mut b = pos;
                        b[k] += h;
                        a[k] -= h;
                        island.sample(b, &base) - island.sample(a, &base)
                    }))
                    .map(|q| q as f32);
                    assert_eq!(sampler.normal(pos), normal);
                }
            }
        }
    }

    const RED: [u8; 4] = [255, 0, 0, 255];

    #[test]
    fn clay_add_smin_color_blends_and_collapses_solid() {
        // A red ball of radius 3 half sunk into a wall (solid below z = 0), at pitch 0.25.
        let mut island = ClayIsland::new(0.25);
        let centre = [0.875, 0.875, 1.5];
        let mut add = dab(ClayAdd, centre, 3.);
        add.color = Some(RED);
        let plain = {
            let mut plain = ClayIsland::new(0.25);
            plain.apply_dab(&dab(ClayAdd, centre, 3.), &wall);
            plain
        };
        let dirty = island.apply_dab_full(&add, &wall, None);
        assert_eq!(island.content_hash, plain.content_hash, "the colour never moves the field");
        assert!(plain.colors.is_empty() && plain.sample_color(centre) == [0; 4]);
        assert!(!dirty.color.is_empty() && island.color_revision == 1);
        // New clay takes the swatch whole: the ball's top, and its inside.
        assert_eq!(island.sample_color([0.875, 0.875, 4.5]), RED);
        assert_eq!(island.sample_color(centre), RED);
        // Along the wall the smooth union's factor fades the swatch out over the fillet.
        let along: Vec<u8> = (0..24).map(|i| island.sample_color([0.875 + 2.5 + 0.125 * f64::from(i), 0.875, 0.])[3]).collect();
        assert!(along.windows(2).all(|w| w[0] >= w[1]), "coverage falls away from the ball: {along:?}");
        assert!(along[0] > 128 && *along.last().unwrap() == 0, "{along:?}");
        assert!(along.iter().filter(|&&a| a > 0 && a < 255).count() >= 4, "the fillet blends: {along:?}");
        let mid = island.sample_color([0.875 + 3.5, 0.875, 0.]);
        assert_eq!(&mid[..3], &RED[..3], "coverage, not a darker red, carries the blend");
        // A brick all inside the new clay is one value, with no texels; the rim's are soft.
        assert_eq!(island.colors.get([0, 0, 1]), Some(&ClayColorEntry::Solid(RED)));
        assert!(island.colors.iter().any(|(_, e)| matches!(e, ClayColorEntry::Soft(_))));
        assert!(island.colors.iter().all(|(_, e)| *e != ClayColorEntry::Solid([0; 4])));
        // Blue over half of it mixes in linear light; an uncoloured add puts the part's own back.
        let mut blue = dab(ClayAdd, [0.875, 0.875, 4.5], 1.);
        blue.color = Some([0, 0, 255, 128]);
        island.apply_dab_full(&blue, &wall, None);
        let mixed = island.sample_color([0.875, 0.875, 4.5]);
        assert!(mixed[3] == 255 && mixed[0] > 150 && mixed[2] > 150 && mixed[1] == 0, "{mixed:?}");
        let crown = [0.875, 0.875, 5.5];
        let covered = island.sample_color(crown)[3];
        island.apply_dab_full(&dab(ClayAdd, centre, 6.), &wall, None);
        assert!(covered > 100 && island.sample_color(crown)[3] < covered / 2, "{covered} -> {:?}", island.sample_color(crown));
        // A coloured raise tints the surface it lifts, in its band only.
        let mut raised = ClayIsland::new(0.25);
        let mut raise = dab(Raise, [0.; 3], 1.);
        raise.color = Some(RED);
        raised.apply_dab_full(&raise, &wall, None);
        let lifted = (0..8).map(|i| 0.05 * f64::from(i)).find(|&z| raised.sample([0., 0., z], &wall) >= 0.).unwrap();
        let tinted = raised.sample_color([0., 0., lifted]);
        assert!(tinted[..3] == RED[..3] && tinted[3] > 150, "{tinted:?}");
        assert_eq!(raised.sample_color([1.25, 0., 0.])[3], 0, "past the brush stays unpainted");
        assert_eq!(raised.sample_color([0., 0., -0.75])[3], 0, "under the band stays unpainted");
    }

    #[test]
    fn clay_color_cow_undo_is_o1_and_exact() {
        let mut m = PColorBrickMap::default();
        for (i, c) in [[-LIMIT; 3], [LIMIT - 1; 3], [1, -3, 7], [32, 2, -1]].into_iter().enumerate() {
            m.insert(c, ClayColorEntry::Solid([i as u8, 0, 0, 255]));
        }
        let copy = m.clone();
        assert!(Arc::ptr_eq(m.root.as_ref().unwrap(), copy.root.as_ref().unwrap()));
        m.remove([1, -3, 7]);
        m.remove([1, -3, 7]);
        assert!(m.len() == 3 && m.iter().count() == 3 && m.signature() != copy.signature());
        assert!(m.get([1, -3, 7]).is_none() && copy.get([1, -3, 7]) == Some(&ClayColorEntry::Solid([2, 0, 0, 255])));
        m.insert([1, -3, 7], ClayColorEntry::Solid([2, 0, 0, 255]));
        assert_eq!(m.signature(), copy.signature());

        let mut live = ClayIsland::new(0.25);
        let mut add = dab(ClayAdd, [0., 0., 0.5], 1.5);
        add.color = Some(RED);
        live.apply_dab_full(&add, &wall, None);
        let snap = live.clone();
        assert!(Arc::ptr_eq(live.colors.root.as_ref().unwrap(), snap.colors.root.as_ref().unwrap()), "a snapshot copies no brick");
        let probes: Vec<P3> = box_coords([-8; 3], [8; 3]).map(|v| v.map(|c| 0.31 * f64::from(c))).collect();
        let before: Vec<_> = probes.iter().map(|&p| snap.sample_color(p)).collect();
        let entries: Vec<_> = snap.colors.iter().map(|(b, e)| (b, e.clone())).collect();
        let (signature, revision, hash) = (snap.colors.signature(), snap.color_revision, snap.content_hash);
        let mut green = dab(ClayAdd, [0.5, 0., 1.], 1.2);
        green.color = Some([0, 255, 0, 255]);
        live.apply_dab_full(&green, &wall, None);
        let mut spray = dab(Spraypaint, [0., 0., 2.], 2.);
        spray.color = Some([0, 0, 255, 255]);
        assert!(!live.apply_spraypaint_dab(&spray, &wall).is_empty());
        assert!(live.colors.signature() != signature && live.color_revision == revision + 2);
        assert!(probes.iter().zip(&before).any(|(&p, c)| live.sample_color(p) != *c));
        // The snapshot is untouched, and undo is taking it back: no replay.
        assert_eq!((snap.colors.signature(), snap.color_revision, snap.content_hash), (signature, revision, hash));
        live = snap;
        assert_eq!(probes.iter().map(|&p| live.sample_color(p)).collect::<Vec<_>>(), before);
        assert_eq!(live.colors.len(), entries.len());
        for (b, e) in entries {
            assert_eq!(live.colors.get(b), Some(&e));
        }
    }

    #[test]
    fn spraypaint_thin_wall_zero_bleed_through() {
        // A 1.5 mm wall, both faces in materialised bricks around the brush.
        let slab = |p: P3| p[2].abs() - 0.75;
        let mut island = ClayIsland::new(DEFAULT_PITCH_MM);
        island.materialize_region([-5., -5., -1.5], [5., 5., 1.5], &slab);
        let bricks: Vec<_> = island.bricks.iter().map(|(b, e)| (b, e.clone())).collect();
        let (hash, revision) = (island.content_hash, island.revision);
        let spray = ClayDab { op: Spraypaint, a: [0., 0., 0.75], b: [0.6, 0., 0.75], radius: 4., strength: 1.,
            plane: Some(([0., 0., 0.75], [0., 0., 1.])), color: Some(RED), finish: None };
        let dirty = island.apply_spraypaint_dab(&spray, &slab);
        assert!(!dirty.is_empty() && island.color_revision == 1);
        // The field is bit for bit what it was.
        assert_eq!((island.content_hash, island.revision, island.bricks.len()), (hash, revision, bricks.len()));
        for (b, e) in &bricks {
            assert_eq!(island.bricks.get(*b), Some(e));
        }
        // The sprayed face is covered, feathered to its rim.
        let front = |x: f64, y: f64| island.sample_color([x, y, 0.75]);
        assert!(front(0., 0.)[3] > 180 && front(0.3, 0.)[3] > 180 && front(0., 1.)[3] > 180, "{:?}", front(0., 0.));
        assert_eq!(&front(0., 0.)[..3], &RED[..3]);
        let rim: Vec<u8> = (0..=22).map(|i| front(0.6 + 0.2 * f64::from(i), 0.)[3]).collect();
        assert!(rim.windows(2).all(|w| w[0] >= w[1]) && rim[0] > 180 && *rim.last().unwrap() == 0, "{rim:?}");
        assert!(rim.iter().filter(|&&a| a > 0 && a < 180).count() >= 5, "feathered: {rim:?}");
        // The far face, and every voxel under the wall's middle, is untouched.
        for (x, y) in box_coords([-25, -25, 0], [25, 25, 0]).map(|v| (0.2 * f64::from(v[0]), 0.2 * f64::from(v[1]))) {
            for z in [-0.75, -0.6, -0.8, -1.] {
                assert_eq!(island.sample_color([x, y, z]), [0; 4], "bleed at {x} {y} {z}");
            }
        }
        for (b, entry) in island.colors.iter() {
            for i in 0..512 {
                assert!(entry.voxel(i)[3] == 0 || voxel_at(b, i)[2] > 0, "painted below the middle: {b:?} {i}");
            }
        }
        // Without the contact normal the brush is a plain ball: it reaches both faces.
        let mut ball = ClayIsland::new(DEFAULT_PITCH_MM);
        assert!(ball.color_clearance([0.; 3]).is_infinite());
        assert!(!ball.apply_spraypaint_dab(&ClayDab { plane: None, ..spray }, &slab).is_empty() && ball.bricks.is_empty());
        assert!(ball.color_clearance([0.; 3]) == 0. && ball.color_clearance([0., 0., 40.]) == 7. * 0.2f32 as f64);
        assert!(ball.sample_color([0., 0., -0.75])[3] > 180 && ball.sample_color([0., 0., 0.75])[3] > 180);
        // The log replays it: a spray record with its press plane, and no shape stroke.
        let mut log = crate::strokes::Strokes::new();
        let slot = log.slot_for(crate::strokes::Swatch { rgb: [1., 0., 0.], filament: None });
        log.begin_anchored(crate::strokes::StrokeOp::Spraypaint { slot }, 4., 1., Some(([0., 0., 0.75], [0., 0., 1.])), 0);
        log.extend(&[[0., 0., 0.75], [0.6, 0., 0.75]]);
        let replayed = ClayIsland::from_strokes(DEFAULT_PITCH_MM, &log, &slab);
        assert!(replayed.bricks.is_empty() && !log.has_shape());
        assert!(replayed.sample_color([0., 0., 0.75])[3] > 180 && replayed.sample_color([0., 0., -0.75])[3] == 0);
    }

    #[test]
    fn spraypaint_recolor_brick_zero_remesh() {
        let mut island = ClayIsland::new(0.25);
        let air = |_: P3| 30.;
        let centre = [1., 1., 1.];
        let dirty = island.apply_dab(&dab(ClayAdd, centre, 1.5), &air);
        let base_color = [40, 90, 200, 255];
        let mut meshes: Vec<_> = affected_mesh_bricks(&dirty).into_iter().map(|b| island.mesh_brick_colored(b, &air, base_color)).filter(|m| !m.indices.is_empty()).collect();
        assert!(meshes.len() > 4 && meshes.iter().all(|m| m.vertices.iter().all(|v| v.rgba == base_color)));
        let before = meshes.clone();
        let (hash, revision) = (island.content_hash, island.revision);
        let spray = ClayDab { op: Spraypaint, a: [1., 1., 2.5], b: [1., 1., 2.5], radius: 1., strength: 1.,
            plane: Some(([1., 1., 2.5], [0., 0., 1.])), color: Some(RED), finish: None };
        let colored = island.apply_dab_full(&spray, &air, None);
        assert!(colored.sdf.is_empty() && !colored.color.is_empty());
        assert_eq!((island.content_hash, island.revision), (hash, revision));
        let reach = affected_mesh_bricks(&colored.color);
        let mut painted = 0;
        for (mesh, old) in meshes.iter_mut().zip(&before) {
            island.recolor_brick_mesh(base_color, mesh);
            assert_eq!(mesh.indices, old.indices);
            assert_eq!(mesh.bounds, old.bounds);
            for (v, o) in mesh.vertices.iter().zip(&old.vertices) {
                assert_eq!((v.pos, v.oct_normal, v.uv), (o.pos, o.oct_normal, o.uv));
                if v.rgba != o.rgba {
                    painted += 1;
                    assert!(reach.contains(&mesh.brick), "a brick past the dab's own was recoloured");
                    assert!(v.pos[2] > 1., "the ball's underside was painted");
                }
            }
            // What a fresh extraction of the painted island bakes.
            let fresh = island.mesh_brick_colored(mesh.brick, &air, base_color);
            assert_eq!(fresh.vertices, mesh.vertices);
            assert_eq!(fresh.indices, mesh.indices);
        }
        assert!(painted > 20, "{painted} vertices recoloured");
        let top = meshes.iter().flat_map(|m| &m.vertices).max_by(|a, b| a.pos[2].total_cmp(&b.pos[2])).unwrap();
        // Feathered over the base colour at the brush's centre: mostly the swatch.
        assert!(top.rgba[0] > 200 && top.rgba[2] < 60 && top.rgba[3] == 255, "{:?}", top.rgba);
    }

    #[test]
    fn grab_pulls_surface_advects_color_and_finish_without_folding() {
        use crate::shape::{distance, SdfNode};
        use crate::strokes::{StrokeOp, Strokes};
        use makepad_csg_math::Vec3d;
        // A 20 mm box (its top at z = 10) with a red, glossy metal patch sprayed on the top.
        let root = SdfNode::Box { size: [20.; 3], radius: 0. };
        let base = |p: P3| distance(&root, Vec3d::new(p[0], p[1], p[2]));
        let mut island = ClayIsland::new(0.25);
        let top = [0., 0., 10.];
        let spray = ClayDab { op: Spraypaint, a: top, b: top, radius: 2., strength: 1., plane: Some((top, [0., 0., 1.])), color: Some(RED), finish: Some([30, 220]) };
        assert!(!island.apply_dab_full(&spray, &base, None).color.is_empty());
        assert_eq!((island.color_revision, island.finish_revision, island.bricks.len()), (1, 1, 0));
        assert_eq!((island.sample_finish(top), island.sample_color([0., 0., 13.5]), island.sample_finish([0., 0., 13.5])), ([30, 220, 0, 255], [0; 4], [0; 4]));
        assert!(island.sample([0., 0., 13.], &base) > 0.);
        // A grab that does not move is nothing.
        let still = ClayDab { op: Grab, a: top, b: top, radius: 3., strength: 1., plane: None, color: None, finish: None };
        let none = island.apply_dab_full(&still, &base, None);
        assert!(none.sdf.is_empty() && none.color.is_empty() && island.bricks.is_empty());
        // One 4.5 mm drag of a 3 mm brush: six steps of a quarter radius.
        let mut log = Strokes::new();
        log.push(StrokeOp::Grab, 3., 1., &[top, [0., 0., 14.5]]);
        let dirty = island.apply_stroke(log.stroke(0), log.stroke_points(0), &base);
        assert!(!dirty.is_empty() && island.color_revision > 1 && island.finish_revision > 1);
        // The top came with the brush as one stem: along the axis and beside it the field
        // changes side once, at the tip, with no hole under it and no clay torn off above.
        for x in [0., 1., 2.] {
            let signs: Vec<bool> = (0..=40).map(|i| island.sample([x, 0., 8. + 0.25 * f64::from(i)], &base) < 0.).collect();
            assert_eq!(signs.windows(2).filter(|w| w[0] != w[1]).count(), 1, "x = {x}: {signs:?}");
            assert!(signs[0] && !signs[40]);
        }
        assert!(island.sample([0., 0., 13.], &base) < 0. && island.sample([0., 0., 14.], &base) < 0. && island.sample([0., 0., 15.], &base) > 0.);
        assert!(island.sample([3.5, 0., 10.5], &base) > 0. && island.sample([3.5, 0., 9.5], &base) < 0., "past the brush the top stays");
        // The patch and its finish rode up with the surface.
        let (color, finish) = (island.sample_color([0., 0., 13.5]), island.sample_finish([0., 0., 13.5]));
        assert!(color[0] > 180 && color[1] < 40 && color[3] > 0, "{color:?}");
        assert!(finish[1] > 150 && finish[0] < 80 && finish[3] > 0, "{finish:?}");
        // The redistance left a distance again: the slope on the stem's surface, by central
        // differences across half a cell, is 1 within what the foot's hollow allows. The brick
        // bound (`max_grad`) also counts the fold of the distance under the stem's tip, whose
        // surface curves within the band: at most the three axes' unit slopes together.
        for i in 0..40 {
            let x = 0.1 * f64::from(i);
            let (mut lo, mut hi) = (8., 18.);
            for _ in 0..30 {
                let mid = 0.5 * (lo + hi);
                if island.sample([x, 0., mid], &base) < 0. { lo = mid } else { hi = mid }
            }
            let slope = (0..3)
                .map(|k| {
                    let (mut a, mut b) = ([x, 0., lo], [x, 0., lo]);
                    a[k] -= 0.125;
                    b[k] += 0.125;
                    ((island.sample(b, &base) - island.sample(a, &base)) / 0.25).powi(2)
                })
                .sum::<f64>()
                .sqrt();
            assert!((0.75..=1.35).contains(&slope), "slope {slope:.3} at x = {x:.1}, z = {lo:.2}");
        }
        assert!(island.max_grad <= 1.75, "max_grad {}", island.max_grad);
    }

    #[test]
    fn surface_follow_maintains_uniform_thickness_and_is_idempotent_on_overlap() {
        use crate::strokes::{StrokeOp, Strokes, Swatch};
        let ball = |p: P3| p.iter().map(|x| x * x).sum::<f64>().sqrt() - 12.;
        let on_ball = |angle: f64, r: f64| [r * angle.sin(), 0., r * angle.cos()];
        // An arc over the top, every 0.3 mm; once, and back and forth three times in one stroke.
        let arc: Vec<P3> = (0..=20).map(|i| on_ball(-0.25 + 0.025 * f64::from(i), 12.)).collect();
        let layer = |passes: usize| {
            let mut log = Strokes::new();
            let slot = log.slot_for(Swatch { rgb: [1., 0., 0.], filament: None });
            log.begin_styled(StrokeOp::SurfaceFollow, 2., 1., None, 0, Some(slot), Some([56, 217]));
            for pass in 0..passes {
                let mut points = arc.clone();
                if pass % 2 == 1 {
                    points.reverse();
                }
                log.extend(&points[usize::from(pass > 0)..]);
            }
            ClayIsland::from_strokes(DEFAULT_PITCH_MM, &log, &ball)
        };
        let (once, thrice) = (layer(1), layer(3));
        // How far the surface stands off the ball along a radius.
        let offset = |island: &ClayIsland, angle: f64| {
            let (mut lo, mut hi) = (-0.5, 2.5);
            assert!(island.sample(on_ball(angle, 12. + lo), &ball) < 0. && island.sample(on_ball(angle, 12. + hi), &ball) > 0.);
            for _ in 0..24 {
                let mid = 0.5 * (lo + hi);
                if island.sample(on_ball(angle, 12. + mid), &ball) < 0. { lo = mid } else { hi = mid }
            }
            0.5 * (lo + hi)
        };
        // The layer's height `H = strength * radius * 0.35` (0.70 mm) is taken at the brush's
        // falloff, read at the voxel itself: on the centreline the surface stands where its own
        // height `x` meets `H w(x / R)`, 0.56 mm here, the same all along the arc and after any
        // number of passes (never 2 H or 3 H).
        let plateau = (0..40).fold(0.70, |x: f64, _| {
            let t = x / 2.;
            0.70 * (1. - t).powi(2) * (1. + 2. * t)
        });
        assert!((plateau - 0.5643).abs() < 0.001, "{plateau}");
        for i in 0..=12 {
            let angle = -0.15 + 0.025 * f64::from(i);
            let (single, piled) = (offset(&once, angle), offset(&thrice, angle));
            assert!((piled - plateau).abs() <= 0.02, "three passes at {angle:.3}: {piled:.3} mm");
            assert!((single - plateau).abs() <= 0.02, "one pass at {angle:.3}: {single:.3} mm");
            assert!((piled - single).abs() <= 0.005, "at {angle:.3}: {single:.3} against {piled:.3} mm");
        }
        // The layer carries the stroke's colour and finish; past the brush nothing moved.
        let crown = on_ball(0., 12. + offset(&thrice, 0.));
        let (color, finish) = (thrice.sample_color(crown), thrice.sample_finish(crown));
        assert!(color[0] > 200 && color[3] > 150, "{color:?}");
        assert!(finish[0] < 80 && finish[1] > 190 && finish[3] > 150, "{finish:?}");
        assert!(offset(&thrice, 0.6).abs() < 0.02 && thrice.sample_finish(on_ball(0.6, 12.)) == [0; 4]);
        // Without its start a dab lifts whatever it finds: the same dab again piles up.
        let dab = ClayDab { op: SurfaceFollow, a: arc[10], b: arc[10], radius: 2., strength: 0.5, plane: None, color: None, finish: None };
        let mut piling = ClayIsland::new(DEFAULT_PITCH_MM);
        let mut held = ClayIsland::new(DEFAULT_PITCH_MM);
        let start = held.clone();
        for _ in 0..2 {
            piling.apply_dab_with_start(&dab, &ball, None, None);
            held.apply_dab_with_start(&dab, &ball, None, Some(&start));
        }
        assert!((0.25..0.36).contains(&offset(&held, 0.)) && offset(&piling, 0.) > offset(&held, 0.) + 0.2, "{} {}", offset(&held, 0.), offset(&piling, 0.));
    }

    #[test]
    fn pitch_switching_replays_cleanly_across_all_four_pitches() {
        use crate::shape::{distance, SdfNode, SdfShape};
        use crate::strokes::{StrokeOp, Strokes, Swatch};
        use makepad_csg_math::Vec3d;
        let shape = SdfShape { root: SdfNode::Box { size: [8.; 3], radius: 0. }, min: [-4.; 3], max: [4.; 3], materials: vec![] };
        let mut log = Strokes::new();
        let slot = log.slot_for(Swatch { rgb: [0., 0., 1.], filament: None });
        log.push(StrokeOp::ClayAdd, 1.5, 1., &[[0., 0., 4.]]);
        log.push(StrokeOp::Grab, 1.5, 1., &[[2., 0., 4.], [2., 0., 5.]]);
        log.begin_styled(StrokeOp::SurfaceFollow, 1.5, 0.6, None, 0, None, Some([30, 220]));
        log.extend(&[[-2.5, -1., 4.], [-2.5, 1., 4.]]);
        log.begin_anchored(StrokeOp::Spraypaint { slot }, 1., 1., Some(([0., 0., 5.5], [0., 0., 1.])), 0);
        log.extend(&[[0., 0., 5.5]]);
        let baked: Vec<(f32, SdfShape)> = CLAY_PITCHES_MM
            .iter()
            .map(|&pitch| {
                let mut log = log.clone();
                log.set_clay_pitch(pitch);
                assert_eq!(Strokes::from_bytes(&log.to_bytes()).unwrap().clay_pitch(), pitch);
                (pitch, shape.clone().sculpted(Arc::new(log)))
            })
            .collect();
        let island_of = |shape: &SdfShape| match &shape.root {
            SdfNode::Clay { island, .. } => island.clone(),
            _ => panic!("no clay"),
        };
        let base = |p: P3| distance(&shape.root, Vec3d::new(p[0], p[1], p[2]));
        let finest = island_of(&baked[0].1);
        let probes: Vec<P3> = box_coords([-8, -6, 4], [8, 6, 14]).map(|v| v.map(|c| 0.5 * f64::from(c) + 0.11)).collect();
        // Offsets on a ball of radius 1 round a probe: one side all through, the surface is no
        // nearer than the ball.
        let ring: Vec<P3> = box_coords([-1; 3], [1; 3]).map(|v| unit_or_zero(v.map(f64::from))).collect();
        let mut keys = Vec::new();
        for (pitch, sculpted) in &baked {
            let island = island_of(sculpted);
            assert_eq!(island.pitch, *pitch);
            assert!(!island.bricks.is_empty() && !island.colors.is_empty() && !island.finishes.is_empty() && island.max_grad.is_finite(), "pitch {pitch}");
            keys.push(sculpted.key());
            // The same clay at every pitch: each stroke is there, and a point farther than the
            // pitch from the finest bake's surface is on the same side.
            assert!(island.sample([0., 0., 5.], &base) < 0. && island.sample([0., 0., 7.], &base) > 0., "the add at pitch {pitch}");
            assert!(island.sample([2., 0., 4.5], &base) < 0., "the grab at pitch {pitch}");
            assert!(island.sample_color([0., 0., 5.5])[3] > 0, "the spray at pitch {pitch}");
            let reach = f64::from(*pitch);
            let mut compared = 0;
            for &p in &probes {
                let inside = finest.sample(p, &base) < 0.;
                if ring.iter().any(|o| (finest.sample(std::array::from_fn(|k| p[k] + reach * o[k]), &base) < 0.) != inside) {
                    continue;
                }
                compared += 1;
                assert_eq!(island.sample(p, &base) < 0., inside, "pitch {pitch} at {p:?}");
            }
            assert!(compared > 500, "pitch {pitch}: {compared} probes");
        }
        assert!((0..4).all(|i| (0..i).all(|j| keys[i] != keys[j])), "each pitch is its own shape");
        assert_eq!(baked[1].1.key(), shape.clone().clay_sculpted(Arc::new(log), DEFAULT_PITCH_MM).key(), "the default pitch is the bake of before");
        assert_eq!((valid_clay_pitch(0.29), valid_clay_pitch(0.31), valid_clay_pitch(5.), valid_clay_pitch(f32::NAN), valid_clay_pitch(-1.)), (0.2, 0.4, 0.8, 0.2, 0.2));
    }

    fn unit_or_zero(v: P3) -> P3 {
        let n = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        if n > 0. { v.map(|x| x / n) } else { v }
    }

    #[test]
    fn pbr_finish_bakes_into_clay_vertex_uv_without_remeshing() {
        assert_eq!(composite_clay_finish([0; 4], [140, 0]), [140 * 257, 0]);
        assert_eq!(composite_clay_finish([30, 220, 0, 255], [140, 0]), [30 * 257, 220 * 257]);
        assert_eq!(composite_clay_finish([0, 255, 0, 128], [255, 0]), [127 * 257, 128 * 257]);
        assert_eq!(composite_clay_finish([255, 255, 0, 255], [0, 0]), [65535; 2]);
        let mut island = ClayIsland::new(0.25);
        let air = |_: P3| 30.;
        let dirty = island.apply_dab(&dab(ClayAdd, [1., 1., 1.], 1.5), &air);
        let base_color = [40, 90, 200, 255];
        let mut meshes: Vec<_> = affected_mesh_bricks(&dirty).into_iter().map(|b| island.mesh_brick_colored(b, &air, base_color)).filter(|m| !m.indices.is_empty()).collect();
        // Unfinished clay holds the default finish.
        assert!(meshes.len() > 4 && meshes.iter().all(|m| m.vertices.iter().all(|v| v.uv == [u16::from(DEFAULT_ROUGHNESS_U8) * 257, u16::from(DEFAULT_METALLIC_U8) * 257])));
        let before = meshes.clone();
        let bricks: Vec<_> = island.bricks.iter().map(|(b, e)| (b, e.clone())).collect();
        let (hash, revision, color_revision) = (island.content_hash, island.revision, island.color_revision);
        // A glossy metal spray in the clay's own colour: only the finish shows.
        let spray = ClayDab { op: Spraypaint, a: [1., 1., 2.5], b: [1., 1., 2.5], radius: 1., strength: 1.,
            plane: Some(([1., 1., 2.5], [0., 0., 1.])), color: Some(base_color), finish: Some([30, 220]) };
        let styled = island.apply_dab_full(&spray, &air, None);
        assert!(styled.sdf.is_empty() && !styled.color.is_empty());
        assert_eq!((island.content_hash, island.revision, island.bricks.len()), (hash, revision, bricks.len()), "no brick of the field was written");
        assert!(bricks.iter().all(|(b, e)| island.bricks.get(*b) == Some(e)));
        assert_eq!((island.color_revision, island.finish_revision), (color_revision + 1, 1));
        assert_eq!(island.finishes.len(), island.colors.len());
        let reach = affected_mesh_bricks(&styled.color);
        let mut finished = 0;
        for (mesh, old) in meshes.iter_mut().zip(&before) {
            island.recolor_brick_mesh(base_color, mesh);
            assert_eq!((&mesh.indices, mesh.bounds), (&old.indices, old.bounds));
            for (v, o) in mesh.vertices.iter().zip(&old.vertices) {
                assert_eq!((v.pos, v.oct_normal, v.rgba), (o.pos, o.oct_normal, o.rgba));
                if v.uv != o.uv {
                    finished += 1;
                    assert!(reach.contains(&mesh.brick) && v.pos[2] > 1., "{:?} in {:?}", v.pos, mesh.brick);
                    // Between the default and the spray's, by its coverage.
                    assert!((30 * 257..140 * 257).contains(&v.uv[0]) && (1..=220 * 257).contains(&v.uv[1]), "{:?}", v.uv);
                }
            }
            let fresh = island.mesh_brick_colored(mesh.brick, &air, base_color);
            assert_eq!((fresh.vertices, fresh.indices), (mesh.vertices.clone(), mesh.indices.clone()), "a fresh extraction bakes the same");
        }
        assert!(finished > 20, "{finished} vertices refinished");
        let top = meshes.iter().flat_map(|m| &m.vertices).max_by(|a, b| a.pos[2].total_cmp(&b.pos[2])).unwrap();
        assert!(top.uv[0] < 60 * 257 && top.uv[1] > 180 * 257, "{:?}", top.uv);
        // An unfinished add over it puts the default back, as it clears a colour.
        island.apply_dab_full(&dab(ClayAdd, [1., 1., 2.5], 1.5), &air, None);
        assert!(island.sample_finish([1., 1., 3.9])[3] < 30, "{:?}", island.sample_finish([1., 1., 3.9]));
    }

    #[test]
    fn install_warm_and_materialized_bricks_match_materialize_region() {
        let ball = |p: P3| (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt() - 3.;
        let pitch = DEFAULT_PITCH_MM;
        let add = dab(ClayAdd, [0., 0., 3.], 0.5);
        let reach = add.radius * 1.45 + f64::from(BAND_HALF_CELLS * pitch);
        let (lo, hi) = (add.a.map(|x| x - reach), add.a.map(|x| x + reach));
        let mut sampled = ClayIsland::new(pitch);
        let created = sampled.materialize_region(lo, hi, &ball);
        let coords = region_brick_coords(pitch, lo, hi);
        assert_eq!(coords, created, "region_brick_coords names the bricks materialize_region creates, in its order");
        // The pristine bricks as a bulk sampler hands them over, with two entries no install takes.
        let pristine: Vec<(Coord, ClayBrickEntry)> = coords.iter().map(|&b| (b, sampled.base_at_bake.get(b).unwrap().clone())).collect();
        assert!(pristine.iter().any(|(_, e)| matches!(e, ClayBrickEntry::Data(_))), "the region crosses the surface");
        let skipped = [([900, 0, 0], ClayBrickEntry::Absent(AbsentBrick::Pending)), ([901, 0, 0], ClayBrickEntry::Absent(AbsentBrick::DelegateToBase))];
        let entries = || pristine.iter().cloned().chain(skipped.iter().cloned());

        let mut installed = ClayIsland::new(pitch);
        assert_eq!(installed.install_materialized_bricks(entries()), created, "install_materialized_bricks creates the same bricks");
        assert_eq!(installed.content_hash, sampled.content_hash, "content_hash after install_materialized_bricks");
        assert_eq!(installed.local_bounds, sampled.local_bounds, "local_bounds after install_materialized_bricks");
        assert_eq!(installed.bounds, sampled.bounds, "bounds after install_materialized_bricks");
        assert_eq!(installed.max_grad, sampled.max_grad, "max_grad after install_materialized_bricks");
        assert_eq!(installed.base_at_bake.signature(), sampled.base_at_bake.signature(), "base_at_bake after install_materialized_bricks");
        for &b in &coords {
            assert_eq!(installed.bricks.get(b).unwrap().gradient(), sampled.bricks.get(b).unwrap().gradient(), "brick {b:?} gradient");
        }
        assert!(installed.install_materialized_bricks(entries()).is_empty(), "materialized bricks are left as they are");

        let mut warm = ClayIsland::new(pitch);
        warm.install_warm_bricks(entries());
        assert_eq!((warm.bricks.len(), warm.base_at_bake.len(), warm.revision), (coords.len(), 0, 1), "install_warm_bricks fills the cache alone, in one revision");
        // A dab over the warmed region takes its bricks from the cache: the same island as a
        // cold dab's, with the base read less often.
        let calls = std::cell::Cell::new(0usize);
        let counted = |p: P3| {
            calls.set(calls.get() + 1);
            ball(p)
        };
        let mut cold = ClayIsland::new(pitch);
        let cold_dirty = cold.apply_dab_cached(&add, &counted, None);
        let cold_calls = calls.replace(0);
        let mut hot = ClayIsland::new(pitch);
        let hot_dirty = hot.apply_dab_cached(&add, &counted, Some(&warm.bricks));
        assert_eq!((hot.content_hash, hot_dirty), (cold.content_hash, cold_dirty), "a dab fed by install_warm_bricks matches a cold dab");
        assert!(calls.get() + 512 <= cold_calls, "the warmed dab samples the base for no brick ({} calls, cold {cold_calls})", calls.get());
    }

    #[test]
    fn install_replay_bricks_matches_from_strokes() {
        let ball = |p: P3| (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt() - 3.;
        let mut log = crate::strokes::Strokes::new();
        let red = log.slot_for(crate::strokes::Swatch { rgb: [0.8, 0.1, 0.1], filament: None });
        for (op, radius, points, color, finish) in [
            (crate::strokes::StrokeOp::ClayAdd, 0.8, vec![[0., 0., 3.], [1., 0., 3.]], Some(red), Some([30, 220])),
            (crate::strokes::StrokeOp::Smooth, 0.8, vec![[0.5, 0., 3.4]], None, None),
            (crate::strokes::StrokeOp::Spraypaint { slot: red }, 0.8, vec![[0., 0., -2.9], [0.4, 0., -2.9]], None, Some([200, 10])),
            (crate::strokes::StrokeOp::ClayCarve, 0.3, vec![[0., 3., 0.]], None, None),
        ] {
            log.begin_styled(op, radius, 0.9, None, 0, color, finish);
            log.extend(&points);
        }
        let cold = ClayIsland::from_strokes(DEFAULT_PITCH_MM, &log, &ball);
        assert!(cold.bricks.len() > 100 && !cold.colors.is_empty() && !cold.finishes.is_empty());
        assert!(cold.colors.iter().any(|(b, _)| cold.bricks.get(b).is_none()), "a spray colours a brick the field never made");
        let texels = |map: &PColorBrickMap, b: Coord| map.get(b).map(|e| Box::new(e.texels()));
        // A replay hands over every brick it made, and those it only coloured.
        let replayed = |island: &ClayIsland| -> (Vec<ClayReplayBrick>, Vec<(Coord, Option<Box<[[u8; 4]; 512]>>, Option<Box<[[u8; 4]; 512]>>)>) {
            let bricks = island.bricks.iter().map(|(b, e)| {
                // as a readback decodes it: its own allocation, no gradient, no revision
                let sdf = match e {
                    ClayBrickEntry::Data(d) => ClayBrickEntry::Data(Arc::new(ClayBrick { sdf: d.sdf, max_grad: 1., rev: 0 })),
                    absent => absent.clone(),
                };
                ClayReplayBrick { coord: b, base: island.base_at_bake.get(b).unwrap().clone(), sdf, color: texels(&island.colors, b), finish: texels(&island.finishes, b) }
            }).collect();
            let sprayed = island.colors.iter().map(|(b, _)| b).chain(island.finishes.iter().map(|(b, _)| b)).filter(|b| island.bricks.get(*b).is_none())
                .map(|b| (b, texels(&island.colors, b), texels(&island.finishes, b))).collect();
            (bricks, sprayed)
        };
        let same = |what: &str, got: &ClayIsland| {
            assert_eq!((got.bricks.len(), got.bricks.signature()), (cold.bricks.len(), cold.bricks.signature()), "{what}: the field");
            assert_eq!((got.base_at_bake.len(), got.base_at_bake.signature()), (cold.base_at_bake.len(), cold.base_at_bake.signature()), "{what}: the base");
            assert_eq!((got.content_hash, got.local_bounds, got.bounds, got.max_grad), (cold.content_hash, cold.local_bounds, cold.bounds, cold.max_grad), "{what}: hash, bounds, gradient");
            for (b, e) in cold.bricks.iter() {
                assert_eq!(got.bricks.get(b).map(|g| g.gradient()), Some(e.gradient()), "{what}: brick {b:?}'s gradient");
            }
            assert!(got.bricks.iter().all(|(b, e)| !matches!((e, got.base_at_bake.get(b)), (ClayBrickEntry::Data(d), Some(ClayBrickEntry::Data(base))) if d.sdf == base.sdf && !Arc::ptr_eq(d, base))),
                "{what}: an untouched brick shares its base's allocation");
        };
        let (bricks, sprayed) = replayed(&cold);
        let mut island = ClayIsland::new(DEFAULT_PITCH_MM);
        let dirty = island.install_replay_bricks(bricks.iter().cloned());
        assert_eq!((dirty.sdf.len(), island.revision > 0), (cold.bricks.len(), true));
        assert!(dirty.color.iter().all(|b| island.colors.get(*b).is_some() || island.finishes.get(*b).is_some()) && !dirty.color.is_empty());
        same("a fresh island", &island);
        // The spray-only bricks hold colour alone: never a brick of the field.
        for (b, color, finish) in &sprayed {
            assert!(island.install_replay_bricks([ClayReplayBrick { coord: *b, base: ClayBrickEntry::Absent(AbsentBrick::DelegateToBase), sdf: ClayBrickEntry::Absent(AbsentBrick::DelegateToBase), color: color.clone(), finish: finish.clone() }]).sdf.is_empty());
        }
        assert!(!sprayed.is_empty() && sprayed.iter().all(|(b, ..)| island.bricks.get(*b).is_none() && island.colors.get(*b).is_none()), "a brick with no field is not installed");
        island.install_replay_colors(sprayed.iter().cloned());
        assert_eq!((island.colors.len(), island.colors.signature(), island.finishes.len(), island.finishes.signature()), (cold.colors.len(), cold.colors.signature(), cold.finishes.len(), cold.finishes.signature()), "colour and finish");
        assert_eq!((island.color_revision > 0, island.finish_revision > 0), (true, true));
        same("with its sprayed bricks", &island);
        // Over an island that already holds other clay there: replaced, colour and all.
        let mut other = ClayIsland::new(DEFAULT_PITCH_MM);
        other.apply_dab_full(&ClayDab { color: Some([1, 2, 3, 255]), ..dab(ClayAdd, [0.5, 0., 3.], 1.2) }, &ball, None);
        assert!(other.bricks.iter().all(|(b, _)| cold.bricks.get(b).is_some()), "the other clay lies within the replay's bricks");
        other.install_replay_bricks(bricks);
        other.install_replay_colors(sprayed);
        same("over other clay", &other);
        assert_eq!((other.colors.signature(), other.finishes.signature()), (cold.colors.signature(), cold.finishes.signature()), "over other clay: colour and finish");
    }

    #[test]
    fn clay_5000_dab_incremental_matches_cold_replay_and_fast() {
        let mut seed = 0x9fe5ec49u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as f64 / (1u32 << 24) as f64
        };
        let h = DEFAULT_PITCH_MM as f64;
        let script: Vec<_> = (0..5000)
            .map(|i| {
                let op = [ClayAdd, ClayCarve, Raise, Lower, Crease, Smooth, Flatten][i % 7];
                let a = [(2. + 5. * random()) * h, (2. + 3. * random()) * h, (3.5 + random()) * h];
                let mut d = dab(op, a, (1.1 + 0.6 * random()) * h);
                d.b[0] += 0.4 * h;
                d.strength = 0.15 + 0.8 * random();
                if op == Flatten {
                    d.plane = Some(([0., 0., 4. * h], [0., 0., 1.]));
                }
                d
            })
            .collect();
        let base = |p: P3| p[2] - 4. * h;
        let mut inc = ClayIsland::new(DEFAULT_PITCH_MM);
        let start = std::time::Instant::now();
        for d in &script {
            inc.apply_stroke_segment(d, &base);
        }
        let elapsed = start.elapsed();
        eprintln!("5,000 clay dabs: {:.3} s, {:.1} µs/dab", elapsed.as_secs_f64(), elapsed.as_secs_f64() * 200.);
        let mut cold = ClayIsland::new(DEFAULT_PITCH_MM);
        for d in &script {
            cold.apply_dab(d, &base);
        }
        assert_eq!(inc.content_hash, cold.content_hash);
        assert_eq!(inc.bricks.len(), cold.bricks.len());
        for (b, e) in inc.bricks.iter() {
            assert_eq!(Some(e), cold.bricks.get(b), "{b:?}");
        }
    }
}
