//! The looped language model of ACE Music V1 Flash. 24 physical layers run as
//! 32: a prelude of eight, the middle eight twice, a coda of eight. Core
//! visits share weights and nothing else, so every visit has its own keys and
//! values or its own recurrent state.
//!
//! One arena serves a whole song. The stages (plan, score, music) continue the
//! same caches and differ only in the output head they read.

use crate::ace_flash::*;
use crate::ace_flash_qwen35::*;
use crate::ace_flash_tokenizer::*;
use crate::backend::{DeviceGraphSession, DeviceRuntime};
use crate::music3_ar::TorchPhilox;
use crate::yue2_graph::{bf16, bytes_f32, leaf, padded, read_output};
use crate::yue2_pipeline::torch_cpu_randn;
use crate::{DiffusionError, Result};
use makepad_ai_llm::{Context, Graph, Op, TensorId, TensorType};

/// Prompt rows run in blocks of these sizes; the last row always runs alone,
/// through a head.
const PREFILL_BLOCKS: [usize; 3] = [256, 32, 4];
/// The first attention width; each further graph doubles it.
const KEY_BUCKET: usize = 2048;

#[derive(Clone, Debug, PartialEq)]
pub struct FlashLoop { pub prelude: usize, pub core: usize, pub coda: usize, pub depth: usize, pub eps: f32 }

impl FlashLoop {
    pub const RELEASED: Self = Self { prelude: 8, core: 8, coda: 8, depth: 2, eps: 1.0e-6 };

    /// The physical layer of every logical visit, in order.
    fn visits(&self) -> Vec<usize> {
        let core = self.prelude..self.prelude + self.core;
        (0..self.prelude).chain((0..self.depth).flat_map(|_| core.clone())).chain(core.end..core.end + self.coda).collect()
    }

