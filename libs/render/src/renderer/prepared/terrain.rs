//! Resident distance levels for painted heightfields. Build them once on
//! the preparation worker from the same triangles that supply collision.

use super::{PreparedStaticLayer, PreparedStaticPreview};
use crate::material_surface::SplatSurface;
use crate::model::MODEL_VERTEX_FLOATS as STRIDE;
use makepad_draw::vec3f;
use std::sync::Arc;

pub(super) fn levels(root: &PreparedStaticPreview, mut remaining: usize) -> Vec<(f32, PreparedStaticPreview)> {
    let mut levels = Vec::new();
    let Some(paint) = root.main.pbr.surface.as_ref().and_then(|s| s.splat.as_deref()) else { return levels };
    let Some(lod) = &paint.lod else { return levels };
    if remaining == 0 || crate::asset_lod::validate_distances(lod.distances).is_err() || root.ao.is_some() || root.sdf.is_some()
        || !root.anim_parts.is_empty() || !root.driven_parts.is_empty() || root.sky.is_some() || !root.liquids.is_empty()
    {
        return levels;
    }
    let Some(mut grid) = Grid::read(root, paint) else { return levels };
    // Both projections use the same paint. A tile with cliffs needs the
    // full triplanar projection when one large triangle spans both parts.
    let source = root.layers().find(|l| l.pbr.surface.as_ref().is_some_and(|s| s.triplanar > 0.0))
        .unwrap_or(&root.main);
    let mut previous = root.mesh_indices.len();
    for (stride, distance) in [2, 4, 8].into_iter().zip(lod.distances) {
        if distance == f32::MAX || remaining == 0 { break; }
        grid.merge(stride);
        let (vertices, indices) = grid.mesh();
        let bytes = (vertices.len() + indices.len()) * 4;
        if indices.len() >= previous || bytes > remaining { continue; }
        remaining -= bytes;
        previous = indices.len();
        let positions = Arc::new(vertices.chunks_exact(STRIDE).map(|p| vec3f(p[0], p[1], p[2])).collect());
        let mesh_indices = Arc::new(indices.clone());
        let main = PreparedStaticLayer {
            cluster_bounds: None,
            vertices, indices, name: source.name.clone(), texture: source.texture.clone(),
            detail: source.detail.clone(), detail_scale: source.detail_scale, orm: source.orm.clone(),
            orm_on: source.orm_on, surface: source.surface.clone(), pbr: source.pbr.clone(), cutout: source.cutout,
        };
        levels.push((distance, PreparedStaticPreview {
            main, extra: Vec::new(), positions, mesh_indices, min: root.min, max: root.max, prelit: root.prelit,
            collider_parts: root.collider_parts.clone(), occluder_parts: root.occluder_parts.clone(), occluders: Default::default(),
            lods: Vec::new(), morph: None, ao: None, lm_source: None, bake_stream: None, sdf: None,
            emitters: Default::default(), authored_collisions: Default::default(), anim_parts: Vec::new(),
            driven_parts: Vec::new(), sky: None, liquids: Default::default(),
        }));
    }
    levels
}

struct Grid<'a> {
    width: usize,
    rows: usize,
    // The paint may extend a chunk beyond the geometry. Align every
    // stride to the first authored cells, independent of that padding.
    x0: usize,
    z0: usize,
    vertices: Vec<Option<&'a [f32; STRIDE]>>,
    // A bit per authored triangle in the cell starting at this vertex.
    faces: Vec<u8>,
    // Side of the merged square containing each cell. Zero bars merging.
    steps: Vec<u8>,
}

