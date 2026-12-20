//! Hub pipeline worker daemon bridge for `MkpPipe v1` asymmetric pipeline parallelism.
//!
//! Runs on each non-coordinator GPU node (stages `1..S`), receiving `StageConfig`,
//! `ActivationChunk`, `ResetSession`, and `Heartbeat` frames over any [`PipeTransport`],
//! executing the node's assigned layer slice via [`StageExecutor`], and forwarding
//! hidden states to the next pipeline stage (or returning final output to stage 0).

use makepad_ai_llm::model::MsaConfig;
use makepad_ai_llm::pipeline::{
    encoded_activation_bytes, fp8_group_size_to_flag_bits, pack_activations_with_stats_into,
    unpack_activations_into, ActivationDtype, DeepSeekV41StageExecutor, Fp8ScaleStats, MiniMaxStageConfig,
    MiniMaxStageExecutor, MkpPipeHeader, MsgKind, NemoChonkStageExecutor, PipeChannel, PipeChannelConfig,
    PipeChannelStats, PipeTransport, PipelineError, PipelineStageRange, StageAssignment,
    StageConfigPayload, StageExecutor, StageExecutorHealth, UdpPipeTransport, UdpTransportConfig,
    DEFAULT_FP8_GROUP_SIZE, FLAG_FINAL_OUTPUT, FLAG_HEAD_OUTPUT, FLAG_IS_LOGITS,
    FLAG_MHC_4STREAM, FLAG_RETURN_LOGITS,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Configuration for a hub pipeline stage worker loop.
#[derive(Clone, Copy, Debug)]
pub struct PipeWorkerConfig {
    /// Optional initial stage assignment. Workers without an initial stage wait for
    /// a `MsgKind::StageConfig` control frame from the coordinator before processing activations.
    pub initial_stage: Option<PipelineStageRange>,
    /// Downstream stage address (ignored on the final stage).
    pub next_stage_addr: Option<SocketAddr>,
    /// Stage 0 / coordinator return address used by the final stage.
    pub return_addr: Option<SocketAddr>,
    /// Default wire activation dtype (overridden by `StageConfig` or per-request header dtype).
    pub wire_dtype: ActivationDtype,
    /// Default FP8 block group size (`32`, `64`, `128`, or `256`).
    pub fp8_group_size: usize,
    /// Framing, MTU, ACK/NACK, and retry parameters for the worker's [`PipeChannel`].
    pub channel_config: PipeChannelConfig,
    /// Maximum receive poll slice before re-checking the `shutdown` flag.
    pub poll_interval: Duration,
}

impl Default for PipeWorkerConfig {
    fn default() -> Self {
        Self {
            initial_stage: None,
            next_stage_addr: None,
            return_addr: None,
            wire_dtype: ActivationDtype::Fp8E4M3,
            fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
            channel_config: PipeChannelConfig::default(),
            poll_interval: Duration::from_millis(2),
        }
    }
}

/// Runtime counters reported when [`run_pipe_worker`] exits cleanly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PipeWorkerStats {
    pub frames_received: u64,
    pub activations_processed: u64,
    pub activations_forwarded: u64,
    pub tokens_processed: u64,
    pub stage_configs_applied: u64,
    pub sessions_reset: u64,
    pub heartbeats_replied: u64,
    pub stage_compute_us_total: u64,
    pub forward_wire_us_total: u64,
    pub fp8_scale_stats: Fp8ScaleStats,
    pub stage_health: Option<StageExecutorHealth>,
    pub unpack_errors: u64,
    pub execution_errors: u64,
    pub transport_stats: PipeChannelStats,
}

impl PipeWorkerStats {
    pub fn avg_stage_compute_us(&self) -> f64 {
        if self.activations_processed == 0 {
            0.0
        } else {
            self.stage_compute_us_total as f64 / self.activations_processed as f64
        }
    }

    pub fn avg_forward_wire_us(&self) -> f64 {
        if self.activations_forwarded == 0 {
            0.0
        } else {
            self.forward_wire_us_total as f64 / self.activations_forwarded as f64
        }
    }

    /// Average downstream hop round-trip / wire ACK latency in microseconds.
    pub fn avg_hop_rtt_us(&self) -> f64 {
        self.avg_forward_wire_us()
    }

    /// Effective stage throughput (tokens/sec) over cumulative compute + forward wire time.
    pub fn tokens_per_sec(&self) -> f64 {
        let total_us = self.stage_compute_us_total + self.forward_wire_us_total;
        if total_us == 0 || self.tokens_processed == 0 {
            0.0
        } else {
            (self.tokens_processed as f64) * 1_000_000.0 / (total_us as f64)
        }
    }
}

/// Lock-free live health and telemetry snapshot read from a running [`PipeWorkerHandle`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PipeWorkerHealth {
    pub running: bool,
    pub stage: Option<PipelineStageRange>,
    pub loaded_weight_bytes: u64,
    pub skipped_weight_bytes: u64,
    pub loaded_tensor_count: u64,
    pub skipped_tensor_count: u64,
    pub active_sessions: u64,
    pub has_dspark_mtp: bool,
    pub dspark_drafts_generated: u64,
    pub activations_processed: u64,
    pub activations_forwarded: u64,
    pub tokens_processed: u64,
    pub stage_compute_us_total: u64,
    pub forward_wire_us_total: u64,
    pub fp8_scale_stats: Fp8ScaleStats,
    pub unpack_errors: u64,
    pub execution_errors: u64,
}

impl PipeWorkerHealth {
    #[inline]
    pub fn layer_count(&self) -> u32 {
        self.stage.map(|s| s.layer_count()).unwrap_or(0)
    }

    pub fn avg_stage_compute_us(&self) -> f64 {
        if self.activations_processed == 0 {
            0.0
        } else {
            self.stage_compute_us_total as f64 / self.activations_processed as f64
        }
    }

    pub fn avg_hop_rtt_us(&self) -> f64 {
        if self.activations_forwarded == 0 {
            0.0
        } else {
            self.forward_wire_us_total as f64 / self.activations_forwarded as f64
        }
    }

    pub fn tokens_per_sec(&self) -> f64 {
        let total_us = self.stage_compute_us_total + self.forward_wire_us_total;
        if total_us == 0 || self.tokens_processed == 0 {
            0.0
        } else {
            (self.tokens_processed as f64) * 1_000_000.0 / (total_us as f64)
        }
    }
}

/// Single-writer lock-free atomic metrics published by the worker loop for live inspection.
#[derive(Default)]
struct AtomicPipeWorkerMetrics {
    running: AtomicBool,
    has_stage: AtomicBool,
    stage_idx: AtomicU16,
    total_stages: AtomicU16,
    start_layer: AtomicU32,
    end_layer: AtomicU32,
    role_flags: AtomicU16,
    loaded_weight_bytes: AtomicU64,
    skipped_weight_bytes: AtomicU64,
    loaded_tensor_count: AtomicU64,
    skipped_tensor_count: AtomicU64,
    active_sessions: AtomicU64,
    has_dspark_mtp: AtomicBool,
    dspark_drafts_generated: AtomicU64,
    activations_processed: AtomicU64,
    activations_forwarded: AtomicU64,
    tokens_processed: AtomicU64,
    stage_compute_us_total: AtomicU64,
    forward_wire_us_total: AtomicU64,
    fp8_packets_quantized: AtomicU64,
    fp8_total_groups: AtomicU64,
    fp8_zero_groups: AtomicU64,
    fp8_min_scale_f16: AtomicU16,
    fp8_max_scale_f16: AtomicU16,
    fp8_scale_sum_bits: AtomicU64,
    unpack_errors: AtomicU64,
    execution_errors: AtomicU64,
}

impl AtomicPipeWorkerMetrics {
    fn publish_stage(&self, stage: Option<PipelineStageRange>) {
        if let Some(s) = stage {
            self.stage_idx.store(s.stage_idx, Ordering::Relaxed);
            self.total_stages.store(s.total_stages, Ordering::Relaxed);
            self.start_layer.store(s.start_layer, Ordering::Relaxed);
            self.end_layer.store(s.end_layer, Ordering::Relaxed);
            let mut flags = 0u16;
            if s.has_embed {
                flags |= 1;
            }
            if s.has_head {
                flags |= 2;
            }
            self.role_flags.store(flags, Ordering::Relaxed);
            self.has_stage.store(true, Ordering::Release);
        } else {
            self.has_stage.store(false, Ordering::Release);
        }
    }

    fn publish_executor_health(&self, health: Option<StageExecutorHealth>) {
        if let Some(h) = health {
            self.loaded_weight_bytes
                .store(h.loaded_weight_bytes, Ordering::Relaxed);
            self.skipped_weight_bytes
                .store(h.skipped_weight_bytes, Ordering::Relaxed);
            self.loaded_tensor_count
                .store(h.loaded_tensor_count, Ordering::Relaxed);
            self.skipped_tensor_count
                .store(h.skipped_tensor_count, Ordering::Relaxed);
            self.active_sessions
                .store(h.active_sessions, Ordering::Relaxed);
            self.has_dspark_mtp
                .store(h.has_dspark_mtp, Ordering::Relaxed);
            self.dspark_drafts_generated
                .store(h.dspark_drafts_generated, Ordering::Relaxed);
        }
    }

    fn publish_stats(&self, stats: &PipeWorkerStats) {
        self.activations_processed
            .store(stats.activations_processed, Ordering::Relaxed);
        self.activations_forwarded
            .store(stats.activations_forwarded, Ordering::Relaxed);
        self.stage_compute_us_total
            .store(stats.stage_compute_us_total, Ordering::Relaxed);
        self.forward_wire_us_total
            .store(stats.forward_wire_us_total, Ordering::Relaxed);
        self.fp8_packets_quantized
            .store(stats.fp8_scale_stats.packets_quantized, Ordering::Relaxed);
        self.fp8_total_groups
            .store(stats.fp8_scale_stats.total_groups, Ordering::Relaxed);
        self.fp8_zero_groups
            .store(stats.fp8_scale_stats.zero_groups, Ordering::Relaxed);
        self.fp8_min_scale_f16
            .store(stats.fp8_scale_stats.min_scale_f16, Ordering::Relaxed);
        self.fp8_max_scale_f16
            .store(stats.fp8_scale_stats.max_scale_f16, Ordering::Relaxed);
        self.fp8_scale_sum_bits
            .store(stats.fp8_scale_stats.scale_sum.to_bits(), Ordering::Relaxed);
        self.unpack_errors
            .store(stats.unpack_errors, Ordering::Relaxed);
        self.execution_errors
            .store(stats.execution_errors, Ordering::Relaxed);
        self.publish_executor_health(stats.stage_health);
        // Release store last so readers acquiring `tokens_processed` observe all prior fields.
        self.tokens_processed
            .store(stats.tokens_processed, Ordering::Release);
    }

    fn snapshot(&self) -> PipeWorkerHealth {
        let tokens_processed = self.tokens_processed.load(Ordering::Acquire);
        let stage = if self.has_stage.load(Ordering::Acquire) {
            let flags = self.role_flags.load(Ordering::Relaxed);
            Some(PipelineStageRange {
                stage_idx: self.stage_idx.load(Ordering::Relaxed),
                total_stages: self.total_stages.load(Ordering::Relaxed),
                start_layer: self.start_layer.load(Ordering::Relaxed),
                end_layer: self.end_layer.load(Ordering::Relaxed),
                has_embed: (flags & 1) != 0,
                has_head: (flags & 2) != 0,
            })
        } else {
            None
        };
        PipeWorkerHealth {
            running: self.running.load(Ordering::Acquire),
            stage,
            loaded_weight_bytes: self.loaded_weight_bytes.load(Ordering::Relaxed),
            skipped_weight_bytes: self.skipped_weight_bytes.load(Ordering::Relaxed),
            loaded_tensor_count: self.loaded_tensor_count.load(Ordering::Relaxed),
            skipped_tensor_count: self.skipped_tensor_count.load(Ordering::Relaxed),
            active_sessions: self.active_sessions.load(Ordering::Relaxed),
            has_dspark_mtp: self.has_dspark_mtp.load(Ordering::Relaxed),
            dspark_drafts_generated: self.dspark_drafts_generated.load(Ordering::Relaxed),
            activations_processed: self.activations_processed.load(Ordering::Relaxed),
            activations_forwarded: self.activations_forwarded.load(Ordering::Relaxed),
            tokens_processed,
            stage_compute_us_total: self.stage_compute_us_total.load(Ordering::Relaxed),
            forward_wire_us_total: self.forward_wire_us_total.load(Ordering::Relaxed),
            fp8_scale_stats: Fp8ScaleStats {
                packets_quantized: self.fp8_packets_quantized.load(Ordering::Relaxed),
                total_groups: self.fp8_total_groups.load(Ordering::Relaxed),
                zero_groups: self.fp8_zero_groups.load(Ordering::Relaxed),
                min_scale_f16: self.fp8_min_scale_f16.load(Ordering::Relaxed),
                max_scale_f16: self.fp8_max_scale_f16.load(Ordering::Relaxed),
                scale_sum: f64::from_bits(self.fp8_scale_sum_bits.load(Ordering::Relaxed)),
            },
            unpack_errors: self.unpack_errors.load(Ordering::Relaxed),
            execution_errors: self.execution_errors.load(Ordering::Relaxed),
        }
    }
}

