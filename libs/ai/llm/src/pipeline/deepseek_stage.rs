//! Single-session DeepSeek CED stages. A cut within a CSA2 group carries
//! the parent's selection as well as its packed KV and index row.
#![forbid(unsafe_code)]

use super::engram::{CompressedVocab, EngramHash, EngramHistory, EngramPrefetcher, PrefetchTicket};
use super::{
    encoded_activation_bytes, fp8_group_size_to_flag_bits, ActivationDtype, CedKvDeltaPayload,
    MicroBatchSchedulerConfig, MkpPipeHeader, MsgKind, PipeChannel, PipeTransport,
    PipelineError, PipelineStageRange, SidebandKind, StageAssignment, StageExecutor,
    StageExecutorHealth, StageHeadOutput, TokenBatchRequest, TokenPrefetchPayload,
    FLAG_MHC_4STREAM, FLAG_RETURN_LOGITS,
};
use crate::weights::TensorPlacement;
use crate::{Csa2Mode, DeepSeekV41Runtime, GgufArray, LlamaModel};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::time::Instant;

type Result<T> = std::result::Result<T, PipelineError>;

fn invalid(reason: &str) -> PipelineError {
    PipelineError::InvalidPayload(reason.into())
}

fn execution(stage_idx: u16) -> impl FnOnce(crate::LlamaError) -> PipelineError {
    move |err| PipelineError::StageExecution { stage_idx, message: err.to_string() }
}

#[derive(Clone, Copy, Debug)]
pub enum DeepSeekV41Backend {
    Cpu,
    /// Start cold workers with capture disabled. Graph capture requires
    /// the device's exact weight specializations to have run eagerly first.
    Cuda { capture: bool },
}

impl DeepSeekV41Backend {
    fn load(self, model: &LlamaModel, range: PipelineStageRange) -> Result<DeepSeekV41Runtime> {
        let layers = range.start_layer as usize..range.end_layer as usize;
        match self {
            Self::Cpu => DeepSeekV41Runtime::load_stage(model, layers),
            #[cfg(all(any(target_os = "linux", target_os = "windows"), makepad_llama_cuda_kernels))]
            Self::Cuda { capture } => DeepSeekV41Runtime::cuda_stage(model, layers, capture),
            #[cfg(not(all(any(target_os = "linux", target_os = "windows"), makepad_llama_cuda_kernels)))]
            Self::Cuda { .. } => return Err(PipelineError::InvalidModelSpec(
                "DeepSeek CUDA kernels unavailable in this build".into(),
            )),
        }.map_err(execution(range.stage_idx))
    }
}

struct Table {
    layer: usize,
    hash: EngramHash,
    history: EngramHistory,
    worker: EngramPrefetcher,
}

struct Hint {
    token: TokenPrefetchPayload,
    tickets: Vec<(usize, PrefetchTicket)>,
}

/// One runtime owns one sequence, including its CUDA graph and cache.
/// Reset the session before assigning this stage to a different sequence.
pub struct DeepSeekV41StageExecutor {
    model: LlamaModel,
    backend: DeepSeekV41Backend,
    range: PipelineStageRange,
    runtime: Option<DeepSeekV41Runtime>,
    health: StageExecutorHealth,
    width: u16,
    vocab: CompressedVocab,
    tables: Vec<Table>,
    session: Option<u64>,
    next: usize,
    hints: VecDeque<Hint>,
    tokens: VecDeque<u32>,
    incoming: VecDeque<CedKvDeltaPayload>,
    outgoing: VecDeque<(u32, CedKvDeltaPayload)>,
    pending: Option<(u32, u16)>,
    logits: Vec<f32>,
}

