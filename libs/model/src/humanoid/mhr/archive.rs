// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! FMR1 is a gzip member containing an aligned JSON directory and little-endian
//! typed arrays. Validate all sparse indices and runs before evaluating any row.
#![forbid(unsafe_code)]

use super::{shape::Anatomy, Archive, Basis, Binding, JointDef, Landmarks, Sparse,
    CORRECTIVES, EXPRESSION, FEATURES, IDENTITY, JOINTS, PARAMETERS};
use crate::json::{self, Value};
use crate::transform::{quat_normalize, Transform};
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};

const TABLE: Error = Error::Corrupt("invalid FMR1 array table");
const TOPOLOGY: Error = Error::Corrupt("unexpected MHR v1.2.2 topology");
const PACKED: Error = Error::Corrupt("invalid MHR quantized basis");
const SPARSE: Error = Error::Corrupt("invalid MHR sparse matrix");
const RIG: Error = Error::Corrupt("invalid MHR skeleton");
const SKIN: Error = Error::Corrupt("invalid MHR skin influences");

#[derive(Clone, Copy)]
struct Array<'a> {
    kind: &'a str,
    bytes: &'a [u8],
    width: usize,
}

struct Arrays<'a>(BTreeMap<&'a str, Array<'a>>);

impl<'a> Arrays<'a> {
    fn new(header: &'a Value, payload: &'a [u8]) -> Result<Self> {
        let Some(Value::Obj(entries)) = header.get("arrays") else { return Err(TABLE); };
        let number = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or(TABLE);
        let mut arrays = BTreeMap::new();
        let mut spans = Vec::new();
        for (name, entry) in entries {
            let Some([Value::Str(kind), offset, count]) = entry.as_arr() else { return Err(TABLE); };
            let width = match kind.as_str() {
                "u8" => 1,
                "u16" | "i16" => 2,
                "u32" | "f32" => 4,
                _ => return Err(TABLE),
            };
            let start = number(offset)?;
            let len = number(count)?.checked_mul(width).ok_or(TABLE)?;
            let end = start.checked_add(len).ok_or(TABLE)?;
            if start % width != 0 { return Err(TABLE); }
            let bytes = payload.get(start..end).ok_or(TABLE)?;
            if len != 0 { spans.push((start, end)); }
            arrays.insert(name.as_str(), Array { kind, bytes, width });
        }
        spans.sort_unstable();
        if spans.windows(2).any(|s| s[0].1 > s[1].0) { return Err(TABLE); }
        Ok(Self(arrays))
    }

