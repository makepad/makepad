//! `StageExecutor` seam and micro-batched pipeline scheduler (`MicroBatchScheduler`)
//! orchestrating `M` concurrent decode/prefill micro-batches across `S` asymmetric stages.

use crate::pipeline::fp8::{
    encoded_activation_bytes, pack_activations_with_stats_into, unpack_activations_into,
    ActivationDtype, Fp8ScaleStats, DEFAULT_FP8_GROUP_SIZE,
};
use crate::pipeline::planner::{ModelLayerCostSpec, PipelineStageRange, StageAssignment};
use crate::pipeline::protocol::{
    fp8_group_size_to_flag_bits, MkpPipeHeader, MsgKind, StageConfigPayload, StageHeadOutput,
    CedKvDeltaPayload, SidebandKind, TokenPrefetchPayload, FLAG_MHC_4STREAM, FLAG_RETURN_LOGITS,
};
use crate::pipeline::transport::{PipeChannel, PipeTransport, SendReceipt};
use crate::pipeline::PipelineError;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Runtime health snapshot exposed by concrete [`StageExecutor`] implementations
/// (e.g. `MiniMaxStageExecutor`) for worker telemetry without touching private host info.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageExecutorHealth {
    pub loaded_weight_bytes: u64,
    pub skipped_weight_bytes: u64,
    pub loaded_tensor_count: u64,
    pub skipped_tensor_count: u64,
    pub active_sessions: u64,
    pub has_dspark_mtp: bool,
    pub dspark_drafts_generated: u64,
    pub embedding_length: u32,
    pub vocab_size: u32,
}

/// Execution interface implemented by a concrete model runner (e.g., `MiniMax-M3`)
/// to process one contiguous layer range `[start_layer, end_layer)`.
pub trait StageExecutor: Send {
    /// Queue host lookups before upstream computation begins on a CED step.
    fn prefetch_token(&mut self, _token: TokenPrefetchPayload) -> Result<(), PipelineError> {
        Err(PipelineError::InvalidModelSpec("executor cannot prefetch host rows".into()))
    }

    /// Consume the compact cache update produced by the decoder-entry stage.
    fn take_ced_kv_delta(&mut self) -> Result<CedKvDeltaPayload, PipelineError> {
        Err(PipelineError::InvalidModelSpec("executor has no CED cache delta".into()))
    }

    fn forward_stage(
        &mut self,
        range: &PipelineStageRange,
        session_id: u64,
        seq_pos: u32,
        hidden: &mut [f32],
    ) -> Result<(), PipelineError>;

    /// Look up token embeddings for `tokens` into `out_hidden` on an embed-owning stage
    /// (`range.has_embed == true`). Returns the model's `embedding_length` (`hidden_dim`).
    fn embed_tokens(
        &mut self,
        _tokens: &[u32],
        _out_hidden: &mut Vec<f32>,
    ) -> Result<u16, PipelineError> {
        Err(PipelineError::StageExecution {
            stage_idx: 0,
            message: "stage executor does not implement embed_tokens".into(),
        })
    }

    /// Execute final-stage `output_norm` -> `lm_head` -> greedy sampling (+ optional
    /// DSpark MTP draft) on a head-owning stage (`range.has_head == true`).
    ///
    /// Returning `Ok(None)` preserves the raw hidden-state return path used by
    /// synthetic hidden-only executors.
    fn finalize_head(
        &mut self,
        _range: &PipelineStageRange,
        _session_id: u64,
        _seq_pos: u32,
        _seq_len: u16,
        _hidden: &[f32],
        _return_logits: bool,
    ) -> Result<Option<StageHeadOutput>, PipelineError> {
        Ok(None)
    }

    /// Reset per-session KV/recurrent state when a `ResetSession` frame arrives.
    fn reset_session(&mut self, _session_id: u64) -> Result<(), PipelineError> {
        Ok(())
    }

    /// Optional live weight/session health snapshot reported to worker telemetry.
    fn stage_health(&self) -> Option<StageExecutorHealth> {
        None
    }
}

impl<T: PipeTransport> PipeChannel<T> {
    /// Send only the projected KV and index data along the decoder route.
    /// The route identifies the next hop and the corresponding token range.
    pub fn send_ced_kv_delta(
        &mut self,
        dst: std::net::SocketAddr,
        route: &MkpPipeHeader,
        delta: &CedKvDeltaPayload,
    ) -> Result<SendReceipt, PipelineError> {
        if route.seq_len != delta.token_count || route.seq_len == 0
            || route.seq_pos.checked_add(u32::from(route.seq_len) - 1).is_none()
        {
            return Err(PipelineError::InvalidPayload("CED token range mismatch".into()));
        }
        let header = MkpPipeHeader::new(
            SidebandKind::CedKvDelta, route.dtype, 0, route.session_id, route.step_id,
            route.micro_batch_id, route.stage_idx, route.seq_pos, route.seq_len, 0,
        );
        self.send_message(dst, header, &delta.encode()?)
    }
}

