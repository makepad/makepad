//! Concrete `MiniMax-M3` stage executor (`MiniMaxStageExecutor`) bridging `L7`'s
//! stage-sliced [`MiniMaxM3Runtime`] into `L8a`'s [`StageExecutor`] and `MkpPipe v1`
//! asymmetric pipeline parallelism.
//!
//! - Loads strictly the assigned layer slice via [`MiniMaxM3Runtime::load_with_options`]
//!   and `TensorPlacement::Skip` (0 bytes loaded for non-local layers).
//! - Supports all four roles via [`StageRole`]: `First` (embedding + leading layers),
//!   `Middle` (hidden -> hidden), `Last` (trailing layers + `output_norm` + `lm_head`
//!   + greedy sampling + optional DSpark MTP draft), and `Full` (single-node or
//!   co-located stage 0).
//! - Pre-caches all tensor IDs and small 1D norm/bias/scale vectors at load time and
//!   reuses pre-allocated scratch buffers for zero hot-path allocations during decode.
//! - Isolates KV and MTP caches per `(session_id, slot_id)` with clean reset/eviction.

use std::collections::HashMap;
use std::path::Path;

use crate::error::LlamaError;
use crate::minimax_m3::{
    MiniMaxLayerStage, MiniMaxM3DsparkMtpTensors, MiniMaxM3FfnTensors, MiniMaxM3LayerTensors,
};
use crate::minimax_m3_runtime::{
    apply_partial_rope_neox_in_place, dequantize_row_to_f32, msa_attention_ref,
    MiniMaxM3Runtime, MiniMaxM3RuntimeOptions, MiniMaxMtpVerification,
};
use crate::model::{LlamaModel, MsaConfig};
use crate::pipeline::fp8::ActivationDtype;
use crate::pipeline::planner::{PipelineStageRange, StageAssignment};
use crate::pipeline::protocol::StageHeadOutput;
use crate::pipeline::scheduler::{StageExecutor, StageExecutorHealth};
use crate::pipeline::PipelineError;
use crate::{Context, TensorId, TensorType};
use makepad_ai_loader::quant::{self, block_elements, block_size, f16_to_f32};

const ROUTER_NORM_EPS: f32 = 6.103_515_6e-5; // 2^-14, matching minimax_m3_runtime.rs

/// Logical role of a pipeline stage within a `MiniMax-M3` cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StageRole {
    /// Leading stage: owns `token_embd` + layers `start..end`, no output head.
    First,
    /// Interior stage: hidden-in -> layers `start..end` -> hidden-out only.
    Middle,
    /// Terminal stage: hidden-in -> layers `start..end` -> `output_norm` + `lm_head` (+ optional DSpark MTP).
    Last,
    /// Full single-node stage (or co-located Stage 0 owning both `token_embd` and `lm_head`).
    Full,
}

impl StageRole {
    #[inline]
    pub const fn from_range(range: &PipelineStageRange) -> Self {
        match (range.has_embed, range.has_head) {
            (true, true) => Self::Full,
            (true, false) => Self::First,
            (false, false) => Self::Middle,
            (false, true) => Self::Last,
        }
    }

    #[inline]
    pub const fn from_layer_stage(stage: &MiniMaxLayerStage) -> Self {
        match (stage.include_embed, stage.include_head) {
            (true, true) => Self::Full,
            (true, false) => Self::First,
            (false, false) => Self::Middle,
            (false, true) => Self::Last,
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::Middle => "middle",
            Self::Last => "last",
            Self::Full => "full",
        }
    }
}

/// Convert a planner [`PipelineStageRange`] into a `MiniMax-M3` [`MiniMaxLayerStage`].
#[inline]
pub const fn layer_stage_from_range(range: &PipelineStageRange) -> MiniMaxLayerStage {
    MiniMaxLayerStage {
        start_layer: range.start_layer as usize,
        end_layer: range.end_layer as usize,
        include_embed: range.has_embed,
        include_head: range.has_head,
    }
}

/// Composite key isolating per-sequence KV and DSpark MTP caches by `(session_id, slot_id)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionSlotKey {
    pub session_id: u64,
    pub slot_id: u16,
}

impl SessionSlotKey {
    #[inline]
    pub const fn new(session_id: u64, slot_id: u16) -> Self {
        Self { session_id, slot_id }
    }

    #[inline]
    pub const fn from_session(session_id: u64) -> Self {
        Self {
            session_id,
            slot_id: 0,
        }
    }
}

/// Configuration for loading a [`MiniMaxStageExecutor`].
#[derive(Clone, Debug)]
pub struct MiniMaxStageConfig {
    pub range: PipelineStageRange,
    /// Load DSpark MTP speculative draft tensors when `range.has_head` is true.
    pub load_mtp: bool,
    /// Number of speculative DSpark MTP tokens drafted per `finalize_head` call (`0` = off).
    pub dspark_draft_len: usize,
    /// Optional MiniMax Sparse Attention override.
    pub msa_override: Option<MsaConfig>,
    /// Prefer read-only file mmap (`true`) over copying weights into an owned buffer.
    pub prefer_mapped: bool,
    /// Optional soft cap on concurrent cached sessions; when reached, the least-recently-used
    /// session is evicted gracefully rather than failing requests (`None` = explicit reset only).
    pub max_sessions: Option<usize>,
}

impl MiniMaxStageConfig {
    pub fn new(range: PipelineStageRange) -> Self {
        Self {
            range,
            load_mtp: range.has_head,
            dspark_draft_len: 0,
            msa_override: None,
            prefer_mapped: true,
            max_sessions: None,
        }
    }

    pub fn from_assignment(assignment: &StageAssignment, load_mtp: bool) -> Self {
        Self {
            range: assignment.range,
            load_mtp: load_mtp && assignment.range.has_head,
            dspark_draft_len: 0,
            msa_override: None,
            prefer_mapped: true,
            max_sessions: None,
        }
    }

    pub fn with_dspark_draft_len(mut self, draft_len: usize) -> Self {
        self.dspark_draft_len = draft_len;
        self
    }

    pub fn with_msa_override(mut self, msa: MsaConfig) -> Self {
        self.msa_override = Some(msa);
        self
    }

    pub fn with_prefer_mapped(mut self, prefer_mapped: bool) -> Self {
        self.prefer_mapped = prefer_mapped;
        self
    }

    pub fn with_max_sessions(mut self, max_sessions: Option<usize>) -> Self {
        self.max_sessions = max_sessions;
        self
    }
}

// ---------------------------------------------------------------------------
// Pre-resolved weight descriptors & zero-allocation scratch buffers
// ---------------------------------------------------------------------------

struct CachedDenseFfn {
    wg: TensorId,
    wu: TensorId,
    wd: TensorId,
    ff_dim: usize,
    gate_scale: Option<Vec<f32>>,
    up_scale: Option<Vec<f32>>,
    down_scale: Option<Vec<f32>>,
}

struct CachedSharedExpert {
    ffn: CachedDenseFfn,
    gate_inp: Option<TensorId>,
}

enum CachedMoeExperts {
    Merged {
        gate_up: TensorId,
        gu_rows: usize,
        ff_dim: usize,
    },
    Split {
        gate: TensorId,
        up: TensorId,
        ff_dim: usize,
    },
}

struct CachedMoeFfn {
    router: TensorId,
    e_score_bias: Option<Vec<f32>>,
    experts: CachedMoeExperts,
    down: TensorId,
    shared: Option<CachedSharedExpert>,
}

enum CachedFfn {
    Dense(CachedDenseFfn),
    Moe(CachedMoeFfn),
}

struct CachedLayer {
    attn_norm: Vec<f32>,
    ffn_norm: Vec<f32>,
    q_norm: Option<Vec<f32>>,
    k_norm: Option<Vec<f32>>,
    wq: TensorId,
    wk: TensorId,
    wv: TensorId,
    wo: TensorId,
    wq_scale: Option<Vec<f32>>,
    wk_scale: Option<Vec<f32>>,
    wv_scale: Option<Vec<f32>>,
    wo_scale: Option<Vec<f32>>,
    ffn: CachedFfn,
}

struct CachedHead {
    output_norm: Vec<f32>,
    output_id: TensorId,
    vocab_size: usize,
}

struct CachedMtp {
    embed_id: TensorId,
    enorm: Vec<f32>,
    hnorm: Vec<f32>,
    eh_proj: TensorId,
    eh_proj_scale: Option<Vec<f32>>,
    draft_layers: Vec<CachedLayer>,
    head_norm: Vec<f32>,
    head_id: TensorId,
    draft_vocab: usize,
    vocab_map: Option<Vec<u32>>,
}

struct StageLayerKvCache {
    k: Vec<f32>,
    v: Vec<f32>,
    k_summaries: Vec<f32>,
    seq_len: usize,
    n_head_kv: usize,
    head_dim_k: usize,
    head_dim_v: usize,
    block_size: usize,
}

impl StageLayerKvCache {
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

        let blk = pos / self.block_size;
        let n_blocks = self.seq_len.div_ceil(self.block_size);
        if self.k_summaries.len() < n_blocks * k_stride {
            self.k_summaries.resize(n_blocks * k_stride, 0.0);
        }
        self.refresh_block_summary(blk);
    }

    fn truncate_to(&mut self, new_len: usize) {
        if new_len >= self.seq_len {
            return;
        }
        if new_len == 0 {
            self.k.clear();
            self.v.clear();
            self.k_summaries.clear();
            self.seq_len = 0;
            return;
        }
        let k_stride = self.n_head_kv * self.head_dim_k;
        let v_stride = self.n_head_kv * self.head_dim_v;
        self.seq_len = new_len;
        self.k.truncate(new_len * k_stride);
        self.v.truncate(new_len * v_stride);
        let n_blocks = new_len.div_ceil(self.block_size);
        self.k_summaries.truncate(n_blocks * k_stride);
        self.refresh_block_summary(n_blocks - 1);
    }

    fn refresh_block_summary(&mut self, blk: usize) {
        let k_stride = self.n_head_kv * self.head_dim_k;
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

    #[inline]
    fn n_blocks(&self) -> usize {
        self.seq_len.div_ceil(self.block_size)
    }
}

struct SessionKvState {
    layers: Vec<StageLayerKvCache>,
    mtp_layers: Vec<StageLayerKvCache>,
    last_used_tick: u64,
}

