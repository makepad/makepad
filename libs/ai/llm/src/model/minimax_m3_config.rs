use crate::error::{LlamaError, Result};
use crate::gguf::{GgufFile, GgufValue};

/// RoPE long-context scaling strategy for MiniMax-M3 (up to 1M context).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MiniMaxRopeScaling {
    None,
    Linear,
    Yarn,
    Ntk,
}

impl MiniMaxRopeScaling {
    pub fn from_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "linear" => Self::Linear,
            "yarn" => Self::Yarn,
            "ntk" | "dynamic" | "dynamic_ntk" => Self::Ntk,
            _ => Self::None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Linear => "linear",
            Self::Yarn => "yarn",
            Self::Ntk => "ntk",
        }
    }
}

/// MiniMax Sparse Attention (MSA) block-sparse routing parameters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsaConfig {
    /// Tokens pooled into one KV block descriptor (default: 64).
    pub msa_block_size: u32,
    /// Number of middle blocks selected by top-k descriptor score (default: 64).
    pub msa_top_k_blocks: u32,
    /// Trailing local sliding window in tokens always attended densely (default: 2048).
    pub msa_local_window: u32,
    /// Leading attention-sink blocks always attended densely (default: 4).
    pub msa_sink_blocks: u32,
    /// Context length threshold at or below which MSA falls back to exact dense
    /// causal attention (default: 4096).
    pub msa_dense_threshold: u32,
}

impl Default for MsaConfig {
    fn default() -> Self {
        Self {
            msa_block_size: 64,
            msa_top_k_blocks: 64,
            msa_local_window: 2048,
            msa_sink_blocks: 4,
            msa_dense_threshold: 4096,
        }
    }
}

impl MsaConfig {
    pub fn validate(&self) -> Result<()> {
        if self.msa_block_size == 0 {
            return Err(LlamaError::format("minimax-m3 msa_block_size must be > 0"));
        }
        Ok(())
    }

    /// Maximum number of unique KV blocks selected for a single `(token, kv_head)`.
    pub fn max_selected_blocks(&self) -> usize {
        let block = self.msa_block_size.max(1) as usize;
        let local_blocks = if self.msa_local_window == 0 {
            0
        } else {
            (self.msa_local_window as usize).div_ceil(block) + 1
        };
        let sparse_cap =
            self.msa_sink_blocks as usize + self.msa_top_k_blocks as usize + local_blocks;
        let dense_cap = (self.msa_dense_threshold as usize).div_ceil(block);
        sparse_cap.max(dense_cap).max(1)
    }
}

/// DSpark multi-token-prediction (MTP) speculative draft head configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DsparkMtpConfig {
    /// Number of next-token prediction heads/steps advertised by the model.
    pub nextn_predict_layers: u32,
    /// Number of lightweight DSpark draft decoder layers per draft step.
    pub dspark_draft_layers: u32,
    /// Optional restricted draft vocabulary size (`0` means share full vocab).
    pub dspark_vocab_size: u32,
}

impl Default for DsparkMtpConfig {
    fn default() -> Self {
        Self {
            nextn_predict_layers: 0,
            dspark_draft_layers: 0,
            dspark_vocab_size: 0,
        }
    }
}

/// Optional native vision/video projector metadata carried in MiniMax-M3 GGUF.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MiniMaxVisionMeta {
    pub projector_type: String,
    pub image_size: u32,
    pub patch_size: u32,
    pub temporal_patch_size: u32,
    pub spatial_merge_size: u32,
    pub vision_hidden_size: u32,
}

