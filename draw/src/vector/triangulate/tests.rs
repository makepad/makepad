use super::subdivide::{
    midpoint_face_record, midpoint_road_record, subdivision_pass_estimate,
};
use super::typed_pack::{
    face_vertex_bytes, pack_position, road_vertex_bytes,
};
use super::*;
use crate::makepad_platform::I16x2;
use makepad_svg::tessellate::VVertex;

#[test]
fn typed_map_anchor_precision_covers_clip_and_z18_overzoom() {
    for value in [-3.0, -2.987, 0.0, 128.123, 256.25, 259.0] {
        let packed = pack_position(value, value);
        let (x, y) = unpack_typed_position(packed);
        assert!((x - value).abs() <= 1.0 / 128.0 + f32::EPSILON);
        assert!((y - value).abs() <= 1.0 / 128.0 + f32::EPSILON);
        assert!((x - value).abs() * 16.0 <= 0.125 + f32::EPSILON);
    }
    assert_eq!(pack_position(-3.0, 259.0), I16x2::from_i16(-192, 16_576));
}

#[test]
fn road_pack_round_trips_logical_record() {
    let mut record = [0.0f32; VECTOR_FLOATS_PER_VERTEX];
    record[0] = 12.251;
    record[1] = -2.997;
    record[2] = 0.375;
    record[3] = 0.625;
    record[4..8].copy_from_slice(&[0.2, 0.4, 0.6, 0.8]);
    record[9] = 123.5;
    record[10] = 111.0;
    record[12] = -2.125;
    record[13] = 3.75;
    record[14] = 2.0;
    record[15] = 100.25;
    record[16] = 0.3456;
    record[18] = 137.0 * VECTOR_ZBIAS_STEP;

    let packed = pack_road_vertices(&record);
    assert_eq!(packed.len(), ROAD_TYPED_VERTEX_BYTES);
    let packed = decode_road_vertex(&packed);
    let pos = unpack_typed_position(packed.pos);
    assert!((pos.0 - record[0]).abs() <= 1.0 / 128.0 + f32::EPSILON);
    assert!((pos.1 - record[1]).abs() <= 1.0 / 128.0 + f32::EPSILON);
    assert_eq!(packed.deck, record[15]);
    let (ox, oy) = packed.off.to_f32();
    assert!((ox - record[12]).abs() < 0.002);
    assert!((oy - record[13]).abs() < 0.002);
    let rgba = packed.color.to_f32();
    for (actual, expected) in [rgba.0, rgba.1, rgba.2, rgba.3]
        .into_iter()
        .zip(record[4..8].iter().copied())
    {
        assert!((actual - expected).abs() <= 0.5 / 255.0 + f32::EPSILON);
    }
    let (meta, stroke_dist) = packed.params.to_f32();
    assert_eq!(
        meta,
        2.0 + ROAD_PARAM_DASH_SCALE * 2.0 + ROAD_PARAM_EXPANDED_FLAG
    );
    assert_eq!(stroke_dist, record[9]);
    let (param5, zbias_ticks) = packed.depth.to_f32();
    assert!((param5 - record[16]).abs() < 0.0002);
    assert_eq!(zbias_ticks, 137.0);
    let (u, v) = packed.uv.to_f32();
    assert!((u - record[2]).abs() < 0.001);
    assert!((v - record[3]).abs() < 0.001);
}

#[test]
fn road_zbias_tick_range_matches_exact_f16_integer_range() {
    let (_, max_ticks) = unpack_pair_f16(pack_pair_f16(0.0, ROAD_ZBIAS_MAX_EXACT_TICKS));
    let (_, first_inexact) =
        unpack_pair_f16(pack_pair_f16(0.0, ROAD_ZBIAS_MAX_EXACT_TICKS + 1.0));
    assert_eq!(max_ticks, ROAD_ZBIAS_MAX_EXACT_TICKS);
    assert_ne!(first_inexact, ROAD_ZBIAS_MAX_EXACT_TICKS + 1.0);
}

