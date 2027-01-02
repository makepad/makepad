//! Safetensors header/reader. Moved verbatim from libs/mlx/src/core/{model,tensors,util}.rs
//! (the mlx crate's only weight-I/O slice that has real consumers — see /aiarch.md §1).
//! Original type names are kept as the canonical exports so consumer edits are pure
//! import-path swaps (`use makepad_mlx::X` -> `use makepad_ai_loader::X`).
//! The mlx copy stays in place until lane T3 deletes libs/mlx.

use makepad_micro_serde::{DeJson, DeJsonErr, DeJsonState, DeJsonTok, JsonValue};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::sync::{Arc, Mutex};

pub type Result<T> = std::result::Result<T, MlxRtError>;

#[derive(Debug)]
pub enum MlxRtError {
    Io { path: PathBuf, message: String },
    Json { path: PathBuf, message: String },
    MissingFile { path: PathBuf },
    InvalidModelDir { path: PathBuf, message: String },
    InvalidSafetensors { path: PathBuf, message: String },
}

impl std::fmt::Display for MlxRtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(f, "I/O error at {}: {}", path.display(), message)
            }
            Self::Json { path, message } => {
                write!(f, "JSON decode error at {}: {}", path.display(), message)
            }
            Self::MissingFile { path } => write!(f, "missing required file {}", path.display()),
            Self::InvalidModelDir { path, message } => {
                write!(f, "invalid model dir {}: {}", path.display(), message)
            }
            Self::InvalidSafetensors { path, message } => {
                write!(
                    f,
                    "invalid safetensors file {}: {}",
                    path.display(),
                    message
                )
            }
        }
    }
}

impl std::error::Error for MlxRtError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MlxDType {
    Bool,
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F16,
    BF16,
    F32,
    F64,
    /// Signed FP8 E4M3FN (safetensors "F8_E4M3"): 1 sign + 4 exponent (bias 7)
    /// + 3 mantissa bits, no infinities, 0x7f/0xff are NaN. Raw storage dtype
    /// only — consumers must opt in explicitly (no implicit f32 widening).
    F8E4M3,
}

impl MlxDType {
    pub fn from_safetensors_str(value: &str) -> Result<Self> {
        match value {
            "BOOL" => Ok(Self::Bool),
            "U8" => Ok(Self::U8),
            "U16" => Ok(Self::U16),
            "U32" => Ok(Self::U32),
            "U64" => Ok(Self::U64),
            "I8" => Ok(Self::I8),
            "I16" => Ok(Self::I16),
            "I32" => Ok(Self::I32),
            "I64" => Ok(Self::I64),
            "F16" => Ok(Self::F16),
            "BF16" => Ok(Self::BF16),
            "F32" => Ok(Self::F32),
            "F64" => Ok(Self::F64),
            "F8_E4M3" => Ok(Self::F8E4M3),
            other => Err(MlxRtError::InvalidSafetensors {
                path: PathBuf::new(),
                message: format!("unsupported dtype {}", other),
            }),
        }
    }

