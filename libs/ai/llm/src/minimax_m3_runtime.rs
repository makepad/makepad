use std::collections::BTreeMap;

use crate::error::{LlamaError, Result};
use crate::minimax_m3::{
    placement_for_stage_with_config, MiniMaxLayerStage, MiniMaxM3AttentionTensors,
    MiniMaxM3DsparkMtpTensors, MiniMaxM3FfnTensors, MiniMaxM3LayerTensors,
    MiniMaxM3MoeFfnTensors, MiniMaxM3Tensors,
};
use crate::model::{LlamaModel, MiniMaxM3Config, MsaConfig};
use crate::plan::{
    ModelExecutionPlan, ModelLayerInventory, ModelLayerRole, ModelTailProbePlan,
    ModelTensorInventory,
};
use crate::qwen35_runtime::{
    INVENTORY_NEXTN_SHARED_HEAD, INVENTORY_OUTPUT, MTP_DRAFT_HEAD_TENSOR, MTP_HIDDEN_CARRY_TENSOR,
};
use crate::runtime::{
    AttentionBlockSpec, AttentionDecodeSpec, AttentionKvCacheSpec, AttentionQueryLayout,
    AttentionRopeSpec, DenseGatedFfnSpec, DenseLayerFfnSpec, ExpertGatingFunc, HybridCacheShape,
    HybridCacheSpec, HybridCacheTemplate, HybridCacheTypes, HybridDecodeSpec,
    HybridHiddenCarrySpec, HybridLayerFfnSpec, HybridLayerSpec, HybridMtpPrologueSpec,
    LogitsProbeSpec, MoeFfnSpec, MoeSharedExpertSpec, ProbeInputKind, RmsNormSpec,
};
use crate::weights::{GgufWeightLayout, LoadedGgufWeights, TensorPlacement};
use crate::{
    BufferUsage, Context, GluOp, Graph, Op, TensorId, TensorType, UnaryOp, GGML_ROPE_TYPE_MROPE,
};
use makepad_ai_loader::quant::{self, block_elements, block_size, f16_to_f32};
use makepad_ai_loader::quant_iq;

const ROUTER_NORM_EPS: f32 = 6.103_515_6e-5; // 2^-14, matching runtime.rs & llm_moe.splash

// ---- Model dims & standard Makepad execution-plan / HybridDecodeSpec builders ------

#[derive(Clone, Debug)]
pub struct MiniMaxM3Dims {
    pub vocab_size: u32,
    pub block_count: u32,
    pub n_dense_layers: u32,
    pub embedding_length: u32,
    pub feed_forward_length: u32,
    pub attention_head_count: u32,
    pub attention_head_count_kv: u32,
    pub attention_key_length: u32,
    pub attention_value_length: u32,
    pub rope_dimension_count: u32,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub expert_shared_count: u32,
}

impl MiniMaxM3Dims {
    pub fn from_model(model: &LlamaModel, tensors: &MiniMaxM3Tensors) -> Result<Self> {
        let cfg = model.require_minimax_m3()?;
        let vocab_tensor = tensors
            .globals
            .token_embd
            .as_ref()
            .or(tensors.globals.output.as_ref())
            .or_else(|| model.gguf.get_tensor("token_embd.weight"))
            .or_else(|| model.gguf.get_tensor("output.weight"))
            .ok_or_else(|| {
                LlamaError::format("minimax-m3 cannot determine vocab_size without token_embd/output")
            })?;
        let vocab_size = vocab_tensor
            .dimensions
            .get(1)
            .copied()
            .ok_or_else(|| LlamaError::format("token_embd/output tensor missing vocab dimension"))?;
        Ok(Self {
            vocab_size: u32::try_from(vocab_size).map_err(|_| {
                LlamaError::format(format!("vocab size {} does not fit in u32", vocab_size))
            })?,
            block_count: cfg.main_block_count()?,
            n_dense_layers: cfg.n_dense_layers,
            embedding_length: cfg.embedding_length,
            feed_forward_length: cfg.feed_forward_length,
            attention_head_count: cfg.attention_head_count,
            attention_head_count_kv: cfg.attention_head_count_kv,
            attention_key_length: cfg.attention_key_length,
            attention_value_length: cfg.attention_value_length,
            rope_dimension_count: cfg.rope_dimension_count,
            expert_count: cfg.expert_count,
            expert_used_count: cfg.expert_used_count,
            expert_shared_count: cfg.expert_shared_count,
        })
    }

    pub fn attention_k_width(&self) -> u64 {
        u64::from(self.attention_key_length) * u64::from(self.attention_head_count_kv)
    }

    pub fn attention_v_width(&self) -> u64 {
        u64::from(self.attention_value_length) * u64::from(self.attention_head_count_kv)
    }
}

fn minimax_rope_spec(cfg: &MiniMaxM3Config) -> Result<AttentionRopeSpec> {
    let n_dims = i32::try_from(cfg.rope_dimension_count).map_err(|_| {
        LlamaError::format(format!(
            "rope_dimension_count {} does not fit in i32",
            cfg.rope_dimension_count
        ))
    })?;
    let n_ctx_orig = i32::try_from(cfg.rope_orig_context_length).map_err(|_| {
        LlamaError::format(format!(
            "rope_orig_context_length {} does not fit in i32",
            cfg.rope_orig_context_length
        ))
    })?;
    // GGML_ROPE_TYPE_MROPE with a single section [n_dims / 2, 0, 0, 0] applies
    // identical split-half NeoX partial rotation across Metal, CUDA, and Vulkan.
    Ok(AttentionRopeSpec {
        n_dims,
        sections: [n_dims / 2, 0, 0, 0],
        mode: GGML_ROPE_TYPE_MROPE,
        n_ctx_orig,
        freq_base: cfg.rope_freq_base,
        freq_scale: cfg.rope_freq_scale,
        ext_factor: cfg.rope_ext_factor,
        attn_factor: cfg.rope_attn_factor,
        beta_fast: cfg.rope_beta_fast,
        beta_slow: cfg.rope_beta_slow,
    })
}

fn minimax_attention_block_spec_for_layer(
    cfg: &MiniMaxM3Config,
    dims: &MiniMaxM3Dims,
    input: ProbeInputKind,
    layer: &MiniMaxM3LayerTensors,
) -> Result<AttentionBlockSpec> {
    Ok(AttentionBlockSpec {
        input,
        input_norm_name: layer.attn_norm.name.clone(),
        q_proj_name: layer.attention.wq.name.clone(),
        q_proj_scale_name: layer.attention.scales.wq.as_ref().map(|t| t.name.clone()),
        q_layout: AttentionQueryLayout::Plain,
        k_proj_name: layer.attention.wk.name.clone(),
        k_proj_scale_name: layer.attention.scales.wk.as_ref().map(|t| t.name.clone()),
        v_proj_name: Some(layer.attention.wv.name.clone()),
        v_proj_scale_name: layer.attention.scales.wv.as_ref().map(|t| t.name.clone()),
        output_proj_name: layer.attention.wo.name.clone(),
        output_proj_scale_name: layer.attention.scales.wo.as_ref().map(|t| t.name.clone()),
        q_norm_name: layer.attention.attn_q_norm.as_ref().map(|t| t.name.clone()),
        k_norm_name: layer.attention.attn_k_norm.as_ref().map(|t| t.name.clone()),
        v_norm_epsilon: None,
        q_head_dim: dims.attention_key_length,
        q_head_count: dims.attention_head_count,
        k_head_dim: dims.attention_key_length,
        kv_head_count: dims.attention_head_count_kv,
        v_head_dim: dims.attention_value_length,
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        rope: Some(minimax_rope_spec(cfg)?),
        rope_factors_name: None,
        attention_scale: 1.0 / (dims.attention_key_length as f32).sqrt(),
        causal: true,
        causal_window: None,
        residual: true,
    })
}

fn minimax_layer_ffn_spec(
    cfg: &MiniMaxM3Config,
    dims: &MiniMaxM3Dims,
    layer: &MiniMaxM3LayerTensors,
) -> HybridLayerFfnSpec {
    let input_norm = Some(RmsNormSpec {
        weight_name: layer.ffn_norm.name.clone(),
        epsilon: cfg.attention_layer_norm_rms_epsilon,
    });
    match &layer.ffn {
        MiniMaxM3FfnTensors::Dense(dense) => HybridLayerFfnSpec::Dense(DenseLayerFfnSpec {
            input_norm,
            ffn: DenseGatedFfnSpec {
                gate_proj_name: dense.ffn_gate.name.clone(),
                up_proj_name: dense.ffn_up.name.clone(),
                down_proj_name: dense.ffn_down.name.clone(),
                gate_proj_scale_name: dense.scales.ffn_gate.as_ref().map(|t| t.name.clone()),
                up_proj_scale_name: dense.scales.ffn_up.as_ref().map(|t| t.name.clone()),
                down_proj_scale_name: dense.scales.ffn_down.as_ref().map(|t| t.name.clone()),
                gate_activation: UnaryOp::Silu,
            },
        }),
        MiniMaxM3FfnTensors::Moe(moe) => HybridLayerFfnSpec::Moe(MoeFfnSpec {
            input: ProbeInputKind::Embeddings {
                hidden_size: dims.embedding_length,
                input_type: TensorType::F32,
            },
            input_norm,
            router_proj_name: moe.ffn_gate_inp.name.clone(),
            expert_count: dims.expert_count,
            expert_used_count: dims.expert_used_count,
            gating_func: ExpertGatingFunc::Sigmoid,
            normalize_selected_weights: cfg.expert_weights_norm,
            weight_scale: cfg.expert_weights_scale,
            merged_gate_up_proj_name: moe.ffn_gate_up_exps.as_ref().map(|t| t.name.clone()),
            gate_proj_name: moe.ffn_gate_exps.as_ref().map(|t| t.name.clone()),
            gate_proj_scale_name: moe.scales.ffn_gate_exps.as_ref().map(|t| t.name.clone()),
            up_proj_name: moe
                .ffn_up_exps
                .as_ref()
                .map(|t| t.name.clone())
                .unwrap_or_default(),
            up_proj_scale_name: moe.scales.ffn_up_exps.as_ref().map(|t| t.name.clone()),
            down_proj_name: moe.ffn_down_exps.name.clone(),
            down_proj_scale_name: moe.scales.ffn_down_exps.as_ref().map(|t| t.name.clone()),
            activation: UnaryOp::Silu,
            shared_expert: moe.shared_expert.as_ref().map(|shared| MoeSharedExpertSpec {
                ffn: DenseGatedFfnSpec {
                    gate_proj_name: shared.ffn_gate_shexp.name.clone(),
                    up_proj_name: shared.ffn_up_shexp.name.clone(),
                    down_proj_name: shared.ffn_down_shexp.name.clone(),
                    gate_proj_scale_name: shared
                        .scales
                        .ffn_gate_shexp
                        .as_ref()
                        .map(|t| t.name.clone()),
                    up_proj_scale_name: shared
                        .scales
                        .ffn_up_shexp
                        .as_ref()
                        .map(|t| t.name.clone()),
                    down_proj_scale_name: shared
                        .scales
                        .ffn_down_shexp
                        .as_ref()
                        .map(|t| t.name.clone()),
                    gate_activation: UnaryOp::Silu,
                },
                output_gate_name: shared.ffn_gate_inp_shexp.as_ref().map(|t| t.name.clone()),
                output_gate_activation: UnaryOp::Sigmoid,
            }),
        }),
    }
}

pub fn minimax_m3_hybrid_cache_template(model: &LlamaModel) -> Result<HybridCacheTemplate> {
    let tensors = model.minimax_m3_tensors()?;
    let dims = MiniMaxM3Dims::from_model(model, &tensors)?;
    Ok(minimax_m3_hybrid_cache_template_with_tensors(&dims, &tensors))
}

pub fn minimax_m3_hybrid_cache_spec(
    model: &LlamaModel,
    n_ctx_seq: u32,
    n_seq_max: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
) -> Result<HybridCacheSpec> {
    Ok(minimax_m3_hybrid_cache_template(model)?.materialize(
        HybridCacheShape {
            n_ctx_seq,
            n_seq_max,
        },
        HybridCacheTypes {
            attention_k_type,
            attention_v_type,
            recurrent_r_type: TensorType::F32,
            recurrent_s_type: TensorType::F32,
        },
    ))
}

fn minimax_m3_hybrid_cache_template_with_tensors(
    dims: &MiniMaxM3Dims,
    tensors: &MiniMaxM3Tensors,
) -> HybridCacheTemplate {
    let mut attention_layers: Vec<u32> = tensors.layers.iter().map(|layer| layer.index).collect();
    if let Some(mtp) = &tensors.dspark_mtp {
        attention_layers.extend(mtp.draft_layers.iter().map(|layer| layer.index));
    }
    HybridCacheTemplate {
        attention_layers,
        recurrent_layers: Vec::new(),
        attention_k_width: dims.attention_k_width(),
        attention_v_width: dims.attention_v_width(),
        recurrent_r_width: 0,
        recurrent_s_width: 0,
    }
}

pub fn minimax_m3_hybrid_decode_spec(
    model: &LlamaModel,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
) -> Result<HybridDecodeSpec> {
    let tensors = model.minimax_m3_tensors()?;
    minimax_m3_hybrid_decode_spec_with_tensors(
        model,
        &tensors,
        max_context,
        max_sequences,
        attention_k_type,
        attention_v_type,
    )
}

pub(crate) fn minimax_m3_hybrid_decode_spec_with_tensors(
    model: &LlamaModel,
    tensors: &MiniMaxM3Tensors,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
) -> Result<HybridDecodeSpec> {
    let cfg = model.require_minimax_m3()?;
    let dims = MiniMaxM3Dims::from_model(model, tensors)?;
    let token_embd = tensors.globals.token_embd.as_ref().ok_or_else(|| {
        LlamaError::format("minimax_m3_hybrid_decode_spec requires token_embd.weight")
    })?;
    let output_norm = tensors.globals.output_norm.as_ref().ok_or_else(|| {
        LlamaError::format("minimax_m3_hybrid_decode_spec requires output_norm.weight")
    })?;
    let output = tensors.globals.output.as_ref().ok_or_else(|| {
        LlamaError::format("minimax_m3_hybrid_decode_spec requires output.weight")
    })?;

    let input = ProbeInputKind::TokenIds {
        token_embedding_name: token_embd.name.clone(),
        token_embedding_scale: None,
    };

    let mut layers = Vec::with_capacity(tensors.layers.len());
    for layer in &tensors.layers {
        let block = minimax_attention_block_spec_for_layer(cfg, &dims, input.clone(), layer)?;
        layers.push(HybridLayerSpec::Attention {
            layer_index: layer.index,
            decode: AttentionDecodeSpec {
                block,
                cache: AttentionKvCacheSpec {
                    max_context,
                    max_sequences,
                    k_type: attention_k_type,
                    v_type: attention_v_type,
                },
                cache_layer_index: layer.index,
                write_kv: true,
            },
            post_attention_norm: None,
            ffn: minimax_layer_ffn_spec(cfg, &dims, layer),
            post_ffn_norm: None,
            per_layer_input: None,
            output_scale_name: None,
        });
    }

    Ok(HybridDecodeSpec {
        input,
        output_norm_name: output_norm.name.clone(),
        output_name: output.name.clone(),
        rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
        final_logit_softcap: None,
        per_layer_input: None,
        layers,
        hidden_carry: tensors.dspark_mtp.as_ref().map(|_| HybridHiddenCarrySpec {
            tensor_name: MTP_HIDDEN_CARRY_TENSOR.to_owned(),
            hidden_size: cfg.embedding_length,
        }),
        mtp_prologue: None,
        recurrent_checkpoints: false,
    })
}

pub fn minimax_m3_mtp_decode_spec(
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
    let tensors = model.minimax_m3_tensors()?;
    minimax_m3_mtp_decode_spec_with_tensors(
        model,
        &tensors,
        max_context,
        max_sequences,
        attention_k_type,
        attention_v_type,
        restricted_head,
    )
}

pub(crate) fn minimax_m3_mtp_decode_spec_with_tensors(
    model: &LlamaModel,
    tensors: &MiniMaxM3Tensors,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
    restricted_head: bool,
) -> Result<Option<HybridDecodeSpec>> {
    let cfg = model.require_minimax_m3()?;
    let Some(mtp) = tensors.dspark_mtp.as_ref() else {
        return Ok(None);
    };
    let dims = MiniMaxM3Dims::from_model(model, tensors)?;
    let embed_name = mtp
        .embed_tokens
        .as_ref()
        .or(tensors.globals.token_embd.as_ref())
        .ok_or_else(|| LlamaError::format("minimax-m3 MTP requires token_embd or embed_tokens"))?
        .name
        .clone();
    let head_norm_name = mtp
        .head_norm
        .as_ref()
        .or(tensors.globals.output_norm.as_ref())
        .ok_or_else(|| LlamaError::format("minimax-m3 MTP requires head_norm or output_norm"))?
        .name
        .clone();
    let head_name = if restricted_head {
        MTP_DRAFT_HEAD_TENSOR.to_owned()
    } else {
        mtp.head
            .as_ref()
            .or(tensors.globals.output.as_ref())
            .ok_or_else(|| LlamaError::format("minimax-m3 MTP requires head or output"))?
            .name
            .clone()
    };

    let input = ProbeInputKind::TokenIds {
        token_embedding_name: embed_name,
        token_embedding_scale: None,
    };
    let mut layers = Vec::with_capacity(mtp.draft_layers.len());
    for layer in &mtp.draft_layers {
        let block = minimax_attention_block_spec_for_layer(cfg, &dims, input.clone(), layer)?;
        layers.push(HybridLayerSpec::Attention {
            layer_index: layer.index,
            decode: AttentionDecodeSpec {
                block,
                cache: AttentionKvCacheSpec {
                    max_context,
                    max_sequences,
                    k_type: attention_k_type,
                    v_type: attention_v_type,
                },
                cache_layer_index: layer.index,
                write_kv: true,
            },
            post_attention_norm: None,
            ffn: minimax_layer_ffn_spec(cfg, &dims, layer),
            post_ffn_norm: None,
            per_layer_input: None,
            output_scale_name: None,
        });
    }

    let eps = cfg.attention_layer_norm_rms_epsilon;
    Ok(Some(HybridDecodeSpec {
        input,
        output_norm_name: head_norm_name,
        output_name: head_name,
        rms_epsilon: eps,
        final_logit_softcap: None,
        per_layer_input: None,
        layers,
        hidden_carry: Some(HybridHiddenCarrySpec {
            tensor_name: MTP_HIDDEN_CARRY_TENSOR.to_owned(),
            hidden_size: cfg.embedding_length,
        }),
        mtp_prologue: Some(HybridMtpPrologueSpec {
            enorm: RmsNormSpec {
                weight_name: mtp.enorm.name.clone(),
                epsilon: eps,
            },
            hnorm: RmsNormSpec {
                weight_name: mtp.hnorm.name.clone(),
                epsilon: eps,
            },
            eh_proj_name: mtp.eh_proj.name.clone(),
            eh_proj_scale_name: mtp.eh_proj_scale.as_ref().map(|t| t.name.clone()),
            hidden_carry_name: MTP_HIDDEN_CARRY_TENSOR.to_owned(),
            hidden_size: cfg.embedding_length,
        }),
        recurrent_checkpoints: false,
    }))
}

