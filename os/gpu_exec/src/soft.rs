//! Host-only context. Transfers and draws execute in submission order, while
//! timeline progress is scripted separately. Dispatch only records its ABI bytes.

use super::*;
use eval::{Eval, Trap, Watchdog};
use raster::{Draw, Pass, Stream, Surface, Texture};
use makepad_shader::shader_ir::IrStage;
use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeTarget};
use std::ops::Range;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// A submission that runs this long is hung.
const WATCHDOG: Duration = Duration::from_secs(10);

/// Exercise the shared device-address layout without compiling an ISA. Draws
/// keep their IR for the software rasterizer.
pub struct MockIsaBackend;

impl IsaBackend for MockIsaBackend {
    fn compile_compute(&self, ir: &IrModule, entry: FuncId) -> Result<(NativeKernel, ComputeLayout), String> {
        let stage = ir.functions.get(entry as usize).and_then(|f| f.entry.as_ref()).map(|e| e.stage);
        if stage != Some(IrStage::Compute) { return Err("invalid compute entry".into()) }
        let layout = compute_target_layout(ir, ComputeTarget::Spirv)?;
        Ok((NativeKernel { code: Arc::from(entry.to_le_bytes()), meta: KernelMeta::Soft }, layout))
    }

    fn compile_draw(&self, ir: &IrModule, info: &SassDrawInfo) -> Result<NativeDraw, String> {
        let stages = [info.vertex, info.fragment];
        if info.vertex == info.fragment || stages.iter().any(|&id| {
            ir.functions.get(id as usize).is_none_or(|f| f.entry.is_some() || !f.params.is_empty())
        }) {
            return Err("invalid draw entries".into())
        }
        let meta = DrawMeta::Soft(Arc::new(DrawProgram::new(ir, info)?));
        Ok(NativeDraw { code: stages.map(u32::to_le_bytes).concat().into(), meta })
    }
}

/// Non-transfer commands accepted by the software queue.
#[derive(Clone, Debug, PartialEq)]
pub enum SoftCmd {
    Dispatch { kernel: KernelId, params: Vec<u8>, groups: [u32; 3] },
    Barrier,
    BeginPass { color: Target, depth: Option<Target>, clear: Clear, resolve: Option<Resolve<Target>> },
    Draw {
        prog: DrawProgId, state: DrawState, params: Vec<u8>, vertex: Vec<VertexBind>,
        textures: Vec<TextureBind>,
        index: Option<IndexBind>, count: u32, instances: u32, first: u32,
        base_vertex: i32, first_instance: u32,
    },
    EndPass,
}

enum Action<'a> {
    Copy(Range<usize>, usize),
    Fill(Range<usize>, [u8; 4]),
    Write(Range<usize>, &'a [u8]),
    CopyRows { src: usize, dst: usize, src_pitch: usize, dst_pitch: usize, width: usize, height: usize },
    Transfer { src: Surface, dst: Surface, op: ImageOp, region: ImageRegion },
    BeginPass { pass: Pass, clear: Clear, record: SoftCmd },
    Draw { draw: Box<Draw>, record: SoftCmd },
    EndPass,
    Record(SoftCmd),
}

impl From<Trap> for GpuError {
    fn from(trap: Trap) -> Self {
        Self::ContextLost(match trap { Trap::Timeout => Fault::Timeout, Trap::Stopped => Fault::Lost, Trap::Invalid => Fault::Engine(0) })
    }
}

/// Copy between two ranges that do not overlap.
fn copy(pool: &mut [u8], from: Range<usize>, to: usize, watchdog: &mut Watchdog) -> Eval<()> {
    const CHUNK: usize = 1 << 20;
    for at in from.clone().step_by(CHUNK) {
        let end = from.end.min(at + CHUNK);
        watchdog.tick(1 + (end - at) / 256)?;
        pool.copy_within(at..end, to + (at - from.start));
    }
    Ok(())
}

struct Allocation {
    bytes: Range<usize>,
    place: Placement,
    pending: bool,
}