impl SessionKvState {
    fn new(
        n_layers: usize,
        n_mtp_layers: usize,
        n_head_kv: usize,
        head_dim_k: usize,
        head_dim_v: usize,
        block_size: usize,
        tick: u64,
    ) -> Self {
        let layers = (0..n_layers)
            .map(|_| StageLayerKvCache::new(n_head_kv, head_dim_k, head_dim_v, block_size))
            .collect();
        let mtp_layers = (0..n_mtp_layers)
            .map(|_| StageLayerKvCache::new(n_head_kv, head_dim_k, head_dim_v, block_size))
            .collect();
        Self {
            layers,
            mtp_layers,
            last_used_tick: tick,
        }
    }
}

struct StageScratch {
    x_norm: Vec<f32>,
    q: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    attn_ctx: Vec<f32>,
    attn_proj: Vec<f32>,
    residual: Vec<f32>,
    ffn_out: Vec<f32>,
    dense_g: Vec<f32>,
    dense_u: Vec<f32>,
    router_logits: Vec<f32>,
    router_probs: Vec<f32>,
    router_scored: Vec<(f32, usize)>,
    selected_ids: Vec<usize>,
    selected_weights: Vec<f32>,
    moe_gu: Vec<f32>,
    moe_g: Vec<f32>,
    moe_u: Vec<f32>,
    exp_down: Vec<f32>,
    shared_out: Vec<f32>,
    q_mean: Vec<f32>,
    block_scored: Vec<(f32, usize)>,
    selected_blocks: Vec<Vec<usize>>,
    dequant_row: Vec<f32>,
    post_norm_hidden: Vec<f32>,
    logits_row: Vec<f32>,
    mtp_tok_emb: Vec<f32>,
    mtp_concat: Vec<f32>,
    mtp_hidden: Vec<f32>,
    mtp_cur_hidden: Vec<f32>,
    mtp_draft_hidden: Vec<f32>,
    mtp_draft_logits: Vec<f32>,
}

impl StageScratch {
    fn new(
        n_embd: usize,
        n_head: usize,
        n_head_kv: usize,
        head_dim_k: usize,
        head_dim_v: usize,
        max_ff_dim: usize,
        max_gu_rows: usize,
        n_experts: usize,
        top_k: usize,
        vocab_size: usize,
        draft_vocab: usize,
    ) -> Self {
        let max_dequant = n_embd
            .max(2 * n_embd)
            .max(n_head * head_dim_v)
            .max(max_ff_dim);
        Self {
            x_norm: vec![0.0; n_embd],
            q: vec![0.0; n_head * head_dim_k],
            k: vec![0.0; n_head_kv * head_dim_k],
            v: vec![0.0; n_head_kv * head_dim_v],
            attn_ctx: vec![0.0; n_head * head_dim_v],
            attn_proj: vec![0.0; n_embd],
            residual: vec![0.0; n_embd],
            ffn_out: vec![0.0; n_embd],
            dense_g: vec![0.0; max_ff_dim],
            dense_u: vec![0.0; max_ff_dim],
            router_logits: vec![0.0; n_experts],
            router_probs: vec![0.0; n_experts],
            router_scored: Vec::with_capacity(n_experts),
            selected_ids: Vec::with_capacity(top_k),
            selected_weights: Vec::with_capacity(top_k),
            moe_gu: vec![0.0; max_gu_rows],
            moe_g: vec![0.0; max_ff_dim],
            moe_u: vec![0.0; max_ff_dim],
            exp_down: vec![0.0; n_embd],
            shared_out: vec![0.0; n_embd],
            q_mean: vec![0.0; head_dim_k],
            block_scored: Vec::new(),
            selected_blocks: (0..n_head_kv).map(|_| Vec::new()).collect(),
            dequant_row: vec![0.0; max_dequant],
            post_norm_hidden: vec![0.0; n_embd],
            logits_row: vec![0.0; vocab_size],
            mtp_tok_emb: vec![0.0; n_embd],
            mtp_concat: vec![0.0; 2 * n_embd],
            mtp_hidden: vec![0.0; n_embd],
            mtp_cur_hidden: vec![0.0; n_embd],
            mtp_draft_hidden: vec![0.0; n_embd],
            mtp_draft_logits: vec![0.0; draft_vocab],
        }
    }
}

/// Concrete [`StageExecutor`] running one contiguous `MiniMax-M3` pipeline stage
/// (`First`, `Middle`, `Last`, or `Full`) with isolated per-`(session_id, slot_id)`
/// KV/MTP state and zero weights loaded for skipped layers.
pub struct MiniMaxStageExecutor {
    runtime: MiniMaxM3Runtime,
    range: PipelineStageRange,
    role: StageRole,
    dspark_draft_len: usize,
    max_sessions: Option<usize>,
    token_embd_id: Option<TensorId>,
    layers: Vec<CachedLayer>,
    head: Option<CachedHead>,
    mtp: Option<CachedMtp>,
    sessions: HashMap<SessionSlotKey, SessionKvState>,
    access_tick: u64,
    dspark_drafts_generated: u64,
    scratch: StageScratch,
}

impl MiniMaxStageExecutor {
    /// Load a `MiniMax-M3` stage executor directly from an opened [`LlamaModel`],
    /// skipping all tensors outside `config.range` via `TensorPlacement::Skip`.
    pub fn load(model: &LlamaModel, config: MiniMaxStageConfig) -> Result<Self, PipelineError> {
        let stage = layer_stage_from_range(&config.range);
        let mut opts = MiniMaxM3RuntimeOptions::for_stage(stage, config.load_mtp);
        opts.msa_override = config.msa_override;
        opts.prefer_mapped = config.prefer_mapped;
        let runtime = MiniMaxM3Runtime::load_with_options(model, opts)
            .map_err(|err| stage_err(config.range.stage_idx, err))?;
        Self::from_runtime_inner(runtime, config.range, config.dspark_draft_len, config.max_sessions)
    }

    /// Open a GGUF file (single-file or multi-shard `-00001-of-0000N.gguf`) and load
    /// only the weights belonging to `config.range`.
    pub fn load_from_path(
        path: impl AsRef<Path>,
        config: MiniMaxStageConfig,
    ) -> Result<Self, PipelineError> {
        let model = LlamaModel::load(path.as_ref())
            .map_err(|err| stage_err(config.range.stage_idx, err))?;
        Self::load(&model, config)
    }

    /// Build a stage executor directly from a planner [`StageAssignment`].
    pub fn from_assignment(
        model: &LlamaModel,
        assignment: &StageAssignment,
        load_mtp: bool,
    ) -> Result<Self, PipelineError> {
        Self::load(model, MiniMaxStageConfig::from_assignment(assignment, load_mtp))
    }

    /// Open a GGUF path and build a stage executor from a planner [`StageAssignment`].
    pub fn from_assignment_path(
        path: impl AsRef<Path>,
        assignment: &StageAssignment,
        load_mtp: bool,
    ) -> Result<Self, PipelineError> {
        Self::load_from_path(path, MiniMaxStageConfig::from_assignment(assignment, load_mtp))
    }

    /// Wrap an already-loaded stage-sliced [`MiniMaxM3Runtime`].
    pub fn from_runtime(
        runtime: MiniMaxM3Runtime,
        range: PipelineStageRange,
        dspark_draft_len: usize,
    ) -> Result<Self, PipelineError> {
        Self::from_runtime_inner(runtime, range, dspark_draft_len, None)
    }

    fn from_runtime_inner(
        runtime: MiniMaxM3Runtime,
        range: PipelineStageRange,
        dspark_draft_len: usize,
        max_sessions: Option<usize>,
    ) -> Result<Self, PipelineError> {
        let rt_stage = runtime.stage();
        let expected_stage = layer_stage_from_range(&range);
        if *rt_stage != expected_stage {
            return Err(PipelineError::StageExecution {
                stage_idx: range.stage_idx,
                message: format!(
                    "MiniMaxM3Runtime stage {:?} does not match PipelineStageRange {:?}",
                    rt_stage, range
                ),
            });
        }

        let role = StageRole::from_range(&range);
        let stage_idx = range.stage_idx;
        let weights = runtime.weights();
        let tensors = runtime.tensors();
        let cfg = runtime.config();

        let token_embd_id = match &tensors.globals.token_embd {
            Some(t) => Some(weights.require_tensor_id(&t.name).map_err(|e| stage_err(stage_idx, e))?),
            None => None,
        };

        let mut max_ff_dim = cfg.feed_forward_length as usize;
        let mut max_gu_rows = 0usize;
        let mut layers = Vec::with_capacity(tensors.layers.len());
        for layer in &tensors.layers {
            let cached = cache_layer(weights, layer).map_err(|e| stage_err(stage_idx, e))?;
            track_ff_dims(&cached.ffn, &mut max_ff_dim, &mut max_gu_rows);
            layers.push(cached);
        }

        let head = if range.has_head {
            let out_norm_info = tensors.globals.output_norm.as_ref().ok_or_else(|| {
                PipelineError::StageExecution {
                    stage_idx,
                    message: "head-owning stage missing output_norm.weight".into(),
                }
            })?;
            let out_info = tensors.globals.output.as_ref().ok_or_else(|| {
                PipelineError::StageExecution {
                    stage_idx,
                    message: "head-owning stage missing output.weight".into(),
                }
            })?;
            let output_norm = read_vec_f32(&weights.ctx, weights.require_tensor_id(&out_norm_info.name).map_err(|e| stage_err(stage_idx, e))?)
                .map_err(|e| stage_err(stage_idx, e))?;
            let output_id = weights
                .require_tensor_id(&out_info.name)
                .map_err(|e| stage_err(stage_idx, e))?;
            let vocab_size = weights
                .ctx
                .tensor(output_id)
                .ok_or_else(|| PipelineError::StageExecution {
                    stage_idx,
                    message: "invalid output head tensor".into(),
                })?
                .ne[1] as usize;
            Some(CachedHead {
                output_norm,
                output_id,
                vocab_size,
            })
        } else {
            None
        };

        let mtp = if let Some(mtp_tensors) = &tensors.dspark_mtp {
            let maybe_cached =
                cache_mtp(weights, tensors, mtp_tensors).map_err(|e| stage_err(stage_idx, e))?;
            if let Some(ref cm) = maybe_cached {
                for l in &cm.draft_layers {
                    track_ff_dims(&l.ffn, &mut max_ff_dim, &mut max_gu_rows);
                }
            }
            maybe_cached
        } else {
            None
        };

        let vocab_size = head
            .as_ref()
            .map(|h| h.vocab_size)
            .unwrap_or_else(|| runtime.vocab_size());
        let draft_vocab = mtp.as_ref().map(|m| m.draft_vocab).unwrap_or(0);
        let scratch = StageScratch::new(
            cfg.embedding_length as usize,
            cfg.attention_head_count as usize,
            cfg.attention_head_count_kv as usize,
            cfg.attention_key_length as usize,
            cfg.attention_value_length as usize,
            max_ff_dim,
            max_gu_rows,
            cfg.expert_count as usize,
            cfg.expert_used_count as usize,
            vocab_size,
            draft_vocab,
        );

        Ok(Self {
            runtime,
            range,
            role,
            dspark_draft_len,
            max_sessions,
            token_embd_id,
            layers,
            head,
            mtp,
            sessions: HashMap::new(),
            access_tick: 0,
            dspark_drafts_generated: 0,
            scratch,
        })
    }

