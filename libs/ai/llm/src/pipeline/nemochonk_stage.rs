//! NemoChonk pipeline stages. A row carries all three wide-residual streams
//! of one position, `3 * d_model` values, within the v1 `u16` width.
#![forbid(unsafe_code)]

use super::{
    ActivationDtype, MkpPipeHeader, MsgKind, PipelineError, PipelineStageRange, StageExecutor,
    StageExecutorHealth, StageHeadOutput,
};
use crate::weights::TensorPlacement;
use crate::{GgufWeightLayout, LlamaModel, NemoChonkBackendKind, NemoChonkConfig, NemoChonkRuntime};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::thread::JoinHandle;

type Result<T> = std::result::Result<T, PipelineError>;

fn invalid(reason: &str) -> PipelineError {
    PipelineError::InvalidPayload(reason.into())
}

fn execution(stage_idx: u16) -> impl FnOnce(crate::LlamaError) -> PipelineError {
    move |err| PipelineError::StageExecution { stage_idx, message: err.to_string() }
}

type Job = Box<dyn FnOnce(&mut NemoChonkRuntime) + Send>;

/// Accelerator runtimes are thread affine. One long-lived thread loads, runs
/// and drops the stage's runtime; calls block only the stage's own worker.
struct Device {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

impl Device {
    fn spawn(model: LlamaModel, range: PipelineStageRange, kind: NemoChonkBackendKind,
        context: usize, slots: usize) -> Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (ready, loaded) = mpsc::sync_channel(1);
        let layers = range.start_layer as usize..range.end_layer as usize;
        let thread = std::thread::Builder::new()
            .name(format!("nemochonk-stage-{}", range.stage_idx))
            .spawn(move || {
                let runtime = NemoChonkRuntime::load_stage(&model, layers, kind, context, slots);
                drop(model);
                let mut runtime = match runtime {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                };
                let _ = ready.send(Ok(()));
                for job in queue {
                    job(&mut runtime);
                }
            })?;
        let device = Self { jobs: Some(jobs), thread: Some(thread) };
        loaded.recv().map_err(|_| PipelineError::Closed)?.map_err(execution(range.stage_idx))?;
        Ok(device)
    }

    fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut NemoChonkRuntime) -> R + Send + 'static)
        -> Result<R> {
        let (reply, result) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |runtime| { let _ = reply.send(f(runtime)); });
        self.jobs.as_ref().ok_or(PipelineError::Closed)?.send(job).map_err(|_| PipelineError::Closed)?;
        result.recv().map_err(|_| PipelineError::Closed)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Copy)]
struct Binding {
    session: u64,
    used: u64,
}

/// One contiguous block slice. Each session owns one runtime slot. A new
/// session takes the least recently used slot when all are bound.
pub struct NemoChonkStageExecutor {
    device: Device,
    range: PipelineStageRange,
    width: u16,
    vocab: u32,
    health: StageExecutorHealth,
    slots: Vec<Option<Binding>>,
    tick: u64,
    /// The runtime gathers embeddings inside block zero, so the first stage
    /// queues token ids until their placeholder rows run.
    tokens: VecDeque<u32>,
    /// Head logits of the last batch and the session position after it.
    logits: Vec<f32>,
    logits_for: Option<(u64, u32)>,
}

