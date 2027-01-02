//! One producer owns the VM's queue credits. Each accepted request keeps one
//! credit through execution and fence retirement until its reply is consumed.
//! This also reserves completion space while the VMM is away servicing interrupts.

#![forbid(unsafe_code)]

use super::*;
use crate::qos::{GpuClass, GpuQosArbiter};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, Builder, JoinHandle, Scope, ScopedJoinHandle};
use std::time::{Duration, Instant};

pub type ShaderTask = Box<dyn FnOnce() + Send>;
/// Try to schedule on the host's shared pool. Return the task on backpressure
/// so the GPU worker can run it locally without losing a pipeline request.
pub type ShaderPool = Arc<dyn Fn(ShaderTask) -> Result<(), ShaderTask> + Send + Sync>;

/// The arbiter credits one context holds. Every limited class fits its limit.
struct Credits {
    arbiter: Arc<GpuQosArbiter>,
    class: GpuClass,
    seqs: [u64; 4],
    held: usize,
}

impl Credits {
    /// A free slot for one more submission, or an unlimited class's single slot.
    fn admit(&mut self, now_ns: u64) -> bool {
        if self.class.in_flight_limit().is_none() && self.held != 0 {
            return !self.arbiter.should_yield(self.class, now_ns);
        }
        self.held < self.seqs.len() && self.arbiter.try_begin(self.class, now_ns)
    }

    fn submitted(&mut self, seq: u64) {
        // An unlimited class keeps one credit until its newest sequence retires.
        if self.class.in_flight_limit().is_none() {
            self.seqs[0] = seq;
            self.held = 1;
        } else {
            self.seqs[self.held] = seq;
            self.held += 1;
        }
    }

    /// Give back a credit that `admit` took for work the context did not accept.
    fn refused(&self) {
        if self.class.in_flight_limit().is_some() || self.held == 0 {
            self.arbiter.end(self.class);
        }
    }

    fn retire(&mut self, done: u64) {
        let mut kept = 0;
        for i in 0..self.held {
            if self.seqs[i] > done {
                self.seqs[kept] = self.seqs[i];
                kept += 1;
            } else {
                self.arbiter.end(self.class);
            }
        }
        self.held = kept;
    }
}

impl Drop for Credits {
    fn drop(&mut self) {
        self.retire(u64::MAX);
    }
}

/// A [`GpuContext`] whose submissions pass its class's QoS admission. A held back
/// submission reports a full ring ([`SubmitOutcome::RingFull`]). Submit takes no
/// lock and allocates nothing.
pub struct QosContext<C, K> {
    inner: C,
    clock: K,
    credits: Credits,
}

impl<C: GpuContext, K: Fn() -> u64 + Send> QosContext<C, K> {
    /// `clock` must be the one that stamps the arbiter's motion and deadlines.
    pub fn new(inner: C, arbiter: Arc<GpuQosArbiter>, class: GpuClass, clock: K) -> Self {
        Self { inner, clock, credits: Credits { arbiter, class, seqs: [0; 4], held: 0 } }
    }

    pub fn class(&self) -> GpuClass { self.credits.class }
}

impl<C: GpuContext, K: Fn() -> u64 + Send> GpuContext for QosContext<C, K> {
    fn caps(&self) -> &GpuCaps { self.inner.caps() }
    fn budget(&self) -> Budget { self.inner.budget() }
    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Result<GpuMem, GpuError> {
        self.inner.alloc(len, align, place)
    }
    fn free(&mut self, mem: MemId, after: u64) { self.inner.free(mem, after) }
    fn host_len(&self, mem: GpuMem) -> Option<u64> { self.inner.host_len(mem) }
    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Result<(), GpuError> {
        self.inner.read_host(mem, off, dst)
    }
    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Result<(), GpuError> {
        self.inner.write_host(mem, off, data)
    }
    fn load_kernel(&mut self, k: &NativeKernel) -> Result<KernelId, GpuError> { self.inner.load_kernel(k) }
    fn load_kernel_with_layout(&mut self, k: &NativeKernel, layout: &ComputeLayout) -> Result<KernelId, GpuError> {
        self.inner.load_kernel_with_layout(k, layout)
    }
    fn prepare_graphics(&mut self) -> Result<(), GpuError> { self.inner.prepare_graphics() }
    fn load_draw(&mut self, d: &NativeDraw) -> Result<DrawProgId, GpuError> { self.inner.load_draw(d) }

    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Result<Option<u64>, GpuError> {
        if !self.credits.admit((self.clock)()) {
            return Ok(None);
        }
        let result = self.inner.try_submit(cmds);
        match result {
            Ok(Some(seq)) => self.credits.submitted(seq),
            _ => self.credits.refused(),
        }
        result
    }