#[test]
fn road_pack_converts_fringe_u_to_coverage() {
    let mut record = [0.0f32; VECTOR_FLOATS_PER_VERTEX];
    record[2] = -1.0;
    record[4..8].copy_from_slice(&[1.0, 0.5, 0.25, 1.0]);
    record[8] = VECTOR_ANALYTIC_FRINGE_STROKE_MULT;
    record[10] = 0.0;
    record[14] = 3.0;
    let packed = pack_road_record(&record);
    let (meta, coverage) = packed.params.to_f32();
    assert_eq!(meta, 8.0 * 3.0 + ROAD_PARAM_KIND_SCALE * ROAD_KIND_FRINGE);
    assert_eq!(coverage, 0.0);
    let (u, v) = packed.uv.to_f32();
    assert_eq!((u, v), (-1.0, 0.0));
    let (ox, oy) = packed.off.to_f32();
    assert_eq!((ox, oy), (0.0, 0.0));
}

#[test]
fn road_pack_union_face_is_class_zero_fill() {
    let mut record = [0.0f32; VECTOR_FLOATS_PER_VERTEX];
    record[0] = 4.0;
    record[1] = 8.0;
    record[2] = 0.5;
    record[4..8].copy_from_slice(&[0.9, 0.8, 0.1, 1.0]);
    record[8] = 1e6;
    record[10] = 0.0;
    record[12] = 9.0;
    record[13] = -3.0;
    record[14] = 0.0;
    let packed = pack_road_record(&record);
    let (ox, oy) = packed.off.to_f32();
    assert_eq!((ox, oy), (0.0, 0.0));
    let (meta, coverage) = packed.params.to_f32();
    assert_eq!(meta, ROAD_PARAM_KIND_SCALE * ROAD_KIND_FILL);
    assert!((coverage - 0.5).abs() < 0.001);
    assert!((packed.color.to_f32().0 - 0.9).abs() <= 0.5 / 255.0 + f32::EPSILON);
}

fn union_face_record(material: f32, emissive: f32) -> [f32; VECTOR_FLOATS_PER_VERTEX] {
    let mut record = [0.0f32; VECTOR_FLOATS_PER_VERTEX];
    record[0] = 131.015625;
    record[1] = -2.5;
    record[2] = 0.5;
    record[3] = 1.0;
    record[4..8].copy_from_slice(&[0.9, 0.8, 0.1, 1.0]);
    record[8] = 1e6;
    record[12] = emissive;
    record[14] = material;
    record[16] = 0.14196777;
    record[18] = ROAD_ZBIAS_MAX_EXACT_TICKS * VECTOR_ZBIAS_STEP;
    record
}

#[test]
fn face_pack_is_the_road_pack_minus_its_implicit_fields() {
    assert_eq!(FACE_TYPED_VERTEX_BYTES, 16);
    for (material, emissive) in [(0.0, 0.0), (7.0, 0.75)] {
        let record = union_face_record(material, emissive);
        let road = pack_road_record(&record);
        let face = pack_face_record(&record).expect("union face projects");
        assert_eq!(face.pos, road.pos);
        assert_eq!(face.color, road.color);
        assert_eq!(face.params, road.params);
        assert_eq!(face.depth, road.depth);
        assert_eq!(road_record_from_face(face), road);
        let bytes = pack_face_vertices(&record);
        assert_eq!(bytes.len(), FACE_TYPED_VERTEX_BYTES);
        assert_eq!(decode_face_vertex(&bytes), face);
        assert_eq!(face.depth.to_f32().1, ROAD_ZBIAS_MAX_EXACT_TICKS);
        let (meta, aux) = face.params.to_f32();
        assert_eq!(meta, 8.0 * material + ROAD_PARAM_KIND_SCALE * ROAD_KIND_FILL);
        assert_eq!(aux, if material > 6.5 { emissive } else { 0.5 });
    }
}

