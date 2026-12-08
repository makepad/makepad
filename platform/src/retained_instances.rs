//! Immutable instance publications. Recording pins CPU storage; renderer-owned
//! buffers remain subject to each backend's real submission/completion law.
use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
};

/// A one-time measurement of this machine's copy rate: the bytes one
/// 2 ms slice copies, reported by the atlas settle line as `probe=`. It
/// gates nothing — every owed copy is made in its frame (contract §7);
/// pacing is the producer's (`upload_pacing`, §8). Measured through the
/// touched destination pages, not a hot cache line.
pub fn retained_upload_limit() -> usize {
    const PROBE_BYTES: usize = 4 * 1024 * 1024;
    let source = vec![0x5au8; PROBE_BYTES];
    let mut destination = vec![0u8; PROBE_BYTES];
    // std has no clock on wasm32-unknown-unknown (Instant::now panics,
    // "time not implemented on this platform", and took every web app down
    // at its first frame): the browser's performance.now() there.
    #[cfg(target_arch = "wasm32")]
    let start = crate::Cx::monotonic_now();
    #[cfg(not(target_arch = "wasm32"))]
    let start = std::time::Instant::now();
    destination.copy_from_slice(std::hint::black_box(&source));
    std::hint::black_box(&destination);
    #[cfg(target_arch = "wasm32")]
    let nanos = (((crate::Cx::monotonic_now() - start) * 1e9) as u128).max(1);
    #[cfg(not(target_arch = "wasm32"))]
    let nanos = start.elapsed().as_nanos().max(1);
    ((PROBE_BYTES as u128 * 2_000_000 / nanos).min(PROBE_BYTES as u128) as usize) & !3
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RetainedUploadStats {
    pub bytes: usize,
    pub instances_uploaded: usize,
    pub install_us: u64,
    /// Immediate re-records whose bytes matched the resident copy: no upload.
    pub identical_skips: usize,
}

/// One frame's physical retirement allowance, in bytes: a Metal buffer
/// cannot be freed in pieces, so an oversized unit runs alone and is
/// reported. All passes share the same counter; a second call in the frame
/// grants no credit.
#[derive(Debug, Default, Clone, Copy)]
pub struct RetainedMaintenance {
    pub bytes: usize,
    pub buffers: usize,
    pub largest_unit: usize,
}
impl RetainedMaintenance {
    pub fn can_admit(&self, bytes: usize, limit: usize) -> bool {
        bytes <= limit.saturating_sub(self.bytes) || self.buffers == 0
    }
    pub fn admit(&mut self, bytes: usize, limit: usize) -> bool {
        if !self.can_admit(bytes, limit) { return false; }
        self.bytes = self.bytes.saturating_add(bytes);
        self.buffers += 1;
        self.largest_unit = self.largest_unit.max(bytes);
        true
    }
}

#[derive(Debug)]
pub struct RetainedUploadBudget {
    frame: Option<u64>,
    install_ns: u128,
    total_install_ns: u128,
    /// The copy probe's bytes-per-slice, a diagnostic the atlas prints
    /// (`upload_allowance=`); it bounds the retirement drain, never a copy.
    pub limit: usize,
    pub stats: RetainedUploadStats,
    pub totals: RetainedUploadStats,
    pub pending_bytes: usize,
    /// Retained items detached from the GPU so far (`evict_retained_item`):
    /// an application whose recorded content must stay resident re-walks
    /// its owners when this moves, never every frame.
    pub evictions: u64,
    pub upload_pending_max: usize,
    pub starved_frames: u64,
    pub max_frame_bytes: usize,
    pub max_install_us: u64,
    pub allocations: RetainedAllocationBudget,
    pub recordings: crate::recording_buffer::RecordingBudget,
    pub retirements: Arc<std::sync::atomic::AtomicUsize>,
    pub retirement_queued: Arc<std::sync::atomic::AtomicBool>,
    pub retirement_frame: Option<u64>,
    /// This frame's retirement allowance (the drain of buffers the GPU is
    /// done with): bounded by bytes derived from the copy probe.
    pub retirement: RetainedMaintenance,
}

/// One process allowance, shared by Scope's prepared cache and the platform.
/// Preparation is peak headroom above the CPU cache, not resident recording
/// data. Physical GPU probes may further constrain the GPU share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainedMemoryBudgets {
    pub cpu: usize,
    pub preparation: usize,
    pub recording: usize,
    pub gpu: usize,
}
impl RetainedMemoryBudgets {
    pub fn from_process(process: usize) -> Self {
        let cpu = process / 8;
        Self { cpu, preparation: cpu / 3, recording: process / 16, gpu: process / 4 }
    }
}

