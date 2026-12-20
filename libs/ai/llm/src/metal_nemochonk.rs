//! Metal execution of the shared single-token schedule. All intermediate
//! vectors, routing decisions and causal state stay on the device.
#![forbid(unsafe_code)]

use crate::nemochonk_runtime::{Buffer, Device, Id, Op, Schedule};
use crate::metal_compiled::{create_context_main_buffer_no_copy, create_context_ro_buffer};
use crate::tensor::{BufferUsage, Tensor, TensorDesc, TensorLayout};
use crate::{LlamaError, LoadedGgufWeights, Result, RouterBiasSpace, TensorType};
use makepad_ai_metal::{
    BufferStorageMode::Shared, MetalBuffer, MetalBufferBindingRef, MetalPipeline,
    MetalResult, MetalRuntime, MetalSize, NEMOCHONK_METAL,
};
use std::sync::Arc;

pub(crate) struct Metal {
    runtime: MetalRuntime,
    plan: Arc<Schedule>,
    buffers: Vec<Vec<MetalBuffer>>,
    offsets: Vec<usize>,
    commands: Vec<Dispatch>,
    // Must outlive the no-copy buffers and their submitted commands.
    _weights: Arc<LoadedGgufWeights>,
}

struct Dispatch {
    pipeline: MetalPipeline,
    args: Vec<u8>,
    buffers: Vec<Id>,
    groups: MetalSize,
    threads: MetalSize,
    position: Position,
}

#[derive(Clone, Copy)]
enum Position {
    Static,
    Cache,
    Score,
    Select,
    Attend,
}

fn size(width: usize, height: usize, depth: usize) -> MetalSize {
    MetalSize { width: width as u64, height: height as u64, depth: depth as u64 }
}

// Serialize ggml_metal_kargs_mul_mv[_id], including the aligned 64-bit byte
// strides. Padding is explicit so no uninitialized Rust struct bytes escape.
fn mat_args(w: &Tensor, x: &Tensor, dst: &Tensor, ids: Option<&Tensor>, nr0: i32) -> Vec<u8> {
    let mut args = Vec::new();
    let mut shape = |tensor: &Tensor, dims: usize, strides: std::ops::Range<usize>| {
        for &n in &tensor.ne[..dims] { args.extend((n as u32).to_ne_bytes()); }
        args.resize(args.len().next_multiple_of(8), 0);
        for &n in &tensor.nb[strides] { args.extend((n as u64).to_ne_bytes()); }
    };
    if let Some(ids) = ids {
        shape(ids, 2, 1..2);
        shape(w, 3, 0..3);
        shape(x, 4, 0..3);
        shape(dst, 2, 1..2);
    } else {
        shape(w, 3, 0..4);
        shape(x, 3, 0..4);
        shape(dst, 2, 0..0);
    }
    args.extend(nr0.to_ne_bytes());
    // Dense broadcasts are both 1 (two shorts). The indexed ABI ends in padding.
    let broadcasts = if ids.is_none() { 0x0001_0001u32 } else { 0 };
    args.extend(broadcasts.to_ne_bytes());
    args
}