/// Full hyperparameter configuration for the MiniMax-M3 architecture:
/// 60 layers (3 leading dense FFN layers + 57 MoE layers with 128 routed
/// experts `top_k = 4` + 1 always-active shared expert, sigmoid router with
/// e-score correction bias + renorm), GQA 64Q / 4KV (`head_dim = 128`),
/// partial RoPE 0.5 with 1M context YaRN/NTK scaling, QK-RMSNorm, MiniMax
/// Sparse Attention (MSA), DSpark MTP, and optional native vision/video metadata.
#[derive(Clone, Debug)]
pub struct MiniMaxM3Config {
    pub block_count: u32,
    /// Number of leading dense FFN layers (`0..n_dense_layers`); remaining
    /// main layers (`n_dense_layers..main_block_count`) are MoE layers.
    pub n_dense_layers: u32,
    pub context_length: u32,
    pub embedding_length: u32,
    pub feed_forward_length: u32,
    pub attention_head_count: u32,
    pub attention_head_count_kv: u32,
    pub attention_key_length: u32,
    pub attention_value_length: u32,
    pub attention_layer_norm_rms_epsilon: f32,
    pub use_qk_norm: bool,
    pub rope_dimension_count: u32,
    pub rope_freq_base: f32,
    pub rope_scaling_type: MiniMaxRopeScaling,
    pub rope_orig_context_length: u32,
    pub rope_freq_scale: f32,
    pub rope_ext_factor: f32,
    pub rope_attn_factor: f32,
    pub rope_beta_fast: f32,
    pub rope_beta_slow: f32,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub expert_shared_count: u32,
    pub expert_feed_forward_length: u32,
    pub expert_shared_feed_forward_length: u32,
    pub expert_weights_norm: bool,
    pub expert_weights_scale: f32,
    pub use_router_bias: bool,
    pub msa_block_size: u32,
    pub msa_top_k_blocks: u32,
    pub msa_local_window: u32,
    pub msa_sink_blocks: u32,
    pub msa_dense_threshold: u32,
    pub nextn_predict_layers: u32,
    pub dspark_draft_layers: u32,
    pub dspark_vocab_size: u32,
    /// True when trailing MTP layers are counted inside `block_count` as
    /// `blk.<main..block_count>.nextn.*` (gguf/llama.cpp nextn layout).
    /// False when DSpark draft layers live under `dspark.*` outside `block_count`.
    pub mtp_in_block_count: bool,
    pub vision: Option<MiniMaxVisionMeta>,
}

impl Default for MiniMaxM3Config {
    fn default() -> Self {
        Self::default_m3()
    }
}

impl MiniMaxM3Config {
    /// Canonical MiniMax-M3 flagship hyperparameters (60L = 3 dense + 57 MoE
    /// 128+1 `top_k=4`, `d=6144`, GQA 64Q/4KV `head_dim=128`, partial RoPE 0.5,
    /// 1M YaRN context, QK-Norm, MSA, DSpark MTP).
    pub fn default_m3() -> Self {
        let msa = MsaConfig::default();
        Self {
            block_count: 60,
            n_dense_layers: 3,
            context_length: 1_048_576,
            embedding_length: 6144,
            feed_forward_length: 18_432,
            attention_head_count: 64,
            attention_head_count_kv: 4,
            attention_key_length: 128,
            attention_value_length: 128,
            attention_layer_norm_rms_epsilon: 1.0e-6,
            use_qk_norm: true,
            rope_dimension_count: 64,
            rope_freq_base: 10_000_000.0,
            rope_scaling_type: MiniMaxRopeScaling::Yarn,
            rope_orig_context_length: 32_768,
            rope_freq_scale: 32_768.0 / 1_048_576.0,
            rope_ext_factor: 1.0,
            rope_attn_factor: 1.0,
            rope_beta_fast: 32.0,
            rope_beta_slow: 1.0,
            expert_count: 128,
            expert_used_count: 4,
            expert_shared_count: 1,
            expert_feed_forward_length: 3072,
            expert_shared_feed_forward_length: 3072,
            expert_weights_norm: true,
            expert_weights_scale: 1.0,
            use_router_bias: true,
            msa_block_size: msa.msa_block_size,
            msa_top_k_blocks: msa.msa_top_k_blocks,
            msa_local_window: msa.msa_local_window,
            msa_sink_blocks: msa.msa_sink_blocks,
            msa_dense_threshold: msa.msa_dense_threshold,
            nextn_predict_layers: 1,
            dspark_draft_layers: 1,
            dspark_vocab_size: 0,
            mtp_in_block_count: false,
            vision: None,
        }
    }

    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let defaults = Self::default_m3();
        let arch_prefix = gguf
            .get_value("general.architecture")
            .and_then(|v| match v {
                GgufValue::String(s) => s.try_utf8().ok().map(str::to_owned),
                _ => None,
            })
            .unwrap_or_else(|| "minimax-m3".to_owned());

        let prefixes: Vec<&str> = {
            let mut list = vec![arch_prefix.as_str()];
            for fallback in ["minimax-m3", "minimax_m3", "minimaxm3"] {
                if !list.contains(&fallback) {
                    list.push(fallback);
                }
            }
            list
        };