    fn array(&self, name: &str) -> Result<Array<'a>> {
        self.0.get(name).copied().ok_or(Error::Corrupt("missing FMR1 array"))
    }

    fn floats(&self, name: &str) -> Result<Vec<f32>> {
        let a = self.array(name)?;
        if a.kind != "f32" { return Err(TABLE); }
        let mut values = Vec::with_capacity(a.bytes.len() / 4);
        for b in a.bytes.chunks_exact(4) {
            let x = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            if !x.is_finite() { return Err(Error::Corrupt("non-finite MHR value")); }
            values.push(x);
        }
        Ok(values)
    }

    fn shorts(&self, name: &str) -> Result<Vec<i16>> {
        let a = self.array(name)?;
        if a.kind != "i16" { return Err(TABLE); }
        Ok(a.bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
    }

    fn integers(&self, name: &str) -> Result<impl ExactSizeIterator<Item = i64> + 'a> {
        let a = self.array(name)?;
        if a.kind == "f32" { return Err(TABLE); }
        Ok(a.bytes.chunks_exact(a.width).map(move |b| match a.kind {
            "u8" => b[0] as i64,
            "u16" => u16::from_le_bytes([b[0], b[1]]) as i64,
            "i16" => i16::from_le_bytes([b[0], b[1]]) as i64,
            _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
        }))
    }

    fn indices<T: TryFrom<i64>>(&self, name: &str) -> Result<Vec<T>> {
        let indices = self.integers(name)?;
        let mut values = Vec::with_capacity(indices.len());
        for i in indices {
            values.push(T::try_from(i).map_err(|_| TABLE)?);
        }
        Ok(values)
    }

    fn sparse(&self, key: &str, rows: usize, columns: usize) -> Result<Sparse> {
        let row: Vec<u16> = self.indices(&format!("{key}Row"))?;
        let col: Vec<u16> = self.indices(&format!("{key}Col"))?;
        let values = self.floats(&format!("{key}Data"))?;
        if row.len() != values.len() || col.len() != values.len() { return Err(SPARSE); }
        let mut entries = Vec::with_capacity(row.len());
        for ((r, c), v) in row.into_iter().zip(col).zip(values) {
            if r as usize >= rows || c as usize >= columns { return Err(SPARSE); }
            entries.push((r, c, v));
        }
        Ok(Sparse(entries))
    }

    fn basis(&self, key: &str, rows: usize, coords: usize) -> Result<Basis> {
        let scales = self.floats(&format!("{key}Scales"))?;
        let offsets: Vec<u32> = self.indices(&format!("{key}Offsets"))?;
        let ranges: Vec<u32> = self.indices(&format!("{key}Ranges"))?;
        let values = self.shorts(&format!("{key}Data"))?;
        if scales.len() != rows || offsets.len() != rows + 1
            || offsets[0] != 0 || offsets[rows] as usize != ranges.len() {
            return Err(PACKED);
        }
        let mut starts = Vec::with_capacity(rows);
        let mut cursor = 0usize;
        for pair in offsets.windows(2) {
            starts.push(cursor);
            let runs = ranges.get(pair[0] as usize..pair[1] as usize).ok_or(PACKED)?;
            if runs.len() % 2 != 0 { return Err(PACKED); }
            for run in runs.chunks_exact(2) {
                if run[1] as usize > coords { return Err(PACKED); }
                let length = run[1].checked_sub(run[0]).ok_or(PACKED)?;
                cursor = cursor.checked_add(length as usize).ok_or(PACKED)?;
            }
        }
        if cursor != values.len() { return Err(PACKED); }
        Ok(Basis { scales, offsets, ranges, starts, values })
    }

    fn joints(&self, names: Vec<String>) -> Result<Vec<JointDef>> {
        let parents = self.shorts("parents")?;
        let offsets = rows::<_, 3>(&self.floats("offset")?, JOINTS)?;
        let rotations = rows::<_, 4>(&self.floats("preRot")?, JOINTS)?;
        let inverse = rows::<_, 8>(&self.floats("inverse")?, JOINTS)?;
        if parents.len() != JOINTS || parents[0] != -1 { return Err(RIG); }
        let mut joints = Vec::with_capacity(JOINTS);
        for (i, name) in names.into_iter().enumerate() {
            let parent = if i == 0 { None } else {
                let p = parents[i] as usize;
                if p >= i { return Err(RIG); }
                Some(p)
            };
            let [x, y, z, a, b, c, d, s] = inverse[i].map(f64::from);
            if s <= 0. { return Err(RIG); }
            joints.push(JointDef {
                name, parent, offset: offsets[i].map(f64::from),
                pre_rotation: quat_normalize(rotations[i].map(f64::from))?,
                inverse: Transform {
                    translation: [x, y, z],
                    rotation: quat_normalize([a, b, c, d])?,
                    scale: [s; 3],
                },
            });
        }
        Ok(joints)
    }

    fn bindings(&self, count: usize) -> Result<Vec<Binding>> {
        let mut ids = self.integers("jointIds")?;
        let weights = self.floats("weights")?;
        if ids.len() != count * 8 || weights.len() != ids.len() { return Err(TOPOLOGY); }
        let mut bindings = Vec::with_capacity(count);
        for w in weights.chunks_exact(8) {
            if w[0] <= 1e-5 || !w.iter().any(|&v| v > 1e-4) { return Err(SKIN); }
            let mut joints = [0; 8];
            for (slot, &weight) in joints.iter_mut().zip(w) {
                let id = ids.next().ok_or(TOPOLOGY)?;
                // Zero-weight slots are padding and may contain a sentinel.
                if weight == 0. { continue; }
                if !(0. ..=1.).contains(&weight) || !(0..JOINTS as i64).contains(&id) { return Err(SKIN); }
                *slot = id as u8;
            }
            bindings.push(Binding { joints, weights: std::array::from_fn(|i| w[i]) });
        }
        Ok(bindings)
    }
}

