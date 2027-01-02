use super::*;
use makepad_shader::shader_ir::IrStage;
use makepad_shader::shader_ir_draw::{build_sass_entries_from_ir, merge_draw_ir};
use pipeline::{DescriptorSetLayout, DrawBindPlan, DrawSampler, ParamCopy, PipelineLayout, ShaderCache, ShaderModule};
use slab::{Kind, Slab};
use std::collections::BTreeMap;

/// Combine the permitted buffer uses with `|`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferUsage(u8);

impl BufferUsage {
    pub const TRANSFER_SRC: Self = Self(1);
    pub const TRANSFER_DST: Self = Self(2);
    pub const STORAGE: Self = Self(4);
    pub const UNIFORM: Self = Self(8);
    pub const VERTEX: Self = Self(16);
    pub const INDEX: Self = Self(32);
}

impl std::ops::BitOr for BufferUsage {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageUsage(u8);

impl ImageUsage {
    pub const TRANSFER_SRC: Self = Self(1);
    pub const TRANSFER_DST: Self = Self(2);
    pub const COLOR_ATTACHMENT: Self = Self(4);
    pub const DEPTH_ATTACHMENT: Self = Self(8);
    pub const SAMPLED: Self = Self(16);

    fn contains(self, usage: Self) -> bool { self.0 & usage.0 == usage.0 }
}

impl std::ops::BitOr for ImageUsage {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ImageCreateInfo {
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    /// Bytes per row, or the smallest fitting pitch aligned to at least 256 bytes.
    pub row_pitch: Option<u32>,
    pub usage: ImageUsage,
    pub samples: Samples,
}

#[derive(Clone, Debug)]
pub struct GraphicsPipelineDesc {
    pub vertex_module: Handle,
    pub vertex_entry: String,
    pub fragment_module: Handle,
    pub fragment_entry: String,
    pub layout: Handle,
    pub vertex_layout: DrawVertexLayout,
    pub cull: Cull,
    pub front_ccw: bool,
    pub depth_test: bool,
    pub depth_write: bool,
    pub depth_compare: CompareOp,
    pub blend: Blend,
    pub samples: Samples,
    pub alpha_to_coverage: bool,
}

struct DeviceMemory {
    gpu: GpuMem,
    size: u64,
}

struct Resource {
    binding: Option<(Handle, u64)>,
    size: u64,
    kind: ResourceKind,
}

enum ResourceKind {
    Buffer(BufferUsage),
    Image { width: u32, height: u32, format: ImageFormat, row_pitch: u32, usage: ImageUsage, samples: Samples },
    Sampler(SamplerCreateInfo),
}

#[derive(Clone, Copy)]
struct Region {
    mem: MemId,
    off: u64,
    va: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorWrite {
    Buffer { binding: u32, buffer: Handle, offset: u64, range: u64 },
    Image { binding: u32, image: Handle, sampler: Handle },
    SampledImage { binding: u32, image: Handle },
    Sampler { binding: u32, sampler: Handle },
}

enum Descriptor {
    Buffer(Region, u64),
    Image(Target, SamplerCreateInfo),
    SampledImage(Target),
    Sampler(SamplerCreateInfo),
}

struct DescriptorSet {
    layout: Handle,
    entries: Vec<Option<DescriptorWrite>>,
}

struct Pipeline {
    layout: Handle,
    stages: Stages,
}

enum Stages {
    Compute { kernel: KernelId, plan: BindPlan },
    Graphics { prog: DrawProgId, plan: DrawBindPlan, state: DrawState },
}

struct BoundSet {
    set: Handle,
    offsets: Vec<u32>,
}

struct Parameters {
    bytes: Vec<u8>,
    // Live set and resource handles for each recorded binding, including
    // the two independently destroyable halves of a combined descriptor.
    bindings: Vec<(Handle, Handle)>,
}

impl Parameters {
    fn new(size: usize, slots: usize, copies: &[ParamCopy], push: &[u8]) -> Self {
        let mut bytes = vec![0; size];
        for copy in copies {
            let src = &push[copy.vk_off..copy.vk_off + copy.len];
            bytes[copy.param_off..copy.param_off + copy.len].copy_from_slice(src);
        }
        Self { bytes, bindings: Vec::with_capacity(slots) }
    }
}

struct Draw {
    pipeline: Handle,
    state: DrawState,
    params: Parameters,
    vertex: Vec<VertexBind>,
    textures: Vec<TextureBind>,
    index: Option<IndexBind>,
    buffers: [Option<Handle>; 3],
    count: u32,
    instances: u32,
    first: u32,
    base_vertex: i32,
    first_instance: u32,
}

#[derive(Clone, Copy)]
enum Direction {
    ToImage,
    FromImage,
}

enum Recorded {
    Copy { src: Handle, src_off: u64, dst: Handle, dst_off: u64, len: u64 },
    Fill { dst: Handle, off: u64, len: u64, word: u32 },
    Write { dst: Handle, off: u64, data: Arc<[u8]> },
    Dispatch { pipeline: Handle, params: Parameters, groups: [u32; 3] },
    BeginPass { color: Handle, depth: Option<Handle>, clear: Clear, resolve: Option<Resolve<Handle>> },
    Draw(Box<Draw>),
    EndPass,
    CopyImage { dir: Direction, image: Handle, rect: [u32; 4], buffer: Handle, off: u64, row_pitch: u32 },
    ImageToImage { src: Handle, dst: Handle, op: ImageOp, region: ImageRegion },
    Barrier,
}

#[derive(Default, PartialEq)]
enum State {
    #[default]
    Initial,
    Recording,
    Executable,
}

#[derive(Clone, Copy)]
struct Attachments {
    color: Handle,
    depth: Option<Handle>,
    resolve: Option<Resolve<Handle>>,
}

#[derive(Default)]
struct CommandBuffer {
    state: State,
    pipeline: Option<Handle>,
    sets: Vec<Option<BoundSet>>,
    push: Vec<u8>,
    pass: Option<Attachments>,
    viewport: Option<[f32; 6]>,
    scissor: Option<[u32; 4]>,
    vertex: [Option<(Handle, u64, u32)>; 2],
    index: Option<(Handle, u64, IndexType)>,
    // Change points in allocation order. An entry names the last command
    // writing this span, so overlapping aliases resolve to the same bytes.
    writes: BTreeMap<(u32, u64), Option<(usize, u64)>>,
    commands: Vec<Recorded>,
}

impl CommandBuffer {
    fn note_write(&mut self, mem: MemId, off: u64, len: u64) {
        let start = (mem.0, off);
        let end = (mem.0, off + len);
        let resume = self.writes.range((mem.0, 0)..=end).next_back().and_then(|(_, &v)| v);
        while let Some((&at, _)) = self.writes.range(start..end).next() {
            self.writes.remove(&at);
        }
        self.writes.insert(start, Some((self.commands.len(), off)));
        self.writes.insert(end, resume);
    }