/// Physical backing allocations, including allocator rounding, spare buffers
/// and buffers whose final CPU owner disappeared before command completion.
/// The UI alone owns the inventory. Allocation workers receive only leases;
/// neither admission nor completion polling takes a cross-thread lock.
#[derive(Debug)]
pub struct RetainedAllocationBudget {
    limit: usize,
    device_limit: Option<usize>,
    evicted_bytes: usize,
    bytes: u64,
    records: Vec<Arc<RetainedAllocationRecord>>,
    released: Arc<std::sync::atomic::AtomicUsize>,
    metadata_disposals: Vec<Arc<RetainedAllocationRecord>>,
    collect_cursor: usize,
    collected_frame: Option<u64>,
    collected_backlog_frame: Option<u64>,
    refusals: usize,
    cache_pressure: std::cell::Cell<bool>,
    pending_backend_retirements: usize,
    /// Since the paint tick's diagnostic line last took them: records
    /// freed, and records dropped here for want of worker inventory.
    freed: usize,
    inline_drops: usize,
}
#[derive(Debug)]
pub(crate) struct RetainedAllocationRecord {
    bytes: u64,
    submitted: AtomicU64,
    owners: std::sync::atomic::AtomicUsize,
    released: Arc<std::sync::atomic::AtomicUsize>,
}
#[derive(Debug)]
pub struct RetainedAllocation(Arc<RetainedAllocationRecord>);
impl Clone for RetainedAllocation {
    fn clone(&self) -> Self {
        self.0.owners.fetch_add(1, Ordering::Relaxed);
        Self(self.0.clone())
    }
}
impl Drop for RetainedAllocation {
    fn drop(&mut self) {
        if self.0.owners.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Announce before dropping the last lease Arc. The UI collector
            // cannot remove this record until that Arc is gone.
            self.0.released.fetch_add(1, Ordering::Release);
        }
    }
}
impl RetainedAllocation {
    pub fn submitted(&self, serial: u64) {
        self.0.submitted.fetch_max(serial, Ordering::Release);
    }
    pub fn last_submission(&self) -> u64 {
        self.0.submitted.load(Ordering::Acquire)
    }
    pub fn unique_owner(&self) -> bool {
        self.0.owners.load(Ordering::Acquire) == 1
    }
}

/// Retained storage gets a share of the device working set, independently of
/// the CPU publication cache. Unified GPUs share the process's RAM allowance.
pub fn retained_device_envelope(recommended: u64, physical: u64, unified: bool) -> usize {
    let allowance = if unified || recommended == 0 {
        physical / 2
    } else {
        recommended
    };
    (allowance / 4).min(usize::MAX as u64) as usize
}

