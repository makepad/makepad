use super::typed_pack::{
    decode_face_vertex, decode_fill_vertex, decode_road_vertex, face_record_from_road,
    face_vertex_bytes, fill_vertex_bytes, pack_position, road_record_from_face, road_vertex_bytes,
    unpack_typed_position, FACE_TYPED_VERTEX_BYTES, FILL_TYPED_VERTEX_BYTES,
    ROAD_TYPED_VERTEX_BYTES,
};
use super::{
    pack_pair_f16, pack_unorm8x4, unpack_pair_f16, unpack_unorm8x4,
    VECTOR_PACKED_FLOATS_PER_VERTEX,
};
use crate::geometry::geometry_gen::{FillVertexTyped, RoadVertexTyped};
use crate::makepad_platform::{F16x2, U16x2, UNorm8x4};

/// Midpoint of two 12-slot PACKED records.
fn midpoint_packed_record(a: &[f32], b: &[f32]) -> [f32; VECTOR_PACKED_FLOATS_PER_VERTEX] {
    let m = |x: f32, y: f32| (x + y) * 0.5;
    let pair = |x: f32, y: f32| {
        let (x0, x1) = unpack_pair_f16(x);
        let (y0, y1) = unpack_pair_f16(y);
        pack_pair_f16(m(x0, y0), m(x1, y1))
    };
    let color = |x: f32, y: f32| {
        let xc = unpack_unorm8x4(x);
        let yc = unpack_unorm8x4(y);
        pack_unorm8x4(
            m(xc[0], yc[0]),
            m(xc[1], yc[1]),
            m(xc[2], yc[2]),
            m(xc[3], yc[3]),
        )
    };
    let clip = {
        let (xp, xr) = unpack_pair_f16(a[8]);
        let (yp, yr) = unpack_pair_f16(b[8]);
        pack_pair_f16(m(xp, yp), xr.max(yr))
    };
    [
        m(a[0], b[0]),
        m(a[1], b[1]),
        pair(a[2], b[2]),
        color(a[3], b[3]),
        m(a[4], b[4]),
        m(a[5], b[5]),
        pair(a[6], b[6]),
        pair(a[7], b[7]),
        clip,
        m(a[9], b[9]),
        m(a[10], b[10]),
        m(a[11], b[11]),
    ]
}

fn midpoint_fill_typed_record(a: &[u8], b: &[u8]) -> [u8; FILL_TYPED_VERTEX_BYTES] {
    let m = |x: f32, y: f32| (x + y) * 0.5;
    let a = decode_fill_vertex(a);
    let b = decode_fill_vertex(b);
    let (ax, ay) = unpack_typed_position(a.pos);
    let (bx, by) = unpack_typed_position(b.pos);
    let ac = a.color.to_f32();
    let bc = b.color.to_f32();
    let ap = a.params.to_f32();
    let bp = b.params.to_f32();
    fill_vertex_bytes(FillVertexTyped {
        pos: pack_position(m(ax, bx), m(ay, by)),
        color: UNorm8x4::from_f32(
            m(ac.0, bc.0),
            m(ac.1, bc.1),
            m(ac.2, bc.2),
            m(ac.3, bc.3),
        ),
        params: F16x2::from_f32(m(ap.0, bp.0), m(ap.1, bp.1)),
        zbias: U16x2::from_f32(
            m(a.zbias.x as f32, b.zbias.x as f32),
            m(a.zbias.y as f32, b.zbias.y as f32),
        ),
    })
}

pub(crate) fn midpoint_road_record(a: &[u8], b: &[u8]) -> [u8; ROAD_TYPED_VERTEX_BYTES] {
    let m = |x: f32, y: f32| (x + y) * 0.5;
    let pair = |x: F16x2, y: F16x2| {
        let x = x.to_f32();
        let y = y.to_f32();
        F16x2::from_f32(m(x.0, y.0), m(x.1, y.1))
    };
    let color = |x: UNorm8x4, y: UNorm8x4| {
        let x = x.to_f32();
        let y = y.to_f32();
        UNorm8x4::from_f32(m(x.0, y.0), m(x.1, y.1), m(x.2, y.2), m(x.3, y.3))
    };
    let a = decode_road_vertex(a);
    let b = decode_road_vertex(b);
    let (ax, ay) = unpack_typed_position(a.pos);
    let (bx, by) = unpack_typed_position(b.pos);
    road_vertex_bytes(RoadVertexTyped {
        pos: pack_position(m(ax, bx), m(ay, by)),
        off: pair(a.off, b.off),
        color: color(a.color, b.color),
        params: pair(a.params, b.params),
        deck: m(a.deck, b.deck),
        depth: pair(a.depth, b.depth),
        uv: pair(a.uv, b.uv),
    })
}

