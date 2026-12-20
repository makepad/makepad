//! Mali-T860 Job Manager (`JS0..JS2`), power bring-up, cache maintenance, and `WRITE_VALUE` probe.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cell::Cell;
use makepad_os_core::drv::{Clock, Mmio};

use crate::desc::{JobHeader, WriteValueJob};
use crate::mmu::{wait_as_idle, MaliMmu, MapFlags, PAGE_SIZE};
use crate::regs::{gpu, job, mmu as mmu_reg, JsStatus, JS_COMPUTE, JS_VERTEX_TILER, PRODUCT_T860};
use crate::{poll, GpuAlloc, GpuBuf, MaliError};

const MS: u64 = 1_000_000;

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

struct PendingTiler {
    head_offset: usize,
    fragment_va: u64,
    job: PendingJob,
}

struct PendingJob {
    desc: GpuBuf,
    offset: usize,
    start_ns: u64,
    cycles: u64,
}

/// Live Mali-T860 MP4 hardware device owning MMIO, AS0 LPAE page tables, and its DMA allocator.
pub struct MaliDevice<M: Mmio, A: GpuAlloc> {
    pub mmio: M,
    pub alloc: DeviceAlloc<A>,
    pub info: GpuInfo,
    pub mmu: MaliMmu,
    pub as_nr: u32,
    pub(crate) mapped_fbs: BTreeMap<u64, usize>,
    pub(crate) scratch: FrameScratch,
    fragment_scratch: FrameScratch,
    tiler: Option<PendingTiler>,
    fragment: Option<PendingJob>,
    hung: Cell<Option<MaliFaultInfo>>,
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
    pub fn init(mmio: M, clock: &impl Clock, mut alloc: A) -> Result<Self, MaliError> {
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

        // 2. Power on units in architectural order: L2 -> Tiler -> Shader cores.
        power_unit(&mmio, clock, gpu::L2_PWRON_LO, gpu::L2_READY_LO, info.l2_present, "l2")?;
        power_unit(
            &mmio,
            clock,
            gpu::TILER_PWRON_LO,
            gpu::TILER_READY_LO,
            info.tiler_present,
            "tiler",
        )?;
        power_unit(
            &mmio,
            clock,
            gpu::SHADER_PWRON_LO,
            gpu::SHADER_READY_LO,
            info.shader_present,
            "shader",
        )?;

        // 2b. Apply Midgard Mali-T860 silicon quirks (`panfrost_gpu_init_quirks`: SC_LS_ALLOW_ATTR_TYPES).
        let sc_before = mmio.r32(gpu::SHADER_CONFIG);
        mmio.w32(gpu::SHADER_CONFIG, sc_before | (1 << 16));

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
            mmu,
            as_nr,
            mapped_fbs: BTreeMap::new(),
            scratch: FrameScratch::default(),
            fragment_scratch: FrameScratch::default(),
            tiler: None,
            fragment: None,
            hung: Cell::new(None),
            last_js1_ns: 0,
            last_js0_ns: 0,
            last_desc_ns: 0,
            last_js1_cycles: 0,
            last_js0_cycles: 0,
        };
        device.mmu.activate_as(&device.mmio, clock, as_nr)?;
        device.clean_invalidate_caches(clock)?;

