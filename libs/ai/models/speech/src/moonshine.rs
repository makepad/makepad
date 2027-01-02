//! Moonshine speech-to-text (MIT): a small encoder-decoder transformer over
//! the raw 16 kHz waveform. The encoder is as long as the clip, so a short
//! wake phrase costs a few milliseconds on one CPU thread.
//!
//! [`Moonshine`] holds the weights, [`MoonshineState`] the caches and scratch.
//! A state that has heard a clip once decodes clips up to that length without
//! allocating, unless their text is longer.

#![forbid(unsafe_code)]

use makepad_ai_cpu_matrix::gemm_f32;
use makepad_ai_loader::{MlxDType, MlxSafetensorsHeader};
use makepad_micro_serde::*;
use std::cell::Cell;
use std::collections::HashMap;
use std::ops::{ControlFlow, Range};
use std::path::Path;

pub const MOONSHINE_SAMPLE_RATE: usize = 16_000;

/// The files of a model directory, under their published names.
pub const MOONSHINE_FILES: [&str; 3] = ["config.json", "tokenizer.json", "model.safetensors"];

const CONV1_KERNEL: usize = 127;
const CONV1_STRIDE: usize = 64;
const CONV2_KERNEL: usize = 7;
const CONV2_STRIDE: usize = 3;
const CONV3_KERNEL: usize = 3;
const CONV3_STRIDE: usize = 2;
/// Output frames convolved per product, which bounds the window scratch.
const CONV_BLOCK: usize = 32;
const NORM_EPS: f32 = 1e-5;

/// The shortest clip that yields one encoder frame.
const MIN_SAMPLES: usize = CONV1_KERNEL + CONV1_STRIDE * (CONV2_KERNEL - 1 + CONV2_STRIDE * (CONV3_KERNEL - 1));
/// Longer audio is read in windows. At this length the token limit reaches the
/// decoder's 194 positions.
const WINDOW_SAMPLES: usize = 28 * MOONSHINE_SAMPLE_RATE;
/// How far back from a full window to look for a pause to cut at.
const CUT_SEARCH_SAMPLES: usize = 4 * MOONSHINE_SAMPLE_RATE;
const CUT_FRAME: usize = MOONSHINE_SAMPLE_RATE / 10;

/// Quiet put around every window. The model misreads a word that starts at the
/// very first sample, as voice detection often cuts them.
const QUIET_MARGIN: usize = MOONSHINE_SAMPLE_RATE / 10;

/// The longest input of the encoder.
const MAX_ENCODED: usize = WINDOW_SAMPLES + 2 * QUIET_MARGIN;

/// The most a model may need, weights and working memory together. The
/// published ones stay under 400 MB.
const MAX_MEMORY: u64 = 1 << 30;

/// The published limit against runaway repetition is 6.5 tokens per second.
/// The headroom keeps fast one-second commands whole.
const TOKENS_PER_SECOND: f32 = 6.5;
const TOKEN_HEADROOM: usize = 8;

#[derive(Debug)]
pub enum MoonshineError {
    Io(String),
    Config(String),
    Weights(String),
    Tokenizer(String),
    Audio(String),
}

impl std::fmt::Display for MoonshineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, why) = match self {
            Self::Io(why) => ("read", why),
            Self::Config(why) => ("config", why),
            Self::Weights(why) => ("weights", why),
            Self::Tokenizer(why) => ("tokenizer", why),
            Self::Audio(why) => ("audio", why),
        };
        write!(f, "moonshine {what}: {why}")
    }
}

impl std::error::Error for MoonshineError {}

type Result<T> = std::result::Result<T, MoonshineError>;

/// The fields of `config.json` the network depends on.
#[derive(Clone, Debug, DeJson)]
pub struct MoonshineConfig {
    pub model_type: String,
    pub hidden_size: usize,
    pub intermediate_size: usize,
    pub encoder_num_hidden_layers: usize,
    pub decoder_num_hidden_layers: usize,
    pub encoder_num_attention_heads: usize,
    pub encoder_num_key_value_heads: usize,
    pub decoder_num_attention_heads: usize,
    pub decoder_num_key_value_heads: usize,
    pub encoder_hidden_act: String,
    pub decoder_hidden_act: String,
    pub attention_bias: bool,
    pub max_position_embeddings: usize,
    pub partial_rotary_factor: f32,
    pub rope_theta: f32,
    pub vocab_size: usize,
    pub decoder_start_token_id: u32,
    pub eos_token_id: u32,
}

impl MoonshineConfig {
    pub fn parse(json: &str) -> Result<Self> {
        let config = Self::deserialize_json_lenient(json).map_err(|e| MoonshineError::Config(format!("{e:?}")))?;
        config.validate().map_err(MoonshineError::Config)?;
        Ok(config)
    }

    fn validate(&self) -> std::result::Result<(), String> {
        if self.model_type != "moonshine" {
            return Err(format!("model_type is {:?}", self.model_type));
        }
        if self.encoder_hidden_act != "gelu" || self.decoder_hidden_act != "silu" || self.attention_bias {
            return Err("expected gelu encoder, silu decoder and attention without bias".into());
        }
        let sizes = [
            ("hidden_size", self.hidden_size, 4096),
            ("intermediate_size", self.intermediate_size, 16384),
            ("encoder_num_hidden_layers", self.encoder_num_hidden_layers, 64),
            ("decoder_num_hidden_layers", self.decoder_num_hidden_layers, 64),
            ("encoder_num_attention_heads", self.encoder_num_attention_heads, 64),
            ("max_position_embeddings", self.max_position_embeddings, 4096),
            ("vocab_size", self.vocab_size, 1 << 20),
        ];
        for (name, value, max) in sizes {
            if value == 0 || value > max {
                return Err(format!("{name} is {value}, expected 1..={max}"));
            }
        }
        let heads = self.encoder_num_attention_heads;
        if [self.encoder_num_key_value_heads, self.decoder_num_attention_heads, self.decoder_num_key_value_heads] != [heads; 3]
            || self.hidden_size % heads != 0
        {
            return Err("expected one head count, dividing hidden_size".into());
        }
        if !(self.rope_theta.is_finite() && self.rope_theta > 1.0) || !(0.0..=1.0).contains(&self.partial_rotary_factor) {
            return Err("rotary embedding parameters are out of range".into());
        }
        if self.rotary_dim() % 2 != 0 {
            return Err(format!("the rotary dimension {} is odd", self.rotary_dim()));
        }
        if self.decoder_start_token_id as usize >= self.vocab_size || self.eos_token_id as usize >= self.vocab_size {
            return Err("a special token is outside the vocabulary".into());
        }
        let floats = self.weight_floats().zip(self.working_floats()).and_then(|(weights, working)| weights.checked_add(working));
        match floats.and_then(|floats| floats.checked_mul(4)) {
            Some(bytes) if bytes <= MAX_MEMORY => Ok(()),
            bytes => Err(format!("the model needs too much memory: {bytes:?} bytes, at most {MAX_MEMORY}")),
        }
    }

    /// The values in all tensors.
    fn weight_floats(&self) -> Option<u64> {
        let [d, ff] = [self.hidden_size, self.intermediate_size].map(|n| n as u64);
        let [encoder, decoder] = [self.encoder_num_hidden_layers, self.decoder_num_hidden_layers].map(|n| n as u64);
        total(&[
            // The convolutions with their biases, and the group norm.
            &[d, CONV1_KERNEL as u64],
            &[2, d, d, CONV2_KERNEL as u64],
            &[2, d, d, CONV3_KERNEL as u64],
            &[2 + 2 + 1, d],
            // The final norms and the embedding.
            &[2, d],
            &[self.vocab_size as u64, d],
            // Per layer: projections, then norms and the output bias.
            &[encoder, 4, d, d],
            &[encoder, 2, ff, d],
            &[encoder, ff],
            &[encoder, 3, d],
            &[decoder, 8, d, d],
            &[decoder, 3, ff, d],
            &[decoder, 2, ff],
            &[decoder, 4, d],
        ])
    }

