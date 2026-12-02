//! Sparse narrow-band clay in the part's local millimetre frame.
use crate::shape::{smin, P3};
use std::collections::BTreeSet;
use std::sync::Arc;

pub const BRICK_DIM: usize = 8;
pub const DEFAULT_PITCH_MM: f32 = 0.20;
pub const BAND_HALF_CELLS: f32 = 4.0;
pub const QUANT_MAX: i16 = 32000;
pub const CHUNK_BRICKS: usize = 8;
pub const CHUNK_CELLS: usize = CHUNK_BRICKS * BRICK_DIM;
pub const MAX_REDISTANCE_PASSES: usize = 12;
const UNITS: f64 = QUANT_MAX as f64 / BAND_HALF_CELLS as f64;
type Coord = [i32; 3];
type Base<'a> = dyn Fn(P3) -> f64 + 'a;

pub fn quantize_sdf(d_mm: f32, pitch: f32) -> i16 {
    quantize(d_mm as f64, pitch as f64)
}
fn quantize(d: f64, h: f64) -> i16 {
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
    fn voxel(&self, idx: usize) -> Option<i16> {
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

#[derive(Clone, Debug, PartialEq)]
pub enum ClayAnchor {
    PartLocal,
}

#[derive(Clone, Debug)]
pub struct ClayIsland {
    pub pitch: f32,
    pub anchor: ClayAnchor,
    pub bricks: PBrickMap,
    /// Outer lattice domain including the interpolation cells before the first brick.
    pub bounds: Option<(P3, P3)>,
    pub max_grad: f32,
    pub content_hash: u64,
    pub revision: u64,
}
fn box_coords(lo: Coord, hi: Coord) -> impl Iterator<Item = Coord> {
    (lo[2]..=hi[2]).flat_map(move |z| (lo[1]..=hi[1]).flat_map(move |y| (lo[0]..=hi[0]).map(move |x| [x, y, z])))
}
fn corner(i: usize) -> Coord {
    [(i & 1) as i32, ((i >> 1) & 1) as i32, ((i >> 2) & 1) as i32]
}
fn add(a: Coord, b: Coord) -> Coord {
    std::array::from_fn(|k| a[k] + b[k])
}
fn brick_at(v: Coord) -> Coord {
    v.map(|c| c.div_euclid(8))
}
fn local_index(v: Coord) -> usize {
    let [x, y, z] = v.map(|c| c.rem_euclid(8) as usize);
    x + 8 * y + 64 * z
}
fn voxel_at(b: Coord, i: usize) -> Coord {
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
            bricks: PBrickMap::default(),
            bounds: None,
            max_grad: 1.,
            content_hash: mix(pitch.to_bits() as u64),
            revision: 0,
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
        self.bounds = Some(match self.bounds {
            None => (lo, hi),
            Some((a, z)) => (std::array::from_fn(|k| lo[k].min(a[k])), std::array::from_fn(|k| hi[k].max(z[k]))),
        });
        self.bricks.insert(b, entry);
        self.content_hash = mix(self.pitch.to_bits() as u64) ^ self.bricks.signature;
        self.max_grad = self.bricks.root.as_ref().unwrap().gradient();
        self.revision += 1;
    }
    fn lattice(&self, v: Coord, base: &Base<'_>) -> f64 {
        let h = self.pitch as f64;
        let band = BAND_HALF_CELLS as f64 * h;
        self.bricks
            .get(brick_at(v))
            .and_then(|b| b.voxel(local_index(v)))
            .map_or_else(|| base(v.map(|c| c as f64 * h)).clamp(-band, band), |q| q as f64 * (h / UNITS))
    }
    pub fn sample(&self, p: P3, base: &Base<'_>) -> f64 {
        let Some((lo, hi)) = self.bounds else { return base(p) };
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
        let created = self.materialize(lo, hi, base, None);
        self.refresh_gradients(&mut created.iter().copied().collect());
        created
    }
    /// Sample a new cursor neighbourhood, carrying over its overlap with the last
    /// one. These pristine bricks are never part of a gesture's replay or hash.
    pub fn prewarm_region(&mut self, lo: P3, hi: P3, base: &Base<'_>) {
        let old = std::mem::replace(self, Self::new(self.pitch));
        self.materialize(lo, hi, base, Some(&old.bricks));
    }
    fn materialize(&mut self, lo: P3, hi: P3, base: &Base<'_>, warmed: Option<&PBrickMap>) -> Vec<Coord> {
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
            ) {
                continue;
            }
            if let Some(entry) = warmed.and_then(|m| m.get(b)) {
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
            self.put(b, entry);
            dirty.push(b);
        }
        dirty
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
    pub plane: Option<(P3, P3)>,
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

    fn refresh_gradients(&mut self, changed: &mut BTreeSet<Coord>) {
        let mut touched = changed.clone();
        for &b in changed.iter() {
            for axis in 0..3 {
                touched.insert(shift(b, axis, -1));
                touched.insert(shift(b, axis, 1));
            }
        }
        for b in touched {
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
        let Some(op) = stroke_op_to_clay(stroke.op) else { return Vec::new() };
        let Some(&first) = points.first() else { return Vec::new() };
        let plane = stroke.gesture_plane.map(|(p, n)| (p.map(f64::from), n.map(f64::from)));
        let mut dirty = BTreeSet::new();
        let mut dab = |a, b| {
            dirty.extend(self.apply_dab(&ClayDab { op, a, b, radius: stroke.radius, strength: stroke.strength, plane }, base));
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
        use ClayBrushOp::*;
        let h = self.pitch as f64;
        let r = dab.radius;
        if !(r > 0. && r.is_finite()) {
            return Vec::new();
        }
        let band = BAND_HALF_CELLS as f64 * h;
        let cap_r = r * (0.35 + 0.65 * dab.strength.clamp(0.05, 1.));
        let blend = r * 0.45;
        let reach = if matches!(dab.op, ClayAdd | ClayCarve) { cap_r + blend + band } else { r };
        let extent = reach.max(r + band);
        let lo = std::array::from_fn(|k| dab.a[k].min(dab.b[k]) - extent);
        let hi = std::array::from_fn(|k| dab.a[k].max(dab.b[k]) + extent);
        let created = self.materialize(lo, hi, base, warmed);
        let old = self.clone();
        let plane = if dab.op == Flatten {
            Some(dab.plane.map(|(o, n)| (o, unit(n))).unwrap_or_else(|| {
                let n = std::array::from_fn(|k| {
                    let mut a = dab.a;
                    let mut b = dab.a;
                    a[k] -= h;
                    b[k] += h;
                    old.sample(b, base) - old.sample(a, base)
                });
                let n = unit(n);
                let d = old.sample(dab.a, base);
                (std::array::from_fn(|k| dab.a[k] - d * n[k]), n)
            }))
        } else {
            None
        };
        let lower: Coord = std::array::from_fn(|k| ((dab.a[k].min(dab.b[k]) - reach) / h).ceil() as i32);
        let upper: Coord = std::array::from_fn(|k| ((dab.a[k].max(dab.b[k]) + reach) / h).floor() as i32);
        let mut dirty: BTreeSet<_> = created.into_iter().collect();
        for b in box_coords(brick_at(lower), brick_at(upper)) {
            let Some(entry) = old.bricks.get(b) else { continue };
            let mut written = None;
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
                };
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
        }
        self.refresh_gradients(&mut dirty);
        dirty.into_iter().collect()
    }

    /// Face neighbors on one axis, in lattice units, including the halo.
    fn axis_neighbors(&self, brick: &ClayBrick, i: usize, v: Coord, axis: usize, base: &Base<'_>) -> [f64; 2] {
        let step = 1usize << (3 * axis);
        let local = (i / step) & 7;
        let h = self.pitch as f64;
        [
            if local > 0 { brick.sdf[i - step] as f64 / UNITS } else { self.lattice(shift(v, axis, -1), base) / h },
            if local < 7 { brick.sdf[i + step] as f64 / UNITS } else { self.lattice(shift(v, axis, 1), base) / h },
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
        let mut active = BTreeSet::new();
        for &b in dirty {
            for c in box_coords(b.map(|v| v - 1), b.map(|v| v + 1)) {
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
            self.refresh_gradients(&mut changed);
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
                    let sampler = sampler.get_or_insert_with(|| MeshSampler::new(&entries, self.bounds, origin, h, base));
                    let normal = parallel_edges(mask)
                        .and_then(|(axis, _)| sampler.layered_normal(pos, axis))
                        .unwrap_or_else(|| sampler.normal(pos));
                    let pos = pos.map(|x| x as f32);
                    cells[x + 9 * y + 81 * z] = (mesh.vertices.len() as u32, mask);
                    mesh.vertices.push(ClayVertex {
                        pos,
                        oct_normal: encode_oct_normal(normal),
                        rgba: [192, 166, 146, 255],
                        uv: [0; 2],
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
        ClayDab { op, a, b: a, radius: r, strength: 1., plane: None }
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
                    plane: plane.map(|(p, n)| (p.map(f64::from), n.map(f64::from))) };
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