        // Clear and unmask GPU, Job Manager, and MMU interrupts, and enable the cycle counter.
        let mmio = &device.mmio;
        mmio.w32(gpu::GPU_IRQ_CLEAR, !0);
        mmio.w32(job::JOB_IRQ_CLEAR, !0);
        mmio.w32(mmu_reg::MMU_IRQ_CLEAR, !0);
        mmio.w32(gpu::GPU_IRQ_MASK, gpu::IRQ_DEFAULT);
        mmio.w32(job::JOB_IRQ_MASK, !0);
        mmio.w32(mmu_reg::MMU_IRQ_MASK, !0);
        mmio.w32(gpu::GPU_COMMAND, gpu::CMD_CYCLE_COUNT_START);
        Ok(device)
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
        }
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
        // Keep both fallback intervals above the PAL clock's short spin threshold.
        let completed = crate::poll_backoff(clock, 1000 * MS, 100_000, 20_000, 200_000, || {
            (self.mmio.r32(job::JOB_IRQ_RAWSTAT) & irq_mask != 0)
                || (self.mmio.r32(mmu_reg::MMU_IRQ_RAWSTAT) & mmu_mask != 0)
        });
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
            if self.fragment.is_some() {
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
        tiler: Option<(u64, u32)>,
        desc: GpuBuf,
        fragment_va: u64,
        offset: usize,
    ) -> Result<(), MaliError> {
        if let Some((head, off)) = tiler {
            // JS0 from the preceding pass can still be active here.
            let job = PendingJob { desc, offset, start_ns: clock.now_ns(), cycles: self.mmio.r64(gpu::CYCLE_COUNT_LO) };
            self.start_chain(JS_VERTEX_TILER, head)?;
            self.tiler = Some(PendingTiler { head_offset: off as usize, fragment_va, job });
            Ok(())
        } else {
            self.start_fragment(clock, desc, fragment_va, offset)
        }
    }

    fn promote_tiler(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let Some(t) = self.tiler.take() else { return Ok(()) };
        let p = t.job;
        let result = self.wait_chain(clock, JS_VERTEX_TILER, Some((&p.desc, t.head_offset)));
        self.last_js1_ns = clock.now_ns().wrapping_sub(p.start_ns);
        self.last_js1_cycles = self.mmio.r64(gpu::CYCLE_COUNT_LO).wrapping_sub(p.cycles);
        if let Err(mut err) = result {
            if let MaliError::JobFault(ref mut fault) = err {
                for &(va, off) in &self.scratch.descriptors.vt_jobs {
                    let mut bytes = [0; JobHeader::SIZE];
                    self.alloc.read_buf(&p.desc, off as usize, &mut bytes);
                    if let Some(h) = JobHeader::from_bytes(&bytes) {
                        if JsStatus::from_raw(h.exception_status).is_fault() {
                            fault.job_exception_status = h.exception_status;
                            fault.job_fault_pointer = if h.fault_pointer == 0 { va } else { h.fault_pointer };
                            break;
                        }
                    }
                }
            }
            return Err(err);
        }
        self.start_fragment(clock, p.desc, t.fragment_va, p.offset)
    }

    fn start_fragment(&mut self, clock: &impl Clock, desc: GpuBuf, va: u64, offset: usize) -> Result<(), MaliError> {
        self.retire_fragment(clock)?;
        let start_ns = clock.now_ns();
        let cycles = self.mmio.r64(gpu::CYCLE_COUNT_LO);
        self.start_chain(crate::regs::JS_FRAGMENT, va)?;
        self.fragment = Some(PendingJob { desc, offset, start_ns, cycles });
        Ok(())
    }

    fn retire_fragment(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let Some(p) = self.fragment.take() else { return Ok(()) };
        let result = self.wait_chain(clock, crate::regs::JS_FRAGMENT, Some((&p.desc, p.offset)));
        self.last_js0_cycles = self.mmio.r64(gpu::CYCLE_COUNT_LO).wrapping_sub(p.cycles);
        self.last_js0_ns = clock.now_ns().wrapping_sub(p.start_ns);
        result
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

        for command in [gpu::CMD_SOFT_RESET, gpu::CMD_HARD_RESET] {
            self.mmio.w32(gpu::GPU_IRQ_CLEAR, gpu::IRQ_RESET_COMPLETED);
            self.mmio.w32(gpu::GPU_COMMAND, command);
            if poll(clock, 100 * MS, 10_000, || {
                self.mmio.r32(gpu::GPU_IRQ_RAWSTAT) & gpu::IRQ_RESET_COMPLETED != 0
            }) {
                break;
            }
        }
        self.hung.set(Some(fault));
        MaliError::GpuHung(fault)
    }

    /// Minimal 1 ms hardware silicon smoke test: submits a 64-byte `JOB_TYPE_WRITE_VALUE`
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