    fn stop_with(&mut self, stop: Arc<AtomicBool>) { self.inner.stop_with(stop) }

    fn poll(&mut self) -> Progress {
        let progress = self.inner.poll();
        self.credits.retire(progress.done);
        progress
    }

    fn destroy(self: Box<Self>) -> Teardown {
        // Credits drop only after the channel has stopped.
        let Self { inner, credits: _credits, .. } = *self;
        Box::new(inner).destroy()
    }
}

pub struct WorkerConfig {
    pub capacity: usize,
    pub hang_deadline: Duration,
    pub shader_pool: Option<ShaderPool>,
    /// Schedule a device poll. This runs on the worker and must not wait.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Debug)]
pub struct GpuRequest {
    pub id: u64,
    pub op: GpuOp,
}

pub type TryEnqueueError = TrySendError<GpuRequest>;

#[derive(Debug, PartialEq, Eq)]
pub struct GpuResponse {
    pub id: u64,
    pub result: Result<GpuReply, GpuError>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GpuReply {
    Done,
    Handle(Handle),
    Bytes(Arc<[u8]>),
    Submit(SubmitOutcome),
    FenceStatus(bool),
    Shutdown(Teardown),
}

/// The device supplies a correlation ID. Later requests may complete before
/// an earlier submit. Accepted payloads are consumed and released on the worker.
#[derive(Debug)]
pub enum GpuOp {
    AllocateMemory { len: u64, align: u64, place: Placement },
    FreeMemory(Handle),
    WriteMemory { memory: Handle, offset: u64, data: Arc<[u8]> },
    ReadMemory { memory: Handle, offset: u64, len: usize },
    CreateBuffer { size: u64, usage: BufferUsage },
    BindBufferMemory { buffer: Handle, memory: Handle, offset: u64 },
    DestroyBuffer(Handle),
    CreateImage(ImageCreateInfo),
    BindImageMemory { image: Handle, memory: Handle, offset: u64 },
    DestroyImage(Handle),
    CreateSampler(SamplerCreateInfo),
    DestroySampler(Handle),
    CreateShaderModule(Arc<[u32]>),
    DestroyShaderModule(Handle),
    CreateDescriptorSetLayout(Arc<[DescriptorBinding]>),
    DestroyDescriptorSetLayout(Handle),
    AllocateDescriptorSet(Handle),
    UpdateDescriptor { set: Handle, write: DescriptorWrite },
    FreeDescriptorSet(Handle),
    CreatePipelineLayout { sets: Arc<[Handle]>, push: Option<PushRange> },
    DestroyPipelineLayout(Handle),
    CreateComputePipeline { layout: Handle, shader: Handle, entry: String },
    CreateGraphicsPipeline(GraphicsPipelineDesc),
    DestroyPipeline(Handle),
    CreateCommandBuffer,
    Record { cmd: Handle, commands: Arc<[RecordCmd]> },
    DestroyCommandBuffer(Handle),
    CreateFence,
    DestroyFence(Handle),
    ResetFence(Handle),
    FenceStatus(Handle),
    /// Wait for a fence armed by a preceding submit. An unarmed fence is invalid.
    WaitFence(Handle),
    /// RingFull is immediate. Submitted is returned only when the GPU retires
    /// the work, including submissions without a guest fence.
    Submit { commands: Arc<[Handle]>, fence: Option<Handle> },
    /// Close admission and request a final completion after teardown.
    Shutdown,
}

/// A typed command stream for a single recording, from begin through end.
#[derive(Debug)]
pub enum RecordCmd {
    BindPipeline(Handle),
    BindDescriptorSets { first: u32, sets: Arc<[Handle]>, dynamic: Arc<[u32]> },
    PushConstants { offset: u32, data: Arc<[u8]> },
    Dispatch([u32; 3]),
    Barrier,
    CopyBuffer { src: Handle, src_off: u64, dst: Handle, dst_off: u64, len: u64 },
    FillBuffer { dst: Handle, offset: u64, len: u64, word: u32 },
    UpdateBuffer { dst: Handle, offset: u64, data: Arc<[u8]> },
    BufferToImage { src: Handle, offset: u64, row_pitch: u32, dst: Handle, rect: [u32; 4] },
    ImageToBuffer { src: Handle, rect: [u32; 4], dst: Handle, offset: u64, row_pitch: u32 },
    ImageToImage { src: Handle, dst: Handle, op: ImageOp, region: ImageRegion },
    BeginRenderPass { color: Handle, depth: Option<Handle>, clear: Clear, resolve: Option<Resolve<Handle>> },
    EndRenderPass,
    SetViewport([f32; 6]),
    SetScissor([u32; 4]),
    BindVertexBuffers { first: u32, bindings: Arc<[(Handle, u64, u32)]> },
    BindIndexBuffer { buffer: Handle, offset: u64, ty: IndexType },
    Draw { count: u32, instances: u32, first: u32, first_instance: u32 },
    DrawIndexed { count: u32, instances: u32, first: u32, base_vertex: i32, first_instance: u32 },
}

impl RecordCmd {
    pub(super) fn record(&self, vm: &mut VkExec<impl GpuContext>, cmd: Handle) -> Result<(), GpuError> {
        match *self {
            Self::BindPipeline(p) => vm.bind_pipeline(cmd, p),
            Self::BindDescriptorSets { first, ref sets, ref dynamic } => vm.bind_descriptor_sets(cmd, first, sets, dynamic),
            Self::PushConstants { offset, ref data } => vm.push_constants(cmd, offset, data),
            Self::Dispatch(groups) => vm.dispatch(cmd, groups),
            Self::Barrier => vm.pipeline_barrier(cmd),
            Self::CopyBuffer { src, src_off, dst, dst_off, len } => vm.copy_buffer(cmd, src, src_off, dst, dst_off, len),
            Self::FillBuffer { dst, offset, len, word } => vm.fill_buffer(cmd, dst, offset, len, word),
            Self::UpdateBuffer { dst, offset, ref data } => vm.record_update(cmd, dst, offset, data.clone()),
            Self::BufferToImage { src, offset, row_pitch, dst, rect } => vm.copy_buffer_to_image(cmd, src, offset, row_pitch, dst, rect),
            Self::ImageToBuffer { src, rect, dst, offset, row_pitch } => vm.copy_image_to_buffer(cmd, src, rect, dst, offset, row_pitch),
            Self::ImageToImage { src, dst, op, region } => vm.image_to_image(cmd, src, dst, op, region),
            Self::BeginRenderPass { color, depth, clear, resolve } => vm.begin_resolve_pass(cmd, color, depth, clear, resolve),
            Self::EndRenderPass => vm.end_render_pass(cmd),
            Self::SetViewport(v) => vm.set_viewport(cmd, v),
            Self::SetScissor(s) => vm.set_scissor(cmd, s),
            Self::BindVertexBuffers { first, ref bindings } => vm.bind_vertex_buffers(cmd, first, bindings),
            Self::BindIndexBuffer { buffer, offset, ty } => vm.bind_index_buffer(cmd, buffer, offset, ty),
            Self::Draw { count, instances, first, first_instance } => vm.draw(cmd, count, instances, first, first_instance),
            Self::DrawIndexed { count, instances, first, base_vertex, first_instance } =>
                vm.draw_indexed(cmd, count, instances, first, base_vertex, first_instance),
        }
    }
}

struct Submission {
    seq: u64,
    submitted_at: Instant,
    id: u64,
    waits: Vec<u64>,
}

enum Completion {
    Reply(GpuReply),
    Pending,
    Shutdown,
}

impl GpuRequest {
    fn execute(self, vm: &mut VkExec<impl GpuContext>, pending: &mut VecDeque<Submission>)
        -> Result<Completion, GpuError> {
        use GpuOp::*;
        let reply = match self.op {
            AllocateMemory { len, align, place } => GpuReply::Handle(vm.allocate_memory(len, align, place)?),
            CreateBuffer { size, usage } => GpuReply::Handle(vm.create_buffer(size, usage)?),
            CreateImage(info) => GpuReply::Handle(vm.create_image(info)?),
            CreateSampler(info) => GpuReply::Handle(vm.create_sampler(info)?),
            CreateShaderModule(words) => GpuReply::Handle(vm.create_shader_module(&words)?),
            CreateDescriptorSetLayout(bindings) => GpuReply::Handle(vm.create_descriptor_set_layout(&bindings)?),
            AllocateDescriptorSet(layout) => GpuReply::Handle(vm.allocate_descriptor_set(layout)?),
            CreatePipelineLayout { sets, push } => GpuReply::Handle(vm.create_pipeline_layout(&sets, push)?),
            CreateComputePipeline { layout, shader, entry } => GpuReply::Handle(vm.create_compute_pipeline(layout, shader, &entry)?),
            CreateGraphicsPipeline(desc) => GpuReply::Handle(vm.create_graphics_pipeline(desc)?),
            CreateCommandBuffer => GpuReply::Handle(vm.create_command_buffer()?),
            CreateFence => GpuReply::Handle(vm.create_fence()?),
            FenceStatus(fence) => GpuReply::FenceStatus(vm.fence_status(fence)?),
            ReadMemory { memory, offset, len } => {
                let mem = vm.host_range(memory, offset, len)?;
                let mut data = Vec::new();
                data.try_reserve_exact(len).map_err(|_| GpuError::OutOfMemory)?;
                data.resize(len, 0);
                vm.context().read_host(mem, offset, &mut data)?;
                GpuReply::Bytes(data.into())
            }
            Submit { commands, fence } => {
                match vm.submit(&commands, fence)? {
                    SubmitOutcome::RingFull => {
                        // Ring space can depend on a poll even before our first submit.
                        if pending.is_empty() { vm.poll_fences()?; }
                        GpuReply::Submit(SubmitOutcome::RingFull)
                    }
                    SubmitOutcome::Submitted(seq) => {
                        // A software queue has already run the work here, under
                        // its own watchdog, and lost the context if it was late.
                        let submitted_at = Instant::now();
                        pending.push_back(Submission { seq, submitted_at, id: self.id, waits: Vec::new() });
                        return Ok(Completion::Pending)
                    }
                }
            }
            WaitFence(fence) => {
                let seq = vm.fence_sequence(fence)?.ok_or(GpuError::InvalidHandle)?;
                if let Ok(index) = pending.binary_search_by_key(&seq, |s| s.seq) {
                    pending[index].waits.push(self.id);
                    return Ok(Completion::Pending)
                }
                GpuReply::Done
            }
            FreeMemory(h) => { vm.free_memory(h)?; GpuReply::Done }
            WriteMemory { memory, offset, data } => { vm.write_memory(memory, offset, &data)?; GpuReply::Done }
            BindBufferMemory { buffer, memory, offset } => { vm.bind_buffer_memory(buffer, memory, offset)?; GpuReply::Done }
            DestroyBuffer(h) => { vm.destroy_buffer(h)?; GpuReply::Done }
            BindImageMemory { image, memory, offset } => { vm.bind_image_memory(image, memory, offset)?; GpuReply::Done }
            DestroyImage(h) => { vm.destroy_image(h)?; GpuReply::Done }
            DestroySampler(h) => { vm.destroy_sampler(h)?; GpuReply::Done }
            DestroyShaderModule(h) => { vm.destroy_shader_module(h)?; GpuReply::Done }
            DestroyDescriptorSetLayout(h) => { vm.destroy_descriptor_set_layout(h)?; GpuReply::Done }
            UpdateDescriptor { set, write } => { vm.update_descriptor(set, write)?; GpuReply::Done }
            FreeDescriptorSet(h) => { vm.free_descriptor_set(h)?; GpuReply::Done }
            DestroyPipelineLayout(h) => { vm.destroy_pipeline_layout(h)?; GpuReply::Done }
            DestroyPipeline(h) => { vm.destroy_pipeline(h)?; GpuReply::Done }
            Record { cmd, commands } => { vm.record(cmd, &commands)?; GpuReply::Done }
            DestroyCommandBuffer(h) => { vm.destroy_command_buffer(h)?; GpuReply::Done }
            DestroyFence(h) => { vm.destroy_fence(h)?; GpuReply::Done }
            ResetFence(h) => { vm.reset_fence(h)?; GpuReply::Done }
            Shutdown => return Ok(Completion::Shutdown),
        };
        Ok(Completion::Reply(reply))
    }
}

struct Queue {
    requests: Receiver<GpuRequest>,
    replies: SyncSender<GpuResponse>,
    closing: Arc<AtomicBool>,
    config: WorkerConfig,
}

impl Queue {
    fn complete(&self, id: u64, result: Result<GpuReply, GpuError>) {
        // Only this thread can publish, every reply has a reserved slot, and
        // the receiver lives through join, even when the owner drops the worker.
        if self.replies.try_send(GpuResponse { id, result }).is_err() {
            panic!("GPU completion queue lost a reserved slot")
        }
        (self.config.wake)();
    }

