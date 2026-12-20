//! Skinned character loading + animation (M1c, game.md).
//!
//! Parses a GLB (binary glTF v2) with skins and animation clips into a
//! [`SkinnedModel`], samples/blends clips into a [`PoseBuffer`], and computes
//! the joint palette. Rendering skins on the GPU: the rest mesh uploads once
//! ([`SkinnedModel::rest_gpu_packed`]) and the palette rides a texture
//! ([`palette_texels`]); the CPU path ([`SkinnedModel::skin_to_packed`])
//! remains for the shadow bake and for pinning the shader formula in tests.
//! Skinning is Derived-tier presentation: exact IEEE ops only
//! (lerp/nlerp/sqrt — no libm calls).
//!
//! Scope (KayKit/Blender-style exports): GLB container only, dense accessors,
//! JOINTS_0 u8/u16, WEIGHTS_0 f32/normalized u8/u16, TRS node transforms,
//! linear (or step) samplers. Unskinned primitives (hand props) are counted
//! and skipped. Materials are ignored — the caller binds its own texture.

use makepad_draw::makepad_math::{Mat3f, Mat4f, Quat, Vec3f};

// ------------------------------------------------------------------- JSON

/// Minimal owned JSON value — glTF headers are small (a few hundred KB max),
/// clarity beats speed here.
pub enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Val>),
    Obj(Vec<(String, Val)>),
}

impl Val {
    pub fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn idx(&self, i: usize) -> Option<&Val> {
        match self {
            Val::Arr(items) => items.get(i),
            _ => None,
        }
    }
    pub fn arr(&self) -> &[Val] {
        match self {
            Val::Arr(items) => items,
            _ => &[],
        }
    }
    /// An object's fields in file order — for `extras`, whose keys are
    /// whatever the exporter chose to write.
    pub fn obj(&self) -> &[(String, Val)] {
        match self {
            Val::Obj(fields) => fields,
            _ => &[],
        }
    }
    pub fn f64(&self) -> Option<f64> {
        match self {
            Val::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn usize(&self) -> Option<usize> {
        self.f64().map(|n| n as usize)
    }
    pub fn str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }
}

pub struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Val, String> {
        let mut p = JsonParser { bytes, pos: 0 };
        let v = p.value()?;
        Ok(v)
    }
    fn err(&self, what: &str) -> String {
        format!("gltf json: {what} at byte {}", self.pos)
    }
    fn peek(&self) -> u8 {
        *self.bytes.get(self.pos).unwrap_or(&0)
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }
    fn expect(&mut self, b: u8) -> Result<(), String> {
        self.skip_ws();
        if self.peek() != b {
            return Err(self.err(&format!("expected '{}'", b as char)));
        }
        self.pos += 1;
        Ok(())
    }
    fn value(&mut self) -> Result<Val, String> {
        self.skip_ws();
        match self.peek() {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Val::Str(self.string()?)),
            b't' => self.lit("true", Val::Bool(true)),
            b'f' => self.lit("false", Val::Bool(false)),
            b'n' => self.lit("null", Val::Null),
            _ => self.number(),
        }
    }
    fn lit(&mut self, s: &str, v: Val) -> Result<Val, String> {
        if self.bytes[self.pos..].starts_with(s.as_bytes()) {
            self.pos += s.len();
            Ok(v)
        } else {
            Err(self.err("bad literal"))
        }
    }
    fn object(&mut self) -> Result<Val, String> {
        self.expect(b'{')?;
        let mut fields = Vec::new();
        self.skip_ws();
        if self.peek() == b'}' {
            self.pos += 1;
            return Ok(Val::Obj(fields));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.expect(b':')?;
            let value = self.value()?;
            fields.push((key, value));
            self.skip_ws();
            match self.peek() {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Ok(Val::Obj(fields));
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }
    fn array(&mut self) -> Result<Val, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == b']' {
            self.pos += 1;
            return Ok(Val::Arr(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Ok(Val::Arr(items));
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }
    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let b = self.peek();
            self.pos += 1;
            match b {
                0 => return Err(self.err("unterminated string")),
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self.peek();
                    self.pos += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'u' => {
                            let hex = self
                                .bytes
                                .get(self.pos..self.pos + 4)
                                .ok_or_else(|| self.err("bad \\u"))?;
                            let code = u32::from_str_radix(
                                std::str::from_utf8(hex).map_err(|_| self.err("bad \\u"))?,
                                16,
                            )
                            .map_err(|_| self.err("bad \\u"))?;
                            self.pos += 4;
                            // Asset names are BMP-only; surrogate pairs are out of scope.
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(self.err("bad escape")),
                    }
                }
                _ => {
                    // Copy raw UTF-8 bytes through.
                    let start = self.pos - 1;
                    while self.peek() != b'"' && self.peek() != b'\\' && self.peek() != 0 {
                        self.pos += 1;
                    }
                    out.push_str(
                        std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|_| self.err("bad utf8"))?,
                    );
                }
            }
        }
    }
    fn number(&mut self) -> Result<Val, String> {
        let start = self.pos;
        while matches!(self.peek(), b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| self.err("bad number"))?;
        s.parse::<f64>()
            .map(Val::Num)
            .map_err(|_| self.err("bad number"))
    }
}

// ------------------------------------------------------------------ model

# [derive(Clone, Copy,Debug)]
pub struct NodeTrs {
    pub t: Vec3f,
    pub r: Quat,
    pub s: Vec3f,
}

impl Default for NodeTrs {
    fn default() -> Self {
        Self {
            t: Vec3f::default(),
            r: Quat::default(),
            s: Vec3f { x: 1.0, y: 1.0, z: 1.0 },
        }
    }
}

/// One sampled skeleton pose: local TRS per glTF node.
pub type PoseBuffer = Vec<NodeTrs>;

/// Source-neutral collider attached to one skeleton node. Coordinates are in
/// that node's local bind frame and model units; a game scales them with the
/// same character instance scale used for the visible skin.
#[derive(Clone, Debug)]
pub enum RagdollCollider {
    Capsule { point_a: Vec3f, point_b: Vec3f, radius: f32 },
    Sphere { center: Vec3f, radius: f32 },
    Box { center: Vec3f, half_extents: Vec3f },
}

/// One generic articulated body parsed from `extras.kind="ragdoll_body"`.
/// `parent` indexes [`RagdollRig::bodies`], not glTF nodes.
#[derive(Clone, Debug)]
pub struct RagdollBody {
    pub connection: String,
    pub node: usize,
    pub parent: Option<usize>,
    pub collider: RagdollCollider,
    pub mass_fraction: f32,
    pub cone_angle: f32,
    pub twist_min: f32,
    pub twist_max: f32,
}

#[derive(Clone, Debug)]
pub struct RagdollRig {
    pub bodies: Vec<RagdollBody>,
}

/// Current world-space skeleton-node frame used to seed or draw an
/// articulation. The connection id is the only lookup handle exposed to the
/// game; source bone names never leave the importer.
#[derive(Clone, Debug)]
pub struct RagdollBodyPose {
    pub connection: String,
    pub transform: Mat4f,
}

struct Node {
    name: String,
    parent: Option<usize>,
    rest: NodeTrs,
}

#[derive(Clone, Copy, PartialEq)]
enum ChannelPath {
    Translation,
    Rotation,
    Scale,
}

struct Channel {
    step:bool,
    node: usize,
    path: ChannelPath,
    times: Vec<f32>,
    /// 3 floats per key (T/S) or 4 (R).
    values: Vec<f32>,
}

impl Channel {
    fn apply_at(&self, t: f32, trs: &mut NodeTrs) {
        if self.times.is_empty() {
            return;
        }
        // Key pair straddling t + interpolation factor.
        let (k0, k1, f) = match self.times.iter().position(|kt| *kt > t) {
            Some(0) => (0, 0, 0.0),
            None => (self.times.len() - 1, self.times.len() - 1, 0.0),
            Some(k) => {
                let (t0, t1) = (self.times[k - 1], self.times[k]);
                let span = t1 - t0;
                (k - 1, k, if span > 0.0 { (t - t0) / span } else { 0.0 })
            }
        };
        let f=if self.step{0.0}else{f};
        match self.path {
            ChannelPath::Translation | ChannelPath::Scale => {
                let a = &self.values[k0 * 3..k0 * 3 + 3];
                let b = &self.values[k1 * 3..k1 * 3 + 3];
                let v = Vec3f {
                    x: a[0] + (b[0] - a[0]) * f,
                    y: a[1] + (b[1] - a[1]) * f,
                    z: a[2] + (b[2] - a[2]) * f,
                };
                if self.path == ChannelPath::Translation {
                    trs.t = v;
                } else {
                    trs.s = v;
                }
            }
            ChannelPath::Rotation => {
                let a = quat_at(&self.values, k0);
                let b = quat_at(&self.values, k1);
                trs.r = nlerp(a, b, f);
            }
        }
    }
}

pub struct AnimClip {
    pub name: String,
    pub duration: f32,
    channels: Vec<Channel>,
}

/// One skinned vertex, model space rest pose.
struct SkinVertex {
    color: [f32;4],
    pos: Vec3f,
    normal: Vec3f,
    uv: [f32; 2],
    joints: [u16; 4],
    weights: [f32; 4],
}

struct SkinPrimitive { vertices:std::ops::Range<usize>,indices:std::ops::Range<usize>,material:Option<usize> }

pub struct PreparedSkinPart {
    pub vertices:Vec<f32>,pub indices:Vec<u32>,
    pub base:crate::material_surface::PreparedTexture,
    pub orm:crate::material_surface::PreparedTexture,
    pub metallic:f32,pub roughness:f32,
    pub surface:crate::material_surface::PreparedSurface,
}
impl PreparedSkinPart { pub fn upload_bytes(&self)->usize{(self.vertices.len()+self.indices.len())*4+self.base.bytes()+self.orm.bytes()+self.surface.bytes()} }

#[path = "skin_soft.rs"]
pub(crate) mod soft_deform;
#[path = "skin_anim.rs"]
mod anim;
pub use anim::*;

pub struct SkinnedModel {
    primitives: Vec<SkinPrimitive>,
    /// Memoized [`Self::rest_hash`] — the FNV over the whole vertex buffer
    /// was being recomputed per avatar PER FRAME by a draw-path filter
    /// (measured hot). Rest data never changes after load.
    rest_hash_cache: std::sync::OnceLock<u64>,
    nodes: Vec<Node>,
    /// skin.joints — indices into `nodes`.
    joint_nodes: Vec<usize>,
    inverse_bind: Vec<Mat4f>,
    /// Node holding the skinned mesh (its inverse global premultiplies the palette).
    mesh_node: usize,
    vertices: Vec<SkinVertex>,
    indices: Vec<u32>,
    pub clips: Vec<AnimClip>,
    /// Primitives without JOINTS_0 (hand props etc.) — skipped, reported.
    pub skipped_unskinned: usize,
    /// Per joint: bind-pose position in mesh space + the largest distance to
    /// any vertex it influences. `posed_bounds` turns a palette into a
    /// conservative posed AABB from these — a joint's transform is rigid, so
    /// every vertex it moves stays within its rest radius of the joint, and a
    /// blended vertex stays inside the union of its joints' spheres.
    joint_bounds: Vec<(Vec3f, f32)>,
    ragdoll: Option<RagdollRig>,
    soft_body: Option<std::sync::Arc<makepad_gltf::SoftBodyMetadata>>,
}

/// Pre-render deformation audit over animation samples. This observes the
/// authored skin and topology without mutating either, so callers can reject
/// a bad generated character instead of hiding it by deleting triangles.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinDeformationAudit {
    pub triangles: usize,
    pub samples: usize,
    pub over_2x: usize,
    pub over_3x: usize,
    pub p95_stretch: f32,
    pub p99_stretch: f32,
    pub max_stretch: f32,
}

/// Rest-pose topology audit for an automatically generated humanoid rig.
///
/// Callers provide hierarchy-classified arm and leg node sets. A bridge is a
/// non-degenerate triangle with at least one vertex confidently controlled by
/// an arm branch and another confidently controlled by a leg branch. The
/// audit is deliberately observational: it never edits weights or topology.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinSemanticBridgeAudit {
    pub triangles: usize,
    pub nondegenerate_triangles: usize,
    pub bridge_triangles: usize,
    pub bridge_rest_area: f32,
    pub bridge_rest_area_fraction: f32,
    pub first_bridge_face: Option<usize>,
    pub max_arm_confidence: f32,
    pub max_leg_confidence: f32,
}

/// Fail-closed CPU deformation audit over every authored animation key.
///
/// A triangle is visibly bad only when both its diameter grows beyond 3x and
/// its absolute extension exceeds 2% of the rest mesh's vertical extent. The
/// conjunction keeps harmless high ratios on microscopic triangles from
/// failing while still catching long hand/hip or leg/leg webbing. Bad-face
/// area is a union over topology, not multiplied by the number of samples.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinMotionQualityAudit {
    pub triangles: usize,
    pub clips: usize,
    pub authored_samples: usize,
    pub bad_triangles: usize,
    pub bad_rest_area: f32,
    pub bad_rest_area_fraction: f32,
    pub rest_bbox_height: f32,
    pub max_stretch: f32,
    pub max_extension_height: f32,
    pub worst_clip: Option<usize>,
    pub worst_authored_frame: Option<usize>,
    pub worst_face: Option<usize>,
    pub worst_time_seconds: f32,
}

/// Consecutive authored-frame motion audit for one clip. Joint rotation is
/// local angular travel; vertex travel is measured after CPU skinning in
/// model space. `seam_*` compares the last authored frame to the first and
/// is reported separately because one-shot clips need not loop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinTemporalAudit {
    pub frames: usize,
    pub frame_pairs: usize,
    pub max_joint_angle_degrees: f32,
    pub max_joint_node: usize,
    pub max_joint_frame: usize,
    pub p99_joint_angle_degrees: f32,
    pub max_vertex_delta: f32,
    pub max_vertex: usize,
    pub max_vertex_frame: usize,
    pub p99_vertex_delta: f32,
    pub seam_joint_angle_degrees: f32,
    pub seam_vertex_delta: f32,
}

/// Runtime continuity audit for a looping clip sampled with
/// [`SkinnedModel::sample_clip_loop_blended`]. Unlike
/// [`SkinTemporalAudit`], this follows the exact clock path used by a game
/// for multiple cycles and includes every wrap in the consecutive-pair
/// maxima. `wrap_*` isolates pairs that cross a cycle boundary so a bad raw
/// tail-to-head seam cannot hide behind otherwise-smooth authored frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinLoopTemporalAudit {
    pub cycles: usize,
    pub frames: usize,
    pub frame_pairs: usize,
    pub wraps: usize,
    pub max_joint_angle_degrees: f32,
    pub max_joint_node: usize,
    pub max_joint_frame: usize,
    pub max_vertex_delta: f32,
    pub max_vertex: usize,
    pub max_vertex_frame: usize,
    pub wrap_joint_angle_degrees: f32,
    pub wrap_vertex_delta: f32,
}

/// One node's largest local-rotation jump between consecutive authored
/// frames. Useful for locating an outlier reported by [`SkinTemporalAudit`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinJointTemporalOutlier {
    pub node: usize,
    pub frame: usize,
    pub angle_degrees: f32,
}

pub(crate) fn trs_to_mat4(trs: &NodeTrs) -> Mat4f {
    let q = trs.r;
    let (x2, y2, z2) = (q.x + q.x, q.y + q.y, q.z + q.z);
    let (xx, yy, zz) = (q.x * x2, q.y * y2, q.z * z2);
    let (xy, xz, yz) = (q.x * y2, q.x * z2, q.y * z2);
    let (wx, wy, wz) = (q.w * x2, q.w * y2, q.w * z2);
    let (sx, sy, sz) = (trs.s.x, trs.s.y, trs.s.z);
    // Column-major, columns scaled, translation in v[12..15].
    Mat4f {
        v: [
            (1.0 - (yy + zz)) * sx,
            (xy + wz) * sx,
            (xz - wy) * sx,
            0.0,
            (xy - wz) * sy,
            (1.0 - (xx + zz)) * sy,
            (yz + wx) * sy,
            0.0,
            (xz + wy) * sz,
            (yz - wx) * sz,
            (1.0 - (xx + yy)) * sz,
            0.0,
            trs.t.x,
            trs.t.y,
            trs.t.z,
            1.0,
        ],
    }
}

/// Samples per cycle of a walk clip's support-foot track.
const SUPPORT_STEPS: usize = 48;

/// One sampled cycle of a walk clip's support foot
/// ([`SkinnedModel::support_track`]): the lowest lower-body probe at each
/// sample (node, mesh-space point), `dt` apart, on a skeleton `height` tall.
struct SupportTrack {
    height: f32,
    dt: f32,
    samples: Vec<Option<(usize, Vec3f)>>,
}

pub(crate) fn mat4_mul_point(m: &Mat4f, p: Vec3f) -> Vec3f {
    Vec3f {
        x: m.v[0] * p.x + m.v[4] * p.y + m.v[8] * p.z + m.v[12],
        y: m.v[1] * p.x + m.v[5] * p.y + m.v[9] * p.z + m.v[13],
        z: m.v[2] * p.x + m.v[6] * p.y + m.v[10] * p.z + m.v[14],
    }
}

pub(crate) fn mat4_mul_dir(m: &Mat4f, p: Vec3f) -> Vec3f {
    Vec3f {
        x: m.v[0] * p.x + m.v[4] * p.y + m.v[8] * p.z,
        y: m.v[1] * p.x + m.v[5] * p.y + m.v[9] * p.z,
        z: m.v[2] * p.x + m.v[6] * p.y + m.v[10] * p.z,
    }
}

// -------------------------------------------------------------- accessors

pub(crate) struct Accessors<'a> {
    pub(crate) json: &'a Val,
    pub(crate) bin: &'a [u8],
}

impl<'a> Accessors<'a> {
    fn component_size(ct: usize) -> usize {
        match ct {
            5120 | 5121 => 1,
            5122 | 5123 => 2,
            5125 | 5126 => 4,
            _ => 0,
        }
    }
    fn type_lanes(ty: &str) -> usize {
        match ty {
            "SCALAR" => 1,
            "VEC2" => 2,
            "VEC3" => 3,
            "VEC4" => 4,
            "MAT4" => 16,
            _ => 0,
        }
    }

    /// Read accessor `index` as f32 lanes (integers are normalized when the
    /// accessor says so, else converted — the glTF rules for weights/joints).
    pub(crate) fn read_f32(&self, index: usize) -> Result<(Vec<f32>, usize), String> {
        let acc = self
            .json
            .get("accessors")
            .and_then(|a| a.idx(index))
            .ok_or_else(|| format!("missing accessor {index}"))?;
        let ct = acc.get("componentType").and_then(Val::usize).unwrap_or(0);
        let ty = acc.get("type").and_then(Val::str).unwrap_or("");
        let count = acc.get("count").and_then(Val::usize).unwrap_or(0);
        let normalized = matches!(acc.get("normalized"), Some(Val::Bool(true)));
        let lanes = Self::type_lanes(ty);
        let csize = Self::component_size(ct);
        if lanes == 0 || csize == 0 {
            return Err(format!("accessor {index}: unsupported {ty}/{ct}"));
        }
        let view_index = acc
            .get("bufferView")
            .and_then(Val::usize)
            .ok_or_else(|| format!("accessor {index}: sparse/no view unsupported"))?;
        let view = self
            .json
            .get("bufferViews")
            .and_then(|v| v.idx(view_index))
            .ok_or_else(|| format!("missing bufferView {view_index}"))?;
        let view_off = view.get("byteOffset").and_then(Val::usize).unwrap_or(0);
        let stride = view
            .get("byteStride")
            .and_then(Val::usize)
            .unwrap_or(lanes * csize);
        let acc_off = acc.get("byteOffset").and_then(Val::usize).unwrap_or(0);
        let base = view_off + acc_off;
        let floats=count.checked_mul(lanes).ok_or("accessor size overflow")?;
        let end=if count==0{base}else{base.checked_add((count-1).checked_mul(stride).ok_or("accessor stride overflow")?).and_then(|n|n.checked_add(lanes*csize)).ok_or("accessor range overflow")?};
        if floats>32*1024*1024||end>self.bin.len()||stride<lanes*csize{return Err("accessor exceeds source or128MiB decoded budget".into())}
        let mut out = Vec::with_capacity(floats);
        // `end` was checked against the buffer above: every element is in range.
        for i in 0..count {
            let elem = base + i * stride;
            for lane in 0..lanes {
                let at = elem + lane * csize;
                let bytes = &self.bin[at..at + csize];
                let v = match ct {
                    5126 => f32::from_le_bytes(bytes.try_into().unwrap()),
                    5121 => {
                        let u = bytes[0] as f32;
                        if normalized {
                            u / 255.0
                        } else {
                            u
                        }
                    }
                    5123 => {
                        let u = u16::from_le_bytes(bytes.try_into().unwrap()) as f32;
                        if normalized {
                            u / 65535.0
                        } else {
                            u
                        }
                    }
                    5125 => u32::from_le_bytes(bytes.try_into().unwrap()) as f32,
                    5120 => bytes[0] as i8 as f32,
                    5122 => i16::from_le_bytes(bytes.try_into().unwrap()) as f32,
                    _ => unreachable!(),
                };
                out.push(v);
            }
        }
        Ok((out, lanes))
    }
}

/// The size a joint was bound at, read back out of its inverse bind: the
/// inverse of a bind matrix scales by exactly the reciprocal of the bind
/// scale, so this recovers the authored size without a second copy of it.
/// Averaged over the three columns, which for any sane rig agree.
fn bind_scale(inverse_bind: &Mat4f) -> f32 {
    let size = linear_size(inverse_bind);
    if size > 1.0e-9 { 1.0 / size } else { 1.0 }
}

/// The size of a matrix' linear part, averaged over its three columns.
fn linear_size(m: &Mat4f) -> f32 {
    let column = |c: usize| {
        let v = &m.v;
        (v[c * 4] * v[c * 4] + v[c * 4 + 1] * v[c * 4 + 1] + v[c * 4 + 2] * v[c * 4 + 2]).sqrt()
    };
    (column(0) + column(1) + column(2)) / 3.0
}

/// The turn in a matrix' linear part, with any size divided out first so a
/// scaled bone cannot leak its size into the quaternion. A degenerate column
/// answers "no turn" rather than a NaN.
fn quat_of_linear(m: &Mat4f) -> Quat {
    let column = |c: usize| {
        let v = &m.v;
        (v[c * 4] * v[c * 4] + v[c * 4 + 1] * v[c * 4 + 1] + v[c * 4 + 2] * v[c * 4 + 2]).sqrt()
    };
    let (sx, sy, sz) = (column(0), column(1), column(2));
    if !(sx > 1.0e-9 && sy > 1.0e-9 && sz > 1.0e-9) {
        return Quat::default();
    }
    let r = |c: usize, row: usize, s: f32| m.v[c * 4 + row] / s;
    let (m00, m10, m20) = (r(0, 0, sx), r(0, 1, sx), r(0, 2, sx));
    let (m01, m11, m21) = (r(1, 0, sy), r(1, 1, sy), r(1, 2, sy));
    let (m02, m12, m22) = (r(2, 0, sz), r(2, 1, sz), r(2, 2, sz));
    let trace = m00 + m11 + m22;
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        Quat { x: (m21 - m12) / s, y: (m02 - m20) / s, z: (m10 - m01) / s, w: 0.25 * s }
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        Quat { x: 0.25 * s, y: (m01 + m10) / s, z: (m02 + m20) / s, w: (m21 - m12) / s }
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        Quat { x: (m01 + m10) / s, y: 0.25 * s, z: (m12 + m21) / s, w: (m02 - m20) / s }
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        Quat { x: (m02 + m20) / s, y: (m12 + m21) / s, z: 0.25 * s, w: (m10 - m01) / s }
    };
    let length = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
    if length > 1.0e-9 {
        Quat { x: q.x / length, y: q.y / length, z: q.z / length, w: q.w / length }
    } else {
        Quat::default()
    }
}

/// `m` with its rotation and translation kept and its linear size replaced by
/// `scale`. A degenerate column leaves the matrix alone rather than dividing
/// by zero.
fn with_linear_scale(m: &Mat4f, scale: f32) -> Mat4f {
    let mut out = *m;
    for c in 0..3 {
        let v = &m.v;
        let length =
            (v[c * 4] * v[c * 4] + v[c * 4 + 1] * v[c * 4 + 1] + v[c * 4 + 2] * v[c * 4 + 2]).sqrt();
        if !(length > 1.0e-9) {
            return *m;
        }
        let factor = scale / length;
        out.v[c * 4] = v[c * 4] * factor;
        out.v[c * 4 + 1] = v[c * 4 + 1] * factor;
        out.v[c * 4 + 2] = v[c * 4 + 2] * factor;
    }
    out
}

// ------------------------------------------------------------------ parse

fn ragdoll_vec3(value: Option<&Val>) -> Option<Vec3f> {
    let value = value?;
    let out = Vec3f {
        x: value.idx(0).and_then(Val::f64)? as f32,
        y: value.idx(1).and_then(Val::f64)? as f32,
        z: value.idx(2).and_then(Val::f64)? as f32,
    };
    out.x.is_finite().then_some(())?;
    out.y.is_finite().then_some(())?;
    out.z.is_finite().then_some(())?;
    Some(out)
}

fn parse_ragdoll(
    node_vals: &[Val],
    nodes: &[Node],
    joint_nodes: &[usize],
) -> Result<Option<RagdollRig>, String> {
    struct Raw {
        connection: String,
        parent_connection: Option<String>,
        root: bool,
        node: usize,
        collider: RagdollCollider,
        mass_fraction: f32,
        cone_angle: f32,
        twist_min: f32,
        twist_max: f32,
    }

    let mut raw = Vec::new();
    for (node, value) in node_vals.iter().enumerate() {
        let Some(extras) = value.get("extras") else { continue };
        if extras.get("kind").and_then(Val::str) != Some("ragdoll_body") {
            continue;
        }
        if !joint_nodes.contains(&node) {
            return Err(format!("ragdoll node {node} is not in the skin"));
        }
        let connection = extras
            .get("connection")
            .and_then(Val::str)
            .filter(|value| !value.is_empty())
            .ok_or("ragdoll body missing connection")?
            .to_string();
        if raw.iter().any(|body: &Raw| body.connection == connection) {
            return Err(format!("duplicate ragdoll connection {connection}"));
        }
        let root = matches!(extras.get("root"), Some(Val::Bool(true)));
        let parent_connection = extras
            .get("parent_connection")
            .and_then(Val::str)
            .map(str::to_string);
        let positive = |name: &str| -> Result<f32, String> {
            let value = extras.get(name).and_then(Val::f64).unwrap_or(0.0) as f32;
            if value.is_finite() && value > 0.0 {
                Ok(value)
            } else {
                Err(format!("ragdoll {connection} has invalid {name}"))
            }
        };
        let collider = match extras.get("shape").and_then(Val::str) {
            Some("capsule") => RagdollCollider::Capsule {
                point_a: ragdoll_vec3(extras.get("point_a"))
                    .ok_or_else(|| format!("ragdoll {connection} has invalid point_a"))?,
                point_b: ragdoll_vec3(extras.get("point_b"))
                    .ok_or_else(|| format!("ragdoll {connection} has invalid point_b"))?,
                radius: positive("radius")?,
            },
            Some("sphere") => RagdollCollider::Sphere {
                center: ragdoll_vec3(extras.get("position"))
                    .ok_or_else(|| format!("ragdoll {connection} has invalid position"))?,
                radius: positive("radius")?,
            },
            Some("box") => RagdollCollider::Box {
                center: ragdoll_vec3(extras.get("position"))
                    .ok_or_else(|| format!("ragdoll {connection} has invalid position"))?,
                half_extents: {
                    let half = ragdoll_vec3(extras.get("half_extents"))
                        .ok_or_else(|| format!("ragdoll {connection} has invalid half_extents"))?;
                    if half.x <= 0.0 || half.y <= 0.0 || half.z <= 0.0 {
                        return Err(format!("ragdoll {connection} has non-positive half_extents"));
                    }
                    half
                },
            },
            Some(other) => return Err(format!("ragdoll {connection} has unknown shape {other}")),
            None => return Err(format!("ragdoll {connection} is missing shape")),
        };
        let mass_fraction = positive("mass_fraction")?;
        let (cone_angle, twist_min, twist_max) = if root {
            (0.0, 0.0, 0.0)
        } else {
            let cone = positive("cone_angle")?;
            let lower = extras.get("twist_min").and_then(Val::f64).unwrap_or(f64::NAN) as f32;
            let upper = extras.get("twist_max").and_then(Val::f64).unwrap_or(f64::NAN) as f32;
            if !cone.is_finite()
                || cone > std::f32::consts::PI
                || !lower.is_finite()
                || !upper.is_finite()
                || lower > upper
            {
                return Err(format!("ragdoll {connection} has invalid joint limits"));
            }
            (cone, lower, upper)
        };
        raw.push(Raw {
            connection,
            parent_connection,
            root,
            node,
            collider,
            mass_fraction,
            cone_angle,
            twist_min,
            twist_max,
        });
    }
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.iter().filter(|body| body.root).count() != 1 {
        return Err("ragdoll rig must have exactly one root".into());
    }

    // Active mesh palettes were checked by the loader before reaching this
    // rig. Unreferenced skin definitions do not constrain the active rig.

    let mut bodies = Vec::with_capacity(raw.len());
    for body in &raw {
        if body.root != body.parent_connection.is_none() {
            return Err(format!(
                "ragdoll {} root/parent declaration is inconsistent",
                body.connection
            ));
        }
        let parent = body
            .parent_connection
            .as_deref()
            .map(|parent| {
                raw.iter()
                    .position(|candidate| candidate.connection == parent)
                    .ok_or_else(|| format!("ragdoll {} has unresolved parent {parent}", body.connection))
            })
            .transpose()?;

        // The declared graph must match the skeleton graph after skipping
        // ordinary socket/group nodes. This makes it impossible for metadata
        // to attach an arm constraint to the wrong physical body.
        let mut ancestor = nodes[body.node].parent;
        let mut actual_parent = None;
        for _ in 0..nodes.len() {
            let Some(node) = ancestor else { break };
            if let Some(index) = raw.iter().position(|candidate| candidate.node == node) {
                actual_parent = Some(index);
                break;
            }
            ancestor = nodes[node].parent;
        }
        if actual_parent != parent {
            return Err(format!("ragdoll {} parent does not match skeleton", body.connection));
        }
        bodies.push(RagdollBody {
            connection: body.connection.clone(),
            node: body.node,
            parent,
            collider: body.collider.clone(),
            mass_fraction: body.mass_fraction,
            cone_angle: body.cone_angle,
            twist_min: body.twist_min,
            twist_max: body.twist_max,
        });
    }
    // Parent chains must terminate at the one root rather than cycle.
    for start in 0..bodies.len() {
        let mut at = Some(start);
        for depth in 0..=bodies.len() {
            let Some(index) = at else { break };
            if depth == bodies.len() {
                return Err("ragdoll parent graph contains a cycle".into());
            }
            at = bodies[index].parent;
        }
    }
    Ok(Some(RagdollRig { bodies }))
}