    pub fn byte_width(self) -> u64 {
        match self {
            Self::Bool | Self::U8 | Self::I8 | Self::F8E4M3 => 1,
            Self::U16 | Self::I16 | Self::F16 | Self::BF16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::U64 | Self::I64 | Self::F64 => 8,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlxTensorEntry {
    pub dtype: MlxDType,
    pub shape: Vec<u64>,
    pub data_offsets: [u64; 2],
}

/// The sizes and offsets of an entry [`MlxSafetensorsHeader::load`] accepted fit 64 bits.
impl MlxTensorEntry {
    /// Payload bytes of `count` things of this shape's trailing `dims`, None past 64 bits.
    fn checked_bytes(&self, count: u64, dims: &[u64]) -> Option<u64> {
        dims.iter().try_fold(count, |product, dim| product.checked_mul(*dim))?
            .checked_mul(self.dtype.byte_width())
    }

    pub fn element_count(&self) -> u64 {
        self.shape.iter().copied().product::<u64>()
    }

    pub fn data_len_bytes(&self) -> u64 {
        self.data_offsets[1] - self.data_offsets[0]
    }

    pub fn expected_len_bytes(&self) -> u64 {
        self.element_count() * self.dtype.byte_width()
    }

    pub fn file_offsets(&self, payload_base_offset: u64) -> [u64; 2] {
        [
            payload_base_offset + self.data_offsets[0],
            payload_base_offset + self.data_offsets[1],
        ]
    }
}

#[derive(Clone, Debug)]
pub struct MlxSafetensorsHeader {
    pub path: PathBuf,
    pub file_len: u64,
    pub header_len: u64,
    pub metadata: HashMap<String, String>,
    pub tensors: HashMap<String, MlxTensorEntry>,
    file: Arc<Mutex<fs::File>>,
}

impl MlxSafetensorsHeader {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = fs::File::open(&path).map_err(|err| MlxRtError::Io {
            path: path.clone(),
            message: err.to_string(),
        })?;
        let file_len = file
            .metadata()
            .map_err(|err| MlxRtError::Io {
                path: path.clone(),
                message: err.to_string(),
            })?
            .len();

        let mut header_len_bytes = [0u8; 8];
        file.read_exact(&mut header_len_bytes)
            .map_err(|err| MlxRtError::Io {
                path: path.clone(),
                message: err.to_string(),
            })?;
        let header_len = u64::from_le_bytes(header_len_bytes);
        let payload_base_offset =
            8u64.checked_add(header_len)
                .ok_or_else(|| MlxRtError::InvalidSafetensors {
                    path: path.clone(),
                    message: "header length overflow".to_string(),
                })?;
        if payload_base_offset > file_len {
            return Err(MlxRtError::InvalidSafetensors {
                path: path.clone(),
                message: format!(
                    "header extends past EOF: payload base {} > file len {}",
                    payload_base_offset, file_len
                ),
            });
        }

        let mut header_bytes = vec![0u8; header_len as usize];
        file.read_exact(&mut header_bytes)
            .map_err(|err| MlxRtError::Io {
                path: path.clone(),
                message: err.to_string(),
            })?;
        let header_text =
            String::from_utf8(header_bytes).map_err(|err| MlxRtError::InvalidSafetensors {
                path: path.clone(),
                message: err.to_string(),
            })?;
        let UniqueMap(header_map) = UniqueMap::<UniqueMap<JsonValue>>::deserialize_json(&header_text)
            .map_err(|err| MlxRtError::Json {
                path: path.clone(),
                message: format!("{:?}", err),
            })?;
        let payload_len = file_len - payload_base_offset;

        let mut metadata = HashMap::new();
        let mut tensors = HashMap::new();

        for (name, UniqueMap(object)) in header_map {
            if name == "__metadata__" {
                metadata = json_string_map(&path, "__metadata__", &object)?;
                continue;
            }
            let dtype = json_dtype(&path, &name, object.get("dtype"))?;
            let shape = json_u64_array(&path, &name, object.get("shape"))?;
            let data_offsets = json_two_u64s(&path, &name, object.get("data_offsets"))?;
            let entry = MlxTensorEntry {
                dtype,
                shape,
                data_offsets,
            };
            let [start, end] = data_offsets;
            let refused = |message: String| MlxRtError::InvalidSafetensors {
                path: path.clone(),
                message: format!("tensor {name} {message}"),
            };
            let stored = end.checked_sub(start)
                .ok_or_else(|| refused(format!("has reversed offsets {start}..{end}")))?;
            if end > payload_len {
                return Err(refused(format!("ends past EOF: {end} > {payload_len} payload bytes")));
            }
            let expected = entry.checked_bytes(1, &entry.shape)
                .ok_or_else(|| refused(format!("has a shape past 64 bits: {:?}", entry.shape)))?;
            if stored != expected {
                return Err(refused(format!("length mismatch: stored {stored} expected {expected}")));
            }
            tensors.insert(name, entry);
        }
        let mut ranges: Vec<([u64; 2], &str)> = tensors.iter()
            .filter(|(_, entry)| entry.data_offsets[0] < entry.data_offsets[1])
            .map(|(name, entry)| (entry.data_offsets, name.as_str()))
            .collect();
        ranges.sort_unstable();
        if let Some([(_, a), (_, b)]) = ranges.array_windows().find(|[(a, _), (b, _)]| b[0] < a[1]) {
            return Err(MlxRtError::InvalidSafetensors {
                message: format!("tensors {a} and {b} overlap"),
                path,
            });
        }

        Ok(Self {
            path,
            file_len,
            header_len,
            metadata,
            tensors,
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub fn payload_base_offset(&self) -> u64 {
        8 + self.header_len
    }

    pub fn tensor(&self, name: &str) -> Option<&MlxTensorEntry> {
        self.tensors.get(name)
    }

    fn read_file_range(&self, start: u64, len: usize) -> Result<Vec<u8>> {
        crate::host_floor::check(len as u64, "a tensor read").map_err(|message| MlxRtError::Io {
            path: self.path.clone(),
            message,
        })?;
        let mut file = self.file.lock().map_err(|_| MlxRtError::Io {
            path: self.path.clone(),
            message: "safetensors file mutex poisoned".to_string(),
        })?;
        file.seek(SeekFrom::Start(start))
            .map_err(|err| MlxRtError::Io {
                path: self.path.clone(),
                message: err.to_string(),
            })?;
        let mut bytes = vec![0u8; len];
        file.read_exact(&mut bytes).map_err(|err| MlxRtError::Io {
            path: self.path.clone(),
            message: err.to_string(),
        })?;
        Ok(bytes)
    }

    pub fn read_tensor_bytes(&self, name: &str) -> Result<Vec<u8>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        let file_offsets = entry.file_offsets(self.payload_base_offset());
        self.read_file_range(file_offsets[0], entry.data_len_bytes() as usize)
    }

    /// Component view of a combined checkpoint: keeps only the tensors whose
    /// name starts with `prefix`, with the prefix stripped, sharing this
    /// header's file handle and payload offsets. Loaders written against a
    /// separate component file (e.g. a standalone t5xxl/clip/vae safetensors)
    /// work unchanged on the view, and per-tensor range reads mean only the
    /// component's byte ranges are ever read. Errors when nothing matches or
    /// when stripping collides with an existing name (malformed header).
    pub fn scoped_to_prefix(&self, prefix: &str) -> Result<Self> {
        let mut tensors = HashMap::new();
        for (name, entry) in &self.tensors {
            let Some(stripped) = name.strip_prefix(prefix) else {
                continue;
            };
            if stripped.is_empty() {
                continue;
            }
            if tensors.insert(stripped.to_string(), entry.clone()).is_some() {
                return Err(MlxRtError::InvalidSafetensors {
                    path: self.path.clone(),
                    message: format!(
                        "prefix scope {:?} produces duplicate tensor name {:?}",
                        prefix, stripped
                    ),
                });
            }
        }
        if tensors.is_empty() {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("no tensors under prefix {:?}", prefix),
            });
        }
        Ok(Self {
            path: self.path.clone(),
            file_len: self.file_len,
            header_len: self.header_len,
            metadata: self.metadata.clone(),
            tensors,
            file: Arc::clone(&self.file),
        })
    }

    /// Bytes of a contiguous RUN of rows along a tensor's leading axis.
    ///
    /// For loaders that must carve several canonical tensors out of one
    /// FUSED checkpoint tensor (a packed `to_qkv`, say). A "row" is one
    /// index of `shape[0]`, so this works for any rank >= 1 — rank 1 gives
    /// single elements. Only the requested byte range is read.
    pub fn read_row_run_bytes(&self, name: &str, first_row: u64, rows: u64) -> Result<Vec<u8>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        let Some(&leading) = entry.shape.first() else {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} is rank 0, it has no rows", name),
            });
        };
        if first_row.checked_add(rows).is_none_or(|end| end > leading) {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!(
                    "tensor {}: {} rows from row {} are out of range (leading axis {})",
                    name,
                    rows,
                    first_row,
                    leading
                ),
            });
        }
        let [first, end] = entry.file_offsets(self.payload_base_offset());
        // A zero leading axis leaves the row size unchecked by `load`.
        let range = entry.checked_bytes(first_row, &entry.shape[1..])
            .zip(entry.checked_bytes(rows, &entry.shape[1..]))
            .and_then(|(skip, len)| Some((first.checked_add(skip)?, len)))
            .filter(|(start, len)| start.checked_add(*len).is_some_and(|stop| stop <= end));
        let Some((start, len)) = range else {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} row run extends past tensor payload", name),
            });
        };
        self.read_file_range(start, len as usize)
    }

    pub fn read_rank2_row_bytes(&self, name: &str, row: u64) -> Result<Vec<u8>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.shape.len() != 2 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected rank 2, got {:?}", name, entry.shape),
            });
        }
        if row >= entry.shape[0] {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} row {} out of range", name, row),
            });
        }
        let row_bytes = entry.shape[1] * entry.dtype.byte_width();
        let file_offsets = entry.file_offsets(self.payload_base_offset());
        let start = file_offsets[0] + row * row_bytes;
        let end = start + row_bytes;
        if end > file_offsets[1] {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} row {} extends past tensor payload", name, row),
            });
        }
        self.read_file_range(start, row_bytes as usize)
    }

    pub fn read_rank2_row_u32_words(&self, name: &str, row: u64) -> Result<Vec<u32>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.dtype != MlxDType::U32 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected U32, got {:?}", name, entry.dtype),
            });
        }
        let bytes = self.read_rank2_row_bytes(name, row)?;
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }

    pub fn read_rank2_row_bf16_words(&self, name: &str, row: u64) -> Result<Vec<u16>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.dtype != MlxDType::BF16 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected BF16, got {:?}", name, entry.dtype),
            });
        }
        let bytes = self.read_rank2_row_bytes(name, row)?;
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(out)
    }

    fn read_rank3_plane_bytes(&self, name: &str, plane: u64) -> Result<Vec<u8>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.shape.len() != 3 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected rank 3, got {:?}", name, entry.shape),
            });
        }
        if plane >= entry.shape[0] {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} plane {} out of range", name, plane),
            });
        }
        let plane_elems = entry.shape[1].checked_mul(entry.shape[2]).ok_or_else(|| {
            MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} plane element count overflow", name),
            }
        })?;
        let plane_bytes = plane_elems
            .checked_mul(entry.dtype.byte_width())
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} plane byte count overflow", name),
            })?;
        let file_offsets = entry.file_offsets(self.payload_base_offset());
        let start = file_offsets[0]
            .checked_add(plane.checked_mul(plane_bytes).ok_or_else(|| {
                MlxRtError::InvalidSafetensors {
                    path: self.path.clone(),
                    message: format!("tensor {} plane offset overflow", name),
                }
            })?)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} plane start overflow", name),
            })?;
        let end = start
            .checked_add(plane_bytes)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} plane end overflow", name),
            })?;
        if end > file_offsets[1] {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!(
                    "tensor {} plane {} extends past tensor payload",
                    name, plane
                ),
            });
        }
        self.read_file_range(start, plane_bytes as usize)
    }

    pub fn read_rank3_plane_u32_words(&self, name: &str, plane: u64) -> Result<Vec<u32>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.dtype != MlxDType::U32 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected U32, got {:?}", name, entry.dtype),
            });
        }
        let bytes = self.read_rank3_plane_bytes(name, plane)?;
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }

    pub fn read_rank3_plane_bf16_words(&self, name: &str, plane: u64) -> Result<Vec<u16>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.dtype != MlxDType::BF16 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected BF16, got {:?}", name, entry.dtype),
            });
        }
        let bytes = self.read_rank3_plane_bytes(name, plane)?;
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(out)
    }

    pub fn read_u32_tensor_words(&self, name: &str) -> Result<Vec<u32>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.dtype != MlxDType::U32 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected U32, got {:?}", name, entry.dtype),
            });
        }
        let bytes = self.read_tensor_bytes(name)?;
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }

    pub fn read_bf16_tensor_words(&self, name: &str) -> Result<Vec<u16>> {
        let entry = self
            .tensor(name)
            .ok_or_else(|| MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} not found in header", name),
            })?;
        if entry.dtype != MlxDType::BF16 {
            return Err(MlxRtError::InvalidSafetensors {
                path: self.path.clone(),
                message: format!("tensor {} expected BF16, got {:?}", name, entry.dtype),
            });
        }
        let bytes = self.read_tensor_bytes(name)?;
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(out)
    }
}

