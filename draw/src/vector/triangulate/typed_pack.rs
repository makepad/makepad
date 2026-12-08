use super::{
    EXPAND_STROKE_SHAPE_OFFSET, VECTOR_FLOATS_PER_VERTEX, VECTOR_ZBIAS_STEP,
};
use crate::geometry::geometry_gen::{
    FaceVertexTyped, FillVertexTyped, RoadVertexTyped, RoofVertexTyped,
};
use crate::makepad_platform::{F16x2, I16x2, U16x2, UNorm8x4};

pub const FILL_TYPED_VERTEX_BYTES: usize = std::mem::size_of::<FillVertexTyped>();
pub const ROOF_TYPED_VERTEX_BYTES: usize = std::mem::size_of::<RoofVertexTyped>();
const FILL_PARAM5_STEP: f32 = 0.00001;
pub const ROAD_TYPED_VERTEX_BYTES: usize = std::mem::size_of::<RoadVertexTyped>();
pub const FACE_TYPED_VERTEX_BYTES: usize = std::mem::size_of::<FaceVertexTyped>();

/// Signed fixed-point units per tile unit for typed map anchors. The road
/// clip domain `[-3, 259]` occupies `[-192, 16576]`; nearest rounding is at
/// most 1/128 tile unit, or 0.125 px for a z14 tile viewed at z18 (16x).
/// The shader uses this same value through a `script_mod!` Rust splice.
pub const MAP_VERTEX_POSITION_SCALE: f32 = 64.0;

// Road params.x is an exactly representable f16 integer. Its low six bits
// retain the requested class + 8*material encoding; the upper bits carry the
// three dash masks and the fill/stroke/fringe dispatch needed by DrawMapRoad.
pub const ROAD_PARAM_DASH_SCALE: f32 = 64.0;
pub const ROAD_PARAM_KIND_SCALE: f32 = 256.0;
pub const ROAD_KIND_STROKE: f32 = 0.0;
pub const ROAD_KIND_FILL: f32 = 1.0;
pub const ROAD_KIND_FRINGE: f32 = 2.0;
/// params.x bit: the record is a GPU-expandable stroke/face (shape >= 100),
/// so the shader applies the baked offset with its width-class correction.
pub const ROAD_PARAM_EXPANDED_FLAG: f32 = 1024.0;

/// Largest consecutive non-negative integer exactly representable by f16.
/// Road z-bias is stored in these integer `VECTOR_ZBIAS_STEP` ticks.
pub const ROAD_ZBIAS_MAX_EXACT_TICKS: f32 = 2048.0;

/// The road-shader inputs a `FaceVertexTyped` record carries implicitly.
/// The face shader substitutes exactly these values, so a road record
/// holding them bit-for-bit draws identically from the 16-byte layout.
pub const FACE_IMPLICIT_OFF: F16x2 = F16x2 { x: 0, y: 0 };
pub const FACE_IMPLICIT_DECK: f32 = 0.0;
pub const FACE_IMPLICIT_UV: (f32, f32) = (0.5, 1.0);

/// Roof-edge AO parapet strips sit one depth micro-rank above the building
/// surface instead of on the height formula; their typed record says so by
/// adding this to the material lane (the roof shader subtracts it back).
pub const ROOF_PARAPET_MATERIAL_FLAG: f32 = 16.0;
/// `BUILDING_SURFACE_DEPTH + DEPTH_MICRO_PER_RANK` in the map's tile builder.
pub const ROOF_PARAPET_SURFACE_DEPTH: f32 = 0.5 + 2e-4;