fn rows<T: Copy, const N: usize>(values: &[T], count: usize) -> Result<Vec<[T; N]>> {
    if values.len() != count * N { return Err(TOPOLOGY); }
    Ok(values.chunks_exact(N).map(|a| std::array::from_fn(|i| a[i])).collect())
}

fn names(header: &Value, key: &str, count: usize) -> Result<Vec<String>> {
    let list = header.get(key).and_then(Value::as_arr).ok_or(RIG)?;
    if list.len() != count { return Err(RIG); }
    let mut seen = BTreeSet::new();
    list.iter().map(|value| {
        let name = value.as_str().ok_or(RIG)?;
        if name.is_empty() || name.chars().any(char::is_control) || !seen.insert(name) { return Err(RIG); }
        Ok(name.to_string())
    }).collect()
}

impl Archive {
    /// Read the optional, locally supplied MHR v1.2.2 LOD0 archive. The
    /// workspace inflater validates the gzip checksum and uncompressed size.
    pub fn from_gzip(bytes: &[u8]) -> Result<Self> {
        Self::read_gzip(bytes, 73_639, 147_274)
    }

    pub(super) fn read_gzip(bytes: &[u8], vertex_count: usize, triangle_count: usize) -> Result<Self> {
        let decoded = makepad_fast_inflate::gzip_decompress_vec(bytes)
            .map_err(|_| Error::Corrupt("invalid MHR gzip stream"))?;
        if decoded.get(..4) != Some(b"FMR1") { return Err(Error::Corrupt("invalid MHR magic")); }
        let size = decoded.get(4..8).ok_or(TABLE)?;
        let size = u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as usize;
        if size > 1_000_000 || size % 4 != 0 || 8 + size >= decoded.len() { return Err(TABLE); }
        let header = json::parse(&decoded[8..8 + size]).map_err(|_| TABLE)?;
        if header.get("format").and_then(Value::as_u64) != Some(1) {
            return Err(Error::Corrupt("unsupported FMR1 version"));
        }
        let a = Arrays::new(&header, &decoded[8 + size..])?;
        let joints = a.joints(names(&header, "jointNames", JOINTS)?)?;
        let parameter_names = names(&header, "parameterNames", PARAMETERS)?;
        let parameters = a.sparse("param", JOINTS * 7, PARAMETERS)?;
        let network = a.sparse("nn", CORRECTIVES, FEATURES)?;
        let base = rows::<_, 3>(&a.floats("base")?, vertex_count)?;
        let bindings = a.bindings(vertex_count)?;
        let base_index = a.indices::<u32>("baseIndex")?;
        let wedges = rows::<_, 3>(&a.indices::<u32>("indices")?, triangle_count)?;
        let uv = rows::<_, 2>(&a.floats("uv")?, base_index.len())?.into_iter()
            .map(|pair| pair.map(f64::from)).collect();
        if base_index.iter().any(|&v| v as usize >= vertex_count)
            || wedges.iter().flatten().any(|&v| v as usize >= base_index.len()) {
            return Err(TOPOLOGY);
        }
        let triangles: Vec<_> = wedges.iter().map(|t| t.map(|i| base_index[i as usize])).collect();
        if triangles.iter().any(|[a, b, c]| a == b || a == c || b == c) { return Err(TOPOLOGY); }
        let shapes = a.basis("shapes", IDENTITY + EXPRESSION, vertex_count * 3)?;
        let pose = a.basis("pose", CORRECTIVES, vertex_count * 3)?;
        drop(a);
        drop(decoded);
        let anatomy = Anatomy::new(&base, &bindings, &triangles);
        let landmarks = Landmarks::new(&base);
        Ok(Archive { joints, parameter_names, parameters, network, shapes, pose,
            base, bindings, triangles, wedges, uv, anatomy, landmarks })
    }
}
