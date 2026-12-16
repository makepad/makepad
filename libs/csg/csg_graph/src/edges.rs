//! Edge selectors for fillets and chamfers: which of a mesh's sharp edges an op
//! rounds or bevels.

use crate::hash::Hasher;
use crate::{Key, P3};
use makepad_csg_cad as cad;
use makepad_csg_math::dvec3;
use makepad_csg_mesh::mesh::TriMesh;

/// The kind of a sharp edge chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeKind {
    Line,
    Circle,
    Curve,
}

impl EdgeKind {
    fn name(self) -> &'static str {
        match self {
            EdgeKind::Line => "line",
            EdgeKind::Circle => "circle",
            EdgeKind::Curve => "curve",
        }
    }
}

/// One filter: every condition it sets must hold.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EdgeFilter {
    /// On the top (bottom) of the object: every point at its highest (lowest) Y.
    pub top: bool,
    pub bottom: bool,
    /// Every point's Y within this range.
    pub y: Option<(f64, f64)>,
    /// Every point inside this box.
    pub within: Option<(P3, P3)>,
    /// Straight and along this direction (within 2 degrees).
    pub dir: Option<P3>,
    pub kind: Option<EdgeKind>,
    pub convex: bool,
    pub concave: bool,
    /// Intersection seam edges between distinct merged operands of a boolean operation.
    pub seam: bool,
    pub min_length: Option<f64>,
    /// The one edge nearest this point (after the other conditions).
    pub near: Option<P3>,
    /// Expand matched edge(s) along smooth/tangent continuation chains (`bevel_chain`).
    pub chain: bool,
}

/// A face of an exact body by name: the step that made it (its key) and its role there. Names
/// never come from ids or order: a generator names its fresh faces by role, a modifying step
/// carries its inputs' names to the faces that come from them and names the faces it makes by
/// what they come from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FaceName {
    pub origin: Key,
    pub role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// A generator's own face.
    Named(Face),
    /// The side an extrude, revolve or sweep made from sketch segment `i`.
    Side(u32),
    /// A shell's inner face: every one is `s.inner`, and each also `s.inner(<outer>)`, the
    /// outer face it is offset from.
    Inner(Option<Box<FaceName>>),
    /// A fillet's or chamfer's face along the edge between two named faces, the two in order
    /// (`r.face(edge(a, b))`); every piece of a split edge has it.
    Blend(Box<FaceName>, Box<FaceName>),
    /// The patch where several blends of one step meet: the input faces round it, in order
    /// (`r.corner(a, b, c)`).
    Corner(Vec<FaceName>),
    /// Internal boolean provenance tag: face came from input operand `j` of a `BrepOp::Boolean`
    /// step (`origin` is the boolean step's key). Used to identify exact intersection seam edges.
    Operand(u32),
}

/// A generator's faces: `top bottom left right front back` (box), `wall top bottom` (cylinder,
/// cone), `wall` (sphere, torus), `top bottom` (extrude), `start end` (revolve, sweep, loft),
/// `cut` (a split's halves), `wall floor` (a hole, with a floor only when blind).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Face {
    Top,
    Bottom,
    Left,
    Right,
    Front,
    Back,
    Wall,
    Start,
    End,
    /// The faces a split's plane cut.
    Cut,
    /// The flat bottom of a blind hole.
    Floor,
}

impl Face {
    pub const ALL: [Face; 11] = [Face::Top, Face::Bottom, Face::Left, Face::Right, Face::Front, Face::Back, Face::Wall, Face::Start, Face::End, Face::Cut, Face::Floor];

    pub fn name(self) -> &'static str {
        match self {
            Face::Top => "top",
            Face::Bottom => "bottom",
            Face::Left => "left",
            Face::Right => "right",
            Face::Front => "front",
            Face::Back => "back",
            Face::Wall => "wall",
            Face::Start => "start",
            Face::End => "end",
            Face::Cut => "cut",
            Face::Floor => "floor",
        }
    }

    pub fn from_name(name: &str) -> Option<Face> {
        Face::ALL.into_iter().find(|f| f.name() == name)
    }
}