    /// The core visit that starts at this logical layer.
    fn entry(&self, visit: usize) -> Option<usize> {
        let at = visit.checked_sub(self.prelude)?;
        (at % self.core == 0 && at / self.core < self.depth).then(|| at / self.core)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LmHead {
    /// Every token before the music tokens.
    Text,
    /// The two end tokens, then the music tokens.
    Music,
}

const MUSIC_ENDS: [u32; 2] = [ENDOFTEXT, IM_END];

impl LmHead {
    /// Music first: a row whose scores nobody reads runs through the first
    /// head there is, and that is the small one.
    pub(crate) const ALL: [Self; 2] = [Self::Music, Self::Text];
    fn weight(self) -> &'static str { match self { Self::Text => "head.text", Self::Music => "head.music" } }
    fn ranges(self) -> Vec<(usize, usize)> {
        match self {
            Self::Text => vec![(0, MUSIC_FIRST as usize)],
            Self::Music => MUSIC_ENDS.iter().map(|&t| (t as usize, 1)).chain([(MUSIC_FIRST as usize, MUSIC_CODES as usize)]).collect(),
        }
    }
    pub fn rows(self) -> usize { self.ranges().iter().map(|r| r.1).sum() }
    /// The token a row of this head scores.
    pub fn token(self, row: usize) -> u32 {
        match self { Self::Text => row as u32, Self::Music => MUSIC_ENDS.get(row).copied().unwrap_or(MUSIC_FIRST + row as u32 - 2) }
    }
    fn row(self, token: u32) -> Option<usize> {
        match self {
            Self::Text => (token < MUSIC_FIRST).then_some(token as usize),
            Self::Music => MUSIC_ENDS.iter().position(|&t| t == token).or_else(|| music_code(token).map(|c| c as usize + 2)),
        }
    }
}

// --- the device model ------------------------------------------------------

#[derive(Clone, Copy)]
enum Slot { Kv(KvSlot), Gdn(GdnSlot) }

struct Step {
    graph: Graph,
    n: usize,
    keys: usize,
    head: Option<LmHead>,
    embeds: TensorId,
    start: TensorId,
    pos: TensorId,
    rows: TensorId,
    mask: TensorId,
    output: TensorId,
}

struct LoopLeaves { scale: TensorId, decay: TensorId, eps: TensorId }

pub struct FlashLm<S> {
    // Sessions drop before the context they were compiled against.
    sessions: Vec<DeviceGraphSession>,
    ctx: Context,
    steps: Vec<Step>,
    slots: Vec<Slot>,
    source: S,
    cfg: Qwen35Config,
    capacity: usize,
    /// The loop's initial state for every position, as BF16 words.
    initial: Vec<u16>,
    /// The next step clears the recurrent state before it runs.
    fresh: bool,
    tokens: Vec<u32>,
}

const LM_PREFIX: &str = "model.language_model";
const PROJECTION: &str = "loop.projection";

/// The language model's two files under one roof.
pub struct LmWeights { pub model: FlashWeights, pub injection: FlashWeights }

impl LmWeights {
    /// `dir` holds `model.safetensors` and `loop/weights.safetensors`.
    pub fn open(dir: impl AsRef<std::path::Path>) -> Result<Self> {
        let dir = dir.as_ref();
        Ok(Self {
            model: FlashWeights::open(dir.join("model.safetensors"))?,
            injection: FlashWeights::open_as(dir.join("loop/weights.safetensors"), "loop.")?,
        })
    }
    fn of(&self, name: &str) -> &FlashWeights { if name.starts_with("loop.") { &self.injection } else { &self.model } }
}

impl WeightSource for LmWeights {
    fn shape(&self, name: &str) -> Option<Vec<u64>> { self.of(name).shape(name) }
    fn rows_f32(&self, name: &str, first: usize, count: usize) -> Result<Vec<f32>> { self.of(name).rows_f32(name, first, count) }
}

/// Attention widths from `first` up to the whole cache.
fn key_buckets(capacity: usize, first: usize) -> Vec<usize> {
    let mut keys = vec![first.min(capacity)];
    while keys[keys.len() - 1] < capacity { keys.push((keys[keys.len() - 1] * 2).min(capacity)); }
    keys
}

fn step_bytes(cfg: &Qwen35Config, n: usize, keys: usize) -> usize {
    2 * padded(n * cfg.hidden * 4) + padded(n * 4) + padded(n * cfg.kv_heads * 4) + mask_bytes(n, keys)
}

/// The boundary before each core visit. `write` is made on the first visit
/// and reused; the state it lands on is the initial table there and the
/// hidden rows after. The write's direction is removed from the state first.
fn inject(t: &mut Tower, hidden: TensorId, start: TensorId, write: &mut Option<TensorId>, l: &LoopLeaves) -> IrResult<TensorId> {
    let (state, write) = match *write {
        Some(w) => (hidden, w),
        None => {
            let w = t.linear(hidden, PROJECTION)?;
            let w = t.ctx.binary_like_a(Op::Mul, w, l.scale, ACT)?;
            *write = Some(w);
            (start, w)
        }
    };
    let kept = t.ctx.binary_like_a(Op::Mul, state, l.decay, ACT)?;
    let dot = t.ctx.binary_like_a(Op::Mul, kept, write, ACT)?;
    let dot = t.ctx.sum_rows(dot, ACT)?;
    let size = t.ctx.binary_like_a(Op::Mul, write, write, ACT)?;
    let size = t.ctx.sum_rows(size, ACT)?;
    let size = t.ctx.binary_like_a(Op::Add, size, l.eps, ACT)?;
    let coeff = t.ctx.binary_like_a(Op::Div, dot, size, ACT)?;
    let along = t.ctx.binary_like_a(Op::Mul, write, coeff, ACT)?;
    let kept = t.ctx.binary_like_a(Op::Sub, kept, along, ACT)?;
    t.ctx.binary_like_a(Op::Add, kept, write, ACT)
}

#[allow(clippy::too_many_arguments)]
fn build_step(arena: &mut Arena, cfg: &Qwen35Config, topology: &FlashLoop, slots: &[Slot], leaves: &LoopLeaves, row: TensorId, n: usize, keys: usize, head: Option<LmHead>) -> IrResult<Step> {
    let shape = [cfg.hidden as i64, n as i64];
    let embeds = leaf(&mut arena.ctx, TensorType::F32, &shape)?;
    let start = leaf(&mut arena.ctx, TensorType::F32, &shape)?;
    let pos = leaf(&mut arena.ctx, TensorType::I32, &[n as i64])?;
    let rows = leaf(&mut arena.ctx, TensorType::I32, &[(n * cfg.kv_heads) as i64])?;
    let mask = mask_leaf(&mut arena.ctx, n, keys)?;
    let mut graph = Graph::new();
    let mut t = Tower { ctx: &mut arena.ctx, ids: &arena.ids, cfg, prefix: LM_PREFIX };
    let mut x = embeds;
    let mut write = None;
    for (visit, layer) in topology.visits().into_iter().enumerate() {
        if topology.entry(visit).is_some() { x = inject(&mut t, x, start, &mut write, leaves)?; }
        let y = t.input_norm(x, layer)?;
        let mixed = match slots[visit] {
            Slot::Kv(slot) => t.full(y, layer, n, slot, FullInputs { pos, rows, mask, keys })?,
            Slot::Gdn(slot) => t.delta(&mut graph, y, layer, n, LinearInputs { slot, row, keep: true, reverse: None })?,
        };
        x = t.close(x, mixed.out, layer)?;
    }
    let output = match head {
        Some(head) => {
            let y = t.norm(x, &format!("{LM_PREFIX}.norm"))?;
            t.linear(y, head.weight())?
        }
        None => x,
    };
    graph.build_forward_expand(&arena.ctx, output)?;
    graph.add_leaf(output);
    Ok(Step { graph, n, keys, head, embeds, start, pos, rows, mask, output })
}

impl FlashLm<LmWeights> {
    /// Load for sequences of up to `context` tokens, prompt included.
    pub fn load(source: LmWeights, context: usize) -> Result<Self> {
        Self::with_config(source, Qwen35Config::LARGE, FlashLoop::RELEASED, context, !bf16_requested(), &LmHead::ALL)
    }
}

/// `ACE_FLASH_LM_BF16=1` keeps the linears unquantized, for comparisons.
pub(crate) fn bf16_requested() -> bool { std::env::var("ACE_FLASH_LM_BF16").is_ok_and(|v| v == "1") }

impl<S: WeightSource> FlashLm<S> {
    pub fn with_config(source: S, cfg: Qwen35Config, topology: FlashLoop, context: usize, q8: bool, heads: &[LmHead]) -> Result<Self> {
        if !(1..=3).contains(&topology.depth) || topology.prelude + topology.core + topology.coda != cfg.layers || topology.core == 0 {
            return Err(DiffusionError::model(format!("flash loop {topology:?} does not cover {} layers", cfg.layers)));
        }
        if context == 0 || context > LM_CONTEXT {
            return Err(DiffusionError::workflow(format!("flash context {context} is outside 1..={LM_CONTEXT}")));
        }
        let capacity = context.next_multiple_of(KEY_ALIGN);
        let mut specs = tower_specs(&cfg, LM_PREFIX, q8);
        specs.push(WeightSpec::new(format!("{LM_PREFIX}.norm.weight"), &[cfg.hidden], Pack::F32, Fold::AddOne));
        specs.push(WeightSpec::new(format!("{PROJECTION}.weight"), &[cfg.hidden, cfg.hidden], Pack::Half, Fold::Keep));
        for head in heads {
            // The head is the embedding table; a stage reads only its rows.
            specs.push(WeightSpec::sliced(&format!("{}.weight", head.weight()), &format!("{LM_PREFIX}.embed_tokens.weight"),
                [LM_VOCAB, cfg.hidden], head.ranges(), if q8 { Pack::Q8 } else { Pack::Half }));
        }
        for name in ["loop.dt_bias", "loop.log_a"] {
            if source.shape(name) != Some(vec![cfg.hidden as u64]) { return Err(DiffusionError::model(format!("flash {name} is not [{}]", cfg.hidden))); }
        }
        // softplus(dt), and exp(-softplus(dt) * exp(log_a)): worked out in f32,
        // then rounded to BF16, as the release's `flash_loop.py` does.
        let scale: Vec<f32> = source.rows_f32("loop.dt_bias", 0, cfg.hidden)?.iter().map(|&v| if v > 30.0 { v } else { v.exp().ln_1p() }).collect();
        let decay: Vec<f32> = source.rows_f32("loop.log_a", 0, cfg.hidden)?.iter().zip(&scale).map(|(a, s)| bf16((-s * a.exp()).exp())).collect();
        let scale: Vec<f32> = scale.into_iter().map(bf16).collect();

        let visits = topology.visits();
        let shapes: Vec<(usize, usize, Option<LmHead>)> = key_buckets(capacity, KEY_BUCKET).into_iter().flat_map(|keys| {
            PREFILL_BLOCKS.iter().filter(move |&&n| n <= keys).map(move |&n| (n, keys, None))
                .chain(heads.iter().map(move |&h| (1, keys, Some(h))))
        }).collect();
        let state_bytes = visits.iter().map(|&l| if cfg.is_full(l) { cfg.kv_bytes(capacity) } else { cfg.gdn_state_bytes() }).sum::<usize>()
            + shapes.iter().map(|&(n, keys, _)| step_bytes(&cfg, n, keys)).sum::<usize>()
            + 2 * padded(cfg.hidden * 4) + 2 * padded(4);
        let runtime = DeviceRuntime::new()?;
        let mut arena = Arena::load(&source, &runtime, specs, state_bytes, "flash language model")?;
        let (slots, leaves, row, steps) = (|| -> IrResult<_> {
            let ctx = &mut arena.ctx;
            let slots = visits.iter().map(|&l| Ok(if cfg.is_full(l) { Slot::Kv(KvSlot::new(ctx, &cfg, capacity)?) } else { Slot::Gdn(GdnSlot::new(ctx, &cfg)?) }))
                .collect::<IrResult<Vec<_>>>()?;
            let leaves = LoopLeaves {
                scale: leaf(ctx, TensorType::F32, &[cfg.hidden as i64])?, decay: leaf(ctx, TensorType::F32, &[cfg.hidden as i64])?,
                eps: leaf(ctx, TensorType::F32, &[1])?,
            };
            let row = leaf(ctx, TensorType::I32, &[1])?;
            let steps = shapes.iter().map(|&(n, keys, head)| build_step(&mut arena, &cfg, &topology, &slots, &leaves, row, n, keys, head))
                .collect::<IrResult<Vec<_>>>()?;
            Ok((slots, leaves, row, steps))
        })().map_err(DiffusionError::model)?;
        let initial = [
            (leaves.scale, bytes_f32(&scale).to_vec()), (leaves.decay, bytes_f32(&decay).to_vec()),
            (leaves.eps, topology.eps.to_le_bytes().to_vec()), (row, 0i32.to_le_bytes().to_vec()),
        ];
        let names: Vec<String> = steps.iter().map(|s| format!("flash LM rows={} keys={} head={:?}", s.n, s.keys, s.head)).collect();
        let outputs: Vec<[TensorId; 1]> = steps.iter().map(|s| [s.output]).collect();
        let family: Vec<_> = steps.iter().zip(&names).zip(&outputs)
            .map(|((s, name), o)| (name.as_str(), &s.graph, if s.head.is_some() { &o[..] } else { &[] })).collect();
        let sessions = arena.compile(&source, &runtime, &family, &initial)?;
        Ok(Self { sessions, ctx: arena.ctx, steps, slots, source, initial: initial_state(capacity, cfg.hidden), cfg, capacity, fresh: false, tokens: Vec::new() })
    }

    fn run(&mut self, step: usize, tokens: &[u32], start: usize) -> Result<Vec<f32>> {
        let (s, hidden, end) = (&self.steps[step], self.cfg.hidden, start + tokens.len());
        let mut embeds = Vec::with_capacity(tokens.len() * hidden);
        for &token in tokens {
            embeds.extend(self.source.rows_f32(&format!("{LM_PREFIX}.embed_tokens.weight"), token as usize, 1)?);
        }
        let initial: Vec<f32> = self.initial[start * hidden..end * hidden].iter().map(|&w| f32::from_bits((w as u32) << 16)).collect();
        let pos: Vec<i32> = (start..end).map(|p| p as i32).collect();
        let rows = cache_rows(&self.cfg, start, s.n, self.capacity);
        let mask = mask_f16(s.n, s.keys, |q| start + q + 1);
        let wanted = if s.head.is_some() { &[s.output][..] } else { &[] };
        let mut writes: Vec<(TensorId, &[u8])> = vec![(s.embeds, bytes_f32(&embeds)), (s.start, bytes_f32(&initial)),
            (s.pos, bytes_i32(&pos)), (s.rows, bytes_i32(&rows)), (s.mask, &mask)];
        // Old keys and values stay behind the mask; recurrent state has none.
        let zero = vec![0u8; if self.fresh { 4 * self.cfg.conv_state_len().max(self.cfg.ssm_state_len()) } else { 0 }];
        if self.fresh {
            for slot in &self.slots {
                let Slot::Gdn(g) = slot else { continue };
                writes.push((g.conv, &zero[..self.cfg.conv_state_len() * 4]));
                writes.push((g.ssm, &zero[..self.cfg.ssm_state_len() * 4]));
            }
        }
        let mut run = self.sessions[step].execute(&self.ctx, &writes, wanted)?;
        self.fresh = false;
        Ok(run.outputs.remove(&s.output).map_or_else(Vec::new, |b| read_output(&b)))
    }
}

/// `randn(CONTEXT, hidden) / sqrt(hidden)` under torch's CPU seed 42, in
/// BF16. The generator fills in order, so a shorter table is its first rows.
fn initial_state(rows: usize, hidden: usize) -> Vec<u16> {
    let scale = 1.0 / (hidden as f32).sqrt();
    torch_cpu_randn(42, rows * hidden).into_iter().map(|v| (bf16(v * scale).to_bits() >> 16) as u16).collect()
}

/// A causal model that keeps what it has read.
pub trait TokenModel {
    fn capacity(&self) -> usize;
    fn tokens(&self) -> &[u32];
    fn reset(&mut self) -> Result<()>;
    /// Read more tokens, and score what follows the last one. A cancelled
    /// model has read a prefix of them and can go on from there.
    fn feed(&mut self, tokens: &[u32], head: LmHead, cancel: &dyn Fn() -> bool) -> Result<Vec<f32>>;

    /// Bring the model to exactly `prefix`. Recurrent state cannot step
    /// back, so anything but a continuation starts over.
    fn seek(&mut self, prefix: &[u32], head: LmHead, cancel: &dyn Fn() -> bool) -> Result<Vec<f32>> {
        if prefix.len() > self.tokens().len() && prefix.starts_with(self.tokens()) {
            let rest = prefix[self.tokens().len()..].to_vec();
            return self.feed(&rest, head, cancel);
        }
        self.reset()?;
        self.feed(prefix, head, cancel)
    }
}

impl<S: WeightSource> TokenModel for FlashLm<S> {
    fn capacity(&self) -> usize { self.capacity }
    fn tokens(&self) -> &[u32] { &self.tokens }

    fn reset(&mut self) -> Result<()> {
        self.tokens.clear();
        self.fresh = true;
        Ok(())
    }

    fn feed(&mut self, tokens: &[u32], head: LmHead, cancel: &dyn Fn() -> bool) -> Result<Vec<f32>> {
        let end = self.tokens.len() + tokens.len();
        if tokens.is_empty() || end > self.capacity || tokens.iter().any(|&t| t as usize >= LM_VOCAB) {
            return Err(DiffusionError::workflow(format!("flash language model: {} tokens after {} of {}", tokens.len(), self.tokens.len(), self.capacity)));
        }
        let mut rest = tokens;
        loop {
            if cancel() { return Err(DiffusionError::Cancelled); }
            let start = self.tokens.len();
            let left = rest.len();
            let n = PREFILL_BLOCKS.iter().copied().find(|&n| n < left).unwrap_or(1);
            // A lone row before the last still needs a graph: the first head's.
            let wanted = (left == 1).then_some(head);
            let step = self.steps.iter().position(|s| s.n == n && s.keys >= start + n && (n > 1 || wanted.is_none() || s.head == wanted))
                .ok_or_else(|| DiffusionError::model("flash language model has no graph for this block"))?;
            let logits = self.run(step, &rest[..n], start)?;
            self.tokens.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            if rest.is_empty() { return Ok(logits); }
        }
    }
}

// --- sampling --------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageSampling {
    pub temperature: f32,
    pub top_k: usize,
    pub top_p: f32,
    /// Applied once for every time a token occurs in the last `window`.
    pub penalty: f32,
    pub window: usize,
}

impl StageSampling {
    pub const PLAN: Self = Self { temperature: 1.0, top_k: 30, top_p: 0.9, penalty: 1.0, window: 0 };
    pub const SCORE: Self = Self { temperature: 0.7, top_k: 30, top_p: 0.9, penalty: 1.005, window: 100 };
    pub const MUSIC: Self = Self { temperature: 1.0, top_k: 100, top_p: 0.95, penalty: 1.2, window: 50 };

