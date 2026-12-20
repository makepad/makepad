// Ported from Kandinsky ImageSR 2.0, kandinskylab/Kandinsky-ImageSR-2.0-Demo @ f8635f60
// (`baked_transformer.py`, `pipeline.py`, `tiling.py`). MIT License, Copyright (c) 2026 gen-ai-team.

//! Kandinsky ImageSR 2.0 (`kandinsky-imagesr-2`): a one-step flow super-resolution DiT over the FLUX.1
//! VAE latent, at x1 (enhance), x2 and x4.
//!
//! This module holds the network constants, the public types, the transformer file's header contract
//! and the host side of the tiled pipeline: replicate padding, tile positions, the bicubic LQ resize,
//! the boundary-aware Hann window and the bounded row-band blend. Every value is checked against the
//! reference bundle at [`KSR_REVISION`] (`transformer/config.json`, `model_index.json`, `pipeline.py`,
//! `tiling.py`, `image_processor.py`).

use crate::backend::{
    gpu_add, gpu_attention_planar_single, gpu_conv2d_planar_cached, gpu_conv2d_planar_strided,
    gpu_device_available, gpu_download, gpu_group_norm_planar, gpu_pool_clear, gpu_pool_keep,
    gpu_pool_phase_end, gpu_silu, gpu_upload, gpu_upsample_nearest2x, gpu_weight_cache_evict_owner,
    new_runtime, runtime_available, GpuTensor, WeightOwner,
};
use crate::kandinsky_sr_model::{ksr_predict, ksr_step, KsrTransformer, KsrWeights};
use crate::{emit_progress, DiffusionError, ProgressHook, Result};
use makepad_ai_flux::flux::FluxLatentShape;
use makepad_ai_flux::flux_vae::{
    CompiledFluxVae, CompiledFluxVaeEncoder, FluxVaeExecutionMode, LoadedFluxVaeWeights,
};
use makepad_ai_loader::{MlxDType, MlxTensorEntry};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;

pub const KSR_REPO: &str = "kandinskylab/Kandinsky-ImageSR-2.0";
pub const KSR_REVISION: &str = "44f95143faaac940723baba66e82ad01e8f0cba7";

/// `model_dim`.
pub const KSR_DIM: usize = 2560;
/// `ff_dim`.
pub const KSR_FF: usize = 10240;
/// `num_visual_blocks`.
pub const KSR_BLOCKS: usize = 50;
/// `sum(axes_dims)`.
pub const KSR_HEAD_DIM: usize = 128;
pub const KSR_HEADS: usize = KSR_DIM / KSR_HEAD_DIM;
/// `axes_dims`: RoPE lanes for time, height and width.
pub const KSR_AXES: [usize; 3] = [32, 48, 48];
/// `baked_latent_size`: the latent side of every 1024 px tile.
pub const KSR_LATENT: usize = 128;
/// `in_visual_dim` and `out_visual_dim`.
pub const KSR_LATENT_CHANNELS: usize = 16;
/// The spatial `patch_size` (time patch 1).
pub const KSR_PATCH: usize = 2;
pub const KSR_GRID: usize = KSR_LATENT / KSR_PATCH;
pub const KSR_TOKENS: usize = KSR_GRID * KSR_GRID;
pub const KSR_PATCH_VEC: usize = KSR_LATENT_CHANNELS * KSR_PATCH * KSR_PATCH;
/// `time_dim`.
pub const KSR_TIME_DIM: usize = 512;
pub const KSR_STEPS: usize = 26;
/// `nn.LayerNorm` default, no affine.
pub const KSR_LN_EPS: f32 = 1e-5;
/// `nn.RMSNorm(eps=None)` on a `.float()` input: `torch.finfo(float32).eps`.
pub const KSR_RMS_EPS: f32 = f32::EPSILON;
/// `max_period` of `get_freqs`.
pub const KSR_ROPE_THETA: f64 = 10000.0;
/// `tile_size`: the output side of every tile at every scale.
pub const KSR_TILE: usize = 1024;
/// The VAE's `scaling_factor`. The pipeline applies no shift (`_encode`/`_decode`).
pub const KSR_VAE_SCALING: f32 = 0.3611;
/// `baked_timesteps`: the only flow timesteps the bundle can run.
pub const KSR_BAKED_T: [f32; KSR_STEPS] = [
    0.005, 0.01, 0.015, 0.02, 0.025, 0.035, 0.05, 0.07, 0.086, 0.1, 0.118, 0.134, 0.15, 0.17, 0.18, 0.1885,
    0.207, 0.21, 0.2255, 0.244, 0.27, 0.278, 0.3, 0.312, 0.346, 0.38,
];
/// `CREATIVITY_TIMESTEPS` of `pipeline.py`. The x1 row is the recalibrated one the pinned bundle uses:
/// its `one_step_t_by_factor["1"]` is 0.05, not the legacy 0.025 that would select
/// `LEGACY_X1_CREATIVITY_TIMESTEPS` (the list `SOURCE.json` still records as `x1_creativity_timesteps`).
pub const KSR_CREATIVITY: [(KsrScale, [f32; 9]); 3] = [
    (KsrScale::X1, [0.005, 0.015, 0.025, 0.035, 0.05, 0.07, 0.086, 0.10, 0.118]),
    (KsrScale::X2, [0.07, 0.086, 0.118, 0.134, 0.15, 0.18, 0.21, 0.27, 0.30]),
    (KsrScale::X4, [0.17, 0.1885, 0.207, 0.2255, 0.244, 0.278, 0.312, 0.346, 0.38]),
];
/// Level 4: `one_step_t_by_factor` 0.05 / 0.15 / 0.244.
pub const KSR_DEFAULT_CREATIVITY: u32 = 4;

const _: () = assert!(KSR_AXES[0] + KSR_AXES[1] + KSR_AXES[2] == KSR_HEAD_DIM);
const _: () = assert!(KSR_HEADS * KSR_HEAD_DIM == KSR_DIM);
const _: () = assert!(KSR_LATENT * 8 == KSR_TILE);

/// The transformer's sizes: [`KsrConfig::REAL`] is the bundle's; [`KsrConfig::SMALL`] the synthetic CI
/// model. Heads are always [`KSR_HEAD_DIM`] wide (RoPE keeps its 16/24/24 pairs) and every model has
/// [`KSR_STEPS`] baked rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KsrConfig {
    pub dim: usize,
    pub ff: usize,
    pub blocks: usize,
    /// Tokens per side; the latent side is `2 * grid`.
    pub grid: usize,
    pub time_dim: usize,
}

impl KsrConfig {
    pub const REAL: Self = Self { dim: KSR_DIM, ff: KSR_FF, blocks: KSR_BLOCKS, grid: KSR_GRID, time_dim: KSR_TIME_DIM };
    /// Plan 7.1: dim 256 as 2 heads of 128, ff 512, 2 blocks, a 4x4 token grid.
    pub const SMALL: Self = Self { dim: 256, ff: 512, blocks: 2, grid: 4, time_dim: 32 };

    pub fn heads(&self) -> usize {
        self.dim / KSR_HEAD_DIM
    }

    pub fn tokens(&self) -> usize {
        self.grid * self.grid
    }

    /// Values of one planar latent tile, `[16][2*grid][2*grid]`.
    pub fn latent_len(&self) -> usize {
        let side = self.grid * KSR_PATCH;
        KSR_LATENT_CHANNELS * side * side
    }

    fn check(&self) -> Result<()> {
        if self.dim == 0 || self.dim % KSR_HEAD_DIM != 0 || self.ff == 0 || self.blocks == 0 || self.grid == 0
            || self.time_dim == 0
        {
            return Err(DiffusionError::model(format!("kandinsky sr config {self:?} is not a model shape")));
        }
        Ok(())
    }
}

/// The upscale factor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KsrScale {
    X1 = 1,
    X2 = 2,
    X4 = 4,
}

impl KsrScale {
    pub fn from_factor(factor: u32) -> Result<Self> {
        match factor {
            1 => Ok(Self::X1),
            2 => Ok(Self::X2),
            4 => Ok(Self::X4),
            other => Err(DiffusionError::workflow(format!(
                "kandinsky sr upscales by 1, 2 or 4, got {other}"
            ))),
        }
    }

    pub fn factor(self) -> usize {
        self as usize
    }

    /// The LQ crop side that becomes one 1024 px tile.
    pub fn lq_tile(self) -> usize {
        KSR_TILE / self.factor()
    }

    /// `int(lq_tile * (1 - overlap))` with the bundle's overlap 0.25.
    pub fn stride(self) -> usize {
        self.lq_tile() * 3 / 4
    }
}

/// An index into [`KSR_BAKED_T`]; it cannot hold an unbaked timestep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KsrTimestep(u8);

