//! The acoustic renderer of ACE Music V1 Flash: two causal Qwen3.5-0.8B
//! towers read the prompt and the lyrics once, then a bidirectional
//! Qwen3.5-2B tower turns noise into latents by flow matching, one 30.72 s
//! window at a time.
//!
//! One sequence holds everything the backbone reads: prompt rows, lyric rows,
//! an empty vocal reference, the flow time, then one row per latent frame.
//! Its linear layers scan forwards and backwards in turn; the last six layers
//! let the audio rows attend to sixteen learned rows as well.

use crate::ace_flash::*;
use crate::ace_flash_qwen35::*;
use crate::ace_flash_tokenizer::{FlashTokenizer, DIT_VOCAB, MUSIC_CODES};
use crate::backend::{DeviceGraphSession, DeviceRuntime};
use crate::yue2_graph::{bytes_f32, finish, leaf, padded, read_output};
use crate::{DiffusionError, Result};
use makepad_ai_llm::{Context, Graph, Op, TensorId, TensorType, UnaryOp};
use std::fmt::Debug;
use std::ops::RangeBounds;
use std::path::Path;

const TIME_FREQS: usize = 256;
/// Frames between two time marks: five a second.
const MARK_FRAMES: usize = 5;
/// Time rows a full window's marks reach.
const TIME_ROWS: usize = (WINDOW_FRAMES - 1) / MARK_FRAMES + 2;
const BACKBONE: &str = "model.transformer";

#[derive(Clone, Debug, PartialEq)]
pub struct FlashDitConfig {
    pub backbone: Qwen35Config,
    pub encoder: Qwen35Config,
    /// The first layer whose audio rows attend to the learned rows.
    pub refiner_from: usize,
    pub refiner_rows: usize,
}

impl FlashDitConfig {
    pub const RELEASED: Self = Self { backbone: Qwen35Config::LARGE, encoder: Qwen35Config::SMALL, refiner_from: 18, refiner_rows: 16 };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextEncoder { Prompt, Lyrics }

impl TextEncoder {
    fn prefix(self) -> &'static str { match self { Self::Prompt => "prompt_encoder", Self::Lyrics => "lyrics_encoder" } }
    /// Tokens the encoder was trained to read.
    pub fn limit(self) -> usize { match self { Self::Prompt => 512, Self::Lyrics => 2048 } }
}

/// The layers sit under `transformer`; the norm and the embedding do not.
fn encoder_layers(prefix: &str) -> String { format!("{prefix}.transformer") }

fn encoder_specs(cfg: &Qwen35Config, prefix: &str) -> Vec<WeightSpec> {
    let mut specs = tower_specs(cfg, &encoder_layers(prefix), false);
    specs.push(WeightSpec::new(format!("{prefix}.norm.weight"), &[cfg.hidden], Pack::F32, Fold::AddOne));
    specs
}

/// Encoded text, `[rows, encoder width]` each.
#[derive(Clone, Debug, PartialEq)]
pub struct FlashConditions { pub prompt: Vec<f32>, pub lyrics: Vec<f32> }

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlashRenderOptions { pub solver: FlowSolver, pub steps: usize, pub shift: f64 }

impl Default for FlashRenderOptions {
    fn default() -> Self { Self { solver: FlowSolver::Ab3, steps: 15, shift: 1.0 } }
}

pub struct RenderHooks<'a> {
    pub cancel: &'a dyn Fn() -> bool,
    /// Model evaluations done, and in all.
    pub progress: &'a mut dyn FnMut(usize, usize),
}

pub struct FlashDit<S> { source: S, cfg: FlashDitConfig }

impl FlashDit<FlashWeights> {
    /// `dir` holds `weights.safetensors`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::with_config(FlashWeights::open(dir.as_ref().join("weights.safetensors"))?, FlashDitConfig::RELEASED))
    }
}

/// Rows of a table, gathered on the host.
fn gather(source: &dyn WeightSource, name: &str, rows: impl Iterator<Item = usize>) -> Result<Vec<f32>> {
    let mut out = Vec::new();
    for row in rows { out.extend(source.rows_f32(name, row, 1)?); }
    Ok(out)
}

/// Check a table the host reads: a row count within `rows`, and `width` when
/// it is known. Returns the width.
fn host_table(source: &dyn WeightSource, name: &str, rows: impl RangeBounds<usize> + Debug, width: Option<usize>) -> Result<usize> {
    match source.shape(name).as_deref() {
        Some(&[r, w]) if rows.contains(&(r as usize)) && w > 0 && width.is_none_or(|width| width as u64 == w) => Ok(w as usize),
        shape => Err(DiffusionError::model(format!("flash table {name} is {shape:?}, expected {rows:?} rows of {width:?}"))),
    }
}

/// The first `frames` rows of encoded silence.
fn silence(source: &dyn WeightSource, frames: usize) -> Result<Vec<f32>> {
    const NAME: &str = "silence_latents";
    const WIDTH: u64 = LATENT_DIM as u64;
    let shape = source.shape(NAME);
    let mut rows = match shape.as_deref() {
        Some(&[1, n, WIDTH]) if n >= frames as u64 => source.rows_f32(NAME, 0, 1)?,
        Some(&[n, WIDTH]) if n >= frames as u64 => source.rows_f32(NAME, 0, frames)?,
        _ => return Err(DiffusionError::model(format!("flash {NAME} is {shape:?}, expected {frames} rows of {WIDTH}"))),
    };
    rows.truncate(frames * LATENT_DIM);
    Ok(rows)
}

impl<S: WeightSource> FlashDit<S> {
    pub fn with_config(source: S, cfg: FlashDitConfig) -> Self { Self { source, cfg } }