/// Token-level request submitted to [`MicroBatchScheduler::run_tokens_step`].
#[derive(Clone, Debug)]
pub struct TokenBatchRequest {
    pub session_id: u64,
    pub seq_pos: u32,
    pub tokens: Vec<u32>,
    /// When true, request full `[seq_len * vocab_size]` logits from the final stage;
    /// when false, return only the compact sampled token + optional DSpark draft tokens.
    pub return_logits: bool,
}

impl TokenBatchRequest {
    pub fn new(
        session_id: u64,
        seq_pos: u32,
        tokens: Vec<u32>,
        return_logits: bool,
    ) -> Self {
        Self {
            session_id,
            seq_pos,
            tokens,
            return_logits,
        }
    }
}

/// One in-flight activation item submitted to [`MicroBatchScheduler::run_step`].
#[derive(Clone, Debug)]
pub struct MicroBatchItem {
    pub session_id: u64,
    pub seq_pos: u32,
    pub seq_len: u16,
    pub hidden_dim: u16,
    pub hidden: Vec<f32>,
    /// Propagated as [`FLAG_RETURN_LOGITS`] to the head-owning stage.
    pub return_logits: bool,
    /// Populated when a head-owning stage emits a structured [`StageHeadOutput`].
    pub head_output: Option<StageHeadOutput>,
}

impl MicroBatchItem {
    pub fn new(session_id: u64, seq_pos: u32, seq_len: u16, hidden_dim: u16, hidden: Vec<f32>) -> Self {
        Self {
            session_id,
            seq_pos,
            seq_len,
            hidden_dim,
            hidden,
            return_logits: false,
            head_output: None,
        }
    }

    pub fn with_return_logits(mut self, return_logits: bool) -> Self {
        self.return_logits = return_logits;
        self
    }

    pub fn elem_count(&self) -> usize {
        (self.seq_len as usize) * (self.hidden_dim as usize)
    }
}

/// Configuration for [`MicroBatchScheduler`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MicroBatchSchedulerConfig {
    /// Number of concurrent micro-batches kept in flight across pipeline stages (`>= 1`).
    pub micro_batch_count: usize,
    /// Wire precision used between stages (`Fp8E4M3` for 2.5 GbE, `F32` for bit-exact parity).
    pub wire_dtype: ActivationDtype,
    /// FP8 block scaling group size (`32`, `64`, `128`, or `256`).
    pub fp8_group_size: usize,
    /// End-to-end timeout for a single pipeline step.
    pub step_timeout: Duration,
}

impl Default for MicroBatchSchedulerConfig {
    fn default() -> Self {
        Self {
            micro_batch_count: 1,
            wire_dtype: ActivationDtype::Fp8E4M3,
            fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
            step_timeout: Duration::from_secs(5),
        }
    }
}

/// Per-step latency and throughput snapshot returned by [`MicroBatchScheduler::run_step`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepTelemetry {
    pub step_id: u32,
    pub micro_batches: usize,
    pub tokens: u64,
    pub wall_us: u64,
    pub stage0_compute_us: u64,
    pub wire_hop_us: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub retransmits: u32,
}

impl StepTelemetry {
    pub fn aggregate_tok_per_sec(&self) -> f64 {
        if self.wall_us == 0 {
            0.0
        } else {
            (self.tokens as f64) * 1_000_000.0 / (self.wall_us as f64)
        }
    }
}

/// Cumulative pipeline latency and throughput telemetry tracked across steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineTelemetry {
    pub total_steps: u64,
    pub total_micro_batches: u64,
    pub total_tokens: u64,
    pub total_hops: u64,
    pub stage0_compute_us_total: u64,
    pub wire_hop_us_total: u64,
    pub pipeline_wall_us_total: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub retransmits: u64,
}

impl PipelineTelemetry {
    pub fn avg_hop_wire_us(&self) -> f64 {
        if self.total_hops == 0 {
            0.0
        } else {
            self.wire_hop_us_total as f64 / self.total_hops as f64
        }
    }

    pub fn avg_stage0_compute_us(&self) -> f64 {
        if self.total_micro_batches == 0 {
            0.0
        } else {
            self.stage0_compute_us_total as f64 / self.total_micro_batches as f64
        }
    }

    pub fn aggregate_tok_per_sec(&self) -> f64 {
        if self.pipeline_wall_us_total == 0 {
            0.0
        } else {
            (self.total_tokens as f64) * 1_000_000.0 / (self.pipeline_wall_us_total as f64)
        }
    }
}

struct CedRoute {
    hidden_dim: u16,
    prefetch_stages: Vec<usize>,
    local_bridge: bool,
}

