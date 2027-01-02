//! Isolated Venus renderer. Each context has a decoder and a GPU worker.
//! The vCPU only publishes control messages and observes retirement. GPU
//! waits, shader compilation and queue backpressure stay off the vCPU.
//! Wire reference: os/docs/hw/vmm/venus-wire.md (v1.1.3).
mod discovery;
mod graphics;
mod programs;
mod record;
mod resources;
mod ring;
mod software;
mod submit;
mod wire;

pub(crate) use discovery::extension_mask;
use crate::fast_hash::{FastMap, FastSet};
use crate::virtio_gpu::{GpuError as DeviceError, SharedBlob, VirtioGpuBackend, FRAME_SIZE, PAGE};
use makepad_os_gpu_exec::*;
use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use wire::{Reader, Writer};

#[derive(Debug, PartialEq, Eq)]
struct Fatal;
type Result<T> = std::result::Result<T, Fatal>;
type DeviceResult<T> = std::result::Result<T, DeviceError>;

fn ensure(ok: bool) -> Result<()> { if ok { Ok(()) } else { Err(Fatal) } }

impl From<DeviceError> for Fatal {
    fn from(_: DeviceError) -> Self { Fatal }
}

const MAX_OBJECTS: usize = 65536;
const MAX_STREAM: usize = 4 << 20;
/// Contexts of one VM, counting those still closing behind a shader compile.
const MAX_CONTEXTS: usize = 256;
/// Shader compilers recurse along the nesting that `spirv_read` accepts.
const WORKER_STACK: usize = 16 << 20;
const API: u32 = 0x0040_1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Instance, Physical, Device, Queue, Memory, Buffer, Image, View, Sampler, Shader,
    SetLayout, Pool, Set, PipelineLayout, PipelineCache, Pipeline, RenderPass, Framebuffer,
    CommandPool, Command, Fence, Semaphore,
}

struct Object {
    kind: Kind,
    handle: Option<Handle>,
}

#[derive(Default)]
struct Registry {
    blobs: FastMap<u32, SharedBlob>,
    // Published before advancing the allocation command's ring head.
    exports: FastMap<u64, SharedBlob>,
    owners: FastMap<u32, u64>,
}

pub type BlobAllocator = Arc<dyn Fn(u64) -> DeviceResult<SharedBlob> + Send + Sync>;

/// One decoder, one worker and at most one synchronous allocation request.
/// Only the owner of the matching context can consume the pending backing.
#[derive(Clone, Default)]
pub struct SharedAllocation(Arc<Mutex<Option<(u64, SharedBlob)>>>);

impl SharedAllocation {
    pub fn take(&self, len: u64) -> Option<SharedBlob> {
        let (size, blob) = self.0.lock().ok()?.take()?;
        (size == len).then_some(blob)
    }
}

#[derive(Default)]
struct Shared {
    registry: Mutex<Registry>,
    allocator: Option<(u64, BlobAllocator)>,
    rings: Mutex<FastMap<u64, Arc<ring::Ring>>>,
    fatal: AtomicBool,
    stop: AtomicBool,
    /// A shader compile runs, which nothing can interrupt. The decoder sets this
    /// before it checks `stop`, and teardown sets `stop` before it checks this.
    compiling: AtomicBool,
}

impl Shared {
    fn granule(&self) -> u64 { self.allocator.as_ref().map_or(PAGE, |(size, _)| *size) }

    fn allocate(&self, size: u64) -> DeviceResult<SharedBlob> {
        let Some((granule, allocate)) = &self.allocator else { return SharedBlob::new(size) };
        if size == 0 || size % *granule != 0 { return Err(DeviceError::InvalidParameter) }
        let blob = allocate(size)?;
        if blob.len() != size || blob.granule() != Some(*granule) { return Err(DeviceError::InvalidResource) }
        Ok(blob)
    }

    fn blob(&self, resource: u32) -> Result<SharedBlob> {
        self.registry.lock().map_err(|_| Fatal)?.blobs.get(&resource).cloned().ok_or(Fatal)
    }

