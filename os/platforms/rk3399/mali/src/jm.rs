//! Mali-T860 Job Manager (`JS0..JS2`), power bring-up, cache maintenance, and `WRITE_VALUE` probe.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cell::Cell;
use makepad_os_core::drv::{Clock, Mmio};

use crate::desc::{JobHeader, JobType, VertexTilerJob, WriteValueJob};
use crate::mmu::{wait_as_idle, MaliMmu, MapFlags, PAGE_SIZE};
use crate::regs::{gpu, job, mmu as mmu_reg, JsStatus, JS_COMPUTE, JS_VERTEX_TILER, PRODUCT_T860};
use crate::{poll, poll_backoff, GpuAlloc, GpuBuf, MaliError};

const MS: u64 = 1_000_000;
/// How long a chain may take before its slot is stopped.
const CHAIN_TIMEOUT_NS: u64 = 1000 * MS;
/// The longest sleep between two looks at the hardware when nothing reports an MMU fault, which
/// is then found by looking.
const IRQ_SLICE_NS: u64 = 2 * MS;
/// The same while the MMU's interrupt ends a sleep too: only a line that failed is found this way.
const FAULT_SLICE_NS: u64 = 100 * MS;
/// Completions in a row the interrupt did not report, after which the job manager is polled.
const IRQ_MISSES: u32 = 3;

/// What ended a sleep on the job interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobIrqWake {
    Raised,
    TimedOut,
    /// The line is not there any more.
    Gone,
}

/// The job manager's interrupt line as the device's owner sees it. The line is level triggered
/// and stays masked once it fired until `unmask`.
pub trait JobIrq {
    /// Enables the line, that write complete on return. False when the line is gone.
    fn unmask(&self) -> bool;
    /// Sleeps until the line has fired since the last `wait`, `timeout_ns` at most.
    fn wait(&self, timeout_ns: u64) -> JobIrqWake;
    /// Whether an MMU or GPU fault ends a `wait` as well.
    fn faults(&self) -> bool { false }
}

/// Hardware identity and feature registers read from a live Mali-T860 MP4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuInfo {
    pub gpu_id: u32,
    pub product: u16,
    /// `(major, minor, status)` revision tuple — `(2, 0, 0)` on RK3399 Mali-T860 r2p0.
    pub revision: (u8, u8, u8),
    pub shader_present: u64,
    pub tiler_present: u64,
    pub l2_present: u64,
    pub l2_features: u32,
    pub tiler_features: u32,
    pub mem_features: u32,
    pub mmu_features: u32,
    pub as_present: u32,
    pub js_present: u32,
}

impl GpuInfo {
    pub fn read(mmio: &impl Mmio) -> Self {
        let gpu_id = mmio.r32(gpu::GPU_ID);
        Self {
            gpu_id,
            product: (gpu_id >> 16) as u16,
            revision: (
                ((gpu_id >> 12) & 0xF) as u8,
                ((gpu_id >> 4) & 0xFF) as u8,
                (gpu_id & 0xF) as u8,
            ),
            shader_present: mmio.r64(gpu::SHADER_PRESENT_LO),
            tiler_present: mmio.r64(gpu::TILER_PRESENT_LO),
            l2_present: mmio.r64(gpu::L2_PRESENT_LO),
            l2_features: mmio.r32(gpu::L2_FEATURES),
            tiler_features: mmio.r32(gpu::TILER_FEATURES),
            mem_features: mmio.r32(gpu::MEM_FEATURES),
            mmu_features: mmio.r32(gpu::MMU_FEATURES),
            as_present: mmio.r32(gpu::AS_PRESENT),
            js_present: mmio.r32(gpu::JS_PRESENT),
        }
    }

    pub const fn shader_cores(&self) -> u32 {
        self.shader_present.count_ones()
    }

    pub const fn va_bits(&self) -> u8 {
        (self.mmu_features & 0xFF) as u8
    }

    pub const fn pa_bits(&self) -> u8 {
        ((self.mmu_features >> 8) & 0xFF) as u8
    }
}

/// Complete hardware fault snapshot captured when a job fails on Mali-T860.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaliFaultInfo {
    pub slot: u32,
    pub js_status: JsStatus,
    pub js_status_raw: u32,
    pub gpu_fault_status: u32,
    pub gpu_fault_address: u64,
    pub as_fault_status: u32,
    pub as_fault_address: u64,
    pub job_exception_status: u32,
    pub job_fault_pointer: u64,
    /// The geometry pass whose JS1 chain faulted.
    pub pass: Option<PassInfo>,
    /// The first job of that chain that recorded a fault.
    pub job: Option<FaultedJob>,
}

/// What a geometry pass told the tiler about its framebuffer and polygon list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassInfo {
    pub desc_va: u64,
    pub size: [u32; 2],
    pub stride_bytes: u32,
    pub hierarchy_mask: u16,
    pub polygon_header: u32,
    /// The body bytes the framebuffer's bins need.
    pub polygon_body: u32,
    /// The size given to the hardware, header included.
    pub polygon_list_size: u32,
}

/// A faulted vertex or tiler job, read back from its descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultedJob {
    /// Position in the chain: draw `index / 2`, its vertex job before its tiler job.
    pub index: u32,
    pub chain_len: u32,
    pub job_type: JobType,
    pub va: u64,
    /// As the hardware wrote it; 0 when it named no address.
    pub fault_pointer: u64,
    /// Packed invocation count and shifts, draw word (mode, index type), index count - 1.
    pub invocations: u32,
    pub shifts: u32,
    pub draw_word: u32,
    pub last_index: u32,
    pub scissor: [u16; 4],
}

/// Persistent GPU scratch buffers reused across `submit_frame` calls (zero per-frame DMA alloc/MMU churn).
#[derive(Default)]
pub(crate) struct FrameScratch {
    pub poly_buf: Option<GpuBuf>,
    pub heap_buf: Option<GpuBuf>,
    pub vary_buf: Option<GpuBuf>,
    pub desc_buf: Option<GpuBuf>,
    pub clear_buf: Option<GpuBuf>,
    pub desc_shadow: Vec<u8>,
    pub descriptors: crate::draw::MaliFrameDescScratch,
}

/// Buffers retired by the GPU worker are still reachable from AS0. Batch
/// their invalidations at the next submission, before returning pages to DMA.
pub struct DeviceAlloc<A> {
    inner: Option<A>,
    retired: Vec<GpuBuf>,
}

impl<A> core::ops::Deref for DeviceAlloc<A> {
    type Target = A;
    fn deref(&self) -> &A {
        // Only Drop takes the allocator, after the last user has gone away.
        self.inner.as_ref().unwrap()
    }
}

impl<A> DeviceAlloc<A> {
    fn retire(&mut self, buf: GpuBuf) -> Result<(), MaliError> {
        self.retired.try_reserve(1).map_err(|_| MaliError::OutOfMemory)?;
        self.retired.push(buf);
        Ok(())
    }
}

impl<A: GpuAlloc> GpuAlloc for DeviceAlloc<A> {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        self.inner.as_mut()?.alloc_gpu(size, align)
    }

    fn alloc_pages(&mut self, size: usize) -> Option<GpuBuf> {
        self.inner.as_mut()?.alloc_pages(size)
    }

    fn page_runs(&self, buf: &GpuBuf) -> Option<alloc::sync::Arc<Vec<GpuBuf>>> {
        self.inner.as_ref()?.page_runs(buf)
    }

    fn read_pte(&self, buf: &GpuBuf, offset: usize) -> u64 {
        self.inner.as_ref().unwrap().read_pte(buf, offset)
    }

    fn write_pte(&mut self, buf: &GpuBuf, offset: usize, value: u64) {
        self.inner.as_mut().unwrap().write_pte(buf, offset, value);
    }

    fn publish_ptes(&self) {
        self.inner.as_ref().unwrap().publish_ptes();
    }

    fn write_rows(&mut self, buf: &GpuBuf, off: usize, stride: usize, row_bytes: usize, src: &[u8]) {
        self.inner.as_mut().unwrap().write_rows(buf, off, stride, row_bytes, src);
    }

    fn read_rows(&self, buf: &GpuBuf, off: usize, stride: usize, row_bytes: usize, dst: &mut [u8]) {
        self.inner.as_ref().unwrap().read_rows(buf, off, stride, row_bytes, dst);
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        // On OOM keep the mapping pinned. The allocator interface cannot
        // return an error and reusing a still-mapped page would corrupt RAM.
        let _ = self.retire(buf);
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        self.inner.as_ref().unwrap().read_buf(buf, offset, dst);
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        self.inner.as_mut().unwrap().write_buf(buf, offset, src);
    }
}

