use std::collections::BTreeMap;

use crate::error::{LlamaError, Result};
use crate::gguf::GgufTensorInfo;
use crate::model::LlamaModel;
use crate::weights::GgufWeightLayout;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Qwen35MoeLayerKind {
    Attention,
    Recurrent,
}

impl Qwen35MoeLayerKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Attention => "attention",
            Self::Recurrent => "recurrent",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Qwen35MoeGlobalTensors {
    pub token_embd: GgufTensorInfo,
    pub output_norm: GgufTensorInfo,
    pub output: GgufTensorInfo,
}

#[derive(Clone, Debug, Default)]
pub struct Qwen35MoeAttentionScales {
    pub wq: Option<GgufTensorInfo>,
    pub wk: Option<GgufTensorInfo>,
    pub wv: Option<GgufTensorInfo>,
    pub wo: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen35MoeAttentionTensors {
    pub wq: GgufTensorInfo,
    pub wk: GgufTensorInfo,
    pub wv: GgufTensorInfo,
    pub wo: GgufTensorInfo,
    pub attn_q_norm: GgufTensorInfo,
    pub attn_k_norm: GgufTensorInfo,
    pub scales: Qwen35MoeAttentionScales,
}

#[derive(Clone, Debug, Default)]
pub struct Qwen35MoeRecurrentScales {
    pub wqkv: Option<GgufTensorInfo>,
    pub wqkv_gate: Option<GgufTensorInfo>,
    pub ssm_out: Option<GgufTensorInfo>,
    pub ssm_alpha: Option<GgufTensorInfo>,
    pub ssm_beta: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen35MoeRecurrentTensors {
    pub wqkv: GgufTensorInfo,
    pub wqkv_gate: GgufTensorInfo,
    pub ssm_conv1d: GgufTensorInfo,
    pub ssm_dt: GgufTensorInfo,
    pub ssm_a: GgufTensorInfo,
    pub ssm_beta: GgufTensorInfo,
    pub ssm_alpha: GgufTensorInfo,
    pub ssm_norm: GgufTensorInfo,
    pub ssm_out: GgufTensorInfo,
    pub scales: Qwen35MoeRecurrentScales,
}

#[derive(Clone, Debug, Default)]
pub struct Qwen35MoeMoeScales {
    pub ffn_gate_exps: Option<GgufTensorInfo>,
    pub ffn_up_exps: Option<GgufTensorInfo>,
    pub ffn_down_exps: Option<GgufTensorInfo>,
    pub ffn_gate_shexp: Option<GgufTensorInfo>,
    pub ffn_up_shexp: Option<GgufTensorInfo>,
    pub ffn_down_shexp: Option<GgufTensorInfo>,
}

#[derive(Clone, Debug)]
pub struct Qwen35MoeMoeTensors {
    pub ffn_gate_inp: GgufTensorInfo,
    pub ffn_gate_up_exps: Option<GgufTensorInfo>,
    pub ffn_gate_exps: Option<GgufTensorInfo>,
    pub ffn_up_exps: Option<GgufTensorInfo>,
    pub ffn_down_exps: GgufTensorInfo,
    pub ffn_gate_inp_shexp: GgufTensorInfo,
    pub ffn_gate_shexp: GgufTensorInfo,
    pub ffn_up_shexp: GgufTensorInfo,
    pub ffn_down_shexp: GgufTensorInfo,
    pub scales: Qwen35MoeMoeScales,
}

impl Qwen35MoeMoeTensors {
    pub fn uses_merged_gate_up(&self) -> bool {
        self.ffn_gate_up_exps.is_some()
    }
}

#[derive(Clone, Debug)]
pub struct Qwen35MoeLayerTensors {
    pub index: u32,
    pub kind: Qwen35MoeLayerKind,
    pub attn_norm: GgufTensorInfo,
    pub post_attention_norm: GgufTensorInfo,
    pub attention: Option<Qwen35MoeAttentionTensors>,
    pub recurrent: Option<Qwen35MoeRecurrentTensors>,
    pub moe: Qwen35MoeMoeTensors,
}

/// The `blk.N.nextn.*` tensors that turn the trailing MoE decoder block into
/// the multi-token-prediction (MTP) draft head. `blk.N` itself is a
/// full-attention MoE block living at the end of `Qwen35MoeTensors::layers`
/// when loaded; these extra tensors provide the prologue (`enorm`/`hnorm`/`eh_proj`)
/// and optional head overrides.
#[derive(Clone, Debug)]
pub struct Qwen35MoeMtpTensors {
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
pub struct Qwen35MoeTensors {
    pub globals: Qwen35MoeGlobalTensors,
    /// Main blocks `0..main_block_count`, plus the MTP block appended last
    /// when `mtp` is `Some`.
    pub layers: Vec<Qwen35MoeLayerTensors>,
    pub mtp: Option<Qwen35MoeMtpTensors>,
}

#[cfg(test)]
thread_local! {
    static INVENTORY_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_inventory_build_count() {
    INVENTORY_BUILDS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn inventory_build_count() -> usize {
    INVENTORY_BUILDS.with(|count| count.get())
}

impl Qwen35MoeTensors {
    pub fn from_model(model: &LlamaModel) -> Result<Self> {
        Self::from_model_with_mtp(model, false)
    }

    /// When `load_mtp` is false, trailing `blk.N.nextn.*` and `blk.N.*` draft
    /// tensors are skipped completely so they cost zero VRAM.
    pub fn from_model_with_mtp(model: &LlamaModel, load_mtp: bool) -> Result<Self> {
        #[cfg(test)]
        INVENTORY_BUILDS.with(|count| count.set(count.get() + 1));
        let cfg = model.require_qwen35moe()?;
        let token_embd = required_tensor(model, "token_embd.weight")?;
        let output_norm = required_tensor(model, "output_norm.weight")?;
        let output = optional_tensor(model, "output.weight").unwrap_or_else(|| token_embd.clone());

        let main_block_count = cfg.main_block_count()?;
        let mut layers = Vec::with_capacity(main_block_count as usize + 1);
        for index in 0..main_block_count {
            let kind = layer_kind(index, cfg.full_attention_interval)?;
            layers.push(load_layer_tensors(model, index, kind)?);
        }

        let mtp = if load_mtp && cfg.nextn_predict_layers > 0 {
            if cfg.nextn_predict_layers != 1 {
                return Err(LlamaError::format(format!(
                    "qwen35moe MTP draft supports exactly one nextn layer, model has {}",
                    cfg.nextn_predict_layers
                )));
            }
            let layer_index = main_block_count;
            layers.push(load_layer_tensors(
                model,
                layer_index,
                Qwen35MoeLayerKind::Attention,
            )?);
            Some(Qwen35MoeMtpTensors {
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
            globals: Qwen35MoeGlobalTensors {
                token_embd,
                output_norm,
                output,
            },
            layers,
            mtp,
        })
    }

    /// Index of the first block that is not part of the main forward pass.
    pub fn main_block_count(&self) -> usize {
        match &self.mtp {
            Some(mtp) => mtp.layer_index as usize,
            None => self.layers.len(),
        }
    }

    /// Main-model blocks only (the trailing MTP block is excluded).
    pub fn main_layers(&self) -> &[Qwen35MoeLayerTensors] {
        &self.layers[..self.main_block_count()]
    }
}

fn load_layer_tensors(
    model: &LlamaModel,
    index: u32,
    kind: Qwen35MoeLayerKind,
) -> Result<Qwen35MoeLayerTensors> {
    let attn_norm = required_tensor(model, &layer_name(index, "attn_norm", "weight"))?;
    let post_attention_norm =
        required_tensor(model, &layer_name(index, "post_attention_norm", "weight"))?;

    let attention = match kind {
        Qwen35MoeLayerKind::Attention => Some(Qwen35MoeAttentionTensors {
            wq: required_tensor(model, &layer_name(index, "attn_q", "weight"))?,
            wk: required_tensor(model, &layer_name(index, "attn_k", "weight"))?,
            wv: required_tensor(model, &layer_name(index, "attn_v", "weight"))?,
            wo: required_tensor(model, &layer_name(index, "attn_output", "weight"))?,
            attn_q_norm: required_tensor(model, &layer_name(index, "attn_q_norm", "weight"))?,
            attn_k_norm: required_tensor(model, &layer_name(index, "attn_k_norm", "weight"))?,
            scales: Qwen35MoeAttentionScales {
                wq: optional_tensor(model, &layer_name(index, "attn_q", "scale")),
                wk: optional_tensor(model, &layer_name(index, "attn_k", "scale")),
                wv: optional_tensor(model, &layer_name(index, "attn_v", "scale")),
                wo: optional_tensor(model, &layer_name(index, "attn_output", "scale")),
            },
        }),
        Qwen35MoeLayerKind::Recurrent => None,
    };

    let recurrent = match kind {
        Qwen35MoeLayerKind::Attention => None,
        Qwen35MoeLayerKind::Recurrent => Some(Qwen35MoeRecurrentTensors {
            wqkv: required_tensor(model, &layer_name(index, "attn_qkv", "weight"))?,
            wqkv_gate: required_tensor(model, &layer_name(index, "attn_gate", "weight"))?,
            ssm_conv1d: required_tensor(model, &layer_name(index, "ssm_conv1d", "weight"))?,
            ssm_dt: required_tensor(model, &layer_name(index, "ssm_dt", "bias"))?,
            ssm_a: required_tensor(model, &layer_scalar_name(index, "ssm_a"))?,
            ssm_beta: required_tensor(model, &layer_name(index, "ssm_beta", "weight"))?,
            ssm_alpha: required_tensor(model, &layer_name(index, "ssm_alpha", "weight"))?,
            ssm_norm: required_tensor(model, &layer_name(index, "ssm_norm", "weight"))?,
            ssm_out: required_tensor(model, &layer_name(index, "ssm_out", "weight"))?,
            scales: Qwen35MoeRecurrentScales {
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
            "layer {} is missing expert gate/up weights: expected either blk.{}.ffn_gate_up_exps.weight or both blk.{}.ffn_gate_exps.weight and blk.{}.ffn_up_exps.weight",
            index, index, index, index
        )));
    }

    Ok(Qwen35MoeLayerTensors {
        index,
        kind,
        attn_norm,
        post_attention_norm,
        attention,
        recurrent,
        moe: Qwen35MoeMoeTensors {
            ffn_gate_inp: required_tensor(model, &layer_name(index, "ffn_gate_inp", "weight"))?,
            ffn_gate_up_exps,
            ffn_gate_exps,
            ffn_up_exps,
            ffn_down_exps: required_tensor(model, &layer_name(index, "ffn_down_exps", "weight"))?,
            ffn_gate_inp_shexp: required_tensor(
                model,
                &layer_name(index, "ffn_gate_inp_shexp", "weight"),
            )?,
            ffn_gate_shexp: required_tensor(
                model,
                &layer_name(index, "ffn_gate_shexp", "weight"),
            )?,
            ffn_up_shexp: required_tensor(model, &layer_name(index, "ffn_up_shexp", "weight"))?,
            ffn_down_shexp: required_tensor(
                model,
                &layer_name(index, "ffn_down_shexp", "weight"),
            )?,
            scales: Qwen35MoeMoeScales {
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
    })
}

impl Qwen35MoeTensors {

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
        visit(&self.globals.token_embd);
        visit(&self.globals.output_norm);
        visit(&self.globals.output);

        for layer in &self.layers {
            visit(&layer.attn_norm);
            visit(&layer.post_attention_norm);

            if let Some(attention) = &layer.attention {
                visit(&attention.wq);
                visit(&attention.wk);
                visit(&attention.wv);
                visit(&attention.wo);
                visit(&attention.attn_q_norm);
                visit(&attention.attn_k_norm);
                visit_optional(&attention.scales.wq, &mut visit);
                visit_optional(&attention.scales.wk, &mut visit);
                visit_optional(&attention.scales.wv, &mut visit);
                visit_optional(&attention.scales.wo, &mut visit);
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
            visit(&layer.moe.ffn_gate_inp_shexp);
            visit(&layer.moe.ffn_gate_shexp);
            visit(&layer.moe.ffn_up_shexp);
            visit(&layer.moe.ffn_down_shexp);
            visit_optional(&layer.moe.scales.ffn_gate_exps, &mut visit);
            visit_optional(&layer.moe.scales.ffn_up_exps, &mut visit);
            visit_optional(&layer.moe.scales.ffn_down_exps, &mut visit);
            visit_optional(&layer.moe.scales.ffn_gate_shexp, &mut visit);
            visit_optional(&layer.moe.scales.ffn_up_shexp, &mut visit);
            visit_optional(&layer.moe.scales.ffn_down_shexp, &mut visit);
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

fn visit_optional<'a>(
    tensor: &'a Option<GgufTensorInfo>,
    visit: &mut impl FnMut(&'a GgufTensorInfo),
) {
    if let Some(tensor) = tensor.as_ref() {
        visit(tensor);
    }
}

fn layer_kind(index: u32, full_attention_interval: u32) -> Result<Qwen35MoeLayerKind> {
    if full_attention_interval == 0 {
        return Err(LlamaError::format(
            "qwen35moe.full_attention_interval must be greater than zero",
        ));
    }
    if (index + 1) % full_attention_interval == 0 {
        Ok(Qwen35MoeLayerKind::Attention)
    } else {
        Ok(Qwen35MoeLayerKind::Recurrent)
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

#[cfg(test)]
mod tests {
    use super::{
        inventory_build_count, layer_kind, reset_inventory_build_count, Qwen35MoeLayerKind,
    };
    use crate::model::LlamaModel;
    use crate::qwen35_runtime::{INVENTORY_NEXTN_SHARED_HEAD, MTP_DRAFT_HEAD_TENSOR};
    use crate::runtime::{HybridLayerFfnSpec, HybridLayerSpec};
    use crate::weights::{GgufWeightLayout, TensorPlacement};
    use crate::TensorType::{F16, F32, Q8_0};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempGguf(PathBuf);

    impl Drop for TempGguf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn write_moe_mtp_fixture() -> TempGguf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let string = |out: &mut Vec<u8>, s: &str| {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        };
        let arch = "qwen35moe";
        let blocks = 5u32;
        let integers: Vec<(&str, u32)> = vec![
            ("block_count", blocks),
            ("context_length", 1024),
            ("embedding_length", 64),
            ("attention.head_count", 2),
            ("attention.head_count_kv", 1),
            ("attention.key_length", 32),
            ("attention.value_length", 32),
            ("rope.dimension_count", 32),
            ("ssm.conv_kernel", 4),
            ("ssm.state_size", 32),
            ("ssm.group_count", 1),
            ("ssm.time_step_rank", 2),
            ("ssm.inner_size", 64),
            ("full_attention_interval", 4),
            ("expert_count", 4),
            ("expert_used_count", 2),
            ("expert_feed_forward_length", 32),
            ("expert_shared_feed_forward_length", 32),
            ("nextn_predict_layers", 1),
        ];
        let floats = [
            ("rope.freq_base", 10000f32),
            ("attention.layer_norm_rms_epsilon", 1e-6),
        ];
        let mut names = vec![
            "token_embd.weight".to_owned(),
            "output.weight".to_owned(),
            "output_norm.weight".to_owned(),
        ];
        for layer in 0..blocks {
            let mut suffixes = vec![
                "attn_norm.weight",
                "post_attention_norm.weight",
                "ffn_gate_inp.weight",
                "ffn_gate_up_exps.weight",
                "ffn_down_exps.weight",
                "ffn_gate_inp_shexp.weight",
                "ffn_gate_shexp.weight",
                "ffn_up_shexp.weight",
                "ffn_down_shexp.weight",
            ];
            if (layer + 1) % 4 == 0 || layer == 4 {
                suffixes.extend([
                    "attn_q.weight",
                    "attn_k.weight",
                    "attn_v.weight",
                    "attn_output.weight",
                    "attn_q_norm.weight",
                    "attn_k_norm.weight",
                ]);
            } else {
                suffixes.extend([
                    "attn_qkv.weight",
                    "attn_gate.weight",
                    "ssm_conv1d.weight",
                    "ssm_dt.bias",
                    "ssm_a",
                    "ssm_beta.weight",
                    "ssm_alpha.weight",
                    "ssm_norm.weight",
                    "ssm_out.weight",
                ]);
            }
            if layer == 4 {
                suffixes.extend([
                    "nextn.enorm.weight",
                    "nextn.hnorm.weight",
                    "nextn.eh_proj.weight",
                    "nextn.shared_head_head.weight",
                ]);
            }
            names.extend(suffixes.into_iter().map(|s| format!("blk.{layer}.{s}")));
        }

        let mut buf = b"GGUF".to_vec();
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&(names.len() as u64).to_le_bytes());
        buf.extend_from_slice(&((integers.len() + floats.len() + 2) as u64).to_le_bytes());
        string(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        string(&mut buf, arch);
        for (key, value) in integers {
            string(&mut buf, &format!("{arch}.{key}"));
            buf.extend_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(&value.to_le_bytes());
        }
        for (key, value) in floats {
            string(&mut buf, &format!("{arch}.{key}"));
            buf.extend_from_slice(&6u32.to_le_bytes());
            buf.extend_from_slice(&value.to_le_bytes());
        }
        string(&mut buf, &format!("{arch}.rope.dimension_sections"));
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&4u64.to_le_bytes());
        for value in [8u32; 4] {
            buf.extend_from_slice(&value.to_le_bytes());
        }
        for name in names {
            let suffix = name
                .strip_prefix("blk.")
                .and_then(|s| s.split_once('.'))
                .map_or(name.as_str(), |(_, suffix)| suffix);
            let dims: &[u64] = match suffix {
                "token_embd.weight" | "output.weight" | "nextn.shared_head_head.weight" => &[64, 32],
                "output_norm.weight"
                | "attn_norm.weight"
                | "post_attention_norm.weight"
                | "nextn.enorm.weight"
                | "nextn.hnorm.weight" => &[64],
                "attn_q_norm.weight" | "attn_k_norm.weight" | "ssm_norm.weight" => &[32],
                "attn_q.weight" | "attn_qkv.weight" => &[64, 128],
                "attn_k.weight"
                | "attn_v.weight"
                | "ffn_gate_shexp.weight"
                | "ffn_up_shexp.weight" => &[64, 32],
                "attn_output.weight" | "attn_gate.weight" | "ssm_out.weight" => &[64, 64],
                "nextn.eh_proj.weight" => &[128, 64],
                "ssm_conv1d.weight" => &[4, 128],
                "ssm_dt.bias" | "ssm_a" => &[2],
                "ssm_beta.weight" | "ssm_alpha.weight" => &[64, 2],
                "ffn_gate_inp.weight" => &[64, 4],
                "ffn_gate_up_exps.weight" => &[64, 64, 4],
                "ffn_down_exps.weight" => &[32, 64, 4],
                "ffn_gate_inp_shexp.weight" => &[64, 1],
                "ffn_down_shexp.weight" => &[32, 64],
                _ => panic!("missing fixture shape for {suffix}"),
            };
            string(&mut buf, &name);
            buf.extend_from_slice(&(dims.len() as u32).to_le_bytes());
            for dim in dims {
                buf.extend_from_slice(&dim.to_le_bytes());
            }
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u64.to_le_bytes());
        }
        buf.resize(buf.len().next_multiple_of(32) + (64 << 10), 0);
        let path = std::env::temp_dir().join(format!(
            "makepad-qwen35moe-mtp-{}-{}.gguf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, buf).expect("write moe mtp fixture");
        TempGguf(path)
    }

    #[test]
    fn layer_kind_matches_llama_cpp_interval_rule() {
        let kinds = (0..8)
            .map(|index| layer_kind(index, 4).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                Qwen35MoeLayerKind::Recurrent,
                Qwen35MoeLayerKind::Recurrent,
                Qwen35MoeLayerKind::Recurrent,
                Qwen35MoeLayerKind::Attention,
                Qwen35MoeLayerKind::Recurrent,
                Qwen35MoeLayerKind::Recurrent,
                Qwen35MoeLayerKind::Recurrent,
                Qwen35MoeLayerKind::Attention,
            ]
        );
    }

    #[test]
    fn moe_mtp_tensors_respect_load_mtp_and_skip_when_disabled() {
        let fixture = write_moe_mtp_fixture();
        let model = LlamaModel::load(&fixture.0).expect("load moe mtp fixture");
        let cfg = model.require_qwen35moe().unwrap();
        assert_eq!(cfg.nextn_predict_layers, 1);
        assert_eq!(cfg.main_block_count().unwrap(), 4);
        assert!(model.has_mtp_block());
        assert!(!model.load_mtp());

        // Disabled by default: MTP block is skipped (zero tensors loaded, zero builds on mtp_decode_spec).
        let disabled_tensors = model.qwen35moe_tensors().unwrap();
        assert_eq!(disabled_tensors.layers.len(), 4);
        assert!(disabled_tensors.mtp.is_none());
        assert!(disabled_tensors
            .unique_tensors()
            .iter()
            .all(|t| !t.name.starts_with("blk.4.")));

        reset_inventory_build_count();
        assert!(model.mtp_decode_spec(256, 1, Q8_0, Q8_0, false).unwrap().is_none());
        assert_eq!(inventory_build_count(), 0);

        let main_spec = model.hybrid_decode_spec(256, 1, Q8_0, Q8_0, F16, F32).unwrap();
        assert_eq!(main_spec.layers.len(), 4);
        assert!(main_spec.hidden_carry.is_none());

        // Skip classification via TensorPlacement::Skip omits blk.4.* cleanly.
        let all_layout = GgufWeightLayout::from_tensors(model.gguf.tensors.clone()).unwrap();
        let skipped_load = all_layout
            .allocate_and_load_with_placement(&model.gguf, 0, |t| {
                if cfg.is_mtp_tensor(&t.name).unwrap() {
                    TensorPlacement::Skip
                } else {
                    TensorPlacement::DeviceResident
                }
            })
            .unwrap();
        assert!(skipped_load.tensor_id("blk.4.nextn.enorm.weight").is_none());
        assert!(skipped_load.tensor_id("blk.4.ffn_down_exps.weight").is_none());
        assert!(skipped_load.tensor_id("blk.3.attn_q.weight").is_some());

        // Enabled: MTP block loads as Attention + MoE FFN with prologue and hidden carry.
        let mut enabled = model.clone();
        enabled.set_load_mtp(true);
        let enabled_tensors = enabled.qwen35moe_tensors().unwrap();
        assert_eq!(enabled_tensors.main_block_count(), 4);
        assert_eq!(enabled_tensors.main_layers().len(), 4);
        assert_eq!(enabled_tensors.layers.len(), 5);
        assert_eq!(enabled_tensors.layers[4].kind, Qwen35MoeLayerKind::Attention);
        assert_eq!(enabled_tensors.mtp.as_ref().unwrap().layer_index, 4);

        let main_with_mtp = enabled
            .hybrid_decode_spec(256, 1, Q8_0, Q8_0, F16, F32)
            .unwrap();
        assert_eq!(main_with_mtp.layers.len(), 4);
        assert!(main_with_mtp.hidden_carry.is_some());

        let mtp_spec = enabled
            .mtp_decode_spec(256, 1, Q8_0, Q8_0, false)
            .unwrap()
            .expect("enabled MoE MTP decode spec");
        assert_eq!(mtp_spec.layers.len(), 1);
        assert_eq!(mtp_spec.output_name, "blk.4.nextn.shared_head_head.weight");
        assert!(mtp_spec.mtp_prologue.is_some());
        assert!(mtp_spec.hidden_carry.is_some());
        match &mtp_spec.layers[0] {
            HybridLayerSpec::Attention {
                layer_index,
                ffn: HybridLayerFfnSpec::Moe(_),
                ..
            } => assert_eq!(*layer_index, 4),
            other => panic!("expected Attention+MoE MTP layer, got {other:?}"),
        }

        let restricted = enabled
            .mtp_decode_spec(256, 1, Q8_0, Q8_0, true)
            .unwrap()
            .expect("restricted MoE MTP decode spec");
        assert_eq!(restricted.output_name, MTP_DRAFT_HEAD_TENSOR);

        let plan = enabled.execution_plan().unwrap();
        assert!(plan.inventory.globals.contains_key("nextn_enorm"));
        assert!(plan.inventory.globals.contains_key("nextn_hnorm"));
        assert!(plan.inventory.globals.contains_key("nextn_eh_proj"));
        assert!(plan.inventory.globals.contains_key(INVENTORY_NEXTN_SHARED_HEAD));
        assert_eq!(plan.hybrid_cache.unwrap().attention_layers, vec![3, 4]);
    }
}