    #[inline]
    pub fn role(&self) -> StageRole {
        self.role
    }

    #[inline]
    pub fn range(&self) -> PipelineStageRange {
        self.range
    }

    #[inline]
    pub fn runtime(&self) -> &MiniMaxM3Runtime {
        &self.runtime
    }

    #[inline]
    pub fn embedding_length(&self) -> usize {
        self.runtime.config().embedding_length as usize
    }

    #[inline]
    pub fn vocab_size(&self) -> usize {
        self.head
            .as_ref()
            .map(|h| h.vocab_size)
            .unwrap_or_else(|| self.runtime.vocab_size())
    }

    #[inline]
    pub fn loaded_weight_bytes(&self) -> usize {
        self.runtime.loaded_weight_bytes()
    }

    #[inline]
    pub fn skipped_weight_bytes(&self) -> usize {
        self.runtime.skipped_weight_bytes()
    }

    #[inline]
    pub fn loaded_tensor_count(&self) -> usize {
        self.runtime.loaded_tensor_count()
    }

    #[inline]
    pub fn skipped_tensor_count(&self) -> usize {
        self.runtime.skipped_tensor_count()
    }

    #[inline]
    pub fn has_tensor(&self, name: &str) -> bool {
        self.runtime.has_tensor(name)
    }

    #[inline]
    pub fn has_dspark_mtp(&self) -> bool {
        self.runtime.has_dspark_mtp()
    }

    /// True when this stage holds both DSpark MTP weights and an accessible embedding table
    /// (`dspark.embed_tokens.weight` or resident `token_embd.weight`) so it can draft locally.
    #[inline]
    pub fn can_draft_mtp(&self) -> bool {
        self.mtp.is_some()
    }

    #[inline]
    pub fn dspark_draft_len(&self) -> usize {
        self.dspark_draft_len
    }

    pub fn set_dspark_draft_len(&mut self, draft_len: usize) {
        self.dspark_draft_len = draft_len;
    }

    #[inline]
    pub fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    #[inline]
    pub fn dspark_drafts_generated(&self) -> u64 {
        self.dspark_drafts_generated
    }

    /// Return the current KV length cached for `(session_id, slot_id)` on layer 0 of this stage.
    pub fn session_kv_len(&self, key: SessionSlotKey) -> usize {
        self.sessions
            .get(&key)
            .and_then(|s| s.layers.first())
            .map(|l| l.seq_len)
            .unwrap_or(0)
    }

    /// Evict a single `(session_id, slot_id)` KV cache.
    pub fn reset_slot(&mut self, key: SessionSlotKey) -> bool {
        self.sessions.remove(&key).is_some()
    }

    /// Evict every slot belonging to `session_id`.
    pub fn evict_session(&mut self, session_id: u64) -> usize {
        let before = self.sessions.len();
        self.sessions.retain(|k, _| k.session_id != session_id);
        before - self.sessions.len()
    }

    /// Evict all cached sessions.
    pub fn clear_all_sessions(&mut self) {
        self.sessions.clear();
    }

    /// Verify speculative DSpark draft tokens against target logits (delegates to `MiniMaxM3Runtime`).
    pub fn verify_dspark_draft(
        &self,
        target_logits: &[f32],
        draft_tokens: &[u32],
    ) -> Result<MiniMaxMtpVerification, PipelineError> {
        self.runtime
            .dspark_verify_draft(target_logits, draft_tokens)
            .map_err(|e| stage_err(self.range.stage_idx, e))
    }

    /// Build a live [`StageExecutorHealth`] snapshot.
    pub fn health(&self) -> StageExecutorHealth {
        StageExecutorHealth {
            loaded_weight_bytes: self.runtime.loaded_weight_bytes() as u64,
            skipped_weight_bytes: self.runtime.skipped_weight_bytes() as u64,
            loaded_tensor_count: self.runtime.loaded_tensor_count() as u64,
            skipped_tensor_count: self.runtime.skipped_tensor_count() as u64,
            active_sessions: self.sessions.len() as u64,
            has_dspark_mtp: self.can_draft_mtp(),
            dspark_drafts_generated: self.dspark_drafts_generated,
            embedding_length: self.runtime.config().embedding_length,
            vocab_size: self.vocab_size() as u32,
        }
    }

    /// Look up token embeddings into `out_hidden` (reusing its allocation when large enough).
    pub fn embed_tokens_into(
        &self,
        tokens: &[u32],
        out_hidden: &mut Vec<f32>,
    ) -> Result<u16, PipelineError> {
        let emb_id = self.token_embd_id.ok_or_else(|| PipelineError::StageExecution {
            stage_idx: self.range.stage_idx,
            message: format!(
                "embed_tokens called on {:?} stage without token_embd.weight",
                self.role
            ),
        })?;
        let n_embd = self.embedding_length();
        let hidden_dim = u16::try_from(n_embd).map_err(|_| PipelineError::StageExecution {
            stage_idx: self.range.stage_idx,
            message: format!("embedding_length {} exceeds u16::MAX", n_embd),
        })?;
        gather_rows_into(&self.runtime.weights().ctx, emb_id, tokens, out_hidden)
            .map_err(|e| stage_err(self.range.stage_idx, e))?;
        Ok(hidden_dim)
    }

    /// Execute this stage's local layer slice on `hidden` in-place for explicit `(session_id, slot_id)`.
    pub fn forward_stage_slot(
        &mut self,
        range: &PipelineStageRange,
        key: SessionSlotKey,
        seq_pos: u32,
        hidden: &mut [f32],
    ) -> Result<(), PipelineError> {
        if range.start_layer >= range.end_layer
            || range.start_layer < self.range.start_layer
            || range.end_layer > self.range.end_layer
        {
            return Err(PipelineError::StageExecution {
                stage_idx: range.stage_idx,
                message: format!(
                    "requested layer range {}..{} is outside loaded stage {}..{}",
                    range.start_layer,
                    range.end_layer,
                    self.range.start_layer,
                    self.range.end_layer
                ),
            });
        }

        let n_embd = self.embedding_length();
        if hidden.is_empty() || hidden.len() % n_embd != 0 {
            return Err(PipelineError::InvalidPayload(format!(
                "hidden length {} is not a positive multiple of embedding_length {}",
                hidden.len(),
                n_embd
            )));
        }

        let n_tokens = hidden.len() / n_embd;
        let local_start = (range.start_layer - self.range.start_layer) as usize;
        let local_end = (range.end_layer - self.range.start_layer) as usize;

        self.ensure_session_slot(key);
        let tick = self.next_tick();
        let cfg = self.runtime.config();
        let msa = self.runtime.msa_config();
        let ctx = &self.runtime.weights().ctx;
        let session = self.sessions.get_mut(&key).unwrap();
        session.last_used_tick = tick;

        for local_idx in local_start..local_end {
            let layer = &self.layers[local_idx];
            let kv = &mut session.layers[local_idx];
            run_layer_in_place(
                ctx,
                cfg,
                &msa,
                layer,
                kv,
                hidden,
                n_tokens,
                seq_pos as usize,
                &mut self.scratch,
            )
            .map_err(|e| stage_err(range.stage_idx, e))?;
        }
        Ok(())
    }

    /// Execute final-stage `output_norm` + `lm_head` + greedy sampling (+ optional DSpark MTP)
    /// for an explicit `(session_id, slot_id)`.
    pub fn finalize_head_slot(
        &mut self,
        range: &PipelineStageRange,
        key: SessionSlotKey,
        seq_pos: u32,
        seq_len: u16,
        hidden: &[f32],
        return_logits: bool,
    ) -> Result<Option<StageHeadOutput>, PipelineError> {
        if !range.has_head {
            return Ok(None);
        }
        let Some(head) = &self.head else {
            return Err(PipelineError::StageExecution {
                stage_idx: range.stage_idx,
                message: "finalize_head requested on stage without loaded output head".into(),
            });
        };

        let n_embd = self.embedding_length();
        let n_tokens = seq_len as usize;
        if n_tokens == 0 || hidden.len() != n_tokens * n_embd {
            return Err(PipelineError::InvalidPayload(format!(
                "finalize_head hidden len {} != seq_len({}) * embedding_length({})",
                hidden.len(),
                n_tokens,
                n_embd
            )));
        }

        let eps = self.runtime.config().attention_layer_norm_rms_epsilon;
        let ctx = &self.runtime.weights().ctx;
        let vocab = head.vocab_size;

        let (sampled_token, logits, logits_dtype) = if return_logits {
            let mut all_logits = vec![0.0f32; n_tokens * vocab];
            for tok in 0..n_tokens {
                let h_in = &hidden[tok * n_embd..(tok + 1) * n_embd];
                rms_norm(h_in, &head.output_norm, eps, &mut self.scratch.post_norm_hidden);
                matvec_weight(
                    ctx,
                    head.output_id,
                    &self.scratch.post_norm_hidden,
                    &mut all_logits[tok * vocab..(tok + 1) * vocab],
                    &mut self.scratch.dequant_row,
                )
                .map_err(|e| stage_err(range.stage_idx, e))?;
            }
            let last_row = &all_logits[(n_tokens - 1) * vocab..n_tokens * vocab];
            (argmax_f32(last_row) as u32, all_logits, Some(ActivationDtype::F32))
        } else {
            let last_h = &hidden[(n_tokens - 1) * n_embd..n_tokens * n_embd];
            rms_norm(last_h, &head.output_norm, eps, &mut self.scratch.post_norm_hidden);
            matvec_weight(
                ctx,
                head.output_id,
                &self.scratch.post_norm_hidden,
                &mut self.scratch.logits_row[..vocab],
                &mut self.scratch.dequant_row,
            )
            .map_err(|e| stage_err(range.stage_idx, e))?;
            let tok = argmax_f32(&self.scratch.logits_row[..vocab]) as u32;
            (tok, Vec::new(), None)
        };

        let mut draft_tokens = Vec::new();
        if self.dspark_draft_len > 0 && self.mtp.is_some() {
            self.ensure_session_slot(key);
            let tick = self.next_tick();
            let cfg = self.runtime.config();
            let msa = self.runtime.msa_config();
            let ctx = &self.runtime.weights().ctx;
            let mtp = self.mtp.as_ref().unwrap();
            let session = self.sessions.get_mut(&key).unwrap();
            session.last_used_tick = tick;

            let start_pos = seq_pos as usize + n_tokens;
            for kv in &mut session.mtp_layers {
                kv.truncate_to(start_pos);
            }

            self.scratch.mtp_cur_hidden.copy_from_slice(&self.scratch.post_norm_hidden);
            let mut cur_token = sampled_token;
            draft_tokens.reserve(self.dspark_draft_len);
            for step in 0..self.dspark_draft_len {
                let next_tok = run_dspark_draft_step(
                    ctx,
                    cfg,
                    &msa,
                    mtp,
                    &mut session.mtp_layers,
                    cur_token,
                    start_pos + step,
                    &mut self.scratch,
                )
                .map_err(|e| stage_err(range.stage_idx, e))?;
                draft_tokens.push(next_tok);
                cur_token = next_tok;
                self.scratch
                    .mtp_cur_hidden
                    .copy_from_slice(&self.scratch.mtp_draft_hidden);
            }
            self.dspark_drafts_generated += draft_tokens.len() as u64;
        }

        Ok(Some(StageHeadOutput {
            vocab_size: vocab as u32,
            seq_len,
            logits_dtype,
            sampled_token,
            draft_tokens,
            logits,
        }))
    }