impl FaceName {
    pub(crate) fn hash(&self, h: &mut Hasher) {
        h.bytes(&self.origin);
        match &self.role {
            Role::Named(f) => {
                h.u(0);
                h.u(*f as u64);
            }
            Role::Side(i) => {
                h.u(1);
                h.u(*i as u64);
            }
            Role::Inner(of) => {
                h.u(2);
                match of {
                    Some(n) => {
                        h.u(1);
                        n.hash(h);
                    }
                    None => h.u(0),
                }
            }
            Role::Blend(a, b) => {
                h.u(3);
                a.hash(h);
                b.hash(h);
            }
            Role::Corner(round) => {
                h.u(4);
                h.u(round.len() as u64);
                for n in round {
                    n.hash(h);
                }
            }
            Role::Operand(j) => {
                h.u(5);
                h.u(*j as u64);
            }
        }
    }
}

/// Persistent identity of a modelling feature (a step of a body's recipe), independent of its
/// current numeric parameter values: unlike a content-addressed [`Key`], it is the same before
/// and after a dimension edit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeatureRef {
    /// Stable feature path or name in the document or script (`body`, `enclosure/shell`), or
    /// the step's structural path in its recipe when it has no name.
    pub id: String,
    /// Which of several features with the same `id` (0 for the first or only one).
    pub instance: u32,
}

/// Durable reference to a B-rep face: it survives parameter edits (widening a box by 10 mm)
/// that change [`FaceName::origin`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DurableFaceRef {
    pub feature: FeatureRef,
    pub role: Role,
}

/// Right-handed orthonormal rigid frame anchored to a B-rep face (part-local mm):
/// `u x v = normal`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidFaceFrame {
    /// A point of the face (its area-weighted centroid, or an analytic origin).
    pub origin: P3,
    pub u: P3,
    pub v: P3,
    /// The face's outward normal.
    pub normal: P3,
}

/// What a [`DurableFaceRef`] resolves to on a regenerated body.
#[derive(Clone, Debug, PartialEq)]
pub enum FaceResolve {
    /// Exactly one face of the body.
    Resolved { face_index: u32, frame: RigidFaceFrame },
    /// The face was split into several: the caller keeps the last valid pose and asks to
    /// re-anchor instead of guessing.
    Ambiguous { candidates: Vec<(u32, RigidFaceFrame)> },
    /// The feature or its face is no longer on the body.
    Missing,
}

fn dot3(a: P3, b: P3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: P3, b: P3) -> P3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn unit3(a: P3) -> Option<P3> {
    let l = dot3(a, a).sqrt();
    (l > 1e-12 && l.is_finite()).then(|| [a[0] / l, a[1] / l, a[2] / l])
}

impl RigidFaceFrame {
    /// The frame at `origin` facing `normal` (any length; a zero one reads +Y, the model's up).
    /// `u` is `hint_u` laid into the face's plane, so a frame built with the last frame's `u`
    /// keeps its tangents across an edit. Without a hint, or with one along the normal, `u` is
    /// laid from the world axis the normal leans on least (X before Y before Z on a tie): the
    /// same normal always gives the same frame.
    pub fn from_origin_normal(origin: P3, normal: P3, hint_u: Option<P3>) -> Self {
        let n = unit3(normal).unwrap_or([0.0, 1.0, 0.0]);
        // The part of `a` in the face's plane; none when it lies within about 0.06 degrees of the normal.
        let in_plane = |a: P3| {
            let a = unit3(a)?;
            let along = dot3(a, n);
            let flat = [a[0] - n[0] * along, a[1] - n[1] * along, a[2] - n[2] * along];
            if dot3(flat, flat) < 1e-6 { None } else { unit3(flat) }
        };
        let u = hint_u.and_then(in_plane).unwrap_or_else(|| {
            let mut axis = 0;
            for k in 1..3 {
                if n[k].abs() < n[axis].abs() - 1e-9 {
                    axis = k;
                }
            }
            let mut world = [0.0; 3];
            world[axis] = 1.0;
            in_plane(world).unwrap_or([1.0, 0.0, 0.0])
        });
        let v = unit3(cross3(n, u)).unwrap_or([0.0, 0.0, 1.0]);
        // Once more from n and v: exactly orthonormal whatever the rounding above.
        let u = cross3(v, n);
        RigidFaceFrame { origin, u, v, normal: n }
    }

