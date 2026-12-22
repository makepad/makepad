//! Static lamp casters. Spatial order is independent of draw order so the
//! same tree can answer narrow spots and each face of a point light.

use super::{casts_into, hash_mask, in_face, Face, ShadowRecord};
use crate::gpu_lightmap::GpuBakeMesh;
use makepad_draw::*;
use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Revisions owned by the renderer. The atlas path supplies world
/// primitives separately. Hidden terrain and voxels have no key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct StaticKey {
    pub models: u64,
    pub world: bool,
    pub terrain: Option<u64>,
    pub voxels: Option<u64>,
}

/// A pre-order BVH. A rejected node jumps straight past its subtree.
struct Node {
    min: Vec3f,
    max: Vec3f,
    after: usize,
    leaf: std::ops::Range<usize>,
}

#[derive(Default)]
pub(crate) struct StaticCasters {
    pub key: Option<StaticKey>,
    /// Reinstalling a model can keep its chart key but change its geometry.
    generation: u64,
    pub meshes: Vec<GpuBakeMesh>,
    order: Vec<usize>,
    nodes: Vec<Node>,
    groups: Vec<usize>,
    /// One representative per texture, however many trees use a leaf card.
    masks: Vec<usize>,
}

impl StaticCasters {
    pub fn index(&mut self, key: StaticKey) {
        self.key = Some(key);
        self.generation = self.generation.wrapping_add(1);
        self.order.clear();
        self.order.extend(0..self.meshes.len());
        self.nodes.clear();
        if !self.order.is_empty() {
            Self::build(&self.meshes, &mut self.nodes, &mut self.order, 0);
        }
        self.groups.clear();
        self.masks.clear();
        let mut textures = HashSet::new();
        let mut groups = HashMap::new();
        for (i, mesh) in self.meshes.iter().enumerate() {
            let mask = mesh.cutout.as_ref().map(|mask| {
                let id = mask.texture.texture_id();
                if textures.insert(id) { self.masks.push(i); }
                (id, mask.ctl().map(f32::to_bits))
            });
            let next = groups.len();
            self.groups.push(*groups.entry((mesh.geometry, mask)).or_insert(next));
        }
    }

    fn build(meshes: &[GpuBakeMesh], nodes: &mut Vec<Node>, rows: &mut [usize], first: usize) {
        let index = nodes.len();
        let (mut min, mut max) = (meshes[rows[0]].min, meshes[rows[0]].max);
        for &i in &rows[1..] {
            min = Vec3f::min_componentwise(min, meshes[i].min);
            max = Vec3f::max_componentwise(max, meshes[i].max);
        }
        let end = first + rows.len();
        nodes.push(Node { min, max, after: index + 1, leaf: first..end });
        if rows.len() <= 16 { return; }
        let size = max - min;
        let center = |i: usize| {
            let p = meshes[i].min + meshes[i].max;
            if size.x >= size.y && size.x >= size.z { p.x } else if size.y >= size.z { p.y } else { p.z }
        };
        let mid = rows.len() / 2;
        rows.select_nth_unstable_by(mid, |&a, &b| center(a).total_cmp(&center(b)));
        let (left, right) = rows.split_at_mut(mid);
        Self::build(meshes, nodes, left, first);
        Self::build(meshes, nodes, right, first + mid);
        nodes[index].leaf = 0..0;
        nodes[index].after = nodes.len();
    }
}

/// The standalone clustered API also accepts a caller's unversioned list.
/// Only that path has to derive an identity from each row every frame.
pub(crate) enum Casters<'a> {
    Indexed(&'a StaticCasters),
    Slice(&'a [GpuBakeMesh]),
}

impl<'a> Casters<'a> {
    pub fn meshes(&self) -> &'a [GpuBakeMesh] {
        match self {
            Self::Indexed(index) => &index.meshes,
            Self::Slice(meshes) => meshes,
        }
    }

    pub fn signature(&self, cx: &Cx) -> u64 {
        let mut hash = DefaultHasher::new();
        std::mem::discriminant(self).hash(&mut hash);
        match self {
            Self::Indexed(index) => {
                index.key.hash(&mut hash);
                index.generation.hash(&mut hash);
                for &i in &index.masks {
                    let mask = index.meshes[i].cutout.as_ref().unwrap();
                    mask.texture.uploaded_texel_generation(cx).hash(&mut hash);
                }
            }
            Self::Slice(meshes) => {
                meshes.len().hash(&mut hash);
                for m in *meshes {
                    m.geometry.hash(&mut hash);
                    cx.geometries[m.geometry].data_generation.hash(&mut hash);
                    m.transform.v.map(f32::to_bits).hash(&mut hash);
                    hash_mask(m.cutout.as_ref(), &mut hash);
                    if let Some(mask) = &m.cutout {
                        mask.texture.uploaded_texel_generation(cx).hash(&mut hash);
                    }
                }
            }
        }
        hash.finish()
    }

    pub(super) fn select(&self, face: &Face, record: &ShadowRecord, visible: &mut Vec<usize>) {
        visible.clear();
        match self {
            Self::Indexed(index) => {
                let mut next = 0;
                while let Some(node) = index.nodes.get(next) {
                    if !in_face(face, record.near, record.far, node.min, node.max) {
                        next = node.after;
                        continue;
                    }
                    for &i in &index.order[node.leaf.clone()] {
                        let mesh = &index.meshes[i];
                        if casts_into(face, record, mesh.min, mesh.max) { visible.push(i); }
                    }
                    next += 1;
                }
                // Equal geometry and coverage become one contiguous instance run.
                visible.sort_unstable_by_key(|&i| index.groups[i]);
            }
            Self::Slice(meshes) => {
                for (i, m) in meshes.iter().enumerate() {
                    if casts_into(face, record, m.min, m.max) { visible.push(i); }
                }
            }
        }
    }

    pub fn same_group(&self, a: usize, b: usize) -> bool {
        matches!(self, Self::Indexed(index) if index.groups[a] == index.groups[b])
    }
}
