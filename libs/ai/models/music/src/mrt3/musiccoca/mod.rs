#![forbid(unsafe_code)]

//! Pure-Rust MusicCoCa text & audio style conditioner (`#![forbid(unsafe_code)]`, zero
//! external crates, zero C++/TFLite dependencies).
//!
//! Parses optional on-disk `.tflite` FlatBuffer graphs and SentencePiece `.model` protobufs,
//! evaluates MusicCoCa text and reference-audio embeddings in pure Rust, caches repeated text
//! prompts in a bounded LRU cache, supports weighted text/audio embedding blending, and
//! quantizes the final embedding into 12 MuLan RVQ tokens via [`MulanRvqQuantizer`].

mod binding;
pub mod eval;
pub mod flatbuf;
pub mod frontend;
pub mod spm;
mod spm_norm;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_audit;
#[cfg(test)]
mod tests_builder;
#[cfg(test)]
mod tests_edges;

use self::binding::{
    bind_audio_graph, bind_text_graph, blend_embeddings_f64, extract_and_normalize_embedding,
    infer_output_embed_dim, l2_normalize_checked, resolve_graph, AudioBinding, TextBinding,
};
use self::eval::{check_host_bytes, PreparedSubgraph, TensorData, TensorValue};
use self::flatbuf::{TensorType, TfliteModel};
use self::frontend::AudioFrontendSpec;
use self::spm::SentencePieceTokenizer;
use super::style::{MulanRvqQuantizer, StyleConditioner, StyleResolution};
use super::{StyleBlendSource, StyleInput, WeightedStyle, MRT3_MULAN_CHANNELS};
use crate::{DiffusionError, Result as CrateResult};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEFAULT_PROMPT_CACHE_CAPACITY: usize = 128;
pub const DEFAULT_PROMPT_CACHE_MAX_KEY_BYTES: usize = 64 * 1024;
pub const DEFAULT_AUDIO_SAMPLE_RATE: u32 = 16_000;
const MAX_TFLITE_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SPM_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Typed errors returned by the pure-Rust MusicCoCa loader, tokenizer, and evaluator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicCoCaError {
    Io(String),
    MalformedFlatBuffer(String),
    MalformedProtobuf(String),
    UnsupportedOp {
        subgraph: usize,
        op_index: usize,
        code: i32,
        name: String,
        version: i32,
    },
    InvalidSignature(String),
    ShapeMismatch(String),
    NumericError(String),
    EvalError(String),
    AudioEncoderUnavailable,
    QuantizerUnavailable,
}

impl fmt::Display for MusicCoCaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "io error: {m}"),
            Self::MalformedFlatBuffer(m) => write!(f, "malformed tflite flatbuffer: {m}"),
            Self::MalformedProtobuf(m) => write!(f, "malformed sentencepiece protobuf: {m}"),
            Self::UnsupportedOp { subgraph, op_index, code, name, version } => write!(
                f,
                "unsupported tflite op {name} (code={code}, v{version}) at subgraph {subgraph} op {op_index}"
            ),
            Self::InvalidSignature(m) => write!(f, "invalid musiccoca signature: {m}"),
            Self::ShapeMismatch(m) => write!(f, "shape mismatch: {m}"),
            Self::NumericError(m) => write!(f, "numeric error: {m}"),
            Self::EvalError(m) => write!(f, "evaluator error: {m}"),
            Self::AudioEncoderUnavailable => write!(f, "musiccoca audio encoder is not loaded"),
            Self::QuantizerUnavailable => write!(f, "mulan RVQ quantizer is not loaded"),
        }
    }
}

impl std::error::Error for MusicCoCaError {}

impl From<MusicCoCaError> for DiffusionError {
    fn from(err: MusicCoCaError) -> Self {
        DiffusionError::model(format!("mrt3 musiccoca: {err}"))
    }
}

/// Optional on-disk asset paths for MusicCoCa.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicCoCaAssets {
    pub text_tflite: PathBuf,
    pub audio_tflite: Option<PathBuf>,
    pub spm_model: PathBuf,
}