impl KsrTimestep {
    /// The calibrated preset `level` (0..=8) of `scale`.
    pub fn from_creativity(scale: KsrScale, level: u32) -> Result<Self> {
        let Some((_, presets)) = KSR_CREATIVITY.iter().find(|(preset_scale, _)| *preset_scale == scale) else {
            return Err(DiffusionError::model(format!("kandinsky sr has no presets for {scale:?}")));
        };
        let Some(&t) = usize::try_from(level).ok().and_then(|level| presets.get(level)) else {
            return Err(DiffusionError::workflow(format!(
                "kandinsky sr creativity must be an integer from 0 to 8, got {level}"
            )));
        };
        Self::from_baked(t)
    }

    /// The baked timestep within 1e-6 of `t` (`_timestep_indices`); any other `t` is refused.
    pub fn from_baked(t: f32) -> Result<Self> {
        let mut best = (0, f32::INFINITY);
        for (index, &baked) in KSR_BAKED_T.iter().enumerate() {
            let distance = (t - baked).abs();
            if distance < best.1 {
                best = (index, distance);
            }
        }
        if best.1 > 1e-6 {
            return Err(DiffusionError::workflow(format!(
                "kandinsky sr timestep {t} is not baked into this model; available values: {KSR_BAKED_T:?}"
            )));
        }
        Ok(Self(best.0 as u8))
    }

    pub fn index(self) -> usize {
        self.0 as usize
    }

    pub fn t(self) -> f32 {
        KSR_BAKED_T[self.index()]
    }
}

/// Input pixels: RGB8 or RGBA8, row-major.
#[derive(Clone, Copy, Debug)]
pub struct KsrImage<'a> {
    pub pixels: &'a [u8],
    pub width: usize,
    pub height: usize,
    pub channels: usize,
}

impl<'a> KsrImage<'a> {
    pub fn new(pixels: &'a [u8], width: usize, height: usize, channels: usize) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(DiffusionError::workflow("kandinsky sr input image is empty"));
        }
        if channels != 3 && channels != 4 {
            return Err(DiffusionError::workflow(format!(
                "kandinsky sr input must be RGB8 or RGBA8, got {channels} channels"
            )));
        }
        let expected = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(channels))
            .ok_or_else(|| DiffusionError::workflow("kandinsky sr input size overflows"))?;
        if pixels.len() != expected {
            return Err(DiffusionError::workflow(format!(
                "kandinsky sr input {width}x{height}x{channels} needs {expected} bytes, got {}",
                pixels.len()
            )));
        }
        Ok(Self { pixels, width, height, channels })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KsrOutputSize {
    pub width: usize,
    pub height: usize,
}

/// Receives finished output rows, top to bottom, RGB8, `width*3` bytes each.
pub trait KsrRowSink {
    fn rows(&mut self, first_row: usize, rgb8: &[u8]) -> Result<()>;
}

pub type KsrCancel<'a> = &'a dyn Fn() -> bool;

/// One tensor of the transformer file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KsrTensorSpec {
    pub dtype: MlxDType,
    pub shape: Vec<u64>,
}

/// Every tensor of the baked transformer file (`transformer/safetensors-header.json` at
/// [`KSR_REVISION`] for [`KsrConfig::REAL`]): 14 per block and 7 more, 707 in all. The file holds no
/// text, time or cross-attention modules; their zero-text outputs are the baked tables.
pub fn ksr_transformer_contract(cfg: &KsrConfig) -> BTreeMap<String, KsrTensorSpec> {
    fn put(contract: &mut BTreeMap<String, KsrTensorSpec>, name: String, dtype: MlxDType, shape: &[usize]) {
        let shape = shape.iter().map(|&extent| extent as u64).collect();
        contract.insert(name, KsrTensorSpec { dtype, shape });
    }
    use MlxDType::{BF16, F32};
    let (dim, ff) = (cfg.dim, cfg.ff);
    let mut contract = BTreeMap::new();
    let c = &mut contract;
    put(c, "visual_embeddings.in_layer.weight".into(), BF16, &[dim, KSR_PATCH_VEC]);
    put(c, "visual_embeddings.in_layer.bias".into(), BF16, &[dim]);
    for block in 0..cfg.blocks {
        let prefix = format!("visual_transformer_blocks.{block}");
        put(c, format!("{prefix}.visual_modulation_table"), BF16, &[KSR_STEPS, 6 * dim]);
        for projection in ["to_query", "to_key", "to_value", "out_layer"] {
            put(c, format!("{prefix}.self_attention.{projection}.weight"), BF16, &[dim, dim]);
            put(c, format!("{prefix}.self_attention.{projection}.bias"), BF16, &[dim]);
        }
        for norm in ["query_norm", "key_norm"] {
            put(c, format!("{prefix}.self_attention.{norm}.weight"), BF16, &[KSR_HEAD_DIM]);
        }
        put(c, format!("{prefix}.xattn_bias_table"), F32, &[KSR_STEPS, dim]);
        put(c, format!("{prefix}.feed_forward.in_layer.weight"), BF16, &[ff, dim]);
        put(c, format!("{prefix}.feed_forward.out_layer.weight"), BF16, &[dim, ff]);
    }
    put(c, "time_embed_table".into(), F32, &[KSR_STEPS, cfg.time_dim]);
    put(c, "out_layer.modulation.out_layer.weight".into(), F32, &[2 * dim, cfg.time_dim]);
    put(c, "out_layer.modulation.out_layer.bias".into(), F32, &[2 * dim]);
    put(c, "out_layer.out_layer.weight".into(), BF16, &[KSR_PATCH_VEC, dim]);
    put(c, "out_layer.out_layer.bias".into(), BF16, &[KSR_PATCH_VEC]);
    contract
}

/// Fails closed unless `tensors` holds exactly [`ksr_transformer_contract`]'s tensors for `cfg` with
/// their dtypes and shapes; the error names the offending tensor.
pub fn validate_ksr_transformer_header(tensors: &HashMap<String, MlxTensorEntry>, cfg: &KsrConfig) -> Result<()> {
    cfg.check()?;
    let contract = ksr_transformer_contract(cfg);
    for (name, spec) in &contract {
        let Some(entry) = tensors.get(name) else {
            return Err(DiffusionError::model(format!(
                "kandinsky sr transformer is missing tensor '{name}'"
            )));
        };
        if entry.dtype != spec.dtype || entry.shape != spec.shape {
            return Err(DiffusionError::model(format!(
                "kandinsky sr transformer tensor '{name}' is {:?} {:?}, expected {:?} {:?}",
                entry.dtype, entry.shape, spec.dtype, spec.shape
            )));
        }
    }
    let mut extra: Vec<&String> = tensors.keys().filter(|name| !contract.contains_key(*name)).collect();
    extra.sort();
    if let Some(name) = extra.first() {
        return Err(DiffusionError::model(format!(
            "kandinsky sr transformer has unexpected tensor '{name}' ({} not in the model)",
            extra.len()
        )));
    }
    Ok(())
}

/// `pad_to_min_tile`: the image read as if replicate-padded on the right and bottom to at least `lq`
/// per side (`F.pad(mode="replicate")`); a side already `>= lq` is unchanged. Nothing is copied.
#[derive(Clone, Copy, Debug)]
pub struct KsrPadded<'a> {
    image: KsrImage<'a>,
    pub width: usize,
    pub height: usize,
}

pub fn pad_to_min_tile(image: KsrImage<'_>, lq: usize) -> KsrPadded<'_> {
    KsrPadded { image, width: image.width.max(lq), height: image.height.max(lq) }
}

impl KsrPadded<'_> {
    /// The `lq x lq` crop at (`left`, `top`) as planar RGB `[3][lq][lq]`, `u8 / 255`; alpha is not read.
    pub fn crop(&self, left: usize, top: usize, lq: usize) -> Result<Vec<f32>> {
        if left + lq > self.width || top + lq > self.height {
            return Err(DiffusionError::workflow(format!(
                "kandinsky sr crop {lq}x{lq} at ({left}, {top}) leaves the padded {}x{} image",
                self.width, self.height
            )));
        }
        let image = &self.image;
        let plane = lq * lq;
        let mut out = vec![0.0f32; 3 * plane];
        for y in 0..lq {
            let src_y = (top + y).min(image.height - 1);
            for x in 0..lq {
                let src_x = (left + x).min(image.width - 1);
                let pixel = (src_y * image.width + src_x) * image.channels;
                for c in 0..3 {
                    out[c * plane + y * lq + x] = image.pixels[pixel + c] as f32 / 255.0;
                }
            }
        }
        Ok(out)
    }
}

/// `tile_positions`: `[0]` if `len <= tile`, else `0, stride, 2*stride, .. < len - tile`, then
/// `len - tile`.
pub fn tile_positions(len: usize, tile: usize, stride: usize) -> Vec<usize> {
    if len <= tile {
        return vec![0];
    }
    let mut positions: Vec<usize> = (0..len - tile).step_by(stride.max(1)).collect();
    if positions.last().map_or(true, |&last| last + tile < len) {
        positions.push(len - tile);
    }
    positions
}

