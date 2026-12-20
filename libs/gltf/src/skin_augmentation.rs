//! Lossless skin and skeleton augmentation for an existing GLB.
//!
//! SkinTokens predicts absolute joint heads plus dense per-vertex weights.
//! Rebuilding the mesh from those results would discard material graphs,
//! textures, extensions, primitive boundaries and vendor metadata. This
//! module instead preserves the original JSON fields and BIN bytes, appends
//! only skinning accessors, and adds translation-only joint nodes. A native
//! animation retargeter can subsequently add rotations to those nodes.
#![forbid(unsafe_code)]

use crate::augment::{number, object, string, validation, GlbRewrite};
use crate::{GltfError, GltfNode};
use makepad_math::{Mat4f, Quat};
use makepad_micro_serde::JsonValue;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::size_of;

const ARRAY_BUFFER: usize = 34962;
const FLOAT: usize = 5126;
const UNSIGNED_BYTE: usize = 5121;
const UNSIGNED_SHORT: usize = 5123;
const EPS: f32 = 1.0e-8;

/// One SkinTokens joint. `global_translation` is the decoded absolute joint
/// head in the source GLB's scene coordinate system. The augmenter converts
/// it to a parent-local glTF node translation. SkinTokens does not predict a
/// bone roll or rest rotation, so the native contract intentionally uses an
/// identity rest rotation and lets animation target hierarchy-edge vectors.
#[derive(Clone, Debug, PartialEq)]
pub struct GlbSkinJoint {
    pub name: String,
    pub parent: Option<usize>,
    pub global_translation: [f32; 3],
}

/// Dense SkinTokens weights for one original mesh primitive.
///
/// `weights` is vertex-major `[vertex_count, joint_count]`. The augmenter
/// reproduces the reference export boundary by ranking each row, keeping the
/// strongest four influences, and renormalizing those four to sum to one.
#[derive(Clone, Debug, PartialEq)]
pub struct GlbPrimitiveSkin {
    /// Existing node that instantiates the mesh to skin.
    pub node: usize,
    /// Primitive ordinal within that node's mesh.
    pub primitive: usize,
    /// Float64 is intentional: the SkinTokens reference transfers sampled
    /// f32 sigmoid columns with SciPy/NumPy f64 distances and performs its
    /// top-four normalization in f64. The four serialized glTF lanes are
    /// converted to f32 only after that division.
    pub weights: Vec<f64>,
}

fn as_object_mut<'a>(value: &'a mut JsonValue, label: &str) -> Result<&'a mut HashMap<String, JsonValue>, GltfError> {
    match value {
        JsonValue::Object(fields) => Ok(fields),
        _ => Err(validation(format!("glTF '{label}' is not an object"))),
    }
}

fn as_array_mut<'a>(value: &'a mut JsonValue, label: &str) -> Result<&'a mut Vec<JsonValue>, GltfError> {
    match value {
        JsonValue::Array(values) => Ok(values),
        _ => Err(validation(format!("glTF '{label}' is not an array"))),
    }
}

fn trs_matrix(node: &GltfNode) -> Result<Mat4f, GltfError> {
    if let Some(matrix) = node.matrix {
        if node.translation.is_some() || node.rotation.is_some() || node.scale.is_some() {
            return Err(validation("glTF node mixes matrix and TRS transforms"));
        }
        if matrix.iter().any(|value| !value.is_finite()) {
            return Err(validation("glTF node matrix contains a non-finite value"));
        }
        return Ok(Mat4f { v: matrix });
    }
    let t = node.translation.unwrap_or([0.0; 3]);
    let r = node.rotation.unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let s = node.scale.unwrap_or([1.0; 3]);
    if t.iter().chain(&r).chain(&s).any(|value| !value.is_finite()) {
        return Err(validation("glTF node TRS contains a non-finite value"));
    }
    if s.iter().any(|value| value.abs() <= EPS) {
        return Err(validation("glTF node has a singular scale"));
    }
    let q_len = r.iter().map(|value| value * value).sum::<f32>().sqrt();
    if q_len <= EPS {
        return Err(validation("glTF node has a zero-length quaternion"));
    }
    let q = Quat {
        x: r[0] / q_len,
        y: r[1] / q_len,
        z: r[2] / q_len,
        w: r[3] / q_len,
    };
    let (x2, y2, z2) = (q.x + q.x, q.y + q.y, q.z + q.z);
    let (xx, yy, zz) = (q.x * x2, q.y * y2, q.z * z2);
    let (xy, xz, yz) = (q.x * y2, q.x * z2, q.y * z2);
    let (wx, wy, wz) = (q.w * x2, q.w * y2, q.w * z2);
    Ok(Mat4f {
        v: [
            (1.0 - yy - zz) * s[0],
            (xy + wz) * s[0],
            (xz - wy) * s[0],
            0.0,
            (xy - wz) * s[1],
            (1.0 - xx - zz) * s[1],
            (yz + wx) * s[1],
            0.0,
            (xz + wy) * s[2],
            (yz - wx) * s[2],
            (1.0 - xx - yy) * s[2],
            0.0,
            t[0],
            t[1],
            t[2],
            1.0,
        ],
    })
}