impl MusicCoCaAssets {
    /// Discovers optional MusicCoCa files inside `dir` (typically `<root>/resources/musiccoca`).
    ///
    /// - Returns `Ok(None)` if `dir` does not exist or is completely empty.
    /// - Returns `Err(...)` on I/O errors (such as permission denied) or when `dir` contains
    ///   files but is missing a required asset (text `.tflite` or SentencePiece `.model`).
    pub fn discover_in_dir(dir: &Path) -> Result<Option<Self>, MusicCoCaError> {
        let meta = match std::fs::metadata(dir) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(MusicCoCaError::Io(format!("{}: {e}", dir.display()))),
        };
        if !meta.is_dir() {
            return Err(MusicCoCaError::Io(format!(
                "{} exists but is not a directory",
                dir.display()
            )));
        }
        let mut has_any_entry = false;
        let read_dir = std::fs::read_dir(dir)
            .map_err(|e| MusicCoCaError::Io(format!("{}: {e}", dir.display())))?;
        for entry in read_dir {
            let entry = entry.map_err(|e| MusicCoCaError::Io(format!("{}: {e}", dir.display())))?;
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with('.') {
                has_any_entry = true;
                break;
            }
        }
        if !has_any_entry {
            return Ok(None);
        }

        let pick = |candidates: &[&str]| -> Result<Option<PathBuf>, MusicCoCaError> {
            for c in candidates {
                let p = dir.join(c);
                match std::fs::metadata(&p) {
                    Ok(m) if m.is_file() => return Ok(Some(p)),
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(MusicCoCaError::Io(format!("{}: {e}", p.display()))),
                }
            }
            Ok(None)
        };
        let text_tflite = pick(&[
            "text_encoder.tflite",
            "musiccoca_text.tflite",
            "musiccoca.tflite",
        ])?
        .ok_or_else(|| {
            MusicCoCaError::Io(format!(
                "incomplete musiccoca directory {}: missing text_encoder.tflite (or musiccoca_text.tflite / musiccoca.tflite)",
                dir.display()
            ))
        })?;
        let spm_model = pick(&[
            "spm.model",
            "sentencepiece.model",
            "tokenizer.model",
            "vocab.model",
        ])?
        .ok_or_else(|| {
            MusicCoCaError::Io(format!(
                "incomplete musiccoca directory {}: missing spm.model (or sentencepiece.model / tokenizer.model)",
                dir.display()
            ))
        })?;
        let audio_tflite = pick(&["audio_encoder.tflite", "musiccoca_audio.tflite"])?;
        Ok(Some(Self {
            text_tflite,
            audio_tflite,
            spm_model,
        }))
    }
}

fn read_bounded_file(path: &Path, max_bytes: u64, what: &str) -> Result<Vec<u8>, MusicCoCaError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| MusicCoCaError::Io(format!("{}: {e}", path.display())))?;
    let len = meta.len();
    if len > max_bytes {
        return Err(MusicCoCaError::Io(format!(
            "{} size {len} exceeds {what} limit {max_bytes} bytes",
            path.display()
        )));
    }
    check_host_bytes(len, what)?;
    std::fs::read(path).map_err(|e| MusicCoCaError::Io(format!("{}: {e}", path.display())))
}

/// Configuration for [`MusicCoCaConditioner`].
#[derive(Clone, Debug, PartialEq)]
pub struct MusicCoCaConfig {
    pub text_signature: Option<String>,
    pub audio_signature: Option<String>,
    /// Fixed sequence length override; `None` reads the graph's static input tensor dimension.
    pub text_seq_len: Option<usize>,
    pub add_bos: bool,
    pub add_eos: bool,
    pub pad_id: Option<i32>,
    /// Explicit audio frontend contract; `None` derives from the audio graph's validated input shape.
    pub audio_frontend: Option<AudioFrontendSpec>,
    pub audio_sample_rate_hz: u32,
    pub prompt_cache_capacity: usize,
    pub prompt_cache_max_key_bytes: usize,
}

