//! Decode complete, isolated command buffers. Only a successful End makes
//! a recording visible to QueueSubmit, even if a guest reuses its object ID.

use super::*;
use graphics::{Attachments, DrawConfig, Framebuffer, Pass};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
struct Pipeline {
    layout: Handle,
    draw: Option<DrawConfig>,
}

#[derive(Default)]
pub(super) struct Recording {
    pipelines: FastMap<u64, Pipeline>,
    passes: FastMap<u64, Pass>,
    framebuffers: FastMap<u64, Framebuffer>,
    pools: FastMap<u64, BTreeSet<u64>>,
    buffers: FastMap<u64, Commands>,
    bytes: u64,
}

#[derive(Default)]
struct Commands {
    pool: u64,
    batch: Option<Box<Batch>>,
    executable: bool,
    bytes: u64,
}

// Vulkan separates graphics and compute state. Sets and constants may also
// precede the pipeline bind. Keep only the latest values for each point and
// materialize them for VkExec's single current pipeline at draw/dispatch.
#[derive(Default)]
struct BindPoint {
    pipeline: Option<(Handle, Pipeline)>,
    set_layout: Option<Handle>,
    sets: [Option<(Handle, Arc<[u32]>)>; resources::MAX_BOUND_SETS as usize],
    constants: Option<(Handle, usize, Vec<u8>)>,
    dirty: bool,
}

impl BindPoint {
    fn bind_sets(&mut self, vk: &Vulkan, r: &mut Reader<'_>) -> Result<()> {
        let layout = vk.get(r.u64()?, Kind::PipelineLayout)?;
        let first = r.u32()? as usize;
        let count = r.count()?;
        ensure(count > 0 && count <= self.sets.len().saturating_sub(first))?;
        let mut sets = Vec::with_capacity(count);
        for _ in 0..count {
            let id = r.u64()?;
            sets.push((vk.get(id, Kind::Set)?, vk.dynamic_offsets(id)?));
        }
        ensure(r.count()? == sets.iter().map(|&(_, n)| n).sum::<usize>())?;
        if self.set_layout.replace(layout) != Some(layout) { self.sets.fill(None); }
        for (slot, (set, n)) in self.sets[first..].iter_mut().zip(sets) {
            let mut offsets = Vec::with_capacity(n);
            for _ in 0..n {
                let offset = r.u32()?;
                ensure(u64::from(offset) % vk.caps.buffer_alignment == 0)?;
                offsets.push(offset);
            }
            *slot = Some((set, offsets.into()));
        }
        self.dirty = true;
        Ok(())
    }

    fn push_constants(&mut self, layout: Handle, offset: usize, data: &[u8]) {
        let (old, start, bytes) = self.constants.get_or_insert_with(|| (layout, offset, Vec::new()));
        if *old != layout {
            *old = layout;
            *start = offset;
            bytes.clear();
        }
        *start = (*start).min(offset);
        let end = offset + data.len(); // checked against the declared push ranges
        if bytes.len() < end { bytes.resize(end, 0); }
        bytes[offset..end].copy_from_slice(data);
        self.dirty = true;
    }
}

#[derive(Default)]
struct Batch {
    commands: Vec<RecordCmd>,
    points: [BindPoint; 2],
    active: Option<Handle>,
    pass: Option<(Attachments, [u32; 4])>,
    viewport: Option<[f32; 6]>,
    scissor: Option<[u32; 4]>,
    emitted_viewport: Option<[f32; 6]>,
    emitted_scissor: Option<[u32; 4]>,
    vertex: [Option<(Handle, u64)>; 2],
    has_draws: bool,
    remaining: u64,
}

impl Vulkan {
    pub(super) fn executable(&self, id: u64, remaining: &mut u64) -> Result<Handle> {
        let cmd = self.recording.buffers.get(&id).ok_or(Fatal)?;
        ensure(cmd.executable)?;
        // The worker expands each command buffer on every appearance in a submit.
        *remaining = remaining.checked_sub(cmd.bytes).ok_or(Fatal)?;
        // Even an empty buffer occupies a handle in the expanded queue.
        *remaining = remaining.checked_sub(std::mem::size_of::<Handle>() as u64).ok_or(Fatal)?;
        self.get(id, Kind::Command)
    }