    /// A part-local point in the frame: `[along u, along v, along the normal]`.
    pub fn to_local(&self, world_p: P3) -> P3 {
        let d = [world_p[0] - self.origin[0], world_p[1] - self.origin[1], world_p[2] - self.origin[2]];
        [dot3(d, self.u), dot3(d, self.v), dot3(d, self.normal)]
    }

    /// The part-local point of a frame point.
    pub fn from_local(&self, local_p: P3) -> P3 {
        let mut out = self.origin;
        for k in 0..3 {
            out[k] += self.u[k] * local_p[0] + self.v[k] * local_p[1] + self.normal[k] * local_p[2];
        }
        out
    }

    /// The rigid map carrying what is anchored to this frame along to `next`, as three rows
    /// `[r0 r1 r2 t]`: `next.from_local(self.to_local(p)) == rows * [p, 1]`. Its 3x3 part alone
    /// carries directions and normals.
    pub fn delta_to(&self, next: &RigidFaceFrame) -> [[f64; 4]; 3] {
        let mut m = [[0.0; 4]; 3];
        for i in 0..3 {
            for j in 0..3 {
                m[i][j] = next.u[i] * self.u[j] + next.v[i] * self.v[j] + next.normal[i] * self.normal[j];
            }
        }
        for i in 0..3 {
            m[i][3] = next.origin[i] - dot3([m[i][0], m[i][1], m[i][2]], self.origin);
        }
        m
    }

    /// The frame of a face from its triangles (each its three corners, wound outward): the
    /// origin is their area-weighted centroid, the normal their area-weighted mean normal.
    /// `None` without area. A face that closes on itself (a full cylinder wall, a sphere) has
    /// no mean normal: its frame faces +Y. O(triangles), no allocation.
    pub fn from_triangle_corners(triangles: impl Iterator<Item = [P3; 3]>, hint_u: Option<P3>) -> Option<Self> {
        let (mut area, mut centre, mut normal) = (0.0, [0.0; 3], [0.0; 3]);
        for [a, b, c] in triangles {
            // Twice the triangle's area, along its normal.
            let n = cross3([b[0] - a[0], b[1] - a[1], b[2] - a[2]], [c[0] - a[0], c[1] - a[1], c[2] - a[2]]);
            let twice = dot3(n, n).sqrt();
            area += twice;
            for k in 0..3 {
                centre[k] += twice * (a[k] + b[k] + c[k]) / 3.0;
                normal[k] += n[k];
            }
        }
        if !(area > 1e-300) || !area.is_finite() {
            return None;
        }
        let origin = [centre[0] / area, centre[1] / area, centre[2] / area];
        let closed = dot3(normal, normal).sqrt() < 1e-9 * area;
        Some(Self::from_origin_normal(origin, if closed { [0.0, 1.0, 0.0] } else { normal }, hint_u))
    }

    /// [`Self::from_triangle_corners`] over the triangles of face `face_index` in an indexed
    /// mesh, `tri_face[i]` being triangle `i`'s face. A triangle with a vertex out of range is
    /// skipped.
    pub fn from_face_triangles(positions: &[P3], triangles: &[[u32; 3]], tri_face: &[u32], face_index: u32, hint_u: Option<P3>) -> Option<Self> {
        let corners = triangles.iter().zip(tri_face).filter(|(_, f)| **f == face_index).filter_map(|(t, _)| {
            Some([*positions.get(t[0] as usize)?, *positions.get(t[1] as usize)?, *positions.get(t[2] as usize)?])
        });
        Self::from_triangle_corners(corners, hint_u)
    }
}

