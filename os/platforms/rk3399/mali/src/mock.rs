//! Register-level + 4-level LPAE MMU-walking Mock Mali-T860 MP4 (Midgard v5, r2p0) simulator
//! for host tests. Shared register and RAM images use separate mutexes.
//!
//! When a job chain is kicked via `JS_COMMAND_NEXT = START`, `MockMaliHw`:
//! 1. Reads `AS_TRANSTAB` and walks the real 4-level LPAE page tables in simulated physical RAM.
//! 2. Verifies `PTE_AP_READ` / `PTE_AP_WRITE` permissions (raising real `0xC0..0xCB` MMU faults).
//! 3. Executes write-value jobs (`Zero`) directly into simulated RAM.
//! 4. Executes fragment jobs (validating MFBD tag + `MfbdColorTarget` clear writeback into RAM).
//! 5. Validates vertex -> tiler job dependency ordering and descriptor pointers.

use alloc::collections::BTreeMap;
extern crate std;
use self::std::sync::{Arc, Mutex};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::drv::{Clock, Mmio};

use crate::desc::{
    IndexType, JobHeader, JobType, MidgardTiler, WriteValueType, FBD_TAG_MFBD,
};
use crate::mmu::{
    va_indices, PAGE_MASK, PAGE_SIZE, PA_MASK, PTE_AP_READ, PTE_AP_WRITE, PTE_TYPE_PAGE,
    PTE_TYPE_TABLE,
};
use crate::regs::{gpu, job, mmu as mmu_reg, JsStatus, GPU_ID_T860_R2P0, NUM_JS};
use crate::{GpuAlloc, GpuBuf};

/// Deterministic virtual clock for tests (`wait` advances time instantaneously).
#[derive(Default)]
pub struct FakeClock {
    pub now: AtomicU64,
}

impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        self.now.load(Ordering::Relaxed)
    }
    fn wait(&self, ns: u64) {
        self.now.fetch_add(ns.max(1), Ordering::Relaxed);
    }
}

/// Record of one hardware job executed by [`MockMaliHw`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedJob {
    pub slot: u32,
    pub gpu_va: u64,
    pub job_type: JobType,
    pub job_index: u16,
    pub dep1: u16,
    pub dep2: u16,
    pub next_job: u64,
}

/// Shared simulated physical memory arena (`0x1000_0000` upwards).
pub struct SimRam {
    pub base_pa: u64,
    pub bytes: Vec<u8>,
    pub next_alloc: usize,
}

impl SimRam {
    pub fn new(base_pa: u64, capacity: usize) -> Self {
        Self {
            base_pa,
            bytes: vec![0u8; capacity],
            next_alloc: 0,
        }
    }

    pub fn alloc(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let align = align.max(16);
        let start = (self.next_alloc + align - 1) & !(align - 1);
        let end = start.checked_add(size)?;
        if end > self.bytes.len() {
            return None;
        }
        self.bytes[start..end].fill(0);
        self.next_alloc = end;
        let pa = self.base_pa + start as u64;
        Some(GpuBuf { va: start as u64, pa, len: size })
    }

    pub fn read_pa(&self, pa: u64, dst: &mut [u8]) -> bool {
        let Some(off) = pa.checked_sub(self.base_pa) else { return false };
        let off = off as usize;
        let Some(end) = off.checked_add(dst.len()) else { return false };
        if end > self.bytes.len() {
            return false;
        }
        dst.copy_from_slice(&self.bytes[off..end]);
        true
    }

    pub fn write_pa(&mut self, pa: u64, src: &[u8]) -> bool {
        let Some(off) = pa.checked_sub(self.base_pa) else { return false };
        let off = off as usize;
        let Some(end) = off.checked_add(src.len()) else { return false };
        if end > self.bytes.len() {
            return false;
        }
        self.bytes[off..end].copy_from_slice(src);
        true
    }

    pub fn read_u32_pa(&self, pa: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read_pa(pa, &mut b).then(|| u32::from_le_bytes(b))
    }

    pub fn read_u64_pa(&self, pa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read_pa(pa, &mut b).then(|| u64::from_le_bytes(b))
    }

    pub fn write_u32_pa(&mut self, pa: u64, val: u32) -> bool {
        self.write_pa(pa, &val.to_le_bytes())
    }

    pub fn write_u64_pa(&mut self, pa: u64, val: u64) -> bool {
        self.write_pa(pa, &val.to_le_bytes())
    }
}

/// Safe `GpuAlloc` backed by a shared [`SimRam`].
#[derive(Clone)]
pub struct MockGpuAlloc {
    pub ram: Arc<Mutex<SimRam>>,
}

impl MockGpuAlloc {
    pub fn new(ram: Arc<Mutex<SimRam>>) -> Self {
        Self { ram }
    }
}

impl GpuAlloc for MockGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        self.ram.lock().unwrap().alloc(size, align)
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        assert!(offset + dst.len() <= buf.len, "MockGpuAlloc read out of bounds");
        let ok = self.ram.lock().unwrap().read_pa(buf.pa + offset as u64, dst);
        assert!(ok, "MockGpuAlloc read_pa failed");
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        assert!(offset + src.len() <= buf.len, "MockGpuAlloc write out of bounds");
        let ok = self.ram.lock().unwrap().write_pa(buf.pa + offset as u64, src);
        assert!(ok, "MockGpuAlloc write_pa failed");
    }
}

struct MockState {
    regs: BTreeMap<u32, u32>,
    writes: Vec<(u32, u32)>,
    executed: Vec<ExecutedJob>,
    as_commands: Vec<(u32, u32)>,
    ram: Arc<Mutex<SimRam>>,
}

impl MockState {
    fn get(&self, off: u32) -> u32 {
        self.regs.get(&off).copied().unwrap_or(0)
    }
    fn set(&mut self, off: u32, v: u32) {
        self.regs.insert(off, v);
    }
    fn get64(&self, off: u32) -> u64 {
        u64::from(self.get(off)) | (u64::from(self.get(off + 4)) << 32)
    }
    fn set64(&mut self, off: u32, v: u64) {
        self.set(off, v as u32);
        self.set(off + 4, (v >> 32) as u32);
    }

    /// Walk the 4-level Mali LPAE page table installed in `as_nr`.
    fn walk_lpae(&self, as_nr: u32, gpu_va: u64, write: bool) -> Result<u64, u32> {
        let transtab = self.get64(mmu_reg::as_reg(as_nr, mmu_reg::AS_TRANSTAB_LO));
        if transtab & 0x3 != mmu_reg::TRANSTAB_ADRMODE_TABLE {
            return Err(0xC0); // L0 translation fault
        }
        let ram = self.ram.lock().unwrap();
        let idx = va_indices(gpu_va);
        let mut table_pa = transtab & PA_MASK;

        for (level, &i) in idx[..3].iter().enumerate() {
            let pte = ram.read_u64_pa(table_pa + (i * 8) as u64).ok_or(0xD0 + level as u32)?;
            if pte & 0x3 != PTE_TYPE_TABLE {
                return Err(0xC0 + level as u32);
            }
            table_pa = pte & PA_MASK;
        }
        let leaf = ram.read_u64_pa(table_pa + (idx[3] * 8) as u64).ok_or(0xD3u32)?;
        if leaf & 0x3 != PTE_TYPE_PAGE {
            return Err(0xC3); // L3 translation fault
        }
        let need_bit = if write { PTE_AP_WRITE } else { PTE_AP_READ };
        if leaf & need_bit == 0 {
            return Err(0xCB); // L3 permission fault
        }
        Ok((leaf & PA_MASK) | (gpu_va & !PAGE_MASK))
    }

    /// The bins' headers fit before the polygon list body and their first blocks inside it.
    fn polygon_list_holds_its_bins(&self, mfbd_pa: u64) -> bool {
        let ram = self.ram.lock().unwrap();
        let word = |at| ram.read_u32_pa(mfbd_pa + at).unwrap_or(0);
        let long = |at| ram.read_u64_pa(mfbd_pa + at).unwrap_or(0);
        let (size, mask, list, body) = (word(0x38), word(0x3C) as u16, long(0x40), long(0x48));
        let (width, height) = ((word(0x20) & 0xFFFF) + 1, (word(0x20) >> 16) + 1);
        let bins = u64::from(MidgardTiler::bins(width, height, mask));
        body >= list + bins * 8 && list + u64::from(size) >= body + bins * 512
    }

