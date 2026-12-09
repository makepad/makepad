//! MRT3 weights: a fail-closed safetensors reader over the upstream JAX key map
//! (`checkpoints/mrt3_base.safetensors` + `resources/spectrostream/encoder.safetensors`),
//! Flax Dense / Conv / ConvTranspose layout conversion, resident linear weights in F32, BF16
//! or Q8_0, and a deterministic synthetic generator that walks the same key map.

use super::conv_stream::{conv_transpose_weights_from_jax, conv_weights_from_jax, Conv2dWeights};
use super::depthformer::{AttnWeights, DepthLayerWeights, DepthformerWeights, EncoderLayerWeights, FfnWeights, TemporalLayerWeights};
use super::ops::splitmix64;
use super::spectrostream::{
    decoder_grid_channels, decoder_stages, encoder_flat_dim, encoder_stages, latent_freq_bins, DecoderUnitWeights, EncoderUnitWeights, RvqCodebooks,
    SpectroDecoderWeights, SpectroEncoderWeights,
};
use super::{Mrt3Config, Mrt3WeightPrecision, MRT3_MULAN_CHANNELS, MRT3_NUM_RESERVED_TOKENS, MRT3_OUTPUT_CODEC_CHANNELS};
use crate::backend::{F32Weight, WeightOwner};
use crate::{DiffusionError, Result};
use makepad_ai_common::raw_st::Flux2SafetensorsHeader;
use makepad_ai_loader::quant::{bf16_to_f32, dequantize_q8_0, TensorType, QK};
use makepad_ai_loader::{host_floor, quant_encode};
use std::path::Path;
use std::sync::Arc;

const Q8_0_BLOCK_BYTES: usize = 34;

pub enum Mrt3LinearData {
    F32(F32Weight),
    Bf16(Vec<u8>),
    Q8_0(Vec<u8>),
}

pub struct Mrt3LinearWeight {
    pub cache_key: String,
    pub rows: usize, // N (out_features)
    pub cols: usize, // K (in_features)
    pub data: Mrt3LinearData,
    pub bias: Option<Vec<f32>>,
}

fn f32_to_bf16(v: f32) -> u16 {
    let bits = v.to_bits();
    (bits.wrapping_add(0x7fff + ((bits >> 16) & 1)) >> 16) as u16
}

/// A narrowed BF16 word is checked again: a finite f32 near `f32::MAX` rounds to infinity.
/// (Q8_0's encoder refuses a block whose f16 scale overflows itself.)
fn bf16_finite(word: u16) -> bool {
    word & 0x7f80 != 0x7f80
}

impl Mrt3LinearWeight {
    /// Row-major `[rows, cols]` values (torch `nn.Linear` layout) -> a resident weight.
    pub fn from_rows(
        owner: &Arc<WeightOwner>,
        cache_key: &str,
        (rows, cols): (usize, usize),
        values: &[f32],
        bias: Option<Vec<f32>>,
        precision: Mrt3WeightPrecision,
    ) -> Result<Self> {
        if Some(values.len()) != rows.checked_mul(cols) {
            return Err(DiffusionError::model(format!("mrt3 linear {cache_key}: shape mismatch")));
        }
        Self::from_fn(owner, cache_key, (rows, cols), |r, c| values[r * cols + c], bias, precision)
    }

    /// A resident weight whose element `(r, c)` is `value(r, c)`, written straight into its
    /// destination (F32 storage, BF16 or Q8_0 bytes; one row of scratch for Q8_0): a Flax
    /// `[in, out]` kernel transposes on the fly, with no full-size intermediate. The destination
    /// is checked against the host-memory floor before it is allocated, and every narrowed
    /// value is checked finite.
    pub fn from_fn(
        owner: &Arc<WeightOwner>,
        cache_key: &str,
        (rows, cols): (usize, usize),
        value: impl Fn(usize, usize) -> f32,
        bias: Option<Vec<f32>>,
        precision: Mrt3WeightPrecision,
    ) -> Result<Self> {
        let fail = |what: String| DiffusionError::model(format!("mrt3 linear {cache_key}: {what}"));
        let numel = rows.checked_mul(cols).ok_or_else(|| fail("overflows its size".into()))?;
        if bias.as_ref().is_some_and(|b| b.len() != rows) {
            return Err(fail("shape mismatch".into()));
        }
        if precision == Mrt3WeightPrecision::Q8_0 && cols % QK != 0 {
            return Err(fail(format!("{cols} columns is not a multiple of 32 (Q8_0)")));
        }
        let bytes = match precision {
            Mrt3WeightPrecision::F32 => (numel as u64).saturating_mul(4),
            Mrt3WeightPrecision::Bf16 => (numel as u64).saturating_mul(2),
            Mrt3WeightPrecision::Q8_0 => (numel / QK * Q8_0_BLOCK_BYTES) as u64,
        };
        host_floor::check(bytes, format!("mrt3 {cache_key}")).map_err(DiffusionError::model)?;
        let data = match precision {
            Mrt3WeightPrecision::F32 => Mrt3LinearData::F32(F32Weight::new(owner, cache_key, numel, |dst| {
                for (r, row) in dst.chunks_exact_mut(cols.max(1)).enumerate() {
                    row.iter_mut().enumerate().for_each(|(c, v)| *v = value(r, c));
                }
                Ok::<(), DiffusionError>(())
            })?),
            Mrt3WeightPrecision::Bf16 => {
                let mut out = Vec::new();
                out.try_reserve_exact(numel * 2).map_err(|_| fail(format!("cannot reserve {bytes} bytes")))?;
                for r in 0..rows {
                    for c in 0..cols {
                        let word = f32_to_bf16(value(r, c));
                        if !bf16_finite(word) {
                            return Err(fail(format!("element ({r}, {c}) is not finite in BF16")));
                        }
                        out.extend_from_slice(&word.to_le_bytes());
                    }
                }
                Mrt3LinearData::Bf16(out)
            }
            Mrt3WeightPrecision::Q8_0 => {
                let mut out = Vec::new();
                out.try_reserve_exact(bytes as usize).map_err(|_| fail(format!("cannot reserve {bytes} bytes")))?;
                out.resize(bytes as usize, 0);
                let mut row = vec![0.0f32; cols];
                for (r, dst) in out.chunks_exact_mut((cols / QK * Q8_0_BLOCK_BYTES).max(1)).enumerate() {
                    row.iter_mut().enumerate().for_each(|(c, v)| *v = value(r, c));
                    quant_encode::encode(TensorType::Q8_0, &row, dst).map_err(|e| fail(format!("row {r}: {e}")))?;
                }
                Mrt3LinearData::Q8_0(out)
            }
        };
        Ok(Self { cache_key: cache_key.to_owned(), rows, cols, data, bias })
    }

