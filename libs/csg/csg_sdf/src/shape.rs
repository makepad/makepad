//! The typed SDF shape: a tree of analytic distance nodes and compiled Splash
//! distance kernels, with a canonical binary encoding (its key) and an evaluator
//! that needs no script VM for the analytic nodes.
//!
//! Analytic nodes match the Splash SDF library of the kernel prelude
//! (`sdf_sphere`, `smooth_union`, `sdf_shell` ...): same formulas, same
//! conventions (shapes centred on the origin, Y up, full sizes). A
//! [`SdfKernel`] is a Splash `fn(p)` compiled by the kernel compiler: `key` is
//! its program identity and `field` the compiled field.

use crate::sdf::{Hints, Sdf3};
use makepad_csg_math::Vec3d;
use std::sync::Arc;

pub type P3 = [f64; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdfOp {
    Union,
    Difference,
    Intersection,
}

/// A compiled Splash distance kernel.
#[derive(Clone)]
pub struct SdfKernel {
    /// The program's identity (its whole IR, constants included).
    pub key: u64,
    pub field: Arc<dyn Sdf3 + Send + Sync>,
    /// The Splash program behind `field`, when it is one: what a GPU
    /// route compiles (its structure) and feeds (its parameters).
    pub splash: Option<Arc<crate::SdfSplashExpr>>,
    /// A box holding the solid in the kernel's own frame (the document's
    /// declared bounds); `None`: unbounded.
    pub bounds: Option<crate::bounds::Bounds>,
    /// The grid whose read `field` is and nothing more ([`SdfKernel::grid_read`]): its solid is
    /// known from its samples, without reading the field.
    pub solid: Option<Arc<crate::SdfGrid>>,
}

impl SdfKernel {
    /// A Splash field as a kernel node, its solid inside `bounds`.
    pub fn splash(field: crate::SdfSplashExpr, bounds: Option<crate::bounds::Bounds>) -> SdfKernel {
        let field = Arc::new(field);
        SdfKernel { key: field.key(), field: field.clone(), splash: Some(field), bounds, solid: None }
    }

    /// A Splash field that is its grid's read and nothing more (`sdf_grid3(p)`), read inside
    /// `within`: its bounds are the box of the grid's solid there.
    pub fn grid_read(field: crate::SdfSplashExpr, within: crate::bounds::Bounds) -> SdfKernel {
        let grid = field.grid().expect("a field that reads a grid").clone();
        let centre: crate::shape::P3 = std::array::from_fn(|k| 0.5 * (within.0[k] + within.1[k]));
        let bounds = grid.solid_box().and_then(|b| crate::bounds::meet(&b, &within)).unwrap_or((centre, centre));
        SdfKernel { solid: Some(grid), ..SdfKernel::splash(field, Some(bounds)) }
    }

    /// The kernel as points in `region` (its frame) read it: a gridded field with the piece of
    /// its grid they read, any other the same.
    pub fn cropped(&self, region: &crate::bounds::Bounds) -> SdfKernel {
        let Some(s) = &self.splash else { return self.clone() };
        let Some(g) = s.grid() else { return self.clone() };
        let piece = g.crop(region);
        if piece.hash() == g.hash() {
            return self.clone();
        }
        SdfKernel { solid: self.solid.clone(), ..SdfKernel::splash(s.with_grid(piece), self.bounds) }
    }
}

impl std::fmt::Debug for SdfKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SdfKernel({:016x})", self.key)
    }
}

/// One node of a shape.
#[derive(Clone, Debug)]
pub enum SdfNode {
    Sphere { radius: f64 },
    /// `radius` rounds every edge inside `size`.
    Box { size: P3, radius: f64 },
    /// Along Y, `height` high: radius at the bottom, `top_radius` at the top.
    Cylinder { radius: f64, top_radius: f64, height: f64 },
    /// In the XZ plane.
    Torus { radius: f64, tube: f64 },
    Capsule { a: P3, b: P3, radius: f64 },
    Ellipsoid { radii: P3 },
    /// A gyroid sheet of period and wall.
    Gyroid { period: f64, wall: f64 },
    /// The first of `of` combined with each next one in order; `blend` 0 is sharp.
    Combine { op: SdfOp, blend: f64, of: Vec<SdfNode> },
    /// A skin `thickness` thick each side of the surface.
    Shell { thickness: f64, of: Box<SdfNode> },
    /// The surface grown outward by `radius`.
    Round { radius: f64, of: Box<SdfNode> },
    /// `of` scaled, then turned about X, Y, Z (degrees), then moved by `at`.
    Transform { at: P3, rotate: P3, scale: f64, of: Box<SdfNode> },
    Kernel(SdfKernel),
    /// A triangle mesh's signed distance (its own frame; place it with a Transform).
    Mesh(Arc<crate::mesh_field::MeshField>),
    /// Separate links (chains, chainmail): closed polylines swept by one radius, each in its own slot.
    Links(Arc<crate::links::Links>),
    /// Smooth tubes through points, each point with its own radius ([`crate::tubes`]).
    Tubes(Arc<crate::tubes::Tubes>),
    /// A sketch extruded or revolved ([`crate::sketches`]).
    Sketch(Arc<crate::sketches::SketchSolid>),
    /// `of` in material `slot` of [`SdfShape::materials`] (0 is the default);
    /// the innermost Material wins. Slots through the other nodes: see
    /// [`distance_slot`].
    Material { slot: u8, within: Option<Box<SdfNode>>, of: Box<SdfNode> },
    /// `of` placed at each of `places`: the nearest copy. `of` keeps its own
    /// key ([`SdfNode::key`]), so moving copies re-bakes nothing.
    Instance { places: Vec<SdfPlace>, of: Box<SdfNode> },
    /// `of` (object space, rest pose) bound to bone `id`, whose rest frame is
    /// `rest`; the pose is a renderer's runtime data.
    Bone { id: u32, rest: SdfPlace, of: Box<SdfNode> },
    /// `of` warped, its distance divided by `lipschitz` (made by
    /// [`SdfNode::deform`] from the warp and `of`'s bounds).
    Deform { deform: SdfDeform, lipschitz: f64, of: Box<SdfNode> },
    /// The picking id of one source part: the low 32 bits of the sha256 of
    /// its source id (`bolts[2]`, `left.body`), see [`part_id`].
    Id { id: u32, of: Box<SdfNode> },
    /// `of` sculpted by the shape strokes of a strokes log in `of`'s frame
    /// ([`crate::strokes`]): each applied one in order, its tube smooth-unioned
    /// (raise) or smooth-subtracted (lower, crease). A point reads only the
    /// strokes indexed to its brick; culled to a region it is the plain
    /// Combines of the capsules there ([`crate::bounds::cull`]), so the engines
    /// draw it with the nodes they have.
    Sculpt { strokes: Arc<crate::strokes::Strokes>, of: Box<SdfNode> },
    /// Sparse part-local clay over the analytic field.
    Clay { island: Arc<crate::clay::ClayIsland>, of: Box<SdfNode> },
    /// `of` displaced by a pattern ([`crate::texture`]): a knurl, a hex grip, noise.
    Texture { tex: Arc<crate::texture::SdfTexture>, of: Box<SdfNode> },
}

/// A rigid placement with a uniform scale: scaled, then turned by the unit
/// quaternion `rotate` (x y z w), then moved by `at`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SdfPlace {
    pub at: P3,
    pub rotate: [f64; 4],
    pub scale: f64,
}

impl SdfPlace {
    pub const IDENTITY: SdfPlace = SdfPlace { at: [0.0; 3], rotate: [0.0, 0.0, 0.0, 1.0], scale: 1.0 };

    /// A point of the placed node into the outer frame.
    pub fn out_of(&self, q: P3) -> P3 {
        let r = quat_rotate(self.rotate, q.map(|x| x * self.scale));
        std::array::from_fn(|i| r[i] + self.at[i])
    }

    /// A point of the outer frame into the placed node.
    pub fn into(&self, p: P3) -> P3 {
        let [x, y, z, w] = self.rotate;
        quat_rotate([-x, -y, -z, w], std::array::from_fn(|i| p[i] - self.at[i])).map(|v| v / self.scale)
    }
}

/// `v` turned by the unit quaternion `q` (x y z w).
pub fn quat_rotate(q: [f64; 4], v: P3) -> P3 {
    let u = [q[0], q[1], q[2]];
    let cross = |a: P3, b: P3| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    let t = cross(u, v).map(|c| c * 2.0);
    let ut = cross(u, t);
    std::array::from_fn(|i| v[i] + q[3] * t[i] + ut[i])
}

/// The unit quaternion of turns about X, then Y, then Z (degrees): the
/// rotation of [`SdfNode::Transform`].
pub fn quat_from_degrees(deg: P3) -> [f64; 4] {
    let h = deg.map(|d| d.to_radians() * 0.5);
    let (sx, cx) = h[0].sin_cos();
    let (sy, cy) = h[1].sin_cos();
    let (sz, cz) = h[2].sin_cos();
    // q = qz * qy * qx
    [sx * cy * cz - cx * sy * sz, cx * sy * cz + sx * cy * sz, cx * cy * sz - sx * sy * cz, cx * cy * cz + sx * sy * sz]
}

/// A warp of [`SdfNode::Deform`]. Each works about the node's own axes
/// through its origin; a Transform round it picks another axis and centre.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SdfDeform {
    /// Turned about Y by `rate` radians per unit of height.
    Twist { rate: f64 },
    /// Bent in the XY plane about Z: turned by `rate` radians per unit of X.
    Bend { rate: f64 },
    /// X and Z scaled by `1 + rate * y` (kept above zero over the node).
    Taper { rate: f64 },
    /// Mirrored across the plane through the origin normal to `axis` (0 x,
    /// 1 y, 2 z): the half on the positive side, twice.
    Mirror { axis: u8 },
    /// Stretched along its own axes by `scale` (each above zero): a placement that scales a
    /// part by axis ([`stretched`]). Its value, divided by the warp's bound, is the source's
    /// times the smallest of `scale`: a lower bound on the distance.
    Stretch { scale: P3 },
}

/// The smallest taper scale used: a taper that reaches zero is clamped here.
pub const TAPER_MIN: f64 = 1e-3;