impl<'a> Grid<'a> {
    fn read(root: &'a PreparedStaticPreview, paint: &SplatSurface) -> Option<Self> {
        let lod = paint.lod.as_ref()?;
        let weights = &root.main.surface.as_ref()?.splat.as_ref()?.weights;
        let pages = paint.layers.len().div_ceil(4).max(1);
        let (width, rows) = (weights.width, weights.height / pages);
        if width < 3 || rows < 3 || width as f32 != paint.width || rows as f32 != paint.rows
            || rows * pages != weights.height || paint.band.is_some() || !(paint.cell > 0.0)
        {
            return None;
        }
        let mut vertices: Vec<Option<&[f32; STRIDE]>> = vec![None; width * rows];
        let mut faces = vec![0; width * rows];
        let (mut x0, mut z0) = (width, rows);
        let axis = |value: f32, origin: f32, count: usize| {
            let t = (value - origin) / paint.cell;
            let index = t.round() as usize;
            (index < count && (t - index as f32).abs() < 0.001).then_some(index)
        };
        for layer in root.layers() {
            let surface = layer.pbr.surface.as_ref()?;
            let other = surface.splat.as_deref()?;
            if surface.triplanar == 0.0 || layer.name != root.main.name || (!std::ptr::eq(other, paint) && other != paint) {
                return None;
            }
            let mut ids = Vec::with_capacity(layer.vertices.len() / STRIDE);
            for v in layer.vertices.chunks_exact(STRIDE) {
                let i = axis(v[0], paint.origin[0], width)? + width * axis(v[2], paint.origin[1], rows)?;
                if vertices[i].is_some_and(|old| old[..3] != v[..3]) { return None; }
                vertices[i] = Some(v.try_into().ok()?);
                ids.push(i);
            }
            for tri in layer.indices.chunks_exact(3) {
                let [a, b, c] = [0, 1, 2].map(|i| ids[tri[i] as usize]);
                let (i, face) = if b == a + width && c == a + 1 {
                    (a, 1)
                } else if b + 1 == a + width && c == a + width {
                    (a.checked_sub(1)?, 2)
                } else { return None };
                if i % width + 1 >= width || faces[i] & face != 0 { return None; }
                faces[i] |= face;
                x0 = x0.min(i % width);
                z0 = z0.min(i / width);
            }
        }
        let mut steps: Vec<_> = faces.iter().map(|&mask| u8::from(mask == 3)).collect();
        // Keep every triangle around a pinned vertex, including roads too
        // narrow to have removed a triangle from the source mesh.
        for &pin in &lod.pins {
            let i = pin as usize;
            if i >= steps.len() { return None; }
            let (x, z) = (i % width, i / width);
            for row in z.saturating_sub(1)..=z {
                for col in x.saturating_sub(1)..=x { steps[row * width + col] = 0; }
            }
        }
        Some(Self { width, rows, x0, z0, vertices, faces, steps })
    }

    // Combine only complete 2x2 groups. Cells beside a hole or an odd
    // end retain their last valid stride, down to individual triangles.
    fn merge(&mut self, step: usize) {
        let w = self.width;
        let half = step / 2;
        for z in (self.z0..self.rows.saturating_sub(step)).step_by(step) {
            for x in (self.x0..w.saturating_sub(step)).step_by(step) {
                let i = z * w + x;
                let j = i + w * half;
                if [i, i + half, j, j + half].iter().all(|&k| self.steps[k] as usize == half) {
                    for row in 0..step { self.steps[i + w * row..i + w * row + step].fill(step as u8); }
                }
            }
        }
    }