impl NemoChonkStageExecutor {
    pub fn load(model: &LlamaModel, range: PipelineStageRange, backend: NemoChonkBackendKind,
        context: usize, slots: usize) -> Result<Self> {
        let stage = range.stage_idx;
        let c = model.require_nemochonk().map_err(execution(stage))?;
        let count = c.block_count as u32;
        if range.stage_idx >= range.total_stages || range.start_layer >= range.end_layer
            || range.end_layer > count
            || range.is_first() != (range.start_layer == 0) || range.has_embed != range.is_first()
            || range.is_last() != (range.end_layer == count) || range.has_head != range.is_last()
        {
            return Err(PipelineError::InvalidCluster("invalid NemoChonk stage range".into()));
        }
        let width = u16::try_from(c.embedding_length * NemoChonkConfig::STREAMS)
            .map_err(|_| invalid("NemoChonk residual width exceeds v1"))?;
        // The runtime loads exactly this layout's resident tensors.
        let layers = range.start_layer as usize..range.end_layer as usize;
        let layout = GgufWeightLayout::nemochonk_stage(model, layers).map_err(execution(stage))?;
        let mut health = StageExecutorHealth {
            embedding_length: c.embedding_length as u32, vocab_size: c.vocab_size as u32,
            ..StageExecutorHealth::default()
        };
        for tensor in &model.gguf.tensors {
            if layout.placement(&tensor.name) == TensorPlacement::Skip {
                health.skipped_weight_bytes += tensor.size_bytes;
                health.skipped_tensor_count += 1;
            } else {
                health.loaded_weight_bytes += tensor.size_bytes;
                health.loaded_tensor_count += 1;
            }
        }
        let vocab = c.vocab_size as u32;
        let device = Device::spawn(model.clone(), range, backend, context, slots)?;
        Ok(Self {
            device, range, width, vocab, health, slots: vec![None; slots], tick: 0,
            tokens: VecDeque::new(), logits: Vec::new(), logits_for: None,
        })
    }

    pub fn range(&self) -> PipelineStageRange { self.range }

    pub fn device_name(&self) -> Result<String> {
        self.device.call(|runtime| runtime.device_name())
    }

    fn bound(&self, session: u64) -> Option<usize> {
        self.slots.iter().position(|b| b.is_some_and(|b| b.session == session))
    }

    /// Only position zero opens a session, so a lost binding never resumes
    /// on another sequence's state. Returns whether the slot is newly bound.
    fn bind(&mut self, session: u64, seq_pos: u32) -> Result<(usize, bool)> {
        self.tick += 1;
        let (slot, fresh) = match self.bound(session) {
            Some(slot) => (slot, false),
            None if seq_pos != 0 => return Err(invalid("unknown NemoChonk session past position zero")),
            None => match self.slots.iter().position(Option::is_none) {
                Some(slot) => (slot, true),
                None => {
                    let (slot, old) = self.slots.iter().enumerate()
                        .filter_map(|(i, b)| b.map(|b| (i, b)))
                        .min_by_key(|(_, b)| b.used).ok_or_else(|| invalid("no NemoChonk slots"))?;
                    eprintln!("NemoChonk stage {}: all {} slots bound, evicting idle session {}",
                        self.range.stage_idx, self.slots.len(), old.session);
                    (slot, true)
                }
            },
        };
        self.slots[slot] = Some(Binding { session, used: self.tick });
        Ok((slot, fresh))
    }

    fn run(&mut self, range: &PipelineStageRange, session: u64, seq_pos: u32, hidden: &mut [f32],
        keep_logits: bool) -> Result<()> {
        let width = self.width as usize;
        let n = hidden.len() / width;
        if *range != self.range || n == 0 || hidden.len() % width != 0
            || (range.has_embed && self.tokens.len() < n)
        {
            return Err(invalid("invalid NemoChonk batch for this stage"));
        }
        let (slot, fresh) = self.bind(session, seq_pos)?;
        let (stage, embed, head) = (range.stage_idx, range.has_embed, range.has_head);
        let tokens: Vec<u32> = if embed { self.tokens.drain(..n).collect() } else { Vec::new() };
        let input = if embed { Vec::new() } else { hidden.to_vec() };
        self.logits.clear();
        self.logits_for = None;
        let out = self.device.call(move |rt| {
            if fresh && rt.position(slot).map_err(execution(stage))? != 0 {
                rt.reset(slot).map_err(execution(stage))?;
            }
            if rt.position(slot).map_err(execution(stage))? != seq_pos as usize {
                return Err(invalid("noncontiguous NemoChonk position"));
            }
            let mut out = Vec::with_capacity(if head { 0 } else { input.len() });
            for i in 0..n {
                let row = if embed {
                    rt.forward_stage(slot, tokens[i], &[])
                } else {
                    rt.forward_stage(slot, 0, &input[i * width..(i + 1) * width])
                }.map_err(execution(stage))?;
                if !head || keep_logits || i + 1 == n {
                    out.extend(row);
                }
            }
            Ok(out)
        })??;
        if head {
            self.logits = out;
            self.logits_for = Some((session, seq_pos + n as u32));
        } else {
            hidden.copy_from_slice(&out);
        }
        Ok(())
    }