impl SdfDeform {
    /// A bound on how much the warp stretches distances over a node with
    /// bounds `of` (its own frame); `None` bounds count as a unit box.
    pub fn lipschitz(&self, of: Option<&crate::bounds::Bounds>) -> f64 {
        let b = of.copied().unwrap_or(([-1.0; 3], [1.0; 3]));
        let ext = |i: usize| b.0[i].abs().max(b.1[i].abs());
        // The largest stretch of a unit shear by `s`.
        let shear = |s: f64| (s.abs() + (s * s + 4.0).sqrt()) * 0.5;
        match *self {
            SdfDeform::Twist { rate } => shear(rate * ext(0).hypot(ext(2))),
            SdfDeform::Bend { rate } => shear(rate * ext(0).hypot(ext(1))),
            SdfDeform::Taper { rate } => {
                let (s0, s1) = (1.0 + rate * b.0[1], 1.0 + rate * b.1[1]);
                let smin = s0.min(s1).max(TAPER_MIN);
                (1.0 / smin).max(1.0) + rate.abs() * ext(0).hypot(ext(2)) / smin
            }
            SdfDeform::Mirror { .. } => 1.0,
            SdfDeform::Stretch { scale } => 1.0 / scale[0].min(scale[1]).min(scale[2]),
        }
    }

    /// A point of the outer frame into the warped node.
    pub fn warp(&self, p: Vec3d) -> Vec3d {
        match *self {
            SdfDeform::Twist { rate } => {
                let (s, c) = (rate * p.y).sin_cos();
                Vec3d::new(c * p.x + s * p.z, p.y, -s * p.x + c * p.z)
            }
            SdfDeform::Bend { rate } => {
                let (s, c) = (rate * p.x).sin_cos();
                Vec3d::new(c * p.x + s * p.y, -s * p.x + c * p.y, p.z)
            }
            SdfDeform::Taper { rate } => {
                let k = 1.0 / (1.0 + rate * p.y).max(TAPER_MIN);
                Vec3d::new(p.x * k, p.y, p.z * k)
            }
            SdfDeform::Mirror { axis } => match axis {
                0 => Vec3d::new(p.x.abs(), p.y, p.z),
                1 => Vec3d::new(p.x, p.y.abs(), p.z),
                _ => Vec3d::new(p.x, p.y, p.z.abs()),
            },
            SdfDeform::Stretch { scale } => Vec3d::new(p.x / scale[0], p.y / scale[1], p.z / scale[2]),
        }
    }
}

impl SdfNode {
    /// Whether a run so far of a program under this node, for any reader, had a `while` or `loop`
    /// reach the language's stop ([`crate::SdfSplashExpr::stopped`]): its value there is what the
    /// loop had by then.
    pub fn loop_stopped(&self) -> bool {
        use SdfNode::*;
        let kernel = |k: &SdfKernel| k.splash.as_ref().is_some_and(|s| s.stopped());
        match self {
            Sphere { .. } | Box { .. } | Cylinder { .. } | Torus { .. } | Capsule { .. } | Ellipsoid { .. } | Gyroid { .. } | Mesh(_) | Links(_) | Tubes(_) | Sketch(_) => false,
            Kernel(k) => kernel(k),
            Combine { of, .. } => of.iter().any(SdfNode::loop_stopped),
            Material { within, of, .. } => of.loop_stopped() || within.as_deref().is_some_and(SdfNode::loop_stopped),
            Texture { tex, of } => kernel(&tex.kernel) || of.loop_stopped(),
            Shell { of, .. } | Round { of, .. } | Transform { of, .. } | Instance { of, .. } | Bone { of, .. } | Deform { of, .. } | Id { of, .. } | Sculpt { of, .. } | Clay { of, .. } => of.loop_stopped(),
        }
    }

    /// The node as a field: [`distance`] and [`distance_many`] at its points, bit for bit, and
    /// read only as far as bounds need ([`Sdf3::distance_bounded`]).
    pub fn field(&self) -> Arc<dyn Sdf3 + Send + Sync> {
        Arc::new(Compiled::new(self))
    }

    /// `of` warped by `deform`, with its Lipschitz bound.
    pub fn deform(deform: SdfDeform, of: SdfNode) -> SdfNode {
        let lipschitz = deform.lipschitz(crate::bounds::node_bounds(&of).as_ref());
        SdfNode::Deform { deform, lipschitz, of: Box::new(of) }
    }

    /// The canonical encoding of this subtree.
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out(Vec::new());
        o.node(self);
        o.0
    }

    /// This subtree's own identity (a renderer bakes an instanced node once
    /// by it).
    pub fn key(&self) -> [u8; 32] {
        makepad_core_util::sha256::sha256(&self.encode())
    }
}

/// The picking id of a source part id: the low 32 bits of its sha256.
pub fn part_id(source_id: &str) -> u32 {
    let h = makepad_core_util::sha256::sha256(source_id.as_bytes());
    u32::from_le_bytes([h[0], h[1], h[2], h[3]])
}

/// A material of [`SdfShape::materials`]; outside the shape's key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SdfMaterial {
    pub albedo: [f32; 3],
    pub fade: f32,
    pub metal: f32,
    pub rough: f32,
    pub emissive: f32,
    pub emissive_color: [f32; 3],
    pub unlit: bool,
    pub colorize: bool,
    pub splat: SdfSplat,
}

impl Default for SdfMaterial {
    fn default() -> Self {
        SdfMaterial { albedo: [0.8; 3], fade: 0.0, metal: 0.0, rough: 0.5, emissive: 0.0, emissive_color: [1.0; 3], unlit: false, colorize: false, splat: SdfSplat::default() }
    }
}

/// A material's splat look.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SdfSplat {
    pub size: f32,
    pub opacity: f32,
    pub fluff: f32,
    pub jitter_size: f32,
    pub jitter_pos: f32,
    pub jitter_rot: f32,
    pub jitter_bump: f32,
    pub jitter_metal: f32,
    pub jitter_bright: f32,
    pub jitter_color: f32,
}

/// A shape, a box it fits in and its material table (slot `i` is
/// `materials[i]`; a missing slot is the default material).
#[derive(Clone, Debug)]
pub struct SdfShape {
    pub root: SdfNode,
    pub min: P3,
    pub max: P3,
    /// Outside the key: a colour change re-meshes and re-bakes nothing.
    pub materials: Vec<SdfMaterial>,
}

// ---- encoding

const MAGIC: &[u8; 4] = b"SDF1";

struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f(&mut self, v: f64) {
        self.u64(if v == 0.0 { 0 } else { v.to_bits() });
    }
    fn p3(&mut self, p: P3) {
        p.iter().for_each(|x| self.f(*x));
    }
    fn place(&mut self, p: &SdfPlace) {
        self.p3(p.at);
        p.rotate.iter().for_each(|x| self.f(*x));
        self.f(p.scale);
    }
    fn node(&mut self, n: &SdfNode) {
        match n {
            SdfNode::Sphere { radius } => {
                self.u8(0);
                self.f(*radius);
            }
            SdfNode::Box { size, radius } => {
                self.u8(1);
                self.p3(*size);
                self.f(*radius);
            }
            SdfNode::Cylinder { radius, top_radius, height } => {
                self.u8(2);
                self.f(*radius);
                self.f(*top_radius);
                self.f(*height);
            }
            SdfNode::Torus { radius, tube } => {
                self.u8(3);
                self.f(*radius);
                self.f(*tube);
            }
            SdfNode::Capsule { a, b, radius } => {
                self.u8(4);
                self.p3(*a);
                self.p3(*b);
                self.f(*radius);
            }
            SdfNode::Ellipsoid { radii } => {
                self.u8(5);
                self.p3(*radii);
            }
            SdfNode::Gyroid { period, wall } => {
                self.u8(6);
                self.f(*period);
                self.f(*wall);
            }
            SdfNode::Combine { op, blend, of } => {
                self.u8(7);
                self.u8(*op as u8);
                self.f(*blend);
                self.u64(of.len() as u64);
                of.iter().for_each(|c| self.node(c));
            }
            SdfNode::Shell { thickness, of } => {
                self.u8(8);
                self.f(*thickness);
                self.node(of);
            }
            SdfNode::Round { radius, of } => {
                self.u8(9);
                self.f(*radius);
                self.node(of);
            }
            SdfNode::Transform { at, rotate, scale, of } => {
                self.u8(10);
                self.p3(*at);
                self.p3(*rotate);
                self.f(*scale);
                self.node(of);
            }
            SdfNode::Kernel(k) => {
                self.u8(11);
                self.u64(k.key);
                // The declared box decides culling: part of the identity.
                if let Some((lo, hi)) = k.bounds {
                    self.p3(lo);
                    self.p3(hi);
                }
            }
            SdfNode::Mesh(m) => {
                self.u8(12);
                self.u64(m.key());
            }
            SdfNode::Material { slot, within, of } => {
                self.u8(13);
                self.u8(*slot);
                match within {
                    Some(w) => {
                        self.u8(1);
                        self.node(w);
                    }
                    None => self.u8(0),
                }
                self.node(of);
            }
            SdfNode::Instance { places, of } => {
                self.u8(14);
                self.u64(places.len() as u64);
                places.iter().for_each(|p| self.place(p));
                self.node(of);
            }
            SdfNode::Bone { id, rest, of } => {
                self.u8(15);
                self.u64(*id as u64);
                self.place(rest);
                self.node(of);
            }
            SdfNode::Deform { deform, lipschitz, of } => {
                self.u8(16);
                match *deform {
                    SdfDeform::Twist { rate } => {
                        self.u8(0);
                        self.f(rate);
                    }
                    SdfDeform::Bend { rate } => {
                        self.u8(1);
                        self.f(rate);
                    }
                    SdfDeform::Taper { rate } => {
                        self.u8(2);
                        self.f(rate);
                    }
                    SdfDeform::Mirror { axis } => {
                        self.u8(3);
                        self.u8(axis);
                    }
                    SdfDeform::Stretch { scale } => {
                        self.u8(4);
                        scale.iter().for_each(|v| self.f(*v));
                    }
                }
                self.f(*lipschitz);
                self.node(of);
            }
            SdfNode::Id { id, of } => {
                self.u8(17);
                self.u64(*id as u64);
                self.node(of);
            }
            SdfNode::Links(l) => {
                self.u8(18);
                l.key().iter().for_each(|b| self.u8(*b));
            }
            SdfNode::Tubes(t) => {
                self.u8(21);
                t.key().iter().for_each(|b| self.u8(*b));
            }
            SdfNode::Sketch(s) => {
                self.u8(22);
                s.key().iter().for_each(|b| self.u8(*b));
            }
            SdfNode::Sculpt { strokes, of } => {
                self.u8(19);
                self.u64(strokes.shape_key());
                self.node(of);
            }
            SdfNode::Clay { island, of } => {
                // A spray-only island has exactly the geometry of its base.
                if !island.bricks.is_empty() {
                    self.u8(23);
                    self.u64(island.content_hash);
                }
                self.node(of);
            }
            SdfNode::Texture { tex, of } => {
                self.u8(20);
                self.u64(tex.kernel.key);
                match tex.project {
                    crate::texture::TexProject::Axis(a) => self.u8(a),
                    crate::texture::TexProject::Triplanar => self.u8(3),
                }
                for v in [tex.kscale, tex.depth, tex.lipschitz, tex.step] {
                    self.f(v);
                }
                for m in [tex.top, tex.bottom] {
                    let (lo, hi) = m.unwrap_or((2.0, 2.0));
                    self.f(lo);
                    self.f(hi);
                }
                self.node(of);
            }
        }
    }
}

