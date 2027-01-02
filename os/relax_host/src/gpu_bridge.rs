//! Cross-adapter surface transport. Mapping, peer probes and retirement run on a worker.
//! The present path only submits and observes fences. No DMA address escapes to a client.

use crate::gpu_exec::bridge::{
    negotiate_bridge_layout, probe_p2p_topology, BridgeEndpointCaps, BridgeLayoutError,
    BridgePixelFormat, BridgeRing, BridgeSlotState, ConsumerAccess,
    ConsumerUse, DmaChunk, P2pDecision, P2pEndpointInfo, SharedSurfaceLayout,
};
use crate::gpu_exec::topology::GpuId;
use makepad_os_core::abi::{KernelPalTable, DMA_FLAG_CACHE_WC};
use makepad_os_nv::surface::{Surface3d, SurfaceFormat};
use std::sync::atomic::{fence, Ordering};
use std::sync::Arc;

const CHUNK: usize = 2 << 20;
const LARGE_CHUNK: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeError {
    Layout(BridgeLayoutError),
    WrongAdapter,
    InvalidSurface,
    OutOfMemory,
    Map,
    /// The mapping was never published and rollback could not be confirmed.
    Invalidation,
    Copy,
    ProducerHung,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeRequest {
    pub width: u32,
    pub height: u32,
    pub format: BridgePixelFormat,
    pub consumer_use: ConsumerUse,
}

/// A trusted, already resident linear image in the relevant adapter's default address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinearSurface {
    pub va: u64,
    pub pitch: u32,
}

/// Local images can be tiled. The shared slot is always linear so the other
/// adapter never has to interpret an NVIDIA memory layout.
#[derive(Clone, Copy)]
pub enum BridgeImage {
    Linear(LinearSurface),
    BlockLinear(Surface3d),
}

impl From<LinearSurface> for BridgeImage {
    fn from(surface: LinearSurface) -> Self { Self::Linear(surface) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CopyDirection {
    ToBridge,
    FromBridge,
}

pub(crate) fn nv_color(format: BridgePixelFormat) -> Option<SurfaceFormat> {
    match format {
        BridgePixelFormat::Bgra8Unorm => Some(SurfaceFormat::Bgra8),
        BridgePixelFormat::Rgba8Unorm => Some(SurfaceFormat::Rgba8),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeFrame {
    pub surface: LinearSurface,
    pub generation: u64,
    pub read_seq: u64,
}

/// Visit a live adapter once, or skip this service tick if another worker owns it.
pub trait BridgeEndpoint: Send {
    fn try_visit(&mut self, f: &mut dyn FnMut(&mut dyn BridgeGpu));

    fn visit_with(&mut self, _engines: &mut dyn BridgeEngines, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        self.try_visit(f);
    }
}

/// A composite lends a device only for the current callback, without displacing its HAL owner.
pub trait BridgeEngines {
    fn try_visit(&mut self, gpu: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu));
}

impl BridgeEngines for () {
    fn try_visit(&mut self, _: GpuId, _: &mut dyn FnMut(&mut dyn BridgeGpu)) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Write,
    Read,
    Scanout,
}

pub trait BridgeGpu {
    fn id(&self) -> GpuId;
    fn caps(&self) -> BridgeEndpointCaps;
    /// Drivers that only map their own coherent allocations supply the shared pages.
    fn pin(&mut self, _bytes: usize, _wc: bool) -> Result<Option<BridgePin>, BridgeError> { Ok(None) }
    fn unpin(&mut self, _id: u32) -> bool { false }
    fn map(&mut self, chunks: &[DmaChunk], access: Access, wc: bool) -> Result<u64, BridgeError>;
    /// True only once the engines are idle and invalidation is acknowledged.
    fn unmap(&mut self, va: u64, len: usize, access: Access) -> bool;
    /// None means the engine is busy and no work was queued. Fences complete in submit order.
    fn copy(&mut self, src: LinearSurface, dst: LinearSurface, row_bytes: u32, rows: u32)
        -> Result<Option<u64>, BridgeError>;
    fn supports_block_linear(&self) -> bool { false }
    fn copy_block_linear(&mut self, _direction: CopyDirection, _local: Surface3d, _shared: LinearSurface)
        -> Result<Option<u64>, BridgeError> { Err(BridgeError::InvalidSurface) }
    fn completed(&self, fence: u64) -> bool;
    fn read_bar(&self, _offset: u64, _bytes: &mut [u8]) -> bool { false }
}

/// An exclusive reservation from the consumer VRAM allocator. Only the allocator can establish
/// that these offsets are free of firmware, scanout and other clients. Never guess a free BAR
/// offset from the aperture size. The reservation must include all slots and outlive their maps.
pub struct PeerAperture<'a> {
    pub producer: P2pEndpointInfo<'a>,
    pub consumer: P2pEndpointInfo<'a>,
    pub dma_usable: bool,
    pub bar_bus: u64,
    pub offset: u64,
    pub consumer_va: u64,
    pub len: usize,
    pub reservation: Arc<dyn Send + Sync>,
}

#[derive(Clone, Copy)]
struct DmaPool<'a> {
    alloc: &'a dyn Fn(usize, u32) -> Option<(u64, u64)>,
    free: extern "C" fn(u64) -> i32,
}

impl DmaPool<'_> {
    fn allocate(self, bytes: usize, wc: bool) -> Result<Arc<SharedDmaBacking>, BridgeError> {
        let bytes = bytes.checked_next_multiple_of(CHUNK).ok_or(BridgeError::OutOfMemory)?;
        let mut backing = SharedDmaBacking {
            chunks: Vec::new(), bytes, owner: Owner::Host(self.free),
        };
        backing.chunks.try_reserve(bytes / CHUNK).map_err(|_| BridgeError::OutOfMemory)?;
        let flags = if wc { DMA_FLAG_CACHE_WC } else { 0 };
        let mut left = bytes;
        while left > 0 {
            // A fragmented pool can satisfy two smaller allocations.
            let chunk = [LARGE_CHUNK, CHUNK].into_iter().filter(|&len| len <= left)
                .find_map(|len| (self.alloc)(len, flags).map(|(kva, bus)| DmaChunk { kva, bus, len }))
                .ok_or(BridgeError::OutOfMemory)?;
            left -= chunk.len;
            backing.chunks.push(chunk);
        }
        Ok(Arc::new(backing))
    }
}

pub struct BridgePin {
    backing: Arc<SharedDmaBacking>,
    va: u64,
    id: u32,
}

trait PinnedPages: Send + Sync {
    fn read(&self, offset: usize, dst: &mut [u8]) -> Option<()>;
}

enum Owner {
    Pinned(Box<dyn PinnedPages>),
    Host(extern "C" fn(u64) -> i32),
    Peer { _reservation: Arc<dyn Send + Sync> },
}

/// Physical allocation is independent of the lifetime of either adapter.
pub struct SharedDmaBacking {
    chunks: Vec<DmaChunk>,
    bytes: usize,
    owner: Owner,
}

