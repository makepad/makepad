//! Partition large opaque draw layers on the preparation worker. Collision,
//! authored indices and material bindings stay at model scope.

use super::{PreparedStaticLayer, PreparedStaticPreview};
use crate::model::MODEL_VERTEX_FLOATS as STRIDE;
use makepad_draw::{vec3f, Vec3f};

// Keep a few thousand triangles per draw even on very sparse meshes. A
// compact group is already culled well as a whole, regardless of density.
const MIN_TRIANGLES: usize = 4096;
const CELL: f32 = 96.0;

pub(super) fn split(model: &mut PreparedStaticPreview, mut spare: usize) {
    if !model.lods.is_empty() || model.lm_source.is_some() || model.sky.is_some()
        || !model.anim_parts.is_empty() || !model.driven_parts.is_empty() || !model.liquids.is_empty()
        || !model.layers().any(|l| l.indices.len() >= MIN_TRIANGLES * 6)
    {
        return;
    }
    let mut extra = std::mem::take(&mut model.extra);
    let mut groups = Vec::new();
    partition(&mut model.main, &mut groups, &mut spare);
    for mut layer in extra.drain(..) {
        let start = groups.len();
        partition(&mut layer, &mut groups, &mut spare);
        groups.insert(start, layer);
    }
    model.extra = groups;
}

struct Triangle {
    center: [f32; 3],
    indices: [u32; 3],
}

fn divide<'a>(tris: &'a mut [Triangle], leaves: &mut Vec<&'a [Triangle]>) {
    if tris.len() >= MIN_TRIANGLES * 2 {
        let mut lo = tris[0].center;
        let mut hi = lo;
        for t in &*tris {
            for i in 0..3 {
                lo[i] = lo[i].min(t.center[i]);
                hi[i] = hi[i].max(t.center[i]);
            }
        }
        let span = |i: usize| hi[i] - lo[i];
        let axis = (0..3).max_by(|&a, &b| span(a).total_cmp(&span(b))).unwrap();
        if span(axis) > CELL {
            let mid = tris.len() / 2;
            tris.select_nth_unstable_by(mid, |a, b| a.center[axis].total_cmp(&b.center[axis]));
            let (left, right) = tris.split_at_mut(mid);
            divide(left, leaves);
            divide(right, leaves);
            return;
        }
    }
    leaves.push(tris);
}