        let block_count = opt_u32_any(gguf, &prefixes, &["block_count"])?
            .unwrap_or(defaults.block_count);
        let n_dense_layers = opt_u32_any(
            gguf,
            &prefixes,
            &["leading_dense_block_count", "n_dense_layers", "dense_layer_count"],
        )?
        .unwrap_or_else(|| defaults.n_dense_layers.min(block_count));

        let context_length = opt_u32_any(gguf, &prefixes, &["context_length"])?
            .unwrap_or(defaults.context_length);
        let embedding_length = opt_u32_any(gguf, &prefixes, &["embedding_length"])?
            .unwrap_or(defaults.embedding_length);
        let attention_head_count = opt_u32_any(gguf, &prefixes, &["attention.head_count"])?
            .unwrap_or(defaults.attention_head_count);
        let attention_head_count_kv = opt_u32_any(gguf, &prefixes, &["attention.head_count_kv"])?
            .unwrap_or_else(|| defaults.attention_head_count_kv.min(attention_head_count.max(1)));

        let derived_head_dim = if attention_head_count > 0 && embedding_length % attention_head_count == 0
        {
            let ratio = embedding_length / attention_head_count;
            if ratio >= 16 && ratio % 2 == 0 {
                ratio
            } else {
                defaults.attention_key_length
            }
        } else {
            defaults.attention_key_length
        };
        let attention_key_length = opt_u32_any(gguf, &prefixes, &["attention.key_length"])?
            .unwrap_or(derived_head_dim);
        let attention_value_length = opt_u32_any(gguf, &prefixes, &["attention.value_length"])?
            .unwrap_or(attention_key_length);

        let attention_layer_norm_rms_epsilon = opt_f32_any(
            gguf,
            &prefixes,
            &["attention.layer_norm_rms_epsilon", "rms_norm_eps"],
        )?
        .unwrap_or(defaults.attention_layer_norm_rms_epsilon);

        let use_qk_norm = opt_bool_any(gguf, &prefixes, &["attention.qk_norm", "use_qk_norm"])?
            .unwrap_or(defaults.use_qk_norm);

        let partial_factor = opt_f32_any(
            gguf,
            &prefixes,
            &["rope.partial_rotary_factor", "partial_rotary_factor"],
        )?;
        let rope_dimension_count = opt_u32_any(gguf, &prefixes, &["rope.dimension_count"])?
            .unwrap_or_else(|| {
                let factor = partial_factor.unwrap_or(0.5);
                let dim = ((attention_key_length as f32) * factor).round() as u32;
                (dim & !1u32).clamp(2, attention_key_length)
            });

        let rope_freq_base = opt_f32_any(gguf, &prefixes, &["rope.freq_base"])?
            .unwrap_or(defaults.rope_freq_base);

        let scaling_str = opt_str_any(gguf, &prefixes, &["rope.scaling.type"])?;
        let rope_orig_context_length = opt_u32_any(
            gguf,
            &prefixes,
            &["rope.scaling.original_context_length", "rope.orig_context_length"],
        )?
        .unwrap_or_else(|| context_length.min(defaults.rope_orig_context_length));

        let rope_scaling_type = match scaling_str.as_deref() {
            Some(s) => MiniMaxRopeScaling::from_str(s),
            None if context_length > rope_orig_context_length => MiniMaxRopeScaling::Yarn,
            None => MiniMaxRopeScaling::None,
        };

        let rope_freq_scale = opt_f32_any(gguf, &prefixes, &["rope.freq_scale"])?
            .or_else(|| {
                opt_f32_any(gguf, &prefixes, &["rope.scaling.factor"])
                    .ok()
                    .flatten()
                    .and_then(|f| (f > 0.0).then_some(1.0 / f))
            })
            .unwrap_or_else(|| match rope_scaling_type {
                MiniMaxRopeScaling::None => 1.0,
                MiniMaxRopeScaling::Linear | MiniMaxRopeScaling::Yarn | MiniMaxRopeScaling::Ntk => {
                    if context_length > rope_orig_context_length && rope_orig_context_length > 0 {
                        rope_orig_context_length as f32 / context_length as f32
                    } else {
                        1.0
                    }
                }
            });