impl Drop for SharedDmaBacking {
    fn drop(&mut self) {
        if let Owner::Host(free) = self.owner {
            for chunk in &self.chunks {
                if free(chunk.kva) != 0 {
                    eprintln!("gpu bridge: DMA release failed");
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Mapping {
    Pinned { va: u64, id: u32, copy: Option<u64> },
    Pages { va: u64, access: Access },
    /// A failed TLB flush left no VA the host can retry.
    UntilStopped,
    /// The peer reservation already supplies a consumer mapping.
    Peer { va: u64, copy: Option<u64> },
}

struct QuarantinedBacking {
    backing: Arc<SharedDmaBacking>,
    mappings: [Option<(GpuId, Mapping)>; 2],
}

impl QuarantinedBacking {
    fn new(backing: Arc<SharedDmaBacking>) -> Self {
        Self { backing, mappings: [None, None] }
    }

    fn map(&mut self, index: usize, gpu: &mut dyn BridgeGpu, access: Access, wc: bool)
        -> Result<(), BridgeError>
    {
        match gpu.map(&self.backing.chunks, access, wc) {
            Ok(va) => {
                self.mappings[index] = Some((gpu.id(), Mapping::Pages { va, access }));
                Ok(())
            }
            Err(error) => {
                if error == BridgeError::Invalidation {
                    self.mappings[index] = Some((gpu.id(), Mapping::UntilStopped));
                }
                Err(error)
            }
        }
    }

    fn va(&self, index: usize) -> u64 {
        match self.mappings[index] {
            Some((_, Mapping::Pages { va, .. } | Mapping::Peer { va, .. } | Mapping::Pinned { va, .. })) => va,
            _ => unreachable!("only fully mapped slots enter the ring"),
        }
    }

    fn pinned(&self) -> bool {
        self.mappings.iter().any(Option::is_some)
    }
}

impl Drop for QuarantinedBacking {
    fn drop(&mut self) {
        // An abandoned adapter or worker must never hand a live DMA page to another owner.
        if self.pinned() {
            eprintln!("gpu bridge: retaining backing with outstanding GPU mappings");
            std::mem::forget(Arc::clone(&self.backing));
        }
    }
}

#[derive(Default)]
pub struct DmaQuarantine(Vec<QuarantinedBacking>);

impl DmaQuarantine {
    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    fn retire(&mut self, id: GpuId, mut safe: impl FnMut(Mapping, usize) -> bool) {
        self.0.retain_mut(|entry| {
            for mapping in &mut entry.mappings {
                if let Some((gpu, m)) = *mapping {
                    if gpu == id && safe(m, entry.backing.bytes) {
                        *mapping = None;
                    }
                }
            }
            entry.pinned()
        });
    }

    /// Retry after a fence, a scanout replacement, or a previous invalidation timeout.
    pub fn drain(&mut self, gpu: &mut dyn BridgeGpu) {
        self.retire(gpu.id(), |mapping, len| match mapping {
            Mapping::Pinned { id, copy, .. } => copy.is_none_or(|seq| gpu.completed(seq)) && gpu.unpin(id),
            Mapping::Pages { va, access } => gpu.unmap(va, len, access),
            Mapping::Peer { copy, .. } => copy.is_none_or(|fence| gpu.completed(fence)),
            Mapping::UntilStopped => false,
        });
    }

    /// Call only after a confirmed PCI stop and before discarding the old address spaces.
    /// A lost-device notification by itself is insufficient.
    pub fn device_stopped(&mut self, id: GpuId) {
        self.retire(id, |_, _| true);
    }
}

struct Slot {
    memory: QuarantinedBacking,
    generation: u64,
    write_fence: Option<u64>,
    last_write: u64,
    released: bool,
}

pub struct OsGpuBridge<const N: usize = 3> {
    producer: GpuId,
    consumer: GpuId,
    block_linear: [bool; 2],
    layout: SharedSurfaceLayout,
    ring: BridgeRing<N>,
    slots: Vec<Slot>,
    read_done: u64,
    failed: bool,
}

impl<const N: usize> OsGpuBridge<N> {
    /// Worker-only. A rejected topology, unavailable reservation, failed canary or failed
    /// peer mapping all negotiate a fresh host layout (including scanout cache policy).
    pub fn new(
        pal: &'static KernelPalTable,
        producer: &mut dyn BridgeGpu,
        consumer: &mut dyn BridgeGpu,
        request: BridgeRequest,
        peer: Option<PeerAperture<'_>>,
        quarantine: &mut DmaQuarantine,
    ) -> Result<Self, BridgeError> {
        let alloc = |bytes, flags| {
            let (mut kva, mut bus) = (0, 0);
            ((pal.dma_alloc)(bytes, flags, &mut kva, &mut bus) == 0 && kva != 0)
                .then_some((kva, bus))
        };
        let pool = DmaPool { alloc: &alloc, free: pal.dma_free };
        Self::open(pool, pal.monotonic_ns, producer, consumer, request, peer, quarantine)
    }

    fn open(
        pool: DmaPool<'_>,
        now: extern "C" fn() -> u64,
        producer: &mut dyn BridgeGpu,
        consumer: &mut dyn BridgeGpu,
        request: BridgeRequest,
        peer: Option<PeerAperture<'_>>,
        quarantine: &mut DmaQuarantine,
    ) -> Result<Self, BridgeError> {
        if producer.id() == consumer.id() { return Err(BridgeError::WrongAdapter) }
        let (src, dst) = (producer.caps(), consumer.caps());
        let layout = |verified| negotiate_bridge_layout(
            request.width, request.height, request.format, request.consumer_use, verified, &src, &dst,
        ).map_err(BridgeError::Layout);
        let host_layout = layout(false)?;
        if let Some(peer) = peer {
            if src.supports_p2p_bar_export && dst.supports_p2p_bar_import
                && !matches!(probe_p2p_topology(peer.dma_usable, &peer.producer, &peer.consumer),
                    P2pDecision::Rejected(_))
            {
                if let Ok(bridge) = layout(true).and_then(|peer_layout| Self::map_slots(
                    pool, producer, consumer, peer_layout, Some(&peer), quarantine,
                )) {
                    if verify_p2p_canary(
                        pool, now, producer, consumer, peer.offset, &bridge.slots[0].memory, quarantine,
                    ) {
                        return Ok(bridge);
                    }
                    bridge.detach(quarantine);
                }
                quarantine.drain(producer);
                quarantine.drain(consumer);
            }
        }
        Self::map_slots(pool, producer, consumer, host_layout, None, quarantine)
    }

    fn map_slots(
        pool: DmaPool<'_>,
        producer: &mut dyn BridgeGpu,
        consumer: &mut dyn BridgeGpu,
        layout: SharedSurfaceLayout,
        peer: Option<&PeerAperture<'_>>,
        quarantine: &mut DmaQuarantine,
    ) -> Result<Self, BridgeError> {
        let scanout = layout.consumer_mode == ConsumerAccess::DirectScanout;
        let wc = scanout && consumer.caps().prefers_wc_sysmem_scanout;
        let bytes = usize::try_from(layout.total_bytes).map_err(|_| BridgeError::OutOfMemory)?;
        let mut bridge = Self {
            producer: producer.id(), consumer: consumer.id(), layout,
            block_linear: [producer.supports_block_linear(), consumer.supports_block_linear()],
            ring: BridgeRing::default(), slots: Vec::with_capacity(N), read_done: 0, failed: false,
        };
        let mut map = |i| -> Result<(), BridgeError> {
            let memory = if let Some(range) = peer {
                QuarantinedBacking::new(range.slot(i, bytes)?)
            } else {
                let pin = match producer.pin(bytes, wc)? {
                    Some(pin) => Some((0, producer.id(), pin)),
                    None => consumer.pin(bytes, wc)?.map(|pin| (1, consumer.id(), pin)),
                };
                if let Some((index, gpu, pin)) = pin {
                    let mut memory = QuarantinedBacking::new(pin.backing);
                    memory.mappings[index] = Some((gpu, Mapping::Pinned { va: pin.va, id: pin.id, copy: None }));
                    memory
                } else {
                    QuarantinedBacking::new(pool.allocate(bytes, wc)?)
                }
            };
            bridge.slots.push(Slot {
                memory, generation: 0,
                write_fence: None, last_write: 0, released: false,
            });
            let memory = &mut bridge.slots[i].memory;
            if memory.mappings[0].is_none() {
                memory.map(0, producer, Access::Write, wc || peer.is_some())?;
            }
            if let Some(range) = peer {
                let va = range.consumer_va + (memory.backing.bytes * i) as u64;
                memory.mappings[1] = Some((consumer.id(), Mapping::Peer { va, copy: None }));
            } else if memory.mappings[1].is_none() {
                let access = if scanout { Access::Scanout } else { Access::Read };
                memory.map(1, consumer, access, wc)?;
            }
            Ok(())
        };
        if let Err(error) = (0..N).try_for_each(&mut map) {
            bridge.detach(quarantine);
            quarantine.drain(producer);
            quarantine.drain(consumer);
            return Err(error);
        }
        Ok(bridge)
    }

    pub fn producer(&self) -> GpuId { self.producer }
    pub fn consumer(&self) -> GpuId { self.consumer }
    pub fn layout(&self) -> SharedSurfaceLayout { self.layout }

    pub fn supports_image(&self, gpu: GpuId, image: BridgeImage) -> bool {
        let tiled = if gpu == self.producer { self.block_linear[0] }
            else if gpu == self.consumer { self.block_linear[1] } else { return false };
        let layout = self.layout;
        match image {
            BridgeImage::Linear(s) => s.pitch >= layout.width * layout.format.bpp(),
            BridgeImage::BlockLinear(s) => {
                if !tiled { return false }
                let Some(format) = nv_color(layout.format) else { return false };
                Surface3d::color_blocklinear(s.ptr, layout.width, layout.height, format).ok() == Some(s)
            }
        }
    }

    /// Keep the source resident until producer_done. On RingFull leave the slot free and
    /// the generation unconsumed so the next service tick can retry without waiting.
    pub fn try_submit(
        &mut self, gpu: &mut dyn BridgeGpu, surface: impl Into<BridgeImage>, generation: u64, now_ns: u64,
    ) -> Result<bool, BridgeError> {
        if gpu.id() != self.producer { return Err(BridgeError::WrongAdapter) }
        if self.failed { return Err(BridgeError::ProducerHung) }
        let surface = surface.into();
        if !self.supports_image(self.producer, surface) { return Err(BridgeError::InvalidSurface) }
        let Some(i) = self.ring.slots().iter().position(|s| *s == BridgeSlotState::Free) else {
            return Ok(false);
        };
        // BridgeRing chooses the first free index. Rotate the physical backing independently
        // so an idle consumer does not concentrate every frame on slot zero.
        let Some(next) = (i..N).filter(|&j| self.ring.slots()[j] == BridgeSlotState::Free
            && Arc::strong_count(&self.slots[j].memory.backing) == 1)
            .min_by_key(|&j| self.slots[j].last_write) else { return Ok(false) };
        self.slots.swap(i, next);
        let slot = &mut self.slots[i];
        let dest = LinearSurface { va: slot.memory.va(0), pitch: self.layout.row_pitch };
        let row = self.layout.width * self.layout.format.bpp();
        let fence = match surface {
            BridgeImage::Linear(s) => gpu.copy(s, dest, row, self.layout.height)?,
            BridgeImage::BlockLinear(s) => gpu.copy_block_linear(CopyDirection::ToBridge, s, dest)?,
        };
        let Some(seq) = fence else { return Ok(false) };
        let (acquired, write) = self.ring.try_acquire_write(now_ns).expect("free slot on live bridge");
        debug_assert_eq!(acquired, i);
        slot.last_write = write;
        slot.generation = generation;
        slot.write_fence = Some(seq);
        if let Some((_, Mapping::Pinned { copy, .. })) = &mut slot.memory.mappings[0] {
            *copy = Some(seq);
        }
        slot.released = false;
        Ok(true)
    }

    pub fn producer_done(&self, generation: u64) -> bool {
        !self.slots.iter().any(|s| s.generation == generation && s.write_fence.is_some())
    }

    /// Translate shared engine fence numbers into this ring's logical write sequence.
    pub fn poll(&mut self, gpu: &dyn BridgeGpu, now_ns: u64) -> Result<(), BridgeError> {
        self.poll_writes(gpu, now_ns, false)
    }

    /// The display coalesces completed frames. Encoders need each frame in submission order.
    pub fn poll_next(&mut self, gpu: &dyn BridgeGpu, now_ns: u64) -> Result<(), BridgeError> {
        self.poll_writes(gpu, now_ns, true)
    }

    fn poll_writes(&mut self, gpu: &dyn BridgeGpu, now_ns: u64, ordered: bool) -> Result<(), BridgeError> {
        if gpu.id() != self.producer { return Err(BridgeError::WrongAdapter) }
        let mut done = 0;
        let mut first = u64::MAX;
        for (state, slot) in self.ring.slots().iter().zip(&mut self.slots) {
            let completed = slot.write_fence.is_some_and(|seq| gpu.completed(seq));
            if self.failed {
                // A late fence after the watchdog still releases the source image.
                if completed { slot.write_fence = None }
                continue;
            }
            match *state {
                BridgeSlotState::ProducerBusy { write_seq, .. } => {
                    first = first.min(write_seq);
                    if completed { done = done.max(write_seq) }
                }
                BridgeSlotState::ReadyToConsume { .. } => first = 0,
                _ => {}
            }
        }
        if self.failed { return Err(BridgeError::ProducerHung) }
        // The ring normally coalesces all completions. Expose one at a time to an
        // encoder, without timing out completed writes held behind a ready frame.
        let visible = if ordered { done.min(first) } else { done };
        let watchdog = if visible < done { 0 } else { now_ns };
        let events = self.ring.poll_slots(visible, self.read_done, false, false, watchdog);
        // A later completion also proves an earlier fence that raced its own read.
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if events.completed & (1 << i) != 0 { slot.write_fence = None }
        }
        if events.detached != 0 {
            self.failed = true;
            return Err(BridgeError::ProducerHung);
        }
        Ok(())
    }

    /// Only for matching already pinned consumer images at bind time. A live read
    /// identifies its storage by address, independent of the logical ring index.
    pub fn consumer_surface(&self, index: usize) -> LinearSurface {
        LinearSurface { va: self.slots[index].memory.va(1), pitch: self.layout.row_pitch }
    }

    pub fn try_acquire_read(&mut self, now_ns: u64) -> Option<BridgeFrame> {
        let (index, read_seq) = self.ring.try_acquire_read(now_ns)?;
        let slot = &self.slots[index];
        Some(BridgeFrame {
            surface: self.consumer_surface(index),
            generation: slot.generation, read_seq,
        })
    }

    fn read_slot(&self, frame: BridgeFrame) -> Option<usize> {
        self.ring.slots().iter().enumerate().position(|(i, state)| {
            let slot = &self.slots[i];
            matches!(state, BridgeSlotState::ConsumerBusy { read_seq, .. } if *read_seq == frame.read_seq)
                && !slot.released && slot.generation == frame.generation
                && slot.memory.va(1) == frame.surface.va && self.layout.row_pitch == frame.surface.pitch
        })
    }

    pub fn try_copy_to_local(
        &mut self, gpu: &mut dyn BridgeGpu, frame: BridgeFrame, dst: impl Into<BridgeImage>,
    ) -> Result<Option<u64>, BridgeError> {
        if gpu.id() != self.consumer { return Err(BridgeError::WrongAdapter) }
        let index = self.read_slot(frame).ok_or(BridgeError::InvalidSurface)?;
        let dst = dst.into();
        if self.layout.consumer_mode == ConsumerAccess::DirectScanout || !self.supports_image(self.consumer, dst) {
            return Err(BridgeError::InvalidSurface);
        }
        let row = self.layout.width * self.layout.format.bpp();
        let result = match dst {
            BridgeImage::Linear(s) => gpu.copy(frame.surface, s, row, self.layout.height)?,
            BridgeImage::BlockLinear(s) => gpu.copy_block_linear(CopyDirection::FromBridge, s, frame.surface)?,
        };
        if let Some(seq) = result {
            if let Some((_, Mapping::Peer { copy, .. } | Mapping::Pinned { copy, .. })) =
                &mut self.slots[index].memory.mappings[1] {
                *copy = Some(seq);
            }
        }
        Ok(result)
    }

    pub fn poll_copy(&self, gpu: &dyn BridgeGpu, fence: u64) -> bool {
        gpu.id() == self.consumer && gpu.completed(fence)
    }

    /// Release only after the hardware has flipped past the surface, or its copy has retired.
    /// A newer discarded frame must not release an older frame still on screen.
    pub fn release(&mut self, read_seq: u64) {
        let mut oldest = u64::MAX;
        let mut latest = self.read_done;
        for (state, slot) in self.ring.slots().iter().zip(&mut self.slots) {
            if let BridgeSlotState::ConsumerBusy { read_seq: seq, .. } = *state {
                if seq == read_seq { slot.released = true }
                if !slot.released { oldest = oldest.min(seq) }
                latest = latest.max(seq);
            }
        }
        self.read_done = latest.min(oldest - 1);
        self.ring.poll_slots(0, self.read_done, false, false, 0);
    }

    /// Explicit capture only. Copy native-order pixels, omitting row and allocation padding.
    pub fn readback(&self, frame: BridgeFrame) -> Option<Vec<u8>> {
        self.readback_job(frame)?()
    }

    pub fn readback_job(&self, frame: BridgeFrame)
        -> Option<impl FnOnce() -> Option<Vec<u8>> + Send + 'static>
    {
        if self.layout.consumer_mode != ConsumerAccess::DirectScanout { return None }
        let backing = self.slots[self.read_slot(frame)?].memory.backing.clone();
        let layout = self.layout;
        Some(move || Self::capture(&backing, layout))
    }

    fn capture(backing: &SharedDmaBacking, layout: SharedSurfaceLayout) -> Option<Vec<u8>> {
        let row = (layout.width * layout.format.bpp()) as usize;
        let pitch = layout.row_pitch as usize;
        let len = row.checked_mul(layout.height as usize)?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(len).ok()?;
        pixels.resize(len, 0);
        let (mut index, mut start) = (0, 0);
        fence(Ordering::Acquire);
        for (y, line) in pixels.chunks_exact_mut(row).enumerate() {
            if let Owner::Pinned(pages) = &backing.owner {
                pages.read(y * pitch, line)?;
                continue;
            }
            let mut x = 0;
            while x < row {
                let offset = y * pitch + x;
                let chunk = backing.chunks.get(index)?;
                if offset >= start + chunk.len {
                    start += chunk.len;
                    index += 1;
                    continue;
                }
                let within = offset - start;
                let count = (chunk.len - within).min(row - x);
                // SAFETY: this live read lease pins the PAL allocation. The producer fence
                // has retired, the slot cannot be reused, and both spans are bounded above.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (chunk.kva as *const u8).add(within), line[x..].as_mut_ptr(), count,
                    );
                }
                x += count;
            }
        }
        Some(pixels)
    }

    /// Detach immediately on device loss. Late DMA and pending scanout are retired by drain.
    pub fn detach(self, quarantine: &mut DmaQuarantine) {
        quarantine.0.extend(self.slots.into_iter().map(|s| s.memory).filter(|m| m.pinned()));
    }
}

impl PeerAperture<'_> {
    fn slot(&self, index: usize, bytes: usize) -> Result<Arc<SharedDmaBacking>, BridgeError> {
        let bytes = bytes.checked_next_multiple_of(4096).ok_or(BridgeError::Map)?;
        let start = bytes.checked_mul(index).ok_or(BridgeError::Map)?;
        let end = start.checked_add(bytes).ok_or(BridgeError::Map)?;
        if end > self.len || self.bar_bus == 0 || (self.offset | self.bar_bus | self.consumer_va) & 4095 != 0
            || self.offset.checked_add(end as u64).is_none_or(|v| v > self.consumer.rebar_bytes)
            || self.consumer_va.checked_add(end as u64).is_none()
        {
            return Err(BridgeError::Map);
        }
        let base = self.bar_bus.checked_add(self.offset).ok_or(BridgeError::Map)?;
        base.checked_add(end as u64).ok_or(BridgeError::Map)?;
        let chunks = external_chunks(base + start as u64, bytes);
        Ok(Arc::new(SharedDmaBacking {
            chunks, bytes, owner: Owner::Peer { _reservation: Arc::clone(&self.reservation) },
        }))
    }
}

fn external_chunks(bus: u64, bytes: usize) -> Vec<DmaChunk> {
    let mut chunks = Vec::new();
    let mut cursor = 0;
    while cursor < bytes {
        let len = 1usize << (bytes - cursor).ilog2();
        chunks.push(DmaChunk { kva: 0, bus: bus + cursor as u64, len });
        cursor += len;
    }
    chunks
}

/// Worker-only probe. The first, unpublished peer slot doubles as scratch. Time an actual
/// transfer (up to 2 MiB) rather than estimating bandwidth from the 64-byte readback.
fn verify_p2p_canary(
    pool: DmaPool<'_>,
    now: extern "C" fn() -> u64,
    producer: &mut dyn BridgeGpu,
    consumer: &dyn BridgeGpu,
    offset: u64,
    peer: &QuarantinedBacking,
    quarantine: &mut DmaQuarantine,
) -> bool {
    const TIMEOUT_NS: u64 = 50_000_000;
    const MIN_BYTES_PER_NS: u64 = 4;
    let Ok(source) = pool.allocate(CHUNK, false) else { return false };
    let mut scratch = QuarantinedBacking::new(source);
    let nonce = now();
    let mut expected = [0u8; 64];
    for (i, word) in expected.chunks_exact_mut(8).enumerate() {
        word.copy_from_slice(&(nonce.rotate_left(i as u32) ^ (0xc0de_0000 + i as u64)).to_le_bytes());
    }
    // SAFETY: this new, zeroed PAL allocation has a 2 MiB first chunk and no device mappings.
    unsafe {
        std::ptr::copy_nonoverlapping(expected.as_ptr(), scratch.backing.chunks[0].kva as *mut u8, 64);
    }
    fence(Ordering::Release);
    let mut check = || {
        scratch.map(0, producer, Access::Read, false).ok()?;
        let src = LinearSurface { va: scratch.va(0), pitch: 4096 };
        let dst = LinearSurface { va: peer.va(0), pitch: 4096 };
        let bytes = peer.backing.bytes.min(CHUNK);
        let start = now();
        let submitted = producer.copy(src, dst, 4096, (bytes / 4096) as u32).ok()??;
        makepad_os_core::safe_hw::poll_bounded(
            || now(), TIMEOUT_NS, TIMEOUT_NS as u32,
            || Ok(producer.completed(submitted).then_some(())), std::hint::spin_loop,
        ).ok()?;
        let elapsed = now().wrapping_sub(start);
        let mut observed = [0u8; 64];
        (elapsed != 0 && elapsed <= TIMEOUT_NS && bytes as u64 >= elapsed * MIN_BYTES_PER_NS
            && consumer.read_bar(offset, &mut observed) && observed == expected).then_some(())
    };
    let passed = check().is_some();
    quarantine.0.push(scratch);
    quarantine.drain(producer);
    passed
}

use makepad_os_amd as amd;
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_intel as intel;

use makepad_os_nv::{ce, pushbuf::PushBuf, GpuBuf, NvDevice, NvTransport, PinnedId};

pub struct NvBridgeGpu<'a, T: NvTransport + 'static> {
    pub id: GpuId,
    pub device: &'a mut NvDevice<'static, T>,
    pub transport: &'static T,
}

struct NvPages<T: NvTransport + 'static>(Arc<GpuBuf<'static, T>>);

