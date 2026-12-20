use std::collections::BTreeMap;

use crate::error::{LlamaError, Result};
use crate::gguf::GgufTensorInfo;
use crate::model::{LlamaModel, MiniMaxM3Config};
use crate::weights::{GgufWeightLayout, TensorPlacement};

/// Contiguous layer slice owned by one pipeline stage (or the whole model when
/// `start_layer == 0 && end_layer == main_block_count && include_embed && include_head`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct MiniMaxLayerStage {
    pub start_layer: usize,
    pub end_layer: usize,
    pub include_embed: bool,
    pub include_head: bool,
}

impl MiniMaxLayerStage {
    /// Single-node full-model execution (layers `0..n_layers`, embed + head).
    pub const fn full(n_layers: usize) -> Self {
        Self {
            start_layer: 0,
            end_layer: n_layers,
            include_embed: true,
            include_head: true,
        }
    }

    /// Leading pipeline stage (`0..end_layer`, owns token embedding + vision projector).
    pub const fn first(end_layer: usize) -> Self {
        Self {
            start_layer: 0,
            end_layer,
            include_embed: true,
            include_head: false,
        }
    }

    /// Interior pipeline stage (`start_layer..end_layer`, hidden-in -> hidden-out only).
    pub const fn middle(start_layer: usize, end_layer: usize) -> Self {
        Self {
            start_layer,
            end_layer,
            include_embed: false,
            include_head: false,
        }
    }

    /// Terminal pipeline stage (`start_layer..end_layer`, owns final norm + LM head + DSpark MTP).
    pub const fn last(start_layer: usize, end_layer: usize) -> Self {
        Self {
            start_layer,
            end_layer,
            include_embed: false,
            include_head: true,
        }
    }

    pub const fn layer_count(&self) -> usize {
        self.end_layer.saturating_sub(self.start_layer)
    }

    pub const fn contains_layer(&self, layer_index: usize) -> bool {
        layer_index >= self.start_layer && layer_index < self.end_layer
    }

    pub const fn is_full(&self, n_layers: usize) -> bool {
        self.start_layer == 0
            && self.end_layer == n_layers
            && self.include_embed
            && self.include_head
    }

    pub fn validate(&self, main_block_count: usize) -> Result<()> {
        if self.start_layer >= self.end_layer {
            return Err(LlamaError::format(format!(
                "invalid MiniMaxLayerStage: start_layer {} must be < end_layer {}",
                self.start_layer, self.end_layer
            )));
        }
        if self.end_layer > main_block_count {
            return Err(LlamaError::format(format!(
                "invalid MiniMaxLayerStage: end_layer {} exceeds main_block_count {}",
                self.end_layer, main_block_count
            )));
        }
        Ok(())
    }

    /// Partition `main_block_count` layers across asymmetric pipeline stages
    /// (e.g. `&[24, 8, 6, 6, 6, 6, 4]` for 60 layers or `&[2, 2, 2]` for 6 layers).
    pub fn asymmetric_plan(main_block_count: usize, layer_counts: &[usize]) -> Result<Vec<Self>> {
        if layer_counts.is_empty() {
            return Err(LlamaError::format(
                "asymmetric pipeline plan requires at least one stage",
            ));
        }
        let mut stages = Vec::with_capacity(layer_counts.len());
        let mut cursor = 0usize;
        for (idx, &count) in layer_counts.iter().enumerate() {
            if count == 0 {
                return Err(LlamaError::format(format!(
                    "asymmetric pipeline stage {} has zero layers",
                    idx
                )));
            }
            let end = cursor.checked_add(count).ok_or_else(|| {
                LlamaError::format("overflow computing asymmetric pipeline layer offsets")
            })?;
            stages.push(Self {
                start_layer: cursor,
                end_layer: end,
                include_embed: idx == 0,
                include_head: idx + 1 == layer_counts.len(),
            });
            cursor = end;
        }
        if cursor != main_block_count {
            return Err(LlamaError::format(format!(
                "asymmetric pipeline stage counts sum to {}, expected main_block_count {}",
                cursor, main_block_count
            )));
        }
        Ok(stages)
    }
}

