use super::*;
use crate::{Context, Mesh};

fn wall(size: [f64; 3]) -> FractureMesh {
    let mut ctx = Context::default();
    let m = Mesh::cube(size, &mut ctx).unwrap().triangulate(&mut ctx).unwrap();
    FractureMesh {
        positions: m.vertices.iter().map(|v| v.position.map(|x| x as f32)).collect(),
        normals: m.vertices.iter().map(|v| v.normal.map(|x| x as f32)).collect(),
        uvs: m.vertices.iter().map(|v| {
            let [x, y, z] = v.position;
            [(x + z) as f32, (y - z) as f32]
        }).collect(),
        indices: m.triangles.iter().flat_map(|t| t.indices).collect(),
        material_ids: (0..m.triangles.len()).map(|i| 10 + i as u16 / 2).collect(),
    }
}

fn closed(mesh: &FractureMesh) {
    // Includes an exact directed-edge audit after rounding the draw buffers.
    mesh.source_faces().unwrap();
    assert_eq!(mesh.normals.len(), mesh.positions.len());
    assert_eq!(mesh.uvs.len(), mesh.positions.len());
    for (t, &material) in mesh.material_ids.iter().enumerate() {
        let [a, b, c] = mesh.points(t);
        let n = (b - a).cross(c - a).normalize();
        for i in mesh.triangle(t) {
            let normal = wide(mesh.normals[i]);
            assert!((normal.length() - 1.0).abs() < 1e-6);
            assert!(n.dot(normal) > 0.999);
            if material != 1 {
                assert!((10..=15).contains(&material));
                let [x, y, z] = mesh.positions[i];
                let [u, v] = mesh.uvs[i];
                assert!((x + z - u).abs() < 1e-6 && (y - z - v).abs() < 1e-6);
            }
        }
    }
}

#[test]
fn seams_materials_mass_and_hidden_faces() {
    let source = wall([6., 4., 0.25]);
    for piece_count in [2, 16, 32, 64] {
        let spec = FractureSpec { seed: 283, piece_count, ..Default::default() };
        let cells = fracture_mesh(&source, spec).unwrap();
        assert_eq!(cells.pieces.len(), piece_count as usize);
        assert_eq!(assemble_intact_mesh(&cells, cells.full_mask()), source);
        assert_eq!(assemble_intact_mesh(&cells, 0), FractureMesh::default());
        let mut volume = 0.0;
        let mut moment = V::ZERO;
        for (i, piece) in cells.pieces.iter().enumerate() {
            closed(&piece.mesh);
            assert!(piece.mesh.material_ids.contains(&1));
            assert!(piece.mesh.material_ids.iter().any(|&m| m >= 10));
            assert_eq!(piece.aabb, bounds(piece.mesh.positions.iter().copied()));
            assert_eq!(piece.anchored, piece.aabb[0][1] == -2.0);
            assert_eq!(piece.anchored, cells.anchored_mask & (1 << i) != 0);
            assert!(piece.volume > 0.0 && piece.neighbors != 0);
            for (_, neighbor) in cells.surviving(piece.neighbors) {
                assert_ne!(neighbor.neighbors & (1 << i), 0);
            }
            volume += piece.volume;
            moment += wide(piece.center_of_mass) * piece.volume;
        }
        assert!((volume - 6.0).abs() < 1e-6 && moment.length() < 1e-6);
        let mask = cells.full_mask() ^ 1;
        let merged = assemble_intact_mesh(&cells, mask);
        closed(&merged);
        if piece_count > 2 {
            assert!(merged.indices.len() < cells.surviving(mask).map(|(_, p)| p.mesh.indices.len()).sum());
        }
    }
}

