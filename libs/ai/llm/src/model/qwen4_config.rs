use crate::error::{LlamaError, Result};
use crate::gguf::{GgufFile, GgufValue};
use crate::weights::{classify_ple_tensor_placement, is_ple_ngram_table_tensor_name, TensorPlacement};

use super::gguf_meta::{optional_utf8_string, required_f32, required_u32, required_u32_array};

pub const QWEN4_ARCH_ALIASES: &[&str] = &["qwen4", "qwen4exp", "qwen4_moe", "qwen4moe"];

pub const DEFAULT_FULL_ATTENTION_INTERVAL: u32 = 4;
pub const DEFAULT_EXPERT_USED_COUNT: u32 = 8;
pub const DEFAULT_MHC_STREAMS: u32 = 4;
pub const DEFAULT_MHC_SINKHORN_ITERS: u32 = 20;
pub const DEFAULT_QSA_BLOCK_SIZE: u32 = 4;
pub const DEFAULT_QSA_TOP_BLOCKS: u32 = 512;
pub const DEFAULT_QSA_SINK_BLOCKS: u32 = 4;
pub const DEFAULT_QSA_LOCAL_WINDOW: u32 = 512;
pub const DEFAULT_PLE_NGRAM_ORDER: u32 = 4;
pub const DEFAULT_PLE_HASHES_PER_NGRAM: u32 = 4;
pub const DEFAULT_PLE_INJECT_LAYER: u32 = 2;

#[derive(Clone, Debug)]
pub struct Qwen4Config {
    /// Exact GGUF `general.architecture` prefix (`qwen4`, `qwen4exp`, `qwen4_moe`, `qwen4moe`).
    pub arch_prefix: String,
    pub block_count: u32,
    pub context_length: u32,
    pub embedding_length: u32,
    pub attention_head_count: u32,
    pub attention_head_count_kv: u32,
    pub attention_key_length: u32,
    pub attention_value_length: u32,
    pub rope_dimension_count: u32,
    pub rope_dimension_sections: Vec<u32>,
    pub rope_freq_base: f32,
    pub attention_layer_norm_rms_epsilon: f32,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub expert_feed_forward_length: u32,
    pub expert_shared_feed_forward_length: u32,
    pub ssm_conv_kernel: u32,
    pub ssm_state_size: u32,
    pub ssm_group_count: u32,
    pub ssm_time_step_rank: u32,
    pub ssm_inner_size: u32,
    /// Hybrid layout interval: `10 x [3 Gated DeltaNet + 1 QSA]` uses interval 4.
    pub full_attention_interval: u32,
    /// Manifold-Constrained Hyper-Connections (mHC) stream count (default 4; 1 disables mHC).
    pub mhc_streams: u32,
    /// Sinkhorn-Knopp projection iterations for doubly-stochastic `H_res` (default 20).
    pub mhc_sinkhorn_iters: u32,
    /// Qwen Sparse Attention (QSA) compressed KV block size in tokens (default 4).
    pub qsa_block_size: u32,
    /// Number of middle blocks selected by the MQA sparse indexer (default 512).
    pub qsa_top_blocks: u32,
    /// Number of leading attention-sink blocks always retained (default 4).
    pub qsa_sink_blocks: u32,
    /// Trailing local sliding window in tokens always retained (default 512).
    pub qsa_local_window: u32,
    /// MQA sparse indexer key/query dimension (defaults to `attention_key_length`).
    pub qsa_indexer_head_dim: u32,
    /// Sequence length at or below which QSA falls back to exact dense attention with zero overhead.
    pub qsa_dense_threshold: u32,
    /// Per-Layer Embeddings (PLE) vector width (0 when the GGUF has no PLE table).
    pub ple_dim: u32,
    /// PLE n-gram table row count / hash buckets (0 when absent).
    pub ple_ngram_buckets: u32,
    /// Maximum n-gram order hashed per token (default 4 -> 1..=4-grams).
    pub ple_ngram_order: u32,
    /// Independent hashes per n-gram order (default 4 -> 16 rows/token at order 4).
    pub ple_hashes_per_ngram: u32,
    /// Transformer layer index where the PLE n-gram embedding is injected (default 2).
    pub ple_inject_layer: u32,
    /// Default placement policy for the PLE n-gram table (`false` = `HostMmap` zero VRAM upload).
    pub ple_in_vram: bool,
    /// Trailing MoE multi-token-prediction (MTP/draft) layers (`blk.N.nextn.*`).
    pub nextn_predict_layers: u32,
}