    /// Row `r` as f32 (the CPU reference path).
    pub fn dequant_row(&self, r: usize, out: &mut [f32]) {
        let k = self.cols;
        match &self.data {
            Mrt3LinearData::F32(w) => out.copy_from_slice(&w.as_slice()[r * k..(r + 1) * k]),
            Mrt3LinearData::Bf16(b) => {
                for (c, o) in out.iter_mut().enumerate() {
                    let i = 2 * (r * k + c);
                    *o = bf16_to_f32(u16::from_le_bytes([b[i], b[i + 1]]));
                }
            }
            Mrt3LinearData::Q8_0(b) => {
                let blocks = k / QK;
                for (bi, chunk) in out.chunks_exact_mut(QK).enumerate() {
                    dequantize_q8_0(&b[(r * blocks + bi) * Q8_0_BLOCK_BYTES..][..Q8_0_BLOCK_BYTES], chunk);
                }
            }
        }
    }
}

pub struct Mrt3Weights {
    pub config: Mrt3Config,
    pub owner: Arc<WeightOwner>,
    pub depthformer: DepthformerWeights, // includes `to_logits_slices: [Mrt3LinearWeight; 12]`
    pub spectro_enc: SpectroEncoderWeights,
    pub spectro_dec: SpectroDecoderWeights,
    pub rvq: RvqCodebooks,
    /// Full mulan embedding table (`[12 * (7 + mulan_codebook), mulan_embed_dim]` rows) shared
    /// between encoder branch 0 and `MulanRvqQuantizer` (codebook rows `7..7+mulan_codebook` per level).
    pub mulan_embedding: Vec<f32>,
}

/// A tensor as handed out by the synthetic generator (JAX layout, f32).
#[derive(Clone, Debug)]
pub struct RawTensor {
    pub name: String,
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

impl Mrt3Weights {
    pub fn load_safetensors(checkpoint_path: &Path, encoder_path: &Path, precision: Mrt3WeightPrecision, progress: &mut dyn FnMut(&str, f64)) -> Result<Self> {
        Self::load_safetensors_with_config(&Mrt3Config::base(), checkpoint_path, encoder_path, precision, progress)
    }

    /// [`Self::load_safetensors`] for any validated config (the synthetic configs in tests).
    pub fn load_safetensors_with_config(
        cfg: &Mrt3Config,
        checkpoint_path: &Path,
        encoder_path: &Path,
        precision: Mrt3WeightPrecision,
        progress: &mut dyn FnMut(&str, f64),
    ) -> Result<Self> {
        let mut ckpt = CheckedSafetensors::open(checkpoint_path)?;
        let mut enc = CheckedSafetensors::open(encoder_path)?;
        let total = ckpt
            .total_elements()?
            .checked_add(enc.total_elements()?)
            .ok_or_else(|| DiffusionError::model("mrt3 weights: the two files' element counts overflow"))? as f64;
        build(cfg, precision, &mut ckpt, &mut enc, progress, total)
    }

    pub fn synthetic_for_test(cfg: &Mrt3Config, precision: Mrt3WeightPrecision, seed: u64) -> Result<Self> {
        Ok(Self::synthetic_with_tensors(cfg, precision, seed)?.0)
    }

    /// Synthetic weights plus the JAX-layout tensors they came from (checkpoint, encoder file).
    pub fn synthetic_with_tensors(cfg: &Mrt3Config, precision: Mrt3WeightPrecision, seed: u64) -> Result<(Self, Vec<RawTensor>, Vec<RawTensor>)> {
        let mut ckpt = SyntheticSource { rng: seed ^ 0x6d72_7433, recorded: Vec::new() };
        let mut enc = SyntheticSource { rng: seed ^ 0x656e_6331, recorded: Vec::new() };
        let w = build(cfg, precision, &mut ckpt, &mut enc, &mut |_, _| {}, 0.0)?;
        Ok((w, ckpt.recorded, enc.recorded))
    }
}

/// Fail-closed safetensors access: the header parses exactly (`Flux2SafetensorsHeader::load`:
/// within the file, each name once, exact integer offsets) and no two tensors share bytes; dtype,
/// exact shape, byte span, file bounds, host-memory floor and finiteness are checked for every
/// tensor before its bytes are used.
pub struct CheckedSafetensors {
    header: Flux2SafetensorsHeader,
    file_len: u64,
}

struct CheckedSpan {
    offset: u64,
    bytes: u64,
    numel: u64,
    bf16: bool,
}

impl CheckedSafetensors {
    pub fn open(path: &Path) -> Result<Self> {
        let file_len = std::fs::metadata(path).map_err(|e| DiffusionError::io(path, e.to_string()))?.len();
        let header = Flux2SafetensorsHeader::load(path)?;
        let mut spans: Vec<(u64, u64, &str)> =
            header.tensors.iter().map(|(name, i)| (i.data_offsets.0, i.data_offsets.1, name.as_str())).filter(|s| s.1 > s.0).collect();
        spans.sort_unstable();
        if let Some(pair) = spans.windows(2).find(|pair| pair[1].0 < pair[0].1) {
            return Err(DiffusionError::model(format!(
                "mrt3 weights: tensors '{}' and '{}' overlap in {}",
                pair[0].2,
                pair[1].2,
                path.display()
            )));
        }
        Ok(Self { header, file_len })
    }