        let rope_ext_factor = opt_f32_any(gguf, &prefixes, &["rope.scaling.ext_factor", "rope.ext_factor"])?
            .unwrap_or(match rope_scaling_type {
                MiniMaxRopeScaling::Yarn => 1.0,
                _ => 0.0,
            });
        let rope_attn_factor = opt_f32_any(
            gguf,
            &prefixes,
            &["rope.scaling.attn_factor", "rope.attn_factor"],
        )?
        .unwrap_or(1.0);
        let rope_beta_fast = opt_f32_any(
            gguf,
            &prefixes,
            &["rope.scaling.beta_fast", "rope.beta_fast"],
        )?
        .unwrap_or(defaults.rope_beta_fast);
        let rope_beta_slow = opt_f32_any(
            gguf,
            &prefixes,
            &["rope.scaling.beta_slow", "rope.beta_slow"],
        )?
        .unwrap_or(defaults.rope_beta_slow);

        let feed_forward_length = opt_u32_any(gguf, &prefixes, &["feed_forward_length"])?
            .unwrap_or(defaults.feed_forward_length);
        let expert_count = opt_u32_any(gguf, &prefixes, &["expert_count"])?
            .unwrap_or(defaults.expert_count);
        let expert_used_count = opt_u32_any(gguf, &prefixes, &["expert_used_count"])?
            .unwrap_or_else(|| defaults.expert_used_count.min(expert_count.max(1)));
        let expert_shared_count = opt_u32_any(
            gguf,
            &prefixes,
            &["expert_shared_count", "n_shared_experts"],
        )?
        .unwrap_or(defaults.expert_shared_count);
        let expert_feed_forward_length = opt_u32_any(
            gguf,
            &prefixes,
            &["expert_feed_forward_length"],
        )?
        .unwrap_or(feed_forward_length);
        let expert_shared_feed_forward_length = opt_u32_any(
            gguf,
            &prefixes,
            &["expert_shared_feed_forward_length"],
        )?
        .unwrap_or(expert_feed_forward_length);

        let expert_weights_norm = opt_bool_any(gguf, &prefixes, &["expert_weights_norm"])?
            .unwrap_or(defaults.expert_weights_norm);
        let expert_weights_scale = opt_f32_any(gguf, &prefixes, &["expert_weights_scale"])?
            .unwrap_or(defaults.expert_weights_scale);
        let use_router_bias = opt_bool_any(
            gguf,
            &prefixes,
            &["expert_router_bias", "use_router_bias"],
        )?
        .unwrap_or(defaults.use_router_bias);

        let msa_block_size = opt_u32_any(
            gguf,
            &prefixes,
            &["attention.msa.block_size", "msa.block_size", "msa_block_size"],
        )?
        .unwrap_or(defaults.msa_block_size);
        let msa_top_k_blocks = opt_u32_any(
            gguf,
            &prefixes,
            &["attention.msa.top_k_blocks", "msa.top_k_blocks", "msa_top_k_blocks"],
        )?
        .unwrap_or(defaults.msa_top_k_blocks);
        let msa_local_window = opt_u32_any(
            gguf,
            &prefixes,
            &["attention.msa.local_window", "msa.local_window", "msa_local_window"],
        )?
        .unwrap_or(defaults.msa_local_window);
        let msa_sink_blocks = opt_u32_any(
            gguf,
            &prefixes,
            &["attention.msa.sink_blocks", "msa.sink_blocks", "msa_sink_blocks"],
        )?
        .unwrap_or(defaults.msa_sink_blocks);
        let msa_dense_threshold = opt_u32_any(
            gguf,
            &prefixes,
            &[
                "attention.msa.dense_threshold",
                "msa.dense_threshold",
                "msa_dense_threshold",
            ],
        )?
        .unwrap_or(defaults.msa_dense_threshold);

        let nextn_predict_layers = opt_u32_any(
            gguf,
            &prefixes,
            &["nextn_predict_layers", "dspark.nextn_predict_layers", "mtp.nextn_predict_layers"],
        )?
        .unwrap_or(0);
        let dspark_draft_layers = opt_u32_any(
            gguf,
            &prefixes,
            &["dspark.draft_layers", "dspark_draft_layers", "mtp.draft_layers"],
        )?
        .unwrap_or(nextn_predict_layers);
        let dspark_vocab_size = opt_u32_any(
            gguf,
            &prefixes,
            &["dspark.vocab_size", "dspark_vocab_size", "mtp.vocab_size"],
        )?
        .unwrap_or(0);