#[test]
fn face_pack_keeps_every_record_the_face_shader_cannot_substitute() {
    let mut lifted = union_face_record(0.0, 0.0);
    lifted[15] = 2.5;
    let mut fascia = union_face_record(0.0, 0.0);
    fascia[3] = 0.25;
    fascia[15] = 1.4;
    let mut fringe = union_face_record(0.0, 0.0);
    fringe[2] = -0.5;
    fringe[8] = VECTOR_ANALYTIC_FRINGE_STROKE_MULT;
    let mut stroke = union_face_record(0.0, 0.0);
    stroke[8] = 1.0;
    stroke[10] = 100.0;
    stroke[12] = 1.5;
    let mut morph_face = union_face_record(0.0, 0.0);
    morph_face[10] = 100.0;
    morph_face[14] = 4.0;
    for record in [lifted, fascia, fringe, stroke, morph_face] {
        assert!(!is_compact_face_record(&record));
        assert!(face_record_from_road(pack_road_record(&record)).is_none());
    }
    assert!(!is_compact_face_record(&[0.0; 3]));
    assert!(is_compact_face_record(&union_face_record(0.0, 0.0)));
}

#[test]
fn face_midpoint_is_the_projected_road_midpoint() {
    let mut far = union_face_record(0.0, 0.0);
    far[0] = 200.0;
    far[1] = 40.0;
    far[4..8].copy_from_slice(&[0.1, 0.2, 0.3, 1.0]);
    far[16] = 0.3022461;
    far[18] = 12.0 * VECTOR_ZBIAS_STEP;
    let near = union_face_record(0.0, 0.0);
    let road_mid = midpoint_road_record(
        &pack_road_vertices(&near),
        &pack_road_vertices(&far),
    );
    let face_mid = midpoint_face_record(
        &pack_face_vertices(&near),
        &pack_face_vertices(&far),
    );
    assert_eq!(
        road_record_from_face(decode_face_vertex(&face_mid)),
        decode_road_vertex(&road_mid)
    );

    let mut indices = vec![0, 1, 2];
    let mut road = pack_road_vertices(&near);
    road.extend(pack_road_vertices(&far));
    road.extend(pack_road_vertices(&{
        let mut third = union_face_record(0.0, 0.0);
        third[0] = 200.0;
        third
    }));
    let mut face_indices = indices.clone();
    let mut face: Vec<u8> = road
        .chunks_exact(ROAD_TYPED_VERTEX_BYTES)
        .flat_map(|record| {
            face_vertex_bytes(face_record_from_road(decode_road_vertex(record)).unwrap())
        })
        .collect();
    subdivide_road_mesh(&mut indices, &mut road, 24.0);
    subdivide_face_typed_mesh(&mut face_indices, &mut face, 24.0);
    assert_eq!(face_indices, indices);
    let projected: Vec<u8> = face
        .chunks_exact(FACE_TYPED_VERTEX_BYTES)
        .flat_map(|record| road_vertex_bytes(road_record_from_face(decode_face_vertex(record))))
        .collect();
    assert_eq!(projected, road);
}

#[test]
fn road_pack_expanded_fill_keeps_offset_and_fill_kind() {
    let mut record = [0.0f32; VECTOR_FLOATS_PER_VERTEX];
    record[8] = 1e6;
    record[10] = 100.0;
    record[12] = 1.5;
    record[13] = -0.75;
    record[14] = 4.0;
    let packed = pack_road_record(&record);
    let (ox, oy) = packed.off.to_f32();
    assert!((ox - 1.5).abs() < 0.002);
    assert!((oy + 0.75).abs() < 0.002);
    let (meta, _) = packed.params.to_f32();
    assert_eq!(
        meta,
        4.0 + ROAD_PARAM_KIND_SCALE * ROAD_KIND_FILL + ROAD_PARAM_EXPANDED_FLAG
    );
}

