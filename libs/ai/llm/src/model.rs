mod deepseek_v41_config;
mod gemma4_config;
mod gguf_meta;
mod minimax_m3_config;
mod nemochonk_config;
mod qwen35_config;
mod qwen35moe_config;
mod qwen4_config;

use crate::TensorType;

use crate::deepseek_v41::DeepSeekV41Tensors;
use crate::error::{LlamaError, Result};
use crate::gemma4::Gemma4Tensors;
use crate::gemma4_runtime::{
    gemma4_execution_plan, gemma4_execution_plan_with_tensors, gemma4_hybrid_decode_spec,
    gemma4_hybrid_decode_spec_with_tensors,
};
use crate::gguf::{GgufFile, GgufTensorInfo};
use crate::minimax_m3::MiniMaxM3Tensors;
use crate::nemochonk::NemoChonkTensors;
use crate::minimax_m3_runtime::{
    minimax_m3_execution_plan, minimax_m3_execution_plan_with_tensors,
    minimax_m3_hybrid_decode_spec, minimax_m3_hybrid_decode_spec_with_tensors,
    minimax_m3_mtp_decode_spec, minimax_m3_mtp_decode_spec_with_tensors,
};
use crate::plan::ModelExecutionPlan;
use crate::qwen35::Qwen35Tensors;
use crate::qwen35_runtime::{
    qwen35_execution_plan, qwen35_execution_plan_with_tensors, qwen35_hybrid_decode_spec,
    qwen35_hybrid_decode_spec_with_tensors, qwen35_mtp_decode_spec,
    qwen35_mtp_decode_spec_with_tensors,
};
use crate::qwen35moe::Qwen35MoeTensors;
use crate::qwen35moe_runtime::{
    qwen35moe_execution_plan, qwen35moe_execution_plan_with_tensors, qwen35moe_hybrid_decode_spec,
    qwen35moe_hybrid_decode_spec_with_tensors, qwen35moe_mtp_decode_spec,
    qwen35moe_mtp_decode_spec_with_tensors,
};
use crate::qwen4::Qwen4Tensors;
use crate::qwen4_runtime::{
    qwen4_execution_plan, qwen4_execution_plan_with_tensors, qwen4_hybrid_decode_spec,
    qwen4_hybrid_decode_spec_with_tensors, qwen4_mtp_decode_spec,
    qwen4_mtp_decode_spec_with_tensors,
};
use crate::runtime::HybridDecodeSpec;
use crate::weights::GgufWeightLayout;
use std::path::Path;

pub use deepseek_v41_config::{Csa2Mode, DeepSeekV41Config};
pub use gemma4_config::{Gemma4Config, Gemma4RopeClass};
pub(crate) use gemma4_config::{check_ranges, MAX_LAYERS, MAX_WIDTH};
use gguf_meta::{optional_u32, optional_utf8_string, required_utf8_string};
pub use minimax_m3_config::{
    DsparkMtpConfig, MiniMaxM3Config, MiniMaxRopeScaling, MiniMaxVisionMeta, MsaConfig,
};
pub use nemochonk_config::{NemoChonkBlockKind, NemoChonkConfig, RouterBiasSpace};
pub use qwen35_config::Qwen35Config;
pub use qwen35moe_config::Qwen35MoeConfig;
pub use qwen4_config::Qwen4Config;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LlamaArchitecture {
    Qwen35,
    Qwen35Moe,
    Qwen4,
    MiniMaxM3,
    Gemma4,
    DeepSeekV41,
    NemoChonk,
    Unknown(String),
}