        // Detect whether trailing nextn MTP layers are folded inside `block_count`
        // (llama.cpp `blk.<main>.nextn.*`) vs living separately under `dspark.*`.
        let has_dspark_namespace = gguf
            .tensors
            .iter()
            .any(|t| t.name.starts_with("dspark.") || t.name.starts_with("mtp."));
        let has_trailing_nextn_blk = nextn_predict_layers > 0
            && nextn_predict_layers < block_count
            && gguf.get_tensor(&format!(
                "blk.{}.nextn.enorm.weight",
                block_count - nextn_predict_layers
            ))
            .is_some();
        let mtp_in_block_count = if has_dspark_namespace {
            false
        } else if has_trailing_nextn_blk {
            true
        } else {
            opt_bool_any(gguf, &prefixes, &["mtp_in_block_count"])?.unwrap_or(false)
        };

        let vision = parse_vision_meta(gguf, &prefixes)?;

        let cfg = Self {
            block_count,
            n_dense_layers,
            context_length,
            embedding_length,
            feed_forward_length,
            attention_head_count,
            attention_head_count_kv,
            attention_key_length,
            attention_value_length,
            attention_layer_norm_rms_epsilon,
            use_qk_norm,
            rope_dimension_count,
            rope_freq_base,
            rope_scaling_type,
            rope_orig_context_length,
            rope_freq_scale,
            rope_ext_factor,
            rope_attn_factor,
            rope_beta_fast,
            rope_beta_slow,
            expert_count,
            expert_used_count,
            expert_shared_count,
            expert_feed_forward_length,
            expert_shared_feed_forward_length,
            expert_weights_norm,
            expert_weights_scale,
            use_router_bias,
            msa_block_size,
            msa_top_k_blocks,
            msa_local_window,
            msa_sink_blocks,
            msa_dense_threshold,
            nextn_predict_layers,
            dspark_draft_layers,
            dspark_vocab_size,
            mtp_in_block_count,
            vision,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        let main_blocks = self.main_block_count()?;
        if main_blocks == 0 {
            return Err(LlamaError::format("minimax-m3 main_block_count must be > 0"));
        }
        if self.n_dense_layers > main_blocks {
            return Err(LlamaError::format(format!(
                "minimax-m3 n_dense_layers {} exceeds main_block_count {}",
                self.n_dense_layers, main_blocks
            )));
        }
        if self.embedding_length == 0 {
            return Err(LlamaError::format("minimax-m3 embedding_length must be > 0"));
        }
        if self.attention_head_count == 0
            || self.attention_head_count_kv == 0
            || self.attention_head_count % self.attention_head_count_kv != 0
        {
            return Err(LlamaError::format(format!(
                "minimax-m3 invalid GQA heads: n_head={} n_head_kv={}",
                self.attention_head_count, self.attention_head_count_kv
            )));
        }
        if self.attention_key_length == 0 || self.attention_value_length == 0 {
            return Err(LlamaError::format("minimax-m3 attention head dims must be > 0"));
        }
        if self.rope_dimension_count == 0
            || self.rope_dimension_count > self.attention_key_length
            || self.rope_dimension_count % 2 != 0
        {
            return Err(LlamaError::format(format!(
                "minimax-m3 invalid partial rope_dimension_count {} for key_length {}",
                self.rope_dimension_count, self.attention_key_length
            )));
        }
        if main_blocks > self.n_dense_layers {
            if self.expert_count == 0
                || self.expert_used_count == 0
                || self.expert_used_count > self.expert_count
            {
                return Err(LlamaError::format(format!(
                    "minimax-m3 invalid MoE expert counts: expert_count={} expert_used_count={}",
                    self.expert_count, self.expert_used_count
                )));
            }
        }
        self.msa_config().validate()?;
        Ok(())
    }

    /// Number of main transformer layers executed by the backbone forward pass.
    pub fn main_block_count(&self) -> Result<u32> {
        if self.mtp_in_block_count {
            if self.nextn_predict_layers >= self.block_count {
                return Err(LlamaError::format(format!(
                    "minimax-m3 nextn_predict_layers {} must be less than block_count {}",
                    self.nextn_predict_layers, self.block_count
                )));
            }
            Ok(self.block_count - self.nextn_predict_layers)
        } else {
            Ok(self.block_count)
        }
    }

    pub fn n_moe_layers(&self) -> Result<u32> {
        Ok(self.main_block_count()?.saturating_sub(self.n_dense_layers))
    }

    pub fn is_dense_layer(&self, layer_index: u32) -> bool {
        layer_index < self.n_dense_layers
    }