pub(crate) fn midpoint_face_record(a: &[u8], b: &[u8]) -> [u8; FACE_TYPED_VERTEX_BYTES] {
    let a = road_vertex_bytes(road_record_from_face(decode_face_vertex(a)));
    let b = road_vertex_bytes(road_record_from_face(decode_face_vertex(b)));
    let midpoint = decode_road_vertex(&midpoint_road_record(&a, &b));
    face_vertex_bytes(
        face_record_from_road(midpoint).expect("face midpoint keeps its implicit fields"),
    )
}

/// Crack-free midpoint refinement of an already-PACKED tile mesh.
pub fn subdivide_packed_mesh(indices: &mut Vec<u32>, vertices: &mut Vec<f32>, max_edge: f32) {
    let mut budget = SubdivisionBudget::unlimited();
    subdivide_packed_mesh_with::<VECTOR_PACKED_FLOATS_PER_VERTEX>(
        indices,
        vertices,
        max_edge,
        &mut budget,
        midpoint_packed_record,
    );
}

/// A shared, consumable subdivision allowance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubdivisionBudget {
    remaining_bytes: usize,
    remaining_work: usize,
    unlimited: bool,
}

impl SubdivisionBudget {
    pub fn new(max_bytes: usize, max_work: usize) -> Self {
        Self {
            remaining_bytes: max_bytes,
            remaining_work: max_work,
            unlimited: false,
        }
    }

    pub fn unlimited() -> Self {
        Self {
            remaining_bytes: usize::MAX,
            remaining_work: usize::MAX,
            unlimited: true,
        }
    }

    pub fn remaining_bytes(&self) -> usize {
        self.remaining_bytes
    }

    pub fn remaining_work(&self) -> usize {
        self.remaining_work
    }

    fn can_charge(&self, bytes: usize, work: usize) -> bool {
        self.unlimited || (bytes <= self.remaining_bytes && work <= self.remaining_work)
    }

    fn charge(&mut self, bytes: usize, work: usize) {
        if !self.unlimited {
            self.remaining_bytes -= bytes;
            self.remaining_work -= work;
        }
    }
}

const SUBDIVISION_HASH_BYTES_PER_EDGE: usize = 32;

pub(crate) struct SubdivisionPassEstimate {
    pub(crate) max_indices: usize,
    pub(crate) max_midpoints: usize,
    pub(crate) bytes: usize,
    pub(crate) work: usize,
}

pub(crate) fn subdivision_pass_estimate(
    index_count: usize,
    vertex_count: usize,
    vertex_stride_bytes: usize,
) -> Option<SubdivisionPassEstimate> {
    let triangles = index_count / 3;
    let max_indices = triangles.checked_mul(12)?;
    let max_midpoints = triangles.checked_mul(3)?;
    let max_vertices = vertex_count.checked_add(max_midpoints)?;
    if max_vertices > u32::MAX as usize {
        return None;
    }
    let old_indices = index_count.checked_mul(std::mem::size_of::<u32>())?;
    let new_indices = max_indices.checked_mul(std::mem::size_of::<u32>())?;
    let old_vertices = vertex_count.checked_mul(vertex_stride_bytes)?;
    let new_vertices = max_vertices.checked_mul(vertex_stride_bytes)?;
    let midpoint_hash = max_midpoints.checked_mul(SUBDIVISION_HASH_BYTES_PER_EDGE)?;
    let bytes = old_indices
        .checked_add(new_indices)?
        .checked_add(old_vertices)?
        .checked_add(new_vertices)?
        .checked_add(midpoint_hash)?;
    let work = index_count
        .checked_add(max_indices)?
        .checked_add(max_midpoints)?;
    Some(SubdivisionPassEstimate {
        max_indices,
        max_midpoints,
        bytes,
        work,
    })
}