/// What one pass cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassTimes {
    /// [`MaliDevice::pass_id`] when the pass was enqueued.
    pub id: u32,
    /// CPU time to build and upload its descriptors.
    pub desc_ns: u64,
    /// Vertex and tiler time, from the start to when the CPU saw the end.
    pub js1_ns: u64,
    /// Fragment time. The vertex work of the pass after it can overlap it.
    pub js0_ns: u64,
    /// Elapsed GPU clock ticks over the JS0 interval, including stalls.
    pub js0_cycles: u64,
}

struct PendingTiler {
    head_offset: usize,
    fragment_va: u64,
    pass: PassInfo,
    job: PendingJob,
}

struct PendingJob {
    desc: GpuBuf,
    offset: usize,
    start_ns: u64,
    cycles: u64,
    times: PassTimes,
}

/// Live Mali-T860 MP4 hardware device owning MMIO, AS0 LPAE page tables, and its DMA allocator.
pub struct MaliDevice<M: Mmio, A: GpuAlloc> {
    pub mmio: M,
    pub alloc: DeviceAlloc<A>,
    pub info: GpuInfo,
    /// `SHADER_CONFIG` as read after reset and power-up, before the driver wrote it.
    pub shader_config_at_reset: u32,
    relax_type_check: bool,
    pub mmu: MaliMmu,
    pub as_nr: u32,
    pub(crate) mapped_fbs: BTreeMap<u64, usize>,
    pub(crate) scratch: FrameScratch,
    fragment_scratch: FrameScratch,
    tiler: Option<PendingTiler>,
    fragment: Option<PendingJob>,
    /// When the CPU first saw `fragment` finished, also while it waited for another slot.
    fragment_end: Cell<Option<(u64, u64)>>,
    /// Names the passes enqueued from now on in `pass_times`.
    pub pass_id: u32,
    /// The finished passes in order, while the owner asks for them (`Some`); it empties the list.
    pub pass_times: Option<Vec<PassTimes>>,
    hung: Cell<Option<MaliFaultInfo>>,
    /// Ends the waits for a chain. Without it, or once it proved deaf, they poll.
    pub job_irq: Option<Box<dyn JobIrq + Send>>,
    irq_missed: Cell<u32>,
    /// A fault was found by looking although its line should have ended the sleep.
    faults_missed: Cell<bool>,
    /// Last `submit_frame` hardware execution timings (nanoseconds) and GPU cycle counts.
    pub last_js1_ns: u64,
    pub last_js0_ns: u64,
    pub last_desc_ns: u64,
    pub last_js1_cycles: u64,
    pub last_js0_cycles: u64,
}

impl<M: Mmio, A: GpuAlloc> MaliDevice<M, A> {
    /// Identify Mali-T860, soft reset, power on L2 -> Tiler -> Shaders, configure AS0 48-bit
    /// LPAE MMU, clean/invalidate GPU caches, and unmask GPU/Job/MMU interrupts.
    ///
    /// `[PROVISIONAL]` (`docs/hw-specs/rk3399-mali-t860-midgard.md` section 3): sets
    /// [`gpu::SHADER_CONFIG_RELAX_TYPE_CHECK`], needed or not, until the render probe of section
    /// 3.1 has run.
    pub fn init(mmio: M, clock: &impl Clock, alloc: A) -> Result<Self, MaliError> {
        Self::init_with_relaxed_type_check(mmio, clock, alloc, true)
    }

    /// [`Self::init`] with a choice for `SHADER_CONFIG` bit 16. Each run of the render probe
    /// (section 3.1 of the spec) starts here, so a run with the bit clear never had it set since
    /// its reset. The value before the write is in [`Self::shader_config_at_reset`].
    pub fn init_with_relaxed_type_check(
        mmio: M,
        clock: &impl Clock,
        mut alloc: A,
        relax_type_check: bool,
    ) -> Result<Self, MaliError> {
        let info = GpuInfo::read(&mmio);
        if info.product != PRODUCT_T860 {
            return Err(MaliError::NotT860 { gpu_id: info.gpu_id });
        }

        // 1. Soft reset with interrupts masked.
        mmio.w32(gpu::GPU_IRQ_MASK, 0);
        mmio.w32(gpu::GPU_IRQ_CLEAR, !0);
        mmio.w32(gpu::GPU_COMMAND, gpu::CMD_SOFT_RESET);
        if !poll(clock, 100 * MS, 10_000, || {
            mmio.r32(gpu::GPU_IRQ_RAWSTAT) & gpu::IRQ_RESET_COMPLETED != 0
        }) {
            return Err(MaliError::Timeout("GPU soft reset"));
        }
        mmio.w32(gpu::GPU_IRQ_CLEAR, !0);

        // 2. Power on the units.
        let shader_config_at_reset = power_up(&mmio, clock, &info, relax_type_check)?;

        // 3. Build and activate AS0 4-level LPAE MMU.
        let as_nr = 0;
        let mut retired = Vec::new();
        retired.try_reserve(1).map_err(|_| MaliError::OutOfMemory)?;
        let mmu = MaliMmu::new(&mut alloc)?;
        // Install the Drop guard before the first AS_TRANSTAB write.
        let device = Self {
            mmio,
            alloc: DeviceAlloc { inner: Some(alloc), retired },
            info,
            shader_config_at_reset,
            relax_type_check,
            mmu,
            as_nr,
            mapped_fbs: BTreeMap::new(),
            scratch: FrameScratch::default(),
            fragment_scratch: FrameScratch::default(),
            tiler: None,
            fragment: None,
            fragment_end: Cell::new(None),
            pass_id: 0,
            pass_times: None,
            hung: Cell::new(None),
            job_irq: None,
            irq_missed: Cell::new(0),
            faults_missed: Cell::new(false),
            last_js1_ns: 0,
            last_js0_ns: 0,
            last_desc_ns: 0,
            last_js1_cycles: 0,
            last_js0_cycles: 0,
        };
        device.start(clock)?;
        Ok(device)
    }

    /// Attaches AS0 to a powered GPU, then clears and unmasks the GPU, Job Manager and MMU
    /// interrupts and starts the cycle counter.
    fn start(&self, clock: &impl Clock) -> Result<(), MaliError> {
        self.mmu.activate_as(&self.mmio, clock, self.as_nr)?;
        self.clean_invalidate_caches(clock)?;
        let mmio = &self.mmio;
        mmio.w32(gpu::GPU_IRQ_CLEAR, !0);
        mmio.w32(job::JOB_IRQ_CLEAR, !0);
        mmio.w32(mmu_reg::MMU_IRQ_CLEAR, !0);
        mmio.w32(gpu::GPU_IRQ_MASK, gpu::IRQ_DEFAULT);
        mmio.w32(job::JOB_IRQ_MASK, !0);
        mmio.w32(mmu_reg::MMU_IRQ_MASK, !0);
        mmio.w32(gpu::GPU_COMMAND, gpu::CMD_CYCLE_COUNT_START);
        Ok(())
    }

    /// Resets a GPU that hangs and starts it again on the same page tables: every mapping and all
    /// memory stay as they are, the passes in flight are gone. A probe job has run when this
    /// answers `Ok`; after an `Err` the device takes no jobs and may be reset again.
    pub fn reset(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        self.tiler = None;
        self.fragment = None;
        self.fragment_end.set(None);
        let hung = self.hung.take();
        let result = self.restart(clock);
        if result.is_err() && self.hung.get().is_none() {
            self.hung.set(hung);
        }
        result
    }