    pub fn is_moe_layer(&self, layer_index: u32) -> bool {
        layer_index >= self.n_dense_layers
    }

    pub fn gqa_ratio(&self) -> Result<u32> {
        if self.attention_head_count_kv == 0
            || self.attention_head_count % self.attention_head_count_kv != 0
        {
            return Err(LlamaError::format(format!(
                "minimax-m3 n_head {} not divisible by n_head_kv {}",
                self.attention_head_count, self.attention_head_count_kv
            )));
        }
        Ok(self.attention_head_count / self.attention_head_count_kv)
    }

    pub fn partial_rotary_factor(&self) -> f32 {
        self.rope_dimension_count as f32 / self.attention_key_length.max(1) as f32
    }

    pub fn msa_config(&self) -> MsaConfig {
        MsaConfig {
            msa_block_size: self.msa_block_size,
            msa_top_k_blocks: self.msa_top_k_blocks,
            msa_local_window: self.msa_local_window,
            msa_sink_blocks: self.msa_sink_blocks,
            msa_dense_threshold: self.msa_dense_threshold,
        }
    }

    pub fn dspark_config(&self) -> DsparkMtpConfig {
        DsparkMtpConfig {
            nextn_predict_layers: self.nextn_predict_layers,
            dspark_draft_layers: self.dspark_draft_layers,
            dspark_vocab_size: self.dspark_vocab_size,
        }
    }

    pub fn has_mtp(&self) -> bool {
        self.nextn_predict_layers > 0 || self.dspark_draft_layers > 0
    }

