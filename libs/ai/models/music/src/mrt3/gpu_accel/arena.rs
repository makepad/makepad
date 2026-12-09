#![forbid(unsafe_code)]

//! Persistent leaves precede all graph nodes. The leaf index is also its Context tensor id.
use super::{build_rope_matrix, pack_f32, pack_i32, NUM_SLOTS};
use crate::backend::{metal, BufferStorageMode, DeviceGraphSession, DeviceRuntime, GraphDevice};
use crate::mrt3::depthformer::{AttnWeights, FfnWeights};
use crate::mrt3::weights::{Mrt3LinearData, Mrt3LinearWeight, Mrt3Weights};
use crate::mrt3::MRT3_OUTPUT_CODEC_CHANNELS as LEVELS;
use crate::yue2_graph::{arena_context, padded, write_metal_tensor};
use crate::{DiffusionError, Result};
use makepad_ai_llm::{BufferUsage, Context, Graph, TensorId as Id, TensorType as Ty};
use std::sync::mpsc::Receiver;

pub(super) struct Linear {
    pub kernel: Id,
    pub bias: Option<Id>,
}

pub(super) struct Attention {
    pub pre: Id,
    pub post: Id,
    pub q: Linear,
    pub k: Linear,
    pub v: Linear,
    pub o: Linear,
    pub sink: Option<Id>,
}

pub(super) struct Ffn {
    pub pre: Id,
    pub post: Id,
    pub up: Linear,
    pub down: Linear,
}

pub(super) struct Layer {
    pub attn: Attention,
    pub cross: Option<Attention>,
    pub ffn: Ffn,
}

pub(super) struct Model {
    pub adapter: Linear,
    pub enc: Vec<Layer>,
    pub enc_norm: [Id; 2],
    pub temporal: Vec<Layer>,
    pub depth_adapter: Linear,
    pub depth: Vec<Layer>,
    pub final_norm: [Id; 2],
    pub logits: Vec<Linear>,
    pub depth_rope: Vec<Id>,
    pub depth_rows: Vec<Id>,
}

#[derive(Clone, Copy)]
pub(super) struct Inputs {
    pub mulan: Id,
    pub regular: Id,
    pub temporal: Id,
    pub rows: Id,
    pub prev: Id,
}

pub(super) struct Slot {
    pub enc: Vec<[Id; 2]>,
    pub temporal: Vec<[Id; 2]>,
    pub cross: Vec<[Id; 2]>,
    pub depth: Vec<[Id; 2]>,
}

pub(super) struct Layout {
    pub model: Model,
    pub slots: [Slot; NUM_SLOTS],
    pub inputs: [Inputs; 2],
    pub rope: Id,
    pub valid: Id,
    pub dad: Id,
    leaves: Vec<Leaf>,
    weight_count: usize,
}

struct Leaf {
    ty: Ty,
    shape: Vec<i64>,
    bytes: usize,
}

pub(super) enum Source<'a> {
    F32(&'a [f32]),
    Packed(&'a [u8]),
    Constant(Vec<u8>),
}

impl Source<'_> {
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::F32(v) => pack_f32(v),
            Self::Packed(v) => v.to_vec(),
            Self::Constant(v) => v,
        }
    }
}

#[derive(Default)]
struct Leaves<'a> {
    leaves: Vec<Leaf>,
    sources: Vec<Source<'a>>,
}

impl<'a> Leaves<'a> {
    fn leaf(&mut self, ty: Ty, shape: &[usize], bytes: usize) -> Id {
        let id = self.leaves.len();
        self.leaves.push(Leaf { ty, shape: shape.iter().map(|&n| n as i64).collect(), bytes });
        id
    }

    fn weight(&mut self, ty: Ty, shape: &[usize], src: Source<'a>) -> Id {
        let len = match &src {
            Source::F32(x) => std::mem::size_of_val(*x),
            Source::Packed(x) => x.len(),
            Source::Constant(x) => x.len(),
        };
        self.sources.push(src);
        self.leaf(ty, shape, len)
    }

    fn vector(&mut self, v: &'a [f32]) -> Id {
        self.weight(Ty::F32, &[v.len()], Source::F32(v))
    }

    fn linear(&mut self, w: &'a Mrt3LinearWeight) -> Linear {
        let (ty, src) = match &w.data {
            Mrt3LinearData::F32(x) => (Ty::F32, Source::F32(x.as_slice())),
            Mrt3LinearData::Bf16(x) => (Ty::BF16, Source::Packed(x)),
            Mrt3LinearData::Q8_0(x) => (Ty::Q8_0, Source::Packed(x)),
        };
        Linear { kernel: self.weight(ty, &[w.cols, w.rows], src), bias: w.bias.as_deref().map(|x| self.vector(x)) }
    }