/// A bounded margin of completed buffers, shared across publication owners.
/// Prepare class inventories at startup/on a worker. Default is empty so
/// moving a backend state with mem::take never allocates on the UI thread.
pub struct RetainedBufferPool<P> {
    classes: [Vec<P>; usize::BITS as usize],
    bytes: usize,
    pub reuses: u64,
}
impl<P> Default for RetainedBufferPool<P> {
    fn default() -> Self {
        Self {
            classes: std::array::from_fn(|_| Vec::new()),
            bytes: 0,
            reuses: 0,
        }
    }
}
impl<P> RetainedBufferPool<P> {
    pub fn new(limit: usize) -> Self {
        Self {
            classes: std::array::from_fn(|class| {
                let count = if class < 8 {
                    0
                } else {
                    ((limit / 16) >> class).min(16_384)
                };
                Vec::with_capacity(count)
            }),
            ..Self::default()
        }
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn put(&mut self, bytes: usize, payload: P, limit: usize) -> Result<(), P> {
        if bytes < 256
            || !bytes.is_power_of_two()
            || bytes > (limit / 16).saturating_sub(self.bytes)
        {
            return Err(payload);
        }
        let class = &mut self.classes[bytes.trailing_zeros() as usize];
        if class.len() == class.capacity() {
            return Err(payload);
        }
        class.push(payload);
        self.bytes += bytes;
        Ok(())
    }
    pub fn take(&mut self, bytes: usize) -> Option<P> {
        let bytes = bytes.max(256).checked_next_power_of_two()?;
        let first = bytes.trailing_zeros() as usize;
        for class in first..=(first + 1).min(self.classes.len() - 1) {
            if let Some(payload) = self.classes[class].pop() {
                self.bytes -= 1usize << class;
                self.reuses += 1;
                return Some(payload);
            }
        }
        None
    }
    pub fn drain_one(&mut self) -> Option<P> {
        for (class, items) in self.classes.iter_mut().enumerate().rev() {
            if let Some(payload) = items.pop() {
                self.bytes -= 1usize << class;
                return Some(payload);
            }
        }
        None
    }
    pub fn largest_buffer_bytes(&self) -> Option<usize> {
        self.classes.iter().enumerate().rev().find(|(_, items)| !items.is_empty()).map(|(class, _)| 1usize << class)
    }
}
impl RetainedAllocationBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            device_limit: None,
            evicted_bytes: 0,
            bytes: 0,
            records: Vec::new(),
            released: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            metadata_disposals: Vec::with_capacity(4096),
            collect_cursor: 0,
            collected_frame: None,
            collected_backlog_frame: None,
            refusals: 0,
            cache_pressure: std::cell::Cell::new(false),
            pending_backend_retirements: 0,
            freed: 0,
            inline_drops: 0,
        }
    }
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }
    /// The renderer owns physical residency independently of a CPU cache's
    /// requested publication limit. Tests may explicitly supply a device cap.
    pub fn set_device_limit(&mut self, bytes: usize) {
        self.device_limit = Some(bytes);
    }
    pub fn has_device_limit(&self) -> bool {
        self.device_limit.is_some()
    }
    pub fn limit(&self) -> usize {
        self.device_limit.unwrap_or(self.limit)
    }
    pub fn evicted_bytes(&self) -> usize {
        self.evicted_bytes
    }
    pub fn evicted(&mut self, bytes: usize) {
        self.evicted_bytes = self.evicted_bytes.saturating_add(bytes);
    }
    pub fn pressure_high(&self) -> usize { self.limit() / 4 * 3 }
    pub fn pressure_low(&self) -> usize { self.limit() / 8 * 5 }
    pub fn has_pending_retirements(&self) -> bool {
        self.pending_backend_retirements != 0
            || self.released.load(Ordering::Acquire) != 0
            || !self.metadata_disposals.is_empty()
    }
    /// Backend-owned receipt-waiting storage participates in the same settle
    /// obligation as worker disposal and released allocation accounts.
    pub fn set_pending_backend_retirements(&mut self, count: usize) {
        self.pending_backend_retirements = count;
    }
    pub(crate) fn take_metadata_disposal(&mut self) -> Option<Arc<RetainedAllocationRecord>> {
        self.metadata_disposals.pop()
    }
    #[cfg(test)]
    fn metadata_disposals_len(&self) -> usize {
        self.metadata_disposals.len()
    }
    #[cfg(test)]
    fn metadata_disposals_capacity(&self) -> usize {
        self.metadata_disposals.capacity()
    }
    pub fn record_count(&self) -> usize {
        self.records.len()
    }
    pub fn bytes(&self) -> usize {
        usize::try_from(self.bytes).unwrap_or(usize::MAX)
    }
    pub(crate) fn physical_bytes(&self) -> u64 {
        self.bytes
    }
    pub fn refusals(&self) -> usize {
        self.refusals
    }
    /// Accounting only (the producer's own eviction policy reads it): the
    /// resident bytes are above three quarters of the limit, with a Schmitt
    /// band down to five eighths. Nothing in the platform evicts on it.
    pub fn reclaim_needed(&self) -> bool {
        if self.bytes > self.pressure_high() as u64 {
            self.cache_pressure.set(true);
        } else if self.bytes <= self.pressure_low() as u64 {
            self.cache_pressure.set(false);
        }
        self.cache_pressure.get()
    }
    pub fn reserve(&mut self, bytes: usize) -> Option<RetainedAllocation> {
        if bytes as u64 > (self.limit() as u64).saturating_sub(self.bytes) {
            self.refusals = self.refusals.saturating_add(1);
            return None;
        }
        Some(self.reserve_visible(bytes))
    }
    /// The charge a draw item's own backing takes whatever the limit says: a
    /// refused allocation was a hole (residency by construction). The
    /// producer's policy brings the total back under its limit.
    pub fn reserve_visible(&mut self, bytes: usize) -> RetainedAllocation {
        self.reserve_physical(bytes as u64)
    }
    pub(crate) fn reserve_physical(&mut self, bytes: u64) -> RetainedAllocation {
        let record = Arc::new(RetainedAllocationRecord {
            bytes,
            submitted: AtomicU64::new(0),
            owners: std::sync::atomic::AtomicUsize::new(1),
            released: self.released.clone(),
        });
        self.records.push(record.clone());
        self.bytes += bytes;
        RetainedAllocation(record)
    }
    /// Free the released records whose last submission the GPU has
    /// completed. A released record is freed within a bounded number of
    /// calls, not always this one: a call visits at most
    /// `max(256, 4 * released)` records of the ring, and none while nothing
    /// is released. A fixed count (it was 64) was a UI-stall fix that the
    /// producer does not respect — a redraw retires one record per drawn
    /// item every frame, and past 64 items the garbage outran the collector
    /// while the budget still counted it, until every upload was refused.
    /// Four visits per released record outpaces any producer: the garbage
    /// settles at a level a rotation covers, however many live records
    /// share the ring, without a rotation over them all on every animated
    /// frame — the cost the cap was put in for. The stragglers: every
    /// `swap_remove` behind a cursor that has wrapped brings an already
    /// visited tail record back for a second look, and each such hit leaves
    /// one more record just short of the start cursor to the next call.
    pub fn collect(&mut self, completed: u64) {
        let released = self.released.load(Ordering::Acquire);
        if released == 0 {
            return;
        }
        let mut visits = self.records.len().min(released.saturating_mul(4).max(256));
        while visits != 0 {
            visits -= 1;
            if self.collect_cursor >= self.records.len() {
                self.collect_cursor = 0;
            }
            let record = &self.records[self.collect_cursor];
            if Arc::strong_count(record) == 1
                && record.submitted.load(Ordering::Acquire) <= completed
            {
                self.bytes -= record.bytes;
                self.freed += 1;
                let record = self.records.swap_remove(self.collect_cursor);
                // The workers dispose of the record's words when they have
                // room; when the inventory is full it is dropped here rather
                // than kept on the books — a collector that stopped on a full
                // inventory never caught up again.
                if self.metadata_disposals.len() < self.metadata_disposals.capacity() {
                    self.metadata_disposals.push(record);
                } else {
                    self.inline_drops += 1;
                    drop(record);
                }
                if self.released.fetch_sub(1, Ordering::AcqRel) == 1 {
                    return;
                }
            } else {
                self.collect_cursor += 1;
            }
        }
    }
    /// What `collect` freed since the last call here: records, and records
    /// dropped on this thread for want of worker inventory. The paint
    /// tick's diagnostic line reads and clears them.
    pub fn take_collection_counts(&mut self) -> (usize, usize) {
        (std::mem::take(&mut self.freed), std::mem::take(&mut self.inline_drops))
    }
    /// Extra bounded sweeps while released records are queued. Every upload of
    /// a draw item's instances leaves one released record behind and a pan
    /// re-uploads hundreds of items per frame, so one 64-record sweep per
    /// frame lets the backlog, and the retirement work it keeps waking up for,
    /// outlast the interaction by tens of seconds. Each call stays within
    /// `collect`'s bound; `max_calls` caps the frame's total.
    pub fn collect_backlog(&mut self, frame: u64, completed: u64, max_calls: usize) {
        if self.collected_backlog_frame == Some(frame) {
            return;
        }
        self.collected_backlog_frame = Some(frame);
        for _ in 0..max_calls {
            if self.released.load(Ordering::Acquire) == 0 {
                break;
            }
            self.collect(completed);
        }
    }
    pub fn collect_for_frame(&mut self, frame: u64, completed: u64) {
        if self.collected_frame == Some(frame) {
            return;
        }
        self.collected_frame = Some(frame);
        self.collect(completed);
    }
}