/// Blocking worker loop driving one pipeline stage until `shutdown` becomes `true`.
///
/// Reuses internal hidden-state and encoded-payload buffers across tokens for zero
/// hot-path allocations.
pub fn run_pipe_worker<T, E>(
    transport: T,
    executor: &mut E,
    config: PipeWorkerConfig,
    shutdown: &AtomicBool,
) -> Result<PipeWorkerStats, PipelineError>
where
    T: PipeTransport,
    E: StageExecutor,
{
    run_pipe_worker_inner(transport, Worker::Standard(executor), config, shutdown, None)
}

// Keep sidebands opt-in. Other executors only see the v1 stage interface.
enum Worker<'a> {
    Standard(&'a mut dyn StageExecutor),
    DeepSeek(&'a mut DeepSeekV41StageExecutor),
    NemoChonk(&'a mut NemoChonkStageExecutor),
}

impl Worker<'_> {
    fn executor(&mut self) -> &mut dyn StageExecutor {
        match self {
            Self::Standard(exec) => *exec,
            Self::DeepSeek(exec) => *exec,
            Self::NemoChonk(exec) => *exec,
        }
    }

    /// Stage-sliced executors hold only their own layers and keep that range.
    fn fixed_range(&self) -> Option<PipelineStageRange> {
        match self {
            Self::Standard(_) => None,
            Self::DeepSeek(exec) => Some(exec.range()),
            Self::NemoChonk(exec) => Some(exec.range()),
        }
    }
}

fn run_pipe_worker_inner<T>(
    transport: T,
    mut worker: Worker<'_>,
    mut config: PipeWorkerConfig,
    shutdown: &AtomicBool,
    metrics: Option<&AtomicPipeWorkerMetrics>,
) -> Result<PipeWorkerStats, PipelineError>
where
    T: PipeTransport,
{
    let mut channel = PipeChannel::new(transport, config.channel_config);
    let mut stats = PipeWorkerStats {
        stage_health: worker.executor().stage_health(),
        ..PipeWorkerStats::default()
    };
    let mut active_stage = config.initial_stage;
    let mut hidden_buf: Vec<f32> = Vec::new();
    let mut out_payload_buf: Vec<u8> = Vec::new();
    let poll_slice = config.poll_interval.max(Duration::from_micros(200));

    if let Some(m) = metrics {
        m.publish_stage(active_stage);
        m.publish_stats(&stats);
        m.running.store(true, Ordering::Release);
    }

    while !shutdown.load(Ordering::Acquire) {
        let Some(mut msg) = channel.recv_message(poll_slice)? else {
            continue;
        };
        stats.frames_received += 1;

        if msg.header.sideband.is_some() {
            match &mut worker {
                Worker::DeepSeek(exec) if active_stage == Some(exec.range()) => {
                    match exec.receive_sideband(&msg.header, &msg.payload) {
                        Ok(()) => {}
                        Err(PipelineError::FrameMalformed(_)) => stats.unpack_errors += 1,
                        Err(PipelineError::InvalidPayload(_)) => stats.execution_errors += 1,
                        Err(e) => return Err(e),
                    }
                }
                _ => stats.execution_errors += 1,
            }
            continue;
        }

        match msg.header.msg_kind {
            MsgKind::StageConfig => match StageConfigPayload::decode(&msg.payload) {
                Ok(cfg) => {
                    if worker.fixed_range().is_some_and(|range| range != cfg.range) {
                        stats.execution_errors += 1;
                        continue;
                    }
                    active_stage = Some(cfg.range);
                    config.next_stage_addr = cfg.next_stage_addr;
                    config.return_addr = cfg.return_addr.or(Some(msg.peer_addr));
                    config.wire_dtype = cfg.wire_dtype;
                    if cfg.fp8_group_size > 0 {
                        config.fp8_group_size = cfg.fp8_group_size as usize;
                    }
                    if cfg.mtu_payload > 0 {
                        channel.set_mtu_payload(cfg.mtu_payload as usize);
                    }
                    stats.stage_configs_applied += 1;
                    if let Some(m) = metrics {
                        m.publish_stage(active_stage);
                        m.publish_stats(&stats);
                    }
                }
                Err(_) => {
                    stats.unpack_errors += 1;
                    if let Some(m) = metrics {
                        m.publish_stats(&stats);
                    }
                }
            },
            MsgKind::Heartbeat => {
                let stage_idx = active_stage.map(|s| s.stage_idx).unwrap_or(0);
                let reply = MkpPipeHeader::new(
                    MsgKind::Heartbeat,
                    config.wire_dtype,
                    0,
                    msg.header.session_id,
                    msg.header.step_id,
                    msg.header.micro_batch_id,
                    stage_idx,
                    0,
                    0,
                    0,
                );
                // Heartbeat responses are single small control frames; ignore transient peer drop.
                let _ = channel.send_control_datagram(msg.peer_addr, reply, &[]);
                stats.heartbeats_replied += 1;
            }
            MsgKind::ResetSession => {
                worker.executor().reset_session(msg.header.session_id)?;
                stats.sessions_reset += 1;
                stats.stage_health = worker.executor().stage_health();
                if let Some(m) = metrics {
                    m.publish_stats(&stats);
                }
            }
            MsgKind::ActivationChunk => {
                let Some(stage) = active_stage else {
                    stats.execution_errors += 1;
                    if let Some(m) = metrics {
                        m.publish_stats(&stats);
                    }
                    continue;
                };
                if msg.header.stage_idx != stage.stage_idx
                    || msg.header.is_mhc_4stream() != matches!(&worker, Worker::DeepSeek(_))
                {
                    stats.execution_errors += 1;
                    if let Some(m) = metrics {
                        m.publish_stats(&stats);
                    }
                    continue;
                }

                let elem_count = (msg.header.seq_len as usize) * (msg.header.hidden_dim as usize);
                if encoded_activation_bytes(msg.header.dtype, elem_count, msg.header.fp8_group_size())?
                    != msg.payload.len()
                {
                    stats.unpack_errors += 1;
                    continue;
                }
                if hidden_buf.len() != elem_count {
                    hidden_buf.resize(elem_count, 0.0);
                }

                let wire_dtype = msg.header.dtype;
                let group_size = msg.header.fp8_group_size();
                if unpack_activations_into(
                    wire_dtype,
                    group_size,
                    elem_count,
                    &msg.payload,
                    &mut hidden_buf,
                )
                .is_err()
                {
                    stats.unpack_errors += 1;
                    if let Some(m) = metrics {
                        m.publish_stats(&stats);
                    }
                    continue;
                }

                let is_last = stage.is_last() || config.next_stage_addr.is_none();
                let return_logits = msg.header.return_logits();

                let compute_start = Instant::now();
                let input_tokens = msg.header.seq_len;
                let head_output = match &mut worker {
                    Worker::DeepSeek(exec) => exec.forward_frame(&mut msg.header, &mut hidden_buf)?,
                    Worker::NemoChonk(exec) => exec.forward_frame(&msg.header, &mut hidden_buf)?,
                    Worker::Standard(executor) => {
                        executor.forward_stage(
                            &stage, msg.header.session_id, msg.header.seq_pos, &mut hidden_buf,
                        )?;
                        if is_last && stage.has_head {
                            executor.finalize_head(
                                &stage, msg.header.session_id, msg.header.seq_pos,
                                msg.header.seq_len, &hidden_buf, return_logits,
                            )?
                        } else {
                            None
                        }
                    }
                };
                let elem_count = hidden_buf.len();
                stats.stage_compute_us_total += compute_start.elapsed().as_micros() as u64;
                stats.activations_processed += 1;
                stats.tokens_processed += input_tokens as u64;

                let (dst, out_stage_idx, out_dtype, out_flags, written) = if !is_last {
                    let out_flags = fp8_group_size_to_flag_bits(group_size)
                        | (msg.header.flags & (FLAG_RETURN_LOGITS | FLAG_MHC_4STREAM));
                    let needed = encoded_activation_bytes(wire_dtype, elem_count, group_size)?;
                    if out_payload_buf.len() < needed {
                        out_payload_buf.resize(needed, 0);
                    }
                    let written = pack_activations_with_stats_into(
                        wire_dtype,
                        group_size,
                        &hidden_buf,
                        &mut out_payload_buf,
                        &mut stats.fp8_scale_stats,
                    )?;
                    (
                        config.next_stage_addr.unwrap(),
                        stage.stage_idx + 1,
                        wire_dtype,
                        out_flags,
                        written,
                    )
                } else if let Some(mut head_out) = head_output {
                    let return_dst = config.return_addr.unwrap_or(msg.peer_addr);
                    let logits_dtype = if return_logits && !head_out.logits.is_empty() {
                        Some(if wire_dtype == ActivationDtype::F32 {
                            ActivationDtype::F32
                        } else {
                            ActivationDtype::Fp16
                        })
                    } else {
                        head_out.logits.clear();
                        None
                    };
                    head_out.logits_dtype = logits_dtype;
                    let written = head_out.encode_into(group_size, &mut out_payload_buf)?;
                    let out_flags = fp8_group_size_to_flag_bits(group_size)
                        | FLAG_FINAL_OUTPUT
                        | FLAG_IS_LOGITS
                        | FLAG_HEAD_OUTPUT;
                    let out_dtype = logits_dtype.unwrap_or(wire_dtype);
                    (return_dst, stage.stage_idx, out_dtype, out_flags, written)
                } else {
                    let return_dst = config.return_addr.unwrap_or(msg.peer_addr);
                    // Preserve bit-exact F32 in parity mode; when the final stage holds the output
                    // head under FP8 inter-stage hops, return Fp16 so final outputs avoid a 7th
                    // quantization pass.
                    let final_dtype = if stage.has_head && wire_dtype == ActivationDtype::Fp8E4M3 {
                        ActivationDtype::Fp16
                    } else {
                        wire_dtype
                    };
                    let mut flags = fp8_group_size_to_flag_bits(group_size) | FLAG_FINAL_OUTPUT
                        | (msg.header.flags & FLAG_MHC_4STREAM);
                    if stage.has_head {
                        flags |= FLAG_IS_LOGITS;
                    }
                    let needed = encoded_activation_bytes(final_dtype, elem_count, group_size)?;
                    if out_payload_buf.len() < needed {
                        out_payload_buf.resize(needed, 0);
                    }
                    let written = pack_activations_with_stats_into(
                        final_dtype,
                        group_size,
                        &hidden_buf,
                        &mut out_payload_buf,
                        &mut stats.fp8_scale_stats,
                    )?;
                    (return_dst, stage.stage_idx, final_dtype, flags, written)
                };

                stats.stage_health = worker.executor().stage_health();
                // Publish compute, token, DSpark, and FP8 quantization metrics BEFORE
                // transmitting the downstream/return packet so any observer woken by
                // the packet sees up-to-date counts without a post-send race.
                if let Some(m) = metrics {
                    m.publish_stats(&stats);
                }

                let out_hdr = MkpPipeHeader::new(
                    MsgKind::ActivationChunk,
                    out_dtype,
                    out_flags,
                    msg.header.session_id,
                    msg.header.step_id,
                    msg.header.micro_batch_id,
                    out_stage_idx,
                    msg.header.seq_pos,
                    msg.header.seq_len,
                    msg.header.hidden_dim,
                );
                if let Worker::DeepSeek(exec) = &mut worker {
                    stats.forward_wire_us_total += exec.send_deltas(&mut channel, dst, &out_hdr)?;
                }
                let receipt =
                    channel.send_message(dst, out_hdr, &out_payload_buf[..written])?;
                stats.forward_wire_us_total += receipt.wire_us;
                stats.activations_forwarded += 1;
                if let Some(m) = metrics {
                    m.publish_stats(&stats);
                }
            }
            MsgKind::Ack | MsgKind::Nack => {}
        }
    }

    stats.stage_health = worker.executor().stage_health();
    stats.transport_stats = channel.stats();
    if let Some(m) = metrics {
        m.publish_stats(&stats);
        m.running.store(false, Ordering::Release);
    }
    Ok(stats)
}

/// Owned handle to a background pipeline worker thread with graceful shutdown
/// and lock-free live health/telemetry inspection.
pub struct PipeWorkerHandle {
    shutdown: Arc<AtomicBool>,
    metrics: Arc<AtomicPipeWorkerMetrics>,
    local_addr: SocketAddr,
    join: JoinHandle<Result<PipeWorkerStats, PipelineError>>,
}

impl PipeWorkerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Read a lock-free live health/telemetry snapshot (stage layers, loaded weight
    /// bytes, hop RTT, tokens/sec, FP8 quantization scale stats) while the worker runs.
    pub fn health(&self) -> PipeWorkerHealth {
        self.metrics.snapshot()
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// Signal shutdown and wait for the worker thread to exit and report its stats.
    pub fn stop_and_join(self) -> Result<PipeWorkerStats, PipelineError> {
        self.shutdown.store(true, Ordering::Release);
        self.join
            .join()
            .map_err(|_| PipelineError::Transport("pipeline worker thread panicked".into()))?
    }
}

/// Spawn a named background thread running [`run_pipe_worker`].
pub fn spawn_pipe_worker<T, E>(
    thread_name: impl Into<String>,
    transport: T,
    executor: E,
    config: PipeWorkerConfig,
) -> Result<PipeWorkerHandle, PipelineError>
where
    T: PipeTransport + 'static,
    E: StageExecutor + 'static,
{
    spawn_worker(thread_name, transport, executor, config, |exec| Worker::Standard(exec))
}

/// Start a CED worker using a stage-sliced CPU or CUDA executor. The caller
/// binds the transport so the same entry point supports UDP and in-process links.
pub fn spawn_deepseek_pipe_worker<T: PipeTransport + 'static>(
    thread_name: impl Into<String>,
    transport: T,
    executor: DeepSeekV41StageExecutor,
    mut config: PipeWorkerConfig,
) -> Result<PipeWorkerHandle, PipelineError> {
    let range = executor.range();
    if range.is_first() || config.initial_stage.is_some_and(|s| s != range)
        || !config.channel_config.reliable_ack
    {
        return Err(PipelineError::InvalidCluster("invalid CED worker assignment".into()));
    }
    config.initial_stage = Some(range);
    spawn_worker(thread_name, transport, executor, config, |exec| Worker::DeepSeek(exec))
}

/// Start a NemoChonk worker on a stage-sliced executor. Stage 0 embeds on the
/// coordinator; workers own one later slice and carry all three residual streams.
pub fn spawn_nemochonk_pipe_worker<T: PipeTransport + 'static>(
    thread_name: impl Into<String>,
    transport: T,
    executor: NemoChonkStageExecutor,
    mut config: PipeWorkerConfig,
) -> Result<PipeWorkerHandle, PipelineError> {
    let range = executor.range();
    if range.is_first() || config.initial_stage.is_some_and(|s| s != range) {
        return Err(PipelineError::InvalidCluster("invalid NemoChonk worker assignment".into()));
    }
    config.initial_stage = Some(range);
    spawn_worker(thread_name, transport, executor, config, |exec| Worker::NemoChonk(exec))
}