pub fn subdivide_packed_mesh_budgeted(
    indices: &mut Vec<u32>,
    vertices: &mut Vec<f32>,
    max_edge: f32,
    budget: &mut SubdivisionBudget,
) {
    subdivide_packed_mesh_with::<VECTOR_PACKED_FLOATS_PER_VERTEX>(
        indices,
        vertices,
        max_edge,
        budget,
        midpoint_packed_record,
    );
}

pub fn subdivide_fill_packed_mesh(indices: &mut Vec<u32>, vertices: &mut Vec<u8>, max_edge: f32) {
    let mut budget = SubdivisionBudget::unlimited();
    subdivide_typed_mesh_with::<FILL_TYPED_VERTEX_BYTES>(
        indices,
        vertices,
        max_edge,
        &mut budget,
        |record| unpack_typed_position(decode_fill_vertex(record).pos),
        midpoint_fill_typed_record,
    );
}

pub fn subdivide_fill_packed_mesh_budgeted(
    indices: &mut Vec<u32>,
    vertices: &mut Vec<u8>,
    max_edge: f32,
    budget: &mut SubdivisionBudget,
) {
    subdivide_typed_mesh_with::<FILL_TYPED_VERTEX_BYTES>(
        indices,
        vertices,
        max_edge,
        budget,
        |record| unpack_typed_position(decode_fill_vertex(record).pos),
        midpoint_fill_typed_record,
    );
}

pub fn subdivide_road_mesh(indices: &mut Vec<u32>, vertices: &mut Vec<u8>, max_edge: f32) {
    let mut budget = SubdivisionBudget::unlimited();
    subdivide_typed_mesh_with::<ROAD_TYPED_VERTEX_BYTES>(
        indices,
        vertices,
        max_edge,
        &mut budget,
        |record| unpack_typed_position(decode_road_vertex(record).pos),
        midpoint_road_record,
    );
}

pub fn subdivide_road_mesh_budgeted(
    indices: &mut Vec<u32>,
    vertices: &mut Vec<u8>,
    max_edge: f32,
    budget: &mut SubdivisionBudget,
) {
    subdivide_typed_mesh_with::<ROAD_TYPED_VERTEX_BYTES>(
        indices,
        vertices,
        max_edge,
        budget,
        |record| unpack_typed_position(decode_road_vertex(record).pos),
        midpoint_road_record,
    );
}

pub fn subdivide_face_typed_mesh(indices: &mut Vec<u32>, vertices: &mut Vec<u8>, max_edge: f32) {
    let mut budget = SubdivisionBudget::unlimited();
    subdivide_typed_mesh_with::<FACE_TYPED_VERTEX_BYTES>(
        indices,
        vertices,
        max_edge,
        &mut budget,
        |record| unpack_typed_position(decode_face_vertex(record).pos),
        midpoint_face_record,
    );
}

pub fn subdivide_face_typed_mesh_budgeted(
    indices: &mut Vec<u32>,
    vertices: &mut Vec<u8>,
    max_edge: f32,
    budget: &mut SubdivisionBudget,
) {
    subdivide_typed_mesh_with::<FACE_TYPED_VERTEX_BYTES>(
        indices,
        vertices,
        max_edge,
        budget,
        |record| unpack_typed_position(decode_face_vertex(record).pos),
        midpoint_face_record,
    );
}