    /// Snapshot a uniform at recording time. Earlier inline updates and fills
    /// override host memory. GPU-only copy results require a completed submit.
    fn read_uniform(&self, ctx: &impl GpuContext, mem: MemId, off: u64, dst: &mut [u8]) -> Result<(), GpuError> {
        let mut source = self.writes.range((mem.0, 0)..=(mem.0, off)).next_back().and_then(|(_, &v)| v);
        let end = off + dst.len() as u64;
        let mut at = off;
        let changes = self.writes.range((mem.0, off + 1)..(mem.0, end)).map(|(&(_, at), &v)| (at, v));
        for (next, change) in changes.chain([(end, None)]) {
            let bytes = &mut dst[(at - off) as usize..(next - off) as usize];
            if let Some((index, start)) = source {
                match &self.commands[index] {
                    Recorded::Write { data, .. } => {
                        bytes.copy_from_slice(&data[(at - start) as usize..(next - start) as usize]);
                    }
                    Recorded::Fill { word, .. } => {
                        for chunk in bytes.chunks_exact_mut(4) { chunk.copy_from_slice(&word.to_le_bytes()); }
                    }
                    _ => return Err(GpuError::Unsupported),
                }
            } else {
                ctx.read_host(mem, at, bytes)?;
            }
            source = change;
            at = next;
        }
        Ok(())
    }

    fn recording(&mut self) -> Result<&mut Self, GpuError> {
        if self.state != State::Recording { return Err(GpuError::InvalidHandle) }
        Ok(self)
    }

    fn outside_pass(&mut self) -> Result<&mut Self, GpuError> {
        if self.pass.is_some() { return Err(GpuError::InvalidHandle) }
        self.recording()
    }
}

struct Fence {
    sequence: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Submitted(u64),
    RingFull,
}

/// Per-context object tables. One GPU worker owns the entire executor.
pub struct VkExec<C: GpuContext> {
    ctx: C,
    isa: Arc<dyn IsaBackend>,
    memory: Slab<DeviceMemory>,
    resources: Slab<Resource>,
    cache: ShaderCache,
    shaders: Slab<ShaderModule>,
    set_layouts: Slab<DescriptorSetLayout>,
    layouts: Slab<PipelineLayout>,
    sets: Slab<DescriptorSet>,
    pipelines: Slab<Pipeline>,
    commands: Slab<CommandBuffer>,
    fences: Slab<Fence>,
    submitted: u64,
    done: u64,
    lost: Option<Fault>,
}

impl<C: GpuContext> VkExec<C> {
    pub fn new(ctx: C, isa: Arc<dyn IsaBackend>) -> Self {
        Self {
            ctx,
            isa,
            memory: Slab::new(Kind::Memory),
            resources: Slab::new(Kind::Buffer),
            cache: ShaderCache::default(),
            shaders: Slab::new(Kind::Shader),
            set_layouts: Slab::new(Kind::SetLayout),
            layouts: Slab::new(Kind::PipelineLayout),
            sets: Slab::new(Kind::Set),
            pipelines: Slab::new(Kind::Pipeline),
            commands: Slab::new(Kind::Commands),
            fences: Slab::new(Kind::Fence),
            submitted: 0,
            done: 0,
            lost: None,
        }
    }

    pub fn context(&self) -> &C { &self.ctx }

    pub(super) fn set_shader_pool(&mut self, pool: Option<ShaderPool>) {
        self.cache.pool = pool;
    }

    pub(super) fn stop_with(&mut self, stop: Arc<AtomicBool>) { self.ctx.stop_with(stop) }

    fn check_live(&self) -> Result<(), GpuError> {
        if let Some(fault) = self.lost { return Err(GpuError::ContextLost(fault)) }
        Ok(())
    }

    pub fn allocate_memory(&mut self, len: u64, align: u64, place: Placement) -> Result<Handle, GpuError> {
        self.check_live()?;
        if len == 0 { return Err(GpuError::OutOfBounds) }
        check_alignment(0, align)?;
        let budget = self.ctx.budget();
        if len > budget.cap.saturating_sub(budget.used) { return Err(GpuError::BudgetExceeded) }
        let align = align.max(self.ctx.caps().allocation_alignment());
        let gpu = self.ctx.alloc(len, align, place)?;
        let result = if gpu.len < len || gpu.va.checked_add(len).is_none() {
            Err(GpuError::OutOfBounds)
        } else if place == Placement::HostVisible && self.ctx.host_len(gpu).is_none_or(|size| size < len) {
            Err(GpuError::Unsupported)
        } else {
            check_alignment(gpu.va, align).and_then(|_| self.memory.insert(DeviceMemory { gpu, size: len }))
        };
        if result.is_err() { self.ctx.free(gpu.id, self.submitted); }
        result
    }

    pub fn memory_info(&self, memory: Handle) -> Result<GpuMem, GpuError> {
        Ok(self.memory.get(memory)?.gpu)
    }

    pub fn free_memory(&mut self, memory: Handle) -> Result<(), GpuError> {
        let mem = self.memory.remove(memory)?;
        self.ctx.free(mem.gpu.id, self.submitted);
        Ok(())
    }

    pub(super) fn host_range(&self, memory: Handle, off: u64, len: usize) -> Result<MemId, GpuError> {
        self.check_live()?;
        let mem = self.memory.get(memory)?;
        if self.ctx.host_len(mem.gpu).is_none() { return Err(GpuError::Unsupported) }
        check_range(off, len as u64, mem.size)?;
        Ok(mem.gpu.id)
    }

    pub fn read_memory(&self, memory: Handle, off: u64, dst: &mut [u8]) -> Result<(), GpuError> {
        self.ctx.read_host(self.host_range(memory, off, dst.len())?, off, dst)
    }

    pub fn write_memory(&mut self, memory: Handle, off: u64, data: &[u8]) -> Result<(), GpuError> {
        let mem = self.host_range(memory, off, data.len())?;
        self.ctx.write_host(mem, off, data)
    }

    pub fn create_buffer(&mut self, size: u64, usage: BufferUsage) -> Result<Handle, GpuError> {
        if size == 0 { return Err(GpuError::OutOfBounds) }
        self.resources.insert(Resource { binding: None, size, kind: ResourceKind::Buffer(usage) })
    }

    pub fn create_image(&mut self, info: ImageCreateInfo) -> Result<Handle, GpuError> {
        self.check_live()?;
        let ImageCreateInfo { width, height, format, row_pitch, usage, samples } = info;
        if width == 0 || height == 0 { return Err(GpuError::OutOfBounds) }
        let texel = format.bytes_per_texel();
        let row = width.checked_mul(texel * samples.count()).ok_or(GpuError::OutOfBounds)?;
        let row_pitch = row_pitch.or_else(|| self.ctx.caps().image_pitch(width, format, samples)).ok_or(GpuError::OutOfBounds)?;
        if row_pitch < row { return Err(GpuError::OutOfBounds) }
        check_alignment(row_pitch.into(), texel.into())?;
        let color = usage.contains(ImageUsage::COLOR_ATTACHMENT);
        let depth = usage.contains(ImageUsage::DEPTH_ATTACHMENT);
        let sampled = usage.contains(ImageUsage::SAMPLED);
        let caps = self.ctx.caps().images;
        let supported = match format {
            ImageFormat::Rgba8 | ImageFormat::Bgra8 => !depth,
            ImageFormat::Rgba16F => !depth && (caps.half_float || !(color || sampled)),
            ImageFormat::D32F => !color && !sampled && (caps.depth || !depth),
        };
        if !supported || samples != Samples::One && (sampled || !(color || depth) || !caps.multisample) {
            return Err(GpuError::Unsupported)
        }
        if color { self.ctx.prepare_graphics()?; }
        let kind = ResourceKind::Image { width, height, format, row_pitch, usage, samples };
        let size = u64::from(row_pitch) * u64::from(height);
        self.resources.insert(Resource { binding: None, size, kind })
    }