/// Coordinator-side pipeline scheduler executing stage 0 locally and streaming
/// up to `micro_batch_count` concurrent micro-batches through stages `1..S`.
pub struct MicroBatchScheduler<T: PipeTransport> {
    assignments: Vec<StageAssignment>,
    channel: PipeChannel<T>,
    config: MicroBatchSchedulerConfig,
    next_step_id: u32,
    telemetry: PipelineTelemetry,
    fp8_scale_stats: Fp8ScaleStats,
    tx_payload_buf: Vec<u8>,
    ced: Option<CedRoute>,
}

impl<T: PipeTransport> MicroBatchScheduler<T> {
    pub fn new(
        assignments: Vec<StageAssignment>,
        channel: PipeChannel<T>,
        config: MicroBatchSchedulerConfig,
    ) -> Result<Self, PipelineError> {
        if assignments.is_empty() {
            return Err(PipelineError::InvalidCluster(
                "pipeline scheduler requires at least one stage assignment".into(),
            ));
        }
        if config.micro_batch_count == 0 {
            return Err(PipelineError::InvalidPayload(
                "micro_batch_count must be >= 1".into(),
            ));
        }
        for (idx, a) in assignments.iter().enumerate() {
            if a.range.stage_idx as usize != idx
                || a.range.total_stages as usize != assignments.len()
            {
                return Err(PipelineError::InvalidCluster(format!(
                    "stage assignment {} has inconsistent range {:?}",
                    idx, a.range
                )));
            }
        }
        Ok(Self {
            assignments,
            channel,
            config,
            next_step_id: 1,
            telemetry: PipelineTelemetry::default(),
            fp8_scale_stats: Fp8ScaleStats::default(),
            tx_payload_buf: Vec::new(),
            ced: None,
        })
    }

    /// Opt in only when all workers understand CED. Derive the prefetch
    /// recipients from the planned ranges, independent of node order.
    pub fn enable_ced(&mut self, model: &ModelLayerCostSpec, d_model: u16) -> Result<(), PipelineError> {
        let hidden_dim = d_model.checked_mul(4).filter(|&d| d != 0)
            .ok_or_else(|| PipelineError::InvalidModelSpec("invalid mHC width".into()))?;
        let bridge = model.decoder_start_layer.and_then(|layer| {
            self.assignments.iter().position(|a| {
                a.range.start_layer < layer && a.range.contains_layer(layer)
            })
        }).ok_or_else(|| PipelineError::InvalidModelSpec("missing local CED bridge".into()))?;
        let mut prefetch_stages = Vec::new();
        for table in &model.host_tables {
            let stage = self.assignments.iter().position(|a| a.range.contains_layer(table.layer))
                .ok_or_else(|| PipelineError::InvalidModelSpec("missing host table stage".into()))?;
            if !prefetch_stages.contains(&stage) {
                prefetch_stages.push(stage);
            }
        }
        self.ced = Some(CedRoute { hidden_dim, prefetch_stages, local_bridge: bridge == 0 });
        Ok(())
    }

    pub fn assignments(&self) -> &[StageAssignment] {
        &self.assignments
    }

    pub fn config(&self) -> MicroBatchSchedulerConfig {
        self.config
    }

    pub fn set_wire_dtype(&mut self, dtype: ActivationDtype) {
        self.config.wire_dtype = dtype;
    }

    pub fn set_micro_batch_count(&mut self, count: usize) -> Result<(), PipelineError> {
        if count == 0 {
            return Err(PipelineError::InvalidPayload(
                "micro_batch_count must be >= 1".into(),
            ));
        }
        self.config.micro_batch_count = count;
        Ok(())
    }

    pub fn telemetry(&self) -> PipelineTelemetry {
        self.telemetry
    }

    pub fn fp8_scale_stats(&self) -> Fp8ScaleStats {
        self.fp8_scale_stats
    }

    pub fn channel(&self) -> &PipeChannel<T> {
        &self.channel
    }

    /// Broadcast `MsgKind::StageConfig` to remote workers `1..S` so each worker
    /// learns its layer slice, wire format, next hop, and return address.
    pub fn configure_workers(&mut self) -> Result<(), PipelineError> {
        let return_addr = Some(self.channel.local_addr());
        let mtu = self.channel.config().mtu_payload.min(u16::MAX as usize) as u16;
        let step_id = self.next_step_id;
        self.next_step_id = self.next_step_id.wrapping_add(1).max(1);

        for idx in 1..self.assignments.len() {
            let a = &self.assignments[idx];
            let next_stage_addr = self.assignments.get(idx + 1).map(|next| next.addr);
            let cfg = StageConfigPayload {
                range: a.range,
                wire_dtype: self.config.wire_dtype,
                fp8_group_size: self.config.fp8_group_size as u16,
                mtu_payload: mtu,
                next_stage_addr,
                return_addr,
            };
            let payload = cfg.encode();
            let hdr = MkpPipeHeader::new(
                MsgKind::StageConfig,
                self.config.wire_dtype,
                fp8_group_size_to_flag_bits(self.config.fp8_group_size),
                0,
                step_id,
                0,
                a.range.stage_idx,
                0,
                0,
                0,
            );
            self.channel.send_message(a.addr, hdr, &payload)?;
        }
        Ok(())
    }