fn mat(runtime: &MetalRuntime, plan: &Schedule, padding: &mut [usize],
    w: Id, x: Id, dst: Id, route: Option<(Id, bool)>) -> MetalResult<Dispatch>
{
    use crate::op::Op as GgmlOp;
    let tensor = |id, ty, dims: &[i64]| -> MetalResult<Tensor> {
        let layout = TensorLayout::for_ggml(ty, dims)?;
        Ok(Tensor::from_desc(id, TensorDesc::new(ty, layout, BufferUsage::Activations)))
    };
    let weight = plan.tensor(w);
    let dims: Vec<_> = weight.dimensions.iter().map(|&n| n as i64).collect();
    let count = if route.is_some() { plan.c.expert_used_count as i64 } else { 1 };
    let inputs = if matches!(route, Some((_, false))) { count } else { 1 };
    let sources = [
        tensor(0, weight.tensor_type, &dims)?,
        tensor(1, TensorType::F32, &[dims[0], inputs])?,
        tensor(2, TensorType::I32, &[count, 1])?,
    ];
    let mut op = tensor(3, TensorType::F32, &[dims[1], count])?;
    op.op = if route.is_some() { GgmlOp::MulMatId } else { GgmlOp::MulMat };
    op.src[0] = Some(0);
    op.src[1] = Some(1);
    op.src[2] = route.map(|_| 2);
    let program = crate::metal_selector::build_program(&sources, &op, runtime.features())?;
    let pipeline = runtime.get_or_compile_pipeline(&program.stages[0].descriptor)?;
    let args = mat_args(&sources[0], &sources[1], &op, route.map(|_| &sources[2]), pipeline.nr0);
    let mut buffers = vec![w, x, dst];
    if let Some((ids, _)) = route { buffers.push(ids); }
    let nsg = pipeline.nsg as usize;
    let rows = dims[1] as usize;
    let tile = pipeline.nr0 as usize * match weight.tensor_type {
        TensorType::F32 | TensorType::F16 | TensorType::BF16 | TensorType::Q8_0 => 1,
        _ => nsg,
    };
    // These kernels guard the final output store, but read a whole weight tile.
    padding[w] = (rows.next_multiple_of(tile) - rows) * sources[0].nb[1];
    Ok(Dispatch {
        pipeline, args, buffers, groups: size(rows.div_ceil(tile), 1, count as usize),
        threads: size(32, nsg, 1), position: Position::Static,
    })
}