fn spawn_worker<T: PipeTransport + 'static, E: StageExecutor + 'static>(
    thread_name: impl Into<String>,
    transport: T,
    mut executor: E,
    config: PipeWorkerConfig,
    select: fn(&mut E) -> Worker<'_>,
) -> Result<PipeWorkerHandle, PipelineError> {
    let local_addr = transport.local_addr();
    let shutdown = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(AtomicPipeWorkerMetrics::default());
    metrics.publish_stage(config.initial_stage);
    metrics.publish_executor_health(executor.stage_health());
    let worker_shutdown = Arc::clone(&shutdown);
    let worker_metrics = Arc::clone(&metrics);
    let join = thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            run_pipe_worker_inner(
                transport,
                select(&mut executor),
                config,
                &worker_shutdown,
                Some(&worker_metrics),
            )
        })
        .map_err(PipelineError::Io)?;
    Ok(PipeWorkerHandle {
        shutdown,
        metrics,
        local_addr,
        join,
    })
}

/// Builder configuring a real `MiniMax-M3` pipeline stage worker from a GGUF path
/// and planner [`StageAssignment`] (e.g. `24/8/6/6/6/6/4+head`) over [`UdpPipeTransport`].
#[derive(Clone, Debug)]
pub struct MiniMaxPipeWorkerBuilder {
    pub model_path: PathBuf,
    pub assignment: StageAssignment,
    pub next_stage_addr: Option<SocketAddr>,
    pub return_addr: Option<SocketAddr>,
    pub wire_dtype: ActivationDtype,
    pub fp8_group_size: usize,
    pub load_mtp: bool,
    pub dspark_draft_len: usize,
    pub msa_override: Option<MsaConfig>,
    pub prefer_mapped: bool,
    pub max_sessions: Option<usize>,
    pub udp_config: Option<UdpTransportConfig>,
    pub channel_config: PipeChannelConfig,
    pub poll_interval: Duration,
}

impl MiniMaxPipeWorkerBuilder {
    /// Start a builder for one stage from its GGUF path and planner [`StageAssignment`].
    pub fn from_assignment(
        model_path: impl Into<PathBuf>,
        assignment: StageAssignment,
    ) -> Self {
        let load_mtp = assignment.range.has_head;
        Self {
            model_path: model_path.into(),
            assignment,
            next_stage_addr: None,
            return_addr: None,
            wire_dtype: ActivationDtype::Fp8E4M3,
            fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
            load_mtp,
            dspark_draft_len: 0,
            msa_override: None,
            prefer_mapped: true,
            max_sessions: None,
            udp_config: None,
            channel_config: PipeChannelConfig::default(),
            poll_interval: Duration::from_millis(2),
        }
    }

    /// Start a builder directly from a full DP plan (`plan_asymmetric_pp`) at `stage_idx`,
    /// automatically wiring `next_stage_addr` and Stage 0 `return_addr`.
    pub fn from_plan(
        model_path: impl Into<PathBuf>,
        plan: &[StageAssignment],
        stage_idx: usize,
    ) -> Result<Self, PipelineError> {
        let assignment = plan.get(stage_idx).cloned().ok_or_else(|| {
            PipelineError::InvalidCluster(format!(
                "stage_idx {} out of bounds for {}-stage plan",
                stage_idx,
                plan.len()
            ))
        })?;
        let next_stage_addr = plan.get(stage_idx + 1).map(|next| next.addr);
        let return_addr = (stage_idx > 0).then(|| plan[0].addr);
        let mut builder = Self::from_assignment(model_path, assignment);
        builder.next_stage_addr = next_stage_addr;
        builder.return_addr = return_addr;
        Ok(builder)
    }

    pub fn with_next_stage_addr(mut self, addr: Option<SocketAddr>) -> Self {
        self.next_stage_addr = addr;
        self
    }

    pub fn with_return_addr(mut self, addr: Option<SocketAddr>) -> Self {
        self.return_addr = addr;
        self
    }

    pub fn with_wire_dtype(mut self, wire_dtype: ActivationDtype) -> Self {
        self.wire_dtype = wire_dtype;
        self
    }

    pub fn with_fp8_group_size(mut self, fp8_group_size: usize) -> Self {
        self.fp8_group_size = fp8_group_size;
        self
    }

