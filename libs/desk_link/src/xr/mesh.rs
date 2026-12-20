//! Compact local geometry. One LZ4 block per mesh, with a little-endian u32
//! uncompressed length. Positions and UVs use the full range of each axis.
//! The normal is projected onto an octahedron and folded onto a signed square.

use super::{In, Out, XrServerMsg};
use std::collections::HashMap;
use std::io;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalMeshTexture {
    pub size: [u16; 2],
    /// Tightly packed rows, either one alpha byte or four RGBA bytes per pixel.
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalMeshMaterial {
    pub albedo_rgba: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
    pub emissive_rgb: [f32; 3],
    pub double_sided: bool,
    pub texture: Option<LocalMeshTexture>,
}

impl Default for LocalMeshMaterial {
    fn default() -> Self {
        Self {
            albedo_rgba: [1.0; 4], metallic: 0.0, roughness: 1.0, emissive_rgb: [0.0; 3],
            double_sided: false, texture: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalMeshPayload {
    pub positions: Vec<[f32; 3]>,
    /// One per position, or empty.
    pub normals: Vec<[f32; 3]>,
    /// One per position, or empty. Tiled UVs outside 0..1 are preserved.
    pub uvs: Vec<[f32; 2]>,
    /// Three position indices per triangle.
    pub indices: Vec<u32>,
    /// Empty for a single material, otherwise one index per triangle.
    pub triangle_materials: Vec<u16>,
    /// An empty table uses the default material.
    pub materials: Vec<LocalMeshMaterial>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn count(n: usize) -> io::Result<u32> {
    u32::try_from(n).map_err(|_| invalid("mesh exceeds wire length"))
}

const NORMALS: u8 = 1;
const UVS: u8 = 2;
const WIDE: u8 = 4;
const TRIANGLE_MATERIALS: u8 = 8;

fn write_quantized<const N: usize>(o: &mut Out, points: &[[f32; N]]) -> io::Result<()> {
    let mut lo = points.first().copied().unwrap_or([0.0; N]);
    let mut hi = lo;
    for p in points {
        for k in 0..N {
            if !p[k].is_finite() {
                return Err(invalid("non-finite mesh coordinate"));
            }
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    o.f32s(&lo).f32s(&hi);
    for p in points {
        for k in 0..N {
            let span = hi[k] as f64 - lo[k] as f64;
            let unit = if span == 0.0 { 0.0 } else { (p[k] as f64 - lo[k] as f64) / span };
            o.u16((unit * 65535.0).round() as u16);
        }
    }
    Ok(())
}

fn read_quantized<const N: usize>(r: &mut In, n: usize) -> io::Result<Vec<[f32; N]>> {
    let (lo, hi) = (r.f32n::<N>()?, r.f32n::<N>()?);
    if n > r.b.len() / (2 * N) || (0..N).any(|k| !lo[k].is_finite() || !hi[k].is_finite() || hi[k] < lo[k]) {
        return Err(invalid("invalid mesh coordinate range"));
    }
    let mut points = Vec::with_capacity(n);
    for _ in 0..n {
        let mut p = [0.0; N];
        for k in 0..N {
            let unit = r.u16()? as f64 / 65535.0;
            p[k] = ((1.0 - unit) * lo[k] as f64 + unit * hi[k] as f64) as f32;
        }
        points.push(p);
    }
    Ok(points)
}

fn fold(x: f32, y: f32) -> [f32; 2] {
    [(1.0 - y.abs()).copysign(x), (1.0 - x.abs()).copysign(y)]
}

fn write_normal(o: &mut Out, [x, y, z]: [f32; 3]) -> io::Result<()> {
    let len = x.abs() + y.abs() + z.abs();
    if len == 0.0 || !len.is_finite() {
        return Err(invalid("invalid mesh normal"));
    }
    let (x, y) = (x / len, y / len);
    let uv = if z < 0.0 { fold(x, y) } else { [x, y] };
    for v in uv {
        o.i16((v * 32767.0).round() as i16);
    }
    Ok(())
}

fn read_normal(r: &mut In) -> io::Result<[f32; 3]> {
    let mut uv = [0.0; 2];
    for v in &mut uv {
        let q = r.i16()?;
        if q == i16::MIN {
            return Err(invalid("invalid octahedral mesh normal"));
        }
        *v = q as f32 / 32767.0;
    }
    let z = 1.0 - uv[0].abs() - uv[1].abs();
    let [x, y] = if z < 0.0 { fold(uv[0], uv[1]) } else { uv };
    let len = (x * x + y * y + z * z).sqrt();
    Ok([x / len, y / len, z / len])
}

impl LocalMeshMaterial {
    fn write(&self, o: &mut Out) -> io::Result<()> {
        o.f32s(&self.albedo_rgba).f32(self.metallic).f32(self.roughness).f32s(&self.emissive_rgb)
            .u8(self.double_sided as u8).u8(self.texture.is_some() as u8);
        if let Some(texture) = &self.texture {
            count(texture.data.len())?;
            o.u16(texture.size[0]).u16(texture.size[1]).bytes(&texture.data);
        }
        Ok(())
    }

    fn read(r: &mut In) -> io::Result<Self> {
        Ok(Self {
            albedo_rgba: r.f32n()?, metallic: r.f32()?, roughness: r.f32()?, emissive_rgb: r.f32n()?,
            double_sided: r.bool()?,
            texture: if r.bool()? {
                Some(LocalMeshTexture { size: [r.u16()?, r.u16()?], data: r.bytes()?.to_vec() })
            } else {
                None
            },
        })
    }
}

impl LocalMeshPayload {
    fn validate(&self) -> io::Result<()> {
        let n = self.positions.len();
        if (!self.normals.is_empty() && self.normals.len() != n) || (!self.uvs.is_empty() && self.uvs.len() != n) {
            return Err(invalid("mesh attribute count differs from position count"));
        }
        if self.indices.len() % 3 != 0 || self.indices.iter().any(|&i| i as usize >= n) {
            return Err(invalid("invalid mesh triangles"));
        }
        if !self.triangle_materials.is_empty() && (self.triangle_materials.len() != self.indices.len() / 3
            || self.triangle_materials.iter().any(|&i| i as usize >= self.materials.len())) {
            return Err(invalid("invalid mesh material indices"));
        }
        for m in &self.materials {
            if !m.metallic.is_finite() || !m.roughness.is_finite()
                || !m.albedo_rgba.iter().chain(&m.emissive_rgb).all(|c| c.is_finite()) {
                return Err(invalid("non-finite mesh material"));
            }
            if let Some(t) = &m.texture {
                let pixels = t.size[0] as usize * t.size[1] as usize;
                if pixels == 0 || (t.data.len() != pixels && Some(t.data.len()) != pixels.checked_mul(4)) {
                    return Err(invalid("invalid mesh texture length"));
                }
            }
        }
        Ok(())
    }

    fn quantized(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let mut flags = 0;
        if !self.normals.is_empty() { flags |= NORMALS; }
        if !self.uvs.is_empty() { flags |= UVS; }
        if self.indices.iter().any(|&i| i > u16::MAX as u32) { flags |= WIDE; }
        if !self.triangle_materials.is_empty() { flags |= TRIANGLE_MATERIALS; }
        let mut o = Out(Vec::new());
        o.u8(flags).u32(count(self.positions.len())?).u32(count(self.indices.len())?);
        write_quantized(&mut o, &self.positions)?;
        for &normal in &self.normals {
            write_normal(&mut o, normal)?;
        }
        if flags & UVS != 0 {
            write_quantized(&mut o, &self.uvs)?;
        }
        for &idx in &self.indices {
            if flags & WIDE != 0 { o.u32(idx); } else { o.u16(idx as u16); }
        }
        for &m in &self.triangle_materials {
            o.u16(m);
        }
        o.u32(count(self.materials.len())?);
        for m in &self.materials {
            m.write(&mut o)?;
        }
        Ok(o.0)
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes = self.quantized()?;
        let bound = makepad_lz4::compress_bound(bytes.len());
        if bound == 0 {
            return Err(invalid("mesh exceeds LZ4 block size"));
        }
        let mut packed = vec![0; 4 + bound];
        packed[..4].copy_from_slice(&count(bytes.len())?.to_le_bytes());
        let written = makepad_lz4::compress_default_into(&bytes, &mut packed[4..])
            .map_err(|_| invalid("cannot compress mesh"))?;
        packed.truncate(4 + written);
        Ok(packed)
    }

    /// Stable FNV-1a key of the quantized data, independent of LZ4 compression.
    /// Applications with a source content hash can use that directly and avoid
    /// quantizing just to look up a cache entry.
    pub fn mesh_id(&self) -> io::Result<u64> {
        let bytes = self.quantized()?;
        Ok(bytes.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3)))
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_with_limit(bytes, crate::MAX_MESSAGE)
    }

    /// Bound both the compressed block and the expanded wire data before allocating.
    pub fn decode_with_limit(bytes: &[u8], max_bytes: usize) -> io::Result<Self> {
        let mut packed = In { b: bytes };
        let n = packed.u32()? as usize;
        if bytes.len() > max_bytes || n > max_bytes || n > makepad_lz4::MAX_INPUT_SIZE {
            return Err(invalid("mesh exceeds receiver budget"));
        }
        let mut raw = vec![0; n];
        if makepad_lz4::decompress_safe(packed.b, &mut raw) != Ok(n) {
            return Err(invalid("invalid compressed mesh"));
        }
        let mut r = In { b: &raw };
        let (flags, vertices, indices) = (r.u8()?, r.u32()? as usize, r.u32()? as usize);
        if flags & !(NORMALS | UVS | WIDE | TRIANGLE_MATERIALS) != 0 || indices % 3 != 0 {
            return Err(invalid("invalid mesh header"));
        }
        let positions = read_quantized(&mut r, vertices)?;
        let mut normals = Vec::new();
        if flags & NORMALS != 0 {
            normals.reserve_exact(vertices);
            for _ in 0..vertices {
                normals.push(read_normal(&mut r)?);
            }
        }
        let uvs = if flags & UVS != 0 { read_quantized(&mut r, vertices)? } else { Vec::new() };
        let wide = flags & WIDE != 0;
        let index_bytes = if wide { 4 } else { 2 };
        if indices > r.b.len() / index_bytes {
            return Err(invalid("truncated mesh indices"));
        }
        let mut triangles = Vec::with_capacity(indices);
        for _ in 0..indices {
            triangles.push(if wide { r.u32()? } else { r.u16()? as u32 });
        }
        let mut triangle_materials = Vec::new();
        if flags & TRIANGLE_MATERIALS != 0 {
            triangle_materials.reserve_exact(indices / 3);
            for _ in 0..indices / 3 {
                triangle_materials.push(r.u16()?);
            }
        }
        let materials = r.sequence(LocalMeshMaterial::read)?;
        if !r.b.is_empty() {
            return Err(invalid("trailing mesh data"));
        }
        let payload = Self { positions, normals, uvs, indices: triangles, triangle_materials, materials };
        payload.validate()?;
        Ok(payload)
    }
}

/// Split into equal-sized data chunks except for the last. The 24-byte message
/// header (ID, index, count, total and byte-string length) is outside the budget.
pub fn chunk_mesh(mesh_id: u64, payload: &LocalMeshPayload, max_chunk_bytes: usize) -> io::Result<Vec<XrServerMsg>> {
    if max_chunk_bytes == 0 {
        return Err(invalid("zero mesh chunk size"));
    }
    let data = payload.encode()?;
    let total_bytes = count(data.len())?;
    let chunks = data.chunks(max_chunk_bytes.min(crate::MAX_MESSAGE - 24));
    let parts = count(chunks.len())?;
    Ok(chunks.enumerate().map(|(part, data)| XrServerMsg::MeshChunk {
        mesh_id, part: part as u32, parts, total_bytes, data: data.to_vec(),
    }).collect())
}

struct Pending {
    data: Vec<u8>,
    stride: usize,
    seen: Vec<u8>,
    missing: usize,
}

impl Pending {
    fn charge(&self) -> usize {
        self.data.len() + self.seen.len() + std::mem::size_of::<Self>()
    }
}

/// One per connection. Accepts interleaved meshes and out-of-order parts.
/// The budget bounds pending payloads plus bitmaps and state, and separately
/// bounds one expanded wire block. The caller owns completed meshes.
pub struct MeshReassembler {
    pending: HashMap<u64, Pending>,
    used: usize,
    max_bytes: usize,
}

impl Default for MeshReassembler {
    fn default() -> Self {
        Self::new(crate::MAX_MESSAGE)
    }
}

impl MeshReassembler {
    pub fn new(max_bytes: usize) -> Self {
        Self { pending: HashMap::new(), used: 0, max_bytes }
    }

    /// Discard unfinished transfers on disconnect.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.used = 0;
    }

    pub fn drop_mesh(&mut self, mesh_id: u64) {
        if let Some(old) = self.pending.remove(&mesh_id) {
            self.used -= old.charge();
        }
    }

    /// Feed each server message. Drop and session boundary messages also retire
    /// unfinished transfers. A malformed part cancels just the affected mesh.
    pub fn push(&mut self, msg: &XrServerMsg) -> io::Result<Option<(u64, LocalMeshPayload)>> {
        match msg {
            XrServerMsg::MeshChunk { mesh_id, part, parts, total_bytes, data } => {
                let result = self.chunk(*mesh_id, *part as usize, *parts as usize, *total_bytes as usize, data);
                if result.is_err() {
                    self.drop_mesh(*mesh_id);
                }
                return result.map(|mesh| mesh.map(|mesh| (*mesh_id, mesh)));
            }
            XrServerMsg::MeshDrop { mesh_ids } => {
                for &id in mesh_ids {
                    self.drop_mesh(id);
                }
            }
            XrServerMsg::Bye { .. } | XrServerMsg::Welcome { .. } | XrServerMsg::Standby { .. }
            | XrServerMsg::Refused { .. } | XrServerMsg::Unpaired => self.clear(),
            _ => {}
        }
        Ok(None)
    }

    fn chunk(&mut self, id: u64, part: usize, parts: usize, total: usize, data: &[u8]) -> io::Result<Option<LocalMeshPayload>> {
        if part >= parts || data.is_empty() || data.len() > total || parts > total {
            return Err(invalid("invalid mesh chunk header"));
        }
        if parts == 1 {
            if total != data.len() || self.pending.contains_key(&id) {
                return Err(invalid("inconsistent single mesh chunk"));
            }
            return LocalMeshPayload::decode_with_limit(data, self.max_bytes).map(Some);
        }
        let stride = if part == parts - 1 { (total - data.len()) / (parts - 1) } else { data.len() };
        if stride == 0 || total.div_ceil(stride) != parts {
            return Err(invalid("invalid mesh chunk stride"));
        }
        let start = part * stride;
        if data.len() != stride.min(total - start) {
            return Err(invalid("invalid mesh chunk size"));
        }
        let pending = match self.pending.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let bitmap = parts.div_ceil(8);
                let overhead = bitmap + std::mem::size_of::<Pending>();
                if total > (self.max_bytes - self.used).saturating_sub(overhead) {
                    return Err(invalid("pending meshes exceed receiver budget"));
                }
                let transfer = Pending { data: vec![0; total], stride, seen: vec![0; bitmap], missing: parts };
                self.used += transfer.charge();
                e.insert(transfer)
            }
        };
        if pending.data.len() != total || pending.stride != stride {
            return Err(invalid("inconsistent mesh chunk metadata"));
        }
        let region = &mut pending.data[start..start + data.len()];
        let mask = 1 << (part % 8);
        let seen = &mut pending.seen[part / 8];
        if *seen & mask != 0 {
            return if region == data { Ok(None) } else { Err(invalid("conflicting duplicate mesh chunk")) };
        }
        region.copy_from_slice(data);
        *seen |= mask;
        pending.missing -= 1;
        if pending.missing != 0 {
            return Ok(None);
        }
        let complete = self.pending.remove(&id).unwrap();
        self.used -= complete.charge();
        LocalMeshPayload::decode_with_limit(&complete.data, self.max_bytes).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> LocalMeshPayload {
        LocalMeshPayload {
            positions: vec![[-2.0, 0.0, 0.1], [1.0, 0.0, 0.1], [-1.25, 2.0, 0.1], [1.0, 2.0, 0.1]],
            normals: vec![[0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [-0.6, 0.0, -0.8], [0.36, -0.48, 0.8]],
            uvs: vec![[-1.0, 0.0], [1.0, 0.0], [0.25, 1.0], [1.0, 1.0]],
            indices: vec![0, 1, 2, 2, 1, 3], triangle_materials: vec![1, 0],
            materials: vec![
                LocalMeshMaterial {
                    albedo_rgba: [0.7, 0.6, 0.5, 1.0], metallic: 0.4, roughness: 0.9, emissive_rgb: [0.1; 3],
                    double_sided: true, texture: Some(LocalMeshTexture { size: [1, 1], data: vec![0, 255, 0, 255] }),
                },
                LocalMeshMaterial {
                    texture: Some(LocalMeshTexture { size: [2, 1], data: vec![255, 64] }),
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn compact_mesh_is_stable_across_quantization_and_material_boundaries() {
        let mut mesh = sample();
        let bytes = mesh.encode().unwrap();
        let again = LocalMeshPayload::decode(&bytes).unwrap();
        assert_eq!(again.encode().unwrap(), bytes);
        assert_eq!(again.mesh_id().unwrap(), mesh.mesh_id().unwrap());
        assert_eq!(again.indices, mesh.indices);
        assert_eq!(again.triangle_materials, mesh.triangle_materials);
        assert_eq!(again.materials, mesh.materials);
        for (a, b) in mesh.positions.iter().flatten().zip(again.positions.iter().flatten())
            .chain(mesh.normals.iter().flatten().zip(again.normals.iter().flatten()))
            .chain(mesh.uvs.iter().flatten().zip(again.uvs.iter().flatten())) {
            assert!((a - b).abs() < 0.0001);
        }
        let id = mesh.mesh_id().unwrap();
        mesh.materials[0].metallic = 0.1;
        assert_ne!(id, mesh.mesh_id().unwrap());
        assert!(LocalMeshPayload::decode(&bytes[..bytes.len() / 2]).is_err());
        assert!(LocalMeshPayload::decode(&u32::MAX.to_le_bytes()).is_err());
    }

    #[test]
    fn compact_mesh_keeps_indices_wider_than_sixteen_bits() {
        let mesh = LocalMeshPayload {
            positions: vec![[0.0; 3]; 65_537], indices: vec![0, 65_535, 65_536],
            ..Default::default()
        };
        let data = mesh.encode().unwrap();
        assert_eq!(LocalMeshPayload::decode(&data).unwrap(), mesh);
    }

    #[test]
    fn compact_mesh_rejects_invalid_geometry_and_materials() {
        let mut mesh = sample();
        mesh.indices[1] = 4;
        assert!(mesh.encode().is_err());
        let mut mesh = sample();
        mesh.normals.pop();
        assert!(mesh.encode().is_err());
        let mut mesh = sample();
        mesh.triangle_materials[0] = 2;
        assert!(mesh.encode().is_err());
        let mut mesh = sample();
        mesh.materials[0].texture.as_mut().unwrap().data.pop();
        assert!(mesh.encode().is_err());
        let mut mesh = sample();
        mesh.positions[0][0] = f32::NAN;
        assert!(mesh.encode().is_err());
    }

    #[test]
    fn chunks_can_arrive_interleaved_reversed_and_repeated() {
        let mesh = sample();
        let mut rx = MeshReassembler::default();
        for size in [1, 13, 4096] {
            let parts = chunk_mesh(7, &mesh, size).unwrap();
            for msg in parts.iter().skip(1).rev() {
                assert!(matches!(msg, XrServerMsg::MeshChunk { data, .. } if data.len() <= size));
                assert_eq!(rx.push(msg).unwrap(), None);
                assert_eq!(rx.push(msg).unwrap(), None);
            }
            let other = chunk_mesh(12, &mesh, 11).unwrap();
            assert_eq!(rx.push(&other[0]).unwrap(), None);
            let (id, whole) = rx.push(&parts[0]).unwrap().unwrap();
            assert_eq!(id, 7);
            assert_eq!(whole.encode().unwrap(), mesh.encode().unwrap());
            assert!(rx.used > 0);
            rx.push(&XrServerMsg::MeshDrop { mesh_ids: vec![12] }).unwrap();
            assert_eq!(rx.used, 0);
        }
    }

    #[test]
    fn broken_chunks_and_disconnect_release_the_budget() {
        let mesh = sample();
        assert!(chunk_mesh(4, &mesh, 0).is_err());
        let mut parts = chunk_mesh(4, &mesh, 17).unwrap();
        let mut rx = MeshReassembler::new(1);
        assert!(rx.push(&parts[0]).is_err());
        let mut rx = MeshReassembler::default();
        rx.push(&parts[0]).unwrap();
        rx.clear();
        assert_eq!(rx.used, 0);
        rx.push(&parts[0]).unwrap();
        let XrServerMsg::MeshChunk { data, .. } = &mut parts[0] else { unreachable!() };
        data[0] ^= 1;
        assert!(rx.push(&parts[0]).is_err());
        assert_eq!(rx.used, 0);
        let invalid = XrServerMsg::MeshChunk { mesh_id: 5, part: 0, parts: u32::MAX, total_bytes: 1, data: vec![1] };
        assert!(rx.push(&invalid).is_err());
        assert_eq!(rx.used, 0);
    }
}
