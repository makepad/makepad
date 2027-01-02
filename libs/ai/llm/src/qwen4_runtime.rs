use std::collections::BTreeMap;

use crate::{TensorType, UnaryOp, GGML_ROPE_TYPE_IMROPE};

use crate::error::{LlamaError, Result};
use crate::model::{LlamaModel, Qwen4Config};
use crate::plan::{
    ModelExecutionPlan, ModelLayerInventory, ModelLayerRole, ModelTailProbePlan,
    ModelTensorInventory,
};
use crate::qwen35_runtime::{
    INVENTORY_NEXTN_SHARED_HEAD, INVENTORY_OUTPUT, MTP_DRAFT_HEAD_TENSOR, MTP_HIDDEN_CARRY_TENSOR,
};
use crate::qwen4::{Qwen4LayerKind, Qwen4LayerTensors, Qwen4MhcSublayerTensors, Qwen4Tensors};
use crate::runtime::{
    AttentionBlockSpec, AttentionDecodeSpec, AttentionKvCacheSpec, AttentionQueryLayout,
    AttentionRopeSpec, BlockSparseAttentionSpec, DeltaNetRecurrentBlockSpec,
    DeltaNetRecurrentDecodeSpec, DeltaNetRecurrentStateSpec, DenseGatedFfnSpec, ExpertGatingFunc,
    HybridCacheShape, HybridCacheSpec, HybridCacheTemplate, HybridCacheTypes, HybridDecodeSpec,
    HybridHiddenCarrySpec, HybridLayerFfnSpec, HybridLayerMhcSpec, HybridLayerSpec,
    HybridMhcSpec, HybridMhcSublayerSpec, HybridMtpPrologueSpec, HybridNgramPleSpec,
    HybridPerLayerInputProjectSpec, LogitsProbeSpec, MoeFfnSpec, MoeSharedExpertSpec,
    ProbeInputKind, RmsNormSpec,
};
use crate::weights::GgufWeightLayout;

#[derive(Clone, Debug)]
pub struct Qwen4Dims {
    pub vocab_size: u32,
    pub block_count: u32,
    pub embedding_length: u32,
    pub attention_head_count: u32,
    pub attention_head_count_kv: u32,
    pub attention_key_length: u32,
    pub attention_value_length: u32,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub ssm_conv_kernel: u32,
    pub ssm_state_size: u32,
    pub ssm_group_count: u32,
    pub ssm_time_step_rank: u32,
    pub ssm_inner_size: u32,
    pub full_attention_interval: u32,
    pub mhc_streams: u32,
    pub qsa_block_size: u32,
    pub qsa_top_blocks: u32,
    pub ple_dim: u32,
}

impl Qwen4Dims {
    pub fn from_model(model: &LlamaModel, tensors: &Qwen4Tensors) -> Result<Self> {
        let cfg = model.require_qwen4()?;
        let vocab_size = tensors
            .globals
            .token_embd
            .dimensions
            .get(1)
            .copied()
            .ok_or_else(|| LlamaError::format("token_embd.weight is missing vocab dimension"))?;
        Ok(Self {
            vocab_size: u32::try_from(vocab_size).map_err(|_| {
                LlamaError::format(format!("vocab size {} does not fit in u32", vocab_size))
            })?,
            block_count: cfg.main_block_count()?,
            embedding_length: cfg.embedding_length,
            attention_head_count: cfg.attention_head_count,
            attention_head_count_kv: cfg.attention_head_count_kv,
            attention_key_length: cfg.attention_key_length,
            attention_value_length: cfg.attention_value_length,
            expert_count: cfg.expert_count,
            expert_used_count: cfg.expert_used_count,
            ssm_conv_kernel: cfg.ssm_conv_kernel,
            ssm_state_size: cfg.ssm_state_size,
            ssm_group_count: cfg.ssm_group_count,
            ssm_time_step_rank: cfg.ssm_time_step_rank,
            ssm_inner_size: cfg.ssm_inner_size,
            full_attention_interval: cfg.full_attention_interval,
            mhc_streams: cfg.mhc_streams,
            qsa_block_size: cfg.qsa_block_size,
            qsa_top_blocks: cfg.qsa_top_blocks,
            ple_dim: cfg.ple_dim,
        })
    }

    pub fn recurrent_conv_width(&self) -> Result<u64> {
        let conv_prefix = u64::from(self.ssm_conv_kernel.saturating_sub(1));
        let channels = u64::from(self.ssm_inner_size)
            .checked_add(
                2_u64
                    .checked_mul(u64::from(self.ssm_group_count))
                    .and_then(|v| v.checked_mul(u64::from(self.ssm_state_size)))
                    .ok_or_else(|| LlamaError::format("overflow computing qwen4 conv channels"))?,
            )
            .ok_or_else(|| LlamaError::format("overflow computing qwen4 conv channels"))?;
        conv_prefix
            .checked_mul(channels)
            .ok_or_else(|| LlamaError::format("overflow computing qwen4 conv width"))
    }

    pub fn recurrent_state_width(&self) -> Result<u64> {
        u64::from(self.ssm_state_size)
            .checked_mul(u64::from(self.ssm_inner_size))
            .ok_or_else(|| LlamaError::format("overflow computing qwen4 recurrent state width"))
    }

    pub fn attention_k_width(&self) -> u64 {
        u64::from(self.attention_key_length) * u64::from(self.attention_head_count_kv)
    }

    pub fn attention_v_width(&self) -> u64 {
        u64::from(self.attention_value_length) * u64::from(self.attention_head_count_kv)
    }
}

fn find_layer(tensors: &Qwen4Tensors, layer_index: u32) -> Result<&Qwen4LayerTensors> {
    if let Some(layer) = tensors
        .layers
        .get(layer_index as usize)
        .filter(|layer| layer.index == layer_index)
    {
        return Ok(layer);
    }
    tensors
        .layers
        .iter()
        .find(|layer| layer.index == layer_index)
        .ok_or_else(|| LlamaError::format(format!("missing qwen4 layer {}", layer_index)))
}

pub fn qwen4_token_logits_probe_spec(model: &LlamaModel) -> Result<LogitsProbeSpec> {
    let tensors = model.qwen4_tensors()?;
    let cfg = model.require_qwen4()?;
    Ok(LogitsProbeSpec {
        input: ProbeInputKind::TokenIds {
            token_embedding_name: tensors.globals.token_embd.name.clone(),
            token_embedding_scale: None,
        },
        output_norm_name: tensors.globals.output_norm.name.clone(),
        output_name: tensors.globals.output.name.clone(),
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        final_logit_softcap: None,
    })
}

pub fn qwen4_embedding_logits_probe_spec(model: &LlamaModel) -> Result<LogitsProbeSpec> {
    let tensors = model.qwen4_tensors()?;
    let dims = Qwen4Dims::from_model(model, &tensors)?;
    let cfg = model.require_qwen4()?;
    Ok(qwen4_embedding_logits_probe_spec_with_tensors(
        cfg, &dims, &tensors,
    ))
}

fn qwen4_embedding_logits_probe_spec_with_tensors(
    cfg: &Qwen4Config,
    dims: &Qwen4Dims,
    tensors: &Qwen4Tensors,
) -> LogitsProbeSpec {
    LogitsProbeSpec {
        input: ProbeInputKind::Embeddings {
            hidden_size: dims.embedding_length,
            input_type: TensorType::F32,
        },
        output_norm_name: tensors.globals.output_norm.name.clone(),
        output_name: tensors.globals.output.name.clone(),
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        final_logit_softcap: None,
    }
}

pub fn qwen4_attention_block_spec(
    model: &LlamaModel,
    layer_index: u32,
) -> Result<AttentionBlockSpec> {
    let tensors = model.qwen4_tensors()?;
    let dims = Qwen4Dims::from_model(model, &tensors)?;
    let cfg = model.require_qwen4()?;
    let layer = find_layer(&tensors, layer_index)?;
    qwen4_attention_block_spec_for_layer(cfg, &dims, &tensors, layer)
}

fn qwen4_attention_block_spec_for_layer(
    cfg: &Qwen4Config,
    dims: &Qwen4Dims,
    tensors: &Qwen4Tensors,
    layer: &Qwen4LayerTensors,
) -> Result<AttentionBlockSpec> {
    let qsa = layer.qsa.as_ref().ok_or_else(|| {
        LlamaError::format(format!(
            "qwen4 layer {} is {} and does not expose QSA attention tensors",
            layer.index,
            layer.kind.name()
        ))
    })?;

    // Check whether `attn_q.weight` uses interleaved query+gate (2 * q_dim) or plain (q_dim).
    let q_out_rows = qsa.wq.dimensions.get(1).copied().unwrap_or(0);
    let plain_q_width = u64::from(dims.attention_key_length) * u64::from(dims.attention_head_count);
    let gate_activation = if q_out_rows == 2 * plain_q_width {
        Some(UnaryOp::Sigmoid)
    } else {
        None
    };

    Ok(AttentionBlockSpec {
        input: ProbeInputKind::TokenIds {
            token_embedding_name: tensors.globals.token_embd.name.clone(),
            token_embedding_scale: None,
        },
        input_norm_name: layer.attn_norm.name.clone(),
        q_proj_name: qsa.wq.name.clone(),
        q_proj_scale_name: qsa.scales.wq.as_ref().map(|t| t.name.clone()),
        q_layout: AttentionQueryLayout::BlockSparse {
            gate_activation,
            sparse: BlockSparseAttentionSpec {
                block_size: cfg.qsa_block_size,
                top_blocks: cfg.qsa_top_blocks,
                sink_blocks: cfg.qsa_sink_blocks,
                local_window: cfg.qsa_local_window,
                dense_threshold: cfg.qsa_dense_threshold,
                indexer_q_proj_name: qsa.qsa_q_proj.as_ref().map(|t| t.name.clone()),
                indexer_k_proj_name: qsa.qsa_k_proj.as_ref().map(|t| t.name.clone()),
                indexer_head_dim: cfg.qsa_indexer_head_dim,
            },
        },
        k_proj_name: qsa.wk.name.clone(),
        k_proj_scale_name: qsa.scales.wk.as_ref().map(|t| t.name.clone()),
        v_proj_name: Some(qsa.wv.name.clone()),
        v_proj_scale_name: qsa.scales.wv.as_ref().map(|t| t.name.clone()),
        output_proj_name: qsa.wo.name.clone(),
        output_proj_scale_name: qsa.scales.wo.as_ref().map(|t| t.name.clone()),
        q_norm_name: Some(qsa.attn_q_norm.name.clone()),
        k_norm_name: Some(qsa.attn_k_norm.name.clone()),
        v_norm_epsilon: None,
        q_head_dim: dims.attention_key_length,
        q_head_count: dims.attention_head_count,
        k_head_dim: dims.attention_key_length,
        kv_head_count: dims.attention_head_count_kv,
        v_head_dim: dims.attention_value_length,
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        rope: Some(AttentionRopeSpec {
            n_dims: i32::try_from(cfg.rope_dimension_count).map_err(|_| {
                LlamaError::format(format!(
                    "rope_dimension_count {} does not fit in i32",
                    cfg.rope_dimension_count
                ))
            })?,
            sections: rope_sections_i32(&cfg.rope_dimension_sections)?,
            mode: GGML_ROPE_TYPE_IMROPE,
            n_ctx_orig: i32::try_from(cfg.context_length).map_err(|_| {
                LlamaError::format(format!(
                    "context_length {} does not fit in i32",
                    cfg.context_length
                ))
            })?,
            freq_base: cfg.rope_freq_base,
            freq_scale: 1.0,
            ext_factor: 0.0,
            attn_factor: 1.0,
            beta_fast: 0.0,
            beta_slow: 0.0,
        }),
        rope_factors_name: None,
        attention_scale: 1.0 / (dims.attention_key_length as f32).sqrt(),
        causal: true,
        causal_window: None,
        residual: true,
    })
}

pub fn qwen4_first_attention_block_spec(
    model: &LlamaModel,
) -> Result<(u32, AttentionBlockSpec)> {
    let tensors = model.qwen4_tensors()?;
    let layer = tensors
        .main_layers()
        .iter()
        .find(|layer| layer.kind == Qwen4LayerKind::Qsa)
        .ok_or_else(|| LlamaError::format("qwen4 model has no QSA attention layers"))?;
    let dims = Qwen4Dims::from_model(model, &tensors)?;
    let cfg = model.require_qwen4()?;
    Ok((
        layer.index,
        qwen4_attention_block_spec_for_layer(cfg, &dims, &tensors, layer)?,
    ))
}

#[allow(clippy::too_many_arguments)]
fn qwen4_attention_decode_spec_for_layer(
    cfg: &Qwen4Config,
    dims: &Qwen4Dims,
    tensors: &Qwen4Tensors,
    layer: &Qwen4LayerTensors,
    max_context: u32,
    max_sequences: u32,
    k_type: TensorType,
    v_type: TensorType,
) -> Result<AttentionDecodeSpec> {
    Ok(AttentionDecodeSpec {
        block: qwen4_attention_block_spec_for_layer(cfg, dims, tensors, layer)?,
        cache: AttentionKvCacheSpec {
            max_context,
            max_sequences,
            k_type,
            v_type,
        },
        cache_layer_index: layer.index,
        write_kv: true,
    })
}

pub fn qwen4_recurrent_block_spec(
    model: &LlamaModel,
    layer_index: u32,
) -> Result<DeltaNetRecurrentBlockSpec> {
    let tensors = model.qwen4_tensors()?;
    let dims = Qwen4Dims::from_model(model, &tensors)?;
    let cfg = model.require_qwen4()?;
    let layer = find_layer(&tensors, layer_index)?;
    qwen4_recurrent_block_spec_for_layer(cfg, &dims, &tensors, layer)
}

fn qwen4_recurrent_block_spec_for_layer(
    cfg: &Qwen4Config,
    dims: &Qwen4Dims,
    tensors: &Qwen4Tensors,
    layer: &Qwen4LayerTensors,
) -> Result<DeltaNetRecurrentBlockSpec> {
    let recurrent = layer.recurrent.as_ref().ok_or_else(|| {
        LlamaError::format(format!(
            "qwen4 layer {} is {} and does not expose recurrent tensors",
            layer.index,
            layer.kind.name()
        ))
    })?;

    let value_head_dim = dims
        .ssm_inner_size
        .checked_div(dims.ssm_time_step_rank)
        .ok_or_else(|| LlamaError::format("qwen4 ssm_time_step_rank must be non-zero"))?;
    if value_head_dim * dims.ssm_time_step_rank != dims.ssm_inner_size {
        return Err(LlamaError::format(format!(
            "qwen4 ssm_inner_size {} is not divisible by ssm_time_step_rank {}",
            dims.ssm_inner_size, dims.ssm_time_step_rank
        )));
    }

    Ok(DeltaNetRecurrentBlockSpec {
        input: ProbeInputKind::TokenIds {
            token_embedding_name: tensors.globals.token_embd.name.clone(),
            token_embedding_scale: None,
        },
        embedding_length: dims.embedding_length,
        input_norm_name: layer.attn_norm.name.clone(),
        merged_input_proj_name: None,
        qkv_proj_name: recurrent.wqkv.name.clone(),
        qkv_proj_scale_name: recurrent.scales.wqkv.as_ref().map(|t| t.name.clone()),
        z_proj_name: recurrent.wqkv_gate.name.clone(),
        z_proj_scale_name: recurrent.scales.wqkv_gate.as_ref().map(|t| t.name.clone()),
        beta_proj_name: recurrent.ssm_beta.name.clone(),
        beta_proj_scale_name: recurrent.scales.ssm_beta.as_ref().map(|t| t.name.clone()),
        alpha_proj_name: recurrent.ssm_alpha.name.clone(),
        alpha_proj_scale_name: recurrent.scales.ssm_alpha.as_ref().map(|t| t.name.clone()),
        dt_bias_name: recurrent.ssm_dt.name.clone(),
        a_name: recurrent.ssm_a.name.clone(),
        conv_kernel_name: recurrent.ssm_conv1d.name.clone(),
        norm_name: recurrent.ssm_norm.name.clone(),
        output_proj_name: recurrent.ssm_out.name.clone(),
        output_proj_scale_name: recurrent.scales.ssm_out.as_ref().map(|t| t.name.clone()),
        key_head_dim: dims.ssm_state_size,
        key_head_count: dims.ssm_group_count,
        value_head_dim,
        value_head_count: dims.ssm_time_step_rank,
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        residual: true,
    })
}