    fn penalizes(&self) -> bool { self.penalty != 1.0 && self.window > 0 }
}

/// The rows left to draw from and their probabilities, likeliest first.
/// `history` holds the stage's own tokens.
fn distribution(logits: &[f32], head: LmHead, s: &StageSampling, history: &[u32], allowed: fn(u32) -> bool) -> Vec<(usize, f32)> {
    let mut rows: Vec<(usize, f32)> = logits.iter().enumerate()
        .filter(|&(row, v)| v.is_finite() && allowed(head.token(row))).map(|(row, &v)| (row, v)).collect();
    if s.penalizes() {
        // Rows stay in order, so each seen token is a search away.
        let mut seen: Vec<usize> = history[history.len().saturating_sub(s.window)..].iter().filter_map(|&t| head.row(t)).collect();
        seen.sort_unstable();
        for run in seen.chunk_by(|a, b| a == b) {
            let Ok(at) = rows.binary_search_by_key(&run[0], |r| r.0) else { continue };
            let factor = s.penalty.powi(run.len() as i32);
            let v = &mut rows[at].1;
            *v = if *v < 0.0 { *v * factor } else { *v / factor };
        }
    }
    let order = |a: &(usize, f32), b: &(usize, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
    let k = if s.temperature == 0.0 { 1 } else { s.top_k.max(1) };
    if k < rows.len() {
        rows.select_nth_unstable_by(k - 1, order);
        rows.truncate(k);
    }
    rows.sort_unstable_by(order);
    let Some(&(_, best)) = rows.first() else { return rows };
    let temperature = if s.temperature == 0.0 { 1.0 } else { s.temperature };
    for r in &mut rows { r.1 = ((r.1 - best) / temperature).exp(); }
    let total: f32 = rows.iter().map(|r| r.1).sum();
    let mut before = 0.0;
    let mut kept = 0.0;
    rows.retain_mut(|r| {
        r.1 /= total;
        let keep = before <= s.top_p;
        before += r.1;
        if keep { kept += r.1; }
        keep
    });
    for r in &mut rows { r.1 /= kept; }
    rows
}

/// Draw one token: Gumbel-max over torch's generator, a uniform per token id.
fn draw(rows: &[(usize, f32)], head: LmHead, rng: &mut TorchPhilox) -> Option<u32> {
    let score = |&(row, p): &(usize, f32)| {
        let u = rng.uniform_at(head.token(row) as u64).clamp(1.0e-12, 1.0 - 1.0e-7);
        p.ln() - (-u.ln()).ln()
    };
    let best = rows.iter().map(|r| (score(r), r.0)).max_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)))?;
    rng.next_counter();
    Some(head.token(best.1))
}