    pub fn path(&self) -> &Path {
        &self.header.path
    }

    pub fn shape(&self, name: &str) -> Option<Vec<usize>> {
        self.header.tensor(name).map(|i| i.shape.iter().map(|&d| d as usize).collect())
    }

    /// Every tensor's elements together; an overflow is an error, not a saturated count.
    pub fn total_elements(&self) -> Result<u64> {
        self.header
            .tensors
            .values()
            .try_fold(0u64, |total, i| i.shape.iter().try_fold(1u64, |a, &d| a.checked_mul(d))?.checked_add(total))
            .ok_or_else(|| DiffusionError::model(format!("mrt3 weights: element count of {} overflows", self.path().display())))
    }

    fn check(&self, name: &str, shape: &[usize]) -> Result<CheckedSpan> {
        let fail = |what: String| Err(DiffusionError::model(format!("mrt3 weights: tensor '{name}' {what}")));
        let Some(info) = self.header.tensor(name) else {
            return Err(DiffusionError::model(format!("mrt3 weights: missing tensor '{name}' in {}", self.path().display())));
        };
        let (elem, bf16) = match info.dtype.as_str() {
            "F32" => (4u64, false),
            "BF16" => (2u64, true),
            other => return fail(format!("has unsupported dtype {other} (F32 or BF16 only)")),
        };
        if info.shape.len() != shape.len() || info.shape.iter().zip(shape).any(|(a, &b)| *a != b as u64) {
            return fail(format!("has shape {:?}, expected {shape:?}", info.shape));
        }
        let numel = shape.iter().try_fold(1u64, |acc, &d| acc.checked_mul(d as u64));
        let Some(bytes) = numel.and_then(|n| n.checked_mul(elem)) else {
            return fail("overflows its byte size".into());
        };
        let (start, end) = info.data_offsets;
        if end < start || end - start != bytes {
            return fail(format!("spans {} bytes, expected {bytes} for its shape and dtype", end.wrapping_sub(start)));
        }
        let file_end = 8u64.checked_add(self.header.header_len).and_then(|o| o.checked_add(end));
        if file_end.is_none_or(|e| e > self.file_len) {
            return fail(format!("ends past the end of {} ({} bytes)", self.path().display(), self.file_len));
        }
        Ok(CheckedSpan { offset: 8 + self.header.header_len + start, bytes, numel: numel.unwrap_or(0), bf16 })
    }

    /// The whole tensor as f32; `shape` must match the header exactly.
    pub fn read_f32(&self, name: &str, shape: &[usize]) -> Result<Vec<f32>> {
        let c = self.check(name, shape)?;
        self.read_span(name, c.offset, c.bytes, c.numel, c.bf16)
    }

    /// Slice `index` of axis 0 of a scanned tensor of `shape` (`[n_layers, ...]`).
    pub fn read_f32_axis0(&self, name: &str, shape: &[usize], index: usize) -> Result<Vec<f32>> {
        let c = self.check(name, shape)?;
        let n0 = shape.first().copied().unwrap_or(0) as u64;
        if index as u64 >= n0 {
            return Err(DiffusionError::model(format!("mrt3 weights: scanned tensor '{name}' has no layer {index}")));
        }
        let (bytes, numel) = (c.bytes / n0, c.numel / n0);
        self.read_span(name, c.offset + index as u64 * bytes, bytes, numel, c.bf16)
    }