    pub fn with_load_mtp(mut self, load_mtp: bool) -> Self {
        self.load_mtp = load_mtp;
        self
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

    pub fn with_udp_config(mut self, udp_config: UdpTransportConfig) -> Self {
        self.udp_config = Some(udp_config);
        self
    }

    pub fn with_channel_config(mut self, channel_config: PipeChannelConfig) -> Self {
        self.channel_config = channel_config;
        self
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn build_stage_config(&self) -> MiniMaxStageConfig {
        MiniMaxStageConfig {
            range: self.assignment.range,
            load_mtp: self.load_mtp && self.assignment.range.has_head,
            dspark_draft_len: self.dspark_draft_len,
            msa_override: self.msa_override,
            prefer_mapped: self.prefer_mapped,
            max_sessions: self.max_sessions,
        }
    }

    pub fn build_worker_config(&self) -> PipeWorkerConfig {
        PipeWorkerConfig {
            initial_stage: Some(self.assignment.range),
            next_stage_addr: self.next_stage_addr,
            return_addr: self.return_addr,
            wire_dtype: self.wire_dtype,
            fp8_group_size: self.fp8_group_size,
            channel_config: self.channel_config,
            poll_interval: self.poll_interval,
        }
    }

    /// Instantiate the stage-sliced [`MiniMaxStageExecutor`] (zero non-local layer weights loaded).
    pub fn build_executor(&self) -> Result<MiniMaxStageExecutor, PipelineError> {
        MiniMaxStageExecutor::load_from_path(&self.model_path, self.build_stage_config())
    }

    /// Bind a [`UdpPipeTransport`] on `udp_config` (or `assignment.addr`), load this stage's
    /// `MiniMax-M3` weights, and spawn the live worker thread.
    pub fn spawn_udp(self, thread_name: impl Into<String>) -> Result<PipeWorkerHandle, PipelineError> {
        let udp_cfg = self
            .udp_config
            .unwrap_or_else(|| UdpTransportConfig::new(self.assignment.addr));
        let transport = UdpPipeTransport::bind(udp_cfg)?;
        self.spawn_with_transport(thread_name, transport)
    }

    /// Load this stage's `MiniMax-M3` weights and spawn the worker thread over an already-bound
    /// [`PipeTransport`] (e.g. an ephemeral `127.0.0.1:0` [`UdpPipeTransport`] or in-proc bus).
    pub fn spawn_with_transport<T>(
        self,
        thread_name: impl Into<String>,
        transport: T,
    ) -> Result<PipeWorkerHandle, PipelineError>
    where
        T: PipeTransport + 'static,
    {
        let executor = self.build_executor()?;
        let worker_cfg = self.build_worker_config();
        spawn_pipe_worker(thread_name, transport, executor, worker_cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_llm::minimax_m3_runtime::MiniMaxM3Runtime;
    use makepad_ai_llm::model::LlamaModel;
    use makepad_ai_llm::pipeline::{
        cosine_similarity, plan_asymmetric_pp, plan_asymmetric_pp_with_options, ClusterNodeSpec,
        HeadPlacementPolicy, InProcPipeBus, MicroBatchItem, MicroBatchScheduler,
        MicroBatchSchedulerConfig, ModelLayerCostSpec, PlannerOptions, StageRole,
        TokenBatchRequest, UdpPipeTransport,
    };
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::Path;

    #[test]
    fn deepseek_catalog_matches_stage_costs() {
        let catalog = crate::registry::Registry::embedded().unwrap();
        for (id, cost) in [
            ("deepseek-v4.1-flash-ud-iq2m", ModelLayerCostSpec::deepseek_v41_ud_iq2_m()),
            ("deepseek-v4.1-flash-iq3xxs", ModelLayerCostSpec::deepseek_v41_iq3_xxs()),
        ] {
            let model = catalog.find(id).unwrap();
            assert!((model.vram_gb.unwrap() - cost.total_weight_gb()).abs() < 1e-8);
            assert!(model.file_by_role("llm-gguf").unwrap().local);
            assert_eq!(model.backend, "llm");
        }
    }

    #[test]
    fn deepseek_udp_workers_replay_suffix_then_return_compact_token() {
        use makepad_ai_llm::pipeline::DeepSeekV41Backend;
        use makepad_ai_llm::{DeepSeekV41Runtime, MiniDeepSeekV41};

        let fixture = MiniDeepSeekV41::new().unwrap();
        let model = LlamaModel::load(fixture.path()).unwrap();
        let mut oracle = DeepSeekV41Runtime::new(&model).unwrap();
        let mut sockets: Vec<_> = (0..7).map(|_|
            UdpPipeTransport::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap()).collect();
        let nodes: Vec<_> = sockets.iter().enumerate().map(|(i, s)|
            ClusterNodeSpec::new(format!("stage-{i}"), s.local_addr(),
                if i == 3 { 2. } else { 1. }, 0., 0.)).collect();
        let mut cost = ModelLayerCostSpec::uniform(8, 0., 0., 1.);
        cost.decoder_start_layer = Some(4);
        let plan = plan_asymmetric_pp_with_options(&nodes, &cost, PlannerOptions {
            head_policy: HeadPlacementPolicy::SplitEnds, sort_largest_first: false,
        }).unwrap();
        let load = |i: usize| DeepSeekV41StageExecutor::load(
            &model, plan[i].range, DeepSeekV41Backend::Cpu).unwrap();
        let mut first = load(0);
        let mut channel = PipeChannel::new(sockets.remove(0), Default::default());
        let workers: Vec<_> = sockets.into_iter().enumerate().map(|(j, socket)| {
            let i = j + 1;
            spawn_deepseek_pipe_worker(format!("ced-{i}"), socket, load(i), PipeWorkerConfig {
                next_stage_addr: plan.get(i + 1).map(|a| a.addr),
                return_addr: Some(plan[0].addr),
                ..Default::default()
            }).unwrap()
        }).collect();

        let req = TokenBatchRequest::new(9, 0, vec![3, 5, 7], true);
        oracle.encoder_prefill(&req.tokens).unwrap();
        let reference = oracle.bounded_replay().unwrap();
        let exact = MicroBatchSchedulerConfig { wire_dtype: ActivationDtype::F32, ..Default::default() };
        let head = first.run_tokens_step(&mut channel, &plan, exact, 1, &req).unwrap();
        assert_eq!(head.seq_len, 2);
        assert_eq!(head.last_token_logits().unwrap(), reference);
        let token = argmax_token(&reference);
        let next = oracle.decode_step(token).unwrap();
        let req = TokenBatchRequest::new(9, 3, vec![token], false);
        let compact = first.run_tokens_step(&mut channel, &plan, Default::default(), 2, &req).unwrap();
        assert_eq!(compact.sampled_token, argmax_token(&next));
        assert!(compact.logits.is_empty() && compact.logits_dtype.is_none());
        for (j, worker) in workers.into_iter().enumerate() {
            let stats = worker.stop_and_join().unwrap();
            assert_eq!((stats.execution_errors, stats.unpack_errors), (0, 0));
            assert_eq!((stats.activations_processed, stats.activations_forwarded), (2, 2));
            assert_eq!(stats.tokens_processed, if j < 3 { 4 } else { 3 });
        }
    }

    #[test]
    fn nemochonk_udp_workers_match_cpu_oracle_per_session_and_wire_dtype() {
        use makepad_ai_llm::{MiniNemoChonk, NemoChonkBackendKind, NemoChonkRuntime, RouterBiasSpace};
        const CPU: NemoChonkBackendKind = NemoChonkBackendKind::CpuOracle;
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let file = Fixture(std::env::temp_dir().join(format!("hub-nemochonk-{}.gguf", std::process::id())));
        MiniNemoChonk::new(RouterBiasSpace::Logit, Some(-20.0)).unwrap().write(&file.0).unwrap();
        let model = LlamaModel::load(&file.0).unwrap();
        let total: u64 = model.gguf.tensors.iter().map(|t| t.size_bytes).sum();
        // Positions 0..=6 cross the fixture's top-4 sparse attention boundary.
        let mut oracle = NemoChonkRuntime::new(&model, CPU, 16, 1).unwrap();
        let (mut expected, mut tokens) = (Vec::new(), vec![3u32, 5, 2]);
        for _ in 0..5 {
            let mut rows = Vec::new();
            for &token in &tokens {
                rows.extend(oracle.decode(0, token).unwrap());
            }
            tokens = vec![argmax_token(&rows[rows.len() - 32..])];
            expected.push(rows);
        }

        let mut sockets: Vec<_> = (0..3).map(|_|
            UdpPipeTransport::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap()).collect();
        let nodes: Vec<_> = sockets.iter().enumerate().map(|(i, s)|
            ClusterNodeSpec::new(format!("stage-{i}"), s.local_addr(),
                if i == 1 { 2. } else { 1. }, 0., 0.)).collect();
        let plan = plan_asymmetric_pp_with_options(&nodes, &ModelLayerCostSpec::uniform(4, 0., 0., 1.),
            PlannerOptions { head_policy: HeadPlacementPolicy::SplitEnds, sort_largest_first: false },
        ).unwrap();
        assert_eq!(plan.iter().map(|a| a.range.end_layer).collect::<Vec<_>>(), [1, 3, 4]);
        let load = |i: usize| NemoChonkStageExecutor::load(&model, plan[i].range, CPU, 16, 2).unwrap();
        let mut first = load(0);
        assert!(spawn_nemochonk_pipe_worker("bad", UdpPipeTransport::bind_addr(
            "127.0.0.1:0".parse().unwrap()).unwrap(), load(0), PipeWorkerConfig::default()).is_err());
        let channel = PipeChannel::new(sockets.remove(0), Default::default());
        let workers: Vec<_> = sockets.into_iter().enumerate().map(|(j, socket)| {
            spawn_nemochonk_pipe_worker(format!("nemochonk-{}", j + 1), socket, load(j + 1),
                PipeWorkerConfig::default()).unwrap()
        }).collect();
        let mut loaded = first.stage_health().unwrap().loaded_weight_bytes;
        for worker in &workers {
            let health = worker.health();
            assert_eq!(health.loaded_weight_bytes + health.skipped_weight_bytes, total);
            loaded += health.loaded_weight_bytes;
        }
        assert_eq!(loaded, total);

        // A slice-local worker ignores a StageConfig for another range.
        let mut probe = PipeChannel::new(
            UdpPipeTransport::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap(), Default::default());
        let moved = StageConfigPayload {
            range: PipelineStageRange { end_layer: 2, ..plan[1].range },
            wire_dtype: ActivationDtype::F32, fp8_group_size: 0, mtu_payload: 0,
            next_stage_addr: None, return_addr: None,
        };
        let hdr = MkpPipeHeader::new(MsgKind::StageConfig, ActivationDtype::F32, 0, 0, 1, 0, 1, 0, 0, 0);
        probe.send_message(plan[1].addr, hdr, &moved.encode()).unwrap();
        let mut sched = MicroBatchScheduler::new(plan.clone(), channel, Default::default()).unwrap();
        sched.configure_workers().unwrap();

        // Two sessions interleave, one per wire dtype, each in its own runtime slot.
        let wires = [ActivationDtype::F32, ActivationDtype::Fp8E4M3];
        let mut reqs: Vec<_> = (1..=2).map(|id| TokenBatchRequest::new(id, 0, vec![3, 5, 2], true)).collect();
        for (step, reference) in expected.iter().enumerate() {
            for (req, wire) in reqs.iter_mut().zip(wires) {
                sched.set_wire_dtype(wire);
                let (out, _) = sched.run_tokens_step(&mut first, std::slice::from_ref(req)).unwrap();
                let logits = &out[0].logits;
                assert_eq!(logits.len(), reference.len());
                if wire == ActivationDtype::F32 {
                    let max = logits.iter().zip(reference).map(|(a, b)| (a - b).abs()).fold(0., f32::max);
                    assert!(max < 2e-3, "step {step} max_abs {max}");
                } else {
                    let cosine = cosine_similarity(logits, reference);
                    assert!(cosine > 0.99, "step {step} cosine {cosine}");
                }
                let token = argmax_token(&reference[reference.len() - 32..]);
                assert_eq!(out[0].sampled_token, token, "step {step} {wire:?}");
                req.seq_pos += req.tokens.len() as u32;
                req.tokens = vec![token];
            }
        }
        // A reset frees the slot for a new session at position zero.
        sched.reset_session(&mut first, 1).unwrap();
        sched.set_wire_dtype(ActivationDtype::F32);
        let req = TokenBatchRequest::new(3, 0, vec![3, 5, 2], false);
        let (out, _) = sched.run_tokens_step(&mut first, std::slice::from_ref(&req)).unwrap();
        assert_eq!(out[0].sampled_token, argmax_token(&expected[0][expected[0].len() - 32..]));
        assert!(out[0].logits.is_empty());
        for (j, worker) in workers.into_iter().enumerate() {
            let stats = worker.stop_and_join().unwrap();
            assert_eq!((stats.execution_errors, stats.unpack_errors), (u64::from(j == 0), 0));
            assert_eq!((stats.stage_configs_applied, stats.sessions_reset), (1, 1));
            assert_eq!((stats.activations_processed, stats.tokens_processed), (11, 17));
            assert_eq!(stats.stage_health.unwrap().active_sessions, 2);
        }
    }

    /// Deterministic stateful 60-layer synthetic transformer executor:
    /// - Performs RMSNorm + orthogonal Givens channel mixing + SiLU residual per layer.
    /// - Maintains per-`(session_id, layer)` running recurrent state so layer-order
    ///   mistakes or cross-session bleed immediately diverge.
    struct StatefulResidualStageExecutor {
        session_state: HashMap<(u64, u32), f32>,
    }

    impl StatefulResidualStageExecutor {
        fn new() -> Self {
            Self {
                session_state: HashMap::new(),
            }
        }
    }

    impl StageExecutor for StatefulResidualStageExecutor {
        fn forward_stage(
            &mut self,
            range: &PipelineStageRange,
            session_id: u64,
            seq_pos: u32,
            hidden: &mut [f32],
        ) -> Result<(), PipelineError> {
            let d = hidden.len();
            if d == 0 {
                return Ok(());
            }
            let session_tag =
                (((session_id as u32).wrapping_mul(2_654_435_761) >> 16) & 0xff) as f32 / 255.0
                    - 0.5;

            for layer in range.start_layer..range.end_layer {
                let mut sum_sq = 0.0f32;
                for &x in hidden.iter() {
                    sum_sq += x * x;
                }
                let inv_rms = 1.0f32 / ((sum_sq / d as f32) + 1e-5).sqrt();

                // Head-sized (64-channel) projection summary feeding the per-session recurrent state
                // (mirrors a real attention/recurrent head rather than amplifying one noisy scalar).
                let probe_start = ((layer as usize) * 37 + (seq_pos as usize) * 13) % d;
                let mut probe_sum = 0.0f32;
                let probe_width = 64usize.min(d);
                for k in 0..probe_width {
                    probe_sum += hidden[(probe_start + k * 7) % d];
                }
                let probe_mean = (probe_sum / probe_width as f32) * inv_rms;
                let state = self.session_state.entry((session_id, layer)).or_insert(0.0);
                *state = *state * 0.85
                    + probe_mean * 0.15
                    + session_tag * 0.05
                    + ((seq_pos as f32) + 1.0) * 0.004;
                let layer_state = *state;

                // Paired orthogonal Givens rotation + bounded SiLU residual keeps
                // activation norms well-conditioned across all 60 layers.
                let angle_base = 0.025f32 * ((((layer * 19 + 5) % 13) as f32) - 6.0) / 6.0;
                let (s_rot, c_rot) = angle_base.sin_cos();

                let pairs = d / 2;
                for p in 0..pairs {
                    let i0 = p * 2;
                    let i1 = i0 + 1;
                    let a = hidden[i0];
                    let b = hidden[i1];
                    let ra = c_rot * a - s_rot * b;
                    let rb = s_rot * a + c_rot * b;

                    let na = ra * inv_rms + layer_state * 0.12;
                    let nb = rb * inv_rms - layer_state * 0.12;
                    let silu_a = na / (1.0 + (-na).exp());
                    let silu_b = nb / (1.0 + (-nb).exp());
                    let phase = (((p as u32).wrapping_add(layer * 7) & 31) as f32 - 15.5) * 0.0008;

                    // Skew-coupled nonlinear residual mirrors cross-channel SwiGLU mixing
                    // without artificial exponential self-amplification across 60 layers.
                    hidden[i0] = ra + 0.012 * silu_b + phase;
                    hidden[i1] = rb - 0.012 * silu_a - phase;
                }
            }
            Ok(())
        }

        fn reset_session(&mut self, session_id: u64) -> Result<(), PipelineError> {
            self.session_state.retain(|&(sid, _), _| sid != session_id);
            Ok(())
        }
    }

    fn synthetic_hidden(dim: usize, seed: u64) -> Vec<f32> {
        let mut s = seed;
        let mut next_u01 = || -> f64 {
            s = s
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((s >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0)
        };
        let mut out = Vec::with_capacity(dim);
        while out.len() < dim {
            let u1 = next_u01();
            let u2 = next_u01();
            let r = (-2.0 * u1.ln()).sqrt();
            let theta = 2.0 * std::f64::consts::PI * u2;
            out.push((r * theta.cos()) as f32);
            if out.len() < dim {
                out.push((r * theta.sin()) as f32);
            }
        }
        out
    }

    fn plan_248gb_seven_stages(addrs: &[SocketAddr; 7]) -> Vec<makepad_ai_llm::pipeline::StageAssignment> {
        let vrams = [96.0, 32.0, 24.0, 24.0, 24.0, 24.0, 24.0];
        let ids = [
            "stage-a", "stage-b", "stage-c", "stage-d", "stage-e", "stage-f", "stage-g",
        ];
        let nodes: Vec<ClusterNodeSpec> = (0..7)
            .map(|i| ClusterNodeSpec::new(ids[i], addrs[i], vrams[i], 0.0, 0.0))
            .collect();
        let plan = plan_asymmetric_pp(&nodes, &ModelLayerCostSpec::minimax_m3_iq4_xs()).unwrap();
        let counts: Vec<u32> = plan.iter().map(|s| s.range.layer_count()).collect();
        assert_eq!(counts, vec![24, 8, 6, 6, 6, 6, 4]);
        plan
    }

    fn full_60l_range() -> PipelineStageRange {
        PipelineStageRange {
            stage_idx: 0,
            total_stages: 1,
            start_layer: 0,
            end_layer: 60,
            has_embed: true,
            has_head: true,
        }
    }

    #[test]
    fn seven_stage_inproc_f32_bit_identical_and_fp8_six_hop_parity() {
        const DIM: usize = 6144;
        let bus = InProcPipeBus::new();
        let addrs: [SocketAddr; 7] = std::array::from_fn(|i| {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, (i + 1) as u8)), 9400 + i as u16)
        });
        let plan = plan_248gb_seven_stages(&addrs);

        let tr0 = bus.register(addrs[0]).unwrap();
        let mut workers = Vec::with_capacity(6);
        for i in 1..7 {
            let tr = bus.register(addrs[i]).unwrap();
            let wcfg = PipeWorkerConfig {
                poll_interval: Duration::from_millis(1),
                ..PipeWorkerConfig::default()
            };
            workers.push(
                spawn_pipe_worker(
                    format!("pipe-inproc-s{}", i),
                    tr,
                    StatefulResidualStageExecutor::new(),
                    wcfg,
                )
                .unwrap(),
            );
        }

        let mut sched = MicroBatchScheduler::new(
            plan,
            PipeChannel::new(tr0, PipeChannelConfig::default()),
            MicroBatchSchedulerConfig {
                micro_batch_count: 1,
                wire_dtype: ActivationDtype::F32,
                fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
                step_timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        sched.configure_workers().unwrap();

        let mut stage0_exec = StatefulResidualStageExecutor::new();
        let mut ref_exec = StatefulResidualStageExecutor::new();
        let full = full_60l_range();

        // 1) F32 wire mode: 7 asymmetric stages (24/8/6/6/6/6/4) must be bit-identical
        //    to the single-node 60-layer reference across 3 stateful decode steps.
        let mut step0_ref_saved = Vec::new();
        for seq_pos in 0..3u32 {
            let init = synthetic_hidden(DIM, 0x1000 + seq_pos as u64);
            let mut ref_out = init.clone();
            ref_exec.forward_stage(&full, 42, seq_pos, &mut ref_out).unwrap();
            if seq_pos == 0 {
                step0_ref_saved = ref_out.clone();
            }

            let mut items = vec![MicroBatchItem::new(42, seq_pos, 1, DIM as u16, init)];
            let stats = sched.run_step(&mut stage0_exec, &mut items).unwrap();
            assert_eq!(stats.micro_batches, 1);
            assert_eq!(stats.tokens, 1);
            for (idx, (got, expected)) in items[0].hidden.iter().zip(ref_out.iter()).enumerate() {
                assert_eq!(
                    got.to_bits(),
                    expected.to_bits(),
                    "F32 bit mismatch at seq_pos {} dim {}",
                    seq_pos,
                    idx
                );
            }
        }

        // 2) ResetSession clears per-session state on all 7 stages and reproduces step 0 bit-exact.
        sched.reset_session(&mut stage0_exec, 42).unwrap();
        let init0 = synthetic_hidden(DIM, 0x1000);
        let mut items = vec![MicroBatchItem::new(42, 0, 1, DIM as u16, init0)];
        sched.run_step(&mut stage0_exec, &mut items).unwrap();
        for (got, expected) in items[0].hidden.iter().zip(step0_ref_saved.iter()) {
            assert_eq!(got.to_bits(), expected.to_bits());
        }

        // 3) Fp8E4M3 wire mode across 6 FP8 hops: cosine similarity > 0.998 vs 60-layer F32 ref.
        sched.set_wire_dtype(ActivationDtype::Fp8E4M3);
        let fp8_init = synthetic_hidden(DIM, 0x2000);
        let mut fp8_ref_exec = StatefulResidualStageExecutor::new();
        let mut fp8_ref = fp8_init.clone();
        fp8_ref_exec.forward_stage(&full, 77, 0, &mut fp8_ref).unwrap();

        let mut fp8_items = vec![MicroBatchItem::new(77, 0, 1, DIM as u16, fp8_init)];
        let fp8_step = sched.run_step(&mut stage0_exec, &mut fp8_items).unwrap();
        assert!(fp8_items[0].hidden.iter().all(|v| v.is_finite()));
        let cos = cosine_similarity(&fp8_items[0].hidden, &fp8_ref);
        assert!(
            cos > 0.998,
            "expected 6-hop FP8 cosine similarity > 0.998, got {:.6}",
            cos
        );
        println!(
            "[mkppipe-inproc-7stage] d={} f32_bit_diffs=0 fp8_6hop_cos={:.6} wire_bytes={} hop0_wire_us={}",
            DIM, cos, fp8_step.bytes_sent, fp8_step.wire_hop_us
        );
        // Stage 0 -> Stage 1 FP8 payload is 6,240 B + 5 * 44 B headers = 6,460 B total wire bytes.
        assert_eq!(fp8_step.bytes_sent, (6_240 + 5 * 44) as u64);

        for worker in workers {
            let wstats = worker.stop_and_join().unwrap();
            assert_eq!(wstats.stage_configs_applied, 1);
            assert_eq!(wstats.sessions_reset, 1);
            assert_eq!(wstats.activations_processed, 5);
            assert_eq!(wstats.activations_forwarded, 5);
            assert_eq!(wstats.unpack_errors, 0);
            assert_eq!(wstats.execution_errors, 0);
        }
    }

    #[test]
    fn seven_stage_real_udp_f32_bit_identical_fp8_and_micro_batched_four_sessions() {
        const DIM: usize = 6144;
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

        // Bind 7 real localhost UDP sockets on ephemeral OS ports.
        let mut transports: Vec<UdpPipeTransport> = (0..7)
            .map(|_| UdpPipeTransport::bind_addr(loopback).unwrap())
            .collect();
        let addrs: [SocketAddr; 7] = std::array::from_fn(|i| transports[i].local_addr());
        let plan = plan_248gb_seven_stages(&addrs);

        let tr0 = transports.remove(0);
        let mut workers = Vec::with_capacity(6);
        for (offset, tr) in transports.into_iter().enumerate() {
            let stage_idx = offset + 1;
            let wcfg = PipeWorkerConfig {
                poll_interval: Duration::from_millis(1),
                ..PipeWorkerConfig::default()
            };
            workers.push(
                spawn_pipe_worker(
                    format!("pipe-udp-s{}", stage_idx),
                    tr,
                    StatefulResidualStageExecutor::new(),
                    wcfg,
                )
                .unwrap(),
            );
        }

        let mut sched = MicroBatchScheduler::new(
            plan,
            PipeChannel::new(tr0, PipeChannelConfig::default()),
            MicroBatchSchedulerConfig {
                micro_batch_count: 4,
                wire_dtype: ActivationDtype::F32,
                fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
                step_timeout: Duration::from_secs(10),
            },
        )
        .unwrap();
        sched.configure_workers().unwrap();

        let mut stage0_exec = StatefulResidualStageExecutor::new();
        let mut ref_exec = StatefulResidualStageExecutor::new();
        let full = full_60l_range();

        // Part A: M = 4 concurrent sessions over 7 real UDP stages in F32 mode ->
        // bit-identical parity and zero cross-session bleed across 2 steps.
        let sessions = [101u64, 202, 303, 404];
        for step_idx in 0..2u32 {
            let mut items = Vec::with_capacity(4);
            let mut refs = Vec::with_capacity(4);
            for (s_i, &sid) in sessions.iter().enumerate() {
                let seq_pos = step_idx + (s_i as u32) * 5;
                let init = synthetic_hidden(DIM, 0x5000 + sid * 31 + step_idx as u64);
                let mut r = init.clone();
                ref_exec.forward_stage(&full, sid, seq_pos, &mut r).unwrap();
                refs.push(r);
                items.push(MicroBatchItem::new(sid, seq_pos, 1, DIM as u16, init));
            }

            let step_stats = sched.run_step(&mut stage0_exec, &mut items).unwrap();
            assert_eq!(step_stats.micro_batches, 4);
            assert_eq!(step_stats.tokens, 4);
            assert!(step_stats.bytes_sent > 0);
            assert!(step_stats.bytes_received > 0);

            for (s_i, (item, expected)) in items.iter().zip(refs.iter()).enumerate() {
                for (d_i, (got, exp)) in item.hidden.iter().zip(expected.iter()).enumerate() {
                    assert_eq!(
                        got.to_bits(),
                        exp.to_bits(),
                        "UDP F32 mismatch session {} step {} dim {}",
                        sessions[s_i],
                        step_idx,
                        d_i
                    );
                }
            }
        }

        // Part B: Same 7-stage real UDP pipeline with M = 4 concurrent sessions in Fp8E4M3 mode ->
        // every session maintains > 0.998 cosine similarity vs its independent 60-layer F32 reference.
        sched.set_wire_dtype(ActivationDtype::Fp8E4M3);
        let fp8_sessions = [501u64, 602, 703, 804];
        let mut fp8_ref_exec = StatefulResidualStageExecutor::new();
        let mut fp8_items = Vec::with_capacity(4);
        let mut fp8_refs = Vec::with_capacity(4);
        for (s_i, &sid) in fp8_sessions.iter().enumerate() {
            let seq_pos = (s_i as u32) * 3;
            let init = synthetic_hidden(DIM, 0x9000 + sid * 17);
            let mut r = init.clone();
            fp8_ref_exec
                .forward_stage(&full, sid, seq_pos, &mut r)
                .unwrap();
            fp8_refs.push(r);
            fp8_items.push(MicroBatchItem::new(sid, seq_pos, 1, DIM as u16, init));
        }

        let fp8_step = sched.run_step(&mut stage0_exec, &mut fp8_items).unwrap();
        assert_eq!(fp8_step.micro_batches, 4);
        assert_eq!(fp8_step.tokens, 4);
        let mut min_fp8_cos = 1.0f64;
        for (s_i, (item, expected)) in fp8_items.iter().zip(fp8_refs.iter()).enumerate() {
            let cos = cosine_similarity(&item.hidden, expected);
            min_fp8_cos = min_fp8_cos.min(cos);
            assert!(
                cos > 0.998,
                "UDP 7-stage FP8 session {} cosine similarity {:.6} <= 0.998",
                fp8_sessions[s_i],
                cos
            );
        }

        let telem = sched.telemetry();
        println!(
            "[mkppipe-udp-7stage] d={} M=4 f32_bit_diffs=0 fp8_6hop_min_cos={:.6} fp8_wall_us={} avg_hop_wire_us={:.1} agg_tok_s={:.1}",
            DIM,
            min_fp8_cos,
            fp8_step.wall_us,
            telem.avg_hop_wire_us(),
            telem.aggregate_tok_per_sec()
        );
        assert_eq!(telem.total_steps, 3);
        assert_eq!(telem.total_micro_batches, 12);
        assert_eq!(telem.total_tokens, 12);
        assert_eq!(telem.total_hops, 12 * 7);
        assert!(telem.aggregate_tok_per_sec() > 0.0);

        for worker in workers {
            let wstats = worker.stop_and_join().unwrap();
            assert_eq!(wstats.stage_configs_applied, 1);
            assert_eq!(wstats.activations_processed, 12);
            assert_eq!(wstats.activations_forwarded, 12);
            assert_eq!(wstats.unpack_errors, 0);
            assert_eq!(wstats.execution_errors, 0);
        }
    }

    #[test]
    fn pipe_worker_replies_to_heartbeat_and_stops_cleanly() {
        let bus = InProcPipeBus::new();
        let coord_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)), 9500);
        let worker_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 21)), 9501);
        let coord_t = bus.register(coord_addr).unwrap();
        let worker_t = bus.register(worker_addr).unwrap();

        let worker = spawn_pipe_worker(
            "pipe-heartbeat",
            worker_t,
            StatefulResidualStageExecutor::new(),
            PipeWorkerConfig {
                initial_stage: Some(PipelineStageRange {
                    stage_idx: 3,
                    total_stages: 7,
                    start_layer: 38,
                    end_layer: 44,
                    has_embed: false,
                    has_head: false,
                }),
                poll_interval: Duration::from_millis(1),
                ..PipeWorkerConfig::default()
            },
        )
        .unwrap();

        let mut ch = PipeChannel::new(coord_t, PipeChannelConfig::default());
        // Sidebands share the activation dispatch tag, but this worker has
        // never opted into CED. Neither may enter its hidden-state path.
        for kind in [makepad_ai_llm::pipeline::SidebandKind::TokenPrefetch,
            makepad_ai_llm::pipeline::SidebandKind::CedKvDelta]
        {
            let header = MkpPipeHeader::new(kind, ActivationDtype::F32, 0, 5, 1, 0, 3, 0, 1, 0);
            ch.send_message(worker_addr, header, &[0; 20]).unwrap();
        }
        let ping = MkpPipeHeader::new(
            MsgKind::Heartbeat,
            ActivationDtype::Fp8E4M3,
            0,
            0,
            1,
            0,
            3,
            0,
            0,
            0,
        );
        ch.send_message(worker_addr, ping, &[]).unwrap();
        let pong = ch
            .recv_message(Duration::from_secs(2))
            .unwrap()
            .expect("expected heartbeat reply");
        assert_eq!(pong.header.msg_kind, MsgKind::Heartbeat);
        assert_eq!(pong.header.stage_idx, 3);

        let stats = worker.stop_and_join().unwrap();
        assert_eq!(stats.heartbeats_replied, 1);
        assert_eq!((stats.execution_errors, stats.unpack_errors, stats.activations_processed), (2, 0, 0));
    }

    // -----------------------------------------------------------------------
    // Synthetic 3-shard MiniMax-M3 GGUF v3 fixture & live UDP loopback tests
    // -----------------------------------------------------------------------

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "makepad-pipe-minimax-{}-{}-{}",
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

    struct Lcg(u64);
    impl Lcg {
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

    enum TestGgufKv {
        Str(&'static str, String),
        U16(&'static str, u16),
        U32(String, u32),
        U64(&'static str, u64),
        F32(String, f32),
    }

    fn write_gguf_v3_f32_file(
        path: &Path,
        kvs: &[TestGgufKv],
        tensors: &[(&str, Vec<u64>, Vec<f32>)],
    ) {
        const ALIGN: usize = 32;
        fn push_str(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        fn pad_to(out: &mut Vec<u8>, align: usize) {
            let rem = out.len() % align;
            if rem != 0 {
                out.resize(out.len() + (align - rem), 0);
            }
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&(tensors.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(kvs.len() as u64).to_le_bytes());

        for kv in kvs {
            match kv {
                TestGgufKv::Str(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&8u32.to_le_bytes());
                    push_str(&mut buf, v);
                }
                TestGgufKv::U16(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&2u32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestGgufKv::U32(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&4u32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestGgufKv::U64(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&10u32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestGgufKv::F32(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&6u32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
        }

        let mut rel_offset = 0usize;
        for (name, dims, vals) in tensors {
            let rem = rel_offset % ALIGN;
            if rem != 0 {
                rel_offset += ALIGN - rem;
            }
            push_str(&mut buf, name);
            buf.extend_from_slice(&(dims.len() as u32).to_le_bytes());
            for &d in dims {
                buf.extend_from_slice(&d.to_le_bytes());
            }
            buf.extend_from_slice(&0u32.to_le_bytes()); // GGML_TYPE_F32
            buf.extend_from_slice(&(rel_offset as u64).to_le_bytes());
            rel_offset += vals.len() * 4;
        }

        pad_to(&mut buf, ALIGN);
        let data_start = buf.len();
        for (_, _, vals) in tensors {
            let cur_rel = buf.len() - data_start;
            let rem = cur_rel % ALIGN;
            if rem != 0 {
                buf.resize(buf.len() + (ALIGN - rem), 0);
            }
            for &v in vals {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
        std::fs::write(path, &buf).expect("write synthetic GGUF shard");
    }

    /// Build a 3-shard synthetic MiniMax-M3 GGUF matching `L7`'s architecture:
    /// 6 layers = 2 dense + 4 MoE (`16+1`, `top_k = 4`), `d = 64`, `8Q/2KV` (`head_dim = 16`),
    /// partial RoPE 0.5 (`rope_dim = 8`), QK-Norm, e-score router bias, MSA, and DSpark MTP.
    fn write_three_shard_minimax_gguf(dir: &Path, seed: u64) -> PathBuf {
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

        let mut rng = Lcg(seed);
        let ones = |n: usize| vec![1.0f32; n];
        let mut all: Vec<(String, Vec<u64>, Vec<f32>)> = Vec::new();
        let mut push = |name: String, dims: Vec<u64>, vals: Vec<f32>| {
            all.push((name, dims, vals));
        };

        let emb_vals = rng.vec(d * vocab, 0.30);
        push("token_embd.weight".into(), vec![d as u64, vocab as u64], emb_vals.clone());
        push("output_norm.weight".into(), vec![d as u64], ones(d));
        push("output.weight".into(), vec![d as u64, vocab as u64], rng.vec(d * vocab, 0.25));

        for l in 0..n_layers {
            let p = format!("blk.{l}");
            push(format!("{p}.attn_norm.weight"), vec![d as u64], ones(d));
            push(format!("{p}.ffn_norm.weight"), vec![d as u64], ones(d));
            push(format!("{p}.attn_q.weight"), vec![d as u64, q_out as u64], rng.vec(d * q_out, 0.12));
            push(format!("{p}.attn_k.weight"), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
            push(format!("{p}.attn_v.weight"), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
            push(format!("{p}.attn_output.weight"), vec![q_out as u64, d as u64], rng.vec(q_out * d, 0.12));
            push(format!("{p}.attn_q_norm.weight"), vec![head_dim as u64], ones(head_dim));
            push(format!("{p}.attn_k_norm.weight"), vec![head_dim as u64], ones(head_dim));

            if l < n_dense {
                push(format!("{p}.ffn_gate.weight"), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
                push(format!("{p}.ffn_up.weight"), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
                push(format!("{p}.ffn_down.weight"), vec![ff_dense as u64, d as u64], rng.vec(ff_dense * d, 0.12));
            } else {
                push(format!("{p}.ffn_gate_inp.weight"), vec![d as u64, n_experts as u64], rng.vec(d * n_experts, 0.2));
                push(format!("{p}.exp_probs_b.bias"), vec![n_experts as u64], rng.vec(n_experts, 0.05));
                push(
                    format!("{p}.ffn_gate_exps.weight"),
                    vec![d as u64, ff_moe as u64, n_experts as u64],
                    rng.vec(d * ff_moe * n_experts, 0.1),
                );
                push(
                    format!("{p}.ffn_up_exps.weight"),
                    vec![d as u64, ff_moe as u64, n_experts as u64],
                    rng.vec(d * ff_moe * n_experts, 0.1),
                );
                push(
                    format!("{p}.ffn_down_exps.weight"),
                    vec![ff_moe as u64, d as u64, n_experts as u64],
                    rng.vec(ff_moe * d * n_experts, 0.1),
                );
                push(format!("{p}.ffn_gate_shexp.weight"), vec![d as u64, ff_moe as u64], rng.vec(d * ff_moe, 0.1));
                push(format!("{p}.ffn_up_shexp.weight"), vec![d as u64, ff_moe as u64], rng.vec(d * ff_moe, 0.1));
                push(format!("{p}.ffn_down_shexp.weight"), vec![ff_moe as u64, d as u64], rng.vec(ff_moe * d, 0.1));
            }
        }

        // DSpark MTP with dedicated embedding table so Stage 2 drafts locally.
        push("dspark.embed_tokens.weight".into(), vec![d as u64, vocab as u64], emb_vals);
        push("dspark.enorm.weight".into(), vec![d as u64], ones(d));
        push("dspark.hnorm.weight".into(), vec![d as u64], ones(d));
        push("dspark.eh_proj.weight".into(), vec![(2 * d) as u64, d as u64], rng.vec(2 * d * d, 0.1));
        push("dspark.blk.0.attn_norm.weight".into(), vec![d as u64], ones(d));
        push("dspark.blk.0.ffn_norm.weight".into(), vec![d as u64], ones(d));
        push("dspark.blk.0.attn_q.weight".into(), vec![d as u64, q_out as u64], rng.vec(d * q_out, 0.12));
        push("dspark.blk.0.attn_k.weight".into(), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
        push("dspark.blk.0.attn_v.weight".into(), vec![d as u64, kv_out as u64], rng.vec(d * kv_out, 0.12));
        push("dspark.blk.0.attn_output.weight".into(), vec![q_out as u64, d as u64], rng.vec(q_out * d, 0.12));
        push("dspark.blk.0.attn_q_norm.weight".into(), vec![head_dim as u64], ones(head_dim));
        push("dspark.blk.0.attn_k_norm.weight".into(), vec![head_dim as u64], ones(head_dim));
        push("dspark.blk.0.ffn_gate.weight".into(), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
        push("dspark.blk.0.ffn_up.weight".into(), vec![d as u64, ff_dense as u64], rng.vec(d * ff_dense, 0.12));
        push("dspark.blk.0.ffn_down.weight".into(), vec![ff_dense as u64, d as u64], rng.vec(ff_dense * d, 0.12));
        push("dspark.head_norm.weight".into(), vec![d as u64], ones(d));
        push("dspark.head.weight".into(), vec![d as u64, vocab as u64], rng.vec(d * vocab, 0.15));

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
                s0.push((name, item.1.clone(), item.2.clone()));
            } else if name.starts_with("blk.2.") || name.starts_with("blk.3.") {
                s1.push((name, item.1.clone(), item.2.clone()));
            } else {
                s2.push((name, item.1.clone(), item.2.clone()));
            }
        }

        let arch = "minimax_m3";
        let kv0 = vec![
            TestGgufKv::Str("general.architecture", arch.to_owned()),
            TestGgufKv::U32(format!("{arch}.block_count"), n_layers as u32),
            TestGgufKv::U32(format!("{arch}.leading_dense_block_count"), n_dense as u32),
            TestGgufKv::U32(format!("{arch}.context_length"), 4096),
            TestGgufKv::U32(format!("{arch}.embedding_length"), d as u32),
            TestGgufKv::U32(format!("{arch}.feed_forward_length"), ff_dense as u32),
            TestGgufKv::U32(format!("{arch}.attention.head_count"), n_head as u32),
            TestGgufKv::U32(format!("{arch}.attention.head_count_kv"), n_head_kv as u32),
            TestGgufKv::U32(format!("{arch}.attention.key_length"), head_dim as u32),
            TestGgufKv::U32(format!("{arch}.attention.value_length"), head_dim as u32),
            TestGgufKv::U32(format!("{arch}.rope.dimension_count"), rope_dim as u32),
            TestGgufKv::F32(format!("{arch}.rope.freq_base"), 10_000_000.0),
            TestGgufKv::F32(format!("{arch}.attention.layer_norm_rms_epsilon"), 1e-6),
            TestGgufKv::U32(format!("{arch}.expert_count"), n_experts as u32),
            TestGgufKv::U32(format!("{arch}.expert_used_count"), top_k as u32),
            TestGgufKv::U32(format!("{arch}.expert_shared_count"), 1),
            TestGgufKv::U32(format!("{arch}.expert_feed_forward_length"), ff_moe as u32),
            TestGgufKv::U32(format!("{arch}.expert_shared_feed_forward_length"), ff_moe as u32),
            TestGgufKv::U32(format!("{arch}.msa.block_size"), 4),
            TestGgufKv::U32(format!("{arch}.msa.top_k_blocks"), 2),
            TestGgufKv::U32(format!("{arch}.msa.local_window"), 8),
            TestGgufKv::U32(format!("{arch}.msa.sink_blocks"), 1),
            TestGgufKv::U32(format!("{arch}.msa.dense_threshold"), 16),
            TestGgufKv::U32(format!("{arch}.nextn_predict_layers"), 1),
            TestGgufKv::U32(format!("{arch}.dspark.draft_layers"), 1),
            TestGgufKv::U32(format!("{arch}.dspark.vocab_size"), 0),
            TestGgufKv::U16("split.no", 0),
            TestGgufKv::U16("split.count", 3),
            TestGgufKv::U64("split.tensors.count", total_tensors),
        ];
        let kv1 = vec![
            TestGgufKv::U16("split.no", 1),
            TestGgufKv::U16("split.count", 3),
            TestGgufKv::U64("split.tensors.count", total_tensors),
        ];
        let kv2 = vec![
            TestGgufKv::U16("split.no", 2),
            TestGgufKv::U16("split.count", 3),
            TestGgufKv::U64("split.tensors.count", total_tensors),
        ];

        let p0 = dir.join("minimax-pipe-00001-of-00003.gguf");
        let p1 = dir.join("minimax-pipe-00002-of-00003.gguf");
        let p2 = dir.join("minimax-pipe-00003-of-00003.gguf");
        write_gguf_v3_f32_file(&p0, &kv0, &s0);
        write_gguf_v3_f32_file(&p1, &kv1, &s1);
        write_gguf_v3_f32_file(&p2, &kv2, &s2);
        p0
    }

    fn argmax_token(logits: &[f32]) -> u32 {
        let mut best_i = 0usize;
        let mut best_v = f32::NEG_INFINITY;
        for (i, &v) in logits.iter().enumerate() {
            if v > best_v {
                best_v = v;
                best_i = i;
            }
        }
        best_i as u32
    }

    fn plan_three_stage_six_layer(addrs: &[SocketAddr; 3]) -> Vec<StageAssignment> {
        let nodes = vec![
            ClusterNodeSpec::new("stage-0", addrs[0], 24.0, 0.0, 0.0),
            ClusterNodeSpec::new("stage-1", addrs[1], 24.0, 0.0, 0.0),
            ClusterNodeSpec::new("stage-2", addrs[2], 24.0, 0.0, 0.0),
        ];
        let model = ModelLayerCostSpec::uniform(6, 1.0, 1.0, 3.0);
        let plan = plan_asymmetric_pp(&nodes, &model).unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].range.start_layer, 0);
        assert_eq!(plan[0].range.end_layer, 2);
        assert!(plan[0].range.has_embed && !plan[0].range.has_head);
        assert_eq!(plan[1].range.start_layer, 2);
        assert_eq!(plan[1].range.end_layer, 4);
        assert!(!plan[1].range.has_embed && !plan[1].range.has_head);
        assert_eq!(plan[2].range.start_layer, 4);
        assert_eq!(plan[2].range.end_layer, 6);
        assert!(!plan[2].range.has_embed && plan[2].range.has_head);
        plan
    }

    #[test]
    fn three_stage_udp_minimax_m3_f32_exact_and_fp8_autoregressive_parity() {
        let dir = TempDir::new("udp-parity");
        let shard0 = write_three_shard_minimax_gguf(&dir.0, 0x2026_1213_0088_0001);
        let model = LlamaModel::load(&shard0).unwrap();
        let mut full_f32 = MiniMaxM3Runtime::load_full(&model, true).unwrap();
        let mut full_fp8 = MiniMaxM3Runtime::load_full(&model, true).unwrap();

        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let mut transports: Vec<UdpPipeTransport> = (0..3)
            .map(|_| UdpPipeTransport::bind_addr(loopback).unwrap())
            .collect();
        let addrs: [SocketAddr; 3] = std::array::from_fn(|i| transports[i].local_addr());
        let plan = plan_three_stage_six_layer(&addrs);

        let tr0 = transports.remove(0);
        let tr1 = transports.remove(0);
        let tr2 = transports.remove(0);

        let mut s0_exec = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 0)
            .unwrap()
            .build_executor()
            .unwrap();
        let w1 = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 1)
            .unwrap()
            .with_poll_interval(Duration::from_millis(1))
            .spawn_with_transport("minimax-udp-s1", tr1)
            .unwrap();
        let w2 = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 2)
            .unwrap()
            .with_dspark_draft_len(2)
            .with_poll_interval(Duration::from_millis(1))
            .spawn_with_transport("minimax-udp-s2", tr2)
            .unwrap();

        // Verify 0 bytes of non-local layer weights loaded on every stage.
        let h1_init = w1.health();
        let h2_init = w2.health();
        assert_eq!(s0_exec.role(), StageRole::First);
        assert!(s0_exec.has_tensor("token_embd.weight"));
        assert!(!s0_exec.has_tensor("blk.2.attn_q.weight"));
        assert!(!s0_exec.has_tensor("output.weight"));
        assert_eq!(s0_exec.runtime().weights().ctx.ro_regions().len(), 1);
        assert!(h1_init.loaded_weight_bytes > 0 && h1_init.skipped_weight_bytes > 0);
        assert!(h2_init.loaded_weight_bytes > 0 && h2_init.skipped_weight_bytes > 0);
        assert!(h2_init.has_dspark_mtp);
        assert_eq!(
            s0_exec.loaded_weight_bytes() as u64
                + h1_init.loaded_weight_bytes
                + h2_init.loaded_weight_bytes,
            full_f32.loaded_weight_bytes() as u64,
            "3 UDP stages must partition 100% of weights with 0 skipped-layer bytes loaded"
        );

        let mut sched = MicroBatchScheduler::new(
            plan.clone(),
            PipeChannel::new(tr0, PipeChannelConfig::default()),
            MicroBatchSchedulerConfig {
                micro_batch_count: 1,
                wire_dtype: ActivationDtype::F32,
                fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
                step_timeout: Duration::from_secs(10),
            },
        )
        .unwrap();
        sched.configure_workers().unwrap();

        // 1) F32 exact mode: prefill 3 tokens + 4 autoregressive decode steps (5 steps total).
        let vocab = full_f32.vocab_size();
        let mut cur_tokens = vec![3u32, 17, 42];
        let mut pos = 0u32;
        let mut f32_max_abs_diff = 0.0f32;
        let mut f32_generated = Vec::new();
        for step in 0..5usize {
            let ref_out = full_f32.forward_tokens(&cur_tokens, pos as usize).unwrap();
            let (outs, _) = sched
                .run_tokens_step(
                    &mut s0_exec,
                    &[TokenBatchRequest::new(101, pos, cur_tokens.clone(), true)],
                )
                .unwrap();
            let got = &outs[0];
            assert_eq!(got.logits.len(), ref_out.logits.len());
            for (&a, &b) in got.logits.iter().zip(&ref_out.logits) {
                assert!(a.is_finite() && b.is_finite());
                f32_max_abs_diff = f32_max_abs_diff.max((a - b).abs());
            }
            assert!(
                f32_max_abs_diff < 1e-4,
                "F32 UDP parity failed at step {step}: max_abs_diff={f32_max_abs_diff}"
            );
            let ref_tok = argmax_token(&ref_out.logits[(cur_tokens.len() - 1) * vocab..]);
            assert_eq!(got.sampled_token, ref_tok, "F32 greedy token mismatch at step {step}");
            assert_eq!(got.draft_tokens.len(), 2);
            assert!(got.draft_tokens.iter().all(|&t| (t as usize) < vocab));
            f32_generated.push(got.sampled_token);

            pos += cur_tokens.len() as u32;
            cur_tokens = vec![got.sampled_token];
        }

        // 2) FP8 E4M3 mode: prefill 3 tokens + 4 autoregressive decode steps (5 steps total).
        sched.set_wire_dtype(ActivationDtype::Fp8E4M3);
        let mut fp8_tokens = vec![3u32, 17, 42];
        let mut fp8_pos = 0u32;
        let mut fp8_min_cos = 1.0f64;
        let mut fp8_generated = Vec::new();
        for step in 0..5usize {
            let ref_out = full_fp8.forward_tokens(&fp8_tokens, fp8_pos as usize).unwrap();
            let (outs, _) = sched
                .run_tokens_step(
                    &mut s0_exec,
                    &[TokenBatchRequest::new(202, fp8_pos, fp8_tokens.clone(), true)],
                )
                .unwrap();
            let got = &outs[0];
            assert_eq!(got.logits.len(), ref_out.logits.len());
            let cos = cosine_similarity(&got.logits, &ref_out.logits);
            fp8_min_cos = fp8_min_cos.min(cos);
            assert!(
                cos > 0.99,
                "FP8 UDP cosine similarity too low at step {step}: {cos:.6}"
            );
            let ref_tok = argmax_token(&ref_out.logits[(fp8_tokens.len() - 1) * vocab..]);
            assert_eq!(
                got.sampled_token, ref_tok,
                "FP8 greedy argmax token mismatch at step {step}"
            );
            fp8_generated.push(got.sampled_token);

            fp8_pos += fp8_tokens.len() as u32;
            fp8_tokens = vec![got.sampled_token];
        }
        assert_eq!(fp8_generated, f32_generated);

        // 3) Compact token-only return in FP8 mode (`return_logits = false`):
        //    Stage 2 returns 12 B header + 2*4 B DSpark drafts = 20 bytes total!
        let ref_compact = full_fp8
            .forward_tokens(&fp8_tokens, fp8_pos as usize)
            .unwrap();
        let (compact_outs, compact_step) = sched
            .run_tokens_step(
                &mut s0_exec,
                &[TokenBatchRequest::new(202, fp8_pos, fp8_tokens.clone(), false)],
            )
            .unwrap();
        let compact_ref_tok = argmax_token(&ref_compact.logits);
        assert_eq!(compact_outs[0].sampled_token, compact_ref_tok);
        assert!(compact_outs[0].logits.is_empty());
        assert_eq!(compact_outs[0].draft_tokens.len(), 2);
        assert_eq!(compact_step.bytes_received, 20);

        // 4) Inspect live health/telemetry while workers are still running.
        let h1 = w1.health();
        let h2 = w2.health();
        assert!(h1.running && h2.running);
        assert_eq!(h1.stage, Some(plan[1].range));
        assert_eq!(h2.stage, Some(plan[2].range));
        assert_eq!(h1.layer_count(), 2);
        assert_eq!(h2.layer_count(), 2);
        assert_eq!(h1.tokens_processed, 15);
        assert_eq!(h2.tokens_processed, 15);
        assert!(h1.tokens_per_sec() > 0.0);
        assert!(h2.tokens_per_sec() > 0.0);
        assert!(h1.fp8_scale_stats.packets_quantized >= 6);
        assert!(h1.fp8_scale_stats.max_scale() > 0.0);
        assert!(h1.fp8_scale_stats.mean_scale() > 0.0);
        assert_eq!(h2.dspark_drafts_generated, 22);
        assert_eq!(h1.unpack_errors, 0);
        assert_eq!(h1.execution_errors, 0);
        assert_eq!(h2.unpack_errors, 0);
        assert_eq!(h2.execution_errors, 0);

        let sched_fp8 = sched.fp8_scale_stats();
        assert!(sched_fp8.packets_quantized >= 6);
        assert!(sched_fp8.max_scale() > 0.0);

        println!(
            "[MiniMax-M3-udp-3stage] f32_max_abs_diff={:.2e} fp8_min_cos={:.6} tokens_matched={} compact_rx_bytes={} s1_fp8_mean_scale={:.5} s2_tok_s={:.1}",
            f32_max_abs_diff,
            fp8_min_cos,
            fp8_generated.len(),
            compact_step.bytes_received,
            h1.fp8_scale_stats.mean_scale(),
            h2.tokens_per_sec(),
        );

        let st1 = w1.stop_and_join().unwrap();
        let st2 = w2.stop_and_join().unwrap();
        assert_eq!(st1.unpack_errors, 0);
        assert_eq!(st1.execution_errors, 0);
        assert_eq!(st2.unpack_errors, 0);
        assert_eq!(st2.execution_errors, 0);
        assert_eq!(st1.tokens_processed, 15);
        assert_eq!(st2.tokens_processed, 15);
    }

    #[test]
    fn three_stage_udp_minimax_m3_micro_batching_two_concurrent_sessions() {
        let dir = TempDir::new("udp-microbatch");
        let shard0 = write_three_shard_minimax_gguf(&dir.0, 0x2026_1213_0088_0002);
        let model = LlamaModel::load(&shard0).unwrap();

        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let mut transports: Vec<UdpPipeTransport> = (0..3)
            .map(|_| UdpPipeTransport::bind_addr(loopback).unwrap())
            .collect();
        let addrs: [SocketAddr; 3] = std::array::from_fn(|i| transports[i].local_addr());
        let plan = plan_three_stage_six_layer(&addrs);

        let tr0 = transports.remove(0);
        let tr1 = transports.remove(0);
        let tr2 = transports.remove(0);

        let mut s0_exec = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 0)
            .unwrap()
            .build_executor()
            .unwrap();
        let w1 = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 1)
            .unwrap()
            .with_poll_interval(Duration::from_millis(1))
            .spawn_with_transport("minimax-mb-s1", tr1)
            .unwrap();
        let w2 = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 2)
            .unwrap()
            .with_poll_interval(Duration::from_millis(1))
            .spawn_with_transport("minimax-mb-s2", tr2)
            .unwrap();

        let mut sched = MicroBatchScheduler::new(
            plan,
            PipeChannel::new(tr0, PipeChannelConfig::default()),
            MicroBatchSchedulerConfig {
                micro_batch_count: 2,
                wire_dtype: ActivationDtype::F32,
                fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
                step_timeout: Duration::from_secs(10),
            },
        )
        .unwrap();
        sched.configure_workers().unwrap();

        // Part A: 2 concurrent sequences interleaved in F32 exact mode across prefill + 4 decode steps.
        let mut ref_a = MiniMaxM3Runtime::load_full(&model, false).unwrap();
        let mut ref_b = MiniMaxM3Runtime::load_full(&model, false).unwrap();
        let vocab = ref_a.vocab_size();

        let mut toks_a = vec![3u32, 17, 42];
        let mut toks_b = vec![9u32, 24, 5, 38];
        let mut pos_a = 0u32;
        let mut pos_b = 0u32;
        let mut saved_a0_logits = Vec::new();
        let mut f32_mb_max_diff = 0.0f32;

        for step in 0..5usize {
            let ra = ref_a.forward_tokens(&toks_a, pos_a as usize).unwrap();
            let rb = ref_b.forward_tokens(&toks_b, pos_b as usize).unwrap();
            if step == 0 {
                saved_a0_logits = ra.logits.clone();
            }

            let (outs, step_tel) = sched
                .run_tokens_step(
                    &mut s0_exec,
                    &[
                        TokenBatchRequest::new(1001, pos_a, toks_a.clone(), true),
                        TokenBatchRequest::new(2002, pos_b, toks_b.clone(), true),
                    ],
                )
                .unwrap();
            assert_eq!(step_tel.micro_batches, 2);

            for (got, expected) in [(&outs[0], &ra), (&outs[1], &rb)] {
                assert_eq!(got.logits.len(), expected.logits.len());
                for (&x, &y) in got.logits.iter().zip(&expected.logits) {
                    f32_mb_max_diff = f32_mb_max_diff.max((x - y).abs());
                }
            }
            assert!(
                f32_mb_max_diff < 1e-4,
                "micro-batched F32 cross-slot diff={f32_mb_max_diff} at step {step}"
            );
            let exp_tok_a = argmax_token(&ra.logits[(toks_a.len() - 1) * vocab..]);
            let exp_tok_b = argmax_token(&rb.logits[(toks_b.len() - 1) * vocab..]);
            assert_eq!(outs[0].sampled_token, exp_tok_a);
            assert_eq!(outs[1].sampled_token, exp_tok_b);

            pos_a += toks_a.len() as u32;
            pos_b += toks_b.len() as u32;
            toks_a = vec![outs[0].sampled_token];
            toks_b = vec![outs[1].sampled_token];
        }

        // Reset ONLY session 1001 across all 3 UDP stages -> 1001 replays step 0 exactly while
        // 2002 retains its KV cache intact and advances accurately!
        sched.reset_session(&mut s0_exec, 1001).unwrap();
        let rb_next = ref_b.forward_tokens(&toks_b, pos_b as usize).unwrap();
        let (outs_after_reset, _) = sched
            .run_tokens_step(
                &mut s0_exec,
                &[
                    TokenBatchRequest::new(1001, 0, vec![3, 17, 42], true),
                    TokenBatchRequest::new(2002, pos_b, toks_b.clone(), true),
                ],
            )
            .unwrap();
        let a_replay_diff = outs_after_reset[0]
            .logits
            .iter()
            .zip(&saved_a0_logits)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        let b_cont_diff = outs_after_reset[1]
            .logits
            .iter()
            .zip(&rb_next.logits)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(a_replay_diff < 1e-4, "session 1001 replay diff={a_replay_diff}");
        assert!(b_cont_diff < 1e-4, "session 2002 post-reset diff={b_cont_diff}");

        // Part B: 2 concurrent sequences interleaved in FP8 E4M3 mode across prefill + 4 decode steps.
        sched.set_wire_dtype(ActivationDtype::Fp8E4M3);
        let mut fp8_ref_a = MiniMaxM3Runtime::load_full(&model, false).unwrap();
        let mut fp8_ref_b = MiniMaxM3Runtime::load_full(&model, false).unwrap();
        let mut fp8_toks_a = vec![3u32, 17, 42];
        let mut fp8_toks_b = vec![9u32, 24, 5, 38];
        let mut fp8_pos_a = 0u32;
        let mut fp8_pos_b = 0u32;
        let mut fp8_mb_min_cos = 1.0f64;

        for step in 0..5usize {
            let ra = fp8_ref_a.forward_tokens(&fp8_toks_a, fp8_pos_a as usize).unwrap();
            let rb = fp8_ref_b.forward_tokens(&fp8_toks_b, fp8_pos_b as usize).unwrap();
            let (outs, _) = sched
                .run_tokens_step(
                    &mut s0_exec,
                    &[
                        TokenBatchRequest::new(3003, fp8_pos_a, fp8_toks_a.clone(), true),
                        TokenBatchRequest::new(4004, fp8_pos_b, fp8_toks_b.clone(), true),
                    ],
                )
                .unwrap();

            let cos_a = cosine_similarity(&outs[0].logits, &ra.logits);
            let cos_b = cosine_similarity(&outs[1].logits, &rb.logits);
            fp8_mb_min_cos = fp8_mb_min_cos.min(cos_a).min(cos_b);
            assert!(cos_a > 0.99, "FP8 micro-batch seq A cos={cos_a:.6} at step {step}");
            assert!(cos_b > 0.99, "FP8 micro-batch seq B cos={cos_b:.6} at step {step}");
            let exp_tok_a = argmax_token(&ra.logits[(fp8_toks_a.len() - 1) * vocab..]);
            let exp_tok_b = argmax_token(&rb.logits[(fp8_toks_b.len() - 1) * vocab..]);
            assert_eq!(outs[0].sampled_token, exp_tok_a);
            assert_eq!(outs[1].sampled_token, exp_tok_b);

            fp8_pos_a += fp8_toks_a.len() as u32;
            fp8_pos_b += fp8_toks_b.len() as u32;
            fp8_toks_a = vec![outs[0].sampled_token];
            fp8_toks_b = vec![outs[1].sampled_token];
        }

        println!(
            "[MiniMax-M3-udp-microbatch] M=2 f32_max_abs_diff={:.2e} fp8_min_cos={:.6}",
            f32_mb_max_diff, fp8_mb_min_cos
        );

        let st1 = w1.stop_and_join().unwrap();
        let st2 = w2.stop_and_join().unwrap();
        assert_eq!(st1.sessions_reset, 1);
        assert_eq!(st2.sessions_reset, 1);
        assert_eq!(st1.unpack_errors, 0);
        assert_eq!(st1.execution_errors, 0);
        assert_eq!(st2.unpack_errors, 0);
        assert_eq!(st2.execution_errors, 0);
    }

    #[test]
    fn seven_stage_dp_plan_wires_into_minimax_worker_builder() {
        let addrs: [SocketAddr; 7] = std::array::from_fn(|i| {
            SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, (i + 10) as u8)),
                9700 + i as u16,
            )
        });
        let plan = plan_248gb_seven_stages(&addrs);
        let dummy_path = PathBuf::from("models/minimax-dummy.gguf");

        let mut layer_counts = Vec::with_capacity(7);
        for idx in 0..7usize {
            let b = MiniMaxPipeWorkerBuilder::from_plan(&dummy_path, &plan, idx)
                .unwrap()
                .with_dspark_draft_len(3);
            let scfg = b.build_stage_config();
            let wcfg = b.build_worker_config();
            layer_counts.push(scfg.range.layer_count());

            let role = StageRole::from_range(&scfg.range);
            if idx == 0 {
                assert_eq!(role, StageRole::First);
                assert_eq!(wcfg.next_stage_addr, Some(addrs[1]));
                assert_eq!(wcfg.return_addr, None);
                assert!(!scfg.load_mtp);
            } else if idx == 6 {
                assert_eq!(role, StageRole::Last);
                assert_eq!(wcfg.next_stage_addr, None);
                assert_eq!(wcfg.return_addr, Some(addrs[0]));
                assert!(scfg.load_mtp);
            } else {
                assert_eq!(role, StageRole::Middle);
                assert_eq!(wcfg.next_stage_addr, Some(addrs[idx + 1]));
                assert_eq!(wcfg.return_addr, Some(addrs[0]));
                assert!(!scfg.load_mtp);
            }
        }
        assert_eq!(layer_counts, vec![24, 8, 6, 6, 6, 6, 4]);
    }

    #[test]
    fn two_stage_udp_minimax_m3_colocated_head_on_stage0() {
        let dir = TempDir::new("udp-colocated");
        let shard0 = write_three_shard_minimax_gguf(&dir.0, 0x2026_1213_0088_0003);
        let model = LlamaModel::load(&shard0).unwrap();
        let mut oracle = MiniMaxM3Runtime::load_full(&model, false).unwrap();

        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let tr0 = UdpPipeTransport::bind_addr(loopback).unwrap();
        let tr1 = UdpPipeTransport::bind_addr(loopback).unwrap();
        let nodes = vec![
            ClusterNodeSpec::new("stage-0", tr0.local_addr(), 48.0, 0.0, 0.0),
            ClusterNodeSpec::new("stage-1", tr1.local_addr(), 24.0, 0.0, 0.0),
        ];
        let plan = plan_asymmetric_pp_with_options(
            &nodes,
            &ModelLayerCostSpec::uniform(6, 1.0, 1.0, 3.0),
            PlannerOptions {
                head_policy: HeadPlacementPolicy::CoLocatedOnStage0,
                sort_largest_first: false,
            },
        )
        .unwrap();
        assert_eq!(plan.len(), 2);
        assert!(plan[0].range.has_embed && plan[0].range.has_head);
        assert!(!plan[1].range.has_embed && !plan[1].range.has_head);

        let mut s0_exec = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 0)
            .unwrap()
            .with_load_mtp(false)
            .build_executor()
            .unwrap();
        let w1 = MiniMaxPipeWorkerBuilder::from_plan(&shard0, &plan, 1)
            .unwrap()
            .with_poll_interval(Duration::from_millis(1))
            .spawn_with_transport("minimax-coloc-s1", tr1)
            .unwrap();

        assert_eq!(s0_exec.role(), StageRole::Full);
        assert!(s0_exec.loaded_weight_bytes() > 0 && s0_exec.skipped_weight_bytes() > 0);
        assert_eq!(
            s0_exec.loaded_weight_bytes() as u64 + w1.health().loaded_weight_bytes,
            oracle.loaded_weight_bytes() as u64
        );

        let mut sched = MicroBatchScheduler::new(
            plan,
            PipeChannel::new(tr0, PipeChannelConfig::default()),
            MicroBatchSchedulerConfig {
                micro_batch_count: 1,
                wire_dtype: ActivationDtype::F32,
                fp8_group_size: DEFAULT_FP8_GROUP_SIZE,
                step_timeout: Duration::from_secs(10),
            },
        )
        .unwrap();
        sched.configure_workers().unwrap();

        let mut toks = vec![5u32, 14, 29];
        let mut pos = 0u32;
        for step in 0..3usize {
            let ref_out = oracle.forward_tokens(&toks, pos as usize).unwrap();
            let (outs, _) = sched
                .run_tokens_step(
                    &mut s0_exec,
                    &[TokenBatchRequest::new(777, pos, toks.clone(), true)],
                )
                .unwrap();
            let diff = outs[0]
                .logits
                .iter()
                .zip(&ref_out.logits)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                diff < 1e-4,
                "CoLocatedOnStage0 parity failed at step {step}: max_abs_diff={diff}"
            );
            pos += toks.len() as u32;
            toks = vec![outs[0].sampled_token];
        }

        let st1 = w1.stop_and_join().unwrap();
        assert_eq!(st1.unpack_errors, 0);
        assert_eq!(st1.execution_errors, 0);
    }
}