    fn bind_memory(&mut self, handle: Handle, memory: Handle, offset: u64, image: bool) -> Result<(), GpuError> {
        let resource = self.resources.get_mut(handle)?;
        if resource.binding.is_some() || !matches!((&resource.kind, image),
            (ResourceKind::Buffer(_), false) | (ResourceKind::Image { .. }, true)) {
            return Err(GpuError::InvalidHandle)
        }
        let mem = self.memory.get(memory)?;
        let caps = self.ctx.caps();
        check_alignment(offset, if image { caps.allocation_alignment() } else { caps.buffer_alignment })?;
        check_range(offset, resource.size, mem.size)?;
        resource.binding = Some((memory, offset));
        Ok(())
    }

    pub fn bind_buffer_memory(&mut self, buffer: Handle, memory: Handle, offset: u64) -> Result<(), GpuError> {
        self.bind_memory(buffer, memory, offset, false)
    }

    pub fn bind_image_memory(&mut self, image: Handle, memory: Handle, offset: u64) -> Result<(), GpuError> {
        self.bind_memory(image, memory, offset, true)
    }

    pub fn destroy_buffer(&mut self, buffer: Handle) -> Result<(), GpuError> {
        let ResourceKind::Buffer(_) = self.resources.get(buffer)?.kind else { return Err(GpuError::InvalidHandle) };
        self.resources.remove(buffer)?;
        Ok(())
    }

    pub fn destroy_image(&mut self, image: Handle) -> Result<(), GpuError> {
        let ResourceKind::Image { .. } = self.resources.get(image)?.kind else { return Err(GpuError::InvalidHandle) };
        self.resources.remove(image)?;
        Ok(())
    }

    pub fn create_sampler(&mut self, info: SamplerCreateInfo) -> Result<Handle, GpuError> {
        self.check_live()?;
        self.resources.insert(Resource { binding: None, size: 0, kind: ResourceKind::Sampler(info) })
    }

    fn sampler(&self, sampler: Handle) -> Result<SamplerCreateInfo, GpuError> {
        let ResourceKind::Sampler(info) = self.resources.get(sampler)?.kind else {
            return Err(GpuError::InvalidHandle)
        };
        Ok(info)
    }

    pub fn destroy_sampler(&mut self, sampler: Handle) -> Result<(), GpuError> {
        self.sampler(sampler)?;
        self.resources.remove(sampler)?;
        Ok(())
    }

    fn target(&self, image: Handle, required: ImageUsage) -> Result<Target, GpuError> {
        let resource = self.resources.get(image)?;
        let ResourceKind::Image { width, height, format, row_pitch, usage, samples } = resource.kind else {
            return Err(GpuError::InvalidHandle)
        };
        if !usage.contains(required) { return Err(GpuError::Unsupported) }
        let (memory, offset) = resource.binding.ok_or(GpuError::InvalidHandle)?;
        Ok(Target { mem: self.memory.get(memory)?.gpu.id, offset, width, height, row_pitch, format, samples })
    }

    fn backing(&self, buffer: Handle) -> Result<(&Resource, &DeviceMemory, u64), GpuError> {
        let buf = self.resources.get(buffer)?;
        let ResourceKind::Buffer(_) = buf.kind else { return Err(GpuError::InvalidHandle) };
        let (memory, base) = buf.binding.ok_or(GpuError::InvalidHandle)?;
        Ok((buf, self.memory.get(memory)?, base))
    }

    fn region(&self, buffer: Handle, offset: u64, len: u64, usage: BufferUsage) -> Result<Region, GpuError> {
        let (buf, mem, base) = self.backing(buffer)?;
        if !matches!(buf.kind, ResourceKind::Buffer(flags) if flags.0 & usage.0 != 0) {
            return Err(GpuError::Unsupported)
        }
        if len == 0 { return Err(GpuError::OutOfBounds) }
        check_range(offset, len, buf.size)?;
        // Bind and allocation checked both containing spans, including the VA end.
        let off = base + offset;
        Ok(Region { mem: mem.gpu.id, off, va: mem.gpu.va + off })
    }

    pub fn create_shader_module(&mut self, words: &[u32]) -> Result<Handle, GpuError> {
        let module = self.cache.parse(words)?;
        self.shaders.insert(module)
    }

    pub fn destroy_shader_module(&mut self, shader: Handle) -> Result<(), GpuError> {
        self.cache.release(self.shaders.remove(shader)?);
        Ok(())
    }

    pub fn create_descriptor_set_layout(&mut self, bindings: &[DescriptorBinding]) -> Result<Handle, GpuError> {
        let mut bindings = bindings.to_vec();
        bindings.sort_unstable_by_key(|b| b.binding);
        if bindings.windows(2).any(|pair| pair[0].binding == pair[1].binding) {
            return Err(GpuError::InvalidHandle)
        }
        self.set_layouts.insert(DescriptorSetLayout { bindings })
    }

    pub fn destroy_descriptor_set_layout(&mut self, layout: Handle) -> Result<(), GpuError> {
        self.set_layouts.remove(layout)?;
        Ok(())
    }

    pub fn create_pipeline_layout(&mut self, sets: &[Handle], push: Option<PushRange>) -> Result<Handle, GpuError> {
        for &set in sets { self.set_layouts.get(set)?; }
        if let Some(range) = push {
            if range.size == 0 { return Err(GpuError::OutOfBounds) }
            check_alignment((range.offset | range.size).into(), 4)?;
            check_range(range.offset.into(), range.size.into(), self.ctx.caps().max_push_bytes.into())?;
        }
        self.layouts.insert(PipelineLayout { sets: sets.to_vec(), push })
    }

    pub fn destroy_pipeline_layout(&mut self, layout: Handle) -> Result<(), GpuError> {
        self.layouts.remove(layout)?;
        Ok(())
    }

    pub fn allocate_descriptor_set(&mut self, layout: Handle) -> Result<Handle, GpuError> {
        let count = self.set_layouts.get(layout)?.bindings.len();
        self.sets.insert(DescriptorSet { layout, entries: vec![None; count] })
    }

    pub fn free_descriptor_set(&mut self, set: Handle) -> Result<(), GpuError> {
        self.sets.remove(set)?;
        Ok(())
    }

    pub fn write_descriptor(&mut self, set: Handle, binding: u32, buffer: Handle, offset: u64, range: u64)
        -> Result<(), GpuError> {
        self.update_descriptor(set, DescriptorWrite::Buffer { binding, buffer, offset, range })
    }

    pub fn update_descriptor(&mut self, set: Handle, write: DescriptorWrite) -> Result<(), GpuError> {
        let layout = self.set_layouts.get(self.sets.get(set)?.layout)?;
        let binding = match write {
            DescriptorWrite::Buffer { binding, .. } | DescriptorWrite::Image { binding, .. }
            | DescriptorWrite::SampledImage { binding, .. } | DescriptorWrite::Sampler { binding, .. } => binding,
        };
        let index = layout.index(binding)?;
        self.descriptor(write, layout.bindings[index].ty, 0)?;
        self.sets.get_mut(set)?.entries[index] = Some(write);
        Ok(())
    }