fn subdivide_packed_mesh_with<const S: usize>(
    indices: &mut Vec<u32>,
    vertices: &mut Vec<f32>,
    max_edge: f32,
    budget: &mut SubdivisionBudget,
    midpoint_record: impl Fn(&[f32], &[f32]) -> [f32; S] + Copy,
) {
    use std::collections::HashMap;
    if S < 2
        || indices.is_empty()
        || indices.len() % 3 != 0
        || vertices.len() < S
        || vertices.len() % S != 0
        || !max_edge.is_finite()
        || max_edge <= 0.0
    {
        return;
    }
    let vertex_count = vertices.len() / S;
    if !indices.iter().all(|&index| (index as usize) < vertex_count) {
        return;
    }
    let max_edge_sq = max_edge * max_edge;
    for _pass in 0..12 {
        let Some(estimate) = subdivision_pass_estimate(
            indices.len(),
            vertices.len() / S,
            S.checked_mul(std::mem::size_of::<f32>()).unwrap_or(usize::MAX),
        ) else {
            break;
        };
        if !budget.can_charge(estimate.bytes, estimate.work) {
            break;
        }
        let mut out: Vec<u32> = if budget.unlimited {
            Vec::with_capacity(indices.len())
        } else {
            let mut out = Vec::new();
            if out.try_reserve_exact(estimate.max_indices).is_err() {
                break;
            }
            out
        };
        let mut midpoints: HashMap<(u32, u32), u32> = HashMap::new();
        if !budget.unlimited
            && (midpoints.try_reserve(estimate.max_midpoints).is_err()
                || vertices
                    .try_reserve_exact(estimate.max_midpoints.saturating_mul(S))
                    .is_err())
        {
            break;
        }
        budget.charge(estimate.bytes, estimate.work);
        let mut split_any = false;
        let need_split = |vertices: &[f32], i: u32, j: u32| -> bool {
            let (vi, vj) = (i as usize * S, j as usize * S);
            let d2 = (vertices[vi] - vertices[vj]).powi(2)
                + (vertices[vi + 1] - vertices[vj + 1]).powi(2);
            d2 > max_edge_sq
        };
        for t in 0..indices.len() / 3 {
            let (mut a, mut b, mut c) = (indices[t * 3], indices[t * 3 + 1], indices[t * 3 + 2]);
            let (mut sab, mut sbc, mut sca) = (
                need_split(vertices, a, b),
                need_split(vertices, b, c),
                need_split(vertices, c, a),
            );
            for _ in 0..2 {
                let rotate = matches!(
                    (sab, sbc, sca),
                    (false, true, _) | (false, false, true) | (true, false, true)
                );
                if !rotate {
                    break;
                }
                (a, b, c) = (b, c, a);
                (sab, sbc, sca) = (sbc, sca, sab);
            }
            let mut mid = |i: u32, j: u32, vertices: &mut Vec<f32>| -> u32 {
                let key = (i.min(j), i.max(j));
                if let Some(&midpoint) = midpoints.get(&key) {
                    return midpoint;
                }
                let (vi, vj) = (i as usize * S, j as usize * S);
                let mut ra = [0f32; S];
                let mut rb = [0f32; S];
                ra.copy_from_slice(&vertices[vi..vi + S]);
                rb.copy_from_slice(&vertices[vj..vj + S]);
                let record = midpoint_record(&ra, &rb);
                vertices.extend_from_slice(&record);
                let midpoint = (vertices.len() / S - 1) as u32;
                midpoints.insert(key, midpoint);
                midpoint
            };
            match (sab, sbc, sca) {
                (false, false, false) => out.extend_from_slice(&[a, b, c]),
                (true, false, false) => {
                    let m = mid(a, b, vertices);
                    out.extend_from_slice(&[a, m, c, m, b, c]);
                    split_any = true;
                }
                (true, true, false) => {
                    let m1 = mid(a, b, vertices);
                    let m2 = mid(b, c, vertices);
                    out.extend_from_slice(&[a, m1, c, m1, m2, c, m1, b, m2]);
                    split_any = true;
                }
                (true, true, true) => {
                    let m1 = mid(a, b, vertices);
                    let m2 = mid(b, c, vertices);
                    let m3 = mid(c, a, vertices);
                    out.extend_from_slice(&[a, m1, m3, m1, b, m2, m3, m2, c, m1, m2, m3]);
                    split_any = true;
                }
                _ => out.extend_from_slice(&[a, b, c]),
            }
        }
        *indices = out;
        if !split_any {
            break;
        }
    }
}