    fn retire(&self, submission: Submission, result: Result<(), GpuError>) {
        self.complete(submission.id, result.clone().map(|_| GpuReply::Submit(SubmitOutcome::Submitted(submission.seq))));
        for id in submission.waits { self.complete(id, result.clone().map(|_| GpuReply::Done)); }
    }

    fn run(mut self, mut vm: VkExec<impl GpuContext>) -> Teardown {
        const POLL_INTERVAL: Duration = Duration::from_micros(250);
        vm.set_shader_pool(self.config.shader_pool.take());
        vm.stop_with(self.closing.clone());
        let mut pending = VecDeque::<Submission>::new();
        let mut deferred = None;
        let mut last_id = None;
        let fault = loop {
            // Check even with a constantly readable request queue. Only the
            // oldest timestamp matters because the timeline is ordered.
            if let Some(first) = pending.front() {
                if first.submitted_at.elapsed() >= self.config.hang_deadline { break Some(Fault::Timeout) }
                let done = match vm.poll_fences() {
                    Ok(done) => done,
                    Err(GpuError::ContextLost(fault)) => break Some(fault),
                    Err(_) => break Some(Fault::Lost),
                };
                while pending.front().is_some_and(|s| s.seq <= done) {
                    if let Some(s) = pending.pop_front() { self.retire(s, Ok(())); }
                }
            }

            let request = if let Some(first) = pending.front() {
                let left = self.config.hang_deadline.saturating_sub(first.submitted_at.elapsed());
                let delay = POLL_INTERVAL.min(left);
                if deferred.is_some() {
                    if self.closing.load(Ordering::Acquire) { break Some(Fault::Lost) }
                    thread::park_timeout(delay);
                    continue
                }
                match self.requests.recv_timeout(delay) {
                    Ok(req) => req,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break Some(Fault::Lost),
                }
            } else if let Some(req) = deferred.take() {
                req
            } else {
                let Ok(req) = self.requests.recv() else { break None };
                req
            };
            if let Some(first) = pending.front() {
                // Preserve queue order across compiler jobs. Neither linking
                // nor a pool handoff may occupy an active GPU watchdog.
                let drain = matches!(request.op, GpuOp::Shutdown | GpuOp::CreateShaderModule(_)
                    | GpuOp::CreateComputePipeline { .. } | GpuOp::CreateGraphicsPipeline(_));
                if drain || first.submitted_at.elapsed() >= self.config.hang_deadline {
                    deferred = Some(request);
                    continue
                }
            }
            let id = request.id;
            match request.execute(&mut vm, &mut pending) {
                Ok(Completion::Reply(reply)) => self.complete(id, Ok(reply)),
                Ok(Completion::Pending) => {}
                Ok(Completion::Shutdown) => {
                    last_id = Some(id);
                    break None
                }
                Err(GpuError::ContextLost(fault)) => {
                    last_id = Some(id);
                    break Some(fault)
                }
                Err(e) => self.complete(id, Err(e)),
            }
        };

        // Release the channel before reporting loss. No operation, even an
        // object-table lookup, can reach the old context after this point.
        let report = vm.destroy();
        if let Some(fault) = fault {
            let lost = || Err(GpuError::ContextLost(fault));
            for s in pending { self.retire(s, Err(GpuError::ContextLost(fault))); }
            if let Some(id) = last_id { self.complete(id, lost()); }
            for request in deferred.into_iter().chain(&self.requests) {
                let id = request.id;
                drop(request);
                self.complete(id, lost());
            }
        } else if let Some(id) = last_id {
            self.complete(id, Ok(GpuReply::Shutdown(report)));
        }
        report
    }
}

enum WorkerThread<'scope> {
    Owned(JoinHandle<Teardown>),
    Scoped(ScopedJoinHandle<'scope, Teardown>),
}

/// Device-side endpoint. Only shutdown and drop join the dedicated thread.
/// Scoped workers can borrow a transport for the VM's lifetime.
pub struct GpuWorker<'scope> {
    requests: Option<SyncSender<GpuRequest>>,
    replies: Receiver<GpuResponse>,
    closing: Arc<AtomicBool>,
    available: usize,
    worker: Option<WorkerThread<'scope>>,
}

impl GpuWorker<'static> {
    pub fn spawn(builder: Builder, ctx: impl GpuContext + 'static, isa: Arc<dyn IsaBackend>, config: WorkerConfig)
        -> std::io::Result<Self> {
        Self::start(config, |queue| {
            builder.spawn(move || queue.run(VkExec::new(ctx, isa))).map(WorkerThread::Owned)
        })
    }
}

impl<'scope> GpuWorker<'scope> {
    pub fn spawn_scoped<'env>(scope: &'scope Scope<'scope, 'env>, builder: Builder, ctx: impl GpuContext + 'scope,
        isa: Arc<dyn IsaBackend>, config: WorkerConfig) -> std::io::Result<Self> {
        Self::start(config, |queue| {
            builder.spawn_scoped(scope, move || queue.run(VkExec::new(ctx, isa))).map(WorkerThread::Scoped)
        })
    }