    /// Read a song's two texts. `lyrics` are the request's own. As in the
    /// release, tokens past an encoder's limit are left out. `cancel` is asked
    /// before each encoder loads.
    pub fn conditions(&self, tokenizer: &FlashTokenizer, plan: &Plan, caption: &str, lyrics: &str, seconds: f64, cancel: &dyn Fn() -> bool) -> Result<FlashConditions> {
        let read = |encoder: TextEncoder, text: &str| {
            if cancel() { return Err(DiffusionError::Cancelled); }
            let mut tokens = tokenizer.encode(text);
            if tokens.len() > encoder.limit() {
                eprintln!("flash {}: reads the first {} of {} tokens", encoder.prefix(), encoder.limit(), tokens.len());
                tokens.truncate(encoder.limit());
            }
            self.encode(encoder, &tokens)
        };
        Ok(FlashConditions {
            prompt: read(TextEncoder::Prompt, &prompt_condition(plan, caption, seconds))?,
            lyrics: read(TextEncoder::Lyrics, &lyric_condition(plan, lyrics))?,
        })
    }

    /// Run one text encoder. Its device memory is gone when this returns.
    pub fn encode(&self, encoder: TextEncoder, tokens: &[u32]) -> Result<Vec<f32>> {
        let (cfg, prefix, n) = (&self.cfg.encoder, encoder.prefix(), tokens.len());
        if n == 0 || n > encoder.limit() || tokens.iter().any(|&t| t as usize >= DIT_VOCAB) {
            return Err(DiffusionError::workflow(format!("flash {prefix}: {n} tokens of at most {}, or one outside the vocabulary", encoder.limit())));
        }
        let table = format!("{prefix}.embed_tokens.weight");
        host_table(&self.source, &table, DIT_VOCAB..=DIT_VOCAB, Some(cfg.hidden))?;
        let keys = n.next_multiple_of(KEY_ALIGN);
        let layers = encoder_layers(prefix);
        let full_layers = (0..cfg.layers).filter(|&i| cfg.is_full(i)).count();
        let state = full_layers * cfg.kv_bytes(keys) + cfg.gdn_state_bytes() + padded(n * cfg.hidden * 4)
            + padded(n * 4) + padded(n * cfg.kv_heads * 4) + mask_bytes(n, keys) + padded(4);
        let runtime = DeviceRuntime::new()?;
        let mut arena = Arena::load(&self.source, &runtime, encoder_specs(cfg, prefix), state, prefix)?;
        let (graph, embeds, output, initial) = (|| -> IrResult<_> {
            let ctx = &mut arena.ctx;
            let embeds = leaf(ctx, TensorType::F32, &[cfg.hidden as i64, n as i64])?;
            let shared = Shared::new(ctx, cfg, n, keys, keys)?;
            let slots = kv_slots(ctx, cfg, keys)?;
            let mut graph = Graph::new();
            let mut t = Tower { ctx, ids: &arena.ids, cfg, prefix: &layers };
            let mut x = embeds;
            for i in 0..cfg.layers {
                let y = t.input_norm(x, i)?;
                let mixed = match slots[i] {
                    Some(slot) => t.full(y, i, n, slot, shared.full)?,
                    None => t.delta(&mut graph, y, i, n, shared.linear)?,
                };
                x = t.close(x, mixed.out, i)?;
            }
            let output = t.norm(x, &format!("{prefix}.norm"))?;
            Ok((finish(ctx, output)?, embeds, output, shared.initial(cfg, n, keys, |q| q + 1)))
        })().map_err(DiffusionError::model)?;
        let sessions = arena.compile(&self.source, &runtime, &[(prefix, &graph, &[output])], &initial)?;
        let rows = gather(&self.source, &table, tokens.iter().map(|&t| t as usize))?;
        let run = sessions[0].execute(&arena.ctx, &[(embeds, bytes_f32(&rows))], &[output])?;
        Ok(read_output(&run.outputs[&output]))
    }

    /// Load the backbone for a song of `frames` latent frames.
    pub fn renderer(&self, conditions: &FlashConditions, frames: usize) -> Result<FlashRenderer<'_>> {
        FlashRenderer::new(&self.source, &self.cfg, conditions, frames)
    }
}

/// Leaves every layer of a graph reads.
#[derive(Clone, Copy)]
struct Shared { full: FullInputs, linear: LinearInputs, capacity: usize }

impl Shared {
    fn new(ctx: &mut Context, cfg: &Qwen35Config, n: usize, keys: usize, capacity: usize) -> IrResult<Self> {
        Ok(Self {
            full: FullInputs {
                pos: leaf(ctx, TensorType::I32, &[n as i64])?,
                rows: leaf(ctx, TensorType::I32, &[(n * cfg.kv_heads) as i64])?,
                mask: mask_leaf(ctx, n, keys)?, keys,
            },
            // One pass from zero: the state is read by all and kept by none.
            linear: LinearInputs { slot: GdnSlot::new(ctx, cfg)?, row: leaf(ctx, TensorType::I32, &[1])?, keep: false, reverse: None },
            capacity,
        })
    }

    fn initial(&self, cfg: &Qwen35Config, n: usize, keys: usize, visible: impl Fn(usize) -> usize) -> Vec<(TensorId, Vec<u8>)> {
        let positions: Vec<i32> = (0..n as i32).collect();
        vec![
            (self.full.pos, bytes_i32(&positions).to_vec()),
            (self.full.rows, bytes_i32(&cache_rows(cfg, 0, n, self.capacity)).to_vec()),
            (self.full.mask, mask_f16(n, keys, visible)),
            (self.linear.row, 0i32.to_le_bytes().to_vec()),
        ]
    }
}

