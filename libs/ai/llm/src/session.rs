use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use crate::{ggml_row_size_for_type, NemoChonkBackendKind, NemoChonkRuntime, NemoChonkState, TensorType};

use crate::error::{LlamaError, Result};
use crate::exec::{CompiledHybridDecode, ExecBackendKind, ExecContextBuffers, ExecRuntime, RuntimeScratchInput};
use crate::draft_vocab::DraftVocab;
use crate::kv_rows::{writes_fit, KvRows};
use crate::model::LlamaModel;
use crate::omni_audio_embed::{AudioPrefill, AudioShape};
use crate::plan::ModelExecutionPlan;
use crate::sampler::{self, Distribution, RowOut, RowReadout, RowWeights, WeighSpec};
use crate::slots::{
    pooled_checkpoint_extra_rows, pooled_checkpointed_state_rows, pooled_state_arena_rows,
    prefill_kv_window, SharedPrefixSnapshot, COLUMN_BUDGET, MOE_COLUMN_BUDGET, MROPE_COMPONENTS,
};
use crate::runtime::{
    allocate_hybrid_shared_cache_tensors, attention_mask_tensor_type, kq_mask_key, HybridCacheLayout,
    HybridCacheShape, HybridCacheTemplate, HybridCacheTypes, HybridDecodeBatchLayout,
    HybridDecodeRun, HybridDecodeSpec, HybridLayerFfnSpec, HybridLayerSpec,
    HybridSharedCacheTensorIds, LogitsProbeInput, ProbeInputKind,
};
use crate::vocab::LlamaVocab;
use crate::weights::LoadedGgufWeights;

const DEFAULT_EXTRA_ACTIVATION_BYTES: usize = 512 << 20;
// Was 1 while batched prefill produced garbage — root cause was the non-flat
// unary metal dispatch dropping its ne0-chunk grid factor (fixed 2026-07-28,
// see makepad-ggml `executes_unary_large_rows_on_metal_when_available`).
// Batched prefill now verifies against sequential on qwen35 4B/9B up to 64.
const DEFAULT_PREFILL_BATCH_SIZE: usize = 32;
const GRAPH_RESERVE_RETRY_BYTES: usize = 64 << 20;
const MAX_GRAPH_RESERVE_RETRIES: usize = 4;
/// Keys, values and recurrent state of one session. No supported device has
/// this much memory, so a larger request comes from a broken file or config.
const MAX_CACHE_BYTES: u64 = 512 << 30;
/// Attention-graph key widths round up to this bucket, bounding the number
/// of compiled graphs per batch shape at max_context / bucket.
/// llama.cpp `llama-kv-cache.cpp:1116-1126` pads live `n_kv` to
/// `max(n_pad, 256)` so `K.ne[1] % FATTN_KQ_STRIDE == 0` and
/// `fattn.cu:402` can pick VEC on Ada decode (`GQA>4`, `KV<8192`).
const GRAPH_KEY_BUCKET: usize = 256;

/// Precision for a matched pair of attention caches. FP8 is CUDA-only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KvCacheType {
    F16,
    Q8_0,
    F32,
    F8E4M3,
}

impl std::str::FromStr for KvCacheType {
    type Err = LlamaError;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "f16" | "fp16" | "16" => Ok(Self::F16),
            "q8" | "q8_0" | "int8" | "8" => Ok(Self::Q8_0),
            "f32" | "fp32" => Ok(Self::F32),
            "fp8" | "f8e4m3" | "f8_e4m3" | "e4m3" => Ok(Self::F8E4M3),
            _ => Err(LlamaError::format(format!("unknown KV precision '{value}'"))),
        }
    }
}

impl LlamaSessionConfig {
    /// Apply a parsed `--kv` argument to both caches.
    pub fn with_kv_cache(mut self, precision: KvCacheType) -> Self {
        let ty = match precision {
            KvCacheType::F16 => TensorType::F16,
            KvCacheType::Q8_0 => TensorType::Q8_0,
            KvCacheType::F32 => TensorType::F32,
            KvCacheType::F8E4M3 => TensorType::F8E4M3,
        };
        self.attention_k_type = ty;
        self.attention_v_type = ty;
        self
    }