    /// Direct full single-node forward pass (`StageRole::Full`) for one `(session_id, slot_id)`.
    pub fn forward_tokens_slot(
        &mut self,
        key: SessionSlotKey,
        tokens: &[u32],
        seq_pos: u32,
        return_logits: bool,
    ) -> Result<StageHeadOutput, PipelineError> {
        if self.role != StageRole::Full {
            return Err(PipelineError::StageExecution {
                stage_idx: self.range.stage_idx,
                message: format!(
                    "forward_tokens_slot requires StageRole::Full, got {:?}",
                    self.role
                ),
            });
        }
        let seq_len = u16::try_from(tokens.len()).map_err(|_| {
            PipelineError::InvalidPayload("token batch exceeds u16::MAX".into())
        })?;
        let mut hidden = Vec::new();
        self.embed_tokens_into(tokens, &mut hidden)?;
        let range = self.range;
        self.forward_stage_slot(&range, key, seq_pos, &mut hidden)?;
        self.finalize_head_slot(&range, key, seq_pos, seq_len, &hidden, return_logits)?
            .ok_or_else(|| PipelineError::StageExecution {
                stage_idx: range.stage_idx,
                message: "Full stage did not produce StageHeadOutput".into(),
            })
    }

    fn next_tick(&mut self) -> u64 {
        self.access_tick = self.access_tick.wrapping_add(1);
        self.access_tick
    }

