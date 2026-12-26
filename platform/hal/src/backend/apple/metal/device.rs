//! The Metal device of the HAL: device, queue, the two worker threads (submit; allocate / release
//! / compile), the per-batch arena, the completion mailbox and the numbers the ledger reconciles.
//! Moved from os/apple/metal.rs (`MetalCx::new`, `spawn_submitter`, `spawn_allocator`,
//! `MetalRenderSetup`, `MetalUniformChunk` / `bind_inline_uniforms`).

use super::timing::*;
use makepad_apple_sys::*;
use crate::ledger::{Charge, Pool, Pools};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Instant;

relax_api::option_layouts! {
    Loc,
    // `Metal::encode_pass`: a pick pass's draws issued, sampled pictures absent, unpainted
    (usize, usize, usize),
}

/// What a finished piece of GPU work tells the backend thread. Completion handlers run on
/// Metal's threads: they push here and wake the pump; `Metal::step` turns them into events.
pub(crate) enum Done {
    Frame { sid: u32, target: crate::Id, frame: u64, gpu_ns: u64, present_ns: u64, gpu_span: [f64; 2], failure: Option<Failure>, partial: bool, window: bool, kind: u32, incarnation: Arc<crate::font::FrameProgress> },
    DispatchTime { sid: u32, incarnation: Arc<crate::font::FrameProgress>, name: String, gpu_ns: u64 },
    BufferLeases { sid: u32, incarnation: Arc<crate::font::FrameProgress>, req: u32, status: u32, leases: Vec<crate::lease::Lease> },
    Readback { sid: u32, incarnation: Arc<crate::font::FrameProgress>, req: u32, status: u32, rect: [u32; 4], lease: Option<crate::lease::Lease> },
    PipelineReady { sid: u32, incarnation: Arc<crate::font::FrameProgress>, id: crate::Id },
    PipelineLayoutReady { sid: u32, incarnation: Arc<crate::font::FrameProgress>, id: crate::Id, layout: u32 },
    PipelineLayoutFailed { sid: u32, incarnation: Arc<crate::font::FrameProgress>, id: crate::Id, layout: u32, log: String },
    PipelineFailed { sid: u32, incarnation: Arc<crate::font::FrameProgress>, id: crate::Id, log: String },
    /// A recorded window frame is in its capture buffer (a retained `CVPixelBuffer`).
    Surface { sid: u32, incarnation: Arc<crate::font::FrameProgress>, window: crate::Id, w: u32, h: u32, buffer: usize },
}

impl Done {
    fn sid(&self) -> u32 {
        match self {
            Done::Frame { sid, .. } | Done::DispatchTime { sid, .. } | Done::Readback { sid, .. } | Done::BufferLeases { sid, .. } | Done::PipelineReady { sid, .. }
            | Done::PipelineLayoutReady { sid, .. } | Done::PipelineLayoutFailed { sid, .. } | Done::PipelineFailed { sid, .. } | Done::Surface { sid, .. } => *sid,
        }
    }
}

#[derive(Clone)]
pub struct Mailbox {
    queue: Arc<Mutex<Vec<Done>>>,
    notify: crate::backend::SessionNotify,
}

impl Mailbox {
    pub fn new(notify: crate::backend::SessionNotify) -> Mailbox {
        Mailbox { queue: Arc::new(Mutex::new(Vec::new())), notify }
    }

    /// A completion for its session: that session's pump looks (and drains every completion).
    pub(crate) fn push(&self, d: Done) {
        let sid = d.sid();
        let window = matches!(d, Done::Frame { kind, .. } if crate::backend::window_frame(kind));
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push(d);
        (self.notify)(sid, window);
    }

    /// Rouses the session's pump without a completion (a device the system removed).
    #[cfg(target_os = "macos")]
    pub fn wake(&self, sid: u32) {
        (self.notify)(sid, false);
    }

    pub(crate) fn take(&self) -> Vec<Done> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The same sessions' mailbox, empty: a replacement device's, so what the old device's
    /// handlers still push stays apart from it (`Metal::retired`).
    pub fn fresh(&self) -> Mailbox {
        Mailbox::new(self.notify.clone())
    }

    /// Nothing can push here any more: no handler, compile or pipeline holds it.
    pub fn alone(&self) -> bool {
        Arc::strong_count(&self.queue) == 1
    }
}

/// Work for the allocator thread: driver calls that may block (pipeline compiles) and the final
/// release of Metal objects, so the backend thread never pays a deallocation.
pub enum AllocJob {
    Compile(Box<dyn FnOnce() + Send>),
    Release(Box<dyn Send>),
}

/// A pipeline's compile, started with the slot it gives back when it ends.
pub type CompileJob = Box<dyn FnOnce(Arc<CompileSlot>) + Send>;

/// The pipeline compiles of a device: some run in Metal and the rest wait here in order, the
/// ones a frame draws ([`Compiles::hurry`]) ahead of the others.
pub struct Compiles {
    queue: Mutex<CompileQueue>,
}

struct CompileQueue {
    /// the allocator thread compiles start on, until the workers stop
    tx: Option<SyncSender<AllocJob>>,
    /// how many compiles Metal gets at once
    limit: usize,
    running: usize,
    wanted: VecDeque<(usize, CompileJob)>,
    waiting: VecDeque<(usize, CompileJob)>,
}

impl CompileQueue {
    /// The compiles that can start now, and the thread to start them on.
    fn startable(&mut self) -> (Vec<CompileJob>, Option<SyncSender<AllocJob>>) {
        let mut jobs = Vec::new();
        while self.running < self.limit {
            let Some((_, job)) = self.wanted.pop_front().or_else(|| self.waiting.pop_front()) else { break };
            self.running += 1;
            jobs.push(job);
        }
        let tx = if jobs.is_empty() { None } else { self.tx.clone() };
        (jobs, tx)
    }
}