    /// The most values held besides the weights: the rotary table and all of a
    /// [`MoonshineState`] after a full window, or while loading a tensor's
    /// second copy.
    fn working_floats(&self) -> Option<u64> {
        let [d, ff, vocab, positions, decoder] =
            [self.hidden_size, self.intermediate_size, self.vocab_size, self.max_position_embeddings, self.decoder_num_hidden_layers].map(|n| n as u64);
        let frames1 = frames(MAX_ENCODED, CONV1_KERNEL, CONV1_STRIDE);
        let frames2 = frames(frames1, CONV2_KERNEL, CONV2_STRIDE) as u64;
        let count = encoder_frames(MAX_ENCODED) as u64;
        total(&[
            &[MAX_ENCODED as u64],
            &[count.max(positions), self.rotary_dim() as u64],
            &[CONV_BLOCK as u64, CONV1_KERNEL as u64 + CONV2_KERNEL as u64 * d],
            &[frames1 as u64, d],
            // `wide` serves the second convolution and both feed-forwards.
            &[frames2, 2, d],
            &[count.max(2), ff],
            // Ten buffers and `mixed` hold up to a row per frame.
            &[11, count, d],
            &[count, count],
            &[positions],
            &[vocab],
            // The decoder's keys and values, its own and the encoder's.
            &[decoder, 2, positions, d],
            &[decoder, 2, count, d],
            // The largest of the tensors.
            &[vocab, d],
            &[2, d, d, CONV2_KERNEL as u64],
            &[2, ff, d],
        ])
    }

    fn head_dim(&self) -> usize {
        self.hidden_size / self.encoder_num_attention_heads
    }

    /// The leading dimensions of each head that rotate with position.
    fn rotary_dim(&self) -> usize {
        (self.head_dim() as f32 * self.partial_rotary_factor) as usize
    }
}

/// The sum of products, or `None` past 64 bits.
fn total(terms: &[&[u64]]) -> Option<u64> {
    terms.iter().try_fold(0u64, |sum, factors| {
        sum.checked_add(factors.iter().try_fold(1u64, |product, &factor| product.checked_mul(factor))?)
    })
}

// ------------------------------------------------------------------ weights

struct Linear {
    weight: Vec<f32>,
    /// Empty for none.
    bias: Vec<f32>,
}

/// A 1D convolution without padding. Filters are stored `[out][kernel][in]`,
/// so a window of `[time][in]` input is one contiguous row.
struct Conv {
    filters: Linear,
    window: usize,
    hop: usize,
}

struct Attention {
    norm: Vec<f32>,
    q: Linear,
    k: Linear,
    v: Linear,
    o: Linear,
}

struct FeedForward {
    norm: Vec<f32>,
    fc1: Linear,
    fc2: Linear,
}

struct EncoderLayer {
    attn: Attention,
    mlp: FeedForward,
}

struct DecoderLayer {
    self_attn: Attention,
    cross_attn: Attention,
    mlp: FeedForward,
}

struct Weights<'a> {
    file: &'a MlxSafetensorsHeader,
    /// How many tensors were read. Each is read once.
    read: Cell<usize>,
}

impl Weights<'_> {
    fn tensor(&self, name: &str, shape: &[usize]) -> Result<Vec<f32>> {
        let fail = |why: String| MoonshineError::Weights(format!("{name}: {why}"));
        let entry = self.file.tensor(name).ok_or_else(|| fail("missing".into()))?;
        if entry.dtype != MlxDType::F32 {
            return Err(fail(format!("is {:?}, expected F32", entry.dtype)));
        }
        if !entry.shape.iter().copied().eq(shape.iter().map(|&n| n as u64)) {
            return Err(fail(format!("shape {:?}, expected {shape:?}", entry.shape)));
        }
        let bytes = self.file.read_tensor_bytes(name).map_err(|e| fail(e.to_string()))?;
        let data: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        if data.iter().any(|x| !x.is_finite()) {
            return Err(fail("holds a non-finite value".into()));
        }
        self.read.set(self.read.get() + 1);
        Ok(data)
    }

    /// Unknown tensors mean that this is another network.
    fn all_read(&self) -> Result<()> {
        let (read, stored) = (self.read.get(), self.file.tensors.len());
        if read != stored {
            return Err(MoonshineError::Weights(format!("the file holds {stored} tensors, the network has {read}")));
        }
        Ok(())
    }

    fn linear(&self, name: &str, [out, input]: [usize; 2], bias: bool) -> Result<Linear> {
        Ok(Linear {
            weight: self.tensor(&format!("{name}.weight"), &[out, input])?,
            bias: if bias { self.tensor(&format!("{name}.bias"), &[out])? } else { Vec::new() },
        })
    }

    fn conv(&self, name: &str, [out, input, kernel]: [usize; 3], stride: usize, bias: bool) -> Result<Conv> {
        let stored = self.tensor(&format!("{name}.weight"), &[out, input, kernel])?;
        let mut weight = vec![0.0; stored.len()];
        for (dst, src) in weight.chunks_exact_mut(input * kernel).zip(stored.chunks_exact(input * kernel)) {
            for (i, value) in dst.iter_mut().enumerate() {
                *value = src[i % input * kernel + i / input];
            }
        }
        let bias = if bias { self.tensor(&format!("{name}.bias"), &[out])? } else { Vec::new() };
        Ok(Conv { filters: Linear { weight, bias }, window: kernel * input, hop: stride * input })
    }

    fn attention(&self, layer: &str, norm: &str, attn: &str, d: usize) -> Result<Attention> {
        let proj = |p: &str| self.linear(&format!("{layer}.{attn}.{p}_proj"), [d, d], false);
        Ok(Attention {
            norm: self.tensor(&format!("{layer}.{norm}.weight"), &[d])?,
            q: proj("q")?,
            k: proj("k")?,
            v: proj("v")?,
            o: proj("o")?,
        })
    }

    /// `widen` is 2 where the first projection also produces a gate.
    fn feed_forward(&self, layer: &str, norm: &str, config: &MoonshineConfig, widen: usize) -> Result<FeedForward> {
        let (d, ff) = (config.hidden_size, config.intermediate_size);
        Ok(FeedForward {
            norm: self.tensor(&format!("{layer}.{norm}.weight"), &[d])?,
            fc1: self.linear(&format!("{layer}.mlp.fc1"), [widen * ff, d], true)?,
            fc2: self.linear(&format!("{layer}.mlp.fc2"), [d, ff], true)?,
        })
    }
}

/// A loaded model. Read-only: share it between [`MoonshineState`]s.
pub struct Moonshine {
    config: MoonshineConfig,
    pieces: Pieces,
    conv1: Conv,
    group_norm: Linear,
    conv2: Conv,
    conv3: Conv,
    encoder: Vec<EncoderLayer>,
    encoder_norm: Vec<f32>,
    /// Token embeddings, which are also the output projection.
    embedding: Vec<f32>,
    decoder: Vec<DecoderLayer>,
    decoder_norm: Vec<f32>,
    /// `(cos, sin)` per position and rotary pair.
    rope: Vec<(f32, f32)>,
}