    fn fail(&self) {
        self.fatal.store(true, Ordering::Release);
        if let Ok(rings) = self.rings.lock() {
            for ring in rings.values() { ring.fail(); }
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.fatal.load(Ordering::Acquire)
    }
}

/// The guest never sees an executor handle, GPU address or host pointer.
struct Vulkan {
    allocation: Option<SharedAllocation>,
    wake: Arc<dyn Fn() + Send + Sync>,
    worker: GpuWorker<'static>,
    completion: mpsc::Receiver<()>,
    submit_wake: Arc<SubmitWake>,
    in_flight: Option<submit::InFlight>,
    software: Option<mpsc::SyncSender<Arc<[u32]>>>,
    caps: GpuCaps,
    budget: u64,
    shared: Arc<Shared>,
    objects: FastMap<u64, Object>,
    physical: Option<u64>,
    queues: FastMap<u64, u8>,
    resources: resources::Resources,
    recording: record::Recording,
    programs: programs::Programs,
    signaled: FastSet<u64>,
    semaphores: FastMap<u64, submit::Semaphore>,
}

#[derive(Default)]
struct SubmitWake {
    thread: OnceLock<thread::Thread>,
    armed: AtomicBool,
}

impl Vulkan {
    fn start(ctx: impl GpuContext + 'static, isa: Arc<dyn IsaBackend>) -> Result<Self> {
        let caps = *ctx.caps();
        let budget = ctx.budget().cap;
        ensure(caps.buffer_alignment.is_power_of_two() && budget > 0)?;
        // One outstanding operation per decoder. The worker reserves its
        // reply slot until the decoder has consumed the preceding response.
        let (tx, completion) = mpsc::sync_channel(1);
        let submit_wake = Arc::<SubmitWake>::default();
        let notify = submit_wake.clone();
        let config = WorkerConfig {
            capacity: 1, shader_pool: None, hang_deadline: Duration::from_secs(2),
            wake: Arc::new(move || {
                let submit = notify.armed.swap(false, Ordering::AcqRel);
                let _ = tx.try_send(());
                if submit {
                    if let Some(thread) = notify.thread.get() { thread.unpark(); }
                }
            }),
        };
        let worker = GpuWorker::spawn(thread::Builder::new().stack_size(WORKER_STACK), ctx, isa, config).map_err(|_| Fatal)?;
        Ok(Self {
            worker, completion, submit_wake, in_flight: None, software: None, caps, budget, allocation: None,
            shared: Arc::default(), wake: Arc::new(|| {}),
            objects: FastMap::default(), physical: None, queues: FastMap::default(),
            resources: Default::default(), recording: Default::default(), programs: Default::default(),
            signaled: FastSet::default(), semaphores: FastMap::default(),
        })
    }

    fn call(&mut self, op: GpuOp) -> Result<GpuReply> {
        ensure(self.in_flight.is_none())?;
        if let (Some(tx), GpuOp::CreateComputePipeline { shader, .. }) = (&self.software, &op) {
            let code = self.resources.shaders.get(&shader.0).ok_or(Fatal)?;
            tx.try_send(code.clone()).map_err(|_| Fatal)?;
        }
        let compile = matches!(op, GpuOp::CreateShaderModule(_) | GpuOp::CreateComputePipeline { .. }
            | GpuOp::CreateGraphicsPipeline(_));
        if compile {
            self.shared.compiling.store(true, Ordering::SeqCst);
            ensure(!self.shared.stop.load(Ordering::SeqCst))?;
        }
        self.worker.try_enqueue(GpuRequest { id: 0, op }).map_err(|_| Fatal)?;
        self.completion.recv().map_err(|_| Fatal)?;
        if compile {
            self.shared.compiling.store(false, Ordering::SeqCst);
            // The context may have been destroyed meanwhile. Publish nothing more.
            ensure(!self.shared.stopped())?;
        }
        self.response()
    }

    fn response(&mut self) -> Result<GpuReply> { self.outcome()?.map_err(|_| Fatal) }