impl Compiles {
    fn new(tx: SyncSender<AllocJob>, limit: usize) -> Arc<Self> {
        Arc::new(Compiles {
            queue: Mutex::new(CompileQueue { tx: Some(tx), limit, running: 0, wanted: VecDeque::new(), waiting: VecDeque::new() }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CompileQueue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues the compile of pipeline `key` (its state's address), started at once if Metal has
    /// room. Once the workers stop it never runs, as with [`Device::compile`].
    pub fn push(self: &Arc<Self>, key: usize, job: CompileJob) {
        let start = {
            let mut q = self.lock();
            if q.tx.is_none() {
                return;
            }
            q.waiting.push_back((key, job));
            q.startable()
        };
        self.start(start);
    }

    /// A frame draws pipeline `key` while its compile waits, so it starts before the ones no
    /// frame draws.
    pub fn hurry(&self, key: usize) {
        let mut q = self.lock();
        if let Some(job) = q.waiting.iter().position(|(k, _)| *k == key).and_then(|i| q.waiting.remove(i)) {
            q.wanted.push_back(job);
        }
    }

    /// The workers stop: what still waits never compiles.
    fn stop(&self) {
        let mut q = self.lock();
        q.tx = None;
        q.wanted.clear();
        q.waiting.clear();
    }

    /// Never called under the lock: a compile can end, and start the next one, before this
    /// returns (when the allocator's queue is full it runs right here).
    fn start(self: &Arc<Self>, (jobs, tx): (Vec<CompileJob>, Option<SyncSender<AllocJob>>)) {
        // every job gets its slot first, so one that never runs still gives its place back
        let runs: Vec<Box<dyn FnOnce() + Send>> = jobs.into_iter().map(|job| {
            let slot = Arc::new(CompileSlot { compiles: self.clone(), released: AtomicBool::new(false) });
            Box::new(move || job(slot)) as Box<dyn FnOnce() + Send>
        }).collect();
        for run in runs {
            match tx.as_ref().map(|tx| tx.try_send(AllocJob::Compile(run))) {
                Some(Ok(())) => {}
                Some(Err(TrySendError::Full(AllocJob::Compile(run)) | TrySendError::Disconnected(AllocJob::Compile(run)))) => run(),
                _ => {}
            }
        }
    }
}

/// A compile Metal runs. Whichever completion ends it releases it, or dropping its last holder
/// does, and that lets the next compile waiting start.
pub struct CompileSlot {
    compiles: Arc<Compiles>,
    released: AtomicBool,
}

impl CompileSlot {
    pub fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let start = {
            let mut q = self.compiles.lock();
            q.running = q.running.saturating_sub(1);
            q.startable()
        };
        self.compiles.start(start);
    }
}

impl Drop for CompileSlot {
    fn drop(&mut self) {
        self.release();
    }
}

/// A committed command buffer on its way to the submit thread.
pub struct Submission {
    pub buffer: RcObjcId,
    pub entry: InFlightCb,
    pub native_frames: Vec<super::super::media::layers::Frame>,
}

/// hardware: the command queue's pool, `newCommandQueueWithMaxCommandBufferCount` (the driver's
/// own backpressure; past it `commandBuffer` waits inside the driver). Metal's default of 64
/// holds barely two frames of per-pass buffers for a compositor with a 30-pass frame.
const QUEUE_MAX_COMMAND_BUFFERS: u64 = 256;

/// The arena's chunk size: the uniforms and upload staging of a batch.
const CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// The largest uniform block (`HalInfo::max_uniform_block`).
const ZERO_UNIFORM_BYTES: usize = 65_536;
/// Free arena bytes kept for the next batches; beyond it the largest free chunks are released.
const ARENA_KEEP_BYTES: usize = 64 << 20;
/// A free chunk no batch wrote for this long is released (`arena_trim`), down to the first two.
const ARENA_IDLE_NS: u64 = 5_000_000_000;

/// A buffer the backend made for itself (an arena chunk, readback staging, a lease block),
/// charged to its ledger pool while it lives.
pub struct PoolBuffer {
    obj: RcObjcId,
    _charge: Charge,
}

impl PoolBuffer {
    pub fn as_id(&self) -> ObjcId {
        self.obj.as_id()
    }
}

/// A place in the arena.
#[derive(Clone, Copy)]
pub struct Loc {
    pub buffer: ObjcId,
    pub offset: u64,
}

struct Chunk {
    buffer: PoolBuffer,
    contents: *mut u8,
    capacity: usize,
    used: usize,
    /// the newest command buffer that reads it: reusable from offset 0 once that one completed
    lease: u64,
    /// when a batch last wrote it (HAL clock ns)
    used_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DepthStencilKey {
    depth_test: bool,
    depth_write: bool,
    depth_compare: u8,
    stencil_test: bool,
    stencil_read_mask: u8,
    stencil_write_mask: u8,
    stencil_front: [u8; 4],
    stencil_back: [u8; 4],
}

fn mtl_stencil_op(op: u8) -> u64 {
    match op {
        0 => 0, // Keep
        1 => 1, // Zero
        2 => 2, // Replace
        3 => 5, // Invert
        4 => 3, // IncrementClamp
        5 => 4, // DecrementClamp
        6 => 6, // IncrementWrap
        7 => 7, // DecrementWrap
        _ => 0,
    }
}

fn mtl_address_mode(mode: u8) -> u64 {
    match mode {
        1 => 2, // Repeat
        2 => 3, // MirrorRepeat
        _ => 0, // ClampToEdge
    }
}

pub struct Device {
    pub device: ObjcId,
    pub queue: ObjcId,
    /// Transparent one-texel textures for empty sampled slots, owned for the device's lifetime.
    pub fallback: RcObjcId,
    pub volume_fallback: RcObjcId,
    /// What the backend made for itself: the ledger's backend rows (`Ledger::set_pools`).
    pub pools: Arc<Pools>,
    _fallback_charge: Charge,
    pub name: String,
    /// The GPU shares memory with the CPU (Apple silicon).
    pub unified_memory: bool,
    /// highest command buffer sequence number that COMPLETED; the one queue executes buffers in
    /// enqueue order, so completion of N implies everything below it
    pub completed: Arc<AtomicU64>,
    /// the sequence number of the newest command buffer created
    pub seq: u64,
    /// the most command buffers made and not completed at once: the queue keeps driver memory
    /// for that many (1 MB and up each, outside `currentAllocatedSize`, given back only with the
    /// queue; a panel that once had 48 at once held 384 MB of it), on the ledger as
    /// `Pool::CommandBuffers`
    pub peak_in_flight: u64,
    /// frame completions waiting for a command buffer number (`when_completed`)
    waiters: Arc<Mutex<Vec<(u64, crate::completion::CompletionReply)>>>,
    pub mailbox: Mailbox,
    pub compiles: Arc<Compiles>,
    /// The folder of precompiled shader libraries in the app's bundle, if it ships one.
    pub precompiled: Option<String>,
    alloc_tx: Option<SyncSender<AllocJob>>,
    alloc_thread: Option<std::thread::JoinHandle<()>>,
    submit_tx: Option<SyncSender<Submission>>,
    submit_thread: Option<std::thread::JoinHandle<()>>,
    /// encoded work the saturated submitter could not take yet, in order
    submit_retry: std::collections::VecDeque<Submission>,
    watchdog_stop: Arc<AtomicBool>,
    watchdog_thread: Option<std::thread::JoinHandle<()>>,
    pub in_flight: InFlightQueue,
    pub depth_write: RcObjcId,
    pub depth_no_write: RcObjcId,
    pub depth_greater_write: RcObjcId,
    pub depth_greater_no_write: RcObjcId,
    /// Cached `MTLDepthStencilState` objects for extended 3D pipelines.
    depth_stencil_cache: Mutex<std::collections::HashMap<DepthStencilKey, RcObjcId>>,
    /// Cached dynamic `MTLSamplerState` objects keyed by `HalSamplerDesc`.
    sampler_cache: Mutex<std::collections::HashMap<crate::types::HalSamplerDesc, RcObjcId>>,
    pub descriptor: RcObjcId,
    pub clock: Option<Option<Arc<PassClock>>>,
    chunks: Vec<Chunk>,
    /// Leased through GPU completion and retained across idle turns for later volume edits.
    volume_chunks: Vec<Chunk>,
    /// Zeros that an empty uniform range binds: a block the program declares reads 0, never
    /// unbound memory.
    pub zero_uniforms: Option<PoolBuffer>,
    pub recommended_working_set: u64,
}

// SAFETY: Metal objects may be used from any thread; the backend is only ever driven under the
// Hal's state lock, one thread at a time.
unsafe impl Send for Device {}

impl Device {
    pub fn new(mailbox: Mailbox) -> Option<Device> {
        let device = unsafe { MTLCreateSystemDefaultDevice() };
        if device == nil {
            return None;
        }
        let name = nsstring_to_string(unsafe { msg_send![device, name] });
        let unified_memory: bool = unsafe {
            let available: bool = msg_send![device, respondsToSelector: sel!(hasUnifiedMemory)];
            available && msg_send![device, hasUnifiedMemory]
        };
        let recommended: u64 = unsafe {
            let available: bool = msg_send![device, respondsToSelector: sel!(recommendedMaxWorkingSetSize)];
            if available {
                msg_send![device, recommendedMaxWorkingSetSize]
            } else {
                0
            }
        };
        let make_fallback = |kind: MTLTextureType| unsafe {
            let storage = if cfg!(target_os = "macos") && !unified_memory { MTLStorageMode::Managed } else { MTLStorageMode::Shared };
            let descriptor: ObjcId = msg_send![class!(MTLTextureDescriptor), new];
            let _: () = msg_send![descriptor, setTextureType: kind];
            let _: () = msg_send![descriptor, setWidth: 1u64];
            let _: () = msg_send![descriptor, setHeight: 1u64];
            let _: () = msg_send![descriptor, setDepth: 1u64];
            let _: () = msg_send![descriptor, setPixelFormat: MTLPixelFormat::RGBA8Unorm];
            let _: () = msg_send![descriptor, setStorageMode: storage];
            let _: () = msg_send![descriptor, setUsage: MTLTextureUsage::ShaderRead];
            let tex: ObjcId = msg_send![device, newTextureWithDescriptor: descriptor];
            let _: () = msg_send![descriptor, release];
            let tex = RcObjcId::from_owned(NonNull::new(tex)?);
            let zero: [u8; 4] = [0, 0, 0, 0];
            let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: 1, height: 1, depth: 1 } };
            let image_pitch = if kind == MTLTextureType::D3 { 4u64 } else { 0u64 };
            let _: () = msg_send![tex.as_id(), replaceRegion: region mipmapLevel: 0u64 slice: 0u64 withBytes: zero.as_ptr() as *const std::ffi::c_void bytesPerRow: 4u64 bytesPerImage: image_pitch];
            Some(tex)
        };
        let fallback = make_fallback(MTLTextureType::D2)?;
        let volume_fallback = make_fallback(MTLTextureType::D3)?;
        let (depth_write, depth_no_write, depth_greater_write, depth_greater_no_write, descriptor) = unsafe {
            let desc = RcObjcId::from_owned(NonNull::new(msg_send![class!(MTLDepthStencilDescriptor), new])?);
            let _: () = msg_send![desc.as_id(), setDepthCompareFunction: MTLCompareFunction::LessEqual];
            let make = |write: bool| {
                let _: () = msg_send![desc.as_id(), setDepthWriteEnabled: write];
                NonNull::new(msg_send![device, newDepthStencilStateWithDescriptor: desc.as_id()]).map(RcObjcId::from_owned)
            };
            let write = make(true)?;
            let no_write = make(false)?;
            let _: () = msg_send![desc.as_id(), setDepthCompareFunction: MTLCompareFunction::Greater];
            let greater_write = make(true)?;
            let greater_no_write = make(false)?;
            let pass = RcObjcId::from_owned(NonNull::new(msg_send![class!(MTLRenderPassDescriptor), new])?);
            let stencil: ObjcId = msg_send![pass.as_id(), stencilAttachment];
            let _: () = msg_send![stencil, setTexture: nil];
            (write, no_write, greater_write, greater_no_write, pass)
        };
        let queue: ObjcId = unsafe { msg_send![device, newCommandQueueWithMaxCommandBufferCount: QUEUE_MAX_COMMAND_BUFFERS] };
        if queue == nil {
            return None;
        }
        let completed = Arc::new(AtomicU64::new(0));
        let in_flight: InFlightQueue = Arc::new(Mutex::new(Default::default()));
        let (submit_tx, submit_thread) = spawn_submitter(in_flight.clone(), mailbox.clone());
        let (alloc_tx, alloc_thread) = spawn_allocator(mailbox.clone());
        if let Some(job) = super::pipeline::warm_up(device) {
            let _ = alloc_tx.try_send(AllocJob::Compile(job));
        }
        let watchdog_stop = Arc::new(AtomicBool::new(false));
        let watchdog_thread = spawn_hang_watchdog(in_flight.clone(), completed.clone(), watchdog_stop.clone());
        let physical: u64 = unsafe {
            let info: ObjcId = msg_send![class!(NSProcessInfo), processInfo];
            msg_send![info, physicalMemory]
        };
        crate::gpu_limits::set_max_gpu_buffer_bytes(unsafe { msg_send![device, maxBufferLength] });
        crate::gpu_limits::set_gpu_working_set_bytes(if recommended != 0 { recommended } else { physical / 2 });
        let pools: Arc<Pools> = Default::default();
        let _fallback_charge = pools.charge(Pool::Fallback, super::resources::allocated_size(fallback.as_id()) + super::resources::allocated_size(volume_fallback.as_id()));
        let mut dev = Device {
            device,
            queue,
            fallback,
            volume_fallback,
            pools,
            _fallback_charge,
            name,
            unified_memory,
            completed,
            waiters: Default::default(),
            seq: 0,
            peak_in_flight: 0,
            mailbox,
            // One per two cores: with one per core, a big app's cold first frame came 0.6 s later on an M1 Pro,
            // since the compiles it waits for share the cores with the rest. The last one is done as early either way.
            compiles: Compiles::new(alloc_tx.clone(), std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2))),
            precompiled: crate::bundle_resource_dir().map(|dir| format!("{dir}/makepad_metal_shaders")).filter(|dir| std::path::Path::new(dir).is_dir()),
            alloc_tx: Some(alloc_tx),
            alloc_thread: Some(alloc_thread),
            submit_tx: Some(submit_tx),
            submit_thread: Some(submit_thread),
            submit_retry: Default::default(),
            watchdog_stop,
            watchdog_thread: Some(watchdog_thread),
            in_flight,
            depth_write,
            depth_no_write,
            depth_greater_write,
            depth_greater_no_write,
            depth_stencil_cache: Mutex::new(std::collections::HashMap::new()),
            sampler_cache: Mutex::new(std::collections::HashMap::new()),
            descriptor,
            clock: None,
            chunks: Vec::new(),
            volume_chunks: Vec::new(),
            zero_uniforms: None,
            recommended_working_set: crate::gpu_limits::gpu_working_set_bytes(),
        };
        let zeros = dev.pool_buffer(Pool::Fallback, ZERO_UNIFORM_BYTES as u64)?;
        let contents: *mut u8 = unsafe { msg_send![zeros.as_id(), contents] };
        if contents.is_null() {
            return None;
        }
        // SAFETY: the shared buffer has `ZERO_UNIFORM_BYTES` bytes at `contents`
        unsafe { std::ptr::write_bytes(contents, 0, ZERO_UNIFORM_BYTES) };
        dev.zero_uniforms = Some(zeros);
        // the first batches' uniforms: two chunks, touched now so no draw waits for a page fault
        for _ in 0..2 {
            dev.add_chunk(CHUNK_BYTES, false);
        }
        Some(dev)
    }

    /// The pass clock of this device, probed once.
    pub fn pass_clock(&mut self) -> Option<Arc<PassClock>> {
        if self.clock.is_none() {
            self.clock = Some(PassClock::new(self.device, self.pools.clone()));
        }
        self.clock.clone().flatten()
    }

    /// Cached `MTLDepthStencilState` for an extended 3D [`RenderStateDesc`].
    pub fn depth_stencil_state(&self, rs: &crate::types::RenderStateDesc, has_depth: bool, has_stencil: bool) -> ObjcId {
        let depth_test = has_depth && (rs.state_flags & crate::types::render_state_flags::DEPTH_TEST != 0);
        let depth_write = has_depth && (rs.state_flags & crate::types::render_state_flags::DEPTH_WRITE != 0);
        let stencil_test = has_stencil && (rs.state_flags & crate::types::render_state_flags::STENCIL_TEST != 0);
        let key = DepthStencilKey {
            depth_test,
            depth_write,
            depth_compare: if depth_test { rs.depth_compare.min(7) } else { 7 },
            stencil_test,
            stencil_read_mask: if stencil_test { rs.stencil_read_mask } else { 0 },
            stencil_write_mask: if stencil_test { rs.stencil_write_mask } else { 0 },
            stencil_front: if stencil_test { rs.stencil_front } else { [7, 0, 0, 0] },
            stencil_back: if stencil_test { rs.stencil_back } else { [7, 0, 0, 0] },
        };
        let mut cache = self.depth_stencil_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = cache.get(&key) {
            return state.as_id();
        }
        let created = unsafe {
            let desc = RcObjcId::from_owned(NonNull::new(msg_send![class!(MTLDepthStencilDescriptor), new]).expect("MTLDepthStencilDescriptor"));
            let _: () = msg_send![desc.as_id(), setDepthCompareFunction: key.depth_compare as u64];
            let _: () = msg_send![desc.as_id(), setDepthWriteEnabled: key.depth_write];
            if key.stencil_test {
                let make_face = |face: [u8; 4]| {
                    let s = RcObjcId::from_owned(NonNull::new(msg_send![class!(MTLStencilDescriptor), new]).expect("MTLStencilDescriptor"));
                    let _: () = msg_send![s.as_id(), setStencilCompareFunction: face[0].min(7) as u64];
                    let _: () = msg_send![s.as_id(), setStencilFailureOperation: mtl_stencil_op(face[1])];
                    let _: () = msg_send![s.as_id(), setDepthFailureOperation: mtl_stencil_op(face[2])];
                    let _: () = msg_send![s.as_id(), setDepthStencilPassOperation: mtl_stencil_op(face[3])];
                    let _: () = msg_send![s.as_id(), setReadMask: key.stencil_read_mask as u32];
                    let _: () = msg_send![s.as_id(), setWriteMask: key.stencil_write_mask as u32];
                    s
                };
                let front = make_face(key.stencil_front);
                let back = make_face(key.stencil_back);
                let _: () = msg_send![desc.as_id(), setFrontFaceStencil: front.as_id()];
                let _: () = msg_send![desc.as_id(), setBackFaceStencil: back.as_id()];
            }
            let obj: ObjcId = msg_send![self.device, newDepthStencilStateWithDescriptor: desc.as_id()];
            RcObjcId::from_owned(NonNull::new(obj).expect("MTLDepthStencilState"))
        };
        let id = created.as_id();
        cache.insert(key, created);
        id
    }

    /// Cached dynamic `MTLSamplerState` keyed by [`HalSamplerDesc`].
    pub fn sampler_state(&self, s: crate::types::HalSamplerDesc) -> ObjcId {
        let mut cache = self.sampler_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = cache.get(&s) {
            return state.as_id();
        }
        let created = unsafe {
            let desc = RcObjcId::from_owned(NonNull::new(msg_send![class!(MTLSamplerDescriptor), new]).expect("MTLSamplerDescriptor"));
            let mag: u64 = if s.filter_flags & 1 != 0 { 1 } else { 0 };
            let min: u64 = if s.filter_flags & 2 != 0 { 1 } else { 0 };
            let mip: u64 = if s.filter_flags & 4 != 0 { 2 } else { 1 };
            let _: () = msg_send![desc.as_id(), setMagFilter: mag];
            let _: () = msg_send![desc.as_id(), setMinFilter: min];
            let _: () = msg_send![desc.as_id(), setMipFilter: mip];
            let _: () = msg_send![desc.as_id(), setSAddressMode: mtl_address_mode(s.address_u)];
            let _: () = msg_send![desc.as_id(), setTAddressMode: mtl_address_mode(s.address_v)];
            let _: () = msg_send![desc.as_id(), setRAddressMode: mtl_address_mode(s.address_w)];
            let _: () = msg_send![desc.as_id(), setMaxAnisotropy: (s.max_anisotropy.clamp(1, 16)) as u64];
            let lod_min = s.lod_min_q4 as f32 / 16.0;
            let lod_max = if s.lod_max_q2 == 255 { f32::MAX } else { (s.lod_max_q2 as f32 / 4.0).max(lod_min) };
            let _: () = msg_send![desc.as_id(), setLodMinClamp: lod_min];
            let _: () = msg_send![desc.as_id(), setLodMaxClamp: lod_max];
            if s.filter_flags & 8 != 0 {
                let _: () = msg_send![desc.as_id(), setCompareFunction: s.compare.min(7) as u64];
            }
            let obj: ObjcId = msg_send![self.device, newSamplerStateWithDescriptor: desc.as_id()];
            RcObjcId::from_owned(NonNull::new(obj).expect("MTLSamplerState"))
        };
        let id = created.as_id();
        cache.insert(s, created);
        id
    }

    // ---- threads

    /// Hands a driver call to the allocator thread. A full queue runs it here: never dropped.
    pub fn compile(&self, job: Box<dyn FnOnce() + Send>) {
        match self.alloc_tx.as_ref().map(|tx| tx.try_send(AllocJob::Compile(job))) {
            Some(Ok(())) => {}
            Some(Err(TrySendError::Full(AllocJob::Compile(job)))) | Some(Err(TrySendError::Disconnected(AllocJob::Compile(job)))) => job(),
            _ => {}
        }
    }

    /// The final release of a Metal object happens on the allocator thread. A full queue
    /// releases it here.
    pub fn retire(&self, object: Box<dyn Send>) {
        if let Some(tx) = &self.alloc_tx {
            if let Err(TrySendError::Full(AllocJob::Release(o)) | TrySendError::Disconnected(AllocJob::Release(o))) = tx.try_send(AllocJob::Release(object)) {
                drop(o);
            }
        }
    }

    /// A new command buffer: enqueued at once so queue order is reserved, numbered, with the
    /// completion handler that publishes its number. Returns the buffer (owned by the caller)
    /// and its number.
    ///
    /// Nothing waits here: the caller is a session's thread (an app's UI thread) holding the
    /// HAL's lock. What bounds the buffers in flight is the event loop, which holds a session's
    /// next beat while its frames in flight (`FRAMES_IN_FLIGHT`) are on the GPU, so a producer
    /// that runs ahead waits in its own pump. A cap of 16 here, waited for on a condition
    /// variable up to 100 ms, held the UI thread inside its submit, and with it every other
    /// session's.
    pub fn new_command_buffer(&mut self, pass_name_pool: PassNamePool) -> (RcObjcId, u64) {
        let buffer: ObjcId = unsafe { msg_send![self.queue, commandBuffer] };
        let buffer = RcObjcId::from_unowned(NonNull::new(buffer).expect("Metal command buffer"));
        let () = unsafe { msg_send![buffer.as_id(), enqueue] };
        self.seq += 1;
        let seq = self.seq;
        self.peak_in_flight = self.peak_in_flight.max(seq.saturating_sub(self.completed.load(Ordering::Acquire)));
        let completed = self.completed.clone();
        let in_flight = self.in_flight.clone();
        let waiters = self.waiters.clone();
        let () = unsafe {
            msg_send![buffer.as_id(), addCompletedHandler: &objc_block!(move |cb: ObjcId| {
                completed.fetch_max(seq, Ordering::AcqRel);
                answer_waiters(&waiters, completed.load(Ordering::Acquire));
                let entry = {
                    let mut queue = lock_in_flight(&in_flight);
                    queue.iter().position(|e| e.seq == seq).and_then(|at| queue.remove(at))
                };
                report_command_buffer_error(cb, seq, entry.as_ref());
                if let Some(mut entry) = entry {
                    entry.passes.clear();
                    crate::lock(&pass_name_pool).push(entry.passes);
                }
            })]
        };
        (buffer, seq)
    }

    /// Commits a command buffer through the submit thread (`commit` never runs on the backend
    /// thread). Saturated: it stays queued, in order, for the next flush.
    pub fn commit(&mut self, buffer: RcObjcId, entry: InFlightCb, native_frames: Vec<super::super::media::layers::Frame>) {
        self.submit_retry.push_back(Submission { buffer, entry, native_frames });
        self.flush_submissions();
    }

    pub fn flush_submissions(&mut self) -> bool {
        while let Some(submission) = self.submit_retry.pop_front() {
            let Some(tx) = &self.submit_tx else { return false };
            if let Err(e) = tx.try_send(submission) {
                let (TrySendError::Full(v) | TrySendError::Disconnected(v)) = e;
                self.submit_retry.push_front(v);
                return false;
            }
        }
        true
    }

    // ---- the arena

    /// A shared-storage buffer of `length` bytes, charged to `pool`.
    pub fn pool_buffer(&self, pool: Pool, length: u64) -> Option<PoolBuffer> {
        let obj = RcObjcId::from_owned(NonNull::new(unsafe { msg_send![self.device, newBufferWithLength: length options: MTLResourceOptions::StorageModeShared] })?);
        let charge = self.pools.charge(pool, super::resources::allocated_size(obj.as_id()));
        Some(PoolBuffer { obj, _charge: charge })
    }

    fn add_chunk(&mut self, capacity: usize, volume: bool) -> Option<&mut Chunk> {
        // allocated right here and its pages touched, so no draw is skipped while a chunk sits
        // with a worker
        let buffer = self.pool_buffer(Pool::UploadArena, capacity as u64)?;
        let contents: *mut u8 = unsafe { msg_send![buffer.as_id(), contents] };
        if contents.is_null() {
            return None;
        }
        for offset in (0..capacity).step_by(4096) {
            unsafe { contents.add(offset).write_volatile(0) };
        }
        // Smallest first, as a batch takes the first with room.
        let chunks = if volume { &mut self.volume_chunks } else { &mut self.chunks };
        let i = chunks.partition_point(|c| c.capacity <= capacity);
        chunks.insert(i, Chunk { buffer, contents, capacity, used: 0, lease: 0, used_ns: crate::clock_ns() });
        Some(&mut chunks[i])
    }

    /// Copies one packet's stream into a 256-byte-aligned window leased through `seq`.
    pub fn arena_put_stream(&mut self, bytes: &[u8], align: usize, seq: u64) -> Option<Loc> {
        let padded = bytes.len().checked_next_multiple_of(align.max(16))?;
        self.arena_copy_padded(bytes, padded, seq, false)
    }

    /// Stages a transient buffer upload into storage leased through `seq`.
    pub fn arena_put_transient(&mut self, data: &[u8], seq: u64) -> Option<Loc> {
        self.arena_copy(data, seq, false)
    }

    /// Volume staging has the same GPU lease as transient data, and keeps its high-water storage.
    pub fn arena_put_volume(&mut self, data: &[u8], seq: u64) -> Option<Loc> {
        self.arena_copy(data, seq, true)
    }

    fn arena_copy(&mut self, data: &[u8], seq: u64, volume: bool) -> Option<Loc> {
        self.arena_copy_padded(data, data.len(), seq, volume)
    }

    fn arena_copy_padded(&mut self, data: &[u8], padded: usize, seq: u64, volume: bool) -> Option<Loc> {
        let completed = self.completed.load(Ordering::Acquire);
        let chunks = if volume { &mut self.volume_chunks } else { &mut self.chunks };
        let mut found = None;
        for chunk in chunks {
            // a chunk is an arena every command buffer appends to: a buffer still executing
            // reads only what was written before it was encoded, so later writes go past `used`;
            // it rewinds once the buffer that leased it completed
            if chunk.lease <= completed {
                chunk.used = 0;
            }
            let offset = (chunk.used + 255) & !255;
            if offset.checked_add(padded).is_some_and(|end| end <= chunk.capacity) {
                found = Some((chunk, offset));
                break;
            }
        }
        let (chunk, offset) = match found {
            Some(f) => f,
            None => {
                let capacity = padded.checked_next_power_of_two()?.max(CHUNK_BYTES);
                (self.add_chunk(capacity, volume)?, 0)
            }
        };
        // SAFETY: the reserved window fits both the source bytes and the padding.
        unsafe {
            let dst = chunk.contents.add(offset);
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            if padded > data.len() {
                std::ptr::write_bytes(dst.add(data.len()), 0, padded - data.len());
            }
        }
        chunk.used = offset + padded;
        chunk.lease = chunk.lease.max(seq);
        Some(Loc { buffer: chunk.buffer.as_id(), offset: offset as u64 })
    }

    /// Releases free chunks beyond the keep size, largest first.
    pub fn arena_end_batch(&mut self) {
        let completed = self.completed.load(Ordering::Acquire);
        let now = crate::clock_ns();
        for chunk in self.chunks.iter_mut().filter(|c| c.lease > completed) {
            chunk.used_ns = now;
        }
        let mut free: usize = self.chunks.iter().filter(|c| c.lease <= completed).map(|c| c.capacity).sum();
        // add_chunk keeps the table in size order. Release the largest eligible buffers first.
        for i in (0..self.chunks.len()).rev() {
            if free <= ARENA_KEEP_BYTES { break; }
            let c = &self.chunks[i];
            if c.lease <= completed {
                free -= c.capacity;
                let chunk = self.chunks.remove(i);
                self.retire(Box::new(chunk.buffer));
            }
        }
    }

    /// Releases the free chunks no batch wrote for `ARENA_IDLE_NS`, keeping two of the size the
    /// device starts with: an idle app gives back what a burst of uploads made, also while its
    /// first chunks stay in use (the burst's larger chunks were the two kept then).
    pub fn arena_trim(&mut self, now: u64) {
        let completed = self.completed.load(Ordering::Acquire);
        let mut kept = 0;
        let mut i = 0;
        while i < self.chunks.len() {
            let c = &self.chunks[i];
            let idle = c.lease <= completed && now.saturating_sub(c.used_ns) > ARENA_IDLE_NS;
            if idle && (kept >= 2 || c.capacity > CHUNK_BYTES) {
                let chunk = self.chunks.remove(i);
                self.retire(Box::new(chunk.buffer));
            } else {
                kept += usize::from(idle);
                i += 1;
            }
        }
    }

    /// When a chunk `arena_trim` hadn't seen idle at `last_trim` (HAL clock ns) goes idle, if that
    /// can let one go: a larger chunk, or any chunk while there are more than two.
    pub fn arena_trim_due(&self, last_trim: u64) -> Option<u64> {
        self.chunks.iter()
            .filter(|c| self.chunks.len() > 2 || c.capacity > CHUNK_BYTES)
            .map(|c| c.used_ns + ARENA_IDLE_NS + 1)
            .filter(|due| *due > last_trim)
            .min()
    }

    /// The device's own count of what this process holds on it.
    pub fn device_allocated(&self) -> u64 {
        unsafe { msg_send![self.device, currentAllocatedSize] }
    }
}

impl Device {
    /// The threads that call Metal stop and are joined: the submitter commits every buffer
    /// encoded so far (also those the saturated queue held back), the allocator runs its
    /// compiles and releases. Afterwards `commit` keeps buffers back, `compile` drops its job, the
    /// compiles still waiting are dropped and `retire` releases on the caller. The end of the
    /// process (`Metal::before_exit`) and `Drop`.
    pub fn stop_workers(&mut self) {
        if let Some(tx) = self.submit_tx.take() {
            for submission in self.submit_retry.drain(..) {
                if tx.send(submission).is_err() { break; }
            }
        }
        // the queue holds a sender too, and the allocator only ends once every sender is gone
        self.compiles.stop();
        self.alloc_tx = None;
        if let Some(t) = self.submit_thread.take() {
            if t.join().is_err() { eprintln!("[hal-metal] the submit thread panicked"); }
        }
        if let Some(t) = self.alloc_thread.take() {
            if t.join().is_err() { eprintln!("[hal-metal] the allocator thread panicked"); }
        }
    }
}

impl Device {
    /// Waits up to `limit` for every command buffer made so far to complete (a replaced
    /// device's, its workers stopped). False when some still run.
    pub fn settle(&self, limit: std::time::Duration) -> bool {
        let start = Instant::now();
        while self.completed.load(Ordering::Acquire) < self.seq {
            if start.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    }

    /// Answers `reply` once every command buffer up to the newest one created has completed.
    pub fn when_completed(&self, reply: crate::completion::CompletionReply) {
        crate::lock(&self.waiters).push((self.seq, reply));
        // a buffer that completed meanwhile answered nobody: answer it here
        answer_waiters(&self.waiters, self.completed.load(Ordering::Acquire));
    }
}

/// What the OS charges this process for graphics memory: the task's graphics footprint
/// (`task_info(TASK_VM_INFO)`, `ledger_tag_graphics_footprint`). Unlike `currentAllocatedSize` it
/// holds the driver's own allocations for the process and IOSurfaces (drawables) too.
pub fn graphics_footprint() -> Option<u64> {
    /// `ledger_tag_graphics_footprint` sits at byte 272 of `task_vm_info`: natural_t words 68
    /// and 69. The kernel fills the revision-3 fields only for a count of at least
    /// `TASK_VM_INFO_REV3_COUNT` (84 words).
    const AT: usize = 68;
    const REV3_COUNT: usize = 84;
    extern "C" {
        fn mach_task_self() -> u32;
        fn task_info(task: u32, flavor: u32, out: *mut u32, count: *mut u32) -> i32;
    }
    const TASK_VM_INFO: u32 = 22;
    let mut words = [0u32; REV3_COUNT];
    let mut count = words.len() as u32;
    // SAFETY: `words` has room for `count` natural_t; the kernel writes at most that many
    let kr = unsafe { task_info(mach_task_self(), TASK_VM_INFO, words.as_mut_ptr(), &mut count) };
    let graphics = (words[AT] as u64 | (words[AT + 1] as u64) << 32) as i64;
    (kr == 0 && count as usize >= REV3_COUNT).then(|| graphics.max(0) as u64)
}

/// Answers the waiters whose command buffers completed (`done` and below).
fn answer_waiters(waiters: &Mutex<Vec<(u64, crate::completion::CompletionReply)>>, done: u64) {
    let ready: Vec<_> = {
        let mut w = crate::lock(waiters);
        if w.is_empty() {
            return;
        }
        let (ready, rest) = std::mem::take(&mut *w).into_iter().partition(|(seq, _)| *seq <= done);
        *w = rest;
        ready
    };
    for (_, reply) in ready {
        reply.send(Ok(None));
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.watchdog_stop.store(true, Ordering::Release);
        self.stop_workers();
        if let Some(t) = self.watchdog_thread.take() {
            let _ = t.join();
        }
        unsafe {
            let _: () = msg_send![self.queue, release];
        }
    }
}

/// The submit thread: `commit` never runs on the backend thread. Owned by the device (joined on
/// drop when its sender goes).
fn spawn_submitter(in_flight: InFlightQueue, mailbox: Mailbox) -> (SyncSender<Submission>, std::thread::JoinHandle<()>) {
    let (tx, rx): (SyncSender<Submission>, Receiver<Submission>) = sync_channel(16);
    let thread = std::thread::Builder::new()
        .name("makepad-metal-submit".into())
        .spawn(move || {
            let _ = &mailbox;
            while let Ok(mut submission) = rx.recv() {
                let pool: ObjcId = unsafe { msg_send![class!(NSAutoreleasePool), new] };
                submission.entry.committed_at = Some(Instant::now());
                let buffer = submission.buffer.as_id();
                lock_in_flight(&in_flight).push_back(submission.entry);
                let _: () = unsafe { msg_send![buffer, commit] };
                if !submission.native_frames.is_empty() {
                    let _: () = unsafe { msg_send![buffer, waitUntilScheduled] };
                    let scheduled = super::super::media::layers::trace_enabled().then(Instant::now);
                    let status: u64 = unsafe { msg_send![buffer, status] };
                    if status != 5 { super::layers::scheduled(submission.native_frames, scheduled); }
                }
                drop(submission.buffer);
                let _: () = unsafe { msg_send![pool, release] };
            }
        })
        .expect("Metal submission worker");
    (tx, thread)
}

/// The allocator thread: pipeline compiles and the release of retired Metal objects, off the
/// backend thread.
fn spawn_allocator(_mailbox: Mailbox) -> (SyncSender<AllocJob>, std::thread::JoinHandle<()>) {
    let (tx, rx) = sync_channel::<AllocJob>(256);
    let thread = std::thread::Builder::new()
        .name("makepad-metal-alloc".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                let pool: ObjcId = unsafe { msg_send![class!(NSAutoreleasePool), new] };
                match job {
                    AllocJob::Compile(f) => f(),
                    AllocJob::Release(o) => drop(o),
                }
                let _: () = unsafe { msg_send![pool, release] };
            }
        })
        .expect("Metal allocation worker");
    (tx, thread)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 4;
    type Started = Arc<Mutex<Vec<(usize, Arc<CompileSlot>)>>>;

