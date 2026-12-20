//! Worker-owned resource table. Each stream has one submission authority.
//! Only the adapter may attest quiescence. Never retire on a cancellation
//! request, untrusted device stamp or timeout alone.
use crate::{AccelError, AccelResult, AccessMode, AllocationInfo, BufferHandle, CacheOp,
    CancelToken, CoherencyMode, DeviceId, MappingHandle, StreamId, SubmitOutcome, TensorView};
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc};
use core::{any::Any, mem};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FenceHandle {
    stream: StreamId,
    sequence: u64,
}

impl FenceHandle {
    pub fn stream(self) -> StreamId { self.stream }
    pub fn sequence(self) -> u64 { self.sequence }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FenceState {
    Pending,
    Completed,
    Failed(AccelError),
    Cancelled,
}

struct Allocation<B, M> {
    handle: BufferHandle,
    backing: B,
    mappings: BTreeMap<u64, M>,
    pins: Arc<()>,
    readers: usize,
    writing: bool,
}

impl<B, M> Allocation<B, M> {
    fn idle(&self) -> AccelResult<()> {
        if self.readers == 0 && !self.writing { Ok(()) } else { Err(AccelError::WouldBlock) }
    }
}

/// One owned reference to every binding and any plan, weights or other
/// worker-local objects required to complete the request.
pub struct SubmissionGuard {
    views: Arc<[TensorView]>,
    _retained: Box<dyn Any>,
}

impl SubmissionGuard {
    pub fn new(views: impl Into<Arc<[TensorView]>>, retained: impl Any) -> Self {
        Self { views: views.into(), _retained: Box::new(retained) }
    }
}

enum Retirement {
    Pending(SubmissionGuard),
    Retired(FenceState),
}

/// B owns isolated backing storage, M owns the native mapping. One slot per
/// allocation, even for multiple address spaces. The adapter must keep pages
/// within this context until its translations have been invalidated.
pub struct ResourcePool<B, M> {
    stream: StreamId,
    generation: u64,
    sequence: u64,
    buffers: BTreeMap<u64, Allocation<B, M>>,
    fences: BTreeMap<u64, Retirement>,
}

impl<B, M> ResourcePool<B, M> {
    pub fn new(device: DeviceId, context: u64, timeline: u64) -> AccelResult<Self> {
        Ok(Self {
            stream: StreamId::new(device, context, timeline)?, generation: 0, sequence: 0,
            buffers: BTreeMap::new(), fences: BTreeMap::new(),
        })
    }

    pub fn stream(&self) -> StreamId { self.stream }

    pub(crate) fn issue(&mut self) -> AccelResult<u64> {
        self.generation = self.generation.checked_add(1).ok_or(AccelError::Overflow)?;
        Ok(self.generation)
    }

    pub fn register(&mut self, slot: u64, info: AllocationInfo, backing: B) -> AccelResult<BufferHandle> {
        if info.bytes == 0 || !info.alignment.is_power_of_two() || self.buffers.contains_key(&slot) {
            return Err(AccelError::InvalidResource);
        }
        let handle = BufferHandle { stream: self.stream, slot, generation: self.issue()?, info };
        self.buffers.insert(slot, Allocation {
            handle: handle.clone(), backing, mappings: BTreeMap::new(), pins: Arc::new(()),
            readers: 0, writing: false,
        });
        Ok(handle)
    }

    fn allocation(&self, buffer: &BufferHandle) -> AccelResult<&Allocation<B, M>> {
        self.buffers.get(&buffer.slot).filter(|a| a.handle == *buffer).ok_or(AccelError::InvalidResource)
    }

    pub fn buffer_len(&self, buffer: &BufferHandle) -> AccelResult<usize> {
        Ok(self.allocation(buffer)?.handle.info.bytes)
    }

    pub(crate) fn pin(&self, buffer: &BufferHandle) -> AccelResult<Arc<()>> {
        Ok(self.allocation(buffer)?.pins.clone())
    }

    /// Synchronous access is excluded for the full duration of device access.
    pub fn idle_backing(&mut self, buffer: &BufferHandle) -> AccelResult<&mut B> {
        self.allocation(buffer)?.idle()?;
        Ok(&mut self.buffers.get_mut(&buffer.slot).unwrap().backing)
    }

    pub fn map(&mut self, buffer: &BufferHandle, space: u64, access: AccessMode,
        coherency: CoherencyMode, mapping: M) -> AccelResult<MappingHandle> {
        self.allocation(buffer)?.idle()?;
        let generation = self.issue()?;
        self.buffers.get_mut(&buffer.slot).unwrap().mappings.insert(generation, mapping);
        Ok(MappingHandle { buffer: buffer.clone(), generation, space, access, coherency })
    }

    pub fn resolve(&self, mapping: &MappingHandle) -> AccelResult<&M> {
        self.allocation(&mapping.buffer)?.mappings.get(&mapping.generation)
            .ok_or(AccelError::InvalidResource)
    }

    /// Remove only after successful native unmap and translation invalidation.
    pub fn unmap(&mut self, mapping: &MappingHandle,
        invalidate: impl FnOnce(&M) -> AccelResult<()>) -> AccelResult<()> {
        self.allocation(&mapping.buffer)?.idle()?;
        invalidate(self.resolve(mapping)?)?;
        self.buffers.get_mut(&mapping.buffer.slot).unwrap().mappings.remove(&mapping.generation);
        Ok(())
    }