    // Sizing and allocation must see the same override. The hub already
    // resolves its other precisions (including its runtime setting).
    // Gemma 4 and NemoChonk run with F16 whatever is asked for.
    fn resolve_kv(mut self, model: &LlamaModel) -> Result<Self> {
        if model.gemma4.is_some() || model.nemochonk.is_some() {
            return Ok(self.with_kv_cache(KvCacheType::F16));
        }
        if let Ok(value) = std::env::var("MAKEPAD_LLM_KV") {
            self = self.with_kv_cache(value.parse()?);
        } else if std::env::var("MAKEPAD_ASSET_AI_LLM_KV").is_ok_and(|v| {
            v.parse::<KvCacheType>().ok() == Some(KvCacheType::F8E4M3)
        }) {
            self = self.with_kv_cache(KvCacheType::F8E4M3);
        }
        let fp8 = TensorType::F8E4M3;
        if self.attention_k_type == fp8 || self.attention_v_type == fp8 {
            if self.attention_k_type != self.attention_v_type || ExecBackendKind::resolve_env()? != ExecBackendKind::Cuda {
                return Err(LlamaError::unsupported("scaled E4M3 needs matching K and V caches on CUDA"));
            }
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LlamaSessionConfig {
    pub max_context: Option<u32>,
    pub max_sequences: u32,
    pub prefill_batch_size: usize,
    pub attention_k_type: TensorType,
    pub attention_v_type: TensorType,
    pub recurrent_r_type: TensorType,
    pub recurrent_s_type: TensorType,
    pub extra_activation_bytes: usize,
    /// Maximum MTP draft tokens per speculative step. 0 disables speculative
    /// decoding entirely, and then the nextn block is not even loaded.
    pub spec_draft_max: usize,
    /// Execute logits-producing graphs without copying logits back to the
    /// host. Intended for fixed-token throughput measurements.
    pub skip_logits_readback: bool,
    /// Weigh sampled rows on the host even where the backend weighs them on
    /// the device: the reference arm of the sampler gate. The weights are the
    /// same bits either way, so only the time differs.
    pub weigh_on_host: bool,
    /// Opt in (`--ple-vram`) to placing Per-Layer Embedding (PLE) n-gram tables
    /// in device VRAM instead of zero-copy `HostMmap` host DDR5 RAM.
    /// Defaults to `false` (0 bytes of PLE uploaded to device).
    pub ple_in_vram: bool,
}

impl Default for LlamaSessionConfig {
    fn default() -> Self {
        Self {
            max_context: None,
            max_sequences: 1,
            prefill_batch_size: DEFAULT_PREFILL_BATCH_SIZE,
            attention_k_type: TensorType::F16,
            attention_v_type: TensorType::F16,
            recurrent_r_type: TensorType::F32,
            recurrent_s_type: TensorType::F32,
            extra_activation_bytes: DEFAULT_EXTRA_ACTIVATION_BYTES,
            spec_draft_max: 0,
            skip_logits_readback: false,
            weigh_on_host: false,
            ple_in_vram: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LlamaStopReason {
    MaxNewTokens,
    EndOfSequence,
    PaddingToken,
}

#[derive(Clone, Debug)]
pub struct LlamaGeneration {
    pub token_ids: Vec<i32>,
    pub text: String,
    pub stop_reason: LlamaStopReason,
}

/// Which of the session's decode specs a compiled graph was built from.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SessionGraphKind {
    /// The main network, token-id input.
    Main,
    /// Precomputed embeddings, optionally publishing the LM-head input.
    MainEmbeddings { tap: bool },
    /// The main network with per-token recurrent state checkpoints, used for
    /// speculative verification batches.
    MainVerify,
    /// The `blk.N` multi-token-prediction draft head.
    MtpDraft,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SessionGraphParams {
    kind: SessionGraphKind,
    n_tokens: usize,
    n_outputs: usize,
    /// First arena row this graph's attention window starts at.
    ///
    /// Part of the KEY because two graphs of the same shape over different
    /// windows are different graphs: one reads slot 1's rows, the other slot
    /// 2's. Zero for everything except a slot's own prefill, so every graph
    /// that existed before keys, compiles and runs exactly as it did.
    attention_key_base: usize,
    attention_key_count: usize,
    /// Slots sharing this batch. 1 for every single-sequence path, which is
    /// every path that exists today — so a solo session keys, compiles and
    /// runs exactly the graph it always did.
    n_seqs: usize,
}

impl SessionGraphParams {
    fn new(n_tokens: usize, n_outputs: usize, attention_key_count: usize) -> Self {
        Self {
            kind: SessionGraphKind::Main,
            n_tokens,
            n_outputs,
            attention_key_base: 0,
            attention_key_count,
            n_seqs: 1,
        }
    }

    fn greedy(n_tokens: usize, attention_key_count: usize) -> Self {
        Self::new(n_tokens, 1, attention_key_count)
    }

    /// One token per slot, one logit row per slot. `n_seqs == 1` reduces to
    /// `Self::new(1, 1, ..)`, i.e. today's single-token decode key, so the solo
    /// lane shares the existing compiled graph instead of getting a twin.
    fn batched(n_seqs: usize, attention_key_count: usize) -> Self {
        Self {
            kind: SessionGraphKind::Main,
            n_tokens: n_seqs,
            n_outputs: n_seqs,
            attention_key_base: 0,
            attention_key_count,
            n_seqs,
        }
    }

    /// A verify batch spanning `n_seqs` lanes, `n_tokens / n_seqs` tokens each.
    ///
    /// At one lane this reduces to `Self::verify(n_tokens, ..)` exactly, so the
    /// solo speculative path keys and reuses the graph it always did rather
    /// than compiling a twin of it.
    fn verify_batched(n_seqs: usize, n_tokens: usize, attention_key_count: usize) -> Self {
        Self {
            kind: SessionGraphKind::MainVerify,
            n_tokens,
            n_outputs: n_tokens,
            attention_key_base: 0,
            attention_key_count,
            n_seqs,
        }
    }

    fn greedy_embeddings(n_tokens: usize, attention_key_count: usize) -> Self {
        let mut params = Self::greedy(n_tokens, attention_key_count);
        params.kind = SessionGraphKind::MainEmbeddings { tap: false };
        params
    }

    fn mtp_draft(n_tokens: usize, attention_key_count: usize) -> Self {
        Self {
            kind: SessionGraphKind::MtpDraft,
            n_tokens,
            n_outputs: 1,
            attention_key_base: 0,
            attention_key_count,
            n_seqs: 1,
        }
    }

    /// One draft step for each of `width` lanes: `width` columns, `width`
    /// logit rows.
    ///
    /// `n_seqs` stays 1 and that is not an oversight. The draft head is a
    /// single ATTENTION layer with a dense FFN (`qwen35_mtp_decode_spec`) — no
    /// recurrent scan, so nothing in its graph needs the sequence count. Lane
    /// separation is carried entirely by the per-token write rows and the mask
    /// lower bounds, the same way a slot prefill carries it.
    ///
    /// At width 1 this is `Self::mtp_draft(1, ..)` exactly.
    fn mtp_draft_batched(width: usize, attention_key_count: usize) -> Self {
        Self {
            kind: SessionGraphKind::MtpDraft,
            n_tokens: width,
            n_outputs: width,
            attention_key_base: 0,
            attention_key_count,
            n_seqs: 1,
        }
    }

    fn token_generation(max_context: usize) -> Self {
        Self::greedy(1, max_context)
    }
}

fn draft_head_source(plan: &ModelExecutionPlan) -> Result<&crate::GgufTensorInfo> {
    use crate::qwen35_runtime::{INVENTORY_NEXTN_SHARED_HEAD, INVENTORY_OUTPUT};

    plan.inventory
        .globals
        .get(INVENTORY_NEXTN_SHARED_HEAD)
        .or_else(|| plan.inventory.globals.get(INVENTORY_OUTPUT))
        .ok_or_else(|| LlamaError::format("execution plan is missing draft head source tensor"))
}

fn restricted_draft_head_bytes(
    model_path: &Path,
    plan: &ModelExecutionPlan,
) -> Result<Option<usize>> {
    let source = draft_head_source(plan)?;
    let [width, rows, ..] = source.dimensions.as_slice() else {
        return Err(LlamaError::format("draft head source is missing its row dimensions"));
    };
    let vocab_size = u32::try_from(*rows)
        .map_err(|_| LlamaError::format("draft head vocabulary size does not fit in u32"))?;
    let Some(vocab) = DraftVocab::load_for_model(model_path, vocab_size)? else {
        return Ok(None);
    };
    let width = i64::try_from(*width)
        .map_err(|_| LlamaError::format("draft head row width does not fit in i64"))?;
    let row_bytes = ggml_row_size_for_type(source.tensor_type, width).map_err(LlamaError::format)?;
    let bytes = row_bytes.checked_mul(vocab.len())
        .ok_or_else(|| LlamaError::format("restricted draft head size overflows"))?;
    Ok(Some(bytes))
}

/// Build the row-compacted draft LM head: gather the draft vocabulary's rows
/// out of the full `output.weight` into a new `[n_embd, draft_vocab]` tensor of
/// the same quantised type.
///
/// Rows of a ggml matrix are contiguous byte runs, so this is a gather of
/// fixed-size slices and the kept rows stay **bit-identical** to the full
/// head's — a draft logit for a kept token is exactly the logit the full head
/// would have produced. Must run before the context buffers are created: the
/// resident prefix of the arena is what gets uploaded.
fn build_restricted_draft_head(
    weights: &mut LoadedGgufWeights,
    plan: &ModelExecutionPlan,
    vocab: &DraftVocab,
) -> Result<()> {
    let source_name = &draft_head_source(plan)?.name;
    let source_id = weights.require_tensor_id(source_name)?;
    let source = weights
        .ctx
        .tensor(source_id)
        .ok_or_else(|| LlamaError::format("draft head source tensor is invalid"))?;
    let n_embd = source.ne[0];
    let rows = source.ne[1];
    let ty = source.desc.ty;
    if u32::try_from(rows).unwrap_or(u32::MAX) != vocab.vocab_size {
        return Err(LlamaError::format(format!(
            "draft vocabulary was built for {} rows, '{source_name}' has {rows}",
            vocab.vocab_size
        )));
    }
    let row_bytes = ggml_row_size_for_type(ty, n_embd).map_err(LlamaError::format)?;

    // Gather host-side first: with a mapped gguf the source lives in the
    // read-only region and the destination in the dirty one, so they cannot be
    // borrowed at once.
    let mut gathered = Vec::with_capacity(row_bytes * vocab.len());
    {
        let source_bytes = weights
            .ctx
            .tensor_data(source_id)
            .map_err(LlamaError::format)?;
        for &token in &vocab.ids {
            let start = (token as usize)
                .checked_mul(row_bytes)
                .ok_or_else(|| LlamaError::format("draft head row offset overflow"))?;
            let end = start
                .checked_add(row_bytes)
                .ok_or_else(|| LlamaError::format("draft head row offset overflow"))?;
            let row = source_bytes.get(start..end).ok_or_else(|| {
                LlamaError::format(format!("draft head row {token} is outside '{source_name}'"))
            })?;
            gathered.extend_from_slice(row);
        }
    }

    let head = weights
        .ctx
        .new_named_tensor(
            crate::qwen35_runtime::MTP_DRAFT_HEAD_TENSOR,
            ty,
            2,
            &[n_embd, vocab.len() as i64],
            crate::BufferUsage::Weights,
        )
        .map_err(LlamaError::format)?;
    weights
        .ctx
        .write_tensor_data(head, &gathered)
        .map_err(LlamaError::format)?;
    weights
        .tensor_ids
        .insert(crate::qwen35_runtime::MTP_DRAFT_HEAD_TENSOR.to_string(), head);
    Ok(())
}

/// Rows in the hidden-carry ring. Sized well above a prefill chunk so the MTP
/// prefill hook can cover many main chunks per draft-graph call: that graph's
/// LM head reads ~1 GB of weights per call regardless of batch size, so fewer
/// and larger calls are far cheaper. One extra row (index `carry_ring`) is the
/// draft chain's scratch row.
const MTP_CARRY_RING_TARGET: usize = 2048;

fn mtp_carry_ring(prefill_batch_size: usize, draft_max: usize, max_context: usize) -> usize {
    // A verify batch of `draft_max + 1` positions writes rows
    // `base+1 ..= base+draft_max+1`, so the ring must never wrap onto `base`.
    let min_rows = prefill_batch_size.max(draft_max + 2);
    MTP_CARRY_RING_TARGET
        .min(max_context.max(min_rows))
        .max(min_rows)
}

/// Rows the hidden-carry tensor needs for `lanes` lanes.
///
/// Each lane owns a contiguous block of `carry_ring + 2` rows: its ring, then
/// its scratch row, then its never-written zero row. Lane 0's block starts at
/// row 0, so a single-lane session addresses exactly the rows it always did.
///
/// The ring is indexed `position % carry_ring`, so a SHARED ring silently
/// aliases whenever two lanes sit at congruent positions — at ring 2048, every
/// 2048 tokens. That is a wrong-hidden-state feeding the draft head, which
/// surfaces as the model getting subtly worse rather than as an error. Per-lane
/// blocks make the collision unrepresentable.
fn carry_rows_total(carry_ring: usize, lanes: usize) -> Result<usize> {
    carry_ring.checked_add(2)
        .and_then(|rows| rows.checked_mul(lanes.max(1)))
        .ok_or_else(|| LlamaError::format("mtp carry row count overflows"))
}

fn carry_ring_bytes(hidden_size: u32, carry_ring: usize, lanes: usize) -> Result<usize> {
    ggml_row_size_for_type(TensorType::F32, i64::from(hidden_size))
        .map_err(LlamaError::format)?
        .checked_mul(carry_rows_total(carry_ring, lanes)?)
        .ok_or_else(|| LlamaError::format("overflow sizing the mtp hidden carry"))
}

/// Live speculative-decoding state.
#[derive(Clone, Copy, Debug)]
struct MtpRuntime {
    draft_max: usize,
    /// Recurrent r/s cache row holding the committed state.
    state_row: i32,
    /// Hidden-carry ring length. The carry tensor has `carry_ring + 2` rows:
    /// the ring, then the draft chain's scratch row, then a row that is never
    /// written so it stays zero (the `h_{-1}` the first token needs).
    carry_ring: usize,
    /// Tokens whose MTP KV has been filled (the draft head lags the main
    /// model until the prefill hook catches it up).
    mtp_filled: usize,
    drafted: u64,
    accepted: u64,
    rounds: u64,
    draft_nanos: u64,
    verify_nanos: u64,
    catchup_nanos: u64,
    weighed_rows: u64,
    wide_rows: u64,
}

/// Counters for a speculative run: how many draft tokens were proposed, how
/// many were accepted, and how many verify batches ran.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SpeculativeStats {
    pub drafted: u64,
    pub accepted: u64,
    pub rounds: u64,
    /// Wall time inside the draft-head forwards, the verify forward, and the
    /// draft-head KV catch-up, in nanoseconds.
    pub draft_nanos: u64,
    pub verify_nanos: u64,
    pub catchup_nanos: u64,
    /// Sampled rows the forwards weighed, and how many of them had a nucleus
    /// wider than the weighed candidates, so every weight came back.
    pub weighed_rows: u64,
    pub wide_rows: u64,
}

impl SpeculativeStats {
    /// Draft acceptance rate, llama.cpp's `n_accept / n_drafted`.
    pub fn acceptance(&self) -> f64 {
        if self.drafted == 0 {
            0.0
        } else {
            self.accepted as f64 / self.drafted as f64
        }
    }

    /// Mean tokens committed per verify forward (1.0 == no speedup).
    pub fn tokens_per_round(&self) -> f64 {
        if self.rounds == 0 {
            0.0
        } else {
            (self.accepted + self.rounds) as f64 / self.rounds as f64
        }
    }
}

// Include both tensor type codes even when two encodings have identical
// row sizes (e.g. Q8_0 and scaled E4M3 at D=64).
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
struct KvIdentity {
    k: u32,
    v: u32,
}

impl KvIdentity {
    fn from_specs(spec: &HybridDecodeSpec, mtp: Option<&HybridDecodeSpec>) -> Self {
        spec.layers.iter().chain(mtp.into_iter().flat_map(|m| &m.layers)).find_map(|layer| {
            let HybridLayerSpec::Attention { decode, .. } = layer else { return None };
            Some(Self { k: decode.cache.k_type as u32, v: decode.cache.v_type as u32 })
        }).unwrap_or_default()
    }

    // SharedPrefixSnapshot carries opaque byte buffers. An odd-length
    // envelope distinguishes scaled FP8 even from equal-pitch Q8_0.
    fn wrap_prefix(self, mut bytes: Vec<u8>) -> Vec<u8> {
        if self.k == TensorType::F8E4M3 as u32 {
            bytes.reserve_exact(1);
            bytes.push(TensorType::F8E4M3 as u8);
        }
        bytes
    }

    fn prefix_data(self, bytes: &[u8]) -> Result<&[u8]> {
        if self.k == TensorType::F8E4M3 as u32 {
            if let Some((&tag, data)) = bytes.split_last() {
                if tag == TensorType::F8E4M3 as u8 && data.len() % 4 == 0 {
                    return Ok(data);
                }
            }
        } else if bytes.len() % 2 == 0 {
            return Ok(bytes);
        }
        Err(LlamaError::format("prefix KV precision mismatch"))
    }
}

struct SessionGraphSet {
    kv: KvIdentity,
    planned_runtime_scratch: usize,
    shared_runtime: ExecRuntime,
    shared_cache: HybridSharedCacheTensorIds,
    shared_buffers: ExecContextBuffers,
    compiled_by_params: BTreeMap<(KvIdentity, SessionGraphParams), CompiledHybridDecode>,
    /// `[hidden_size, rows]` F32 State tensor holding post-final-norm hidden
    /// rows between the main graph and the MTP draft graph.
    hidden_carry: Option<crate::TensorId>,
    /// Attention rows left over from before a reset: the main network's
    /// caches, then the draft head's, which fills behind it.
    kv_rows: [KvRows; 2],
}

impl SessionGraphSet {
    fn graph_for_mut(&mut self, params: SessionGraphParams) -> Option<&mut CompiledHybridDecode> {
        self.compiled_by_params.get_mut(&(self.kv, params))
    }

    fn has_graph(&self, params: SessionGraphParams) -> bool {
        self.compiled_by_params.contains_key(&(self.kv, params))
    }

    fn insert_graph(&mut self, params: SessionGraphParams, compiled: CompiledHybridDecode) {
        self.compiled_by_params.insert((self.kv, params), compiled);
    }

    fn evict_graphs_except(&mut self, keep: SessionGraphParams) {
        self.compiled_by_params.retain(|params, _| *params == (self.kv, keep));
    }
}

/// Byte range of rows `first .. first + rows` of a 2-D state tensor.
///
/// Row-addressed because that is how `get_rows`/`set_rows` address these
/// caches: dimension 1 is the row and `nb[1]` is its stride. Every bound is
/// checked — a range computed one row wide of where it should be would clear
/// the neighbouring slot's state, which is the exact failure this is meant to
/// prevent, arrived at from the other side.
fn state_row_range(
    ctx: &crate::Context,
    tensor_id: crate::TensorId,
    first: usize,
    rows: usize,
) -> Result<(usize, usize)> {
    let tensor = ctx
        .tensor(tensor_id)
        .ok_or_else(|| LlamaError::format(format!("invalid state tensor id {tensor_id}")))?;
    let total = usize::try_from(tensor.ne[1]).unwrap_or(0);
    if tensor.ne[2] != 1 || tensor.ne[3] != 1 {
        return Err(LlamaError::format(format!(
            "state tensor {tensor_id} is not row-addressed: shape {:?}",
            tensor.ne
        )));
    }
    let end = first.checked_add(rows).ok_or_else(|| LlamaError::format("state row range overflow"))?;
    if end > total {
        return Err(LlamaError::format(format!(
            "rows {first}..{} are outside the {total}-row state tensor {tensor_id}",
            end
        )));
    }
    let stride = tensor.nb[1];
    let offset = tensor
        .data_offset
        .ok_or_else(|| {
            LlamaError::format(format!("state tensor {tensor_id} has no allocated data"))
        })?
        .checked_add(first.checked_mul(stride).ok_or_else(|| LlamaError::format("state offset overflow"))?)
        .ok_or_else(|| LlamaError::format("overflow computing a state row offset"))?;
    let len = rows.checked_mul(stride).ok_or_else(|| LlamaError::format("state length overflow"))?;
    Ok((offset, len))
}

/// The state a reset zeroes in place: every recurrent row and the hidden carry.
/// Attention rows are not here; [`KvRows`] keeps what a reset owes for them.
fn recurrent_state_ranges(
    ctx: &crate::Context,
    cache: &HybridSharedCacheTensorIds,
    hidden_carry: Option<crate::TensorId>,
) -> Result<Vec<(usize, usize)>> {
    let mut tensor_ids = BTreeSet::new();
    for ids in cache.recurrent.values() {
        tensor_ids.insert(ids.r_cache);
        tensor_ids.insert(ids.s_cache);
    }
    if let Some(carry) = hidden_carry {
        tensor_ids.insert(carry);
    }

    let mut ranges = Vec::with_capacity(tensor_ids.len());
    for tensor_id in tensor_ids {
        let tensor = ctx
            .tensor(tensor_id)
            .ok_or_else(|| LlamaError::format(format!("invalid cache tensor id {tensor_id}")))?;
        let offset = tensor.data_offset.ok_or_else(|| {
            LlamaError::format(format!("cache tensor {tensor_id} has no allocated data"))
        })?;
        ranges.push((offset, tensor.nbytes()));
    }
    ranges.sort_unstable();
    ranges.dedup();
    Ok(ranges)
}

/// A session's device bytes by purpose (`LlamaSession::memory`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionMemory {
    /// The whole arena: weights + main region.
    pub total: usize,
    /// Page-rounded mapped weight region, or the packed weight bytes for an owned arena.
    pub weights: usize,
    /// Attention K/V caches for every slot at the session's context.
    pub attention_kv: usize,
    /// Bytes per shared attention row, including the active MTP layer.
    pub attention_kv_per_token: usize,
    /// Eager causal-mask bytes per attention row at the loaded prompt batch capacity.
    pub mask_bytes_per_token: usize,
    /// Native context length declared in the GGUF.
    pub model_max_context: u32,
    /// Recurrent rows (including checkpoints), MTP carry and the restricted draft head.
    pub state: usize,
    /// Planned activations and scratch (the rest of the main region).
    pub activations: usize,
    /// Persistent backend runtime scratch outside the ggml arena.
    pub runtime_scratch: usize,
}

/// Pre-load arena sizing from the GGUF header and optional draft vocabulary sidecar.
/// The native window sets the carry and prompt batch capacities. Shorter sessions
/// can use fewer state and mask bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionMemoryPlan {
    pub model_max_context: u32,
    pub weights: usize,
    /// Recurrent rows, MTP carry and the restricted draft head.
    pub state: usize,
    /// Configured activation budget before the eager causal masks.
    pub activations_base: usize,
    /// Persistent backend runtime scratch outside the ggml arena.
    pub runtime_scratch: usize,
    /// KV bytes per shared attention row across all active layers.
    pub attention_kv_per_token: usize,
    /// Causal-mask bytes per shared attention row at native prompt batch capacity.
    pub mask_bytes_per_token: usize,
    pub lanes: u32,
}

/// A rewind point of a [`LlamaSession`]; see [`LlamaSession::save_state`].
#[derive(Clone)]
pub struct LlamaSessionState {
    nemo: Option<NemoChonkState>,
    kv: KvIdentity,
    token_ids: Vec<i32>,
    rope_pos_next: i64,
    last_run: Option<HybridDecodeRun>,
    state_row: i32,
    mtp_filled: usize,
    has_mtp: bool,
    /// `(context offset, bytes)` of every saved device state range.
    ranges: Vec<(usize, Vec<u8>)>,
}

impl LlamaSessionState {
    pub fn token_ids(&self) -> &[i32] {
        &self.token_ids
    }

    pub fn token_count(&self) -> usize {
        self.token_ids.len()
    }

    /// Device state bytes the snapshot holds (what a restore uploads).
    pub fn state_bytes(&self) -> usize {
        if let Some(state) = &self.nemo { return state.state_bytes(); }
        self.ranges.iter().map(|(_, bytes)| bytes.len()).sum()
    }
}

enum SessionEngine {
    Hybrid(Box<HybridSession>),
    NemoChonk(Box<NemoChonkRuntime>),
}

struct HybridSession {
    plan: ModelExecutionPlan,
    spec: HybridDecodeSpec,
    spec_embeddings: HybridDecodeSpec,
    context_extra_bytes: usize,
    weights: LoadedGgufWeights,
    graphs: SessionGraphSet,
}

impl HybridSession {
    /// Rows of the attention caches, which all have the same number.
    fn attention_rows(&self) -> Option<usize> {
        let ids = self.graphs.shared_cache.attention.values().next()?;
        usize::try_from(self.weights.ctx.tensor(ids.k_cache)?.ne[1]).ok()
    }

    /// Byte ranges of `rows` in every attention cache of one network.
    fn kv_byte_ranges(&self, draft: bool, rows: &[Range<usize>]) -> Result<Vec<(usize, usize)>> {
        let mut ranges = Vec::new();
        if rows.is_empty() {
            return Ok(ranges);
        }
        let is_main = |layer: u32| self.spec.layers.iter().any(|l| {
            matches!(l, HybridLayerSpec::Attention { layer_index, .. } if *layer_index == layer)
        });
        for (&layer, ids) in &self.graphs.shared_cache.attention {
            if is_main(layer) == draft {
                continue;
            }
            for tensor in [ids.k_cache, ids.v_cache] {
                for rows in rows {
                    ranges.push(state_row_range(&self.weights.ctx, tensor, rows.start, rows.len())?);
                }
            }
        }
        // Layers may share one cache.
        ranges.sort_unstable();
        ranges.dedup();
        Ok(ranges)
    }

    /// Run a compiled graph after zeroing the stale rows of its key window.
    /// Every graph runs through here, so none can read what a reset left.
    fn run_graph<R>(
        &mut self,
        params: SessionGraphParams,
        layout: &HybridDecodeBatchLayout,
        run: impl FnOnce(&mut CompiledHybridDecode) -> Result<R>,
    ) -> Result<R> {
        let draft = params.kind == SessionGraphKind::MtpDraft;
        let writes = layout.attention_write_indices.as_slice();
        if let Some(rows) = self.attention_rows().filter(|&rows| !writes_fit(writes, rows)) {
            return Err(LlamaError::format(format!(
                "attention write rows {writes:?} are outside the {rows}-row cache"
            )));
        }
        let window = params.attention_key_base..params.attention_key_base + params.attention_key_count;
        let stale = self.graphs.kv_rows[draft as usize].stale_before_run(window, writes);
        if !stale.is_empty() {
            let ranges = self.kv_byte_ranges(draft, &stale)?;
            self.graphs.shared_runtime.clear_state_ranges(
                &mut self.weights.ctx,
                &self.graphs.shared_buffers,
                &ranges,
            )?;
            for rows in stale {
                self.graphs.kv_rows[draft as usize].zeroed(rows);
            }
        }
        self.graphs.kv_rows[draft as usize].begin_writes(writes);
        let compiled = self
            .graphs
            .graph_for_mut(params)
            .ok_or_else(|| LlamaError::format("compiled graph params were not cached"))?;
        let out = run(compiled)?;
        self.graphs.kv_rows[draft as usize].end_writes(writes);
        Ok(out)
    }

    /// The stale byte ranges inside attention rows `rows`.
    fn stale_kv_bytes(&self, rows: Range<usize>) -> Result<Vec<(usize, usize)>> {
        let mut ranges = Vec::new();
        for draft in [false, true] {
            let stale: Vec<_> = self.graphs.kv_rows[draft as usize].stale_in(rows.clone()).collect();
            ranges.extend(self.kv_byte_ranges(draft, &stale)?);
        }
        Ok(ranges)
    }

    /// Read device state, with the `stale` ranges as the zeros they stand for.
    fn read_state(&self, offset: usize, len: usize, stale: &[(usize, usize)]) -> Result<Vec<u8>> {
        let mut bytes = self
            .graphs
            .shared_runtime
            .read_state_range(&self.graphs.shared_buffers, offset, len)?;
        for &(start, stale_len) in stale {
            let (from, to) = (start.max(offset), (start + stale_len).min(offset + len));
            if from < to {
                bytes[from - offset..to - offset].fill(0);
            }
        }
        Ok(bytes)
    }
}

impl SessionEngine {
    fn hybrid_mut(&mut self) -> Result<&mut HybridSession> {
        match self {
            Self::Hybrid(h) => Ok(h),
            Self::NemoChonk(_) => Err(LlamaError::unsupported("operation requires a hybrid decode graph")),
        }
    }
}

pub struct LlamaSession {
    model: LlamaModel,
    vocab: Arc<LlamaVocab>,
    pub(crate) audio: Option<Box<AudioPrefill>>,
    engine: SessionEngine,
    /// Main network with per-token recurrent checkpoints (speculative verify).
    spec_verify: Option<HybridDecodeSpec>,
    /// The MTP draft head.
    spec_mtp: Option<HybridDecodeSpec>,
    mtp: Option<MtpRuntime>,
    /// Exclusive rollback recurrent rows available to the session-native solo
    /// speculative path. Rotated in O(1) with `mtp.state_row` on every commit
    /// so solo verify never overwrites its own resume row or any parked slot's
    /// live row.
    solo_checkpoint_rows: Vec<usize>,
    /// Present when the draft head's rows were restricted to a sidecar
    /// vocabulary; maps the head's dense output index back to a token id.
    draft_vocab: Option<DraftVocab>,
    config: LlamaSessionConfig,
    max_context: usize,
    /// Rows in the shared attention arena: `max_sequences * max_context`.
    /// Equals `max_context` for a single-slot session, which is every session
    /// that exists today.
    attention_arena_rows: usize,
    token_ids: Vec<i32>,
    /// Next M-RoPE position. Tracks token count for pure text; falls behind it
    /// after an image span, whose n_pos is max(tokens_w, tokens_h) rather than
    /// its token count.
    rope_pos_next: i64,
    last_run: Option<HybridDecodeRun>,
}

impl LlamaModel {
    /// Size a session without mapping weights or allocating device memory.
    /// The plan uses the model's native context regardless of `config.max_context`.
    pub fn plan_session_memory(&self, config: LlamaSessionConfig) -> Result<SessionMemoryPlan> {
        let config = config.resolve_kv(self)?;
        if config.max_sequences == 0 {
            return Err(LlamaError::format("session max_sequences must be at least 1"));
        }
        if self.nemochonk.is_some() {
            return NemoChonkRuntime::plan_memory(self, config.max_sequences as usize);
        }
        let mut owned_model;
        let model = if self.ple_in_vram() != config.ple_in_vram {
            owned_model = self.clone();
            owned_model.set_ple_in_vram(config.ple_in_vram);
            &owned_model
        } else {
            self
        };
        let load_mtp = config.spec_draft_max > 0 && model.has_mtp_block();
        let model_max_context = model.context_length()?;
        let tensors = model.model_tensors(load_mtp)?;
        let plan = model.execution_plan_with_tensors(&tensors)?;
        model.validate_plan_layout(&plan)?;
        let host_mmap_bytes = plan.full_weights.host_mmap_bytes()?;
        let weights = if host_mmap_bytes > 0 {
            plan.full_weights.total_bytes
        } else if model.gguf.shards.len() > 1 {
            let page_size = crate::MappedRegion::page_size();
            let mapped_sum: usize = model
                .gguf
                .shards
                .iter()
                .map(|shard| planned_weight_bytes(shard.file_size, page_size, 0))
                .fold(0usize, |acc, v| acc.saturating_add(v));
            mapped_sum.max(plan.full_weights.total_bytes)
        } else {
            planned_weight_bytes(
                model.gguf.file_size,
                crate::MappedRegion::page_size(),
                plan.full_weights.total_bytes,
            )
        };
        let spec = model.hybrid_decode_spec_with_tensors(
            &tensors,
            GRAPH_KEY_BUCKET as u32, 1,
            config.attention_k_type, config.attention_v_type,
            config.recurrent_r_type, config.recurrent_s_type,
        )?;
        let (spec_mtp, head_bytes) = if load_mtp {
            let head = restricted_draft_head_bytes(&model.gguf.path, &plan)?;
            let mtp = model.mtp_decode_spec_with_tensors(
                &tensors,
                GRAPH_KEY_BUCKET as u32, 1,
                config.attention_k_type, config.attention_v_type, head.is_some(),
            )?;
            (mtp, head.unwrap_or(0))
        } else {
            (None, 0)
        };
        let recurrent_per_row = match &plan.hybrid_cache {
            Some(template) => recurrent_bytes_per_row(template, config)?,
            None => {
                // Only an attention-only session can load without a cache template.
                attention_cache_bytes_from_spec(&spec, spec_mtp.as_ref())?;
                0
            }
        };
        let mut memory = plan_from_parts(
            config, model_max_context, weights, recurrent_per_row, &spec, spec_mtp.as_ref(),
            head_bytes, ExecBackendKind::resolve_env()?, &plan.full_weights.tensors,
        )?;
        let capacity = prompt_batch_capacity(config.prefill_batch_size, model_max_context as usize);
        if let Some(shape) = AudioShape::from_model(model, capacity).filter(|_| spec_mtp.is_none()) {
            memory.state = memory.state.checked_add(shape.bytes()?)
                .ok_or_else(|| LlamaError::format("audio hidden state size overflows"))?;
        }
        Ok(memory)
    }
}

impl LlamaSession {
    /// Read the GGUF header and size a session before loading any weights.
    pub fn plan_memory(path: impl AsRef<Path>, config: LlamaSessionConfig) -> Result<SessionMemoryPlan> {
        LlamaModel::load(path)?.plan_session_memory(config)
    }

    pub fn load(path: impl AsRef<Path>, config: LlamaSessionConfig) -> Result<Self> {
        Self::load_with_progress(path, config, &mut |_, _| {})
    }

    pub fn load_with_progress(
        path: impl AsRef<Path>,
        config: LlamaSessionConfig,
        progress: &mut dyn FnMut(&str, f64),
    ) -> Result<Self> {
        // The load reports as a LADDER of named phases, not two labels with
        // minutes of silence between them. Every rung below is a phase that was
        // measured to take real time on a 27B/96GB box, and a rung that does
        // not move is the one to blame — which is the whole point of naming
        // them rather than emitting `mmap 13%` and going quiet for 20 seconds.
        progress("load llm parse", 0.110);
        let model = LlamaModel::load(path)?;
        Self::from_owned_model_with_progress(model, config, progress)
    }

    pub fn from_model(model: &LlamaModel, config: LlamaSessionConfig) -> Result<Self> {
        Self::from_owned_model(model.clone(), config)
    }

    pub fn model(&self) -> &LlamaModel {
        &self.model
    }

    pub fn shared_vocab(&self) -> Arc<LlamaVocab> {
        Arc::clone(&self.vocab)
    }

    pub fn vocab(&self) -> &LlamaVocab {
        &self.vocab
    }

    pub fn config(&self) -> &LlamaSessionConfig {
        &self.config
    }

    pub fn token_ids(&self) -> &[i32] {
        &self.token_ids
    }

    pub fn token_count(&self) -> usize {
        self.token_ids.len()
    }

    pub fn max_context(&self) -> usize {
        self.max_context
    }

    /// Bytes kept in host DDR5 RAM via `HostMmap` (e.g. Qwen4 PLE n-gram tables)
    /// and never uploaded to device VRAM.
    pub fn ple_host_mmap_bytes(&self) -> usize {
        match &self.engine {
            SessionEngine::Hybrid(h) => h.weights.ctx.host_mmap_total_bytes(),
            SessionEngine::NemoChonk(_) => 0,
        }
    }

    /// True when `--ple-vram` (`ple_in_vram: true`) placed PLE tables in device VRAM.
    pub fn ple_in_vram(&self) -> bool {
        self.model.ple_in_vram()
    }

    /// Loaded `.draftvocab` sidecar when speculative decoding uses a restricted draft head.
    pub fn draft_vocab(&self) -> Option<&DraftVocab> {
        self.draft_vocab.as_ref()
    }

    /// Speculative draft depth actually ACTIVE, which is 0 whenever the draft
    /// head did not load — `spec_draft_max` is only a request, and a gguf
    /// without a nextn block silently declines it.
    ///
    /// Exposed so a test can refuse to pass vacuously: a gate that thinks it
    /// exercised speculation, on a model that has none, certifies nothing.
    pub fn speculation_depth(&self) -> usize {
        self.mtp.map(|mtp| mtp.draft_max).unwrap_or(0)
    }

    /// Tokens that end a turn: this model's end-of-sequence and padding ids.
    ///
    /// Exposed because a scheduler that owns lanes has to know when a lane's
    /// turn is over, and it has no vocabulary of its own to ask. The
    /// single-stream loop consults [`Self::stop_reason_for`] internally; a
    /// caller driving decode itself must consult this.
    pub fn stop_tokens(&self) -> Vec<i32> {
        let mut tokens = Vec::with_capacity(2);
        if let Some(eos) = self.vocab.eos_token_id() {
            tokens.push(eos);
        }
        if let SessionEngine::NemoChonk(_) = self.engine {
            if let Some(eos) = self.vocab.token_id("</s>") {
                if !tokens.contains(&eos) { tokens.push(eos); }
            }
        }
        if let Some(pad) = self.vocab.padding_token_id() {
            if !tokens.contains(&pad) {
                tokens.push(pad);
            }
        }
        tokens.extend(self.gemma4_stop_tokens());
        tokens
    }

    /// Besides its end of turn, Gemma 4 stops where a tool has to answer.
    fn gemma4_stop_tokens(&self) -> impl Iterator<Item = i32> + '_ {
        let pieces: &[&str] = if self.model.gemma4.is_some() { &["<eos>", "<|tool_response>"] } else { &[] };
        pieces.iter().filter_map(|piece| self.vocab.token_id(piece))
    }

    /// Slots this session was built for. 1 for every single-stream session.
    pub fn slot_count(&self) -> usize {
        self.config.max_sequences as usize
    }

    /// True when the loaded model uses sparse MoE FFN layers.
    pub fn is_moe(&self) -> bool {
        let SessionEngine::Hybrid(h) = &self.engine else { return true };
        h.spec.layers.iter().any(|layer| {
            matches!(
                layer,
                HybridLayerSpec::Attention {
                    ffn: HybridLayerFfnSpec::Moe(_) | HybridLayerFfnSpec::DenseMoe(_),
                    ..
                } | HybridLayerSpec::Recurrent {
                    ffn: HybridLayerFfnSpec::Moe(_),
                    ..
                }
            )
        })
    }

    /// Rows allocated in the shared recurrent-state arena (`N_slots + 4` when
    /// speculating at `SOLO_DRAFT_MAX`, or `N_slots` without speculation).
    pub fn recurrent_arena_rows(&self) -> usize {
        pooled_state_arena_rows(self.slot_count(), self.speculation_depth())
    }

    /// Rows in the shared attention arena, `slot_count * max_context`.
    pub fn attention_arena_rows(&self) -> usize {
        self.attention_arena_rows
    }

    /// Bytes the attention K/V caches occupy for this session's geometry.
    ///
    /// Reported rather than estimated because per-token KV cost is a property
    /// of the model's attention shape — how many layers actually have
    /// attention, their head dims, the cache types — and a hybrid model's is
    /// nothing like a full-attention model's. Sizing a box from a guess is how
    /// a context knob turns into an out-of-memory at load, on the box, after a
    /// swap.
    pub fn attention_cache_bytes(&self) -> Result<usize> {
        match &self.engine {
            SessionEngine::Hybrid(h) => attention_cache_bytes_for_specs(&h.spec, self.spec_mtp.as_ref()),
            SessionEngine::NemoChonk(rt) => Ok(rt.memory()?.attention_kv),
        }
    }

    /// Bytes one more token of context costs, per lane.
    ///
    /// The number to multiply when answering "what would 128k cost?".
    pub fn attention_cache_bytes_per_token(&self) -> Result<usize> {
        Ok(self.attention_cache_bytes()? / self.attention_arena_rows.max(1))
    }

    /// Where this session's device bytes go, from its own arena accounting:
    /// the weights region, the attention K/V caches, the recurrent state
    /// (plus the draft head's checkpoint rows and hidden carry), and the
    /// activations the graph planner placed in the rest of the arena. What the
    /// hub reports and sizes the context from; nothing here is estimated.
    pub fn memory(&self) -> Result<SessionMemory> {
        let h = match &self.engine {
            SessionEngine::NemoChonk(rt) => return rt.memory(),
            SessionEngine::Hybrid(h) => h,
        };
        let total = h.weights.ctx.mem_size();
        let ro_split = h.weights.ctx.ro_split();
        let weights = if ro_split > 0 { ro_split } else { h.plan.full_weights.total_bytes };
        let attention_kv = self.attention_cache_bytes()?;
        // A reserve can grow on graph retries. Count the allocated state tensors
        // so scratch space stays in activations and every lane's rows are counted.
        let state = h.graphs.shared_cache.recurrent.values()
            .flat_map(|ids| [ids.r_cache, ids.s_cache])
            .chain(h.graphs.hidden_carry)
            .chain(h.weights.tensor_id(crate::qwen35_runtime::MTP_DRAFT_HEAD_TENSOR))
            .try_fold(0usize, |total, id| {
                let tensor = h.weights.ctx.tensor(id)
                    .ok_or_else(|| LlamaError::format(format!("invalid state tensor id {id}")))?;
                total.checked_add(tensor.nbytes())
                    .ok_or_else(|| LlamaError::format("session state size overflows"))
            })?;
        let activations = total.saturating_sub(weights + attention_kv + state);
        Ok(SessionMemory {
            total,
            weights,
            attention_kv,
            attention_kv_per_token: attention_kv / self.attention_arena_rows.max(1),
            mask_bytes_per_token: mask_bytes_per_token_for_spec(
                &h.spec, prompt_batch_capacity(self.config.prefill_batch_size, self.max_context),
            )?,
            model_max_context: self.model.context_length()?,
            state,
            activations,
            runtime_scratch: h.graphs.shared_runtime.runtime_scratch_bytes(
                &h.graphs.shared_buffers, h.graphs.planned_runtime_scratch,
            ),
        })
    }

    /// A slot table matching this session's cache geometry exactly.
    ///
    /// Built here rather than by the caller so the table's bases, pooled
    /// recurrent checkpoint bank (`N_slots + 4`), and model-appropriate column
    /// budget (`8` dense / `16` MoE) can never disagree with the allocated
    /// caches.
    pub fn new_slot_table(&self) -> Result<crate::slots::SlotTable> {
        let draft_max = self.mtp.map(|_| self.config.spec_draft_max).unwrap_or(0);
        let budget = if self.is_moe() {
            MOE_COLUMN_BUDGET
        } else {
            COLUMN_BUDGET
        };
        Ok(
            crate::slots::SlotTable::new_pooled(self.slot_count(), self.max_context, draft_max)?
                .with_column_budget(budget),
        )
    }

    /// Zero one slot's home recurrent row and hidden-carry block.
    ///
    /// Convenience wrapper over [`Self::clear_slot_state_row`] when a slot's
    /// live recurrent row equals its slot index (e.g. non-speculative sessions
    /// or freshly admitted slots).
    pub fn clear_slot_state(&mut self, lane: usize) -> Result<()> {
        self.clear_slot_state_row(lane, lane)
    }

    /// Zero a specific recurrent state row and `lane`'s hidden-carry block.
    ///
    /// Under the pooled checkpoint bank, each slot pins a single live
    /// recurrent row (which may have rotated onto any row in `0..recurrent_arena_rows`)
    /// rather than a static multi-row block. Clearing only `state_row` avoids
    /// touching any other slot's pinned state.
    pub fn clear_slot_state_row(&mut self, lane: usize, state_row: usize) -> Result<()> {
        if lane >= self.slot_count() {
            return Err(LlamaError::format(format!(
                "slot {lane} is outside the session's {} slots",
                self.slot_count()
            )));
        }
        let total_rows = self.recurrent_arena_rows();
        if state_row >= total_rows {
            return Err(LlamaError::format(format!(
                "recurrent state row {state_row} is outside the {total_rows}-row recurrent arena"
            )));
        }
        let h = match &mut self.engine {
            SessionEngine::NemoChonk(rt) => return rt.reset(lane),
            SessionEngine::Hybrid(h) => h,
        };
        let mut ranges = Vec::new();
        for ids in h.graphs.shared_cache.recurrent.values() {
            for tensor in [ids.r_cache, ids.s_cache] {
                ranges.push(state_row_range(&h.weights.ctx, tensor, state_row, 1)?);
            }
        }
        if let (Some(carry), Some(mtp)) = (h.graphs.hidden_carry, self.mtp) {
            // Ring, scratch row and the never-written zero row: a lane's whole
            // block, because the zero row is load-bearing precisely by being
            // zero and the previous occupant's scratch row is not this lane's.
            let block = mtp.carry_ring + 2;
            ranges.push(state_row_range(
                &h.weights.ctx,
                carry,
                lane * block,
                block,
            )?);
        }
        ranges.sort_unstable();
        ranges.dedup();
        h.graphs.shared_runtime.clear_state_ranges(
            &mut h.weights.ctx,
            &h.graphs.shared_buffers,
            &ranges,
        )
    }

    /// Prefill one slot's region with a chunk of tokens.
    ///
    /// A prefill chunk is ONE sequence, so this runs at `n_seqs == 1` — the
    /// slot only shows up as a nonzero `kv_base` on the cache writes and a
    /// nonzero lower bound on the mask. That means every slot's prefill uses
    /// the same compiled graphs as today's single-stream prefill, and works on
    /// Metal as well as CUDA.
    ///
    /// `start` is the within-slot position of the first token. Returns the
    /// logits of the chunk's last token.
    pub fn prefill_slot_chunk(
        &mut self,
        lane: usize,
        kv_base: usize,
        state_row: usize,
        start: usize,
        tokens: &[i32],
    ) -> Result<Vec<f32>> {
        // A pure-text lane ropes at its within-slot index, so this is the
        // no-override case and produces exactly the layout it always did.
        match self.prefill_slot_chunk_at_rope(lane, kv_base, state_row, start, start as i64, tokens) {
            // A chunk's graph grows with the context behind it (tokens x keys);
            // nothing ran yet: two smaller chunks fit where this one did not.
            Err(error) if tokens.len() > 1 && should_retry_graph_reserve(&error) => {
                let (head, tail) = tokens.split_at(tokens.len() / 2);
                self.prefill_slot_chunk(lane, kv_base, state_row, start, head)?;
                self.prefill_slot_chunk(lane, kv_base, state_row, start + head.len(), tail)
            }
            result => result,
        }
    }

    /// [`prefill_slot_chunk`](Self::prefill_slot_chunk) for a lane whose
    /// M-RoPE cursor has fallen behind its within-slot index.
    ///
    /// That happens exactly once a lane has ingested an image span: the page
    /// occupies thousands of cache rows but advances M-RoPE by only
    /// `max(tokens_w, tokens_h)`, so the prompt text that FOLLOWS the page
    /// must rope from the image's `pos0 + n_pos`, not from `start`. Roping it
    /// at `start` puts the instruction thousands of positions away from the
    /// page it is an instruction about, and the model answers about neither.
    ///
    /// `rope_start == start` is the text-only case and writes no override at
    /// all, so [`prefill_slot_chunk`](Self::prefill_slot_chunk) stays
    /// byte-identical by construction rather than by care.
    pub fn prefill_slot_chunk_at_rope(
        &mut self,
        lane: usize,
        kv_base: usize,
        state_row: usize,
        start: usize,
        rope_start: i64,
        tokens: &[i32],
    ) -> Result<Vec<f32>> {
        if tokens.is_empty() {
            return Err(LlamaError::format("a prefill chunk needs at least one token"));
        }
        if let SessionEngine::NemoChonk(rt) = &mut self.engine {
            if rt.position(lane)? != start || kv_base != lane * self.max_context || state_row != lane {
                return Err(LlamaError::format("invalid NemoChonk slot prefill layout"));
            }
            return rt.prefill(lane, tokens);
        }
        let batch = tokens.len();
        let rope_positions = if rope_start == start as i64 {
            None
        } else {
            let mut planes = vec![0i32; batch * MROPE_COMPONENTS];
            for i in 0..batch {
                let p = i32::try_from(rope_start + i as i64)
                    .map_err(|_| LlamaError::format("rope position does not fit in i32"))?;
                planes[i] = p;
                planes[batch + i] = p;
                planes[2 * batch + i] = p;
                // fourth component stays 0 (unused section)
            }
            Some(planes)
        };
        let positions: Vec<i32> = (start..start + batch)
            .map(|position| {
                i32::try_from(position)
                    .map_err(|_| LlamaError::format("slot position does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let write_indices: Vec<i32> = (start..start + batch)
            .map(|position| {
                i32::try_from(kv_base + position)
                    .map_err(|_| LlamaError::format("slot cache row does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let base = i32::try_from(kv_base)
            .map_err(|_| LlamaError::format("slot kv_base does not fit in i32"))?;
        // Slice strictly to this slot's own `(kv_offset, kv_len)` window,
        // bounded by `self.max_context` (never `0 .. kv_base + fill` and never
        // crossing into the neighbouring slot's KV region).
        let kv_window = prefill_kv_window(
            kv_base,
            start,
            batch,
            self.max_context,
            self.attention_arena_rows,
            GRAPH_KEY_BUCKET,
        )?;
        let attention_key_count = kv_window.bucketed_key_count;
        let mut graph_params = SessionGraphParams::greedy(batch, attention_key_count);
        graph_params.attention_key_base = kv_window.kv_offset;
        self.ensure_compiled_graph(graph_params)?;
        let state_row_i32 = i32::try_from(state_row)
            .map_err(|_| LlamaError::format("slot state row does not fit in i32"))?;
        let dump_row = self
            .mtp
            .map(|mtp| self.carry_dump_row(&mtp, lane))
            .unwrap_or(0);
        let run = {
            let h = self.engine.hybrid_mut()?;
            let compiled = h
                .graphs
                .graph_for_mut(graph_params)
                .ok_or_else(|| LlamaError::format("compiled prefill graph was not cached"))?;
            let output_ids = [i32::try_from(batch - 1)
                .map_err(|_| LlamaError::format("slot output id does not fit in i32"))?];
            let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                &positions,
                attention_key_count,
                &output_ids,
            )?;
            layout.attention_write_indices = write_indices;
            // No lower bounds, at ANY base. The window starts at this slot's
            // first row, so there is nothing below it to exclude — the mask is
            // the ordinary causal one and every slot takes the mask builder's
            // single-sequence path, which is what makes slot k byte-identical
            // to slot 0 rather than merely equivalent to it.
            let _ = base;
            layout.attention_key_base = kv_window.kv_offset;
            layout.recurrent_state_rows = vec![state_row_i32];
            if compiled.decode().input_recurrent_state_rows.is_none() {
                layout.recurrent_state_rows.clear();
            }
            // With a draft head loaded the graph obliges every column to write
            // a hidden-carry row. This lane is not speculating, so it dumps
            // into its OWN block's scratch row: nothing reads it while the
            // lane is not drafting, and it cannot alias another lane's ring.
            if compiled.decode().input_hidden_write_rows.is_some() {
                layout.hidden_write_rows = vec![dump_row; batch];
            }
            layout.rope_positions = rope_positions;
            h.run_graph(graph_params, &layout, |compiled| {
                compiled.execute_logits_only_with_layout(LogitsProbeInput::TokenIds(tokens), &layout)
            })?
        };
        let mut rows = split_run_logits(run, 1)?;
        rows.pop()
            .ok_or_else(|| LlamaError::format("prefill chunk produced no logits"))
    }

    pub(crate) fn prefill_audio_batch(
        &mut self,
        kv_base: usize,
        state_row: usize,
        start: usize,
        tokens: &[i32],
        audio: &mut &[f32],
        last_hidden: Option<&mut [f32]>,
    ) -> Result<Vec<f32>> {
        let batch = tokens.len();
        let window = prefill_kv_window(
            kv_base, start, batch, self.max_context, self.attention_arena_rows, GRAPH_KEY_BUCKET,
        )?;
        let tap = last_hidden.is_some();
        let mut params = SessionGraphParams::greedy_embeddings(batch, window.bucketed_key_count);
        params.kind = SessionGraphKind::MainEmbeddings { tap };
        params.attention_key_base = window.kv_offset;
        self.ensure_compiled_graph(params)?;
        let h = self.engine.hybrid_mut()?;
        let staged = self.audio.as_mut().ok_or_else(|| LlamaError::format("missing audio prefill spec"))?;
        staged.stage(&h.weights, &h.spec.input, window, state_row, tokens, audio, tap)?;
        let input = LogitsProbeInput::EmbeddingsF32 { data: &staged.rows, n_tokens: batch };
        let run = h.run_graph(params, &staged.layout, |compiled| {
            compiled.execute_logits_only_with_layout(input, &staged.layout)
        })?;
        if let Some(dst) = last_hidden {
            let carry = h.graphs.hidden_carry.ok_or_else(|| LlamaError::format("missing audio hidden carry"))?;
            let (offset, len) = state_row_range(&h.weights.ctx, carry, batch - 1, 1)?;
            let bytes = h.read_state(offset, len, &[])?;
            if bytes.len() != std::mem::size_of_val(dst) {
                return Err(LlamaError::format("audio hidden carry row width mismatch"));
            }
            for (value, word) in dst.iter_mut().zip(bytes.chunks_exact(4)) {
                *value = f32::from_le_bytes(word.try_into().unwrap());
            }
        }
        Ok(run.logits)
    }

    /// Prefill one slot's region with an image span, from precomputed tower
    /// embeddings rather than token ids.
    ///
    /// The lane counterpart of
    /// [`append_image_embeddings`](Self::append_image_embeddings), and the
    /// piece that lets several PAGES be resident in one session at once
    /// instead of one page at a time. Two things differ from the token
    /// prefill, and both were already carried by the layout:
    ///
    /// * the input is `EmbeddingsF32` against the embeddings graph, which is
    ///   the same network with a different input node over the same shared
    ///   caches — so an embedding chunk and a token chunk can address the same
    ///   slot back to back;
    /// * the M-RoPE positions are the image grid's, not the linear index:
    ///   token `(y, x)` of the page ropes at `[pos0, pos0 + y, pos0 + x, 0]`,
    ///   and the whole grid costs `max(tokens_w, tokens_h)` positions rather
    ///   than `tokens_w * tokens_h`.
    ///
    /// `start` is the within-slot position of the span's first token and
    /// `rope_pos0` the lane's M-RoPE cursor — for a page that follows a text
    /// prefix those are both `prefix.len()`, and they part company from here
    /// on. The caller advances its own bookkeeping by `tokens_w * tokens_h`
    /// rows and `max(tokens_w, tokens_h)` positions;
    /// [`SlotTable::advance_image_span`](crate::slots::SlotTable::advance_image_span)
    /// does exactly that.
    ///
    /// Returns the logits of the span's last token.
    pub fn prefill_slot_image_embeddings(
        &mut self,
        lane: usize,
        kv_base: usize,
        state_row: usize,
        start: usize,
        rope_pos0: i64,
        embeddings: &[f32],
        tokens_w: usize,
        tokens_h: usize,
    ) -> Result<Vec<f32>> {
        let n_tokens = tokens_w * tokens_h;
        if n_tokens == 0 {
            return Err(LlamaError::format("an image span needs at least one token"));
        }
        if self.model.gemma4.is_some() {
            // The slot table advances a picture along two axes; Gemma 4 has one.
            return Err(LlamaError::unsupported("gemma4 image spans in a multi-slot session"));
        }
        let hidden = usize::try_from(self.model.embedding_length()?)
            .map_err(|_| LlamaError::format("embedding length does not fit in usize"))?;
        if embeddings.len() != n_tokens * hidden {
            return Err(LlamaError::format(format!(
                "image embeddings length {} does not match {}x{} tokens x {} hidden",
                embeddings.len(),
                tokens_w,
                tokens_h,
                hidden
            )));
        }
        let state_row_i32 = i32::try_from(state_row)
            .map_err(|_| LlamaError::format("slot state row does not fit in i32"))?;
        let dump_row = self
            .mtp
            .map(|mtp| self.carry_dump_row(&mtp, lane))
            .unwrap_or(0);

        let prefill_batch_size = self.config.prefill_batch_size.max(1);
        let mut offset = 0usize;
        let mut last: Option<Vec<f32>> = None;
        while offset < n_tokens {
            let batch = (n_tokens - offset).min(prefill_batch_size);
            let chunk_start = start + offset;
            let positions: Vec<i32> = (chunk_start..chunk_start + batch)
                .map(|position| {
                    i32::try_from(position)
                        .map_err(|_| LlamaError::format("slot position does not fit in i32"))
                })
                .collect::<Result<Vec<_>>>()?;
            let write_indices: Vec<i32> = (chunk_start..chunk_start + batch)
                .map(|position| {
                    i32::try_from(kv_base + position)
                        .map_err(|_| LlamaError::format("slot cache row does not fit in i32"))
                })
                .collect::<Result<Vec<_>>>()?;

            // The same planes the single-stream span writes, from the same
            // helper, so a lane cannot rope a page differently from the way
            // the reference path ropes it.
            let planes = Self::image_rope_planes(rope_pos0, offset, batch, tokens_w)?;

            // Windowed strictly on this slot's own `(kv_offset, kv_len)` range,
            // bounded by `self.max_context` so an image span can never bleed
            // past the slot boundary into a neighbour.
            let kv_window = prefill_kv_window(
                kv_base,
                chunk_start,
                batch,
                self.max_context,
                self.attention_arena_rows,
                GRAPH_KEY_BUCKET,
            )?;
            let window = kv_window.bucketed_key_count;
            let mut graph_params = SessionGraphParams::greedy_embeddings(batch, window);
            graph_params.attention_key_base = kv_window.kv_offset;
            self.ensure_compiled_graph(graph_params)?;

            let run = {
                let h = self.engine.hybrid_mut()?;
                let compiled = h
                    .graphs
                    .graph_for_mut(graph_params)
                    .ok_or_else(|| LlamaError::format("compiled embedding graph was not cached"))?;
                let output_ids = [i32::try_from(batch - 1)
                    .map_err(|_| LlamaError::format("slot output id does not fit in i32"))?];
                let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                    &positions,
                    window,
                    &output_ids,
                )?;
                layout.attention_write_indices = write_indices;
                layout.attention_key_base = kv_window.kv_offset;
                layout.rope_positions = Some(planes);
                layout.recurrent_state_rows = vec![state_row_i32];
                if compiled.decode().input_recurrent_state_rows.is_none() {
                    layout.recurrent_state_rows.clear();
                }
                if compiled.decode().input_hidden_write_rows.is_some() {
                    layout.hidden_write_rows = vec![dump_row; batch];
                }
                h.run_graph(graph_params, &layout, |compiled| compiled.execute_logits_only_with_layout(
                    LogitsProbeInput::EmbeddingsF32 {
                        data: &embeddings[offset * hidden..(offset + batch) * hidden],
                        n_tokens: batch,
                    },
                    &layout,
                ))?
            };
            let mut rows = split_run_logits(run, 1)?;
            last = rows.pop();
            offset += batch;
        }
        last.ok_or_else(|| LlamaError::format("image span produced no logits"))
    }

    /// Run one multi-slot decode step: one token per active slot, one logit row
    /// per active slot, in plan order.
    ///
    /// `tokens[i]` is the token slot `plan.slots[i]` decodes. The caller owns
    /// sampling (one `LlamaSamplerState` per slot) and tells the slot table
    /// what was produced.
    pub fn step_slots(
        &mut self,
        plan: &crate::slots::StepPlan,
        tokens: &[i32],
    ) -> Result<Vec<Vec<f32>>> {
        let run = self.slots_step(plan, tokens, None)?.into_run()?;
        split_run_logits(run, plan.slots.len())
    }

    /// [`Self::step_slots`] with each slot's row handed back as `readout`
    /// asks: weighed for a sampled lane, raw for a greedy one.
    pub(crate) fn step_slots_rows(
        &mut self,
        plan: &crate::slots::StepPlan,
        tokens: &[i32],
        readout: &[RowReadout],
    ) -> Result<Vec<RowOut>> {
        if readout.len() != plan.slots.len() {
            return Err(LlamaError::format(format!(
                "step plan has {} slots but {} row readouts",
                plan.slots.len(),
                readout.len()
            )));
        }
        let rows = self.slots_step(plan, tokens, Some(readout))?.into_rows()?;
        self.count_weighed(&rows);
        Ok(rows)
    }

    fn slots_step(
        &mut self,
        plan: &crate::slots::StepPlan,
        tokens: &[i32],
        readout: Option<&[RowReadout]>,
    ) -> Result<Forward> {
        if plan.slots.is_empty() {
            return Err(LlamaError::format("a decode step needs at least one slot"));
        }
        let width = plan.slots.len();
        if tokens.len() != width {
            return Err(LlamaError::format(format!(
                "step plan has {} slots but {} tokens were supplied",
                width,
                tokens.len()
            )));
        }
        if width > self.slot_count() {
            return Err(LlamaError::format(format!(
                "step plan has {} slots but the session was built for {}",
                width,
                self.slot_count()
            )));
        }
        if let SessionEngine::NemoChonk(rt) = &mut self.engine {
            let mut seen = BTreeSet::new();
            for (step, &token) in plan.slots.iter().zip(tokens) {
                if !seen.insert(step.slot) || rt.position(step.slot)? != step.position
                    || token as usize >= rt.config().vocab_size
                    || step.position >= self.max_context || step.state_row != step.slot
                    || step.write_row != step.slot * self.max_context + step.position
                {
                    return Err(LlamaError::format("invalid NemoChonk slot decode layout"));
                }
            }
            let mut rows = Vec::with_capacity(width);
            let mut logits = Vec::new();
            for (i, (step, &token)) in plan.slots.iter().zip(tokens).enumerate() {
                let row = rt.decode(step.slot, token as u32)?;
                match readout.map(|r| &r[i]) {
                    Some(RowReadout::Weights(spec)) => {
                        rows.push(RowOut::Weights(mistral_weights(&row, spec)?));
                    }
                    Some(RowReadout::Logits) => rows.push(RowOut::Logits(row)),
                    None => logits.extend(row),
                }
            }
            return Ok(if readout.is_some() { Forward::Rows(rows) } else {
                Forward::Run(nemo_run(rt, logits, width))
            });
        }
        let layout = plan.to_batch_layout()?;
        // Bucketed exactly as the single-stream path buckets, but against the
        // ARENA rather than one slot's context, because the key span is an
        // absolute row count across slots.
        let attention_key_count = layout
            .attention_key_count
            .next_multiple_of(GRAPH_KEY_BUCKET)
            .min(self.attention_arena_rows);
        let graph_params = SessionGraphParams::batched(width, attention_key_count);
        self.ensure_compiled_graph(graph_params)?;
        let mut layout = layout;
        layout.attention_key_count = attention_key_count;
        // Same obligation as prefill: with a draft head loaded every column
        // must write a hidden row. Phase 1 does not speculate inside a batch,
        // so each lane dumps into its own block and no ring is touched.
        let dump_rows: Vec<i32> = match self.mtp {
            Some(mtp) => plan
                .slots
                .iter()
                .map(|step| self.carry_dump_row(&mtp, step.slot))
                .collect(),
            None => Vec::new(),
        };
        let on_host = self.config.weigh_on_host;
        let h = self.engine.hybrid_mut()?;
        let compiled = h
            .graphs
            .graph_for_mut(graph_params)
            .ok_or_else(|| LlamaError::format("compiled batched graph was not cached"))?;
        if compiled.decode().input_hidden_write_rows.is_some() {
            layout.hidden_write_rows = dump_rows;
        }
        let input = LogitsProbeInput::TokenIds(tokens);
        Ok(match readout {
            None => Forward::Run(h.run_graph(graph_params, &layout, |compiled| {
                compiled.execute_logits_only_with_layout(input, &layout)
            })?),
            Some(readout) => {
                Forward::Rows(h.run_graph(graph_params, &layout, |compiled| {
                    compiled.execute_rows_with_layout(input, &layout, readout, on_host)
                })?)
            }
        })
    }

    pub fn remaining_context(&self) -> usize {
        self.max_context.saturating_sub(self.token_ids.len())
    }

    pub fn last_run(&self) -> Option<&HybridDecodeRun> {
        self.last_run.as_ref()
    }

    pub fn last_logits(&self) -> Option<&[f32]> {
        self.last_run.as_ref().map(|run| run.logits.as_slice())
    }

    /// Forget everything, as if the session were new.
    ///
    /// Zeroes the recurrent state only; the attention caches, which can be
    /// tens of gigabytes, are marked stale and zeroed where a graph reads them.
    pub fn reset(&mut self) -> Result<()> {
        match &mut self.engine {
            SessionEngine::NemoChonk(rt) => {
                for lane in 0..self.config.max_sequences as usize { rt.reset(lane)?; }
            }
            SessionEngine::Hybrid(h) => {
                let ranges = recurrent_state_ranges(
                    &h.weights.ctx,
                    &h.graphs.shared_cache,
                    h.graphs.hidden_carry,
                )?;
                h.graphs.shared_runtime.clear_state_ranges(
                    &mut h.weights.ctx,
                    &h.graphs.shared_buffers,
                    &ranges,
                )?;
                h.graphs.kv_rows.iter_mut().for_each(KvRows::reset);
            }
        }
        self.token_ids.clear();
        self.rope_pos_next = 0;
        self.last_run = None;
        let slots = self.slot_count();
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.state_row = 0;
            mtp.mtp_filled = 0;
            self.solo_checkpoint_rows =
                default_solo_checkpoint_rows(slots, mtp.draft_max);
        }
        Ok(())
    }

    /// Snapshot the single-stream state after the tokens appended so far, so
    /// [`restore_state`](Self::restore_state) can rewind to exactly this point
    /// later. The use is a long fixed prompt prefix (a system message) shared
    /// by many fresh requests: append the prefix once, save, then per request
    /// restore and append only the request's own tokens.
    ///
    /// The snapshot holds everything the next step reads: the attention KV
    /// rows `0..n` of every attention cache (the draft head's included), the
    /// live recurrent row of every recurrent cache (conv and delta state), the
    /// draft head's hidden-carry block when speculating, and the host-side
    /// bookkeeping (tokens, rope position, last logits, live checkpoint row,
    /// draft-head fill). Saving the KV rows rather than trusting them to stay
    /// in place makes the snapshot self-contained: it survives a `reset()` or
    /// a different conversation in between, and several snapshots can be
    /// restored in any order.
    ///
    /// Single-stream only: the slot/lane APIs keep their own state and are
    /// not covered. A snapshot belongs to the session that took it.
    pub fn save_state(&self) -> Result<LlamaSessionState> {
        let h = match &self.engine {
            SessionEngine::NemoChonk(rt) => return Ok(LlamaSessionState {
                nemo: Some(rt.save_state(0)?), kv: KvIdentity::default(),
                token_ids: self.token_ids.clone(), rope_pos_next: self.rope_pos_next,
                last_run: self.last_run.clone(), state_row: 0, mtp_filled: 0,
                has_mtp: false, ranges: Vec::new(),
            }),
            SessionEngine::Hybrid(h) => h,
        };
        let n = self.token_ids.len();
        let state_row = self.live_state_row();
        let row = usize::try_from(state_row)
            .map_err(|_| LlamaError::format("negative live recurrent row"))?;
        let ctx = &h.weights.ctx;
        let mut ranges = Vec::new();
        if n > 0 {
            for ids in h.graphs.shared_cache.attention.values() {
                for tensor in [ids.k_cache, ids.v_cache] {
                    ranges.push(state_row_range(ctx, tensor, 0, n)?);
                }
            }
        }
        for ids in h.graphs.shared_cache.recurrent.values() {
            for tensor in [ids.r_cache, ids.s_cache] {
                ranges.push(state_row_range(ctx, tensor, row, 1)?);
            }
        }
        if let (Some(carry), Some(mtp)) = (h.graphs.hidden_carry, self.mtp) {
            // Lane 0's whole block: the catch-up after a restore reads ring
            // rows of positions the draft head has not consumed yet.
            ranges.push(state_row_range(ctx, carry, 0, mtp.carry_ring + 2)?);
        }
        ranges.sort_unstable();
        ranges.dedup();
        let stale = h.stale_kv_bytes(0..n)?;
        let mut saved = Vec::with_capacity(ranges.len());
        for (offset, len) in ranges {
            if len == 0 {
                continue;
            }
            saved.push((offset, h.read_state(offset, len, &stale)?));
        }
        Ok(LlamaSessionState {
            nemo: None,
            kv: h.graphs.kv,
            token_ids: self.token_ids.clone(),
            rope_pos_next: self.rope_pos_next,
            last_run: self.last_run.clone(),
            state_row,
            mtp_filled: self.mtp.map(|mtp| mtp.mtp_filled).unwrap_or(0),
            has_mtp: self.mtp.is_some(),
            ranges: saved,
        })
    }

    /// Rewind the session to a snapshot taken by [`save_state`](Self::save_state).
    ///
    /// Afterwards the session is exactly where it was when the snapshot was
    /// taken: the next append or generation step computes what it would
    /// have computed then.
    pub fn restore_state(&mut self, state: &LlamaSessionState) -> Result<()> {
        if state.token_ids.len() > self.max_context {
            return Err(LlamaError::format(format!(
                "snapshot holds {} tokens, session max_context is {}",
                state.token_ids.len(),
                self.max_context
            )));
        }
        let h = match (&mut self.engine, &state.nemo) {
            (SessionEngine::NemoChonk(rt), Some(snapshot)) => {
                rt.restore_state(0, snapshot)?;
                self.token_ids.clone_from(&state.token_ids);
                self.rope_pos_next = state.rope_pos_next;
                self.last_run.clone_from(&state.last_run);
                return Ok(());
            }
            (SessionEngine::Hybrid(h), None) => h,
            _ => return Err(LlamaError::format("snapshot engine mismatch")),
        };
        if state.kv != h.graphs.kv {
            return Err(LlamaError::format("snapshot KV precision mismatch"));
        }
        if state.has_mtp != self.mtp.is_some() {
            return Err(LlamaError::format(
                "snapshot was taken by a session with a different speculative setup",
            ));
        }
        let rows = 0..state.token_ids.len();
        h.graphs.kv_rows.iter_mut().for_each(|kv| kv.begin_write(rows.clone()));
        for (offset, bytes) in &state.ranges {
            h.graphs.shared_runtime.write_state_range(
                &mut h.weights.ctx,
                &h.graphs.shared_buffers,
                *offset,
                bytes,
            )?;
        }
        h.graphs.kv_rows.iter_mut().for_each(|kv| kv.end_write(rows.clone()));
        self.token_ids.clear();
        self.token_ids.extend_from_slice(&state.token_ids);
        self.rope_pos_next = state.rope_pos_next;
        self.last_run = state.last_run.clone();
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.state_row = state.state_row;
            mtp.mtp_filled = state.mtp_filled;
        }
        Ok(())
    }

    /// Capture a hybrid [`SharedPrefixSnapshot`] for O(1) prefix restore across
    /// swarm worker slots.
    ///
    /// * **Recurrent Gated DeltaNet state:** snapshots the single post-prefix
    ///   row `state_row` per recurrent layer (row-independent, so it can be
    ///   restored into any destination slot's `live_state_row`).
    /// * **Attention KV:** records the read-only shared slice `[kv_offset .. kv_offset + kv_len)`.
    ///   When `include_attention_kv` is `false`, zero attention KV bytes are
    ///   copied (zero-copy shared-KV mode for prefix-aware attention kernels).
    ///   When `true`, also snapshots the per-layer KV slice so single-span
    ///   attention slots can materialise `[kv_offset .. kv_offset + kv_len)`
    ///   into their own `dest_kv_base`.
    #[allow(clippy::too_many_arguments)]
    pub fn capture_shared_prefix(
        &self,
        prefix_id: impl Into<String>,
        kv_offset: usize,
        kv_len: usize,
        state_row: usize,
        token_ids: Vec<i32>,
        rope_pos_next: i64,
        include_attention_kv: bool,
    ) -> Result<SharedPrefixSnapshot> {
        if kv_len == 0 || kv_len != token_ids.len() {
            return Err(LlamaError::format(format!(
                "shared prefix kv_len {kv_len} does not match {} tokens",
                token_ids.len()
            )));
        }
        let kv_end = kv_offset.checked_add(kv_len).ok_or_else(|| {
            LlamaError::format("shared prefix KV range overflows")
        })?;
        if kv_end > self.attention_arena_rows {
            return Err(LlamaError::format(format!(
                "shared prefix KV slice [{kv_offset}..{kv_end}) exceeds {}-row attention arena",
                self.attention_arena_rows
            )));
        }
        let total_recurrent_rows = self.recurrent_arena_rows();
        if state_row >= total_recurrent_rows {
            return Err(LlamaError::format(format!(
                "shared prefix state_row {state_row} exceeds {total_recurrent_rows}-row recurrent arena"
            )));
        }
        let h = match &self.engine {
            SessionEngine::NemoChonk(rt) => {
                if kv_offset != state_row * self.max_context || kv_len != rt.position(state_row)? {
                    return Err(LlamaError::format("NemoChonk prefix must cover a live slot"));
                }
                let (recurrent, kv) = rt.capture(state_row, include_attention_kv)?.into_rows();
                return SharedPrefixSnapshot::new(prefix_id, token_ids, rope_pos_next, kv_offset,
                    Some(state_row), recurrent, include_attention_kv.then_some(kv), self.last_run.clone());
            }
            SessionEngine::Hybrid(h) => h,
        };
        let ctx = &h.weights.ctx;
        let mut recurrent_layer_rows = BTreeMap::new();
        for (&layer, ids) in &h.graphs.shared_cache.recurrent {
            let (r_off, r_len) = state_row_range(ctx, ids.r_cache, state_row, 1)?;
            let (s_off, s_len) = state_row_range(ctx, ids.s_cache, state_row, 1)?;
            let r_bytes = h
                .graphs
                .shared_runtime
                .read_state_range(&h.graphs.shared_buffers, r_off, r_len)?;
            let s_bytes = h
                .graphs
                .shared_runtime
                .read_state_range(&h.graphs.shared_buffers, s_off, s_len)?;
            recurrent_layer_rows.insert(layer, (r_bytes, s_bytes));
        }
        let attention_layer_kv = if include_attention_kv {
            let stale = h.stale_kv_bytes(kv_offset..kv_end)?;
            let mut attn = BTreeMap::new();
            for (&layer, ids) in &h.graphs.shared_cache.attention {
                let (k_off, k_len) = state_row_range(ctx, ids.k_cache, kv_offset, kv_len)?;
                let (v_off, v_len) = state_row_range(ctx, ids.v_cache, kv_offset, kv_len)?;
                let k_bytes = h.read_state(k_off, k_len, &stale)?;
                let v_bytes = h.read_state(v_off, v_len, &stale)?;
                let kv = h.graphs.kv;
                attn.insert(layer, (kv.wrap_prefix(k_bytes), kv.wrap_prefix(v_bytes)));
            }
            Some(attn)
        } else {
            None
        };
        SharedPrefixSnapshot::new(
            prefix_id,
            token_ids,
            rope_pos_next,
            kv_offset,
            Some(state_row),
            recurrent_layer_rows,
            attention_layer_kv,
            self.last_run.clone(),
        )
    }

    /// Capture the current single-stream prefix (`kv_offset = 0`) as a
    /// [`SharedPrefixSnapshot`] ready to warm-boot worker slots.
    pub fn capture_solo_shared_prefix(
        &self,
        prefix_id: impl Into<String>,
        include_attention_kv: bool,
    ) -> Result<SharedPrefixSnapshot> {
        let state_row = self.live_state_offset();
        self.capture_shared_prefix(
            prefix_id,
            0,
            self.token_ids.len(),
            state_row,
            self.token_ids.clone(),
            self.rope_pos_next,
            include_attention_kv,
        )
    }

    /// Restore a [`SharedPrefixSnapshot`] into any worker slot `(lane, dest_kv_base, dest_state_row)`.
    ///
    /// Restores the constant-size Gated DeltaNet recurrent state directly into
    /// `dest_state_row`. A buffered snapshot always writes its prefix KV slice
    /// into `[dest_kv_base .. dest_kv_base + snapshot.kv_len())`, also in place:
    /// a reset or another conversation may have taken those rows since. In
    /// zero-copy KV mode no attention KV bytes are copied, so it is an error if
    /// the shared slice was reset or never written.
    pub fn restore_shared_prefix_to_slot(
        &mut self,
        snapshot: &SharedPrefixSnapshot,
        lane: usize,
        dest_kv_base: usize,
        dest_state_row: usize,
    ) -> Result<()> {
        if lane >= self.slot_count() {
            return Err(LlamaError::format(format!(
                "slot {lane} is outside the session's {} slots",
                self.slot_count()
            )));
        }
        if snapshot.kv_len() > self.max_context {
            return Err(LlamaError::format(format!(
                "shared prefix '{}' holds {} tokens, exceeding slot max_context {}",
                snapshot.prefix_id(),
                snapshot.kv_len(),
                self.max_context
            )));
        }
        let dest_end = dest_kv_base.checked_add(snapshot.kv_len()).ok_or_else(|| {
            LlamaError::format("destination KV slice overflows")
        })?;
        if dest_end > self.attention_arena_rows {
            return Err(LlamaError::format(format!(
                "destination KV slice [{dest_kv_base}..{dest_end}) exceeds {}-row attention arena",
                self.attention_arena_rows
            )));
        }
        let total_recurrent_rows = self.recurrent_arena_rows();
        if dest_state_row >= total_recurrent_rows {
            return Err(LlamaError::format(format!(
                "destination state row {dest_state_row} exceeds {total_recurrent_rows}-row recurrent arena"
            )));
        }
        let h = match &mut self.engine {
            SessionEngine::NemoChonk(rt) => {
                if dest_state_row != lane || dest_kv_base != lane * self.max_context {
                    return Err(LlamaError::format("invalid NemoChonk prefix destination"));
                }
                if snapshot.attention_layer_kv().is_none() && dest_kv_base != snapshot.kv_offset() {
                    return Err(LlamaError::format("cross-slot NemoChonk restore requires a buffered prefix"));
                }
                return rt.restore_rows(lane, snapshot.kv_len(), snapshot.recurrent_layer_rows(),
                    snapshot.attention_layer_kv(), &[]);
            }
            SessionEngine::Hybrid(h) => h,
        };
        let mut writes: Vec<(usize, &[u8])> = Vec::new();
        for (&layer, ids) in &h.graphs.shared_cache.recurrent {
            let (r_bytes, s_bytes) = snapshot.recurrent_layer_rows().get(&layer).ok_or_else(|| {
                LlamaError::format(format!(
                    "shared prefix '{}' is missing recurrent layer {layer}",
                    snapshot.prefix_id()
                ))
            })?;
            let (r_off, r_len) = state_row_range(&h.weights.ctx, ids.r_cache, dest_state_row, 1)?;
            let (s_off, s_len) = state_row_range(&h.weights.ctx, ids.s_cache, dest_state_row, 1)?;
            if r_bytes.len() != r_len || s_bytes.len() != s_len {
                return Err(LlamaError::format(format!(
                    "shared prefix '{}' recurrent layer {layer} size mismatch",
                    snapshot.prefix_id()
                )));
            }
            writes.push((r_off, r_bytes.as_slice()));
            writes.push((s_off, s_bytes.as_slice()));
        }
        let mut kv_written = 0..0;
        if let Some(attn_layers) = snapshot.attention_layer_kv() {
            kv_written = dest_kv_base..dest_end;
            for (&layer, ids) in &h.graphs.shared_cache.attention {
                let (k_bytes, v_bytes) = attn_layers.get(&layer).ok_or_else(|| {
                    LlamaError::format(format!(
                        "shared prefix '{}' is missing attention layer {layer}",
                        snapshot.prefix_id()
                    ))
                })?;
                for (id, bytes) in [(ids.k_cache, k_bytes), (ids.v_cache, v_bytes)] {
                    let data = h.graphs.kv.prefix_data(bytes)?;
                    let (off, len) = state_row_range(&h.weights.ctx, id, dest_kv_base, snapshot.kv_len())?;
                    if data.len() != len {
                        return Err(LlamaError::format(format!(
                            "shared prefix '{}' attention layer {layer} size mismatch",
                            snapshot.prefix_id()
                        )));
                    }
                    writes.push((off, data));
                }
            }
        } else if h.attention_rows().is_some() {
            // The draft head refills its own rows, so only the main ones count.
            let shared = snapshot.kv_offset()..snapshot.kv_offset() + snapshot.kv_len();
            if !h.graphs.kv_rows[0].is_live(shared.clone()) {
                return Err(LlamaError::format(format!(
                    "zero-copy shared prefix '{}' needs attention rows {shared:?}, which a reset dropped",
                    snapshot.prefix_id()
                )));
            }
        }
        h.graphs.kv_rows.iter_mut().for_each(|kv| kv.begin_write(kv_written.clone()));
        for (offset, bytes) in writes {
            h.graphs.shared_runtime.write_state_range(
                &mut h.weights.ctx,
                &h.graphs.shared_buffers,
                offset,
                bytes,
            )?;
        }
        h.graphs.kv_rows.iter_mut().for_each(|kv| kv.end_write(kv_written.clone()));
        if let (Some(carry), Some(mtp)) = (h.graphs.hidden_carry, self.mtp) {
            let block = mtp.carry_ring + 2;
            let range = state_row_range(&h.weights.ctx, carry, lane * block, block)?;
            h.graphs.shared_runtime.clear_state_ranges(
                &mut h.weights.ctx,
                &h.graphs.shared_buffers,
                &[range],
            )?;
        }
        Ok(())
    }

    /// Debug: fingerprint the read-only (weights) region of the live device
    /// buffer by sampling `samples` evenly spaced 1 MiB windows. Two calls
    /// returning different values mean something WROTE INTO THE WEIGHTS
    /// between them (an out-of-bounds kernel store) — state that no cache
    /// clear can ever undo.
    pub fn debug_weights_fingerprint(&self, samples: usize) -> Result<u64> {
        let SessionEngine::Hybrid(h) = &self.engine else {
            return Err(LlamaError::unsupported("debug arena inspection requires a hybrid graph"));
        };
        const WINDOW: usize = 1 << 20;
        let ctx = &h.weights.ctx;
        let ids: Vec<_> = h.weights.tensor_ids.values().copied().collect();
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let step = (ids.len() / samples.max(1)).max(1);
        for id in ids.iter().step_by(step) {
            let Some(tensor) = ctx.tensor(*id) else { continue };
            let Some(offset) = tensor.data_offset else { continue };
            let len = tensor.nbytes().min(WINDOW);
            if len == 0 {
                continue;
            }
            let bytes = h.graphs.shared_runtime.read_state_range(
                &h.graphs.shared_buffers,
                offset,
                len,
            )?;
            for chunk in bytes.chunks_exact(8) {
                hash ^= u64::from_le_bytes(chunk.try_into().unwrap());
                hash = hash.wrapping_mul(0x1000_0000_01b3);
            }
        }
        Ok(hash)
    }

    /// Debug: reset, then additionally zero EVERY allocated tensor that does
    /// not overlap a GGUF weight tensor. If a normal `reset()` leaves the
    /// next run nondeterministic but this restores determinism, some kernel
    /// reads a non-weight buffer it did not write this run.
    pub fn debug_scorched_reset(&mut self) -> Result<usize> {
        self.reset()?;
        let h = self.engine.hybrid_mut()?;
        let ctx = &h.weights.ctx;
        let mut weight_ranges: Vec<(usize, usize)> = Vec::new();
        for id in h.weights.tensor_ids.values() {
            if let Some(tensor) = ctx.tensor(*id) {
                if let Some(offset) = tensor.data_offset {
                    weight_ranges.push((offset, offset + tensor.nbytes()));
                }
            }
        }
        weight_ranges.sort_unstable();
        let overlaps_weight = |start: usize, end: usize| {
            let idx = weight_ranges.partition_point(|(_, we)| *we <= start);
            weight_ranges
                .get(idx)
                .map(|(ws, _)| *ws < end)
                .unwrap_or(false)
        };
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for tensor in ctx.tensors() {
            let Some(offset) = tensor.data_offset else { continue };
            let len = tensor.nbytes();
            if len == 0 || overlaps_weight(offset, offset + len) {
                continue;
            }
            ranges.push((offset, len));
        }
        ranges.sort_unstable();
        ranges.dedup();
        let count = ranges.len();
        h.graphs.shared_runtime.clear_state_ranges(
            &mut h.weights.ctx,
            &h.graphs.shared_buffers,
            &ranges,
        )?;
        // The attention caches were among them.
        h.graphs.kv_rows = Default::default();
        Ok(count)
    }

    /// Debug: hash every allocated context tensor's live device bytes
    /// (capped at 1 MiB each). Diffing two snapshots taken at points that
    /// should be identical (e.g. right after two different `reset()` calls)
    /// names exactly which buffers carry state across the reset. Attention rows
    /// a reset left stale hash as the zeros the next graph reads.
    pub fn debug_state_snapshot(&self) -> Result<Vec<(String, usize, usize, u64)>> {
        let SessionEngine::Hybrid(h) = &self.engine else {
            return Err(LlamaError::unsupported("debug arena inspection requires a hybrid graph"));
        };
        const WINDOW: usize = 1 << 20;
        let ctx = &h.weights.ctx;
        let stale = h.stale_kv_bytes(0..self.attention_arena_rows)?;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for (index, tensor) in ctx.tensors().iter().enumerate() {
            let Some(offset) = tensor.data_offset else { continue };
            let len = tensor.nbytes().min(WINDOW);
            if len == 0 || !seen.insert((offset, len)) {
                continue;
            }
            let bytes = h.read_state(offset, len, &stale)?;
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for chunk in bytes.chunks_exact(8) {
                hash ^= u64::from_le_bytes(chunk.try_into().unwrap());
                hash = hash.wrapping_mul(0x1000_0000_01b3);
            }
            let name = tensor
                .name()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("tensor#{index}"));
            out.push((name, offset, len, hash));
        }
        Ok(out)
    }

    pub fn append_token(&mut self, token_id: i32) -> Result<()> {
        self.append_tokens(std::slice::from_ref(&token_id))
    }

    pub fn append_tokens(&mut self, token_ids: &[i32]) -> Result<()> {
        self.append_tokens_with_progress(token_ids, &mut |_, _| {})
    }

    pub fn append_tokens_with_progress(
        &mut self,
        token_ids: &[i32],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<()> {
        if token_ids.is_empty() {
            return Ok(());
        }
        self.ensure_capacity(token_ids.len())?;
        let mut prefill_batch_size = self.config.prefill_batch_size.max(1);
        let mut offset = 0;
        progress(0, token_ids.len());
        while offset < token_ids.len() {
            let batch_size = (token_ids.len() - offset).min(prefill_batch_size);
            match self.append_token_batch(&token_ids[offset..offset + batch_size]) {
                // A chunk's graph grows with the context behind it (tokens x
                // keys); nothing ran yet: smaller chunks fit where this did not.
                Err(error) if batch_size > 1 && should_retry_graph_reserve(&error) => {
                    prefill_batch_size = batch_size / 2;
                    continue;
                }
                result => result?,
            }
            offset += batch_size;
            progress(offset, token_ids.len());
        }
        Ok(())
    }

    /// Debug: per-cache-tensor stats over the written region (KV rows
    /// 0..cache_tokens, full recurrent state): (abs-sum, max-abs, nan count).
    /// Used to diff the state handed to decode across prefill batchings.
    pub fn debug_cache_fingerprints(&self) -> Vec<(String, f64, f32, usize)> {
        fn stats(bytes: &[u8], ty: TensorType, head_bytes: usize) -> (f64, f32, usize) {
            use makepad_ai_loader::quant::{f16_to_f32, f8_e4m3_to_f32};
            let mut sum = 0.0f64;
            let mut max = 0.0f32;
            let mut nans = 0usize;
            let mut add = |v: f32| {
                if v.is_nan() {
                    nans += 1;
                } else {
                    sum += v.abs() as f64;
                    max = max.max(v.abs());
                }
            };
            match ty {
                TensorType::F8E4M3 => {
                    for head in bytes.chunks_exact(head_bytes) {
                        let scale = f32::from_le_bytes(head[..4].try_into().unwrap());
                        for &v in &head[4..] { add(scale * f8_e4m3_to_f32(v)); }
                    }
                }
                TensorType::F32 => {
                    for chunk in bytes.chunks_exact(4) {
                        add(f32::from_le_bytes(chunk.try_into().unwrap()));
                    }
                }
                TensorType::Q8_0 => {
                    for chunk in bytes.chunks_exact(34) {
                        let scale = f16_to_f32(u16::from_le_bytes(chunk[..2].try_into().unwrap()));
                        for &v in &chunk[2..] { add(scale * v as i8 as f32); }
                    }
                }
                _ => {
                    for chunk in bytes.chunks_exact(2) {
                        add(f16_to_f32(u16::from_le_bytes(chunk.try_into().unwrap())));
                    }
                }
            }
            (sum, max, nans)
        }
        let SessionEngine::Hybrid(h) = &self.engine else { return Vec::new() };
        let cache_tokens = self.token_ids.len();
        let ctx = &h.weights.ctx;
        let mut out = Vec::new();
        let heads: BTreeMap<_, _> = h.spec.layers.iter()
            .chain(self.spec_mtp.iter().flat_map(|spec| &spec.layers))
            .filter_map(|layer| match layer {
                HybridLayerSpec::Attention { layer_index, decode, .. } =>
                    Some((*layer_index, decode.block.kv_head_count as usize)),
                _ => None,
            }).collect();
        let Ok(stale) = h.stale_kv_bytes(0..cache_tokens) else { return out };
        let read = |off, len| h.read_state(off, len, &stale);
        for (layer, ids) in &h.graphs.shared_cache.attention {
            let Some(&count) = heads.get(layer) else { continue };
            for (tag, id) in [("k", ids.k_cache), ("v", ids.v_cache)] {
                let Some(tensor) = ctx.tensor(id) else { continue };
                let Some(offset) = tensor.data_offset else { continue };
                let len = tensor.nb[1].saturating_mul(cache_tokens);
                let Ok(bytes) = read(offset, len) else { continue };
                let (sum, max, nans) = stats(&bytes, tensor.desc.ty, tensor.nb[1] / count);
                out.push((format!("attn{}.{}", layer, tag), sum, max, nans));
            }
        }
        for (layer, ids) in &h.graphs.shared_cache.recurrent {
            for (tag, id) in [("r", ids.r_cache), ("s", ids.s_cache)] {
                let Some(tensor) = ctx.tensor(id) else { continue };
                let Some(offset) = tensor.data_offset else { continue };
                let Ok(bytes) = read(offset, tensor.nbytes()) else { continue };
                let (sum, max, nans) = stats(&bytes, tensor.desc.ty, tensor.nb[1]);
                out.push((format!("recur{}.{}", layer, tag), sum, max, nans));
            }
        }
        out
    }

    /// The text of generated tokens. A Gemma 4 vocabulary writes spaces as `▁`
    /// and spells single bytes out, which the plain decoder leaves as they are.
    pub(crate) fn decode_generated(&self, token_ids: &[i32]) -> Result<String> {
        if self.model.gemma4.is_none() {
            return self.vocab.decode_tokens(token_ids);
        }
        let mut bytes = Vec::with_capacity(token_ids.len() * 4);
        for &id in token_ids {
            let piece = self.vocab.piece(id).ok_or_else(|| {
                LlamaError::format(format!("token id {id} is outside the vocabulary"))
            })?;
            crate::gemma4::decode_piece_into(piece, &mut bytes);
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn next_greedy_token(&mut self) -> Result<Option<i32>> {
        let next_token = self.greedy_candidate()?;
        if self.stop_reason_for(next_token).is_some() {
            return Ok(None);
        }
        self.append_token(next_token)?;
        Ok(Some(next_token))
    }

    pub fn continue_greedy(&mut self, max_new_tokens: usize) -> Result<LlamaGeneration> {
        if self.mtp.is_some() {
            return self.continue_greedy_speculative(max_new_tokens);
        }
        let mut token_ids = Vec::with_capacity(max_new_tokens);
        let mut stop_reason = LlamaStopReason::MaxNewTokens;

        for _ in 0..max_new_tokens {
            let next_token = self.greedy_candidate()?;
            if let Some(reason) = self.stop_reason_for(next_token) {
                stop_reason = reason;
                break;
            }
            self.append_token(next_token)?;
            token_ids.push(next_token);
        }

        Ok(LlamaGeneration {
            text: self.decode_generated(&token_ids)?,
            token_ids,
            stop_reason,
        })
    }

    fn from_owned_model(model: LlamaModel, config: LlamaSessionConfig) -> Result<Self> {
        Self::from_owned_model_with_progress(model, config, &mut |_, _| {})
    }

    pub fn from_owned_model_with_progress(
        mut model: LlamaModel,
        config: LlamaSessionConfig,
        progress: &mut dyn FnMut(&str, f64),
    ) -> Result<Self> {
        let config = config.resolve_kv(&model)?;
        if let Some(c) = &model.nemochonk {
            let max_context = config.max_context.unwrap_or(c.context_length as u32) as usize;
            let slots = config.max_sequences as usize;
            let attention_arena_rows = max_context.checked_mul(slots)
                .ok_or_else(|| LlamaError::format("NemoChonk session arena overflow"))?;
            progress("load llm vocab", 0.115);
            let vocab = Arc::new(LlamaVocab::from_model(&model)?);
            progress("load NemoChonk weights", 0.12);
            let rt = NemoChonkRuntime::new(&model, NemoChonkBackendKind::native()?, max_context, slots)?;
            progress("load llm ready", 1.0);
            return Ok(Self {
                model, vocab, audio: None, engine: SessionEngine::NemoChonk(Box::new(rt)), config,
                max_context, attention_arena_rows, spec_verify: None, spec_mtp: None,
                mtp: None, solo_checkpoint_rows: Vec::new(), draft_vocab: None,
                token_ids: Vec::new(), rope_pos_next: 0, last_run: None,
            });
        }
        // The nextn block only enters the tensor inventory (and therefore
        // VRAM) when speculative decoding will actually use it.
        model.set_ple_in_vram(config.ple_in_vram);
        let load_mtp = config.spec_draft_max > 0 && model.has_mtp_block();
        model.set_load_mtp(load_mtp);
        let tensors = model.model_tensors(load_mtp)?;
        let plan = model.execution_plan_with_tensors(&tensors)?;
        model.validate_plan_layout(&plan)?;
        if config.max_sequences == 0 {
            return Err(LlamaError::format(
                "session max_sequences must be at least 1",
            ));
        }

        // Building the vocabulary walks the gguf's whole token table (248k
        // rows on Qwen3.8) — seconds, and previously inside the silence
        // between `parse` and `mmap`.
        progress("load llm vocab", 0.115);
        let vocab = Arc::new(LlamaVocab::from_model(&model)?);
        progress("load llm plan", 0.120);
        let max_context = resolve_max_context(&model, config)?;
        // `max_context` is PER SLOT. Slots share one flat attention arena of
        // `slots * per_slot_context` rows, and the slot index is folded into
        // the CONTEXT dimension rather than becoming a sequence dimension —
        // so `n_seq_max` stays 1 and every downstream shape is unchanged.
        // That is what keeps `set_rows` at ne[2] == 1, keeps the flash op at
        // q.ne[3] == 1, and keeps the mask 2-D: slot membership lives in the
        // mask VALUES, so no CUDA kernel has to learn about slots.
        let attention_arena_rows = u32::try_from(config.max_sequences)
            .ok()
            .and_then(|slots| max_context.checked_mul(slots))
            .ok_or_else(|| {
                LlamaError::format("session attention arena overflows: slots x max_context")
            })?;
        let cache_shape = HybridCacheShape {
            n_ctx_seq: attention_arena_rows,
            n_seq_max: 1,
        };
        let cache_types = HybridCacheTypes {
            attention_k_type: config.attention_k_type,
            attention_v_type: config.attention_v_type,
            recurrent_r_type: config.recurrent_r_type,
            recurrent_s_type: config.recurrent_s_type,
        };
        let mut spec = model.hybrid_decode_spec_with_tensors(
            &tensors,
            cache_shape.n_ctx_seq,
            cache_shape.n_seq_max,
            config.attention_k_type,
            config.attention_v_type,
            config.recurrent_r_type,
            config.recurrent_s_type,
        )?;
        // Same graph with precomputed-embedding input for continuous spans; both
        // specs share the cache tensors, so batches can alternate freely.
        let mut spec_embeddings = spec.clone();
        spec_embeddings.input = ProbeInputKind::Embeddings {
            hidden_size: model.embedding_length()?,
            input_type: TensorType::F32,
        };

        let draft_max = if model.load_mtp() {
            config.spec_draft_max
        } else {
            0
        };
        // Pooled recurrent checkpoint bank: allocate `N_slots` live rows plus
        // `pooled_checkpoint_extra_rows(draft_max)` (`4` at `SOLO_DRAFT_MAX = 3`)
        // shared rollback rows instead of static `N_slots * (draft_max + 2)`.
        // At 16 slots this allocates 20 rows instead of 80 (~4x less recurrent VRAM)
        // while keeping solo rollback semantics identical.
        let recurrent_rows = recurrent_row_count(config.max_sequences, draft_max)?;
        for spec in [&mut spec, &mut spec_embeddings] {
            for layer in spec.layers.iter_mut() {
                if let HybridLayerSpec::Recurrent { decode, .. } = layer {
                    decode.cache.max_sequences = recurrent_rows;
                }
            }
        }
        let draft_vocab = if draft_max > 0 {
            DraftVocab::load_for_model(
                &model.gguf.path,
                u32::try_from(vocab.len())
                    .map_err(|_| LlamaError::format("vocabulary size does not fit in u32"))?,
            )?
        } else {
            None
        };
        if let Some(loaded) = draft_vocab.as_ref() {
            eprintln!(
                "llama: mtp draft head restricted to {} of {} tokens ({:.1}% corpus coverage)",
                loaded.len(),
                loaded.vocab_size,
                loaded.coverage() * 100.0
            );
        }
        let mut spec_mtp = if draft_max > 0 {
            model.mtp_decode_spec_with_tensors(
                &tensors,
                cache_shape.n_ctx_seq,
                cache_shape.n_seq_max,
                config.attention_k_type,
                config.attention_v_type,
                draft_vocab.is_some(),
            )?
        } else {
            None
        };
        drop(tensors);
        if spec_mtp.is_none() {
            // No draft head: drop the hidden carry the main spec asked for.
            spec.hidden_carry = None;
            spec_embeddings.hidden_carry = None;
        }
        let carry_ring = if spec_mtp.is_some() {
            mtp_carry_ring(config.prefill_batch_size, draft_max, max_context as usize)
        } else {
            0
        };
        let spec_verify = spec_mtp.as_ref().map(|_| {
            let mut verify = spec.clone();
            verify.recurrent_checkpoints = true;
            verify
        });
        if let Some(mtp) = spec_mtp.as_mut() {
            debug_assert!(mtp.hidden_carry.is_some());
        }

        let mut cache_bytes = if let Some(template) = plan.hybrid_cache.as_ref() {
            let layout = HybridCacheLayout::new(template.materialize(cache_shape, cache_types))?;
            if config.attention_k_type == TensorType::F8E4M3 {
                attention_cache_bytes_for_specs(&spec, spec_mtp.as_ref())?
                    .checked_add(layout.total_recurrent_r_bytes)
                    .and_then(|v| v.checked_add(layout.total_recurrent_s_bytes))
                    .ok_or_else(|| LlamaError::format("overflow sizing FP8 hybrid cache"))?
            } else {
                layout.total_bytes
            }
        } else {
            attention_cache_bytes_from_spec(&spec, spec_mtp.as_ref())?
        };
        // The template sizes the recurrent cache at `cache_shape.n_seq_max` (1);
        // account for all remaining slot live rows + pooled checkpoint rows, plus
        // the hidden carry when MTP speculation is active.
        if let Some(template) = plan.hybrid_cache.as_ref() {
            let extra_rows = recurrent_rows.saturating_sub(cache_shape.n_seq_max) as usize;
            if extra_rows > 0 {
                let per_row = recurrent_bytes_per_row(template, config)?;
                cache_bytes = cache_bytes
                    .checked_add(
                        per_row
                            .checked_mul(extra_rows)
                            .ok_or_else(|| {
                                LlamaError::format("overflow sizing recurrent checkpoint rows")
                            })?,
                    )
                    .ok_or_else(|| LlamaError::format("overflow sizing recurrent checkpoint rows"))?;
            }
            if draft_max > 0 {
                cache_bytes = cache_bytes
                    .checked_add(carry_ring_bytes(
                        model.embedding_length()?,
                        carry_ring,
                        config.max_sequences as usize,
                    )?)
                    .ok_or_else(|| LlamaError::format("overflow sizing the mtp hidden carry"))?;
            }
        }
        let capacity = prompt_batch_capacity(config.prefill_batch_size, max_context as usize);
        let audio = AudioShape::from_model(&model, capacity).filter(|_| spec_mtp.is_none());
        if let Some(shape) = audio {
            cache_bytes = cache_bytes.checked_add(shape.bytes()?)
                .ok_or_else(|| LlamaError::format("audio hidden state size overflows"))?;
        }
        if cache_bytes as u64 > MAX_CACHE_BYTES {
            return Err(LlamaError::format(format!(
                "a session of {} x {max_context} tokens needs {cache_bytes} cache bytes, more than {MAX_CACHE_BYTES}",
                config.max_sequences
            )));
        }
        let context_extra_bytes = cache_bytes
            .checked_add(config.extra_activation_bytes)
            .ok_or_else(|| LlamaError::format("overflow computing session activation bytes"))?;
        let max_context_usize = usize::try_from(max_context)
            .map_err(|_| LlamaError::format("session max_context does not fit in usize"))?;
        let audio = audio.map(|shape| AudioPrefill::new(shape, &spec_embeddings)).transpose()?;
        let (weights, graphs) = build_runtime_state(
            &model,
            &plan,
            &spec,
            spec_mtp.as_ref(),
            audio.as_deref(),
            draft_vocab.as_ref(),
            carry_ring,
            config.max_sequences as usize,
            context_extra_bytes,
            capacity,
            native_scratch_bounds(config, model.context_length()?, draft_max)?,
            attention_arena_rows as usize,
            progress,
        )?;

        let mtp = spec_mtp.as_ref().map(|_| MtpRuntime {
            draft_max,
            state_row: 0,
            carry_ring,
            mtp_filled: 0,
            drafted: 0,
            accepted: 0,
            rounds: 0,
            draft_nanos: 0,
            verify_nanos: 0,
            catchup_nanos: 0,
            weighed_rows: 0,
            wide_rows: 0,
        });

        let solo_checkpoint_rows =
            default_solo_checkpoint_rows(config.max_sequences as usize, draft_max);

        Ok(Self {
            model,
            vocab,
            audio,
            engine: SessionEngine::Hybrid(Box::new(HybridSession {
                plan, spec, spec_embeddings, context_extra_bytes, weights, graphs,
            })),
            spec_verify,
            spec_mtp,
            mtp,
            solo_checkpoint_rows,
            draft_vocab,
            config,
            max_context: max_context_usize,
            attention_arena_rows: usize::try_from(attention_arena_rows).map_err(|_| {
                LlamaError::format("session attention arena does not fit in usize")
            })?,
            token_ids: Vec::new(),
            rope_pos_next: 0,
            last_run: None,
        })
    }

    fn ensure_capacity(&self, additional_tokens: usize) -> Result<()> {
        let total = self
            .token_ids
            .len()
            .checked_add(additional_tokens)
            .ok_or_else(|| LlamaError::format("overflow computing total session tokens"))?;
        if total > self.max_context {
            return Err(LlamaError::format(format!(
                "session context overflow: need {} tokens, max_context is {}",
                total, self.max_context
            )));
        }
        Ok(())
    }

    fn greedy_candidate(&self) -> Result<i32> {
        argmax_token_id(self.last_logits().ok_or_else(|| {
            LlamaError::format("session has no logits yet; append context tokens before continuing")
        })?)
    }

    fn stop_reason_for(&self, token_id: i32) -> Option<LlamaStopReason> {
        if Some(token_id) == self.vocab.eos_token_id()
            || (self.model.nemochonk.is_some() && self.vocab.token_id("</s>") == Some(token_id))
            || self.gemma4_stop_tokens().any(|stop| stop == token_id)
        {
            Some(LlamaStopReason::EndOfSequence)
        } else if Some(token_id) == self.vocab.padding_token_id() {
            Some(LlamaStopReason::PaddingToken)
        } else {
            None
        }
    }

    fn append_token_batch(&mut self, token_ids: &[i32]) -> Result<()> {
        let batch_size = token_ids.len();
        let start = self.token_ids.len();
        if let SessionEngine::NemoChonk(rt) = &mut self.engine {
            if rt.position(0)? != start { return Err(LlamaError::format("NemoChonk solo slot position mismatch")); }
            let logits = rt.prefill(0, token_ids)?;
            self.last_run = Some(nemo_run(rt, logits, 1));
            self.token_ids.extend_from_slice(token_ids);
            self.rope_pos_next += batch_size as i64;
            return Ok(());
        }
        let positions = (start..start + batch_size)
            .map(|position| {
                i32::try_from(position)
                    .map_err(|_| LlamaError::format("token position does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let cache_tokens = start
            .checked_add(batch_size)
            .ok_or_else(|| LlamaError::format("overflow computing session cache length"))?;
        // After an image span, rope positions run behind the linear sequence
        // index — text continues from the image's pos_0 + max(w, h).
        let rope_positions = if self.rope_pos_next != start as i64 {
            let base = self.rope_pos_next;
            let mut planes = vec![0i32; batch_size * 4];
            for i in 0..batch_size {
                let p = i32::try_from(base + i as i64)
                    .map_err(|_| LlamaError::format("rope position does not fit in i32"))?;
                planes[i] = p;
                planes[batch_size + i] = p;
                planes[2 * batch_size + i] = p;
                // fourth component stays 0 (unused section)
            }
            Some(planes)
        } else {
            None
        };
        // Key compiled graphs by a BUCKETED key count, not the exact cache
        // length: per-length keys meant a NEW Metal graph compiled and
        // cached for EVERY generated token (unbounded growth — the 30GB
        // footprint on long voice sessions). The graph key width only needs
        // to COVER the cache — masks are written at full graph width so the
        // unwritten tail is -inf'd exactly (keying by max_context wasted
        // key_count-cache_tokens of attention work per token; keying wider
        // than the mask CANNOT be fixed by view reconfigure — the flash op
        // reads permute nodes with build-time dims, which silently corrupted
        // attention).
        let attention_key_count = cache_tokens
            .next_multiple_of(GRAPH_KEY_BUCKET)
            .min(self.max_context());
        let graph_params = SessionGraphParams::greedy(batch_size, attention_key_count);
        self.ensure_compiled_graph(graph_params)?;
        let state_row = self.live_state_row();
        let hidden_write_rows = self.carry_rows_for_positions(start, batch_size);
        let skip_logits_readback = self.config.skip_logits_readback;
        let run = {
            let h = self.engine.hybrid_mut()?;
            let compiled = h
                .graphs
                .graph_for_mut(graph_params)
                .ok_or_else(|| LlamaError::format("compiled graph params were not cached"))?;
            let output_ids = [i32::try_from(batch_size - 1)
                .map_err(|_| LlamaError::format("session output id does not fit in i32"))?];
            let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                &positions,
                cache_tokens,
                &output_ids,
            )?;
            layout.rope_positions = rope_positions;
            layout.recurrent_state_rows = vec![state_row];
            layout.hidden_write_rows = hidden_write_rows;
            if compiled.decode().input_recurrent_state_rows.is_none() {
                layout.recurrent_state_rows.clear();
            }
            let ple_history = &self.token_ids;
            crate::qwen4::with_ple_token_history(ple_history, || {
                h.run_graph(graph_params, &layout, |compiled| compiled.execute_logits_only_with_layout_options(
                    LogitsProbeInput::TokenIds(token_ids),
                    &layout,
                    skip_logits_readback,
                ))
            })?
        };
        self.token_ids.extend_from_slice(token_ids);
        self.rope_pos_next += batch_size as i64;
        self.last_run = Some(collapse_last_token_run(run)?);
        self.flush_mtp_prefill(false)?;
        Ok(())
    }

    /// Recurrent-cache row the non-speculative graphs read and write.
    fn live_state_row(&self) -> i32 {
        self.mtp.map(|mtp| mtp.state_row).unwrap_or(0)
    }

    /// Hidden-carry ring rows for `count` tokens starting at sequence index
    /// `start`. Row of sequence index `i` is `i % carry_ring`, which makes the
    /// row of any position derivable without extra bookkeeping.
    fn carry_rows_for_positions(&self, start: usize, count: usize) -> Vec<i32> {
        self.carry_rows_for_lane_positions(0, start, count)
    }

    /// Ring rows for `count` tokens of `lane` starting at its within-lane
    /// position `start`. Lane 0's base is 0, so this is byte-identical to the
    /// single-sequence arithmetic it replaces.
    fn carry_rows_for_lane_positions(&self, lane: usize, start: usize, count: usize) -> Vec<i32> {
        let Some(mtp) = self.mtp.as_ref() else {
            return Vec::new();
        };
        let base = self.carry_lane_base(mtp, lane);
        (start..start + count)
            .map(|index| base + (index % mtp.carry_ring) as i32)
            .collect()
    }

    /// First row of `lane`'s carry block.
    fn carry_lane_base(&self, mtp: &MtpRuntime, lane: usize) -> i32 {
        (lane * (mtp.carry_ring + 2)) as i32
    }

    fn carry_scratch_row(&self, mtp: &MtpRuntime) -> i32 {
        self.carry_scratch_row_for(mtp, 0)
    }

    fn carry_scratch_row_for(&self, mtp: &MtpRuntime, lane: usize) -> i32 {
        self.carry_lane_base(mtp, lane) + mtp.carry_ring as i32
    }

    fn carry_zero_row(&self, mtp: &MtpRuntime) -> i32 {
        self.carry_zero_row_for(mtp, 0)
    }

    fn carry_zero_row_for(&self, mtp: &MtpRuntime, lane: usize) -> i32 {
        self.carry_lane_base(mtp, lane) + mtp.carry_ring as i32 + 1
    }

    /// Where a lane that is NOT speculating dumps the hidden row the graph
    /// obliges every batch column to write.
    ///
    /// It is that lane's own scratch row, which nothing else reads while the
    /// lane is not drafting. Deliberately NOT the shared scratch row: session
    ///.rs reads that as the draft chain's `h_{-1}` source, so a foreign write
    /// there corrupts another lane's drafts. And not the zero row, which is
    /// load-bearing precisely by staying zero.
    fn carry_dump_row(&self, mtp: &MtpRuntime, lane: usize) -> i32 {
        self.carry_scratch_row_for(mtp, lane)
    }

    /// Append an image span: precomputed vision embeddings for a grid of
    /// `tokens_w` x `tokens_h` merged tokens (row-major), as produced by
    /// `VisionTower::encode`. Occupies `tokens_w * tokens_h` sequence slots
    /// but advances the rope position by only `max(tokens_w, tokens_h)`,
    /// with Qwen-VL 2D positions `[pos0, pos0+y, pos0+x, 0]` per token.
    /// Callers surround this with the `<|vision_start|>` / `<|vision_end|>`
    /// text tokens via `append_tokens`.
    /// The M-RoPE plane vector for one chunk of an image span.
    ///
    /// Section-major over the chunk — every token's `t`, then every token's
    /// `h`, then every token's `w`, with the fourth section unused — because
    /// that is the encoding the graph reads, not a preference. Written
    /// token-major instead, each token ropes at a neighbour's coordinate: the
    /// page is read in an order it was never laid out in, fluently, with
    /// nothing in a log to see.
    ///
    /// `offset` is the token's index in the WHOLE grid rather than in the
    /// chunk. A page taller than one prefill batch would otherwise restart its
    /// rows at every chunk boundary and rope its bottom on top of its top.
    ///
    /// Shared by the single-stream span and the lane span so the two cannot
    /// drift: a lane that roped a page differently from the way the reference
    /// path ropes it would read the same page differently, and the only
    /// symptom would be a slightly worse transcript.
    fn image_rope_planes(
        pos0: i64,
        offset: usize,
        batch: usize,
        tokens_w: usize,
    ) -> Result<Vec<i32>> {
        if tokens_w == 0 {
            return Err(LlamaError::format("an image span needs a nonzero width"));
        }
        let clamp = |v: i64| {
            i32::try_from(v).map_err(|_| LlamaError::format("rope position does not fit in i32"))
        };
        let mut planes = vec![0i32; batch * MROPE_COMPONENTS];
        for i in 0..batch {
            let token_index = offset + i;
            let y = (token_index / tokens_w) as i64;
            let x = (token_index % tokens_w) as i64;
            planes[i] = clamp(pos0)?;
            planes[batch + i] = clamp(pos0 + y)?;
            planes[2 * batch + i] = clamp(pos0 + x)?;
            // fourth section stays 0 (unused)
        }
        Ok(planes)
    }

    pub fn append_image_embeddings(
        &mut self,
        embeddings: &[f32],
        tokens_w: usize,
        tokens_h: usize,
    ) -> Result<()> {
        let n_tokens = tokens_w * tokens_h;
        if n_tokens == 0 {
            return Ok(());
        }
        let hidden = usize::try_from(self.model.embedding_length()?)
            .map_err(|_| LlamaError::format("embedding length does not fit in usize"))?;
        if embeddings.len() != n_tokens * hidden {
            return Err(LlamaError::format(format!(
                "image embeddings length {} does not match {}x{} tokens x {} hidden",
                embeddings.len(),
                tokens_w,
                tokens_h,
                hidden
            )));
        }
        self.ensure_capacity(n_tokens)?;
        // Gemma 4 counts image tokens like text ones, on one position axis.
        let gemma4 = self.model.gemma4.is_some();
        let pad_token = self
            .vocab
            .token_id(if gemma4 { "<|image|>" } else { "<|image_pad|>" })
            .unwrap_or(-1);
        let pos0 = self.rope_pos_next;
        // The mixture model reads a picture in both directions, so its tokens
        // have to be in one batch.
        let whole_image = self.model.gemma4.as_ref().is_some_and(|c| c.is_moe());

        let prefill_batch_size = if whole_image { n_tokens } else { self.config.prefill_batch_size.max(1) };
        let mut offset = 0usize;
        while offset < n_tokens {
            let batch_size = (n_tokens - offset).min(prefill_batch_size);
            let start = self.token_ids.len();
            let positions = (start..start + batch_size)
                .map(|position| {
                    i32::try_from(position)
                        .map_err(|_| LlamaError::format("token position does not fit in i32"))
                })
                .collect::<Result<Vec<_>>>()?;
            let cache_tokens = start + batch_size;

            let planes = if gemma4 {
                None
            } else {
                Some(Self::image_rope_planes(pos0, offset, batch_size, tokens_w)?)
            };

            // Bucketed like text prefill, so a picture reuses the compiled
            // graphs instead of compiling one per cache length.
            let graph_params =
                SessionGraphParams::greedy_embeddings(batch_size, self.graph_key_count(cache_tokens));
            self.ensure_compiled_graph(graph_params)?;
            // The same recurrent row and MTP hidden-carry rows text prefill
            // writes: with a draft head the graph writes the main model's
            // hidden for every position, which the head reads next.
            let state_row = self.live_state_row();
            let hidden_write_rows = self.carry_rows_for_positions(start, batch_size);
            let run = {
                let h = self.engine.hybrid_mut()?;
                let compiled = h
                    .graphs
                    .graph_for_mut(graph_params)
                    .ok_or_else(|| LlamaError::format("compiled graph params were not cached"))?;
                let output_ids = [i32::try_from(batch_size - 1)
                    .map_err(|_| LlamaError::format("session output id does not fit in i32"))?];
                let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                    &positions,
                    cache_tokens,
                    &output_ids,
                )?;
                layout.rope_positions = planes;
                layout.recurrent_state_rows = vec![state_row];
                layout.hidden_write_rows = hidden_write_rows;
                if compiled.decode().input_recurrent_state_rows.is_none() {
                    layout.recurrent_state_rows.clear();
                }
                h.run_graph(graph_params, &layout, |compiled| compiled.execute_logits_only_with_layout(
                    LogitsProbeInput::EmbeddingsF32 {
                        data: &embeddings[offset * hidden..(offset + batch_size) * hidden],
                        n_tokens: batch_size,
                    },
                    &layout,
                ))?
            };
            self.token_ids
                .extend(std::iter::repeat(pad_token).take(batch_size));
            self.last_run = Some(collapse_last_token_run(run)?);
            self.flush_mtp_prefill(false)?;
            offset += batch_size;
        }
        self.rope_pos_next = pos0 + if gemma4 { n_tokens } else { tokens_w.max(tokens_h) } as i64;
        Ok(())
    }

    /// Append a native 3D video span: precomputed vision embeddings for a grid of
    /// `(tokens_t, tokens_h, tokens_w)` merged tokens in `(t, y, x)` order, as
    /// produced by [`crate::VisionTower::encode_video`].
    ///
    /// Occupies `tokens_t * tokens_h * tokens_w` sequence slots and assigns 3D
    /// M-RoPE coordinates `[pos0 + t, pos0 + y, pos0 + x, 0]`, advancing the
    /// session's M-RoPE cursor by `max(tokens_t, tokens_h, tokens_w)`.
    /// Reduces identically to [`Self::append_image_embeddings`] when `tokens_t == 1`.
    pub fn append_video_embeddings(
        &mut self,
        embeddings: &[f32],
        tokens_t: usize,
        tokens_h: usize,
        tokens_w: usize,
    ) -> Result<()> {
        let n_tokens = tokens_t
            .checked_mul(tokens_h)
            .and_then(|v| v.checked_mul(tokens_w))
            .ok_or_else(|| LlamaError::format("video token count overflows"))?;
        if self.model.gemma4.is_some() {
            return Err(LlamaError::unsupported("gemma4 video spans"));
        }
        if n_tokens == 0 {
            return Ok(());
        }
        let hidden = usize::try_from(self.model.embedding_length()?)
            .map_err(|_| LlamaError::format("embedding length does not fit in usize"))?;
        if embeddings.len() != n_tokens * hidden {
            return Err(LlamaError::format(format!(
                "video embeddings length {} does not match {}x{}x{} tokens x {} hidden",
                embeddings.len(),
                tokens_t,
                tokens_h,
                tokens_w,
                hidden
            )));
        }
        self.ensure_capacity(n_tokens)?;
        let pad_token = if tokens_t == 1 {
            self.vocab.token_id("<|image_pad|>").unwrap_or(-1)
        } else {
            self.vocab
                .token_id("<|video_pad|>")
                .or_else(|| self.vocab.token_id("<|image_pad|>"))
                .unwrap_or(-1)
        };
        let pos0 = self.rope_pos_next;

        let prefill_batch_size = self.config.prefill_batch_size.max(1);
        let mut offset = 0usize;
        while offset < n_tokens {
            let batch_size = (n_tokens - offset).min(prefill_batch_size);
            let start = self.token_ids.len();
            let positions = (start..start + batch_size)
                .map(|position| {
                    i32::try_from(position)
                        .map_err(|_| LlamaError::format("token position does not fit in i32"))
                })
                .collect::<Result<Vec<_>>>()?;
            let cache_tokens = start + batch_size;

            let planes = crate::vision::mrope_positions_3d(
                pos0, offset, batch_size, tokens_t, tokens_h, tokens_w,
            )?;

            let graph_params =
                SessionGraphParams::greedy_embeddings(batch_size, self.graph_key_count(cache_tokens));
            self.ensure_compiled_graph(graph_params)?;
            let state_row = self.live_state_row();
            let hidden_write_rows = self.carry_rows_for_positions(start, batch_size);
            let run = {
                let h = self.engine.hybrid_mut()?;
                let compiled = h
                    .graphs
                    .graph_for_mut(graph_params)
                    .ok_or_else(|| LlamaError::format("compiled graph params were not cached"))?;
                let output_ids = [i32::try_from(batch_size - 1)
                    .map_err(|_| LlamaError::format("session output id does not fit in i32"))?];
                let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                    &positions,
                    cache_tokens,
                    &output_ids,
                )?;
                layout.rope_positions = Some(planes);
                layout.recurrent_state_rows = vec![state_row];
                layout.hidden_write_rows = hidden_write_rows;
                if compiled.decode().input_recurrent_state_rows.is_none() {
                    layout.recurrent_state_rows.clear();
                }
                h.run_graph(graph_params, &layout, |compiled| compiled.execute_logits_only_with_layout(
                    LogitsProbeInput::EmbeddingsF32 {
                        data: &embeddings[offset * hidden..(offset + batch_size) * hidden],
                        n_tokens: batch_size,
                    },
                    &layout,
                ))?
            };
            self.token_ids
                .extend(std::iter::repeat(pad_token).take(batch_size));
            self.last_run = Some(collapse_last_token_run(run)?);
            self.flush_mtp_prefill(false)?;
            offset += batch_size;
        }
        self.rope_pos_next = crate::vision::mrope_next_pos_3d(pos0, tokens_t, tokens_h, tokens_w);
        Ok(())
    }

    fn ensure_compiled_graph(&mut self, params: SessionGraphParams) -> Result<()> {
        let depth = self.speculation_depth();
        let h = self.engine.hybrid_mut()?;
        if h.graphs.has_graph(params) {
            return Ok(());
        }
        for attempt in 0..=MAX_GRAPH_RESERVE_RETRIES {
            // Cached graphs don't reserve buffer space of their own (plans
            // share the main buffer), so keep them: prefill steps revisit the
            // same (n_tokens, key_count) params across prompts, and evicting
            // here forced a recompile of every step on every prompt. Eviction
            // happens only when a compile actually fails to reserve, below.
            if attempt > 0 {
                h.graphs.evict_graphs_except(params);
            }
            let spec = match params.kind {
                SessionGraphKind::Main => &h.spec,
                SessionGraphKind::MainEmbeddings { tap: false } => &h.spec_embeddings,
                SessionGraphKind::MainEmbeddings { tap: true } => &self.audio.as_ref()
                    .ok_or_else(|| LlamaError::format("missing audio prefill spec"))?.tapped,
                SessionGraphKind::MainVerify => self.spec_verify.as_ref().ok_or_else(|| {
                    LlamaError::format("speculative verify graph requested without an MTP spec")
                })?,
                SessionGraphKind::MtpDraft => self.spec_mtp.as_ref().ok_or_else(|| {
                    LlamaError::format("MTP draft graph requested without an MTP spec")
                })?,
            };
            match h.graphs.shared_runtime.compile_hybrid_decode(
                &mut h.weights,
                spec,
                &h.graphs.shared_cache,
                &h.graphs.shared_buffers,
                params.n_tokens,
                params.n_outputs,
                params.attention_key_base,
                params.attention_key_count,
                params.n_seqs,
            ) {
                Ok(compiled) => {
                    h.graphs.insert_graph(params, compiled);
                    return Ok(());
                }
                Err(err)
                    if attempt < MAX_GRAPH_RESERVE_RETRIES
                        && should_retry_graph_reserve(&err)
                        && self.token_ids.is_empty()
                        && self.last_run.is_none() =>
                {
                    h.context_extra_bytes = h
                        .context_extra_bytes
                        .checked_add(GRAPH_RESERVE_RETRY_BYTES)
                        .ok_or_else(|| {
                            LlamaError::format("overflow growing session activation reserve")
                        })?;
                    let (weights, graphs) = build_runtime_state(
                        &self.model,
                        &h.plan,
                        &h.spec,
                        self.spec_mtp.as_ref(),
                        self.audio.as_deref(),
                        self.draft_vocab.as_ref(),
                        self.mtp.map(|mtp| mtp.carry_ring).unwrap_or(0),
                        self.config.max_sequences as usize,
                        h.context_extra_bytes,
                        prompt_batch_capacity(self.config.prefill_batch_size, self.max_context),
                        native_scratch_bounds(self.config, self.model.context_length()?, depth)?,
                        self.attention_arena_rows,
                        &mut |_, _| {},
                    )?;
                    h.weights = weights;
                    h.graphs = graphs;
                }
                Err(err) => return Err(err),
            }
        }
        Err(LlamaError::format(
            "session graph reserve retry loop exhausted unexpectedly",
        ))
    }
}

fn nemo_run(rt: &NemoChonkRuntime, logits: Vec<f32>, n_tokens: usize) -> HybridDecodeRun {
    HybridDecodeRun {
        logits, n_tokens, hidden: Vec::new(), hidden_size: rt.config().embedding_length,
        vocab_size: rt.config().vocab_size, selected_experts: Vec::new(),
    }
}

// The shared sampler subtracts the penalized maximum before exponentiating,
// so the largest unnormalized weight is exactly one at every temperature.
fn mistral_weights(logits: &[f32], spec: &WeighSpec) -> Result<RowWeights> {
    let (mut all, _) = sampler::weights(logits, spec)?;
    for weight in &mut all {
        if *weight < 0.005 { *weight = 0.0; }
    }
    Ok(RowWeights {
        vocab: all.len(), sum: sampler::tree_sum(&all), top: Vec::new(), all: Some(all),
    })
}

// At admission and solo-to-batch handover the lane scheduler samples raw
// logits itself. Scope its model defaults to that synchronous worker step,
// leaving raw logits and the public sampling parameter layout unchanged.
thread_local! {
    static MISTRAL_SAMPLING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl crate::lanes::LaneExecutor {
    pub fn step_with_model_sampling(&mut self) -> std::result::Result<Vec<crate::lanes::LaneEvent>, String> {
        struct Reset(bool);
        impl Drop for Reset {
            fn drop(&mut self) { MISTRAL_SAMPLING.set(self.0); }
        }
        let _reset = Reset(MISTRAL_SAMPLING.replace(self.session().model().nemochonk.is_some()));
        self.step()
    }
}

/// Probability of accepting a draft token: `min(1, p/q)`. A draft token the
/// target assigns zero mass to is always rejected.
fn speculative_acceptance(target: f32, draft: f32) -> f32 {
    if draft > 0.0 {
        (target / draft).min(1.0)
    } else {
        0.0
    }
}

/// A degenerate logit vector whose argmax and softmax both concentrate on
/// `token`; used to hand an already-sampled token to the next round without a
/// second forward.
fn one_hot_logits(token: i32, vocab_size: usize) -> Result<Vec<f32>> {
    let index = usize::try_from(token)
        .ok()
        .filter(|index| *index < vocab_size)
        .ok_or_else(|| LlamaError::format(format!("token {token} is outside the vocabulary")))?;
    let mut logits = vec![f32::NEG_INFINITY; vocab_size];
    logits[index] = 0.0;
    Ok(logits)
}

/// Sampling knobs. Defaults match the fleet's chat settings.
#[derive(PartialEq, Clone, Copy, Debug)]
pub struct LlamaSamplingParams {
    pub temperature: f32,
    pub top_p: f32,
    /// 0 disables top-k.
    pub top_k: usize,
    pub seed: u64,
    /// Subtracted from the logit of every token that appears AT ALL in the
    /// recent window. Flat: seen once costs the same as seen twenty times.
    pub presence_penalty: f32,
    /// Subtracted once per OCCURRENCE in the recent window, so a token the
    /// generation keeps returning to gets pushed down further each time.
    pub frequency_penalty: f32,
    /// How many of the most recently sampled tokens the two penalties look
    /// at. 0 disables both, which is the default and reproduces every
    /// pre-penalty run exactly.
    pub penalty_last_n: usize,
}

impl Default for LlamaSamplingParams {
    fn default() -> Self {
        Self {
            temperature: 0.7,
            top_p: 0.9,
            top_k: 0,
            seed: 7,
            presence_penalty: 0.0,
            frequency_penalty: 0.0,
            penalty_last_n: 0,
        }
    }
}

impl LlamaSamplingParams {
    fn is_greedy(&self) -> bool {
        self.temperature <= 0.0
    }

    /// Whether the penalties can change any logit. Both a zero window and two
    /// zero strengths mean "not configured", and the sampler then skips the
    /// whole path.
    fn penalises(&self) -> bool {
        self.penalty_last_n > 0
            && (self.presence_penalty != 0.0 || self.frequency_penalty != 0.0)
    }
}

/// Sampler RNG state for ONE generation.
///
/// The RNG stream must be seeded once per generation and then carried across
/// every call that continues that generation. Callers that decode in chunks —
/// the asset-ai chat worker decodes 24 tokens at a time so it can check
/// cancellation and publish a partial-text snapshot — used to call
/// [`LlamaSession::continue_sampled`] once per chunk, which re-seeded from
/// `params.seed` every time: token 0 and token 24 drew the SAME uniform, and
/// with the same logits (a real occurrence in a repetitive tail) they sampled
/// the same token. The stream was 24 draws long, replayed, for the whole reply.
///
/// So the state is explicit and caller-owned rather than derived from `seed`
/// inside the call. It is deliberately **not** `Copy`: forking the stream must
/// be a visible `.clone()`, never an accidental move-out. One state per
/// generation — and, once slots interleave, one state per slot.
#[derive(Clone, Debug)]
pub struct LlamaSamplerState {
    rng: Xorshift64,
    /// The tokens this generation has committed, most recent last, trimmed to
    /// the penalty window. It lives here rather than being re-derived from the
    /// session's token vector for the same reason the RNG does: a lane's
    /// generation is chunked across many calls and interleaved with three other
    /// lanes, and "the tokens I have produced" must follow the conversation,
    /// not the slot it happens to be sitting in. Empty when no penalty is
    /// configured — nothing is recorded that nothing will read.
    recent: Vec<i32>,
}

impl LlamaSamplerState {
    /// Start a fresh stream. Same seed, same stream — reproducibility is
    /// unchanged, it is only the re-seeding that is gone.
    pub fn new(seed: u64) -> Self {
        Self {
            rng: Xorshift64::new(seed),
            recent: Vec::new(),
        }
    }

    /// The window the penalties read.
    fn recent(&self) -> &[i32] {
        &self.recent
    }

    /// Record a committed token, keeping at most `penalty_last_n` of them.
    ///
    /// Called for tokens the generation actually KEPT. A speculative round
    /// drafts tokens it then throws away, and a rejected draft was never part
    /// of the reply — penalising against it would make the penalty depend on
    /// how the drafter guessed, which is the one thing speculation is not
    /// allowed to change.
    fn remember(&mut self, token: i32, params: LlamaSamplingParams) {
        if !params.penalises() {
            return;
        }
        self.recent.push(token);
        let over = self.recent.len().saturating_sub(params.penalty_last_n);
        if over > 0 {
            self.recent.drain(..over);
        }
    }

    /// Draw one token from a raw logits row, advancing this stream.
    ///
    /// The batched worker holds one row per lane and one state per lane, so it
    /// samples directly rather than through the single-sequence generate loop.
    /// Semantics match [`LlamaSession::continue_sampled_with`] exactly —
    /// greedy when the temperature is non-positive, otherwise
    /// temperature/top-k/top-p then a draw — so a lane sampled here and a
    /// sequence sampled there make the same choices from the same logits and
    /// the same stream position.
    pub fn sample_logits(
        &mut self,
        logits: &[f32],
        params: LlamaSamplingParams,
    ) -> Result<i32> {
        let token = if params.is_greedy() {
            // Greedy is penalised too. A temperature-zero loop is the worst
            // kind — nothing random can ever break it — so the one path that
            // most needs the penalty is not the one to leave out.
            match penalty_window(params, self.recent()) {
                Some(penalties) => argmax_penalized(logits, &penalties)?,
                None => argmax_token_id(logits)?,
            }
        } else {
            let distribution = if MISTRAL_SAMPLING.get() {
                let spec = weigh_spec(params, self.recent());
                sampler::finish(&mistral_weights(logits, &spec)?, &spec)?
            } else {
                host_distribution(logits, params, self.recent())?
            };
            draw(&distribution, &mut self.rng)?
        };
        self.remember(token, params);
        Ok(token)
    }

    /// How a forward hands back the row this stream samples next: raw for a
    /// greedy stream, which takes an argmax, otherwise weighed.
    pub(crate) fn readout(&self, params: LlamaSamplingParams) -> RowReadout {
        if params.is_greedy() {
            RowReadout::Logits
        } else {
            RowReadout::Weights(weigh_spec(params, self.recent()))
        }
    }

    /// Draw one token from a row read back as [`Self::readout`] asked,
    /// advancing this stream: the token [`Self::sample_logits`] draws from
    /// that row's logits.
    pub(crate) fn sample_row(&mut self, row: RowOut, params: LlamaSamplingParams) -> Result<i32> {
        match row {
            RowOut::Logits(logits) => self.sample_logits(&logits, params),
            RowOut::Weights(_) if params.is_greedy() => {
                Err(LlamaError::format("a greedy row came back weighed"))
            }
            RowOut::Weights(weights) => {
                let distribution = sampler::finish(&weights, &weigh_spec(params, self.recent()))?;
                let token = draw(&distribution, &mut self.rng)?;
                self.remember(token, params);
                Ok(token)
            }
        }
    }
}

/// Deterministic per-session RNG so a seed reproduces a run exactly.
#[derive(Clone, Copy, Debug)]
struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f32(&mut self) -> f32 {
        // 24 mantissa bits -> [0, 1)
        (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32
    }
}

/// The sampler's row spec for `params` under the penalty window `recent`.
/// See [`crate::sampler`] for what it defines.
fn weigh_spec(params: LlamaSamplingParams, recent: &[i32]) -> WeighSpec {
    let penalties = penalty_window(params, recent)
        .map(|window| {
            window
                .into_iter()
                .filter_map(|(token, penalty)| u32::try_from(token).ok().map(|token| (token, penalty)))
                .collect()
        })
        .unwrap_or_default();
    WeighSpec::new(params.temperature, params.top_k, params.top_p, penalties)
}

/// The specs of one lane's verify rows: row `i` is shaped by the window
/// `recent ++ [first] ++ drafts[..i]`, the tokens it follows.
fn round_specs(
    params: LlamaSamplingParams,
    recent: &[i32],
    first: i32,
    drafts: &[i32],
) -> Vec<WeighSpec> {
    let mut window: Vec<i32> = recent.to_vec();
    window.push(first);
    let mut specs = Vec::with_capacity(drafts.len() + 1);
    for index in 0..=drafts.len() {
        specs.push(weigh_spec(params, &window));
        if let Some(&drafted) = drafts.get(index) {
            window.push(drafted);
        }
    }
    specs
}

/// The distribution a host logit row samples from.
fn host_distribution(
    logits: &[f32],
    params: LlamaSamplingParams,
    recent: &[i32],
) -> Result<Distribution> {
    sampler::distribution(logits, &weigh_spec(params, recent))
}

/// One draw from `distribution`, advancing `rng`.
fn draw(distribution: &Distribution, rng: &mut Xorshift64) -> Result<i32> {
    let token = distribution.draw(rng.next_f32())?;
    i32::try_from(token).map_err(|_| LlamaError::format("sampled token does not fit in i32"))
}

/// The weights of a row that was read back weighed.
fn weighed(out: RowOut) -> Result<RowWeights> {
    match out {
        RowOut::Weights(weights) => Ok(weights),
        RowOut::Logits(_) => Err(LlamaError::format("a sampled row came back as raw logits")),
    }
}

/// Push the tokens a generation keeps returning to back down the logit row.
///
/// This is the ONLY thing standing between a thinking model at long context
/// and a reply that runs to the token cap. A 27B at Q4 given a conversation
/// full of ids and measurements will, often enough to matter, stop reading its
/// context and start CONTINUING A PATTERN instead — the counting babble a
/// player sees as `1.1.1.1..4.23.23.4.234.24`. The loop is self-reinforcing:
/// every repetition makes the next repetition likelier, so once it starts,
/// temperature and nucleus sampling cannot end it, and the box's own telemetry
/// shows why — a looping turn verifies at acceptance 0.96 against 0.44-0.68 for
/// ordinary prose, because a loop is the easiest thing in the world to predict.
/// Qwen's own guidance for quantised 3.x is a presence penalty for exactly this
/// symptom.
///
/// Both penalties are the OpenAI shape — flat for presence, per-occurrence for
/// frequency — subtracted from the raw logit before temperature, so the
/// strength means the same thing whatever the temperature is.
///
/// It never copies the logit row. At most `penalty_last_n` entries change, so
/// the sampler is handed those and subtracts them where it already reads the
/// row, on the host or on the device.
///
/// Returns `None` when nothing is configured, which is the whole feature
/// switched off with no work done at all.
fn penalty_window(params: LlamaSamplingParams, recent: &[i32]) -> Option<BTreeMap<usize, f32>> {
    if !params.penalises() || recent.is_empty() {
        return None;
    }
    let window = recent.len().min(params.penalty_last_n);
    let mut counts: BTreeMap<usize, f32> = BTreeMap::new();
    for &token in &recent[recent.len() - window..] {
        // An id that is not a vocabulary index is ignored rather than fatal.
        // The window is fed from committed token ids, and taking a lane down
        // mid-conversation over one odd value would be a far worse failure
        // than declining to penalise it.
        let Ok(index) = usize::try_from(token) else {
            continue;
        };
        *counts.entry(index).or_insert(0.0) += 1.0;
    }
    let mut out: BTreeMap<usize, f32> = BTreeMap::new();
    for (index, count) in counts {
        let penalty = params.presence_penalty + params.frequency_penalty * count;
        if penalty != 0.0 {
            out.insert(index, penalty);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Greedy's answer under the same penalties, without materialising a penalised
/// row. The penalties only ever LOWER a logit, so the winner is either the best
/// entry outside the window or the best penalised entry inside it, and both are
/// found in one pass plus a walk of at most `penalty_last_n` entries.
fn argmax_penalized(logits: &[f32], penalties: &BTreeMap<usize, f32>) -> Result<i32> {
    let mut best: Option<(usize, f32)> = None;
    for (index, &logit) in logits.iter().enumerate() {
        if logit.is_nan() {
            continue;
        }
        let value = logit - penalties.get(&index).copied().unwrap_or(0.0);
        if best.is_none_or(|(_, seen)| value > seen) {
            best = Some((index, value));
        }
    }
    let (index, _) = best.ok_or_else(|| LlamaError::format("logits contain no finite value"))?;
    i32::try_from(index).map_err(|_| LlamaError::format("sampled token does not fit in i32"))
}

/// MTP speculative decoding: draft with the `blk.N` nextn head, verify the
/// whole draft in one batched forward, keep the longest matching prefix.
///
/// The hard part of a hybrid model is undoing a rejected draft: the 48
/// GatedDeltaNet layers carry a recurrent state that the verify batch has
/// already advanced past the rejection point. The verify graph therefore runs
/// its recurrent scan one token at a time and parks the state after every
/// token in its own cache row, so "roll back to the accepted position" is a
/// change of the row the next step resumes from — no second forward, no
/// state copy. Attention needs nothing: its writes are index-addressed, so
/// rejected rows are simply overwritten and masked out meanwhile.
impl LlamaSession {
    /// Draft/accept counters, or `None` when speculative decoding is off.
    pub fn speculative_stats(&self) -> Option<SpeculativeStats> {
        self.mtp.map(|mtp| SpeculativeStats {
            drafted: mtp.drafted,
            accepted: mtp.accepted,
            rounds: mtp.rounds,
            draft_nanos: mtp.draft_nanos,
            verify_nanos: mtp.verify_nanos,
            catchup_nanos: mtp.catchup_nanos,
            weighed_rows: mtp.weighed_rows,
            wide_rows: mtp.wide_rows,
        })
    }

    /// True when this session runs speculative decoding.
    pub fn speculative_enabled(&self) -> bool {
        self.mtp.is_some()
    }

    /// True when the draft head reads a restricted `.draftvocab` LM head.
    ///
    /// It is a ~3.3x cheaper draft forward at identical acceptance, which is
    /// the term that decides whether a deeper batched round pays — so the
    /// allocator has to be told which head it is costing, not assume the
    /// expensive one.
    pub fn has_restricted_draft_head(&self) -> bool {
        self.draft_vocab.is_some()
    }

    /// The driver's name for the device this session decodes on
    /// (`"NVIDIA RTX PRO <n> Blackwell Workstation Edition"`,
    /// `"NVIDIA GeForce RTX <n>"`), or `"metal"`.
    ///
    /// The allocator's step-cost curve is a per-card measurement, and the two
    /// cards in service differ by ~1.8x on the term that decides draft depth;
    /// this is what lets it pick the curve for the card it is actually on.
    pub fn device_name(&self) -> String {
        let h = match &self.engine {
            SessionEngine::Hybrid(h) => h,
            SessionEngine::NemoChonk(rt) => return rt.device_name(),
        };
        match h.graphs.shared_runtime.features() {
            crate::exec::ExecFeatures::Cuda(features) => features.device_name,
            crate::exec::ExecFeatures::Metal(_) => "metal".to_string(),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            crate::exec::ExecFeatures::Vulkan(features) => features.name,
        }
    }

    /// Live recurrent row currently held by the session's solo path.
    pub fn live_state_offset(&self) -> usize {
        usize::try_from(self.live_state_row()).unwrap_or(0)
    }

    /// Assign the solo path's live row and exclusive rollback checkpoint rows
    /// checked out from a [`crate::slots::RecurrentCheckpointBank`].
    ///
    /// Guarantees solo speculative rounds never touch any parked slot's pinned
    /// recurrent row while rotating checkpoints in O(1).
    pub fn set_solo_checkpoint_rows(
        &mut self,
        live_row: usize,
        pool_rows: Vec<usize>,
    ) -> Result<()> {
        let total_rows = self.recurrent_arena_rows();
        if live_row >= total_rows {
            return Err(LlamaError::format(format!(
                "solo live row {live_row} exceeds {total_rows}-row recurrent arena"
            )));
        }
        for (i, &row) in pool_rows.iter().enumerate() {
            if row >= total_rows || row == live_row || pool_rows[..i].contains(&row) {
                return Err(LlamaError::format(format!(
                    "invalid solo checkpoint pool {pool_rows:?} for live row {live_row} in {total_rows}-row arena"
                )));
            }
        }
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.state_row = i32::try_from(live_row)
                .map_err(|_| LlamaError::format("solo live row does not fit in i32"))?;
        }
        self.solo_checkpoint_rows = pool_rows;
        Ok(())
    }

    /// Currently configured exclusive solo rollback checkpoint rows.
    pub fn solo_checkpoint_rows(&self) -> &[usize] {
        &self.solo_checkpoint_rows
    }

    /// Pick `per_lane` exclusive write rows for a solo verify batch without
    /// overwriting the current live row.
    fn solo_verify_write_rows(&self, per_lane: usize) -> Result<Vec<usize>> {
        if self.solo_checkpoint_rows.len() < per_lane {
            return Err(LlamaError::format(format!(
                "solo checkpoint pool has {} rows, need {per_lane} for verify batch",
                self.solo_checkpoint_rows.len()
            )));
        }
        Ok(self.solo_checkpoint_rows[..per_lane].to_vec())
    }

    /// Commit solo checkpoint `write_rows[commit]` in O(1) by rotating the
    /// previous live row back into `solo_checkpoint_rows`.
    fn commit_solo_checkpoint_row(&mut self, write_rows: &[usize], commit: usize) -> Result<usize> {
        let &winner = write_rows.get(commit).ok_or_else(|| {
            LlamaError::format(format!(
                "solo commit index {commit} out of range 0..{}",
                write_rows.len()
            ))
        })?;
        let old = self.live_state_offset();
        if let Some(pos) = self.solo_checkpoint_rows.iter().position(|&r| r == winner) {
            if old != winner {
                self.solo_checkpoint_rows[pos] = old;
            }
        }
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.state_row = i32::try_from(winner)
                .map_err(|_| LlamaError::format("speculative checkpoint row does not fit in i32"))?;
        }
        Ok(winner)
    }

    /// Tokens of the session's own history the DRAFT head's KV holds.
    ///
    /// Lags the model's fill until a catch-up runs. Carried across the same
    /// handover as [`live_state_offset`](Self::live_state_offset): a slot that
    /// under-reports it makes the draft head re-ingest the whole conversation,
    /// and one that over-reports it leaves the draft head conditioned on tokens
    /// it never read.
    pub fn draft_head_fill(&self) -> usize {
        self.mtp.map(|mtp| mtp.mtp_filled).unwrap_or(0)
    }

    /// Sample `max_new_tokens` tokens as ONE self-contained generation: the
    /// RNG stream starts at `params.seed` and ends with the call.
    ///
    /// Decoding a reply in several chunks is therefore **not** a loop over this
    /// method — that restarts the stream at every chunk boundary. Seed a
    /// [`LlamaSamplerState`] once and loop over
    /// [`continue_sampled_with`](Self::continue_sampled_with) instead.
    pub fn continue_sampled(
        &mut self,
        max_new_tokens: usize,
        params: LlamaSamplingParams,
    ) -> Result<LlamaGeneration> {
        let mut state = LlamaSamplerState::new(params.seed);
        self.continue_sampled_with(max_new_tokens, params, &mut state)
    }

    /// Sample `max_new_tokens` tokens, continuing the caller's RNG stream.
    ///
    /// With speculation on this uses proper speculative rejection sampling
    /// (accept draft `x` with probability `min(1, p(x)/q(x))`, otherwise draw
    /// from the normalised residual `max(0, p - q)`), so the output
    /// distribution is exactly the one the non-speculative sampler would
    /// produce.
    ///
    /// `params.seed` is ignored here — the stream lives in `state`, which the
    /// caller seeds once per generation. Chunking a generation across several
    /// calls with the same `state` yields exactly the token sequence one big
    /// call would have produced.
    pub fn continue_sampled_with(
        &mut self,
        max_new_tokens: usize,
        params: LlamaSamplingParams,
        state: &mut LlamaSamplerState,
    ) -> Result<LlamaGeneration> {
        if params.is_greedy() {
            return self.continue_greedy(max_new_tokens);
        }
        if self.mtp.is_some() {
            return self.continue_sampled_speculative(max_new_tokens, params, state);
        }

        let mut token_ids = Vec::with_capacity(max_new_tokens);
        let mut stop_reason = LlamaStopReason::MaxNewTokens;
        for _ in 0..max_new_tokens {
            let logits = self.last_logits().ok_or_else(|| {
                LlamaError::format("session has no logits yet; append context tokens first")
            })?;
            let distribution = if self.model.nemochonk.is_some() {
                let spec = weigh_spec(params, state.recent());
                sampler::finish(&mistral_weights(logits, &spec)?, &spec)?
            } else {
                host_distribution(logits, params, state.recent())?
            };
            let next_token = draw(&distribution, &mut state.rng)?;
            if let Some(reason) = self.stop_reason_for(next_token) {
                stop_reason = reason;
                break;
            }
            self.append_token(next_token)?;
            state.remember(next_token, params);
            token_ids.push(next_token);
        }
        Ok(LlamaGeneration {
            text: self.decode_generated(&token_ids)?,
            token_ids,
            stop_reason,
        })
    }

    fn continue_sampled_speculative(
        &mut self,
        max_new_tokens: usize,
        params: LlamaSamplingParams,
        state: &mut LlamaSamplerState,
    ) -> Result<LlamaGeneration> {
        let mut token_ids = Vec::with_capacity(max_new_tokens);
        let mut stop_reason = LlamaStopReason::MaxNewTokens;
        while token_ids.len() < max_new_tokens {
            let remaining = max_new_tokens - token_ids.len();
            if let Some(reason) =
                self.speculative_round_sampled(&mut token_ids, remaining, params, state)?
            {
                stop_reason = reason;
                break;
            }
        }
        Ok(LlamaGeneration {
            text: self.decode_generated(&token_ids)?,
            token_ids,
            stop_reason,
        })
    }

    /// One speculative round under sampling. Same state machinery as the
    /// greedy round; only the accept test differs.
    fn speculative_round_sampled(
        &mut self,
        out: &mut Vec<i32>,
        remaining: usize,
        params: LlamaSamplingParams,
        state: &mut LlamaSamplerState,
    ) -> Result<Option<LlamaStopReason>> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("speculative round without an MTP head"))?;
        self.flush_mtp_prefill(true)?;

        let first = {
            let logits = self.last_logits().ok_or_else(|| {
                LlamaError::format("session has no logits yet; append context tokens first")
            })?;
            let distribution = host_distribution(logits, params, state.recent())?;
            draw(&distribution, &mut state.rng)?
        };
        if let Some(reason) = self.stop_reason_for(first) {
            return Ok(Some(reason));
        }

        let start = self.token_ids.len();
        let draft_max = mtp
            .draft_max
            .min(remaining.saturating_sub(1))
            .min(self.max_context.saturating_sub(start + 1));

        // Draft under the SAME sampling transform as the target, so the
        // acceptance ratio `p/q` is the standard one and the residual is a
        // valid distribution.
        let mut drafts = Vec::with_capacity(draft_max);
        let mut draft_probs: Vec<Vec<(u32, f32)>> = Vec::with_capacity(draft_max);
        let mut token = first;
        for step in 0..draft_max {
            let position = start + step;
            let read_row = if step == 0 {
                if start == 0 {
                    self.carry_zero_row(&mtp)
                } else {
                    ((start - 1) % mtp.carry_ring) as i32
                }
            } else {
                self.carry_scratch_row(&mtp)
            };
            let started = std::time::Instant::now();
            let draft_spec = weigh_spec(params, &[]);
            let mut rows = self.run_mtp_draft_rows(
                token,
                position,
                read_row,
                &[RowReadout::Weights(draft_spec.clone())],
            )?;
            if let Some(mtp) = self.mtp.as_mut() {
                mtp.draft_nanos += started.elapsed().as_nanos() as u64;
            }
            let weights = weighed(rows.pop().ok_or_else(|| {
                LlamaError::format("a draft step returned no row")
            })?)?;
            let distribution = sampler::finish(&weights, &draft_spec)?;
            let (drafted, proposal) = self.draft_proposal(&distribution, &mut state.rng)?;
            token = drafted;
            drafts.push(token);
            draft_probs.push(proposal);
        }

        let mut batch = Vec::with_capacity(drafts.len() + 1);
        batch.push(first);
        batch.extend_from_slice(&drafts);
        // The penalty window advances WITHIN the round. The target row at
        // position `i` is the distribution for the token that follows `first`
        // and `drafts[..i]`, so those tokens belong in the window that shapes
        // it — exactly as they would if the round had been i+1 separate decode
        // steps. Speculation is not allowed to change the distribution it
        // samples from, and the part of that distribution the penalty owns is
        // no exception. Row `i` is only read once `drafts[..i]` were all
        // accepted, so its window is known before the verify runs.
        let specs = round_specs(params, state.recent(), first, &drafts);
        let readout: Vec<RowReadout> = specs.iter().cloned().map(RowReadout::Weights).collect();
        let write_rows = self.solo_verify_write_rows(batch.len())?;
        let started = std::time::Instant::now();
        let rows = self.run_verify_rows(&batch, &write_rows, &readout)?;
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.verify_nanos += started.elapsed().as_nanos() as u64;
        }
        let rows = rows.into_iter().map(weighed).collect::<Result<Vec<_>>>()?;
        let vocab_size = rows.first().map(|row| row.vocab).unwrap_or(0);

        let mut accepted = 0usize;
        let mut bonus = None;
        for index in 0..drafts.len() {
            let target = sampler::finish(&rows[index], &specs[index])?;
            let drafted = drafts[index] as u32;
            let q = draft_probs[index]
                .iter()
                .find(|(token, _)| *token == drafted)
                .map(|(_, probability)| *probability)
                .unwrap_or(0.0);
            let ratio = speculative_acceptance(target.prob(drafted), q);
            if state.rng.next_f32() < ratio {
                accepted += 1;
                continue;
            }
            // Rejected: draw the replacement from the normalised residual so
            // the overall distribution stays exactly `p`.
            let residual = target.residual(&draft_probs[index]);
            bonus = Some(draw(&residual, &mut state.rng)?);
            break;
        }
        let bonus = match bonus {
            Some(token) => token,
            None => {
                let target = sampler::finish(&rows[accepted], &specs[accepted])?;
                draw(&target, &mut state.rng)?
            }
        };

        let mut commit = accepted;
        let mut stop_reason = None;
        for (index, &drafted) in drafts[..accepted].iter().enumerate() {
            if let Some(reason) = self.stop_reason_for(drafted) {
                commit = index;
                stop_reason = Some(reason);
                break;
            }
        }

        let committed = &batch[..=commit];
        self.token_ids.extend_from_slice(committed);
        self.rope_pos_next += committed.len() as i64;
        out.extend_from_slice(committed);
        // Only what the round KEPT enters the window. Drafts that were
        // rejected, and the bonus token that has not been committed yet, were
        // never part of the reply.
        for &token in committed {
            state.remember(token, params);
        }
        // The next round samples `first` from these logits; when the whole
        // draft was consumed the bonus token is already drawn, so feed it as a
        // one-hot to keep the two paths on one code path.
        self.last_run = Some(HybridDecodeRun {
            hidden: Vec::new(),
            logits: one_hot_logits(bonus, vocab_size)?,
            n_tokens: 1,
            hidden_size: 0,
            vocab_size,
            selected_experts: Vec::new(),
        });

        self.commit_solo_checkpoint_row(&write_rows, commit)?;
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.drafted += drafts.len() as u64;
            mtp.accepted += accepted as u64;
            mtp.rounds += 1;
            mtp.mtp_filled = (start + 1).min(start + committed.len());
        }

        if stop_reason.is_none() {
            if let Some(reason) = self.stop_reason_for(bonus) {
                return Ok(Some(reason));
            }
        }
        Ok(stop_reason)
    }

    fn continue_greedy_speculative(&mut self, max_new_tokens: usize) -> Result<LlamaGeneration> {
        let mut token_ids = Vec::with_capacity(max_new_tokens);
        let mut stop_reason = LlamaStopReason::MaxNewTokens;

        while token_ids.len() < max_new_tokens {
            let remaining = max_new_tokens - token_ids.len();
            if let Some(reason) = self.speculative_round(&mut token_ids, remaining)? {
                stop_reason = reason;
                break;
            }
        }

        Ok(LlamaGeneration {
            text: self.decode_generated(&token_ids)?,
            token_ids,
            stop_reason,
        })
    }

    /// One speculative round. Appends the committed tokens to `out` and
    /// returns a stop reason when generation should end.
    fn speculative_round(
        &mut self,
        out: &mut Vec<i32>,
        remaining: usize,
    ) -> Result<Option<LlamaStopReason>> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("speculative round without an MTP head"))?;
        self.flush_mtp_prefill(true)?;

        let first = self.greedy_candidate()?;
        if let Some(reason) = self.stop_reason_for(first) {
            return Ok(Some(reason));
        }

        let start = self.token_ids.len();
        // Never draft past the context wall or past what the caller still
        // wants; `+1` accounts for the bonus token the verify always yields.
        let draft_max = mtp
            .draft_max
            .min(remaining.saturating_sub(1))
            .min(self.max_context.saturating_sub(start + 1));

        let mut drafts = Vec::with_capacity(draft_max);
        let mut token = first;
        for step in 0..draft_max {
            let position = start + step;
            let read_row = if step == 0 {
                if start == 0 {
                    self.carry_zero_row(&mtp)
                } else {
                    ((start - 1) % mtp.carry_ring) as i32
                }
            } else {
                self.carry_scratch_row(&mtp)
            };
            let started = std::time::Instant::now();
            token = self.run_mtp_draft_step(token, position, read_row)?;
            if let Some(mtp) = self.mtp.as_mut() {
                mtp.draft_nanos += started.elapsed().as_nanos() as u64;
            }
            drafts.push(token);
        }

        let mut batch = Vec::with_capacity(drafts.len() + 1);
        batch.push(first);
        batch.extend_from_slice(&drafts);
        let write_rows = self.solo_verify_write_rows(batch.len())?;
        let started = std::time::Instant::now();
        let run = self.run_verify_batch(&batch, &write_rows)?;
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.verify_nanos += started.elapsed().as_nanos() as u64;
        }

        let vocab_size = run.vocab_size;
        if vocab_size == 0 || run.logits.len() != vocab_size * batch.len() {
            return Err(LlamaError::format(format!(
                "speculative verify produced {} logits for {} rows of vocab {}",
                run.logits.len(),
                batch.len(),
                vocab_size
            )));
        }
        let row = |index: usize| &run.logits[index * vocab_size..(index + 1) * vocab_size];

        let mut accepted = 0usize;
        let mut next_token = argmax_token_id(row(0))?;
        while accepted < drafts.len() && drafts[accepted] == next_token {
            accepted += 1;
            next_token = argmax_token_id(row(accepted))?;
        }

        // A stop token inside the accepted run truncates the commit; the
        // caches are left advanced but nothing reads past `token_ids`.
        let mut commit = accepted;
        let mut stop_reason = None;
        for (index, &drafted) in drafts[..accepted].iter().enumerate() {
            if let Some(reason) = self.stop_reason_for(drafted) {
                commit = index;
                stop_reason = Some(reason);
                break;
            }
        }

        let committed = &batch[..=commit];
        self.token_ids.extend_from_slice(committed);
        self.rope_pos_next += committed.len() as i64;
        out.extend_from_slice(committed);
        self.last_run = Some(HybridDecodeRun {
            hidden: Vec::new(),
            logits: row(commit).to_vec(),
            n_tokens: 1,
            hidden_size: run.hidden_size,
            vocab_size,
            selected_experts: Vec::new(),
        });

        self.commit_solo_checkpoint_row(&write_rows, commit)?;
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.drafted += drafts.len() as u64;
            mtp.accepted += accepted as u64;
            mtp.rounds += 1;
            // The draft head already wrote KV for every drafted position, but
            // only position `start` used the main model's hidden state; the
            // rest chained off the draft head's own output. Re-running the
            // accepted tail through the prefill hook restores llama.cpp's
            // exact conditioning.
            mtp.mtp_filled = (start + 1).min(start + committed.len());
        }

        Ok(stop_reason)
    }

    /// One autoregressive draft step through the nextn block, greedy.
    fn run_mtp_draft_step(&mut self, token: i32, position: usize, read_row: i32) -> Result<i32> {
        let logits = self.run_mtp_draft_logits(token, position, read_row)?;
        let drafted = argmax_token_id(&logits)?;
        self.draft_token(drafted)
    }

    /// Map a draft head output index to a real token id. With a restricted
    /// head the two differ; without one they are the same number.
    fn draft_token(&self, draft_id: i32) -> Result<i32> {
        match self.draft_vocab.as_ref() {
            Some(vocab) => {
                let index = usize::try_from(draft_id).map_err(|_| {
                    LlamaError::format("draft head index does not fit in usize")
                })?;
                vocab.real_token(index)
            }
            None => Ok(draft_id),
        }
    }

    /// The draft proposal as a sparse distribution over REAL token ids. Only
    /// the nucleus is non-zero, so this stays small whether or not the head is
    /// restricted, and the rejection-sampling residual can subtract it from a
    /// full-vocabulary target without materialising a second full vector.
    /// The draft's `q` is deliberately NOT penalised, and that is a
    /// correctness statement rather than an omission. Rejection sampling emits
    /// exactly the target `p` for ANY proposal distribution `q` — `q` only
    /// decides how often a draft survives. Penalising here would mean mapping
    /// the recent REAL token ids back through a restricted draft vocabulary,
    /// which is a second place for that mapping to be wrong, in exchange for
    /// nothing the output distribution can see. What it costs is acceptance,
    /// and only while a penalty is actively biting: the drafter proposes the
    /// token the loop wants, the penalised target rejects it, and the round
    /// commits the replacement. That is the loop being broken, priced
    /// correctly.
    fn draft_proposal(
        &self,
        distribution: &Distribution,
        rng: &mut Xorshift64,
    ) -> Result<(i32, Vec<(u32, f32)>)> {
        let drafted = draw(distribution, rng)?;
        let mut sparse = Vec::with_capacity(distribution.entries().len());
        for &(index, probability) in distribution.entries() {
            let token = self.draft_token(index as i32)?;
            sparse.push((token as u32, probability));
        }
        Ok((self.draft_token(drafted)?, sparse))
    }

    /// Count rows a forward had weighed, and how many of them came back with
    /// every weight because their nucleus was wider than the candidates.
    fn count_weighed(&mut self, rows: &[RowOut]) {
        if let Some(mtp) = self.mtp.as_mut() {
            for row in rows {
                if let RowOut::Weights(weights) = row {
                    mtp.weighed_rows += 1;
                    mtp.wide_rows += u64::from(weights.all.is_some());
                }
            }
        }
    }

    /// One autoregressive draft step, returning the draft head's logits.
    fn run_mtp_draft_logits(
        &mut self,
        token: i32,
        position: usize,
        read_row: i32,
    ) -> Result<Vec<f32>> {
        let params = self.mtp_draft_graph(position)?;
        let layout = self.mtp_draft_layout(position, read_row)?;
        let h = self.engine.hybrid_mut()?;
        let run =
            h.run_graph(params, &layout, |compiled| {
                compiled.execute_logits_only_with_layout(LogitsProbeInput::TokenIds(&[token]), &layout)
            })?;
        Ok(run.logits)
    }

    /// One autoregressive draft step, its row read back as `readout` asks.
    fn run_mtp_draft_rows(
        &mut self,
        token: i32,
        position: usize,
        read_row: i32,
        readout: &[RowReadout],
    ) -> Result<Vec<RowOut>> {
        let params = self.mtp_draft_graph(position)?;
        let layout = self.mtp_draft_layout(position, read_row)?;
        let on_host = self.config.weigh_on_host;
        let h = self.engine.hybrid_mut()?;
        let rows = h.run_graph(params, &layout, |compiled| compiled.execute_rows_with_layout(
            LogitsProbeInput::TokenIds(&[token]),
            &layout,
            readout,
            on_host,
        ))?;
        self.count_weighed(&rows);
        Ok(rows)
    }

    /// The draft graph a step at `position` runs, compiled.
    fn mtp_draft_graph(&mut self, position: usize) -> Result<SessionGraphParams> {
        let params = SessionGraphParams::mtp_draft(1, self.graph_key_count(position + 1));
        self.ensure_compiled_graph(params)?;
        Ok(params)
    }

    fn mtp_draft_layout(&self, position: usize, read_row: i32) -> Result<HybridDecodeBatchLayout> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("draft step without an MTP head"))?;
        let positions = [i32::try_from(position)
            .map_err(|_| LlamaError::format("draft position does not fit in i32"))?];
        let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
            &positions,
            position + 1,
            &[0],
        )?;
        layout.recurrent_state_rows.clear();
        layout.hidden_read_rows = vec![read_row];
        layout.hidden_write_rows = vec![self.carry_scratch_row(&mtp)];
        Ok(layout)
    }