fn qwen4_delta_net_recurrent_decode_spec_for_layer(
    cfg: &Qwen4Config,
    dims: &Qwen4Dims,
    tensors: &Qwen4Tensors,
    layer: &Qwen4LayerTensors,
    max_sequences: u32,
    r_type: TensorType,
    s_type: TensorType,
) -> Result<DeltaNetRecurrentDecodeSpec> {
    Ok(DeltaNetRecurrentDecodeSpec {
        block: qwen4_recurrent_block_spec_for_layer(cfg, dims, tensors, layer)?,
        cache: DeltaNetRecurrentStateSpec {
            max_sequences,
            r_type,
            s_type,
        },
    })
}

pub fn qwen4_moe_ffn_spec(model: &LlamaModel, layer_index: u32) -> Result<MoeFfnSpec> {
    let tensors = model.qwen4_tensors()?;
    let dims = Qwen4Dims::from_model(model, &tensors)?;
    let cfg = model.require_qwen4()?;
    let layer = find_layer(&tensors, layer_index)?;
    Ok(qwen4_moe_ffn_spec_for_layer(cfg, &dims, layer))
}

fn qwen4_moe_ffn_spec_for_layer(
    cfg: &Qwen4Config,
    dims: &Qwen4Dims,
    layer: &Qwen4LayerTensors,
) -> MoeFfnSpec {
    let shared_expert = if layer.moe.has_shared_expert() {
        Some(MoeSharedExpertSpec {
            ffn: DenseGatedFfnSpec {
                gate_proj_name: layer.moe.ffn_gate_shexp.as_ref().unwrap().name.clone(),
                up_proj_name: layer.moe.ffn_up_shexp.as_ref().unwrap().name.clone(),
                down_proj_name: layer.moe.ffn_down_shexp.as_ref().unwrap().name.clone(),
                gate_proj_scale_name: layer
                    .moe
                    .scales
                    .ffn_gate_shexp
                    .as_ref()
                    .map(|t| t.name.clone()),
                up_proj_scale_name: layer
                    .moe
                    .scales
                    .ffn_up_shexp
                    .as_ref()
                    .map(|t| t.name.clone()),
                down_proj_scale_name: layer
                    .moe
                    .scales
                    .ffn_down_shexp
                    .as_ref()
                    .map(|t| t.name.clone()),
                gate_activation: UnaryOp::Silu,
            },
            output_gate_name: layer
                .moe
                .ffn_gate_inp_shexp
                .as_ref()
                .map(|t| t.name.clone()),
            output_gate_activation: UnaryOp::Sigmoid,
        })
    } else {
        None
    };

    MoeFfnSpec {
        input: ProbeInputKind::Embeddings {
            hidden_size: dims.embedding_length,
            input_type: TensorType::F32,
        },
        input_norm: Some(RmsNormSpec {
            weight_name: layer.post_attention_norm.name.clone(),
            epsilon: cfg.attention_layer_norm_rms_epsilon,
        }),
        router_proj_name: layer.moe.ffn_gate_inp.name.clone(),
        expert_count: dims.expert_count,
        expert_used_count: dims.expert_used_count,
        gating_func: ExpertGatingFunc::SoftMax,
        normalize_selected_weights: true,
        weight_scale: 1.0,
        merged_gate_up_proj_name: layer.moe.ffn_gate_up_exps.as_ref().map(|t| t.name.clone()),
        gate_proj_name: layer.moe.ffn_gate_exps.as_ref().map(|t| t.name.clone()),
        gate_proj_scale_name: layer
            .moe
            .scales
            .ffn_gate_exps
            .as_ref()
            .map(|t| t.name.clone()),
        up_proj_name: layer
            .moe
            .ffn_up_exps
            .as_ref()
            .map(|t| t.name.clone())
            .unwrap_or_default(),
        up_proj_scale_name: layer
            .moe
            .scales
            .ffn_up_exps
            .as_ref()
            .map(|t| t.name.clone()),
        down_proj_name: layer.moe.ffn_down_exps.name.clone(),
        down_proj_scale_name: layer
            .moe
            .scales
            .ffn_down_exps
            .as_ref()
            .map(|t| t.name.clone()),
        activation: UnaryOp::Silu,
        shared_expert,
    }
}

pub fn qwen4_hybrid_cache_spec(
    model: &LlamaModel,
    n_ctx_seq: u32,
    n_seq_max: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
    recurrent_r_type: TensorType,
    recurrent_s_type: TensorType,
) -> Result<HybridCacheSpec> {
    Ok(qwen4_hybrid_cache_template(model)?.materialize(
        HybridCacheShape {
            n_ctx_seq,
            n_seq_max,
        },
        HybridCacheTypes {
            attention_k_type,
            attention_v_type,
            recurrent_r_type,
            recurrent_s_type,
        },
    ))
}

pub fn qwen4_hybrid_cache_template(model: &LlamaModel) -> Result<HybridCacheTemplate> {
    let tensors = model.qwen4_tensors()?;
    let dims = Qwen4Dims::from_model(model, &tensors)?;
    qwen4_hybrid_cache_template_with_tensors(&dims, &tensors)
}

fn qwen4_hybrid_cache_template_with_tensors(
    dims: &Qwen4Dims,
    tensors: &Qwen4Tensors,
) -> Result<HybridCacheTemplate> {
    let attention_layers = tensors
        .layers
        .iter()
        .filter(|layer| layer.kind == Qwen4LayerKind::Qsa)
        .map(|layer| layer.index)
        .collect();
    let recurrent_layers = tensors
        .layers
        .iter()
        .filter(|layer| layer.kind == Qwen4LayerKind::Recurrent)
        .map(|layer| layer.index)
        .collect();

    Ok(HybridCacheTemplate {
        attention_layers,
        recurrent_layers,
        attention_k_width: dims.attention_k_width(),
        attention_v_width: dims.attention_v_width(),
        recurrent_r_width: dims.recurrent_conv_width()?,
        recurrent_s_width: dims.recurrent_state_width()?,
    })
}

fn mhc_sublayer_spec(sub: &Qwen4MhcSublayerTensors) -> HybridMhcSublayerSpec {
    HybridMhcSublayerSpec {
        h_pre_name: sub.h_pre.name.clone(),
        h_post_name: sub.h_post.name.clone(),
        h_res_name: sub.h_res.name.clone(),
        dyn_proj_name: sub.dyn_proj.as_ref().map(|t| t.name.clone()),
    }
}

fn build_qwen4_extended_spec(
    cfg: &Qwen4Config,
    tensors: &Qwen4Tensors,
) -> Result<Option<HybridPerLayerInputProjectSpec>> {
    let ngram_ple = if let Some(ple) = &tensors.ple {
        let ple_dim = if cfg.ple_dim > 0 {
            cfg.ple_dim
        } else {
            u32::try_from(*ple.table.dimensions.first().unwrap_or(&0))
                .map_err(|_| LlamaError::format("PLE table dim does not fit in u32"))?
        };
        let ngram_buckets = if cfg.ple_ngram_buckets > 0 {
            cfg.ple_ngram_buckets
        } else {
            u32::try_from(*ple.table.dimensions.get(1).unwrap_or(&0))
                .map_err(|_| LlamaError::format("PLE table bucket count does not fit in u32"))?
        };
        Some(HybridNgramPleSpec {
            table_name: ple.table.name.clone(),
            ple_dim,
            ngram_buckets,
            ngram_order: cfg.ple_ngram_order,
            hashes_per_ngram: cfg.ple_hashes_per_ngram,
            inject_layer: cfg.effective_ple_inject_layer()?,
            in_vram: cfg.ple_in_vram || tensors.ple_in_vram,
            proj_name: ple.proj.as_ref().map(|t| t.name.clone()),
            proj_scale_name: ple.proj_scale.as_ref().map(|t| t.name.clone()),
            gate_name: ple.gate.as_ref().map(|t| t.name.clone()),
            post_norm: ple.norm.as_ref().map(|t| RmsNormSpec {
                weight_name: t.name.clone(),
                epsilon: cfg.attention_layer_norm_rms_epsilon,
            }),
            combine_scale: None,
        })
    } else {
        None
    };

    let mhc = if cfg.mhc_streams > 1 && tensors.has_mhc_weights() {
        let mut layers = BTreeMap::new();
        for layer in tensors.main_layers() {
            if !layer.mhc.is_empty() {
                layers.insert(
                    layer.index,
                    HybridLayerMhcSpec {
                        attn: layer.mhc.attn.as_ref().map(mhc_sublayer_spec),
                        ffn: layer.mhc.ffn.as_ref().map(mhc_sublayer_spec),
                    },
                );
            }
        }
        Some(HybridMhcSpec {
            streams: cfg.mhc_streams,
            sinkhorn_iters: cfg.mhc_sinkhorn_iters,
            collapse_scale: 1.0 / cfg.mhc_streams as f32,
            layers,
        })
    } else {
        None
    };

    if ngram_ple.is_none() && mhc.is_none() {
        Ok(None)
    } else {
        Ok(Some(HybridPerLayerInputProjectSpec::Extended {
            ngram_ple,
            mhc,
        }))
    }
}