impl DeepSeekV41StageExecutor {
    pub fn load(model: &LlamaModel, range: PipelineStageRange, backend: DeepSeekV41Backend)
        -> Result<Self> {
        let c = model.require_deepseek_v41().map_err(execution(range.stage_idx))?;
        let split = c.num_encoder_layers as u32;
        if range.stage_idx >= range.total_stages || range.start_layer >= range.end_layer
            || range.end_layer as usize > c.n_layers()
            || range.start_layer == split || range.end_layer == split
            || range.is_first() != (range.start_layer == 0) || range.has_embed != range.is_first()
            || range.is_last() != (range.end_layer as usize == c.n_layers())
            || range.has_head != range.is_last()
        {
            return Err(PipelineError::InvalidCluster("invalid DeepSeek stage or split bridge".into()));
        }
        let width = u16::try_from(c.n_embd * 4).map_err(|_| invalid("mHC width exceeds v1"))?;
        let runtime = backend.load(model, range)?;
        let mut health = StageExecutorHealth {
            embedding_length: c.n_embd as u32, vocab_size: c.n_vocab as u32,
            ..StageExecutorHealth::default()
        };
        for tensor in &model.gguf.tensors {
            if runtime.weights().tensor_placement(&tensor.name) == TensorPlacement::Skip {
                health.skipped_weight_bytes += tensor.size_bytes;
                health.skipped_tensor_count += 1;
            } else {
                health.loaded_weight_bytes += tensor.size_bytes;
                health.loaded_tensor_count += 1;
            }
        }
        let mut tables = Vec::new();
        for &layer in &c.engram_layers {
            if !range.contains_layer(layer as u32) { continue; }
            let hash = c.engram_hash(layer).map_err(execution(range.stage_idx))?;
            let name = runtime.stage.tensors.name(&format!("blk.{layer}.engram.embd.weight"));
            let worker = EngramPrefetcher::new(&runtime.weights().ctx, name, hash.clone(), c.n_win)
                .map_err(PipelineError::InvalidModelSpec)?;
            tables.push(Table { layer, hash, worker, history: EngramHistory::default() });
        }
        let pieces = match model.gguf.get_value("tokenizer.ggml.tokens").and_then(|v| v.as_array()) {
            Some(GgufArray::String(pieces)) if !tables.is_empty() => pieces.as_slice(),
            _ => &[],
        };
        let bos = model.gguf.get_value("tokenizer.ggml.bos_token_id").and_then(|v| v.as_u32());
        let vocab = CompressedVocab::from_pieces(pieces.iter().map(|p| p.try_utf8().ok()), bos, |_| None);
        Ok(Self {
            model: model.clone(), backend, range, runtime: Some(runtime), health, width, vocab, tables,
            session: None, next: 0, hints: VecDeque::new(), tokens: VecDeque::new(),
            incoming: VecDeque::new(), outgoing: VecDeque::new(), pending: None, logits: Vec::new(),
        })
    }

    pub fn range(&self) -> PipelineStageRange { self.range }

    fn bind(&mut self, session: u64) -> Result<()> {
        if self.session.is_some_and(|id| id != session) {
            return Err(invalid("reset DeepSeek stage before switching sessions"));
        }
        self.session = Some(session);
        Ok(())
    }

    /// The transport reassembles both sidebands as activation chunks. Decode
    /// them before allocating any activation buffer. Queue selections until
    /// their row executes because each anchor holds only one live selection.
    pub fn receive_sideband(&mut self, h: &MkpPipeHeader, payload: &[u8]) -> Result<()> {
        if h.stage_idx != self.range.stage_idx || h.hidden_dim != 0
            || self.pending.is_some_and(|id| id != (h.step_id, h.micro_batch_id))
        {
            return Err(invalid("misrouted DeepSeek sideband"));
        }
        match h.sideband {
            Some(SidebandKind::TokenPrefetch) => {
                self.prefetch_token(TokenPrefetchPayload::decode_frame(h, payload)?)?;
            }
            Some(SidebandKind::CedKvDelta) => {
                let delta = CedKvDeltaPayload::decode_frame(h, payload)?;
                self.bind(h.session_id)?;
                let rt = self.runtime.as_mut().ok_or(PipelineError::Closed)?;
                let start = self.range.start_layer as usize;
                let anchor = rt.stage.anchor(start);
                if anchor == start || delta.anchor_layer as usize != anchor
                    || h.seq_pos as usize != self.next + self.incoming.len()
                {
                    return Err(invalid("unexpected CSA2 parent or position"));
                }
                if delta.topk_count == 0 {
                    // The skipped prefix populates decoder caches but never
                    // enters the decoder activation stream.
                    if anchor != rt.config().num_encoder_layers || !self.incoming.is_empty() {
                        return Err(invalid("unexpected unselected CED prefix"));
                    }
                    rt.import_kv_delta(self.next, &delta).map_err(execution(h.stage_idx))?;
                    self.next += delta.token_count as usize;
                    if rt.config().csa2_modes.get(self.range.end_layer as usize)
                        .is_some_and(|&mode| mode != Csa2Mode::Full)
                    {
                        self.outgoing.push_back((h.seq_pos, delta));
                    }
                } else if delta.token_count == 1 {
                    self.incoming.push_back(delta);
                } else {
                    return Err(invalid("expected one CSA2 selection per row"));
                }
            }
            None => return Err(invalid("expected a CED sideband")),
        }
        self.pending = Some((h.step_id, h.micro_batch_id));
        Ok(())
    }