    pub fn create_compute_pipeline(&mut self, layout: Handle, shader: Handle, entry: &str) -> Result<Handle, GpuError> {
        self.check_live()?;
        let pipeline = self.layouts.get(layout)?;
        let module = self.shaders.get(shader)?;
        let func = module.compute_entry(entry, self.ctx.caps())?;
        let isa = self.isa.clone();
        let parsed = module.parsed.clone();
        let (native, abi) = self.cache.compile(move || isa.compile_compute(&parsed.ir, func))?;
        let plan = BindPlan::build(&module.parsed, &abi, pipeline, &self.set_layouts, self.ctx.caps())?;
        let kernel = self.ctx.load_kernel_with_layout(&native, &abi)?;
        self.pipelines.insert(Pipeline { layout, stages: Stages::Compute { kernel, plan } })
    }

    pub fn create_graphics_pipeline(&mut self, desc: GraphicsPipelineDesc) -> Result<Handle, GpuError> {
        self.check_live()?;
        let caps = self.ctx.caps().images;
        if (desc.depth_test || desc.depth_write) && !caps.depth
            || (desc.samples != Samples::One || desc.alpha_to_coverage) && !caps.multisample {
            return Err(GpuError::Unsupported)
        }
        let layout = self.layouts.get(desc.layout)?;
        let vs = self.shaders.get(desc.vertex_module)?;
        let fs = self.shaders.get(desc.fragment_module)?;
        let vertex = vs.entry(IrStage::Vertex, &desc.vertex_entry)?;
        let fragment = fs.entry(IrStage::Fragment, &desc.fragment_entry)?;
        let mut link = merge_draw_ir(&vs.parsed.ir, vertex, &fs.parsed.ir, fragment).map_err(GpuError::ShaderError)?;
        let info = build_sass_entries_from_ir(&mut link.ir, link.vertex, link.fragment, &desc.vertex_layout)
            .map_err(GpuError::ShaderError)?;
        let plan = DrawBindPlan::build(&link, &info, &vs.parsed, &fs.parsed, layout, &self.set_layouts, self.ctx.caps())?;
        let isa = self.isa.clone();
        let native = self.cache.compile(move || isa.compile_draw(&link.ir, &info))?;
        let prog = self.ctx.load_draw(&native)?;
        let state = DrawState {
            viewport: [0.; 6], scissor: [0; 4], cull: desc.cull, front_ccw: desc.front_ccw,
            depth_test: desc.depth_test, depth_write: desc.depth_write, depth_compare: desc.depth_compare,
            blend: desc.blend, samples: desc.samples, alpha_to_coverage: desc.alpha_to_coverage,
        };
        self.pipelines.insert(Pipeline { layout: desc.layout, stages: Stages::Graphics { prog, plan, state } })
    }

    pub fn bind_plan(&self, pipeline: Handle) -> Result<&BindPlan, GpuError> {
        let Stages::Compute { plan, .. } = &self.pipelines.get(pipeline)?.stages else {
            return Err(GpuError::InvalidHandle)
        };
        Ok(plan)
    }

    pub fn destroy_pipeline(&mut self, pipeline: Handle) -> Result<(), GpuError> {
        self.pipelines.remove(pipeline)?;
        Ok(())
    }

    pub fn create_command_buffer(&mut self) -> Result<Handle, GpuError> {
        self.commands.insert(CommandBuffer::default())
    }

    pub fn destroy_command_buffer(&mut self, cmd: Handle) -> Result<(), GpuError> {
        self.commands.remove(cmd)?;
        Ok(())
    }

    /// Record a complete stream. A rejected stream leaves no executable prefix
    /// and the same command buffer can be recorded again.
    pub fn record(&mut self, cmd: Handle, commands: &[RecordCmd]) -> Result<(), GpuError> {
        self.begin(cmd)?;
        let result = commands.iter().try_for_each(|op| op.record(self, cmd)).and_then(|_| self.end(cmd));
        if result.is_err() { *self.commands.get_mut(cmd)? = CommandBuffer::default(); }
        result
    }

    pub fn begin(&mut self, cmd: Handle) -> Result<(), GpuError> {
        let cb = self.commands.get_mut(cmd)?;
        if cb.state == State::Recording { return Err(GpuError::InvalidHandle) }
        cb.commands.clear();
        cb.pipeline = None;
        cb.sets.clear();
        cb.push.clear();
        cb.pass = None;
        cb.viewport = None;
        cb.scissor = None;
        cb.vertex = [None; 2];
        cb.index = None;
        cb.state = State::Recording;
        Ok(())
    }

    pub fn bind_graphics_pipeline(&mut self, cmd: Handle, pipeline: Handle) -> Result<(), GpuError> {
        if !matches!(self.pipelines.get(pipeline)?.stages, Stages::Graphics { .. }) {
            return Err(GpuError::InvalidHandle)
        }
        self.bind_pipeline(cmd, pipeline)
    }

    pub fn bind_pipeline(&mut self, cmd: Handle, pipeline: Handle) -> Result<(), GpuError> {
        let pipe = self.pipelines.get(pipeline)?;
        let layout = self.layouts.get(pipe.layout)?;
        let cb = self.commands.get_mut(cmd)?.recording()?;
        let previous = cb.pipeline.and_then(|id| self.pipelines.get(id).ok());
        // Graphics and compute have independent bindings even when the
        // guest uses one layout for both. The decoder restores each point.
        if previous.is_none_or(|p| p.layout != pipe.layout
            || std::mem::discriminant(&p.stages) != std::mem::discriminant(&pipe.stages)) {
            cb.sets.clear();
            cb.sets.resize_with(layout.sets.len(), || None);
            cb.push.clear();
            cb.push.resize(layout.push.map_or(0, |p| (p.offset + p.size) as usize), 0);
        }
        cb.pipeline = Some(pipeline);
        Ok(())
    }

    fn descriptor(&self, write: DescriptorWrite, ty: DescriptorType, dynamic: u32) -> Result<Descriptor, GpuError> {
        match write {
            DescriptorWrite::Buffer { buffer, offset, range, .. } => {
                let usage = ty.buffer_usage()?;
                let off = offset.checked_add(u64::from(dynamic)).ok_or(GpuError::OutOfBounds)?;
                check_alignment(off, self.ctx.caps().buffer_alignment)?;
                Ok(Descriptor::Buffer(self.region(buffer, off, range, usage)?, range))
            }
            DescriptorWrite::Image { image, sampler, .. } => {
                if ty != DescriptorType::CombinedImageSampler { return Err(GpuError::Unsupported) }
                Ok(Descriptor::Image(self.target(image, ImageUsage::SAMPLED)?, self.sampler(sampler)?))
            }
            DescriptorWrite::SampledImage { image, .. } => {
                if ty != DescriptorType::SampledImage { return Err(GpuError::Unsupported) }
                Ok(Descriptor::SampledImage(self.target(image, ImageUsage::SAMPLED)?))
            }
            DescriptorWrite::Sampler { sampler, .. } => {
                if ty != DescriptorType::Sampler { return Err(GpuError::Unsupported) }
                Ok(Descriptor::Sampler(self.sampler(sampler)?))
            }
        }
    }