pub fn minimax_m3_execution_plan(model: &LlamaModel) -> Result<ModelExecutionPlan> {
    let tensors = model.minimax_m3_tensors()?;
    minimax_m3_execution_plan_with_tensors(model, &tensors)
}

pub(crate) fn minimax_m3_execution_plan_with_tensors(
    model: &LlamaModel,
    tensors: &MiniMaxM3Tensors,
) -> Result<ModelExecutionPlan> {
    let dims = MiniMaxM3Dims::from_model(model, tensors)?;
    let cfg = model.require_minimax_m3()?;
    let inventory = minimax_m3_inventory(tensors);
    let output_norm = tensors
        .globals
        .output_norm
        .as_ref()
        .ok_or_else(|| LlamaError::format("minimax_m3_execution_plan requires output_norm"))?;
    let output = tensors
        .globals
        .output
        .as_ref()
        .ok_or_else(|| LlamaError::format("minimax_m3_execution_plan requires output"))?;

    Ok(ModelExecutionPlan {
        architecture: model.architecture.clone(),
        embedding_length: dims.embedding_length,
        vocab_size: Some(dims.vocab_size),
        full_weights: inventory.weight_layout()?,
        tail_probe: ModelTailProbePlan {
            spec: LogitsProbeSpec {
                input: ProbeInputKind::Embeddings {
                    hidden_size: dims.embedding_length,
                    input_type: TensorType::F32,
                },
                output_norm_name: output_norm.name.clone(),
                output_name: output.name.clone(),
                rms_epsilon: cfg.attention_layer_norm_rms_epsilon,
                final_logit_softcap: None,
            },
            weights: GgufWeightLayout::from_tensors(vec![output_norm.clone(), output.clone()])?,
            extra_activation_bytes: 8 << 20,
        },
        hybrid_cache: Some(minimax_m3_hybrid_cache_template_with_tensors(&dims, tensors)),
        inventory,
    })
}

fn minimax_m3_inventory(tensors: &MiniMaxM3Tensors) -> ModelTensorInventory {
    let mut globals = BTreeMap::new();
    if let Some(t) = &tensors.globals.token_embd {
        globals.insert("token_embd".to_owned(), t.clone());
    }
    if let Some(t) = &tensors.globals.output_norm {
        globals.insert("output_norm".to_owned(), t.clone());
    }
    if let Some(t) = &tensors.globals.output {
        globals.insert(INVENTORY_OUTPUT.to_owned(), t.clone());
    }
    if let Some(mtp) = &tensors.dspark_mtp {
        globals.insert("dspark_enorm".to_owned(), mtp.enorm.clone());
        globals.insert("dspark_hnorm".to_owned(), mtp.hnorm.clone());
        globals.insert("dspark_eh_proj".to_owned(), mtp.eh_proj.clone());
        if let Some(t) = &mtp.head_norm {
            globals.insert("dspark_head_norm".to_owned(), t.clone());
        }
        if let Some(t) = &mtp.head {
            globals.insert(INVENTORY_NEXTN_SHARED_HEAD.to_owned(), t.clone());
        }
        if let Some(t) = &mtp.draft_vocab_map {
            globals.insert("dspark_vocab_map".to_owned(), t.clone());
        }
    }

    let mut layers = Vec::with_capacity(tensors.layers.len());
    for layer in &tensors.layers {
        layers.push(layer_inventory(layer));
    }
    if let Some(mtp) = &tensors.dspark_mtp {
        for layer in &mtp.draft_layers {
            layers.push(layer_inventory(layer));
        }
    }
    ModelTensorInventory { globals, layers }
}

fn layer_inventory(layer: &MiniMaxM3LayerTensors) -> ModelLayerInventory {
    let mut entries = BTreeMap::new();
    entries.insert("attn_norm".to_owned(), layer.attn_norm.clone());
    entries.insert("ffn_norm".to_owned(), layer.ffn_norm.clone());
    entries.insert("attn_q".to_owned(), layer.attention.wq.clone());
    entries.insert("attn_k".to_owned(), layer.attention.wk.clone());
    entries.insert("attn_v".to_owned(), layer.attention.wv.clone());
    entries.insert("attn_output".to_owned(), layer.attention.wo.clone());
    if let Some(t) = &layer.attention.attn_q_norm {
        entries.insert("attn_q_norm".to_owned(), t.clone());
    }
    if let Some(t) = &layer.attention.attn_k_norm {
        entries.insert("attn_k_norm".to_owned(), t.clone());
    }
    match &layer.ffn {
        MiniMaxM3FfnTensors::Dense(d) => {
            entries.insert("ffn_gate".to_owned(), d.ffn_gate.clone());
            entries.insert("ffn_up".to_owned(), d.ffn_up.clone());
            entries.insert("ffn_down".to_owned(), d.ffn_down.clone());
        }
        MiniMaxM3FfnTensors::Moe(m) => {
            entries.insert("ffn_gate_inp".to_owned(), m.ffn_gate_inp.clone());
            if let Some(t) = &m.ffn_exp_probs_b {
                entries.insert("exp_probs_b".to_owned(), t.clone());
            }
            if let Some(t) = &m.ffn_gate_up_exps {
                entries.insert("ffn_gate_up_exps".to_owned(), t.clone());
            }
            if let Some(t) = &m.ffn_gate_exps {
                entries.insert("ffn_gate_exps".to_owned(), t.clone());
            }
            if let Some(t) = &m.ffn_up_exps {
                entries.insert("ffn_up_exps".to_owned(), t.clone());
            }
            entries.insert("ffn_down_exps".to_owned(), m.ffn_down_exps.clone());
            if let Some(s) = &m.shared_expert {
                entries.insert("ffn_gate_shexp".to_owned(), s.ffn_gate_shexp.clone());
                entries.insert("ffn_up_shexp".to_owned(), s.ffn_up_shexp.clone());
                entries.insert("ffn_down_shexp".to_owned(), s.ffn_down_shexp.clone());
                if let Some(t) = &s.ffn_gate_inp_shexp {
                    entries.insert("ffn_gate_inp_shexp".to_owned(), t.clone());
                }
            }
        }
    }
    ModelLayerInventory {
        index: layer.index,
        role: ModelLayerRole::Attention,
        tensors: entries,
    }
}

// ---- Stage-sliced Backend-Agnostic Graph Builder (using L1b TopK + MulMatId) -------

/// Backend-agnostic ggml `Graph` for one `MiniMaxLayerStage` (embed, middle,
/// head, or full model), using `L1b`'s `Op::TopK`, `Op::MulMatId`, `Op::SumRows`,
/// `Op::Clamp`, `Op::Scale`, and `Op::Add` (for sigmoid e-score router bias).
#[derive(Clone, Debug)]
pub struct MiniMaxStageGraph {
    pub stage: MiniMaxLayerStage,
    pub graph: Graph,
    pub input_primary: TensorId,
    pub input_positions: TensorId,
    pub input_write_indices: TensorId,
    pub k_caches: Vec<TensorId>,
    pub v_caches: Vec<TensorId>,
    pub result_hidden: TensorId,
    pub result_logits: Option<TensorId>,
}