impl Qwen4Config {
    /// Main forward-pass blocks (excluding trailing MTP draft layers).
    pub fn main_block_count(&self) -> Result<u32> {
        validate_layer_counts(&self.arch_prefix, self.block_count, self.nextn_predict_layers)
    }

    /// True if `tensor_name` belongs to one of the trailing MTP draft blocks.
    pub fn is_mtp_tensor(&self, tensor_name: &str) -> Result<bool> {
        let main_blocks = self.main_block_count()?;
        if self.nextn_predict_layers == 0 {
            return Ok(false);
        }
        let Some(rest) = tensor_name.strip_prefix("blk.") else {
            return Ok(false);
        };
        let Some((idx_str, _)) = rest.split_once('.') else {
            return Ok(false);
        };
        let Ok(idx) = idx_str.parse::<u32>() else {
            return Ok(false);
        };
        Ok(idx >= main_blocks)
    }

    /// True when `tensor_name` is a Qwen4 PLE n-gram embedding table eligible for `HostMmap`.
    pub fn is_ple_table_tensor(tensor_name: &str) -> bool {
        is_ple_ngram_table_tensor_name(tensor_name)
    }

    /// Resolve load-time placement for a Qwen4 tensor given MTP & `--ple-vram` settings.
    pub fn tensor_placement(
        &self,
        tensor: &crate::gguf::GgufTensorInfo,
        load_mtp: bool,
        ple_in_vram_override: Option<bool>,
    ) -> Result<TensorPlacement> {
        if !load_mtp && self.is_mtp_tensor(&tensor.name)? {
            return Ok(TensorPlacement::Skip);
        }
        let ple_in_vram = ple_in_vram_override.unwrap_or(self.ple_in_vram);
        Ok(classify_ple_tensor_placement(tensor, ple_in_vram))
    }

    /// Effective total hashes gathered per token from the PLE n-gram table.
    pub fn ple_hashes_per_token(&self) -> usize {
        (self.ple_ngram_order as usize).saturating_mul(self.ple_hashes_per_ngram as usize)
    }

    /// Number of local-window blocks corresponding to `qsa_local_window`.
    pub fn qsa_local_blocks(&self) -> u32 {
        let block = self.qsa_block_size.max(1);
        self.qsa_local_window.div_ceil(block)
    }

    /// Maximum selected blocks per query token under QSA (`sink + top + local`).
    pub fn qsa_max_selected_blocks(&self) -> u32 {
        self.qsa_sink_blocks
            .saturating_add(self.qsa_top_blocks)
            .saturating_add(self.qsa_local_blocks())
    }

    /// True when QSA should execute the exact dense path for `seq_len`.
    pub fn qsa_use_dense(&self, seq_len: usize) -> bool {
        seq_len <= self.qsa_dense_threshold as usize
    }

    /// Effective PLE injection layer clamped into `0..main_block_count`.
    pub fn effective_ple_inject_layer(&self) -> Result<u32> {
        let main = self.main_block_count()?;
        Ok(self.ple_inject_layer.min(main.saturating_sub(1)))
    }

    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let arch_prefix = optional_utf8_string(gguf, "general.architecture")?
            .filter(|a| QWEN4_ARCH_ALIASES.contains(&a.as_str()))
            .unwrap_or_else(|| "qwen4".to_owned());

        let block_count = required_arch_u32(gguf, &arch_prefix, "block_count")?;
        let nextn_predict_layers =
            optional_arch_u32(gguf, &arch_prefix, &["nextn_predict_layers"])?.unwrap_or(0);
        let main_blocks = validate_layer_counts(&arch_prefix, block_count, nextn_predict_layers)?;

        let context_length = required_arch_u32(gguf, &arch_prefix, "context_length")?;
        let embedding_length = required_arch_u32(gguf, &arch_prefix, "embedding_length")?;
        let attention_head_count =
            required_arch_u32(gguf, &arch_prefix, "attention.head_count")?;
        let attention_head_count_kv =
            required_arch_u32(gguf, &arch_prefix, "attention.head_count_kv")?;
        let attention_key_length =
            required_arch_u32(gguf, &arch_prefix, "attention.key_length")?;
        let attention_value_length =
            required_arch_u32(gguf, &arch_prefix, "attention.value_length")?;
        let rope_dimension_count =
            required_arch_u32(gguf, &arch_prefix, "rope.dimension_count")?;
        let rope_dimension_sections =
            required_arch_u32_array(gguf, &arch_prefix, "rope.dimension_sections")?;
        let rope_freq_base = required_arch_f32(gguf, &arch_prefix, "rope.freq_base")?;
        let attention_layer_norm_rms_epsilon =
            required_arch_f32(gguf, &arch_prefix, "attention.layer_norm_rms_epsilon")?;