    fn pipelines(&mut self, r: &mut Reader<'_>, w: &mut Writer, graphics: bool) -> Result<()> {
        let cache = r.u64()?;
        if cache != 0 { self.check(cache, Kind::PipelineCache)?; }
        let n = r.count()?;
        ensure(n > 0 && n <= MAX_OBJECTS - self.objects.len())?;
        let mut jobs = Vec::new();
        for _ in 0..n {
            let (op, pipeline) = if graphics {
                let (desc, draw) = graphics::pipeline(self, r, &self.recording.passes)?;
                let layout = desc.layout;
                (GpuOp::CreateGraphicsPipeline(desc), Pipeline { layout, draw: Some(draw) })
            } else {
                r.header(29)?;
                ensure(r.u32()? & !7 == 0)?;
                let (stage, shader, entry) = graphics::stage(self, r)?;
                ensure(stage == 32)?;
                let layout = self.get(r.u64()?, Kind::PipelineLayout)?;
                (GpuOp::CreateComputePipeline { layout, shader, entry }, Pipeline { layout, draw: None })
            };
            let base = r.u64()?;
            if base != 0 { self.check(base, Kind::Pipeline)?; }
            r.u32()?; // basePipelineIndex is an optimization hint
            jobs.push((op, pipeline));
        }
        r.null()?; // pAllocator
        r.array(n)?;
        w.u32(0);
        w.u64(n as u64);
        for (op, pipeline) in jobs {
            let id = r.u64()?;
            let handle = self.create_pipeline(op)?;
            self.insert(id, Kind::Pipeline, Some(handle))?;
            self.recording.pipelines.insert(id, pipeline);
            w.u64(id);
        }
        Ok(())
    }

    fn free_command(&mut self, pool: u64, id: u64) -> Result<()> {
        ensure(self.recording.pools.get_mut(&pool).ok_or(Fatal)?.remove(&id))?;
        let command = self.recording.buffers.remove(&id).ok_or(Fatal)?;
        self.recording.bytes -= command.bytes;
        let handle = self.remove(id, Kind::Command)?.ok_or(Fatal)?;
        self.done(GpuOp::DestroyCommandBuffer(handle))
    }

    fn reset_command(&mut self, id: u64) -> Result<()> {
        let old = self.recording.buffers.get_mut(&id).ok_or(Fatal)?;
        if old.executable {
            // Release the worker's retained data before returning its recording credit.
            let handle = self.remove(id, Kind::Command)?.ok_or(Fatal)?;
            self.done(GpuOp::DestroyCommandBuffer(handle))?;
            let handle = self.create(GpuOp::CreateCommandBuffer)?;
            self.insert(id, Kind::Command, Some(handle))?;
        }
        let old = self.recording.buffers.get_mut(&id).ok_or(Fatal)?;
        self.recording.bytes -= old.bytes;
        *old = Commands { pool: old.pool, ..Commands::default() };
        Ok(())
    }