    fn attention(&mut self, w: &'a AttnWeights, stride: usize) -> Attention {
        let sink = w.sink.as_ref().map(|values| {
            let blocks = 2 * values.len();
            let mut rows = vec![0.0; stride * blocks];
            for (row, &v) in rows.chunks_exact_mut(stride).zip(values.iter().cycle()) {
                row[stride - 1] = v;
            }
            self.weight(Ty::F32, &[stride, blocks], Source::Constant(pack_f32(&rows)))
        });
        Attention {
            pre: self.vector(&w.pre_norm),
            post: self.vector(&w.post_norm),
            q: self.linear(&w.q),
            k: self.linear(&w.k),
            v: self.linear(&w.v),
            o: self.linear(&w.o),
            sink,
        }
    }

    fn layer(&mut self, a: &'a AttnWeights, cross: Option<&'a AttnWeights>, f: &'a FfnWeights, stride: usize) -> Layer {
        Layer {
            attn: self.attention(a, stride),
            cross: cross.map(|w| self.attention(w, stride)),
            ffn: Ffn {
                pre: self.vector(&f.pre_norm),
                post: self.vector(&f.post_norm),
                up: self.linear(&f.w1),
                down: self.linear(&f.w2),
            },
        }
    }

    fn state(&mut self, ty: Ty, shape: &[usize]) -> Id {
        self.leaf(ty, shape, shape.iter().product::<usize>() * 4)
    }

    fn rings(&mut self, count: usize, d: usize, rows: usize) -> Vec<[Id; 2]> {
        (0..count).map(|_| std::array::from_fn(|_| self.state(Ty::F32, &[d, rows]))).collect()
    }
}

impl Layout {
    pub fn describe(w: &Mrt3Weights) -> (Self, Vec<Source<'_>>) {
        let c = &w.config;
        let df = &w.depthformer;
        let mut a = Leaves::default();
        let stride = c.max_past_horizon + 2;
        let model = Model {
            adapter: a.linear(&df.mulan_adapter),
            enc: df.encoder_layers.iter().map(|l| a.layer(&l.self_attn, None, &l.ffn, stride)).collect(),
            enc_norm: [a.vector(&df.encoder_ln_scale), a.vector(&df.encoder_ln_bias)],
            temporal: df
                .temporal_layers
                .iter()
                .map(|l| a.layer(&l.self_attn, Some(&l.cross_attn), &l.ffn, stride))
                .collect(),
            depth_adapter: a.linear(&df.depth_input_adapter),
            depth: df.depth_layers.iter().map(|l| a.layer(&l.self_attn, None, &l.ffn, LEVELS)).collect(),
            final_norm: [a.vector(&df.final_ln_scale), a.vector(&df.final_ln_bias)],
            logits: df.to_logits_slices.iter().map(|w| a.linear(w)).collect(),
            depth_rope: (1..LEVELS)
                .map(|q| {
                    let d = c.depth_d_head;
                    a.weight(
                        Ty::F32,
                        &[d, d],
                        Source::Constant(pack_f32(&build_rope_matrix(d, q, c.rope_max_wavelength))),
                    )
                })
                .collect(),
            depth_rows: (0..LEVELS)
                .map(|q| {
                    let rows: Vec<_> = (0..2 * c.depth_num_heads).map(|b| (b * LEVELS + q) as i32).collect();
                    a.weight(Ty::I32, &[rows.len()], Source::Constant(pack_i32(&rows)))
                })
                .collect(),
        };
        let weight_count = a.sources.len();
        let slots = std::array::from_fn(|_| {
            let rows = stride * c.num_heads * 2;
            Slot {
                enc: a.rings(c.enc_layers, c.d_head, rows),
                temporal: a.rings(c.temp_layers, c.d_head, rows),
                cross: a.rings(c.temp_layers, c.d_head, rows),
                depth: a.rings(c.depth_layers, c.depth_d_head, LEVELS * c.depth_num_heads * 2),
            }
        });
        let inputs = std::array::from_fn(|i| {
            let b = i + 1;
            Inputs {
                mulan: a.state(Ty::F32, &[c.mulan_embed_dim, b]),
                regular: a.state(Ty::F32, &[c.d_model, b]),
                temporal: a.state(Ty::F32, &[c.d_model, b]),
                rows: a.state(Ty::I32, &[c.num_heads * b]),
                prev: a.state(Ty::F32, &[c.d_model, b]),
            }
        });
        let layout = Self {
            model,
            slots,
            inputs,
            rope: a.state(Ty::F32, &[c.d_head, c.d_head]),
            valid: a.state(Ty::F32, &[stride, 1]),
            dad: a.state(Ty::F32, &[stride, 1]),
            leaves: a.leaves,
            weight_count,
        };
        (layout, a.sources)
    }