    /// The verify forward with its rows read back as `readout` asks.
    fn run_verify_rows(
        &mut self,
        tokens: &[i32],
        write_rows: &[usize],
        readout: &[RowReadout],
    ) -> Result<Vec<RowOut>> {
        let tokens_owned = self.token_ids.clone();
        let lane = self.solo_verify_lane(tokens, &tokens_owned)?;
        let checkpoint_rows = [write_rows.to_vec()];
        let rows = self
            .slot_verify(&[lane], Some(&checkpoint_rows), tokens, tokens.len(), Some(readout))?
            .into_rows()?;
        self.count_weighed(&rows);
        Ok(rows)
    }

    /// The verify forward: `tokens.len()` positions, logits for every one.
    fn run_verify_batch(&mut self, tokens: &[i32], write_rows: &[usize]) -> Result<HybridDecodeRun> {
        let batch_size = tokens.len();
        let tokens_owned = self.token_ids.clone();
        let lane = self.solo_verify_lane(tokens, &tokens_owned)?;
        let checkpoint_rows = [write_rows.to_vec()];
        self.run_slot_verify_batch(&[lane], Some(&checkpoint_rows), tokens, batch_size)
    }

    /// The session's own sequence as lane 0 of a verify batch.
    fn solo_verify_lane<'a>(&self, tokens: &[i32], history: &'a [i32]) -> Result<SpecLane<'a>> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("verify batch without an MTP head"))?;
        let first = *tokens
            .first()
            .ok_or_else(|| LlamaError::format("a verify batch needs at least one token"))?;
        self.ensure_capacity(tokens.len())?;
        Ok(SpecLane {
            lane: 0,
            kv_base: 0,
            state_base: 0,
            live_state_offset: usize::try_from(mtp.state_row)
                .map_err(|_| LlamaError::format("committed checkpoint row is negative"))?,
            fill: self.token_ids.len(),
            mtp_filled: mtp.mtp_filled,
            tokens: history,
            first,
        })
    }

    /// Run the draft head over the tokens the main model has already consumed
    /// but the draft head has not, so its KV cache carries the same context.
    /// llama.cpp does this after every ubatch; batching it is much cheaper
    /// because the draft graph's LM head reads ~1 GB of weights per call
    /// whatever the batch size.
    fn flush_mtp_prefill(&mut self, force: bool) -> Result<()> {
        let Some(mtp) = self.mtp else {
            return Ok(());
        };
        let pending = self.token_ids.len().saturating_sub(mtp.mtp_filled);
        if pending == 0 {
            return Ok(());
        }
        // Carry rows are a ring: letting the main model run a full ring ahead
        // would overwrite hidden rows the draft head has not read yet.
        if !force && pending + 1 < mtp.carry_ring {
            return Ok(());
        }
        let started = std::time::Instant::now();
        while self
            .mtp
            .map(|mtp| self.token_ids.len() > mtp.mtp_filled)
            .unwrap_or(false)
        {
            self.run_mtp_prefill_chunk()?;
        }
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.catchup_nanos += started.elapsed().as_nanos() as u64;
        }
        Ok(())
    }

    fn run_mtp_prefill_chunk(&mut self) -> Result<()> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("mtp prefill without an MTP head"))?;
        let start = mtp.mtp_filled;
        let chunk = MTP_PREFILL_CHUNK.min(mtp.carry_ring.saturating_sub(1)).max(1);
        let end = (start + chunk).min(self.token_ids.len());
        let batch_size = end - start;
        let tokens = self.token_ids[start..end].to_vec();
        let positions = (start..end)
            .map(|position| {
                i32::try_from(position)
                    .map_err(|_| LlamaError::format("mtp prefill position does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        // Row `i` consumes the main model's hidden at `i - 1`; the first token
        // of the sequence has none, so it reads the never-written zero row
        // (llama.cpp starts from a zeroed `pending_h`).
        let zero_row = self.carry_zero_row(&mtp);
        let read_rows = (start..end)
            .map(|index| {
                if index == 0 {
                    zero_row
                } else {
                    ((index - 1) % mtp.carry_ring) as i32
                }
            })
            .collect::<Vec<_>>();
        let scratch_row = self.carry_scratch_row(&mtp);
        let params = SessionGraphParams::mtp_draft(batch_size, self.graph_key_count(end));
        self.ensure_compiled_graph(params)?;
        {
            let h = self.engine.hybrid_mut()?;
            let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                &positions,
                end,
                &[(batch_size - 1) as i32],
            )?;
            layout.recurrent_state_rows.clear();
            layout.hidden_read_rows = read_rows;
            layout.hidden_write_rows = vec![scratch_row; batch_size];
            h.run_graph(params, &layout, |compiled| compiled
                .execute_logits_only_with_layout(LogitsProbeInput::TokenIds(&tokens), &layout))?;
        }
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.mtp_filled = end;
        }
        Ok(())
    }

    fn graph_key_count(&self, cache_tokens: usize) -> usize {
        cache_tokens
            .next_multiple_of(GRAPH_KEY_BUCKET)
            .min(self.max_context())
    }
}