fn uses_clay(strokes: &crate::strokes::Strokes) -> bool {
    use crate::strokes::StrokeOp;
    strokes.applied().any(|(_, s)| {
        matches!(s.op, StrokeOp::ClayAdd | StrokeOp::ClayCarve | StrokeOp::Smooth | StrokeOp::Flatten | StrokeOp::Spraypaint { .. } | StrokeOp::Grab | StrokeOp::SurfaceFollow)
            || s.color_slot().is_some()
            || s.finish.is_some()
    })
}

impl SdfShape {
    /// The canonical encoding (each kernel by its key).
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out(MAGIC.to_vec());
        o.p3(self.min);
        o.p3(self.max);
        o.node(&self.root);
        o.0
    }

    /// The canonical identity: the encoding's hash.
    pub fn key(&self) -> [u8; 32] {
        makepad_core_util::sha256::sha256(&self.encode())
    }

    /// The shape as a field.
    pub fn field(&self) -> Arc<dyn Sdf3 + Send + Sync> {
        self.root.field()
    }

    /// Apply the model-frame log under the placement's stretch. Uncolored legacy Raise, Lower
    /// and Crease keep their analytic tubes until a grid brush, spray or colored stroke needs
    /// ordered clay replay.
    pub fn sculpted(self, strokes: Arc<crate::strokes::Strokes>) -> SdfShape {
        if uses_clay(&strokes) {
            let pitch = strokes.clay_pitch();
            return self.clay_sculpted(strokes, pitch);
        }
        self.map_sculpt(|root| {
            let of = match root {
                SdfNode::Sculpt { of, .. } | SdfNode::Clay { of, .. } => of,
                root => Box::new(root),
            };
            let bounds = strokes.raised_bounds();
            (SdfNode::Sculpt { strokes, of }, bounds)
        })
    }

    /// The shape with `island` as its clay, over the base under any sculpt it has: what
    /// [`Self::clay_sculpted`] makes of a log, for an island baked of that log elsewhere (over
    /// this base, at the log's pitch). An island that holds nothing leaves the base.
    pub fn with_clay(self, island: Arc<crate::clay::ClayIsland>) -> SdfShape {
        self.map_sculpt(|root| {
            let of = match root {
                SdfNode::Clay { of, .. } | SdfNode::Sculpt { of, .. } => of,
                root => Box::new(root),
            };
            if island.bricks.is_empty() && island.colors.is_empty() && island.finishes.is_empty() {
                return (*of, None);
            }
            let bounds = island.bounds;
            (SdfNode::Clay { island, of }, bounds)
        })
    }

    /// Replace the shape and spray strokes on the base, in the model frame before placement stretch.
    pub fn clay_sculpted(self, strokes: Arc<crate::strokes::Strokes>, pitch: f32) -> SdfShape {
        self.map_sculpt(|root| {
            let of = match root {
                SdfNode::Clay { of, .. } | SdfNode::Sculpt { of, .. } => of,
                root => Box::new(root),
            };
            let island = crate::clay::ClayIsland::from_strokes(pitch, &strokes, &|p| distance(&of, v3(p)));
            if island.bricks.is_empty() && island.colors.is_empty() && island.finishes.is_empty() {
                return (*of, None);
            }
            let bounds = island.bounds;
            (SdfNode::Clay { island: Arc::new(island), of }, bounds)
        })
    }

    /// The log including pending gestures. A committed clay snapshot already contains its
    /// prefix, so only replay the draft on a copy-on-write island.
    pub fn sculpt_preview(self, strokes: Arc<crate::strokes::Strokes>, first_draft: usize) -> SdfShape {
        if !matches!(self.sculpt_root(), SdfNode::Clay { .. }) {
            return self.sculpted(strokes);
        }
        self.map_sculpt(|root| {
            let SdfNode::Clay { mut island, of } = root else { unreachable!() };
            for i in first_draft..strokes.len() {
                Arc::make_mut(&mut island).apply_stroke(strokes.stroke(i), strokes.stroke_points(i), &|p| distance(&of, v3(p)));
            }
            let bounds = island.bounds;
            (SdfNode::Clay { island, of }, bounds)
        })
    }

    /// The root in the brush's model frame, before any placement stretch.
    pub fn sculpt_root(&self) -> &SdfNode {
        match &self.root {
            SdfNode::Deform { deform: SdfDeform::Stretch { .. }, of, .. } => of,
            root => root,
        }
    }

    fn map_sculpt(self, build: impl FnOnce(SdfNode) -> (SdfNode, Option<(P3, P3)>)) -> SdfShape {
        let (stretch, root) = match self.root {
            SdfNode::Deform { deform: SdfDeform::Stretch { scale }, lipschitz, of } => (Some((scale, lipschitz)), *of),
            root => (None, root),
        };
        let (root, bounds) = build(root);
        let (mut min, mut max) = (self.min, self.max);
        if let Some((lo, hi)) = bounds {
            let s = stretch.map_or([1.0; 3], |(s, _)| s);
            for k in 0..3 {
                min[k] = min[k].min(lo[k] * s[k]);
                max[k] = max[k].max(hi[k] * s[k]);
            }
        }
        let root = match stretch {
            Some((scale, lipschitz)) => SdfNode::Deform { deform: SdfDeform::Stretch { scale }, lipschitz, of: Box::new(root) },
            None => root,
        };
        SdfShape { root, min, max, materials: self.materials }
    }
}

/// `shape` under the affine `m` (row-major, `out = m * p`) split so that its value stays a
/// distance in the outer frame: (the shape the split leaves, the rest of `m`). A turn, a move
/// and one uniform scale keep a distance, so under them the shape stays as it is (None). A map
/// that also stretches the shape along its own axes (its columns at right angles, of unequal
/// lengths: a part scaled by axis, then turned) takes the stretch over the smallest scale into
/// the shape, as a [`SdfDeform::Stretch`] at its root, whose value is a lower bound on the
/// distance; what is left of `m` turns, moves and scales by that smallest scale. A shape with a
/// stretch at its root already (split before) takes the two as one. None: a map that shears or
/// flattens.
pub fn stretched(shape: &SdfShape, m: &[[f64; 4]; 3]) -> Option<(Option<SdfShape>, [[f64; 4]; 3])> {
    let col = |c: usize| [m[0][c], m[1][c], m[2][c]];
    let dot = |a: P3, b: P3| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let l: P3 = std::array::from_fn(|c| dot(col(c), col(c)).sqrt());
    let (least, most) = (l[0].min(l[1]).min(l[2]), l[0].max(l[1]).max(l[2]));
    if !(least > 1e-12 * most.max(1.0)) || !least.is_finite() || !most.is_finite() {
        return None;
    }
    if (0..3).any(|i| (i + 1..3).any(|j| dot(col(i), col(j)).abs() > 1e-9 * l[i] * l[j])) {
        return None;
    }
    if most - least <= 1e-9 * most {
        return Some((None, *m));
    }
    let scale: P3 = std::array::from_fn(|c| l[c] / least);
    let rest = std::array::from_fn(|r| [m[r][0] / scale[0], m[r][1] / scale[1], m[r][2] / scale[2], m[r][3]]);
    let (min, max) = crate::bounds::deform_bounds(&SdfDeform::Stretch { scale }, &(shape.min, shape.max));
    let (of, total) = match &shape.root {
        SdfNode::Deform { deform: SdfDeform::Stretch { scale: before }, of, .. } => (of.clone(), std::array::from_fn(|k| before[k] * scale[k])),
        root => (Box::new(root.clone()), scale),
    };
    let deform = SdfDeform::Stretch { scale: total };
    let root = SdfNode::Deform { deform, lipschitz: deform.lipschitz(None), of };
    Some((Some(SdfShape { root, min, max, materials: shape.materials.clone() }), rest))
}

/// The field evaluator owns its matrices. The public tree remains editable and its
/// canonical encoding unchanged; constructing another field compiles its current tree.
/// Batched kernels keep their vectorized path. The leaves read under bounds are their own
/// ([`crate::bounded`]): a mesh, numbered for its hints ([`Hints::part`]), and tubes with no
/// fillet; a combination knows which of its operands read under bounds.
pub(crate) enum Compiled {
    Leaf(SdfNode),
    Mesh(Arc<crate::mesh_field::MeshField>, usize),
    Tubes(Arc<crate::tubes::Tubes>),
    Combine(SdfOp, f64, Vec<Compiled>, Vec<bool>),
    Shell(f64, Box<Compiled>),
    Round(f64, Box<Compiled>),
    Transform { at: P3, rotation: [[f64; 3]; 3], scale: f64, of: Box<Compiled> },
    Instance(Vec<SdfPlace>, Box<Compiled>),
    Deform(SdfDeform, f64, Box<Compiled>),
    Sculpt(Arc<crate::strokes::Strokes>, Box<Compiled>),
    Texture(Arc<crate::texture::SdfTexture>, Box<Compiled>),
}

impl Compiled {
    pub(crate) fn new(node: &SdfNode) -> Self {
        Self::of(node, &mut 0)
    }