fn kv_slots(ctx: &mut Context, cfg: &Qwen35Config, capacity: usize) -> IrResult<Vec<Option<KvSlot>>> {
    (0..cfg.layers).map(|i| cfg.is_full(i).then(|| KvSlot::new(ctx, cfg, capacity)).transpose()).collect()
}

// --- the backbone ----------------------------------------------------------

const PROJECTIONS: [&str; 5] = ["model.target_proj", "model.src_proj", "model.prompt_proj", "model.lyric_proj", "model.flow_head"];

/// Everything but the text encoders and the host-read embedding tables.
fn backbone_specs(cfg: &FlashDitConfig, music_width: usize) -> Vec<WeightSpec> {
    let (h, text) = (cfg.backbone.hidden, cfg.encoder.hidden);
    let mut specs = tower_specs(&cfg.backbone, BACKBONE, false);
    let plain = |name: &str, stored: &[usize], pack| WeightSpec::new(name, stored, pack, Fold::Keep);
    for (name, [out, input]) in PROJECTIONS.iter().zip([[h, LATENT_DIM], [h, LATENT_DIM], [h, text], [h, text], [LATENT_DIM, h]])
        .chain([(&"model.t_embed.mlp.0", [h, TIME_FREQS]), (&"model.t_embed.mlp.2", [h, h])])
    {
        specs.push(plain(&format!("{name}.weight"), &[out, input], Pack::Half));
        specs.push(plain(&format!("{name}.bias"), &[out], Pack::F32));
    }
    // Convolutions of width one. The transposed one is stored input first.
    for (name, input, transpose) in [("model.proj_in", 4 * h, false), ("model.proj_out", h, true)] {
        let mut weight = plain(&format!("{name}.weight"), &[h, input, 1], Pack::Half);
        weight.shape = vec![input as i64, h as i64];
        weight.transpose = transpose;
        specs.push(weight);
        specs.push(plain(&format!("{name}.bias"), &[h], Pack::F32));
    }
    specs.push(plain("model.embeddings.ace_music_token_proj.weight", &[h, music_width], Pack::Half));
    let mut null = plain("model.vocal_ref_encoder.null_token", &[1, 1, h], Pack::F32);
    null.shape = vec![h as i64, 1];
    specs.push(null);
    specs.push(WeightSpec::new("model.final_norm.weight", &[h], Pack::F32, Fold::AddOne));
    for i in cfg.refiner_from..cfg.backbone.layers {
        for name in ["refiner_key", "refiner_value"] {
            specs.push(plain(&format!("{BACKBONE}.layers.{i}.{name}"), &[cfg.refiner_rows, h], Pack::F32));
        }
        specs.push(plain(&format!("{BACKBONE}.layers.{i}.refiner_scale"), &[], Pack::F32));
    }
    specs
}

/// `[cos(t f), sin(t f)]`, with frequencies from 1 down towards 1/10000.
fn time_sinusoid(t: f64) -> Vec<f32> {
    let half = TIME_FREQS / 2;
    let angle = |i: usize| t as f32 * (-(10_000f32.ln()) * i as f32 / half as f32).exp();
    (0..half).map(|i| angle(i).cos()).chain((0..half).map(|i| angle(i).sin())).collect()
}

/// Every fifth frame of a window carries its number, from one; the others
/// share row zero.
fn time_mark(frame: usize) -> usize { if frame % MARK_FRAMES == 0 { frame / MARK_FRAMES + 1 } else { 0 } }

/// The graph of one window length.
struct WindowGraph {
    graph: Graph,
    frames: usize,
    state: TensorId,
    silence: TensorId,
    mask: TensorId,
    marks: TensorId,
    music: TensorId,
    time: TensorId,
    output: TensorId,
}

/// Rows before the audio, and the leaves that hold their text.
#[derive(Clone, Copy)]
struct Prefix { prompt: TensorId, lyrics: TensorId, rows: usize, zero: TensorId }

/// What the audio rows take from the learned rows, `[hidden, frames]`. The
/// queries are the layer's own, as its mixer used them.
fn refine(t: &mut Tower, q: TensorId, layer: usize, first: usize, frames: usize, learned: usize) -> IrResult<TensorId> {
    let q_at = t.ctx.tensor(q).ok_or("missing refiner queries")?;
    let ([d, heads], [nb1, nb2]) = ([q_at.ne[0], q_at.ne[1]], [q_at.nb[1], q_at.nb[2]]);
    let q = t.ctx.view_3d(q, d, heads, frames as i64, nb1, nb2, first * nb2)?;
    let q = t.ctx.permute(q, [0, 2, 1, 3])?;
    let q = t.ctx.cont(q)?;
    let mut split = |name: &str, axes| -> IrResult<TensorId> {
        let w = t.id(&format!("{}.layers.{layer}.{name}", t.prefix))?;
        let w = t.ctx.reshape(w, &[d, heads, learned as i64])?;
        let w = t.ctx.permute(w, axes)?;
        t.ctx.cont(w)
    };
    let k = split("refiner_key", [0, 2, 1, 3])?;
    let v = split("refiner_value", [1, 2, 0, 3])?;
    let scores = t.ctx.mul_mat(k, q, ACT)?;
    let weights = t.ctx.soft_max_ext(scores, None, 1.0 / (d as f32).sqrt(), 0.0, ACT)?;
    let y = t.ctx.mul_mat(v, weights, ACT)?;
    let y = t.ctx.permute(y, [0, 2, 1, 3])?;
    let y = t.ctx.cont_2d(y, d * heads, frames as i64)?;
    let scale = t.id(&format!("{}.layers.{layer}.refiner_scale", t.prefix))?;
    t.ctx.binary_like_a(Op::Mul, y, scale, ACT)
}