const KSR_CUBIC_A: f32 = -0.75;

/// The cubic convolution kernel for `|x| <= 1`.
fn cubic_near(x: f32) -> f32 {
    ((KSR_CUBIC_A + 2.0) * x - (KSR_CUBIC_A + 3.0)) * x * x + 1.0
}

/// The cubic convolution kernel for `1 < |x| < 2`.
fn cubic_far(x: f32) -> f32 {
    ((KSR_CUBIC_A * x - 5.0 * KSR_CUBIC_A) * x + 8.0 * KSR_CUBIC_A) * x - 4.0 * KSR_CUBIC_A
}

type CubicTaps = ([usize; 4], [f32; 4]);

/// Per output index: the four source taps, clamped into the input, and their weights.
fn bicubic_tap(in_len: usize, out_len: usize, dst: usize) -> CubicTaps {
    let scale = in_len as f32 / out_len as f32;
    let last = in_len as isize - 1;
    let src = scale * (dst as f32 + 0.5) - 0.5;
    let index = (src.floor() as isize).min(last);
    let t = (src - index as f32).clamp(0.0, 1.0);
    let taps = [0, 1, 2, 3].map(|j| (index - 1 + j).clamp(0, last) as usize);
    let rest = 1.0 - t;
    (taps, [cubic_far(t + 1.0), cubic_near(t), cubic_near(rest), cubic_far(rest + 1.0)])
}

fn bicubic_taps(in_len: usize, out_len: usize) -> Vec<CubicTaps> {
    (0..out_len).map(|dst| bicubic_tap(in_len, out_len, dst)).collect()
}

/// `F.interpolate(mode="bicubic", align_corners=False)`, no antialias, of planar
/// `[channels][in_h][in_w]` to `[channels][out_h][out_w]`: `A = -0.75`, `src = (dst + 0.5) * in/out - 0.5`,
/// taps clamped into the input. Separable, each row's 4-tap sum first, then the 4 rows, as torch's
/// kernel evaluates it.
pub fn ksr_bicubic_resize(
    src: &[f32],
    channels: usize,
    in_w: usize,
    in_h: usize,
    out_w: usize,
    out_h: usize,
) -> Result<Vec<f32>> {
    if in_w == 0 || in_h == 0 || out_w == 0 || out_h == 0 || src.len() != channels * in_w * in_h {
        return Err(DiffusionError::workflow(format!(
            "kandinsky sr bicubic {channels}x{in_h}x{in_w} -> {out_h}x{out_w} does not fit {} values",
            src.len()
        )));
    }
    let taps_x = bicubic_taps(in_w, out_w);
    let taps_y = bicubic_taps(in_h, out_h);
    let mut rows = vec![0.0f32; channels * in_h * out_w];
    for (src_row, row) in src.chunks_exact(in_w).zip(rows.chunks_exact_mut(out_w)) {
        for (out, (taps, weights)) in row.iter_mut().zip(&taps_x) {
            let mut sum = src_row[taps[0]] * weights[0];
            for j in 1..4 {
                sum += src_row[taps[j]] * weights[j];
            }
            *out = sum;
        }
    }
    let mut out = vec![0.0f32; channels * out_h * out_w];
    for (rows, plane) in rows.chunks_exact(in_h * out_w).zip(out.chunks_exact_mut(out_h * out_w)) {
        for (out_row, (taps, weights)) in plane.chunks_exact_mut(out_w).zip(&taps_y) {
            for (x, out) in out_row.iter_mut().enumerate() {
                let mut sum = rows[taps[0] * out_w + x] * weights[0];
                for j in 1..4 {
                    sum += rows[taps[j] * out_w + x] * weights[j];
                }
                *out = sum;
            }
        }
    }
    Ok(out)
}

/// `boundary_aware_window`: a periodic Hann window per axis, `h[i] = 0.5 - 0.5*cos(2*pi*i/tile)`, its
/// first half held at 1 on the image's top (left) edge and its second half on the bottom (right) edge.
/// A tile's weight is `wy[y] * wx[x]`.
#[derive(Clone, Debug)]
pub struct KsrWindow {
    tile: usize,
    wy: Vec<f32>,
    wx: Vec<f32>,
}

impl KsrWindow {
    pub fn new(tile: usize, top: bool, bottom: bool, left: bool, right: bool) -> Self {
        Self { tile, wy: ksr_hann_axis(tile, top, bottom), wx: ksr_hann_axis(tile, left, right) }
    }

    pub fn tile(&self) -> usize {
        self.tile
    }

    pub fn weight(&self, y: usize, x: usize) -> f32 {
        self.wy[y] * self.wx[x]
    }
}

fn ksr_hann_axis(tile: usize, first: bool, last: bool) -> Vec<f32> {
    let half = tile / 2;
    (0..tile)
        .map(|i| {
            if (first && i < half) || (last && i >= half) {
                1.0
            } else {
                let angle = 2.0 * std::f32::consts::PI * i as f32 / tile as f32;
                0.5 - 0.5 * angle.cos()
            }
        })
        .collect()
}

/// R9: `tensor_to_pil`'s `mul(255).clamp(0, 255).to(uint8)`, truncation.
pub fn ksr_quantize(value: f32) -> u8 {
    (value * 255.0).clamp(0.0, 255.0) as u8
}

/// The one flow step: `corrected = lq - t * pred`.
pub fn ksr_flow_step(lq: &[f32], pred: &[f32], t: f32) -> Result<Vec<f32>> {
    if lq.len() != pred.len() {
        return Err(DiffusionError::model(format!(
            "kandinsky sr prediction has {} values for a {}-value latent",
            pred.len(),
            lq.len()
        )));
    }
    Ok(lq.iter().zip(pred).map(|(&lq, &pred)| lq - t * pred).collect())
}

/// The weighted tile blend over only the output rows still open (plan 4.5). Each open row holds
/// `r*w, g*w, b*w, w` per pixel; a row is final once the next tile row starts below it, and is then
/// normalised (`acc / max(w, 1e-6)`), cropped and handed on. Tiles must arrive row-major with
/// ascending tile-row tops, as `pipeline.py` accumulates them; the sums are then bit-equal to its
/// whole-image accumulator while memory stays at about two tile rows of output.
pub struct KsrBandBlend {
    width: usize,
    tile: usize,
    top: usize,
    rows: VecDeque<Vec<f32>>,
    spare: Vec<Vec<f32>>,
}

impl KsrBandBlend {
    /// `width` is the padded output width; `tile` the output tile side.
    pub fn new(width: usize, tile: usize) -> Self {
        Self { width, tile, top: 0, rows: VecDeque::new(), spare: Vec::new() }
    }

    /// Adds one decoded tile, planar RGB `[3][tile][tile]`, at output row `top` and column `left`.
    pub fn add_tile(&mut self, top: usize, left: usize, rgb_chw: &[f32], window: &KsrWindow) -> Result<()> {
        let tile = self.tile;
        if window.tile() != tile || rgb_chw.len() != 3 * tile * tile || left + tile > self.width {
            return Err(DiffusionError::model(format!(
                "kandinsky sr blend: a {}-value tile with a {} px window at column {left} does not fit {} px tiles in a {} px row",
                rgb_chw.len(),
                window.tile(),
                tile,
                self.width
            )));
        }
        if top < self.top {
            return Err(DiffusionError::model(format!(
                "kandinsky sr blend: a tile at row {top} reaches rows finished above {}",
                self.top
            )));
        }
        let end = top + tile - self.top;
        while self.rows.len() < end {
            let row = self.spare.pop().unwrap_or_else(|| vec![0.0; self.width * 4]);
            self.rows.push_back(row);
        }
        let plane = tile * tile;
        for y in 0..tile {
            let row = &mut self.rows[top - self.top + y];
            let wy = window.wy[y];
            for x in 0..tile {
                let w = wy * window.wx[x];
                let at = y * tile + x;
                let pixel = &mut row[(left + x) * 4..(left + x) * 4 + 4];
                pixel[0] += rgb_chw[at] * w;
                pixel[1] += rgb_chw[plane + at] * w;
                pixel[2] += rgb_chw[2 * plane + at] * w;
                pixel[3] += w;
            }
        }
        Ok(())
    }

    /// After a tile row: every row above `next_top` (all rows when `None`) is final. Rows inside the
    /// `crop_w x crop_h` output go to `sink` quantised (R9); rows below it are dropped.
    pub fn finish_above(
        &mut self,
        next_top: Option<usize>,
        crop_w: usize,
        crop_h: usize,
        sink: &mut dyn KsrRowSink,
    ) -> Result<()> {
        let mut rgb8 = vec![0u8; crop_w * 3];
        self.finish_above_with(next_top, crop_w, crop_h, |row, rgb| {
            for (out, &value) in rgb8.iter_mut().zip(rgb) {
                *out = ksr_quantize(value);
            }
            sink.rows(row, &rgb8)
        })
    }