    fn execute(&mut self, range: &PipelineStageRange, session_id: u64, seq_pos: u32,
        hidden: &mut [f32], return_logits: bool) -> Result<usize> {
        let rt = self.runtime.as_ref().ok_or(PipelineError::Closed)?;
        let width = self.width as usize;
        let n = hidden.len() / width;
        let start = range.start_layer as usize;
        let end = range.end_layer as usize;
        let split = rt.config().num_encoder_layers;
        let window = rt.config().n_win;
        let first = seq_pos as usize;
        if range != &self.range || n == 0 || hidden.len() % width != 0
            || n > u16::MAX as usize || first != self.next || first + n > rt.config().context_length
            || (range.has_embed && self.tokens.len() < n)
            || (!self.tables.is_empty() && self.hints.len() < n)
            || (rt.stage.anchor(start) != start && self.incoming.len() != n)
        {
            return Err(invalid("incomplete or noncontiguous DeepSeek batch"));
        }
        self.bind(session_id)?;
        let rt = self.runtime.as_mut().ok_or(PipelineError::Closed)?;
        let stage = range.stage_idx;
        let bridge = start < split && end > split;
        let cut = rt.config().csa2_modes.get(end).is_some_and(|&mode| mode != Csa2Mode::Full);
        let anchor = rt.stage.anchor(end - 1);
        let skip = if bridge && first == 0 { n.saturating_sub(window) } else { 0 };
        self.logits.clear();
        // A bridge projects every encoder row before decoding the suffix.
        // On either side of it only one of these phases intersects the slice.
        for decoder in [false, true] {
            if (decoder && end <= split) || (!decoder && start >= split) { continue; }
            let offset = if decoder { skip } else { 0 };
            if offset > 0 && cut {
                let prefix = rt.export_kv_delta(split, 0..offset, false).map_err(execution(stage))?;
                self.outgoing.push_back((0, prefix));
            }
            for (i, row) in hidden.chunks_exact_mut(width).enumerate().skip(offset) {
                let pos = first + i;
                if let Some(delta) = self.incoming.pop_front() {
                    rt.import_kv_delta(pos, &delta).map_err(execution(stage))?;
                }
                let out = if decoder {
                    rt.decoder_step(pos, row)
                } else {
                    let mut token = self.tokens.pop_front();
                    let mut engrams = BTreeMap::new();
                    if let Some(hint) = self.hints.pop_front() {
                        if token.is_some_and(|id| id != hint.token.token_id) {
                            return Err(invalid("Engram hint disagrees with embedding token"));
                        }
                        token = Some(hint.token.token_id);
                        for (layer, ticket) in hint.tickets {
                            // Only the stage compute worker waits, after upstream work.
                            let rows = ticket.result.recv().map_err(|_| PipelineError::Closed)?
                                .map_err(PipelineError::InvalidPayload)?;
                            engrams.insert(layer, rows);
                        }
                    }
                    rt.forward_stage_with_engram(token.unwrap_or(0), pos, false, row, engrams)
                }.map_err(execution(stage))?;
                if decoder && range.has_head {
                    if return_logits || i + 1 == n { self.logits.extend(out); }
                } else {
                    row.copy_from_slice(&out);
                }
                if cut && (decoder || !bridge) {
                    let delta = rt.export_kv_delta(anchor, pos..pos + 1, true).map_err(execution(stage))?;
                    self.outgoing.push_back((pos as u32, delta));
                }
            }
        }
        self.next += n;
        Ok(skip)
    }