/// Classify a GGUF tensor name for stage-sliced execution.
///
/// Every tensor outside `[stage.start_layer, stage.end_layer)` (and
/// `token_embd.*` / vision tensors when `!include_embed`, `output*` / `mtp.*` /
/// `dspark.*` when `!include_head`) returns `TensorPlacement::Skip`, so `L1a`'s
/// `Context::ro_regions` / `GgufWeightLayout` allocates and uploads **0 bytes**
/// for skipped layers.
pub fn classify_tensor_for_stage(
    stage: &MiniMaxLayerStage,
    tensor_name: &str,
    main_block_count: Option<usize>,
    load_mtp: bool,
    tied_output_embd: bool,
) -> TensorPlacement {
    if tensor_name == "token_embd.weight" || tensor_name.starts_with("token_embd.") {
        return if stage.include_embed || (tied_output_embd && stage.include_head) {
            TensorPlacement::DeviceResident
        } else {
            TensorPlacement::Skip
        };
    }

    if tensor_name == "output_norm.weight"
        || tensor_name.starts_with("output_norm.")
        || tensor_name == "output.weight"
        || tensor_name.starts_with("output.")
    {
        return if stage.include_head {
            TensorPlacement::DeviceResident
        } else {
            TensorPlacement::Skip
        };
    }

    if tensor_name.starts_with("mtp.") || tensor_name.starts_with("dspark.") {
        return if stage.include_head && load_mtp {
            TensorPlacement::DeviceResident
        } else {
            TensorPlacement::Skip
        };
    }

    if tensor_name.starts_with("v.")
        || tensor_name.starts_with("mm.")
        || tensor_name.starts_with("vision.")
        || tensor_name.starts_with("visual.")
    {
        return if stage.include_embed {
            TensorPlacement::DeviceResident
        } else {
            TensorPlacement::Skip
        };
    }

    if tensor_name.starts_with("rope_freqs") {
        return TensorPlacement::DeviceResident;
    }

    if let Some(rest) = tensor_name.strip_prefix("blk.") {
        if let Some((idx_str, suffix)) = rest.split_once('.') {
            if suffix.starts_with("nextn.") || suffix.starts_with("dspark.") {
                return if stage.include_head && load_mtp {
                    TensorPlacement::DeviceResident
                } else {
                    TensorPlacement::Skip
                };
            }
            if let Ok(idx) = idx_str.parse::<usize>() {
                if let Some(main_blocks) = main_block_count {
                    if idx >= main_blocks {
                        return if stage.include_head && load_mtp {
                            TensorPlacement::DeviceResident
                        } else {
                            TensorPlacement::Skip
                        };
                    }
                }
                return if stage.contains_layer(idx) {
                    TensorPlacement::DeviceResident
                } else {
                    TensorPlacement::Skip
                };
            }
        }
    }

    TensorPlacement::Skip
}

/// Returns a `TensorPlacement` classifier closure for `stage`:
/// - Layers outside `[stage.start_layer, stage.end_layer)` -> `TensorPlacement::Skip`
/// - `token_embd.*` / vision tensors when `!stage.include_embed` -> `TensorPlacement::Skip`
/// - `output*` / `output_norm*` / `mtp.*` / `dspark.*` when `!stage.include_head` -> `TensorPlacement::Skip`
pub fn placement_for_stage(stage: &MiniMaxLayerStage) -> impl Fn(&str) -> TensorPlacement {
    let stage = *stage;
    move |tensor_name: &str| {
        classify_tensor_for_stage(&stage, tensor_name, None, stage.include_head, false)
    }
}