    /// [`Self::finish_above`] handing each final row on as normalised f32 RGB.
    fn finish_above_with(
        &mut self,
        next_top: Option<usize>,
        crop_w: usize,
        crop_h: usize,
        mut emit: impl FnMut(usize, &[f32]) -> Result<()>,
    ) -> Result<()> {
        let open_end = self.top + self.rows.len();
        let end = next_top.unwrap_or(open_end);
        if crop_w > self.width || end < self.top || end > open_end {
            return Err(DiffusionError::model(format!(
                "kandinsky sr blend: cannot finish rows {}..{end} of the open rows {}..{open_end} ({crop_w} of {} px)",
                self.top, self.top, self.width
            )));
        }
        let mut rgb = vec![0.0f32; crop_w * 3];
        while self.top < end {
            let Some(mut row) = self.rows.pop_front() else {
                break;
            };
            if self.top < crop_h {
                for (out, pixel) in rgb.chunks_exact_mut(3).zip(row.chunks_exact(4)) {
                    let weight = pixel[3].max(1e-6);
                    out[0] = pixel[0] / weight;
                    out[1] = pixel[1] / weight;
                    out[2] = pixel[2] / weight;
                }
                emit(self.top, &rgb)?;
            }
            row.fill(0.0);
            self.spare.push(row);
            self.top += 1;
        }
        Ok(())
    }
}

fn check_cancel(cancel: Option<KsrCancel<'_>>) -> Result<()> {
    if cancel.is_some_and(|cancel| cancel()) {
        Err(DiffusionError::Cancelled)
    } else {
        Ok(())
    }
}

/// The transformer and both fixed-size VAE sessions live on the inference worker.
pub struct KandinskySr {
    weights: KsrWeights,
    transformer: KsrTransformer,
    vae: KsrVae,
}

enum KsrVae {
    Compiled {
        weights: LoadedFluxVaeWeights,
        encoder: CompiledFluxVaeEncoder,
        decoder: CompiledFluxVae,
    },
    Planar(PlanarVae),
}

impl Drop for KandinskySr {
    fn drop(&mut self) {
        if let Err(err) = gpu_weight_cache_evict_owner(self.weights.owner()) {
            eprintln!("kandinsky sr weight eviction failed: {err}");
        }
    }
}

impl KandinskySr {
    pub fn prepare_controlled(
        weights: KsrWeights,
        vae_path: &Path,
        cancel: Option<KsrCancel<'_>>,
        mut progress: Option<ProgressHook>,
    ) -> Result<Self> {
        check_cancel(cancel)?;
        if weights.config() != &KsrConfig::REAL {
            return Err(DiffusionError::model("kandinsky sr requires the full ImageSR 2.0 transformer"));
        }
        if !gpu_device_available() {
            return Err(DiffusionError::model("kandinsky sr requires CUDA or Metal"));
        }
        emit_progress(&mut progress, "map weights", 0.0)?;
        check_cancel(cancel)?;
        let transformer = KsrTransformer::prepare(&weights)?;
        emit_progress(&mut progress, "vae", 0.25)?;
        check_cancel(cancel)?;
        let mut vae = LoadedFluxVaeWeights::load_diffusers(vae_path)?;
        emit_progress(&mut progress, "vae", 0.5)?;
        check_cancel(cancel)?;
        let vae = if runtime_available() {
            // The decoder may grow the context by reloading its weights. Build it first,
            // then allocate the encoder's input before its own no-alloc intermediates.
            let runtime = new_runtime()?;
            let shape = FluxLatentShape::from_image_size(KSR_TILE as u32, KSR_TILE as u32)?;
            let decoder = CompiledFluxVae::compile_for_mode(
                FluxVaeExecutionMode::Compiled, Some(runtime.clone()), &mut vae, shape,
            )?;
            emit_progress(&mut progress, "vae", 0.75)?;
            check_cancel(cancel)?;
            vae.ctx.set_no_alloc(false);
            let encoder = CompiledFluxVaeEncoder::compile(runtime, &mut vae, KSR_TILE, KSR_TILE)?;
            KsrVae::Compiled { weights: vae, encoder, decoder }
        } else {
            KsrVae::Planar(PlanarVae::prepare(vae, cancel)?)
        };
        emit_progress(&mut progress, "vae", 1.0)?;
        check_cancel(cancel)?;
        Ok(Self { weights, transformer, vae })
    }

    #[cfg(feature = "validate")]
    pub fn transformer(&self) -> (&KsrTransformer, &KsrWeights) {
        (&self.transformer, &self.weights)
    }

    /// Interleaved RGB8 or RGBA8 in, same channel layout out. Alpha bypasses the
    /// model and is sampled in full-image coordinates as each output row closes.
    pub fn upscale_controlled(
        &self,
        pixels: &[u8],
        width: usize,
        height: usize,
        scale: KsrScale,
        creativity: u32,
        cancel: Option<KsrCancel<'_>>,
        progress: Option<ProgressHook>,
    ) -> Result<Vec<u8>> {
        check_cancel(cancel)?;
        let rgba_len = width.checked_mul(height).and_then(|n| n.checked_mul(4));
        let channels = if rgba_len == Some(pixels.len()) { 4 } else { 3 };
        let image = KsrImage::new(pixels, width, height, channels)?;
        let timestep = KsrTimestep::from_creativity(scale, creativity)?;
        // ksr_predict ends a phase per tile. The keep spans all phases and drops
        // after the step tensors, including on early returns.
        let _keep = gpu_pool_keep();
        let step = ksr_step(&self.transformer, &self.weights, timestep)?;
        let output = upscale_tiles(image, scale, KSR_TILE, cancel, progress, |tile, report| {
            let latent = self.encode(tile, cancel)?;
            gpu_pool_phase_end();
            report("encode", 0.1)?;
            let mut blocks = |stage: &str, f: f64| report(stage, 0.1 + 0.8 * f);
            let pred = ksr_predict(
                &self.transformer, &self.weights, &step, &latent, cancel, &mut Some(&mut blocks),
            )?;
            let corrected = ksr_flow_step(&latent, &pred, step.t())?;
            report("decode", 0.9)?;
            let decoded = self.decode(&corrected, cancel)?;
            gpu_pool_phase_end();
            Ok(decoded)
        });
        drop(step);
        drop(_keep);
        // Metal's keep is a no-op. On CUDA the outer keep already drains on drop.
        if cfg!(target_os = "macos") && matches!(output, Err(DiffusionError::Cancelled)) {
            gpu_pool_clear();
        }
        output
    }

    /// Posterior mean only, scaled without the FLUX pipeline's shift.
    fn encode(&self, pixels: &[f32], cancel: Option<KsrCancel<'_>>) -> Result<Vec<f32>> {
        let mut mean = match &self.vae {
            KsrVae::Compiled { weights, encoder, .. } => encoder.encode_mean(weights, pixels)?,
            KsrVae::Planar(vae) => vae.encode(self.weights.owner(), pixels, KSR_TILE, cancel)?,
        };
        for x in &mut mean {
            *x *= KSR_VAE_SCALING;
        }
        Ok(mean)
    }

    fn decode(&self, latent: &[f32], cancel: Option<KsrCancel<'_>>) -> Result<Vec<f32>> {
        let raw: Vec<_> = latent.iter().map(|x| x / KSR_VAE_SCALING).collect();
        let mut rgb = match &self.vae {
            KsrVae::Compiled { weights, decoder, .. } => decoder.execute(weights, &raw)?.image,
            KsrVae::Planar(vae) => vae.decode(self.weights.owner(), &raw, KSR_LATENT, cancel)?,
        };
        for x in &mut rgb {
            *x = (x.clamp(-1.0, 1.0) + 1.0) * 0.5;
        }
        Ok(rgb)
    }

    #[cfg(feature = "validate")]
    pub fn encode_tile(&self, pixels: &[f32]) -> Result<Vec<f32>> {
        self.encode(pixels, None)
    }

    #[cfg(feature = "validate")]
    pub fn decode_tile(&self, latent: &[f32]) -> Result<Vec<f32>> {
        self.decode(latent, None)
    }
}

/// Only the final bytes are full-frame. Alpha uses the same separable taps
/// as the RGB resize, with a clamped border at the original image bounds.
struct OutputRows<'a> {
    input: KsrImage<'a>,
    size: KsrOutputSize,
    alpha_x: Vec<CubicTaps>,
    pixels: Vec<u8>,
    cancel: Option<KsrCancel<'a>>,
}