impl Role {
    /// Whether two roles say the same thing whatever the step keys inside them: the faces an
    /// `Inner`, `Blend` or `Corner` role names are compared by their roles alone, since their
    /// [`FaceName::origin`] changes with every parameter edit.
    pub fn matches_durable(&self, other: &Role) -> bool {
        match (self, other) {
            (Role::Named(a), Role::Named(b)) => a == b,
            (Role::Side(a), Role::Side(b)) => a == b,
            (Role::Inner(None), Role::Inner(None)) => true,
            (Role::Inner(Some(a)), Role::Inner(Some(b))) => a.role.matches_durable(&b.role),
            (Role::Blend(a0, a1), Role::Blend(b0, b1)) => a0.role.matches_durable(&b0.role) && a1.role.matches_durable(&b1.role),
            (Role::Corner(a), Role::Corner(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.role.matches_durable(&b.role)),
            (Role::Operand(a), Role::Operand(b)) => a == b,
            _ => false,
        }
    }
}

/// An edge by name: where a face named `a` meets one named `b`, every piece of it; `near` keeps
/// the piece nearest a point; `chain` adds the edges continuing it tangent.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeName {
    pub a: FaceName,
    pub b: FaceName,
    pub near: Option<P3>,
    pub chain: bool,
}

/// A corner vertex by name: where the listed faces meet; `near` disambiguates when those faces
/// meet at more than one vertex.
#[derive(Clone, Debug, PartialEq)]
pub struct VertexName {
    pub faces: Vec<FaceName>,
    pub near: Option<P3>,
}

/// Corner vertices picked by face names or proximity (exact bodies only).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VertexSel {
    pub named: Vec<VertexName>,
    pub near: Vec<P3>,
}

impl VertexSel {
    pub fn is_empty(&self) -> bool {
        self.named.is_empty() && self.near.is_empty()
    }
}

/// Edges picked by any of its filters or names; neither: every sharp edge. Names pick only on
/// an exact body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EdgeSel {
    pub any: Vec<EdgeFilter>,
    pub named: Vec<EdgeName>,
}

impl EdgeSel {
    pub fn all() -> EdgeSel {
        EdgeSel::default()
    }

    /// No filter and no name: every sharp edge.
    pub fn is_all(&self) -> bool {
        self.any.is_empty() && self.named.is_empty()
    }

    pub(crate) fn hash(&self, h: &mut Hasher) {
        h.u(self.named.len() as u64);
        for n in &self.named {
            n.a.hash(h);
            n.b.hash(h);
            match n.near {
                Some(p) => {
                    h.u(1);
                    h.p3(p);
                }
                None => h.u(0),
            }
            h.u(n.chain as u64);
        }
        h.u(self.any.len() as u64);
        for f in &self.any {
            h.u(f.top as u64);
            h.u(f.bottom as u64);
            match f.y {
                Some((a, b)) => {
                    h.u(1);
                    h.f(a);
                    h.f(b);
                }
                None => h.u(0),
            }
            match f.within {
                Some((a, b)) => {
                    h.u(1);
                    h.p3(a);
                    h.p3(b);
                }
                None => h.u(0),
            }
            match f.dir {
                Some(d) => {
                    h.u(1);
                    h.p3(d);
                }
                None => h.u(0),
            }
            h.u(f.kind.map_or(0, |k| k as u64 + 1));
            h.u(f.convex as u64);
            h.u(f.concave as u64);
            if f.seam {
                h.u(1);
            }
            h.opt(f.min_length);
            match f.near {
                Some(p) => {
                    h.u(1);
                    h.p3(p);
                }
                None => h.u(0),
            }
            if f.chain {
                h.u(2);
            }
        }
    }