    /// Return backing to this context's pool. A worker defers busy frees
    /// until the last capture, mapping and submission have been released.
    pub fn free(&mut self, buffer: &BufferHandle) -> AccelResult<B> {
        let a = self.allocation(buffer)?;
        a.idle()?;
        if !a.mappings.is_empty() || Arc::strong_count(&a.pins) != 1 {
            return Err(AccelError::WouldBlock);
        }
        Ok(self.buffers.remove(&buffer.slot).unwrap().backing)
    }

    fn validate(&self, views: &[TensorView]) -> AccelResult<()> {
        // Exclusive at allocation granularity, including aliases through
        // different mappings and cache lines shared by adjacent subviews.
        let mut access = BTreeMap::new();
        for view in views {
            self.resolve(view.mapping())?;
            let a = self.allocation(view.buffer())?;
            let write = view.access() == AccessMode::ReadWrite;
            if a.writing || (write && a.readers != 0) { return Err(AccelError::WouldBlock) }
            if let Some(previous_write) = access.insert(view.buffer().slot, write) {
                if write || previous_write { return Err(AccelError::InvalidResource) }
            }
        }
        Ok(())
    }

    /// Reserve everything before publishing a command. The driver accepts the
    /// whole command or nothing. A failed kick rolls back all access rights.
    /// Cache operations cover the allocation's isolated cache lines.
    pub fn submit(&mut self, guard: SubmissionGuard, cancel: &CancelToken,
        mut cache: impl FnMut(&M, CacheOp) -> AccelResult<()>,
        kick: impl FnOnce(FenceHandle) -> AccelResult<()>) -> SubmitOutcome<FenceHandle> {
        if let Err(e) = cancel.check().and_then(|_| self.validate(&guard.views)) { return e.into() }
        let Some(sequence) = self.sequence.checked_add(1) else { return AccelError::Overflow.into() };
        for view in guard.views.iter() {
            if let Err(e) = cache(self.resolve(view.mapping()).unwrap(), view.before_dispatch()) {
                return e.into();
            }
        }
        if cancel.check().is_err() { return SubmitOutcome::Cancelled }
        self.sequence = sequence;
        let fence = FenceHandle { stream: self.stream, sequence };
        for view in guard.views.iter() {
            let allocation = self.buffers.get_mut(&view.buffer().slot).unwrap();
            match view.access() {
                AccessMode::ReadOnly => allocation.readers += 1,
                AccessMode::ReadWrite => allocation.writing = true,
            }
        }
        self.fences.insert(sequence, Retirement::Pending(guard));
        match kick(fence) {
            Ok(()) => SubmitOutcome::Accepted(fence),
            Err(e) => {
                self.release(sequence);
                e.into()
            }
        }
    }

    fn release(&mut self, sequence: u64) {
        let Some(Retirement::Pending(guard)) = self.fences.remove(&sequence) else { unreachable!() };
        for view in guard.views.iter() {
            let allocation = self.buffers.get_mut(&view.buffer().slot).unwrap();
            match view.access() {
                AccessMode::ReadOnly => allocation.readers -= 1,
                AccessMode::ReadWrite => allocation.writing = false,
            }
        }
    }

    pub fn state(&self, fence: FenceHandle) -> AccelResult<FenceState> {
        self.stream.check(fence.stream)?;
        match self.fences.get(&fence.sequence) {
            Some(Retirement::Pending(_)) => Ok(FenceState::Pending),
            Some(Retirement::Retired(state)) => Ok(*state),
            None => Err(AccelError::InvalidResource),
        }
    }

    /// Called only on proven quiescence, even for failures. Failed cache
    /// maintenance leaves ownership pending so the worker can retry.
    pub fn retire(&mut self, fence: FenceHandle, state: FenceState,
        mut cache: impl FnMut(&M, CacheOp) -> AccelResult<()>) -> AccelResult<()> {
        self.stream.check(fence.stream)?;
        let Some(Retirement::Pending(guard)) = self.fences.get(&fence.sequence) else {
            return Err(AccelError::InvalidResource);
        };
        if state == FenceState::Pending { return Err(AccelError::InvalidResource) }
        for view in guard.views.iter() {
            cache(self.resolve(view.mapping())?, view.after_retirement())?;
        }
        self.release(fence.sequence);
        self.fences.insert(fence.sequence, Retirement::Retired(state));
        Ok(())
    }

    pub fn release_fence(&mut self, fence: FenceHandle) -> AccelResult<()> {
        if self.state(fence)? == FenceState::Pending { return Err(AccelError::WouldBlock) }
        self.fences.remove(&fence.sequence);
        Ok(())
    }
}

impl<B, M> Drop for ResourcePool<B, M> {
    fn drop(&mut self) {
        // Last resort on teardown without a drain. Quarantine outstanding
        // DMA owners, including mapped pages whose invalidation never succeeded.
        for (_, allocation) in mem::take(&mut self.buffers) {
            if !allocation.mappings.is_empty() || allocation.idle().is_err() {
                mem::forget(allocation);
            }
        }
        for (_, fence) in mem::take(&mut self.fences) {
            if matches!(fence, Retirement::Pending(_)) { mem::forget(fence) }
        }
    }
}