#[test]
fn typed_road_subdivision_decodes_interpolates_and_reencodes() {
    let mut logical = Vec::new();
    for (x, y, color) in [(0.0, 0.0, 0.0), (16.0, 0.0, 1.0), (0.0, 16.0, 0.5)] {
        let mut record = [0.0; VECTOR_FLOATS_PER_VERTEX];
        record[0] = x;
        record[1] = y;
        record[2] = 0.5;
        record[4..8].copy_from_slice(&[color, color, color, 1.0]);
        record[8] = 1e6;
        logical.extend_from_slice(&record);
    }
    let mut vertices = pack_road_vertices(&logical);
    let mut indices = vec![0, 1, 2];
    subdivide_road_mesh(&mut indices, &mut vertices, 8.0);
    assert!(vertices.len() > 3 * ROAD_TYPED_VERTEX_BYTES);
    assert!(indices.len() > 3);
    for vertex in vertices.chunks_exact(ROAD_TYPED_VERTEX_BYTES) {
        let pos = unpack_typed_position(decode_road_vertex(vertex).pos);
        assert_eq!(
            pos.0 * MAP_VERTEX_POSITION_SCALE,
            (pos.0 * MAP_VERTEX_POSITION_SCALE).round()
        );
        assert_eq!(
            pos.1 * MAP_VERTEX_POSITION_SCALE,
            (pos.1 * MAP_VERTEX_POSITION_SCALE).round()
        );
    }
}

#[test]
fn typed_fill_subdivision_decodes_interpolates_and_reencodes() {
    let mut logical = Vec::new();
    for (x, y, color) in [(0.0, 0.0, 0.0), (16.0, 0.0, 1.0), (0.0, 16.0, 0.5)] {
        let mut record = [0.0; VECTOR_FLOATS_PER_VERTEX];
        record[0] = x;
        record[1] = y;
        record[2] = color;
        record[4..8].copy_from_slice(&[color, color, color, 1.0]);
        record[8] = 1e6;
        logical.extend_from_slice(&record);
    }
    let mut vertices = pack_fill_vertices(&logical);
    let mut indices = vec![0, 1, 2];
    subdivide_fill_packed_mesh(&mut indices, &mut vertices, 8.0);
    assert!(vertices.len() > 3 * FILL_TYPED_VERTEX_BYTES);
    assert!(indices.len() > 3);

    let midpoint = vertices
        .chunks_exact(FILL_TYPED_VERTEX_BYTES)
        .map(decode_fill_vertex)
        .find(|vertex| unpack_typed_position(vertex.pos) == (8.0, 0.0))
        .expect("long edge midpoint");
    assert!((midpoint.color.to_f32().0 - 0.5).abs() <= 0.5 / 255.0 + f32::EPSILON);
    assert!((midpoint.params.to_f32().1 - 0.5).abs() < 0.001);
}

fn packed_test_mesh(points: &[(f32, f32)]) -> Vec<f32> {
    points
        .iter()
        .flat_map(|&(x, y)| {
            let mut record = [0.0; VECTOR_PACKED_FLOATS_PER_VERTEX];
            record[0] = x;
            record[1] = y;
            record
        })
        .collect()
}

#[test]
fn tiny_budget_refuses_huge_packed_refinement_without_mutation() {
    let mut indices = vec![0, 1, 2];
    let mut vertices = packed_test_mesh(&[(0.0, 0.0), (1.0e30, 0.0), (0.0, 1.0e30)]);
    let original_indices = indices.clone();
    let original_vertices = vertices.clone();
    let mut budget = SubdivisionBudget::new(1, 1);
    subdivide_packed_mesh_budgeted(
        &mut indices,
        &mut vertices,
        f32::MIN_POSITIVE,
        &mut budget,
    );
    assert_eq!(indices, original_indices);
    assert_eq!(vertices, original_vertices);
    assert!(indices
        .iter()
        .all(|&index| (index as usize) < vertices.len() / VECTOR_PACKED_FLOATS_PER_VERTEX));
}