    fn outcome(&mut self) -> Result<std::result::Result<GpuReply, GpuError>> {
        let result = self.worker.try_recv().map_err(|_| Fatal)?.result;
        if matches!(result, Err(GpuError::ContextLost(_))) {
            self.shared.fail();
            return Err(Fatal)
        }
        Ok(result)
    }

    /// None when the context has no room, which its guest may recover from.
    fn allocate_memory(&mut self, len: u64, place: Placement) -> Result<Option<Handle>> {
        ensure(self.in_flight.is_none())?;
        let op = GpuOp::AllocateMemory { len, align: self.caps.allocation_alignment(), place };
        self.worker.try_enqueue(GpuRequest { id: 0, op }).map_err(|_| Fatal)?;
        self.completion.recv().map_err(|_| Fatal)?;
        match self.outcome()? {
            Ok(GpuReply::Handle(h)) => Ok(Some(h)),
            Err(GpuError::OutOfMemory | GpuError::BudgetExceeded) => Ok(None),
            _ => Err(Fatal),
        }
    }

    fn create(&mut self, op: GpuOp) -> Result<Handle> {
        let GpuReply::Handle(h) = self.call(op)? else { return Err(Fatal) };
        Ok(h)
    }

    fn done(&mut self, op: GpuOp) -> Result<()> { ensure(self.call(op)? == GpuReply::Done) }

    fn check(&self, id: u64, kind: Kind) -> Result<()> {
        ensure(self.objects.get(&id).is_some_and(|o| o.kind == kind))
    }

    fn get(&self, id: u64, kind: Kind) -> Result<Handle> {
        self.objects.get(&id).filter(|o| o.kind == kind).and_then(|o| o.handle).ok_or(Fatal)
    }

    fn vacant(&self, id: u64) -> Result<()> {
        ensure(id != 0 && self.objects.len() < MAX_OBJECTS && !self.objects.contains_key(&id))
    }

    fn insert(&mut self, id: u64, kind: Kind, handle: Option<Handle>) -> Result<()> {
        self.vacant(id)?;
        self.objects.insert(id, Object { kind, handle });
        Ok(())
    }

    fn remove(&mut self, id: u64, kind: Kind) -> Result<Option<Handle>> {
        self.check(id, kind)?;
        Ok(self.objects.remove(&id).ok_or(Fatal)?.handle)
    }

    fn device(&self, r: &mut Reader<'_>) -> Result<()> { self.check(r.u64()?, Kind::Device) }

    fn dispatch(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        match op {
            0..=8 | 11 | 12 | 14 | 17 | 137 | 143 | 147..=152 | 155 => self.discover(op, r, w),
            19 | 20 | 35..=38 | 40 | 41 | 172 | 174 | 244 | 246 => self.sync(op, r, w),
            21 | 22 | 28..=31 | 50 | 51 | 54 | 55 | 57..=60 | 68..=79 | 138 | 139 | 144 | 145 | 192 =>
                self.resource(op, r, w),
            61..=64 => self.pipeline_cache(op, r, w),
            65..=67 | 80..=83 | 85..=95 | 103..=107 | 110 | 112..=118 | 122 | 126 |
            132 | 133 | 135 | 167 | 168 | 170 | 204 => self.record(op, r, w),
            _ => Err(Fatal),
        }
    }

    #[cfg(test)]
    fn soft() -> Result<Self> { software::renderer(64 << 20) }
}

struct Context {
    shared: Arc<Shared>,
    decoder: Option<thread::JoinHandle<()>>,
    waits: Vec<ring::Wait>,
    /// The unfenced submission which holds back the rest of the control stream.
    barrier: Option<ring::Wait>,
    reported: bool,
}

impl Context {
    fn wake(&self) {
        if let Some(decoder) = &self.decoder { decoder.thread().unpark(); }
    }
}

impl Context {
    /// Stop the decoder and wait for it, which frees everything it owns. If a
    /// compile runs the device thread must not wait: the decoder is returned
    /// and frees the worker, GPU context and frames itself once that ends.
    fn close(&mut self) -> Option<thread::JoinHandle<()>> {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.wake();
        let decoder = self.decoder.take()?;
        if self.shared.compiling.load(Ordering::SeqCst) { return Some(decoder) }
        if decoder.join().is_err() { self.shared.fail(); }
        None
    }
}

impl Drop for Context {
    fn drop(&mut self) { self.close(); }
}

/// Create one backend per VM. The factory must return an independent GPU
/// context (address space, budget and fault domain) for each guest ctx_id.
pub struct VenusBackend {
    wake: Arc<dyn Fn() + Send + Sync>,
    factory: Box<dyn FnMut(u32) -> Result<Vulkan> + Send>,
    /// Bytes charged for the programs of every context.
    programs: Arc<AtomicU64>,
    contexts: FastMap<u32, Context>,
    closing: Vec<thread::JoinHandle<()>>,
}

impl VenusBackend {
    /// Host-visible memory comes from the same frame owner as the BAR.
    /// The GPU context must take that backing during its matching alloc.
    pub fn new_shared<C: GpuContext + 'static>(
        factory: impl FnMut(u32, SharedAllocation) -> std::result::Result<(C, Arc<dyn IsaBackend>, BlobAllocator), GpuError>
            + Send + 'static,
    ) -> Self {
        Self::new_shared_with_granule(FRAME_SIZE, factory)
    }