    /// Dynamic offsets follow increasing set number, then increasing binding number.
    /// Install the new bindings together only after every offset has been checked.
    pub fn bind_descriptor_sets(&mut self, cmd: Handle, first: u32, sets: &[Handle], dynamic: &[u32])
        -> Result<(), GpuError> {
        let cb = self.commands.get_mut(cmd)?.recording()?;
        let pipeline = self.pipelines.get(cb.pipeline.ok_or(GpuError::InvalidHandle)?)?;
        let layout = self.layouts.get(pipeline.layout)?;
        let first = first as usize;
        check_range(first as u64, sets.len() as u64, layout.sets.len() as u64)?;
        let mut offsets = dynamic.iter();
        let mut bound = Vec::with_capacity(sets.len());
        for (i, &id) in sets.iter().enumerate() {
            let set = self.sets.get(id)?;
            if set.layout != layout.sets[first + i] { return Err(GpuError::InvalidHandle) }
            let bindings = &self.set_layouts.get(set.layout)?.bindings;
            let mut values = Vec::with_capacity(bindings.len());
            for (binding, entry) in bindings.iter().zip(&set.entries) {
                let value = if binding.ty.dynamic() {
                    let value = *offsets.next().ok_or(GpuError::OutOfBounds)?;
                    check_alignment(value.into(), self.ctx.caps().buffer_alignment)?;
                    value
                } else { 0 };
                if let Some(desc) = entry {
                    self.descriptor(*desc, binding.ty, value)?;
                } else if binding.ty.dynamic() {
                    return Err(GpuError::InvalidHandle)
                }
                values.push(value);
            }
            bound.push(BoundSet { set: id, offsets: values });
        }
        if offsets.next().is_some() { return Err(GpuError::OutOfBounds) }
        let cb = self.commands.get_mut(cmd)?;
        for (dst, set) in cb.sets[first..].iter_mut().zip(bound) { *dst = Some(set); }
        Ok(())
    }

    pub fn push_constants(&mut self, cmd: Handle, offset: u32, data: &[u8]) -> Result<(), GpuError> {
        let cb = self.commands.get_mut(cmd)?.recording()?;
        let pipeline = self.pipelines.get(cb.pipeline.ok_or(GpuError::InvalidHandle)?)?;
        let push = self.layouts.get(pipeline.layout)?.push.ok_or(GpuError::OutOfBounds)?;
        if data.is_empty() { return Err(GpuError::OutOfBounds) }
        let len = u32::try_from(data.len()).map_err(|_| GpuError::OutOfBounds)?;
        check_alignment((offset | len).into(), 4)?;
        push.check(offset, len)?;
        cb.push[offset as usize..(offset + len) as usize].copy_from_slice(data);
        Ok(())
    }

    fn resolve_descriptor(&self, cb: &CommandBuffer, set: usize, index: usize, params: &mut Parameters)
        -> Result<Descriptor, GpuError> {
        let bound = cb.sets.get(set).and_then(Option::as_ref).ok_or(GpuError::InvalidHandle)?;
        let set = self.sets.get(bound.set)?;
        let ty = self.set_layouts.get(set.layout)?.bindings[index].ty;
        let write = set.entries[index].ok_or(GpuError::InvalidHandle)?;
        let desc = self.descriptor(write, ty, bound.offsets[index])?;
        match write {
            DescriptorWrite::Buffer { buffer, .. } => params.bindings.push((bound.set, buffer)),
            DescriptorWrite::SampledImage { image, .. } => params.bindings.push((bound.set, image)),
            DescriptorWrite::Sampler { sampler, .. } => params.bindings.push((bound.set, sampler)),
            DescriptorWrite::Image { image, sampler, .. } => {
                params.bindings.extend([(bound.set, image), (bound.set, sampler)]);
            }
        }
        Ok(desc)
    }

    /// Snapshot descriptor addresses, runtime array lengths and push values for this dispatch.
    /// Keep the source handles so stale allocations cannot reach a subsequent submit.
    pub fn dispatch(&mut self, cmd: Handle, groups: [u32; 3]) -> Result<(), GpuError> {
        let cb = self.commands.get(cmd)?;
        if cb.state != State::Recording || cb.pass.is_some() { return Err(GpuError::InvalidHandle) }
        let pipeline = cb.pipeline.ok_or(GpuError::InvalidHandle)?;
        let pipe = self.pipelines.get(pipeline)?;
        let Stages::Compute { plan, .. } = &pipe.stages else { return Err(GpuError::InvalidHandle) };
        self.layouts.get(pipe.layout)?;
        if groups.iter().zip(self.ctx.caps().max_groups).any(|(&n, max)| n > max) {
            return Err(GpuError::OutOfBounds)
        }
        let mut params = Parameters::new(plan.param_size, plan.slots.len(), &plan.push, &cb.push);
        let mut writes = Vec::new();
        for slot in &plan.slots {
            let Descriptor::Buffer(region, range) = self.resolve_descriptor(cb, slot.set, slot.index, &mut params)?
                else { return Err(GpuError::Unsupported) };
            check_alignment(region.va, slot.alignment)?;
            if slot.writable && !groups.contains(&0) { writes.push((region, range)); }
            params.bytes[slot.param_off..slot.param_off + 8].copy_from_slice(&region.va.to_le_bytes());
            if let Some(length) = &slot.length {
                let bytes = range.checked_sub(length.array_byte_offset.into()).ok_or(GpuError::OutOfBounds)?;
                let count = u32::try_from(bytes / u64::from(length.elem_stride)).map_err(|_| GpuError::OutOfBounds)?;
                params.bytes[length.param_off..length.param_off + 4].copy_from_slice(&count.to_le_bytes());
            }
        }
        let cb = self.commands.get_mut(cmd)?;
        for (region, len) in writes { cb.note_write(region.mem, region.off, len); }
        cb.commands.push(Recorded::Dispatch { pipeline, params, groups });
        Ok(())
    }

    pub fn begin_render_pass(&mut self, cmd: Handle, color: Handle, depth: Option<Handle>, clear: Clear)
        -> Result<(), GpuError> {
        self.begin_resolve_pass(cmd, color, depth, clear, None)
    }

    /// The end of the pass writes the resolve targets, whose old texels are lost.
    pub fn begin_resolve_pass(&mut self, cmd: Handle, color: Handle, depth: Option<Handle>, clear: Clear,
        resolve: Option<Resolve<Handle>>) -> Result<(), GpuError> {
        self.commands.get_mut(cmd)?.outside_pass()?;
        let begin = Recorded::BeginPass { color, depth, clear, resolve };
        let Cmd::BeginPass { color: target, depth: z, resolve: to, .. } = self.translate(&begin)? else {
            return Err(GpuError::InvalidHandle)
        };
        let cb = self.commands.get_mut(cmd)?;
        let resolved = to.map_or([None; 2], |r| [r.color, r.depth]);
        for attachment in [Some(target), z].into_iter().chain(resolved).flatten() {
            cb.note_write(attachment.mem, attachment.offset, attachment.byte_len()?);
        }
        cb.pass = Some(Attachments { color, depth, resolve });
        cb.commands.push(begin);
        Ok(())
    }