impl SkinnedModel {
    pub fn parse_glb(bytes: &[u8]) -> Result<SkinnedModel, String> {
        Self::parse_glb_inner(bytes, false)
    }

    /// Admit newly generated content using the runtime's actual CPU parser,
    /// but reject malformed influences instead of silently repairing them.
    /// Legacy pack loading retains its existing permissive normalization.
    pub fn parse_glb_validated(bytes: &[u8]) -> Result<SkinnedModel, String> {
        Self::parse_glb_inner(bytes, true)
    }

    /// Worker-only generated-content admission. Bake each primitive's opaque
    /// base color and image into one bounded atlas before packing skin UVs.
    /// The legacy pack parser retains its externally supplied atlas contract.
    pub fn parse_glb_atlased(bytes: &[u8]) -> Result<(Self, makepad_draw::ImageBuffer), String> {
        let mut model = Self::parse_glb_validated(bytes)?;
        // Material factors are baked into this path's atlas.
        for vertex in &mut model.vertices {vertex.color=[1.0;4];}
        let loaded = makepad_gltf::load_gltf_from_bytes(bytes, None).map_err(|e| e.to_string())?;
        let doc = &loaded.document;
        struct Tile { image: makepad_draw::ImageBuffer, textured: bool, x: usize, y: usize }
        let mut sources = Vec::new();
        let mut images = std::collections::HashMap::new();
        let mut inventory = crate::material_surface::ImageBudget::default();
        let geometry = (model.vertices.len() * SKIN_GPU_VERTEX_FLOATS + model.indices.len()) * 4;
        inventory.fixed = geometry;
        let mut material_tiles = std::collections::BTreeMap::new();
        let mut ranges = Vec::new();
        let budget = 64usize * 1024 * 1024;
        let mut start = 0usize;
        let (raw_json,_)=crate::asset_morph::chunks(bytes)?;let active=crate::asset_morph::active_nodes(&raw_json)?;
        for (_,node) in doc.nodes_slice().iter().enumerate().filter(|(i,node)| active[*i]&&node.skin.is_some()&&node.mesh.is_some()) {
            let mesh = doc.meshes_slice().get(node.mesh.ok_or("skin node has no mesh")?).ok_or("bad skin mesh")?;
            for prim in &mesh.primitives {
                if prim.attributes.contains_key("COLOR_0") { return Err("generated skin vertex colors require material baking before export".into()); }
                let count = doc.accessors_slice().get(*prim.attributes.get("POSITION").ok_or("skin has no positions")?).ok_or("bad skin position accessor")?.count;
                let tile = if let Some(&tile) = material_tiles.get(&prim.material) { tile } else {
                    if sources.len() >= 512 { return Err("generated skin exceeds 512 material atlas tiles".into()); }
                    let material = prim.material.and_then(|m| doc.materials_slice().get(m));
                    if prim.material.is_some() && material.is_none() { return Err("bad skin material".into()); }
                    if material.and_then(|m| m.alpha_mode.as_deref()).is_some_and(|mode| mode != "OPAQUE") {
                        return Err("generated skin atlas supports opaque materials only".into());
                    }
                    let pbr = material.and_then(|m| m.pbr_metallic_roughness.as_ref());
                    let factor = pbr.and_then(|p| p.base_color_factor).unwrap_or([1.0; 4]);
                    if factor.iter().any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0) || factor[3] != 1.0 {
                        return Err("generated skin requires finite opaque material color".into());
                    }
                    let texture = pbr.and_then(|p| p.base_color_texture.as_ref());
                    let source = if let Some(texture) = texture {
                        if texture.tex_coord.unwrap_or(0) != 0 { return Err("generated skin atlas requires TEXCOORD_0".into()); }
                        let tex = doc.textures_slice().get(texture.index).ok_or("bad skin texture")?;
                        let image_index = tex.source.ok_or("skin texture has no image")?;
                        let image = doc.images_slice().get(image_index).ok_or("bad skin image")?;
                        if image.uri.as_deref().is_some_and(|uri| !uri.starts_with("data:")) { return Err("generated skin images must be embedded".into()); }
                        let data = match images.entry(image_index) {
                            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                            std::collections::hash_map::Entry::Vacant(e) => e.insert(makepad_gltf::load_image_bytes(&loaded, image_index).map_err(|e| e.to_string())?),
                        };
                        inventory.pixels(data, 2048)?;
                        Some(image_index)
                    } else {
                        inventory.fixed += 4;
                        None
                    };
                    let index = sources.len();
                    sources.push((source, factor));
                    material_tiles.insert(prim.material, index); index
                };
                let end = start.checked_add(count).ok_or("skin vertex range overflow")?;
                if end > model.vertices.len() { return Err("skin material vertex ranges disagree with parser".into()); }
                ranges.push((start, end, tile)); start = end;
            }
        }
        if start != model.vertices.len() { return Err("skin material vertex count mismatch".into()); }
        let level = inventory.level(budget);
        let mut remaining = budget.saturating_sub(geometry);
        let mut tiles = Vec::with_capacity(sources.len());
        for (source, factor) in sources {
            let mut image = if let Some(index) = source {
                crate::renderer::decode_pixels_within(&images[&index], 2048, level, remaining)?
            } else {
                let mut image = makepad_draw::ImageBuffer::default();
                image.width = 1; image.height = 1; image.data = vec![0xffff_ffff]; image
            };
            remaining = remaining.saturating_sub(image.data.len() * 4);
            for pixel in &mut image.data {
                if *pixel >> 24 != 255 { return Err("generated skin atlas requires opaque image pixels".into()); }
                let mut out = 0xff00_0000;
                // ImageBuffer uses BGRA words; factors are linear RGB.
                for (shift, factor) in [(16, factor[0]), (8, factor[1]), (0, factor[2])] {
                    let encoded = ((*pixel >> shift) & 255) as f32 / 255.0;
                    let linear = if encoded <= 0.04045 { encoded / 12.92 } else { ((encoded + 0.055) / 1.055).powf(2.4) };
                    let tinted = linear * factor;
                    let encoded = if tinted <= 0.0031308 { tinted * 12.92 } else { 1.055 * tinted.powf(1.0 / 2.4) - 0.055 };
                    out |= ((encoded.clamp(0.0, 1.0) * 255.0).round() as u32) << shift;
                }
                *pixel = out;
            }
            let textured = source.is_some() && (image.width > 1 || image.height > 1);
            tiles.push(Tile { image, textured, x: 0, y: 0 });
        }
        drop(images);
        // Portable generated GLBs already carry one shared material atlas.
        // Preserve its exact UVs and image instead of packing a second border
        // around a full atlas or duplicating it for every primitive.
        if tiles.len() == 1 {
            model.rest_hash_cache = std::sync::OnceLock::new();
            return Ok((model, tiles.remove(0).image));
        }
        for &(start, end, tile) in &ranges {
                if tiles[tile].textured && model.vertices[start..end].iter().any(|vertex| vertex.uv.iter().any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0)) {
                    return Err("generated textured skin UVs outside 0..1 require tiled atlas export".into());
                }
        }
        let (mut x, mut y, mut row_height, mut width) = (0usize, 0usize, 0usize, 0usize);
        for tile in &mut tiles {
            let (w, h) = (tile.image.width + 2, tile.image.height + 2);
            if x + w > 4096 { x = 0; y += row_height; row_height = 0; }
            if y + h > 4096 { return Err("generated skin exceeds 4096 square material atlas budget".into()); }
            tile.x = x + 1; tile.y = y + 1;
            x += w; row_height = row_height.max(h); width = width.max(x);
        }
        let mut atlas = makepad_draw::ImageBuffer::default();
        atlas.width = width.max(1); atlas.height = (y + row_height).max(1);
        atlas.data = vec![0xffff_ffff; atlas.width * atlas.height];
        for tile in &tiles {
            for dy in 0..tile.image.height + 2 {
                for dx in 0..tile.image.width + 2 {
                    let sx = dx.saturating_sub(1).min(tile.image.width - 1);
                    let sy = dy.saturating_sub(1).min(tile.image.height - 1);
                    atlas.data[(tile.y + dy - 1) * atlas.width + tile.x + dx - 1] = tile.image.data[sy * tile.image.width + sx];
                }
            }
        }
        for (start, end, tile) in ranges {
            let tile = &tiles[tile];
            for vertex in &mut model.vertices[start..end] {
                let uv = if tile.textured { vertex.uv } else { [0.5, 0.5] };
                vertex.uv = [(tile.x as f32 + 0.5 + uv[0] * tile.image.width.saturating_sub(1) as f32) / atlas.width as f32,
                    (tile.y as f32 + 0.5 + uv[1] * tile.image.height.saturating_sub(1) as f32) / atlas.height as f32];
            }
        }
        model.rest_hash_cache = std::sync::OnceLock::new();
        Ok((model, atlas))
    }

    fn parse_glb_inner(bytes: &[u8], strict: bool) -> Result<SkinnedModel, String> {
        if bytes.len() < 12 || &bytes[0..4] != b"glTF" {
            return Err("not a GLB (magic mismatch)".into());
        }
        let mut json_chunk: Option<&[u8]> = None;
        let mut bin_chunk: &[u8] = &[];
        let mut at = 12;
        while at + 8 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            let kind = &bytes[at + 4..at + 8];
            let data = bytes
                .get(at + 8..at + 8 + len)
                .ok_or("GLB chunk out of range")?;
            match kind {
                b"JSON" => json_chunk = Some(data),
                b"BIN\0" => bin_chunk = data,
                _ => {}
            }
            at += 8 + len + (4 - len % 4) % 4;
        }
        let json = JsonParser::parse(json_chunk.ok_or("GLB has no JSON chunk")?)?;
        let acc = Accessors {
            json: &json,
            bin: bin_chunk,
        };

        // Nodes: rest TRS now, parents in a second pass over children lists.
        let node_vals = json.get("nodes").map(|n| n.arr()).unwrap_or(&[]);
        let has_soft_body=node_vals.iter().any(|node|node.get("extras").and_then(|v|v.get(makepad_gltf::SOFT_BODY_EXTRAS_KEY)).is_some());
        // Optional executable metadata never inherits the legacy permissive
        // skeleton repair path. Invalid soft assets fail as a whole.
        let strict=strict||has_soft_body;
        let active_nodes=crate::asset_morph::active_nodes(&json)?;
        let mut nodes: Vec<Node> = node_vals
            .iter()
            .map(|n| {
                let mut rest = NodeTrs::default();
                if let Some(t) = n.get("translation") {
                    rest.t = Vec3f {
                        x: t.idx(0).and_then(Val::f64).unwrap_or(0.0) as f32,
                        y: t.idx(1).and_then(Val::f64).unwrap_or(0.0) as f32,
                        z: t.idx(2).and_then(Val::f64).unwrap_or(0.0) as f32,
                    };
                }
                if let Some(r) = n.get("rotation") {
                    rest.r = Quat {
                        x: r.idx(0).and_then(Val::f64).unwrap_or(0.0) as f32,
                        y: r.idx(1).and_then(Val::f64).unwrap_or(0.0) as f32,
                        z: r.idx(2).and_then(Val::f64).unwrap_or(0.0) as f32,
                        w: r.idx(3).and_then(Val::f64).unwrap_or(1.0) as f32,
                    };
                }
                if let Some(s) = n.get("scale") {
                    rest.s = Vec3f {
                        x: s.idx(0).and_then(Val::f64).unwrap_or(1.0) as f32,
                        y: s.idx(1).and_then(Val::f64).unwrap_or(1.0) as f32,
                        z: s.idx(2).and_then(Val::f64).unwrap_or(1.0) as f32,
                    };
                }
                Node {
                    name: n.get("name").and_then(Val::str).unwrap_or("").to_string(),
                    parent: None,
                    rest,
                }
            })
            .collect();
        for (parent_index, n) in node_vals.iter().enumerate() {
            if let Some(children) = n.get("children") {
                for c in children.arr() {
                    if let Some(ci) = c.usize() {
                        if strict && (ci >= nodes.len() || nodes[ci].parent.is_some()) {
                            return Err("invalid or multiply parented skeleton node".into());
                        }
                        if ci < nodes.len() {
                            nodes[ci].parent = Some(parent_index);
                        }
                    }
                }
            }
        }
        if strict {
            for (i, node) in nodes.iter().enumerate() {
                if ![node.rest.t.x, node.rest.t.y, node.rest.t.z, node.rest.r.x,
                    node.rest.r.y, node.rest.r.z, node.rest.r.w, node.rest.s.x,
                    node.rest.s.y, node.rest.s.z].iter().all(|n| n.is_finite()) {
                    return Err(format!("node {i}: non-finite rest transform"));
                }
                let mut parent = node.parent;
                for _ in 0..nodes.len() {
                    let Some(p) = parent else { break; };
                    if p == i { return Err("cyclic skeleton hierarchy".into()); }
                    parent = nodes[p].parent;
                }
                if parent.is_some() { return Err("cyclic skeleton hierarchy".into()); }
            }
        }

        // A single runtime palette can serve several glTF skin records when
        // their joint order and decoded inverse binds are identical. Normal
        // library characters export separate body/head skins this way.
        let mut active_skins=std::collections::BTreeSet::new();
        for (i,node) in node_vals.iter().enumerate().filter(|(i,node)|active_nodes[*i]&&(node.get("mesh").is_some()||node.get("extensions").and_then(|e|e.get("MSFT_lod")).is_some())) {
            let Some(skin)=node.get("skin") else{continue};
            let index=skin.f64().filter(|v|v.is_finite()&&*v>=0.&&v.fract()==0.&&*v<=usize::MAX as f64)
                .ok_or_else(||format!("node {i}: invalid skin index"))? as usize;
            active_skins.insert(index);
        }
        let primary_skin=*active_skins.first().ok_or("no active skinned mesh in GLB")?;
        let read_palette=|index:usize|->Result<(Vec<usize>,Vec<Mat4f>),String>{
            let skin=json.get("skins").and_then(|s|s.idx(index)).ok_or("skin index outside definitions")?;
            let entries=skin.get("joints").map(Val::arr).unwrap_or(&[]);
            let joint_nodes=entries.iter().map(|joint|joint.f64()
                .filter(|v|v.is_finite()&&*v>=0.&&v.fract()==0.&&*v<nodes.len() as f64)
                .map(|v|v as usize).ok_or("skin joint references a missing node".to_string()))
                .collect::<Result<Vec<_>,_>>()?;
            if joint_nodes.is_empty(){return Err("skin has no joints".into());}
            if strict&&joint_nodes.iter().collect::<std::collections::BTreeSet<_>>().len()!=joint_nodes.len(){return Err("skin repeats a joint node".into());}
            let inverse_bind=match skin.get("inverseBindMatrices") {
                Some(index)=>{
                    let index=index.f64().filter(|v|v.is_finite()&&*v>=0.&&v.fract()==0.&&*v<=usize::MAX as f64).ok_or("invalid inverse bind accessor index")? as usize;
                    let(floats,lanes)=acc.read_f32(index)?;
                    if lanes!=16||floats.len()!=joint_nodes.len()*16||floats.iter().any(|v|!v.is_finite()){return Err("invalid inverse bind matrices".into());}
                    floats.chunks_exact(16).map(|c|Mat4f{v:c.try_into().unwrap()}).collect()
                }
                None=>vec![Mat4f::identity();joint_nodes.len()],
            };
            Ok((joint_nodes,inverse_bind))
        };
        let(joint_nodes,inverse_bind)=read_palette(primary_skin)?;
        for index in active_skins.into_iter().filter(|index|*index!=primary_skin){
            let(joints,binds)=read_palette(index)?;
            if joints!=joint_nodes||binds.len()!=inverse_bind.len()||binds.iter().zip(&inverse_bind).any(|(a,b)|a.v!=b.v){
                return Err(format!("active skin {index} has a different joint palette from skin {primary_skin}"));
            }
        }
        let ragdoll = parse_ragdoll(node_vals, &nodes, &joint_nodes)?;
        let soft_body=if has_soft_body {
            if ragdoll.is_some(){return Err("a skin cannot combine rigid ragdoll and soft-body ownership".into());}
            for (index,node) in node_vals.iter().enumerate(){
                if node.get("extras").and_then(|v|v.get(makepad_gltf::SOFT_BODY_EXTRAS_KEY)).is_some()
                    && (!active_nodes[index]||node.get("skin").and_then(Val::usize)!=Some(primary_skin)) {
                    return Err("soft-body metadata must belong to the active skin node".into());
                }
            }
            makepad_gltf::parse_soft_body_metadata_json(json_chunk.unwrap(),joint_nodes.len())?.map(std::sync::Arc::new)
        }else{None};

        // All active skinned mesh primitives share the validated palette.
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut skipped_unskinned = 0;
        let mut primitives=Vec::new();
        let mut mesh_node = 0;
        for (node_index, n) in node_vals.iter().enumerate() {
            if !active_nodes[node_index]{continue}
            // Keep the same mesh frame even when this LOD owner draws nothing.
            if n.get("skin").is_some() && (n.get("mesh").is_some() || n.get("extensions").and_then(|e|e.get("MSFT_lod")).is_some()) { mesh_node = node_index; }
            let (Some(mesh_index), Some(_)) =
                (n.get("mesh").and_then(Val::usize), n.get("skin"))
            else {
                continue;
            };
            mesh_node = node_index;
            let mesh = json
                .get("meshes")
                .and_then(|m| m.idx(mesh_index))
                .ok_or("bad mesh index")?;
            for prim in mesh.get("primitives").map(|p| p.arr()).unwrap_or(&[]) {
                let attrs = prim.get("attributes").ok_or("primitive without attributes")?;
                let Some(joints_acc) = attrs.get("JOINTS_0").and_then(Val::usize) else {
                    if strict { return Err("skinned primitive lacks JOINTS_0".into()); }
                    skipped_unskinned += 1;
                    continue;
                };
                let pos_acc = attrs
                    .get("POSITION")
                    .and_then(Val::usize)
                    .ok_or("primitive without POSITION")?;
                let (pos, pos_lanes) = acc.read_f32(pos_acc)?;
                let normal = attrs
                    .get("NORMAL")
                    .and_then(Val::usize)
                    .map(|a| acc.read_f32(a))
                    .transpose()?
                    .map(|(v, _)| v);
                let uv = attrs
                    .get("TEXCOORD_0")
                    .and_then(Val::usize)
                    .map(|a| acc.read_f32(a))
                    .transpose()?
                    .map(|(v, _)| v);
                let (joints, joint_lanes) = acc.read_f32(joints_acc)?;
                if strict {
                    let weight_acc = attrs.get("WEIGHTS_0").and_then(Val::usize)
                        .ok_or("skinned primitive lacks WEIGHTS_0")?;
                    let (weights, weight_lanes) = acc.read_f32(weight_acc)?;
                    let count = pos.len() / 3;
                    if pos_lanes != 3 || joint_lanes != 4 || weight_lanes != 4
                        || joints.len() != count * 4 || weights.len() != count * 4 {
                        return Err("inconsistent skin accessor shape/count".into());
                    }
                    if pos.iter().any(|n| !n.is_finite()) || normal.as_ref().is_some_and(|v| v.iter().any(|n| !n.is_finite()))
                        || uv.as_ref().is_some_and(|v| v.iter().any(|n| !n.is_finite())) {
                        return Err("non-finite skinned vertex attribute".into());
                    }
                    for (i, (js, ws)) in joints.chunks_exact(4).zip(weights.chunks_exact(4)).enumerate() {
                        if js.iter().any(|j| !j.is_finite() || *j < 0.0 || j.fract() != 0.0 || *j >= joint_nodes.len() as f32 || *j > u16::MAX as f32) {
                            return Err(format!("vertex {i}: joint index outside skin"));
                        }
                        // Permit normalized integer accessor quantization, not
                        // missing/NaN/negative/zero-sum or arbitrary weights.
                        let sum: f32 = ws.iter().sum();
                        if ws.iter().any(|w| !w.is_finite() || !(0.0..=1.0).contains(w))
                            || !sum.is_finite() || (sum - 1.0).abs() > 0.02 {
                            return Err(format!("vertex {i}: skin weights must be finite, nonnegative and normalized"));
                        }
                    }
                }
                let weights = attrs
                    .get("WEIGHTS_0")
                    .and_then(Val::usize)
                    .map(|a| acc.read_f32(a))
                    .transpose()?
                    .map(|(v, _)| v);
                let base = vertices.len() as u32;
                let index_start=indices.len();
                let vertex_colors=attrs.get("COLOR_0").and_then(Val::usize).map(|i|acc.read_f32(i)).transpose()?;
                let material_index=prim.get("material").and_then(Val::usize);
                let factor=material_index.and_then(|i|json.get("materials")?.idx(i)?.get("pbrMetallicRoughness")?.get("baseColorFactor"));
                let count = pos.len() / 3;
                for i in 0..count {
                    let g = |src: &Option<Vec<f32>>, lanes: usize, lane: usize, dflt: f32| {
                        src.as_ref()
                            .and_then(|v| v.get(i * lanes + lane).copied())
                            .unwrap_or(dflt)
                    };
                    let mut w = [
                        g(&weights, 4, 0, 1.0),
                        g(&weights, 4, 1, 0.0),
                        g(&weights, 4, 2, 0.0),
                        g(&weights, 4, 3, 0.0),
                    ];
                    let total = w[0] + w[1] + w[2] + w[3];
                    if total > 0.0 {
                        for wv in w.iter_mut() {
                            *wv /= total;
                        }
                    }
                    let color=std::array::from_fn(|lane| {
                        let vertex=vertex_colors.as_ref().and_then(|(v,lanes)|(lane<*lanes).then(||v.get(i*lanes+lane).copied()).flatten()).unwrap_or(1.0);
                        vertex*if lane<3{factor.and_then(|f|f.idx(lane)).and_then(Val::f64).unwrap_or(1.0)as f32}else{1.0}
                    });
                    vertices.push(SkinVertex {
                        color,
                        pos: Vec3f {
                            x: pos[i * 3],
                            y: pos[i * 3 + 1],
                            z: pos[i * 3 + 2],
                        },
                        normal: Vec3f {
                            x: g(&normal, 3, 0, 0.0),
                            y: g(&normal, 3, 1, 1.0),
                            z: g(&normal, 3, 2, 0.0),
                        },
                        uv: [g(&uv, 2, 0, 0.0), g(&uv, 2, 1, 0.0)],
                        joints: [
                            joints[i * 4] as u16,
                            joints[i * 4 + 1] as u16,
                            joints[i * 4 + 2] as u16,
                            joints[i * 4 + 3] as u16,
                        ],
                        weights: w,
                    });
                }
                if let Some(idx_acc) = prim.get("indices").and_then(Val::usize) {
                    let (idx, _) = acc.read_f32(idx_acc)?;
                    if strict && (idx.len() % 3 != 0 || idx.iter().any(|i| !i.is_finite() || *i < 0.0
                        || i.fract() != 0.0 || *i >= count as f32)) {
                        return Err("invalid skinned triangle indices".into());
                    }
                    indices.extend(idx.iter().map(|v| base + *v as u32));
                } else {
                    indices.extend((0..count as u32).map(|i| base + i));
                }
                primitives.push(SkinPrimitive{vertices:base as usize..vertices.len(),indices:index_start..indices.len(),material:material_index});
            }
        }
        if vertices.is_empty() {
            let empty_lod=node_vals.iter().enumerate().any(|(i,n)| active_nodes[i] && n.get("skin").is_some()
                && n.get("mesh").is_none() && n.get("extensions").and_then(|e|e.get("MSFT_lod")).is_some());
            if !empty_lod || node_vals.iter().enumerate().any(|(i,n)| active_nodes[i] && n.get("skin").is_some() && n.get("mesh").is_some()) {
                return Err("no skinned primitives found".into());
            }
        }

        // Animations.
        let mut clips = Vec::new();
        for (clip_index, a) in json
            .get("animations")
            .map(|a| a.arr())
            .unwrap_or(&[])
            .iter()
            .enumerate()
        {
            let name = a
                .get("name")
                .and_then(Val::str)
                .map(str::to_string)
                .unwrap_or(format!("clip_{clip_index}"));
            let samplers = a.get("samplers").map(|s| s.arr()).unwrap_or(&[]);
            let mut channels = Vec::new();
            let mut duration = 0.0f32;
            let mut has_morph_channels=false;
            for ch in a.get("channels").map(|c| c.arr()).unwrap_or(&[]) {
                let Some(sampler) = ch.get("sampler").and_then(Val::usize) else {
                    continue;
                };
                let Some(target) = ch.get("target") else { continue };
                let Some(node) = target.get("node").and_then(Val::usize) else {
                    continue;
                };
                if target.get("path").and_then(Val::str)==Some("weights"){
                    let input=samplers.get(sampler).and_then(|s|s.get("input")).and_then(Val::usize).ok_or("morph animation times")?;
                    let(times,lanes)=acc.read_f32(input)?;if lanes!=1||times.is_empty()||times.iter().any(|v|!v.is_finite()||*v<0.0){return Err("invalid morph animation times".into())}
                    duration=duration.max(*times.last().unwrap());has_morph_channels=true;continue;
                }
                let path = match target.get("path").and_then(Val::str) {
                    Some("translation") => ChannelPath::Translation,
                    Some("rotation") => ChannelPath::Rotation,
                    Some("scale") => ChannelPath::Scale,
                    _ => continue, // weights (morph targets) unsupported
                };
                let Some(s) = samplers.get(sampler) else { continue };
                let Some(input) = s.get("input").and_then(Val::usize) else {
                    continue;
                };
                let Some(output) = s.get("output").and_then(Val::usize) else {
                    continue;
                };
                let (times, _) = acc.read_f32(input)?;
                let (values, lanes) = acc.read_f32(output)?;
                if strict {
                    let expected_lanes = match path { ChannelPath::Rotation => 4, _ => 3 };
                    let interpolation = s.get("interpolation").and_then(Val::str).unwrap_or("LINEAR");
                    if node >= nodes.len() || times.is_empty() || lanes != expected_lanes
                        || values.len() != times.len() * lanes
                        || times.iter().any(|t| !t.is_finite() || *t < 0.0)
                        || times.windows(2).any(|t| t[1] <= t[0])
                        || values.iter().any(|v| !v.is_finite())
                        || !matches!(interpolation, "LINEAR" | "STEP") {
                        return Err(format!("clip {name}: invalid or unsupported animation channel"));
                    }
                }
                if let Some(last) = times.last() {
                    duration = duration.max(*last);
                }
                channels.push(Channel {
                    step:s.get("interpolation").and_then(Val::str)==Some("STEP"),
                    node,
                    path,
                    times,
                    values,
                });
            }
            if strict && channels.is_empty() && !has_morph_channels {
                return Err(format!("clip {name}: no runtime-supported animation channels"));
            }
            clips.push(AnimClip {
                name,
                duration: duration.max(1.0e-4),
                channels,
            });
        }

        // Bind position of each joint in mesh space (the point its IBM maps
        // to the joint origin) + the farthest vertex it influences.
        let mut joint_bounds: Vec<(Vec3f, f32)> = inverse_bind
            .iter()
            .map(|ibm| {
                let inv = ibm.invert();
                (Vec3f { x: inv.v[12], y: inv.v[13], z: inv.v[14] }, 0.0f32)
            })
            .collect();
        for v in &vertices {
            for k in 0..4 {
                if v.weights[k] == 0.0 {
                    continue;
                }
                let Some(jb) = joint_bounds.get_mut(v.joints[k] as usize) else {
                    continue;
                };
                let (dx, dy, dz) = (v.pos.x - jb.0.x, v.pos.y - jb.0.y, v.pos.z - jb.0.z);
                jb.1 = jb.1.max((dx * dx + dy * dy + dz * dz).sqrt());
            }
        }

        let model=SkinnedModel {
            primitives,
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes,
            joint_nodes,
            inverse_bind,
            mesh_node,
            vertices,
            indices,
            clips,
            skipped_unskinned,
            joint_bounds,
            ragdoll,
            soft_body,
        };
        model.validate_soft_body_skin()?;
        Ok(model)
    }

    /// The metadata palette is an executable asset contract. Reject a GLB
    /// whose ordinary skin/rest transforms no longer match its cage before
    /// publishing the immutable model to the UI or simulation worker.
    fn validate_soft_body_skin(&self) -> Result<(),String> {
        let Some(m)=self.soft_body() else{return Ok(())};
        let root=self.joint_nodes[m.root_joint as usize];
        let physical_nodes=m.tet_joints.iter().copied().chain(m.attachments.iter().map(|a|a.joint)).map(|joint|self.joint_nodes[joint as usize]).collect::<std::collections::BTreeSet<_>>();
        if self.clips.iter().flat_map(|clip|&clip.channels).any(|channel|physical_nodes.contains(&channel.node)) {
            return Err("soft-body physical frames cannot carry authored animation channels; animate their children".into());
        }
        let identity=|matrix:&Mat4f| matrix.v.iter().zip(Mat4f::identity().v).all(|(a,b)|(*a-b).abs()<2e-5);
        let unit=|rest:&NodeTrs| rest.r.x.abs()<1e-6&&rest.r.y.abs()<1e-6&&rest.r.z.abs()<1e-6
            &&(rest.r.w.abs()-1.).abs()<1e-6&&(rest.s.x-1.).abs()<1e-6&&(rest.s.y-1.).abs()<1e-6&&(rest.s.z-1.).abs()<1e-6;
        if !unit(&self.nodes[root].rest){return Err("soft-body root rest rotation/scale is unsupported".into());}
        let pose=self.nodes.iter().map(|node|node.rest).collect();let mut palette=Vec::new();self.palette(&pose,&mut palette);
        for &joint in &m.tet_joints {
            let node=&self.nodes[self.joint_nodes[joint as usize]];
            if node.parent!=Some(root)||!unit(&node.rest)||!identity(&self.inverse_bind[joint as usize])||!identity(&palette[joint as usize]) {
                return Err("soft-body affine joint does not match its rest-model skin frame".into());
            }
        }
        for attachment in &m.attachments {
            let joint=attachment.joint as usize;let node=&self.nodes[self.joint_nodes[joint]];
            let inverse=&self.inverse_bind[joint];
            let mut expected=Mat4f::identity();for axis in 0..3{expected.v[12+axis]=-attachment.rest_pivot[axis];}
            if node.parent!=Some(root)||node.name!=attachment.name||!unit(&node.rest)||!identity(&palette[joint])
                ||inverse.v.iter().zip(expected.v).any(|(a,b)|(*a-b).abs()>2e-5){return Err("soft-body rigid attachment rest frame does not match metadata".into());}
        }
        let cage=makepad_soft_body::SoftBodyDefinition {rest_positions:m.rest_positions.clone(),tetrahedra:m.tetrahedra.clone(),
            surface_samples:m.surface_samples.iter().map(|b|makepad_soft_body::SoftBodyBinding{tetrahedron:b.tetrahedron,weights:b.weights}).collect(),anchors:m.anchors.clone()};
        cage.validate()?;
        for vertex in &self.vertices {
            let affine=vertex.joints.iter().zip(vertex.weights).filter(|(_,weight)|*weight>0.).find_map(|(joint,_)|m.tet_joints.iter().position(|j|j==joint));
            if let Some(tet)=affine {
                let influences=vertex.weights.iter().filter(|weight|**weight>0.).count();
                if influences!=1||!vertex.weights.iter().any(|weight|(*weight-1.).abs()<1e-6){return Err("soft-body affine vertex has blended skin weights".into());}
                let binding=cage.bind_point([vertex.pos.x,vertex.pos.y,vertex.pos.z])?;
                if binding.tetrahedron as usize!=tet {return Err("soft-body affine vertex uses the wrong enclosing cell".into());}
            }
        }
        Ok(())
    }

    pub fn joint_count(&self) -> usize {
        self.joint_nodes.len()
    }

    pub fn soft_body(&self) -> Option<&makepad_gltf::SoftBodyMetadata> { self.soft_body.as_deref() }
    /// Cheap immutable handoff to the retained deformation worker.
    pub fn soft_body_shared(&self) -> Option<std::sync::Arc<makepad_gltf::SoftBodyMetadata>> { self.soft_body.clone() }

    /// First joint of the active runtime palette, which need not be skins[0].
    pub fn root_joint_node(&self) -> Option<usize> {
        self.joint_nodes.first().copied()
    }

    /// Preserve material slots and UV0 for rich PBR skins. This creates only
    /// worker upload data; each part reuses the rig's one instance palette.
    pub fn prepare_material_parts(&self,bytes:&[u8],rest:&SkinRestGpu,budget:usize)->Result<Vec<PreparedSkinPart>,String>{
        use crate::material_surface::{ImageBudget, MapPlan, MaterialSurface, PixelSemantic, Preparing, SurfacePlan};
        let _preparing = Preparing::begin();
        if self.primitives.len()>2048{return Err("skin exceeds 2048 material primitives".into())}
        let mut at=12usize;let mut json=None;let mut bin=&[][..];
        while at+8<=bytes.len(){
            let len=u32::from_le_bytes(bytes[at..at+4].try_into().unwrap())as usize;
            let end=at.checked_add(8).and_then(|v|v.checked_add(len)).filter(|end|*end<=bytes.len()).ok_or("invalid material GLB chunk")?;
            match &bytes[at+4..at+8]{b"JSON"=>json=Some(JsonParser::parse(&bytes[at+8..end])?),b"BIN\0"=>bin=&bytes[at+8..end],_=>{}}
            at=end;
        }
        let json=json.ok_or("missing material GLB JSON")?;
        let mut inventory = ImageBudget::default();
        let mut uses = std::collections::BTreeMap::new();
        let mut geometry = (rest.vertices.len() + rest.indices.len()) * 4;
        let parts = self.material_part_primitives(&json);
        for (slot, primitives) in &parts {
            *uses.entry(*slot).or_insert(0usize) += 1;
            for primitive in primitives {
                let primitive = &self.primitives[*primitive];
                geometry += (primitive.vertices.len() * SKIN_GPU_VERTEX_FLOATS + primitive.indices.len()) * 4;
            }
        }
        inventory.fixed = geometry;
        // Resolve each distinct material once. Embedded images and resolver results are owned
        // bytes, so collecting a fresh copy for every primitive can dwarf the texture budget.
        let mut materials = Vec::with_capacity(uses.len());
        for (slot, uses) in uses {
            let material=slot.and_then(|i|json.get("materials")?.idx(i));
            let pbr=material.and_then(|m|m.get("pbrMetallicRoughness"));
            let source=|field:&str|pbr.and_then(|m|m.get(field))?.get("index")?.usize()
                .and_then(|index|json.get("textures")?.idx(index)?.get("source")?.usize());
            let mut definition=slot.and_then(|i|crate::model::gltf_material_surface(&json,bin,i)).unwrap_or_else(MaterialSurface::default);
            let base = source("baseColorTexture").and_then(|index|crate::model::gltf_embedded_png(&json,bin,index));
            // The occlusion rides the ORM image's red channel, as on the static lanes.
            let orm = crate::model::gltf_material_orm(&json,bin,slot,source("metallicRoughnessTexture"),Some(&mut definition));
            let semantic = definition.base_semantic();
            let mut charges = ImageBudget::default();
            let base_plan = MapPlan::new(base.as_deref(), 0xffff_ffff, semantic, false, &mut charges)?;
            let orm_plan = MapPlan::new(orm.as_deref(), 0xffff_ffff, PixelSemantic::Data, false, &mut charges)?;
            let surface = SurfacePlan::new(&definition, &mut charges)?;
            inventory.repeated(charges, uses);
            let metallic=pbr.and_then(|m|m.get("metallicFactor")).and_then(Val::f64).unwrap_or(1.0)as f32;
            let roughness=pbr.and_then(|m|m.get("roughnessFactor")).and_then(Val::f64).unwrap_or(1.0)as f32;
            materials.push((slot, uses, (base, base_plan), (orm, orm_plan), (definition, surface), metallic, roughness));
        }
        let level = inventory.level(budget);
        let mut remaining = budget.saturating_sub(geometry);
        let mut prepared = std::collections::BTreeMap::new();
        for (slot, uses, (base, base_plan), (orm, orm_plan), (definition, surface), metallic, roughness) in materials {
            let before = remaining;
            let base = base_plan.prepare(base.as_deref(), level, &mut remaining)?;
            let orm = orm_plan.prepare(orm.as_deref(), level, &mut remaining)?;
            let surface = surface.prepare(definition, &mut remaining, level)?;
            remaining = remaining.saturating_sub((before - remaining).saturating_mul(uses - 1));
            prepared.insert(slot, (base, orm, surface, metallic, roughness));
        }
        let mut out = Vec::with_capacity(parts.len());
        for (slot, primitives) in parts {
            let (base, orm, surface, metallic, roughness) = &prepared[&slot];
            let (mut vertices, mut indices) = (Vec::new(), Vec::new());
            for primitive in primitives.into_iter().map(|primitive| &self.primitives[primitive]) {
                let first = (vertices.len() / SKIN_GPU_VERTEX_FLOATS) as u32;
                vertices.extend_from_slice(rest.vertices.get(primitive.vertices.start*SKIN_GPU_VERTEX_FLOATS..primitive.vertices.end*SKIN_GPU_VERTEX_FLOATS).ok_or("skin material/rest vertex mismatch")?);
                indices.extend(self.indices[primitive.indices.clone()].iter().map(|index| index - primitive.vertices.start as u32 + first));
            }
            out.push(PreparedSkinPart { vertices, indices, base: (**base).clone(), orm: (**orm).clone(),
                metallic: *metallic, roughness: *roughness, surface: surface.clone() });
        }
        Ok(out)
    }

    /// The primitives each material part draws, in draw order. A part is a
    /// draw for every copy of the rig, so the primitives of one material draw
    /// as one: a character built of fifty plates over seven materials is
    /// seven draws, not fifty. An opaque or masked primitive joins its
    /// material's part wherever that part stands (the depth test orders
    /// them, and an opaque surface drawn before a blended one is what
    /// blending wants). A blended primitive joins only a part it directly
    /// follows: blended surfaces keep the order they were authored in, and
    /// none draws before an opaque one it followed.
    fn material_part_primitives(&self, json: &Val) -> Vec<(Option<usize>, Vec<usize>)> {
        let blended = |slot: Option<usize>| slot.and_then(|i| json.get("materials")?.idx(i)?.get("alphaMode")?.str()) == Some("BLEND");
        let mut parts: Vec<(Option<usize>, Vec<usize>)> = Vec::new();
        for (index, primitive) in self.primitives.iter().enumerate() {
            let slot = primitive.material;
            let joins = if blended(slot) {
                parts.len().checked_sub(1).filter(|&last| parts[last].0 == slot)
            } else {
                parts.iter().position(|(other, _)| *other == slot)
            };
            match joins {
                Some(part) => parts[part].1.push(index),
                None => parts.push((slot, vec![index])),
            }
        }
        parts
    }

    pub fn ragdoll_rig(&self) -> Option<&RagdollRig> {
        self.ragdoll.as_ref()
    }

    /// Bounds of vertices predominantly controlled by `node`, expressed in
    /// that skeleton node's local bind frame. Asset importers use this generic
    /// measurement to fit colliders; no vendor naming lives here.
    pub fn dominant_joint_local_bounds(&self, node: usize) -> Option<(Vec3f, Vec3f)> {
        let joint = self.joint_nodes.iter().position(|candidate| *candidate == node)? as u16;
        let rest = self.rest_pose();
        let bone_in_mesh = self.node_mesh_transform(&rest, node)?;
        let mesh_in_bone = bone_in_mesh.invert();
        let mut min = Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX };
        let mut max = Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN };
        let mut count = 0usize;
        for vertex in &self.vertices {
            let mut dominant = 0usize;
            for lane in 1..4 {
                if vertex.weights[lane] > vertex.weights[dominant] {
                    dominant = lane;
                }
            }
            if vertex.joints[dominant] != joint || vertex.weights[dominant] <= 0.0 {
                continue;
            }
            let point = mat4_mul_point(&mesh_in_bone, vertex.pos);
            min.x = min.x.min(point.x);
            min.y = min.y.min(point.y);
            min.z = min.z.min(point.z);
            max.x = max.x.max(point.x);
            max.y = max.y.max(point.y);
            max.z = max.z.max(point.z);
            count += 1;
        }
        (count >= 3).then_some((min, max))
    }

    /// World-space node frames for seeding the physics articulation from the
    /// exact animation pose visible in the previous frame.
    pub fn ragdoll_body_poses(
        &self,
        pose: &PoseBuffer,
        model_world: &Mat4f,
    ) -> Vec<RagdollBodyPose> {
        let Some(rig) = &self.ragdoll else { return Vec::new() };
        rig.bodies
            .iter()
            .filter_map(|body| {
                self.node_mesh_transform(pose, body.node).map(|node| RagdollBodyPose {
                    connection: body.connection.clone(),
                    transform: Mat4f::mul(model_world, &node),
                })
            })
            .collect()
    }

    /// Replace ordinary animation palette entries with authoritative
    /// world-space ragdoll body frames. The renderer still consumes the same
    /// palette format; it never needs a second skinned draw path.
    ///
    /// A body frame carries only PLACEMENT — where physics put the bone, and
    /// how it is turned. Size is not physics' to say: a solver body is rigid,
    /// so the character's instance scale (which `model_world` carries) and the
    /// joint's own bind scale are both absent from the frame that comes back.
    /// Taking the frame's linear part at face value therefore drew a villager
    /// at 1/instance_scale — a Kenney townsfolk at scale 2 halved the instant
    /// a car hit them and grew back when they stood up. Each bone's size is
    /// restored from its own inverse bind instead, which is the one place the
    /// authored size actually lives, so a ragdolled character is exactly the
    /// size the animated one was. Frames that DID keep their scale (this
    /// type's own [`Self::ragdoll_body_poses`]) land on the same answer.
    pub fn palette_from_ragdoll(
        &self,
        base_pose: &PoseBuffer,
        model_world: &Mat4f,
        bodies: &[RagdollBodyPose],
        out: &mut Vec<Mat4f>,
    ) {
        self.palette(base_pose, out);
        let Some(rig) = &self.ragdoll else { return };
        let model_from_world = model_world.invert();
        for body in &rig.bodies {
            let Some(pose) = bodies.iter().find(|pose| pose.connection == body.connection) else {
                continue;
            };
            let Some(joint) = self.joint_nodes.iter().position(|node| *node == body.node) else {
                continue;
            };
            let placed = Mat4f::mul(&model_from_world, &pose.transform);
            let bone_in_mesh = with_linear_scale(&placed, bind_scale(&self.inverse_bind[joint]));
            out[joint] = Mat4f::mul(&bone_in_mesh, &self.inverse_bind[joint]);
        }
    }

    /// Hand a character back from physics to animation: `into` (the animated
    /// palette) is cross-faded from `from` (the palette frozen at the last
    /// ragdoll frame), with `weight` the share of the physical pose left.
    ///
    /// The fade turns each bone along the short way round and interpolates
    /// its size and position separately, because a bone's matrix is not a
    /// number to average. Interpolating the sixteen lanes instead walks the
    /// straight line between two rotations — through the inside of the
    /// sphere — so a limb 90° from where it lands loses a third of its
    /// length halfway through getting up, and a limb near 180° from it (a
    /// villager face-down under a car, about to stand) collapses to nothing
    /// at the midpoint and springs out the other side inverted. Both were
    /// visible on every knockdown, as a squash and as a scale flip.
    pub fn blend_palette(from: &[Mat4f], into: &mut [Mat4f], weight: f32) {
        let weight = weight.clamp(0.0, 1.0);
        for (bone, previous) in into.iter_mut().zip(from) {
            let size = linear_size(bone) * (1.0 - weight) + linear_size(previous) * weight;
            let turn = Mat3f::from_quat(nlerp(
                quat_of_linear(bone),
                quat_of_linear(previous),
                weight,
            ));
            let at = |lane: usize| bone.v[lane] * (1.0 - weight) + previous.v[lane] * weight;
            *bone = Mat4f {
                v: [
                    turn.c0.x * size,
                    turn.c0.y * size,
                    turn.c0.z * size,
                    at(3),
                    turn.c1.x * size,
                    turn.c1.y * size,
                    turn.c1.z * size,
                    at(7),
                    turn.c2.x * size,
                    turn.c2.y * size,
                    turn.c2.z * size,
                    at(11),
                    at(12),
                    at(13),
                    at(14),
                    at(15),
                ],
            };
        }
    }

    /// Resolve an animated glTF node by its authored name.
    ///
    /// Node names are presentation metadata rather than skin-joint indices:
    /// attachment sockets may be ordinary nodes, and a joint palette cannot
    /// be used here because its matrices also contain inverse-bind transforms.
    pub fn node_index(&self, name: &str) -> Option<usize> {
        self.nodes.iter().position(|node| node.name == name)
    }

    /// The skeleton joint named `name`, preferring a skin joint over any
    /// other node of that name: a hand-built character's mesh parts are
    /// nodes too and are often named after the joint they ride ("head"),
    /// and posing or following that part node instead of the joint misses
    /// every rotation the pose puts on the joint. Falls back to any node.
    pub fn joint_node(&self, name: &str) -> Option<usize> {
        self.joint_nodes.iter().copied().find(|&n| self.nodes.get(n).is_some_and(|node| node.name == name))
            .or_else(|| self.node_index(name))
    }

    /// Authored node name, for diagnostics that report a node index.
    pub fn node_name(&self, node: usize) -> Option<&str> {
        self.nodes.get(node).map(|node| node.name.as_str())
    }

    /// Parent of `node` in the authored hierarchy; `None` for a root or an
    /// out-of-range index. Retargets walk this parents-first.
    pub fn node_parent(&self, node: usize) -> Option<usize> {
        self.nodes.get(node).and_then(|node| node.parent)
    }

    /// Number of nodes, joints or not — the length of every `PoseBuffer`.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Weight-averaged rest position, in mesh space, of the vertices the
    /// joint at `node` skins — where the flesh hangs off the bone. A leaf
    /// limb has no child to point at; this is the way it actually runs.
    /// `None` when `node` is not a joint or skins nothing.
    pub fn joint_skinned_centroid(&self, node: usize) -> Option<Vec3f> {
        let joint = self.joint_nodes.iter().position(|&n| n == node)?;
        let mut sum = Vec3f::default();
        let mut total = 0.0f32;
        for v in &self.vertices {
            for k in 0..4 {
                if v.joints[k] as usize == joint && v.weights[k] > 0.0 {
                    let w = v.weights[k];
                    sum = sum + v.pos.scale(w);
                    total += w;
                }
            }
        }
        if total <= 0.0 {
            return None;
        }
        Some(sum.scale(1.0 / total))
    }

    /// A rig of nodes and nothing else — no mesh, no clips — for tests and
    /// tools that exercise hierarchy maths (retargets) without a GLB. Every
    /// node counts as a joint; `mesh_node` is the node whose inverse
    /// premultiplies `node_mesh_transform`, as for a parsed model.
    pub fn from_nodes(nodes: Vec<(String, Option<usize>, NodeTrs)>, mesh_node: usize) -> SkinnedModel {
        let joint_nodes = (0..nodes.len()).collect();
        SkinnedModel {
            primitives: Vec::new(),
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes: nodes
                .into_iter()
                .map(|(name, parent, rest)| Node { name, parent, rest })
                .collect(),
            joint_nodes,
            inverse_bind: Vec::new(),
            mesh_node,
            vertices: Vec::new(),
            indices: Vec::new(),
            clips: Vec::new(),
            skipped_unskinned: 0,
            joint_bounds: Vec::new(),
            ragdoll: None,
            soft_body: None,
        }
    }

    /// Mask containing `root` and every node parented below it.
    ///
    /// Cache this alongside a resolved animation clip when applying a
    /// per-frame upper-body overlay. An invalid root returns `None` rather
    /// than an all-false mask, so a miss cannot silently select stale data.
    pub fn descendant_mask(&self, root: usize) -> Option<Vec<bool>> {
        if root >= self.nodes.len() {
            return None;
        }
        let mut mask = vec![false; self.nodes.len()];
        for node in 0..self.nodes.len() {
            let mut ancestor = Some(node);
            // glTF nodes form an acyclic forest. The bound also makes this
            // fail safe if malformed input ever slips through the parser.
            for _ in 0..self.nodes.len() {
                let Some(index) = ancestor else { break };
                if index == root {
                    mask[node] = true;
                    break;
                }
                ancestor = self.nodes[index].parent;
            }
        }
        Some(mask)
    }

    /// Current transform of `node` in the skinned mesh's model space.
    ///
    /// Multiplying the character's world transform by this result places a
    /// held prop at the animated node. Unlike [`Self::palette`], this is the
    /// raw pose transform and deliberately does not include an inverse bind.
    pub fn node_mesh_transform(&self, pose: &PoseBuffer, node: usize) -> Option<Mat4f> {
        if node >= self.nodes.len() {
            return None;
        }
        fn global(
            nodes: &[Node],
            pose: &PoseBuffer,
            globals: &mut [Option<Mat4f>],
            index: usize,
        ) -> Mat4f {
            if let Some(matrix) = globals[index] {
                return matrix;
            }
            let local = trs_to_mat4(pose.get(index).unwrap_or(&nodes[index].rest));
            let matrix = match nodes[index].parent {
                Some(parent) => Mat4f::mul(&global(nodes, pose, globals, parent), &local),
                None => local,
            };
            globals[index] = Some(matrix);
            matrix
        }
        let mut globals: Vec<Option<Mat4f>> = vec![None; self.nodes.len()];
        let mesh_global = global(&self.nodes, pose, &mut globals, self.mesh_node);
        let socket_global = global(&self.nodes, pose, &mut globals, node);
        Some(Mat4f::mul(&mesh_global.invert(), &socket_global))
    }

    /// Webbing cull for AUTO-rigged meshes: drop triangles whose edges
    /// stretch more than `max_stretch`× their rest length in any sampled
    /// pose of the given clips.
    ///
    /// Why: mesh reconstruction + auto-skinning leaves thin bridges whose
    /// endpoints are dominated by DIFFERENT limbs (crotch/shin webbing on
    /// the campaign robot). No weight edit fixes topology — the bridge
    /// spans the legs, so it shears into glitch bars the moment the legs
    /// separate. Legitimate deformation (knees, elbows) stays well under
    /// 2× edge stretch; webbing across separating limbs hits 3-10×. Each
    /// clip is sampled at `samples` evenly spaced phases. Returns culled
    /// triangle count. Call BEFORE `rest_gpu`/`rest_gpu_flat` (they
    /// snapshot the index buffer).
    pub fn cull_stretched_triangles(
        &mut self,
        clips: &[usize],
        samples: usize,
        max_stretch: f32,
    ) -> usize {
        let rest: Vec<Vec3f> = self.vertices.iter().map(|v| v.pos).collect();
        // Max posed edge length per triangle, over all sampled poses.
        let mut worst: Vec<f32> = vec![0.0; self.indices.len() / 3];
        let mut pose = PoseBuffer::new();
        let mut palette: Vec<Mat4f> = Vec::new();
        let mut posed: Vec<Vec3f> = Vec::new();
        for &clip in clips {
            let Some(duration) = self.clips.get(clip).map(|c| c.duration) else {
                continue;
            };
            for s in 0..samples.max(1) {
                let t = s as f32 / samples.max(1) as f32 * duration;
                self.sample_clip(clip, t, &mut pose);
                self.palette(&pose, &mut palette);
                posed.clear();
                posed.reserve(self.vertices.len());
                for v in &self.vertices {
                    let mut p = Vec3f::default();
                    for k in 0..4 {
                        let w = v.weights[k];
                        if w == 0.0 {
                            continue;
                        }
                        let Some(m) = palette.get(v.joints[k] as usize) else {
                            continue;
                        };
                        let q = mat4_mul_point(m, v.pos);
                        p.x += q.x * w;
                        p.y += q.y * w;
                        p.z += q.z * w;
                    }
                    posed.push(p);
                }
                let dist = |a: &Vec3f, b: &Vec3f| {
                    let (dx, dy, dz) = (a.x - b.x, a.y - b.y, a.z - b.z);
                    (dx * dx + dy * dy + dz * dz).sqrt()
                };
                for (slot, tri) in self.indices.chunks_exact(3).enumerate() {
                    let (a, b, c) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
                    let m = dist(&posed[a], &posed[b])
                        .max(dist(&posed[b], &posed[c]))
                        .max(dist(&posed[c], &posed[a]));
                    if m > worst[slot] {
                        worst[slot] = m;
                    }
                }
            }
        }
        let dist = |a: &Vec3f, b: &Vec3f| {
            let (dx, dy, dz) = (a.x - b.x, a.y - b.y, a.z - b.z);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        let mut kept = Vec::with_capacity(self.indices.len());
        let mut culled = 0;
        for (slot, tri) in self.indices.chunks_exact(3).enumerate() {
            let (a, b, c) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let rest_edge = dist(&rest[a], &rest[b])
                .max(dist(&rest[b], &rest[c]))
                .max(dist(&rest[c], &rest[a]))
                .max(1.0e-6);
            if worst[slot] > max_stretch * rest_edge {
                culled += 1;
            } else {
                kept.extend_from_slice(tri);
            }
        }
        self.indices = kept;
        culled
    }

    /// Measure worst triangle-edge stretch across evenly spaced clip phases.
    ///
    /// This is the non-destructive counterpart to
    /// [`Self::cull_stretched_triangles`]. Each triangle contributes its
    /// worst sampled ratio; percentiles and counts make the result suitable
    /// for a generation quality gate and a human-readable audit report.
    pub fn audit_deformation(
        &self,
        clips: &[usize],
        samples_per_clip: usize,
    ) -> SkinDeformationAudit {
        let triangles = self.indices.len() / 3;
        if triangles == 0 {
            return SkinDeformationAudit::default();
        }
        let distance = |a: &Vec3f, b: &Vec3f| {
            let (dx, dy, dz) = (a.x - b.x, a.y - b.y, a.z - b.z);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        let rest: Vec<Vec3f> = self.vertices.iter().map(|vertex| vertex.pos).collect();
        let rest_edges: Vec<f32> = self
            .indices
            .chunks_exact(3)
            .map(|triangle| {
                let (a, b, c) = (
                    triangle[0] as usize,
                    triangle[1] as usize,
                    triangle[2] as usize,
                );
                distance(&rest[a], &rest[b])
                    .max(distance(&rest[b], &rest[c]))
                    .max(distance(&rest[c], &rest[a]))
                    .max(1.0e-6)
            })
            .collect();
        let mut worst = vec![1.0f32; triangles];
        let samples_per_clip = samples_per_clip.max(1);
        let mut sampled = 0usize;
        let mut pose = PoseBuffer::new();
        let mut palette = Vec::new();
        let mut packed = Vec::new();
        for &clip in clips {
            let Some(duration) = self.clips.get(clip).map(|clip| clip.duration) else {
                continue;
            };
            for phase in 0..samples_per_clip {
                let time = phase as f32 / samples_per_clip as f32 * duration;
                self.sample_clip(clip, time, &mut pose);
                self.palette(&pose, &mut palette);
                self.skin_to_packed(&palette, &mut packed);
                for (slot, triangle) in self.indices.chunks_exact(3).enumerate() {
                    let point = |index: u32| {
                        let offset = index as usize * SKIN_VERTEX_FLOATS;
                        Vec3f {
                            x: packed[offset],
                            y: packed[offset + 1],
                            z: packed[offset + 2],
                        }
                    };
                    let (a, b, c) = (
                        point(triangle[0]),
                        point(triangle[1]),
                        point(triangle[2]),
                    );
                    let posed_edge = distance(&a, &b)
                        .max(distance(&b, &c))
                        .max(distance(&c, &a));
                    worst[slot] = worst[slot].max(posed_edge / rest_edges[slot]);
                }
                sampled += 1;
            }
        }
        worst.sort_by(f32::total_cmp);
        let percentile = |percent: usize| {
            let index = ((worst.len() - 1) * percent + 99) / 100;
            worst[index]
        };
        SkinDeformationAudit {
            triangles,
            samples: sampled,
            over_2x: worst.iter().filter(|stretch| **stretch > 2.0).count(),
            over_3x: worst.iter().filter(|stretch| **stretch > 3.0).count(),
            p95_stretch: percentile(95),
            p99_stretch: percentile(99),
            max_stretch: *worst.last().unwrap(),
        }
    }

    /// Find rest-pose faces that directly connect hierarchy-classified arm
    /// and leg regions.
    ///
    /// `arm_nodes` and `leg_nodes` are glTF node indices, not palette slots;
    /// this keeps the hierarchy classifier independent from the order in
    /// `skin.joints`. Confidence is the sum of a vertex's skin weights whose
    /// palette joints belong to the corresponding semantic set.
    pub fn audit_semantic_bridges(
        &self,
        arm_nodes: &[usize],
        leg_nodes: &[usize],
        confidence: f32,
    ) -> Result<SkinSemanticBridgeAudit, String> {
        if !confidence.is_finite() || !(0.5..=1.0).contains(&confidence) {
            return Err("semantic bridge confidence must be finite and in 0.5..=1.0".into());
        }
        if arm_nodes.is_empty() || leg_nodes.is_empty() {
            return Err("semantic bridge audit needs non-empty arm and leg branches".into());
        }
        let mut arm_mask = vec![false; self.nodes.len()];
        let mut leg_mask = vec![false; self.nodes.len()];
        for &node in arm_nodes {
            let Some(slot) = arm_mask.get_mut(node) else {
                return Err(format!("arm branch node {node} is out of range"));
            };
            *slot = true;
        }
        for &node in leg_nodes {
            let Some(slot) = leg_mask.get_mut(node) else {
                return Err(format!("leg branch node {node} is out of range"));
            };
            *slot = true;
        }
        if arm_mask
            .iter()
            .zip(&leg_mask)
            .any(|(arm, leg)| *arm && *leg)
        {
            return Err("arm and leg semantic branches overlap".into());
        }
        if self
            .joint_nodes
            .iter()
            .any(|node| *node >= self.nodes.len())
        {
            return Err("skin palette contains an out-of-range node".into());
        }

        let finite_position = |point: &Vec3f| {
            point.x.is_finite() && point.y.is_finite() && point.z.is_finite()
        };
        if self.vertices.iter().any(|vertex| !finite_position(&vertex.pos)) {
            return Err("rest mesh contains a non-finite position".into());
        }
        let mut min = Vec3f {
            x: f32::INFINITY,
            y: f32::INFINITY,
            z: f32::INFINITY,
        };
        let mut max = Vec3f {
            x: f32::NEG_INFINITY,
            y: f32::NEG_INFINITY,
            z: f32::NEG_INFINITY,
        };
        for vertex in &self.vertices {
            min.x = min.x.min(vertex.pos.x);
            min.y = min.y.min(vertex.pos.y);
            min.z = min.z.min(vertex.pos.z);
            max.x = max.x.max(vertex.pos.x);
            max.y = max.y.max(vertex.pos.y);
            max.z = max.z.max(vertex.pos.z);
        }
        let diagonal_squared = (max.x - min.x).powi(2)
            + (max.y - min.y).powi(2)
            + (max.z - min.z).powi(2);
        let minimum_area = (diagonal_squared * 1.0e-12).max(1.0e-20);
        let triangle_area = |a: &Vec3f, b: &Vec3f, c: &Vec3f| {
            let ab = Vec3f {
                x: b.x - a.x,
                y: b.y - a.y,
                z: b.z - a.z,
            };
            let ac = Vec3f {
                x: c.x - a.x,
                y: c.y - a.y,
                z: c.z - a.z,
            };
            let cross = Vec3f {
                x: ab.y * ac.z - ab.z * ac.y,
                y: ab.z * ac.x - ab.x * ac.z,
                z: ab.x * ac.y - ab.y * ac.x,
            };
            0.5 * (cross.x * cross.x + cross.y * cross.y + cross.z * cross.z).sqrt()
        };
        let semantic_confidence = |vertex: &SkinVertex, mask: &[bool]| -> Result<f32, String> {
            let mut value = 0.0f32;
            for influence in 0..4 {
                let weight = vertex.weights[influence];
                if !weight.is_finite() || weight < 0.0 {
                    return Err("skin contains an invalid weight".into());
                }
                let palette = vertex.joints[influence] as usize;
                if weight > 0.0 {
                    let node = *self
                        .joint_nodes
                        .get(palette)
                        .ok_or_else(|| format!("vertex references palette joint {palette} out of range"))?;
                    if mask[node] {
                        value += weight;
                    }
                }
            }
            Ok(value)
        };

        let mut audit = SkinSemanticBridgeAudit {
            triangles: self.indices.len() / 3,
            ..Default::default()
        };
        let mut total_rest_area = 0.0f32;
        for (face, triangle) in self.indices.chunks_exact(3).enumerate() {
            let vertex = |corner: usize| -> Result<&SkinVertex, String> {
                self.vertices.get(triangle[corner] as usize).ok_or_else(|| {
                    format!("face {face} references vertex {} out of range", triangle[corner])
                })
            };
            let vertices = [vertex(0)?, vertex(1)?, vertex(2)?];
            let area = triangle_area(
                &vertices[0].pos,
                &vertices[1].pos,
                &vertices[2].pos,
            );
            if !area.is_finite() {
                return Err(format!("face {face} has non-finite rest area"));
            }
            total_rest_area += area;
            if area <= minimum_area {
                continue;
            }
            audit.nondegenerate_triangles += 1;
            let arm = [
                semantic_confidence(vertices[0], &arm_mask)?,
                semantic_confidence(vertices[1], &arm_mask)?,
                semantic_confidence(vertices[2], &arm_mask)?,
            ];
            let leg = [
                semantic_confidence(vertices[0], &leg_mask)?,
                semantic_confidence(vertices[1], &leg_mask)?,
                semantic_confidence(vertices[2], &leg_mask)?,
            ];
            let arm_max = arm.into_iter().fold(0.0f32, f32::max);
            let leg_max = leg.into_iter().fold(0.0f32, f32::max);
            if arm_max >= confidence && leg_max >= confidence {
                audit.bridge_triangles += 1;
                audit.bridge_rest_area += area;
                audit.first_bridge_face.get_or_insert(face);
                audit.max_arm_confidence = audit.max_arm_confidence.max(arm_max);
                audit.max_leg_confidence = audit.max_leg_confidence.max(leg_max);
            }
        }
        if total_rest_area > 0.0 {
            audit.bridge_rest_area_fraction = audit.bridge_rest_area / total_rest_area;
        }
        Ok(audit)
    }

    /// CPU-skin every distinct authored key time in every clip, including
    /// each terminal key without the looping sampler's modulo wrap.
    pub fn audit_authored_motion_quality(&self) -> Result<SkinMotionQualityAudit, String> {
        const MAX_STRETCH: f32 = 3.0;
        const MAX_EXTENSION_HEIGHT: f32 = 0.02;

        if self.vertices.is_empty() || self.indices.len() < 3 {
            return Err("motion quality audit needs a non-empty skinned mesh".into());
        }
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for vertex in &self.vertices {
            if !vertex.pos.x.is_finite()
                || !vertex.pos.y.is_finite()
                || !vertex.pos.z.is_finite()
            {
                return Err("rest mesh contains a non-finite position".into());
            }
            min_y = min_y.min(vertex.pos.y);
            max_y = max_y.max(vertex.pos.y);
        }
        let height = max_y - min_y;
        if !height.is_finite() || height <= 1.0e-6 {
            return Err("rest mesh has no finite vertical extent".into());
        }
        let distance = |left: &Vec3f, right: &Vec3f| {
            let (dx, dy, dz) = (
                left.x - right.x,
                left.y - right.y,
                left.z - right.z,
            );
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        let triangle_area = |a: &Vec3f, b: &Vec3f, c: &Vec3f| {
            let ab = (b.x - a.x, b.y - a.y, b.z - a.z);
            let ac = (c.x - a.x, c.y - a.y, c.z - a.z);
            let cross = (
                ab.1 * ac.2 - ab.2 * ac.1,
                ab.2 * ac.0 - ab.0 * ac.2,
                ab.0 * ac.1 - ab.1 * ac.0,
            );
            0.5 * (cross.0 * cross.0 + cross.1 * cross.1 + cross.2 * cross.2).sqrt()
        };

        let triangles = self.indices.len() / 3;
        let mut rest_diameter = Vec::with_capacity(triangles);
        let mut rest_area = Vec::with_capacity(triangles);
        let mut total_rest_area = 0.0f32;
        for (face, triangle) in self.indices.chunks_exact(3).enumerate() {
            let point = |corner: usize| -> Result<Vec3f, String> {
                self.vertices
                    .get(triangle[corner] as usize)
                    .map(|vertex| vertex.pos)
                    .ok_or_else(|| {
                        format!("face {face} references vertex {} out of range", triangle[corner])
                    })
            };
            let (a, b, c) = (point(0)?, point(1)?, point(2)?);
            let diameter = distance(&a, &b)
                .max(distance(&b, &c))
                .max(distance(&c, &a));
            let area = triangle_area(&a, &b, &c);
            if !diameter.is_finite() || !area.is_finite() {
                return Err(format!("face {face} has non-finite rest geometry"));
            }
            rest_diameter.push(diameter);
            rest_area.push(area);
            total_rest_area += area;
        }

        let mut audit = SkinMotionQualityAudit {
            triangles,
            clips: self.clips.len(),
            rest_bbox_height: height,
            ..Default::default()
        };
        let mut bad_faces = vec![false; triangles];
        let mut worst_bad_extension = 0.0f32;
        let mut pose = PoseBuffer::new();
        let mut palette = Vec::new();
        let mut packed = Vec::new();
        for (clip_index, animation) in self.clips.iter().enumerate() {
            let mut times = vec![0.0f32, animation.duration];
            for channel in &animation.channels {
                for &time in &channel.times {
                    if !time.is_finite() {
                        return Err(format!("clip {clip_index} contains a non-finite key time"));
                    }
                    times.push(time.clamp(0.0, animation.duration));
                }
            }
            times.sort_by(f32::total_cmp);
            times.dedup_by(|left, right| left.to_bits() == right.to_bits());
            for (authored_frame, &time) in times.iter().enumerate() {
                self.sample_clip_clamped(clip_index, time, &mut pose);
                self.palette(&pose, &mut palette);
                self.skin_to_packed(&palette, &mut packed);
                if packed.len() != self.vertices.len() * SKIN_VERTEX_FLOATS
                    || packed.chunks_exact(SKIN_VERTEX_FLOATS).any(|vertex| {
                        !vertex[0].is_finite()
                            || !vertex[1].is_finite()
                            || !vertex[2].is_finite()
                    })
                {
                    return Err(format!(
                        "clip {clip_index} authored frame {authored_frame} skins to invalid vertices"
                    ));
                }
                for (face, triangle) in self.indices.chunks_exact(3).enumerate() {
                    let point = |index: u32| {
                        let offset = index as usize * SKIN_VERTEX_FLOATS;
                        Vec3f {
                            x: packed[offset],
                            y: packed[offset + 1],
                            z: packed[offset + 2],
                        }
                    };
                    let (a, b, c) = (
                        point(triangle[0]),
                        point(triangle[1]),
                        point(triangle[2]),
                    );
                    let posed_diameter = distance(&a, &b)
                        .max(distance(&b, &c))
                        .max(distance(&c, &a));
                    let rest = rest_diameter[face];
                    if rest <= 1.0e-12 || rest_area[face] <= 1.0e-20 {
                        continue;
                    }
                    let stretch = posed_diameter / rest;
                    let extension_height = (posed_diameter - rest).max(0.0) / height;
                    audit.max_stretch = audit.max_stretch.max(stretch);
                    audit.max_extension_height =
                        audit.max_extension_height.max(extension_height);
                    if stretch > MAX_STRETCH && extension_height > MAX_EXTENSION_HEIGHT {
                        bad_faces[face] = true;
                        if audit.worst_face.is_none() || extension_height > worst_bad_extension {
                            worst_bad_extension = extension_height;
                            audit.worst_clip = Some(clip_index);
                            audit.worst_authored_frame = Some(authored_frame);
                            audit.worst_face = Some(face);
                            audit.worst_time_seconds = time;
                        }
                    }
                }
                audit.authored_samples += 1;
            }
        }
        for (face, bad) in bad_faces.into_iter().enumerate() {
            if bad {
                audit.bad_triangles += 1;
                audit.bad_rest_area += rest_area[face];
            }
        }
        if total_rest_area > 0.0 {
            audit.bad_rest_area_fraction = audit.bad_rest_area / total_rest_area;
        }
        Ok(audit)
    }

    /// Audit every consecutive authored frame at `fps` without wrapping the
    /// final sample onto the first. The closing seam is measured separately.
    pub fn audit_temporal_motion(&self, clip: usize, fps: f32) -> SkinTemporalAudit {
        let Some(animation) = self.clips.get(clip) else {
            return SkinTemporalAudit::default();
        };
        if !fps.is_finite() || fps <= 0.0 {
            return SkinTemporalAudit::default();
        }
        let frames = (animation.duration * fps).round().max(1.0) as usize;
        let frame_time = |frame: usize| {
            // Retargeted character clips key frame zero at 1/fps. Stay just
            // below duration on the final sample so sample_clip cannot wrap.
            let before_wrap =
                animation.duration - (1.0 / fps).min(animation.duration) * 1.0e-4;
            ((frame + 1) as f32 / fps).min(before_wrap).max(0.0)
        };
        let quaternion_angle_degrees = |left: &Quat, right: &Quat| {
            let left_len = (left.x * left.x + left.y * left.y + left.z * left.z + left.w * left.w)
                .sqrt()
                .max(f32::EPSILON);
            let right_len =
                (right.x * right.x + right.y * right.y + right.z * right.z + right.w * right.w)
                    .sqrt()
                    .max(f32::EPSILON);
            let dot = ((left.x * right.x
                + left.y * right.y
                + left.z * right.z
                + left.w * right.w)
                / (left_len * right_len))
                .abs()
                .clamp(-1.0, 1.0);
            2.0 * dot.acos() * 180.0 / std::f32::consts::PI
        };
        let point_distance = |left: &[f32], right: &[f32]| {
            let (dx, dy, dz) = (left[0] - right[0], left[1] - right[1], left[2] - right[2]);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        let mut poses = Vec::with_capacity(frames);
        let mut meshes = Vec::with_capacity(frames);
        let mut pose = PoseBuffer::new();
        let mut palette = Vec::new();
        for frame in 0..frames {
            self.sample_clip(clip, frame_time(frame), &mut pose);
            self.palette(&pose, &mut palette);
            let mut packed = Vec::new();
            self.skin_to_packed(&palette, &mut packed);
            poses.push(pose.clone());
            meshes.push(packed);
        }
        let mut joint_deltas = Vec::with_capacity(frames.saturating_sub(1) * self.nodes.len());
        let mut vertex_deltas =
            Vec::with_capacity(frames.saturating_sub(1) * self.vertices.len());
        let mut audit = SkinTemporalAudit {
            frames,
            frame_pairs: frames.saturating_sub(1),
            ..Default::default()
        };
        for frame in 1..frames {
            for node in 0..poses[frame].len() {
                let angle = quaternion_angle_degrees(
                    &poses[frame - 1][node].r,
                    &poses[frame][node].r,
                );
                joint_deltas.push(angle);
                if angle > audit.max_joint_angle_degrees {
                    audit.max_joint_angle_degrees = angle;
                    audit.max_joint_node = node;
                    audit.max_joint_frame = frame;
                }
            }
            for vertex in 0..self.vertices.len() {
                let offset = vertex * SKIN_VERTEX_FLOATS;
                let delta = point_distance(
                    &meshes[frame - 1][offset..offset + 3],
                    &meshes[frame][offset..offset + 3],
                );
                vertex_deltas.push(delta);
                if delta > audit.max_vertex_delta {
                    audit.max_vertex_delta = delta;
                    audit.max_vertex = vertex;
                    audit.max_vertex_frame = frame;
                }
            }
        }
        let percentile_99 = |values: &mut Vec<f32>| {
            if values.is_empty() {
                return 0.0;
            }
            values.sort_by(f32::total_cmp);
            values[((values.len() - 1) * 99 + 99) / 100]
        };
        audit.p99_joint_angle_degrees = percentile_99(&mut joint_deltas);
        audit.p99_vertex_delta = percentile_99(&mut vertex_deltas);
        if frames > 1 {
            for node in 0..poses[0].len() {
                audit.seam_joint_angle_degrees = audit.seam_joint_angle_degrees.max(
                    quaternion_angle_degrees(&poses[frames - 1][node].r, &poses[0][node].r),
                );
            }
            for vertex in 0..self.vertices.len() {
                let offset = vertex * SKIN_VERTEX_FLOATS;
                audit.seam_vertex_delta = audit.seam_vertex_delta.max(point_distance(
                    &meshes[frames - 1][offset..offset + 3],
                    &meshes[0][offset..offset + 3],
                ));
            }
        }
        audit
    }

    /// Audit the actual loop-blended runtime path over `cycles` complete
    /// cycles. Sampling includes the final endpoint of the last cycle and
    /// therefore measures (rather than accidentally skipping) every wrap.
    pub fn audit_loop_blended_motion(
        &self,
        clip: usize,
        fps: f32,
        blend_seconds: f32,
        cycles: usize,
    ) -> SkinLoopTemporalAudit {
        let Some(animation) = self.clips.get(clip) else {
            return SkinLoopTemporalAudit::default();
        };
        if !fps.is_finite()
            || fps <= 0.0
            || !blend_seconds.is_finite()
            || blend_seconds < 0.0
            || cycles == 0
        {
            return SkinLoopTemporalAudit::default();
        }
        let total_time = animation.duration * cycles as f32;
        let frame_pairs = (total_time * fps).ceil().max(1.0) as usize;
        let mut audit = SkinLoopTemporalAudit {
            cycles,
            frames: frame_pairs + 1,
            frame_pairs,
            ..Default::default()
        };
        let quaternion_angle_degrees = |left: &Quat, right: &Quat| {
            let left_len = (left.x * left.x + left.y * left.y + left.z * left.z + left.w * left.w)
                .sqrt()
                .max(f32::EPSILON);
            let right_len =
                (right.x * right.x + right.y * right.y + right.z * right.z + right.w * right.w)
                    .sqrt()
                    .max(f32::EPSILON);
            let dot = ((left.x * right.x
                + left.y * right.y
                + left.z * right.z
                + left.w * right.w)
                / (left_len * right_len))
                .abs()
                .clamp(-1.0, 1.0);
            2.0 * dot.acos() * 180.0 / std::f32::consts::PI
        };
        let point_distance = |left: &[f32], right: &[f32]| {
            let (dx, dy, dz) = (left[0] - right[0], left[1] - right[1], left[2] - right[2]);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };

        let mut previous_pose = PoseBuffer::new();
        let mut current_pose = PoseBuffer::new();
        let mut loop_scratch = PoseBuffer::new();
        let mut palette = Vec::new();
        let mut previous_mesh = Vec::new();
        let mut current_mesh = Vec::new();
        self.sample_clip_loop_blended(
            clip,
            0.0,
            blend_seconds,
            &mut previous_pose,
            &mut loop_scratch,
        );
        self.palette(&previous_pose, &mut palette);
        self.skin_to_packed(&palette, &mut previous_mesh);
        let mut previous_time = 0.0f32;
        for frame in 1..=frame_pairs {
            let time = (frame as f32 / fps).min(total_time);
            self.sample_clip_loop_blended(
                clip,
                time,
                blend_seconds,
                &mut current_pose,
                &mut loop_scratch,
            );
            self.palette(&current_pose, &mut palette);
            self.skin_to_packed(&palette, &mut current_mesh);
            let crossed_wrap = (time / animation.duration).floor()
                > (previous_time / animation.duration).floor();
            if crossed_wrap {
                audit.wraps += 1;
            }
            for (node, (left, right)) in previous_pose.iter().zip(&current_pose).enumerate() {
                let angle = quaternion_angle_degrees(&left.r, &right.r);
                if angle > audit.max_joint_angle_degrees {
                    audit.max_joint_angle_degrees = angle;
                    audit.max_joint_node = node;
                    audit.max_joint_frame = frame;
                }
                if crossed_wrap {
                    audit.wrap_joint_angle_degrees = audit.wrap_joint_angle_degrees.max(angle);
                }
            }
            for vertex in 0..self.vertices.len() {
                let offset = vertex * SKIN_VERTEX_FLOATS;
                let delta = point_distance(
                    &previous_mesh[offset..offset + 3],
                    &current_mesh[offset..offset + 3],
                );
                if delta > audit.max_vertex_delta {
                    audit.max_vertex_delta = delta;
                    audit.max_vertex = vertex;
                    audit.max_vertex_frame = frame;
                }
                if crossed_wrap {
                    audit.wrap_vertex_delta = audit.wrap_vertex_delta.max(delta);
                }
            }
            std::mem::swap(&mut previous_pose, &mut current_pose);
            std::mem::swap(&mut previous_mesh, &mut current_mesh);
            previous_time = time;
        }
        audit
    }

    /// Rank each node by its largest consecutive authored-frame rotation.
    pub fn temporal_joint_outliers(
        &self,
        clip: usize,
        fps: f32,
    ) -> Vec<SkinJointTemporalOutlier> {
        let Some(animation) = self.clips.get(clip) else {
            return Vec::new();
        };
        if !fps.is_finite() || fps <= 0.0 {
            return Vec::new();
        }
        let frames = (animation.duration * fps).round().max(1.0) as usize;
        let before_wrap = animation.duration - (1.0 / fps).min(animation.duration) * 1.0e-4;
        let mut prior = PoseBuffer::new();
        let mut current = PoseBuffer::new();
        let mut outliers = vec![SkinJointTemporalOutlier::default(); self.nodes.len()];
        for (node, outlier) in outliers.iter_mut().enumerate() {
            outlier.node = node;
        }
        for frame in 0..frames {
            let time = ((frame + 1) as f32 / fps).min(before_wrap).max(0.0);
            self.sample_clip(clip, time, &mut current);
            if frame > 0 {
                for (node, (left, right)) in prior.iter().zip(&current).enumerate() {
                    let left_length = (left.r.x * left.r.x
                        + left.r.y * left.r.y
                        + left.r.z * left.r.z
                        + left.r.w * left.r.w)
                        .sqrt()
                        .max(f32::EPSILON);
                    let right_length = (right.r.x * right.r.x
                        + right.r.y * right.r.y
                        + right.r.z * right.r.z
                        + right.r.w * right.r.w)
                        .sqrt()
                        .max(f32::EPSILON);
                    let dot = ((left.r.x * right.r.x
                        + left.r.y * right.r.y
                        + left.r.z * right.r.z
                        + left.r.w * right.r.w)
                        / (left_length * right_length))
                        .abs()
                        .clamp(-1.0, 1.0);
                    let angle = 2.0 * dot.acos() * 180.0 / std::f32::consts::PI;
                    if angle > outliers[node].angle_degrees {
                        outliers[node].angle_degrees = angle;
                        outliers[node].frame = frame;
                    }
                }
            }
            std::mem::swap(&mut prior, &mut current);
        }
        outliers.sort_by(|left, right| right.angle_degrees.total_cmp(&left.angle_degrees));
        outliers
    }

    /// Weight hygiene for AUTO-rigged meshes (SkinTokens/UniRig): prune
    /// influences below `threshold`, and when one joint clearly dominates
    /// (weight ≥ `harden_at`) drop the stragglers entirely; renormalize.
    ///
    /// Why: auto-skinning leaves faint cross-limb influences — a crotch
    /// vertex 0.9 left-hip / 0.1 right-hip sags toward the other leg the
    /// moment the legs separate, reading as glitch webbing between the
    /// thighs mid-stride. Hand-authored rigs don't need this (their weights
    /// are already clean), so it is an opt-in host call, not a parse step.
    /// Returns how many influences were culled.
    pub fn prune_weights(&mut self, threshold: f32, harden_at: f32) -> usize {
        let mut culled = 0;
        for v in &mut self.vertices {
            let dominant_index = (0..4)
                .max_by(|a, b| v.weights[*a].partial_cmp(&v.weights[*b]).unwrap())
                .unwrap_or(0);
            let dominant = v.weights[dominant_index];
            for (k, w) in v.weights.iter_mut().enumerate() {
                if *w > 0.0
                    && k != dominant_index
                    && (*w < threshold || dominant >= harden_at)
                {
                    *w = 0.0;
                    culled += 1;
                }
            }
            let total: f32 = v.weights.iter().sum();
            if total > 0.0 {
                for w in v.weights.iter_mut() {
                    *w /= total;
                }
            } else {
                // Everything pruned (degenerate input): keep the dominant.
                v.weights = [0.0; 4];
                v.weights[dominant_index] = 1.0;
            }
        }
        culled
    }
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }
    pub fn indices(&self) -> &[u32] {
        &self.indices
    }

    /// First clip whose name contains `needle` (ASCII case-insensitive).
    pub fn clip_index(&self, needle: &str) -> Option<usize> {
        // Compared in place: hosts resolve clips per character per frame.
        let needle = needle.as_bytes();
        self.clips.iter().position(|c| {
            needle.is_empty() || c.name.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
        })
    }

    /// Clip whose authored name exactly matches `name`, ignoring ASCII case.
    ///
    /// Action overlays use this resolver: substring matching can select an
    /// aiming loop when the caller requested its similarly named fire shot.
    pub fn clip_index_exact(&self, name: &str) -> Option<usize> {
        self.clips
            .iter()
            .position(|clip| clip.name.eq_ignore_ascii_case(name))
    }

    /// First clip matching any of `names`, tried in order — the resolver for
    /// an animation STATE against this rig's vocabulary (P4: hosts feed it
    /// `AnimState::clip_candidates()`; a miss across the whole list means
    /// "use the part-pose choreography fallback"). Order matters: the caller
    /// lists its best fit first, so a rig with both `jump_start` and `jump`
    /// lands on the intended one.
    pub fn clip_index_any(&self, names: &[&str]) -> Option<usize> {
        names.iter().find_map(|n| self.clip_index(n))
    }

    /// The rig's gait pair — (idle, walk) clip indices resolved through
    /// [`GAIT_IDLE_CLIPS`]/[`GAIT_WALK_CLIPS`]. One resolver shared by the
    /// sandbox cast loader AND the offline shadow baker (tools/ao_bake), so
    /// the pose set a `.shadowsdf` sidecar was baked from is the pose set
    /// the runtime animates — the two picking different clips would be an
    /// invisible wrong-shadow bug, not an error. `None` = no recognisable
    /// gait; such a rig gets no baked silhouette atlas.
    pub fn gait_clips(&self) -> Option<(usize, usize)> {
        Some((
            self.clip_index_any(GAIT_IDLE_CLIPS)?,
            self.clip_index_any(GAIT_WALK_CLIPS)?,
        ))
    }

    /// Runtime display fallback for generated rigs without locomotion. The
    /// neutral clip is internal derived state, never serialized as authored
    /// animation metadata or advertised as a walking capability.
    pub fn display_gait_clips(&mut self) -> (usize, usize) {
        let idle = self.clip_index_any(GAIT_IDLE_CLIPS);
        let walk = self.clip_index_any(GAIT_WALK_CLIPS);
        if let (Some(idle), Some(walk)) = (idle, walk) { return (idle, walk); }
        let rest = if let Some(rest) = self.clip_index("__makepad_display_rest") { rest } else {
            let rest = self.clips.len();
            self.clips.push(AnimClip { name: "__makepad_display_rest".into(), duration: 1.0, channels: Vec::new() });
            rest
        };
        (idle.unwrap_or(rest), walk.unwrap_or(rest))
    }

    /// This rig's clip for one gameplay [`ClipRole`], resolved through the
    /// shared vocabulary and the role's fallback chain. `None` means the
    /// rig has nothing for it — a rigid GLB with no clips answers `None`
    /// for every role and is still a perfectly good piece.
    pub fn role_clip(&self, role: ClipRole) -> Option<usize> {
        let mut next = Some(role);
        while let Some(r) = next {
            if let Some(i) = self.clip_index_any(r.names()) {
                return Some(i);
            }
            next = r.fallback();
        }
        None
    }

    /// [`Self::role_clip`], with the clip name the CONTENT authored for this
    /// role tried first — exactly, then as a substring. Empty `authored`
    /// means "the content named none", which is the ordinary case.
    pub fn role_clip_authored(&self, role: ClipRole, authored: &str) -> Option<usize> {
        let authored = authored.trim();
        if !authored.is_empty() {
            if let Some(i) = self
                .clip_index_exact(authored)
                .or_else(|| self.clip_index(authored))
            {
                return Some(i);
            }
        }
        self.role_clip(role)
    }

    /// CPU-skin the SDF-shadow-bake pose set: the idle stance at t = 0 plus
    /// the walk cycle at [`crate::shadow_sdf::SDF_GAIT_PHASES`] evenly
    /// spaced stations, each as a packed [`SKIN_VERTEX_FLOATS`] stream
    /// ([`Self::skin_to_packed`]). This IS the `.shadowsdf` rig sidecar's
    /// bake input (tools/ao_bake via [`crate::shadow_sdf::bake_rig_atlas`]);
    /// the parity tests reconstruct the same set to prove a sidecar equals
    /// the bake byte for byte.
    pub fn shadow_pose_meshes(&self, idle: usize, walk: usize) -> Vec<Vec<f32>> {
        let walk_dur = self.clips.get(walk).map_or(0.01, |c| c.duration).max(0.01);
        let mut pose = PoseBuffer::new();
        let mut pal: Vec<Mat4f> = Vec::new();
        let mut meshes = Vec::with_capacity(1 + crate::shadow_sdf::SDF_GAIT_PHASES);
        let mut skin_at = |clip: usize, t: f32, meshes: &mut Vec<Vec<f32>>| {
            self.sample_clip(clip, t, &mut pose);
            self.palette(&pose, &mut pal);
            let mut vertices = Vec::new();
            self.skin_to_packed(&pal, &mut vertices);
            meshes.push(vertices);
        };
        skin_at(idle, 0.0, &mut meshes);
        for k in 0..crate::shadow_sdf::SDF_GAIT_PHASES {
            let t = k as f32 / crate::shadow_sdf::SDF_GAIT_PHASES as f32 * walk_dur;
            skin_at(walk, t, &mut meshes);
        }
        meshes
    }

    pub fn rest_pose(&self) -> PoseBuffer {
        self.nodes.iter().map(|n| n.rest).collect()
    }

    /// Ground speed the walk `clip` depicts at playback rate 1, in the
    /// model's own units per second — the number that makes stride-matched
    /// locomotion possible for ANY rig: playback rate = ground_speed / this,
    /// and the feet stay planted at every travel speed (play-session-1
    /// entry 20, "the walking ANIMATION is too fast" — for every walker).
    ///
    /// Method: the support foot, whatever the rig calls it. Candidates are
    /// the clip-animated nodes whose rest origin sits in the lower body;
    /// each carries a probe at its rest ground reach, so a hip-pivoted
    /// block leg (kenney mini rigs have no foot bones) measures exactly
    /// like a real foot bone. Across one sampled cycle the lowest probe is
    /// the support; the median planar speed of the support probe between
    /// consecutive samples with the SAME support (excludes swap frames) is
    /// the depicted ground speed. `None` when the clip animates no
    /// lower-body node or the measurement is degenerate — callers keep
    /// their heuristic.
    pub fn walk_clip_ground_speed(&self, clip_index: usize) -> Option<f32> {
        let track = self.support_track(clip_index)?;
        let mut speeds: Vec<(f32, f32)> = Vec::new();
        for pair in track.samples.windows(2) {
            if let [Some((prev_node, pp)), Some((node, p))] = pair {
                if prev_node == node {
                    let (dx, dz) = (p.x - pp.x, p.z - pp.z);
                    speeds.push(((dx * dx + dz * dz).sqrt() / track.dt, p.y.max(pp.y)));
                }
            }
        }
        if speeds.len() < SUPPORT_STEPS / 4 {
            return None;
        }
        // Only a foot on the ground carries the body: a bounding sprint's
        // flight phase (both feet up, the lower one swinging forward) must
        // not count as support.
        let floor = speeds.iter().map(|s| s.1).fold(f32::MAX, f32::min);
        let planted: Vec<f32> = speeds.iter().filter(|s| s.1 <= floor + track.height * 0.03).map(|s| s.0).collect();
        let median = |mut v: Vec<f32>| { v.sort_by(|a, b| a.total_cmp(b)); v[v.len() / 2] };
        let all = median(speeds.iter().map(|s| s.0).collect());
        let v = if planted.len() >= SUPPORT_STEPS / 8 { all.max(median(planted)) } else { all };
        (v > 1.0e-3).then_some(v)
    }

    /// The way the walk `clip` carries its body, as a unit planar direction
    /// in the model's own space: which way the rig FACES when it walks.
    ///
    /// A walk cycle says it with its feet: a planted foot holds the ground
    /// while the body passes over it, so in a cycle played on the spot the
    /// support foot slides BACK under the body, and in a clip with root
    /// travel the root moves forward over a still foot. Travel is the root's
    /// displacement over the cycle minus the planted foot's slide (the same
    /// support probe as [`Self::walk_clip_ground_speed`]), which reads both
    /// kinds and any mix. This is an asset fact, measured once per rig: a
    /// pack's +Z-front walker and a -Z-front one built here differ only in
    /// which way their feet push. `None` for a rig without a skeleton
    /// hierarchy, when the clip animates no lower body, or when the cycle
    /// carries the body less than 5% of its height.
    pub fn walk_clip_forward(&self, clip_index: usize) -> Option<Vec3f> {
        // Only a skeleton walks with feet. A vertex-animated import (Quake's
        // models) has a flat "joint" per vertex: its lowest vertex hops from
        // one to another and read both ways round on models that face alike.
        if !self.joint_nodes.iter().any(|&n| self.nodes[n].parent.is_some_and(|p| self.joint_nodes.contains(&p))) {
            return None;
        }
        let track = self.support_track(clip_index)?;
        let floor = track.samples.iter().flatten().map(|(_, p)| p.y).fold(f32::MAX, f32::min);
        let mut slide = Vec3f::default();
        let mut planted = 0;
        for pair in track.samples.windows(2) {
            if let [Some((prev_node, pp)), Some((node, p))] = pair {
                if prev_node == node && p.y.max(pp.y) <= floor + track.height * 0.03 {
                    slide.x += p.x - pp.x;
                    slide.z += p.z - pp.z;
                    planted += 1;
                }
            }
        }
        // Root travel: the skeleton root's origin at the cycle's end against
        // its start (zero for a cycle played on the spot). Only a root that
        // carries a skeleton counts: a vertex-animated import's "joints" are
        // its vertices, flat, and one of them moving says nothing.
        let root = self.joint_nodes.iter().copied().find(|&n| {
            self.nodes[n].parent.map_or(true, |p| !self.joint_nodes.contains(&p))
                && self.joint_nodes.iter().any(|&c| self.nodes[c].parent == Some(n))
        });
        let mut travel = Vec3f::default();
        if let Some(root) = root {
            let mut pose = self.rest_pose();
            let at = |pose: &PoseBuffer| self.node_mesh_transform(pose, root).map(|m| Vec3f { x: m.v[12], y: 0.0, z: m.v[14] });
            self.sample_clip_clamped(clip_index, 0.0, &mut pose);
            let from = at(&pose);
            let duration = self.clips[clip_index].duration;
            self.sample_clip_clamped(clip_index, duration, &mut pose);
            if let (Some(from), Some(to)) = (from, at(&pose)) {
                travel = Vec3f { x: to.x - from.x, y: 0.0, z: to.z - from.z };
            }
        }
        if planted < SUPPORT_STEPS / 8 && travel.length() < 1.0e-6 {
            return None;
        }
        let carried = Vec3f { x: travel.x - slide.x, y: 0.0, z: travel.z - slide.z };
        let length = carried.length();
        (length > track.height * 0.05).then(|| carried.scale(1.0 / length))
    }

    /// The way the rig's toes point in its rest pose, as a unit planar
    /// direction in the model's own space: from each joint named for a toe
    /// to its parent (the foot), the two feet averaged. The face of a rig
    /// with feet but no walk to read (a kart driver, a seated pose).
    /// `None` without toe joints or when they point nowhere along the ground.
    pub fn rest_toes_forward(&self) -> Option<Vec3f> {
        let rest = self.rest_pose();
        let at = |n: usize| self.node_mesh_transform(&rest, n).map(|m| Vec3f { x: m.v[12], y: 0.0, z: m.v[14] });
        let mut sum = Vec3f::default();
        let mut feet = 0;
        for &toe in &self.joint_nodes {
            if !self.nodes[toe].name.to_ascii_lowercase().contains("toe") {
                continue;
            }
            let Some(foot) = self.nodes[toe].parent else { continue };
            if let (Some(t), Some(f)) = (at(toe), at(foot)) {
                sum.x += t.x - f.x;
                sum.z += t.z - f.z;
                feet += 1;
            }
        }
        let length = sum.length();
        (feet > 0 && length > 1.0e-4).then(|| sum.scale(1.0 / length))
    }

    /// One sampled cycle of the walk `clip`'s support foot, whatever the rig
    /// calls it. Candidates are the clip-animated nodes whose rest origin
    /// sits in the lower body; each carries a probe at its rest ground
    /// reach, so a hip-pivoted block leg (kenney mini rigs have no foot
    /// bones) measures exactly like a real foot bone. At each of
    /// [`SUPPORT_STEPS`] + 1 samples the lowest probe is the support.
    fn support_track(&self, clip_index: usize) -> Option<SupportTrack> {
        let clip = self.clips.get(clip_index)?;
        if clip.duration <= 1.0e-3 {
            return None;
        }
        let rest = self.rest_pose();
        let origins: Vec<Vec3f> = (0..self.nodes.len())
            .map(|i| {
                self.node_mesh_transform(&rest, i)
                    .map(|m| Vec3f { x: m.v[12], y: m.v[13], z: m.v[14] })
                    .unwrap_or_default()
            })
            .collect();
        // The skeleton's own extent: a model whose rigid parts are separate
        // nodes (antennae, hats) must not stretch the "lower body" band up
        // to the hips, whose bob then won the support test.
        let skeleton: Vec<usize> = if self.joint_nodes.is_empty() { (0..origins.len()).collect() } else { self.joint_nodes.clone() };
        let min_y = skeleton.iter().map(|&i| origins[i].y).fold(f32::MAX, f32::min);
        let max_y = skeleton.iter().map(|&i| origins[i].y).fold(f32::MIN, f32::max);
        let height = max_y - min_y;
        if !(height > 1.0e-3) {
            return None;
        }
        let animated: std::collections::HashSet<usize> =
            clip.channels.iter().map(|c| c.node).collect();
        // (node, rest ground reach below its origin)
        // Feet first: the bottom fifth of the skeleton. The wider band is
        // the fallback for rigs without animated nodes that low; with it,
        // an A-pose rest let the hanging hands (far below their rest) win
        // the support test and the measured stride came out near zero.
        let band = |f: f32| -> Vec<(usize, f32)> {
            origins
                .iter()
                .enumerate()
                .filter(|(i, o)| animated.contains(i) && o.y - min_y < height * f)
                .map(|(i, o)| (i, o.y - min_y))
                .collect()
        };
        let mut candidates = band(0.2);
        if candidates.len() < 2 {
            candidates = band(0.45);
        }
        if candidates.is_empty() {
            return None;
        }
        let dt = clip.duration / SUPPORT_STEPS as f32;
        let mut pose = self.rest_pose();
        let mut samples = Vec::with_capacity(SUPPORT_STEPS + 1);
        for s in 0..=SUPPORT_STEPS {
            self.sample_clip(clip_index, s as f32 * dt, &mut pose);
            let mut support: Option<(usize, Vec3f)> = None;
            for (node, reach) in &candidates {
                let Some(m) = self.node_mesh_transform(&pose, *node) else {
                    continue;
                };
                let p = mat4_mul_point(&m, Vec3f { x: 0.0, y: -reach, z: 0.0 });
                if support.map_or(true, |(_, sp)| p.y < sp.y) {
                    support = Some((*node, p));
                }
            }
            samples.push(support);
        }
        Some(SupportTrack { height, dt, samples })
    }

    /// Reset translation on every skeleton root to its rest value while
    /// preserving all authored rotations and child motion.
    ///
    /// Playable controllers use this after sampling a jump so root travel is
    /// applied exactly once by the host transform. Multiple disconnected
    /// skin roots are supported; malformed pose buffers fail closed.
    pub fn strip_skeleton_root_translation(&self, pose: &mut PoseBuffer) {
        if pose.len() != self.nodes.len() {
            return;
        }
        for &node in &self.joint_nodes {
            let parent_is_joint = self.nodes[node]
                .parent
                .is_some_and(|parent| self.joint_nodes.contains(&parent));
            if !parent_is_joint {
                pose[node].t = self.nodes[node].rest.t;
            }
        }
    }

    /// Sample `clip` at time `t` (wrapping) over the rest pose.
    pub fn sample_clip(&self, clip: usize, t: f32, out: &mut PoseBuffer) {
        out.clear();
        out.extend(self.nodes.iter().map(|n| n.rest));
        let Some(clip) = self.clips.get(clip) else { return };
        // Wrap with exact ops (floor is IEEE-exact).
        let t = if t.is_finite() {
            t - (t / clip.duration).floor() * clip.duration
        } else {
            0.0
        };
        for ch in &clip.channels {
            if ch.node >= out.len() || ch.times.is_empty() {
                continue;
            }
            ch.apply_at(t, &mut out[ch.node]);
        }
    }

    /// Sample a looping clip while smoothing its authored tail into its head.
    ///
    /// Generated locomotion clips are not guaranteed to key an identical
    /// first and last pose. A plain modulo clock exposes that mismatch as one
    /// violent frame on every cycle. During the final `blend_seconds` this
    /// sampler smoothly converges on the first pose, making the value at the
    /// end of the cycle equal to the value after wrap. The easing has zero
    /// slope at both ends, so entering the repair window does not add another
    /// corner. The source model, channels and key data are never modified.
    ///
    /// The repair window is capped at half the clip duration. Invalid or
    /// non-positive blend lengths preserve [`Self::sample_clip`] exactly.
    /// `scratch` is caller-owned so steady-state game sampling allocates no
    /// temporary pose per frame.
    pub fn sample_clip_loop_blended(
        &self,
        clip: usize,
        t: f32,
        blend_seconds: f32,
        out: &mut PoseBuffer,
        scratch: &mut PoseBuffer,
    ) {
        self.sample_clip(clip, t, out);
        let Some(animation) = self.clips.get(clip) else {
            return;
        };
        if !blend_seconds.is_finite() || blend_seconds <= 0.0 {
            return;
        }
        let blend_seconds = blend_seconds.min(animation.duration * 0.5);
        if blend_seconds <= f32::EPSILON {
            return;
        }
        let wrapped = if t.is_finite() {
            t - (t / animation.duration).floor() * animation.duration
        } else {
            0.0
        };
        let blend_start = animation.duration - blend_seconds;
        if wrapped < blend_start {
            return;
        }

        self.sample_clip(clip, 0.0, scratch);
        let linear = ((wrapped - blend_start) / blend_seconds).clamp(0.0, 1.0);
        let weight = linear * linear * (3.0 - 2.0 * linear);
        for (pose, head) in out.iter_mut().zip(scratch.iter()) {
            pose.t.x += (head.t.x - pose.t.x) * weight;
            pose.t.y += (head.t.y - pose.t.y) * weight;
            pose.t.z += (head.t.z - pose.t.z) * weight;
            pose.r = nlerp(pose.r, head.r, weight);
            pose.s.x += (head.s.x - pose.s.x) * weight;
            pose.s.y += (head.s.y - pose.s.y) * weight;
            pose.s.z += (head.s.z - pose.s.z) * weight;
        }
    }

    /// Sample a one-shot clip over the rest pose, holding its terminal key
    /// after completion instead of wrapping to the beginning.
    pub fn sample_clip_clamped(&self, clip: usize, t: f32, out: &mut PoseBuffer) {
        out.clear();
        out.extend(self.nodes.iter().map(|node| node.rest));
        let Some(animation) = self.clips.get(clip) else {
            return;
        };
        let t = if t.is_nan() {
            0.0
        } else {
            t.clamp(0.0, animation.duration)
        };
        for channel in &animation.channels {
            if channel.node >= out.len() || channel.times.is_empty() {
                continue;
            }
            channel.apply_at(t, &mut out[channel.node]);
        }
    }

    /// Overlay keyed channels from `clip` onto `pose` inside `mask`.
    ///
    /// Time is clamped rather than wrapped, which keeps a one-shot action on
    /// its final authored key. Only the TRS component actually keyed by the
    /// clip is written: unkeyed components and every node outside `mask`
    /// remain bit-for-bit identical to the base pose. Callers that want a
    /// rest-pose base can pass [`Self::rest_pose`].
    ///
    /// Invalid clip indices or buffers not built for this model fail closed
    /// and leave `pose` unchanged.
    pub fn overlay_clip_masked(
        &self,
        clip: usize,
        t: f32,
        mask: &[bool],
        pose: &mut PoseBuffer,
    ) -> bool {
        let Some(clip) = self.clips.get(clip) else {
            return false;
        };
        if mask.len() != self.nodes.len() || pose.len() != self.nodes.len() {
            return false;
        }
        let t = if t.is_nan() {
            0.0
        } else {
            t.clamp(0.0, clip.duration)
        };
        for channel in &clip.channels {
            if channel.node < pose.len()
                && mask[channel.node]
                && !channel.times.is_empty()
            {
                channel.apply_at(t, &mut pose[channel.node]);
            }
        }
        true
    }

    /// `out = a*(1-w) + b*w` per node (positions/scales lerp, rotations nlerp).
    pub fn blend_pose(a: &PoseBuffer, b: &PoseBuffer, w: f32, out: &mut PoseBuffer) {
        out.clear();
        for (pa, pb) in a.iter().zip(b.iter()) {
            out.push(NodeTrs {
                t: Vec3f {
                    x: pa.t.x + (pb.t.x - pa.t.x) * w,
                    y: pa.t.y + (pb.t.y - pa.t.y) * w,
                    z: pa.t.z + (pb.t.z - pa.t.z) * w,
                },
                r: nlerp(pa.r, pb.r, w),
                s: Vec3f {
                    x: pa.s.x + (pb.s.x - pa.s.x) * w,
                    y: pa.s.y + (pb.s.y - pa.s.y) * w,
                    z: pa.s.z + (pb.s.z - pa.s.z) * w,
                },
            });
        }
    }

    /// Joint palette for a pose: `inv(global(mesh_node)) * global(joint) * ibm`.
    pub fn palette(&self, pose: &PoseBuffer, out: &mut Vec<Mat4f>) {
        // Scratch kept per thread: a palette is built per character per frame.
        thread_local! { static GLOBALS: std::cell::RefCell<Vec<Option<Mat4f>>> = const { std::cell::RefCell::new(Vec::new()) }; }
        GLOBALS.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        let globals: &mut Vec<Option<Mat4f>> = &mut scratch;
        globals.clear();
        globals.resize(self.nodes.len(), None);
        fn global(
            nodes: &[Node],
            pose: &PoseBuffer,
            globals: &mut Vec<Option<Mat4f>>,
            i: usize,
        ) -> Mat4f {
            if let Some(m) = &globals[i] {
                return *m;
            }
            let local = trs_to_mat4(pose.get(i).unwrap_or(&nodes[i].rest));
            let m = match nodes[i].parent {
                Some(p) => Mat4f::mul(&global(nodes, pose, globals, p), &local),
                None => local,
            };
            globals[i] = Some(m);
            m
        }
        let mesh_inv = global(&self.nodes, pose, globals, self.mesh_node).invert();
        out.clear();
        for (j, node) in self.joint_nodes.iter().enumerate() {
            let g = global(&self.nodes, pose, globals, *node);
            out.push(Mat4f::mul(&Mat4f::mul(&mesh_inv, &g), &self.inverse_bind[j]));
        }
        });
    }

    /// The skinning matrix [`Self::palette`] gives the joint at `node` for
    /// `pose` (mesh space, bind to posed): what every vertex bound to that
    /// joint goes through. A part that rides the joint takes the same
    /// matrix, so it moves exactly with the skin. `None` for a non-joint.
    pub fn joint_skin_matrix(&self, pose: &PoseBuffer, node: usize) -> Option<Mat4f> {
        let j = self.joint_nodes.iter().position(|&n| n == node)?;
        let global = |mut i: usize| -> Mat4f {
            let mut m = Mat4f::identity();
            loop {
                let local = trs_to_mat4(pose.get(i).unwrap_or(&self.nodes[i].rest));
                m = Mat4f::mul(&local, &m);
                match self.nodes[i].parent { Some(p) => i = p, None => return m }
            }
        };
        let mesh_inv = global(self.mesh_node).invert();
        Some(Mat4f::mul(&Mat4f::mul(&mesh_inv, &global(node)), &self.inverse_bind[j]))
    }

    /// CPU-skin into the packed `geom.GameMeshVertexAo` layout the prop
    /// shader draws ([`SKIN_VERTEX_FLOATS`] floats/vertex).
    ///
    /// No longer the per-frame path — characters skin on the GPU against
    /// [`Self::rest_gpu_packed`] + a palette texture. This stays for the
    /// consumers that want an actual posed mesh on the CPU: the rotational
    /// shadow bake (one skin per character per sun era) and the tests that
    /// pin the GPU formula to this one.
    pub fn skin_to_packed(&self, palette: &[Mat4f], out: &mut Vec<f32>) {
        out.clear();
        out.reserve(self.vertices.len() * SKIN_VERTEX_FLOATS);
        for v in &self.vertices {
            let mut pos = Vec3f::default();
            let mut normal = Vec3f::default();
            for k in 0..4 {
                let w = v.weights[k];
                if w == 0.0 {
                    continue;
                }
                let Some(m) = palette.get(v.joints[k] as usize) else {
                    continue;
                };
                let p = mat4_mul_point(m, v.pos);
                let n = soft_deform::affine_normal(m, v.normal);
                pos.x += p.x * w;
                pos.y += p.y * w;
                pos.z += p.z * w;
                normal.x += n.x * w;
                normal.y += n.y * w;
                normal.z += n.z * w;
            }
            let len = (normal.x * normal.x + normal.y * normal.y + normal.z * normal.z).sqrt();
            if len > 1.0e-8 {
                normal.x /= len;
                normal.y /= len;
                normal.z /= len;
            }
            let (ox, oy) = oct_encode(normal);
            out.extend_from_slice(&[
                pos.x,
                pos.y,
                pos.z,
                makepad_draw::pack_pair_f16(ox, oy),
                makepad_draw::pack_pair_f16(v.uv[0], v.uv[1]),
                makepad_draw::pack_unorm8x4(1.0, 1.0, 1.0, 1.0),
                // AO-atlas uv. Characters carry no baked occlusion — they
                // deform, so a bake would be wrong the moment they moved —
                // but they SHARE the prop shader, so they must match its
                // vertex layout exactly. Omitting this lane made every
                // character render at the wrong stride: a shattered fan of
                // spikes, because each vertex read one float into the next.
                // `ao_enabled` is 0 for them, so the value is never sampled.
                0.0,
            ]);
        }
    }

    /// Cheap identity of the rest mesh (FNV-1a over positions, normals, uvs,
    /// influences and topology). Stamped into [`SkinRestGpu`] so a disk-cached
    /// bake is ignored the moment the asset changes.
    pub fn rest_hash(&self) -> u64 {
        *self.rest_hash_cache.get_or_init(|| self.rest_hash_compute())
    }

    fn rest_hash_compute(&self) -> u64 {
        fn eat(mut h: u64, bytes: &[u8]) -> u64 {
            for b in bytes {
                h = (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        }
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for v in &self.vertices {
            for f in [
                v.pos.x, v.pos.y, v.pos.z, v.normal.x, v.normal.y, v.normal.z, v.uv[0], v.uv[1],
            ] {
                h = eat(h, &f.to_le_bytes());
            }
            for j in v.joints {
                h = eat(h, &j.to_le_bytes());
            }
            for w in v.weights {
                h = eat(h, &w.to_le_bytes());
            }
        }
        for i in &self.indices {
            h = eat(h, &i.to_le_bytes());
        }
        h
    }

    /// Build the rig's GPU rest bundle: the REST mesh chart-split and packed
    /// into the `geom.GameMeshVertexSkin` layout ([`SKIN_GPU_VERTEX_FLOATS`]
    /// floats/vertex — position, octahedral normal, colormap uv, 4 u8 joint
    /// indices, 4 unorm8 weights, unorm16x2 AO-atlas uv) plus the rest-pose
    /// AO atlas those uvs index. Uploaded ONCE per rig; the vertex shader
    /// blends it against a palette texture, so a character's per-frame cost
    /// is its joint palette.
    ///
    /// AO is a CHART TEXTURE ([`crate::ao_atlas::bake_into`]), not per-vertex:
    /// per-vertex occlusion interpolates across whole triangles, so on
    /// low-poly heads an ear's darkness smeared over the skull dome — the
    /// same failure that moved the props to the atlas. Baked on the REST pose
    /// once per rig: topology never changes, so the occlusion rides the
    /// skinned surface through every pose — an armpit stays an armpit
    /// mid-swing. Deterministic, but NOT free (hundreds of ms for a hero
    /// rig): callers that load at runtime should cache the bundle on disk
    /// ([`SkinRestGpu::to_bytes`]) keyed by [`Self::rest_hash`].
    ///
    /// Weight quantization is compensated: the largest weight absorbs the
    /// rounding so the four u8s sum to exactly 255, keeping the blended
    /// position an affine combination (a lossy sum visibly shrinks or grows
    /// the mesh where four influences meet).
    pub fn rest_gpu(&self) -> SkinRestGpu {
        // u8 joint indices; a rig this large would need a wider lane, and
        // silently wrapping would scramble the mesh.
        assert!(self.joint_nodes.len() <= 256, "rig exceeds u8 joint indices");
        let mut positions: Vec<Vec3f> = self.vertices.iter().map(|v| v.pos).collect();
        let mut normals: Vec<Vec3f> = self.vertices.iter().map(|v| v.normal).collect();
        let mut indices = self.indices.clone();
        let (mut min, mut max) = (
            Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX },
            Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN },
        );
        for p in &positions {
            min.x = min.x.min(p.x);
            min.y = min.y.min(p.y);
            min.z = min.z.min(p.z);
            max.x = max.x.max(p.x);
            max.y = max.y.max(p.y);
            max.z = max.z.max(p.z);
        }
        let mut atlas = crate::ao_atlas::AoAtlas::new(SKIN_AO_ATLAS);
        // Single-rig atlas: scale charts up until the texture is spent.
        atlas.fill = true;
        let baked = crate::ao_atlas::bake_into(
            &mut atlas, &mut positions, &mut normals, &mut indices, min, max,
        );
        let mut out = Vec::with_capacity(positions.len() * SKIN_GPU_VERTEX_FLOATS);
        for (i, src) in baked.source_vertex.iter().enumerate() {
            // Chart seams duplicate vertices; influences, uv and weights are
            // carried from the source vertex so a split vertex blends to the
            // exact same position its original did.
            let v = &self.vertices[*src as usize];
            let mut q = [0u32; 4];
            let mut total = 0u32;
            for k in 0..4 {
                q[k] = (v.weights[k].clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
                total += q[k];
            }
            if total > 0 {
                let largest = (0..4).max_by_key(|k| q[*k]).unwrap();
                q[largest] = (q[largest] + 255).saturating_sub(total).min(255);
            }
            let (ox, oy) = oct_encode(normals[i]);
            out.extend_from_slice(&[
                positions[i].x,
                positions[i].y,
                positions[i].z,
                makepad_draw::pack_pair_f16(ox, oy),
                makepad_draw::pack_pair_f16(v.uv[0], v.uv[1]),
                makepad_draw::pack_unorm8x4(
                    v.joints[0] as f32 / 255.0,
                    v.joints[1] as f32 / 255.0,
                    v.joints[2] as f32 / 255.0,
                    v.joints[3] as f32 / 255.0,
                ),
                makepad_draw::pack_unorm8x4(
                    q[0] as f32 / 255.0,
                    q[1] as f32 / 255.0,
                    q[2] as f32 / 255.0,
                    q[3] as f32 / 255.0,
                ),
                // unorm16x2, NOT an f16 pair: f16 spacing near 1.0 is a full
                // texel of the atlas (see model::pack_ao_uv).
                crate::model::pack_ao_uv(baked.ao_uv[i][0], baked.ao_uv[i][1]),
                makepad_draw::pack_unorm8x4(v.color[0],v.color[1],v.color[2],v.color[3]),
                *src as f32,
            ]);
        }
        SkinRestGpu {
            vertices: out,
            indices,
            source: baked.source_vertex,
            ao_size: atlas.size,
            ao_pixels: atlas.pixels,
            source_hash: self.rest_hash(),
        }
    }

    /// [`Self::rest_gpu`] without the AO bake: same packed layout, no chart
    /// split, every `ao_uv` pointing into a small all-open (white) atlas —
    /// so the shader's per-fragment AO sample reads 1.0 everywhere and the
    /// character renders correctly, just without baked self-occlusion.
    ///
    /// Exists because the bake's cost scales with mesh size and a generated
    /// mesh can be two orders of magnitude denser than the hand-authored
    /// rigs the budget was set against: a 6k-vert KayKit hero bakes in ~6s,
    /// a 412k-vert Trellis character was measured at 20+ MINUTES — an app
    /// launch cannot pay that. Callers that want real AO for a heavy rig
    /// should bake offline/off-thread and cache the bundle
    /// ([`SkinRestGpu::to_bytes`]); this is the instant fallback until that
    /// sidecar exists.
    pub fn rest_gpu_flat(&self) -> SkinRestGpu {
        assert!(self.joint_nodes.len() <= 256, "rig exceeds u8 joint indices");
        let mut out = Vec::with_capacity(self.vertices.len() * SKIN_GPU_VERTEX_FLOATS);
        for (source_vertex,v) in self.vertices.iter().enumerate() {
            // Same compensated weight quantization as rest_gpu: the largest
            // weight absorbs the rounding so the four u8s sum to 255.
            let mut q = [0u32; 4];
            let mut total = 0u32;
            for k in 0..4 {
                q[k] = (v.weights[k].clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
                total += q[k];
            }
            if total > 0 {
                let largest = (0..4).max_by_key(|k| q[*k]).unwrap();
                q[largest] = (q[largest] + 255).saturating_sub(total).min(255);
            }
            let (ox, oy) = oct_encode(v.normal);
            out.extend_from_slice(&[
                v.pos.x,
                v.pos.y,
                v.pos.z,
                makepad_draw::pack_pair_f16(ox, oy),
                makepad_draw::pack_pair_f16(v.uv[0], v.uv[1]),
                makepad_draw::pack_unorm8x4(
                    v.joints[0] as f32 / 255.0,
                    v.joints[1] as f32 / 255.0,
                    v.joints[2] as f32 / 255.0,
                    v.joints[3] as f32 / 255.0,
                ),
                makepad_draw::pack_unorm8x4(
                    q[0] as f32 / 255.0,
                    q[1] as f32 / 255.0,
                    q[2] as f32 / 255.0,
                    q[3] as f32 / 255.0,
                ),
                // Every vertex samples the middle of the open atlas.
                crate::model::pack_ao_uv(0.5, 0.5),
                makepad_draw::pack_unorm8x4(v.color[0],v.color[1],v.color[2],v.color[3]),
                source_vertex as f32,
            ]);
        }
        SkinRestGpu {
            source: (0..self.vertices.len() as u32).collect(),
            vertices: out,
            indices: self.indices.clone(),
            ao_size: 64,
            ao_pixels: vec![255; 64 * 64],
            source_hash: self.rest_hash(),
        }
    }

    /// Conservative model-space AABB of the mesh under `palette`, from joint
    /// positions ± each joint's rest radius (see `joint_bounds`). This is what
    /// frustum culling uses now that no posed vertices exist on the CPU: it
    /// never under-covers — a blended vertex is a convex combination of
    /// per-joint rigid images, each inside its joint's sphere.
    pub fn include_lod_bounds(&mut self,other:&SkinnedModel)->Result<(),String>{
        if self.joint_nodes!=other.joint_nodes||self.nodes.len()!=other.nodes.len()||self.mesh_node!=other.mesh_node
            ||self.nodes.iter().zip(&other.nodes).any(|(a,b)|a.name!=b.name||a.parent!=b.parent)
            ||self.inverse_bind.len()!=other.inverse_bind.len()||self.inverse_bind.iter().zip(&other.inverse_bind).any(|(a,b)|a.v.iter().zip(b.v).any(|(a,b)|(a-b).abs()>1e-5))
            ||self.joint_bounds.len()!=other.joint_bounds.len(){return Err("LOD skin hierarchy/inverse-bind map differs".into())}
        for((center,radius),(other_center,other_radius))in self.joint_bounds.iter_mut().zip(&other.joint_bounds){*radius=radius.max(*other_radius+(*center-*other_center).length());}Ok(())
    }
    pub fn include_morph_extent(&mut self,extent:f32){if extent.is_finite()&&extent>=0.0{for(_,radius)in &mut self.joint_bounds{*radius+=extent;}}}

    pub fn posed_bounds(&self, palette: &[Mat4f]) -> Option<(Vec3f, Vec3f)> {
        let mut min = Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX };
        let mut max = Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN };
        let mut any = false;
        for (j, (bind, radius)) in self.joint_bounds.iter().enumerate() {
            let Some(m) = palette.get(j) else { continue };
            let p = mat4_mul_point(m, *bind);
            // A sphere under an affine map becomes an ellipsoid. Each
            // coordinate extent is its row length; max-column length can
            // under-bound a sheared soft cell and incorrectly cull it.
            let extent = |row: usize| radius *
                (m.v[row].powi(2)+m.v[row+4].powi(2)+m.v[row+8].powi(2)).sqrt();
            let (rx,ry,rz)=(extent(0),extent(1),extent(2));
            min.x = min.x.min(p.x - rx);
            min.y = min.y.min(p.y - ry);
            min.z = min.z.min(p.z - rz);
            max.x = max.x.max(p.x + rx);
            max.y = max.y.max(p.y + ry);
            max.z = max.z.max(p.z + rz);
            any = true;
        }
        any.then_some((min, max))
    }
}