impl Moonshine {
    /// Load a directory holding [`MOONSHINE_FILES`].
    pub fn load(dir: impl AsRef<Path>) -> Result<Self> {
        let [config, tokenizer, weights] = MOONSHINE_FILES.map(|name| dir.as_ref().join(name));
        let read = |path: &Path| std::fs::read_to_string(path).map_err(|e| MoonshineError::Io(format!("{}: {e}", path.display())));
        let config = MoonshineConfig::parse(&read(&config)?)?;
        let pieces = Pieces::parse(&read(&tokenizer)?, config.vocab_size)?;
        let file = MlxSafetensorsHeader::load(&weights).map_err(|e| MoonshineError::Weights(e.to_string()))?;
        let w = Weights { file: &file, read: Cell::new(0) };
        let d = config.hidden_size;

        let encoder = (0..config.encoder_num_hidden_layers)
            .map(|i| {
                let layer = format!("model.encoder.layers.{i}");
                Ok(EncoderLayer {
                    attn: w.attention(&layer, "input_layernorm", "self_attn", d)?,
                    mlp: w.feed_forward(&layer, "post_attention_layernorm", &config, 1)?,
                })
            })
            .collect::<Result<_>>()?;
        let decoder = (0..config.decoder_num_hidden_layers)
            .map(|i| {
                let layer = format!("model.decoder.layers.{i}");
                Ok(DecoderLayer {
                    self_attn: w.attention(&layer, "input_layernorm", "self_attn", d)?,
                    cross_attn: w.attention(&layer, "post_attention_layernorm", "encoder_attn", d)?,
                    mlp: w.feed_forward(&layer, "final_layernorm", &config, 2)?,
                })
            })
            .collect::<Result<_>>()?;

        let rotary = config.rotary_dim();
        let positions = encoder_frames(MAX_ENCODED).max(config.max_position_embeddings);
        let mut rope = Vec::with_capacity(positions * rotary / 2);
        for position in 0..positions {
            for pair in 0..rotary / 2 {
                let rate = (config.rope_theta as f64).powf(-((2 * pair) as f64) / rotary as f64);
                let (sin, cos) = (position as f64 * rate).sin_cos();
                rope.push((cos as f32, sin as f32));
            }
        }

        let model = Self {
            conv1: w.conv("model.encoder.conv1", [d, 1, CONV1_KERNEL], CONV1_STRIDE, false)?,
            group_norm: Linear {
                weight: w.tensor("model.encoder.groupnorm.weight", &[d])?,
                bias: w.tensor("model.encoder.groupnorm.bias", &[d])?,
            },
            conv2: w.conv("model.encoder.conv2", [2 * d, d, CONV2_KERNEL], CONV2_STRIDE, true)?,
            conv3: w.conv("model.encoder.conv3", [d, 2 * d, CONV3_KERNEL], CONV3_STRIDE, true)?,
            encoder,
            encoder_norm: w.tensor("model.encoder.layer_norm.weight", &[d])?,
            embedding: w.tensor("model.decoder.embed_tokens.weight", &[config.vocab_size, d])?,
            decoder,
            decoder_norm: w.tensor("model.decoder.norm.weight", &[d])?,
            rope,
            pieces,
            config,
        };
        w.all_read()?;
        Ok(model)
    }

    pub fn config(&self) -> &MoonshineConfig {
        &self.config
    }

    /// Rotate every head of the `[positions][hidden]` rows of `x`, the first
    /// of which is at position `first`. Pairs are adjacent dimensions.
    fn rotate(&self, x: &mut [f32], first: usize) {
        let pairs = self.config.rotary_dim() / 2;
        if pairs == 0 {
            return;
        }
        for (row, rope) in x.chunks_exact_mut(self.config.hidden_size).zip(self.rope[first * pairs..].chunks_exact(pairs)) {
            for head in row.chunks_exact_mut(self.config.head_dim()) {
                for (pair, &(cos, sin)) in head.chunks_exact_mut(2).zip(rope) {
                    let (a, b) = (pair[0], pair[1]);
                    pair[0] = a * cos - b * sin;
                    pair[1] = b * cos + a * sin;
                }
            }
        }
    }
}

// ---------------------------------------------------------------- tokenizer

#[derive(DeJson)]
struct TokenizerJson {
    added_tokens: Vec<AddedToken>,
    model: VocabularyJson,
}

#[derive(DeJson)]
struct AddedToken {
    id: u32,
    content: String,
    special: bool,
}

#[derive(DeJson)]
struct VocabularyJson {
    vocab: Vocabulary,
}

/// The entries as the file lists them. A map would drop repeated ones.
struct Vocabulary(Vec<(String, u32)>);

impl DeJson for Vocabulary {
    fn de_json(s: &mut DeJsonState, i: &mut std::str::Chars) -> std::result::Result<Self, DeJsonErr> {
        let mut entries = Vec::new();
        s.curly_open(i)?;
        while s.tok != DeJsonTok::CurlyClose {
            let piece = DeJson::de_json(s, i)?;
            s.colon(i)?;
            entries.push((piece, DeJson::de_json(s, i)?));
            s.eat_comma_curly(i)?;
        }
        s.curly_close(i)?;
        Ok(Self(entries))
    }
}

/// The bytes each token id stands for. Special tokens stand for none.
struct Pieces {
    bytes: Vec<u8>,
    /// Where each id's bytes end, which is where the next one's start.
    ends: Vec<u32>,
}

impl Pieces {
    fn parse(json: &str, vocab_size: usize) -> Result<Self> {
        let file = TokenizerJson::deserialize_json_lenient(json).map_err(|e| MoonshineError::Tokenizer(format!("{e:?}")))?;
        let mut by_id: Vec<Option<&str>> = vec![None; vocab_size];
        let mut ids = HashMap::with_capacity(vocab_size);
        // One id per piece and one piece per id. True if the pair was known.
        let mut claim = |id: u32, piece| {
            let slot = by_id.get_mut(id as usize).ok_or_else(|| MoonshineError::Tokenizer(format!("token {id} is outside the vocabulary")))?;
            let known = slot.replace(piece);
            if known.is_some_and(|known| known != piece) || ids.insert(piece, id).is_some_and(|known| known != id) {
                return Err(MoonshineError::Tokenizer(format!("token {id} ({piece:?}) contradicts another entry")));
            }
            Ok(known.is_some())
        };
        let twice = |id| MoonshineError::Tokenizer(format!("token {id} is listed twice"));
        for (piece, id) in &file.model.vocab.0 {
            if claim(*id, piece.as_str())? {
                return Err(twice(id));
            }
        }
        // Added tokens may repeat a vocabulary entry, but not one another.
        let mut special = vec![None; vocab_size];
        for token in &file.added_tokens {
            claim(token.id, token.content.as_str())?;
            if special[token.id as usize].replace(token.special).is_some() {
                return Err(twice(&token.id));
            }
        }
        let (mut bytes, mut ends) = (Vec::new(), Vec::with_capacity(vocab_size));
        for (id, piece) in by_id.into_iter().enumerate() {
            let piece = piece.ok_or_else(|| MoonshineError::Tokenizer(format!("token {id} is missing")))?;
            let piece = if special[id] == Some(true) { "" } else { piece };
            let byte = piece.strip_prefix("<0x").and_then(|hex| hex.strip_suffix('>')).and_then(|hex| u8::from_str_radix(hex, 16).ok());
            match byte {
                Some(byte) => bytes.push(byte),
                None => bytes.extend(piece.replace('\u{2581}', " ").bytes()),
            }
            ends.push(bytes.len() as u32);
        }
        Ok(Self { bytes, ends })
    }

    fn get(&self, id: usize) -> &[u8] {
        let start = id.checked_sub(1).map_or(0, |previous| self.ends[previous] as usize);
        &self.bytes[start..self.ends[id] as usize]
    }
}

// --------------------------------------------------------------------- math

/// `[m, k]` times the transpose of `[n, k]`.
fn mul(a: &[f32], b: &[f32], mnk: [usize; 3], out: &mut [f32]) {
    gemm_f32(a, b, mnk, out).expect("shapes were checked when the weights loaded");
}

impl Linear {
    /// `rows` rows of `x` into `out`, replacing it.
    fn apply(&self, x: &[f32], rows: usize, out: &mut [f32]) {
        let outputs = out.len() / rows;
        mul(x, &self.weight, [rows, outputs, x.len() / rows], out);
        if !self.bias.is_empty() {
            for row in out.chunks_exact_mut(outputs) {
                add(row, &self.bias);
            }
        }
    }
}

impl Conv {
    /// `[time][in]` to `[frames][out]`.
    fn apply(&self, x: &[f32], frames: usize, windows: &mut Vec<f32>, out: &mut [f32]) {
        let outputs = out.len() / frames;
        for (block, out) in out.chunks_mut(CONV_BLOCK * outputs).enumerate() {
            windows.clear();
            for frame in 0..out.len() / outputs {
                let start = (block * CONV_BLOCK + frame) * self.hop;
                windows.extend_from_slice(&x[start..start + self.window]);
            }
            self.filters.apply(windows, out.len() / outputs, out);
        }
    }
}

fn add(x: &mut [f32], y: &[f32]) {
    for (x, y) in x.iter_mut().zip(y) {
        *x += y;
    }
}