/// A JSON object that names each key once.
struct UniqueMap<V>(HashMap<String, V>);

impl<V: DeJson> DeJson for UniqueMap<V> {
    fn de_json(s: &mut DeJsonState, i: &mut Chars) -> std::result::Result<Self, DeJsonErr> {
        let mut map = HashMap::new();
        s.curly_open(i)?;
        while s.tok != DeJsonTok::CurlyClose {
            let key = String::de_json(s, i)?;
            s.colon(i)?;
            let value = V::de_json(s, i)?;
            s.eat_comma_curly(i)?;
            if map.contains_key(&key) {
                return Err(s.err_msg(&format!("duplicate key {key:?}")));
            }
            map.insert(key, value);
        }
        s.curly_close(i)?;
        Ok(Self(map))
    }
}

fn json_string(path: &Path, context: &str, value: Option<&JsonValue>) -> Result<String> {
    match value {
        Some(JsonValue::String(text)) => Ok(text.clone()),
        Some(other) => Err(MlxRtError::InvalidSafetensors {
            path: path.to_path_buf(),
            message: format!("{} expected string, got {:?}", context, other),
        }),
        None => Err(MlxRtError::InvalidSafetensors {
            path: path.to_path_buf(),
            message: format!("{} missing string field", context),
        }),
    }
}

