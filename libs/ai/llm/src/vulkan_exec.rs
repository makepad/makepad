//! Vulkan execution backend for the llama hybrid-decode graphs
//! (libs/ai/vulkan/ONDEVICE.md): the same graphs the Metal and CUDA
//! executors run, on raw Vulkan compute with the Splash kernels of
//! `makepad-ai-vulkan` (kernels/llm.splash).
//!
//! The model mirrors the CUDA executor: the ggml `Context` arena is
//! reflected one-to-one into device memory — the read-only weight region
//! uploaded once (quantised tensors stay in their GGUF block encoding and
//! the mat-vec kernels decode them in registers) and a dirty region holding
//! the KV/recurrent caches and the planned activations. Every `TensorId`
//! resolves to `device_address + logical_offset`. A compiled graph shape is
//! recorded once into a command buffer (input copies, every node, output
//! copies) and that recording is submitted again for every step.
//!
//! Fail-closed like CUDA: `VulkanExecRuntime::new()` needs a usable device,
//! graph compilation needs every node's op/layout/type to have a kernel.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use makepad_ai_loader::quant_iq_tables::IQ3S_GRID;
use makepad_ai_vulkan as vkx;

use crate::error::{LlamaError, Result};
use crate::runtime::{
    build_hybrid_decode_graph_with_attention_key_count, build_hybrid_decode_graph_with_sequences,
    build_hybrid_decode_writes, collect_hybrid_decode_run, import_hybrid_graph_context,
    validate_hybrid_decode_layout, HybridDecodeBatchLayout, HybridDecodeGraph,
    HybridDecodeOutputConfig, HybridDecodeRun, HybridDecodeSpec, HybridSharedCacheTensorIds,
    ImportedHybridGraphContext, LogitsProbeInput,
};
use crate::weights::LoadedGgufWeights;
use crate::{
    ggml_row_size_for_type, Context, Op, SortOrder, Tensor, TensorId, TensorType,
    GGML_ROPE_TYPE_IMROPE, GGML_ROPE_TYPE_MROPE,
};

pub use vkx::DeviceFeatures as VulkanDeviceFeatures;

fn vk(e: String) -> LlamaError {
    LlamaError::unsupported(format!("vulkan: {e}"))
}

struct State {
    // Drop pipelines and device buffers before releasing the shared device reference.
    iq3s_grid: RefCell<Option<vkx::Buffer>>,
    library: RefCell<vkx::Library>,
    device: Arc<vkx::Device>,
}

impl State {
    fn kernel(&self, name: &str) -> Result<Arc<vkx::Kernel>> {
        self.library.borrow_mut().get(&self.device, name).map_err(vk)
    }

    fn iq3s_grid_addr(&self) -> Result<u64> {
        let mut slot = self.iq3s_grid.borrow_mut();
        if let Some(buf) = slot.as_ref() {
            return Ok(buf.address);
        }
        let bytes: Vec<u8> = IQ3S_GRID.iter().flat_map(|w| w.to_le_bytes()).collect();
        let buf = self
            .device
            .buffer(bytes.len() as u64, vkx::BufferKind::Device)
            .map_err(vk)?;
        self.device.upload(&buf, 0, &bytes).map_err(vk)?;
        let addr = buf.address;
        *slot = Some(buf);
        Ok(addr)
    }
}

/// The Vulkan execution backend handle (device + kernel library).
pub struct VulkanExecRuntime {
    state: Rc<State>,
}

/// Device mirror of a ggml `Context` arena.
pub struct VulkanContextArena {
    inner: Rc<Arena>,
}

/// A raw graph planned and mirrored once, with commands replayed for each
/// input set. Drop commands and buffers before their owning runtime.
pub struct VulkanRawGraphSession {
    recorded: RefCell<Option<Recorded>>,
    vision_int8: Option<VisionInt8>,
    arena: Rc<Arena>,
    plan: Plan,
    pinned: Vec<TensorId>,
    inputs: Vec<TensorId>,
    state: Rc<State>,
}

struct Arena {
    /// The read-only weight region in pieces no bigger than one allocation
    /// may be, split at tensor boundaries: (logical start, length, buffer).
    ro: Vec<(usize, usize, vkx::Buffer)>,
    /// Weights repacked into the kernels' 16-aligned layouts (q6_K, q8_0),
    /// each in its own buffer: (logical start, logical bytes, logical row
    /// bytes, repacked row bytes, buffer).
    repacked: Vec<(usize, usize, usize, usize, vkx::Buffer)>,
    ro_split: usize,
    main: vkx::Buffer,
    main_size: usize,
    /// Keeps the device alive until the buffers above are freed.
    _state: Rc<State>,
}

impl Arena {
    /// The device address of logical bytes `[offset, offset + len)`.
    fn address(&self, offset: usize, len: usize) -> Result<u64> {
        for (start, size, row, packed_row, buffer) in &self.repacked {
            if offset >= *start && offset < start + size {
                let rel = offset - start;
                if rel % row != 0 {
                    return Err(LlamaError::format("a view into a repacked weight that does not start at a row"));
                }
                let _ = len;
                return Ok(buffer.address + ((rel / row) * packed_row) as u64);
            }
        }
        if offset < self.ro_split {
            for (start, size, buffer) in &self.ro {
                if offset >= *start && offset < start + size {
                    if offset + len > start + size {
                        return Err(LlamaError::format("device range straddles two weight buffers"));
                    }
                    return Ok(buffer.address + (offset - start) as u64);
                }
            }
            return Err(LlamaError::format(format!("weight offset {offset} has no device buffer")));
        }
        let rel = offset - self.ro_split;
        if rel + len > self.main_size {
            return Err(LlamaError::format(format!(
                "device range [{}..+{}) exceeds arena size {}",
                offset, len, self.main_size
            )));
        }
        Ok(self.main.address + rel as u64)
    }
}

/// One compiled hybrid-decode graph shape on Vulkan.
pub struct CompiledHybridDecodeVulkan {
    // Field order is drop order: the recording and the arena's buffers go
    // before the device they belong to.
    recorded: Option<Recorded>,
    arena: Rc<Arena>,
    spec: HybridDecodeSpec,
    ctx: Context,
    decode: HybridDecodeGraph,
    plan: Plan,
    state: Rc<State>,
}

/// A recorded step: the staging buffer the inputs go in and the outputs
/// come back through, and the command buffer that runs it all.
struct Recorded {
    stream: vkx::Stream,
    staging: vkx::Buffer,
    /// (tensor, staging offset, bytes) per input and per output.
    inputs: Vec<(TensorId, usize, usize)>,
    outputs: Vec<(TensorId, usize, usize)>,
    _q8: Option<vkx::Buffer>,
}

impl VulkanExecRuntime {
    pub fn new() -> Result<Self> {
        let device = vkx::Device::shared().map_err(vk)?;
        let library = vkx::Library::new(vkx::KERNEL_SOURCES).map_err(vk)?;
        Ok(Self {
            state: Rc::new(State {
                iq3s_grid: RefCell::new(None),
                library: RefCell::new(library),
                device,
            }),
        })
    }

    pub fn features(&self) -> VulkanDeviceFeatures {
        self.state.device.features.clone()
    }

    /// Compile an arbitrary graph. Unlike the validation-only one-shot
    /// entry, no_alloc contexts need no host allocation for activations.
    pub fn create_raw_graph_session(
        &self,
        ctx: &Context,
        graph: &crate::Graph,
        pinned: &[TensorId],
    ) -> Result<VulkanRawGraphSession> {
        let plan = plan_raw_graph(ctx, graph, pinned)?;
        let arena = self.mirror_raw_arena(ctx, plan.required_size)?;
        let inputs = graph.leafs.iter().copied().filter(|&id| {
            let t = &ctx.tensors()[id];
            t.data_offset.is_none() && t.view_src.is_none()
        }).collect();
        Ok(VulkanRawGraphSession {
            recorded: RefCell::new(None),
            vision_int8: None,
            arena,
            plan,
            pinned: pinned.to_vec(),
            inputs,
            state: self.state.clone(),
        })
    }

    /// The mmproj caller opts in explicitly; ordinary raw graphs and language
    /// sessions never consult MAKEPAD_VISION_GEMM. Float remains the default.
    pub(crate) fn create_vision_graph_session(
        &self,
        ctx: &Context,
        graph: &crate::Graph,
        pinned: &[TensorId],
    ) -> Result<VulkanRawGraphSession> {
        match std::env::var("MAKEPAD_VISION_GEMM").as_deref() {
            Err(_) | Ok("float") => return self.create_raw_graph_session(ctx, graph, pinned),
            Ok("int8") => {}
            Ok(value) => return Err(LlamaError::unsupported(format!(
                "unknown MAKEPAD_VISION_GEMM={value}; expected float or int8"
            ))),
        }
        let vision_int8 = VisionInt8::prepare(&self.state, ctx, graph, pinned)?;
        let plan = plan_raw_graph_with_reads(ctx, graph, pinned, &vision_int8.reads)?;
        if std::env::var_os("MAKEPAD_VULKAN_PROFILE").is_some() {
            let float_size = plan_raw_graph(ctx, graph, pinned)?.required_size;
            eprintln!("vision.int8: arena {} bytes; float arena {float_size} bytes; arena delta {} bytes",
                plan.required_size, plan.required_size as i128 - float_size as i128);
        }
        let arena = self.mirror_raw_arena(ctx, plan.required_size)?;
        let inputs = graph.leafs.iter().copied().filter(|&id| {
            let t = &ctx.tensors()[id];
            t.data_offset.is_none() && t.view_src.is_none()
        }).collect();
        Ok(VulkanRawGraphSession {
            recorded: RefCell::new(None),
            vision_int8: Some(vision_int8),
            arena,
            plan,
            pinned: pinned.to_vec(),
            inputs,
            state: self.state.clone(),
        })
    }

    fn mirror_raw_arena(&self, ctx: &Context, required_size: usize) -> Result<Rc<Arena>> {
        let device = &self.state.device;
        if ctx.ro_split() != 0 {
            // Reuse the existing segmented weight mirror. Only the dirty
            // region can grow; weight allocations and uploads are retained.
            let mirrored = self.create_context_arena_with_progress(ctx, &mut |_, _| {})?;
            if required_size <= ctx.mem_size() {
                return Ok(mirrored.inner);
            }
            let mut arena = Rc::try_unwrap(mirrored.inner).map_err(|_| LlamaError::format("raw arena unexpectedly shared"))?;
            let size = align_up(required_size - arena.ro_split).max(16);
            let main = device.buffer(size as u64, vkx::BufferKind::Device).map_err(vk)?;
            let mut stream = device.stream(0).map_err(vk)?;
            stream.begin().map_err(vk)?;
            stream.fill(&main, 0, size as u64, 0);
            stream.barrier();
            let used = ctx.used_mem().saturating_sub(arena.ro_split);
            if used > 0 {
                stream.copy(&arena.main, 0, &main, 0, used as u64);
            }
            stream.submit_wait().map_err(vk)?;
            arena.main = main;
            arena.main_size = size;
            return Ok(Rc::new(arena));
        }

        // Owned contexts (including the vision loader) hold weights in
        // their main region. Allocate the final planned size immediately,
        // avoiding a second full weight-sized allocation on the phone.
        let main_size = align_up(required_size.max(ctx.used_mem())).max(16);
        let main = device.buffer(main_size as u64, vkx::BufferKind::Device).map_err(vk)?;
        let mut stream = device.stream(0).map_err(vk)?;
        stream.begin().map_err(vk)?;
        stream.fill(&main, 0, main_size as u64, 0);
        stream.submit_wait().map_err(vk)?;
        let mut at = 0;
        while at < ctx.used_mem() {
            let n = (64 << 20).min(ctx.used_mem() - at);
            device.upload(&main, at as u64, ctx.data_at(at, n).map_err(LlamaError::format)?).map_err(vk)?;
            at += n;
        }
        let mut repacked = Vec::new();
        for t in ctx.tensors().iter().filter(|t| t.view_src.is_none()) {
            let (Some(kind), Some(offset)) = (repack_kind(t), t.data_offset) else { continue };
            let row = t.nb[1];
            let rows = t.nbytes() / row;
            let packed = repack(kind, ctx.data_at(offset, t.nbytes()).map_err(LlamaError::format)?, row, rows);
            let buffer = device.buffer(packed.len() as u64 + 16, vkx::BufferKind::Device).map_err(vk)?;
            device.upload(&buffer, 0, &packed).map_err(vk)?;
            repacked.push((offset, t.nbytes(), row, packed.len() / rows, buffer));
        }
        Ok(Rc::new(Arena { ro: Vec::new(), repacked, ro_split: 0, main, main_size, _state: self.state.clone() }))
    }

    pub fn device_description(&self) -> String {
        self.state.device.features.description()
    }

    pub fn reserve_hybrid_decode_main_buffer_size(
        &self,
        weights: &LoadedGgufWeights,
        spec: &HybridDecodeSpec,
        shared_cache: Option<&HybridSharedCacheTensorIds>,
        n_tokens: usize,
        n_outputs: usize,
    ) -> Result<usize> {
        let ImportedHybridGraphContext { mut ctx, tensor_ids, shared_cache } =
            import_hybrid_graph_context(weights, shared_cache, false)?;
        let key_count = default_reserve_key_count(spec);
        let decode = build_hybrid_decode_graph_with_attention_key_count(
            &mut ctx,
            &tensor_ids,
            spec,
            shared_cache.as_ref(),
            n_tokens,
            n_outputs,
            0,
            key_count,
        )?;
        let plan = plan_graph(&ctx, &decode)?;
        Ok(plan.required_size)
    }