/// Clip names that mean "idle", tried in order, matched case-insensitively
/// by substring ([`SkinnedModel::clip_index`]): the vocabulary across the
/// shipped rigs — Kenney mini-characters say `idle`, KayKit heroes
/// `Idle`/`Unarmed_Idle`. One list, used by hosts picking animation clips
/// AND by the offline shadow baker identifying rigs, so both agree on what
/// a rig's idle stance is.
pub const GAIT_IDLE_CLIPS: &[&str] = &["idle", "unarmed_idle", "static"];

/// Clip names that mean "walk" — see [`GAIT_IDLE_CLIPS`]. Ordered best-fit
/// first: a rig with both `walk` and `run` gaits its shadow from the walk.
pub const GAIT_WALK_CLIPS: &[&str] = &["walk", "walking_a", "walking_b", "run", "running_a"];

/// Clip names that mean "travelling under its own power" — a strategy
/// piece's `move`. A superset of [`GAIT_WALK_CLIPS`] with the words a
/// VEHICLE rig uses in front, because a tank drives and a rifleman walks
/// and the state that drives both is one. (A test below pins the tail to
/// `GAIT_WALK_CLIPS` so the two can never drift.)
pub const GAIT_MOVE_CLIPS: &[&str] = &[
    "move", "drive", "roll", "walk", "walking_a", "walking_b", "run", "running_a",
];