/// The compact fill shader has one code lane for the exact shape/material
/// pairs emitted by the map's ground-fill pass. Pattern codes imply their
/// material because the inherited pixel path ignores material for shapes
/// 30..32. Everything else must stay on `VectorVertexPacked`.
#[inline]
pub fn map_fill_variant_code(record: &[f32]) -> Option<f32> {
    if record.len() < VECTOR_FLOATS_PER_VERTEX
        || record[8] <= 1e5
        || record[8] >= 1.5e6
        || record[11] != 0.0
        || record[12] != 0.0
        || record[13] != 0.0
        || record[15] != 0.0
    {
        return None;
    }
    let (shape, material) = (record[10], record[14]);
    if shape == 0.0 && (material == 0.0 || material == 3.0 || material == 5.0) {
        Some(material)
    } else if (shape == 30.0 || shape == 31.0 || shape == 32.0)
        && (material == 0.0 || material == 3.0 || material == 5.0)
    {
        Some(shape)
    } else {
        None
    }
}

#[inline]
pub(crate) fn pack_position(x: f32, y: f32) -> I16x2 {
    let x = x * MAP_VERTEX_POSITION_SCALE;
    let y = y * MAP_VERTEX_POSITION_SCALE;
    debug_assert!((i16::MIN as f32..=i16::MAX as f32).contains(&x));
    debug_assert!((i16::MIN as f32..=i16::MAX as f32).contains(&y));
    I16x2::from_f32(x, y)
}

#[inline]
pub fn unpack_typed_position(pos: I16x2) -> (f32, f32) {
    (
        pos.x as f32 / MAP_VERTEX_POSITION_SCALE,
        pos.y as f32 / MAP_VERTEX_POSITION_SCALE,
    )
}

#[inline]
fn pack_fill_depths(zbias: f32, param5: f32) -> U16x2 {
    let z = (zbias.max(0.0) / VECTOR_ZBIAS_STEP)
        .round()
        .min(u16::MAX as f32) as u16;
    let p = (param5.max(0.0) / FILL_PARAM5_STEP)
        .round()
        .min(u16::MAX as f32) as u16;
    U16x2::from_u16(z, p)
}

/// Decode the fixed-point depth pair carried in `FillVertexTyped::zbias`.
#[inline]
pub fn unpack_fill_depths(value: U16x2) -> (f32, f32) {
    (
        value.x as f32 * VECTOR_ZBIAS_STEP,
        value.y as f32 * FILL_PARAM5_STEP,
    )
}

/// One logical 19-float ground-fill record -> one 16-byte typed vertex.
#[inline]
pub fn pack_fill_record(record: &[f32]) -> Option<FillVertexTyped> {
    let code = map_fill_variant_code(record)?;
    Some(FillVertexTyped {
        pos: pack_position(record[0], record[1]),
        color: UNorm8x4::from_f32(record[4], record[5], record[6], record[7]),
        params: F16x2::from_f32(code, record[2]),
        zbias: pack_fill_depths(record[18], record[16]),
    })
}

/// Pack a buffer already classified as typed map fills.
pub fn pack_fill_vertices(vertices: &[f32]) -> Vec<u8> {
    let count = vertices.len() / VECTOR_FLOATS_PER_VERTEX;
    let mut out = Vec::with_capacity(count * FILL_TYPED_VERTEX_BYTES);
    for record in vertices.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        append_fill_vertex(
            &mut out,
            pack_fill_record(record).expect("non-fill record in typed map fill stream"),
        );
    }
    out
}

/// Pack one logical 19-float map-road record into the 28-byte typed layout.
pub fn pack_road_record(record: &[f32]) -> RoadVertexTyped {
    pack_road_record_with(record, true)
}

/// `pack_road_record` for streams whose paint-order z-bias may exceed the exact f16 tick range.
pub fn pack_road_record_rounding_zbias(record: &[f32]) -> RoadVertexTyped {
    pack_road_record_with(record, false)
}