    pub fn create_context_arena_with_progress(
        &self,
        ctx: &Context,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<VulkanContextArena> {
        let device = &self.state.device;
        let ro_split = ctx.ro_split();
        let main_size = ctx.mem_size() - ro_split;
        // Weight pieces: tensors in offset order, packed up to the largest
        // single allocation (a phone may refuse one 3 GB buffer).
        let limit = device.features.max_allocation_bytes.min(1 << 31).max(64 << 20) as usize;
        let mut spans: Vec<(usize, usize, bool)> = ctx
            .tensors()
            .iter()
            .filter(|t| t.view_src.is_none())
            .filter_map(|t| t.data_offset.map(|o| (o, t.nbytes(), repack_kind(t).is_some())))
            .filter(|(o, _, _)| *o < ro_split)
            .collect();
        spans.sort_unstable();
        // Pieces over the weights that stay as they are, cut between
        // tensors at the allocation limit and around repacked tensors.
        let mut covered: Vec<(usize, usize)> = Vec::new();
        let mut piece: Option<(usize, usize)> = None;
        for (o, n, repacked) in spans {
            if n > limit {
                return Err(LlamaError::unsupported(format!("a {n}-byte weight tensor exceeds the device's {limit}-byte allocation limit")));
            }
            if repacked {
                if let Some(p) = piece.take() {
                    covered.push(p);
                }
                continue;
            }
            piece = match piece {
                Some((s, e)) if o + n - s <= limit => Some((s, (o + n).max(e))),
                Some(p) => {
                    covered.push(p);
                    Some((o, o + n))
                }
                None => Some((o, o + n)),
            };
        }
        if let Some(p) = piece {
            covered.push(p);
        }
        let covered: Vec<(usize, usize)> = covered.into_iter().map(|(s, e)| (s, e - s)).collect();
        let mut repacked = Vec::new();
        for t in ctx.tensors() {
            let (Some(kind), Some(o)) = (repack_kind(t), t.data_offset) else { continue };
            if t.view_src.is_some() {
                continue;
            }
            let row = t.nb[1];
            let rows = t.nbytes() / row;
            let src = ctx.data_at(o, t.nbytes()).map_err(LlamaError::format)?;
            let packed = repack(kind, src, row, rows);
            ctx.release_ro_pages(o, t.nbytes());
            let packed_row = packed.len() / rows;
            let buffer = device.buffer(packed.len() as u64 + 16, vkx::BufferKind::Device).map_err(vk)?;
            device.upload(&buffer, 0, &packed).map_err(vk)?;
            repacked.push((o, t.nbytes(), row, packed_row, buffer));
        }
        let mut ro = Vec::new();
        progress(0, ro_split);
        let mut done = 0usize;
        for (start, len) in covered {
            // 16 bytes of slack: the kernels read whole words at block ends.
            let buffer = device.buffer(len as u64 + 16, vkx::BufferKind::Device).map_err(vk)?;
            const CHUNK: usize = 64 << 20;
            let mut at = 0usize;
            while at < len {
                let n = CHUNK.min(len - at);
                let host = ctx.ro_chunk_at(start + at, n).map_err(LlamaError::format)?;
                let step = host.len();
                device.upload(&buffer, at as u64, host).map_err(vk)?;
                // The device holds them now: the mapped file pages go.
                ctx.release_ro_pages(start + at, step);
                at += step;
                done += step;
                progress(done, ro_split);
            }
            ro.push((start, len, buffer));
        }
        let main = device.buffer(main_size.max(16) as u64, vkx::BufferKind::Device).map_err(vk)?;
        let zeros = vec![0u8; (16 << 20).min(main_size.max(16))];
        let mut at = 0usize;
        while at < main_size {
            let n = zeros.len().min(main_size - at);
            device.upload(&main, at as u64, &zeros[..n]).map_err(vk)?;
            at += n;
        }
        let dirty_used = ctx.used_mem().saturating_sub(ro_split);
        let mut at = 0usize;
        while at < dirty_used {
            let n = (64 << 20).min(dirty_used - at);
            let host = ctx.data_at(ro_split + at, n).map_err(LlamaError::format)?;
            device.upload(&main, at as u64, host).map_err(vk)?;
            at += n;
        }
        Ok(VulkanContextArena { inner: Rc::new(Arena { ro, repacked, ro_split, main, main_size, _state: self.state.clone() }) })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compile_hybrid_decode(
        &self,
        weights: &mut LoadedGgufWeights,
        spec: &HybridDecodeSpec,
        shared_cache: &HybridSharedCacheTensorIds,
        arena: &VulkanContextArena,
        n_tokens: usize,
        n_outputs: usize,
        attention_key_base: usize,
        attention_key_count: usize,
        n_seqs: usize,
    ) -> Result<CompiledHybridDecodeVulkan> {
        let ImportedHybridGraphContext { mut ctx, tensor_ids, shared_cache } =
            import_hybrid_graph_context(weights, Some(shared_cache), false)?;
        let decode = build_hybrid_decode_graph_with_sequences(
            &mut ctx,
            &tensor_ids,
            spec,
            shared_cache.as_ref(),
            n_tokens,
            n_outputs,
            attention_key_base,
            attention_key_count,
            n_seqs,
        )?;
        let plan = plan_graph(&ctx, &decode)?;
        if plan.required_size > ctx.mem_size() {
            return Err(LlamaError::format(format!(
                "context out of memory allocating {} bytes for graph activations (context arena is {} bytes)",
                plan.required_size - ctx.used_mem(),
                ctx.mem_size(),
            )));
        }
        Ok(CompiledHybridDecodeVulkan {
            state: self.state.clone(),
            arena: arena.inner.clone(),
            spec: spec.clone(),
            ctx,
            decode,
            plan,
            recorded: None,
        })
    }

    /// Validation entry: execute an arbitrary graph over `ctx` through the
    /// exact planner/dispatch path the session uses (a private arena), and
    /// read back `wanted`. Used by the op checks against CPU references.
    pub fn execute_raw_graph(
        &self,
        ctx: &Context,
        graph: &crate::Graph,
        pinned: &[TensorId],
        writes: &[(TensorId, Vec<u8>)],
        wanted: &[TensorId],
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let plan = plan_raw_graph(ctx, graph, pinned)?;
        if plan.required_size > ctx.mem_size() {
            return Err(LlamaError::format("context out of memory for graph activations"));
        }
        let arena = self.create_context_arena_with_progress(ctx, &mut |_, _| {})?;
        let device = &self.state.device;
        for (id, bytes) in writes {
            let offset = *plan.bindings.get(id).ok_or_else(|| LlamaError::format("write to an unbound tensor"))?;
            arena.inner.address(offset, bytes.len())?;
            device.upload(&arena.inner.main, (offset - arena.inner.ro_split) as u64, bytes).map_err(vk)?;
        }
        let mut s = device.stream(0).map_err(vk)?;
        s.begin().map_err(vk)?;
        let q8 = plan.q8_scratch(device)?;
        let view = ExecView { state: &self.state, arena: &arena.inner, ctx, plan: &plan, scratch: q8.as_ref().map(|(_, a, b)| (*a, *b)), hazards: Default::default(), q8_live: Default::default() };
        for index in 0..plan.nodes.len() {
            view.dispatch_node(&mut s, index).map_err(|err| LlamaError::format(format!("node {index}: {err:?}")))?;
        }
        s.barrier();
        s.submit_wait().map_err(vk)?;
        let mut out = BTreeMap::new();
        for id in wanted {
            let t = ctx.tensor(*id).ok_or_else(|| LlamaError::format("invalid output tensor"))?;
            let offset = *plan.bindings.get(id).ok_or_else(|| LlamaError::format("output has no binding"))?;
            let bytes = if offset < arena.inner.ro_split {
                ctx.data_at(offset, t.nbytes()).map_err(LlamaError::format)?.to_vec()
            } else {
                device.download(&arena.inner.main, (offset - arena.inner.ro_split) as u64, t.nbytes()).map_err(vk)?
            };
            out.insert(*id, bytes);
        }
        Ok(out)
    }

    pub fn read_arena_bytes(&self, arena: &VulkanContextArena, offset: usize, len: usize) -> Result<Vec<u8>> {
        let a = &arena.inner;
        if offset < a.ro_split {
            return Err(LlamaError::format("reading back the read-only weight region"));
        }
        a.address(offset, len)?;
        self.state.device.download(&a.main, (offset - a.ro_split) as u64, len).map_err(vk)
    }

    pub fn write_arena_bytes(&self, arena: &VulkanContextArena, offset: usize, bytes: &[u8]) -> Result<()> {
        let a = &arena.inner;
        if offset < a.ro_split {
            return Err(LlamaError::format("writing into the read-only weight region"));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        a.address(offset, bytes.len())?;
        self.state.device.upload(&a.main, (offset - a.ro_split) as u64, bytes).map_err(vk)
    }

    pub fn clear_arena_ranges(&self, arena: &VulkanContextArena, ranges: &[(usize, usize)]) -> Result<()> {
        let a = &arena.inner;
        let mut s = self.state.device.stream(0).map_err(vk)?;
        s.begin().map_err(vk)?;
        for &(offset, len) in ranges {
            if len == 0 {
                continue;
            }
            if offset < a.ro_split {
                return Err(LlamaError::format(format!(
                    "refusing to clear read-only Vulkan arena range [{}..+{}) below split {}",
                    offset, len, a.ro_split
                )));
            }
            a.address(offset, len)?;
            // vkCmdFillBuffer needs 4-byte multiples; cache rows always are.
            s.fill(&a.main, (offset - a.ro_split) as u64, (len as u64 + 3) & !3, 0);
        }
        s.submit_wait().map_err(vk)
    }
}

/// Which weights the kernels read in a repacked layout.
fn repack_kind(t: &Tensor) -> Option<Quant> {
    if t.op != Op::None || t.data_offset.is_none() || t.ne[0] % 256 != 0 {
        return None;
    }
    match t.desc.ty {
        TensorType::Q6K => Some(Quant::Q6K),
        TensorType::Q8_0 => Some(Quant::Q80),
        _ => None,
    }
}

/// `rows` rows of `row` bytes in the kernels' layout: q6_K blocks padded
/// from 210 to 224 bytes; q8_0 per 8 blocks the eight f16 scales first,
/// then the eight blocks' int8 (272 bytes either way).
fn repack(kind: Quant, src: &[u8], row: usize, rows: usize) -> Vec<u8> {
    match kind {
        Quant::Q6K => {
            let blocks = row / 210;
            let mut out = vec![0u8; rows * blocks * 224];
            for (i, b) in src.chunks_exact(210).enumerate() {
                out[i * 224..i * 224 + 210].copy_from_slice(b);
            }
            out
        }
        Quant::Q80 => {
            let mut out = vec![0u8; src.len()];
            for (u, unit) in src.chunks_exact(272).enumerate() {
                let o = &mut out[u * 272..(u + 1) * 272];
                for (i, b) in unit.chunks_exact(34).enumerate() {
                    o[2 * i..2 * i + 2].copy_from_slice(&b[..2]);
                    o[16 + 32 * i..16 + 32 * (i + 1)].copy_from_slice(&b[2..]);
                }
            }
            out
        }
        _ => src.to_vec(),
    }
}

/// The row bytes the kernels see for a weight of `ty` (repacked rows for
/// the repacked types).
fn kernel_row_bytes(ty: TensorType, ne0: i64) -> Result<usize> {
    let row = ggml_row_size_for_type(ty, ne0).map_err(LlamaError::format)?;
    Ok(match ty {
        TensorType::Q6K => row / 210 * 224,
        _ => row,
    })
}

fn default_reserve_key_count(spec: &HybridDecodeSpec) -> usize {
    use crate::runtime::HybridLayerSpec;
    for layer in &spec.layers {
        if let HybridLayerSpec::Attention { decode, .. } = layer {
            return decode.cache.max_context as usize;
        }
    }
    1
}

struct VisionInt8Call {
    weight: (usize, u32, u32),
    dims: [u32; 3],
    input: TensorId,
    bias: Option<TensorId>,
}

/// Owned by the resident mmproj graph, after its recording and before its
/// device in drop order. Shape-sharing bounds scratch by matrix shapes, not
/// layer count. None entries are GEMMs folded into their bias consumer.
struct VisionInt8 {
    weights: BTreeMap<(usize, u32, u32), vkx::Int8Weights>,
    gemms: BTreeMap<[u32; 3], vkx::Int8Gemm>,
    calls: BTreeMap<TensorId, Option<VisionInt8Call>>,
    reads: BTreeMap<TensorId, Vec<TensorId>>,
}

impl VisionInt8 {
    fn prepare(state: &State, ctx: &Context, graph: &crate::Graph, pinned: &[TensorId]) -> Result<Self> {
        vkx::Int8Gemm::supports(&state.device, vkx::Int8GemmMode::Dot4 { rows: 4 }).map_err(vk)?;
        let mut out = Self {
            weights: BTreeMap::new(), gemms: BTreeMap::new(),
            calls: BTreeMap::new(), reads: BTreeMap::new(),
        };
        let tensors = ctx.tensors();
        let mut fused = 0;
        for (index, &id) in graph.nodes.iter().enumerate() {
            let t = &tensors[id];
            if t.op != Op::MulMat { continue; }
            let (Some(aid), Some(bid)) = (t.src[0], t.src[1]) else { continue };
            let (a, b) = (&tensors[aid], &tensors[bid]);
            let (root, extra) = resolve_root(tensors, aid)?;
            let weight_root = &tensors[root];
            let Some(offset) = weight_root.data_offset else { continue };
            if weight_root.op != Op::None || weight_root.desc.usage != crate::BufferUsage::Weights
                || !matches!(a.desc.ty, TensorType::F16 | TensorType::F32)
                || b.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32
                || !a.is_contiguous() || !b.is_contiguous() || !t.is_contiguous()
                || a.ne[2..] != [1, 1] || b.ne[2..] != [1, 1] || t.ne[2..] != [1, 1]
                || a.ne[0] != b.ne[0] || t.ne[..2] != [a.ne[1], b.ne[1]]
                || a.ne.iter().chain(b.ne.iter()).any(|&d| d <= 0 || d > u32::MAX as i64)
            {
                continue;
            }
            let dims = [n32(a.ne[1]), n32(a.ne[0]), n32(b.ne[1])];
            let key = (offset + extra, dims[0], dims[1]);
            if let std::collections::btree_map::Entry::Vacant(entry) = out.weights.entry(key) {
                let bytes = ctx.data_at(key.0, a.nbytes()).map_err(LlamaError::format)?;
                let values: Vec<f32> = if a.desc.ty == TensorType::F16 {
                    bytes.chunks_exact(2).map(|c| makepad_ai_loader::quant::f16_to_f32(
                        u16::from_le_bytes([c[0], c[1]])
                    )).collect()
                } else {
                    bytes.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
                };
                entry.insert(vkx::Int8Weights::upload(&state.device, dims[0], dims[1], &values).map_err(vk)?);
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = out.gemms.entry(dims) {
                entry.insert(vkx::Int8Gemm::new_nt(&state.device, &mut state.library.borrow_mut(),
                    dims[0], dims[1], dims[2]).map_err(vk)?);
            }
            let mut dst = id;
            let mut bias = None;
            // Fuse only an immediate compute consumer with no other observer
            // of the unbiased result. The planner retains both GEMM inputs
            // until this consumer, before assigning any reusable arena slots.
            if let Some(&next) = graph.nodes[index + 1..].iter().find(|&&nid| {
                !matches!(tensors[nid].op, Op::None | Op::View | Op::Reshape | Op::Permute | Op::Transpose)
            }) {
                let add = &tensors[next];
                if add.op == Op::Add && add.is_contiguous() && add.ne == t.ne && add.desc.ty == TensorType::F32 {
                    let other = if add.src[0] == Some(id) { add.src[1] }
                        else if add.src[1] == Some(id) { add.src[0] } else { None };
                    if let Some(bias_id) = other {
                        let bt = &tensors[bias_id];
                        let (br, _) = resolve_root(tensors, bias_id)?;
                        if bt.desc.ty == TensorType::F32 && bt.is_contiguous() && bt.ne == [a.ne[1], 1, 1, 1]
                            && tensors[br].op == Op::None && tensors[br].data_offset.is_some()
                            && tensors[br].desc.usage == crate::BufferUsage::Weights
                            && !used_elsewhere(tensors, &graph.nodes, pinned, id, next)
                        {
                            dst = next;
                            bias = Some(bias_id);
                            out.calls.insert(id, None);
                            out.reads.insert(next, vec![aid, bid]);
                            fused += 1;
                        }
                    }
                }
            }
            out.calls.insert(dst, Some(VisionInt8Call { weight: key, dims, input: bid, bias }));
        }
        eprintln!("vision.int8: {} GEMMs, {fused} fused biases, {} weight matrices, {} scratch shapes; added weights {} bytes, scratch {} bytes (float arena retained)",
            out.calls.values().filter(|v| v.is_some()).count(), out.weights.len(), out.gemms.len(),
            out.weight_bytes(), out.scratch_bytes());
        Ok(out)
    }

    fn weight_bytes(&self) -> usize {
        self.weights.values().map(|w| (w.codes.size + w.metadata.size) as usize).sum()
    }

    fn scratch_bytes(&self) -> usize {
        self.gemms.values().map(|g| (g.activation_codes.size + g.activation_metadata.size) as usize).sum()
    }

    fn dispatch(&self, view: &ExecView<'_>, stream: &mut vkx::Stream, id: TensorId) -> Result<bool> {
        let Some(call) = self.calls.get(&id) else { return Ok(false) };
        if let Some(call) = call {
            // All scratch of a shape is reused. Order its prior reader before
            // quantisation, and publish the fused output to ordinary nodes.
            view.inner_barrier(stream);
            self.gemms[&call.dims].encode_addresses(stream, &self.weights[&call.weight],
                view.addr(call.input)?, view.addr(id)?, call.bias.map(|b| view.addr(b)).transpose()?).map_err(vk)?;
            view.inner_barrier(stream);
            let writes = [view.range(id)?];
            view.q8_live.borrow_mut().retain(|e| !overlaps(&writes, (e.0, e.0 + 1)));
        }
        Ok(true)
    }
}

impl VulkanRawGraphSession {
    /// Upload full contiguous inputs, replay the graph, read pinned outputs.
    /// `ctx` must be the context used to create this session; adding other
    /// graph shapes to it is allowed because existing tensor IDs stay stable.
    pub fn execute(
        &self,
        ctx: &Context,
        writes: &[(TensorId, &[u8])],
        wanted: &[TensorId],
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        for id in &self.inputs {
            if !writes.iter().any(|(written, _)| written == id) {
                return Err(LlamaError::format(format!("raw graph input {id} has no data")));
            }
        }
        for (id, bytes) in writes {
            let t = ctx.tensor(*id).ok_or_else(|| LlamaError::format("invalid raw graph input"))?;
            if !t.is_contiguous() || bytes.len() != t.nbytes() {
                return Err(LlamaError::format("raw graph writes must cover one contiguous tensor"));
            }
            self.main_place(*id, bytes.len())?;
        }
        for id in wanted {
            if !self.pinned.contains(id) {
                return Err(LlamaError::format(format!("raw graph output {id} was not pinned at creation")));
            }
            let t = ctx.tensor(*id).ok_or_else(|| LlamaError::format("invalid raw graph output"))?;
            if !t.is_contiguous() {
                return Err(LlamaError::format("raw graph readback requires contiguous output"));
            }
            self.main_place(*id, t.nbytes())?;
        }
        let mut recorded = self.recorded.borrow_mut();
        let same = recorded.as_ref().is_some_and(|r| {
            r.inputs.len() == writes.len()
                && r.inputs.iter().zip(writes).all(|((id, _, len), (written, bytes))| id == written && *len == bytes.len())
                && r.outputs.iter().map(|o| o.0).eq(wanted.iter().copied())
        });
        if !same {
            *recorded = None;
            *recorded = Some(self.record(ctx, writes, wanted)?);
        }
        let rec = recorded.as_mut().unwrap();
        let mapped = rec.staging.mapped().ok_or_else(|| LlamaError::format("raw staging buffer is not mapped"))?;
        for ((_, at, len), (_, bytes)) in rec.inputs.iter().zip(writes) {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.add(*at), *len) };
        }
        rec.stream.submit_wait().map_err(vk)?;
        let mut outputs = BTreeMap::new();
        for (id, at, len) in &rec.outputs {
            let mut bytes = vec![0; *len];
            unsafe { std::ptr::copy_nonoverlapping(mapped.add(*at), bytes.as_mut_ptr(), *len) };
            outputs.insert(*id, bytes);
        }
        if std::env::var_os("MAKEPAD_VULKAN_PROFILE").is_some() {
            let mut by = BTreeMap::<String, (f64, usize)>::new();
            for (label, ms) in rec.stream.timings().map_err(vk)? {
                if let Some(node) = label.parse::<usize>().ok().and_then(|i| self.plan.nodes.get(i)) {
                    let kind = match self.vision_int8.as_ref().and_then(|v| v.calls.get(&node.node_id)) {
                        Some(None) => continue,
                        Some(Some(_)) => "VisionInt8Gemm".to_string(),
                        None => format!("{:?}", node.sel),
                    };
                    let entry = by.entry(kind).or_default();
                    entry.0 += ms;
                    entry.1 += 1;
                }
            }
            for (name, (ms, count)) in by {
                eprintln!("vulkan.raw.profile: {name} {ms:.3} ms / {count}");
            }
        }
        Ok(outputs)
    }

    pub fn device_bytes(&self) -> usize {
        self.arena.main_size + self.arena.ro.iter().map(|(_, _, b)| b.size as usize).sum::<usize>()
            + self.arena.repacked.iter().map(|(_, _, _, _, b)| b.size as usize).sum::<usize>()
            + self.vision_int8.as_ref().map_or(0, |v| v.weight_bytes() + v.scratch_bytes())
    }

    pub fn node_count(&self) -> usize {
        self.plan.nodes.iter().filter(|n| n.sel != Sel::Skip
            && !self.vision_int8.as_ref().is_some_and(|v| matches!(v.calls.get(&n.node_id), Some(None)))).count()
    }

    fn main_place(&self, id: TensorId, len: usize) -> Result<(&vkx::Buffer, u64)> {
        let offset = *self.plan.bindings.get(&id).ok_or_else(|| LlamaError::format("raw tensor has no binding"))?;
        if offset < self.arena.ro_split {
            return Err(LlamaError::format("raw input/output in the read-only region"));
        }
        self.arena.address(offset, len)?;
        Ok((&self.arena.main, (offset - self.arena.ro_split) as u64))
    }

    fn record(&self, ctx: &Context, writes: &[(TensorId, &[u8])], wanted: &[TensorId]) -> Result<Recorded> {
        let device = &self.state.device;
        let mut size = 0;
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for (id, bytes) in writes {
            inputs.push((*id, size, bytes.len()));
            size += align_up(bytes.len());
        }
        for id in wanted {
            let len = ctx.tensor(*id).unwrap().nbytes();
            outputs.push((*id, size, len));
            size += align_up(len);
        }
        let staging = device.buffer(size.max(16) as u64, vkx::BufferKind::Staging).map_err(vk)?;
        let timed = std::env::var_os("MAKEPAD_VULKAN_PROFILE").is_some();
        let mut stream = device.stream(if timed { self.plan.nodes.len() as u32 + 1 } else { 0 }).map_err(vk)?;
        stream.begin().map_err(vk)?;
        for (id, at, len) in &inputs {
            if *len > 0 {
                let (buffer, offset) = self.main_place(*id, *len)?;
                stream.copy(&staging, *at as u64, buffer, offset, *len as u64);
            }
        }
        stream.barrier();
        let q8 = self.plan.q8_scratch(device)?;
        let view = ExecView { state: &self.state, arena: &self.arena, ctx, plan: &self.plan, scratch: q8.as_ref().map(|(_, a, b)| (*a, *b)), hazards: Default::default(), q8_live: Default::default() };
        for index in 0..self.plan.nodes.len() {
            if timed { stream.mark(&index.to_string()); }
            if let Some(vision) = &self.vision_int8 {
                if vision.dispatch(&view, &mut stream, self.plan.nodes[index].node_id)? {
                    continue;
                }
            }
            view.dispatch_node(&mut stream, index).map_err(|e| LlamaError::format(format!("raw node {index}: {e:?}")))?;
        }
        stream.barrier();
        if timed { stream.mark("end"); }
        for (id, at, len) in &outputs {
            if *len > 0 {
                let (buffer, offset) = self.main_place(*id, *len)?;
                stream.copy(buffer, offset, &staging, *at as u64, *len as u64);
            }
        }
        stream.end().map_err(vk)?;
        Ok(Recorded { stream, staging, inputs, outputs, _q8: q8.map(|(buffer, _, _)| buffer) })
    }
}

impl CompiledHybridDecodeVulkan {
    pub fn decode(&self) -> &HybridDecodeGraph {
        &self.decode
    }

    pub fn execute(
        &mut self,
        input: LogitsProbeInput<'_>,
        layout: &HybridDecodeBatchLayout,
        capture_hidden: bool,
        skip_logits_readback: bool,
    ) -> Result<HybridDecodeRun> {
        let t0 = std::time::Instant::now();
        validate_hybrid_decode_layout(&self.ctx, &self.spec, &self.decode, layout)?;
        let writes = build_hybrid_decode_writes(&self.ctx, &self.spec, &self.decode, input, layout)?;
        let t_writes = t0.elapsed();
        let mut wanted = vec![self.decode.result_logits];
        if capture_hidden {
            wanted.push(self.decode.result_hidden);
        }
        let skip_logits = !capture_hidden && skip_logits_readback;
        let wanted_read: Vec<TensorId> = if skip_logits { Vec::new() } else { wanted };
        let outputs = self.run(&writes, &wanted_read)?;
        let t_run = t0.elapsed();
        if skip_logits {
            return Ok(HybridDecodeRun {
                hidden: Vec::new(),
                logits: Vec::new(),
                n_tokens: layout.positions.len().max(1),
                hidden_size: 0,
                vocab_size: 0,
                selected_experts: Vec::new(),
            });
        }
        let config = if capture_hidden { HybridDecodeOutputConfig::FULL } else { HybridDecodeOutputConfig::LOGITS_ONLY };
        let run = collect_hybrid_decode_run(&self.ctx, &self.decode, config, &outputs);
        if std::env::var("MAKEPAD_VULKAN_PROFILE").is_ok() {
            let wb: usize = writes.iter().map(|w| w.1.len()).sum();
            eprintln!(
                "vulkan.host: writes {:.2} ms ({} B) run {:.2} ms collect {:.2} ms",
                t_writes.as_secs_f64() * 1e3,
                wb,
                (t_run - t_writes).as_secs_f64() * 1e3,
                (t0.elapsed() - t_run).as_secs_f64() * 1e3
            );
        }
        run
    }

    /// Writes the inputs, runs the recorded step (recording it first when
    /// the input set changed), reads the outputs.
    fn run(&mut self, writes: &[(TensorId, Vec<u8>)], wanted: &[TensorId]) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let same = self.recorded.as_ref().is_some_and(|r| {
            r.inputs.len() == writes.iter().filter(|(_, b)| !b.is_empty()).count()
                && r.inputs.iter().zip(writes.iter().filter(|(_, b)| !b.is_empty())).all(|(a, (id, b))| a.0 == *id && a.2 == b.len())
                && r.outputs.iter().map(|o| o.0).eq(wanted.iter().copied())
        });
        if !same {
            self.recorded = None;
            self.recorded = Some(self.record(writes, wanted)?);
        }
        let rec = self.recorded.as_mut().unwrap();
        let staging = rec.staging.mapped().ok_or_else(|| LlamaError::format("staging buffer is not mapped"))?;
        for ((_, at, len), (_, bytes)) in rec.inputs.iter().zip(writes.iter().filter(|(_, b)| !b.is_empty())) {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), staging.add(*at), *len) };
        }
        let ts = std::time::Instant::now();
        rec.stream.submit_wait().map_err(vk)?;
        let t_gpu = ts.elapsed();
        let mut out = BTreeMap::new();
        for (id, at, len) in &rec.outputs {
            let mut host = vec![0u8; *len];
            unsafe { std::ptr::copy_nonoverlapping(staging.add(*at), host.as_mut_ptr(), *len) };
            out.insert(*id, host);
        }
        if std::env::var("MAKEPAD_VULKAN_PROFILE").is_ok() {
            eprintln!("vulkan.host: submit+wait {:.2} ms, readback {:.2} ms", t_gpu.as_secs_f64() * 1e3, (ts.elapsed() - t_gpu).as_secs_f64() * 1e3);
            self.report_profile()?;
        }
        Ok(out)
    }

    fn record(&self, writes: &[(TensorId, Vec<u8>)], wanted: &[TensorId]) -> Result<Recorded> {
        let device = &self.state.device;
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        let mut size = 0usize;
        for (id, bytes) in writes.iter().filter(|(_, b)| !b.is_empty()) {
            inputs.push((*id, size, bytes.len()));
            size += (bytes.len() + 15) & !15;
        }
        for id in wanted {
            let len = self.ctx.tensor(*id).map(|t| t.nbytes()).unwrap_or(0);
            outputs.push((*id, size, len));
            size += (len + 15) & !15;
        }
        let staging = device.buffer(size.max(16) as u64, vkx::BufferKind::Staging).map_err(vk)?;
        let timed = std::env::var("MAKEPAD_VULKAN_PROFILE").is_ok();
        // `total`: only the whole step's GPU time (marks between nodes cost).
        let total_only = std::env::var("MAKEPAD_VULKAN_PROFILE").as_deref() == Ok("total");
        let mut stream = device.stream(if timed { self.plan.nodes.len() as u32 + 2 } else { 0 }).map_err(vk)?;
        stream.begin().map_err(vk)?;
        for (id, at, len) in &inputs {
            let (buffer, rel) = self.main_place(*id, *len)?;
            stream.copy(&staging, *at as u64, buffer, rel, *len as u64);
        }
        stream.barrier();
        let q8 = self.plan.q8_scratch(device)?;
        let view = ExecView { state: &self.state, arena: &self.arena, ctx: &self.ctx, plan: &self.plan, scratch: q8.as_ref().map(|(_, a, b)| (*a, *b)), hazards: Default::default(), q8_live: Default::default() };
        for index in 0..self.plan.nodes.len() {
            if timed && (!total_only || index == 0) {
                stream.mark(&format!("{index}"));
            }
            view.dispatch_node(&mut stream, index)
                .map_err(|err| LlamaError::format(format!("node {index}: {err:?}")))?;
        }
        stream.barrier();
        if timed {
            let (dispatches, barriers) = stream.command_counts();
            eprintln!("vulkan.plan: nodes={} dispatches={dispatches} barriers={barriers}", self.plan.nodes.len());
        }
        if timed {
            stream.mark("end");
        }
        for (id, at, len) in &outputs {
            let (buffer, rel) = self.main_place(*id, *len)?;
            stream.copy(buffer, rel, &staging, *at as u64, *len as u64);
        }
        stream.end().map_err(vk)?;
        Ok(Recorded { stream, staging, inputs, outputs, _q8: q8.map(|(b, _, _)| b) })
    }

    /// The dirty-region buffer and offset of a planned tensor.
    fn main_place(&self, id: TensorId, len: usize) -> Result<(&vkx::Buffer, u64)> {
        let offset = *self.plan.bindings.get(&id).ok_or_else(|| LlamaError::format(format!("tensor {id} has no device binding")))?;
        if offset < self.arena.ro_split {
            return Err(LlamaError::format("graph input/output in the read-only region"));
        }
        self.arena.address(offset, len)?;
        Ok((&self.arena.main, (offset - self.arena.ro_split) as u64))
    }

    /// GPU milliseconds of the last run by kernel, printed to stderr
    /// (MAKEPAD_VULKAN_PROFILE).
    fn report_profile(&self) -> Result<()> {
        let mut by: BTreeMap<String, (f64, usize)> = BTreeMap::new();
        let mut total = 0.0;
        let timings = self.node_timings()?;
        let mut slow: Vec<&(String, f64)> = timings.iter().collect();
        slow.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        for (what, ms) in slow.iter().take(6) {
            eprintln!("vulkan.slow: {ms:.3} ms {what}");
        }
        if std::env::var("MAKEPAD_VULKAN_PROFILE").as_deref() == Ok("seq") {
            for (what, ms) in timings.iter().filter(|(w, _)| !w.starts_with("Skip")).take(70) {
                eprintln!("vulkan.seq: {ms:.3} {what}");
            }
        }
        for (what, ms) in timings.iter().cloned() {
            let key = what.split(' ').next().unwrap_or("").to_string();
            let e = by.entry(key).or_insert((0.0, 0));
            e.0 += ms;
            e.1 += 1;
            total += ms;
        }
        let mut v: Vec<_> = by.into_iter().collect();
        v.sort_by(|a, b| b.1 .0.partial_cmp(&a.1 .0).unwrap());
        let parts: Vec<String> = v.iter().take(8).map(|(k, (ms, n))| format!("{k} {ms:.2}ms/{n}")).collect();
        eprintln!("vulkan.profile: {total:.2} ms | {}", parts.join(" | "));
        Ok(())
    }

    /// Per-node GPU milliseconds of the last run (MAKEPAD_VULKAN_PROFILE).
    pub fn node_timings(&self) -> Result<Vec<(String, f64)>> {
        let Some(rec) = &self.recorded else { return Ok(Vec::new()) };
        let raw = rec.stream.timings().map_err(vk)?;
        let tensors = self.ctx.tensors();
        Ok(raw
            .into_iter()
            .map(|(label, ms)| {
                let what = label
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| self.plan.nodes.get(i))
                    .map(|n| {
                        let t = &tensors[n.node_id];
                        let srcs: Vec<String> = t.src.iter().flatten().map(|s| format!("{:?}", tensors[*s].ne)).collect();
                        format!("{:?} {:?} {:?} <- {}", n.sel, t.op, t.ne, srcs.join(" "))
                    })
                    .unwrap_or(label);
                (what, ms)
            })
            .collect())
    }

    pub fn execute_with_layout(&mut self, input: LogitsProbeInput<'_>, layout: &HybridDecodeBatchLayout) -> Result<HybridDecodeRun> {
        self.execute(input, layout, true, false)
    }

    pub fn execute_logits_only_with_layout(&mut self, input: LogitsProbeInput<'_>, layout: &HybridDecodeBatchLayout) -> Result<HybridDecodeRun> {
        self.execute(input, layout, false, false)
    }

    pub fn execute_logits_only_with_layout_options(
        &mut self,
        input: LogitsProbeInput<'_>,
        layout: &HybridDecodeBatchLayout,
        skip_logits_readback: bool,
    ) -> Result<HybridDecodeRun> {
        self.execute(input, layout, false, skip_logits_readback)
    }
}

