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
    pipelines: HashMap<u64, Pipeline>,
    passes: HashMap<u64, Pass>,
    framebuffers: HashMap<u64, Framebuffer>,
    pools: HashMap<u64, BTreeSet<u64>>,
    buffers: HashMap<u64, Commands>,
    bytes: u64,
}

#[derive(Default)]
struct Commands {
    pool: u64,
    batch: Option<Batch>,
    executable: bool,
    bytes: u64,
}

#[derive(Default)]
struct Batch {
    commands: Vec<RecordCmd>,
    pipeline: Option<Pipeline>,
    pass: Option<Attachments>,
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
        self.get(id, Kind::Command)
    }

    fn pipelines(&mut self, r: &mut Reader<'_>, w: &mut Writer, graphics: bool) -> Result<()> {
        r.null()?; // no pipeline cache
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
            let handle = self.create(op)?;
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
                        self.done(GpuOp::DestroyPipeline(handle))?;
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
                let pass = Pass::read(r, op == 167)?;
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
                self.recording.buffers.get_mut(&id).ok_or(Fatal)?.batch = Some(Batch::default());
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
                self.recording.buffers.get_mut(&id).ok_or(Fatal)?.executable = true;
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

    fn decode(&mut self, vk: &Vulkan, op: u32, r: &mut Reader<'_>) -> Result<()> {
        use RecordCmd::*;
        match op {
            93 => {
                let bind = r.u32()?;
                let id = r.u64()?;
                let pipeline = *vk.recording.pipelines.get(&id).ok_or(Fatal)?;
                ensure(bind == u32::from(pipeline.draw.is_none()))?;
                self.pipeline = Some(pipeline);
                self.push(BindPipeline(vk.get(id, Kind::Pipeline)?), 0)?;
                if let Some(draw) = pipeline.draw {
                    if let Some(view) = draw.viewport { self.push(SetViewport(view), 0)?; }
                    if let Some(rect) = draw.scissor { self.push(SetScissor(rect), 0)?; }
                }
            }
            94 | 95 => {
                ensure(r.u32()? == 0 && r.count()? == 1)?;
                let cmd = if op == 94 { SetViewport(graphics::viewport(r)?) } else { SetScissor(graphics::four_words(r)?) };
                self.push(cmd, 0)?;
            }
            103 => {
                let pipeline = self.pipeline.ok_or(Fatal)?;
                ensure(r.u32()? == u32::from(pipeline.draw.is_none()))?;
                ensure(vk.get(r.u64()?, Kind::PipelineLayout)? == pipeline.layout)?;
                let first = r.u32()?;
                let count = r.count()?;
                ensure(count > 0 && count <= r.remaining() / 8 && count as u64 <= self.remaining / 8)?;
                let mut sets = Vec::new();
                for _ in 0..count { sets.push(vk.get(r.u64()?, Kind::Set)?); }
                let bytes = 8 * sets.len() as u64;
                let offsets = r.count()?;
                ensure(offsets as u64 <= (self.remaining - bytes) / 4)?;
                let mut dynamic = Vec::new();
                for _ in 0..offsets { dynamic.push(r.u32()?); }
                self.push(BindDescriptorSets { first, sets: sets.into(), dynamic: dynamic.into() },
                    bytes + 4 * offsets as u64)?;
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
                let draw = self.pipeline.and_then(|pipeline| pipeline.draw).ok_or(Fatal)?;
                ensure(self.pass == Some(draw.attachments))?;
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
                ensure(self.pass.is_none() && self.pipeline.ok_or(Fatal)?.draw.is_none())?;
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
                if !to_image { r.u32()?; } // src layout
                let dst = vk.get(r.u64()?, if to_image { Kind::Image } else { Kind::Buffer })?;
                if to_image { r.u32()?; } // dst layout
                for _ in 0..r.count()? {
                    let (offset, row_pitch, rect) = image_copy(r)?;
                    let cmd = if to_image { BufferToImage { src, dst, offset, row_pitch, rect } }
                        else { ImageToBuffer { src, dst, offset, row_pitch, rect } };
                    self.push(cmd, 0)?;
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
                let layout = vk.get(r.u64()?, Kind::PipelineLayout)?;
                ensure(self.pipeline.ok_or(Fatal)?.layout == layout && r.u32()? != 0)?;
                let (offset, size) = (r.u32()?, r.u32()?);
                ensure(size <= vk.caps.max_push_bytes)?;
                let data = r.blob(u64::from(size))?.into();
                self.push(PushConstants { offset, data }, u64::from(size))?;
            }
            133 | 168 => {
                r.ptr()?;
                r.header(43)?;
                let pass = vk.recording.passes.get(&r.u64()?).ok_or(Fatal)?;
                let fb = vk.recording.framebuffers.get(&r.u64()?).ok_or(Fatal)?;
                ensure(self.pass.replace(pass.attachments).is_none())?;
                self.push(fb.begin(r, pass, op == 168)?, 0)?;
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

fn image_copy(r: &mut Reader<'_>) -> Result<(u64, u32, [u32; 4])> {
    let (offset, row, rows) = (r.u64()?, r.u32()?, r.u32()?);
    let [aspect, mip, layer, count] = graphics::four_words(r)?;
    ensure(matches!(aspect, 1 | 2) && (mip, layer, count) == (0, 0, 1))?;
    let (x, y, z) = (r.u32()?, r.u32()?, r.u32()?);
    let (width, height, depth) = (r.u32()?, r.u32()?, r.u32()?);
    ensure(z == 0 && depth == 1 && (rows == 0 || rows >= height))?;
    let stride = if row == 0 { width } else { row };
    ensure(stride >= width)?;
    Ok((offset, stride.checked_mul(4).ok_or(Fatal)?, [x, y, width, height]))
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
        let region = |row| {
            let mut w = Writer::default();
            w.u64(16);
            w.words(&[row, 0, 1, 0, 0, 1, 4, 5, 0, 6, 7, 1]);
            assert_eq!(w.0.len(), 56);
            image_copy(&mut Reader::new(&w.0))
        };
        assert_eq!(region(0), Ok((16, 24, [4, 5, 6, 7])));
        assert_eq!(region(16), Ok((16, 64, [4, 5, 6, 7])));
        assert_eq!(region(5), Err(Fatal));
        assert_eq!(region(1 << 30), Err(Fatal));
    }
}
