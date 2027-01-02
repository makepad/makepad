// SPDX-License-Identifier: MIT OR Apache-2.0
//! Guest-only execution. Never use the desktop context, trust an incoming
//! binary, submit a guest pushbuffer, or publish a guest-visible semaphore.
#![forbid(unsafe_code)]

use super::*;
use crate::gb202_runtime::guest as hw;
use std::collections::VecDeque;
use std::sync::{Weak, atomic::{AtomicBool, AtomicU64}};

mod compiler;
use compiler::{Compiler, Receipt};

fn lost() -> GpuError { GpuError::ContextLost(Fault::Lost) }

/// A weak capability. It cannot keep the GSP running past desktop shutdown.
#[derive(Clone)]
pub struct NvGuestFactory<'a,T: NvTransport> {
    device: Weak<hw::Device<'a,T>>,
}

impl<'a,T: NvTransport> NvDevice<'a,T> {
    /// Capture while holding the desktop lock. Open and destroy on a worker.
    pub fn guest_factory(&mut self) -> Result<NvGuestFactory<'a,T>, GpuError> {
        let crate::DeviceBackend::Gb202(rt) = &self.backend else { return Err(GpuError::Unsupported); };
        let device = rt.guests.as_ref().ok_or(GpuError::Unsupported)?;
        if rt.fault_va().is_some() || !device.healthy() { return Err(lost()); }
        Ok(NvGuestFactory { device: Arc::downgrade(device) })
    }
}

impl<'a,T: NvTransport> NvGuestFactory<'a,T> {
    pub fn healthy(&self) -> bool { self.device.upgrade().is_some_and(|device| device.healthy()) }

    /// The aggregate counter also includes frames owned by the VM's
    /// coherent import pool. Imported pages must already be charged.
    pub fn open(&self, cap: u64, used: Arc<AtomicU64>) -> Result<NvGuestContext<'a,T>, GpuError> {
        let queue = self.device.upgrade().ok_or_else(lost)?.open(cap, used)?;
        Ok(NvGuestContext {
            queue, compiler: Arc::default(),
            caps: GpuCaps { family: GpuFamily::Nv, image_alignment: u64::from(PITCH_TARGET_ALIGN), max_draw_bytes: DOMAIN_CBUF0_RING_BYTES as u32,
                // RGBA16F is encoded but unproven on hardware.
                images: ImageCaps::default(), ..GpuCaps::default() },
            next_mem: 0, memory: BTreeMap::new(), by_va: BTreeMap::new(), pending: BTreeMap::new(),
            kernels: Vec::new(), programs: Vec::new(), texture_slots: Vec::new(),
            submitted: 0, progress: Progress { done: 0, fault: None }, jobs: VecDeque::new(), held: 0,
        })
    }
}

struct Kernel {
    native: NvKernel,
    offsets: Vec<(usize, u64)>,
}

struct Indices {
    src: u64,
    off: u64,
    ty: IndexType,
    base: i32,
    count: u32,
    vertices: u64,
}

impl Indices {
    fn snapshot<T: NvTransport>(&self, queue: &hw::Queue<'_,T>) -> Result<(), GpuError> {
        // Acquire source bytes exactly once through the PAL atomic accessors
        // or the worker's own DMA. Validation and GR fetch see the same u32s.
        let width = self.ty.byte_len();
        let mut input = [0; PAGE as usize];
        let mut output = [0; PAGE as usize];
        let mut i = 0;
        while i < u64::from(self.count) {
            let n = (u64::from(self.count) - i).min(PAGE / 4);
            let bytes = &mut input[..(n * width) as usize];
            queue.read(self.src, self.off + i * width, bytes)?;
            for (word, dst) in bytes.chunks_exact(width as usize).zip(output.chunks_exact_mut(4)) {
                let index = match self.ty {
                    IndexType::U16 => u32::from(u16::from_le_bytes([word[0], word[1]])),
                    IndexType::U32 => u32::from_le_bytes([word[0], word[1], word[2], word[3]]),
                };
                let vertex = index.checked_add_signed(self.base).filter(|&v| u64::from(v) < self.vertices)
                    .ok_or(GpuError::OutOfBounds)?;
                dst.copy_from_slice(&vertex.to_le_bytes());
            }
            queue.index_write(i * 4, &output[..(n * 4) as usize])?;
            i += n;
        }
        Ok(())
    }
}