impl KsrRowSink for OutputRows<'_> {
    fn rows(&mut self, y: usize, rgb: &[u8]) -> Result<()> {
        check_cancel(self.cancel)?;
        let input = self.input;
        if input.channels == 3 {
            self.pixels.extend_from_slice(rgb);
        } else if input.width == self.size.width {
            for (x, pixel) in rgb.chunks_exact(3).enumerate() {
                self.pixels.extend_from_slice(pixel);
                self.pixels.push(input.pixels[(y * input.width + x) * 4 + 3]);
            }
        } else {
            let (ys, wy) = bicubic_tap(input.height, self.size.height, y);
            for (pixel, (xs, wx)) in rgb.chunks_exact(3).zip(&self.alpha_x) {
                let mut alpha = 0.0;
                for i in 0..4 {
                    let mut row = 0.0;
                    for j in 0..4 {
                        let at = (ys[i] * input.width + xs[j]) * 4 + 3;
                        row += (input.pixels[at] as f32 / 255.0) * wx[j];
                    }
                    alpha += row * wy[i];
                }
                self.pixels.extend_from_slice(pixel);
                self.pixels.push(ksr_quantize(alpha));
            }
        }
        Ok(())
    }
}

fn upscale_tiles(
    input: KsrImage<'_>,
    scale: KsrScale,
    tile: usize,
    cancel: Option<KsrCancel<'_>>,
    mut progress: Option<ProgressHook>,
    mut infer: impl FnMut(&[f32], ProgressHook) -> Result<Vec<f32>>,
) -> Result<Vec<u8>> {
    check_cancel(cancel)?;
    let factor = scale.factor();
    let overflow = || DiffusionError::workflow("kandinsky sr output size overflows");
    let size = KsrOutputSize {
        width: input.width.checked_mul(factor).ok_or_else(overflow)?,
        height: input.height.checked_mul(factor).ok_or_else(overflow)?,
    };
    let len = size.width.checked_mul(size.height)
        .and_then(|n| n.checked_mul(input.channels)).ok_or_else(overflow)?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(len).map_err(|err| {
        DiffusionError::workflow(format!("kandinsky sr cannot reserve {len} output bytes: {err}"))
    })?;
    let alpha_x = if input.channels == 4 && factor > 1 {
        bicubic_taps(input.width, size.width)
    } else {
        Vec::new()
    };
    let mut output = OutputRows { input, size, alpha_x, pixels, cancel };
    let lq = tile / factor;
    let padded = pad_to_min_tile(input, lq);
    let xs = tile_positions(padded.width, lq, lq * 3 / 4);
    let ys = tile_positions(padded.height, lq, lq * 3 / 4);
    let total = xs.len() * ys.len();
    let mut blend = KsrBandBlend::new(padded.width * factor, tile);
    for (r, &top) in ys.iter().enumerate() {
        let next = ys.get(r + 1).map(|y| y * factor);
        for (c, &left) in xs.iter().enumerate() {
            let k = r * xs.len() + c;
            let label = format!("tile {}/{total}", k + 1);
            let mut report = |_: &str, f: f64| {
                emit_progress(&mut progress, &label, (k as f64 + f) / total as f64)?;
                check_cancel(cancel)
            };
            report("crop", 0.0)?;
            let mut rgb = padded.crop(left, top, lq)?;
            if factor > 1 {
                rgb = ksr_bicubic_resize(&rgb, 3, lq, lq, tile, tile)?;
            }
            for x in &mut rgb {
                *x = 2.0 * x.clamp(0.0, 1.0) - 1.0;
            }
            check_cancel(cancel)?;
            let decoded = infer(&rgb, &mut report)?;
            check_cancel(cancel)?;
            let last = c + 1 == xs.len();
            let window = KsrWindow::new(tile, r == 0, next.is_none(), c == 0, last);
            blend.add_tile(top * factor, left * factor, &decoded, &window)?;
            if last {
                blend.finish_above(next, size.width, size.height, &mut output)?;
            }
            report("blend", 1.0)?;
        }
    }
    Ok(output.pixels)
}

// CompiledFluxVaeEncoder runs on the Metal graph runtime. On CUDA, the
// FLUX.1 host encoder would leave the device and the single-image decoder
// clears the pool. Run the same validated BFL layers on the planar GPU ops
// instead, sharing the transformer's cache lifetime across both passes.
struct VaeLayer {
    weight: Vec<f32>,
    bias: Vec<f32>,
    kernel: usize,
}

struct PlanarVae(HashMap<String, VaeLayer>);

impl PlanarVae {
    fn prepare(weights: LoadedFluxVaeWeights, cancel: Option<KsrCancel<'_>>) -> Result<Self> {
        let values = |id| {
            let tensor = weights.ctx.tensor(id).ok_or_else(|| DiffusionError::model("missing VAE tensor"))?;
            weights.ctx.tensor_rows_f32(id, 0..tensor.nrows() as usize).map_err(DiffusionError::model)
        };
        let mut layers = HashMap::new();
        for (name, &id) in &weights.tensor_ids {
            let Some(prefix) = name.strip_suffix(".weight") else { continue };
            check_cancel(cancel)?;
            let layer = VaeLayer {
                weight: values(id)?,
                bias: values(weights.tensor_id(&format!("{prefix}.bias"))?)?,
                kernel: weights.ctx.tensor(id).unwrap().ne[0] as usize,
            };
            layers.insert(prefix.to_owned(), layer);
        }
        Ok(Self(layers))
    }

    fn encode(&self, owner: &WeightOwner, rgb: &[f32], side: usize, cancel: Option<KsrCancel<'_>>) -> Result<Vec<f32>> {
        let mut pass = VaePass { layers: &self.0, owner, side, cancel };
        let mut x = gpu_upload(rgb, 3, side * side).map_err(DiffusionError::model)?;
        x = pass.conv(&x, "encoder.conv_in")?;
        for stage in 0..4 {
            let prefix = format!("encoder.down.{stage}");
            for block in 0..2 {
                x = pass.residual(x, &format!("{prefix}.block.{block}"))?;
            }
            if stage < 3 {
                // Stride two, origin zero. The last tap reads zero beyond the right/bottom edge.
                let key = format!("{prefix}.downsample.conv");
                let layer = &self.0[&key];
                let side = pass.side;
                pass.side /= 2;
                x = gpu_conv2d_planar_strided(
                    &x, side, side, pass.side, pass.side, owner, &key, &layer.weight, &layer.bias,
                    layer.bias.len(), 3, 3, 0, 0, 2, 2,
                ).map_err(DiffusionError::model)?;
            }
        }
        x = pass.middle(x, "encoder.mid")?;
        let mut moments = pass.output(x, "encoder")?;
        let len = KSR_LATENT_CHANNELS * pass.side * pass.side;
        if moments.len() != 2 * len {
            return Err(DiffusionError::model("unexpected kandinsky sr VAE moments shape"));
        }
        moments.truncate(len);
        Ok(moments)
    }

    fn decode(&self, owner: &WeightOwner, latent: &[f32], side: usize, cancel: Option<KsrCancel<'_>>) -> Result<Vec<f32>> {
        let mut pass = VaePass { layers: &self.0, owner, side, cancel };
        let mut x = gpu_upload(latent, KSR_LATENT_CHANNELS, side * side).map_err(DiffusionError::model)?;
        x = pass.conv(&x, "decoder.conv_in")?;
        x = pass.middle(x, "decoder.mid")?;
        for stage in (0..4).rev() {
            let prefix = format!("decoder.up.{stage}");
            for block in 0..3 {
                x = pass.residual(x, &format!("{prefix}.block.{block}"))?;
            }
            if stage > 0 {
                x = gpu_upsample_nearest2x(&x, pass.side, pass.side).map_err(DiffusionError::model)?;
                pass.side *= 2;
                x = pass.conv(&x, &format!("{prefix}.upsample.conv"))?;
            }
        }
        pass.output(x, "decoder")
    }
}

struct VaePass<'a> {
    layers: &'a HashMap<String, VaeLayer>,
    owner: &'a WeightOwner,
    side: usize,
    cancel: Option<KsrCancel<'a>>,
}

