#![forbid(unsafe_code)]

//! Each slot has a warm-copy graph and two batch shapes for each autoregressive level.
use super::arena::{Attention, Ffn, Layout, Linear, Slot};
use crate::mrt3::{Mrt3Config, MRT3_OUTPUT_CODEC_CHANNELS as LEVELS};
use makepad_ai_llm::{BufferUsage, Context, Graph, Op, TensorId as Id, UnaryOp};

type Ir<T> = Result<T, String>;
const A: BufferUsage = BufferUsage::Activations;
const STATE: BufferUsage = BufferUsage::State;

pub(super) struct Program {
    pub graph: Graph,
    pub output: Option<Id>,
}

pub(super) const fn warm_index(slot: usize) -> usize {
    slot * (1 + 2 * LEVELS)
}

pub(super) const fn logits_index(slot: usize, level: usize, batches: usize) -> usize {
    warm_index(slot) + 2 * level + batches
}

fn warm(ctx: &mut Context, c: &Mrt3Config, slot: &Slot) -> Ir<Program> {
    let count = c.num_heads * (c.max_past_horizon + 2) * c.d_head;
    let mut graph = Graph::new();
    for &id in slot.enc.iter().chain(&slot.temporal).chain(&slot.cross).flatten() {
        let src = ctx.view_1d(id, count as i64, 0)?;
        let dst = ctx.view_1d(id, count as i64, count * 4)?;
        let copy = ctx.cpy(src, dst, STATE)?;
        graph.build_forward_expand(ctx, copy)?;
    }
    Ok(Program { graph, output: None })
}

struct Builder<'a> {
    ctx: &'a mut Context,
    graph: Graph,
    eps: f32,
    batches: usize,
}

#[derive(Clone, Copy)]
struct Window {
    heads: usize,
    width: usize,
    stride: usize,
    keys: usize,
    rows: Id,
    rotation: Option<Id>,
    valid: Option<Id>,
    dad: Option<Id>,
}