fn pack_road_record_with(record: &[f32], exact_zbias: bool) -> RoadVertexTyped {
    let expanded = record[10] >= EXPAND_STROKE_SHAPE_OFFSET - 0.5;
    debug_assert!(expanded || record[10].abs() < 0.5);
    let fringe = record[8] > 1.5e6;
    let shape_id = if expanded {
        record[10] - EXPAND_STROKE_SHAPE_OFFSET
    } else {
        0.0
    };
    let dash = if (shape_id - 10.0).abs() < 0.5 {
        1.0
    } else if (shape_id - 11.0).abs() < 0.5 {
        2.0
    } else if (shape_id - 12.0).abs() < 0.5 {
        3.0
    } else {
        0.0
    };
    let kind = if fringe {
        ROAD_KIND_FRINGE
    } else if record[8] > 1e5 {
        ROAD_KIND_FILL
    } else {
        ROAD_KIND_STROKE
    };
    let (class, material) = if expanded {
        (record[14].round().clamp(0.0, 7.0), 0.0)
    } else {
        (0.0, record[14].round().clamp(0.0, 7.0))
    };
    let meta = class
        + 8.0 * material
        + ROAD_PARAM_DASH_SCALE * dash
        + ROAD_PARAM_KIND_SCALE * kind
        + if expanded { ROAD_PARAM_EXPANDED_FLAG } else { 0.0 };
    let aux = if kind == ROAD_KIND_STROKE {
        record[9]
    } else if material > 6.5 {
        record[12]
    } else if fringe {
        (record[2] + 1.0).clamp(0.0, 1.0)
    } else {
        record[2].clamp(0.0, 1.0)
    };
    let (off_x, off_y) = if expanded {
        (record[12], record[13])
    } else {
        (0.0, 0.0)
    };
    let zbias_ticks = (record[18] / VECTOR_ZBIAS_STEP).round();
    debug_assert!(
        !exact_zbias || (0.0..=ROAD_ZBIAS_MAX_EXACT_TICKS).contains(&zbias_ticks),
        "road zbias tick {zbias_ticks} exceeds the exact f16 range"
    );
    let zbias_ticks = zbias_ticks.clamp(0.0, 65504.0);
    RoadVertexTyped {
        pos: pack_position(record[0], record[1]),
        off: F16x2::from_f32(off_x, off_y),
        color: UNorm8x4::from_f32(record[4], record[5], record[6], record[7]),
        params: F16x2::from_f32(meta, aux),
        deck: record[15],
        depth: F16x2::from_f32(record[16], zbias_ticks),
        uv: F16x2::from_f32(record[2], record[3]),
    }
}

pub fn pack_road_vertices(vertices: &[f32]) -> Vec<u8> {
    let count = vertices.len() / VECTOR_FLOATS_PER_VERTEX;
    let mut out = Vec::with_capacity(count * ROAD_TYPED_VERTEX_BYTES);
    for record in vertices.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        append_road_vertex(&mut out, pack_road_record(record));
    }
    out
}

/// Project a packed road record onto the face layout.
#[inline]
pub fn face_record_from_road(road: RoadVertexTyped) -> Option<FaceVertexTyped> {
    let (meta, _) = road.params.to_f32();
    if meta >= ROAD_PARAM_EXPANDED_FLAG
        || road.off != FACE_IMPLICIT_OFF
        || road.deck.to_bits() != FACE_IMPLICIT_DECK.to_bits()
        || road.uv != F16x2::from_f32(FACE_IMPLICIT_UV.0, FACE_IMPLICIT_UV.1)
    {
        return None;
    }
    Some(FaceVertexTyped {
        pos: road.pos,
        color: road.color,
        params: road.params,
        depth: road.depth,
    })
}

/// The 28-byte road record a face record stands for.
#[inline]
pub fn road_record_from_face(face: FaceVertexTyped) -> RoadVertexTyped {
    RoadVertexTyped {
        pos: face.pos,
        off: FACE_IMPLICIT_OFF,
        color: face.color,
        params: face.params,
        deck: FACE_IMPLICIT_DECK,
        depth: face.depth,
        uv: F16x2::from_f32(FACE_IMPLICIT_UV.0, FACE_IMPLICIT_UV.1),
    }
}

#[inline]
pub fn pack_face_record(record: &[f32]) -> Option<FaceVertexTyped> {
    face_record_from_road(pack_road_record(record))
}