    pub fn end_render_pass(&mut self, cmd: Handle) -> Result<(), GpuError> {
        let cb = self.commands.get_mut(cmd)?.recording()?;
        cb.pass.take().ok_or(GpuError::InvalidHandle)?;
        cb.commands.push(Recorded::EndPass);
        Ok(())
    }

    pub fn set_viewport(&mut self, cmd: Handle, viewport: [f32; 6]) -> Result<(), GpuError> {
        let [x, y, w, h, near, far] = viewport;
        // Vulkan 1.1 uses a negative height to reverse the Y transform.
        if !viewport.into_iter().all(f32::is_finite) || !(x + w).is_finite() || !(y + h).is_finite()
            || w <= 0. || h == 0.
            || !(0.0..=1.0).contains(&near) || !(0.0..=1.0).contains(&far) {
            return Err(GpuError::OutOfBounds)
        }
        self.commands.get_mut(cmd)?.recording()?.viewport = Some(viewport);
        Ok(())
    }

    pub fn set_scissor(&mut self, cmd: Handle, scissor: [u32; 4]) -> Result<(), GpuError> {
        let [x, y, w, h] = scissor;
        if x.checked_add(w).is_none() || y.checked_add(h).is_none() { return Err(GpuError::OutOfBounds) }
        self.commands.get_mut(cmd)?.recording()?.scissor = Some(scissor);
        Ok(())
    }

    /// The draw bridge has two streams, per-vertex at 0 and per-instance at 1.
    pub fn bind_vertex_buffers(&mut self, cmd: Handle, first_binding: u32, bindings: &[(Handle, u64, u32)])
        -> Result<(), GpuError> {
        let mut vertex = self.commands.get_mut(cmd)?.recording()?.vertex;
        check_range(first_binding.into(), bindings.len() as u64, vertex.len() as u64)?;
        for (slot, &binding) in vertex[first_binding as usize..].iter_mut().zip(bindings) {
            let (buffer, off, stride) = binding;
            check_alignment(off | u64::from(stride), 4)?;
            if stride == 0 { return Err(GpuError::OutOfBounds) }
            self.region(buffer, off, 4, BufferUsage::VERTEX)?;
            *slot = Some(binding);
        }
        self.commands.get_mut(cmd)?.vertex = vertex;
        Ok(())
    }

    pub fn bind_index_buffer(&mut self, cmd: Handle, buffer: Handle, offset: u64, ty: IndexType)
        -> Result<(), GpuError> {
        check_alignment(offset, ty.byte_len())?;
        self.region(buffer, offset, ty.byte_len(), BufferUsage::INDEX)?;
        self.commands.get_mut(cmd)?.recording()?.index = Some((buffer, offset, ty));
        Ok(())
    }

    pub fn draw(&mut self, cmd: Handle, vertex_count: u32, instance_count: u32, first_vertex: u32,
        first_instance: u32) -> Result<(), GpuError> {
        self.record_draw(cmd, vertex_count, instance_count, first_vertex, None, first_instance)
    }

    pub fn draw_indexed(&mut self, cmd: Handle, index_count: u32, instance_count: u32, first_index: u32,
        vertex_offset: i32, first_instance: u32) -> Result<(), GpuError> {
        self.record_draw(cmd, index_count, instance_count, first_index, Some(vertex_offset), first_instance)
    }

    fn record_draw(&mut self, cmd: Handle, count: u32, instances: u32, first: u32, base_vertex: Option<i32>,
        first_instance: u32) -> Result<(), GpuError> {
        let cb = self.commands.get(cmd)?;
        let Attachments { color, depth, resolve } = cb.pass.ok_or(GpuError::InvalidHandle)?;
        let color = self.target(color, ImageUsage::COLOR_ATTACHMENT)?;
        let pipeline = cb.pipeline.ok_or(GpuError::InvalidHandle)?;
        let pipe = self.pipelines.get(pipeline)?;
        self.layouts.get(pipe.layout)?;
        let Stages::Graphics { plan, state, .. } = &pipe.stages else { return Err(GpuError::InvalidHandle) };
        if (state.depth_test || state.depth_write) && depth.is_none() { return Err(GpuError::InvalidHandle) }
        if state.samples != color.samples { return Err(GpuError::Unsupported) }
        let mut state = *state;
        state.viewport = cb.viewport.unwrap_or([0., 0., color.width as f32, color.height as f32, 0., 1.]);
        state.scissor = cb.scissor.unwrap_or([0, 0, color.width, color.height]);

        if first.checked_add(count.saturating_sub(1)).is_none()
            || first_instance.checked_add(instances.saturating_sub(1)).is_none() {
            return Err(GpuError::OutOfBounds)
        }
        let mut buffers = [None; 3];
        let index = if base_vertex.is_some() {
            let (buffer, off, ty) = cb.index.ok_or(GpuError::InvalidHandle)?;
            let bytes = (u64::from(first) + u64::from(count)) * ty.byte_len();
            let region = self.region(buffer, off, bytes.max(ty.byte_len()), BufferUsage::INDEX)?;
            buffers[2] = Some(buffer);
            Some(IndexBind { mem: region.mem, offset: region.off, ty })
        } else { None };
        let mut vertex = Vec::new();
        for (i, record) in plan.record_bytes.into_iter().enumerate() {
            if record == 0 { continue }
            let (buffer, off, stride) = cb.vertex[i].ok_or(GpuError::InvalidHandle)?;
            let region = self.region(buffer, off, record.into(), BufferUsage::VERTEX)?;
            let len = self.resources.get(buffer)?.size - off;
            let bind = VertexBind { mem: region.mem, offset: region.off, stride, len };
            // The index values may live only on the GPU. Its fetch limit is
            // the bound buffer's end, even when it shares a larger allocation.
            let (start, n) = if i == 1 { (first_instance, instances) }
                else if index.is_some() { (0, 1) } else { (first, count) };
            bind.check_range(start, n, record)?;
            buffers[i] = Some(buffer);
            vertex.push(bind);
        }

        let slots = plan.slots.len() + 2 * plan.textures.len();
        let mut params = Parameters::new(plan.param_size, slots, &plan.push, &cb.push);
        for slot in &plan.slots {
            let Descriptor::Buffer(region, range) = self.resolve_descriptor(cb, slot.set, slot.index, &mut params)?
                else { return Err(GpuError::Unsupported) };
            for copy in &slot.copies {
                check_range(copy.vk_off as u64, copy.len as u64, range)?;
                let dst = &mut params.bytes[copy.param_off..copy.param_off + copy.len];
                cb.read_uniform(&self.ctx, region.mem, region.off + copy.vk_off as u64, dst)?;
            }
        }
        let mut textures = Vec::with_capacity(plan.textures.len());
        for slot in &plan.textures {
            let image = self.resolve_descriptor(cb, slot.set, slot.index, &mut params)?;
            let (target, sampler) = match (image, slot.sampler) {
                (Descriptor::Image(target, sampler), DrawSampler::Combined) => (target, sampler),
                (Descriptor::SampledImage(target), DrawSampler::Separate { set, index }) => {
                    let Descriptor::Sampler(sampler) = self.resolve_descriptor(cb, set, index, &mut params)?
                        else { return Err(GpuError::Unsupported) };
                    (target, sampler)
                }
                // A dimensions-only shader has no sampler descriptor. The
                // native ABI still reserves a complete texture header.
                (Descriptor::SampledImage(target), DrawSampler::SizeOnly) => (target, SamplerCreateInfo {
                    mag_filter: FilterMode::Nearest, min_filter: FilterMode::Nearest,
                    wrap_u: WrapMode::ClampToEdge, wrap_v: WrapMode::ClampToEdge,
                }),
                _ => return Err(GpuError::Unsupported),
            };
            if target.overlaps(color)? { return Err(GpuError::OutOfBounds) }
            let resolved = resolve.map_or([None; 2], |r| [r.color, r.depth]);
            for image in [depth].into_iter().chain(resolved).flatten() {
                if target.overlaps(self.target(image, ImageUsage(0))?)? { return Err(GpuError::OutOfBounds) }
            }
            let Target { mem, offset, width, height, row_pitch, format, samples: _ } = target;
            textures.push(TextureBind {
                mem, offset, width, height, row_pitch, format, sampler,
                handle_cbuf_off: slot.handle_cbuf_off, size_cbuf_off: slot.size_cbuf_off,
            });
        }
        let draw = Draw {
            pipeline, state, params, vertex, textures, index, buffers, count, instances, first,
            base_vertex: base_vertex.unwrap_or(0), first_instance,
        };
        self.commands.get_mut(cmd)?.commands.push(Recorded::Draw(Box::new(draw)));
        Ok(())
    }