    /// Reset per-session state locally on stage 0 and on all remote stages `1..S`.
    pub fn reset_session(
        &mut self,
        stage0_exec: &mut impl StageExecutor,
        session_id: u64,
    ) -> Result<(), PipelineError> {
        stage0_exec.reset_session(session_id)?;
        let step_id = self.next_step_id;
        self.next_step_id = self.next_step_id.wrapping_add(1).max(1);
        for idx in 1..self.assignments.len() {
            let a = &self.assignments[idx];
            let hdr = MkpPipeHeader::new(
                MsgKind::ResetSession,
                self.config.wire_dtype,
                0,
                session_id,
                step_id,
                0,
                a.range.stage_idx,
                0,
                0,
                0,
            );
            self.channel.send_message(a.addr, hdr, &[])?;
        }
        Ok(())
    }

    /// Execute one token-driven pipeline step across all `S` stages: embeds each
    /// request's tokens on Stage 0, streams up to `micro_batch_count` concurrent
    /// requests through stages `0..S`, and returns each request's [`StageHeadOutput`].
    pub fn run_tokens_step(
        &mut self,
        stage0_exec: &mut impl StageExecutor,
        requests: &[TokenBatchRequest],
    ) -> Result<(Vec<StageHeadOutput>, StepTelemetry), PipelineError> {
        let mut items = Vec::with_capacity(requests.len());
        for req in requests {
            let seq_len = u16::try_from(req.tokens.len()).map_err(|_| {
                PipelineError::InvalidPayload(format!(
                    "token batch length {} exceeds u16::MAX",
                    req.tokens.len()
                ))
            })?;
            if seq_len == 0 {
                return Err(PipelineError::InvalidPayload(
                    "token batch request must contain at least one token".into(),
                ));
            }
            items.push(
                MicroBatchItem::new(req.session_id, req.seq_pos, seq_len, 0, Vec::new())
                    .with_return_logits(req.return_logits),
            );
        }

        let step = self.execute_step(stage0_exec, &mut items, Some(requests))?;
        let mut outputs = Vec::with_capacity(items.len());
        for item in items {
            let head_out = item.head_output.ok_or_else(|| {
                PipelineError::StageExecution {
                    stage_idx: self.assignments.last().map(|a| a.range.stage_idx).unwrap_or(0),
                    message: "pipeline step completed without a StageHeadOutput from head stage".into(),
                }
            })?;
            outputs.push(head_out);
        }
        Ok((outputs, step))
    }

    /// Execute one pipeline step over `items`, streaming up to `micro_batch_count`
    /// concurrent micro-batches through all `S` stages in sliding-window order.
    /// Final stage hidden states are written back in-place into each item's `hidden`
    /// (or into `item.head_output` when a head-owning stage finalizes logits/sampling).
    pub fn run_step(
        &mut self,
        stage0_exec: &mut impl StageExecutor,
        items: &mut [MicroBatchItem],
    ) -> Result<StepTelemetry, PipelineError> {
        self.execute_step(stage0_exec, items, None)
    }