        let expert_count = required_arch_u32(gguf, &arch_prefix, "expert_count")?;
        let expert_used_count = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["expert_used_count", "moe.top_k"],
        )?
        .unwrap_or(DEFAULT_EXPERT_USED_COUNT);
        let expert_feed_forward_length =
            required_arch_u32(gguf, &arch_prefix, "expert_feed_forward_length")?;
        let expert_shared_feed_forward_length = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["expert_shared_feed_forward_length"],
        )?
        .unwrap_or(0);

        let ssm_conv_kernel = required_arch_u32(gguf, &arch_prefix, "ssm.conv_kernel")?;
        let ssm_state_size = required_arch_u32(gguf, &arch_prefix, "ssm.state_size")?;
        let ssm_group_count = required_arch_u32(gguf, &arch_prefix, "ssm.group_count")?;
        let ssm_time_step_rank = required_arch_u32(gguf, &arch_prefix, "ssm.time_step_rank")?;
        let ssm_inner_size = required_arch_u32(gguf, &arch_prefix, "ssm.inner_size")?;

        let full_attention_interval = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["full_attention_interval", "qsa.interval"],
        )?
        .unwrap_or(DEFAULT_FULL_ATTENTION_INTERVAL);

        let mhc_streams = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["mhc.streams", "mhc_streams", "hyper_connection.streams"],
        )?
        .unwrap_or(DEFAULT_MHC_STREAMS);
        let mhc_sinkhorn_iters = optional_arch_u32(
            gguf,
            &arch_prefix,
            &[
                "mhc.sinkhorn_iters",
                "mhc_sinkhorn_iters",
                "hyper_connection.sinkhorn_iters",
            ],
        )?
        .unwrap_or(DEFAULT_MHC_SINKHORN_ITERS);

        let qsa_block_size = optional_arch_u32(
            gguf,
            &arch_prefix,
            &[
                "qsa.block_size",
                "attention.qsa_block_size",
                "sparse_attention.block_size",
            ],
        )?
        .unwrap_or(DEFAULT_QSA_BLOCK_SIZE);
        let qsa_top_blocks = optional_arch_u32(
            gguf,
            &arch_prefix,
            &[
                "qsa.top_blocks",
                "attention.qsa_top_blocks",
                "sparse_attention.top_blocks",
            ],
        )?
        .unwrap_or(DEFAULT_QSA_TOP_BLOCKS);
        let qsa_sink_blocks = optional_arch_u32(
            gguf,
            &arch_prefix,
            &[
                "qsa.sink_blocks",
                "attention.qsa_sink_blocks",
                "sparse_attention.sink_blocks",
            ],
        )?
        .unwrap_or(DEFAULT_QSA_SINK_BLOCKS);
        let qsa_local_window = optional_arch_u32(
            gguf,
            &arch_prefix,
            &[
                "qsa.local_window",
                "attention.qsa_local_window",
                "sparse_attention.local_window",
            ],
        )?
        .unwrap_or(DEFAULT_QSA_LOCAL_WINDOW);
        let qsa_indexer_head_dim = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["qsa.indexer_head_dim", "qsa.key_length"],
        )?
        .unwrap_or(attention_key_length);

        let default_dense_threshold = qsa_sink_blocks
            .saturating_add(qsa_top_blocks)
            .saturating_mul(qsa_block_size)
            .saturating_add(qsa_local_window);
        let qsa_dense_threshold = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["qsa.dense_threshold", "attention.qsa_dense_threshold"],
        )?
        .unwrap_or(default_dense_threshold);

        let inferred_ple = infer_ple_shape(gguf);
        let ple_dim = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["ple.dim", "ple.embedding_length", "per_layer_embedding_length"],
        )?
        .or_else(|| inferred_ple.map(|(dim, _)| dim))
        .unwrap_or(0);
        let ple_ngram_buckets = optional_arch_u32(
            gguf,
            &arch_prefix,
            &[
                "ple.ngram_buckets",
                "ple.vocab_size",
                "ple_ngram_buckets",
            ],
        )?
        .or_else(|| inferred_ple.map(|(_, buckets)| buckets))
        .unwrap_or(0);
        let ple_ngram_order = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["ple.ngram_order", "ple.max_ngram"],
        )?
        .unwrap_or(DEFAULT_PLE_NGRAM_ORDER);
        let ple_hashes_per_ngram = optional_arch_u32(
            gguf,
            &arch_prefix,
            &["ple.hashes_per_ngram", "ple.num_hashes"],
        )?
        .unwrap_or(DEFAULT_PLE_HASHES_PER_NGRAM);
        let ple_inject_layer = optional_arch_u32(gguf, &arch_prefix, &["ple.inject_layer"])?
            .unwrap_or(DEFAULT_PLE_INJECT_LAYER.min(main_blocks.saturating_sub(1)));
        let ple_in_vram = optional_arch_bool(gguf, &arch_prefix, &["ple.in_vram", "ple_in_vram"])?
            .unwrap_or(false);

        let cfg = Self {
            arch_prefix,
            block_count,
            context_length,
            embedding_length,
            attention_head_count,
            attention_head_count_kv,
            attention_key_length,
            attention_value_length,
            rope_dimension_count,
            rope_dimension_sections,
            rope_freq_base,
            attention_layer_norm_rms_epsilon,
            expert_count,
            expert_used_count,
            expert_feed_forward_length,
            expert_shared_feed_forward_length,
            ssm_conv_kernel,
            ssm_state_size,
            ssm_group_count,
            ssm_time_step_rank,
            ssm_inner_size,
            full_attention_interval,
            mhc_streams,
            mhc_sinkhorn_iters,
            qsa_block_size,
            qsa_top_blocks,
            qsa_sink_blocks,
            qsa_local_window,
            qsa_indexer_head_dim,
            qsa_dense_threshold,
            ple_dim,
            ple_ngram_buckets,
            ple_ngram_order,
            ple_hashes_per_ngram,
            ple_inject_layer,
            ple_in_vram,
            nextn_predict_layers,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        let _ = self.main_block_count()?;
        if self.full_attention_interval == 0 {
            return Err(LlamaError::format(format!(
                "{}.full_attention_interval must be greater than zero",
                self.arch_prefix
            )));
        }
        if self.expert_count == 0
            || self.expert_used_count == 0
            || self.expert_used_count > self.expert_count
        {
            return Err(LlamaError::format(format!(
                "{}.expert_used_count {} must be in 1..={}",
                self.arch_prefix, self.expert_used_count, self.expert_count
            )));
        }
        if self.mhc_streams == 0 || self.mhc_streams > 8 {
            return Err(LlamaError::format(format!(
                "{}.mhc.streams {} must be in 1..=8",
                self.arch_prefix, self.mhc_streams
            )));
        }
        if self.mhc_streams > 1 && self.mhc_sinkhorn_iters == 0 {
            return Err(LlamaError::format(format!(
                "{}.mhc.sinkhorn_iters must be greater than zero when mhc.streams > 1",
                self.arch_prefix
            )));
        }
        if self.qsa_block_size == 0 {
            return Err(LlamaError::format(format!(
                "{}.qsa.block_size must be greater than zero",
                self.arch_prefix
            )));
        }
        if self.qsa_indexer_head_dim == 0 {
            return Err(LlamaError::format(format!(
                "{}.qsa.indexer_head_dim must be greater than zero",
                self.arch_prefix
            )));
        }
        if (self.ple_dim > 0) && (self.ple_ngram_order == 0 || self.ple_hashes_per_ngram == 0) {
            return Err(LlamaError::format(format!(
                "{}.ple ngram_order ({}) and hashes_per_ngram ({}) must be non-zero when ple.dim > 0",
                self.arch_prefix, self.ple_ngram_order, self.ple_hashes_per_ngram
            )));
        }
        if self.attention_head_count == 0
            || self.attention_head_count_kv == 0
            || self.attention_head_count % self.attention_head_count_kv != 0
        {
            return Err(LlamaError::format(format!(
                "{}.attention.head_count {} must be a positive multiple of head_count_kv {}",
                self.arch_prefix, self.attention_head_count, self.attention_head_count_kv
            )));
        }
        Ok(())
    }
}