fn partition(layer: &mut PreparedStaticLayer, groups: &mut Vec<PreparedStaticLayer>, spare: &mut usize) {
    if layer.indices.len() < MIN_TRIANGLES * 6 || layer.pbr.transmission > 0.0
        || layer.surface.as_ref().is_some_and(|s| {
            let d = &s.definition;
            d.alpha_mode == 2 || d.base_alpha < 1.0 || d.impostor > 0.0 || d.wind > 0.0
                || s.splat.as_ref().is_some_and(|paint| paint.grid_lod)
        })
    {
        return;
    }
    let mut triangles = layer.indices.chunks_exact(3).map(|t| {
        let mut center = [0.0; 3];
        for &i in t {
            let at = i as usize * STRIDE;
            for k in 0..3 { center[k] += layer.vertices[at + k] * (1.0 / 3.0); }
        }
        Triangle { center, indices: [t[0], t[1], t[2]] }
    }).collect::<Vec<_>>();
    let mut leaves = Vec::new();
    divide(&mut triangles, &mut leaves);
    if leaves.len() == 1 { return; }

    let mut remap = vec![u32::MAX; layer.vertices.len() / STRIDE];
    let mut touched = Vec::new();
    let mut parts = Vec::with_capacity(leaves.len());
    let mut floats = 0;
    for leaf in leaves {
        let mut vertices = Vec::new();
        let mut indices = Vec::with_capacity(leaf.len() * 3);
        let mut lo = Vec3f::all(f32::INFINITY);
        let mut hi = Vec3f::all(f32::NEG_INFINITY);
        for triangle in leaf {
            for i in triangle.indices {
                let index = &mut remap[i as usize];
                if *index == u32::MAX {
                    *index = (vertices.len() / STRIDE) as u32;
                    touched.push(i);
                    let at = i as usize * STRIDE;
                    let v = &layer.vertices[at..at + STRIDE];
                    let p = vec3f(v[0], v[1], v[2]);
                    lo = Vec3f::min_componentwise(lo, p);
                    hi = Vec3f::max_componentwise(hi, p);
                    vertices.extend_from_slice(v);
                }
                indices.push(*index);
            }
        }
        for i in touched.drain(..) { remap[i as usize] = u32::MAX; }
        floats += vertices.len();
        parts.push((vertices, indices, (lo, hi)));
    }
    // Boundary vertices can be shared by multiple leaves. Keep the
    // original batch if their duplication exceeds the model's budget.
    let bytes = floats.saturating_sub(layer.vertices.len()) * 4;
    if bytes > *spare { return; }
    *spare -= bytes;
    layer.vertices = Vec::new();
    layer.indices = Vec::new();
    let mut parts = parts.into_iter();
    let (vertices, indices, bounds) = parts.next().unwrap();
    groups.extend(parts.map(|(vertices, indices, bounds)| PreparedStaticLayer {
        vertices, indices, cluster_bounds: Some(bounds), ..layer.clone()
    }));
    layer.vertices = vertices;
    layer.indices = indices;
    layer.cluster_bounds = Some(bounds);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn spatial_layers_preserve_winding_packed_vertices_collision_and_textures() {
        let mut source = super::super::terrain::fixture();
        source.pbr.surface = None;
        for (i, v) in source.vertices.chunks_exact_mut(STRIDE).enumerate() {
            v[6] = f32::from_bits(0xff810000 + i as u32);
        }
        let vertices = source.vertices.clone();
        let indices = source.indices.clone();
        let model = PreparedStaticPreview::prepare(source).unwrap();
        assert!(!model.extra.is_empty());
        assert_eq!(*model.mesh_indices, indices);
        let mut recovered = Vec::new();
        for layer in model.layers() {
            assert!(Arc::ptr_eq(&layer.texture, &model.main.texture));
            let (lo, hi) = layer.cluster_bounds.unwrap();
            for tri in layer.indices.chunks_exact(3) {
                let mut row = [0; 3];
                for (corner, &index) in tri.iter().enumerate() {
                    let i = index as usize * STRIDE;
                    let v = &layer.vertices[i..i + STRIDE];
                    let p = vec3f(v[0], v[1], v[2]);
                    assert_eq!(Vec3f::min_componentwise(p, lo), lo);
                    assert_eq!(Vec3f::max_componentwise(p, hi), hi);
                    let id = v[6].to_bits() - 0xff810000;
                    let n = id as usize * STRIDE;
                    assert!(vertices[n..n + STRIDE].iter().zip(v).all(|(a, b)| a.to_bits() == b.to_bits()));
                    row[corner] = id;
                }
                recovered.push(row);
            }
        }
        let mut original: Vec<[u32; 3]> = indices.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect();
        original.sort_unstable();
        recovered.sort_unstable();
        assert_eq!(recovered, original);
    }

    #[test]
    fn small_extent_transmission_and_budget_keep_single_batch() {
        let mut source = super::super::terrain::fixture();
        source.pbr.surface = None;
        source.pbr.transmission = 0.5;
        let mut layer = PreparedStaticPreview::prepare(source).unwrap().main;
        assert!(layer.cluster_bounds.is_none());
        let mut groups = Vec::new();
        layer.pbr.transmission = 0.0;
        partition(&mut layer, &mut groups, &mut 0);
        assert!(groups.is_empty());
        for v in layer.vertices.chunks_exact_mut(STRIDE) {
            v[0] *= 0.1;
            v[2] *= 0.1;
        }
        let mut bytes = usize::MAX;
        partition(&mut layer, &mut groups, &mut bytes);
        assert!(groups.is_empty());
        assert!(layer.cluster_bounds.is_none());
    }
}