#[allow(clippy::too_many_arguments)]
fn window_graph(arena: &mut Arena, cfg: &FlashDitConfig, prefix: Prefix, shared: &Shared, order: TensorId, slots: &[Option<KvSlot>], frames: usize, music_width: usize) -> IrResult<WindowGraph> {
    let (tower, l) = (&cfg.backbone, frames as i64);
    let (h, n) = (tower.hidden as i64, prefix.rows + frames);
    let ctx = &mut arena.ctx;
    let mut rows = |width: i64| leaf(ctx, TensorType::F32, &[width, l]);
    let (state, silence) = (rows(LATENT_DIM as i64)?, rows(LATENT_DIM as i64)?);
    let (mask, marks, music) = (rows(h)?, rows(h)?, rows(music_width as i64)?);
    let time = leaf(ctx, TensorType::F32, &[TIME_FREQS as i64, 1])?;

    let mut t = Tower { ctx, ids: &arena.ids, cfg: tower, prefix: BACKBONE };
    let mut audio = t.linear(state, "model.target_proj")?;
    let source = t.linear(silence, "model.src_proj")?;
    for part in [source, mask, marks] { audio = t.ctx.concat(audio, part, 0, ACT)?; }
    let audio = t.linear(audio, "model.proj_in")?;
    let codes = t.linear(music, "model.embeddings.ace_music_token_proj")?;
    let audio = t.ctx.binary_like_a(Op::Add, audio, codes, ACT)?;
    let clock = t.linear(time, "model.t_embed.mlp.0")?;
    let clock = t.ctx.unary(clock, UnaryOp::Silu, ACT)?;
    let clock = t.linear(clock, "model.t_embed.mlp.2")?;
    let mut x = t.linear(prefix.prompt, "model.prompt_proj")?;
    let lyrics = t.linear(prefix.lyrics, "model.lyric_proj")?;
    let voice = t.id("model.vocal_ref_encoder.null_token")?;
    for part in [lyrics, voice, clock, audio] { x = t.ctx.concat(x, part, 1, ACT)?; }

    let mut graph = Graph::new();
    for i in 0..tower.layers {
        let y = t.input_norm(x, i)?;
        let mut mixed = match slots[i] {
            Some(slot) => t.full(y, i, n, slot, shared.full)?,
            None => t.delta(&mut graph, y, i, n, LinearInputs { reverse: (i % 2 == 1).then_some(order), ..shared.linear })?,
        };
        if i >= cfg.refiner_from {
            let update = refine(&mut t, mixed.q, i, prefix.rows, frames, cfg.refiner_rows)?;
            let update = t.ctx.concat(prefix.zero, update, 1, ACT)?;
            mixed.out = t.ctx.binary_like_a(Op::Add, mixed.out, update, ACT)?;
        }
        x = t.close(x, mixed.out, i)?;
    }
    let row = tower.hidden * 4;
    let x = t.ctx.view_2d(x, h, l, row, prefix.rows * row)?;
    let x = t.norm(x, "model.final_norm")?;
    let x = t.linear(x, "model.proj_out")?;
    let output = t.linear(x, "model.flow_head")?;
    graph.build_forward_expand(t.ctx, output)?;
    graph.add_leaf(output);
    Ok(WindowGraph { graph, frames, state, silence, mask, marks, music, time, output })
}

/// The backbone on the device, with one song's texts in place.
pub struct FlashRenderer<'a> {
    // Sessions drop before the context they were compiled against.
    sessions: Vec<DeviceGraphSession>,
    ctx: Context,
    graphs: Vec<WindowGraph>,
    source: &'a dyn WeightSource,
    frames: usize,
    /// Encoded silence, as long as the longest window.
    silence: Vec<f32>,
}

const MUSIC_EMBED: &str = "model.embeddings.ace_music_token_embed.weight";
const MASK_EMBED: &str = "model.embeddings.mask_embed.weight";
const TIME_EMBED: &str = "model.embeddings.time_embed.weight";

