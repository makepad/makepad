// Ported from Kandinsky ImageSR 2.0, kandinskylab/Kandinsky-ImageSR-2.0-Demo @ f8635f60
// (`baked_transformer.py`, `pipeline.py`, `tiling.py`). MIT License, Copyright (c) 2026 gen-ai-team.

//! The Kandinsky ImageSR 2.0 transformer on the device (plan 2.2): the memory-mapped weights, the
//! per-job step rows, the baked block and the per-tile prediction. One tile per call (R7); weights stay
//! BF16 and go from the mapping straight to the linear's weight cache (R6, 5.2).

use crate::kandinsky_sr::{validate_ksr_transformer_header, KsrCancel, KsrConfig, KsrTimestep, KSR_LN_EPS, KSR_PATCH_VEC};
use crate::kandinsky_sr_modules::{
    ksr_attention, ksr_embed, ksr_feed_forward, ksr_out_layer, ksr_out_modulation_table, ksr_rope_tables,
    ksr_unpatchify, KsrAttention, KsrHeadNorm, KsrLinear, KsrRope,
};
use crate::{emit_progress, DiffusionError, ProgressHook, Result};
use makepad_ai_common::gpu::{
    gpu_add_cols_broadcast, gpu_download, gpu_gated_residual_mod, gpu_layer_norm_mod, gpu_pool_phase_end, gpu_upload,
    GpuTensor,
};
use makepad_ai_loader::{MappedRegion, MlxSafetensorsHeader, WeightOwner};
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

/// The transformer file, memory-mapped, its header checked against
/// [`ksr_transformer_contract`](crate::kandinsky_sr::ksr_transformer_contract) for its [`KsrConfig`].
/// Tensor bytes are read in place; nothing copies the file. Its [`WeightOwner`] names the device copies
/// of its weights.
pub struct KsrWeights {
    config: KsrConfig,
    map: MappedRegion,
    tensors: HashMap<String, Range<usize>>,
    owner: WeightOwner,
}

impl KsrWeights {
    /// The bundle's `transformer/` file ([`KsrConfig::REAL`]).
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_config(path, KsrConfig::REAL)
    }

    /// A transformer file of `config`'s sizes; fails closed on any missing, extra or mis-shaped tensor.
    pub fn load_config(path: impl AsRef<Path>, config: KsrConfig) -> Result<Self> {
        let path = path.as_ref();
        let header = MlxSafetensorsHeader::load(path)?;
        validate_ksr_transformer_header(&header.tensors, &config)?;
        let map = MappedRegion::map(path)
            .map_err(|err| DiffusionError::model(format!("kandinsky sr cannot map {}: {err}", path.display())))?;
        let base = header.payload_base_offset();
        let mut tensors = HashMap::with_capacity(header.tensors.len());
        for (name, entry) in &header.tensors {
            let [start, end] = entry.file_offsets(base);
            let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
                return Err(DiffusionError::model(format!("kandinsky sr tensor '{name}' lies past the address space")));
            };
            if end > map.len() {
                return Err(DiffusionError::model(format!(
                    "kandinsky sr tensor '{name}' ends at byte {end}, past the {}-byte mapping of {}",
                    map.len(),
                    path.display()
                )));
            }
            tensors.insert(name.clone(), start..end);
        }
        Ok(Self { config, map, tensors, owner: WeightOwner::new("kandinsky-sr") })
    }

    pub fn config(&self) -> &KsrConfig {
        &self.config
    }

    pub fn owner(&self) -> &WeightOwner {
        &self.owner
    }

    /// A tensor's bytes in the mapping, as stored (little-endian).
    pub fn bytes(&self, name: &str) -> Result<&[u8]> {
        let Some(range) = self.tensors.get(name) else {
            return Err(DiffusionError::model(format!("kandinsky sr transformer has no tensor '{name}'")));
        };
        Ok(&self.map.as_slice()[range.clone()])
    }

    /// Row `row` of a BF16 tensor `[rows][width]`, widened to f32 (exact).
    fn bf16_row(&self, name: &str, row: usize, width: usize) -> Result<Vec<f32>> {
        let bytes = self.row_bytes(name, row, width * 2)?;
        Ok(bytes.chunks_exact(2).map(|word| f32::from_bits((u16::from_le_bytes([word[0], word[1]]) as u32) << 16)).collect())
    }

    /// Row `row` of an F32 tensor `[rows][width]`.
    fn f32_row(&self, name: &str, row: usize, width: usize) -> Result<Vec<f32>> {
        let bytes = self.row_bytes(name, row, width * 4)?;
        Ok(bytes.chunks_exact(4).map(|word| f32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect())
    }

    fn row_bytes(&self, name: &str, row: usize, row_bytes: usize) -> Result<&[u8]> {
        let bytes = self.bytes(name)?;
        bytes.get(row * row_bytes..(row + 1) * row_bytes).ok_or_else(|| {
            DiffusionError::model(format!("kandinsky sr tensor '{name}' has no row {row} of {row_bytes} bytes"))
        })
    }

    /// A whole BF16 vector (a bias or a norm gain) as f32.
    fn bf16_vector(&self, name: &str) -> Result<Vec<f32>> {
        let len = self.bytes(name)?.len() / 2;
        self.bf16_row(name, 0, len)
    }

    /// A whole F32 tensor.
    fn f32_tensor(&self, name: &str) -> Result<Vec<f32>> {
        let len = self.bytes(name)?.len() / 4;
        self.f32_row(name, 0, len)
    }
}