/// Counts how often the last token has come in a row.
#[derive(Clone, Debug)]
pub struct RepeatGuard { limit: usize, last: Option<u32>, run: usize }

impl RepeatGuard {
    /// A penalized stage that still repeats is stuck; without a penalty long
    /// runs are ordinary.
    pub fn new(s: &StageSampling) -> Self { Self { limit: if s.penalty > 1.0 && s.window > 0 { 16 } else { 250 }, last: None, run: 0 } }

    /// A guard that has seen what a stage kept.
    fn after(s: &StageSampling, kept: &[u32]) -> Self {
        let last = kept.last().copied();
        Self { last, run: kept.iter().rev().take_while(|&&t| Some(t) == last).count(), ..Self::new(s) }
    }

    /// The length of the run to take back, once it reaches the limit.
    pub fn push(&mut self, token: u32) -> Option<usize> {
        self.run = if self.last == Some(token) { self.run + 1 } else { 1 };
        self.last = Some(token);
        (self.run >= self.limit).then(|| { self.last = None; std::mem::take(&mut self.run) })
    }
}

// --- the three stages ------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LmStage { Plan, Score, Music }

#[derive(Clone, Debug, PartialEq)]
pub struct FlashLmOptions { pub plan: StageSampling, pub score: StageSampling, pub music: StageSampling }

impl Default for FlashLmOptions {
    fn default() -> Self { Self { plan: StageSampling::PLAN, score: StageSampling::SCORE, music: StageSampling::MUSIC } }
}

/// What a caller sees of a running song.
pub struct LmHooks<'a> {
    pub cancel: &'a dyn Fn() -> bool,
    /// Stage, tokens written, and the most it may write.
    pub progress: &'a mut dyn FnMut(LmStage, usize, usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlashSong {
    pub plan: Plan,
    /// The plan as the model reads it, tags included.
    pub plan_text: String,
    /// The score's body, without tags.
    pub score: Option<String>,
    /// Music codes, 25 a second, counted from zero.
    pub codes: Vec<u32>,
}

const PLAN_TOKENS: usize = 1024;
const SCORE_TOKENS: usize = 8192;
const PLAN_RETRIES: u64 = 5;
const REPEAT_RECOVERIES: u64 = 3;

#[derive(Debug, PartialEq)]
enum End { Stopped, Limit, Repeats }

struct Stage<'a> {
    kind: LmStage,
    head: LmHead,
    sampling: &'a StageSampling,
    limit: usize,
    allowed: fn(u32) -> bool,
}

fn is_end(token: u32) -> bool { token == ENDOFTEXT || token == IM_END }

impl Stage<'_> {
    /// Go on from `logits` until an end token (not kept), `finished` on a
    /// kept token, the limit, or a stuck repeat (taken back).
    fn write(&self, model: &mut dyn TokenModel, mut logits: Vec<f32>, rng: &mut TorchPhilox, out: &mut Vec<u32>,
        finished: &mut dyn FnMut(u32) -> bool, hooks: &mut LmHooks) -> Result<End> {
        let mut guard = RepeatGuard::after(self.sampling, out);
        while out.len() < self.limit {
            if (hooks.cancel)() { return Err(DiffusionError::Cancelled); }
            let rows = distribution(&logits, self.head, self.sampling, out, self.allowed);
            let token = draw(&rows, self.head, rng).ok_or_else(|| DiffusionError::model("flash language model has no token to choose from"))?;
            if is_end(token) { return Ok(End::Stopped); }
            out.push(token);
            (hooks.progress)(self.kind, out.len(), self.limit);
            if finished(token) { return Ok(End::Stopped); }
            if let Some(run) = guard.push(token) {
                out.truncate(out.len() - run);
                return Ok(End::Repeats);
            }
            if out.len() < self.limit { logits = model.feed(&[token], self.head, hooks.cancel)?; }
        }
        Ok(End::Limit)
    }
}

fn room(model: &dyn TokenModel, prefix: &[u32], most: usize) -> Result<usize> {
    let left = model.capacity().saturating_sub(prefix.len());
    if left == 0 { return Err(DiffusionError::workflow(format!("flash prompt of {} tokens leaves no room in {}", prefix.len(), model.capacity()))); }
    Ok(left.min(most))
}