// SAFETY: the boot transport is Send + Sync. Its coherent DMA allocation remains
// pinned by the Arc through both mappings and every capture. The only CPU access
// is a bounded read after the producer fence, with reuse excluded by the lease.
unsafe impl<T: NvTransport> Send for NvPages<T> {}
unsafe impl<T: NvTransport> Sync for NvPages<T> {}

impl<T: NvTransport> PinnedPages for NvPages<T> {
    fn read(&self, offset: usize, dst: &mut [u8]) -> Option<()> {
        self.0.buf.read(offset, dst).ok()
    }
}

impl<T: NvTransport> BridgeGpu for NvBridgeGpu<'_, T> {
    fn id(&self) -> GpuId { self.id }

    fn caps(&self) -> BridgeEndpointCaps {
        BridgeEndpointCaps {
            max_extent: [makepad_os_nv::surface::MAX_SURFACE_DIM; 2],
            max_pitch_bytes: ce::CE_MAX_LINE, linear_pitch_align: 256, page_align_bytes: 4096,
            supports_formats: linear_formats(), direct_linear_sysmem_scanout: false,
            direct_linear_sysmem_sample: false, prefers_wc_sysmem_scanout: false,
            // A peer may write a reserved BAR1 region. The CE has no arbitrary
            // foreign page import, so in the other direction it supplies coherent pages.
            supports_p2p_bar_import: self.device.info().pci.bars[1].size != 0,
            supports_p2p_bar_export: false,
        }
    }

    fn pin(&mut self, bytes: usize, wc: bool) -> Result<Option<BridgePin>, BridgeError> {
        let flags = if wc { DMA_FLAG_CACHE_WC } else { 0 };
        let pin = self.device.alloc_pinned(bytes, flags).map_err(|_| BridgeError::OutOfMemory)?;
        let Ok(pages) = self.device.screen_readback(pin.id) else {
            self.device.release_pinned(pin.id).map_err(|_| BridgeError::Invalidation)?;
            return Err(BridgeError::Map);
        };
        let chunks = external_chunks(pages.buf.dma(), bytes);
        let owner = Owner::Pinned(Box::new(NvPages(pages)));
        Ok(Some(BridgePin { va: pin.gpu_va.0, id: pin.id.0,
            backing: Arc::new(SharedDmaBacking { chunks, bytes, owner }) }))
    }

    fn unpin(&mut self, id: u32) -> bool {
        self.device.release_pinned(PinnedId(id)).is_ok()
    }

    fn map(&mut self, _: &[DmaChunk], _: Access, _: bool) -> Result<u64, BridgeError> {
        Err(BridgeError::Map)
    }

    fn unmap(&mut self, _: u64, _: usize, _: Access) -> bool { false }

    fn supports_block_linear(&self) -> bool { true }

    fn copy_block_linear(&mut self, direction: CopyDirection, local: Surface3d, shared: LinearSurface)
        -> Result<Option<u64>, BridgeError>
    {
        let copy = ce::BlockLinearCopy::image(&local, shared.va, shared.pitch)
            .map_err(|_| BridgeError::InvalidSurface)?;
        let mut methods = PushBuf::new();
        match direction {
            CopyDirection::ToBridge => ce::ce_copy_bl_to_pitch(&mut methods, copy),
            CopyDirection::FromBridge => ce::ce_copy_pitch_to_bl(&mut methods, copy),
        }
        self.device.try_kernel_copy(methods).map_err(|_| BridgeError::Copy)
    }

    fn copy(&mut self, src: LinearSurface, dst: LinearSurface, row_bytes: u32, rows: u32)
        -> Result<Option<u64>, BridgeError>
    {
        let mut methods = PushBuf::new();
        ce::ce_copy_2d(&mut methods, src.va, src.pitch, dst.va, dst.pitch, row_bytes, rows)
            .map_err(|_| BridgeError::InvalidSurface)?;
        self.device.try_kernel_copy(methods).map_err(|_| BridgeError::Copy)
    }

    fn completed(&self, seq: u64) -> bool { self.device.completed_fence() >= seq }

    fn read_bar(&self, offset: u64, bytes: &mut [u8]) -> bool {
        self.transport.bar1_read(offset, bytes).is_ok()
    }
}