    fn validate_tiler_indices(&self, as_nr: u32, job_va: u64, job_pa: u64) -> Result<(), (u32, u64)> {
        let (inv_count, inv_shifts, draw_word, prim_index_count, indices_va) = {
            let ram = self.ram.lock().unwrap();
            let fault = (JsStatus::RAW_JOB_READ_FAULT, job_va);
            (
                ram.read_u32_pa(job_pa + 0x20).ok_or(fault)?,
                ram.read_u32_pa(job_pa + 0x24).ok_or(fault)?,
                ram.read_u32_pa(job_pa + 0x28).ok_or(fault)?,
                ram.read_u32_pa(job_pa + 0x34).ok_or(fault)?,
                ram.read_u64_pa(job_pa + 0x38).ok_or(fault)?,
            )
        };
        let index_type = (draw_word >> 8) & 7;
        if index_type == IndexType::None as u32 || indices_va == 0 {
            return Ok(());
        }
        let width = match index_type {
            t if t == IndexType::Uint8 as u32 => 1,
            t if t == IndexType::Uint16 as u32 => 2,
            t if t == IndexType::Uint32 as u32 => 4,
            _ => return Err((JsStatus::RAW_DATA_INVALID_FAULT, indices_va)),
        };
        let wg_z_shift = (inv_shifts >> 22) & 0x3f;
        let inv_max = if wg_z_shift >= 32 { inv_count } else { inv_count & ((1 << wg_z_shift) - 1) };
        let byte_count = (u64::from(prim_index_count) + 1) * width as u64;
        let end = indices_va.checked_add(byte_count).ok_or((JsStatus::RAW_DATA_INVALID_FAULT, indices_va))?;

        // Walk and lock once per page. Carry a partial index across a page boundary.
        let mut va = indices_va;
        let mut index = [0; 4];
        let mut filled = 0;
        while va < end {
            let pa = self.walk_lpae(as_nr, va, false).map_err(|code| (code, va))?;
            let page_len = (end - va).min(PAGE_SIZE as u64 - (va & !PAGE_MASK)) as usize;
            let ram = self.ram.lock().unwrap();
            let mut pos = 0;
            while pos < page_len {
                let n = (width - filled).min(page_len - pos);
                if !ram.read_pa(pa + pos as u64, &mut index[filled..filled + n]) {
                    return Err((JsStatus::RAW_JOB_READ_FAULT, va + pos as u64));
                }
                pos += n;
                filled += n;
                if filled == width {
                    if u32::from_le_bytes(index) > inv_max {
                        return Err((JsStatus::RAW_DATA_INVALID_FAULT, va + pos as u64 - width as u64));
                    }
                    filled = 0;
                }
            }
            va += page_len as u64;
        }
        Ok(())
    }

    fn fail_slot(&mut self, slot: u32, as_nr: u32, code: u32, fault_va: u64, job_pa: Option<u64>) {
        self.set(job::js_reg(slot, job::JS_STATUS), code);
        self.set(mmu_reg::as_reg(as_nr, mmu_reg::AS_FAULTSTATUS), code);
        self.set64(mmu_reg::as_reg(as_nr, mmu_reg::AS_FAULTADDRESS_LO), fault_va);
        self.set(gpu::GPU_FAULTSTATUS, code);
        self.set64(gpu::GPU_FAULTADDRESS_LO, fault_va);
        if let Some(pa) = job_pa {
            let mut ram = self.ram.lock().unwrap();
            let _ = ram.write_u32_pa(pa, code);
            let _ = ram.write_u64_pa(pa + 8, fault_va);
        }
        let raw = self.get(job::JOB_IRQ_RAWSTAT) | job::irq_failed(slot);
        self.set(job::JOB_IRQ_RAWSTAT, raw);
        let mmu_raw = self.get(mmu_reg::MMU_IRQ_RAWSTAT) | mmu_reg::irq_page_fault(as_nr);
        self.set(mmu_reg::MMU_IRQ_RAWSTAT, mmu_raw);
    }