/// Config-aware stage placement classifier that also handles trailing nextn
/// `blk.<main..>` blocks, optional `load_mtp`, and tied `token_embd`/`output`
/// embeddings.
pub fn placement_for_stage_with_config(
    stage: &MiniMaxLayerStage,
    cfg: &MiniMaxM3Config,
    load_mtp: bool,
    tied_output_embd: bool,
) -> Result<impl Fn(&str) -> TensorPlacement> {
    let main_blocks = cfg.main_block_count()? as usize;
    stage.validate(main_blocks)?;
    let stage = *stage;
    Ok(move |tensor_name: &str| {
        classify_tensor_for_stage(
            &stage,
            tensor_name,
            Some(main_blocks),
            load_mtp,
            tied_output_embd,
        )
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MiniMaxM3LayerKind {
    Dense,
    Moe,
}

impl MiniMaxM3LayerKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dense => "dense",
            Self::Moe => "moe",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MiniMaxM3GlobalTensors {
    pub token_embd: Option<GgufTensorInfo>,
    pub output_norm: Option<GgufTensorInfo>,
    pub output: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug, Default)]
pub struct MiniMaxM3AttentionScales {
    pub wq: Option<GgufTensorInfo>,
    pub wk: Option<GgufTensorInfo>,
    pub wv: Option<GgufTensorInfo>,
    pub wo: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct MiniMaxM3AttentionTensors {
    pub wq: GgufTensorInfo,
    pub wk: GgufTensorInfo,
    pub wv: GgufTensorInfo,
    pub wo: GgufTensorInfo,
    pub attn_q_norm: Option<GgufTensorInfo>,
    pub attn_k_norm: Option<GgufTensorInfo>,
    pub scales: MiniMaxM3AttentionScales,
}

#[derive(Clone, Debug, Default)]
pub struct MiniMaxM3DenseFfnScales {
    pub ffn_gate: Option<GgufTensorInfo>,
    pub ffn_up: Option<GgufTensorInfo>,
    pub ffn_down: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct MiniMaxM3DenseFfnTensors {
    pub ffn_gate: GgufTensorInfo,
    pub ffn_up: GgufTensorInfo,
    pub ffn_down: GgufTensorInfo,
    pub scales: MiniMaxM3DenseFfnScales,
}

#[derive(Clone, Debug, Default)]
pub struct MiniMaxM3SharedExpertScales {
    pub ffn_gate_shexp: Option<GgufTensorInfo>,
    pub ffn_up_shexp: Option<GgufTensorInfo>,
    pub ffn_down_shexp: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct MiniMaxM3SharedExpertTensors {
    pub ffn_gate_shexp: GgufTensorInfo,
    pub ffn_up_shexp: GgufTensorInfo,
    pub ffn_down_shexp: GgufTensorInfo,
    pub ffn_gate_inp_shexp: Option<GgufTensorInfo>,
    pub scales: MiniMaxM3SharedExpertScales,
}

#[derive(Clone, Debug, Default)]
pub struct MiniMaxM3MoeScales {
    pub ffn_gate_exps: Option<GgufTensorInfo>,
    pub ffn_up_exps: Option<GgufTensorInfo>,
    pub ffn_down_exps: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct MiniMaxM3MoeFfnTensors {
    pub ffn_gate_inp: GgufTensorInfo,
    /// Optional sigmoid router e-score correction bias (`exp_probs_b.bias` or
    /// `ffn_gate_inp.bias`, shape `[expert_count]`).
    pub ffn_exp_probs_b: Option<GgufTensorInfo>,
    pub ffn_gate_up_exps: Option<GgufTensorInfo>,
    pub ffn_gate_exps: Option<GgufTensorInfo>,
    pub ffn_up_exps: Option<GgufTensorInfo>,
    pub ffn_down_exps: GgufTensorInfo,
    pub shared_expert: Option<MiniMaxM3SharedExpertTensors>,
    pub scales: MiniMaxM3MoeScales,
}

impl MiniMaxM3MoeFfnTensors {
    pub fn uses_merged_gate_up(&self) -> bool {
        self.ffn_gate_up_exps.is_some()
    }
}

#[derive(Clone, Debug)]
pub enum MiniMaxM3FfnTensors {
    Dense(MiniMaxM3DenseFfnTensors),
    Moe(MiniMaxM3MoeFfnTensors),
}

#[derive(Clone, Debug)]
pub struct MiniMaxM3LayerTensors {
    pub index: u32,
    pub kind: MiniMaxM3LayerKind,
    pub attn_norm: GgufTensorInfo,
    pub ffn_norm: GgufTensorInfo,
    pub attention: MiniMaxM3AttentionTensors,
    pub ffn: MiniMaxM3FfnTensors,
}

/// DSpark multi-token-prediction (MTP) speculative draft head tensors.
/// Supports both dedicated `dspark.*` naming and `blk.<N>.nextn.*` naming.
#[derive(Clone, Debug)]
pub struct MiniMaxM3DsparkMtpTensors {
    pub enorm: GgufTensorInfo,
    pub hnorm: GgufTensorInfo,
    pub eh_proj: GgufTensorInfo,
    pub eh_proj_scale: Option<GgufTensorInfo>,
    pub draft_layers: Vec<MiniMaxM3LayerTensors>,
    pub head_norm: Option<GgufTensorInfo>,
    pub head: Option<GgufTensorInfo>,
    pub embed_tokens: Option<GgufTensorInfo>,
    /// Optional I32 table mapping restricted draft vocab indices `[0..dspark_vocab_size)`
    /// back to full-model token IDs.
    pub draft_vocab_map: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct MiniMaxM3Tensors {
    pub stage: MiniMaxLayerStage,
    pub globals: MiniMaxM3GlobalTensors,
    pub layers: Vec<MiniMaxM3LayerTensors>,
    pub dspark_mtp: Option<MiniMaxM3DsparkMtpTensors>,
}

impl MiniMaxM3Tensors {
    pub fn from_model(model: &LlamaModel) -> Result<Self> {
        Self::from_model_with_mtp(model, false)
    }

    pub fn from_model_with_mtp(model: &LlamaModel, load_mtp: bool) -> Result<Self> {
        let cfg = model.require_minimax_m3()?;
        let main_blocks = cfg.main_block_count()? as usize;
        Self::from_model_for_stage(model, MiniMaxLayerStage::full(main_blocks), load_mtp)
    }

    /// Resolve ONLY the tensors belonging to `stage` (plus DSpark MTP when
    /// `stage.include_head && load_mtp && cfg.has_mtp()`).
    pub fn from_model_for_stage(
        model: &LlamaModel,
        stage: MiniMaxLayerStage,
        load_mtp: bool,
    ) -> Result<Self> {
        let cfg = model.require_minimax_m3()?;
        let main_blocks = cfg.main_block_count()? as usize;
        stage.validate(main_blocks)?;

        let has_explicit_output = optional_tensor(model, "output.weight").is_some();
        let token_embd = if stage.include_embed || (stage.include_head && !has_explicit_output) {
            Some(required_tensor(model, "token_embd.weight")?)
        } else {
            None
        };
        let output_norm = if stage.include_head {
            Some(required_tensor(model, "output_norm.weight")?)
        } else {
            None
        };
        let output = if stage.include_head {
            Some(match optional_tensor(model, "output.weight") {
                Some(t) => t,
                None => token_embd
                    .clone()
                    .ok_or_else(|| LlamaError::format("missing output.weight and token_embd.weight"))?,
            })
        } else {
            None
        };

        let mut layers = Vec::with_capacity(stage.layer_count());
        for idx in stage.start_layer..stage.end_layer {
            let idx_u32 = idx as u32;
            let kind = if cfg.is_dense_layer(idx_u32) {
                MiniMaxM3LayerKind::Dense
            } else {
                MiniMaxM3LayerKind::Moe
            };
            layers.push(load_layer_tensors_with_prefix(
                model,
                cfg,
                &format!("blk.{idx_u32}"),
                idx_u32,
                kind,
            )?);
        }

        let dspark_mtp = if stage.include_head && load_mtp && cfg.has_mtp() {
            Some(load_dspark_mtp_tensors(model, cfg, main_blocks as u32)?)
        } else {
            None
        };

        Ok(Self {
            stage,
            globals: MiniMaxM3GlobalTensors {
                token_embd,
                output_norm,
                output,
            },
            layers,
            dspark_mtp,
        })
    }

    pub fn tied_output_embd(&self, model: &LlamaModel) -> bool {
        model.gguf.get_tensor("output.weight").is_none()
    }

    pub fn unique_tensor_count(&self) -> usize {
        self.unique_tensors().len()
    }

    pub fn total_tensor_bytes(&self) -> u64 {
        self.unique_tensors()
            .into_iter()
            .map(|tensor| tensor.size_bytes)
            .sum()
    }

    pub fn weight_layout(&self) -> Result<GgufWeightLayout> {
        GgufWeightLayout::from_tensors(self.unique_tensors())
    }

    pub fn unique_tensors(&self) -> Vec<GgufTensorInfo> {
        let mut tensors = BTreeMap::new();
        self.visit_tensors(|tensor| {
            tensors
                .entry(tensor.name.clone())
                .or_insert_with(|| tensor.clone());
        });
        tensors.into_values().collect()
    }

    fn visit_tensors(&self, mut visit: impl FnMut(&GgufTensorInfo)) {
        visit_optional(&self.globals.token_embd, &mut visit);
        visit_optional(&self.globals.output_norm, &mut visit);
        visit_optional(&self.globals.output, &mut visit);

        for layer in &self.layers {
            visit_layer_tensors(layer, &mut visit);
        }

        if let Some(mtp) = &self.dspark_mtp {
            visit(&mtp.enorm);
            visit(&mtp.hnorm);
            visit(&mtp.eh_proj);
            visit_optional(&mtp.eh_proj_scale, &mut visit);
            for layer in &mtp.draft_layers {
                visit_layer_tensors(layer, &mut visit);
            }
            visit_optional(&mtp.head_norm, &mut visit);
            visit_optional(&mtp.head, &mut visit);
            visit_optional(&mtp.embed_tokens, &mut visit);
            visit_optional(&mtp.draft_vocab_map, &mut visit);
        }
    }
}

fn visit_layer_tensors(layer: &MiniMaxM3LayerTensors, visit: &mut impl FnMut(&GgufTensorInfo)) {
    visit(&layer.attn_norm);
    visit(&layer.ffn_norm);
    visit(&layer.attention.wq);
    visit(&layer.attention.wk);
    visit(&layer.attention.wv);
    visit(&layer.attention.wo);
    visit_optional(&layer.attention.attn_q_norm, visit);
    visit_optional(&layer.attention.attn_k_norm, visit);
    visit_optional(&layer.attention.scales.wq, visit);
    visit_optional(&layer.attention.scales.wk, visit);
    visit_optional(&layer.attention.scales.wv, visit);
    visit_optional(&layer.attention.scales.wo, visit);

    match &layer.ffn {
        MiniMaxM3FfnTensors::Dense(dense) => {
            visit(&dense.ffn_gate);
            visit(&dense.ffn_up);
            visit(&dense.ffn_down);
            visit_optional(&dense.scales.ffn_gate, visit);
            visit_optional(&dense.scales.ffn_up, visit);
            visit_optional(&dense.scales.ffn_down, visit);
        }
        MiniMaxM3FfnTensors::Moe(moe) => {
            visit(&moe.ffn_gate_inp);
            visit_optional(&moe.ffn_exp_probs_b, visit);
            visit_optional(&moe.ffn_gate_up_exps, visit);
            visit_optional(&moe.ffn_gate_exps, visit);
            visit_optional(&moe.ffn_up_exps, visit);
            visit(&moe.ffn_down_exps);
            visit_optional(&moe.scales.ffn_gate_exps, visit);
            visit_optional(&moe.scales.ffn_up_exps, visit);
            visit_optional(&moe.scales.ffn_down_exps, visit);
            if let Some(shared) = &moe.shared_expert {
                visit(&shared.ffn_gate_shexp);
                visit(&shared.ffn_up_shexp);
                visit(&shared.ffn_down_shexp);
                visit_optional(&shared.ffn_gate_inp_shexp, visit);
                visit_optional(&shared.scales.ffn_gate_shexp, visit);
                visit_optional(&shared.scales.ffn_up_shexp, visit);
                visit_optional(&shared.scales.ffn_down_shexp, visit);
            }
        }
    }
}

fn load_layer_tensors_with_prefix(
    model: &LlamaModel,
    cfg: &MiniMaxM3Config,
    prefix: &str,
    index: u32,
    kind: MiniMaxM3LayerKind,
) -> Result<MiniMaxM3LayerTensors> {
    let attn_norm = required_tensor(model, &format!("{prefix}.attn_norm.weight"))?;
    let ffn_norm = optional_tensor(model, &format!("{prefix}.ffn_norm.weight"))
        .or_else(|| optional_tensor(model, &format!("{prefix}.post_attention_norm.weight")))
        .ok_or_else(|| {
            LlamaError::format(format!(
                "layer '{}' missing both ffn_norm.weight and post_attention_norm.weight",
                prefix
            ))
        })?;

    let attn_q_norm = if cfg.use_qk_norm {
        Some(required_tensor(model, &format!("{prefix}.attn_q_norm.weight"))?)
    } else {
        optional_tensor(model, &format!("{prefix}.attn_q_norm.weight"))
    };
    let attn_k_norm = if cfg.use_qk_norm {
        Some(required_tensor(model, &format!("{prefix}.attn_k_norm.weight"))?)
    } else {
        optional_tensor(model, &format!("{prefix}.attn_k_norm.weight"))
    };

    let attention = MiniMaxM3AttentionTensors {
        wq: required_tensor(model, &format!("{prefix}.attn_q.weight"))?,
        wk: required_tensor(model, &format!("{prefix}.attn_k.weight"))?,
        wv: required_tensor(model, &format!("{prefix}.attn_v.weight"))?,
        wo: required_tensor(model, &format!("{prefix}.attn_output.weight"))?,
        attn_q_norm,
        attn_k_norm,
        scales: MiniMaxM3AttentionScales {
            wq: optional_tensor(model, &format!("{prefix}.attn_q.scale")),
            wk: optional_tensor(model, &format!("{prefix}.attn_k.scale")),
            wv: optional_tensor(model, &format!("{prefix}.attn_v.scale")),
            wo: optional_tensor(model, &format!("{prefix}.attn_output.scale")),
        },
    };

    let ffn = match kind {
        MiniMaxM3LayerKind::Dense => MiniMaxM3FfnTensors::Dense(MiniMaxM3DenseFfnTensors {
            ffn_gate: required_tensor(model, &format!("{prefix}.ffn_gate.weight"))?,
            ffn_up: required_tensor(model, &format!("{prefix}.ffn_up.weight"))?,
            ffn_down: required_tensor(model, &format!("{prefix}.ffn_down.weight"))?,
            scales: MiniMaxM3DenseFfnScales {
                ffn_gate: optional_tensor(model, &format!("{prefix}.ffn_gate.scale")),
                ffn_up: optional_tensor(model, &format!("{prefix}.ffn_up.scale")),
                ffn_down: optional_tensor(model, &format!("{prefix}.ffn_down.scale")),
            },
        }),
        MiniMaxM3LayerKind::Moe => {
            let ffn_gate_up_exps =
                optional_tensor(model, &format!("{prefix}.ffn_gate_up_exps.weight"));
            let ffn_gate_exps = optional_tensor(model, &format!("{prefix}.ffn_gate_exps.weight"));
            let ffn_up_exps = optional_tensor(model, &format!("{prefix}.ffn_up_exps.weight"));
            if ffn_gate_up_exps.is_none() && (ffn_gate_exps.is_none() || ffn_up_exps.is_none()) {
                return Err(LlamaError::format(format!(
                    "minimax-m3 layer '{}' missing routed expert weights: expected either ffn_gate_up_exps.weight or both ffn_gate_exps.weight and ffn_up_exps.weight",
                    prefix
                )));
            }
            let ffn_exp_probs_b =
                optional_tensor(model, &format!("{prefix}.exp_probs_b.bias"))
                    .or_else(|| optional_tensor(model, &format!("{prefix}.ffn_gate_inp.bias")));

            let shared_expert = if cfg.expert_shared_count > 0
                || optional_tensor(model, &format!("{prefix}.ffn_gate_shexp.weight")).is_some()
            {
                Some(MiniMaxM3SharedExpertTensors {
                    ffn_gate_shexp: required_tensor(
                        model,
                        &format!("{prefix}.ffn_gate_shexp.weight"),
                    )?,
                    ffn_up_shexp: required_tensor(
                        model,
                        &format!("{prefix}.ffn_up_shexp.weight"),
                    )?,
                    ffn_down_shexp: required_tensor(
                        model,
                        &format!("{prefix}.ffn_down_shexp.weight"),
                    )?,
                    ffn_gate_inp_shexp: optional_tensor(
                        model,
                        &format!("{prefix}.ffn_gate_inp_shexp.weight"),
                    ),
                    scales: MiniMaxM3SharedExpertScales {
                        ffn_gate_shexp: optional_tensor(
                            model,
                            &format!("{prefix}.ffn_gate_shexp.scale"),
                        ),
                        ffn_up_shexp: optional_tensor(
                            model,
                            &format!("{prefix}.ffn_up_shexp.scale"),
                        ),
                        ffn_down_shexp: optional_tensor(
                            model,
                            &format!("{prefix}.ffn_down_shexp.scale"),
                        ),
                    },
                })
            } else {
                None
            };

            MiniMaxM3FfnTensors::Moe(MiniMaxM3MoeFfnTensors {
                ffn_gate_inp: required_tensor(model, &format!("{prefix}.ffn_gate_inp.weight"))?,
                ffn_exp_probs_b,
                ffn_gate_up_exps,
                ffn_gate_exps,
                ffn_up_exps,
                ffn_down_exps: required_tensor(model, &format!("{prefix}.ffn_down_exps.weight"))?,
                shared_expert,
                scales: MiniMaxM3MoeScales {
                    ffn_gate_exps: optional_tensor(
                        model,
                        &format!("{prefix}.ffn_gate_exps.scale"),
                    ),
                    ffn_up_exps: optional_tensor(model, &format!("{prefix}.ffn_up_exps.scale")),
                    ffn_down_exps: optional_tensor(
                        model,
                        &format!("{prefix}.ffn_down_exps.scale"),
                    ),
                },
            })
        }
    };

    Ok(MiniMaxM3LayerTensors {
        index,
        kind,
        attn_norm,
        ffn_norm,
        attention,
        ffn,
    })
}

fn load_dspark_mtp_tensors(
    model: &LlamaModel,
    cfg: &MiniMaxM3Config,
    main_blocks: u32,
) -> Result<MiniMaxM3DsparkMtpTensors> {
    let uses_dspark_prefix = optional_tensor(model, "dspark.enorm.weight").is_some()
        || optional_tensor(model, "mtp.enorm.weight").is_some();

    let (enorm, hnorm, eh_proj, eh_proj_scale, head_norm, head, embed_tokens, draft_vocab_map) =
        if uses_dspark_prefix {
            let ns = if optional_tensor(model, "dspark.enorm.weight").is_some() {
                "dspark"
            } else {
                "mtp"
            };
            (
                required_tensor(model, &format!("{ns}.enorm.weight"))?,
                required_tensor(model, &format!("{ns}.hnorm.weight"))?,
                required_tensor(model, &format!("{ns}.eh_proj.weight"))?,
                optional_tensor(model, &format!("{ns}.eh_proj.scale")),
                optional_tensor(model, &format!("{ns}.head_norm.weight"))
                    .or_else(|| optional_tensor(model, &format!("{ns}.shared_head_norm.weight"))),
                optional_tensor(model, &format!("{ns}.head.weight"))
                    .or_else(|| optional_tensor(model, &format!("{ns}.shared_head_head.weight"))),
                optional_tensor(model, &format!("{ns}.embed_tokens.weight")),
                optional_tensor(model, &format!("{ns}.vocab_map")),
            )
        } else {
            let p = format!("blk.{main_blocks}.nextn");
            (
                required_tensor(model, &format!("{p}.enorm.weight"))?,
                required_tensor(model, &format!("{p}.hnorm.weight"))?,
                required_tensor(model, &format!("{p}.eh_proj.weight"))?,
                optional_tensor(model, &format!("{p}.eh_proj.scale")),
                optional_tensor(model, &format!("{p}.shared_head_norm.weight")),
                optional_tensor(model, &format!("{p}.shared_head_head.weight")),
                optional_tensor(model, &format!("{p}.embed_tokens.weight")),
                optional_tensor(model, &format!("{p}.vocab_map")),
            )
        };

    let n_draft = cfg.dspark_draft_layers.max(cfg.nextn_predict_layers).max(1);
    let mut draft_layers = Vec::with_capacity(n_draft as usize);
    for d in 0..n_draft {
        let prefix = if optional_tensor(model, &format!("dspark.blk.{d}.attn_norm.weight")).is_some()
        {
            format!("dspark.blk.{d}")
        } else if optional_tensor(model, &format!("mtp.blk.{d}.attn_norm.weight")).is_some() {
            format!("mtp.blk.{d}")
        } else {
            format!("blk.{}", main_blocks + d)
        };
        let is_moe = optional_tensor(model, &format!("{prefix}.ffn_gate_inp.weight")).is_some();
        let kind = if is_moe {
            MiniMaxM3LayerKind::Moe
        } else {
            MiniMaxM3LayerKind::Dense
        };
        draft_layers.push(load_layer_tensors_with_prefix(
            model,
            cfg,
            &prefix,
            main_blocks + d,
            kind,
        )?);
    }

    Ok(MiniMaxM3DsparkMtpTensors {
        enorm,
        hnorm,
        eh_proj,
        eh_proj_scale,
        draft_layers,
        head_norm,
        head,
        embed_tokens,
        draft_vocab_map,
    })
}

fn visit_optional<'a>(
    tensor: &'a Option<GgufTensorInfo>,
    visit: &mut impl FnMut(&'a GgufTensorInfo),
) {
    if let Some(tensor) = tensor.as_ref() {
        visit(tensor);
    }
}

fn required_tensor(model: &LlamaModel, name: &str) -> Result<GgufTensorInfo> {
    Ok(model.gguf.require_tensor(name).cloned()?)
}

fn optional_tensor(model: &LlamaModel, name: &str) -> Option<GgufTensorInfo> {
    model.gguf.get_tensor(name).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asymmetric_60l_stage_plan_and_placement_skip_non_local_layers() {
        let stages = MiniMaxLayerStage::asymmetric_plan(60, &[24, 8, 6, 6, 6, 6, 4]).unwrap();
        assert_eq!(stages.len(), 7);
        assert_eq!(stages[0], MiniMaxLayerStage::first(24));
        assert_eq!(stages[1], MiniMaxLayerStage::middle(24, 32));
        assert_eq!(stages[2], MiniMaxLayerStage::middle(32, 38));
        assert_eq!(stages[6], MiniMaxLayerStage::last(56, 60));

        // Middle stage [32..38): ONLY blk.32..37 are DeviceResident; everything else is Skip!
        let mid_policy = placement_for_stage(&stages[2]);
        assert_eq!(mid_policy("token_embd.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("output_norm.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("output.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("dspark.enorm.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("mtp.eh_proj.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("vision.patch_embd.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("blk.31.attn_q.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("blk.32.attn_q.weight"), TensorPlacement::DeviceResident);
        assert_eq!(mid_policy("blk.37.ffn_down_exps.weight"), TensorPlacement::DeviceResident);
        assert_eq!(mid_policy("blk.38.attn_q.weight"), TensorPlacement::Skip);
        assert_eq!(mid_policy("blk.60.nextn.enorm.weight"), TensorPlacement::Skip);

        // Stage 0 owns embed + vision + layers 0..24, skips head + mtp + layers 24..60.
        let s0_policy = placement_for_stage(&stages[0]);
        assert_eq!(s0_policy("token_embd.weight"), TensorPlacement::DeviceResident);
        assert_eq!(s0_policy("vision.patch_embd.weight"), TensorPlacement::DeviceResident);
        assert_eq!(s0_policy("blk.0.ffn_gate.weight"), TensorPlacement::DeviceResident);
        assert_eq!(s0_policy("blk.23.ffn_down_exps.weight"), TensorPlacement::DeviceResident);
        assert_eq!(s0_policy("blk.24.attn_q.weight"), TensorPlacement::Skip);
        assert_eq!(s0_policy("output.weight"), TensorPlacement::Skip);
        assert_eq!(s0_policy("dspark.enorm.weight"), TensorPlacement::Skip);

        // Final stage [56..60) owns layers 56..60 + head + DSpark MTP, skips embed & layers 0..56.
        let last_policy = placement_for_stage(&stages[6]);
        assert_eq!(last_policy("token_embd.weight"), TensorPlacement::Skip);
        assert_eq!(last_policy("blk.55.attn_q.weight"), TensorPlacement::Skip);
        assert_eq!(last_policy("blk.56.attn_q.weight"), TensorPlacement::DeviceResident);
        assert_eq!(last_policy("blk.59.ffn_down_exps.weight"), TensorPlacement::DeviceResident);
        assert_eq!(last_policy("output_norm.weight"), TensorPlacement::DeviceResident);
        assert_eq!(last_policy("output.weight"), TensorPlacement::DeviceResident);
        assert_eq!(last_policy("dspark.enorm.weight"), TensorPlacement::DeviceResident);
        assert_eq!(last_policy("dspark.blk.0.attn_q.weight"), TensorPlacement::DeviceResident);
    }

    #[test]
    fn config_aware_placement_skips_mtp_when_disabled() {
        let cfg = MiniMaxM3Config::default_m3();
        let stage = MiniMaxLayerStage::last(56, 60);
        let policy_no_mtp = placement_for_stage_with_config(&stage, &cfg, false, false).unwrap();
        assert_eq!(policy_no_mtp("output.weight"), TensorPlacement::DeviceResident);
        assert_eq!(policy_no_mtp("dspark.enorm.weight"), TensorPlacement::Skip);
        assert_eq!(policy_no_mtp("blk.60.attn_q.weight"), TensorPlacement::Skip);

        let policy_with_mtp = placement_for_stage_with_config(&stage, &cfg, true, false).unwrap();
        assert_eq!(policy_with_mtp("dspark.enorm.weight"), TensorPlacement::DeviceResident);
        assert_eq!(policy_with_mtp("blk.60.attn_q.weight"), TensorPlacement::DeviceResident);
    }
}