impl Default for RetainedUploadBudget {
    fn default() -> Self {
        Self::new(retained_upload_limit())
    }
}

impl RetainedUploadBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            frame: None,
            install_ns: 0,
            total_install_ns: 0,
            limit,
            stats: Default::default(),
            totals: Default::default(),
            pending_bytes: 0,
            evictions: 0,
            upload_pending_max: 0,
            starved_frames: 0,
            max_frame_bytes: 0,
            max_install_us: 0,
            allocations: RetainedAllocationBudget::new(usize::MAX),
            recordings: Default::default(),
            retirements: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            retirement_queued: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            retirement_frame: None,
            retirement: RetainedMaintenance::default(),
        }
    }

    pub fn begin_frame(&mut self, frame: u64) {
        if self.frame == Some(frame) {
            return;
        }
        if self.frame.is_some() && self.pending_bytes != 0 && self.stats.bytes == 0 {
            self.starved_frames = self.starved_frames.saturating_add(1);
        }
        self.upload_pending_max = self.upload_pending_max.max(self.pending_bytes);
        self.frame = Some(frame);
        self.install_ns = 0;
        self.stats = Default::default();
        self.retirement = RetainedMaintenance::default();
        self.pending_bytes = 0;
    }

    /// A backend reports every copy it made — whole copies, every frame.
    pub fn copied(&mut self, bytes: usize, stride_bytes: usize, elapsed: std::time::Duration) {
        let instances = bytes / stride_bytes;
        self.install_ns += elapsed.as_nanos();
        self.total_install_ns += elapsed.as_nanos();
        for stats in [&mut self.stats, &mut self.totals] {
            stats.bytes += bytes;
            stats.instances_uploaded += instances;
        }
        // Round after summing: thousands of sub-microsecond copies must not
        // disappear from the frame's install time.
        self.stats.install_us = (self.install_ns / 1000).min(u64::MAX as u128) as u64;
        self.totals.install_us = (self.total_install_ns / 1000).min(u64::MAX as u128) as u64;
        self.max_frame_bytes = self.max_frame_bytes.max(self.stats.bytes);
        self.max_install_us = self.max_install_us.max(self.stats.install_us);
    }
}

