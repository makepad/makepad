// SPDX-License-Identifier: MIT OR Apache-2.0
//! G16G render and compute VMs with shared user allocations and private command heaps.
#![forbid(unsafe_code)]

#[path = "compute.rs"]
pub(crate) mod compute;
#[path = "gpu_exec.rs"]
pub(crate) mod gpu_exec;

use apple_agx::{fw::*, payload::*, ring::*, uat::*, AgxMmio, UatMemory};
use apple_agx::apple9::desc::{write_apple9_entry_arena_header, APPLE9_ENTRY_HEADER_SIZE, APPLE9_ENTRY_MAX_OFFSET};
use compute::{ComputeArena, ComputeLane};
use super::{error, pass::PassScratch, AgxFramebuffer, Allocation, Heap, RecordedPass};
use std::sync::{Arc, Weak, atomic::{AtomicBool, Ordering}};
use std::collections::{BTreeMap, VecDeque};
use makepad_hal::types::clock_ns;
use makepad_os_apple_core::apple_trace::GpuSink;
use super::profile::PassTrace;

pub(super) const COMMANDS: u64 = CONTEXT_BASE + 0x1000_0000;
pub(super) const EXEC: u64 = 1 << 40;
/// Index buffers live in the executable alias that indexed VDM draws address.
const INDEX: u64 = EXEC + 0x4000_0000;
pub(super) const CODE: u64 = EXEC + 0x8000_0000;
pub(super) const DATA: u64 = 0x20_0000_0000;
const SCRATCH: u64 = CONTEXT_BASE + 0x0800_0000;
const ASID: u8 = 2;
const COMPUTE_ASID: u8 = 3;
const RENDER_BIT: u8 = 1 << 4;
/// Base of the tiered queues. The first one is the compositor's, which renders every pass.
const QUEUE: u64 = 0xffff_fc23_0200_0000;
const PRIORITY: u8 = WorkClass::Compositor.priority();
/// Render work slots in flight at once, each with its own scene, scratch and notifier.
pub(super) const RENDER_SLOTS: usize = 16;
/// Past the compute slots at `WORK_BASE + 1 MiB`.
pub(super) const RENDER_WORK: u64 = WORK_BASE + 0x20_0000;
const SCRATCH_STRIDE: u64 = (COMMANDS - SCRATCH) / RENDER_SLOTS as u64;
/// Command offsets from both `COMMANDS` and `EXEC`. Entry blocks must sit in the 23-bit window
/// after the arena header page. The bulk heap runs up to the index aperture.
const ENTRY_END: u64 = (APPLE9_ENTRY_MAX_OFFSET as u64 + 1) & !(UAT_PAGE_SIZE - 1);
const ENTRY_CHUNK: u64 = UAT_PAGE_SIZE;
const BULK_CHUNK: u64 = 16 * UAT_PAGE_SIZE;
/// A slot's scratch shrinks to its peak over this many passes when it maps twice that.
const SCRATCH_WINDOW: u32 = 64;
/// A render queue in which nothing retires for this long is stuck. The firmware reports a hung
/// pass itself, but only once it is given another (§6.1).
const STALL_NS: u64 = 5_000_000_000;

/// Which VA heap an allocation comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Space { Data, Code, Index }

/// A command span at the same offset from `COMMANDS` (descriptors) and `EXEC` (USC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Chunk { pub off: u64, pub bytes: u64 }

/// Command memory for a pass while it records. Entry chunks lie in the 23-bit entry window.
pub(super) trait CommandSpace {
    fn chunk(&mut self, entry: bool, bytes: u64) -> Result<Chunk, String>;
    /// Return the chunks of a pass that will never publish.
    fn recycle(&mut self, chunks: Vec<Chunk>) -> Result<(), String>;
    /// The storage passes record with.
    fn scratch(&mut self) -> &mut PassScratch;
}

/// Dual-mapped command chunks. Standard chunks stay mapped while idle and are trimmed to the
/// number in flight. Larger spans map for one pass.
struct CommandPool {
    heap: Heap,
    chunk: u64,
    idle: Vec<u64>,
    /// Each mapped span's VA bytes and pages.
    spans: BTreeMap<u64, (u64, Vec<u64>)>,
}

impl CommandPool {
    fn new(start: u64, end: u64, chunk: u64) -> Self {
        Self { heap: Heap::new(start, end), chunk, idle: Vec::new(), spans: BTreeMap::new() }
    }

