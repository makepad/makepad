#![forbid(unsafe_code)]

//! Fail-closed pure-Rust TensorFlow Lite v3 (`TFL3`) FlatBuffer binary reader.
//!
//! Every table, vtable, vector, string, scalar, union tag, buffer slice, and tensor
//! element count is strictly bounds-checked with checked arithmetic and a cumulative
//! decoded-metadata budget (preventing DAG aliasing OOM bombs).

pub mod schema;
pub use schema::*;

use super::MusicCoCaError;
use std::collections::HashSet;
use std::sync::Arc;

const MAX_SUBGRAPHS: usize = 64;
const MAX_OPERATORS_PER_SUBGRAPH: usize = 65_536;
const MAX_TENSORS_PER_SUBGRAPH: usize = 65_536;
const MAX_OPCODES: usize = 4_096;
const MAX_BUFFERS: usize = 65_536;
const MAX_SIGNATURES: usize = 64;
const MAX_TENSOR_RANK: usize = 8;
const MAX_TENSOR_ELEMENTS: usize = 64 * 1024 * 1024;
const MAX_IO_PER_OP: usize = 256;
const MAX_TABLES_TOTAL: usize = 262_144;
const MAX_DECODED_META_CAP: u64 = 128 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct TfliteModel {
    backing: Arc<[u8]>,
    pub version: u32,
    pub description: String,
    pub operator_codes: Vec<OperatorCode>,
    pub buffers: Vec<BufferRange>,
    pub subgraphs: Vec<SubGraphDesc>,
    pub signature_defs: Vec<SignatureDef>,
}

impl TfliteModel {
    pub fn parse(bytes: Arc<[u8]>) -> Result<Self, MusicCoCaError> {
        let fb = FbReader::new(&bytes)?;
        let mut budget = ParseBudget::for_file_len(bytes.len());
        let root_pos = fb.read_uoffset_at_zero()?;
        let root = fb.table(root_pos, &mut budget)?;

        let version = root.u32_field(0)?.unwrap_or(0);
        if version != TFLITE_SCHEMA_VERSION {
            return Err(mal(format!(
                "unsupported TFLite schema version {version}, expected {TFLITE_SCHEMA_VERSION}"
            )));
        }
        let description = root.string_field(3, &mut budget)?.unwrap_or("").to_owned();
        let operator_codes = parse_operator_codes(&root, &mut budget)?;
        let buffers = parse_buffers(&root, bytes.len(), &mut budget)?;
        let subgraphs = parse_subgraphs(&root, operator_codes.len(), buffers.len(), &mut budget)?;
        let signature_defs = parse_signature_defs(&root, &subgraphs, &mut budget)?;
        if subgraphs.is_empty() {
            return Err(mal("TFLite model has no subgraphs"));
        }
        Ok(Self {
            backing: bytes,
            version,
            description,
            operator_codes,
            buffers,
            subgraphs,
            signature_defs,
        })
    }

    pub fn buffer_bytes(&self, buffer_index: usize) -> Result<&[u8], MusicCoCaError> {
        let range = *self.buffers.get(buffer_index).ok_or_else(|| {
            mal(format!("buffer index {buffer_index} out of range ({})", self.buffers.len()))
        })?;
        match range {
            BufferRange::Empty => Ok(&[]),
            BufferRange::Slice { start, end } => self
                .backing
                .get(start..end)
                .ok_or_else(|| mal("buffer range out of backing bounds")),
        }
    }

    pub fn find_signature(&self, key: &str) -> Option<&SignatureDef> {
        self.signature_defs.iter().find(|s| s.signature_key == key)
    }
}

fn mal(msg: impl Into<String>) -> MusicCoCaError {
    MusicCoCaError::MalformedFlatBuffer(msg.into())
}

// ---------------------------------------------------------------------------
// Cumulative anti-amplification budget & checked FlatBuffer cursor
// ---------------------------------------------------------------------------

struct ParseBudget {
    tables_left: usize,
    bytes_left: u64,
}

impl ParseBudget {
    fn for_file_len(file_len: usize) -> Self {
        let bytes_left = (file_len as u64)
            .saturating_mul(16)
            .clamp(256 * 1024, MAX_DECODED_META_CAP);
        Self { tables_left: MAX_TABLES_TOTAL, bytes_left }
    }

    fn take_table(&mut self) -> Result<(), MusicCoCaError> {
        self.tables_left = self
            .tables_left
            .checked_sub(1)
            .ok_or_else(|| mal("FlatBuffer decoded table budget exceeded (aliasing DoS)"))?;
        self.take_bytes(32)
    }