/// A linear's weight tensor name and its bias, widened to f32 once (empty for none).
struct KsrLinearHost {
    weight: String,
    bias: Vec<f32>,
}

impl KsrLinearHost {
    fn load(w: &KsrWeights, prefix: &str, bias: bool) -> Result<Self> {
        let bias = if bias { w.bf16_vector(&format!("{prefix}.bias"))? } else { Vec::new() };
        Ok(Self { weight: format!("{prefix}.weight"), bias })
    }

    fn linear<'a>(&'a self, w: &'a KsrWeights, out: usize) -> Result<KsrLinear<'a>> {
        Ok(KsrLinear { key: &self.weight, bytes: w.bytes(&self.weight)?, out, bias: &self.bias })
    }
}

struct KsrHeadNormHost {
    weight: String,
    gain: Vec<f32>,
}

impl KsrHeadNormHost {
    fn load(w: &KsrWeights, prefix: &str) -> Result<Self> {
        let weight = format!("{prefix}.weight");
        let gain = w.bf16_vector(&weight)?;
        Ok(Self { weight, gain })
    }

    fn norm(&self) -> KsrHeadNorm<'_> {
        KsrHeadNorm { key: &self.weight, gain: &self.gain }
    }
}

struct KsrBlockHost {
    modulation: String,
    xattn: String,
    to_query: KsrLinearHost,
    to_key: KsrLinearHost,
    to_value: KsrLinearHost,
    query_norm: KsrHeadNormHost,
    key_norm: KsrHeadNormHost,
    out_layer: KsrLinearHost,
    ff_in: KsrLinearHost,
    ff_out: KsrLinearHost,
}

/// What a loaded transformer keeps beside its mapping, for every job: the RoPE tables on the device,
/// the out layer's modulation for all baked steps (`W * silu(time_embed[i]) + b`, host f32,
/// `[26][2*dim]`), and the biases and norm gains as f32.
pub struct KsrTransformer {
    config: KsrConfig,
    /// The [`WeightOwner`] id of the [`KsrWeights`] this was prepared from.
    weights_id: u64,
    rope: KsrRope,
    out_modulation: Vec<f32>,
    embed: KsrLinearHost,
    blocks: Vec<KsrBlockHost>,
    out_layer: KsrLinearHost,
}