pub fn qwen4_hybrid_decode_spec(
    model: &LlamaModel,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
    recurrent_r_type: TensorType,
    recurrent_s_type: TensorType,
) -> Result<HybridDecodeSpec> {
    let tensors = model.qwen4_tensors()?;
    qwen4_hybrid_decode_spec_with_tensors(
        model,
        &tensors,
        max_context,
        max_sequences,
        attention_k_type,
        attention_v_type,
        recurrent_r_type,
        recurrent_s_type,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn qwen4_hybrid_decode_spec_with_tensors(
    model: &LlamaModel,
    tensors: &Qwen4Tensors,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
    recurrent_r_type: TensorType,
    recurrent_s_type: TensorType,
) -> Result<HybridDecodeSpec> {
    let cfg = model.require_qwen4()?;
    let dims = Qwen4Dims::from_model(model, tensors)?;

    let main_layers = tensors.main_layers();
    let mut layers = Vec::with_capacity(main_layers.len());
    for layer in main_layers {
        let ffn = HybridLayerFfnSpec::Moe(qwen4_moe_ffn_spec_for_layer(cfg, &dims, layer));
        match layer.kind {
            Qwen4LayerKind::Qsa => layers.push(HybridLayerSpec::Attention {
                layer_index: layer.index,
                decode: qwen4_attention_decode_spec_for_layer(
                    cfg,
                    &dims,
                    tensors,
                    layer,
                    max_context,
                    max_sequences,
                    attention_k_type,
                    attention_v_type,
                )?,
                post_attention_norm: None,
                ffn,
                post_ffn_norm: None,
                per_layer_input: None,
                output_scale_name: None,
            }),
            Qwen4LayerKind::Recurrent => layers.push(HybridLayerSpec::Recurrent {
                layer_index: layer.index,
                decode: qwen4_delta_net_recurrent_decode_spec_for_layer(
                    cfg,
                    &dims,
                    tensors,
                    layer,
                    max_sequences,
                    recurrent_r_type,
                    recurrent_s_type,
                )?,
                ffn,
            }),
        }
    }

    Ok(HybridDecodeSpec {
        input: ProbeInputKind::TokenIds {
            token_embedding_name: tensors.globals.token_embd.name.clone(),
            token_embedding_scale: None,
        },
        output_norm_name: tensors.globals.output_norm.name.clone(),
        output_name: tensors.globals.output.name.clone(),
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        final_logit_softcap: None,
        per_layer_input: build_qwen4_extended_spec(cfg, tensors)?,
        layers,
        hidden_carry: tensors.mtp.as_ref().map(|_| HybridHiddenCarrySpec {
            tensor_name: MTP_HIDDEN_CARRY_TENSOR.to_string(),
            hidden_size: cfg.embedding_length,
        }),
        mtp_prologue: None,
        recurrent_checkpoints: false,
    })
}

/// Trailing MoE MTP draft head (`blk.N.nextn.*` + optional `.draftvocab` restricted head).
pub fn qwen4_mtp_decode_spec(
    model: &LlamaModel,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
    restricted_head: bool,
) -> Result<Option<HybridDecodeSpec>> {
    if !model.load_mtp() || !model.has_mtp_block() {
        return Ok(None);
    }
    let tensors = model.qwen4_tensors()?;
    qwen4_mtp_decode_spec_with_tensors(
        model,
        &tensors,
        max_context,
        max_sequences,
        attention_k_type,
        attention_v_type,
        restricted_head,
    )
}

pub(crate) fn qwen4_mtp_decode_spec_with_tensors(
    model: &LlamaModel,
    tensors: &Qwen4Tensors,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
    restricted_head: bool,
) -> Result<Option<HybridDecodeSpec>> {
    let cfg = model.require_qwen4()?;
    let Some(mtp) = tensors.mtp.as_ref() else {
        return Ok(None);
    };
    let dims = Qwen4Dims::from_model(model, tensors)?;
    let layer_tensors = find_layer(tensors, mtp.layer_index)?;
    let epsilon = cfg.attention_layer_norm_rms_epsilon;

    let mtp_mhc = if cfg.mhc_streams > 1 && !layer_tensors.mhc.is_empty() {
        let mut layers_map = BTreeMap::new();
        layers_map.insert(
            mtp.layer_index,
            HybridLayerMhcSpec {
                attn: layer_tensors.mhc.attn.as_ref().map(mhc_sublayer_spec),
                ffn: layer_tensors.mhc.ffn.as_ref().map(mhc_sublayer_spec),
            },
        );
        Some(HybridPerLayerInputProjectSpec::Extended {
            ngram_ple: None,
            mhc: Some(HybridMhcSpec {
                streams: cfg.mhc_streams,
                sinkhorn_iters: cfg.mhc_sinkhorn_iters,
                collapse_scale: 1.0 / cfg.mhc_streams as f32,
                layers: layers_map,
            }),
        })
    } else {
        None
    };

    let layer = HybridLayerSpec::Attention {
        layer_index: mtp.layer_index,
        decode: qwen4_attention_decode_spec_for_layer(
            cfg,
            &dims,
            tensors,
            layer_tensors,
            max_context,
            max_sequences,
            attention_k_type,
            attention_v_type,
        )?,
        post_attention_norm: None,
        ffn: HybridLayerFfnSpec::Moe(qwen4_moe_ffn_spec_for_layer(cfg, &dims, layer_tensors)),
        post_ffn_norm: None,
        per_layer_input: None,
        output_scale_name: None,
    };

    Ok(Some(HybridDecodeSpec {
        input: ProbeInputKind::TokenIds {
            token_embedding_name: mtp
                .embed_tokens
                .as_ref()
                .unwrap_or(&tensors.globals.token_embd)
                .name
                .clone(),
            token_embedding_scale: None,
        },
        output_norm_name: mtp
            .shared_head_norm
            .as_ref()
            .unwrap_or(&tensors.globals.output_norm)
            .name
            .clone(),
        output_name: if restricted_head {
            MTP_DRAFT_HEAD_TENSOR.to_string()
        } else {
            mtp.shared_head
                .as_ref()
                .unwrap_or(&tensors.globals.output)
                .name
                .clone()
        },
        rms_epsilon: epsilon,
        final_logit_softcap: None,
        per_layer_input: mtp_mhc,
        layers: vec![layer],
        hidden_carry: Some(HybridHiddenCarrySpec {
            tensor_name: MTP_HIDDEN_CARRY_TENSOR.to_string(),
            hidden_size: cfg.embedding_length,
        }),
        mtp_prologue: Some(HybridMtpPrologueSpec {
            enorm: RmsNormSpec {
                weight_name: mtp.enorm.name.clone(),
                epsilon,
            },
            hnorm: RmsNormSpec {
                weight_name: mtp.hnorm.name.clone(),
                epsilon,
            },
            eh_proj_name: mtp.eh_proj.name.clone(),
            eh_proj_scale_name: mtp.eh_proj_scale.as_ref().map(|t| t.name.clone()),
            hidden_carry_name: MTP_HIDDEN_CARRY_TENSOR.to_string(),
            hidden_size: cfg.embedding_length,
        }),
        recurrent_checkpoints: false,
    }))
}

pub fn qwen4_execution_plan(model: &LlamaModel) -> Result<ModelExecutionPlan> {
    let tensors = model.qwen4_tensors()?;
    qwen4_execution_plan_with_tensors(model, &tensors)
}

pub(crate) fn qwen4_execution_plan_with_tensors(
    model: &LlamaModel,
    tensors: &Qwen4Tensors,
) -> Result<ModelExecutionPlan> {
    let dims = Qwen4Dims::from_model(model, tensors)?;
    let cfg = model.require_qwen4()?;
    let inventory = qwen4_inventory(tensors);

    Ok(ModelExecutionPlan {
        architecture: model.architecture.clone(),
        embedding_length: dims.embedding_length,
        vocab_size: Some(dims.vocab_size),
        // Uses `tensors.weight_layout()` so PLE n-gram table stays `HostMmap` by default
        // (zero GPU upload!) unless `ple_in_vram` (`--ple-vram`) is enabled.
        full_weights: tensors.weight_layout_with_ple(model.ple_in_vram())?,
        tail_probe: ModelTailProbePlan {
            spec: qwen4_embedding_logits_probe_spec_with_tensors(cfg, &dims, tensors),
            weights: GgufWeightLayout::from_tensors(qwen4_tail_probe_tensors(tensors))?,
            extra_activation_bytes: 8 << 20,
        },
        hybrid_cache: Some(qwen4_hybrid_cache_template_with_tensors(&dims, tensors)?),
        inventory,
    })
}

fn qwen4_inventory(tensors: &Qwen4Tensors) -> ModelTensorInventory {
    let mut globals = BTreeMap::new();
    insert_tensor(&mut globals, "token_embd", &tensors.globals.token_embd);
    insert_tensor(&mut globals, "output_norm", &tensors.globals.output_norm);
    insert_tensor(&mut globals, INVENTORY_OUTPUT, &tensors.globals.output);

    if let Some(ple) = &tensors.ple {
        insert_tensor(&mut globals, "ple_table", &ple.table);
        insert_optional_tensor(&mut globals, "ple_proj", &ple.proj);
        insert_optional_tensor(&mut globals, "ple_proj.scale", &ple.proj_scale);
        insert_optional_tensor(&mut globals, "ple_gate", &ple.gate);
        insert_optional_tensor(&mut globals, "ple_norm", &ple.norm);
    }

    if let Some(mtp) = tensors.mtp.as_ref() {
        insert_tensor(&mut globals, "nextn_enorm", &mtp.enorm);
        insert_tensor(&mut globals, "nextn_hnorm", &mtp.hnorm);
        insert_tensor(&mut globals, "nextn_eh_proj", &mtp.eh_proj);
        insert_optional_tensor(&mut globals, "nextn_eh_proj.scale", &mtp.eh_proj_scale);
        insert_optional_tensor(&mut globals, "nextn_shared_head_norm", &mtp.shared_head_norm);
        insert_optional_tensor(&mut globals, INVENTORY_NEXTN_SHARED_HEAD, &mtp.shared_head);
        insert_optional_tensor(&mut globals, "nextn_embed_tokens", &mtp.embed_tokens);
    }

    let layers = tensors
        .layers
        .iter()
        .map(|layer| {
            let mut entries = BTreeMap::new();
            insert_tensor(&mut entries, "attn_norm", &layer.attn_norm);
            insert_tensor(
                &mut entries,
                "post_attention_norm",
                &layer.post_attention_norm,
            );

            if let Some(qsa) = &layer.qsa {
                insert_tensor(&mut entries, "attn_q", &qsa.wq);
                insert_tensor(&mut entries, "attn_k", &qsa.wk);
                insert_tensor(&mut entries, "attn_v", &qsa.wv);
                insert_tensor(&mut entries, "attn_output", &qsa.wo);
                insert_tensor(&mut entries, "attn_q_norm", &qsa.attn_q_norm);
                insert_tensor(&mut entries, "attn_k_norm", &qsa.attn_k_norm);
                insert_optional_tensor(&mut entries, "qsa_q", &qsa.qsa_q_proj);
                insert_optional_tensor(&mut entries, "qsa_k", &qsa.qsa_k_proj);
                insert_optional_tensor(&mut entries, "attn_q.scale", &qsa.scales.wq);
                insert_optional_tensor(&mut entries, "attn_k.scale", &qsa.scales.wk);
                insert_optional_tensor(&mut entries, "attn_v.scale", &qsa.scales.wv);
                insert_optional_tensor(&mut entries, "attn_output.scale", &qsa.scales.wo);
            }

            if let Some(recurrent) = &layer.recurrent {
                insert_tensor(&mut entries, "attn_qkv", &recurrent.wqkv);
                insert_tensor(&mut entries, "attn_gate", &recurrent.wqkv_gate);
                insert_tensor(&mut entries, "ssm_conv1d", &recurrent.ssm_conv1d);
                insert_tensor(&mut entries, "ssm_dt", &recurrent.ssm_dt);
                insert_tensor(&mut entries, "ssm_a", &recurrent.ssm_a);
                insert_tensor(&mut entries, "ssm_beta", &recurrent.ssm_beta);
                insert_tensor(&mut entries, "ssm_alpha", &recurrent.ssm_alpha);
                insert_tensor(&mut entries, "ssm_norm", &recurrent.ssm_norm);
                insert_tensor(&mut entries, "ssm_out", &recurrent.ssm_out);
                insert_optional_tensor(&mut entries, "attn_qkv.scale", &recurrent.scales.wqkv);
                insert_optional_tensor(
                    &mut entries,
                    "attn_gate.scale",
                    &recurrent.scales.wqkv_gate,
                );
                insert_optional_tensor(&mut entries, "ssm_out.scale", &recurrent.scales.ssm_out);
                insert_optional_tensor(
                    &mut entries,
                    "ssm_alpha.scale",
                    &recurrent.scales.ssm_alpha,
                );
                insert_optional_tensor(&mut entries, "ssm_beta.scale", &recurrent.scales.ssm_beta);
            }

            insert_tensor(&mut entries, "ffn_gate_inp", &layer.moe.ffn_gate_inp);
            insert_optional_tensor(&mut entries, "ffn_gate_up_exps", &layer.moe.ffn_gate_up_exps);
            insert_optional_tensor(&mut entries, "ffn_gate_exps", &layer.moe.ffn_gate_exps);
            insert_optional_tensor(&mut entries, "ffn_up_exps", &layer.moe.ffn_up_exps);
            insert_tensor(&mut entries, "ffn_down_exps", &layer.moe.ffn_down_exps);
            insert_optional_tensor(
                &mut entries,
                "ffn_gate_inp_shexp",
                &layer.moe.ffn_gate_inp_shexp,
            );
            insert_optional_tensor(&mut entries, "ffn_gate_shexp", &layer.moe.ffn_gate_shexp);
            insert_optional_tensor(&mut entries, "ffn_up_shexp", &layer.moe.ffn_up_shexp);
            insert_optional_tensor(&mut entries, "ffn_down_shexp", &layer.moe.ffn_down_shexp);

            if let Some(sub) = &layer.mhc.attn {
                insert_tensor(&mut entries, "hc_attn_pre", &sub.h_pre);
                insert_tensor(&mut entries, "hc_attn_post", &sub.h_post);
                insert_tensor(&mut entries, "hc_attn_res", &sub.h_res);
                insert_optional_tensor(&mut entries, "hc_attn_proj", &sub.dyn_proj);
            }
            if let Some(sub) = &layer.mhc.ffn {
                insert_tensor(&mut entries, "hc_ffn_pre", &sub.h_pre);
                insert_tensor(&mut entries, "hc_ffn_post", &sub.h_post);
                insert_tensor(&mut entries, "hc_ffn_res", &sub.h_res);
                insert_optional_tensor(&mut entries, "hc_ffn_proj", &sub.dyn_proj);
            }

            ModelLayerInventory {
                index: layer.index,
                role: layer_role(layer.kind),
                tensors: entries,
            }
        })
        .collect();

    ModelTensorInventory { globals, layers }
}

fn qwen4_tail_probe_tensors(tensors: &Qwen4Tensors) -> Vec<crate::GgufTensorInfo> {
    vec![
        tensors.globals.output_norm.clone(),
        tensors.globals.output.clone(),
    ]
}

fn layer_role(kind: Qwen4LayerKind) -> ModelLayerRole {
    match kind {
        Qwen4LayerKind::Qsa => ModelLayerRole::Attention,
        Qwen4LayerKind::Recurrent => ModelLayerRole::Recurrent,
    }
}

fn insert_tensor(
    tensors: &mut BTreeMap<String, crate::GgufTensorInfo>,
    key: &str,
    tensor: &crate::GgufTensorInfo,
) {
    tensors.insert(key.to_owned(), tensor.clone());
}

fn insert_optional_tensor(
    tensors: &mut BTreeMap<String, crate::GgufTensorInfo>,
    key: &str,
    tensor: &Option<crate::GgufTensorInfo>,
) {
    if let Some(tensor) = tensor {
        insert_tensor(tensors, key, tensor);
    }
}

fn rope_sections_i32(sections: &[u32]) -> Result<[i32; 4]> {
    let mut out = [0_i32; 4];
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = i32::try_from(*sections.get(index).unwrap_or(&0)).map_err(|_| {
            LlamaError::format(format!(
                "rope section {} does not fit in i32",
                sections.get(index).copied().unwrap_or_default()
            ))
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{GgufArray, GgufKeyValue, GgufString, GgufValue};
    use crate::qwen4::{
        mhc_collapse_cpu, mhc_post_scatter_cpu, mhc_pre_mix_cpu, mhc_sinkhorn_cpu,
        ple_batch_bucket_indices, qsa_compress_block_keys_cpu, qsa_select_blocks_cpu,
        qsa_sparse_attention_cpu,
    };
    #[cfg(target_os = "linux")]
    use crate::runtime::{
        allocate_hybrid_shared_cache_tensors, HybridDecodeBatchLayout, LogitsProbeInput,
    };
    use crate::session::{LlamaSession, LlamaSessionConfig};
    use crate::slots::MOE_COLUMN_BUDGET;
    use crate::weights::TensorPlacement;
    use crate::DraftVocab;
    use makepad_ai_loader::quant::{
        dequantize_q4_k, dequantize_q8_0, f32_to_f16, quantize_f32_to_q8_0,
    };
    use makepad_ai_loader::quant_iq::dequantize_iq4_xs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "makepad-qwen4-test-{}-{}-{id}",
                tag,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next_u32(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }

        fn sym(&mut self, scale: f32) -> f32 {
            let u = (self.next_u32() % 200_001) as f32 / 100_000.0 - 1.0;
            u * scale
        }

        fn vec(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.sym(scale)).collect()
        }
    }

    fn f32_bytes(values: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(values.len() * 4);
        for &v in values {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// Encode `[rows, cols]` (`cols % 256 == 0`) as valid GGUF `Q4_K` super-blocks.
    fn encode_q4_k_matrix(rng: &mut Rng, rows: usize, cols: usize, scale: f32) -> Vec<u8> {
        assert_eq!(cols % 256, 0);
        let n_blocks = rows * (cols / 256);
        let mut out = vec![0u8; n_blocks * 144];
        let d_val = scale / 24.0;
        let d_bits = f32_to_f16(d_val).to_le_bytes();
        // Zero-mean symmetric min (`dmin = 7.5 * d`, `mn = sc`) so `d*sc*q - dmin*mn = d*sc*(q - 7.5)`.
        let dmin_bits = f32_to_f16(d_val * 7.5).to_le_bytes();
        for b in 0..n_blocks {
            let blk = &mut out[b * 144..(b + 1) * 144];
            blk[0..2].copy_from_slice(&d_bits);
            blk[2..4].copy_from_slice(&dmin_bits);
            // 6-bit packed scales & mins in [1..=5] for well-conditioned zero-mean weights.
            for j in 0..8 {
                let sc = 1u8 + (rng.next_u32() % 5) as u8;
                let mn = sc;
                if j < 4 {
                    blk[4 + j] = sc & 63;
                    blk[8 + j] = mn & 63;
                } else {
                    blk[12 + (j - 4)] = (sc & 0x0F) | ((mn & 0x0F) << 4);
                }
            }
            for q in &mut blk[16..144] {
                *q = rng.next_u32() as u8;
            }
        }
        out
    }

    /// Encode `[rows, cols]` (`cols % 256 == 0`) as valid GGUF `IQ4_XS` super-blocks.
    fn encode_iq4_xs_matrix(rng: &mut Rng, rows: usize, cols: usize, scale: f32) -> Vec<u8> {
        assert_eq!(cols % 256, 0);
        let n_blocks = rows * (cols / 256);
        let mut out = vec![0u8; n_blocks * 136];
        let d_bits = f32_to_f16(scale / 128.0).to_le_bytes();
        for b in 0..n_blocks {
            let blk = &mut out[b * 136..(b + 1) * 136];
            blk[0..2].copy_from_slice(&d_bits);
            let mut scales_h = 0u16;
            let mut scales_l = [0u8; 4];
            for ib in 0..8usize {
                // ls in {31, 32} so (2*(ls - 32) + 1) in {-1, +1} -> zero-mean weights in [-scale, +scale].
                let choices = [31u16, 32];
                let ls = choices[(rng.next_u32() as usize) % choices.len()];
                scales_l[ib / 2] |= ((ls & 0x0F) as u8) << (4 * (ib % 2));
                scales_h |= ((ls >> 4) & 3) << (2 * ib);
            }
            blk[2..4].copy_from_slice(&scales_h.to_le_bytes());
            blk[4..8].copy_from_slice(&scales_l);
            for q in &mut blk[8..136] {
                *q = rng.next_u32() as u8;
            }
        }
        out
    }

    fn encode_weight_matrix(
        rng: &mut Rng,
        ty: TensorType,
        rows: usize,
        cols: usize,
        scale: f32,
    ) -> Vec<u8> {
        match ty {
            TensorType::F32 => f32_bytes(&rng.vec(rows * cols, scale)),
            TensorType::Q8_0 => quantize_f32_to_q8_0(&rng.vec(rows * cols, scale)),
            TensorType::Q4K => encode_q4_k_matrix(rng, rows, cols, scale),
            TensorType::IQ4Xs => encode_iq4_xs_matrix(rng, rows, cols, scale),
            other => panic!("unsupported test fixture quant type {other:?}"),
        }
    }

    fn dequantize_tensor_to_f32(ty: TensorType, bytes: &[u8], nelements: usize) -> Vec<f32> {
        match ty {
            TensorType::F32 => bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
                .collect(),
            TensorType::F16 => bytes
                .chunks_exact(2)
                .map(|c| makepad_ai_loader::quant::f16_to_f32(u16::from_le_bytes(c.try_into().unwrap())))
                .collect(),
            TensorType::Q8_0 => {
                let mut out = vec![0.0f32; nelements];
                for (i, blk) in bytes.chunks_exact(34).enumerate() {
                    dequantize_q8_0(blk, &mut out[i * 32..(i + 1) * 32]);
                }
                out
            }
            TensorType::Q4K => {
                let mut out = vec![0.0f32; nelements];
                for (i, blk) in bytes.chunks_exact(144).enumerate() {
                    dequantize_q4_k(blk, &mut out[i * 256..(i + 1) * 256]);
                }
                out
            }
            TensorType::IQ4Xs => {
                let mut out = vec![0.0f32; nelements];
                for (i, blk) in bytes.chunks_exact(136).enumerate() {
                    dequantize_iq4_xs(blk, &mut out[i * 256..(i + 1) * 256]);
                }
                out
            }
            other => panic!("unsupported dequantize test type {other:?}"),
        }
    }

    fn write_gguf_string(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    fn write_gguf_kv(buf: &mut Vec<u8>, kv: &GgufKeyValue) {
        write_gguf_string(buf, &kv.key);
        match &kv.value {
            GgufValue::Uint16(v) => {
                buf.extend_from_slice(&2u32.to_le_bytes());
                buf.extend_from_slice(&v.to_le_bytes());
            }
            GgufValue::Uint32(v) => {
                buf.extend_from_slice(&4u32.to_le_bytes());
                buf.extend_from_slice(&v.to_le_bytes());
            }
            GgufValue::Int32(v) => {
                buf.extend_from_slice(&5u32.to_le_bytes());
                buf.extend_from_slice(&v.to_le_bytes());
            }
            GgufValue::Float32(v) => {
                buf.extend_from_slice(&6u32.to_le_bytes());
                buf.extend_from_slice(&v.to_le_bytes());
            }
            GgufValue::Bool(v) => {
                buf.extend_from_slice(&7u32.to_le_bytes());
                buf.push(u8::from(*v));
            }
            GgufValue::String(s) => {
                buf.extend_from_slice(&8u32.to_le_bytes());
                buf.extend_from_slice(&(s.as_bytes().len() as u64).to_le_bytes());
                buf.extend_from_slice(s.as_bytes());
            }
            GgufValue::Array(GgufArray::Uint32(vals)) => {
                buf.extend_from_slice(&9u32.to_le_bytes());
                buf.extend_from_slice(&4u32.to_le_bytes());
                buf.extend_from_slice(&(vals.len() as u64).to_le_bytes());
                for &v in vals {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            GgufValue::Array(GgufArray::Float32(vals)) => {
                buf.extend_from_slice(&9u32.to_le_bytes());
                buf.extend_from_slice(&6u32.to_le_bytes());
                buf.extend_from_slice(&(vals.len() as u64).to_le_bytes());
                for &v in vals {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            GgufValue::Array(GgufArray::Int32(vals)) => {
                buf.extend_from_slice(&9u32.to_le_bytes());
                buf.extend_from_slice(&5u32.to_le_bytes());
                buf.extend_from_slice(&(vals.len() as u64).to_le_bytes());
                for &v in vals {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            GgufValue::Array(GgufArray::String(vals)) => {
                buf.extend_from_slice(&9u32.to_le_bytes());
                buf.extend_from_slice(&8u32.to_le_bytes());
                buf.extend_from_slice(&(vals.len() as u64).to_le_bytes());
                for s in vals {
                    buf.extend_from_slice(&(s.as_bytes().len() as u64).to_le_bytes());
                    buf.extend_from_slice(s.as_bytes());
                }
            }
            other => panic!("unsupported GGUF KV test type {other:?}"),
        }
    }

    fn write_gguf_shard(
        path: &Path,
        kvs: &[GgufKeyValue],
        tensors: &[(String, Vec<u64>, TensorType, Vec<u8>)],
    ) {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&(tensors.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for kv in kvs {
            write_gguf_kv(&mut buf, kv);
        }
        let mut rel_offset = 0u64;
        for (name, dims, ty, payload) in tensors {
            write_gguf_string(&mut buf, name);
            buf.extend_from_slice(&(dims.len() as u32).to_le_bytes());
            for &d in dims {
                buf.extend_from_slice(&d.to_le_bytes());
            }
            buf.extend_from_slice(&(*ty as u32).to_le_bytes());
            buf.extend_from_slice(&rel_offset.to_le_bytes());
            let padded = payload.len().next_multiple_of(32) as u64;
            rel_offset += padded;
        }
        while buf.len() % 32 != 0 {
            buf.push(0);
        }
        for (_, _, _, payload) in tensors {
            buf.extend_from_slice(payload);
            while buf.len() % 32 != 0 {
                buf.push(0);
            }
        }
        std::fs::write(path, &buf).expect("write synthetic gguf shard");
    }

    struct Qwen4FixtureSpec<'a> {
        arch: &'a str,
        weight_type: TensorType,
        ple_type: TensorType,
        qsa_dense_threshold: u32,
        include_mtp: bool,
        include_draft_vocab: bool,
        seed: u64,
    }

    struct BuiltQwen4Fixture {
        _dir: TempDir,
        shard0: PathBuf,
        shard1: PathBuf,
        ple_bytes: usize,
        /// Dequantized f32 tensor payloads by name for exact CPU reference parity.
        f32_weights: BTreeMap<String, Vec<f32>>,
        vocab_size: usize,
        d_model: usize,
        n_layers: usize,
        n_heads: usize,
        n_kv_heads: usize,
        d_head: usize,
        ssm_conv_kernel: usize,
        ssm_state_size: usize,
        ssm_group_count: usize,
        ssm_time_step_rank: usize,
        n_experts: usize,
        top_k: usize,
        d_ff: usize,
        mhc_streams: usize,
        mhc_sinkhorn_iters: usize,
        ple_dim: usize,
        ple_buckets: usize,
        ple_ngram_order: usize,
        ple_hashes_per_ngram: usize,
        ple_inject_layer: usize,
        rms_eps: f32,
        rope_freq_base: f32,
    }

    fn build_synthetic_qwen4_fixture(tag: &str, spec: Qwen4FixtureSpec<'_>) -> BuiltQwen4Fixture {
        let dir = TempDir::new(tag);
        let shard0 = dir.0.join("qwen4-00001-of-00002.gguf");
        let shard1 = dir.0.join("qwen4-00002-of-00002.gguf");

        let d_model = 256usize;
        let vocab_size = 64usize;
        let n_main_layers = 4usize; // 3 Gated DeltaNet + 1 QSA
        let total_blocks = if spec.include_mtp {
            n_main_layers + 1
        } else {
            n_main_layers
        };
        let n_heads = 4usize;
        let n_kv_heads = 2usize;
        let d_head = 128usize;
        let ssm_conv_kernel = 4usize;
        let ssm_state_size = 64usize;
        let ssm_group_count = 2usize;
        let ssm_time_step_rank = 4usize;
        let ssm_inner_size = ssm_state_size * ssm_time_step_rank; // 256
        let qkv_dim = ssm_inner_size + 2 * ssm_group_count * ssm_state_size; // 512
        let n_experts = 8usize;
        let top_k = 2usize;
        let d_ff = 256usize;
        let mhc_streams = 4usize;
        let mhc_sinkhorn_iters = 20usize;
        let ple_dim = 256usize;
        let ple_buckets = 256usize;
        let ple_ngram_order = 3usize;
        let ple_hashes_per_ngram = 2usize;
        let ple_inject_layer = 2usize;
        let rms_eps = 1e-6f32;
        let rope_freq_base = 10_000.0f32;
        let rope_sections = [11usize, 11, 10, 0];

        let mut rng = Rng(spec.seed);
        let mut f32_weights: BTreeMap<String, Vec<f32>> = BTreeMap::new();
        let mut shard0_tensors: Vec<(String, Vec<u64>, TensorType, Vec<u8>)> = Vec::new();
        let mut shard1_tensors: Vec<(String, Vec<u64>, TensorType, Vec<u8>)> = Vec::new();

        let mut push_tensor = |target: &mut Vec<(String, Vec<u64>, TensorType, Vec<u8>)>,
                               name: String,
                               dims: Vec<u64>,
                               ty: TensorType,
                               bytes: Vec<u8>| {
            let nelements: usize = dims.iter().map(|&d| d as usize).product();
            let deq = dequantize_tensor_to_f32(ty, &bytes, nelements);
            f32_weights.insert(name.clone(), deq);
            target.push((name, dims, ty, bytes));
        };

        let wt = spec.weight_type;
        let w_scale = 0.08f32;

        // Globals in shard 0 (real IQ4_XS GGUFs keep token_embd at Q8_0/Q6_K while all
        // layer weights, MoE experts, output head, and HostMmap PLE table use IQ4_XS).
        let emb_ty = if wt == TensorType::IQ4Xs {
            TensorType::Q8_0
        } else {
            wt
        };
        push_tensor(
            &mut shard0_tensors,
            "token_embd.weight".to_owned(),
            vec![d_model as u64, vocab_size as u64],
            emb_ty,
            encode_weight_matrix(&mut rng, emb_ty, vocab_size, d_model, 0.25),
        );
        push_tensor(
            &mut shard0_tensors,
            "output_norm.weight".to_owned(),
            vec![d_model as u64],
            TensorType::F32,
            f32_bytes(&(0..d_model).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
        );
        push_tensor(
            &mut shard0_tensors,
            "output.weight".to_owned(),
            vec![d_model as u64, vocab_size as u64],
            wt,
            encode_weight_matrix(&mut rng, wt, vocab_size, d_model, w_scale),
        );

        // PLE projection / gate / norm in shard 0; large PLE n-gram table isolated in shard 1!
        let ple_table_bytes =
            encode_weight_matrix(&mut rng, spec.ple_type, ple_buckets, ple_dim, 0.2);
        let ple_bytes = ple_table_bytes.len();
        push_tensor(
            &mut shard1_tensors,
            "ple_ngram_embd.weight".to_owned(),
            vec![ple_dim as u64, ple_buckets as u64],
            spec.ple_type,
            ple_table_bytes,
        );
        push_tensor(
            &mut shard0_tensors,
            "ple_proj.weight".to_owned(),
            vec![ple_dim as u64, d_model as u64],
            wt,
            encode_weight_matrix(&mut rng, wt, d_model, ple_dim, w_scale),
        );
        push_tensor(
            &mut shard0_tensors,
            "ple_gate.weight".to_owned(),
            vec![d_model as u64, d_model as u64],
            wt,
            encode_weight_matrix(&mut rng, wt, d_model, d_model, w_scale),
        );
        push_tensor(
            &mut shard0_tensors,
            "ple_norm.weight".to_owned(),
            vec![d_model as u64],
            TensorType::F32,
            f32_bytes(&(0..d_model).map(|_| 1.0 + rng.sym(0.05)).collect::<Vec<_>>()),
        );

        for layer in 0..total_blocks {
            let p = |suffix: &str| format!("blk.{layer}.{suffix}");
            push_tensor(
                &mut shard0_tensors,
                p("attn_norm.weight"),
                vec![d_model as u64],
                TensorType::F32,
                f32_bytes(&(0..d_model).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
            );
            push_tensor(
                &mut shard0_tensors,
                p("post_attention_norm.weight"),
                vec![d_model as u64],
                TensorType::F32,
                f32_bytes(&(0..d_model).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
            );

            // mHC 4-stream weights for both sublayers on main layers.
            if layer < n_main_layers {
                let dyn_out = 2 * mhc_streams + mhc_streams * mhc_streams; // 24
                let dyn_in = mhc_streams * d_model; // 1024
                for sub in ["attn", "ffn"] {
                    push_tensor(
                        &mut shard0_tensors,
                        p(&format!("mhc_{sub}_h_pre.weight")),
                        vec![mhc_streams as u64],
                        TensorType::F32,
                        f32_bytes(&rng.vec(mhc_streams, 0.3)),
                    );
                    push_tensor(
                        &mut shard0_tensors,
                        p(&format!("mhc_{sub}_h_post.weight")),
                        vec![mhc_streams as u64],
                        TensorType::F32,
                        f32_bytes(&rng.vec(mhc_streams, 0.3)),
                    );
                    let mut h_res_bias = rng.vec(mhc_streams * mhc_streams, 0.25);
                    for i in 0..mhc_streams {
                        h_res_bias[i * mhc_streams + i] += 0.8;
                    }
                    push_tensor(
                        &mut shard0_tensors,
                        p(&format!("mhc_{sub}_h_res.weight")),
                        vec![(mhc_streams * mhc_streams) as u64],
                        TensorType::F32,
                        f32_bytes(&h_res_bias),
                    );
                    push_tensor(
                        &mut shard0_tensors,
                        p(&format!("mhc_{sub}_dyn_proj.weight")),
                        vec![dyn_in as u64, dyn_out as u64],
                        TensorType::F32,
                        f32_bytes(&rng.vec(dyn_out * dyn_in, 0.02)),
                    );
                }
            }

            let is_qsa = layer == 3 || layer == n_main_layers;
            if is_qsa {
                // QSA attention (interleaved Q+gate: 2 * n_heads * d_head).
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_q.weight"),
                    vec![d_model as u64, (2 * n_heads * d_head) as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, 2 * n_heads * d_head, d_model, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_k.weight"),
                    vec![d_model as u64, (n_kv_heads * d_head) as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, n_kv_heads * d_head, d_model, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_v.weight"),
                    vec![d_model as u64, (n_kv_heads * d_head) as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, n_kv_heads * d_head, d_model, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_output.weight"),
                    vec![(n_heads * d_head) as u64, d_model as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, d_model, n_heads * d_head, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_q_norm.weight"),
                    vec![d_head as u64],
                    TensorType::F32,
                    f32_bytes(&(0..d_head).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_k_norm.weight"),
                    vec![d_head as u64],
                    TensorType::F32,
                    f32_bytes(&(0..d_head).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
                );
            } else {
                // Gated DeltaNet recurrent layer.
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_qkv.weight"),
                    vec![d_model as u64, qkv_dim as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, qkv_dim, d_model, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("attn_gate.weight"),
                    vec![d_model as u64, ssm_inner_size as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, ssm_inner_size, d_model, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_conv1d.weight"),
                    vec![ssm_conv_kernel as u64, qkv_dim as u64],
                    TensorType::F32,
                    f32_bytes(&rng.vec(qkv_dim * ssm_conv_kernel, 0.25)),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_dt.bias"),
                    vec![ssm_time_step_rank as u64],
                    TensorType::F32,
                    f32_bytes(&rng.vec(ssm_time_step_rank, 0.3)),
                );
                // Negative decay rates so exp(softplus(alpha+dt)*a) is in (0, 1).
                let ssm_a: Vec<f32> = (0..ssm_time_step_rank)
                    .map(|_| -(0.2 + rng.sym(0.1).abs()))
                    .collect();
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_a"),
                    vec![ssm_time_step_rank as u64],
                    TensorType::F32,
                    f32_bytes(&ssm_a),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_beta.weight"),
                    vec![d_model as u64, ssm_time_step_rank as u64],
                    TensorType::F32,
                    f32_bytes(&rng.vec(ssm_time_step_rank * d_model, 0.05)),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_alpha.weight"),
                    vec![d_model as u64, ssm_time_step_rank as u64],
                    TensorType::F32,
                    f32_bytes(&rng.vec(ssm_time_step_rank * d_model, 0.05)),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_norm.weight"),
                    vec![ssm_state_size as u64],
                    TensorType::F32,
                    f32_bytes(
                        &(0..ssm_state_size)
                            .map(|_| 1.0 + rng.sym(0.1))
                            .collect::<Vec<_>>(),
                    ),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("ssm_out.weight"),
                    vec![ssm_inner_size as u64, d_model as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, d_model, ssm_inner_size, w_scale),
                );
            }

            // MoE FFN (8 routed experts top-2 + shared expert + shared gate).
            push_tensor(
                &mut shard0_tensors,
                p("ffn_gate_inp.weight"),
                vec![d_model as u64, n_experts as u64],
                TensorType::F32,
                f32_bytes(&rng.vec(n_experts * d_model, 0.25)),
            );
            push_tensor(
                &mut shard0_tensors,
                p("ffn_gate_up_exps.weight"),
                vec![d_model as u64, (2 * d_ff) as u64, n_experts as u64],
                wt,
                encode_weight_matrix(&mut rng, wt, n_experts * 2 * d_ff, d_model, w_scale),
            );
            push_tensor(
                &mut shard0_tensors,
                p("ffn_down_exps.weight"),
                vec![d_ff as u64, d_model as u64, n_experts as u64],
                wt,
                encode_weight_matrix(&mut rng, wt, n_experts * d_model, d_ff, w_scale),
            );
            push_tensor(
                &mut shard0_tensors,
                p("ffn_gate_inp_shexp.weight"),
                vec![d_model as u64],
                TensorType::F32,
                f32_bytes(&rng.vec(d_model, 0.08)),
            );
            push_tensor(
                &mut shard0_tensors,
                p("ffn_gate_shexp.weight"),
                vec![d_model as u64, d_ff as u64],
                wt,
                encode_weight_matrix(&mut rng, wt, d_ff, d_model, w_scale),
            );
            push_tensor(
                &mut shard0_tensors,
                p("ffn_up_shexp.weight"),
                vec![d_model as u64, d_ff as u64],
                wt,
                encode_weight_matrix(&mut rng, wt, d_ff, d_model, w_scale),
            );
            push_tensor(
                &mut shard0_tensors,
                p("ffn_down_shexp.weight"),
                vec![d_ff as u64, d_model as u64],
                wt,
                encode_weight_matrix(&mut rng, wt, d_model, d_ff, w_scale),
            );

            if layer == n_main_layers {
                push_tensor(
                    &mut shard0_tensors,
                    p("nextn.enorm.weight"),
                    vec![d_model as u64],
                    TensorType::F32,
                    f32_bytes(&(0..d_model).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("nextn.hnorm.weight"),
                    vec![d_model as u64],
                    TensorType::F32,
                    f32_bytes(&(0..d_model).map(|_| 1.0 + rng.sym(0.1)).collect::<Vec<_>>()),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("nextn.eh_proj.weight"),
                    vec![(2 * d_model) as u64, d_model as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, d_model, 2 * d_model, w_scale),
                );
                push_tensor(
                    &mut shard0_tensors,
                    p("nextn.shared_head_head.weight"),
                    vec![d_model as u64, vocab_size as u64],
                    wt,
                    encode_weight_matrix(&mut rng, wt, vocab_size, d_model, w_scale),
                );
            }
        }

        let total_tensors = (shard0_tensors.len() + shard1_tensors.len()) as u32;
        let arch = spec.arch;
        let k = |suffix: &str| format!("{arch}.{suffix}");
        let mut tokens: Vec<GgufString> = (0..vocab_size)
            .map(|i| {
                let text = match i {
                    0 => "<|pad|>".to_owned(),
                    1 => "<|bos|>".to_owned(),
                    2 => "<|endoftext|>".to_owned(),
                    3 => "<|image_pad|>".to_owned(),
                    4 => "<|video_pad|>".to_owned(),
                    _ => format!("tok{i}"),
                };
                GgufString::new(text.into_bytes())
            })
            .collect();
        let scores = vec![0.0f32; vocab_size];
        let token_types = vec![1i32; vocab_size];
        let _ = &mut tokens;

        let mut kvs0 = vec![
            GgufKeyValue {
                key: "general.architecture".to_owned(),
                value: GgufValue::String(GgufString::new(arch.as_bytes().to_vec())),
            },
            GgufKeyValue {
                key: "split.no".to_owned(),
                value: GgufValue::Uint16(0),
            },
            GgufKeyValue {
                key: "split.count".to_owned(),
                value: GgufValue::Uint16(2),
            },
            GgufKeyValue {
                key: "split.tensors.count".to_owned(),
                value: GgufValue::Int32(total_tensors as i32),
            },
            GgufKeyValue {
                key: k("block_count"),
                value: GgufValue::Uint32(total_blocks as u32),
            },
            GgufKeyValue {
                key: k("context_length"),
                value: GgufValue::Uint32(512),
            },
            GgufKeyValue {
                key: k("embedding_length"),
                value: GgufValue::Uint32(d_model as u32),
            },
            GgufKeyValue {
                key: k("attention.head_count"),
                value: GgufValue::Uint32(n_heads as u32),
            },
            GgufKeyValue {
                key: k("attention.head_count_kv"),
                value: GgufValue::Uint32(n_kv_heads as u32),
            },
            GgufKeyValue {
                key: k("attention.key_length"),
                value: GgufValue::Uint32(d_head as u32),
            },
            GgufKeyValue {
                key: k("attention.value_length"),
                value: GgufValue::Uint32(d_head as u32),
            },
            GgufKeyValue {
                key: k("attention.layer_norm_rms_epsilon"),
                value: GgufValue::Float32(rms_eps),
            },
            GgufKeyValue {
                key: k("rope.dimension_count"),
                value: GgufValue::Uint32(64),
            },
            GgufKeyValue {
                key: k("rope.freq_base"),
                value: GgufValue::Float32(rope_freq_base),
            },
            GgufKeyValue {
                key: k("rope.dimension_sections"),
                value: GgufValue::Array(GgufArray::Uint32(
                    rope_sections.iter().map(|&v| v as u32).collect(),
                )),
            },
            GgufKeyValue {
                key: k("ssm.conv_kernel"),
                value: GgufValue::Uint32(ssm_conv_kernel as u32),
            },
            GgufKeyValue {
                key: k("ssm.state_size"),
                value: GgufValue::Uint32(ssm_state_size as u32),
            },
            GgufKeyValue {
                key: k("ssm.group_count"),
                value: GgufValue::Uint32(ssm_group_count as u32),
            },
            GgufKeyValue {
                key: k("ssm.time_step_rank"),
                value: GgufValue::Uint32(ssm_time_step_rank as u32),
            },
            GgufKeyValue {
                key: k("ssm.inner_size"),
                value: GgufValue::Uint32(ssm_inner_size as u32),
            },
            GgufKeyValue {
                key: k("full_attention_interval"),
                value: GgufValue::Uint32(4),
            },
            GgufKeyValue {
                key: k("expert_count"),
                value: GgufValue::Uint32(n_experts as u32),
            },
            GgufKeyValue {
                key: k("expert_used_count"),
                value: GgufValue::Uint32(top_k as u32),
            },
            GgufKeyValue {
                key: k("expert_feed_forward_length"),
                value: GgufValue::Uint32(d_ff as u32),
            },
            GgufKeyValue {
                key: k("expert_shared_feed_forward_length"),
                value: GgufValue::Uint32(d_ff as u32),
            },
            GgufKeyValue {
                key: k("mhc.streams"),
                value: GgufValue::Uint32(mhc_streams as u32),
            },
            GgufKeyValue {
                key: k("mhc.sinkhorn_iters"),
                value: GgufValue::Uint32(mhc_sinkhorn_iters as u32),
            },
            GgufKeyValue {
                key: k("qsa.block_size"),
                value: GgufValue::Uint32(4),
            },
            GgufKeyValue {
                key: k("qsa.top_blocks"),
                value: GgufValue::Uint32(16),
            },
            GgufKeyValue {
                key: k("qsa.sink_blocks"),
                value: GgufValue::Uint32(2),
            },
            GgufKeyValue {
                key: k("qsa.local_window"),
                value: GgufValue::Uint32(16),
            },
            GgufKeyValue {
                key: k("qsa.dense_threshold"),
                value: GgufValue::Uint32(spec.qsa_dense_threshold),
            },
            GgufKeyValue {
                key: k("ple.dim"),
                value: GgufValue::Uint32(ple_dim as u32),
            },
            GgufKeyValue {
                key: k("ple.ngram_buckets"),
                value: GgufValue::Uint32(ple_buckets as u32),
            },
            GgufKeyValue {
                key: k("ple.ngram_order"),
                value: GgufValue::Uint32(ple_ngram_order as u32),
            },
            GgufKeyValue {
                key: k("ple.hashes_per_ngram"),
                value: GgufValue::Uint32(ple_hashes_per_ngram as u32),
            },
            GgufKeyValue {
                key: k("ple.inject_layer"),
                value: GgufValue::Uint32(ple_inject_layer as u32),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.model".to_owned(),
                value: GgufValue::String(GgufString::new(b"gpt2".to_vec())),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.tokens".to_owned(),
                value: GgufValue::Array(GgufArray::String(tokens)),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.scores".to_owned(),
                value: GgufValue::Array(GgufArray::Float32(scores)),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.token_type".to_owned(),
                value: GgufValue::Array(GgufArray::Int32(token_types)),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.bos_token_id".to_owned(),
                value: GgufValue::Uint32(1),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.eos_token_id".to_owned(),
                value: GgufValue::Uint32(2),
            },
            GgufKeyValue {
                key: "tokenizer.ggml.padding_token_id".to_owned(),
                value: GgufValue::Uint32(0),
            },
        ];
        if spec.include_mtp {
            kvs0.push(GgufKeyValue {
                key: k("nextn_predict_layers"),
                value: GgufValue::Uint32(1),
            });
        }

        let kvs1 = vec![
            GgufKeyValue {
                key: "split.no".to_owned(),
                value: GgufValue::Uint16(1),
            },
            GgufKeyValue {
                key: "split.count".to_owned(),
                value: GgufValue::Uint16(2),
            },
            GgufKeyValue {
                key: "split.tensors.count".to_owned(),
                value: GgufValue::Int32(total_tensors as i32),
            },
        ];

        write_gguf_shard(&shard0, &kvs0, &shard0_tensors);
        write_gguf_shard(&shard1, &kvs1, &shard1_tensors);

        if spec.include_draft_vocab {
            // Write a valid `.draftvocab` sidecar mapping 16 of 64 tokens.
            let ids: Vec<i32> = (0..16i32).map(|i| 5 + i * 3).collect();
            let sidecar_path = DraftVocab::sidecar_path(&shard0);
            let dv = DraftVocab {
                vocab_size: vocab_size as u32,
                coverage_permille: 950,
                corpus_tokens: 1000,
                ids,
            };
            std::fs::write(&sidecar_path, dv.to_bytes()).expect("write .draftvocab sidecar");
        }

        BuiltQwen4Fixture {
            _dir: dir,
            shard0,
            shard1,
            ple_bytes,
            f32_weights,
            vocab_size,
            d_model,
            n_layers: n_main_layers,
            n_heads,
            n_kv_heads,
            d_head,
            ssm_conv_kernel,
            ssm_state_size,
            ssm_group_count,
            ssm_time_step_rank,
            n_experts,
            top_k,
            d_ff,
            mhc_streams,
            mhc_sinkhorn_iters,
            ple_dim,
            ple_buckets,
            ple_ngram_order,
            ple_hashes_per_ngram,
            ple_inject_layer,
            rms_eps,
            rope_freq_base,
        }
    }

    fn rms_norm_mul_cpu(x: &[f32], w: &[f32], eps: f32) -> Vec<f32> {
        let d = w.len();
        let mean_sq: f32 = x.iter().map(|&v| v * v).sum::<f32>() / d as f32;
        let inv = 1.0 / (mean_sq + eps).sqrt();
        x.iter().zip(w).map(|(&a, &b)| a * inv * b).collect()
    }

    fn matvec_cpu(w: &[f32], x: &[f32], rows: usize, cols: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; rows];
        for r in 0..rows {
            let row = &w[r * cols..(r + 1) * cols];
            out[r] = row.iter().zip(x).map(|(&a, &b)| a * b).sum();
        }
        out
    }

    fn silu_f32(x: f32) -> f32 {
        x / (1.0 + (-x).exp())
    }

    fn sigmoid_f32(x: f32) -> f32 {
        1.0 / (1.0 + (-x).exp())
    }

    fn softplus_f32(x: f32) -> f32 {
        if x > 20.0 {
            x
        } else {
            (1.0 + x.exp()).ln()
        }
    }

    fn imrope_cpu(vec: &mut [f32], pos: i32, n_dims: usize, freq_base: f32) {
        let half = n_dims / 2;
        for ic in 0..half {
            let i0 = 2 * ic;
            let theta = (pos as f32) * freq_base.powf(-(i0 as f32) / (n_dims as f32));
            let c = theta.cos();
            let s = theta.sin();
            let x0 = vec[ic];
            let x1 = vec[ic + half];
            vec[ic] = x0 * c - x1 * s;
            vec[ic + half] = x0 * s + x1 * c;
        }
    }

    /// Exact pure-Rust CPU reference forward pass matching the Qwen4 hybrid graph
    /// (3× Gated DeltaNet + 1× QSA + mHC 4-stream + n-gram PLE + 8-expert top-2 MoE).
    fn qwen4_forward_cpu(fx: &BuiltQwen4Fixture, tokens: &[i32]) -> Vec<f32> {
        let d = fx.d_model;
        let n_tok = tokens.len();
        let n_s = fx.mhc_streams;
        let qkv_dim = fx.ssm_state_size * fx.ssm_time_step_rank
            + 2 * fx.ssm_group_count * fx.ssm_state_size;
        let conv_prefix = fx.ssm_conv_kernel - 1;

        let w = |name: &str| fx.f32_weights.get(name).unwrap_or_else(|| panic!("missing {name}"));

        // 1. Token embeddings -> initial 4-stream tensor `[n_tok, n_s, d]`.
        let tok_emb = w("token_embd.weight");
        let mut streams = vec![0.0f32; n_tok * n_s * d];
        for (t, &tid) in tokens.iter().enumerate() {
            let row = &tok_emb[tid as usize * d..(tid as usize + 1) * d];
            for s in 0..n_s {
                streams[(t * n_s + s) * d..(t * n_s + s + 1) * d].copy_from_slice(row);
            }
        }

        // 2. N-gram PLE host gather + mean `[n_tok, ple_dim]`.
        let ple_indices = ple_batch_bucket_indices(
            &[],
            tokens,
            fx.ple_ngram_order as u32,
            fx.ple_hashes_per_ngram as u32,
            fx.ple_buckets,
        );
        let k_hashes = fx.ple_ngram_order * fx.ple_hashes_per_ngram;
        let ple_table = w("ple_ngram_embd.weight");
        let mut ple_vecs = vec![0.0f32; n_tok * fx.ple_dim];
        for t in 0..n_tok {
            let dst = &mut ple_vecs[t * fx.ple_dim..(t + 1) * fx.ple_dim];
            for h in 0..k_hashes {
                let row_idx = ple_indices[t * k_hashes + h];
                let row = &ple_table[row_idx * fx.ple_dim..(row_idx + 1) * fx.ple_dim];
                for c in 0..fx.ple_dim {
                    dst[c] += row[c];
                }
            }
            for v in dst.iter_mut() {
                *v /= k_hashes as f32;
            }
        }

        let compute_mhc = |layer: usize, sub: &str, cur_streams: &[f32]| -> (Vec<f32>, Vec<f32>, Vec<f32>) {
            let b_pre = w(&format!("blk.{layer}.mhc_{sub}_h_pre.weight"));
            let b_post = w(&format!("blk.{layer}.mhc_{sub}_h_post.weight"));
            let b_res = w(&format!("blk.{layer}.mhc_{sub}_h_res.weight"));
            let dyn_w = w(&format!("blk.{layer}.mhc_{sub}_dyn_proj.weight"));
            let dyn_out = 2 * n_s + n_s * n_s;
            let mut h_pre = vec![0.0f32; n_tok * n_s];
            let mut h_post = vec![0.0f32; n_tok * n_s];
            let mut res_logits = vec![0.0f32; n_tok * n_s * n_s];
            for t in 0..n_tok {
                let cat = &cur_streams[t * n_s * d..(t + 1) * n_s * d];
                let dvec = matvec_cpu(dyn_w, cat, dyn_out, n_s * d);
                for i in 0..n_s {
                    h_pre[t * n_s + i] = sigmoid_f32(dvec[i] + b_pre[i]);
                    h_post[t * n_s + i] = 2.0 * sigmoid_f32(dvec[n_s + i] + b_post[i]);
                }
                for ij in 0..n_s * n_s {
                    res_logits[t * n_s * n_s + ij] = dvec[2 * n_s + ij] + b_res[ij];
                }
            }
            let h_res = mhc_sinkhorn_cpu(&res_logits, n_s, n_tok, fx.mhc_sinkhorn_iters, 1e-6);
            (h_pre, h_post, h_res)
        };

        for layer in 0..fx.n_layers {
            // --- Attention / Recurrent sublayer with mHC ---
            let (h_pre, h_post, h_res) = compute_mhc(layer, "attn", &streams);
            let x_in = mhc_pre_mix_cpu(&streams, &h_pre, d, n_s, n_tok, true);
            let attn_norm_w = w(&format!("blk.{layer}.attn_norm.weight"));
            let mut x_norm = vec![0.0f32; n_tok * d];
            for t in 0..n_tok {
                let nr = rms_norm_mul_cpu(&x_in[t * d..(t + 1) * d], attn_norm_w, fx.rms_eps);
                x_norm[t * d..(t + 1) * d].copy_from_slice(&nr);
            }

            let mut attn_out = vec![0.0f32; n_tok * d];
            if layer == 3 {
                // QSA attention layer (interleaved Q + gate, IMROPE, causal attention).
                let wq = w(&format!("blk.{layer}.attn_q.weight"));
                let wk = w(&format!("blk.{layer}.attn_k.weight"));
                let wv = w(&format!("blk.{layer}.attn_v.weight"));
                let wo = w(&format!("blk.{layer}.attn_output.weight"));
                let qn = w(&format!("blk.{layer}.attn_q_norm.weight"));
                let kn = w(&format!("blk.{layer}.attn_k_norm.weight"));
                let mut q_all = vec![0.0f32; n_tok * fx.n_heads * fx.d_head];
                let mut g_all = vec![0.0f32; n_tok * fx.n_heads * fx.d_head];
                let mut k_all = vec![0.0f32; n_tok * fx.n_kv_heads * fx.d_head];
                let mut v_all = vec![0.0f32; n_tok * fx.n_kv_heads * fx.d_head];
                for t in 0..n_tok {
                    let xn = &x_norm[t * d..(t + 1) * d];
                    let qf = matvec_cpu(wq, xn, 2 * fx.n_heads * fx.d_head, d);
                    let kf = matvec_cpu(wk, xn, fx.n_kv_heads * fx.d_head, d);
                    let vf = matvec_cpu(wv, xn, fx.n_kv_heads * fx.d_head, d);
                    for h in 0..fx.n_heads {
                        let qh = &qf[(2 * h) * fx.d_head..(2 * h + 1) * fx.d_head];
                        let gh = &qf[(2 * h + 1) * fx.d_head..(2 * h + 2) * fx.d_head];
                        let mut q_normed = rms_norm_mul_cpu(qh, qn, fx.rms_eps);
                        imrope_cpu(&mut q_normed, t as i32, 64, fx.rope_freq_base);
                        q_all[(t * fx.n_heads + h) * fx.d_head..(t * fx.n_heads + h + 1) * fx.d_head]
                            .copy_from_slice(&q_normed);
                        g_all[(t * fx.n_heads + h) * fx.d_head..(t * fx.n_heads + h + 1) * fx.d_head]
                            .copy_from_slice(gh);
                    }
                    for h in 0..fx.n_kv_heads {
                        let kh = &kf[h * fx.d_head..(h + 1) * fx.d_head];
                        let mut k_normed = rms_norm_mul_cpu(kh, kn, fx.rms_eps);
                        imrope_cpu(&mut k_normed, t as i32, 64, fx.rope_freq_base);
                        k_all[(t * fx.n_kv_heads + h) * fx.d_head..(t * fx.n_kv_heads + h + 1) * fx.d_head]
                            .copy_from_slice(&k_normed);
                    }
                    v_all[t * fx.n_kv_heads * fx.d_head..(t + 1) * fx.n_kv_heads * fx.d_head]
                        .copy_from_slice(&vf);
                }
                let q_pos: Vec<i32> = (0..n_tok as i32).collect();
                let all_blocks: Vec<Vec<usize>> = (0..n_tok)
                    .map(|t| (0..=t / 4).collect())
                    .collect();
                let raw_attn = qsa_sparse_attention_cpu(
                    &q_all,
                    &k_all,
                    &v_all,
                    &q_pos,
                    None,
                    &all_blocks,
                    fx.d_head,
                    fx.n_heads,
                    fx.n_kv_heads,
                    n_tok,
                    4,
                    1.0 / (fx.d_head as f32).sqrt(),
                );
                for t in 0..n_tok {
                    let mut gated = vec![0.0f32; fx.n_heads * fx.d_head];
                    for i in 0..fx.n_heads * fx.d_head {
                        let idx = t * fx.n_heads * fx.d_head + i;
                        gated[i] = raw_attn[idx] * sigmoid_f32(g_all[idx]);
                    }
                    let proj = matvec_cpu(wo, &gated, d, fx.n_heads * fx.d_head);
                    attn_out[t * d..(t + 1) * d].copy_from_slice(&proj);
                }
            } else {
                // Gated DeltaNet recurrent layer.
                let wqkv = w(&format!("blk.{layer}.attn_qkv.weight"));
                let wz = w(&format!("blk.{layer}.attn_gate.weight"));
                let conv_w = w(&format!("blk.{layer}.ssm_conv1d.weight"));
                let dt_b = w(&format!("blk.{layer}.ssm_dt.bias"));
                let ssm_a = w(&format!("blk.{layer}.ssm_a"));
                let w_beta = w(&format!("blk.{layer}.ssm_beta.weight"));
                let w_alpha = w(&format!("blk.{layer}.ssm_alpha.weight"));
                let ssm_norm = w(&format!("blk.{layer}.ssm_norm.weight"));
                let ssm_out = w(&format!("blk.{layer}.ssm_out.weight"));
                let sv = fx.ssm_state_size;
                let hv = fx.ssm_time_step_rank;
                let hk = fx.ssm_group_count;
                let d_inner = sv * hv;

                let mut conv_buf = vec![0.0f32; (conv_prefix + n_tok) * qkv_dim];
                let mut z_all = vec![0.0f32; n_tok * d_inner];
                let mut beta_all = vec![0.0f32; n_tok * hv];
                let mut gate_all = vec![0.0f32; n_tok * hv];
                for t in 0..n_tok {
                    let xn = &x_norm[t * d..(t + 1) * d];
                    let qkv = matvec_cpu(wqkv, xn, qkv_dim, d);
                    conv_buf[(conv_prefix + t) * qkv_dim..(conv_prefix + t + 1) * qkv_dim]
                        .copy_from_slice(&qkv);
                    let z = matvec_cpu(wz, xn, d_inner, d);
                    z_all[t * d_inner..(t + 1) * d_inner].copy_from_slice(&z);
                    let beta_raw = matvec_cpu(w_beta, xn, hv, d);
                    let alpha_raw = matvec_cpu(w_alpha, xn, hv, d);
                    for h in 0..hv {
                        beta_all[t * hv + h] = sigmoid_f32(beta_raw[h]);
                        gate_all[t * hv + h] = softplus_f32(alpha_raw[h] + dt_b[h]) * ssm_a[h];
                    }
                }

                let mut state = vec![0.0f32; hv * sv * sv];
                let scale = 1.0 / (sv as f32).sqrt();
                for t in 0..n_tok {
                    let mut conv_out = vec![0.0f32; qkv_dim];
                    for c in 0..qkv_dim {
                        let mut sum = 0.0f32;
                        for k_i in 0..fx.ssm_conv_kernel {
                            sum += conv_buf[(t + k_i) * qkv_dim + c]
                                * conv_w[c * fx.ssm_conv_kernel + k_i];
                        }
                        conv_out[c] = silu_f32(sum);
                    }
                    let qk_width = hk * sv;
                    let mut q_t = conv_out[0..qk_width].to_vec();
                    let mut k_t = conv_out[qk_width..2 * qk_width].to_vec();
                    let v_t = &conv_out[2 * qk_width..2 * qk_width + d_inner];
                    for h in 0..hk {
                        for arr in [&mut q_t, &mut k_t] {
                            let sl = &mut arr[h * sv..(h + 1) * sv];
                            let n2: f32 = sl.iter().map(|&v| v * v).sum();
                            let inv = 1.0 / (n2 + fx.rms_eps).sqrt();
                            for v in sl.iter_mut() {
                                *v *= inv;
                            }
                        }
                    }
                    let mut gdn_y = vec![0.0f32; d_inner];
                    for h in 0..hv {
                        let kh = h % hk;
                        let qh = &q_t[kh * sv..(kh + 1) * sv];
                        let khead = &k_t[kh * sv..(kh + 1) * sv];
                        let vh = &v_t[h * sv..(h + 1) * sv];
                        let decay = gate_all[t * hv + h].exp();
                        let beta = beta_all[t * hv + h];
                        let st = &mut state[h * sv * sv..(h + 1) * sv * sv];
                        for col in 0..sv {
                            let mut dot_k = 0.0f32;
                            for row in 0..sv {
                                dot_k += st[col * sv + row] * khead[row];
                            }
                            dot_k *= decay;
                            let delta = (vh[col] - dot_k) * beta;
                            let mut dot_q = 0.0f32;
                            for row in 0..sv {
                                let ns = st[col * sv + row] * decay + khead[row] * delta;
                                st[col * sv + row] = ns;
                                dot_q += ns * qh[row];
                            }
                            gdn_y[h * sv + col] = dot_q * scale;
                        }
                    }
                    let mut normed_z = vec![0.0f32; d_inner];
                    for h in 0..hv {
                        let nr = rms_norm_mul_cpu(&gdn_y[h * sv..(h + 1) * sv], ssm_norm, fx.rms_eps);
                        for col in 0..sv {
                            normed_z[h * sv + col] = nr[col] * silu_f32(z_all[t * d_inner + h * sv + col]);
                        }
                    }
                    let proj = matvec_cpu(ssm_out, &normed_z, d, d_inner);
                    attn_out[t * d..(t + 1) * d].copy_from_slice(&proj);
                }
            }

            streams = mhc_post_scatter_cpu(&streams, &attn_out, &h_res, &h_post, d, n_s, n_tok, true);

            // --- MoE FFN sublayer with mHC ---
            let (fh_pre, fh_post, fh_res) = compute_mhc(layer, "ffn", &streams);
            let ffn_in = mhc_pre_mix_cpu(&streams, &fh_pre, d, n_s, n_tok, true);
            let ffn_norm_w = w(&format!("blk.{layer}.post_attention_norm.weight"));
            let w_router = w(&format!("blk.{layer}.ffn_gate_inp.weight"));
            let w_gu_exps = w(&format!("blk.{layer}.ffn_gate_up_exps.weight"));
            let w_dn_exps = w(&format!("blk.{layer}.ffn_down_exps.weight"));
            let w_sh_gate_inp = w(&format!("blk.{layer}.ffn_gate_inp_shexp.weight"));
            let w_sh_gate = w(&format!("blk.{layer}.ffn_gate_shexp.weight"));
            let w_sh_up = w(&format!("blk.{layer}.ffn_up_shexp.weight"));
            let w_sh_dn = w(&format!("blk.{layer}.ffn_down_shexp.weight"));

            let mut ffn_out = vec![0.0f32; n_tok * d];
            for t in 0..n_tok {
                let xn = rms_norm_mul_cpu(&ffn_in[t * d..(t + 1) * d], ffn_norm_w, fx.rms_eps);
                let r_logits = matvec_cpu(w_router, &xn, fx.n_experts, d);
                let r_max = r_logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let mut probs: Vec<f32> = r_logits.iter().map(|&v| (v - r_max).exp()).collect();
                let psum: f32 = probs.iter().sum();
                for p in &mut probs {
                    *p /= psum;
                }
                let mut order: Vec<usize> = (0..fx.n_experts).collect();
                order.sort_by(|&a, &b| probs[b].total_cmp(&probs[a]).then_with(|| a.cmp(&b)));
                let sel = &order[..fx.top_k];
                let sel_sum: f32 = sel.iter().map(|&e| probs[e]).sum::<f32>().max(6.103_515_6e-5);
                let mut acc = vec![0.0f32; d];
                for &e in sel {
                    let ew = probs[e] / sel_sum;
                    let gu_off = e * 2 * fx.d_ff * d;
                    let gu = matvec_cpu(&w_gu_exps[gu_off..gu_off + 2 * fx.d_ff * d], &xn, 2 * fx.d_ff, d);
                    let mut act = vec![0.0f32; fx.d_ff];
                    for i in 0..fx.d_ff {
                        act[i] = silu_f32(gu[i]) * gu[fx.d_ff + i];
                    }
                    let dn_off = e * d * fx.d_ff;
                    let down = matvec_cpu(&w_dn_exps[dn_off..dn_off + d * fx.d_ff], &act, d, fx.d_ff);
                    for i in 0..d {
                        acc[i] += ew * down[i];
                    }
                }
                // Shared expert with sigmoid scalar gate.
                let sh_g_in: f32 = w_sh_gate_inp.iter().zip(&xn).map(|(&a, &b)| a * b).sum();
                let sh_scale = sigmoid_f32(sh_g_in);
                let sh_g = matvec_cpu(w_sh_gate, &xn, fx.d_ff, d);
                let sh_u = matvec_cpu(w_sh_up, &xn, fx.d_ff, d);
                let sh_act: Vec<f32> = (0..fx.d_ff).map(|i| silu_f32(sh_g[i]) * sh_u[i]).collect();
                let sh_dn = matvec_cpu(w_sh_dn, &sh_act, d, fx.d_ff);
                for i in 0..d {
                    ffn_out[t * d + i] = acc[i] + sh_scale * sh_dn[i];
                }
            }

            streams = mhc_post_scatter_cpu(&streams, &ffn_out, &fh_res, &fh_post, d, n_s, n_tok, true);

            // --- N-gram PLE injection after `ple_inject_layer` ---
            if layer == fx.ple_inject_layer {
                let w_ple_proj = w("ple_proj.weight");
                let w_ple_norm = w("ple_norm.weight");
                let w_ple_gate = w("ple_gate.weight");
                for t in 0..n_tok {
                    let pv = &ple_vecs[t * fx.ple_dim..(t + 1) * fx.ple_dim];
                    let proj = matvec_cpu(w_ple_proj, pv, d, fx.ple_dim);
                    let normed = rms_norm_mul_cpu(&proj, w_ple_norm, fx.rms_eps);
                    let s0 = &streams[(t * n_s) * d..(t * n_s + 1) * d];
                    let gate = matvec_cpu(w_ple_gate, s0, d, d);
                    for s in 0..n_s {
                        let dst = &mut streams[(t * n_s + s) * d..(t * n_s + s + 1) * d];
                        for c in 0..d {
                            dst[c] += normed[c] * silu_f32(gate[c]);
                        }
                    }
                }
            }
        }

        // Collapse 4 streams -> output_norm -> LM head logits for last token.
        let collapsed = mhc_collapse_cpu(&streams, d, n_s, n_tok, 1.0 / n_s as f32);
        let last_h = &collapsed[(n_tok - 1) * d..n_tok * d];
        let normed = rms_norm_mul_cpu(last_h, w("output_norm.weight"), fx.rms_eps);
        matvec_cpu(w("output.weight"), &normed, fx.vocab_size, d)
    }

    fn cosine_sim(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b).map(|(&x, &y)| x * y).sum();
        let na: f32 = a.iter().map(|&x| x * x).sum::<f32>().sqrt();
        let nb: f32 = b.iter().map(|&x| x * x).sum::<f32>().sqrt();
        dot / (na * nb).max(1e-12)
    }

    fn argmax(v: &[f32]) -> usize {
        v.iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap()
    }

    fn assert_logits_close(label: &str, got: &[f32], want: &[f32], max_tol: f32) {
        assert_eq!(got.len(), want.len(), "{label}: vocab length mismatch");
        let mut max_abs = 0.0f32;
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            assert!(g.is_finite() && w.is_finite(), "{label}[{i}]: non-finite got={g} want={w}");
            max_abs = max_abs.max((g - w).abs());
        }
        let cos = cosine_sim(got, want);
        assert!(
            max_abs <= max_tol && cos > 0.999,
            "{label}: max_abs={max_abs} (tol={max_tol}) cos={cos} argmax_got={} argmax_want={}",
            argmax(got),
            argmax(want)
        );
        assert_eq!(
            argmax(got),
            argmax(want),
            "{label}: argmax mismatch (max_abs={max_abs} cos={cos})"
        );
    }

    fn gpu_test_guard() -> std::sync::MutexGuard<'static, ()> {
        static GPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load_session_if_native_gpu(
        path: &Path,
        cfg: LlamaSessionConfig,
    ) -> Option<LlamaSession> {
        match LlamaSession::load(path, cfg) {
            Ok(session) => Some(session),
            Err(LlamaError::Unsupported(_)) => None,
            Err(other) => panic!("unexpected session load error: {other}"),
        }
    }

    fn test_session_config(ple_in_vram: bool, spec_draft_max: usize) -> LlamaSessionConfig {
        LlamaSessionConfig {
            max_context: Some(256),
            max_sequences: 1,
            prefill_batch_size: 16,
            extra_activation_bytes: 32 << 20,
            spec_draft_max,
            ple_in_vram,
            ..LlamaSessionConfig::default()
        }
    }

    #[test]
    fn qwen4_mhc_sinkhorn_doubly_stochastic_and_stream_invariants() {
        let mut rng = Rng(0x4d48_4334_5354);
        let n = 4usize;
        let d = 32usize;
        let n_tok = 6usize;
        let logits = rng.vec(n_tok * n * n, 1.5);
        let h_res = mhc_sinkhorn_cpu(&logits, n, n_tok, 20, 1e-6);
        for t in 0..n_tok {
            let mat = &h_res[t * n * n..(t + 1) * n * n];
            for r in 0..n {
                let rsum: f32 = (0..n).map(|c| mat[r * n + c]).sum();
                assert!((rsum - 1.0).abs() < 1e-4, "tok {t} row {r} sum {rsum}");
            }
            for c in 0..n {
                let csum: f32 = (0..n).map(|r| mat[r * n + c]).sum();
                assert!((csum - 1.0).abs() < 1e-4, "tok {t} col {c} sum {csum}");
            }
        }
        // Convex-combination invariance: identical streams with H_post = 0 stay identical.
        let base_vec = rng.vec(d, 1.0);
        let mut streams = vec![0.0f32; n_tok * n * d];
        for t in 0..n_tok {
            for s in 0..n {
                streams[(t * n + s) * d..(t * n + s + 1) * d].copy_from_slice(&base_vec);
            }
        }
        let zero_post = vec![0.0f32; n_tok * n];
        let block_out = rng.vec(n_tok * d, 5.0);
        let scattered =
            mhc_post_scatter_cpu(&streams, &block_out, &h_res, &zero_post, d, n, n_tok, true);
        let collapsed = mhc_collapse_cpu(&scattered, d, n, n_tok, 1.0 / n as f32);
        for t in 0..n_tok {
            for c in 0..d {
                assert!(
                    (collapsed[t * d + c] - base_vec[c]).abs() < 1e-4,
                    "Birkhoff invariance failed at tok {t} col {c}"
                );
            }
        }
    }

    #[test]
    fn qwen4_qsa_sparse_attention_dense_match_and_long_seq_selection() {
        let mut rng = Rng(0x5153_4131_4d58);
        let d = 64usize;
        let h_q = 4usize;
        let h_kv = 2usize;
        let block_size = 4usize;

        // 1. Exact dense match when all causal blocks are selected.
        let n_kv = 64usize;
        let n_q = 4usize;
        let q = rng.vec(n_q * h_q * d, 0.5);
        let k = rng.vec(n_kv * h_kv * d, 0.5);
        let v = rng.vec(n_kv * h_kv * d, 0.5);
        let q_pos = [15i32, 31, 47, 63];
        let k_blk = qsa_compress_block_keys_cpu(&k, d, h_kv, n_kv, block_size);
        let q_idx: Vec<f32> = (0..n_q)
            .flat_map(|t| q[t * h_q * d..t * h_q * d + d].iter().copied())
            .collect();
        let selected = qsa_select_blocks_cpu(
            &q_idx,
            &k_blk,
            &q_pos,
            None,
            d,
            n_kv / block_size,
            block_size,
            2,
            16,
            2,
            1.0 / (d as f32).sqrt(),
        );
        let all_causal: Vec<Vec<usize>> = q_pos
            .iter()
            .map(|&p| (0..=(p as usize / block_size)).collect())
            .collect();
        assert_eq!(selected, all_causal);
        let sparse_out = qsa_sparse_attention_cpu(
            &q,
            &k,
            &v,
            &q_pos,
            None,
            &selected,
            d,
            h_q,
            h_kv,
            n_kv,
            block_size,
            1.0 / (d as f32).sqrt(),
        );
        let dense_out = qsa_sparse_attention_cpu(
            &q,
            &k,
            &v,
            &q_pos,
            None,
            &all_causal,
            d,
            h_q,
            h_kv,
            n_kv,
            block_size,
            1.0 / (d as f32).sqrt(),
        );
        for (a, b) in sparse_out.iter().zip(&dense_out) {
            assert!((a - b).abs() < 1e-6);
        }

        // 2. Long sequence (2048 tokens = 512 blocks): planted high-score blocks selected.
        let n_kv_long = 2048usize;
        let mut k_long = rng.vec(n_kv_long * h_kv * d, 0.05);
        let planted = [19usize, 111, 250, 389, 477];
        for &blk in &planted {
            for off in 0..block_size {
                let p = blk * block_size + off;
                for h in 0..h_kv {
                    k_long[(p * h_kv + h) * d] = 12.0;
                }
            }
        }
        let mut q_idx_long = vec![0.0f32; d];
        q_idx_long[0] = 1.0;
        let k_blk_long = qsa_compress_block_keys_cpu(&k_long, d, h_kv, n_kv_long, block_size);
        let sel_long = qsa_select_blocks_cpu(
            &q_idx_long,
            &k_blk_long,
            &[(n_kv_long - 1) as i32],
            None,
            d,
            n_kv_long / block_size,
            block_size,
            4,
            12,
            8,
            1.0 / (d as f32).sqrt(),
        );
        assert_eq!(sel_long[0].len(), 4 + 12 + 8);
        for s in 0..4 {
            assert_eq!(sel_long[0][s], s);
        }
        for &blk in &planted {
            assert!(
                sel_long[0].contains(&blk),
                "planted block {blk} missing from {:?}",
                sel_long[0]
            );
        }
        for l in 0..8 {
            assert!(sel_long[0].contains(&(512 - 8 + l)));
        }
    }

    #[test]
    fn qwen4_split_gguf_host_mmap_ple_zero_device_upload_and_ple_vram_parity() {
        let _gpu = gpu_test_guard();
        let fx = build_synthetic_qwen4_fixture(
            "ple-split",
            Qwen4FixtureSpec {
                arch: "qwen4exp",
                weight_type: TensorType::Q8_0,
                ple_type: TensorType::Q4K,
                qsa_dense_threshold: 2048,
                include_mtp: false,
                include_draft_vocab: false,
                seed: 0x1111_2222_3333_4444,
            },
        );
        let shard0_size = std::fs::metadata(&fx.shard0).unwrap().len() as usize;
        let shard1_size = std::fs::metadata(&fx.shard1).unwrap().len() as usize;
        assert!(fx.ple_bytes > 0 && shard1_size >= fx.ple_bytes);

        // Verify plan reports HostMmap PLE excluded from device weight layout.
        let model = LlamaModel::load(&fx.shard0).expect("load split qwen4exp model");
        assert_eq!(model.architecture, crate::LlamaArchitecture::Qwen4);
        assert!(
            model.qwen4_tensors().expect("qwen4 tensors").has_mhc_weights(),
            "synthetic Qwen4 fixture must exercise mHC 4-stream weights"
        );
        assert!(!model.ple_in_vram());
        let plan_host = model.execution_plan().expect("qwen4 execution plan");
        assert_eq!(plan_host.full_weights.host_mmap_bytes().unwrap(), fx.ple_bytes);
        assert_eq!(
            plan_host.full_weights.placement("ple_ngram_embd.weight"),
            TensorPlacement::HostMmap
        );

        let mem_plan_host = model
            .plan_session_memory(test_session_config(false, 0))
            .expect("plan host-mmap session memory");
        let mem_plan_vram = model
            .plan_session_memory(test_session_config(true, 0))
            .expect("plan ple-vram session memory");
        assert!(
            mem_plan_vram.weights >= mem_plan_host.weights + fx.ple_bytes,
            "ple_in_vram plan ({}) should exceed HostMmap plan ({}) by at least {} bytes",
            mem_plan_vram.weights,
            mem_plan_host.weights,
            fx.ple_bytes
        );

        // 1. Live session with default HostMmap PLE: 0 bytes of PLE uploaded to device!
        let Some(mut sess_host) = load_session_if_native_gpu(&fx.shard0, test_session_config(false, 0)) else {
            return;
        };
        assert!(!sess_host.ple_in_vram());
        assert_eq!(sess_host.ple_host_mmap_bytes(), fx.ple_bytes);
        let mem_host = sess_host.memory().expect("session memory");
        let page = crate::MappedRegion::page_size().unwrap_or(16384);
        let shard0_mapped = shard0_size.next_multiple_of(page);
        assert!(
            mem_host.weights <= shard0_mapped,
            "HostMmap PLE must not enter device weight arena (weights={}, shard0_mapped={}, shard1={})",
            mem_host.weights,
            shard0_mapped,
            shard1_size
        );

        let prompt = [5i32, 12, 23, 7];
        sess_host.append_tokens(&prompt).expect("prefill prompt");
        sess_host.append_token(19).expect("decode token");
        let logits_host_batched = sess_host.last_logits().unwrap().to_vec();

        // Token-by-token decode must match batched prefill (verifying PLE n-gram history continuity).
        sess_host.reset().expect("reset session");
        for &tok in &prompt {
            sess_host.append_token(tok).expect("seq prefill token");
        }
        sess_host.append_token(19).expect("seq decode token");
        let logits_host_seq = sess_host.last_logits().unwrap().to_vec();
        assert_logits_close("host_mmap_prefill_vs_seq", &logits_host_batched, &logits_host_seq, 5e-3);

        // 2. Live session with `--ple-vram` (`ple_in_vram: true`): 0 HostMmap bytes, matching logits!
        let mut sess_vram = LlamaSession::load(&fx.shard0, test_session_config(true, 0))
            .expect("load qwen4 ple-vram session");
        assert!(sess_vram.ple_in_vram());
        assert_eq!(sess_vram.ple_host_mmap_bytes(), 0);
        let mem_vram = sess_vram.memory().expect("ple-vram session memory");
        assert!(
            mem_vram.weights >= mem_host.weights + fx.ple_bytes.min(page),
            "ple-vram weights ({}) should exceed HostMmap weights ({})",
            mem_vram.weights,
            mem_host.weights
        );
        sess_vram.append_tokens(&prompt).expect("vram prefill");
        sess_vram.append_token(19).expect("vram decode");
        let logits_vram = sess_vram.last_logits().unwrap().to_vec();
        assert_logits_close("ple_vram_vs_host_mmap", &logits_vram, &logits_host_batched, 5e-3);
    }

    #[test]
    fn qwen4_full_forward_logit_parity_across_q8_q4k_iq4xs() {
        let _gpu = gpu_test_guard();
        let tokens = [6i32, 15, 29, 41, 11];
        for (idx, (arch, wt, ple_ty, tol)) in [
            ("qwen4", TensorType::Q8_0, TensorType::Q8_0, 0.08f32),
            ("qwen4_moe", TensorType::Q4K, TensorType::Q4K, 0.12f32),
            ("qwen4moe", TensorType::IQ4Xs, TensorType::IQ4Xs, 0.12f32),
        ]
        .into_iter()
        .enumerate()
        {
            let fx = build_synthetic_qwen4_fixture(
                &format!("parity-{arch}"),
                Qwen4FixtureSpec {
                    arch,
                    weight_type: wt,
                    ple_type: ple_ty,
                    qsa_dense_threshold: 2048,
                    include_mtp: false,
                    include_draft_vocab: false,
                    seed: 0xA000_0000_0000_0001 + idx as u64 * 997,
                },
            );
            let want = qwen4_forward_cpu(&fx, &tokens);
            if let Some(mut session) = load_session_if_native_gpu(&fx.shard0, test_session_config(false, 0)) {
                assert_eq!(session.ple_host_mmap_bytes(), fx.ple_bytes);
                session.append_tokens(&tokens[..4]).expect("prefill");
                session.append_token(tokens[4]).expect("decode");
                let got = session.last_logits().expect("logits");
                assert_logits_close(&format!("gpu_vs_cpu_{arch}_{wt:?}"), got, &want, tol);
            }

            // On Linux, also verify direct Vulkan backend parity when a Vulkan GPU is present.
            #[cfg(target_os = "linux")]
            if let Ok(vk_rt) = crate::vulkan_exec::VulkanExecRuntime::new() {
                let model = LlamaModel::load(&fx.shard0).expect("reload for vulkan");
                let plan = model.execution_plan().expect("vulkan plan");
                let spec = model
                    .hybrid_decode_spec(
                        256,
                        1,
                        TensorType::F16,
                        TensorType::F16,
                        TensorType::F32,
                        TensorType::F32,
                    )
                    .expect("vulkan spec");
                let mut weights = plan
                    .full_weights
                    .map_and_load(&model.gguf, 32 << 20)
                    .unwrap_or_else(|| {
                        plan.full_weights
                            .allocate_and_load_with_extra(&model.gguf, 32 << 20)
                            .expect("vulkan owned load")
                    });
                let shared_cache =
                    allocate_hybrid_shared_cache_tensors(&mut weights.ctx, &weights.tensor_ids, &spec)
                        .expect("vulkan cache");
                let arena = vk_rt
                    .create_context_arena_with_progress(&weights.ctx, &mut |_, _| {})
                    .expect("vulkan arena");
                let mut compiled = vk_rt
                    .compile_hybrid_decode(
                        &mut weights,
                        &spec,
                        &shared_cache,
                        &arena,
                        tokens.len(),
                        1,
                        0,
                        256,
                        1,
                    )
                    .expect("vulkan compile qwen4");
                let positions: Vec<i32> = (0..tokens.len() as i32).collect();
                let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                    &positions,
                    tokens.len(),
                    &[(tokens.len() - 1) as i32],
                )
                .expect("vulkan layout");
                layout.recurrent_state_rows = vec![0];
                let vk_run = crate::qwen4::with_ple_token_history(&[], || {
                    compiled.execute_logits_only_with_layout(
                        LogitsProbeInput::TokenIds(&tokens),
                        &layout,
                    )
                })
                .expect("vulkan execute qwen4");
                assert_logits_close(
                    &format!("vulkan_vs_cpu_{arch}_{wt:?}"),
                    &vk_run.logits,
                    &want,
                    tol,
                );
            }
        }
    }

    #[test]
    fn qwen4_qsa_live_sparse_path_and_cuda_graph_replay() {
        let _gpu = gpu_test_guard();
        // Set `qsa_dense_threshold = 8` so `k_len = 256 > 8` activates `KernelSel::QsaSparse`
        // on CUDA (and dense fallback on backends without native QsaSparse).
        let fx = build_synthetic_qwen4_fixture(
            "qsa-live-sparse",
            Qwen4FixtureSpec {
                arch: "qwen4",
                weight_type: TensorType::Q8_0,
                ple_type: TensorType::Q8_0,
                qsa_dense_threshold: 8,
                include_mtp: false,
                include_draft_vocab: false,
                seed: 0x5153_4147_5055_0001,
            },
        );
        let tokens = [9i32, 14, 22, 31, 45, 52];
        let want = qwen4_forward_cpu(&fx, &tokens);
        let Some(mut session) = load_session_if_native_gpu(&fx.shard0, test_session_config(false, 0)) else {
            return;
        };
        // Prefill 4, then decode 2 single tokens (exercises eager warmup + CUDA Graph capture/replay!).
        session.append_tokens(&tokens[..4]).expect("prefill");
        session.append_token(tokens[4]).expect("decode 1 (warmup)");
        session.append_token(tokens[5]).expect("decode 2 (graph replay)");
        let got = session.last_logits().expect("logits");
        // All 6 tokens fit in the QSA block budget (sink=2 + top=16 + local=4 > 2 blocks),
        // so live sparse QSA must match exact CPU dense attention!
        assert_logits_close("qsa_live_sparse_vs_cpu", got, &want, 0.08);
    }

    /// Recurrent layers beside dense and block-sparse attention, with a draft
    /// head whose caches fill behind the main ones.
    #[test]
    fn a_reset_qwen4_session_decodes_like_a_new_one() {
        let _gpu = gpu_test_guard();
        for (qsa_dense_threshold, include_mtp) in [(2048, false), (8, false), (2048, true)] {
            let fx = build_synthetic_qwen4_fixture(
                "reset",
                Qwen4FixtureSpec {
                    arch: "qwen4",
                    weight_type: TensorType::Q8_0,
                    ple_type: TensorType::Q8_0,
                    qsa_dense_threshold,
                    include_mtp,
                    include_draft_vocab: false,
                    seed: 0x5253_4554_0000_0001,
                },
            );
            let mut cfg = test_session_config(false, if include_mtp { 3 } else { 0 });
            cfg.max_sequences = 2;
            let Some(mut fresh) = load_session_if_native_gpu(&fx.shard0, cfg) else {
                return;
            };
            let mut used = LlamaSession::load(&fx.shard0, cfg).expect("second session");
            let what = format!("dense up to {qsa_dense_threshold}, mtp {include_mtp}");
            crate::session::tests::check_reset(&what, &mut fresh, &mut used, |session| {
                let mut out = Vec::new();
                for batch in [&[7i32, 18, 33, 44, 5][..], &[19], &[23, 2]] {
                    session.append_tokens(batch).expect("append");
                    out.push(session.last_logits().unwrap().to_vec());
                }
                // Metal has no recurrent checkpoints for a speculative verify,
                // but the draft head still ingests the prompt first.
                match session.continue_greedy(6) {
                    Ok(gen) => out.push(gen.token_ids.iter().map(|&t| t as f32).collect()),
                    Err(LlamaError::Format(msg))
                        if msg.contains("state checkpoints are not implemented on Metal") => {}
                    Err(other) => panic!("{what}: {other}"),
                }
                // Two slots in one batch, whose key window spans both.
                session.reset().expect("reset");
                for slot in 0..2 {
                    session.clear_slot_state(slot).expect("clear slot");
                    let tokens = [9, 14, 22 + slot as i32];
                    out.push(session.prefill_slot_chunk(slot, slot * 256, slot, 0, &tokens).expect("slot prefill"));
                }
                for position in 3..5 {
                    let slots = (0..2).map(|slot| crate::slots::SlotStep {
                        slot, write_row: slot * 256 + position, key_lower_bound: slot * 256, position,
                        rope_pos: position as i64, state_row: slot,
                    }).collect();
                    let plan = crate::slots::StepPlan {
                        slots, width: 2, draft_depth: 0, attention_key_count: 256 + position + 1,
                    };
                    match session.step_slots(&plan, &[11, 12]) {
                        Ok(rows) => out.extend(rows),
                        Err(LlamaError::Unsupported(msg)) if msg.contains("multi-slot decode is CUDA-only") => {}
                        Err(other) => panic!("{what}: {other}"),
                    }
                }
                out
            });
            crate::session::tests::check_restored_prefix(&what, &mut fresh, &mut used);
        }
    }

    #[test]
    fn qwen4_moe_mtp_draftvocab_and_slot_table_16_budget() {
        let _gpu = gpu_test_guard();
        let fx = build_synthetic_qwen4_fixture(
            "mtp-draftvocab",
            Qwen4FixtureSpec {
                arch: "qwen4",
                weight_type: TensorType::Q8_0,
                ple_type: TensorType::Q8_0,
                qsa_dense_threshold: 2048,
                include_mtp: true,
                include_draft_vocab: true,
                seed: 0x4d54_5034_3542_0007,
            },
        );

        let prompt = [7i32, 18, 33, 44];

        // 1. Without speculation: MTP layer skipped, 0 speculation depth.
        let Some(mut base) = load_session_if_native_gpu(&fx.shard0, test_session_config(false, 0)) else {
            return;
        };
        assert!(base.is_moe());
        assert_eq!(base.speculation_depth(), 0);
        assert!(!base.has_restricted_draft_head());
        assert!(base.draft_vocab().is_none());
        let base_table = base.new_slot_table().expect("base slot table");
        assert_eq!(base_table.column_budget(), MOE_COLUMN_BUDGET);

        base.append_tokens(&prompt).expect("base prefill");
        let base_gen = base.continue_greedy(4).expect("base greedy");
        assert_eq!(base_gen.token_ids.len(), 4);

        // 2. With MoE MTP + `.draftvocab` sidecar (16 of 64 tokens):
        let mut cfg = test_session_config(false, 3);
        cfg.max_sequences = 2;
        let mut spec = LlamaSession::load(&fx.shard0, cfg).expect("load mtp qwen4 session");
        assert!(spec.is_moe());
        assert_eq!(spec.speculation_depth(), 3);
        assert!(spec.has_restricted_draft_head());
        assert_eq!(spec.draft_vocab().unwrap().len(), 16);
        // Pooled recurrent checkpoint bank: N_slots (2) + 4 = 6 rows.
        assert_eq!(spec.recurrent_arena_rows(), 6);
        let spec_table = spec.new_slot_table().expect("spec slot table");
        assert_eq!(spec_table.column_budget(), MOE_COLUMN_BUDGET);

        spec.append_tokens(&prompt).expect("spec prefill");
        match spec.continue_greedy(4) {
            Ok(spec_gen) => {
                let stats = spec.speculative_stats().expect("speculative stats");
                assert!(stats.rounds > 0 && stats.drafted > 0);
                // Speculative greedy decoding MUST match exact non-speculative greedy token-for-token!
                assert_eq!(
                    spec_gen.token_ids, base_gen.token_ids,
                    "MoE MTP + .draftvocab speculative greedy diverged from base greedy"
                );
            }
            Err(LlamaError::Format(msg))
                if msg.contains("state checkpoints are not implemented on Metal") =>
            {
                // Metal does not yet support recurrent state checkpoints for speculative verify;
                // MTP model load, `.draftvocab`, 16-column SlotTable, and N_slots+4 checkpoint
                // arena sizing were all verified above, and full speculative decode parity runs
                // on CUDA.
            }
            Err(other) => panic!("unexpected spec greedy error: {other}"),
        }
    }

    #[test]
    fn qwen4_video_3d_mrope_grid_t3_end_to_end() {
        let _gpu = gpu_test_guard();
        let fx = build_synthetic_qwen4_fixture(
            "video-mrope",
            Qwen4FixtureSpec {
                arch: "qwen4",
                weight_type: TensorType::Q8_0,
                ple_type: TensorType::Q8_0,
                qsa_dense_threshold: 2048,
                include_mtp: false,
                include_draft_vocab: false,
                seed: 0x5649_4433_444d_0003,
            },
        );
        let mut rng = Rng(0x7777_8888_9999_0001);

        // 1. grid_t = 3, grid_h = 2, grid_w = 2 (12 video tokens) followed by text tokens.
        let Some(mut sess) = load_session_if_native_gpu(&fx.shard0, test_session_config(false, 0)) else {
            return;
        };
        sess.append_tokens(&[5, 6]).expect("prefix text");
        let video_emb = rng.vec(3 * 2 * 2 * fx.d_model, 0.25);
        sess.append_video_embeddings(&video_emb, 3, 2, 2)
            .expect("append grid_t=3 video span");
        assert_eq!(sess.token_count(), 2 + 12);
        sess.append_tokens(&[11, 12]).expect("suffix text after video");
        assert_eq!(sess.token_count(), 16);
        let logits = sess.last_logits().expect("video logits");
        assert_eq!(logits.len(), fx.vocab_size);
        assert!(logits.iter().all(|v| v.is_finite()));

        // 2. grid_t = 1 video embeddings must match `append_image_embeddings` identically!
        let img_emb = rng.vec(2 * 2 * fx.d_model, 0.25);
        let mut sess_vid1 = LlamaSession::load(&fx.shard0, test_session_config(false, 0))
            .expect("load qwen4 grid_t=1 session");
        sess_vid1.append_tokens(&[5]).expect("vid1 prefix");
        sess_vid1
            .append_video_embeddings(&img_emb, 1, 2, 2)
            .expect("append grid_t=1 video");
        sess_vid1.append_token(13).expect("vid1 suffix");

        let mut sess_img = LlamaSession::load(&fx.shard0, test_session_config(false, 0))
            .expect("load qwen4 image session");
        sess_img.append_tokens(&[5]).expect("img prefix");
        sess_img
            .append_image_embeddings(&img_emb, 2, 2)
            .expect("append 2x2 image");
        sess_img.append_token(13).expect("img suffix");

        assert_logits_close(
            "video_grid_t1_vs_image",
            sess_vid1.last_logits().unwrap(),
            sess_img.last_logits().unwrap(),
            1e-5,
        );
    }
}