struct Job {
    submission: hw::Submission,
    indices: Option<Indices>,
}

impl Job {
    fn storage(&self) -> u64 {
        let j = &self.submission;
        (std::mem::size_of::<Self>() + 4 * j.methods.words.capacity() + j.qmds.capacity()
            + j.banks.capacity() + j.upload.capacity() + j.headers.capacity() + j.samplers.capacity()) as u64
    }
}

pub struct NvGuestContext<'a,T: NvTransport> {
    queue: hw::Queue<'a,T>,
    compiler: Arc<Compiler>,
    caps: GpuCaps,
    next_mem: u32,
    memory: BTreeMap<u32, (GpuMem, bool)>,
    by_va: BTreeMap<u64, u64>,
    pending: BTreeMap<(u64, u32), u64>,
    kernels: Vec<Kernel>,
    programs: Vec<DrawProgram>,
    texture_slots: Vec<Vec<(u32, Option<u32>)>>,
    submitted: u64,
    progress: Progress,
    jobs: VecDeque<Job>,
    held: u64,
}

impl<T: NvTransport> Bindings for NvGuestContext<'_,T> {
    fn base_va(&self, mem: MemId, off: u64, len: u64) -> Result<u64, GpuError> {
        let (m, _) = self.memory.get(&mem.0).ok_or(GpuError::InvalidHandle)?;
        if off.checked_add(len).is_none_or(|end| end > m.len) { return Err(GpuError::OutOfBounds); }
        Ok(m.va)
    }

    fn programs(&self) -> &[DrawProgram] { &self.programs }

    fn texture_table(&self) -> Option<(GpuPtr, bool)> { Some((GpuPtr(hw::TEXTURES), false)) }
}