impl KsrTransformer {
    pub fn prepare(w: &KsrWeights) -> Result<Self> {
        let config = w.config;
        let out_modulation = ksr_out_modulation_table(
            &w.f32_tensor("time_embed_table")?,
            &w.f32_tensor("out_layer.modulation.out_layer.weight")?,
            &w.f32_tensor("out_layer.modulation.out_layer.bias")?,
        )?;
        let blocks = (0..config.blocks)
            .map(|block| {
                let prefix = format!("visual_transformer_blocks.{block}");
                let attention = format!("{prefix}.self_attention");
                Ok(KsrBlockHost {
                    modulation: format!("{prefix}.visual_modulation_table"),
                    xattn: format!("{prefix}.xattn_bias_table"),
                    to_query: KsrLinearHost::load(w, &format!("{attention}.to_query"), true)?,
                    to_key: KsrLinearHost::load(w, &format!("{attention}.to_key"), true)?,
                    to_value: KsrLinearHost::load(w, &format!("{attention}.to_value"), true)?,
                    query_norm: KsrHeadNormHost::load(w, &format!("{attention}.query_norm"))?,
                    key_norm: KsrHeadNormHost::load(w, &format!("{attention}.key_norm"))?,
                    out_layer: KsrLinearHost::load(w, &format!("{attention}.out_layer"), true)?,
                    ff_in: KsrLinearHost::load(w, &format!("{prefix}.feed_forward.in_layer"), false)?,
                    ff_out: KsrLinearHost::load(w, &format!("{prefix}.feed_forward.out_layer"), false)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            config,
            weights_id: w.owner.id(),
            rope: KsrRope::upload(&ksr_rope_tables(config.grid))?,
            out_modulation,
            embed: KsrLinearHost::load(w, "visual_embeddings.in_layer", true)?,
            blocks,
            out_layer: KsrLinearHost::load(w, "out_layer.out_layer", true)?,
        })
    }

    pub fn config(&self) -> &KsrConfig {
        &self.config
    }

    fn check_weights(&self, w: &KsrWeights) -> Result<()> {
        if w.owner.id() != self.weights_id {
            return Err(DiffusionError::model("kandinsky sr transformer was prepared from other weights"));
        }
        Ok(())
    }
}

/// One timestep's rows, uploaded once per job: per block the modulation row `[1][6*dim]` (attention
/// shift, scale, gate, then feed-forward shift, scale, gate) and the baked zero-text cross-attention
/// bias `[1][dim]`; the out layer's `[1][2*dim]` (shift, scale).
pub struct KsrStep {
    step: KsrTimestep,
    /// The [`WeightOwner`] id of the weights whose rows these are.
    weights_id: u64,
    modulation: Vec<GpuTensor>,
    xattn: Vec<GpuTensor>,
    out_modulation: GpuTensor,
}

impl KsrStep {
    pub fn timestep(&self) -> KsrTimestep {
        self.step
    }

    pub fn t(&self) -> f32 {
        self.step.t()
    }
}

pub fn ksr_step(model: &KsrTransformer, w: &KsrWeights, step: KsrTimestep) -> Result<KsrStep> {
    model.check_weights(w)?;
    let (i, dim) = (step.index(), model.config.dim);
    let upload = |values: &[f32], cols: usize| gpu_upload(values, 1, cols).map_err(DiffusionError::model);
    let mut modulation = Vec::with_capacity(model.blocks.len());
    let mut xattn = Vec::with_capacity(model.blocks.len());
    for block in &model.blocks {
        modulation.push(upload(&w.bf16_row(&block.modulation, i, 6 * dim)?, 6 * dim)?);
        xattn.push(upload(&w.f32_row(&block.xattn, i, dim)?, dim)?);
    }
    let out_modulation = upload(&model.out_modulation[i * 2 * dim..(i + 1) * 2 * dim], 2 * dim)?;
    Ok(KsrStep { step, weights_id: model.weights_id, modulation, xattn, out_modulation })
}

/// `KandinskyImageSRBakedBlock.forward` for block `block` on `x [tokens][dim]`, with `m` the block's
/// modulation row and `xb` its cross-attention bias:
/// `x += gate_a * attention(LN(x) * (1 + scale_a) + shift_a)`, `x += xb`,
/// `x += gate_f * ff(LN(x) * (1 + scale_f) + shift_f)`.
pub fn ksr_block(model: &KsrTransformer, w: &KsrWeights, step: &KsrStep, block: usize, x: &GpuTensor) -> Result<GpuTensor> {
    model.check_weights(w)?;
    if step.weights_id != model.weights_id {
        return Err(DiffusionError::model("kandinsky sr step was made for other weights"));
    }
    let (Some(host), Some(m), Some(xb)) = (model.blocks.get(block), step.modulation.get(block), step.xattn.get(block)) else {
        return Err(DiffusionError::model(format!("kandinsky sr has no block {block}")));
    };
    let (dim, ff) = (model.config.dim, model.config.ff);
    let attention = KsrAttention {
        to_query: host.to_query.linear(w, dim)?,
        to_key: host.to_key.linear(w, dim)?,
        to_value: host.to_value.linear(w, dim)?,
        query_norm: host.query_norm.norm(),
        key_norm: host.key_norm.norm(),
        out_layer: host.out_layer.linear(w, dim)?,
    };
    let h = gpu_layer_norm_mod(x, m, dim, 0, KSR_LN_EPS).map_err(DiffusionError::model)?;
    let a = ksr_attention(&h, &attention, &model.rope, &w.owner)?;
    drop(h);
    let attended = gpu_gated_residual_mod(x, &a, m, 2 * dim).map_err(DiffusionError::model)?;
    drop(a);
    let x = gpu_add_cols_broadcast(&attended, xb).map_err(DiffusionError::model)?;
    drop(attended);
    let h = gpu_layer_norm_mod(&x, m, 4 * dim, 3 * dim, KSR_LN_EPS).map_err(DiffusionError::model)?;
    let f = ksr_feed_forward(&h, &host.ff_in.linear(w, ff)?, &host.ff_out.linear(w, dim)?, &w.owner)?;
    drop(h);
    gpu_gated_residual_mod(&x, &f, m, 5 * dim).map_err(DiffusionError::model)
}

/// Ends the transformer phase of a tile on every exit, after the tile's tensors are gone: the pool
/// frees its idle working memory unless the job holds a `gpu_pool_keep()` for its tiles.
struct KsrPhase;

impl Drop for KsrPhase {
    fn drop(&mut self) {
        gpu_pool_phase_end();
    }
}

/// The transformer on one LQ latent tile `[16][2*grid][2*grid]` (planar, already scaled by the VAE
/// factor): the prediction `pred`, same layout. The caller takes the flow step,
/// `crate::kandinsky_sr::ksr_flow_step`. Cancel is checked before every block and before the out
/// layer; progress reports `transformer` from 0 to 1 by block.
pub fn ksr_predict(
    model: &KsrTransformer,
    w: &KsrWeights,
    step: &KsrStep,
    lq_chw: &[f32],
    cancel: Option<KsrCancel<'_>>,
    progress: &mut Option<ProgressHook>,
) -> Result<Vec<f32>> {
    model.check_weights(w)?;
    let _phase = KsrPhase;
    let cfg = model.config;
    let cancelled = || cancel.is_some_and(|cancel| cancel());
    let mut x = ksr_embed(lq_chw, cfg.grid, &model.embed.linear(w, cfg.dim)?, &w.owner)?;
    for block in 0..cfg.blocks {
        if cancelled() {
            return Err(DiffusionError::Cancelled);
        }
        x = ksr_block(model, w, step, block, &x)?;
        emit_progress(progress, "transformer", (block + 1) as f64 / cfg.blocks as f64)?;
    }
    if cancelled() {
        return Err(DiffusionError::Cancelled);
    }
    let tokens = ksr_out_layer(&x, &step.out_modulation, &model.out_layer.linear(w, KSR_PATCH_VEC)?, &w.owner)?;
    drop(x);
    let tokens = gpu_download(&tokens).map_err(DiffusionError::model)?;
    ksr_unpatchify(&tokens, cfg.grid)
}
