// SPDX-License-Identifier: MIT OR Apache-2.0
//! A Venus worker owns its UAT roots, work slots and low-priority firmware
//! queue. Only publication and completion checks share the renderer lock.
//! Layout and retirement rules: docs/hw-specs/apple-m4-agx-g16g.md §§2–4.
#![forbid(unsafe_code)]

use super::*;
use crate::{backend::Shared, AgxScanoutTarget};
use crate::pass::IndexSource;
use apple_agx::{AgxMemError, apple9::{desc::*, isa::Apple9Program, payload::build_apple9_compute_launch}};
use makepad_os_agx_isa::{AgxArch, AgxDrawBinary, gpu_exec::*};
use makepad_shader::shader_ir_compute::ComputeLayout;
use std::sync::{Mutex, atomic::AtomicU64};
use std::time::{Duration, Instant};

type Result<T, E = GpuError> = std::result::Result<T, E>;
const LOW: u8 = WorkClass::Background.priority();
// DeviceBase::Uniform plus a u32 index scaled by at most 16 and a
// 16-bit byte displacement cannot reach work aliases or private pools.
const START: u64 = 0x30_0000_0000;
const END: u64 = 0x50_0000_0000;
// In a unified-memory context, private pages stay mapped in the lower
// half for reuse. The upper half can only contain imported frames.
const SHARED: u64 = START + (END - START) / 2;
const _: () = assert!(START - (CONTEXT_BASE + (1 << 32)) > (1 << 36) + 65536
    && 0x70_0000_0000 - END > (1 << 36) + 65536);
// Never race a guest bind with another guest's TTBAT restore. Neither the
// display nor a submission takes this lock.
static BIND: Mutex<()> = Mutex::new(());

// Separate 32 MiB L3 subtrees so one teardown cannot detach another queue.
pub(super) fn queue_base(queue: u8) -> u64 { QUEUE + (u64::from(queue) << 25) }

fn lost() -> GpuError { GpuError::ContextLost(Fault::Lost) }

fn fault(e: FwError) -> GpuError {
    match e {
        FwError::Memory(AgxMemError::OutOfMemory) | FwError::Uat(UatError::Memory(AgxMemError::OutOfMemory)) =>
            GpuError::OutOfMemory,
        FwError::GpuTimeout | FwError::Timeout => GpuError::ContextLost(Fault::Timeout),
        _ => lost(),
    }
}

/// Keep long page walks, memory clears and shader uploads off the WM's
/// critical section. Each call only borrows the common DMA transport for
/// one operation on at most one page.
struct Ram<M,R,T,S> {
    shared: Arc<Shared<M,R,T,S>>,
    cap: u64,
    used: Arc<AtomicU64>,
    owned: u64,
    /// The boot of the device this context lives on.
    generation: u32,
}

impl<M,R: UatMemory,T,S> Ram<M,R,T,S> {
    /// The device restarted: the roots and queues in use there are not this context's.
    fn outlived(&self) -> bool { self.shared.core().device.generation != self.generation }

    fn current<V>(&self, access: impl FnOnce(&mut R) -> Result<V, AgxMemError>) -> Result<V, AgxMemError> {
        let mut core = self.shared.core();
        if core.device.generation != self.generation { return Err(AgxMemError::Fault); }
        access(&mut core.device.ram)
    }
}

impl<M,R: UatMemory,T,S> UatBarrierOps for Ram<M,R,T,S> {
    fn dc_cvac(&self, pa: u64) { self.shared.core().device.ram.dc_cvac(pa); }
    fn dsb_oshst(&self) { self.shared.core().device.ram.dsb_oshst(); }
    fn dsb_osh(&self) { self.shared.core().device.ram.dsb_osh(); }
    fn isb(&self) { self.shared.core().device.ram.isb(); }
    fn aside1os(&self, v: u64) { self.shared.core().device.ram.aside1os(v); }
    fn vae1os(&self, v: u64) { self.shared.core().device.ram.vae1os(v); }
    fn vaae1os(&self, v: u64) { self.shared.core().device.ram.vaae1os(v); }
}

impl<M,R: UatMemory,T,S> UatMemory for Ram<M,R,T,S> {
    fn alloc_page_16k(&mut self) -> Result<u64, AgxMemError> {
        self.used.try_update(Ordering::AcqRel, Ordering::Acquire, |n|
            n.checked_add(UAT_PAGE_SIZE).filter(|&bytes| bytes <= self.cap))
            .map_err(|_| AgxMemError::OutOfMemory)?;
        let result = self.current(|ram| ram.alloc_page_16k());
        if result.is_ok() { self.owned += UAT_PAGE_SIZE; }
        else { self.used.fetch_sub(UAT_PAGE_SIZE, Ordering::AcqRel); }
        result
    }
    fn free_page_16k(&mut self, pa: u64) -> Result<(), AgxMemError> {
        self.shared.core().device.ram.free_page_16k(pa)?;
        self.used.fetch_sub(UAT_PAGE_SIZE, Ordering::AcqRel);
        self.owned -= UAT_PAGE_SIZE;
        Ok(())
    }
    fn read_bytes(&self, pa: u64, dst: &mut [u8]) -> Result<(), AgxMemError> {
        self.current(|ram| ram.read_bytes(pa, dst))
    }
    fn write_bytes(&mut self, pa: u64, src: &[u8]) -> Result<(), AgxMemError> {
        self.current(|ram| ram.write_bytes(pa, src))
    }
    fn clean_invalidate(&mut self, pa: u64, len: usize) { self.shared.core().device.ram.clean_invalidate(pa, len); }
    fn invalidate_range(&mut self, pa: u64, len: usize) { self.shared.core().device.ram.invalidate_range(pa, len); }
    fn dsb_sy(&self) { self.shared.core().device.ram.dsb_sy(); }
}

struct Kernel {
    program: Apple9Program,
    offsets: Vec<(usize, u32)>,
    uniform: usize,
    local: [u32; 3],
}

struct Buffer {
    mem: GpuMem,
    visible: bool,
}

type Read = Box<dyn Fn(u64, &mut [u8]) -> bool + Send>;
type Write = Box<dyn Fn(u64, &[u8]) -> bool + Send>;
type Pinned = (Vec<u64>, Read, Write);

struct Mapping {
    size: u64,
    read: Read,
    write: Write,
}

struct Unified {
    take: Box<dyn FnMut(u64) -> Option<Pinned> + Send>,
    faulted: Arc<AtomicBool>,
    heap: Heap,
    // Keep the frame owners reachable by GPU VA even after the guest
    // releases a handle that still has work in the queue.
    mappings: BTreeMap<u64, Mapping>,
}

impl Unified {
    fn at(&self, va: u64, len: usize) -> Result<(&Mapping, u64)> {
        let (&base, m) = self.mappings.range(..=va).next_back().ok_or_else(lost)?;
        if (va - base).checked_add(len as u64).is_none_or(|end| end > m.size) { return Err(lost()); }
        Ok((m, va - base))
    }
}

// One hardware work item at a time. Consecutive passes may use the same
// command offsets because each upload waits for full firmware retirement.
struct Commands<'a> {
    next: [u64; 2],
    scratch: &'a mut PassScratch,
}

impl CommandSpace for Commands<'_> {
    fn chunk(&mut self, entry: bool, bytes: u64) -> Result<Chunk, String> {
        let next = &mut self.next[usize::from(!entry)];
        let limit = if entry { ENTRY_END } else { INDEX - EXEC };
        let bytes = bytes.max(if entry { ENTRY_CHUNK } else { BULK_CHUNK })
            .checked_next_multiple_of(UAT_PAGE_SIZE).ok_or("command size overflow")?;
        let off = *next;
        *next = off.checked_add(bytes).filter(|&v| v <= limit).ok_or("command window exhausted")?;
        Ok(Chunk { off, bytes })
    }
    fn recycle(&mut self, _: Vec<Chunk>) -> Result<(), String> { Ok(()) }
    fn scratch(&mut self) -> &mut PassScratch { self.scratch }
}

#[derive(Default)]
struct Indices {
    ranges: Vec<IndexSource>,
    bytes: u64,
}

impl Indices {
    fn reserve(&mut self, src: IndexSource, available: u64) -> Result<u64> {
        let next = self.bytes.checked_add(u64::from(src.count) * 4)
            .filter(|&n| n <= CODE - INDEX).ok_or(GpuError::OutOfBounds)?;
        if next.next_multiple_of(UAT_PAGE_SIZE) > available { return Err(GpuError::BudgetExceeded); }
        self.ranges.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
        let destination = INDEX + self.bytes;
        self.ranges.push(src);
        self.bytes = next;
        Ok(destination)
    }
}

enum Action {
    Copy { src: u64, dst: u64, width: u64, rows: u32, strides: [u32; 2] },
    Fill(u64, u64, [u8; 4]),
    Write(u64, Vec<u8>),
    Compute { kernel: usize, roots: Vec<u64>, uniform: Vec<u8>, global: [u32; 3] },
    Render(Box<RecordedPass>, Indices),
}

