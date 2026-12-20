use std::collections::BTreeMap;

use crate::context::Context;
use crate::error::{LlamaError, Result};
use crate::gguf::GgufTensorInfo;
use crate::model::LlamaModel;
use crate::weights::{classify_ple_tensor_placement, GgufWeightLayout, LoadedGgufWeights};
use makepad_ai_loader::quant::f32_to_f16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Qwen4LayerKind {
    /// Qwen Sparse Attention (QSA) layer (every `full_attention_interval`-th block).
    Qsa,
    /// Gated DeltaNet linear-recurrent layer (3 per QSA block in default 40L layout).
    Recurrent,
}

impl Qwen4LayerKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Qsa => "qsa",
            Self::Recurrent => "recurrent",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Qwen4GlobalTensors {
    pub token_embd: GgufTensorInfo,
    pub output_norm: GgufTensorInfo,
    pub output: GgufTensorInfo,
}

/// Per-Layer Embeddings (PLE) n-gram table and optional projection/gating weights.
/// The lookup `table` uses `TensorPlacement::HostMmap` by default (zero VRAM upload)
/// unless `ple_in_vram` (`--ple-vram`) is enabled.
#[derive(Clone, Debug)]
pub struct Qwen4PleTensors {
    pub table: GgufTensorInfo,
    pub proj: Option<GgufTensorInfo>,
    pub proj_scale: Option<GgufTensorInfo>,
    pub gate: Option<GgufTensorInfo>,
    pub norm: Option<GgufTensorInfo>,
}

/// Manifold-Constrained Hyper-Connections (mHC) weights for one sublayer (attention or FFN).
#[derive(Clone, Debug)]
pub struct Qwen4MhcSublayerTensors {
    pub h_pre: GgufTensorInfo,
    pub h_post: GgufTensorInfo,
    pub h_res: GgufTensorInfo,
    pub dyn_proj: Option<GgufTensorInfo>,
    pub alpha_pre: Option<GgufTensorInfo>,
    pub alpha_post: Option<GgufTensorInfo>,
    pub alpha_res: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug, Default)]
pub struct Qwen4LayerMhcTensors {
    pub attn: Option<Qwen4MhcSublayerTensors>,
    pub ffn: Option<Qwen4MhcSublayerTensors>,
}