#[test]
fn deterministic_bias_and_explicit_supports() {
    let source = wall([4., 4., 1.]);
    let spec = FractureSpec {
        seed: u64::MAX,
        piece_count: 32,
        anchor: AnchorRule::Edges,
        impact_bias: Some(([1.7, 0.2, 0.5], 0.85)),
        ..Default::default()
    };
    let a = fracture_mesh(&source, spec).unwrap();
    let b = fracture_mesh(&source, spec).unwrap();
    assert_eq!(a, b);
    // Compare the same diagnostic across architectures without a golden file.
    use std::hash::Hasher;
    let mut fingerprint = makepad_csg_math::fast_hash::FastHasher::default();
    fingerprint.write_u64(a.anchored_mask);
    assert_ne!(a.anchored_mask, 0);
    assert_ne!(a.anchored_mask, a.full_mask());
    for (left, right) in a.pieces.iter().zip(&b.pieces) {
        let bits = |m: &FractureMesh| m.positions.iter().chain(&m.normals).flatten()
            .chain(m.uvs.iter().flatten()).map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&left.mesh), bits(&right.mesh));
        for value in bits(&left.mesh).into_iter().chain(left.mesh.indices.iter().copied()) {
            fingerprint.write_u32(value);
        }
        for &material in &left.mesh.material_ids { fingerprint.write_u32(material.into()); }
        for x in left.aabb.into_iter().flatten().chain(left.center_of_mass) {
            fingerprint.write_u32(x.to_bits());
        }
        fingerprint.write_u64(left.neighbors);
        fingerprint.write_u64(left.volume.to_bits());
        assert_eq!(left.volume.to_bits(), right.volume.to_bits());
        assert_eq!(left.center_of_mass.map(f32::to_bits), right.center_of_mass.map(f32::to_bits));
    }
    eprintln!("fracture fingerprint {:016x}", fingerprint.finish());
    let anchor = AnchorRule::Plane { normal: [0., 1., 0.], offset: -2. };
    let bottom = fracture_mesh(&source, FractureSpec { anchor, ..spec }).unwrap();
    assert_eq!(bottom.anchored_mask, fracture_mesh(&source, FractureSpec {
        anchor: AnchorRule::Bottom, ..spec
    }).unwrap().anchored_mask);
    let anchor = AnchorRule::Box { min: [-0.001; 3], max: [0.001; 3] };
    let supported = fracture_mesh(&source, FractureSpec { anchor, ..spec }).unwrap();
    assert_eq!(supported.anchored_mask.count_ones(), 1);
}

#[test]
fn invalid_inputs_return_errors() {
    let mut source = wall([1.; 3]);
    for piece_count in [0, 1, 65] {
        assert_eq!(fracture_mesh(&source, FractureSpec { piece_count, ..Default::default() }),
            Err(FractureError::InvalidSpec));
    }
    source.indices.truncate(source.indices.len() - 3);
    source.material_ids.pop();
    assert_eq!(fracture_mesh(&source, FractureSpec::default()), Err(FractureError::OpenOrInconsistentSurface));
    source.positions[0][0] = f32::NAN;
    assert_eq!(fracture_mesh(&source, FractureSpec::default()), Err(FractureError::InvalidMesh));
}

#[test]
fn cavities_and_multiple_disjoint_contours() {
    // An inner shell has reverse winding. A cut through it must leave the
    // opening free, including the case of two holes in a single cap.
    let mut shell = wall([6., 6., 6.]);
    for x in [-1.25, 1.25] {
        let mut cavity = wall([2., 4., 4.]);
        let base = shell.positions.len() as u32;
        for v in &mut cavity.positions { v[0] += x; }
        shell.positions.extend(cavity.positions);
        shell.indices.extend(cavity.indices.into_iter().rev().map(|i| base + i));
    }
    shell.normals.clear();
    shell.uvs.clear();
    shell.material_ids.clear();
    for piece_count in [2, 12] {
        let cells = fracture_mesh(&shell, FractureSpec { piece_count, ..Default::default() }).unwrap();
        let mut volume = 0.0;
        for piece in &cells.pieces {
            piece.mesh.source_faces().unwrap();
            volume += piece.volume;
            for (t, &mat) in piece.mesh.material_ids.iter().enumerate() {
                if mat == 1 {
                    let [a, b, c] = piece.mesh.points(t);
                    let q = ((a + b + c) / 3.0).abs();
                    assert!(q.y >= 2. || q.z >= 2. || (q.x - 1.25).abs() >= 1.);
                }
            }
        }
        assert!((volume - 152.).abs() < 1e-5);
    }
}