    fn execute_slot(&mut self, slot: u32) {
        let head_va = self.get64(job::js_reg(slot, job::JS_HEAD_NEXT_LO));
        let cfg = self.get(job::js_reg(slot, job::JS_CONFIG_NEXT));
        let as_nr = cfg & job::CFG_AS_MASK;
        self.set64(job::js_reg(slot, job::JS_HEAD_LO), head_va);
        self.set(job::js_reg(slot, job::JS_CONFIG), cfg);
        self.set(job::js_reg(slot, job::JS_STATUS), JsStatus::RAW_ACTIVE);

        let mut completed_indices: Vec<u16> = Vec::new();
        let mut cur_va = head_va;
        let mut steps = 0usize;

        while cur_va != 0 {
            steps += 1;
            if steps > 1024 {
                self.fail_slot(slot, as_nr, JsStatus::RAW_JOB_CONFIG_FAULT, cur_va, None);
                return;
            }
            let job_pa = match self.walk_lpae(as_nr, cur_va, false) {
                Ok(pa) => pa,
                Err(code) => {
                    self.fail_slot(slot, as_nr, code, cur_va, None);
                    return;
                }
            };
            let mut hdr_bytes = [0u8; JobHeader::SIZE];
            if !self.ram.lock().unwrap().read_pa(job_pa, &mut hdr_bytes) {
                self.fail_slot(slot, as_nr, JsStatus::RAW_JOB_READ_FAULT, cur_va, None);
                return;
            }
            let Some(hdr) = JobHeader::from_bytes(&hdr_bytes) else {
                self.fail_slot(slot, as_nr, JsStatus::RAW_DATA_INVALID_FAULT, cur_va, Some(job_pa));
                return;
            };
            if !hdr.is_64b {
                self.fail_slot(slot, as_nr, JsStatus::RAW_DATA_INVALID_FAULT, cur_va, Some(job_pa));
                return;
            }
            if hdr.dep1 != 0 && !completed_indices.contains(&hdr.dep1) {
                self.fail_slot(slot, as_nr, JsStatus::RAW_JOB_CONFIG_FAULT, cur_va, Some(job_pa));
                return;
            }
            if hdr.dep2 != 0 && !completed_indices.contains(&hdr.dep2) {
                self.fail_slot(slot, as_nr, JsStatus::RAW_JOB_CONFIG_FAULT, cur_va, Some(job_pa));
                return;
            }

            match hdr.job_type {
                JobType::WriteValue => {
                    let target_va = self.ram.lock().unwrap().read_u64_pa(job_pa + 0x20).unwrap_or(0);
                    let val_type = self.ram.lock().unwrap().read_u32_pa(job_pa + 0x28).unwrap_or(0);
                    let target_pa = match self.walk_lpae(as_nr, target_va, true) {
                        Ok(pa) => pa,
                        Err(code) => {
                            self.fail_slot(slot, as_nr, code, target_va, Some(job_pa));
                            return;
                        }
                    };
                    let val = if val_type == WriteValueType::Zero as u32 {
                        0u64
                    } else if val_type == WriteValueType::CycleCounter as u32 {
                        0x0000_0000_0001_0000
                    } else {
                        self.ram.lock().unwrap().read_u64_pa(job_pa + 0x30).unwrap_or(0)
                    };
                    self.ram.lock().unwrap().write_u64_pa(target_pa, val);
                }
                JobType::Fragment => {
                    let fbd_tagged = self.ram.lock().unwrap().read_u64_pa(job_pa + 0x28).unwrap_or(0);
                    if fbd_tagged & FBD_TAG_MFBD == 0 {
                        self.fail_slot(slot, as_nr, JsStatus::RAW_DATA_INVALID_FAULT, fbd_tagged, Some(job_pa));
                        return;
                    }
                    let mfbd_va = fbd_tagged & !0x3F;
                    let mfbd_pa = match self.walk_lpae(as_nr, mfbd_va, false) {
                        Ok(pa) => pa,
                        Err(code) => {
                            self.fail_slot(slot, as_nr, code, mfbd_va, Some(job_pa));
                            return;
                        }
                    };
                    // Read width/height from MFBD word 8 (`0x20`) and RT0 at `+0x80`.
                    let (w, h, rt_fmt, fb_va, stride, clear_word) = {
                        let ram = self.ram.lock().unwrap();
                        let wh = ram.read_u32_pa(mfbd_pa + 0x20).unwrap_or(0);
                        let w = (wh & 0xFFFF) + 1;
                        let h = ((wh >> 16) & 0xFFFF) + 1;
                        let rt_pa = mfbd_pa + 0x80;
                        let rt_fmt = ram.read_u32_pa(rt_pa + 0x04).unwrap_or(0);
                        let fb_va = ram.read_u64_pa(rt_pa + 0x20).unwrap_or(0);
                        let stride = ram.read_u32_pa(rt_pa + 0x28).unwrap_or(0) & !0xF;
                        let clear_word = ram.read_u32_pa(rt_pa + 0x30).unwrap_or(0);
                        (w, h, rt_fmt, fb_va, stride, clear_word)
                    };
                    // The clear word already has the target's byte order. Walk
                    // each page a row touches, leaving stride padding intact.
                    if rt_fmt & (1 << 31) != 0 && fb_va != 0 {
                        let pattern = [clear_word.to_le_bytes(); PAGE_SIZE / 4 + 1];
                        let width = w as usize * 4;
                        for y in 0..h {
                            let mut at = 0;
                            while at < width {
                                let Some(va) = fb_va.checked_add(u64::from(y) * u64::from(stride) + at as u64) else {
                                    self.fail_slot(slot, as_nr, JsStatus::RAW_ADDR_RANGE_FAULT, fb_va, Some(job_pa));
                                    return;
                                };
                                let pa = match self.walk_lpae(as_nr, va, true) {
                                    Ok(pa) => pa,
                                    Err(code) => {
                                        self.fail_slot(slot, as_nr, code, va, Some(job_pa));
                                        return;
                                    }
                                };
                                let n = (width - at).min(PAGE_SIZE - (va & !PAGE_MASK) as usize);
                                let lane = at % 4;
                                if !self.ram.lock().unwrap().write_pa(pa, &pattern.as_flattened()[lane..lane + n]) {
                                    self.fail_slot(slot, as_nr, JsStatus::RAW_JOB_WRITE_FAULT, va, Some(job_pa));
                                    return;
                                }
                                at += n;
                            }
                        }
                    }
                }
                JobType::Vertex | JobType::Tiler => {
                    // Validate key pointers in DrawPayload (`+0x40` from JobHeader) via LPAE.
                    let payload_pa = job_pa + 0x40;
                    let (pos_va, rsd_va, vp_va, fbd_tagged) = {
                        let ram = self.ram.lock().unwrap();
                        (
                            ram.read_u64_pa(payload_pa + 0x10).unwrap_or(0),
                            ram.read_u64_pa(payload_pa + 0x38).unwrap_or(0),
                            ram.read_u64_pa(payload_pa + 0x60).unwrap_or(0),
                            ram.read_u64_pa(payload_pa + 0x70).unwrap_or(0),
                        )
                    };
                    for &(va, wr) in &[(pos_va, hdr.job_type == JobType::Vertex), (rsd_va, false), (vp_va, false)] {
                        if va != 0 {
                            if let Err(code) = self.walk_lpae(as_nr, va, wr) {
                                self.fail_slot(slot, as_nr, code, va, Some(job_pa));
                                return;
                            }
                        }
                    }
                    if hdr.job_type == JobType::Tiler {
                        let mfbd_va = fbd_tagged & !0x3F;
                        if fbd_tagged & FBD_TAG_MFBD == 0 {
                            self.fail_slot(slot, as_nr, JsStatus::RAW_DATA_INVALID_FAULT, fbd_tagged, Some(job_pa));
                            return;
                        }
                        let mfbd_pa = match self.walk_lpae(as_nr, mfbd_va, false) {
                            Ok(pa) => pa,
                            Err(code) => {
                                self.fail_slot(slot, as_nr, code, mfbd_va, Some(job_pa));
                                return;
                            }
                        };
                        if !self.polygon_list_holds_its_bins(mfbd_pa) {
                            self.fail_slot(slot, as_nr, JsStatus::RAW_DATA_INVALID_FAULT, cur_va, Some(job_pa));
                            return;
                        }
                        if let Err((code, va)) = self.validate_tiler_indices(as_nr, cur_va, job_pa) {
                            self.fail_slot(slot, as_nr, code, va, Some(job_pa));
                            return;
                        }
                    }
                }
                JobType::Null | JobType::CacheFlush | JobType::Compute => {}
                _ => {
                    self.fail_slot(slot, as_nr, JsStatus::RAW_DATA_INVALID_FAULT, cur_va, Some(job_pa));
                    return;
                }
            }

            // Mark job completed in memory and record trace.
            self.ram.lock().unwrap().write_u32_pa(job_pa, JsStatus::RAW_DONE);
            completed_indices.push(hdr.job_index);
            self.executed.push(ExecutedJob {
                slot,
                gpu_va: cur_va,
                job_type: hdr.job_type,
                job_index: hdr.job_index,
                dep1: hdr.dep1,
                dep2: hdr.dep2,
                next_job: hdr.next_job,
            });
            cur_va = hdr.next_job;
        }

        self.set(job::js_reg(slot, job::JS_STATUS), JsStatus::RAW_DONE);
        let raw = self.get(job::JOB_IRQ_RAWSTAT) | job::irq_done(slot);
        self.set(job::JOB_IRQ_RAWSTAT, raw);
    }
}

/// Cloneable handle to the Mock Mali-T860 MP4 MMIO block.
#[derive(Clone)]
pub struct MockMaliHw {
    state: Arc<Mutex<MockState>>,
}

impl MockMaliHw {
    /// Construct a Mali-T860 MP4 r2p0 simulator paired with a `ram_bytes`-sized simulated RAM.
    pub fn new(ram_bytes: usize) -> (Self, MockGpuAlloc) {
        let ram = Arc::new(Mutex::new(SimRam::new(0x1000_0000, ram_bytes)));
        let mut regs = BTreeMap::new();
        regs.insert(gpu::GPU_ID, GPU_ID_T860_R2P0);
        regs.insert(gpu::L2_FEATURES, 0x0710_0206);
        regs.insert(gpu::TILER_FEATURES, 0x0000_0809);
        regs.insert(gpu::MEM_FEATURES, 0x0000_0001);
        regs.insert(gpu::MMU_FEATURES, 0x0000_2830); // 48-bit VA (0x30), 40-bit PA (0x28)
        regs.insert(gpu::AS_PRESENT, 0xFF);
        regs.insert(gpu::JS_PRESENT, 0x07);
        regs.insert(gpu::SHADER_PRESENT_LO, 0x0F);
        regs.insert(gpu::TILER_PRESENT_LO, 0x01);
        regs.insert(gpu::L2_PRESENT_LO, 0x01);

        let hw = Self {
            state: Arc::new(Mutex::new(MockState {
                regs,
                writes: Vec::new(),
                executed: Vec::new(),
                as_commands: Vec::new(),
                ram: ram.clone(),
            })),
        };
        (hw, MockGpuAlloc::new(ram))
    }

    pub fn get_reg(&self, off: u32) -> u32 {
        self.state.lock().unwrap().get(off)
    }

    pub fn set_reg(&self, off: u32, val: u32) {
        self.state.lock().unwrap().set(off, val);
    }

    pub fn writes(&self) -> Vec<(u32, u32)> {
        self.state.lock().unwrap().writes.clone()
    }

    pub fn executed_jobs(&self) -> Vec<ExecutedJob> {
        self.state.lock().unwrap().executed.clone()
    }

    pub fn as_commands(&self) -> Vec<(u32, u32)> {
        self.state.lock().unwrap().as_commands.clone()
    }

    pub fn ram(&self) -> Arc<Mutex<SimRam>> {
        self.state.lock().unwrap().ram.clone()
    }
}