/// Segment payload ownership across current, queued, and backend-retained
/// publications. Clones and prefix views share one counted owner. These are
/// payload-owner bytes, not process RSS: separately wrapping the same external
/// Arc creates distinct owners, and external Arc references can outlive them.
#[derive(Clone, Copy, Debug, Default)]
pub struct InstanceSegmentMemoryStats {
    pub live_bytes: usize,
    pub peak_bytes: usize,
    pub live_segments: usize,
    pub peak_segments: usize,
}
static INSTANCE_SEGMENT_BYTES: AtomicUsize = AtomicUsize::new(0);
static INSTANCE_SEGMENT_PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static INSTANCE_SEGMENTS: AtomicUsize = AtomicUsize::new(0);
static INSTANCE_SEGMENT_PEAK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Lock-free diagnostic counters. Individual atomic values may reflect adjacent
/// instants while workers publish or retire; no renderer waits for a snapshot.
pub fn instance_segment_memory_stats() -> InstanceSegmentMemoryStats {
    InstanceSegmentMemoryStats {
        live_bytes: INSTANCE_SEGMENT_BYTES.load(Ordering::Relaxed),
        peak_bytes: INSTANCE_SEGMENT_PEAK_BYTES.load(Ordering::Relaxed),
        live_segments: INSTANCE_SEGMENTS.load(Ordering::Relaxed),
        peak_segments: INSTANCE_SEGMENT_PEAK_COUNT.load(Ordering::Relaxed),
    }
}