    /// `node`, its meshes numbered from `meshes` on.
    fn of(node: &SdfNode, meshes: &mut usize) -> Self {
        match node {
            SdfNode::Combine { op, blend, of } => {
                let of: Vec<Compiled> = of.iter().map(|c| Self::of(c, meshes)).collect();
                let bounded = of.iter().map(Compiled::reads_bounded).collect();
                Self::Combine(*op, *blend, of, bounded)
            }
            SdfNode::Shell { thickness, of } => Self::Shell(*thickness, Box::new(Self::of(of, meshes))),
            SdfNode::Round { radius, of } => Self::Round(*radius, Box::new(Self::of(of, meshes))),
            SdfNode::Transform { at, rotate, scale, of } => Self::Transform { at: *at, rotation: rot(*rotate), scale: *scale, of: Box::new(Self::of(of, meshes)) },
            SdfNode::Material { of, .. } | SdfNode::Bone { of, .. } | SdfNode::Id { of, .. } => Self::of(of, meshes),
            SdfNode::Instance { places, of } => Self::Instance(places.clone(), Box::new(Self::of(of, meshes))),
            SdfNode::Deform { deform, lipschitz, of } => Self::Deform(*deform, *lipschitz, Box::new(Self::of(of, meshes))),
            SdfNode::Sculpt { strokes, of } => Self::Sculpt(strokes.clone(), Box::new(Self::of(of, meshes))),
            SdfNode::Texture { tex, of } => Self::Texture(tex.clone(), Box::new(Self::of(of, meshes))),
            SdfNode::Mesh(m) => {
                *meshes += 1;
                Self::Mesh(m.clone(), *meshes - 1)
            }
            SdfNode::Tubes(t) if t.blend == 0.0 => Self::Tubes(t.clone()),
            SdfNode::Sphere { .. } | SdfNode::Box { .. } | SdfNode::Cylinder { .. }
            | SdfNode::Torus { .. } | SdfNode::Capsule { .. } | SdfNode::Ellipsoid { .. }
            | SdfNode::Gyroid { .. } | SdfNode::Kernel(_) | SdfNode::Links(_) | SdfNode::Tubes(_) | SdfNode::Sketch(_) | SdfNode::Clay { .. } => Self::Leaf(node.clone()),
        }
    }

    /// A leaf read under bounds is in it, through no sculpt or texture (they read theirs in full).
    fn reads_bounded(&self) -> bool {
        match self {
            Self::Mesh(..) | Self::Tubes(_) => true,
            Self::Combine(_, _, _, bounded) => bounded.contains(&true),
            Self::Shell(_, of) | Self::Round(_, of) | Self::Transform { of, .. } | Self::Instance(_, of) | Self::Deform(_, _, of) => of.reads_bounded(),
            Self::Leaf(_) | Self::Sculpt(..) | Self::Texture(..) => false,
        }
    }
}

/// A point of a [`Compiled::Transform`]'s parent into its frame: the subtraction, transpose
/// multiply, reciprocal and scale in precisely the order of [`transform_into`].
pub(crate) fn framed(at: &P3, r: &[[f64; 3]; 3], scale: f64, p: Vec3d) -> Vec3d {
    let d = p - Vec3d::new(at[0], at[1], at[2]);
    Vec3d::new(r[0][0] * d.x + r[1][0] * d.y + r[2][0] * d.z, r[0][1] * d.x + r[1][1] * d.y + r[2][1] * d.z, r[0][2] * d.x + r[1][2] * d.y + r[2][2] * d.z) * (1.0 / scale)
}

impl Sdf3 for Compiled {
    /// Read only as far as the bounds need ([`crate::bounded`]).
    fn distance_bounded(&self, p: Vec3d, lower: f64, upper: f64, hints: &mut Hints) -> f64 {
        self.bounded(p, lower, upper, hints)
    }

    fn distance_many_bounded(&self, ps: &[Vec3d], lower: f64, upper: f64, out: &mut [f64], hints: &mut Hints) {
        self.bounded_many(ps, lower, upper, out, hints)
    }

    fn distance(&self, p: Vec3d) -> f64 {
        match self {
            Self::Leaf(node) => distance(node, p),
            Self::Mesh(m, _) => m.signed64(p),
            Self::Tubes(t) => t.distance(p),
            Self::Combine(op, blend, of, _) => {
                let mut d = of[0].distance(p);
                for child in &of[1..] {
                    let e = child.distance(p);
                    d = match op {
                        SdfOp::Union => smin(d, e, *blend),
                        SdfOp::Intersection => -smin(-d, -e, *blend),
                        SdfOp::Difference => -smin(-d, e, *blend),
                    };
                }
                d
            }
            Self::Shell(thickness, of) => of.distance(p).abs() - thickness,
            Self::Round(radius, of) => of.distance(p) - radius,
            Self::Transform { at, rotation, scale, of } => of.distance(framed(at, rotation, *scale, p)) * scale,
            Self::Instance(places, of) => places.iter().map(|pl| of.distance(v3(pl.into([p.x, p.y, p.z]))) * pl.scale).fold(f64::INFINITY, f64::min),
            Self::Deform(deform, lipschitz, of) => of.distance(deform.warp(p)) / lipschitz,
            Self::Sculpt(strokes, of) => strokes.sculpt([p.x, p.y, p.z], of.distance(p), smin),
            Self::Texture(tex, of) => tex.eval(p, |q| of.distance(q)),
        }
    }

    fn distance_many(&self, ps: &[Vec3d], out: &mut [f64]) {
        match self {
            Self::Leaf(n) => distance_many(n, ps, out),
            Self::Mesh(m, _) => {
                for (p, o) in ps.iter().zip(out.iter_mut()) {
                    *o = m.signed64(*p);
                }
            }
            Self::Tubes(t) => {
                for (p, o) in ps.iter().zip(out.iter_mut()) {
                    *o = t.distance(*p);
                }
            }
            Self::Combine(op, blend, of, _) => {
                of[0].distance_many(ps, out);
                let mut e = vec![0.0; ps.len()];
                for c in &of[1..] {
                    c.distance_many(ps, &mut e);
                    for (d, x) in out.iter_mut().zip(&e) {
                        *d = match op {
                            SdfOp::Union => smin(*d, *x, *blend),
                            SdfOp::Intersection => -smin(-*d, -*x, *blend),
                            SdfOp::Difference => -smin(-*d, *x, *blend),
                        };
                    }
                }
            }
            Self::Shell(thickness, of) => {
                of.distance_many(ps, out);
                out.iter_mut().for_each(|d| *d = d.abs() - thickness);
            }
            Self::Round(radius, of) => {
                of.distance_many(ps, out);
                out.iter_mut().for_each(|d| *d -= radius);
            }
            Self::Transform { at, rotation, scale, of } => {
                let q: Vec<Vec3d> = ps.iter().map(|p| framed(at, rotation, *scale, *p)).collect();
                of.distance_many(&q, out);
                out.iter_mut().for_each(|d| *d *= scale);
            }
            Self::Instance(places, of) => {
                out.iter_mut().for_each(|d| *d = f64::INFINITY);
                let mut e = vec![0.0; ps.len()];
                for pl in places {
                    let q: Vec<Vec3d> = ps.iter().map(|p| v3(pl.into([p.x, p.y, p.z]))).collect();
                    of.distance_many(&q, &mut e);
                    for (d, x) in out.iter_mut().zip(&e) {
                        *d = d.min(x * pl.scale);
                    }
                }
            }
            Self::Deform(deform, lipschitz, of) => {
                let q: Vec<Vec3d> = ps.iter().map(|p| deform.warp(*p)).collect();
                of.distance_many(&q, out);
                out.iter_mut().for_each(|d| *d /= lipschitz);
            }
            Self::Sculpt(strokes, of) => {
                of.distance_many(ps, out);
                for (p, d) in ps.iter().zip(out.iter_mut()) {
                    *d = strokes.sculpt([p.x, p.y, p.z], *d, smin);
                }
            }
            Self::Texture(tex, of) => tex.eval_many(ps, out, |q, o| of.distance_many(q, o)),
        }
    }
}

/// [`distance`] at many points: a kernel answers its points in one call.
pub fn distance_many(n: &SdfNode, ps: &[Vec3d], out: &mut [f64]) {
    match n {
        SdfNode::Kernel(k) => k.field.distance_many(ps, out),
        SdfNode::Combine { op, blend, of } => {
            distance_many(&of[0], ps, out);
            let mut e = vec![0.0; ps.len()];
            for c in &of[1..] {
                distance_many(c, ps, &mut e);
                for (d, x) in out.iter_mut().zip(&e) {
                    *d = match op {
                        SdfOp::Union => smin(*d, *x, *blend),
                        SdfOp::Intersection => -smin(-*d, -*x, *blend),
                        SdfOp::Difference => -smin(-*d, *x, *blend),
                    };
                }
            }
        }
        SdfNode::Shell { thickness, of } => {
            distance_many(of, ps, out);
            out.iter_mut().for_each(|d| *d = d.abs() - thickness);
        }
        SdfNode::Round { radius, of } => {
            distance_many(of, ps, out);
            out.iter_mut().for_each(|d| *d -= radius);
        }
        SdfNode::Transform { at, rotate, scale, of } => {
            let r = rot(*rotate);
            let q: Vec<Vec3d> = ps
                .iter()
                .map(|p| {
                    let d = *p - Vec3d::new(at[0], at[1], at[2]);
                    Vec3d::new(r[0][0] * d.x + r[1][0] * d.y + r[2][0] * d.z, r[0][1] * d.x + r[1][1] * d.y + r[2][1] * d.z, r[0][2] * d.x + r[1][2] * d.y + r[2][2] * d.z) * (1.0 / scale)
                })
                .collect();
            distance_many(of, &q, out);
            out.iter_mut().for_each(|d| *d *= scale);
        }
        SdfNode::Material { of, .. } | SdfNode::Bone { of, .. } | SdfNode::Id { of, .. } => distance_many(of, ps, out),
        SdfNode::Instance { places, of } => {
            out.iter_mut().for_each(|d| *d = f64::INFINITY);
            let mut e = vec![0.0; ps.len()];
            for pl in places {
                let q: Vec<Vec3d> = ps.iter().map(|p| v3(pl.into([p.x, p.y, p.z]))).collect();
                distance_many(of, &q, &mut e);
                for (d, x) in out.iter_mut().zip(&e) {
                    *d = d.min(x * pl.scale);
                }
            }
        }
        SdfNode::Deform { deform, lipschitz, of } => {
            let q: Vec<Vec3d> = ps.iter().map(|p| deform.warp(*p)).collect();
            distance_many(of, &q, out);
            out.iter_mut().for_each(|d| *d /= lipschitz);
        }
        SdfNode::Sculpt { strokes, of } => {
            distance_many(of, ps, out);
            for (p, d) in ps.iter().zip(out.iter_mut()) {
                *d = strokes.sculpt([p.x, p.y, p.z], *d, smin);
            }
        }
        SdfNode::Texture { tex, of } => tex.eval_many(ps, out, |q, o| distance_many(of, q, o)),
        other => {
            for (p, o) in ps.iter().zip(out.iter_mut()) {
                *o = distance(other, *p);
            }
        }
    }
}

pub(crate) fn v3(p: P3) -> Vec3d {
    Vec3d::new(p[0], p[1], p[2])
}