    fn start(config: WorkerConfig, spawn: impl FnOnce(Queue) -> std::io::Result<WorkerThread<'scope>>)
        -> std::io::Result<Self> {
        let available = config.capacity;
        if available == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "zero GPU queue capacity"))
        }
        let (tx, requests) = mpsc::sync_channel(available);
        let (replies, rx) = mpsc::sync_channel(available);
        let closing = Arc::new(AtomicBool::new(false));
        let worker = spawn(Queue { requests, replies, config, closing: closing.clone() })?;
        Ok(Self { requests: Some(tx), replies: rx, closing, available, worker: Some(worker) })
    }

    /// On Full the caller retains ownership and can retry the same descriptor.
    pub fn try_enqueue(&mut self, req: GpuRequest) -> Result<(), TryEnqueueError> {
        let Some(tx) = &self.requests else { return Err(TryEnqueueError::Disconnected(req)) };
        if self.available == 0 { return Err(TryEnqueueError::Full(req)) }
        let close = matches!(req.op, GpuOp::Shutdown);
        tx.try_send(req)?;
        self.available -= 1;
        if close { self.requests = None; }
        Ok(())
    }

    pub fn try_recv(&mut self) -> Result<GpuResponse, TryRecvError> {
        let reply = self.replies.try_recv()?;
        self.available += 1;
        Ok(reply)
    }

    fn join(&mut self) -> thread::Result<Teardown> {
        self.closing.store(true, Ordering::Release);
        self.requests = None;
        match self.worker.take() {
            Some(WorkerThread::Owned(handle)) => handle.join(),
            Some(WorkerThread::Scoped(handle)) => handle.join(),
            None => Ok(Teardown::default()),
        }
    }

    /// Close and join, tearing down any unfinished GPU work. To drain fences
    /// first, enqueue Shutdown and consume the final responses before joining.
    pub fn shutdown(mut self) -> thread::Result<Teardown> { self.join() }
}