/// Clip names that mean "shooting".
pub const GAIT_FIRE_CLIPS: &[&str] = &["fire", "shoot", "attack", "1h_melee", "melee"];

/// Clip names that mean "dying". No fallback: a rig without one must not
/// play its idle over a corpse — the host's own death handling takes over.
pub const GAIT_DIE_CLIPS: &[&str] = &["die", "death", "dead", "destroy"];

/// Clip names that mean "unfolding into something else" — an MCV becoming a
/// construction yard, a siege unit setting up.
pub const GAIT_DEPLOY_CLIPS: &[&str] = &["deploy", "unfold", "unpack", "open", "build"];

/// The STATE a host drives a rig through, and the only vocabulary that
/// resolves it. One contract, shared by everything that animates a body
/// from gameplay state — so a rig published by anyone animates in a
/// strategy round, a shooter or a sandbox with no per-game matcher.
///
/// Resolution, in order:
/// 1. the clip the CONTENT named for this role, if any
///    ([`SkinnedModel::role_clip_authored`]) — exact name first, then as a
///    substring, so `fire:Shoot` finds `Shoot` and `Shoot_Rifle` alike;
/// 2. this role's own vocabulary, case-insensitively by substring, best
///    fit first — the same rule [`SkinnedModel::clip_index`] has always
///    used;
/// 3. the role's [`ClipRole::fallback`], repeatedly.
///
/// A rig that resolves NOTHING is not an error: a rigid GLB with no clips
/// at all is a legitimate piece, it simply does not animate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipRole {
    Idle,
    Move,
    Fire,
    Die,
    Deploy,
}