    pub(super) fn record(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        if matches!(op, 65..=89 | 167) { self.device(r)?; }
        match op {
            65 | 66 => self.pipelines(r, w, op == 65)?,
            67 | 81 | 83 | 86 => {
                let id = r.u64()?;
                r.null()?;
                if id == 0 { return Ok(()) }
                match op {
                    67 => {
                        let handle = self.remove(id, Kind::Pipeline)?.ok_or(Fatal)?;
                        self.recording.pipelines.remove(&id);
                        self.destroy_pipeline(handle)?;
                    }
                    81 => {
                        self.remove(id, Kind::Framebuffer)?;
                        self.recording.framebuffers.remove(&id);
                    }
                    83 => {
                        self.remove(id, Kind::RenderPass)?;
                        self.recording.passes.remove(&id);
                    }
                    _ => {
                        self.remove(id, Kind::CommandPool)?;
                        while let Some(&cmd) = self.recording.pools.get(&id).ok_or(Fatal)?.first() {
                            self.free_command(id, cmd)?;
                        }
                        self.recording.pools.remove(&id);
                    }
                }
            }
            80 => {
                let fb = Framebuffer::read(self, r, &self.recording.passes)?;
                let id = r.output()?;
                self.insert(id, Kind::Framebuffer, None)?;
                self.recording.framebuffers.insert(id, fb);
                w.created(id);
            }
            82 | 167 => {
                let pass = Pass::read(r, op == 167, &self.caps.images)?;
                let id = r.output()?;
                self.insert(id, Kind::RenderPass, None)?;
                self.recording.passes.insert(id, pass);
                w.created(id);
            }
            85 => {
                r.ptr()?;
                r.header(39)?;
                ensure(r.u32()? & !3 == 0 && r.u32()? == 0)?;
                let id = r.output()?;
                self.insert(id, Kind::CommandPool, None)?;
                self.recording.pools.insert(id, BTreeSet::new());
                w.created(id);
            }
            87 => {
                let pool = r.u64()?;
                ensure(r.u32()? <= 1)?;
                let ids = self.recording.pools.get(&pool).ok_or(Fatal)?.clone();
                for id in ids { self.reset_command(id)?; }
                w.u32(0);
            }
            88 => {
                r.ptr()?;
                r.header(40)?;
                let pool = r.u64()?;
                self.check(pool, Kind::CommandPool)?;
                ensure(r.u32()? == 0)?; // primary command buffers
                let n = r.count()?;
                ensure(n > 0 && n <= MAX_OBJECTS - self.objects.len() && n <= r.remaining() / 8)?;
                w.u32(0);
                w.u64(n as u64);
                for _ in 0..n {
                    let id = r.u64()?;
                    let handle = self.create(GpuOp::CreateCommandBuffer)?;
                    self.insert(id, Kind::Command, Some(handle))?;
                    self.recording.buffers.insert(id, Commands { pool, ..Commands::default() });
                    self.recording.pools.get_mut(&pool).ok_or(Fatal)?.insert(id);
                    w.u64(id);
                }
            }
            89 => {
                let pool = r.u64()?;
                self.check(pool, Kind::CommandPool)?;
                for _ in 0..r.count()? {
                    let id = r.u64()?;
                    if id != 0 { self.free_command(pool, id)?; }
                }
            }
            90 => {
                let id = r.u64()?;
                r.ptr()?;
                r.header(42)?;
                ensure(r.u32()? & !5 == 0)?;
                r.null()?; // no secondary inheritance
                ensure(self.recording.buffers.get(&id).ok_or(Fatal)?.batch.is_none())?;
                self.reset_command(id)?;
                let bytes = std::mem::size_of::<Batch>() as u64;
                ensure(bytes <= self.budget - self.recording.bytes)?;
                self.recording.bytes += bytes;
                let command = self.recording.buffers.get_mut(&id).ok_or(Fatal)?;
                command.batch = Some(Box::default());
                command.bytes = bytes;
                w.u32(0);
            }
            91 => {
                let id = r.u64()?;
                let cmd = self.get(id, Kind::Command)?;
                let batch = self.recording.buffers.get_mut(&id).ok_or(Fatal)?.batch.take().ok_or(Fatal)?;
                ensure(batch.pass.is_none())?;
                // Draw uniforms are snapshotted at Record by VkExec.
                if batch.has_draws { self.upload()?; }
                self.done(GpuOp::Record { cmd, commands: batch.commands.into() })?;
                let command = self.recording.buffers.get_mut(&id).ok_or(Fatal)?;
                let bytes = std::mem::size_of::<Batch>() as u64;
                self.recording.bytes -= bytes;
                command.bytes -= bytes;
                command.executable = true;
                w.u32(0);
            }
            92 => {
                let id = r.u64()?;
                ensure(r.u32()? <= 1)?;
                self.reset_command(id)?;
                w.u32(0);
            }
            _ => {
                let id = r.u64()?;
                let mut batch = self.recording.buffers.get_mut(&id).ok_or(Fatal)?.batch.take().ok_or(Fatal)?;
                let available = self.budget.checked_sub(self.recording.bytes).ok_or(Fatal)?;
                batch.remaining = available;
                batch.decode(self, op, r)?;
                let charged = available - batch.remaining;
                self.recording.bytes += charged;
                let command = self.recording.buffers.get_mut(&id).ok_or(Fatal)?;
                command.bytes += charged;
                command.batch = Some(batch);
            }
        }
        Ok(())
    }
}

impl Batch {
    // Charge variable payloads and worker-side parameter snapshots across all
    // pending and executable command buffers, including multi-region copies.
    fn push(&mut self, cmd: RecordCmd, extra: u64) -> Result<()> {
        let cost = std::mem::size_of::<RecordCmd>() as u64 + extra;
        self.remaining = self.remaining.checked_sub(cost).ok_or(Fatal)?;
        self.commands.try_reserve(1).map_err(|_| Fatal)?;
        self.commands.push(cmd);
        Ok(())
    }

    fn activate(&mut self, index: usize) -> Result<Pipeline> {
        let (handle, pipeline) = self.points[index].pipeline.ok_or(Fatal)?;
        if self.active == Some(handle) && !self.points[index].dirty { return Ok(pipeline) }
        if self.active != Some(handle) {
            self.push(RecordCmd::BindPipeline(handle), 0)?;
            self.active = Some(handle);
        }
        // Take the point while expanding it so the commands own their snapshots.
        // A failed decode discards this entire Batch, including the point.
        let mut point = std::mem::take(&mut self.points[index]);
        if point.set_layout == Some(pipeline.layout) {
            for (i, slot) in point.sets.iter().enumerate() {
                let Some((set, offsets)) = slot else { continue };
                self.push(RecordCmd::BindDescriptorSets {
                    first: i as u32, sets: Arc::from([*set]), dynamic: offsets.clone(),
                }, 8 + 4 * offsets.len() as u64)?;
            }
        }
        if let Some((layout, start, bytes)) = &point.constants {
            if *layout == pipeline.layout {
                self.push(RecordCmd::PushConstants {
                    offset: *start as u32, data: Arc::from(&bytes[*start..]),
                }, (bytes.len() - *start) as u64)?;
            }
        }
        point.dirty = false;
        self.points[index] = point;
        Ok(pipeline)
    }