    /// Run a reassembled activation frame. Only a head-owning stage returns
    /// an output, keeping every row's logits only when the frame asks.
    pub fn forward_frame(&mut self, h: &MkpPipeHeader, hidden: &mut [f32])
        -> Result<Option<StageHeadOutput>> {
        if h.stage_idx != self.range.stage_idx || h.msg_kind != MsgKind::ActivationChunk
            || h.sideband.is_some() || h.is_mhc_4stream() || h.hidden_dim != self.width
            || h.seq_len == 0 || hidden.len() != h.seq_len as usize * self.width as usize
        {
            return Err(invalid("invalid NemoChonk activation frame"));
        }
        let range = self.range;
        self.run(&range, h.session_id, h.seq_pos, hidden, h.return_logits())?;
        if !range.has_head { return Ok(None); }
        self.finalize_head(&range, h.session_id, h.seq_pos, h.seq_len, hidden, h.return_logits())
    }
}

impl StageExecutor for NemoChonkStageExecutor {
    fn embed_tokens(&mut self, tokens: &[u32], hidden: &mut Vec<f32>) -> Result<u16> {
        if !self.range.has_embed || tokens.is_empty() || tokens.iter().any(|&t| t >= self.vocab) {
            return Err(invalid("invalid NemoChonk embedding request"));
        }
        self.tokens.extend(tokens);
        hidden.clear();
        hidden.resize(tokens.len() * self.width as usize, 0.0);
        Ok(self.width)
    }

    fn forward_stage(&mut self, range: &PipelineStageRange, session_id: u64, seq_pos: u32,
        hidden: &mut [f32]) -> Result<()> {
        self.run(range, session_id, seq_pos, hidden, true)
    }

    fn finalize_head(&mut self, range: &PipelineStageRange, session_id: u64, seq_pos: u32,
        seq_len: u16, _hidden: &[f32], return_logits: bool) -> Result<Option<StageHeadOutput>> {
        let vocab = self.vocab as usize;
        let rows = self.logits.len() / vocab;
        if *range != self.range || !range.has_head || seq_len == 0 || rows == 0
            || self.logits_for != seq_pos.checked_add(u32::from(seq_len)).map(|end| (session_id, end))
            || (return_logits && rows != seq_len as usize)
        {
            return Err(invalid("no NemoChonk head result for this session"));
        }
        let sampled = crate::session::argmax_token_id(&self.logits[(rows - 1) * vocab..])
            .map_err(execution(range.stage_idx))?;
        self.logits_for = None;
        let logits = if return_logits { std::mem::take(&mut self.logits) } else {
            self.logits.clear();
            Vec::new()
        };
        Ok(Some(StageHeadOutput {
            vocab_size: self.vocab, seq_len, sampled_token: sampled as u32,
            logits_dtype: return_logits.then_some(ActivationDtype::F32), logits, draft_tokens: Vec::new(),
        }))
    }

    fn reset_session(&mut self, session_id: u64) -> Result<()> {
        let Some(slot) = self.bound(session_id) else { return Ok(()) };
        let stage = self.range.stage_idx;
        self.device.call(move |rt| rt.reset(slot).map_err(execution(stage)))??;
        self.slots[slot] = None;
        if self.logits_for.is_some_and(|(session, _)| session == session_id) {
            self.logits.clear();
            self.logits_for = None;
        }
        Ok(())
    }

    fn stage_health(&self) -> Option<StageExecutorHealth> {
        let active_sessions = self.slots.iter().flatten().count() as u64;
        Some(StageExecutorHealth { active_sessions, ..self.health })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{
        cosine_similarity, encoded_activation_bytes, pack_activations_into, unpack_activations_into,
        MicroBatchScheduler, MicroBatchSchedulerConfig, PipeChannel, StageAssignment,
        TokenBatchRequest, UdpPipeTransport, FLAG_FINAL_OUTPUT, FLAG_HEAD_OUTPUT, FLAG_IS_LOGITS,
    };
    use crate::{GgufArray, GgufValue, MiniNemoChonk, RouterBiasSpace, TensorType};
    use makepad_ai_loader::formats::gguf_write::{self, TensorSpec};
    use makepad_ai_loader::quant::block_size;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const CPU: NemoChonkBackendKind = NemoChonkBackendKind::CpuOracle;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
    }