/// The distance of one node at `p` and the material slot there:
/// - Material: the innermost wins (0 outside every Material); one with a
///   `within` region gives its slot only inside the region (distance <= 0)
///   and its distance is always its child's;
/// - union and smooth union: the nearer operand's (a tie keeps the earlier);
/// - difference: the base's (a cut surface takes the base material);
/// - intersection: the farther operand's (a tie keeps the earlier);
/// - Instance: the nearest copy's; every other node: its child's.
pub fn distance_slot(n: &SdfNode, p: Vec3d) -> (f64, u8) {
    slot_in(n, p, 0)
}

/// The distance of one node at `p` and the innermost [`SdfNode::Id`] whose
/// subtree makes the surface there (`None` outside every Id): what a pick
/// at a surface point names. As [`distance_slot`], except that a difference
/// names the cutting operand where its surface wins (clicking a hole picks
/// the hole).
pub fn distance_id(n: &SdfNode, p: Vec3d) -> (f64, Option<u32>) {
    id_in(n, p, None)
}

fn id_in(n: &SdfNode, p: Vec3d, inherit: Option<u32>) -> (f64, Option<u32>) {
    match n {
        SdfNode::Id { id, of } => id_in(of, p, Some(*id)),
        SdfNode::Combine { op, blend, of } => {
            let (mut d, mut id) = id_in(&of[0], p, inherit);
            for c in &of[1..] {
                let (e, i) = id_in(c, p, inherit);
                match op {
                    SdfOp::Union => {
                        if e < d {
                            id = i;
                        }
                        d = smin(d, e, *blend);
                    }
                    SdfOp::Intersection => {
                        if e > d {
                            id = i;
                        }
                        d = -smin(-d, -e, *blend);
                    }
                    SdfOp::Difference => {
                        if -e > d {
                            id = i;
                        }
                        d = -smin(-d, e, *blend);
                    }
                }
            }
            (d, id)
        }
        SdfNode::Shell { thickness, of } => {
            let (d, i) = id_in(of, p, inherit);
            (d.abs() - thickness, i)
        }
        SdfNode::Round { radius, of } => {
            let (d, i) = id_in(of, p, inherit);
            (d - radius, i)
        }
        SdfNode::Transform { at, rotate, scale, of } => {
            let (d, i) = id_in(of, transform_into(*at, *rotate, *scale, p), inherit);
            (d * scale, i)
        }
        SdfNode::Instance { places, of } => places.iter().fold((f64::INFINITY, inherit), |acc, pl| {
            let (d, i) = id_in(of, v3(pl.into([p.x, p.y, p.z])), inherit);
            if d * pl.scale < acc.0 {
                (d * pl.scale, i)
            } else {
                acc
            }
        }),
        SdfNode::Deform { deform, lipschitz, of } => {
            let (d, i) = id_in(of, deform.warp(p), inherit);
            (d / lipschitz, i)
        }
        SdfNode::Sculpt { strokes, of } => {
            let (d, i) = id_in(of, p, inherit);
            (strokes.sculpt([p.x, p.y, p.z], d, smin), i)
        }
        SdfNode::Clay { island, of } => {
            let (base, tag) = id_in(of, p, inherit);
            (island.sample([p.x, p.y, p.z], &|_| base), tag)
        }
        SdfNode::Texture { tex, of } => (tex.eval(p, |q| distance(of, q)), id_in(of, p, inherit).1),
        SdfNode::Material { of, .. } | SdfNode::Bone { of, .. } => id_in(of, p, inherit),
        leaf => (distance(leaf, p), inherit),
    }
}

fn slot_in(n: &SdfNode, p: Vec3d, inherit: u8) -> (f64, u8) {
    match n {
        SdfNode::Material { slot, within, of } => {
            let here = match within {
                Some(w) if distance(w, p) > 0.0 => inherit,
                _ => *slot,
            };
            slot_in(of, p, here)
        }
        SdfNode::Combine { op, blend, of } => {
            let (mut d, mut slot) = slot_in(&of[0], p, inherit);
            for c in &of[1..] {
                let (e, s) = slot_in(c, p, inherit);
                match op {
                    SdfOp::Union => {
                        if e < d {
                            slot = s;
                        }
                        d = smin(d, e, *blend);
                    }
                    SdfOp::Intersection => {
                        if e > d {
                            slot = s;
                        }
                        d = -smin(-d, -e, *blend);
                    }
                    SdfOp::Difference => d = -smin(-d, e, *blend),
                }
            }
            (d, slot)
        }
        SdfNode::Shell { thickness, of } => {
            let (d, s) = slot_in(of, p, inherit);
            (d.abs() - thickness, s)
        }
        SdfNode::Round { radius, of } => {
            let (d, s) = slot_in(of, p, inherit);
            (d - radius, s)
        }
        SdfNode::Transform { at, rotate, scale, of } => {
            let (d, s) = slot_in(of, transform_into(*at, *rotate, *scale, p), inherit);
            (d * scale, s)
        }
        SdfNode::Instance { places, of } => places.iter().fold((f64::INFINITY, inherit), |acc, pl| {
            let (d, s) = slot_in(of, v3(pl.into([p.x, p.y, p.z])), inherit);
            if d * pl.scale < acc.0 {
                (d * pl.scale, s)
            } else {
                acc
            }
        }),
        SdfNode::Deform { deform, lipschitz, of } => {
            let (d, s) = slot_in(of, deform.warp(p), inherit);
            (d / lipschitz, s)
        }
        SdfNode::Sculpt { strokes, of } => {
            let (d, s) = slot_in(of, p, inherit);
            (strokes.sculpt([p.x, p.y, p.z], d, smin), s)
        }
        SdfNode::Clay { island, of } => {
            let (base, tag) = slot_in(of, p, inherit);
            (island.sample([p.x, p.y, p.z], &|_| base), tag)
        }
        SdfNode::Texture { tex, of } => (tex.eval(p, |q| distance(of, q)), slot_in(of, p, inherit).1),
        SdfNode::Bone { of, .. } | SdfNode::Id { of, .. } => slot_in(of, p, inherit),
        SdfNode::Links(l) => {
            let (d, s) = l.distance_slot(p);
            (d, if s == 0 { inherit } else { s })
        }
        SdfNode::Tubes(t) => {
            let (d, s) = t.distance_slot(p);
            (d, if s == 0 { inherit } else { s })
        }
        leaf => (distance(leaf, p), inherit),
    }
}

/// A point of the outer frame into a [`SdfNode::Transform`] (rotation in degrees).
pub fn transform_into(at: P3, rotate: P3, scale: f64, p: Vec3d) -> Vec3d {
    let r = rot(rotate);
    let d = p - Vec3d::new(at[0], at[1], at[2]);
    // The inverse rotation is the transpose.
    Vec3d::new(r[0][0] * d.x + r[1][0] * d.y + r[2][0] * d.z, r[0][1] * d.x + r[1][1] * d.y + r[2][1] * d.z, r[0][2] * d.x + r[1][2] * d.y + r[2][2] * d.z) * (1.0 / scale)
}

/// A point of a [`SdfNode::Transform`]'s frame into its parent's: [`transform_into`] undone.
pub fn transform_out_of(at: P3, rotate: P3, scale: f64, q: P3) -> P3 {
    let r = rot(rotate);
    std::array::from_fn(|i| (r[i][0] * q[0] + r[i][1] * q[1] + r[i][2] * q[2]) * scale + at[i])
}

pub(crate) fn smin(a: f64, b: f64, k: f64) -> f64 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    // Outside the blend the nearer operand exactly (`b + (a - b)` rounds):
    // a far operand, or one culled away, leaves the value bit for bit.
    if h >= 1.0 {
        return a;
    }
    if h <= 0.0 {
        return b;
    }
    b + (a - b) * h - k * h * (1.0 - h)
}

fn rot(deg: P3) -> [[f64; 3]; 3] {
    let (sx, cx) = deg[0].to_radians().sin_cos();
    let (sy, cy) = deg[1].to_radians().sin_cos();
    let (sz, cz) = deg[2].to_radians().sin_cos();
    let rx = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
    let ry = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
    let rz = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
    let m = |a: [[f64; 3]; 3], b: [[f64; 3]; 3]| -> [[f64; 3]; 3] { std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum())) };
    m(rz, m(ry, rx))
}

