//! Mali-T860 Job Manager (`JS0..JS2`), power bring-up, cache maintenance, and `WRITE_VALUE` probe.

use makepad_os_core::drv::{Clock, Mmio};

use crate::desc::{JobHeader, WriteValueJob};
use crate::mmu::{MaliMmu, MapFlags, PAGE_SIZE};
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

/// Live Mali-T860 MP4 hardware device owning MMIO, AS0 LPAE page tables, and its DMA allocator.
pub struct MaliDevice<M: Mmio, A: GpuAlloc> {
    pub mmio: M,
    pub alloc: A,
    pub info: GpuInfo,
    pub mmu: MaliMmu,
    pub as_nr: u32,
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

        // 3. Build and activate AS0 4-level LPAE MMU.
        let as_nr = 0;
        let mmu = MaliMmu::new(&mut alloc)?;
        mmu.activate_as(&mmio, clock, as_nr)?;

        // 4. Clean + invalidate GPU caches.
        clean_inv_caches_raw(&mmio, clock)?;

        // 5. Clear and unmask GPU, Job Manager, and MMU interrupts.
        mmio.w32(gpu::GPU_IRQ_CLEAR, !0);
        mmio.w32(job::JOB_IRQ_CLEAR, !0);
        mmio.w32(mmu_reg::MMU_IRQ_CLEAR, !0);
        mmio.w32(gpu::GPU_IRQ_MASK, gpu::IRQ_DEFAULT);
        mmio.w32(job::JOB_IRQ_MASK, !0);
        mmio.w32(mmu_reg::MMU_IRQ_MASK, !0);

        Ok(Self { mmio, alloc, info, mmu, as_nr })
    }

    /// Clean and invalidate all GPU caches (`GPU_COMMAND = CLEAN_INV_CACHES`).
    pub fn clean_invalidate_caches(&self, clock: &impl Clock) -> Result<(), MaliError> {
        clean_inv_caches_raw(&self.mmio, clock)
    }

    /// Identity-map `[pa, pa + len)` in AS0 and flush AS0 page tables.
    pub fn map_identity_and_flush(
        &mut self,
        clock: &impl Clock,
        pa: u64,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        self.mmu.map_range_identity(&mut self.alloc, pa, len, flags)?;
        self.mmu.flush_as(&self.mmio, clock, self.as_nr, pa, len as u64, false)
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
        let affinity = if self.info.shader_present != 0 { self.info.shader_present } else { 0xF };
        self.mmio.w64(job::js_reg(slot, job::JS_HEAD_NEXT_LO), head_gpu_va);
        self.mmio.w64(job::js_reg(slot, job::JS_AFFINITY_NEXT_LO), affinity);
        self.mmio.w32(job::js_reg(slot, job::JS_CONFIG_NEXT), job::cfg_default(self.as_nr));
        self.mmio.w32(job::js_reg(slot, job::JS_COMMAND_NEXT), job::CMD_START);

        // Wait up to 500 ms for DONE or FAILED interrupt bit.
        let completed = poll(clock, 500 * MS, 5_000, || {
            self.mmio.r32(job::JOB_IRQ_RAWSTAT) & irq_mask != 0
        });
        if !completed {
            return Err(MaliError::Timeout("Job Manager slot completion"));
        }

        let raw_irq = self.mmio.r32(job::JOB_IRQ_RAWSTAT);
        self.mmio.w32(job::JOB_IRQ_CLEAR, raw_irq & irq_mask);

        let js_raw = self.mmio.r32(job::js_reg(slot, job::JS_STATUS));
        let js_status = JsStatus::from_raw(js_raw);

        if raw_irq & fail_bit != 0 || js_status != JsStatus::Done {
            return Err(MaliError::JobFault(self.capture_fault(slot, head_buf)));
        }

        // Also check the head job's written-back exception_status when available.
        if let Some((buf, off)) = head_buf {
            let exc = self.alloc.read_u32(buf, off);
            if exc != 0 && JsStatus::from_raw(exc) != JsStatus::Done {
                return Err(MaliError::JobFault(self.capture_fault(slot, Some((buf, off)))));
            }
        }
        Ok(())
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
            self.alloc.free_gpu(buf);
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
        let observed = self.alloc.read_u64(&buf, SENTINEL_OFF);
        self.alloc.free_gpu(buf);

        run_res?;
        if observed != 0 {
            return Err(MaliError::WriteValueMismatch { observed });
        }
        Ok(())
    }

    /// Power down shader cores, tiler, and L2, and release MMU tables.
    pub fn shutdown(self) {
        let Self { mmio, mut alloc, info, mmu, .. } = self;
        mmio.w32(gpu::GPU_IRQ_MASK, 0);
        mmio.w32(job::JOB_IRQ_MASK, 0);
        mmio.w32(mmu_reg::MMU_IRQ_MASK, 0);
        mmio.w64(gpu::SHADER_PWROFF_LO, info.shader_present);
        mmio.w64(gpu::TILER_PWROFF_LO, info.tiler_present);
        mmio.w64(gpu::L2_PWROFF_LO, info.l2_present);
        mmu.destroy(&mut alloc);
    }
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