/// Tokens per MTP catch-up call. Large enough that a long prompt costs only a
/// handful of the draft head's ~1 GB LM-head reads.
const MTP_PREFILL_CHUNK: usize = 512;

/// What a step or verify forward handed back.
enum Forward {
    Run(HybridDecodeRun),
    Rows(Vec<RowOut>),
}

impl Forward {
    fn into_run(self) -> Result<HybridDecodeRun> {
        match self {
            Self::Run(run) => Ok(run),
            Self::Rows(_) => Err(LlamaError::format("a logits forward came back as rows")),
        }
    }

    fn into_rows(self) -> Result<Vec<RowOut>> {
        match self {
            Self::Rows(rows) => Ok(rows),
            Self::Run(_) => Err(LlamaError::format("a row forward came back as one run")),
        }
    }
}

/// One lane's facts for a batched speculative round.
///
/// Every one of them arrives as an argument, exactly as it does for
/// [`LlamaSession::prefill_slot_chunk`] and [`LlamaSession::step_slots`]. The
/// session keeps its single-sequence state for the solo path and learns
/// nothing about lanes; the durable per-lane facts live where `fill` and the
/// cache bases already live, in the slot table.
///
/// That split is the point. A lane's history, its draft-head fill and its
/// resume row are exactly the things two conversations must not share, and the
/// four bugs this lane has already caught were all one owner short.
#[derive(Clone, Copy, Debug)]
pub struct SpecLane<'a> {
    /// Slot index. Addresses this lane's hidden-carry block, so it must be the
    /// slot's own index and not its position in the batch.
    pub lane: usize,
    /// First absolute attention-cache row the lane owns.
    pub kv_base: usize,
    /// First recurrent-state row the lane owns.
    pub state_base: usize,
    /// Offset INSIDE the lane's recurrent block that the scan resumes from —
    /// the checkpoint its last round committed at.
    pub live_state_offset: usize,
    /// Tokens the lane's attention KV already holds; the within-lane position
    /// its next token takes.
    pub fill: usize,
    /// Tokens the DRAFT head's KV holds for this lane. Lags `fill` until the
    /// catch-up runs, and is per lane for the same reason the ring is.
    pub mtp_filled: usize,
    /// The lane's token history, `fill` long. Only `mtp_filled..fill` is read,
    /// but the slice is the lane's own and is never another lane's.
    pub tokens: &'a [i32],
    /// The token this round starts from: sampled from the lane's own last
    /// logits, by the lane's own stream.
    pub first: i32,
}