fn compile(runtime: &MetalRuntime, plan: &Schedule, padding: &mut [usize]) -> MetalResult<Vec<Dispatch>> {
    let kernels = runtime.compile_msl_pipelines(NEMOCHONK_METAL, &[
        "wide_res_read_rms", "wide_res_write", "relu_sqr_clamp", "nemo_add", "nemo_route",
        "nemo_reduce_rms", "nemo_layer_norm", "gdp_conv", "gdp_recurrence_r3_d128_v64",
        "gdp_gate_norm", "nemo_cache", "nemochonk_indexer_score", "nemo_select",
        "nemochonk_sparse_mqa_d256",
    ])?;
    let mut commands = Vec::new();
    let c = &plan.c;
    let d = c.embedding_length;
    let eps = c.rms_epsilon.to_bits();
    let used = c.expert_used_count as u32;
    let top_k = c.indexer_top_k as u32;
    for &op in &plan.ops {
        let mut push = |name: &str, groups, threads, args: [u32; 4], buffers: &[Id], position| {
            commands.push(Dispatch {
                pipeline: kernels[name].clone(),
                args: args.into_iter().flat_map(u32::to_ne_bytes).collect(),
                buffers: buffers.to_vec(), groups: size(groups, 1, 1), threads: size(threads, 1, 1), position,
            });
        };
        use Position::Static;
        match op {
            Op::Mat { w, x, dst } =>
                commands.push(mat(runtime, plan, padding, w, x, dst, None)?),
            Op::MatId { w, x, ids, dst, broadcast } =>
                commands.push(mat(runtime, plan, padding, w, x, dst, Some((ids, broadcast)))?),
            Op::Read { read, norm, dst } =>
                push("wide_res_read_rms", 1, 256, [d as u32, eps, 0, 0], &[plan.streams, read, norm, dst], Static),
            Op::Write { mix, write, y } =>
                push("wide_res_write", d.div_ceil(256), 256, [d as u32, 0, 0, 0], &[plan.streams, mix, write, y], Static),
            Op::Act { x, n } =>
                push("relu_sqr_clamp", n.div_ceil(256), 256, [n as u32, 0, 0, 0], &[x], Static),
            Op::Add { x, y, n } =>
                push("nemo_add", n.div_ceil(256), 256, [n as u32, 0, 0, 0], &[x, y], Static),
            Op::Route { logits, bias, ids, weights } => {
                let mode = (c.router_bias_space == RouterBiasSpace::Logit) as u32
                    | ((c.expert_weights_norm as u32) << 1);
                push("nemo_route", 1, 32, [c.expert_count as u32, used, mode, c.expert_weights_scale.to_bits()],
                    &[logits, bias, ids, weights], Static);
            }
            Op::ReduceRms { x, weights, norm, dst } =>
                push("nemo_reduce_rms", 1, 256, [c.moe_latent_size as u32, eps, used, 0],
                    &[x, weights, norm, dst], Static),
            Op::LayerNorm { x, norm, bias, dst, n } =>
                push("nemo_layer_norm", 1, 256, [n as u32, c.layer_norm_epsilon.to_bits(), 0, 0],
                    &[x, norm, bias, dst], Static),
            Op::Gdp { q, k, v, beta, alpha, gate, kernel, a, bias, norm, history, memory, tmp, dst } => {
                let h = c.ssm_group_count;
                let n = c.conv_channels();
                push("gdp_conv", n.div_ceil(128), 32, [n as u32, (128*h) as u32, 0, 0],
                    &[q, k, v, kernel, history, tmp], Static);
                push("gdp_recurrence_r3_d128_v64", h*64, 32, [h as u32, c.decay_min.unwrap_or(0.0).to_bits(), 0, 0],
                    &[tmp, beta, alpha, a, bias, memory, dst], Static);
                push("gdp_gate_norm", h, 32, [eps, 0, 0, 0], &[dst, gate, norm], Static);
            }
            Op::Dsa { q, k, v, iq, ik, iw, keys, values, indices, scores, selected, dst } => {
                push("nemo_cache", 1, 256, [0; 4], &[k, v, ik, keys, values, indices], Position::Cache);
                push("nemochonk_indexer_score", 1, 256, [0, c.indexer_head_count as u32, 0, 0],
                    &[iq, iw, indices, scores], Position::Score);
                push("nemo_select", 1, 256, [0, top_k, 0, 0], &[scores, selected], Position::Select);
                push("nemochonk_sparse_mqa_d256", c.head_count, 256, [0, top_k, 0, 0],
                    &[q, keys, values, selected, dst], Position::Attend);
            }
        }
    }
    Ok(commands)
}

// A pure device shard has its own mapping. Mixed shards share the loader's
// packed arena. Oversized regions can still be uploaded tensor by tensor.
fn weight_regions(rt: &MetalRuntime, weights: &LoadedGgufWeights) -> MetalResult<Vec<(usize, MetalBuffer)>> {
    let ctx = &weights.ctx;
    let limit = rt.backend_info().capabilities.max_buffer_size.unwrap_or(usize::MAX);
    let mut regions = Vec::new();
    for ro in ctx.device_ro_regions() {
        let Some(base) = ro.logical_base else { continue };
        if ro.len() > limit { continue; }
        let shard = crate::context::Context::new_with_ro_region(ro.region.clone(), 0);
        match create_context_ro_buffer(rt, &shard) {
            Ok(Some(buf)) => regions.push((base, buf)),
            Ok(None) => {}
            Err(e) => eprintln!("Metal: {e}, using per-tensor uploads"),
        }
    }
    let arena = ctx.mem_buffer();
    if !arena.is_empty() && arena.len() <= limit {
        regions.push((ctx.ro_split(), create_context_main_buffer_no_copy(rt, ctx, Shared)?));
    }
    Ok(regions)
}

impl Drop for Metal {
    fn drop(&mut self) {
        // A failed batch may have already submitted earlier command buffers.
        let _ = self.runtime.wait_idle();
    }
}