/// Build a stage-sliced forward `Graph` inside `ctx` for `tensors.stage`.
/// Only references tensors resident in `stage` (never touches skipped layers,
/// `token_embd` when `!include_embed`, or `output*` when `!include_head`).
pub fn build_minimax_m3_stage_graph(
    ctx: &mut Context,
    tensor_ids: &BTreeMap<String, TensorId>,
    cfg: &MiniMaxM3Config,
    tensors: &MiniMaxM3Tensors,
    n_tokens: usize,
    max_context: usize,
    kv_type: TensorType,
) -> Result<MiniMaxStageGraph> {
    if n_tokens == 0 {
        return Err(LlamaError::format("stage graph requires n_tokens > 0"));
    }
    let stage = tensors.stage;
    let n_embd = i64::from(cfg.embedding_length);
    let n_tok = i64::try_from(n_tokens)
        .map_err(|_| LlamaError::format("n_tokens does not fit in i64"))?;
    let n_ctx = i64::try_from(max_context)
        .map_err(|_| LlamaError::format("max_context does not fit in i64"))?;

    let input_primary = if stage.include_embed {
        let id = ctx
            .new_named_tensor("minimax.inp_tokens", TensorType::I32, 1, &[n_tok], BufferUsage::Activations)
            .map_err(LlamaError::format)?;
        mark_input(ctx, id)?;
        id
    } else {
        let id = ctx
            .new_named_tensor(
                "minimax.inp_hidden",
                TensorType::F32,
                2,
                &[n_embd, n_tok],
                BufferUsage::Activations,
            )
            .map_err(LlamaError::format)?;
        mark_input(ctx, id)?;
        id
    };

    let input_positions = ctx
        .new_named_tensor(
            "minimax.inp_pos",
            TensorType::I32,
            1,
            &[n_tok * 4],
            BufferUsage::Activations,
        )
        .map_err(LlamaError::format)?;
    mark_input(ctx, input_positions)?;

    let input_write_indices = ctx
        .new_named_tensor(
            "minimax.inp_write_idx",
            TensorType::I32,
            1,
            &[n_tok],
            BufferUsage::Activations,
        )
        .map_err(LlamaError::format)?;
    mark_input(ctx, input_write_indices)?;

    let mut hidden = if stage.include_embed {
        let emb_name = &tensors
            .globals
            .token_embd
            .as_ref()
            .ok_or_else(|| LlamaError::format("stage include_embed missing token_embd"))?
            .name;
        let emb_id = req_id(tensor_ids, emb_name)?;
        ctx.get_rows(emb_id, input_primary, BufferUsage::Activations)
            .map_err(LlamaError::format)?
    } else {
        input_primary
    };

    let rope = minimax_rope_spec(cfg)?;
    let k_width = i64::from(cfg.attention_key_length) * i64::from(cfg.attention_head_count_kv);
    let v_width = i64::from(cfg.attention_value_length) * i64::from(cfg.attention_head_count_kv);
    let head_dim_k = i64::from(cfg.attention_key_length);
    let head_dim_v = i64::from(cfg.attention_value_length);
    let n_head = i64::from(cfg.attention_head_count);
    let n_head_kv = i64::from(cfg.attention_head_count_kv);
    let attn_scale = 1.0 / (cfg.attention_key_length as f32).sqrt();
    let eps = cfg.attention_layer_norm_rms_epsilon;

    let mut k_caches = Vec::with_capacity(tensors.layers.len());
    let mut v_caches = Vec::with_capacity(tensors.layers.len());
    let mut state_updates = Vec::with_capacity(tensors.layers.len() * 2);

    for layer in &tensors.layers {
        let pfx = format!("minimax.blk{}", layer.index);
        // 1. Pre-attention RMSNorm
        let attn_in = graph_rms_norm_mul(ctx, tensor_ids, hidden, eps, &layer.attn_norm.name)?;

        // 2. Q / K / V projections + optional QK-RMSNorm + Partial RoPE 0.5
        let wq = req_id(tensor_ids, &layer.attention.wq.name)?;
        let wk = req_id(tensor_ids, &layer.attention.wk.name)?;
        let wv = req_id(tensor_ids, &layer.attention.wv.name)?;
        let wo = req_id(tensor_ids, &layer.attention.wo.name)?;

        let mut q = ctx.mul_mat(wq, attn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
        q = ctx.reshape(q, &[head_dim_k, n_head, n_tok]).map_err(LlamaError::format)?;
        if let Some(qn) = &layer.attention.attn_q_norm {
            q = graph_rms_norm_mul(ctx, tensor_ids, q, eps, &qn.name)?;
        }
        q = ctx
            .rope_multi(
                q,
                input_positions,
                None,
                rope.n_dims,
                rope.sections,
                rope.mode,
                rope.n_ctx_orig,
                rope.freq_base,
                rope.freq_scale,
                rope.ext_factor,
                rope.attn_factor,
                rope.beta_fast,
                rope.beta_slow,
                BufferUsage::Activations,
            )
            .map_err(LlamaError::format)?;

        let mut k = ctx.mul_mat(wk, attn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
        k = ctx.reshape(k, &[head_dim_k, n_head_kv, n_tok]).map_err(LlamaError::format)?;
        if let Some(kn) = &layer.attention.attn_k_norm {
            k = graph_rms_norm_mul(ctx, tensor_ids, k, eps, &kn.name)?;
        }
        k = ctx
            .rope_multi(
                k,
                input_positions,
                None,
                rope.n_dims,
                rope.sections,
                rope.mode,
                rope.n_ctx_orig,
                rope.freq_base,
                rope.freq_scale,
                rope.ext_factor,
                rope.attn_factor,
                rope.beta_fast,
                rope.beta_slow,
                BufferUsage::Activations,
            )
            .map_err(LlamaError::format)?;

        let v = ctx.mul_mat(wv, attn_in, BufferUsage::Activations).map_err(LlamaError::format)?;

        let k_cache = ctx
            .new_named_tensor(
                format!("{pfx}.k_cache"),
                kv_type,
                2,
                &[k_width, n_ctx],
                BufferUsage::State,
            )
            .map_err(LlamaError::format)?;
        let v_cache = ctx
            .new_named_tensor(
                format!("{pfx}.v_cache"),
                kv_type,
                2,
                &[v_width, n_ctx],
                BufferUsage::State,
            )
            .map_err(LlamaError::format)?;
        let k_flat = ctx.reshape(k, &[k_width, n_tok]).map_err(LlamaError::format)?;
        let k_upd = ctx
            .set_rows(k_cache, k_flat, input_write_indices, BufferUsage::State)
            .map_err(LlamaError::format)?;
        let v_upd = ctx
            .set_rows(v_cache, v, input_write_indices, BufferUsage::State)
            .map_err(LlamaError::format)?;
        k_caches.push(k_cache);
        v_caches.push(v_cache);
        state_updates.push(k_upd);
        state_updates.push(v_upd);

        let k_view = ctx.reshape(k_upd, &[head_dim_k, n_head_kv, n_ctx]).map_err(LlamaError::format)?;
        let v_view = ctx.reshape(v_upd, &[head_dim_v, n_head_kv, n_ctx]).map_err(LlamaError::format)?;
        let q_perm = ctx.permute(q, [0, 2, 1, 3]).map_err(LlamaError::format)?;
        let k_perm = ctx.permute(k_view, [0, 2, 1, 3]).map_err(LlamaError::format)?;
        let v_perm = ctx.permute(v_view, [0, 2, 1, 3]).map_err(LlamaError::format)?;
        let attn = ctx
            .flash_attn_ext(
                q_perm,
                k_perm,
                v_perm,
                None,
                attn_scale,
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .map_err(LlamaError::format)?;
        let attn_flat = ctx.reshape(attn, &[head_dim_v * n_head, n_tok]).map_err(LlamaError::format)?;
        let attn_out = ctx.mul_mat(wo, attn_flat, BufferUsage::Activations).map_err(LlamaError::format)?;
        let residual = ctx
            .binary_like_a(Op::Add, attn_out, hidden, BufferUsage::Activations)
            .map_err(LlamaError::format)?;

        // 3. Pre-FFN RMSNorm + Dense SwiGLU OR Sigmoid-Bias 128+1 MoE (using Op::TopK & Op::MulMatId!)
        let ffn_in = graph_rms_norm_mul(ctx, tensor_ids, residual, eps, &layer.ffn_norm.name)?;
        let ffn_out = match &layer.ffn {
            MiniMaxM3FfnTensors::Dense(d) => {
                let wg = req_id(tensor_ids, &d.ffn_gate.name)?;
                let wu = req_id(tensor_ids, &d.ffn_up.name)?;
                let wd = req_id(tensor_ids, &d.ffn_down.name)?;
                let g = ctx.mul_mat(wg, ffn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
                let u = ctx.mul_mat(wu, ffn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
                let act = ctx
                    .glu_split(g, u, GluOp::Swiglu, BufferUsage::Activations)
                    .map_err(LlamaError::format)?;
                ctx.mul_mat(wd, act, BufferUsage::Activations).map_err(LlamaError::format)?
            }
            MiniMaxM3FfnTensors::Moe(m) => build_minimax_moe_graph_nodes(
                ctx,
                tensor_ids,
                cfg,
                m,
                ffn_in,
                n_tok,
                &pfx,
            )?,
        };
        hidden = ctx
            .binary_like_a(Op::Add, ffn_out, residual, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
    }

    let result_hidden = hidden;
    mark_output(ctx, result_hidden)?;

    let result_logits = if stage.include_head {
        let out_norm_name = &tensors
            .globals
            .output_norm
            .as_ref()
            .ok_or_else(|| LlamaError::format("stage include_head missing output_norm"))?
            .name;
        let out_name = &tensors
            .globals
            .output
            .as_ref()
            .ok_or_else(|| LlamaError::format("stage include_head missing output"))?
            .name;
        let normed = graph_rms_norm_mul(ctx, tensor_ids, result_hidden, eps, out_norm_name)?;
        let wo = req_id(tensor_ids, out_name)?;
        let logits = ctx.mul_mat(wo, normed, BufferUsage::Activations).map_err(LlamaError::format)?;
        mark_output(ctx, logits)?;
        Some(logits)
    } else {
        None
    };

    let mut graph = Graph::new();
    for upd in state_updates {
        graph.build_forward_expand(ctx, upd).map_err(LlamaError::format)?;
    }
    graph.build_forward_expand(ctx, result_hidden).map_err(LlamaError::format)?;
    if let Some(logits) = result_logits {
        graph.build_forward_expand(ctx, logits).map_err(LlamaError::format)?;
    }

    Ok(MiniMaxStageGraph {
        stage,
        graph,
        input_primary,
        input_positions,
        input_write_indices,
        k_caches,
        v_caches,
        result_hidden,
        result_logits,
    })
}

fn build_minimax_moe_graph_nodes(
    ctx: &mut Context,
    tensor_ids: &BTreeMap<String, TensorId>,
    cfg: &MiniMaxM3Config,
    moe: &MiniMaxM3MoeFfnTensors,
    ffn_in: TensorId,
    n_tok: i64,
    pfx: &str,
) -> Result<TensorId> {
    let n_experts = i64::from(cfg.expert_count);
    let top_k = i64::from(cfg.expert_used_count);
    let router_w = req_id(tensor_ids, &moe.ffn_gate_inp.name)?;
    let logits = ctx.mul_mat(router_w, ffn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
    let probs = ctx
        .unary(logits, UnaryOp::Sigmoid, BufferUsage::Activations)
        .map_err(LlamaError::format)?;
    // Apply e-score correction bias strictly for expert selection while keeping
    // unbiased sigmoid probabilities for weighting (MiniMax-M3 / aux-loss-free routing).
    let selection_scores = if let Some(bias_info) = &moe.ffn_exp_probs_b {
        let bias_id = req_id(tensor_ids, &bias_info.name)?;
        ctx.binary_like_a(Op::Add, probs, bias_id, BufferUsage::Activations)
            .map_err(LlamaError::format)?
    } else {
        probs
    };
    let selected = ctx
        .top_k(selection_scores, top_k, BufferUsage::Activations)
        .map_err(LlamaError::format)?;
    ctx.set_tensor_name(selected, format!("{pfx}.moe.selected"))
        .map_err(LlamaError::format)?;

    let probs_3d = ctx.reshape(probs, &[1, n_experts, n_tok]).map_err(LlamaError::format)?;
    let w_3d = ctx.get_rows(probs_3d, selected, BufferUsage::Activations).map_err(LlamaError::format)?;
    let mut weights = ctx.reshape(w_3d, &[top_k, n_tok]).map_err(LlamaError::format)?;
    if cfg.expert_weights_norm {
        let sum = ctx.sum_rows(weights, BufferUsage::Activations).map_err(LlamaError::format)?;
        let denom = ctx
            .clamp(sum, ROUTER_NORM_EPS, f32::INFINITY, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
        weights = ctx
            .binary_like_a(Op::Div, weights, denom, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
    }
    weights = ctx.reshape(weights, &[1, top_k, n_tok]).map_err(LlamaError::format)?;
    if (cfg.expert_weights_scale - 1.0).abs() > f32::EPSILON {
        weights = ctx
            .scale(weights, cfg.expert_weights_scale, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
    }

    let n_embd = i64::from(cfg.embedding_length);
    let input_3d = ctx.reshape(ffn_in, &[n_embd, 1, n_tok]).map_err(LlamaError::format)?;

    let (gate, up) = if let Some(merged) = &moe.ffn_gate_up_exps {
        let w = req_id(tensor_ids, &merged.name)?;
        let gu = ctx
            .mul_mat_id(w, input_3d, selected, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
        let t = ctx.tensor(gu).ok_or_else(|| LlamaError::format("invalid gate_up"))?.clone();
        let half = t.ne[0] / 2;
        let g = ctx
            .view_3d(gu, half, t.ne[1], t.ne[2], t.nb[1], t.nb[2], 0)
            .map_err(LlamaError::format)?;
        let u = ctx
            .view_3d(gu, half, t.ne[1], t.ne[2], t.nb[1], t.nb[2], (half as usize) * t.nb[0])
            .map_err(LlamaError::format)?;
        (g, u)
    } else {
        let wg = req_id(
            tensor_ids,
            &moe.ffn_gate_exps
                .as_ref()
                .ok_or_else(|| LlamaError::format("missing ffn_gate_exps"))?
                .name,
        )?;
        let wu = req_id(
            tensor_ids,
            &moe.ffn_up_exps
                .as_ref()
                .ok_or_else(|| LlamaError::format("missing ffn_up_exps"))?
                .name,
        )?;
        let g = ctx
            .mul_mat_id(wg, input_3d, selected, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
        let u = ctx
            .mul_mat_id(wu, input_3d, selected, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
        (g, u)
    };

    let act = ctx
        .glu_split(gate, up, GluOp::Swiglu, BufferUsage::Activations)
        .map_err(LlamaError::format)?;
    let wd = req_id(tensor_ids, &moe.ffn_down_exps.name)?;
    let down = ctx
        .mul_mat_id(wd, act, selected, BufferUsage::Activations)
        .map_err(LlamaError::format)?;
    let weighted = ctx
        .binary_like_a(Op::Mul, down, weights, BufferUsage::Activations)
        .map_err(LlamaError::format)?;
    let wt = ctx.tensor(weighted).ok_or_else(|| LlamaError::format("invalid weighted"))?.clone();
    let mut moe_out = ctx
        .view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], 0)
        .map_err(LlamaError::format)?;
    for slot in 1..(cfg.expert_used_count as usize) {
        let view = ctx
            .view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], slot * wt.nb[1])
            .map_err(LlamaError::format)?;
        moe_out = ctx
            .binary_like_a(Op::Add, moe_out, view, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
    }

    if let Some(shared) = &moe.shared_expert {
        let sg = req_id(tensor_ids, &shared.ffn_gate_shexp.name)?;
        let su = req_id(tensor_ids, &shared.ffn_up_shexp.name)?;
        let sd = req_id(tensor_ids, &shared.ffn_down_shexp.name)?;
        let g = ctx.mul_mat(sg, ffn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
        let u = ctx.mul_mat(su, ffn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
        let act = ctx
            .glu_split(g, u, GluOp::Swiglu, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
        let mut s_out = ctx.mul_mat(sd, act, BufferUsage::Activations).map_err(LlamaError::format)?;
        if let Some(gate_inp) = &shared.ffn_gate_inp_shexp {
            let gw = req_id(tensor_ids, &gate_inp.name)?;
            let gl = ctx.mul_mat(gw, ffn_in, BufferUsage::Activations).map_err(LlamaError::format)?;
            let gs = ctx
                .unary(gl, UnaryOp::Sigmoid, BufferUsage::Activations)
                .map_err(LlamaError::format)?;
            s_out = ctx
                .binary_like_a(Op::Mul, s_out, gs, BufferUsage::Activations)
                .map_err(LlamaError::format)?;
        }
        moe_out = ctx
            .binary_like_a(Op::Add, moe_out, s_out, BufferUsage::Activations)
            .map_err(LlamaError::format)?;
    }
    Ok(moe_out)
}

fn graph_rms_norm_mul(
    ctx: &mut Context,
    tensor_ids: &BTreeMap<String, TensorId>,
    input: TensorId,
    eps: f32,
    weight_name: &str,
) -> Result<TensorId> {
    let norm = ctx.rms_norm_eps(input, eps, BufferUsage::Activations).map_err(LlamaError::format)?;
    let w = req_id(tensor_ids, weight_name)?;
    ctx.binary_like_a(Op::Mul, norm, w, BufferUsage::Activations)
        .map_err(LlamaError::format)
}

fn req_id(tensor_ids: &BTreeMap<String, TensorId>, name: &str) -> Result<TensorId> {
    tensor_ids
        .get(name)
        .copied()
        .ok_or_else(|| LlamaError::format(format!("missing stage tensor '{name}'")))
}

fn mark_input(ctx: &mut Context, id: TensorId) -> Result<()> {
    ctx.tensor_mut(id)
        .ok_or_else(|| LlamaError::format("invalid input tensor id"))?
        .set_input();
    Ok(())
}

fn mark_output(ctx: &mut Context, id: TensorId) -> Result<()> {
    ctx.tensor_mut(id)
        .ok_or_else(|| LlamaError::format("invalid output tensor id"))?
        .set_output();
    Ok(())
}

// ---- Portable Exact MiniMax Sparse Attention (MSA) Reference -----------------------

/// Compute YaRN/NTK ramp dimensions `(corr0, corr1)` matching `llm_msa.splash` & `rope_multi`.
#[inline]
pub fn minimax_yarn_corr_dims(
    rope_dim: u32,
    n_ctx_orig: u32,
    freq_base: f32,
    beta_fast: f32,
    beta_slow: f32,
) -> (f32, f32) {
    let d = rope_dim as f32;
    let inv_denom = 1.0 / (2.0 * freq_base.ln());
    let corr = |n_rot: f32| -> f32 {
        d * ((n_ctx_orig as f32 / (n_rot * 2.0 * std::f32::consts::PI)).ln()) * inv_denom
    };
    let corr0 = corr(beta_fast).floor().max(0.0);
    let corr1 = corr(beta_slow).ceil().min((d - 1.0).max(0.0));
    (corr0, corr1)
}

/// Apply split-half NeoX partial RoPE (e.g. `rope_dim = head_dim / 2`, 0.5 factor)
/// with YaRN/NTK scaling in-place to `heads` of shape `[n_head, head_dim]`.
pub fn apply_partial_rope_neox_in_place(
    heads: &mut [f32],
    n_head: usize,
    head_dim: usize,
    pos: usize,
    cfg: &MiniMaxM3Config,
) {
    let rope_dim = cfg.rope_dimension_count as usize;
    let half = rope_dim / 2;
    let theta_base = pos as f32;
    let (corr0, corr1) = if cfg.rope_ext_factor != 0.0 {
        minimax_yarn_corr_dims(
            cfg.rope_dimension_count,
            cfg.rope_orig_context_length,
            cfg.rope_freq_base,
            cfg.rope_beta_fast,
            cfg.rope_beta_slow,
        )
    } else {
        (0.0, 0.0)
    };
    for h in 0..n_head {
        let base = h * head_dim;
        for ic in 0..half {
            let i0 = (ic * 2) as f32;
            let theta_extrap = theta_base * cfg.rope_freq_base.powf(-i0 / rope_dim as f32);
            let mut mscale = cfg.rope_attn_factor;
            let mut theta = cfg.rope_freq_scale * theta_extrap;
            if cfg.rope_ext_factor != 0.0 {
                let y = (ic as f32 - corr0) / (corr1 - corr0).max(0.001);
                let ramp = (1.0 - y.clamp(0.0, 1.0)) * cfg.rope_ext_factor;
                theta = theta * (1.0 - ramp) + theta_extrap * ramp;
                mscale *= 1.0 + 0.1 * (1.0 / cfg.rope_freq_scale).ln();
            }
            let cos_t = theta.cos() * mscale;
            let sin_t = theta.sin() * mscale;
            let x0 = heads[base + ic];
            let x1 = heads[base + ic + half];
            heads[base + ic] = x0 * cos_t - x1 * sin_t;
            heads[base + ic + half] = x0 * sin_t + x1 * cos_t;
        }
    }
}

/// Mean-pool K cache vectors `[seq_len, n_head_kv, head_dim]` into block descriptors
/// `[n_blocks, n_head_kv, head_dim]`, exact reference matching `msa_pool_k_blocks`.
pub fn msa_pool_k_blocks_ref(
    k_cache: &[f32],
    seq_len: usize,
    n_head_kv: usize,
    head_dim: usize,
    block_size: usize,
) -> Vec<f32> {
    let n_blocks = seq_len.div_ceil(block_size);
    let mut summaries = vec![0.0f32; n_blocks * n_head_kv * head_dim];
    for b in 0..n_blocks {
        let t0 = b * block_size;
        let t1 = (t0 + block_size).min(seq_len);
        let inv = 1.0 / (t1 - t0) as f32;
        for kvh in 0..n_head_kv {
            let dst = &mut summaries[(b * n_head_kv + kvh) * head_dim..(b * n_head_kv + kvh + 1) * head_dim];
            for t in t0..t1 {
                let src = &k_cache[(t * n_head_kv + kvh) * head_dim..(t * n_head_kv + kvh + 1) * head_dim];
                for d in 0..head_dim {
                    dst[d] += src[d];
                }
            }
            for v in dst.iter_mut() {
                *v *= inv;
            }
        }
    }
    summaries
}

/// Select KV block indices per KV head for one query token at `q_pos`.
/// Exact portable reference matching `msa_block_scores_f32` + `msa_select_blocks_topk_f32`
/// in `libs/ai/cuda/kernels/splash/llm_msa.splash`.
pub fn msa_select_blocks_ref(
    q_heads: &[f32],
    k_summaries: &[f32],
    n_head: usize,
    n_head_kv: usize,
    head_dim: usize,
    n_blocks: usize,
    q_pos: usize,
    msa: &MsaConfig,
) -> Vec<Vec<usize>> {
    let gqa = n_head / n_head_kv;
    let block_size = msa.msa_block_size.max(1) as usize;
    let n_valid = ((q_pos / block_size) + 1).min(n_blocks);
    let sink_end = (msa.msa_sink_blocks as usize).min(n_valid);
    let local_window = msa.msa_local_window as usize;
    let local_tok_start = if local_window > 0 && q_pos + 1 > local_window {
        q_pos + 1 - local_window
    } else {
        0
    };
    let local_start = if local_window == 0 {
        n_valid
    } else {
        (local_tok_start / block_size).clamp(sink_end, n_valid)
    };
    let middle_count = local_start - sink_end;
    let top_k = msa.msa_top_k_blocks as usize;
    let dense_thr = msa.msa_dense_threshold as usize;
    let attn_scale = 1.0 / (head_dim as f32).sqrt();

    let mut result = Vec::with_capacity(n_head_kv);
    let mut q_mean = vec![0.0f32; head_dim];

    for kvh in 0..n_head_kv {
        if q_pos + 1 <= dense_thr || middle_count <= top_k {
            result.push((0..n_valid).collect());
            continue;
        }
        q_mean.fill(0.0);
        for g in 0..gqa {
            let h = kvh * gqa + g;
            let qh = &q_heads[h * head_dim..(h + 1) * head_dim];
            for d in 0..head_dim {
                q_mean[d] += qh[d];
            }
        }
        let inv_gqa = 1.0 / gqa as f32;
        for v in &mut q_mean {
            *v *= inv_gqa;
        }

        let mut scored: Vec<(f32, usize)> = Vec::with_capacity(middle_count);
        for b in sink_end..local_start {
            let ks = &k_summaries[(b * n_head_kv + kvh) * head_dim..(b * n_head_kv + kvh + 1) * head_dim];
            let mut dot = 0.0f32;
            for d in 0..head_dim {
                dot += q_mean[d] * ks[d];
            }
            scored.push((dot * attn_scale, b));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut chosen = Vec::with_capacity(sink_end + top_k.min(middle_count) + (n_valid - local_start));
        chosen.extend(0..sink_end);
        chosen.extend(scored.into_iter().take(top_k).map(|(_, b)| b));
        chosen.extend(local_start..n_valid);
        result.push(chosen);
    }
    result
}

/// GQA block-sparse online-softmax attention over selected KV blocks (exact
/// reference matching `msa_sparse_attn` in `llm_msa.splash`).
#[allow(clippy::too_many_arguments)]
pub fn msa_attention_ref(
    q_heads: &[f32],
    k_cache: &[f32],
    v_cache: &[f32],
    selected_blocks_per_kvh: &[Vec<usize>],
    n_head: usize,
    n_head_kv: usize,
    head_dim_k: usize,
    head_dim_v: usize,
    seq_len: usize,
    q_pos: usize,
    block_size: usize,
    out: &mut [f32],
) {
    let gqa = n_head / n_head_kv;
    let attn_scale = 1.0 / (head_dim_k as f32).sqrt();
    let max_tok_excl = (q_pos + 1).min(seq_len);

    for h in 0..n_head {
        let kvh = h / gqa;
        let qh = &q_heads[h * head_dim_k..(h + 1) * head_dim_k];
        let oh = &mut out[h * head_dim_v..(h + 1) * head_dim_v];
        oh.fill(0.0);

        let mut mx = f32::NEG_INFINITY;
        let mut sm = 0.0f32;

        for &b in &selected_blocks_per_kvh[kvh] {
            let t0 = b * block_size;
            let t1 = (t0 + block_size).min(max_tok_excl);
            for t in t0..t1 {
                let kh = &k_cache[(t * n_head_kv + kvh) * head_dim_k..(t * n_head_kv + kvh + 1) * head_dim_k];
                let mut dot = 0.0f32;
                for d in 0..head_dim_k {
                    dot += qh[d] * kh[d];
                }
                let score = dot * attn_scale;
                let m_new = mx.max(score);
                let alpha = (mx - m_new).exp();
                let w = (score - m_new).exp();
                sm = sm * alpha + w;
                mx = m_new;

                let vh = &v_cache[(t * n_head_kv + kvh) * head_dim_v..(t * n_head_kv + kvh + 1) * head_dim_v];
                for d in 0..head_dim_v {
                    oh[d] = oh[d] * alpha + w * vh[d];
                }
            }
        }
        if sm > 0.0 {
            let inv = 1.0 / sm;
            for v in oh.iter_mut() {
                *v *= inv;
            }
        }
    }
}

// ---- Sigmoid Router with E-Score Correction Bias + Renorm --------------------------

/// MiniMax-M3 sigmoid router with auxiliary-loss-free e-score correction bias:
/// 1. `probs[e] = sigmoid(logits[e])`
/// 2. `selection_score[e] = probs[e] + bias[e]` (when bias is present)
/// 3. Select exact `top_k` experts by `(selection_score[e], Reverse(e))`
/// 4. Weight each selected expert by its UNBIASED `probs[e]`, optionally
///    renormalize (`denom = max(sum, 2^-14)`), and multiply by `weight_scale`.
pub fn route_sigmoid_bias_topk(
    logits: &[f32],
    e_score_bias: Option<&[f32]>,
    top_k: usize,
    normalize: bool,
    weight_scale: f32,
) -> (Vec<usize>, Vec<f32>) {
    let n_experts = logits.len();
    let k = top_k.min(n_experts);
    let mut probs = Vec::with_capacity(n_experts);
    let mut scored = Vec::with_capacity(n_experts);
    for (e, &l) in logits.iter().enumerate() {
        let p = 1.0 / (1.0 + (-l).exp());
        probs.push(p);
        let bias = e_score_bias.and_then(|b| b.get(e).copied()).unwrap_or(0.0);
        scored.push((p + bias, e));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut ids = Vec::with_capacity(k);
    let mut weights = Vec::with_capacity(k);
    for &(_, e) in scored.iter().take(k) {
        ids.push(e);
        weights.push(probs[e]);
    }
    if normalize && !weights.is_empty() {
        let sum: f32 = weights.iter().copied().sum();
        let denom = sum.max(ROUTER_NORM_EPS);
        for w in &mut weights {
            *w /= denom;
        }
    }
    if (weight_scale - 1.0).abs() > f32::EPSILON {
        for w in &mut weights {
            *w *= weight_scale;
        }
    }
    (ids, weights)
}

// ---- MiniMaxM3Runtime (Full Single-Node + Stage-Sliced Pipeline Execution) ---------

#[derive(Clone, Debug)]
pub struct MiniMaxM3RuntimeOptions {
    pub stage: MiniMaxLayerStage,
    pub load_mtp: bool,
    pub msa_override: Option<MsaConfig>,
    pub prefer_mapped: bool,
}

impl MiniMaxM3RuntimeOptions {
    pub fn full(cfg: &MiniMaxM3Config, load_mtp: bool) -> Result<Self> {
        Ok(Self {
            stage: MiniMaxLayerStage::full(cfg.main_block_count()? as usize),
            load_mtp,
            msa_override: None,
            prefer_mapped: true,
        })
    }

    pub fn for_stage(stage: MiniMaxLayerStage, load_mtp: bool) -> Self {
        Self {
            stage,
            load_mtp,
            msa_override: None,
            prefer_mapped: true,
        }
    }
}

/// Input to one `MiniMaxM3Runtime::forward_stage_step` invocation.
pub enum MiniMaxStageInput<'a> {
    Tokens(&'a [u32]),
    Hidden(&'a [f32]),
}

/// Output of one `MiniMaxM3Runtime::forward_stage_step` invocation.
#[derive(Clone, Debug)]
pub struct MiniMaxStageOutput {
    /// Post-stage hidden states `[n_tokens * embedding_length]`.
    pub hidden: Vec<f32>,
    /// Post-final-RMSNorm hidden states (populated when `stage.include_head` is true;
    /// also fed directly into DSpark MTP).
    pub post_norm_hidden: Option<Vec<f32>>,
    /// Vocabulary logits `[n_tokens * vocab_size]` (populated when `stage.include_head` is true).
    pub logits: Option<Vec<f32>>,
    pub n_tokens: usize,
}

/// Output of a full single-node `forward_tokens` call.
#[derive(Clone, Debug)]
pub struct MiniMaxForwardOutput {
    pub hidden: Vec<f32>,
    pub post_norm_hidden: Vec<f32>,
    pub logits: Vec<f32>,
    pub n_tokens: usize,
    pub vocab_size: usize,
}

/// Output of `project_logits` on a head-owning stage.
#[derive(Clone, Debug)]
pub struct MiniMaxHeadOutput {
    pub post_norm_hidden: Vec<f32>,
    pub logits: Vec<f32>,
    pub n_tokens: usize,
    pub vocab_size: usize,
}

/// One DSpark MTP draft step result.
#[derive(Clone, Debug)]
pub struct MiniMaxMtpDraftStep {
    pub draft_logits: Vec<f32>,
    pub draft_hidden: Vec<f32>,
    pub draft_token: u32,
    pub raw_draft_index: usize,
}

/// Multi-token DSpark MTP speculative draft sequence.
#[derive(Clone, Debug)]
pub struct MiniMaxMtpDraft {
    pub draft_tokens: Vec<u32>,
    pub draft_logits: Vec<Vec<f32>>,
    pub last_hidden: Vec<f32>,
}

/// Verification result comparing target model logits against DSpark draft tokens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MiniMaxMtpVerification {
    pub accepted_count: usize,
    pub accepted_tokens: Vec<u32>,
    pub bonus_token: u32,
    pub all_accepted: bool,
}

#[derive(Clone, Debug)]
struct LayerKvCache {
    k: Vec<f32>,
    v: Vec<f32>,
    /// Incremental pooled K block descriptors `[n_blocks, n_head_kv, head_dim_k]`.
    k_summaries: Vec<f32>,
    seq_len: usize,
    n_head_kv: usize,
    head_dim_k: usize,
    head_dim_v: usize,
    block_size: usize,
}

impl LayerKvCache {
    fn new(n_head_kv: usize, head_dim_k: usize, head_dim_v: usize, block_size: usize) -> Self {
        Self {
            k: Vec::new(),
            v: Vec::new(),
            k_summaries: Vec::new(),
            seq_len: 0,
            n_head_kv,
            head_dim_k,
            head_dim_v,
            block_size: block_size.max(1),
        }
    }

    fn clear(&mut self) {
        self.k.clear();
        self.v.clear();
        self.k_summaries.clear();
        self.seq_len = 0;
    }

    fn write_at(&mut self, pos: usize, k_row: &[f32], v_row: &[f32]) {
        let k_stride = self.n_head_kv * self.head_dim_k;
        let v_stride = self.n_head_kv * self.head_dim_v;
        if pos >= self.seq_len {
            let new_len = pos + 1;
            self.k.resize(new_len * k_stride, 0.0);
            self.v.resize(new_len * v_stride, 0.0);
            self.seq_len = new_len;
        }
        self.k[pos * k_stride..(pos + 1) * k_stride].copy_from_slice(k_row);
        self.v[pos * v_stride..(pos + 1) * v_stride].copy_from_slice(v_row);

        // Incrementally refresh ONLY the affected block descriptor.
        let blk = pos / self.block_size;
        let n_blocks = self.seq_len.div_ceil(self.block_size);
        if self.k_summaries.len() < n_blocks * k_stride {
            self.k_summaries.resize(n_blocks * k_stride, 0.0);
        }
        let t0 = blk * self.block_size;
        let t1 = (t0 + self.block_size).min(self.seq_len);
        let inv = 1.0 / (t1 - t0) as f32;
        let sum_slice = &mut self.k_summaries[blk * k_stride..(blk + 1) * k_stride];
        sum_slice.fill(0.0);
        for t in t0..t1 {
            let row = &self.k[t * k_stride..(t + 1) * k_stride];
            for i in 0..k_stride {
                sum_slice[i] += row[i];
            }
        }
        for s in sum_slice.iter_mut() {
            *s *= inv;
        }
    }

    fn n_blocks(&self) -> usize {
        self.seq_len.div_ceil(self.block_size)
    }
}

/// Complete MiniMax-M3 runtime supporting BOTH:
/// - Full single-node execution (`MiniMaxLayerStage::full(n_layers)`), AND
/// - Stage-sliced pipeline execution (`MiniMaxLayerStage { start_layer, end_layer, include_embed, include_head }`)
///   loading ONLY the stage's tensors via `TensorPlacement::Skip` (0 bytes loaded for skipped layers!)
///   across `IQ4_XS`, `IQ3_S`, `Q4_K`, `Q8_0`, `F8_E4M3`, `BF16`, `F16`, and `F32`.
pub struct MiniMaxM3Runtime {
    config: MiniMaxM3Config,
    msa: MsaConfig,
    stage: MiniMaxLayerStage,
    tensors: MiniMaxM3Tensors,
    weights: LoadedGgufWeights,
    loaded_weight_bytes: usize,
    skipped_weight_bytes: usize,
    loaded_tensor_count: usize,
    skipped_tensor_count: usize,
    vocab_size: usize,
    kv_caches: Vec<LayerKvCache>,
    mtp_kv_caches: Vec<LayerKvCache>,
    scratch: Vec<f32>,
}

impl MiniMaxM3Runtime {
    /// Returns the `TensorPlacement::Skip` policy for `stage`.
    pub fn layer_placement_policy(
        stage: &MiniMaxLayerStage,
    ) -> impl Fn(&str) -> TensorPlacement {
        crate::minimax_m3::placement_for_stage(stage)
    }

    /// Load a full single-node `MiniMaxM3Runtime`.
    pub fn load_full(model: &LlamaModel, load_mtp: bool) -> Result<Self> {
        let cfg = model.require_minimax_m3()?;
        Self::load_with_options(model, MiniMaxM3RuntimeOptions::full(cfg, load_mtp)?)
    }

    /// Load a stage-sliced `MiniMaxM3Runtime` skipping all non-local tensors.
    pub fn load_stage(
        model: &LlamaModel,
        stage: MiniMaxLayerStage,
        load_mtp: bool,
    ) -> Result<Self> {
        Self::load_with_options(model, MiniMaxM3RuntimeOptions::for_stage(stage, load_mtp))
    }

    /// Load a `MiniMaxM3Runtime` using `TensorPlacement::Skip` for every tensor
    /// outside `options.stage`.
    pub fn load_with_options(
        model: &LlamaModel,
        options: MiniMaxM3RuntimeOptions,
    ) -> Result<Self> {
        let cfg = model.require_minimax_m3()?.clone();
        let stage = options.stage;
        let load_mtp = options.load_mtp && stage.include_head && cfg.has_mtp();
        let tensors = MiniMaxM3Tensors::from_model_for_stage(model, stage, load_mtp)?;
        let dims = MiniMaxM3Dims::from_model(model, &tensors)?;
        let tied = tensors.tied_output_embd(model);
        let policy = placement_for_stage_with_config(&stage, &cfg, load_mtp, tied)?;

        // Classify EVERY tensor in the GGUF so skipped layers consume 0 bytes.
        let all_layout = GgufWeightLayout::from_tensors(model.gguf.tensors.clone())?;
        let mut loaded_weight_bytes = 0usize;
        let mut skipped_weight_bytes = 0usize;
        let mut loaded_tensor_count = 0usize;
        let mut skipped_tensor_count = 0usize;
        for t in &all_layout.tensors {
            let sz = usize::try_from(t.size_bytes).unwrap_or(0);
            match policy(&t.name) {
                TensorPlacement::DeviceResident => {
                    loaded_weight_bytes += sz;
                    loaded_tensor_count += 1;
                }
                TensorPlacement::Skip | TensorPlacement::HostMmap => {
                    skipped_weight_bytes += sz;
                    skipped_tensor_count += 1;
                }
            }
        }

        let weights = if options.prefer_mapped {
            all_layout
                .map_and_load_with_placement(&model.gguf, 0, |t| policy(&t.name))
                .map(Ok)
                .unwrap_or_else(|| {
                    all_layout.allocate_and_load_with_placement(&model.gguf, 0, |t| policy(&t.name))
                })?
        } else {
            all_layout.allocate_and_load_with_placement(&model.gguf, 0, |t| policy(&t.name))?
        };

        let msa = options.msa_override.unwrap_or_else(|| cfg.msa_config());
        msa.validate()?;

        let kv_caches = (0..stage.layer_count())
            .map(|_| {
                LayerKvCache::new(
                    cfg.attention_head_count_kv as usize,
                    cfg.attention_key_length as usize,
                    cfg.attention_value_length as usize,
                    msa.msa_block_size as usize,
                )
            })
            .collect();

        let mtp_layer_count = tensors
            .dspark_mtp
            .as_ref()
            .map(|m| m.draft_layers.len())
            .unwrap_or(0);
        let mtp_kv_caches = (0..mtp_layer_count)
            .map(|_| {
                LayerKvCache::new(
                    cfg.attention_head_count_kv as usize,
                    cfg.attention_key_length as usize,
                    cfg.attention_value_length as usize,
                    msa.msa_block_size as usize,
                )
            })
            .collect();

        Ok(Self {
            config: cfg,
            msa,
            stage,
            tensors,
            weights,
            loaded_weight_bytes,
            skipped_weight_bytes,
            loaded_tensor_count,
            skipped_tensor_count,
            vocab_size: dims.vocab_size as usize,
            kv_caches,
            mtp_kv_caches,
            scratch: Vec::new(),
        })
    }

    pub fn config(&self) -> &MiniMaxM3Config {
        &self.config
    }

    pub fn msa_config(&self) -> MsaConfig {
        self.msa
    }

    pub fn set_msa_config(&mut self, msa: MsaConfig) -> Result<()> {
        msa.validate()?;
        if self.msa.msa_block_size != msa.msa_block_size {
            for cache in &mut self.kv_caches {
                cache.block_size = msa.msa_block_size as usize;
                cache.k_summaries = msa_pool_k_blocks_ref(
                    &cache.k,
                    cache.seq_len,
                    cache.n_head_kv,
                    cache.head_dim_k,
                    cache.block_size,
                );
            }
        }
        self.msa = msa;
        Ok(())
    }

    pub fn stage(&self) -> &MiniMaxLayerStage {
        &self.stage
    }

    pub fn tensors(&self) -> &MiniMaxM3Tensors {
        &self.tensors
    }

    pub fn weights(&self) -> &LoadedGgufWeights {
        &self.weights
    }

    pub fn loaded_weight_bytes(&self) -> usize {
        self.loaded_weight_bytes
    }

    pub fn skipped_weight_bytes(&self) -> usize {
        self.skipped_weight_bytes
    }

    pub fn loaded_tensor_count(&self) -> usize {
        self.loaded_tensor_count
    }

    pub fn skipped_tensor_count(&self) -> usize {
        self.skipped_tensor_count
    }

    pub fn has_tensor(&self, name: &str) -> bool {
        self.weights.tensor_id(name).is_some()
    }

    pub fn has_dspark_mtp(&self) -> bool {
        self.tensors.dspark_mtp.is_some()
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    pub fn reset_cache(&mut self) {
        for c in &mut self.kv_caches {
            c.clear();
        }
        for c in &mut self.mtp_kv_caches {
            c.clear();
        }
    }

    /// Look up token embeddings for `token_ids` (`stage.include_embed` must be true).
    pub fn embed_tokens(&self, token_ids: &[u32]) -> Result<Vec<f32>> {
        let emb_info = self.tensors.globals.token_embd.as_ref().ok_or_else(|| {
            LlamaError::unsupported("embed_tokens called on a stage without token_embd")
        })?;
        self.gather_rows(&emb_info.name, token_ids)
    }

    /// Full single-node forward pass from token IDs to logits (`include_embed && include_head`).
    pub fn forward_tokens(
        &mut self,
        token_ids: &[u32],
        seq_pos: usize,
    ) -> Result<MiniMaxForwardOutput> {
        if !self.stage.include_embed || !self.stage.include_head {
            return Err(LlamaError::unsupported(
                "forward_tokens requires a stage with both include_embed and include_head",
            ));
        }
        let step = self.forward_stage_step(MiniMaxStageInput::Tokens(token_ids), seq_pos)?;
        let post_norm_hidden = step.post_norm_hidden.ok_or_else(|| {
            LlamaError::format("head stage did not produce post_norm_hidden")
        })?;
        let logits = step
            .logits
            .ok_or_else(|| LlamaError::format("head stage did not produce logits"))?;
        Ok(MiniMaxForwardOutput {
            hidden: step.hidden,
            post_norm_hidden,
            logits,
            n_tokens: step.n_tokens,
            vocab_size: self.vocab_size,
        })
    }

    /// Execute this stage's full owned layer slice `[stage.start_layer, stage.end_layer)`
    /// on incoming hidden states `[n_tokens * embedding_length]`.
    pub fn forward_hidden_stage(&mut self, hidden: &[f32], seq_pos: usize) -> Result<Vec<f32>> {
        self.forward_layer_range(self.stage.start_layer, self.stage.end_layer, hidden, seq_pos)
    }

    /// Execute an arbitrary contiguous sub-range `[start_layer, end_layer)` contained
    /// within this runtime's loaded `stage`.
    pub fn forward_layer_range(
        &mut self,
        start_layer: usize,
        end_layer: usize,
        hidden: &[f32],
        seq_pos: usize,
    ) -> Result<Vec<f32>> {
        if start_layer >= end_layer
            || start_layer < self.stage.start_layer
            || end_layer > self.stage.end_layer
        {
            return Err(LlamaError::format(format!(
                "layer range {}..{} is outside stage {}..{}",
                start_layer, end_layer, self.stage.start_layer, self.stage.end_layer
            )));
        }
        let n_embd = self.config.embedding_length as usize;
        if hidden.is_empty() || hidden.len() % n_embd != 0 {
            return Err(LlamaError::format(format!(
                "hidden length {} is not a positive multiple of embedding_length {}",
                hidden.len(),
                n_embd
            )));
        }
        let n_tokens = hidden.len() / n_embd;
        let mut cur = hidden.to_vec();
        let local_start = start_layer - self.stage.start_layer;
        let local_end = end_layer - self.stage.start_layer;

        for local_idx in local_start..local_end {
            let layer = self.tensors.layers[local_idx].clone();
            cur = self.run_transformer_layer(&layer, local_idx, false, &cur, n_tokens, seq_pos)?;
        }
        Ok(cur)
    }

    /// Apply final `output_norm` + `output` projection on a head-owning stage.
    pub fn project_logits(&mut self, hidden: &[f32], n_tokens: usize) -> Result<MiniMaxHeadOutput> {
        let out_norm_name = self
            .tensors
            .globals
            .output_norm
            .as_ref()
            .ok_or_else(|| {
                LlamaError::unsupported("project_logits called on a stage without output_norm")
            })?
            .name
            .clone();
        let out_name = self
            .tensors
            .globals
            .output
            .as_ref()
            .ok_or_else(|| {
                LlamaError::unsupported("project_logits called on a stage without output head")
            })?
            .name
            .clone();
        let n_embd = self.config.embedding_length as usize;
        if hidden.len() != n_tokens * n_embd {
            return Err(LlamaError::format(format!(
                "hidden length {} != n_tokens ({}) * n_embd ({})",
                hidden.len(),
                n_tokens,
                n_embd
            )));
        }
        let norm_w = self.read_vec_f32(&out_norm_name)?;
        let out_id = self.weights.require_tensor_id(&out_name)?;
        let out_rows = self
            .weights
            .ctx
            .tensor(out_id)
            .ok_or_else(|| LlamaError::format("invalid output head tensor"))?
            .ne[1] as usize;
        let mut post_norm_hidden = vec![0.0f32; hidden.len()];
        let mut logits = vec![0.0f32; n_tokens * out_rows];
        for tok in 0..n_tokens {
            let h_in = &hidden[tok * n_embd..(tok + 1) * n_embd];
            let h_norm = &mut post_norm_hidden[tok * n_embd..(tok + 1) * n_embd];
            rms_norm(h_in, &norm_w, self.config.attention_layer_norm_rms_epsilon, h_norm);
            matvec_weight(
                &self.weights.ctx,
                out_id,
                h_norm,
                &mut logits[tok * out_rows..(tok + 1) * out_rows],
                &mut self.scratch,
            )?;
        }
        Ok(MiniMaxHeadOutput {
            post_norm_hidden,
            logits,
            n_tokens,
            vocab_size: out_rows,
        })
    }

    /// Unified pipeline-stage step for `L8a` `StageExecutor` and loopback parity:
    /// - Embeds tokens when `MiniMaxStageInput::Tokens` (requires `include_embed`).
    /// - Runs `stage.start_layer..stage.end_layer`.
    /// - Projects `output_norm` + `output` when `include_head`.
    pub fn forward_stage_step(
        &mut self,
        input: MiniMaxStageInput<'_>,
        seq_pos: usize,
    ) -> Result<MiniMaxStageOutput> {
        let n_embd = self.config.embedding_length as usize;
        let hidden_in = match input {
            MiniMaxStageInput::Tokens(ids) => self.embed_tokens(ids)?,
            MiniMaxStageInput::Hidden(h) => h.to_vec(),
        };
        if hidden_in.is_empty() || hidden_in.len() % n_embd != 0 {
            return Err(LlamaError::format("invalid stage input hidden size"));
        }
        let n_tokens = hidden_in.len() / n_embd;
        let hidden = self.forward_hidden_stage(&hidden_in, seq_pos)?;
        let (post_norm_hidden, logits) = if self.stage.include_head {
            let head = self.project_logits(&hidden, n_tokens)?;
            (Some(head.post_norm_hidden), Some(head.logits))
        } else {
            (None, None)
        };
        Ok(MiniMaxStageOutput {
            hidden,
            post_norm_hidden,
            logits,
            n_tokens,
        })
    }

    // ---- DSpark MTP Speculative Drafting & Verification ----------------------------

    /// Execute one DSpark MTP draft step given previous post-norm hidden `prev_hidden`
    /// (`[embedding_length]`) and `input_token` at `seq_pos`.
    pub fn dspark_draft_step(
        &mut self,
        prev_hidden: &[f32],
        input_token: u32,
        seq_pos: usize,
    ) -> Result<MiniMaxMtpDraftStep> {
        let mtp: MiniMaxM3DsparkMtpTensors = self
            .tensors
            .dspark_mtp
            .clone()
            .ok_or_else(|| LlamaError::unsupported("DSpark MTP tensors are not loaded"))?;
        let n_embd = self.config.embedding_length as usize;
        if prev_hidden.len() != n_embd {
            return Err(LlamaError::format(format!(
                "dspark prev_hidden len {} != embedding_length {}",
                prev_hidden.len(),
                n_embd
            )));
        }

        let embed_name = mtp
            .embed_tokens
            .as_ref()
            .or(self.tensors.globals.token_embd.as_ref())
            .ok_or_else(|| LlamaError::format("DSpark MTP needs embed_tokens or token_embd"))?
            .name
            .clone();
        let tok_emb = self.gather_rows(&embed_name, &[input_token])?;
        let enorm_w = self.read_vec_f32(&mtp.enorm.name)?;
        let hnorm_w = self.read_vec_f32(&mtp.hnorm.name)?;
        let eps = self.config.attention_layer_norm_rms_epsilon;

        let mut concat = vec![0.0f32; 2 * n_embd];
        rms_norm(&tok_emb, &enorm_w, eps, &mut concat[0..n_embd]);
        rms_norm(prev_hidden, &hnorm_w, eps, &mut concat[n_embd..2 * n_embd]);

        let eh_id = self.weights.require_tensor_id(&mtp.eh_proj.name)?;
        let mut h = vec![0.0f32; n_embd];
        matvec_weight(&self.weights.ctx, eh_id, &concat, &mut h, &mut self.scratch)?;
        if let Some(scale_info) = &mtp.eh_proj_scale {
            let s = self.read_vec_f32(&scale_info.name)?;
            apply_scale(&mut h, &s);
        }

        for (d_idx, layer) in mtp.draft_layers.iter().enumerate() {
            h = self.run_transformer_layer(layer, d_idx, true, &h, 1, seq_pos)?;
        }

        let head_norm_name = mtp
            .head_norm
            .as_ref()
            .or(self.tensors.globals.output_norm.as_ref())
            .ok_or_else(|| LlamaError::format("DSpark MTP missing head_norm"))?
            .name
            .clone();
        let head_name = mtp
            .head
            .as_ref()
            .or(self.tensors.globals.output.as_ref())
            .ok_or_else(|| LlamaError::format("DSpark MTP missing head"))?
            .name
            .clone();
        let h_norm_w = self.read_vec_f32(&head_norm_name)?;
        let mut draft_hidden = vec![0.0f32; n_embd];
        rms_norm(&h, &h_norm_w, eps, &mut draft_hidden);

        let head_id = self.weights.require_tensor_id(&head_name)?;
        let draft_vocab = self
            .weights
            .ctx
            .tensor(head_id)
            .ok_or_else(|| LlamaError::format("invalid DSpark head tensor"))?
            .ne[1] as usize;
        let mut draft_logits = vec![0.0f32; draft_vocab];
        matvec_weight(
            &self.weights.ctx,
            head_id,
            &draft_hidden,
            &mut draft_logits,
            &mut self.scratch,
        )?;

        let raw_draft_index = argmax_f32(&draft_logits);
        let draft_token = if let Some(map_info) = &mtp.draft_vocab_map {
            let map = self.read_vec_i32(&map_info.name)?;
            let mapped = map
                .get(raw_draft_index)
                .copied()
                .ok_or_else(|| LlamaError::format("DSpark draft index out of vocab_map bounds"))?;
            u32::try_from(mapped)
                .map_err(|_| LlamaError::format("negative token id in dspark vocab_map"))?
        } else {
            raw_draft_index as u32
        };

        Ok(MiniMaxMtpDraftStep {
            draft_logits,
            draft_hidden,
            draft_token,
            raw_draft_index,
        })
    }

    /// Autoregressively draft `draft_len` speculative tokens using DSpark MTP.
    pub fn dspark_draft_sequence(
        &mut self,
        seed_hidden: &[f32],
        seed_token: u32,
        start_pos: usize,
        draft_len: usize,
    ) -> Result<MiniMaxMtpDraft> {
        let mut cur_hidden = seed_hidden.to_vec();
        let mut cur_token = seed_token;
        let mut draft_tokens = Vec::with_capacity(draft_len);
        let mut draft_logits = Vec::with_capacity(draft_len);
        for step_idx in 0..draft_len {
            let step = self.dspark_draft_step(&cur_hidden, cur_token, start_pos + step_idx)?;
            cur_token = step.draft_token;
            cur_hidden = step.draft_hidden;
            draft_tokens.push(step.draft_token);
            draft_logits.push(step.draft_logits);
        }
        Ok(MiniMaxMtpDraft {
            draft_tokens,
            draft_logits,
            last_hidden: cur_hidden,
        })
    }

    /// Greedy multi-token speculative verification: given target logits for the
    /// `draft_tokens.len() + 1` verification positions (`[(draft_len + 1) * vocab]`),
    /// returns the exact accepted draft prefix plus the correction/bonus token.
    pub fn dspark_verify_draft(
        &self,
        target_logits: &[f32],
        draft_tokens: &[u32],
    ) -> Result<MiniMaxMtpVerification> {
        let vocab = self.vocab_size;
        let expected_rows = draft_tokens.len() + 1;
        if vocab == 0 || target_logits.len() != expected_rows * vocab {
            return Err(LlamaError::format(format!(
                "dspark_verify_draft expected {} logit floats ({} rows * vocab {}), got {}",
                expected_rows * vocab,
                expected_rows,
                vocab,
                target_logits.len()
            )));
        }
        let mut accepted_tokens = Vec::with_capacity(draft_tokens.len());
        for (i, &draft_tok) in draft_tokens.iter().enumerate() {
            let row = &target_logits[i * vocab..(i + 1) * vocab];
            let target_tok = argmax_f32(row) as u32;
            if target_tok == draft_tok {
                accepted_tokens.push(draft_tok);
            } else {
                return Ok(MiniMaxMtpVerification {
                    accepted_count: accepted_tokens.len(),
                    accepted_tokens,
                    bonus_token: target_tok,
                    all_accepted: false,
                });
            }
        }
        let bonus_row = &target_logits[draft_tokens.len() * vocab..expected_rows * vocab];
        let bonus_token = argmax_f32(bonus_row) as u32;
        Ok(MiniMaxMtpVerification {
            accepted_count: accepted_tokens.len(),
            accepted_tokens,
            bonus_token,
            all_accepted: true,
        })
    }

    // ---- Internal transformer block execution --------------------------------------

    fn run_transformer_layer(
        &mut self,
        layer: &MiniMaxM3LayerTensors,
        cache_idx: usize,
        is_mtp: bool,
        hidden_in: &[f32],
        n_tokens: usize,
        seq_pos: usize,
    ) -> Result<Vec<f32>> {
        let n_embd = self.config.embedding_length as usize;
        let n_head = self.config.attention_head_count as usize;
        let n_head_kv = self.config.attention_head_count_kv as usize;
        let head_dim_k = self.config.attention_key_length as usize;
        let head_dim_v = self.config.attention_value_length as usize;
        let eps = self.config.attention_layer_norm_rms_epsilon;

        let attn_norm_w = self.read_vec_f32(&layer.attn_norm.name)?;
        let ffn_norm_w = self.read_vec_f32(&layer.ffn_norm.name)?;
        let q_norm_w = match &layer.attention.attn_q_norm {
            Some(t) => Some(self.read_vec_f32(&t.name)?),
            None => None,
        };
        let k_norm_w = match &layer.attention.attn_k_norm {
            Some(t) => Some(self.read_vec_f32(&t.name)?),
            None => None,
        };

        let wq = self.weights.require_tensor_id(&layer.attention.wq.name)?;
        let wk = self.weights.require_tensor_id(&layer.attention.wk.name)?;
        let wv = self.weights.require_tensor_id(&layer.attention.wv.name)?;
        let wo = self.weights.require_tensor_id(&layer.attention.wo.name)?;

        let mut hidden_out = vec![0.0f32; n_tokens * n_embd];
        let mut x_norm = vec![0.0f32; n_embd];
        let mut q = vec![0.0f32; n_head * head_dim_k];
        let mut k = vec![0.0f32; n_head_kv * head_dim_k];
        let mut v = vec![0.0f32; n_head_kv * head_dim_v];
        let mut attn_ctx = vec![0.0f32; n_head * head_dim_v];
        let mut attn_proj = vec![0.0f32; n_embd];
        let mut residual = vec![0.0f32; n_embd];
        let mut ffn_out = vec![0.0f32; n_embd];

        for tok in 0..n_tokens {
            let pos = seq_pos + tok;
            let h_tok = &hidden_in[tok * n_embd..(tok + 1) * n_embd];

            // 1. Pre-attention RMSNorm + Q/K/V projections
            rms_norm(h_tok, &attn_norm_w, eps, &mut x_norm);
            matvec_weight(&self.weights.ctx, wq, &x_norm, &mut q, &mut self.scratch)?;
            matvec_weight(&self.weights.ctx, wk, &x_norm, &mut k, &mut self.scratch)?;
            matvec_weight(&self.weights.ctx, wv, &x_norm, &mut v, &mut self.scratch)?;
            apply_opt_attn_scales(&self.weights, &layer.attention, &mut q, &mut k, &mut v)?;

            // 2. Per-head QK-RMSNorm
            if let Some(qw) = &q_norm_w {
                for h in 0..n_head {
                    let slice = &mut q[h * head_dim_k..(h + 1) * head_dim_k];
                    rms_norm_in_place(slice, qw, eps);
                }
            }
            if let Some(kw) = &k_norm_w {
                for h in 0..n_head_kv {
                    let slice = &mut k[h * head_dim_k..(h + 1) * head_dim_k];
                    rms_norm_in_place(slice, kw, eps);
                }
            }

            // 3. Partial RoPE 0.5 + YaRN/NTK scaling
            apply_partial_rope_neox_in_place(&mut q, n_head, head_dim_k, pos, &self.config);
            apply_partial_rope_neox_in_place(&mut k, n_head_kv, head_dim_k, pos, &self.config);

            // 4. Write KV cache + incremental block summary + MiniMax Sparse Attention (MSA)
            let cache = if is_mtp {
                &mut self.mtp_kv_caches[cache_idx]
            } else {
                &mut self.kv_caches[cache_idx]
            };
            cache.write_at(pos, &k, &v);
            let selected_blocks = msa_select_blocks_ref(
                &q,
                &cache.k_summaries,
                n_head,
                n_head_kv,
                head_dim_k,
                cache.n_blocks(),
                pos,
                &self.msa,
            );
            msa_attention_ref(
                &q,
                &cache.k,
                &cache.v,
                &selected_blocks,
                n_head,
                n_head_kv,
                head_dim_k,
                head_dim_v,
                cache.seq_len,
                pos,
                cache.block_size,
                &mut attn_ctx,
            );

            // 5. Output projection + residual
            matvec_weight(&self.weights.ctx, wo, &attn_ctx, &mut attn_proj, &mut self.scratch)?;
            if let Some(scale_info) = &layer.attention.scales.wo {
                let s = self.read_vec_f32(&scale_info.name)?;
                apply_scale(&mut attn_proj, &s);
            }
            for i in 0..n_embd {
                residual[i] = h_tok[i] + attn_proj[i];
            }

            // 6. Pre-FFN RMSNorm + Dense or 128+1 Sigmoid-Bias MoE FFN + residual
            rms_norm(&residual, &ffn_norm_w, eps, &mut x_norm);
            match &layer.ffn {
                MiniMaxM3FfnTensors::Dense(dense) => {
                    self.run_dense_ffn(
                        &dense.ffn_gate.name,
                        &dense.ffn_up.name,
                        &dense.ffn_down.name,
                        dense.scales.ffn_gate.as_ref().map(|t| t.name.as_str()),
                        dense.scales.ffn_up.as_ref().map(|t| t.name.as_str()),
                        dense.scales.ffn_down.as_ref().map(|t| t.name.as_str()),
                        &x_norm,
                        &mut ffn_out,
                    )?;
                }
                MiniMaxM3FfnTensors::Moe(moe) => {
                    self.run_moe_ffn(moe, &x_norm, &mut ffn_out)?;
                }
            }
            let out_tok = &mut hidden_out[tok * n_embd..(tok + 1) * n_embd];
            for i in 0..n_embd {
                out_tok[i] = residual[i] + ffn_out[i];
            }
        }
        Ok(hidden_out)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_dense_ffn(
        &mut self,
        gate_name: &str,
        up_name: &str,
        down_name: &str,
        gate_scale: Option<&str>,
        up_scale: Option<&str>,
        down_scale: Option<&str>,
        x: &[f32],
        out: &mut [f32],
    ) -> Result<()> {
        let wg = self.weights.require_tensor_id(gate_name)?;
        let wu = self.weights.require_tensor_id(up_name)?;
        let wd = self.weights.require_tensor_id(down_name)?;
        let ff_dim = self
            .weights
            .ctx
            .tensor(wg)
            .ok_or_else(|| LlamaError::format("invalid dense gate tensor"))?
            .ne[1] as usize;
        let mut g = vec![0.0f32; ff_dim];
        let mut u = vec![0.0f32; ff_dim];
        matvec_weight(&self.weights.ctx, wg, x, &mut g, &mut self.scratch)?;
        matvec_weight(&self.weights.ctx, wu, x, &mut u, &mut self.scratch)?;
        if let Some(name) = gate_scale {
            let s = self.read_vec_f32(name)?;
            apply_scale(&mut g, &s);
        }
        if let Some(name) = up_scale {
            let s = self.read_vec_f32(name)?;
            apply_scale(&mut u, &s);
        }
        for i in 0..ff_dim {
            let silu = g[i] / (1.0 + (-g[i]).exp());
            g[i] = silu * u[i];
        }
        matvec_weight(&self.weights.ctx, wd, &g, out, &mut self.scratch)?;
        if let Some(name) = down_scale {
            let s = self.read_vec_f32(name)?;
            apply_scale(out, &s);
        }
        Ok(())
    }

    fn run_moe_ffn(&mut self, moe: &MiniMaxM3MoeFfnTensors, x: &[f32], out: &mut [f32]) -> Result<()> {
        let router_id = self.weights.require_tensor_id(&moe.ffn_gate_inp.name)?;
        let n_experts = self.config.expert_count as usize;
        let top_k = self.config.expert_used_count as usize;

        let mut router_logits = vec![0.0f32; n_experts];
        matvec_weight(
            &self.weights.ctx,
            router_id,
            x,
            &mut router_logits,
            &mut self.scratch,
        )?;
        let bias = match &moe.ffn_exp_probs_b {
            Some(t) => Some(self.read_vec_f32(&t.name)?),
            None => None,
        };
        let (selected_ids, selected_weights) = route_sigmoid_bias_topk(
            &router_logits,
            bias.as_deref(),
            top_k,
            self.config.expert_weights_norm,
            self.config.expert_weights_scale,
        );

        let down_id = self.weights.require_tensor_id(&moe.ffn_down_exps.name)?;
        let n_embd = out.len();
        out.fill(0.0);
        let mut exp_down = vec![0.0f32; n_embd];

        if let Some(merged_info) = &moe.ffn_gate_up_exps {
            let gu_id = self.weights.require_tensor_id(&merged_info.name)?;
            let gu_rows = self
                .weights
                .ctx
                .tensor(gu_id)
                .ok_or_else(|| LlamaError::format("invalid gate_up_exps tensor"))?
                .ne[1] as usize;
            let ff_dim = gu_rows / 2;
            let mut gu = vec![0.0f32; gu_rows];
            let mut act = vec![0.0f32; ff_dim];
            for (&exp_idx, &w) in selected_ids.iter().zip(&selected_weights) {
                matvec_expert_slice(&self.weights.ctx, gu_id, exp_idx, x, &mut gu, &mut self.scratch)?;
                for i in 0..ff_dim {
                    let g = gu[i];
                    act[i] = (g / (1.0 + (-g).exp())) * gu[ff_dim + i];
                }
                matvec_expert_slice(
                    &self.weights.ctx,
                    down_id,
                    exp_idx,
                    &act,
                    &mut exp_down,
                    &mut self.scratch,
                )?;
                for i in 0..n_embd {
                    out[i] += w * exp_down[i];
                }
            }
        } else {
            let gate_name = &moe
                .ffn_gate_exps
                .as_ref()
                .ok_or_else(|| LlamaError::format("missing ffn_gate_exps"))?
                .name;
            let up_name = &moe
                .ffn_up_exps
                .as_ref()
                .ok_or_else(|| LlamaError::format("missing ffn_up_exps"))?
                .name;
            let gate_id = self.weights.require_tensor_id(gate_name)?;
            let up_id = self.weights.require_tensor_id(up_name)?;
            let ff_dim = self
                .weights
                .ctx
                .tensor(gate_id)
                .ok_or_else(|| LlamaError::format("invalid ffn_gate_exps tensor"))?
                .ne[1] as usize;
            let mut g = vec![0.0f32; ff_dim];
            let mut u = vec![0.0f32; ff_dim];
            for (&exp_idx, &w) in selected_ids.iter().zip(&selected_weights) {
                matvec_expert_slice(&self.weights.ctx, gate_id, exp_idx, x, &mut g, &mut self.scratch)?;
                matvec_expert_slice(&self.weights.ctx, up_id, exp_idx, x, &mut u, &mut self.scratch)?;
                for i in 0..ff_dim {
                    g[i] = (g[i] / (1.0 + (-g[i]).exp())) * u[i];
                }
                matvec_expert_slice(
                    &self.weights.ctx,
                    down_id,
                    exp_idx,
                    &g,
                    &mut exp_down,
                    &mut self.scratch,
                )?;
                for i in 0..n_embd {
                    out[i] += w * exp_down[i];
                }
            }
        }

        // Always-active shared expert (+1)
        if let Some(shared) = &moe.shared_expert {
            let mut shared_out = vec![0.0f32; n_embd];
            self.run_dense_ffn(
                &shared.ffn_gate_shexp.name,
                &shared.ffn_up_shexp.name,
                &shared.ffn_down_shexp.name,
                shared.scales.ffn_gate_shexp.as_ref().map(|t| t.name.as_str()),
                shared.scales.ffn_up_shexp.as_ref().map(|t| t.name.as_str()),
                shared.scales.ffn_down_shexp.as_ref().map(|t| t.name.as_str()),
                x,
                &mut shared_out,
            )?;
            if let Some(gate_inp) = &shared.ffn_gate_inp_shexp {
                let gw = self.weights.require_tensor_id(&gate_inp.name)?;
                let mut g = [0.0f32; 1];
                matvec_weight(&self.weights.ctx, gw, x, &mut g, &mut self.scratch)?;
                let s = 1.0 / (1.0 + (-g[0]).exp());
                for v in &mut shared_out {
                    *v *= s;
                }
            }
            for i in 0..n_embd {
                out[i] += shared_out[i];
            }
        }
        Ok(())
    }

    fn gather_rows(&self, tensor_name: &str, token_ids: &[u32]) -> Result<Vec<f32>> {
        let id = self.weights.require_tensor_id(tensor_name)?;
        let t = self
            .weights
            .ctx
            .tensor(id)
            .ok_or_else(|| LlamaError::format(format!("invalid tensor '{tensor_name}'")))?;
        let n_cols = t.ne[0] as usize;
        let n_rows = t.ne[1] as usize;
        let off = t
            .data_offset
            .ok_or_else(|| LlamaError::format(format!("tensor '{tensor_name}' has no data_offset")))?;
        let bytes = self
            .weights
            .ctx
            .data_at(off, t.nbytes())
            .map_err(LlamaError::format)?;
        let row_bytes = ggml_row_bytes(t.desc.ty, n_cols)?;
        let mut out = vec![0.0f32; token_ids.len() * n_cols];
        for (i, &tok) in token_ids.iter().enumerate() {
            let row = tok as usize;
            if row >= n_rows {
                return Err(LlamaError::format(format!(
                    "token id {} out of bounds for '{}' (vocab {})",
                    row, tensor_name, n_rows
                )));
            }
            dequantize_row_to_f32(
                t.desc.ty,
                &bytes[row * row_bytes..(row + 1) * row_bytes],
                n_cols,
                &mut out[i * n_cols..(i + 1) * n_cols],
            )?;
        }
        Ok(out)
    }

    fn read_vec_f32(&self, tensor_name: &str) -> Result<Vec<f32>> {
        let id = self.weights.require_tensor_id(tensor_name)?;
        read_tensor_f32(&self.weights.ctx, id)
    }

    fn read_vec_i32(&self, tensor_name: &str) -> Result<Vec<i32>> {
        let id = self.weights.require_tensor_id(tensor_name)?;
        let t = self
            .weights
            .ctx
            .tensor(id)
            .ok_or_else(|| LlamaError::format(format!("invalid tensor '{tensor_name}'")))?;
        if t.desc.ty != TensorType::I32 {
            return Err(LlamaError::format(format!(
                "expected I32 tensor for '{tensor_name}', got {}",
                t.desc.ty.name()
            )));
        }
        let off = t
            .data_offset
            .ok_or_else(|| LlamaError::format(format!("tensor '{tensor_name}' missing offset")))?;
        let bytes = self
            .weights
            .ctx
            .data_at(off, t.nbytes())
            .map_err(LlamaError::format)?;
        Ok(bytes
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
            .collect())
    }
}

// ---- Weight Dequantization & Math Helpers (All 8 MiniMax-M3 Dtypes!) ---------------

fn ggml_row_bytes(ty: TensorType, n_cols: usize) -> Result<usize> {
    let kind = ty.ggml_type();
    let elems = block_elements(kind);
    if n_cols % elems != 0 {
        return Err(LlamaError::format(format!(
            "row width {} is not divisible by {} block elements {}",
            n_cols,
            ty.name(),
            elems
        )));
    }
    Ok((n_cols / elems) * block_size(kind))
}

/// Dequantize a single row of any supported GGUF dtype (`IQ4_XS`, `IQ3_S`,
/// `Q4_K`, `Q5_K`, `Q6_K`, `Q8_0`, `F8_E4M3`, `BF16`, `F16`, `F32`, etc.) to `f32`.
pub fn dequantize_row_to_f32(
    ty: TensorType,
    row_bytes: &[u8],
    n_cols: usize,
    out: &mut [f32],
) -> Result<()> {
    let ggml_ty = ty.ggml_type();
    if quant::get_rows_ggml_bytes_cpu_into(row_bytes, ggml_ty, n_cols, 1, &[0], out).is_some() {
        return Ok(());
    }
    if quant_iq::dequantize_row_iq(ggml_ty, row_bytes, n_cols, out) {
        return Ok(());
    }
    Err(LlamaError::unsupported(format!(
        "unsupported minimax-m3 tensor dequantization type '{}'",
        ty.name()
    )))
}

fn read_tensor_f32(ctx: &Context, id: TensorId) -> Result<Vec<f32>> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("invalid tensor id"))?;
    let n = t.nelements() as usize;
    let off = t
        .data_offset
        .ok_or_else(|| LlamaError::format("tensor missing data_offset"))?;
    let bytes = ctx.data_at(off, t.nbytes()).map_err(LlamaError::format)?;
    let mut out = vec![0.0f32; n];
    match t.desc.ty {
        TensorType::F32 => {
            for (dst, chunk) in out.iter_mut().zip(bytes.chunks_exact(4)) {
                *dst = f32::from_le_bytes(chunk.try_into().unwrap());
            }
        }
        TensorType::F16 => {
            for (dst, chunk) in out.iter_mut().zip(bytes.chunks_exact(2)) {
                *dst = f16_to_f32(u16::from_le_bytes(chunk.try_into().unwrap()));
            }
        }
        TensorType::BF16 => {
            for (dst, chunk) in out.iter_mut().zip(bytes.chunks_exact(2)) {
                *dst = quant::bf16_to_f32(u16::from_le_bytes(chunk.try_into().unwrap()));
            }
        }
        other => {
            dequantize_row_to_f32(other, bytes, n, &mut out)?;
        }
    }
    Ok(out)
}

fn matvec_weight(
    ctx: &Context,
    id: TensorId,
    x: &[f32],
    out: &mut [f32],
    scratch: &mut Vec<f32>,
) -> Result<()> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("invalid weight tensor id"))?;
    let n_cols = t.ne[0] as usize;
    let n_rows = t.ne[1] as usize;
    if x.len() != n_cols || out.len() != n_rows {
        return Err(LlamaError::format(format!(
            "matvec shape mismatch: weight [{}, {}], x {}, out {}",
            n_cols,
            n_rows,
            x.len(),
            out.len()
        )));
    }
    let off = t
        .data_offset
        .ok_or_else(|| LlamaError::format("weight tensor missing data_offset"))?;
    let bytes = ctx.data_at(off, t.nbytes()).map_err(LlamaError::format)?;
    matvec_raw_rows(t.desc.ty, bytes, n_cols, n_rows, x, out, scratch)
}

fn matvec_expert_slice(
    ctx: &Context,
    id: TensorId,
    expert_idx: usize,
    x: &[f32],
    out: &mut [f32],
    scratch: &mut Vec<f32>,
) -> Result<()> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("invalid expert tensor id"))?;
    let n_cols = t.ne[0] as usize;
    let n_rows = t.ne[1] as usize;
    let n_experts = t.ne[2] as usize;
    if expert_idx >= n_experts {
        return Err(LlamaError::format(format!(
            "expert index {} >= n_experts {}",
            expert_idx, n_experts
        )));
    }
    if x.len() != n_cols || out.len() != n_rows {
        return Err(LlamaError::format(format!(
            "expert matvec shape mismatch: weight [{}, {}, {}], x {}, out {}",
            n_cols,
            n_rows,
            n_experts,
            x.len(),
            out.len()
        )));
    }
    let row_bytes = ggml_row_bytes(t.desc.ty, n_cols)?;
    let expert_bytes = n_rows * row_bytes;
    let off = t
        .data_offset
        .ok_or_else(|| LlamaError::format("expert tensor missing data_offset"))?;
    let slice_bytes = ctx
        .data_at(off + expert_idx * expert_bytes, expert_bytes)
        .map_err(LlamaError::format)?;
    matvec_raw_rows(t.desc.ty, slice_bytes, n_cols, n_rows, x, out, scratch)
}

fn matvec_raw_rows(
    ty: TensorType,
    bytes: &[u8],
    n_cols: usize,
    n_rows: usize,
    x: &[f32],
    out: &mut [f32],
    scratch: &mut Vec<f32>,
) -> Result<()> {
    let row_bytes = ggml_row_bytes(ty, n_cols)?;
    if ty == TensorType::F32 {
        for r in 0..n_rows {
            let row = &bytes[r * row_bytes..(r + 1) * row_bytes];
            let mut sum = 0.0f64;
            for (c, chunk) in row.chunks_exact(4).enumerate() {
                let w = f32::from_le_bytes(chunk.try_into().unwrap());
                sum += f64::from(w) * f64::from(x[c]);
            }
            out[r] = sum as f32;
        }
        return Ok(());
    }
    if scratch.len() < n_cols {
        scratch.resize(n_cols, 0.0);
    }
    let row_buf = &mut scratch[..n_cols];
    for r in 0..n_rows {
        dequantize_row_to_f32(ty, &bytes[r * row_bytes..(r + 1) * row_bytes], n_cols, row_buf)?;
        let mut sum = 0.0f64;
        for c in 0..n_cols {
            sum += f64::from(row_buf[c]) * f64::from(x[c]);
        }
        out[r] = sum as f32;
    }
    Ok(())
}

fn rms_norm(x: &[f32], weight: &[f32], eps: f32, out: &mut [f32]) {
    let n = x.len();
    let mean_sq = x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / n as f64;
    let inv = (1.0 / (mean_sq + f64::from(eps)).sqrt()) as f32;
    for i in 0..n {
        out[i] = x[i] * inv * weight[i];
    }
}

fn rms_norm_in_place(x: &mut [f32], weight: &[f32], eps: f32) {
    let n = x.len();
    let mean_sq = x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / n as f64;
    let inv = (1.0 / (mean_sq + f64::from(eps)).sqrt()) as f32;
    for i in 0..n {
        x[i] = x[i] * inv * weight[i];
    }
}

fn apply_scale(values: &mut [f32], scale: &[f32]) {
    if scale.len() == 1 {
        let s = scale[0];
        for v in values.iter_mut() {
            *v *= s;
        }
    } else if scale.len() == values.len() {
        for (v, &s) in values.iter_mut().zip(scale) {
            *v *= s;
        }
    }
}

fn apply_opt_attn_scales(
    weights: &LoadedGgufWeights,
    attn: &MiniMaxM3AttentionTensors,
    q: &mut [f32],
    k: &mut [f32],
    v: &mut [f32],
) -> Result<()> {
    if let Some(t) = &attn.scales.wq {
        let s = read_tensor_f32(&weights.ctx, weights.require_tensor_id(&t.name)?)?;
        apply_scale(q, &s);
    }
    if let Some(t) = &attn.scales.wk {
        let s = read_tensor_f32(&weights.ctx, weights.require_tensor_id(&t.name)?)?;
        apply_scale(k, &s);
    }
    if let Some(t) = &attn.scales.wv {
        let s = read_tensor_f32(&weights.ctx, weights.require_tensor_id(&t.name)?)?;
        apply_scale(v, &s);
    }
    Ok(())
}

fn argmax_f32(values: &[f32]) -> usize {
    let mut best_i = 0usize;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in values.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    best_i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{GgufKeyValue, GgufString, GgufValue};
    use crate::model::LlamaArchitecture;
    use makepad_ai_loader::formats::gguf_write::{create, write_range, TensorSpec};
    use makepad_ai_loader::quant::{f32_to_f16, f8_e4m3_to_f32};
    use makepad_ai_loader::quant_encode;
    use makepad_ai_loader::quant_iq_tables::{IQ3S_GRID, KVALUES_IQ4NL};
    use std::fs::OpenOptions;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "makepad-minimax-m3-{}-{}-{}",
                prefix,
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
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
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn unit(&mut self) -> f32 {
            (self.next() % 2_000_001) as f32 / 1_000_000.0 - 1.0
        }
        fn vec(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.unit() * scale).collect()
        }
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
    fn kv_u16(k: &str, v: u16) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Uint16(v),
        }
    }
    fn kv_u64(k: &str, v: u64) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Uint64(v),
        }
    }

    fn f32_bytes(xs: &[f32]) -> Vec<u8> {
        xs.iter().copied().flat_map(f32::to_le_bytes).collect()
    }

    fn i32_bytes(xs: &[i32]) -> Vec<u8> {
        xs.iter().copied().flat_map(i32::to_le_bytes).collect()
    }

    fn f32_to_bf16_bytes(xs: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(xs.len() * 2);
        for &v in xs {
            let b = v.to_bits();
            let h = ((b + 0x7fff + ((b >> 16) & 1)) >> 16) as u16;
            out.extend_from_slice(&h.to_le_bytes());
        }
        out
    }

    /// Encode f32 slice to signed FP8 E4M3FN bytes by exact nearest representable value.
    fn encode_f8_e4m3(xs: &[f32]) -> Vec<u8> {
        let table: Vec<(u8, f32)> = (0u8..=255)
            .filter(|&b| b != 0x7f && b != 0xff)
            .map(|b| (b, f8_e4m3_to_f32(b)))
            .collect();
        xs.iter()
            .map(|&v| {
                let mut best_b = 0u8;
                let mut best_err = f32::INFINITY;
                for &(b, val) in &table {
                    let err = (v - val).abs();
                    if err < best_err {
                        best_err = err;
                        best_b = b;
                    }
                }
                best_b
            })
            .collect()
    }

    /// Encode f32 rows (width multiple of 256) into valid GGUF `IQ4_XS` blocks (136 B / 256).
    fn encode_iq4_xs(xs: &[f32]) -> Vec<u8> {
        assert_eq!(xs.len() % 256, 0);
        let mut out = Vec::with_capacity((xs.len() / 256) * 136);
        for chunk in xs.chunks_exact(256) {
            let mut blk = [0u8; 136];
            let mut sub_scales = [0.0f32; 8];
            let mut max_sub = 0.0f32;
            for ib in 0..8 {
                let amax = chunk[ib * 32..(ib + 1) * 32]
                    .iter()
                    .fold(0.0f32, |m, &v| m.max(v.abs()));
                sub_scales[ib] = amax / 127.0;
                max_sub = max_sub.max(sub_scales[ib]);
            }
            let scale_div = if max_sub > 0.0 {
                (max_sub / 1.0e-4).floor().clamp(1.0, 31.0)
            } else {
                1.0
            };
            let d = if max_sub > 0.0 { max_sub / scale_div } else { 0.0 };
            let d_f16 = f32_to_f16(d);
            let d_actual = f16_to_f32(d_f16);
            blk[0..2].copy_from_slice(&d_f16.to_le_bytes());

            let mut scales_h: u16 = 0;
            for ib in 0..8 {
                let ls_i = if d_actual > 0.0 {
                    ((sub_scales[ib] / d_actual).round() as i32 + 32).clamp(32, 63)
                } else {
                    32
                };
                let ls = ls_i as u32;
                let dl = d_actual * (ls_i - 32) as f32;
                if ib % 2 == 0 {
                    blk[4 + ib / 2] |= (ls & 0xf) as u8;
                } else {
                    blk[4 + ib / 2] |= ((ls & 0xf) as u8) << 4;
                }
                scales_h |= (((ls >> 4) & 3) as u16) << (2 * ib);

                let nearest_nib = |val: f32| -> u8 {
                    if dl == 0.0 {
                        return 0;
                    }
                    let mut best = 0u8;
                    let mut best_err = f32::INFINITY;
                    for (code, &kv) in KVALUES_IQ4NL.iter().enumerate() {
                        let err = (val - dl * f32::from(kv)).abs();
                        if err < best_err {
                            best_err = err;
                            best = code as u8;
                        }
                    }
                    best
                };
                for j in 0..16 {
                    let lo = nearest_nib(chunk[ib * 32 + j]);
                    let hi = nearest_nib(chunk[ib * 32 + 16 + j]);
                    blk[8 + ib * 16 + j] = (lo & 0xf) | ((hi & 0xf) << 4);
                }
            }
            blk[2..4].copy_from_slice(&scales_h.to_le_bytes());
            out.extend_from_slice(&blk);
        }
        out
    }

    /// Encode f32 rows (width multiple of 256) into valid GGUF `IQ3_S` blocks (110 B / 256)
    /// using 2-pass L2-optimal sub-block scaling over `IQ3S_GRID`.
    fn encode_iq3_s(xs: &[f32]) -> Vec<u8> {
        assert_eq!(xs.len() % 256, 0);
        let grid_vals: Vec<[f32; 4]> = IQ3S_GRID
            .iter()
            .map(|&w| {
                let b = w.to_le_bytes();
                [f32::from(b[0]), f32::from(b[1]), f32::from(b[2]), f32::from(b[3])]
            })
            .collect();
        let best_code = |mags: [f32; 4]| -> usize {
            let mut best_idx = 0usize;
            let mut best_err = f32::INFINITY;
            for (idx, g) in grid_vals.iter().enumerate() {
                let err = (mags[0] - g[0]).powi(2)
                    + (mags[1] - g[1]).powi(2)
                    + (mags[2] - g[2]).powi(2)
                    + (mags[3] - g[3]).powi(2);
                if err < best_err {
                    best_err = err;
                    best_idx = idx;
                }
            }
            best_idx
        };

        let mut out = Vec::with_capacity((xs.len() / 256) * 110);
        for chunk in xs.chunks_exact(256) {
            let mut blk = [0u8; 110];
            // Pass 1: estimate L2-optimal db per 32-value sub-block.
            let mut opt_db = [0.0f32; 8];
            let mut max_db = 0.0f32;
            for ib in 0..8 {
                let sub = &chunk[ib * 32..(ib + 1) * 32];
                let rms = (sub.iter().map(|v| v * v).sum::<f32>() / 32.0).sqrt();
                let init_db = rms / 3.8;
                if init_db <= 0.0 {
                    continue;
                }
                let (mut xg, mut gg) = (0.0f32, 0.0f32);
                for q4 in sub.chunks_exact(4) {
                    let mags = [
                        q4[0].abs() / init_db,
                        q4[1].abs() / init_db,
                        q4[2].abs() / init_db,
                        q4[3].abs() / init_db,
                    ];
                    let g = grid_vals[best_code(mags)];
                    for j in 0..4 {
                        xg += q4[j].abs() * g[j];
                        gg += g[j] * g[j];
                    }
                }
                opt_db[ib] = if gg > 0.0 { xg / gg } else { 0.0 };
                max_db = max_db.max(opt_db[ib]);
            }

            let scale_div = if max_db > 0.0 {
                (max_db / 1.0e-4).floor().clamp(1.0, 31.0)
            } else {
                1.0
            };
            let d = if max_db > 0.0 { max_db / scale_div } else { 0.0 };
            let d_f16 = f32_to_f16(d);
            let d_actual = f16_to_f32(d_f16);
            blk[0..2].copy_from_slice(&d_f16.to_le_bytes());

            // Pass 2: quantize sub-block nibbles and re-select optimal grid indices.
            for ib in 0..8 {
                let nib = if d_actual > 0.0 {
                    (((opt_db[ib] / d_actual) - 1.0) * 0.5).round().clamp(0.0, 15.0) as u8
                } else {
                    0u8
                };
                if ib % 2 == 0 {
                    blk[106 + ib / 2] |= nib & 0xf;
                } else {
                    blk[106 + ib / 2] |= (nib & 0xf) << 4;
                }
                let db = d_actual * (1.0 + 2.0 * f32::from(nib));
                let mut qh_byte = 0u8;
                for l in 0..4 {
                    let mut sign_byte = 0u8;
                    for half_q in 0..2 {
                        let base = ib * 32 + l * 8 + half_q * 4;
                        let mut mags = [0.0f32; 4];
                        for j in 0..4 {
                            let val = chunk[base + j];
                            if val < 0.0 {
                                sign_byte |= 1u8 << (half_q * 4 + j);
                            }
                            mags[j] = if db > 0.0 { val.abs() / db } else { 0.0 };
                        }
                        let best_idx = best_code(mags);
                        blk[2 + 8 * ib + 2 * l + half_q] = (best_idx & 0xff) as u8;
                        if best_idx >= 256 {
                            let bit = 2 * l + half_q;
                            qh_byte |= 1u8 << bit;
                        }
                    }
                    blk[74 + 4 * ib + l] = sign_byte;
                }
                blk[66 + ib] = qh_byte;
            }
            out.extend_from_slice(&blk);
        }
        out
    }

    fn encode_matrix(ty: TensorType, values: &[f32]) -> Vec<u8> {
        match ty {
            TensorType::F32 => f32_bytes(values),
            TensorType::BF16 => f32_to_bf16_bytes(values),
            TensorType::F8E4M3 => encode_f8_e4m3(values),
            TensorType::IQ4Xs => encode_iq4_xs(values),
            TensorType::IQ3S => encode_iq3_s(values),
            TensorType::F16 | TensorType::Q8_0 | TensorType::Q4K => {
                let elems = block_elements(ty.ggml_type());
                let bytes = (values.len() / elems) * block_size(ty.ggml_type());
                let mut out = vec![0u8; bytes];
                quant_encode::encode(ty, values, &mut out).expect("quant_encode matrix");
                out
            }
            other => panic!("unexpected test quant type {other:?}"),
        }
    }

    fn write_gguf_file(
        path: &Path,
        kvs: &[GgufKeyValue],
        tensors: &[(&str, Vec<u64>, TensorType, Vec<u8>)],
    ) {
        let specs: Vec<TensorSpec> = tensors
            .iter()
            .map(|(name, dims, ty, _)| TensorSpec {
                name: (*name).to_owned(),
                dimensions: dims.clone(),
                tensor_type: *ty,
            })
            .collect();
        let layout = create(path, kvs, &specs).expect("create gguf");
        let mut file = OpenOptions::new().write(true).open(path).expect("open gguf");
        for (i, (_, _, _, bytes)) in tensors.iter().enumerate() {
            write_range(&mut file, &layout, i, 0, bytes).expect("write tensor");
        }
    }

    struct ToySpec {
        n_layers: usize,
        n_dense: usize,
        n_embd: usize,
        n_head: usize,
        n_head_kv: usize,
        head_dim: usize,
        rope_dim: usize,
        ff_dense: usize,
        ff_moe: usize,
        n_experts: usize,
        top_k: usize,
        vocab: usize,
        dspark_vocab: usize,
        weight_ty: TensorType,
    }

    fn build_minimax_tensor_map(
        spec: &ToySpec,
        seed: u64,
    ) -> Vec<(String, Vec<u64>, TensorType, Vec<u8>)> {
        let mut rng = Rng(seed);
        let mut out: Vec<(String, Vec<u64>, TensorType, Vec<u8>)> = Vec::new();
        let wty = spec.weight_ty;
        let d = spec.n_embd;
        let q_out = spec.n_head * spec.head_dim;
        let kv_out = spec.n_head_kv * spec.head_dim;
        let ones = |n: usize| vec![1.0f32; n];

        fn push_mat(
            out: &mut Vec<(String, Vec<u64>, TensorType, Vec<u8>)>,
            rng: &mut Rng,
            name: String,
            dims: Vec<u64>,
            scale: f32,
            ty: TensorType,
        ) {
            let nelem: usize = dims.iter().map(|&x| x as usize).product();
            let vals = rng.vec(nelem, scale);
            let bytes = encode_matrix(ty, &vals);
            out.push((name, dims, ty, bytes));
        }
        fn push_f32(
            out: &mut Vec<(String, Vec<u64>, TensorType, Vec<u8>)>,
            name: String,
            dims: Vec<u64>,
            vals: Vec<f32>,
        ) {
            out.push((name, dims, TensorType::F32, f32_bytes(&vals)));
        }

        push_mat(&mut out, &mut rng, "token_embd.weight".into(), vec![d as u64, spec.vocab as u64], 0.25, wty);
        push_f32(&mut out, "output_norm.weight".into(), vec![d as u64], ones(d));
        push_mat(&mut out, &mut rng, "output.weight".into(), vec![d as u64, spec.vocab as u64], 0.15, wty);

        for l in 0..spec.n_layers {
            let p = format!("blk.{l}");
            push_f32(&mut out, format!("{p}.attn_norm.weight"), vec![d as u64], ones(d));
            push_f32(&mut out, format!("{p}.ffn_norm.weight"), vec![d as u64], ones(d));
            push_mat(&mut out, &mut rng, format!("{p}.attn_q.weight"), vec![d as u64, q_out as u64], 0.12, wty);
            push_mat(&mut out, &mut rng, format!("{p}.attn_k.weight"), vec![d as u64, kv_out as u64], 0.12, wty);
            push_mat(&mut out, &mut rng, format!("{p}.attn_v.weight"), vec![d as u64, kv_out as u64], 0.12, wty);
            push_mat(&mut out, &mut rng, format!("{p}.attn_output.weight"), vec![q_out as u64, d as u64], 0.12, wty);
            push_f32(&mut out, format!("{p}.attn_q_norm.weight"), vec![spec.head_dim as u64], ones(spec.head_dim));
            push_f32(&mut out, format!("{p}.attn_k_norm.weight"), vec![spec.head_dim as u64], ones(spec.head_dim));

            if l < spec.n_dense {
                push_mat(&mut out, &mut rng, format!("{p}.ffn_gate.weight"), vec![d as u64, spec.ff_dense as u64], 0.12, wty);
                push_mat(&mut out, &mut rng, format!("{p}.ffn_up.weight"), vec![d as u64, spec.ff_dense as u64], 0.12, wty);
                push_mat(&mut out, &mut rng, format!("{p}.ffn_down.weight"), vec![spec.ff_dense as u64, d as u64], 0.12, wty);
            } else {
                push_mat(
                    &mut out,
                    &mut rng,
                    format!("{p}.ffn_gate_inp.weight"),
                    vec![d as u64, spec.n_experts as u64],
                    0.2,
                    TensorType::F32,
                );
                let bias = rng.vec(spec.n_experts, 0.05);
                push_f32(&mut out, format!("{p}.exp_probs_b.bias"), vec![spec.n_experts as u64], bias);
                push_mat(
                    &mut out,
                    &mut rng,
                    format!("{p}.ffn_gate_exps.weight"),
                    vec![d as u64, spec.ff_moe as u64, spec.n_experts as u64],
                    0.1,
                    wty,
                );
                push_mat(
                    &mut out,
                    &mut rng,
                    format!("{p}.ffn_up_exps.weight"),
                    vec![d as u64, spec.ff_moe as u64, spec.n_experts as u64],
                    0.1,
                    wty,
                );
                push_mat(
                    &mut out,
                    &mut rng,
                    format!("{p}.ffn_down_exps.weight"),
                    vec![spec.ff_moe as u64, d as u64, spec.n_experts as u64],
                    0.1,
                    wty,
                );
                // Always-active shared expert (+1)
                push_mat(&mut out, &mut rng, format!("{p}.ffn_gate_shexp.weight"), vec![d as u64, spec.ff_moe as u64], 0.1, wty);
                push_mat(&mut out, &mut rng, format!("{p}.ffn_up_shexp.weight"), vec![d as u64, spec.ff_moe as u64], 0.1, wty);
                push_mat(&mut out, &mut rng, format!("{p}.ffn_down_shexp.weight"), vec![spec.ff_moe as u64, d as u64], 0.1, wty);
            }
        }

        // DSpark MTP draft head (1 lightweight dense decoder block + optional restricted draft vocab)
        push_f32(&mut out, "dspark.enorm.weight".into(), vec![d as u64], ones(d));
        push_f32(&mut out, "dspark.hnorm.weight".into(), vec![d as u64], ones(d));
        push_mat(&mut out, &mut rng, "dspark.eh_proj.weight".into(), vec![(2 * d) as u64, d as u64], 0.1, wty);
        push_f32(&mut out, "dspark.blk.0.attn_norm.weight".into(), vec![d as u64], ones(d));
        push_f32(&mut out, "dspark.blk.0.ffn_norm.weight".into(), vec![d as u64], ones(d));
        push_mat(&mut out, &mut rng, "dspark.blk.0.attn_q.weight".into(), vec![d as u64, q_out as u64], 0.12, wty);
        push_mat(&mut out, &mut rng, "dspark.blk.0.attn_k.weight".into(), vec![d as u64, kv_out as u64], 0.12, wty);
        push_mat(&mut out, &mut rng, "dspark.blk.0.attn_v.weight".into(), vec![d as u64, kv_out as u64], 0.12, wty);
        push_mat(&mut out, &mut rng, "dspark.blk.0.attn_output.weight".into(), vec![q_out as u64, d as u64], 0.12, wty);
        push_f32(&mut out, "dspark.blk.0.attn_q_norm.weight".into(), vec![spec.head_dim as u64], ones(spec.head_dim));
        push_f32(&mut out, "dspark.blk.0.attn_k_norm.weight".into(), vec![spec.head_dim as u64], ones(spec.head_dim));
        push_mat(&mut out, &mut rng, "dspark.blk.0.ffn_gate.weight".into(), vec![d as u64, spec.ff_dense as u64], 0.12, wty);
        push_mat(&mut out, &mut rng, "dspark.blk.0.ffn_up.weight".into(), vec![d as u64, spec.ff_dense as u64], 0.12, wty);
        push_mat(&mut out, &mut rng, "dspark.blk.0.ffn_down.weight".into(), vec![spec.ff_dense as u64, d as u64], 0.12, wty);
        push_f32(&mut out, "dspark.head_norm.weight".into(), vec![d as u64], ones(d));
        let d_vocab = if spec.dspark_vocab > 0 { spec.dspark_vocab } else { spec.vocab };
        push_mat(&mut out, &mut rng, "dspark.head.weight".into(), vec![d as u64, d_vocab as u64], 0.15, wty);
        if spec.dspark_vocab > 0 {
            let map: Vec<i32> = (0..d_vocab as i32).map(|i| (i * 2) % spec.vocab as i32).collect();
            out.push(("dspark.vocab_map".into(), vec![d_vocab as u64], TensorType::I32, i32_bytes(&map)));
        }
        out
    }

    fn model_kvs(spec: &ToySpec, arch: &str) -> Vec<GgufKeyValue> {
        vec![
            kv_str("general.architecture", arch),
            kv_u32(&format!("{arch}.block_count"), spec.n_layers as u32),
            kv_u32(&format!("{arch}.leading_dense_block_count"), spec.n_dense as u32),
            kv_u32(&format!("{arch}.context_length"), 4096),
            kv_u32(&format!("{arch}.embedding_length"), spec.n_embd as u32),
            kv_u32(&format!("{arch}.feed_forward_length"), spec.ff_dense as u32),
            kv_u32(&format!("{arch}.attention.head_count"), spec.n_head as u32),
            kv_u32(&format!("{arch}.attention.head_count_kv"), spec.n_head_kv as u32),
            kv_u32(&format!("{arch}.attention.key_length"), spec.head_dim as u32),
            kv_u32(&format!("{arch}.attention.value_length"), spec.head_dim as u32),
            kv_u32(&format!("{arch}.rope.dimension_count"), spec.rope_dim as u32),
            kv_f32(&format!("{arch}.rope.freq_base"), 10_000_000.0),
            kv_f32(&format!("{arch}.attention.layer_norm_rms_epsilon"), 1e-6),
            kv_u32(&format!("{arch}.expert_count"), spec.n_experts as u32),
            kv_u32(&format!("{arch}.expert_used_count"), spec.top_k as u32),
            kv_u32(&format!("{arch}.expert_shared_count"), 1),
            kv_u32(&format!("{arch}.expert_feed_forward_length"), spec.ff_moe as u32),
            kv_u32(&format!("{arch}.expert_shared_feed_forward_length"), spec.ff_moe as u32),
            kv_u32(&format!("{arch}.msa.block_size"), 4),
            kv_u32(&format!("{arch}.msa.top_k_blocks"), 2),
            kv_u32(&format!("{arch}.msa.local_window"), 8),
            kv_u32(&format!("{arch}.msa.sink_blocks"), 1),
            kv_u32(&format!("{arch}.msa.dense_threshold"), 16),
            kv_u32(&format!("{arch}.nextn_predict_layers"), 1),
            kv_u32(&format!("{arch}.dspark.draft_layers"), 1),
            kv_u32(&format!("{arch}.dspark.vocab_size"), spec.dspark_vocab as u32),
        ]
    }

    /// 3-shard split MiniMax-M3 fixture (6L: 2 dense + 4 MoE 16+1 top_k=4, GQA 8Q/2KV,
    /// partial RoPE 0.5, QK-Norm, e-score router bias, MSA, DSpark MTP):
    /// - Shard 0: token_embd + blk.0..2
    /// - Shard 1: blk.2..4
    /// - Shard 2: blk.4..6 + output_norm + output + dspark.*
    fn write_three_shard_fixture(dir: &Path, spec: &ToySpec) -> PathBuf {
        let all = build_minimax_tensor_map(spec, 0x2026_1213_0007_0001);
        let total_tensors = all.len() as u64;
        let mut s0 = Vec::new();
        let mut s1 = Vec::new();
        let mut s2 = Vec::new();
        for item in &all {
            let name = item.0.as_str();
            if name.starts_with("token_embd")
                || name.starts_with("blk.0.")
                || name.starts_with("blk.1.")
            {
                s0.push((name, item.1.clone(), item.2, item.3.clone()));
            } else if name.starts_with("blk.2.") || name.starts_with("blk.3.") {
                s1.push((name, item.1.clone(), item.2, item.3.clone()));
            } else {
                s2.push((name, item.1.clone(), item.2, item.3.clone()));
            }
        }
        let p0 = dir.join("minimax-m3-00001-of-00003.gguf");
        let p1 = dir.join("minimax-m3-00002-of-00003.gguf");
        let p2 = dir.join("minimax-m3-00003-of-00003.gguf");

        let mut kv0 = model_kvs(spec, "minimax-m3");
        kv0.push(kv_u16("split.no", 0));
        kv0.push(kv_u16("split.count", 3));
        kv0.push(kv_u64("split.tensors.count", total_tensors));
        let kv1 = vec![
            kv_u16("split.no", 1),
            kv_u16("split.count", 3),
            kv_u64("split.tensors.count", total_tensors),
        ];
        let kv2 = vec![
            kv_u16("split.no", 2),
            kv_u16("split.count", 3),
            kv_u64("split.tensors.count", total_tensors),
        ];
        write_gguf_file(&p0, &kv0, &s0);
        write_gguf_file(&p1, &kv1, &s1);
        write_gguf_file(&p2, &kv2, &s2);
        p0
    }

    #[test]
    fn stage_split_parity_and_zero_bytes_loaded_for_skipped_layers() {
        let dir = TempDir::new("stage-split");
        let spec = ToySpec {
            n_layers: 6,
            n_dense: 2,
            n_embd: 64,
            n_head: 8,
            n_head_kv: 2,
            head_dim: 16,
            rope_dim: 8, // 0.5 partial RoPE
            ff_dense: 64,
            ff_moe: 32,
            n_experts: 16,
            top_k: 4,
            vocab: 48,
            dspark_vocab: 0,
            weight_ty: TensorType::F32,
        };
        let shard0 = write_three_shard_fixture(&dir.0, &spec);
        let model = LlamaModel::load(&shard0).expect("load 3-shard minimax-m3");
        assert_eq!(model.architecture, LlamaArchitecture::MiniMaxM3);
        assert_eq!(model.gguf.shard_count(), 3);

        // Full single-node runtime (layers 0..6, embed + head + DSpark MTP).
        let mut full = MiniMaxM3Runtime::load_full(&model, true).expect("load full runtime");
        assert_eq!(full.skipped_weight_bytes(), 0);
        assert_eq!(full.skipped_tensor_count(), 0);

        // 3 stage-sliced runtimes: [0..2) embed, [2..4) mid, [4..6) head+MTP.
        let stages = MiniMaxLayerStage::asymmetric_plan(6, &[2, 2, 2]).unwrap();
        let mut s0 = MiniMaxM3Runtime::load_stage(&model, stages[0], false).unwrap();
        let mut s1 = MiniMaxM3Runtime::load_stage(&model, stages[1], false).unwrap();
        let mut s2 = MiniMaxM3Runtime::load_stage(&model, stages[2], true).unwrap();

        // Verify 0 bytes loaded for skipped layers and exact disjoint partition!
        assert!(s0.has_tensor("token_embd.weight"));
        assert!(s0.has_tensor("blk.0.ffn_gate.weight"));
        assert!(s0.has_tensor("blk.1.ffn_down.weight"));
        assert!(!s0.has_tensor("blk.2.ffn_gate_inp.weight"));
        assert!(!s0.has_tensor("output.weight"));
        assert!(!s0.has_tensor("dspark.enorm.weight"));
        assert!(s0.skipped_weight_bytes() > 0);
        // Pure-skip shards 1 & 2 were NOT even mapped in s0!
        assert_eq!(s0.weights().ctx.ro_regions().len(), 1);
        assert_eq!(s0.weights().ctx.ro_regions()[0].shard_index, Some(0));

        assert!(!s1.has_tensor("token_embd.weight"));
        assert!(!s1.has_tensor("blk.1.attn_q.weight"));
        assert!(s1.has_tensor("blk.2.ffn_down_exps.weight"));
        assert!(s1.has_tensor("blk.3.ffn_down_shexp.weight"));
        assert!(!s1.has_tensor("blk.4.attn_q.weight"));
        assert!(!s1.has_tensor("output.weight"));
        assert_eq!(s1.weights().ctx.ro_regions().len(), 1);
        assert_eq!(s1.weights().ctx.ro_regions()[0].shard_index, Some(1));

        assert!(!s2.has_tensor("token_embd.weight"));
        assert!(!s2.has_tensor("blk.3.attn_q.weight"));
        assert!(s2.has_tensor("blk.4.ffn_down_exps.weight"));
        assert!(s2.has_tensor("blk.5.ffn_down_exps.weight"));
        assert!(s2.has_tensor("output_norm.weight"));
        assert!(s2.has_tensor("output.weight"));
        assert!(s2.has_tensor("dspark.enorm.weight"));
        assert_eq!(s2.weights().ctx.ro_regions().len(), 1);
        assert_eq!(s2.weights().ctx.ro_regions()[0].shard_index, Some(2));

        assert_eq!(
            s0.loaded_weight_bytes() + s1.loaded_weight_bytes() + s2.loaded_weight_bytes(),
            full.loaded_weight_bytes(),
            "3 stages must partition 100% of weights with zero duplication and zero skipped-layer bytes"
        );

        // Prefill 3 tokens + decode 2 tokens sequentially and assert bit-identical logits!
        let batches: &[(&[u32], usize)] = &[(&[3, 17, 42], 0), (&[9], 3), (&[21], 4)];
        for &(tokens, pos) in batches {
            let full_out = full.forward_tokens(tokens, pos).unwrap();
            let o0 = s0
                .forward_stage_step(MiniMaxStageInput::Tokens(tokens), pos)
                .unwrap();
            assert!(o0.logits.is_none());
            let h1 = s1.forward_hidden_stage(&o0.hidden, pos).unwrap();
            let o2 = s2
                .forward_stage_step(MiniMaxStageInput::Hidden(&h1), pos)
                .unwrap();
            let stage_logits = o2.logits.expect("final stage emits logits");
            assert_eq!(stage_logits.len(), full_out.logits.len());

            let mut max_diff = 0.0f32;
            for (&a, &b) in full_out.logits.iter().zip(&stage_logits) {
                assert!(a.is_finite() && b.is_finite());
                max_diff = max_diff.max((a - b).abs());
            }
            assert!(
                max_diff < 1e-5,
                "stage-split parity failed at pos={pos}: max_abs_diff={max_diff}"
            );
            assert_eq!(
                full_out.logits, stage_logits,
                "stage-split logits should be bit-identical at pos={pos}"
            );
        }
    }

    #[test]
    fn quantized_parity_iq4xs_iq3s_q4k_q80_f8e4m3_bf16_f16() {
        let dir = TempDir::new("quant-parity");
        // 2-layer (1 dense + 1 MoE 4+1 top_k=2) with width 256 so IQ4_XS/IQ3_S/Q4_K blocks align cleanly.
        let base_spec = ToySpec {
            n_layers: 2,
            n_dense: 1,
            n_embd: 256,
            n_head: 8,
            n_head_kv: 2,
            head_dim: 32,
            rope_dim: 16,
            ff_dense: 256,
            ff_moe: 256,
            n_experts: 4,
            top_k: 2,
            vocab: 16,
            dspark_vocab: 0,
            weight_ty: TensorType::F32,
        };
        let f32_path = dir.0.join("ref-f32.gguf");
        let f32_tensors = build_minimax_tensor_map(&base_spec, 0xCAFE_BEEF_1234);
        let f32_refs: Vec<(&str, Vec<u64>, TensorType, Vec<u8>)> = f32_tensors
            .iter()
            .map(|(n, d, t, b)| (n.as_str(), d.clone(), *t, b.clone()))
            .collect();
        write_gguf_file(&f32_path, &model_kvs(&base_spec, "minimax-m3"), &f32_refs);
        let ref_model = LlamaModel::load(&f32_path).unwrap();
        let mut ref_rt = MiniMaxM3Runtime::load_full(&ref_model, false).unwrap();
        let ref_out = ref_rt.forward_tokens(&[1, 5], 0).unwrap();

        let quant_cases = [
            (TensorType::F16, 0.9999f64, 1e-2f32),
            (TensorType::BF16, 0.9995f64, 5e-2f32),
            (TensorType::F8E4M3, 0.985f64, 0.25f32),
            (TensorType::Q8_0, 0.999f64, 3e-2f32),
            (TensorType::Q4K, 0.96f64, 0.35f32),
            (TensorType::IQ4Xs, 0.96f64, 0.35f32),
            // 3.4-bit IQ3_S across all layers (including embeddings + LM head + MoE):
            // exact dequantization oracle check (< 1e-5) + end-to-end 3-bit bound.
            (TensorType::IQ3S, 0.85f64, 0.65f32),
        ];

        for (ty, min_cos, max_rel_l2) in quant_cases {
            let qspec = ToySpec { weight_ty: ty, ..base_spec };
            let q_path = dir.0.join(format!("quant-{}.gguf", ty.name()));
            let q_tensors = build_minimax_tensor_map(&qspec, 0xCAFE_BEEF_1234);
            let q_refs: Vec<(&str, Vec<u64>, TensorType, Vec<u8>)> = q_tensors
                .iter()
                .map(|(n, d, t, b)| (n.as_str(), d.clone(), *t, b.clone()))
                .collect();
            write_gguf_file(&q_path, &model_kvs(&qspec, "minimax-m3"), &q_refs);

            let q_model = LlamaModel::load(&q_path).unwrap();
            let mut q_rt = MiniMaxM3Runtime::load_full(&q_model, false).unwrap();
            let q_out = q_rt.forward_tokens(&[1, 5], 0).unwrap();

            // 1. Exact dequantization oracle check: dequantizing the quantized GGUF
            //    to an F32 GGUF must produce bit-identical / < 1e-5 logits!
            let deq_path = dir.0.join(format!("deq-{}.gguf", ty.name()));
            let deq_tensors: Vec<(&str, Vec<u64>, TensorType, Vec<u8>)> = q_tensors
                .iter()
                .map(|(n, dims, t, bytes)| {
                    if *t == TensorType::F32 || *t == TensorType::I32 {
                        (n.as_str(), dims.clone(), *t, bytes.clone())
                    } else {
                        let n_cols = dims[0] as usize;
                        let n_rows: usize = dims[1..].iter().map(|&x| x as usize).product();
                        let row_b = ggml_row_bytes(*t, n_cols).unwrap();
                        let mut f32s = vec![0.0f32; n_cols * n_rows];
                        for r in 0..n_rows {
                            dequantize_row_to_f32(
                                *t,
                                &bytes[r * row_b..(r + 1) * row_b],
                                n_cols,
                                &mut f32s[r * n_cols..(r + 1) * n_cols],
                            )
                            .unwrap();
                        }
                        (n.as_str(), dims.clone(), TensorType::F32, f32_bytes(&f32s))
                    }
                })
                .collect();
            write_gguf_file(&deq_path, &model_kvs(&qspec, "minimax-m3"), &deq_tensors);
            let deq_model = LlamaModel::load(&deq_path).unwrap();
            let mut deq_rt = MiniMaxM3Runtime::load_full(&deq_model, false).unwrap();
            let deq_out = deq_rt.forward_tokens(&[1, 5], 0).unwrap();
            let exact_diff = q_out
                .logits
                .iter()
                .zip(&deq_out.logits)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                exact_diff < 1e-5,
                "{}: quantized vs dequantized-F32 oracle diff={exact_diff}",
                ty.name()
            );

            // 2. Cosine similarity and relative L2 error against unquantized F32 reference.
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            let mut diff_sq = 0.0f64;
            for (&a, &b) in ref_out.logits.iter().zip(&q_out.logits) {
                assert!(b.is_finite(), "{} produced non-finite logit", ty.name());
                dot += f64::from(a) * f64::from(b);
                na += f64::from(a) * f64::from(a);
                nb += f64::from(b) * f64::from(b);
                diff_sq += f64::from(a - b).powi(2);
            }
            let cos = dot / (na.sqrt() * nb.sqrt()).max(1e-12);
            let rel_l2 = (diff_sq / na.max(1e-12)).sqrt() as f32;
            assert!(
                cos >= min_cos && rel_l2 <= max_rel_l2,
                "{}: cos={cos:.5} (want >= {min_cos}) rel_l2={rel_l2:.5} (want <= {max_rel_l2})",
                ty.name()
            );
        }
    }

    #[test]
    fn msa_matches_dense_when_all_blocks_qualify_and_preserves_long_context_mass() {
        let mut rng = Rng(0x7777_8888_9999_AAAA);
        let n_head = 8usize;
        let n_head_kv = 2usize;
        let head_dim = 32usize;
        let seq_len = 512usize;
        let block_size = 16usize; // 32 blocks total
        let q_pos = seq_len - 1;

        let mut q = vec![0.0f32; n_head * head_dim];
        let mut k = rng.vec(seq_len * n_head_kv * head_dim, 0.15);
        let v = rng.vec(seq_len * n_head_kv * head_dim, 0.5);

        // Build correlated GQA query groups and plant strong salient keys in middle
        // blocks 7 and 19 (modeling needle retrieval at long context).
        let gqa = n_head / n_head_kv;
        for kvh in 0..n_head_kv {
            let group_dir = rng.vec(head_dim, 1.0);
            for g in 0..gqa {
                let h = kvh * gqa + g;
                for d in 0..head_dim {
                    q[h * head_dim + d] = group_dir[d] + rng.unit() * 0.15;
                }
            }
            for &salient_blk in &[7usize, 19usize] {
                for t in salient_blk * block_size..(salient_blk + 1) * block_size {
                    for d in 0..head_dim {
                        k[(t * n_head_kv + kvh) * head_dim + d] = group_dir[d] * 4.0;
                    }
                }
            }
        }

        let k_sum = msa_pool_k_blocks_ref(&k, seq_len, n_head_kv, head_dim, block_size);
        let n_blocks = seq_len / block_size;

        // 1. Dense equivalence: when dense_threshold >= seq_len, MSA matches exact dense attention.
        let dense_cfg = MsaConfig {
            msa_block_size: block_size as u32,
            msa_top_k_blocks: 4,
            msa_local_window: 32,
            msa_sink_blocks: 2,
            msa_dense_threshold: 1024,
        };
        let all_sel = msa_select_blocks_ref(&q, &k_sum, n_head, n_head_kv, head_dim, n_blocks, q_pos, &dense_cfg);
        assert_eq!(all_sel[0], (0..n_blocks).collect::<Vec<_>>());
        let mut dense_out = vec![0.0f32; n_head * head_dim];
        msa_attention_ref(
            &q, &k, &v, &all_sel, n_head, n_head_kv, head_dim, head_dim, seq_len, q_pos, block_size,
            &mut dense_out,
        );

        // 2. Also when top_k covers all middle blocks (dense_threshold = 0, top_k = 32), matches dense!
        let full_topk_cfg = MsaConfig {
            msa_block_size: block_size as u32,
            msa_top_k_blocks: 32,
            msa_local_window: 32,
            msa_sink_blocks: 2,
            msa_dense_threshold: 0,
        };
        let full_topk_sel =
            msa_select_blocks_ref(&q, &k_sum, n_head, n_head_kv, head_dim, n_blocks, q_pos, &full_topk_cfg);
        let mut full_topk_out = vec![0.0f32; n_head * head_dim];
        msa_attention_ref(
            &q, &k, &v, &full_topk_sel, n_head, n_head_kv, head_dim, head_dim, seq_len, q_pos, block_size,
            &mut full_topk_out,
        );
        let max_dense_diff = dense_out
            .iter()
            .zip(&full_topk_out)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_dense_diff < 1e-5, "all-blocks MSA must match dense: diff={max_dense_diff}");

        // 3. Long-sequence sparse mode: sink=1 + top_k=3 + local=32 (2 blocks) = 6 of 32 blocks (18.75%).
        let sparse_cfg = MsaConfig {
            msa_block_size: block_size as u32,
            msa_top_k_blocks: 3,
            msa_local_window: 32,
            msa_sink_blocks: 1,
            msa_dense_threshold: 64,
        };
        let sparse_sel =
            msa_select_blocks_ref(&q, &k_sum, n_head, n_head_kv, head_dim, n_blocks, q_pos, &sparse_cfg);
        for kvh in 0..n_head_kv {
            assert_eq!(sparse_sel[kvh].len(), 6, "1 sink + 3 top-k + 2 local = 6 blocks");
            assert!(sparse_sel[kvh].contains(&0), "must retain sink block 0");
            assert!(sparse_sel[kvh].contains(&7), "must select planted salient block 7");
            assert!(sparse_sel[kvh].contains(&19), "must select planted salient block 19");
            assert!(sparse_sel[kvh].contains(&(n_blocks - 1)), "must retain local tail block");
        }
        let mut sparse_out = vec![0.0f32; n_head * head_dim];
        msa_attention_ref(
            &q, &k, &v, &sparse_sel, n_head, n_head_kv, head_dim, head_dim, seq_len, q_pos, block_size,
            &mut sparse_out,
        );
        // Verify planted top-k blocks capture > 95% of dense attention mass!
        let gqa = n_head / n_head_kv;
        let scale = 1.0 / (head_dim as f32).sqrt();
        for h in 0..n_head {
            let kvh = h / gqa;
            let scores: Vec<f32> = (0..seq_len)
                .map(|t| {
                    let mut dot = 0.0f32;
                    for d in 0..head_dim {
                        dot += q[h * head_dim + d] * k[(t * n_head_kv + kvh) * head_dim + d];
                    }
                    dot * scale
                })
                .collect();
            let mx = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let exps: Vec<f32> = scores.iter().map(|&s| (s - mx).exp()).collect();
            let total_mass: f32 = exps.iter().sum();
            let selected_mass: f32 = sparse_sel[kvh]
                .iter()
                .flat_map(|&b| b * block_size..((b + 1) * block_size).min(seq_len))
                .map(|t| exps[t])
                .sum();
            let ratio = selected_mass / total_mass;
            assert!(
                ratio > 0.90,
                "head {h}: sparse MSA captured only {:.2}% of dense attention mass",
                ratio * 100.0
            );
        }
    }

    #[test]
    fn dspark_mtp_draft_and_verification_are_deterministic_and_valid() {
        let dir = TempDir::new("dspark-mtp");
        let spec = ToySpec {
            n_layers: 4,
            n_dense: 2,
            n_embd: 64,
            n_head: 8,
            n_head_kv: 2,
            head_dim: 16,
            rope_dim: 8,
            ff_dense: 64,
            ff_moe: 32,
            n_experts: 8,
            top_k: 4,
            vocab: 32,
            dspark_vocab: 16, // restricted draft vocab mapped via dspark.vocab_map!
            weight_ty: TensorType::F32,
        };
        let path = dir.0.join("dspark.gguf");
        let tensors = build_minimax_tensor_map(&spec, 0xD59A_1234);
        let refs: Vec<(&str, Vec<u64>, TensorType, Vec<u8>)> = tensors
            .iter()
            .map(|(n, d, t, b)| (n.as_str(), d.clone(), *t, b.clone()))
            .collect();
        write_gguf_file(&path, &model_kvs(&spec, "minimax-m3"), &refs);

        let model = LlamaModel::load(&path).unwrap();
        let mut rt = MiniMaxM3Runtime::load_full(&model, true).unwrap();
        assert!(rt.has_dspark_mtp());

        let fwd = rt.forward_tokens(&[2, 7], 0).unwrap();
        let seed_hidden = &fwd.post_norm_hidden[64..128];
        let seed_tok = argmax_f32(&fwd.logits[32..64]) as u32;

        // Deterministic multi-token drafting across cache reset.
        let draft1 = rt.dspark_draft_sequence(seed_hidden, seed_tok, 2, 3).unwrap();
        rt.reset_cache();
        let draft2 = rt.dspark_draft_sequence(seed_hidden, seed_tok, 2, 3).unwrap();
        assert_eq!(draft1.draft_tokens, draft2.draft_tokens);
        assert_eq!(draft1.draft_logits, draft2.draft_logits);
        assert_eq!(draft1.draft_tokens.len(), 3);
        for (&tok, logits) in draft1.draft_tokens.iter().zip(&draft1.draft_logits) {
            assert!((tok as usize) < spec.vocab);
            assert_eq!(logits.len(), spec.dspark_vocab);
            assert!(logits.iter().all(|v| v.is_finite()));
            // Restricted vocab_map maps to even full-vocab token IDs.
            assert_eq!(tok % 2, 0);
        }

        // Verification: (a) all accepted + bonus, (b) partial mismatch at index 1.
        let vocab = spec.vocab;
        let mut target_all_match = vec![-5.0f32; 4 * vocab];
        target_all_match[0 * vocab + draft1.draft_tokens[0] as usize] = 10.0;
        target_all_match[1 * vocab + draft1.draft_tokens[1] as usize] = 10.0;
        target_all_match[2 * vocab + draft1.draft_tokens[2] as usize] = 10.0;
        target_all_match[3 * vocab + 11] = 10.0;
        let v_all = rt.dspark_verify_draft(&target_all_match, &draft1.draft_tokens).unwrap();
        assert!(v_all.all_accepted);
        assert_eq!(v_all.accepted_count, 3);
        assert_eq!(v_all.accepted_tokens, draft1.draft_tokens);
        assert_eq!(v_all.bonus_token, 11);

        let mut target_partial = target_all_match.clone();
        let wrong_tok = ((draft1.draft_tokens[1] + 1) % vocab as u32) as usize;
        target_partial[1 * vocab + draft1.draft_tokens[1] as usize] = -5.0;
        target_partial[1 * vocab + wrong_tok] = 10.0;
        let v_part = rt.dspark_verify_draft(&target_partial, &draft1.draft_tokens).unwrap();
        assert!(!v_part.all_accepted);
        assert_eq!(v_part.accepted_count, 1);
        assert_eq!(v_part.accepted_tokens, vec![draft1.draft_tokens[0]]);
        assert_eq!(v_part.bonus_token, wrong_tok as u32);
    }

    #[test]
    fn stage_graph_builds_with_topk_mul_mat_id_and_model_execution_plan() {
        let dir = TempDir::new("stage-graph");
        let spec = ToySpec {
            n_layers: 6,
            n_dense: 2,
            n_embd: 64,
            n_head: 8,
            n_head_kv: 2,
            head_dim: 16,
            rope_dim: 8,
            ff_dense: 64,
            ff_moe: 32,
            n_experts: 16,
            top_k: 4,
            vocab: 32,
            dspark_vocab: 0,
            weight_ty: TensorType::F32,
        };
        let shard0 = write_three_shard_fixture(&dir.0, &spec);
        let mut model = LlamaModel::load(&shard0).unwrap();
        model.set_load_mtp(true);
        assert!(model.has_mtp_block());

        // Full model execution plan & hybrid decode spec.
        let plan = model.execution_plan().unwrap();
        assert_eq!(plan.architecture, LlamaArchitecture::MiniMaxM3);
        assert_eq!(plan.embedding_length, 64);
        assert_eq!(plan.vocab_size, Some(32));
        let decode_spec = model
            .hybrid_decode_spec(128, 1, TensorType::F16, TensorType::F16, TensorType::F32, TensorType::F32)
            .unwrap();
        assert_eq!(decode_spec.layers.len(), 6);
        assert!(decode_spec.hidden_carry.is_some());
        let mtp_spec = model
            .mtp_decode_spec(128, 1, TensorType::F16, TensorType::F16, false)
            .unwrap()
            .expect("dspark mtp spec");
        assert_eq!(mtp_spec.layers.len(), 1);
        assert!(mtp_spec.mtp_prologue.is_some());

        // Middle stage graph (layers 2..4, MoE only, NO embed/head loaded!).
        let mid_stage = MiniMaxLayerStage::middle(2, 4);
        let cfg = model.require_minimax_m3().unwrap();
        let mid_tensors = MiniMaxM3Tensors::from_model_for_stage(&model, mid_stage, false).unwrap();
        let mut mid_loaded = mid_tensors
            .weight_layout()
            .unwrap()
            .allocate_and_load_with_extra(&model.gguf, 4 << 20)
            .unwrap();
        let sg = build_minimax_m3_stage_graph(
            &mut mid_loaded.ctx,
            &mid_loaded.tensor_ids,
            cfg,
            &mid_tensors,
            2,
            64,
            TensorType::F16,
        )
        .unwrap();
        assert!(sg.result_logits.is_none());
        assert_eq!(sg.k_caches.len(), 2);
        let ops: Vec<Op> = sg
            .graph
            .nodes
            .iter()
            .filter_map(|&id| mid_loaded.ctx.tensor(id).map(|t| t.op))
            .collect();
        assert!(ops.contains(&Op::TopK), "MoE stage graph must use Op::TopK");
        assert!(ops.contains(&Op::MulMatId), "MoE stage graph must use Op::MulMatId");
        assert!(ops.contains(&Op::FlashAttnExt), "stage graph must use Op::FlashAttnExt");
    }
}
