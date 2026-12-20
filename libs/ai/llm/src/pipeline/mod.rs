//! Asymmetric Layer-Weighted Pipeline Parallelism (`MkpPipe v1`) over 2.5 GbE.
//!
//! Splits a large transformer/MoE model contiguously across a heterogeneous
//! cluster proportional to each node's usable VRAM budget, transferring
//! block-scaled FP8 (`E4M3FN`) hidden-state activations (~6.2 KB per token at
//! `d = 6144`) over framed UDP datagrams with CRC32 verification and targeted
//! NACK retransmission.

#[path = "../engram.rs"]
pub mod engram;
pub mod deepseek_stage;
pub mod fp8;
pub mod minimax_stage;
pub mod nemochonk_stage;
pub mod planner;
pub mod protocol;
pub mod scheduler;
pub mod transport;

pub use deepseek_stage::{DeepSeekV41Backend, DeepSeekV41StageExecutor};
pub use fp8::{
    cosine_similarity, encoded_activation_bytes, f32_to_f8_e4m3, f8_e4m3_is_nan, f8_e4m3_to_f32,
    pack_activations_into, pack_activations_with_stats_into, pack_f16_activations_into,
    unpack_activations_into, unpack_activations_to_f16_into, ActivationDtype, Fp8ScaleStats,
    DEFAULT_FP8_GROUP_SIZE, FP8_E4M3_MAX_FINITE,
};
pub use minimax_stage::{
    layer_stage_from_range, MiniMaxStageConfig, MiniMaxStageExecutor, SessionSlotKey, StageRole,
};
pub use nemochonk_stage::NemoChonkStageExecutor;
pub use planner::{
    plan_asymmetric_pp, plan_asymmetric_pp_with_options, plan_max_min_free, ClusterNodeSpec,
    HeadPlacementPolicy,
    HostTablePlannerOptions, LayerHostTableSpec, ModelLayerCostSpec, PipelineStageRange,
    PlannerOptions, StageAssignment,
};
pub use protocol::{
    chunk_message, crc32_update, decode_frame, decode_nack_payload, encode_frame,
    encode_frame_into, encode_nack_payload, flag_bits_to_fp8_group_size,
    fp8_group_size_to_flag_bits, frame_crc32, ChunkReassembler, MessageKey, MkpPipeHeader,
    CedKvDeltaPayload, MsgKind, ReassembleOutcome, SidebandKind, StageConfigPayload,
    StageHeadOutput, TokenPrefetchPayload, WireKind, DEFAULT_MTU_PAYLOAD,
    FLAG_ACK_REQUESTED, FLAG_FINAL_OUTPUT, FLAG_GROUP_SIZE_MASK, FLAG_HEAD_OUTPUT, FLAG_IS_LOGITS,
    FLAG_MHC_4STREAM, FLAG_RETURN_LOGITS, JUMBO_MTU_PAYLOAD, MKPP_HEADER_SIZE, MKPP_MAGIC, MKPP_VERSION,
};
pub use scheduler::{
    MicroBatchItem, MicroBatchScheduler, MicroBatchSchedulerConfig, PipelineTelemetry,
    StageExecutor, StageExecutorHealth, StepTelemetry, TokenBatchRequest,
};
pub use transport::{
    InProcFault, InProcPipeBus, InProcPipeTransport, PipeChannel, PipeChannelConfig,
    PipeChannelStats, PipeTransport, ReceivedMessage, SendReceipt, UdpPipeTransport,
    UdpTransportConfig,
};

use std::fmt::{Display, Formatter};

/// Structured error type for pipeline planning, framing, transport, and execution.
#[derive(Debug)]
pub enum PipelineError {
    InsufficientVram {
        required_gb: f64,
        available_gb: f64,
        detail: String,
    },
    InvalidCluster(String),
    InvalidModelSpec(String),
    InvalidPayload(String),
    FrameMalformed(String),
    CrcMismatch {
        expected: u32,
        actual: u32,
    },
    UnsupportedVersion(u8),
    BufferTooSmall {
        needed: usize,
        available: usize,
    },
    StageRangeMismatch {
        expected_stage: u16,
        got_stage: u16,
    },
    StageExecution {
        stage_idx: u16,
        message: String,
    },
    Timeout {
        stage_idx: u16,
        step_id: u32,
        micro_batch_id: u16,
    },
    Transport(String),
    Io(std::io::Error),
    Closed,
}

impl Display for PipelineError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InsufficientVram {
                required_gb,
                available_gb,
                detail,
            } => write!(
                f,
                "insufficient VRAM (required {:.2} GB, available {:.2} GB): {}",
                required_gb, available_gb, detail
            ),
            Self::InvalidCluster(msg) => write!(f, "invalid cluster spec: {}", msg),
            Self::InvalidModelSpec(msg) => write!(f, "invalid model cost spec: {}", msg),
            Self::InvalidPayload(msg) => write!(f, "invalid pipeline payload: {}", msg),
            Self::FrameMalformed(msg) => write!(f, "malformed MkpPipe frame: {}", msg),
            Self::CrcMismatch { expected, actual } => write!(
                f,
                "MkpPipe CRC32 mismatch: expected {:#010x}, actual {:#010x}",
                expected, actual
            ),
            Self::UnsupportedVersion(v) => write!(f, "unsupported MkpPipe version {}", v),
            Self::BufferTooSmall { needed, available } => write!(
                f,
                "buffer too small: needed {} bytes, available {}",
                needed, available
            ),
            Self::StageRangeMismatch {
                expected_stage,
                got_stage,
            } => write!(
                f,
                "pipeline stage mismatch: expected stage {}, got {}",
                expected_stage, got_stage
            ),
            Self::StageExecution { stage_idx, message } => {
                write!(f, "stage {} execution error: {}", stage_idx, message)
            }
            Self::Timeout {
                stage_idx,
                step_id,
                micro_batch_id,
            } => write!(
                f,
                "pipeline timeout on stage {} (step {}, micro_batch {})",
                stage_idx, step_id, micro_batch_id
            ),
            Self::Transport(msg) => write!(f, "pipeline transport error: {}", msg),
            Self::Io(err) => write!(f, "pipeline io error: {}", err),
            Self::Closed => write!(f, "pipeline transport closed"),
        }
    }
}

impl std::error::Error for PipelineError {}

impl From<std::io::Error> for PipelineError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