impl Builder<'_> {
    fn linear(&mut self, w: &Linear, x: Id) -> Ir<Id> {
        let y = self.ctx.mul_mat(w.kernel, x, A)?;
        match w.bias {
            Some(b) => self.ctx.binary_like_a(Op::Add, y, b, A),
            None => Ok(y),
        }
    }

    fn rms(&mut self, x: Id, gain: Id) -> Ir<Id> {
        let h = self.ctx.rms_norm_eps(x, self.eps, A)?;
        self.ctx.binary_like_a(Op::Mul, h, gain, A)
    }

    fn residual(&mut self, x: Id, update: Id, gain: Id) -> Ir<Id> {
        let update = self.rms(update, gain)?;
        self.ctx.binary_like_a(Op::Add, update, x, A)
    }

    fn layer_norm(&mut self, x: Id, affine: [Id; 2]) -> Ir<Id> {
        let h = self.ctx.norm_eps(x, self.eps, A)?;
        let h = self.ctx.binary_like_a(Op::Mul, h, affine[0], A)?;
        self.ctx.binary_like_a(Op::Add, h, affine[1], A)
    }

    fn ffn(&mut self, x: Id, w: &Ffn) -> Ir<Id> {
        let h = self.rms(x, w.pre)?;
        let h = self.linear(&w.up, h)?;
        let h = self.ctx.unary(h, UnaryOp::Gelu, A)?;
        let h = self.linear(&w.down, h)?;
        self.residual(x, h, w.post)
    }

    fn attention(&mut self, x: Id, memory: Option<Id>, w: &Attention, kv: [Id; 2], window: Window) -> Ir<Id> {
        let width = window.width as i64;
        let blocks = (window.heads * self.batches) as i64;
        let flat = &[width, blocks];
        let h = self.rms(x, w.pre)?;
        let source = memory.unwrap_or(h);
        let k = self.linear(&w.k, source)?;
        let k = self.ctx.reshape(k, flat)?;
        let v = self.linear(&w.v, source)?;
        let v_rows = self.ctx.reshape(v, flat)?;
        let k = match window.rotation {
            Some(r) => self.ctx.mul_mat(r, k, A)?,
            None => k,
        };
        let kc = self.ctx.set_rows(kv[0], k, window.rows, STATE)?;
        let vc = self.ctx.set_rows(kv[1], v_rows, window.rows, STATE)?;
        let att = if let Some(rotation) = window.rotation {
            let keys = window.keys as i64;
            let q = self.linear(&w.q, h)?;
            let q = self.ctx.reshape(q, flat)?;
            let q = self.ctx.mul_mat(rotation, q, A)?;
            let q = self.ctx.reshape(q, &[width, 1, blocks])?;
            let row_bytes = window.width * 4;
            let view = |ctx: &mut Context, cache| {
                ctx.view_3d(cache, width, keys, blocks, row_bytes, window.stride * row_bytes, 0)
            };
            let k_view = view(self.ctx, kc)?;
            let scores = self.ctx.mul_mat(k_view, q, A)?;
            let scores = self.ctx.reshape(scores, &[keys, blocks])?;
            let mask = if let Some(valid) = window.valid {
                let sink = w.sink.ok_or("missing MRT3 main attention sink")?;
                let bias = self.ctx.view_2d(sink, keys, blocks, window.keys * 4, 0)?;
                Some(self.ctx.binary_like_a(Op::Add, bias, valid, A)?)
            } else {
                None
            };
            let mut p = self.ctx.soft_max_ext(scores, mask, 1.0 / (width as f32).sqrt(), 0.0, A)?;
            if let Some(dad) = window.dad {
                p = self.ctx.binary_like_a(Op::Mul, p, dad, A)?;
            }
            let p = self.ctx.reshape(p, &[keys, 1, blocks])?;
            let v_view = view(self.ctx, vc)?;
            let vt = self.ctx.transpose(v_view)?;
            let vt = self.ctx.cont(vt)?;
            let att = self.ctx.mul_mat(vt, p, A)?;
            self.ctx.reshape(att, &[(window.width * window.heads) as i64, self.batches as i64])?
        } else {
            // Depth level zero attends to its sole value. Later graphs read these writes.
            self.graph.build_forward_expand(self.ctx, kc)?;
            self.graph.build_forward_expand(self.ctx, vc)?;
            v
        };
        let out = self.linear(&w.o, att)?;
        self.residual(x, out, w.post)
    }

    fn step(mut self, c: &Mrt3Config, a: &Layout, s: &Slot, level: usize) -> Ir<Program> {
        let m = &a.model;
        let inputs = a.inputs[self.batches - 1];
        let initial = if level == 0 {
            let stride = c.max_past_horizon + 2;
            let main = Window {
                heads: c.num_heads,
                width: c.d_head,
                stride,
                keys: stride,
                rows: inputs.rows,
                rotation: Some(a.rope),
                valid: Some(a.valid),
                dad: None,
            };
            let mut x = self.linear(&m.adapter, inputs.mulan)?;
            x = self.ctx.binary_like_a(Op::Add, x, inputs.regular, A)?;
            for (layer, &kv) in m.enc.iter().zip(&s.enc) {
                x = self.attention(x, None, &layer.attn, kv, main)?;
                x = self.ffn(x, &layer.ffn)?;
            }
            let memory = self.layer_norm(x, m.enc_norm)?;
            let mut h = inputs.temporal;
            for (i, layer) in m.temporal.iter().enumerate() {
                h = self.attention(h, None, &layer.attn, s.temporal[i], Window { dad: Some(a.dad), ..main })?;
                let cross = layer.cross.as_ref().ok_or("missing MRT3 cross attention")?;
                h = self.attention(h, Some(memory), cross, s.cross[i], main)?;
                h = self.ffn(h, &layer.ffn)?;
            }
            h
        } else {
            inputs.prev
        };
        let mut dx = self.linear(&m.depth_adapter, initial)?;
        let rows = self.ctx.view_1d(m.depth_rows[level], (c.depth_num_heads * self.batches) as i64, 0)?;
        let depth = Window {
            heads: c.depth_num_heads,
            width: c.depth_d_head,
            stride: LEVELS,
            keys: level + 1,
            rows,
            rotation: level.checked_sub(1).map(|i| m.depth_rope[i]),
            valid: None,
            dad: None,
        };
        for (layer, &kv) in m.depth.iter().zip(&s.depth) {
            dx = self.attention(dx, None, &layer.attn, kv, depth)?;
            dx = self.ffn(dx, &layer.ffn)?;
        }
        let dx = self.layer_norm(dx, m.final_norm)?;
        let output = self.linear(&m.logits[level], dx)?;
        self.graph.build_forward_expand(self.ctx, output)?;
        self.graph.add_leaf(output);
        Ok(Program { graph: self.graph, output: Some(output) })
    }
}

pub(super) fn family(ctx: &mut Context, c: &Mrt3Config, layout: &Layout) -> Ir<Vec<Program>> {
    let mut programs = Vec::new();
    for slot in &layout.slots {
        programs.push(warm(ctx, c, slot)?);
        for q in 0..LEVELS {
            for batches in 1..=2 {
                let builder = Builder { ctx, graph: Graph::new(), eps: c.norm_eps, batches };
                programs.push(builder.step(c, layout, slot, q)?);
            }
        }
    }
    Ok(programs)
}