/// Write a song's plan, score and music tokens.
pub fn generate_song(model: &mut dyn TokenModel, tokenizer: &FlashTokenizer, request: &FlashRequest, options: &FlashLmOptions, hooks: &mut LmHooks) -> Result<FlashSong> {
    request.validate()?;
    let given = request.given();
    let scored = request.use_abc || request.score.is_some();
    let mut chat = chat_prompt(&request.caption, &request.lyrics, scored);
    let (mut plan_text, mut plan) = write_plan(model, tokenizer, &chat, &given, request.seed, &options.plan, hooks)?;
    let score = match &request.score {
        Some(score) => Some(closed_score(score)),
        None if request.use_abc => write_score(model, tokenizer, &format!("{chat}{plan_text}\n<abc>\n"), request.seed, &options.score, hooks)?,
        None => None,
    };
    match &score {
        Some(score) => {
            plan_text = plan_following_score(&plan_text, score, &given)?;
            plan = Plan::parse(&plan_text)?;
        }
        // Nothing usable was written: ask for music without a score.
        None => chat = chat_prompt(&request.caption, &request.lyrics, false),
    }
    let prefix = tokenizer.encode(&format!("{chat}{plan_text}{}\n\n", score.as_deref().unwrap_or("")));
    let codes = write_music(model, &prefix, plan.music_budget(), request.seed, &options.music, hooks)?;
    let score = score.map(|s| score_body(&s).to_string());
    Ok(FlashSong { plan, plan_text, score, codes })
}