fn infer_ple_shape(gguf: &GgufFile) -> Option<(u32, u32)> {
    for tensor in &gguf.tensors {
        if is_ple_ngram_table_tensor_name(&tensor.name) && tensor.dimensions.len() >= 2 {
            let dim = u32::try_from(tensor.dimensions[0]).ok()?;
            let buckets = u32::try_from(tensor.dimensions[1]).ok()?;
            return Some((dim, buckets));
        }
    }
    None
}

fn find_arch_key(gguf: &GgufFile, primary: &str, suffix: &str) -> Option<String> {
    let primary_key = format!("{primary}.{suffix}");
    if gguf.get_value(&primary_key).is_some() {
        return Some(primary_key);
    }
    for &alias in QWEN4_ARCH_ALIASES {
        if alias == primary {
            continue;
        }
        let candidate = format!("{alias}.{suffix}");
        if gguf.get_value(&candidate).is_some() {
            return Some(candidate);
        }
    }
    None
}

fn required_arch_u32(gguf: &GgufFile, primary: &str, suffix: &str) -> Result<u32> {
    let key = find_arch_key(gguf, primary, suffix)
        .unwrap_or_else(|| format!("{primary}.{suffix}"));
    required_u32(gguf, &key)
}

fn required_arch_f32(gguf: &GgufFile, primary: &str, suffix: &str) -> Result<f32> {
    let key = find_arch_key(gguf, primary, suffix)
        .unwrap_or_else(|| format!("{primary}.{suffix}"));
    required_f32(gguf, &key)
}