impl ClipRole {
    pub const ALL: [ClipRole; 5] = [Self::Idle, Self::Move, Self::Fire, Self::Die, Self::Deploy];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Move => "move",
            Self::Fire => "fire",
            Self::Die => "die",
            Self::Deploy => "deploy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "idle" => Self::Idle,
            "move" | "walk" => Self::Move,
            "fire" | "attack" => Self::Fire,
            "die" | "death" => Self::Die,
            "deploy" => Self::Deploy,
            _ => return None,
        })
    }

    /// Names to try for this role, best fit first.
    pub fn names(self) -> &'static [&'static str] {
        match self {
            Self::Idle => GAIT_IDLE_CLIPS,
            Self::Move => GAIT_MOVE_CLIPS,
            Self::Fire => GAIT_FIRE_CLIPS,
            Self::Die => GAIT_DIE_CLIPS,
            Self::Deploy => GAIT_DEPLOY_CLIPS,
        }
    }

    /// What to try when this role's own vocabulary misses. Standing still
    /// is a truthful answer for a rig that cannot move, shoot or unfold;
    /// standing still is NOT a truthful answer for a rig that cannot die,
    /// so `Die` falls back to nothing and lets the host decide.
    pub fn fallback(self) -> Option<ClipRole> {
        match self {
            Self::Idle | Self::Die => None,
            Self::Move | Self::Fire | Self::Deploy => Some(Self::Idle),
        }
    }

    /// Does this role repeat, or does it play once and hold?
    pub fn loops(self) -> bool {
        matches!(self, Self::Idle | Self::Move)
    }
}