impl Qwen4LayerMhcTensors {
    pub fn is_empty(&self) -> bool {
        self.attn.is_none() && self.ffn.is_none()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Qwen4QsaScales {
    pub wq: Option<GgufTensorInfo>,
    pub wk: Option<GgufTensorInfo>,
    pub wv: Option<GgufTensorInfo>,
    pub wo: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen4QsaTensors {
    pub wq: GgufTensorInfo,
    pub wk: GgufTensorInfo,
    pub wv: GgufTensorInfo,
    pub wo: GgufTensorInfo,
    pub attn_q_norm: GgufTensorInfo,
    pub attn_k_norm: GgufTensorInfo,
    pub qsa_q_proj: Option<GgufTensorInfo>,
    pub qsa_k_proj: Option<GgufTensorInfo>,
    pub scales: Qwen4QsaScales,
}

#[derive(Clone, Debug, Default)]
pub struct Qwen4RecurrentScales {
    pub wqkv: Option<GgufTensorInfo>,
    pub wqkv_gate: Option<GgufTensorInfo>,
    pub ssm_out: Option<GgufTensorInfo>,
    pub ssm_alpha: Option<GgufTensorInfo>,
    pub ssm_beta: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen4RecurrentTensors {
    pub wqkv: GgufTensorInfo,
    pub wqkv_gate: GgufTensorInfo,
    pub ssm_conv1d: GgufTensorInfo,
    pub ssm_dt: GgufTensorInfo,
    pub ssm_a: GgufTensorInfo,
    pub ssm_beta: GgufTensorInfo,
    pub ssm_alpha: GgufTensorInfo,
    pub ssm_norm: GgufTensorInfo,
    pub ssm_out: GgufTensorInfo,
    pub scales: Qwen4RecurrentScales,
}

#[derive(Clone, Debug, Default)]
pub struct Qwen4MoeScales {
    pub ffn_gate_exps: Option<GgufTensorInfo>,
    pub ffn_up_exps: Option<GgufTensorInfo>,
    pub ffn_down_exps: Option<GgufTensorInfo>,
    pub ffn_gate_shexp: Option<GgufTensorInfo>,
    pub ffn_up_shexp: Option<GgufTensorInfo>,
    pub ffn_down_shexp: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen4MoeTensors {
    pub ffn_gate_inp: GgufTensorInfo,
    pub ffn_gate_up_exps: Option<GgufTensorInfo>,
    pub ffn_gate_exps: Option<GgufTensorInfo>,
    pub ffn_up_exps: Option<GgufTensorInfo>,
    pub ffn_down_exps: GgufTensorInfo,
    pub ffn_gate_inp_shexp: Option<GgufTensorInfo>,
    pub ffn_gate_shexp: Option<GgufTensorInfo>,
    pub ffn_up_shexp: Option<GgufTensorInfo>,
    pub ffn_down_shexp: Option<GgufTensorInfo>,
    pub scales: Qwen4MoeScales,
}

impl Qwen4MoeTensors {
    pub fn uses_merged_gate_up(&self) -> bool {
        self.ffn_gate_up_exps.is_some()
    }

    pub fn has_shared_expert(&self) -> bool {
        self.ffn_gate_shexp.is_some()
            && self.ffn_up_shexp.is_some()
            && self.ffn_down_shexp.is_some()
    }
}

#[derive(Clone, Debug)]
pub struct Qwen4LayerTensors {
    pub index: u32,
    pub kind: Qwen4LayerKind,
    pub attn_norm: GgufTensorInfo,
    pub post_attention_norm: GgufTensorInfo,
    pub qsa: Option<Qwen4QsaTensors>,
    pub recurrent: Option<Qwen4RecurrentTensors>,
    pub moe: Qwen4MoeTensors,
    pub mhc: Qwen4LayerMhcTensors,
}

/// Trailing `blk.N.nextn.*` MoE MTP draft head tensors.
#[derive(Clone, Debug)]
pub struct Qwen4MtpTensors {
    pub layer_index: u32,
    pub enorm: GgufTensorInfo,
    pub hnorm: GgufTensorInfo,
    pub eh_proj: GgufTensorInfo,
    pub eh_proj_scale: Option<GgufTensorInfo>,
    pub shared_head_norm: Option<GgufTensorInfo>,
    pub shared_head: Option<GgufTensorInfo>,
    pub embed_tokens: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen4Tensors {
    pub globals: Qwen4GlobalTensors,
    pub ple: Option<Qwen4PleTensors>,
    /// Main blocks `0..main_block_count`, plus the MTP block appended last when `mtp` is `Some`.
    pub layers: Vec<Qwen4LayerTensors>,
    pub mtp: Option<Qwen4MtpTensors>,
    pub ple_in_vram: bool,
}

thread_local! {
    static PLE_TOKEN_HISTORY: std::cell::RefCell<Vec<i32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` with a scoped trailing token-ID history available to n-gram PLE gather
/// inside `build_hybrid_decode_writes` (restored automatically on return or panic).
pub(crate) fn with_ple_token_history<T>(history: &[i32], f: impl FnOnce() -> T) -> T {
    struct Guard(Vec<i32>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let prev = std::mem::take(&mut self.0);
            PLE_TOKEN_HISTORY.with(|cell| {
                *cell.borrow_mut() = prev;
            });
        }
    }
    let tail_start = history.len().saturating_sub(16);
    let prev = PLE_TOKEN_HISTORY.with(|cell| {
        let mut cur = cell.borrow_mut();
        let old = std::mem::take(&mut *cur);
        cur.extend_from_slice(&history[tail_start..]);
        old
    });
    let _guard = Guard(prev);
    f()
}

pub(crate) fn with_current_ple_token_history<T>(f: impl FnOnce(&[i32]) -> T) -> T {
    PLE_TOKEN_HISTORY.with(|cell| {
        let hist = cell.borrow();
        f(&hist)
    })
}

impl Qwen4Tensors {
    pub fn from_model(model: &LlamaModel) -> Result<Self> {
        Self::from_model_with_options(model, model.load_mtp(), model.ple_in_vram())
    }

    pub fn from_model_with_options(
        model: &LlamaModel,
        load_mtp: bool,
        ple_in_vram: bool,
    ) -> Result<Self> {
        let cfg = model.require_qwen4()?;
        let effective_ple_in_vram = ple_in_vram || cfg.ple_in_vram;
        let token_embd = required_tensor(model, "token_embd.weight")?;
        let output_norm = required_tensor(model, "output_norm.weight")?;
        let output = optional_tensor(model, "output.weight").unwrap_or_else(|| token_embd.clone());

        let inject_layer = cfg.effective_ple_inject_layer()?;
        let ple = load_ple_tensors(model, inject_layer);

        let main_block_count = cfg.main_block_count()?;
        let mut layers = Vec::with_capacity(main_block_count as usize + 1);
        for index in 0..main_block_count {
            let kind = layer_kind(index, cfg.full_attention_interval)?;
            layers.push(load_layer_tensors(model, index, kind)?);
        }

        let mtp = if load_mtp && cfg.nextn_predict_layers > 0 {
            if cfg.nextn_predict_layers != 1 {
                return Err(LlamaError::format(format!(
                    "qwen4 MTP draft supports exactly one nextn layer, model has {}",
                    cfg.nextn_predict_layers
                )));
            }
            let layer_index = main_block_count;
            layers.push(load_layer_tensors(model, layer_index, Qwen4LayerKind::Qsa)?);
            Some(Qwen4MtpTensors {
                layer_index,
                enorm: required_tensor(model, &layer_name(layer_index, "nextn.enorm", "weight"))?,
                hnorm: required_tensor(model, &layer_name(layer_index, "nextn.hnorm", "weight"))?,
                eh_proj: required_tensor(
                    model,
                    &layer_name(layer_index, "nextn.eh_proj", "weight"),
                )?,
                eh_proj_scale: optional_tensor(
                    model,
                    &layer_name(layer_index, "nextn.eh_proj", "scale"),
                ),
                shared_head_norm: optional_tensor(
                    model,
                    &layer_name(layer_index, "nextn.shared_head_norm", "weight"),
                ),
                shared_head: optional_tensor(
                    model,
                    &layer_name(layer_index, "nextn.shared_head_head", "weight"),
                ),
                embed_tokens: optional_tensor(
                    model,
                    &layer_name(layer_index, "nextn.embed_tokens", "weight"),
                ),
            })
        } else {
            None
        };

        Ok(Self {
            globals: Qwen4GlobalTensors {
                token_embd,
                output_norm,
                output,
            },
            ple,
            layers,
            mtp,
            ple_in_vram: effective_ple_in_vram,
        })
    }

    pub fn main_block_count(&self) -> usize {
        match &self.mtp {
            Some(mtp) => mtp.layer_index as usize,
            None => self.layers.len(),
        }
    }

    pub fn main_layers(&self) -> &[Qwen4LayerTensors] {
        &self.layers[..self.main_block_count()]
    }

    pub fn has_mhc_weights(&self) -> bool {
        self.main_layers().iter().any(|l| !l.mhc.is_empty())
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

    /// Build weight layout placing PLE n-gram table in `HostMmap` by default
    /// (zero GPU upload) or `DeviceResident` when `ple_in_vram` is true.
    pub fn weight_layout(&self) -> Result<GgufWeightLayout> {
        self.weight_layout_with_ple(self.ple_in_vram)
    }

    pub fn weight_layout_with_ple(&self, ple_in_vram: bool) -> Result<GgufWeightLayout> {
        GgufWeightLayout::from_tensors_with_placement(self.unique_tensors(), |tensor| {
            classify_ple_tensor_placement(tensor, ple_in_vram)
        })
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
        visit(&self.globals.token_embd);
        visit(&self.globals.output_norm);
        visit(&self.globals.output);

        if let Some(ple) = &self.ple {
            visit(&ple.table);
            visit_optional(&ple.proj, &mut visit);
            visit_optional(&ple.proj_scale, &mut visit);
            visit_optional(&ple.gate, &mut visit);
            visit_optional(&ple.norm, &mut visit);
        }

        for layer in &self.layers {
            visit(&layer.attn_norm);
            visit(&layer.post_attention_norm);

            if let Some(qsa) = &layer.qsa {
                visit(&qsa.wq);
                visit(&qsa.wk);
                visit(&qsa.wv);
                visit(&qsa.wo);
                visit(&qsa.attn_q_norm);
                visit(&qsa.attn_k_norm);
                visit_optional(&qsa.qsa_q_proj, &mut visit);
                visit_optional(&qsa.qsa_k_proj, &mut visit);
                visit_optional(&qsa.scales.wq, &mut visit);
                visit_optional(&qsa.scales.wk, &mut visit);
                visit_optional(&qsa.scales.wv, &mut visit);
                visit_optional(&qsa.scales.wo, &mut visit);
            }

            if let Some(recurrent) = &layer.recurrent {
                visit(&recurrent.wqkv);
                visit(&recurrent.wqkv_gate);
                visit(&recurrent.ssm_conv1d);
                visit(&recurrent.ssm_dt);
                visit(&recurrent.ssm_a);
                visit(&recurrent.ssm_beta);
                visit(&recurrent.ssm_alpha);
                visit(&recurrent.ssm_norm);
                visit(&recurrent.ssm_out);
                visit_optional(&recurrent.scales.wqkv, &mut visit);
                visit_optional(&recurrent.scales.wqkv_gate, &mut visit);
                visit_optional(&recurrent.scales.ssm_out, &mut visit);
                visit_optional(&recurrent.scales.ssm_alpha, &mut visit);
                visit_optional(&recurrent.scales.ssm_beta, &mut visit);
            }

            visit(&layer.moe.ffn_gate_inp);
            visit_optional(&layer.moe.ffn_gate_up_exps, &mut visit);
            visit_optional(&layer.moe.ffn_gate_exps, &mut visit);
            visit_optional(&layer.moe.ffn_up_exps, &mut visit);
            visit(&layer.moe.ffn_down_exps);
            visit_optional(&layer.moe.ffn_gate_inp_shexp, &mut visit);
            visit_optional(&layer.moe.ffn_gate_shexp, &mut visit);
            visit_optional(&layer.moe.ffn_up_shexp, &mut visit);
            visit_optional(&layer.moe.ffn_down_shexp, &mut visit);
            visit_optional(&layer.moe.scales.ffn_gate_exps, &mut visit);
            visit_optional(&layer.moe.scales.ffn_up_exps, &mut visit);
            visit_optional(&layer.moe.scales.ffn_down_exps, &mut visit);
            visit_optional(&layer.moe.scales.ffn_gate_shexp, &mut visit);
            visit_optional(&layer.moe.scales.ffn_up_shexp, &mut visit);
            visit_optional(&layer.moe.scales.ffn_down_shexp, &mut visit);

            for sub in [&layer.mhc.attn, &layer.mhc.ffn].into_iter().flatten() {
                visit(&sub.h_pre);
                visit(&sub.h_post);
                visit(&sub.h_res);
                visit_optional(&sub.dyn_proj, &mut visit);
                visit_optional(&sub.alpha_pre, &mut visit);
                visit_optional(&sub.alpha_post, &mut visit);
                visit_optional(&sub.alpha_res, &mut visit);
            }
        }

        if let Some(mtp) = &self.mtp {
            visit(&mtp.enorm);
            visit(&mtp.hnorm);
            visit(&mtp.eh_proj);
            visit_optional(&mtp.eh_proj_scale, &mut visit);
            visit_optional(&mtp.shared_head_norm, &mut visit);
            visit_optional(&mtp.shared_head, &mut visit);
            visit_optional(&mtp.embed_tokens, &mut visit);
        }
    }
}

fn load_ple_tensors(model: &LlamaModel, inject_layer: u32) -> Option<Qwen4PleTensors> {
    let table = [
        "per_layer_token_embd.weight",
        "ple_ngram_embd.weight",
        "ple_table.weight",
        "ple_embd.weight",
        "ple_token_embd.weight",
    ]
    .into_iter()
    .find_map(|name| optional_tensor(model, name))?;

    let proj = optional_tensor(model, "ple_proj.weight")
        .or_else(|| optional_tensor(model, "per_layer_model_proj.weight"))
        .or_else(|| optional_tensor(model, &layer_name(inject_layer, "ple_proj", "weight")));
    let proj_scale = optional_tensor(model, "ple_proj.scale")
        .or_else(|| optional_tensor(model, &layer_name(inject_layer, "ple_proj", "scale")));
    let gate = optional_tensor(model, "ple_gate.weight")
        .or_else(|| optional_tensor(model, &layer_name(inject_layer, "ple_gate", "weight")));
    let norm = optional_tensor(model, "ple_norm.weight")
        .or_else(|| optional_tensor(model, "per_layer_proj_norm.weight"))
        .or_else(|| optional_tensor(model, &layer_name(inject_layer, "ple_norm", "weight")));

    Some(Qwen4PleTensors {
        table,
        proj,
        proj_scale,
        gate,
        norm,
    })
}

fn load_mhc_sublayer(
    model: &LlamaModel,
    index: u32,
    stem: &str,
) -> Option<Qwen4MhcSublayerTensors> {
    let h_pre = optional_tensor(model, &format!("blk.{index}.hc_{stem}_pre.weight"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_pre.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_h_pre.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_pre.weight")))?;
    let h_post = optional_tensor(model, &format!("blk.{index}.hc_{stem}_post.weight"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_post.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_h_post.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_post.weight")))?;
    let h_res = optional_tensor(model, &format!("blk.{index}.hc_{stem}_res.weight"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_res.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_h_res.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_res.weight")))?;
    let dyn_proj = optional_tensor(model, &format!("blk.{index}.hc_{stem}_proj.weight"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_proj.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_dyn_proj.weight")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_proj.weight")));
    let alpha_pre = optional_tensor(model, &format!("blk.{index}.hc_{stem}_alpha_pre"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_alpha_pre")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_alpha_pre")));
    let alpha_post = optional_tensor(model, &format!("blk.{index}.hc_{stem}_alpha_post"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_alpha_post")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_alpha_post")));
    let alpha_res = optional_tensor(model, &format!("blk.{index}.hc_{stem}_alpha_res"))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.{stem}_hc_alpha_res")))
        .or_else(|| optional_tensor(model, &format!("blk.{index}.mhc_{stem}_alpha_res")));
    Some(Qwen4MhcSublayerTensors {
        h_pre,
        h_post,
        h_res,
        dyn_proj,
        alpha_pre,
        alpha_post,
        alpha_res,
    })
}

fn load_layer_tensors(
    model: &LlamaModel,
    index: u32,
    kind: Qwen4LayerKind,
) -> Result<Qwen4LayerTensors> {
    let attn_norm = required_tensor(model, &layer_name(index, "attn_norm", "weight"))?;
    let post_attention_norm =
        required_tensor(model, &layer_name(index, "post_attention_norm", "weight"))?;

    let qsa = match kind {
        Qwen4LayerKind::Qsa => Some(Qwen4QsaTensors {
            wq: required_tensor(model, &layer_name(index, "attn_q", "weight"))?,
            wk: required_tensor(model, &layer_name(index, "attn_k", "weight"))?,
            wv: required_tensor(model, &layer_name(index, "attn_v", "weight"))?,
            wo: required_tensor(model, &layer_name(index, "attn_output", "weight"))?,
            attn_q_norm: required_tensor(model, &layer_name(index, "attn_q_norm", "weight"))?,
            attn_k_norm: required_tensor(model, &layer_name(index, "attn_k_norm", "weight"))?,
            qsa_q_proj: optional_tensor(model, &layer_name(index, "qsa_q", "weight"))
                .or_else(|| optional_tensor(model, &layer_name(index, "attn_qsa_q", "weight"))),
            qsa_k_proj: optional_tensor(model, &layer_name(index, "qsa_k", "weight"))
                .or_else(|| optional_tensor(model, &layer_name(index, "attn_qsa_k", "weight"))),
            scales: Qwen4QsaScales {
                wq: optional_tensor(model, &layer_name(index, "attn_q", "scale")),
                wk: optional_tensor(model, &layer_name(index, "attn_k", "scale")),
                wv: optional_tensor(model, &layer_name(index, "attn_v", "scale")),
                wo: optional_tensor(model, &layer_name(index, "attn_output", "scale")),
            },
        }),
        Qwen4LayerKind::Recurrent => None,
    };

    let recurrent = match kind {
        Qwen4LayerKind::Qsa => None,
        Qwen4LayerKind::Recurrent => Some(Qwen4RecurrentTensors {
            wqkv: required_tensor(model, &layer_name(index, "attn_qkv", "weight"))?,
            wqkv_gate: required_tensor(model, &layer_name(index, "attn_gate", "weight"))?,
            ssm_conv1d: required_tensor(model, &layer_name(index, "ssm_conv1d", "weight"))?,
            ssm_dt: required_tensor(model, &layer_name(index, "ssm_dt", "bias"))?,
            ssm_a: required_tensor(model, &layer_scalar_name(index, "ssm_a"))?,
            ssm_beta: required_tensor(model, &layer_name(index, "ssm_beta", "weight"))?,
            ssm_alpha: required_tensor(model, &layer_name(index, "ssm_alpha", "weight"))?,
            ssm_norm: required_tensor(model, &layer_name(index, "ssm_norm", "weight"))?,
            ssm_out: required_tensor(model, &layer_name(index, "ssm_out", "weight"))?,
            scales: Qwen4RecurrentScales {
                wqkv: optional_tensor(model, &layer_name(index, "attn_qkv", "scale")),
                wqkv_gate: optional_tensor(model, &layer_name(index, "attn_gate", "scale")),
                ssm_out: optional_tensor(model, &layer_name(index, "ssm_out", "scale")),
                ssm_alpha: optional_tensor(model, &layer_name(index, "ssm_alpha", "scale")),
                ssm_beta: optional_tensor(model, &layer_name(index, "ssm_beta", "scale")),
            },
        }),
    };

    let ffn_gate_up_exps =
        optional_tensor(model, &layer_name(index, "ffn_gate_up_exps", "weight"));
    let ffn_gate_exps = optional_tensor(model, &layer_name(index, "ffn_gate_exps", "weight"));
    let ffn_up_exps = optional_tensor(model, &layer_name(index, "ffn_up_exps", "weight"));
    if ffn_gate_up_exps.is_none() && (ffn_gate_exps.is_none() || ffn_up_exps.is_none()) {
        return Err(LlamaError::format(format!(
            "qwen4 layer {index} is missing expert gate/up weights: expected either blk.{index}.ffn_gate_up_exps.weight or both blk.{index}.ffn_gate_exps.weight and blk.{index}.ffn_up_exps.weight"
        )));
    }

    let mhc = Qwen4LayerMhcTensors {
        attn: load_mhc_sublayer(model, index, "attn"),
        ffn: load_mhc_sublayer(model, index, "ffn"),
    };

    Ok(Qwen4LayerTensors {
        index,
        kind,
        attn_norm,
        post_attention_norm,
        qsa,
        recurrent,
        moe: Qwen4MoeTensors {
            ffn_gate_inp: required_tensor(model, &layer_name(index, "ffn_gate_inp", "weight"))?,
            ffn_gate_up_exps,
            ffn_gate_exps,
            ffn_up_exps,
            ffn_down_exps: required_tensor(model, &layer_name(index, "ffn_down_exps", "weight"))?,
            ffn_gate_inp_shexp: optional_tensor(
                model,
                &layer_name(index, "ffn_gate_inp_shexp", "weight"),
            ),
            ffn_gate_shexp: optional_tensor(model, &layer_name(index, "ffn_gate_shexp", "weight")),
            ffn_up_shexp: optional_tensor(model, &layer_name(index, "ffn_up_shexp", "weight")),
            ffn_down_shexp: optional_tensor(model, &layer_name(index, "ffn_down_shexp", "weight")),
            scales: Qwen4MoeScales {
                ffn_gate_exps: optional_tensor(
                    model,
                    &layer_name(index, "ffn_gate_exps", "scale"),
                ),
                ffn_up_exps: optional_tensor(model, &layer_name(index, "ffn_up_exps", "scale")),
                ffn_down_exps: optional_tensor(
                    model,
                    &layer_name(index, "ffn_down_exps", "scale"),
                ),
                ffn_gate_shexp: optional_tensor(
                    model,
                    &layer_name(index, "ffn_gate_shexp", "scale"),
                ),
                ffn_up_shexp: optional_tensor(model, &layer_name(index, "ffn_up_shexp", "scale")),
                ffn_down_shexp: optional_tensor(
                    model,
                    &layer_name(index, "ffn_down_shexp", "scale"),
                ),
            },
        },
        mhc,
    })
}

pub fn layer_kind(index: u32, full_attention_interval: u32) -> Result<Qwen4LayerKind> {
    if full_attention_interval == 0 {
        return Err(LlamaError::format(
            "qwen4 full_attention_interval must be greater than zero",
        ));
    }
    if (index + 1) % full_attention_interval == 0 {
        Ok(Qwen4LayerKind::Qsa)
    } else {
        Ok(Qwen4LayerKind::Recurrent)
    }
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

fn layer_name(index: u32, stem: &str, suffix: &str) -> String {
    format!("blk.{}.{}.{}", index, stem, suffix)
}

fn layer_scalar_name(index: u32, stem: &str) -> String {
    format!("blk.{}.{}", index, stem)
}

// ---- Deterministic PLE n-gram hashing & zero-copy HostMmap gather -----------------

/// Deterministic 64-bit SplitMix64 mixing step (platform-independent).
#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Deterministically hash an n-gram token slice with hash seed `hash_idx` into `0..n_buckets`.
#[inline]
pub fn ple_ngram_bucket(ngram: &[i32], hash_idx: u32, n_buckets: usize) -> usize {
    if n_buckets <= 1 {
        return 0;
    }
    let mut h = splitmix64(
        ((ngram.len() as u64) << 32)
            ^ u64::from(hash_idx).wrapping_mul(0x517c_c1b7_2722_0a95),
    );
    for &tok in ngram {
        h = splitmix64(h ^ (tok as u32 as u64));
    }
    (h as usize) % n_buckets
}

/// Compute all `ngram_order * hashes_per_ngram` bucket indices for every token in
/// `batch_tokens`, using trailing `history` tokens (when present) for cross-step
/// decode consistency.
pub fn ple_batch_bucket_indices(
    history: &[i32],
    batch_tokens: &[i32],
    ngram_order: u32,
    hashes_per_ngram: u32,
    n_buckets: usize,
) -> Vec<usize> {
    let order = ngram_order.max(1) as usize;
    let hashes = hashes_per_ngram.max(1);
    let per_tok = order * hashes as usize;
    let mut out = Vec::with_capacity(batch_tokens.len() * per_tok);
    ple_batch_bucket_indices_into(history, batch_tokens, ngram_order, hashes_per_ngram, n_buckets, &mut out);
    out
}

pub fn ple_batch_bucket_indices_into(
    history: &[i32],
    batch_tokens: &[i32],
    ngram_order: u32,
    hashes_per_ngram: u32,
    n_buckets: usize,
    out: &mut Vec<usize>,
) {
    out.clear();
    let order = ngram_order.max(1) as usize;
    let hashes = hashes_per_ngram.max(1);
    out.reserve(batch_tokens.len() * order * hashes as usize);

    let mut window = [0i32; 16];
    let eff_order = order.min(window.len());
    for (pos_in_batch, &tok) in batch_tokens.iter().enumerate() {
        for n_len in 1..=eff_order {
            // Fill window[0..n_len] ending at current token (pad missing prefix with 0).
            for k in 0..n_len {
                let back = n_len - 1 - k;
                let v = if back == 0 {
                    tok
                } else if back <= pos_in_batch {
                    batch_tokens[pos_in_batch - back]
                } else {
                    let hist_back = back - pos_in_batch;
                    if hist_back <= history.len() {
                        history[history.len() - hist_back]
                    } else {
                        0
                    }
                };
                window[k] = v;
            }
            for h in 0..hashes {
                out.push(ple_ngram_bucket(&window[..n_len], h, n_buckets));
            }
        }
    }
}

/// Reusable zero-copy `HostMmap` PLE n-gram gatherer.
///
/// Reads only the `ngram_order * hashes_per_ngram` (~16) rows per token directly
/// from host-mmap'd DDR5 pages (`Context::ro_regions`), dequantizing `F32`, `F16`,
/// `BF16`, `Q8_0`, `Q4_K`, `IQ4_XS`, etc. on CPU and averaging into the small
/// `[ple_dim, n_tokens]` F32 staging vector uploaded once per step.
#[derive(Clone, Debug)]
pub struct Qwen4PleGather {
    pub table_name: String,
    pub ple_dim: usize,
    pub ngram_buckets: usize,
    pub ngram_order: u32,
    pub hashes_per_ngram: u32,
    buckets_scratch: Vec<usize>,
    rows_scratch: Vec<f32>,
}

impl Qwen4PleGather {
    pub fn new(
        table_name: impl Into<String>,
        ple_dim: usize,
        ngram_buckets: usize,
        ngram_order: u32,
        hashes_per_ngram: u32,
    ) -> Result<Self> {
        if ple_dim == 0 || ngram_buckets == 0 || ngram_order == 0 || hashes_per_ngram == 0 {
            return Err(LlamaError::format(
                "Qwen4PleGather requires non-zero ple_dim, ngram_buckets, ngram_order, hashes_per_ngram",
            ));
        }
        Ok(Self {
            table_name: table_name.into(),
            ple_dim,
            ngram_buckets,
            ngram_order,
            hashes_per_ngram,
            buckets_scratch: Vec::new(),
            rows_scratch: Vec::new(),
        })
    }

    pub fn hashes_per_token(&self) -> usize {
        (self.ngram_order as usize) * (self.hashes_per_ngram as usize)
    }

    /// Gather and average PLE n-gram rows from a `Context`'s `HostMmap` table into `out`
    /// (`[ple_dim * batch_tokens.len()]`). Zero GPU table allocation; zero steady-state heap allocs.
    pub fn gather_from_context_into(
        &mut self,
        ctx: &Context,
        history: &[i32],
        batch_tokens: &[i32],
        out: &mut [f32],
    ) -> Result<()> {
        let n_tokens = batch_tokens.len();
        let expected = n_tokens
            .checked_mul(self.ple_dim)
            .ok_or_else(|| LlamaError::format("PLE gather output size overflow"))?;
        if out.len() != expected {
            return Err(LlamaError::format(format!(
                "PLE gather output length mismatch: got {}, expected {}",
                out.len(),
                expected
            )));
        }
        if n_tokens == 0 {
            return Ok(());
        }
        ple_batch_bucket_indices_into(
            history,
            batch_tokens,
            self.ngram_order,
            self.hashes_per_ngram,
            self.ngram_buckets,
            &mut self.buckets_scratch,
        );
        let k_rows = self.hashes_per_token();
        let total_rows = n_tokens * k_rows;
        self.rows_scratch.resize(total_rows * self.ple_dim, 0.0);
        ctx.gather_host_rows_f32_into(
            &self.table_name,
            &self.buckets_scratch,
            &mut self.rows_scratch,
        )
        .map_err(LlamaError::format)?;

        let inv_k = 1.0 / k_rows as f32;
        for t in 0..n_tokens {
            let dst = &mut out[t * self.ple_dim..(t + 1) * self.ple_dim];
            dst.fill(0.0);
            for k in 0..k_rows {
                let row = &self.rows_scratch
                    [(t * k_rows + k) * self.ple_dim..(t * k_rows + k + 1) * self.ple_dim];
                for (d, &v) in dst.iter_mut().zip(row) {
                    *d += v;
                }
            }
            for d in dst.iter_mut() {
                *d *= inv_k;
            }
        }
        Ok(())
    }

    pub fn gather_from_weights(
        &mut self,
        weights: &LoadedGgufWeights,
        history: &[i32],
        batch_tokens: &[i32],
    ) -> Result<Vec<f32>> {
        let mut out = vec![0.0f32; batch_tokens.len() * self.ple_dim];
        self.gather_from_context_into(&weights.ctx, history, batch_tokens, &mut out)?;
        Ok(out)
    }
}

// ---- Exact CPU references for mHC 4-stream & QSA sparse attention -----------------

/// Exact Sinkhorn-Knopp Birkhoff polytope projection onto doubly-stochastic matrices.
pub fn mhc_sinkhorn_cpu(
    logits: &[f32],
    n: usize,
    n_tokens: usize,
    iters: usize,
    eps: f32,
) -> Vec<f32> {
    let nn = n * n;
    assert_eq!(logits.len(), n_tokens * nn);
    let mut out = vec![0.0f32; n_tokens * nn];
    for t in 0..n_tokens {
        let src = &logits[t * nn..(t + 1) * nn];
        let mx = src.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut mat: Vec<f32> = src.iter().map(|&v| (v - mx).exp()).collect();
        for _ in 0..iters {
            for r in 0..n {
                let sum: f32 = (0..n).map(|c| mat[r * n + c]).sum();
                let inv = 1.0 / sum.max(eps);
                for c in 0..n {
                    mat[r * n + c] *= inv;
                }
            }
            for c in 0..n {
                let sum: f32 = (0..n).map(|r| mat[r * n + c]).sum();
                let inv = 1.0 / sum.max(eps);
                for r in 0..n {
                    mat[r * n + c] *= inv;
                }
            }
        }
        out[t * nn..(t + 1) * nn].copy_from_slice(&mat);
    }
    out
}

/// Pre-block mHC stream gather: `x_in[d, t] = sum_i H_pre[i, t] * streams[d, i, t]`.
pub fn mhc_pre_mix_cpu(
    streams: &[f32],
    h_pre: &[f32],
    d: usize,
    n: usize,
    n_tokens: usize,
    per_token: bool,
) -> Vec<f32> {
    let mut out = vec![0.0f32; n_tokens * d];
    for t in 0..n_tokens {
        let hp = if per_token {
            &h_pre[t * n..(t + 1) * n]
        } else {
            &h_pre[..n]
        };
        for col in 0..d {
            let mut acc = 0.0f32;
            for i in 0..n {
                acc += hp[i] * streams[(t * n + i) * d + col];
            }
            out[t * d + col] = acc;
        }
    }
    out
}

/// Post-block mHC residual scatter:
/// `streams_out[d, i, t] = sum_j H_res[i, j, t] * streams_in[d, j, t] + H_post[i, t] * block_out[d, t]`.
#[allow(clippy::too_many_arguments)]
pub fn mhc_post_scatter_cpu(
    streams_in: &[f32],
    block_out: &[f32],
    h_res: &[f32],
    h_post: &[f32],
    d: usize,
    n: usize,
    n_tokens: usize,
    per_token: bool,
) -> Vec<f32> {
    let nn = n * n;
    let mut out = vec![0.0f32; n_tokens * n * d];
    for t in 0..n_tokens {
        let hr = if per_token {
            &h_res[t * nn..(t + 1) * nn]
        } else {
            &h_res[..nn]
        };
        let hp = if per_token {
            &h_post[t * n..(t + 1) * n]
        } else {
            &h_post[..n]
        };
        for col in 0..d {
            let y = block_out[t * d + col];
            for i in 0..n {
                let mut acc = hp[i] * y;
                for j in 0..n {
                    acc += hr[i * n + j] * streams_in[(t * n + j) * d + col];
                }
                out[(t * n + i) * d + col] = acc;
            }
        }
    }
    out
}

/// Collapse `n` mHC streams `[d, n, n_tokens]` -> `[d, n_tokens]`.
pub fn mhc_collapse_cpu(
    streams: &[f32],
    d: usize,
    n: usize,
    n_tokens: usize,
    scale: f32,
) -> Vec<f32> {
    let mut out = vec![0.0f32; n_tokens * d];
    for t in 0..n_tokens {
        for col in 0..d {
            let mut sum = 0.0f32;
            for i in 0..n {
                sum += streams[(t * n + i) * d + col];
            }
            out[t * d + col] = sum * scale;
        }
    }
    out
}

/// Compress KV cache keys `[d_idx, h_kv, n_kv]` into MQA block summaries `[d_idx, n_blocks]`.
pub fn qsa_compress_block_keys_cpu(
    k: &[f32],
    d_idx: usize,
    h_kv: usize,
    n_kv: usize,
    block_size: usize,
) -> Vec<f32> {
    if n_kv == 0 || block_size == 0 || d_idx == 0 || h_kv == 0 {
        return Vec::new();
    }
    let n_blocks = n_kv.div_ceil(block_size);
    let mut k_blk = vec![0.0f32; n_blocks * d_idx];
    for b in 0..n_blocks {
        let start = b * block_size;
        let end = (start + block_size).min(n_kv);
        let denom = ((end - start) * h_kv) as f32;
        let dst = &mut k_blk[b * d_idx..(b + 1) * d_idx];
        for pos in start..end {
            for h in 0..h_kv {
                let src = &k[(pos * h_kv + h) * d_idx..(pos * h_kv + h + 1) * d_idx];
                for c in 0..d_idx {
                    dst[c] += src[c];
                }
            }
        }
        for v in dst.iter_mut() {
            *v /= denom;
        }
    }
    k_blk
}

/// Exact CPU MQA block indexer & top-K selector matching `llm_qsa.splash`:
/// returns sorted selected block indices per query token (`sink U top_k U local`,
/// or all causal blocks when total causal blocks fit within budget).
#[allow(clippy::too_many_arguments)]
pub fn qsa_select_blocks_cpu(
    q_idx: &[f32],
    k_blk: &[f32],
    q_pos: &[i32],
    q_lower: Option<&[i32]>,
    d_idx: usize,
    n_blocks: usize,
    block_size: usize,
    sink_blocks: usize,
    top_blocks: usize,
    local_blocks: usize,
    scale: f32,
) -> Vec<Vec<usize>> {
    let n_q = q_pos.len();
    let mut result = Vec::with_capacity(n_q);
    for tok in 0..n_q {
        let upper = q_pos[tok];
        let lower = q_lower.map(|l| l[tok]).unwrap_or(0);
        if upper < lower || n_blocks == 0 || block_size == 0 {
            result.push(Vec::new());
            continue;
        }
        let min_blk = (lower.max(0) as usize / block_size).min(n_blocks - 1);
        let max_blk = (upper.max(0) as usize / block_size).min(n_blocks - 1);
        let total_causal = max_blk - min_blk + 1;
        let budget = sink_blocks.saturating_add(top_blocks).saturating_add(local_blocks);
        if total_causal <= budget {
            result.push((min_blk..=max_blk).collect());
            continue;
        }
        let sink_end = (min_blk + sink_blocks).min(max_blk + 1);
        let local_start = (max_blk + 1)
            .saturating_sub(local_blocks)
            .max(sink_end);
        let q_row = &q_idx[tok * d_idx..(tok + 1) * d_idx];
        let mut mid_scored: Vec<(f32, usize)> = (sink_end..local_start)
            .map(|b| {
                let kb = &k_blk[b * d_idx..(b + 1) * d_idx];
                let dot: f32 = q_row.iter().zip(kb).map(|(a, b)| a * b).sum();
                (dot * scale, b)
            })
            .collect();
        mid_scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1))
        });
        let keep = top_blocks.min(mid_scored.len());
        let mut chosen_mid: Vec<usize> = mid_scored[..keep].iter().map(|&(_, b)| b).collect();
        chosen_mid.sort_unstable();

        let mut selected = Vec::with_capacity(
            (sink_end - min_blk) + chosen_mid.len() + (max_blk + 1 - local_start),
        );
        selected.extend(min_blk..sink_end);
        selected.extend(chosen_mid);
        selected.extend(local_start..=max_blk);
        result.push(selected);
    }
    result
}

/// Exact CPU reference sparse attention over `selected_blocks`, matching `qsa_fattn_sparse`.
#[allow(clippy::too_many_arguments)]
pub fn qsa_sparse_attention_cpu(
    q: &[f32],
    k: &[f32],
    v: &[f32],
    q_pos: &[i32],
    q_lower: Option<&[i32]>,
    selected_blocks: &[Vec<usize>],
    d: usize,
    h_q: usize,
    h_kv: usize,
    n_kv: usize,
    block_size: usize,
    scale: f32,
) -> Vec<f32> {
    let n_q = q_pos.len();
    let gqa = h_q / h_kv;
    let mut out = vec![0.0f32; n_q * h_q * d];
    for tok in 0..n_q {
        let upper = q_pos[tok];
        let lower = q_lower.map(|l| l[tok]).unwrap_or(0);
        let mut valid_keys = Vec::new();
        for &blk in &selected_blocks[tok] {
            let start = blk * block_size;
            for off in 0..block_size {
                let p = start + off;
                if p < n_kv && (p as i32) >= lower && (p as i32) <= upper {
                    valid_keys.push(p);
                }
            }
        }
        for hq in 0..h_q {
            let hkv = hq / gqa;
            let q_row = &q[(tok * h_q + hq) * d..(tok * h_q + hq + 1) * d];
            let mut mx = f32::NEG_INFINITY;
            let mut scores = Vec::with_capacity(valid_keys.len());
            for &p in &valid_keys {
                let k_row = &k[(p * h_kv + hkv) * d..(p * h_kv + hkv + 1) * d];
                let dot: f32 = q_row.iter().zip(k_row).map(|(a, b)| a * b).sum();
                let s = dot * scale;
                mx = mx.max(s);
                scores.push(s);
            }
            let mut l = 0.0f32;
            let mut acc = vec![0.0f32; d];
            for (&s, &p) in scores.iter().zip(&valid_keys) {
                let w = (s - mx).exp();
                l += w;
                let v_row = &v[(p * h_kv + hkv) * d..(p * h_kv + hkv + 1) * d];
                for c in 0..d {
                    acc[c] += w * v_row[c];
                }
            }
            let dst = &mut out[(tok * h_q + hq) * d..(tok * h_q + hq + 1) * d];
            if l > 0.0 {
                for c in 0..d {
                    dst[c] = acc[c] / l;
                }
            }
        }
    }
    out
}

/// Build an F16 attention mask encoding `selected_blocks` with causal & lower-bound
/// clipping so portable backends (Metal/Vulkan) produce bit-consistent QSA outputs.
pub fn qsa_sparse_mask_f16_bytes(
    key_count: usize,
    q_pos: &[i32],
    q_lower: Option<&[i32]>,
    selected_blocks: &[Vec<usize>],
    block_size: usize,
) -> Vec<u8> {
    let zero = f32_to_f16(0.0);
    let neg_inf = f32_to_f16(f32::NEG_INFINITY);
    let mut bytes = Vec::with_capacity(q_pos.len() * key_count * 2);
    let mut allowed = vec![false; key_count];
    for (tok, &upper) in q_pos.iter().enumerate() {
        allowed.fill(false);
        let lower = q_lower.map(|l| l[tok]).unwrap_or(0);
        for &blk in &selected_blocks[tok] {
            let start = blk * block_size;
            for off in 0..block_size {
                let p = start + off;
                if p < key_count && (p as i32) >= lower && (p as i32) <= upper {
                    allowed[p] = true;
                }
            }
        }
        for &ok in &allowed {
            let v = if ok { zero } else { neg_inf };
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    bytes
}

/// Build an F32 attention mask encoding `selected_blocks` with causal & lower-bound clipping.
pub fn qsa_sparse_mask_f32_bytes(
    key_count: usize,
    q_pos: &[i32],
    q_lower: Option<&[i32]>,
    selected_blocks: &[Vec<usize>],
    block_size: usize,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(q_pos.len() * key_count * 4);
    let mut allowed = vec![false; key_count];
    for (tok, &upper) in q_pos.iter().enumerate() {
        allowed.fill(false);
        let lower = q_lower.map(|l| l[tok]).unwrap_or(0);
        for &blk in &selected_blocks[tok] {
            let start = blk * block_size;
            for off in 0..block_size {
                let p = start + off;
                if p < key_count && (p as i32) >= lower && (p as i32) <= upper {
                    allowed[p] = true;
                }
            }
        }
        for &ok in &allowed {
            let v = if ok { 0.0f32 } else { f32::NEG_INFINITY };
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    bytes
}