/// What a batched speculative round produced for one lane.
#[derive(Clone, Debug, Default)]
pub struct SpecRoundOutcome {
    /// Tokens committed this round, in order. At least one.
    pub committed: Vec<i32>,
    /// The token the lane starts its NEXT round from. Already drawn from this
    /// round's logits by this lane's stream, so nothing has to be re-sampled.
    pub next: i32,
    /// Offset inside the lane's recurrent block the next round resumes from.
    pub live_state_offset: usize,
    /// Draft-head KV fill after the round.
    pub mtp_filled: usize,
    /// Draft tokens proposed and accepted, for the acceptance EMA the
    /// allocator spends columns on.
    pub drafted: usize,
    pub accepted: usize,
    /// Set when a committed token, or the bonus, is a stop token.
    pub stop_reason: Option<LlamaStopReason>,
}

impl LlamaSession {
    /// One speculative round for every lane in `lanes`, at a UNIFORM draft
    /// depth, in one verify batch.
    ///
    /// Uniform because the recurrent scan reshapes the batch as
    /// `[w, n_tokens / n_seqs, n_seqs]`, so every lane in one batch must
    /// contribute the same token count. Per-lane depths would need padded
    /// columns, and a padded column costs exactly the column it is trying to
    /// save — so the allocator picks ONE depth for the step rather than one per
    /// lane. That is a real narrowing of the design's allocator and it is
    /// recorded as such, not slipped in.
    ///
    /// `params[i]` and `samplers[i]` belong to `lanes[i]`. Both are the
    /// caller's: sampling settings ride the request, and an RNG stream that
    /// two lanes shared would make one chat's output depend on when the other
    /// one drew.
    ///
    /// `attention_key_count` is the arena span the graph must cover, from the
    /// slot table — one past the highest occupied absolute row.
    pub fn speculative_round_slots(
        &mut self,
        lanes: &[SpecLane<'_>],
        depth: usize,
        params: &[LlamaSamplingParams],
        samplers: &mut [LlamaSamplerState],
    ) -> Result<Vec<SpecRoundOutcome>> {
        self.speculative_round_slots_with_checkpoints(lanes, None, depth, params, samplers)
    }

    /// Batched speculative round with explicit per-lane verify checkpoint write
    /// rows checked out from a pooled [`crate::slots::RecurrentCheckpointBank`].
    ///
    /// When `checkpoint_rows` is `Some(tables)`, `tables[i]` holds the `depth + 1`
    /// distinct arena rows that lane `i`'s verify checkpoints write into, and
    /// each returned [`SpecRoundOutcome::live_state_offset`] records the winning
    /// checkpoint row relative to `lane.state_base`.
    pub fn speculative_round_slots_with_checkpoints(
        &mut self,
        lanes: &[SpecLane<'_>],
        checkpoint_rows: Option<&[Vec<usize>]>,
        depth: usize,
        params: &[LlamaSamplingParams],
        samplers: &mut [LlamaSamplerState],
    ) -> Result<Vec<SpecRoundOutcome>> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("batched speculative round without an MTP head"))?;
        let width = lanes.len();
        if width == 0 {
            return Err(LlamaError::format(
                "a batched speculative round needs at least one lane",
            ));
        }
        if params.len() != width || samplers.len() != width {
            return Err(LlamaError::format(format!(
                "batched speculative round has {} lanes but {} sampling params and {} streams",
                width,
                params.len(),
                samplers.len()
            )));
        }
        if let Some(tables) = checkpoint_rows {
            if tables.len() != width {
                return Err(LlamaError::format(format!(
                    "batched speculative round has {} lanes but {} checkpoint tables",
                    width,
                    tables.len()
                )));
            }
        }
        if depth > mtp.draft_max {
            return Err(LlamaError::format(format!(
                "batched speculative round asked for depth {} past the session's {}",
                depth, mtp.draft_max
            )));
        }
        let total_recurrent_rows = self.recurrent_arena_rows();
        for (idx, lane) in lanes.iter().enumerate() {
            if lane.tokens.len() != lane.fill {
                return Err(LlamaError::format(format!(
                    "lane {} holds {} tokens but its cache fill is {}",
                    lane.lane,
                    lane.tokens.len(),
                    lane.fill
                )));
            }
            if lane.mtp_filled > lane.fill {
                return Err(LlamaError::format(format!(
                    "lane {} has a draft head ahead of the model: {} > {}",
                    lane.lane, lane.mtp_filled, lane.fill
                )));
            }
            let resume_row = lane.state_base.saturating_add(lane.live_state_offset);
            if resume_row >= total_recurrent_rows {
                return Err(LlamaError::format(format!(
                    "lane {} resumes from row {} past the {}-row recurrent arena",
                    lane.lane, resume_row, total_recurrent_rows
                )));
            }
            if let Some(tables) = checkpoint_rows {
                if tables[idx].len() != depth + 1
                    || tables[idx].iter().any(|&row| row >= total_recurrent_rows)
                {
                    return Err(LlamaError::format(format!(
                        "lane {} checkpoint rows {:?} are invalid for depth {} in {}-row arena",
                        lane.lane, tables[idx], depth, total_recurrent_rows
                    )));
                }
            }
            if lane.fill + depth + 1 > self.max_context {
                return Err(LlamaError::format(format!(
                    "lane {} would run past its {}-token context",
                    lane.lane, self.max_context
                )));
            }
        }

        // The draft head lags the model until this runs, and it lags PER LANE.
        let mut mtp_filled: Vec<usize> = Vec::with_capacity(width);
        for lane in lanes {
            mtp_filled.push(self.catch_up_slot_draft_head(lane)?);
        }

        // Draft: `depth` forwards, each one column per lane, so the draft head
        // reads its ~46 MB restricted LM head once per DEPTH rather than once
        // per lane per depth.
        let mut drafts: Vec<Vec<i32>> = vec![Vec::with_capacity(depth); width];
        let mut draft_probs: Vec<Vec<Vec<(u32, f32)>>> = vec![Vec::with_capacity(depth); width];
        let mut fed: Vec<i32> = lanes.iter().map(|lane| lane.first).collect();
        for step in 0..depth {
            let read_rows: Vec<i32> = lanes
                .iter()
                .map(|lane| {
                    if step > 0 {
                        // The draft chain's own hidden, from this lane's
                        // scratch row. Its own, or one lane would draft on
                        // another's hidden state.
                        self.carry_scratch_row_for(&mtp, lane.lane)
                    } else if lane.fill == 0 {
                        self.carry_zero_row_for(&mtp, lane.lane)
                    } else {
                        self.carry_lane_base(&mtp, lane.lane)
                            + ((lane.fill - 1) % mtp.carry_ring) as i32
                    }
                })
                .collect();
            let draft_specs: Vec<WeighSpec> =
                params.iter().map(|&params| weigh_spec(params, &[])).collect();
            let readout: Vec<RowReadout> =
                draft_specs.iter().cloned().map(RowReadout::Weights).collect();
            let started = std::time::Instant::now();
            let rows = self.run_slot_draft_step(lanes, &fed, step, &read_rows, &readout)?;
            if let Some(mtp) = self.mtp.as_mut() {
                mtp.draft_nanos += started.elapsed().as_nanos() as u64;
            }
            for (index, row) in rows.into_iter().enumerate() {
                let distribution = sampler::finish(&weighed(row)?, &draft_specs[index])?;
                let (drafted, proposal) =
                    self.draft_proposal(&distribution, &mut samplers[index].rng)?;
                fed[index] = drafted;
                drafts[index].push(drafted);
                draft_probs[index].push(proposal);
            }
        }

        // Verify: ONE batch across every lane. Lane `i`'s tokens are
        // `batch[i * per_lane .. (i+1) * per_lane]` — sequence-major, which is
        // the order the recurrent scan reshapes.
        let per_lane = depth + 1;
        let mut batch: Vec<i32> = Vec::with_capacity(width * per_lane);
        for (index, lane) in lanes.iter().enumerate() {
            batch.push(lane.first);
            batch.extend_from_slice(&drafts[index]);
        }
        let mut specs: Vec<WeighSpec> = Vec::with_capacity(width * per_lane);
        for (index, lane) in lanes.iter().enumerate() {
            specs.extend(round_specs(
                params[index],
                samplers[index].recent(),
                lane.first,
                &drafts[index],
            ));
        }
        let readout: Vec<RowReadout> = specs.iter().cloned().map(RowReadout::Weights).collect();
        let started = std::time::Instant::now();
        let rows = self
            .slot_verify(lanes, checkpoint_rows, &batch, per_lane, Some(&readout))?
            .into_rows()?;
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.verify_nanos += started.elapsed().as_nanos() as u64;
        }
        self.count_weighed(&rows);
        let rows = rows.into_iter().map(weighed).collect::<Result<Vec<_>>>()?;