impl<'a> FlashRenderer<'a> {
    fn new(source: &'a dyn WeightSource, cfg: &FlashDitConfig, conditions: &FlashConditions, frames: usize) -> Result<Self> {
        let (tower, text) = (&cfg.backbone, cfg.encoder.hidden);
        let (prompt, lyrics) = (conditions.prompt.len() / text, conditions.lyrics.len() / text);
        if frames == 0 || prompt == 0 || lyrics == 0 || conditions.prompt.len() % text != 0 || conditions.lyrics.len() % text != 0 {
            return Err(DiffusionError::workflow("flash renderer needs frames and whole rows of both texts"));
        }
        if tower.hidden != tower.attn_width() || tower.hidden != tower.gdn_width() {
            return Err(DiffusionError::model("flash backbone attention must be as wide as its rows"));
        }
        let music_width = host_table(source, MUSIC_EMBED, MUSIC_CODES as usize.., None)?;
        host_table(source, MASK_EMBED, 2.., Some(tower.hidden))?;
        host_table(source, TIME_EMBED, TIME_ROWS.., Some(tower.hidden))?;
        let silence = silence(source, frames.min(WINDOW_FRAMES))?;
        let mut lengths: Vec<usize> = windows(frames).iter().map(Window::frames).collect();
        lengths.sort_unstable();
        lengths.dedup();
        let rows = prompt + lyrics + 2;
        let keys = |frames: usize| (rows + frames).next_multiple_of(KEY_ALIGN);
        let capacity = lengths.iter().map(|&l| keys(l)).max().unwrap_or(0);
        let full_layers = (0..tower.layers).filter(|&i| tower.is_full(i)).count();
        let state = full_layers * tower.kv_bytes(capacity) + padded(prompt * text * 4) + padded(lyrics * text * 4) + padded(rows * tower.hidden * 4)
            + lengths.iter().map(|&l| {
                let n = rows + l;
                tower.gdn_state_bytes() + padded(4) + 2 * padded(n * 4) + padded(n * tower.kv_heads * 4) + mask_bytes(n, keys(l))
                    + 2 * padded(l * LATENT_DIM * 4) + 2 * padded(l * tower.hidden * 4) + padded(l * music_width * 4) + padded(TIME_FREQS * 4)
            }).sum::<usize>();
        let runtime = DeviceRuntime::new()?;
        let mut arena = Arena::load(source, &runtime, backbone_specs(cfg, music_width), state, "flash renderer")?;
        let (graphs, mut initial, prefix) = (|| -> IrResult<_> {
            let ctx = &mut arena.ctx;
            let slots = kv_slots(ctx, tower, capacity)?;
            let prefix = Prefix {
                prompt: leaf(ctx, TensorType::F32, &[text as i64, prompt as i64])?,
                lyrics: leaf(ctx, TensorType::F32, &[text as i64, lyrics as i64])?,
                zero: leaf(ctx, TensorType::F32, &[tower.hidden as i64, rows as i64])?, rows,
            };
            let mut initial = Vec::new();
            let graphs = lengths.iter().map(|&l| {
                let n = rows + l;
                let shared = Shared::new(&mut arena.ctx, tower, n, keys(l), capacity)?;
                let order = leaf(&mut arena.ctx, TensorType::I32, &[n as i64])?;
                initial.extend(shared.initial(tower, n, keys(l), |_| n));
                initial.push((order, bytes_i32(&(0..n as i32).rev().collect::<Vec<_>>()).to_vec()));
                window_graph(&mut arena, cfg, prefix, &shared, order, &slots, l, music_width)
            }).collect::<IrResult<Vec<_>>>()?;
            Ok((graphs, initial, prefix))
        })().map_err(DiffusionError::model)?;
        initial.push((prefix.prompt, bytes_f32(&conditions.prompt).to_vec()));
        initial.push((prefix.lyrics, bytes_f32(&conditions.lyrics).to_vec()));
        let names: Vec<String> = lengths.iter().map(|l| format!("flash DiT rows={rows}+{l}")).collect();
        let outputs: Vec<[TensorId; 1]> = graphs.iter().map(|g| [g.output]).collect();
        let family: Vec<_> = graphs.iter().zip(&names).zip(&outputs).map(|((g, name), o)| (name.as_str(), &g.graph, &o[..])).collect();
        let sessions = arena.compile(source, &runtime, &family, &initial)?;
        Ok(Self { sessions, ctx: arena.ctx, graphs, source, frames, silence })
    }