// ---------------------------------------------------------------------------
// Planning: kernel selection, then storage (lifetimes + offsets).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sel {
    Skip,
    Copy,
    Concat,
    GetRowsF32,
    GetRowsF32_4d,
    GetRowsQ(Quant),
    SetRows { f16: bool },
    Norm { l2: bool },
    /// rms_norm(x) * w, the Mul node of a fused RmsNorm + Mul.
    NormMul,
    /// act(x) * g, the Mul node of a fused Unary + Mul.
    UnaryMul(u32),
    /// add -> activation, optionally followed by a multiply.
    AddUnary { add: TensorId, op: u32, gate: Option<TensorId> },
    SsmConvSilu { conv: TensorId },
    /// Single-sequence cache round trips, with the row selected on device.
    ConvState { get: TensorId, set: TensorId },
    GatedDeltaState { get: TensorId, set: TensorId },
    RopeMulti,
    Unary(u32),
    Glu(u32),
    GluStrided(u32),
    Binary(u32),
    SumRows,
    Clamp,
    Scale,
    Repeat,
    Argsort { desc: bool },
    TopK,
    MulMatId(MoeVkKind),
    MulMatDeq(MoeVkKind),
    Gemv(Quant),
    SsmConv,
    GatedDeltaNet,
    Attn,
    FloatGemm { f16: bool },
    LayerNorm,
    Softmax,
    RopeVision,
    UpscaleBilinear { aa: bool },
    VisionAttn,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum MoeVkKind {
    Q4K,
    Q5K,
    Q6K,
    Q80,
    Q80Raw,
    Q3K,
    Iq4Xs,
    Iq4Nl,
    Iq3S,
    F8E4M3,
    Bf16,
    F16,
    F32,
}

impl MoeVkKind {
    fn of_mul_mat_id(t: &Tensor) -> Option<Self> {
        Some(match t.desc.ty {
            TensorType::Q4K => Self::Q4K,
            TensorType::Q5K => Self::Q5K,
            TensorType::Q6K => {
                if repack_kind(t) == Some(Quant::Q6K) {
                    Self::Q6K
                } else {
                    return None;
                }
            }
            TensorType::Q8_0 => {
                if repack_kind(t) == Some(Quant::Q80) {
                    Self::Q80
                } else {
                    Self::Q80Raw
                }
            }
            TensorType::Q3K => Self::Q3K,
            TensorType::IQ4Xs => Self::Iq4Xs,
            TensorType::IQ4Nl => Self::Iq4Nl,
            TensorType::IQ3S => Self::Iq3S,
            TensorType::F8E4M3 => Self::F8E4M3,
            TensorType::BF16 => Self::Bf16,
            TensorType::F16 => Self::F16,
            TensorType::F32 => Self::F32,
            _ => return None,
        })
    }

    fn of_mul_mat_deq(ty: TensorType) -> Option<Self> {
        Some(match ty {
            TensorType::Q3K => Self::Q3K,
            TensorType::IQ4Xs => Self::Iq4Xs,
            TensorType::IQ4Nl => Self::Iq4Nl,
            TensorType::IQ3S => Self::Iq3S,
            TensorType::F8E4M3 => Self::F8E4M3,
            TensorType::BF16 => Self::Bf16,
            _ => return None,
        })
    }

    fn blk_elems(self) -> usize {
        match self {
            Self::Q4K | Self::Q5K | Self::Q6K | Self::Q80 | Self::Q3K | Self::Iq4Xs | Self::Iq3S => 256,
            Self::Q80Raw | Self::Iq4Nl => 32,
            Self::F8E4M3 | Self::Bf16 | Self::F16 | Self::F32 => 1,
        }
    }

    fn mul_mat_id_kernel(self) -> &'static str {
        match self {
            Self::Q4K => "mul_mat_id_q4k",
            Self::Q5K => "mul_mat_id_q5k",
            Self::Q6K => "mul_mat_id_q6k",
            Self::Q80 => "mul_mat_id_q80",
            Self::Q80Raw => "mul_mat_id_q80_raw",
            Self::Q3K => "mul_mat_id_q3k",
            Self::Iq4Xs => "mul_mat_id_iq4xs",
            Self::Iq4Nl => "mul_mat_id_iq4nl",
            Self::Iq3S => "mul_mat_id_iq3s",
            Self::F8E4M3 => "mul_mat_id_f8_e4m3",
            Self::Bf16 => "mul_mat_id_bf16",
            Self::F16 => "mul_mat_id_f16",
            Self::F32 => "mul_mat_id_f32",
        }
    }

    fn mul_mat_deq_kernel(self) -> Option<&'static str> {
        Some(match self {
            Self::Q3K => "mul_mat_deq_q3k",
            Self::Iq4Xs => "mul_mat_deq_iq4xs",
            Self::Iq4Nl => "mul_mat_deq_iq4nl",
            Self::Iq3S => "mul_mat_deq_iq3s",
            Self::F8E4M3 => "mul_mat_deq_f8_e4m3",
            Self::Bf16 => "mul_mat_deq_bf16",
            _ => return None,
        })
    }

    fn needs_iq3s_grid(self) -> bool {
        matches!(self, Self::Iq3S)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Quant {
    Q4K,
    Q5K,
    Q6K,
    Q80,
}

impl Quant {
    fn of(ty: TensorType) -> Option<Quant> {
        Some(match ty {
            TensorType::Q4K => Quant::Q4K,
            TensorType::Q5K => Quant::Q5K,
            TensorType::Q6K => Quant::Q6K,
            TensorType::Q8_0 => Quant::Q80,
            _ => return None,
        })
    }
    fn rows_kernel(self) -> &'static str {
        match self {
            Quant::Q4K => "get_rows_q4k",
            Quant::Q5K => "get_rows_q5k",
            Quant::Q6K => "get_rows_q6k",
            Quant::Q80 => "get_rows_q80",
        }
    }
    fn gemm_kernel(self) -> &'static str {
        match self {
            Quant::Q4K => "gemm_q4k",
            Quant::Q5K => "gemm_q5k",
            Quant::Q6K => "gemm_q6k",
            Quant::Q80 => "gemm_q80",
        }
    }
    fn kernel(self) -> &'static str {
        match self {
            Quant::Q4K => "gemv_q4k",
            Quant::Q5K => "gemv_q5k",
            Quant::Q6K => "gemv_q6k",
            Quant::Q80 => "gemv_q80",
        }
    }
}

struct PlannedNode {
    node_id: TensorId,
    sel: Sel,
}

struct Plan {
    nodes: Vec<PlannedNode>,
    bindings: BTreeMap<TensorId, usize>,
    required_size: usize,
    /// Each matmul's int8 activation slot: (node index, words offset,
    /// pairs offset), and the totals. Separate slots let independent
    /// matmuls run without a barrier between them.
    q8_slots: Vec<(usize, u64, u64)>,
    q8_words: u64,
    q8_pairs: u64,
}

impl Plan {
    /// One scratch buffer for every gemv's int8 activations: the words,
    /// then the (d, sum) pairs at a 16-byte boundary.
    fn q8_scratch(&self, device: &vkx::Device) -> Result<Option<(vkx::Buffer, u64, u64)>> {
        if self.q8_slots.is_empty() {
            return Ok(None);
        }
        let buffer = device.buffer(self.q8_words + self.q8_pairs + 16, vkx::BufferKind::Device).map_err(vk)?;
        let (xq, xs) = (buffer.address, buffer.address + self.q8_words);
        Ok(Some((buffer, xq, xs)))
    }

    fn q8_slot(&self, index: usize) -> Option<(u64, u64)> {
        self.q8_slots.iter().find(|s| s.0 == index).map(|s| (s.1, s.2))
    }
}

fn unsupported_node(t: &Tensor, why: &str) -> LlamaError {
    LlamaError::unsupported(format!(
        "Vulkan executor cannot run node '{}' ({:?}): {}",
        t.name().unwrap_or("<unnamed>"),
        t.op,
        why
    ))
}