fn column() -> FractureMesh {
    use makepad_csg_math::portable::PortableFloat;
    let mut mesh = FractureMesh::default();
    for i in 0..16 {
        let (x, z) = ((i as f32 + 0.5) * std::f32::consts::TAU / 16.0).psin_cos();
        mesh.positions.extend([[x, -2., z], [x, 2., z]]);
        let a = 2 * i;
        let b = (a + 2) % 32;
        mesh.indices.extend([a, b, b + 1, a, b + 1, a + 1]);
        if i > 0 && b != 0 {
            mesh.indices.extend([0, b, a, 1, a + 1, b + 1]);
        }
    }
    mesh
}

#[test]
fn architectural_solids() {
    use std::time::Instant;
    for (name, source) in [
        ("wall", wall([8., 3., 0.2])),
        ("window", wall([2., 1., 0.008])),
        ("column", column()),
    ] {
        let expected = source.mass_properties(V::ZERO).unwrap().0;
        for piece_count in [16, 32] {
            let spec = FractureSpec { seed: 11, piece_count, ..Default::default() };
            let start = Instant::now();
            let cells = fracture_mesh(&source, spec).unwrap();
            let bake = start.elapsed();
            let start = Instant::now();
            let survivor = assemble_intact_mesh(&cells, cells.full_mask() ^ 1);
            let merge = start.elapsed();
            eprintln!("{name} {piece_count} bake {bake:?}, assemble {merge:?}");
            let actual = survivor.mass_properties(V::ZERO).unwrap().0 + cells.pieces[0].volume;
            assert!((actual - expected).abs() < expected * 1e-6);
            survivor.source_faces().unwrap();
            for piece in &cells.pieces {
                piece.mesh.source_faces().unwrap();
            }
        }
    }
}

#[test]
fn concave_arch_preserves_the_opening_and_smooth_fields() {
    // Extrude the outline of two posts with a lintel. The return corners
    // split some plane intersections into multiple intervals.
    let mut arch = FractureMesh::default();
    for [x, y] in [[-3., 0.], [-2., 0.], [-2., 3.], [2., 3.],
                   [2., 0.], [3., 0.], [3., 4.], [-3., 4.]] {
        arch.positions.extend([[x, y, -0.5], [x, y, 0.5]]);
        arch.normals.extend([[x, y, -1.], [x, y, 1.]]);
    }
    for i in 0..8 {
        let a = 2 * i;
        let b = (a + 2) % 16;
        arch.indices.extend([a, b, b + 1, a, b + 1, a + 1]);
    }
    for [a, b, c] in [[0, 1, 2], [0, 2, 7], [7, 2, 3], [7, 3, 6], [3, 4, 5], [3, 5, 6]] {
        arch.indices.extend([2*a, 2*c, 2*b, 2*a + 1, 2*b + 1, 2*c + 1]);
    }
    for seed in 0..5 {
        let spec = FractureSpec { seed, piece_count: 21, ..Default::default() };
        let cells = fracture_mesh(&arch, spec).unwrap();
        let mut volume = 0.;
        for piece in &cells.pieces {
            volume += piece.volume;
            piece.mesh.source_faces().unwrap();
            for (t, &material) in piece.mesh.material_ids.iter().enumerate() {
                let [a, b, c] = piece.mesh.points(t);
                let center = (a + b + c) / 3.0;
                assert!(center.y >= 3.0 || center.x.abs() >= 2.);
                if material == 0 {
                    for i in piece.mesh.triangle(t) {
                        let [x, y, z] = piece.mesh.positions[i];
                        let wanted = wide([x, y, z * 2.]).normalize();
                        assert!(wide(piece.mesh.normals[i]).distance(wanted) < 1e-6);
                    }
                }
            }
        }
        assert!((volume - 12.).abs() < 1e-5);
        assemble_intact_mesh(&cells, cells.full_mask() ^ 1).source_faces().unwrap();
    }
}
