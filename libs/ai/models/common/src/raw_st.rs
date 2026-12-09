//! Dtype-agnostic safetensors header (accepts F8_E4M3 as a raw string).
//! Shared by FLUX.2 and H3 NVFP4 so those crates do not cycle.

use crate::error::{DiffusionError, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// --- dtype-agnostic safetensors header reader -----------------------------------

/// One tensor entry from a raw safetensors header. `dtype` is the verbatim
/// header string ("BF16", "F32", "F8_E4M3", ...) — unlike the mlx reader
/// this makes no dtype support claim, so fp8-quantized files (which
/// `MlxSafetensorsHeader` rejects) can still be inspected and indexed for
/// the dequant-at-load path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flux2TensorInfo {
    pub dtype: String,
    pub shape: Vec<u64>,
    /// Byte span within the data section (start, end).
    pub data_offsets: (u64, u64),
}

/// Raw safetensors header of a (possibly fp8-quantized) single-file bundle.
pub struct Flux2SafetensorsHeader {
    pub path: PathBuf,
    pub header_len: u64,
    pub tensors: HashMap<String, Flux2TensorInfo>,
}

/// One JSON value of a safetensors header, numbers kept as their source text: a dim or an offset
/// is read as an integer straight from its digits, never through an f64 (so `8.0000000000000001`
/// is not 8, and every u64 is exact).
enum HeaderValue<'a> {
    Obj(Vec<(String, HeaderValue<'a>)>),
    Arr(Vec<HeaderValue<'a>>),
    Str(String),
    Num(&'a str),
    Lit,
}

impl HeaderValue<'_> {
    /// A whole number written as plain decimal digits (no sign, fraction, exponent or leading
    /// zero) that fits a u64.
    fn exact_u64(&self) -> Option<u64> {
        match self {
            HeaderValue::Num(text) if text.bytes().all(|b| b.is_ascii_digit()) && (*text == "0" || !text.starts_with('0')) => {
                text.parse().ok()
            }
            _ => None,
        }
    }
}

/// Nesting a header may use: a real one nests three deep (top, descriptor, shape); the bound only
/// keeps a hostile header from exhausting the stack.
const HEADER_MAX_DEPTH: usize = 64;

/// A strict RFC 8259 reader for the header alone (the shared `Json` reads numbers as f64, which
/// FLUX.2 and H3 keep using for everything else).
struct HeaderParser<'a> {
    text: &'a str,
    pos: usize,
    depth: usize,
}

type ParseResult<T> = std::result::Result<T, String>;

impl<'a> HeaderParser<'a> {
    fn parse(text: &'a str) -> ParseResult<HeaderValue<'a>> {
        let mut p = Self { text, pos: 0, depth: 0 };
        let value = p.value()?;
        p.ws();
        if p.pos != text.len() {
            return Err(p.fail("text after the header object"));
        }
        Ok(value)
    }

    fn fail(&self, what: &str) -> String {
        format!("safetensors header: {what} at byte {}", self.pos)
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let hit = self.peek() == Some(byte);
        self.pos += usize::from(hit);
        hit
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn value(&mut self) -> ParseResult<HeaderValue<'a>> {
        self.ws();
        match self.peek() {
            Some(open @ (b'{' | b'[')) => {
                if self.depth == HEADER_MAX_DEPTH {
                    return Err(self.fail("nesting too deep"));
                }
                self.depth += 1;
                self.pos += 1;
                let value = if open == b'{' { self.object() } else { self.array() };
                self.depth -= 1;
                value
            }
            Some(b'"') => self.string().map(HeaderValue::Str),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => {
                let word = ["true", "false", "null"].into_iter().find(|w| self.text[self.pos..].starts_with(w));
                let word = word.ok_or_else(|| self.fail("expected a value"))?;
                self.pos += word.len();
                Ok(HeaderValue::Lit)
            }
        }
    }

    fn object(&mut self) -> ParseResult<HeaderValue<'a>> {
        let mut fields = Vec::new();
        self.ws();
        if self.eat(b'}') {
            return Ok(HeaderValue::Obj(fields));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.fail("expected a key"));
            }
            let key = self.string()?;
            self.ws();
            if !self.eat(b':') {
                return Err(self.fail("expected ':'"));
            }
            fields.push((key, self.value()?));
            self.ws();
            if self.eat(b'}') {
                return Ok(HeaderValue::Obj(fields));
            }
            if !self.eat(b',') {
                return Err(self.fail("expected ',' or '}'"));
            }
        }
    }

    fn array(&mut self) -> ParseResult<HeaderValue<'a>> {
        let mut items = Vec::new();
        self.ws();
        if self.eat(b']') {
            return Ok(HeaderValue::Arr(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            if self.eat(b']') {
                return Ok(HeaderValue::Arr(items));
            }
            if !self.eat(b',') {
                return Err(self.fail("expected ',' or ']'"));
            }
        }
    }

    fn string(&mut self) -> ParseResult<String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let run = self.pos;
            while matches!(self.peek(), Some(b) if b != b'"' && b != b'\\' && b >= 0x20) {
                self.pos += 1;
            }
            out.push_str(&self.text[run..self.pos]);
            let escaped = match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    self.peek()
                }
                _ => return Err(self.fail("unterminated string or raw control character")),
            };
            self.pos += 1;
            out.push(match escaped {
                Some(b'"') => '"',
                Some(b'\\') => '\\',
                Some(b'/') => '/',
                Some(b'b') => '\u{8}',
                Some(b'f') => '\u{c}',
                Some(b'n') => '\n',
                Some(b'r') => '\r',
                Some(b't') => '\t',
                Some(b'u') => self.unicode()?,
                _ => return Err(self.fail("bad escape")),
            });
        }
    }

    fn hex4(&mut self) -> ParseResult<u32> {
        let digits = self.text.get(self.pos..self.pos + 4).filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
        let code = digits.and_then(|d| u32::from_str_radix(d, 16).ok()).ok_or_else(|| self.fail("bad \\u escape"))?;
        self.pos += 4;
        Ok(code)
    }

    /// After `\u`: one code point, a surrogate pair joined; a lone surrogate is refused.
    fn unicode(&mut self) -> ParseResult<char> {
        let high = self.hex4()?;
        let code = if (0xd800..0xdc00).contains(&high) {
            if !self.text[self.pos..].starts_with("\\u") {
                return Err(self.fail("lone surrogate"));
            }
            self.pos += 2;
            let low = self.hex4()?;
            if !(0xdc00..0xe000).contains(&low) {
                return Err(self.fail("lone surrogate"));
            }
            0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
        } else {
            high
        };
        char::from_u32(code).ok_or_else(|| self.fail("lone surrogate"))
    }

    /// RFC 8259's number grammar, kept as text.
    fn number(&mut self) -> ParseResult<HeaderValue<'a>> {
        let start = self.pos;
        self.eat(b'-');
        let int = self.pos;
        let n = self.digits();
        if n == 0 || (n > 1 && self.text.as_bytes()[int] == b'0') {
            return Err(self.fail("bad number"));
        }
        if self.eat(b'.') && self.digits() == 0 {
            return Err(self.fail("bad number"));
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            let _ = self.eat(b'+') || self.eat(b'-');
            if self.digits() == 0 {
                return Err(self.fail("bad number"));
            }
        }
        Ok(HeaderValue::Num(&self.text[start..self.pos]))
    }
}