    /// Render the song's music codes into `[frames, 128]` latents.
    pub fn render(&mut self, codes: &[u32], seed: u64, options: &FlashRenderOptions, hooks: &mut RenderHooks) -> Result<Vec<f32>> {
        if codes.len() != self.frames || codes.iter().any(|&c| c >= MUSIC_CODES) {
            return Err(DiffusionError::workflow(format!("flash renderer: {} codes for {} frames, or one outside its table", codes.len(), self.frames)));
        }
        let timeline = windows(self.frames);
        let total = timeline.len() * options.solver.evaluations(options.steps);
        let real = self.source.rows_f32(MASK_EMBED, 1, 1)?;
        let mut latents = vec![0.0; self.frames * LATENT_DIM];
        let mut done = 0;
        for window in timeline {
            let l = window.frames();
            let at = self.graphs.iter().position(|g| g.frames == l).ok_or_else(|| DiffusionError::model("flash renderer has no graph for this window"))?;
            let (g, session) = (&self.graphs[at], &self.sessions[at]);
            let mask = real.repeat(l);
            let marks = gather(self.source, TIME_EMBED, (0..l).map(|f| time_mark(f)))?;
            let music = gather(self.source, MUSIC_EMBED, codes[window.start..window.end].iter().map(|&c| c as usize))?;
            let noise = window_noise(seed, l);
            let reference = latents[window.start * LATENT_DIM..(window.start + window.overlap) * LATENT_DIM].to_vec();
            let locked = window.locked() * LATENT_DIM;
            let mut result = solve_flow(options.solver, options.steps, options.shift, &noise, &mut |state, t| {
                if (hooks.cancel)() { return Err(DiffusionError::Cancelled); }
                // Locked frames ride the straight path to where they end.
                let mut state = state.to_vec();
                for ((x, clean), noise) in state[..locked].iter_mut().zip(&reference).zip(&noise) { *x = (1.0 - t as f32) * clean + t as f32 * noise; }
                let run = session.execute(&self.ctx, &[(g.state, bytes_f32(&state)), (g.silence, bytes_f32(&self.silence[..l * LATENT_DIM])),
                    (g.mask, bytes_f32(&mask)), (g.marks, bytes_f32(&marks)), (g.music, bytes_f32(&music)),
                    (g.time, bytes_f32(&time_sinusoid(t)))], &[g.output])?;
                done += 1;
                (hooks.progress)(done, total);
                Ok(read_output(&run.outputs[&g.output]))
            })?;
            if result.iter().any(|v| !v.is_finite()) { return Err(DiffusionError::model("flash renderer made nonfinite latents")); }
            join_overlap(window, &reference, &mut result);
            latents[window.start * LATENT_DIM..window.end * LATENT_DIM].copy_from_slice(&result);
        }
        Ok(latents)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ace_flash_qwen35::tests::{close_to, device, FakeWeights, Reference};
    use crate::ace_flash_tokenizer::tests::tiny;
    use std::cell::RefCell;

    /// Four layers: refined ones scan forwards, backwards and in full.
    pub(crate) fn small() -> FlashDitConfig {
        let encoder = Qwen35Config { hidden: 256, ff: 512, layers: 4, heads: 4, kv_heads: 2, gdn_heads: 2, ..Qwen35Config::LARGE };
        let backbone = Qwen35Config { hidden: 512, ff: 512, heads: 2, kv_heads: 1, gdn_heads: 4, ..encoder.clone() };
        FlashDitConfig { backbone, encoder, refiner_from: 1, refiner_rows: 16 }
    }

    const MUSIC_WIDTH: usize = 64;

    pub(crate) fn weights(cfg: &FlashDitConfig) -> FakeWeights {
        let mut w = FakeWeights::default();
        w.fill(&backbone_specs(cfg, MUSIC_WIDTH));
        for prefix in ["prompt_encoder", "lyrics_encoder"] {
            w.fill(&encoder_specs(&cfg.encoder, prefix));
            w.table(&format!("{prefix}.embed_tokens.weight"), &[DIT_VOCAB, cfg.encoder.hidden]);
        }
        w.table(MUSIC_EMBED, &[MUSIC_CODES as usize, MUSIC_WIDTH]);
        w.table(MASK_EMBED, &[2, cfg.backbone.hidden]);
        w.table(TIME_EMBED, &[TIME_ROWS, cfg.backbone.hidden]);
        w.table("silence_latents", &[1, 1000, LATENT_DIM]);
        w
    }

    /// The backbone's velocity, written out from the release's description.
    fn velocity(w: &FakeWeights, cfg: &FlashDitConfig, texts: &FlashConditions, codes: &[u32], state: &[f32], t: f64) -> Vec<f32> {
        let r = Reference { source: w, cfg: &cfg.backbone, prefix: BACKBONE };
        let (h, frames) = (cfg.backbone.hidden, codes.len());
        let target = r.linear(state, "model.target_proj");
        let silence = r.linear(&w.rows_f32("silence_latents", 0, 1).unwrap()[..frames * LATENT_DIM], "model.src_proj");
        let mask = w.rows_f32(MASK_EMBED, 1, 1).unwrap();
        let mut wide = Vec::new();
        for f in 0..frames {
            wide.extend_from_slice(&target[f * h..(f + 1) * h]);
            wide.extend_from_slice(&silence[f * h..(f + 1) * h]);
            wide.extend_from_slice(&mask);
            let mark = if f % 5 == 0 { f / 5 + 1 } else { 0 };
            wide.extend(w.rows_f32(TIME_EMBED, mark, 1).unwrap());
        }
        let mut audio = r.linear(&wide, "model.proj_in");
        let music: Vec<f32> = codes.iter().flat_map(|&c| w.rows_f32(MUSIC_EMBED, c as usize, 1).unwrap()).collect();
        for (a, c) in audio.iter_mut().zip(r.linear(&music, "model.embeddings.ace_music_token_proj")) { *a += c; }
        let clock: Vec<f32> = r.linear(&time_sinusoid(t), "model.t_embed.mlp.0").iter().map(|v| v / (1.0 + (-v).exp())).collect();
        let mut x = r.linear(&texts.prompt, "model.prompt_proj");
        x.extend(r.linear(&texts.lyrics, "model.lyric_proj"));
        x.extend(w.rows_f32("model.vocal_ref_encoder.null_token", 0, 1).unwrap());
        x.extend(r.linear(&clock, "model.t_embed.mlp.2"));
        let first = x.len() / h;
        x.extend(audio);
        for i in 0..cfg.backbone.layers {
            let (mut out, q) = r.mix(&x, i, &|_, _| true, i % 2 == 1);
            if i >= cfg.refiner_from {
                let part = |name: &str| w.rows_f32(&format!("{BACKBONE}.layers.{i}.{name}"), 0, 16).unwrap();
                let (keys, values) = (part("refiner_key"), part("refiner_value"));
                let scale = w.rows_f32(&format!("{BACKBONE}.layers.{i}.refiner_scale"), 0, 1).unwrap()[0];
                let d = if cfg.backbone.is_full(i) { cfg.backbone.head_dim } else { cfg.backbone.gdn_dim };
                for row in first..first + frames {
                    for head in (0..h).step_by(d) {
                        let q = &q[row * h + head..][..d];
                        let scores: Vec<f32> = (0..16).map(|k| {
                            q.iter().zip(&keys[k * h + head..]).map(|(a, b)| a * b).sum::<f32>() / (d as f32).sqrt()
                        }).map(f32::exp).collect();
                        let total: f32 = scores.iter().sum();
                        for (k, s) in scores.iter().enumerate() {
                            for j in 0..d { out[row * h + head + j] += scale * s / total * values[k * h + head + j]; }
                        }
                    }
                }
            }
            x = r.close(&x, &out, i);
        }
        let x = r.norm(&x[first * h..], "model.final_norm", true);
        // The transposed convolution: inputs index the weight's first axis.
        let (weight, bias) = (w.rows_f32("model.proj_out.weight", 0, h).unwrap(), w.rows_f32("model.proj_out.bias", 0, h).unwrap());
        let mut y = bias.repeat(frames);
        for (y, x) in y.chunks_exact_mut(h).zip(x.chunks_exact(h)) {
            for (x, w) in x.iter().zip(weight.chunks_exact(h)) { for (y, w) in y.iter_mut().zip(w) { *y += x * w; } }
        }
        r.linear(&y, "model.flow_head")
    }

    fn texts(cfg: &FlashDitConfig) -> FlashConditions {
        let mut w = FakeWeights::default();
        w.table("texts", &[22, cfg.encoder.hidden]);
        FlashConditions { prompt: w.rows_f32("texts", 0, 10).unwrap(), lyrics: w.rows_f32("texts", 10, 12).unwrap() }
    }

    /// Weights that note which tensors were read.
    struct Noted { weights: FakeWeights, read: RefCell<Vec<String>> }

    impl WeightSource for Noted {
        fn shape(&self, name: &str) -> Option<Vec<u64>> { self.weights.shape(name) }
        fn rows_f32(&self, name: &str, first: usize, count: usize) -> Result<Vec<f32>> {
            self.read.borrow_mut().push(name.into());
            self.weights.rows_f32(name, first, count)
        }
    }

    #[test]
    fn a_cancel_during_the_prompt_leaves_the_lyrics_unread() {
        if !device() { return; }
        let cfg = small();
        let dit = FlashDit::with_config(Noted { weights: weights(&cfg), read: RefCell::default() }, cfg);
        let read = |prefix: &str| dit.source.read.borrow().iter().any(|name| name.starts_with(prefix));
        let run = |cancel: &dyn Fn() -> bool| dit.conditions(&tiny(false), &Plan::default(), "pop", "la", 1.0, cancel);
        assert!(matches!(run(&|| true), Err(DiffusionError::Cancelled)) && dit.source.read.borrow().is_empty());
        assert!(matches!(run(&|| read("prompt_encoder")), Err(DiffusionError::Cancelled)));
        assert!(read("prompt_encoder") && !read("lyrics_encoder"));
        run(&|| false).unwrap();
        assert!(read("lyrics_encoder"));
    }

    #[test]
    fn the_released_file_is_accounted_for() {
        let cfg = FlashDitConfig::RELEASED;
        // An encoder's embedding is read by the host.
        let encoder = |e: TextEncoder| encoder_specs(&cfg.encoder, e.prefix()).into_iter().map(|s| s.source).collect::<Vec<_>>();
        let names = [encoder(TextEncoder::Prompt), encoder(TextEncoder::Lyrics)].concat();
        let layered = |p: &str| names.iter().filter(|n| n.starts_with(p)).count();
        assert_eq!((layered("prompt_encoder.transformer.layers."), layered("lyrics_encoder.transformer.layers.")), (318, 318));
        for name in ["prompt_encoder.norm.weight", "lyrics_encoder.transformer.layers.23.self_attn.q_norm.weight"] { assert!(names.iter().any(|n| n == name), "{name}"); }
        let encoders = names.len() + 2;
        // Read by the host: three tables and the silence. Never read: the two
        // null texts of guided sampling.
        assert_eq!(encoders + backbone_specs(&cfg, 1).len() + 4 + 2, 1003);
    }

    #[test]
    fn the_flow_clock_and_time_marks() {
        let s = time_sinusoid(0.5);
        assert_eq!((s.len(), s[0], s[128]), (256, 0.5f32.cos(), 0.5f32.sin()));
        assert!((s[128 + 64] - 0.005).abs() < 1e-6);
        assert_eq!([0, 1, 4, 5, 10].map(time_mark), [1, 0, 0, 2, 3]);
        assert_eq!((0..WINDOW_FRAMES).map(time_mark).max(), Some(TIME_ROWS - 1));
    }

    #[test]
    fn malformed_tables_and_long_texts_are_refused() {
        let cfg = small();
        // All of this is found before a device is asked for.
        let broken = |name: &str, shape: &[usize]| {
            let mut w = weights(&cfg);
            w.table(name, shape);
            FlashDit::with_config(w, cfg.clone())
        };
        let (h, music) = (cfg.backbone.hidden, MUSIC_CODES as usize);
        for (name, shape) in [("silence_latents", &[][..]), ("silence_latents", &[LATENT_DIM]), ("silence_latents", &[2, 1000, LATENT_DIM]),
            ("silence_latents", &[1, 17, LATENT_DIM]), ("silence_latents", &[1000, 64]), (MUSIC_EMBED, &[music - 1, MUSIC_WIDTH]), (MUSIC_EMBED, &[music]),
            (MASK_EMBED, &[1, h]), (TIME_EMBED, &[TIME_ROWS - 1, h]), (TIME_EMBED, &[TIME_ROWS, h / 2])] {
            let e = broken(name, shape).renderer(&texts(&cfg), 18).err().unwrap().to_string();
            assert!(e.contains(name), "{name} {shape:?}: {e}");
        }
        for shape in [&[DIT_VOCAB, 8][..], &[100, cfg.encoder.hidden], &[DIT_VOCAB + 1, cfg.encoder.hidden], &[DIT_VOCAB]] {
            let e = broken("prompt_encoder.embed_tokens.weight", shape).encode(TextEncoder::Prompt, &[1]).unwrap_err().to_string();
            assert!(e.contains("prompt_encoder.embed_tokens.weight"), "{shape:?}: {e}");
        }
        let mut flat = FakeWeights::default();
        flat.table("silence_latents", &[20, LATENT_DIM]);
        assert_eq!(silence(&flat, 18).unwrap().len(), 18 * LATENT_DIM);
        let dit = FlashDit::with_config(weights(&cfg), cfg.clone());
        for (encoder, tokens) in [(TextEncoder::Prompt, vec![1; 513]), (TextEncoder::Lyrics, vec![1; 2049]), (TextEncoder::Prompt, vec![]), (TextEncoder::Prompt, vec![DIT_VOCAB as u32])] {
            let e = dit.encode(encoder, &tokens).unwrap_err().to_string();
            assert!(e.contains(&format!("{} tokens of at most {}", tokens.len(), encoder.limit())), "{e}");
        }
    }

    #[test]
    fn text_encoders_match_the_reference() {
        if !device() { return; }
        let cfg = small();
        let dit = FlashDit::with_config(weights(&cfg), cfg.clone());
        let tokens: Vec<u32> = (0..21).map(|i| i * 11_003 % DIT_VOCAB as u32).collect();
        let out = dit.encode(TextEncoder::Lyrics, &tokens).unwrap();
        let r = Reference { source: &dit.source, cfg: &cfg.encoder, prefix: "lyrics_encoder.transformer" };
        let mut x = gather(&dit.source, "lyrics_encoder.embed_tokens.weight", tokens.iter().map(|&t| t as usize)).unwrap();
        for i in 0..cfg.encoder.layers {
            let (out, _) = r.mix(&x, i, &|q, k| k <= q, false);
            x = r.close(&x, &out, i);
        }
        close_to(&out, &r.norm(&x, "lyrics_encoder.norm", true), 0.02);
    }

    #[test]
    fn the_renderer_matches_the_reference() {
        if !device() { return; }
        let cfg = small();
        let dit = FlashDit::with_config(weights(&cfg), cfg.clone());
        let (texts, codes) = (texts(&cfg), (0..18).map(|i| i * 1801).collect::<Vec<u32>>());
        let mut seen = Vec::new();
        let latents = dit.renderer(&texts, codes.len()).unwrap().render(&codes, 9, &FlashRenderOptions { solver: FlowSolver::Euler, steps: 2, shift: 1.0 },
            &mut RenderHooks { cancel: &|| false, progress: &mut |done, total| seen.push((done, total)) }).unwrap();
        assert_eq!(seen, [(1, 2), (2, 2)]);
        let mut state = seeded_noise(WINDOW_FRAMES, 9)[..codes.len() * LATENT_DIM].to_vec();
        let noise = state.clone();
        for t in [1.0, 0.5] {
            let v = velocity(&dit.source, &cfg, &texts, &codes, &state, t);
            for (x, v) in state.iter_mut().zip(v) { *x -= 0.5 * v; }
        }
        // Compare what the model did, not the noise both started from.
        let moved = |x: &[f32]| x.iter().zip(&noise).map(|(x, n)| x - n).collect::<Vec<f32>>();
        close_to(&moved(&latents), &moved(&state), 0.02);
    }

    #[test]
    fn windows_continue_each_other_and_cancel() {
        if !device() { return; }
        let cfg = small();
        let dit = FlashDit::with_config(weights(&cfg), cfg.clone());
        let codes: Vec<u32> = (0..WINDOW_FRAMES as u32 + 12).map(|i| i * 37 % MUSIC_CODES).collect();
        let options = FlashRenderOptions { solver: FlowSolver::Euler, steps: 2, shift: 1.0 };
        let texts = texts(&cfg);
        let mut long = dit.renderer(&texts, codes.len()).unwrap();
        let latents = long.render(&codes, 3, &options, &mut RenderHooks { cancel: &|| false, progress: &mut |_, _| {} }).unwrap();
        let one = dit.renderer(&texts, WINDOW_FRAMES).unwrap()
            .render(&codes[..WINDOW_FRAMES], 3, &options, &mut RenderHooks { cancel: &|| false, progress: &mut |_, _| {} }).unwrap();
        assert_eq!(latents.len(), codes.len() * LATENT_DIM);
        // Up to the redone seam the first window stands as it was.
        let seam = (HOP_FRAMES + CONTEXT_FRAMES - REDO_FRAMES) * LATENT_DIM;
        close_to(&latents[..seam], &one[..seam], 1e-3);

        // The second window, written out: the seed's noise again, 240 frames held on
        // the straight path to the first window's, then 16 blended into it.
        let (start, frames, locked, shared) = (512, 268, 240 * LATENT_DIM, 256 * LATENT_DIM);
        let before = &one[start * LATENT_DIM..];
        let noise = window_noise(3, frames);
        let step = |state: &mut [f32], t: f64| {
            let v = velocity(&dit.source, &cfg, &texts, &codes[start..], state, t);
            for (x, v) in state.iter_mut().zip(v) { *x -= 0.5 * v; }
        };
        // At the first step the held frames are still noise.
        let mut halfway = noise.clone();
        step(&mut halfway, 1.0);
        let finish = |hold: bool| {
            let mut state = halfway.clone();
            if hold { for i in 0..locked { state[i] = 0.5 * before[i] + 0.5 * noise[i]; } }
            step(&mut state, 0.5);
            for i in locked..shared {
                let new = ((i - locked) / LATENT_DIM) as f32 / 15.0;
                state[i] = (1.0 - new) * before[i] + new * state[i];
            }
            state
        };
        let (state, loose) = (finish(true), finish(false));
        let got = &latents[start * LATENT_DIM..];
        // What the model did, not the noise it started from.
        let moved = |x: &[f32], from: usize| x[from..].iter().zip(&noise[from..]).map(|(x, n)| x - n).collect::<Vec<f32>>();
        close_to(&got[..locked], &before[..locked], 1e-3);
        close_to(&moved(&got[..shared], locked), &moved(&state[..shared], locked), 0.02);
        close_to(&moved(got, shared), &moved(&state, shared), 0.02);
        // Holding frames moves the others less than that limit, so look along
        // the difference it makes: zero is held, one is not.
        let (mut along, mut size) = (0.0f64, 0.0f64);
        for i in locked..state.len() {
            let effect = (loose[i] - state[i]) as f64;
            along += (got[i] - state[i]) as f64 * effect;
            size += effect * effect;
        }
        assert!((along / size).abs() < 0.25, "held frames drifted: {}", along / size);

        let evals = std::cell::Cell::new(0);
        let stopped = long.render(&codes, 3, &options, &mut RenderHooks { cancel: &|| evals.get() == 2, progress: &mut |done, _| evals.set(done) });
        assert!(matches!(stopped, Err(DiffusionError::Cancelled)) && evals.get() == 2);
        assert!(long.render(&codes[1..], 3, &options, &mut RenderHooks { cancel: &|| false, progress: &mut |_, _| {} }).is_err());
    }
}
