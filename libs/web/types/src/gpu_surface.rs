#![forbid(unsafe_code)]

//! Broker-owned presentation leases. One broker observes one GPU fence timeline.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use crate::{ExternalSurfaceId, GpuSurfaceId, GpuTextureFormat};

/// Producer class sharing the unified broker lease protocol across Canvas2D,
/// worker OffscreenCanvas, WebGL, WebGPU, HW video decode, and authorized AI taps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceProducerKind {
    Canvas2d,
    OffscreenCanvas,
    WebGl,
    WebGpu,
    VideoDecode,
    AiFrameTap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfacePlaneLayout {
    Rgba8,
    Bgra8,
    BiplanarNv12,
    BiplanarP010,
    ExternalVideo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NativeHandleKind {
    Iosurface,
    DmabufFd,
    VulkanTicket,
    DxgiHandle,
    MakepadOsHalTicket,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceBacking {
    SharedNative {
        kind: NativeHandleKind,
        handle: u64,
        format: GpuTextureFormat,
        layout: SurfacePlaneLayout,
        flip_y: bool,
    },
    CpuShm {
        shm_id: u64,
        byte_len: usize,
        layout: SurfacePlaneLayout,
        flip_y: bool,
    },
    CpuInline {
        pixels: Arc<Vec<u8>>,
        layout: SurfacePlaneLayout,
        flip_y: bool,
    },
}

/// Opaque GPU completion fence token issued by the GPU/HAL queue (monotonically increasing per queue).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GpuFenceToken(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceSlotId {
    pub surface_id: GpuSurfaceId,
    /// Bumped on every resize/recreate; prevents ABA collisions with old-ring slots.
    pub surface_incarnation: u64,
    pub slot_index: u16,
}

/// Complete wire-safe lease identity bound to process, context, surface incarnation, slot, frame, and backing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceLeaseToken {
    pub context_id: u64,
    pub process_incarnation: u64,
    pub slot: SurfaceSlotId,
    pub frame_seq: u64,
    pub backing_alloc: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RetireReason {
    CompositorReleased,
    SupersededBeforePresent,
    ProducerAborted,
    SurfaceResized,
    SurfaceDestroyed,
    ProcessDied,
    ContextDestroyed,
    DeviceLost,
}

/// The exact 6 states of a broker-owned GPU surface slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceSlotState {
    /// 1. Idle, GPU work complete; safe to acquire for producer or destroy.
    Free,
    /// 2. Exclusively leased to producer for writing; compositor cannot sample.
    ProducerOwned {
        frame_seq: u64,
        producer_process: u64,
    },
    /// 3. Producer committed GPU commands; waiting for `producer_fence` before compositor may sample.
    Submitted {
        frame_seq: u64,
        producer_process: u64,
        producer_fence: GpuFenceToken,
    },
    /// 4. Producer GPU work complete; available in surface mailbox for compositor / read-only tap.
    Ready {
        frame_seq: u64,
    },
    /// 5. Actively sampled by compositor and/or authorized read-only AI frame taps (`readers >= 1`).
    CompositorOwned {
        frame_seq: u64,
        readers: u32,
        last_read_fence: Option<GpuFenceToken>,
    },
    /// 6. Waiting for `pending_fence` (or `DeviceLost`) before returning to `Free` or destroying backing.
    Retiring {
        frame_seq: u64,
        pending_fence: Option<GpuFenceToken>,
        destroy_on_free: bool,
        reason: RetireReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseError {
    UnknownSurface(GpuSurfaceId),
    StaleIncarnation { expected: u64, actual: u64 },
    UnknownSlot(SurfaceSlotId),
    ProcessRevoked(u64),
    ContextRevoked(u64),
    ContextMismatch { expected: u64, actual: u64 },
    InvalidSlotSpec,
    UnauthorizedProcess { expected: u64, actual: u64 },
    FrameSeqMismatch { expected: u64, actual: u64 },
    BackingMismatch { expected: u64, actual: u64 },
    IllegalTransition { state: &'static str, op: &'static str },
    /// All slots are genuinely busy (`ProducerOwned` / `Submitted` / `CompositorOwned` / `Retiring`).
    /// Producer MUST apply backpressure or skip frame — NEVER overwrite an occupied slot!
    Backpressure,
    NoReadyFrame,
    DeviceLost,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceSlotSpec {
    pub backing_alloc: u64,
    pub vram_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub layout: SurfacePlaneLayout,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceBrokerStats {
    pub live_surfaces: usize,
    pub live_allocations: usize,
    pub live_vram_bytes: u64,
    pub retiring_allocations: usize,
    pub backpressure_events: u64,
    pub coalesced_frames: u64,
    pub sigkill_revocations: u64,
}

/// Trusted host operations. IPC adapters must authenticate producer identity before
/// forwarding writes. Only the compositor and host-authorized taps may take reads.
pub trait GpuSurfaceBroker: Send + Sync {
    fn create_surface(
        &self,
        context_id: u64,
        process_incarnation: u64,
        producer: SurfaceProducerKind,
        slots: Vec<SurfaceSlotSpec>,
    ) -> Result<(GpuSurfaceId, u64), LeaseError>; // (surface_id, surface_incarnation)

    fn resize_surface(
        &self,
        surface_id: GpuSurfaceId,
        process_incarnation: u64,
        new_slots: Vec<SurfaceSlotSpec>,
    ) -> Result<(u64, Vec<u64>), LeaseError>; // (new_incarnation, immediately_reclaimable_allocs)

    fn destroy_surface(&self, surface_id: GpuSurfaceId, process_incarnation: u64) -> Result<Vec<u64>, LeaseError>;

    fn acquire_for_producer(
        &self,
        surface_id: GpuSurfaceId,
        process_incarnation: u64,
    ) -> Result<SurfaceLeaseToken, LeaseError>;

    fn submit_frame(
        &self,
        token: SurfaceLeaseToken,
        producer_fence: GpuFenceToken,
    ) -> Result<Vec<u64>, LeaseError>;

    fn abort_producer_slot(&self, token: SurfaceLeaseToken) -> Result<Vec<u64>, LeaseError>;

    fn acquire_for_compositor(&self, surface_id: GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError>;
    fn acquire_readonly_tap(&self, surface_id: GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError>;
    /// Share a particular presented frame without consuming a newer Ready frame.
    fn acquire_presented_tap(&self, presented: SurfaceLeaseToken) -> Result<SurfaceLeaseToken, LeaseError>;
    fn record_read_fence(&self, slot: SurfaceSlotId, fence: GpuFenceToken) -> Result<(), LeaseError>;
    fn release_reader(&self, slot: SurfaceSlotId, read_fence: Option<GpuFenceToken>) -> Result<Vec<u64>, LeaseError>;

    fn on_fence_complete(&self, completed_fence: GpuFenceToken) -> Vec<u64>;
    fn revoke_process(&self, process_incarnation: u64) -> Vec<u64>;
    fn revoke_context(&self, context_id: u64) -> Vec<u64>;
    fn on_device_lost(&self) -> Vec<u64>;
    fn stats(&self) -> SurfaceBrokerStats;
    fn live_allocations_for_context(&self, context_id: u64) -> usize;
}

use SurfaceSlotState::*;

impl SurfaceSlotState {
    fn illegal(self, op: &'static str) -> LeaseError {
        let state = match self {
            Free => "Free",
            ProducerOwned { .. } => "ProducerOwned",
            Submitted { .. } => "Submitted",
            Ready { .. } => "Ready",
            CompositorOwned { .. } => "CompositorOwned",
            Retiring { .. } => "Retiring",
        };
        LeaseError::IllegalTransition { state, op }
    }
}

struct Slot {
    spec: SurfaceSlotSpec,
    state: SurfaceSlotState,
    // If a tap got to a Ready frame first, the compositor can still present it once.
    tap_only: bool,
}

type SlotKey = (u64, u16);

impl SurfaceSlotId {
    fn key(self) -> SlotKey { (self.surface_incarnation, self.slot_index) }
}

struct Surface {
    context: u64,
    process: u64,
    producer: SurfaceProducerKind,
    incarnation: u64,
    next_frame: u64,
    newest_ready: u64,
    destroyed: Option<RetireReason>,
    slots: BTreeMap<SlotKey, Slot>,
}

impl Surface {
    fn add_ring(&mut self, slots: Vec<SurfaceSlotSpec>) {
        for (i, spec) in slots.into_iter().enumerate() {
            self.slots.insert((self.incarnation, i as u16), Slot { spec, state: Free, tap_only: false });
        }
    }

    fn ring(&self) -> impl DoubleEndedIterator<Item = (&SlotKey, &Slot)> {
        self.slots.range((self.incarnation, 0)..=(self.incarnation, u16::MAX))
    }

    fn token(&self, surface_id: GpuSurfaceId, key: SlotKey, frame_seq: u64) -> SurfaceLeaseToken {
        SurfaceLeaseToken {
            context_id: self.context,
            process_incarnation: self.process,
            slot: SurfaceSlotId { surface_id, surface_incarnation: key.0, slot_index: key.1 },
            frame_seq,
            backing_alloc: self.slots[&key].spec.backing_alloc,
        }
    }

    fn slot(&mut self, id: SurfaceSlotId) -> Result<&mut Slot, LeaseError> {
        self.slots.get_mut(&id.key()).ok_or_else(|| {
            if id.surface_incarnation != self.incarnation {
                LeaseError::StaleIncarnation { expected: self.incarnation, actual: id.surface_incarnation }
            } else {
                LeaseError::UnknownSlot(id)
            }
        })
    }

    fn retire(&mut self, key: SlotKey, frame_seq: u64, fence: Option<GpuFenceToken>, reason: RetireReason) {
        let reason = self.destroyed.unwrap_or_else(|| {
            if key.0 == self.incarnation { reason } else { RetireReason::SurfaceResized }
        });
        let destroy_on_free = self.destroyed.is_some() || key.0 != self.incarnation;
        let slot = self.slots.get_mut(&key).unwrap();
        slot.state = Retiring { frame_seq, pending_fence: fence, destroy_on_free, reason };
        if fence.is_none() && !destroy_on_free { slot.state = Free; }
    }

    // Completion may arrive out of acquisition order. Never republish an older frame.
    fn ready(&mut self, key: SlotKey, frame_seq: u64) -> bool {
        if frame_seq < self.newest_ready {
            self.retire(key, frame_seq, None, RetireReason::SupersededBeforePresent);
            return true;
        }
        let older = self.ring().find_map(|(&k, slot)| match slot.state {
            Ready { frame_seq: old } => Some((k, old)),
            _ => None,
        });
        if let Some((old_key, old)) = older {
            self.retire(old_key, old, None, RetireReason::SupersededBeforePresent);
        }
        self.newest_ready = frame_seq;
        self.slots.get_mut(&key).unwrap().state = Ready { frame_seq };
        older.is_some()
    }
}

/// Pure transition machine. Only completed destructions emit backing allocation IDs.
/// Resize can leave several old rings alive, keyed by their original incarnation.
#[derive(Default)]
pub struct SurfaceBrokerCore {
    next_surface: u64,
    surfaces: BTreeMap<u64, Surface>,
    allocations: HashSet<u64>,
    revoked_processes: HashSet<u64>,
    revoked_contexts: HashSet<u64>,
    pending: BTreeMap<GpuFenceToken, Vec<SurfaceSlotId>>,
    completed: u64,
    lost: bool,
    counters: SurfaceBrokerStats,
}

impl SurfaceBrokerCore {
    pub fn new() -> Self { Self::default() }

    pub fn stats(&self) -> SurfaceBrokerStats {
        let mut stats = self.counters;
        stats.live_allocations = self.allocations.len();
        for surface in self.surfaces.values() {
            stats.live_surfaces += usize::from(surface.destroyed.is_none());
            for slot in surface.slots.values() {
                stats.live_vram_bytes = stats.live_vram_bytes.saturating_add(slot.spec.vram_bytes);
                stats.retiring_allocations += usize::from(matches!(slot.state, Retiring { .. }));
            }
        }
        stats
    }

    pub fn live_allocations_for_context(&self, context_id: u64) -> usize {
        self.surfaces.values().filter(|s| s.context == context_id).map(|s| s.slots.len()).sum()
    }

    pub fn state(&self, id: SurfaceSlotId) -> Option<SurfaceSlotState> {
        Some(self.surfaces.get(&id.surface_id.0)?.slots.get(&id.key())?.state)
    }

    pub fn producer_kind(&self, id: GpuSurfaceId) -> Option<SurfaceProducerKind> {
        self.surfaces.get(&id.0).map(|s| s.producer)
    }

    fn surface(&mut self, id: GpuSurfaceId) -> Result<&mut Surface, LeaseError> {
        if self.lost { return Err(LeaseError::DeviceLost); }
        self.surfaces.get_mut(&id.0).ok_or(LeaseError::UnknownSurface(id))
    }

    fn owned(&mut self, id: GpuSurfaceId, process: u64) -> Result<&mut Surface, LeaseError> {
        if self.revoked_processes.contains(&process) { return Err(LeaseError::ProcessRevoked(process)); }
        let s = self.surface(id)?;
        if s.process != process {
            return Err(LeaseError::UnauthorizedProcess { expected: s.process, actual: process });
        }
        if s.destroyed.is_some() { return Err(LeaseError::UnknownSurface(id)); }
        Ok(s)
    }

    fn register_allocations(&mut self, specs: &[SurfaceSlotSpec]) -> Result<(), LeaseError> {
        if specs.is_empty() || specs.len() > u16::MAX as usize + 1 { return Err(LeaseError::InvalidSlotSpec); }
        for (index, spec) in specs.iter().enumerate() {
            if spec.width == 0 || spec.height == 0 || spec.backing_alloc == 0 || !self.allocations.insert(spec.backing_alloc) {
                for prior in &specs[..index] { self.allocations.remove(&prior.backing_alloc); }
                return Err(LeaseError::InvalidSlotSpec);
            }
        }
        Ok(())
    }

    pub fn create_surface(&mut self, context: u64, process: u64, producer: SurfaceProducerKind,
        slots: Vec<SurfaceSlotSpec>) -> Result<(GpuSurfaceId, u64), LeaseError> {
        if self.lost { return Err(LeaseError::DeviceLost); }
        if self.revoked_processes.contains(&process) { return Err(LeaseError::ProcessRevoked(process)); }
        if self.revoked_contexts.contains(&context) { return Err(LeaseError::ContextRevoked(context)); }
        if context == 0 || process == 0 { return Err(LeaseError::InvalidSlotSpec); }
        let id = self.next_surface.checked_add(1).ok_or(LeaseError::Backpressure)?;
        self.register_allocations(&slots)?;
        self.next_surface = id;
        let mut surface = Surface {
            context, process, producer, incarnation: 1, next_frame: 0, newest_ready: 0,
            destroyed: None, slots: BTreeMap::new(),
        };
        surface.add_ring(slots);
        self.surfaces.insert(id, surface);
        Ok((GpuSurfaceId(id), 1))
    }

    pub fn resize_surface(&mut self, id: GpuSurfaceId, process: u64, slots: Vec<SurfaceSlotSpec>)
        -> Result<(u64, Vec<u64>), LeaseError> {
        let incarnation = self.owned(id, process)?.incarnation.checked_add(1).ok_or(LeaseError::Backpressure)?;
        self.register_allocations(&slots)?;
        let s = self.surfaces.get_mut(&id.0).unwrap();
        s.incarnation = incarnation;
        let mut freed = Vec::new();
        self.retire_ring(id, RetireReason::SurfaceResized, &mut freed);
        self.surfaces.get_mut(&id.0).unwrap().add_ring(slots);
        Ok((incarnation, freed))
    }

    pub fn destroy_surface(&mut self, id: GpuSurfaceId, process: u64) -> Result<Vec<u64>, LeaseError> {
        self.owned(id, process)?;
        let mut freed = Vec::new();
        self.retire_ring(id, RetireReason::SurfaceDestroyed, &mut freed);
        Ok(freed)
    }

    pub fn acquire_for_producer(&mut self, id: GpuSurfaceId, process: u64) -> Result<SurfaceLeaseToken, LeaseError> {
        if let Some(token) = self.try_acquire_for_producer(id, process)? { return Ok(token); }
        self.counters.backpressure_events += 1;
        Err(LeaseError::Backpressure)
    }

    fn try_acquire_for_producer(&mut self, id: GpuSurfaceId, process: u64) -> Result<Option<SurfaceLeaseToken>, LeaseError> {
        let s = self.owned(id, process)?;
        let seq = s.next_frame.checked_add(1).ok_or(LeaseError::Backpressure)?;
        let candidate = s.ring().find(|(_, slot)| slot.state == Free)
            .or_else(|| s.ring().find(|(_, slot)| matches!(slot.state, Ready { .. })))
            .map(|(&key, slot)| (key, slot.state));
        let Some((key, state)) = candidate else { return Ok(None) };
        if let Ready { frame_seq } = state {
            s.retire(key, frame_seq, None, RetireReason::SupersededBeforePresent);
        }
        s.next_frame = seq;
        s.slots.get_mut(&key).unwrap().state = ProducerOwned { frame_seq: seq, producer_process: process };
        let token = s.token(id, key, seq);
        self.counters.coalesced_frames += u64::from(matches!(state, Ready { .. }));
        Ok(Some(token))
    }

    fn writer(&mut self, token: SurfaceLeaseToken, op: &'static str) -> Result<&mut Surface, LeaseError> {
        let s = self.owned(token.slot.surface_id, token.process_incarnation)?;
        if s.context != token.context_id {
            return Err(LeaseError::ContextMismatch { expected: s.context, actual: token.context_id });
        }
        let slot = s.slot(token.slot)?;
        if slot.spec.backing_alloc != token.backing_alloc {
            return Err(LeaseError::BackingMismatch { expected: slot.spec.backing_alloc, actual: token.backing_alloc });
        }
        let ProducerOwned { frame_seq, .. } = slot.state else { return Err(slot.state.illegal(op)) };
        if token.frame_seq != frame_seq {
            return Err(LeaseError::FrameSeqMismatch { expected: frame_seq, actual: token.frame_seq });
        }
        Ok(s)
    }

    pub fn submit_frame(&mut self, token: SurfaceLeaseToken, fence: GpuFenceToken) -> Result<Vec<u64>, LeaseError> {
        let pending = fence.0 > self.completed;
        let s = self.writer(token, "submit_frame")?;
        let key = token.slot.key();
        s.slot(token.slot)?.state = Submitted {
            frame_seq: token.frame_seq, producer_process: token.process_incarnation, producer_fence: fence,
        };
        if s.incarnation != token.slot.surface_incarnation {
            s.retire(key, token.frame_seq, pending.then_some(fence), RetireReason::SurfaceResized);
            if !pending { return Ok(self.reclaim(token.slot)); }
        } else if !pending {
            self.counters.coalesced_frames += u64::from(s.ready(key, token.frame_seq));
        }
        if pending { self.pending.entry(fence).or_default().push(token.slot); }
        Ok(Vec::new())
    }

    pub fn abort_producer_slot(&mut self, token: SurfaceLeaseToken) -> Result<Vec<u64>, LeaseError> {
        let s = self.writer(token, "abort_producer_slot")?;
        s.retire(token.slot.key(), token.frame_seq, None, RetireReason::ProducerAborted);
        Ok(self.reclaim(token.slot))
    }

    pub fn acquire_for_compositor(&mut self, id: GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError> {
        self.read(id, false, None)
    }

    pub fn acquire_readonly_tap(&mut self, id: GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError> {
        self.read(id, true, None)
    }

    fn read(&mut self, id: GpuSurfaceId, tap: bool, presented: Option<SurfaceLeaseToken>) -> Result<SurfaceLeaseToken, LeaseError> {
        let s = self.surface(id)?;
        if s.destroyed.is_some() { return Err(LeaseError::UnknownSurface(id)); }
        let (key, frame_seq) = s.ring().find_map(|(&key, slot)| match slot.state {
            Ready { frame_seq } if presented.is_none() => Some((key, frame_seq)),
            CompositorOwned { frame_seq, .. } if (tap || slot.tap_only)
                && presented.map_or(frame_seq == s.newest_ready, |t| s.token(id, key, frame_seq) == t) => Some((key, frame_seq)),
            _ => None,
        }).ok_or(LeaseError::NoReadyFrame)?;
        let slot = s.slots.get_mut(&key).unwrap();
        if let CompositorOwned { readers, .. } = &mut slot.state {
            *readers = readers.checked_add(1).ok_or(LeaseError::Backpressure)?;
            slot.tap_only &= tap;
        } else {
            slot.state = CompositorOwned { frame_seq, readers: 1, last_read_fence: None };
            slot.tap_only = tap;
        }
        Ok(s.token(id, key, frame_seq))
    }

    pub fn record_read_fence(&mut self, id: SurfaceSlotId, fence: GpuFenceToken) -> Result<(), LeaseError> {
        let slot = self.surface(id.surface_id)?.slot(id)?;
        let CompositorOwned { last_read_fence, .. } = &mut slot.state else {
            return Err(slot.state.illegal("record_read_fence"));
        };
        *last_read_fence = (*last_read_fence).max(Some(fence));
        Ok(())
    }

    pub fn release_reader(&mut self, id: SurfaceSlotId, fence: Option<GpuFenceToken>) -> Result<Vec<u64>, LeaseError> {
        let completed = self.completed;
        let s = self.surface(id.surface_id)?;
        let slot = s.slot(id)?;
        let CompositorOwned { frame_seq, readers, last_read_fence } = slot.state else {
            return Err(slot.state.illegal("release_reader"));
        };
        let last = last_read_fence.max(fence);
        if readers > 1 {
            slot.state = CompositorOwned { frame_seq, readers: readers - 1, last_read_fence: last };
            return Ok(Vec::new());
        }
        let pending = last.filter(|f| f.0 > completed);
        s.retire(id.key(), frame_seq, pending, RetireReason::CompositorReleased);
        if let Some(f) = pending { self.pending.entry(f).or_default().push(id); }
        Ok(self.reclaim(id))
    }

    // Only actual destructions reach the backing owner. A reusable Free slot keeps its allocation.
    fn reclaim(&mut self, id: SurfaceSlotId) -> Vec<u64> {
        let s = self.surfaces.get_mut(&id.surface_id.0).unwrap();
        let state = s.slots[&id.key()].state;
        if !matches!(state, Retiring { destroy_on_free: true, pending_fence: None, .. }) {
            return Vec::new();
        }
        let alloc = s.slots.remove(&id.key()).unwrap().spec.backing_alloc;
        self.allocations.remove(&alloc);
        if s.slots.is_empty() { self.surfaces.remove(&id.surface_id.0); }
        vec![alloc]
    }

    pub fn on_fence_complete(&mut self, completed: GpuFenceToken) -> Vec<u64> {
        self.completed = self.completed.max(completed.0);
        let mut freed = Vec::new();
        while self.pending.first_key_value().is_some_and(|(f, _)| *f <= completed) {
            let (_, slots) = self.pending.pop_first().unwrap();
            for id in slots {
                let s = self.surfaces.get_mut(&id.surface_id.0).unwrap();
                let slot = s.slots.get_mut(&id.key()).unwrap();
                match slot.state {
                    Submitted { frame_seq, .. } => {
                        self.counters.coalesced_frames += u64::from(s.ready(id.key(), frame_seq));
                    }
                    Retiring { destroy_on_free: false, .. } => slot.state = Free,
                    Retiring { ref mut pending_fence, .. } => {
                        *pending_fence = None;
                        freed.extend(self.reclaim(id));
                    }
                    _ => unreachable!("only submitted or retiring slots own a pending fence"),
                }
            }
        }
        freed
    }

    fn retire_ring(&mut self, id: GpuSurfaceId, reason: RetireReason, freed: &mut Vec<u64>) {
        let s = self.surfaces.get_mut(&id.0).unwrap();
        let resize = reason == RetireReason::SurfaceResized;
        if !resize { s.destroyed = Some(reason); }
        s.slots.retain(|_, slot| {
            match slot.state {
                ProducerOwned { .. } if resize => return true,
                Submitted { frame_seq, producer_fence, .. } => {
                    slot.state = Retiring { frame_seq, pending_fence: Some(producer_fence), destroy_on_free: true, reason };
                    return true;
                }
                CompositorOwned { .. } => return true,
                Retiring { frame_seq, pending_fence, .. } => {
                    slot.state = Retiring { frame_seq, pending_fence, destroy_on_free: true, reason };
                    return true;
                }
                Free | Ready { .. } | ProducerOwned { .. } => {}
            }
            let alloc = slot.spec.backing_alloc;
            self.allocations.remove(&alloc);
            freed.push(alloc);
            false
        });
        if !resize && s.slots.is_empty() { self.surfaces.remove(&id.0); }
    }

    fn revoke(&mut self, reason: RetireReason, matches: impl Fn(&Surface) -> bool) -> Vec<u64> {
        let ids: Vec<_> = self.surfaces.iter().filter(|(_, s)| matches(s)).map(|(&id, _)| GpuSurfaceId(id)).collect();
        let mut freed = Vec::new();
        for id in ids { self.retire_ring(id, reason, &mut freed); }
        freed
    }

    pub fn revoke_process(&mut self, process: u64) -> Vec<u64> {
        if !self.revoked_processes.insert(process) { return Vec::new(); }
        self.counters.sigkill_revocations += 1;
        self.revoke(RetireReason::ProcessDied, |s| s.process == process)
    }

    pub fn revoke_context(&mut self, context: u64) -> Vec<u64> {
        if !self.revoked_contexts.insert(context) { return Vec::new(); }
        self.revoke(RetireReason::ContextDestroyed, |s| s.context == context)
    }

    pub fn on_device_lost(&mut self) -> Vec<u64> {
        self.lost = true;
        self.surfaces.clear();
        self.pending.clear();
        let mut freed: Vec<_> = self.allocations.drain().collect();
        freed.sort_unstable();
        freed
    }
}

/// Synchronized broker for trusted in-process callers. A HAL owner can receive
/// every reclamation, including the last reader's release, outside the state lock.
#[derive(Default)]
pub struct InMemorySurfaceBroker {
    core: Mutex<SurfaceBrokerCore>,
    reclaim: Option<Box<dyn Fn(&[u64]) + Send + Sync>>,
}

impl InMemorySurfaceBroker {
    pub fn new() -> Self { Self::default() }

    pub fn with_reclaimer(reclaim: impl Fn(&[u64]) + Send + Sync + 'static) -> Self {
        Self { reclaim: Some(Box::new(reclaim)), ..Self::default() }
    }

    fn lock(&self) -> MutexGuard<'_, SurfaceBrokerCore> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reclaim(&self, allocations: &[u64]) {
        if allocations.is_empty() { return; }
        if let Some(reclaim) = &self.reclaim { reclaim(allocations); }
    }

    /// Try existing slots before spending a reserved presentation credit. An
    /// empty result is a request to allocate, not producer backpressure.
    pub fn try_acquire_for_producer(&self, id: GpuSurfaceId, process: u64) -> Result<Option<SurfaceLeaseToken>, LeaseError> {
        self.lock().try_acquire_for_producer(id, process)
    }

    /// The allocation happened outside the broker lock. Recheck ownership,
    /// incarnation and geometry before making the next slot visible.
    pub fn add_slot(&self, slot: SurfaceSlotId, process: u64, spec: SurfaceSlotSpec) -> Result<(), LeaseError> {
        let mut core = self.lock();
        let surface = core.owned(slot.surface_id, process)?;
        if surface.incarnation != slot.surface_incarnation {
            return Err(LeaseError::StaleIncarnation { expected: surface.incarnation, actual: slot.surface_incarnation });
        }
        let Some((&(_, last), previous)) = surface.ring().next_back() else { return Err(LeaseError::InvalidSlotSpec) };
        let mut expected = previous.spec.clone();
        expected.backing_alloc = spec.backing_alloc;
        if last.checked_add(1) != Some(slot.slot_index) || spec != expected { return Err(LeaseError::InvalidSlotSpec); }
        core.register_allocations(std::slice::from_ref(&spec))?;
        let surface = core.surfaces.get_mut(&slot.surface_id.0).unwrap();
        surface.slots.insert(slot.key(), Slot { spec, state: Free, tap_only: false });
        Ok(())
    }

    pub fn state(&self, id: SurfaceSlotId) -> Option<SurfaceSlotState> { self.lock().state(id) }
    pub fn producer_kind(&self, id: GpuSurfaceId) -> Option<SurfaceProducerKind> { self.lock().producer_kind(id) }
}

impl GpuSurfaceBroker for InMemorySurfaceBroker {
    fn create_surface(&self, context: u64, process: u64, producer: SurfaceProducerKind,
        slots: Vec<SurfaceSlotSpec>) -> Result<(GpuSurfaceId, u64), LeaseError> {
        self.lock().create_surface(context, process, producer, slots)
    }

    fn resize_surface(&self, id: GpuSurfaceId, process: u64, slots: Vec<SurfaceSlotSpec>)
        -> Result<(u64, Vec<u64>), LeaseError> {
        let result = self.lock().resize_surface(id, process, slots)?;
        self.reclaim(&result.1);
        Ok(result)
    }

    fn destroy_surface(&self, id: GpuSurfaceId, process: u64) -> Result<Vec<u64>, LeaseError> {
        let freed = self.lock().destroy_surface(id, process)?;
        self.reclaim(&freed);
        Ok(freed)
    }

    fn acquire_for_producer(&self, id: GpuSurfaceId, process: u64) -> Result<SurfaceLeaseToken, LeaseError> {
        self.lock().acquire_for_producer(id, process)
    }

    fn submit_frame(&self, token: SurfaceLeaseToken, fence: GpuFenceToken) -> Result<Vec<u64>, LeaseError> {
        let freed = self.lock().submit_frame(token, fence)?;
        self.reclaim(&freed);
        Ok(freed)
    }

    fn abort_producer_slot(&self, token: SurfaceLeaseToken) -> Result<Vec<u64>, LeaseError> {
        let freed = self.lock().abort_producer_slot(token)?;
        self.reclaim(&freed);
        Ok(freed)
    }

    fn acquire_for_compositor(&self, id: GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError> {
        self.lock().acquire_for_compositor(id)
    }

    fn acquire_readonly_tap(&self, id: GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError> {
        self.lock().acquire_readonly_tap(id)
    }

    fn acquire_presented_tap(&self, presented: SurfaceLeaseToken) -> Result<SurfaceLeaseToken, LeaseError> {
        self.lock().read(presented.slot.surface_id, true, Some(presented))
    }

    fn record_read_fence(&self, id: SurfaceSlotId, fence: GpuFenceToken) -> Result<(), LeaseError> {
        self.lock().record_read_fence(id, fence)
    }

    fn release_reader(&self, id: SurfaceSlotId, fence: Option<GpuFenceToken>) -> Result<Vec<u64>, LeaseError> {
        let freed = self.lock().release_reader(id, fence)?;
        self.reclaim(&freed);
        Ok(freed)
    }

    fn on_fence_complete(&self, fence: GpuFenceToken) -> Vec<u64> {
        let freed = self.lock().on_fence_complete(fence);
        self.reclaim(&freed);
        freed
    }

    fn revoke_process(&self, process: u64) -> Vec<u64> {
        let freed = self.lock().revoke_process(process);
        self.reclaim(&freed);
        freed
    }

    fn revoke_context(&self, context: u64) -> Vec<u64> {
        let freed = self.lock().revoke_context(context);
        self.reclaim(&freed);
        freed
    }

    fn on_device_lost(&self) -> Vec<u64> {
        let freed = self.lock().on_device_lost();
        self.reclaim(&freed);
        freed
    }

    fn stats(&self) -> SurfaceBrokerStats { self.lock().stats() }
    fn live_allocations_for_context(&self, context: u64) -> usize { self.lock().live_allocations_for_context(context) }
}

// ---- host surface registry ----

/// What a site does with a host surface it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceOp {
    /// Places it in a scene.
    Present,
    /// Samples it into a canvas or a texture of its own (`drawImage`, `texImage2D`).
    Sample,
    /// Reads its pixels back to script (`getImageData`, an export).
    Readback,
}

/// The uses a grant covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceOps {
    pub present: bool,
    pub sample: bool,
    pub readback: bool,
}

impl SurfaceOps {
    pub fn allows(self, op: SurfaceOp) -> bool {
        match op {
            SurfaceOp::Present => self.present,
            SurfaceOp::Sample => self.sample,
            SurfaceOp::Readback => self.readback,
        }
    }
}

/// What the host recorded when it let a site use one of its surfaces. The site holds the
/// surface's id and nothing of this, so none of it is taken on a site's word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceGrant {
    /// The site process the grant is for.
    pub process_incarnation: u64,
    pub browser_context: u64,
    pub placement_id: u64,
    pub doc_incarnation: u64,
    /// The origin whose script may use the surface.
    pub origin: String,
    pub ops: SurfaceOps,
    /// Bumped when the surface behind the id is made anew.
    pub surface_incarnation: u64,
    /// The frame or content revision the grant stands at.
    pub resource_gen: u64,
    /// The frame a use reads. `None` while there is none: before a first frame, after a
    /// release or a revocation.
    pub lease: Option<SurfaceLeaseToken>,
}

/// One use of a host surface as it reaches the host: the sender as its channel
/// authenticated it, and what its message names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceAccess<'a> {
    pub process_incarnation: u64,
    pub browser_context: u64,
    pub placement_id: u64,
    pub doc_incarnation: u64,
    pub origin: &'a str,
    pub op: SurfaceOp,
    pub surface_incarnation: u64,
    pub resource_gen: u64,
}

/// Which check refused a use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceDenied {
    /// The id names no grant: never issued, or revoked.
    UnknownSurface,
    Process,
    BrowserContext,
    Placement,
    Origin,
    Op,
    SurfaceIncarnation,
    ResourceGen,
    NoLiveLease,
}

impl SurfaceGrant {
    /// Checks a use against every fact of the grant: process, browser context, placement and
    /// document, origin and operation, surface incarnation, revision, and a live lease. The
    /// lease that comes back is the one frame the use may read.
    pub fn verify(&self, access: &SurfaceAccess<'_>) -> Result<SurfaceLeaseToken, SurfaceDenied> {
        if access.process_incarnation != self.process_incarnation { return Err(SurfaceDenied::Process); }
        if access.browser_context != self.browser_context { return Err(SurfaceDenied::BrowserContext); }
        if (access.placement_id, access.doc_incarnation) != (self.placement_id, self.doc_incarnation) {
            return Err(SurfaceDenied::Placement);
        }
        // An opaque origin is granted nothing, whatever a grant says.
        if access.origin.is_empty() || access.origin == "null" || access.origin != self.origin {
            return Err(SurfaceDenied::Origin);
        }
        if !self.ops.allows(access.op) { return Err(SurfaceDenied::Op); }
        if access.surface_incarnation != self.surface_incarnation { return Err(SurfaceDenied::SurfaceIncarnation); }
        if access.resource_gen != self.resource_gen { return Err(SurfaceDenied::ResourceGen); }
        self.lease.ok_or(SurfaceDenied::NoLiveLease)
    }
}

/// The host's table of the surfaces sites may name. It lives in the host alone; a site's
/// reference is resolved here on every use and never carries a native handle.
pub trait GpuSurfaceRegistry: Send + Sync {
    /// Records `grant` under `surface`, in place of an earlier one.
    fn grant(&self, surface: ExternalSurfaceId, grant: SurfaceGrant);
    /// Moves a grant to a new frame or content revision and its lease. A revision never goes
    /// back: an older one is refused as `ResourceGen`.
    fn publish(&self, surface: ExternalSurfaceId, resource_gen: u64, lease: Option<SurfaceLeaseToken>) -> Result<(), SurfaceDenied>;
    /// Resolves one use by [`SurfaceGrant::verify`].
    fn resolve(&self, surface: ExternalSurfaceId, access: &SurfaceAccess<'_>) -> Result<SurfaceLeaseToken, SurfaceDenied>;
    fn revoke(&self, surface: ExternalSurfaceId);
    /// Drops every grant of a process at once, as when it dies. Reads already on the GPU keep
    /// their slots through the broker until their fences complete.
    fn revoke_process(&self, process_incarnation: u64);
    /// Drops the grants of a document that went away.
    fn revoke_document(&self, placement_id: u64, doc_incarnation: u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_resolves_only_the_use_it_was_issued_for() {
        let lease = SurfaceLeaseToken {
            context_id: 9, process_incarnation: 2,
            slot: SurfaceSlotId { surface_id: GpuSurfaceId(4), surface_incarnation: 1, slot_index: 0 }, frame_seq: 12, backing_alloc: 77,
        };
        let grant = SurfaceGrant {
            process_incarnation: 7, browser_context: 1, placement_id: 30, doc_incarnation: 2, origin: "https://a.test".into(),
            ops: SurfaceOps { present: true, sample: true, readback: false }, surface_incarnation: 5, resource_gen: 12, lease: Some(lease),
        };
        let access = SurfaceAccess {
            process_incarnation: 7, browser_context: 1, placement_id: 30, doc_incarnation: 2, origin: "https://a.test",
            op: SurfaceOp::Sample, surface_incarnation: 5, resource_gen: 12,
        };
        assert_eq!(grant.verify(&access), Ok(lease));
        assert_eq!(grant.verify(&SurfaceAccess { op: SurfaceOp::Present, ..access }), Ok(lease));
        use SurfaceDenied::*;
        for (refused, why) in [
            (SurfaceAccess { process_incarnation: 8, ..access }, Process),
            (SurfaceAccess { browser_context: 2, ..access }, BrowserContext),
            (SurfaceAccess { placement_id: 31, ..access }, Placement),
            (SurfaceAccess { doc_incarnation: 3, ..access }, Placement),
            (SurfaceAccess { origin: "https://b.test", ..access }, Origin),
            (SurfaceAccess { op: SurfaceOp::Readback, ..access }, Op),
            (SurfaceAccess { surface_incarnation: 4, ..access }, SurfaceIncarnation),
            (SurfaceAccess { resource_gen: 11, ..access }, ResourceGen),
        ] {
            assert_eq!(grant.verify(&refused), Err(why), "{refused:?}");
        }
        assert_eq!(SurfaceGrant { lease: None, ..grant.clone() }.verify(&access), Err(NoLiveLease), "a released frame");
        let opaque = SurfaceGrant { origin: "null".into(), ..grant };
        assert_eq!(opaque.verify(&SurfaceAccess { origin: "null", ..access }), Err(Origin), "an opaque origin matches nothing");
    }

    fn surface(core: &mut SurfaceBrokerCore, count: u64) -> GpuSurfaceId {
        let slots = (1..=count).map(|backing_alloc| SurfaceSlotSpec {
            backing_alloc, vram_bytes: 64, width: 4, height: 4,
            format: GpuTextureFormat::Bgra8Unorm, layout: SurfacePlaneLayout::Bgra8,
        }).collect();
        core.create_surface(9, 7, SurfaceProducerKind::WebGpu, slots).unwrap().0
    }

    fn assert_illegal_operations(core: &mut SurfaceBrokerCore, token: SurfaceLeaseToken) {
        let slot = token.slot;
        let before = core.state(slot).unwrap();
        if !matches!(before, Free | Ready { .. }) {
            assert_eq!(core.acquire_for_producer(slot.surface_id, 7), Err(LeaseError::Backpressure));
        }
        if !matches!(before, ProducerOwned { .. }) {
            assert!(matches!(core.submit_frame(token, GpuFenceToken(0)), Err(LeaseError::IllegalTransition { .. })));
            assert!(matches!(core.abort_producer_slot(token), Err(LeaseError::IllegalTransition { .. })));
        }
        if !matches!(before, Ready { .. }) {
            assert_eq!(core.acquire_for_compositor(slot.surface_id), Err(LeaseError::NoReadyFrame));
        }
        if !matches!(before, Ready { .. } | CompositorOwned { .. }) {
            assert_eq!(core.acquire_readonly_tap(slot.surface_id), Err(LeaseError::NoReadyFrame));
        }
        if !matches!(before, CompositorOwned { .. }) {
            assert!(matches!(core.record_read_fence(slot, GpuFenceToken(1)), Err(LeaseError::IllegalTransition { .. })));
            assert!(matches!(core.release_reader(slot, None), Err(LeaseError::IllegalTransition { .. })));
        }
        assert_eq!(core.state(slot), Some(before));
    }

    #[test]
    fn gpu_surface_growth_requires_current_owner_geometry_and_fresh_backing() {
        let broker = InMemorySurfaceBroker::new();
        let spec = SurfaceSlotSpec {
            backing_alloc: 1, vram_bytes: 64, width: 4, height: 4,
            format: GpuTextureFormat::Bgra8Unorm, layout: SurfacePlaneLayout::Bgra8,
        };
        let (id, incarnation) = broker.create_surface(9, 7, SurfaceProducerKind::Canvas2d, vec![spec.clone()]).unwrap();
        let slot = SurfaceSlotId { surface_id: id, surface_incarnation: incarnation, slot_index: 1 };
        let next = SurfaceSlotSpec { backing_alloc: 2, ..spec.clone() };
        assert_eq!(broker.add_slot(slot, 7, spec), Err(LeaseError::InvalidSlotSpec));
        assert!(matches!(broker.add_slot(slot, 8, next.clone()), Err(LeaseError::UnauthorizedProcess { .. })));
        assert_eq!(broker.add_slot(slot, 7, SurfaceSlotSpec { width: 8, ..next.clone() }), Err(LeaseError::InvalidSlotSpec));
        assert_eq!(broker.add_slot(SurfaceSlotId { slot_index: 2, ..slot }, 7, next.clone()), Err(LeaseError::InvalidSlotSpec));
        assert_eq!(broker.stats().live_allocations, 1);
        let token = broker.try_acquire_for_producer(id, 7).unwrap().unwrap();
        assert_eq!(broker.try_acquire_for_producer(id, 7), Ok(None));
        assert_eq!(broker.stats().backpressure_events, 0);
        broker.add_slot(slot, 7, next.clone()).unwrap();
        assert_eq!(broker.stats().live_vram_bytes, 128);
        assert_eq!(broker.state(token.slot), Some(ProducerOwned { frame_seq: 1, producer_process: 7 }));
        assert_eq!(broker.state(slot), Some(Free));
        broker.abort_producer_slot(token).unwrap();
        broker.resize_surface(id, 7, vec![SurfaceSlotSpec { backing_alloc: 3, ..next.clone() }]).unwrap();
        assert!(matches!(broker.add_slot(slot, 7, next.clone()), Err(LeaseError::StaleIncarnation { .. })));
        broker.revoke_process(7);
        assert_eq!(broker.add_slot(slot, 7, next), Err(LeaseError::ProcessRevoked(7)));
        assert_eq!(broker.stats().live_allocations, 0);
    }

    #[test]
    fn gpu_surface_6_state_full_lifecycle_and_illegal_transition_matrix() {
        let mut core = SurfaceBrokerCore::new();
        let id = surface(&mut core, 1);
        let mut previous = core.acquire_for_producer(id, 7).unwrap();
        core.abort_producer_slot(previous).unwrap();
        for n in 1..=12 {
            let slot = previous.slot;
            assert_eq!(core.state(slot), Some(Free));
            assert_illegal_operations(&mut core, previous);
            let token = core.acquire_for_producer(id, 7).unwrap();
            assert!(token.frame_seq > previous.frame_seq);
            assert!(matches!(core.state(slot), Some(ProducerOwned { .. })));
            assert_illegal_operations(&mut core, token);
            for invalid in [previous, SurfaceLeaseToken { context_id: 8, ..token },
                SurfaceLeaseToken { process_incarnation: 8, ..token },
                SurfaceLeaseToken { backing_alloc: 2, ..token },
                SurfaceLeaseToken { slot: SurfaceSlotId { surface_incarnation: 2, ..slot }, ..token }] {
                assert!(core.submit_frame(invalid, GpuFenceToken(0)).is_err());
                assert!(core.abort_producer_slot(invalid).is_err());
            }

            let produce = GpuFenceToken(n * 3);
            core.submit_frame(token, produce).unwrap();
            assert!(matches!(core.state(slot), Some(Submitted { .. })));
            assert_illegal_operations(&mut core, token);
            assert!(core.on_fence_complete(produce).is_empty());
            assert_eq!(core.state(slot), Some(Ready { frame_seq: token.frame_seq }));
            assert_illegal_operations(&mut core, token);
            assert_eq!(core.acquire_for_compositor(id).unwrap(), token);
            assert_eq!(core.acquire_readonly_tap(id).unwrap(), token);
            assert!(matches!(core.state(slot), Some(CompositorOwned { readers: 2, .. })));
            assert_illegal_operations(&mut core, token);

            let read = GpuFenceToken(n * 3 + 2);
            core.record_read_fence(slot, read).unwrap();
            core.release_reader(slot, Some(produce)).unwrap();
            assert!(matches!(core.state(slot), Some(CompositorOwned { readers: 1, .. })));
            core.release_reader(slot, None).unwrap();
            assert!(core.on_fence_complete(GpuFenceToken(read.0 - 1)).is_empty());
            assert!(matches!(core.state(slot), Some(Retiring { pending_fence: Some(f), .. }) if f == read));
            assert_illegal_operations(&mut core, token);
            assert!(core.on_fence_complete(read).is_empty());
            assert_eq!(core.state(slot), Some(Free));
            previous = token;
        }
        assert_eq!(core.stats().live_vram_bytes, 64);
    }

    #[test]
    fn sigkill_revocation_retires_submitted_via_gpu_fence_without_stalling_compositor() {
        let mut core = SurfaceBrokerCore::new();
        let id = surface(&mut core, 4);
        let reader = core.acquire_for_producer(id, 7).unwrap();
        core.submit_frame(reader, GpuFenceToken(0)).unwrap();
        assert_eq!(core.acquire_for_compositor(id).unwrap(), reader);
        core.record_read_fence(reader.slot, GpuFenceToken(12)).unwrap();
        let ready = core.acquire_for_producer(id, 7).unwrap();
        core.submit_frame(ready, GpuFenceToken(0)).unwrap();
        let submitted = core.acquire_for_producer(id, 7).unwrap();
        core.submit_frame(submitted, GpuFenceToken(10)).unwrap();
        let writer = core.acquire_for_producer(id, 7).unwrap();
        assert_eq!(core.revoke_process(7), vec![ready.backing_alloc, writer.backing_alloc]);
        assert_eq!(core.stats().sigkill_revocations, 1);
        assert_eq!(core.acquire_for_producer(id, 7), Err(LeaseError::ProcessRevoked(7)));
        assert_eq!(core.submit_frame(writer, GpuFenceToken(0)), Err(LeaseError::ProcessRevoked(7)));
        assert!(core.acquire_readonly_tap(id).is_err());
        assert_eq!(core.stats().live_allocations, 2);
        assert!(core.on_fence_complete(GpuFenceToken(9)).is_empty());
        assert_eq!(core.on_fence_complete(GpuFenceToken(10)), vec![submitted.backing_alloc]);
        assert!(matches!(core.state(reader.slot), Some(CompositorOwned { readers: 1, .. })));
        assert!(core.release_reader(reader.slot, None).unwrap().is_empty());
        assert!(core.on_fence_complete(GpuFenceToken(11)).is_empty());
        assert_eq!(core.on_fence_complete(GpuFenceToken(12)), vec![reader.backing_alloc]);
        let stats = core.stats();
        assert_eq!((stats.live_surfaces, stats.live_allocations, stats.live_vram_bytes), (0, 0, 0));
    }

    #[test]
    fn newest_frame_survives_late_submissions_and_device_loss_reclaims_once() {
        let mut core = SurfaceBrokerCore::new();
        let id = surface(&mut core, 3);
        let old = core.acquire_for_producer(id, 7).unwrap();
        let new = core.acquire_for_producer(id, 7).unwrap();
        core.submit_frame(old, GpuFenceToken(9)).unwrap();
        core.submit_frame(new, GpuFenceToken(4)).unwrap();
        core.on_fence_complete(GpuFenceToken(9));
        assert_eq!(core.stats().coalesced_frames, 1);
        assert_eq!(core.acquire_readonly_tap(id).unwrap(), new);
        assert_eq!(core.acquire_for_compositor(id).unwrap(), new);
        let submitted = core.acquire_for_producer(id, 7).unwrap();
        core.submit_frame(submitted, GpuFenceToken(10)).unwrap();
        assert_eq!(core.revoke_context(9).len(), 1);
        assert_eq!(core.live_allocations_for_context(9), 2);
        assert_eq!(core.on_device_lost(), vec![1, 2]);
        assert!(core.on_fence_complete(GpuFenceToken(10)).is_empty());
        assert!(core.on_device_lost().is_empty());
        assert_eq!(core.stats().live_vram_bytes, 0);
        assert_eq!(core.release_reader(new.slot, None), Err(LeaseError::DeviceLost));
    }
}