    /// The chunk, and whether it mapped new pages.
    fn take(&mut self, uat: &mut UatTableManager, ram: &mut impl UatMemory, bytes: u64) -> Result<(Chunk, bool), FwError> {
        if bytes <= self.chunk {
            if let Some(off) = self.idle.pop() { return Ok((Chunk { off, bytes: self.chunk }, false)); }
        }
        let a = self.heap.take(bytes.max(self.chunk)).map_err(|_| apple_agx::AgxMemError::OutOfMemory)?;
        let (_, pages) = self.spans.entry(a.va).or_insert((a.size, Vec::new()));
        let result = (|| -> Result<(), FwError> {
            for at in (a.va..a.va + a.size).step_by(UAT_PAGE_SIZE as usize) {
                let pa = ram.alloc_page_16k()?;
                pages.push(pa);
                for base in [COMMANDS, EXEC] {
                    uat.map_range(ram, ASID, base + at, pa, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            self.unmap(uat, ram, a.va)?;
            return Err(e);
        }
        Ok((Chunk { off: a.va, bytes: a.size }, true))
    }

    fn give(&mut self, uat: &mut UatTableManager, ram: &mut impl UatMemory, c: Chunk) -> Result<(), FwError> {
        if c.bytes == self.chunk { self.idle.push(c.off); Ok(()) } else { self.unmap(uat, ram, c.off) }
    }

    fn trim(&mut self, uat: &mut UatTableManager, ram: &mut impl UatMemory, keep: usize) -> Result<(), FwError> {
        while self.idle.len() > keep {
            let off = self.idle.remove(0);
            self.unmap(uat, ram, off)?;
        }
        Ok(())
    }

    fn unmap(&mut self, uat: &mut UatTableManager, ram: &mut impl UatMemory, off: u64) -> Result<(), FwError> {
        let Some((size, pages)) = self.spans.remove(&off) else { return Ok(()) };
        for (i, &pa) in pages.iter().enumerate() {
            for base in [COMMANDS, EXEC] {
                let va = base + off + i as u64 * UAT_PAGE_SIZE;
                if uat.resolve(ram, Some(ASID), va).is_ok() { uat.unmap_range(ram, ASID, va, UAT_PAGE_SIZE)?; }
            }
            ram.free_page_16k(pa)?;
        }
        self.heap.release(Allocation { va: off, size });
        Ok(())
    }

    /// Free every page once the UAT that mapped them is gone.
    fn forget(&mut self, ram: &mut impl UatMemory) -> Result<(), FwError> {
        self.idle.clear();
        for (_, (_, pages)) in std::mem::take(&mut self.spans) {
            for pa in pages { ram.free_page_16k(pa)?; }
        }
        Ok(())
    }
}

/// What became of a pass handed to [`AgxDevice::submit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Submitted {
    /// Published, with its fragment stamp.
    Stamp(u32),
    /// No slot, ring space, doorbell or memory is free until something in flight retires.
    Later,
    /// It needs more memory than there is with nothing in flight to give any back.
    NoMemory,
}

fn out_of_memory(e: &FwError) -> bool {
    use apple_agx::AgxMemError::OutOfMemory;
    matches!(e, FwError::Memory(OutOfMemory) | FwError::Uat(UatError::Memory(OutOfMemory)))
}

/// One pass in a render slot, from publication until both stages retire.
struct InFlight {
    lanes: [PendingWork; 2],
    stamp: u32,
    ticket: u64,
    session: u32,
    submit_ns: u64,
}

/// Room to encode one pass's work slot, made on the heap: the stacks here are small.
fn zeroed_slot() -> Box<[u8; RENDER_SLOT_BYTES]> {
    vec![0; RENDER_SLOT_BYTES].try_into().unwrap()
}

/// The oldest pass in flight when the GPU failed, which is the likeliest to have done it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Suspect {
    pub session: u32,
    pub slot: usize,
    pub stamp: u32,
    pub age_ns: u64,
    pub in_flight: usize,
}

#[derive(Default)]
struct RenderSlot {
    work: Option<InFlight>,
    /// The command chunks of `work`.
    chunks: Vec<Chunk>,
    /// The firmware links the notifier on first use. Later passes preserve those words.
    initialized: bool,
    scratch: Vec<u64>,
    scratch_peak: u64,
    uses: u32,
    trace: Option<Box<PassTrace>>,
}

/// Only the owning worker can change PTEs or return a VA to a heap. A drop
/// from another engine just signals the worker, even during firmware work.
#[derive(Clone)]
pub struct UnifiedPages(Arc<Lease>);

struct Lease {
    va: u64,
    bytes: u64,
    released: Arc<AtomicBool>,
}

impl Drop for Lease {
    fn drop(&mut self) { self.released.store(true, Ordering::Release); }
}

impl UnifiedPages {
    pub fn agx_va(&self) -> u64 { self.0.va }
    pub fn byte_len(&self) -> u64 { self.0.bytes }
}

/// A scoped export to a trusted CPU or DART mapper. The lease pins the
/// allocation. The mapper must finish access and remove aliases before return.
pub struct UnifiedMapping<'a> {
    pub agx_va: u64,
    pub phys_pages: &'a [u64],
    pub bytes: u64,
}

#[derive(Default)]
struct Backing {
    pages: Vec<u64>,
    mapped: [u64; 2],
    lease: Option<Weak<Lease>>,
    /// An import maps the pages of the allocation at this base and owns none itself.
    owner: Option<u64>,
    /// Imports of these pages not reclaimed yet. Until the last one goes, the pages and the VA
    /// range outlive the allocation's own reclaim.
    imports: u32,
}

/// One pass, from publication to observed retirement.
#[derive(Clone, Copy, Default)]
pub(super) struct PassTiming {
    pub submit_ns: u64,
    pub done_ns: u64,
    pub gpu_ns: u64,
    /// `gpu_ns` without the time the pass spent behind the one before it.
    pub busy_ns: u64,
}

/// Physically contiguous pages mapped for rendering, which the video encoder reads by address.
pub(super) struct ScreenPages { pub range: Allocation, pub pa: u64 }

pub struct AgxDevice<M, R, T> {
    mmio: M,
    ram: R,
    transport: T,
    uat: UatTableManager,
    session: AgxSession,
    drain_polls: u32,
    /// What it booted with, `levels` apart, for the next boot.
    config: BootConfig<'static>,
    levels: Vec<PerfLevel>,
    /// Counts the boots: what a guest made on an earlier one is dead.
    generation: u32,
    snapshot: TtbatSnapshot,
    firmware_root: u64,
    guest_queues: u32,
    guest_growth: BTreeMap<u32, VecDeque<G16Event>>,
    pool: OperandPool,
    tvb: TvbPool,
    sequence: u32,
    rendered: bool,
    slots: Vec<RenderSlot>,
    next_slot: usize,
    /// The work slot of the pass being published.
    slot_bytes: Box<[u8; RENDER_SLOT_BYTES]>,
    pass_scratch: PassScratch,
    entry: CommandPool,
    bulk: CommandPool,
    tlb_dirty: bool,
    pub(super) trace_sink: Option<GpuSink>,
    kick: Option<PublishedWork>,
    /// `(ticket, timing)` of each retired pass, in retirement order.
    retired_passes: Vec<(u64, PassTiming)>,
    last_done_ns: u64,
    /// A pass wrote its last stamp, and the firmware has not finished with its slot yet.
    settling: bool,
    pub(super) stall_ns: u64,
    suspect: Option<Suspect>,
    /// Contiguous pages others own, by VA: `(PA, bytes)`. They outlive a restart where they are.
    linear: BTreeMap<u64, (u64, u64)>,
    /// Built on the first compute submission.
    compute_arena: ComputeArena,
    /// Indexed by compute priority (`0..=3`).
    compute: [ComputeLane; 4],
    replies: VecDeque<DeviceControlEntry>,
    control_kick: bool,
    data: Heap,
    code: Heap,
    index: Heap,
    allocations: BTreeMap<u64, Backing>,
    released: Arc<AtomicBool>,
    // One bit per outstanding CL stamp plus the render stamp in flight at the release.
    deferred: Vec<(u64, u8, u32)>,
}

/// The caller owns power-up and the RTKit management handshake. Memory operations
/// must observe device writes and publish CPU writes according to the UAT mapping.
impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport> AgxDevice<M, R, T> {
    pub fn boot(mmio: M, mut ram: R, mut transport: T, ttbat: u64, root: u64,
        config: &BootConfig<'_>, polls: u32) -> Result<Self, FwError>
    {
        let snapshot = TtbatSnapshot::capture(&ram, ttbat)?;
        let mut uat = UatTableManager::from_boot_regions(ttbat, root)?;
        let mut session = AgxSession::new(polls);
        let (pool, tvb) = match Self::start(&mmio, &mut ram, &mut transport, &mut uat, &mut session, config, polls) {
            Ok(pools) => pools,
            Err(e) => {
                session.quiesce(&mut transport, &mmio, &mut ram, &mut uat,
                    &QuiesceDrainTarget::default(), Some(&snapshot), &[])?;
                return Err(e);
            }
        };
        let (entry, bulk) = Self::command_pools();
        let (data, code, index) = Self::heaps();
        Ok(Self { mmio, ram, transport, uat, session, drain_polls: polls, snapshot, pool, tvb,
            config: BootConfig { levels: &[], ..*config }, levels: config.levels.to_vec(), generation: 0,
            settling: false, stall_ns: STALL_NS, suspect: None, linear: BTreeMap::new(),
            firmware_root: root, guest_queues: 0, guest_growth: BTreeMap::new(),
            trace_sink: None, sequence: 0, rendered: false,
            slots: (0..RENDER_SLOTS).map(|_| RenderSlot::default()).collect(), next_slot: 0,
            slot_bytes: zeroed_slot(), pass_scratch: PassScratch::default(),
            entry, bulk, tlb_dirty: false,
            kick: None, retired_passes: Vec::new(), last_done_ns: 0, compute_arena: Default::default(),
            compute: Default::default(), replies: VecDeque::new(), control_kick: false,
            data, code, index,
            released: Arc::new(AtomicBool::new(false)), deferred: Vec::new(), allocations: BTreeMap::new() })
    }

    /// Boots the firmware over fresh tables and makes both client VMs.
    fn start(mmio: &M, ram: &mut R, transport: &mut T, uat: &mut UatTableManager, session: &mut AgxSession,
        config: &BootConfig<'_>, polls: u32) -> Result<(OperandPool, TvbPool), FwError>
    {
        BootImage::build(config)?.install(ram, uat, mmio)?;
        let pa = uat.resolve(ram, None, ROOT_ADDRESS)?;
        session.boot(transport, ram, uat, pa, ROOT_ADDRESS, &InitDataHeader::default())?;
        prepare_control(ram, uat)?;
        open_control(ram, uat, mmio, transport, polls)?;
        submit_barrier(ram, uat, mmio, transport, polls)?;
        for slot in [ASID, COMPUTE_ASID] {
            let space = uat.new_address_space(ram, slot)?;
            uat.bind_space(ram, space)?;
        }
        let pool = OperandPool::install(uat, ram, ASID,
            OperandLayout::Render {start: CONTEXT_BASE, end: CONTEXT_BASE + (1 << 32)}, 1, 24)?;
        let tvb = TvbPool::install(uat, ram, ASID, 0xffff_fc23_0100_0000, 1)?;
        allocate_tier_queues(ram, uat, QUEUE)?;
        for i in 0..RENDER_SLOTS as u64 {
            allocate_work_slot(uat, ram, ASID, RENDER_WORK + i * RENDER_SLOT_BYTES as u64, true)?;
        }
        // The render entry arena header, once at EXEC + 0 in both aliases.
        uat.allocate_buffer(ram, Some(ASID), COMMANDS, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
        let header_pa = uat.resolve(ram, Some(ASID), COMMANDS)?;
        uat.map_range(ram, ASID, EXEC, header_pa, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
        let mut header = [0; APPLE9_ENTRY_HEADER_SIZE];
        write_apple9_entry_arena_header(&mut header);
        uat.write_virtual(ram, Some(ASID), COMMANDS, &header)?;
        compute::install(uat, ram)?;
        uat.allocate_buffer(ram, Some(ASID), apple_agx::AGX_ZERO_PAGE_ADDRESS,
            UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
        let zero = uat.resolve(ram, Some(ASID), apple_agx::AGX_ZERO_PAGE_ADDRESS)?;
        uat.map_range(ram, COMPUTE_ASID, apple_agx::AGX_ZERO_PAGE_ADDRESS, zero,
            UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
        uat.invalidate_tlb(ram, COMPUTE_ASID)?;
        uat.invalidate_tlb(ram, 0)?;
        uat.invalidate_tlb(ram, ASID)?;
        transport.running();
        Ok((pool, tvb))
    }

    pub(super) fn can_restart(&self) -> bool { self.transport.can_restart() }

    /// Whether work made on boot `generation` can still go to the GPU.
    fn serves(&self, generation: u32) -> bool {
        self.generation == generation && self.session.state() == AgxSessionState::Running
    }

    /// Puts a failed GPU to sleep and boots it again. G16G has no way to resume after a fault
    /// (§3.5), so every client loses its memory. Only the linear buffers keep their pages and VAs.
    /// Until the coprocessor confirms its sleep nothing is freed. After an error, call it again.
    pub(super) fn restart(&mut self) -> Result<(), FwError> {
        if !self.can_restart() { return Err(FwError::InvalidState); }
        self.session.quiesce(&mut self.transport, &self.mmio, &mut self.ram, &mut self.uat,
            &QuiesceDrainTarget::default(), Some(&self.snapshot), &[])?;
        // Guests free what they made themselves, whenever they close.
        self.generation = self.generation.wrapping_add(1);
        self.guest_queues = 0;
        self.guest_growth.clear();
        self.release_clients()?;
        self.transport.restart(&mut self.ram)?;
        self.session = AgxSession::new(self.drain_polls);
        self.uat = UatTableManager::from_boot_regions(self.uat.gptbat_pa(), self.firmware_root)?;
        let resumed = self.resume();
        if resumed.is_err() { self.session.fail(); }
        resumed
    }

    fn resume(&mut self) -> Result<(), FwError> {
        let config = BootConfig { levels: &self.levels, ..self.config };
        (self.pool, self.tvb) = Self::start(&self.mmio, &mut self.ram, &mut self.transport, &mut self.uat,
            &mut self.session, &config, self.drain_polls)?;
        for (&va, &(pa, size)) in &self.linear {
            self.uat.map_range(&mut self.ram, ASID, va, pa, size, UatMapFlags::GPU_SHARED_RW)?;
            self.data.exclude(va, va + size);
        }
        self.uat.invalidate_tlb(&self.ram, ASID)?;
        Ok(())
    }

    /// Frees what the clients had on a GPU that sleeps, and starts their bookkeeping over.
    fn release_clients(&mut self) -> Result<(), FwError> {
        for slot in &mut self.slots {
            slot.work = None;
            slot.trace = None;
            while let Some(&pa) = slot.scratch.last() {
                self.ram.free_page_16k(pa)?;
                slot.scratch.pop();
            }
            *slot = RenderSlot::default();
        }
        self.entry.forget(&mut self.ram)?;
        self.bulk.forget(&mut self.ram)?;
        for backing in self.allocations.values_mut() {
            while let Some(&pa) = backing.pages.last() {
                self.ram.free_page_16k(pa)?;
                backing.pages.pop();
            }
        }
        self.allocations.clear();
        self.deferred.clear();
        self.kick = None;
        self.replies.clear();
        self.control_kick = false;
        self.compute = Default::default();
        self.compute_arena = Default::default();
        self.retired_passes.clear();
        (self.sequence, self.next_slot, self.rendered) = (0, 0, false);
        (self.tlb_dirty, self.settling, self.suspect) = (false, false, None);
        (self.entry, self.bulk) = Self::command_pools();
        (self.data, self.code, self.index) = Self::heaps();
        Ok(())
    }

    fn command_pools() -> (CommandPool, CommandPool) {
        (CommandPool::new(UAT_PAGE_SIZE, ENTRY_END, ENTRY_CHUNK), CommandPool::new(ENTRY_END, INDEX - EXEC, BULK_CHUNK))
    }

    fn heaps() -> (Heap, Heap, Heap) {
        (Heap::new(DATA, 0x70_0000_0000), Heap::new(CODE, EXEC + (1 << 32)), Heap::new(INDEX, CODE))
    }

    /// Quiesce before giving the board back to the caller. A fault can leave
    /// stamps permanently short. Only confirmed AP quiesce and IOP sleep can
    /// then make the old translations safe to discard. A failed transition
    /// retains all allocations and can be retried.
    pub fn shutdown(&mut self) -> Result<(), FwError> {
        if self.guest_queues != 0 { return Err(FwError::WorkStillPending); }
        if self.session.state() == AgxSessionState::Running {
            for _ in 0..=self.drain_polls {
                match self.ready() {
                    Ok(true) if !self.compute_busy() => break,
                    Ok(_) => self.transport.poll_wait(),
                    Err(FwError::GpuFault(_) | FwError::GpuTimeout) => break,
                    Err(e) => return Err(e),
                }
            }
            if self.session.state() == AgxSessionState::Running && self.has_pending() {
                return Err(FwError::WorkStillPending);
            }
        }
        self.session.quiesce(&mut self.transport, &self.mmio, &mut self.ram, &mut self.uat,
            &QuiesceDrainTarget::default(), Some(&self.snapshot), &[])?;
        self.release_clients()
    }

    pub(super) fn map_scanout(&mut self, fb: AgxFramebuffer) -> Result<(), String> {
        let size = fb.bytes();
        let end = fb.gpu_va.checked_add(size).filter(|&v| v <= EXEC).ok_or("scanout exceeds the PBE aperture")?;
        if fb.gpu_va < 2*UAT_PAGE_SIZE || (fb.gpu_va < CONTEXT_BASE+(1<<32) && end > CONTEXT_BASE)
            || (fb.gpu_va < 0x73_0000_0000 && end > 0x70_0000_0000) {
            return Err("scanout overlaps a reserved GPU window".into());
        }
        self.uat.map_range(&mut self.ram, ASID, fb.gpu_va, fb.pa, size, UatMapFlags::GPU_SHARED_RW).map_err(error)?;
        self.data.exclude(fb.gpu_va, end);
        self.linear.insert(fb.gpu_va, (fb.pa, size));
        self.uat.invalidate_tlb(&self.ram, ASID).map_err(error)
    }

    /// Drop the GPU mapping of a scanout buffer a mode switch retired. The display keeps its pages.
    pub(super) fn unmap_scanout(&mut self, fb: AgxFramebuffer) -> Result<(), String> {
        self.uat.unmap_range(&mut self.ram, ASID, fb.gpu_va, fb.bytes()).map_err(error)?;
        self.linear.remove(&fb.gpu_va);
        Ok(())
    }

    pub(super) fn alloc_screen(&mut self, bytes: u64) -> Result<ScreenPages, String> {
        if self.session.state() != AgxSessionState::Running { return Err(error(FwError::InvalidState)); }
        let range = self.data.take(bytes)?;
        let mapped = self.ram.alloc_contiguous(range.size).map_err(error).and_then(|pa| {
            self.uat.map_range(&mut self.ram, ASID, range.va, pa, range.size, UatMapFlags::GPU_SHARED_RW).map_err(|e| {
                // A failed map leaves nothing mapped.
                self.ram.free_contiguous(pa).map_or_else(error, |()| error(e))
            })?;
            Ok(pa)
        });
        match mapped {
            Ok(pa) => {
                self.linear.insert(range.va, (pa, range.size));
                Ok(ScreenPages { range, pa })
            }
            Err(e) => { self.data.release(range); Err(e) }
        }
    }

    /// Give back a screen no pass in flight touches and no encoder reads.
    pub(super) fn free_screen(&mut self, pages: ScreenPages) -> Result<(), String> {
        // A device shut down has dropped its mappings.
        if self.session.state() == AgxSessionState::Running {
            self.uat.unmap_range(&mut self.ram, ASID, pages.range.va, pages.range.size).map_err(error)?;
            self.data.release(pages.range);
        }
        self.linear.remove(&pages.range.va);
        self.ram.free_contiguous(pages.pa).map_err(error)
    }

    pub(super) fn reserve(&mut self, bytes: u64, space: Space) -> Result<Allocation, String> {
        if self.session.state() != AgxSessionState::Running { return Err(error(FwError::InvalidState)); }
        self.collect_drops().map_err(error)?;
        let executable = space == Space::Code;
        let heap = match space { Space::Data => &mut self.data, Space::Code => &mut self.code, Space::Index => &mut self.index };
        let a = heap.take(bytes)?;
        let flags = if executable { UatMapFlags::GPU_SHARED_RO } else { UatMapFlags::GPU_SHARED_RW };
        let backing = self.allocations.entry(a.va).or_default();
        let result = (|| -> Result<(), FwError> {
            for off in (0..a.size).step_by(UAT_PAGE_SIZE as usize) {
                let pa = self.ram.alloc_page_16k()?;
                backing.pages.push(pa);
                for (i, slot) in [ASID, COMPUTE_ASID].into_iter().enumerate() {
                    if executable && slot == COMPUTE_ASID { break; }
                    self.uat.map_range(&mut self.ram, slot, a.va + off, pa, UAT_PAGE_SIZE, flags)?;
                    backing.mapped[i] += UAT_PAGE_SIZE;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            // No submission has seen this VA. Roll back even a partial pair.
            self.unmap(a.va).map_err(error)?;
            self.heap(a.va).release(a);
            return Err(error(e));
        }
        Ok(a)
    }

    fn heap(&mut self, va: u64) -> &mut Heap {
        if va >= CODE { &mut self.code } else if va >= INDEX { &mut self.index } else { &mut self.data }
    }

    /// Map the pages of the allocation at `base` once more, at a fresh data VA in both client
    /// roots, without copying. The pages stay until this import and every other holder are
    /// reclaimed. NEEDS-PROBE: that GPU caches order a pass writing through one alias before a
    /// later pass reading through the other, as they do for one VA.
    pub(super) fn import(&mut self, base: u64) -> Result<Allocation, String> {
        if self.session.state() != AgxSessionState::Running { return Err(error(FwError::InvalidState)); }
        let pages = match self.allocations.get(&base) {
            Some(b) if b.owner.is_none() && !b.pages.is_empty() => b.pages.len() as u64,
            _ => return Err(error(FwError::InvalidGpuVa(base))),
        };
        let a = self.data.take(pages * UAT_PAGE_SIZE)?;
        let frames = &self.allocations[&base].pages;
        let mut mapped = [0; 2];
        let result = (|| -> Result<(), FwError> {
            for (i, &pa) in frames.iter().enumerate() {
                for (slot, size) in [ASID, COMPUTE_ASID].into_iter().zip(&mut mapped) {
                    self.uat.map_range(&mut self.ram, slot, a.va + i as u64 * UAT_PAGE_SIZE, pa, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RW)?;
                    *size += UAT_PAGE_SIZE;
                }
            }
            Ok(())
        })();
        self.allocations.get_mut(&base).unwrap().imports += 1;
        self.allocations.insert(a.va, Backing { mapped, owner: Some(base), ..Default::default() });
        if let Err(e) = result {
            // No submission has seen this VA. Roll back even a partial pair.
            self.reclaim(a.va).map_err(error)?;
            return Err(error(e));
        }
        Ok(a)
    }

    /// The base of the allocation that owns the pages `va`'s allocation maps: its own, except for
    /// an import.
    pub(super) fn owner(&self, va: u64) -> u64 {
        self.allocations.get(&va).and_then(|b| b.owner).unwrap_or(va)
    }

    /// The two client roots map the same physical frames at the same VA.
    /// The last clone's drop retires on the next service turn. Shutdown
    /// revokes all leases, even if a later boot recycles the same VA.
    pub fn alloc_unified_pages(&mut self, bytes: u64) -> Result<UnifiedPages, String> {
        if bytes == 0 { return Err("empty AGX allocation".into()); }
        let a = self.reserve(bytes, Space::Data)?;
        let lease = Arc::new(Lease { va: a.va, bytes, released: self.released.clone() });
        self.allocations.get_mut(&a.va).unwrap().lease = Some(Arc::downgrade(&lease));
        Ok(UnifiedPages(lease))
    }

    fn backing(&self, pages: &UnifiedPages) -> Result<&Backing, FwError> {
        self.allocations.get(&pages.agx_va()).filter(|b|
            b.lease.as_ref().is_some_and(|w| w.as_ptr() == Arc::as_ptr(&pages.0)))
            .ok_or(FwError::InvalidGpuVa(pages.agx_va()))
    }

    /// Transfer the exact 16 KiB frames without copying. No CPU-contiguous
    /// mapping or external DMA coherency is assumed. The exclusive device
    /// borrow prevents another submission during the handoff.
    pub fn with_unified_pages<V>(&mut self, pages: &UnifiedPages,
        access: impl FnOnce(UnifiedMapping<'_>) -> V) -> Result<V, FwError>
    {
        if !self.ready()? || self.compute_busy() { return Err(FwError::WorkStillPending); }
        self.backing(pages)?;
        let frames = &self.allocations[&pages.agx_va()].pages;
        for &pa in frames { self.ram.clean_invalidate(pa, UAT_PAGE_SIZE as usize); }
        let result = access(UnifiedMapping { agx_va: pages.agx_va(), phys_pages: frames, bytes: pages.byte_len() });
        for &pa in frames { self.ram.clean_invalidate(pa, UAT_PAGE_SIZE as usize); }
        self.ram.dsb_sy();
        Ok(result)
    }

    fn collect_drops(&mut self) -> Result<(), FwError> {
        if self.released.swap(false, Ordering::Acquire) {
            let dropped: Vec<_> = self.allocations.iter_mut().filter_map(|(&va, backing)| {
                if backing.lease.as_ref()?.strong_count() != 0 { return None; }
                backing.lease = None;
                Some(va)
            }).collect();
            for va in dropped { self.release_resource(va)?; }
        }
        Ok(())
    }

    pub(super) fn release_resource(&mut self, va: u64) -> Result<(), FwError> {
        let backing = self.allocations.get(&va).ok_or(FwError::InvalidGpuVa(va))?;
        if backing.lease.is_some() { return Err(FwError::InvalidState); }
        let mut waiting = if self.render_idle() { 0 } else { RENDER_BIT };
        for (i, lane) in self.compute.iter().enumerate() {
            if lane.pending.is_some() { waiting |= 1 << i; }
        }
        if waiting == 0 { return self.reclaim(va); }
        self.deferred.push((va, waiting, self.sequence.wrapping_mul(0x100)));
        Ok(())
    }

    fn retired(&mut self, lanes: u8) -> Result<(), FwError> {
        let mut i = 0;
        while i < self.deferred.len() {
            let (va, mut waiting, stamp) = self.deferred[i];
            waiting &= !(lanes & !RENDER_BIT);
            if self.stamp_retired(stamp) { waiting &= !RENDER_BIT; }
            self.deferred[i].1 = waiting;
            if waiting == 0 {
                self.reclaim(va)?;
                self.deferred.swap_remove(i);
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    fn reclaim(&mut self, va: u64) -> Result<(), FwError> {
        let base = self.owner(va);
        let size = self.allocations.get(&base).ok_or(FwError::InvalidGpuVa(va))?.pages.len() as u64 * UAT_PAGE_SIZE;
        self.unmap(va)?;
        if va != base {
            // An import gives back its own VA. The pages go with the last of their holders.
            self.heap(va).release(Allocation { va, size });
            let frames = self.allocations.get_mut(&base).ok_or(FwError::InvalidState)?;
            frames.imports -= 1;
            // An owner reclaimed before its imports is left unmapped, holding the pages.
            if frames.imports != 0 || frames.mapped != [0, 0] { return Ok(()); }
            self.unmap(base)?;
        } else if self.allocations.contains_key(&va) {
            // Imports still map the pages. The range stays reserved, so its base, their hazard
            // key, names no other allocation.
            return Ok(());
        }
        self.heap(base).release(Allocation { va: base, size });
        Ok(())
    }

    fn unmap(&mut self, va: u64) -> Result<(), FwError> {
        let backing = self.allocations.get_mut(&va).ok_or(FwError::InvalidState)?;
        // unmap_range cleans PTEs and completes range TLBI before returning.
        for (slot, size) in [ASID, COMPUTE_ASID].into_iter().zip(&mut backing.mapped) {
            if *size != 0 {
                self.uat.unmap_range(&mut self.ram, slot, va, *size)?;
                *size = 0;
            }
        }
        if backing.imports != 0 { return Ok(()); }
        while let Some(&pa) = backing.pages.last() {
            self.ram.free_page_16k(pa)?;
            backing.pages.pop();
        }
        self.allocations.remove(&va);
        Ok(())
    }

    pub(super) fn write(&mut self, va: u64, bytes: &[u8]) -> Result<(), String> {
        self.uat.write_virtual(&mut self.ram, Some(ASID), va, bytes).map_err(error)
    }

    /// Read GPU-written bytes once the writing pass retired.
    pub(super) fn read(&mut self, mut va: u64, mut dst: &mut [u8]) -> Result<(), String> {
        while !dst.is_empty() {
            let pa = self.uat.resolve(&self.ram, Some(ASID), va).map_err(error)?;
            let n = dst.len().min((UAT_PAGE_SIZE - (va & (UAT_PAGE_SIZE - 1))) as usize);
            self.ram.invalidate_range(pa, n);
            self.ram.read_bytes(pa, &mut dst[..n]).map_err(error)?;
            dst = &mut dst[n..];
            va += n as u64;
        }
        Ok(())
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.render_idle() || self.kick.is_some() || self.control_kick || !self.replies.is_empty()
            || self.compute_busy() || self.released.load(Ordering::Acquire)
    }

    fn render_idle(&self) -> bool { self.slots.iter().all(|s| s.work.is_none()) }

    fn compute_busy(&self) -> bool {
        self.compute.iter().any(|lane| lane.pending.is_some())
    }

    pub fn set_trace_sink(&mut self, sink: GpuSink) { self.trace_sink = Some(sink); }

    /// Something no interrupt may announce: a doorbell the ASC inbox refused, or a pass that ended
    /// and whose slot the firmware is about to give back.
    pub(super) fn needs_poll(&self) -> bool { self.kick.is_some() || self.control_kick || self.settling }

    /// Whose pass the last fault or timeout found the GPU on.
    pub(super) fn suspect(&self) -> Option<Suspect> { self.suspect }

    /// None when the fault registers name another VM, or nothing rendered.
    fn find_suspect(&self, failure: &FwError) -> Option<Suspect> {
        if matches!(failure, FwError::GpuFault(Some(f)) if f.valid && f.vm_slot != ASID) { return None; }
        let passes = || self.slots.iter().enumerate().filter_map(|(slot, s)| Some((slot, s.work.as_ref()?)));
        let (slot, work) = passes().max_by_key(|(_, w)| self.last_stamp().wrapping_sub(w.stamp))?;
        Some(Suspect { session: work.session, slot, stamp: work.stamp, in_flight: passes().count(),
            age_ns: super::mono_now_ns().saturating_sub(work.submit_ns) })
    }

    /// No pass has retired for `stall_ns` with one in flight all that time.
    fn stalled(&self) -> bool {
        self.slots.iter().filter_map(|s| s.work.as_ref()).map(|w| w.submit_ns).min()
            .is_some_and(|since| super::mono_now_ns().saturating_sub(since.max(self.last_done_ns)) >= self.stall_ns)
    }

    /// The fragment stamp of the latest published pass.
    pub(super) fn last_stamp(&self) -> u32 { self.sequence.wrapping_mul(0x100) }

    /// Whether every pass up to and including the one that published `stamp` has retired.
    pub(super) fn stamp_retired(&self, stamp: u32) -> bool {
        self.slots.iter().filter_map(|s| s.work.as_ref()).all(|w| !is_stamp_reached(stamp, w.stamp))
    }

    /// True once all render work and doorbells are done.
    pub(super) fn ready(&mut self) -> Result<bool, FwError> {
        self.service()?;
        Ok(self.render_idle() && self.kick.is_none() && !self.control_kick && self.replies.is_empty())
    }

    /// Handle firmware events, replies and doorbells, then retire every render slot that finished.
    pub(super) fn service(&mut self) -> Result<(), FwError> {
        let result = self.turn();
        if let Err(e @ (FwError::GpuFault(_) | FwError::GpuTimeout)) = &result { self.suspect = self.find_suspect(e); }
        result
    }

    fn turn(&mut self) -> Result<(), FwError> {
        if self.session.state() != AgxSessionState::Running { return Err(FwError::InvalidState); }
        self.collect_drops()?;
        let now = clock_ns();
        for slot in &mut self.slots {
            let (Some(trace), Some(work)) = (slot.trace.as_mut(), slot.work.as_ref()) else { continue };
            trace.poll(now);
            for (stage, p) in work.lanes.iter().enumerate() {
                trace.observe(stage, || {
                    let pa = self.uat.resolve(&self.ram, None, p.driver_stamp).ok()?;
                    Some(is_stamp_reached(self.ram.read_u32(pa).ok()?, p.target))
                });
            }
        }
        let busy = FwError::Memory(apple_agx::AgxMemError::Busy);
        // A full ASC inbox must not starve RX, including requests that
        // unblock the very work whose doorbell is waiting for space.
        self.transport.recv_ep(EP_DOORBELL)?;
        let mut requests = Vec::new();
        let handle = |event| {
            if matches!(event, G16Event::Grow { .. } | G16Event::MemoryLimit { .. }) {
                requests.push(event);
            }
            Ok(())
        };
        if let Some(trace) = self.slots.iter().filter_map(|s| s.trace.as_ref()).next() {
            self.session.service_events_with_stats(&self.uat, &mut self.ram, &self.mmio, handle,
                |header| trace.stats(header))?;
        } else {
            self.session.service_events(&self.uat, &mut self.ram, &self.mmio, handle)?;
        }
        for event in requests {
            // The context worker owns its TVB. Never allocate its growth
            // under the display lock or resume the compositor for a guest.
            if let G16Event::Grow { slot, .. } = event {
                if let Some(requests) = self.guest_growth.get_mut(&slot) {
                    requests.push_back(event);
                    continue;
                }
            }
            let mut queue = QUEUE;
            if let G16Event::MemoryLimit { event, .. } = event {
                if (44..128).contains(&event) {
                    let index = (event - 32) / 3;
                    if self.guest_queues & (1 << index) == 0 { continue; }
                    queue = gpu_exec::queue_base(index as u8);
                }
            }
            let grown = match event {
                G16Event::Grow { slot, .. } if slot == self.tvb.slot => {
                    self.tvb.grow(&mut self.uat, &mut self.ram)?
                }
                _ => false,
            };
            if let Some(reply) = event.growth_reply(grown).or_else(|| event.partial_reply(queue + 0xc000)) {
                self.replies.push_back(reply);
            }
        }
        while let Some(reply) = self.replies.front() {
            match reply.publish(&self.uat, &mut self.ram, &self.mmio) {
                Err(FwError::Ring(RingError::Full)) => break,
                result => result?,
            }
            self.control_kick = true;
            self.replies.pop_front();
        }
        if self.control_kick {
            match self.transport.send_ep(EP_DOORBELL, MSG_DEVICE_CONTROL_KICK) {
                Err(e) if e == busy => {}
                result => { result?; self.control_kick = false; }
            }
        }
        if let Some(kick) = &mut self.kick {
            // Any answer but a busy inbox ends the doorbell: a failed one is never sent again.
            match kick.kick(&mut self.transport) {
                Err(e) if e == busy => {}
                result => { self.kick = None; result?; }
            }
        }
        // Render retirement never waits for compute.
        self.poll_compute()?;
        let mut retired = false;
        self.settling = false;
        for i in 0..RENDER_SLOTS {
            let Some(work) = &self.slots[i].work else { continue };
            let mut done = true;
            for p in &work.lanes {
                if !p.lane.retired(&self.ram, &self.mmio, &self.uat, p.driver_stamp, p.target,
                    p.notifier, p.shared_notifier, p.total, true)? { done = false; break; }
            }
            if !done {
                self.settling |= work.lanes[1].lane.stamped(&self.ram, &self.uat, work.stamp)?;
                continue;
            }
            let slot = &mut self.slots[i];
            let work = slot.work.take().unwrap();
            if let Some(trace) = slot.trace.take() { trace.retired(clock_ns()); }
            let done_ns = super::mono_now_ns().max(1);
            self.retired_passes.push((work.ticket, PassTiming { submit_ns: work.submit_ns, done_ns,
                gpu_ns: done_ns.saturating_sub(work.submit_ns).max(1),
                busy_ns: done_ns.saturating_sub(work.submit_ns.max(self.last_done_ns)) }));
            self.last_done_ns = done_ns;
            for c in slot.chunks.drain(..) {
                let pool = if c.off < ENTRY_END { &mut self.entry } else { &mut self.bulk };
                pool.give(&mut self.uat, &mut self.ram, c)?;
            }
            retired = true;
        }
        if retired {
            self.retired(RENDER_BIT)?;
            let busy = self.slots.iter().filter(|s| s.work.is_some()).count();
            // Keep a few spare chunks per pass in flight. The rest go back to RAM.
            self.entry.trim(&mut self.uat, &mut self.ram, 4 * busy.max(1))?;
            self.bulk.trim(&mut self.uat, &mut self.ram, 4 * busy.max(1))?;
        }
        if self.stalled() {
            self.session.fail();
            return Err(FwError::GpuTimeout);
        }
        Ok(())
    }

    /// `(ticket, timing)` of the passes retired since the last call.
    pub(super) fn take_retired(&mut self) -> std::vec::Drain<'_, (u64, PassTiming)> {
        self.retired_passes.drain(..)
    }

    pub(super) fn channel_space(&self) -> Result<bool, FwError> {
        self.channels_available(PRIORITY, &[1, 0])
    }

    fn channels_available(&self, priority: u8, stages: &[u8]) -> Result<bool, FwError> {
        for &stage in stages {
            let channel = TxChannel::work(priority, stage)?;
            let [read,done,tail] = channel.cursors(&self.mmio);
            if [read,done,tail].iter().any(|&v| v >= 256) { return Err(RingError::CorruptIndices.into()); }
            if (tail+256-done)%256 >= 64 { return Ok(false); }
        }
        Ok(true)
    }

    /// Publish one pass to the next render slot. A pass whose inputs a pass in flight produces,
    /// or whose target one reads, waits in the firmware on that pass's fragment stamp (`after`).
    /// Anything but a stamp leaves it with the caller. A shortage of memory is no fault of the
    /// GPU's: the queue stays up.
    pub(super) fn submit(&mut self, pass: &mut RecordedPass, after: Option<u32>, session: u32, ticket: u64) -> Result<Submitted, String> {
        let index = self.next_slot;
        if self.kick.is_some() || self.slots[index].work.is_some() || !self.channel_space().map_err(error)? {
            return Ok(Submitted::Later);
        }
        let begin = if pass.trace.is_some() { clock_ns() } else { 0 };
        let mut prepared = self.prepare(index, pass);
        if prepared.as_ref().is_err_and(out_of_memory) {
            self.release_spares(Some(index)).map_err(error)?;
            prepared = self.prepare(index, pass);
        }
        let scratch = match prepared {
            Ok(scratch) => scratch,
            Err(e) if out_of_memory(&e) => {
                return Ok(if self.render_idle() { Submitted::NoMemory } else { Submitted::Later });
            }
            Err(e) => return Err(error(e)),
        };
        let stamp = self.publish(index, pass, scratch, after, session, ticket)?;
        if let Some(mut trace) = pass.trace.take() {
            trace.submitted(u64::from(self.sequence), 0, 1, pass, begin, clock_ns(), self.kick.is_some());
            self.slots[index].trace = Some(trace);
        }
        self.next_slot = (index + 1) % RENDER_SLOTS;
        Ok(Submitted::Stamp(stamp))
    }

    /// Give back the memory kept only for speed: idle command chunks, and the scratch of every
    /// idle slot but `keep`.
    fn release_spares(&mut self, keep: Option<usize>) -> Result<(), FwError> {
        self.entry.trim(&mut self.uat, &mut self.ram, 0)?;
        self.bulk.trim(&mut self.uat, &mut self.ram, 0)?;
        for index in 0..RENDER_SLOTS {
            if Some(index) != keep && self.slots[index].work.is_none() { self.trim_scratch(index, 0)?; }
        }
        Ok(())
    }

    /// Shrink an idle slot's scratch to its first `pages` pages.
    fn trim_scratch(&mut self, index: usize, pages: usize) -> Result<(), FwError> {
        let scratch = &mut self.slots[index].scratch;
        if scratch.len() <= pages { return Ok(()); }
        let va = SCRATCH + index as u64 * SCRATCH_STRIDE + pages as u64 * UAT_PAGE_SIZE;
        self.uat.unmap_range(&mut self.ram, ASID, va, (scratch.len() - pages) as u64 * UAT_PAGE_SIZE)?;
        for pa in scratch.drain(pages..) { self.ram.free_page_16k(pa)?; }
        Ok(())
    }

    fn prepare(&mut self, index: usize, pass: &RecordedPass) -> Result<RenderScratch, FwError> {
        for seg in &pass.segments {
            self.uat.write_virtual(&mut self.ram, Some(ASID), COMMANDS + seg.chunk.off, &seg.bytes)?;
        }
        let base = SCRATCH + index as u64 * SCRATCH_STRIDE;
        let scratch = RenderScratch::plan(&pass.render, base, (32,32), pass.sample_bytes, 1, 1).map_err(|_| FwError::InvalidState)?;
        let size = scratch.meta + 0x14000 - base;
        if size > SCRATCH_STRIDE { return Err(FwError::BufferTooSmall { needed: size as usize, got: SCRATCH_STRIDE as usize }); }
        let slot = &mut self.slots[index];
        slot.scratch_peak = slot.scratch_peak.max(size);
        slot.uses += 1;
        if slot.uses >= SCRATCH_WINDOW {
            // High-water reclamation: the idle slot gives back what its recent passes never used.
            let keep = slot.scratch_peak.div_ceil(UAT_PAGE_SIZE) as usize;
            slot.uses = 0;
            slot.scratch_peak = size;
            if slot.scratch.len() > 2 * keep { self.trim_scratch(index, keep)?; }
        }
        while (self.slots[index].scratch.len() as u64 * UAT_PAGE_SIZE) < size {
            let va = base + self.slots[index].scratch.len() as u64 * UAT_PAGE_SIZE;
            let pa = self.ram.alloc_page_16k()?;
            if let Err(e) = self.uat.map_range(&mut self.ram, ASID, va, pa, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RW) {
                self.ram.free_page_16k(pa)?;
                return Err(e.into());
            }
            self.slots[index].scratch.push(pa);
            self.tlb_dirty = true;
        }
        if std::mem::take(&mut self.tlb_dirty) {
            self.uat.invalidate_tlb(&self.ram, ASID)?;
        }
        Ok(scratch)
    }

    fn publish(&mut self, index: usize, pass: &mut RecordedPass, scratch: RenderScratch, after: Option<u32>,
        session: u32, ticket: u64) -> Result<u32, String>
    {
        let work_va = RENDER_WORK + index as u64 * RENDER_SLOT_BYTES as u64;
        // Firmware writes the status and heap metadata during every pass.
        static ZERO_PAGE: [u8; UAT_PAGE_SIZE as usize] = [0; UAT_PAGE_SIZE as usize];
        for i in 0..5 { self.write(scratch.meta + i*UAT_PAGE_SIZE, &ZERO_PAGE)?; }
        self.write(scratch.meta + 0x10600, &0x0000_035b_6000_0000u64.to_le_bytes())?;
        let first = !self.rendered;
        let counter = self.sequence.wrapping_add(1);
        let stamp = counter.wrapping_mul(0x100);
        let tiling = WorkLane { queue: QUEUE, counter, stamp: stamp.wrapping_add(0xb00), event: 32, uuid: 41 };
        let fragment = WorkLane { queue: QUEUE + 0xc000, counter, stamp, event: 33, uuid: 42 };
        // Same-queue stamps are monotonic: one wait on the newest producer covers older ones.
        let dep = after.filter(|&s| !self.stamp_retired(s)).map(|value|
            FwDependency { stamp_va: fragment.firmware_stamp(), value, event: u32::from(fragment.event) });
        let work = RenderWork { va: work_va, context: ASID, scene: index as u8, tiling, fragment, msaa_ctrl: 0x88,
            support: self.pool.support, dbias: pass.dbias, oclqry: 0, aux_flags: 0, depth_clear: pass.depth_clear,
            stencil_clear: pass.stencil_clear, depth: pass.depth, stencil: pass.stencil,
            ta_deps: [dep, None], frag_deps: [None, None],
            sampler_heap: pass.samplers, sampler_count: pass.sampler_count, timestamps: [0;2] };
        let slot = &mut self.slot_bytes;
        slot.fill(0);
        work.encode_commands(slot, &self.tvb, &scratch, &pass.render, first).map_err(error)?;
        // Preserve firmware notifier links (+0x214..+0x224, +0x228..+0x300) when reusing the slot.
        if !self.slots[index].initialized {
            self.uat.write_virtual(&mut self.ram, None, work_va, &slot[..]).map_err(error)?;
        } else {
            for (start, end) in [(0, 0x214), (0x224, 0x228), (0x300, RENDER_SLOT_BYTES)] {
                self.uat.write_virtual(&mut self.ram, None, work_va + start as u64, &slot[start..end]).map_err(error)?;
            }
        }
        self.pool.advance(&self.uat, &mut self.ram).map_err(error)?;
        self.tvb.advance(&self.uat, &mut self.ram).map_err(error)?;
        let (ta, frag) = (work.tiling_items(first), work.fragment_items());
        let published = publish_work(&mut self.ram, &self.mmio, &self.uat, PRIORITY, [
            Some(LaneSubmission { queue: tiling.queue, tag: counter.into(), event: tiling.event, first_use: first,
                items: ta.as_slice() }),
            Some(LaneSubmission { queue: fragment.queue, tag: counter.into(), event: fragment.event, first_use: first,
                items: frag.as_slice() }), None]).map_err(error)?;
        let shared_notifier = work_va + 0x200;
        let pending = |stage: usize, lane: WorkLane| PendingWork { lane: published.lanes[stage].unwrap(),
            driver_stamp: work_va + 0x18000 + stage as u64 * 64, target: lane.stamp, notifier: work_va + 0x200,
            shared_notifier, total: 2, render: true };
        let lanes = [pending(0, tiling), pending(1, fragment)];
        self.slots[index].work = Some(InFlight { lanes, stamp, ticket, session,
            submit_ns: super::mono_now_ns().max(1) });
        self.slots[index].chunks.extend(self.pass_scratch.reclaim(pass));
        self.slots[index].initialized = true;
        self.sequence = counter;
        self.rendered = true;
        self.kick = Some(published);
        match self.kick.as_mut().unwrap().kick(&mut self.transport) {
            Err(FwError::Memory(apple_agx::AgxMemError::Busy)) => return Ok(stamp),
            result => { self.kick = None; result.map_err(error)?; }
        }
        Ok(stamp)
    }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport> CommandSpace for AgxDevice<M, R, T> {
    fn chunk(&mut self, entry: bool, bytes: u64) -> Result<Chunk, String> {
        if self.session.state() != AgxSessionState::Running { return Err(error(FwError::InvalidState)); }
        let take = |d: &mut Self| {
            let pool = if entry { &mut d.entry } else { &mut d.bulk };
            pool.take(&mut d.uat, &mut d.ram, bytes)
        };
        let mut taken = take(self);
        if taken.as_ref().is_err_and(out_of_memory) {
            self.release_spares(None).map_err(error)?;
            taken = take(self);
        }
        let (chunk, mapped) = taken.map_err(error)?;
        self.tlb_dirty |= mapped;
        Ok(chunk)
    }

    fn recycle(&mut self, chunks: Vec<Chunk>) -> Result<(), String> {
        for c in chunks {
            let pool = if c.off < ENTRY_END { &mut self.entry } else { &mut self.bulk };
            pool.give(&mut self.uat, &mut self.ram, c).map_err(error)?;
        }
        Ok(())
    }

    fn scratch(&mut self) -> &mut PassScratch { &mut self.pass_scratch }
}