    /// Run a reassembled four-stream frame. The bridge narrows the outgoing
    /// range to the decoder suffix. The head replaces streams with logits.
    pub fn forward_frame(&mut self, h: &mut MkpPipeHeader, hidden: &mut Vec<f32>)
        -> Result<Option<StageHeadOutput>> {
        if h.stage_idx != self.range.stage_idx || h.msg_kind != MsgKind::ActivationChunk
            || h.sideband.is_some() || !h.is_mhc_4stream() || h.hidden_dim != self.width
            || h.seq_len == 0 || hidden.len() != h.seq_len as usize * self.width as usize
            || self.pending.is_some_and(|id| id != (h.step_id, h.micro_batch_id))
        {
            return Err(invalid("invalid DeepSeek activation or sideband identity"));
        }
        let range = self.range;
        let skip = self.execute(&range, h.session_id, h.seq_pos, hidden, h.return_logits())?;
        self.pending = None;
        if skip > 0 {
            h.seq_pos += skip as u32;
            h.seq_len -= skip as u16;
            hidden.drain(..skip * self.width as usize);
        }
        if range.has_head {
            self.finalize_head(&range, h.session_id, h.seq_pos, h.seq_len, hidden, h.return_logits())
        } else {
            Ok(None)
        }
    }

    /// Send selections in position order before the matching activation.
    pub fn send_deltas<T: PipeTransport>(&mut self, channel: &mut PipeChannel<T>, dst: SocketAddr,
        route: &MkpPipeHeader) -> Result<u64> {
        let mut wire_us = 0;
        while let Some((seq_pos, delta)) = self.outgoing.front() {
            let header = MkpPipeHeader { seq_pos: *seq_pos, seq_len: delta.token_count, ..*route };
            wire_us += channel.send_ced_kv_delta(dst, &header, delta)?.wire_us;
            self.outgoing.pop_front();
        }
        Ok(wire_us)
    }