    /// True if `tensor_name` belongs to DSpark / nextn MTP draft heads or blocks.
    pub fn is_mtp_tensor(&self, tensor_name: &str) -> Result<bool> {
        if tensor_name.starts_with("mtp.") || tensor_name.starts_with("dspark.") {
            return Ok(true);
        }
        if let Some(rest) = tensor_name.strip_prefix("blk.") {
            if let Some((idx_str, suffix)) = rest.split_once('.') {
                if suffix.starts_with("nextn.") || suffix.starts_with("dspark.") {
                    return Ok(true);
                }
                if let Ok(idx) = idx_str.parse::<u32>() {
                    if idx >= self.main_block_count()? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}

fn parse_vision_meta(gguf: &GgufFile, prefixes: &[&str]) -> Result<Option<MiniMaxVisionMeta>> {
    let projector_type = opt_str_any(
        gguf,
        prefixes,
        &["vision.projector_type", "mm.projector_type"],
    )?;
    let image_size = opt_u32_any(gguf, prefixes, &["vision.image_size"])?;
    let patch_size = opt_u32_any(gguf, prefixes, &["vision.patch_size"])?;
    let temporal_patch_size = opt_u32_any(gguf, prefixes, &["vision.temporal_patch_size"])?;
    let spatial_merge_size = opt_u32_any(gguf, prefixes, &["vision.spatial_merge_size"])?;
    let vision_hidden_size = opt_u32_any(
        gguf,
        prefixes,
        &["vision.embedding_length", "vision.hidden_size"],
    )?;

    if projector_type.is_none()
        && image_size.is_none()
        && patch_size.is_none()
        && vision_hidden_size.is_none()
    {
        return Ok(None);
    }

    Ok(Some(MiniMaxVisionMeta {
        projector_type: projector_type.unwrap_or_else(|| "minimax_vl_merger".to_owned()),
        image_size: image_size.unwrap_or(448),
        patch_size: patch_size.unwrap_or(14),
        temporal_patch_size: temporal_patch_size.unwrap_or(2),
        spatial_merge_size: spatial_merge_size.unwrap_or(2),
        vision_hidden_size: vision_hidden_size.unwrap_or(1152),
    }))
}

fn find_value<'a>(gguf: &'a GgufFile, prefixes: &[&str], suffixes: &[&str]) -> Option<(String, &'a GgufValue)> {
    for prefix in prefixes {
        for suffix in suffixes {
            let key = format!("{prefix}.{suffix}");
            if let Some(value) = gguf.get_value(&key) {
                return Some((key, value));
            }
        }
    }
    None
}

fn opt_u32_any(gguf: &GgufFile, prefixes: &[&str], suffixes: &[&str]) -> Result<Option<u32>> {
    let Some((key, value)) = find_value(gguf, prefixes, suffixes) else {
        return Ok(None);
    };
    let parsed = match value {
        GgufValue::Uint8(v) => Some(u32::from(*v)),
        GgufValue::Int8(v) => u32::try_from(*v).ok(),
        GgufValue::Uint16(v) => Some(u32::from(*v)),
        GgufValue::Int16(v) => u32::try_from(*v).ok(),
        GgufValue::Uint32(v) => Some(*v),
        GgufValue::Int32(v) => u32::try_from(*v).ok(),
        GgufValue::Uint64(v) => u32::try_from(*v).ok(),
        GgufValue::Int64(v) => u32::try_from(*v).ok(),
        other => {
            return Err(LlamaError::format(format!(
                "gguf key '{}' has type {}, expected integral scalar",
                key,
                other.value_type().name()
            )));
        }
    };
    parsed.map(Some).ok_or_else(|| {
        LlamaError::format(format!(
            "gguf key '{}' value is outside the u32 range",
            key
        ))
    })
}

fn opt_f32_any(gguf: &GgufFile, prefixes: &[&str], suffixes: &[&str]) -> Result<Option<f32>> {
    let Some((key, value)) = find_value(gguf, prefixes, suffixes) else {
        return Ok(None);
    };
    match value {
        GgufValue::Float32(v) => Ok(Some(*v)),
        GgufValue::Float64(v) => Ok(Some(*v as f32)),
        GgufValue::Uint32(v) => Ok(Some(*v as f32)),
        GgufValue::Int32(v) => Ok(Some(*v as f32)),
        other => Err(LlamaError::format(format!(
            "gguf key '{}' has type {}, expected float scalar",
            key,
            other.value_type().name()
        ))),
    }
}

fn opt_bool_any(gguf: &GgufFile, prefixes: &[&str], suffixes: &[&str]) -> Result<Option<bool>> {
    let Some((key, value)) = find_value(gguf, prefixes, suffixes) else {
        return Ok(None);
    };
    match value {
        GgufValue::Bool(v) => Ok(Some(*v)),
        GgufValue::Uint8(v) => Ok(Some(*v != 0)),
        GgufValue::Uint32(v) => Ok(Some(*v != 0)),
        GgufValue::Int32(v) => Ok(Some(*v != 0)),
        other => Err(LlamaError::format(format!(
            "gguf key '{}' has type {}, expected bool scalar",
            key,
            other.value_type().name()
        ))),
    }
}

fn opt_str_any(gguf: &GgufFile, prefixes: &[&str], suffixes: &[&str]) -> Result<Option<String>> {
    let Some((key, value)) = find_value(gguf, prefixes, suffixes) else {
        return Ok(None);
    };
    match value {
        GgufValue::String(s) => Ok(Some(s.try_utf8()?.to_owned())),
        other => Err(LlamaError::format(format!(
            "gguf key '{}' has type {}, expected string",
            key,
            other.value_type().name()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{GgufKeyValue, GgufString, GgufValue};
    use makepad_ai_loader::formats::gguf_write::create;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempGguf(PathBuf);
    impl Drop for TempGguf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn write_meta_gguf(kvs: &[GgufKeyValue]) -> TempGguf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "makepad-minimax-m3-cfg-{}-{}.gguf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        create(&path, kvs, &[]).expect("create minimax-m3 meta gguf");
        TempGguf(path)
    }

    fn kv_str(k: &str, v: &str) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::String(GgufString::new(v.as_bytes().to_vec())),
        }
    }

    fn kv_u32(k: &str, v: u32) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Uint32(v),
        }
    }

    fn kv_f32(k: &str, v: f32) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Float32(v),
        }
    }

    #[test]
    fn default_m3_matches_flagship_60l_hyperparameters() {
        let cfg = MiniMaxM3Config::default_m3();
        cfg.validate().unwrap();
        assert_eq!(cfg.main_block_count().unwrap(), 60);
        assert_eq!(cfg.n_dense_layers, 3);
        assert_eq!(cfg.n_moe_layers().unwrap(), 57);
        assert_eq!(cfg.embedding_length, 6144);
        assert_eq!(cfg.attention_head_count, 64);
        assert_eq!(cfg.attention_head_count_kv, 4);
        assert_eq!(cfg.gqa_ratio().unwrap(), 16);
        assert_eq!(cfg.attention_key_length, 128);
        assert_eq!(cfg.rope_dimension_count, 64);
        assert!((cfg.partial_rotary_factor() - 0.5).abs() < 1e-6);
        assert_eq!(cfg.context_length, 1_048_576);
        assert_eq!(cfg.expert_count, 128);
        assert_eq!(cfg.expert_used_count, 4);
        assert_eq!(cfg.expert_shared_count, 1);
        assert!(cfg.use_qk_norm);
        assert!(cfg.use_router_bias);
        assert!(cfg.is_dense_layer(0) && cfg.is_dense_layer(2) && !cfg.is_dense_layer(3));
        assert!(cfg.is_moe_layer(3) && cfg.is_moe_layer(59));
    }