pub struct AmdBridgeGpu<'a, M: Mmio, D: Mmio, A: amd::GpuAlloc, C: Clock> {
    pub device: &'a mut amd::AmdDevice<M, D, A>,
    pub clock: &'a C,
    pub id: GpuId,
}

pub struct IntelBridgeGpu<'a, M: Mmio, G: Mmio, A: intel::GpuAlloc, C: Clock> {
    pub device: &'a mut intel::IntelDevice<M, G, A>,
    pub clock: &'a C,
    pub id: GpuId,
}

fn linear_formats() -> u32 {
    use BridgePixelFormat::*;
    Bgra8Unorm.bit() | Rgba8Unorm.bit() | Rgba16Float.bit() | Rgb10A2Unorm.bit()
}

impl<M: Mmio, D: Mmio, A: amd::GpuAlloc, C: Clock> BridgeGpu for AmdBridgeGpu<'_, M, D, A, C> {
    fn id(&self) -> GpuId { self.id }

    fn caps(&self) -> BridgeEndpointCaps {
        BridgeEndpointCaps {
            max_extent: [1 << 14; 2], max_pitch_bytes: 1 << 16, linear_pitch_align: 256,
            page_align_bytes: amd::PAGE_SIZE as u32, supports_formats: linear_formats(),
            direct_linear_sysmem_scanout: false, direct_linear_sysmem_sample: true,
            prefers_wc_sysmem_scanout: false, supports_p2p_bar_export: true,
            supports_p2p_bar_import: !self.device.profile.is_apu && self.device.alloc.vram_size() != 0,
        }
    }

    fn map(&mut self, chunks: &[DmaChunk], access: Access, wc: bool) -> Result<u64, BridgeError> {
        if access == Access::Scanout { return Err(BridgeError::Map) }
        let pieces: Vec<_> = chunks.iter().map(|c| amd::ExternalChunk { bus: c.bus, len: c.len }).collect();
        self.device.map_external_chunks(self.clock, 0, &pieces, access == Access::Write, wc)
            .map_err(|e| match e {
                amd::AmdError::Timeout(_) => BridgeError::Invalidation,
                _ => BridgeError::Map,
            })
    }

    fn unmap(&mut self, va: u64, len: usize, _access: Access) -> bool {
        self.device.unmap_external_chunks(self.clock, 0, va, len).is_ok()
    }

    fn copy(&mut self, src: LinearSurface, dst: LinearSurface, row_bytes: u32, rows: u32)
        -> Result<Option<u64>, BridgeError>
    {
        let copy = amd::Copy2d {
            src_va: src.va, src_pitch: src.pitch, dst_va: dst.va, dst_pitch: dst.pitch, row_bytes, rows,
        };
        // Use the ring's own completion word. The optional 64-bit user timeline and the
        // engine fence count different things (other clients also submit on this engine).
        let seq = self.device.sdma.next_fence;
        match self.device.submit_copy_2d_async(&copy, None) {
            Ok(_) => Ok(Some(seq.into())),
            Err(amd::AmdError::RingFull(_)) => Ok(None),
            Err(_) => Err(BridgeError::Copy),
        }
    }

    fn completed(&self, seq: u64) -> bool {
        self.device.sdma.completed_fence(&self.device.alloc).wrapping_sub(seq as u32) < 1 << 31
    }

    fn read_bar(&self, offset: u64, bytes: &mut [u8]) -> bool {
        self.device.alloc.read_vram(offset, bytes)
    }
}