/// A synthetic VA space backed by one private byte pool. No synthetic address
/// is a process pointer. Only a live MemId can resolve a range in the pool.
pub struct SoftContext {
    caps: GpuCaps,
    budget: Budget,
    next_va: u64,
    pool: Vec<u8>,
    end: usize,
    allocations: Vec<Option<Allocation>>,
    pending: Vec<(MemId, u64)>,
    frees: Vec<(MemId, u64)>,
    kernels: u32,
    programs: Vec<Arc<DrawProgram>>,
    commands: Vec<SoftCmd>,
    submitted: u64,
    progress: Progress,
    ring_full: bool,
    hang_limit: Duration,
    stop: Arc<AtomicBool>,
    #[cfg(test)]
    skip_checks: usize,
}

impl SoftContext {
    pub fn new(cap: u64) -> Self {
        Self {
            caps: GpuCaps {
                images: ImageCaps { half_float: true, depth: true, multisample: true, blit: true }, ..GpuCaps::default()
            },
            budget: Budget { cap, used: 0 },
            next_va: 1 << 32,
            pool: Vec::new(),
            end: 0,
            allocations: Vec::new(),
            pending: Vec::new(),
            frees: Vec::new(),
            kernels: 0,
            programs: Vec::new(),
            commands: Vec::new(),
            submitted: 0,
            progress: Progress { done: 0, fault: None },
            ring_full: false,
            hang_limit: WATCHDOG,
            stop: Arc::default(),
            #[cfg(test)]
            skip_checks: 0,
        }
    }

    pub fn commands(&self) -> &[SoftCmd] { &self.commands }

    pub fn frees(&self) -> &[(MemId, u64)] { &self.frees }

    /// While full, all submissions return Ok(None) without side effects.
    pub fn set_ring_full(&mut self, full: bool) { self.ring_full = full }

    /// How long one submission may run before it loses the context.
    pub fn set_hang_limit(&mut self, limit: Duration) { self.hang_limit = limit }

    /// When a submission that starts now is hung.
    pub fn hang_deadline(&self) -> Instant { Instant::now() + self.hang_limit }

    #[cfg(test)]
    pub(crate) fn pool(&self) -> &[u8] { &self.pool }

    #[cfg(test)]
    pub(crate) fn set_skip_checks(&mut self, skip_checks: usize) { self.skip_checks = skip_checks }

    pub fn inject_fault(&mut self, fault: Fault) {
        self.progress.fault.get_or_insert(fault);
    }

    /// Complete at most the accepted work and retire only frees covered by it.
    pub fn advance_to(&mut self, seq: u64) {
        if self.progress.fault.is_some() { return }
        let done = seq.min(self.submitted);
        if done <= self.progress.done { return }
        self.progress.done = done;
        self.pending.retain(|&(id, after)| {
            if after > done { return true }
            if let Some(mem) = self.allocations[id.0 as usize].take() {
                self.budget.used -= mem.bytes.len() as u64;
            }
            false
        });
    }

    fn check_live(&self) -> Result<(), GpuError> {
        if let Some(fault) = self.progress.fault { return Err(GpuError::ContextLost(fault)) }
        Ok(())
    }

    fn range(&self, id: MemId, off: u64, len: u64, host: bool) -> Result<Range<usize>, GpuError> {
        let mem = self.allocations.get(id.0 as usize).and_then(Option::as_ref)
            .filter(|m| !m.pending).ok_or(GpuError::InvalidHandle)?;
        if host && mem.place != Placement::HostVisible { return Err(GpuError::Unsupported) }
        check_range(off, len, mem.bytes.len() as u64)?;
        let start = mem.bytes.start + off as usize;
        Ok(start..start + len as usize)
    }

    fn surface(&self, target: Target) -> Result<Surface, GpuError> {
        let bytes = self.range(target.mem, target.offset, target.byte_len()?, false)?;
        Ok(Surface { target, base: bytes.start })
    }