    fn execute_step(
        &mut self,
        stage0_exec: &mut impl StageExecutor,
        items: &mut [MicroBatchItem],
        requests: Option<&[TokenBatchRequest]>,
    ) -> Result<StepTelemetry, PipelineError> {
        let step_start = Instant::now();
        let step_id = self.next_step_id;
        self.next_step_id = self.next_step_id.wrapping_add(1).max(1);

        if items.is_empty() {
            return Ok(StepTelemetry {
                step_id,
                ..StepTelemetry::default()
            });
        }

        let mut wire_hop_us = 0u64;
        let mut bytes_sent = 0u64;
        let mut retransmits = 0u32;
        let mut sideband_hops = 0u64;
        if let Some(requests) = requests {
            for (idx, req) in requests.iter().enumerate() {
                let item = &mut items[idx];
                if let Some(ced) = &self.ced {
                    if req.seq_pos.checked_add(u32::from(item.seq_len) - 1).is_none() {
                        return Err(PipelineError::InvalidPayload("CED token position overflow".into()));
                    }
                    let mb = u16::try_from(idx).map_err(|_| {
                        PipelineError::InvalidPayload("micro-batch count exceeds u16::MAX".into())
                    })?;
                    for (offset, &token_id) in req.tokens.iter().enumerate() {
                        let token = TokenPrefetchPayload {
                            session_id: req.session_id, step_id, seq_pos: req.seq_pos + offset as u32, token_id,
                        };
                        for &stage in &ced.prefetch_stages {
                            if stage == 0 {
                                stage0_exec.prefetch_token(token)?;
                                continue;
                            }
                            let dest = &self.assignments[stage];
                            let hdr = MkpPipeHeader::new(
                                SidebandKind::TokenPrefetch, self.config.wire_dtype, 0, req.session_id,
                                step_id, mb, dest.range.stage_idx, token.seq_pos, 1, 0,
                            );
                            let sent = self.channel.send_message(dest.addr, hdr, &token.encode())?;
                            wire_hop_us += sent.wire_us;
                            bytes_sent += sent.bytes_sent as u64;
                            retransmits += sent.retransmits;
                            sideband_hops += 1;
                        }
                    }
                }
                item.hidden_dim = stage0_exec.embed_tokens(&req.tokens, &mut item.hidden)?;
            }
        }

        for item in items.iter_mut() {
            item.head_output = None;
            if let Some(ced) = &self.ced {
                if item.hidden_dim != ced.hidden_dim || item.seq_len == 0
                    || item.seq_pos.checked_add(u32::from(item.seq_len) - 1).is_none()
                {
                    return Err(PipelineError::InvalidPayload("invalid CED activation shape or position".into()));
                }
            }
            let expected = item.elem_count();
            if item.hidden.len() != expected {
                return Err(PipelineError::InvalidPayload(format!(
                    "micro-batch session {} hidden len {} != seq_len({}) * hidden_dim({})",
                    item.session_id,
                    item.hidden.len(),
                    item.seq_len,
                    item.hidden_dim
                )));
            }
        }

        let stage0_range = self.assignments[0].range;
        let total_tokens: u64 = items.iter().map(|it| it.seq_len as u64).sum();
        // Degenerate single-stage fast path (zero network hops).
        if self.assignments.len() == 1 {
            let t0 = Instant::now();
            for item in items.iter_mut() {
                stage0_exec.forward_stage(
                    &stage0_range,
                    item.session_id,
                    item.seq_pos,
                    &mut item.hidden,
                )?;
                if stage0_range.has_head {
                    item.head_output = stage0_exec.finalize_head(
                        &stage0_range,
                        item.session_id,
                        item.seq_pos,
                        item.seq_len,
                        &item.hidden,
                        item.return_logits,
                    )?;
                }
            }
            let compute_us = t0.elapsed().as_micros() as u64;
            let wall_us = step_start.elapsed().as_micros() as u64;
            self.telemetry.total_steps += 1;
            self.telemetry.total_micro_batches += items.len() as u64;
            self.telemetry.total_tokens += total_tokens;
            self.telemetry.stage0_compute_us_total += compute_us;
            self.telemetry.pipeline_wall_us_total += wall_us;
            return Ok(StepTelemetry {
                step_id,
                micro_batches: items.len(),
                tokens: total_tokens,
                wall_us,
                stage0_compute_us: compute_us,
                wire_hop_us: 0,
                bytes_sent: 0,
                bytes_received: 0,
                retransmits: 0,
            });
        }

        let stage1_addr = self.assignments[1].addr;
        let last_stage_idx = self.assignments.last().unwrap().range.stage_idx;
        let window = self.config.micro_batch_count.min(items.len()).max(1);
        let group_flags = fp8_group_size_to_flag_bits(self.config.fp8_group_size)
            | if self.ced.is_some() { FLAG_MHC_4STREAM } else { 0 };
        let deadline = step_start + self.config.step_timeout;

        let mut in_flight: HashMap<u16, usize> = HashMap::with_capacity(window);
        let mut next_to_launch = 0usize;
        let mut completed = 0usize;
        let mut stage0_compute_us = 0u64;
        let mut bytes_received = 0u64;

        while completed < items.len() {
            // Fill the sliding window up to `window` concurrent micro-batches.
            while next_to_launch < items.len() && in_flight.len() < window {
                let idx = next_to_launch;
                let mb_id = u16::try_from(idx).map_err(|_| {
                    PipelineError::InvalidPayload("micro-batch count exceeds u16::MAX".into())
                })?;

                let t0 = Instant::now();
                {
                    let item = &mut items[idx];
                    stage0_exec.forward_stage(
                        &stage0_range,
                        item.session_id,
                        item.seq_pos,
                        &mut item.hidden,
                    )?;
                }
                stage0_compute_us += t0.elapsed().as_micros() as u64;

                let item = &items[idx];
                let needed = encoded_activation_bytes(
                    self.config.wire_dtype,
                    item.hidden.len(),
                    self.config.fp8_group_size,
                )?;
                if self.tx_payload_buf.len() < needed {
                    self.tx_payload_buf.resize(needed, 0);
                }
                let written = pack_activations_with_stats_into(
                    self.config.wire_dtype,
                    self.config.fp8_group_size,
                    &item.hidden,
                    &mut self.tx_payload_buf,
                    &mut self.fp8_scale_stats,
                )?;

                let out_flags = group_flags
                    | if item.return_logits {
                        FLAG_RETURN_LOGITS
                    } else {
                        0
                    };
                let hdr = MkpPipeHeader::new(
                    MsgKind::ActivationChunk,
                    self.config.wire_dtype,
                    out_flags,
                    item.session_id,
                    step_id,
                    mb_id,
                    1, // target stage 1
                    item.seq_pos,
                    item.seq_len,
                    item.hidden_dim,
                );
                if self.ced.as_ref().is_some_and(|ced| ced.local_bridge) {
                    let delta = stage0_exec.take_ced_kv_delta()?;
                    let sent = self.channel.send_ced_kv_delta(stage1_addr, &hdr, &delta)?;
                    wire_hop_us += sent.wire_us;
                    bytes_sent += sent.bytes_sent as u64;
                    retransmits += sent.retransmits;
                    sideband_hops += 1;
                }
                let receipt =
                    self.channel
                        .send_message(stage1_addr, hdr, &self.tx_payload_buf[..written])?;
                wire_hop_us += receipt.wire_us;
                bytes_sent += receipt.bytes_sent as u64;
                retransmits += receipt.retransmits;

                in_flight.insert(mb_id, idx);
                next_to_launch += 1;

                // Opportunistically drain any already-stashed completions without blocking.
                while self.channel.has_pending_inbox() {
                    if let Some(msg) = self.channel.recv_message(Duration::ZERO)? {
                        if apply_return_message(
                            msg,
                            step_id,
                            last_stage_idx,
                            &mut in_flight,
                            items,
                            &mut bytes_received,
                        )? {
                            completed += 1;
                        }
                    }
                }
            }

            if completed >= items.len() {
                break;
            }

            // Wait for at least one returning micro-batch from the final stage.
            let now = Instant::now();
            if now >= deadline {
                let stalled_mb = in_flight.keys().next().copied().unwrap_or(0);
                return Err(PipelineError::Timeout {
                    stage_idx: last_stage_idx,
                    step_id,
                    micro_batch_id: stalled_mb,
                });
            }
            let remaining = deadline.saturating_duration_since(now);
            let Some(msg) = self.channel.recv_message(remaining)? else {
                let stalled_mb = in_flight.keys().next().copied().unwrap_or(0);
                return Err(PipelineError::Timeout {
                    stage_idx: last_stage_idx,
                    step_id,
                    micro_batch_id: stalled_mb,
                });
            };
            if apply_return_message(
                msg,
                step_id,
                last_stage_idx,
                &mut in_flight,
                items,
                &mut bytes_received,
            )? {
                completed += 1;
            }
        }

        // CoLocatedOnStage0 support: if Stage 0 owns the output head and the final remote
        // stage returned raw hidden states (no remote head finalization), finalize locally.
        if stage0_range.has_head {
            let t0 = Instant::now();
            for item in items.iter_mut() {
                if item.head_output.is_none() {
                    item.head_output = stage0_exec.finalize_head(
                        &stage0_range,
                        item.session_id,
                        item.seq_pos,
                        item.seq_len,
                        &item.hidden,
                        item.return_logits,
                    )?;
                }
            }
            stage0_compute_us += t0.elapsed().as_micros() as u64;
        }

        let wall_us = step_start.elapsed().as_micros() as u64;
        // Stage 0 -> Stage 1 -> ... -> Stage S-1 -> Stage 0 = S wire hops per micro-batch.
        let step_hops = (items.len() as u64) * (self.assignments.len() as u64) + sideband_hops;

        self.telemetry.total_steps += 1;
        self.telemetry.total_micro_batches += items.len() as u64;
        self.telemetry.total_tokens += total_tokens;
        self.telemetry.total_hops += step_hops;
        self.telemetry.stage0_compute_us_total += stage0_compute_us;
        self.telemetry.wire_hop_us_total += wire_hop_us;
        self.telemetry.pipeline_wall_us_total += wall_us;
        self.telemetry.bytes_sent += bytes_sent;
        self.telemetry.bytes_received += bytes_received;
        self.telemetry.retransmits += retransmits as u64;

        Ok(StepTelemetry {
            step_id,
            micro_batches: items.len(),
            tokens: total_tokens,
            wall_us,
            stage0_compute_us,
            wire_hop_us,
            bytes_sent,
            bytes_received,
            retransmits,
        })
    }
}