/// Eight running sums, so it vectorizes.
fn sum(x: &[f32], term: impl Fn(f32) -> f32) -> f32 {
    let mut lanes = [0.0; 8];
    let chunks = x.chunks_exact(8);
    let tail: f32 = chunks.remainder().iter().map(|&x| term(x)).sum();
    for chunk in chunks {
        for (lane, &x) in lanes.iter_mut().zip(chunk) {
            *lane += term(x);
        }
    }
    lanes.iter().sum::<f32>() + tail
}

/// The mean and the reciprocal standard deviation.
fn moments(x: &[f32]) -> (f32, f32) {
    let mean = sum(x, |x| x) / x.len() as f32;
    let variance = sum(x, |x| (x - mean) * (x - mean)) / x.len() as f32;
    (mean, 1.0 / (variance + NORM_EPS).sqrt())
}

/// Layer norm (scale only) of every row of `x` into `out`.
fn layer_norm(x: &[f32], scale: &[f32], out: &mut [f32]) {
    for (x, out) in x.chunks_exact(scale.len()).zip(out.chunks_exact_mut(scale.len())) {
        let (mean, rate) = moments(x);
        for ((out, x), scale) in out.iter_mut().zip(x).zip(scale) {
            *out = (x - mean) * rate * scale;
        }
    }
}

/// `e^x` within 2 ulp or so, without a call or branch so that loops over it
/// vectorize. Underflows to about 1e-38.
#[inline(always)]
fn exp(x: f32) -> f32 {
    /// Adding this leaves the rounded integer in the low mantissa bits.
    const ROUND: f32 = 12_582_912.0;
    let x = x.clamp(-87.3, 88.3);
    let shifted = x * std::f32::consts::LOG2_E + ROUND;
    let n = shifted - ROUND;
    // ln 2 in two parts keeps the reduced argument exact.
    let r = x - n * 0.693_359_375 + n * 2.121_944_4e-4;
    let p = 1.0 / 720.0;
    let p = p * r + 1.0 / 120.0;
    let p = p * r + 1.0 / 24.0;
    let p = p * r + 1.0 / 6.0;
    let p = p * r + 0.5;
    let p = p * r + 1.0;
    let p = p * r + 1.0;
    p * f32::from_bits(shifted.to_bits().wrapping_add(127) << 23)
}

#[inline(always)]
fn tanh(x: f32) -> f32 {
    1.0 - 2.0 / (exp(2.0 * x) + 1.0)
}

#[inline(always)]
fn silu(x: f32) -> f32 {
    x / (1.0 + exp(-x))
}

/// The exact (erf) form: `x` times the normal distribution function, whose
/// tail is Abramowitz and Stegun 7.1.26.
#[inline(always)]
fn gelu(x: f32) -> f32 {
    let z = x.abs() * std::f32::consts::FRAC_1_SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let p = ((((1.061_405_4 * t - 1.453_152) * t + 1.421_413_7) * t - 0.284_496_74) * t + 0.254_829_6) * t;
    let tail = 0.5 * x.abs() * p * exp(-z * z);
    x.max(0.0) - tail
}

fn softmax(x: &mut [f32], scale: f32) {
    let max = x.iter().fold(f32::NEG_INFINITY, |max, &x| max.max(x));
    for x in x.iter_mut() {
        *x = exp((*x - max) * scale);
    }
    let norm = 1.0 / sum(x, |x| x);
    for x in x.iter_mut() {
        *x *= norm;
    }
}

// ---------------------------------------------------------------- inference

fn frames(length: usize, kernel: usize, stride: usize) -> usize {
    length.checked_sub(kernel).map_or(0, |rest| rest / stride + 1)
}

/// Encoder frames for a clip: one per 24 ms, none below [`MIN_SAMPLES`].
fn encoder_frames(samples: usize) -> usize {
    let samples = frames(samples, CONV1_KERNEL, CONV1_STRIDE);
    frames(frames(samples, CONV2_KERNEL, CONV2_STRIDE), CONV3_KERNEL, CONV3_STRIDE)
}

/// Grow a buffer to exact capacity `len` so consecutive slightly-longer windows
/// never double capacity past the model's 1 GiB working-memory budget.
fn resize_exact(buffer: &mut Vec<f32>, len: usize) {
    if buffer.capacity() < len {
        buffer.reserve_exact(len - buffer.len());
    }
    buffer.resize(len, 0.0);
}

/// The first `len` values of a buffer that keeps its largest size.
fn grown(buffer: &mut Vec<f32>, len: usize) -> &mut [f32] {
    if buffer.len() < len {
        resize_exact(buffer, len);
    }
    &mut buffer[..len]
}

/// Lay the heads of `[rows][hidden]` out one after another, each
/// `[rows][head_dim]`.
fn split_heads(x: &[f32], [rows, heads, head_dim]: [usize; 3], out: &mut [f32]) {
    for (row, x) in x.chunks_exact(heads * head_dim).enumerate() {
        for (head, x) in x.chunks_exact(head_dim).enumerate() {
            out[(head * rows + row) * head_dim..][..head_dim].copy_from_slice(x);
        }
    }
}

/// The same with each head transposed, `[head_dim][rows]`: attention values
/// as the right-hand operand of [`mul`].
fn split_heads_transposed(x: &[f32], [rows, heads, head_dim]: [usize; 3], out: &mut [f32]) {
    for (row, x) in x.chunks_exact(heads * head_dim).enumerate() {
        for (i, x) in x.iter().enumerate() {
            out[i * rows + row] = *x;
        }
    }
}

/// Working memory reused by every layer.
#[derive(Default)]
struct Scratch {
    windows: Vec<f32>,
    stem: Vec<f32>,
    normed: Vec<f32>,
    q: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    heads_q: Vec<f32>,
    heads_k: Vec<f32>,
    heads_v: Vec<f32>,
    scores: Vec<f32>,
    mixed: Vec<f32>,
    wide: Vec<f32>,
    out: Vec<f32>,
}

/// The attention keys and values one decoder layer reads.
#[derive(Default)]
struct LayerCache {
    /// `[head][position][head_dim]`, with room for every position.
    own_keys: Vec<f32>,
    own_values: Vec<f32>,
    /// `[head][frame][head_dim]`
    cross_keys: Vec<f32>,
    /// `[head][head_dim][frame]`
    cross_values: Vec<f32>,
}

/// Everything one recognition writes. Belongs to one model at a time; using it
/// with another only costs the buffers' growth.
#[derive(Default)]
pub struct MoonshineState {
    scratch: Scratch,
    /// The window with its quiet margins.
    audio: Vec<f32>,
    /// The hidden rows: the encoder's, then the decoder's current one.
    x: Vec<f32>,
    encoded: Vec<f32>,
    layers: Vec<LayerCache>,
    logits: Vec<f32>,
    /// The decoded pieces, whose bytes need not be whole characters.
    bytes: Vec<u8>,
    text: String,
}