fn required_arch_u32_array(gguf: &GgufFile, primary: &str, suffix: &str) -> Result<Vec<u32>> {
    let key = find_arch_key(gguf, primary, suffix)
        .unwrap_or_else(|| format!("{primary}.{suffix}"));
    required_u32_array(gguf, &key)
}

fn optional_arch_u32(gguf: &GgufFile, primary: &str, suffixes: &[&str]) -> Result<Option<u32>> {
    for &suffix in suffixes {
        if let Some(key) = find_arch_key(gguf, primary, suffix) {
            let value = gguf.require_value(&key)?;
            return value_to_u32(&key, value).map(Some);
        }
    }
    Ok(None)
}

fn optional_arch_bool(gguf: &GgufFile, primary: &str, suffixes: &[&str]) -> Result<Option<bool>> {
    for &suffix in suffixes {
        if let Some(key) = find_arch_key(gguf, primary, suffix) {
            let value = gguf.require_value(&key)?;
            return match value {
                GgufValue::Bool(v) => Ok(Some(*v)),
                GgufValue::Uint8(v) => Ok(Some(*v != 0)),
                GgufValue::Uint32(v) => Ok(Some(*v != 0)),
                GgufValue::Int32(v) => Ok(Some(*v != 0)),
                other => Err(LlamaError::format(format!(
                    "gguf key '{}' has type {}, expected bool",
                    key,
                    other.value_type().name()
                ))),
            };
        }
    }
    Ok(None)
}

fn value_to_u32(key: &str, value: &GgufValue) -> Result<u32> {
    match value {
        GgufValue::Uint8(v) => Ok(u32::from(*v)),
        GgufValue::Int8(v) => u32::try_from(*v).map_err(|_| out_of_range(key, value)),
        GgufValue::Uint16(v) => Ok(u32::from(*v)),
        GgufValue::Int16(v) => u32::try_from(*v).map_err(|_| out_of_range(key, value)),
        GgufValue::Uint32(v) => Ok(*v),
        GgufValue::Uint64(v) => u32::try_from(*v).map_err(|_| out_of_range(key, value)),
        GgufValue::Int32(v) => u32::try_from(*v).map_err(|_| out_of_range(key, value)),
        GgufValue::Int64(v) => u32::try_from(*v).map_err(|_| out_of_range(key, value)),
        other => Err(LlamaError::format(format!(
            "gguf key '{}' has type {}, expected integral scalar",
            key,
            other.value_type().name()
        ))),
    }
}

fn out_of_range(key: &str, value: &GgufValue) -> LlamaError {
    LlamaError::format(format!(
        "gguf key '{}' value is outside the u32 range (type {})",
        key,
        value.value_type().name()
    ))
}