fn node_world_matrices(nodes: &[GltfNode]) -> Result<Vec<Mat4f>, GltfError> {
    let mut parents = vec![None; nodes.len()];
    for (parent, node) in nodes.iter().enumerate() {
        for &child in node.children.as_deref().unwrap_or(&[]) {
            if child >= nodes.len() {
                return Err(validation(format!("glTF node child {child} is out of range")));
            }
            if parents[child].replace(parent).is_some() {
                return Err(validation(format!("glTF node {child} has multiple parents")));
            }
        }
    }
    let locals = nodes.iter().map(trs_matrix).collect::<Result<Vec<_>, _>>()?;
    let mut worlds = vec![Mat4f::identity(); nodes.len()];
    let mut state = vec![0u8; nodes.len()];
    fn resolve(
        node: usize,
        parents: &[Option<usize>],
        locals: &[Mat4f],
        worlds: &mut [Mat4f],
        state: &mut [u8],
    ) -> Result<Mat4f, GltfError> {
        match state[node] {
            2 => return Ok(worlds[node]),
            1 => return Err(validation(format!("glTF node hierarchy cycles at node {node}"))),
            _ => {}
        }
        state[node] = 1;
        let world = match parents[node] {
            Some(parent) => Mat4f::mul(&resolve(parent, parents, locals, worlds, state)?, &locals[node]),
            None => locals[node],
        };
        worlds[node] = world;
        state[node] = 2;
        Ok(world)
    }
    for node in 0..nodes.len() {
        resolve(node, &parents, &locals, &mut worlds, &mut state)?;
    }
    Ok(worlds)
}

fn inverse_checked(matrix: Mat4f, label: &str) -> Result<Mat4f, GltfError> {
    let inverse = matrix.invert();
    let identity = Mat4f::mul(&matrix, &inverse);
    let expected = Mat4f::identity();
    let error = identity
        .v
        .iter()
        .zip(expected.v)
        .map(|(actual, expected)| (actual - expected).abs())
        .fold(0.0f32, f32::max);
    if !error.is_finite() || error > 2.0e-3 {
        return Err(validation(format!("{label} is singular or numerically unstable")));
    }
    Ok(inverse)
}

