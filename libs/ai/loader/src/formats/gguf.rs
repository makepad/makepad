//! GGUF container reader. Moved verbatim from libs/llama/src/gguf.rs (lane
//! T2, /aiarch.md §1) — it was already the only GGUF parser in the tree.
//! llama keeps a `pub use makepad_ai_loader::formats::gguf::*;` shim at the
//! old path so its ~220 existing call sites keep compiling unchanged.
//!
//! The only two adaptations from the original:
//! - `TensorType`/`block_elements`/`block_size` come from `crate::quant`
//!   (this crate's own dtype-metadata module, itself lifted out of
//!   libs/ggml — see quant.rs) instead of `makepad_ggml`, since loader must
//!   stay GPU-free and cannot depend on the ggml crate.
//! - errors use a small local `GgufError` (identical shape to llama's
//!   `LlamaError`) instead of `crate::error::LlamaError`, since loader
//!   cannot depend back on llama. llama's `error.rs` carries a
//!   `From<GgufError> for LlamaError` so the `?` operator at every existing
//!   call site keeps working unchanged.

use crate::quant::{block_elements, block_size, TensorType};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{Debug, Formatter};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, GgufError>;

#[derive(Debug)]
pub enum GgufError {
    Io(std::io::Error),
    Format(String),
    Unsupported(String),
}

impl GgufError {
    pub fn format(msg: impl Into<String>) -> Self {
        Self::Format(msg.into())
    }

    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::Unsupported(msg.into())
    }
}

impl std::fmt::Display for GgufError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {}", err),
            Self::Format(msg) => write!(f, "gguf format error: {}", msg),
            Self::Unsupported(msg) => write!(f, "unsupported: {}", msg),
        }
    }
}

impl std::error::Error for GgufError {}

impl From<std::io::Error> for GgufError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

const GGUF_MAGIC: &[u8; 4] = b"GGUF";
const GGUF_VERSION: u32 = 3;
const GGUF_DEFAULT_ALIGNMENT: u64 = 32;
const GGUF_MAX_STRING_LENGTH: u64 = 1024 * 1024 * 1024;
const GGUF_MAX_ARRAY_ELEMENTS: u64 = 1024 * 1024 * 1024;
const GGUF_KEY_GENERAL_ALIGNMENT: &str = "general.alignment";
const GGUF_KEY_SPLIT_NO: &str = "split.no";
const GGUF_KEY_SPLIT_COUNT: &str = "split.count";
const GGUF_KEY_SPLIT_TENSORS_COUNT: &str = "split.tensors.count";

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GgufType {
    Uint8 = 0,
    Int8 = 1,
    Uint16 = 2,
    Int16 = 3,
    Uint32 = 4,
    Int32 = 5,
    Float32 = 6,
    Bool = 7,
    String = 8,
    Array = 9,
    Uint64 = 10,
    Int64 = 11,
    Float64 = 12,
}

impl GgufType {
    pub fn from_i32(value: i32) -> Option<Self> {
        Some(match value {
            0 => Self::Uint8,
            1 => Self::Int8,
            2 => Self::Uint16,
            3 => Self::Int16,
            4 => Self::Uint32,
            5 => Self::Int32,
            6 => Self::Float32,
            7 => Self::Bool,
            8 => Self::String,
            9 => Self::Array,
            10 => Self::Uint64,
            11 => Self::Int64,
            12 => Self::Float64,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Uint8 => "u8",
            Self::Int8 => "i8",
            Self::Uint16 => "u16",
            Self::Int16 => "i16",
            Self::Uint32 => "u32",
            Self::Int32 => "i32",
            Self::Float32 => "f32",
            Self::Bool => "bool",
            Self::String => "str",
            Self::Array => "arr",
            Self::Uint64 => "u64",
            Self::Int64 => "i64",
            Self::Float64 => "f64",
        }
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub struct GgufString(Vec<u8>);

impl GgufString {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn to_string_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }

    pub fn try_utf8(&self) -> Result<&str> {
        std::str::from_utf8(&self.0)
            .map_err(|err| GgufError::format(format!("invalid utf-8 gguf string: {}", err)))
    }
}

impl Debug for GgufString {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.to_string_lossy())
    }
}

#[derive(Clone, Debug)]
pub enum GgufArray {
    Uint8(Vec<u8>),
    Int8(Vec<i8>),
    Uint16(Vec<u16>),
    Int16(Vec<i16>),
    Uint32(Vec<u32>),
    Int32(Vec<i32>),
    Float32(Vec<f32>),
    Bool(Vec<bool>),
    String(Vec<GgufString>),
    Uint64(Vec<u64>),
    Int64(Vec<i64>),
    Float64(Vec<f64>),
}

impl GgufArray {
    pub fn len(&self) -> usize {
        match self {
            Self::Uint8(v) => v.len(),
            Self::Int8(v) => v.len(),
            Self::Uint16(v) => v.len(),
            Self::Int16(v) => v.len(),
            Self::Uint32(v) => v.len(),
            Self::Int32(v) => v.len(),
            Self::Float32(v) => v.len(),
            Self::Bool(v) => v.len(),
            Self::String(v) => v.len(),
            Self::Uint64(v) => v.len(),
            Self::Int64(v) => v.len(),
            Self::Float64(v) => v.len(),
        }
    }

    pub fn element_type(&self) -> GgufType {
        match self {
            Self::Uint8(_) => GgufType::Uint8,
            Self::Int8(_) => GgufType::Int8,
            Self::Uint16(_) => GgufType::Uint16,
            Self::Int16(_) => GgufType::Int16,
            Self::Uint32(_) => GgufType::Uint32,
            Self::Int32(_) => GgufType::Int32,
            Self::Float32(_) => GgufType::Float32,
            Self::Bool(_) => GgufType::Bool,
            Self::String(_) => GgufType::String,
            Self::Uint64(_) => GgufType::Uint64,
            Self::Int64(_) => GgufType::Int64,
            Self::Float64(_) => GgufType::Float64,
        }
    }