fn subdivide_typed_mesh_with<const S: usize>(
    indices: &mut Vec<u32>,
    vertices: &mut Vec<u8>,
    max_edge: f32,
    budget: &mut SubdivisionBudget,
    position: impl Fn(&[u8]) -> (f32, f32) + Copy,
    midpoint_record: impl Fn(&[u8], &[u8]) -> [u8; S] + Copy,
) {
    use std::collections::HashMap;
    if S < 1
        || indices.is_empty()
        || indices.len() % 3 != 0
        || vertices.len() < S
        || vertices.len() % S != 0
        || !max_edge.is_finite()
        || max_edge <= 0.0
    {
        return;
    }
    let vertex_count = vertices.len() / S;
    if !indices.iter().all(|&index| (index as usize) < vertex_count) {
        return;
    }
    let max_edge_sq = max_edge * max_edge;
    for _pass in 0..12 {
        let Some(estimate) =
            subdivision_pass_estimate(indices.len(), vertices.len() / S, S)
        else {
            break;
        };
        if !budget.can_charge(estimate.bytes, estimate.work) {
            break;
        }
        let mut out: Vec<u32> = if budget.unlimited {
            Vec::with_capacity(indices.len())
        } else {
            let mut out = Vec::new();
            if out.try_reserve_exact(estimate.max_indices).is_err() {
                break;
            }
            out
        };
        let mut midpoints: HashMap<(u32, u32), u32> = HashMap::new();
        if !budget.unlimited
            && (midpoints.try_reserve(estimate.max_midpoints).is_err()
                || vertices
                    .try_reserve_exact(estimate.max_midpoints.saturating_mul(S))
                    .is_err())
        {
            break;
        }
        budget.charge(estimate.bytes, estimate.work);
        let mut split_any = false;
        let need_split = |vertices: &[u8], i: u32, j: u32| -> bool {
            let (vi, vj) = (i as usize * S, j as usize * S);
            let a = position(&vertices[vi..vi + S]);
            let b = position(&vertices[vj..vj + S]);
            (a.0 - b.0).powi(2) + (a.1 - b.1).powi(2) > max_edge_sq
        };
        for triangle in indices.chunks_exact(3) {
            let (mut a, mut b, mut c) = (triangle[0], triangle[1], triangle[2]);
            let (mut sab, mut sbc, mut sca) = (
                need_split(vertices, a, b),
                need_split(vertices, b, c),
                need_split(vertices, c, a),
            );
            for _ in 0..2 {
                let rotate = matches!(
                    (sab, sbc, sca),
                    (false, true, _) | (false, false, true) | (true, false, true)
                );
                if !rotate {
                    break;
                }
                (a, b, c) = (b, c, a);
                (sab, sbc, sca) = (sbc, sca, sab);
            }
            let mut mid = |i: u32, j: u32, vertices: &mut Vec<u8>| -> u32 {
                let key = (i.min(j), i.max(j));
                if let Some(&midpoint) = midpoints.get(&key) {
                    return midpoint;
                }
                let (vi, vj) = (i as usize * S, j as usize * S);
                let record = midpoint_record(&vertices[vi..vi + S], &vertices[vj..vj + S]);
                vertices.extend_from_slice(&record);
                let midpoint = (vertices.len() / S - 1) as u32;
                midpoints.insert(key, midpoint);
                midpoint
            };
            match (sab, sbc, sca) {
                (false, false, false) => out.extend_from_slice(&[a, b, c]),
                (true, false, false) => {
                    let m = mid(a, b, vertices);
                    out.extend_from_slice(&[a, m, c, m, b, c]);
                    split_any = true;
                }
                (true, true, false) => {
                    let m1 = mid(a, b, vertices);
                    let m2 = mid(b, c, vertices);
                    out.extend_from_slice(&[a, m1, c, m1, m2, c, m1, b, m2]);
                    split_any = true;
                }
                (true, true, true) => {
                    let m1 = mid(a, b, vertices);
                    let m2 = mid(b, c, vertices);
                    let m3 = mid(c, a, vertices);
                    out.extend_from_slice(&[a, m1, m3, m1, b, m2, m3, m2, c, m1, m2, m3]);
                    split_any = true;
                }
                _ => out.extend_from_slice(&[a, b, c]),
            }
        }
        *indices = out;
        if !split_any {
            break;
        }
    }
}