    fn restart(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let mmio = &self.mmio;
        mmio.w32(gpu::GPU_IRQ_MASK, 0);
        mmio.w32(job::JOB_IRQ_MASK, 0);
        mmio.w32(mmu_reg::MMU_IRQ_MASK, 0);
        if !pulse_reset(mmio, clock) {
            return Err(MaliError::Timeout("GPU reset"));
        }
        power_up(mmio, clock, &self.info, self.relax_type_check)?;
        self.start(clock)?;
        self.probe_write_value(clock)
    }

    /// Clean and invalidate all GPU caches (`GPU_COMMAND = CLEAN_INV_CACHES`).
    pub fn clean_invalidate_caches(&self, clock: &impl Clock) -> Result<(), MaliError> {
        clean_inv_caches_raw(&self.mmio, clock)
    }

    /// Only drain the list after the final AS_STATUS acknowledgement. A failed
    /// invalidate remains pending for retry or full-device shutdown.
    pub fn reclaim(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        if let Some(fault) = self.hung.get() {
            return Err(MaliError::GpuHung(fault));
        }
        if self.alloc.retired.is_empty() {
            return Ok(());
        }
        self.finish_frame(clock)?;
        let alloc = self.alloc.inner.as_mut().unwrap();
        let retired = &mut self.alloc.retired;
        retired.sort_unstable_by_key(|b| b.gpu_va());
        for &buf in retired.iter() {
            self.mapped_fbs.remove(&buf.gpu_va());
            self.mmu.unmap_buf(alloc, buf)?;
        }
        self.mmu.flush_pending(alloc, &self.mmio, clock, self.as_nr)?;
        for buf in retired.drain(..) {
            alloc.free_gpu(buf);
        }
        Ok(())
    }

    pub(crate) fn release(&mut self, clock: &impl Clock, buf: GpuBuf) -> Result<(), MaliError> {
        self.alloc.retire(buf)?;
        self.reclaim(clock)
    }

    /// Map a resource without flushing until all edits for this batch are complete.
    pub fn map_buf(&mut self, buf: &GpuBuf, flags: MapFlags) -> Result<(), MaliError> {
        self.mmu.map_buf(&mut self.alloc, buf, flags)?;
        if flags == MapFlags::GPU_CACHED_RW {
            self.mapped_fbs.insert(buf.gpu_va(), buf.len);
        }
        Ok(())
    }

    pub fn flush_mappings(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        self.mmu.flush_pending(self.alloc.inner.as_mut().unwrap(), &self.mmio, clock, self.as_nr)
    }

    /// Identity-map `[pa, pa + len)` in AS0 and flush AS0 page tables.
    pub fn map_identity_and_flush(
        &mut self,
        clock: &impl Clock,
        pa: u64,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        self.reclaim(clock)?;
        self.mmu.map_range_identity(&mut self.alloc, pa, len, flags)?;
        self.flush_mappings(clock)
    }

    /// Capture complete hardware fault status across GPU, MMU AS, Job Slot, and optional head job.
    pub fn capture_fault(&self, slot: u32, head_buf: Option<(&GpuBuf, usize)>) -> MaliFaultInfo {
        let js_status_raw = self.mmio.r32(job::js_reg(slot, job::JS_STATUS));
        let (job_exception_status, job_fault_pointer) = match head_buf {
            Some((buf, off)) => {
                let mut hdr_bytes = [0u8; JobHeader::SIZE];
                self.alloc.read_buf(buf, off, &mut hdr_bytes);
                match JobHeader::from_bytes(&hdr_bytes) {
                    Some(h) => (h.exception_status, h.fault_pointer),
                    None => (0, 0),
                }
            }
            None => (0, 0),
        };
        MaliFaultInfo {
            slot,
            js_status: JsStatus::from_raw(js_status_raw),
            js_status_raw,
            gpu_fault_status: self.mmio.r32(gpu::GPU_FAULTSTATUS),
            gpu_fault_address: self.mmio.r64(gpu::GPU_FAULTADDRESS_LO),
            as_fault_status: self.mmio.r32(mmu_reg::as_reg(self.as_nr, mmu_reg::AS_FAULTSTATUS)),
            as_fault_address: self.mmio.r64(mmu_reg::as_reg(self.as_nr, mmu_reg::AS_FAULTADDRESS_LO)),
            job_exception_status,
            job_fault_pointer,
            pass: None,
            job: None,
        }
    }

    /// Finds the first job of a faulted chain that recorded a fault and reads its descriptors back.
    fn faulted_job(&self, desc: &GpuBuf) -> Option<(u32, FaultedJob)> {
        let jobs = &self.scratch.descriptors.vt_jobs;
        for (index, &(va, off)) in jobs.iter().enumerate() {
            let mut bytes = [0; VertexTilerJob::SIZE];
            self.alloc.read_buf(desc, off as usize, &mut bytes);
            let Some(h) = bytes.first_chunk().and_then(JobHeader::from_bytes) else { continue };
            if !JsStatus::from_raw(h.exception_status).is_fault() { continue; }
            let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
            let viewport = u64::from(word(0xA0)) | u64::from(word(0xA4)) << 32;
            let mut scissor = [0; 8];
            if let Some(at) = viewport.checked_sub(desc.gpu_va()).filter(|&at| at + 32 <= desc.len as u64) {
                self.alloc.read_buf(desc, at as usize + 0x18, &mut scissor);
            }
            return Some((h.exception_status, FaultedJob {
                index: index as u32,
                chain_len: jobs.len() as u32,
                job_type: h.job_type,
                va,
                fault_pointer: h.fault_pointer,
                invocations: word(0x20),
                shifts: word(0x24),
                draw_word: word(0x28),
                last_index: word(0x34),
                scissor: core::array::from_fn(|i| u16::from_le_bytes([scissor[i * 2], scissor[i * 2 + 1]])),
            }));
        }
        None
    }

    /// Submit a 64-byte-aligned job chain at `head_gpu_va` to Job Slot `slot` (`0..=2`),
    /// poll until `DONE` or `FAILED`, and return full fault diagnostics on error.
    pub fn submit_chain(
        &self,
        clock: &impl Clock,
        slot: u32,
        head_gpu_va: u64,
        head_buf: Option<(&GpuBuf, usize)>,
    ) -> Result<(), MaliError> {
        if self.tiler.is_some() || self.fragment.is_some() {
            return Err(MaliError::InvalidArg("finish queued passes before a standalone job"));
        }
        self.start_chain(slot, head_gpu_va)?;
        self.wait_chain(clock, slot, head_buf)
    }

    fn start_chain(&self, slot: u32, head_gpu_va: u64) -> Result<(), MaliError> {
        if let Some(fault) = self.hung.get() {
            return Err(MaliError::GpuHung(fault));
        }
        if slot >= crate::regs::NUM_JS {
            return Err(MaliError::InvalidArg("job slot out of range 0..2"));
        }
        if head_gpu_va & 0x3F != 0 || head_gpu_va == 0 {
            return Err(MaliError::InvalidArg("job head VA must be nonzero and 64-byte aligned"));
        }

        let done_bit = job::irq_done(slot);
        let fail_bit = job::irq_failed(slot);
        let irq_mask = done_bit | fail_bit;

        // Clear any stale completion/failure bit for this slot before starting.
        self.mmio.w32(job::JOB_IRQ_CLEAR, irq_mask);

        // Program NEXT registers and trigger START.
        let affinity = if self.info.shader_present != 0 {
            self.info.shader_present
        } else {
            0xF
        };
        self.mmio.w64(job::js_reg(slot, job::JS_HEAD_NEXT_LO), head_gpu_va);
        self.mmio.w64(job::js_reg(slot, job::JS_AFFINITY_NEXT_LO), affinity);
        self.mmio.w32(job::js_reg(slot, job::JS_CONFIG_NEXT), job::cfg_default(self.as_nr));
        self.mmio.w32(job::js_reg(slot, job::JS_COMMAND_NEXT), job::CMD_START);

        Ok(())
    }