/// Texels one joint matrix occupies in the palette texture.
pub const PALETTE_TEXELS_PER_JOINT: usize = 3;

/// Flatten a joint palette into RGBA32F texels: [`PALETTE_TEXELS_PER_JOINT`]
/// vec4 rows per joint — the top three ROWS of the column-major matrix — so
/// the vertex shader reconstructs `m * p` as three dot products against
/// `vec4(pos, 1)`.
pub fn palette_texels(palette: &[Mat4f], out: &mut Vec<f32>) {
    for m in palette {
        let v = &m.v;
        out.extend_from_slice(&[
            v[0], v[4], v[8], v[12], //
            v[1], v[5], v[9], v[13], //
            v[2], v[6], v[10], v[14],
        ]);
    }
}

/// Floats per vertex in the packed CPU-skinned stream (`skin_to_packed`).
///
/// MUST equal `model::MODEL_VERTEX_FLOATS`: characters and props share
/// `DrawSceneSkinned`, so they share its vertex layout. Asserted below,
/// because the failure mode is a garbled mesh rather than a compile error.
pub const SKIN_VERTEX_FLOATS: usize = 7;

/// Floats per vertex in the packed GPU-skinning rest stream
/// ([`SkinnedModel::rest_gpu`], `geom.GameMeshVertexSkin`).
pub const SKIN_GPU_VERTEX_FLOATS: usize = 10;

/// AO atlas edge for one rig, texels. 128^2 holds a 1-4k-vert character's
/// charts at crease resolution; `fill` mode scales charts up to spend
/// whatever is left, so smaller rigs get denser texels, not wasted ones.
pub const SKIN_AO_ATLAS: usize = 128;

/// Magic + version for the [`SkinRestGpu`] disk sidecar. Bumped whenever the
/// vertex layout or atlas semantics change, so a stale cache is IGNORED
/// rather than drawn with the wrong stride.
const SKIN_REST_MAGIC: &[u8; 8] = b"SKINAO\x02\x00";

/// One rig's GPU rest bundle: chart-split packed vertices, topology, and the
/// rest-pose AO atlas the `ao_uv` lane indexes. Built by
/// [`SkinnedModel::rest_gpu`]; cacheable on disk via
/// [`Self::to_bytes`]/[`Self::from_bytes`] because the bake costs real time.
pub struct SkinRestGpu {
    /// [`SKIN_GPU_VERTEX_FLOATS`] floats per vertex.
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    /// For each output vertex, the source [`SkinnedModel`] vertex it came
    /// from — chart seams duplicate vertices, and this is what proves the
    /// duplicates carry identical skinning data.
    pub source: Vec<u32>,
    /// R8 atlas, `ao_size` square, 255 = open.
    pub ao_size: usize,
    pub ao_pixels: Vec<u8>,
    /// [`SkinnedModel::rest_hash`] of the mesh this was baked from.
    pub source_hash: u64,
}

impl SkinRestGpu {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            32 + self.vertices.len() * 4
                + self.indices.len() * 4
                + self.source.len() * 4
                + self.ao_pixels.len(),
        );
        out.extend_from_slice(SKIN_REST_MAGIC);
        out.extend_from_slice(&self.source_hash.to_le_bytes());
        let nverts = self.vertices.len() / SKIN_GPU_VERTEX_FLOATS;
        out.extend_from_slice(&(nverts as u32).to_le_bytes());
        out.extend_from_slice(&(self.indices.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.ao_size as u32).to_le_bytes());
        for f in &self.vertices {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for i in self.indices.iter().chain(self.source.iter()) {
            out.extend_from_slice(&i.to_le_bytes());
        }
        out.extend_from_slice(&self.ao_pixels);
        out
    }

    /// `None` on any mismatch — magic, version, or truncation. The caller
    /// must still compare `source_hash` against the live mesh's
    /// [`SkinnedModel::rest_hash`] before trusting the bundle.
    pub fn from_bytes(bytes: &[u8]) -> Option<SkinRestGpu> {
        let mut at = 0usize;
        let take = |at: &mut usize, n: usize| -> Option<&[u8]> {
            let s = bytes.get(*at..*at + n)?;
            *at += n;
            Some(s)
        };
        let magic=take(&mut at,8)?;
        let legacy=magic==b"SKINAO\x01\x00";
        if magic!=SKIN_REST_MAGIC && !legacy{return None}
        let source_hash = u64::from_le_bytes(take(&mut at, 8)?.try_into().ok()?);
        let nverts = u32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?) as usize;
        let nidx = u32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?) as usize;
        let ao_size = u32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?) as usize;
        if ao_size == 0 || ao_size > 4096 || nverts > 4_000_000 {
            return None;
        }
        // Validate the entire encoded length before trusting count fields to
        // allocate vectors. A truncated network sidecar must stay cheap.
        let encoded_stride = if legacy { 8usize } else { SKIN_GPU_VERTEX_FLOATS };
        let payload = nverts.checked_mul(encoded_stride.checked_mul(4)?)?
            .checked_add(nidx.checked_mul(4)?)?
            .checked_add(nverts.checked_mul(4)?)?
            .checked_add(ao_size.checked_mul(ao_size)?)?;
        if at.checked_add(payload)? != bytes.len() { return None; }
        let mut vertices = Vec::with_capacity(nverts * SKIN_GPU_VERTEX_FLOATS);
        for _ in 0..nverts {
            for _ in 0..if legacy{8}else{SKIN_GPU_VERTEX_FLOATS}{vertices.push(f32::from_le_bytes(take(&mut at,4)?.try_into().ok()?));}
            if legacy{vertices.extend_from_slice(&[f32::from_bits(0xffff_ffff),0.0]);}
        }
        let read_u32s = |at: &mut usize, n: usize| -> Option<Vec<u32>> {
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(u32::from_le_bytes(take(at, 4)?.try_into().ok()?));
            }
            Some(v)
        };
        let indices = read_u32s(&mut at, nidx)?;
        let source = read_u32s(&mut at, nverts)?;
        if legacy{for(i,source)in source.iter().enumerate(){vertices[i*SKIN_GPU_VERTEX_FLOATS+9]=*source as f32;}}
        let ao_pixels = take(&mut at, ao_size * ao_size)?.to_vec();
        if at != bytes.len() {
            return None;
        }
        Some(SkinRestGpu { vertices, indices, source, ao_size, ao_pixels, source_hash })
    }
}

const _: () = assert!(
    SKIN_VERTEX_FLOATS == crate::model::MODEL_VERTEX_FLOATS,
    "skinned and static meshes share one shader and must share its stride"
);

/// Octahedral normal encoding: a unit vector into two components in [-1, 1].
/// Standard sphere->octahedron->square unfolding; ~1 degree of error at f16,
/// far below what flat-shaded game geometry can show.
/// f16-pair unpack, the shader's `unpack2f16` on the CPU (tests/oracles,
/// the impostor bake's vertex normals).
pub(crate) fn unpack2f16_pub(f: f32) -> (f32, f32) {
    let half = |h: u32| -> f32 {
        let (s, e, m) = ((h >> 15) & 1, (h >> 10) & 0x1f, h & 0x3ff);
        let v = match e {
            0 => (m as f32) * (-24f32).exp2(),
            0x1f => f32::INFINITY,
            _ => (1.0 + m as f32 / 1024.0) * ((e as i32 - 15) as f32).exp2(),
        };
        if s == 1 { -v } else { v }
    };
    let b = f.to_bits();
    (half(b & 0xffff), half(b >> 16))
}

/// Octahedral decode, the shader's `oct_decode` on the CPU (tests/oracles,
/// the impostor bake's vertex normals).
pub(crate) fn oct_decode_pub(ox: f32, oy: f32) -> makepad_draw::makepad_math::Vec3f {
    let nz = 1.0 - ox.abs() - oy.abs();
    let t = (0.0 - nz).max(0.0);
    let sx = if ox >= 0.0 { 1.0 } else { -1.0 };
    let sy = if oy >= 0.0 { 1.0 } else { -1.0 };
    let v = [ox - t * sx, oy - t * sy, nz];
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    makepad_draw::makepad_math::Vec3f {
        x: v[0] / len,
        y: v[1] / len,
        z: v[2] / len,
    }
}

/// Octahedral unit-normal encode, the packer for `GameMeshVertex.nrm`.
///
/// Public because a host that builds a [`crate::StaticModel`] in memory
/// (rather than parsing a GLB) has to pack the same lane the shaders decode,
/// and a second implementation would drift.
pub fn oct_encode(n: Vec3f) -> (f32, f32) {
    let l1 = n.x.abs() + n.y.abs() + n.z.abs();
    if l1 < 1.0e-8 {
        return (0.0, 0.0);
    }
    let (x, y, z) = (n.x / l1, n.y / l1, n.z / l1);
    if z >= 0.0 {
        (x, y)
    } else {
        // Fold the lower hemisphere out across the diagonals.
        let sx = if x >= 0.0 { 1.0 } else { -1.0 };
        let sy = if y >= 0.0 { 1.0 } else { -1.0 };
        ((1.0 - y.abs()) * sx, (1.0 - x.abs()) * sy)
    }
}

fn quat_at(values: &[f32], k: usize) -> Quat {
    Quat {
        x: values[k * 4],
        y: values[k * 4 + 1],
        z: values[k * 4 + 2],
        w: values[k * 4 + 3],
    }
}

fn nlerp(a: Quat, mut b: Quat, f: f32) -> Quat {
    if a.dot(b) < 0.0 {
        b = b.neg();
    }
    let q = Quat {
        x: a.x + (b.x - a.x) * f,
        y: a.y + (b.y - a.y) * f,
        z: a.z + (b.z - a.z) * f,
        w: a.w + (b.w - a.w) * f,
    };
    let len = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
    if len > 1.0e-8 {
        Quat {
            x: q.x / len,
            y: q.y / len,
            z: q.z / len,
            w: q.w / len,
        }
    } else {
        Quat::default()
    }
}

// ------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// A rig that owns nothing but a list of clip NAMES — which is all the
    /// role vocabulary looks at.
    fn clip_named_model(names: &[&str]) -> SkinnedModel {
        SkinnedModel {
            primitives: Vec::new(),
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes: vec![Node { name: "mesh".into(), parent: None, rest: NodeTrs::default() }],
            joint_nodes: Vec::new(),
            inverse_bind: Vec::new(),
            mesh_node: 0,
            vertices: Vec::new(),
            indices: Vec::new(),
            clips: names
                .iter()
                .map(|name| AnimClip {
                    name: (*name).to_string(),
                    duration: 1.0,
                    channels: Vec::new(),
                })
                .collect(),
            skipped_unskinned: 0,
            joint_bounds: Vec::new(),
            ragdoll: None,
            soft_body: None,
        }
    }

    /// Two block legs under a hips joint, walking on the spot: each planted
    /// foot slides `-slide` along Z for half the cycle, then lifts and swings
    /// back. `slide` > 0 (feet pushed back toward -Z) walks toward +Z.
    fn walking_legs(slide: f32) -> SkinnedModel {
        let at = |x: f32, y: f32, z: f32| NodeTrs { t: Vec3f { x, y, z }, ..NodeTrs::default() };
        let mut model = SkinnedModel::from_nodes(vec![
            ("mesh".into(), None, NodeTrs::default()),
            ("hips".into(), Some(0), at(0.0, 1.0, 0.0)),
            ("foot_l".into(), Some(1), at(-0.1, -0.9, 0.0)),
            ("foot_r".into(), Some(1), at(0.1, -0.9, 0.0)),
            ("head".into(), Some(1), at(0.0, 0.8, 0.0)),
        ], 0);
        model.joint_nodes = vec![1, 2, 3, 4];
        let half = slide * 0.5;
        // Planted (y -0.9) from +half to -half, then lifted (y -0.75) back.
        let foot = |node: usize, x: f32, phase: f32| {
            let keys: Vec<(f32, [f32; 3])> = (0..=8)
                .map(|k| {
                    let t = k as f32 / 8.0;
                    let u = (t + phase).fract();
                    let (y, z) = if u < 0.5 {
                        (-0.9, half - slide * (u / 0.5))
                    } else {
                        (-0.75, -half + slide * ((u - 0.5) / 0.5))
                    };
                    (t, [x, y, z])
                })
                .collect();
            Channel {
                step: false,
                node,
                path: ChannelPath::Translation,
                times: keys.iter().map(|k| k.0).collect(),
                values: keys.iter().flat_map(|k| k.1).collect(),
            }
        };
        model.clips.push(AnimClip { name: "walk".into(), duration: 1.0, channels: vec![foot(2, -0.1, 0.0), foot(3, 0.1, 0.5)] });
        model
    }

    #[test]
    fn a_walk_cycle_faces_away_from_where_its_planted_foot_slides() {
        // Feet sliding back toward -Z carry the body toward +Z (a glTF pack
        // walker), and the mirror image walks toward -Z (a rig built here).
        let pos_z = walking_legs(0.6).walk_clip_forward(0).expect("a stride");
        assert!(pos_z.z > 0.95, "{pos_z:?}");
        let neg_z = walking_legs(-0.6).walk_clip_forward(0).expect("a stride");
        assert!(neg_z.z < -0.95, "{neg_z:?}");
        // A cycle that carries nothing says nothing.
        assert!(walking_legs(0.0).walk_clip_forward(0).is_none());
    }

    #[test]
    fn a_rest_pose_faces_where_its_toes_point() {
        let at = |x: f32, y: f32, z: f32| NodeTrs { t: Vec3f { x, y, z }, ..NodeTrs::default() };
        let feet = |z: f32| {
            let mut model = SkinnedModel::from_nodes(vec![
                ("mesh".into(), None, NodeTrs::default()),
                ("hips".into(), Some(0), at(0.0, 1.0, 0.0)),
                ("foot_l".into(), Some(1), at(-0.1, -0.9, 0.0)),
                ("toe_l".into(), Some(2), at(0.0, -0.05, z)),
                ("foot_r".into(), Some(1), at(0.1, -0.9, 0.0)),
                ("toe_r".into(), Some(4), at(0.0, -0.05, z)),
            ], 0);
            model.joint_nodes = vec![1, 2, 3, 4, 5];
            model.rest_toes_forward()
        };
        assert!(feet(-0.12).is_some_and(|f| f.z < -0.99));
        assert!(feet(0.12).is_some_and(|f| f.z > 0.99));
        assert!(walking_legs(0.6).rest_toes_forward().is_none(), "no toes, no answer");
    }

    #[test]
    fn every_role_resolves_against_the_shared_vocabulary() {
        // A vehicle rig, in a pack's own spelling and case.
        let tank = clip_named_model(&["Idle", "Drive", "Shoot", "Destroy", "Unfold"]);
        for (role, want) in [
            (ClipRole::Idle, 0),
            (ClipRole::Move, 1),
            (ClipRole::Fire, 2),
            (ClipRole::Die, 3),
            (ClipRole::Deploy, 4),
        ] {
            assert_eq!(tank.role_clip(role), Some(want), "{}", role.as_str());
        }
        // A character rig from another pack, resolved by the SAME lists.
        let hero = clip_named_model(&["Unarmed_Idle", "Walking_A", "1H_Melee_Attack_Chop"]);
        assert_eq!(hero.role_clip(ClipRole::Idle), Some(0));
        assert_eq!(hero.role_clip(ClipRole::Move), Some(1));
        assert_eq!(hero.role_clip(ClipRole::Fire), Some(2));
    }

    #[test]
    fn a_missing_role_falls_back_to_idle_but_death_never_does() {
        let stiff = clip_named_model(&["idle"]);
        assert_eq!(stiff.role_clip(ClipRole::Move), Some(0));
        assert_eq!(stiff.role_clip(ClipRole::Fire), Some(0));
        assert_eq!(stiff.role_clip(ClipRole::Deploy), Some(0));
        // A corpse must not stand there playing its idle.
        assert_eq!(stiff.role_clip(ClipRole::Die), None);
    }

    #[test]
    fn a_rig_with_no_clips_answers_nothing_for_every_role() {
        let rigid = clip_named_model(&[]);
        for role in ClipRole::ALL {
            assert_eq!(rigid.role_clip(role), None, "{}", role.as_str());
        }
    }

    #[test]
    fn an_authored_clip_name_outranks_the_vocabulary() {
        let rig = clip_named_model(&["Idle", "Walk", "Attack_Special", "Attack"]);
        // The vocabulary would take `Attack` (substring, best fit first).
        assert_eq!(rig.role_clip(ClipRole::Fire), Some(2));
        // The content's own name wins, exactly.
        assert_eq!(rig.role_clip_authored(ClipRole::Fire, "Attack"), Some(3));
        // And as a substring when no exact name matches.
        assert_eq!(rig.role_clip_authored(ClipRole::Fire, "Special"), Some(2));
        // A name this rig does not have falls back to the vocabulary.
        assert_eq!(rig.role_clip_authored(ClipRole::Fire, "Nope"), Some(2));
        // An empty authored name is the ordinary case.
        assert_eq!(rig.role_clip_authored(ClipRole::Move, ""), Some(1));
    }

    #[test]
    fn roles_name_themselves_and_say_whether_they_loop() {
        for role in ClipRole::ALL {
            assert_eq!(ClipRole::parse(role.as_str()), Some(role));
        }
        assert!(ClipRole::Idle.loops() && ClipRole::Move.loops());
        assert!(!ClipRole::Fire.loops() && !ClipRole::Die.loops() && !ClipRole::Deploy.loops());
        assert_eq!(ClipRole::parse("Walk"), Some(ClipRole::Move));
        assert_eq!(ClipRole::parse("nonsense"), None);
    }

    /// A two-bone rig whose bind pose IS its rest pose, drawn through a mesh
    /// node that carries its own unit scale (Kenney rigs do). `mesh_scale`
    /// away from 1 puts a real bind scale on every joint, so the ragdoll path
    /// cannot pass by accidentally assuming unit-sized bones.
    fn ragdoll_scale_model(mesh_scale: f32) -> SkinnedModel {
        let trs = |t: Vec3f, s: f32| NodeTrs { t, r: Quat::default(), s: Vec3f { x: s, y: s, z: s } };
        let nodes = vec![
            Node { name: "root".into(), parent: None, rest: trs(Vec3f { x: 0.0, y: 0.2, z: 0.0 }, 1.0) },
            Node { name: "torso".into(), parent: Some(0), rest: trs(Vec3f { x: 0.0, y: 0.4, z: 0.0 }, 1.0) },
            Node { name: "mesh".into(), parent: None, rest: trs(Vec3f { x: 0.0, y: 0.0, z: 0.0 }, mesh_scale) },
        ];
        // Bind == rest: each inverse bind is the inverse of that node's
        // mesh-space rest frame, which is what a real exporter writes.
        let mesh_inv = trs_to_mat4(&nodes[2].rest).invert();
        let root_global = trs_to_mat4(&nodes[0].rest);
        let torso_global = Mat4f::mul(&root_global, &trs_to_mat4(&nodes[1].rest));
        let inverse_bind = vec![
            Mat4f::mul(&mesh_inv, &root_global).invert(),
            Mat4f::mul(&mesh_inv, &torso_global).invert(),
        ];
        SkinnedModel {
            primitives: Vec::new(),
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes,
            joint_nodes: vec![0, 1],
            inverse_bind,
            mesh_node: 2,
            vertices: Vec::new(),
            indices: Vec::new(),
            clips: Vec::new(),
            skipped_unskinned: 0,
            joint_bounds: Vec::new(),
            soft_body: None,
            ragdoll: Some(RagdollRig {
                bodies: vec![
                    RagdollBody {
                        connection: "pelvis".into(),
                        node: 0,
                        parent: None,
                        collider: RagdollCollider::Sphere { center: Vec3f::default(), radius: 0.1 },
                        mass_fraction: 0.5,
                        cone_angle: 0.0,
                        twist_min: 0.0,
                        twist_max: 0.0,
                    },
                    RagdollBody {
                        connection: "torso".into(),
                        node: 1,
                        parent: Some(0),
                        collider: RagdollCollider::Sphere { center: Vec3f::default(), radius: 0.1 },
                        mass_fraction: 0.5,
                        cone_angle: 0.5,
                        twist_min: -0.2,
                        twist_max: 0.2,
                    },
                ],
            }),
        }
    }

    /// Getting up must not change the character's size on the way. The
    /// recovery cross-fade used to interpolate palette matrices lane by lane,
    /// and the straight line between two rotations cuts through the middle of
    /// the sphere: a limb 90 degrees from where it lands lost a third of its
    /// length halfway through standing up.
    #[test]
    fn getting_up_is_a_change_of_pose_not_of_size() {
        // 90 degrees squashed the limb; 179 degrees — a villager face-down
        // under a car, about to stand — collapsed it to nothing at the
        // midpoint and sprang it out inverted.
        let turned_by = |angle: f32| {
            let half = angle * 0.5;
            trs_to_mat4(&NodeTrs {
                t: Vec3f { x: 0.4, y: 0.1, z: -0.2 },
                r: Quat { x: 0.0, y: 0.0, z: half.sin(), w: half.cos() },
                s: Vec3f { x: 1.0, y: 1.0, z: 1.0 },
            })
        };
        let turned = turned_by(std::f32::consts::FRAC_PI_2);
        for angle in [std::f32::consts::FRAC_PI_2, 179.0f32.to_radians()] {
            let physical = vec![turned_by(angle), Mat4f::identity()];
            let mut previous: Option<Vec<Mat4f>> = None;
            for step in 0..=20 {
                let weight = 1.0 - step as f32 / 20.0;
                let mut animated = vec![Mat4f::identity(); 2];
                SkinnedModel::blend_palette(&physical, &mut animated, weight);
                for (joint, bone) in animated.iter().enumerate() {
                    assert!(
                        (linear_size(bone) - 1.0).abs() < 1.0e-4,
                        "angle {angle} joint {joint} at weight {weight} is {}x its size",
                        linear_size(bone)
                    );
                    // A right-handed bone must stay right-handed: a fade that
                    // passes through zero comes out the far side mirrored.
                    let v = &bone.v;
                    let cross = [
                        v[1] * v[6] - v[2] * v[5],
                        v[2] * v[4] - v[0] * v[6],
                        v[0] * v[5] - v[1] * v[4],
                    ];
                    let handedness = cross[0] * v[8] + cross[1] * v[9] + cross[2] * v[10];
                    assert!(
                        handedness > 0.5,
                        "angle {angle} joint {joint} at weight {weight} turned inside out"
                    );
                }
                // ...and it must get there smoothly: a lane-lerp through the
                // middle of the sphere jumps most of the way in one frame.
                if let Some(last) = &previous {
                    for (joint, (bone, was)) in animated.iter().zip(last).enumerate() {
                        let step_size: f32 = (0..12)
                            .map(|lane| (bone.v[lane] - was.v[lane]).abs())
                            .fold(0.0, f32::max);
                        assert!(
                            step_size < 0.25,
                            "angle {angle} joint {joint} jumped {step_size} in one frame"
                        );
                    }
                }
                previous = Some(animated);
            }
        }
        // The endpoints are still exactly the two poses being faded between.
        let physical = vec![turned, Mat4f::identity()];
        let mut animated = vec![Mat4f::identity(); 2];
        SkinnedModel::blend_palette(&physical, &mut animated, 1.0);
        for lane in 0..16 {
            assert!((animated[0].v[lane] - turned.v[lane]).abs() < 1.0e-4, "lane {lane}");
        }
        let mut animated = vec![Mat4f::identity(); 2];
        SkinnedModel::blend_palette(&physical, &mut animated, 0.0);
        for lane in 0..16 {
            assert!(
                (animated[0].v[lane] - Mat4f::identity().v[lane]).abs() < 1.0e-4,
                "lane {lane}"
            );
        }
    }

    /// A ragdoll that is exactly where the animation left it must DRAW exactly
    /// like the animation — at every character scale.
    ///
    /// box3d bodies are rigid, so the frames that come back out of physics
    /// have lost the character's instance scale. Reading them literally drew
    /// the character at 1/scale: a Kenney villager placed at scale 2 halved
    /// the instant a car hit them, and grew back when they stood up. This is
    /// that bug, expressed as the identity it broke.
    #[test]
    fn a_ragdoll_at_the_animated_pose_draws_at_the_animated_size() {
        for mesh_scale in [1.0f32, 0.01] {
            let model = ragdoll_scale_model(mesh_scale);
            let pose = PoseBuffer::new();
            for character_scale in [1.0f32, 2.0, 0.35] {
                // A villager as the town places one: somewhere, turned, and
                // at its own build scale.
                let half_yaw = 0.35f32;
                let model_world = trs_to_mat4(&NodeTrs {
                    t: Vec3f { x: 3.0, y: 0.0, z: -7.0 },
                    r: Quat { x: 0.0, y: half_yaw.sin(), z: 0.0, w: half_yaw.cos() },
                    s: Vec3f { x: character_scale, y: character_scale, z: character_scale },
                });

                let mut animated = Vec::new();
                model.palette(&pose, &mut animated);

                // What the game hands physics, and what physics hands back:
                // world placement with every trace of size removed.
                let rigid: Vec<RagdollBodyPose> = model
                    .ragdoll_body_poses(&pose, &model_world)
                    .into_iter()
                    .map(|body| RagdollBodyPose {
                        transform: with_linear_scale(&body.transform, 1.0),
                        connection: body.connection,
                    })
                    .collect();
                assert_eq!(rigid.len(), 2);

                let mut ragdolled = Vec::new();
                model.palette_from_ragdoll(&pose, &model_world, &rigid, &mut ragdolled);
                for (joint, (want, got)) in animated.iter().zip(&ragdolled).enumerate() {
                    for lane in 0..16 {
                        assert!(
                            (want.v[lane] - got.v[lane]).abs() < 1.0e-4,
                            "mesh {mesh_scale} scale {character_scale} joint {joint} lane {lane}: \
                             animated {} vs ragdolled {} (sizes {} vs {})",
                            want.v[lane],
                            got.v[lane],
                            linear_size(want),
                            linear_size(got),
                        );
                    }
                }

                // The same call fed frames that DID keep their scale (this
                // type's own seed output) must land on the same answer.
                let scaled = model.ragdoll_body_poses(&pose, &model_world);
                let mut from_scaled = Vec::new();
                model.palette_from_ragdoll(&pose, &model_world, &scaled, &mut from_scaled);
                for (joint, (want, got)) in animated.iter().zip(&from_scaled).enumerate() {
                    for lane in 0..16 {
                        assert!(
                            (want.v[lane] - got.v[lane]).abs() < 1.0e-4,
                            "scaled frames: joint {joint} lane {lane}"
                        );
                    }
                }
            }
        }
    }

    /// Hand-assembled minimal skinned GLB: 2 joints (root→child), a 2-triangle
    /// quad fully weighted to the child, one 1s clip "spin" rotating the child
    /// 90° about +Z. Keeps parser/sampler tests hermetic — no downloads.
    fn build_test_glb() -> Vec<u8> {
        let mut bin: Vec<u8> = Vec::new();
        let push_f32s = |bin: &mut Vec<u8>, v: &[f32]| {
            let at = bin.len();
            for f in v {
                bin.extend_from_slice(&f.to_le_bytes());
            }
            at
        };
        // POSITION (4 verts)
        let pos_off = push_f32s(
            &mut bin,
            &[1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0, 1.0, 0.0],
        );
        // NORMAL
        let nrm_off = push_f32s(
            &mut bin,
            &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0],
        );
        // TEXCOORD_0
        let uv_off = push_f32s(&mut bin, &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0]);
        // WEIGHTS_0 (all on joint 1)
        let w_off = push_f32s(
            &mut bin,
            &[
                0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0,
            ],
        );
        // JOINTS_0 as u8 vec4 × 4 verts
        let j_off = bin.len();
        bin.extend_from_slice(&[0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0]);
        // indices u16: two triangles
        let i_off = bin.len();
        for i in [0u16, 1, 2, 2, 1, 3] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        // IBM: two identity mats
        let ibm_off = push_f32s(
            &mut bin,
            &{
                let mut m = Vec::new();
                for _ in 0..2 {
                    m.extend_from_slice(&Mat4f::identity().v);
                }
                m
            },
        );
        // anim: times [0, 0.5, 1.0], rotations identity → 45° → 90° about Z
        let t_off = push_f32s(&mut bin, &[0.0, 0.5, 1.0]);
        let s225 = (std::f32::consts::PI / 8.0).sin();
        let c225 = (std::f32::consts::PI / 8.0).cos();
        let s45 = (std::f32::consts::PI / 4.0).sin();
        let c45 = (std::f32::consts::PI / 4.0).cos();
        let r_off = push_f32s(
            &mut bin,
            &[
                0.0, 0.0, 0.0, 1.0, // identity
                0.0, 0.0, s225, c225, // 45°
                0.0, 0.0, s45, c45, // 90°
            ],
        );
        while bin.len() % 4 != 0 {
            bin.push(0);
        }

        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