#[derive(Debug)]
struct InstanceSegmentStorage {
    id: u64,
    data: Arc<[f32]>,
}
impl Drop for InstanceSegmentStorage {
    fn drop(&mut self) {
        INSTANCE_SEGMENT_BYTES.fetch_sub(std::mem::size_of_val(&*self.data), Ordering::Relaxed);
        INSTANCE_SEGMENTS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// An immutable piece of an instance stream. Clone this handle when republishing
/// a group: identity, CPU storage, and the corresponding GPU bytes stay reusable.
/// A prefix view keeps the same identity and only shortens the visible range.
#[derive(Clone, Debug)]
pub struct InstanceSegment {
    storage: Arc<InstanceSegmentStorage>,
    len: usize,
}
impl InstanceSegment {
    pub fn new(data: Arc<[f32]>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let bytes = std::mem::size_of_val(&*data);
        let len = data.len();
        let storage = Arc::new(InstanceSegmentStorage {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            data,
        });
        let live_bytes = INSTANCE_SEGMENT_BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let live_segments = INSTANCE_SEGMENTS.fetch_add(1, Ordering::Relaxed) + 1;
        INSTANCE_SEGMENT_PEAK_BYTES.fetch_max(live_bytes, Ordering::Relaxed);
        INSTANCE_SEGMENT_PEAK_COUNT.fetch_max(live_segments, Ordering::Relaxed);
        Self { storage, len }
    }
    pub fn id(&self) -> u64 {
        self.storage.id
    }
    pub fn data(&self) -> &[f32] {
        &self.storage.data[..self.len]
    }
    pub fn float_len(&self) -> usize {
        self.len
    }
    pub fn byte_len(&self) -> usize {
        self.len * 4
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Debug)]
pub struct RetainedInstances(Arc<InstancePublication>);
/// Observes storage held by independently retained draw recordings without
/// extending its lifetime or confusing it with a CodeView publication lease.
#[derive(Clone, Debug)]
pub struct WeakRetainedInstances {
    publication: std::sync::Weak<InstancePublication>,
    bytes: usize,
}
impl WeakRetainedInstances {
    pub fn live_bytes(&self) -> usize {
        if self.publication.strong_count() == 0 {
            0
        } else {
            self.bytes
        }
    }
}
#[derive(Debug)]
struct InstancePublication {
    id: u64,
    slots: usize,
    segments: Arc<[InstanceSegment]>,
    offsets: Arc<[usize]>,
    len: usize,
    // Only legacy contiguous consumers materialize this. Backend paths use
    // data_slices, so publication, append and replacement never copy a prefix.
    contiguous: OnceLock<Arc<[f32]>>,
    // Legacy id-only suffix receipts, bounded by the current segment count.
    // These store no publication/payload owners and form no ancestor chain.
    append_checkpoints: Arc<[(u64, usize)]>,
    // Prefix recordings still own the producer's entire CPU allocation.
    // Preserve its weak accounting receipt until the last view is retired.
    source: Option<Arc<InstancePublication>>,
    #[cfg(not(target_arch = "wasm32"))]
    origin: crate::gpu_ledger::GpuOrigin,
}

pub struct InstanceDataSlices<'a> {
    publication: &'a InstancePublication,
    range: Range<usize>,
    index: usize,
}
impl<'a> Iterator for InstanceDataSlices<'a> {
    type Item = (usize, &'a [f32]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.range.is_empty() {
            return None;
        }
        let segment = self.publication.segments.get(self.index)?;
        let offset = self.publication.offsets[self.index];
        let start = offset.max(self.range.start);
        let end = (offset + segment.len).min(self.range.end);
        if start >= end {
            return None;
        }
        self.index += 1;
        Some((start, &segment.data()[start - offset..end - offset]))
    }
}