fn apply_return_message(
    msg: crate::pipeline::transport::ReceivedMessage,
    expected_step_id: u32,
    expected_last_stage: u16,
    in_flight: &mut HashMap<u16, usize>,
    items: &mut [MicroBatchItem],
    bytes_received: &mut u64,
) -> Result<bool, PipelineError> {
    if msg.header.sideband.is_some() || msg.header.msg_kind != MsgKind::ActivationChunk
        || !msg.header.is_final_output()
    {
        return Ok(false);
    }
    if msg.header.step_id != expected_step_id {
        return Ok(false);
    }
    if msg.header.stage_idx != expected_last_stage {
        return Err(PipelineError::StageRangeMismatch {
            expected_stage: expected_last_stage,
            got_stage: msg.header.stage_idx,
        });
    }
    let Some(item_idx) = in_flight.remove(&msg.header.micro_batch_id) else {
        return Ok(false);
    };
    let item = &mut items[item_idx];
    if item.session_id != msg.header.session_id {
        return Err(PipelineError::InvalidPayload(format!(
            "cross-session mismatch on micro_batch {}: expected session {}, got {}",
            msg.header.micro_batch_id, item.session_id, msg.header.session_id
        )));
    }
    *bytes_received += msg.payload.len() as u64;
    if msg.header.is_head_output() {
        let head_out = StageHeadOutput::decode(&msg.payload, msg.header.fp8_group_size())?;
        item.head_output = Some(head_out);
        return Ok(true);
    }
    let elem_count = (msg.header.seq_len as usize) * (msg.header.hidden_dim as usize);
    if elem_count != item.hidden.len() {
        return Err(PipelineError::InvalidPayload(format!(
            "return activation size mismatch for session {}: expected {} floats, got {}",
            item.session_id,
            item.hidden.len(),
            elem_count
        )));
    }
    unpack_activations_into(
        msg.header.dtype,
        msg.header.fp8_group_size(),
        elem_count,
        &msg.payload,
        &mut item.hidden,
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::planner::{plan_asymmetric_pp, ClusterNodeSpec, ModelLayerCostSpec};
    use crate::pipeline::transport::{InProcPipeBus, PipeChannelConfig};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn ced_udp_step_delivers_token_hints_then_cache_and_four_streams() {
        use crate::pipeline::{
            LayerHostTableSpec, UdpPipeTransport, DEFAULT_MTU_PAYLOAD, FLAG_FINAL_OUTPUT,
            FLAG_HEAD_OUTPUT, JUMBO_MTU_PAYLOAD,
        };
        const TOKENS: usize = 24;
        const WIDTH: usize = 4 * 128;
        struct Bridge(Vec<TokenPrefetchPayload>);
        impl StageExecutor for Bridge {
            fn embed_tokens(&mut self, tokens: &[u32], out: &mut Vec<f32>) -> Result<u16, PipelineError> {
                assert_eq!(self.0.len(), tokens.len());
                out.resize(tokens.len() * WIDTH, 1.0);
                Ok(WIDTH as u16)
            }

            fn prefetch_token(&mut self, token: TokenPrefetchPayload) -> Result<(), PipelineError> {
                self.0.push(token);
                Ok(())
            }

            fn forward_stage(
                &mut self, _: &PipelineStageRange, _: u64, _: u32, hidden: &mut [f32],
            ) -> Result<(), PipelineError> {
                assert_eq!(self.0.len(), TOKENS);
                for (i, row) in hidden.chunks_exact_mut(WIDTH / 4).enumerate() {
                    row.fill((1 << (i % 4)) as f32);
                }
                Ok(())
            }

            fn take_ced_kv_delta(&mut self) -> Result<CedKvDeltaPayload, PipelineError> {
                Ok(CedKvDeltaPayload {
                    anchor_layer: 1, flags: 0, token_count: TOKENS as u16,
                    kv_stride_bytes: 288, idx_stride_bytes: 132, topk_count: 0,
                    fp4_kv_bytes: vec![0x67; TOKENS * 288],
                    fp8_k_idx_bytes: vec![0x89; TOKENS * 132],
                    topk_indices: Vec::new(),
                })
            }
        }

        for mtu_payload in [DEFAULT_MTU_PAYLOAD, JUMBO_MTU_PAYLOAD] {
            let cfg = PipeChannelConfig { mtu_payload, ..PipeChannelConfig::default() };
            let bind = || {
                let socket = UdpPipeTransport::bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
                PipeChannel::new(socket, cfg)
            };
            let tx = bind();
            let mut rx = bind();
            let nodes = [("node-a", tx.local_addr()), ("node-b", rx.local_addr())].map(|(id, addr)| {
                let mut node = ClusterNodeSpec::new(id, addr, 4.0, 0.5, 0.5);
                node.host_ram_gb = Some(8.0);
                node
            });
            let mut model = ModelLayerCostSpec::uniform(4, 0.25, 0.25, 1.0);
            model.host_tables = [0, 2].map(|layer| LayerHostTableSpec {
                layer, table_gb: 6.0, min_host_ram_gb: 4.0,
            }).to_vec();
            model.decoder_start_layer = Some(1);
            let plan = plan_asymmetric_pp(&nodes, &model).unwrap();
            let mut sched = MicroBatchScheduler::new(plan, tx, Default::default()).unwrap();
            sched.enable_ced(&model, 128).unwrap();
            let remote = std::thread::spawn(move || {
                let mut receive = || rx.recv_message(Duration::from_secs(1)).unwrap().unwrap();
                let mut hints = Vec::new();
                for _ in 0..TOKENS {
                    let msg = receive();
                    hints.push(TokenPrefetchPayload::decode_frame(&msg.header, &msg.payload).unwrap());
                }
                let msg = receive();
                assert!(msg.header.chunk_count > 1);
                let delta = CedKvDeltaPayload::decode_frame(&msg.header, &msg.payload).unwrap();
                assert_eq!(delta, Bridge(Vec::new()).take_ced_kv_delta().unwrap());
                let msg = receive();
                assert!(msg.header.chunk_count > 1);
                assert!(msg.header.is_mhc_4stream());
                assert_eq!(msg.header.hidden_dim as usize, WIDTH);
                let mut data = vec![0.0; TOKENS * WIDTH];
                unpack_activations_into(msg.header.dtype, msg.header.fp8_group_size(), data.len(),
                    &msg.payload, &mut data).unwrap();
                for (i, row) in data.chunks_exact(WIDTH / 4).enumerate() {
                    assert!(row.iter().all(|v| (v - (1 << (i % 4)) as f32).abs() < 0.01));
                }
                let output = StageHeadOutput {
                    vocab_size: 64, seq_len: TOKENS as u16, sampled_token: 9,
                    logits_dtype: None, logits: Vec::new(), draft_tokens: Vec::new(),
                };
                let hdr = MkpPipeHeader {
                    flags: FLAG_FINAL_OUTPUT | FLAG_HEAD_OUTPUT, ..msg.header
                };
                rx.send_message(msg.peer_addr, hdr, &output.encode(128).unwrap()).unwrap();
                hints
            });
            let mut bridge = Bridge(Vec::new());
            let req = TokenBatchRequest::new(12, 32, (0..TOKENS as u32).collect(), false);
            let (out, step) = sched.run_tokens_step(&mut bridge, &[req]).unwrap();
            assert_eq!(remote.join().unwrap(), bridge.0);
            for (i, &token) in bridge.0.iter().enumerate() {
                assert_eq!(token, TokenPrefetchPayload {
                    session_id: 12, step_id: step.step_id, seq_pos: 32 + i as u32, token_id: i as u32,
                });
            }
            assert_eq!(out[0].sampled_token, 9);
            assert_eq!(sched.telemetry().total_hops, TOKENS as u64 + 3);
        }
    }

    struct LinearToyExecutor {
        scale: f32,
    }

    impl StageExecutor for LinearToyExecutor {
        fn forward_stage(
            &mut self,
            range: &PipelineStageRange,
            _session_id: u64,
            seq_pos: u32,
            hidden: &mut [f32],
        ) -> Result<(), PipelineError> {
            for layer in range.start_layer..range.end_layer {
                let bias = ((layer + seq_pos) as f32) * 0.001;
                for v in hidden.iter_mut() {
                    *v = *v * self.scale + bias;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn single_stage_scheduler_executes_locally_with_zero_network_hops() {
        let bus = InProcPipeBus::new();
        let addr0 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9300);
        let nodes = vec![ClusterNodeSpec::new("gpu-solo", addr0, 96.0, 4.0, 2.0)];
        let model = ModelLayerCostSpec::uniform(8, 1.0, 1.0, 2.0);
        let plan = plan_asymmetric_pp(&nodes, &model).unwrap();

        let tr = bus.register(addr0).unwrap();
        let ch = PipeChannel::new(tr, PipeChannelConfig::default());
        let mut sched =
            MicroBatchScheduler::new(plan, ch, MicroBatchSchedulerConfig::default()).unwrap();

        let mut exec = LinearToyExecutor { scale: 1.01 };
        let mut ref_exec = LinearToyExecutor { scale: 1.01 };
        let full_range = PipelineStageRange {
            stage_idx: 0,
            total_stages: 1,
            start_layer: 0,
            end_layer: 8,
            has_embed: true,
            has_head: true,
        };

        let init: Vec<f32> = (0..128).map(|i| (i as f32) * 0.05 - 3.0).collect();
        let mut ref_hidden = init.clone();
        ref_exec
            .forward_stage(&full_range, 7, 2, &mut ref_hidden)
            .unwrap();

        let mut items = vec![MicroBatchItem::new(7, 2, 1, 128, init)];
        let step = sched.run_step(&mut exec, &mut items).unwrap();
        assert_eq!(step.micro_batches, 1);
        assert_eq!(step.tokens, 1);
        assert_eq!(step.bytes_sent, 0);
        for (a, b) in items[0].hidden.iter().zip(ref_hidden.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }
}