impl<T: NvTransport> NvGuestContext<'_,T> {
    /// Trusted PAL provider only. Each result owns exactly ceil(len/4096)
    /// live bus frames assigned to this VM plus checked atomic accessors.
    /// The pool must retain its frames through destroy or quarantine.
    pub fn with_shared_memory(mut self, take: impl FnMut(u64) -> Option<hw::Pinned> + Send + 'static,
        faulted: Arc<AtomicBool>) -> Self {
        self.queue.provider(Box::new(take), faulted);
        self
    }

    /// Pair this with the same context in VkExec.
    pub fn isa_backend(&self) -> Arc<dyn IsaBackend> { self.compiler.clone() }

    fn check(&self) -> Result<(), GpuError> {
        self.progress.fault.or_else(|| self.queue.channel_fault()).map_or(Ok(()), |f| Err(GpuError::ContextLost(f)))
    }

    fn fail(&mut self, f: Fault) {
        self.progress.fault = Some(f);
        if self.queue.channel_fault().is_none() { self.queue.fault(); }
    }

    fn checked<R>(&mut self, result: Result<R, GpuError>) -> Result<R, GpuError> {
        if let Err(GpuError::ContextLost(f)) = result { self.fail(f); }
        result
    }

    fn kernel(&self, id: KernelId, params: &[u8], groups: [u32;3]) -> Result<&NvKernel, GpuError> {
        let k = self.kernels.get(id.0 as usize).ok_or(GpuError::InvalidHandle)?;
        if params.len() != k.native.desc.param_size as usize || groups.iter().zip(self.caps.max_groups).any(|(&n, max)| n > max) {
            return Err(GpuError::OutOfBounds);
        }
        for &(at, align) in &k.offsets {
            let raw = params.get(at..at + 8).ok_or(GpuError::OutOfBounds)?;
            let ptr = u64::from_le_bytes(raw.try_into().map_err(|_| GpuError::OutOfBounds)?);
            if !ptr.is_multiple_of(align) { return Err(GpuError::InvalidAlignment); }
            if self.by_va.range(..=ptr).next_back().is_none_or(|(_, &end)| ptr >= end) {
                return Err(GpuError::InvalidHandle);
            }
        }
        Ok(&k.native)
    }

    fn plan(&self, cmds: &[Cmd<'_>]) -> Result<(VecDeque<Job>, u64, u64), GpuError> {
        let rings = DomainRings {
            physical: true, qmd: hw::QMD, cbuf: hw::BANK, barrier: hw::BARRIER, qmd_put: 0, cbuf_put: 0, last: 0,
        };
        let mut jobs = VecDeque::new();
        let mut index_bytes = 0;
        let mut held = 0u64;
        let mut in_pass = false;
        let span = |id, off, len| self.base_va(id, off, len).map(|base| GpuPtr(base + off));
        for cmd in cmds {
            if in_pass && !matches!(cmd, Cmd::Draw { .. } | Cmd::EndPass | Cmd::Barrier) {
                return Err(GpuError::Unsupported);
            }
            let mut textures = TextureWrites::default();
            let mut indices = None;
            let mut upload = Vec::new();
            let op = match *cmd {
                Cmd::Barrier => continue, // Every command retires before the next.
                Cmd::Copy { src, src_off, dst, dst_off, len } => {
                    let src = span(src, src_off, len)?;
                    let dst = span(dst, dst_off, len)?;
                    DomainCmd::Copy { src, dst, bytes: len }
                }
                Cmd::Fill { dst, off, len, word } => {
                    if (off | len) % 4 != 0 { return Err(GpuError::InvalidAlignment); }
                    let dst = span(dst, off, len)?;
                    let count = u32::try_from(len / 4).map_err(|_| GpuError::OutOfBounds)?;
                    DomainCmd::Fill { dst, word, count }
                }
                Cmd::Write { dst, off, data } => {
                    if data.is_empty() || data.len() > MAX_UPDATE_BYTES { return Err(GpuError::OutOfBounds); }
                    let bytes = data.len() as u64;
                    if (off | bytes) % 4 != 0 { return Err(GpuError::InvalidAlignment); }
                    let dst = span(dst, off, bytes)?;
                    upload.extend_from_slice(data);
                    DomainCmd::Copy { src: GpuPtr(hw::UPLOAD), dst, bytes }
                }
                Cmd::ImageToBuffer { src, rect, dst, dst_off, row_pitch } => self.copy_rows(src, rect, dst, dst_off, row_pitch, false)?,
                Cmd::BufferToImage { src, src_off, row_pitch, dst, rect } => self.copy_rows(dst, rect, src, src_off, row_pitch, true)?,
                Cmd::ImageToImage { src, dst, op: ImageOp::Copy, region } => self.copy_image(src, dst, region)?,
                Cmd::ImageToImage { .. } => return Err(GpuError::Unsupported),
                Cmd::Dispatch { kernel, params, groups } => {
                    let kernel = self.kernel(kernel, params, groups)?;
                    if groups.contains(&0) { continue; }
                    DomainCmd::Dispatch { kernel, grid: groups, params }
                }
                Cmd::BeginPass { color, depth, clear, resolve } => {
                    if resolve.is_some() || depth.is_some() || clear.depth.is_some() { return Err(GpuError::Unsupported); }
                    in_pass = true;
                    DomainCmd::BeginPass { color: self.color_target(color)?, clear: clear.color }
                }
                Cmd::Draw { prog, index, count, first, instances, base_vertex, .. } => {
                    if !in_pass { return Err(GpuError::Unsupported); }
                    let mut draw = self.resolve_draw(cmd, &mut textures, true)?;
                    if count == 0 || instances == 0 { continue; }
                    let slots = &self.texture_slots[(prog.0 - 1) as usize];
                    if !draw.textures.iter().map(|t| (t.handle_cbuf_off, t.size_cbuf_off)).eq(slots.iter().copied()) {
                        return Err(GpuError::InvalidHandle);
                    }
                    if let Some(b) = index {
                        let src = self.base_va(b.mem, b.offset, 0)?;
                        let off = b.offset + u64::from(first) * b.ty.byte_len();
                        let words = u64::from(draw.program.words[0]);
                        let v = &draw.streams[0];
                        let vertices = if words == 0 { 1 << 32 } else { (v.len - words * 4) / u64::from(v.stride) + 1 };
                        indices = Some(Indices { src, off, ty: b.ty, base: base_vertex, count, vertices });
                        let bytes = u64::from(count) * 4;
                        index_bytes = index_bytes.max(bytes);
                        draw.index = Some((GpuPtr(hw::INDICES), bytes, true));
                        draw.first = 0;
                    }
                    DomainCmd::Draw(draw)
                }
                Cmd::EndPass => {
                    if !in_pass { return Err(GpuError::Unsupported); }
                    in_pass = false;
                    continue;
                }
            };
            let b = DomainBatch::encode_at(rings, &[op], true).map_err(gpu_error)?;
            let job = Job { submission: hw::Submission {
                methods: b.pb, copy: !b.copies.is_empty(), graphics: b.push == Ring::Push3d,
                qmds: b.qmds, banks: b.banks, upload, headers: textures.headers, samplers: textures.samplers,
            }, indices };
            held = held.checked_add(job.storage()).filter(|&v| v <= self.queue.budget().cap).ok_or(GpuError::BudgetExceeded)?;
            jobs.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
            jobs.push_back(job);
        }
        if in_pass { return Err(GpuError::Unsupported); }
        Ok((jobs, index_bytes, held))
    }

    fn advance(&mut self) -> Result<(), GpuError> {
        if !self.queue.ready()? { return Ok(()); }
        fence(Ordering::Acquire);
        if let Some(job) = self.jobs.pop_front() {
            // Snapshot only after all earlier writes, including compute or
            // copy in this same submit, have completed. No later command can
            // reuse even one index byte until this draw has retired.
            if let Some(indices) = job.indices { indices.snapshot(&self.queue)?; }
            self.queue.submit(job.submission)?;
        } else {
            self.jobs = VecDeque::new();
            self.queue.release_host(std::mem::take(&mut self.held));
            while self.pending.first_key_value().is_some_and(|(&(seq, _), _)| seq <= self.submitted) {
                let (_, va) = self.pending.pop_first().expect("pending");
                self.queue.recycle(va)?;
            }
            self.progress.done = self.submitted;
        }
        Ok(())
    }
}