    fn draw_state(&mut self, draw: DrawConfig) -> Result<()> {
        let (attachments, [x, y, w, h]) = self.pass.ok_or(Fatal)?;
        ensure(attachments.compatible(&draw.attachments))?;
        let viewport = draw.viewport.or(self.viewport).ok_or(Fatal)?;
        if self.emitted_viewport != Some(viewport) {
            self.push(RecordCmd::SetViewport(viewport), 0)?;
            self.emitted_viewport = Some(viewport);
        }
        let [sx, sy, sw, sh] = draw.scissor.or(self.scissor).ok_or(Fatal)?;
        let (left, top) = (sx.max(x), sy.max(y));
        let right = sx.checked_add(sw).ok_or(Fatal)?.min(x + w);
        let bottom = sy.checked_add(sh).ok_or(Fatal)?.min(y + h);
        let scissor = [left, top, right.saturating_sub(left), bottom.saturating_sub(top)];
        if self.emitted_scissor != Some(scissor) {
            self.push(RecordCmd::SetScissor(scissor), 0)?;
            self.emitted_scissor = Some(scissor);
        }
        Ok(())
    }

    fn decode(&mut self, vk: &Vulkan, op: u32, r: &mut Reader<'_>) -> Result<()> {
        use RecordCmd::*;
        match op {
            93 => {
                let bind = r.u32()?;
                let id = r.u64()?;
                let pipeline = *vk.recording.pipelines.get(&id).ok_or(Fatal)?;
                ensure(bind == u32::from(pipeline.draw.is_none()))?;
                self.points[bind as usize].pipeline = Some((vk.get(id, Kind::Pipeline)?, pipeline));
            }
            94 | 95 => {
                ensure(r.u32()? == 0 && r.count()? == 1)?;
                if op == 94 { self.viewport = Some(graphics::viewport(r)?); }
                else { self.scissor = Some(graphics::four_words(r)?); }
            }
            103 => {
                self.points.get_mut(r.u32()? as usize).ok_or(Fatal)?.bind_sets(vk, r)?;
            }
            104 => {
                let buffer = vk.get(r.u64()?, Kind::Buffer)?;
                let offset = r.u64()?;
                let ty = match r.u32()? {
                    0 => IndexType::U16, 1 => IndexType::U32, _ => return Err(Fatal),
                };
                self.push(BindIndexBuffer { buffer, offset, ty }, 0)?;
            }
            105 => {
                let first = r.u32()? as usize;
                let n = r.count()?;
                let slots = self.vertex.get_mut(first..).and_then(|s| s.get_mut(..n)).ok_or(Fatal)?;
                for slot in slots.iter_mut() { *slot = Some((vk.get(r.u64()?, Kind::Buffer)?, 0)); }
                r.array(n)?;
                for slot in slots { slot.as_mut().ok_or(Fatal)?.1 = r.u64()?; }
            }
            106 | 107 => {
                let draw = self.activate(0)?.draw.ok_or(Fatal)?;
                self.draw_state(draw)?;
                for (i, stream) in draw.streams.into_iter().enumerate() {
                    if let Some((binding, stride)) = stream {
                        let (buffer, offset) = self.vertex.get(binding).copied().flatten().ok_or(Fatal)?;
                        self.push(BindVertexBuffers {
                            first: i as u32, bindings: Arc::from([(buffer, offset, stride)]),
                        }, 20)?;
                    }
                }
                let (count, instances, first) = (r.u32()?, r.u32()?, r.u32()?);
                let cmd = if op == 106 {
                    Draw { count, instances, first, first_instance: r.u32()? }
                } else {
                    DrawIndexed { count, instances, first, base_vertex: r.u32()? as i32, first_instance: r.u32()? }
                };
                self.has_draws = true;
                self.push(cmd, u64::from(vk.caps.max_draw_bytes))?;
            }
            110 => {
                let groups = [r.u32()?, r.u32()?, r.u32()?];
                ensure(self.pass.is_none() && groups.iter().zip(vk.caps.max_groups).all(|(&n, max)| n <= max))?;
                self.activate(1)?;
                self.push(Dispatch(groups), u64::from(vk.caps.max_push_bytes))?;
            }
            112 => {
                let src = vk.get(r.u64()?, Kind::Buffer)?;
                let dst = vk.get(r.u64()?, Kind::Buffer)?;
                for _ in 0..r.count()? {
                    let (src_off, dst_off, len) = (r.u64()?, r.u64()?, r.u64()?);
                    self.push(CopyBuffer { src, src_off, dst, dst_off, len }, 0)?;
                }
            }
            115 | 116 => {
                let to_image = op == 115;
                let src = vk.get(r.u64()?, if to_image { Kind::Buffer } else { Kind::Image })?;
                if !to_image { ensure(matches!(r.u32()?, 1 | 6))?; } // GENERAL or TRANSFER_SRC_OPTIMAL
                let dst = vk.get(r.u64()?, if to_image { Kind::Image } else { Kind::Buffer })?;
                if to_image { ensure(matches!(r.u32()?, 1 | 7))?; } // GENERAL or TRANSFER_DST_OPTIMAL
                let info = vk.image_info(if to_image { dst } else { src })?;
                let regions = r.count()?;
                ensure(regions != 0)?;
                for _ in 0..regions {
                    let (offset, row_pitch, rect) = image_copy(r, info)?;
                    let cmd = if to_image { BufferToImage { src, dst, offset, row_pitch, rect } }
                        else { ImageToBuffer { src, dst, offset, row_pitch, rect } };
                    self.push(cmd, 0)?;
                }
            }
            113 | 114 | 122 => {
                let src = vk.get(r.u64()?, Kind::Image)?;
                ensure(matches!(r.u32()?, 1 | 6))?; // GENERAL or TRANSFER_SRC_OPTIMAL
                let dst = vk.get(r.u64()?, Kind::Image)?;
                ensure(matches!(r.u32()?, 1 | 7))?; // GENERAL or TRANSFER_DST_OPTIMAL
                let formats = [vk.image_info(src)?.format, vk.image_info(dst)?.format];
                let n = r.count()?;
                ensure(n != 0)?;
                if op == 114 {
                    // The filter follows the regions on the wire.
                    ensure(n <= r.remaining() / BLIT_BYTES)?;
                    let regions = (0..n).map(|_| image_region(r, formats, true)).collect::<Result<Vec<_>>>()?;
                    let op = ImageOp::Blit(match r.u32()? {
                        0 => FilterMode::Nearest, 1 => FilterMode::Linear, _ => return Err(Fatal),
                    });
                    for region in regions { self.push(ImageToImage { src, dst, op, region }, 0)?; }
                } else {
                    let op = if op == 113 { ImageOp::Copy } else { ImageOp::Resolve };
                    for _ in 0..n {
                        let region = image_region(r, formats, false)?;
                        self.push(ImageToImage { src, dst, op, region }, 0)?;
                    }
                }
            }
            117 | 118 => {
                let id = r.u64()?;
                let dst = vk.get(id, Kind::Buffer)?;
                let (offset, size) = (r.u64()?, r.u64()?);
                if op == 117 {
                    ensure(size <= MAX_UPDATE_BYTES as u64)?;
                    self.push(UpdateBuffer { dst, offset, data: r.blob(size)?.into() }, size)?;
                } else {
                    let len = if size == u64::MAX {
                        vk.size(id)?.checked_sub(offset).ok_or(Fatal)? & !3
                    } else { size };
                    self.push(FillBuffer { dst, offset, len, word: r.u32()? }, 0)?;
                }
            }
            126 | 204 => {
                barriers(vk, r, op == 204)?;
                self.push(Barrier, 0)?;
            }
            132 => {
                let id = r.u64()?;
                let layout = vk.get(id, Kind::PipelineLayout)?;
                let (stages, offset, size) = (r.u32()?, r.u32()?, r.u32()?);
                vk.check_push(id, stages, offset, size)?;
                let data = r.blob(u64::from(size))?;
                for (point, mask) in self.points.iter_mut().zip([1 | 16, 32]) {
                    if stages & mask != 0 { point.push_constants(layout, offset as usize, data); }
                }
            }
            133 | 168 => {
                r.ptr()?;
                r.header(43)?;
                let pass = vk.recording.passes.get(&r.u64()?).ok_or(Fatal)?;
                let fb = vk.recording.framebuffers.get(&r.u64()?).ok_or(Fatal)?;
                let (command, area) = fb.begin(r, pass, op == 168)?;
                ensure(self.pass.replace((pass.attachments, area)).is_none())?;
                self.push(command, 0)?;
            }
            135 | 170 => {
                if op == 170 { r.ptr()?; r.header(1000109006)?; }
                self.pass.take().ok_or(Fatal)?;
                self.push(EndRenderPass, 0)?;
            }
            _ => return Err(Fatal),
        }
        Ok(())
    }
}