impl MoonshineState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Recognize mono 16 kHz audio of any length. `on_window` gets each
    /// window's sample range and trimmed text, in order; clips up to 28 s are
    /// one window and `Break` ends the work early. The text is empty if there
    /// were no words. Audio too short to hold a sound (56 ms) is no window.
    ///
    /// `max_tokens` lowers the limit that follows from a window's length.
    pub fn transcribe(
        &mut self,
        model: &Moonshine,
        samples: &[f32],
        max_tokens: Option<usize>,
        on_window: &mut dyn FnMut(Range<usize>, &str) -> ControlFlow<()>,
    ) -> Result<()> {
        if let Some(at) = samples.iter().position(|x| !x.is_finite()) {
            return Err(MoonshineError::Audio(format!("sample {at} is not finite")));
        }
        let mut start = 0;
        while samples.len() - start >= MIN_SAMPLES {
            let end = start + window_len(&samples[start..]);
            let window = &samples[start..end];
            let limit = (window.len() as f32 / MOONSHINE_SAMPLE_RATE as f32 * TOKENS_PER_SECOND) as usize + TOKEN_HEADROOM;
            self.encode(model, window);
            self.decode(model, limit.min(max_tokens.unwrap_or(usize::MAX)));
            self.text.clear();
            for chunk in self.bytes.utf8_chunks() {
                self.text.push_str(chunk.valid());
                if !chunk.invalid().is_empty() {
                    self.text.push(char::REPLACEMENT_CHARACTER);
                }
            }
            if on_window(start..end, self.text.trim()).is_break() {
                break;
            }
            start = end;
        }
        Ok(())
    }

    /// Run the encoder and prepare the cross-attention of every decoder layer.
    fn encode(&mut self, model: &Moonshine, samples: &[f32]) {
        let d = model.config.hidden_size;
        let s = &mut self.scratch;
        let total_audio = samples.len() + 2 * QUIET_MARGIN;
        self.audio.clear();
        if self.audio.capacity() < total_audio {
            self.audio.reserve_exact(total_audio);
        }
        self.audio.resize(QUIET_MARGIN, 0.0);
        self.audio.extend_from_slice(samples);
        self.audio.resize(total_audio, 0.0);
        let samples = &self.audio;
        let frames1 = frames(samples.len(), CONV1_KERNEL, CONV1_STRIDE);
        let frames2 = frames(frames1, CONV2_KERNEL, CONV2_STRIDE);
        let count = frames(frames2, CONV3_KERNEL, CONV3_STRIDE);

        let stem = grown(&mut s.stem, frames1 * d);
        model.conv1.apply(samples, frames1, &mut s.windows, stem);
        for x in stem.iter_mut() {
            *x = tanh(*x);
        }
        // One group: the statistics run over all channels and all time.
        let (mean, rate) = moments(stem);
        for row in stem.chunks_exact_mut(d) {
            for ((x, scale), bias) in row.iter_mut().zip(&model.group_norm.weight).zip(&model.group_norm.bias) {
                *x = (*x - mean) * rate * scale + bias;
            }
        }
        let wide = grown(&mut s.wide, frames2 * 2 * d);
        model.conv2.apply(stem, frames2, &mut s.windows, wide);
        for x in wide.iter_mut() {
            *x = gelu(*x);
        }
        let x = grown(&mut self.x, count * d);
        model.conv3.apply(wide, count, &mut s.windows, x);
        for x in x.iter_mut() {
            *x = gelu(*x);
        }

        for layer in &model.encoder {
            s.self_attention(model, &layer.attn, x, count);
            s.feed_forward(&layer.mlp, x, count, |wide, _| {
                for x in wide {
                    *x = gelu(*x);
                }
            });
        }
        let encoded = grown(&mut self.encoded, count * d);
        layer_norm(x, &model.encoder_norm, encoded);

        let shape = [count, model.config.encoder_num_attention_heads, model.config.head_dim()];
        self.layers.resize_with(model.decoder.len(), LayerCache::default);
        for (layer, cache) in model.decoder.iter().zip(&mut self.layers) {
            let projected = grown(&mut s.k, count * d);
            layer.cross_attn.k.apply(encoded, count, projected);
            // Exact lengths: they carry the frame count to the decoder.
            resize_exact(&mut cache.cross_keys, count * d);
            split_heads(projected, shape, &mut cache.cross_keys);
            layer.cross_attn.v.apply(encoded, count, projected);
            resize_exact(&mut cache.cross_values, count * d);
            split_heads_transposed(projected, shape, &mut cache.cross_values);
        }
    }

    /// Greedy decoding of the encoded clip into `self.bytes`.
    fn decode(&mut self, model: &Moonshine, max_tokens: usize) {
        self.bytes.clear();
        let mut token = model.config.decoder_start_token_id as usize;
        for position in 0..max_tokens.min(model.config.max_position_embeddings) {
            token = self.step(model, token, position);
            if token == model.config.eos_token_id as usize {
                break;
            }
            self.bytes.extend_from_slice(model.pieces.get(token));
        }
    }

    /// Feed `token` at `position` and return the likeliest next one.
    fn step(&mut self, model: &Moonshine, token: usize, position: usize) -> usize {
        let d = model.config.hidden_size;
        let s = &mut self.scratch;
        let x = grown(&mut self.x, d);
        x.copy_from_slice(&model.embedding[token * d..][..d]);
        for (layer, cache) in model.decoder.iter().zip(&mut self.layers) {
            s.cached_self_attention(model, &layer.self_attn, cache, x, position);
            s.cross_attention(model, &layer.cross_attn, cache, x);
            s.feed_forward(&layer.mlp, x, 1, |wide, ff| {
                let (values, gates) = wide.split_at_mut(ff);
                for (value, gate) in values.iter_mut().zip(gates) {
                    *value *= silu(*gate);
                }
            });
        }
        let normed = grown(&mut s.normed, d);
        layer_norm(x, &model.decoder_norm, normed);
        let logits = grown(&mut self.logits, model.config.vocab_size);
        mul(normed, &model.embedding, [1, model.config.vocab_size, d], logits);
        let mut best = 0;
        for (id, &logit) in logits.iter().enumerate() {
            if logit > logits[best] {
                best = id;
            }
        }
        best
    }
}

impl Scratch {
    /// Add the encoder's attention over all `rows` of `x` to them.
    fn self_attention(&mut self, model: &Moonshine, attn: &Attention, x: &mut [f32], rows: usize) {
        let d = model.config.hidden_size;
        let head_dim = model.config.head_dim();
        let shape = [rows, d / head_dim, head_dim];
        let len = rows * d;
        let normed = grown(&mut self.normed, len);
        layer_norm(x, &attn.norm, normed);
        let [q, k, v] = [(&attn.q, &mut self.q), (&attn.k, &mut self.k), (&attn.v, &mut self.v)].map(|(proj, out)| {
            let out = grown(out, len);
            proj.apply(normed, rows, out);
            out
        });
        model.rotate(q, 0);
        model.rotate(k, 0);
        let heads_q = grown(&mut self.heads_q, len);
        let heads_k = grown(&mut self.heads_k, len);
        let heads_v = grown(&mut self.heads_v, len);
        split_heads(q, shape, heads_q);
        split_heads(k, shape, heads_k);
        split_heads_transposed(v, shape, heads_v);

        let scores = grown(&mut self.scores, rows * rows);
        let mixed = grown(&mut self.mixed, rows * head_dim);
        let scale = 1.0 / (head_dim as f32).sqrt();
        let part = rows * head_dim;
        for head in 0..shape[1] {
            let range = head * part..(head + 1) * part;
            mul(&heads_q[range.clone()], &heads_k[range.clone()], [rows, rows, head_dim], scores);
            for row in scores.chunks_exact_mut(rows) {
                softmax(row, scale);
            }
            mul(scores, &heads_v[range], [rows, head_dim, rows], mixed);
            // The queries are spent: their rows collect the heads.
            for (row, mixed) in q.chunks_exact_mut(d).zip(mixed.chunks_exact(head_dim)) {
                row[head * head_dim..][..head_dim].copy_from_slice(mixed);
            }
        }
        let out = grown(&mut self.out, len);
        attn.o.apply(q, rows, out);
        add(x, out);
    }

    /// Append the row `x` at `position` to the layer's cache and add its
    /// attention over all positions so far.
    fn cached_self_attention(&mut self, model: &Moonshine, attn: &Attention, cache: &mut LayerCache, x: &mut [f32], position: usize) {
        let d = model.config.hidden_size;
        let head_dim = model.config.head_dim();
        // Values per head, and in all. The memory limit keeps both in range.
        let room = model.config.max_position_embeddings * head_dim;
        let all = model.config.max_position_embeddings * d;
        let normed = grown(&mut self.normed, d);
        layer_norm(x, &attn.norm, normed);
        let [q, k, v] = [(&attn.q, &mut self.q), (&attn.k, &mut self.k), (&attn.v, &mut self.v)].map(|(proj, out)| {
            let out = grown(out, d);
            proj.apply(normed, 1, out);
            out
        });
        model.rotate(q, position);
        model.rotate(k, position);
        let keys = grown(&mut cache.own_keys, all);
        let values = grown(&mut cache.own_values, all);
        let mixed = grown(&mut self.mixed, d);
        mixed.fill(0.0);
        let scores = grown(&mut self.scores, position + 1);
        let scale = 1.0 / (head_dim as f32).sqrt();
        for head in 0..d / head_dim {
            let range = head * head_dim..(head + 1) * head_dim;
            let keys = &mut keys[head * room..][..(position + 1) * head_dim];
            let values = &mut values[head * room..][..(position + 1) * head_dim];
            keys[position * head_dim..].copy_from_slice(&k[range.clone()]);
            values[position * head_dim..].copy_from_slice(&v[range.clone()]);
            mul(&q[range.clone()], keys, [1, position + 1, head_dim], scores);
            softmax(scores, scale);
            let mixed = &mut mixed[range];
            for (value, &score) in values.chunks_exact(head_dim).zip(scores.iter()) {
                for (mixed, value) in mixed.iter_mut().zip(value) {
                    *mixed += score * value;
                }
            }
        }
        let out = grown(&mut self.out, d);
        attn.o.apply(mixed, 1, out);
        add(x, out);
    }