impl<M: Mmio, G: Mmio, A: intel::GpuAlloc, C: Clock> BridgeGpu for IntelBridgeGpu<'_, M, G, A, C> {
    fn id(&self) -> GpuId { self.id }

    fn caps(&self) -> BridgeEndpointCaps {
        BridgeEndpointCaps {
            max_extent: [u16::MAX as u32; 2], max_pitch_bytes: u16::MAX as u32, linear_pitch_align: 64,
            page_align_bytes: intel::PAGE_SIZE as u32, supports_formats: linear_formats(),
            direct_linear_sysmem_scanout: true, direct_linear_sysmem_sample: true,
            prefers_wc_sysmem_scanout: true, supports_p2p_bar_export: true,
            supports_p2p_bar_import: !self.device.profile.is_integrated && self.device.alloc.lmem_size() != 0,
        }
    }

    fn map(&mut self, chunks: &[DmaChunk], access: Access, wc: bool) -> Result<u64, BridgeError> {
        let pieces: Vec<_> = chunks.iter().map(|c| intel::ExternalChunk { bus: c.bus, len: c.len }).collect();
        if access == Access::Scanout {
            self.device.map_scanout_chunks(&pieces, wc).map(u64::from).map_err(|_| BridgeError::Map)
        } else {
            self.device.map_external_chunks(self.clock, 0, &pieces, access == Access::Write, wc)
                .map_err(|e| match e {
                    intel::IntelError::Timeout(_) | intel::IntelError::ForcewakeTimeout(_) => BridgeError::Invalidation,
                    _ => BridgeError::Map,
                })
        }
    }

    fn unmap(&mut self, va: u64, len: usize, access: Access) -> bool {
        if access == Access::Scanout {
            self.device.unmap_scanout_chunks(va as u32, len).is_ok()
        } else {
            self.device.unmap_external_chunks(self.clock, 0, va, len).is_ok()
        }
    }

    fn copy(&mut self, src: LinearSurface, dst: LinearSurface, row_bytes: u32, rows: u32)
        -> Result<Option<u64>, BridgeError>
    {
        let copy = intel::Copy2d {
            src_va: src.va, src_pitch: src.pitch, dst_va: dst.va, dst_pitch: dst.pitch, row_bytes, rows,
        };
        match self.device.submit_copy_2d_async(self.clock, &copy, None) {
            Ok(seq) => Ok(Some(seq)),
            Err(intel::IntelError::RingFull(_)) => Ok(None),
            Err(_) => Err(BridgeError::Copy),
        }
    }

    fn completed(&self, seq: u64) -> bool {
        self.device.alloc.read_u64(&self.device.bcs.fence_buf, 0).wrapping_sub(seq) < 1 << 63
    }

    fn read_bar(&self, offset: u64, bytes: &mut [u8]) -> bool {
        self.device.alloc.read_lmem(offset, bytes)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![forbid(unsafe_code)]

    use super::*;
    use crate::gpu_exec::bridge::{BridgeTransport, FLIP_STALL_NS};
    use crate::gpu_exec::topology::GpuKind;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static PAGES: RefCell<Vec<Box<[u8]>>> = const { RefCell::new(Vec::new()) };
        static CLOCK: Cell<u64> = const { Cell::new(0) };
    }

    fn alloc(len: usize, _: u32) -> Option<(u64, u64)> {
        let mut bytes = vec![0; len].into_boxed_slice();
        let kva = bytes.as_mut_ptr() as u64;
        PAGES.with_borrow_mut(|pages| {
            pages.push(bytes);
            Some((kva, pages.len() as u64 * 2 * LARGE_CHUNK as u64))
        })
    }

    extern "C" fn free(kva: u64) -> i32 {
        PAGES.with_borrow_mut(|pages| {
            let Some(i) = pages.iter().position(|p| p.as_ptr() as u64 == kva) else { return -1 };
            pages.swap_remove(i);
            0
        })
    }

    extern "C" fn now() -> u64 {
        CLOCK.with(|c| { c.set(c.get() + 10); c.get() })
    }

    extern "C" fn slow_transfer() -> u64 {
        CLOCK.with(|c| { c.set(c.get() + 20_000); c.get() })
    }

    const POOL: DmaPool<'static> = DmaPool { alloc: &alloc, free };
    pub(crate) fn test_bridge<const N: usize>(
        producer: &mut dyn BridgeGpu, consumer: &mut dyn BridgeGpu, request: BridgeRequest,
    ) -> OsGpuBridge<N> {
        OsGpuBridge::open(POOL, now, producer, consumer, request, None, &mut DmaQuarantine::default()).unwrap()
    }

    pub(crate) fn test_peer_bridge(
        producer: &mut dyn BridgeGpu, consumer: &mut dyn BridgeGpu, request: BridgeRequest, aperture: PeerAperture<'_>,
    ) -> OsGpuBridge {
        OsGpuBridge::open(POOL, now, producer, consumer, request, Some(aperture), &mut DmaQuarantine::default()).unwrap()
    }

    const REQUEST: BridgeRequest = BridgeRequest {
        width: 63, height: 2, format: BridgePixelFormat::Bgra8Unorm, consumer_use: ConsumerUse::DirectScanout,
    };

    #[derive(Default)]
    pub(crate) struct MockGpu {
        pub(crate) id: u16,
        pub(crate) reject_unmap: bool,
        pub(crate) map_error: Option<BridgeError>,
        pub(crate) busy: bool,
        pub(crate) submitted: u64,
        pub(crate) done: u64,
        pub(crate) maps: usize,
        pub(crate) scanout: bool,
        pub(crate) canary_matches: bool,
        pub(crate) tiled: bool,
        pub(crate) last_tile: Option<(CopyDirection, Surface3d, LinearSurface)>,
    }

    impl BridgeGpu for MockGpu {
        fn id(&self) -> GpuId { GpuId(self.id) }
        fn caps(&self) -> BridgeEndpointCaps {
            BridgeEndpointCaps {
                max_extent: [8192; 2], max_pitch_bytes: 65536, linear_pitch_align: 256,
                page_align_bytes: 4096, supports_formats: linear_formats(),
                direct_linear_sysmem_scanout: self.scanout, direct_linear_sysmem_sample: false,
                prefers_wc_sysmem_scanout: true, supports_p2p_bar_export: true, supports_p2p_bar_import: true,
            }
        }
        fn map(&mut self, _: &[DmaChunk], access: Access, wc: bool) -> Result<u64, BridgeError> {
            if let Some(error) = self.map_error { return Err(error) }
            if access == Access::Scanout { assert!(self.scanout && wc) }
            self.maps += 1;
            Ok((self.maps as u64) << 26)
        }
        fn unmap(&mut self, _: u64, _: usize, _: Access) -> bool {
            if self.reject_unmap { return false }
            self.maps -= 1;
            true
        }
        fn copy(&mut self, src: LinearSurface, dst: LinearSurface, row: u32, _: u32)
            -> Result<Option<u64>, BridgeError>
        {
            assert!(src.pitch >= row && dst.pitch >= row);
            if self.busy { return Ok(None) }
            self.submitted += 1;
            Ok(Some(self.submitted))
        }
        fn completed(&self, seq: u64) -> bool { self.done >= seq }
        fn supports_block_linear(&self) -> bool { self.tiled }
        fn copy_block_linear(&mut self, direction: CopyDirection, local: Surface3d, shared: LinearSurface)
            -> Result<Option<u64>, BridgeError>
        {
            assert!(self.tiled);
            self.last_tile = Some((direction, local, shared));
            self.submitted += 1;
            Ok(Some(self.submitted))
        }
        fn read_bar(&self, _: u64, bytes: &mut [u8]) -> bool {
            if self.canary_matches {
                PAGES.with_borrow(|p| bytes.copy_from_slice(&p.last().unwrap()[..64]));
            }
            true
        }
    }

    #[test]
    fn shared_dma_backing_quarantine_retains_chunks_on_unmap_err_and_drains_on_ok() {
        let mut producer = MockGpu::default();
        let mut consumer = MockGpu { id: 1, reject_unmap: true, ..Default::default() };
        let mut queue = DmaQuarantine::default();
        let mut memory = QuarantinedBacking::new(POOL.allocate(2 * LARGE_CHUNK + 4096, false).unwrap());
        let observer = Arc::downgrade(&memory.backing);
        assert_eq!(memory.backing.chunks.iter().map(|c| c.len).collect::<Vec<_>>(),
            [LARGE_CHUNK, LARGE_CHUNK, CHUNK]);
        memory.map(0, &mut producer, Access::Write, false).unwrap();
        memory.map(1, &mut consumer, Access::Read, false).unwrap();
        queue.0.push(memory);
        queue.drain(&mut producer);
        queue.drain(&mut consumer);
        assert_eq!(PAGES.with_borrow(Vec::len), 3);
        assert!(observer.upgrade().is_some());
        queue.drain(&mut producer);
        consumer.reject_unmap = false;
        queue.drain(&mut consumer);
        assert!(queue.is_empty() && observer.upgrade().is_none());
        assert_eq!(PAGES.with_borrow(Vec::len), 0);
        assert_eq!((producer.maps, consumer.maps), (0, 0));
    }

    #[test]
    fn rollback_keeps_unconfirmed_mapping_until_stop() {
        let mut producer = MockGpu::default();
        let mut consumer = MockGpu {
            id: 1, map_error: Some(BridgeError::Invalidation), ..Default::default()
        };
        let mut queue = DmaQuarantine::default();
        let bridge = OsGpuBridge::<2>::open(POOL, now, &mut producer, &mut consumer, REQUEST, None, &mut queue);
        assert!(matches!(bridge, Err(BridgeError::Invalidation)));
        assert_eq!((producer.maps, PAGES.with_borrow(Vec::len)), (0, 1));
        queue.device_stopped(producer.id());
        assert!(!queue.is_empty());
        queue.device_stopped(consumer.id());
        assert!(queue.is_empty());
        assert_eq!(PAGES.with_borrow(Vec::len), 0);
    }

    #[test]
    fn ring_full_retries_and_consumer_reads_wait_for_the_real_fence() {
        let mut producer = MockGpu { submitted: 24, busy: true, ..Default::default() };
        let mut consumer = MockGpu { id: 1, scanout: true, ..Default::default() };
        let mut queue = DmaQuarantine::default();
        let mut bridge = test_bridge::<2>(&mut producer, &mut consumer, REQUEST);
        let src = LinearSurface { va: 0x1000, pitch: 256 };
        assert!(!bridge.try_submit(&mut producer, src, 2, 0).unwrap());
        assert!(bridge.producer_done(2));
        producer.busy = false;
        assert!(bridge.try_submit(&mut producer, src, 2, 1).unwrap());
        producer.done = 24;
        bridge.poll(&producer, 2).unwrap();
        assert!(bridge.try_acquire_read(2).is_none());
        PAGES.with_borrow_mut(|p| {
            p[0][252] = 9;
            p[0][256] = 1;
        });
        producer.done = 25;
        bridge.poll(&producer, 3).unwrap();
        assert!(bridge.producer_done(2));
        let frame = bridge.try_acquire_read(3).unwrap();
        let bytes = bridge.readback(frame).unwrap();
        assert_eq!((frame.generation, bytes.len(), bytes[252]), (2, 504, 1));
        assert!(bridge.try_submit(&mut producer, src, 3, 4).unwrap());
        producer.done += 1;
        bridge.poll(&producer, 5).unwrap();
        let next = bridge.try_acquire_read(5).unwrap();
        bridge.release(next.read_seq);
        assert!(bridge.readback(frame).is_some());
        assert!(!bridge.try_submit(&mut producer, src, 4, 6).unwrap());
        bridge.release(frame.read_seq);
        assert!(bridge.readback(frame).is_none());
        assert!(bridge.try_submit(&mut producer, src, 4, 6).unwrap());
        assert_eq!(bridge.poll(&producer, FLIP_STALL_NS + 6), Err(BridgeError::ProducerHung));
        assert!(!bridge.producer_done(4));
        producer.done += 1;
        assert_eq!(bridge.poll(&producer, FLIP_STALL_NS + 7), Err(BridgeError::ProducerHung));
        assert!(bridge.producer_done(4));
        bridge.detach(&mut queue);
        queue.drain(&mut producer);
        queue.drain(&mut consumer);
        assert!(queue.is_empty());
    }

    #[test]
    fn block_linear_copies_validate_the_whole_image_and_preserve_both_fences() {
        let mut src = MockGpu { tiled: true, ..Default::default() };
        let mut dst = MockGpu { id: 1, tiled: true, ..Default::default() };
        let mut bridge: OsGpuBridge = test_bridge(&mut src, &mut dst, REQUEST);
        let a = Surface3d::color_blocklinear(makepad_os_nv::GpuPtr(4096), 63, 2, SurfaceFormat::Bgra8).unwrap();
        let b = Surface3d { ptr: makepad_os_nv::GpuPtr(8192), ..a };
        for bad in [
            Surface3d { pitch: a.pitch + 64, ..a }, Surface3d { w: 64, ..a },
            Surface3d { format: SurfaceFormat::Rgba8, ..a }, Surface3d { ptr: makepad_os_nv::GpuPtr(1), ..a },
        ] {
            assert_eq!(bridge.try_submit(&mut src, BridgeImage::BlockLinear(bad), 1, 0), Err(BridgeError::InvalidSurface));
        }
        assert_eq!(src.submitted, 0);
        assert!(bridge.try_submit(&mut src, BridgeImage::BlockLinear(a), 1, 0).unwrap());
        assert!(bridge.try_acquire_read(1).is_none());
        src.done = 1;
        bridge.poll(&src, 2).unwrap();
        let frame = bridge.try_acquire_read(2).unwrap();
        assert_eq!(src.last_tile, Some((CopyDirection::ToBridge, a, frame.surface)));
        let seq = bridge.try_copy_to_local(&mut dst, frame, BridgeImage::BlockLinear(b)).unwrap().unwrap();
        assert_eq!(dst.last_tile, Some((CopyDirection::FromBridge, b, frame.surface)));
        assert!(!bridge.poll_copy(&dst, seq));
        dst.done = 1;
        assert!(bridge.poll_copy(&dst, seq));
        bridge.release(frame.read_seq);
        let mut retired = DmaQuarantine::default();
        bridge.detach(&mut retired);
        retired.drain(&mut src);
        retired.drain(&mut dst);
        assert!(retired.is_empty());
    }

    #[cfg(feature = "cpu-gop")]
    #[test]
    fn nv_pinned_ring_exports_real_pixels_and_retires_both_mappings() {
        use makepad_os_nv::{NvConfig, SimNvTransport};
        use crate::gpu_registry::GpuRegistry;
        static TRANSPORT: std::sync::OnceLock<SimNvTransport> = std::sync::OnceLock::new();
        let tx = TRANSPORT.get_or_init(SimNvTransport::default);
        let mut dev = NvDevice::probe_and_boot_with(tx, None, NvConfig::mock()).unwrap();
        let mut registry = GpuRegistry::default();
        registry.add(0, tx.pci_desc(), 0, 0, vec![], false, false);
        let adapter = &registry.adapters[0];
        adapter.bind_nvidia(&dev, |_, _| {}).unwrap();
        let identity = adapter.live_identity();
        assert_eq!(identity.vram_bytes, dev.info().vram_bytes);
        assert!(identity.vram_bytes > 0);
        assert_eq!(identity.compute_score, dev.info().sm_count);
        assert_eq!(identity.codecs.h264_enc, dev.can_submit_nvenc());
        let initial = dev.pinned_live_count();
        let image = dev.alloc_vram(4096, 4096).unwrap();
        let mut pattern = [0u8; 512];
        for (i, byte) in pattern.iter_mut().enumerate() { *byte = (i + i / 256) as u8; }
        dev.dma_h2d(image, &pattern).unwrap();
        let waits = dev.fence_waits();
        let mut nv = NvBridgeGpu { device: &mut dev, transport: tx, id: identity.id };
        let mut dst = MockGpu { id: 1, scanout: true, ..Default::default() };
        let mut bridge: OsGpuBridge = test_bridge(&mut nv, &mut dst, REQUEST);
        assert_eq!(nv.device.pinned_live_count(), initial + 3);
        assert!(bridge.try_submit(&mut nv, LinearSurface { va: image.0, pitch: 256 }, 9, 0).unwrap());
        bridge.poll(&nv, 1).unwrap();
        let frame = bridge.try_acquire_read(1).unwrap();
        let job = bridge.readback_job(frame).unwrap();
        bridge.release(frame.read_seq);
        let tile = nv.device.alloc_vram(Surface3d::blocklinear_bytes(63, 2, SurfaceFormat::Bgra8), 4096).unwrap();
        let local = Surface3d::color_blocklinear(tile, 63, 2, SurfaceFormat::Bgra8).unwrap();
        let src = LinearSurface { va: image.0, pitch: 256 };
        let fence = nv.copy_block_linear(CopyDirection::FromBridge, local, src).unwrap().unwrap();
        assert!(nv.completed(fence));
        assert!(bridge.try_submit(&mut nv, BridgeImage::BlockLinear(local), 10, 2).unwrap());
        bridge.poll(&nv, 3).unwrap();
        let tiled = bridge.try_acquire_read(3).unwrap();
        assert_eq!(bridge.readback(tiled).unwrap(), [&pattern[..252], &pattern[256..508]].concat());
        bridge.release(tiled.read_seq);
        let mut retired = DmaQuarantine::default();
        bridge.detach(&mut retired);
        retired.drain(&mut nv);
        assert!(!retired.is_empty());
        retired.drain(&mut dst);
        assert!(retired.is_empty());
        assert_eq!(nv.device.pinned_live_count(), initial);
        assert_eq!(nv.device.fence_waits(), waits);
        assert_eq!(job().unwrap(), [&pattern[..252], &pattern[256..508]].concat());
        dev.free_vram(tile).unwrap();
        dev.free_vram(image).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn three_slots_preserve_encoder_order_and_hold_async_captures() {
        let mut producer = MockGpu::default();
        let mut consumer = MockGpu { id: 1, scanout: true, ..Default::default() };
        let mut bridge: OsGpuBridge = test_bridge(&mut producer, &mut consumer, REQUEST);
        let src = LinearSurface { va: 0x1000, pitch: 256 };
        for generation in 1..=3 {
            assert!(bridge.try_submit(&mut producer, src, generation, 0).unwrap());
        }
        assert!(!bridge.try_submit(&mut producer, src, 4, 0).unwrap());
        producer.done = 3;
        let mut captures = Vec::new();
        let now = FLIP_STALL_NS + 1;
        for generation in 1..=3 {
            bridge.poll_next(&producer, now).unwrap();
            bridge.poll_next(&producer, now).unwrap();
            let frame = bridge.try_acquire_read(now).unwrap();
            assert_eq!(frame.generation, generation);
            assert_eq!(frame.surface.va, generation << 26);
            captures.push(bridge.readback_job(frame).unwrap());
            bridge.release(frame.read_seq);
        }
        assert!(!bridge.try_submit(&mut producer, src, 4, now + 1).unwrap());
        assert_eq!(captures.pop().unwrap()().unwrap().len(), 504);
        assert!(bridge.try_submit(&mut producer, src, 4, now + 2).unwrap());
        producer.done = 4;
        bridge.poll_next(&producer, now + 3).unwrap();
        let frame = bridge.try_acquire_read(now + 3).unwrap();
        assert_eq!(frame.surface.va, 3 << 26);
        bridge.release(frame.read_seq);
        drop(captures);
        let mut retired = DmaQuarantine::default();
        bridge.detach(&mut retired);
        retired.drain(&mut producer);
        retired.drain(&mut consumer);
        assert!(retired.is_empty());
    }

    #[test]
    fn peer_canary_failure_renegotiates_host_scanout() {
        let endpoint = P2pEndpointInfo {
            kind: GpuKind::Discrete, segment: 0, rebar_bytes: 1 << 30, bridges: &[],
        };
        for (dma_usable, canary_matches, slow, verified) in [
            (false, true, false, false), (true, false, false, false),
            (true, true, true, false), (true, true, false, true),
        ] {
            let reservation = Arc::new(());
            let aperture = PeerAperture {
                producer: endpoint, consumer: endpoint, dma_usable,
                bar_bus: 1 << 32, offset: 0, consumer_va: 1 << 33, len: 8192,
                reservation: reservation.clone(),
            };
            let mut queue = DmaQuarantine::default();
            let mut producer = MockGpu { done: 1, ..Default::default() };
            let mut consumer = MockGpu { id: 1, scanout: true, canary_matches, ..Default::default() };
            let bridge = OsGpuBridge::<2>::open(
                POOL, if slow { slow_transfer } else { now }, &mut producer, &mut consumer,
                REQUEST, Some(aperture), &mut queue,
            ).unwrap();
            assert_eq!(producer.submitted, u64::from(dma_usable));
            let layout = bridge.layout();
            if verified {
                assert_eq!(layout.transport, BridgeTransport::PathBP2pBar);
                assert_eq!(layout.consumer_mode, ConsumerAccess::CopyToLocalVram);
                assert_eq!(PAGES.with_borrow(Vec::len), 0);
            } else {
                assert_eq!(layout.transport, BridgeTransport::PathAHostRing);
                assert_eq!(layout.consumer_mode, ConsumerAccess::DirectScanout);
                assert_eq!(Arc::strong_count(&reservation), 1);
            }
            bridge.detach(&mut queue);
            queue.drain(&mut producer);
            queue.drain(&mut consumer);
            assert!(queue.is_empty());
            assert_eq!(Arc::strong_count(&reservation), 1);
            assert_eq!((producer.maps, consumer.maps, PAGES.with_borrow(Vec::len)), (0, 0, 0));
        }
    }
}