/// VkImageSubresourceLayers of the only level and layer of an image.
fn subresource(r: &mut Reader<'_>, format: ImageFormat) -> Result<()> {
    ensure(graphics::four_words(r)? == [if format.is_depth() { 2 } else { 1 }, 0, 0, 1])
}

/// VkImageBlit has a subresource, an array length and two corners for each image.
const BLIT_BYTES: usize = 2 * (16 + 8 + 24);

/// VkImageCopy and VkImageResolve have an offset for each image and one
/// extent. VkImageBlit has two corners for each image.
fn image_region(r: &mut Reader<'_>, formats: [ImageFormat; 2], corners: bool) -> Result<ImageRegion> {
    let mut images = [[0; 4]; 2];
    for (image, format) in images.iter_mut().zip(formats) {
        subresource(r, format)?;
        if corners {
            r.array(2)?;
            let [[x0, y0, z0], [x1, y1, z1]] = [[r.u32()?, r.u32()?, r.u32()?], [r.u32()?, r.u32()?, r.u32()?]];
            ensure(matches!((z0, z1), (0, 1) | (1, 0)))?;
            *image = [x0, y0, x1, y1];
        } else {
            let (x, y) = (r.u32()?, r.u32()?);
            ensure(r.u32()? == 0)?;
            *image = [x, y, x, y];
        }
    }
    if !corners {
        let (width, height) = (r.u32()?, r.u32()?);
        ensure(r.u32()? == 1)?;
        for image in &mut images {
            image[2] = image[2].checked_add(width).ok_or(Fatal)?;
            image[3] = image[3].checked_add(height).ok_or(Fatal)?;
        }
    }
    let [src, dst] = images;
    Ok(ImageRegion { src, dst })
}