impl Mmio for MockMaliHw {
    fn r8(&self, off: u32) -> u8 {
        self.r32(off & !3) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        self.r32(off & !3) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        self.state.lock().unwrap().get(off)
    }
    fn w8(&self, off: u32, v: u8) {
        self.w32(off, u32::from(v));
    }
    fn w16(&self, off: u32, v: u16) {
        self.w32(off, u32::from(v));
    }
    fn w32(&self, off: u32, v: u32) {
        let mut st = self.state.lock().unwrap();
        st.writes.push((off, v));
        match off {
            gpu::GPU_COMMAND => {
                if v == gpu::CMD_SOFT_RESET {
                    let raw = st.get(gpu::GPU_IRQ_RAWSTAT) | gpu::IRQ_RESET_COMPLETED;
                    st.set(gpu::GPU_IRQ_RAWSTAT, raw);
                    st.set(gpu::SHADER_READY_LO, 0);
                    st.set(gpu::TILER_READY_LO, 0);
                    st.set(gpu::L2_READY_LO, 0);
                } else if v == gpu::CMD_CLEAN_INV_CACHES || v == gpu::CMD_CLEAN_CACHES {
                    let raw = st.get(gpu::GPU_IRQ_RAWSTAT) | gpu::IRQ_CLEAN_CACHES_COMPLETED;
                    st.set(gpu::GPU_IRQ_RAWSTAT, raw);
                }
                st.set(off, v);
            }
            gpu::GPU_IRQ_CLEAR => {
                let raw = st.get(gpu::GPU_IRQ_RAWSTAT) & !v;
                st.set(gpu::GPU_IRQ_RAWSTAT, raw);
                let cur = st.get(gpu::GPU_IRQ_STATUS) & !v;
                st.set(gpu::GPU_IRQ_STATUS, cur);
            }
            job::JOB_IRQ_CLEAR => {
                let raw = st.get(job::JOB_IRQ_RAWSTAT) & !v;
                st.set(job::JOB_IRQ_RAWSTAT, raw);
            }
            mmu_reg::MMU_IRQ_CLEAR => {
                let raw = st.get(mmu_reg::MMU_IRQ_RAWSTAT) & !v;
                st.set(mmu_reg::MMU_IRQ_RAWSTAT, raw);
            }
            gpu::SHADER_PWRON_LO | gpu::TILER_PWRON_LO | gpu::L2_PWRON_LO => {
                let ready = off - 0x40;
                let cur = st.get(ready) | v;
                st.set(ready, cur);
                st.set(off, v);
            }
            gpu::SHADER_PWROFF_LO | gpu::TILER_PWROFF_LO | gpu::L2_PWROFF_LO => {
                let ready = off - 0x80;
                let cur = st.get(ready) & !v;
                st.set(ready, cur);
                st.set(off, v);
            }
            _ => {
                st.set(off, v);
                // Check AS_COMMAND writes across AS0..AS7.
                if off >= mmu_reg::AS_BASE
                    && off < mmu_reg::AS_BASE + crate::regs::NUM_AS * mmu_reg::AS_STRIDE
                {
                    let rel = off - mmu_reg::AS_BASE;
                    let as_nr = rel / mmu_reg::AS_STRIDE;
                    let reg_off = rel % mmu_reg::AS_STRIDE;
                    if reg_off == mmu_reg::AS_COMMAND {
                        st.as_commands.push((as_nr, v));
                        st.set(mmu_reg::as_reg(as_nr, mmu_reg::AS_STATUS), 0);
                    }
                }
                // Check JS_COMMAND_NEXT writes across JS0..JS2.
                if off >= job::JS_BASE && off < job::JS_BASE + NUM_JS * job::JS_STRIDE {
                    let rel = off - job::JS_BASE;
                    let slot = rel / job::JS_STRIDE;
                    let reg_off = rel % job::JS_STRIDE;
                    if reg_off == job::JS_COMMAND_NEXT && v == job::CMD_START {
                        st.execute_slot(slot);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::*;
    use crate::draw::{MaliDrawCall, MaliStageCode};
    use crate::jm::MaliDevice;
    use crate::mmu::{MaliMmu, MapFlags, Shareability, PAGE_SIZE};
    use crate::regs::{JS_COMPUTE, JS_FRAGMENT, JS_VERTEX_TILER};
    use crate::MaliError;

    #[test]
    fn mali_as0_unmap_before_free_and_shutdown_quiesce_test() {
        struct CheckedAlloc {
            raw: MockGpuAlloc,
            hw: MockMaliHw,
            freed: Arc<Mutex<Vec<u64>>>,
        }
        impl GpuAlloc for CheckedAlloc {
            fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
                self.raw.alloc_gpu(size, align)
            }
            fn read_buf(&self, buf: &GpuBuf, off: usize, dst: &mut [u8]) {
                self.raw.read_buf(buf, off, dst);
            }
            fn write_buf(&mut self, buf: &GpuBuf, off: usize, src: &[u8]) {
                self.raw.write_buf(buf, off, src);
            }
            fn free_gpu(&mut self, buf: GpuBuf) {
                let st = self.hw.state.lock().unwrap();
                assert_eq!(st.get(mmu_reg::as_reg(0, mmu_reg::AS_STATUS)), 0);
                if st.get64(mmu_reg::as_reg(0, mmu_reg::AS_TRANSTAB_LO)) == 0 {
                    assert_eq!(st.as_commands.last(), Some(&(0, mmu_reg::CMD_UPDATE)));
                    assert_ne!(st.get(gpu::GPU_IRQ_RAWSTAT) & gpu::IRQ_RESET_COMPLETED, 0);
                    for ready in [gpu::SHADER_READY_LO, gpu::TILER_READY_LO, gpu::L2_READY_LO] {
                        assert_eq!(st.get64(ready), 0);
                    }
                } else {
                    assert!(st.as_commands.ends_with(&[
                        (0, mmu_reg::CMD_LOCK), (0, mmu_reg::CMD_FLUSH_PT),
                        (0, mmu_reg::CMD_LOCK), (0, mmu_reg::CMD_FLUSH_MEM),
                    ]));
                    for off in (0..buf.len).step_by(PAGE_SIZE) {
                        assert!(st.walk_lpae(0, buf.pa + off as u64, false).is_err());
                    }
                }
                self.freed.lock().unwrap().push(buf.pa);
            }
        }

        let clock = FakeClock::default();
        let (hw, raw) = MockMaliHw::new(1 << 20);
        let freed = Arc::new(Mutex::new(Vec::new()));
        let alloc = CheckedAlloc { raw, hw: hw.clone(), freed: freed.clone() };
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
        dev.probe_write_value(&clock).unwrap();
        dev.probe_null_js1(&clock).unwrap();
        let fb = dev.alloc.alloc_gpu(PAGE_SIZE * 2, PAGE_SIZE).unwrap();
        dev.submit_clear(&clock, fb.pa, 32, 64, 128, ColorTargetFormat::Bgra8888Linear, [0.0; 4]).unwrap();
        dev.alloc.free_gpu(fb);
        let status = mmu_reg::as_reg(0, mmu_reg::AS_STATUS);
        hw.set_reg(status, mmu_reg::AS_STATUS_ACTIVE);
        assert!(matches!(dev.reclaim(&clock), Err(MaliError::Timeout(_))));
        assert_eq!(freed.lock().unwrap().len(), 2);
        hw.set_reg(status, 0);
        dev.reclaim(&clock).unwrap();
        assert_eq!(freed.lock().unwrap()[2], fb.pa);
        let tables = dev.mmu.table_count();
        dev.shutdown();
        assert_eq!(freed.lock().unwrap().len(), 3 + 1 + tables);

        // Even a reset acknowledgement cannot bypass a stuck power transition.
        let (hw, raw) = MockMaliHw::new(4 * PAGE_SIZE);
        let alloc = CheckedAlloc { raw, hw: hw.clone(), freed: freed.clone() };
        let dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
        hw.set_reg(gpu::L2_PWRTRANS_LO, 1);
        drop(dev);
        assert_eq!(freed.lock().unwrap().len(), 3 + 1 + tables);
    }

    #[test]
    fn active_slot_faults_confirm_stop_or_escalate_to_reset() {
        #[derive(Clone, Copy, Debug)]
        enum Signal { Timeout, Mmu, Job }

        struct FaultHw {
            hw: MockMaliHw,
            signal: Signal,
            stops: bool,
            soft_reset_works: bool,
        }
        impl Mmio for FaultHw {
            fn r8(&self, off: u32) -> u8 { self.hw.r8(off) }
            fn r16(&self, off: u32) -> u16 { self.hw.r16(off) }
            fn r32(&self, off: u32) -> u32 { self.hw.r32(off) }
            fn w8(&self, off: u32, v: u8) { self.hw.w8(off, v) }
            fn w16(&self, off: u32, v: u16) { self.hw.w16(off, v) }
            fn w32(&self, off: u32, v: u32) {
                let slot = JS_FRAGMENT;
                let status = job::js_reg(slot, job::JS_STATUS);
                if off == job::js_reg(slot, job::JS_COMMAND_NEXT) && v == job::CMD_START {
                    self.hw.set_reg(status, JsStatus::RAW_ACTIVE);
                    match self.signal {
                        Signal::Timeout => {}
                        Signal::Mmu => self.hw.set_reg(mmu_reg::MMU_IRQ_RAWSTAT, mmu_reg::irq_page_fault(0)),
                        Signal::Job => self.hw.set_reg(job::JOB_IRQ_RAWSTAT, job::irq_done(slot)),
                    }
                    return;
                }
                self.hw.w32(off, v);
                if off == job::js_reg(slot, job::JS_COMMAND) && v == job::CMD_HARD_STOP && self.stops {
                    self.hw.set_reg(status, JsStatus::RAW_DONE);
                }
                if off == gpu::GPU_COMMAND && self.hw.get_reg(status) == JsStatus::RAW_ACTIVE {
                    if v == gpu::CMD_SOFT_RESET && !self.soft_reset_works {
                        self.hw.set_reg(gpu::GPU_IRQ_RAWSTAT, 0);
                    } else if v == gpu::CMD_SOFT_RESET || v == gpu::CMD_HARD_RESET {
                        self.hw.set_reg(gpu::GPU_IRQ_RAWSTAT, gpu::IRQ_RESET_COMPLETED);
                        self.hw.set_reg(status, 0);
                    }
                }
            }
        }
        struct FastClock(FakeClock);
        impl Clock for FastClock {
            fn now_ns(&self) -> u64 { self.0.now_ns() }
            fn wait(&self, ns: u64) { self.0.wait(ns.max(1_000_000)) }
        }
        for signal in [Signal::Timeout, Signal::Mmu, Signal::Job] {
            for (stops, soft_reset_works) in [(true, true), (false, true), (false, false)] {
                let (hw, alloc) = MockMaliHw::new(16 * PAGE_SIZE);
                let clock = FastClock(FakeClock::default());
                let fault_hw = FaultHw { hw: hw.clone(), signal, stops, soft_reset_works };
                let mut dev = MaliDevice::init(fault_hw, &clock, alloc).unwrap();
                let first = hw.writes().len();
                let err = dev.submit_chain(&clock, JS_FRAGMENT, 0x1000, None).unwrap_err();
                let fault = match (stops, err) {
                    (true, MaliError::JobFault(f)) | (false, MaliError::GpuHung(f)) => f,
                    (_, e) => panic!("unexpected {signal:?} outcome with stops={stops}: {e:?}"),
                };
                assert_eq!(fault.js_status, JsStatus::Active, "preserve the original {signal:?} fault");
                assert_ne!(hw.get_reg(job::js_reg(JS_FRAGMENT, job::JS_STATUS)), JsStatus::RAW_ACTIVE);
                let writes = hw.writes();
                let recovery = &writes[first..];
                assert!(recovery.contains(&(job::js_reg(JS_FRAGMENT, job::JS_COMMAND), job::CMD_HARD_STOP)));
                assert_eq!(recovery.contains(&(gpu::GPU_COMMAND, gpu::CMD_SOFT_RESET)), !stops);
                assert_eq!(recovery.contains(&(gpu::GPU_COMMAND, gpu::CMD_HARD_RESET)), !stops && !soft_reset_works);
                if stops { continue; }

                // A hung device takes no jobs, also after a reset that failed.
                let status = mmu_reg::as_reg(0, mmu_reg::AS_STATUS);
                hw.set_reg(status, mmu_reg::AS_STATUS_ACTIVE);
                assert!(matches!(dev.reset(&clock), Err(MaliError::Timeout(_))));
                assert!(matches!(dev.probe_write_value(&clock), Err(MaliError::GpuHung(_))));
                assert!(hw.executed_jobs().is_empty());
                hw.set_reg(status, 0);
                dev.reset(&clock).unwrap();
                assert_eq!(hw.executed_jobs().len(), 1, "the reset ran its probe");
                assert_eq!(hw.get_reg(gpu::SHADER_CONFIG), gpu::SHADER_CONFIG_RELAX_TYPE_CHECK);
                assert_eq!(hw.get_reg(job::JOB_IRQ_MASK), !0);
                dev.probe_write_value(&clock).unwrap();
            }
        }
    }

    #[test]
    fn lpae_four_level_walk_and_permissions() {
        let (_hw, mut alloc) = MockMaliHw::new(2 * 1024 * 1024);
        let mut mmu = MaliMmu::new(&mut alloc).unwrap();

        // Map three widely separated 48-bit GPU VAs exercising all 4 levels (L0..L3).
        let mappings = [
            (0x0000_0000_1000_0000u64, 0x1000_4000u64, MapFlags::DMA_RW),
            (0x0000_1234_5678_9000u64, 0x1002_8000u64, MapFlags::SHADER_RX),
            (0x0000_FF80_0001_F000u64, 0x1004_0000u64, MapFlags::GPU_CACHED_RW),
        ];
        for (va, pa, flags) in mappings {
            mmu.map_page(&mut alloc, va, pa, flags).unwrap();
        }

        for (va, pa, flags) in mappings {
            let (got_pa, pte) = mmu.translate(&alloc, va + 0x345).unwrap();
            assert_eq!(got_pa, pa + 0x345);
            assert_eq!(pte & 0x3, PTE_TYPE_PAGE);
            assert_eq!((pte >> 2) & 0x7, flags.attr_idx as u64);
            assert_eq!(pte & PTE_AP_READ != 0, flags.read);
            assert_eq!(pte & PTE_AP_WRITE != 0, flags.write);
            assert_eq!(pte & crate::mmu::PTE_XN != 0, !flags.exec);
            assert_eq!((pte >> 8) & 0x3, Shareability::Inner as u64);
        }

        // Unmapped address returns None; unmapping clears the leaf.
        assert_eq!(mmu.translate(&alloc, 0x0000_0000_2000_0000), None);
        mmu.unmap_page(&mut alloc, mappings[1].0).unwrap();
        assert_eq!(mmu.translate(&alloc, mappings[1].0), None);
        assert!(mmu.translate(&alloc, mappings[0].0).is_some());

        // Transtab low bits encode ADRMODE_TABLE (3) | READ_INNER (1<<2) | SHARE_OUTER (1<<4).
        let tt = mmu.as_transtab();
        assert_eq!(tt & 0xFFF, mmu_reg::TRANSTAB_ADRMODE_TABLE | mmu_reg::TRANSTAB_READ_INNER | mmu_reg::TRANSTAB_SHARE_OUTER);
        assert_eq!(tt & !0xFFF, mmu.l0_pa());
    }

    #[test]
    fn descriptor_exact_bitfields_and_roundtrips() {
        // JobHeader bitfield layout.
        let mut hdr = JobHeader::new(JobType::Fragment, 7);
        hdr.barrier = true;
        hdr.invalidate_cache = true;
        hdr.enable_texture_mapper = true;
        hdr.dep1 = 3;
        hdr.dep2 = 5;
        hdr.next_job = 0x1000_4040;
        let raw = hdr.to_bytes();
        assert_eq!(raw.len(), 32);
        let flags = u16::from_le_bytes([raw[0x10], raw[0x11]]);
        assert_eq!(flags & 1, 1, "is_64b");
        assert_eq!((flags >> 1) & 0x7F, JobType::Fragment as u16);
        assert_eq!(flags & (1 << 8), 1 << 8, "barrier");
        assert_eq!(flags & (1 << 9), 1 << 9, "invalidate_cache");
        assert_eq!(flags & (1 << 12), 1 << 12, "enable_texture_mapper");
        assert_eq!(u16::from_le_bytes([raw[0x12], raw[0x13]]), 7);
        assert_eq!(u16::from_le_bytes([raw[0x14], raw[0x15]]), 3);
        assert_eq!(u16::from_le_bytes([raw[0x16], raw[0x17]]), 5);
        assert_eq!(JobHeader::from_bytes(&raw), Some(hdr));

        // FragmentJob 1024x600 tiles: 64x38 tiles -> bound_max = (63, 37), fbd_ptr | 1.
        let fbd_va = 0x1001_0000u64;
        let frag = FragmentJob::new(1, 1024, 600, tag_mfbd_ptr(fbd_va, 1, false));
        let fb = frag.to_bytes();
        assert_eq!(u32::from_le_bytes(fb[0x20..0x24].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(fb[0x24..0x28].try_into().unwrap()),
            pack_tile_coord(63, 37)
        );
        assert_eq!(u64::from_le_bytes(fb[0x28..0x30].try_into().unwrap()), fbd_va | 1);

        // MFBD + MfbdColorTarget layout.
        let mfbd = Mfbd::new(1024, 600, MidgardTiler::disabled());
        let mb = mfbd.to_bytes();
        assert_eq!(u16::from_le_bytes([mb[0x20], mb[0x21]]), 1023);
        assert_eq!(u16::from_le_bytes([mb[0x22], mb[0x23]]), 599);
        assert_eq!(u16::from_le_bytes([mb[0x3C], mb[0x3D]]), MidgardTiler::HIERARCHY_DISABLED);

        let rt = MfbdColorTarget::new_linear(
            0x2000_0000,
            1024 * 4,
            ColorTargetFormat::Bgra8888Linear,
            Some([1.0, 0.5, 0.0, 1.0]),
        );
        let rb = rt.to_bytes();
        assert_eq!(u64::from_le_bytes(rb[0x20..0x28].try_into().unwrap()), 0x2000_0000);
        assert_eq!(u32::from_le_bytes(rb[0x28..0x2C].try_into().unwrap()), 4096);
        // Pre-swizzled BGRA8888 clear word (`B=0x00, G=0x80, R=0xFF, A=0xFF` -> `0xFFFF_8000`).
        assert_eq!(u32::from_le_bytes(rb[0x30..0x34].try_into().unwrap()), 0xFFFF_8000);

        // RSD shader pointer carries first_tag in low 4 bits.
        let rsd = RendererStateDescriptor::new(0x1002_0000, 0x9, 4, 2);
        let rsb = rsd.to_bytes();
        assert_eq!(u64::from_le_bytes(rsb[0x00..0x08].try_into().unwrap()), 0x1002_0009);

        // Viewport, AttributeBuffer, AttributeMeta, Texture2d, Sampler sizes & key words.
        let vp = Viewport::fullscreen(1024, 600).to_bytes();
        assert_eq!(u16::from_le_bytes([vp[0x1C], vp[0x1D]]), 1023);
        assert_eq!(u16::from_le_bytes([vp[0x1E], vp[0x1F]]), 599);

        let ab = AttributeBuffer::linear(0x1003_0000, 16, 64).to_bytes();
        assert_eq!(u64::from_le_bytes(ab[0..8].try_into().unwrap()), 0x1003_0001);
        assert_eq!(u32::from_le_bytes(ab[8..12].try_into().unwrap()), 16);

        let am = AttributeMeta::new(1, MaliFormat::Rg32F, swizzle::RG01, 8).to_bytes();
        assert_eq!(am[0], 1);
        assert_eq!(u32::from_le_bytes(am[4..8].try_into().unwrap()), 8);

        let tex = Texture2d::new_linear(256, 128, MaliFormat::Rgba8Unorm, swizzle::RGBA, 0x1004_0000, 1024).to_bytes();
        assert_eq!(u16::from_le_bytes([tex[0], tex[1]]), 255);
        assert_eq!(u16::from_le_bytes([tex[2], tex[3]]), 127);
        assert_eq!(u64::from_le_bytes(tex[0x20..0x28].try_into().unwrap()), 0x1004_0000);
        assert_eq!(u32::from_le_bytes(tex[0x28..0x2C].try_into().unwrap()), 1024);

        let samp = Sampler::new(FilterMode::Linear, WrapMode::ClampToEdge, WrapMode::Repeat).to_bytes();
        assert_eq!(u16::from_le_bytes([samp[0], samp[1]]), 1 << 5); // Linear (bits 0..1=0) + normalized_coords (bit 5)
        assert_eq!(u32::from_le_bytes(samp[8..12].try_into().unwrap()) & 0xFF, 0x89);
    }

    #[test]
    fn init_and_probe_write_value_succeeds_through_lpae() {
        let (hw, alloc) = MockMaliHw::new(4 * 1024 * 1024);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();

        assert_eq!(dev.info.gpu_id, GPU_ID_T860_R2P0);
        assert_eq!(dev.info.shader_cores(), 4);
        assert_eq!(dev.info.va_bits(), 48);
        assert_eq!(dev.info.pa_bits(), 40);

        // Verify power-on order: L2 -> Tiler -> Shader.
        let pwr_order: Vec<u32> = hw
            .writes()
            .into_iter()
            .map(|(off, _)| off)
            .filter(|&o| [gpu::L2_PWRON_LO, gpu::TILER_PWRON_LO, gpu::SHADER_PWRON_LO].contains(&o))
            .collect();
        assert_eq!(pwr_order, vec![gpu::L2_PWRON_LO, gpu::TILER_PWRON_LO, gpu::SHADER_PWRON_LO]);

        // Verify AS0 commands issued: UPDATE -> LOCK -> FLUSH_PT -> LOCK -> FLUSH_MEM.
        assert_eq!(
            hw.as_commands(),
            vec![
                (0, mmu_reg::CMD_UPDATE),
                (0, mmu_reg::CMD_LOCK),
                (0, mmu_reg::CMD_FLUSH_PT),
                (0, mmu_reg::CMD_LOCK),
                (0, mmu_reg::CMD_FLUSH_MEM),
            ]
        );

        // Execute WriteValue probe on JS2; verifies LPAE walk, JS_STATUS == Done, sentinel zeroed.
        dev.probe_write_value(&clock).unwrap();
        let jobs = hw.executed_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].slot, JS_COMPUTE);
        assert_eq!(jobs[0].job_type, JobType::WriteValue);

        dev.shutdown();
        assert_eq!(hw.get_reg(gpu::SHADER_READY_LO), 0);
        assert_eq!(hw.get_reg(gpu::L2_READY_LO), 0);
    }

    #[test]
    fn submit_clear_fills_linear_framebuffer_via_mfbd() {
        let (hw, alloc) = MockMaliHw::new(8 * 1024 * 1024);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();

        let (w, h) = (64u32, 32u32);
        let stride = w * 4;
        let fb = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).unwrap();

        // Clear to solid Makepad blue-ish RGBA = (0.0, 0.5, 1.0, 1.0) -> BGRA = 0xFF_00_80_FF.
        dev.submit_clear(
            &clock,
            fb.pa,
            w,
            h,
            stride,
            ColorTargetFormat::Bgra8888Linear,
            [0.0, 0.5, 1.0, 1.0],
        )
        .unwrap();

        let jobs = hw.executed_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].slot, JS_FRAGMENT);
        assert_eq!(jobs[0].job_type, JobType::Fragment);

        // First and last pixel in simulated linear framebuffer hold BGRA(255, 128, 0, 255).
        assert_eq!(dev.alloc.read_u32(&fb, 0), 0xFF00_80FF);
        assert_eq!(dev.alloc.read_u32(&fb, ((h - 1) * stride + (w - 1) * 4) as usize), 0xFF00_80FF);
    }