    fn wait_chain(
        &self,
        clock: &impl Clock,
        slot: u32,
        head_buf: Option<(&GpuBuf, usize)>,
    ) -> Result<(), MaliError> {
        if let Some(fault) = self.hung.get() {
            return Err(MaliError::GpuHung(fault));
        }
        let fail_bit = job::irq_failed(slot);
        let irq_mask = job::irq_done(slot) | fail_bit;
        // Wait up to 1000 ms for DONE, FAILED, or MMU fault interrupt bit.
        let mmu_mask = mmu_reg::irq_page_fault(self.as_nr) | mmu_reg::irq_bus_error(self.as_nr);
        let ended = || {
            let raw = self.mmio.r32(job::JOB_IRQ_RAWSTAT);
            self.note_fragment_end(clock, raw);
            (raw & irq_mask != 0)
                || (self.mmio.r32(mmu_reg::MMU_IRQ_RAWSTAT) & mmu_mask != 0)
        };
        let start = clock.now_ns();
        let completed = self.sleep_until(clock, irq_mask, &ended) || {
            let left = CHAIN_TIMEOUT_NS.saturating_sub(clock.now_ns().wrapping_sub(start));
            // Keep both fallback intervals above the PAL clock's short spin threshold.
            poll_backoff(clock, left, 100_000, 20_000, 200_000, &ended)
        };
        if !completed {
            let fault = self.capture_fault(slot, head_buf);
            let err = self.quiesce_slot_or_reset(clock, fault);
            self.mmio.w32(job::JOB_IRQ_CLEAR, irq_mask);
            return Err(err);
        }

        let mmu_irq = self.mmio.r32(mmu_reg::MMU_IRQ_RAWSTAT);
        if mmu_irq & mmu_mask != 0 {
            let fault = self.capture_fault(slot, head_buf);
            // A fault belongs to the address space, not necessarily to the
            // slot being waited on. Stop its peer before detaching AS0.
            if slot != crate::regs::JS_FRAGMENT && self.fragment.is_some() {
                let peer = self.capture_fault(crate::regs::JS_FRAGMENT, None);
                if let err @ MaliError::GpuHung(_) = self.quiesce_slot_or_reset(clock, peer) {
                    return Err(err);
                }
            }
            // Midgard MMU page-fault recovery:
            // 1. Switch AS to UNMAPPED (`CMD_UPDATE`) so the stalled faulting bus transaction
            //    terminates cleanly instead of holding the MMU pipeline wedged forever.
            self.mmio.w64(mmu_reg::as_reg(self.as_nr, mmu_reg::AS_TRANSTAB_LO), 0);
            self.mmio.w32(
                mmu_reg::as_reg(self.as_nr, mmu_reg::AS_COMMAND),
                mmu_reg::CMD_UPDATE,
            );
            let detached = poll(clock, 10 * MS, 500, || {
                self.mmio.r32(mmu_reg::as_reg(self.as_nr, mmu_reg::AS_STATUS))
                    & mmu_reg::AS_STATUS_ACTIVE
                    == 0
            });
            // 2. Hard-stop the faulting job slot and wait for it to stop.
            let err = self.quiesce_slot_or_reset(clock, fault);
            if matches!(err, MaliError::GpuHung(_)) {
                return Err(err);
            }
            // 3. Clear latched MMU and Job IRQs, then restore AS page tables.
            self.mmio.w32(mmu_reg::MMU_IRQ_CLEAR, !0);
            self.mmio.w32(job::JOB_IRQ_CLEAR, irq_mask);
            if !detached || self.mmu.restore_as(&self.mmio, clock, self.as_nr, fault.as_fault_address).is_err() {
                self.hung.set(Some(fault));
                return Err(MaliError::GpuHung(fault));
            }
            return Err(err);
        }

        let raw_irq = self.mmio.r32(job::JOB_IRQ_RAWSTAT);
        self.mmio.w32(job::JOB_IRQ_CLEAR, raw_irq & irq_mask);

        let js_raw = self.mmio.r32(job::js_reg(slot, job::JS_STATUS));
        let js_status = JsStatus::from_raw(js_raw);

        if raw_irq & fail_bit != 0
            || (js_status != JsStatus::Done && js_status != JsStatus::NotStarted)
        {
            let fault = self.capture_fault(slot, head_buf);
            return Err(if js_status == JsStatus::Active || fault.js_status == JsStatus::Active {
                self.quiesce_slot_or_reset(clock, fault)
            } else {
                MaliError::JobFault(fault)
            });
        }

        // Also check the head job's written-back exception_status when available.
        if let Some((buf, off)) = head_buf {
            let exc = self.alloc.read_u32(buf, off);
            if exc != 0 && JsStatus::from_raw(exc) != JsStatus::Done {
                let fault = self.capture_fault(slot, Some((buf, off)));
                return Err(if fault.js_status == JsStatus::Active {
                    self.quiesce_slot_or_reset(clock, fault)
                } else {
                    MaliError::JobFault(fault)
                });
            }
        }
        Ok(())
    }

    /// Sleeps on the job interrupt until `ended`. False when the caller has to poll for what is
    /// left of the chain's time: no line, a deaf one, or none left.
    fn sleep_until(&self, clock: &impl Clock, irq_mask: u32, ended: &impl Fn() -> bool) -> bool {
        let Some(irq) = self.job_irq.as_ref().filter(|_| self.irq_missed.get() < IRQ_MISSES) else { return false };
        let start = clock.now_ns();
        loop {
            if ended() { return true; }
            let left = CHAIN_TIMEOUT_NS.saturating_sub(clock.now_ns().wrapping_sub(start));
            if left == 0 { return false; }
            // A slot that ended keeps its status until it is retired, and would hold the line up:
            // only this wait's slot may raise it, and the fragment job's end until it is noted.
            let mut watched = irq_mask;
            if self.fragment.is_some() && self.fragment_end.get().is_none() {
                watched |= job::irq_done(crate::regs::JS_FRAGMENT) | job::irq_failed(crate::regs::JS_FRAGMENT);
            }
            self.mmio.w32(job::JOB_IRQ_MASK, watched);
            let faults = irq.faults() && !self.faults_missed.get();
            if faults {
                // Completions of resets and cache commands are polled for and keep their status.
                self.mmio.w32(gpu::GPU_IRQ_MASK, gpu::IRQ_GPU_FAULT | gpu::IRQ_MULTIPLE_GPU_FAULTS);
            }
            // A look after the unmask, for an end the line was masked for.
            let wake = if irq.unmask() {
                if ended() { return true; }
                irq.wait(left.min(if faults { FAULT_SLICE_NS } else { IRQ_SLICE_NS }))
            } else {
                JobIrqWake::Gone
            };
            if faults {
                if wake == JobIrqWake::TimedOut && self.mmio.r32(mmu_reg::MMU_IRQ_RAWSTAT) != 0 {
                    self.faults_missed.set(true);
                }
                // The job's own status tells how it ended; a fault left standing would hold the
                // line up.
                let raw = self.mmio.r32(gpu::GPU_IRQ_RAWSTAT) & (gpu::IRQ_GPU_FAULT | gpu::IRQ_MULTIPLE_GPU_FAULTS);
                if raw != 0 { self.mmio.w32(gpu::GPU_IRQ_CLEAR, raw); }
            }
            match wake {
                JobIrqWake::Raised => self.irq_missed.set(0),
                JobIrqWake::TimedOut if self.mmio.r32(job::JOB_IRQ_RAWSTAT) & watched == 0 => {}
                JobIrqWake::TimedOut => self.irq_missed.set(self.irq_missed.get() + 1),
                JobIrqWake::Gone => self.irq_missed.set(IRQ_MISSES),
            }
            if self.irq_missed.get() >= IRQ_MISSES { return false; }
        }
    }