    pub fn pipeline_barrier(&mut self, cmd: Handle) -> Result<(), GpuError> {
        self.commands.get_mut(cmd)?.recording()?.commands.push(Recorded::Barrier);
        Ok(())
    }

    pub fn copy_buffer(&mut self, cmd: Handle, src: Handle, src_off: u64, dst: Handle, dst_off: u64, len: u64)
        -> Result<(), GpuError> {
        let copy = Recorded::Copy { src, src_off, dst, dst_off, len };
        self.record_copy(cmd, copy)
    }

    pub fn copy_buffer_to_image(&mut self, cmd: Handle, src_buf: Handle, src_off: u64, row_pitch: u32,
        dst_img: Handle, rect: [u32; 4]) -> Result<(), GpuError> {
        self.record_copy(cmd, Recorded::CopyImage {
            dir: Direction::ToImage, image: dst_img, rect, buffer: src_buf, off: src_off, row_pitch,
        })
    }

    pub fn copy_image_to_buffer(&mut self, cmd: Handle, src_img: Handle, rect: [u32; 4],
        dst_buf: Handle, dst_off: u64, row_pitch: u32) -> Result<(), GpuError> {
        self.record_copy(cmd, Recorded::CopyImage {
            dir: Direction::FromImage, image: src_img, rect, buffer: dst_buf, off: dst_off, row_pitch,
        })
    }

    pub fn image_to_image(&mut self, cmd: Handle, src: Handle, dst: Handle, op: ImageOp, region: ImageRegion)
        -> Result<(), GpuError> {
        self.record_copy(cmd, Recorded::ImageToImage { src, dst, op, region })
    }

    fn record_copy(&mut self, cmd: Handle, copy: Recorded) -> Result<(), GpuError> {
        self.commands.get_mut(cmd)?.outside_pass()?;
        let (mem, off, len) = match self.translate(&copy)? {
            Cmd::Copy { dst, dst_off, len, .. } => (dst, dst_off, len),
            Cmd::ImageToBuffer { src, rect, dst, dst_off, row_pitch } => {
                (dst, dst_off, src.copy_region(rect, row_pitch)?.buffer_bytes)
            }
            Cmd::BufferToImage { dst, rect, row_pitch, .. } => {
                let region = dst.copy_region(rect, row_pitch)?;
                (dst.mem, region.image_offset, region.image_end - region.image_offset)
            }
            Cmd::ImageToImage { dst, .. } => (dst.mem, dst.offset, dst.byte_len()?),
            _ => return Err(GpuError::InvalidHandle),
        };
        let cb = self.commands.get_mut(cmd)?;
        cb.note_write(mem, off, len);
        cb.commands.push(copy);
        Ok(())
    }

    pub fn fill_buffer(&mut self, cmd: Handle, dst: Handle, off: u64, len: u64, word: u32) -> Result<(), GpuError> {
        check_alignment(off | len, 4)?;
        let region = self.region(dst, off, len, BufferUsage::TRANSFER_DST)?;
        let cb = self.commands.get_mut(cmd)?.outside_pass()?;
        cb.note_write(region.mem, region.off, len);
        cb.commands.push(Recorded::Fill { dst, off, len, word });
        Ok(())
    }

    pub fn update_buffer(&mut self, cmd: Handle, dst: Handle, off: u64, data: &[u8]) -> Result<(), GpuError> {
        self.record_update(cmd, dst, off, data)
    }

    /// Snapshot borrowed bytes only after validation. A worker stream already
    /// owns an immutable snapshot and can retain it through command replay.
    pub(super) fn record_update(&mut self, cmd: Handle, dst: Handle, off: u64,
        data: impl AsRef<[u8]> + Into<Arc<[u8]>>) -> Result<(), GpuError> {
        let len = data.as_ref().len();
        if len > MAX_UPDATE_BYTES { return Err(GpuError::OutOfBounds) }
        check_alignment(off | len as u64, 4)?;
        let region = self.region(dst, off, len as u64, BufferUsage::TRANSFER_DST)?;
        let cb = self.commands.get_mut(cmd)?.outside_pass()?;
        cb.note_write(region.mem, region.off, len as u64);
        cb.commands.push(Recorded::Write { dst, off, data: data.into() });
        Ok(())
    }

    pub fn end(&mut self, cmd: Handle) -> Result<(), GpuError> {
        let cb = self.commands.get_mut(cmd)?.outside_pass()?;
        cb.writes.clear();
        cb.state = State::Executable;
        Ok(())
    }

    fn validate_bindings(&self, pipeline: Handle, params: &Parameters) -> Result<&Stages, GpuError> {
        let pipe = self.pipelines.get(pipeline)?;
        self.layouts.get(pipe.layout)?;
        for &(set, handle) in &params.bindings {
            self.set_layouts.get(self.sets.get(set)?.layout)?;
            let resource = self.resources.get(handle)?;
            if !matches!(resource.kind, ResourceKind::Sampler(_)) {
                let (memory, _) = resource.binding.ok_or(GpuError::InvalidHandle)?;
                self.memory.get(memory)?;
            }
        }
        Ok(&pipe.stages)
    }