/// Project a packed road AA-fringe record onto the face layout.
#[inline]
pub fn fringe_face_record_from_road(road: RoadVertexTyped) -> Option<FaceVertexTyped> {
    let (meta, aux) = road.params.to_f32();
    let kind = ((meta % ROAD_PARAM_EXPANDED_FLAG) / ROAD_PARAM_KIND_SCALE).floor();
    let (u, v) = road.uv.to_f32();
    if meta >= ROAD_PARAM_EXPANDED_FLAG
        || kind != ROAD_KIND_FRINGE
        || road.off != FACE_IMPLICIT_OFF
        || road.deck.to_bits() != FACE_IMPLICIT_DECK.to_bits()
        || v != 1.0
        || u != aux - 1.0
    {
        return None;
    }
    Some(FaceVertexTyped {
        pos: road.pos,
        color: road.color,
        params: road.params,
        depth: road.depth,
    })
}

/// The 28-byte road record a fringe face record stands for.
#[inline]
pub fn road_record_from_fringe_face(face: FaceVertexTyped) -> RoadVertexTyped {
    let (_, aux) = face.params.to_f32();
    RoadVertexTyped {
        pos: face.pos,
        off: FACE_IMPLICIT_OFF,
        color: face.color,
        params: face.params,
        deck: FACE_IMPLICIT_DECK,
        depth: face.depth,
        uv: F16x2::from_f32(aux - 1.0, 1.0),
    }
}

#[inline]
pub fn is_compact_fringe_face_record(record: &[f32]) -> bool {
    record.len() >= VECTOR_FLOATS_PER_VERTEX
        && fringe_face_record_from_road(pack_road_record(record)).is_some()
}

pub fn pack_fringe_face_vertices(vertices: &[f32]) -> Vec<u8> {
    let count = vertices.len() / VECTOR_FLOATS_PER_VERTEX;
    let mut out = Vec::with_capacity(count * FACE_TYPED_VERTEX_BYTES);
    for record in vertices.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        append_face_vertex(
            &mut out,
            fringe_face_record_from_road(pack_road_record(record))
                .expect("non-fringe record in typed map fringe-face stream"),
        );
    }
    out
}

pub fn fringe_face_vertices_to_road(vertices: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        vertices.len() / FACE_TYPED_VERTEX_BYTES * ROAD_TYPED_VERTEX_BYTES,
    );
    for record in vertices.chunks_exact(FACE_TYPED_VERTEX_BYTES) {
        append_road_vertex(&mut out, road_record_from_fringe_face(decode_face_vertex(record)));
    }
    out
}

#[inline]
pub fn is_compact_face_record(record: &[f32]) -> bool {
    record.len() >= VECTOR_FLOATS_PER_VERTEX && pack_face_record(record).is_some()
}

pub fn pack_face_vertices(vertices: &[f32]) -> Vec<u8> {
    let count = vertices.len() / VECTOR_FLOATS_PER_VERTEX;
    let mut out = Vec::with_capacity(count * FACE_TYPED_VERTEX_BYTES);
    for record in vertices.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        append_face_vertex(
            &mut out,
            pack_face_record(record).expect("non-face record in typed map face stream"),
        );
    }
    out
}

#[inline]
pub fn is_compact_roof_record(record: &[f32]) -> bool {
    if record.len() < VECTOR_FLOATS_PER_VERTEX {
        return false;
    }
    let surface_depth = roof_formula_surface_depth(record[15]);
    record[2] == 0.5
        && record[3] == 1.0
        && record[8] > 1e5
        && record[8] < 1.5e6
        && record[9] == 0.0
        && record[10] == 0.0
        && record[11] == 0.0
        && record[12] == 0.0
        && record[13] == 0.0
        && record[14] == crate::scene_sun::MAT_ROOF
        && record[15].is_finite()
        && record[15] >= 0.0
        && (record[16] == surface_depth || record[16] == ROOF_PARAPET_SURFACE_DEPTH)
        && record[18].is_finite()
        && record[18] >= 0.0
        && record[18] / VECTOR_ZBIAS_STEP <= 65504.0
}

