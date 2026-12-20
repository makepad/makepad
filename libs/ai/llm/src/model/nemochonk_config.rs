#![forbid(unsafe_code)]

use super::gguf_meta::{required_f32, required_u32, required_u32_array, required_utf8_string};
use crate::{GgufFile, GgufValue, LlamaError, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouterBiasSpace {
    Score,
    Logit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NemoChonkBlockKind {
    GdpDense,
    GdpOnly,
    DsaMoe,
    GdpMoe,
}

impl NemoChonkBlockKind {
    pub fn has_moe(self) -> bool {
        matches!(self, Self::DsaMoe | Self::GdpMoe)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NemoChonkConfig {
    pub block_count: usize,
    pub context_length: usize,
    pub embedding_length: usize,
    pub vocab_size: usize,
    pub hyper_connection_count: usize,
    pub rms_epsilon: f32,
    pub layer_norm_epsilon: f32,
    pub head_count: usize,
    pub head_count_kv: Vec<usize>,
    pub key_length: usize,
    pub value_length: usize,
    pub indexer_head_count: usize,
    pub indexer_key_length: usize,
    pub indexer_top_k: usize,
    pub ssm_group_count: usize,
    pub ssm_time_step_rank: usize,
    pub ssm_state_size: usize,
    pub ssm_inner_size: usize,
    pub ssm_conv_kernel: usize,
    pub decay_min: Option<f32>,
    pub feed_forward_length: Vec<usize>,
    pub expert_feed_forward_length: Vec<usize>,
    pub expert_count: usize,
    pub expert_used_count: usize,
    pub expert_shared_count: usize,
    pub moe_latent_size: usize,
    pub expert_gating_func: u32,
    pub expert_weights_norm: bool,
    pub expert_weights_scale: f32,
    pub router_bias_space: RouterBiasSpace,
}

impl NemoChonkConfig {
    pub const STEPS: usize = 3;
    pub const STREAMS: usize = 3;

    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let dim = |key: &str| required_u32(gguf, &format!("nemochonk.{key}")).map(|v| v as usize);
        let float = |key: &str| required_f32(gguf, &format!("nemochonk.{key}"));
        let array = |key: &str| required_u32_array(gguf, &format!("nemochonk.{key}"))
            .map(|values| values.into_iter().map(|n| n as usize).collect());
        let decay_min = gguf.get_value("nemochonk.ssm.decay_min")
            .map(|_| float("ssm.decay_min")).transpose()?.filter(|&v| v != 0.0);
        let router_bias_space = match required_utf8_string(gguf, "nemochonk.router_bias_space")?.as_str() {
            "score" => RouterBiasSpace::Score,
            "logit" => RouterBiasSpace::Logit,
            other => return Err(LlamaError::format(format!("unknown nemochonk.router_bias_space '{other}'"))),
        };
        let &GgufValue::Bool(expert_weights_norm) = gguf.require_value("nemochonk.expert_weights_norm")? else {
            return Err(LlamaError::format("expected bool for nemochonk.expert_weights_norm"));
        };
        let cfg = Self {
            block_count: dim("block_count")?,
            context_length: dim("context_length")?,
            embedding_length: dim("embedding_length")?,
            vocab_size: dim("vocab_size")?,
            hyper_connection_count: dim("hyper_connection.count")?,
            rms_epsilon: float("attention.layer_norm_rms_epsilon")?,
            layer_norm_epsilon: float("attention.layer_norm_epsilon")?,
            head_count: dim("attention.head_count")?,
            head_count_kv: array("attention.head_count_kv")?,
            key_length: dim("attention.key_length")?,
            value_length: dim("attention.value_length")?,
            indexer_head_count: dim("attention.indexer.head_count")?,
            indexer_key_length: dim("attention.indexer.key_length")?,
            indexer_top_k: dim("attention.indexer.top_k")?,
            ssm_group_count: dim("ssm.group_count")?,
            ssm_time_step_rank: dim("ssm.time_step_rank")?,
            ssm_state_size: dim("ssm.state_size")?,
            ssm_inner_size: dim("ssm.inner_size")?,
            ssm_conv_kernel: dim("ssm.conv_kernel")?,
            decay_min,
            feed_forward_length: array("feed_forward_length")?,
            expert_feed_forward_length: array("expert_feed_forward_length")?,
            expert_count: dim("expert_count")?,
            expert_used_count: dim("expert_used_count")?,
            expert_shared_count: dim("expert_shared_count")?,
            moe_latent_size: dim("moe_latent_size")?,
            expert_gating_func: required_u32(gguf, "nemochonk.expert_gating_func")?,
            expert_weights_norm,
            expert_weights_scale: float("expert_weights_scale")?,
            router_bias_space,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn block_kind(&self, i: usize) -> Result<NemoChonkBlockKind> {
        use NemoChonkBlockKind::*;
        match (self.head_count_kv.get(i), self.feed_forward_length.get(i),
            self.expert_feed_forward_length.get(i))
        {
            (Some(0), Some(0), Some(0)) => Ok(GdpOnly),
            (Some(0), Some(_), Some(0)) => Ok(GdpDense),
            (Some(0), Some(0), Some(_)) => Ok(GdpMoe),
            (Some(1), Some(0), Some(n)) if *n > 0 => Ok(DsaMoe),
            _ => Err(LlamaError::format(format!("invalid NemoChonk block schedule at layer {i}"))),
        }
    }

    pub fn conv_channels(&self) -> usize {
        let q = self.ssm_group_count.saturating_mul(self.ssm_state_size);
        q.saturating_add(Self::STEPS.saturating_mul(q.saturating_add(self.ssm_inner_size)))
    }

    pub fn validate(&self) -> Result<()> {
        if self.block_count == 0 || self.head_count_kv.len() != self.block_count
            || self.feed_forward_length.len() != self.block_count
            || self.expert_feed_forward_length.len() != self.block_count
        {
            return Err(LlamaError::format("NemoChonk layer arrays must match block_count"));
        }
        for i in 0..self.block_count {
            self.block_kind(i)?;
        }
        if self.hyper_connection_count != Self::STREAMS {
            return Err(LlamaError::format("nemochonk.hyper_connection.count must be 3"));
        }
        if [self.context_length, self.embedding_length, self.vocab_size, self.head_count,
            self.key_length, self.value_length, self.indexer_head_count, self.indexer_key_length,
            self.indexer_top_k, self.ssm_group_count, self.ssm_state_size, self.ssm_inner_size,
            self.moe_latent_size, self.expert_used_count].contains(&0)
        {
            return Err(LlamaError::format("NemoChonk dimensions must be positive"));
        }
        if self.ssm_group_count != self.ssm_time_step_rank || self.ssm_conv_kernel != 4
            || self.ssm_inner_size % self.ssm_group_count != 0
            || self.decay_min.is_some_and(|x| !x.is_finite() || x > 0.0)
        {
            return Err(LlamaError::format("invalid NemoChonk GDP dimensions or decay_min"));
        }
        // Check products before building the tensor inventory or allocating F32 state.
        let max_floats = isize::MAX as usize / std::mem::size_of::<f32>();
        if self.conv_channels() > max_floats / self.ssm_conv_kernel
            || self.ssm_inner_size > max_floats / self.ssm_state_size
            || self.head_count > max_floats / self.key_length.max(self.value_length)
            || self.indexer_head_count > max_floats / self.indexer_key_length
        {
            return Err(LlamaError::format("NemoChonk mixer dimensions overflow"));
        }
        if self.expert_used_count > self.expert_count || self.expert_shared_count != 1
            || self.expert_gating_func != 2 || !self.expert_weights_scale.is_finite()
        {
            return Err(LlamaError::format("NemoChonk requires sigmoid routing and one shared expert"));
        }
        if [self.rms_epsilon, self.layer_norm_epsilon].iter().any(|&v| v <= 0.0 || !v.is_finite()) {
            return Err(LlamaError::format("invalid NemoChonk normalization epsilon"));
        }
        Ok(())
    }
}