    /// Round host-visible allocations to the VM's native pin size. Guest
    /// blob requests must already contain a whole number of those frames.
    pub fn new_shared_with_granule<C: GpuContext + 'static>(
        granule: u64,
        mut factory: impl FnMut(u32, SharedAllocation) -> std::result::Result<(C, Arc<dyn IsaBackend>, BlobAllocator), GpuError>
            + Send + 'static,
    ) -> Self {
        Self {
            factory: Box::new(move |id| {
                ensure(matches!(granule, PAGE | FRAME_SIZE))?;
                let slot = SharedAllocation::default();
                let (ctx, isa, allocator) = factory(id, slot.clone()).map_err(|_| Fatal)?;
                let mut vk = Vulkan::start(ctx, isa)?;
                Arc::get_mut(&mut vk.shared).ok_or(Fatal)?.allocator = Some((granule, allocator));
                vk.allocation = Some(slot);
                Ok(vk)
            }),
            contexts: FastMap::default(), closing: Vec::new(), programs: Arc::default(), wake: Arc::new(|| {}),
        }
    }

    pub fn new<C: GpuContext + 'static>(
        mut factory: impl FnMut(u32) -> std::result::Result<(C, Arc<dyn IsaBackend>), GpuError> + Send + 'static,
    ) -> Self {
        Self {
            factory: Box::new(move |id| {
                let (ctx, isa) = factory(id).map_err(|_| Fatal)?;
                Vulkan::start(ctx, isa)
            }),
            contexts: FastMap::default(), closing: Vec::new(), programs: Arc::default(), wake: Arc::new(|| {}),
        }
    }

    /// Software bring-up profile. SoftContext draws, and straight-line
    /// scalar integer compute executes here.
    pub fn soft(bytes_per_context: u64) -> Self {
        Self { factory: Box::new(move |_| software::renderer(bytes_per_context)),
            contexts: FastMap::default(), closing: Vec::new(), programs: Arc::default(), wake: Arc::new(|| {}) }
    }

    pub fn with_wake(mut self, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.wake = wake;
        self
    }

    fn context(&mut self, id: u32) -> DeviceResult<&mut Context> {
        let ctx = self.contexts.get_mut(&id).ok_or(DeviceError::InvalidContext)?;
        if ctx.shared.stopped() { return Err(DeviceError::ContextLost) }
        Ok(ctx)
    }
}