    fn fragment_stamp(&self, clock: &impl Clock) -> (u64, u64) {
        // The counter can roll its low word between the two MMIO reads.
        let mut hi = self.mmio.r32(gpu::CYCLE_COUNT_HI);
        loop {
            let ns = clock.now_ns();
            let lo = self.mmio.r32(gpu::CYCLE_COUNT_LO);
            let next = self.mmio.r32(gpu::CYCLE_COUNT_HI);
            if hi == next { return (ns, (u64::from(hi) << 32) | u64::from(lo)); }
            hi = next;
        }
    }

    fn note_fragment_end(&self, clock: &impl Clock, raw_irq: u32) {
        let ended = job::irq_done(crate::regs::JS_FRAGMENT) | job::irq_failed(crate::regs::JS_FRAGMENT);
        if self.fragment.is_some() && self.fragment_end.get().is_none() && raw_irq & ended != 0 {
            self.fragment_end.set(Some(self.fragment_stamp(clock)));
        }
    }

    /// Advance the preceding pass to JS0. Only rotate when a second
    /// pass overlaps it, so single-pass frames reuse one set of buffers.
    pub(crate) fn begin_pass(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        self.promote_tiler(clock)?;
        if self.fragment.as_ref().is_some_and(|p| self.scratch.desc_buf == Some(p.desc)
            || self.scratch.clear_buf == Some(p.desc)) {
            core::mem::swap(&mut self.fragment_scratch, &mut self.scratch);
        }
        Ok(())
    }

    pub(crate) fn enqueue_chains(
        &mut self,
        clock: &impl Clock,
        tiler: Option<((u64, u32), PassInfo)>,
        desc: GpuBuf,
        fragment_va: u64,
        offset: usize,
        desc_ns: u64,
    ) -> Result<(), MaliError> {
        // The fragment job may have ended while the CPU built this pass.
        self.note_fragment_end(clock, self.mmio.r32(job::JOB_IRQ_RAWSTAT));
        let times = PassTimes { id: self.pass_id, desc_ns, ..PassTimes::default() };
        if let Some(((head, off), pass)) = tiler {
            // JS0 from the preceding pass can still be active here.
            let job = PendingJob { desc, offset, start_ns: clock.now_ns(), cycles: self.mmio.r64(gpu::CYCLE_COUNT_LO), times };
            self.start_chain(JS_VERTEX_TILER, head)?;
            self.tiler = Some(PendingTiler { head_offset: off as usize, fragment_va, pass, job });
            Ok(())
        } else {
            self.start_fragment(clock, desc, fragment_va, offset, times)
        }
    }

    fn promote_tiler(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let Some(t) = self.finish_tiler(clock)? else { return Ok(()) };
        self.start_fragment(clock, t.job.desc, t.fragment_va, t.job.offset, t.job.times)
    }

    /// Waits for the pending vertex and tiler work; its fragment job may start then.
    fn finish_tiler(&mut self, clock: &impl Clock) -> Result<Option<PendingTiler>, MaliError> {
        let Some(mut t) = self.tiler.take() else { return Ok(None) };
        let p = &mut t.job;
        let result = self.wait_chain(clock, JS_VERTEX_TILER, Some((&p.desc, t.head_offset)));
        self.last_js1_ns = clock.now_ns().wrapping_sub(p.start_ns);
        p.times.js1_ns = self.last_js1_ns;
        self.last_js1_cycles = self.mmio.r64(gpu::CYCLE_COUNT_LO).wrapping_sub(p.cycles);
        if let Err(mut err) = result {
            if let MaliError::JobFault(fault) | MaliError::GpuHung(fault) = &mut err {
                fault.pass = Some(t.pass);
                if let Some((exception, job)) = self.faulted_job(&p.desc) {
                    fault.job_exception_status = exception;
                    fault.job_fault_pointer = if job.fault_pointer == 0 { job.va } else { job.fault_pointer };
                    fault.job = Some(job);
                }
            }
            return Err(err);
        }
        Ok(Some(t))
    }

    fn start_fragment(&mut self, clock: &impl Clock, desc: GpuBuf, va: u64, offset: usize, times: PassTimes) -> Result<(), MaliError> {
        self.retire_fragment(clock)?;
        let (start_ns, cycles) = self.fragment_stamp(clock);
        self.start_chain(crate::regs::JS_FRAGMENT, va)?;
        self.fragment_end.set(None);
        self.fragment = Some(PendingJob { desc, offset, start_ns, cycles, times });
        Ok(())
    }

    fn retire_fragment(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let Some(p) = &self.fragment else { return Ok(()) };
        let result = self.wait_chain(clock, crate::regs::JS_FRAGMENT, Some((&p.desc, p.offset)));
        let (end, cycles) = self.fragment_end.take().unwrap_or_else(|| self.fragment_stamp(clock));
        self.last_js0_cycles = cycles.wrapping_sub(p.cycles);
        self.last_js0_ns = end.wrapping_sub(p.start_ns);
        if let Some(times) = &mut self.pass_times {
            times.push(PassTimes { js0_ns: self.last_js0_ns, js0_cycles: self.last_js0_cycles, ..p.times });
        }
        self.fragment = None;
        result
    }

    /// Retires every pass but the last, whose fragment job is left running until
    /// [`Self::finish_frame`]: the images drawn before it are complete then. Answers for the
    /// passes before the last one, then for the last one so far.
    pub fn finish_all_but_last(&mut self, clock: &impl Clock) -> (Result<(), MaliError>, Result<(), MaliError>) {
        // JS1 first: a page fault it raises also stops JS0, and must not pass for a finished image.
        let last = self.finish_tiler(clock);
        let drawn = self.retire_fragment(clock);
        let started = match last {
            Ok(Some(t)) if drawn.is_ok() => self.start_fragment(clock, t.job.desc, t.fragment_va, t.job.offset, t.job.times),
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        };
        (drawn, started)
    }

    /// Retire both slots before presenting, modifying or releasing any of
    /// their inputs. Also drain the peer when the last tiler failed.
    pub fn finish_frame(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let result = self.promote_tiler(clock);
        self.retire_fragment(clock).and(result)
    }

    fn quiesce_slot_or_reset(&self, clock: &impl Clock, fault: MaliFaultInfo) -> MaliError {
        let slot = fault.slot;
        self.mmio.w32(job::js_reg(slot, job::JS_COMMAND), job::CMD_HARD_STOP);
        if poll(clock, 20 * MS, 1_000, || {
            JsStatus::from_raw(self.mmio.r32(job::js_reg(slot, job::JS_STATUS))) != JsStatus::Active
        }) {
            return MaliError::JobFault(fault);
        }

        pulse_reset(&self.mmio, clock);
        self.hung.set(Some(fault));
        MaliError::GpuHung(fault)
    }

    /// Minimal 1 ms hardware silicon smoke test: submits a 64-byte write-value job
    /// (`WriteValueType::Zero`) targeting a `0xDEAD_BEEF_CAFE_BABE` sentinel in DMA RAM,
    /// proving AS0 LPAE MMU translation, Job Manager submission, and DMA coherency end-to-end.
    pub fn probe_write_value(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        const SENTINEL: u64 = 0xDEAD_BEEF_CAFE_BABE;
        const SENTINEL_OFF: usize = 0x100;

        let buf = self.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        let map_res = self.map_identity_and_flush(clock, buf.pa, buf.len, MapFlags::DMA_RW);
        if let Err(e) = map_res {
            self.release(clock, buf)?;
            return Err(e);
        }

        self.alloc.write_u64(&buf, SENTINEL_OFF, SENTINEL);
        let target_va = buf.pa + SENTINEL_OFF as u64;
        let job = WriteValueJob::write_zero(1, target_va);
        self.alloc.write_buf(&buf, 0, &job.to_bytes());

        // Prefer JS2 (Compute/WriteValue); fall back to JS1 if JS2 is absent.
        let slot = if self.info.js_present & (1 << JS_COMPUTE) != 0 {
            JS_COMPUTE
        } else {
            JS_VERTEX_TILER
        };

        let run_res = self.submit_chain(clock, slot, buf.pa, Some((&buf, 0)));
        if matches!(run_res, Err(MaliError::GpuHung(_))) {
            self.alloc.retire(buf)?;
            return run_res;
        }
        let observed = self.alloc.read_u64(&buf, SENTINEL_OFF);
        self.release(clock, buf)?;

        run_res?;
        if observed != 0 {
            return Err(MaliError::WriteValueMismatch { observed });
        }
        Ok(())
    }