fn select(tensors: &[Tensor], t: &Tensor) -> Result<Sel> {
    if let Some(sel) = select_vision(tensors, t)? {
        return Ok(sel);
    }
    let src = |i: usize| -> Result<&Tensor> {
        t.src[i].and_then(|id| tensors.get(id)).ok_or_else(|| unsupported_node(t, &format!("missing src{i}")))
    };
    Ok(match t.op {
        Op::None | Op::View | Op::Reshape | Op::Permute | Op::Transpose => Sel::Skip,
        Op::Cont | Op::Cpy | Op::Dup => {
            if src(0)?.desc.ty != t.desc.ty || t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "copy that is not f32 -> f32"));
            }
            Sel::Copy
        }
        Op::Concat => {
            if t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 concat"));
            }
            Sel::Concat
        }
        Op::GetRows => {
            let s = src(0)?;
            let rows = src(1)?;
            if rows.desc.ty != TensorType::I32 {
                return Err(unsupported_node(t, "non-i32 row indices"));
            }
            match s.desc.ty {
                TensorType::F32 => {
                    if s.ne[2] > 1
                        || s.ne[3] > 1
                        || rows.ne[1] > 1
                        || rows.ne[2] > 1
                        || !rows.is_contiguous()
                        || !t.is_contiguous()
                    {
                        if s.nb[0] != 4
                            || t.nb[0] != 4
                            || t.desc.ty != TensorType::F32
                            || rows.ne[3] != 1
                            || [
                                s.nb[1], s.nb[2], s.nb[3], rows.nb[0], rows.nb[1], rows.nb[2],
                                t.nb[1], t.nb[2], t.nb[3],
                            ]
                            .iter()
                            .any(|&b| b % 4 != 0)
                        {
                            return Err(unsupported_node(t, "strided 4D f32 get_rows layout"));
                        }
                        Sel::GetRowsF32_4d
                    } else {
                        Sel::GetRowsF32
                    }
                }
                ty => match Quant::of(ty) {
                    Some(q) => Sel::GetRowsQ(q),
                    None => return Err(unsupported_node(t, &format!("get_rows from {}", ty.name()))),
                },
            }
        }
        Op::SetRows => {
            if src(1)?.desc.ty != TensorType::I32 || src(0)?.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "set_rows needs f32 rows and i32 indices"));
            }
            if t.ne[2] != 1 || t.ne[3] != 1 {
                return Err(unsupported_node(t, "batched set_rows"));
            }
            match t.desc.ty {
                TensorType::F16 => Sel::SetRows { f16: true },
                TensorType::F32 => Sel::SetRows { f16: false },
                other => return Err(unsupported_node(t, &format!("set_rows into {}", other.name()))),
            }
        }
        Op::RmsNorm => Sel::Norm { l2: false },
        Op::L2Norm => Sel::Norm { l2: true },
        Op::Rope => {
            let mode = t.op_param_i32(2);
            if t.src[2].is_some() {
                return Err(unsupported_node(t, "rope freq_factors"));
            }
            if mode != GGML_ROPE_TYPE_IMROPE && (mode & GGML_ROPE_TYPE_MROPE) == 0 {
                return Err(unsupported_node(t, &format!("rope mode {mode}")));
            }
            Sel::RopeMulti
        }
        Op::Unary => {
            let op = t.op_param_i32(0);
            if !(0..=15).contains(&op) {
                return Err(unsupported_node(t, &format!("unary op {op}")));
            }
            if !src(0)?.is_contiguous() || !t.is_contiguous() {
                return Err(unsupported_node(t, "strided unary"));
            }
            Sel::Unary(op as u32)
        }
        Op::Glu => {
            if t.src[1].is_none() {
                return Err(unsupported_node(t, "fused-split glu"));
            }
            let op = t.op_param_i32(0);
            let s0 = src(0)?;
            let s1 = src(1)?;
            if s0.desc.ty != TensorType::F32
                || s1.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::F32
            {
                return Err(unsupported_node(t, "non-f32 glu"));
            }
            if s0.is_contiguous() && s1.is_contiguous() && t.is_contiguous() {
                Sel::Glu(op as u32)
            } else if matches!(op, 0 | 1 | 2 | 4 | 5)
                && s0.ne == t.ne
                && s1.ne == t.ne
                && s0.nb.iter().chain(s1.nb.iter()).chain(t.nb.iter()).all(|&b| b % 4 == 0)
            {
                Sel::GluStrided(op as u32)
            } else {
                return Err(unsupported_node(t, "strided glu"));
            }
        }
        Op::SumRows => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::F32
                || t.ne[0] != 1
                || s.ne[1..] != t.ne[1..]
                || s.nb.iter().chain(t.nb[1..].iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "sum_rows requires f32 input/output with ne0=1"));
            }
            Sel::SumRows
        }
        Op::Clamp => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::F32
                || s.ne != t.ne
                || s.nb.iter().chain(t.nb.iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "clamp requires matching f32 tensors"));
            }
            Sel::Clamp
        }
        Op::Scale => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::F32
                || s.ne != t.ne
                || t.op_param_f32(2) != 0.0
                || s.nb.iter().chain(t.nb.iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "scale requires matching f32 tensors without bias"));
            }
            Sel::Scale
        }
        Op::Repeat => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::F32
                || (0..4).any(|d| s.ne[d] <= 0 || t.ne[d] < 0 || t.ne[d] % s.ne[d] != 0)
                || s.nb.iter().chain(t.nb.iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "repeat requires f32 tensors with integer tiling"));
            }
            Sel::Repeat
        }
        Op::Argsort => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::I32
                || s.ne != t.ne
                || s.ne[0] <= 0
                || s.ne[0] > 2048
                || s.nb[0] != 4
                || t.nb[0] != 4
                || s.nb[1..].iter().chain(t.nb[1..].iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "argsort requires f32 -> i32 with ne0 <= 2048"));
            }
            let order = t.op_param_i32(0);
            let desc = if order == SortOrder::Asc as i32 {
                false
            } else if order == SortOrder::Desc as i32 {
                true
            } else {
                return Err(unsupported_node(t, &format!("unknown argsort order {order}")));
            };
            Sel::Argsort { desc }
        }
        Op::TopK => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::I32
                || t.ne[0] <= 0
                || t.ne[0] > s.ne[0]
                || t.ne[0] > 64
                || t.ne[1..] != s.ne[1..]
                || s.nb[0] != 4
                || t.nb[0] != 4
                || s.nb[1..].iter().chain(t.nb[1..].iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "top_k requires f32 -> i32 with 1 <= k <= 64"));
            }
            Sel::TopK
        }
        Op::MulMatId => {
            let a = src(0)?;
            let b = src(1)?;
            let ids = src(2)?;
            let kind = MoeVkKind::of_mul_mat_id(a).ok_or_else(|| {
                unsupported_node(t, &format!("mul_mat_id with {} weights", a.desc.ty.name()))
            })?;
            if b.desc.ty != TensorType::F32
                || ids.desc.ty != TensorType::I32
                || t.desc.ty != TensorType::F32
                || a.ne[3] != 1
                || b.ne[3] != 1
                || ids.ne[2] != 1
                || ids.ne[3] != 1
                || t.ne[3] != 1
            {
                return Err(unsupported_node(t, "mul_mat_id requires 3D f32 activations/dst and 2D i32 ids"));
            }
            let k = a.ne[0];
            let n = a.ne[1];
            let n_experts = a.ne[2];
            let ne11 = b.ne[1];
            let m = b.ne[2];
            let top_k = ids.ne[0];
            if k <= 0
                || n <= 0
                || n_experts <= 0
                || ne11 <= 0
                || m <= 0
                || top_k <= 0
                || b.ne[0] != k
                || ids.ne[1] != m
                || t.ne[0] != n
                || t.ne[1] != top_k
                || t.ne[2] != m
                || top_k % ne11 != 0
                || (k as usize) % kind.blk_elems() != 0
                || b.nb[0] != 4
                || b.nb[1] % 4 != 0
                || b.nb[2] % 4 != 0
                || ids.nb[0] != 4
                || ids.nb[1] % 4 != 0
                || t.nb[0] != 4
                || t.nb[1] % 4 != 0
                || t.nb[2] % 4 != 0
            {
                return Err(unsupported_node(t, "mul_mat_id shape or stride mismatch"));
            }
            let w_row = kernel_row_bytes(a.desc.ty, k)?;
            let w_exp = if repack_kind(a) == Some(Quant::Q6K) {
                if a.nb[1] == 0 || a.nb[2] % a.nb[1] != 0 {
                    return Err(unsupported_node(t, "mul_mat_id repacked q6_k expert stride"));
                }
                (a.nb[2] / a.nb[1]) * w_row
            } else {
                a.nb[2]
            };
            if (matches!(kind, MoeVkKind::F32) && (a.nb[1] % 4 != 0 || a.nb[2] % 4 != 0))
                || u32::try_from(w_row).is_err()
                || u32::try_from(w_exp).is_err()
                || w_exp.checked_mul(n_experts as usize).is_none_or(|b| u32::try_from(b).is_err())
            {
                return Err(unsupported_node(t, "mul_mat_id weight tensor exceeds u32 byte offset"));
            }
            Sel::MulMatId(kind)
        }
        Op::Add | Op::Sub | Op::Mul | Op::Div => {
            if t.desc.ty != TensorType::F32 || src(0)?.desc.ty != TensorType::F32 || src(1)?.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 binary op"));
            }
            Sel::Binary(match t.op {
                Op::Add => 0,
                Op::Sub => 1,
                Op::Mul => 2,
                _ => 3,
            })
        }
        Op::MulMat => {
            let a = src(0)?;
            let b = src(1)?;
            if b.desc.ty != TensorType::F32 || b.nb[0] != 4 {
                return Err(unsupported_node(t, "activations must be f32 with a contiguous dim 0"));
            }
            if a.ne[2] != 1 || a.ne[3] != 1 || b.ne[2] != 1 || b.ne[3] != 1 {
                return Err(unsupported_node(t, "batched quantized matmul"));
            }
            if let Some(q) = Quant::of(a.desc.ty) {
                if a.ne[0] % 256 != 0 {
                    return Err(unsupported_node(t, "K not a multiple of 256"));
                }
                Sel::Gemv(q)
            } else if let Some(kind) = MoeVkKind::of_mul_mat_deq(a.desc.ty) {
                if t.desc.ty != TensorType::F32
                    || t.nb[0] != 4
                    || b.nb[1] % 4 != 0
                    || t.nb[1] % 4 != 0
                    || a.ne[0] != b.ne[0]
                    || (a.ne[0] as usize) % kind.blk_elems() != 0
                    || u32::try_from(a.nb[1]).is_err()
                    || a.nb[1].checked_mul(a.ne[1] as usize).is_none_or(|n| u32::try_from(n).is_err())
                {
                    return Err(unsupported_node(t, "dequant matmul shape or stride mismatch"));
                }
                Sel::MulMatDeq(kind)
            } else {
                return Err(unsupported_node(t, &format!("matmul with {} weights", a.desc.ty.name())));
            }
        }
        Op::SsmConv => Sel::SsmConv,
        Op::GatedDeltaNet => {
            let v = src(2)?;
            let sv = v.ne[0];
            if sv % 32 != 0 || sv > 256 {
                return Err(unsupported_node(t, &format!("gated_delta_net value dim {sv}")));
            }
            Sel::GatedDeltaNet
        }
        Op::FlashAttnExt => {
            let q = src(0)?;
            let k = src(1)?;
            let v = src(2)?;
            if t.src[4].is_some() || t.op_param_f32(1) != 0.0 || t.op_param_f32(2) != 0.0 {
                return Err(unsupported_node(t, "flash attention sinks/max_bias/softcap"));
            }
            let mask = src(3)?;
            if q.desc.ty != TensorType::F32 || k.desc.ty != TensorType::F16 || v.desc.ty != TensorType::F16 || mask.desc.ty != TensorType::F16 {
                return Err(unsupported_node(t, "attention needs f32 Q, f16 K/V and an f16 mask"));
            }
            if q.ne[0] > 256 || v.ne[0] > 256 || q.ne[3] != 1 {
                return Err(unsupported_node(t, "attention head dim over 256 or multi-stream"));
            }
            if q.ne[2] % k.ne[2] != 0 {
                return Err(unsupported_node(t, "non-integer GQA ratio"));
            }
            Sel::Attn
        }
        other => return Err(unsupported_node(t, &format!("op {other:?} has no Vulkan kernel"))),
    })
}

/// The next node after `i` that runs a kernel.
fn next_compute(nodes: &[PlannedNode], i: usize) -> Option<usize> {
    (i + 1..nodes.len()).find(|&j| nodes[j].sel != Sel::Skip)
}

/// Whether any node other than `except` reads `id` (or it is a graph output).
fn used_elsewhere(tensors: &[Tensor], graph_nodes: &[TensorId], pinned: &[TensorId], id: TensorId, except: TensorId) -> bool {
    !only_read_by(tensors, graph_nodes, pinned, id, &[except])
}

fn metadata_only(t: &Tensor) -> bool {
    matches!(t.op, Op::None | Op::View | Op::Reshape | Op::Permute | Op::Transpose)
}

/// Include nested views and distinct resident tensor descriptors of the same
/// storage. An uncertain alias prevents a fusion.
fn tensor_overlaps(tensors: &[Tensor], a: TensorId, b: TensorId) -> bool {
    let (Ok((ar, ao)), Ok((br, bo))) = (resolve_root(tensors, a), resolve_root(tensors, b)) else {
        return true;
    };
    let (a0, b0) = if ar == br {
        (ao, bo)
    } else if let (Some(ap), Some(bp)) = (tensors[ar].data_offset, tensors[br].data_offset) {
        (ap + ao, bp + bo)
    } else {
        return false;
    };
    a0 < b0 + tensors[b].nbytes() && b0 < a0 + tensors[a].nbytes()
}

fn only_read_by(tensors: &[Tensor], graph: &[TensorId], pinned: &[TensorId], id: TensorId, allowed: &[TensorId]) -> bool {
    !pinned.iter().any(|&p| tensor_overlaps(tensors, id, p))
        && graph.iter().all(|&n| {
            allowed.contains(&n) || metadata_only(&tensors[n])
                || !tensors[n].src.iter().flatten().any(|&s| tensor_overlaps(tensors, id, s))
        })
}

fn fused_mul_parts(tensors: &[Tensor], t: &Tensor) -> Result<(TensorId, TensorId)> {
    let (Some(s0), Some(s1)) = (t.src[0], t.src[1]) else {
        return Err(LlamaError::format("fused Mul without operands"));
    };
    if matches!(tensors[s0].op, Op::RmsNorm | Op::Unary) {
        Ok((s0, s1))
    } else if matches!(tensors[s1].op, Op::RmsNorm | Op::Unary) {
        Ok((s1, s0))
    } else {
        Err(LlamaError::format("fused Mul without its norm/activation"))
    }
}

/// Actual kernel accesses, shared by liveness and hazard tracking. Eliminated
/// intermediates are not read; fused cache updates are writes to resident state.
fn node_accesses(tensors: &[Tensor], node: &PlannedNode) -> Result<(Vec<TensorId>, Vec<TensorId>)> {
    let t = &tensors[node.node_id];
    let mut reads: Vec<_> = t.src.iter().flatten().copied().collect();
    let mut writes = vec![node.node_id];
    match node.sel {
        Sel::Skip => return Ok((Vec::new(), Vec::new())),
        Sel::NormMul | Sel::UnaryMul(_) => {
            let (first, other) = fused_mul_parts(tensors, t)?;
            reads = vec![tensors[first].src[0].unwrap(), other];
        }
        Sel::AddUnary { add, gate, .. } => {
            reads = tensors[add].src.iter().flatten().copied().collect();
            reads.extend(gate);
        }
        Sel::SsmConvSilu { conv } => reads = tensors[conv].src.iter().flatten().copied().collect(),
        Sel::ConvState { get, set } => {
            reads = vec![tensors[get].src[0].unwrap(), tensors[get].src[1].unwrap(), t.src[1].unwrap()];
            writes.push(set);
        }
        Sel::GatedDeltaState { get, set } => {
            reads = t.src[..5].iter().flatten().copied().collect();
            reads.extend([tensors[get].src[0].unwrap(), tensors[get].src[1].unwrap()]);
            writes.push(set);
        }
        _ => {}
    }
    Ok((reads, writes))
}

/// Fewer, larger dispatches: RmsNorm + Mul(weight) and Unary + Mul(gate)
/// become one kernel each when the first result feeds only the second.
fn fuse_nodes(tensors: &[Tensor], graph_nodes: &[TensorId], pinned: &[TensorId], nodes: &mut [PlannedNode]) {
    let mut i = 0;
    while i < nodes.len() {
        let first = nodes[i].sel;
        let fusable = matches!(first, Sel::Norm { l2: false } | Sel::Unary(7) | Sel::Unary(10) | Sel::Unary(15));
        let Some(j) = next_compute(nodes, i).filter(|_| fusable) else {
            i += 1;
            continue;
        };
        if nodes[j].sel != Sel::Binary(2) {
            i += 1;
            continue;
        }
        let a_id = nodes[i].node_id;
        let mul = &tensors[nodes[j].node_id];
        let (Some(s0), Some(s1)) = (mul.src[0], mul.src[1]) else {
            i += 1;
            continue;
        };
        let other = if s0 == a_id { s1 } else if s1 == a_id { s0 } else {
            i += 1;
            continue;
        };
        let a = &tensors[a_id];
        let o = &tensors[other];
        let x = &tensors[a.src[0].unwrap()];
        let ok = match first {
            // The weight is one row broadcast over every row.
            Sel::Norm { .. } => o.ne[0] == a.ne[0] && o.ne[1] == 1 && o.ne[2] == 1 && o.ne[3] == 1 && o.nb[0] == 4 && a.nb[0] == 4 && x.nb[0] == 4,
            // The gate has the same shape, everything contiguous.
            _ => o.ne == a.ne && o.is_contiguous() && a.is_contiguous() && x.is_contiguous() && mul.is_contiguous(),
        };
        if !ok || tensor_overlaps(tensors, a_id, other)
            || fused_mul_parts(tensors, mul).ok() != Some((a_id, other))
            || used_elsewhere(tensors, graph_nodes, pinned, a_id, nodes[j].node_id)
        {
            i += 1;
            continue;
        }
        nodes[i].sel = Sel::Skip;
        nodes[j].sel = match first {
            Sel::Unary(op) => Sel::UnaryMul(op),
            _ => Sel::NormMul,
        };
        i = j + 1;
    }
}

/// Dependent pairs only: independent q/k norms already share a barrier-free
/// interval, so combining those would not remove a memory barrier.
fn fuse_small_ops(tensors: &[Tensor], graph: &[TensorId], pinned: &[TensorId], nodes: &mut [PlannedNode]) -> Result<()> {
    for i in 0..nodes.len() {
        let Some(j) = next_compute(nodes, i) else { continue };
        let id = nodes[i].node_id;
        let out = nodes[j].node_id;
        let a = &tensors[id];
        let b = &tensors[out];
        if nodes[i].sel == Sel::SsmConv && nodes[j].sel == Sel::Unary(10)
            && b.src[0] == Some(id) && a.ne == b.ne && a.desc.ty == TensorType::F32
            && b.desc.ty == TensorType::F32 && a.is_contiguous() && b.is_contiguous()
            && only_read_by(tensors, graph, pinned, id, &[out])
        {
            nodes[i].sel = Sel::Skip;
            nodes[j].sel = Sel::SsmConvSilu { conv: id };
        } else if nodes[i].sel == Sel::Binary(0) {
            let (unary, op, gate) = match nodes[j].sel {
                Sel::Unary(op) => (out, op, None),
                Sel::UnaryMul(op) => {
                    let (unary, gate) = fused_mul_parts(tensors, b)?;
                    (unary, op, Some(gate))
                }
                _ => continue,
            };
            // Broadcast the bias along contiguous rows; keep the same f32
            // add, activation and multiply order as the separate kernels.
            let (Some(x), Some(bias)) = (a.src[0], a.src[1]) else { continue };
            let bias = &tensors[bias];
            if tensors[unary].src[0] != Some(id) || !a.is_contiguous()
                || !tensors[x].is_contiguous() || !b.is_contiguous()
                || a.ne != b.ne || tensors[x].ne != a.ne
                || bias.ne != [a.ne[0], 1, 1, 1] || !bias.is_contiguous()
                || !only_read_by(tensors, graph, pinned, id, &[unary])
            {
                continue;
            }
            nodes[i].sel = Sel::Skip;
            nodes[j].sel = Sel::AddUnary { add: id, op, gate };
        }
    }
    // Prefill broadcasts its gate across token rows. The existing UnaryMul
    // rule covers equal shapes; finish the add/activation chain for this
    // row-broadcast case too.
    for i in 0..nodes.len() {
        let Sel::AddUnary { add, op, gate: None } = nodes[i].sel else { continue };
        let Some(j) = next_compute(nodes, i) else { continue };
        if nodes[j].sel != Sel::Binary(2) { continue }
        let id = nodes[i].node_id;
        let out = nodes[j].node_id;
        let t = &tensors[out];
        let (Some(a), Some(b)) = (t.src[0], t.src[1]) else { continue };
        let gate = if a == id { b } else if b == id { a } else { continue };
        let g = &tensors[gate];
        if t.ne == tensors[id].ne && t.is_contiguous() && g.is_contiguous()
            && (g.ne == t.ne || g.ne == [t.ne[0], 1, 1, 1])
            && !tensor_overlaps(tensors, id, gate)
            && only_read_by(tensors, graph, pinned, id, &[out])
        {
            nodes[i].sel = Sel::Skip;
            nodes[j].sel = Sel::AddUnary { add, op, gate: Some(gate) };
        }
    }
    Ok(())
}

/// A persistent f32 cache and a single input row selector, unchanged between
/// gather and scatter. The selector's VALUE stays on device and may change on
/// replay; no assumption that the active row is zero is made here.
fn cache_round_trip(ctx: &Context, graph: &[TensorId], get: TensorId, set: TensorId) -> bool {
    let tensors = ctx.tensors();
    let g = &tensors[get];
    let s = &tensors[set];
    let (Some(cache), Some(rows), Some(dst), Some(write_rows)) = (g.src[0], g.src[1], s.src[2], s.src[1]) else {
        return false;
    };
    let c = &tensors[cache];
    let r = &tensors[rows];
    let Ok((root, _)) = resolve_root(tensors, cache) else { return false };
    let Ok((row_root, _)) = resolve_root(tensors, rows) else { return false };
    g.op == Op::GetRows && s.op == Op::SetRows && rows == write_rows
        && resolve_root(tensors, cache).ok() == resolve_root(tensors, dst).ok()
        && resolve_root(tensors, cache).ok() == resolve_root(tensors, set).ok()
        && c.ne == s.ne && c.nb == s.nb && c.ne[2..] == [1, 1]
        && c.desc.ty == TensorType::F32 && c.nb[0] == 4 && c.nb[1] >= c.ne[0] as usize * 4
        && c.nb[1] % 4 == 0 && c.nbytes() / 4 <= u32::MAX as usize
        && tensors[root].op == Op::None
        && tensors[root].data_offset.is_some_and(|offset| offset >= ctx.ro_split())
        && r.desc.ty == TensorType::I32 && r.ne == [1, 1, 1, 1] && r.is_contiguous()
        && tensors[row_root].op == Op::None
        && g.ne == [c.ne[0], 1, 1, 1] && g.is_contiguous() && g.view_src.is_none()
        && only_read_by(tensors, graph, &[], cache, &[get, set])
        && graph.iter().all(|&n| n == set || metadata_only(&tensors[n]) || !tensor_overlaps(tensors, cache, n))
        && graph.iter().all(|&n| metadata_only(&tensors[n]) || !tensor_overlaps(tensors, rows, n))
}