    fn take_bytes(&mut self, bytes: u64) -> Result<(), MusicCoCaError> {
        self.bytes_left = self
            .bytes_left
            .checked_sub(bytes)
            .ok_or_else(|| mal("FlatBuffer decoded metadata budget exceeded (aliasing DoS)"))?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct FbReader<'a> {
    buf: &'a [u8],
}

#[derive(Clone, Copy)]
struct FbTable<'a> {
    fb: FbReader<'a>,
    table_pos: usize,
    table_len: usize,
    vtable_pos: usize,
    vtable_len: usize,
}

impl<'a> FbReader<'a> {
    fn new(buf: &'a [u8]) -> Result<Self, MusicCoCaError> {
        if buf.len() < 8 {
            return Err(mal(format!("file too short ({} bytes, need >= 8)", buf.len())));
        }
        if &buf[4..8] != TFLITE_FILE_IDENTIFIER {
            return Err(mal(format!(
                "invalid TFLite file identifier {:?}, expected {:?}",
                &buf[4..8],
                TFLITE_FILE_IDENTIFIER
            )));
        }
        Ok(Self { buf })
    }

    fn slice(&self, start: usize, len: usize) -> Result<&'a [u8], MusicCoCaError> {
        let end = start.checked_add(len).ok_or_else(|| mal("slice offset overflow"))?;
        self.buf
            .get(start..end)
            .ok_or_else(|| mal(format!("out-of-bounds read [{start}..{end}) in {} bytes", self.buf.len())))
    }

    fn read_u8(&self, pos: usize) -> Result<u8, MusicCoCaError> {
        Ok(self.slice(pos, 1)?[0])
    }
    fn read_i8(&self, pos: usize) -> Result<i8, MusicCoCaError> {
        Ok(self.read_u8(pos)? as i8)
    }
    fn read_u16(&self, pos: usize) -> Result<u16, MusicCoCaError> {
        let b = self.slice(pos, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn read_u32(&self, pos: usize) -> Result<u32, MusicCoCaError> {
        let b = self.slice(pos, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn read_i32(&self, pos: usize) -> Result<i32, MusicCoCaError> {
        let b = self.slice(pos, 4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn read_u64(&self, pos: usize) -> Result<u64, MusicCoCaError> {
        let b = self.slice(pos, 8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }
    fn read_i64(&self, pos: usize) -> Result<i64, MusicCoCaError> {
        let b = self.slice(pos, 8)?;
        Ok(i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }
    fn read_f32(&self, pos: usize) -> Result<f32, MusicCoCaError> {
        let b = self.slice(pos, 4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_uoffset_at_zero(&self) -> Result<usize, MusicCoCaError> {
        let off = self.read_u32(0)? as usize;
        if off < 8 || off >= self.buf.len() || off % 4 != 0 {
            return Err(mal(format!("invalid root table offset {off}")));
        }
        Ok(off)
    }

    fn read_uoffset(&self, field_pos: usize) -> Result<usize, MusicCoCaError> {
        if field_pos % 4 != 0 {
            return Err(mal(format!("unaligned uoffset at {field_pos}")));
        }
        let rel = self.read_u32(field_pos)? as usize;
        if rel < 4 {
            return Err(mal(format!("uoffset {rel} at {field_pos} must be >= 4")));
        }
        let target = field_pos.checked_add(rel).ok_or_else(|| mal("uoffset target overflow"))?;
        if target >= self.buf.len() {
            return Err(mal(format!("uoffset target {target} out of bounds")));
        }
        Ok(target)
    }

    fn table(&self, table_pos: usize, budget: &mut ParseBudget) -> Result<FbTable<'a>, MusicCoCaError> {
        budget.take_table()?;
        if table_pos < 8 || table_pos % 4 != 0 {
            return Err(mal(format!("invalid or unaligned table at {table_pos}")));
        }
        let soff = self.read_i32(table_pos)?;
        if soff == 0 {
            return Err(mal(format!("zero vtable soffset at table {table_pos}")));
        }
        let vtable_i64 = (table_pos as i64)
            .checked_sub(i64::from(soff))
            .ok_or_else(|| mal("vtable address underflow"))?;
        if vtable_i64 < 8 {
            return Err(mal(format!("vtable address {vtable_i64} overlaps file header")));
        }
        let vtable_pos = usize::try_from(vtable_i64).map_err(|_| mal("vtable address overflow"))?;
        if vtable_pos % 2 != 0 {
            return Err(mal(format!("unaligned vtable at {vtable_pos}")));
        }
        let vtable_len = usize::from(self.read_u16(vtable_pos)?);
        let table_len = usize::from(self.read_u16(vtable_pos + 2)?);
        if vtable_len < 4 || vtable_len % 2 != 0 || table_len < 4 {
            return Err(mal(format!("invalid vtable/table length ({vtable_len}/{table_len})")));
        }
        let vtable_end = vtable_pos.checked_add(vtable_len).ok_or_else(|| mal("vtable end overflow"))?;
        let table_end = table_pos.checked_add(table_len).ok_or_else(|| mal("table end overflow"))?;
        if vtable_end > self.buf.len() || table_end > self.buf.len() {
            return Err(mal("table or vtable extends past file"));
        }
        if table_pos < vtable_end && vtable_pos < table_end {
            return Err(mal("overlapping table and vtable"));
        }
        Ok(FbTable { fb: *self, table_pos, table_len, vtable_pos, vtable_len })
    }

    fn vector_header(
        &self,
        vec_pos: usize,
        elem_size: usize,
        elem_align: usize,
        max_len: usize,
    ) -> Result<(usize, usize), MusicCoCaError> {
        if vec_pos < 8 || vec_pos % 4 != 0 {
            return Err(mal(format!("invalid or unaligned vector header at {vec_pos}")));
        }
        let len = self.read_u32(vec_pos)? as usize;
        if len > max_len {
            return Err(mal(format!("vector length {len} exceeds bound {max_len}")));
        }
        let data_pos = vec_pos.checked_add(4).ok_or_else(|| mal("vector data start overflow"))?;
        if elem_align > 1 && len > 0 && data_pos % elem_align != 0 {
            return Err(mal(format!("vector data at {data_pos} not aligned to {elem_align}")));
        }
        let byte_len = len.checked_mul(elem_size).ok_or_else(|| mal("vector byte length overflow"))?;
        let end = data_pos.checked_add(byte_len).ok_or_else(|| mal("vector end overflow"))?;
        if end > self.buf.len() {
            return Err(mal(format!("vector [{data_pos}..{end}) out of bounds")));
        }
        Ok((data_pos, len))
    }

    fn string(&self, str_pos: usize, budget: &mut ParseBudget) -> Result<&'a str, MusicCoCaError> {
        let (data_pos, len) = self.vector_header(str_pos, 1, 1, 16 * 1024)?;
        budget.take_bytes(len as u64)?;
        let bytes = self.slice(data_pos, len)?;
        let nul_pos = data_pos.checked_add(len).ok_or_else(|| mal("string terminator overflow"))?;
        if self.buf.get(nul_pos) != Some(&0u8) {
            return Err(mal(format!("FlatBuffer string at {str_pos} missing NUL terminator")));
        }
        std::str::from_utf8(bytes).map_err(|e| mal(format!("invalid UTF-8 string at {str_pos}: {e}")))
    }
}

impl<'a> FbTable<'a> {
    fn field_pos(&self, slot: usize, size: usize, align: usize) -> Result<Option<usize>, MusicCoCaError> {
        let entry_rel = 4usize
            .checked_add(slot.checked_mul(2).ok_or_else(|| mal("vtable slot overflow"))?)
            .ok_or_else(|| mal("vtable entry overflow"))?;
        if entry_rel + 2 > self.vtable_len {
            return Ok(None);
        }
        let field_off = usize::from(self.fb.read_u16(self.vtable_pos + entry_rel)?);
        if field_off == 0 {
            return Ok(None);
        }
        if field_off < 4 {
            return Err(mal(format!("slot {slot} offset {field_off} aliases table soffset")));
        }
        let field_end = field_off.checked_add(size).ok_or_else(|| mal("field end overflow"))?;
        if field_end > self.table_len {
            return Err(mal(format!("slot {slot} span exceeds table length")));
        }
        let abs = self.table_pos + field_off;
        if align > 1 && abs % align != 0 {
            return Err(mal(format!("slot {slot} at {abs} not aligned to {align}")));
        }
        Ok(Some(abs))
    }

    fn bool_field(&self, slot: usize) -> Result<Option<bool>, MusicCoCaError> {
        match self.field_pos(slot, 1, 1)? {
            None => Ok(None),
            Some(pos) => match self.fb.read_u8(pos)? {
                0 => Ok(Some(false)),
                1 => Ok(Some(true)),
                other => Err(mal(format!("invalid bool byte {other} at slot {slot}"))),
            },
        }
    }
    fn u8_field(&self, slot: usize) -> Result<Option<u8>, MusicCoCaError> {
        self.field_pos(slot, 1, 1)?.map(|p| self.fb.read_u8(p)).transpose()
    }
    fn i8_field(&self, slot: usize) -> Result<Option<i8>, MusicCoCaError> {
        self.field_pos(slot, 1, 1)?.map(|p| self.fb.read_i8(p)).transpose()
    }
    fn u32_field(&self, slot: usize) -> Result<Option<u32>, MusicCoCaError> {
        self.field_pos(slot, 4, 4)?.map(|p| self.fb.read_u32(p)).transpose()
    }
    fn i32_field(&self, slot: usize) -> Result<Option<i32>, MusicCoCaError> {
        self.field_pos(slot, 4, 4)?.map(|p| self.fb.read_i32(p)).transpose()
    }
    fn u64_field(&self, slot: usize) -> Result<Option<u64>, MusicCoCaError> {
        self.field_pos(slot, 8, 8)?.map(|p| self.fb.read_u64(p)).transpose()
    }
    fn f32_field(&self, slot: usize) -> Result<Option<f32>, MusicCoCaError> {
        self.field_pos(slot, 4, 4)?.map(|p| self.fb.read_f32(p)).transpose()
    }
    fn table_field(&self, slot: usize, budget: &mut ParseBudget) -> Result<Option<FbTable<'a>>, MusicCoCaError> {
        match self.field_pos(slot, 4, 4)? {
            None => Ok(None),
            Some(pos) => Ok(Some(self.fb.table(self.fb.read_uoffset(pos)?, budget)?)),
        }
    }
    fn string_field(&self, slot: usize, budget: &mut ParseBudget) -> Result<Option<&'a str>, MusicCoCaError> {
        match self.field_pos(slot, 4, 4)? {
            None => Ok(None),
            Some(pos) => Ok(Some(self.fb.string(self.fb.read_uoffset(pos)?, budget)?)),
        }
    }
    fn table_vec_field(
        &self,
        slot: usize,
        max_len: usize,
        budget: &mut ParseBudget,
    ) -> Result<Vec<FbTable<'a>>, MusicCoCaError> {
        let Some(pos) = self.field_pos(slot, 4, 4)? else { return Ok(Vec::new()); };
        let (data_pos, len) = self.fb.vector_header(self.fb.read_uoffset(pos)?, 4, 4, max_len)?;
        budget.take_bytes((len as u64).saturating_mul(4))?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(self.fb.table(self.fb.read_uoffset(data_pos + i * 4)?, budget)?);
        }
        Ok(out)
    }
    fn i32_vec_field(
        &self,
        slot: usize,
        max_len: usize,
        budget: &mut ParseBudget,
    ) -> Result<Vec<i32>, MusicCoCaError> {
        let Some(pos) = self.field_pos(slot, 4, 4)? else { return Ok(Vec::new()); };
        let (data_pos, len) = self.fb.vector_header(self.fb.read_uoffset(pos)?, 4, 4, max_len)?;
        budget.take_bytes((len as u64).saturating_mul(4))?;
        (0..len).map(|i| self.fb.read_i32(data_pos + i * 4)).collect()
    }
    fn i64_vec_field(
        &self,
        slot: usize,
        max_len: usize,
        budget: &mut ParseBudget,
    ) -> Result<Vec<i64>, MusicCoCaError> {
        let Some(pos) = self.field_pos(slot, 4, 4)? else { return Ok(Vec::new()); };
        let (data_pos, len) = self.fb.vector_header(self.fb.read_uoffset(pos)?, 8, 8, max_len)?;
        budget.take_bytes((len as u64).saturating_mul(8))?;
        (0..len).map(|i| self.fb.read_i64(data_pos + i * 8)).collect()
    }
    fn f32_vec_field(
        &self,
        slot: usize,
        max_len: usize,
        budget: &mut ParseBudget,
    ) -> Result<Vec<f32>, MusicCoCaError> {
        let Some(pos) = self.field_pos(slot, 4, 4)? else { return Ok(Vec::new()); };
        let (data_pos, len) = self.fb.vector_header(self.fb.read_uoffset(pos)?, 4, 4, max_len)?;
        budget.take_bytes((len as u64).saturating_mul(4))?;
        (0..len).map(|i| self.fb.read_f32(data_pos + i * 4)).collect()
    }
    fn byte_vec_span(&self, slot: usize) -> Result<Option<(usize, usize)>, MusicCoCaError> {
        let Some(pos) = self.field_pos(slot, 4, 4)? else { return Ok(None); };
        let (data_pos, len) = self.fb.vector_header(self.fb.read_uoffset(pos)?, 1, 1, self.fb.buf.len())?;
        Ok(Some((data_pos, data_pos + len)))
    }
    fn bool_vec_nonempty(&self, slot: usize) -> Result<bool, MusicCoCaError> {
        let Some(pos) = self.field_pos(slot, 4, 4)? else { return Ok(false); };
        let (_, len) = self.fb.vector_header(self.fb.read_uoffset(pos)?, 1, 1, MAX_IO_PER_OP)?;
        Ok(len > 0)
    }
}

// ---------------------------------------------------------------------------
// Schema table parsers
// ---------------------------------------------------------------------------

fn parse_operator_codes(root: &FbTable<'_>, budget: &mut ParseBudget) -> Result<Vec<OperatorCode>, MusicCoCaError> {
    let mut out = Vec::new();
    for t in root.table_vec_field(1, MAX_OPCODES, budget)? {
        let dep = t.i8_field(0)?.unwrap_or(0);
        let ext = t.i32_field(3)?.unwrap_or(0);
        if dep < 0 || ext < 0 {
            return Err(mal("negative builtin_code"));
        }
        out.push(OperatorCode {
            builtin_code: BuiltinOperator::from_code(ext.max(i32::from(dep))),
            custom_code: t.string_field(1, budget)?.map(str::to_owned),
            version: t.i32_field(2)?.unwrap_or(1),
        });
    }
    Ok(out)
}

fn parse_buffers(root: &FbTable<'_>, file_len: usize, budget: &mut ParseBudget) -> Result<Vec<BufferRange>, MusicCoCaError> {
    let tables = root.table_vec_field(4, MAX_BUFFERS, budget)?;
    if tables.is_empty() {
        return Err(mal("TFLite model has no buffers (buffer 0 sentinel required)"));
    }
    let mut out = Vec::with_capacity(tables.len());
    for (idx, t) in tables.into_iter().enumerate() {
        let inline = t.byte_vec_span(0)?;
        let ext_offset = t.u64_field(1)?.unwrap_or(0);
        let ext_size = t.u64_field(2)?.unwrap_or(0);
        if let Some((start, end)) = inline {
            if ext_offset > 1 || ext_size > 0 {
                return Err(mal(format!("buffer {idx} declares both inline and external data")));
            }
            out.push(if start == end { BufferRange::Empty } else { BufferRange::Slice { start, end } });
        } else if ext_offset > 1 || ext_size > 0 {
            if ext_offset < 8 {
                return Err(mal(format!("buffer {idx} external offset {ext_offset} overlaps header")));
            }
            let end_u64 = ext_offset.checked_add(ext_size).ok_or_else(|| mal("buffer range overflow"))?;
            if end_u64 > file_len as u64 {
                return Err(mal(format!("buffer {idx} external range exceeds file length {file_len}")));
            }
            let start = usize::try_from(ext_offset).map_err(|_| mal("buffer offset overflow"))?;
            let end = usize::try_from(end_u64).map_err(|_| mal("buffer end overflow"))?;
            out.push(if start == end { BufferRange::Empty } else { BufferRange::Slice { start, end } });
        } else {
            out.push(BufferRange::Empty);
        }
    }
    if out[0] != BufferRange::Empty {
        return Err(mal("buffer 0 sentinel must be empty"));
    }
    Ok(out)
}

fn parse_subgraphs(
    root: &FbTable<'_>,
    num_opcodes: usize,
    num_buffers: usize,
    budget: &mut ParseBudget,
) -> Result<Vec<SubGraphDesc>, MusicCoCaError> {
    let mut out = Vec::new();
    for sg in root.table_vec_field(2, MAX_SUBGRAPHS, budget)? {
        let mut tensors = Vec::new();
        for (ti, tt) in sg.table_vec_field(0, MAX_TENSORS_PER_SUBGRAPH, budget)?.into_iter().enumerate() {
            tensors.push(parse_tensor(&tt, ti, num_buffers, budget)?);
        }
        let n = tensors.len();
        let inputs = parse_tensor_indices(&sg.i32_vec_field(1, MAX_TENSORS_PER_SUBGRAPH, budget)?, n, "subgraph input")?;
        let outputs = parse_tensor_indices(&sg.i32_vec_field(2, MAX_TENSORS_PER_SUBGRAPH, budget)?, n, "subgraph output")?;
        let mut operators = Vec::new();
        for (oi, ot) in sg.table_vec_field(3, MAX_OPERATORS_PER_SUBGRAPH, budget)?.into_iter().enumerate() {
            operators.push(parse_operator(&ot, oi, num_opcodes, n, budget)?);
        }
        out.push(SubGraphDesc {
            name: sg.string_field(4, budget)?.unwrap_or("").to_owned(),
            tensors,
            inputs,
            outputs,
            operators,
        });
    }
    Ok(out)
}

fn parse_tensor_indices(raw: &[i32], num_tensors: usize, what: &str) -> Result<Vec<usize>, MusicCoCaError> {
    raw.iter()
        .map(|&idx| {
            if idx < 0 || (idx as usize) >= num_tensors {
                Err(mal(format!("{what} tensor index {idx} out of range 0..{num_tensors}")))
            } else {
                Ok(idx as usize)
            }
        })
        .collect()
}

fn parse_tensor(
    t: &FbTable<'_>,
    index: usize,
    num_buffers: usize,
    budget: &mut ParseBudget,
) -> Result<TensorDesc, MusicCoCaError> {
    let raw_shape = t.i32_vec_field(0, MAX_TENSOR_RANK, budget)?;
    let mut shape = Vec::with_capacity(raw_shape.len());
    let mut numel = 1usize;
    for &d in &raw_shape {
        if d < 0 || (d as usize) > MAX_TENSOR_ELEMENTS {
            return Err(mal(format!("tensor {index} has invalid dim {d}")));
        }
        numel = numel
            .checked_mul(d as usize)
            .ok_or_else(|| mal(format!("tensor {index} shape overflows element count")))?;
        if numel > MAX_TENSOR_ELEMENTS {
            return Err(mal(format!("tensor {index} element count {numel} exceeds cap")));
        }
        shape.push(d as usize);
    }
    let shape_signature = t.i32_vec_field(7, MAX_TENSOR_RANK, budget)?;
    if !shape_signature.is_empty() {
        if shape_signature.len() != shape.len() {
            return Err(mal(format!("tensor {index} shape_signature rank mismatch")));
        }
        for (&sd, &cd) in shape_signature.iter().zip(&shape) {
            if sd < -1 {
                return Err(mal(format!("tensor {index} shape_signature has invalid dim {sd}")));
            }
            if sd >= 0 && sd as usize != cd {
                return Err(mal(format!("tensor {index} shape_signature disagrees with shape")));
            }
        }
    }
    let dtype = TensorType::from_i8(t.i8_field(1)?.unwrap_or(0))?;
    let buffer = t.u32_field(2)?.unwrap_or(0) as usize;
    if buffer >= num_buffers {
        return Err(mal(format!("tensor {index} references out-of-range buffer {buffer}")));
    }
    let quantization = match t.table_field(4, budget)? {
        None => None,
        Some(qt) => {
            if qt.u8_field(4)?.unwrap_or(0) != 0 || qt.field_pos(5, 4, 4)?.is_some() {
                return Err(mal(format!("tensor {index} uses unsupported quantization details union")));
            }
            let scale = qt.f32_vec_field(2, MAX_TENSOR_ELEMENTS, budget)?;
            let zero_point = qt.i64_vec_field(3, MAX_TENSOR_ELEMENTS, budget)?;
            let quantized_dimension = qt.i32_field(6)?.unwrap_or(0);
            (!scale.is_empty() || !zero_point.is_empty()).then_some(QuantizationParameters {
                scale,
                zero_point,
                quantized_dimension,
            })
        }
    };
    Ok(TensorDesc {
        shape,
        shape_signature,
        dtype,
        buffer,
        name: t.string_field(3, budget)?.unwrap_or("").to_owned(),
        quantization,
        is_variable: t.bool_field(5)?.unwrap_or(false),
        has_sparsity: t.table_field(6, budget)?.is_some(),
    })
}

fn parse_operator(
    t: &FbTable<'_>,
    op_index: usize,
    num_opcodes: usize,
    num_tensors: usize,
    budget: &mut ParseBudget,
) -> Result<OperatorDesc, MusicCoCaError> {
    let opcode_index = t.u32_field(0)?.unwrap_or(0) as usize;
    if opcode_index >= num_opcodes {
        return Err(mal(format!("operator {op_index} opcode_index {opcode_index} out of range")));
    }
    let inputs = t.i32_vec_field(1, MAX_IO_PER_OP, budget)?;
    if inputs.iter().any(|&i| i < -1 || (i >= 0 && (i as usize) >= num_tensors)) {
        return Err(mal(format!("operator {op_index} input index out of range")));
    }
    let outputs = t.i32_vec_field(2, MAX_IO_PER_OP, budget)?;
    if outputs.iter().any(|&i| i < 0 || (i as usize) >= num_tensors) {
        return Err(mal(format!("operator {op_index} output index out of range")));
    }
    let tag = t.u8_field(3)?.unwrap_or(0);
    let builtin_options = parse_builtin_options(tag, t.table_field(4, budget)?, budget)?;
    let has_custom_options =
        t.byte_vec_span(5)?.is_some() || t.u64_field(9)?.unwrap_or(0) > 0 || t.u64_field(10)?.unwrap_or(0) > 0;
    let opt2_tag = t.u8_field(11)?.unwrap_or(0);
    let has_opt2_table = t.field_pos(12, 4, 4)?.is_some();
    if opt2_tag == 0 && has_opt2_table {
        return Err(mal(format!("operator {op_index} has builtin_options_2 table with tag 0")));
    }
    let has_builtin_options_2 = opt2_tag != 0;
    let has_unsupported_fields =
        t.bool_vec_nonempty(7)? || !t.i32_vec_field(8, MAX_IO_PER_OP, budget)?.is_empty();
    Ok(OperatorDesc {
        opcode_index,
        inputs,
        outputs,
        builtin_options_tag: tag,
        builtin_options,
        has_custom_options,
        has_builtin_options_2,
        has_unsupported_fields,
    })
}

fn parse_builtin_options(
    tag: u8,
    opt: Option<FbTable<'_>>,
    budget: &mut ParseBudget,
) -> Result<BuiltinOptions, MusicCoCaError> {
    if tag == 0 {
        return if opt.is_some() {
            Err(mal("builtin_options table present with NONE union tag"))
        } else {
            Ok(BuiltinOptions::None)
        };
    }
    let Some(t) = opt else {
        return Err(mal(format!("builtin_options_type {tag} missing options table")));
    };
    Ok(match tag {
        1 => BuiltinOptions::Conv2D {
            padding: Padding::from_i8(t.i8_field(0)?.unwrap_or(0))?,
            stride_w: t.i32_field(1)?.unwrap_or(0),
            stride_h: t.i32_field(2)?.unwrap_or(0),
            fused_activation: ActivationFunction::from_i8(t.i8_field(3)?.unwrap_or(0))?,
            dilation_w_factor: t.i32_field(4)?.unwrap_or(1),
            dilation_h_factor: t.i32_field(5)?.unwrap_or(1),
        },
        2 => BuiltinOptions::DepthwiseConv2D {
            padding: Padding::from_i8(t.i8_field(0)?.unwrap_or(0))?,
            stride_w: t.i32_field(1)?.unwrap_or(0),
            stride_h: t.i32_field(2)?.unwrap_or(0),
            depth_multiplier: t.i32_field(3)?.unwrap_or(0),
            fused_activation: ActivationFunction::from_i8(t.i8_field(4)?.unwrap_or(0))?,
            dilation_w_factor: t.i32_field(5)?.unwrap_or(1),
            dilation_h_factor: t.i32_field(6)?.unwrap_or(1),
        },
        5 => BuiltinOptions::Pool2D {
            padding: Padding::from_i8(t.i8_field(0)?.unwrap_or(0))?,
            stride_w: t.i32_field(1)?.unwrap_or(0),
            stride_h: t.i32_field(2)?.unwrap_or(0),
            filter_width: t.i32_field(3)?.unwrap_or(0),
            filter_height: t.i32_field(4)?.unwrap_or(0),
            fused_activation: ActivationFunction::from_i8(t.i8_field(5)?.unwrap_or(0))?,
        },
        8 => BuiltinOptions::FullyConnected {
            fused_activation: ActivationFunction::from_i8(t.i8_field(0)?.unwrap_or(0))?,
            weights_format: t.i8_field(1)?.unwrap_or(0),
            keep_num_dims: t.bool_field(2)?.unwrap_or(false),
            asymmetric_quantize_inputs: t.bool_field(3)?.unwrap_or(false),
        },
        9 => BuiltinOptions::Softmax { beta: t.f32_field(0)?.unwrap_or(0.0) },
        10 => BuiltinOptions::Concatenation {
            axis: t.i32_field(0)?.unwrap_or(0),
            fused_activation: ActivationFunction::from_i8(t.i8_field(1)?.unwrap_or(0))?,
        },
        11 => BuiltinOptions::Add { fused_activation: ActivationFunction::from_i8(t.i8_field(0)?.unwrap_or(0))? },
        12 => BuiltinOptions::L2Norm { fused_activation: ActivationFunction::from_i8(t.i8_field(0)?.unwrap_or(0))? },
        17 => BuiltinOptions::Reshape { new_shape: t.i32_vec_field(0, MAX_TENSOR_RANK, budget)? },
        21 => BuiltinOptions::Mul { fused_activation: ActivationFunction::from_i8(t.i8_field(0)?.unwrap_or(0))? },
        23 => BuiltinOptions::Gather { axis: t.i32_field(0)?.unwrap_or(0), batch_dims: t.i32_field(1)?.unwrap_or(0) },
        27 => BuiltinOptions::Reducer { keep_dims: t.bool_field(0)?.unwrap_or(false) },
        28 => BuiltinOptions::Sub { fused_activation: ActivationFunction::from_i8(t.i8_field(0)?.unwrap_or(0))? },
        29 => BuiltinOptions::Div { fused_activation: ActivationFunction::from_i8(t.i8_field(0)?.unwrap_or(0))? },
        30 => BuiltinOptions::Squeeze { squeeze_dims: t.i32_vec_field(0, MAX_TENSOR_RANK, budget)? },
        32 => BuiltinOptions::StridedSlice {
            begin_mask: t.i32_field(0)?.unwrap_or(0),
            end_mask: t.i32_field(1)?.unwrap_or(0),
            ellipsis_mask: t.i32_field(2)?.unwrap_or(0),
            new_axis_mask: t.i32_field(3)?.unwrap_or(0),
            shrink_axis_mask: t.i32_field(4)?.unwrap_or(0),
            offset: t.bool_field(5)?.unwrap_or(false),
        },
        35 => BuiltinOptions::Split { num_splits: t.i32_field(0)?.unwrap_or(0) },
        37 => BuiltinOptions::Cast {
            in_data_type: t.i8_field(0)?.map(TensorType::from_i8).transpose()?,
            out_data_type: t.i8_field(1)?.map(TensorType::from_i8).transpose()?,
        },
        55 => BuiltinOptions::Shape {
            out_type: t.i8_field(0)?.map(TensorType::from_i8).transpose()?,
        },
        59 => BuiltinOptions::Pack { values_count: t.i32_field(0)?.unwrap_or(0), axis: t.i32_field(1)?.unwrap_or(0) },
        64 => BuiltinOptions::Unpack { num: t.i32_field(0)?.unwrap_or(0), axis: t.i32_field(1)?.unwrap_or(0) },
        79 => BuiltinOptions::SplitV { num_splits: t.i32_field(0)?.unwrap_or(0) },
        101 => BuiltinOptions::BatchMatMul {
            adj_x: t.bool_field(0)?.unwrap_or(false),
            adj_y: t.bool_field(1)?.unwrap_or(false),
            asymmetric_quantize_inputs: t.bool_field(2)?.unwrap_or(false),
        },
        116 => BuiltinOptions::Gelu { approximate: t.bool_field(0)?.unwrap_or(false) },
        // Fieldless options tables in TF 2.18 schema.fbs (including 45 GreaterEqual, 46 LessEqual, 67 ZerosLike):
        22 | 26 | 33 | 38 | 39 | 41 | 42 | 43 | 44 | 45 | 46 | 47 | 48 | 51 | 52 | 53 | 54 | 56
        | 67 | 68 | 73 | 76 | 78 | 89 | 98 | 104 => BuiltinOptions::Empty(tag),
        other => BuiltinOptions::Unsupported(other),
    })
}

fn parse_signature_defs(
    root: &FbTable<'_>,
    subgraphs: &[SubGraphDesc],
    budget: &mut ParseBudget,
) -> Result<Vec<SignatureDef>, MusicCoCaError> {
    let mut out = Vec::new();
    let mut seen_keys = HashSet::new();
    for st in root.table_vec_field(7, MAX_SIGNATURES, budget)? {
        let signature_key = st.string_field(2, budget)?.unwrap_or("").to_owned();
        if signature_key.is_empty() || !seen_keys.insert(signature_key.clone()) {
            return Err(mal(format!("empty or duplicate signature_key '{signature_key}'")));
        }
        let subgraph_index = st.u32_field(4)?.unwrap_or(0) as usize;
        let sg = subgraphs.get(subgraph_index).ok_or_else(|| {
            mal(format!("signature '{signature_key}' references out-of-range subgraph {subgraph_index}"))
        })?;
        let inputs = parse_tensor_maps(
            &st.table_vec_field(0, MAX_IO_PER_OP, budget)?,
            sg.tensors.len(),
            &sg.inputs,
            "signature input",
            budget,
        )?;
        let outputs = parse_tensor_maps(
            &st.table_vec_field(1, MAX_IO_PER_OP, budget)?,
            sg.tensors.len(),
            &sg.outputs,
            "signature output",
            budget,
        )?;
        out.push(SignatureDef { signature_key, subgraph_index, inputs, outputs });
    }
    Ok(out)
}

fn parse_tensor_maps(
    tables: &[FbTable<'_>],
    num_tensors: usize,
    declared_io: &[usize],
    what: &str,
    budget: &mut ParseBudget,
) -> Result<Vec<TensorMapEntry>, MusicCoCaError> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(tables.len());
    for tm in tables {
        let name = tm.string_field(0, budget)?.unwrap_or("").to_owned();
        if name.is_empty() || !seen.insert(name.clone()) {
            return Err(mal(format!("{what} has empty or duplicate name '{name}'")));
        }
        let tensor_index = tm.u32_field(1)?.unwrap_or(0) as usize;
        if tensor_index >= num_tensors {
            return Err(mal(format!("{what} '{name}' tensor_index {tensor_index} out of range")));
        }
        if !declared_io.is_empty() && !declared_io.contains(&tensor_index) {
            return Err(mal(format!(
                "{what} '{name}' tensor_index {tensor_index} is not in subgraph's declared IO list"
            )));
        }
        out.push(TensorMapEntry { name, tensor_index });
    }
    Ok(out)
}