    /// Power down shader cores, tiler, and L2, and release MMU tables and frame scratch buffers.
    pub fn shutdown(self) {
        drop(self);
    }
}

/// Drop has no borrowed Clock. Use the same finite polling budgets without
/// sleeping or depending on scheduler services during teardown.
struct SpinClock;

impl Clock for SpinClock {
    fn now_ns(&self) -> u64 { 0 }
    fn wait(&self, _: u64) { core::hint::spin_loop() }
}

impl<M: Mmio, A: GpuAlloc> MaliDevice<M, A> {
    /// Shut down with a monotonic clock and report a failed hardware acknowledgement.
    pub fn try_shutdown(mut self, clock: &impl Clock) -> Result<(), MaliError> {
        self.finish_shutdown(clock)
    }

    fn finish_shutdown(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let Some(mut alloc) = self.alloc.inner.take() else { return Ok(()) };
        if let Err(err) = quiesce(&self.mmio, clock) {
            // A live DMA master may still reference every table and buffer.
            core::mem::forget(alloc);
            return Err(err);
        }
        for buf in self.alloc.retired.drain(..) {
            alloc.free_gpu(buf);
        }
        for scratch in [&self.scratch, &self.fragment_scratch] {
            for b in [scratch.poly_buf, scratch.heap_buf, scratch.vary_buf, scratch.desc_buf, scratch.clear_buf]
                .into_iter().flatten()
            {
                alloc.free_gpu(b);
            }
        }
        self.mmu.release_tables(&mut alloc);
        Ok(())
    }
}

impl<M: Mmio, A: GpuAlloc> Drop for MaliDevice<M, A> {
    fn drop(&mut self) {
        let _ = self.finish_shutdown(&SpinClock);
    }
}

/// Whether this is a T860 with no job running: at this moment, if its owner is still at work.
pub fn slots_idle(mmio: &impl Mmio) -> bool {
    let info = GpuInfo::read(mmio);
    info.product == PRODUCT_T860
        && (0..crate::regs::NUM_JS).filter(|&s| info.js_present & (1 << s) != 0)
            .all(|s| JsStatus::from_raw(mmio.r32(job::js_reg(s, job::JS_STATUS))) != JsStatus::Active)
}

/// Stop a T860 after all submitters have stopped, including at a kernel handoff
/// where the device owner may be parked. No allocator or driver locks needed.
pub fn quiesce(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), MaliError> {
    let info = GpuInfo::read(mmio);
    if info.product != PRODUCT_T860 {
        return Err(MaliError::NotT860 { gpu_id: info.gpu_id });
    }
    mmio.w32(gpu::GPU_IRQ_MASK, 0);
    mmio.w32(job::JOB_IRQ_MASK, 0);
    mmio.w32(mmu_reg::MMU_IRQ_MASK, 0);
    mmio.w32(gpu::GPU_COMMAND, gpu::CMD_CYCLE_COUNT_STOP);
    let slots = (0..crate::regs::NUM_JS).filter(|&s| info.js_present & (1 << s) != 0);
    for slot in slots.clone() {
        mmio.w32(job::js_reg(slot, job::JS_COMMAND_NEXT), job::CMD_NOP);
        mmio.w32(job::js_reg(slot, job::JS_COMMAND), job::CMD_HARD_STOP);
    }
    if !poll(clock, 20 * MS, 1_000, || {
        slots.clone().all(|s| JsStatus::from_raw(mmio.r32(job::js_reg(s, job::JS_STATUS))) != JsStatus::Active)
    }) {
        return Err(MaliError::Timeout("job slots idle"));
    }

    wait_as_idle(mmio, clock, 0)?;
    let tt = mmu_reg::as_reg(0, mmu_reg::AS_TRANSTAB_LO);
    if mmio.r64(tt) != 0 {
        // No jobs can run after HARD_STOP. Drain writes before detaching
        // AS0; the reset below discards its translations before DMA reuse.
        clean_inv_caches_raw(mmio, clock)?;
        mmio.w64(tt, 0);
        mmio.w32(mmu_reg::as_reg(0, mmu_reg::AS_COMMAND), mmu_reg::CMD_UPDATE);
        wait_as_idle(mmio, clock, 0)?;
        if mmio.r64(tt) != 0 {
            return Err(MaliError::MmuFault("AS0 still attached"));
        }
    }
    mmio.w32(gpu::GPU_IRQ_CLEAR, gpu::IRQ_RESET_COMPLETED);
    mmio.w32(gpu::GPU_COMMAND, gpu::CMD_SOFT_RESET);
    if !poll(clock, 100 * MS, 10_000, || {
        mmio.r32(gpu::GPU_IRQ_RAWSTAT) & gpu::IRQ_RESET_COMPLETED != 0
            && mmio.r32(gpu::GPU_STATUS) & gpu::STATUS_ACTIVE == 0
    }) {
        return Err(MaliError::Timeout("GPU shutdown reset"));
    }
    for (unit, mask, off, ready, trans) in [
        ("shader", info.shader_present, gpu::SHADER_PWROFF_LO, gpu::SHADER_READY_LO, gpu::SHADER_PWRTRANS_LO),
        ("tiler", info.tiler_present, gpu::TILER_PWROFF_LO, gpu::TILER_READY_LO, gpu::TILER_PWRTRANS_LO),
        ("l2", info.l2_present, gpu::L2_PWROFF_LO, gpu::L2_READY_LO, gpu::L2_PWRTRANS_LO),
    ] {
        mmio.w64(off, mask);
        if !poll(clock, 100 * MS, 10_000, || mmio.r64(trans) == 0 && mmio.r64(ready) == 0) {
            return Err(MaliError::PowerTimeout { unit });
        }
    }
    Ok(())
}

/// Resets the GPU, the hard way if the soft one does not complete. Whether one did.
fn pulse_reset(mmio: &impl Mmio, clock: &impl Clock) -> bool {
    [gpu::CMD_SOFT_RESET, gpu::CMD_HARD_RESET].into_iter().any(|command| {
        mmio.w32(gpu::GPU_IRQ_CLEAR, gpu::IRQ_RESET_COMPLETED);
        mmio.w32(gpu::GPU_COMMAND, command);
        poll(clock, 100 * MS, 10_000, || mmio.r32(gpu::GPU_IRQ_RAWSTAT) & gpu::IRQ_RESET_COMPLETED != 0)
    })
}

/// Powers the units of a GPU that was just reset, in architectural order: L2, tiler, shader
/// cores. Then sets `SHADER_CONFIG` and answers what the reset had left there.
fn power_up(mmio: &impl Mmio, clock: &impl Clock, info: &GpuInfo, relax_type_check: bool) -> Result<u32, MaliError> {
    power_unit(mmio, clock, gpu::L2_PWRON_LO, gpu::L2_READY_LO, info.l2_present, "l2")?;
    power_unit(mmio, clock, gpu::TILER_PWRON_LO, gpu::TILER_READY_LO, info.tiler_present, "tiler")?;
    power_unit(mmio, clock, gpu::SHADER_PWRON_LO, gpu::SHADER_READY_LO, info.shader_present, "shader")?;

    // [PROVISIONAL] Type check of load/store against attribute formats
    // (`docs/hw-specs/rk3399-mali-t860-midgard.md` section 3). The reset restored the register,
    // so this is repeated after each one, and no other bit changes.
    let at_reset = mmio.r32(gpu::SHADER_CONFIG);
    let others = at_reset & !gpu::SHADER_CONFIG_RELAX_TYPE_CHECK;
    let relax = if relax_type_check { gpu::SHADER_CONFIG_RELAX_TYPE_CHECK } else { 0 };
    mmio.w32(gpu::SHADER_CONFIG, others | relax);
    Ok(at_reset)
}