fn json_u64(path: &Path, context: &str, value: &JsonValue) -> Result<u64> {
    match value {
        JsonValue::U64(number) => Ok(*number),
        JsonValue::U128(number) => {
            u64::try_from(*number).map_err(|_| MlxRtError::InvalidSafetensors {
                path: path.to_path_buf(),
                message: format!("{} value {} does not fit in u64", context, number),
            })
        }
        JsonValue::I64(number) => {
            u64::try_from(*number).map_err(|_| MlxRtError::InvalidSafetensors {
                path: path.to_path_buf(),
                message: format!("{} value {} is negative", context, number),
            })
        }
        JsonValue::I128(number) => {
            u64::try_from(*number).map_err(|_| MlxRtError::InvalidSafetensors {
                path: path.to_path_buf(),
                message: format!("{} value {} is negative or too large", context, number),
            })
        }
        other => Err(MlxRtError::InvalidSafetensors {
            path: path.to_path_buf(),
            message: format!("{} expected integer, got {:?}", context, other),
        }),
    }
}

fn json_u64_array(path: &Path, context: &str, value: Option<&JsonValue>) -> Result<Vec<u64>> {
    let array = match value {
        Some(JsonValue::Array(array)) => array,
        Some(other) => {
            return Err(MlxRtError::InvalidSafetensors {
                path: path.to_path_buf(),
                message: format!("{} expected integer array, got {:?}", context, other),
            });
        }
        None => {
            return Err(MlxRtError::InvalidSafetensors {
                path: path.to_path_buf(),
                message: format!("{} missing integer array", context),
            });
        }
    };
    let mut out = Vec::with_capacity(array.len());
    for (index, item) in array.iter().enumerate() {
        out.push(json_u64(path, &format!("{}[{}]", context, index), item)?);
    }
    Ok(out)
}

