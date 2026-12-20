//! Stream-ordered Splash dispatch. Only the inputs and final result cross
//! the bus. Decode captures the full step, prefill replays the trunk alone.
use super::imp::{check, moe_weight_kind, quant_kind, vram_reserve_bytes};
use crate::nemochonk_runtime::{Buffer, Device, Id, Op, Schedule};
use crate::{LlamaError, LoadedGgufWeights, Result, RouterBiasSpace, TensorType};
use makepad_ai_cuda::{
    driver as cuda, ptx_driver::{PtxArgs, PtxDevice, PtxModule}, ptx_library::Library,
    splash_llm_moe as moe, splash_llm_nemochonk as nemo,
};
use makepad_ai_loader::quant_iq_tables::*;
use std::collections::HashMap;
use std::sync::Arc;

// Extend the same packed-row decoders used by get_rows. Projecting directly
// against F32 avoids both a dequantized slab and Q8 activation round-off on
// the small matrices feeding the recurrent state and router.
const KERNELS: &str = concat!(include_str!("../../../cuda/kernels/splash/llm_core.splash"), "\n;\n",
    include_str!("../../../cuda/kernels/splash/llm_nemochonk.splash"), "\n;\n", r#"
{
    project: DequantRows{
        workgroup_size: 32
        workgroup_size_y: 4
        float_w: 0
        wf: shader.buffer(f32)
        x: shader.buffer(f32)
        n: shader.uniform(u32)
        routed: shader.uniform(u32)
        x_step: shader.uniform(u32)
        main: fn() {
            let r = group_id().x * 4u + local_id().y
            if r >= self.n { return }
            let route = group_id().y
            var row = u64(r)
            if self.routed != 0u {
                row += u64(self.rows[route]) * u64(self.n)
            }
            let start = row * self.src_row
            let offset = route * self.x_step
            var sum = 0.0
            var i = local_id().x
            if self.float_w == 0 {
                i = i * 2u
                while i < self.ne0 {
                    let p = start + u64(i >> 8) * u64(self.unit)
                    let w = self.decode2(p, i & 255u)
                    sum += w.x * self.x[offset + i] + w.y * self.x[offset + i + 1u]
                    i += 64u
                }
            } else {
                while i < self.ne0 {
                    let p = start + u64(i)
                    var w = 0.0
                    if self.float_w == 1 { w = self.wf[p] }
                    if self.float_w == 2 { w = self.half_lo(u32(self.w16[p])) }
                    if self.float_w == 3 { w = asfloat(u32(self.w16[p]) << 16) }
                    sum += w * self.x[offset + i]
                    i += 32u
                }
            }
            sum = subgroup_add(sum)
            if local_id().x == 0u { self.outf[route * self.n + r] = sum }
        }
    }

    add: {
        workgroup_size: 256
        x: shader.buffer_rw(f32)
        y: shader.buffer(f32)
        n: shader.uniform(u32)
        main: fn() {
            let i = group_id().x * 256u + local_id().x
            if i < self.n { self.x[i] = self.x[i] + self.y[i] }
        }
    }

    // One warp owns the row, first reducing either the expert outputs
    // or the mean for LayerNorm, then normalizing the centered values.
    normalize: {
        workgroup_size: 32
        x: shader.buffer(f32)
        weights: shader.buffer(f32)
        norm: shader.buffer(f32)
        bias: shader.buffer(f32)
        dst: shader.buffer_rw(f32)
        n: shader.uniform(u32)
        routes: shader.uniform(u32)
        eps: shader.uniform(f32)
        main: fn() {
            let lane = local_id().x
            var mean = 0.0
            var i = lane
            if self.routes == 0u {
                while i < self.n {
                    mean += self.x[i]
                    i += 32u
                }
                mean = subgroup_add(mean) / float(self.n)
            }
            var sum = 0.0
            i = lane
            while i < self.n {
                var value = 0.0
                if self.routes == 0u {
                    value = self.x[i] - mean
                } else {
                    var r = 0u
                    while r < self.routes {
                        value += self.x[r * self.n + i] * self.weights[r]
                        r += 1u
                    }
                }
                self.dst[i] = value
                sum += value * value
                i += 32u
            }
            let inv = inverseSqrt(subgroup_add(sum) / float(self.n) + self.eps)
            i = lane
            while i < self.n {
                var z = self.dst[i] * inv * self.norm[i]
                if self.routes == 0u { z += self.bias[i] }
                self.dst[i] = z
                i += 32u
            }
        }
    }

    // A warp owns 128 channels, i.e. one whole query or Householder key.
    gdp_prepare: {
        workgroup_size: 32
        q: shader.buffer(f32)
        k: shader.buffer(f32)
        v: shader.buffer(f32)
        beta: shader.buffer_rw(f32)
        alpha: shader.buffer_rw(f32)
        a: shader.buffer(f32)
        bias: shader.buffer(f32)
        taps: shader.buffer(vec4f)
        history: shader.buffer_rw(f32)
        dst: shader.buffer_rw(vec4f)
        heads: shader.uniform(u32)
        conv: fn(i) {
            let h = self.heads
            let n = 704u * h
            var x = 0.0
            if i < 128u * h {
                x = self.q[i]
            } else if i < 512u * h {
                x = self.k[i - 128u * h]
            } else {
                x = self.v[i - 512u * h]
            }
            let p = self.history[i]
            let b = self.history[n + i]
            let c = self.history[2u * n + i]
            self.history[i] = b
            self.history[n + i] = c
            self.history[2u * n + i] = x
            let y = dot(self.taps[i], vec4f(p, b, c, x))
            return y / (1.0 + exp(-y))
        }
        main: fn() {
            let j = group_id().x * 32u + local_id().x
            if j < self.heads {
                let x = self.alpha[j] + self.bias[j]
                self.alpha[j] = self.a[j] * (max(x, 0.0) + log(1.0 + exp(-abs(x))))
            }
            if j < 3u * self.heads {
                self.beta[j] = 1.0 / (1.0 + exp(-self.beta[j]))
            }
            let i = j * 4u
            if i >= self.heads * 704u { return }
            var z = vec4f(self.conv(i), self.conv(i + 1u), self.conv(i + 2u), self.conv(i + 3u))
            if i < self.heads * 512u {
                z = z * (1.0 / max(0.000001, sqrt(subgroup_add(dot(z, z)))))
            }
            self.dst[j] = z
        }
    }

    cache_row: {
        workgroup_size: 128
        position: shader.buffer(u32)
        k: shader.buffer(vec2f)
        v: shader.buffer(vec2f)
        ik: shader.buffer(vec2f)
        iw: shader.buffer_rw(f32)
        keys: shader.buffer_rw(u32)
        values: shader.buffer_rw(u32)
        indices: shader.buffer_rw(u32)
        heads: shader.uniform(u32)
        scale: shader.uniform(f32)
        main: fn() {
            let pos = self.position[0u]
            let i = local_id().x
            self.keys[pos * 128u + i] = pack_half2(self.k[i])
            self.values[pos * 128u + i] = pack_half2(self.v[i])
            if i < 64u { self.indices[pos * 64u + i] = pack_half2(self.ik[i]) }
            var j = i
            while j < self.heads {
                self.iw[j] = self.iw[j] * self.scale
                j += 128u
            }
        }
    }

    // General head counts and a variable sparsity threshold. Production
    // shapes use the fixed-size bitonic selector and multi-warp attention.
    index_scores: Cache{
        workgroup_size: 32
        q: shader.buffer(vec4f)
        w: shader.buffer(f32)
        scores: shader.buffer_rw(f32)
        heads: shader.uniform(u32)
        keep: shader.uniform(u32)
        main: fn() {
            let p = group_id().x
            let n = u32(self.positions[0u]) + 1u
            if n <= self.keep || p >= n { return }
            let lane = local_id().x
            let key_v = self.key(p * 32u + lane, p)
            var h = 0u
            var score = 0.0
            while h < self.heads {
                let v = subgroup_add(dot(key_v, self.q[h * 32u + lane]))
                score += self.w[h] * max(0.0, v)
                h += 1u
            }
            if isnan(score) { score = asfloat(4286578688u) }
            if lane == 0u { self.scores[p] = score }
        }
    }

    index_select: {
        workgroup_size: 32
        positions: shader.buffer(u32)
        scores: shader.buffer_rw(f32)
        selected: shader.buffer_rw(u32)
        keep: shader.uniform(u32)
        main: fn() {
            let n = self.positions[0u] + 1u
            if n <= self.keep { return }
            let lane = local_id().x
            var r = 0u
            while r < self.keep {
                var best = asfloat(4286578688u)
                var id = 4294967295u
                var p = lane
                while p < n {
                    let s = self.scores[p]
                    if s > best || (s == best && p < id) { best = s; id = p }
                    p += 32u
                }
                var step = 16u
                while step != 0u {
                    let other = subgroup_shuffle_xor(best, step)
                    let idx = subgroup_shuffle_xor(id, step)
                    if other > best || (other == best && idx < id) {
                        best = other
                        id = idx
                    }
                    step = step >> 1
                }
                if lane == 0u {
                    self.selected[r] = id
                    self.scores[id] = asfloat(2143289344u)
                }
                workgroup_barrier()
                r += 1u
            }
        }
    }

    mqa: Cache{
        workgroup_size: 32
        q: shader.buffer(vec4f)
        v: shader.buffer(vec2u)
        selected: shader.buffer(u32)
        dst: shader.buffer_rw(vec4f)
        keep: shader.uniform(u32)
        main: fn() {
            let n = u32(self.positions[0u]) + 1u
            let lane = local_id().x
            let out_at = group_id().x * 64u + lane
            let q0 = self.q[out_at]
            let q1 = self.q[out_at + 32u]
            var z = 0.0
            var hi = asfloat(4286578688u)
            var a = vec4f(0.0)
            var b = vec4f(0.0)
            var i = 0u
            while i < min(n, self.keep) {
                var p = i
                if n > self.keep { p = self.selected[i] }
                let j = p * 64u + lane
                let s = (dot(self.key(j, p), q0) + dot(self.key(j + 32u, p), q1))
                let score = subgroup_add(s) * 0.0625
                let m = max(hi, score)
                let old = exp(hi - m)
                let weight = exp(score - m)
                a = a * old + self.unpack16(self.v[j]) * weight
                b = b * old + self.unpack16(self.v[j + 32u]) * weight
                z = z * old + weight
                hi = m
                i += 1u
            }
            self.dst[out_at] = a * (1.0 / z)
            self.dst[out_at + 32u] = b * (1.0 / z)
        }
    }
}
"#);

fn cuda_error(error: impl std::fmt::Display) -> LlamaError {
    LlamaError::format(format!("NemoChonk CUDA: {error}"))
}

struct Region {
    offset: usize,
    bytes: usize,
    slot_stride: usize,
}

struct Projection {
    module: Arc<PtxModule>,
    grid: usize,
    row_unit: usize,
}

struct Capture {
    exec: cuda::CudaGraphExec,
    span: u32,
}

pub(crate) struct CudaSplash {
    plan: Arc<Schedule>,
    device: Arc<PtxDevice>,
    stream: cuda::cudaStream_t,
    base: u64,
    regions: Vec<Region>,
    kernels: HashMap<String, Arc<PtxModule>>,
    projections: HashMap<TensorType, Projection>,
    signs: usize,
    graph: bool,
    captures: Vec<[Option<Capture>; 2]>,
    io_bytes: usize,
    io: Option<std::ptr::NonNull<std::ffi::c_void>>,
}

impl Drop for CudaSplash {
    fn drop(&mut self) {
        if self.device.make_current().is_ok() {
            let _ = self.device.sync_stream(self.stream);
            self.captures.clear();
            if self.base != 0 { let _ = self.device.free(self.base); }
            if let Some(io) = self.io {
                // SAFETY: the stream has drained and we own the pinned allocation.
                let _ = unsafe { cuda::free_host(io) };
            }
            let _ = cuda::destroy_stream(self.stream);
        }
    }
}

fn reserve(total: &mut usize, bytes: usize, slots: usize) -> Result<usize> {
    let offset = *total;
    *total = bytes.checked_mul(slots).and_then(|n| n.checked_add(offset))
        .and_then(|n| n.checked_next_multiple_of(256))
        .ok_or_else(|| LlamaError::format("NemoChonk CUDA arena size overflow"))?;
    Ok(offset)
}

impl CudaSplash {
    pub(crate) fn new(plan: Arc<Schedule>, weights: &LoadedGgufWeights, graph: bool) -> Result<Self> {
        let ordinal = std::env::var("MAKEPAD_LLAMA_CUDA_DEVICE").ok()
            .and_then(|v| v.parse().ok()).unwrap_or(0);
        cuda::set_device(ordinal).map_err(cuda_error)?;
        let device = PtxDevice::primary(ordinal).map_err(cuda_error)?;
        device.make_current().map_err(cuda_error)?;
        let c = &plan.c;
        if c.rms_epsilon != 1e-5 || c.expert_used_count > moe::MOE_MAX_TOP_K
            || c.conv_channels() > u32::MAX as usize || plan.context > (u32::MAX / 128) as usize
        {
            return Err(LlamaError::unsupported("NemoChonk dimensions or RMS epsilon exceed CUDA kernel contract"));
        }
        let fixed_dsa = c.indexer_top_k == 2048 && matches!(c.indexer_head_count, 4 | 8)
            && matches!(c.head_count, 16 | 32);
        nemo::preload_llm_nemochonk_kernels(ordinal).map_err(cuda_error)?;
        moe::preload_llm_moe_kernels(ordinal).map_err(cuda_error)?;
        let mut library = Library::new(&[("nemochonk.splash", KERNELS)]).map_err(cuda_error)?;
        let mut kernels = HashMap::new();
        for name in library.names() {
            if name == "project" || (fixed_dsa && matches!(name.as_str(), "index_scores" | "index_select" | "mqa")) {
                continue;
            }
            let module = library.get(&device, &name).map_err(cuda_error)?;
            kernels.insert(name, module);
        }

        // The first word is the device position. Slot-local state stays at
        // fixed addresses for the entire lifetime of its graph.
        let mut bytes = 256;
        let mut projections = HashMap::new();
        let mut tables = Vec::new();
        let mut regions = Vec::with_capacity(plan.buffers.len());
        let mut signs = 0;
        for buf in &plan.buffers {
            let (len, local) = match buf {
                Buffer::Weight(t) => {
                    let ty = t.tensor_type;
                    if t.dimensions.len() >= 2 && !projections.contains_key(&ty) {
                        let kind = moe_weight_kind(ty).ok_or_else(||
                            LlamaError::unsupported(format!("NemoChonk CUDA weight type {ty:?}")))?;
                        let float_w = match ty {
                            TensorType::F32 => 1,
                            TensorType::F16 => 2,
                            TensorType::BF16 => 3,
                            _ => 0,
                        };
                        let (block_bytes, block_size, row_unit) = kind.layout();
                        let unit = (256 * block_bytes / block_size / row_unit) as u32;
                        let format = quant_kind(ty).unwrap_or_default() as u32;
                        let module = library.get_constants(&device, "project",
                            &[("float_w", float_w), ("format", format), ("unit", unit)]).map_err(cuda_error)?;
                        let table: Vec<u8> = match ty {
                            TensorType::IQ3S => IQ3S_GRID.iter().flat_map(|x| x.to_le_bytes()).collect(),
                            TensorType::IQ3Xxs => IQ3XXS_GRID.iter().flat_map(|x| x.to_le_bytes()).collect(),
                            TensorType::IQ2S => IQ2S_GRID.iter().flat_map(|x| x.to_le_bytes()).collect(),
                            TensorType::IQ2Xs => IQ2XS_GRID.iter().flat_map(|x| x.to_le_bytes()).collect(),
                            TensorType::IQ2Xxs => IQ2XXS_GRID.iter().flat_map(|x| x.to_le_bytes()).collect(),
                            _ => Vec::new(),
                        };
                        let mut grid = 0;
                        if !table.is_empty() {
                            if signs == 0 {
                                let data: Vec<u8> = KSIGNS_IQ2XS.iter().flat_map(|&v| u32::from(v).to_le_bytes()).collect();
                                signs = reserve(&mut bytes, data.len(), 1)?;
                                tables.push((signs, data));
                            }
                            grid = reserve(&mut bytes, table.len(), 1)?;
                            tables.push((grid, table));
                        }
                        projections.insert(ty, Projection { module, grid, row_unit });
                    }
                    (t.size_bytes as usize, false)
                }
                Buffer::Scratch(n) => (*n, false),
                Buffer::State(n) => (*n, true),
                Buffer::Cache(row) => (row.checked_mul(plan.context)
                    .ok_or_else(|| LlamaError::format("NemoChonk CUDA cache overflow"))?, true),
            };
            let offset = reserve(&mut bytes, len, if local { plan.slots } else { 1 })?;
            regions.push(Region { offset, bytes: len, slot_stride: if local { len } else { 0 } });
        }
        let (free, _) = cuda::mem_get_info().map_err(cuda_error)?;
        if (bytes as u64).saturating_add(vram_reserve_bytes()) > free as u64 {
            return Err(LlamaError::unsupported(format!(
                "NemoChonk CUDA requires {bytes} bytes plus reserve, {free} free")));
        }
        let captures = (0..plan.slots).map(|_| [None, None]).collect();
        let stream = cuda::create_non_blocking_stream().map_err(cuda_error)?;
        let mut this = Self { plan, device, stream, base: 0, regions, kernels, projections, signs,
            graph, captures, io_bytes: 0, io: None };
        this.base = this.device.alloc(bytes).map_err(cuda_error)?;
        for (offset, data) in tables {
            this.upload(this.base + offset as u64, &data)?;
        }
        for (i, buf) in this.plan.buffers.iter().enumerate() {
            let ptr = this.ptr(i, 0);
            let len = this.regions[i].bytes;
            match buf {
                Buffer::Weight(_) => {
                    let data = this.plan.weight(weights, i)?;
                    if data.len() != len {
                        return Err(LlamaError::format("NemoChonk CUDA weight length mismatch"));
                    }
                    this.upload(ptr, &data)?;
                }
                Buffer::State(_) => this.device.memset_u8(ptr, 0, len * this.plan.slots, stream)
                    .map_err(cuda_error)?,
                // KV writes always precede the first read of a position.
                Buffer::Cache(_) | Buffer::Scratch(_) => {}
            }
        }
        Ok(this)
    }

    fn upload(&self, mut ptr: u64, bytes: &[u8]) -> Result<()> {
        // Keep the staging footprint independent of stacked expert size.
        for chunk in bytes.chunks(64 << 20) {
            self.device.upload(ptr, chunk, self.stream).map_err(cuda_error)?;
            ptr += chunk.len() as u64;
        }
        Ok(())
    }

    fn ptr(&self, id: Id, slot: usize) -> u64 {
        let r = &self.regions[id];
        self.base + (r.offset + r.slot_stride * slot) as u64
    }

    fn state_ptr(&self, slot: usize, id: Id, bytes: usize) -> Result<u64> {
        if slot >= self.plan.slots || !self.regions.get(id)
            .is_some_and(|r| r.slot_stride > 0 && bytes <= r.bytes)
        {
            return Err(LlamaError::format("NemoChonk CUDA state access out of bounds"));
        }
        self.device.make_current().map_err(cuda_error)?;
        Ok(self.ptr(id, slot))
    }

    fn launch(&self, name: &str, grid: u32,
        bind: impl FnOnce(PtxArgs<'_>) -> PtxArgs<'_>) -> Result<()>
    {
        let module = &self.kernels[name];
        // SAFETY: the validated schedule determines all extents. Modules,
        // stream and the address-stable device arena outlive every launch.
        unsafe { module.launch(&bind(module.args()), [grid, 1, 1], self.stream) }.map_err(cuda_error)
    }

    fn dispatch(&self, slot: usize, span: u32, ops: &[Op]) -> Result<()> {
        let c = &self.plan.c;
        let d = c.embedding_length as u32;
        let routes = c.expert_used_count;
        let p = |id| self.ptr(id, slot);
        let f = |id| p(id) as *mut f32;
        let streams = f(self.plan.streams);
        let stream = self.stream;
        // SAFETY: all kernel arguments refer to the current device's live
        // arena, in checked schedule order, with distinct per-slot caches.
        for &op in ops {
            match op {
                Op::Read { read, norm, dst } => check(unsafe {
                    nemo::try_wide_res_read_rms_f32(streams, f(read), f(norm), f(dst), d, 1, stream)
                }, "wide residual read")?,
                Op::Write { mix, write, y } => check(unsafe {
                    nemo::try_wide_res_write_f32(streams, f(write), f(mix).cast(), nemo::MixKind::F32, f(y), d, 1, stream)
                }, "wide residual write")?,
                Op::Mat { w, x, dst } | Op::MatId { w, x, dst, .. } => {
                    let t = self.plan.tensor(w);
                    let projection = &self.projections[&t.tensor_type];
                    let k = t.dimensions[0] as u32;
                    let n = t.dimensions[1] as u32;
                    let (ids, count, step) = match op {
                        Op::MatId { ids, broadcast, .. } => (p(ids), routes as u32, if broadcast { 0 } else { k }),
                        _ => (0, 1, 0),
                    };
                    let row = t.size_bytes / t.dimensions[1] / t.dimensions.get(2).copied().unwrap_or(1);
                    let m = &projection.module;
                    let args = m.args().buffer("w8", p(w)).buffer("w16", p(w)).buffer("w32", p(w))
                        .buffer("wf", p(w)).buffer("x", p(x)).buffer("rows", ids).buffer("outf", p(dst))
                        .buffer("grid", self.base + projection.grid as u64).buffer("ksigns", self.base + self.signs as u64)
                        .u32("ne0", k).u32("n", n).u32("routed", u32::from(ids != 0)).u32("x_step", step)
                        .u64("src_row", row / projection.row_unit as u64);
                    unsafe { m.launch(&args, [n.div_ceil(4), count, 1], stream) }.map_err(cuda_error)?;
                }
                Op::Act { x, n } => check(unsafe {
                    moe::try_relu_sqr_clamp_f32(f(x), f(x), n as u32, stream)
                }, "relu_sqr_clamp")?,
                Op::Add { x, y, n } => self.launch("add", (n as u32).div_ceil(256),
                    |a| a.buffer("x", p(x)).buffer("y", p(y)).u32("n", n as u32))?,
                Op::Route { logits, bias, ids, weights } => {
                    let space = match c.router_bias_space {
                        RouterBiasSpace::Score => moe::MoeBiasSpace::Score,
                        RouterBiasSpace::Logit => moe::MoeBiasSpace::Logit,
                    };
                    check(unsafe { moe::try_moe_router_topk_f32_with_bias_space(
                        f(logits), f(ids).cast(), f(weights), c.expert_count as i32, routes as i32, 1,
                        c.expert_weights_norm, c.expert_weights_scale, c.expert_count, routes, routes,
                        f(bias), space, stream)
                    }, "NemoChonk router")?;
                }
                Op::ReduceRms { x, weights, norm, dst } => self.launch("normalize", 1,
                    |a| a.buffer("x", p(x)).buffer("weights", p(weights)).buffer("norm", p(norm))
                        .buffer("dst", p(dst)).u32("n", c.moe_latent_size as u32)
                        .u32("routes", routes as u32).f32("eps", c.rms_epsilon))?,
                Op::LayerNorm { x, norm, bias, dst, n } => self.launch("normalize", 1,
                    |a| a.buffer("x", p(x)).buffer("bias", p(bias)).buffer("norm", p(norm))
                        .buffer("dst", p(dst)).u32("n", n as u32)
                        .u32("routes", 0).f32("eps", c.layer_norm_epsilon))?,
                Op::Gdp { q, k, v, beta, alpha, gate, kernel, a, bias, norm, history, memory, tmp, dst } => {
                    let h = c.ssm_group_count as u32;
                    self.launch("gdp_prepare", (c.conv_channels() as u32).div_ceil(128),
                        |args| args.buffer("q", p(q)).buffer("k", p(k)).buffer("v", p(v))
                            .buffer("beta", p(beta)).buffer("alpha", p(alpha)).buffer("taps", p(kernel))
                            .buffer("a", p(a)).buffer("bias", p(bias)).buffer("history", p(history))
                            .buffer("dst", p(tmp)).u32("heads", h))?;
                    let width = c.ssm_group_count * 128;
                    check(unsafe { nemo::try_gdp_recurrence_r3_d128_v64(
                        f(memory), f(tmp), f(tmp).wrapping_add(width), f(tmp).wrapping_add(4 * width),
                        f(beta), f(alpha), f(dst), h, 1, 1, c.decay_min.unwrap_or(0.0), stream)
                    }, "GDP recurrence")?;
                    check(unsafe { nemo::try_gdp_gate_norm_f32(
                        f(dst), f(gate), f(norm), f(dst), h, 1, stream)
                    }, "GDP gate")?;
                }
                Op::Dsa { q, k, v, iq, ik, iw, keys, values, indices, scores, selected, dst } => {
                    let index_h = c.indexer_head_count as u32;
                    let h = c.head_count as u32;
                    let keep = c.indexer_top_k as u32;
                    self.launch("cache_row", 1,
                        |a| a.buffer("position", self.base).buffer("k", p(k)).buffer("v", p(v))
                            .buffer("ik", p(ik)).buffer("iw", p(iw)).buffer("keys", p(keys))
                            .buffer("values", p(values)).buffer("indices", p(indices))
                            .u32("heads", index_h).f32("scale", (128.0 * index_h as f32).sqrt().recip()))?;
                    if keep == 2048 && matches!(index_h, 4 | 8) && matches!(h, 16 | 32) {
                        let pos = self.base as *const i32;
                        let scale = std::ptr::null();
                        let ty = nemo::CacheKind::F16;
                        if span > keep {
                            check(unsafe { nemo::try_nemochonk_indexer_score_f32(
                                f(iq), f(iw), f(indices).cast(), scale, ty, pos, f(scores), index_h, span, 1, stream)
                            }, "index scores")?;
                            check(unsafe { nemo::try_nemochonk_select_topk_2048_i32(
                                f(scores), pos, f(selected).cast(), span, 1, stream)
                            }, "index top-k")?;
                        }
                        check(unsafe { nemo::try_nemochonk_sparse_mqa_d256(
                            f(q), f(keys).cast(), f(values).cast(), scale, scale, ty, pos,
                            f(selected).cast(), f(dst), h, 1, stream)
                        }, "sparse MQA")?;
                    } else {
                        if span > keep {
                            self.launch("index_scores", span, |a|
                                a.buffer("positions", self.base).buffer("k16", p(indices)).buffer("q", p(iq))
                                    .buffer("w", p(iw)).buffer("scores", p(scores)).u32("heads", index_h).u32("keep", keep))?;
                            self.launch("index_select", 1, |a|
                                a.buffer("positions", self.base).buffer("scores", p(scores))
                                    .buffer("selected", p(selected)).u32("keep", keep))?;
                        }
                        self.launch("mqa", h, |a|
                            a.buffer("positions", self.base).buffer("q", p(q)).buffer("k16", p(keys))
                                .buffer("v", p(values)).buffer("selected", p(selected))
                                .buffer("dst", p(dst)).u32("keep", keep))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn submit(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        let width = 3 * self.plan.c.embedding_length;
        let count = streams.len() / width;
        if slot >= self.plan.slots || count == 0 || streams.len() % width != 0
            || count > self.plan.context.saturating_sub(pos)
        {
            return Err(LlamaError::format("invalid CUDA NemoChonk batch"));
        }
        let has_head = self.plan.output != self.plan.streams;
        let output = if has_head { self.plan.c.vocab_size } else { width };
        let needed = streams.len().checked_add(count).and_then(|n| n.max(output).checked_mul(4))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| LlamaError::format("NemoChonk staging size overflow"))?;
        self.device.make_current().map_err(cuda_error)?;
        if needed > self.io_bytes {
            // SAFETY: every previous submission drained before returning.
            // No host addresses are baked into the graphs.
            let new = unsafe { cuda::host_alloc_pinned(needed) }.map_err(cuda_error)?;
            if let Some(old) = self.io.replace(new) {
                unsafe { cuda::free_host(old) }.map_err(cuda_error)?;
            }
            self.io_bytes = needed;
        }
        let host = self.io.unwrap().as_ptr();
        // Bound score launches by the active prefix, recapturing only on
        // bucket changes. The exact position is always read from the device.
        let span = (pos + count).max(2048).next_power_of_two().min(self.plan.context) as u32;
        let defer_head = has_head && count > 1;
        let cut = if defer_head { self.plan.body_len() } else { self.plan.ops.len() };
        let (body, readout) = self.plan.ops.split_at(cut);
        let variant = usize::from(defer_head);
        if self.graph && !self.captures[slot][variant].as_ref().is_some_and(|g| g.span == span) {
            cuda::begin_stream_capture(self.stream, cuda::CUDA_STREAM_CAPTURE_MODE_RELAXED).map_err(cuda_error)?;
            let result = self.dispatch(slot, span, body);
            let graph = cuda::end_stream_capture(self.stream);
            result?;
            let exec = graph.and_then(|g| g.instantiate()).map_err(cuda_error)?;
            self.captures[slot][variant] = Some(Capture { exec, span });
        }
        let result = (|| {
            for (i, row) in streams.chunks_exact(width).enumerate() {
                // SAFETY: each queued upload has its own pinned row. All rows
                // remain live through the final stream drain, including on error.
                unsafe {
                    let at = host.cast::<u32>().add(i * (width + 1));
                    at.write((pos + i) as u32);
                    let input = at.add(1).cast::<f32>();
                    input.copy_from_nonoverlapping(row.as_ptr(), width);
                    check(cuda::cudaMemcpyAsync(self.base as *mut _, at.cast(), 4,
                        cuda::CUDA_MEMCPY_HOST_TO_DEVICE, self.stream), "position upload")?;
                    check(cuda::cudaMemcpyAsync(self.ptr(self.plan.streams, slot) as *mut _, input.cast(),
                        width * 4, cuda::CUDA_MEMCPY_HOST_TO_DEVICE, self.stream), "streams upload")?;
                }
                if let Some(graph) = &self.captures[slot][variant] {
                    graph.exec.launch(self.stream).map_err(cuda_error)?;
                } else {
                    self.dispatch(slot, span, body)?;
                }
            }
            if !readout.is_empty() { self.dispatch(slot, span, readout)?; }
            // SAFETY: the output and the pinned area hold at least output
            // floats, and the same stream has consumed all the input rows.
            check(unsafe { cuda::cudaMemcpyAsync(host, self.ptr(self.plan.output, slot) as *const _, output * 4,
                cuda::CUDA_MEMCPY_DEVICE_TO_HOST, self.stream) }, "result download")
        })();
        let drain = self.device.sync_stream(self.stream);
        result?;
        drain.map_err(cuda_error)?;
        // SAFETY: the stream completed the download and submit has exclusive access.
        Ok(unsafe { std::slice::from_raw_parts(host.cast::<f32>(), output) }.to_vec())
    }
}

impl Device for CudaSplash {
    fn run(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        if streams.len() != 3 * self.plan.c.embedding_length {
            return Err(LlamaError::format("invalid CUDA NemoChonk step"));
        }
        self.submit(slot, pos, streams)
    }

    fn prefill(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        self.submit(slot, pos, streams)
    }

    fn read(&self, slot: usize, id: Id, bytes: usize) -> Result<Vec<u8>> {
        let mut ptr = self.state_ptr(slot, id, bytes)?;
        let mut data = vec![0; bytes];
        for chunk in data.chunks_mut(64 << 20) {
            self.device.download(chunk, ptr, self.stream).map_err(cuda_error)?;
            ptr += chunk.len() as u64;
        }
        Ok(data)
    }

    fn write(&mut self, slot: usize, id: Id, bytes: &[u8]) -> Result<()> {
        self.upload(self.state_ptr(slot, id, bytes.len())?, bytes)
    }

    fn name(&self) -> String {
        let mode = if self.graph { "graph" } else { "eager" };
        format!("cuda:{} Splash {mode}", self.device.arch.target_str())
    }
}