    fn read_span(&self, name: &str, offset: u64, bytes: u64, numel: u64, bf16: bool) -> Result<Vec<f32>> {
        use std::io::{Read, Seek, SeekFrom};
        host_floor::check(bytes.saturating_add(numel.saturating_mul(4)), format!("mrt3 {name}")).map_err(DiffusionError::model)?;
        let path = self.path();
        let io = |e: std::io::Error| DiffusionError::io(path, e.to_string());
        let mut file = std::fs::File::open(path).map_err(io)?;
        file.seek(SeekFrom::Start(offset)).map_err(io)?;
        let mut raw = vec![0u8; bytes as usize];
        file.read_exact(&mut raw).map_err(io)?;
        let values: Vec<f32> = if bf16 {
            raw.chunks_exact(2).map(|c| bf16_to_f32(u16::from_le_bytes([c[0], c[1]]))).collect()
        } else {
            raw.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
        };
        if values.iter().any(|v| !v.is_finite()) {
            return Err(DiffusionError::model(format!("mrt3 weights: tensor '{name}' holds non-finite values")));
        }
        Ok(values)
    }
}

#[derive(Clone, Copy, Debug)]
enum Dim {
    Exact(usize),
    Min { min: usize, nominal: usize },
}
use Dim::Exact as X;

fn dims_match(spec: &[Dim], shape: &[usize]) -> bool {
    spec.len() == shape.len()
        && spec.iter().zip(shape).all(|(d, &s)| match *d {
            Dim::Exact(n) => s == n,
            Dim::Min { min, .. } => s >= min,
        })
}

#[derive(Clone, Copy, Debug)]
enum Init {
    Std(f32),
    Gain,
}

enum Lookup {
    Present(Vec<usize>),
    Absent,
    Synthetic,
}

trait TensorSource {
    fn lookup(&self, name: &str) -> Lookup;
    fn read(&mut self, name: &str, shape: &[usize], init: Init) -> Result<Vec<f32>>;
    fn read_axis0(&mut self, name: &str, shape: &[usize], index: usize) -> Result<Vec<f32>>;
}

impl TensorSource for CheckedSafetensors {
    fn lookup(&self, name: &str) -> Lookup {
        self.shape(name).map_or(Lookup::Absent, Lookup::Present)
    }
    fn read(&mut self, name: &str, shape: &[usize], _: Init) -> Result<Vec<f32>> {
        self.read_f32(name, shape)
    }
    fn read_axis0(&mut self, name: &str, shape: &[usize], index: usize) -> Result<Vec<f32>> {
        self.read_f32_axis0(name, shape, index)
    }
}

/// Deterministic generator standing in for a checkpoint; records every tensor it hands out.
struct SyntheticSource {
    rng: u64,
    recorded: Vec<RawTensor>,
}

impl TensorSource for SyntheticSource {
    fn lookup(&self, _: &str) -> Lookup {
        Lookup::Synthetic
    }
    fn read(&mut self, name: &str, shape: &[usize], init: Init) -> Result<Vec<f32>> {
        let n: usize = shape.iter().product();
        let data: Vec<f32> = (0..n)
            .map(|_| {
                let u = (splitmix64(&mut self.rng) >> 40) as f32 / (1u64 << 23) as f32 - 1.0;
                match init {
                    Init::Std(s) => u * s * 3f32.sqrt(),
                    Init::Gain => 1.0 + 0.1 * u,
                }
            })
            .collect();
        self.recorded.push(RawTensor { name: name.to_owned(), shape: shape.to_vec(), data: data.clone() });
        Ok(data)
    }
    fn read_axis0(&mut self, name: &str, _: &[usize], _: usize) -> Result<Vec<f32>> {
        Err(DiffusionError::model(format!("mrt3 synthetic weights have no scanned tensor '{name}'")))
    }
}

#[derive(Clone, Copy)]
enum Src {
    Ckpt,
    Enc,
}

struct Builder<'a> {
    cfg: &'a Mrt3Config,
    ckpt: &'a mut dyn TensorSource,
    enc: &'a mut dyn TensorSource,
    owner: Arc<WeightOwner>,
    precision: Mrt3WeightPrecision,
    progress: &'a mut dyn FnMut(&str, f64),
    total: f64,
    done: f64,
}