    #[test]
    fn parses_all_arch_aliases_msa_dspark_and_vision_metadata() {
        for arch in ["minimax-m3", "minimax_m3", "minimaxm3"] {
            let kvs = vec![
                kv_str("general.architecture", arch),
                kv_u32(&format!("{arch}.block_count"), 60),
                kv_u32(&format!("{arch}.leading_dense_block_count"), 3),
                kv_u32(&format!("{arch}.embedding_length"), 6144),
                kv_u32(&format!("{arch}.attention.head_count"), 64),
                kv_u32(&format!("{arch}.attention.head_count_kv"), 4),
                kv_u32(&format!("{arch}.attention.key_length"), 128),
                kv_u32(&format!("{arch}.rope.dimension_count"), 64),
                kv_u32(&format!("{arch}.context_length"), 1_048_576),
                kv_str(&format!("{arch}.rope.scaling.type"), "yarn"),
                kv_f32(&format!("{arch}.rope.scaling.factor"), 32.0),
                kv_u32(&format!("{arch}.expert_count"), 128),
                kv_u32(&format!("{arch}.expert_used_count"), 4),
                kv_u32(&format!("{arch}.msa.block_size"), 64),
                kv_u32(&format!("{arch}.msa.top_k_blocks"), 64),
                kv_u32(&format!("{arch}.msa.local_window"), 2048),
                kv_u32(&format!("{arch}.msa.sink_blocks"), 4),
                kv_u32(&format!("{arch}.msa.dense_threshold"), 4096),
                kv_u32(&format!("{arch}.nextn_predict_layers"), 2),
                kv_u32(&format!("{arch}.dspark.draft_layers"), 2),
                kv_u32(&format!("{arch}.dspark.vocab_size"), 32_768),
                kv_str(&format!("{arch}.vision.projector_type"), "minimax_vl_merger"),
                kv_u32(&format!("{arch}.vision.temporal_patch_size"), 2),
            ];
            let temp = write_meta_gguf(&kvs);
            let gguf = GgufFile::open(&temp.0).unwrap();
            let cfg = MiniMaxM3Config::from_gguf(&gguf).unwrap();
            assert_eq!(cfg.block_count, 60);
            assert_eq!(cfg.n_dense_layers, 3);
            assert_eq!(cfg.rope_scaling_type, MiniMaxRopeScaling::Yarn);
            assert!((cfg.rope_freq_scale - 1.0 / 32.0).abs() < 1e-6);
            assert_eq!(cfg.msa_block_size, 64);
            assert_eq!(cfg.dspark_draft_layers, 2);
            assert_eq!(cfg.dspark_vocab_size, 32_768);
            let vis = cfg.vision.as_ref().expect("vision metadata parsed");
            assert_eq!(vis.projector_type, "minimax_vl_merger");
            assert_eq!(vis.temporal_patch_size, 2);
        }
    }

    #[test]
    fn rejects_invalid_gqa_and_partial_rope() {
        let kvs = vec![
            kv_str("general.architecture", "minimax-m3"),
            kv_u32("minimax-m3.attention.head_count", 15),
            kv_u32("minimax-m3.attention.head_count_kv", 4),
        ];
        let temp = write_meta_gguf(&kvs);
        let err = MiniMaxM3Config::from_gguf(&GgufFile::open(&temp.0).unwrap()).unwrap_err();
        assert!(format!("{err:?}").contains("invalid GQA heads"));

        let kvs2 = vec![
            kv_str("general.architecture", "minimax-m3"),
            kv_u32("minimax-m3.attention.key_length", 64),
            kv_u32("minimax-m3.rope.dimension_count", 65),
        ];
        let temp2 = write_meta_gguf(&kvs2);
        let err2 = MiniMaxM3Config::from_gguf(&GgufFile::open(&temp2.0).unwrap()).unwrap_err();
        assert!(format!("{err2:?}").contains("rope_dimension_count"));
    }
}