impl Default for MusicCoCaConfig {
    fn default() -> Self {
        Self {
            text_signature: None,
            audio_signature: None,
            text_seq_len: None,
            add_bos: false,
            add_eos: true,
            pad_id: None,
            audio_frontend: None,
            audio_sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE,
            prompt_cache_capacity: DEFAULT_PROMPT_CACHE_CAPACITY,
            prompt_cache_max_key_bytes: DEFAULT_PROMPT_CACHE_MAX_KEY_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub capacity: usize,
    pub key_bytes: usize,
}

struct PromptLruCache {
    capacity: usize,
    max_key_bytes: usize,
    used_key_bytes: usize,
    entries: Vec<(String, Arc<[f32]>)>,
    hits: u64,
    misses: u64,
}

impl PromptLruCache {
    fn new(capacity: usize, max_key_bytes: usize) -> Self {
        Self {
            capacity,
            max_key_bytes,
            used_key_bytes: 0,
            entries: Vec::with_capacity(capacity.min(256)),
            hits: 0,
            misses: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<[f32]>> {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == key) {
            self.hits += 1;
            let item = self.entries.remove(pos);
            let val = Arc::clone(&item.1);
            self.entries.push(item);
            Some(val)
        } else {
            self.misses += 1;
            None
        }
    }

    fn insert(&mut self, key: String, val: Arc<[f32]>) {
        if self.capacity == 0 || key.len() > self.max_key_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            let removed = self.entries.remove(pos);
            self.used_key_bytes = self.used_key_bytes.saturating_sub(removed.0.len());
        }
        while self.entries.len() >= self.capacity
            || self.used_key_bytes.saturating_add(key.len()) > self.max_key_bytes
        {
            if self.entries.is_empty() {
                break;
            }
            let evicted = self.entries.remove(0);
            self.used_key_bytes = self.used_key_bytes.saturating_sub(evicted.0.len());
        }
        self.used_key_bytes = self.used_key_bytes.saturating_add(key.len());
        self.entries.push((key, val));
    }

    fn stats(&self) -> PromptCacheStats {
        PromptCacheStats {
            hits: self.hits,
            misses: self.misses,
            entries: self.entries.len(),
            capacity: self.capacity,
            key_bytes: self.used_key_bytes,
        }
    }
}

/// Pure-Rust MusicCoCa conditioner implementing [`StyleConditioner`].
pub struct MusicCoCaConditioner {
    tokenizer: SentencePieceTokenizer,
    text: TextBinding,
    audio: Option<AudioBinding>,
    config: MusicCoCaConfig,
    embed_dim: usize,
    mulan_rvq: Option<Arc<MulanRvqQuantizer>>,
    presets: Vec<(String, [i32; MRT3_MULAN_CHANNELS])>,
    prompt_cache: Mutex<PromptLruCache>,
}

impl MusicCoCaConditioner {
    pub fn load_from_dir(
        dir: &Path,
        mulan_rvq: Option<Arc<MulanRvqQuantizer>>,
        config: MusicCoCaConfig,
    ) -> Result<Option<Self>, MusicCoCaError> {
        let Some(assets) = MusicCoCaAssets::discover_in_dir(dir)? else {
            return Ok(None);
        };
        Self::load_assets(&assets, mulan_rvq, config).map(Some)
    }

    pub fn load_assets(
        assets: &MusicCoCaAssets,
        mulan_rvq: Option<Arc<MulanRvqQuantizer>>,
        config: MusicCoCaConfig,
    ) -> Result<Self, MusicCoCaError> {
        let text_bytes: Arc<[u8]> =
            read_bounded_file(&assets.text_tflite, MAX_TFLITE_FILE_BYTES, "text tflite")?.into();
        let audio_bytes: Option<Arc<[u8]>> = match &assets.audio_tflite {
            Some(p) => Some(read_bounded_file(p, MAX_TFLITE_FILE_BYTES, "audio tflite")?.into()),
            None => None,
        };
        let spm_bytes =
            read_bounded_file(&assets.spm_model, MAX_SPM_FILE_BYTES, "sentencepiece model")?;
        Self::from_bytes(text_bytes, audio_bytes, &spm_bytes, mulan_rvq, config)
    }

    /// Unified preparation path shared by directory loading, explicit paths, and in-memory tests.
    pub fn from_bytes(
        text_tflite: Arc<[u8]>,
        audio_tflite: Option<Arc<[u8]>>,
        spm_proto: &[u8],
        mulan_rvq: Option<Arc<MulanRvqQuantizer>>,
        config: MusicCoCaConfig,
    ) -> Result<Self, MusicCoCaError> {
        let tokenizer = SentencePieceTokenizer::from_proto_bytes(spm_proto)?;
        let text_model = Arc::new(TfliteModel::parse(text_tflite)?);
        let text_graph = resolve_graph(
            &text_model,
            config.text_signature.as_deref(),
            &["encode_text", "text", "serving_default"],
        )?;
        let embed_dim = mulan_rvq
            .as_ref()
            .map(|q| q.dim())
            .or_else(|| infer_output_embed_dim(&text_graph).ok())
            .ok_or_else(|| {
                MusicCoCaError::InvalidSignature("unable to determine MusicCoCa embedding dim".into())
            })?;
        let text = bind_text_graph(text_graph, embed_dim, &config)?;

        let audio = if let Some(audio_bytes) = audio_tflite {
            let audio_model = Arc::new(TfliteModel::parse(audio_bytes)?);
            let audio_graph = resolve_graph(
                &audio_model,
                config.audio_signature.as_deref(),
                &["encode_audio", "audio", "serving_default"],
            )?;
            Some(bind_audio_graph(audio_graph, embed_dim, &config)?)
        } else if let Some(sig_key) = config.audio_signature.as_deref() {
            let audio_graph = PreparedSubgraph::prepare(Arc::clone(&text_model), Some(sig_key))?;
            Some(bind_audio_graph(audio_graph, embed_dim, &config)?)
        } else if let Some(sig) = text_model
            .find_signature("encode_audio")
            .or_else(|| text_model.find_signature("audio"))
        {
            let audio_graph =
                PreparedSubgraph::prepare(Arc::clone(&text_model), Some(&sig.signature_key))?;
            Some(bind_audio_graph(audio_graph, embed_dim, &config)?)
        } else {
            None
        };

        let cache_cap = config.prompt_cache_capacity;
        let cache_bytes = config.prompt_cache_max_key_bytes;
        Ok(Self {
            tokenizer,
            text,
            audio,
            config,
            embed_dim,
            mulan_rvq,
            presets: Vec::new(),
            prompt_cache: Mutex::new(PromptLruCache::new(cache_cap, cache_bytes)),
        })
    }

    pub fn with_preset(mut self, name: impl Into<String>, tokens: [i32; MRT3_MULAN_CHANNELS]) -> Self {
        self.presets.push((name.into(), tokens));
        self
    }

    pub fn has_audio_encoder(&self) -> bool {
        self.audio.is_some()
    }

    pub fn embed_dim(&self) -> usize {
        self.embed_dim
    }

    pub fn tokenizer(&self) -> &SentencePieceTokenizer {
        &self.tokenizer
    }

    pub fn prompt_cache_stats(&self) -> PromptCacheStats {
        self.prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats()
    }

    /// Pre-encodes `prompt` off the live audio path so subsequent live frames hit the LRU cache.
    pub fn warm_text(&self, prompt: &str) -> Result<(), MusicCoCaError> {
        let _ = self.encode_text(prompt)?;
        Ok(())
    }

    /// Encode free-form text into an L2-normalized embedding (cached in bounded LRU).
    pub fn encode_text(&self, prompt: &str) -> Result<Vec<f32>, MusicCoCaError> {
        let key = prompt.trim();
        if key.is_empty() {
            return Err(MusicCoCaError::EvalError("empty text style prompt".into()));
        }
        if let Some(cached) = self
            .prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return Ok(cached.to_vec());
        }

        let (ids, valid_len) = self.tokenizer.encode_padded_with_len(
            key,
            self.text.seq_len,
            self.config.add_bos,
            self.config.add_eos,
            self.config.pad_id,
        )?;
        let in_shape = if self.text.rank1 {
            vec![self.text.seq_len]
        } else {
            vec![1, self.text.seq_len]
        };
        let id_tensor = match self.text.id_dtype {
            TensorType::Int32 => TensorValue::from_i32(in_shape.clone(), ids)?,
            TensorType::Int64 => {
                TensorValue::from_i64(in_shape.clone(), ids.into_iter().map(i64::from).collect())?
            }
            other => {
                return Err(MusicCoCaError::InvalidSignature(format!(
                    "unsupported text token dtype {other:?}"
                )));
            }
        };
        let graph_inputs = if let (Some(ms), Some(mask_ty)) =
            (self.text.mask_slot, self.text.mask_dtype)
        {
            let mask_bools: Vec<bool> = (0..self.text.seq_len).map(|i| i < valid_len).collect();
            let mask_tensor = match mask_ty {
                TensorType::Int32 => TensorValue::from_i32(
                    in_shape,
                    mask_bools.iter().map(|&b| i32::from(b)).collect(),
                )?,
                TensorType::Int64 => TensorValue::from_i64(
                    in_shape,
                    mask_bools.iter().map(|&b| i64::from(b)).collect(),
                )?,
                TensorType::Float32 => TensorValue::from_f32(
                    in_shape,
                    mask_bools.iter().map(|&b| if b { 1.0 } else { 0.0 }).collect(),
                )?,
                TensorType::Bool => TensorValue {
                    dtype: TensorType::Bool,
                    shape: in_shape,
                    data: TensorData::Bool(mask_bools),
                    quantization: None,
                },
                other => {
                    return Err(MusicCoCaError::InvalidSignature(format!(
                        "unsupported text mask dtype {other:?}"
                    )));
                }
            };
            if self.text.ids_slot == 0 && ms == 1 {
                vec![id_tensor, mask_tensor]
            } else {
                vec![mask_tensor, id_tensor]
            }
        } else {
            vec![id_tensor]
        };

        let outputs = self.text.graph.run(&graph_inputs)?;
        let emb = extract_and_normalize_embedding(outputs.first(), self.embed_dim, "text encoder")?;
        let arc: Arc<[f32]> = Arc::from(emb.as_slice());
        self.prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), arc);
        Ok(emb)
    }

    /// Encode reference audio into an L2-normalized embedding.
    pub fn encode_audio(
        &self,
        pcm_interleaved: &[f32],
        channels: usize,
        sample_rate_hz: u32,
    ) -> Result<Vec<f32>, MusicCoCaError> {
        let Some(ref audio) = self.audio else {
            return Err(MusicCoCaError::AudioEncoderUnavailable);
        };
        let (shape, data) = audio
            .frontend
            .prepare_input(pcm_interleaved, channels, sample_rate_hz)?;
        let input = TensorValue::from_f32(shape, data)?;
        let outputs = audio.graph.run(&[input])?;
        extract_and_normalize_embedding(outputs.first(), self.embed_dim, "audio encoder")
    }

    /// Scale-invariant weighted linear combination of embeddings followed by L2 normalization.
    pub fn blend_embeddings(weighted: &[(&[f32], f32)]) -> Result<Vec<f32>, MusicCoCaError> {
        blend_embeddings_f64(weighted)
    }

    /// Encode and blend a flat list of weighted style sources into one L2-normalized embedding.
    pub fn encode_weighted(&self, items: &[WeightedStyle]) -> Result<Vec<f32>, MusicCoCaError> {
        if items.is_empty() {
            return Err(MusicCoCaError::EvalError("weighted style blend is empty".into()));
        }
        let mut encoded: Vec<(Vec<f32>, f32)> = Vec::with_capacity(items.len());
        for item in items {
            if !item.weight.is_finite() {
                return Err(MusicCoCaError::NumericError(
                    "weighted blend has non-finite weight".into(),
                ));
            }
            if item.weight == 0.0 {
                continue;
            }
            let emb = match &item.source {
                StyleBlendSource::Text(prompt) => self.encode_text(prompt)?,
                StyleBlendSource::AudioRef {
                    pcm,
                    channels,
                    sample_rate_hz,
                } => self.encode_audio(pcm, *channels, *sample_rate_hz)?,
                StyleBlendSource::Embedding(raw) => {
                    if raw.len() != self.embed_dim || raw.iter().any(|v| !v.is_finite()) {
                        return Err(MusicCoCaError::ShapeMismatch(format!(
                            "blend embedding len {} != expected {} finite values",
                            raw.len(),
                            self.embed_dim
                        )));
                    }
                    let mut v = raw.to_vec();
                    l2_normalize_checked(&mut v, "blend input embedding")?;
                    v
                }
            };
            encoded.push((emb, item.weight));
        }
        if encoded.is_empty() {
            return Err(MusicCoCaError::NumericError(
                "weighted style blend has only zero weights".into(),
            ));
        }
        let refs: Vec<(&[f32], f32)> = encoded.iter().map(|(e, w)| (e.as_slice(), *w)).collect();
        Self::blend_embeddings(&refs)
    }

    fn quantize_embedding(&self, emb: &[f32]) -> Result<[i32; MRT3_MULAN_CHANNELS], MusicCoCaError> {
        let Some(ref q) = self.mulan_rvq else {
            return Err(MusicCoCaError::QuantizerUnavailable);
        };
        q.quantize(emb)
            .map_err(|e| MusicCoCaError::EvalError(e.to_string()))
    }
}