    fn translate<'a>(&self, recorded: &'a Recorded) -> Result<Cmd<'a>, GpuError> {
        Ok(match *recorded {
            Recorded::Copy { src, src_off, dst, dst_off, len } => {
                let from = self.region(src, src_off, len, BufferUsage::TRANSFER_SRC)?;
                let to = self.region(dst, dst_off, len, BufferUsage::TRANSFER_DST)?;
                if from.mem == to.mem && from.off.abs_diff(to.off) < len {
                    return Err(GpuError::OutOfBounds)
                }
                Cmd::Copy { src: from.mem, src_off: from.off, dst: to.mem, dst_off: to.off, len }
            }
            Recorded::Fill { dst, off, len, word } => {
                let to = self.region(dst, off, len, BufferUsage::TRANSFER_DST)?;
                Cmd::Fill { dst: to.mem, off: to.off, len, word }
            }
            Recorded::Write { dst, off, ref data } => {
                let to = self.region(dst, off, data.len() as u64, BufferUsage::TRANSFER_DST)?;
                Cmd::Write { dst: to.mem, off: to.off, data }
            }
            Recorded::Dispatch { pipeline, ref params, groups } => {
                let Stages::Compute { kernel, .. } = self.validate_bindings(pipeline, params)? else {
                    return Err(GpuError::InvalidHandle)
                };
                Cmd::Dispatch { kernel: *kernel, params: &params.bytes, groups }
            }
            Recorded::BeginPass { color, depth, clear, resolve } => {
                let color = self.target(color, ImageUsage::COLOR_ATTACHMENT)?;
                let depth = depth.map(|id| self.target(id, ImageUsage::DEPTH_ATTACHMENT)).transpose()?;
                if let Some(d) = depth {
                    if color.width != d.width || color.height != d.height { return Err(GpuError::OutOfBounds) }
                    if color.samples != d.samples { return Err(GpuError::Unsupported) }
                    if color.overlaps(d)? { return Err(GpuError::OutOfBounds) }
                } else if clear.depth.is_some() {
                    return Err(GpuError::InvalidHandle)
                }
                let resolve = resolve.map(|r| -> Result<_, GpuError> {
                    let to = Resolve {
                        color: r.color.map(|id| self.target(id, ImageUsage::COLOR_ATTACHMENT)).transpose()?,
                        depth: r.depth.map(|id| self.target(id, ImageUsage::DEPTH_ATTACHMENT)).transpose()?,
                        area: r.area,
                    };
                    to.check(&color, depth.as_ref())?;
                    Ok(to)
                }).transpose()?;
                Cmd::BeginPass { color, depth, clear, resolve }
            }
            Recorded::Draw(ref draw) => {
                let Stages::Graphics { prog, .. } = self.validate_bindings(draw.pipeline, &draw.params)? else {
                    return Err(GpuError::InvalidHandle)
                };
                for &buffer in draw.buffers.iter().flatten() { self.backing(buffer)?; }
                Cmd::Draw {
                    prog: *prog, state: &draw.state, params: &draw.params.bytes, vertex: &draw.vertex,
                    textures: &draw.textures,
                    index: draw.index, count: draw.count, instances: draw.instances, first: draw.first,
                    base_vertex: draw.base_vertex, first_instance: draw.first_instance,
                }
            }
            Recorded::EndPass => Cmd::EndPass,
            Recorded::CopyImage { dir, image, rect, buffer, off, row_pitch } => {
                let (image_usage, buffer_usage) = match dir {
                    Direction::ToImage => (ImageUsage::TRANSFER_DST, BufferUsage::TRANSFER_SRC),
                    Direction::FromImage => (ImageUsage::TRANSFER_SRC, BufferUsage::TRANSFER_DST),
                };
                let target = self.target(image, image_usage)?;
                let copy = target.copy_region(rect, row_pitch)?;
                let region = self.region(buffer, off, copy.buffer_bytes, buffer_usage)?;
                copy.check_buffer(region.mem, region.off)?;
                match dir {
                    Direction::ToImage => Cmd::BufferToImage {
                        src: region.mem, src_off: region.off, row_pitch, dst: target, rect,
                    },
                    Direction::FromImage => Cmd::ImageToBuffer {
                        src: target, rect, dst: region.mem, dst_off: region.off, row_pitch,
                    },
                }
            }
            Recorded::ImageToImage { src, dst, op, region } => {
                let src = self.target(src, ImageUsage::TRANSFER_SRC)?;
                let dst = self.target(dst, ImageUsage::TRANSFER_DST)?;
                if matches!(op, ImageOp::Blit(_)) && !self.ctx.caps().images.blit { return Err(GpuError::Unsupported) }
                region.check(&src, &dst, op)?;
                Cmd::ImageToImage { src, dst, op, region }
            }
            Recorded::Barrier => Cmd::Barrier,
        })
    }

    pub fn create_fence(&mut self) -> Result<Handle, GpuError> {
        self.fences.insert(Fence { sequence: None })
    }

    pub fn destroy_fence(&mut self, fence: Handle) -> Result<(), GpuError> {
        self.fences.remove(fence)?;
        Ok(())
    }

    pub(super) fn fence_sequence(&self, fence: Handle) -> Result<Option<u64>, GpuError> {
        self.check_live()?;
        Ok(self.fences.get(fence)?.sequence)
    }

    pub fn fence_status(&self, fence: Handle) -> Result<bool, GpuError> {
        Ok(self.fence_sequence(fence)?.is_some_and(|seq| seq <= self.done))
    }

    pub fn reset_fence(&mut self, fence: Handle) -> Result<(), GpuError> {
        let fence = self.fences.get_mut(fence)?;
        if fence.sequence.is_some_and(|seq| seq > self.done) { return Err(GpuError::InvalidHandle) }
        fence.sequence = None;
        Ok(())
    }

    /// Validate the entire batch before touching the ring. A full ring leaves
    /// the command buffers executable and the optional fence unarmed.
    pub fn submit(&mut self, commands: &[Handle], fence: Option<Handle>) -> Result<SubmitOutcome, GpuError> {
        self.check_live()?;
        let mut cmds = Vec::new();
        for &id in commands {
            let cb = self.commands.get(id)?;
            if cb.state != State::Executable { return Err(GpuError::InvalidHandle) }
            cmds.try_reserve(cb.commands.len()).map_err(|_| GpuError::OutOfMemory)?;
            for recorded in &cb.commands { cmds.push(self.translate(recorded)?); }
        }
        let fence = fence.map(|id| self.fences.get_mut(id)).transpose()?;
        if fence.as_ref().is_some_and(|f| f.sequence.is_some()) { return Err(GpuError::InvalidHandle) }
        let seq = match self.ctx.try_submit(&cmds) {
            Ok(Some(seq)) if seq > self.submitted => seq,
            Ok(None) => return Ok(SubmitOutcome::RingFull),
            Ok(Some(_)) => return self.lose(Fault::Lost),
            Err(GpuError::ContextLost(fault)) => return self.lose(fault),
            Err(e) => return Err(e),
        };
        self.submitted = seq;
        if let Some(fence) = fence { fence.sequence = Some(seq); }
        Ok(SubmitOutcome::Submitted(seq))
    }

    fn lose<T>(&mut self, fault: Fault) -> Result<T, GpuError> {
        self.lost = Some(fault);
        Err(GpuError::ContextLost(fault))
    }

    /// One timeline comparison suffices for each status query, with no fence scan.
    pub fn poll_fences(&mut self) -> Result<u64, GpuError> {
        self.check_live()?;
        let progress = self.ctx.poll();
        if let Some(fault) = progress.fault { return self.lose(fault) }
        self.done = self.done.max(progress.done.min(self.submitted));
        Ok(self.done)
    }

    pub fn destroy(mut self) -> Teardown {
        for mem in self.memory.into_values() { self.ctx.free(mem.gpu.id, self.submitted); }
        Box::new(self.ctx).destroy()
    }
}

impl VkExec<soft::SoftContext> {
    /// Script software queue behavior without exposing mutable hardware contexts.
    pub fn soft_mut(&mut self) -> &mut soft::SoftContext { &mut self.ctx }
}