fn power_unit(
    mmio: &impl Mmio,
    clock: &impl Clock,
    pwron: u32,
    ready: u32,
    mask: u64,
    unit: &'static str,
) -> Result<(), MaliError> {
    if mask == 0 {
        return Ok(());
    }
    mmio.w64(pwron, mask);
    if poll(clock, 100 * MS, 10_000, || mmio.r64(ready) & mask == mask) {
        Ok(())
    } else {
        Err(MaliError::PowerTimeout { unit })
    }
}

fn clean_inv_caches_raw(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), MaliError> {
    mmio.w32(gpu::GPU_IRQ_CLEAR, gpu::IRQ_CLEAN_CACHES_COMPLETED);
    mmio.w32(gpu::GPU_COMMAND, gpu::CMD_CLEAN_INV_CACHES);
    if !poll(clock, 50 * MS, 2_000, || {
        mmio.r32(gpu::GPU_IRQ_RAWSTAT) & gpu::IRQ_CLEAN_CACHES_COMPLETED != 0
    }) {
        return Err(MaliError::Timeout("GPU CLEAN_INV_CACHES"));
    }
    mmio.w32(gpu::GPU_IRQ_CLEAR, gpu::IRQ_CLEAN_CACHES_COMPLETED);
    Ok(())
}

#[cfg(test)]
#[test]
fn mmu_fault_stops_only_a_distinct_fragment_peer_before_detaching() {
    use crate::desc::{ColorTargetFormat, MfbdColorTarget};
    use crate::draw::PassTargets;
    use crate::mock::{FakeClock, MockMaliHw};
    use crate::regs::JS_FRAGMENT;
    for slot in [JS_FRAGMENT, JS_VERTEX_TILER] {
        let (hw, alloc) = MockMaliHw::new(1 << 20);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
        let buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let target = MfbdColorTarget::new_linear(buf.pa, 64, ColorTargetFormat::Bgra8888Linear, Some([0.; 4]));
        dev.enqueue_clear(&clock, 16, 16, PassTargets::single(target)).unwrap();
        let first = hw.writes().len();
        hw.set_reg(mmu_reg::MMU_IRQ_RAWSTAT, mmu_reg::irq_page_fault(dev.as_nr));
        let result = if slot == JS_FRAGMENT { dev.finish_frame(&clock) } else { dev.wait_chain(&clock, slot, None) };
        let MaliError::JobFault(fault) = result.unwrap_err() else { panic!("expected a recoverable fault") };
        assert_eq!(fault.slot, slot);
        let detach = (mmu_reg::as_reg(dev.as_nr, mmu_reg::AS_TRANSTAB_LO), 0);
        let stop = |s| (job::js_reg(s, job::JS_COMMAND), job::CMD_HARD_STOP);
        let actions: Vec<_> = hw.writes()[first..].iter().copied()
            .filter(|&w| w == detach || w == stop(JS_FRAGMENT) || w == stop(JS_VERTEX_TILER)).collect();
        if slot == JS_FRAGMENT {
            assert_eq!(actions, [detach, stop(JS_FRAGMENT)]);
        } else {
            assert_eq!(actions, [stop(JS_FRAGMENT), detach, stop(JS_VERTEX_TILER)]);
        }
        dev.finish_frame(&clock).unwrap();
        dev.enqueue_clear(&clock, 16, 16, PassTargets::single(target)).unwrap();
        dev.finish_frame(&clock).unwrap();
    }
}

#[cfg(test)]
#[test]
fn fragment_clock_stops_at_the_first_observed_end_even_when_retired_late() {
    use crate::mock::{FakeClock, MockMaliHw};
    use crate::desc::{ColorTargetFormat, MfbdColorTarget};
    use crate::draw::PassTargets;
    let (hw, alloc) = MockMaliHw::new(1 << 20);
    let clock = FakeClock::default();
    let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
    let buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
    let target = MfbdColorTarget::new_linear(buf.pa, 64, ColorTargetFormat::Bgra8888Linear, Some([0.; 4]));
    dev.pass_times = Some(Vec::new());
    hw.set_reg(gpu::CYCLE_COUNT_LO, 0xffff_0000);
    dev.enqueue_clear(&clock, 16, 16, PassTargets::single(target)).unwrap();
    clock.wait(MS);
    hw.set_reg(gpu::CYCLE_COUNT_HI, 1);
    hw.set_reg(gpu::CYCLE_COUNT_LO, 600_000 - 0x10000);
    dev.note_fragment_end(&clock, hw.get_reg(job::JOB_IRQ_RAWSTAT));
    clock.wait(2 * MS);
    hw.set_reg(gpu::CYCLE_COUNT_LO, 1_800_000 - 0x10000);
    dev.finish_frame(&clock).unwrap();
    assert_eq!((dev.last_js0_ns, dev.last_js0_cycles), (MS, 600_000));
    // With no intervening work it is the wait itself that sees completion.
    dev.enqueue_clear(&clock, 16, 16, PassTargets::single(target)).unwrap();
    clock.wait(2 * MS);
    hw.set_reg(gpu::CYCLE_COUNT_LO, 3_000_000 - 0x10000);
    dev.finish_frame(&clock).unwrap();
    let times = dev.pass_times.as_ref().unwrap();
    assert_eq!(times.len(), 2);
    assert_eq!((times[0].js0_ns, times[0].js0_cycles), (MS, 600_000));
    assert_eq!((times[1].js0_ns, times[1].js0_cycles), (2 * MS, 1_200_000));
}

#[cfg(test)]
#[test]
fn shader_config_type_check_bit_follows_the_init_choice() {
    const RELAX: u32 = gpu::SHADER_CONFIG_RELAX_TYPE_CHECK;
    let clock = crate::mock::FakeClock::default();
    // (value after reset, choice, value written); `None` is the plain `init`.
    for (reset, choice, written) in [
        (0x0000_0021, None, RELAX | 0x21),
        (0x0000_0021, Some(true), RELAX | 0x21),
        (0x0000_0021, Some(false), 0x21),
        (RELAX | 0x21, Some(false), 0x21),
    ] {
        let (hw, alloc) = crate::mock::MockMaliHw::new(1 << 20);
        hw.set_reg(gpu::SHADER_CONFIG, reset);
        let dev = match choice {
            None => MaliDevice::init(hw.clone(), &clock, alloc),
            Some(relax) => MaliDevice::init_with_relaxed_type_check(hw.clone(), &clock, alloc, relax),
        }
        .unwrap();
        assert_eq!(dev.shader_config_at_reset, reset);
        let writes: Vec<_> = hw.writes().into_iter().filter(|w| w.0 == gpu::SHADER_CONFIG).collect();
        assert_eq!(writes, [(gpu::SHADER_CONFIG, written)]);
    }
}