fn f32_bytes(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    let values = values.into_iter();
    let mut bytes = Vec::with_capacity(values.size_hint().0 * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn validate_joint_count(count: usize) -> Result<(), GltfError> {
    if count == 0 {
        return Err(validation("skin requires at least one joint"));
    }
    if count > u16::MAX as usize + 1 {
        return Err(validation("glTF JOINTS_0 cannot address more than 65536 joints"));
    }
    Ok(())
}

fn validate_joints(joints: &[GlbSkinJoint]) -> Result<(usize, Vec<Vec<usize>>), GltfError> {
    validate_joint_count(joints.len())?;
    let mut names = HashSet::with_capacity(joints.len());
    let mut roots = Vec::new();
    let mut children = vec![Vec::new(); joints.len()];
    for (joint_index, joint) in joints.iter().enumerate() {
        if joint.name.trim().is_empty() || !names.insert(joint.name.as_str()) {
            return Err(validation(format!("joint {joint_index} has an empty or duplicate name")));
        }
        if joint.global_translation.iter().any(|value| !value.is_finite()) {
            return Err(validation(format!("joint {joint_index} has a non-finite head")));
        }
        match joint.parent {
            Some(parent) if parent >= joints.len() => {
                return Err(validation(format!("joint {joint_index} parent {parent} is out of range")));
            }
            Some(parent) if parent == joint_index => {
                return Err(validation(format!("joint {joint_index} is its own parent")));
            }
            Some(parent) => children[parent].push(joint_index),
            None => roots.push(joint_index),
        }
    }
    if roots.len() != 1 {
        return Err(validation(format!("skin must have exactly one skeleton root, found {}", roots.len())));
    }
    let mut seen = vec![0u8; joints.len()];
    fn visit(joint: usize, children: &[Vec<usize>], seen: &mut [u8]) -> Result<(), GltfError> {
        if seen[joint] == 1 {
            return Err(validation(format!("joint hierarchy cycles at joint {joint}")));
        }
        if seen[joint] == 2 {
            return Ok(());
        }
        seen[joint] = 1;
        for &child in &children[joint] {
            visit(child, children, seen)?;
        }
        seen[joint] = 2;
        Ok(())
    }
    visit(roots[0], &children, &mut seen)?;
    if seen.iter().any(|state| *state != 2) {
        return Err(validation("joint hierarchy contains a disconnected cycle"));
    }
    Ok((roots[0], children))
}

/// The two glTF skin accessors for one primitive, in render vertex order.
/// Only normalized four-lane records can enter these buffers.
#[derive(Clone, Debug)]
pub struct GlbPackedSkin {
    joint_count: usize,
    joints: Vec<u8>,
    weights: Vec<u8>,
}

impl GlbPackedSkin {
    /// Four unsigned joint IDs and four f32 weights per vertex.
    pub const MAX_VERTEX_BYTES: usize = 4 * (size_of::<u16>() + size_of::<f32>());

    pub fn new(joint_count: usize) -> Result<Self, GltfError> {
        validate_joint_count(joint_count)?;
        Ok(Self { joint_count, joints: Vec::new(), weights: Vec::new() })
    }

    /// Append positive influences in strictly increasing joint order.
    /// Missing IDs have zero weight. A rejected row leaves both buffers intact.
    pub fn push_sparse(&mut self, row: impl IntoIterator<Item = (u32, f64)>) -> Result<(), GltfError> {
        self.push_row(row.into_iter().map(|(id, weight)| (id as usize, weight)), true)
    }

    fn from_dense(dense: &[f64], vertex_count: usize, joint_count: usize) -> Result<Self, GltfError> {
        let expected = vertex_count.checked_mul(joint_count)
            .ok_or_else(|| validation("dense skin dimensions overflow"))?;
        if dense.len() != expected {
            return Err(validation(format!(
                "dense skin has {} values, expected {} vertices x {} joints = {}",
                dense.len(), vertex_count, joint_count, expected
            )));
        }
        let mut packed = Self::new(joint_count)?;
        for row in dense.chunks_exact(joint_count) {
            packed.push_row(row.iter().copied().enumerate(), false)?;
        }
        Ok(packed)
    }

    fn vertex_count(&self) -> usize {
        self.weights.len() / size_of::<[f32; 4]>()
    }

    fn push_row(&mut self, row: impl Iterator<Item = (usize, f64)>, sparse: bool) -> Result<(), GltfError> {
        let vertex = self.vertex_count();
        let mut top = [(0u16, 0.0f64); 4];
        let mut kept = 0usize;
        let mut previous = None;
        for (joint, weight) in row {
            if !weight.is_finite() || weight < 0.0 {
                return Err(validation(format!("skin weights for vertex {vertex} are non-finite or negative")));
            }
            if sparse {
                if joint >= self.joint_count || previous.is_some_and(|p| p >= joint) {
                    return Err(validation(format!("invalid or unordered sparse joint {joint} at vertex {vertex}")));
                }
                if weight as f32 <= 0.0 {
                    return Err(validation(format!("unrepresentable sparse weight at vertex {vertex}")));
                }
                previous = Some(joint);
            }
            // Both inputs visit joints in ascending order. Strict insertion
            // keeps the lower ID on ties, including at the fourth lane.
            let mut lane = kept;
            while lane > 0 && weight.total_cmp(&top[lane - 1].1).is_gt() {
                if lane < 4 { top[lane] = top[lane - 1]; }
                lane -= 1;
            }
            if lane < 4 {
                top[lane] = (joint as u16, weight);
                kept = (kept + 1).min(4);
            }
        }
        let sum = top[..kept].iter().map(|&(_, weight)| weight).sum::<f64>();
        if !sum.is_finite() || sum <= 0.0 {
            return Err(validation(format!("skin weights for vertex {vertex} have zero top-four sum")));
        }
        // Match dense zero columns in ascending ID order. Any remaining
        // lanes beyond the skeleton size keep the original (0, 0) padding.
        for joint in 0..self.joint_count.min(4) {
            if kept == 4 { break; }
            if !top[..kept].iter().any(|&(id, _)| id as usize == joint) {
                top[kept].0 = joint as u16;
                kept += 1;
            }
        }
        for (joint, weight) in top {
            if self.joint_count <= 256 {
                self.joints.push(joint as u8);
            } else {
                self.joints.extend_from_slice(&joint.to_le_bytes());
            }
            self.weights.extend_from_slice(&((weight / sum) as f32).to_le_bytes());
        }
        Ok(())
    }
}

enum SkinSource<'a> {
    Dense(&'a [f64]),
    Packed(&'a GlbPackedSkin),
}

/// Add SkinTokens joints and weights to an existing, unskinned GLB without
/// rebuilding any original geometry or material data.
///
/// Each mesh node receives its own skin because inverse bind matrices include
/// that node's global bind transform. A mesh instanced by more than one
/// skinned node is rejected: glTF attributes live on the mesh, while the
/// SkinTokens inference samples each world-space occurrence independently.
pub fn augment_glb_skin(
    input: &[u8],
    joints: &[GlbSkinJoint],
    primitive_skins: &[GlbPrimitiveSkin],
) -> Result<Vec<u8>, GltfError> {
    let mut skins = primitive_skins.iter().map(|p| (p.node, p.primitive, SkinSource::Dense(&p.weights)));
    augment_skin(input, joints, &mut skins)
}

/// Skin one mesh node with prepacked accessors, in mesh primitive order.
pub fn augment_glb_skin_packed(
    input: &[u8],
    joints: &[GlbSkinJoint],
    node: usize,
    primitive_skins: &[GlbPackedSkin],
) -> Result<Vec<u8>, GltfError> {
    let mut skins = primitive_skins.iter().enumerate().map(|(i, p)| (node, i, SkinSource::Packed(p)));
    augment_skin(input, joints, &mut skins)
}

fn augment_skin<'a>(
    input: &[u8],
    joints: &[GlbSkinJoint],
    primitive_skins: &mut dyn ExactSizeIterator<Item = (usize, usize, SkinSource<'a>)>,
) -> Result<Vec<u8>, GltfError> {
    let (root_joint, children) = validate_joints(joints)?;
    if primitive_skins.len() == 0 {
        return Err(validation("skin requires weights for at least one mesh primitive"));
    }
    let mut rewrite = GlbRewrite::begin(input)?;
    if rewrite.document.skins.as_ref().is_some_and(|skins| !skins.is_empty())
        || rewrite.document.nodes_slice().iter().any(|node| node.skin.is_some())
    {
        return Err(validation("lossless skin augmentation requires an unskinned input GLB"));
    }
    let original_node_count = rewrite.document.nodes_slice().len();
    let worlds = node_world_matrices(rewrite.document.nodes_slice())?;
    let mut grouped: BTreeMap<usize, BTreeMap<usize, SkinSource<'a>>> = BTreeMap::new();
    let mut mesh_owner = HashMap::new();
    for (node_index, primitive_index, skin) in primitive_skins {
        let node = rewrite
            .document
            .nodes_slice()
            .get(node_index)
            .ok_or_else(|| validation(format!("skin target node {node_index} is out of range")))?;
        let mesh_index = node
            .mesh
            .ok_or_else(|| validation(format!("skin target node {node_index} has no mesh")))?;
        if let Some(previous) = mesh_owner.insert(mesh_index, node_index) {
            if previous != node_index {
                return Err(validation(format!(
                    "mesh {mesh_index} is instanced by skin target nodes {previous} and {node_index}; per-instance weights are ambiguous"
                )));
            }
        }
        if grouped.entry(node_index).or_default().insert(primitive_index, skin).is_some() {
            return Err(validation(format!(
                "duplicate skin weights for node {node_index} primitive {primitive_index}"
            )));
        }
    }
    for (&node_index, primitive_map) in &grouped {
        let mesh_index = rewrite.document.nodes_slice()[node_index].mesh.unwrap();
        let mesh = &rewrite.document.meshes_slice()[mesh_index];
        if primitive_map.len() != mesh.primitives.len()
            || (0..mesh.primitives.len()).any(|primitive| !primitive_map.contains_key(&primitive))
        {
            return Err(validation(format!(
                "node {node_index} must provide weights for all {} mesh primitives",
                mesh.primitives.len()
            )));
        }
    }

    let mut views = rewrite.take_array("bufferViews")?;
    let mut accessors = rewrite.take_array("accessors")?;
    let mut meshes_json = rewrite.take_array("meshes")?;
    let mut nodes_json = rewrite.take_array("nodes")?;
    if nodes_json.len() != original_node_count
        || meshes_json.len() != rewrite.document.meshes_slice().len()
    {
        return Err(validation("typed glTF document and source JSON disagree"));
    }

    for (&node_index, primitive_map) in &grouped {
        let mesh_index = rewrite.document.nodes_slice()[node_index].mesh.unwrap();
        let mesh_json = as_object_mut(&mut meshes_json[mesh_index], &format!("meshes[{mesh_index}]"))?;
        let primitives_json = as_array_mut(
            mesh_json
                .get_mut("primitives")
                .ok_or_else(|| validation(format!("mesh {mesh_index} has no primitives array")))?,
            &format!("meshes[{mesh_index}].primitives"),
        )?;
        for (&primitive_index, primitive_skin) in primitive_map {
            let primitive = &rewrite.document.meshes_slice()[mesh_index].primitives[primitive_index];
            if primitive.attributes.contains_key("JOINTS_0") || primitive.attributes.contains_key("WEIGHTS_0") {
                return Err(validation(format!("mesh {mesh_index} primitive {primitive_index} is already skinned")));
            }
            let position_accessor = primitive.attributes.get("POSITION").ok_or_else(|| {
                validation(format!("mesh {mesh_index} primitive {primitive_index} has no POSITION"))
            })?;
            let vertex_count = rewrite.document.accessors_slice()[*position_accessor].count;
            let packed;
            let skin = match primitive_skin {
                SkinSource::Dense(values) => {
                    packed = GlbPackedSkin::from_dense(values, vertex_count, joints.len())?;
                    &packed
                }
                SkinSource::Packed(skin) => {
                    if skin.joint_count != joints.len() || skin.vertex_count() != vertex_count {
                        return Err(validation(format!(
                            "packed skin dimensions disagree with mesh {mesh_index} primitive {primitive_index} or skeleton"
                        )));
                    }
                    *skin
                }
            };
            let joint_accessor = rewrite.append_accessor(
                &mut views,
                &mut accessors,
                &skin.joints,
                if joints.len() <= 256 { UNSIGNED_BYTE } else { UNSIGNED_SHORT },
                vertex_count,
                "VEC4",
                false,
                Some(ARRAY_BUFFER),
                None,
                None,
            );
            let weight_accessor = rewrite.append_accessor(
                &mut views,
                &mut accessors,
                &skin.weights,
                FLOAT,
                vertex_count,
                "VEC4",
                false,
                Some(ARRAY_BUFFER),
                None,
                None,
            );
            let primitive_json = as_object_mut(
                &mut primitives_json[primitive_index],
                &format!("meshes[{mesh_index}].primitives[{primitive_index}]"),
            )?;
            let attributes = as_object_mut(
                primitive_json
                    .get_mut("attributes")
                    .ok_or_else(|| validation("mesh primitive has no attributes object"))?,
                "mesh primitive attributes",
            )?;
            attributes.insert("JOINTS_0".to_string(), number(joint_accessor));
            attributes.insert("WEIGHTS_0".to_string(), number(weight_accessor));
        }
    }

    let joint_node_base = nodes_json.len();
    for (joint_index, joint) in joints.iter().enumerate() {
        let translation = match joint.parent {
            Some(parent) => [
                joint.global_translation[0] - joints[parent].global_translation[0],
                joint.global_translation[1] - joints[parent].global_translation[1],
                joint.global_translation[2] - joints[parent].global_translation[2],
            ],
            None => joint.global_translation,
        };
        let mut fields = HashMap::from([
            ("name".to_string(), string(joint.name.clone())),
            (
                "translation".to_string(),
                JsonValue::Array(translation.into_iter().map(|value| JsonValue::F64(value as f64)).collect()),
            ),
        ]);
        if !children[joint_index].is_empty() {
            fields.insert(
                "children".to_string(),
                JsonValue::Array(children[joint_index].iter().map(|child| number(joint_node_base + child)).collect()),
            );
        }
        nodes_json.push(JsonValue::Object(fields));
    }

    let mut skins_json = Vec::with_capacity(grouped.len());
    let joint_node_indices = JsonValue::Array((0..joints.len()).map(|joint| number(joint_node_base + joint)).collect());
    for (&node_index, _) in &grouped {
        let mesh_world = worlds[node_index];
        let mut matrices = Vec::with_capacity(joints.len() * 16);
        for joint in joints {
            let mut joint_world = Mat4f::identity();
            joint_world.v[12..15].copy_from_slice(&joint.global_translation);
            let inverse_joint = inverse_checked(joint_world, "joint bind transform")?;
            matrices.extend_from_slice(&Mat4f::mul(&inverse_joint, &mesh_world).v);
        }
        let matrix_bytes = f32_bytes(matrices);
        let inverse_bind_accessor = rewrite.append_accessor(
            &mut views,
            &mut accessors,
            &matrix_bytes,
            FLOAT,
            joints.len(),
            "MAT4",
            false,
            None,
            None,
            None,
        );
        let skin_index = skins_json.len();
        skins_json.push(object([
            ("name", string(format!("makepad-skin-{node_index}"))),
            ("inverseBindMatrices", number(inverse_bind_accessor)),
            ("skeleton", number(joint_node_base + root_joint)),
            ("joints", joint_node_indices.clone()),
        ]));
        let node_json = as_object_mut(&mut nodes_json[node_index], &format!("nodes[{node_index}]"))?;
        node_json.insert("skin".to_string(), number(skin_index));
    }

    let mut scenes_json = rewrite.take_array("scenes")?;
    let root_node = number(joint_node_base + root_joint);
    if scenes_json.is_empty() {
        let mut parented = vec![false; original_node_count];
        for node in rewrite.document.nodes_slice() {
            for &child in node.children.as_deref().unwrap_or(&[]) {
                parented[child] = true;
            }
        }
        let mut roots = (0..original_node_count)
            .filter(|node| !parented[*node])
            .map(number)
            .collect::<Vec<_>>();
        roots.push(root_node.clone());
        scenes_json.push(object([("nodes", JsonValue::Array(roots))]));
        rewrite.insert("scene", number(0));
    } else {
        for (scene_index, scene) in scenes_json.iter_mut().enumerate() {
            let scene = as_object_mut(scene, &format!("scenes[{scene_index}]"))?;
            let nodes = scene
                .entry("nodes".to_string())
                .or_insert_with(|| JsonValue::Array(Vec::new()));
            let nodes = as_array_mut(nodes, &format!("scenes[{scene_index}].nodes"))?;
            // The joint nodes were appended above, so no source scene can
            // already reference this newly allocated index.
            nodes.push(root_node.clone());
        }
    }

    rewrite.put_array("bufferViews", views);
    rewrite.put_array("accessors", accessors);
    rewrite.put_array("meshes", meshes_json);
    rewrite.put_array("nodes", nodes_json);
    rewrite.put_array("skins", skins_json);
    rewrite.put_array("scenes", scenes_json);
    rewrite.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_glb_bytes, replace_glb_node_animations, GlbAnimPath, GlbNodeAnimChannel, GlbNodeAnimClip};

    fn fixture() -> Vec<u8> {
        let positions = [
            0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 1.0, 1.0,
        ];
        let mut bin = f32_bytes(positions);
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let json = format!(
            r#"{{"asset":{{"version":"2.0","generator":"oracle"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"name":"mesh","mesh":0,"translation":[5,0,0],"extras":{{"opaque":7}}}}],"meshes":[{{"name":"body","extensions":{{"VENDOR_mesh":{{"keep":true}}}},"primitives":[{{"attributes":{{"POSITION":0}},"material":0}},{{"attributes":{{"POSITION":1}},"material":1}}]}}],"materials":[{{"name":"red","extras":{{"keep":"a"}}}},{{"name":"blue"}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},{{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":36,"target":34962}},{{"buffer":0,"byteOffset":36,"byteLength":36,"target":34962}}],"buffers":[{{"byteLength":{}}}],"extensions":{{"VENDOR_root":{{"answer":42}}}}}}"#,
            bin.len()
        );
        let mut json = json.into_bytes();
        while json.len() % 4 != 0 {
            json.push(b' ');
        }
        let total = 12 + 8 + json.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        glb.extend_from_slice(&json);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        glb.extend_from_slice(&bin);
        glb
    }

    fn joints() -> Vec<GlbSkinJoint> {
        vec![
            GlbSkinJoint { name: "root".into(), parent: None, global_translation: [5.0, 0.0, 0.0] },
            GlbSkinJoint { name: "child".into(), parent: Some(0), global_translation: [5.0, 1.0, 0.0] },
        ]
    }

    fn primitive_skins() -> Vec<GlbPrimitiveSkin> {
        vec![
            GlbPrimitiveSkin {
                node: 0,
                primitive: 0,
                weights: vec![1.0, 0.0, 0.25, 0.75, 0.5, 0.5],
            },
            GlbPrimitiveSkin {
                node: 0,
                primitive: 1,
                weights: vec![0.0, 1.0, 0.6, 0.4, 0.1, 0.9],
            },
        ]
    }

    #[test]
    fn sparse_and_dense_skins_emit_identical_glbs_at_both_joint_widths() {
        let input = fixture();
        for count in [7, 256, 257] {
            let mut bones = joints();
            for i in bones.len()..count {
                bones.push(GlbSkinJoint { name: format!("bone_{i}"), parent: Some(0), global_translation: [5., i as f32, 0.] });
            }
            let last = (count - 1) as u32;
            let mut dense = vec![0.; 3 * count];
            let mut skin = GlbPackedSkin::new(count).unwrap();
            // The final joint wins in f64 but ties all the others in f32.
            for (v, row) in [
                vec![(0, 0.21), (1, 0.21), (2, 0.21), (3, 0.21), (4, 0.21), (last, 0.21000000001)],
                vec![(1, 0.2), (last, 0.25)],
                vec![(last, 1.)],
            ].into_iter().enumerate() {
                for &(joint, w) in &row { dense[v * count + joint as usize] = w; }
                skin.push_sparse(row).unwrap();
            }
            let ids = [last, 0, 1, 2, last, 1, 0, 2, last, 0, 1, 2];
            let joint_bytes: Vec<u8> = if count <= 256 {
                ids.map(|id| id as u8).to_vec()
            } else {
                ids.into_iter().flat_map(|id| (id as u16).to_le_bytes()).collect()
            };
            assert_eq!(skin.joints, joint_bytes);
            assert_eq!(skin.weights, f32_bytes([
                0.25, 0.25, 0.25, 0.25, (0.25f64 / 0.45) as f32, (0.2f64 / 0.45) as f32,
                0., 0., 1., 0., 0., 0.,
            ]));
            let original = [0, 1].map(|primitive| GlbPrimitiveSkin { node: 0, primitive, weights: dense.clone() });
            let packed = augment_glb_skin_packed(&input, &bones, 0, &[skin.clone(), skin]).unwrap();
            assert_eq!(packed, augment_glb_skin(&input, &bones, &original).unwrap());
        }
    }

    #[test]
    fn padding_respects_small_skeletons_and_dense_signed_zeros() {
        for (count, expected) in [(1, [0, 0, 0, 0]), (2, [1, 0, 0, 0]), (3, [2, 0, 1, 0])] {
            let mut skin = GlbPackedSkin::new(count).unwrap();
            skin.push_sparse([((count - 1) as u32, 1.)]).unwrap();
            assert_eq!(skin.joints, expected);
            assert_eq!(skin.weights, f32_bytes([1., 0., 0., 0.]));
        }
        let signed = GlbPackedSkin::from_dense(&[-0., 0., 0.5, -0., 0.], 1, 5).unwrap();
        assert_eq!(signed.joints, [2, 1, 4, 0]);
        assert_eq!(signed.weights, f32_bytes([1., 0., 0., -0.]));
    }

    #[test]
    fn invalid_rows_and_mismatched_accessors_are_rejected() {
        assert!(GlbPackedSkin::new(0).is_err());
        assert!(GlbPackedSkin::new(65_537).is_err());
        assert!(GlbPackedSkin::from_dense(&[1., 0.], 2, 2).is_err());
        assert!(GlbPackedSkin::from_dense(&[], usize::MAX, 2).is_err());
        assert!(GlbPackedSkin::from_dense(&[1., 2., 3., 4., -1.], 1, 5).is_err());
        let mut skin = GlbPackedSkin::new(2).unwrap();
        skin.push_sparse([(0, 1.)]).unwrap();
        for row in [
            vec![], vec![(0, 0.)], vec![(0, -0.1)], vec![(1, f64::NAN)], vec![(1, f64::INFINITY)],
            vec![(0, f64::MIN_POSITIVE)], vec![(2, 1.)], vec![(0, 0.4), (0, 0.6)],
            vec![(1, 0.4), (0, 0.6)], vec![(0, f64::MAX), (1, f64::MAX)],
        ] {
            assert!(skin.push_sparse(row).is_err());
            assert_eq!(skin.joints, [0, 1, 0, 0]);
            assert_eq!(skin.weights, f32_bytes([1., 0., 0., 0.]));
        }
        let input = fixture();
        assert!(augment_glb_skin_packed(&input, &joints(), 0, &[skin.clone(), skin]).is_err());
        let mut other = GlbPackedSkin::new(3).unwrap();
        for _ in 0..3 { other.push_sparse([(2, 1.)]).unwrap(); }
        assert!(augment_glb_skin_packed(&input, &joints(), 0, &[other.clone(), other]).is_err());
    }

    #[test]
    fn preserves_original_bytes_and_opaque_structure() {
        let input = fixture();
        let input_parsed = parse_glb_bytes(&input).unwrap();
        let output = augment_glb_skin(&input, &joints(), &primitive_skins()).unwrap();
        let parsed = parse_glb_bytes(&output).unwrap();
        let old_bin = input_parsed.bin_chunk.unwrap();
        assert_eq!(&parsed.bin_chunk.as_ref().unwrap()[..old_bin.len()], old_bin);
        assert_eq!(parsed.document.nodes_slice().len(), 3);
        assert_eq!(parsed.document.skins.as_ref().unwrap().len(), 1);
        for primitive in &parsed.document.meshes_slice()[0].primitives {
            assert!(primitive.attributes.contains_key("JOINTS_0"));
            assert!(primitive.attributes.contains_key("WEIGHTS_0"));
            assert!(primitive.material.is_some());
        }
        let json_len = u32::from_le_bytes(output[12..16].try_into().unwrap()) as usize;
        let json = std::str::from_utf8(&output[20..20 + json_len]).unwrap();
        assert!(json.contains("VENDOR_root"));
        assert!(json.contains("VENDOR_mesh"));
        assert!(json.contains("opaque"));

        let part = |name: &str, primitive, extras| crate::GlbAuthoringObject {
            name: name.into(), primitives: vec![primitive], extras, parent: None,
            transform: Default::default(), collision_mesh: None, lods: Vec::new(), lod_distances: Vec::new(),
        };
        let stripe_extras = object([("MAKEPAD_paint", JsonValue::Bool(true)), ("label", string("stripe"))]);
        let authoring = crate::GlbAuthoring {
            objects: vec![part("panel", 0, None), part("stripe", 1, Some(stripe_extras.clone()))],
            ..Default::default()
        };
        let authored = crate::augment_glb_authoring(&output, &authoring).unwrap();
        let parsed = parse_glb_bytes(&authored).unwrap();
        let node = |name: &str| parsed.document.nodes_slice().iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        assert_eq!(node("stripe").extras.as_ref(), Some(&stripe_extras), "authored extras survive skin export");
        let stripe = node("stripe__skin");
        let panel = node("panel__skin");
        assert!([stripe, panel].iter().all(|n| n.skin == Some(0) && n.mesh.is_some()));
        assert_eq!(stripe.extras, Some(object([("MAKEPAD_paint", JsonValue::Bool(true))])), "only paint follows the geometry");
        assert!(panel.extras.as_ref().and_then(|e| e.key("MAKEPAD_paint")).is_none(), "plain geometry has no paint flag");
    }

    #[test]
    fn output_is_deterministic_and_animation_ready() {
        let input = fixture();
        let make = || augment_glb_skin(&input, &joints(), &primitive_skins()).unwrap();
        let first = make();
        assert_eq!(first, make());
        let animated = replace_glb_node_animations(
            &first,
            &[GlbNodeAnimClip {
                name: "walk".into(),
                channels: vec![GlbNodeAnimChannel {
                    node: 2,
                    path: GlbAnimPath::Rotation,
                    times: vec![0.0, 1.0],
                    values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.70710677, 0.70710677],
                }],
            }],
        )
        .unwrap();
        assert_eq!(parse_glb_bytes(&animated).unwrap().document.animations.unwrap().len(), 1);
    }

    #[test]
    fn rejects_partial_primitive_mapping_and_zero_rows() {
        let input = fixture();
        let partial = vec![primitive_skins().remove(0)];
        assert!(augment_glb_skin(&input, &joints(), &partial)
            .unwrap_err()
            .to_string()
            .contains("all 2 mesh primitives"));
        let mut bad = primitive_skins();
        bad[0].weights[..2].fill(0.0);
        assert!(augment_glb_skin(&input, &joints(), &bad)
            .unwrap_err()
            .to_string()
            .contains("zero top-four sum"));
    }

}