"scenes":[{{"nodes":[0]}}],
"nodes":[
 {{"name":"root","translation":[10,2,0],"children":[1,2]}},
 {{"name":"bone","translation":[0,0,0],"children":[3]}},
 {{"name":"body","mesh":0,"skin":0}},
 {{"name":"handslot.r","translation":[0.25,0.5,0]}}],
"skins":[{{"joints":[0,1],"inverseBindMatrices":6}}],
"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2,"WEIGHTS_0":3,"JOINTS_0":4}},"indices":5}}]}}],
"animations":[{{"name":"spin","samplers":[{{"input":7,"output":8,"interpolation":"LINEAR"}}],"channels":[{{"sampler":0,"target":{{"node":1,"path":"rotation"}}}}]}}],
"accessors":[
 {{"bufferView":0,"componentType":5126,"count":4,"type":"VEC3"}},
 {{"bufferView":1,"componentType":5126,"count":4,"type":"VEC3"}},
 {{"bufferView":2,"componentType":5126,"count":4,"type":"VEC2"}},
 {{"bufferView":3,"componentType":5126,"count":4,"type":"VEC4"}},
 {{"bufferView":4,"componentType":5121,"count":4,"type":"VEC4"}},
 {{"bufferView":5,"componentType":5123,"count":6,"type":"SCALAR"}},
 {{"bufferView":6,"componentType":5126,"count":2,"type":"MAT4"}},
 {{"bufferView":7,"componentType":5126,"count":3,"type":"SCALAR"}},
 {{"bufferView":8,"componentType":5126,"count":3,"type":"VEC4"}}],
"bufferViews":[
 {{"buffer":0,"byteOffset":{pos_off},"byteLength":48}},
 {{"buffer":0,"byteOffset":{nrm_off},"byteLength":48}},
 {{"buffer":0,"byteOffset":{uv_off},"byteLength":32}},
 {{"buffer":0,"byteOffset":{w_off},"byteLength":64}},
 {{"buffer":0,"byteOffset":{j_off},"byteLength":16}},
 {{"buffer":0,"byteOffset":{i_off},"byteLength":12}},
 {{"buffer":0,"byteOffset":{ibm_off},"byteLength":128}},
 {{"buffer":0,"byteOffset":{t_off},"byteLength":12}},
 {{"buffer":0,"byteOffset":{r_off},"byteLength":48}}],