    #[test]
    fn clear_crosses_pages_without_writing_row_padding() {
        let (hw, alloc) = MockMaliHw::new(8 * 1024 * 1024);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw, &clock, alloc).unwrap();
        let (width, stride) = (PAGE_SIZE + 4, PAGE_SIZE + 16);
        let mut bytes = vec![0xa5; stride * 3];
        let fb = dev.alloc.alloc_gpu(bytes.len(), PAGE_SIZE).unwrap();
        dev.alloc.write_buf(&fb, 0, &bytes);
        dev.submit_clear(&clock, fb.pa, (width / 4) as u32, 3, stride as u32,
            ColorTargetFormat::Rgba8888Linear, [0.25, 0.5, 1.0, 1.0]).unwrap();
        dev.alloc.read_buf(&fb, 0, &mut bytes);
        for row in bytes.chunks_exact(stride) {
            assert!(row[..width].chunks_exact(4).all(|p| p == [64, 128, 255, 255]));
            assert!(row[width..].iter().all(|&b| b == 0xa5));
        }
    }

    #[test]
    fn submit_frame_chains_vertex_tiler_and_fragment_jobs() {
        let (hw, alloc) = MockMaliHw::new(8 * 1024 * 1024);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();

        let (w, h) = (128u32, 64u32);
        let stride = w * 4;
        let fb = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).unwrap();
        let vs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let fs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let vb_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.map_identity_and_flush(&clock, vs_buf.pa, vs_buf.len, MapFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, fs_buf.pa, fs_buf.len, MapFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, vb_buf.pa, vb_buf.len, MapFlags::DMA_RO).unwrap();

        let attrs = [AttributeBuffer::linear(vb_buf.pa, 8, 32)];
        let attr_meta = [AttributeMeta::new(0, MaliFormat::Rg32F, swizzle::RG01, 0)];
        let vary_meta = [AttributeMeta::new(1, MaliFormat::Rg32F, swizzle::RG01, 0)];

        let draw = MaliDrawCall {
            vertex_shader: MaliStageCode {
                code_va: vs_buf.pa,
                first_tag: 0x5,
                work_reg_count: 2,
                uniform_reg_count: 1,
                uses_discard: false,
                reads_fragcoord: false,
            },
            fragment_shader: MaliStageCode {
                code_va: fs_buf.pa,
                first_tag: 0x8,
                work_reg_count: 2,
                uniform_reg_count: 1,
                uses_discard: false,
                reads_fragcoord: false,
            },
            draw_mode: DrawMode::Triangles,
            vertex_count: 6,
            instance_count: 2,
            draw_start: 0,
            index_buf: None,
            attributes: &attrs,
            attribute_meta: &attr_meta,
            varying_meta: &vary_meta,
            varying_stride: 8,
            push_uniforms_va: 0,
            ubos: &[],
            textures: &[],
            samplers: &[],
            blend: BlendMode::PremultipliedAlpha,
            viewport: None,
        };

        dev.submit_frame(
            &clock,
            fb.pa,
            w,
            h,
            stride,
            ColorTargetFormat::Bgra8888Linear,
            Some([0.1, 0.2, 0.3, 1.0]),
            &[draw, draw],
        )
        .unwrap();

        let jobs = hw.executed_jobs();
        assert_eq!(jobs.len(), 5, "2*(Vertex+Tiler) on JS1 + 1 Fragment on JS0");
        assert_eq!((jobs[0].slot, jobs[0].job_type, jobs[0].job_index, jobs[0].dep1), (JS_VERTEX_TILER, JobType::Vertex, 1, 0));
        assert_eq!((jobs[1].slot, jobs[1].job_type, jobs[1].job_index, jobs[1].dep1), (JS_VERTEX_TILER, JobType::Tiler, 2, 1));
        assert_eq!((jobs[2].slot, jobs[2].job_type, jobs[2].job_index, jobs[2].dep1), (JS_VERTEX_TILER, JobType::Vertex, 3, 0));
        assert_eq!((jobs[3].slot, jobs[3].job_type, jobs[3].job_index, jobs[3].dep1), (JS_VERTEX_TILER, JobType::Tiler, 4, 3));
        assert_eq!((jobs[4].slot, jobs[4].job_type, jobs[4].job_index, jobs[4].dep1), (JS_FRAGMENT, JobType::Fragment, 1, 0));
        assert_ne!(jobs[0].next_job, 0);
        assert_eq!(jobs[3].next_job, 0, "end of JS1 chain");
    }

    #[test]
    fn unmapped_job_reports_full_mmu_fault_diagnostics() {
        let (hw, alloc) = MockMaliHw::new(2 * 1024 * 1024);
        let clock = FakeClock::default();
        let dev = MaliDevice::init(hw, &clock, alloc).unwrap();

        let unmapped_va = 0x0000_0000_4000_0000u64;
        let err = dev.submit_chain(&clock, JS_COMPUTE, unmapped_va, None).unwrap_err();
        match err {
            MaliError::JobFault(f) => {
                assert_eq!(f.slot, JS_COMPUTE);
                assert_eq!(f.js_status, JsStatus::MmuTranslationFault(0));
                assert_eq!(f.as_fault_address, unmapped_va);
                assert_eq!(f.gpu_fault_address, unmapped_va);
            }
            other => panic!("expected JobFault, got {other:?}"),
        }
    }

    #[test]
    fn read_only_target_triggers_permission_fault_and_wrong_gpu_rejected() {
        let (hw, alloc) = MockMaliHw::new(2 * 1024 * 1024);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw, &clock, alloc).unwrap();

        let job_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let ro_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.map_identity_and_flush(&clock, job_buf.pa, job_buf.len, MapFlags::DMA_RW).unwrap();
        dev.map_identity_and_flush(&clock, ro_buf.pa, ro_buf.len, MapFlags::DMA_RO).unwrap();
        dev.alloc.write_u64(&ro_buf, 0, 0xCAFE_BABE);
        dev.alloc.write_buf(&job_buf, 0, &WriteValueJob::write_zero(1, ro_buf.pa).to_bytes());

        let err = dev.submit_chain(&clock, JS_COMPUTE, job_buf.pa, Some((&job_buf, 0))).unwrap_err();
        match err {
            MaliError::JobFault(f) => {
                assert_eq!(f.js_status, JsStatus::MmuPermissionFault(3));
                assert_eq!(f.as_fault_address, ro_buf.pa);
                assert_eq!(f.job_exception_status, 0xCB);
            }
            other => panic!("expected permission fault, got {other:?}"),
        }
        assert_eq!(dev.alloc.read_u64(&ro_buf, 0), 0xCAFE_BABE, "RO target remained untouched");

        // Wrong GPU ID rejected cleanly.
        let (bad_hw, bad_alloc) = MockMaliHw::new(64 * 1024);
        bad_hw.set_reg(gpu::GPU_ID, 0x0750_0000);
        assert_eq!(
            MaliDevice::init(bad_hw, &clock, bad_alloc).err(),
            Some(MaliError::NotT860 { gpu_id: 0x0750_0000 })
        );
    }

    #[test]
    fn submit_frame_with_textures_samplers_ubos_and_indices() {
        let (hw, alloc) = MockMaliHw::new(8 * 1024 * 1024);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();

        let (w, h) = (1024u32, 600u32);
        let stride = w * 4;
        let fb = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).unwrap();
        let vs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let fs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let tex_data = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let ubo_data = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let idx_data = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        for b in [vs_buf, fs_buf] {
            dev.map_identity_and_flush(&clock, b.pa, b.len, MapFlags::SHADER_RX).unwrap();
        }
        for b in [tex_data, ubo_data, idx_data] {
            dev.map_identity_and_flush(&clock, b.pa, b.len, MapFlags::DMA_RO).unwrap();
        }

        let textures = [Texture2d::new_linear(16, 16, MaliFormat::Rgba8Unorm, swizzle::RGBA, tex_data.pa, 64)];
        let samplers = [Sampler::new(FilterMode::Linear, WrapMode::ClampToEdge, WrapMode::ClampToEdge)];
        let ubos = [(ubo_data.pa, 256)];
        let draw = MaliDrawCall {
            vertex_shader: MaliStageCode { code_va: vs_buf.pa, first_tag: 0x8, work_reg_count: 4, uniform_reg_count: 2, uses_discard: false, reads_fragcoord: false },
            fragment_shader: MaliStageCode { code_va: fs_buf.pa, first_tag: 0x3, work_reg_count: 4, uniform_reg_count: 2, uses_discard: true, reads_fragcoord: true },
            draw_mode: DrawMode::Triangles,
            vertex_count: 4,
            instance_count: 1,
            draw_start: 0,
            index_buf: Some((idx_data.pa, IndexType::Uint16, 6)),
            attributes: &[],
            attribute_meta: &[],
            varying_meta: &[],
            varying_stride: 0,
            push_uniforms_va: ubo_data.pa,
            ubos: &ubos,
            textures: &textures,
            samplers: &samplers,
            blend: BlendMode::StraightAlpha,
            viewport: Some(Viewport::fullscreen(1024, 600)),
        };

        dev.submit_frame(&clock, fb.pa, w, h, stride, ColorTargetFormat::Xrgb8888Linear, Some([0.0, 0.0, 0.0, 1.0]), &[draw]).unwrap();
        assert_eq!(hw.executed_jobs().len(), 3);
        let bad = MaliDrawCall { vertex_count: u32::MAX, instance_count: 2, ..draw };
        assert!(matches!(dev.submit_frame(
            &clock, fb.pa, w, h, stride, ColorTargetFormat::Xrgb8888Linear, None, &[bad]
        ), Err(MaliError::InvalidArg(_))));
        let too_many = core::iter::repeat_n(draw, usize::from(u16::MAX) / 2 + 1);
        assert!(matches!(dev.submit_frame_iter(
            &clock, fb.pa, w, h, stride, ColorTargetFormat::Xrgb8888Linear, None, too_many
        ), Err(MaliError::InvalidArg(_))));
        assert_eq!(hw.executed_jobs().len(), 3);
    }

    fn submit_indexed_draw<const N: usize>(
        ram_bytes: usize,
        vertex_count: u32,
        instance_count: u32,
        index_type: IndexType,
        indices: &[[u8; N]],
    ) -> (MaliDevice<MockMaliHw, MockGpuAlloc>, u64) {
        let (hw, alloc) = MockMaliHw::new(ram_bytes);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw, &clock, alloc).unwrap();
        let fb = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let code = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let ib = dev.alloc.alloc_gpu(indices.as_flattened().len(), PAGE_SIZE).unwrap();
        dev.alloc.write_buf(&ib, 0, indices.as_flattened());
        dev.map_identity_and_flush(&clock, ib.pa, ib.len, MapFlags::DMA_RO).unwrap();
        dev.map_identity_and_flush(&clock, code.pa, code.len, MapFlags::SHADER_RX).unwrap();
        let stage = MaliStageCode {
            code_va: code.pa, first_tag: 0x8, work_reg_count: 2, uniform_reg_count: 0,
            uses_discard: false, reads_fragcoord: false,
        };
        let draw = MaliDrawCall {
            vertex_shader: stage, fragment_shader: stage, draw_mode: DrawMode::Triangles,
            vertex_count, instance_count, draw_start: 0,
            index_buf: Some((ib.pa, index_type, indices.len() as u32)),
            attributes: &[], attribute_meta: &[],
            varying_meta: &[AttributeMeta::new(1, MaliFormat::Rg32F, swizzle::RG01, 0)],
            varying_stride: 32, push_uniforms_va: 0, ubos: &[], textures: &[], samplers: &[],
            blend: BlendMode::PremultipliedAlpha, viewport: None,
        };
        dev.submit_frame(&clock, fb.pa, 16, 16, 64, ColorTargetFormat::Bgra8888Linear, None, &[draw]).unwrap();
        (dev, ib.pa)
    }

    #[test]
    fn tiler_prefix_invocation_covers_sparse_ring_vertex_count_above_index_count() {
        let indices: Vec<_> = (0..90_900u32)
            .chain(94_488..95_028) // slot 30 tail
            .chain(95_046..98_094) // slot 31
            .map(u32::to_le_bytes)
            .collect();
        assert_eq!(indices.len(), 94_488);
        let (dev, idx_va) = submit_indexed_draw(32 * 1024 * 1024, 98_112, 1, IndexType::Uint32, &indices);
        let jobs = dev.mmio.executed_jobs();
        assert_eq!((jobs[0].job_type, jobs[1].job_type), (JobType::Vertex, JobType::Tiler));
        let (vs, tiler) = (jobs[0].gpu_va, jobs[1].gpu_va);
        let ram = dev.alloc.ram.lock().unwrap();
        assert_eq!(ram.read_u32_pa(vs + 0x20), Some(98_111));
        assert_eq!(ram.read_u32_pa(tiler + 0x20), Some(98_111), "must cover slot 31 through vertex 98,093");
        assert_eq!(ram.read_u32_pa(tiler + 0x34), Some(94_487));
        assert_eq!(ram.read_u64_pa(tiler + 0x38), Some(idx_va));
    }

    #[test]
    fn tiler_prefix_preserves_indexed_quad_when_index_count_exceeds_vertex_count() {
        let indices = [0, 1, 2, 2, 1, 3].map(u16::to_le_bytes);
        let (dev, idx_va) = submit_indexed_draw(8 * 1024 * 1024, 4, 8, IndexType::Uint16, &indices);
        let jobs = dev.mmio.executed_jobs();
        assert_eq!(jobs[1].job_type, JobType::Tiler);
        let tiler = jobs[1].gpu_va;
        let last_index_va = idx_va + 10;
        {
            let mut ram = dev.alloc.ram.lock().unwrap();
            assert_eq!(ram.read_u32_pa(tiler + 0x20), Some(5 | (7 << 3)));
            assert_eq!((ram.read_u32_pa(tiler + 0x24).unwrap() >> 22) & 0x3f, 3);
            assert_eq!(ram.read_u32_pa(tiler + 0x34), Some(5));
            // Index 6 exceeds the vertex field even though it fits the packed invocation word.
            assert!(ram.write_pa(last_index_va, &6u16.to_le_bytes()));
        }
        let err = dev.submit_chain(&FakeClock::default(), JS_VERTEX_TILER, jobs[0].gpu_va, None).unwrap_err();
        let MaliError::JobFault(fault) = err else { panic!("expected index fault, got {err:?}") };
        assert_eq!(fault.js_status, JsStatus::DataInvalidFault);
        assert_eq!(fault.as_fault_address, last_index_va);
    }

    #[test]
    fn attribute_meta_encodes_midgard_f16_formats() {
        assert_eq!(MaliFormat::R16F as u8, 0xC7);
        assert_eq!(MaliFormat::Rg16F as u8, 0xCF);
        assert_eq!(MaliFormat::Rgb16F as u8, 0xD7);
        assert_eq!(MaliFormat::Rgba16F as u8, 0xDF);
        for (lanes, f16_fmt, f32_fmt) in [
            (1u8, MaliFormat::R16F, MaliFormat::R32F),
            (2u8, MaliFormat::Rg16F, MaliFormat::Rg32F),
            (3u8, MaliFormat::Rgb16F, MaliFormat::Rgb32F),
            (4u8, MaliFormat::Rgba16F, MaliFormat::Rgba32F),
        ] {
            assert_eq!(MaliFormat::f16_lanes(lanes), f16_fmt);
            assert_eq!(MaliFormat::lanes_for(lanes, true), f16_fmt);
            assert_eq!(MaliFormat::lanes_for(lanes, false), f32_fmt);
            assert_eq!(f32_fmt as u8 + 0x20, f16_fmt as u8);
            let meta = AttributeMeta::new(1, f16_fmt, swizzle::RGBA, 16);
            let bytes = meta.to_bytes();
            let w0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
            let off = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
            assert_eq!(w0 & 0x1FF, 1);
            assert_eq!((w0 >> 9) & 1, 1);
            assert_eq!(((w0 >> 10) & 0x0FFF) as u16, swizzle::RGBA);
            assert_eq!((w0 >> 22) as u8, f16_fmt as u8);
            assert_eq!(off, 16);
        }
        let candidate = AttributeMeta::with_raw_format(1, 0xDF, swizzle::RGBA, 16).to_bytes();
        let w0 = u32::from_le_bytes(candidate[..4].try_into().unwrap());
        assert_eq!(w0 >> 22, 0xDF, "raw format byte in the hardware descriptor");
    }
}