/// One tensor's descriptor: each key once, a `dtype` string, whole dims and a `[start, end]`
/// byte span with `end >= start`. Unknown keys are allowed (and also must not repeat).
fn tensor_info(name: &str, value: &HeaderValue) -> Result<Flux2TensorInfo> {
    let HeaderValue::Obj(fields) = value else {
        return Err(DiffusionError::model(format!("{name} is not a tensor descriptor object")));
    };
    let mut seen = HashSet::with_capacity(fields.len());
    if let Some((key, _)) = fields.iter().find(|(key, _)| !seen.insert(key.as_str())) {
        return Err(DiffusionError::model(format!("safetensors header gives {name} \"{key}\" twice")));
    }
    let field = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    let Some(HeaderValue::Str(dtype)) = field("dtype") else {
        return Err(DiffusionError::model(format!("{name} has no dtype")));
    };
    let Some(HeaderValue::Arr(dims)) = field("shape") else {
        return Err(DiffusionError::model(format!("{name} has no shape")));
    };
    let shape = dims
        .iter()
        .map(|dim| dim.exact_u64().ok_or_else(|| DiffusionError::model(format!("{name} has a non-integer dim"))))
        .collect::<Result<Vec<u64>>>()?;
    let Some(HeaderValue::Arr(offsets)) = field("data_offsets").filter(|v| matches!(v, HeaderValue::Arr(o) if o.len() == 2)) else {
        return Err(DiffusionError::model(format!("{name} has no data_offsets")));
    };
    let (Some(start), Some(end)) = (offsets[0].exact_u64(), offsets[1].exact_u64()) else {
        return Err(DiffusionError::model(format!(
            "{name} has malformed data_offsets (whole, exact, non-negative integers only)"
        )));
    };
    if end < start {
        return Err(DiffusionError::model(format!("{name} has malformed data_offsets")));
    }
    Ok(Flux2TensorInfo { dtype: dtype.clone(), shape, data_offsets: (start, end) })
}