impl VaePass<'_> {
    fn conv(&self, x: &GpuTensor, key: &str) -> Result<GpuTensor> {
        let layer = &self.layers[key];
        let k = layer.kernel;
        gpu_conv2d_planar_cached(
            x, self.side, self.side, self.owner, key, &layer.weight, &layer.bias,
            layer.bias.len(), k, k, k / 2, k / 2,
        ).map_err(DiffusionError::model)
    }

    fn norm(&self, x: &GpuTensor, key: &str) -> Result<GpuTensor> {
        let layer = &self.layers[key];
        gpu_group_norm_planar(
            x, self.side, self.side, 32, self.owner, key, &layer.weight, &layer.bias, 1e-6,
        ).map_err(DiffusionError::model)
    }

    fn residual(&self, input: GpuTensor, key: &str) -> Result<GpuTensor> {
        check_cancel(self.cancel)?;
        let mut h = self.norm(&input, &format!("{key}.norm1"))?;
        h = gpu_silu(&h).map_err(DiffusionError::model)?;
        h = self.conv(&h, &format!("{key}.conv1"))?;
        h = self.norm(&h, &format!("{key}.norm2"))?;
        h = gpu_silu(&h).map_err(DiffusionError::model)?;
        h = self.conv(&h, &format!("{key}.conv2"))?;
        let shortcut = format!("{key}.nin_shortcut");
        let skip = if self.layers.contains_key(&shortcut) { self.conv(&input, &shortcut)? } else { input };
        gpu_add(&skip, &h).map_err(DiffusionError::model)
    }

    fn middle(&self, input: GpuTensor, key: &str) -> Result<GpuTensor> {
        let x = self.residual(input, &format!("{key}.block_1"))?;
        check_cancel(self.cancel)?;
        let attn = format!("{key}.attn_1");
        let h = self.norm(&x, &format!("{attn}.norm"))?;
        let q = self.conv(&h, &format!("{attn}.q"))?;
        let k = self.conv(&h, &format!("{attn}.k"))?;
        let v = self.conv(&h, &format!("{attn}.v"))?;
        drop(h);
        let scale = 1.0 / (q.rows() as f32).sqrt();
        let mut h = gpu_attention_planar_single(&q, &k, &v, scale).map_err(DiffusionError::model)?;
        drop((q, k, v));
        h = self.conv(&h, &format!("{attn}.proj_out"))?;
        let out = gpu_add(&x, &h).map_err(DiffusionError::model)?;
        drop((x, h));
        self.residual(out, &format!("{key}.block_2"))
    }

    fn output(&self, mut x: GpuTensor, key: &str) -> Result<Vec<f32>> {
        check_cancel(self.cancel)?;
        x = self.norm(&x, &format!("{key}.norm_out"))?;
        x = gpu_silu(&x).map_err(DiffusionError::model)?;
        x = self.conv(&x, &format!("{key}.conv_out"))?;
        gpu_download(&x).map_err(DiffusionError::model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ksr_tiled_rgb_and_alpha() {
        let (w, h) = (19, 3);
        let mut pixels = Vec::new();
        let mut alpha = Vec::new();
        for i in 0..w * h {
            let a = if i % 7 < 3 { 255 } else { 0 };
            pixels.extend_from_slice(&[0, 128, 255, a]);
            alpha.push(a as f32 / 255.0);
        }
        let image = KsrImage::new(&pixels, w, h, 4).unwrap();
        for scale in [KsrScale::X1, KsrScale::X2, KsrScale::X4] {
            let s = scale.factor();
            let mut reports = Vec::new();
            let mut progress = |label: &str, f| {
                reports.push((label.to_owned(), f));
                Ok(())
            };
            let output = upscale_tiles(image, scale, 16, None, Some(&mut progress), |tile, report| {
                let mut out = Vec::new();
                for (plane, level) in tile.chunks_exact(16 * 16).zip([0.0, 128.0 / 255.0, 1.0]) {
                    assert!(plane.iter().all(|x| (x - (2.0 * level - 1.0)).abs() < 1e-5));
                    out.extend([level; 16 * 16]);
                }
                report("transformer", 0.5)?;
                Ok(out)
            }).unwrap();
            let resized = ksr_bicubic_resize(&alpha, 1, w, h, w * s, h * s).unwrap();
            assert_eq!(output.len(), w * h * s * s * 4);
            for (rgba, a) in output.chunks_exact(4).zip(resized) {
                assert_eq!(rgba[0], 0);
                assert!(rgba[1].abs_diff(128) <= 1);
                assert_eq!(rgba[2], 255);
                assert_eq!(rgba[3], ksr_quantize(a));
            }
            let count = tile_positions(w, 16 / s, 12 / s).len();
            assert_eq!(reports.first().unwrap(), &(format!("tile 1/{count}"), 0.0));
            assert_eq!(reports.last().unwrap(), &(format!("tile {count}/{count}"), 1.0));
            assert!(reports.windows(2).all(|pair| pair[0].1 <= pair[1].1));
        }
    }

    #[test]
    fn ksr_tiled_crop_and_cancel() {
        let (w, h) = (19, 20);
        let rgb: Vec<u8> = (0..3 * w * h).map(|i| (i * 17) as u8).collect();
        let image = KsrImage::new(&rgb, w, h, 3).unwrap();
        let mut calls = 0;
        let result = upscale_tiles(image, KsrScale::X1, 8, None, None, |tile, _| {
            calls += 1;
            Ok(tile.iter().map(|x| (x + 1.0) * 0.5).collect())
        }).unwrap();
        assert_eq!(calls, 9);
        assert_eq!(result.len(), rgb.len());
        assert!(rgb.iter().zip(result).all(|(&x, y)| x.abs_diff(y) <= 1));

        let cancelled = std::cell::Cell::new(false);
        let mut progress = |label: &str, _: f64| {
            if label == "tile 2/9" {
                cancelled.set(true);
            }
            Ok(())
        };
        let err = upscale_tiles(image, KsrScale::X1, 8, Some(&|| cancelled.get()), Some(&mut progress),
            |tile, _| { calls += 1; Ok(tile.to_vec()) }).unwrap_err();
        assert!(matches!(err, DiffusionError::Cancelled));
        assert_eq!(calls, 10);
    }

    // A small synthetic FLUX topology. Identity skips and a top-left stride tap
    // carry two constant halves through the pyramid. Only the two output heads
    // apply GroupNorm and SiLU to that signal.
    #[cfg(all(target_os = "linux", feature = "cuda", feature = "validate"))]
    #[test]
    fn ksr_planar_vae() {
        assert!(gpu_device_available());
        let _keep = gpu_pool_keep();
        let owner = WeightOwner::new("ksr-test-vae");
        let mut layers = HashMap::new();
        let mut layer = |key: &str, input: usize, output: usize, kernel: usize, tap: Option<usize>| {
            let mut weight = vec![0.0; output * input * kernel * kernel];
            if let Some(tap) = tap {
                for c in 0..output {
                    weight[(c * input + c % input) * kernel * kernel + tap] = 1.0;
                }
            }
            layers.insert(key.to_owned(), VaeLayer { weight, bias: vec![0.0; output], kernel });
        };
        for (prefix, channels, outputs) in [("encoder", 3, 32), ("decoder", 16, 3)] {
            layer(&format!("{prefix}.conv_in"), channels, 32, 3, Some(4));
            layer(&format!("{prefix}.norm_out"), 1, 32, 1, Some(0));
            layer(&format!("{prefix}.conv_out"), 32, outputs, 3, Some(4));
            layer(&format!("{prefix}.mid.attn_1.norm"), 1, 32, 1, Some(0));
            for name in ["q", "k", "v", "proj_out"] {
                layer(&format!("{prefix}.mid.attn_1.{name}"), 32, 32, 1, None);
            }
            let mut blocks = vec![format!("{prefix}.mid.block_1"), format!("{prefix}.mid.block_2")];
            for stage in 0..4 {
                if prefix == "encoder" {
                    for i in 0..2 {
                        blocks.push(format!("encoder.down.{stage}.block.{i}"));
                    }
                    if stage < 3 {
                        layer(&format!("encoder.down.{stage}.downsample.conv"), 32, 32, 3, Some(0));
                    }
                } else {
                    for i in 0..3 {
                        blocks.push(format!("decoder.up.{stage}.block.{i}"));
                    }
                    if stage > 0 {
                        layer(&format!("decoder.up.{stage}.upsample.conv"), 32, 32, 3, Some(4));
                    }
                }
            }
            for block in blocks {
                for i in 1..=2 {
                    layer(&format!("{block}.norm{i}"), 1, 32, 1, Some(0));
                    layer(&format!("{block}.conv{i}"), 32, 32, 3, None);
                }
            }
        }
        layer("encoder.down.1.block.0.nin_shortcut", 32, 32, 1, Some(0));
        let vae = PlanarVae(layers);
        let sign = |i: usize, side: usize| if i % side < side / 2 { -1.0f32 } else { 1.0 };
        let rgb: Vec<_> = (0..3 * 32 * 32).map(|i| sign(i, 32)).collect();
        let mean = vae.encode(&owner, &rgb, 32, None).unwrap();
        let out = vae.decode(&owner, &mean, 4, None).unwrap();
        for (values, side, channels) in [(&mean, 4, 16), (&out, 32, 3)] {
            assert_eq!(values.len(), channels * side * side);
            for (i, &got) in values.iter().enumerate() {
                let x = sign(i, side);
                assert!((got - x / (1.0 + (-x).exp())).abs() < 0.001, "side {side} index {i}: {got}");
            }
        }
        assert!(gpu_weight_cache_evict_owner(&owner).unwrap() > 0);
    }

    fn xorshift(state: &mut u64) -> f32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 40) as f32 / (1u64 << 24) as f32
    }

    #[test]
    fn ksr_presets_are_baked() {
        assert!(KSR_BAKED_T.windows(2).all(|pair| pair[0] < pair[1]));
        for (scale, presets) in KSR_CREATIVITY {
            for (level, &t) in presets.iter().enumerate() {
                let step = KsrTimestep::from_creativity(scale, level as u32).unwrap();
                let expected = KSR_BAKED_T.iter().position(|&baked| baked == t).unwrap();
                assert_eq!(step.index(), expected, "{scale:?} level {level}");
                assert_eq!(step.t().to_bits(), t.to_bits());
            }
            assert!(KsrTimestep::from_creativity(scale, 9).is_err());
        }
        // `model_index.json` `one_step_t_by_factor`: the defaults are level 4.
        for (scale, default_t) in [(KsrScale::X1, 0.05), (KsrScale::X2, 0.15), (KsrScale::X4, 0.244)] {
            let step = KsrTimestep::from_creativity(scale, KSR_DEFAULT_CREATIVITY).unwrap();
            assert_eq!(step.t(), default_t);
        }
        assert!(KsrTimestep::from_baked(0.2).is_err());
        assert!(KsrTimestep::from_baked(0.0051).is_err());
        assert!(KsrTimestep::from_baked(f32::NAN).is_err());
        assert_eq!(KsrTimestep::from_baked(0.1885 + 5e-7).unwrap().index(), 15);
        assert_eq!(KsrScale::from_factor(4).unwrap().lq_tile(), 256);
        assert_eq!([KsrScale::X1, KsrScale::X2, KsrScale::X4].map(KsrScale::stride), [768, 384, 192]);
        assert!(KsrScale::from_factor(3).is_err());
    }

    #[test]
    fn ksr_tile_positions() {
        let lq = KsrScale::X4.lq_tile();
        let stride = KsrScale::X4.stride();
        assert_eq!(tile_positions(lq, lq, stride), vec![0]);
        assert_eq!(tile_positions(lq - 7, lq, stride), vec![0]);
        assert_eq!(tile_positions(lq + 1, lq, stride), vec![0, 1]);
        assert_eq!(tile_positions(2 * lq, lq, stride), vec![0, 192, 256]);
        let positions = tile_positions(2048, lq, stride);
        assert_eq!(positions.len(), 11);
        assert_eq!(positions.last(), Some(&(2048 - lq)));
        for scale in [KsrScale::X1, KsrScale::X2, KsrScale::X4] {
            let (lq, stride) = (scale.lq_tile(), scale.stride());
            for len in (lq + 1..4 * lq).step_by(37) {
                let positions = tile_positions(len, lq, stride);
                assert_eq!(positions.len(), (len - lq).div_ceil(stride) + 1, "{scale:?} len {len}");
                assert_eq!(positions.last(), Some(&(len - lq)));
            }
        }
        // Plan 4.4's tile counts (square inputs).
        let tiles = |side: usize, scale: KsrScale| tile_positions(side, scale.lq_tile(), scale.stride()).len().pow(2);
        assert_eq!(tiles(1024, KsrScale::X1), 1);
        assert_eq!(tiles(2048, KsrScale::X1), 9);
        assert_eq!(tiles(1024, KsrScale::X4), 25);
        assert_eq!(tiles(2048, KsrScale::X4), 121);
        assert_eq!(tiles(4096, KsrScale::X4), 441);
    }

    #[test]
    fn ksr_pad_to_min_tile() {
        // 3x2 RGB, values encode (x, y, c); padded to 4x4 by repeating the last column and row.
        let pixels: Vec<u8> = (0..2).flat_map(|y| (0..3).flat_map(move |x| (0..3).map(move |c| (y * 30 + x * 10 + c) as u8))).collect();
        let image = KsrImage::new(&pixels, 3, 2, 3).unwrap();
        let padded = pad_to_min_tile(image, 4);
        assert_eq!((padded.width, padded.height), (4, 4));
        let crop = padded.crop(0, 0, 4).unwrap();
        for c in 0..3 {
            for y in 0..4 {
                for x in 0..4 {
                    let expected = (y.min(1) * 30 + x.min(2) * 10 + c) as f32 / 255.0;
                    assert_eq!(crop[c * 16 + y * 4 + x], expected);
                }
            }
        }
        assert!(padded.crop(1, 0, 4).is_err());
        // A side already as long as the tile is not padded.
        let wide = vec![0u8; 5 * 2 * 4];
        let padded = pad_to_min_tile(KsrImage::new(&wide, 5, 2, 4).unwrap(), 4);
        assert_eq!((padded.width, padded.height), (5, 4));
        assert!(KsrImage::new(&wide, 5, 2, 2).is_err());
        assert!(KsrImage::new(&wide, 5, 3, 4).is_err());
    }

    #[test]
    fn ksr_bicubic() {
        let constant = vec![0.3f32; 3 * 4 * 4];
        for out in ksr_bicubic_resize(&constant, 3, 4, 4, 16, 16).unwrap() {
            assert!((out - 0.3).abs() <= 1e-6);
        }
        // A 2x2 impulse doubled: per axis the weight on input 0 is, for outputs 0..4,
        // w0+w1+w2 at t=0.75 (taps clamped), w0+w1 at t=0.25, w0+w1 at t=0.75, w0 at t=0.25.
        let impulse = [1.0, 0.0, 0.0, 0.0];
        let out = ksr_bicubic_resize(&impulse, 1, 2, 2, 4, 4).unwrap();
        let a = [1.10546875f32, 0.7734375, 0.2265625, -0.10546875];
        for y in 0..4 {
            for x in 0..4 {
                assert!((out[y * 4 + x] - a[y] * a[x]).abs() <= 1e-6, "({x}, {y}) = {}", out[y * 4 + x]);
            }
        }
        // A = -0.75 is not the linear-reproducing A = -0.5: a ramp doubled gets the kernel's closed
        // form, `i + 0.296875` at t = 0.25 and `i + 0.703125` at t = 0.75, in the interior.
        let ramp: Vec<f32> = (0..16).map(|x| x as f32).collect();
        let out = ksr_bicubic_resize(&ramp, 1, 16, 1, 32, 1).unwrap();
        for m in 2..14 {
            assert!((out[2 * m] - (m as f32 - 0.296875)).abs() <= 1e-5, "x {}", 2 * m);
            assert!((out[2 * m + 1] - (m as f32 + 0.296875)).abs() <= 1e-5, "x {}", 2 * m + 1);
        }
        // The x4 LQ tile: 256 -> 1024 keeps its size contract.
        assert_eq!(ksr_bicubic_resize(&vec![0.5; 3 * 8 * 8], 3, 8, 8, 32, 32).unwrap().len(), 3 * 32 * 32);
        assert!(ksr_bicubic_resize(&[0.0; 5], 1, 2, 2, 4, 4).is_err());
    }

    /// Per output coordinate, the summed axis weight of every tile along one axis.
    fn axis_cover(len: usize, scale: KsrScale) -> Vec<f32> {
        let positions = tile_positions(len, scale.lq_tile(), scale.stride());
        let mut sum = vec![0.0f32; len.max(scale.lq_tile()) * scale.factor()];
        for (k, &position) in positions.iter().enumerate() {
            let axis = ksr_hann_axis(KSR_TILE, k == 0, k + 1 == positions.len());
            for (i, w) in axis.iter().enumerate() {
                sum[position * scale.factor() + i] += w;
            }
        }
        sum
    }

    #[test]
    fn ksr_window_cover() {
        let single = KsrWindow::new(KSR_TILE, true, true, true, true);
        assert!((0..KSR_TILE).all(|i| single.weight(i, i) == 1.0 && single.weight(i, KSR_TILE - 1 - i) == 1.0));
        let interior = KsrWindow::new(KSR_TILE, false, false, false, false);
        assert_eq!(interior.weight(0, 512), 0.0);
        assert_eq!(interior.weight(512, 512), 1.0);
        for scale in [KsrScale::X1, KsrScale::X2, KsrScale::X4] {
            let lq = scale.lq_tile();
            let mut lowest = f32::INFINITY;
            for len in (lq..=lq + 2 * scale.stride()).step_by(scale.stride() / 16).chain([lq + 1, 2 * lq]) {
                let tiles = tile_positions(len, lq, scale.stride()).len();
                assert!((1..=3).contains(&tiles), "{scale:?} len {len}: {tiles} tiles");
                let cover = axis_cover(len, scale);
                let min = cover.iter().copied().fold(f32::INFINITY, f32::min);
                if tiles == 1 {
                    assert!(cover.iter().all(|&w| w == 1.0), "{scale:?} len {len}");
                }
                assert!(min > 0.25, "{scale:?} len {len}: axis weight {min}");
                lowest = lowest.min(min);
            }
            // A 256 px overlap of two Hann tails dips to 1 - sqrt(2)/2 at its midpoint; a 2-D cell
            // is the product of its two axes, so its lowest sum is that squared (about 0.086).
            assert!((lowest - (1.0 - std::f32::consts::FRAC_1_SQRT_2)).abs() < 1e-3, "{scale:?}: {lowest}");
            assert!(lowest * lowest > 0.08);
        }
    }

    /// Plan 4.2 summed over a whole image at once, as `pipeline.py` does.
    fn full_blend(tops: &[usize], lefts: &[usize], tile: usize, width: usize, height: usize, tiles: &[Vec<f32>]) -> Vec<f32> {
        let mut acc = vec![0.0f32; width * height * 3];
        let mut weights = vec![0.0f32; width * height];
        let plane = tile * tile;
        for (r, &top) in tops.iter().enumerate() {
            for (c, &left) in lefts.iter().enumerate() {
                let window = KsrWindow::new(tile, r == 0, r + 1 == tops.len(), c == 0, c + 1 == lefts.len());
                let rgb = &tiles[r * lefts.len() + c];
                for y in 0..tile {
                    for x in 0..tile {
                        let w = window.weight(y, x);
                        let at = (top + y) * width + left + x;
                        for ch in 0..3 {
                            acc[at * 3 + ch] += rgb[ch * plane + y * tile + x] * w;
                        }
                        weights[at] += w;
                    }
                }
            }
        }
        acc.chunks_exact(3).zip(&weights).flat_map(|(rgb, &w)| rgb.iter().map(move |v| v / w.max(1e-6))).collect()
    }

    struct Collect {
        width: usize,
        next: usize,
        rgb8: Vec<u8>,
    }

    impl KsrRowSink for Collect {
        fn rows(&mut self, first_row: usize, rgb8: &[u8]) -> Result<()> {
            assert_eq!(first_row, self.next);
            assert_eq!(rgb8.len(), self.width * 3);
            self.next += 1;
            self.rgb8.extend_from_slice(rgb8);
            Ok(())
        }
    }

    /// Blends `tiles` band by band; returns the f32 rows and the quantised rows of the crop.
    fn band_blend(tops: &[usize], lefts: &[usize], tile: usize, width: usize, crop_w: usize, crop_h: usize, tiles: &[Vec<f32>]) -> (Vec<f32>, Vec<u8>) {
        let mut f32_band = KsrBandBlend::new(width, tile);
        let mut u8_band = KsrBandBlend::new(width, tile);
        let mut rows = Vec::new();
        let mut sink = Collect { width: crop_w, next: 0, rgb8: Vec::new() };
        for (r, &top) in tops.iter().enumerate() {
            for (c, &left) in lefts.iter().enumerate() {
                let window = KsrWindow::new(tile, r == 0, r + 1 == tops.len(), c == 0, c + 1 == lefts.len());
                f32_band.add_tile(top, left, &tiles[r * lefts.len() + c], &window).unwrap();
                u8_band.add_tile(top, left, &tiles[r * lefts.len() + c], &window).unwrap();
            }
            let next = tops.get(r + 1).copied();
            f32_band
                .finish_above_with(next, crop_w, crop_h, |row, rgb| {
                    assert_eq!(row * crop_w * 3, rows.len());
                    rows.extend_from_slice(rgb);
                    Ok(())
                })
                .unwrap();
            u8_band.finish_above(next, crop_w, crop_h, &mut sink).unwrap();
        }
        assert_eq!(sink.next, crop_h);
        (rows, sink.rgb8)
    }

    #[test]
    fn ksr_band_blend_matches_full() {
        let tile = 16;
        let stride = tile * 3 / 4;
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        // 3x3 tiles over 34x34, then 1x4 tiles over 46x16; both cropped.
        for (width, height, crop_w, crop_h) in [(34, 34, 31, 32), (46, 16, 45, 13)] {
            let tops = tile_positions(height, tile, stride);
            let lefts = tile_positions(width, tile, stride);
            let tiles: Vec<Vec<f32>> = (0..tops.len() * lefts.len())
                .map(|_| (0..3 * tile * tile).map(|_| xorshift(&mut state)).collect())
                .collect();
            let full = full_blend(&tops, &lefts, tile, width, height, &tiles);
            let (rows, rgb8) = band_blend(&tops, &lefts, tile, width, crop_w, crop_h, &tiles);
            assert_eq!(rows.len(), crop_w * crop_h * 3);
            for y in 0..crop_h {
                for x in 0..crop_w {
                    for c in 0..3 {
                        let expected = full[(y * width + x) * 3 + c];
                        let got = rows[(y * crop_w + x) * 3 + c];
                        assert_eq!(got.to_bits(), expected.to_bits(), "({x}, {y}) channel {c}");
                        assert_eq!(rgb8[(y * crop_w + x) * 3 + c], ksr_quantize(expected));
                    }
                }
            }
        }
        // Tiles never reach back above finished rows.
        let mut band = KsrBandBlend::new(16, 16);
        let window = KsrWindow::new(16, true, false, true, true);
        band.add_tile(0, 0, &vec![0.5; 3 * 256], &window).unwrap();
        band.finish_above(Some(12), 16, 16, &mut Collect { width: 16, next: 0, rgb8: Vec::new() }).unwrap();
        assert!(band.add_tile(8, 0, &vec![0.5; 3 * 256], &window).is_err());
    }

    #[test]
    fn ksr_blend_constant() {
        let tile = 16;
        let tops = tile_positions(34, tile, 12);
        let colour = [0.25f32, 0.5, 0.75];
        let tiles: Vec<Vec<f32>> = (0..tops.len() * tops.len())
            .map(|_| colour.iter().flat_map(|&v| std::iter::repeat(v).take(tile * tile)).collect())
            .collect();
        let (rows, rgb8) = band_blend(&tops, &tops, tile, 34, 34, 34, &tiles);
        for (pixel, bytes) in rows.chunks_exact(3).zip(rgb8.chunks_exact(3)) {
            for c in 0..3 {
                assert!((pixel[c] - colour[c]).abs() <= 1e-6, "{pixel:?}");
            }
            assert_eq!(bytes, [63, 127, 191]);
        }
    }

    fn contract_header() -> HashMap<String, MlxTensorEntry> {
        let mut offset = 0u64;
        ksr_transformer_contract(&KsrConfig::REAL)
            .into_iter()
            .map(|(name, spec)| {
                let bytes = spec.shape.iter().product::<u64>() * spec.dtype.byte_width();
                let entry = MlxTensorEntry { dtype: spec.dtype, shape: spec.shape, data_offsets: [offset, offset + bytes] };
                offset += bytes;
                (name, entry)
            })
            .collect()
    }

    fn refusal(tensors: &HashMap<String, MlxTensorEntry>) -> String {
        format!("{:?}", validate_ksr_transformer_header(tensors, &KsrConfig::REAL).unwrap_err())
    }

    #[test]
    fn ksr_header_contract() {
        let header = contract_header();
        assert_eq!(header.len(), 707);
        let payload: u64 = header.values().map(MlxTensorEntry::expected_len_bytes).sum();
        assert_eq!(payload, 7_929_837_696);
        assert_eq!(header.keys().filter(|name| name.starts_with("visual_transformer_blocks.49.")).count(), 14);
        validate_ksr_transformer_header(&header, &KsrConfig::REAL).unwrap();

        let missing = "visual_transformer_blocks.17.self_attention.key_norm.weight";
        let mut tensors = header.clone();
        tensors.remove(missing);
        assert!(refusal(&tensors).contains(missing));

        let extra = "visual_transformer_blocks.50.xattn_bias_table";
        let mut tensors = header.clone();
        tensors.insert(extra.into(), header["visual_transformer_blocks.0.xattn_bias_table"].clone());
        assert!(refusal(&tensors).contains(extra));

        let reshaped = "visual_transformer_blocks.3.feed_forward.in_layer.weight";
        let mut tensors = header.clone();
        tensors.get_mut(reshaped).unwrap().shape = vec![2560, 10240];
        assert!(refusal(&tensors).contains(reshaped));

        let retyped = "time_embed_table";
        let mut tensors = header.clone();
        tensors.get_mut(retyped).unwrap().dtype = MlxDType::BF16;
        assert!(refusal(&tensors).contains(retyped));

        // The synthetic CI model's contract: 2 blocks of 14 and 7 more, sized by its config.
        let small = ksr_transformer_contract(&KsrConfig::SMALL);
        assert_eq!(small.len(), 2 * 14 + 7);
        assert_eq!(small["visual_transformer_blocks.1.feed_forward.in_layer.weight"].shape, vec![512, 256]);
        assert_eq!(small["out_layer.modulation.out_layer.weight"].shape, vec![512, 32]);
        assert!(validate_ksr_transformer_header(&header, &KsrConfig::SMALL).is_err());
        let odd_heads = KsrConfig { dim: 200, ..KsrConfig::SMALL };
        assert!(validate_ksr_transformer_header(&header, &odd_heads).is_err());
    }

    #[test]
    fn ksr_flow_step_corrects() {
        let lq = [0.5f32, -1.25, 2.0];
        let pred = [1.0f32, 2.0, -4.0];
        let t = KsrTimestep::from_creativity(KsrScale::X4, 4).unwrap().t();
        assert_eq!(ksr_flow_step(&lq, &pred, t).unwrap(), vec![0.5 - t, -1.25 - t * 2.0, 2.0 + t * 4.0]);
        assert!(ksr_flow_step(&lq, &pred[..2], t).is_err());
    }
}