    fn mesh(&self) -> (Vec<f32>, Vec<u32>) {
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut remap = vec![u32::MAX; self.vertices.len()];
        let mut triangle = |a: usize, b: usize, c: usize| {
            for i in [a, b, c] {
                if remap[i] == u32::MAX {
                    remap[i] = (vertices.len() / STRIDE) as u32;
                    vertices.extend_from_slice(self.vertices[i].expect("corner of a complete grid cell"));
                }
                indices.push(remap[i]);
            }
        };
        let w = self.width;
        for z in self.z0..self.rows - 1 {
            let mut x = self.x0;
            while x < w - 1 {
                let a = z * w + x;
                let s = self.steps[a].max(1) as usize;
                x += s;
                if (z - self.z0) % s != 0 { continue; }
                let (b, c, d) = (a + s, a + s * w, a + s * (w + 1));
                if s == 1 {
                    if self.faces[a] & 1 != 0 { triangle(a, c, b); }
                    if self.faces[a] & 2 != 0 { triangle(b, c, d); }
                    continue;
                }
                // Edges meet the finer of the two squares. Tile boundaries
                // always use unit steps, so independently chosen LODs agree
                // on every point without skirts or a neighbour update.
                let edges = [(a, w, (x > s).then(|| a - 1)), (c, 1, Some(c)),
                    (b, w, Some(b)), (a, 1, a.checked_sub(w))];
                let span = |adjacent: Option<usize>| adjacent.map_or(1, |i| (self.steps[i] as usize).clamp(1, s));
                if edges.iter().all(|&(_, _, neighbour)| span(neighbour) == s) {
                    triangle(a, c, b);
                    triangle(b, c, d);
                } else {
                    let mid = a + s / 2 * (w + 1);
                    for (edge, (start, delta, neighbour)) in edges.into_iter().enumerate() {
                        let mut t = 0;
                        while t < s {
                            let p = start + t * delta;
                            t += span(neighbour.map(|i| i + t * delta));
                            let q = start + t * delta;
                            if edge < 2 { triangle(mid, p, q); } else { triangle(mid, q, p); }
                        }
                    }
                }
            }
        }
        (vertices, indices)
    }
}