fn json_two_u64s(path: &Path, context: &str, value: Option<&JsonValue>) -> Result<[u64; 2]> {
    let values = json_u64_array(path, context, value)?;
    if values.len() != 2 {
        return Err(MlxRtError::InvalidSafetensors {
            path: path.to_path_buf(),
            message: format!("{} expected two integers, got {}", context, values.len()),
        });
    }
    Ok([values[0], values[1]])
}

fn json_string_map(
    path: &Path,
    context: &str,
    object: &HashMap<String, JsonValue>,
) -> Result<HashMap<String, String>> {
    let mut out = HashMap::with_capacity(object.len());
    for (key, value) in object {
        out.insert(
            key.clone(),
            json_string(path, &format!("{}.{}", context, key), Some(value))?,
        );
    }
    Ok(out)
}

fn json_dtype(path: &Path, context: &str, value: Option<&JsonValue>) -> Result<MlxDType> {
    let dtype_str = json_string(path, &format!("{}.dtype", context), value)?;
    MlxDType::from_safetensors_str(&dtype_str).map_err(|_| MlxRtError::InvalidSafetensors {
        path: path.to_path_buf(),
        message: format!("{} unsupported dtype {}", context, dtype_str),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str, header: &str, payload: usize) -> Result<MlxSafetensorsHeader> {
        let path = std::env::temp_dir().join(format!("safetensors-{name}-{}", std::process::id()));
        let mut file = (header.len() as u64).to_le_bytes().to_vec();
        file.extend(header.as_bytes());
        file.extend((0..payload).map(|i| i as u8));
        fs::write(&path, file).unwrap();
        let loaded = MlxSafetensorsHeader::load(&path);
        fs::remove_file(&path).unwrap();
        loaded
    }

    #[test]
    fn hostile_headers_are_refused() {
        let max = u64::MAX;
        let one = |shape: &str, offsets: &str| format!(r#"{{"a":{{"dtype":"F32","shape":{shape},"data_offsets":{offsets}}}}}"#);
        let two = |a: &str, b: &str| format!(r#"{{"a":{{"dtype":"U8","shape":[4],"data_offsets":{a}}},"b":{{"dtype":"U8","shape":[4],"data_offsets":{b}}}}}"#);
        for (header, says) in [
            (one("[1]", "[4,0]"), "reversed offsets"),
            (one("[1]", &format!("[{max},3]")), "reversed offsets"),
            (one("[1]", &format!("[{},{max}]", max - 4)), "past EOF"),
            (one("[1]", "[6,10]"), "past EOF"),
            (one(&format!("[{max},2]"), "[0,8]"), "past 64 bits"),
            (one(&format!("[{}]", max / 4 + 2), "[0,4]"), "past 64 bits"),
            (one("[1]", "[0,8]"), "length mismatch"),
            (one("[1]", "[-4,0]"), "negative"),
            (two("[0,4]", "[2,6]"), "overlap"),
            (two("[0,4]", "[0,4]"), "overlap"),
            (two("[0,4]", "[4,8]").replace("\"b\"", "\"a\""), "duplicate key"),
            (one("[1]", "[0,4],\"shape\":[1]"), "duplicate key"),
        ] {
            let error = load("hostile", &header, 8).err().unwrap_or_else(|| panic!("accepted {header}")).to_string();
            assert!(error.contains(says), "{header}: {error}");
        }
    }

    #[test]
    fn touching_and_empty_tensors_load_and_row_runs_stay_inside() {
        let header = format!(r#"{{"__metadata__":{{"k":"v"}},"b":{{"dtype":"U8","shape":[2,2],"data_offsets":[4,8]}},
            "a":{{"dtype":"F32","shape":[1],"data_offsets":[0,4]}},"none":{{"dtype":"U8","shape":[0,{0},{0}],"data_offsets":[2,2]}},
            "long":{{"dtype":"U8","shape":[{0},0],"data_offsets":[2,2]}}}}  "#, u64::MAX);
        let loaded = load("good", &header, 8).unwrap();
        assert_eq!(loaded.metadata["k"], "v");
        assert_eq!(loaded.read_tensor_bytes("a").unwrap(), [0, 1, 2, 3]);
        assert_eq!(loaded.read_row_run_bytes("b", 1, 1).unwrap(), [6, 7]);
        assert_eq!(loaded.read_row_run_bytes("none", 0, 0).unwrap(), []);
        assert_eq!(loaded.read_row_run_bytes("long", u64::MAX - 1, 1).unwrap(), []);
        for (name, first, rows) in [("b", 1, 2), ("b", u64::MAX, 1), ("none", 0, 1), ("long", u64::MAX, 1)] {
            assert!(loaded.read_row_run_bytes(name, first, rows).is_err(), "{name} {first}+{rows}");
        }
    }
}