fn image_copy(r: &mut Reader<'_>, image: ImageCreateInfo) -> Result<(u64, u32, [u32; 4])> {
    let (offset, row, rows) = (r.u64()?, r.u32()?, r.u32()?);
    let texel = image.format.bytes_per_texel();
    ensure(offset % u64::from(texel) == 0)?;
    subresource(r, image.format)?;
    let (x, y, z) = (r.u32()?, r.u32()?, r.u32()?);
    let (width, height, depth) = (r.u32()?, r.u32()?, r.u32()?);
    ensure(z == 0 && depth == 1 && (rows == 0 || rows >= height))?;
    ensure(width > 0 && width <= image.width.saturating_sub(x))?;
    ensure(height > 0 && height <= image.height.saturating_sub(y))?;
    let stride = if row == 0 { width } else { row };
    ensure(stride >= width)?;
    Ok((offset, stride.checked_mul(texel).ok_or(Fatal)?, [x, y, width, height]))
}

fn barriers(vk: &Vulkan, r: &mut Reader<'_>, v2: bool) -> Result<()> {
    if v2 { r.ptr()?; r.header(1000314003)?; } else { r.skip(8)?; }
    r.u32()?; // dependencyFlags
    // VkExec emits a full barrier for the dependency, including when all
    // three arrays are empty. Decode every referenced object regardless.
    for (i, ty) in [46, 44, 45].into_iter().enumerate() {
        for _ in 0..r.count()? {
            r.header(if v2 { 1000314000 + i as u32 } else { ty })?;
            r.skip(if v2 { 32 } else { 8 })?;
            match i {
                1 => {
                    r.skip(8)?;
                    vk.check(r.u64()?, Kind::Buffer)?;
                    r.skip(16)?;
                }
                2 => {
                    r.skip(16)?;
                    vk.check(r.u64()?, Kind::Image)?;
                    r.skip(20)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(vk: &mut Vulkan, op: u32, dispatch: u64, encode: impl FnOnce(&mut Writer)) -> Result<Vec<u8>> {
        let mut request = Writer::default();
        request.u64(dispatch);
        encode(&mut request);
        let mut r = Reader::new(&request.0);
        let mut reply = Writer::default();
        vk.record(op, &mut r, &mut reply)?;
        ensure(r.remaining() == 0)?;
        Ok(reply.0)
    }

    #[test]
    fn interleaved_bind_points_restore_push_snapshots_and_clip_draws_to_the_render_area() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Device, None).unwrap();
        let mut layout = Writer::default();
        layout.u64(1);
        layout.u64(1);
        layout.chain(30, &[]);
        layout.u32(0);
        layout.zeros(12); // no sets
        layout.u32(2);
        layout.u64(2);
        layout.words(&[17, 0, 4, 32, 4, 8]);
        layout.u64(0);
        layout.u64(1);
        layout.u64(2);
        vk.resource(68, &mut Reader::new(&layout.0), &mut Writer::default()).unwrap();
        let layout = vk.get(2, Kind::PipelineLayout).unwrap();

        let mut pass = Writer::default();
        pass.u64(1);
        pass.chain(38, &[]);
        pass.words(&[0, 1]);
        pass.u64(1);
        pass.words(&[0, 37, 1, 0, 0, 2, 1, 0, 1]);
        pass.u32(1);
        pass.u64(1);
        pass.words(&[0, 0]);
        pass.zeros(12);
        pass.u32(1);
        pass.u64(1);
        pass.words(&[0, 2]);
        pass.zeros(40);
        let attachments = Pass::read(&mut Reader::new(&pass.0), false, &vk.caps.images).unwrap().attachments;
        let draw = DrawConfig { attachments, streams: [None; 2], viewport: None, scissor: None };
        for (id, draw) in [(3, None), (4, Some(draw))] {
            vk.insert(id, Kind::Pipeline, Some(Handle(100 + id))).unwrap();
            vk.recording.pipelines.insert(id, Pipeline { layout, draw });
        }

        let mut batch = Batch { remaining: vk.budget, ..Default::default() };
        let push = |b: &mut Batch, stages, offset, data: &[u8]| {
            let mut r = Writer::default();
            r.u64(2);
            r.words(&[stages, offset, data.len() as u32]);
            r.u64(data.len() as u64);
            r.0.extend_from_slice(data);
            b.decode(&vk, 132, &mut Reader::new(&r.0))
        };
        let op = |b: &mut Batch, code, words: &[u32]| {
            let mut w = Writer::default();
            w.words(words);
            let mut r = Reader::new(&w.0);
            b.decode(&vk, code, &mut r).unwrap();
            assert_eq!(r.remaining(), 0);
        };
        assert_eq!(push(&mut batch, 32, 0, &[1; 4]), Err(Fatal));
        push(&mut batch, 32, 4, &[1; 8]).unwrap();
        push(&mut batch, 17, 0, &[2; 4]).unwrap();
        op(&mut batch, 93, &[1, 3, 0]);
        op(&mut batch, 93, &[0, 4, 0]);
        op(&mut batch, 110, &[1, 2, 3]);
        batch.pass = Some((attachments, [4, 7, 9, 5]));
        let viewport = [4f32, 15., 12., -8., 0., 1.];
        op(&mut batch, 94, &[0, 1, 1, 0].into_iter().chain(viewport.map(f32::to_bits)).collect::<Vec<_>>());
        op(&mut batch, 95, &[0, 1, 1, 0, 0, 8, 10, 8]);
        op(&mut batch, 106, &[3, 1, 0, 0]);
        batch.pass = None;
        push(&mut batch, 32, 8, &[3; 4]).unwrap();
        op(&mut batch, 110, &[4, 5, 6]);
        use RecordCmd::*;
        assert!(matches!(batch.commands.as_slice(), [
            BindPipeline(Handle(103)), PushConstants { offset: 4, data: a }, Dispatch([1, 2, 3]),
            BindPipeline(Handle(104)), PushConstants { offset: 0, data: b },
            SetViewport(v), SetScissor([4, 8, 6, 4]), Draw { count: 3, .. },
            BindPipeline(Handle(103)), PushConstants { offset: 4, data: c }, Dispatch([4, 5, 6]),
        ] if a.as_ref() == [1; 8] && b.as_ref() == [2; 4] && c.as_ref() == [1, 1, 1, 1, 3, 3, 3, 3]
            && *v == viewport));
    }

    #[test]
    fn image_commands_check_the_bytes_of_every_region() {
        let mut vk = Vulkan::soft().unwrap();
        let info = ImageCreateInfo { width: 8, height: 8, format: ImageFormat::Rgba8, row_pitch: None,
            usage: ImageUsage::TRANSFER_SRC | ImageUsage::TRANSFER_DST, samples: Samples::One };
        for id in [1, 2] {
            let image = Handle(100 + id);
            vk.insert(id, Kind::Image, Some(image)).unwrap();
            vk.resources.images.insert(image.0, info);
        }
        let decode = |op: u32, count: u32, regions: usize| {
            let mut w = Writer::default();
            w.u64(1);
            w.u32(6);
            w.u64(2);
            w.u32(7);
            w.u32(count);
            w.u64(count.into());
            for _ in 0..regions {
                for _ in 0..2 {
                    w.words(&[1, 0, 0, 1]);
                    if op == 114 { w.u64(2); w.words(&[0, 0, 0, 4, 4, 1]); } else { w.words(&[0, 0, 0]); }
                }
                if op != 114 { w.words(&[4, 4, 1]); }
            }
            if op == 114 { w.u32(0); }
            let mut batch = Batch { remaining: vk.budget, ..Default::default() };
            batch.decode(&vk, op, &mut Reader::new(&w.0)).map(|_| batch.commands)
        };
        for (op, expected) in [(113, ImageOp::Copy), (122, ImageOp::Resolve), (114, ImageOp::Blit(FilterMode::Nearest))] {
            let commands = decode(op, 3, 3).unwrap();
            assert_eq!(commands.len(), 3);
            assert!(commands.iter().all(|c| matches!(c, RecordCmd::ImageToImage { op, region, .. }
                if *op == expected && *region == ImageRegion { src: [0, 0, 4, 4], dst: [0, 0, 4, 4] })), "{op}");
            for count in [0, 4, 64] { assert!(decode(op, count, 3).is_err(), "{op} {count}"); }
        }
    }

    #[test]
    fn record_copy_submit_reset_and_release_pool() {
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(1, Kind::Device, None).unwrap();
        let reply = send(&mut vk, 85, 1, |w| {
            w.u64(1);
            w.chain(39, &[]);
            w.words(&[2, 0]);
            w.u64(0);
            w.u64(1);
            w.u64(2);
        }).unwrap();
        assert_eq!(reply.len(), 20);
        send(&mut vk, 88, 1, |w| {
            w.u64(1);
            w.chain(40, &[]);
            w.u64(2);
            w.words(&[0, 1]);
            w.u64(1);
            w.u64(3);
        }).unwrap();
        let mut budget = vk.budget;
        assert!(vk.executable(3, &mut budget).is_err());
        let memory = vk.create(GpuOp::AllocateMemory { len: 64, align: 16, place: Placement::HostVisible }).unwrap();
        let buffer = vk.create(GpuOp::CreateBuffer {
            size: 64, usage: BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST,
        }).unwrap();
        vk.done(GpuOp::BindBufferMemory { buffer, memory, offset: 0 }).unwrap();
        vk.insert(4, Kind::Buffer, Some(buffer)).unwrap();
        send(&mut vk, 90, 3, |w| {
            w.u64(1);
            w.chain(42, &[]);
            w.u32(0);
            w.u64(0);
        }).unwrap();
        send(&mut vk, 117, 3, |w| {
            w.u64(4);
            w.u64(0);
            w.u64(4);
            w.u64(4);
            w.u32(0x12345678);
        }).unwrap();
        send(&mut vk, 126, 3, |w| {
            w.words(&[4096, 4096, 0, 1]);
            w.u64(1);
            w.chain(46, &[]);
            w.words(&[4096, 2048]);
            w.zeros(24);
        }).unwrap();
        send(&mut vk, 112, 3, |w| {
            w.u64(4);
            w.u64(4);
            w.u32(1);
            w.u64(1);
            w.u64(0);
            w.u64(32);
            w.u64(4);
        }).unwrap();
        assert!(vk.executable(3, &mut budget).is_err());
        send(&mut vk, 91, 3, |_| {}).unwrap();
        let cmd = vk.executable(3, &mut budget).unwrap();
        assert!(vk.recording.bytes > 0);
        let reply = vk.call(GpuOp::Submit { commands: Arc::from([cmd]), fence: None }).unwrap();
        assert!(matches!(reply, GpuReply::Submit(SubmitOutcome::Submitted(_))));
        let bytes = vk.call(GpuOp::ReadMemory { memory, offset: 32, len: 4 }).unwrap();
        assert_eq!(bytes, GpuReply::Bytes(Arc::from([0x78, 0x56, 0x34, 0x12])));
        send(&mut vk, 87, 1, |w| { w.u64(2); w.u32(1); }).unwrap();
        assert!(vk.executable(3, &mut budget).is_err());
        assert_eq!(vk.recording.bytes, 0);
        send(&mut vk, 86, 1, |w| { w.u64(2); w.u64(0); }).unwrap();
        assert!(vk.recording.buffers.is_empty() && vk.recording.pools.is_empty());
        assert!(vk.get(3, Kind::Command).is_err());
    }

    #[test]
    fn image_copy_pitch_checks_multiplication_and_packed_rows() {
        let image = ImageCreateInfo { width: 10, height: 12, format: ImageFormat::Rgba8,
            row_pitch: None, usage: ImageUsage::TRANSFER_SRC, samples: Samples::One };
        let read = |row, image| {
            let mut w = Writer::default();
            w.u64(16);
            w.words(&[row, 0, 1, 0, 0, 1, 4, 5, 0, 6, 7, 1]);
            assert_eq!(w.0.len(), 56);
            image_copy(&mut Reader::new(&w.0), image)
        };
        let region = |row| read(row, image);
        assert_eq!(region(0), Ok((16, 24, [4, 5, 6, 7])));
        assert_eq!(region(16), Ok((16, 64, [4, 5, 6, 7])));
        assert_eq!(region(5), Err(Fatal));
        assert_eq!(region(1 << 30), Err(Fatal));
        assert_eq!(read(16, ImageCreateInfo { format: ImageFormat::D32F, ..image }), Err(Fatal));
        let half = ImageCreateInfo { format: ImageFormat::Rgba16F, ..image };
        assert_eq!(read(16, half), Ok((16, 128, [4, 5, 6, 7])));
        assert_eq!(read(1 << 29, half), Err(Fatal));
        assert_eq!(read(16, ImageCreateInfo { width: 9, ..image }), Err(Fatal));
        assert_eq!(read(16, ImageCreateInfo { height: 11, ..image }), Err(Fatal));
    }
}