    fn layer(name: &str) -> Option<(usize, &str)> {
        let (index, rest) = name.strip_prefix("blk.")?.split_once('.')?;
        Some((index.parse().ok()?, rest))
    }

    /// MiniNemoChonk's four block kinds, repeated as M- M *E ME M *E ME M-.
    /// Repeated quantized weights are rotated by one block, so equal kinds
    /// never share weights and a misplaced slice changes the logits.
    fn fixture(space: RouterBiasSpace) -> crate::Result<(Fixture, LlamaModel)> {
        const SOURCE: [usize; 8] = [0, 1, 2, 3, 1, 2, 3, 0];
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = |kind: &str| Fixture(std::env::temp_dir().join(format!(
            "nemochonk-stage-{kind}-{}-{}.gguf", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        let base = path("base");
        MiniNemoChonk::new(space, (space == RouterBiasSpace::Logit).then_some(-20.0))?.write(&base.0)?;
        let mini = LlamaModel::load(&base.0)?;
        let mut kv = mini.gguf.kv.clone();
        for item in &mut kv {
            match (item.key.as_str(), &mut item.value) {
                ("nemochonk.block_count", value) => *value = GgufValue::Uint32(SOURCE.len() as u32),
                ("nemochonk.attention.head_count_kv" | "nemochonk.feed_forward_length"
                    | "nemochonk.expert_feed_forward_length", GgufValue::Array(GgufArray::Int32(values))) => {
                    *values = SOURCE.iter().map(|&i| values[i]).collect();
                }
                _ => {}
            }
        }
        let (mut specs, mut payloads) = (Vec::new(), Vec::new());
        for t in &mini.gguf.tensors {
            let bytes = mini.gguf.read_tensor_bytes(&t.name)?;
            let mut add = |name, bytes| {
                specs.push(TensorSpec { name, dimensions: t.dimensions.clone(), tensor_type: t.tensor_type });
                payloads.push(bytes);
            };
            let Some((index, rest)) = layer(&t.name) else {
                add(t.name.clone(), bytes);
                continue;
            };
            for (j, _) in SOURCE.iter().enumerate().filter(|&(_, &i)| i == index) {
                let mut bytes = bytes.clone();
                if j >= 4 && !matches!(t.tensor_type, TensorType::F32 | TensorType::F16 | TensorType::BF16) {
                    bytes.rotate_left(block_size(t.tensor_type.ggml_type()));
                }
                add(format!("blk.{j}.{rest}"), bytes);
            }
        }
        let file = path("pipe");
        let layout = gguf_write::create(&file.0, &kv, &specs)?;
        let mut out = std::fs::OpenOptions::new().write(true).open(&file.0)?;
        for (i, bytes) in payloads.iter().enumerate() {
            gguf_write::write_range(&mut out, &layout, i, 0, bytes)?;
        }
        drop(out);
        let model = LlamaModel::load(&file.0)?;
        Ok((file, model))
    }

    /// Bytes a stage owns by name, independent of the loader's layout.
    fn local_bytes(model: &LlamaModel, range: PipelineStageRange) -> u64 {
        model.gguf.tensors.iter().filter(|t| match layer(&t.name) {
            Some((index, _)) => range.contains_layer(index as u32),
            None if t.name == "token_embd.weight" => range.has_embed,
            None => range.has_head,
        }).map(|t| t.size_bytes).sum()
    }

    fn last_token(rows: &[f32]) -> u32 {
        crate::session::argmax_token_id(&rows[rows.len() - 32..]).unwrap() as u32
    }

    fn range(stage_idx: usize, cuts: &[u32]) -> PipelineStageRange {
        let total = cuts.len() - 1;
        PipelineStageRange {
            stage_idx: stage_idx as u16, total_stages: total as u16, start_layer: cuts[stage_idx],
            end_layer: cuts[stage_idx + 1], has_embed: stage_idx == 0, has_head: stage_idx + 1 == total,
        }
    }

    #[test]
    fn rejects_misplaced_ranges_frames_and_sessions() -> crate::Result<()> {
        let (_file, model) = fixture(RouterBiasSpace::Score)?;
        let cuts = [0, 3, 8];
        for bad in [
            PipelineStageRange { has_embed: false, ..range(0, &cuts) },
            PipelineStageRange { has_head: false, ..range(1, &cuts) },
            PipelineStageRange { end_layer: 9, ..range(1, &cuts) },
            PipelineStageRange { start_layer: 3, end_layer: 3, ..range(1, &cuts) },
        ] {
            assert!(NemoChonkStageExecutor::load(&model, bad, CPU, 16, 1).is_err(), "{bad:?}");
        }
        let mut first = NemoChonkStageExecutor::load(&model, range(0, &cuts), CPU, 16, 1).unwrap();
        let mut last = NemoChonkStageExecutor::load(&model, range(1, &cuts), CPU, 16, 1).unwrap();
        let mut hidden = Vec::new();
        assert!(first.embed_tokens(&[32], &mut hidden).is_err());
        assert_eq!(first.embed_tokens(&[3, 5], &mut hidden).unwrap(), 96);
        first.forward_stage(&range(0, &cuts), 4, 0, &mut hidden).unwrap();
        let mut h = MkpPipeHeader::new(MsgKind::ActivationChunk, ActivationDtype::F32, 0, 4, 1, 0, 1, 0, 2, 96);
        assert!(last.forward_frame(&MkpPipeHeader { hidden_dim: 32, seq_len: 6, ..h }, &mut hidden).is_err());
        assert!(last.forward_frame(&MkpPipeHeader { seq_pos: 1, ..h }, &mut hidden).is_err());
        assert!(last.forward_frame(&MkpPipeHeader { stage_idx: 0, ..h }, &mut hidden).is_err());
        let head = last.forward_frame(&h, &mut hidden).unwrap().unwrap();
        assert_eq!((head.seq_len, head.logits.len(), head.logits_dtype), (2, 0, None));
        assert!(last.finalize_head(&range(1, &cuts), 4, 0, 2, &hidden, false).is_err());
        // One slot: a second session evicts the first, which can't resume.
        h.session_id = 5;
        h.seq_len = 1;
        let mut row = hidden[..96].to_vec();
        last.forward_frame(&h, &mut row).unwrap();
        assert_eq!(last.stage_health().unwrap().active_sessions, 1);
        h.session_id = 4;
        h.seq_pos = 2;
        assert!(last.forward_frame(&h, &mut row).is_err());
        last.reset_session(5).unwrap();
        assert_eq!(last.stage_health().unwrap().active_sessions, 0);
        Ok(())
    }

    #[test]
    fn seven_stage_udp_matches_cpu_oracle_with_local_weights_only() -> crate::Result<()> {
        let (_file, model) = fixture(RouterBiasSpace::Logit)?;
        let total: u64 = model.gguf.tensors.iter().map(|t| t.size_bytes).sum();
        let prompt = [3u32, 5, 2];
        // Positions 0..=6 cross the fixture's top-4 sparse boundary in both DSA blocks.
        let mut oracle = NemoChonkRuntime::new(&model, CPU, 16, 1)?;
        // The same F32 schedule cut once in process, for bit-exact F32 wire parity.
        let mut head = NemoChonkRuntime::load_stage(&model, 0..1, CPU, 16, 1)?;
        let mut tail = NemoChonkRuntime::load_stage(&model, 1..8, CPU, 16, 1)?;
        let (mut expected, mut exact) = (Vec::new(), Vec::new());
        let mut tokens = prompt.to_vec();
        for _ in 0..5 {
            let (mut rows, mut cut_rows) = (Vec::new(), Vec::new());
            for &token in &tokens {
                rows.extend(oracle.decode(0, token)?);
                let streams = head.forward_stage(0, token, &[])?;
                cut_rows.extend(tail.forward_stage(0, 0, &streams)?);
            }
            tokens = vec![last_token(&rows)];
            expected.push(rows);
            exact.push(cut_rows);
        }

        let cuts = [0, 1, 2, 3, 4, 5, 6, 8];
        for dtype in [ActivationDtype::F32, ActivationDtype::Fp8E4M3] {
            let mut channels: Vec<_> = (0..7).map(|_| PipeChannel::new(
                UdpPipeTransport::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap(), Default::default(),
            )).collect();
            let plan: Vec<_> = channels.iter().enumerate().map(|(i, ch)| StageAssignment {
                range: range(i, &cuts), addr: ch.local_addr(), node_id: format!("stage-{i}"), weight_gb: 0.,
                usable_budget_gb: 0., total_vram_gb: 0., free_vram_gb: 0., budget_utilization: 0.,
            }).collect();
            let mut stages = Vec::new();
            let mut loaded = 0;
            for a in &plan {
                let exec = NemoChonkStageExecutor::load(&model, a.range, CPU, 16, 1).unwrap();
                let health = exec.stage_health().unwrap();
                assert_eq!(health.loaded_weight_bytes, local_bytes(&model, a.range), "{:?}", a.range);
                assert_eq!(health.loaded_weight_bytes + health.skipped_weight_bytes, total);
                loaded += health.loaded_weight_bytes;
                stages.push(exec);
            }
            assert_eq!(loaded, total);
            let mut first = stages.remove(0);
            let config = MicroBatchSchedulerConfig { wire_dtype: dtype, ..Default::default() };
            let mut sched = MicroBatchScheduler::new(plan.clone(), channels.remove(0), config).unwrap();
            let steps = expected.len();
            std::thread::scope(|scope| {
                for (mut exec, mut ch) in stages.into_iter().zip(channels) {
                    let i = exec.range().stage_idx as usize;
                    let dst = plan[(i + 1) % plan.len()].addr;
                    scope.spawn(move || {
                        for _ in 0..steps {
                            let msg = ch.recv_message(Duration::from_secs(5)).unwrap().unwrap();
                            let mut h = msg.header;
                            assert_eq!((h.dtype, h.stage_idx, h.hidden_dim), (dtype, i as u16, 96));
                            let group = h.fp8_group_size();
                            let mut hidden = vec![0.; h.seq_len as usize * 96];
                            unpack_activations_into(dtype, group, hidden.len(), &msg.payload, &mut hidden).unwrap();
                            let mut bytes = Vec::new();
                            if let Some(head) = exec.forward_frame(&h, &mut hidden).unwrap() {
                                h.flags = FLAG_FINAL_OUTPUT | FLAG_HEAD_OUTPUT | FLAG_IS_LOGITS;
                                h.dtype = ActivationDtype::F32;
                                head.encode_into(group, &mut bytes).unwrap();
                            } else {
                                h.stage_idx += 1;
                                bytes.resize(encoded_activation_bytes(dtype, hidden.len(), group).unwrap(), 0);
                                pack_activations_into(dtype, group, &hidden, &mut bytes).unwrap();
                            }
                            ch.send_message(dst, h, &bytes).unwrap();
                        }
                    });
                }
                let mut req = TokenBatchRequest::new(11, 0, prompt.to_vec(), true);
                for (step, reference) in expected.iter().enumerate() {
                    let (out, _) = sched.run_tokens_step(&mut first, std::slice::from_ref(&req)).unwrap();
                    let logits = &out[0].logits;
                    assert_eq!((out[0].seq_len as usize, logits.len()), (req.tokens.len(), reference.len()));
                    assert!(logits.iter().all(|v| v.is_finite()));
                    let max = logits.iter().zip(reference).map(|(a, b)| (a - b).abs()).fold(0., f32::max);
                    let cosine = cosine_similarity(logits, reference);
                    eprintln!("NemoChonk 7-stage {dtype:?} step {step} max={max} cosine={cosine}");
                    if dtype == ActivationDtype::F32 {
                        assert!(logits.iter().zip(&exact[step]).all(|(a, b)| a.to_bits() == b.to_bits()));
                        assert!(max < 2e-3, "step {step} max_abs {max}");
                    } else {
                        assert!(cosine > 0.99, "step {step} cosine {cosine}");
                    }
                    assert_eq!(out[0].sampled_token, last_token(reference), "step {step}");
                    req.seq_pos += req.tokens.len() as u32;
                    req.tokens = vec![out[0].sampled_token];
                }
            });
        }
        Ok(())
    }
}
