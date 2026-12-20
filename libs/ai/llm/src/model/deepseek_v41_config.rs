#![forbid(unsafe_code)]

use super::gguf_meta::{required_f32, required_u32, required_u32_array, required_utf8_string};
use super::DsparkMtpConfig;
use crate::deepseek_v41::resolve;
use crate::gguf::{GgufArray, GgufFile, GgufValue};
use crate::pipeline::engram::{EngramHash, ENGRAM_LAYERS, LOOKUPS};
use crate::{LlamaError, Result};

pub(super) const ARCH_ALIASES: &[&str] = &[
    "deepseek4", "deepseek_v41", "deepseek-v4.1", "deepseek41", "deepseek_v4", "deepseek_v41_text",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Csa2Mode {
    Full = 0,
    Reindex = 1,
    Reuse = 2,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeepSeekV41Config {
    pub context_length: usize,
    pub n_embd: usize,
    pub n_vocab: usize,
    pub num_encoder_layers: usize,
    pub num_decoder_layers: usize,
    pub csa2_modes: Vec<Csa2Mode>,
    pub n_heads: usize,
    pub n_kv_heads: usize,
    pub d_head: usize,
    pub d_rope: usize,
    pub d_rope_separate: bool,
    pub rope_freq_base: f32,
    pub index_n_heads: usize,
    pub index_head_dim: usize,
    pub index_topk: usize,
    pub n_win: usize,
    pub q_lora_rank: usize,
    pub o_lora_rank: usize,
    pub o_groups: usize,
    pub n_experts: usize,
    pub n_shared_experts: usize,
    pub top_k: usize,
    pub n_ff: usize,
    pub routed_scaling_factor: f32,
    pub swiglu_limit: f32,
    pub n_streams: usize,
    pub rms_norm_eps: f32,
    pub engram_layers: Vec<usize>,
    pub engram_dim: usize,
    pub engram_primes: [u32; LOOKUPS],
    pub engram_multipliers: [u64; 4],
    pub engram_pad_id: u32,
    pub mtp: DsparkMtpConfig,
    pub dspark_block_size: usize,
}

impl DeepSeekV41Config {
    pub const SCORING_FUNC: &'static str = "sqrtsoftplus";
    pub const TOPK_METHOD: &'static str = "noaux_tc";

    pub fn n_layers(&self) -> usize {
        self.num_encoder_layers + self.num_decoder_layers
    }

    /// Channel-order E2M1 nibbles, one E4M3FN scale per 16 channels and
    /// optionally the separate f16 rotary key.
    pub fn kv_stride_bytes(&self) -> usize {
        self.d_head / 2 + self.d_head / 16 + if self.d_rope_separate { 2 * self.d_rope } else { 0 }
    }

    pub fn idx_stride_bytes(&self) -> usize {
        self.index_head_dim + std::mem::size_of::<f32>()
    }

    /// The hash API identifies the two table slots by their full-model layer
    /// numbers. A compact model can place those slots at different layers.
    pub fn engram_hash(&self, layer: usize) -> Result<EngramHash> {
        let slot = self.engram_layers.iter().position(|&i| i == layer)
            .and_then(|i| ENGRAM_LAYERS.get(i))
            .ok_or_else(|| LlamaError::format(format!("no Engram slot for layer {layer}")))?;
        EngramHash::new(*slot, self.engram_multipliers, self.engram_primes, self.engram_pad_id)
            .map_err(LlamaError::format)
    }

    /// Deterministic two-anchor model for synthetic GGUF and pipeline parity.
    pub fn mini() -> Self {
        use Csa2Mode::{Full, Reindex, Reuse};
        Self {
            context_length: 1024,
            n_embd: 256,
            n_vocab: 32,
            num_encoder_layers: 4,
            num_decoder_layers: 4,
            csa2_modes: [Full, Reindex, Reuse, Reuse].repeat(2),
            n_heads: 64,
            n_kv_heads: 1,
            d_head: 512,
            d_rope: 64,
            d_rope_separate: false,
            rope_freq_base: 10_000.0,
            index_n_heads: 32,
            index_head_dim: 128,
            index_topk: 512,
            n_win: 2,
            q_lora_rank: 4,
            o_lora_rank: 4,
            o_groups: 8,
            n_experts: 3,
            n_shared_experts: 1,
            top_k: 2,
            n_ff: 256,
            routed_scaling_factor: 1.5,
            swiglu_limit: 10.0,
            n_streams: 4,
            rms_norm_eps: 1e-20,
            engram_layers: vec![1, 3],
            engram_dim: 32,
            engram_primes: [
                3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41,
                43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97,
            ],
            engram_multipliers: [3, 17, 101, 1009],
            engram_pad_id: 0,
            mtp: DsparkMtpConfig::default(),
            dspark_block_size: 4,
        }
    }

    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let arch = required_utf8_string(gguf, "general.architecture")?;
        let Some(&prefix) = ARCH_ALIASES.iter().find(|&&name| name == arch) else {
            return Err(LlamaError::unsupported(format!("expected deepseek4, got {arch}")));
        };
        let fallbacks = ARCH_ALIASES.iter().copied().filter(|&p| p != prefix);
        let key = |names: &[&str]| {
            std::iter::once(prefix).chain(fallbacks.clone())
                .find_map(|prefix| names.iter().map(|name| format!("{prefix}.{name}"))
                    .find(|k| gguf.get_value(k).is_some()))
        };
        let count = |names: &[&str], default: usize| -> Result<usize> {
            match key(names) {
                Some(k) => Ok(required_u32(gguf, &k)? as usize),
                None => Ok(default),
            }
        };
        let float = |names: &[&str], default: f32| -> Result<f32> {
            match key(names) {
                Some(k) => required_f32(gguf, &k),
                None => Ok(default),
            }
        };
        let flag = |name: &str, default: bool| -> Result<bool> {
            let Some(k) = key(&[name]) else { return Ok(default) };
            match gguf.require_value(&k)? {
                GgufValue::Bool(b) => Ok(*b),
                GgufValue::Uint32(b) if *b <= 1 => Ok(*b == 1),
                _ => Err(LlamaError::format(format!("expected boolean for {k}"))),
            }
        };
        for (name, expected) in [("scoring_func", Self::SCORING_FUNC), ("topk_method", Self::TOPK_METHOD)] {
            if let Some(k) = key(&[name]) {
                if required_utf8_string(gguf, &k)? != expected {
                    return Err(LlamaError::unsupported(format!("{k} must be {expected}")));
                }
            }
        }
        if !flag("norm_topk_prob", true)? {
            return Err(LlamaError::unsupported("deepseek4 requires normalized route weights"));
        }

        let num_encoder_layers = count(&["num_encoder_layers", "encoder.block_count"], 20)?;
        let num_decoder_layers = count(&["num_decoder_layers", "decoder.block_count"], 20)?;
        let layers = num_encoder_layers.checked_add(num_decoder_layers)
            .ok_or_else(|| LlamaError::format("deepseek4 layer count overflow"))?;
        if count(&["block_count", "num_hidden_layers"], layers)? != layers {
            return Err(LlamaError::format("deepseek4 block count disagrees with CED split"));
        }
        let csa2_modes = if let Some(k) = key(&["csa2_modes", "attention.csa2_modes"]) {
            required_u32_array(gguf, &k)?.into_iter().map(|mode| match mode {
                0 => Ok(Csa2Mode::Full),
                1 => Ok(Csa2Mode::Reindex),
                2 => Ok(Csa2Mode::Reuse),
                _ => Err(LlamaError::format(format!("invalid CSA2 mode {mode}"))),
            }).collect::<Result<Vec<_>>>()?
        } else {
            // Derive the schedule from the projections when no array is present.
            if layers > gguf.tensors.len() {
                return Err(LlamaError::format("insufficient tensors for CSA2 schedule"));
            }
            (0..layers).map(|i| {
                let has = |name: &str| resolve(gguf, &format!("blk.{i}.{name}.weight")).is_some();
                if has("attn_kv") {
                    Csa2Mode::Full
                } else if has("attn_idx_q") {
                    Csa2Mode::Reindex
                } else {
                    Csa2Mode::Reuse
                }
            }).collect()
        };

        // Trained partition sizes and mixing constants must travel with the weights.
        let engram_layers = match key(&["engram_layers", "engram.layers"]) {
            Some(k) => required_u32_array(gguf, &k)?,
            None => ENGRAM_LAYERS.to_vec(),
        };
        let (engram_primes, engram_multipliers) = if engram_layers.is_empty() {
            ([0; LOOKUPS], [0; 4])
        } else {
            let primes = key(&["engram_primes", "engram.primes"])
                .ok_or_else(|| LlamaError::format("missing Engram partition primes"))?;
            let multipliers = key(&["engram_multipliers", "engram.multipliers"])
                .ok_or_else(|| LlamaError::format("missing Engram hash multipliers"))?;
            let GgufValue::Array(GgufArray::Uint64(values)) = gguf.require_value(&multipliers)? else {
                return Err(LlamaError::format("expected u64 Engram hash multipliers"));
            };
            (
                required_u32_array(gguf, &primes)?.try_into()
                    .map_err(|_| LlamaError::format("expected 24 Engram primes"))?,
                values.as_slice().try_into()
                    .map_err(|_| LlamaError::format("expected 4 Engram multipliers"))?,
            )
        };
        let dim = |name: &str, axis: usize, default: usize| {
            resolve(gguf, name).and_then(|t| t.dimensions.get(axis))
                .and_then(|&v| u32::try_from(v).ok()).map_or(default, |v| v as usize)
        };
        let cfg = Self {
            context_length: count(&["context_length", "max_position_embeddings"], 1_048_576)?,
            n_embd: count(&["embedding_length", "n_embd", "hidden_size"], dim("token_embd.weight", 0, 5120))?,
            n_vocab: count(&["vocab_size", "n_vocab"], dim("token_embd.weight", 1, 129280))?,
            num_encoder_layers,
            num_decoder_layers,
            csa2_modes,
            n_heads: count(&["attention.head_count", "n_heads", "num_attention_heads"], 64)?,
            n_kv_heads: count(&["attention.head_count_kv", "n_kv_heads", "num_key_value_heads"], 1)?,
            d_head: count(&["attention.key_length", "d_head", "head_dim"], 512)?,
            d_rope: count(&["rope.dimension_count", "d_rope", "qk_rope_head_dim"], 64)?,
            d_rope_separate: flag("d_rope_separate", false)?,
            rope_freq_base: float(&["rope.freq_base", "rope_freq_base", "rope_theta"], 10_000.0)?,
            index_n_heads: count(&["index_n_heads", "attention.index_head_count"], 32)?,
            index_head_dim: count(&["index_head_dim", "attention.index_key_length"], 128)?,
            index_topk: count(&["index_topk", "attention.index_top_k"], 512)?,
            n_win: count(&["attention.sliding_window", "n_win", "sliding_window"], 128)?,
            q_lora_rank: count(&["attention.q_lora_rank", "q_lora_rank"], dim("blk.0.attn_q_a.weight", 1, 1280))?,
            o_lora_rank: count(&["attention.o_lora_rank", "o_lora_rank"], dim("blk.0.attn_output_a.weight", 1, 1024))?,
            o_groups: count(&["attention.o_groups", "o_groups"], dim("blk.0.attn_output_a.weight", 2, 8))?,
            n_experts: count(&["expert_count", "n_experts", "n_routed_experts"], 384)?,
            n_shared_experts: count(&["expert_shared_count", "n_shared_experts"], 1)?,
            top_k: count(&["expert_used_count", "top_k", "num_experts_per_tok"], 6)?,
            n_ff: count(&["expert_feed_forward_length", "n_ff", "moe_intermediate_size"], 2304)?,
            routed_scaling_factor: float(&["expert_weights_scale", "routed_scaling_factor"], 1.5)?,
            swiglu_limit: float(&["swiglu_limit"], 10.0)?,
            n_streams: count(&["mhc.streams", "n_streams"], 4)?,
            rms_norm_eps: float(&["attention.layer_norm_rms_epsilon", "rms_norm_eps"], 1e-20)?,
            engram_layers: engram_layers.into_iter().map(|i| i as usize).collect(),
            engram_dim: count(&["engram_dim", "engram.embedding_length"], 256)?,
            engram_primes,
            engram_multipliers,
            engram_pad_id: count(&["engram_pad_id", "engram.pad_id"], 0)? as u32,
            mtp: DsparkMtpConfig {
                nextn_predict_layers: count(&["nextn_predict_layers"], 0)? as u32,
                dspark_draft_layers: count(&["dspark.draft_layers", "dspark_draft_layers"], 0)? as u32,
                dspark_vocab_size: count(&["dspark.vocab_size", "dspark_vocab_size"], 0)? as u32,
            },
            dspark_block_size: count(&["dspark.block_size", "dspark_block_size"], 4)?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.num_encoder_layers == 0 || self.num_decoder_layers == 0
            || self.num_encoder_layers.checked_add(self.num_decoder_layers) != Some(self.csa2_modes.len())
            || self.csa2_modes.len() > u16::MAX as usize
            || self.csa2_modes.first() != Some(&Csa2Mode::Full)
            || self.csa2_modes.get(self.num_encoder_layers) != Some(&Csa2Mode::Full)
        {
            return Err(LlamaError::format("invalid deepseek4 CED split or CSA2 schedule"));
        }
        if (self.n_heads, self.n_kv_heads, self.d_head, self.d_rope) != (64, 1, 512, 64)
            || (self.index_n_heads, self.index_head_dim) != (32, 128)
            || !(1..=512).contains(&self.index_topk) || !(1..=512).contains(&self.n_win)
        {
            return Err(LlamaError::unsupported("unsupported deepseek4 CSA2 dimensions"));
        }
        if !(1..=i32::MAX as usize).contains(&self.context_length) || self.n_embd == 0 || self.n_vocab == 0
            || self.n_streams != 4 || self.q_lora_rank == 0 || self.o_lora_rank == 0
            || self.o_groups == 0 || self.n_heads % self.o_groups != 0
            || self.n_ff == 0 || self.top_k == 0 || self.top_k > self.n_experts
            || self.n_shared_experts != 1 || self.dspark_block_size == 0
        {
            return Err(LlamaError::format("invalid deepseek4 model dimensions"));
        }
        for value in [self.rms_norm_eps, self.rope_freq_base, self.routed_scaling_factor] {
            if !value.is_finite() || value <= 0.0 {
                return Err(LlamaError::format("expected positive finite deepseek4 norm or scale"));
            }
        }
        if !self.swiglu_limit.is_finite() || self.swiglu_limit < 0.0 {
            return Err(LlamaError::format("invalid deepseek4 SwiGLU limit"));
        }
        for (i, &layer) in self.engram_layers.iter().enumerate() {
            if self.engram_dim == 0 || layer >= self.num_encoder_layers || self.engram_layers[..i].contains(&layer) {
                return Err(LlamaError::format("invalid deepseek4 Engram dimensions or layer list"));
            }
            self.engram_hash(layer)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LlamaArchitecture;

    #[test]
    fn architecture_aliases_are_exact() {
        for &name in ARCH_ALIASES {
            assert_eq!(LlamaArchitecture::from_str(name), LlamaArchitecture::DeepSeekV41);
        }
        for name in ["deepseek2", "llama", "deepseek40"] {
            assert_eq!(LlamaArchitecture::from_str(name), LlamaArchitecture::Unknown(name.into()));
        }
        assert_eq!(LlamaArchitecture::from_str("qwen4"), LlamaArchitecture::Qwen4);
        assert_eq!(LlamaArchitecture::from_str("minimax-m3"), LlamaArchitecture::MiniMaxM3);
    }

    #[test]
    fn mini_cache_geometry_and_ced_boundaries() -> Result<()> {
        let mut c = DeepSeekV41Config::mini();
        c.validate()?;
        assert_eq!(c.kv_stride_bytes(), 288);
        assert_eq!(c.idx_stride_bytes(), 132);
        assert_eq!(c.engram_hash(3)?.layer(), 14);
        c.d_rope_separate = true;
        assert_eq!(c.kv_stride_bytes(), 416);
        c.csa2_modes[c.num_encoder_layers] = Csa2Mode::Reuse;
        assert!(c.validate().is_err());
        c.csa2_modes[c.num_encoder_layers] = Csa2Mode::Full;
        c.engram_layers[1] = c.num_encoder_layers;
        assert!(c.validate().is_err());
        c.engram_layers[1] = 3;
        c.engram_primes[0] = 21;
        assert!(c.validate().is_err());
        Ok(())
    }
}