fn fuse_state_ops(ctx: &Context, graph: &[TensorId], pinned: &[TensorId], nodes: &mut [PlannedNode]) -> Result<()> {
    let tensors = ctx.tensors();
    for i in 0..nodes.len() {
        let id = nodes[i].node_id;
        let t = &tensors[id];
        if nodes[i].sel == Sel::GatedDeltaNet && t.op_param_i32(0) == 0 {
            let state = &tensors[t.src[5].unwrap()];
            let (get, offset) = resolve_root(tensors, state.id)?;
            let v = &tensors[t.src[2].unwrap()];
            let width = v.ne[0] * v.ne[0] * v.ne[1];
            let output_bytes = (v.ne[0] * v.ne[1] * v.ne[2]) as usize * 4;
            let Some(gi) = (0..i).find(|&j| nodes[j].node_id == get && nodes[j].sel == Sel::GetRowsF32) else { continue };
            if offset != 0 || v.ne[3] != 1 || v.ne[2] < 1 || !state.is_contiguous()
                || state.ne != [v.ne[0], v.ne[0], v.ne[1], 1]
                || tensors[get].ne != [width, 1, 1, 1] || !t.is_contiguous()
                || t.nbytes() != output_bytes + width as usize * 4
                || !only_read_by(tensors, graph, pinned, get, &[id])
            {
                continue;
            }
            for j in i + 1..nodes.len() {
                if nodes[j].sel != (Sel::SetRows { f16: false }) { continue }
                let set = nodes[j].node_id;
                let source = tensors[set].src[0].unwrap();
                let s = &tensors[source];
                if resolve_root(tensors, source)? != (id, output_bytes)
                    || s.ne != [width, 1, 1, 1] || !s.is_contiguous()
                    || !only_read_by(tensors, graph, pinned, source, &[set])
                    || !cache_round_trip(ctx, graph, get, set)
                {
                    continue;
                }
                nodes[gi].sel = Sel::Skip;
                nodes[j].sel = Sel::Skip;
                nodes[i].sel = Sel::GatedDeltaState { get, set };
                break;
            }
        } else if nodes[i].sel == Sel::Concat {
            let a = &tensors[t.src[0].unwrap()];
            let b = &tensors[t.src[1].unwrap()];
            let (get, offset) = resolve_root(tensors, a.id)?;
            let Some(gi) = (0..i).find(|&j| nodes[j].node_id == get && nodes[j].sel == Sel::GetRowsF32) else { continue };
            let width = a.ne[0] * a.ne[1];
            if offset != 0 || a.ne[2..] != [1, 1] || a.ne[0] < 1 || b.ne[0] < 1
                || b.ne[1..] != a.ne[1..] || t.ne != [a.ne[0] + b.ne[0], a.ne[1], 1, 1]
                || tensors[get].ne != [width, 1, 1, 1] || !a.is_contiguous() || !t.is_contiguous()
                || t.nelements() > u32::MAX as i64 || b.nbytes() / 4 > u32::MAX as usize
                || b.desc.ty != TensorType::F32 || b.nb.iter().any(|nb| nb % 4 != 0)
                || !only_read_by(tensors, graph, pinned, get, &[id])
            {
                continue;
            }
            for ci in i + 1..nodes.len() {
                if nodes[ci].sel != Sel::Copy { continue }
                let copy = nodes[ci].node_id;
                let c = &tensors[copy];
                let source = c.src[0].unwrap();
                let window = &tensors[source];
                if c.op != Op::Cont || c.ne != [width, 1, 1, 1] || !c.is_contiguous()
                    || resolve_root(tensors, source)? != (id, b.ne[0] as usize * 4)
                    || window.ne != a.ne || window.nb[..3] != t.nb[..3]
                {
                    continue;
                }
                let si = (ci + 1..nodes.len()).find(|&j| {
                    let set = nodes[j].node_id;
                    nodes[j].sel == (Sel::SetRows { f16: false }) && tensors[set].src[0] == Some(copy)
                        && only_read_by(tensors, graph, pinned, copy, &[set])
                        && cache_round_trip(ctx, graph, get, set)
                });
                if let Some(si) = si {
                    let set = nodes[si].node_id;
                    nodes[gi].sel = Sel::Skip;
                    nodes[ci].sel = Sel::Skip;
                    nodes[si].sel = Sel::Skip;
                    nodes[i].sel = Sel::ConvState { get, set };
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Additive float/vision surface. Existing text graph selections stay in
/// `select`; in particular masked f16 attention keeps its existing kernel.
fn select_vision(tensors: &[Tensor], t: &Tensor) -> Result<Option<Sel>> {
    let src = |i: usize| -> Result<&Tensor> {
        t.src[i].and_then(|id| tensors.get(id)).ok_or_else(|| unsupported_node(t, &format!("missing src{i}")))
    };
    let f32_output = || -> Result<()> {
        if t.desc.ty != TensorType::F32 || !t.is_contiguous() {
            return Err(unsupported_node(t, "vision output must be contiguous f32"));
        }
        Ok(())
    };
    let selected = match t.op {
        Op::MulMat if matches!(src(0)?.desc.ty, TensorType::F32 | TensorType::F16) => {
            let a = src(0)?;
            let b = src(1)?;
            f32_output()?;
            if b.desc.ty != TensorType::F32 || a.ne[0] != b.ne[0]
                || a.ne.iter().chain(b.ne.iter()).any(|&d| d <= 0)
                || b.ne[2] % a.ne[2] != 0 || b.ne[3] % a.ne[3] != 0
            {
                return Err(unsupported_node(t, "float GEMM needs f32 activations and integer batch broadcast"));
            }
            Sel::FloatGemm { f16: a.desc.ty == TensorType::F16 }
        }
        Op::Norm => {
            f32_output()?;
            if src(0)?.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "LayerNorm needs f32 input"));
            }
            Sel::LayerNorm
        }
        Op::SoftMax => {
            f32_output()?;
            let x = src(0)?;
            if x.desc.ty != TensorType::F32 || x.nb[0] != 4
                || t.op_param_f32(1) != 0.0 || t.src[2].is_some()
            {
                return Err(unsupported_node(t, "softmax needs f32 rows without bias or sinks"));
            }
            if t.src[1].is_some() {
                let mask = src(1)?;
                if mask.desc.ty != TensorType::F32 || mask.nb[0] != 4 || mask.ne[0] != x.ne[0]
                    || mask.ne[1] <= 0 || mask.ne[2] != 1 || mask.ne[3] != 1
                {
                    return Err(unsupported_node(t, "softmax mask must be a broadcast f32 matrix"));
                }
            }
            Sel::Softmax
        }
        Op::Rope if t.op_param_i32(2) == crate::GGML_ROPE_TYPE_VISION => {
            f32_output()?;
            let x = src(0)?;
            let pos = src(1)?;
            let nd = t.op_param_i32(1);
            if x.desc.ty != TensorType::F32 || pos.desc.ty != TensorType::I32 || !pos.is_contiguous()
                || pos.ne.iter().product::<i64>() < 2 * x.ne[2]
                || t.src[2].is_some() || x.ne[0] % 2 != 0 || nd <= 0 || 2 * nd as i64 > x.ne[0]
                || t.op_param_i32(11) < 0 || t.op_param_i32(12) < 0
                || t.op_param_i32(11) + t.op_param_i32(12) <= 0
            {
                return Err(unsupported_node(t, "invalid f32 vision RoPE shape/sections/positions"));
            }
            Sel::RopeVision
        }
        Op::Upscale => {
            f32_output()?;
            let flags = t.op_param_i32(0);
            if src(0)?.desc.ty != TensorType::F32 || flags & 0xff != crate::ScaleMode::Bilinear as i32 {
                return Err(unsupported_node(t, "upscale needs f32 bilinear interpolation"));
            }
            Sel::UpscaleBilinear { aa: flags & crate::core::GGML_SCALE_FLAG_ANTIALIAS != 0 }
        }
        Op::FlashAttnExt if t.src[3].is_none() && src(1)?.desc.ty == TensorType::F32 => {
            f32_output()?;
            let q = src(0)?;
            let k = src(1)?;
            let v = src(2)?;
            if [q, k, v].iter().any(|x| x.desc.ty != TensorType::F32 || x.nb[0] != 4 || x.ne.iter().any(|&d| d <= 0))
                || q.ne[0] != k.ne[0] || k.ne[1] != v.ne[1] || k.ne[2] != v.ne[2]
                || q.ne[2] % k.ne[2] != 0 || q.ne[3] != k.ne[3] || q.ne[3] != v.ne[3]
                || t.src[4].is_some() || t.op_param_f32(1) != 0.0 || t.op_param_f32(2) != 0.0
            {
                return Err(unsupported_node(t, "maskless attention needs f32 Q/K/V with matching heads and batches, no bias/sinks/softcap"));
            }
            Sel::VisionAttn
        }
        _ => return Ok(None),
    };
    Ok(Some(selected))
}

fn resolve_root(tensors: &[Tensor], id: TensorId) -> Result<(TensorId, usize)> {
    let mut current = id;
    let mut extra = 0usize;
    loop {
        let t = tensors.get(current).ok_or_else(|| LlamaError::format(format!("invalid tensor id {current}")))?;
        if let Some(src) = t.view_src {
            extra += t.view_offs;
            current = src;
        } else {
            return Ok((current, extra));
        }
    }
}

fn align_up(v: usize) -> usize {
    (v + 255) & !255
}

fn plan_graph(ctx: &Context, decode: &HybridDecodeGraph) -> Result<Plan> {
    let mut pinned = vec![decode.result_logits, decode.result_hidden];
    pinned.extend(decode.moe_selected_experts.iter().map(|s| s.selected_experts));
    pinned.extend(decode.state_updates.iter().copied());
    plan_raw_graph(ctx, &decode.graph, &pinned)
}

/// Kernel selection (fails closed first), then storage: node outputs get
/// best-fit reuse of blocks whose last reader is done, leaf inputs are
/// allocated up front, resident tensors keep their logical offsets.
fn plan_raw_graph(ctx: &Context, graph: &crate::Graph, pinned: &[TensorId]) -> Result<Plan> {
    plan_raw_graph_with_reads(ctx, graph, pinned, &BTreeMap::new())
}

fn plan_raw_graph_with_reads(
    ctx: &Context,
    graph: &crate::Graph,
    pinned: &[TensorId],
    extra_reads: &BTreeMap<TensorId, Vec<TensorId>>,
) -> Result<Plan> {
    let tensors = ctx.tensors();
    let mut nodes = Vec::with_capacity(graph.nodes.len());
    for &node_id in &graph.nodes {
        let t = tensors.get(node_id).ok_or_else(|| LlamaError::format(format!("invalid graph node {node_id}")))?;
        nodes.push(PlannedNode { node_id, sel: select(tensors, t)? });
    }
    fuse_nodes(tensors, &graph.nodes, pinned, &mut nodes);
    fuse_state_ops(ctx, &graph.nodes, pinned, &mut nodes)?;
    fuse_small_ops(tensors, &graph.nodes, pinned, &mut nodes)?;
    let mut needed: Vec<TensorId> = graph.nodes.clone();
    needed.extend(graph.leafs.iter().copied());
    needed.sort_unstable();
    needed.dedup();
    let mut last_use: BTreeMap<TensorId, usize> = BTreeMap::new();
    let mut def: BTreeMap<TensorId, usize> = BTreeMap::new();
    for (index, node) in nodes.iter().enumerate() {
        // Use the combined dispatch's inputs and outputs. Eliminated
        // intermediates need neither storage nor a lifetime; retaining them
        // would introduce false reuse hazards between the remaining kernels.
        let (reads, writes) = node_accesses(tensors, node)?;
        for read in reads.into_iter().chain(extra_reads.get(&node.node_id).into_iter().flatten().copied()) {
            let (root, _) = resolve_root(tensors, read)?;
            last_use.insert(root, index);
        }
        for write in writes {
            let (root, _) = resolve_root(tensors, write)?;
            def.entry(root).or_insert(index);
            last_use.insert(root, index);
        }
    }
    let end = graph.nodes.len();
    for &pin in pinned {
        let (root, _) = resolve_root(tensors, pin)?;
        last_use.insert(root, end);
    }
    let base = align_up(ctx.used_mem());
    let mut cursor = base;
    let mut max_end = ctx.used_mem();
    let mut free: Vec<(usize, usize)> = Vec::new();
    let mut planned: BTreeMap<TensorId, usize> = BTreeMap::new();
    let allocate = |root: TensorId, size: usize, free: &mut Vec<(usize, usize)>, cursor: &mut usize, max_end: &mut usize, planned: &mut BTreeMap<TensorId, usize>| {
        let size = align_up(size);
        let mut best: Option<usize> = None;
        for (index, &(_, free_size)) in free.iter().enumerate() {
            if free_size >= size && best.map_or(true, |b| free[b].1 > free_size) {
                best = Some(index);
            }
        }
        let offset = if let Some(index) = best {
            let (offset, free_size) = free.remove(index);
            if free_size > size {
                free.push((offset + size, free_size - size));
            }
            offset
        } else {
            let offset = *cursor;
            *cursor += size;
            offset
        };
        *max_end = (*max_end).max(offset + size);
        planned.insert(root, offset);
    };
    for &leaf_id in &graph.leafs {
        let (root, _) = resolve_root(tensors, leaf_id)?;
        let root_t = &tensors[root];
        if root_t.data_offset.is_none() && !planned.contains_key(&root) {
            allocate(root, root_t.nbytes(), &mut free, &mut cursor, &mut max_end, &mut planned);
        }
    }
    let mut expiry: BTreeMap<usize, Vec<TensorId>> = BTreeMap::new();
    for (&root, &use_end) in &last_use {
        expiry.entry(use_end).or_default().push(root);
    }
    for (index, &node_id) in graph.nodes.iter().enumerate() {
        let (out_root, _) = resolve_root(tensors, node_id)?;
        let root_t = &tensors[out_root];
        if root_t.data_offset.is_none() && !planned.contains_key(&out_root) && def.get(&out_root) == Some(&index) {
            allocate(out_root, root_t.nbytes(), &mut free, &mut cursor, &mut max_end, &mut planned);
        }
        if let Some(dead) = expiry.get(&index) {
            for root in dead {
                if let Some(&offset) = planned.get(root) {
                    free.push((offset, align_up(tensors[*root].nbytes())));
                }
            }
        }
    }
    let mut bindings = BTreeMap::new();
    for tensor_id in needed {
        let t = &tensors[tensor_id];
        let (root, view_extra) = resolve_root(tensors, tensor_id)?;
        let root_t = &tensors[root];
        let root_offset = if let Some(offset) = root_t.data_offset {
            offset
        } else if let Some(&offset) = planned.get(&root) {
            offset
        } else if !last_use.contains_key(&root) {
            // Shape-only views of eliminated intermediates have no address.
            continue;
        } else {
            return Err(LlamaError::format(format!("tensor '{}' has no planned storage", t.name().unwrap_or("<unnamed>"))));
        };
        bindings.insert(tensor_id, root_offset + view_extra);
    }
    let mut q8_slots = Vec::new();
    let (mut q8_words, mut q8_pairs) = (0u64, 0u64);
    for (index, node) in nodes.iter().enumerate() {
        if let Sel::Gemv(_) = node.sel {
            let b = &tensors[tensors[node.node_id].src[1].unwrap()];
            let elems = (b.ne[0] * b.ne[1] * b.ne[2] * b.ne[3]) as u64;
            q8_slots.push((index, q8_words, q8_pairs));
            q8_words += elems.next_multiple_of(64);
            q8_pairs += (elems / 32 * 8).next_multiple_of(64);
        }
    }
    Ok(Plan { nodes, bindings, required_size: align_up(max_end), q8_slots, q8_words, q8_pairs })
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

struct ExecView<'a> {
    state: &'a State,
    arena: &'a Arena,
    ctx: &'a Context,
    plan: &'a Plan,
    /// Addresses of the int8 activation scratch (words, block scales) the
    /// gemv nodes quantise into, sized by `Plan::q8_scratch`.
    scratch: Option<(u64, u64)>,
    hazards: RefCell<Hazards>,
    /// Quantised activations still valid: (x address, k, m, column stride,
    /// words address, pairs address); a later matmul on the same x reuses
    /// them.
    q8_live: RefCell<Vec<(u64, u32, u32, u32, u64, u64)>>,
}

/// Device ranges read and written since the last barrier: a node that
/// reads what was written, or writes what was read or written, needs one
/// first; independent nodes run without.
#[derive(Default)]
struct Hazards {
    read: Vec<(u64, u64)>,
    written: Vec<(u64, u64)>,
}

fn overlaps(list: &[(u64, u64)], r: (u64, u64)) -> bool {
    list.iter().any(|&(a, b)| a < r.1 && r.0 < b)
}

impl Hazards {
    fn needs_barrier(&self, reads: &[(u64, u64)], writes: &[(u64, u64)]) -> bool {
        reads.iter().any(|r| overlaps(&self.written, *r))
            || writes.iter().any(|w| overlaps(&self.written, *w) || overlaps(&self.read, *w))
    }
    fn record(&mut self, reads: &[(u64, u64)], writes: &[(u64, u64)]) {
        self.read.extend_from_slice(reads);
        self.written.extend_from_slice(writes);
    }
    fn clear(&mut self) {
        self.read.clear();
        self.written.clear();
    }
}

/// Up to this many activation columns a matmul runs as the gemv; wider
/// (prefill batches) as the tiled matmul. Both on int8 activations.
pub const GEMV_MAX_COLUMNS: u32 = 4;

/// A byte stride in elements of `size` bytes, checked.
fn el(nb: usize, size: usize) -> Result<u32> {
    if nb % size != 0 {
        return Err(LlamaError::format(format!("stride {nb} is not a multiple of {size}")));
    }
    u32::try_from(nb / size).map_err(|_| LlamaError::format("stride exceeds u32"))
}

fn n32(v: i64) -> u32 {
    v as u32
}

/// Workgroups for `n` invocations of `wg`, folded into y past 65535.
fn groups_1d(n: usize, wg: u32) -> (u32, [u32; 3]) {
    let groups = n.div_ceil(wg as usize).max(1);
    let gx = groups.min(65535);
    let gy = groups.div_ceil(gx);
    (gx as u32, [gx as u32, gy as u32, 1])
}

impl ExecView<'_> {
    fn tensor(&self, id: TensorId) -> &Tensor {
        &self.ctx.tensors()[id]
    }

    fn addr(&self, id: TensorId) -> Result<u64> {
        let t = self.tensor(id);
        let offset = *self.plan.bindings.get(&id).ok_or_else(|| LlamaError::format(format!("tensor {id} has no device binding")))?;
        self.arena.address(offset, t.nbytes().max(1))
    }

    fn src_id(&self, t: &Tensor, i: usize) -> Result<TensorId> {
        t.src[i].ok_or_else(|| LlamaError::format(format!("node is missing src{i}")))
    }

    /// The device range a tensor occupies.
    fn range(&self, id: TensorId) -> Result<(u64, u64)> {
        let a = self.addr(id)?;
        Ok((a, a + self.tensor(id).nbytes().max(1) as u64))
    }

    fn dispatch_node(&self, s: &mut vkx::Stream, index: usize) -> Result<()> {
        let PlannedNode { node_id, sel } = self.plan.nodes[index];
        if sel == Sel::Skip {
            return Ok(());
        }
        let t = self.tensor(node_id).clone();
        let (read_ids, write_ids) = node_accesses(self.ctx.tensors(), &self.plan.nodes[index])?;
        let reads = read_ids.into_iter().map(|id| self.range(id)).collect::<Result<Vec<_>>>()?;
        let writes = write_ids.into_iter().map(|id| self.range(id)).collect::<Result<Vec<_>>>()?;
        if self.hazards.borrow().needs_barrier(&reads, &writes) {
            s.barrier();
            self.hazards.borrow_mut().clear();
        }
        self.dispatch_kernels(s, index, node_id, sel, &t)?;
        self.hazards.borrow_mut().record(&reads, &writes);
        // Quantised copies of what this node overwrote are stale.
        self.q8_live.borrow_mut().retain(|e| !overlaps(&writes, (e.0, e.0 + 1)));
        Ok(())
    }

    /// A fused Mul node's first node (the norm or activation) and the other
    /// Mul operand (the weight or gate).
    fn fused_parts(&self, t: &Tensor) -> Result<(TensorId, TensorId)> {
        fused_mul_parts(self.ctx.tensors(), t)
    }

    /// A barrier inside one node's work (its dispatches depend on each
    /// other); it orders everything before it too.
    fn inner_barrier(&self, s: &mut vkx::Stream) {
        s.barrier();
        self.hazards.borrow_mut().clear();
    }

    fn dispatch_kernels(&self, s: &mut vkx::Stream, index: usize, node_id: TensorId, sel: Sel, t: &Tensor) -> Result<()> {
        let t = t.clone();
        match sel {
            Sel::Skip => return Ok(()),
            Sel::FloatGemm { f16 } => self.dispatch_float_gemm(s, node_id, f16)?,
            Sel::LayerNorm => self.dispatch_layer_norm(s, node_id)?,
            Sel::Softmax => self.dispatch_softmax(s, node_id)?,
            Sel::RopeVision => self.dispatch_vision_rope(s, node_id)?,
            Sel::UpscaleBilinear { aa } => self.dispatch_upscale(s, node_id, aa)?,
            Sel::VisionAttn => self.dispatch_vision_attention(s, node_id)?,
            Sel::Copy => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid).clone();
                self.copy_f32(s, self.addr(sid)?, &src.ne, &src.nb, self.addr(node_id)?, &t.ne, &t.nb)?;
            }
            Sel::Concat => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = self.tensor(a_id).clone();
                let b = self.tensor(b_id).clone();
                let axis = (0..4).find(|d| a.ne[*d] + b.ne[*d] == t.ne[*d]).ok_or_else(|| LlamaError::format("concat axis could not be derived"))?;
                let dst = self.addr(node_id)?;
                self.copy_f32(s, self.addr(a_id)?, &a.ne, &a.nb, dst, &a.ne, &t.nb)?;
                self.copy_f32(s, self.addr(b_id)?, &b.ne, &b.nb, dst + (a.ne[axis] as usize * t.nb[axis]) as u64, &b.ne, &t.nb)?;
            }
            Sel::ConvState { get, set } => {
                let gather = self.tensor(get);
                let cache = self.src_id(gather, 0)?;
                let rows = self.src_id(gather, 1)?;
                let a = self.tensor(self.src_id(&t, 0)?);
                let b_id = self.src_id(&t, 1)?;
                let b = self.tensor(b_id);
                let k = self.state.kernel("conv_state")?;
                let args = k.args().buffer("state", self.addr(set)?).buffer("rows", self.addr(rows)?)
                    .buffer("x", self.addr(b_id)?).buffer("dst", self.addr(node_id)?)
                    .u32("prefix", n32(a.ne[0])).u32("channels", n32(a.ne[1])).u32("tokens", n32(b.ne[0]))
                    .u32("state_row", el(self.tensor(cache).nb[1], 4)?)
                    .u32("x_t", el(b.nb[0], 4)?).u32("x_c", el(b.nb[1], 4)?);
                s.dispatch(&args, [n32(a.ne[1]).div_ceil(128), 1, 1]);
            }
            Sel::GetRowsF32 => {
                let sid = self.src_id(&t, 0)?;
                let rid = self.src_id(&t, 1)?;
                let src = self.tensor(sid);
                let rows = self.tensor(rid);
                let nrows = (rows.ne[0] * rows.ne[1] * rows.ne[2]) as u32;
                let k = self.state.kernel("get_rows_f32")?;
                let args = k.args().buffer("src", self.addr(sid)?).buffer("rows", self.addr(rid)?).buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(t.ne[0])).u32("src_row", el(src.nb[1], 4)?).u32("dst_row", el(t.nb[1], 4)?);
                s.dispatch(&args, [n32(t.ne[0]).div_ceil(256), nrows, 1]);
            }
            Sel::GetRowsF32_4d => {
                let sid = self.src_id(&t, 0)?;
                let rid = self.src_id(&t, 1)?;
                let src = self.tensor(sid);
                let rows = self.tensor(rid);
                let k = self.state.kernel("moe_get_rows_f32_4d")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("rows", self.addr(rid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0]))
                    .u32("r_ne1", n32(rows.ne[1]))
                    .u32("s_ne2", n32(src.ne[2]))
                    .u32("s_ne3", n32(src.ne[3]))
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("r_s0", el(rows.nb[0], 4)?)
                    .u32("r_s1", el(rows.nb[1], 4)?)
                    .u32("r_s2", el(rows.nb[2], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(src.ne[0]).div_ceil(256), n32(rows.ne[0]), n32(rows.ne[1] * rows.ne[2])]);
            }
            Sel::GetRowsQ(q) => {
                let sid = self.src_id(&t, 0)?;
                let rid = self.src_id(&t, 1)?;
                let src = self.tensor(sid);
                let rows = self.tensor(rid);
                if src.ne[0] % 256 != 0 {
                    return Err(LlamaError::unsupported("quantized rows not a multiple of 256"));
                }
                let nrows = (rows.ne[0] * rows.ne[1] * rows.ne[2]) as u32;
                let k = self.state.kernel(q.rows_kernel())?;
                let args = k.args().buffer("w", self.addr(sid)?).buffer("rows", self.addr(rid)?).buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(t.ne[0])).u32("w_row", kernel_row_bytes(src.desc.ty, src.ne[0])? as u32).u32("dst_row", el(t.nb[1], 4)?);
                s.dispatch(&args, [n32(t.ne[0]).div_ceil(256), nrows, 1]);
            }
            Sel::SetRows { f16 } => {
                let sid = self.src_id(&t, 0)?;
                let rid = self.src_id(&t, 1)?;
                let src = self.tensor(sid);
                let k = self.state.kernel(if f16 { "set_rows_f16" } else { "set_rows_f32" })?;
                let args = k.args().buffer("src", self.addr(sid)?).buffer("rows", self.addr(rid)?).buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0])).u32("src_row", el(src.nb[1], 4)?).u32("dst_row", el(t.nb[1], if f16 { 2 } else { 4 })?);
                s.dispatch(&args, [n32(src.ne[0]).div_ceil(256), n32(src.ne[1]), 1]);
            }
            Sel::Norm { l2 } => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                if src.nb[0] != 4 || t.nb[0] != 4 {
                    return Err(LlamaError::unsupported("norm over a strided dim 0"));
                }
                let k = self.state.kernel("norm")?;
                let args = k.args().buffer("x", self.addr(sid)?).buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0])).u32("ne1", n32(src.ne[1])).u32("ne2", n32(src.ne[2]))
                    .u32("x_nb1", el(src.nb[1], 4)?).u32("x_nb2", el(src.nb[2], 4)?).u32("x_nb3", el(src.nb[3], 4)?)
                    .u32("d_nb1", el(t.nb[1], 4)?).u32("d_nb2", el(t.nb[2], 4)?).u32("d_nb3", el(t.nb[3], 4)?)
                    .f32("eps", t.op_param_f32(0)).u32("l2", l2 as u32);
                s.dispatch(&args, [n32(src.ne[1] * src.ne[2] * src.ne[3]), 1, 1]);
            }
            Sel::NormMul => {
                let (rms_id, w_id) = self.fused_parts(&t)?;
                let rms = self.tensor(rms_id);
                let x_id = self.src_id(rms, 0)?;
                let src = self.tensor(x_id);
                let k = self.state.kernel("norm")?;
                let args = k.args().buffer("x", self.addr(x_id)?).buffer("dst", self.addr(node_id)?).buffer("w", self.addr(w_id)?)
                    .u32("ne0", n32(src.ne[0])).u32("ne1", n32(src.ne[1])).u32("ne2", n32(src.ne[2]))
                    .u32("x_nb1", el(src.nb[1], 4)?).u32("x_nb2", el(src.nb[2], 4)?).u32("x_nb3", el(src.nb[3], 4)?)
                    .u32("d_nb1", el(t.nb[1], 4)?).u32("d_nb2", el(t.nb[2], 4)?).u32("d_nb3", el(t.nb[3], 4)?)
                    .f32("eps", rms.op_param_f32(0)).u32("l2", 0).u32("w_mode", 1);
                s.dispatch(&args, [n32(src.ne[1] * src.ne[2] * src.ne[3]), 1, 1]);
            }
            Sel::UnaryMul(op) => {
                let (u_id, g_id) = self.fused_parts(&t)?;
                let x_id = self.src_id(self.tensor(u_id), 0)?;
                let n = t.ne.iter().product::<i64>() as usize;
                let k = self.state.kernel("unary")?;
                let (gx, groups) = groups_1d(n, 256);
                let args = k.args().buffer("x", self.addr(x_id)?).buffer("g", self.addr(g_id)?).buffer("dst", self.addr(node_id)?)
                    .u32("n", n as u32).u32("groups_x", gx).u32("op", op).u32("gated", 1);
                s.dispatch(&args, groups);
            }
            Sel::AddUnary { add, op, gate } => {
                let a = self.tensor(add);
                let n = t.nelements() as usize;
                let k = self.state.kernel("unary")?;
                let (gx, groups) = groups_1d(n, 256);
                let mut args = k.args().buffer("x", self.addr(self.src_id(a, 0)?)?)
                    .buffer("bias", self.addr(self.src_id(a, 1)?)?).buffer("dst", self.addr(node_id)?)
                    .u32("n", n as u32).u32("groups_x", gx).u32("op", op).u32("add_width", n32(a.ne[0]));
                if let Some(gate) = gate {
                    let g_width = if self.tensor(gate).ne == t.ne { 0 } else { n32(t.ne[0]) };
                    args = args.buffer("g", self.addr(gate)?).u32("gated", 1).u32("g_width", g_width);
                }
                s.dispatch(&args, groups);
            }
            Sel::RopeMulti => {
                let sid = self.src_id(&t, 0)?;
                let pid = self.src_id(&t, 1)?;
                let src = self.tensor(sid);
                let n_dims = t.op_param_i32(1);
                let mode = t.op_param_i32(2);
                let n_ctx_orig = t.op_param_i32(4);
                let freq_base = t.op_param_f32(5);
                let beta_fast = t.op_param_f32(9);
                let beta_slow = t.op_param_f32(10);
                let corr = |n_rot: f32| -> f32 {
                    n_dims as f32 * ((n_ctx_orig as f32 / (n_rot * 2.0 * std::f32::consts::PI)).ln()) / (2.0 * freq_base.ln())
                };
                let corr0 = corr(beta_fast).floor().max(0.0);
                let corr1 = corr(beta_slow).ceil().min(n_dims as f32 - 1.0);
                let k = self.state.kernel("rope_multi")?;
                let args = k.args().buffer("src", self.addr(sid)?).buffer("pos", self.addr(pid)?).buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0])).u32("ne2", n32(src.ne[2])).u32("imrope", (mode == GGML_ROPE_TYPE_IMROPE) as u32)
                    .u32("n_dims", n_dims as u32)
                    .u32("sect_0", t.op_param_i32(11) as u32).u32("sect_1", t.op_param_i32(12) as u32)
                    .u32("sect_2", t.op_param_i32(13) as u32).u32("sect_3", t.op_param_i32(14) as u32)
                    .f32("freq_base", freq_base).f32("freq_scale", t.op_param_f32(6))
                    .f32("ext_factor", t.op_param_f32(7)).f32("attn_factor", t.op_param_f32(8))
                    .f32("corr0", corr0).f32("corr1", corr1)
                    .u32("s_nb0", el(src.nb[0], 4)?).u32("s_nb1", el(src.nb[1], 4)?).u32("s_nb2", el(src.nb[2], 4)?).u32("s_nb3", el(src.nb[3], 4)?)
                    .u32("d_nb0", el(t.nb[0], 4)?).u32("d_nb1", el(t.nb[1], 4)?).u32("d_nb2", el(t.nb[2], 4)?).u32("d_nb3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(src.ne[1]), n32(src.ne[2]), n32(src.ne[3])]);
            }
            Sel::Unary(op) => {
                let sid = self.src_id(&t, 0)?;
                let n = t.ne.iter().product::<i64>() as usize;
                let k = self.state.kernel("unary")?;
                let (gx, groups) = groups_1d(n, 256);
                let args = k.args().buffer("x", self.addr(sid)?).buffer("dst", self.addr(node_id)?)
                    .u32("n", n as u32).u32("groups_x", gx).u32("op", op);
                s.dispatch(&args, groups);
            }
            Sel::Glu(op) => {
                let a = self.src_id(&t, 0)?;
                let b = self.src_id(&t, 1)?;
                let n = t.ne.iter().product::<i64>() as usize;
                let k = self.state.kernel("glu")?;
                let (gx, groups) = groups_1d(n, 256);
                let args = k.args().buffer("a", self.addr(a)?).buffer("b", self.addr(b)?).buffer("dst", self.addr(node_id)?)
                    .u32("n", n as u32).u32("groups_x", gx).u32("op", op);
                s.dispatch(&args, groups);
            }
            Sel::GluStrided(op) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = self.tensor(a_id);
                let b = self.tensor(b_id);
                let k = self.state.kernel("moe_glu_strided")?;
                let args = k.args()
                    .buffer("a", self.addr(a_id)?)
                    .buffer("b", self.addr(b_id)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("op", op)
                    .u32("ne0", n32(t.ne[0]))
                    .u32("ne2", n32(t.ne[2]))
                    .u32("a_s0", el(a.nb[0], 4)?)
                    .u32("a_s1", el(a.nb[1], 4)?)
                    .u32("a_s2", el(a.nb[2], 4)?)
                    .u32("a_s3", el(a.nb[3], 4)?)
                    .u32("b_s0", el(b.nb[0], 4)?)
                    .u32("b_s1", el(b.nb[1], 4)?)
                    .u32("b_s2", el(b.nb[2], 4)?)
                    .u32("b_s3", el(b.nb[3], 4)?)
                    .u32("d_s0", el(t.nb[0], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(t.ne[0]).div_ceil(256), n32(t.ne[1]), n32(t.ne[2] * t.ne[3])]);
            }
            Sel::SumRows => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                let k = self.state.kernel("moe_sum_rows_f32")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0]))
                    .u32("s_s0", el(src.nb[0], 4)?)
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(src.ne[1]), n32(src.ne[2]), n32(src.ne[3])]);
            }
            Sel::Clamp => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                let total = t.ne.iter().product::<i64>() as usize;
                let (gx, groups) = groups_1d(total, 256);
                let k = self.state.kernel("moe_clamp_f32")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(t.ne[0]))
                    .u32("ne1", n32(t.ne[1]))
                    .u32("ne2", n32(t.ne[2]))
                    .u32("total", total as u32)
                    .u32("groups_x", gx)
                    .f32("min_v", t.op_param_f32(4))
                    .f32("max_v", t.op_param_f32(5))
                    .u32("s_s0", el(src.nb[0], 4)?)
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("d_s0", el(t.nb[0], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, groups);
            }
            Sel::Scale => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                let total = t.ne.iter().product::<i64>() as usize;
                let (gx, groups) = groups_1d(total, 256);
                let k = self.state.kernel("moe_scale_f32")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(t.ne[0]))
                    .u32("ne1", n32(t.ne[1]))
                    .u32("ne2", n32(t.ne[2]))
                    .u32("total", total as u32)
                    .u32("groups_x", gx)
                    .f32("scale_v", t.op_param_f32(1))
                    .u32("s_s0", el(src.nb[0], 4)?)
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("d_s0", el(t.nb[0], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, groups);
            }
            Sel::Repeat => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                let total = t.ne.iter().product::<i64>() as usize;
                let (gx, groups) = groups_1d(total, 256);
                let k = self.state.kernel("moe_repeat_f32")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(t.ne[0]))
                    .u32("ne1", n32(t.ne[1]))
                    .u32("ne2", n32(t.ne[2]))
                    .u32("total", total as u32)
                    .u32("groups_x", gx)
                    .u32("s_ne0", n32(src.ne[0]))
                    .u32("s_ne1", n32(src.ne[1]))
                    .u32("s_ne2", n32(src.ne[2]))
                    .u32("s_ne3", n32(src.ne[3]))
                    .u32("s_s0", el(src.nb[0], 4)?)
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("d_s0", el(t.nb[0], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, groups);
            }
            Sel::Argsort { desc } => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                let sort_n = n32(src.ne[0]).next_power_of_two().max(2);
                let k = self.state.kernel("moe_argsort_f32")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0]))
                    .u32("sort_n", sort_n)
                    .u32("order", u32::from(desc))
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(src.ne[1]), n32(src.ne[2]), n32(src.ne[3])]);
            }
            Sel::TopK => {
                let sid = self.src_id(&t, 0)?;
                let src = self.tensor(sid);
                let k = self.state.kernel("moe_topk_f32")?;
                let args = k.args()
                    .buffer("src", self.addr(sid)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("ne0", n32(src.ne[0]))
                    .u32("top_k", n32(t.ne[0]))
                    .u32("s_s1", el(src.nb[1], 4)?)
                    .u32("s_s2", el(src.nb[2], 4)?)
                    .u32("s_s3", el(src.nb[3], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?)
                    .u32("d_s3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(src.ne[1]), n32(src.ne[2]), n32(src.ne[3])]);
            }
            Sel::MulMatId(kind) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let ids_id = self.src_id(&t, 2)?;
                let a = self.tensor(a_id);
                let b = self.tensor(b_id);
                let ids = self.tensor(ids_id);
                let w_row = kernel_row_bytes(a.desc.ty, a.ne[0])?;
                let w_exp = if repack_kind(a) == Some(Quant::Q6K) {
                    (a.nb[2] / a.nb[1]) * w_row
                } else {
                    a.nb[2]
                };
                let k = self.state.kernel(kind.mul_mat_id_kernel())?;
                let mut args = k.args()
                    .buffer("w", self.addr(a_id)?)
                    .buffer("x", self.addr(b_id)?)
                    .buffer("ids", self.addr(ids_id)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("k", n32(a.ne[0]))
                    .u32("n", n32(a.ne[1]))
                    .u32("ne11", n32(b.ne[1]))
                    .u32("w_row", w_row as u32)
                    .u32("w_exp", w_exp as u32)
                    .u32("x_s1", el(b.nb[1], 4)?)
                    .u32("x_s2", el(b.nb[2], 4)?)
                    .u32("ids_s1", el(ids.nb[1], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?)
                    .u32("d_s2", el(t.nb[2], 4)?);
                if kind.needs_iq3s_grid() {
                    args = args.buffer("grid", self.state.iq3s_grid_addr()?);
                }
                s.dispatch(&args, [n32(a.ne[1]).div_ceil(4), n32(ids.ne[0]), n32(b.ne[2])]);
            }
            Sel::MulMatDeq(kind) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = self.tensor(a_id);
                let b = self.tensor(b_id);
                let kname = kind.mul_mat_deq_kernel().ok_or_else(|| {
                    LlamaError::unsupported("missing dequant matmul kernel")
                })?;
                let k = self.state.kernel(kname)?;
                let mut args = k.args()
                    .buffer("w", self.addr(a_id)?)
                    .buffer("x", self.addr(b_id)?)
                    .buffer("dst", self.addr(node_id)?)
                    .u32("k", n32(a.ne[0]))
                    .u32("n", n32(a.ne[1]))
                    .u32("w_row", a.nb[1] as u32)
                    .u32("x_s1", el(b.nb[1], 4)?)
                    .u32("d_s1", el(t.nb[1], 4)?);
                if kind.needs_iq3s_grid() {
                    args = args.buffer("grid", self.state.iq3s_grid_addr()?);
                }
                s.dispatch(&args, [n32(a.ne[1]).div_ceil(4), n32(b.ne[1]), 1]);
            }
            Sel::Binary(op) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = self.tensor(a_id);
                let b = self.tensor(b_id);
                let k = self.state.kernel("binary")?;
                let args = k.args().buffer("a", self.addr(a_id)?).buffer("b", self.addr(b_id)?).buffer("dst", self.addr(node_id)?)
                    .u32("op", op).u32("ne0", n32(t.ne[0])).u32("ne1", n32(t.ne[1])).u32("ne2", n32(t.ne[2]))
                    .u32("b_ne0", n32(b.ne[0])).u32("b_ne1", n32(b.ne[1])).u32("b_ne2", n32(b.ne[2])).u32("b_ne3", n32(b.ne[3]))
                    .u32("a_nb0", el(a.nb[0], 4)?).u32("a_nb1", el(a.nb[1], 4)?).u32("a_nb2", el(a.nb[2], 4)?).u32("a_nb3", el(a.nb[3], 4)?)
                    .u32("b_nb0", el(b.nb[0], 4)?).u32("b_nb1", el(b.nb[1], 4)?).u32("b_nb2", el(b.nb[2], 4)?).u32("b_nb3", el(b.nb[3], 4)?)
                    .u32("d_nb0", el(t.nb[0], 4)?).u32("d_nb1", el(t.nb[1], 4)?).u32("d_nb2", el(t.nb[2], 4)?).u32("d_nb3", el(t.nb[3], 4)?);
                s.dispatch(&args, [n32(t.ne[0]).div_ceil(256), n32(t.ne[1]), n32(t.ne[2] * t.ne[3])]);
            }
            Sel::Gemv(q) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = self.tensor(a_id);
                let b = self.tensor(b_id);
                let k_dim = a.ne[0] as u32;
                let n = a.ne[1] as u32;
                let m = (b.ne[1] * b.ne[2] * b.ne[3]) as u32;
                if a.nb[1] != ggml_row_size_for_type(a.desc.ty, a.ne[0]).map_err(LlamaError::format)? {
                    return Err(LlamaError::unsupported("quantized weight rows are not packed"));
                }
                let row_bytes = kernel_row_bytes(a.desc.ty, a.ne[0])?;
                let (wa, xa) = (self.addr(a_id)?, self.addr(b_id)?);
                if wa % 16 != 0 || xa % 16 != 0 || b.nb[1] % 16 != 0 {
                    return Err(LlamaError::unsupported("gemv needs 16-byte aligned weights and activation columns"));
                }
                let (base_q, base_s) = self.scratch.ok_or_else(|| LlamaError::format("gemv without activation scratch"))?;
                let (off_q, off_s) = self.plan.q8_slot(index).ok_or_else(|| LlamaError::format("gemv without a scratch slot"))?;
                let x_col = el(b.nb[1], 4)?;
                let live = self.q8_live.borrow().iter().find(|e| (e.0, e.1, e.2, e.3) == (xa, k_dim, m, x_col)).map(|e| (e.4, e.5));
                let (xq, xs) = match live {
                    Some(slot) => slot,
                    None => {
                        let (xq, xs) = (base_q + off_q, base_s + off_s);
                        let blocks = k_dim / 32 * m;
                        let quant = self.state.kernel("quantize_q8")?;
                        let qargs = quant.args().buffer("x", xa).buffer("xq", xq).buffer("xs", xs)
                            .u32("blocks", blocks).u32("k", k_dim).u32("x_col", x_col);
                        s.dispatch(&qargs, [blocks.div_ceil(64), 1, 1]);
                        self.inner_barrier(s);
                        self.q8_live.borrow_mut().push((xa, k_dim, m, x_col, xq, xs));
                        (xq, xs)
                    }
                };
                if m > GEMV_MAX_COLUMNS {
                    // The 64x64 register tile (4x8 results per invocation)
                    // from 32 columns on; below that, and with
                    // MAKEPAD_LLM_PREFILL_GEMM=main, the 32x32 tile.
                    let main = m < 32 || std::env::var("MAKEPAD_LLM_PREFILL_GEMM").is_ok_and(|v| v == "main");
                    let (tile_n, tile_m) = if main { (32, 32) } else { (64, 64) };
                    let name = if main { q.gemm_kernel().to_string() } else { format!("{}_r8k16", q.gemm_kernel()) };
                    let kernel = self.state.kernel(&name)?;
                    let args = kernel.args().buffer("w", wa).buffer("w4", wa).buffer("xq", xq).buffer("xq4", xq).buffer("xs", xs).buffer("dst", self.addr(node_id)?)
                        .u32("k", k_dim).u32("n", n).u32("m", m).u32("w_row", row_bytes as u32).u32("d_col", el(t.nb[1], 4)?);
                    s.dispatch(&args, [n.div_ceil(tile_n), m.div_ceil(tile_m), 1]);
                    return Ok(());
                }
                // Decode-only opt-ins. An unset selector preserves the
                // current kernel and its dispatch exactly.
                let variant = std::env::var("MAKEPAD_LLM_GEMV").unwrap_or_default();
                let (row_lanes, rows, workgroup) = match variant.as_str() {
                    "" | "default" => (32, 1, 256),
                    "word" => (32, 1, 256),
                    "rows2" => (32, 2, 256),
                    "rows4" => (32, 4, 256),
                    "wide" => (32, 1, 512),
                    "lanes64" => (64, 1, 256),
                    "lanes128" => (128, 1, 256),
                    _ => return Err(LlamaError::unsupported(format!(
                        "unknown MAKEPAD_LLM_GEMV={variant:?}; expected default, word, rows2, rows4, wide, lanes64 or lanes128"
                    ))),
                };
                let kernel = if variant.is_empty() || variant == "default" {
                    self.state.kernel(q.kernel())?
                } else {
                    let device = &self.state.device;
                    let f = &device.features;
                    if workgroup > f.max_workgroup_invocations.min(f.max_workgroup_size[0]) {
                        return Err(LlamaError::unsupported(format!("MAKEPAD_LLM_GEMV={variant} needs {workgroup} workgroup invocations")));
                    }
                    let subgroup = (row_lanes > 32 && f.subgroup_size_control
                        && (f.min_subgroup_size..=f.max_subgroup_size).contains(&row_lanes))
                        .then_some(row_lanes);
                    self.state.library.borrow_mut().get_constants_subgroup(
                        device, &format!("{}_{}", q.kernel(), variant), &[], subgroup,
                    ).map_err(vk)?
                };
                let groups = n.div_ceil(workgroup / row_lanes * rows);
                // Wider row groups can exceed the dispatch X limit at the
                // vocabulary head. Balance the opt-ins' two-dimensional grid
                // so the final grid row does not schedule thousands of empty groups.
                let groups_y = if variant.is_empty() || variant == "default" { 1 } else { groups.div_ceil(65535).max(1) };
                let groups_x = groups.div_ceil(groups_y).max(1);
                let args = kernel.args().buffer("w", wa).buffer("w4", wa).buffer("xq", xq).buffer("xq4", xq).buffer("xs", xs).buffer("xs4", xs).buffer("dst", self.addr(node_id)?)
                    .u32("k", k_dim).u32("n", n).u32("m", m).u32("w_row", row_bytes as u32).u32("d_col", el(t.nb[1], 4)?)
                    .u32("groups_x", groups_x);
                s.dispatch(&args, [groups_x, groups_y, 1]);
            }
            Sel::SsmConv | Sel::SsmConvSilu { .. } => {
                let conv = if let Sel::SsmConvSilu { conv } = sel { self.tensor(conv) } else { &t };
                let s_id = self.src_id(conv, 0)?;
                let w_id = self.src_id(conv, 1)?;
                let src = self.tensor(s_id);
                let w = self.tensor(w_id);
                if w.nb[0] != 4 {
                    return Err(LlamaError::unsupported("ssm_conv weights strided along the kernel"));
                }
                let k = self.state.kernel("ssm_conv")?;
                let args = k.args().buffer("src", self.addr(s_id)?).buffer("w", self.addr(w_id)?).buffer("dst", self.addr(node_id)?)
                    .u32("silu", matches!(sel, Sel::SsmConvSilu { .. }) as u32)
                    .u32("d_conv", n32(w.ne[0])).u32("d_inner", n32(w.ne[1]))
                    .u32("s_nb0", el(src.nb[0], 4)?).u32("s_nb1", el(src.nb[1], 4)?).u32("s_nb2", el(src.nb[2], 4)?)
                    .u32("w_nb1", el(w.nb[1], 4)?)
                    .u32("d_nb0", el(t.nb[0], 4)?).u32("d_nb1", el(t.nb[1], 4)?).u32("d_nb2", el(t.nb[2], 4)?);
                s.dispatch(&args, [n32(w.ne[1]).div_ceil(128), n32(t.ne[1]), n32(t.ne[2])]);
            }
            Sel::GatedDeltaNet | Sel::GatedDeltaState { .. } => {
                let ids: Vec<TensorId> = (0..6).map(|i| self.src_id(&t, i)).collect::<Result<_>>()?;
                let q = self.tensor(ids[0]);
                let kk = self.tensor(ids[1]);
                let v = self.tensor(ids[2]);
                let g = self.tensor(ids[3]);
                let sv = v.ne[0] as u32;
                let cache = if let Sel::GatedDeltaState { get, .. } = sel { Some(self.tensor(get)) } else { None };
                let state_id = cache.and_then(|g| g.src[0]).unwrap_or(ids[5]);
                let (qa, ka, sa, da) = (self.addr(ids[0])?, self.addr(ids[1])?, self.addr(state_id)?, self.addr(node_id)?);
                let qk_strides = [q.nb[1], q.nb[2], q.nb[3], kk.nb[1], kk.nb[2], kk.nb[3]];
                let v4 = sv == 128 && q.nb[0] == 4 && kk.nb[0] == 4
                    && (cache.is_none() || self.tensor(state_id).nb[1] % 16 == 0)
                    && qk_strides.iter().all(|nb| nb % 16 == 0) && [qa, ka, sa, da].iter().all(|a| a % 16 == 0);
                let checkpoints = t.op_param_i32(0) != 0;
                let k = self.state.kernel(match (v4, checkpoints, cache.is_some()) {
                    (false, false, false) => "gated_delta_net",
                    (true, false, false) => "gated_delta_net_v4",
                    (false, true, _) => "gated_delta_net_checkpoints",
                    (true, true, _) => "gated_delta_net_v4_checkpoints",
                    (false, false, true) => "gated_delta_net_state",
                    (true, false, true) => "gated_delta_net_v4_state",
                })?;
                let mut args = k.args()
                    .buffer("q", qa).buffer("k", ka).buffer("v", self.addr(ids[2])?)
                    .buffer("g", self.addr(ids[3])?).buffer("beta", self.addr(ids[4])?).buffer("state", sa)
                    .buffer("dst", da).buffer("q4", qa).buffer("k4", ka).buffer("state4", sa).buffer("dst4", da)
                    .u32("sv", sv).u32("h", n32(v.ne[1])).u32("n_tokens", n32(v.ne[2])).u32("n_seqs", n32(v.ne[3]))
                    .u32("gate_g", n32(g.ne[0])).u32("q_heads", n32(q.ne[1])).u32("k_heads", n32(kk.ne[1]))
                    .u32("q_h", el(q.nb[1], 4)?).u32("q_t", el(q.nb[2], 4)?).u32("q_s", el(q.nb[3], 4)?)
                    .u32("k_h", el(kk.nb[1], 4)?).u32("k_t", el(kk.nb[2], 4)?).u32("k_s", el(kk.nb[3], 4)?)
                    .u32("v_h", el(v.nb[1], 4)?).u32("v_t", el(v.nb[2], 4)?).u32("v_s", el(v.nb[3], 4)?);
                if let Some(cache) = cache {
                    args = args.buffer("rows", self.addr(self.src_id(cache, 1)?)?)
                        .u32("state_row", el(self.tensor(state_id).nb[1], 4)?);
                }
                s.dispatch(&args, [sv.div_ceil(4), n32(v.ne[1]), n32(v.ne[3])]);
            }
            Sel::Attn => {
                let ids: Vec<TensorId> = (0..4).map(|i| self.src_id(&t, i)).collect::<Result<_>>()?;
                let q = self.tensor(ids[0]);
                let kk = self.tensor(ids[1]);
                let v = self.tensor(ids[2]);
                let mask = self.tensor(ids[3]);
                if q.nb[0] != 4 || kk.nb[0] != 2 || v.nb[0] != 2 {
                    return Err(LlamaError::unsupported("attention over strided head dims"));
                }
                let k = self.state.kernel("attn_decode")?;
                let args = k.args()
                    .buffer("q", self.addr(ids[0])?).buffer("k", self.addr(ids[1])?).buffer("v", self.addr(ids[2])?)
                    .buffer("mask", self.addr(ids[3])?).buffer("dst", self.addr(node_id)?)
                    .u32("d", n32(q.ne[0])).u32("dv", n32(v.ne[0])).u32("kc", n32(kk.ne[1]))
                    .u32("h", n32(q.ne[2])).u32("hkv", n32(kk.ne[2])).f32("scale", t.op_param_f32(0))
                    .u32("q_nb1", el(q.nb[1], 4)?).u32("q_nb2", el(q.nb[2], 4)?)
                    .u32("k_nb1", el(kk.nb[1], 2)?).u32("k_nb2", el(kk.nb[2], 2)?)
                    .u32("v_nb1", el(v.nb[1], 2)?).u32("v_nb2", el(v.nb[2], 2)?)
                    .u32("m_nb1", el(mask.nb[1], 2)?)
                    .u32("d_nb1", el(t.nb[1], 4)?).u32("d_nb2", el(t.nb[2], 4)?);
                s.dispatch(&args, [n32(q.ne[2]), n32(q.ne[1]), 1]);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_f32(&self, s: &mut vkx::Stream, src: u64, s_ne: &[i64; 4], s_nb: &[usize; 4], dst: u64, d_ne: &[i64; 4], d_nb: &[usize; 4]) -> Result<()> {
        let n = s_ne.iter().product::<i64>() as usize;
        let k = self.state.kernel("copy_f32")?;
        let (gx, groups) = groups_1d(n, 256);
        let args = k.args().buffer("src", src).buffer("dst", dst).u32("n", n as u32).u32("groups_x", gx)
            .u32("s_ne0", n32(s_ne[0])).u32("s_ne1", n32(s_ne[1])).u32("s_ne2", n32(s_ne[2]))
            .u32("s_nb0", el(s_nb[0], 4)?).u32("s_nb1", el(s_nb[1], 4)?).u32("s_nb2", el(s_nb[2], 4)?).u32("s_nb3", el(s_nb[3], 4)?)
            .u32("d_ne0", n32(d_ne[0])).u32("d_ne1", n32(d_ne[1])).u32("d_ne2", n32(d_ne[2]))
            .u32("d_nb0", el(d_nb[0], 4)?).u32("d_nb1", el(d_nb[1], 4)?).u32("d_nb2", el(d_nb[2], 4)?).u32("d_nb3", el(d_nb[3], 4)?);
        s.dispatch(&args, groups);
        Ok(())
    }

    fn dispatch_float_gemm(&self, s: &mut vkx::Stream, id: TensorId, f16: bool) -> Result<()> {
        let t = self.tensor(id);
        let aid = self.src_id(t, 0)?;
        let bid = self.src_id(t, 1)?;
        let a = self.tensor(aid);
        let b = self.tensor(bid);
        let size = if f16 { 2 } else { 4 };
        let weights = if f16 { vkx::ActivationType::F16 } else { vkx::ActivationType::F32 };
        // Contiguous, unbatched X[m,k] * W[n,k]^T. Strided views and batch
        // broadcasts keep the general kernel below. Pipeline specializations
        // stay in the library for the recorded graph's entire replay lifetime.
        if a.is_contiguous() && b.is_contiguous() && t.is_contiguous()
            && a.ne[2..] == [1, 1] && b.ne[2..] == [1, 1]
            && vkx::Gemm::supports(&self.state.device, vkx::ActivationType::F32,
                vkx::GemmMode::Register { rows: 4, weights }).is_ok()
        {
            let wa = self.addr(aid)?;
            let xa = self.addr(bid)?;
            let dst = self.addr(id)?;
            if wa % 16 == 0 && xa % 16 == 0 && dst % 16 == 0 {
                let gemm = vkx::Gemm::new_nt(&self.state.device, &mut self.state.library.borrow_mut(),
                    n32(a.ne[1]), n32(a.ne[0]), n32(b.ne[1]), weights, n32(a.ne[0])).map_err(vk)?;
                gemm.encode_addresses(s, wa, xa, dst, None).map_err(vk)?;
                return Ok(());
            }
        }
        let kernel = self.state.kernel(if f16 { "vision_gemm_f16" } else { "vision_gemm_f32" })?;
        let args = kernel.args().buffer("w", self.addr(aid)?).buffer("wh", self.addr(aid)?).buffer("x", self.addr(bid)?).buffer("dst", self.addr(id)?)
            .u32("k", n32(a.ne[0])).u32("n", n32(a.ne[1])).u32("m", n32(b.ne[1]))
            .u32("b2", n32(b.ne[2])).u32("ratio2", n32(b.ne[2] / a.ne[2])).u32("ratio3", n32(b.ne[3] / a.ne[3]))
            .u32("w0", el(a.nb[0], size)?).u32("w1", el(a.nb[1], size)?).u32("w2", el(a.nb[2], size)?).u32("w3", el(a.nb[3], size)?)
            .u32("x0", el(b.nb[0], 4)?).u32("x1", el(b.nb[1], 4)?).u32("x2", el(b.nb[2], 4)?).u32("x3", el(b.nb[3], 4)?);
        s.dispatch(&args, [n32(a.ne[1]).div_ceil(32), n32(b.ne[1]).div_ceil(32), n32(b.ne[2] * b.ne[3])]);
        Ok(())
    }

    fn dispatch_layer_norm(&self, s: &mut vkx::Stream, id: TensorId) -> Result<()> {
        let t = self.tensor(id);
        let sid = self.src_id(t, 0)?;
        let x = self.tensor(sid);
        let rows = (x.ne[1] * x.ne[2] * x.ne[3]) as usize;
        let (gx, groups) = groups_1d(rows, 1);
        let kernel = self.state.kernel("vision_layer_norm")?;
        let args = kernel.args().buffer("x", self.addr(sid)?).buffer("dst", self.addr(id)?)
            .u32("ne0", n32(x.ne[0])).u32("ne1", n32(x.ne[1])).u32("ne2", n32(x.ne[2]))
            .u32("rows", rows as u32).u32("groups_x", gx)
            .u32("x0", el(x.nb[0], 4)?).u32("x1", el(x.nb[1], 4)?).u32("x2", el(x.nb[2], 4)?).u32("x3", el(x.nb[3], 4)?)
            .f32("eps", t.op_param_f32(0));
        s.dispatch(&args, groups);
        Ok(())
    }

    fn dispatch_softmax(&self, s: &mut vkx::Stream, id: TensorId) -> Result<()> {
        let t = self.tensor(id);
        let sid = self.src_id(t, 0)?;
        let x = self.tensor(sid);
        let rows = (x.ne[1] * x.ne[2] * x.ne[3]) as usize;
        let (gx, groups) = groups_1d(rows, 1);
        let kernel = self.state.kernel("vision_softmax")?;
        let mut args = kernel.args().buffer("x", self.addr(sid)?).buffer("dst", self.addr(id)?)
            .u32("ne0", n32(x.ne[0])).u32("ne1", n32(x.ne[1])).u32("ne2", n32(x.ne[2]))
            .u32("rows", rows as u32).u32("groups_x", gx)
            .u32("x1", el(x.nb[1], 4)?).u32("x2", el(x.nb[2], 4)?).u32("x3", el(x.nb[3], 4)?)
            .f32("scale", t.op_param_f32(0)).u32("has_mask", t.src[1].is_some() as u32)
            .buffer("mask", self.addr(sid)?).u32("mask_rows", 1);
        if let Some(mid) = t.src[1] {
            let mask = self.tensor(mid);
            args = args.buffer("mask", self.addr(mid)?).u32("mask_rows", n32(mask.ne[1])).u32("mask_stride", el(mask.nb[1], 4)?);
        }
        s.dispatch(&args, groups);
        Ok(())
    }

    fn dispatch_vision_rope(&self, s: &mut vkx::Stream, id: TensorId) -> Result<()> {
        let t = self.tensor(id);
        let sid = self.src_id(t, 0)?;
        let pid = self.src_id(t, 1)?;
        let x = self.tensor(sid);
        let nd = t.op_param_i32(1) as f32;
        let freq_base = t.op_param_f32(5);
        let corr = |rot: f32| nd * (t.op_param_i32(4) as f32 / (rot * 2.0 * std::f32::consts::PI)).ln() / (2.0 * freq_base.ln());
        let kernel = self.state.kernel("vision_rope")?;
        let args = kernel.args().buffer("src", self.addr(sid)?).buffer("pos", self.addr(pid)?).buffer("dst", self.addr(id)?)
            .u32("ne0", n32(x.ne[0])).u32("ne1", n32(x.ne[1])).u32("ne2", n32(x.ne[2]))
            .u32("n_dims", t.op_param_i32(1) as u32).u32("sect0", t.op_param_i32(11) as u32).u32("sect1", t.op_param_i32(12) as u32)
            .f32("freq_base", freq_base).f32("freq_scale", t.op_param_f32(6)).f32("ext_factor", t.op_param_f32(7)).f32("attn_factor", t.op_param_f32(8))
            .f32("corr0", corr(t.op_param_f32(9)).floor().max(0.0)).f32("corr1", corr(t.op_param_f32(10)).ceil().min(nd - 1.0))
            .u32("s0", el(x.nb[0], 4)?).u32("s1", el(x.nb[1], 4)?).u32("s2", el(x.nb[2], 4)?).u32("s3", el(x.nb[3], 4)?);
        s.dispatch(&args, [n32(x.ne[1]), n32(x.ne[2]), n32(x.ne[3])]);
        Ok(())
    }

    fn dispatch_upscale(&self, s: &mut vkx::Stream, id: TensorId, aa: bool) -> Result<()> {
        let t = self.tensor(id);
        let sid = self.src_id(t, 0)?;
        let x = self.tensor(sid);
        let corners = t.op_param_i32(0) & crate::core::GGML_SCALE_FLAG_ALIGN_CORNERS != 0;
        let factor = |d: usize| {
            if corners && t.ne[d] > 1 && x.ne[d] > 1 {
                (t.ne[d] - 1) as f32 / (x.ne[d] - 1) as f32
            } else {
                t.ne[d] as f32 / x.ne[d] as f32
            }
        };
        let n = t.ne.iter().product::<i64>() as usize;
        let (gx, groups) = groups_1d(n, 256);
        let kernel = self.state.kernel("vision_upscale")?;
        let args = kernel.args().buffer("src", self.addr(sid)?).buffer("dst", self.addr(id)?)
            .u32("n", n as u32).u32("groups_x", gx).u32("sw", n32(x.ne[0])).u32("sh", n32(x.ne[1]))
            .u32("dw", n32(t.ne[0])).u32("dh", n32(t.ne[1])).u32("dc", n32(t.ne[2]))
            .u32("s0", el(x.nb[0], 4)?).u32("s1", el(x.nb[1], 4)?).u32("s2", el(x.nb[2], 4)?).u32("s3", el(x.nb[3], 4)?)
            .f32("sfx", factor(0)).f32("sfy", factor(1)).f32("sf2", t.ne[2] as f32 / x.ne[2] as f32).f32("sf3", t.ne[3] as f32 / x.ne[3] as f32)
            .f32("poffs", if corners { 0.0 } else { 0.5 }).u32("aa", aa as u32);
        s.dispatch(&args, groups);
        Ok(())
    }

    fn dispatch_vision_attention(&self, s: &mut vkx::Stream, id: TensorId) -> Result<()> {
        let t = self.tensor(id);
        let qid = self.src_id(t, 0)?;
        let kid = self.src_id(t, 1)?;
        let vid = self.src_id(t, 2)?;
        let q = self.tensor(qid);
        let k = self.tensor(kid);
        let v = self.tensor(vid);
        // 64-channel heads with vec4-aligned rows: the register-tiled
        // attention (64 queries per workgroup); anything else the panel kernel.
        let (qa, ka, va, da) = (self.addr(qid)?, self.addr(kid)?, self.addr(vid)?, self.addr(id)?);
        let strides = [q.nb[1], q.nb[2], k.nb[1], k.nb[2], v.nb[1], v.nb[2]];
        if q.ne[0] == 64 && v.ne[0] == 64 && k.ne[2] == q.ne[2] && q.ne[3] == 1 && q.nb[0] == 4 && k.nb[0] == 4 && v.nb[0] == 4
            && strides.iter().all(|nb| nb % 16 == 0) && [qa, ka, va, da].iter().all(|a| a % 16 == 0)
        {
            if let Ok(kernel) = self.state.kernel("attention_d64") {
                let h = n32(q.ne[2]);
                let args = kernel.args().buffer("q", qa).buffer("k", ka).buffer("v", va).buffer("dst", da)
                    .u32("nq", n32(q.ne[1])).u32("nk", n32(k.ne[1])).f32("scale", t.op_param_f32(0))
                    .u32("q_row", (q.nb[1] / 16) as u32).u32("q_head", (q.nb[2] / 16) as u32)
                    .u32("k_row", (k.nb[1] / 16) as u32).u32("k_head", (k.nb[2] / 16) as u32)
                    .u32("v_row", (v.nb[1] / 16) as u32).u32("v_head", (v.nb[2] / 16) as u32)
                    .u32("d_row", h * 16).u32("d_head", 16);
                s.dispatch(&args, [h, n32(q.ne[1]).div_ceil(64), 1]);
                return Ok(());
            }
        }
        let panels = n32(v.ne[0]).div_ceil(128);
        let kernel = self.state.kernel("vision_flash_f32")?;
        let args = kernel.args().buffer("q", self.addr(qid)?).buffer("k", self.addr(kid)?).buffer("v", self.addr(vid)?).buffer("dst", self.addr(id)?)
            .u32("d", n32(q.ne[0])).u32("dv", n32(v.ne[0])).u32("nq", n32(q.ne[1])).u32("nk", n32(k.ne[1]))
            .u32("h", n32(q.ne[2])).u32("hkv", n32(k.ne[2])).u32("panels", panels)
            .u32("q1", el(q.nb[1], 4)?).u32("q2", el(q.nb[2], 4)?).u32("q3", el(q.nb[3], 4)?)
            .u32("k1", el(k.nb[1], 4)?).u32("k2", el(k.nb[2], 4)?).u32("k3", el(k.nb[3], 4)?)
            .u32("v1", el(v.nb[1], 4)?).u32("v2", el(v.nb[2], 4)?).u32("v3", el(v.nb[3], 4)?)
            .f32("scale", t.op_param_f32(0));
        s.dispatch(&args, [n32(q.ne[1]).div_ceil(8), n32(q.ne[2]), n32(q.ne[3]) * panels]);
        Ok(())
    }
}

#[cfg(test)]
mod moe_graph_tests {
    use super::*;
    use crate::{BufferUsage, Context, GluOp, Graph, InitParams, Op, SortOrder, TensorId, TensorType};
    use makepad_ai_loader::quant::{self, f16_to_f32, f32_to_f16, f8_e4m3_to_f32};
    use makepad_ai_loader::quant_iq;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn unit(&mut self) -> f32 {
            (self.next() % 2_000_001) as f32 / 1_000_000.0 - 1.0
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    fn f32_to_bf16(v: f32) -> u16 {
        let b = v.to_bits();
        ((b + 0x7fff + ((b >> 16) & 1)) >> 16) as u16
    }

    fn put_half(b: &mut [u8], at: usize, v: f32) {
        b[at..at + 2].copy_from_slice(&f32_to_f16(v).to_le_bytes());
    }

    fn random_weights(rng: &mut Rng, ty: TensorType, total_rows: usize, k: usize) -> (Vec<u8>, Vec<f32>) {
        let row_bytes = ggml_row_size_for_type(ty, k as i64).expect("row size");
        let blk_elems = crate::ggml_blck_size_for_type(ty);
        let blk_bytes = crate::ggml_type_size_for_type(ty);
        let mut raw = vec![0u8; total_rows * row_bytes];
        let mut deq = vec![0f32; total_rows * k];
        for r in 0..total_rows {
            let row_raw = &mut raw[r * row_bytes..(r + 1) * row_bytes];
            let row_deq = &mut deq[r * k..(r + 1) * k];
            match ty {
                TensorType::F32 => {
                    for c in 0..k {
                        let v = rng.unit();
                        row_raw[c * 4..(c + 1) * 4].copy_from_slice(&v.to_le_bytes());
                        row_deq[c] = v;
                    }
                }
                TensorType::F16 => {
                    for c in 0..k {
                        let h = f32_to_f16(rng.unit());
                        row_raw[c * 2..(c + 1) * 2].copy_from_slice(&h.to_le_bytes());
                        row_deq[c] = f16_to_f32(h);
                    }
                }
                TensorType::BF16 => {
                    for c in 0..k {
                        let h = f32_to_bf16(rng.unit());
                        row_raw[c * 2..(c + 1) * 2].copy_from_slice(&h.to_le_bytes());
                        row_deq[c] = f32::from_bits(u32::from(h) << 16);
                    }
                }
                TensorType::F8E4M3 => {
                    for c in 0..k {
                        let mut b = rng.next() as u8;
                        if (b & 0x7f) == 0x7f {
                            b ^= 1;
                        }
                        if (b & 0x78) > 0x48 {
                            b = (b & 0x87) | 0x38;
                        }
                        row_raw[c] = b;
                        row_deq[c] = f8_e4m3_to_f32(b);
                    }
                }
                _ => {
                    for bi in 0..k / blk_elems {
                        let blk = &mut row_raw[bi * blk_bytes..(bi + 1) * blk_bytes];
                        blk.copy_from_slice(&rng.bytes(blk_bytes));
                        let d = 0.01 + (rng.next() % 100) as f32 * 0.0005;
                        let dmin = 0.005 + (rng.next() % 100) as f32 * 0.0003;
                        match ty {
                            TensorType::Q4K | TensorType::Q5K => {
                                put_half(blk, 0, d);
                                put_half(blk, 2, dmin);
                            }
                            TensorType::Q6K => put_half(blk, 208, d),
                            TensorType::Q3K => put_half(blk, 108, d),
                            TensorType::Q8_0
                            | TensorType::IQ4Xs
                            | TensorType::IQ4Nl
                            | TensorType::IQ3S => put_half(blk, 0, d),
                            _ => unreachable!(),
                        }
                        let dst = &mut row_deq[bi * blk_elems..(bi + 1) * blk_elems];
                        match ty {
                            TensorType::Q4K => quant::dequantize_q4_k(blk, dst),
                            TensorType::Q5K => quant::dequantize_q5_k(blk, dst),
                            TensorType::Q6K => quant::dequantize_q6_k(blk, dst),
                            TensorType::Q8_0 => quant::dequantize_q8_0(blk, dst),
                            TensorType::Q3K => quant_iq::dequantize_q3_k(blk, dst),
                            TensorType::IQ4Xs => quant_iq::dequantize_iq4_xs(blk, dst),
                            TensorType::IQ4Nl => quant_iq::dequantize_iq4_nl(blk, dst),
                            TensorType::IQ3S => quant_iq::dequantize_iq3_s(blk, dst),
                            _ => unreachable!(),
                        }
                    }
                }
            }
        }
        (raw, deq)
    }

    fn tensor_with(ctx: &mut Context, name: &str, ty: TensorType, dims: &[i64], bytes: &[u8]) -> TensorId {
        let id = ctx
            .new_named_tensor(name.to_string(), ty, dims.len(), dims, BufferUsage::Weights)
            .expect("weight tensor");
        ctx.tensor_data_mut(id).expect("weight data")[..bytes.len()].copy_from_slice(bytes);
        id
    }

    fn f32_bytes(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn i32_bytes(v: &[i32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn as_f32(b: &[u8]) -> Vec<f32> {
        b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
    }

    fn as_i32(b: &[u8]) -> Vec<i32> {
        b.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect()
    }

    fn assert_close(label: &str, got: &[f32], want: &[f32], atol: f32, rtol: f32) {
        assert_eq!(got.len(), want.len(), "{label}: length mismatch");
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            assert!(g.is_finite(), "{label}[{i}] non-finite: {g}");
            let err = (g - w).abs();
            let tol = atol + rtol * w.abs();
            assert!(err <= tol, "{label}[{i}]: got {g} want {w} (err {err} > tol {tol})");
        }
    }

    fn cpu_mul_mat_id(
        w: &[f32],
        act: &[f32],
        ids: &[i32],
        k: usize,
        n: usize,
        ne11: usize,
        top_k: usize,
        m: usize,
        ids_stride: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; m * top_k * n];
        for tok in 0..m {
            for slot in 0..top_k {
                let eid = ids[tok * ids_stride + slot] as usize;
                let a = &act[(tok * ne11 + (slot % ne11)) * k..][..k];
                for r in 0..n {
                    let wr = &w[(eid * n + r) * k..][..k];
                    out[(tok * top_k + slot) * n + r] =
                        wr.iter().zip(a).map(|(x, y)| (*x as f64) * (*y as f64)).sum::<f64>() as f32;
                }
            }
        }
        out
    }

    #[test]
    fn vulkan_moe_spirv_compile_and_push_limit() {
        let mut lib = vkx::Library::new(vkx::KERNEL_SOURCES).expect("eval Vulkan Splash library");
        let names = [
            "moe_argsort_f32",
            "moe_topk_f32",
            "moe_sum_rows_f32",
            "moe_clamp_f32",
            "moe_scale_f32",
            "moe_repeat_f32",
            "moe_get_rows_f32_4d",
            "moe_glu_strided",
            "mul_mat_id_q4k",
            "mul_mat_id_q5k",
            "mul_mat_id_q6k",
            "mul_mat_id_q80",
            "mul_mat_id_q80_raw",
            "mul_mat_id_q3k",
            "mul_mat_id_iq4xs",
            "mul_mat_id_iq4nl",
            "mul_mat_id_iq3s",
            "mul_mat_id_f8_e4m3",
            "mul_mat_id_bf16",
            "mul_mat_id_f16",
            "mul_mat_id_f32",
            "mul_mat_deq_q3k",
            "mul_mat_deq_iq4xs",
            "mul_mat_deq_iq4nl",
            "mul_mat_deq_iq3s",
            "mul_mat_deq_f8_e4m3",
            "mul_mat_deq_bf16",
        ];
        for name in names {
            let compiled = lib.compile(name).unwrap_or_else(|e| panic!("SPIR-V compile {name}: {e}"));
            assert!(
                compiled.layout.push_size <= 128,
                "{name} push_size {} exceeds 128-byte Vulkan limit",
                compiled.layout.push_size
            );
            let spirv = compiled.code.as_spirv().expect("SPIR-V words");
            assert!(!spirv.is_empty(), "{name} emitted empty SPIR-V");
        }
    }

    #[test]
    fn vulkan_moe_ffn_and_mul_mat_id_parity() {
        let Ok(runtime) = VulkanExecRuntime::new() else {
            return;
        };
        let mut rng = Rng(0x701c_a10e_2026);
        let (k, n, n_experts, top_k) = (256usize, 32usize, 16usize, 4usize);

        // 1. Op::MulMatId parity across repacked Q6K/Q8_0, K-quants, IQ4_XS, IQ3_S, F8_E4M3, BF16, F16, F32.
        for ty in [
            TensorType::Q4K,
            TensorType::Q5K,
            TensorType::Q6K,
            TensorType::Q8_0,
            TensorType::IQ4Xs,
            TensorType::IQ3S,
            TensorType::F8E4M3,
            TensorType::BF16,
            TensorType::F16,
            TensorType::F32,
        ] {
            let (w_raw, w_deq) = random_weights(&mut rng, ty, n_experts * n, k);
            for &m in &[1usize, 4, 8] {
                let act: Vec<f32> = (0..m * k).map(|_| rng.unit()).collect();
                let mut ids = vec![0i32; m * top_k];
                for tok in 0..m {
                    for s in 0..top_k {
                        ids[tok * top_k + s] = ((tok * 3 + s * 5 + rng.next() as usize) % n_experts) as i32;
                    }
                }
                let mut ctx = Context::new(InitParams {
                    mem_size: 32 << 20,
                    mem_buffer: None,
                    no_alloc: false,
                });
                let w_id = tensor_with(&mut ctx, "w", ty, &[k as i64, n as i64, n_experts as i64], &w_raw);
                let act_id = tensor_with(&mut ctx, "act", TensorType::F32, &[k as i64, 1, m as i64], &f32_bytes(&act));
                let ids_id = tensor_with(&mut ctx, "ids", TensorType::I32, &[top_k as i64, m as i64], &i32_bytes(&ids));
                let out = ctx.mul_mat_id(w_id, act_id, ids_id, BufferUsage::Activations).unwrap();
                let mut graph = Graph::new();
                graph.build_forward_expand(&ctx, out).unwrap();
                let session = runtime.create_raw_graph_session(&ctx, &graph, &[out]).expect("vk session");
                let res = session.execute(&ctx, &[], &[out]).expect("vk execute");
                let want = cpu_mul_mat_id(&w_deq, &act, &ids, k, n, 1, top_k, m, top_k);
                assert_close(&format!("vk mul_mat_id {} m={m}", ty.name()), &as_f32(&res[&out]), &want, 2e-4, 2e-4);
            }
        }

        // 2. Full end-to-end qwen35moe-style MoE FFN graph (router -> SoftMax -> Argsort -> strided view ->
        //    3D GetRows -> SumRows -> Clamp -> Div -> merged IQ4_XS MulMatId -> strided Glu(SwiGLU) ->
        //    Q4_K down MulMatId -> weighted sum + TopK check).
        for &m in &[1usize, 8, 16] {
            let ff = 256usize;
            let (router_raw, router_deq) = random_weights(&mut rng, TensorType::F32, n_experts, k);
            let (gu_raw, gu_deq) = random_weights(&mut rng, TensorType::IQ4Xs, n_experts * 2 * ff, k);
            let (dn_raw, dn_deq) = random_weights(&mut rng, TensorType::Q4K, n_experts * k, ff);
            let x_vec: Vec<f32> = (0..m * k).map(|_| rng.unit()).collect();

            let mut ctx = Context::new(InitParams {
                mem_size: 128 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let x_in = tensor_with(&mut ctx, "x_in", TensorType::F32, &[k as i64, m as i64], &f32_bytes(&x_vec));
            let router_w = tensor_with(&mut ctx, "router_w", TensorType::F32, &[k as i64, n_experts as i64], &router_raw);
            let gu_w = tensor_with(&mut ctx, "gu_w", TensorType::IQ4Xs, &[k as i64, (2 * ff) as i64, n_experts as i64], &gu_raw);
            let dn_w = tensor_with(&mut ctx, "dn_w", TensorType::Q4K, &[ff as i64, k as i64, n_experts as i64], &dn_raw);

            let logits = ctx.mul_mat(router_w, x_in, BufferUsage::Activations).unwrap();
            let probs = ctx.soft_max(logits, BufferUsage::Activations).unwrap();
            let topk_out = ctx.top_k(probs, top_k as i64, BufferUsage::Activations).unwrap();
            let sel_full = ctx.argsort(probs, BufferUsage::Activations).unwrap();
            ctx.tensor_mut(sel_full).unwrap().set_op_param_i32(0, SortOrder::Desc as i32);
            let sf_t = ctx.tensor(sel_full).unwrap().clone();
            let sel = ctx
                .view_4d(sel_full, top_k as i64, sf_t.ne[1], sf_t.ne[2], sf_t.ne[3], sf_t.nb[1], sf_t.nb[2], sf_t.nb[3], 0)
                .unwrap();
            let probs_3d = ctx.reshape(probs, &[1, n_experts as i64, m as i64]).unwrap();
            let w_3d = ctx.get_rows(probs_3d, sel, BufferUsage::Activations).unwrap();
            let w_2d = ctx.reshape(w_3d, &[top_k as i64, m as i64]).unwrap();
            let w_sum = ctx.sum_rows(w_2d, BufferUsage::Activations).unwrap();
            let w_clamped = ctx.clamp(w_sum, 6.103_515_6e-5, f32::INFINITY, BufferUsage::Activations).unwrap();
            let w_norm = ctx.binary_like_a(Op::Div, w_2d, w_clamped, BufferUsage::Activations).unwrap();
            let weights = ctx.reshape(w_norm, &[1, top_k as i64, m as i64]).unwrap();

            let x_3d = ctx.reshape(x_in, &[k as i64, 1, m as i64]).unwrap();
            let gu = ctx.mul_mat_id(gu_w, x_3d, sel, BufferUsage::Activations).unwrap();
            let gu_t = ctx.tensor(gu).unwrap().clone();
            let gate = ctx.view_3d(gu, ff as i64, gu_t.ne[1], gu_t.ne[2], gu_t.nb[1], gu_t.nb[2], 0).unwrap();
            let up = ctx.view_3d(gu, ff as i64, gu_t.ne[1], gu_t.ne[2], gu_t.nb[1], gu_t.nb[2], ff * 4).unwrap();
            let hidden = ctx.glu_split(gate, up, GluOp::Swiglu, BufferUsage::Activations).unwrap();
            let experts = ctx.mul_mat_id(dn_w, hidden, sel, BufferUsage::Activations).unwrap();
            let weighted = ctx.binary_like_a(Op::Mul, experts, weights, BufferUsage::Activations).unwrap();
            let wt = ctx.tensor(weighted).unwrap().clone();
            let mut moe_out = ctx.view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], 0).unwrap();
            for slot in 1..top_k {
                let v = ctx.view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], slot * wt.nb[1]).unwrap();
                moe_out = ctx.binary_like_a(Op::Add, moe_out, v, BufferUsage::Activations).unwrap();
            }

            let mut graph = Graph::new();
            graph.build_forward_expand(&ctx, topk_out).unwrap();
            graph.build_forward_expand(&ctx, moe_out).unwrap();
            let pinned = [topk_out, sel_full, moe_out];
            let session = runtime.create_raw_graph_session(&ctx, &graph, &pinned).expect("vk moe session");
            let out = session.execute(&ctx, &[], &pinned).expect("vk moe execute");

            let mut want_ids = vec![0i32; m * top_k];
            let mut want_w = vec![0f32; m * top_k];
            for tok in 0..m {
                let xv = &x_vec[tok * k..(tok + 1) * k];
                let mut l = vec![0f32; n_experts];
                for e in 0..n_experts {
                    let rw = &router_deq[e * k..(e + 1) * k];
                    l[e] = rw.iter().zip(xv).map(|(a, b)| (*a as f64) * (*b as f64)).sum::<f64>() as f32;
                }
                let mx = l.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let exps: Vec<f32> = l.iter().map(|&v| (v - mx).exp()).collect();
                let sm: f32 = exps.iter().sum();
                let probs_v: Vec<f32> = exps.iter().map(|&v| v / sm).collect();
                let mut idx: Vec<usize> = (0..n_experts).collect();
                idx.sort_by(|&a, &b| probs_v[b].total_cmp(&probs_v[a]).then_with(|| a.cmp(&b)));
                let sel_sm: f32 = idx[..top_k].iter().map(|&i| probs_v[i]).sum::<f32>().max(6.103_515_6e-5);
                for s in 0..top_k {
                    want_ids[tok * top_k + s] = idx[s] as i32;
                    want_w[tok * top_k + s] = probs_v[idx[s]] / sel_sm;
                }
            }
            assert_eq!(as_i32(&out[&topk_out]), want_ids, "vk topk m={m}");
            let got_sf = as_i32(&out[&sel_full]);
            for tok in 0..m {
                assert_eq!(&got_sf[tok * n_experts..tok * n_experts + top_k], &want_ids[tok * top_k..(tok + 1) * top_k], "vk argsort m={m} tok={tok}");
            }
            let gu_out = cpu_mul_mat_id(&gu_deq, &x_vec, &want_ids, k, 2 * ff, 1, top_k, m, top_k);
            let mut act_hidden = vec![0f32; m * top_k * ff];
            for p in 0..m * top_k {
                for j in 0..ff {
                    let g = gu_out[p * 2 * ff + j];
                    let u = gu_out[p * 2 * ff + ff + j];
                    act_hidden[p * ff + j] = (g / (1.0 + (-g).exp())) * u;
                }
            }
            let dn_out = cpu_mul_mat_id(&dn_deq, &act_hidden, &want_ids, ff, k, top_k, top_k, m, top_k);
            let mut want_out = vec![0f32; m * k];
            for tok in 0..m {
                for d in 0..k {
                    let mut s = 0.0f32;
                    for slot in 0..top_k {
                        s += dn_out[(tok * top_k + slot) * k + d] * want_w[tok * top_k + slot];
                    }
                    want_out[tok * k + d] = s;
                }
            }
            assert_close(&format!("vk qwen35 MoE FFN m={m}"), &as_f32(&out[&moe_out]), &want_out, 5e-3, 5e-3);
        }
    }
}