        let mut outcomes = Vec::with_capacity(width);
        for (index, lane) in lanes.iter().enumerate() {
            let span = index * per_lane..(index + 1) * per_lane;
            let lane_write_rows = checkpoint_rows.map(|tables| tables[index].as_slice());
            outcomes.push(self.commit_slot_round(
                lane,
                lane_write_rows,
                &batch[span.clone()],
                &drafts[index],
                &draft_probs[index],
                &rows[span.clone()],
                &specs[span],
                &mut samplers[index],
                params[index],
            )?);
        }
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.rounds += 1;
            for outcome in &outcomes {
                mtp.drafted += outcome.drafted as u64;
                mtp.accepted += outcome.accepted as u64;
            }
        }
        Ok(outcomes)
    }

    /// Accept or reject one lane's drafts and decide what it committed.
    ///
    /// Byte-for-byte the accept test the single-stream round runs; the only
    /// difference is that every piece of state it reads is this lane's.
    #[allow(clippy::too_many_arguments)]
    fn commit_slot_round(
        &self,
        lane: &SpecLane<'_>,
        write_rows: Option<&[usize]>,
        batch: &[i32],
        drafts: &[i32],
        draft_probs: &[Vec<(u32, f32)>],
        rows: &[RowWeights],
        specs: &[WeighSpec],
        sampler: &mut LlamaSamplerState,
        params: LlamaSamplingParams,
    ) -> Result<SpecRoundOutcome> {
        // Row `i` was weighed under this lane's window advanced by `batch[0]`
        // (the token the round starts from) and `drafts[..i]`, exactly as the
        // single-stream path shapes its own.
        let mut accepted = 0usize;
        let mut bonus = None;
        for index in 0..drafts.len() {
            let target = sampler::finish(&rows[index], &specs[index])?;
            let drafted = drafts[index] as u32;
            let q = draft_probs[index]
                .iter()
                .find(|(token, _)| *token == drafted)
                .map(|(_, probability)| *probability)
                .unwrap_or(0.0);
            if sampler.rng.next_f32() < speculative_acceptance(target.prob(drafted), q) {
                accepted += 1;
                continue;
            }
            let residual = target.residual(&draft_probs[index]);
            bonus = Some(draw(&residual, &mut sampler.rng)?);
            break;
        }
        let bonus = match bonus {
            Some(token) => token,
            None => {
                let target = sampler::finish(&rows[accepted], &specs[accepted])?;
                draw(&target, &mut sampler.rng)?
            }
        };

        let mut commit = accepted;
        let mut stop_reason = None;
        for (index, &drafted) in drafts[..accepted].iter().enumerate() {
            if let Some(reason) = self.stop_reason_for(drafted) {
                commit = index;
                stop_reason = Some(reason);
                break;
            }
        }
        if stop_reason.is_none() {
            stop_reason = self.stop_reason_for(bonus);
        }

        let committed = batch[..=commit].to_vec();
        // Only what this lane KEPT enters its window; a rejected draft was
        // never part of this conversation's reply.
        for &token in &committed {
            sampler.remember(token, params);
        }
        let start = lane.fill;
        // The draft head ingested exactly the positions it DRAFTED from:
        // `start .. start + drafts.len()`. Without KV reuse only the first of
        // those is trustworthy — it is `first`, which is always committed —
        // and beyond it the draft chain's own tokens may have been rejected.
        //
        // Bounded by `drafts.len()` rather than assumed to be one. At depth 0
        // the draft head ingested NOTHING, and claiming a position it never
        // saw would leave a hole its next catch-up skips over: the draft head
        // would then be conditioned on a token it never read, and the only
        // symptom is worse proposals.
        let ingested = draft_head_fill_after(drafts.len());
        let live_state_offset = match write_rows {
            Some(rows) => {
                let &winner = rows.get(commit).ok_or_else(|| {
                    LlamaError::format(format!(
                        "lane {} commit index {commit} out of range 0..{}",
                        lane.lane,
                        rows.len()
                    ))
                })?;
                winner.checked_sub(lane.state_base).ok_or_else(|| {
                    LlamaError::format(format!(
                        "lane {} winning row {winner} is below state_base {}",
                        lane.lane, lane.state_base
                    ))
                })?
            }
            None => commit,
        };
        Ok(SpecRoundOutcome {
            live_state_offset,
            mtp_filled: start + ingested,
            drafted: drafts.len(),
            accepted,
            committed,
            next: bonus,
            stop_reason,
        })
    }

    /// Bring one lane's draft-head KV up to its model KV, in chunks.
    ///
    /// Returns the lane's new draft fill. Per lane and never shared: the draft
    /// head's cache lives in the same arena as the model's, at the same
    /// `kv_base`, so a lane catching up against another lane's fill would
    /// ingest its neighbour's tokens.
    fn catch_up_slot_draft_head(&mut self, lane: &SpecLane<'_>) -> Result<usize> {
        let Some(mtp) = self.mtp else {
            return Ok(lane.fill);
        };
        let mut filled = lane.mtp_filled;
        if filled >= lane.fill {
            return Ok(filled);
        }
        let started = std::time::Instant::now();
        while filled < lane.fill {
            let chunk = MTP_PREFILL_CHUNK.min(mtp.carry_ring.saturating_sub(1)).max(1);
            let end = (filled + chunk).min(lane.fill);
            self.run_slot_draft_prefill_chunk(lane, filled, end)?;
            filled = end;
        }
        if let Some(mtp) = self.mtp.as_mut() {
            mtp.catchup_nanos += started.elapsed().as_nanos() as u64;
        }
        Ok(filled)
    }

    /// One draft-head catch-up chunk for a lane: its tokens `start..end`.
    fn run_slot_draft_prefill_chunk(
        &mut self,
        lane: &SpecLane<'_>,
        start: usize,
        end: usize,
    ) -> Result<()> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("draft catch-up without an MTP head"))?;
        let batch = end - start;
        if batch == 0 {
            return Ok(());
        }
        let positions: Vec<i32> = (start..end)
            .map(|position| {
                i32::try_from(position)
                    .map_err(|_| LlamaError::format("draft catch-up position does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let write_indices: Vec<i32> = (start..end)
            .map(|position| {
                i32::try_from(lane.kv_base + position).map_err(|_| {
                    LlamaError::format("draft catch-up cache row does not fit in i32")
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Row `i` consumes the model's hidden at `i - 1`; the lane's first
        // token has none and reads its own never-written zero row.
        let zero_row = self.carry_zero_row_for(&mtp, lane.lane);
        let base = self.carry_lane_base(&mtp, lane.lane);
        let read_rows: Vec<i32> = (start..end)
            .map(|index| {
                if index == 0 {
                    zero_row
                } else {
                    base + ((index - 1) % mtp.carry_ring) as i32
                }
            })
            .collect();
        let scratch_row = self.carry_scratch_row_for(&mtp, lane.lane);
        // Window strictly on this slot's own `(kv_offset, kv_len)` range rather
        // than scanning `0 .. (lane.kv_base + end)` across lower slots' KV rows.
        let kv_window = prefill_kv_window(
            lane.kv_base,
            start,
            batch,
            self.max_context,
            self.attention_arena_rows,
            GRAPH_KEY_BUCKET,
        )?;
        let key_count = kv_window.bucketed_key_count;
        let mut graph_params = SessionGraphParams::mtp_draft(batch, key_count);
        graph_params.attention_key_base = kv_window.kv_offset;
        self.ensure_compiled_graph(graph_params)?;
        let h = self.engine.hybrid_mut()?;
        let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
            &positions,
            key_count,
            &[(batch - 1) as i32],
        )?;
        layout.attention_write_indices = write_indices;
        layout.attention_key_base = kv_window.kv_offset;
        layout.recurrent_state_rows.clear();
        layout.hidden_read_rows = read_rows;
        layout.hidden_write_rows = vec![scratch_row; batch];
        h.run_graph(graph_params, &layout, |compiled| compiled.execute_logits_only_with_layout(
            LogitsProbeInput::TokenIds(&lane.tokens[start..end]),
            &layout,
        ))?;
        Ok(())
    }

    /// One draft step across every lane: `lanes.len()` columns, one logit row
    /// each.
    ///
    /// `fed[i]` is the token lane `i` drafts from, `step` is how far into the
    /// draft chain it is, and `read_rows[i]` is the hidden row it consumes.
    fn run_slot_draft_step(
        &mut self,
        lanes: &[SpecLane<'_>],
        fed: &[i32],
        step: usize,
        read_rows: &[i32],
        readout: &[RowReadout],
    ) -> Result<Vec<RowOut>> {
        let mtp = self
            .mtp
            .ok_or_else(|| LlamaError::format("draft step without an MTP head"))?;
        let width = lanes.len();
        let positions: Vec<i32> = lanes
            .iter()
            .map(|lane| {
                i32::try_from(lane.fill + step)
                    .map_err(|_| LlamaError::format("draft position does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let write_indices: Vec<i32> = lanes
            .iter()
            .map(|lane| {
                i32::try_from(lane.kv_base + lane.fill + step)
                    .map_err(|_| LlamaError::format("draft cache row does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let span = lanes
            .iter()
            .map(|lane| lane.kv_base + lane.fill + step + 1)
            .max()
            .unwrap_or(1);
        let key_count = self.slot_key_count(span)?;
        let graph_params = SessionGraphParams::mtp_draft_batched(width, key_count);
        let on_host = self.config.weigh_on_host;
        self.ensure_compiled_graph(graph_params)?;
        let scratch_rows: Vec<i32> = lanes
            .iter()
            .map(|lane| self.carry_scratch_row_for(&mtp, lane.lane))
            .collect();
        let lower_bounds = slot_lower_bounds(lanes)?;
        let output_ids: Vec<i32> = (0..width)
            .map(|index| {
                i32::try_from(index)
                    .map_err(|_| LlamaError::format("draft output id does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let h = self.engine.hybrid_mut()?;
        let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
            &positions,
            key_count,
            &output_ids,
        )?;
        layout.attention_write_indices = write_indices;
        layout.attention_key_lower_bounds = lower_bounds;
        layout.recurrent_state_rows.clear();
        layout.hidden_read_rows = read_rows.to_vec();
        layout.hidden_write_rows = scratch_rows;
        let rows = h.run_graph(graph_params, &layout, |compiled| compiled.execute_rows_with_layout(
            LogitsProbeInput::TokenIds(fed),
            &layout,
            readout,
            on_host,
        ))?;
        self.count_weighed(&rows);
        Ok(rows)
    }

    /// The verify forward across every lane: `per_lane` positions each, logits
    /// for all of them.
    ///
    /// `batch` is sequence-major — lane `i`'s tokens at
    /// `i * per_lane .. (i+1) * per_lane` — because that is how the recurrent
    /// scan reshapes a batch. The state-row vector is NOT in that order; see
    /// [`checkpointed_state_rows`].
    fn run_slot_verify_batch(
        &mut self,
        lanes: &[SpecLane<'_>],
        checkpoint_rows: Option<&[Vec<usize>]>,
        batch: &[i32],
        per_lane: usize,
    ) -> Result<HybridDecodeRun> {
        self.slot_verify(lanes, checkpoint_rows, batch, per_lane, None)?
            .into_run()
    }

    /// The batched verify forward, its rows read back as `readout` asks, or
    /// as one logits run when `readout` is `None`.
    fn slot_verify(
        &mut self,
        lanes: &[SpecLane<'_>],
        checkpoint_rows: Option<&[Vec<usize>]>,
        batch: &[i32],
        per_lane: usize,
        readout: Option<&[RowReadout]>,
    ) -> Result<Forward> {
        // Guard only: a verify graph exists only alongside a draft head, and
        // the hidden rows below are the draft head's to read.
        self.mtp
            .ok_or_else(|| LlamaError::format("verify batch without an MTP head"))?;
        let width = lanes.len();
        let n_tokens = width * per_lane;
        if batch.len() != n_tokens {
            return Err(LlamaError::format(format!(
                "verify batch has {} tokens for {} lanes of {}",
                batch.len(),
                width,
                per_lane
            )));
        }
        let mut positions = Vec::with_capacity(n_tokens);
        let mut write_indices = Vec::with_capacity(n_tokens);
        let mut hidden_write_rows = Vec::with_capacity(n_tokens);
        for lane in lanes {
            for offset in 0..per_lane {
                positions.push(i32::try_from(lane.fill + offset).map_err(|_| {
                    LlamaError::format("verify position does not fit in i32")
                })?);
                write_indices.push(
                    i32::try_from(lane.kv_base + lane.fill + offset).map_err(|_| {
                        LlamaError::format("verify cache row does not fit in i32")
                    })?,
                );
            }
            hidden_write_rows.extend(self.carry_rows_for_lane_positions(
                lane.lane,
                lane.fill,
                per_lane,
            ));
        }
        let state_rows = match checkpoint_rows {
            Some(write_rows) => {
                let resume_usize: Vec<usize> = lanes
                    .iter()
                    .map(|lane| lane.state_base + lane.live_state_offset)
                    .collect();
                pooled_checkpointed_state_rows(&resume_usize, write_rows, per_lane)?
            }
            None => {
                let resume: Vec<i32> = lanes
                    .iter()
                    .map(|lane| {
                        i32::try_from(lane.state_base + lane.live_state_offset)
                            .map_err(|_| LlamaError::format("lane resume row does not fit in i32"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let bases: Vec<i32> = lanes
                    .iter()
                    .map(|lane| {
                        i32::try_from(lane.state_base)
                            .map_err(|_| LlamaError::format("lane state base does not fit in i32"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                crate::runtime::checkpointed_state_rows(&resume, &bases, per_lane)?
            }
        };
        // Two different key counts, and they are not interchangeable.
        //
        // The GRAPH is compiled at a bucketed width so a long generation does
        // not compile a new graph per token. The LAYOUT carries the EXACT
        // occupancy, because that is what the mask builder is told: keys past
        // it are -inf'd at full graph width. Handing the layout the bucketed
        // number instead would be describing cache rows that are not there.
        // The single-stream path has always passed the exact count here, and
        // this is that behaviour kept rather than re-derived.
        let span = usize::try_from(write_indices.iter().copied().max().unwrap_or(0) + 1)
            .map_err(|_| LlamaError::format("verify span does not fit in usize"))?;
        let key_count = self.slot_key_count(span)?;
        let graph_params = SessionGraphParams::verify_batched(width, n_tokens, key_count);
        self.ensure_compiled_graph(graph_params)?;
        let output_ids: Vec<i32> = (0..n_tokens)
            .map(|index| {
                i32::try_from(index)
                    .map_err(|_| LlamaError::format("verify output id does not fit in i32"))
            })
            .collect::<Result<Vec<_>>>()?;
        let lower_bounds = slot_lower_bounds_per_token(lanes, per_lane)?;
        let on_host = self.config.weigh_on_host;
        let h = self.engine.hybrid_mut()?;
        let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
            &positions,
            span,
            &output_ids,
        )?;
        layout.attention_write_indices = write_indices;
        layout.attention_key_lower_bounds = lower_bounds;
        layout.recurrent_state_rows = state_rows;
        layout.hidden_write_rows = hidden_write_rows;
        let ple_history: &[i32] = if lanes.len() == 1 { lanes[0].tokens } else { &[] };
        crate::qwen4::with_ple_token_history(ple_history, || match readout {
            None => h.run_graph(graph_params, &layout, |compiled| compiled
                .execute_logits_only_with_layout(LogitsProbeInput::TokenIds(batch), &layout))
                .map(Forward::Run),
            Some(readout) => h.run_graph(graph_params, &layout, |compiled| compiled
                .execute_rows_with_layout(LogitsProbeInput::TokenIds(batch), &layout, readout, on_host))
                .map(Forward::Rows),
        })
    }

    /// Bucket an absolute arena span into a compiled graph's key count.
    ///
    /// Against the ARENA, not one slot's context: the span is an absolute row
    /// count across slots. At one slot the arena IS the context, so a solo
    /// session buckets exactly as it does today.
    fn slot_key_count(&self, span: usize) -> Result<usize> {
        if span == 0 {
            return Err(LlamaError::format("a batch must span at least one key"));
        }
        if span > self.attention_arena_rows {
            return Err(LlamaError::format(format!(
                "batch spans {} cache rows past the {}-row arena",
                span, self.attention_arena_rows
            )));
        }
        Ok(span
            .next_multiple_of(GRAPH_KEY_BUCKET)
            .min(self.attention_arena_rows))
    }
}

/// How far the draft head's KV is trustworthy after a round, as a count of
/// positions past the round's start.
///
/// The draft head ingested exactly the positions it DRAFTED from — `drafted`
/// of them. Without KV reuse only the first is trustworthy: that one is
/// `first`, which is always committed, while the draft chain's own tokens may
/// have been rejected.
///
/// Bounded by `drafted` and not assumed to be one. At depth 0 the draft head
/// ingested NOTHING, and claiming a position it never saw leaves a hole its
/// next catch-up skips straight over — after which the draft head is
/// conditioned on a token it never read, and the only symptom is proposals
/// quietly getting worse.
fn draft_head_fill_after(drafted: usize) -> usize {
    drafted.min(1)
}

/// One lower bound per lane, or empty when every lane is at row 0.
///
/// Empty is not an optimisation: an all-zero vector and an absent one take
/// DIFFERENT paths through the mask builder, and only the absent one is the
/// single-sequence path a solo lane must stay on.
fn slot_lower_bounds(lanes: &[SpecLane<'_>]) -> Result<Vec<i32>> {
    if lanes.iter().all(|lane| lane.kv_base == 0) {
        return Ok(Vec::new());
    }
    lanes
        .iter()
        .map(|lane| {
            i32::try_from(lane.kv_base)
                .map_err(|_| LlamaError::format("lane kv_base does not fit in i32"))
        })
        .collect()
}

/// The same bounds, repeated for every token a lane contributes.
fn slot_lower_bounds_per_token(lanes: &[SpecLane<'_>], per_lane: usize) -> Result<Vec<i32>> {
    let bounds = slot_lower_bounds(lanes)?;
    if bounds.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(bounds.len() * per_lane);
    for bound in bounds {
        out.extend(std::iter::repeat(bound).take(per_lane));
    }
    Ok(out)
}

fn resolve_max_context(model: &LlamaModel, config: LlamaSessionConfig) -> Result<u32> {
    let max_context = config.max_context.unwrap_or(model.context_length()?);
    if max_context == 0 {
        return Err(LlamaError::format("session max_context must be at least 1"));
    }
    // Official llama.cpp pads n_ctx to a multiple of 256 under flash attention
    // (GGML_PAD in llama-context.cpp), so n_kv is always ncpsg-aligned and
    // flash-ext never takes its kvpad path — that unaligned path page-faults
    // on M4 at n_q >= 20. The graph-width clamps below (.min(max_context))
    // are the only source of unaligned widths, so padding the session
    // capacity here protects every caller, not just run_bench's pre-pad.
    max_context
        .checked_next_multiple_of(GRAPH_KEY_BUCKET as u32)
        .ok_or_else(|| LlamaError::format("session max_context overflows when padded"))
}

#[allow(clippy::too_many_arguments)]
fn build_runtime_state(
    model: &LlamaModel,
    plan: &ModelExecutionPlan,
    spec: &HybridDecodeSpec,
    spec_mtp: Option<&HybridDecodeSpec>,
    audio: Option<&AudioPrefill>,
    draft_vocab: Option<&DraftVocab>,
    carry_ring: usize,
    // Lanes the carry tensor must hold blocks for. 1 for a single-sequence
    // session, which reproduces the previous allocation exactly.
    carry_lanes: usize,
    context_extra_bytes: usize,
    prompt_batch_capacity: usize,
    scratch_bounds: (usize, usize),
    attention_arena_rows: usize,
    progress: &mut dyn FnMut(&str, f64),
) -> Result<(LoadedGgufWeights, SessionGraphSet)> {
    let kv = KvIdentity::from_specs(spec, spec_mtp);
    // Weights come from a read-only mmap of the gguf (clean file-backed
    // pages, lazy page-in); the fallback is the owned-arena path.
    let mut extra_bytes = context_extra_bytes;
    for attempt in 0..=MAX_GRAPH_RESERVE_RETRIES {
        // Retries re-run this: remapping the same file is cheap, and only
        // a real mapping failure may take the owned-arena fallback.
        progress("load llm mmap", 0.130);
        let mapped_weights = plan.full_weights.map_and_load(&model.gguf, extra_bytes);
        let weight_gb = plan.full_weights.total_bytes as f64 / 1e9;
        let mut weights = match mapped_weights {
            Some(weights) => weights,
            // The owned-arena fallback READS the whole gguf here — 17 GB off
            // disk with nothing else to look at. Say what it is doing and how
            // big it is; the read itself is one bulk call, so this is the
            // finest honest granularity without reaching into the reader.
            None => {
                progress(
                    &format!("load llm read ({weight_gb:.1}GB)"),
                    0.135,
                );
                plan.full_weights
                    .allocate_and_load_with_extra(&model.gguf, extra_bytes)?
            }
        };
        // Binding the GPU backend: CUDA context creation on a cold driver is
        // seconds on its own.
        progress("load llm device", 0.140);
        let shared_runtime = ExecRuntime::new()?;
        progress("load llm cache", 0.145);
        let mut shared_cache =
            allocate_session_cache(&mut weights.ctx, &weights.tensor_ids, spec)?;
        // The draft head is one more attention layer with its own KV cache,
        // plus the hidden-carry tensor both graphs address by name.
        let mut hidden_carry = None;
        let carry = if let Some(mtp) = spec_mtp {
            let mtp_cache =
                allocate_session_cache(&mut weights.ctx, &weights.tensor_ids, mtp)?;
            shared_cache.attention.extend(mtp_cache.attention);
            shared_cache.recurrent.extend(mtp_cache.recurrent);
            let carry_spec = mtp.hidden_carry.as_ref().ok_or_else(|| {
                LlamaError::format("mtp decode spec is missing its hidden carry")
            })?;
            Some((carry_spec, carry_rows_total(carry_ring, carry_lanes)?))
        } else {
            // The Thinker reads back synchronously, so all lanes share one
            // batch of rows. These scratch rows never enter a prefix snapshot.
            audio.and_then(|a| a.tapped.hidden_carry.as_ref().map(|spec| (spec, a.shape.capacity)))
        };
        if let Some((carry_spec, rows)) = carry {
            let carry = weights
                .ctx
                .new_named_tensor(
                    carry_spec.tensor_name.clone(),
                    TensorType::F32,
                    2,
                    &[
                        i64::from(carry_spec.hidden_size),
                        i64::try_from(rows).map_err(
                            |_| LlamaError::format("hidden carry rows do not fit in i64"),
                        )?,
                    ],
                    crate::BufferUsage::State,
                )
                .map_err(LlamaError::format)?;
            weights
                .tensor_ids
                .insert(carry_spec.tensor_name.clone(), carry);
            hidden_carry = Some(carry);
            if let Some(vocab) = draft_vocab {
                build_restricted_draft_head(&mut weights, plan, vocab)?;
            }
        }
        let prompt_batch_capacity = prompt_batch_capacity.max(1);
        // Each reserve BUILDS AND PLANS the whole decode graph to find out how
        // wide it is — 62 layers of it. Two passes, and together they were the
        // bulk of the 20 seconds the bar used to spend frozen at 13%. They are
        // counted so the second one visibly follows the first.
        let reserve_passes = if prompt_batch_capacity > 1 { 2 } else { 1 };
        progress(&format!("load llm reserve 1/{reserve_passes}"), 0.150);
        let mut required_main_buffer_size = shared_runtime
            .reserve_hybrid_decode_main_buffer_size(&weights, spec, Some(&shared_cache), 1, 1)?;
        if prompt_batch_capacity > 1 {
            progress(&format!("load llm reserve 2/{reserve_passes}"), 0.165);
            required_main_buffer_size = required_main_buffer_size.max(
                shared_runtime.reserve_hybrid_decode_main_buffer_size(
                    &weights,
                    spec,
                    Some(&shared_cache),
                    prompt_batch_capacity,
                    1,
                )?,
            );
        }
        if required_main_buffer_size > weights.ctx.mem_size() {
            if attempt < MAX_GRAPH_RESERVE_RETRIES {
                extra_bytes = extra_bytes
                    .checked_add(required_main_buffer_size - weights.ctx.mem_size())
                    .ok_or_else(|| {
                        LlamaError::format("overflow growing session activation reserve")
                    })?;
                continue;
            }
            return Err(LlamaError::format(format!(
                "shared Metal main buffer reserve is too small: got {}, need at least {}",
                weights.ctx.mem_size(),
                required_main_buffer_size
            )));
        }
        progress("load llm upload", 0.18);
        let weight_bytes = weights.ctx.ro_split().max(weights.ctx.used_mem());
        let gb = weight_bytes as f64 / 1e9;
        let scratch_input = RuntimeScratchInput {
            spec, spec_mtp, weights: &plan.full_weights.tensors,
            max_batch: scratch_bounds.0.max(prompt_batch_capacity),
            max_kv_rows: scratch_bounds.1.max(attention_arena_rows),
        };
        let planned_runtime_scratch = shared_runtime.planned_scratch_bytes(&scratch_input)?;
        shared_runtime.reserve_runtime_scratch(&scratch_input)?;
        let shared_buffers = shared_runtime.create_context_buffers_with_progress(
            &weights.ctx,
            &mut |done, total| {
                let denom = if total == 0 { weight_bytes.max(1) } else { total };
                let frac = 0.18 + 0.62 * (done as f64 / denom as f64).clamp(0.0, 1.0);
                progress(
                    &format!("load llm gguf ({:.1}/{:.1}GB)", done as f64 / 1e9, gb.max(0.1)),
                    frac,
                );
            },
        )?;
        // The compile band. Every graph shape built up front gets its own rung
        // across 0.85..0.95 — `compile k/n` — so the phase reads as work with
        // a denominator instead of one label that sits at 85% for a minute.
        // There is one shape today; the loop shape is what keeps the readout
        // honest when a second one is added rather than silently regressing.
        const COMPILE_START: f64 = 0.85;
        const COMPILE_END: f64 = 0.95;
        let compile_total = 1usize;
        let mut compile_done = 0usize;
        let mut compile_tick = |done: usize| {
            let frac = COMPILE_START
                + (COMPILE_END - COMPILE_START) * (done as f64 / compile_total as f64);
            progress(&format!("load llm compile {done}/{compile_total}"), frac);
        };
        compile_tick(0);
        let mut compiled_by_params = BTreeMap::new();
        let build_result = (|| {
            let token_generation = shared_runtime.compile_hybrid_decode(
                &mut weights,
                spec,
                &shared_cache,
                &shared_buffers,
                1,
                1,
                0,
                session_attention_key_count(spec)?,
                1,
            )?;
            compile_done += 1;
            compile_tick(compile_done);
            compiled_by_params.insert(
                (kv, SessionGraphParams::token_generation(session_attention_key_count(spec)?)),
                token_generation,
            );
            Ok::<(), LlamaError>(())
        })();
        match build_result {
            Ok(()) => {
                return Ok((
                    weights,
                    SessionGraphSet {
                        kv,
                        planned_runtime_scratch,
                        shared_runtime,
                        shared_cache,
                        shared_buffers,
                        compiled_by_params,
                        hidden_carry,
                        kv_rows: Default::default(),
                    },
                ));
            }
            Err(err) if attempt < MAX_GRAPH_RESERVE_RETRIES && should_retry_graph_reserve(&err) => {
                extra_bytes = extra_bytes
                    .checked_add(GRAPH_RESERVE_RETRY_BYTES)
                    .ok_or_else(|| {
                        LlamaError::format("overflow growing session activation reserve")
                    })?;
            }
            Err(err) => return Err(err),
        }
    }
    Err(LlamaError::format(
        "session graph reserve retry loop exhausted unexpectedly",
    ))
}

fn should_retry_graph_reserve(err: &LlamaError) -> bool {
    match err {
        LlamaError::Format(msg) => {
            msg.contains("context out of memory allocating")
                || msg.contains("shared Metal main buffer is too small")
        }
        LlamaError::Io(_) | LlamaError::Unsupported(_) => false,
    }
}

fn prompt_batch_capacity(prefill_batch_size: usize, max_context: usize) -> usize {
    prefill_batch_size.max(1).min(max_context.max(1))
}

fn native_scratch_bounds(
    config: LlamaSessionConfig, model_max_context: u32, draft_max: usize,
) -> Result<(usize, usize)> {
    let native_context = (model_max_context as usize).checked_next_multiple_of(GRAPH_KEY_BUCKET)
        .ok_or_else(|| LlamaError::format("native context bucket overflows"))?;
    let lanes = config.max_sequences.max(1) as usize;
    let verify_batch = draft_max.checked_add(1).and_then(|n| n.checked_mul(lanes))
        .ok_or_else(|| LlamaError::format("native verification batch overflows"))?;
    let max_kv_rows = native_context.checked_mul(lanes)
        .ok_or_else(|| LlamaError::format("native attention arena rows overflow"))?;
    Ok((prompt_batch_capacity(config.prefill_batch_size, native_context).max(verify_batch), max_kv_rows))
}

fn planned_weight_bytes(file_size: u64, page_size: Option<usize>, tensor_sum: usize) -> usize {
    page_size
        .and_then(|page| crate::MappedRegion::mapped_len_with_page(file_size, page))
        .unwrap_or(tensor_sum)
}

fn recurrent_row_count(lanes: u32, draft_max: usize) -> Result<u32> {
    let extra = pooled_checkpoint_extra_rows(draft_max);
    u32::try_from(extra)
        .ok()
        .and_then(|extra| lanes.checked_add(extra))
        .ok_or_else(|| LlamaError::format("recurrent row count is too large"))
}

/// Default exclusive rollback rows for the standalone solo path: rows
/// `lanes .. lanes + pooled_checkpoint_extra_rows(draft_max)` (which equals
/// `1..=draft_max+1` at `lanes == 1` and avoids every other slot's home row
/// `1..lanes` on multi-slot sessions).
fn default_solo_checkpoint_rows(lanes: usize, draft_max: usize) -> Vec<usize> {
    let extra = pooled_checkpoint_extra_rows(draft_max);
    if extra == 0 {
        Vec::new()
    } else {
        (lanes..lanes + extra).collect()
    }
}

fn recurrent_bytes_per_row(template: &HybridCacheTemplate, config: LlamaSessionConfig) -> Result<usize> {
    let row_bytes = |ty, width| {
        let width = i64::try_from(width)
            .map_err(|_| LlamaError::format("recurrent row width does not fit in i64"))?;
        ggml_row_size_for_type(ty, width).map_err(LlamaError::format)
    };
    let r = row_bytes(config.recurrent_r_type, template.recurrent_r_width)?;
    let s = row_bytes(config.recurrent_s_type, template.recurrent_s_width)?;
    r.checked_add(s)
        .and_then(|size| size.checked_mul(template.recurrent_layers.len()))
        .ok_or_else(|| LlamaError::format("recurrent row size overflows"))
}

fn plan_from_parts(
    config: LlamaSessionConfig,
    model_max_context: u32,
    weights: usize,
    recurrent_per_row: usize,
    spec: &HybridDecodeSpec,
    spec_mtp: Option<&HybridDecodeSpec>,
    head_bytes: usize,
    backend: ExecBackendKind,
    weight_tensors: &[crate::gguf::GgufTensorInfo],
) -> Result<SessionMemoryPlan> {
    let draft_max = if spec_mtp.is_some() { config.spec_draft_max } else { 0 };
    let rows = recurrent_row_count(config.max_sequences, draft_max)?;
    let mut state = recurrent_per_row.checked_mul(rows as usize)
        .ok_or_else(|| LlamaError::format("recurrent state size overflows"))?;
    if let Some(mtp) = spec_mtp {
        let hidden = mtp.hidden_carry.as_ref()
            .ok_or_else(|| LlamaError::format("mtp decode spec is missing its hidden carry"))?;
        let ring = mtp_carry_ring(config.prefill_batch_size, draft_max, model_max_context as usize);
        let carry = carry_ring_bytes(hidden.hidden_size, ring, config.max_sequences as usize)?;
        state = state.checked_add(carry).and_then(|n| n.checked_add(head_bytes))
            .ok_or_else(|| LlamaError::format("session state size overflows"))?;
    }
    let batch = prompt_batch_capacity(config.prefill_batch_size, model_max_context as usize);
    let (max_batch, max_kv_rows) = native_scratch_bounds(config, model_max_context, draft_max)?;
    let scratch_input = RuntimeScratchInput {
        spec, spec_mtp, weights: weight_tensors, max_batch, max_kv_rows,
    };
    Ok(SessionMemoryPlan {
        runtime_scratch: backend.planned_scratch_bytes(&scratch_input)?,
        model_max_context,
        weights,
        state,
        activations_base: config.extra_activation_bytes,
        attention_kv_per_token: attention_cache_bytes_for_specs(spec, spec_mtp)? / GRAPH_KEY_BUCKET,
        mask_bytes_per_token: mask_bytes_per_token_for_spec(spec, batch)?,
        lanes: config.max_sequences,
    })
}

/// Only the cache allocation includes the scale word. Projection sizes
/// and tensor types for ordinary (unscaled) E4M3 weights stay unchanged.
pub(crate) fn cache_head_width(d: u32, ty: TensorType) -> Result<u32> {
    if ty != TensorType::F8E4M3 {
        return Ok(d);
    }
    if d == 0 || d % 4 != 0 {
        return Err(LlamaError::format("FP8 KV requires whole four-byte words per head"));
    }
    d.checked_add(4).ok_or_else(|| LlamaError::format("FP8 head size overflow"))
}

fn allocate_session_cache(
    ctx: &mut crate::Context,
    tensor_ids: &BTreeMap<String, crate::TensorId>,
    spec: &HybridDecodeSpec,
) -> Result<HybridSharedCacheTensorIds> {
    let mut storage = std::borrow::Cow::Borrowed(spec);
    if spec.layers.iter().any(|l| matches!(l, HybridLayerSpec::Attention { decode, .. }
        if decode.cache.k_type == TensorType::F8E4M3))
    {
        for layer in &mut storage.to_mut().layers {
            let HybridLayerSpec::Attention { decode, .. } = layer else { continue };
            let b = &mut decode.block;
            b.k_head_dim = cache_head_width(b.k_head_dim, decode.cache.k_type)?;
            b.v_head_dim = cache_head_width(b.v_head_dim, decode.cache.v_type)?;
        }
    }
    allocate_hybrid_shared_cache_tensors(ctx, tensor_ids, &storage)
}

fn attention_cache_bytes_for_specs(
    spec: &HybridDecodeSpec,
    spec_mtp: Option<&HybridDecodeSpec>,
) -> Result<usize> {
    let mut total = 0usize;
    let mut seen = BTreeSet::new();
    for layer in spec.layers.iter().chain(spec_mtp.into_iter().flat_map(|mtp| &mtp.layers)) {
        let HybridLayerSpec::Attention { decode, .. } = layer else {
            continue;
        };
        if !seen.insert(decode.cache_layer_index) {
            continue;
        }
        let rows = u64::from(decode.cache.max_context)
            .checked_mul(u64::from(decode.cache.max_sequences))
            .ok_or_else(|| LlamaError::format("attention cache rows overflow"))?;
        for (width, ty) in [
            (
                u64::from(cache_head_width(decode.block.k_head_dim, decode.cache.k_type)?)
                    * u64::from(decode.block.kv_head_count),
                decode.cache.k_type,
            ),
            (
                u64::from(cache_head_width(decode.block.v_head_dim, decode.cache.v_type)?)
                    * u64::from(decode.block.kv_head_count),
                decode.cache.v_type,
            ),
        ] {
            let elements = width
                .checked_mul(rows)
                .ok_or_else(|| LlamaError::format("attention cache elements overflow"))?;
            let bytes = ggml_row_size_for_type(
                ty,
                i64::try_from(elements)
                    .map_err(|_| LlamaError::format("attention elements do not fit in i64"))?,
            )
            .map_err(LlamaError::format)?;
            total = total
                .checked_add(bytes)
                .ok_or_else(|| LlamaError::format("attention cache bytes overflow"))?;
        }
    }
    Ok(total)
}

fn mask_bytes_per_token_for_spec(spec: &HybridDecodeSpec, n_tokens: usize) -> Result<usize> {
    let mut masks = BTreeSet::new();
    let mut total = 0usize;
    for layer in &spec.layers {
        let HybridLayerSpec::Attention { decode, .. } = layer else {
            continue;
        };
        if !decode.block.causal {
            continue;
        }
        if masks.insert(kq_mask_key(&decode.block, n_tokens)) {
            let ty = attention_mask_tensor_type(decode.block.q_head_dim, n_tokens);
            let width = i64::try_from(n_tokens)
                .map_err(|_| LlamaError::format("mask batch size does not fit in i64"))?;
            let bytes = ggml_row_size_for_type(ty, width).map_err(LlamaError::format)?;
            total = total.checked_add(bytes)
                .ok_or_else(|| LlamaError::format("attention mask bytes per token overflow"))?;
        }
    }
    Ok(total)
}

fn attention_cache_bytes_from_spec(spec: &HybridDecodeSpec, mtp: Option<&HybridDecodeSpec>) -> Result<usize> {
    if spec.layers.iter().chain(mtp.into_iter().flat_map(|m| &m.layers)).any(|layer| matches!(layer, HybridLayerSpec::Recurrent { .. })) {
        return Err(LlamaError::unsupported(
            "session cache sizing without a hybrid_cache template is not implemented for recurrent layers",
        ));
    }
    attention_cache_bytes_for_specs(spec, mtp)
}

fn session_attention_key_count(spec: &HybridDecodeSpec) -> Result<usize> {
    for layer in &spec.layers {
        if let HybridLayerSpec::Attention { decode, .. } = layer {
            let max_context = usize::try_from(decode.cache.max_context).map_err(|_| {
                LlamaError::format(format!(
                    "attention max_context {} does not fit in usize",
                    decode.cache.max_context
                ))
            })?;
            // Precompile the first 256-wide decode graph (official min pad),
            // not the 8192 allocation. Wider buckets compile on demand.
            return Ok(GRAPH_KEY_BUCKET.min(max_context).max(1));
        }
    }
    Ok(1)
}

/// Greedy pick: first index of the maximum, NaN-safe and tie-broken to the
/// lower index (llama.cpp's ordering).
///
/// This runs once per generated token over a 248320-entry vocabulary and is
/// several ms with an `Iterator::max_by(total_cmp)` — comparable to a whole
/// decode step on a 32 GB card, and the speculative path pays it once per verify
/// row. A plain loop over `f32` with a NaN guard is ~20x faster and picks the
/// same token.
pub(crate) fn argmax_token_id(logits: &[f32]) -> Result<i32> {
    if logits.is_empty() {
        return Err(LlamaError::format("logit vector was empty"));
    }
    let mut best_index = 0usize;
    let mut best = f32::NEG_INFINITY;
    let mut saw_finite = false;
    for (index, &value) in logits.iter().enumerate() {
        // `>` skips NaN, so the first finite maximum wins and ties keep the
        // lower index, exactly like `max_by(total_cmp)` did.
        if value > best {
            best = value;
            best_index = index;
            saw_finite = true;
        }
    }
    if !saw_finite {
        // All-NaN (or all -inf): fall back to the total order so behaviour
        // matches the old comparator instead of silently returning 0.
        best_index = logits
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(index, _)| index)
            .unwrap_or(0);
    }
    i32::try_from(best_index).map_err(|_| LlamaError::format("argmax index does not fit in i32"))
}

/// Split a multi-row decode run into one logits vector per output row.
fn split_run_logits(run: HybridDecodeRun, rows: usize) -> Result<Vec<Vec<f32>>> {
    let vocab = run.vocab_size;
    if vocab == 0 {
        return Err(LlamaError::format("decode run reported a zero vocabulary"));
    }
    if run.logits.len() < rows * vocab {
        return Err(LlamaError::format(format!(
            "batched decode produced {} logits, need {} for {} slots",
            run.logits.len(),
            rows * vocab,
            rows
        )));
    }
    Ok(run
        .logits
        .chunks(vocab)
        .take(rows)
        .map(|row| row.to_vec())
        .collect())
}

pub(crate) fn collapse_last_token_run(run: HybridDecodeRun) -> Result<HybridDecodeRun> {
    if run.n_tokens <= 1 {
        return Ok(run);
    }

    if run.hidden_size > 0 && run.hidden.len() < run.hidden_size {
        return Err(LlamaError::format(format!(
            "hybrid decode hidden length mismatch: got {}, need at least {}",
            run.hidden.len(),
            run.hidden_size
        )));
    }

    if run.logits.len() < run.vocab_size {
        return Err(LlamaError::format(format!(
            "hybrid decode logits length mismatch: got {}, need at least {}",
            run.logits.len(),
            run.vocab_size
        )));
    }

    let inferred_tokens = if run.vocab_size > 0 && run.logits.len() % run.vocab_size == 0 {
        run.logits.len() / run.vocab_size
    } else if run.hidden_size > 0 && run.hidden.len() % run.hidden_size == 0 {
        run.hidden.len() / run.hidden_size
    } else {
        run.n_tokens
    };
    let logits_start = run.logits.len() - run.vocab_size;
    let hidden = if run.hidden_size > 0 {
        let hidden_start = run.hidden.len() - run.hidden_size;
        run.hidden[hidden_start..].to_vec()
    } else {
        Vec::new()
    };
    let selected_experts = run
        .selected_experts
        .into_iter()
        .map(|(layer_index, experts)| {
            let per_token = experts.len().checked_div(inferred_tokens).unwrap_or(0);
            let experts = if per_token == 0 || per_token * inferred_tokens != experts.len() {
                experts
            } else {
                experts[experts.len() - per_token..].to_vec()
            };
            (layer_index, experts)
        })
        .collect();

    Ok(HybridDecodeRun {
        hidden,
        logits: run.logits[logits_start..].to_vec(),
        n_tokens: 1,
        hidden_size: run.hidden_size,
        vocab_size: run.vocab_size,
        selected_experts,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        argmax_penalized, argmax_token_id, draft_head_fill_after, draw, host_distribution,
        mtp_carry_ring, penalty_window, slot_lower_bounds, slot_lower_bounds_per_token,
        speculative_acceptance, LlamaSamplerState, LlamaSamplingParams, LlamaSession, SpecLane,
        Xorshift64,
    };
    use crate::sampler::Distribution;
    use crate::Result;

    #[test]
    fn nemochonk_min_p_uses_temperature_and_penalized_maximum() -> Result<()> {
        let logits = [2.0, 0.0, -2.6, -2.7];
        let spec = super::WeighSpec::new(0.5, 0, 1.0, vec![(0, 5.0)]);
        let row = super::mistral_weights(&logits, &spec)?;
        let p = crate::sampler::finish(&row, &spec)?.to_dense(4);
        assert_eq!(p[0], 0.0);
        assert_eq!(p[3], 0.0);
        assert!(p[1] > p[2] && p[2] > 0.0);
        Ok(())
    }

    pub(crate) struct TempGguf(pub std::path::PathBuf);

    impl Drop for TempGguf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(crate::DraftVocab::sidecar_path(&self.0));
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(crate) fn inventory_fixture(architecture: crate::LlamaArchitecture) -> Result<TempGguf> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        fn string(buf: &mut Vec<u8>, text: &str) {
            buf.extend_from_slice(&(text.len() as u64).to_le_bytes());
            buf.extend_from_slice(text.as_bytes());
        }

        let arch = architecture.name();
        let moe = architecture == crate::LlamaArchitecture::Qwen35Moe;
        let blocks = if moe { 8 } else { 9 };
        let mut integers = vec![
            ("block_count", blocks),
            ("context_length", 4096),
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
        ];
        if moe {
            integers.extend([
                ("expert_count", 4u32),
                ("expert_used_count", 2),
                ("expert_feed_forward_length", 32),
                ("expert_shared_feed_forward_length", 32),
            ]);
        } else {
            integers.extend([("feed_forward_length", 128), ("nextn_predict_layers", 1)]);
        }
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
            let mut suffixes = vec!["attn_norm.weight", "post_attention_norm.weight"];
            if moe {
                suffixes.extend([
                    "ffn_gate_inp.weight",
                    "ffn_gate_up_exps.weight",
                    "ffn_down_exps.weight",
                    "ffn_gate_inp_shexp.weight",
                    "ffn_gate_shexp.weight",
                    "ffn_up_shexp.weight",
                    "ffn_down_shexp.weight",
                ]);
            } else {
                suffixes.extend(["ffn_gate.weight", "ffn_up.weight", "ffn_down.weight"]);
            }
            if (layer + 1) % 4 == 0 || layer == 8 {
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
            if layer == 8 {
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
        buf.extend_from_slice(&8u32.to_le_bytes()); // STRING
        string(&mut buf, arch);
        for (key, value) in integers {
            string(&mut buf, &format!("{arch}.{key}"));
            buf.extend_from_slice(&4u32.to_le_bytes()); // UINT32
            buf.extend_from_slice(&value.to_le_bytes());
        }
        for (key, value) in floats {
            string(&mut buf, &format!("{arch}.{key}"));
            buf.extend_from_slice(&6u32.to_le_bytes()); // FLOAT32
            buf.extend_from_slice(&value.to_le_bytes());
        }
        string(&mut buf, &format!("{arch}.rope.dimension_sections"));
        buf.extend_from_slice(&9u32.to_le_bytes()); // ARRAY of UINT32
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&4u64.to_le_bytes());
        for value in [8u32; 4] {
            buf.extend_from_slice(&value.to_le_bytes());
        }
        // All tensors alias a single body. Only their GGUF shapes enter the graph planner.
        for name in names {
            let suffix = name.strip_prefix("blk.").and_then(|s| s.split_once('.'))
                .map_or(name.as_str(), |(_, suffix)| suffix);
            let dims: &[u64] = match suffix {
                "token_embd.weight" | "output.weight" | "nextn.shared_head_head.weight" => &[64, 32],
                "output_norm.weight" | "attn_norm.weight" | "post_attention_norm.weight"
                | "nextn.enorm.weight" | "nextn.hnorm.weight" => &[64],
                "attn_q_norm.weight" | "attn_k_norm.weight" | "ssm_norm.weight" => &[32],
                "attn_q.weight" | "attn_qkv.weight" | "ffn_gate.weight" | "ffn_up.weight" => &[64, 128],
                "attn_k.weight" | "attn_v.weight" | "ffn_gate_shexp.weight" | "ffn_up_shexp.weight" => &[64, 32],
                "attn_output.weight" | "attn_gate.weight" | "ssm_out.weight" => &[64, 64],
                "nextn.eh_proj.weight" | "ffn_down.weight" => &[128, 64],
                "ssm_conv1d.weight" => &[4, 128],
                "ssm_dt.bias" | "ssm_a" => &[2],
                "ssm_beta.weight" | "ssm_alpha.weight" => &[64, 2],
                "ffn_gate_inp.weight" => &[64, 4],
                "ffn_gate_up_exps.weight" => &[64, 64, 4],
                "ffn_down_exps.weight" => &[32, 64, 4],
                "ffn_gate_inp_shexp.weight" => &[64, 1],
                "ffn_down_shexp.weight" => &[32, 64],
                _ => panic!("missing inventory fixture shape for {suffix}"),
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
        let temp = TempGguf(std::env::temp_dir().join(format!(
            "makepad-inventory-{arch}-{}-{}.gguf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        )));
        std::fs::write(&temp.0, buf)?;
        Ok(temp)
    }

    fn check_inventory_layers(
        model: &crate::LlamaModel,
        spec: &crate::HybridDecodeSpec,
    ) -> Result<()> {
        use crate::runtime::{HybridLayerFfnSpec, HybridLayerSpec};
        use crate::TensorType::{F16, F32, Q8_0};

        let moe = model.architecture == crate::LlamaArchitecture::Qwen35Moe;
        assert_eq!(spec.layers.len(), 8);
        for (index, layer) in spec.layers.iter().enumerate() {
            let i = index as u32;
            let ffn = match layer {
                HybridLayerSpec::Attention {
                    layer_index,
                    decode,
                    ffn,
                    ..
                } => {
                    assert_eq!(*layer_index, i);
                    assert_eq!((i + 1) % 4, 0);
                    let expected = if moe {
                        crate::qwen35moe_attention_decode_spec(model, i, 256, 1, Q8_0, Q8_0)?
                    } else {
                        crate::qwen35_attention_decode_spec(model, i, 256, 1, Q8_0, Q8_0)?
                    };
                    assert_eq!(
                        format!("{decode:?}"),
                        format!("{expected:?}"),
                        "attention {i}"
                    );
                    ffn
                }
                HybridLayerSpec::Recurrent {
                    layer_index,
                    decode,
                    ffn,
                } => {
                    assert_eq!(*layer_index, i);
                    assert_ne!((i + 1) % 4, 0);
                    let expected = if moe {
                        crate::qwen35moe_delta_net_recurrent_decode_spec(model, i, 1, F16, F32)?
                    } else {
                        crate::qwen35_delta_net_recurrent_decode_spec(model, i, 1, F16, F32)?
                    };
                    assert_eq!(
                        format!("{decode:?}"),
                        format!("{expected:?}"),
                        "recurrent {i}"
                    );
                    ffn
                }
            };
            let expected = if moe {
                HybridLayerFfnSpec::Moe(crate::qwen35moe_moe_ffn_spec(model, i)?)
            } else {
                HybridLayerFfnSpec::Dense(crate::qwen35_dense_ffn_spec(model, i)?)
            };
            assert_eq!(format!("{ffn:?}"), format!("{expected:?}"), "FFN {i}");
        }
        Ok(())
    }

    #[test]
    fn qwen_spec_and_memory_plan_build_inventory_once() -> Result<()> {
        use crate::TensorType::{F16, F32, Q8_0};
        macro_rules! builds {
            ($arch:ident, $count:literal, $call:expr) => {{
                crate::$arch::reset_inventory_build_count();
                let value = $call?;
                assert_eq!(
                    crate::$arch::inventory_build_count(),
                    $count,
                    "{}",
                    stringify!($call)
                );
                value
            }};
        }

        let dense_file = inventory_fixture(crate::LlamaArchitecture::Qwen35)?;
        let model = crate::LlamaModel::load(&dense_file.0)?;
        let main_plan = builds!(qwen35, 1, model.execution_plan());
        assert_eq!(super::draft_head_source(&main_plan)?.name, "output.weight");
        let spec = builds!(
            qwen35,
            1,
            model.hybrid_decode_spec(256, 1, Q8_0, Q8_0, F16, F32)
        );
        check_inventory_layers(&model, &spec)?;
        assert_eq!(
            builds!(qwen35, 1, crate::qwen35_first_attention_block_spec(&model)).0,
            3
        );
        assert_eq!(
            builds!(qwen35, 1, crate::qwen35_first_recurrent_block_spec(&model)).0,
            0
        );
        assert_eq!(
            builds!(qwen35, 1, crate::qwen35_first_dense_ffn_spec(&model)).0,
            0
        );

        let mut enabled = model.clone();
        enabled.set_load_mtp(true);
        let mtp = builds!(
            qwen35,
            1,
            enabled.mtp_decode_spec(256, 1, Q8_0, Q8_0, false)
        );
        assert!(mtp.is_some());

        let no_draft = crate::LlamaSessionConfig::default();
        let draft = crate::LlamaSessionConfig {
            spec_draft_max: 4,
            ..no_draft
        };
        assert!(!model.load_mtp());
        let main_memory = builds!(qwen35, 1, model.plan_session_memory(no_draft));
        assert!(!model.load_mtp());
        let draft_memory = builds!(qwen35, 1, model.plan_session_memory(draft));
        assert!(!model.load_mtp());
        assert!(main_memory.attention_kv_per_token > 0);
        assert_eq!(
            draft_memory.attention_kv_per_token * 2,
            main_memory.attention_kv_per_token * 3
        );

        let vocab = crate::DraftVocab::select(&[1; 32], 0.25, &[], 1)?;
        vocab.write(&crate::DraftVocab::sidecar_path(&dense_file.0))?;
        let head_bytes = 64 * 4 * vocab.len();
        let restricted = builds!(qwen35, 1, model.plan_session_memory(draft));
        assert!(!model.load_mtp());
        assert_eq!(restricted.state, draft_memory.state + head_bytes);
        assert_eq!(
            builds!(qwen35, 1, enabled.plan_session_memory(no_draft)),
            main_memory
        );
        assert!(enabled.load_mtp());

        let plan = builds!(qwen35, 1, enabled.execution_plan());
        assert_eq!(
            super::draft_head_source(&plan)?.name,
            "blk.8.nextn.shared_head_head.weight"
        );
        let mut weights = plan.full_weights.allocate_context_with_extra(64 << 10)?;
        assert_eq!(
            builds!(
                qwen35,
                0,
                super::restricted_draft_head_bytes(&dense_file.0, &plan)
            ),
            Some(head_bytes)
        );
        builds!(
            qwen35,
            0,
            super::build_restricted_draft_head(&mut weights, &plan, &vocab)
        );
        assert!(weights
            .tensor_id(crate::qwen35_runtime::MTP_DRAFT_HEAD_TENSOR)
            .is_some());

        let moe_file = inventory_fixture(crate::LlamaArchitecture::Qwen35Moe)?;
        let moe = crate::LlamaModel::load(&moe_file.0)?;
        builds!(qwen35moe, 1, moe.execution_plan());
        let spec = builds!(
            qwen35moe,
            1,
            moe.hybrid_decode_spec(256, 1, Q8_0, Q8_0, F16, F32)
        );
        check_inventory_layers(&moe, &spec)?;
        assert_eq!(
            builds!(
                qwen35moe,
                1,
                crate::qwen35moe_first_attention_block_spec(&moe)
            )
            .0,
            3
        );
        assert_eq!(
            builds!(
                qwen35moe,
                1,
                crate::qwen35moe_first_recurrent_block_spec(&moe)
            )
            .0,
            0
        );
        assert_eq!(
            builds!(qwen35moe, 1, crate::qwen35moe_first_moe_ffn_spec(&moe)).0,
            0
        );
        assert!(builds!(qwen35moe, 0, moe.mtp_decode_spec(256, 1, Q8_0, Q8_0, false)).is_none());
        let tensors = moe.model_tensors(false)?;
        assert!(builds!(
            qwen35moe,
            0,
            moe.mtp_decode_spec_with_tensors(&tensors, 256, 1, Q8_0, Q8_0, false)
        )
        .is_none());
        builds!(qwen35moe, 1, moe.plan_session_memory(no_draft));
        Ok(())
    }

    fn attention_memory_spec(indices: &[u32], head_dim: u32, max_context: u32) -> super::HybridDecodeSpec {
        use crate::runtime::{
            AttentionBlockSpec, AttentionDecodeSpec, AttentionKvCacheSpec, AttentionQueryLayout,
            DenseGatedFfnSpec, DenseLayerFfnSpec, HybridDecodeSpec, HybridLayerFfnSpec,
            HybridLayerSpec, ProbeInputKind,
        };
        use crate::{TensorType, UnaryOp};

        let input = ProbeInputKind::Embeddings {
            hidden_size: 4 * head_dim,
            input_type: TensorType::F32,
        };
        let layers = indices.iter().map(|&index| HybridLayerSpec::Attention {
            layer_index: index,
            decode: AttentionDecodeSpec {
                block: AttentionBlockSpec {
                    input: input.clone(),
                    input_norm_name: String::new(),
                    q_proj_name: String::new(),
                    q_proj_scale_name: None,
                    q_layout: AttentionQueryLayout::Plain,
                    k_proj_name: String::new(),
                    k_proj_scale_name: None,
                    v_proj_name: None,
                    v_proj_scale_name: None,
                    output_proj_name: String::new(),
                    output_proj_scale_name: None,
                    q_norm_name: None,
                    k_norm_name: None,
                    v_norm_epsilon: None,
                    q_head_dim: head_dim,
                    q_head_count: 4,
                    k_head_dim: head_dim,
                    kv_head_count: 4,
                    v_head_dim: head_dim,
                    rms_epsilon: 1e-6,
                    rope: None,
                    rope_factors_name: None,
                    attention_scale: 1.0,
                    causal: true,
                    causal_window: None,
                    residual: true,
                },
                cache: AttentionKvCacheSpec {
                    max_context,
                    max_sequences: 1,
                    k_type: TensorType::Q8_0,
                    v_type: TensorType::Q8_0,
                },
                cache_layer_index: index,
                write_kv: true,
            },
            ffn: HybridLayerFfnSpec::Dense(DenseLayerFfnSpec {
                input_norm: None,
                ffn: DenseGatedFfnSpec {
                    gate_proj_name: String::new(),
                    up_proj_name: String::new(),
                    down_proj_name: String::new(),
                    gate_proj_scale_name: None,
                    up_proj_scale_name: None,
                    down_proj_scale_name: None,
                    gate_activation: UnaryOp::Silu,
                },
            }),
            post_attention_norm: None,
            post_ffn_norm: None,
            per_layer_input: None,
            output_scale_name: None,
        }).collect();
        HybridDecodeSpec {
            input,
            output_norm_name: String::new(),
            output_name: String::new(),
            rms_epsilon: 1e-6,
            final_logit_softcap: None,
            per_layer_input: None,
            layers,
            hidden_carry: None,
            mtp_prologue: None,
            recurrent_checkpoints: false,
        }
    }

    /// GGUF shapes only. Layers can reuse the same weight IDs, as each produces its own graph nodes.
    pub(crate) fn scratch_fixture(
        attention_layers: u32, q_heads: u32, dim: u32, cache_rows: u32, kv: crate::TensorType, moe: bool,
    ) -> (super::HybridDecodeSpec, Vec<crate::gguf::GgufTensorInfo>) {
        use crate::runtime::*;
        use crate::{TensorType::F32, UnaryOp::Silu};
        let mut weights = Vec::new();
        let mut weight = |name: &str, dims: &[u64]| {
            weights.push(crate::gguf::GgufTensorInfo {
                name: name.into(), tensor_type: F32, dimensions: dims.to_vec(),
                offset: 0, size_bytes: 4 * dims.iter().product::<u64>(),
            });
            name.to_owned()
        };
        let input = ProbeInputKind::Embeddings { hidden_size: 64, input_type: F32 };
        let indices: Vec<_> = (1..=attention_layers).collect();
        let mut spec = attention_memory_spec(&indices, dim, cache_rows);
        spec.input = input.clone();
        spec.output_name = weight("output", &[64, 32]);
        spec.output_norm_name = weight("norm", &[64]);
        let dense = HybridLayerFfnSpec::Dense(DenseLayerFfnSpec {
            input_norm: None,
            ffn: DenseGatedFfnSpec {
                gate_proj_name: weight("gate", &[64, 64]), up_proj_name: weight("up", &[64, 64]),
                down_proj_name: weight("down", &[64, 64]), gate_activation: Silu,
                gate_proj_scale_name: None, up_proj_scale_name: None, down_proj_scale_name: None,
            },
        });
        let q_dim = u64::from(q_heads) * u64::from(dim);
        let kv_dim = 4 * u64::from(dim);
        let q_proj = weight("q", &[64, q_dim]);
        let k_proj = weight("k", &[64, kv_dim]);
        let v_proj = weight("v", &[64, kv_dim]);
        let out_proj = weight("attn_out", &[q_dim, 64]);
        for layer in &mut spec.layers {
            if let HybridLayerSpec::Attention { decode, ffn, .. } = layer {
                let block = &mut decode.block;
                block.input = input.clone();
                block.input_norm_name = spec.output_norm_name.clone();
                block.q_head_count = q_heads;
                block.q_proj_name = q_proj.clone();
                block.k_proj_name = k_proj.clone();
                block.v_proj_name = Some(v_proj.clone());
                block.output_proj_name = out_proj.clone();
                decode.cache.k_type = kv;
                decode.cache.v_type = kv;
                *ffn = dense.clone();
            }
        }
        let ffn = if moe {
            HybridLayerFfnSpec::Moe(MoeFfnSpec {
                input: input.clone(), input_norm: None, router_proj_name: weight("router", &[64, 128]),
                expert_count: 128, expert_used_count: 8, gating_func: ExpertGatingFunc::SoftMax,
                normalize_selected_weights: true, weight_scale: 1.0,
                merged_gate_up_proj_name: Some(weight("experts", &[64, 128, 128])),
                gate_proj_name: None, gate_proj_scale_name: None, up_proj_name: String::new(),
                up_proj_scale_name: None, down_proj_name: weight("experts_down", &[64, 64, 128]),
                down_proj_scale_name: None, activation: Silu, shared_expert: None,
            })
        } else { dense };
        let recurrent = DeltaNetRecurrentBlockSpec {
            input, embedding_length: 64, input_norm_name: spec.output_norm_name.clone(),
            merged_input_proj_name: None, qkv_proj_name: weight("qkv", &[64, 128]),
            qkv_proj_scale_name: None, z_proj_name: weight("z", &[64, 64]), z_proj_scale_name: None,
            beta_proj_name: weight("beta", &[64, 2]), beta_proj_scale_name: None,
            alpha_proj_name: weight("alpha", &[64, 2]), alpha_proj_scale_name: None,
            dt_bias_name: weight("dt", &[2]), a_name: weight("a", &[2]),
            conv_kernel_name: weight("conv", &[4, 128]), norm_name: weight("ssm_norm", &[32]),
            output_proj_name: weight("ssm_out", &[64, 64]), output_proj_scale_name: None,
            key_head_dim: 32, key_head_count: 1, value_head_dim: 32, value_head_count: 2,
            rms_epsilon: 1e-6, residual: true,
        };
        spec.layers.insert(0, HybridLayerSpec::Recurrent {
            layer_index: 0, ffn, decode: DeltaNetRecurrentDecodeSpec {
                block: recurrent, cache: DeltaNetRecurrentStateSpec {
                    max_sequences: 1, r_type: F32, s_type: F32,
                },
            },
        });
        (spec, weights)
    }

    #[test]
    fn cuda_and_metal_runtime_scratch_match_backend_formulas() -> Result<()> {
        use crate::cuda_exec::{self as cuda, CudaScratchSpec};
        use crate::exec::{ExecBackendKind as Backend, RuntimeScratchInput};
        use crate::runtime::HybridLayerSpec;
        use crate::TensorType::{F16, F32, Q8_0};
        let default = CudaScratchSpec { max_weight_k: 17_408, max_batch: 512, ..Default::default() };
        assert_eq!(cuda::planned_scratch_bytes(default), 320 << 20);
        for (sm, bytes) in [(0, 64 << 20), (80, 64 << 20), (128, 68_157_440), (170, 90_521_600)] {
            assert_eq!(cuda::act_scratch_bytes(sm, default), bytes);
        }
        let wide = CudaScratchSpec { max_weight_k: 16_384, max_batch: 3_073, ..default };
        assert_eq!(cuda::act_scratch_bytes(128, wide), 100_696_064);
        assert_eq!(cuda::planned_scratch_bytes(wide), 369_131_520);
        let half = CudaScratchSpec { max_batch: 2_048, max_f16_weight_k: 16_384, ..wide };
        assert_eq!(cuda::act_scratch_bytes(128, half), 128 << 20);

        let native = 262_144;
        for (heads, kv_heads, expected) in [(64, 16, 68_157_440), (24, 4, 798_720)] {
            let mut spec = attention_memory_spec(&[0], 256, 256);
            if let HybridLayerSpec::Attention { decode, .. } = &mut spec.layers[0] {
                decode.block.q_head_count = heads;
                decode.block.kv_head_count = kv_heads;
            }
            for window in [4096, 69_632, native] {
                let config = super::LlamaSessionConfig { max_context: Some(window), prefill_batch_size: 512, ..Default::default() };
                let bounds = super::native_scratch_bounds(config, native, 0)?;
                assert_eq!(bounds, (512, native as usize));
                let tmp = cuda::fattn_vec_scratch_bytes(&spec, None, bounds.1);
                assert_eq!(tmp, expected);
                let shape = CudaScratchSpec { max_fattn_vec_tmp_bytes: tmp, ..default };
                for sm in [0, 80] {
                    assert_eq!(cuda::act_scratch_bytes(sm, shape), expected.max(64 << 20));
                }
            }
        }

        let metal = |layers, heads, dim, cache_rows, kv, moe, batch, rows| {
            let (spec, weights) = scratch_fixture(layers, heads, dim, cache_rows, kv, moe);
            Backend::Metal.planned_scratch_bytes(&RuntimeScratchInput {
                spec: &spec, spec_mtp: None, weights: &weights, max_batch: batch, max_kv_rows: rows,
            })
        };
        for (layers, heads, batch, expected) in [
            (8, 16, 512, 142_344_192), (8, 16, 32, 139_886_592), (8, 16, 1, 8_750_080),
            (16, 24, 512, 419_954_688), (16, 24, 32, 415_039_488),
        ] {
            assert_eq!(metal(layers, heads, 256, 256, Q8_0, false, batch, native as usize)?, expected);
        }
        for rows in [69_632, native] {
            assert_eq!(metal(8, 16, 256, rows, Q8_0, false, 512, native as usize)?, 142_344_192);
        }
        assert_eq!(metal(1, 16, 256, 256, F32, false, 32, 256)?, 17_174_560);
        let vec_tail = metal(1, 16, 128, 256, Q8_0, false, 19, 256)?;
        assert!(vec_tail > 0);
        assert_eq!(metal(1, 16, 128, 256, Q8_0, false, 512, 256)?, vec_tail);
        assert_eq!(metal(0, 16, 256, 256, Q8_0, false, 512, 256)?, 0);
        assert_eq!(metal(0, 16, 256, 256, Q8_0, true, 512, 256)?, 787_456);
        assert_eq!(metal(0, 16, 256, 256, Q8_0, true, 1, 256)?, 512);

        let (spec, mut weights) = scratch_fixture(8, 16, 256, 256, Q8_0, false);
        weights.extend([(17_408, Q8_0), (64, F16)].map(|(k, ty)| crate::gguf::GgufTensorInfo {
            name: format!("unused-{k}"), dimensions: vec![k, 2], tensor_type: ty,
            offset: 0, size_bytes: 2 * crate::ggml_row_size_for_type(ty, k as i64).unwrap() as u64,
        }));
        assert_eq!(cuda::weight_k_bounds(&weights), (17_408, 64));
        let input = RuntimeScratchInput { spec: &spec, spec_mtp: None, weights: &weights, max_batch: 512, max_kv_rows: native as usize };
        assert_eq!(Backend::Cuda.planned_scratch_bytes(&input)?, 320 << 20);
        assert_eq!(Backend::Vulkan.planned_scratch_bytes(&input)?, 0);
        for (backend, expected) in [(Backend::Cuda, 320 << 20), (Backend::Metal, 142_344_192)] {
            for window in [4096, native] {
                let config = super::LlamaSessionConfig { max_context: Some(window), prefill_batch_size: 512, ..Default::default() };
                let plan = super::plan_from_parts(config, native, 0, 0, &spec, None, 0, backend, &weights)?;
                assert_eq!(plan.attention_kv_per_token, 17_408);
                assert_eq!(plan.runtime_scratch, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn fp8_cache_layout_and_precision_selection() -> Result<()> {
        use super::{allocate_session_cache, attention_cache_bytes_for_specs, cache_head_width,
            state_row_range, KvCacheType, LlamaSessionConfig};
        use crate::{Context, InitParams, TensorType};
        let default = LlamaSessionConfig::default();
        assert_eq!(default.attention_k_type, TensorType::F16);
        assert_eq!(default.attention_v_type, TensorType::F16);
        for arg in ["fp8", "E4M3", "f8_e4m3", "F8E4M3"] {
            let config = default.with_kv_cache(arg.parse()?);
            assert_eq!(config.attention_k_type, TensorType::F8E4M3);
            assert_eq!(config.attention_v_type, TensorType::F8E4M3);
        }
        assert!("e5m2".parse::<KvCacheType>().is_err());
        assert!(cache_head_width(129, TensorType::F8E4M3).is_err());
        let params = super::SessionGraphParams::token_generation(256);
        let mut keys = std::collections::BTreeSet::new();
        let identity = |ty| super::KvIdentity::from_specs(&scratch_fixture(1, 8, 64, 256, ty, false).0, None);
        for ty in [TensorType::Q8_0, TensorType::F16, TensorType::F32, TensorType::F8E4M3] {
            assert!(keys.insert((identity(ty), params)));
        }
        let fp8 = identity(TensorType::F8E4M3);
        let q8 = identity(TensorType::Q8_0);
        let raw = vec![0; 68];
        let packed = fp8.wrap_prefix(raw.clone());
        assert_eq!(fp8.prefix_data(&packed)?, raw);
        assert!(q8.prefix_data(&packed).is_err());
        assert!(fp8.prefix_data(&raw).is_err());
        for (ty, head_bytes) in [(TensorType::F16, 256), (TensorType::F8E4M3, 132)] {
            let (mut spec, _) = scratch_fixture(1, 8, 128, 512, ty, false);
            spec.layers.remove(0);
            let mut ctx = Context::new(InitParams { mem_size: 2 << 20, mem_buffer: None, no_alloc: false });
            let cache = allocate_session_cache(&mut ctx, &Default::default(), &spec)?;
            let ids = &cache.attention[&1];
            let row = 4 * head_bytes;
            let ranges = [state_row_range(&ctx, ids.k_cache, 0, 512)?, state_row_range(&ctx, ids.v_cache, 0, 512)?];
            assert_eq!(attention_cache_bytes_for_specs(&spec, None)?, 2 * row * 512);
            assert_eq!(ranges, [(0, row * 512), (row * 512, row * 512)]);
            for id in [ids.k_cache, ids.v_cache] {
                let (off, len) = state_row_range(&ctx, id, 0, 7)?;
                assert_eq!(len, 7 * row);
                assert_eq!(state_row_range(&ctx, id, 256, 7)?, (off + 256 * row, len));
                assert!(state_row_range(&ctx, id, 511, 2).is_err());
                assert!(state_row_range(&ctx, id, usize::MAX, 1).is_err());
            }
        }
        Ok(())
    }

    #[cfg(makepad_llama_cuda_kernels)]
    #[test]
    fn fp8_hybrid_prefill_and_shifted_prefix_replay() -> Result<()> {
        use crate::cuda_exec::CudaExecRuntime;
        use crate::runtime::{AttentionQueryLayout, BlockSparseAttentionSpec, HybridDecodeBatchLayout,
            HybridDecodeSpec, HybridLayerSpec, LogitsProbeInput};
        use crate::{BufferUsage, Context, InitParams, LoadedGgufWeights, TensorType};
        let (mut spec, weights) = scratch_fixture(1, 8, 128, 512, TensorType::F8E4M3, false);
        spec.layers.remove(0);
        let mut ctx = Context::new(InitParams { mem_size: 8 << 20, mem_buffer: None, no_alloc: false });
        let mut tensor_ids = std::collections::BTreeMap::new();
        let mut seed = 173u32;
        for weight in weights {
            let dims: Vec<_> = weight.dimensions.iter().map(|&x| x as i64).collect();
            // Small F16 projections keep the fixture on the native CUDA
            // kernels for both prefill and decode. Norm weights stay F32.
            let ty = if dims.len() == 1 { TensorType::F32 } else { TensorType::F16 };
            let id = ctx.new_named_tensor(weight.name.clone(), ty, dims.len(), &dims, BufferUsage::Weights)
                .map_err(crate::LlamaError::format)?;
            let data = ctx.tensor_data_mut(id).unwrap();
            if ty == TensorType::F32 {
                for bytes in data.chunks_exact_mut(4) { bytes.copy_from_slice(&1.0f32.to_le_bytes()); }
            } else {
                for bytes in data.chunks_exact_mut(2) {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let x = makepad_ai_loader::quant::f32_to_f16_rn((seed as i32 as f32) * 2e-11);
                    bytes.copy_from_slice(&x.to_le_bytes());
                }
            }
            tensor_ids.insert(weight.name, id);
        }
        let cache = super::allocate_session_cache(&mut ctx, &tensor_ids, &spec)?;
        let mut weights = LoadedGgufWeights { ctx, tensor_ids };
        let runtime = CudaExecRuntime::new()?;
        let arena = runtime.create_context_arena(&weights.ctx)?;
        let run = |weights: &mut LoadedGgufWeights, spec: &HybridDecodeSpec, start: usize, n: usize, base: usize, slot: usize| -> Result<Vec<f32>> {
            let mut graph = runtime.compile_hybrid_decode(
                weights, spec, &cache, &arena, n, 1, base, slot + 256 - base, 1,
            )?;
            let positions = (start as i32..(start + n) as i32).collect::<Vec<_>>();
            let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(
                &positions, start + n, &[n as i32 - 1],
            )?;
            layout.recurrent_state_rows.clear();
            layout.attention_key_base = base;
            if slot != base { layout.attention_key_lower_bounds = vec![slot as i32; n]; }
            for row in &mut layout.attention_write_indices { *row += slot as i32; }
            let data = (0..n * 64).map(|i| ((i * 19 + start) % 97) as f32 / 97.0).collect::<Vec<_>>();
            let mut step = || graph.execute_logits_only_with_layout(
                LogitsProbeInput::EmbeddingsF32 { data: &data, n_tokens: n }, &layout,
            ).map(|run| run.logits);
            let logits = step()?;
            assert!(logits.iter().all(|x| x.is_finite()) && logits.iter().any(|&x| x != 0.0));
            assert_eq!(logits, step()?);
            assert_eq!(logits, step()?);
            Ok(logits)
        };
        // D=128 and >=20 queries goes through the expanded attention builder.
        let prefix = run(&mut weights, &spec, 0, 23, 0, 0)?;
        let next = run(&mut weights, &spec, 23, 1, 0, 0)?;
        let ids = &cache.attention[&1];
        for id in [ids.k_cache, ids.v_cache] {
            let (src, len) = super::state_row_range(&weights.ctx, id, 0, 23)?;
            let (dst, _) = super::state_row_range(&weights.ctx, id, 256, 23)?;
            let bytes = runtime.read_arena_bytes(&arena, src, len)?;
            assert!(bytes.chunks_exact(132).all(|head| f32::from_le_bytes(head[..4].try_into().unwrap()) > 0.0));
            runtime.write_arena_bytes(&arena, dst, &bytes)?;
            runtime.clear_arena_ranges(&arena, &[(src, len)])?;
            assert_eq!(runtime.read_arena_bytes(&arena, src, len)?, vec![0; len]);
        }
        assert_eq!(next, run(&mut weights, &spec, 23, 1, 256, 256)?);
        assert_ne!(next, run(&mut weights, &spec, 23, 1, 0, 0)?);
        assert_eq!(prefix, run(&mut weights, &spec, 0, 23, 256, 256)?);
        // QSA on the same slot must agree for a local graph window and a
        // unified graph with a nonzero lower bound. Keep slot zero occupied.
        let HybridLayerSpec::Attention { decode, .. } = &mut spec.layers[0] else { unreachable!() };
        decode.block.q_layout = AttentionQueryLayout::BlockSparse {
            gate_activation: None,
            sparse: BlockSparseAttentionSpec {
                block_size: 16, top_blocks: 2, sink_blocks: 1, local_window: 16,
                dense_threshold: 0, indexer_q_proj_name: None, indexer_k_proj_name: None,
                indexer_head_dim: 0,
            },
        };
        run(&mut weights, &spec, 0, 23, 0, 0)?;
        let local = run(&mut weights, &spec, 23, 1, 256, 256)?;
        assert_eq!(local, run(&mut weights, &spec, 23, 1, 0, 256)?);
        assert!(local.iter().zip(next).all(|(a, b)| (a - b).abs() < 1e-5));
        Ok(())
    }

    #[test]
    fn attention_cache_bytes_includes_mtp_layer_without_double_counting() -> Result<()> {
        use super::attention_cache_bytes_for_specs;

        let indices = (3..64).step_by(4).collect::<Vec<_>>();
        let main = attention_memory_spec(&indices, 256, 4096);
        let mut mtp = attention_memory_spec(&[64], 256, 4096);
        assert_eq!(attention_cache_bytes_for_specs(&main, None)?, 4096 * 34_816);
        assert_eq!(attention_cache_bytes_for_specs(&main, Some(&mtp))?, 4096 * 36_992);
        mtp.layers.push(main.layers[0].clone());
        assert_eq!(attention_cache_bytes_for_specs(&main, Some(&mtp))?, 4096 * 36_992);
        Ok(())
    }

    #[test]
    fn mask_bytes_per_token_scales_with_prefill_batch_and_mask_dtype() -> Result<()> {
        use super::{mask_bytes_per_token_for_spec, HybridLayerSpec};

        let mut flash = attention_memory_spec(&[3, 7], 256, 4096);
        assert_eq!(mask_bytes_per_token_for_spec(&flash, 512)?, 1024);
        assert_eq!(mask_bytes_per_token_for_spec(&flash, 1024)?, 2048);
        if let HybridLayerSpec::Attention { decode, .. } = &mut flash.layers[1] {
            decode.block.causal_window = Some(128);
        }
        assert_eq!(mask_bytes_per_token_for_spec(&flash, 512)?, 2048);

        let mut non_flash = attention_memory_spec(&[3], 96, 4096);
        assert_eq!(mask_bytes_per_token_for_spec(&non_flash, 512)?, 2048);
        if let HybridLayerSpec::Attention { decode, .. } = &mut non_flash.layers[0] {
            decode.block.causal = false;
        }
        assert_eq!(mask_bytes_per_token_for_spec(&non_flash, 512)?, 0);
        Ok(())
    }

    #[test]
    fn session_memory_plan_state_is_independent_of_context_length() -> Result<()> {
        use super::{plan_from_parts, prompt_batch_capacity, recurrent_bytes_per_row,
            HybridCacheTemplate, LlamaSessionConfig, GRAPH_KEY_BUCKET};
        use crate::runtime::HybridHiddenCarrySpec;
        use crate::TensorType;

        let native_context = 262_144;
        let main = attention_memory_spec(&[3], 256, GRAPH_KEY_BUCKET as u32);
        let mut mtp = attention_memory_spec(&[4], 256, GRAPH_KEY_BUCKET as u32);
        mtp.hidden_carry = Some(HybridHiddenCarrySpec { tensor_name: "carry".into(), hidden_size: 128 });
        let template = HybridCacheTemplate {
            attention_layers: vec![3, 4],
            recurrent_layers: vec![0, 1],
            attention_k_width: 1024, attention_v_width: 1024,
            recurrent_r_width: 32, recurrent_s_width: 64,
        };
        // Two layers, each with 32 F16 conv elements and 64 F32 state elements per row.
        let recurrent_row = 2 * (32 * 2 + 64 * 4);
        for lanes in [1, 2] {
            let config = LlamaSessionConfig {
                prefill_batch_size: 512, spec_draft_max: 4, max_sequences: lanes,
                recurrent_r_type: TensorType::F16, recurrent_s_type: TensorType::F32,
                ..Default::default()
            };
            let per_row = recurrent_bytes_per_row(&template, config)?;
            assert_eq!(per_row, recurrent_row);
            let plan = |context, draft, head_bytes| {
                plan_from_parts(
                    LlamaSessionConfig { max_context: Some(context), ..config },
                    native_context, 8192, per_row, &main, draft, head_bytes, super::ExecBackendKind::Cuda, &[],
                )
            };
            let expected = plan(4096, Some(&mtp), 0)?;
            let pooled_rows = lanes as usize + crate::slots::pooled_checkpoint_extra_rows(4);
            assert_eq!(
                expected.state,
                pooled_rows * recurrent_row + (2048 + 2) * 128 * 4 * lanes as usize
            );
            assert_eq!(expected.attention_kv_per_token, 2 * 2176);
            assert_eq!(expected.lanes, lanes);
            assert_eq!(expected.model_max_context, native_context);
            assert_eq!(expected.activations_base, config.extra_activation_bytes);
            for window in [4096, 32768, 256] {
                let planned = plan(window, Some(&mtp), 0)?;
                assert_eq!(planned, expected, "requested context changed the plan");
                let ring = mtp_carry_ring(512, 4, window as usize);
                let loaded_state =
                    pooled_rows * recurrent_row + (ring + 2) * 128 * 4 * lanes as usize;
                let loaded_mask = prompt_batch_capacity(512, window as usize) * 2;
                if window == 256 {
                    assert!(planned.state >= loaded_state);
                    assert!(planned.mask_bytes_per_token >= loaded_mask);
                } else {
                    assert_eq!(planned.state, loaded_state);
                    assert_eq!(planned.mask_bytes_per_token, loaded_mask);
                }
            }
            assert_eq!(plan(4096, None, 0)?.state, recurrent_row * lanes as usize);
            assert_eq!(plan(4096, Some(&mtp), 512)?.state, expected.state + 512);
        }
        Ok(())
    }

    #[test]
    fn planned_weight_bytes_matches_mapped_and_copied_paths() {
        use super::planned_weight_bytes;

        let file_size = 17_001;
        for (page, mapped) in [(4096, 20_480), (16_384, 32_768)] {
            assert_eq!(planned_weight_bytes(file_size, Some(page), 15_000), mapped);
            assert_eq!(planned_weight_bytes(file_size, Some(page), 12_000), mapped);
        }
        assert_eq!(planned_weight_bytes(file_size, None, 12_000), 12_000);
        assert_eq!(planned_weight_bytes(0, Some(4096), 12_000), 12_000);
        assert_eq!(planned_weight_bytes(u64::MAX, Some(4096), 12_000), 12_000);
    }

    // Narrower targets already fail on the size arithmetic.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn a_cache_no_device_can_hold_is_refused_before_it_is_allocated() {
        let file = crate::gemma4::tests::temp_path("cache");
        let mut c = crate::gemma4::tests::mini_config(true);
        c.context_length = 1 << 22;
        crate::gemma4::tests::write_mini(&c, &file.0, |_| {});
        let model = crate::LlamaModel::load(&file.0).unwrap();
        let config = super::LlamaSessionConfig { max_sequences: 64, ..Default::default() };
        let error = super::LlamaSession::from_model(&model, config).err().unwrap().to_string();
        assert!(error.contains("cache bytes, more than"), "{error}");
    }

    /// Leave every cache as a broken conversation could: all attention rows and
    /// all recurrent state holding the f16 bit pattern `value`.
    fn poison_caches(session: &mut LlamaSession, value: u16) {
        let rows = session.attention_arena_rows;
        let h = session.engine.hybrid_mut().unwrap();
        let mut ranges = super::recurrent_state_ranges(
            &h.weights.ctx, &h.graphs.shared_cache, h.graphs.hidden_carry,
        ).unwrap();
        for draft in [false, true] {
            ranges.extend(h.kv_byte_ranges(draft, &[0..rows]).unwrap());
        }
        for (offset, len) in ranges {
            let bytes = value.to_le_bytes().repeat(len / 2);
            h.graphs.shared_runtime
                .write_state_range(&mut h.weights.ctx, &h.graphs.shared_buffers, offset, &bytes)
                .unwrap();
        }
        h.graphs.kv_rows.iter_mut().for_each(|kv| kv.begin_write(0..rows));
    }

    /// `script` must see the same bits in `used` after a reset as in the new
    /// session `fresh`, whatever the caches held before it.
    pub(crate) fn check_reset(
        what: &str,
        fresh: &mut LlamaSession,
        used: &mut LlamaSession,
        script: impl Fn(&mut LlamaSession) -> Vec<Vec<f32>>,
    ) {
        let bits = |rows: Vec<Vec<f32>>| -> Vec<Vec<u32>> {
            rows.into_iter().map(|row| row.into_iter().map(f32::to_bits).collect()).collect()
        };
        let want = script(fresh);
        assert!(want.iter().flatten().all(|x| x.is_finite()), "{what}: a finite reference");
        let want = bits(want);
        for value in [0x7E00u16, 0x7C00, 0xFC00, 0x7BFF] {
            poison_caches(used, value);
            used.reset().unwrap();
            let h = used.engine.hybrid_mut().unwrap();
            let state = super::recurrent_state_ranges(
                &h.weights.ctx, &h.graphs.shared_cache, h.graphs.hidden_carry,
            ).unwrap();
            for (offset, len) in state {
                let bytes = h.graphs.shared_runtime
                    .read_state_range(&h.graphs.shared_buffers, offset, len).unwrap();
                assert!(bytes.iter().all(|&b| b == 0), "{what}: recurrent state survived a reset");
            }
            let (offset, len) = h.kv_byte_ranges(false, &[0..1]).unwrap()[0];
            let row = h.graphs.shared_runtime
                .read_state_range(&h.graphs.shared_buffers, offset, len).unwrap();
            assert!(row.chunks_exact(2).all(|b| b == value.to_le_bytes()), "{what}: a reset wrote attention rows");
            assert!(bits(script(used)) == want, "{what}: {value:#06x} left in the caches changed the output");
        }
        // Without the marks the same rows do reach the output. Metal only: a
        // CUDA expert router turns the NaN into an index and faults the device.
        if !cfg!(target_os = "macos") {
            return;
        }
        poison_caches(used, 0x7E00);
        used.reset().unwrap();
        used.engine.hybrid_mut().unwrap().graphs.kv_rows = Default::default();
        assert!(bits(script(used)) != want, "{what}: the poison was never in reach");
        used.engine.hybrid_mut().unwrap().graphs.kv_rows.iter_mut().for_each(|kv| kv.begin_write(0..256));
    }

    /// A shared prefix restored in place, over rows a reset dropped or another
    /// conversation took, continues with the same bits as in the new session
    /// `fresh`. Without buffered rows it is refused once they are gone.
    pub(crate) fn check_restored_prefix(what: &str, fresh: &mut LlamaSession, used: &mut LlamaSession) {
        const PREFIX: usize = 40;
        let tokens = |salt: usize| -> Vec<i32> { (0..PREFIX).map(|i| ((i * 7 + salt) % 41) as i32).collect() };
        let continued = |session: &mut LlamaSession| -> Vec<Vec<u32>> {
            let mut out = Vec::new();
            let mut start = PREFIX;
            for batch in [&[7i32, 18, 33][..], &[19], &[23]] {
                let logits = session.prefill_slot_chunk(0, 0, 0, start, batch).unwrap();
                assert!(logits.iter().all(|x| x.is_finite()), "{what}: finite logits");
                out.push(logits.into_iter().map(f32::to_bits).collect());
                start += batch.len();
            }
            out
        };
        fresh.reset().unwrap();
        fresh.append_tokens(&tokens(3)).unwrap();
        let want = continued(fresh);

        poison_caches(used, 0x7E00);
        used.reset().unwrap();
        used.append_tokens(&tokens(3)).unwrap();
        let buffered = used.capture_solo_shared_prefix("buffered", true).unwrap();
        let zero_copy = used.capture_solo_shared_prefix("zero-copy", false).unwrap();
        used.restore_shared_prefix_to_slot(&zero_copy, 0, 0, 0).unwrap();
        assert!(continued(used) == want, "{what}: zero-copy over live rows");

        poison_caches(used, 0x7E00);
        used.reset().unwrap();
        assert!(used.restore_shared_prefix_to_slot(&zero_copy, 0, 0, 0).is_err(), "{what}: stale rows");
        used.restore_shared_prefix_to_slot(&buffered, 0, 0, 0).unwrap();
        assert!(continued(used) == want, "{what}: in place after a reset");

        used.reset().unwrap();
        used.append_tokens(&[5]).unwrap();
        assert!(used.restore_shared_prefix_to_slot(&zero_copy, 0, 0, 0).is_err(), "{what}: zeroed rows");
        used.reset().unwrap();
        used.append_tokens(&tokens(11)).unwrap();
        used.restore_shared_prefix_to_slot(&buffered, 0, 0, 0).unwrap();
        assert!(continued(used) == want, "{what}: in place over another conversation");
    }

    /// Prefill, decode across a key bucket, rewind to a snapshot, then two
    /// slots, each on its own window.
    #[cfg(target_os = "macos")]
    fn reset_script(session: &mut LlamaSession) -> Vec<Vec<f32>> {
        let token = |i: usize| ((i * 37 + 5) % 300) as i32;
        let mut out = Vec::new();
        let mut append = |session: &mut LlamaSession, tokens: &[i32]| {
            session.append_tokens(tokens).unwrap();
            out.push(session.last_logits().unwrap().to_vec());
        };
        append(session, &(0..34).map(token).collect::<Vec<_>>());
        append(session, &[7]);
        let saved = session.save_state().unwrap();
        append(session, &(35..254).map(token).collect::<Vec<_>>());
        for id in 0..5 {
            append(session, &[id]);
        }
        session.reset().unwrap();
        session.restore_state(&saved).unwrap();
        append(session, &[9]);
        session.reset().unwrap();
        for slot in 0..2 {
            session.clear_slot_state(slot).unwrap();
            let tokens: Vec<i32> = (slot..slot + 23).map(token).collect();
            out.push(session.prefill_slot_chunk(slot, slot * 512, slot, 0, &tokens).unwrap());
        }
        out
    }

    /// Windowed and full attention, own and shared caches, with and without a
    /// mixture.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_reset_gemma4_session_decodes_like_a_new_one() {
        use crate::gemma4::tests::{mini_config, temp_path, write_mini};
        for moe in [false, true] {
            let file = temp_path("reset");
            let config = crate::Gemma4Config { context_length: 512, ..mini_config(moe) };
            write_mini(&config, &file.0, |_| {});
            let model = crate::LlamaModel::load(&file.0).unwrap();
            let config = super::LlamaSessionConfig {
                max_context: Some(512), max_sequences: 2, prefill_batch_size: 40,
                extra_activation_bytes: 64 << 20, ..Default::default()
            };
            let mut fresh = LlamaSession::from_model(&model, config).unwrap();
            let mut used = LlamaSession::from_model(&model, config).unwrap();
            check_reset(&format!("moe {moe}"), &mut fresh, &mut used, reset_script);
            check_restored_prefix(&format!("moe {moe}"), &mut fresh, &mut used);

            // A refused step leaves no marks for rows that do not exist.
            let marks = used.engine.hybrid_mut().unwrap().graphs.kv_rows.clone();
            let outside = used.attention_arena_rows;
            let plan = crate::slots::StepPlan {
                slots: vec![crate::slots::SlotStep {
                    slot: 0, write_row: outside, key_lower_bound: 0, position: 45,
                    rope_pos: 45, state_row: 0,
                }],
                width: 1, draft_depth: 0, attention_key_count: outside + 1,
            };
            let error = used.step_slots(&plan, &[1]).err().unwrap().to_string();
            assert!(error.contains("outside the 1024-row cache"), "{error}");
            assert_eq!(used.engine.hybrid_mut().unwrap().graphs.kv_rows, marks);

            poison_caches(&mut used, 0x7E00);
            used.debug_scorched_reset().unwrap();
            let h = used.engine.hybrid_mut().unwrap();
            assert_eq!(h.graphs.kv_rows, <[super::KvRows; 2]>::default());
            for (offset, len) in h.kv_byte_ranges(false, &[0..outside]).unwrap() {
                let bytes = h.graphs.shared_runtime
                    .read_state_range(&h.graphs.shared_buffers, offset, len).unwrap();
                assert!(bytes.iter().all(|&b| b == 0), "a scorched reset left attention rows");
            }
        }
    }

    #[test]
    fn gemma4_keeps_an_f16_cache_whatever_is_asked_for() {
        let file = crate::gemma4::tests::temp_path("kv");
        crate::gemma4::tests::write_mini(&crate::gemma4::tests::mini_config(false), &file.0, |_| {});
        let model = crate::LlamaModel::load(&file.0).unwrap();
        let plan = |kv| {
            let config = super::LlamaSessionConfig::default().with_kv_cache(kv);
            assert_eq!(config.resolve_kv(&model).unwrap().attention_k_type, crate::TensorType::F16);
            model.plan_session_memory(config).unwrap().attention_kv_per_token
        };
        assert_eq!(plan(super::KvCacheType::Q8_0), plan(super::KvCacheType::F16));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn graphs_of_a_session_share_one_per_layer_staging_buffer() {
        let file = crate::gemma4::tests::temp_path("shared");
        crate::gemma4::tests::write_mini(&crate::gemma4::tests::mini_config(false), &file.0, |_| {});
        let model = crate::LlamaModel::load(&file.0).unwrap();
        let config = super::LlamaSessionConfig {
            max_context: Some(64), prefill_batch_size: 8, extra_activation_bytes: 64 << 20, ..Default::default()
        };
        let mut session = super::LlamaSession::from_model(&model, config).unwrap();
        for batch in [&[2, 3, 4, 5, 6, 7, 8, 9][..], &[10, 11, 12], &[13]] {
            session.append_tokens(batch).unwrap();
        }
        let graphs = &session.engine.hybrid_mut().unwrap().graphs.compiled_by_params;
        let rows: Vec<_> = graphs
            .values()
            .map(|graph| {
                let crate::exec::CompiledHybridDecode::Metal(graph) = graph else { panic!("a Metal graph") };
                &graph.per_layer_rows.0
            })
            .collect();
        assert!(rows.len() >= 3, "{} graphs", rows.len());
        assert!(rows.iter().all(|r| std::rc::Rc::ptr_eq(r, rows[0])));
        assert!(!rows[0].borrow().is_empty());
    }

    /// The production sampler's distribution, densely over the row.
    fn dense_probabilities(
        logits: &[f32],
        params: LlamaSamplingParams,
        recent: &[i32],
    ) -> Result<Vec<f32>> {
        Ok(host_distribution(logits, params, recent)?.to_dense(logits.len()))
    }

    /// One production draw from a distribution given densely.
    fn draw_dense(probs: &[f32], rng: &mut Xorshift64) -> Result<i32> {
        draw(&Distribution::from_dense(probs), rng)
    }

    /// The production residual of a dense target against a sparse draft.
    fn dense_residual(target: &[f32], draft: &[(u32, f32)]) -> Vec<f32> {
        Distribution::from_dense(target)
            .residual(draft)
            .to_dense(target.len())
    }

    fn params(temperature: f32, top_p: f32, top_k: usize) -> LlamaSamplingParams {
        LlamaSamplingParams {
            temperature,
            top_p,
            top_k,
            seed: 7,
            ..Default::default()
        }
    }

    #[test]
    fn probabilities_normalise_and_respect_top_k() {
        let logits = [1.0f32, 2.0, 3.0, 4.0];
        let probs = dense_probabilities(&logits, params(1.0, 1.0, 2), &[]).unwrap();
        assert_eq!(probs.len(), 4);
        assert!(probs[0] == 0.0 && probs[1] == 0.0, "{probs:?}");
        assert!((probs.iter().sum::<f32>() - 1.0).abs() < 1e-5, "{probs:?}");
        // Ratio between the kept entries survives the renormalisation.
        let ratio = probs[3] / probs[2];
        assert!((ratio - 1.0f32.exp()).abs() < 1e-4, "{ratio}");
    }

    #[test]
    fn top_p_keeps_the_smallest_prefix_reaching_the_mass() {
        let logits = [0.0f32, 10.0, 0.0, 0.0];
        let probs = dense_probabilities(&logits, params(1.0, 0.9, 0), &[]).unwrap();
        assert_eq!(probs[1], 1.0);
        assert!(probs.iter().enumerate().all(|(i, p)| i == 1 || *p == 0.0));
    }

    #[test]
    fn low_temperature_collapses_onto_the_argmax() {
        let logits = [0.0f32, 1.0, 0.5];
        let probs = dense_probabilities(&logits, params(0.01, 1.0, 0), &[]).unwrap();
        assert!(probs[1] > 0.999, "{probs:?}");
    }

    /// The penalties are OFF unless asked for, and "off" has to mean
    /// bit-identical, not merely similar: every measurement, every gate and
    /// every byte-exactness comparison on this fleet predates them.
    #[test]
    fn an_unconfigured_penalty_changes_nothing() {
        let logits = [1.0f32, 2.0, 3.0, 4.0];
        let plain = dense_probabilities(&logits, params(1.0, 1.0, 0), &[]).unwrap();
        let with_history =
            dense_probabilities(&logits, params(1.0, 1.0, 0), &[3, 3, 3, 2]).unwrap();
        assert_eq!(plain, with_history, "no window configured, so no penalty");

        // Configured strength but a zero window is still off, and so is a
        // window with zero strength. Both halves have to be present.
        let no_window = LlamaSamplingParams {
            presence_penalty: 2.0,
            frequency_penalty: 2.0,
            penalty_last_n: 0,
            ..params(1.0, 1.0, 0)
        };
        assert_eq!(
            dense_probabilities(&logits, no_window, &[3, 3, 3]).unwrap(),
            plain
        );
        let no_strength = LlamaSamplingParams {
            presence_penalty: 0.0,
            frequency_penalty: 0.0,
            penalty_last_n: 64,
            ..params(1.0, 1.0, 0)
        };
        assert_eq!(
            dense_probabilities(&logits, no_strength, &[3, 3, 3]).unwrap(),
            plain
        );
    }

    /// The whole point: a token the generation keeps returning to loses mass,
    /// and the one it has not used gains it.
    #[test]
    fn a_repeated_token_loses_its_grip() {
        let logits = [0.0f32, 0.0, 0.0, 3.0];
        let penalised = LlamaSamplingParams {
            presence_penalty: 1.0,
            frequency_penalty: 0.5,
            penalty_last_n: 64,
            ..params(1.0, 1.0, 0)
        };
        let plain = dense_probabilities(&logits, penalised, &[]).unwrap();
        assert!(plain[3] > 0.85, "token 3 dominates before any penalty: {plain:?}");

        // Token 3 five times over: presence once, frequency five times.
        let looped = [3i32, 3, 3, 3, 3];
        let after = dense_probabilities(&logits, penalised, &looped).unwrap();
        assert!(after[3] < plain[3], "the loop's token must lose mass");
        assert!(after[0] > plain[0], "the mass has to go somewhere");
        // 3.0 - (1.0 + 0.5 * 5) = -0.5, now BELOW the untouched entries, so
        // the loop is not merely discouraged, it is outvoted.
        assert!(after[0] > after[3], "{after:?}");
        assert!((after.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }

    /// Frequency is per occurrence and presence is flat, which is the whole
    /// reason to carry both: one of them notices a token used twenty times.
    #[test]
    fn frequency_counts_and_presence_does_not() {
        let logits = [0.0f32, 5.0];
        let presence_only = LlamaSamplingParams {
            presence_penalty: 1.0,
            frequency_penalty: 0.0,
            penalty_last_n: 64,
            ..params(1.0, 1.0, 0)
        };
        let once = dense_probabilities(&logits, presence_only, &[1]).unwrap();
        let twenty = dense_probabilities(&logits, presence_only, &[1; 20]).unwrap();
        assert_eq!(once, twenty, "presence is flat by definition");

        let frequency_only = LlamaSamplingParams {
            presence_penalty: 0.0,
            frequency_penalty: 0.25,
            penalty_last_n: 64,
            ..params(1.0, 1.0, 0)
        };
        let once = dense_probabilities(&logits, frequency_only, &[1]).unwrap();
        let twenty = dense_probabilities(&logits, frequency_only, &[1; 20]).unwrap();
        assert!(twenty[1] < once[1], "frequency has to keep counting");
    }

    /// The window is the last N tokens, not the whole reply. A model that
    /// used a word once at the top of a long answer must be free to use it
    /// again at the bottom — otherwise the penalty stops being a loop-breaker
    /// and starts being a vocabulary ban.
    #[test]
    fn the_window_forgets() {
        // Token 1 is the one under test; token 2 is filler, so the filler's
        // own penalty cannot be mistaken for token 1's.
        let logits = [0.0f32, 5.0, 0.0];
        let short_window = LlamaSamplingParams {
            presence_penalty: 6.0,
            frequency_penalty: 0.0,
            penalty_last_n: 3,
            ..params(1.0, 1.0, 0)
        };
        let plain = dense_probabilities(&logits, short_window, &[]).unwrap();

        // Token 1 is old news: three newer tokens have pushed it out.
        let stale = [1i32, 2, 2, 2];
        let after = dense_probabilities(&logits, short_window, &stale).unwrap();
        assert!(
            after[1] >= plain[1],
            "token 1 left the window and must not be penalised: {after:?}"
        );

        // Inside the window it is penalised, so the test is not vacuous.
        let fresh = [2i32, 2, 1];
        let inside = dense_probabilities(&logits, short_window, &fresh).unwrap();
        assert!(inside[1] < plain[1] * 0.5, "{inside:?}");
    }

    /// The window's penalties ARE penalising the row, bit for bit.
    ///
    /// The sampler never copies the logit row: it is handed the window's few
    /// penalties and subtracts each where it reads that logit. That has to be
    /// exactly the obvious implementation — subtract from a copy, then sample
    /// it unpenalised — so it is asserted against it rather than trusted.
    #[test]
    fn the_window_equals_penalising_the_row() {
        let logits = [0.5f32, 3.0, -1.0, 2.25, 0.0, 4.5];
        let recent = [1i32, 3, 1, 5, 1];
        for temperature in [0.2f32, 0.7, 1.0, 1.8] {
            let penalised = LlamaSamplingParams {
                presence_penalty: 0.75,
                frequency_penalty: 0.4,
                penalty_last_n: 8,
                ..params(temperature, 1.0, 0)
            };
            // The obvious implementation: subtract from the row, then sample.
            let mut by_hand = logits;
            for (index, penalty) in penalty_window(penalised, &recent).unwrap() {
                by_hand[index] -= penalty;
            }
            let expected =
                dense_probabilities(&by_hand, params(temperature, 1.0, 0), &[]).unwrap();
            let actual = dense_probabilities(&logits, penalised, &recent).unwrap();
            assert_eq!(actual, expected, "T={temperature}");
        }
    }

    /// Greedy takes the same answer the penalised row would have given,
    /// including the case that matters: the raw argmax is a token the loop has
    /// been repeating, so the winner has to CHANGE.
    #[test]
    fn an_image_span_ropes_section_major_over_its_grid() {
        // The encoding, pinned. A 3x2 grid at pos0 = 7, taken whole:
        // t is constant over the page, h is the row, w is the column, and
        // the fourth section is unused. Section-major over the batch — all
        // six t's, then all six h's, then all six w's — because that is what
        // the graph reads. Token-major would rope every token at a
        // neighbour's coordinate and read the page in an order it was never
        // laid out in.
        let planes = LlamaSession::image_rope_planes(7, 0, 6, 3).expect("planes");
        assert_eq!(
            planes,
            vec![
                7, 7, 7, 7, 7, 7, // t: the span's own position, for every token
                7, 7, 7, 8, 8, 8, // h: row 0 then row 1
                7, 8, 9, 7, 8, 9, // w: the column within the row
                0, 0, 0, 0, 0, 0, // unused section
            ]
        );
    }

    #[test]
    fn a_chunked_image_span_keeps_its_place_in_the_whole_grid() {
        // A page wider than one prefill batch arrives in chunks, and the
        // second chunk's coordinates are its place in the PAGE, not in the
        // chunk. Restarting per chunk would rope the bottom of the page on
        // top of the top of it — a transcript of a page read twice from the
        // middle, which looks like a transcript.
        let whole = LlamaSession::image_rope_planes(0, 0, 6, 3).expect("whole");
        let second = LlamaSession::image_rope_planes(0, 3, 3, 3).expect("second chunk");
        // The chunk's h/w sections are the tail of the whole span's.
        assert_eq!(&second[3..6], &whole[9..12], "h section");
        assert_eq!(&second[6..9], &whole[15..18], "w section");
    }

    #[test]
    fn an_image_span_of_no_width_is_refused() {
        assert!(LlamaSession::image_rope_planes(0, 0, 4, 0).is_err());
    }

    #[test]
    fn greedy_argmax_agrees_with_the_penalised_row() {
        let logits = [0.0f32, 1.0, 5.0, 4.0];
        let penalties = penalty_window(
            LlamaSamplingParams {
                presence_penalty: 1.0,
                frequency_penalty: 0.5,
                penalty_last_n: 8,
                ..params(1.0, 1.0, 0)
            },
            &[2i32, 2, 2],
        )
        .unwrap();
        // Token 2 is the raw argmax at 5.0 but has been used three times:
        // 5.0 - (1.0 + 1.5) = 2.5, which loses to token 3's untouched 4.0.
        assert_eq!(argmax_token_id(&logits).unwrap(), 2);
        assert_eq!(argmax_penalized(&logits, &penalties).unwrap(), 3);

        let mut by_hand = logits;
        for (index, penalty) in &penalties {
            by_hand[*index] -= penalty;
        }
        assert_eq!(
            argmax_penalized(&logits, &penalties).unwrap(),
            argmax_token_id(&by_hand).unwrap()
        );
    }

    /// A token id that is not a vocabulary index must not panic the sampler.
    /// The window is fed from committed token ids, and a draft vocabulary or a
    /// malformed gguf is exactly the kind of thing that puts a stray value in
    /// one — an out-of-range id is a reason to ignore that entry, never a
    /// reason to take a lane down mid-conversation.
    #[test]
    fn an_out_of_range_token_in_the_window_is_ignored() {
        let logits = [0.0f32, 1.0, 2.0];
        let penalised = LlamaSamplingParams {
            presence_penalty: 1.0,
            frequency_penalty: 0.0,
            penalty_last_n: 8,
            ..params(1.0, 1.0, 0)
        };
        let plain = dense_probabilities(&logits, penalised, &[]).unwrap();
        let junk = dense_probabilities(&logits, penalised, &[-1, 9999, i32::MIN]).unwrap();
        assert_eq!(plain, junk);
    }

    /// The chunked-decode regression, at the level where it actually happened:
    /// a caller that decodes a reply `CHUNK` tokens at a time.
    ///
    /// Re-seeding per chunk (what `continue_sampled` does per call, and what
    /// the chat worker used to do 24 tokens at a time) makes the draw sequence
    /// PERIODIC — chunk 2 replays chunk 1 exactly. Carrying one
    /// `LlamaSamplerState` across the chunks reproduces the single-shot stream
    /// instead. Both halves are asserted: the fix must be equivalent to one
    /// big call, and the old behaviour must be visibly broken so this test
    /// fails if anyone re-seeds again.
    #[test]
    fn a_chunked_generation_carries_one_rng_stream() {
        // A distribution wide enough that a repeated uniform repeats a token.
        let probs: Vec<f32> = (0..64).map(|_| 1.0 / 64.0).collect();
        const CHUNK: usize = 24;
        const TOTAL: usize = 96;

        let single: Vec<i32> = {
            let mut state = LlamaSamplerState::new(7);
            (0..TOTAL)
                .map(|_| draw_dense(&probs, &mut state.rng).unwrap())
                .collect()
        };

        let chunked_carried: Vec<i32> = {
            let mut state = LlamaSamplerState::new(7);
            let mut out = Vec::new();
            while out.len() < TOTAL {
                let want = CHUNK.min(TOTAL - out.len());
                for _ in 0..want {
                    out.push(draw_dense(&probs, &mut state.rng).unwrap());
                }
            }
            out
        };
        assert_eq!(
            chunked_carried, single,
            "carrying the sampler state across chunks must equal one call"
        );

        let chunked_reseeded: Vec<i32> = {
            let mut out = Vec::new();
            while out.len() < TOTAL {
                // The bug: a fresh state per chunk, from the same seed.
                let mut state = LlamaSamplerState::new(7);
                let want = CHUNK.min(TOTAL - out.len());
                for _ in 0..want {
                    out.push(draw_dense(&probs, &mut state.rng).unwrap());
                }
            }
            out
        };
        assert_eq!(
            &chunked_reseeded[..CHUNK],
            &chunked_reseeded[CHUNK..2 * CHUNK],
            "re-seeding per chunk repeats the whole chunk verbatim"
        );
        assert_ne!(
            chunked_reseeded, single,
            "re-seeding per chunk must not be mistaken for the correct stream"
        );
    }

    #[test]
    fn a_draw_follows_the_distribution() {
        let probs = [0.25f32, 0.0, 0.75];
        let mut rng = Xorshift64::new(11);
        let mut counts = [0u32; 3];
        for _ in 0..20_000 {
            counts[draw_dense(&probs, &mut rng).unwrap() as usize] += 1;
        }
        assert_eq!(counts[1], 0);
        let share = counts[2] as f32 / 20_000.0;
        assert!((share - 0.75).abs() < 0.02, "{counts:?}");
    }

    /// The whole point of rejection sampling: the emitted token distribution
    /// must be the TARGET distribution, whatever the draft proposes.
    #[test]
    fn speculative_rejection_sampling_preserves_the_target_distribution() {
        let target = [0.5f32, 0.3, 0.15, 0.05];
        for draft in [
            [0.25f32, 0.25, 0.25, 0.25],
            [0.9, 0.05, 0.03, 0.02],
            [0.05, 0.05, 0.05, 0.85],
            [0.5, 0.3, 0.15, 0.05],
        ] {
            let sparse: Vec<(u32, f32)> = draft
                .iter()
                .enumerate()
                .map(|(token, probability)| (token as u32, *probability))
                .collect();
            let residual = dense_residual(&target, &sparse);
            let accept_total: f32 = (0..4)
                .map(|token| draft[token] * speculative_acceptance(target[token], draft[token]))
                .sum();
            for token in 0..4 {
                let emitted = draft[token] * speculative_acceptance(target[token], draft[token])
                    + (1.0 - accept_total) * residual[token];
                assert!(
                    (emitted - target[token]).abs() < 1e-5,
                    "draft {draft:?} token {token}: emitted {emitted} vs target {}",
                    target[token]
                );
            }
        }
    }

    /// A draft head that can only propose PART of the vocabulary must still
    /// leave the emitted distribution equal to the target — that is what makes
    /// the restricted draft head free of quality cost.
    #[test]
    fn a_partial_draft_vocabulary_still_preserves_the_target() {
        let target = [0.5f32, 0.3, 0.15, 0.05];
        // The draft head covers only tokens 0 and 1; 2 and 3 are unreachable
        // to it and must arrive entirely through the residual.
        for draft in [
            vec![(0u32, 0.5f32), (1, 0.5)],
            vec![(0u32, 1.0f32)],
            vec![(1u32, 0.9f32), (0, 0.1)],
        ] {
            let residual = dense_residual(&target, &draft);
            let accept_total: f32 = draft
                .iter()
                .map(|(token, q)| q * speculative_acceptance(target[*token as usize], *q))
                .sum();
            for token in 0..4 {
                let proposed = draft
                    .iter()
                    .find(|(id, _)| *id as usize == token)
                    .map(|(_, q)| *q)
                    .unwrap_or(0.0);
                let emitted = proposed * speculative_acceptance(target[token], proposed)
                    + (1.0 - accept_total) * residual[token];
                assert!(
                    (emitted - target[token]).abs() < 1e-5,
                    "draft {draft:?} token {token}: emitted {emitted} vs {}",
                    target[token]
                );
            }
        }
    }

    #[test]
    fn xorshift_is_seed_deterministic() {
        let mut a = Xorshift64::new(3);
        let mut b = Xorshift64::new(3);
        let mut c = Xorshift64::new(4);
        let first: Vec<u64> = (0..8).map(|_| a.next_u64()).collect();
        let second: Vec<u64> = (0..8).map(|_| b.next_u64()).collect();
        let other: Vec<u64> = (0..8).map(|_| c.next_u64()).collect();
        assert_eq!(first, second);
        assert_ne!(first, other);
    }

    /// The verify batch writes `draft_max + 1` carry rows starting one past the
    /// last committed row, so the ring must never wrap back onto that row.
    /// The lane facts a batched speculative round is driven by, at base 0 —
    /// which is what the single-stream verify now delegates as.
    fn solo_lane(tokens: &[i32], resume: usize) -> SpecLane<'_> {
        SpecLane {
            lane: 0,
            kv_base: 0,
            state_base: 0,
            live_state_offset: resume,
            fill: tokens.len(),
            mtp_filled: tokens.len(),
            tokens,
            first: 1,
        }
    }

    #[test]
    fn a_solo_lane_asks_the_mask_builder_for_its_single_sequence_path() {
        // Empty is not an optimisation. An all-zero lower-bound vector and an
        // ABSENT one take different paths through the mask builder, and only
        // the absent one is the path a single-stream decode has always taken.
        // A solo lane that started emitting zeros would still be correct and
        // would stop being byte-identical, which is the one promise this lane
        // makes about solo.
        let tokens = [7, 8, 9];
        let lane = solo_lane(&tokens, 0);
        assert!(slot_lower_bounds(&[lane]).expect("bounds").is_empty());
        assert!(slot_lower_bounds_per_token(&[lane], 4)
            .expect("bounds")
            .is_empty());
    }

    #[test]
    fn a_lane_above_zero_bounds_every_token_it_contributes() {
        let a = [1, 2];
        let b = [3, 4];
        let lanes = [
            solo_lane(&a, 0),
            SpecLane {
                lane: 1,
                kv_base: 8192,
                state_base: 5,
                ..solo_lane(&b, 0)
            },
        ];
        assert_eq!(slot_lower_bounds(&lanes).expect("bounds"), vec![0, 8192]);
        // Per token, in the batch's own sequence-major order: lane 0's tokens
        // then lane 1's. A bound that drifted out of step with the tokens
        // would let a lane read below its own base, into whatever the
        // neighbour beneath it is holding.
        assert_eq!(
            slot_lower_bounds_per_token(&lanes, 3).expect("bounds"),
            vec![0, 0, 0, 8192, 8192, 8192]
        );
    }

    #[test]
    fn the_draft_head_never_claims_a_position_it_did_not_ingest() {
        // Depth 0: nothing was drafted, so nothing was ingested. Claiming one
        // leaves a hole the next catch-up skips, after which the draft head is
        // conditioned on a token it never read — and the only symptom is
        // proposals quietly getting worse.
        assert_eq!(draft_head_fill_after(0), 0);
        // The shipped default: only `first` is trustworthy, because the draft
        // chain's own tokens may have been rejected.
        assert_eq!(draft_head_fill_after(3), 1);
        assert_eq!(draft_head_fill_after(1), 1);
    }

    #[test]
    fn carry_ring_always_clears_a_verify_batch() {
        for prefill in [1usize, 32, 256, 4096] {
            for draft_max in [1usize, 2, 4, 8] {
                let ring = mtp_carry_ring(prefill, draft_max, 262144);
                assert!(ring >= draft_max + 2, "ring {ring} draft_max {draft_max}");
                assert!(ring >= prefill, "ring {ring} prefill {prefill}");
            }
        }
        // A tiny context cannot force a ring smaller than one verify batch.
        assert!(mtp_carry_ring(1, 4, 4) >= 6);
    }

    #[test]
    fn pooled_recurrent_row_count_eliminates_static_bloat_at_sixteen_slots() -> Result<()> {
        use super::{
            default_solo_checkpoint_rows, plan_from_parts, recurrent_bytes_per_row,
            recurrent_row_count, HybridCacheTemplate, LlamaSessionConfig, GRAPH_KEY_BUCKET,
        };
        use crate::runtime::HybridHiddenCarrySpec;
        use crate::slots::SOLO_DRAFT_MAX;
        use crate::TensorType;

        // 16 slots + 4 pooled rollback rows = 20 rows (4x smaller than 16 * 5 = 80).
        assert_eq!(recurrent_row_count(16, SOLO_DRAFT_MAX)?, 20);
        assert_eq!(recurrent_row_count(16, 0)?, 16);
        assert_eq!(recurrent_row_count(1, SOLO_DRAFT_MAX)?, 5);
        assert_eq!(default_solo_checkpoint_rows(16, SOLO_DRAFT_MAX), vec![16, 17, 18, 19]);
        assert_eq!(default_solo_checkpoint_rows(1, SOLO_DRAFT_MAX), vec![1, 2, 3, 4]);
        assert!(default_solo_checkpoint_rows(16, 0).is_empty());

        let main = attention_memory_spec(&[3], 256, GRAPH_KEY_BUCKET as u32);
        let mut mtp = attention_memory_spec(&[4], 256, GRAPH_KEY_BUCKET as u32);
        mtp.hidden_carry = Some(HybridHiddenCarrySpec {
            tensor_name: "carry".into(),
            hidden_size: 128,
        });
        let template = HybridCacheTemplate {
            attention_layers: vec![3, 4],
            recurrent_layers: (0..30).collect(),
            attention_k_width: 1024,
            attention_v_width: 1024,
            recurrent_r_width: 32,
            recurrent_s_width: 64,
        };
        let config = LlamaSessionConfig {
            prefill_batch_size: 512,
            spec_draft_max: SOLO_DRAFT_MAX,
            max_sequences: 16,
            recurrent_r_type: TensorType::F16,
            recurrent_s_type: TensorType::F32,
            ..Default::default()
        };
        let per_row = recurrent_bytes_per_row(&template, config)?;
        let planned = plan_from_parts(
            config,
            65_536,
            8192,
            per_row,
            &main,
            Some(&mtp),
            0,
            super::ExecBackendKind::Cuda,
            &[],
        )?;
        let carry_bytes = (2048 + 2) * 128 * 4 * 16;
        assert_eq!(planned.state, 20 * per_row + carry_bytes);
        assert!(
            planned.state < 80 * per_row + carry_bytes,
            "pooled 16-slot recurrent state must stay far below static 80-row allocation"
        );
        Ok(())
    }

    #[test]
    fn shared_prefix_snapshot_accounts_zero_copy_and_materialised_modes() -> Result<()> {
        use std::collections::BTreeMap;
        use crate::slots::SharedPrefixSnapshot;

        let mut recurrent = BTreeMap::new();
        recurrent.insert(0u32, (vec![0u8; 32], vec![0u8; 128]));
        let zero_copy = SharedPrefixSnapshot::new(
            "sys-v1",
            vec![1, 2, 3, 4],
            4,
            0,
            Some(0),
            recurrent.clone(),
            None,
            None,
        )?;
        assert!(zero_copy.is_zero_copy_kv());
        assert_eq!(zero_copy.attention_kv_bytes(), 0);
        assert_eq!(zero_copy.recurrent_bytes(), 160);

        let mut attn = BTreeMap::new();
        attn.insert(3u32, (vec![0u8; 512], vec![0u8; 512]));
        let materialised = SharedPrefixSnapshot::new(
            "sys-v1-copy",
            vec![1, 2, 3, 4],
            4,
            0,
            Some(0),
            recurrent,
            Some(attn),
            None,
        )?;
        assert!(!materialised.is_zero_copy_kv());
        assert_eq!(materialised.attention_kv_bytes(), 1024);
        assert_eq!(materialised.recurrent_bytes(), 160);
        assert_eq!(materialised.to_cache_entry().kv_len, 4);
        Ok(())
    }
}

#[cfg(test)]
mod argmax_tests {
    use super::argmax_token_id;

    #[test]
    fn argmax_picks_the_first_maximum() {
        assert_eq!(argmax_token_id(&[0.0, 3.0, 1.0, 3.0]).unwrap(), 1);
        assert_eq!(argmax_token_id(&[-1.0, -2.0, -0.5]).unwrap(), 2);
        assert_eq!(argmax_token_id(&[5.0]).unwrap(), 0);
    }

    #[test]
    fn argmax_skips_nan_but_still_answers_when_all_nan() {
        assert_eq!(argmax_token_id(&[f32::NAN, 1.0, f32::NAN]).unwrap(), 1);
        let all_nan = [f32::NAN, f32::NAN];
        assert!(argmax_token_id(&all_nan).is_ok());
    }

    #[test]
    fn argmax_rejects_empty() {
        assert!(argmax_token_id(&[]).is_err());
    }

    #[test]
    fn argmax_handles_negative_infinity_rows() {
        // one_hot_logits produces exactly this shape.
        let mut logits = vec![f32::NEG_INFINITY; 8];
        logits[5] = 0.0;
        assert_eq!(argmax_token_id(&logits).unwrap(), 5);
    }
}

#[cfg(test)]
mod nucleus_tests {
    use super::{host_distribution, LlamaSamplingParams};

    fn params(top_p: f32) -> LlamaSamplingParams {
        LlamaSamplingParams {
            temperature: 1.0,
            top_p,
            top_k: 0,
            seed: 7,
            ..Default::default()
        }
    }

    fn dense_probabilities(
        logits: &[f32],
        params: LlamaSamplingParams,
        recent: &[i32],
    ) -> crate::Result<Vec<f32>> {
        Ok(host_distribution(logits, params, recent)?.to_dense(logits.len()))
    }

    /// The candidate cap must not change the answer: a nucleus wider than the
    /// cap has to fall back to the exact ranking. A near-uniform vocabulary
    /// larger than the sampler's candidates with top_p 0.99 is exactly that case.
    #[test]
    fn wide_nucleus_falls_back_to_the_exact_ranking() {
        let vocab = 4096;
        let logits: Vec<f32> = (0..vocab).map(|i| (i % 7) as f32 * 1e-3).collect();
        let probs = dense_probabilities(&logits, params(0.99), &[]).unwrap();
        let kept = probs.iter().filter(|p| **p > 0.0).count();
        assert!(kept > 1024, "kept {kept}, expected the full nucleus");
        assert!((probs.iter().sum::<f32>() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn narrow_nucleus_matches_the_full_sort() {
        let mut logits = vec![0.0f32; 4096];
        logits[10] = 24.0;
        logits[20] = 23.0;
        logits[30] = 22.0;
        let probs = dense_probabilities(&logits, params(0.9), &[]).unwrap();
        // The three peaks carry all the mass, so the nucleus is just them and
        // it fits well inside the candidate cap.
        assert!(probs[10] > 0.0 && probs[20] > 0.0);
        assert_eq!(probs[0], 0.0);
        assert_eq!(probs.iter().filter(|p| **p > 0.0).count(), 2);
        assert!((probs.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }
}