#[inline]
fn roof_formula_surface_depth(height: f32) -> f32 {
    if height > 0.0 {
        0.5 + 0.30 * (height / 2.0).min(1.0)
    } else {
        0.5
    }
}

#[inline]
pub fn pack_roof_record(record: &[f32]) -> Option<RoofVertexTyped> {
    if !is_compact_roof_record(record) {
        return None;
    }
    let material = if record[16] == roof_formula_surface_depth(record[15]) {
        record[14]
    } else {
        record[14] + ROOF_PARAPET_MATERIAL_FLAG
    };
    Some(RoofVertexTyped {
        pos: pack_position(record[0], record[1]),
        color: UNorm8x4::from_f32(record[4], record[5], record[6], record[7]),
        height: record[15],
        params: F16x2::from_f32(material, (record[18] / VECTOR_ZBIAS_STEP).round()),
    })
}

pub fn pack_roof_vertices(vertices: &[f32]) -> Vec<u8> {
    let count = vertices.len() / VECTOR_FLOATS_PER_VERTEX;
    let mut out = Vec::with_capacity(count * ROOF_TYPED_VERTEX_BYTES);
    for record in vertices.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        append_roof_vertex(
            &mut out,
            pack_roof_record(record).expect("non-roof record in typed map roof stream"),
        );
    }
    out
}

#[inline]
fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_ne_bytes());
}

#[inline]
fn push_i16(out: &mut Vec<u8>, value: i16) {
    out.extend_from_slice(&value.to_ne_bytes());
}

#[inline]
fn push_f32(out: &mut Vec<u8>, value: f32) {
    out.extend_from_slice(&value.to_ne_bytes());
}

fn append_fill_vertex(out: &mut Vec<u8>, vertex: FillVertexTyped) {
    push_i16(out, vertex.pos.x);
    push_i16(out, vertex.pos.y);
    out.extend_from_slice(&vertex.color.0);
    push_u16(out, vertex.params.x);
    push_u16(out, vertex.params.y);
    push_u16(out, vertex.zbias.x);
    push_u16(out, vertex.zbias.y);
}

pub fn pack_road_vertices_rounding_zbias(vertices: &[f32]) -> Vec<u8> {
    let count = vertices.len() / VECTOR_FLOATS_PER_VERTEX;
    let mut out = Vec::with_capacity(count * ROAD_TYPED_VERTEX_BYTES);
    for record in vertices.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        append_road_vertex(&mut out, pack_road_record_rounding_zbias(record));
    }
    out
}

fn append_road_vertex(out: &mut Vec<u8>, vertex: RoadVertexTyped) {
    push_i16(out, vertex.pos.x);
    push_i16(out, vertex.pos.y);
    push_u16(out, vertex.off.x);
    push_u16(out, vertex.off.y);
    out.extend_from_slice(&vertex.color.0);
    push_u16(out, vertex.params.x);
    push_u16(out, vertex.params.y);
    push_f32(out, vertex.deck);
    push_u16(out, vertex.depth.x);
    push_u16(out, vertex.depth.y);
    push_u16(out, vertex.uv.x);
    push_u16(out, vertex.uv.y);
}

fn append_face_vertex(out: &mut Vec<u8>, vertex: FaceVertexTyped) {
    push_i16(out, vertex.pos.x);
    push_i16(out, vertex.pos.y);
    out.extend_from_slice(&vertex.color.0);
    push_u16(out, vertex.params.x);
    push_u16(out, vertex.params.y);
    push_u16(out, vertex.depth.x);
    push_u16(out, vertex.depth.y);
}

fn append_roof_vertex(out: &mut Vec<u8>, vertex: RoofVertexTyped) {
    push_i16(out, vertex.pos.x);
    push_i16(out, vertex.pos.y);
    out.extend_from_slice(&vertex.color.0);
    push_f32(out, vertex.height);
    push_u16(out, vertex.params.x);
    push_u16(out, vertex.params.y);
}