    pub fn as_u32_slice(&self) -> Option<&[u32]> {
        match self {
            Self::Uint32(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum GgufValue {
    Uint8(u8),
    Int8(i8),
    Uint16(u16),
    Int16(i16),
    Uint32(u32),
    Int32(i32),
    Float32(f32),
    Bool(bool),
    String(GgufString),
    Array(GgufArray),
    Uint64(u64),
    Int64(i64),
    Float64(f64),
}

impl GgufValue {
    pub fn value_type(&self) -> GgufType {
        match self {
            Self::Uint8(_) => GgufType::Uint8,
            Self::Int8(_) => GgufType::Int8,
            Self::Uint16(_) => GgufType::Uint16,
            Self::Int16(_) => GgufType::Int16,
            Self::Uint32(_) => GgufType::Uint32,
            Self::Int32(_) => GgufType::Int32,
            Self::Float32(_) => GgufType::Float32,
            Self::Bool(_) => GgufType::Bool,
            Self::String(_) => GgufType::String,
            Self::Array(_) => GgufType::Array,
            Self::Uint64(_) => GgufType::Uint64,
            Self::Int64(_) => GgufType::Int64,
            Self::Float64(_) => GgufType::Float64,
        }
    }

    pub fn as_u16(&self) -> Option<u16> {
        match self {
            Self::Uint16(v) => Some(*v),
            Self::Uint8(v) => Some(u16::from(*v)),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self {
            Self::Uint32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint64(v) => Some(*v),
            Self::Uint32(v) => Some((*v).into()),
            _ => None,
        }
    }

    pub fn as_f32(&self) -> Option<f32> {
        match self {
            Self::Float32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_string(&self) -> Option<&GgufString> {
        match self {
            Self::String(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&GgufArray> {
        match self {
            Self::Array(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GgufKeyValue {
    pub key: String,
    pub value: GgufValue,
}

#[derive(Clone, Debug)]
pub struct GgufTensorInfo {
    pub name: String,
    pub dimensions: Vec<u64>,
    pub tensor_type: TensorType,
    pub offset: u64,
    pub size_bytes: u64,
}

impl GgufTensorInfo {
    pub fn absolute_offset(&self, data_offset: u64) -> Result<u64> {
        data_offset.checked_add(self.offset).ok_or_else(|| {
            GgufError::format(format!(
                "overflow computing absolute tensor offset for '{}'",
                self.name
            ))
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GgufShard {
    pub path: PathBuf,
    pub file_size: u64,
    pub alignment: u64,
    pub data_offset: u64,
    pub split_no: u16,
    pub tensor_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GgufTensorLocation {
    pub shard_index: u16,
    pub absolute_offset: u64,
    pub size_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct GgufFile {
    pub path: PathBuf,
    pub file_size: u64,
    pub version: u32,
    pub alignment: u64,
    pub data_offset: u64,
    pub kv: Vec<GgufKeyValue>,
    pub tensors: Vec<GgufTensorInfo>,
    pub shards: Vec<GgufShard>,
    kv_index: HashMap<String, usize>,
    tensor_index: HashMap<String, usize>,
    tensor_shards: Vec<u16>,
}

struct RawGgufShard {
    path: PathBuf,
    file_size: u64,
    version: u32,
    alignment: u64,
    data_offset: u64,
    kv: Vec<GgufKeyValue>,
    kv_index: HashMap<String, usize>,
    tensors: Vec<GgufTensorInfo>,
}

impl RawGgufShard {
    fn get_value(&self, key: &str) -> Option<&GgufValue> {
        self.kv_index
            .get(key)
            .and_then(|idx| self.kv.get(*idx))
            .map(|entry| &entry.value)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SplitFilename {
    dir: PathBuf,
    prefix: String,
    extension: String,
    width: usize,
    index_1based: u16,
    total: u16,
}

impl SplitFilename {
    fn parse(path: &Path) -> Option<Self> {
        let file_name = path.file_name()?.to_str()?;
        let (stem, extension) = file_name.rsplit_once('.')?;
        if !extension.eq_ignore_ascii_case("gguf") {
            return None;
        }
        let (left, total_str) = stem.rsplit_once("-of-")?;
        if total_str.is_empty() || !total_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (prefix, index_str) = left.rsplit_once('-')?;
        if prefix.is_empty()
            || index_str.is_empty()
            || !index_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let total = total_str.parse::<u16>().ok()?;
        let index_1based = index_str.parse::<u16>().ok()?;
        if total == 0 || index_1based == 0 || index_1based > total {
            return None;
        }
        let width = total_str.len().max(index_str.len());
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Some(Self {
            dir,
            prefix: prefix.to_owned(),
            extension: extension.to_owned(),
            width,
            index_1based,
            total,
        })
    }

    fn shard_path(&self, split_no: u16) -> PathBuf {
        let file_name = format!(
            "{}-{:0width$}-of-{:0width$}.{}",
            self.prefix,
            u32::from(split_no) + 1,
            self.total,
            self.extension,
            width = self.width
        );
        if self.dir.as_os_str().is_empty() {
            PathBuf::from(file_name)
        } else {
            self.dir.join(file_name)
        }
    }
}

impl GgufFile {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let initial = open_raw_shard(path.as_ref())?;
        let meta_split_count = optional_u16_meta(&initial, GGUF_KEY_SPLIT_COUNT)?;
        let meta_split_no = optional_u16_meta(&initial, GGUF_KEY_SPLIT_NO)?;
        let name_split = SplitFilename::parse(&initial.path);

        if let Some(split_count) = meta_split_count {
            if split_count == 0 {
                return Err(GgufError::format("invalid gguf split.count 0"));
            }
            if split_count == 1 {
                if let Some(split_no) = meta_split_no {
                    if split_no != 0 {
                        return Err(GgufError::format(format!(
                            "invalid gguf split.no {} for split.count 1",
                            split_no
                        )));
                    }
                }
                return Ok(Self::from_single_shard(initial));
            }
            let pattern = name_split.ok_or_else(|| {
                GgufError::format(format!(
                    "gguf '{}' declares split.count={} but filename does not match '*-00001-of-0000N.gguf'",
                    initial.path.display(),
                    split_count
                ))
            })?;
            if pattern.total != split_count {
                return Err(GgufError::format(format!(
                    "gguf '{}' filename split total {} does not match split.count={}",
                    initial.path.display(),
                    pattern.total,
                    split_count
                )));
            }
            let initial_no = pattern.index_1based - 1;
            if let Some(split_no) = meta_split_no {
                if split_no != initial_no {
                    return Err(GgufError::format(format!(
                        "gguf '{}' filename shard {} does not match split.no={}",
                        initial.path.display(),
                        initial_no,
                        split_no
                    )));
                }
            }
            return Self::open_split_shards(pattern, split_count, initial_no, initial);
        }

        if let Some(split_no) = meta_split_no {
            if split_no != 0 {
                return Err(GgufError::format(format!(
                    "gguf '{}' has split.no={} without split.count",
                    initial.path.display(),
                    split_no
                )));
            }
        }

        if let Some(pattern) = name_split {
            if pattern.total > 1 {
                let total = pattern.total;
                let initial_no = pattern.index_1based - 1;
                let has_sibling = (0..total)
                    .any(|idx| idx != initial_no && pattern.shard_path(idx).exists());
                if has_sibling {
                    return Self::open_split_shards(pattern, total, initial_no, initial);
                }
            }
        }

        Ok(Self::from_single_shard(initial))
    }

    fn from_single_shard(raw: RawGgufShard) -> Self {
        let mut tensor_index = HashMap::with_capacity(raw.tensors.len());
        for (idx, tensor) in raw.tensors.iter().enumerate() {
            tensor_index.insert(tensor.name.clone(), idx);
        }
        let tensor_shards = vec![0u16; raw.tensors.len()];
        let shard = GgufShard {
            path: raw.path.clone(),
            file_size: raw.file_size,
            alignment: raw.alignment,
            data_offset: raw.data_offset,
            split_no: 0,
            tensor_count: raw.tensors.len(),
        };
        Self {
            path: raw.path,
            file_size: raw.file_size,
            version: raw.version,
            alignment: raw.alignment,
            data_offset: raw.data_offset,
            kv: raw.kv,
            tensors: raw.tensors,
            shards: vec![shard],
            kv_index: raw.kv_index,
            tensor_index,
            tensor_shards,
        }
    }

    fn open_split_shards(
        pattern: SplitFilename,
        split_count: u16,
        initial_no: u16,
        initial: RawGgufShard,
    ) -> Result<Self> {
        let mut initial = Some(initial);
        let mut raw_shards = Vec::with_capacity(usize::from(split_count));
        for split_no in 0..split_count {
            let shard = if split_no == initial_no {
                initial.take().expect("initial shard consumed once")
            } else {
                let shard_path = pattern.shard_path(split_no);
                if !shard_path.exists() {
                    return Err(GgufError::format(format!(
                        "missing gguf split shard {} of {}: {}",
                        u32::from(split_no) + 1,
                        split_count,
                        shard_path.display()
                    )));
                }
                open_raw_shard(&shard_path)?
            };

            if let Some(meta_count) = optional_u16_meta(&shard, GGUF_KEY_SPLIT_COUNT)? {
                if meta_count != split_count {
                    return Err(GgufError::format(format!(
                        "gguf shard '{}' has split.count={}, expected {}",
                        shard.path.display(),
                        meta_count,
                        split_count
                    )));
                }
            }
            if let Some(meta_no) = optional_u16_meta(&shard, GGUF_KEY_SPLIT_NO)? {
                if meta_no != split_no {
                    return Err(GgufError::format(format!(
                        "gguf shard '{}' has split.no={}, expected {}",
                        shard.path.display(),
                        meta_no,
                        split_no
                    )));
                }
            }
            raw_shards.push(shard);
        }

        let version = raw_shards[0].version;
        let expected_tensors = optional_u64_meta(&raw_shards[0], GGUF_KEY_SPLIT_TENSORS_COUNT)?;
        for shard in &raw_shards[1..] {
            if shard.version != version {
                return Err(GgufError::format(format!(
                    "gguf shard '{}' version {} does not match shard 0 version {}",
                    shard.path.display(),
                    shard.version,
                    version
                )));
            }
        }

        let total_tensors: usize = raw_shards.iter().map(|s| s.tensors.len()).sum();
        if let Some(expected) = expected_tensors {
            if total_tensors as u64 != expected {
                return Err(GgufError::format(format!(
                    "split gguf tensor count mismatch: loaded {} across {} shards, {}={}",
                    total_tensors, split_count, GGUF_KEY_SPLIT_TENSORS_COUNT, expected
                )));
            }
        }

        let mut iter = raw_shards.into_iter();
        let shard0 = iter.next().expect("split_count > 1 guarantees shard 0");
        let path = shard0.path.clone();
        let file_size = shard0.file_size;
        let alignment = shard0.alignment;
        let data_offset = shard0.data_offset;
        let kv = shard0.kv;
        let kv_index = shard0.kv_index;

        let mut shards = Vec::with_capacity(usize::from(split_count));
        let mut tensors = Vec::with_capacity(total_tensors);
        let mut tensor_index = HashMap::with_capacity(total_tensors);
        let mut tensor_shards = Vec::with_capacity(total_tensors);

        let all_shards = std::iter::once((
            0u16,
            shard0.path,
            shard0.file_size,
            shard0.alignment,
            shard0.data_offset,
            shard0.tensors,
        ))
        .chain(iter.enumerate().map(|(offset, s)| {
            (
                (offset + 1) as u16,
                s.path,
                s.file_size,
                s.alignment,
                s.data_offset,
                s.tensors,
            )
        }));

        for (split_no, shard_path, shard_size, shard_alignment, shard_data_offset, shard_tensors) in
            all_shards
        {
            shards.push(GgufShard {
                path: shard_path,
                file_size: shard_size,
                alignment: shard_alignment,
                data_offset: shard_data_offset,
                split_no,
                tensor_count: shard_tensors.len(),
            });
            for tensor in shard_tensors {
                if let Some(&prev_idx) = tensor_index.get(&tensor.name) {
                    let prev_shard = tensor_shards[prev_idx];
                    return Err(GgufError::format(format!(
                        "duplicate tensor '{}' across gguf shards {} and {}",
                        tensor.name, prev_shard, split_no
                    )));
                }
                tensor_index.insert(tensor.name.clone(), tensors.len());
                tensors.push(tensor);
                tensor_shards.push(split_no);
            }
        }

        Ok(Self {
            path,
            file_size,
            version,
            alignment,
            data_offset,
            kv,
            tensors,
            shards,
            kv_index,
            tensor_index,
            tensor_shards,
        })
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    pub fn is_split(&self) -> bool {
        self.shards.len() > 1
    }

    pub fn shards(&self) -> &[GgufShard] {
        &self.shards
    }

    pub fn total_file_size(&self) -> u64 {
        self.shards.iter().map(|shard| shard.file_size).sum()
    }

    pub fn get_value(&self, key: &str) -> Option<&GgufValue> {
        self.kv_index
            .get(key)
            .and_then(|idx| self.kv.get(*idx))
            .map(|entry| &entry.value)
    }

    pub fn require_value(&self, key: &str) -> Result<&GgufValue> {
        self.get_value(key)
            .ok_or_else(|| GgufError::format(format!("missing required gguf key '{}'", key)))
    }

    pub fn get_tensor(&self, name: &str) -> Option<&GgufTensorInfo> {
        self.tensor_index
            .get(name)
            .and_then(|idx| self.tensors.get(*idx))
    }

    pub fn require_tensor(&self, name: &str) -> Result<&GgufTensorInfo> {
        self.get_tensor(name)
            .ok_or_else(|| GgufError::format(format!("missing tensor '{}'", name)))
    }

    pub fn tensor_shard_index(&self, name: &str) -> Option<u16> {
        self.tensor_index
            .get(name)
            .and_then(|&idx| self.tensor_shards.get(idx).copied())
    }

    pub fn tensor_shard(&self, name: &str) -> Option<&GgufShard> {
        let shard_idx = usize::from(self.tensor_shard_index(name)?);
        self.shards.get(shard_idx)
    }

    pub fn tensor_location(&self, name: &str) -> Result<GgufTensorLocation> {
        let (tensor, shard_index, shard) = self.require_tensor_and_shard(name)?;
        let absolute_offset = tensor.absolute_offset(shard.data_offset)?;
        Ok(GgufTensorLocation {
            shard_index,
            absolute_offset,
            size_bytes: tensor.size_bytes,
        })
    }

    fn require_tensor_and_shard(&self, name: &str) -> Result<(&GgufTensorInfo, u16, &GgufShard)> {
        let &idx = self
            .tensor_index
            .get(name)
            .ok_or_else(|| GgufError::format(format!("missing tensor '{}'", name)))?;
        let tensor = &self.tensors[idx];
        let shard_index = self.tensor_shards[idx];
        let shard = self.shards.get(usize::from(shard_index)).ok_or_else(|| {
            GgufError::format(format!(
                "invalid shard index {} for tensor '{}'",
                shard_index, name
            ))
        })?;
        Ok((tensor, shard_index, shard))
    }

    pub fn read_tensor_prefix(&self, name: &str, len: usize) -> Result<Vec<u8>> {
        let (tensor, _, shard) = self.require_tensor_and_shard(name)?;
        let mut file = File::open(&shard.path)?;
        let start = tensor.absolute_offset(shard.data_offset)?;
        let to_read = len.min(tensor.size_bytes as usize);
        crate::host_floor::check(
            to_read as u64,
            format_args!("tensor '{name}' of {}", shard.path.display()),
        )
        .map_err(GgufError::format)?;
        file.seek(SeekFrom::Start(start))?;
        let mut out = vec![0u8; to_read];
        file.read_exact(&mut out)?;
        Ok(out)
    }

    pub fn read_tensor_bytes(&self, name: &str) -> Result<Vec<u8>> {
        let (tensor, _, shard) = self.require_tensor_and_shard(name)?;
        let len = usize::try_from(tensor.size_bytes).map_err(|_| {
            GgufError::format(format!(
                "tensor '{}' size {} does not fit in usize",
                name, tensor.size_bytes
            ))
        })?;
        crate::host_floor::check(
            len as u64,
            format_args!("tensor '{name}' of {}", shard.path.display()),
        )
        .map_err(GgufError::format)?;
        let mut out = vec![0u8; len];
        self.read_tensor_into(name, &mut out)?;
        Ok(out)
    }

    pub fn read_tensor_into(&self, name: &str, dst: &mut [u8]) -> Result<()> {
        let (tensor, _, shard) = self.require_tensor_and_shard(name)?;
        let expected = usize::try_from(tensor.size_bytes).map_err(|_| {
            GgufError::format(format!(
                "tensor '{}' size {} does not fit in usize",
                name, tensor.size_bytes
            ))
        })?;
        if dst.len() != expected {
            return Err(GgufError::format(format!(
                "tensor '{}' byte length mismatch: dst={} expected={}",
                name,
                dst.len(),
                expected
            )));
        }

        let mut file = File::open(&shard.path)?;
        let start = tensor.absolute_offset(shard.data_offset)?;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(dst)?;
        Ok(())
    }

    pub fn tensor_summary(&self, name: &str) -> Result<String> {
        let (tensor, shard_index, _) = self.require_tensor_and_shard(name)?;
        if self.is_split() {
            Ok(format!(
                "{} type={} dims={:?} size_bytes={} offset={} shard={}",
                tensor.name,
                tensor.tensor_type.name(),
                tensor.dimensions,
                tensor.size_bytes,
                tensor.offset,
                shard_index
            ))
        } else {
            Ok(format!(
                "{} type={} dims={:?} size_bytes={} offset={}",
                tensor.name,
                tensor.tensor_type.name(),
                tensor.dimensions,
                tensor.size_bytes,
                tensor.offset
            ))
        }
    }
}

fn open_raw_shard(path: &Path) -> Result<RawGgufShard> {
    let path = path.to_path_buf();
    let file = File::open(&path)?;
    let file_size = file.metadata()?.len();
    let mut reader = BufReader::new(file);

    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    if &magic != GGUF_MAGIC {
        return Err(GgufError::format(format!(
            "invalid magic {:?}, expected {:?}",
            magic, GGUF_MAGIC
        )));
    }

    let version = read_u32(&mut reader)?;
    if version == 0 || version > GGUF_VERSION {
        return Err(GgufError::unsupported(format!(
            "unsupported gguf version {}",
            version
        )));
    }

    let n_tensors = read_i64(&mut reader)?;
    let n_kv = read_i64(&mut reader)?;
    if n_tensors < 0 || n_kv < 0 {
        return Err(GgufError::format(format!(
            "negative counts in header: n_tensors={}, n_kv={}",
            n_tensors, n_kv
        )));
    }

    let mut kv = Vec::with_capacity(n_kv as usize);
    let mut kv_index = HashMap::with_capacity(n_kv as usize);

    for _ in 0..n_kv as usize {
        let key = read_key_string(&mut reader)?;
        let value_type_raw = read_i32(&mut reader)?;
        let value_type = GgufType::from_i32(value_type_raw).ok_or_else(|| {
            GgufError::format(format!("invalid gguf value type {}", value_type_raw))
        })?;

        let value = read_value(&mut reader, value_type)?;
        kv_index.insert(key.clone(), kv.len());
        kv.push(GgufKeyValue { key, value });
    }

    let alignment = kv
        .iter()
        .find(|entry| entry.key == GGUF_KEY_GENERAL_ALIGNMENT)
        .and_then(|entry| entry.value.as_u32())
        .map(u64::from)
        .unwrap_or(GGUF_DEFAULT_ALIGNMENT);

    if alignment == 0 {
        return Err(GgufError::format("invalid zero gguf alignment"));
    }

    let mut tensors = Vec::with_capacity(n_tensors as usize);
    for _ in 0..n_tensors as usize {
        let name = read_key_string(&mut reader)?;
        let n_dims = read_u32(&mut reader)?;
        if n_dims == 0 || n_dims > 4 {
            return Err(GgufError::format(format!(
                "invalid tensor rank {} for '{}'",
                n_dims, name
            )));
        }

        let mut dimensions = Vec::with_capacity(n_dims as usize);
        for _ in 0..n_dims as usize {
            let dim = read_u64_from_i64(&mut reader)?;
            dimensions.push(dim);
        }

        let ggml_type = read_i32(&mut reader)?;
        let tensor_type = TensorType::from_ggml_type(ggml_type as u32).ok_or_else(|| {
            GgufError::unsupported(format!(
                "unsupported ggml tensor type {} for '{}'",
                ggml_type, name
            ))
        })?;
        let offset = read_u64(&mut reader)?;
        let size_bytes = ggml_tensor_size_bytes(tensor_type, &dimensions)?;

        tensors.push(GgufTensorInfo {
            name,
            dimensions,
            tensor_type,
            offset,
            size_bytes,
        });
    }

    let data_offset = align_up(reader.stream_position()?, alignment)?;

    for tensor in &tensors {
        let start = tensor.absolute_offset(data_offset)?;
        let end = start.checked_add(tensor.size_bytes).ok_or_else(|| {
            GgufError::format(format!(
                "overflow computing tensor end for '{}'",
                tensor.name
            ))
        })?;
        if end > file_size {
            return Err(GgufError::format(format!(
                "tensor '{}' extends beyond file bounds: end={} file_size={}",
                tensor.name, end, file_size
            )));
        }
    }

    Ok(RawGgufShard {
        path,
        file_size,
        version,
        alignment,
        data_offset,
        kv,
        kv_index,
        tensors,
    })
}

fn optional_u16_meta(shard: &RawGgufShard, key: &str) -> Result<Option<u16>> {
    let Some(value) = shard.get_value(key) else {
        return Ok(None);
    };
    let n = value_as_u64_integral(value, key)?;
    let v = u16::try_from(n).map_err(|_| {
        GgufError::format(format!(
            "gguf key '{}' value {} exceeds u16 range",
            key, n
        ))
    })?;
    Ok(Some(v))
}

fn optional_u64_meta(shard: &RawGgufShard, key: &str) -> Result<Option<u64>> {
    let Some(value) = shard.get_value(key) else {
        return Ok(None);
    };
    Ok(Some(value_as_u64_integral(value, key)?))
}

fn value_as_u64_integral(value: &GgufValue, key: &str) -> Result<u64> {
    match value {
        GgufValue::Uint8(v) => Ok(u64::from(*v)),
        GgufValue::Int8(v) => u64::try_from(*v).map_err(|_| {
            GgufError::format(format!("gguf key '{}' value {} must be non-negative", key, v))
        }),
        GgufValue::Uint16(v) => Ok(u64::from(*v)),
        GgufValue::Int16(v) => u64::try_from(*v).map_err(|_| {
            GgufError::format(format!("gguf key '{}' value {} must be non-negative", key, v))
        }),
        GgufValue::Uint32(v) => Ok(u64::from(*v)),
        GgufValue::Int32(v) => u64::try_from(*v).map_err(|_| {
            GgufError::format(format!("gguf key '{}' value {} must be non-negative", key, v))
        }),
        GgufValue::Uint64(v) => Ok(*v),
        GgufValue::Int64(v) => u64::try_from(*v).map_err(|_| {
            GgufError::format(format!("gguf key '{}' value {} must be non-negative", key, v))
        }),
        other => Err(GgufError::format(format!(
            "gguf key '{}' has type {}, expected integral scalar",
            key,
            other.value_type().name()
        ))),
    }
}

fn align_up(value: u64, alignment: u64) -> Result<u64> {
    let rem = value % alignment;
    if rem == 0 {
        return Ok(value);
    }
    value
        .checked_add(alignment - rem)
        .ok_or_else(|| GgufError::format("overflow while aligning gguf data offset"))
}

fn ggml_tensor_size_bytes(tensor_type: TensorType, dimensions: &[u64]) -> Result<u64> {
    if dimensions.is_empty() {
        return Err(GgufError::format(
            "tensor must have at least one dimension",
        ));
    }

    let block_elems = block_elements(tensor_type.ggml_type()) as u64;
    let block_bytes = block_size(tensor_type.ggml_type()) as u64;
    let row_blocks = dimensions[0]
        .checked_add(block_elems - 1)
        .ok_or_else(|| GgufError::format("overflow computing row blocks"))?
        / block_elems;
    let row_size = row_blocks
        .checked_mul(block_bytes)
        .ok_or_else(|| GgufError::format("overflow computing row size"))?;

    dimensions[1..].iter().try_fold(row_size, |acc, &dim| {
        acc.checked_mul(dim)
            .ok_or_else(|| GgufError::format("overflow computing tensor size"))
    })
}

fn read_value(reader: &mut impl Read, value_type: GgufType) -> Result<GgufValue> {
    Ok(match value_type {
        GgufType::Uint8 => GgufValue::Uint8(read_u8(reader)?),
        GgufType::Int8 => GgufValue::Int8(read_i8(reader)?),
        GgufType::Uint16 => GgufValue::Uint16(read_u16(reader)?),
        GgufType::Int16 => GgufValue::Int16(read_i16(reader)?),
        GgufType::Uint32 => GgufValue::Uint32(read_u32(reader)?),
        GgufType::Int32 => GgufValue::Int32(read_i32(reader)?),
        GgufType::Float32 => GgufValue::Float32(read_f32(reader)?),
        GgufType::Bool => GgufValue::Bool(read_bool(reader)?),
        GgufType::String => GgufValue::String(read_value_string(reader)?),
        GgufType::Array => {
            let array_type_raw = read_i32(reader)?;
            let array_type = GgufType::from_i32(array_type_raw).ok_or_else(|| {
                GgufError::format(format!("invalid gguf array type {}", array_type_raw))
            })?;
            if array_type == GgufType::Array {
                return Err(GgufError::unsupported(
                    "nested gguf arrays are not supported",
                ));
            }
            let count = read_u64(reader)?;
            if count > GGUF_MAX_ARRAY_ELEMENTS {
                return Err(GgufError::format(format!(
                    "gguf array too large: {} elements",
                    count
                )));
            }
            GgufValue::Array(read_array(reader, array_type, count as usize)?)
        }
        GgufType::Uint64 => GgufValue::Uint64(read_u64(reader)?),
        GgufType::Int64 => GgufValue::Int64(read_i64(reader)?),
        GgufType::Float64 => GgufValue::Float64(read_f64(reader)?),
    })
}

fn read_array(reader: &mut impl Read, array_type: GgufType, count: usize) -> Result<GgufArray> {
    Ok(match array_type {
        GgufType::Uint8 => GgufArray::Uint8(read_n(reader, count, read_u8)?),
        GgufType::Int8 => GgufArray::Int8(read_n(reader, count, read_i8)?),
        GgufType::Uint16 => GgufArray::Uint16(read_n(reader, count, read_u16)?),
        GgufType::Int16 => GgufArray::Int16(read_n(reader, count, read_i16)?),
        GgufType::Uint32 => GgufArray::Uint32(read_n(reader, count, read_u32)?),
        GgufType::Int32 => GgufArray::Int32(read_n(reader, count, read_i32)?),
        GgufType::Float32 => GgufArray::Float32(read_n(reader, count, read_f32)?),
        GgufType::Bool => GgufArray::Bool(read_n(reader, count, read_bool)?),
        GgufType::String => GgufArray::String(read_n(reader, count, read_value_string)?),
        GgufType::Uint64 => GgufArray::Uint64(read_n(reader, count, read_u64)?),
        GgufType::Int64 => GgufArray::Int64(read_n(reader, count, read_i64)?),
        GgufType::Float64 => GgufArray::Float64(read_n(reader, count, read_f64)?),
        GgufType::Array => {
            return Err(GgufError::unsupported(
                "nested gguf arrays are not supported",
            ))
        }
    })
}

fn read_n<R: Read, T>(
    reader: &mut R,
    count: usize,
    mut read_one: impl FnMut(&mut R) -> Result<T>,
) -> Result<Vec<T>> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_one(reader)?);
    }
    Ok(out)
}

fn read_key_string(reader: &mut impl Read) -> Result<String> {
    let bytes = read_value_string(reader)?;
    bytes
        .try_utf8()
        .map(|s| s.to_owned())
        .map_err(|err| GgufError::format(format!("invalid utf-8 gguf key: {}", err)))
}

fn read_value_string(reader: &mut impl Read) -> Result<GgufString> {
    let len = read_u64(reader)?;
    if len > GGUF_MAX_STRING_LENGTH {
        return Err(GgufError::format(format!(
            "gguf string too large: {} bytes",
            len
        )));
    }
    let mut bytes = vec![0u8; len as usize];
    reader.read_exact(&mut bytes)?;
    Ok(GgufString::new(bytes))
}

fn read_bool(reader: &mut impl Read) -> Result<bool> {
    Ok(read_i8(reader)? != 0)
}

fn read_u8(reader: &mut impl Read) -> Result<u8> {
    let mut buf = [0u8; 1];
    reader.read_exact(&mut buf)?;
    Ok(buf[0])
}

fn read_i8(reader: &mut impl Read) -> Result<i8> {
    Ok(read_u8(reader)? as i8)
}

fn read_u16(reader: &mut impl Read) -> Result<u16> {
    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf)?;
    Ok(u16::from_le_bytes(buf))
}

fn read_i16(reader: &mut impl Read) -> Result<i16> {
    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf)?;
    Ok(i16::from_le_bytes(buf))
}

fn read_u32(reader: &mut impl Read) -> Result<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_i32(reader: &mut impl Read) -> Result<i32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(i32::from_le_bytes(buf))
}

fn read_f32(reader: &mut impl Read) -> Result<f32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(f32::from_le_bytes(buf))
}

fn read_u64(reader: &mut impl Read) -> Result<u64> {
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_i64(reader: &mut impl Read) -> Result<i64> {
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;
    Ok(i64::from_le_bytes(buf))
}

fn read_u64_from_i64(reader: &mut impl Read) -> Result<u64> {
    let value = read_i64(reader)?;
    if value < 0 {
        return Err(GgufError::format(format!(
            "negative tensor dimension {}",
            value
        )));
    }
    Ok(value as u64)
}

fn read_f64(reader: &mut impl Read) -> Result<f64> {
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;
    Ok(f64::from_le_bytes(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::gguf_write::{create, write_range, TensorSpec};
    use crate::quant::ggml_type_name;
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "makepad-gguf-{}-{}-{}",
                prefix,
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_test_shard(
        path: &Path,
        kv: &[GgufKeyValue],
        tensors: &[(&str, Vec<u64>, TensorType, Vec<u8>)],
    ) {
        let specs: Vec<TensorSpec> = tensors
            .iter()
            .map(|(name, dims, ty, _)| TensorSpec {
                name: (*name).to_owned(),
                dimensions: dims.clone(),
                tensor_type: *ty,
            })
            .collect();
        let layout = create(path, kv, &specs).expect("create gguf shard");
        let mut file = OpenOptions::new().write(true).open(path).expect("open shard");
        for (idx, (_, _, _, bytes)) in tensors.iter().enumerate() {
            write_range(&mut file, &layout, idx, 0, bytes).expect("write shard tensor");
        }
    }

    #[test]
    fn ggml_tensor_size_for_q5_k_matches_known_shape() {
        let ty = TensorType::Q5K;
        let dims = [2048_u64, 512_u64];
        let size = ggml_tensor_size_bytes(ty, &dims).unwrap();
        assert_eq!(size, 720_896);
    }

    #[test]
    fn align_up_rounds_to_multiple() {
        assert_eq!(align_up(33, 32).unwrap(), 64);
        assert_eq!(align_up(64, 32).unwrap(), 64);
    }

    #[test]
    fn tensor_type_names_are_available() {
        assert_eq!(ggml_type_name(TensorType::Q5K.ggml_type()), "q5_K");
    }

    #[test]
    fn split_filename_parses_standard_and_rejects_invalid() {
        let parsed = SplitFilename::parse(Path::new("/models/qwen4-bf16-00001-of-00005.gguf"))
            .expect("standard llama.cpp split name");
        assert_eq!(parsed.prefix, "qwen4-bf16");
        assert_eq!(parsed.index_1based, 1);
        assert_eq!(parsed.total, 5);
        assert_eq!(
            parsed.shard_path(3),
            PathBuf::from("/models/qwen4-bf16-00004-of-00005.gguf")
        );

        let with_of = SplitFilename::parse(Path::new("best-of-class-00002-of-00002.gguf"))
            .expect("prefix containing -of-");
        assert_eq!(with_of.prefix, "best-of-class");
        assert_eq!(with_of.index_1based, 2);
        assert_eq!(with_of.total, 2);
        assert_eq!(
            with_of.shard_path(0),
            PathBuf::from("best-of-class-00001-of-00002.gguf")
        );

        assert!(SplitFilename::parse(Path::new("single.gguf")).is_none());
        assert!(SplitFilename::parse(Path::new("bad-00000-of-00002.gguf")).is_none());
        assert!(SplitFilename::parse(Path::new("bad-00003-of-00002.gguf")).is_none());
    }

    #[test]
    fn two_shard_split_gguf_round_trips_metadata_and_tensors() {
        let dir = TempDir::new("split-ok");
        let shard0 = dir.0.join("toy-model-00001-of-00002.gguf");
        let shard1 = dir.0.join("toy-model-00002-of-00002.gguf");

        let w0_bytes: Vec<u8> = [1.5f32, -2.25, 3.0, 4.75]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let w1_bytes: Vec<u8> = [10.0f32, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();

        write_test_shard(
            &shard0,
            &[
                GgufKeyValue {
                    key: "general.architecture".to_owned(),
                    value: GgufValue::String(GgufString::new(b"toy".to_vec())),
                },
                GgufKeyValue {
                    key: "split.no".to_owned(),
                    value: GgufValue::Uint16(0),
                },
                GgufKeyValue {
                    key: "split.count".to_owned(),
                    value: GgufValue::Uint16(2),
                },
                GgufKeyValue {
                    key: "split.tensors.count".to_owned(),
                    value: GgufValue::Uint64(2),
                },
            ],
            &[("blk.0.weight", vec![4], TensorType::F32, w0_bytes.clone())],
        );
        write_test_shard(
            &shard1,
            &[
                GgufKeyValue {
                    key: "split.no".to_owned(),
                    value: GgufValue::Uint16(1),
                },
                GgufKeyValue {
                    key: "split.count".to_owned(),
                    value: GgufValue::Uint16(2),
                },
                GgufKeyValue {
                    key: "split.tensors.count".to_owned(),
                    value: GgufValue::Uint64(2),
                },
            ],
            &[("blk.1.weight", vec![4, 2], TensorType::F32, w1_bytes.clone())],
        );

        for open_path in [&shard0, &shard1] {
            let gguf = GgufFile::open(open_path).expect("open 2-shard gguf");
            assert!(gguf.is_split());
            assert_eq!(gguf.shard_count(), 2);
            assert_eq!(gguf.path, shard0);
            assert_eq!(
                gguf.require_value("general.architecture")
                    .unwrap()
                    .as_string()
                    .unwrap()
                    .try_utf8()
                    .unwrap(),
                "toy"
            );
            assert_eq!(gguf.tensors.len(), 2);
            assert_eq!(gguf.tensor_shard_index("blk.0.weight"), Some(0));
            assert_eq!(gguf.tensor_shard_index("blk.1.weight"), Some(1));
            assert_eq!(
                gguf.total_file_size(),
                gguf.shards[0].file_size + gguf.shards[1].file_size
            );
            assert_eq!(gguf.read_tensor_bytes("blk.0.weight").unwrap(), w0_bytes);
            assert_eq!(gguf.read_tensor_bytes("blk.1.weight").unwrap(), w1_bytes);
            assert_eq!(
                gguf.read_tensor_prefix("blk.1.weight", 8).unwrap(),
                &w1_bytes[..8]
            );
            assert!(gguf.tensor_summary("blk.1.weight").unwrap().contains("shard=1"));
        }
    }

    #[test]
    fn split_gguf_rejects_missing_shard_duplicate_tensors_and_count_mismatch() {
        let dir = TempDir::new("split-err");
        let missing0 = dir.0.join("missing-00001-of-00002.gguf");
        write_test_shard(
            &missing0,
            &[
                GgufKeyValue {
                    key: "split.no".to_owned(),
                    value: GgufValue::Uint16(0),
                },
                GgufKeyValue {
                    key: "split.count".to_owned(),
                    value: GgufValue::Uint16(2),
                },
            ],
            &[("w0", vec![4], TensorType::F32, vec![0u8; 16])],
        );
        let err = GgufFile::open(&missing0).unwrap_err().to_string();
        assert!(err.contains("missing gguf split shard 2 of 2"), "{err}");

        let dup0 = dir.0.join("dup-00001-of-00002.gguf");
        let dup1 = dir.0.join("dup-00002-of-00002.gguf");
        for (path, no) in [(&dup0, 0u16), (&dup1, 1u16)] {
            write_test_shard(
                path,
                &[
                    GgufKeyValue {
                        key: "split.no".to_owned(),
                        value: GgufValue::Uint16(no),
                    },
                    GgufKeyValue {
                        key: "split.count".to_owned(),
                        value: GgufValue::Uint16(2),
                    },
                ],
                &[("same.weight", vec![4], TensorType::F32, vec![0u8; 16])],
            );
        }
        let err = GgufFile::open(&dup0).unwrap_err().to_string();
        assert!(err.contains("duplicate tensor 'same.weight'"), "{err}");

        let bad_count0 = dir.0.join("count-00001-of-00002.gguf");
        let bad_count1 = dir.0.join("count-00002-of-00002.gguf");
        write_test_shard(
            &bad_count0,
            &[
                GgufKeyValue {
                    key: "split.no".to_owned(),
                    value: GgufValue::Uint16(0),
                },
                GgufKeyValue {
                    key: "split.count".to_owned(),
                    value: GgufValue::Uint16(2),
                },
                GgufKeyValue {
                    key: "split.tensors.count".to_owned(),
                    value: GgufValue::Uint32(99),
                },
            ],
            &[("a", vec![4], TensorType::F32, vec![0u8; 16])],
        );
        write_test_shard(
            &bad_count1,
            &[
                GgufKeyValue {
                    key: "split.no".to_owned(),
                    value: GgufValue::Uint16(1),
                },
                GgufKeyValue {
                    key: "split.count".to_owned(),
                    value: GgufValue::Uint16(2),
                },
            ],
            &[("b", vec![4], TensorType::F32, vec![0u8; 16])],
        );
        let err = GgufFile::open(&bad_count0).unwrap_err().to_string();
        assert!(err.contains("split gguf tensor count mismatch"), "{err}");
    }
}