impl Metal {
    pub(crate) fn new(plan: Arc<Schedule>, weights: Arc<LoadedGgufWeights>) -> Result<Self> {
        let runtime = MetalRuntime::new().map_err(LlamaError::unsupported)?;
        let mut padding = vec![0; plan.buffers.len()];
        let commands = compile(&runtime, &plan, &mut padding).map_err(LlamaError::unsupported)?;
        let regions = weight_regions(&runtime, &weights).map_err(LlamaError::unsupported)?;
        let mut offsets = vec![0; plan.buffers.len()];
        let mut buffers = Vec::with_capacity(plan.buffers.len());
        for (id, desc) in plan.buffers.iter().enumerate() {
            let buffer = match desc {
                Buffer::Weight(weight) => {
                    let src = weights.require_tensor_id(&weight.name)?;
                    let tensor = weights.ctx.tensor(src)
                        .ok_or_else(|| LlamaError::format("missing NemoChonk weight"))?;
                    if padding[id] == 0 && tensor.desc.ty == weight.tensor_type {
                        let start = tensor.data_offset
                            .ok_or_else(|| LlamaError::format("missing NemoChonk weight offset"))?;
                        if let Some((base, region)) = regions.iter().find(|(base, region)| {
                            start >= *base && (start - base) % 16 == 0
                                && start - base + tensor.nbytes() <= region.size_bytes()
                        }) {
                            offsets[id] = start - base;
                            buffers.push(vec![region.clone()]);
                            continue;
                        }
                    }
                    let bytes = plan.weight(&weights, id)?;
                    let buf = if padding[id] == 0 {
                        runtime.create_buffer_with_bytes(&bytes, Shared)
                    } else {
                        runtime.create_buffer(bytes.len() + padding[id], Shared).and_then(|b| {
                            runtime.write_buffer(&b, 0, &bytes)?;
                            Ok(b)
                        })
                    };
                    buf.map(|b| vec![b])
                }
                Buffer::Scratch(n) => runtime.create_buffer(*n, Shared).map(|b| vec![b]),
                Buffer::State(n) => {
                    let zeros = vec![0; *n];
                    (0..plan.slots).map(|_| runtime.create_buffer_with_bytes(&zeros, Shared)).collect()
                }
                Buffer::Cache(n) => (0..plan.slots)
                    .map(|_| runtime.create_buffer(n * plan.context, Shared)).collect(),
            }.map_err(LlamaError::unsupported)?;
            buffers.push(buffer);
        }
        Ok(Self { runtime, plan, buffers, offsets, commands, _weights: weights })
    }

    fn encode(&mut self, slot: usize, first: usize, streams: &[f32]) -> MetalResult<()> {
        let rt = &self.runtime;
        let width = self.plan.c.embedding_length * 3;
        let tokens = streams.len() / width;
        let mut input = Vec::with_capacity(width * 4);
        let mut bindings = Vec::new();
        for (i, row) in streams.chunks_exact(width).enumerate() {
            let pos = first + i;
            // Each blit shares the batch with the causal work that consumes it.
            input.clear();
            input.extend(row.iter().flat_map(|x| x.to_ne_bytes()));
            rt.write_buffer(&self.buffers[self.plan.streams][0], 0, &input)?;
            let mut end = self.commands.len();
            if i + 1 < tokens {
                // Each head op produces a single dispatch.
                end -= self.plan.ops.len() - self.plan.body_len();
            }
            for cmd in &mut self.commands[..end] {
                if !matches!(cmd.position, Position::Static) {
                    if matches!(cmd.position, Position::Score | Position::Select) && pos < self.plan.c.indexer_top_k {
                        continue;
                    }
                    if matches!(cmd.position, Position::Score) { cmd.groups.width = (pos / 8 + 1) as u64; }
                    cmd.args[..4].copy_from_slice(&(pos as u32).to_ne_bytes());
                }
                bindings.clear();
                for (i, &id) in cmd.buffers.iter().enumerate() {
                    let slots = &self.buffers[id];
                    bindings.push(MetalBufferBindingRef {
                        index: i as u64 + 1,
                        buffer: &slots[if slots.len() == 1 { 0 } else { slot }],
                        offset_bytes: self.offsets[id],
                    });
                }
                let memory = [(0, cmd.pipeline.smem_bytes)];
                let smem = if cmd.pipeline.smem_bytes == 0 { &[][..] } else { &memory[..] };
                rt.dispatch_compute(&cmd.pipeline, &cmd.args, &bindings, smem, cmd.groups, cmd.threads)?;
                // The runtime encodes on a concurrent compute encoder.
                rt.memory_barrier_buffers()?;
            }
        }
        Ok(())
    }
}