    /// Coordinator for a CED chain. Unlike a hidden-only hop, an encoder cut
    /// inside a CSA2 group must send the selection even before the bridge.
    pub fn run_tokens_step<T: PipeTransport>(&mut self, channel: &mut PipeChannel<T>,
        plan: &[StageAssignment], config: MicroBatchSchedulerConfig, step_id: u32,
        request: &TokenBatchRequest) -> Result<StageHeadOutput> {
        let start = Instant::now();
        let c = self.model.require_deepseek_v41().map_err(execution(0))?;
        let n = u16::try_from(request.tokens.len()).map_err(|_| invalid("CED batch exceeds v1"))?;
        if !self.range.is_first() || plan.len() != self.range.total_stages as usize
            || plan[0].range != self.range || !channel.config().reliable_ack
            || plan.iter().enumerate().any(|(i, a)| a.range.stage_idx as usize != i
                || a.range.total_stages != self.range.total_stages
                || (i > 0 && plan[i - 1].range.end_layer != a.range.start_layer))
            || plan.last().unwrap().range.end_layer as usize != c.n_layers()
        {
            return Err(PipelineError::InvalidCluster("expected contiguous reliable CED route".into()));
        }
        if n == 0 || request.seq_pos as usize != self.next
            || request.seq_pos.checked_add(u32::from(n) - 1).is_none()
            || self.next + n as usize > c.context_length
            || request.tokens.iter().any(|&t| t as usize >= c.n_vocab)
        {
            return Err(invalid("invalid DeepSeek token range"));
        }
        let reply_len = if request.seq_pos == 0 { n.min(c.n_win as u16) } else { n };
        let owners: Vec<_> = plan.iter().filter(|a| c.engram_layers.iter()
            .any(|&i| a.range.contains_layer(i as u32))).collect();
        self.bind(request.session_id)?;
        for (offset, &token_id) in request.tokens.iter().enumerate() {
            let token = TokenPrefetchPayload {
                session_id: request.session_id, step_id, seq_pos: request.seq_pos + offset as u32, token_id,
            };
            for a in &owners {
                if a.range.is_first() {
                    self.prefetch_token(token)?;
                } else {
                    let h = MkpPipeHeader::new(SidebandKind::TokenPrefetch, config.wire_dtype, 0,
                        token.session_id, step_id, 0, a.range.stage_idx, token.seq_pos, 1, 0);
                    channel.send_message(a.addr, h, &token.encode())?;
                }
            }
        }
        let mut hidden = Vec::new();
        let width = self.embed_tokens(&request.tokens, &mut hidden)?;
        let flags = fp8_group_size_to_flag_bits(config.fp8_group_size) | FLAG_MHC_4STREAM
            | if request.return_logits { FLAG_RETURN_LOGITS } else { 0 };
        let mut h = MkpPipeHeader::new(MsgKind::ActivationChunk, config.wire_dtype, flags,
            request.session_id, step_id, 0, 0, request.seq_pos, n, width);
        if let Some(head) = self.forward_frame(&mut h, &mut hidden)? { return Ok(head); }
        h.stage_idx = 1;
        self.send_deltas(channel, plan[1].addr, &h)?;
        let group = h.fp8_group_size();
        let mut bytes = vec![0; encoded_activation_bytes(h.dtype, hidden.len(), group)?];
        super::pack_activations_into(h.dtype, group, &hidden, &mut bytes)?;
        channel.send_message(plan[1].addr, h, &bytes)?;
        let last = plan.last().unwrap();
        let reply = channel.recv_message(config.step_timeout.saturating_sub(start.elapsed()))?
            .ok_or(PipelineError::Timeout { stage_idx: last.range.stage_idx, step_id, micro_batch_id: 0 })?;
        let r = reply.header;
        if r.sideband.is_some() || r.msg_kind != MsgKind::ActivationChunk || r.seq_len != reply_len
            || !r.is_final_output() || !r.is_head_output() || reply.peer_addr != last.addr
            || r.stage_idx != last.range.stage_idx || r.step_id != step_id
            || r.session_id != h.session_id || r.micro_batch_id != h.micro_batch_id
            || u64::from(r.seq_pos) + u64::from(r.seq_len) != u64::from(h.seq_pos) + u64::from(h.seq_len)
        {
            return Err(invalid("unexpected DeepSeek head response"));
        }
        let head = StageHeadOutput::decode(&reply.payload, r.fp8_group_size())?;
        if head.seq_len != r.seq_len || head.vocab_size != self.health.vocab_size
            || head.sampled_token >= head.vocab_size || request.return_logits != head.logits_dtype.is_some()
        {
            return Err(invalid("invalid DeepSeek head shape"));
        }
        Ok(head)
    }
}

impl StageExecutor for DeepSeekV41StageExecutor {
    fn stage_health(&self) -> Option<StageExecutorHealth> {
        Some(StageExecutorHealth { active_sessions: self.session.is_some() as u64, ..self.health })
    }

    fn reset_session(&mut self, session_id: u64) -> Result<()> {
        if self.session != Some(session_id) { return Ok(()); }
        self.tokens.clear();
        self.hints.clear();
        self.incoming.clear();
        self.outgoing.clear();
        self.logits.clear();
        self.pending = None;
        self.next = 0;
        for table in &mut self.tables { table.history = EngramHistory::default(); }
        // The runtime owns the sequence cache. Release its arena before reloading so
        // resetting a full device never needs room for two weight slices.
        self.runtime = None;
        self.runtime = Some(self.backend.load(&self.model, self.range)?);
        self.session = None;
        Ok(())
    }

    fn prefetch_token(&mut self, token: TokenPrefetchPayload) -> Result<()> {
        if self.tables.is_empty() || token.token_id >= self.health.vocab_size
            || token.seq_pos as usize != self.next + self.hints.len()
            || token.seq_pos as usize >= self.runtime.as_ref().ok_or(PipelineError::Closed)?.config().context_length
        {
            return Err(invalid("unexpected DeepSeek token hint"));
        }
        self.bind(token.session_id)?;
        let mut tickets = Vec::new();
        for table in &mut self.tables {
            match table.worker.try_prefetch(&mut table.history, &self.vocab, token)
                .map_err(PipelineError::InvalidPayload)? {
                Some(ticket) => tickets.push((table.layer, ticket)),
                None => {
                    // The runtime gathers this miss synchronously. Keep subsequent
                    // speculative hashes aligned with its committed history.
                    table.history.push(token, &self.vocab, &table.hash);
                }
            }
        }
        self.hints.push_back(Hint { token, tickets });
        Ok(())
    }