#[test]
fn budgeted_normal_meshes_equal_unlimited_packed_and_typed_output() {
    let source_indices = vec![0, 1, 2];
    let source_packed = packed_test_mesh(&[(0.0, 0.0), (16.0, 0.0), (0.0, 16.0)]);
    let (mut expected_indices, mut expected_packed) =
        (source_indices.clone(), source_packed.clone());
    subdivide_packed_mesh(&mut expected_indices, &mut expected_packed, 8.0);
    let (mut actual_indices, mut actual_packed) = (source_indices.clone(), source_packed);
    let mut budget = SubdivisionBudget::new(16 * 1024 * 1024, 16 * 1024 * 1024);
    subdivide_packed_mesh_budgeted(
        &mut actual_indices,
        &mut actual_packed,
        8.0,
        &mut budget,
    );
    assert_eq!((actual_indices, actual_packed), (expected_indices, expected_packed));

    let mut logical = Vec::new();
    for (x, y) in [(0.0, 0.0), (16.0, 0.0), (0.0, 16.0)] {
        let mut record = [0.0; VECTOR_FLOATS_PER_VERTEX];
        record[0] = x;
        record[1] = y;
        record[8] = 1e6;
        logical.extend_from_slice(&record);
    }
    let source_typed = pack_fill_vertices(&logical);
    let (mut expected_indices, mut expected_typed) =
        (source_indices.clone(), source_typed.clone());
    subdivide_fill_packed_mesh(&mut expected_indices, &mut expected_typed, 8.0);
    let (mut actual_indices, mut actual_typed) = (source_indices, source_typed);
    let mut budget = SubdivisionBudget::new(16 * 1024 * 1024, 16 * 1024 * 1024);
    subdivide_fill_packed_mesh_budgeted(
        &mut actual_indices,
        &mut actual_typed,
        8.0,
        &mut budget,
    );
    assert_eq!((actual_indices, actual_typed), (expected_indices, expected_typed));
}

#[test]
fn a_budget_boundary_keeps_shared_edges_on_one_whole_pass() {
    let mut indices = vec![0, 1, 2, 0, 2, 3];
    let mut vertices =
        packed_test_mesh(&[(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)]);
    let estimate = subdivision_pass_estimate(
        indices.len(),
        vertices.len() / VECTOR_PACKED_FLOATS_PER_VERTEX,
        VECTOR_PACKED_FLOATS_PER_VERTEX * std::mem::size_of::<f32>(),
    )
    .unwrap();
    let mut budget = SubdivisionBudget::new(estimate.bytes, estimate.work);
    subdivide_packed_mesh_budgeted(&mut indices, &mut vertices, 0.1, &mut budget);

    assert_eq!(indices.len(), 24);
    assert_eq!(vertices.len() / VECTOR_PACKED_FLOATS_PER_VERTEX, 9);
    assert_eq!(
        vertices
            .chunks_exact(VECTOR_PACKED_FLOATS_PER_VERTEX)
            .filter(|record| record[0] == 1.0 && record[1] == 1.0)
            .count(),
        1
    );
    assert!(indices
        .iter()
        .all(|&index| (index as usize) < vertices.len() / VECTOR_PACKED_FLOATS_PER_VERTEX));
    assert_eq!(budget.remaining_bytes(), 0);
    assert_eq!(budget.remaining_work(), 0);
}