impl RetainedInstances {
    /// Worker-side construction. No UI copy and no mutable alias of the payload.
    #[track_caller]
    pub fn new(slots: usize, data: Arc<[f32]>) -> Result<Self, &'static str> {
        let result = Self::from_segments(slots, vec![InstanceSegment::new(data.clone())])?;
        // Preserve the original Arc for existing shared-instance publishers,
        // including the empty-publication case.
        let _ = result.0.contiguous.set(data);
        Ok(result)
    }
    /// Publish an ordered segment directory. Only metadata is inspected/copied;
    /// each segment must contain whole instance records of this stride.
    #[track_caller]
    pub fn from_segments(
        slots: usize,
        mut segments: Vec<InstanceSegment>,
    ) -> Result<Self, &'static str> {
        if slots == 0 || segments.iter().any(|segment| segment.len % slots != 0) {
            return Err("invalid instance stride");
        }
        segments.retain(|segment| !segment.is_empty());
        let mut offsets = Vec::with_capacity(segments.len());
        let mut len = 0usize;
        for segment in &segments {
            offsets.push(len);
            len = len
                .checked_add(segment.len)
                .ok_or("instance stream too large")?;
        }
        if len > usize::MAX / 4 {
            return Err("instance stream too large");
        }
        let contiguous = OnceLock::new();
        if segments.len() == 1 {
            let _ = contiguous.set(segments[0].storage.data.clone());
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Ok(Self(Arc::new(InstancePublication {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            slots,
            segments: segments.into(),
            offsets: offsets.into(),
            len,
            contiguous,
            append_checkpoints: Arc::from([]),
            source: None,
            #[cfg(not(target_arch = "wasm32"))]
            origin: crate::gpu_ledger::GpuOrigin::here(),
        })))
    }
    pub fn id(&self) -> u64 {
        self.0.id
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn origin(&self) -> &crate::gpu_ledger::GpuOrigin {
        &self.0.origin
    }
    pub fn downgrade(&self) -> WeakRetainedInstances {
        WeakRetainedInstances {
            publication: Arc::downgrade(&self.0),
            bytes: self.byte_len(),
        }
    }
    /// Whether an id-only append upload can continue from `previous`.
    pub fn can_continue_upload(&self, previous: u64, copied_bytes: usize) -> bool {
        copied_bytes <= self.byte_len()
            && (self.id() == previous
                || self.upload_since(previous).start.saturating_mul(4) >= copied_bytes)
    }
    /// Append copies only the caller's new suffix into immutable storage. The
    /// directory reuses every old segment; no CPU prefix or ancestor is copied.
    pub fn append(&self, suffix: &[f32]) -> Result<Self, &'static str> {
        if suffix.len() % self.slots() != 0 {
            return Err("invalid instance stride");
        }
        if suffix.is_empty() {
            return Ok(self.clone());
        }
        let mut segments = self.0.segments.to_vec();
        segments.push(InstanceSegment::new(Arc::from(suffix)));
        let mut result = Self::from_segments(self.slots(), segments)?;
        let mut checkpoints = self.0.append_checkpoints.to_vec();
        checkpoints.push((self.id(), self.float_len()));
        Arc::get_mut(&mut result.0).unwrap().append_checkpoints = checkpoints.into();
        Ok(result)
    }
    pub fn upload_since(&self, resident: u64) -> Range<usize> {
        if self.id() == resident {
            return self.float_len()..self.float_len();
        }
        match self
            .0
            .append_checkpoints
            .iter()
            .find(|(id, _)| *id == resident)
        {
            Some((_, len)) => *len..self.float_len(),
            None => 0..self.float_len(),
        }
    }
    pub fn slots(&self) -> usize {
        self.0.slots
    }
    pub fn segments(&self) -> &[InstanceSegment] {
        &self.0.segments
    }
    pub fn float_len(&self) -> usize {
        self.0.len
    }
    /// Iterate only the segment slices intersecting a global float range.
    /// Each item carries its destination offset in the complete publication.
    pub fn data_slices(&self, range: Range<usize>) -> InstanceDataSlices<'_> {
        assert!(range.start <= range.end && range.end <= self.float_len());
        let index = self
            .0
            .offsets
            .partition_point(|offset| *offset <= range.start)
            .saturating_sub(1);
        InstanceDataSlices {
            publication: &self.0,
            range,
            index,
        }
    }
    /// Legacy contiguous access. Single-segment publications return their
    /// original Arc. Multiple segments are explicitly materialized on first
    /// use and cached. Do not call this from a renderer/upload hot path: use
    /// data_slices instead to preserve incremental publication and memory use.
    pub fn shared_data(&self) -> Arc<[f32]> {
        self.contiguous_data().clone()
    }
    /// Legacy contiguous access, with the same materialization cost described
    /// by shared_data. Backend uploads and metadata queries must use slices and
    /// float_len; this compatibility accessor is not an incremental upload API.
    pub fn data(&self) -> &[f32] {
        &self.contiguous_data()[..self.float_len()]
    }
    fn contiguous_data(&self) -> &Arc<[f32]> {
        self.0.contiguous.get_or_init(|| {
            let mut data = Vec::with_capacity(self.float_len());
            for segment in self.segments() {
                data.extend_from_slice(segment.data());
            }
            data.into()
        })
    }
    /// A view of an immutable CPU prefix. Only segment descriptors are copied;
    /// the producer's entire storage remains pinned for existing accounting.
    pub fn prefix(&self, count: usize) -> Self {
        let len = count.min(self.count()) * self.slots();
        if len == self.float_len() {
            return self.clone();
        }
        let mut remaining = len;
        let mut segments = Vec::new();
        for segment in self.segments() {
            if remaining == 0 {
                break;
            }
            let mut part = segment.clone();
            part.len = part.len.min(remaining);
            remaining -= part.len;
            segments.push(part);
        }
        let mut result = Self::from_segments(self.slots(), segments).unwrap();
        let view = Arc::get_mut(&mut result.0).unwrap();
        view.source = Some(self.0.source.as_ref().unwrap_or(&self.0).clone());
        // A prefix is a new view, not a historical append receipt.
        result
    }
    pub fn count(&self) -> usize {
        self.float_len() / self.slots()
    }
    pub fn byte_len(&self) -> usize {
        self.float_len() * 4
    }
    pub fn readers(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

/// Byte LRU for immutable publications. Pins and retained draw readers prevent
/// eviction. Retired entries stay charged until the caller's *actual* renderer
/// completion serial covers their last submission. WebGL must not advance it.
#[derive(Default)]
pub struct RetainedInstancePool {
    entries: BTreeMap<u64, PoolEntry>,
    clock: u64,
    budget: usize,
    bytes: usize,
}
struct PoolEntry {
    value: RetainedInstances,
    touched: u64,
    pins: usize,
    submitted: u64,
}
impl RetainedInstancePool {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            ..Self::default()
        }
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn set_budget(&mut self, bytes: usize) {
        self.budget = bytes;
    }
    pub fn admit(
        &mut self,
        value: RetainedInstances,
        completed: u64,
    ) -> Result<(), RetainedInstances> {
        self.clock += 1;
        if let Some(entry) = self.entries.get_mut(&value.id()) {
            entry.touched = self.clock;
            return Ok(());
        }
        while self.bytes.saturating_add(value.byte_len()) > self.budget {
            let victim = self
                .entries
                .iter()
                .filter(|(_, e)| e.pins == 0 && e.value.readers() == 1 && e.submitted <= completed)
                .min_by_key(|(_, e)| e.touched)
                .map(|(&id, _)| id);
            let Some(id) = victim else {
                return Err(value);
            };
            self.bytes -= self.entries.remove(&id).unwrap().value.byte_len();
        }
        self.bytes += value.byte_len();
        self.entries.insert(
            value.id(),
            PoolEntry {
                value,
                touched: self.clock,
                pins: 0,
                submitted: 0,
            },
        );
        Ok(())
    }
    pub fn get(&mut self, id: u64) -> Option<RetainedInstances> {
        self.clock += 1;
        let entry = self.entries.get_mut(&id)?;
        entry.touched = self.clock;
        Some(entry.value.clone())
    }
    pub fn pin(&mut self, id: u64, pin: bool) {
        if let Some(e) = self.entries.get_mut(&id) {
            if pin {
                e.pins += 1;
            } else {
                e.pins = e.pins.saturating_sub(1);
            }
        }
    }
    pub fn submitted(&mut self, id: u64, serial: u64) {
        if let Some(e) = self.entries.get_mut(&id) {
            e.submitted = e.submitted.max(serial);
        }
    }
}

#[cfg(test)]
#[path = "retained_instances_tests.rs"]
mod upload_tests;