    /// Runs what the queue handed the allocator thread.
    fn run_started(rx: &Receiver<AllocJob>) {
        while let Ok(job) = rx.try_recv() {
            if let AllocJob::Compile(run) = job { run(); }
        }
    }

    fn push_recording(compiles: &Arc<Compiles>, started: &Started, key: usize) {
        let started = started.clone();
        compiles.push(key, Box::new(move |slot| started.lock().unwrap().push((key, slot))));
    }

    fn keys(started: &Started) -> Vec<usize> {
        started.lock().unwrap().iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn a_compile_a_frame_draws_starts_before_the_ones_waiting() {
        let (tx, rx) = sync_channel(64);
        let compiles = Compiles::new(tx, LIMIT);
        let started = Started::default();
        let last = LIMIT + 3;
        for key in 1..=last { push_recording(&compiles, &started, key); }
        run_started(&rx);
        assert_eq!(keys(&started), (1..=LIMIT).collect::<Vec<_>>(), "only so many run at once");
        compiles.hurry(last);
        let (_, slot) = started.lock().unwrap().remove(0);
        slot.release();
        run_started(&rx);
        assert_eq!(keys(&started).last(), Some(&last), "the one a frame draws goes next");
        slot.release();
        drop(slot);
        run_started(&rx);
        assert_eq!(keys(&started).len(), LIMIT, "a slot released twice frees one place");
    }

    #[test]
    fn compiles_still_waiting_when_the_workers_stop_never_run() {
        let (tx, rx) = sync_channel(64);
        let compiles = Compiles::new(tx, LIMIT);
        let started = Started::default();
        for key in 1..=LIMIT + 2 { push_recording(&compiles, &started, key); }
        run_started(&rx);
        compiles.stop();
        started.lock().unwrap().clear();
        compiles.push(99, Box::new(|_| panic!("queued after the workers stopped")));
        assert!(rx.try_recv().is_err(), "nothing more starts, and the queue's sender is gone");
    }

    fn read(dev: &Device, loc: Loc, len: usize) -> Vec<u8> {
        let chunk = dev.chunks.iter().find(|c| c.buffer.as_id() == loc.buffer).expect("chunk of the location");
        unsafe { std::slice::from_raw_parts(chunk.contents.add(loc.offset as usize), len).to_vec() }
    }

    #[test]
    fn volume_region_metal_staging() {
        use super::super::{Gpu, Metal, Pool as AutoreleasePool};
        use crate::{format, open_flags, session::{TextureObj, World}, usage, Id};
        use std::time::Duration;

        let _pool = AutoreleasePool::new();
        let mut metal = Metal::new(open_flags::OFFSCREEN_WINDOWS, Arc::new(|_, _| {}), Arc::new(|| {})).expect("Metal device");
        let mut world = World::new();
        let sid = world.open(0);
        let session = world.session_mut(sid).unwrap();
        let id = Id::new(1, 1);
        let mut texture = TextureObj { format: format::R8, w: 8, h: 8, depth: 40, mips: 1,
            usage: usage::SAMPLED | usage::VOLUME, bytes: 0, imported: false, uploaded: 0, lent: None };
        metal.texture_create(session, id, &mut texture).unwrap();

        let mut warm = None;
        for boxes in [5, 1, 3, 5] {
            for i in 0..boxes {
                metal.texture_update_3d(session, id, &texture, [0, 0, i * 8], [8; 3], &[i as u8; 512]).unwrap();
            }
            assert_eq!(metal.uploads.len(), boxes as usize);
            let first = &metal.uploads[0];
            let staging = (first.staging, first.offset);
            metal.end_batch();
            assert!(metal.uploads.is_empty());
            assert!(metal.dev.settle(Duration::from_secs(10)), "GPU finished reading the staging buffers");
            metal.dev.arena_trim(u64::MAX); // include an idle interval between rounds
            let bytes: usize = metal.dev.volume_chunks.iter().map(|chunk| chunk.capacity).sum();
            assert!(bytes >= 5 * 512, "the warmed staging space survived GPU completion and idle trimming");
            let storage = (metal.uploads.as_ptr(), metal.uploads.capacity(), bytes, staging);
            assert_eq!(storage, *warm.get_or_insert(storage), "reuse upload records and the completed staging buffer");
        }
    }

    /// Texture uploads come from buffers the caller frees right after (the font service's atlas
    /// rectangles): the next one of the same length lands on the same address with other
    /// content, and must not be taken for the first (garbled and missing glyphs in small
    /// monospace labels, whose rectangles all have one size).
    #[test]
    fn transient_buffers_of_one_address_are_not_deduplicated() {
        let mut dev = Device::new(Mailbox::new(Arc::new(|_, _| {}))).expect("Metal device");
        // An enqueued command buffer must be committed before it is released: Metal's validation
        // layer stops the process on one destroyed uncommitted.
        let (buffer, seq) = dev.new_command_buffer(Default::default());
        let mut seen = Vec::new();
        for i in 0..8u8 {
            let data = vec![i + 1; 400];
            let loc = dev.arena_put_transient(&data, seq).expect("room");
            assert_eq!(read(&dev, loc, 400), data, "upload {i} has its own bytes");
            seen.push((loc.offset, i));
            drop(data);
        }
        let mut offsets: Vec<u64> = seen.iter().map(|s| s.0).collect();
        offsets.dedup();
        assert_eq!(offsets.len(), 8, "each upload has its own place");
        let () = unsafe { msg_send![buffer.as_id(), commit] };
    }
}