    /// The chains of `mesh` it picks; an error lists the edges there are when none match.
    pub fn select<'a>(&self, mesh: &TriMesh, chains: &'a [cad::EdgeChain]) -> Result<Vec<&'a cad::EdgeChain>, String> {
        if !self.named.is_empty() {
            return Err("an edge named by its faces (m.edge(a, b)) picks only on an exact body (m.brep)".into());
        }
        if self.any.is_empty() {
            return Ok(chains.iter().collect());
        }
        let bb = mesh.bounding_box();
        let eps = 1e-3 * (bb.max - bb.min).length().max(1.0);
        let one = |s: &EdgeFilter| -> Vec<&'a cad::EdgeChain> {
            let mut picked: Vec<&cad::EdgeChain> = chains
                .iter()
                .filter(|c| {
                    let (lo, hi) = c.points.iter().map(|p| p.y).fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), y| (a.min(y), b.max(y)));
                    if s.top && lo < bb.max.y - eps {
                        return false;
                    }
                    if s.bottom && hi > bb.min.y + eps {
                        return false;
                    }
                    if let Some((a, b)) = s.y {
                        if lo < a - eps || hi > b + eps {
                            return false;
                        }
                    }
                    if let Some((a, b)) = s.within {
                        let inside = c.points.iter().all(|p| {
                            (0..3).all(|k| {
                                let x = [p.x, p.y, p.z][k];
                                x >= a[k].min(b[k]) - eps && x <= a[k].max(b[k]) + eps
                            })
                        });
                        if !inside {
                            return false;
                        }
                    }
                    if let Some(d) = s.dir {
                        let axis = dvec3(d[0], d[1], d[2]);
                        if axis.length() < 1e-12 || !c.direction().is_some_and(|e| cad::edges::axis_angle_deg(e, axis.normalize()) < 2.0) {
                            return false;
                        }
                    }
                    if let Some(k) = s.kind {
                        if c.kind_name() != k.name() {
                            return false;
                        }
                    }
                    if s.convex && c.concave {
                        return false;
                    }
                    if s.concave && !c.concave {
                        return false;
                    }
                    if let Some(l) = s.min_length {
                        if c.length() < l {
                            return false;
                        }
                    }
                    true
                })
                .collect();
            if let Some(n) = s.near {
                let q = dvec3(n[0], n[1], n[2]);
                let dist = |c: &cad::EdgeChain| c.points.iter().map(|p| p.distance(q)).fold(f64::INFINITY, f64::min);
                picked.sort_by(|a, b| dist(a).total_cmp(&dist(b)));
                picked.truncate(1);
            }
            picked
        };
        let mut out: Vec<&cad::EdgeChain> = Vec::new();
        for s in &self.any {
            for c in one(s) {
                if !out.iter().any(|o| std::ptr::eq(*o, c)) {
                    out.push(c);
                }
            }
        }
        if out.is_empty() {
            let mut found: Vec<String> = chains
                .iter()
                .take(12)
                .map(|c| {
                    let m = c.midpoint();
                    format!(
                        "{} {}{} at ({:.1}, {:.1}, {:.1}) {:.1} long",
                        if c.concave { "concave" } else { "convex" },
                        c.kind_name(),
                        c.direction().map(|d| format!(" along ({:.2}, {:.2}, {:.2})", d.x, d.y, d.z)).unwrap_or_default(),
                        m.x,
                        m.y,
                        m.z,
                        c.length()
                    )
                })
                .collect();
            if chains.len() > 12 {
                found.push(format!("... {} more", chains.len() - 12));
            }
            return Err(format!("the edge selector matches none of the object's {} sharp edges: {}", chains.len(), found.join("; ")));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: P3, b: P3, eps: f64) -> bool {
        (0..3).all(|k| (a[k] - b[k]).abs() < eps)
    }

    fn apply(m: &[[f64; 4]; 3], p: P3) -> P3 {
        [0, 1, 2].map(|i| m[i][0] * p[0] + m[i][1] * p[1] + m[i][2] * p[2] + m[i][3])
    }

    #[test]
    fn rigid_face_frame_roundtrip_and_delta_exact() {
        // Any normal and hint give a right-handed orthonormal frame that round-trips.
        let a = RigidFaceFrame::from_origin_normal([3.0, -2.0, 7.5], [0.3, -0.8, 0.52], Some([1.0, 0.2, 0.0]));
        assert!((dot3(a.u, a.u) - 1.0).abs() < 1e-12 && (dot3(a.v, a.v) - 1.0).abs() < 1e-12 && (dot3(a.normal, a.normal) - 1.0).abs() < 1e-12, "unit axes");
        assert!(dot3(a.u, a.v).abs() < 1e-12 && dot3(a.u, a.normal).abs() < 1e-12 && dot3(a.v, a.normal).abs() < 1e-12, "orthogonal axes");
        assert!(close(cross3(a.u, a.v), a.normal, 1e-12), "right-handed");
        let p = [11.25, 4.5, -9.75];
        assert!(close(a.from_local(a.to_local(p)), p, 1e-12), "to_local then from_local");
        assert!(close(a.to_local(a.from_local(p)), p, 1e-12), "from_local then to_local");

        // No hint, and a hint along the normal, fall back to the same world axis.
        let plain = RigidFaceFrame::from_origin_normal([0.0; 3], [5.0, 0.0, 0.0], None);
        assert_eq!((plain.u, plain.v, plain.normal), ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]), "canonical frame of +X");
        assert_eq!(RigidFaceFrame::from_origin_normal([0.0; 3], [5.0, 0.0, 0.0], Some([2.0, 0.0, 0.0])), plain, "a hint along the normal");
        // The last frame's u as the hint keeps the tangents through a small tilt of the normal.
        let tilted = RigidFaceFrame::from_origin_normal([0.0; 3], [1.0, 0.0, 0.01], Some(a.u));
        let again = RigidFaceFrame::from_origin_normal([0.0; 3], [1.0, 0.0, 0.0101], Some(tilted.u));
        assert!(close(tilted.u, again.u, 1e-3), "the hint keeps u: {:?} {:?}", tilted.u, again.u);

        // The +X face of a box moved by (5, 2, -1) and turned 90 degrees about Y (+X to -Z).
        let from = RigidFaceFrame::from_origin_normal([20.0, 0.0, 0.0], [1.0, 0.0, 0.0], Some([0.0, 0.0, 1.0]));
        let to = RigidFaceFrame { origin: [5.0, 2.0, -21.0], u: [1.0, 0.0, 0.0], v: from.v, normal: [0.0, 0.0, -1.0] };
        let delta = from.delta_to(&to);
        for p in [[20.0, 3.0, 4.0], [21.5, -6.0, 0.25], [0.0, 0.0, 0.0]] {
            let want = [p[2] + 5.0, p[1] + 2.0, -p[0] - 1.0];
            assert!(close(apply(&delta, p), want, 1e-12), "delta of {p:?}: {:?}", apply(&delta, p));
            assert!(close(apply(&delta, p), to.from_local(from.to_local(p)), 1e-12), "delta equals the frame change at {p:?}");
        }
        assert!(close(apply(&from.delta_to(&from), p), p, 1e-12), "a frame to itself is the identity");

        // A 40 x 30 x 20 box: every face's exact centroid and outward normal.
        let h = [20.0, 15.0, 10.0];
        let positions: Vec<P3> = (0..8).map(|i| [0, 1, 2].map(|k| if i >> k & 1 == 1 { h[k] } else { -h[k] })).collect();
        // Face 2 * axis + side: its four corners, wound outward.
        let quads: [[u32; 4]; 6] = [[0, 4, 6, 2], [1, 3, 7, 5], [0, 1, 5, 4], [2, 6, 7, 3], [0, 2, 3, 1], [4, 5, 7, 6]];
        let (mut triangles, mut tri_face) = (Vec::new(), Vec::new());
        for (f, q) in quads.iter().enumerate() {
            triangles.extend([[q[0], q[1], q[2]], [q[0], q[2], q[3]]]);
            tri_face.extend([f as u32; 2]);
        }
        for f in 0..6u32 {
            let (axis, sign) = ((f / 2) as usize, if f % 2 == 1 { 1.0 } else { -1.0 });
            let frame = RigidFaceFrame::from_face_triangles(&positions, &triangles, &tri_face, f, None).unwrap();
            let mut want = [0.0; 3];
            want[axis] = sign;
            assert!(close(frame.normal, want, 1e-12), "face {f} normal {:?}", frame.normal);
            assert!(close(frame.origin, want.map(|w| w * h[axis]), 1e-12), "face {f} centroid {:?}", frame.origin);
        }
        assert_eq!(RigidFaceFrame::from_face_triangles(&positions, &triangles, &tri_face, 6, None), None, "a face without triangles");
        assert_eq!(RigidFaceFrame::from_face_triangles(&positions, &[[0, 0, 1]], &[0], 0, None), None, "a face without area");
    }

    #[test]
    fn role_matches_durable_ignores_volatile_nested_keys() {
        let name = |origin: u8, role: Role| FaceName { origin: [origin; 32], role };
        let named = |origin: u8, face: Face| name(origin, Role::Named(face));
        let inner = |k: u8, f: Face| Role::Inner(Some(Box::new(named(k, f))));
        let blend = |k: u8, a: Face, b: Face| Role::Blend(Box::new(named(k, a)), Box::new(named(k, b)));
        let corner = |k: u8, faces: &[Face]| Role::Corner(faces.iter().map(|f| named(k, *f)).collect());
        use Face::{Front, Right, Top};

        assert!(inner(1, Top).matches_durable(&inner(2, Top)), "inner: keys differ, roles agree");
        assert!(!inner(1, Top).matches_durable(&inner(1, Right)), "inner: another outer face");
        assert!(!inner(1, Top).matches_durable(&Role::Inner(None)) && Role::Inner(None).matches_durable(&Role::Inner(None)), "inner: every face against one face");
        assert!(blend(1, Top, Front).matches_durable(&blend(2, Top, Front)), "blend: keys differ, roles agree");
        assert!(!blend(1, Top, Front).matches_durable(&blend(1, Top, Right)), "blend: another edge");
        assert!(!blend(1, Top, Front).matches_durable(&blend(1, Front, Top)), "blend: the two faces are in order");
        assert!(corner(1, &[Top, Front, Right]).matches_durable(&corner(2, &[Top, Front, Right])), "corner: keys differ, roles agree");
        assert!(!corner(1, &[Top, Front, Right]).matches_durable(&corner(1, &[Top, Front])), "corner: fewer faces");
        assert!(!corner(1, &[Top, Front, Right]).matches_durable(&corner(1, &[Top, Right, Front])), "corner: another order");
        // Nested roles go all the way down: a blend between a shell's inner faces.
        let deep = |k: u8, f: Face| Role::Blend(Box::new(name(k, inner(k + 1, f))), Box::new(named(k, Front)));
        assert!(deep(1, Top).matches_durable(&deep(5, Top)) && !deep(1, Top).matches_durable(&deep(1, Right)), "nested roles");
        assert!(Role::Side(2).matches_durable(&Role::Side(2)) && !Role::Side(2).matches_durable(&Role::Side(3)), "sides by index");
        assert!(!Role::Named(Top).matches_durable(&Role::Side(0)) && !blend(1, Top, Front).matches_durable(&corner(1, &[Top, Front])), "other kinds");
    }
}