    fn copy_rows(&self, image: Target, rect: [u32; 4], buf: MemId, off: u64, pitch: u32, to_image: bool)
        -> Result<Action<'static>, GpuError> {
        let region = image.copy_region(rect, pitch)?;
        region.check_buffer(buf, off)?;
        let buffer = self.range(buf, off, region.buffer_bytes, false)?;
        let surface = self.surface(image)?;
        let start = surface.base + (region.image_offset - image.offset) as usize;
        let width = region.width_bytes as usize;
        let height = rect[3] as usize;
        let image = (start, image.row_pitch as usize);
        let buffer = (buffer.start, pitch as usize);
        let ((src, src_pitch), (dst, dst_pitch)) = if to_image { (buffer, image) } else { (image, buffer) };
        Ok(Action::CopyRows { src, dst, src_pitch, dst_pitch, width, height })
    }

    /// Run checked actions in order. An error leaves the rest undone.
    fn execute(&mut self, actions: Vec<Action<'_>>, watchdog: &mut Watchdog) -> Eval<()> {
        let pool = &mut self.pool;
        let mut current = None;
        for action in actions {
            watchdog.tick(1)?;
            match action {
                Action::Copy(from, to) => copy(pool, from, to, watchdog)?,
                Action::Fill(bytes, word) => {
                    for chunk in pool[bytes].chunks_mut(256) {
                        watchdog.tick(1)?;
                        for dst in chunk.chunks_exact_mut(4) { dst.copy_from_slice(&word); }
                    }
                }
                Action::Write(bytes, data) => pool[bytes].copy_from_slice(data),
                Action::CopyRows { src, dst, src_pitch, dst_pitch, width, height } => {
                    for y in 0..height {
                        let at = src + y * src_pitch;
                        copy(pool, at..at + width, dst + y * dst_pitch, watchdog)?;
                    }
                }
                Action::Transfer { src, dst, op, region } => src.transfer(pool, &dst, op, region, watchdog)?,
                Action::BeginPass { pass, clear, record } => {
                    self.commands.push(record);
                    if let Some(color) = clear.color { pass.color.clear(pool, color, watchdog)?; }
                    if let (Some(depth), Some(value)) = (&pass.depth, clear.depth) {
                        depth.clear(pool, [value; 4], watchdog)?;
                    }
                    current = Some(pass);
                }
                Action::Draw { draw, record } => {
                    self.commands.push(record);
                    if let Some(pass) = &current { draw.run(pool, pass, watchdog)?; }
                }
                Action::EndPass => {
                    self.commands.push(SoftCmd::EndPass);
                    if let Some(pass) = current.take() { pass.end(pool, watchdog)?; }
                }
                Action::Record(cmd) => self.commands.push(cmd),
            }
        }
        // Work that ends late is as lost as work that never ends.
        watchdog.check()
    }

    /// Resolve every range before memory, command history or the timeline changes.
    fn prepare<'a>(&self, cmds: &[Cmd<'a>], watchdog: &mut Watchdog) -> Result<(Vec<Action<'a>>, usize), GpuError> {
        let mut actions = Vec::new();
        actions.try_reserve(cmds.len()).map_err(|_| GpuError::OutOfMemory)?;
        let mut pass: Option<(Samples, bool)> = None;
        let mut records = 0usize;
        for cmd in cmds {
            watchdog.tick(1)?;
            if pass.is_some() && !matches!(cmd, Cmd::Draw { .. } | Cmd::EndPass | Cmd::Barrier) {
                return Err(GpuError::InvalidHandle)
            }
            let action = match *cmd {
                Cmd::Copy { src, src_off, dst, dst_off, len } => {
                    if len == 0 { return Err(GpuError::OutOfBounds) }
                    let from = self.range(src, src_off, len, false)?;
                    let to = self.range(dst, dst_off, len, false)?;
                    if from.start < to.end && to.start < from.end { return Err(GpuError::OutOfBounds) }
                    Action::Copy(from, to.start)
                }
                Cmd::Fill { dst, off, len, word } => {
                    if len == 0 { return Err(GpuError::OutOfBounds) }
                    check_alignment(off | len, 4)?;
                    Action::Fill(self.range(dst, off, len, false)?, word.to_le_bytes())
                }
                Cmd::Write { dst, off, data } => {
                    if data.is_empty() || data.len() > MAX_UPDATE_BYTES { return Err(GpuError::OutOfBounds) }
                    let len = data.len() as u64;
                    check_alignment(off | len, 4)?;
                    Action::Write(self.range(dst, off, len, false)?, data)
                }
                Cmd::Dispatch { kernel, params, groups } => {
                    if kernel.0 == 0 || kernel.0 > self.kernels { return Err(GpuError::InvalidHandle) }
                    if groups.iter().zip(self.caps.max_groups).any(|(&n, max)| n > max) {
                        return Err(GpuError::OutOfBounds)
                    }
                    watchdog.tick(params.len() / 256)?;
                    Action::Record(SoftCmd::Dispatch { kernel, params: params.to_vec(), groups })
                }
                Cmd::Barrier => Action::Record(SoftCmd::Barrier),
                Cmd::ImageToBuffer { src, rect, dst, dst_off, row_pitch } =>
                    self.copy_rows(src, rect, dst, dst_off, row_pitch, false)?,
                Cmd::BufferToImage { src, src_off, row_pitch, dst, rect } =>
                    self.copy_rows(dst, rect, src, src_off, row_pitch, true)?,
                Cmd::ImageToImage { src, dst, op, region } => {
                    region.check(&src, &dst, op)?;
                    Action::Transfer { src: self.surface(src)?, dst: self.surface(dst)?, op, region }
                }
                Cmd::BeginPass { color, depth, clear, resolve } => {
                    if color.format.is_depth() || depth.is_some_and(|d| !d.format.is_depth() || d.samples != color.samples) {
                        return Err(GpuError::Unsupported)
                    }
                    if depth.is_some_and(|d| d.width != color.width || d.height != color.height)
                        || (clear.depth.is_some() && depth.is_none()) {
                        return Err(GpuError::OutOfBounds)
                    }
                    if let Some(r) = &resolve { r.check(&color, depth.as_ref())?; }
                    pass = Some((color.samples, depth.is_some()));
                    let surfaces = |t: Option<Target>| t.map(|t| self.surface(t)).transpose();
                    Action::BeginPass {
                        record: SoftCmd::BeginPass { color, depth, clear, resolve }, clear,
                        pass: Pass {
                            color: self.surface(color)?, depth: surfaces(depth)?,
                            resolve: resolve.map(|r| Ok::<_, GpuError>(Resolve {
                                color: surfaces(r.color)?, depth: surfaces(r.depth)?, area: r.area,
                            })).transpose()?,
                        },
                    }
                }
                Cmd::Draw { prog, state, params, vertex, textures, index, count, instances, first, base_vertex, first_instance } => {
                    let (samples, depth) = pass.ok_or(GpuError::InvalidHandle)?;
                    if !depth && (state.depth_test || state.depth_write) { return Err(GpuError::InvalidHandle) }
                    if state.samples != samples { return Err(GpuError::Unsupported) }
                    // The rasterizer's fixed point covers the advertised viewport bounds.
                    let [x, y, w, h, ..] = state.viewport;
                    if [x, y, x + w, y + h].iter().any(|v| !(-32768.0..=32767.0).contains(v)) { return Err(GpuError::OutOfBounds) }
                    let program = self.programs.get(prog.0.wrapping_sub(1) as usize).ok_or(GpuError::InvalidHandle)?;
                    let info = &program.info;
                    if params.len() != info.cbuf0_bytes as usize || textures.len() != info.textures.len() {
                        return Err(GpuError::OutOfBounds)
                    }
                    let (start, vertices, indices) = if let Some(i) = index {
                        let size = i.ty.byte_len();
                        check_alignment(i.offset, size)?;
                        let bytes = self.range(i.mem, i.offset, (u64::from(first) + u64::from(count)) * size, false)?;
                        (0, u32::from(count != 0), Some((bytes.start, i.ty)))
                    } else {
                        first.checked_add(count.saturating_sub(1)).ok_or(GpuError::OutOfBounds)?;
                        (first, count, None)
                    };
                    first_instance.checked_add(instances.saturating_sub(1)).ok_or(GpuError::OutOfBounds)?;
                    let mut bound = vertex.iter();
                    let mut streams = [None; 2];
                    for (slot, words, start, n) in [(0, info.geometry_words, start, vertices), (1, info.instance_words, first_instance, instances)] {
                        if words == 0 { continue }
                        let stream = bound.next().ok_or(GpuError::InvalidHandle)?;
                        let bytes = self.range(stream.mem, stream.offset, stream.len, false)?;
                        let record = u32::try_from(words * 4).map_err(|_| GpuError::OutOfBounds)?;
                        stream.check_range(start, n, record)?;
                        streams[slot] = Some(Stream { base: bytes.start, len: stream.len, stride: stream.stride });
                    }
                    if bound.next().is_some() { return Err(GpuError::InvalidHandle) }
                    watchdog.tick(params.len() / 256)?;
                    let mut params = params.to_vec();
                    let mut images = Vec::with_capacity(textures.len());
                    // Every backend takes the textures in the order of the program's slots.
                    for (i, (texture, slot)) in textures.iter().zip(&info.textures).enumerate() {
                        watchdog.tick(1)?;
                        if texture.handle_cbuf_off != slot.offset { return Err(GpuError::InvalidHandle) }
                        images.push(Texture { image: self.surface(texture.target())?, sampler: texture.sampler });
                        // Software handles are one-based indices into this draw's snapshot.
                        texture.write_params(&mut params, i as u32 + 1)?;
                    }
                    Action::Draw {
                        draw: Box::new(Draw {
                            program: program.clone(), state: *state, params: params.clone(), streams, textures: images,
                            index: indices, count, instances, first, base_vertex, first_instance,
                        }),
                        record: SoftCmd::Draw {
                            prog, state: *state, params, vertex: vertex.to_vec(), textures: textures.to_vec(), index,
                            count, instances, first, base_vertex, first_instance,
                        },
                    }
                }
                Cmd::EndPass => {
                    pass.take().ok_or(GpuError::InvalidHandle)?;
                    Action::EndPass
                }
            };
            if matches!(action, Action::Record(_) | Action::BeginPass { .. } | Action::Draw { .. } | Action::EndPass) {
                records += 1;
            }
            actions.push(action);
        }
        if pass.is_some() { return Err(GpuError::InvalidHandle) }
        Ok((actions, records))
    }

    fn run(&mut self, cmds: &[Cmd<'_>], watchdog: &mut Watchdog) -> Result<(), GpuError> {
        let (actions, records) = self.prepare(cmds, watchdog)?;
        self.commands.try_reserve(records).map_err(|_| GpuError::OutOfMemory)?;
        watchdog.check()?;
        Ok(self.execute(actions, watchdog)?)
    }

    /// `try_submit` for one of several parts of a submission that share a deadline.
    pub fn try_submit_by(&mut self, cmds: &[Cmd<'_>], deadline: Instant) -> Result<Option<u64>, GpuError> {
        self.check_live()?;
        if self.ring_full { return Ok(None) }
        let seq = self.submitted.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        let mut watchdog = Watchdog::new(deadline, self.stop.clone());
        #[cfg(test)]
        { watchdog = watchdog.with_skip_checks(self.skip_checks); }
        let result = self.run(cmds, &mut watchdog);
        if let Err(GpuError::ContextLost(fault)) = result { self.inject_fault(fault); }
        result?;
        self.submitted = seq;
        Ok(Some(seq))
    }
}

impl GpuContext for SoftContext {
    fn caps(&self) -> &GpuCaps { &self.caps }

    fn budget(&self) -> Budget { self.budget }

    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Result<GpuMem, GpuError> {
        self.check_live()?;
        if len == 0 { return Err(GpuError::OutOfBounds) }
        check_alignment(0, align)?;
        if len > self.budget.cap - self.budget.used { return Err(GpuError::BudgetExceeded) }
        let id = MemId(u32::try_from(self.allocations.len()).map_err(|_| GpuError::OutOfMemory)?);
        let va = self.next_va.checked_next_multiple_of(align.max(4096)).ok_or(GpuError::OutOfMemory)?;
        let next_va = va.checked_add(len).ok_or(GpuError::OutOfMemory)?;
        let used = self.budget.used + len;
        let end = usize::try_from(used).map_err(|_| GpuError::OutOfMemory)?;
        self.allocations.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
        let old_len = self.pool.len();
        if end > old_len {
            self.pool.try_reserve_exact(end - old_len).map_err(|_| GpuError::OutOfMemory)?;
            self.pool.resize(end, 0);
        }
        // After retirements, compact in allocation order. VAs stay stable.
        if self.budget.used == 0 {
            self.end = 0;
        } else if self.end as u64 != self.budget.used {
            self.end = 0;
            for mem in self.allocations.iter_mut().flatten() {
                let len = mem.bytes.len();
                if self.end != mem.bytes.start {
                    self.pool.copy_within(mem.bytes.clone(), self.end);
                    mem.bytes = self.end..self.end + len;
                }
                self.end += len;
            }
        }
        let bytes = self.end..end;
        self.pool[self.end..end.min(old_len)].fill(0);
        self.allocations.push(Some(Allocation { bytes, place, pending: false }));
        self.end = end;
        self.next_va = next_va;
        self.budget.used = used;
        let host = (place == Placement::HostVisible).then_some(HostPages { kva: va, bus: va, len });
        Ok(GpuMem { id, va, len, host })
    }

    fn free(&mut self, id: MemId, after: u64) {
        let Some(slot) = self.allocations.get_mut(id.0 as usize) else { return };
        let Some(mem) = slot else { return };
        if mem.pending { return }
        self.frees.push((id, after));
        if after > self.progress.done {
            mem.pending = true;
            self.pending.push((id, after));
        } else {
            self.budget.used -= mem.bytes.len() as u64;
            *slot = None;
        }
    }

    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Result<(), GpuError> {
        self.check_live()?;
        let bytes = self.range(mem, off, dst.len() as u64, true)?;
        dst.copy_from_slice(&self.pool[bytes]);
        Ok(())
    }

    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Result<(), GpuError> {
        self.check_live()?;
        let bytes = self.range(mem, off, data.len() as u64, true)?;
        self.pool[bytes].copy_from_slice(data);
        Ok(())
    }

    fn load_kernel(&mut self, k: &NativeKernel) -> Result<KernelId, GpuError> {
        self.check_live()?;
        if !matches!(k.meta, KernelMeta::Soft) { return Err(GpuError::Unsupported) }
        self.kernels = self.kernels.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        Ok(KernelId(self.kernels))
    }

    fn load_draw(&mut self, d: &NativeDraw) -> Result<DrawProgId, GpuError> {
        self.check_live()?;
        let DrawMeta::Soft(program) = &d.meta else { return Err(GpuError::Unsupported) };
        check_alignment(program.info.cbuf0_bytes.into(), 4)?;
        if program.info.cbuf0_bytes > self.caps.max_draw_bytes { return Err(GpuError::OutOfBounds) }
        let id = u32::try_from(self.programs.len() + 1).map_err(|_| GpuError::OutOfMemory)?;
        self.programs.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
        self.programs.push(program.clone());
        Ok(DrawProgId(id))
    }

    fn stop_with(&mut self, stop: Arc<AtomicBool>) { self.stop = stop }

    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Result<Option<u64>, GpuError> {
        self.try_submit_by(cmds, self.hang_deadline())
    }

    fn poll(&mut self) -> Progress { self.progress }

    fn destroy(self: Box<Self>) -> Teardown {
        // No DMA can outlive the software queue, even on a scripted fault.
        Teardown { reclaimed_bytes: self.pool.len() as u64, quarantined_bytes: 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_bases_can_require_stricter_alignment_than_buffers() {
        let mut ctx = SoftContext::new(4096);
        ctx.caps.image_alignment = 128;
        let mut exec = VkExec::new(ctx, std::sync::Arc::new(MockIsaBackend));
        let mem = exec.allocate_memory(2048, 16, Placement::Device).unwrap();
        let image = exec.create_image(ImageCreateInfo { width: 7, height: 5, format: ImageFormat::Rgba8,
            row_pitch: None, usage: ImageUsage::COLOR_ATTACHMENT, samples: Samples::One }).unwrap();
        let buffer = exec.create_buffer(16, BufferUsage::TRANSFER_DST).unwrap();
        exec.bind_buffer_memory(buffer, mem, 16).unwrap();
        for offset in [16, 32, 64] {
            assert_eq!(exec.bind_image_memory(image, mem, offset), Err(GpuError::InvalidAlignment));
        }
        exec.bind_image_memory(image, mem, 128).unwrap();
    }

    #[test]
    fn strict_image_bases_do_not_widen_rows() {
        let caps = GpuCaps { image_alignment: 16384, ..GpuCaps::default() };
        assert_eq!(caps.allocation_alignment(), 16384);
        assert_eq!(caps.image_pitch(65, ImageFormat::Rgba8, Samples::One), Some(512));
    }

    #[test]
    fn pipelines_need_the_image_caps_of_their_state() {
        let desc = GraphicsPipelineDesc {
            vertex_module: Handle(0), vertex_entry: "main".into(), fragment_module: Handle(0), fragment_entry: "main".into(),
            layout: Handle(0), vertex_layout: DrawVertexLayout::default(), cull: Cull::None, front_ccw: true, depth_test: false,
            depth_write: false, depth_compare: CompareOp::Less, blend: Blend::Replace, samples: Samples::One, alpha_to_coverage: false,
        };
        let none = ImageCaps::default();
        let (depth, multisample) = (ImageCaps { depth: true, ..none }, ImageCaps { multisample: true, ..none });
        for (desc, lacking, having) in [
            (GraphicsPipelineDesc { depth_test: true, ..desc.clone() }, multisample, depth),
            (GraphicsPipelineDesc { samples: Samples::Four, ..desc.clone() }, depth, multisample),
            (GraphicsPipelineDesc { alpha_to_coverage: true, ..desc.clone() }, depth, multisample),
        ] {
            // The handles are looked up only once the state is supported.
            for (images, error) in [(none, GpuError::Unsupported), (lacking, GpuError::Unsupported), (having, GpuError::InvalidHandle)] {
                let mut ctx = SoftContext::new(16);
                ctx.caps.images = images;
                assert_eq!(VkExec::new(ctx, Arc::new(MockIsaBackend)).create_graphics_pipeline(desc.clone()), Err(error));
            }
        }
    }

    #[test]
    fn invalid_tail_rejects_the_whole_submission() {
        let mut ctx = SoftContext::new(16);
        let dst = ctx.alloc(16, 16, Placement::HostVisible).unwrap().id;
        let cmds = [
            Cmd::Write { dst, off: 4, data: &[1, 2, 3, 4] },
            Cmd::Barrier,
            Cmd::Copy { src: dst, src_off: 4, dst, dst_off: u64::MAX, len: 4 },
        ];
        assert_eq!(ctx.try_submit(&cmds), Err(GpuError::OutOfBounds));
        assert!(ctx.commands().is_empty());
        let mut bytes = [0xff; 4];
        ctx.read_host(dst, 4, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 4]);
        assert_eq!(ctx.try_submit(&cmds[..2]), Ok(Some(1)));
        ctx.read_host(dst, 4, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4]);
        assert_eq!(ctx.commands(), &[SoftCmd::Barrier]);
    }

    #[test]
    fn a_late_or_stopped_submission_ends_while_it_is_prepared() {
        for (limit, stopped, fault) in [(Duration::ZERO, false, Fault::Timeout), (WATCHDOG, true, Fault::Lost)] {
            let mut ctx = SoftContext::new(16);
            let dst = ctx.alloc(16, 16, Placement::HostVisible).unwrap().id;
            ctx.set_hang_limit(limit);
            ctx.stop_with(Arc::new(AtomicBool::new(stopped)));
            let mut cmds = vec![Cmd::Fill { dst, off: 0, len: 16, word: u32::MAX }];
            cmds.resize_with(5000, || Cmd::Barrier);
            // Preparation never gets to the invalid tail.
            cmds.push(Cmd::EndPass);
            assert_eq!(ctx.try_submit(&cmds), Err(GpuError::ContextLost(fault)));
            assert_eq!(ctx.poll(), Progress { done: 0, fault: Some(fault) });
            assert!(ctx.commands().is_empty());
            assert_eq!(ctx.pool(), [0; 16]);
        }
        // Even a single-command submission must fail before mutating memory when already late or stopped.
        for (limit, stopped, fault) in [(Duration::ZERO, false, Fault::Timeout), (WATCHDOG, true, Fault::Lost)] {
            let mut ctx = SoftContext::new(16);
            let dst = ctx.alloc(16, 16, Placement::HostVisible).unwrap().id;
            ctx.set_hang_limit(limit);
            ctx.stop_with(Arc::new(AtomicBool::new(stopped)));
            assert_eq!(ctx.try_submit(&[Cmd::Fill { dst, off: 0, len: 16, word: u32::MAX }]), Err(GpuError::ContextLost(fault)));
            assert_eq!(ctx.poll(), Progress { done: 0, fault: Some(fault) });
            assert!(ctx.commands().is_empty());
            assert_eq!(ctx.pool(), [0; 16]);
        }
    }

    #[test]
    fn invalid_image_copy_does_not_commit_a_prior_clear() {
        let mut ctx = SoftContext::new(32);
        let mem = ctx.alloc(32, 16, Placement::HostVisible).unwrap().id;
        let color = Target { mem, offset: 0, width: 2, height: 2, row_pitch: 8, format: ImageFormat::Rgba8, samples: Samples::One };
        let cmds = [
            Cmd::BeginPass { color, depth: None, clear: Clear { color: Some([1.0; 4]), depth: None }, resolve: None },
            Cmd::EndPass,
            Cmd::ImageToBuffer { src: color, rect: [0, 0, 2, 2], dst: mem, dst_off: 16, row_pitch: 12 },
        ];
        assert_eq!(ctx.try_submit(&cmds[..1]), Err(GpuError::InvalidHandle));
        assert_eq!(ctx.try_submit(&cmds), Err(GpuError::OutOfBounds));
        assert!(ctx.commands().is_empty());
        let mut bytes = [0xff; 16];
        ctx.read_host(mem, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 16]);
        assert_eq!(ctx.try_submit(&cmds[..2]), Ok(Some(1)));
        ctx.read_host(mem, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [0xff; 16]);
    }

    #[test]
    fn retired_bytes_stay_in_the_pool_and_are_zeroed_before_reuse() {
        let mut ctx = SoftContext::new(48);
        let a = ctx.alloc(16, 16, Placement::Device).unwrap();
        let b = ctx.alloc(16, 16, Placement::HostVisible).unwrap();
        let c = ctx.alloc(16, 16, Placement::HostVisible).unwrap();
        ctx.write_host(c.id, 0, &[7; 16]).unwrap();
        assert_eq!(ctx.try_submit(&[Cmd::Fill { dst: b.id, off: 0, len: 16, word: u32::MAX }]), Ok(Some(1)));
        ctx.free(b.id, 1);
        ctx.free(a.id, 0);
        assert_eq!(ctx.budget().used, 32);
        assert_eq!(ctx.alloc(17, 16, Placement::Device), Err(GpuError::BudgetExceeded));
        let d = ctx.alloc(16, 16, Placement::HostVisible).unwrap();
        let mut bytes = [0xff; 16];
        assert_eq!(ctx.read_host(b.id, 0, &mut bytes), Err(GpuError::InvalidHandle));
        ctx.read_host(d.id, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 16]);
        ctx.advance_to(u64::MAX);
        assert_eq!(ctx.poll().done, 1);
        assert_eq!(ctx.budget().used, 32);
        ctx.alloc(16, 16, Placement::Device).unwrap();
        ctx.read_host(c.id, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [7; 16]);
        assert_eq!(Box::new(ctx).destroy(), Teardown { reclaimed_bytes: 48, quarantined_bytes: 0 });
    }
}