#[cfg(test)]
pub(in crate::renderer) fn fixture() -> crate::model::StaticModel {
    let (width, rows) = (65u32, 68u32);
    let png = makepad_draw::Cx::encode_rgba_as_png(width, rows, &vec![255; (width * rows * 4) as usize]).unwrap();
    let json = r#"{"materials":[{"extras":{"makepadMips":true,"makepadTriplanar":1,"makepadTriplanarFlat":true,
        "makepadSplat":{"weights":0,"map":[512,-1024,4,65,68],"lod":[25,50,100],"pins":[467],"layers":[{}]}}}],
        "textures":[{"source":0}],"images":[{"bufferView":0}],"bufferViews":[{"byteLength":LENGTH}]}"#
        .replace("LENGTH", &png.len().to_string());
    let json = crate::skin::JsonParser::parse(json.as_bytes()).unwrap();
    let surface = crate::model::gltf_material_surface(&json, &png, 0).unwrap();
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for z in 0..rows {
        for x in 0..width {
            let y = ((x * x + z * z) % 7) as f32;
            vertices.extend([512.0 + 4.0 * x as f32, y, -1024.0 + 4.0 * z as f32, 0.0, 0.0, 0.0, 0.0]);
            if x + 1 == width || z + 1 == rows || ((34..46).contains(&x) && (20..26).contains(&z)) { continue; }
            let i = z * width + x;
            indices.extend([i, i + width, i + 1]);
            if (x, z) != (22, 19) { indices.extend([i + 1, i + width, i + width + 1]); }
        }
    }
    let (min, max) = (vec3f(512.0, 0.0, -1024.0), vec3f(768.0, 6.0, -756.0));
    crate::model::StaticModel {
        min, max, vertices, indices, parts: vec![(min, max)], texture_uri: None, texture_png: None,
        ground_ao: None, draw_layers: Vec::new(), material_name: Default::default(), detail_png: None,
        detail_scale: [1.0; 2], prelit: false, anim_parts: Vec::new(), driven_parts: Vec::new(),
        sky: None, liquids: Vec::new(), liquid_ranges: Vec::new(),
        pbr: crate::model::PbrMaterial { surface: Some(Arc::new(surface)), ..Default::default() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn levels_share_paint_and_keep_the_exact_rim_cuts_and_pinned_triangles() {
        let model = fixture();
        let count = model.indices.len() / 3;
        let prepared = PreparedStaticPreview::prepare(model).unwrap();
        assert_eq!(prepared.lod_distances().collect::<Vec<_>>(), [25.0, 50.0, 100.0]);
        assert_eq!(prepared.triangles_at_distance(0.0), count);
        assert!(prepared.triangles_at_distance(100.0) * 8 < count);
        let keys = prepared.level_texture_keys();
        assert!(keys.iter().all(|k| k == &keys[0]));
        let pin = prepared.positions[467];
        let boundaries = |m: &PreparedStaticPreview| {
            let mut rim = BTreeSet::new();
            let mut pinned = BTreeSet::new();
            for f in m.mesh_indices.chunks_exact(3) {
                let [a, b, c] = [0, 1, 2].map(|i| m.positions[f[i] as usize]);
                assert!(makepad_draw::Vec3f::cross(b - a, c - a).y > 0.0, "positive winding");
                let ids = [a, b, c].map(|p| [p.x.to_bits(), p.y.to_bits(), p.z.to_bits()]);
                if ids.contains(&[pin.x.to_bits(), pin.y.to_bits(), pin.z.to_bits()]) { pinned.insert(ids); }
                for (p, q) in [(0, 1), (1, 2), (2, 0)] {
                    if !rim.remove(&(ids[q], ids[p])) { assert!(rim.insert((ids[p], ids[q]))); }
                }
            }
            (rim, pinned)
        };
        let original = boundaries(&prepared);
        assert_eq!(original.1.len(), 6);
        for (_, level) in &prepared.lods {
            assert_eq!(boundaries(level), original, "even an internal T-junction would leave unmatched edges");
            let paint = |m: &PreparedStaticPreview| m.main.surface.as_ref().unwrap().splat.as_ref().unwrap().albedo_array.clone();
            assert!(Arc::ptr_eq(&paint(level), &paint(&prepared)));
        }
    }

    #[test]
    fn paint_padding_leaves_the_same_grid_at_every_stride() {
        let plain = PreparedStaticPreview::prepare(fixture()).unwrap();
        let mut model = fixture();
        let surface = Arc::make_mut(model.pbr.surface.as_mut().unwrap());
        let paint = Arc::make_mut(surface.splat.as_mut().unwrap());
        let (x, z) = (11u32, 13u32);
        let old_width = paint.width as u32;
        let (width, rows) = (old_width + 2 * x, paint.rows as u32 + 2 * z);
        paint.origin[0] -= x as f32 * paint.cell;
        paint.origin[1] -= z as f32 * paint.cell;
        paint.width = width as f32;
        paint.rows = rows as f32;
        for pin in &mut paint.lod.as_mut().unwrap().pins {
            *pin = (*pin / old_width + z) * width + *pin % old_width + x;
        }
        paint.weights_png = makepad_draw::Cx::encode_rgba_as_png(width, rows, &vec![255; (width * rows * 4) as usize]).unwrap();
        let padded = PreparedStaticPreview::prepare(model).unwrap();
        assert_eq!(padded.lod_distances().collect::<Vec<_>>(), [25.0, 50.0, 100.0]);
        assert_eq!(plain.lods.len(), padded.lods.len());
        for ((_, a), (distance, b)) in plain.lods.iter().zip(&padded.lods) {
            assert!(a.mesh_indices == b.mesh_indices, "same edges and cuts at {distance}");
            assert!(a.positions == b.positions, "same sample points at {distance}");
        }
    }

    #[test]
    fn non_grid_geometry_keeps_the_authored_mesh() {
        let mut model = fixture();
        model.vertices[0] += 0.25;
        assert!(PreparedStaticPreview::prepare(model).unwrap().lods.is_empty());
        let mut model = fixture();
        model.indices.swap(0, 1);
        assert!(PreparedStaticPreview::prepare(model).unwrap().lods.is_empty());
    }
}