impl LlamaArchitecture {
    pub fn from_str(value: &str) -> Self {
        match value {
            "qwen35" => Self::Qwen35,
            "qwen35moe" => Self::Qwen35Moe,
            "qwen4" | "qwen4exp" | "qwen4_moe" | "qwen4moe" => Self::Qwen4,
            "minimax-m3" | "minimax_m3" | "minimaxm3" => Self::MiniMaxM3,
            "gemma4" => Self::Gemma4,
            "nemochonk" => Self::NemoChonk,
            arch if deepseek_v41_config::ARCH_ALIASES.contains(&arch) => Self::DeepSeekV41,
            other => Self::Unknown(other.to_owned()),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Qwen35 => "qwen35",
            Self::Qwen35Moe => "qwen35moe",
            Self::Qwen4 => "qwen4",
            Self::MiniMaxM3 => "minimax-m3",
            Self::Gemma4 => "gemma4",
            Self::DeepSeekV41 => "deepseek4",
            Self::NemoChonk => "nemochonk",
            Self::Unknown(name) => name.as_str(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModelGeneral {
    pub architecture: String,
    pub model_type: Option<String>,
    pub name: Option<String>,
    pub file_type: Option<u32>,
    pub quantization_version: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct LlamaModel {
    pub gguf: GgufFile,
    pub architecture: LlamaArchitecture,
    pub general: ModelGeneral,
    pub qwen35: Option<Qwen35Config>,
    pub qwen35moe: Option<Qwen35MoeConfig>,
    pub qwen4: Option<Qwen4Config>,
    pub minimax_m3: Option<MiniMaxM3Config>,
    pub deepseek_v41: Option<DeepSeekV41Config>,
    pub nemochonk: Option<NemoChonkConfig>,
    pub gemma4: Option<Gemma4Config>,
    /// Mirrors llama.cpp `llama_model_params::load_mtp`: when false the
    /// trailing `blk.N.nextn.*` multi-token-prediction block is not part of
    /// the tensor inventory at all, so it costs no VRAM. Speculative decoding
    /// turns it on before the execution plan is built.
    load_mtp: bool,
    /// When false (default), Per-Layer Embedding (PLE) n-gram tables stay in
    /// host RAM via `TensorPlacement::HostMmap` with zero VRAM upload.
    ple_in_vram: bool,
}

pub(crate) enum ModelTensors {
    Qwen35(Qwen35Tensors),
    Qwen35Moe(Qwen35MoeTensors),
    Qwen4(Qwen4Tensors),
    MiniMaxM3(MiniMaxM3Tensors),
    Gemma4(Gemma4Tensors),
}

impl LlamaModel {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let gguf = GgufFile::open(path)?;
        let architecture = required_utf8_string(&gguf, "general.architecture")?;
        let architecture_kind = LlamaArchitecture::from_str(&architecture);

        let general = ModelGeneral {
            architecture: architecture.clone(),
            model_type: optional_utf8_string(&gguf, "general.type")?,
            name: optional_utf8_string(&gguf, "general.name")?,
            file_type: optional_u32(&gguf, "general.file_type"),
            quantization_version: optional_u32(&gguf, "general.quantization_version"),
        };

        let qwen35 = match architecture_kind {
            LlamaArchitecture::Qwen35 => Some(Qwen35Config::from_gguf(&gguf)?),
            _ => None,
        };
        let qwen35moe = match architecture_kind {
            LlamaArchitecture::Qwen35Moe => Some(Qwen35MoeConfig::from_gguf(&gguf)?),
            _ => None,
        };
        let qwen4 = match architecture_kind {
            LlamaArchitecture::Qwen4 => Some(Qwen4Config::from_gguf(&gguf)?),
            _ => None,
        };
        let ple_in_vram = qwen4.as_ref().is_some_and(|cfg| cfg.ple_in_vram);
        let minimax_m3 = match architecture_kind {
            LlamaArchitecture::MiniMaxM3 => Some(MiniMaxM3Config::from_gguf(&gguf)?),
            _ => None,
        };
        let deepseek_v41 = match architecture_kind {
            LlamaArchitecture::DeepSeekV41 => Some(DeepSeekV41Config::from_gguf(&gguf)?),
            _ => None,
        };
        let nemochonk = match architecture_kind {
            LlamaArchitecture::NemoChonk => Some(NemoChonkConfig::from_gguf(&gguf)?),
            _ => None,
        };
        let gemma4 = match architecture_kind {
            LlamaArchitecture::Gemma4 => Some(Gemma4Config::from_gguf(&gguf)?),
            _ => None,
        };

        Ok(Self {
            gguf,
            architecture: architecture_kind,
            general,
            qwen35,
            qwen35moe,
            qwen4,
            minimax_m3,
            deepseek_v41,
            nemochonk,
            gemma4,
            load_mtp: false,
            ple_in_vram,
        })
    }

    /// Include the MTP/nextn draft block in the tensor inventory. Must be set
    /// before `execution_plan()` / `hybrid_decode_spec()` are used, because
    /// both are derived from the inventory.
    pub fn set_load_mtp(&mut self, load_mtp: bool) {
        self.load_mtp = load_mtp;
    }

    pub fn load_mtp(&self) -> bool {
        self.load_mtp
    }

    /// Opt in to placing PLE n-gram tables in device VRAM instead of zero-copy
    /// `HostMmap` host DDR5 RAM. Must be set before building execution plans.
    pub fn set_ple_in_vram(&mut self, ple_in_vram: bool) {
        self.ple_in_vram = ple_in_vram;
        if let Some(cfg) = self.qwen4.as_mut() {
            cfg.ple_in_vram = ple_in_vram;
        }
    }

    pub fn ple_in_vram(&self) -> bool {
        self.ple_in_vram
    }

    /// True when the gguf actually carries an MTP block we know how to run.
    pub fn has_mtp_block(&self) -> bool {
        matches!(&self.qwen35, Some(cfg) if cfg.nextn_predict_layers == 1)
            || matches!(&self.qwen35moe, Some(cfg) if cfg.nextn_predict_layers == 1)
            || matches!(&self.qwen4, Some(cfg) if cfg.nextn_predict_layers == 1)
            || matches!(&self.minimax_m3, Some(cfg) if cfg.has_mtp())
    }

    pub fn tensor(&self, name: &str) -> Option<&GgufTensorInfo> {
        self.gguf.get_tensor(name)
    }

    pub fn require_qwen35moe(&self) -> Result<&Qwen35MoeConfig> {
        self.qwen35moe.as_ref().ok_or_else(|| {
            LlamaError::unsupported(format!(
                "model architecture '{}' is not qwen35moe",
                self.architecture.name()
            ))
        })
    }

    pub fn qwen35moe_tensors(&self) -> Result<Qwen35MoeTensors> {
        Qwen35MoeTensors::from_model_with_mtp(self, self.load_mtp)
    }

    pub fn qwen35moe_weight_layout(&self) -> Result<GgufWeightLayout> {
        self.qwen35moe_tensors()?.weight_layout()
    }

    pub fn require_qwen35(&self) -> Result<&Qwen35Config> {
        self.qwen35.as_ref().ok_or_else(|| {
            LlamaError::unsupported(format!(
                "model architecture '{}' is not qwen35",
                self.architecture.name()
            ))
        })
    }

    pub fn qwen35_tensors(&self) -> Result<Qwen35Tensors> {
        Qwen35Tensors::from_model_with_mtp(self, self.load_mtp)
    }

    pub fn qwen35_weight_layout(&self) -> Result<GgufWeightLayout> {
        self.qwen35_tensors()?.weight_layout()
    }

    pub fn require_qwen4(&self) -> Result<&Qwen4Config> {
        self.qwen4.as_ref().ok_or_else(|| {
            LlamaError::unsupported(format!(
                "model architecture '{}' is not qwen4",
                self.architecture.name()
            ))
        })
    }

    pub fn qwen4_tensors(&self) -> Result<Qwen4Tensors> {
        Qwen4Tensors::from_model_with_options(self, self.load_mtp, self.ple_in_vram)
    }

    pub fn qwen4_weight_layout(&self) -> Result<GgufWeightLayout> {
        self.qwen4_tensors()?.weight_layout_with_ple(self.ple_in_vram)
    }

    pub fn require_minimax_m3(&self) -> Result<&MiniMaxM3Config> {
        self.minimax_m3.as_ref().ok_or_else(|| {
            LlamaError::unsupported(format!(
                "model architecture '{}' is not minimax-m3",
                self.architecture.name()
            ))
        })
    }

    pub fn minimax_m3_tensors(&self) -> Result<MiniMaxM3Tensors> {
        MiniMaxM3Tensors::from_model_with_mtp(self, self.load_mtp)
    }

    pub fn minimax_m3_weight_layout(&self) -> Result<GgufWeightLayout> {
        self.minimax_m3_tensors()?.weight_layout()
    }

    pub fn require_deepseek_v41(&self) -> Result<&DeepSeekV41Config> {
        self.deepseek_v41.as_ref().ok_or_else(|| {
            LlamaError::unsupported(format!(
                "model architecture '{}' is not deepseek4",
                self.architecture.name()
            ))
        })
    }

    pub fn deepseek_v41_tensors(&self) -> Result<DeepSeekV41Tensors> {
        DeepSeekV41Tensors::from_model(self)
    }

    pub fn deepseek_v41_weight_layout(&self) -> Result<GgufWeightLayout> {
        GgufWeightLayout::deepseek_v41_stage(self, 0..self.require_deepseek_v41()?.n_layers())
    }

    pub fn require_nemochonk(&self) -> Result<&NemoChonkConfig> {
        self.nemochonk.as_ref().ok_or_else(|| LlamaError::unsupported(format!(
            "expected nemochonk, got '{}'", self.architecture.name()
        )))
    }

    pub fn nemochonk_tensors(&self) -> Result<NemoChonkTensors> {
        NemoChonkTensors::from_model(self)
    }

    pub fn nemochonk_weight_layout(&self) -> Result<GgufWeightLayout> {
        GgufWeightLayout::nemochonk_stage(self, 0..self.require_nemochonk()?.block_count)
    }

    pub fn require_gemma4(&self) -> Result<&Gemma4Config> {
        self.gemma4.as_ref().ok_or_else(|| {
            LlamaError::unsupported(format!(
                "model architecture '{}' is not gemma4",
                self.architecture.name()
            ))
        })
    }

    pub fn gemma4_tensors(&self) -> Result<Gemma4Tensors> {
        Gemma4Tensors::from_model(self)
    }

    pub fn context_length(&self) -> Result<u32> {
        if let Some(cfg) = &self.gemma4 {
            return Ok(cfg.context_length);
        }
        if let Some(cfg) = &self.nemochonk {
            return Ok(cfg.context_length as u32);
        }
        if let Some(cfg) = &self.deepseek_v41 {
            return Ok(cfg.context_length as u32);
        }
        if let Some(cfg) = &self.qwen35 {
            return Ok(cfg.context_length);
        }
        if let Some(cfg) = &self.qwen35moe {
            return Ok(cfg.context_length);
        }
        if let Some(cfg) = &self.qwen4 {
            return Ok(cfg.context_length);
        }
        if let Some(cfg) = &self.minimax_m3 {
            return Ok(cfg.context_length);
        }
        Err(LlamaError::unsupported(format!(
            "context length is not implemented for architecture '{}'",
            self.architecture.name()
        )))
    }

    pub fn embedding_length(&self) -> Result<u32> {
        if let Some(cfg) = &self.gemma4 {
            return Ok(cfg.embedding_length);
        }
        if let Some(cfg) = &self.nemochonk {
            return Ok(cfg.embedding_length as u32);
        }
        if let Some(cfg) = &self.deepseek_v41 {
            return Ok(cfg.n_embd as u32);
        }
        if let Some(cfg) = &self.qwen35 {
            return Ok(cfg.embedding_length);
        }
        if let Some(cfg) = &self.qwen35moe {
            return Ok(cfg.embedding_length);
        }
        if let Some(cfg) = &self.qwen4 {
            return Ok(cfg.embedding_length);
        }
        if let Some(cfg) = &self.minimax_m3 {
            return Ok(cfg.embedding_length);
        }
        Err(LlamaError::unsupported(format!(
            "embedding length is not implemented for architecture '{}'",
            self.architecture.name()
        )))
    }

    /// Build the tensor inventory for this MTP choice without changing the model.
    pub(crate) fn model_tensors(&self, load_mtp: bool) -> Result<ModelTensors> {
        match self.architecture {
            LlamaArchitecture::Qwen35 => Ok(ModelTensors::Qwen35(
                Qwen35Tensors::from_model_with_mtp(self, load_mtp)?,
            )),
            LlamaArchitecture::Qwen35Moe => Ok(ModelTensors::Qwen35Moe(
                Qwen35MoeTensors::from_model_with_mtp(self, load_mtp)?,
            )),
            LlamaArchitecture::Qwen4 => Ok(ModelTensors::Qwen4(
                Qwen4Tensors::from_model_with_options(self, load_mtp, self.ple_in_vram)?,
            )),
            LlamaArchitecture::MiniMaxM3 => Ok(ModelTensors::MiniMaxM3(
                MiniMaxM3Tensors::from_model_with_mtp(self, load_mtp)?,
            )),
            LlamaArchitecture::Gemma4 => Ok(ModelTensors::Gemma4(Gemma4Tensors::from_model(self)?)),
            _ => Err(LlamaError::unsupported(format!(
                "execution plan builder is not implemented for architecture '{}'",
                self.architecture.name()
            ))),
        }
    }

    pub(crate) fn execution_plan_with_tensors(
        &self,
        tensors: &ModelTensors,
    ) -> Result<ModelExecutionPlan> {
        match tensors {
            ModelTensors::Qwen35(t) => qwen35_execution_plan_with_tensors(self, t),
            ModelTensors::Qwen35Moe(t) => qwen35moe_execution_plan_with_tensors(self, t),
            ModelTensors::Qwen4(t) => qwen4_execution_plan_with_tensors(self, t),
            ModelTensors::MiniMaxM3(t) => minimax_m3_execution_plan_with_tensors(self, t),
            ModelTensors::Gemma4(t) => gemma4_execution_plan_with_tensors(self, t),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hybrid_decode_spec_with_tensors(
        &self,
        tensors: &ModelTensors,
        max_context: u32,
        max_sequences: u32,
        attention_k_type: TensorType,
        attention_v_type: TensorType,
        recurrent_r_type: TensorType,
        recurrent_s_type: TensorType,
    ) -> Result<HybridDecodeSpec> {
        match tensors {
            ModelTensors::Qwen35(t) => qwen35_hybrid_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                recurrent_r_type,
                recurrent_s_type,
            ),
            ModelTensors::Qwen35Moe(t) => qwen35moe_hybrid_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                recurrent_r_type,
                recurrent_s_type,
            ),
            ModelTensors::Qwen4(t) => qwen4_hybrid_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                recurrent_r_type,
                recurrent_s_type,
            ),
            ModelTensors::MiniMaxM3(t) => minimax_m3_hybrid_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
            ),
            ModelTensors::Gemma4(t) => gemma4_hybrid_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
            ),
        }
    }

    pub(crate) fn mtp_decode_spec_with_tensors(
        &self,
        tensors: &ModelTensors,
        max_context: u32,
        max_sequences: u32,
        attention_k_type: TensorType,
        attention_v_type: TensorType,
        restricted_head: bool,
    ) -> Result<Option<HybridDecodeSpec>> {
        match tensors {
            ModelTensors::Qwen35(t) => qwen35_mtp_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            ModelTensors::Qwen35Moe(t) => qwen35moe_mtp_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            ModelTensors::Qwen4(t) => qwen4_mtp_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            ModelTensors::MiniMaxM3(t) => minimax_m3_mtp_decode_spec_with_tensors(
                self,
                t,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            ModelTensors::Gemma4(_) => Ok(None),
        }
    }

    pub fn hybrid_decode_spec(
        &self,
        max_context: u32,
        max_sequences: u32,
        attention_k_type: TensorType,
        attention_v_type: TensorType,
        recurrent_r_type: TensorType,
        recurrent_s_type: TensorType,
    ) -> Result<HybridDecodeSpec> {
        match self.architecture {
            LlamaArchitecture::Qwen35 => qwen35_hybrid_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                recurrent_r_type,
                recurrent_s_type,
            ),
            LlamaArchitecture::Qwen35Moe => qwen35moe_hybrid_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                recurrent_r_type,
                recurrent_s_type,
            ),
            LlamaArchitecture::Qwen4 => qwen4_hybrid_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                recurrent_r_type,
                recurrent_s_type,
            ),
            LlamaArchitecture::MiniMaxM3 => minimax_m3_hybrid_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
            ),
            LlamaArchitecture::Gemma4 => gemma4_hybrid_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
            ),
            _ => Err(LlamaError::unsupported(format!(
                "hybrid decode spec is not implemented for architecture '{}'",
                self.architecture.name()
            ))),
        }
    }

    /// The MTP/nextn draft-head decode spec, or `None` when the model has no
    /// nextn block or it was not loaded (`set_load_mtp`).
    pub fn mtp_decode_spec(
        &self,
        max_context: u32,
        max_sequences: u32,
        attention_k_type: TensorType,
        attention_v_type: TensorType,
        restricted_head: bool,
    ) -> Result<Option<HybridDecodeSpec>> {
        match self.architecture {
            LlamaArchitecture::Qwen35 => qwen35_mtp_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            LlamaArchitecture::Qwen35Moe => qwen35moe_mtp_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            LlamaArchitecture::Qwen4 => qwen4_mtp_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            LlamaArchitecture::MiniMaxM3 => minimax_m3_mtp_decode_spec(
                self,
                max_context,
                max_sequences,
                attention_k_type,
                attention_v_type,
                restricted_head,
            ),
            _ => Ok(None),
        }
    }

    pub fn execution_plan(&self) -> Result<ModelExecutionPlan> {
        match self.architecture {
            LlamaArchitecture::Qwen35 => qwen35_execution_plan(self),
            LlamaArchitecture::Qwen35Moe => qwen35moe_execution_plan(self),
            LlamaArchitecture::Qwen4 => qwen4_execution_plan(self),
            LlamaArchitecture::MiniMaxM3 => minimax_m3_execution_plan(self),
            LlamaArchitecture::Gemma4 => gemma4_execution_plan(self),
            LlamaArchitecture::DeepSeekV41 => self.deepseek_v41_tensors()?.execution_plan(self),
            LlamaArchitecture::NemoChonk => self.nemochonk_tensors()?.execution_plan(self),
            _ => Err(LlamaError::unsupported(format!(
                "execution plan builder is not implemented for architecture '{}'",
                self.architecture.name()
            ))),
        }
    }

    pub fn validate_layout(&self) -> Result<()> {
        let plan = self.execution_plan()?;
        self.validate_plan_layout(&plan)
    }

    pub(crate) fn validate_plan_layout(&self, plan: &ModelExecutionPlan) -> Result<()> {
        if plan.inventory.layers.is_empty() {
            return Err(LlamaError::format(format!(
                "model '{}' produced an empty layer inventory",
                self.architecture.name()
            )));
        }
        Ok(())
    }

    pub fn validate_qwen35moe_layout(&self) -> Result<()> {
        self.validate_layout()
    }
}