impl Builder<'_> {
    fn tick(&mut self, name: &str, n: usize) {
        self.done += n as f64;
        if self.total > 0.0 {
            (self.progress)(name, (self.done / self.total).min(1.0));
        }
    }

    fn fetch(&mut self, src: Src, name: &str, alts: &[Vec<Dim>], init: Init) -> Result<(Vec<usize>, Vec<f32>)> {
        let source: &mut dyn TensorSource = match src {
            Src::Ckpt => &mut *self.ckpt,
            Src::Enc => &mut *self.enc,
        };
        let shape = match source.lookup(name) {
            Lookup::Synthetic => alts[0].iter().map(|d| match *d {
                Dim::Exact(n) => n,
                Dim::Min { nominal, .. } => nominal,
            }).collect(),
            Lookup::Present(shape) if alts.iter().any(|a| dims_match(a, &shape)) => shape,
            Lookup::Present(shape) => {
                return Err(DiffusionError::model(format!("mrt3 weights: tensor '{name}' has shape {shape:?}, expected one of {alts:?}")))
            }
            Lookup::Absent => return Err(DiffusionError::model(format!("mrt3 weights: missing tensor '{name}'"))),
        };
        let data = source.read(name, &shape, init)?;
        self.tick(name, data.len());
        Ok((shape, data))
    }

    /// Layer `i` of a transformer stack: per-layer `x_layers_{i}` or scanned `x_layers` (axis 0 = layers).
    fn layer_with_shape(&mut self, prefix: &str, i: usize, n: usize, rest: &str, alts: &[Vec<Dim>], init: Init) -> Result<(Vec<usize>, Vec<f32>)> {
        let per = format!("{prefix}/x_layers_{i}/{rest}");
        if !matches!(self.ckpt.lookup(&per), Lookup::Absent) {
            return self.fetch(Src::Ckpt, &per, alts, init);
        }
        let scanned = format!("{prefix}/x_layers/{rest}");
        match self.ckpt.lookup(&scanned) {
            Lookup::Present(shape) if shape.first() == Some(&n) && alts.iter().any(|a| dims_match(a, &shape[1..])) => {
                let data = self.ckpt.read_axis0(&scanned, &shape, i)?;
                self.tick(&scanned, data.len());
                Ok((shape[1..].to_vec(), data))
            }
            Lookup::Present(shape) => Err(DiffusionError::model(format!(
                "mrt3 weights: scanned tensor '{scanned}' has shape {shape:?}, expected [{n}] + one of {alts:?}"
            ))),
            _ => Err(DiffusionError::model(format!("mrt3 weights: missing tensor '{per}' (or scanned '{scanned}')"))),
        }
    }

    fn layer(&mut self, prefix: &str, i: usize, n: usize, rest: &str, alts: &[Vec<Dim>], init: Init) -> Result<Vec<f32>> {
        Ok(self.layer_with_shape(prefix, i, n, rest, alts, init)?.1)
    }

    /// Flax Dense `[in, out]` -> a resident `[out, in]` weight, transposed as it is written.
    fn linear(&self, key: &str, (dout, din): (usize, usize), jax_in_out: &[f32], bias: Option<Vec<f32>>) -> Result<Mrt3LinearWeight> {
        if Some(jax_in_out.len()) != din.checked_mul(dout) {
            return Err(DiffusionError::model(format!("mrt3 linear {key}: shape mismatch")));
        }
        Mrt3LinearWeight::from_fn(&self.owner, key, (dout, din), |o, i| jax_in_out[i * dout + o], bias, self.precision)
    }

    #[allow(clippy::too_many_arguments)]
    fn attn(&mut self, prefix: &str, i: usize, n: usize, block: &str, d: usize, (heads, dh): (usize, usize), sinks: bool) -> Result<AttnWeights> {
        let hd = heads * dh;
        let key = |rest: &str| format!("{prefix}/x_layers_{i}/{block}/{rest}");
        let pre_norm = self.layer(prefix, i, n, &format!("{block}/pre_norm/scale"), &[vec![X(d)]], Init::Gain)?;
        let post_norm = self.layer(prefix, i, n, &format!("{block}/post_norm/scale"), &[vec![X(d)]], Init::Gain)?;
        let proj_alts = [vec![X(d), X(hd)], vec![X(d), X(heads), X(dh)]];
        let proj = |b: &mut Self, name: &str| -> Result<Mrt3LinearWeight> {
            let rest = format!("{block}/attention/{name}/kernel");
            let data = b.layer(prefix, i, n, &rest, &proj_alts, Init::Std(1.0 / (d as f32).sqrt()))?;
            b.linear(&key(&format!("attention/{name}/kernel")), (hd, d), &data, None)
        };
        let q = proj(self, "query_projection")?;
        let k = proj(self, "key_projection")?;
        let v = proj(self, "value_projection")?;
        let sink = if sinks {
            Some(self.layer(prefix, i, n, &format!("{block}/attention/sink_scalars"), &[vec![X(heads)]], Init::Std(1.0))?)
        } else {
            None
        };
        // Upstream `sequence_layers` `output_projection/kernel` has shape `[d, heads, dh]`
        // (einsum `btnh,dnh->btd`), which is already `[out = d, in = heads * dh]` row-major.
        // `[hd, d]` and `[heads, dh, d]` are Flax Dense `[in, out]` and transpose on load.
        // `d = heads * dh` with `dh >= 2`, so `[d, heads, dh]` never collides with `[heads, dh, d]`.
        let o_alts = [vec![X(hd), X(d)], vec![X(d), X(heads), X(dh)], vec![X(heads), X(dh), X(d)]];
        let (o_shape, od) = self.layer_with_shape(prefix, i, n, &format!("{block}/output_projection/kernel"), &o_alts, Init::Std(1.0 / (hd as f32).sqrt()))?;
        let o_key = key("output_projection/kernel");
        let o = if o_shape == [d, heads, dh] {
            Mrt3LinearWeight::from_rows(&self.owner, &o_key, (d, hd), &od, None, self.precision)?
        } else {
            self.linear(&o_key, (d, hd), &od, None)?
        };
        Ok(AttnWeights { pre_norm, post_norm, q, k, v, o, sink })
    }

    fn ffn(&mut self, prefix: &str, i: usize, n: usize, d: usize, f: usize) -> Result<FfnWeights> {
        let key = |rest: &str| format!("{prefix}/x_layers_{i}/ffn/{rest}");
        let pre_norm = self.layer(prefix, i, n, "ffn/pre_norm/scale", &[vec![X(d)]], Init::Gain)?;
        let post_norm = self.layer(prefix, i, n, "ffn/post_norm/scale", &[vec![X(d)]], Init::Gain)?;
        // One source matrix at a time: each is converted (and dropped) before the next is read.
        let k1 = self.layer(prefix, i, n, "ffn/ffn_layer1/kernel", &[vec![X(d), X(f)]], Init::Std(1.0 / (d as f32).sqrt()))?;
        let b1 = self.layer(prefix, i, n, "ffn/ffn_layer1/bias", &[vec![X(f)]], Init::Std(0.02))?;
        let w1 = self.linear(&key("ffn_layer1/kernel"), (f, d), &k1, Some(b1))?;
        drop(k1);
        let k2 = self.layer(prefix, i, n, "ffn/ffn_layer2/kernel", &[vec![X(f), X(d)]], Init::Std(1.0 / (f as f32).sqrt()))?;
        let b2 = self.layer(prefix, i, n, "ffn/ffn_layer2/bias", &[vec![X(d)]], Init::Std(0.02))?;
        let w2 = self.linear(&key("ffn_layer2/kernel"), (d, f), &k2, Some(b2))?;
        Ok(FfnWeights { pre_norm, post_norm, w1, w2 })
    }

    fn vector(&mut self, src: Src, name: &str, len: usize, init: Init) -> Result<Vec<f32>> {
        Ok(self.fetch(src, name, &[vec![X(len)]], init)?.1)
    }

    fn depthformer(&mut self) -> Result<(Vec<f32>, DepthformerWeights)> {
        let c = self.cfg.clone();
        let (d, dd, cb) = (c.d_model, c.depth_d_model, c.codec_codebook);
        let body = "params/depthformer/encoder/body";
        let mulan = format!("{body}/layers_1/branched_mulan_embedder/mulan_embedder");
        let (rows, per) = (c.mulan_rows(), 7 + c.mulan_codebook);
        let alts = [
            vec![Dim::Min { min: rows, nominal: rows }, X(c.mulan_embed_dim)],
            vec![X(MRT3_MULAN_CHANNELS), Dim::Min { min: per, nominal: per }, X(c.mulan_embed_dim)],
        ];
        let (shape, mut table) = self.fetch(Src::Ckpt, &format!("{mulan}/mulan_dequantizer/embedding"), &alts, Init::Std(0.5))?;
        let mulan_embedding = if shape.len() == 3 {
            (0..MRT3_MULAN_CHANNELS).flat_map(|i| table[i * shape[1] * shape[2]..][..per * shape[2]].iter().copied()).collect()
        } else {
            table.truncate(rows * c.mulan_embed_dim);
            table
        };
        let adapter_key = format!("{mulan}/depth_input_adapter/kernel");
        let ad = self.fetch(Src::Ckpt, &adapter_key, &[vec![X(c.mulan_embed_dim), X(d)]], Init::Std(1.0 / (c.mulan_embed_dim as f32).sqrt()))?.1;
        let mulan_adapter = self.linear(&adapter_key, (d, c.mulan_embed_dim), &ad, None)?;
        let reg = [vec![Dim::Min { min: c.regular_vocab_unpadded(), nominal: c.regular_vocab_padded }, X(d)]];
        let regular_embedding = self.fetch(Src::Ckpt, &format!("{body}/layers_1/branched_regular_embedder/regular_embedder/embedding"), &reg, Init::Std(0.5))?.1;

        let heads = (c.num_heads, c.d_head);
        let enc_t = format!("{body}/transformer");
        let mut encoder_layers = Vec::new();
        for i in 0..c.enc_layers {
            let self_attn = self.attn(&enc_t, i, c.enc_layers, "self_attention", d, heads, true)?;
            encoder_layers.push(EncoderLayerWeights { self_attn, ffn: self.ffn(&enc_t, i, c.enc_layers, d, c.ffn_dim)? });
        }
        let encoder_ln_scale = self.vector(Src::Ckpt, &format!("{body}/encoder_ln/scale"), d, Init::Gain)?;
        let encoder_ln_bias = self.vector(Src::Ckpt, &format!("{body}/encoder_ln/bias"), d, Init::Std(0.02))?;
        let vocab = Dim::Min { min: c.target_vocab_size, nominal: c.target_vocab_size };
        let dec = "params/depthformer/decoder";
        let target_embedding = self.fetch(Src::Ckpt, &format!("{dec}/decoder_embedding/embedding/embedding"), &[vec![vocab, X(d)]], Init::Std(0.5))?.1;
        let temp_t = format!("{dec}/temporal_body/transformer");
        let mut temporal_layers = Vec::new();
        for i in 0..c.temp_layers {
            let self_attn = self.attn(&temp_t, i, c.temp_layers, "self_attention", d, heads, true)?;
            let cross_attn = self.attn(&temp_t, i, c.temp_layers, "cross_attention", d, heads, true)?;
            temporal_layers.push(TemporalLayerWeights { self_attn, cross_attn, ffn: self.ffn(&temp_t, i, c.temp_layers, d, c.ffn_dim)? });
        }
        let depth = format!("{dec}/depth_body");
        let dkey = format!("{depth}/depth_input_adapter/kernel");
        let da = self.fetch(Src::Ckpt, &dkey, &[vec![X(d), X(dd)]], Init::Std(1.0 / (d as f32).sqrt()))?.1;
        let depth_input_adapter = self.linear(&dkey, (dd, d), &da, None)?;
        let depth_t = format!("{depth}/transformer");
        let mut depth_layers = Vec::new();
        for i in 0..c.depth_layers {
            let self_attn = self.attn(&depth_t, i, c.depth_layers, "self_attention", dd, (c.depth_num_heads, c.depth_d_head), false)?;
            depth_layers.push(DepthLayerWeights { self_attn, ffn: self.ffn(&depth_t, i, c.depth_layers, dd, c.depth_ffn_dim)? });
        }
        let final_ln_scale = self.vector(Src::Ckpt, &format!("{depth}/final_ln/scale"), dd, Init::Gain)?;
        let final_ln_bias = self.vector(Src::Ckpt, &format!("{depth}/final_ln/bias"), dd, Init::Std(0.02))?;
        let (kshape, kernel) = self.fetch(Src::Ckpt, &format!("{depth}/to_logits/kernel"), &[vec![X(dd), vocab]], Init::Std(1.0 / (dd as f32).sqrt()))?;
        let v = kshape[1];
        let bias = self.vector(Src::Ckpt, &format!("{depth}/to_logits/bias"), v, Init::Std(0.02))?;
        let slices = (0..MRT3_OUTPUT_CODEC_CHANNELS)
            .map(|q| {
                let off = MRT3_NUM_RESERVED_TOKENS + q * cb;
                let key = format!("{depth}/to_logits/q{q}");
                let value = |r: usize, i: usize| kernel[i * v + off + r];
                Mrt3LinearWeight::from_fn(&self.owner, &key, (cb, dd), value, Some(bias[off..off + cb].to_vec()), self.precision)
            })
            .collect::<Result<Vec<_>>>()?;
        let to_logits_slices = <[Mrt3LinearWeight; MRT3_OUTPUT_CODEC_CHANNELS]>::try_from(slices).map_err(|_| DiffusionError::model("mrt3: to_logits slices"))?;
        Ok((
            mulan_embedding,
            DepthformerWeights {
                mulan_adapter,
                regular_embedding,
                encoder_layers,
                encoder_ln_scale,
                encoder_ln_bias,
                target_embedding: target_embedding.into(),
                temporal_layers,
                depth_input_adapter,
                depth_layers,
                final_ln_scale,
                final_ln_bias,
                to_logits_slices,
            },
        ))
    }

    /// Flax conv kernel `[k_t, k_f, c_in_g, groups*c_out_g]` or `[groups, k_t, k_f, c_in_g, c_out_g]`
    /// (1x1 ungrouped also `[1, c_in, c_out]` / `[c_in, c_out]`) + bias `[c_out]`. A grouped
    /// (stereo) conv may also share one filter bank across its groups, as the pinned SpectroStream
    /// encoder stores them: kernel `[k_t, k_f, c_in_g, c_out_g]` + bias `[c_out_g]` (or `[c_out]`),
    /// used for every group (a transpose conv's spatial flip then applies once to each copy).
    #[allow(clippy::too_many_arguments)]
    fn conv(&mut self, src: Src, name: &str, k: (usize, usize), c_in: usize, c_out: usize, groups: usize, transpose: bool) -> Result<Arc<Conv2dWeights>> {
        let (cin_g, cout_g) = (c_in / groups, c_out / groups);
        let mut alts = vec![vec![X(k.0), X(k.1), X(cin_g), X(c_out)]];
        if groups > 1 {
            alts.push(vec![X(groups), X(k.0), X(k.1), X(cin_g), X(cout_g)]);
            alts.push(vec![X(k.0), X(k.1), X(cin_g), X(cout_g)]);
        } else if k == (1, 1) {
            alts.push(vec![X(1), X(c_in), X(c_out)]);
            alts.push(vec![X(c_in), X(c_out)]);
        }
        let std = 0.6 / ((k.0 * k.1 * cin_g) as f32).sqrt();
        let (shape, data) = self.fetch(src, &format!("{name}/kernel"), &alts, Init::Std(std))?;
        if groups > 1 && shape.len() == 4 && shape[3] == cout_g {
            return self.shared_conv(src, name, k, (cin_g, cout_g), groups, transpose, data);
        }
        let group_major = if shape.len() == 5 || groups == 1 {
            data
        } else {
            let mut gm = vec![0.0f32; data.len()];
            for g in 0..groups {
                for tap in 0..k.0 * k.1 {
                    for ci in 0..cin_g {
                        for co in 0..cout_g {
                            gm[((g * k.0 * k.1 + tap) * cin_g + ci) * cout_g + co] = data[(tap * cin_g + ci) * c_out + g * cout_g + co];
                        }
                    }
                }
            }
            gm
        };
        let bias = self.vector(src, &format!("{name}/bias"), c_out, Init::Std(0.02))?;
        let w = if transpose {
            conv_transpose_weights_from_jax(&group_major, groups, k, (cin_g, cout_g), bias)?
        } else {
            conv_weights_from_jax(&group_major, groups, k, (cin_g, cout_g), bias)?
        };
        Ok(Arc::new(w))
    }

    /// One filter bank `[k_t, k_f, c_in_g, c_out_g]` (`data`) for every group: converted once as
    /// a single group (a transpose conv's flip included) and dropped, then the converted kernel
    /// repeated `groups` times after the host-memory floor. Both resident layouts, forward
    /// `[c_out, k_t, k_f, c_in_g]` and transpose `[c_in, k_t, k_f, c_out_g]`, keep a group's rows
    /// together, so the repeat is exactly the grouped layout.
    #[allow(clippy::too_many_arguments)]
    fn shared_conv(
        &mut self,
        src: Src,
        name: &str,
        k: (usize, usize),
        (cin_g, cout_g): (usize, usize),
        groups: usize,
        transpose: bool,
        data: Vec<f32>,
    ) -> Result<Arc<Conv2dWeights>> {
        let (_, bias) = self.fetch(src, &format!("{name}/bias"), &[vec![X(cout_g)], vec![X(groups * cout_g)]], Init::Std(0.02))?;
        let bias = if bias.len() == cout_g { bias.repeat(groups) } else { bias };
        let one = if transpose {
            conv_transpose_weights_from_jax(&data, 1, k, (cin_g, cout_g), vec![0.0; cout_g])?
        } else {
            conv_weights_from_jax(&data, 1, k, (cin_g, cout_g), vec![0.0; cout_g])?
        };
        drop(data);
        let len = one.kernel.len().checked_mul(groups).ok_or_else(|| DiffusionError::model(format!("mrt3 conv {name}: kernel size overflows")))?;
        host_floor::check((len as u64).saturating_mul(4), format!("mrt3 {name}")).map_err(DiffusionError::model)?;
        let mut kernel = Vec::new();
        kernel.try_reserve_exact(len).map_err(|_| DiffusionError::model(format!("host-memory: mrt3 conv {name} cannot reserve its kernel")))?;
        (0..groups).for_each(|_| kernel.extend_from_slice(&one.kernel));
        let w = Conv2dWeights { kernel, bias, k_t: k.0, k_f: k.1, c_in: groups * cin_g, c_out: groups * cout_g, groups };
        w.check("shared conv")?;
        Ok(Arc::new(w))
    }

    fn spectro_encoder(&mut self) -> Result<SpectroEncoderWeights> {
        let c = self.cfg.clone();
        let p = "params/encoder";
        let base_conv_first = self.conv(Src::Enc, &format!("{p}/base_conv_first/conv"), c.conv_kernel, 2 * c.channel_splits, c.channel_splits * c.enc_base_depth, c.channel_splits, false)?;
        let mut stages = Vec::new();
        for (i, s) in encoder_stages(&c).iter().enumerate() {
            let n = format!("{p}/encoder_{i}");
            stages.push(EncoderUnitWeights {
                conv_3x3: self.conv(Src::Enc, &format!("{n}/conv2d_3x3/conv"), (3, 3), s.c_in, s.c_in, s.groups, false)?,
                conv_a: self.conv(Src::Enc, &format!("{n}/conv2d_{}x{}_a/conv", s.kernel.0, s.kernel.1), s.kernel, s.c_in, s.c_out, s.groups, false)?,
                shortcut: if s.c_in != s.c_out { Some(self.conv(Src::Enc, &format!("{n}/shortcut_layer/conv1x1/conv"), (1, 1), s.c_in, s.c_out, s.groups, false)?) } else { None },
            });
        }
        let d = encoder_stages(&c)[6].c_out;
        let bottleneck = EncoderUnitWeights {
            conv_3x3: self.conv(Src::Enc, &format!("{p}/bottleneck/conv2d_3x3/conv"), (3, 3), d, d, 1, false)?,
            conv_a: self.conv(Src::Enc, &format!("{p}/bottleneck/conv2d_3x3_a/conv"), (3, 3), d, d, 1, false)?,
            shortcut: None,
        };
        let (flat, r) = (encoder_flat_dim(&c), c.rvq_dim);
        Ok(SpectroEncoderWeights {
            base_conv_first,
            stages,
            bottleneck,
            out_last: self.conv(Src::Enc, &format!("{p}/output_convs/conv1x1_last/conv"), (1, 1), flat, r, 1, false)?,
            out_b1: self.conv(Src::Enc, &format!("{p}/output_convs/shortcut_layer/conv1x1_b1/conv"), (1, 1), flat, flat, 1, false)?,
            out_b2: self.conv(Src::Enc, &format!("{p}/output_convs/shortcut_layer/conv1x1_b2/conv"), (1, 1), flat, r, 1, false)?,
        })
    }

    fn spectro_decoder(&mut self) -> Result<SpectroDecoderWeights> {
        let c = self.cfg.clone();
        let p = "params/soundstream/decoder";
        let grid = decoder_grid_channels(&c);
        let (flat, r) = (latent_freq_bins(&c) * grid, c.rvq_dim);
        let in_first = self.conv(Src::Ckpt, &format!("{p}/input_layer/conv1x1_first/conv"), (1, 1), r, flat, 1, false)?;
        let in_b1 = self.conv(Src::Ckpt, &format!("{p}/input_layer/shortcut_layer/conv1x1_b1/conv"), (1, 1), r, flat, 1, false)?;
        let in_b2 = self.conv(Src::Ckpt, &format!("{p}/input_layer/shortcut_layer/conv1x1_b2/conv"), (1, 1), flat, flat, 1, false)?;
        let in_res_a = self.conv(Src::Ckpt, &format!("{p}/input_layers_residual_unit/conv2d_3x3_a/conv"), (3, 3), grid, grid, 1, false)?;
        let in_res_b = self.conv(Src::Ckpt, &format!("{p}/input_layers_residual_unit/conv2d_3x3/conv"), (3, 3), grid, grid, 1, false)?;
        let mut stages = Vec::new();
        for (k, s) in decoder_stages(&c).iter().enumerate() {
            let n = format!("{p}/decoder_{k}");
            stages.push(DecoderUnitWeights {
                conv_t: self.conv(Src::Ckpt, &format!("{n}/conv2dtranspose_{}x{}/conv", s.kernel.0, s.kernel.1), s.kernel, s.c_in, s.c_out, s.groups, true)?,
                conv_3x3: self.conv(Src::Ckpt, &format!("{n}/conv2d_3x3/conv"), (3, 3), s.c_out, s.c_out, s.groups, false)?,
                shortcut: if s.c_in != s.c_out { Some(self.conv(Src::Ckpt, &format!("{n}/shortcut_layer/conv1x1/conv"), (1, 1), s.c_in, s.c_out, s.groups, false)?) } else { None },
            });
        }
        let base_conv_last =
            self.conv(Src::Ckpt, &format!("{p}/output_layer/base_conv_last/conv"), c.conv_kernel, c.channel_splits * c.dec_base_depth, 2 * c.channel_splits, c.channel_splits, false)?;
        Ok(SpectroDecoderWeights { in_first, in_b1, in_b2, in_res_a, in_res_b, stages, base_conv_last })
    }

    fn rvq(&mut self) -> Result<RvqCodebooks> {
        let c = self.cfg;
        let shape = [vec![X(c.rvq_codebooks), X(c.codec_codebook), X(c.rvq_dim)]];
        let data = self.fetch(Src::Ckpt, "params/soundstream/quantizer/embedding", &shape, Init::Std(0.5))?.1;
        RvqCodebooks::new(c.rvq_codebooks, c.codec_codebook, c.rvq_dim, data)
    }
}

fn build(
    cfg: &Mrt3Config,
    precision: Mrt3WeightPrecision,
    ckpt: &mut dyn TensorSource,
    enc: &mut dyn TensorSource,
    progress: &mut dyn FnMut(&str, f64),
    total: f64,
) -> Result<Mrt3Weights> {
    cfg.validate()?;
    let owner = Arc::new(WeightOwner::new("mrt3"));
    let mut b = Builder { cfg, ckpt, enc, owner: owner.clone(), precision, progress, total, done: 0.0 };
    let (mulan_embedding, depthformer) = b.depthformer()?;
    let spectro_dec = b.spectro_decoder()?;
    let rvq = b.rvq()?;
    let spectro_enc = b.spectro_encoder()?;
    Ok(Mrt3Weights { config: cfg.clone(), owner, depthformer, spectro_enc, spectro_dec, rvq, mulan_embedding })
}

#[cfg(test)]
#[path = "weights_tests.rs"]
mod tests;