#[test]
fn invalid_thresholds_and_malformed_indices_are_noops() {
    let source_vertices = packed_test_mesh(&[(0.0, 0.0), (2.0, 0.0), (0.0, 2.0)]);
    for threshold in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -1.0] {
        let mut indices = vec![0, 1, 2];
        let mut vertices = source_vertices.clone();
        subdivide_packed_mesh(&mut indices, &mut vertices, threshold);
        assert_eq!(indices, [0, 1, 2]);
        assert_eq!(vertices, source_vertices);
    }

    let mut indices = vec![0, 1, 9];
    let mut vertices = source_vertices.clone();
    subdivide_packed_mesh(&mut indices, &mut vertices, 0.5);
    assert_eq!(indices, [0, 1, 9]);
    assert_eq!(vertices, source_vertices);

    let mut logical = vec![0.0; VECTOR_FLOATS_PER_VERTEX * 3];
    for record in logical.chunks_exact_mut(VECTOR_FLOATS_PER_VERTEX) {
        record[8] = 1e6;
    }
    let source_typed = pack_fill_vertices(&logical);
    let mut typed_indices = vec![0, 1, u32::MAX];
    let mut typed_vertices = source_typed.clone();
    subdivide_fill_packed_mesh(&mut typed_indices, &mut typed_vertices, 0.5);
    assert_eq!(typed_indices, [0, 1, u32::MAX]);
    assert_eq!(typed_vertices, source_typed);
}

#[test]
fn typed_roof_byte_stream_keeps_exact_height() {
    let mut record = [0.0; VECTOR_FLOATS_PER_VERTEX];
    record[0] = 91.125;
    record[1] = 37.875;
    record[2] = 0.5;
    record[3] = 1.0;
    record[4..8].copy_from_slice(&[0.25, 0.5, 0.75, 1.0]);
    record[8] = 1e6;
    record[14] = crate::scene_sun::MAT_ROOF;
    record[15] = 123.456;
    record[16] = 0.8;
    record[18] = 77.0 * VECTOR_ZBIAS_STEP;

    let bytes = pack_roof_vertices(&record);
    assert_eq!(bytes.len(), ROOF_TYPED_VERTEX_BYTES);
    let roof = decode_roof_vertex(&bytes);
    assert_eq!(unpack_typed_position(roof.pos), (record[0], record[1]));
    assert_eq!(roof.height, record[15]);
    assert_eq!(roof.params.to_f32(), (crate::scene_sun::MAT_ROOF, 77.0));
}

#[test]
fn a_mesh_past_the_device_stops_at_the_last_shape_that_fit() {
    let verts: Vec<VVertex> = (0..4)
        .map(|k| VVertex { x: k as f32, y: 1.0, ..Default::default() })
        .collect();
    let indices = [0u32, 1, 2, 0, 2, 3];
    let params = VectorRenderParams {
        color: [1.0; 4],
        stroke_mult: 1e6,
        shape_id: 0.0,
        params: [0.0; 6],
        zbias: 0.0,
    };
    let per_quad = (4 * VECTOR_FLOATS_PER_VERTEX * 4
        + 2 * 4 * VECTOR_PACKED_FLOATS_PER_VERTEX * 4
        + 3 * 6 * 4) as u64;
    let was = crate::makepad_platform::gpu_working_set_bytes();
    crate::makepad_platform::set_gpu_working_set_bytes(per_quad * 10);
    let (mut acc_v, mut acc_i) = (Vec::new(), Vec::new());
    let mut fitted = 0;
    let mut refused = None;
    for _ in 0..1000 {
        match append_tessellated_geometry(&verts, &indices, &mut acc_v, &mut acc_i, params) {
            Ok(()) => fitted += 1,
            Err(full) => {
                refused = Some(full);
                break;
            }
        }
    }
    crate::makepad_platform::set_gpu_working_set_bytes(was);
    assert_eq!(fitted, 10);
    assert_eq!(refused, Some(GeometryFull { vertices: 44, indices: 66 }));
    assert_eq!((acc_v.len(), acc_i.len()), (40 * VECTOR_FLOATS_PER_VERTEX, 60));
    let mut huge: Vec<f32> = Vec::new();
    assert!(!try_grow(&mut huge, usize::MAX / 2));
}