impl Flux2SafetensorsHeader {
    /// Reads and checks the header: it must lie within the file (checked before it is
    /// allocated), be strict JSON naming each tensor (and `__metadata__`) once, each descriptor
    /// key once, and give every dim and offset as plain decimal digits that fit a u64.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        use std::io::Read;
        let path = path.as_ref().to_path_buf();
        let mut file = std::fs::File::open(&path)
            .map_err(|err| DiffusionError::io(&path, err.to_string()))?;
        let file_len = file
            .metadata()
            .map_err(|err| DiffusionError::io(&path, err.to_string()))?
            .len();
        let mut len_bytes = [0_u8; 8];
        file.read_exact(&mut len_bytes)
            .map_err(|err| DiffusionError::io(&path, err.to_string()))?;
        let header_len = u64::from_le_bytes(len_bytes);
        if header_len > 256 * 1024 * 1024 {
            return Err(DiffusionError::model(format!(
                "implausible safetensors header length {header_len} in {}",
                path.display()
            )));
        }
        if header_len > file_len.saturating_sub(8) {
            return Err(DiffusionError::model(format!(
                "safetensors header of {header_len} bytes runs past the end of {} ({file_len} bytes)",
                path.display()
            )));
        }
        let mut header_bytes = vec![0_u8; header_len as usize];
        file.read_exact(&mut header_bytes)
            .map_err(|err| DiffusionError::io(&path, err.to_string()))?;
        let text = std::str::from_utf8(&header_bytes)
            .map_err(|err| DiffusionError::model(format!("header not utf-8: {err}")))?;
        let root = HeaderParser::parse(text).map_err(|msg| DiffusionError::json(&path, msg))?;
        let HeaderValue::Obj(entries) = root else {
            return Err(DiffusionError::model("safetensors header is not an object"));
        };
        let mut tensors = HashMap::with_capacity(entries.len());
        let mut metadata = false;
        for (name, value) in &entries {
            // Any JSON value (typically string to string); read, never used, once at most.
            let twice = if name == "__metadata__" {
                std::mem::replace(&mut metadata, true)
            } else {
                tensors.insert(name.clone(), tensor_info(name, value)?).is_some()
            };
            if twice {
                return Err(DiffusionError::model(format!(
                    "safetensors header names tensor {name} twice in {}",
                    path.display()
                )));
            }
        }
        Ok(Self {
            path,
            header_len,
            tensors,
        })
    }

    pub fn tensor(&self, name: &str) -> Option<&Flux2TensorInfo> {
        self.tensors.get(name)
    }

    pub fn has_tensor(&self, name: &str) -> bool {
        self.tensors.contains_key(name)
    }

    /// Byte offset of the tensor payload from the start of the file.
    pub fn file_offset(&self, info: &Flux2TensorInfo) -> u64 {
        8 + self.header_len + info.data_offsets.0
    }

    pub fn read_bytes(&self, name: &str) -> Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let info = self.tensor(name).ok_or_else(|| {
            DiffusionError::model(format!(
                "flux2 tensor '{name}' missing in {}",
                self.path.display()
            ))
        })?;
        let len = (info.data_offsets.1 - info.data_offsets.0) as usize;
        let mut file = std::fs::File::open(&self.path)
            .map_err(|err| DiffusionError::io(&self.path, err.to_string()))?;
        file.seek(SeekFrom::Start(self.file_offset(info)))
            .map_err(|err| DiffusionError::io(&self.path, err.to_string()))?;
        let mut bytes = vec![0_u8; len];
        file.read_exact(&mut bytes)
            .map_err(|err| DiffusionError::io(&self.path, err.to_string()))?;
        Ok(bytes)
    }

    /// Decode a tensor to f32. FP8-E4M3 weights are dequantized with an
    /// optional sibling `.weight_scale` (Comfy static-act-quant); without a
    /// scale the raw e4m3 mapping is used. Documented: Klein-4B official
    /// transformer is BF16; this path exists for the fp8mixed / Qwen3-FP8
    /// artifacts. Dequant-at-load is host-side and caches f16/f32, not an
    /// fp8 GEMM.
    pub fn read_f32(&self, name: &str) -> Result<Vec<f32>> {
        let info = self.tensor(name).ok_or_else(|| {
            DiffusionError::model(format!(
                "flux2 tensor '{name}' missing in {}",
                self.path.display()
            ))
        })?;
        let bytes = self.read_bytes(name)?;
        match info.dtype.as_str() {
            "F32" => Ok(bytes
                .chunks_exact(4)
                .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                .collect()),
            "BF16" => Ok(bytes
                .chunks_exact(2)
                .map(|chunk| {
                    let word = u16::from_le_bytes([chunk[0], chunk[1]]);
                    f32::from_bits((word as u32) << 16)
                })
                .collect()),
            "F16" => Ok(bytes
                .chunks_exact(2)
                .map(|chunk| {
                    let word = u16::from_le_bytes([chunk[0], chunk[1]]);
                    crate::f16_to_f32(word)
                })
                .collect()),
            "F8_E4M3" => {
                let scale = self
                    .tensor(&format!("{name}_scale"))
                    .or_else(|| self.tensor(&format!("{name}.weight_scale")))
                    .map(|_| self.read_f32(&format!("{name}_scale")).ok())
                    .flatten()
                    .or_else(|| self.read_f32(&format!("{name}.weight_scale")).ok())
                    .unwrap_or_else(|| vec![1.0]);
                let scale = scale.first().copied().unwrap_or(1.0);
                Ok(bytes
                    .iter()
                    .map(|&byte| crate::f8_e4m3_to_f32(byte) * scale)
                    .collect())
            }
            other => Err(DiffusionError::model(format!(
                "flux2 tensor '{name}' has unsupported dtype {other}"
            ))),
        }
    }

    /// Decode a rank-2 weight to IEEE f16 bytes (row-major). FP8 is
    /// dequantized through f32 then rounded to f16.
    pub fn read_f16_bytes(&self, name: &str) -> Result<Vec<u8>> {
        let values = self.read_f32(name)?;
        let mut out = Vec::with_capacity(values.len() * 2);
        for value in values {
            out.extend_from_slice(&crate::f32_to_f16(value).to_le_bytes());
        }
        Ok(out)
    }

    /// Decode a rank-2 weight to BF16 bytes (round-trip via f32).
    pub fn read_bf16_bytes(&self, name: &str) -> Result<Vec<u8>> {
        let info = self.tensor(name).ok_or_else(|| {
            DiffusionError::model(format!(
                "flux2 tensor '{name}' missing in {}",
                self.path.display()
            ))
        })?;
        if info.dtype == "BF16" {
            return self.read_bytes(name);
        }
        let values = self.read_f32(name)?;
        let mut out = Vec::with_capacity(values.len() * 2);
        for value in values {
            let bits = value.to_bits();
            let rounding = (bits >> 16) & 1;
            let word = ((bits + 0x7fff + rounding) >> 16) as u16;
            out.extend_from_slice(&word.to_le_bytes());
        }
        Ok(out)
    }
}