#[inline]
fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_ne_bytes([bytes[at], bytes[at + 1]])
}

#[inline]
fn read_i16(bytes: &[u8], at: usize) -> i16 {
    i16::from_ne_bytes([bytes[at], bytes[at + 1]])
}

#[inline]
fn read_f32(bytes: &[u8], at: usize) -> f32 {
    f32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub fn decode_fill_vertex(bytes: &[u8]) -> FillVertexTyped {
    assert!(bytes.len() >= FILL_TYPED_VERTEX_BYTES);
    FillVertexTyped {
        pos: I16x2::from_i16(read_i16(bytes, 0), read_i16(bytes, 2)),
        color: UNorm8x4(bytes[4..8].try_into().unwrap()),
        params: F16x2 { x: read_u16(bytes, 8), y: read_u16(bytes, 10) },
        zbias: U16x2::from_u16(read_u16(bytes, 12), read_u16(bytes, 14)),
    }
}

pub fn decode_road_vertex(bytes: &[u8]) -> RoadVertexTyped {
    assert!(bytes.len() >= ROAD_TYPED_VERTEX_BYTES);
    RoadVertexTyped {
        pos: I16x2::from_i16(read_i16(bytes, 0), read_i16(bytes, 2)),
        off: F16x2 { x: read_u16(bytes, 4), y: read_u16(bytes, 6) },
        color: UNorm8x4(bytes[8..12].try_into().unwrap()),
        params: F16x2 { x: read_u16(bytes, 12), y: read_u16(bytes, 14) },
        deck: read_f32(bytes, 16),
        depth: F16x2 { x: read_u16(bytes, 20), y: read_u16(bytes, 22) },
        uv: F16x2 { x: read_u16(bytes, 24), y: read_u16(bytes, 26) },
    }
}

pub fn decode_face_vertex(bytes: &[u8]) -> FaceVertexTyped {
    assert!(bytes.len() >= FACE_TYPED_VERTEX_BYTES);
    FaceVertexTyped {
        pos: I16x2::from_i16(read_i16(bytes, 0), read_i16(bytes, 2)),
        color: UNorm8x4(bytes[4..8].try_into().unwrap()),
        params: F16x2 { x: read_u16(bytes, 8), y: read_u16(bytes, 10) },
        depth: F16x2 { x: read_u16(bytes, 12), y: read_u16(bytes, 14) },
    }
}

pub fn decode_roof_vertex(bytes: &[u8]) -> RoofVertexTyped {
    assert!(bytes.len() >= ROOF_TYPED_VERTEX_BYTES);
    RoofVertexTyped {
        pos: I16x2::from_i16(read_i16(bytes, 0), read_i16(bytes, 2)),
        color: UNorm8x4(bytes[4..8].try_into().unwrap()),
        height: read_f32(bytes, 8),
        params: F16x2 { x: read_u16(bytes, 12), y: read_u16(bytes, 14) },
    }
}

pub(crate) fn fill_vertex_bytes(vertex: FillVertexTyped) -> [u8; FILL_TYPED_VERTEX_BYTES] {
    let mut bytes = Vec::with_capacity(FILL_TYPED_VERTEX_BYTES);
    append_fill_vertex(&mut bytes, vertex);
    bytes.try_into().unwrap()
}

pub(crate) fn road_vertex_bytes(vertex: RoadVertexTyped) -> [u8; ROAD_TYPED_VERTEX_BYTES] {
    let mut bytes = Vec::with_capacity(ROAD_TYPED_VERTEX_BYTES);
    append_road_vertex(&mut bytes, vertex);
    bytes.try_into().unwrap()
}

pub(crate) fn face_vertex_bytes(vertex: FaceVertexTyped) -> [u8; FACE_TYPED_VERTEX_BYTES] {
    let mut bytes = Vec::with_capacity(FACE_TYPED_VERTEX_BYTES);
    append_face_vertex(&mut bytes, vertex);
    bytes.try_into().unwrap()
}