    fn ensure_session_slot(&mut self, key: SessionSlotKey) {
        if self.sessions.contains_key(&key) {
            return;
        }
        if let Some(limit) = self.max_sessions {
            while limit > 0 && self.sessions.len() >= limit {
                if let Some((&oldest_key, _)) =
                    self.sessions.iter().min_by_key(|(_, state)| state.last_used_tick)
                {
                    self.sessions.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        let tick = self.next_tick();
        let cfg = self.runtime.config();
        let msa = self.runtime.msa_config();
        let n_mtp = self.mtp.as_ref().map(|m| m.draft_layers.len()).unwrap_or(0);
        self.sessions.insert(
            key,
            SessionKvState::new(
                self.layers.len(),
                n_mtp,
                cfg.attention_head_count_kv as usize,
                cfg.attention_key_length as usize,
                cfg.attention_value_length as usize,
                msa.msa_block_size as usize,
                tick,
            ),
        );
    }
}

impl StageExecutor for MiniMaxStageExecutor {
    fn forward_stage(
        &mut self,
        range: &PipelineStageRange,
        session_id: u64,
        seq_pos: u32,
        hidden: &mut [f32],
    ) -> Result<(), PipelineError> {
        self.forward_stage_slot(range, SessionSlotKey::from_session(session_id), seq_pos, hidden)
    }

    fn embed_tokens(
        &mut self,
        tokens: &[u32],
        out_hidden: &mut Vec<f32>,
    ) -> Result<u16, PipelineError> {
        self.embed_tokens_into(tokens, out_hidden)
    }

    fn finalize_head(
        &mut self,
        range: &PipelineStageRange,
        session_id: u64,
        seq_pos: u32,
        seq_len: u16,
        hidden: &[f32],
        return_logits: bool,
    ) -> Result<Option<StageHeadOutput>, PipelineError> {
        self.finalize_head_slot(
            range,
            SessionSlotKey::from_session(session_id),
            seq_pos,
            seq_len,
            hidden,
            return_logits,
        )
    }

    fn reset_session(&mut self, session_id: u64) -> Result<(), PipelineError> {
        self.evict_session(session_id);
        Ok(())
    }

    fn stage_health(&self) -> Option<StageExecutorHealth> {
        Some(self.health())
    }
}

// ---------------------------------------------------------------------------
// Load-time tensor resolution & hot-path layer/MTP execution helpers
// ---------------------------------------------------------------------------

fn stage_err(stage_idx: u16, err: LlamaError) -> PipelineError {
    PipelineError::StageExecution {
        stage_idx,
        message: err.to_string(),
    }
}

fn track_ff_dims(ffn: &CachedFfn, max_ff_dim: &mut usize, max_gu_rows: &mut usize) {
    match ffn {
        CachedFfn::Dense(d) => {
            *max_ff_dim = (*max_ff_dim).max(d.ff_dim);
        }
        CachedFfn::Moe(m) => {
            match &m.experts {
                CachedMoeExperts::Merged { gu_rows, ff_dim, .. } => {
                    *max_ff_dim = (*max_ff_dim).max(*ff_dim);
                    *max_gu_rows = (*max_gu_rows).max(*gu_rows);
                }
                CachedMoeExperts::Split { ff_dim, .. } => {
                    *max_ff_dim = (*max_ff_dim).max(*ff_dim);
                }
            }
            if let Some(shared) = &m.shared {
                *max_ff_dim = (*max_ff_dim).max(shared.ffn.ff_dim);
            }
        }
    }
}

fn opt_vec_f32(
    weights: &crate::weights::LoadedGgufWeights,
    info: &Option<crate::gguf::GgufTensorInfo>,
) -> crate::Result<Option<Vec<f32>>> {
    match info {
        Some(t) => {
            let id = weights.require_tensor_id(&t.name)?;
            Ok(Some(read_vec_f32(&weights.ctx, id)?))
        }
        None => Ok(None),
    }
}

fn cache_dense_ffn(
    weights: &crate::weights::LoadedGgufWeights,
    gate_name: &str,
    up_name: &str,
    down_name: &str,
    gate_scale: &Option<crate::gguf::GgufTensorInfo>,
    up_scale: &Option<crate::gguf::GgufTensorInfo>,
    down_scale: &Option<crate::gguf::GgufTensorInfo>,
) -> crate::Result<CachedDenseFfn> {
    let wg = weights.require_tensor_id(gate_name)?;
    let wu = weights.require_tensor_id(up_name)?;
    let wd = weights.require_tensor_id(down_name)?;
    let ff_dim = weights
        .ctx
        .tensor(wg)
        .ok_or_else(|| LlamaError::format("invalid dense gate tensor"))?
        .ne[1] as usize;
    Ok(CachedDenseFfn {
        wg,
        wu,
        wd,
        ff_dim,
        gate_scale: opt_vec_f32(weights, gate_scale)?,
        up_scale: opt_vec_f32(weights, up_scale)?,
        down_scale: opt_vec_f32(weights, down_scale)?,
    })
}

fn cache_layer(
    weights: &crate::weights::LoadedGgufWeights,
    layer: &MiniMaxM3LayerTensors,
) -> crate::Result<CachedLayer> {
    let attn_norm = read_vec_f32(&weights.ctx, weights.require_tensor_id(&layer.attn_norm.name)?)?;
    let ffn_norm = read_vec_f32(&weights.ctx, weights.require_tensor_id(&layer.ffn_norm.name)?)?;
    let q_norm = opt_vec_f32(weights, &layer.attention.attn_q_norm)?;
    let k_norm = opt_vec_f32(weights, &layer.attention.attn_k_norm)?;
    let wq = weights.require_tensor_id(&layer.attention.wq.name)?;
    let wk = weights.require_tensor_id(&layer.attention.wk.name)?;
    let wv = weights.require_tensor_id(&layer.attention.wv.name)?;
    let wo = weights.require_tensor_id(&layer.attention.wo.name)?;
    let wq_scale = opt_vec_f32(weights, &layer.attention.scales.wq)?;
    let wk_scale = opt_vec_f32(weights, &layer.attention.scales.wk)?;
    let wv_scale = opt_vec_f32(weights, &layer.attention.scales.wv)?;
    let wo_scale = opt_vec_f32(weights, &layer.attention.scales.wo)?;

    let ffn = match &layer.ffn {
        MiniMaxM3FfnTensors::Dense(d) => CachedFfn::Dense(cache_dense_ffn(
            weights,
            &d.ffn_gate.name,
            &d.ffn_up.name,
            &d.ffn_down.name,
            &d.scales.ffn_gate,
            &d.scales.ffn_up,
            &d.scales.ffn_down,
        )?),
        MiniMaxM3FfnTensors::Moe(m) => {
            let router = weights.require_tensor_id(&m.ffn_gate_inp.name)?;
            let e_score_bias = opt_vec_f32(weights, &m.ffn_exp_probs_b)?;
            let experts = if let Some(merged) = &m.ffn_gate_up_exps {
                let gate_up = weights.require_tensor_id(&merged.name)?;
                let gu_rows = weights
                    .ctx
                    .tensor(gate_up)
                    .ok_or_else(|| LlamaError::format("invalid gate_up_exps tensor"))?
                    .ne[1] as usize;
                CachedMoeExperts::Merged {
                    gate_up,
                    gu_rows,
                    ff_dim: gu_rows / 2,
                }
            } else {
                let gate_name = &m
                    .ffn_gate_exps
                    .as_ref()
                    .ok_or_else(|| LlamaError::format("missing ffn_gate_exps"))?
                    .name;
                let up_name = &m
                    .ffn_up_exps
                    .as_ref()
                    .ok_or_else(|| LlamaError::format("missing ffn_up_exps"))?
                    .name;
                let gate = weights.require_tensor_id(gate_name)?;
                let up = weights.require_tensor_id(up_name)?;
                let ff_dim = weights
                    .ctx
                    .tensor(gate)
                    .ok_or_else(|| LlamaError::format("invalid ffn_gate_exps tensor"))?
                    .ne[1] as usize;
                CachedMoeExperts::Split { gate, up, ff_dim }
            };
            let down = weights.require_tensor_id(&m.ffn_down_exps.name)?;
            let shared = match &m.shared_expert {
                Some(s) => Some(CachedSharedExpert {
                    ffn: cache_dense_ffn(
                        weights,
                        &s.ffn_gate_shexp.name,
                        &s.ffn_up_shexp.name,
                        &s.ffn_down_shexp.name,
                        &s.scales.ffn_gate_shexp,
                        &s.scales.ffn_up_shexp,
                        &s.scales.ffn_down_shexp,
                    )?,
                    gate_inp: match &s.ffn_gate_inp_shexp {
                        Some(t) => Some(weights.require_tensor_id(&t.name)?),
                        None => None,
                    },
                }),
                None => None,
            };
            CachedFfn::Moe(CachedMoeFfn {
                router,
                e_score_bias,
                experts,
                down,
                shared,
            })
        }
    };

    Ok(CachedLayer {
        attn_norm,
        ffn_norm,
        q_norm,
        k_norm,
        wq,
        wk,
        wv,
        wo,
        wq_scale,
        wk_scale,
        wv_scale,
        wo_scale,
        ffn,
    })
}

fn cache_mtp(
    weights: &crate::weights::LoadedGgufWeights,
    tensors: &crate::minimax_m3::MiniMaxM3Tensors,
    mtp: &MiniMaxM3DsparkMtpTensors,
) -> crate::Result<Option<CachedMtp>> {
    let Some(embed_info) = mtp
        .embed_tokens
        .as_ref()
        .or(tensors.globals.token_embd.as_ref())
    else {
        // Untied head stage without dedicated `dspark.embed_tokens.weight`: head still
        // executes cleanly, with local DSpark drafting unavailable on this stage.
        return Ok(None);
    };
    let Some(embed_id) = weights.tensor_id(&embed_info.name) else {
        return Ok(None);
    };
    let enorm = read_vec_f32(&weights.ctx, weights.require_tensor_id(&mtp.enorm.name)?)?;
    let hnorm = read_vec_f32(&weights.ctx, weights.require_tensor_id(&mtp.hnorm.name)?)?;
    let eh_proj = weights.require_tensor_id(&mtp.eh_proj.name)?;
    let eh_proj_scale = opt_vec_f32(weights, &mtp.eh_proj_scale)?;
    let mut draft_layers = Vec::with_capacity(mtp.draft_layers.len());
    for layer in &mtp.draft_layers {
        draft_layers.push(cache_layer(weights, layer)?);
    }
    let head_norm_info = mtp
        .head_norm
        .as_ref()
        .or(tensors.globals.output_norm.as_ref())
        .ok_or_else(|| LlamaError::format("DSpark MTP missing head_norm"))?;
    let head_info = mtp
        .head
        .as_ref()
        .or(tensors.globals.output.as_ref())
        .ok_or_else(|| LlamaError::format("DSpark MTP missing head"))?;
    let head_norm = read_vec_f32(&weights.ctx, weights.require_tensor_id(&head_norm_info.name)?)?;
    let head_id = weights.require_tensor_id(&head_info.name)?;
    let draft_vocab = weights
        .ctx
        .tensor(head_id)
        .ok_or_else(|| LlamaError::format("invalid DSpark head tensor"))?
        .ne[1] as usize;
    let vocab_map = match &mtp.draft_vocab_map {
        Some(t) => {
            let id = weights.require_tensor_id(&t.name)?;
            let raw = read_vec_i32(&weights.ctx, id)?;
            let mut mapped = Vec::with_capacity(raw.len());
            for v in raw {
                let u = u32::try_from(v)
                    .map_err(|_| LlamaError::format("negative token id in dspark vocab_map"))?;
                mapped.push(u);
            }
            Some(mapped)
        }
        None => None,
    };

    Ok(Some(CachedMtp {
        embed_id,
        enorm,
        hnorm,
        eh_proj,
        eh_proj_scale,
        draft_layers,
        head_norm,
        head_id,
        draft_vocab,
        vocab_map,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_layer_in_place(
    ctx: &Context,
    cfg: &crate::model::MiniMaxM3Config,
    msa: &MsaConfig,
    layer: &CachedLayer,
    kv: &mut StageLayerKvCache,
    hidden: &mut [f32],
    n_tokens: usize,
    seq_pos: usize,
    scratch: &mut StageScratch,
) -> crate::Result<()> {
    let n_embd = cfg.embedding_length as usize;
    let n_head = cfg.attention_head_count as usize;
    let n_head_kv = cfg.attention_head_count_kv as usize;
    let head_dim_k = cfg.attention_key_length as usize;
    let head_dim_v = cfg.attention_value_length as usize;
    let eps = cfg.attention_layer_norm_rms_epsilon;

    for tok in 0..n_tokens {
        let pos = seq_pos + tok;
        let h_tok = &mut hidden[tok * n_embd..(tok + 1) * n_embd];

        // 1. Pre-attention RMSNorm + Q/K/V projections
        rms_norm(h_tok, &layer.attn_norm, eps, &mut scratch.x_norm);
        matvec_weight(ctx, layer.wq, &scratch.x_norm, &mut scratch.q, &mut scratch.dequant_row)?;
        matvec_weight(ctx, layer.wk, &scratch.x_norm, &mut scratch.k, &mut scratch.dequant_row)?;
        matvec_weight(ctx, layer.wv, &scratch.x_norm, &mut scratch.v, &mut scratch.dequant_row)?;
        if let Some(s) = &layer.wq_scale {
            apply_scale(&mut scratch.q, s);
        }
        if let Some(s) = &layer.wk_scale {
            apply_scale(&mut scratch.k, s);
        }
        if let Some(s) = &layer.wv_scale {
            apply_scale(&mut scratch.v, s);
        }

        // 2. Per-head QK-RMSNorm
        if let Some(qw) = &layer.q_norm {
            for h in 0..n_head {
                let slice = &mut scratch.q[h * head_dim_k..(h + 1) * head_dim_k];
                rms_norm_in_place(slice, qw, eps);
            }
        }
        if let Some(kw) = &layer.k_norm {
            for h in 0..n_head_kv {
                let slice = &mut scratch.k[h * head_dim_k..(h + 1) * head_dim_k];
                rms_norm_in_place(slice, kw, eps);
            }
        }

        // 3. Partial RoPE 0.5 + YaRN/NTK scaling
        apply_partial_rope_neox_in_place(&mut scratch.q, n_head, head_dim_k, pos, cfg);
        apply_partial_rope_neox_in_place(&mut scratch.k, n_head_kv, head_dim_k, pos, cfg);

        // 4. Write per-session KV cache + incremental block summary + MiniMax Sparse Attention
        kv.write_at(pos, &scratch.k, &scratch.v);
        msa_select_blocks_into(
            &scratch.q,
            &kv.k_summaries,
            n_head,
            n_head_kv,
            head_dim_k,
            kv.n_blocks(),
            pos,
            msa,
            &mut scratch.q_mean,
            &mut scratch.block_scored,
            &mut scratch.selected_blocks,
        );
        msa_attention_ref(
            &scratch.q,
            &kv.k,
            &kv.v,
            &scratch.selected_blocks,
            n_head,
            n_head_kv,
            head_dim_k,
            head_dim_v,
            kv.seq_len,
            pos,
            kv.block_size,
            &mut scratch.attn_ctx,
        );

        // 5. Output projection + residual
        matvec_weight(
            ctx,
            layer.wo,
            &scratch.attn_ctx,
            &mut scratch.attn_proj,
            &mut scratch.dequant_row,
        )?;
        if let Some(s) = &layer.wo_scale {
            apply_scale(&mut scratch.attn_proj, s);
        }
        for i in 0..n_embd {
            scratch.residual[i] = h_tok[i] + scratch.attn_proj[i];
        }

        // 6. Pre-FFN RMSNorm + Dense SwiGLU or Sigmoid-Bias MoE + residual
        rms_norm(&scratch.residual, &layer.ffn_norm, eps, &mut scratch.x_norm);
        match &layer.ffn {
            CachedFfn::Dense(dense) => {
                run_dense_ffn_into(
                    ctx,
                    dense,
                    &scratch.x_norm,
                    &mut scratch.dense_g,
                    &mut scratch.dense_u,
                    &mut scratch.ffn_out,
                    &mut scratch.dequant_row,
                )?;
            }
            CachedFfn::Moe(moe) => {
                run_moe_ffn_into(ctx, cfg, moe, scratch)?;
            }
        }
        for i in 0..n_embd {
            h_tok[i] = scratch.residual[i] + scratch.ffn_out[i];
        }
    }
    Ok(())
}

fn run_dense_ffn_into(
    ctx: &Context,
    dense: &CachedDenseFfn,
    x: &[f32],
    g_buf: &mut [f32],
    u_buf: &mut [f32],
    out: &mut [f32],
    dequant_row: &mut Vec<f32>,
) -> crate::Result<()> {
    let ff_dim = dense.ff_dim;
    let g = &mut g_buf[..ff_dim];
    let u = &mut u_buf[..ff_dim];
    matvec_weight(ctx, dense.wg, x, g, dequant_row)?;
    matvec_weight(ctx, dense.wu, x, u, dequant_row)?;
    if let Some(s) = &dense.gate_scale {
        apply_scale(g, s);
    }
    if let Some(s) = &dense.up_scale {
        apply_scale(u, s);
    }
    for i in 0..ff_dim {
        let silu = g[i] / (1.0 + (-g[i]).exp());
        g[i] = silu * u[i];
    }
    matvec_weight(ctx, dense.wd, g, out, dequant_row)?;
    if let Some(s) = &dense.down_scale {
        apply_scale(out, s);
    }
    Ok(())
}

fn run_moe_ffn_into(
    ctx: &Context,
    cfg: &crate::model::MiniMaxM3Config,
    moe: &CachedMoeFfn,
    scratch: &mut StageScratch,
) -> crate::Result<()> {
    let n_experts = cfg.expert_count as usize;
    let top_k = cfg.expert_used_count as usize;
    let n_embd = cfg.embedding_length as usize;

    matvec_weight(
        ctx,
        moe.router,
        &scratch.x_norm,
        &mut scratch.router_logits[..n_experts],
        &mut scratch.dequant_row,
    )?;

    route_sigmoid_bias_topk_into(
        &scratch.router_logits[..n_experts],
        moe.e_score_bias.as_deref(),
        top_k,
        cfg.expert_weights_norm,
        cfg.expert_weights_scale,
        &mut scratch.router_probs,
        &mut scratch.router_scored,
        &mut scratch.selected_ids,
        &mut scratch.selected_weights,
    );

    scratch.ffn_out.fill(0.0);
    match &moe.experts {
        CachedMoeExperts::Merged {
            gate_up,
            gu_rows,
            ff_dim,
        } => {
            let gu_rows = *gu_rows;
            let ff_dim = *ff_dim;
            for k_idx in 0..scratch.selected_ids.len() {
                let exp_idx = scratch.selected_ids[k_idx];
                let w = scratch.selected_weights[k_idx];
                matvec_expert_slice(
                    ctx,
                    *gate_up,
                    exp_idx,
                    &scratch.x_norm,
                    &mut scratch.moe_gu[..gu_rows],
                    &mut scratch.dequant_row,
                )?;
                for i in 0..ff_dim {
                    let g = scratch.moe_gu[i];
                    scratch.moe_g[i] = (g / (1.0 + (-g).exp())) * scratch.moe_gu[ff_dim + i];
                }
                matvec_expert_slice(
                    ctx,
                    moe.down,
                    exp_idx,
                    &scratch.moe_g[..ff_dim],
                    &mut scratch.exp_down[..n_embd],
                    &mut scratch.dequant_row,
                )?;
                for i in 0..n_embd {
                    scratch.ffn_out[i] += w * scratch.exp_down[i];
                }
            }
        }
        CachedMoeExperts::Split { gate, up, ff_dim } => {
            let ff_dim = *ff_dim;
            for k_idx in 0..scratch.selected_ids.len() {
                let exp_idx = scratch.selected_ids[k_idx];
                let w = scratch.selected_weights[k_idx];
                matvec_expert_slice(
                    ctx,
                    *gate,
                    exp_idx,
                    &scratch.x_norm,
                    &mut scratch.moe_g[..ff_dim],
                    &mut scratch.dequant_row,
                )?;
                matvec_expert_slice(
                    ctx,
                    *up,
                    exp_idx,
                    &scratch.x_norm,
                    &mut scratch.moe_u[..ff_dim],
                    &mut scratch.dequant_row,
                )?;
                for i in 0..ff_dim {
                    let g = scratch.moe_g[i];
                    scratch.moe_g[i] = (g / (1.0 + (-g).exp())) * scratch.moe_u[i];
                }
                matvec_expert_slice(
                    ctx,
                    moe.down,
                    exp_idx,
                    &scratch.moe_g[..ff_dim],
                    &mut scratch.exp_down[..n_embd],
                    &mut scratch.dequant_row,
                )?;
                for i in 0..n_embd {
                    scratch.ffn_out[i] += w * scratch.exp_down[i];
                }
            }
        }
    }

    if let Some(shared) = &moe.shared {
        run_dense_ffn_into(
            ctx,
            &shared.ffn,
            &scratch.x_norm,
            &mut scratch.dense_g,
            &mut scratch.dense_u,
            &mut scratch.shared_out[..n_embd],
            &mut scratch.dequant_row,
        )?;
        if let Some(gw) = shared.gate_inp {
            let mut g = [0.0f32; 1];
            matvec_weight(ctx, gw, &scratch.x_norm, &mut g, &mut scratch.dequant_row)?;
            let s = 1.0 / (1.0 + (-g[0]).exp());
            for v in &mut scratch.shared_out[..n_embd] {
                *v *= s;
            }
        }
        for i in 0..n_embd {
            scratch.ffn_out[i] += scratch.shared_out[i];
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_dspark_draft_step(
    ctx: &Context,
    cfg: &crate::model::MiniMaxM3Config,
    msa: &MsaConfig,
    mtp: &CachedMtp,
    mtp_layers_kv: &mut [StageLayerKvCache],
    input_token: u32,
    seq_pos: usize,
    scratch: &mut StageScratch,
) -> crate::Result<u32> {
    let n_embd = cfg.embedding_length as usize;
    let eps = cfg.attention_layer_norm_rms_epsilon;

    gather_single_row_into(ctx, mtp.embed_id, input_token, &mut scratch.mtp_tok_emb)?;
    rms_norm(
        &scratch.mtp_tok_emb,
        &mtp.enorm,
        eps,
        &mut scratch.mtp_concat[0..n_embd],
    );
    rms_norm(
        &scratch.mtp_cur_hidden,
        &mtp.hnorm,
        eps,
        &mut scratch.mtp_concat[n_embd..2 * n_embd],
    );

    matvec_weight(
        ctx,
        mtp.eh_proj,
        &scratch.mtp_concat,
        &mut scratch.mtp_hidden,
        &mut scratch.dequant_row,
    )?;
    if let Some(s) = &mtp.eh_proj_scale {
        apply_scale(&mut scratch.mtp_hidden, s);
    }

    // Move `mtp_hidden` into a local stack-split borrow? No, swap via `mtp_draft_hidden`
    // so `scratch` is cleanly borrowed inside `run_layer_in_place` with zero heap allocs!
    let mut layer_hidden = std::mem::take(&mut scratch.mtp_hidden);
    let run_res = (|| -> crate::Result<()> {
        for (d_idx, layer) in mtp.draft_layers.iter().enumerate() {
            run_layer_in_place(
                ctx,
                cfg,
                msa,
                layer,
                &mut mtp_layers_kv[d_idx],
                &mut layer_hidden,
                1,
                seq_pos,
                scratch,
            )?;
        }
        Ok(())
    })();
    scratch.mtp_hidden = layer_hidden;
    run_res?;

    rms_norm(
        &scratch.mtp_hidden,
        &mtp.head_norm,
        eps,
        &mut scratch.mtp_draft_hidden,
    );
    matvec_weight(
        ctx,
        mtp.head_id,
        &scratch.mtp_draft_hidden,
        &mut scratch.mtp_draft_logits[..mtp.draft_vocab],
        &mut scratch.dequant_row,
    )?;

    let raw_idx = argmax_f32(&scratch.mtp_draft_logits[..mtp.draft_vocab]);
    let token = if let Some(map) = &mtp.vocab_map {
        map.get(raw_idx)
            .copied()
            .ok_or_else(|| LlamaError::format("DSpark draft index out of vocab_map bounds"))?
    } else {
        raw_idx as u32
    };
    Ok(token)
}

#[allow(clippy::too_many_arguments)]
fn msa_select_blocks_into(
    q_heads: &[f32],
    k_summaries: &[f32],
    n_head: usize,
    n_head_kv: usize,
    head_dim: usize,
    n_blocks: usize,
    q_pos: usize,
    msa: &MsaConfig,
    q_mean: &mut [f32],
    scored: &mut Vec<(f32, usize)>,
    out_blocks: &mut [Vec<usize>],
) {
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

    for kvh in 0..n_head_kv {
        let chosen = &mut out_blocks[kvh];
        chosen.clear();
        if q_pos + 1 <= dense_thr || middle_count <= top_k {
            chosen.extend(0..n_valid);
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
        for v in q_mean.iter_mut() {
            *v *= inv_gqa;
        }

        scored.clear();
        for b in sink_end..local_start {
            let ks = &k_summaries[(b * n_head_kv + kvh) * head_dim..(b * n_head_kv + kvh + 1) * head_dim];
            let mut dot = 0.0f32;
            for d in 0..head_dim {
                dot += q_mean[d] * ks[d];
            }
            scored.push((dot * attn_scale, b));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        chosen.extend(0..sink_end);
        chosen.extend(scored.iter().take(top_k).map(|&(_, b)| b));
        chosen.extend(local_start..n_valid);
    }
}

#[allow(clippy::too_many_arguments)]
fn route_sigmoid_bias_topk_into(
    logits: &[f32],
    e_score_bias: Option<&[f32]>,
    top_k: usize,
    normalize: bool,
    weight_scale: f32,
    probs: &mut [f32],
    scored: &mut Vec<(f32, usize)>,
    ids: &mut Vec<usize>,
    weights: &mut Vec<f32>,
) {
    let n_experts = logits.len();
    let k = top_k.min(n_experts);
    scored.clear();
    for (e, &l) in logits.iter().enumerate() {
        let p = 1.0 / (1.0 + (-l).exp());
        probs[e] = p;
        let bias = e_score_bias.and_then(|b| b.get(e).copied()).unwrap_or(0.0);
        scored.push((p + bias, e));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ids.clear();
    weights.clear();
    for &(_, e) in scored.iter().take(k) {
        ids.push(e);
        weights.push(probs[e]);
    }
    if normalize && !weights.is_empty() {
        let sum: f32 = weights.iter().copied().sum();
        let denom = sum.max(ROUTER_NORM_EPS);
        for w in weights.iter_mut() {
            *w /= denom;
        }
    }
    if (weight_scale - 1.0).abs() > f32::EPSILON {
        for w in weights.iter_mut() {
            *w *= weight_scale;
        }
    }
}

fn ggml_row_bytes(ty: TensorType, n_cols: usize) -> crate::Result<usize> {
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

fn gather_rows_into(
    ctx: &Context,
    id: TensorId,
    token_ids: &[u32],
    out: &mut Vec<f32>,
) -> crate::Result<()> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("invalid embedding tensor id"))?;
    let n_cols = t.ne[0] as usize;
    let n_rows = t.ne[1] as usize;
    let off = t
        .data_offset
        .ok_or_else(|| LlamaError::format("embedding tensor missing data_offset"))?;
    let bytes = ctx.data_at(off, t.nbytes()).map_err(LlamaError::format)?;
    let row_bytes = ggml_row_bytes(t.desc.ty, n_cols)?;
    let total = token_ids.len() * n_cols;
    if out.len() != total {
        out.resize(total, 0.0);
    }
    for (i, &tok) in token_ids.iter().enumerate() {
        let row = tok as usize;
        if row >= n_rows {
            return Err(LlamaError::format(format!(
                "token id {} out of bounds (vocab {})",
                row, n_rows
            )));
        }
        dequantize_row_to_f32(
            t.desc.ty,
            &bytes[row * row_bytes..(row + 1) * row_bytes],
            n_cols,
            &mut out[i * n_cols..(i + 1) * n_cols],
        )?;
    }
    Ok(())
}

fn gather_single_row_into(
    ctx: &Context,
    id: TensorId,
    token_id: u32,
    out: &mut [f32],
) -> crate::Result<()> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("invalid embedding tensor id"))?;
    let n_cols = t.ne[0] as usize;
    let n_rows = t.ne[1] as usize;
    let row = token_id as usize;
    if row >= n_rows {
        return Err(LlamaError::format(format!(
            "token id {} out of bounds (vocab {})",
            row, n_rows
        )));
    }
    let off = t
        .data_offset
        .ok_or_else(|| LlamaError::format("embedding tensor missing data_offset"))?;
    let bytes = ctx.data_at(off, t.nbytes()).map_err(LlamaError::format)?;
    let row_bytes = ggml_row_bytes(t.desc.ty, n_cols)?;
    dequantize_row_to_f32(
        t.desc.ty,
        &bytes[row * row_bytes..(row + 1) * row_bytes],
        n_cols,
        &mut out[..n_cols],
    )
}

fn read_vec_f32(ctx: &Context, id: TensorId) -> crate::Result<Vec<f32>> {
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

fn read_vec_i32(ctx: &Context, id: TensorId) -> crate::Result<Vec<i32>> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("invalid i32 tensor id"))?;
    if t.desc.ty != TensorType::I32 {
        return Err(LlamaError::format(format!(
            "expected I32 tensor, got {}",
            t.desc.ty.name()
        )));
    }
    let off = t
        .data_offset
        .ok_or_else(|| LlamaError::format("i32 tensor missing data_offset"))?;
    let bytes = ctx.data_at(off, t.nbytes()).map_err(LlamaError::format)?;
    Ok(bytes
        .chunks_exact(4)
        .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
        .collect())
}

fn matvec_weight(
    ctx: &Context,
    id: TensorId,
    x: &[f32],
    out: &mut [f32],
    scratch: &mut Vec<f32>,
) -> crate::Result<()> {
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
) -> crate::Result<()> {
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
) -> crate::Result<()> {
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
    use crate::pipeline::planner::{plan_asymmetric_pp, ClusterNodeSpec, ModelLayerCostSpec};
    use crate::pipeline::scheduler::{
        MicroBatchScheduler, MicroBatchSchedulerConfig, TokenBatchRequest,
    };
    use crate::pipeline::transport::{InProcPipeBus, PipeChannel, PipeChannelConfig};
    use makepad_ai_loader::formats::gguf_write::{create, write_range, TensorSpec};
    use std::fs::OpenOptions;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "makepad-minimax-stage-{}-{}-{}",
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
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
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
    fn kv_u16(k: &str, v: u16) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Uint16(v),
        }
    }
    fn kv_u32(k: &str, v: u32) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Uint32(v),
        }
    }
    fn kv_u64(k: &str, v: u64) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Uint64(v),
        }
    }
    fn kv_f32(k: &str, v: f32) -> GgufKeyValue {
        GgufKeyValue {
            key: k.to_owned(),
            value: GgufValue::Float32(v),
        }
    }
    fn f32_bytes(xs: &[f32]) -> Vec<u8> {
        xs.iter().copied().flat_map(f32::to_le_bytes).collect()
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

    /// Build a 3-shard synthetic MiniMax-M3 GGUF (6L = 2 dense + 4 MoE 16+1 top_k=4,
    /// 8Q/2KV, head_dim=16, partial RoPE 0.5, QK-Norm, e-score bias, MSA, DSpark MTP).
    fn write_three_shard_minimax_fixture(dir: &Path, seed: u64) -> PathBuf {
        let n_layers = 6usize;
        let n_dense = 2usize;
        let d = 64usize;
        let n_head = 8usize;
        let n_head_kv = 2usize;
        let head_dim = 16usize;
        let rope_dim = 8usize;
        let q_out = n_head * head_dim;
        let kv_out = n_head_kv * head_dim;
        let ff_dense = 64usize;
        let ff_moe = 32usize;
        let n_experts = 16usize;
        let top_k = 4usize;
        let vocab = 48usize;

        let mut rng = Rng(seed);
        let ones = |n: usize| vec![1.0f32; n];
        let mut all: Vec<(String, Vec<u64>, TensorType, Vec<u8>)> = Vec::new();
        let mut push_f32 = |name: String, dims: Vec<u64>, vals: Vec<f32>| {
            all.push((name, dims, TensorType::F32, f32_bytes(&vals)));
        };

        let emb_vals = rng.vec(d * vocab, 0.25);
        push_f32("token_embd.weight".into(), vec![d as u64, vocab as u64], emb_vals.clone());
        push_f32("output_norm.weight".into(), vec![d as u64], ones(d));
        let out_vals = rng.vec(d * vocab, 0.18);
        push_f32("output.weight".into(), vec![d as u64, vocab as u64], out_vals);

        for l in 0..n_layers {
            let p = format!("blk.{l}");
            push_f32(format!("{p}.attn_norm.weight"), vec![d as u64], ones(d));
            push_f32(format!("{p}.ffn_norm.weight"), vec![d as u64], ones(d));
            push_f32(format!("{p}.attn_q.weight"), vec![d as u64, q_out as u64], rng.vec(d * q_out, 0.12));
            push_f32(format!("{p}.attn_k.weight"), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
            push_f32(format!("{p}.attn_v.weight"), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
            push_f32(format!("{p}.attn_output.weight"), vec![q_out as u64, d as u64], rng.vec(q_out * d, 0.12));
            push_f32(format!("{p}.attn_q_norm.weight"), vec![head_dim as u64], ones(head_dim));
            push_f32(format!("{p}.attn_k_norm.weight"), vec![head_dim as u64], ones(head_dim));

            if l < n_dense {
                push_f32(format!("{p}.ffn_gate.weight"), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
                push_f32(format!("{p}.ffn_up.weight"), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
                push_f32(format!("{p}.ffn_down.weight"), vec![ff_dense as u64, d as u64], rng.vec(ff_dense * d, 0.12));
            } else {
                push_f32(format!("{p}.ffn_gate_inp.weight"), vec![d as u64, n_experts as u64], rng.vec(d * n_experts, 0.2));
                push_f32(format!("{p}.exp_probs_b.bias"), vec![n_experts as u64], rng.vec(n_experts, 0.05));
                push_f32(
                    format!("{p}.ffn_gate_exps.weight"),
                    vec![d as u64, ff_moe as u64, n_experts as u64],
                    rng.vec(d * ff_moe * n_experts, 0.1),
                );
                push_f32(
                    format!("{p}.ffn_up_exps.weight"),
                    vec![d as u64, ff_moe as u64, n_experts as u64],
                    rng.vec(d * ff_moe * n_experts, 0.1),
                );
                push_f32(
                    format!("{p}.ffn_down_exps.weight"),
                    vec![ff_moe as u64, d as u64, n_experts as u64],
                    rng.vec(ff_moe * d * n_experts, 0.1),
                );
                push_f32(format!("{p}.ffn_gate_shexp.weight"), vec![d as u64, ff_moe as u64], rng.vec(d * ff_moe, 0.1));
                push_f32(format!("{p}.ffn_up_shexp.weight"), vec![d as u64, ff_moe as u64], rng.vec(d * ff_moe, 0.1));
                push_f32(format!("{p}.ffn_down_shexp.weight"), vec![ff_moe as u64, d as u64], rng.vec(ff_moe * d, 0.1));
            }
        }

        // DSpark MTP with dedicated `dspark.embed_tokens.weight` so Stage Last can draft standalone.
        push_f32("dspark.embed_tokens.weight".into(), vec![d as u64, vocab as u64], emb_vals);
        push_f32("dspark.enorm.weight".into(), vec![d as u64], ones(d));
        push_f32("dspark.hnorm.weight".into(), vec![d as u64], ones(d));
        push_f32("dspark.eh_proj.weight".into(), vec![(2 * d) as u64, d as u64], rng.vec(2 * d * d, 0.1));
        push_f32("dspark.blk.0.attn_norm.weight".into(), vec![d as u64], ones(d));
        push_f32("dspark.blk.0.ffn_norm.weight".into(), vec![d as u64], ones(d));
        push_f32("dspark.blk.0.attn_q.weight".into(), vec![d as u64, q_out as u64], rng.vec(d * q_out, 0.12));
        push_f32("dspark.blk.0.attn_k.weight".into(), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
        push_f32("dspark.blk.0.attn_v.weight".into(), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
        push_f32("dspark.blk.0.attn_output.weight".into(), vec![q_out as u64, d as u64], rng.vec(q_out * d, 0.12));
        push_f32("dspark.blk.0.attn_q_norm.weight".into(), vec![head_dim as u64], ones(head_dim));
        push_f32("dspark.blk.0.attn_k_norm.weight".into(), vec![head_dim as u64], ones(head_dim));
        push_f32("dspark.blk.0.ffn_gate.weight".into(), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
        push_f32("dspark.blk.0.ffn_up.weight".into(), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
        push_f32("dspark.blk.0.ffn_down.weight".into(), vec![ff_dense as u64, d as u64], rng.vec(ff_dense * d, 0.12));
        push_f32("dspark.head_norm.weight".into(), vec![d as u64], ones(d));
        push_f32("dspark.head.weight".into(), vec![d as u64, vocab as u64], rng.vec(d * vocab, 0.15));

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

        let arch = "minimax_m3";
        let mut kv0 = vec![
            kv_str("general.architecture", arch),
            kv_u32(&format!("{arch}.block_count"), n_layers as u32),
            kv_u32(&format!("{arch}.leading_dense_block_count"), n_dense as u32),
            kv_u32(&format!("{arch}.context_length"), 4096),
            kv_u32(&format!("{arch}.embedding_length"), d as u32),
            kv_u32(&format!("{arch}.feed_forward_length"), ff_dense as u32),
            kv_u32(&format!("{arch}.attention.head_count"), n_head as u32),
            kv_u32(&format!("{arch}.attention.head_count_kv"), n_head_kv as u32),
            kv_u32(&format!("{arch}.attention.key_length"), head_dim as u32),
            kv_u32(&format!("{arch}.attention.value_length"), head_dim as u32),
            kv_u32(&format!("{arch}.rope.dimension_count"), rope_dim as u32),
            kv_f32(&format!("{arch}.rope.freq_base"), 10_000_000.0),
            kv_f32(&format!("{arch}.attention.layer_norm_rms_epsilon"), 1e-6),
            kv_u32(&format!("{arch}.expert_count"), n_experts as u32),
            kv_u32(&format!("{arch}.expert_used_count"), top_k as u32),
            kv_u32(&format!("{arch}.expert_shared_count"), 1),
            kv_u32(&format!("{arch}.expert_feed_forward_length"), ff_moe as u32),
            kv_u32(&format!("{arch}.expert_shared_feed_forward_length"), ff_moe as u32),
            kv_u32(&format!("{arch}.msa.block_size"), 4),
            kv_u32(&format!("{arch}.msa.top_k_blocks"), 2),
            kv_u32(&format!("{arch}.msa.local_window"), 8),
            kv_u32(&format!("{arch}.msa.sink_blocks"), 1),
            kv_u32(&format!("{arch}.msa.dense_threshold"), 16),
            kv_u32(&format!("{arch}.nextn_predict_layers"), 1),
            kv_u32(&format!("{arch}.dspark.draft_layers"), 1),
            kv_u32(&format!("{arch}.dspark.vocab_size"), 0),
            kv_u16("split.no", 0),
            kv_u16("split.count", 3),
            kv_u64("split.tensors.count", total_tensors),
        ];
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
        let p0 = dir.join("minimax-stage-00001-of-00003.gguf");
        let p1 = dir.join("minimax-stage-00002-of-00003.gguf");
        let p2 = dir.join("minimax-stage-00003-of-00003.gguf");
        write_gguf_file(&p0, &kv0, &s0);
        write_gguf_file(&p1, &kv1, &s1);
        write_gguf_file(&p2, &kv2, &s2);
        let _ = &mut kv0;
        p0
    }

    #[test]
    fn all_four_stage_roles_match_full_runtime_and_skip_non_local_weights() {
        let dir = TempDir::new("roles");
        let shard0 = write_three_shard_minimax_fixture(&dir.0, 0x2026_1213_0008_0001);
        let model = LlamaModel::load(&shard0).unwrap();

        let mut oracle = MiniMaxM3Runtime::load_full(&model, true).unwrap();

        let full_range = PipelineStageRange {
            stage_idx: 0,
            total_stages: 1,
            start_layer: 0,
            end_layer: 6,
            has_embed: true,
            has_head: true,
        };
        let r0 = PipelineStageRange {
            stage_idx: 0,
            total_stages: 3,
            start_layer: 0,
            end_layer: 2,
            has_embed: true,
            has_head: false,
        };
        let r1 = PipelineStageRange {
            stage_idx: 1,
            total_stages: 3,
            start_layer: 2,
            end_layer: 4,
            has_embed: false,
            has_head: false,
        };
        let r2 = PipelineStageRange {
            stage_idx: 2,
            total_stages: 3,
            start_layer: 4,
            end_layer: 6,
            has_embed: false,
            has_head: true,
        };

        let mut full_exec = MiniMaxStageExecutor::load(
            &model,
            MiniMaxStageConfig::new(full_range).with_dspark_draft_len(2),
        )
        .unwrap();
        let mut s0 = MiniMaxStageExecutor::load(&model, MiniMaxStageConfig::new(r0)).unwrap();
        let mut s1 = MiniMaxStageExecutor::load(&model, MiniMaxStageConfig::new(r1)).unwrap();
        let mut s2 = MiniMaxStageExecutor::load(
            &model,
            MiniMaxStageConfig::new(r2).with_dspark_draft_len(2),
        )
        .unwrap();

        assert_eq!(full_exec.role(), StageRole::Full);
        assert_eq!(s0.role(), StageRole::First);
        assert_eq!(s1.role(), StageRole::Middle);
        assert_eq!(s2.role(), StageRole::Last);
        assert!(s2.can_draft_mtp());

        // Zero bytes loaded for skipped layers across all 3 split stages.
        assert_eq!(
            s0.loaded_weight_bytes() + s1.loaded_weight_bytes() + s2.loaded_weight_bytes(),
            oracle.loaded_weight_bytes()
        );
        assert!(s0.has_tensor("token_embd.weight") && !s0.has_tensor("blk.2.attn_q.weight"));
        assert!(!s1.has_tensor("token_embd.weight") && !s1.has_tensor("output.weight"));
        assert!(s2.has_tensor("output.weight") && !s2.has_tensor("blk.3.attn_q.weight"));
        assert_eq!(s0.runtime().weights().ctx.ro_regions().len(), 1);
        assert_eq!(s1.runtime().weights().ctx.ro_regions().len(), 1);
        assert_eq!(s2.runtime().weights().ctx.ro_regions().len(), 1);

        // Prefill + 4 autoregressive decode steps -> bit-exact match vs MiniMaxM3Runtime::load_full!
        let prompt = vec![4u32, 19, 31];
        let mut cur_tokens = prompt;
        let mut pos = 0u32;
        for step in 0..5usize {
            let oracle_out = oracle.forward_tokens(&cur_tokens, pos as usize).unwrap();
            let full_out = full_exec
                .forward_tokens_slot(SessionSlotKey::from_session(1), &cur_tokens, pos, true)
                .unwrap();

            let mut hidden = Vec::new();
            s0.embed_tokens(&cur_tokens, &mut hidden).unwrap();
            s0.forward_stage(&r0, 1, pos, &mut hidden).unwrap();
            s1.forward_stage(&r1, 1, pos, &mut hidden).unwrap();
            s2.forward_stage(&r2, 1, pos, &mut hidden).unwrap();
            let split_out = s2
                .finalize_head(&r2, 1, pos, cur_tokens.len() as u16, &hidden, true)
                .unwrap()
                .expect("StageRole::Last emits head output");

            assert_eq!(full_out.logits, oracle_out.logits, "Full stage diverged at step {step}");
            assert_eq!(split_out.logits, oracle_out.logits, "3-stage split diverged at step {step}");
            assert_eq!(split_out.sampled_token, full_out.sampled_token);
            assert_eq!(split_out.draft_tokens.len(), 2);
            assert_eq!(split_out.draft_tokens, full_out.draft_tokens);

            pos += cur_tokens.len() as u32;
            cur_tokens = vec![split_out.sampled_token];
        }
        assert_eq!(s2.dspark_drafts_generated(), 10);
    }

    #[test]
    fn multi_slot_kv_isolation_eviction_and_single_stage_scheduler() {
        let dir = TempDir::new("slots");
        let shard0 = write_three_shard_minimax_fixture(&dir.0, 0x2026_1213_0008_0002);
        let model = LlamaModel::load(&shard0).unwrap();

        let bus = InProcPipeBus::new();
        let addr0 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9600);
        let plan = plan_asymmetric_pp(
            &[ClusterNodeSpec::new("solo", addr0, 96.0, 4.0, 2.0)],
            &ModelLayerCostSpec::uniform(6, 1.0, 1.0, 2.0),
        )
        .unwrap();
        let mut exec = MiniMaxStageExecutor::from_assignment(&model, &plan[0], true).unwrap();
        let mut oracle_a = MiniMaxM3Runtime::load_full(&model, false).unwrap();
        let mut oracle_b = MiniMaxM3Runtime::load_full(&model, false).unwrap();

        let tr0 = bus.register(addr0).unwrap();
        let mut sched = MicroBatchScheduler::new(
            plan,
            PipeChannel::new(tr0, PipeChannelConfig::default()),
            MicroBatchSchedulerConfig::default(),
        )
        .unwrap();

        // Interleave two sessions through run_tokens_step on single-node Full stage.
        let reqs_prefill = vec![
            TokenBatchRequest::new(10, 0, vec![2, 11, 25], true),
            TokenBatchRequest::new(20, 0, vec![7, 33], true),
        ];
        let (outs_prefill, _) = sched.run_tokens_step(&mut exec, &reqs_prefill).unwrap();
        let ref_a0 = oracle_a.forward_tokens(&[2, 11, 25], 0).unwrap();
        let ref_b0 = oracle_b.forward_tokens(&[7, 33], 0).unwrap();
        assert_eq!(outs_prefill[0].logits, ref_a0.logits);
        assert_eq!(outs_prefill[1].logits, ref_b0.logits);
        assert_eq!(exec.active_session_count(), 2);

        // Decode step for both interleaved sessions.
        let tok_a = outs_prefill[0].sampled_token;
        let tok_b = outs_prefill[1].sampled_token;
        let reqs_dec = vec![
            TokenBatchRequest::new(10, 3, vec![tok_a], true),
            TokenBatchRequest::new(20, 2, vec![tok_b], true),
        ];
        let (outs_dec, _) = sched.run_tokens_step(&mut exec, &reqs_dec).unwrap();
        let ref_a1 = oracle_a.forward_tokens(&[tok_a], 3).unwrap();
        let ref_b1 = oracle_b.forward_tokens(&[tok_b], 2).unwrap();
        assert_eq!(outs_dec[0].logits, ref_a1.logits);
        assert_eq!(outs_dec[1].logits, ref_b1.logits);

        // Reset session 10 -> evicts ONLY session 10 while session 20 remains intact!
        sched.reset_session(&mut exec, 10).unwrap();
        assert_eq!(exec.active_session_count(), 1);
        assert_eq!(exec.session_kv_len(SessionSlotKey::from_session(10)), 0);
        assert_eq!(exec.session_kv_len(SessionSlotKey::from_session(20)), 3);

        // Replay session 10 from pos 0 matches ref_a0 bit-identically; session 20 advances cleanly.
        let tok_b2 = outs_dec[1].sampled_token;
        let (outs_after, _) = sched
            .run_tokens_step(
                &mut exec,
                &[
                    TokenBatchRequest::new(10, 0, vec![2, 11, 25], true),
                    TokenBatchRequest::new(20, 3, vec![tok_b2], true),
                ],
            )
            .unwrap();
        let ref_b2 = oracle_b.forward_tokens(&[tok_b2], 3).unwrap();
        assert_eq!(outs_after[0].logits, ref_a0.logits);
        assert_eq!(outs_after[1].logits, ref_b2.logits);
    }
}