/// The distance of one node at `p`.
pub fn distance(n: &SdfNode, p: Vec3d) -> f64 {
    match n {
        SdfNode::Sphere { radius } => p.length() - radius,
        SdfNode::Box { size, radius } => {
            let q = [p.x.abs() - size[0] * 0.5 + radius, p.y.abs() - size[1] * 0.5 + radius, p.z.abs() - size[2] * 0.5 + radius];
            Vec3d::new(q[0].max(0.0), q[1].max(0.0), q[2].max(0.0)).length() + q[0].max(q[1].max(q[2])).min(0.0) - radius
        }
        SdfNode::Cylinder { radius, top_radius, height } => {
            let hh = height * 0.5;
            let qx = (p.x * p.x + p.z * p.z).sqrt();
            if radius == top_radius {
                let (dx, dy) = (qx - radius, p.y.abs() - hh);
                return (dx.max(0.0) * dx.max(0.0) + dy.max(0.0) * dy.max(0.0)).sqrt() + dx.max(dy).min(0.0);
            }
            let (r1, r2, qy) = (*radius, *top_radius, p.y);
            let (k2x, k2y) = (r2 - r1, 2.0 * hh);
            let cax = qx - qx.min(if qy < 0.0 { r1 } else { r2 });
            let cay = qy.abs() - hh;
            let t = (((r2 - qx) * k2x + (hh - qy) * k2y) / (k2x * k2x + k2y * k2y)).clamp(0.0, 1.0);
            let (cbx, cby) = (qx - r2 + k2x * t, qy - hh + k2y * t);
            let s = if cbx < 0.0 && cay < 0.0 { -1.0 } else { 1.0 };
            s * (cax * cax + cay * cay).min(cbx * cbx + cby * cby).sqrt()
        }
        SdfNode::Torus { radius, tube } => {
            let q = (p.x * p.x + p.z * p.z).sqrt() - radius;
            (q * q + p.y * p.y).sqrt() - tube
        }
        SdfNode::Capsule { a, b, radius } => {
            crate::strokes::capsule([p.x, p.y, p.z], *a, *b) - radius
        }
        SdfNode::Ellipsoid { radii: r } => {
            let k0 = Vec3d::new(p.x / r[0], p.y / r[1], p.z / r[2]).length();
            let k1 = Vec3d::new(p.x / (r[0] * r[0]), p.y / (r[1] * r[1]), p.z / (r[2] * r[2])).length();
            k0 * (k0 - 1.0) / k1.max(1e-30)
        }
        SdfNode::Gyroid { period, wall } => {
            let k = std::f64::consts::TAU / period;
            let g = (p.x * k).sin() * (p.y * k).cos() + (p.y * k).sin() * (p.z * k).cos() + (p.z * k).sin() * (p.x * k).cos();
            g.abs() / k - wall * 0.5
        }
        SdfNode::Combine { op, blend, of } => {
            let mut d = distance(&of[0], p);
            for c in &of[1..] {
                let e = distance(c, p);
                d = match op {
                    SdfOp::Union => smin(d, e, *blend),
                    SdfOp::Intersection => -smin(-d, -e, *blend),
                    SdfOp::Difference => -smin(-d, e, *blend),
                };
            }
            d
        }
        SdfNode::Shell { thickness, of } => distance(of, p).abs() - thickness,
        SdfNode::Round { radius, of } => distance(of, p) - radius,
        SdfNode::Transform { at, rotate, scale, of } => distance(of, transform_into(*at, *rotate, *scale, p)) * scale,
        SdfNode::Kernel(k) => k.field.distance(p),
        SdfNode::Mesh(m) => m.signed64(p),
        SdfNode::Links(l) => l.distance(p),
        SdfNode::Tubes(t) => t.distance(p),
        SdfNode::Sketch(s) => s.distance(p),
        SdfNode::Material { of, .. } | SdfNode::Bone { of, .. } | SdfNode::Id { of, .. } => distance(of, p),
        SdfNode::Instance { places, of } => places.iter().map(|pl| distance(of, v3(pl.into([p.x, p.y, p.z]))) * pl.scale).fold(f64::INFINITY, f64::min),
        SdfNode::Deform { deform, lipschitz, of } => distance(of, deform.warp(p)) / lipschitz,
        SdfNode::Sculpt { strokes, of } => strokes.sculpt([p.x, p.y, p.z], distance(of, p), smin),
        SdfNode::Clay { island, of } => island.sample([p.x, p.y, p.z], &|q| distance(of, v3(q))),
        SdfNode::Texture { tex, of } => tex.eval(p, |q| distance(of, q)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bounds::node_bounds;
    use crate::strokes::{StrokeOp, Strokes, Swatch};

    fn sculpt_box() -> SdfShape {
        SdfShape { root: SdfNode::Box { size: [20.; 3], radius: 0. }, min: [-10.; 3], max: [10.; 3], materials: vec![] }
    }

    #[test]
    fn sculpted_keeps_legacy_analytic_tubes_for_uncolored_raise_lower_crease() {
        let mut log = Strokes::new();
        for op in [StrokeOp::Raise, StrokeOp::Lower, StrokeOp::Crease] {
            log.push(op, 1., 1., &[[0., 0., 10.]]);
        }
        let shape = sculpt_box().sculpted(Arc::new(log));
        assert!(matches!(shape.sculpt_root(), SdfNode::Sculpt { strokes, .. } if strokes.len() == 3));
    }

    #[test]
    fn sculpted_materializes_clay_for_colored_raise_lower_crease() {
        let top = [0., 0., 10.];
        for op in [StrokeOp::Raise, StrokeOp::Lower, StrokeOp::Crease] {
            let mut log = Strokes::new();
            let slot = log.slot_for(Swatch { rgb: [1., 0., 0.], filament: None });
            log.push_colored(op, 0.8, 0.5, Some(slot), &[top]);
            let shape = sculpt_box().sculpted(Arc::new(log));
            let SdfNode::Clay { island, .. } = shape.sculpt_root() else { panic!("{op:?} needs ordered clay") };
            assert!(!island.bricks.is_empty() && !island.colors.is_empty(), "{op:?} must leave geometry and colour");
            let rgba = island.sample_color(top);
            assert!(rgba[..3] == [255, 0, 0] && rgba[3] > 200, "{op:?} coverage at contact: {rgba:?}");
        }
    }

    #[test]
    fn sculpted_retains_spray_only_clay_island_without_sdf_bricks() {
        let base = sculpt_box();
        let spray = |log: &mut Strokes, point: P3| {
            let slot = log.slot_for(Swatch { rgb: [0., 0., 1.], filament: None });
            log.begin_anchored(StrokeOp::Spraypaint { slot }, 1., 1., Some((point.map(|v| v as f32), [0., 0., 1.])), 0);
            log.extend(&[point]);
        };
        let top = [0., 0., 10.];
        let mut log = Strokes::new();
        spray(&mut log, top);
        let sprayed = base.clone().sculpted(Arc::new(log));
        let SdfNode::Clay { island, .. } = sprayed.sculpt_root() else { panic!("the colour island must survive") };
        assert!(island.bricks.is_empty() && !island.colors.is_empty());
        assert!(island.sample_color(top)[3] > 180);
        assert_eq!(island.sample_color([0., 0., -10.])[3], 0);
        assert_eq!(sprayed.key(), base.key());
        for point in lattice(&(base.min, base.max), 5) {
            assert_eq!(distance(&sprayed.root, point).to_bits(), distance(&base.root, point).to_bits());
        }

        let mut log = Strokes::new();
        log.push(StrokeOp::Raise, 0.8, 1., &[top]);
        let legacy = base.sculpted(Arc::new(log.clone()));
        spray(&mut log, [2., 0., 10.]);
        let migrated = legacy.clone().sculpted(Arc::new(log.clone()));
        assert!(matches!(migrated.sculpt_root(), SdfNode::Clay { island, of } if !island.bricks.is_empty() && matches!(**of, SdfNode::Box { .. })));
        assert_ne!(migrated.key(), legacy.key());
        assert_eq!(legacy.sculpt_preview(Arc::new(log.clone()), 1).key(), migrated.key());

        let second = [-2., 0., 10.];
        spray(&mut log, second);
        let log = Arc::new(log);
        let preview = migrated.clone().sculpt_preview(log.clone(), 2);
        let replay = migrated.clone().sculpted(log);
        assert_eq!(replay.key(), migrated.key());
        assert_eq!(preview.key(), replay.key());
        let (SdfNode::Clay { island: live, .. }, SdfNode::Clay { island: cold, .. }) = (preview.sculpt_root(), replay.sculpt_root()) else { panic!("both keep clay") };
        assert!(cold.sample_color(second)[3] > 180);
        assert_eq!(live.colors.signature(), cold.colors.signature());
    }

    fn ball(r: f64, at: P3) -> SdfNode {
        SdfNode::Transform { at, rotate: [0.0; 3], scale: 1.0, of: Box::new(SdfNode::Sphere { radius: r }) }
    }

    /// A capsule with no length is the sphere at its point, anywhere, in `distance` and `distance_many`.
    #[test]
    fn a_capsule_with_no_length_is_a_sphere() {
        let at = [1.0, 2.0, 3.0];
        let (capsule, sphere) = (SdfNode::Capsule { a: at, b: at, radius: 1.5 }, ball(1.5, at));
        let ps = lattice(&([-4.0; 3], [6.0; 3]), 5);
        let mut many = vec![0.0; ps.len()];
        distance_many(&capsule, &ps, &mut many);
        for (p, m) in ps.iter().zip(&many) {
            let want = distance(&sphere, *p);
            assert_eq!((distance(&capsule, *p), *m), (want, want), "at {p:?}");
        }
    }

    /// Points on a lattice through `b`, grown a little.
    fn lattice(b: &crate::bounds::Bounds, n: usize) -> Vec<Vec3d> {
        let mut out = Vec::new();
        let g = |i: usize, k: usize| b.0[k] - 1.0 + (b.1[k] - b.0[k] + 2.0) * i as f64 / (n - 1) as f64;
        for x in 0..n {
            for y in 0..n {
                for z in 0..n {
                    out.push(Vec3d::new(g(x, 0), g(y, 1), g(z, 2)));
                }
            }
        }
        out
    }

    fn nodes() -> Vec<SdfNode> {
        let bar = SdfNode::Box { size: [4.0, 20.0, 8.0], radius: 0.5 };
        vec![
            SdfNode::Instance { places: vec![SdfPlace { at: [10.0, 0.0, 0.0], rotate: quat_from_degrees([0.0, 45.0, 0.0]), scale: 2.0 }, SdfPlace::IDENTITY], of: Box::new(bar.clone()) },
            SdfNode::deform(SdfDeform::Twist { rate: 0.1 }, bar.clone()),
            SdfNode::deform(SdfDeform::Bend { rate: 0.05 }, SdfNode::Box { size: [30.0, 4.0, 4.0], radius: 0.0 }),
            SdfNode::deform(SdfDeform::Taper { rate: -0.03 }, bar.clone()),
            SdfNode::deform(SdfDeform::Mirror { axis: 0 }, ball(3.0, [4.0, 1.0, 0.0])),
            SdfNode::deform(SdfDeform::Stretch { scale: [1.0, 0.5, 2.0] }, bar.clone()),
            SdfNode::Material { slot: 2, within: None, of: Box::new(SdfNode::Bone { id: 7, rest: SdfPlace::IDENTITY, of: Box::new(SdfNode::Id { id: part_id("arm"), of: Box::new(bar) }) }) },
        ]
    }

    // An exhaustive match makes adding a node a compile error until its fixture is considered.
    fn variant(n: &SdfNode) -> usize {
        match n {
            SdfNode::Sphere { .. } => 0, SdfNode::Box { .. } => 1,
            SdfNode::Cylinder { .. } => 2, SdfNode::Torus { .. } => 3,
            SdfNode::Capsule { .. } => 4, SdfNode::Ellipsoid { .. } => 5,
            SdfNode::Gyroid { .. } => 6, SdfNode::Combine { .. } => 7,
            SdfNode::Shell { .. } => 8, SdfNode::Round { .. } => 9,
            SdfNode::Transform { .. } => 10, SdfNode::Kernel(_) => 11,
            SdfNode::Mesh(_) => 12, SdfNode::Links(_) => 13,
            SdfNode::Material { .. } => 14, SdfNode::Instance { .. } => 15,
            SdfNode::Bone { .. } => 16, SdfNode::Deform { .. } => 17,
            SdfNode::Id { .. } => 18, SdfNode::Sculpt { .. } => 19,
            SdfNode::Texture { .. } => 20, SdfNode::Tubes(_) => 21,
            SdfNode::Sketch(_) => 22, SdfNode::Clay { .. } => 23,
        }
    }

    fn compiled_fixtures() -> Vec<SdfNode> {
        use crate::{links::{LinkLoop, Links}, mesh_field::{MeshData, MeshField}, strokes::{StrokeOp, Strokes}, texture::{SdfTexture, TexProject}};
        let sphere = SdfNode::Sphere { radius: 2.0 };
        let child = || Box::new(ball(2.0, [0.2, -0.3, 0.4]));
        // A real leaf kernel, with independently exercised scalar and batch dispatch.
        let kernel = SdfKernel { key: 1, field: Arc::new(Compiled::Leaf(sphere.clone())), splash: None, bounds: None, solid: None };
        let mut strokes = Strokes::new();
        strokes.push(StrokeOp::Raise, 0.8, 0.6, &[[1.5, -1.0, 0.0], [1.5, 1.0, 0.0]]);
        strokes.push(StrokeOp::Lower, 0.5, 0.7, &[[0.0, 1.8, -1.0], [0.0, 1.8, 1.0]]);
        let mut out = vec![
            sphere, SdfNode::Box { size: [3.0, 4.0, 2.0], radius: 0.2 },
            SdfNode::Cylinder { radius: 1.0, top_radius: 0.7, height: 3.0 },
            SdfNode::Cylinder { radius: 1.0, top_radius: 1.0, height: 3.0 },
            SdfNode::Torus { radius: 2.0, tube: 0.6 },
            SdfNode::Capsule { a: [-1.0, 0.0, 0.0], b: [1.0, 2.0, 0.0], radius: 0.7 },
            SdfNode::Ellipsoid { radii: [1.5, 2.0, 0.7] },
            SdfNode::Gyroid { period: 3.0, wall: 0.3 },
            SdfNode::Combine { op: SdfOp::Union, blend: 0.4, of: vec![*child(), ball(1.5, [1.0, 0.0, 0.0])] },
            SdfNode::Shell { thickness: 0.3, of: child() },
            SdfNode::Round { radius: 0.3, of: child() },
            *child(), SdfNode::Kernel(kernel.clone()),
            SdfNode::Mesh(Arc::new(MeshField::new(MeshData {
                positions: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]],
                triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
            }))),
            SdfNode::Links(Arc::new(Links::new(vec![LinkLoop { pts: vec![[-1.0, 0.0, -1.0], [1.0, 0.0, -1.0], [1.0, 0.0, 1.0], [-1.0, 0.0, 1.0]], slot: 1 }], 0.3, None))),
            SdfNode::Material { slot: 2, within: Some(Box::new(SdfNode::Sphere { radius: 1.0 })), of: child() },
            SdfNode::Instance { places: vec![SdfPlace::IDENTITY, SdfPlace { at: [1.0, 0.0, 0.0], rotate: quat_from_degrees([10.0, 30.0, -5.0]), scale: 0.7 }], of: child() },
            SdfNode::Bone { id: 2, rest: SdfPlace { at: [2.0; 3], ..SdfPlace::IDENTITY }, of: child() },
            SdfNode::deform(SdfDeform::Twist { rate: 0.2 }, *child()),
            SdfNode::deform(SdfDeform::Stretch { scale: [1.0, 0.5, 2.0] }, *child()),
            SdfNode::Id { id: 3, of: child() },
            SdfNode::Sculpt { strokes: Arc::new(strokes), of: child() },
            SdfNode::Clay { island: Arc::new(crate::clay::ClayIsland::new(0.2)), of: child() },
            SdfNode::Tubes(Arc::new(crate::tubes::Tubes::new(vec![crate::tubes::TubeCurve { pts: vec![[-1.5, 0.0, 0.0, 0.5], [0.0, 1.0, 0.5, 0.7], [1.5, 0.5, -0.5, 0.3]], slot: 1 }], 0.0))),
            SdfNode::Sketch(Arc::new(crate::sketches::SketchSolid::new(&[vec![vec![[0.5, -1.0], [2.0, -1.0], [1.5, 1.5]]]], crate::sketches::Form::Revolve { angle: 270.0 }).unwrap())),
        ];
        for project in [TexProject::Axis(0), TexProject::Triplanar] {
            out.push(SdfNode::Texture { tex: Arc::new(SdfTexture::new(kernel.clone(), project, 0.8, 0.2, 0.01, Some((-0.5, 0.5)), Some((-0.3, 0.7)), 1.0, 0.2)), of: child() });
        }
        let mut covered = [false; 24];
        for n in &out { covered[variant(n)] = true; }
        assert!(covered.into_iter().all(|v| v), "every node needs an independent fixture");
        out
    }

    fn assert_compiled_bits(root: SdfNode, points: &[Vec3d]) {
        let field = Compiled::new(&root);
        let old = Compiled::Leaf(root.clone());
        let mut batch = vec![0.0; points.len()];
        let mut reference = vec![0.0; points.len()];
        field.distance_many(points, &mut batch);
        distance_many(&root, points, &mut reference);
        for ((&p, a), b) in points.iter().zip(batch).zip(reference) {
            assert_eq!(a.to_bits(), b.to_bits(), "variant {} batch at {p:?}", variant(&root));
            assert_eq!(field.distance(p).to_bits(), distance(&root, p).to_bits(), "variant {} scalar at {p:?}", variant(&root));
            let (a, b) = (field.normal(p), old.normal(p));
            assert_eq!([a.x.to_bits(), a.y.to_bits(), a.z.to_bits()], [b.x.to_bits(), b.y.to_bits(), b.z.to_bits()], "variant {} normal at {p:?}", variant(&root));
        }
    }

    #[test]
    fn compiled_transforms_preserve_every_distance_bit() {
        // Test each node alone so a combine cannot hide a changed operand's distance.
        let small = lattice(&([-2.5; 3], [2.5; 3]), 5);
        for root in compiled_fixtures() {
            assert_compiled_bits(root.clone(), &small);
            for scale in [0.7, -1.5] {
                assert_compiled_bits(SdfNode::Transform { at: [0.2, -0.4, 0.1], rotate: [31.0, -57.0, 109.0], scale, of: Box::new(root.clone()) }, &small);
            }
        }
        let wrap = |of, rotate, scale| SdfNode::Transform { at: [1.25, -3.7, 0.125], rotate, scale, of: Box::new(of) };
        let points = lattice(&([-17.0; 3], [19.0; 3]), 9);
        for op in [SdfOp::Union, SdfOp::Difference, SdfOp::Intersection] {
            for blend in [0.0, 1.3] {
                for scale in [0.125, 1.0, 2.7, -1.5] {
                    let mut children = nodes();
                    children.push(SdfNode::Cylinder { radius: 3.0, top_radius: 1.25, height: 7.0 });
                    children.push(SdfNode::Shell { thickness: 0.3, of: Box::new(SdfNode::Round { radius: 0.15, of: Box::new(SdfNode::Torus { radius: 4.0, tube: 0.8 }) }) });
                    let root = wrap(SdfNode::Combine {
                        op, blend,
                        of: children.into_iter().enumerate().map(|(i, n)| wrap(wrap(n, [30.0, -50.0, 110.0], 0.7), [i as f64 * 17.3, -90.0, 0.01], scale)).collect(),
                    }, [-21.25, 68.75, 180.0], 1.125);
                    let shape = SdfShape { root, min: [-20.0; 3], max: [20.0; 3], materials: Vec::new() };
                    let field = shape.field();
                    let old = Compiled::Leaf(shape.root.clone());
                    let mut batch = vec![0.0; points.len()];
                    let mut reference = vec![0.0; points.len()];
                    field.distance_many(&points, &mut batch);
                    distance_many(&shape.root, &points, &mut reference);
                    assert_eq!(batch.iter().map(|d| d.to_bits()).collect::<Vec<_>>(), reference.iter().map(|d| d.to_bits()).collect::<Vec<_>>(), "batch distance bits");
                    for &p in &points {
                        assert_eq!(field.distance(p).to_bits(), distance(&shape.root, p).to_bits(), "{op:?}, blend {blend}, scale {scale}, point {p:?}");
                        let a = field.normal(p);
                        let b = old.normal(p);
                        assert_eq!([a.x.to_bits(), a.y.to_bits(), a.z.to_bits()], [b.x.to_bits(), b.y.to_bits(), b.z.to_bits()], "normal at {p:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn quaternion_turns_like_a_transform() {
        let deg = [30.0, -50.0, 110.0];
        let bar = SdfNode::Box { size: [4.0, 20.0, 8.0], radius: 0.0 };
        let t = SdfNode::Transform { at: [1.0, 2.0, 3.0], rotate: deg, scale: 1.5, of: Box::new(bar.clone()) };
        let i = SdfNode::Instance { places: vec![SdfPlace { at: [1.0, 2.0, 3.0], rotate: quat_from_degrees(deg), scale: 1.5 }], of: Box::new(bar) };
        for p in lattice(&node_bounds(&t).unwrap(), 7) {
            assert!((distance(&t, p) - distance(&i, p)).abs() < 1e-9);
        }
    }

    #[test]
    fn new_nodes_are_bounded_and_lipschitz() {
        for n in nodes() {
            let b = node_bounds(&n).unwrap();
            let ps = lattice(&b, 15);
            let mut many = vec![0.0; ps.len()];
            distance_many(&n, &ps, &mut many);
            for (k, p) in ps.iter().enumerate() {
                let d = distance(&n, *p);
                assert!((d - many[k]).abs() < 1e-9);
                if d <= 0.0 {
                    assert!((0..3).all(|i| [p.x, p.y, p.z][i] >= b.0[i] - 1e-9 && [p.x, p.y, p.z][i] <= b.1[i] + 1e-9), "{n:?} solid at {p:?} outside {b:?}");
                }
                // Never more than the true distance's change between neighbours.
                if k + 1 < ps.len() {
                    let q = ps[k + 1];
                    assert!((d - distance(&n, q)).abs() <= (*p - q).length() * (1.0 + 1e-6), "{n:?} at {p:?}");
                }
            }
        }
    }

    /// A turn of `deg` about z, then the per-axis `scale`, then a move: row-major `out = m * p`.
    fn turned_stretch(deg: f64, scale: P3, at: P3) -> [[f64; 4]; 3] {
        let (s, c) = deg.to_radians().sin_cos();
        let r = [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]];
        std::array::from_fn(|i| [r[i][0] * scale[0], r[i][1] * scale[1], r[i][2] * scale[2], at[i]])
    }

    /// The outer frame's point `q` into the frame the split leaves: the inverse of the similar
    /// rest of the map (a turn times one scale, then a move), and that scale.
    fn into_rest(rest: &[[f64; 4]; 3], q: Vec3d) -> (Vec3d, f64) {
        let k = (0..3).map(|r| rest[r][0] * rest[r][0]).sum::<f64>().sqrt();
        let d = [q.x - rest[0][3], q.y - rest[1][3], q.z - rest[2][3]];
        let p: P3 = std::array::from_fn(|c| (0..3).map(|r| rest[r][c] * d[r]).sum::<f64>() / (k * k));
        (Vec3d::new(p[0], p[1], p[2]), k)
    }

    /// A part scaled by axis (1 x 0.5 x 2, then turned 30° and moved) splits into its shape with
    /// a stretch at the root and a turn, a move and the smallest scale. Its value in the outer
    /// frame is a lower bound on the distance to the stretched surface (a ball becomes an
    /// ellipsoid: its surface sampled densely is never nearer), zero on that surface, negative
    /// inside, and its box holds the ellipsoid.
    #[test]
    fn a_stretched_ball_reads_a_lower_bound_on_the_distance_to_its_ellipsoid() {
        let shape = SdfShape { root: SdfNode::Sphere { radius: 2.0 }, min: [-2.0; 3], max: [2.0; 3], materials: Default::default() };
        let (scale, at) = ([1.0, 0.5, 2.0], [5.0, -3.0, 1.0]);
        let m = turned_stretch(30.0, scale, at);
        let (split, rest) = stretched(&shape, &m).expect("columns at right angles");
        let split = split.expect("a stretch");
        let SdfNode::Deform { deform: SdfDeform::Stretch { scale: s }, .. } = &split.root else { panic!("{:?}", split.root) };
        assert_eq!(*s, [2.0, 1.0, 4.0]);
        let value = |q: Vec3d| {
            let (p, k) = into_rest(&rest, q);
            distance(&split.root, p) * k
        };
        // the ellipsoid in the outer frame: semi-axes 2, 1, 4 along the turned axes
        let semi = [2.0 * scale[0], 2.0 * scale[1], 2.0 * scale[2]];
        let on = |u: f64, v: f64| {
            let e = [semi[0] * v.sin() * u.cos(), semi[1] * v.sin() * u.sin(), semi[2] * v.cos()];
            let (s, c) = 30f64.to_radians().sin_cos();
            Vec3d::new(c * e[0] - s * e[1] + at[0], s * e[0] + c * e[1] + at[1], e[2] + at[2])
        };
        let n = 160;
        let surface: Vec<Vec3d> = (0..n).flat_map(|i| (0..=n).map(move |j| (i, j))).map(|(i, j)| on(i as f64 * std::f64::consts::TAU / n as f64, j as f64 * std::f64::consts::PI / n as f64)).collect();
        for p in surface.iter().step_by(97) {
            assert!(value(*p).abs() < 1e-9, "on the surface at {p:?}: {}", value(*p));
        }
        let c = Vec3d::new(at[0], at[1], at[2]);
        assert!(value(c) < -0.9, "inside: {}", value(c));
        for q in lattice(&([-1.0, -9.0, -8.0], [11.0, 3.0, 10.0]), 9) {
            let v = value(q);
            let near = surface.iter().map(|p| (*p - q).length()).fold(f64::MAX, f64::min);
            if v > 0.0 {
                assert!(v <= near + 1e-9, "at {q:?}: {v} past the surface {near} away");
            }
        }
        // its box, through the rest of the map, holds the ellipsoid
        let (lo, hi) = (split.min, split.max);
        for p in &surface {
            let (q, _) = into_rest(&rest, *p);
            assert!((0..3).all(|k| [q.x, q.y, q.z][k] >= lo[k] - 1e-9 && [q.x, q.y, q.z][k] <= hi[k] + 1e-9), "{q:?} outside {lo:?}..{hi:?}");
        }
    }

    /// A map that turns, moves and scales evenly keeps a distance: the shape stays as it is. One
    /// that shears has no split. A shape split once and then stretched again takes the two
    /// stretches as one, the same field as the one split of the two maps together.
    #[test]
    fn a_stretch_splits_once_uniform_keeps_the_shape_and_a_shear_has_none() {
        let shape = SdfShape { root: SdfNode::Box { size: [4.0, 6.0, 2.0], radius: 0.0 }, min: [-2.0, -3.0, -1.0], max: [2.0, 3.0, 1.0], materials: Default::default() };
        let even = turned_stretch(40.0, [1.5; 3], [1.0, 2.0, 3.0]);
        let (none, rest) = stretched(&shape, &even).unwrap();
        assert!(none.is_none());
        assert_eq!(rest, even);
        let mut shear = even;
        shear[0][1] += 0.3;
        assert!(stretched(&shape, &shear).is_none());
        // twice: 1 x 0.5 x 2, then 3 x 1 x 1 along the same axes
        let first = turned_stretch(30.0, [1.0, 0.5, 2.0], [0.0; 3]);
        let (once, rest) = stretched(&shape, &first).unwrap();
        let once = once.unwrap();
        let again: [[f64; 4]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| if c < 3 { rest[r][c] * [3.0, 1.0, 1.0][c] } else { rest[r][3] }));
        let (twice, rest2) = stretched(&once, &again).unwrap();
        let twice = twice.unwrap();
        let SdfNode::Deform { deform: SdfDeform::Stretch { scale }, of, .. } = &twice.root else { panic!("{:?}", twice.root) };
        assert!(matches!(**of, SdfNode::Box { .. }), "one stretch over the box: {:?}", twice.root);
        let both = turned_stretch(30.0, [3.0, 0.5, 2.0], [0.0; 3]);
        let (one, rest1) = stretched(&shape, &both).unwrap();
        let one = one.unwrap();
        let SdfNode::Deform { deform: SdfDeform::Stretch { scale: s1 }, .. } = &one.root else { panic!() };
        for k in 0..3 {
            assert!((scale[k] - s1[k]).abs() < 1e-12, "{scale:?} {s1:?}");
            assert!((twice.min[k] - one.min[k]).abs() < 1e-9 && (twice.max[k] - one.max[k]).abs() < 1e-9);
        }
        for q in lattice(&([-6.0; 3], [6.0; 3]), 7) {
            let (p2, k2) = into_rest(&rest2, q);
            let (p1, k1) = into_rest(&rest1, q);
            assert!((distance(&twice.root, p2) * k2 - distance(&one.root, p1) * k1).abs() < 1e-9, "at {q:?}");
        }
    }

    #[test]
    fn mirror_folds_the_positive_half() {
        let n = SdfNode::deform(SdfDeform::Mirror { axis: 0 }, ball(3.0, [4.0, 0.0, 0.0]));
        assert!(distance(&n, Vec3d::new(-4.0, 0.0, 0.0)) < -2.9);
        assert!(distance(&n, Vec3d::new(4.0, 0.0, 0.0)) < -2.9);
    }

    #[test]
    fn slots_follow_the_rules() {
        let a = SdfNode::Material { slot: 1, within: None, of: Box::new(ball(5.0, [0.0; 3])) };
        let b = SdfNode::Material { slot: 2, within: None, of: Box::new(ball(5.0, [8.0, 0.0, 0.0])) };
        let at = |x: f64| Vec3d::new(x, 0.0, 0.0);
        let u = SdfNode::Combine { op: SdfOp::Union, blend: 2.0, of: vec![a.clone(), b.clone()] };
        assert_eq!(distance_slot(&u, at(-1.0)).1, 1);
        assert_eq!(distance_slot(&u, at(9.0)).1, 2);
        assert_eq!(distance_slot(&u, at(4.0)).1, 1, "a tie keeps the earlier");
        let d = SdfNode::Combine { op: SdfOp::Difference, blend: 0.0, of: vec![a.clone(), b.clone()] };
        assert_eq!(distance_slot(&d, at(3.5)).1, 1, "a cut takes the base's");
        let i = SdfNode::Combine { op: SdfOp::Intersection, blend: 0.0, of: vec![a.clone(), b.clone()] };
        assert_eq!(distance_slot(&i, at(1.0)).1, 2);
        // The innermost wins; outside every Material, 0.
        let outer = SdfNode::Material { slot: 3, within: None, of: Box::new(SdfNode::Combine { op: SdfOp::Union, blend: 0.0, of: vec![a, ball(2.0, [-20.0, 0.0, 0.0])] }) };
        assert_eq!(distance_slot(&outer, at(0.0)).1, 1);
        assert_eq!(distance_slot(&outer, at(-20.0)).1, 3);
        assert_eq!(distance_slot(&ball(1.0, [0.0; 3]), at(0.0)).1, 0);
        // The distance is the plain one.
        assert_eq!(distance_slot(&u, at(2.0)).0, distance(&u, at(2.0)));
    }

    #[test]
    fn ids_name_the_surface_there() {
        let body = SdfNode::Id { id: 1, of: Box::new(ball(5.0, [0.0; 3])) };
        let hole = SdfNode::Id { id: 2, of: Box::new(ball(2.0, [5.0, 0.0, 0.0])) };
        let n = SdfNode::Combine { op: SdfOp::Difference, blend: 0.0, of: vec![body, hole] };
        assert_eq!(distance_id(&n, Vec3d::new(-5.0, 0.0, 0.0)).1, Some(1));
        assert_eq!(distance_id(&n, Vec3d::new(3.0, 0.0, 0.0)).1, Some(2), "the hole's own surface");
        assert_eq!(distance_id(&ball(1.0, [0.0; 3]), Vec3d::new(1.0, 0.0, 0.0)).1, None);
    }

    #[test]
    fn a_material_within_a_region_paints_only_there() {
        let body = ball(5.0, [0.0; 3]);
        let region = ball(2.0, [5.0, 0.0, 0.0]);
        let n = SdfNode::Material { slot: 4, within: Some(Box::new(region)), of: Box::new(body.clone()) };
        for (x, slot) in [(5.0, 4), (-5.0, 0)] {
            let (d, s) = distance_slot(&n, Vec3d::new(x, 0.0, 0.0));
            assert_eq!(s, slot, "at x {x}");
            assert!((d - distance(&body, Vec3d::new(x, 0.0, 0.0))).abs() < 1e-12, "the distance is the body's");
        }
    }

    #[test]
    fn instance_keeps_its_source_key() {
        let bar = SdfNode::Box { size: [1.0; 3], radius: 0.0 };
        let one = SdfNode::Instance { places: vec![SdfPlace::IDENTITY], of: Box::new(bar.clone()) };
        let moved = SdfNode::Instance { places: vec![SdfPlace { at: [5.0, 0.0, 0.0], ..SdfPlace::IDENTITY }], of: Box::new(bar.clone()) };
        assert_ne!(one.key(), moved.key());
        let (SdfNode::Instance { of: a, .. }, SdfNode::Instance { of: b, .. }) = (&one, &moved) else { unreachable!() };
        assert_eq!(a.key(), b.key());
        assert_eq!(a.key(), bar.key());
        // Only the moved copy is dirty.
        let c = crate::bounds::changed(&one, &moved).unwrap();
        assert!(c.0[0] >= -0.5 - 1e-9 && c.1[0] <= 5.5 + 1e-9);
    }
}