impl Drop for GpuWorker<'_> {
    fn drop(&mut self) {
        if self.join().is_err() { eprintln!("GPU worker panicked"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soft::{MockIsaBackend, SoftContext};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Device {
        worker: GpuWorker<'static>,
        events: Receiver<()>,
        wakes: Arc<AtomicUsize>,
    }

    impl Device {
        fn new(ctx: SoftContext, capacity: usize, hang_deadline: Duration) -> Self {
            let (tx, events) = mpsc::channel();
            let wakes = Arc::new(AtomicUsize::new(0));
            let count = wakes.clone();
            let wake = Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
                tx.send(()).unwrap();
            });
            let config = WorkerConfig { capacity, hang_deadline, shader_pool: None, wake };
            let worker = GpuWorker::spawn(Builder::new(), ctx, Arc::new(MockIsaBackend), config).unwrap();
            Self { worker, events, wakes }
        }

        fn send(&mut self, id: u64, op: GpuOp) {
            self.worker.try_enqueue(GpuRequest { id, op }).unwrap();
        }

        fn response(&mut self, id: u64) -> Result<GpuReply, GpuError> {
            self.events.recv_timeout(Duration::from_millis(800)).unwrap();
            let response = self.worker.try_recv().unwrap();
            assert_eq!(response.id, id);
            response.result
        }

        fn handle(&mut self, op: GpuOp) -> Handle {
            self.send(0, op);
            let GpuReply::Handle(h) = self.response(0).unwrap() else { panic!("missing handle") };
            h
        }
    }

    #[test]
    fn backpressure_retains_payload_and_reserves_completion_space() {
        let mut d = Device::new(SoftContext::new(1024), 1, Duration::from_secs(1));
        let memory = d.handle(GpuOp::AllocateMemory { len: 1024, align: 16, place: Placement::HostVisible });
        let data: Arc<[u8]> = Arc::from([0x5a; 1024]);
        let weak = Arc::downgrade(&data);
        d.send(1, GpuOp::ReadMemory { memory, offset: 1, len: usize::MAX });
        let write = GpuRequest { id: 2, op: GpuOp::WriteMemory { memory, offset: 0, data } };
        let Err(TryEnqueueError::Full(write)) = d.worker.try_enqueue(write) else { panic!("credit reused") };
        assert_eq!(weak.strong_count(), 1);
        assert_eq!(d.response(1), Err(GpuError::OutOfBounds));
        d.worker.try_enqueue(write).unwrap();
        assert_eq!(d.response(2), Ok(GpuReply::Done));
        assert_eq!(weak.strong_count(), 0);
        d.send(3, GpuOp::ReadMemory { memory, offset: 0, len: 1024 });
        assert_eq!(d.response(3), Ok(GpuReply::Bytes(Arc::from([0x5a; 1024]))));
        d.send(4, GpuOp::Shutdown);
        let after = GpuRequest { id: 5, op: GpuOp::CreateFence };
        assert!(matches!(d.worker.try_enqueue(after), Err(TryEnqueueError::Disconnected(GpuRequest { id: 5, .. }))));
        let report = Teardown { reclaimed_bytes: 1024, quarantined_bytes: 0 };
        assert_eq!(d.response(4), Ok(GpuReply::Shutdown(report)));
        assert_eq!(d.worker.shutdown().unwrap(), report);
        assert_eq!(d.wakes.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn recording_retains_only_the_shared_update_until_reset() {
        let mut d = Device::new(SoftContext::new(64), 1, Duration::from_secs(1));
        let memory = d.handle(GpuOp::AllocateMemory { len: 64, align: 16, place: Placement::Device });
        let dst = d.handle(GpuOp::CreateBuffer { size: 64, usage: BufferUsage::TRANSFER_DST });
        d.send(1, GpuOp::BindBufferMemory { buffer: dst, memory, offset: 0 });
        assert_eq!(d.response(1), Ok(GpuReply::Done));
        let cmd = d.handle(GpuOp::CreateCommandBuffer);
        let data: Arc<[u8]> = Arc::from([42; 64]);
        let bytes = Arc::downgrade(&data);
        let commands: Arc<[RecordCmd]> = Arc::from([RecordCmd::UpdateBuffer { dst, offset: 0, data }]);
        let stream = Arc::downgrade(&commands);
        d.send(2, GpuOp::Record { cmd, commands });
        assert_eq!(d.response(2), Ok(GpuReply::Done));
        assert_eq!((stream.strong_count(), bytes.strong_count()), (0, 1));
        d.send(3, GpuOp::Record { cmd, commands: Arc::from([RecordCmd::Barrier]) });
        assert_eq!(d.response(3), Ok(GpuReply::Done));
        assert_eq!(bytes.strong_count(), 0);
        assert_eq!(d.worker.shutdown().unwrap(), Teardown { reclaimed_bytes: 64, quarantined_bytes: 0 });
    }

    #[test]
    fn oldest_deadline_loses_submits_waits_and_future_work() {
        let mut d = Device::new(SoftContext::new(64), 4, Duration::from_millis(20));
        d.handle(GpuOp::AllocateMemory { len: 64, align: 16, place: Placement::Device });
        let fence = d.handle(GpuOp::CreateFence);
        d.send(1, GpuOp::Submit { commands: Arc::from([]), fence: Some(fence) });
        d.send(2, GpuOp::WaitFence(fence));
        d.send(3, GpuOp::Submit { commands: Arc::from([]), fence: None });
        let words: Arc<[u32]> = Arc::from([0; 128]);
        let held = Arc::downgrade(&words);
        d.send(4, GpuOp::CreateShaderModule(words));
        let lost = Err(GpuError::ContextLost(Fault::Timeout));
        for id in 1..=4 { assert_eq!(d.response(id), lost); }
        assert_eq!(held.strong_count(), 0);
        d.send(5, GpuOp::CreateCommandBuffer);
        d.send(6, GpuOp::FenceStatus(fence));
        d.send(7, GpuOp::Submit { commands: Arc::from([]), fence: None });
        for id in 5..=7 { assert_eq!(d.response(id), lost); }
        assert_eq!(d.worker.shutdown().unwrap(), Teardown { reclaimed_bytes: 64, quarantined_bytes: 0 });
        assert_eq!(d.wakes.load(Ordering::Relaxed), 9);
    }

    #[test]
    fn closing_the_worker_ends_a_long_software_submission() {
        const HALF: u64 = 32 << 20;
        let mut d = Device::new(SoftContext::new(2 * HALF), 1, Duration::from_secs(60));
        let memory = d.handle(GpuOp::AllocateMemory { len: 2 * HALF, align: 16, place: Placement::Device });
        let buffer = d.handle(GpuOp::CreateBuffer { size: 2 * HALF, usage: BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST });
        d.send(1, GpuOp::BindBufferMemory { buffer, memory, offset: 0 });
        assert_eq!(d.response(1), Ok(GpuReply::Done));
        let cmd = d.handle(GpuOp::CreateCommandBuffer);
        // Half a terabyte, which the software watchdog would end after ten seconds.
        let commands = (0..16384).map(|_| RecordCmd::CopyBuffer { src: buffer, src_off: 0, dst: buffer, dst_off: HALF, len: HALF }).collect();
        d.send(2, GpuOp::Record { cmd, commands });
        assert_eq!(d.response(2), Ok(GpuReply::Done));
        d.send(3, GpuOp::Submit { commands: Arc::from([cmd]), fence: None });
        let start = Instant::now();
        d.worker.shutdown().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    }

    #[test]
    fn rejected_recording_can_retry_and_ring_full_never_arms_a_deadline() {
        let mut ctx = SoftContext::new(64);
        ctx.set_ring_full(true);
        let mut d = Device::new(ctx, 3, Duration::ZERO);
        let cmd = d.handle(GpuOp::CreateCommandBuffer);
        let submit = || GpuOp::Submit { commands: Arc::from([cmd]), fence: None };
        d.send(1, GpuOp::Record { cmd, commands: Arc::from([RecordCmd::Barrier, RecordCmd::EndRenderPass]) });
        d.send(2, submit());
        d.send(3, GpuOp::Record { cmd, commands: Arc::from([RecordCmd::Barrier]) });
        assert_eq!(d.response(1), Err(GpuError::InvalidHandle));
        assert_eq!(d.response(2), Err(GpuError::InvalidHandle));
        assert_eq!(d.response(3), Ok(GpuReply::Done));
        d.send(4, submit());
        assert_eq!(d.response(4), Ok(GpuReply::Submit(SubmitOutcome::RingFull)));
        // Teardown must join even when every completion slot is occupied.
        for id in 5..=7 { d.send(id, GpuOp::CreateFence); }
        drop(d.worker);
        assert_eq!(d.wakes.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn compositor_and_realtime_ai_never_blocked_by_background_vm() {
        use GpuClass::*;
        let arbiter = Arc::new(GpuQosArbiter::default());
        let now = Arc::new(std::sync::atomic::AtomicU64::new(10_000_000_000));
        let context = |class| {
            let clock = now.clone();
            QosContext::new(SoftContext::new(64), arbiter.clone(), class, move || clock.load(Ordering::Relaxed))
        };
        let mut vm = context(GuestVm);
        let mut background = context(BackgroundAi);
        let mut realtime = context(RealtimeAi);
        let mut compositor = context(CompositorRt);

        // One background credit each: the second submission sees a full ring.
        assert_eq!(vm.try_submit(&[]), Ok(Some(1)));
        assert_eq!(vm.try_submit(&[]), Ok(None));
        assert_eq!(background.try_submit(&[]), Ok(Some(1)));
        for seq in 1..=4 { assert_eq!(realtime.try_submit(&[]), Ok(Some(seq))); }
        assert_eq!(realtime.try_submit(&[]), Ok(None), "four micro-batches in flight");
        for seq in 1..=8 { assert_eq!(compositor.try_submit(&[]), Ok(Some(seq))); }

        // Retired background work stays held back while realtime AI runs.
        vm.inner.advance_to(1);
        vm.poll();
        assert!(!arbiter.is_active(GuestVm));
        assert_eq!(vm.try_submit(&[]), Ok(None));
        realtime.inner.advance_to(4);
        realtime.poll();
        assert!(!arbiter.is_active(RealtimeAi));
        assert_eq!(vm.try_submit(&[]), Ok(Some(2)));

        // The deadline window holds everything below realtime AI, and no more.
        vm.inner.advance_to(2);
        vm.poll();
        arbiter.compositor_deadline(now.load(Ordering::Relaxed) + 1_000_000);
        assert_eq!(vm.try_submit(&[]), Ok(None));
        assert_eq!(realtime.try_submit(&[]), Ok(Some(5)));
        assert_eq!(compositor.try_submit(&[]), Ok(Some(9)));
        now.fetch_add(1_000_000, Ordering::Relaxed);
        compositor.inner.advance_to(8);
        compositor.poll();
        assert!(arbiter.is_active(CompositorRt), "the newest submission is still in flight");
        compositor.inner.advance_to(9);
        compositor.poll();
        assert!(!arbiter.is_active(CompositorRt));

        // A full hardware ring returns its credit, and teardown returns the rest.
        realtime.inner.set_ring_full(true);
        assert_eq!(realtime.try_submit(&[]), Ok(None));
        realtime.inner.advance_to(5);
        realtime.poll();
        assert!(!arbiter.is_active(RealtimeAi));
        assert_eq!(vm.try_submit(&[]), Ok(Some(3)));
        Box::new(vm).destroy();
        drop(background);
        assert!(!arbiter.is_active(GuestVm) && !arbiter.is_active(BackgroundAi));
    }
}