#[cfg(test)]
#[test]
fn jm_completion_wait_uses_sleep_intervals_even_for_short_jobs() {
    #[derive(Default)]
    struct RecordingClock {
        now: std::cell::Cell<u64>,
        waits: std::cell::RefCell<Vec<u64>>,
    }
    impl Clock for RecordingClock {
        fn now_ns(&self) -> u64 { self.now.get() }
        fn wait(&self, ns: u64) {
            self.waits.borrow_mut().push(ns);
            self.now.set(self.now.get() + ns);
        }
    }

    // Hold the real job's completion bit low for 1 ms. The caller follows submit_chain,
    // including the normal command submission, fault checks and DMA result validation.
    struct DelayedCompletion<'a> {
        hw: crate::mock::MockMaliHw,
        clock: &'a RecordingClock,
    }
    impl Mmio for DelayedCompletion<'_> {
        fn r8(&self, off: u32) -> u8 { self.hw.r8(off) }
        fn r16(&self, off: u32) -> u16 { self.hw.r16(off) }
        fn r32(&self, off: u32) -> u32 {
            if off == job::JOB_IRQ_RAWSTAT && self.clock.now_ns() < MS { 0 } else { self.hw.r32(off) }
        }
        fn w8(&self, off: u32, v: u8) { self.hw.w8(off, v); }
        fn w16(&self, off: u32, v: u16) { self.hw.w16(off, v); }
        fn w32(&self, off: u32, v: u32) { self.hw.w32(off, v); }
    }

    let (hw, alloc) = crate::mock::MockMaliHw::new(1 << 20);
    let clock = RecordingClock::default();
    let mut device = MaliDevice::init(DelayedCompletion { hw, clock: &clock }, &crate::mock::FakeClock::default(), alloc).unwrap();
    device.probe_write_value(&clock).unwrap();
    let waits = clock.waits.borrow();
    assert_eq!(waits.len(), 10);
    assert_eq!(waits[..5], [20_000; 5]);
    assert_eq!(waits[5..], [200_000; 5]);
    assert_eq!(clock.now_ns(), 1_100_000);
}

#[cfg(test)]
#[test]
fn jm_wait_sleeps_on_the_job_interrupt_and_polls_without_one() {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
    use crate::mock::{FakeClock, MockMaliHw};

    /// The job ends `ends` after its start, by `end`; until then the hardware shows nothing.
    struct Slow { hw: MockMaliHw, clock: Time, end: End }
    #[derive(Clone, Copy, PartialEq)]
    enum End { Done, PageFault, Never }
    #[derive(Clone, Default)]
    struct Time { now: Arc<AtomicU64>, polls: Arc<AtomicU32>, sleeps: Arc<AtomicU32> }
    impl Clock for Time {
        fn now_ns(&self) -> u64 { self.now.load(Relaxed) }
        fn wait(&self, ns: u64) {
            self.polls.fetch_add(1, Relaxed);
            self.now.fetch_add(ns, Relaxed);
        }
    }
    const ENDS: u64 = 5 * MS;
    impl Mmio for Slow {
        fn r8(&self, off: u32) -> u8 { self.hw.r8(off) }
        fn r16(&self, off: u32) -> u16 { self.hw.r16(off) }
        fn r32(&self, off: u32) -> u32 {
            let ended = self.clock.now_ns() >= ENDS;
            match off {
                job::JOB_IRQ_RAWSTAT if !ended || self.end != End::Done => 0,
                mmu_reg::MMU_IRQ_RAWSTAT if ended && self.end == End::PageFault => mmu_reg::irq_page_fault(0),
                _ => self.hw.r32(off),
            }
        }
        fn w8(&self, off: u32, v: u8) { self.hw.w8(off, v); }
        fn w16(&self, off: u32, v: u16) { self.hw.w16(off, v); }
        fn w32(&self, off: u32, v: u32) { self.hw.w32(off, v); }
    }

    #[derive(Clone, Copy)]
    enum Line {
        Works,
        Deaf,
        Gone,
        /// The job's and the MMU's lines both end a sleep.
        Faults,
        /// Said to, but the MMU's does not.
        FaultsDeaf,
    }
    struct Irq { line: Line, time: Time, end: End }
    impl JobIrq for Irq {
        fn unmask(&self) -> bool { !matches!(self.line, Line::Gone) }
        fn wait(&self, timeout_ns: u64) -> JobIrqWake {
            assert!((1..=if self.faults() { FAULT_SLICE_NS } else { IRQ_SLICE_NS }).contains(&timeout_ns));
            let now = self.time.now_ns();
            self.time.sleeps.fetch_add(1, Relaxed);
            let raises = match self.line {
                Line::Works | Line::FaultsDeaf => self.end == End::Done,
                Line::Faults => self.end != End::Never,
                Line::Deaf | Line::Gone => false,
            } && now < ENDS && ENDS - now <= timeout_ns;
            self.time.now.store(if raises { ENDS } else { now + timeout_ns }, Relaxed);
            if raises { JobIrqWake::Raised } else { JobIrqWake::TimedOut }
        }
        fn faults(&self) -> bool { matches!(self.line, Line::Faults | Line::FaultsDeaf) }
    }

    let run = |line: Option<Line>, end: End| {
        let (hw, alloc) = MockMaliHw::new(1 << 20);
        let time = Time::default();
        let mut dev = MaliDevice::init(Slow { hw: hw.clone(), clock: time.clone(), end }, &FakeClock::default(), alloc).unwrap();
        dev.job_irq = line.map(|line| Box::new(Irq { line, time: time.clone(), end }) as Box<dyn JobIrq + Send>);
        let result = dev.probe_write_value(&time);
        let mask = hw.get_reg(job::JOB_IRQ_MASK);
        (result, time.now_ns(), time.sleeps.load(Relaxed), time.polls.load(Relaxed), mask, dev.irq_missed.get())
    };
    // The slices before the end and the interrupt itself: no poll, and only this slot unmasked.
    let slot = job::irq_done(JS_COMPUTE) | job::irq_failed(JS_COMPUTE);
    assert_eq!(run(Some(Line::Works), End::Done), (Ok(()), ENDS, 3, 0, slot, 0));
    // A deaf line costs one slice, as the look after it finds the job done.
    let (result, now, sleeps, polls, _, missed) = run(Some(Line::Deaf), End::Done);
    assert_eq!((result, now, sleeps, polls, missed), (Ok(()), 3 * IRQ_SLICE_NS, 3, 0, 1));
    // No line and a line that went away both poll, with every interrupt left as `init` set it.
    for line in [None, Some(Line::Gone)] {
        let (result, now, sleeps, polls, ..) = run(line, End::Done);
        assert_eq!((result, sleeps), (Ok(()), 0));
        assert!((ENDS..ENDS + MS).contains(&now) && polls > 5);
    }
    // An MMU fault raises another line: the next slice finds it, with the fault kept.
    let (result, now, ..) = run(Some(Line::Works), End::PageFault);
    assert!(matches!(result, Err(MaliError::JobFault(_) | MaliError::GpuHung(_))), "{result:?}");
    assert!((ENDS..ENDS + 100 * MS).contains(&now));
    // With the MMU's line as well, one sleep takes a job or a fault to its end; a line that
    // does not report the fault costs one long slice.
    let (result, now, sleeps, polls, ..) = run(Some(Line::Faults), End::Done);
    assert_eq!((result, now, sleeps, polls), (Ok(()), ENDS, 1, 0));
    let (result, now, sleeps, ..) = run(Some(Line::Faults), End::PageFault);
    assert!(result.is_err() && sleeps == 1 && (ENDS..ENDS + 50 * MS).contains(&now), "{now}");
    let (result, now, sleeps, ..) = run(Some(Line::FaultsDeaf), End::PageFault);
    assert!(result.is_err() && sleeps == 1 && now >= FAULT_SLICE_NS, "{now}");
    // A chain that never ends is stopped after the same second as when polled.
    for line in [None, Some(Line::Works), Some(Line::Deaf), Some(Line::Faults)] {
        let (result, now, ..) = run(line, End::Never);
        assert!(result.is_err());
        assert!((CHAIN_TIMEOUT_NS..CHAIN_TIMEOUT_NS + 300 * MS).contains(&now), "{now}");
    }
}

#[cfg(test)]
#[test]
fn slots_idle_wants_a_t860_without_a_running_job() {
    let (hw, _) = crate::mock::MockMaliHw::new(1 << 20);
    assert!(slots_idle(&hw));
    hw.set_reg(job::js_reg(JS_VERTEX_TILER, job::JS_STATUS), 0x08);
    assert!(!slots_idle(&hw));
    hw.set_reg(job::js_reg(JS_VERTEX_TILER, job::JS_STATUS), 0x01);
    assert!(slots_idle(&hw));
    hw.set_reg(gpu::GPU_ID, 0);
    assert!(!slots_idle(&hw), "a block that does not answer proves nothing");
}