impl<T: NvTransport> GpuContext for NvGuestContext<'_,T> {
    fn caps(&self) -> &GpuCaps { &self.caps }
    fn budget(&self) -> Budget { self.queue.budget() }

    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Result<GpuMem, GpuError> {
        self.check()?;
        let visible = place == Placement::HostVisible;
        let id = self.next_mem.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        let result = self.queue.allocate(len, align, visible);
        let va = self.checked(result)?;
        let m = GpuMem { id: MemId(id), va, len, host: None };
        self.by_va.insert(va, va + len);
        self.memory.insert(id, (m, visible));
        self.next_mem = id;
        Ok(m)
    }

    fn free(&mut self, mem: MemId, after: u64) {
        let Some((m, _)) = self.memory.remove(&mem.0) else { return; };
        self.by_va.remove(&m.va);
        if self.progress.fault.is_some() { return; }
        let seq = after.max(self.submitted);
        if seq > self.progress.done {
            self.pending.insert((seq, mem.0), m.va);
        } else if self.queue.recycle(m.va).is_err() {
            self.fail(Fault::Lost);
        }
    }

    fn host_len(&self, mem: GpuMem) -> Option<u64> {
        (self.memory.get(&mem.id.0) == Some(&(mem, true))).then_some(mem.len)
    }

    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Result<(), GpuError> {
        self.check()?;
        if !self.memory.get(&mem.0).is_some_and(|m| m.1) { return Err(GpuError::InvalidHandle); }
        self.queue.read(self.base_va(mem, off, dst.len() as u64)?, off, dst)
    }

    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Result<(), GpuError> {
        self.check()?;
        if !self.memory.get(&mem.0).is_some_and(|m| m.1) { return Err(GpuError::InvalidHandle); }
        self.queue.write(self.base_va(mem, off, data.len() as u64)?, off, data)
    }

    fn load_kernel(&mut self, _: &NativeKernel) -> Result<KernelId, GpuError> { Err(GpuError::Unsupported) }

    fn load_kernel_with_layout(&mut self, k: &NativeKernel, _: &ComputeLayout) -> Result<KernelId, GpuError> {
        self.check()?;
        let Receipt::Kernel(kernel, layout) = self.compiler.take()? else { return Err(GpuError::Unsupported); };
        if !Arc::ptr_eq(&k.code, &kernel.code) { return Err(GpuError::Unsupported); }
        let desc = kernel_desc(&kernel, true)?;
        if desc.param_size != layout.push_size || desc.local_mem_bytes != 0 { return Err(GpuError::Unsupported); }
        let id = u32::try_from(self.kernels.len()).map_err(|_| GpuError::OutOfMemory)?;
        let offsets = layout.buffers.iter().map(|b| (b.offset as usize, u64::from(b.alignment))).collect();
        let result = self.queue.program(&kernel.code);
        let program_va = self.checked(result)?;
        let native = NvKernel { program_va, code_len: kernel.code.len(), desc };
        self.kernels.push(Kernel { native, offsets });
        Ok(KernelId(id))
    }

    fn prepare_graphics(&mut self) -> Result<(), GpuError> { self.check() }

    fn load_draw(&mut self, d: &NativeDraw) -> Result<DrawProgId, GpuError> {
        self.check()?;
        let Receipt::Draw(draw, slots) = self.compiler.take()? else { return Err(GpuError::Unsupported); };
        if !Arc::ptr_eq(&d.code, &draw.code) { return Err(GpuError::Unsupported); }
        let id = u32::try_from(self.programs.len() + 1).map_err(|_| GpuError::OutOfMemory)?;
        let mut program = DrawProgram::decode(&draw, self.caps.max_draw_bytes)?;
        let result = self.queue.program(&draw.code);
        program.relocate(self.checked(result)?);
        self.programs.push(program);
        self.texture_slots.push(slots);
        Ok(DrawProgId(id))
    }

    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Result<Option<u64>, GpuError> {
        self.check()?;
        if self.progress.done != self.submitted { return Ok(None); }
        let seq = self.submitted.checked_add(1).ok_or_else(lost)?;
        let (jobs, bytes, held) = self.plan(cmds)?;
        let reserve = self.queue.reserve_indices(bytes);
        self.checked(reserve)?;
        self.queue.reserve_host(held)?;
        self.held = held;
        self.jobs = jobs;
        self.submitted = seq;
        Ok(Some(seq))
    }

    fn poll(&mut self) -> Progress {
        if self.progress.fault.is_none() { self.progress.fault = self.queue.channel_fault(); }
        if self.progress.fault.is_none() && self.progress.done != self.submitted {
            if let Err(e) = self.advance() {
                // An invalid late snapshot cancels this VM's remaining
                // commands without taking healthy hardware out of service.
                if let GpuError::ContextLost(f) = e { self.fail(f); }
                else { self.progress.fault = Some(Fault::Lost); }
            }
        }
        self.progress
    }

    fn destroy(mut self: Box<Self>) -> Teardown {
        self.jobs = VecDeque::new();
        self.queue.release_host(std::mem::take(&mut self.held));
        self.queue.close()
    }
}