    /// Add the row `x`'s attention over the encoded clip.
    fn cross_attention(&mut self, model: &Moonshine, attn: &Attention, cache: &LayerCache, x: &mut [f32]) {
        let d = model.config.hidden_size;
        let head_dim = model.config.head_dim();
        let rows = cache.cross_keys.len() / d;
        let part = rows * head_dim;
        let normed = grown(&mut self.normed, d);
        layer_norm(x, &attn.norm, normed);
        let q = grown(&mut self.q, d);
        attn.q.apply(normed, 1, q);
        let mixed = grown(&mut self.mixed, d);
        let scores = grown(&mut self.scores, rows);
        let scale = 1.0 / (head_dim as f32).sqrt();
        for (head, (q, mixed)) in q.chunks_exact(head_dim).zip(mixed.chunks_exact_mut(head_dim)).enumerate() {
            mul(q, &cache.cross_keys[head * part..][..part], [1, rows, head_dim], scores);
            softmax(scores, scale);
            mul(scores, &cache.cross_values[head * part..][..part], [1, head_dim, rows], mixed);
        }
        let out = grown(&mut self.out, d);
        attn.o.apply(mixed, 1, out);
        add(x, out);
    }

    /// Add the feed-forward block. `activate` turns the first projection into
    /// the second's input, which is its leading `rows * width` values.
    fn feed_forward(&mut self, mlp: &FeedForward, x: &mut [f32], rows: usize, activate: impl Fn(&mut [f32], usize)) {
        let d = mlp.norm.len();
        let width = mlp.fc2.weight.len() / d;
        let normed = grown(&mut self.normed, rows * d);
        layer_norm(x, &mlp.norm, normed);
        let wide = grown(&mut self.wide, rows * mlp.fc1.bias.len());
        mlp.fc1.apply(normed, rows, wide);
        activate(wide, width);
        let out = grown(&mut self.out, rows * d);
        mlp.fc2.apply(&wide[..rows * width], rows, out);
        add(x, out);
    }
}