impl VirtioGpuBackend for VenusBackend {
    fn create_context(&mut self, ctx: u32) -> DeviceResult<()> {
        if ctx == 0 || self.contexts.contains_key(&ctx) { return Err(DeviceError::InvalidContext) }
        self.closing.retain(|decoder| !decoder.is_finished());
        if self.contexts.len() + self.closing.len() >= MAX_CONTEXTS { return Err(DeviceError::OutOfMemory) }
        let mut vk = (self.factory)(ctx).map_err(|_| DeviceError::OutOfMemory)?;
        vk.wake = self.wake.clone();
        vk.programs.total = self.programs.clone();
        let shared = vk.shared.clone();
        let decoder = thread::Builder::new().spawn(move || {
            if vk.consume().is_err() {
                vk.shared.fail();
                (vk.wake)();
            }
        }).map_err(|_| DeviceError::OutOfMemory)?;
        self.contexts.insert(ctx, Context { shared, decoder: Some(decoder), waits: Vec::new(), barrier: None, reported: false });
        Ok(())
    }

    fn destroy_context(&mut self, ctx: u32) {
        let Some(mut ctx) = self.contexts.remove(&ctx) else { return };
        self.closing.extend(ctx.close());
    }

    fn create_blob(&mut self, ctx: u32, resource: u32, blob: u64, size: u64) -> DeviceResult<SharedBlob> {
        let ctx = self.context(ctx)?;
        // Only the device thread inserts resource IDs. Keep PAL allocation
        // and clearing out of the decoder's registry critical section.
        let fresh = (blob == 0).then(|| ctx.shared.allocate(size)).transpose()?;
        let mut registry = ctx.shared.registry.lock().map_err(|_| DeviceError::ContextLost)?;
        if registry.blobs.contains_key(&resource) { return Err(DeviceError::InvalidResource) }
        let memory = if let Some(memory) = fresh {
            memory
        } else {
            let memory = registry.exports.get(&blob).filter(|b| b.len() == size)
                .cloned().ok_or(DeviceError::InvalidResource)?;
            registry.owners.insert(resource, blob);
            memory
        };
        registry.blobs.insert(resource, memory.clone());
        Ok(memory)
    }

    fn unref(&mut self, ctx: u32, resource: u32) {
        if let Some(ctx) = self.contexts.get(&ctx) {
            if let Ok(mut registry) = ctx.shared.registry.lock() {
                registry.blobs.remove(&resource);
                registry.owners.remove(&resource);
            }
        }
    }

    fn submit_3d(&mut self, ctx: u32, ring: u8, fence: Option<u64>, cs: &[u8]) -> DeviceResult<bool> {
        if ring >= 64 { return Err(DeviceError::InvalidParameter) }
        let done = self.context(ctx)?.control(ring, fence, cs);
        done.map_err(|_| {
            self.fail_context(ctx);
            DeviceError::ContextLost
        })
    }

    fn barrier_passed(&mut self, ctx: u32) -> bool {
        let Some(ctx) = self.contexts.get_mut(&ctx) else { return true };
        if ctx.barrier.as_ref().is_some_and(|wait| !wait.ready()) {
            // The device may hold a vkNotifyRingMESA behind this barrier.
            ctx.wake();
            return false
        }
        ctx.barrier = None;
        true
    }

    fn service(&mut self) -> Vec<(u32, u8, u64)> {
        let mut retired = Vec::new();
        for (&id, ctx) in &mut self.contexts {
            if ctx.shared.stopped() { continue }
            // A completion covers every earlier fence on that timeline.
            // A later wait may target a faster, independent Venus ring.
            let mut blocked = 0u64;
            ctx.waits.retain(|wait| {
                let bit = 1u64 << wait.timeline;
                if blocked & bit != 0 || !wait.ready() {
                    blocked |= bit;
                    return true
                }
                retired.push((id, wait.timeline, wait.fence));
                false
            });
        }
        retired
    }

    fn lost_contexts(&mut self) -> Vec<u32> {
        let mut lost = Vec::new();
        for (&id, ctx) in &mut self.contexts {
            if !ctx.reported && (ctx.shared.stopped() || ctx.decoder.as_ref().is_some_and(|t| t.is_finished())) {
                ctx.shared.fail();
                ctx.reported = true;
                lost.push(id);
            }
        }
        lost
    }

    fn fail_context(&mut self, ctx: u32) {
        let Some(ctx) = self.contexts.get_mut(&ctx) else { return };
        ctx.shared.fail();
        ctx.barrier = None;
        ctx.wake();
    }
}

#[cfg(test)]
mod tests;