    pub fn incompatibility(&self, rt: &DeviceRuntime) -> Option<&'static str> {
        match rt {
            DeviceRuntime::Metal(m) if !m.features().has_bfloat && self.leaves.iter().any(|l| l.ty == Ty::BF16) => {
                Some("Metal device lacks BF16 support")
            }
            DeviceRuntime::Cuda(_) if self.leaves.iter().any(|l| l.ty == Ty::Q8_0 && l.shape[0] % 256 != 0) => {
                Some("CUDA Q8_0 requires every linear input width to be divisible by 256")
            }
            _ => None,
        }
    }

    pub fn context(&self, device: GraphDevice) -> Result<Context> {
        let bytes = self
            .leaves
            .iter()
            .try_fold(0usize, |n, l| n.checked_add(padded(l.bytes)))
            .ok_or_else(|| DiffusionError::model("MRT3 arena size overflow"))?;
        if device == GraphDevice::Cuda {
            eprintln!("MRT3: CUDA graph host arena {bytes} bytes");
        }
        let mut ctx = arena_context(bytes, device);
        for (i, l) in self.leaves.iter().enumerate() {
            let usage = if i < self.weight_count { BufferUsage::Weights } else { BufferUsage::State };
            ctx.new_tensor(l.ty, l.shape.len(), &l.shape, usage).map_err(DiffusionError::model)?;
        }
        ctx.set_no_alloc(true);
        Ok(ctx)
    }

    pub fn compile(
        &self,
        rt: &DeviceRuntime,
        ctx: &mut Context,
        family: &[(&Graph, &[Id])],
        upload: &Receiver<Vec<u8>>,
    ) -> Result<Vec<DeviceGraphSession>> {
        let next = || upload.recv().map_err(|_| DiffusionError::model("MRT3 weight uploader disconnected"));
        let DeviceRuntime::Metal(runtime) = rt else {
            for id in 0..self.weight_count {
                ctx.write_tensor_data(id, &next()?).map_err(DiffusionError::model)?;
            }
            return rt.compile_graphs(ctx, family);
        };
        let weights: usize = ctx.tensors()[..self.weight_count].iter().map(|t| padded(t.nbytes())).sum();
        if ctx.tensors()[self.weight_count].data_offset != Some(weights) {
            return Err(DiffusionError::model("MRT3 Metal weight arena is not contiguous"));
        }
        let prepared = family
            .iter()
            .map(|(g, outputs)| {
                let mut g = (*g).clone();
                for &id in *outputs {
                    g.add_leaf(id);
                }
                metal::prepare_graph(ctx, &g, runtime.features()).map_err(DiffusionError::model)
            })
            .collect::<Result<Vec<_>>>()?;
        let size = prepared.iter().map(|p| p.main_buffer_size).max().unwrap_or(0);
        let create = |len| runtime.create_buffer(len, BufferStorageMode::Shared).map_err(DiffusionError::model);
        let buffers = metal::MetalContextBuffers {
            ro_buffer: Some(create(weights)?),
            ro_split: weights,
            main_buffer: create(size.saturating_sub(weights).max(1))?,
        };
        let mutable = ctx.used_mem() - weights;
        let zero = vec![0; mutable.min(8 << 20)];
        for off in (0..mutable).step_by(zero.len().max(1)) {
            runtime
                .write_buffer(&buffers.main_buffer, off, &zero[..zero.len().min(mutable - off)])
                .map_err(DiffusionError::model)?;
            runtime.wait_idle().map_err(DiffusionError::model)?;
        }
        let sessions = prepared
            .iter()
            .map(|p| {
                metal::MetalGraphSession::from_runtime_with_context_buffers(
                    runtime.clone(),
                    p,
                    &buffers,
                    BufferStorageMode::Shared,
                )
                .map(DeviceGraphSession::Metal)
                .map_err(DiffusionError::model)
            })
            .collect::<Result<Vec<_>>>()?;
        for id in 0..self.weight_count {
            write_metal_tensor(&sessions[0], ctx, id, &next()?)?;
        }
        Ok(sessions)
    }
}