/// How much of `samples` to read at once: all of a clip that fits, else up to
/// the quietest moment near the end of a full window.
fn window_len(samples: &[f32]) -> usize {
    if samples.len() <= WINDOW_SAMPLES {
        return samples.len();
    }
    let search = WINDOW_SAMPLES - CUT_SEARCH_SAMPLES;
    let loudness = |frame: &[f32]| sum(frame, |x| x * x);
    let quietest = samples[search..WINDOW_SAMPLES]
        .chunks_exact(CUT_FRAME)
        .enumerate()
        .min_by(|(_, a), (_, b)| loudness(a).total_cmp(&loudness(b)))
        .map_or(0, |(index, _)| index);
    search + quietest * CUT_FRAME + CUT_FRAME / 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const CONFIG: &str = r#"{"model_type":"moonshine","hidden_size":16,"intermediate_size":24,
        "encoder_num_hidden_layers":2,"decoder_num_hidden_layers":2,
        "encoder_num_attention_heads":2,"encoder_num_key_value_heads":2,
        "decoder_num_attention_heads":2,"decoder_num_key_value_heads":2,
        "encoder_hidden_act":"gelu","decoder_hidden_act":"silu","attention_bias":false,
        "max_position_embeddings":20,"partial_rotary_factor":0.8,"rope_theta":10000.0,"rope_scaling":null,
        "vocab_size":8,"decoder_start_token_id":1,"eos_token_id":2}"#;
    const TOKENIZER: &str = r#"{"version":"1.0","added_tokens":[{"id":0,"content":"<unk>","special":true},
        {"id":1,"content":"<s>","special":true},{"id":2,"content":"</s>","special":true},{"id":7,"content":"<<ST_0>>","special":true}],
        "model":{"type":"BPE","vocab":{"<unk>":0,"<s>":1,"</s>":2,"<0xC3>":3,"<0xA9>":4,"\u2581caf":5,"s":6},"merges":[["a","b"]]}}"#;

    fn tensors() -> Vec<(String, Vec<usize>)> {
        let (d, ff) = (16, 24);
        let mut all: Vec<(String, Vec<usize>)> = [
            ("encoder.conv1.weight", vec![d, 1, 127]),
            ("encoder.groupnorm.weight", vec![d]),
            ("encoder.groupnorm.bias", vec![d]),
            ("encoder.conv2.weight", vec![2 * d, d, 7]),
            ("encoder.conv2.bias", vec![2 * d]),
            ("encoder.conv3.weight", vec![d, 2 * d, 3]),
            ("encoder.conv3.bias", vec![d]),
            ("encoder.layer_norm.weight", vec![d]),
            ("decoder.embed_tokens.weight", vec![8, d]),
            ("decoder.norm.weight", vec![d]),
        ]
        .map(|(name, shape)| (format!("model.{name}"), shape))
        .into();
        for (side, attentions, norms, widen) in [
            ("encoder", &["self_attn"][..], &["input", "post_attention"][..], 1),
            ("decoder", &["self_attn", "encoder_attn"], &["input", "post_attention", "final"], 2),
        ] {
            for layer in 0..2 {
                let layer = format!("model.{side}.layers.{layer}");
                for attention in attentions {
                    all.extend(["q", "k", "v", "o"].map(|p| (format!("{layer}.{attention}.{p}_proj.weight"), vec![d, d])));
                }
                all.extend(norms.iter().map(|norm| (format!("{layer}.{norm}_layernorm.weight"), vec![d])));
                all.push((format!("{layer}.mlp.fc1.weight"), vec![widen * ff, d]));
                all.push((format!("{layer}.mlp.fc1.bias"), vec![widen * ff]));
                all.push((format!("{layer}.mlp.fc2.weight"), vec![d, ff]));
                all.push((format!("{layer}.mlp.fc2.bias"), vec![d]));
            }
        }
        all
    }

    struct ModelDir(PathBuf);

    impl Drop for ModelDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Write a small model with arbitrary weights, `poison` replacing the
    /// first value of the tensor it names.
    fn write_model(test: &str, tensors: &[(String, Vec<usize>)], poison: Option<(&str, f32)>) -> ModelDir {
        let dir = std::env::temp_dir().join(format!("moonshine-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut header, mut payload, mut seed) = (String::new(), Vec::new(), 1u32);
        for (name, shape) in tensors {
            let start = payload.len();
            for i in 0..shape.iter().product::<usize>() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let value = seed as f32 / u32::MAX as f32 - 0.5;
                let value = poison.filter(|(poisoned, _)| i == 0 && poisoned == name).map_or(value, |(_, value)| value);
                payload.extend(value.to_le_bytes());
            }
            header += &format!("{}\"{name}\":{{\"dtype\":\"F32\",\"shape\":{shape:?},\"data_offsets\":[{start},{}]}}",
                if header.is_empty() { "" } else { "," }, payload.len());
        }
        let header = format!("{{{header}}}");
        let file = [&(header.len() as u64).to_le_bytes()[..], header.as_bytes(), &payload].concat();
        for (name, bytes) in MOONSHINE_FILES.iter().zip([CONFIG.as_bytes(), TOKENIZER.as_bytes(), &file]) {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        ModelDir(dir)
    }

    fn hum(samples: usize) -> Vec<f32> {
        (0..samples).map(|i| 0.1 * (i as f32 * 0.05).sin() + 0.05 * (i as f32 * 0.31).sin()).collect()
    }

    #[test]
    fn configs_that_do_not_describe_this_network_are_refused() {
        assert_eq!(MoonshineConfig::parse(CONFIG).unwrap().rotary_dim(), 6);
        for (from, to) in [
            ("\"model_type\":\"moonshine\"", "\"model_type\":\"whisper\""),
            ("\"hidden_size\":16", "\"hidden_size\":15"),
            ("\"hidden_size\":16", "\"hidden_size\":0"),
            ("\"vocab_size\":8", "\"vocab_size\":99999999"),
            ("\"decoder_num_attention_heads\":2", "\"decoder_num_attention_heads\":4"),
            ("\"encoder_hidden_act\":\"gelu\"", "\"encoder_hidden_act\":\"relu\""),
            ("\"partial_rotary_factor\":0.8", "\"partial_rotary_factor\":1.5"),
            ("\"eos_token_id\":2", "\"eos_token_id\":8"),
            ("\"intermediate_size\":24,", ""),
        ] {
            assert!(CONFIG.contains(from));
            assert!(matches!(MoonshineConfig::parse(&CONFIG.replace(from, to)), Err(MoonshineError::Config(_))), "{to}");
        }
    }

    fn resized(config: &str, sizes: &[(&str, usize)]) -> Result<MoonshineConfig> {
        let mut json = config.to_string();
        for (name, size) in sizes {
            let at = json.find(&format!("\"{name}\":")).unwrap() + name.len() + 3;
            let end = at + json[at..].find(|c: char| !c.is_ascii_digit()).unwrap();
            json.replace_range(at..end, &size.to_string());
        }
        MoonshineConfig::parse(&json)
    }

    #[test]
    fn models_that_need_too_much_memory_are_refused_before_loading() {
        let published = CONFIG.replace("\"partial_rotary_factor\":0.8", "\"partial_rotary_factor\":0.9");
        for (d, ff, layers) in [(288, 1152, 6), (416, 1664, 8)] {
            let sizes = [("hidden_size", d), ("intermediate_size", ff), ("encoder_num_hidden_layers", layers),
                ("decoder_num_hidden_layers", layers), ("max_position_embeddings", 194), ("vocab_size", 32768),
                ("encoder_num_attention_heads", 8), ("encoder_num_key_value_heads", 8),
                ("decoder_num_attention_heads", 8), ("decoder_num_key_value_heads", 8)];
            resized(&published, &sizes).unwrap();
        }
        // Every size is within its own bound.
        let embedding = [("hidden_size", 4096), ("vocab_size", 1 << 20)];
        let cache = [("hidden_size", 512), ("decoder_num_hidden_layers", 64), ("max_position_embeddings", 4096)];
        let largest = [("hidden_size", 4096), ("intermediate_size", 16384), ("encoder_num_hidden_layers", 64),
            ("decoder_num_hidden_layers", 64), ("max_position_embeddings", 4096), ("vocab_size", 1 << 20)];
        for sizes in [&embedding[..], &cache, &largest] {
            let Err(MoonshineError::Config(why)) = resized(CONFIG, sizes) else { panic!("accepted {sizes:?}") };
            assert!(why.contains("too much memory"), "{why}");
        }
        // It is the decoder's cache that is too large in the second one.
        resized(CONFIG, &cache[..2]).unwrap();
        assert_eq!(total(&[&[u64::MAX], &[1]]), None);
        assert_eq!(total(&[&[1 << 32, 1 << 32]]), None);
    }

    #[test]
    fn the_memory_estimate_covers_what_a_full_window_uses() {
        let dir = write_model("memory", &tensors(), None);
        let model = Moonshine::load(&dir.0).unwrap();
        let stored: usize = tensors().iter().map(|(_, shape)| shape.iter().product::<usize>()).sum();
        assert_eq!(model.config.weight_floats(), Some(stored as u64));

        let mut state = MoonshineState::new();
        state.transcribe(&model, &hum(WINDOW_SAMPLES), None, &mut |_, _| ControlFlow::Continue(())).unwrap();
        let s = &state.scratch;
        let mut used = 2 * model.rope.len();
        for buffer in [&s.windows, &s.stem, &s.normed, &s.q, &s.k, &s.v, &s.heads_q, &s.heads_k, &s.heads_v, &s.scores, &s.mixed,
            &s.wide, &s.out, &state.audio, &state.x, &state.encoded, &state.logits]
        {
            used += buffer.len();
        }
        for layer in &state.layers {
            used += [&layer.own_keys, &layer.own_values, &layer.cross_keys, &layer.cross_values].map(Vec::len).iter().sum::<usize>();
        }
        let estimate = model.config.working_floats().unwrap();
        assert!((used as u64..2 * used as u64).contains(&estimate), "{used} used, {estimate} estimated");
    }

    #[test]
    fn missing_misshapen_extra_and_non_finite_weights_are_refused() {
        let refusal = |tensors: &[(String, Vec<usize>)], poison| {
            let dir = write_model("refused", tensors, poison);
            match Moonshine::load(&dir.0) {
                Err(MoonshineError::Weights(why)) => why,
                Err(other) => panic!("unexpected {other}"),
                Ok(_) => panic!("loaded broken weights"),
            }
        };
        let name = "model.decoder.layers.1.encoder_attn.v_proj.weight";
        let good = tensors();
        let missing: Vec<_> = good.iter().filter(|(n, _)| n != name).cloned().collect();
        assert_eq!(refusal(&missing, None), format!("{name}: missing"));
        let mut misshapen = good.clone();
        misshapen.iter_mut().find(|(n, _)| n == name).unwrap().1 = vec![16, 15];
        assert_eq!(refusal(&misshapen, None), format!("{name}: shape [16, 15], expected [16, 16]"));
        let mut extra = good.clone();
        extra.push(("model.decoder.layers.2.mlp.fc1.bias".into(), vec![1]));
        assert_eq!(refusal(&extra, None), format!("the file holds {} tensors, the network has {}", good.len() + 1, good.len()));
        for value in [f32::NAN, f32::INFINITY] {
            assert_eq!(refusal(&good, Some((name, value))), format!("{name}: holds a non-finite value"));
        }
    }

    #[test]
    fn a_warm_state_repeats_itself_and_allocates_nothing() {
        let dir = write_model("warm", &tensors(), None);
        let model = Moonshine::load(&dir.0).unwrap();
        let samples = hum(MOONSHINE_SAMPLE_RATE);
        let mut state = MoonshineState::new();
        // `step` directly, for the exact logits.
        let mut run = |samples: &[f32]| {
            state.encode(&model, samples);
            for position in 0..model.config.max_position_embeddings {
                state.step(&model, 3 + position % 4, position);
            }
            state.logits.iter().fold(0.0, |sum, x| sum + x.abs())
        };
        let first = run(&samples);
        assert!(first.is_finite() && first > 0.0);
        let mut again = 0.0;
        let allocations = crate::test_alloc::measured(|| {
            run(&samples[..9000]);
            again = run(&samples);
        });
        assert_eq!((allocations, again), (0, first), "a shorter clip in between must leave nothing behind");
    }

    /// Make the model answer every step with one of two tokens, by the sign of
    /// the first normalized value.
    fn say_only(model: &mut Moonshine, tokens: [usize; 2]) {
        model.embedding.fill(0.0);
        model.decoder_norm[0] = 1.0;
        for (token, sign) in tokens.into_iter().zip([1.0, -1.0]) {
            model.embedding[token * model.config.hidden_size] = sign;
        }
    }

    #[test]
    fn a_warm_transcription_allocates_nothing() {
        let dir = write_model("transcribe", &tensors(), None);
        let mut model = Moonshine::load(&dir.0).unwrap();
        let samples = hum(MOONSHINE_SAMPLE_RATE);
        // Whole words, then bytes that are no characters.
        for (tokens, broken) in [([5, 6], false), ([3, 3], true)] {
            say_only(&mut model, tokens);
            let mut state = MoonshineState::new();
            let mut first = String::new();
            state.transcribe(&model, &samples, None, &mut |range, text| {
                assert_eq!(range, 0..samples.len());
                first = text.to_string();
                ControlFlow::Continue(())
            }).unwrap();
            assert!(!first.is_empty());
            assert_eq!(first.contains(char::REPLACEMENT_CHARACTER), broken, "{first:?}");
            let mut same = false;
            let allocations = crate::test_alloc::measured(|| {
                for samples in [&samples[..9000], &samples] {
                    state.transcribe(&model, samples, None, &mut |_, text| {
                        same = text == first;
                        ControlFlow::Continue(())
                    }).unwrap();
                }
            });
            assert_eq!((allocations, same), (0, true));
        }
    }

    #[test]
    fn a_window_without_words_can_end_the_work() {
        let dir = write_model("wordless", &tensors(), None);
        let mut model = Moonshine::load(&dir.0).unwrap();
        say_only(&mut model, [0, 7]);
        // One second past the first cut, so there are two windows.
        let samples = vec![0.0; WINDOW_SAMPLES + MOONSHINE_SAMPLE_RATE];
        let mut state = MoonshineState::new();
        for (stop, expected) in [(false, 2), (true, 1)] {
            let mut windows = 0;
            state.transcribe(&model, &samples, None, &mut |_, text| {
                assert_eq!(text, "");
                windows += 1;
                if stop { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }).unwrap();
            assert_eq!(windows, expected);
        }
    }

    #[test]
    fn unusable_audio_is_quiet_or_an_error() {
        let dir = write_model("audio", &tensors(), None);
        let model = Moonshine::load(&dir.0).unwrap();
        let mut state = MoonshineState::new();
        let mut hear = |samples: &[f32]| state.transcribe(&model, samples, None, &mut |_, _| panic!("heard a window"));
        assert_eq!((encoder_frames(MIN_SAMPLES - 1), encoder_frames(MIN_SAMPLES)), (0, 1));
        hear(&[]).unwrap();
        hear(&hum(MIN_SAMPLES - 1)).unwrap();
        assert!(matches!(hear(&[0.0, f32::NAN]), Err(MoonshineError::Audio(_))));
    }

    #[test]
    fn long_audio_is_cut_at_a_pause() {
        let mut samples = hum(WINDOW_SAMPLES + 1);
        assert_eq!(window_len(&samples[1..]), WINDOW_SAMPLES);
        let pause = 26 * MOONSHINE_SAMPLE_RATE;
        samples[pause..pause + CUT_FRAME].fill(0.0);
        assert_eq!(window_len(&samples), pause + CUT_FRAME / 2);
    }

    #[test]
    fn pieces_join_into_utf8_and_specials_are_silent() {
        let pieces = Pieces::parse(TOKENIZER, 8).unwrap();
        let bytes: Vec<u8> = [1, 5, 3, 4, 6, 7, 2].iter().flat_map(|&id| pieces.get(id)).copied().collect();
        assert_eq!(String::from_utf8(bytes).unwrap(), " caf\u{e9}s");
        assert!(matches!(Pieces::parse(TOKENIZER, 9), Err(MoonshineError::Tokenizer(_))), "a gap");
        assert!(matches!(Pieces::parse(TOKENIZER, 7), Err(MoonshineError::Tokenizer(_))), "an id outside");
    }

    #[test]
    fn contradicting_tokens_are_refused_and_only_specials_are_silent() {
        let audible = TOKENIZER.replace(r#""<<ST_0>>","special":true"#, r#""\u2581<<ST_0>>","special":false"#);
        assert_eq!(Pieces::parse(&audible, 8).unwrap().get(7), b" <<ST_0>>");
        for (from, to, why) in [
            // Two pieces for an id, two ids for a piece, and the same pair again.
            (r#""s":6"#, r#""s":6,"t":6"#, r#"token 6 ("t") contradicts another entry"#),
            (r#""s":6"#, r#""s":5,"s":6"#, r#"token 5 ("s") contradicts another entry"#),
            (r#""s":6"#, r#""s":6,"s":7"#, r#"token 7 ("s") contradicts another entry"#),
            (r#""s":6"#, r#""s":6,"s":6"#, "token 6 is listed twice"),
            // Added tokens against the vocabulary and one another.
            (r#""id":2,"content":"</s>""#, r#""id":2,"content":"<end>""#, r#"token 2 ("<end>") contradicts another entry"#),
            (r#""id":7,"content":"<<ST_0>>""#, r#""id":7,"content":"s""#, r#"token 7 ("s") contradicts another entry"#),
            (r#""id":7,"content":"<<ST_0>>""#, r#""id":2,"content":"</s>""#, "token 2 is listed twice"),
        ] {
            assert!(TOKENIZER.contains(from));
            match Pieces::parse(&TOKENIZER.replace(from, to), 8) {
                Err(MoonshineError::Tokenizer(found)) => assert_eq!(found, why),
                _ => panic!("{to} was not refused"),
            }
        }
    }

    #[test]
    fn consecutive_27s_then_28s_windows_stay_within_exact_capacity_budget() {
        let dir = write_model("cap_growth", &tensors(), None);
        let mut model = Moonshine::load(&dir.0).unwrap();
        say_only(&mut model, [0, 7]);
        let mut state = MoonshineState::new();
        let w27 = vec![0.0; 27 * MOONSHINE_SAMPLE_RATE];
        let w28 = vec![0.0; WINDOW_SAMPLES];
        for clip in [&w27[..], &w28[..]] {
            state.transcribe(&model, clip, Some(2), &mut |_, _| ControlFlow::Continue(())).unwrap();
        }
        let max_count = encoder_frames(MAX_ENCODED);
        let d = model.config.hidden_size;
        for cache in &state.layers {
            assert_eq!(cache.cross_keys.capacity(), max_count * d);
            assert_eq!(cache.cross_values.capacity(), max_count * d);
            assert_eq!(cache.own_keys.capacity(), model.config.max_position_embeddings * d);
            assert_eq!(cache.own_values.capacity(), model.config.max_position_embeddings * d);
        }
        let s = &state.scratch;
        let state_cap: u64 = [
            state.audio.capacity(),
            state.x.capacity(),
            state.encoded.capacity(),
            state.logits.capacity(),
            s.windows.capacity(),
            s.stem.capacity(),
            s.normed.capacity(),
            s.q.capacity(),
            s.k.capacity(),
            s.v.capacity(),
            s.heads_q.capacity(),
            s.heads_k.capacity(),
            s.heads_v.capacity(),
            s.scores.capacity(),
            s.mixed.capacity(),
            s.wide.capacity(),
            s.out.capacity(),
        ]
        .into_iter()
        .chain(state.layers.iter().flat_map(|c| [
            c.own_keys.capacity(),
            c.own_values.capacity(),
            c.cross_keys.capacity(),
            c.cross_values.capacity(),
        ]))
        .map(|n| n as u64)
        .sum();
        assert!(
            state_cap <= model.config.working_floats().unwrap(),
            "allocated state capacity {state_cap} exceeds working_floats {}",
            model.config.working_floats().unwrap(),
        );
    }

    #[test]
    fn activations_match_their_definitions() {
        for i in -2000..=2000 {
            let x = i as f32 * 0.01;
            let wide = x as f64;
            assert!((exp(x) as f64 / wide.exp() - 1.0).abs() < 1e-6, "exp {x}");
            assert!((tanh(x) as f64 - wide.tanh()).abs() < 3e-7, "tanh {x}");
            assert!((silu(x) as f64 - wide / (1.0 + (-wide).exp())).abs() < 1e-6 * wide.abs().max(1.0), "silu {x}");
        }
        // x * Phi(x) from normal distribution tables.
        for (x, want) in [(0.0, 0.0), (1.0, 0.841_344_75), (-1.0, -0.158_655_25), (2.0, 1.954_499_7), (-3.0, -0.004_049_694), (-20.0, 0.0)] {
            assert!((gelu(x) - want).abs() < 1e-6, "gelu {x}: {}", gelu(x));
        }
    }
}