pub(crate) fn write_plan(model: &mut dyn TokenModel, tokenizer: &FlashTokenizer, chat: &str, given: &[(&'static str, String)], seed: u64,
    sampling: &StageSampling, hooks: &mut LmHooks) -> Result<(String, Plan)> {
    let mut last = None;
    for attempt in 0..=PLAN_RETRIES {
        let mut rng = TorchPhilox::new(seed.wrapping_add(attempt * 1_000_003));
        match plan_attempt(model, tokenizer, chat, given, &mut rng, sampling, hooks)? {
            Ok(plan) => return Ok(plan),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| DiffusionError::model("flash plan was not written")))
}

/// The inner error is a malformed plan, which another seed may fix.
fn plan_attempt(model: &mut dyn TokenModel, tokenizer: &FlashTokenizer, chat: &str, given: &[(&'static str, String)], rng: &mut TorchPhilox,
    sampling: &StageSampling, hooks: &mut LmHooks) -> Result<Result<(String, Plan)>> {
    let mut start = String::new();
    // Each pass settles at least one requested field.
    for _ in 0..=given.len() {
        let prefix = tokenizer.encode(&format!("{chat}{start}"));
        let stage = Stage { kind: LmStage::Plan, head: LmHead::Text, sampling, limit: room(model, &prefix, PLAN_TOKENS)?, allowed: |t| t < MUSIC_FIRST };
        let logits = model.seek(&prefix, LmHead::Text, hooks.cancel)?;
        let mut tokens = Vec::new();
        stage.write(model, logits, rng, &mut tokens, &mut |t| t == THINK_END, hooks)?;
        let text = format!("{start}{}", tokenizer.decode(&tokens));
        if tokens.last() != Some(&THINK_END) { return Ok(Err(DiffusionError::model("flash plan was not closed"))); }
        match given_plan_prefix(&text, given) {
            Ok(None) => return Ok(Plan::parse(&text).map(|plan| (text, plan))),
            Ok(Some(cut)) => start = cut,
            Err(e) => return Ok(Err(e)),
        }
    }
    Ok(Err(DiffusionError::model("flash plan does not keep the requested values")))
}

/// The score inside its tags, or `None` when not one whole bar came out.
pub(crate) fn write_score(model: &mut dyn TokenModel, tokenizer: &FlashTokenizer, prefix: &str, seed: u64, sampling: &StageSampling, hooks: &mut LmHooks) -> Result<Option<String>> {
    let prefix = tokenizer.encode(prefix);
    let stage = Stage { kind: LmStage::Score, head: LmHead::Text, sampling, limit: room(model, &prefix, SCORE_TOKENS)?, allowed: |t| t < ENDOFTEXT };
    let logits = model.seek(&prefix, LmHead::Text, hooks.cancel)?;
    let (mut bytes, mut tokens) = (Vec::new(), Vec::new());
    stage.write(model, logits, &mut TorchPhilox::new(seed), &mut tokens, &mut |t| {
        tokenizer.push_bytes(t, &mut bytes);
        bytes.ends_with(ABC_CLOSE.as_bytes())
    }, hooks)?;
    let text = tokenizer.decode(&tokens);
    let body = match text.strip_suffix(ABC_CLOSE) { Some(body) => Some(body), None => completed_abc_prefix(&text) };
    Ok(body.filter(|b| !score_body(b).is_empty()).map(closed_score))
}

fn write_music(model: &mut dyn TokenModel, prefix: &[u32], budget: usize, seed: u64, sampling: &StageSampling, hooks: &mut LmHooks) -> Result<Vec<u32>> {
    let stage = Stage { kind: LmStage::Music, head: LmHead::Music, sampling, limit: room(model, prefix, budget)?, allowed: |t| t >= MUSIC_FIRST || is_end(t) };
    let mut tokens = Vec::new();
    for recovery in 0..=REPEAT_RECOVERIES {
        let logits = model.seek(&[prefix, &tokens].concat(), LmHead::Music, hooks.cancel)?;
        let mut rng = TorchPhilox::new(seed.wrapping_add(1 + recovery));
        if stage.write(model, logits, &mut rng, &mut tokens, &mut |_| false, hooks)? == End::Repeats { continue; }
        if tokens.is_empty() { return Err(DiffusionError::model("flash language model wrote no music")); }
        return Ok(tokens.into_iter().filter_map(music_code).collect());
    }
    Err(DiffusionError::model(format!("flash music keeps repeating one token after {REPEAT_RECOVERIES} recoveries")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ace_flash_qwen35::tests::{close_to, device, FakeWeights, Reference};
    use crate::ace_flash_tokenizer::tests::tiny;

    const LOOP: FlashLoop = FlashLoop { prelude: 1, core: 3, coda: 1, depth: 2, eps: 1.0e-6 };

    fn small() -> Qwen35Config {
        Qwen35Config { hidden: 256, ff: 512, layers: 5, heads: 4, kv_heads: 2, gdn_heads: 2, ..Qwen35Config::LARGE }
    }

    pub(crate) fn weights(cfg: &Qwen35Config) -> FakeWeights {
        let mut w = FakeWeights::default();
        w.fill(&tower_specs(cfg, LM_PREFIX, false));
        let plain = |name: &str, shape: &[usize]| WeightSpec::new(name, shape, Pack::F32, Fold::Keep);
        w.fill(&[plain("model.language_model.norm.weight", &[cfg.hidden]), plain("loop.projection.weight", &[cfg.hidden, cfg.hidden]),
            plain("loop.dt_bias", &[cfg.hidden]), plain("loop.log_a", &[cfg.hidden])]);
        w.table("model.language_model.embed_tokens.weight", &[LM_VOCAB, cfg.hidden]);
        w
    }

    /// Sixty-four rows across a head, both ends included.
    fn sampled(head: LmHead) -> impl Iterator<Item = usize> { (0..64).map(move |i| i * (head.rows() - 1) / 63) }

    /// Check the scores after the last token against whole-sequence passes
    /// that share no state between visits.
    fn check(scores: &[f32], w: &FakeWeights, cfg: &Qwen35Config, tokens: &[u32], head: LmHead, most: f32) {
        assert_eq!(scores.len(), head.rows());
        close_to(&sampled(head).map(|row| scores[row]).collect::<Vec<_>>(), &reference(w, cfg, tokens, head), most);
    }

    fn reference(w: &FakeWeights, cfg: &Qwen35Config, tokens: &[u32], head: LmHead) -> Vec<f32> {
        let r = Reference { source: w, cfg, prefix: LM_PREFIX };
        let (h, table) = (cfg.hidden, "model.language_model.embed_tokens.weight");
        let mut x: Vec<f32> = tokens.iter().flat_map(|&t| w.rows_f32(table, t as usize, 1).unwrap()).collect();
        let start: Vec<f32> = torch_cpu_randn(42, tokens.len() * h).iter().map(|v| bf16(v / (h as f32).sqrt())).collect();
        let (dt, log_a, p) = (w.rows_f32("loop.dt_bias", 0, h).unwrap(), w.rows_f32("loop.log_a", 0, h).unwrap(), w.rows_f32("loop.projection.weight", 0, h).unwrap());
        // `flash_loop.py` rounds both factors to BF16, the decay from the
        // unrounded step.
        let step: Vec<f32> = dt.iter().map(|v| v.exp().ln_1p()).collect();
        let scale: Vec<f32> = step.iter().map(|&v| bf16(v)).collect();
        let decay: Vec<f32> = step.iter().zip(&log_a).map(|(s, a)| bf16((-s * a.exp()).exp())).collect();
        let mut write: Option<Vec<f32>> = None;
        for (visit, layer) in [0, 1, 2, 3, 1, 2, 3, 4].into_iter().enumerate() {
            if visit == 1 || visit == 4 {
                let state = if write.is_none() { start.clone() } else { x.clone() };
                let write = write.get_or_insert_with(|| x.chunks_exact(h).flat_map(|x| (0..h).map(|i| {
                    x.iter().zip(&p[i * h..]).map(|(a, b)| a * b).sum::<f32>() * scale[i]
                }).collect::<Vec<_>>()).collect());
                x = state.chunks_exact(h).zip(write.chunks_exact(h)).flat_map(|(s, w)| {
                    let kept: Vec<f32> = (0..h).map(|i| s[i] * decay[i]).collect();
                    let along = kept.iter().zip(w).map(|(a, b)| a * b).sum::<f32>() / (w.iter().map(|v| v * v).sum::<f32>() + 1e-6);
                    (0..h).map(|i| kept[i] - along * w[i] + w[i]).collect::<Vec<_>>()
                }).collect();
            }
            let (out, _) = r.mix(&x, layer, &|q, k| k <= q, false);
            x = r.close(&x, &out, layer);
        }
        let y = r.norm(&x[x.len() - h..], "model.language_model.norm", true);
        sampled(head).map(|row| w.rows_f32(table, head.token(row) as usize, 1).unwrap().iter().zip(&y).map(|(a, b)| a * b).sum()).collect()
    }

    #[test]
    fn the_loop_covers_its_layers() {
        let visits = FlashLoop::RELEASED.visits();
        assert_eq!(visits.len(), 32);
        assert_eq!((visits[7], visits[8], visits[15], visits[16], visits[23], visits[24], visits[31]), (7, 8, 15, 8, 15, 16, 23));
        assert_eq!((0..32).filter_map(|v| FlashLoop::RELEASED.entry(v).map(|c| (v, c))).collect::<Vec<_>>(), [(8, 0), (16, 1)]);
        assert_eq!(visits.iter().filter(|&&l| Qwen35Config::LARGE.is_full(l)).count(), 8);
        assert_eq!(key_buckets(LM_CONTEXT, KEY_BUCKET), [2048, 4096, 8192, 16_384, 24_576]);
        assert_eq!(key_buckets(256, KEY_BUCKET), [256]);
        let table = initial_state(4, 8);
        assert_eq!(table[..16], initial_state(2, 8));
    }

    #[test]
    fn heads_map_rows_to_tokens() {
        assert_eq!((LmHead::Text.rows(), LmHead::Music.rows()), (248_077, 32_770));
        assert_eq!([0, 1, 2, 32_769].map(|r| LmHead::Music.token(r)), [ENDOFTEXT, IM_END, MUSIC_FIRST, MUSIC_LAST]);
        for head in LmHead::ALL { for row in [0, 1, 2, 777, head.rows() - 1] { assert_eq!(head.row(head.token(row)), Some(row)); } }
        assert_eq!((LmHead::Text.row(MUSIC_FIRST), LmHead::Music.row(5)), (None, None));
    }

    #[test]
    fn the_looped_model_matches_the_reference() {
        if !device() { return; }
        let cfg = small();
        let tokens: Vec<u32> = (0..41).map(|i| if i < 30 { i * 8009 } else { MUSIC_FIRST + i * 731 }).collect();
        let mut lm = FlashLm::with_config(weights(&cfg), cfg.clone(), LOOP, 200, false, &[LmHead::Music]).unwrap();
        // One block of 32, two of four, then the last row through the head.
        let whole = lm.feed(&tokens, LmHead::Music, NO_CANCEL).unwrap();
        assert_eq!(lm.tokens(), &tokens[..]);
        check(&whole, &lm.source, &cfg, &tokens, LmHead::Music, 0.02);
        // A shorter prefix starts over; growing it a token at a time carries
        // every visit's state across the steps.
        let mut stepped = lm.seek(&tokens[..33], LmHead::Music, NO_CANCEL).unwrap();
        check(&stepped, &lm.source, &cfg, &tokens[..33], LmHead::Music, 0.02);
        for end in 34..=41 { stepped = lm.seek(&tokens[..end], LmHead::Music, NO_CANCEL).unwrap(); }
        close_to(&stepped, &whole, 0.02);
        // Cancelled between blocks, it goes on from what it has read.
        lm.reset().unwrap();
        let asked = std::cell::Cell::new(0);
        let stopped = lm.seek(&tokens, LmHead::Music, &|| { asked.set(asked.get() + 1); asked.get() == 3 });
        assert!(matches!(stopped, Err(DiffusionError::Cancelled)) && lm.tokens() == &tokens[..36]);
        close_to(&lm.seek(&tokens, LmHead::Music, NO_CANCEL).unwrap(), &whole, 0.02);
        assert!(lm.feed(&[], LmHead::Music, NO_CANCEL).is_err() && lm.feed(&[1], LmHead::Text, NO_CANCEL).is_err());
        assert!(lm.feed(&vec![1; 256], LmHead::Music, NO_CANCEL).is_err());
    }

    /// The released shape of a song: text through one head, then music through
    /// the other over the same caches, four query heads to a key head.
    #[test]
    fn stages_change_heads_over_one_cache() {
        if !device() { return; }
        let cfg = Qwen35Config { hidden: 128, ff: 256, heads: 8, ..small() };
        let mut lm = FlashLm::with_config(weights(&cfg), cfg.clone(), LOOP, 64, false, &LmHead::ALL).unwrap();
        assert_eq!(lm.steps.iter().find(|s| s.n == 1).unwrap().head, Some(LmHead::Music), "unread rows take the small head");
        let tokens = [IM_START, 1000, 200_000, 31, THINK, 77, 90_210, THINK_END, 198, 198, MUSIC_FIRST + 5, MUSIC_LAST, MUSIC_FIRST];
        // Read a prompt, write text, close it with three tokens at once, write
        // music, and look back at text.
        for (end, head) in [(6, LmHead::Text), (7, LmHead::Text), (10, LmHead::Music), (11, LmHead::Music), (12, LmHead::Music), (13, LmHead::Text)] {
            let scores = lm.seek(&tokens[..end], head, NO_CANCEL).unwrap();
            check(&scores, &lm.source, &cfg, &tokens[..end], head, 0.02);
        }
    }

    #[test]
    fn the_quantized_model_stays_close() {
        if !device() { return; }
        let cfg = small();
        let tokens: Vec<u32> = (0..13).map(|i| i * 9001).collect();
        let mut lm = FlashLm::with_config(weights(&cfg), cfg.clone(), LOOP, 64, true, &[LmHead::Music]).unwrap();
        let out = lm.feed(&tokens, LmHead::Music, NO_CANCEL).unwrap();
        check(&out, &lm.source, &cfg, &tokens, LmHead::Music, 0.04);
    }

    #[test]
    fn sampling_filters_in_order() {
        let s = StageSampling { temperature: 1.0, top_k: 3, top_p: 1.0, penalty: 2.0, window: 4 };
        let all: fn(u32) -> bool = |_| true;
        let rows = |logits: &[f32], s: &StageSampling, history: &[u32]| {
            distribution(logits, LmHead::Text, s, history, all).iter().map(|r| r.0).collect::<Vec<_>>()
        };
        // Ties go to the lower row, and exactly k stay.
        assert_eq!(rows(&[1.0, 2.0, 2.0, 2.0, 2.0], &s, &[]), [1, 2, 3]);
        // Seen twice in the window: divided by four, or multiplied below zero.
        assert_eq!(rows(&[8.0, 3.0, -1.0, -3.0, -3.5], &s, &[9, 0, 0, 2, 2]), [1, 0, 3]);
        let p = distribution(&[8.0, 3.0], LmHead::Text, &s, &[0, 0], all);
        assert!((p[1].1 / p[0].1 - (2.0f32 - 3.0).exp()).abs() < 1e-5);
        // Four back is the whole window; the fifth is forgotten.
        assert_eq!(rows(&[8.0, 5.0], &s, &[0, 9, 9, 9, 9]), [0, 1]);
        let nucleus = |top_p| StageSampling { top_p, top_k: 9, ..s };
        let logits = [0.5f32.ln(), 0.3f32.ln(), 0.2f32.ln()];
        assert_eq!((rows(&logits, &nucleus(0.4), &[]), rows(&logits, &nucleus(0.7), &[])), (vec![0], vec![0, 1]));
        assert_eq!(rows(&[1.0, 4.0, f32::NAN], &StageSampling { temperature: 0.0, ..s }, &[]), [1]);
        assert_eq!(distribution(&[1.0, 4.0], LmHead::Text, &s, &[], |t| t == 0), [(0, 1.0)]);
        let mut rng = TorchPhilox::new(5);
        let drawn = (0..4000).filter(|_| draw(&[(0, 0.7), (1, 0.3)], LmHead::Text, &mut rng) == Some(0)).count();
        assert!((2680..2920).contains(&drawn), "{drawn}");
    }

    #[test]
    fn the_guard_counts_runs() {
        let mut guard = RepeatGuard::new(&StageSampling::MUSIC);
        assert!((0..15).all(|_| guard.push(7).is_none()));
        assert_eq!((guard.push(8), guard.push(7)), (None, None));
        assert!((0..14).all(|_| guard.push(7).is_none()));
        assert_eq!((guard.push(7), guard.push(7)), (Some(16), None));
        assert_eq!(RepeatGuard::new(&StageSampling::PLAN).limit, 250);
        let mut guard = RepeatGuard::after(&StageSampling::MUSIC, &[&[7, 9][..], &[7; 14]].concat());
        assert_eq!((guard.push(7), guard.push(7)), (None, Some(16)));
        assert_eq!(RepeatGuard::after(&StageSampling::MUSIC, &[]).push(7), None);
    }

    /// Answers each prefix with the next reply written for it.
    struct Script { replies: Vec<(Vec<u32>, Vec<u32>)>, reply: Vec<u32>, from: usize, tokens: Vec<u32> }

    impl Script {
        fn new(replies: Vec<(Vec<u32>, Vec<u32>)>) -> Self { Self { replies, reply: Vec::new(), from: 0, tokens: Vec::new() } }
    }

    impl TokenModel for Script {
        fn capacity(&self) -> usize { LM_CONTEXT }
        fn tokens(&self) -> &[u32] { &self.tokens }
        fn reset(&mut self) -> Result<()> {
            (self.tokens, self.reply, self.from) = (Vec::new(), Vec::new(), 0);
            Ok(())
        }
        fn feed(&mut self, tokens: &[u32], head: LmHead, _: &dyn Fn() -> bool) -> Result<Vec<f32>> {
            self.tokens.extend_from_slice(tokens);
            // One token goes on with a reply; more of them are a prompt.
            if let Some(i) = self.replies.iter().position(|r| tokens.len() > 1 && r.0 == self.tokens) {
                self.reply = self.replies.remove(i).1;
                self.from = self.tokens.len();
            }
            let next = self.reply.get(self.tokens.len() - self.from).copied()
                .ok_or_else(|| DiffusionError::model("the script has no such prompt"))?;
            let mut logits = vec![0.0; head.rows()];
            // Far enough ahead that no penalty reaches the other rows.
            logits[head.row(next).unwrap()] = 1.0e30;
            Ok(logits)
        }
    }

    const NO_CANCEL: &dyn Fn() -> bool = &|| false;

    fn sing(script: &mut Script, request: &FlashRequest) -> Result<FlashSong> {
        generate_song(script, &tiny(true), request, &FlashLmOptions::default(), &mut LmHooks { cancel: NO_CANCEL, progress: &mut |_, _, _| {} })
    }

    #[test]
    fn a_song_is_planned_scored_and_sung() {
        let t = tiny(true);
        let mut request = FlashRequest::new("pop", "la la", 3);
        request.bpm = Some(90.0);
        let chat = chat_prompt("pop", "la la", true);
        let ids = |text: &str| t.encode(text);
        let music = |codes: &[u32]| codes.iter().map(|c| MUSIC_FIRST + c).chain([ENDOFTEXT]).collect::<Vec<_>>();
        let settled = "<think>\nbpm: 90\nduration: 8\nkeyscale: G major\n</think>";
        let followed = "<think>\nbpm: 90\nduration: 8\nkeyscale: D major\ntimesignature: 3\n</think>";
        let mut script = Script::new(vec![
            // Not a plan: tried again with another seed.
            (ids(&chat), ids("<think>\nhm\n</think>")),
            // Its tempo is not the requested one: cut there and written on.
            (ids(&chat), ids("<think>\nbpm: 120\nduration: 9\n</think>")),
            (ids(&format!("{chat}<think>\nbpm: 90\n")), ids("duration: 8\nkeyscale: G major\n</think>")),
            (ids(&format!("{chat}{settled}\n<abc>\n")), ids("M:3/4\nQ:1/4=77\nK:D\nabc|</abc>")),
            (ids(&format!("{chat}{followed}\n<abc>\nM:3/4\nQ:1/4=77\nK:D\nabc|\n</abc>\n\n")), music(&[5, 0, 32_767])),
        ]);
        let song = sing(&mut script, &request).unwrap();
        assert_eq!((song.codes, song.score.as_deref()), (vec![5, 0, 32_767], Some("M:3/4\nQ:1/4=77\nK:D\nabc|")));
        assert_eq!((song.plan_text.as_str(), song.plan.seconds()), (followed, Some(8.0)));
        assert!(script.replies.is_empty());
    }

    #[test]
    fn stuck_music_is_taken_back() {
        let t = tiny(true);
        let mut request = FlashRequest::new("pop", "", 3);
        (request.use_abc, request.seconds) = (false, Some(1.0));
        let plan = "<think>\nduration: 1\n</think>";
        let chat = chat_prompt("pop", "", false);
        let prefix = t.encode(&format!("{chat}{plan}\n\n"));
        let after = |kept: &[u32]| [&prefix[..], kept].concat();
        let (a, b) = (MUSIC_FIRST + 1, MUSIC_FIRST + 2);
        let stuck = |kept: &[u32]| [kept, &[b; 16]].concat();
        let mut script = Script::new(vec![(t.encode(&chat), t.encode(plan)), (prefix.clone(), stuck(&[a, a])), (after(&[a, a]), vec![a; 30])]);
        let again = stuck(&[]);
        assert!(sing(&mut script, &request).is_err(), "thirty in a row are taken back too");
        // Two held runs are dropped; the third try fills the 25 tokens.
        let mut script = Script::new(vec![(t.encode(&chat), t.encode(plan)), (prefix.clone(), stuck(&[a, a])), (after(&[a, a]), again.clone()),
            (after(&[a, a]), (0..30).map(|i| MUSIC_FIRST + i).collect())]);
        let song = sing(&mut script, &request).unwrap();
        assert_eq!((song.codes.len(), &song.codes[..4]), (25, &[1, 1, 0, 1][..]));
        // Four stuck tries are an error, and so is no music at all.
        let mut script = Script::new(vec![(t.encode(&chat), t.encode(plan)), (prefix.clone(), stuck(&[a, a])), (after(&[a, a]), again.clone()),
            (after(&[a, a]), again.clone()), (after(&[a, a]), again)]);
        let e = sing(&mut script, &request).unwrap_err().to_string();
        assert!(e.contains("repeating"), "{e}");
        let mut script = Script::new(vec![(t.encode(&chat), t.encode(plan)), (prefix, vec![IM_END])]);
        assert!(sing(&mut script, &request).unwrap_err().to_string().contains("no music"));
    }

    #[test]
    fn the_plan_bounds_the_music() {
        let t = tiny(true);
        let mut request = FlashRequest::new("pop", "", 3);
        request.use_abc = false;
        let (chat, plan) = (chat_prompt("pop", "", false), "<think>\nduration: 2\n</think>");
        // The model never ends the song; the plan's two seconds do.
        let endless = (0..400).map(|i| MUSIC_FIRST + i).collect();
        let mut script = Script::new(vec![(t.encode(&chat), t.encode(plan)), (t.encode(&format!("{chat}{plan}\n\n")), endless)]);
        let mut most = 0;
        let song = generate_song(&mut script, &t, &request, &FlashLmOptions::default(), &mut LmHooks { cancel: NO_CANCEL,
            progress: &mut |stage, _, limit| if stage == LmStage::Music { most = limit } }).unwrap();
        assert_eq!((song.codes.len(), most), (50, 50));
    }

    #[test]
    fn a_kept_run_counts_on_across_a_retry() {
        let t = tiny(true);
        let mut request = FlashRequest::new("pop", "", 3);
        request.use_abc = false;
        let (chat, plan) = (chat_prompt("pop", "", false), "<think>\nduration: 2\n</think>");
        let prefix = t.encode(&format!("{chat}{plan}\n\n"));
        let (a, b) = (MUSIC_FIRST + 1, MUSIC_FIRST + 2);
        // Sixteen B go and fifteen A stay; one more A makes sixteen of those.
        let mut script = Script::new(vec![(t.encode(&chat), t.encode(plan)), (prefix.clone(), [[a; 15].as_slice(), &[b; 16]].concat()),
            ([&prefix[..], &[a; 15]].concat(), vec![a, ENDOFTEXT]), (prefix, vec![b, a, ENDOFTEXT])]);
        assert_eq!(sing(&mut script, &request).unwrap().codes, [2, 1]);
        assert!(script.replies.is_empty());
    }

    #[test]
    fn a_given_score_is_sung_and_a_song_can_be_cancelled() {
        let t = tiny(true);
        let mut request = FlashRequest::new("pop", "", 3);
        request.score = Some("K:C\nabc|".into());
        let chat = chat_prompt("pop", "", true);
        let script = || Script::new(vec![(t.encode(&chat), t.encode("<think>\nduration: 5\nkeyscale: C major\n</think>")),
            (t.encode(&format!("{chat}<think>\nduration: 5\nkeyscale: C major\n</think>\n<abc>\nK:C\nabc|\n</abc>\n\n")), vec![MUSIC_FIRST + 9, IM_END])]);
        let song = sing(&mut script(), &request).unwrap();
        assert_eq!((song.codes, song.score.as_deref()), (vec![9], Some("K:C\nabc|")));
        let written = std::cell::Cell::new(0);
        let stopped = generate_song(&mut script(), &t, &request, &FlashLmOptions::default(),
            &mut LmHooks { cancel: &|| written.get() == 3, progress: &mut |_, n, _| written.set(n) });
        assert!(matches!(stopped, Err(DiffusionError::Cancelled)) && written.get() == 3);
    }
}