pub struct AgxGpuContext<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S> {
    ram: Ram<M,R,T,S>,
    uat: UatTableManager,
    queue: u8,
    caps: GpuCaps,
    heap: Heap,
    unified: Option<Unified>,
    buffers: BTreeMap<u32, Buffer>,
    by_va: BTreeMap<u64, MemId>,
    deferred: BTreeMap<(u64, u32), Allocation>,
    reusable: u64,
    next_id: u32,
    kernels: Vec<Kernel>,
    draws: Vec<AgxDrawBinary>,
    index_bytes: u64,
    compute: Option<OperandPool>,
    /// With room to encode the work slot of a pass.
    render: Option<(OperandPool, TvbPool, Box<[u8; RENDER_SLOT_BYTES]>)>,
    pass_scratch: PassScratch,
    pending: Vec<PendingWork>,
    kick: Option<PublishedWork>,
    counters: [u32; 2],
    actions: VecDeque<Action>,
    progress: Progress,
    submitted: u64,
    closed: bool,
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S> AgxGpuContext<M,R,T,S> {
    pub(crate) fn open(shared: Option<Arc<Shared<M,R,T,S>>>, cap: u64, used: Arc<AtomicU64>) -> Result<Self> {
        let shared = shared.ok_or_else(lost)?;
        let bind = BIND.lock().map_err(|_| lost())?;
        let (uat, queue, generation) = {
            let dev = &mut shared.core().device;
            if dev.session.state() != AgxSessionState::Running { return Err(lost()); }
            let tt = dev.uat.gptbat_pa();
            let uat = UatTableManager::from_boot_regions(tt, dev.firmware_root).map_err(|_| lost())?;
            let active = TtbatSnapshot::capture(&dev.ram, tt).map_err(|_| lost())?;
            // Queue indices 0..4 and slots 0..4 belong to the host. A guest
            // gets a pair of ASIDs, a hardware event triplet and two FLists.
            let queue = (4u8..32).find(|&q| dev.guest_queues & (1 << q) == 0 &&
                [q*2, q*2+1].iter().all(|&id| active.slots[id as usize] == (0, 0)))
                .ok_or(GpuError::OutOfMemory)?;
            dev.guest_queues |= 1 << queue;
            (uat, queue, dev.generation)
        };
        let mut ctx = Self {
            ram: Ram { shared, cap, used, owned: 0, generation }, uat, queue,
            caps: GpuCaps { family: GpuFamily::Agx, max_shared_bytes: 0,
                // A linear render target starts on a page. RGBA16F is encoded but unproven on hardware.
                image_alignment: UAT_PAGE_SIZE, images: ImageCaps::default(), ..Default::default() },
            heap: Heap::new(START, END), unified: None, buffers: BTreeMap::new(), next_id: 0,
            by_va: BTreeMap::new(), deferred: BTreeMap::new(), reusable: 0,
            kernels: Vec::new(), draws: Vec::new(), index_bytes: 0, compute: None, render: None,
            pass_scratch: PassScratch::default(),
            pending: Vec::new(), kick: None, counters: [0; 2], actions: VecDeque::new(),
            progress: Progress { done: 0, fault: None }, submitted: 0, closed: false,
        };
        let installed = ctx.install();
        drop(bind);
        installed.map_err(fault)?;
        Ok(ctx)
    }

    /// Derive the VM opener from a successfully installed probe. Every context
    /// charges its private pages to the same counter as the VM's BAR allocator.
    pub fn shared_guest_factory(&self) -> impl Fn(u64, Arc<AtomicU64>) -> Result<Self> + Send + Sync + 'static
    where M: Send + 'static, R: Send + 'static, T: Send + 'static, S: Send + 'static
    {
        let weak = Arc::downgrade(&self.ram.shared);
        move |cap, used| Self::open(weak.upgrade(), cap, used)
    }

    pub fn guest_health(&self) -> impl Fn() -> bool + Send + Sync + 'static
    where M: Send + 'static, R: Send + 'static, T: Send + 'static, S: Send + 'static
    {
        let weak = Arc::downgrade(&self.ram.shared);
        move || {
            let Ok(_bind) = BIND.try_lock() else { return false };
            let Some(shared) = weak.upgrade() else { return false };
            let core = shared.core();
            core.device.session.state() == AgxSessionState::Running && core.device.guest_queues == 0
        }
    }

    /// Configure a fresh worker with the VM's trusted PAL frame provider.
    /// Both accessors retain the blob. Only that context may reuse retired
    /// frames until the channel has been drained and both roots detached.
    pub fn with_shared_memory(mut self, take: impl FnMut(u64) -> Option<Pinned> + Send + 'static,
        faulted: Arc<AtomicBool>) -> Self
    {
        assert!(self.next_id == 0 && self.unified.is_none());
        self.heap.exclude(SHARED, END);
        self.unified = Some(Unified { take: Box::new(take), faulted,
            heap: Heap::new(SHARED, END), mappings: BTreeMap::new() });
        self
    }

    fn asid(&self, compute: bool) -> u8 { self.queue * 2 + u8::from(compute) }
    fn base(&self) -> u64 { queue_base(self.queue) }
    fn work(&self, compute: bool) -> u64 {
        WORK_BASE + (u64::from(self.queue) << 25) + if compute { RENDER_SLOT_BYTES as u64 } else { 0 }
    }

    fn install(&mut self) -> Result<(), FwError> {
        let base = self.base();
        let uuid = 41 + u32::from(self.queue)*3;
        allocate_queue(&mut self.ram, &mut self.uat, base, LOW, [uuid, uuid+1, uuid+2], false)?;
        let mut header = [0; APPLE9_ENTRY_HEADER_SIZE];
        write_apple9_entry_arena_header(&mut header);
        for compute in [false, true] {
            let id = self.asid(compute);
            let va = self.work(compute);
            let space = self.uat.new_address_space(&mut self.ram, id)?;
            self.uat.bind_space(&mut self.ram, space)?;
            allocate_work_slot(&mut self.uat, &mut self.ram, id, va, !compute)?;
            self.uat.allocate_buffer(&mut self.ram, Some(id), apple_agx::AGX_ZERO_PAGE_ADDRESS,
                UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
            self.uat.allocate_buffer(&mut self.ram, Some(id), EXEC, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
            self.uat.write_virtual(&mut self.ram, Some(id), EXEC, &header)?;
        }
        Ok(())
    }

    fn buffer(&self, id: MemId) -> Result<&Buffer> {
        self.buffers.get(&id.0).ok_or(GpuError::InvalidHandle)
    }

    fn span(&self, id: MemId, off: u64, len: u64) -> Result<u64> {
        let mem = self.buffer(id)?.mem;
        if off.checked_add(len).is_none_or(|end| end > mem.len) { return Err(GpuError::OutOfBounds); }
        Ok(mem.va + off)
    }

    fn read(&self, mut va: u64, mut dst: &mut [u8]) -> Result<()> {
        if dst.is_empty() { return Ok(()); }
        self.ram.dsb_sy();
        if let Some(u) = self.unified.as_ref().filter(|_| (SHARED..END).contains(&va)) {
            let (m, at) = u.at(va, dst.len())?;
            return (m.read)(at, dst).then_some(()).ok_or_else(lost);
        }
        while !dst.is_empty() {
            let pa = self.uat.resolve(&self.ram, Some(self.asid(false)), va).map_err(|_| lost())?;
            let n = dst.len().min((UAT_PAGE_SIZE - (pa & UAT_PAGE_MASK)) as usize);
            self.ram.read_bytes(pa, &mut dst[..n]).map_err(|_| lost())?;
            dst = &mut dst[n..];
            va += n as u64;
        }
        Ok(())
    }

    fn put(&mut self, id: u8, va: u64, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() { return Ok(()); }
        if let Some(u) = self.unified.as_ref().filter(|_| (SHARED..END).contains(&va)) {
            let (m, at) = u.at(va, bytes.len())?;
            return (m.write)(at, bytes).then_some(()).ok_or_else(lost);
        }
        self.uat.write_virtual(&mut self.ram, Some(id), va, bytes).map_err(|_| lost())
    }

    // Owned pages stay in this UAT until destroy. A retired suballocation
    // can be recycled only within this context, never by the WM.
    fn map(&mut self, id: u8, base: u64, size: u64, flags: UatMapFlags, alias: Option<(u8, u64)>) -> Result<()> {
        for off in (0..size).step_by(UAT_PAGE_SIZE as usize) {
            let va = base + off;
            if matches!(self.uat.resolve(&self.ram, Some(id), va), Err(UatError::NotMapped(_))) {
                self.uat.allocate_buffer(&mut self.ram, Some(id), va, UAT_PAGE_SIZE, flags)
                    .map_err(|e| fault(e.into()))?;
            }
            let pa = self.uat.resolve(&self.ram, Some(id), va).map_err(|_| lost())?;
            if let Some((other, addr)) = alias {
                match self.uat.resolve(&self.ram, Some(other), addr + off) {
                    Ok(mapped) if mapped == pa => {}
                    Err(UatError::NotMapped(_)) => self.uat.map_range(&mut self.ram, other, addr + off, pa,
                        UAT_PAGE_SIZE, flags).map_err(|e| fault(e.into()))?,
                    _ => return Err(lost()),
                }
            }
        }
        Ok(())
    }

    fn private(&mut self, len: u64) -> Result<Allocation> {
        let a = self.heap.take(len).map_err(|_| GpuError::OutOfMemory)?;
        let render = self.asid(false);
        let init = self.map(render, a.va, a.size, UatMapFlags::GPU_SHARED_RW, Some((self.asid(true), a.va)))
            .and_then(|_| {
                for off in (0..a.size).step_by(UAT_PAGE_SIZE as usize) {
                    self.put(render, a.va + off, &[0; UAT_PAGE_SIZE as usize])?;
                }
                Ok(())
            });
        if let Err(e) = init { self.heap.release(a); return Err(e); }
        self.reusable = self.reusable.saturating_sub(a.size);
        Ok(a)
    }

    fn import(&mut self, len: u64) -> Result<Allocation> {
        let ids = [self.asid(false), self.asid(true)];
        let u = self.unified.as_mut().ok_or_else(lost)?;
        let (pages, read, write) = (u.take)(len).ok_or(GpuError::InvalidHandle)?;
        if pages.len() as u64 != len.div_ceil(UAT_PAGE_SIZE)
            || pages.iter().any(|&pa| pa == 0 || pa >= UAT_PA_LIMIT || pa & UAT_PAGE_MASK != 0)
        {
            return Err(GpuError::InvalidAlignment);
        }
        let a = u.heap.take(len).map_err(|_| GpuError::OutOfMemory)?;
        u.mappings.insert(a.va, Mapping { size: a.size, read, write });
        let mut installed = [0; 2];
        for (root, id) in ids.into_iter().enumerate() {
            for &pa in &pages {
                let va = a.va + installed[root];
                if let Err(e) = self.uat.map_range(&mut self.ram, id, va, pa, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RW) {
                    // A transport failure can also prevent the UAT transaction
                    // from rolling back. Keep the pins in that case.
                    if !matches!(self.uat.resolve(&self.ram, Some(id), va), Err(UatError::NotMapped(_))) {
                        return Err(lost());
                    }
                    self.unmap(a, installed)?;
                    return Err(fault(e.into()));
                }
                installed[root] += UAT_PAGE_SIZE;
            }
        }
        Ok(a)
    }

    fn unmap(&mut self, a: Allocation, installed: [u64; 2]) -> Result<()> {
        for (id, bytes) in [self.asid(false), self.asid(true)].into_iter().zip(installed) {
            // unmap_range invalidates these translations and completes the
            // barrier before returning. Any failure leaves the owner pinned.
            if bytes != 0 {
                self.uat.unmap_range(&mut self.ram, id, a.va, bytes).map_err(|_| lost())?;
            }
        }
        let u = self.unified.as_mut().ok_or_else(lost)?;
        u.mappings.remove(&a.va).ok_or_else(lost)?;
        u.heap.release(a);
        Ok(())
    }

    fn recycle(&mut self, a: Allocation) -> Result<()> {
        if self.unified.is_some() && a.va >= SHARED {
            return self.unmap(a, [a.size; 2]);
        }
        self.reusable += a.size;
        self.heap.release(a);
        Ok(())
    }

    fn fail(&mut self, why: Fault) {
        self.progress.fault = Some(why);
        if let Some(u) = &self.unified { u.faulted.store(true, Ordering::Release); }
    }

    fn plan(&self, cmds: &[Cmd<'_>], scratch: &mut PassScratch) -> Result<VecDeque<Action>> {
        let mut actions = VecDeque::new();
        let mut i = 0;
        while i < cmds.len() {
            let cmd = &cmds[i];
            i += 1;
            let action = match *cmd {
                Cmd::Barrier => continue, // Every work item waits for the preceding one.
                Cmd::Write { dst, off, data } => {
                    if data.len() > MAX_UPDATE_BYTES { return Err(GpuError::OutOfBounds); }
                    Action::Write(self.span(dst, off, data.len() as u64)?, data.to_vec())
                }
                Cmd::Fill { dst, off, len, word } => {
                    if (len | off) & 3 != 0 { return Err(GpuError::InvalidAlignment); }
                    Action::Fill(self.span(dst, off, len)?, len, word.to_le_bytes())
                }
                Cmd::Copy { src, src_off, dst, dst_off, len } => {
                    if src == dst && src_off.abs_diff(dst_off) < len { return Err(GpuError::OutOfBounds); }
                    Action::Copy { src: self.span(src, src_off, len)?, dst: self.span(dst, dst_off, len)?,
                        width: len, rows: 1, strides: [0; 2] }
                }
                Cmd::ImageToBuffer { src: image, rect, dst: buf, dst_off: off, row_pitch } |
                Cmd::BufferToImage { dst: image, rect, src: buf, src_off: off, row_pitch } => {
                    let region = image.copy_region(rect, row_pitch)?;
                    region.check_buffer(buf, off)?;
                    self.span(image.mem, image.offset, image.byte_len()?)?;
                    let img = self.span(image.mem, region.image_offset, 0)?;
                    let buf = self.span(buf, off, region.buffer_bytes)?;
                    let (src, dst, strides) = if matches!(cmd, Cmd::ImageToBuffer { .. }) {
                        (img, buf, [image.row_pitch, row_pitch])
                    } else { (buf, img, [row_pitch, image.row_pitch]) };
                    Action::Copy { src, dst, width: region.width_bytes.into(), rows: rect[3], strides }
                }
                Cmd::ImageToImage { src, dst, op: ImageOp::Copy, region } => {
                    region.check(&src, &dst, ImageOp::Copy)?;
                    let [from, to] = region.rects();
                    let (from, to) = (src.copy_region(from, src.row_pitch)?, dst.copy_region(to, dst.row_pitch)?);
                    for image in [&src, &dst] { self.span(image.mem, image.offset, image.byte_len()?)?; }
                    Action::Copy { src: self.span(src.mem, from.image_offset, 0)?, dst: self.span(dst.mem, to.image_offset, 0)?,
                        width: from.width_bytes.into(), rows: region.rects()[0][3], strides: [src.row_pitch, dst.row_pitch] }
                }
                // Resolves and scaled blits need a shader, and `caps` reports neither.
                Cmd::ImageToImage { .. } => return Err(GpuError::Unsupported),
                Cmd::Dispatch { kernel, params, groups } => {
                    let kernel = kernel.0 as usize;
                    let k = self.kernels.get(kernel).ok_or(GpuError::InvalidHandle)?;
                    if groups.contains(&0) { continue; }
                    let mut global = [0; 3];
                    for d in 0..3 {
                        if groups[d] > self.caps.max_groups[d] { return Err(GpuError::OutOfBounds); }
                        global[d] = groups[d].checked_mul(k.local[d]).ok_or(GpuError::OutOfBounds)?;
                    }
                    apple9_compute_groups(global, k.local).map_err(|_| GpuError::OutOfBounds)?;
                    let mut roots = Vec::new();
                    for &(at, align) in &k.offsets {
                        let va = u64::from_le_bytes(params.get(at..at+8).ok_or(GpuError::OutOfBounds)?.try_into().unwrap());
                        if !align.is_power_of_two() || va % u64::from(align) != 0 { return Err(GpuError::InvalidAlignment); }
                        let (&base, &id) = self.by_va.range(..=va).next_back().ok_or(GpuError::OutOfBounds)?;
                        if va - base >= self.buffer(id)?.mem.len { return Err(GpuError::OutOfBounds); }
                        roots.push(va);
                    }
                    let uniform = params.get(..k.uniform).ok_or(GpuError::OutOfBounds)?.to_vec();
                    Action::Compute { kernel, roots, uniform, global }
                }
                Cmd::BeginPass { .. } => {
                    let end = cmds[i..].iter().position(|c| matches!(c, Cmd::EndPass)).ok_or(GpuError::Unsupported)? + i;
                    let mut space = Commands { next: [UAT_PAGE_SIZE, ENTRY_END], scratch };
                    let mut indices = Indices::default();
                    let available = self.ram.cap.saturating_sub(self.ram.used.load(Ordering::Acquire))
                        .saturating_add(self.index_bytes);
                    let pass = crate::pass::record_guest(&mut space, &cmds[i-1..=end],
                        |id| Ok(self.buffer(id)?.mem), |p| self.draws.get(p.0 as usize).ok_or(GpuError::InvalidHandle),
                        |src| indices.reserve(src, available))?;
                    i = end + 1;
                    Action::Render(Box::new(pass), indices)
                }
                Cmd::EndPass | Cmd::Draw { .. } => return Err(GpuError::Unsupported),
            };
            actions.push_back(action);
        }
        Ok(actions)
    }

    // Called at the head of the queue only. Earlier transfers and GPU writes
    // have retired. The render root owns INDEX..CODE, inaccessible to guest
    // stores and the compute root. Both render lanes retire before reuse.
    fn snapshot_indices(&mut self, indices: &mut Indices) -> Result<()> {
        if indices.ranges.is_empty() { return Ok(()); }
        let id = self.asid(false);
        let needed = indices.bytes.next_multiple_of(UAT_PAGE_SIZE);
        // Account for each page even if a later page table allocation fails.
        while needed > self.index_bytes {
            self.map(id, INDEX + self.index_bytes, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO, None)?;
            self.index_bytes += UAT_PAGE_SIZE;
        }
        // The shared-frame reader loads atomic u32 words. Naturally aligned
        // u16/u32 elements never straddle loads. Validate the same local bytes
        // that are uploaded, regardless of concurrent changes in the guest.
        let mut input = [0; 4096];
        let mut output = [0; 4096];
        let mut dst = INDEX;
        for src in &indices.ranges {
            let width = src.ty.byte_len() as usize;
            let mut va = src.va;
            let mut left = src.count as usize;
            while left != 0 {
                let count = left.min(output.len() / 4);
                let input = &mut input[..count * width];
                let output = &mut output[..count * 4];
                self.read(va, input)?;
                for (raw, word) in input.chunks_exact(width).zip(output.chunks_exact_mut(4)) {
                    let index = match src.ty {
                        IndexType::U16 => u32::from(u16::from_le_bytes([raw[0], raw[1]])),
                        IndexType::U32 => u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
                    };
                    let vertex = index.checked_add_signed(src.base).filter(|&v| u64::from(v) < src.vertices)
                        .ok_or(GpuError::OutOfBounds)?;
                    word.copy_from_slice(&vertex.to_le_bytes());
                }
                self.put(id, dst, output)?;
                dst += output.len() as u64;
                va += input.len() as u64;
                left -= count;
            }
        }
        // Backpressure retries must retain this exact snapshot.
        indices.ranges.clear();
        Ok(())
    }

    fn lane(&self, stage: u8) -> Result<WorkLane> {
        let counter = self.counters[usize::from(stage == 2)].checked_add(1).ok_or_else(lost)?;
        Ok(WorkLane {
            queue: self.base() + u64::from(stage)*0xc000, counter,
            stamp: counter.wrapping_mul(0x100).wrapping_add(if stage == 0 { 0xb00 } else { 0 }),
            event: queue_event(self.queue, stage).map_err(|_| lost())?,
            uuid: 41 + u32::from(self.queue)*3 + u32::from(stage),
        })
    }

    fn publish(&mut self, work: u64, stages: &[(WorkLane, &[u64])]) -> Result<bool> {
        let compute = stages.len() == 1;
        let mut submissions = [None, None, None];
        for (i, &(lane, items)) in stages.iter().enumerate() {
            submissions[if compute { 2 } else { i }] = Some(LaneSubmission {
                queue: lane.queue, tag: lane.counter.into(), event: lane.event, first_use: lane.counter == 1, items,
            });
        }
        let mut guard = self.ram.shared.core();
        let dev = &mut guard.device;
        if !dev.serves(self.ram.generation) { return Err(lost()); }
        let published = match publish_work(&mut dev.ram, &dev.mmio, &self.uat, LOW, submissions) {
            Err(FwError::WorkStillPending) => return Ok(false),
            r => r.map_err(fault)?,
        };
        let notifier = work + if compute { 0x1400 } else { 0x200 };
        for (i, (lane, _)) in stages.iter().enumerate() {
            self.pending.push(PendingWork {
                lane: published.lanes[if compute { 2 } else { i }].unwrap(),
                driver_stamp: work + if compute { 0x4000 } else { 0x18000 + i as u64*64 },
                target: lane.stamp, notifier, shared_notifier: notifier, total: stages.len() as u32, render: !compute,
            });
        }
        self.counters[usize::from(compute)] = stages[0].0.counter;
        self.kick = Some(published);
        Ok(true)
    }

    fn retired(&mut self) -> Result<bool> {
        if self.pending.is_empty() { return Ok(true); }
        if let Some((_, tvb, _)) = &mut self.render {
            let request = {
                let dev = &mut self.ram.shared.core().device;
                if !dev.serves(self.ram.generation) { return Err(lost()); }
                dev.guest_growth.get_mut(&tvb.slot).and_then(VecDeque::pop_front)
            };
            if let Some(event) = request {
                let grown = tvb.grow(&mut self.uat, &mut self.ram).map_err(fault)?;
                let reply = event.growth_reply(grown).ok_or_else(lost)?;
                let dev = &mut self.ram.shared.core().device;
                if !dev.serves(self.ram.generation) { return Err(lost()); }
                dev.replies.push_back(reply);
                return Ok(false);
            }
        }
        let mut guard = self.ram.shared.core();
        let dev = &mut guard.device;
        if !dev.serves(self.ram.generation) { return Err(lost()); }
        if let Some(kick) = self.kick.as_mut() {
            match kick.kick(&mut dev.transport) {
                Err(FwError::Memory(AgxMemError::Busy)) => return Ok(false),
                r => r.map_err(fault)?,
            }
            self.kick = None;
        }
        for p in &self.pending {
            if !p.lane.retired(&dev.ram, &dev.mmio, &self.uat, p.driver_stamp, p.target,
                p.notifier, p.shared_notifier, p.total, p.render).map_err(fault)? { return Ok(false); }
        }
        self.pending.clear();
        Ok(true)
    }

    fn compute(&mut self, kernel: usize, mut roots: Vec<u64>, uniform: &[u8], global: [u32; 3]) -> Result<bool> {
        let id = self.asid(true);
        if self.compute.is_none() {
            self.compute = Some(OperandPool::install(&mut self.uat, &mut self.ram, id, OperandLayout::Compute,
                id.into(), 16).map_err(fault)?);
        }
        let local = self.kernels[kernel].local;
        let groups = apple9_compute_groups(global, local).map_err(|_| GpuError::OutOfBounds)?;
        let shader = self.kernels[kernel].program.finish_with_prefetch_pad();
        let block = EXEC + UAT_PAGE_SIZE;
        let entry = block + APPLE9_ENTRY_CODE_OFFSET as u64;
        let body = (block + APPLE9_ENTRY_BLOCK_SIZE as u64).next_multiple_of(128);
        let record = (body + shader.len() as u64).next_multiple_of(64);
        let stub = (record + APPLE9_COMPUTE_RESOURCE_RECORD_SIZE as u64).next_multiple_of(64);
        let params = (stub + APPLE9_COMPUTE_LAUNCH_SIZE as u64 +
            apple_agx::apple9::isa::APPLE9_PREFETCH_PAD_BYTES as u64).next_multiple_of(64);
        let end = params.checked_add(uniform.len() as u64).filter(|&n| n <= EXEC + (1 << 32))
            .ok_or(GpuError::OutOfBounds)?;
        if !uniform.is_empty() { roots.push(params); }
        let mut header = [0; APPLE9_ENTRY_BLOCK_SIZE];
        write_apple9_entry_block(&mut header, entry, body, true).map_err(|_| GpuError::Unsupported)?;
        let (table, launch) = build_apple9_compute_launch(EXEC, (entry - EXEC) as u32, 0, record, &roots, groups)
            .map_err(|_| GpuError::Unsupported)?;
        let mut stream = AgxCdmEncoder::new();
        stream.push(stub, global, local, false).map_err(|_| GpuError::Unsupported)?;
        let bytes = stream.finish().map_err(|_| GpuError::Unsupported)?;
        let ro = UatMapFlags::GPU_SHARED_RO;
        self.map(id, block, end - block, ro, None)?;
        self.put(id, block, &header)?;
        self.put(id, body, &shader)?;
        self.put(id, record, &table)?;
        self.put(id, stub, &launch)?;
        self.put(id, params, uniform)?;
        let base = CONTEXT_BASE + 0x2000_0000;
        self.map(id, base, bytes.len() as u64, ro, None)?;
        self.put(id, base, &bytes)?;
        let scratch = 0x70_0600_0000;
        self.map(id, scratch, 0x24000, UatMapFlags::GPU_SHARED_RW, None)?;
        self.put(id, scratch + 0x20000, &[0; UAT_PAGE_SIZE as usize])?;
        let pool = self.compute.as_ref().unwrap();
        let lane = self.lane(2)?;
        let work = ComputeWork { va: self.work(true), context: id, lane, support: pool.support, scratch,
            event_gen: lane.counter, ordinal: lane.counter, sampler_heap: 0, sampler_count: 0 };
        let payload = ComputeFillPayload { cdm_stream_va: base, cdm_stream_size: bytes.len() as u32,
            base_va: base, bytes, usc_va: stub, shader_va: body, uniform_va: record, global_size: global, local_size: local };
        work.upload(&self.uat, &mut self.ram, pool, &payload).map_err(fault)?;
        self.publish(work.va, &[(lane, &[work.va])])
    }

    fn render(&mut self, pass: &RecordedPass) -> Result<bool> {
        let id = self.asid(false);
        if self.render.is_none() {
            let base = self.base() + WORK_QUEUE_STRIDE;
            let pool = OperandPool::install(&mut self.uat, &mut self.ram, id,
                OperandLayout::Render { start: CONTEXT_BASE, end: CONTEXT_BASE + (1 << 32) }, id.into(), 24)
                .map_err(fault)?;
            let tvb = TvbPool::install(&mut self.uat, &mut self.ram, id, base, id.into()).map_err(fault)?;
            let dev = &mut self.ram.shared.core().device;
            if !dev.serves(self.ram.generation) { return Err(lost()); }
            dev.guest_growth.insert(tvb.slot, VecDeque::new());
            self.render = Some((pool, tvb, zeroed_slot()));
        }
        for seg in &pass.segments {
            self.map(id, COMMANDS + seg.chunk.off, seg.chunk.bytes, UatMapFlags::GPU_SHARED_RO,
                Some((id, EXEC + seg.chunk.off)))?;
            self.put(id, COMMANDS + seg.chunk.off, &seg.bytes)?;
        }
        let scratch = RenderScratch::plan(&pass.render, SCRATCH, (32,32), pass.sample_bytes, 1, 1)
            .map_err(|_| GpuError::OutOfBounds)?;
        let end = scratch.meta.checked_add(0x14000).filter(|&n| n <= COMMANDS).ok_or(GpuError::OutOfBounds)?;
        self.map(id, SCRATCH, end - SCRATCH, UatMapFlags::GPU_SHARED_RW, None)?;
        for i in 0..5 { self.put(id, scratch.meta + i*UAT_PAGE_SIZE, &[0; UAT_PAGE_SIZE as usize])?; }
        self.put(id, scratch.meta + 0x10600, &0x0000_035b_6000_0000u64.to_le_bytes())?;
        let (ta, frag, va) = (self.lane(0)?, self.lane(1)?, self.work(false));
        let (pool, tvb, slot) = self.render.as_mut().unwrap();
        let work = RenderWork { va, context: id, scene: 0, tiling: ta, fragment: frag, msaa_ctrl: 0x88,
            support: pool.support, dbias: pass.dbias, oclqry: 0, aux_flags: 0, depth_clear: pass.depth_clear,
            stencil_clear: pass.stencil_clear, depth: pass.depth, stencil: pass.stencil,
            ta_deps: [None; 2], frag_deps: [None; 2], sampler_heap: pass.samplers, sampler_count: pass.sampler_count,
            timestamps: [0; 2] };
        let first = self.counters[0] == 0;
        slot.fill(0);
        work.encode_commands(slot, tvb, &scratch, &pass.render, first)
            .map_err(|_| GpuError::Unsupported)?;
        if first {
            self.uat.write_virtual(&mut self.ram, None, work.va, &slot[..]).map_err(|_| lost())?;
        } else {
            for (start, end) in [(0, 0x214), (0x224, 0x228), (0x300, RENDER_SLOT_BYTES)] {
                self.uat.write_virtual(&mut self.ram, None, work.va + start as u64, &slot[start..end]).map_err(|_| lost())?;
            }
        }
        pool.advance(&self.uat, &mut self.ram).map_err(fault)?;
        tvb.advance(&self.uat, &mut self.ram).map_err(fault)?;
        self.publish(work.va, &[(ta, work.tiling_items(first).as_slice()), (frag, work.fragment_items().as_slice())])
    }

    fn ready(&self, stages: &[u8]) -> Result<bool> {
        self.ram.shared.core().device.channels_available(LOW, stages).map_err(fault)
    }

    fn advance(&mut self) -> Result<()> {
        let id = self.asid(false);
        while self.retired()? {
            let Some(mut action) = self.actions.pop_front() else {
                self.progress.done = self.submitted;
                while self.deferred.first_key_value().is_some_and(|(&(after, _), _)| after <= self.progress.done) {
                    let (_, a) = self.deferred.pop_first().unwrap();
                    self.recycle(a)?;
                }
                return Ok(());
            };
            if let Action::Render(_, indices) = &mut action {
                match self.snapshot_indices(indices) {
                    // A preceding upload can provide invalid vertex numbers,
                    // or previous work can consume the available memory.
                    // No VDM packet was published. Lose only this guest queue.
                    Err(GpuError::OutOfBounds | GpuError::OutOfMemory | GpuError::BudgetExceeded) => {
                        self.progress.fault = Some(Fault::Lost);
                        return Ok(());
                    }
                    result => result?,
                }
            }
            let accepted = match &action {
                Action::Write(va, bytes) => { self.put(id, *va, bytes)?; true }
                Action::Fill(va, len, word) => {
                    let mut page = [0; UAT_PAGE_SIZE as usize];
                    for dst in page.chunks_exact_mut(4) { dst.copy_from_slice(word); }
                    for off in (0..*len).step_by(page.len()) {
                        self.put(id, va + off, &page[..(len - off).min(UAT_PAGE_SIZE) as usize])?;
                    }
                    true
                }
                Action::Copy { src, dst, width, rows, strides } => {
                    let mut page = [0; UAT_PAGE_SIZE as usize];
                    for row in 0..u64::from(*rows) {
                        for off in (0..*width).step_by(page.len()) {
                            let n = (width - off).min(UAT_PAGE_SIZE) as usize;
                            self.read(src + row*u64::from(strides[0]) + off, &mut page[..n])?;
                            self.put(id, dst + row*u64::from(strides[1]) + off, &page[..n])?;
                        }
                    }
                    true
                }
                Action::Compute { kernel, roots, uniform, global } =>
                    self.ready(&[2])?
                        && self.compute(*kernel, roots.clone(), uniform, *global)?,
                Action::Render(pass, _) =>
                    self.ready(&[0,1])?
                        && self.render(pass)?,
            };
            if !accepted {
                self.actions.push_front(action);
                break;
            }
            if let Action::Render(mut pass, _) = action { self.pass_scratch.reclaim(&mut pass).for_each(drop); }
        }
        Ok(())
    }

    // Only the owning Venus worker may wait. No device lock spans a wait.
    fn drain(&mut self) -> Result<()> {
        let start = Instant::now();
        let mut posted = false;
        let mut kicked = false;
        loop {
            let retired = match self.retired() {
                // A device that failed may restart, which settles whose the pages are.
                Err(e) if !self.restarting() => return Err(e),
                Err(_) => { std::thread::sleep(Duration::from_millis(1)); false }
                Ok(retired) => retired,
            };
            if retired {
                if self.counters == [0; 2] { return Ok(()); }
                let mut guard = self.ram.shared.core();
                let dev = &mut guard.device;
                if !dev.serves(self.ram.generation) { return Err(lost()); }
                if !posted {
                    let va = self.base() + 0x4140;
                    let mut context = [0; 64];
                    let pa = self.uat.resolve(&dev.ram, None, va).map_err(|_| lost())?;
                    dev.ram.read_bytes(pa, &mut context).map_err(|_| lost())?;
                    match DeviceControlEntry::destroy_context(va, &context).publish(&self.uat, &mut dev.ram, &dev.mmio) {
                        Err(FwError::Ring(RingError::Full)) => {}
                        r => { r.map_err(fault)?; posted = true; }
                    }
                }
                if posted && !kicked {
                    match dev.transport.send_ep(EP_DOORBELL, MSG_DEVICE_CONTROL_KICK) {
                        Err(FwError::Memory(AgxMemError::Busy)) => {}
                        r => { r.map_err(fault)?; kicked = true; }
                    }
                }
                let [read,done,tail] = TxChannel::DEVICE_CONTROL.cursors(&dev.mmio);
                if kicked && read == tail && done == tail { return Ok(()); }
            }
            if start.elapsed() >= Duration::from_secs(2) { return Err(GpuError::ContextLost(Fault::Timeout)); }
            std::thread::yield_now();
        }
    }

    fn restarting(&self) -> bool {
        let dev = &self.ram.shared.core().device;
        dev.generation == self.ram.generation && dev.can_restart() && dev.session.state() != AgxSessionState::Running
    }

    fn unbind(&mut self) -> Result<()> {
        self.drain()?;
        let _bind = BIND.lock().map_err(|_| lost())?;
        if let Some((_, tvb, _)) = &self.render {
            {
                let dev = &mut self.ram.shared.core().device;
                if !dev.serves(self.ram.generation) { return Err(lost()); }
                dev.guest_growth.remove(&tvb.slot);
            }
            let pb = 0xffff_fc20_0012_8000 + u64::from(tvb.slot)*16;
            self.uat.write_virtual(&mut self.ram, None, pb, &[0; 16]).map_err(|_| lost())?;
        }
        let mut snapshot = TtbatSnapshot::capture(&self.ram, self.uat.gptbat_pa()).map_err(|_| lost())?;
        for stage in [false, true] { snapshot.slots[self.asid(stage) as usize] = (0,0); }
        self.uat.restore_and_release(&mut self.ram, &snapshot).map_err(|_| lost())?;
        let dev = &mut self.ram.shared.core().device;
        if dev.generation == self.ram.generation { dev.guest_queues &= !(1 << self.queue); }
        Ok(())
    }

    fn close(&mut self) -> Teardown {
        if self.closed { return Teardown::default(); }
        self.closed = true;
        let before = self.ram.owned;
        let mut pinned = 0;
        let mut unbound = self.unbind();
        // The GPU has slept since: nothing it can reach leads to these pages.
        if unbound.is_err() && self.ram.outlived() { unbound = self.uat.forget(&mut self.ram).map_err(|_| lost()); }
        if let Err(e) = unbound {
            // A GPU-visible stamp alone cannot authorize recycling the pages.
            self.fail(Fault::Lost);
            if let Some(u) = self.unified.take() {
                pinned = u.mappings.values().map(|m| m.size).sum();
                // The provider also retains this channel's retired frame pool.
                std::mem::forget(u);
            }
            eprintln!("AGX guest queue {} quarantined after {e:?}", self.queue);
        }
        Teardown { reclaimed_bytes: before - self.ram.owned, quarantined_bytes: self.ram.owned + pinned }
    }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S> Drop for AgxGpuContext<M,R,T,S> {
    fn drop(&mut self) { self.close(); }
}

impl<M: AgxMmio + Send, R: UatMemory + Send, T: GfxRtkitTransport + Send, S: AgxScanoutTarget>
    GpuContext for AgxGpuContext<M,R,T,S>
{
    fn caps(&self) -> &GpuCaps { &self.caps }
    fn budget(&self) -> Budget {
        // VkExec preflights the requested length. Imported frames are already
        // charged, so only include this context's private storage in that
        // preflight. The physical allocator enforces the aggregate cap.
        let used = if self.unified.is_some() { self.ram.owned } else { self.ram.used.load(Ordering::Acquire) };
        Budget { cap: self.ram.cap, used: used - self.reusable }
    }

    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Result<GpuMem> {
        if let Some(why) = self.progress.fault { return Err(GpuError::ContextLost(why)); }
        if len == 0 { return Err(GpuError::OutOfBounds); }
        if !align.is_power_of_two() || align > UAT_PAGE_SIZE { return Err(GpuError::InvalidAlignment); }
        let budget = self.budget();
        if len > budget.cap - budget.used { return Err(GpuError::BudgetExceeded); }
        let id = self.next_id.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        let allocation = if self.unified.is_some() && place == Placement::HostVisible {
            self.import(len)
        } else {
            self.private(len)
        };
        if let Err(GpuError::ContextLost(f)) = allocation { self.fail(f); }
        let a = allocation?;
        let mem = GpuMem { id: MemId(id), va: a.va, len, host: None };
        self.next_id = id;
        self.by_va.insert(mem.va, mem.id);
        self.buffers.insert(id, Buffer { mem, visible: place == Placement::HostVisible });
        Ok(mem)
    }

    fn free(&mut self, mem: MemId, after: u64) {
        let Some(b) = self.buffers.remove(&mem.0) else { return };
        self.by_va.remove(&b.mem.va);
        let a = Allocation { va: b.mem.va, size: b.mem.len.next_multiple_of(UAT_PAGE_SIZE) };
        let after = after.max(self.submitted);
        if self.progress.fault.is_some() { return; }
        if after <= self.progress.done {
            if self.recycle(a).is_err() { self.fail(Fault::Lost); }
        } else { self.deferred.insert((after, mem.0), a); }
    }

    fn host_len(&self, mem: GpuMem) -> Option<u64> {
        let b = self.buffer(mem.id).ok()?;
        (b.visible && b.mem == mem).then_some(mem.len)
    }

    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Result<()> {
        if !self.buffer(mem)?.visible { return Err(GpuError::InvalidHandle); }
        self.read(self.span(mem, off, dst.len() as u64)?, dst)
    }

    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Result<()> {
        if !self.buffer(mem)?.visible { return Err(GpuError::InvalidHandle); }
        self.put(self.asid(false), self.span(mem, off, data.len() as u64)?, data)
    }

    fn load_kernel(&mut self, _: &NativeKernel) -> Result<KernelId> {
        // The layout is required to distinguish addresses from scalar parameters.
        Err(GpuError::Unsupported)
    }

    fn load_kernel_with_layout(&mut self, k: &NativeKernel, layout: &ComputeLayout) -> Result<KernelId> {
        let KernelMeta::AgxLaunch { resource_count, uniform_bytes, workgroup,
            shared_bytes: 0, scratch_bytes: 0, .. } = k.meta else { return Err(GpuError::Unsupported); };
        let count = usize::from(resource_count);
        if count != layout.buffers.len() + usize::from(uniform_bytes != 0)
            || layout.param_binding_size != uniform_bytes || workgroup != layout.workgroup
            || layout.param_binding != (uniform_bytes != 0).then_some(count as u32)
            || !layout.textures.is_empty() || !layout.storage_textures.is_empty() {
            return Err(GpuError::Unsupported);
        }
        apple_agx::apple9::validate_apple9_compute_stage(&k.code, count)
            .map_err(|e| GpuError::ShaderError(e.into()))?;
        let program = Apple9Program { bytes: k.code.to_vec(), publication_count: 0 };
        let offsets = layout.buffers.iter().map(|b| (b.offset as usize, b.alignment)).collect();
        let id = u32::try_from(self.kernels.len()).map_err(|_| GpuError::OutOfMemory)?;
        self.kernels.push(Kernel { program, offsets, uniform: uniform_bytes as usize, local: workgroup });
        Ok(KernelId(id))
    }

    fn load_draw(&mut self, d: &NativeDraw) -> Result<DrawProgId> {
        if !matches!(d.meta, DrawMeta::AgxDraw) { return Err(GpuError::Unsupported); }
        let bin = AgxDrawBinary::decode(&d.code).map_err(GpuError::ShaderError)?;
        if bin.options.arch != AgxArch::Apple9 { return Err(GpuError::Unsupported); }
        let id = u32::try_from(self.draws.len()).map_err(|_| GpuError::OutOfMemory)?;
        self.draws.push(bin);
        Ok(DrawProgId(id))
    }

    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Result<Option<u64>> {
        if let Some(f) = self.progress.fault { return Err(GpuError::ContextLost(f)); }
        if self.progress.done != self.submitted { return Ok(None); }
        let next = self.submitted.checked_add(1).ok_or_else(lost)?;
        let mut scratch = std::mem::take(&mut self.pass_scratch);
        let planned = self.plan(cmds, &mut scratch);
        self.pass_scratch = scratch;
        let mut actions = planned?;
        if let Some(Action::Render(_, indices)) = actions.front_mut() {
            let snapshot = self.snapshot_indices(indices);
            if let Err(GpuError::ContextLost(f)) = snapshot { self.fail(f); }
            snapshot?;
        }
        self.actions = actions;
        self.submitted = next;
        Ok(Some(next))
    }

    fn poll(&mut self) -> Progress {
        if self.progress.fault.is_none() && self.progress.done != self.submitted {
            if let Err(e) = self.advance() {
                self.fail(match e { GpuError::ContextLost(f) => f, _ => Fault::Lost });
            }
        }
        self.progress
    }

    fn destroy(mut self: Box<Self>) -> Teardown { self.close() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend::tests::{guest_device, CLOCK}, mock::{Peer, TT}};
    use makepad_os_agx_isa::AgxIsaBackend;
    use makepad_shader::{makepad_live_id::LiveId, shader_ir::*};

    fn stamp_lanes(peer: &mut Peer, pending: &[PendingWork]) {
        for p in pending {
            peer.put(p.lane.pointers + 0x1040, p.target);
            peer.put(p.driver_stamp, p.target);
            peer.put(p.notifier + 0x94, 0);
            peer.put(p.shared_notifier + 12, p.total);
            peer.put(p.lane.pointers, p.lane.head);
            peer.put(p.lane.pointers + 0x30, p.lane.head);
            peer.w32(p.lane.channel.read, p.lane.outer_head);
        }
    }

    #[test]
    fn indexed_draws_snapshot_shared_words_and_reuse_only_after_both_lanes_retire() {
        use crate::pass::draw_bridge::{Case, draw};
        use std::sync::atomic::AtomicU32;
        let mut peer = Peer::new();
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let shared = guest_device(&peer);
        let baseline = peer.live_pages();
        let used = Arc::new(AtomicU64::new(0));
        let faulted = Arc::new(AtomicBool::new(false));
        let bar = Arc::new([AtomicU32::new(0x0002_ffff), AtomicU32::new(0x0003_0001)]);
        let live = Arc::downgrade(&bar);
        let mut pin = Some(bar.clone());
        let mut ctx = AgxGpuContext::open(Some(shared.clone()), 160 << 20, used.clone()).unwrap()
            .with_shared_memory(move |_| {
                let source = pin.take()?;
                Some((vec![0x4000, 0xc000], Box::new(move |offset, bytes| {
                    // The first halfword precedes the requested slice. The
                    // remaining three straddle the guest frame boundary.
                    assert_eq!((offset, bytes.len()), (UAT_PAGE_SIZE - 2, 6));
                    bytes[..2].copy_from_slice(&source[0].load(Ordering::SeqCst).to_le_bytes()[2..]);
                    bytes[2..].copy_from_slice(&source[1].load(Ordering::SeqCst).to_le_bytes());
                    true
                }), Box::new(|_, _| panic!("index upload wrote the guest frame"))))
            }, faulted.clone());
        let (ir, info) = draw(Case::Tint);
        let prog = ctx.load_draw(&AgxIsaBackend.compile_draw(&ir, &info).unwrap()).unwrap();
        let data = ctx.alloc(8192 + 96, 16, Placement::Device).unwrap();
        let ib = ctx.alloc(UAT_PAGE_SIZE + 4, 16, Placement::HostVisible).unwrap();
        let color = Target { mem: data.id, offset: 0, width: 64, height: 32, row_pitch: 256, format: ImageFormat::Rgba8,
            samples: Samples::One };
        let clear = Clear { color: Some([0.; 4]), depth: None };
        let state = DrawState { viewport: [0., 32., 64., -32., 0., 1.], scissor: [0, 0, 64, 32],
            cull: Cull::None, front_ccw: true, depth_test: false, depth_write: false,
            depth_compare: CompareOp::Less, blend: Blend::Replace, samples: Samples::One, alpha_to_coverage: false };
        let vertex = [VertexBind { mem: data.id, offset: 8192, stride: 32, len: 96 }];
        let draw = |index, first, base_vertex| Cmd::Draw {
            prog, state: &state, params: &[0; 16], vertex: &vertex, textures: &[], index: Some(index),
            count: 3, instances: 1, first, base_vertex, first_instance: 0,
        };
        let begin = || Cmd::BeginPass { color, depth: None, clear, resolve: None };
        let narrow = IndexBind { mem: ib.id, offset: UAT_PAGE_SIZE - 4, ty: IndexType::U16 };
        let pass = |offset, first| [begin(), draw(IndexBind { offset, ..narrow }, first, -1), Cmd::EndPass];
        assert_eq!(ctx.try_submit(&pass(1, 0)), Err(GpuError::InvalidAlignment));
        assert_eq!(ctx.try_submit(&pass(narrow.offset, 2)), Err(GpuError::OutOfBounds));
        assert_eq!(ctx.try_submit(&pass(narrow.offset, u32::MAX)), Err(GpuError::OutOfBounds));
        let cmds = pass(narrow.offset, 1);
        ctx.ram.cap = used.load(Ordering::Acquire);
        assert_eq!(ctx.try_submit(&cmds), Err(GpuError::BudgetExceeded));
        assert_eq!(ctx.index_bytes, 0);
        ctx.ram.cap = 160 << 20;
        bar[0].store(0xffff, Ordering::SeqCst);
        assert_eq!(ctx.try_submit(&cmds), Err(GpuError::OutOfBounds)); // 0 - 1
        bar[0].store(0x0002_ffff, Ordering::SeqCst);
        bar[1].store(0x0004_0001, Ordering::SeqCst);
        assert_eq!(ctx.try_submit(&cmds), Err(GpuError::OutOfBounds)); // fourth vertex
        assert_eq!((ctx.submitted, peer.kicks()), (0, 0));
        bar[1].store(0x0003_0001, Ordering::SeqCst);

        let wide = ctx.alloc(20, 4, Placement::Device).unwrap();
        let index = IndexBind { mem: wide.id, offset: 4, ty: IndexType::U32 };
        let upload = [0u32, 1, 0].map(u32::to_le_bytes).concat();
        let [start, tri, end] = cmds;
        let seq = ctx.try_submit(&[start, tri, end, Cmd::Write { dst: wide.id, off: 8, data: &upload },
            begin(), draw(index, 1, 1), Cmd::EndPass]).unwrap().unwrap();
        let Some(Action::Render(first, _)) = ctx.actions.front() else { panic!("missing pass") };
        let vdm = first.render.vdm;
        let page = ctx.uat.translate(&peer, ctx.asid(false), INDEX).unwrap();
        assert_eq!(page.pte, encode_l3_pte(page.page_pa, page.space, UatMapFlags::GPU_SHARED_RO).unwrap());
        assert!(matches!(ctx.uat.translate(&peer, ctx.asid(true), INDEX), Err(UatError::NotMapped(_))));
        assert!(!peer.mapped(INDEX));
        bar[1].store(u32::MAX, Ordering::SeqCst);
        drop(bar);
        ctx.free(ib.id, seq);
        ctx.free(wide.id, seq);
        assert!(live.upgrade().is_some());
        let mut snapshot = [0; 12];
        for (i, expected) in [[1u32, 0, 2], [1, 2, 1]].into_iter().enumerate() {
            assert_eq!(ctx.poll(), Progress { done: 0, fault: None });
            assert_eq!(ctx.pending.len(), 2);
            assert_eq!(ctx.index_bytes, UAT_PAGE_SIZE);
            ctx.read(INDEX, &mut snapshot).unwrap();
            assert_eq!(snapshot.as_slice(), expected.map(u32::to_le_bytes).concat());
            if i == 0 {
                let mut packet = [0; 9 * 4];
                ctx.read(vdm + 25 * 4, &mut packet).unwrap();
                let words = [0x4000_0001, u32::MAX, 0x61f4_0600, INDEX as u32, 3, 1, 0, 2, 1];
                assert_eq!(packet.as_slice(), words.map(u32::to_le_bytes).concat());
            }
            stamp_lanes(&mut peer, &ctx.pending);
            let done = |p: &PendingWork| peer.w32(p.lane.channel.done, p.lane.outer_head);
            done(&ctx.pending[0]);
            assert_eq!(ctx.poll(), Progress { done: 0, fault: None });
            ctx.read(INDEX, &mut snapshot).unwrap();
            assert_eq!(snapshot.as_slice(), expected.map(u32::to_le_bytes).concat());
            done(&ctx.pending[1]);
        }
        assert_eq!(ctx.poll(), Progress { done: seq, fault: None });
        assert!(live.upgrade().is_none());
        // A bad value written after submission must never reach the VDM,
        // even when adding the base would wrap it into the valid range.
        let bad = ctx.alloc(20, 4, Placement::Device).unwrap();
        let overflow = u32::MAX.to_le_bytes();
        let queued = ctx.try_submit(&[Cmd::Write { dst: bad.id, off: 8, data: &overflow },
            begin(), draw(IndexBind { mem: bad.id, ..index }, 1, 1), Cmd::EndPass]).unwrap().unwrap();
        ctx.free(bad.id, queued);
        assert_eq!(ctx.poll(), Progress { done: seq, fault: Some(Fault::Lost) });
        assert_eq!(ctx.try_submit(&[]), Err(GpuError::ContextLost(Fault::Lost)));
        assert!(ctx.pending.is_empty());
        assert_eq!(peer.kicks(), 2);
        assert_eq!(Box::new(ctx).destroy().quarantined_bytes, 0);
        assert_eq!(used.load(Ordering::Acquire), 0);
        assert_eq!(peer.live_pages(), baseline);
        assert!(!faulted.load(Ordering::Acquire));
    }

    #[test]
    fn guest_bar_frames_alias_both_roots_until_retirement() {
        let peer = Peer::new();
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let shared = guest_device(&peer);
        let baseline = peer.live_pages();
        let probe = AgxGpuContext::open(Some(shared.clone()), 16 << 20, Arc::default()).unwrap();
        let open = probe.shared_guest_factory();
        let healthy = probe.guest_health();
        assert!(!healthy());
        drop(probe);
        let frames = [0x4000, 0xc000];
        let n = UAT_PAGE_SIZE + 4;
        // The mock PAL has its own pages, inaccessible to the device allocator.
        let bar = Arc::new(Mutex::new(vec![7u8; n as usize]));
        let mut pin = Some(bar.clone());
        let live = Arc::downgrade(&bar);
        let faulted = Arc::new(AtomicBool::new(false));
        let mut ctx = open(16 << 20, Arc::default()).unwrap().with_shared_memory(move |len| {
            assert_eq!(len, n);
            let read = pin.take()?;
            let write = read.clone();
            Some((frames.to_vec(), Box::new(move |off, bytes| {
                bytes.copy_from_slice(&read.lock().unwrap()[off as usize..][..bytes.len()]);
                true
            }), Box::new(move |off, bytes| {
                write.lock().unwrap()[off as usize..][..bytes.len()].copy_from_slice(bytes);
                true
            })))
        }, faulted.clone());
        let dst = ctx.alloc(8, 4, Placement::Device).unwrap();
        let mem = ctx.alloc(n, 16, Placement::HostVisible).unwrap();
        assert_eq!(ctx.alloc(n, 16, Placement::HostVisible), Err(GpuError::InvalidHandle));
        for id in [ctx.asid(false), ctx.asid(true)] {
            for (page, pa) in frames.into_iter().enumerate() {
                assert_eq!(ctx.uat.resolve(&peer, Some(id), mem.va + page as u64 * UAT_PAGE_SIZE).unwrap(), pa);
            }
        }
        let mut data = [0; 8];
        ctx.read_host(mem.id, n - 8, &mut data).unwrap();
        assert_eq!(data, [7; 8]);
        ctx.write_host(mem.id, n - 8, &[1; 8]).unwrap();
        assert_eq!(&bar.lock().unwrap()[n as usize - 8..], &[1; 8]);
        let seq = ctx.try_submit(&[
            Cmd::Fill { dst: mem.id, off: n-8, len: 4, word: 0 },
            Cmd::Copy { src: mem.id, src_off: n-8, dst: dst.id, dst_off: 0, len: 8 },
        ]).unwrap().unwrap();
        bar.lock().unwrap()[n as usize - 4..].fill(3);
        drop(bar);
        ctx.free(mem.id, seq);
        assert!(live.upgrade().is_some());
        assert_eq!(ctx.poll(), Progress { done: seq, fault: None });
        ctx.read(dst.va, &mut data).unwrap();
        assert_eq!(data, [0,0,0,0,3,3,3,3]);
        for id in [ctx.asid(false), ctx.asid(true)] {
            assert!(matches!(ctx.uat.resolve(&peer, Some(id), mem.va), Err(UatError::NotMapped(_))));
        }
        assert!(live.upgrade().is_none());
        assert_eq!(Box::new(ctx).destroy().quarantined_bytes, 0);
        assert_eq!(peer.live_pages(), baseline);
        assert!(!faulted.load(Ordering::Acquire));
        drop(shared);
        assert!(!healthy());
    }

    #[test]
    fn guest_bar_import_rolls_back_first_root_and_holds_pins_on_fault() {
        let peer = Peer::new();
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let shared = guest_device(&peer);
        let faulted = Arc::new(AtomicBool::new(false));
        let pin = Arc::new(());
        let live = Arc::downgrade(&pin);
        let mut ctx = AgxGpuContext::open(Some(shared), 16 << 20, Arc::default()).unwrap()
            .with_shared_memory(move |_| {
                let owner = pin.clone();
                Some((vec![0x4000], Box::new(move |_, _| { let _ = &owner; true }), Box::new(|_, _| true)))
            }, faulted.clone());
        // Allow both tables for the render root but none for the compute root.
        ctx.ram.cap = ctx.ram.owned + 2 * UAT_PAGE_SIZE;
        assert_eq!(ctx.alloc(4, 4, Placement::HostVisible), Err(GpuError::OutOfMemory));
        assert_eq!(live.strong_count(), 1);
        assert!(matches!(ctx.uat.resolve(&peer, Some(ctx.asid(false)), SHARED), Err(UatError::NotMapped(_))));
        ctx.ram.cap = 16 << 20;
        let mem = ctx.alloc(4, 4, Placement::HostVisible).unwrap();
        assert_eq!(mem.va, SHARED);
        ctx.fail(Fault::Lost);
        ctx.free(mem.id, 0);
        assert!(faulted.load(Ordering::Acquire));
        assert_eq!(live.strong_count(), 2);
        assert_eq!(Box::new(ctx).destroy().quarantined_bytes, 0);
        assert_eq!(live.strong_count(), 0);
    }

    #[test]
    fn guest_roots_are_private_and_reuse_waits_for_retirement() {
        let peer = Peer::new();
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let shared = guest_device(&peer);
        let baseline = peer.live_pages();
        let host = TtbatSnapshot::capture(&peer, TT).unwrap();
        let used = Arc::new(AtomicU64::new(0));
        let open = |cap| AgxGpuContext::open(Some(shared.clone()), cap, used.clone());
        assert!(matches!(open(3*UAT_PAGE_SIZE), Err(GpuError::OutOfMemory)));
        assert_eq!(peer.live_pages(), baseline);
        let mut a = open(16 << 20).unwrap();
        let mut b = open(16 << 20).unwrap();
        let n = UAT_PAGE_SIZE + 4;
        let x = a.alloc(n, 16, Placement::HostVisible).unwrap();
        let y = b.alloc(n, 16, Placement::HostVisible).unwrap();
        assert_eq!(x.va, y.va);
        assert!(!peer.mapped(x.va));
        assert_eq!(a.host_len(x), Some(n));
        assert_eq!(a.uat.resolve(&peer, Some(a.asid(false)), x.va).unwrap(),
            a.uat.resolve(&peer, Some(a.asid(true)), x.va).unwrap());
        assert!(a.uat.resolve(&peer, Some(a.asid(false)), DATA).is_err());
        let mut bytes = [0; 8];
        a.write_host(x.id, n - 8, &[1; 8]).unwrap();
        assert_eq!(a.write_host(x.id, n - 7, &[2; 8]), Err(GpuError::OutOfBounds));
        b.read_host(y.id, n - 8, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 8]);
        let fill = Cmd::Fill { dst: x.id, off: n-8, len: 8, word: 0x1234 };
        assert_eq!(a.try_submit(&[fill, Cmd::EndPass]), Err(GpuError::Unsupported));
        a.read_host(x.id, n-8, &mut bytes).unwrap();
        assert_eq!(bytes, [1; 8]);
        let z = a.alloc(8, 4, Placement::HostVisible).unwrap();
        let seq = a.try_submit(&[Cmd::Copy { src: x.id, src_off: n-8, dst: z.id, dst_off: 0, len: 8 }]).unwrap().unwrap();
        assert_eq!(a.try_submit(&[]), Ok(None));
        let charged = a.budget().used;
        a.free(x.id, seq);
        assert_eq!(a.budget().used, charged);
        assert_eq!(a.read_host(x.id, 0, &mut bytes), Err(GpuError::InvalidHandle));
        assert_eq!(a.poll(), Progress { done: seq, fault: None });
        assert_eq!(a.budget().used + 2 * UAT_PAGE_SIZE, charged);
        a.read_host(z.id, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [1; 8]);
        let recycled = a.alloc(n, 16, Placement::HostVisible).unwrap();
        assert_eq!(recycled.va, x.va);
        a.read_host(recycled.id, n-8, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 8]);
        assert_eq!(Box::new(a).destroy().quarantined_bytes, 0);
        b.write_host(y.id, n-8, &[3; 8]).unwrap();
        drop(b);
        assert_eq!(used.load(Ordering::Acquire), 0);
        assert_eq!(peer.live_pages(), baseline);
        assert_eq!(TtbatSnapshot::capture(&peer, TT).unwrap(), host);
    }

    #[test]
    fn guest_compute_and_clear_require_both_rings_and_stamps() {
        let mut peer = Peer::new();
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let shared = guest_device(&peer);
        let baseline = peer.live_pages();
        let mut ctx = AgxGpuContext::open(Some(shared.clone()), 160 << 20, Arc::default()).unwrap();
        assert_eq!((ctx.caps().allocation_alignment(), ctx.caps().images), (UAT_PAGE_SIZE, ImageCaps::default()));
        let mut ir = IrModule::new();
        let mut f = IrFunction::new("compute".into(), TY_VOID);
        f.entry = Some(IrEntry { stage: IrStage::Compute, inputs: vec![], outputs: vec![] });
        let array = ir.ty(IrTy::Array(TY_U32, 0));
        let out = ir.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId(1), array);
        let buffer = f.expr(ExprKind::Global(out), array);
        let vector = ir.vec_ty(3, IrScalar::U32);
        let invocation = f.expr(ExprKind::Builtin(Builtin::GlobalId, vec![]), vector);
        let index = f.expr(ExprKind::Swizzle(invocation, [0; 4], 1), TY_U32);
        let target = f.expr(ExprKind::Index(buffer, index), TY_U32);
        f.body.push(Stmt::Assign(target, index));
        ir.functions.push(f);
        let (native, layout) = AgxIsaBackend.compile_compute(&ir, 0).unwrap();
        let kernel = ctx.load_kernel_with_layout(&native, &layout).unwrap();
        let mem = ctx.alloc(8192, 16, Placement::Device).unwrap();
        let mut params = vec![0; layout.push_size as usize];
        let at = layout.buffers[0].offset as usize;
        params[at..at+8].copy_from_slice(&DATA.to_le_bytes());
        assert_eq!(ctx.try_submit(&[Cmd::Dispatch { kernel, params: &params, groups: [1; 3] }]),
            Err(GpuError::OutOfBounds));
        params[at..at+8].copy_from_slice(&mem.va.to_le_bytes());
        let color = Target { mem: mem.id, offset: 0, width: 64, height: 32, row_pitch: 256, format: ImageFormat::Rgba8,
            samples: Samples::One };
        let half = Target { width: 8, height: 4, row_pitch: 64, format: ImageFormat::Rgba16F, ..color };
        let copy = |op, offset| Cmd::ImageToImage { src: half, dst: Target { offset, row_pitch: 128, ..half }, op,
            region: ImageRegion { src: [1, 0, 3, 2], dst: [0, 1, 2, 3] } };
        let plan = |cmd| ctx.plan(&[cmd], &mut PassScratch::default()).map(|mut actions| actions.pop_front());
        assert!(matches!(plan(copy(ImageOp::Copy, 4096)), Ok(Some(Action::Copy { src, dst, width: 16, rows: 2, strides: [64, 128] }))
            if (src, dst) == (mem.va + 8, mem.va + 4096 + 128)));
        assert!(matches!(plan(copy(ImageOp::Copy, 8192 - 256)), Err(GpuError::OutOfBounds)));
        assert!(matches!(plan(copy(ImageOp::Blit(FilterMode::Nearest), 4096)), Err(GpuError::Unsupported)));
        let clear = Clear { color: Some([0.,0.,1.,1.]), depth: None };
        let cmds = [Cmd::Dispatch { kernel, params: &params, groups: [1; 3] },
            Cmd::Barrier, Cmd::BeginPass { color, depth: None, clear, resolve: None }, Cmd::EndPass];
        assert_eq!(ctx.try_submit(&cmds), Ok(Some(1)));
        for lanes in [1,2] {
            assert_eq!(ctx.poll(), Progress { done: 0, fault: None });
            assert_eq!(ctx.pending.len(), lanes);
            stamp_lanes(&mut peer, &ctx.pending);
            assert_eq!(ctx.poll(), Progress { done: 0, fault: None });
            assert_eq!(ctx.pending.len(), lanes);
            for p in &ctx.pending { peer.w32(p.lane.channel.done, p.lane.outer_head); }
        }
        assert_eq!(ctx.poll(), Progress { done: 1, fault: None });
        assert_eq!(peer.kicks(), 2);
        let result = Box::new(ctx).destroy();
        assert!(result.reclaimed_bytes > 0);
        assert_eq!(result.quarantined_bytes, 0);
        assert_eq!(peer.live_pages(), baseline);
    }
}