impl Device for Metal {
    fn run(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        self.prefill(slot, pos, streams)
    }

    fn prefill(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        let width = self.plan.c.embedding_length * 3;
        if streams.is_empty() || streams.len() % width != 0
            || streams.len() / width > self.plan.context.saturating_sub(pos)
        {
            return Err(LlamaError::format("invalid Metal prompt extent"));
        }
        self.runtime.begin_command_batch().map_err(LlamaError::unsupported)?;
        if let Err(e) = self.encode(slot, pos, streams) {
            let _ = self.runtime.discard_command_batch();
            return Err(LlamaError::unsupported(e));
        }
        self.runtime.end_command_batch().map_err(LlamaError::unsupported)?;
        let n = if self.plan.output == self.plan.streams {
            self.plan.c.embedding_length * 3
        } else {
            self.plan.c.vocab_size
        };
        self.runtime.with_readable_buffer(&self.buffers[self.plan.output][0], n*4, |bytes| {
            Ok(bytes.chunks_exact(4).map(|v| f32::from_ne_bytes(v.try_into().unwrap())).collect())
        }).map_err(LlamaError::unsupported)
    }

    fn read(&self, slot: usize, id: Id, bytes: usize) -> Result<Vec<u8>> {
        if bytes == 0 { return Ok(Vec::new()); }
        self.runtime.read_buffer(&self.buffers[id][slot], bytes).map_err(LlamaError::unsupported)
    }

    fn write(&mut self, slot: usize, id: Id, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() { return Ok(()); }
        self.runtime.write_buffer(&self.buffers[id][slot], 0, bytes).map_err(LlamaError::unsupported)
    }

    fn name(&self) -> String { self.runtime.backend_info().name.clone() }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn metal_topk_2048_prefers_earlier_ties() -> MetalResult<()> {
    let rt = MetalRuntime::new()?;
    let selector = rt.compile_msl_pipelines(NEMOCHONK_METAL, &["nemo_select"])?;
    let scores: Vec<_> = (0..4097).map(|i| [-1.0f32, 0.0, -0.0, 1.0, 2.0][i % 5]).collect();
    let bytes: Vec<_> = scores.iter().flat_map(|x| x.to_ne_bytes()).collect();
    let src = rt.create_buffer_with_bytes(&bytes, Shared)?;
    let dst = rt.create_buffer(2048 * 4, Shared)?;
    let params: Vec<_> = [4096u32, 2048, 0, 0].into_iter().flat_map(u32::to_ne_bytes).collect();
    rt.dispatch_compute(&selector["nemo_select"], &params, &[
        MetalBufferBindingRef { index: 1, buffer: &src, offset_bytes: 0 },
        MetalBufferBindingRef { index: 2, buffer: &dst, offset_bytes: 0 },
    ], &[], size(1, 1, 1), size(256, 1, 1))?;
    let mut actual: Vec<usize> = rt.read_buffer(&dst, 2048 * 4)?.chunks_exact(4)
        .map(|v| u32::from_ne_bytes(v.try_into().unwrap()) as usize).collect();
    let mut expected: Vec<_> = (0..scores.len()).collect();
    expected.sort_by(|&a, &b| scores[b].partial_cmp(&scores[a]).unwrap());
    expected.truncate(2048);
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected);
    Ok(())
}