impl StyleConditioner for MusicCoCaConditioner {
    fn resolve(&self, input: &StyleInput) -> CrateResult<StyleResolution> {
        Ok(match input {
            StyleInput::Masked => StyleResolution::masked(None),
            StyleInput::Tokens(tokens) => StyleResolution {
                tokens: tokens.map(|t| t.max(-1)),
                resolved_preset: None,
                warning: None,
            },
            StyleInput::Embedding768(emb) => match self.quantize_embedding(emb) {
                Ok(tokens) => StyleResolution {
                    tokens,
                    resolved_preset: None,
                    warning: None,
                },
                Err(err) => StyleResolution::masked(Some(format!(
                    "style embedding ignored ({err}); using masked style"
                ))),
            },
            StyleInput::Preset(name) => {
                let key = name.trim();
                if key.len() >= 7 && key[..7].eq_ignore_ascii_case("tokens:") {
                    return Ok(StyleResolution::masked(Some(format!(
                        "malformed tokens: style prompt '{key}'; using masked style"
                    ))));
                }
                if let Some((n, tokens)) = self
                    .presets
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(key))
                {
                    StyleResolution {
                        tokens: *tokens,
                        resolved_preset: Some(n.clone()),
                        warning: None,
                    }
                } else {
                    match self.encode_text(key).and_then(|e| self.quantize_embedding(&e)) {
                        Ok(tokens) => StyleResolution {
                            tokens,
                            resolved_preset: None,
                            warning: None,
                        },
                        Err(err) => StyleResolution::masked(Some(format!(
                            "musiccoca text prompt '{key}' failed ({err}); using masked style"
                        ))),
                    }
                }
            }
            StyleInput::Text(prompt) => {
                match self.encode_text(prompt).and_then(|e| self.quantize_embedding(&e)) {
                    Ok(tokens) => StyleResolution {
                        tokens,
                        resolved_preset: None,
                        warning: None,
                    },
                    Err(err) => StyleResolution::masked(Some(format!(
                        "musiccoca text encoding failed ({err}); using masked style"
                    ))),
                }
            }
            StyleInput::AudioRef {
                pcm,
                channels,
                sample_rate_hz,
            } => match self
                .encode_audio(pcm, *channels, *sample_rate_hz)
                .and_then(|e| self.quantize_embedding(&e))
            {
                Ok(tokens) => StyleResolution {
                    tokens,
                    resolved_preset: None,
                    warning: None,
                },
                Err(err) => StyleResolution::masked(Some(format!(
                    "musiccoca audio encoding failed ({err}); using masked style"
                ))),
            },
            StyleInput::WeightedBlend(items) => {
                match self
                    .encode_weighted(items)
                    .and_then(|e| self.quantize_embedding(&e))
                {
                    Ok(tokens) => StyleResolution {
                        tokens,
                        resolved_preset: None,
                        warning: None,
                    },
                    Err(err) => StyleResolution::masked(Some(format!(
                        "musiccoca weighted blend failed ({err}); using masked style"
                    ))),
                }
            }
        })
    }
}