    fn take_ced_kv_delta(&mut self) -> Result<CedKvDeltaPayload> {
        self.outgoing.pop_front().map(|(_, delta)| delta)
            .ok_or_else(|| invalid("missing DeepSeek cache delta"))
    }

    fn embed_tokens(&mut self, tokens: &[u32], hidden: &mut Vec<f32>) -> Result<u16> {
        if !self.range.has_embed || tokens.is_empty() || tokens.iter().any(|&t| t >= self.health.vocab_size) {
            return Err(invalid("invalid DeepSeek embedding request"));
        }
        // The runtime fuses the embedding gather with layer zero, also under capture.
        self.tokens.extend(tokens);
        hidden.resize(tokens.len() * self.width as usize, 0.);
        Ok(self.width)
    }

    fn forward_stage(&mut self, range: &PipelineStageRange, session_id: u64, seq_pos: u32,
        hidden: &mut [f32]) -> Result<()> {
        self.execute(range, session_id, seq_pos, hidden, true).map(|_| ())
    }

    fn finalize_head(&mut self, range: &PipelineStageRange, session_id: u64, seq_pos: u32,
        seq_len: u16, _hidden: &[f32], return_logits: bool) -> Result<Option<StageHeadOutput>> {
        let vocab = self.health.vocab_size as usize;
        if *range != self.range || !range.has_head || self.session != Some(session_id)
            || seq_len == 0 || seq_pos as usize + seq_len as usize != self.next
            || self.logits.len() < vocab
        {
            return Err(invalid("no DeepSeek head result for this session"));
        }
        let sampled = crate::session::argmax_token_id(&self.logits[self.logits.len() - vocab..])
            .map_err(execution(range.stage_idx))?;
        let seq_len = if return_logits { (self.logits.len() / vocab) as u16 } else { seq_len };
        let logits = if return_logits { std::mem::take(&mut self.logits) }
            else { self.logits.clear(); Vec::new() };
        Ok(Some(StageHeadOutput {
            vocab_size: vocab as u32, seq_len, sampled_token: sampled as u32,
            logits_dtype: return_logits.then_some(ActivationDtype::F32), logits, draft_tokens: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{
        cosine_similarity, pack_activations_into, unpack_activations_into, UdpPipeTransport,
        FLAG_FINAL_OUTPUT, FLAG_HEAD_OUTPUT, FLAG_IS_LOGITS,
    };
    use crate::MiniDeepSeekV41;
    use std::time::Duration;

    fn verify_slice(model: &LlamaModel, exec: &DeepSeekV41StageExecutor) {
        let weights = exec.runtime.as_ref().unwrap().weights();
        let range = exec.range;
        let mut nonlocal_bytes = 0;
        for t in &model.gguf.tensors {
            let name = t.name.as_str();
            let local = match name {
                "token_embd.weight" => range.has_embed,
                "output.weight" | "output_norm.weight" => range.has_head,
                "enc_output_norm.weight" => range.contains_layer(3),
                _ => range.contains_layer(name.strip_prefix("blk.").unwrap()
                    .split('.').next().unwrap().parse().unwrap()),
            };
            let expected = if !local { TensorPlacement::Skip }
                else if name.ends_with("engram.embd.weight") { TensorPlacement::HostMmap }
                else { TensorPlacement::DeviceResident };
            assert_eq!(weights.tensor_placement(name), expected, "{range:?} {name}");
            assert_eq!(weights.tensor_id(name).is_some(), expected == TensorPlacement::DeviceResident);
            assert_eq!(weights.host_tensor(name).is_some(), expected == TensorPlacement::HostMmap);
            if !local && (weights.tensor_id(name).is_some() || weights.host_tensor(name).is_some()) {
                nonlocal_bytes += t.size_bytes;
            }
        }
        assert_eq!(nonlocal_bytes, 0);
        assert_eq!(weights.host_mmap_total_bytes() > 0, range.contains_layer(1) || range.contains_layer(3));
    }

    #[test]
    fn bridge_rejects_split_and_resets_prefetch_history() {
        let fixture = MiniDeepSeekV41::new().unwrap();
        let model = LlamaModel::load(fixture.path()).unwrap();
        let range = PipelineStageRange {
            start_layer: 0, end_layer: 5, stage_idx: 0, total_stages: 2, has_embed: true, has_head: false,
        };
        let split = PipelineStageRange { end_layer: 4, ..range };
        assert!(DeepSeekV41StageExecutor::load(&model, split, DeepSeekV41Backend::Cpu).is_err());
        let mut stage = DeepSeekV41StageExecutor::load(&model, range, DeepSeekV41Backend::Cpu).unwrap();
        let hint = TokenPrefetchPayload { session_id: 1, step_id: 1, seq_pos: 0, token_id: 3 };
        stage.prefetch_token(hint).unwrap();
        assert_eq!(stage.hints[0].tickets.len(), 2);
        let other = TokenPrefetchPayload { session_id: 2, seq_pos: 1, ..hint };
        assert!(stage.prefetch_token(other).is_err());
        stage.reset_session(1).unwrap();
        assert_eq!(stage.stage_health().unwrap().active_sessions, 0);
        stage.prefetch_token(TokenPrefetchPayload { seq_pos: 0, ..other }).unwrap();
        let mut hidden = Vec::new();
        let width = stage.embed_tokens(&[3], &mut hidden).unwrap();
        let mut h = MkpPipeHeader::new(MsgKind::ActivationChunk, ActivationDtype::F32, 0,
            2, 1, 0, 0, 0, 1, width);
        assert!(stage.forward_frame(&mut h, &mut hidden).is_err());
        h.flags = FLAG_MHC_4STREAM;
        assert!(stage.forward_frame(&mut h, &mut hidden).unwrap().is_none());
        let delta = stage.take_ced_kv_delta().unwrap();
        assert_eq!((delta.anchor_layer, delta.topk_indices), (4, vec![0]));
    }

    #[test]
    fn seven_stage_udp_ced_replay_and_decode() {
        loopback(DeepSeekV41Backend::Cpu);
    }

    #[cfg(all(any(target_os = "linux", target_os = "windows"), makepad_llama_cuda_kernels))]
    #[test]
    fn seven_stage_udp_cuda_graph() {
        loopback(DeepSeekV41Backend::Cuda { capture: false });
        loopback(DeepSeekV41Backend::Cuda { capture: true });
    }

    fn loopback(backend: DeepSeekV41Backend) {
        let fixture = MiniDeepSeekV41::new().unwrap();
        let model = LlamaModel::load(fixture.path()).unwrap();
        assert_eq!(model.gguf.shards.len(), 2);
        let mut oracle = DeepSeekV41Runtime::new(&model).unwrap();
        let prompt = vec![3, 5, 7];
        oracle.encoder_prefill(&prompt).unwrap();
        let mut expected = vec![oracle.bounded_replay().unwrap()];
        for _ in 0..2 {
            let token = crate::session::argmax_token_id(expected.last().unwrap()).unwrap();
            expected.push(oracle.decode_step(token as u32).unwrap());
        }
        for dtype in [ActivationDtype::F32, ActivationDtype::Fp8E4M3] {
            let mut channels: Vec<_> = (0..7).map(|_| PipeChannel::new(
                UdpPipeTransport::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap(),
                Default::default())).collect();
            let cuts = [0, 1, 2, 3, 5, 6, 7, 8];
            let plan: Vec<_> = channels.iter().enumerate().map(|(i, ch)| StageAssignment {
                range: PipelineStageRange {
                    stage_idx: i as u16, total_stages: 7, start_layer: cuts[i], end_layer: cuts[i + 1],
                    has_embed: i == 0, has_head: i == 6,
                },
                addr: ch.local_addr(), node_id: format!("stage-{i}"), weight_gb: 0.,
                usable_budget_gb: 0., total_vram_gb: 0., free_vram_gb: 0., budget_utilization: 0.,
            }).collect();
            let mut stages: Vec<_> = plan.iter().map(|a| {
                let exec = DeepSeekV41StageExecutor::load(&model, a.range, backend).unwrap();
                verify_slice(&model, &exec);
                exec
            }).collect();
            let mut first = stages.remove(0);
            let mut coordinator = channels.remove(0);
            let config = MicroBatchSchedulerConfig { wire_dtype: dtype, ..Default::default() };
            std::thread::scope(|scope| {
                for (mut exec, mut ch) in stages.into_iter().zip(channels) {
                    let i = exec.range.stage_idx as usize;
                    let dst = plan[(i + 1) % plan.len()].addr;
                    scope.spawn(move || {
                        let (mut hints, mut selected, mut prefix) = (0, 0, 0);
                        for step in 1..=3 {
                            let (mut h, mut hidden) = loop {
                                let msg = ch.recv_message(Duration::from_secs(5)).unwrap().unwrap();
                                let h = msg.header;
                                assert_eq!((h.step_id, h.dtype, h.stage_idx), (step, dtype, i as u16));
                                if let Some(kind) = h.sideband {
                                    match kind {
                                        SidebandKind::TokenPrefetch => hints += 1,
                                        SidebandKind::CedKvDelta => {
                                            let delta = CedKvDeltaPayload::decode_frame(&h, &msg.payload).unwrap();
                                            if delta.topk_count == 0 { prefix += delta.token_count; }
                                            else { selected += 1; }
                                        }
                                    }
                                    exec.receive_sideband(&h, &msg.payload).unwrap();
                                    continue;
                                }
                                assert!(h.is_mhc_4stream());
                                assert_eq!(h.hidden_dim, 1024);
                                assert_eq!(h.seq_len, if step > 1 { 1 } else if i > 3 { 2 } else { 3 });
                                let n = h.seq_len as usize * h.hidden_dim as usize;
                                let mut hidden = vec![0.; n];
                                unpack_activations_into(dtype, h.fp8_group_size(), n, &msg.payload, &mut hidden).unwrap();
                                break (h, hidden);
                            };
                            let mut bytes = Vec::new();
                            let group = h.fp8_group_size();
                            if let Some(head) = exec.forward_frame(&mut h, &mut hidden).unwrap() {
                                assert_eq!(i, 6);
                                h.flags = FLAG_FINAL_OUTPUT | FLAG_HEAD_OUTPUT | FLAG_IS_LOGITS;
                                h.dtype = ActivationDtype::F32;
                                head.encode_into(group, &mut bytes).unwrap();
                            } else {
                                h.stage_idx += 1;
                                exec.send_deltas(&mut ch, dst, &h).unwrap();
                                bytes.resize(encoded_activation_bytes(dtype, hidden.len(), group).unwrap(), 0);
                                pack_activations_into(dtype, group, &hidden, &mut bytes).unwrap();
                            }
                            ch.send_message(dst, h, &bytes).unwrap();
                        }
                        assert_eq!(hints, if i == 1 || i == 3 { 5 } else { 0 });
                        assert_eq!((selected, prefix), if i <= 3 { (5, 0) } else { (4, 1) });
                    });
                }
                let mut req = TokenBatchRequest::new(17, 0, prompt.clone(), true);
                for (step, reference) in expected.iter().enumerate() {
                    let head = first.run_tokens_step(&mut coordinator, &plan, config, step as u32 + 1, &req).unwrap();
                    let logits = head.last_token_logits().unwrap();
                    let max = logits.iter().zip(reference).map(|(a,b)| (a-b).abs()).fold(0., f32::max);
                    let cosine = cosine_similarity(logits, reference);
                    eprintln!("DeepSeek {backend:?} {dtype:?} step {step} max={max} cosine={cosine}");
                    assert!(logits.iter().all(|v| v.is_finite()));
                    if dtype == ActivationDtype::F32 && matches!(backend, DeepSeekV41Backend::Cpu) {
                        assert!(logits.iter().zip(reference).all(|(a,b)| a.to_bits() == b.to_bits()));
                    } else if dtype == ActivationDtype::F32 {
                        assert!(max < 2e-3);
                    } else {
                        assert!(cosine > 0.998 && max < 0.01);
                    }
                    assert_eq!(head.sampled_token, crate::session::argmax_token_id(reference).unwrap() as u32);
                    req.seq_pos += req.tokens.len() as u32;
                    req.tokens = vec![head.sampled_token];
                }
            });
        }
    }
}