"buffers":[{{"byteLength":{}}}]}}"#,
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }

        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        glb
    }

    fn overlay_test_model() -> SkinnedModel {
        let node = |name: &str, parent: Option<usize>| Node {
            name: name.to_string(),
            parent,
            rest: NodeTrs::default(),
        };
        let rotation_keys = {
            let s45 = (std::f32::consts::PI / 4.0).sin();
            let c45 = (std::f32::consts::PI / 4.0).cos();
            vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, s45, c45]
        };
        SkinnedModel {
            primitives: Vec::new(),
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes: vec![
                node("root", None),
                node("spine", Some(0)),
                node("hand.r", Some(1)),
                node("handslot.r", Some(2)),
                node("leg", Some(0)),
                node("mesh", Some(0)),
            ],
            joint_nodes: Vec::new(),
            inverse_bind: Vec::new(),
            mesh_node: 5,
            vertices: Vec::new(),
            indices: Vec::new(),
            clips: vec![AnimClip {
                name: "UpperBody_Shoot".to_string(),
                duration: 1.0,
                channels: vec![
                    // Authored but outside the upper-body mask.
                    Channel {
                        step:false,
                        node: 0,
                        path: ChannelPath::Translation,
                        times: vec![0.0, 1.0],
                        values: vec![100.0, 101.0, 102.0, 200.0, 201.0, 202.0],
                    },
                    Channel {
                        step:false,
                        node: 1,
                        path: ChannelPath::Rotation,
                        times: vec![0.0, 1.0],
                        values: rotation_keys,
                    },
                    Channel {
                        step:false,
                        node: 2,
                        path: ChannelPath::Translation,
                        times: vec![0.0, 1.0],
                        values: vec![1.0, 2.0, 3.0, 7.0, 8.0, 9.0],
                    },
                    // Authored but outside the upper-body mask.
                    Channel {
                        step:false,
                        node: 4,
                        path: ChannelPath::Scale,
                        times: vec![0.0, 1.0],
                        values: vec![2.0, 2.0, 2.0, 3.0, 3.0, 3.0],
                    },
                ],
            }],
            skipped_unskinned: 0,
            joint_bounds: Vec::new(),
            ragdoll: None,
            soft_body: None,
        }
    }

    fn quality_vertex(pos: [f32; 3], joint: u16) -> SkinVertex {
        SkinVertex {
            color: [1.0;4],
            pos: Vec3f {
                x: pos[0],
                y: pos[1],
                z: pos[2],
            },
            normal: Vec3f {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            },
            uv: [0.0; 2],
            joints: [joint, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }
    }

    fn semantic_quality_model(scale: f32, bridge: bool) -> SkinnedModel {
        let node = |name: &str| Node {
            name: name.to_string(),
            parent: None,
            rest: NodeTrs::default(),
        };
        SkinnedModel {
            primitives: Vec::new(),
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes: vec![node("arm"), node("leg"), node("torso"), node("mesh")],
            joint_nodes: vec![0, 1, 2],
            inverse_bind: vec![Mat4f::identity(); 3],
            mesh_node: 3,
            vertices: vec![
                quality_vertex([0.0, 0.0, 0.0], 0),
                quality_vertex([scale, 0.0, 0.0], 0),
                quality_vertex([0.0, scale, 0.0], if bridge { 1 } else { 2 }),
                // Establish character-scale bounds without another face.
                quality_vertex([0.0, 1.0, 0.0], 1),
            ],
            indices: vec![0, 1, 2],
            clips: Vec::new(),
            skipped_unskinned: 0,
            joint_bounds: Vec::new(),
            ragdoll: None,
            soft_body: None,
        }
    }

    fn motion_quality_model(triangle_size: f32, terminal_displacement: f32) -> SkinnedModel {
        let node = |name: &str, parent: Option<usize>| Node {
            name: name.to_string(),
            parent,
            rest: NodeTrs::default(),
        };
        SkinnedModel {
            primitives: Vec::new(),
            rest_hash_cache: std::sync::OnceLock::new(),
            nodes: vec![
                node("root", None),
                node("moving_limb", Some(0)),
                node("mesh", None),
            ],
            joint_nodes: vec![0, 1],
            inverse_bind: vec![Mat4f::identity(); 2],
            mesh_node: 2,
            vertices: vec![
                quality_vertex([0.0, 0.0, 0.0], 0),
                quality_vertex([triangle_size, 0.0, 0.0], 0),
                quality_vertex([0.0, triangle_size, 0.0], 1),
                // An unreferenced vertex establishes the rest character height.
                quality_vertex([0.0, 1.0, 0.0], 0),
            ],
            indices: vec![0, 1, 2],
            clips: vec![AnimClip {
                name: "terminal_bridge".to_string(),
                duration: 1.0,
                channels: vec![Channel {
                    step:false,
                    node: 1,
                    path: ChannelPath::Translation,
                    times: vec![0.0, 1.0],
                    values: vec![
                        0.0,
                        0.0,
                        0.0,
                        terminal_displacement,
                        0.0,
                        0.0,
                    ],
                }],
            }],
            skipped_unskinned: 0,
            joint_bounds: Vec::new(),
            ragdoll: None,
            soft_body: None,
        }
    }

    #[test]
    fn semantic_bridge_audit_accepts_separated_regions_without_mutation() {
        let model = semantic_quality_model(0.1, false);
        let rest_hash = model.rest_hash();
        let indices = model.indices.clone();
        let audit = model.audit_semantic_bridges(&[0], &[1], 0.55).unwrap();
        assert_eq!(audit.bridge_triangles, 0);
        assert_eq!(audit.first_bridge_face, None);
        assert_eq!(model.rest_hash(), rest_hash);
        assert_eq!(model.indices, indices);
    }

    #[test]
    fn semantic_bridge_audit_finds_microscopic_and_visible_cross_limb_faces() {
        for scale in [1.0e-5, 0.1] {
            let model = semantic_quality_model(scale, true);
            let audit = model.audit_semantic_bridges(&[0], &[1], 0.55).unwrap();
            assert_eq!(audit.nondegenerate_triangles, 1, "scale {scale}");
            assert_eq!(audit.bridge_triangles, 1, "scale {scale}");
            assert_eq!(audit.first_bridge_face, Some(0));
            assert_eq!(audit.max_arm_confidence, 1.0);
            assert_eq!(audit.max_leg_confidence, 1.0);
        }
    }

    #[test]
    fn authored_motion_quality_allows_microscopic_high_ratio_extension() {
        let model = motion_quality_model(0.001, 0.006);
        let audit = model.audit_authored_motion_quality().unwrap();
        assert!(audit.max_stretch > 3.0, "{audit:?}");
        assert!(audit.max_extension_height < 0.02, "{audit:?}");
        assert_eq!(audit.bad_triangles, 0, "{audit:?}");
    }

    #[test]
    fn authored_motion_quality_catches_visible_bridge_at_terminal_key() {
        let model = motion_quality_model(0.01, 0.06);
        let rest_hash = model.rest_hash();
        let indices = model.indices.clone();
        let audit = model.audit_authored_motion_quality().unwrap();
        assert_eq!(audit.authored_samples, 2, "{audit:?}");
        assert_eq!(audit.bad_triangles, 1, "{audit:?}");
        assert_eq!(audit.worst_clip, Some(0));
        assert_eq!(audit.worst_authored_frame, Some(1));
        assert_eq!(audit.worst_face, Some(0));
        assert_eq!(audit.worst_time_seconds, 1.0);
        assert_eq!(model.rest_hash(), rest_hash);
        assert_eq!(model.indices, indices);
    }

    fn distinctive_pose(node_count: usize) -> PoseBuffer {
        (0..node_count)
            .map(|index| {
                let n = index as f32;
                NodeTrs {
                    t: Vec3f { x: n + 0.1, y: n + 0.2, z: n + 0.3 },
                    r: Quat { x: n + 0.4, y: n + 0.5, z: n + 0.6, w: n + 0.7 },
                    s: Vec3f { x: n + 0.8, y: n + 0.9, z: n + 1.0 },
                }
            })
            .collect()
    }

    fn trs_bits(trs: &NodeTrs) -> [u32; 10] {
        [
            trs.t.x.to_bits(),
            trs.t.y.to_bits(),
            trs.t.z.to_bits(),
            trs.r.x.to_bits(),
            trs.r.y.to_bits(),
            trs.r.z.to_bits(),
            trs.r.w.to_bits(),
            trs.s.x.to_bits(),
            trs.s.y.to_bits(),
            trs.s.z.to_bits(),
        ]
    }

    #[test]
    fn parses_minimal_skinned_glb() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        assert_eq!(model.joint_count(), 2);
        assert_eq!(model.vertex_count(), 4);
        assert_eq!(model.indices().len(), 6);
        assert_eq!(model.clips.len(), 1);
        assert_eq!(model.clips[0].name, "spin");
        assert!((model.clips[0].duration - 1.0).abs() < 1.0e-6);
        assert_eq!(model.clip_index("SPIN"), Some(0));
        assert_eq!(model.skipped_unskinned, 0);
    }

    fn rewrite_palette_fixture(edit:impl FnOnce(String)->String)->Vec<u8>{
        let original=build_test_glb();let length=u32::from_le_bytes(original[12..16].try_into().unwrap())as usize;
        let mut json=edit(String::from_utf8(original[20..20+length].to_vec()).unwrap()).into_bytes();
        while json.len()%4!=0{json.push(b' ')}let mut bytes=original[..12].to_vec();
        bytes.extend_from_slice(&(json.len()as u32).to_le_bytes());bytes.extend_from_slice(b"JSON");bytes.extend(json);bytes.extend_from_slice(&original[20+length..]);
        let size=bytes.len()as u32;bytes[8..12].copy_from_slice(&size.to_le_bytes());bytes
    }
    fn with_second_skin(json:String,skin:&str,active:bool)->String{
        let json=json.replace(r#""skins":[{"joints":[0,1],"inverseBindMatrices":6}]"#,&format!(r#""skins":[{{"joints":[0,1],"inverseBindMatrices":6}},{skin}]"#));
        let json=json.replace(r#"{"name":"handslot.r","translation":[0.25,0.5,0]}]"#,r#"{"name":"handslot.r","translation":[0.25,0.5,0]},{"name":"head","mesh":0,"skin":1}]"#);
        if active{json.replace(r#""children":[1,2]"#,r#""children":[1,2,4]"#)}else{json}
    }
    #[test]
    fn equivalent_active_skin_records_keep_both_meshes_and_their_animation(){
        let bytes=rewrite_palette_fixture(|json|with_second_skin(json,r#"{"joints":[0,1]}"#,true));
        let model=SkinnedModel::parse_glb_validated(&bytes).unwrap();
        assert_eq!(model.joint_count(),2);assert_eq!(model.vertex_count(),8);assert_eq!(model.indices().len(),12);assert_eq!(model.primitives.len(),2);
        let mut pose=model.rest_pose();model.sample_clip(0,0.5,&mut pose);
        let mut palette=Vec::new();model.palette(&pose,&mut palette);
        let mut packed=Vec::new();model.skin_to_packed(&palette,&mut packed);
        assert_eq!(packed[..packed.len()/2].iter().map(|v|v.to_bits()).collect::<Vec<_>>(),packed[packed.len()/2..].iter().map(|v|v.to_bits()).collect::<Vec<_>>(),"both equivalent palettes must skin their own mesh identically, including packed color bits");
        let (atlased,texture)=SkinnedModel::parse_glb_atlased(&bytes).unwrap();assert_eq!(atlased.vertex_count(),8);assert!(texture.width>0);
    }
    #[test]
    fn primitives_of_one_material_draw_as_one_part_and_blended_ones_keep_their_order(){
        // Six primitives over an opaque material 0 and blended materials 1 and 2.
        let materials=[0,1,0,1,2,1];
        let bytes=rewrite_palette_fixture(|json|{
            let prim=|m:usize|format!(r#"{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2,"WEIGHTS_0":3,"JOINTS_0":4}},"indices":5,"material":{m}}}"#);
            let prims=materials.map(prim).join(",");
            json.replace(r#""meshes":[{"primitives":[{"attributes":{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2,"WEIGHTS_0":3,"JOINTS_0":4},"indices":5}]}],"#,
                &format!(r#""materials":[{{}},{{"alphaMode":"BLEND"}},{{"alphaMode":"BLEND"}}],"meshes":[{{"primitives":[{prims}]}}],"#))
        });
        let model=SkinnedModel::parse_glb_validated(&bytes).unwrap();
        assert_eq!(model.primitives.len(),6);
        let rest=model.rest_gpu_flat();
        let parts=model.prepare_material_parts(&bytes,&rest,usize::MAX).unwrap();
        // The second opaque primitive joins the first; the blended ones merge only where one follows the other.
        assert_eq!(parts.iter().map(|p|p.surface.definition.alpha_mode).collect::<Vec<_>>(),[0,2,2,2]);
        // Packed lanes hold integer bit patterns (some read as NaN): compare bits.
        let floats=4*SKIN_GPU_VERTEX_FLOATS;
        let slices=|of:&[usize]|of.iter().flat_map(|&p|rest.vertices[p*floats..(p+1)*floats].iter().map(|v|v.to_bits())).collect::<Vec<_>>();
        for (part,primitives) in parts.iter().zip([&[0,2][..],&[1,3],&[4],&[5]]) {
            assert_eq!(part.vertices.iter().map(|v|v.to_bits()).collect::<Vec<_>>(),slices(primitives));
            let expected=(0..primitives.len() as u32).flat_map(|k|[0,1,2,2,1,3].map(|i|i+4*k)).collect::<Vec<u32>>();
            assert_eq!(part.indices,expected);
        }
    }
    #[test]
    fn nonzero_active_skin_is_selected_and_unreferenced_skins_are_ignored(){
        let bytes=rewrite_palette_fixture(|json|json.replace(r#""skins":[{"joints":[0,1],"inverseBindMatrices":6}]"#,r#""skins":[{"joints":[999]},{"joints":[0,1],"inverseBindMatrices":6}]"#).replace(r#""skin":0"#,r#""skin":1"#));
        let model=SkinnedModel::parse_glb_validated(&bytes).unwrap();assert_eq!(model.vertex_count(),4);assert_eq!(model.root_joint_node(),Some(0));
        let hidden=rewrite_palette_fixture(|json|with_second_skin(json,r#"{"joints":[999]}"#,false));
        assert_eq!(SkinnedModel::parse_glb_validated(&hidden).unwrap().vertex_count(),4);
    }
    #[test]
    fn different_joint_order_or_inverse_bind_palettes_still_refuse(){
        let reordered=rewrite_palette_fixture(|json|with_second_skin(json,r#"{"joints":[1,0]}"#,true));
        assert!(SkinnedModel::parse_glb_validated(&reordered).err().unwrap().contains("different joint palette"));
        let mut changed=rewrite_palette_fixture(|json|with_second_skin(json,r#"{"joints":[0,1]}"#,true));
        let length=u32::from_le_bytes(changed[12..16].try_into().unwrap())as usize;
        let json=JsonParser::parse(&changed[20..20+length]).unwrap();
        let offset=json.get("bufferViews").unwrap().idx(6).unwrap().get("byteOffset").unwrap().usize().unwrap()+28+length;
        changed[offset..offset+4].copy_from_slice(&2f32.to_le_bytes());
        assert!(SkinnedModel::parse_glb_validated(&changed).err().unwrap().contains("different joint palette"));
        assert!(SkinnedModel::parse_glb(&changed).is_err(),"legacy normalization must not combine incompatible rigs");
    }

    #[test]
    fn exact_clip_lookup_does_not_accept_substrings() {
        let model = overlay_test_model();
        assert_eq!(model.clip_index_exact("UpperBody_Shoot"), Some(0));
        assert_eq!(model.clip_index_exact("upperbody_shoot"), Some(0));
        assert_eq!(model.clip_index_exact("UpperBody"), None);
        assert_eq!(model.clip_index_exact("Shoot"), None);
        assert_eq!(model.clip_index_exact("UpperBody_Shooting"), None);
        assert_eq!(model.clip_index_exact(""), None);
    }

    #[test]
    fn masked_overlay_is_clamped_and_preserves_every_unkeyed_bit() {
        let model = overlay_test_model();
        let spine = model.node_index("spine").unwrap();
        let mask = model.descendant_mask(spine).unwrap();
        assert_eq!(mask, vec![false, true, true, true, false, false]);
        assert!(model.descendant_mask(usize::MAX).is_none());

        let before = distinctive_pose(model.nodes.len());
        let mut at_end = before.clone();
        assert!(model.overlay_clip_masked(0, 1.0, &mask, &mut at_end));
        let mut after_end = before.clone();
        assert!(model.overlay_clip_masked(0, 100.0, &mask, &mut after_end));

        // Clamping holds the terminal action key instead of wrapping to zero.
        for node in 0..model.nodes.len() {
            assert_eq!(trs_bits(&at_end[node]), trs_bits(&after_end[node]));
        }
        assert_eq!(at_end[2].t.x.to_bits(), 7.0f32.to_bits());
        assert_eq!(at_end[2].t.y.to_bits(), 8.0f32.to_bits());
        assert_eq!(at_end[2].t.z.to_bits(), 9.0f32.to_bits());

        // Root/leg have authored channels but are outside the mask. The
        // socket is inside the mask but has no channel. All stay bit-exact.
        for node in [0, 3, 4, 5] {
            assert_eq!(trs_bits(&before[node]), trs_bits(&at_end[node]));
        }
        // Keyed components change; their unkeyed components remain exact.
        assert_ne!(at_end[1].r.w.to_bits(), before[1].r.w.to_bits());
        assert_eq!(at_end[1].t.x.to_bits(), before[1].t.x.to_bits());
        assert_eq!(at_end[1].s.z.to_bits(), before[1].s.z.to_bits());
        assert_ne!(at_end[2].t.x.to_bits(), before[2].t.x.to_bits());
        assert_eq!(at_end[2].r.y.to_bits(), before[2].r.y.to_bits());
        assert_eq!(at_end[2].s.x.to_bits(), before[2].s.x.to_bits());

        // Starting with rest is the explicit rest-fallback path; unkeyed
        // descendants retain their rest transforms.
        let mut over_rest = model.rest_pose();
        let socket_rest = trs_bits(&over_rest[3]);
        assert!(model.overlay_clip_masked(0, 0.5, &mask, &mut over_rest));
        assert_eq!(trs_bits(&over_rest[3]), socket_rest);
    }

    #[test]
    fn masked_overlay_fails_closed_without_mutating_pose() {
        let model = overlay_test_model();
        let mask = model.descendant_mask(model.node_index("spine").unwrap()).unwrap();

        let before = distinctive_pose(model.nodes.len());
        let mut pose = before.clone();
        assert!(!model.overlay_clip_masked(99, 0.5, &mask, &mut pose));
        for node in 0..pose.len() {
            assert_eq!(trs_bits(&pose[node]), trs_bits(&before[node]));
        }

        let mut pose = before.clone();
        assert!(!model.overlay_clip_masked(0, 0.5, &mask[..mask.len() - 1], &mut pose));
        for node in 0..pose.len() {
            assert_eq!(trs_bits(&pose[node]), trs_bits(&before[node]));
        }

        let mut short_pose = before[..before.len() - 1].to_vec();
        let short_before = short_pose.clone();
        assert!(!model.overlay_clip_masked(0, 0.5, &mask, &mut short_pose));
        for node in 0..short_pose.len() {
            assert_eq!(trs_bits(&short_pose[node]), trs_bits(&short_before[node]));
        }
    }

    #[test]
    fn samples_and_skins_rotation_clip() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let mut pose = PoseBuffer::new();
        let mut palette = Vec::new();
        let mut verts = Vec::new();

        // t=0: identity — vertex 0 stays at (1,0,0).
        model.sample_clip(0, 0.0, &mut pose);
        model.palette(&pose, &mut palette);
        model.skin_to_packed(&palette, &mut verts);
        assert!((verts[0] - 1.0).abs() < 1.0e-5, "x at rest: {}", verts[0]);
        assert!(verts[1].abs() < 1.0e-5);

        // t just shy of the clip end: 90° about Z — (1,0,0) → (0,1,0).
        // (t=1.0 wraps to 0 by design.)
        model.sample_clip(0, 0.999999, &mut pose);
        model.palette(&pose, &mut palette);
        model.skin_to_packed(&palette, &mut verts);
        assert!(verts[0].abs() < 1.0e-3, "x after spin: {}", verts[0]);
        assert!((verts[1] - 1.0).abs() < 1.0e-3, "y after spin: {}", verts[1]);

        // Midpoint between key 0 and key 1 (t=0.25 → 22.5°).
        model.sample_clip(0, 0.25, &mut pose);
        model.palette(&pose, &mut palette);
        model.skin_to_packed(&palette, &mut verts);
        let angle = verts[1].atan2(verts[0]);
        assert!(
            (angle - std::f32::consts::PI / 8.0).abs() < 1.0e-3,
            "angle {angle}"
        );

        // Blend rest↔sampled at w=0.5 halves the rotation.
        let rest = model.rest_pose();
        let mut spun = PoseBuffer::new();
        model.sample_clip(0, 0.999999, &mut spun);
        let mut blended = PoseBuffer::new();
        SkinnedModel::blend_pose(&rest, &spun, 0.5, &mut blended);
        model.palette(&blended, &mut palette);
        model.skin_to_packed(&palette, &mut verts);
        let angle = verts[1].atan2(verts[0]);
        assert!(
            (angle - std::f32::consts::PI / 4.0).abs() < 1.0e-2,
            "blended angle {angle}"
        );
    }

    #[test]
    fn playable_root_strip_preserves_child_and_rotation() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let mut pose = model.rest_pose();
        pose[0].t = Vec3f {
            x: 11.0,
            y: 22.0,
            z: 33.0,
        };
        pose[0].r = Quat {
            x: 0.1,
            y: 0.2,
            z: 0.3,
            w: 0.9,
        };
        pose[1].t = Vec3f {
            x: 4.0,
            y: 5.0,
            z: 6.0,
        };
        let root_rotation = pose[0].r;
        let child_translation = pose[1].t;

        model.strip_skeleton_root_translation(&mut pose);
        assert_eq!(pose[0].t.x.to_bits(), model.nodes[0].rest.t.x.to_bits());
        assert_eq!(pose[0].t.y.to_bits(), model.nodes[0].rest.t.y.to_bits());
        assert_eq!(pose[0].t.z.to_bits(), model.nodes[0].rest.t.z.to_bits());
        assert_eq!(pose[0].r.x.to_bits(), root_rotation.x.to_bits());
        assert_eq!(pose[0].r.w.to_bits(), root_rotation.w.to_bits());
        assert_eq!(pose[1].t.x.to_bits(), child_translation.x.to_bits());
        assert_eq!(pose[1].t.y.to_bits(), child_translation.y.to_bits());
        assert_eq!(pose[1].t.z.to_bits(), child_translation.z.to_bits());
    }

    #[test]
    fn loop_blended_sampler_removes_wrap_snap_without_mutating_keys() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let keys_before: Vec<Vec<u32>> = model.clips[0]
            .channels
            .iter()
            .map(|channel| channel.values.iter().map(|value| value.to_bits()).collect())
            .collect();
        let angle = |left: &Quat, right: &Quat| {
            let dot = (left.x * right.x
                + left.y * right.y
                + left.z * right.z
                + left.w * right.w)
                .abs()
                .clamp(-1.0, 1.0);
            2.0 * dot.acos() * 180.0 / std::f32::consts::PI
        };
        let mut raw_tail = PoseBuffer::new();
        let mut raw_head = PoseBuffer::new();
        model.sample_clip(0, 0.9999, &mut raw_tail);
        model.sample_clip(0, 1.0, &mut raw_head);
        assert!(angle(&raw_tail[1].r, &raw_head[1].r) > 89.0);

        let mut blended_tail = PoseBuffer::new();
        let mut blended_head = PoseBuffer::new();
        let mut scratch = PoseBuffer::new();
        model.sample_clip_loop_blended(0, 0.9999, 0.2, &mut blended_tail, &mut scratch);
        model.sample_clip_loop_blended(0, 1.0, 0.2, &mut blended_head, &mut scratch);
        assert!(
            angle(&blended_tail[1].r, &blended_head[1].r) < 0.01,
            "tail must converge continuously onto head"
        );

        // The sampler owns only output buffers; authored key bytes stay exact.
        let keys_after: Vec<Vec<u32>> = model.clips[0]
            .channels
            .iter()
            .map(|channel| channel.values.iter().map(|value| value.to_bits()).collect())
            .collect();
        assert_eq!(keys_before, keys_after);
    }

    #[test]
    fn runtime_loop_audit_crosses_two_smooth_wraps() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let authored = model.audit_temporal_motion(0, 60.0);
        assert!(authored.seam_joint_angle_degrees > 80.0);

        let runtime = model.audit_loop_blended_motion(0, 60.0, 0.2, 2);
        assert_eq!(runtime.cycles, 2);
        assert_eq!(runtime.wraps, 2);
        assert_eq!(runtime.frame_pairs, 120);
        assert!(
            runtime.wrap_joint_angle_degrees < authored.seam_joint_angle_degrees * 0.05,
            "loop joint wrap remained visible: {} degrees",
            runtime.wrap_joint_angle_degrees
        );
        assert!(
            runtime.wrap_vertex_delta < authored.seam_vertex_delta * 0.05,
            "loop vertex wrap remained visible: {}",
            runtime.wrap_vertex_delta
        );
        assert!(runtime.max_joint_angle_degrees < 15.0);
    }

    #[test]
    fn clamped_sampler_holds_one_shot_terminal_key() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let mut terminal = PoseBuffer::new();
        let mut held = PoseBuffer::new();
        let mut wrapped = PoseBuffer::new();
        model.sample_clip_clamped(0, 1.0, &mut terminal);
        model.sample_clip_clamped(0, 100.0, &mut held);
        model.sample_clip(0, 1.0, &mut wrapped);
        assert_eq!(trs_bits(&terminal[1]), trs_bits(&held[1]));
        assert_ne!(terminal[1].r.z.to_bits(), wrapped[1].r.z.to_bits());
    }

    #[test]
    fn named_node_transform_is_raw_animated_mesh_space() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let socket = model.node_index("handslot.r").expect("named socket");
        assert_eq!(model.node_index("missing"), None);
        assert!(model.node_mesh_transform(&Vec::new(), usize::MAX).is_none());

        let mut pose = PoseBuffer::new();
        model.sample_clip(0, 0.0, &mut pose);
        let rest = model.node_mesh_transform(&pose, socket).unwrap();
        let rest_tip = mat4_mul_point(&rest, Vec3f::default());
        // Root carries a large translation shared by the mesh and socket.
        // Mesh-space conversion must cancel it rather than leaking it into
        // every attached prop.
        assert!((rest_tip.x - 0.25).abs() < 1.0e-5);
        assert!((rest_tip.y - 0.5).abs() < 1.0e-5);
        let fallback = model.node_mesh_transform(&Vec::new(), socket).unwrap();
        let fallback_tip = mat4_mul_point(&fallback, Vec3f::default());
        assert!((fallback_tip.x - rest_tip.x).abs() < 1.0e-5);
        assert!((fallback_tip.y - rest_tip.y).abs() < 1.0e-5);

        // The socket is an ordinary child node, not an inverse-bind matrix.
        // Its parent animation rotates the raw attachment point with the hand.
        model.sample_clip(0, 0.999999, &mut pose);
        let turned = model.node_mesh_transform(&pose, socket).unwrap();
        let turned_tip = mat4_mul_point(&turned, Vec3f::default());
        assert!((turned_tip.x + 0.5).abs() < 1.0e-3, "x={}", turned_tip.x);
        assert!((turned_tip.y - 0.25).abs() < 1.0e-3, "y={}", turned_tip.y);
    }

    // ---- CPU references for the shader-side unpack, bit-for-bit ----

    fn unpack4u8(f: f32) -> [f32; 4] {
        let b = f.to_bits();
        [
            (b & 0xff) as f32 / 255.0,
            ((b >> 8) & 0xff) as f32 / 255.0,
            ((b >> 16) & 0xff) as f32 / 255.0,
            ((b >> 24) & 0xff) as f32 / 255.0,
        ]
    }

    fn unpack2f16(f: f32) -> (f32, f32) {
        let half = |h: u32| -> f32 {
            let (s, e, m) = ((h >> 15) & 1, (h >> 10) & 0x1f, h & 0x3ff);
            let v = match e {
                0 => (m as f32) * (-24f32).exp2(),
                0x1f => f32::INFINITY,
                _ => (1.0 + m as f32 / 1024.0) * ((e as i32 - 15) as f32).exp2(),
            };
            if s == 1 {
                -v
            } else {
                v
            }
        };
        let b = f.to_bits();
        (half(b & 0xffff), half(b >> 16))
    }

    /// The exact blend `DrawSceneSkinnedGpu.vertex` performs, on the CPU:
    /// unpack joints/weights from the packed lanes, fetch the three palette
    /// rows per joint from the flat texel stream, accumulate weighted dot
    /// products. Any drift between this and the shader text is a bug in one
    /// of them.
    fn gpu_skin_vertex(rest: &[f32], texels: &[f32], joint_base: usize) -> (Vec3f, Vec3f) {
        let p = [rest[0], rest[1], rest[2], 1.0];
        let (ox, oy) = unpack2f16(rest[3]);
        let n3 = {
            // oct_decode, as in the shader.
            let nz = 1.0 - ox.abs() - oy.abs();
            let t = (0.0 - nz).max(0.0);
            let sx = if ox >= 0.0 { 1.0 } else { -1.0 };
            let sy = if oy >= 0.0 { 1.0 } else { -1.0 };
            let v = [ox - t * sx, oy - t * sy, nz];
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            [v[0] / len, v[1] / len, v[2] / len]
        };
        let joints = unpack4u8(rest[5]);
        let weights = unpack4u8(rest[6]);
        let mut pos = [0.0f32; 3];
        let mut nrm = [0.0f32; 3];
        for k in 0..4 {
            let w = weights[k];
            if w == 0.0 {
                continue;
            }
            let j = (joints[k] * 255.0 + 0.5).floor() as usize;
            let base = (joint_base + j * PALETTE_TEXELS_PER_JOINT) * 4;
            for (row, r) in texels[base..base + 12].chunks_exact(4).enumerate() {
                pos[row] += (r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3] * p[3]) * w;
                nrm[row] += (r[0] * n3[0] + r[1] * n3[1] + r[2] * n3[2]) * w;
            }
        }
        (
            Vec3f { x: pos[0], y: pos[1], z: pos[2] },
            Vec3f { x: nrm[0], y: nrm[1], z: nrm[2] },
        )
    }

    /// Two plates, a floor and a lid 0.06 above it, all on joint 0 — the
    /// smallest rig where the rest-pose AO bake must produce contrast: the
    /// floor sees a blocked hemisphere at close range, the lid corners an
    /// open sky. The lid's authored side faces DOWN, at the floor: the
    /// evaluator honours sidedness (a surface occludes what its FRONT
    /// faces, the way a real rig's torso fronts its own armpit), so a lid
    /// authored skyward would read as the floor staring at a backface —
    /// i.e. a sample buried inside geometry — and be rejected, not shaded.
    fn build_plates_glb() -> Vec<u8> {
        let mut bin: Vec<u8> = Vec::new();
        let push_f32s = |bin: &mut Vec<u8>, v: &[f32]| {
            let at = bin.len();
            for f in v {
                bin.extend_from_slice(&f.to_le_bytes());
            }
            at
        };
        // The lid overhangs the floor on every side, so every floor vertex —
        // they are all corners — sees lid, not sky, straight up and around.
        let pos_off = push_f32s(
            &mut bin,
            &[
                0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, // floor
                -1.0, 0.06, -1.0, 2.0, 0.06, -1.0, -1.0, 0.06, 2.0, 2.0, 0.06, 2.0, // lid
            ],
        );
        let nrm_off = push_f32s(&mut bin, &{
            let mut n = Vec::new();
            for _ in 0..4 {
                n.extend_from_slice(&[0.0, 1.0, 0.0]); // floor faces up
            }
            for _ in 0..4 {
                n.extend_from_slice(&[0.0, -1.0, 0.0]); // lid faces DOWN, at it
            }
            n
        });
        let uv_off = push_f32s(&mut bin, &[0.0; 16]);
        let w_off = push_f32s(&mut bin, &{
            let mut w = Vec::new();
            for _ in 0..8 {
                w.extend_from_slice(&[1.0, 0.0, 0.0, 0.0]);
            }
            w
        });
        let j_off = bin.len();
        bin.extend_from_slice(&[0u8; 32]);
        let i_off = bin.len();
        // Winding agrees with the authored facing (floor up, lid down): the
        // evaluators orient by winding after twin dedup, so a fixture whose
        // winding lies about its side would measure the dedup pass, not AO.
        for i in [0u16, 2, 1, 2, 3, 1, 4, 5, 6, 6, 5, 7] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        let ibm_off = push_f32s(&mut bin, &Mat4f::identity().v);
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
"scenes":[{{"nodes":[0,1]}}],
"nodes":[{{"name":"root"}},{{"name":"body","mesh":0,"skin":0}}],
"skins":[{{"joints":[0],"inverseBindMatrices":6}}],
"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2,"WEIGHTS_0":3,"JOINTS_0":4}},"indices":5}}]}}],
"accessors":[
 {{"bufferView":0,"componentType":5126,"count":8,"type":"VEC3"}},
 {{"bufferView":1,"componentType":5126,"count":8,"type":"VEC3"}},
 {{"bufferView":2,"componentType":5126,"count":8,"type":"VEC2"}},
 {{"bufferView":3,"componentType":5126,"count":8,"type":"VEC4"}},
 {{"bufferView":4,"componentType":5121,"count":8,"type":"VEC4"}},
 {{"bufferView":5,"componentType":5123,"count":12,"type":"SCALAR"}},
 {{"bufferView":6,"componentType":5126,"count":1,"type":"MAT4"}}],
"bufferViews":[
 {{"buffer":0,"byteOffset":{pos_off},"byteLength":96}},
 {{"buffer":0,"byteOffset":{nrm_off},"byteLength":96}},
 {{"buffer":0,"byteOffset":{uv_off},"byteLength":64}},
 {{"buffer":0,"byteOffset":{w_off},"byteLength":128}},
 {{"buffer":0,"byteOffset":{j_off},"byteLength":32}},
 {{"buffer":0,"byteOffset":{i_off},"byteLength":24}},
 {{"buffer":0,"byteOffset":{ibm_off},"byteLength":64}}],
"buffers":[{{"byteLength":{}}}]}}"#,
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        glb
    }

    /// The AO the shader will see at output vertex `i`: unpack the shipped
    /// ao_uv lane and read the atlas texel under it.
    fn sample_rig_ao(rest: &SkinRestGpu, i: usize) -> f32 {
        let uv = crate::model::unpack_ao_uv(rest.vertices[i * SKIN_GPU_VERTEX_FLOATS + 7]);
        let x = ((uv[0] * rest.ao_size as f32) as usize).min(rest.ao_size - 1);
        let y = ((uv[1] * rest.ao_size as f32) as usize).min(rest.ao_size - 1);
        rest.ao_pixels[y * rest.ao_size + x] as f32 / 255.0
    }

    #[test]
    fn rest_ao_darkens_the_covered_floor() {
        let model = SkinnedModel::parse_glb(&build_plates_glb()).unwrap();
        let rest = model.rest_gpu();
        let (mut floor, mut nf, mut lid, mut nl) = (0.0f32, 0usize, 0.0f32, 0usize);
        for (i, src) in rest.source.iter().enumerate() {
            let ao = sample_rig_ao(&rest, i);
            if *src < 4 {
                floor += ao;
                nf += 1;
            } else {
                lid += ao;
                nl += 1;
            }
        }
        let (floor, lid) = (floor / nf.max(1) as f32, lid / nl.max(1) as f32);
        assert!(lid > 0.9, "open lid must stay unshaded: {lid}");
        assert!(
            floor < lid - 0.15,
            "covered floor must darken: floor {floor} vs lid {lid}"
        );
    }

    #[test]
    fn rest_gpu_bundle_survives_the_sidecar_roundtrip() {
        let model = SkinnedModel::parse_glb(&build_plates_glb()).unwrap();
        let rest = model.rest_gpu();
        let back = SkinRestGpu::from_bytes(&rest.to_bytes()).expect("roundtrip");
        assert_eq!(back.source_hash, model.rest_hash());
        assert_eq!(back.vertices.len(), rest.vertices.len());
        assert!(back.vertices.iter().zip(&rest.vertices).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert_eq!(back.indices, rest.indices);
        assert_eq!(back.source, rest.source);
        assert_eq!(back.ao_size, rest.ao_size);
        assert_eq!(back.ao_pixels, rest.ao_pixels);
        // A stale or foreign file must be rejected, not drawn.
        assert!(SkinRestGpu::from_bytes(&rest.to_bytes()[..40]).is_none());
        let mut wrong = rest.to_bytes();
        wrong[6] = 9; // version byte
        assert!(SkinRestGpu::from_bytes(&wrong).is_none());
    }

    #[test]
    fn gpu_rest_pack_roundtrips_joints_and_weights() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let rest = model.rest_gpu();
        // Chart splitting may grow the vertex count, never shrink it, and
        // every output vertex must name a real source.
        assert!(rest.vertices.len() >= model.vertex_count() * SKIN_GPU_VERTEX_FLOATS);
        assert_eq!(rest.vertices.len(), rest.source.len() * SKIN_GPU_VERTEX_FLOATS);
        for (src, packed) in rest
            .source
            .iter()
            .zip(rest.vertices.chunks_exact(SKIN_GPU_VERTEX_FLOATS))
        {
            let v = &model.vertices[*src as usize];
            // Split copies must keep the exact source position.
            assert_eq!(packed[0], v.pos.x);
            assert_eq!(packed[1], v.pos.y);
            assert_eq!(packed[2], v.pos.z);
            let joints = unpack4u8(packed[5]);
            let weights = unpack4u8(packed[6]);
            let mut sum = 0u32;
            for k in 0..4 {
                let j = (joints[k] * 255.0 + 0.5).floor() as u16;
                if weights[k] > 0.0 {
                    assert_eq!(j, v.joints[k], "joint index must survive the u8 lane");
                }
                assert!(
                    (weights[k] - v.weights[k]).abs() <= 1.5 / 255.0,
                    "weight drifted: {} vs {}",
                    weights[k],
                    v.weights[k]
                );
                sum += (weights[k] * 255.0 + 0.5).floor() as u32;
            }
            assert_eq!(sum, 255, "quantized weights must stay affine");
            let ao_uv = crate::model::unpack_ao_uv(packed[7]);
            assert!((0.0..=1.0).contains(&ao_uv[0]) && (0.0..=1.0).contains(&ao_uv[1]));
        }
    }

    #[test]
    fn gpu_skin_formula_matches_cpu_skinning() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let rest = model.rest_gpu();
        let mut pose = PoseBuffer::new();
        let mut palette = Vec::new();
        let mut cpu = Vec::new();
        let mut texels = Vec::new();
        for t in [0.0, 0.25, 0.6, 0.999999] {
            model.sample_clip(0, t, &mut pose);
            model.palette(&pose, &mut palette);
            model.skin_to_packed(&palette, &mut cpu);
            texels.clear();
            // Non-zero base: the shader offsets into a shared frame texture.
            texels.extend_from_slice(&[0.0; 8]);
            palette_texels(&palette, &mut texels);
            for (out_i, rv) in rest.vertices.chunks_exact(SKIN_GPU_VERTEX_FLOATS).enumerate() {
                // A chart-split duplicate must blend to the exact position
                // its source vertex does — the split may never move a vertex.
                let i = rest.source[out_i] as usize;
                let (pos, nrm) = gpu_skin_vertex(rv, &texels, 2);
                let c = &cpu[i * SKIN_VERTEX_FLOATS..];
                assert!(
                    (pos.x - c[0]).abs() < 1.0e-4
                        && (pos.y - c[1]).abs() < 1.0e-4
                        && (pos.z - c[2]).abs() < 1.0e-4,
                    "t={t} vertex {i}: gpu {:?} cpu ({}, {}, {})",
                    (pos.x, pos.y, pos.z),
                    c[0],
                    c[1],
                    c[2]
                );
                // Normals: compare directions after the same normalize.
                let (cx, cy) = unpack2f16(c[3]);
                let nz = 1.0 - cx.abs() - cy.abs();
                let tt = (0.0 - nz).max(0.0);
                let cd = [
                    cx - tt * if cx >= 0.0 { 1.0 } else { -1.0 },
                    cy - tt * if cy >= 0.0 { 1.0 } else { -1.0 },
                    nz,
                ];
                let cl = (cd[0] * cd[0] + cd[1] * cd[1] + cd[2] * cd[2]).sqrt();
                let nl = (nrm.x * nrm.x + nrm.y * nrm.y + nrm.z * nrm.z).sqrt();
                let dot =
                    (nrm.x * cd[0] + nrm.y * cd[1] + nrm.z * cd[2]) / (cl * nl).max(1.0e-8);
                assert!(dot > 0.995, "t={t} vertex {i}: normal diverged (dot {dot})");
            }
        }
    }

    #[test]
    fn posed_bounds_contain_every_skinned_vertex() {
        let model = SkinnedModel::parse_glb(&build_test_glb()).unwrap();
        let mut pose = PoseBuffer::new();
        let mut palette = Vec::new();
        let mut cpu = Vec::new();
        for t in [0.0, 0.3, 0.7] {
            model.sample_clip(0, t, &mut pose);
            model.palette(&pose, &mut palette);
            model.skin_to_packed(&palette, &mut cpu);
            let (min, max) = model.posed_bounds(&palette).expect("bounds");
            for v in cpu.chunks_exact(SKIN_VERTEX_FLOATS) {
                for (a, (lo, hi)) in [
                    (v[0], (min.x, max.x)),
                    (v[1], (min.y, max.y)),
                    (v[2], (min.z, max.z)),
                ] {
                    assert!(a >= lo - 1.0e-4 && a <= hi + 1.0e-4, "t={t}: {a} outside {lo}..{hi}");
                }
            }
        }
    }

}

#[cfg(test)]
mod generated_material_atlas_tests {
    use super::*;
    use makepad_gltf::{GlbTexturedPart, GlbSkinJoint, GlbPrimitiveSkin};

    fn skin(png: &[u8], outside_uv: bool) -> Vec<u8> {
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let uvs = [[0.0, 0.0], [if outside_uv { 2.0 } else { 1.0 }, 0.0], [0.0, 1.0]];
        let indices = [0, 1, 2];
        let part = |color| GlbTexturedPart {
            material_bytes: None,
            positions: &positions, uvs: &uvs, indices: &indices, base_color_png: png,
            normals: None, base_color_factor: Some(color), colors: None,
            lightmap_png: None, lightmap_uvs: None, detail_png: None, detail_scale: [1.0, 1.0],
        };
        let glb = makepad_gltf::write_glb_mesh_textured_parts(&[part([0.25, 0.0, 0.0, 1.0]), part([0.0, 0.5, 0.0, 1.0])], false);
        makepad_gltf::augment_glb_skin(&glb,
            &[GlbSkinJoint { name: "root".into(), parent: None, global_translation: [0.0; 3] }],
            &[GlbPrimitiveSkin { node: 0, primitive: 0, weights: vec![1.0; 3] },
              GlbPrimitiveSkin { node: 0, primitive: 1, weights: vec![1.0; 3] }]).unwrap()
    }

    #[test]
    fn material_atlas_keeps_primitive_colors_and_linear_factors() {
        let png = makepad_draw::Cx::encode_rgba_as_png(1, 1, &[255; 4]).unwrap();
        let glb = skin(&png, true); // A constant material is independent of UV wrap.
        let (model, atlas) = SkinnedModel::parse_glb_atlased(&glb).unwrap();
        assert_eq!(model.vertices.len(), 6);
        let color = |vertex: usize| {
            let uv = model.vertices[vertex].uv;
            atlas.data[(uv[1] * atlas.height as f32) as usize * atlas.width + (uv[0] * atlas.width as f32) as usize]
        };
        assert_eq!(color(0), 0xff89_0000); // linear .25 -> sRGB 137
        assert_eq!(color(3), 0xff00_bc00); // linear .5 -> sRGB 188
        assert_ne!(model.vertices[0].uv, model.vertices[3].uv);
        assert!(atlas.width <= 1024 && atlas.height <= 1024);
        assert_eq!(model.rest_gpu_flat().indices.len(), 6);
    }

    #[test]
    fn single_material_preserves_a_full_atlas_and_repeated_uvs() {
        let png = makepad_draw::Cx::encode_rgba_as_png(1024, 1, &vec![255; 1024 * 4]).unwrap();
        let uvs = [[0.0, 0.0], [2.0, 0.0], [-1.0, 1.0]];
        let glb = makepad_gltf::write_glb_mesh_skinned(&makepad_gltf::GlbSkinnedMesh {
            positions: &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: None, uvs: Some(&uvs), indices: &[0, 1, 2], joints_0: &[[0; 4]; 3],
            weights_0: &[[1.0, 0.0, 0.0, 0.0]; 3],
            joints: &[makepad_gltf::GlbJoint::at("root", None, [0.0; 3], [0.0; 3])],
            clips: &[], base_color_png: Some(&png),
        });
        let (model, atlas) = SkinnedModel::parse_glb_atlased(&glb).unwrap();
        assert_eq!((atlas.width, atlas.height), (1024, 1));
        assert_eq!(model.vertices.iter().map(|v| v.uv).collect::<Vec<_>>(), uvs);
    }

    #[test]
    fn textured_atlas_rejects_out_of_range_uvs_without_seam_corruption() {
        let png = makepad_draw::Cx::encode_rgba_as_png(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]).unwrap();
        assert!(SkinnedModel::parse_glb_atlased(&skin(&png, true)).is_err());
        let (model, atlas) = SkinnedModel::parse_glb_atlased(&skin(&png, false)).unwrap();
        assert!(model.vertices.iter().all(|vertex| vertex.uv.iter().all(|v| (0.0..=1.0).contains(v))));
        assert!(atlas.width * atlas.height <= 1024 * 1024);
    }

    #[test]
    fn generated_rigs_with_no_gait_get_only_an_internal_neutral_display_clip() {
        let png = makepad_draw::Cx::encode_rgba_as_png(1, 1, &[255; 4]).unwrap();
        for authored in [false, true] {
            let (mut model, _) = SkinnedModel::parse_glb_atlased(&skin(&png, false)).unwrap();
            if authored { model.clips.push(AnimClip { name: "wave".into(), duration: 2.0, channels: Vec::new() }); }
            let authored_count = model.clips.len();
            let (idle, walk) = model.display_gait_clips();
            assert_eq!((idle, walk), (authored_count, authored_count));
            assert_eq!(model.clips.len(), authored_count + 1);
            assert!(model.clips[idle].channels.is_empty());
            assert_eq!(model.display_gait_clips(), (idle, walk));
            assert_eq!(model.clips.len(), authored_count + 1);
            assert!(model.gait_clips().is_none());
            if authored { assert_eq!(model.clips[0].name, "wave"); }
            let mut pose = model.rest_pose();
            model.sample_clip(walk, 0.5, &mut pose);
        }
    }

}