fn validate_layer_counts(prefix: &str, block_count: u32, nextn_predict_layers: u32) -> Result<u32> {
    if nextn_predict_layers >= block_count {
        return Err(LlamaError::format(format!(
            "{prefix}.nextn_predict_layers {nextn_predict_layers} must be less than {prefix}.block_count {block_count}"
        )));
    }
    Ok(block_count - nextn_predict_layers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{GgufFile, GgufKeyValue, GgufString, GgufValue};
    use crate::model::LlamaArchitecture;
    use crate::TensorType;
    use makepad_ai_loader::formats::gguf_write::{create, TensorSpec};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempGguf(PathBuf);
    impl Drop for TempGguf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn write_qwen4_meta_gguf(arch: &str, extra: Vec<GgufKeyValue>) -> TempGguf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut kvs = vec![
            GgufKeyValue {
                key: "general.architecture".to_owned(),
                value: GgufValue::String(GgufString::new(arch.as_bytes().to_vec())),
            },
            GgufKeyValue {
                key: format!("{arch}.block_count"),
                value: GgufValue::Uint32(41),
            },
            GgufKeyValue {
                key: format!("{arch}.context_length"),
                value: GgufValue::Uint32(1_048_576),
            },
            GgufKeyValue {
                key: format!("{arch}.embedding_length"),
                value: GgufValue::Uint32(2048),
            },
            GgufKeyValue {
                key: format!("{arch}.attention.head_count"),
                value: GgufValue::Uint32(16),
            },
            GgufKeyValue {
                key: format!("{arch}.attention.head_count_kv"),
                value: GgufValue::Uint32(2),
            },
            GgufKeyValue {
                key: format!("{arch}.attention.key_length"),
                value: GgufValue::Uint32(128),
            },
            GgufKeyValue {
                key: format!("{arch}.attention.value_length"),
                value: GgufValue::Uint32(128),
            },
            GgufKeyValue {
                key: format!("{arch}.rope.dimension_count"),
                value: GgufValue::Uint32(64),
            },
            GgufKeyValue {
                key: format!("{arch}.rope.dimension_sections"),
                value: GgufValue::Array(crate::gguf::GgufArray::Uint32(vec![16, 24, 24, 0])),
            },
            GgufKeyValue {
                key: format!("{arch}.rope.freq_base"),
                value: GgufValue::Float32(10_000_000.0),
            },
            GgufKeyValue {
                key: format!("{arch}.attention.layer_norm_rms_epsilon"),
                value: GgufValue::Float32(1e-6),
            },
            GgufKeyValue {
                key: format!("{arch}.expert_count"),
                value: GgufValue::Uint32(256),
            },
            GgufKeyValue {
                key: format!("{arch}.expert_used_count"),
                value: GgufValue::Uint32(8),
            },
            GgufKeyValue {
                key: format!("{arch}.expert_feed_forward_length"),
                value: GgufValue::Uint32(512),
            },
            GgufKeyValue {
                key: format!("{arch}.expert_shared_feed_forward_length"),
                value: GgufValue::Uint32(512),
            },
            GgufKeyValue {
                key: format!("{arch}.ssm.conv_kernel"),
                value: GgufValue::Uint32(4),
            },
            GgufKeyValue {
                key: format!("{arch}.ssm.state_size"),
                value: GgufValue::Uint32(128),
            },
            GgufKeyValue {
                key: format!("{arch}.ssm.group_count"),
                value: GgufValue::Uint32(16),
            },
            GgufKeyValue {
                key: format!("{arch}.ssm.time_step_rank"),
                value: GgufValue::Uint32(32),
            },
            GgufKeyValue {
                key: format!("{arch}.ssm.inner_size"),
                value: GgufValue::Uint32(4096),
            },
            GgufKeyValue {
                key: format!("{arch}.nextn_predict_layers"),
                value: GgufValue::Uint32(1),
            },
        ];
        kvs.extend(extra);
        let path = std::env::temp_dir().join(format!(
            "makepad-qwen4-cfg-{}-{}.gguf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let specs = vec![TensorSpec {
            name: "per_layer_token_embd.weight".to_owned(),
            dimensions: vec![256, 1024],
            tensor_type: TensorType::Q8_0,
        }];
        create(&path, &kvs, &specs).expect("create qwen4 meta gguf");
        TempGguf(path)
    }

    #[test]
    fn parses_all_qwen4_architecture_aliases_and_defaults() {
        for &arch in QWEN4_ARCH_ALIASES {
            assert_eq!(LlamaArchitecture::from_str(arch), LlamaArchitecture::Qwen4);
            let tmp = write_qwen4_meta_gguf(arch, vec![]);
            let gguf = GgufFile::open(&tmp.0).expect("open qwen4 gguf");
            let cfg = Qwen4Config::from_gguf(&gguf).expect("parse qwen4 config");
            assert_eq!(cfg.arch_prefix, arch);
            assert_eq!(cfg.main_block_count().unwrap(), 40);
            assert_eq!(cfg.context_length, 1_048_576);
            assert_eq!(cfg.full_attention_interval, 4);
            assert_eq!(cfg.expert_count, 256);
            assert_eq!(cfg.expert_used_count, 8);
            assert_eq!(cfg.mhc_streams, 4);
            assert_eq!(cfg.mhc_sinkhorn_iters, 20);
            assert_eq!(cfg.qsa_block_size, 4);
            assert_eq!(cfg.qsa_top_blocks, 512);
            assert_eq!(cfg.qsa_sink_blocks, 4);
            assert_eq!(cfg.qsa_local_window, 512);
            assert_eq!(cfg.qsa_dense_threshold, (4 + 512) * 4 + 512);
            assert_eq!(cfg.ple_dim, 256);
            assert_eq!(cfg.ple_ngram_buckets, 1024);
            assert!(!cfg.ple_in_vram);
            assert_eq!(cfg.nextn_predict_layers, 1);

            let ple = gguf.require_tensor("per_layer_token_embd.weight").unwrap();
            assert_eq!(
                cfg.tensor_placement(ple, false, None).unwrap(),
                TensorPlacement::HostMmap
            );
            assert_eq!(
                cfg.tensor_placement(ple, false, Some(true)).unwrap(),
                TensorPlacement::DeviceResident
            );
        }
    }

    #[test]
    fn parses_explicit_mhc_qsa_ple_overrides() {
        let arch = "qwen4exp";
        let tmp = write_qwen4_meta_gguf(
            arch,
            vec![
                GgufKeyValue {
                    key: format!("{arch}.mhc.streams"),
                    value: GgufValue::Uint32(4),
                },
                GgufKeyValue {
                    key: format!("{arch}.mhc.sinkhorn_iters"),
                    value: GgufValue::Uint32(12),
                },
                GgufKeyValue {
                    key: format!("{arch}.qsa.block_size"),
                    value: GgufValue::Uint32(8),
                },
                GgufKeyValue {
                    key: format!("{arch}.qsa.top_blocks"),
                    value: GgufValue::Uint32(64),
                },
                GgufKeyValue {
                    key: format!("{arch}.qsa.sink_blocks"),
                    value: GgufValue::Uint32(2),
                },
                GgufKeyValue {
                    key: format!("{arch}.qsa.local_window"),
                    value: GgufValue::Uint32(128),
                },
                GgufKeyValue {
                    key: format!("{arch}.ple.dim"),
                    value: GgufValue::Uint32(512),
                },
                GgufKeyValue {
                    key: format!("{arch}.ple.ngram_buckets"),
                    value: GgufValue::Uint32(4096),
                },
                GgufKeyValue {
                    key: format!("{arch}.ple.in_vram"),
                    value: GgufValue::Bool(true),
                },
            ],
        );
        let gguf = GgufFile::open(&tmp.0).unwrap();
        let cfg = Qwen4Config::from_gguf(&gguf).unwrap();
        assert_eq!(cfg.mhc_sinkhorn_iters, 12);
        assert_eq!(cfg.qsa_block_size, 8);
        assert_eq!(cfg.qsa_top_blocks, 64);
        assert_eq!(cfg.qsa_sink_blocks, 2);
        assert_eq!(cfg.qsa_local_window, 128);
        assert_eq!(cfg.qsa_dense_threshold, (2 + 64) * 8 + 128);
        assert_eq!(cfg.ple_dim, 512);
        assert_eq!(cfg.ple_ngram_buckets, 4096);
        assert!(cfg.ple_in_vram);
        assert!(cfg.qsa_use_dense(cfg.qsa_dense_threshold as usize));
        assert!(!cfg.qsa_use_dense(cfg.qsa_dense_threshold as usize + 1));
    }
}
