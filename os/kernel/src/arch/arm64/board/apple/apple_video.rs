//! Bare-metal Apple Silicon hardware video bring-up (`M1..M5`, verified on `t8132`):
//! `SCALER0` (`IOSA` + `APIODMA 5.0` BGRA8888 -> NV12 CSC), `AVE` (H.264/HEVC encoder), and
//! `AVD v4` (H.264/HEVC/AV1 decoder).
//!
//! Discovers every register block, PMGR power-domain chain, FPAG clock-protection slice, multi-TRAD
//! Gen3 DART, and pre-loaded `AVE` firmware segment directly from iBoot's raw ADT in reserved RAM.
//! Pre-loaded writable firmware segments (`AVE` `__DATA`) are copied into fresh kernel DMA frames so
//! iBoot's carveouts stay pristine across kexec/reboots.
#[path = "apple_video_frame.rs"]
mod frame;

use super::super::{apple_cpu_dvfs::service_policy::{ServiceHold, VideoIdle}, apple_mmu, boot_store, mm_heap, mmu::phys_to_virt, sched_arm64, timer};
use super::super::apple_aic::media::{self, Engine};
use super::apple_dma::{AppleDma, AppleDmaBuf, ResidentMedia, VideoDma};
use super::apple_hw::{self, Regs, TimerClock};
use super::apple_pmp::ApplePmp;
use super::apple_trace::{self, Event};
#[cfg(feature = "video-selftest")]
use super::apple_wdt;
use alloc::{boxed::Box, collections::BTreeMap, format, string::String, vec::Vec};
use apple_ave::{
    boot_ave_firmware_diag, init_ave_core_qos, init_ave_dart, init_ave_stage1_config,
    parse_coded_header, power_down_ave, power_up_ave, shutdown_ave_firmware, write_ave_cmd_header,
    write_ave_complete_cmd, write_ave_config_cmd, write_ave_h264_sps_pps_annexb_for_fps,
    HevcPictureOrder, write_ave_halt_cmd, write_ave_hevc_vps_sps_pps_annexb, write_ave_process_avc,
    write_ave_process_hevc, write_ave_start_avc, write_ave_start_hevc, AveBootDiag, AveCodec,
    AveCodedFrameInfo, AveEncodeJob, AveIpcEngine, AvePixelFormat, AveSessionConfig, AveStage1Config,
    AveStartAvcBuffers, AveStartAvcLayout, AveStartHevcLayout, AveSurface,
    AVE_CHIP_ID_T8132, AVE_CMD_CLOSE, AVE_CMD_CONFIG_BYTES, AVE_CMD_HEADER_BYTES, AVE_CMD_OPEN,
    AVE_CMD_PROCESS_AVC_BYTES, AVE_CMD_PROCESS_HEVC_BYTES, AVE_CMD_PROCESS_HEVC_ZERO_BYTES, AVE_CMD_START_AVC_BYTES,
    AVE_CMD_START_HEVC_BYTES, AVE_CMD_STOP, AVE_FW_HEAP_DEFAULT_BYTES, AVE_HEVC_SLICE_HDR_BUF_BYTES,
    AVE_HEVC_SLICE_HDR_SLOT_STRIDE, AVE_MCC_DSID_T8132, AVE_RING_HEAP_BYTES,
};
#[cfg(feature = "video-selftest")]
use apple_ave::AveThroughputMode;
#[cfg(feature = "video-selftest")]
use apple_avd::{power_down_avd, power_up_and_reset_avd};
use apple_dart::{layout::{t8020, t8110}, Dart, DartGen, IoProt};
#[cfg(feature = "video-selftest")]
use apple_scaler::submit_piodma_frame;
use apple_scaler::{
    build_bgra_to_nv12_cmdlist, idle_scaler_fabric, init_scaler_hw, init_scaler_dart,
    kick_piodma_frame, power_down_scaler, power_up_and_reset_scaler, wait_piodma_frame, ScalerError,
    ColorRange, ColorSpace, ScalerJob, ScalerPixelFormat, ScalerRect,
    ScalerSurface,
};
use core::cell::RefCell;
use core::fmt::Write;
#[cfg(feature = "video-selftest")]
use makepad_os_apple_core::apple_adt::AdtAvd;
use makepad_os_apple_core::apple_adt::{
    AdtAve, AdtMediaDart, AdtMediaGraph, AdtScaler, AdtView,
};

const MAX_DART_TRADS: usize = 3;
use makepad_os_apple_core::apple_dart::{DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::PmgrBus;
use makepad_os_core::arm64::PteFlags;
#[cfg(feature = "video-selftest")]
use makepad_os_core::drv::DmaAlloc;
use makepad_os_core::drv::{Clock, DmaMem, Mmio};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::HalError;

macro_rules! vlog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

const PAGE_16K: u64 = 16384;
#[cfg(feature = "video-selftest")]
const WDT_SECS: u32 = 30;
const FRAME_TIMEOUT_NS: u64 = 500_000_000;
const FW_BOOT_TIMEOUT_NS: u64 = 2_000_000_000;

/// Keep the exclusive encoder lease across a switch. Only frame completion
/// waits may yield, after publication and outside guarded register accesses.
struct FrameClock(Option<media::Wait>);
impl Clock for FrameClock {
    fn now_ns(&self) -> u64 { TimerClock.now_ns() }
    fn wait(&self, ns: u64) {
        if let Some(wait) = &self.0 {
            wait.sleep();
        } else {
            TimerClock.wait(ns);
            super::super::sched_arm64::yield_if_requested();
        }
    }
}

/// Expected live macOS `VTPixelTransferSession` 640x360 BGRA -> Limited-range BT.709 NV12 sum
/// for frame 0 of our 8-bar test pattern (`docs/hw-specs/apple-m4-ave-avd.md` §8).
#[cfg(feature = "video-selftest")]
const EXPECTED_BARS_FRAME0_NV12_SUM: u64 = 42_616_800;

/// Maps a 16 KiB-aligned RAM span for CPU access (reusing the kernel direct map when covered).
fn map_ram(pa: u64, len: u64) -> Option<u64> {
    if pa & (PAGE_16K - 1) != 0 || len == 0 {
        return None;
    }
    let direct = |at: u64| apple_mmu::translate(phys_to_virt(at)).is_some_and(|(found, _)| found == at);
    if direct(pa) && direct(pa + len.saturating_sub(PAGE_16K)) {
        Some(phys_to_virt(pa))
    } else {
        apple_mmu::map_mmio_16k(pa, len, PteFlags::KernelRw)
    }
}

/// Locates and parses iBoot's raw Apple Device Tree (`ADT`) preserved inside `reserved` memory.
fn find_adt(reserved: &[DtbMemRegion]) -> Option<AdtView<'static>> {
    reserved.iter().find_map(|r| {
        if r.base & (PAGE_16K - 1) != 0 || r.size < PAGE_16K {
            return None;
        }
        let head = map_ram(r.base, PAGE_16K)?;
        // SAFETY: one mapped boot-time reserved RAM page that nothing mutates.
        let first = unsafe { core::slice::from_raw_parts(head as *const u8, 40) };
        let count = |at: usize| u32::from_le_bytes([first[at], first[at + 1], first[at + 2], first[at + 3]]);
        let name = first[8..40].split(|&b| b == 0).next().unwrap_or_default();
        if !(1..=256).contains(&count(0))
            || count(4) > 256
            || name.is_empty()
            || !name.iter().all(u8::is_ascii_graphic)
        {
            return None;
        }
        let size = r.size & !(PAGE_16K - 1);
        let va = map_ram(r.base, size)?;
        (1..=size / PAGE_16K).find_map(|pages| {
            // SAFETY: inside the mapped reserved boot ADT span.
            let bytes = unsafe { core::slice::from_raw_parts(va as *const u8, (pages * PAGE_16K) as usize) };
            AdtView::parse(bytes).ok()
        })
    })
}

/// Page-cached `PmgrBus` over guarded `apple_hw::Regs`, avoiding duplicate MMIO page mappings.
struct KernelPmgrBus {
    pages: RefCell<BTreeMap<u64, Regs>>,
}

impl KernelPmgrBus {
    fn new() -> Self {
        Self { pages: RefCell::new(BTreeMap::new()) }
    }

    fn page_for(&self, pa: u64) -> Result<(Regs, u32), HalError> {
        let base = pa & !(PAGE_16K - 1);
        let off = (pa - base) as u32;
        if let Some(&regs) = self.pages.borrow().get(&base) {
            return Ok((regs, off));
        }
        let regs = Regs::map(base, PAGE_16K as u32).map_err(|_| HalError::Io)?;
        self.pages.borrow_mut().insert(base, regs);
        Ok((regs, off))
    }
}

impl PmgrBus for KernelPmgrBus {
    fn read_u32(&self, pa: u64) -> Result<u32, HalError> {
        let (regs, off) = self.page_for(pa)?;
        regs.read(off).map_err(|_| HalError::Io)
    }

    fn write_u32(&self, pa: u64, val: u32) -> Result<(), HalError> {
        let (regs, off) = self.page_for(pa)?;
        regs.write(off, val).map_err(|_| HalError::Io)
    }
}

/// Windowed sub-page `Mmio` adapter that maps only the 16 KiB sub-range starting at `base_off`.
#[derive(Clone, Copy)]
struct OffsetMmio {
    regs: Regs,
    base_off: u32,
}

impl OffsetMmio {
    fn map_window(block_base_pa: u64, base_off: u32, len: u32) -> Result<Self, String> {
        let regs = Regs::map(block_base_pa + u64::from(base_off), len)
            .map_err(|e| format!("map {:#x}+{:#x}: {e}", block_base_pa, base_off))?;
        Ok(Self { regs, base_off })
    }
}

impl Mmio for OffsetMmio {
    fn r8(&self, off: u32) -> u8 {
        off.checked_sub(self.base_off).map_or(u8::MAX, |o| self.regs.r8(o))
    }
    fn r16(&self, off: u32) -> u16 {
        off.checked_sub(self.base_off).map_or(u16::MAX, |o| self.regs.r16(o))
    }
    fn r32(&self, off: u32) -> u32 {
        off.checked_sub(self.base_off).map_or(u32::MAX, |o| self.regs.r32(o))
    }
    fn r64(&self, off: u32) -> u64 {
        off.checked_sub(self.base_off).map_or(u64::MAX, |o| self.regs.r64(o))
    }
    fn w8(&self, off: u32, v: u8) {
        if let Some(o) = off.checked_sub(self.base_off) {
            self.regs.w8(o, v);
        }
    }
    fn w16(&self, off: u32, v: u16) {
        if let Some(o) = off.checked_sub(self.base_off) {
            self.regs.w16(o, v);
        }
    }
    fn w32(&self, off: u32, v: u32) {
        if let Some(o) = off.checked_sub(self.base_off) {
            self.regs.w32(o, v);
        }
    }
    fn w64(&self, off: u32, v: u64) {
        if let Some(o) = off.checked_sub(self.base_off) {
            self.regs.w64(o, v);
        }
    }
}

/// Multi-TRAD T8110 DART MMIO broadcaster: mirrors every control/TTBR/TCR/TLB write across all
/// `1..=3` TRAD sub-blocks (e.g. `dart-ave` has 2 TRADs) and ORs `TLB_CMD_BUSY` across every TRAD.
#[derive(Clone, Copy)]
struct MultiTradMmio {
    trads: [Option<Regs>; MAX_DART_TRADS],
    count: usize,
}

impl MultiTradMmio {
    fn from_adt(desc: &AdtMediaDart) -> Result<Self, String> {
        let count = usize::from(desc.trad_count).min(MAX_DART_TRADS);
        if count == 0 {
            return Err(String::from("DART has no TRAD regions"));
        }
        let mut trads = [None; MAX_DART_TRADS];
        for (i, slot) in trads.iter_mut().take(count).enumerate() {
            let reg = desc.trads[i].ok_or_else(|| format!("missing TRAD[{i}]"))?;
            let map_len = (reg.size.min(0x4000)).max(0x2000) as u32;
            let regs = Regs::map(reg.base, map_len)
                .map_err(|e| format!("map DART TRAD[{i}] {:#x}: {e}", reg.base))?;
            *slot = Some(regs);
        }
        // Apply per-instance ADT tunables (`dart-tunables-instance-0/1`) before probing DART.
        if let Some(r0) = trads[0] {
            for t in &desc.tunables_inst0[..usize::from(desc.tunables_inst0_len)] {
                if let Ok(cur) = r0.read(t.offset) {
                    let _ = r0.write(t.offset, (cur & !t.mask) | t.value);
                }
            }
        }
        if let Some(r1) = trads[1] {
            for t in &desc.tunables_inst1[..usize::from(desc.tunables_inst1_len)] {
                if let Ok(cur) = r1.read(t.offset) {
                    let _ = r1.write(t.offset, (cur & !t.mask) | t.value);
                }
            }
        }
        Ok(Self { trads, count })
    }
}

impl Mmio for MultiTradMmio {
    fn r8(&self, off: u32) -> u8 {
        self.trads[0].map_or(u8::MAX, |r| r.r8(off))
    }
    fn r16(&self, off: u32) -> u16 {
        self.trads[0].map_or(u16::MAX, |r| r.r16(off))
    }
    fn r32(&self, off: u32) -> u32 {
        if matches!(off, t8110::TLB_CMD | t8020::STREAM_COMMAND) {
            let mut acc = 0u32;
            for r in self.trads[..self.count].iter().flatten() {
                acc |= r.r32(off);
            }
            return acc;
        }
        self.trads[0].map_or(u32::MAX, |r| r.r32(off))
    }
    fn r64(&self, off: u32) -> u64 {
        self.trads[0].map_or(u64::MAX, |r| r.r64(off))
    }
    fn w8(&self, off: u32, v: u8) {
        for r in self.trads[..self.count].iter().flatten() {
            r.w8(off, v);
        }
    }
    fn w16(&self, off: u32, v: u16) {
        for r in self.trads[..self.count].iter().flatten() {
            r.w16(off, v);
        }
    }
    fn w32(&self, off: u32, v: u32) {
        for r in self.trads[..self.count].iter().flatten() {
            r.w32(off, v);
        }
    }
    fn w64(&self, off: u32, v: u64) {
        for r in self.trads[..self.count].iter().flatten() {
            r.w64(off, v);
        }
    }
}

/// Kernel `DartStreamMapper` backed by `apple_dart::Dart<MultiTradMmio, AppleDma, TimerClock>`.
struct KernelDart {
    dart: Dart<MultiTradMmio, AppleDma, TimerClock>,
}

impl KernelDart {
    fn open(desc: &AdtMediaDart, chip: u16) -> Result<Self, String> {
        let mmio = MultiTradMmio::from_adt(desc)?;
        let gen = match chip {
            0x8103 => DartGen::T8020,
            0x6000..=0x6002 => DartGen::T6000,
            _ => DartGen::T8110,
        };
        let dart = Dart::new(mmio, AppleDma, TimerClock, gen)
            .map_err(|e| format!("Dart::new(id={:#x}): {e:?}", desc.dart_id))?;
        Ok(Self { dart })
    }

    fn take_fault(&self) -> Option<apple_dart::DartFault> {
        let gen = self.dart.gen();
        let (status_reg, lo_reg, hi_reg) = gen.error_regs();
        let mmio = self.dart.mmio();
        for r in mmio.trads[..mmio.count].iter().flatten() {
            let st = r.r32(status_reg);
            let iova = u64::from(r.r32(lo_reg)) | (u64::from(r.r32(hi_reg)) << 32);
            if let Some(f) = apple_dart::dart::decode_fault(gen, st, iova) {
                r.w32(status_reg, st);
                return Some(f);
            }
        }
        None
    }

    fn disable_all(&mut self) -> Result<(), HalError> {
        // Detach aliases before releasing any root they might still reference.
        for aliases in [true, false] {
            for sid in 0..self.dart.num_sids() {
                let Some(mode) = self.dart.mode(sid) else { continue };
                if mode == apple_dart::StreamMode::Disabled
                    || matches!(mode, apple_dart::StreamMode::Remap { .. }) != aliases
                {
                    continue;
                }
                if let Err(e) = self.dart.disable(sid) {
                    vlog!("[video] DART SID {sid} disable failed: {e:?}, retaining DMA until reset");
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

impl Drop for KernelDart {
    fn drop(&mut self) {
        if !VideoDma::quarantined() && self.disable_all().is_err() {
            VideoDma::quarantine();
        }
    }
}

/// Roll back partially powered domains after the device and DART guards
/// have stopped. Never remove clocks from an engine with unconfirmed DMA.
struct VideoPowerGuard<'a> {
    pmgr: &'a KernelPmgrBus,
    scaler: &'a AdtScaler,
    ave: Option<&'a AdtAve>,
}

impl Drop for VideoPowerGuard<'_> {
    fn drop(&mut self) {
        if VideoDma::quarantined() {
            return;
        }
        if let Some(ave) = self.ave {
            if let Err(e) = power_down_ave(ave, self.pmgr, &TimerClock) {
                vlog!("[video] AVE power rollback: {e:?}");
            }
        }
        if let Err(e) = power_down_scaler(self.scaler, self.pmgr, &TimerClock) {
            vlog!("[video] SCALER0 power rollback: {e:?}");
        }
    }
}

/// If any setup step after firmware launch fails, halt it before the DART
/// guards detach the transfer buffers.
struct AveBootGuard {
    fabric: Regs,
    cpu: OffsetMmio,
    mbox: Regs,
}

impl Drop for AveBootGuard {
    fn drop(&mut self) {
        if shutdown_ave_firmware(&self.fabric, &self.cpu, &self.mbox, &TimerClock, 300_000_000).is_err() {
            vlog!("[video] AVE startup rollback could not halt firmware, retaining DMA until reset");
            VideoDma::quarantine();
        }
    }
}

impl DartStreamMapper for KernelDart {
    fn map_range(
        &mut self,
        sid: u8,
        iova: u64,
        pa: u64,
        len: usize,
        read: bool,
        write: bool,
    ) -> Result<(), HalError> {
        self.dart.map_iova(u16::from(sid), iova, pa, len as u64, IoProt { read, write })
    }

    fn unmap_range(&mut self, sid: u8, iova: u64, len: usize) -> Result<(), HalError> {
        self.dart.unmap_iova(u16::from(sid), iova, len as u64)
    }

    fn enable_stream(&mut self, sid: u8) -> Result<(), HalError> {
        self.dart.enable_translation(u16::from(sid))
    }

    fn set_bypass(&mut self, sid: u8) -> Result<(), HalError> {
        self.dart.set_bypass(u16::from(sid))
    }

    fn remap_stream(&mut self, src_sid: u8, dst_sid: u8) -> Result<(), HalError> {
        self.dart.remap_stream(u16::from(src_sid), u16::from(dst_sid))
    }
}

/// Maps a contiguous 16 KiB-aligned DMA span into DART as a sequence of buddy-friendly chunks
/// (so 20 MiB rings never require a single 32 MiB contiguous power-of-two allocation).
struct MappedDmaSpan {
    iova: u64,
    len: usize,
    chunks: Vec<AppleDmaBuf>,
}

impl MappedDmaSpan {
    fn alloc_and_map(
        dma: &mut VideoDma,
        dart: &mut KernelDart,
        sid: u8,
        alloc: &mut IovaAllocator,
        total_bytes: usize,
        chunk_bytes: usize,
        read: bool,
        write: bool,
    ) -> Result<Self, String> {
        let aligned_total = total_bytes.next_multiple_of(PAGE_16K as usize);
        let iova = alloc
            .alloc(aligned_total)
            .map_err(|e| format!("IOVA alloc {aligned_total:#x}: {e:?}"))?;
        let mut chunks = Vec::new();
        chunks.try_reserve(aligned_total.div_ceil(chunk_bytes))
            .map_err(|_| String::from("video DMA span bookkeeping unavailable"))?;
        let mut off = 0usize;
        while off < aligned_total {
            let need = (aligned_total - off).min(chunk_bytes).next_multiple_of(PAGE_16K as usize);
            let result = dma.alloc(need).and_then(|buf| {
                dart.map_range(sid, iova + off as u64, buf.bus(), need, read, write)?;
                Ok(buf)
            });
            match result {
                Ok(buf) => chunks.push(buf),
                Err(e) => {
                    // This path also runs after startup for the lazy RGBX staging span.
                    if e == HalError::Io || (off != 0 && dart.unmap_range(sid, iova, off).is_err()) {
                        vlog!("[video] DART rollback failed, retaining DMA until reset");
                        VideoDma::quarantine();
                    }
                    return Err(format!("DMA map sid={sid} iova={:#x}+{need:#x}: {e:?}", iova + off as u64));
                }
            }
            off += need;
        }
        Ok(Self { iova, len: aligned_total, chunks })
    }

    /// Maps the exact physical pages backing this span into a second DART (zero-copy handoff
    /// between `dart-scaler` and `dart-ave`) and returns the newly allocated contiguous IOVA.
    fn map_existing_into(
        &self,
        dart: &mut KernelDart,
        sid: u8,
        alloc: &mut IovaAllocator,
        read: bool,
        write: bool,
    ) -> Result<u64, String> {
        let iova = alloc
            .alloc(self.len)
            .map_err(|e| format!("IOVA alias alloc {:#x}: {e:?}", self.len))?;
        let mut off = 0usize;
        for c in &self.chunks {
            let take = (self.len - off).min(c.len());
            dart.map_range(sid, iova + off as u64, c.bus(), take, read, write)
                .map_err(|e| format!("DART alias map sid={sid} iova={:#x}+{take:#x}: {e:?}", iova + off as u64))?;
            off += take;
        }
        Ok(iova)
    }

    fn locate(&self, off: usize) -> Option<(&AppleDmaBuf, usize)> {
        let mut cur = off;
        for c in &self.chunks {
            if cur < c.len() {
                return Some((c, cur));
            }
            cur -= c.len();
        }
        None
    }
}

impl DmaMem for MappedDmaSpan {
    fn bus(&self) -> u64 {
        self.iova
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let mut done = 0usize;
        let mut cur = off;
        for c in &self.chunks {
            if done >= dst.len() {
                break;
            }
            if cur >= c.len() {
                cur -= c.len();
                continue;
            }
            let take = (dst.len() - done).min(c.len() - cur);
            c.read(cur, &mut dst[done..done + take]);
            done += take;
            cur = 0;
        }
    }
    fn write(&self, off: usize, src: &[u8]) {
        let mut done = 0usize;
        let mut cur = off;
        for c in &self.chunks {
            if done >= src.len() {
                break;
            }
            if cur >= c.len() {
                cur -= c.len();
                continue;
            }
            let take = (src.len() - done).min(c.len() - cur);
            c.write(cur, &src[done..done + take]);
            done += take;
            cur = 0;
        }
    }
    fn r32(&self, off: usize) -> u32 {
        if let Some((c, inner)) = self.locate(off) {
            if inner + 4 <= c.len() {
                return c.r32(inner);
            }
        }
        let mut b = [0u8; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&self, off: usize, v: u32) {
        if let Some((c, inner)) = self.locate(off) {
            if inner + 4 <= c.len() {
                c.w32(inner, v);
                return;
            }
        }
        self.write(off, &v.to_le_bytes());
    }
    fn r64(&self, off: usize) -> u64 {
        if let Some((c, inner)) = self.locate(off) {
            if (inner & 7) == 0 && inner + 8 <= c.len() {
                return c.r64(inner);
            }
        }
        let mut b = [0u8; 8];
        self.read(off, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, off: usize, v: u64) {
        if let Some((c, inner)) = self.locate(off) {
            if (inner & 7) == 0 && inner + 8 <= c.len() {
                c.w64(inner, v);
                return;
            }
        }
        self.write(off, &v.to_le_bytes());
    }
}

/// Fills a 640x360 BGRA8888 surface with the exact 8-color-bar test pattern used in our live
/// macOS `VTPixelTransferSession` reference run (`frame_idx = 0` -> `nv12_sum = 42616800`).
#[cfg(feature = "video-selftest")]
fn fill_bgra_bars(buf: &AppleDmaBuf, w: usize, h: usize, stride: usize, frame_idx: usize) {
    let mut row = [0u8; 640 * 4];
    for y in 0..h {
        if y == 0 {
            for x in 0..w {
                let bar = (((x + frame_idx * 16) * 8) / w) & 7;
                let r = if (bar & 1) != 0 { 220u8 } else { 24u8 };
                let g = if (bar & 2) != 0 { 220u8 } else { 24u8 };
                let b = if (bar & 4) != 0 { 220u8 } else { 24u8 };
                row[x * 4] = b;
                row[x * 4 + 1] = g;
                row[x * 4 + 2] = r;
                row[x * 4 + 3] = 255;
            }
        }
        buf.write(y * stride, &row[..w * 4]);
    }
}

/// Sums all Y (`w * h`) and UV (`w * h / 2`) bytes of an NV12 `AppleDmaBuf`.
#[cfg(feature = "video-selftest")]
fn checksum_nv12(buf: &AppleDmaBuf, w: usize, h: usize, y_stride: usize, uv_off: usize, uv_stride: usize) -> u64 {
    let mut row = [0u8; 640];
    let mut sum = 0u64;
    for y in 0..h {
        buf.read(y * y_stride, &mut row[..w]);
        for &b in &row[..w] {
            sum += u64::from(b);
        }
    }
    for y in 0..(h / 2) {
        buf.read(uv_off + y * uv_stride, &mut row[..w]);
        for &b in &row[..w] {
            sum += u64::from(b);
        }
    }
    sum
}

/// Gate V1: live bare-metal `SCALER0` (`IOSA` + `APIODMA 5.0`) 640x360 BGRA8888 -> NV12 proof.
/// Returns the hardware-converted NV12 `AppleDmaBuf` so Gate V2 (`AVE`) can encode it zero-copy.
#[cfg(feature = "video-selftest")]
fn run_scaler0_gate(desc: &AdtScaler, chip: u16, pmgr: &KernelPmgrBus) -> Result<AppleDmaBuf, String> {
    let dart_desc = desc.dart.ok_or("SCALER0 missing ADT DART")?;
    let core_reg = desc.regs[0].ok_or("SCALER0 missing reg[0] core")?;
    let piodma_reg = desc.regs[1].ok_or("SCALER0 missing reg[1] PIODMA")?;
    let fabric_reg = desc.regs[3].ok_or("SCALER0 missing reg[3] fabric")?;

    power_up_and_reset_scaler(desc, pmgr, &TimerClock)
        .map_err(|e| format!("SCALER0 PMGR/ARST power-up: {e:?}"))?;

    let outcome = (|| -> Result<AppleDmaBuf, String> {
        let core = Regs::map(core_reg.base, PAGE_16K as u32).map_err(|e| format!("map scaler core: {e}"))?;
        let piodma = Regs::map(piodma_reg.base, PAGE_16K as u32).map_err(|e| format!("map scaler piodma: {e}"))?;
        let fabric = Regs::map(fabric_reg.base, (PAGE_16K * 2) as u32).map_err(|e| format!("map scaler fabric: {e}"))?;

        let (iosa_ver, piodma_ver) = init_scaler_hw(&core, &piodma, &fabric, &TimerClock)
            .map_err(|e| format!("init_scaler_hw: {e:?}"))?;
        vlog!(
            "[video] V1 SCALER0 alive: IOSA={iosa_ver:#010x} APIODMA={piodma_ver:#010x} hw_ver={:#x}",
            desc.hardware_version
        );

        let mut dma = VideoDma::default();
        let mut dart = KernelDart::open(&dart_desc, chip)?;
        let (mut px_alloc, mut cmd_alloc) = init_scaler_dart(desc, &mut dart)
            .map_err(|e| format!("init_scaler_dart: {e:?}"))?;

        let (w, h) = (640u32, 360u32);
        let bgra_stride = w * 4;
        let bgra_bytes = (bgra_stride * h) as usize;
        let y_stride = w;
        let aligned_h = h.next_multiple_of(16);
        let uv_off = (y_stride * aligned_h) as usize;
        let nv12_bytes = uv_off + (y_stride * (aligned_h / 2)) as usize;

        let src_buf = dma.alloc(bgra_bytes).map_err(|e| format!("alloc bgra: {e:?}"))?;
        let dst_buf = dma.alloc(nv12_bytes).map_err(|e| format!("alloc nv12: {e:?}"))?;
        let cmd_buf = dma.alloc(PAGE_16K as usize).map_err(|e| format!("alloc cmd: {e:?}"))?;

        let src_iova = px_alloc.alloc(src_buf.len()).map_err(|e| format!("px_alloc src: {e:?}"))?;
        let dst_iova = px_alloc.alloc(dst_buf.len()).map_err(|e| format!("px_alloc dst: {e:?}"))?;
        let cmd_iova = cmd_alloc.alloc(cmd_buf.len()).map_err(|e| format!("cmd_alloc: {e:?}"))?;

        dart.map_range(0, src_iova, src_buf.bus(), src_buf.len(), true, false)
            .map_err(|e| format!("map bgra: {e:?}"))?;
        dart.map_range(0, dst_iova, dst_buf.bus(), dst_buf.len(), true, true)
            .map_err(|e| format!("map nv12: {e:?}"))?;
        dart.map_range(1, cmd_iova, cmd_buf.bus(), cmd_buf.len(), true, false)
            .map_err(|e| format!("map cmd: {e:?}"))?;

        fill_bgra_bars(&src_buf, w as usize, h as usize, bgra_stride as usize, 0);

        let job = ScalerJob {
            src: ScalerSurface {
                format: ScalerPixelFormat::Bgra8888,
                width: w,
                height: h,
                plane0_iova: src_iova,
                plane0_stride: bgra_stride,
                plane1_iova: 0,
                plane1_stride: 0,
                color_space: ColorSpace::Bt709,
                color_range: ColorRange::Full,
            },
            src_rect: ScalerRect { x: 0, y: 0, w, h },
            dst: ScalerSurface {
                format: ScalerPixelFormat::Nv12,
                width: w,
                height: h,
                plane0_iova: dst_iova,
                plane0_stride: y_stride,
                plane1_iova: dst_iova + uv_off as u64,
                plane1_stride: y_stride,
                color_space: ColorSpace::Bt709,
                color_range: ColorRange::Limited,
            },
            dst_rect: ScalerRect { x: 0, y: 0, w, h },
        };
        let cmd = build_bgra_to_nv12_cmdlist(&job).map_err(|e| format!("build cmdlist: {e:?}"))?;
        let nwords = cmd.write_to_dma(&cmd_buf).map_err(|e| format!("write cmdlist: {e:?}"))?;

        const FRAMES: u32 = 10;
        let mut min_ns = u64::MAX;
        let mut max_ns = 0u64;
        let mut sum_ns = 0u64;
        for seq in 1..=FRAMES {
            let t0 = timer::monotonic_ns();
            submit_piodma_frame(desc, &core, &piodma, cmd_iova, nwords, seq, &TimerClock, FRAME_TIMEOUT_NS)
                .map_err(|e| {
                    if e == ScalerError::Timeout {
                        VideoDma::quarantine();
                    }
                    format!("submit_piodma_frame #{seq}: {e:?} dart_fault={:?}", dart.take_fault())
                })?;
            let dt = timer::monotonic_ns().saturating_sub(t0);
            min_ns = min_ns.min(dt);
            max_ns = max_ns.max(dt);
            sum_ns += dt;
        }

        let fault = dart.take_fault();
        let nv12_sum = checksum_nv12(&dst_buf, w as usize, h as usize, y_stride as usize, uv_off, y_stride as usize);
        let mut y_head = [0u8; 8];
        let mut uv_head = [0u8; 8];
        dst_buf.read(0, &mut y_head);
        dst_buf.read(uv_off, &mut uv_head);

        vlog!(
            "[video] V1 SCALER0 PASS: {FRAMES}x 640x360 BGRA->NV12 min={}.{}us avg={}.{}us max={}.{}us nv12_sum={nv12_sum} (ref={EXPECTED_BARS_FRAME0_NV12_SUM}) y0={y_head:02x?} uv0={uv_head:02x?} dart_fault={fault:?}",
            min_ns / 1000, (min_ns % 1000) / 100,
            (sum_ns / u64::from(FRAMES)) / 1000, ((sum_ns / u64::from(FRAMES)) % 1000) / 100,
            max_ns / 1000, (max_ns % 1000) / 100,
        );

        idle_scaler_fabric(&fabric);
        dart.disable_all().map_err(|e| format!("SCALER0 DART disable: {e:?}"))?;

        if fault.is_some() {
            return Err(format!("dart-scaler fault: {fault:?}"));
        }
        if nv12_sum == 0 {
            return Err(String::from("SCALER0 produced all-zero NV12 output"));
        }
        Ok(dst_buf)
    })();

    if !VideoDma::quarantined() {
        let _ = power_down_scaler(desc, pmgr, &TimerClock);
    }
    outcome
}

/// Gate V3: live bare-metal `AVD v4` power/reset + `APIODMA 5.0` & Cortex-M3 IMEM probe.
#[cfg(feature = "video-selftest")]
fn run_avd_probe_gate(desc: &AdtAvd, pmgr: &KernelPmgrBus) -> Result<(), String> {
    let avd_reg = desc.regs[0].ok_or("AVD missing reg[0]")?;
    power_up_and_reset_avd(desc, pmgr, &TimerClock)
        .map_err(|e| format!("AVD PMGR/ARST power-up: {e:?}"))?;

    let outcome = (|| -> Result<(), String> {
        let fabric = Regs::map(avd_reg.base, PAGE_16K as u32).map_err(|e| format!("map AVD fabric: {e}"))?;
        let piodma = Regs::map(avd_reg.base + 0x0107_0000, PAGE_16K as u32)
            .map_err(|e| format!("map AVD piodma: {e}"))?;
        let imem = Regs::map(avd_reg.base + 0x0108_0000, PAGE_16K as u32)
            .map_err(|e| format!("map AVD m3 imem: {e}"))?;
        let m3ctl = Regs::map(avd_reg.base + 0x010a_8000, PAGE_16K as u32)
            .map_err(|e| format!("map AVD m3 ctl: {e}"))?;
        let wrap = Regs::map(avd_reg.base + 0x0140_0000, PAGE_16K as u32)
            .map_err(|e| format!("map AVD wrap: {e}"))?;

        fabric.w32(0x104, fabric.r32(0x104) | 1);
        fabric.w32(0x108, fabric.r32(0x108) | 1);
        wrap.w32(0x18, 1);
        wrap.w32(0x4c, 1);
        wrap.w32(0x14, 0);
        m3ctl.w32(0x08, 0xe);
        m3ctl.w32(0x98, 1);

        let piodma_ver = piodma.r32(0xb4);
        let m3_msp = imem.r32(0);
        let m3_reset = imem.r32(4);
        let m3_ctrl = m3ctl.r32(8);
        vlog!(
            "[video] V3 AVD v{} probe: APIODMA={piodma_ver:#010x} M3_ctrl={m3_ctrl:#x} IMEM[0..1]=({m3_msp:#010x}, {m3_reset:#010x})",
            desc.avd_version,
        );

        wrap.w32(0x14, 1);
        fabric.w32(0x104, fabric.r32(0x104) & !1);
        fabric.w32(0x108, fabric.r32(0x108) & !1);
        Ok(())
    })();

    let _ = power_down_avd(desc, pmgr, &TimerClock);
    outcome
}

const FORMAT_RGBX8888: u32 = 1;
const FORMAT_BGRA8888: u32 = 2;
const FORMAT_NV12: u32 = 3;
const EIO: i32 = 5;
const EAGAIN: i32 = 11;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const ETIMEDOUT: i32 = 110;
const EOPNOTSUPP: i32 = 95;

/// How long a call waits for the encoder while another holds it.
const ENTER_NS: u64 = 50_000_000;
/// The same for a submission, which may meet a session being stopped or reopened.
const SUBMIT_ENTER_NS: u64 = 1_000_000_000;
/// The same for a call whose picture is in flight: it outlasts any drain and shutdown.
const IN_FLIGHT_ENTER_NS: u64 = 5_000_000_000;
/// A finished picture nobody collected for this long belongs to a client that is gone.
const UNCLAIMED_NS: u64 = 5_000_000_000;
/// How long a stopping session waits for each engine's picture.
const DRAIN_NS: u64 = 100_000_000;
/// The interval of the two-slot pipeline's log line, while it encodes.
const OVERLAP_LOG_NS: u64 = 10_000_000_000;

pub(super) use makepad_os_apple_core::video_handoff::APPLE_VIDEO_HANDOFF_KEY;
use makepad_os_apple_core::apple_handoff::{AppleHandoff, APPLE_HANDOFF_BYTES, APPLE_HANDOFF_KEY};
use makepad_os_apple_core::video_handoff::{
    AppleVideoHandoff, AppleVideoHandoffV3, FrameSlots, TicketError, APPLE_VIDEO_FLAG_FRAME_BITRATE, APPLE_VIDEO_FLAG_HEVC,
    APPLE_VIDEO_FLAG_ZERO_COPY, APPLE_VIDEO_HANDOFF_V3_KEY, VIDEO_SLOTS,
};

#[derive(Clone, Copy, Debug)]
enum ActiveAveLayout {
    Avc(AveStartAvcLayout),
    Hevc(AveStartHevcLayout),
}

impl ActiveAveLayout {
    fn for_config(cfg: &AveSessionConfig) -> Self {
        match cfg.codec {
            AveCodec::H264 => Self::Avc(AveStartAvcLayout::for_resolution(cfg.width, cfg.height)),
            AveCodec::Hevc => Self::Hevc(AveStartHevcLayout::for_resolution(cfg.width, cfg.height)),
        }
    }

    fn internal_pool_bytes(&self) -> usize {
        match *self {
            Self::Avc(l) => l.internal_pool_bytes(),
            Self::Hevc(l) => l.internal_pool_bytes(),
        }
    }

    fn coded_data_slot_bytes(&self) -> u32 {
        match *self {
            Self::Avc(l) => l.coded_data_slot_bytes,
            Self::Hevc(l) => l.coded_data_slot_bytes,
        }
    }

    fn coded_hdr_slot_bytes(&self) -> u32 {
        match *self {
            Self::Avc(l) => l.coded_hdr_slot_bytes,
            Self::Hevc(l) => l.coded_hdr_slot_bytes,
        }
    }

    fn total_pool_bytes(&self) -> usize {
        match *self {
            Self::Avc(l) => l.total_pool_bytes(),
            Self::Hevc(l) => l.total_pool_bytes(),
        }
    }

    fn carve_from_pool(&self, pool_iova: u64, bs: [u64; 3], hdr: [u64; 3]) -> (AveStartAvcBuffers, usize) {
        match *self {
            Self::Avc(l) => AveStartAvcBuffers::carve_from_pool(&l, pool_iova, bs, hdr),
            Self::Hevc(l) => l.carve_from_pool(pool_iova, bs, hdr),
        }
    }
}

fn build_param_sets(cfg: &AveSessionConfig, out: &mut [u8; 256]) -> usize {
    let fps = (cfg.fps_num / cfg.fps_den.max(1)).max(1);
    match cfg.codec {
        AveCodec::H264 => write_ave_h264_sps_pps_annexb_for_fps(cfg.width, cfg.height, fps, cfg.cabac, out),
        AveCodec::Hevc => write_ave_hevc_vps_sps_pps_annexb(cfg.width, cfg.height, fps, true, out),
    }
}

static RESIDENT_VIDEO_CTX: ResidentMedia = ResidentMedia::new();
/// Covers apple-svc's claims of `RESIDENT_VIDEO_CTX`, which a frame waits out.
static SERVICE_HOLD: ServiceHold = ServiceHold::new();
/// Since when the resident encoder's rail votes serve no frame. Written under the claim.
static VIDEO_IDLE: VideoIdle = VideoIdle::new();
/// The published encoder's address while it owns a PMP link, else 0. Only a claim through
/// `RESIDENT_VIDEO_CTX` may dereference it.
static RESIDENT_PMP_CTX: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The last ticket given out. It outlives sessions, so a stopped one's tickets never come back.
static LAST_TICKET: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A picture between its submission and its access unit.
struct SlotJob {
    force_idr: bool,
    kbps: u32,
    /// When `SCALER0` started on it, and once it was given to `AVE`, when that was.
    started_ns: u64,
    encode_ns: u64,
    /// What `AVE` was asked for: the bitstream slot, the frame number and whether it is an IDR.
    output: usize,
    frame: u32,
    is_idr: bool,
    /// Rate control left it out once and it went again.
    again: bool,
}

/// Sums since the last `[video]` overlap line.
#[derive(Default)]
struct OverlapStats {
    since_ns: u64,
    frames: u32,
    /// Pictures whose scale ran beside another's encode.
    overlapped: u32,
    /// Pictures `AVE` started on as it answered for the one before.
    back_to_back: u32,
    scale_us: u64,
    encode_us: u64,
}

/// Unpublished AVE commands. Only submission transfers ownership to firmware.
struct PreparedAveFrame {
    slot: usize,
    is_idr: bool,
    proc_off: usize,
    proc_bytes: u32,
    complete_off: Option<usize>,
}

/// Persistent, zero-copy bare-metal Apple Silicon `SCALER0 + AVE` hardware H.265/H.264 encoder for
/// arbitrary resolutions up to 4K (`3840×2160`) with double-buffered NV12 for `SCALER0 || AVE` overlap.
pub struct AppleVideoPipeline {
    active: bool,
    pmgr: KernelPmgrBus,
    scaler_desc: Box<AdtScaler>,
    ave_desc: Box<AdtAve>,
    dma: VideoDma,

    scaler_core: Regs,
    scaler_piodma: Regs,
    scaler_fabric: Regs,
    scaler_dart: KernelDart,
    scaler_px_alloc: IovaAllocator,
    /// Two `APIODMA 5.0` command buffers paired 1:1 with the two NV12 spans for async overlap.
    scaler_cmd_bufs: [AppleDmaBuf; 2],
    scaler_cmd_iovas: [u64; 2],
    scaler_seq: u32,
    /// 4-entry DART cache for AGX linear scanout rings: `(phys_addr, map_bytes, scaler_iova)`.
    src_cache: [(u64, usize, u64); 4],
    src_cache_next: usize,
    /// Last compiled `SCALER0` `APIODMA 5.0` list key per NV12 buffer index.
    last_cmd_keys: [(u64, u32, u32, u32, u32); 2],
    last_cmd_words: [usize; 2],

    /// Double-buffered zero-copy NV12 intermediate surfaces (`SCALER0` writes `1-i` while `AVE` reads `i`).
    scaler_nv12_iovas: [u64; 2],
    ave_nv12_iovas: [u64; 2],
    nv12_stride: u32,
    nv12_uv_off: u64,

    ave_dart: KernelDart,
    ave_fabric: Regs,
    ave_cpu: OffsetMmio,
    ave_mbox: Regs,
    ave_ring: MappedDmaSpan,
    #[cfg(feature = "video-selftest")]
    ave_pool: MappedDmaSpan,
    ave_bs: [MappedDmaSpan; 3],
    ave_hdr: [AppleDmaBuf; 3],
    ave_hdr_iovas: [u64; 3],
    /// 3 × `256 KiB` (`256 × 1 KiB`) HEVC native Annex-B slice-header DMA slots (`Process_HEVC +0x0d88`).
    ave_slice_hdr: [AppleDmaBuf; 3],
    ave_slice_hdr_iovas: [u64; 3],
    #[cfg(feature = "video-selftest")]
    ave_fw_log: AppleDmaBuf,
    #[cfg(feature = "video-selftest")]
    start_bufs: AveStartAvcBuffers,
    ipc: AveIpcEngine,
    layout: ActiveAveLayout,
    cfg: AveSessionConfig,
    param_sets: [u8; 256],
    param_sets_len: usize,
    cmd_base: usize,
    /// Cached RAM in which each `Process_HEVC` is assembled before one ring write.
    proc_staging: RefCell<Box<[u8]>>,
    frame_num: u32,
    hevc_order: HevcPictureOrder,
    healthy: bool,
    rgbx_staging: Option<(MappedDmaSpan, u64)>,
    /// The pictures of [`Self::submit_scale`] in flight. While there is one, no other call encodes.
    slots: FrameSlots<SlotJob>,
    /// A picture was encoded and never delivered: the next one starts a new chain.
    owes_idr: bool,
    overlap: OverlapStats,
}

impl AppleVideoPipeline {
    /// Powers up `SCALER0` and `AVE`, boots `AVE` firmware, allocates exact `§9.14`/`§9.15`
    /// resolution-scaled working pools, and opens a persistent H.264 session ready for zero-copy encoding.
    #[allow(dead_code)]
    pub fn open(
        chip: u16,
        graph: &AdtMediaGraph,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Box<Self>, String> {
        let cfg = AveSessionConfig::desklink_h264(width, height, fps, bitrate_kbps);
        Self::open_with_config(chip, graph, cfg)
    }

    /// Opens a persistent `SCALER0 + AVE` pipeline using an explicit [`AveSessionConfig`].
    pub fn open_with_config(
        chip: u16,
        graph: &AdtMediaGraph,
        cfg: AveSessionConfig,
    ) -> Result<Box<Self>, String> {
        Self::open_with_config_and_pool(chip, graph, cfg, 0)
    }

    /// Powers up `SCALER0` and `AVE`, boots `AVE` firmware, allocates exact `§9.14`–`§9.16`
    /// resolution-scaled working pools (optionally reserving at least `min_pool_bytes` so
    /// `reopen_session` can switch between H.265 and H.264 at 4K), and opens a persistent
    /// zero-copy session ready for DeskLink encoding.
    pub fn open_with_config_and_pool(
        chip: u16,
        graph: &AdtMediaGraph,
        cfg: AveSessionConfig,
        min_pool_bytes: usize,
    ) -> Result<Box<Self>, String> {
        let scaler_desc = graph.scalers[0].as_ref().ok_or("missing SCALER0 in ADT")?;
        let ave_src = graph.ave.as_ref().ok_or("missing AVE in ADT")?;
        Self::open_engines(chip, scaler_desc, ave_src, cfg, min_pool_bytes)
    }

    /// Opens the engines described by the boot ADT's `scaler_desc` and `ave_src` (whose
    /// firmware segments still name iBoot's pristine carveouts). The pipeline and what it keeps of
    /// the ADT are boxed: a size change reopens the session on its caller's 64 KiB kernel stack.
    fn open_engines(
        chip: u16,
        scaler_desc: &AdtScaler,
        ave_src: &AdtAve,
        cfg: AveSessionConfig,
        min_pool_bytes: usize,
    ) -> Result<Box<Self>, String> {
        if VideoDma::quarantined() {
            return Err(String::from("video DMA quarantined until reset"));
        }
        let scaler_dart_desc = scaler_desc.dart.as_ref().ok_or("SCALER0 missing ADT DART")?;
        let scaler_core_reg = scaler_desc.regs[0].ok_or("SCALER0 missing reg[0]")?;
        let scaler_piodma_reg = scaler_desc.regs[1].ok_or("SCALER0 missing reg[1]")?;
        let scaler_fabric_reg = scaler_desc.regs[3].ok_or("SCALER0 missing reg[3]")?;

        let ave_dart_desc = ave_src.dart.as_ref().ok_or("AVE missing ADT DART")?;
        let ave_core_reg = ave_src.regs[0].ok_or("AVE missing reg[0]")?;
        let ave_cpu_reg = ave_src.regs[1].ok_or("AVE missing reg[1]")?;
        let ave_mbox_reg = ave_src.asc_mailbox.or(ave_src.regs[2]).ok_or("AVE missing reg[2]")?;
        let ave_fabric_reg = ave_src.regs[4].ok_or("AVE missing reg[4]")?;

        cfg.validate().map_err(|e| format!("invalid AVE config: {e:?}"))?;
        let layout = ActiveAveLayout::for_config(&cfg);
        let pool_alloc_bytes = layout.internal_pool_bytes().max(min_pool_bytes);
        let mut proc_staging = Vec::new();
        proc_staging.try_reserve_exact(AVE_CMD_PROCESS_HEVC_ZERO_BYTES)
            .map_err(|_| String::from("Process_HEVC staging unavailable"))?;
        proc_staging.resize(AVE_CMD_PROCESS_HEVC_ZERO_BYTES, 0u8);
        let proc_staging = proc_staging.into_boxed_slice();
        // The pipeline's own memory comes before the power: running engines always get their owner.
        let no_memory = || String::from("no memory for the video pipeline");
        let pipeline = mm_heap::try_room::<Self>().ok_or_else(no_memory)?;
        let owned_scaler_desc = Box::write(mm_heap::try_room().ok_or_else(no_memory)?, *scaler_desc);
        let mut ave_desc = Box::write(mm_heap::try_room().ok_or_else(no_memory)?, *ave_src);

        let pmgr = KernelPmgrBus::new();
        let mut dma = VideoDma::default();
        let mut power = VideoPowerGuard { pmgr: &pmgr, scaler: scaler_desc, ave: None };

        // 1. Power up & initialize `SCALER0` (`IOSA` + `APIODMA 5.0` + `dart-scaler`).
        power_up_and_reset_scaler(scaler_desc, &pmgr, &TimerClock)
            .map_err(|e| format!("SCALER0 power-up: {e:?}"))?;
        let scaler_core = Regs::map(scaler_core_reg.base, PAGE_16K as u32)
            .map_err(|e| format!("map scaler core: {e}"))?;
        let scaler_piodma = Regs::map(scaler_piodma_reg.base, PAGE_16K as u32)
            .map_err(|e| format!("map scaler piodma: {e}"))?;
        let scaler_fabric = Regs::map(scaler_fabric_reg.base, (PAGE_16K * 2) as u32)
            .map_err(|e| format!("map scaler fabric: {e}"))?;
        let _ = init_scaler_hw(&scaler_core, &scaler_piodma, &scaler_fabric, &TimerClock)
            .map_err(|e| format!("init_scaler_hw: {e:?}"))?;
        let mut scaler_dart = KernelDart::open(scaler_dart_desc, chip)?;
        let (mut scaler_px_alloc, mut scaler_cmd_alloc) = init_scaler_dart(scaler_desc, &mut scaler_dart)
            .map_err(|e| format!("init_scaler_dart: {e:?}"))?;

        let scaler_cmd0 = dma.alloc(PAGE_16K as usize).map_err(|e| format!("alloc scaler cmd0: {e:?}"))?;
        let scaler_cmd1 = dma.alloc(PAGE_16K as usize).map_err(|e| format!("alloc scaler cmd1: {e:?}"))?;
        let scaler_cmd0_iova = scaler_cmd_alloc.alloc(scaler_cmd0.len()).map_err(|e| format!("cmd_alloc0: {e:?}"))?;
        let scaler_cmd1_iova = scaler_cmd_alloc.alloc(scaler_cmd1.len()).map_err(|e| format!("cmd_alloc1: {e:?}"))?;
        scaler_dart
            .map_range(1, scaler_cmd0_iova, scaler_cmd0.bus(), scaler_cmd0.len(), true, false)
            .map_err(|e| format!("map scaler cmd0: {e:?}"))?;
        scaler_dart
            .map_range(1, scaler_cmd1_iova, scaler_cmd1.bus(), scaler_cmd1.len(), true, false)
            .map_err(|e| format!("map scaler cmd1: {e:?}"))?;

        // Two zero-copy NV12 intermediate surfaces (`2 MiB` buddy chunks) so `SCALER0` and `AVE`
        // can execute in parallel on adjacent frames (`§9.15.3`). Aligned to 64 B stride & 16 px height
        // so both H.265 and H.264 share the exact same NV12 layout across `reopen_session`.
        let nv12_stride = cfg.width.next_multiple_of(64);
        let nv12_h = cfg.height.next_multiple_of(16);
        let nv12_uv_off = u64::from(nv12_stride) * u64::from(nv12_h);
        let nv12_bytes = (nv12_uv_off as usize) + (nv12_stride as usize) * ((nv12_h / 2) as usize);
        let nv12_span0 = MappedDmaSpan::alloc_and_map(
            &mut dma,
            &mut scaler_dart,
            0,
            &mut scaler_px_alloc,
            nv12_bytes,
            2 * 1024 * 1024,
            true,
            true,
        )?;
        let _ = scaler_px_alloc.alloc(PAGE_16K as usize);
        let nv12_span1 = MappedDmaSpan::alloc_and_map(
            &mut dma,
            &mut scaler_dart,
            0,
            &mut scaler_px_alloc,
            nv12_bytes,
            2 * 1024 * 1024,
            true,
            true,
        )?;
        let scaler_nv12_iovas = [nv12_span0.iova, nv12_span1.iova];
        scaler_dart.dart.invalidate_all().map_err(|e| format!("SCALER0 DART flush: {e:?}"))?;

        // 2. Clone iBoot's writable `AVE` `__DATA` segment into fresh DMA frames and power up `AVE`.
        if ave_desc.preloaded_fw {
            for i in 0..usize::from(ave_desc.fw_segment_count) {
                let seg = ave_desc.fw_segments[i];
                if seg.size == 0 || seg.phys == 0 || (seg.flags & apple_ave::regs::FW_SEG_FLAG_TEXT_RO) != 0 {
                    continue;
                }
                let size = (seg.size as usize).next_multiple_of(PAGE_16K as usize);
                let src_va = map_ram(seg.phys, size as u64)
                    .ok_or_else(|| format!("map AVE __DATA {:#x}+{size:#x}", seg.phys))?;
                let copy = dma.alloc(size).map_err(|e| format!("alloc AVE __DATA copy: {e:?}"))?;
                // SAFETY: mapped iBoot preloaded `__DATA` carveout.
                let src_bytes = unsafe { core::slice::from_raw_parts(src_va as *const u8, size) };
                copy.write(0, src_bytes);
                ave_desc.fw_segments[i].phys = copy.bus();
            }
        }
        power.ave = Some(ave_src);
        power_up_ave(&ave_desc, &pmgr, &TimerClock).map_err(|e| format!("AVE PMGR power-up: {e:?}"))?;

        let mut ave_dart = KernelDart::open(ave_dart_desc, chip)?;
        let mut ave_alloc = init_ave_dart(&ave_desc, &mut ave_dart)
            .map_err(|e| format!("init_ave_dart: {e:?}"))?;
        let _ = ave_alloc.alloc(PAGE_16K as usize);

        let ave_ring = MappedDmaSpan::alloc_and_map(
            &mut dma,
            &mut ave_dart,
            0,
            &mut ave_alloc,
            AVE_RING_HEAP_BYTES as usize,
            2 * 1024 * 1024,
            true,
            true,
        )?;
        let _ = ave_alloc.alloc(PAGE_16K as usize);
        let ave_fw_heap = MappedDmaSpan::alloc_and_map(
            &mut dma,
            &mut ave_dart,
            0,
            &mut ave_alloc,
            AVE_FW_HEAP_DEFAULT_BYTES as usize,
            256 * 1024,
            true,
            true,
        )?;
        let _ = ave_alloc.alloc(PAGE_16K as usize);
        let ave_pool = MappedDmaSpan::alloc_and_map(
            &mut dma,
            &mut ave_dart,
            0,
            &mut ave_alloc,
            pool_alloc_bytes,
            2 * 1024 * 1024,
            true,
            true,
        )?;
        let _ = ave_alloc.alloc(PAGE_16K as usize);

        // 3 pre-registered bitstream output slots (sized to cover both HEVC & H.264) & 3 `pCodedHeader` slots.
        let bs_slot_bytes = layout
            .coded_data_slot_bytes()
            .max(AveStartAvcLayout::for_resolution(cfg.width, cfg.height).coded_data_slot_bytes)
            as usize;
        let bs0 = MappedDmaSpan::alloc_and_map(&mut dma, &mut ave_dart, 0, &mut ave_alloc, bs_slot_bytes, 2 * 1024 * 1024, true, true)?;
        let bs1 = MappedDmaSpan::alloc_and_map(&mut dma, &mut ave_dart, 0, &mut ave_alloc, bs_slot_bytes, 2 * 1024 * 1024, true, true)?;
        let bs2 = MappedDmaSpan::alloc_and_map(&mut dma, &mut ave_dart, 0, &mut ave_alloc, bs_slot_bytes, 2 * 1024 * 1024, true, true)?;
        let hdr_alloc = (layout.coded_hdr_slot_bytes() as usize).next_multiple_of(PAGE_16K as usize);
        let hdr0 = dma.alloc(hdr_alloc).map_err(|e| format!("alloc hdr0: {e:?}"))?;
        let hdr1 = dma.alloc(hdr_alloc).map_err(|e| format!("alloc hdr1: {e:?}"))?;
        let hdr2 = dma.alloc(hdr_alloc).map_err(|e| format!("alloc hdr2: {e:?}"))?;
        let hdr0_iova = ave_alloc.alloc(hdr0.len()).map_err(|e| format!("iova hdr0: {e:?}"))?;
        let hdr1_iova = ave_alloc.alloc(hdr1.len()).map_err(|e| format!("iova hdr1: {e:?}"))?;
        let hdr2_iova = ave_alloc.alloc(hdr2.len()).map_err(|e| format!("iova hdr2: {e:?}"))?;
        ave_dart.map_range(0, hdr0_iova, hdr0.bus(), hdr0.len(), true, true).map_err(|e| format!("map hdr0: {e:?}"))?;
        ave_dart.map_range(0, hdr1_iova, hdr1.bus(), hdr1.len(), true, true).map_err(|e| format!("map hdr1: {e:?}"))?;
        ave_dart.map_range(0, hdr2_iova, hdr2.bus(), hdr2.len(), true, true).map_err(|e| format!("map hdr2: {e:?}"))?;

        // 3 × `256 KiB` (`256 × 1 KiB`) HEVC slice-header output buffers (`Process_HEVC +0x0d88`, `§9.16.4`).
        let sh0 = dma.alloc(AVE_HEVC_SLICE_HDR_BUF_BYTES).map_err(|e| format!("alloc sh0: {e:?}"))?;
        let sh1 = dma.alloc(AVE_HEVC_SLICE_HDR_BUF_BYTES).map_err(|e| format!("alloc sh1: {e:?}"))?;
        let sh2 = dma.alloc(AVE_HEVC_SLICE_HDR_BUF_BYTES).map_err(|e| format!("alloc sh2: {e:?}"))?;
        let sh0_iova = ave_alloc.alloc(sh0.len()).map_err(|e| format!("iova sh0: {e:?}"))?;
        let sh1_iova = ave_alloc.alloc(sh1.len()).map_err(|e| format!("iova sh1: {e:?}"))?;
        let sh2_iova = ave_alloc.alloc(sh2.len()).map_err(|e| format!("iova sh2: {e:?}"))?;
        ave_dart.map_range(0, sh0_iova, sh0.bus(), sh0.len(), true, true).map_err(|e| format!("map sh0: {e:?}"))?;
        ave_dart.map_range(0, sh1_iova, sh1.bus(), sh1.len(), true, true).map_err(|e| format!("map sh1: {e:?}"))?;
        ave_dart.map_range(0, sh2_iova, sh2.bus(), sh2.len(), true, true).map_err(|e| format!("map sh2: {e:?}"))?;

        // Alias both NV12 spans RO into `dart-ave` (zero CPU pixel copies!).
        let _ = ave_alloc.alloc(PAGE_16K as usize);
        let ave_nv12_0 = nv12_span0.map_existing_into(&mut ave_dart, 0, &mut ave_alloc, true, false)?;
        let _ = ave_alloc.alloc(PAGE_16K as usize);
        let ave_nv12_1 = nv12_span1.map_existing_into(&mut ave_dart, 0, &mut ave_alloc, true, false)?;

        // Stage-1 FwLog + 52-byte config struct.
        let _ = ave_alloc.alloc(PAGE_16K as usize);
        let ave_fw_log = dma.alloc(0x2_8000).map_err(|e| format!("alloc fw_log: {e:?}"))?;
        let fw_log_iova = ave_alloc.alloc(ave_fw_log.len()).map_err(|e| format!("iova fw_log: {e:?}"))?;
        ave_dart.map_range(0, fw_log_iova, ave_fw_log.bus(), ave_fw_log.len(), true, true)
            .map_err(|e| format!("map fw_log: {e:?}"))?;
        const STAGE1_CFG_OFF: usize = 0x2_4000;
        let stage1_cfg = AveStage1Config::for_chip(chip, 0);
        init_ave_stage1_config(&stage1_cfg, &ave_fw_log, fw_log_iova, &ave_fw_log, STAGE1_CFG_OFF)
            .map_err(|e| format!("init_ave_stage1_config: {e:?}"))?;
        ave_dart.dart.invalidate_all().map_err(|e| format!("AVE DART flush: {e:?}"))?;

        let ave_fabric = Regs::map(ave_fabric_reg.base, (PAGE_16K * 2) as u32)
            .map_err(|e| format!("map AVE fabric: {e}"))?;
        let qos_page = Regs::map(ave_core_reg.base + 0x000d_c000, PAGE_16K as u32)
            .map_err(|e| format!("map AVE core qos: {e}"))?;
        let ave_cpu = OffsetMmio::map_window(ave_cpu_reg.base, 0x0060_0000, PAGE_16K as u32)?;
        let ave_mbox = Regs::map(ave_mbox_reg.base, PAGE_16K as u32)
            .map_err(|e| format!("map AVE mbox: {e}"))?;
        init_ave_core_qos(&qos_page);

        let boot = AveBootGuard { fabric: ave_fabric, cpu: ave_cpu, mbox: ave_mbox };
        let mut diag = AveBootDiag::default();
        let reply = boot_ave_firmware_diag(
            &ave_fabric,
            &ave_cpu,
            &ave_mbox,
            &ave_ring,
            ave_ring.iova,
            Some(fw_log_iova + STAGE1_CFG_OFF as u64),
            ave_fw_heap.iova,
            AVE_FW_HEAP_DEFAULT_BYTES,
            AVE_CHIP_ID_T8132,
            &TimerClock,
            FW_BOOT_TIMEOUT_NS,
            &mut diag,
        )
        .map_err(|e| format!("AVE boot failed at stage {}: {e:?} dart_fault={:?}", diag.reached_stage, ave_dart.take_fault()))?;

        let mut ipc = AveIpcEngine::from_boot(&ave_ring, &reply)
            .map_err(|e| format!("AveIpcEngine::from_boot: {e:?}"))?;
        let cmd_base = ipc.safe_cmd_base_off();

        // Config(1) -> Open(3) -> Start_HEVC(6) / Start_AVC(6) (`§9.14`–`§9.16`).
        write_ave_config_cmd(&ave_ring, 0x0140, timer::monotonic_ns() / 42, AVE_MCC_DSID_T8132)
            .map_err(|e| format!("write Config(1): {e:?}"))?;
        let (_, st_cfg) = ipc
            .submit_and_wait(&ave_ring, &ave_mbox, 0x0140, AVE_CMD_CONFIG_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("Config(1): {e:?}"))?;
        if st_cfg != 0 {
            return Err(format!("Config(1) status={st_cfg}"));
        }
        let open_off = cmd_base;
        let start_off = cmd_base + 0x1000;
        write_ave_cmd_header(&ave_ring, open_off, AVE_CMD_OPEN, u32::from(AVE_CMD_OPEN), 500, 0x0a, cfg.codec, 0x36)
            .map_err(|e| format!("write Open(3): {e:?}"))?;
        let (_, st_open) = ipc
            .submit_and_wait(&ave_ring, &ave_mbox, open_off, AVE_CMD_HEADER_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("Open(3): {e:?}"))?;
        if st_open != 0 {
            return Err(format!("Open(3) status={st_open}"));
        }

        let (start_bufs, _) = layout.carve_from_pool(
            ave_pool.iova,
            [bs0.iova, bs1.iova, bs2.iova],
            [hdr0_iova, hdr1_iova, hdr2_iova],
        );
        let start_bytes = match cfg.codec {
            AveCodec::H264 => {
                write_ave_start_avc(&ave_ring, start_off, &cfg, &start_bufs, 500, 0x0a)
                    .map_err(|e| format!("write Start_AVC(6): {e:?}"))?;
                AVE_CMD_START_AVC_BYTES
            }
            AveCodec::Hevc => {
                write_ave_start_hevc(&ave_ring, start_off, &cfg, &start_bufs, 500, 0x0a)
                    .map_err(|e| format!("write Start_HEVC(6): {e:?}"))?;
                AVE_CMD_START_HEVC_BYTES
            }
        };
        let (_, st_start) = ipc
            .submit_and_wait(&ave_ring, &ave_mbox, start_off, start_bytes, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("Start(6) {:?}: {e:?} dart_fault={:?}", cfg.codec, ave_dart.take_fault()))?;
        if st_start != 0 {
            return Err(format!("Start(6) {:?} status={st_start}", cfg.codec));
        }

        let mut param_sets = [0u8; 256];
        let param_sets_len = build_param_sets(&cfg, &mut param_sets);

        // The pipeline now owns shutdown of both firmware and power domains.
        core::mem::forget(boot);
        core::mem::forget(power);
        Ok(Box::write(pipeline, Self {
            active: true,
            pmgr,
            scaler_desc: owned_scaler_desc,
            ave_desc,
            dma,
            scaler_core,
            scaler_piodma,
            scaler_fabric,
            scaler_dart,
            scaler_px_alloc,
            scaler_cmd_bufs: [scaler_cmd0, scaler_cmd1],
            scaler_cmd_iovas: [scaler_cmd0_iova, scaler_cmd1_iova],
            scaler_seq: 0,
            src_cache: [(0, 0, 0); 4],
            src_cache_next: 0,
            last_cmd_keys: [(0, 0, 0, 0, 0); 2],
            last_cmd_words: [0; 2],
            scaler_nv12_iovas,
            ave_nv12_iovas: [ave_nv12_0, ave_nv12_1],
            nv12_stride,
            nv12_uv_off,
            ave_dart,
            ave_fabric,
            ave_cpu,
            ave_mbox,
            ave_ring,
            #[cfg(feature = "video-selftest")]
            ave_pool,
            ave_bs: [bs0, bs1, bs2],
            ave_hdr: [hdr0, hdr1, hdr2],
            ave_hdr_iovas: [hdr0_iova, hdr1_iova, hdr2_iova],
            ave_slice_hdr: [sh0, sh1, sh2],
            ave_slice_hdr_iovas: [sh0_iova, sh1_iova, sh2_iova],
            #[cfg(feature = "video-selftest")]
            ave_fw_log,
            #[cfg(feature = "video-selftest")]
            start_bufs,
            ipc,
            layout,
            cfg,
            param_sets,
            param_sets_len,
            cmd_base,
            proc_staging: RefCell::new(proc_staging),
            frame_num: 0,
            hevc_order: HevcPictureOrder::default(),
            healthy: true,
            rgbx_staging: None,
            slots: FrameSlots::new(),
            owes_idr: false,
            overlap: OverlapStats::default(),
        }))
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy && !VideoDma::quarantined()
    }

    pub fn param_sets(&self) -> &[u8] {
        &self.param_sets[..self.param_sets_len]
    }

    pub fn sps_pps(&self) -> &[u8] {
        self.param_sets()
    }

    /// Include early firmware assertions before the command history on self-test failure.
    #[cfg(feature = "video-selftest")]
    pub fn dump_fw_diag(&self, tag: &str) {
        let cpu_st = self.ave_cpu.r32(apple_ave::protocol::AVE_CPU_STATUS);
        let mbox_st = self.ave_mbox.r32(apple_ave::protocol::AVE_MBOX_STATUS);
        let w0 = self.ave_fw_log.r32(0x00);
        let w1 = self.ave_fw_log.r32(0x04);
        let mut raw = alloc::vec![0u8; 0x2000];
        let mut text = String::new();
        // Live `t8132` firmware writes `"IOP0: FW: ..."` ASCII starting right at `ave_fw_log + 0x0000`.
        let scan_end = self.ave_fw_log.len().min(0x2_0200);
        let mut pos = 0usize;
        while pos < scan_end {
            let n = (scan_end - pos).min(raw.len());
            self.ave_fw_log.read(pos, &mut raw[..n]);
            for &b in &raw[..n] {
                if (0x20..=0x7e).contains(&b) {
                    text.push(b as char);
                } else if (b == b'\n' || b == 0) && !text.is_empty() && !text.ends_with('|') {
                    text.push('|');
                }
            }
            pos += n;
        }
        let trimmed = text.trim_end_matches('|');
        let tx = &self.ipc.tx;
        let rx = &self.ipc.rx;
        let hdr_st = self.ave_hdr[(self.frame_num % 3) as usize].r32(0x118);
        vlog!("[video] AVE DIAG ({tag}): cpu={cpu_st:#x} mbox={mbox_st:#x} tx={tx:?} rx={rx:?} slices={hdr_st} log=({w0:#x},{w1:#x})");
        for line in trimmed.split('|').filter(|s| !s.is_empty()).take(38) {
            vlog!("[video] AVE FW {}", &line[..line.len().min(300)]);
        }
    }

    /// Updates per-frame hardware ME/RDO tier (`Process_AVC +0x1680` / `Process_HEVC +0x6150`)
    /// without restarting `AVE`.
    #[cfg(feature = "video-selftest")]
    pub fn set_throughput_mode(&mut self, mode: AveThroughputMode) {
        self.cfg.throughput_mode = mode;
    }

    /// Reopens the `AVE` session on the same running firmware instance (`Stop -> Close ->
    /// Open -> Start_HEVC/Start_AVC`), supporting both tuning and H.265 <-> H.264 switches
    /// at the same resolution (when the pre-allocated working pool covers the target codec).
    #[cfg(feature = "video-selftest")]
    pub fn reopen_session(&mut self, new_cfg: AveSessionConfig) -> Result<(), String> {
        if new_cfg.width != self.cfg.width || new_cfg.height != self.cfg.height {
            return Err(String::from("reopen_session requires matching dimensions"));
        }
        new_cfg.validate().map_err(|e| format!("invalid AVE config: {e:?}"))?;
        let new_layout = ActiveAveLayout::for_config(&new_cfg);
        if new_layout.internal_pool_bytes() > self.ave_pool.len() {
            return Err(format!(
                "reopen_session pool {:#x} exceeds allocated {:#x}",
                new_layout.internal_pool_bytes(),
                self.ave_pool.len(),
            ));
        }
        let stop_off = self.cmd_base + 0x5_2000;
        let close_off = self.cmd_base + 0x5_3000;
        let open_off = self.cmd_base;
        let start_off = self.cmd_base + 0x1000;

        write_ave_cmd_header(&self.ave_ring, stop_off, AVE_CMD_STOP, u32::from(AVE_CMD_STOP), 500, 0x0a, self.cfg.codec, 0x36)
            .map_err(|e| format!("write Stop(7): {e:?}"))?;
        let (_, st_stop) = self.ipc
            .submit_and_wait(&self.ave_ring, &self.ave_mbox, stop_off, AVE_CMD_HEADER_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("reopen Stop(7): {e:?}"))?;
        write_ave_cmd_header(&self.ave_ring, close_off, AVE_CMD_CLOSE, u32::from(AVE_CMD_CLOSE), 500, 0x0a, self.cfg.codec, 0x36)
            .map_err(|e| format!("write Close(4): {e:?}"))?;
        let (_, st_close) = self.ipc
            .submit_and_wait(&self.ave_ring, &self.ave_mbox, close_off, AVE_CMD_HEADER_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("reopen Close(4): {e:?}"))?;
        if st_stop != 0 || st_close != 0 {
            return Err(format!("reopen Stop={st_stop} Close={st_close}"));
        }

        write_ave_cmd_header(&self.ave_ring, open_off, AVE_CMD_OPEN, u32::from(AVE_CMD_OPEN), 500, 0x0a, new_cfg.codec, 0x36)
            .map_err(|e| format!("write Open(3): {e:?}"))?;
        let (_, st_open) = self.ipc
            .submit_and_wait(&self.ave_ring, &self.ave_mbox, open_off, AVE_CMD_HEADER_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("reopen Open(3): {e:?}"))?;
        if st_open != 0 {
            return Err(format!("reopen Open(3) status={st_open}"));
        }

        let (new_bufs, _) = new_layout.carve_from_pool(
            self.ave_pool.iova,
            [self.ave_bs[0].iova, self.ave_bs[1].iova, self.ave_bs[2].iova],
            self.ave_hdr_iovas,
        );
        let start_bytes = match new_cfg.codec {
            AveCodec::H264 => {
                write_ave_start_avc(&self.ave_ring, start_off, &new_cfg, &new_bufs, 500, 0x0a)
                    .map_err(|e| format!("write Start_AVC(6): {e:?}"))?;
                AVE_CMD_START_AVC_BYTES
            }
            AveCodec::Hevc => {
                write_ave_start_hevc(&self.ave_ring, start_off, &new_cfg, &new_bufs, 500, 0x0a)
                    .map_err(|e| format!("write Start_HEVC(6): {e:?}"))?;
                AVE_CMD_START_HEVC_BYTES
            }
        };
        let (_, st_start) = self.ipc
            .submit_and_wait(&self.ave_ring, &self.ave_mbox, start_off, start_bytes, &TimerClock, FW_BOOT_TIMEOUT_NS)
            .map_err(|e| format!("reopen Start(6) {:?}: {e:?} dart_fault={:?}", new_cfg.codec, self.ave_dart.take_fault()))?;
        if st_start != 0 {
            return Err(format!("reopen Start(6) {:?} status={st_start}", new_cfg.codec));
        }

        self.layout = new_layout;
        self.start_bufs = new_bufs;
        self.cfg = new_cfg;
        self.param_sets_len = build_param_sets(&new_cfg, &mut self.param_sets);
        self.frame_num = 0;
        self.healthy = true;
        Ok(())
    }

    /// Maps (or retrieves from the 4-slot DART cache) a physically contiguous scanout surface.
    fn map_scanout_pa(&mut self, phys_addr: u64, map_bytes: usize) -> Result<u64, i32> {
        if !self.is_healthy() {
            return Err(-ENODEV);
        }
        let aligned_len = map_bytes.checked_next_multiple_of(PAGE_16K as usize).ok_or(-EINVAL)?;
        if (phys_addr & (PAGE_16K - 1)) != 0 || aligned_len == 0 {
            return Err(-EINVAL);
        }
        for &(pa, len, iova) in &self.src_cache {
            if pa == phys_addr && len == aligned_len && iova != 0 {
                return Ok(iova);
            }
        }
        let slot = self.src_cache_next % self.src_cache.len();
        self.src_cache_next = self.src_cache_next.wrapping_add(1);
        // A fresh view of the static allocation cursor bounds the high-water mark by
        // live scanouts. Keep a guard on each side, even when strides change.
        let mut alloc = self.scaler_px_alloc;
        for (i, &(_, len, iova)) in self.src_cache.iter().enumerate() {
            if i != slot && len != 0 {
                alloc.reserve(iova - PAGE_16K, len as u64 + 2 * PAGE_16K).map_err(|_| -EIO)?;
            }
        }
        if let Some((span, iova)) = &self.rgbx_staging {
            alloc.reserve(*iova - PAGE_16K, span.len as u64 + 2 * PAGE_16K).map_err(|_| -EIO)?;
        }
        let iova = alloc.alloc(aligned_len).map_err(|_| -EIO)?;
        let (_, old_len, old_iova) = self.src_cache[slot];
        if old_len != 0 {
            self.scaler_dart.unmap_range(0, old_iova, old_len).map_err(|e| {
                vlog!("[video] SCALER0 scanout unmap failed: {e:?}");
                self.healthy = false;
                -EIO
            })?;
            self.src_cache[slot] = (0, 0, 0);
        }
        self.scaler_dart.map_range(0, iova, phys_addr, aligned_len, true, false)
            .and_then(|()| self.scaler_dart.dart.invalidate_all())
            .map_err(|e| {
                vlog!("[video] SCALER0 scanout DART map of {aligned_len} bytes: {e:?}");
                self.healthy = false;
                -EIO
            })?;
        self.src_cache[slot] = (phys_addr, aligned_len, iova);
        Ok(iova)
    }

    /// Compiles (or reuses cached) `SCALER0` `APIODMA 5.0` script targeting NV12 buffer `nv12_idx`.
    fn prepare_scaler_cmd(
        &mut self,
        nv12_idx: usize,
        src_iova: u64,
        stride_bytes: u32,
        format: u32,
    ) -> Result<usize, i32> {
        let src_fmt = match format {
            FORMAT_BGRA8888 => ScalerPixelFormat::Bgra8888,
            FORMAT_RGBX8888 => ScalerPixelFormat::Rgbx8888,
            _ => return Err(-EINVAL),
        };
        let (w, h) = (self.cfg.width, self.cfg.height);
        let cmd_key = (src_iova, stride_bytes, format, w, h);
        if self.last_cmd_keys[nv12_idx] != cmd_key {
            let job = ScalerJob {
                src: ScalerSurface {
                    format: src_fmt,
                    width: w,
                    height: h,
                    plane0_iova: src_iova,
                    plane0_stride: stride_bytes,
                    plane1_iova: 0,
                    plane1_stride: 0,
                    color_space: ColorSpace::Bt709,
                    color_range: ColorRange::Full,
                },
                src_rect: ScalerRect { x: 0, y: 0, w, h },
                dst: ScalerSurface {
                    format: ScalerPixelFormat::Nv12,
                    width: w,
                    height: h,
                    plane0_iova: self.scaler_nv12_iovas[nv12_idx],
                    plane0_stride: self.nv12_stride,
                    plane1_iova: self.scaler_nv12_iovas[nv12_idx] + self.nv12_uv_off,
                    plane1_stride: self.nv12_stride,
                    color_space: ColorSpace::Bt709,
                    color_range: ColorRange::Limited,
                },
                dst_rect: ScalerRect { x: 0, y: 0, w, h },
            };
            let cmd = build_bgra_to_nv12_cmdlist(&job).map_err(|_| -EINVAL)?;
            self.last_cmd_words[nv12_idx] = cmd.write_to_dma(&self.scaler_cmd_bufs[nv12_idx]).map_err(|e| {
                vlog!("[video] SCALER0 command buffer: {e:?}");
                -EIO
            })?;
            self.last_cmd_keys[nv12_idx] = cmd_key;
        }
        Ok(self.last_cmd_words[nv12_idx])
    }

    fn ave_fault(&mut self, stage: &str, error: apple_ave::AveError) -> i32 {
        self.healthy = false;
        vlog!("[video] AVE {stage} frame {}: {error:?}, DART {:?}", self.frame_num, self.ave_dart.take_fault());
        -EIO
    }

    /// Writes only the command ring. The input addresses are known while SCALER0
    /// still owns the NV12 pixels. A failed preparation can reuse this frame slot.
    fn prepare_ave_nv12(&self, nv12_idx: usize, force_idr: bool, kbps: u32) -> Result<PreparedAveFrame, i32> {
        let (w, h) = (self.cfg.width, self.cfg.height);
        let slot = (self.frame_num % 3) as usize;
        // Start_HEVC is `0x1_3f28` B at `cmd_base + 0x1000`, so Process slots start at `+0x2_0000`.
        let proc_off = self.cmd_base + 0x2_0000 + slot * 0x1_0000;
        let fps = (self.cfg.fps_num / self.cfg.fps_den.max(1)).max(1);
        let is_idr = force_idr || self.frame_num == 0;
        let job = AveEncodeJob {
            input: AveSurface {
                format: AvePixelFormat::Nv12,
                width: w,
                height: h,
                y_iova: self.ave_nv12_iovas[nv12_idx],
                y_stride: self.nv12_stride,
                uv_iova: self.ave_nv12_iovas[nv12_idx] + self.nv12_uv_off,
                uv_stride: self.nv12_stride,
            },
            bitstream_iova: self.ave_bs[slot].iova,
            bitstream_capacity: self.layout.coded_data_slot_bytes(),
            pts_100ns: i64::from(self.frame_num) * (10_000_000i64 / i64::from(fps)),
            force_idr: is_idr,
        };
        let cookie = 700u64.wrapping_add(u64::from(self.frame_num).wrapping_mul(100));
        let cfg = self.cfg.for_frame(self.frame_num, kbps);
        let proc_bytes = match self.cfg.codec {
            AveCodec::H264 => {
                write_ave_process_avc(
                    &self.ave_ring,
                    proc_off,
                    &cfg,
                    &job,
                    self.ave_hdr_iovas[slot],
                    self.frame_num,
                    slot as u32,
                    Option::<&AppleDmaBuf>::None,
                    cookie,
                    0x0a,
                )
                .map_err(|_| -EINVAL)?;
                AVE_CMD_PROCESS_AVC_BYTES
            }
            AveCodec::Hevc => {
                write_ave_process_hevc(
                    &self.ave_ring,
                    proc_off,
                    &mut self.proc_staging.borrow_mut(),
                    &cfg,
                    &job,
                    self.ave_hdr_iovas[slot],
                    self.ave_slice_hdr_iovas[slot],
                    self.frame_num,
                    slot as u32,
                    Option::<&AppleDmaBuf>::None,
                    cookie,
                    0x0a,
                )
                .map_err(|_| -EINVAL)?;
                AVE_CMD_PROCESS_HEVC_BYTES
            }
        };
        let complete_off = (self.cfg.max_lookahead > 0).then_some(self.cmd_base + 0x5_0000);
        if let Some(off) = complete_off {
            write_ave_complete_cmd(&self.ave_ring, off, 0x0a, self.cfg.codec, timer::monotonic_ns() / 42)
                .map_err(|_| -EINVAL)?;
        }
        Ok(PreparedAveFrame { slot, is_idr, proc_off, proc_bytes, complete_off })
    }

    /// Publish Process and optional Complete only after the NV12 producer has finished.
    fn submit_ave_nv12(&mut self, frame: PreparedAveFrame) -> Result<(usize, bool, bool), i32> {
        self.ipc
            .send_cmd(&self.ave_ring, &self.ave_mbox, frame.proc_off, frame.proc_bytes, &TimerClock, FRAME_TIMEOUT_NS)
            .map_err(|e| self.ave_fault("Process submission", e))?;
        if let Some(comp_off) = frame.complete_off {
            self.ipc
                .send_cmd(&self.ave_ring, &self.ave_mbox, comp_off, AVE_CMD_HEADER_BYTES, &TimerClock, FRAME_TIMEOUT_NS)
                .map_err(|e| self.ave_fault("Complete submission", e))?;
        }
        Ok((frame.slot, frame.is_idr, frame.complete_off.is_some()))
    }

    /// Waits for the in-flight `AVE` frame reply, parses `pCodedHeader`, and copies the Annex-B access unit.
    fn finish_ave_frame(
        &mut self,
        slot: usize,
        requested_idr: bool,
        need_complete: bool,
        out: &mut [u8],
    ) -> Result<(usize, bool), i32> {
        let rx_p = self.ipc
            .recv_reply(&self.ave_ring, &self.ave_mbox, &FrameClock(media::Wait::arm(Engine::Ave)), FRAME_TIMEOUT_NS)
            .map_err(|e| self.ave_fault("Process reply", e))?;
        if need_complete {
            let rx_c = self.ipc
                .recv_reply(&self.ave_ring, &self.ave_mbox, &FrameClock(media::Wait::arm(Engine::Ave)), FRAME_TIMEOUT_NS)
                .map_err(|e| self.ave_fault("Complete reply", e))?;
            if rx_c.status != 0 {
                vlog!("[video] AVE Complete frame {} status {}", self.frame_num, rx_c.status);
                return Err(-EIO);
            }
        }
        if rx_p.status != 0 {
            vlog!("[video] AVE Process frame {} status {}", self.frame_num, rx_p.status);
            return Err(-EIO);
        }
        let info = self.coded_info(slot, self.frame_num)?;
        let read = self.read_access_unit(slot, self.frame_num, requested_idr, info, out)?;
        self.frame_num = self.frame_num.wrapping_add(1);
        Ok(read)
    }

    fn coded_info(&self, slot: usize, frame_num: u32) -> Result<AveCodedFrameInfo, i32> {
        parse_coded_header(&self.ave_hdr[slot], self.cfg.codec).map_err(|e| {
            vlog!("[video] AVE coded header frame {frame_num}: {e:?}");
            -EIO
        })
    }

    /// Copies the Annex-B access unit of `frame_num` out of bitstream slot `slot`. Empty for a
    /// picture rate control left out.
    fn read_access_unit(
        &mut self,
        slot: usize,
        frame_num: u32,
        requested_idr: bool,
        info: AveCodedFrameInfo,
        out: &mut [u8],
    ) -> Result<(usize, bool), i32> {
        if info.dropped || info.total_bytes == 0 {
            return Ok((0, false));
        }
        let is_key = info.frame_status == 3 || (self.cfg.codec == AveCodec::H264 && requested_idr);
        let prefix_len = if is_key { self.param_sets_len } else { 0 };
        let total = prefix_len.saturating_add(info.total_bytes as usize);
        if total > out.len() {
            return Err(-ENOSPC);
        }
        if prefix_len > 0 {
            out[..prefix_len].copy_from_slice(&self.param_sets[..prefix_len]);
        }
        match self.cfg.codec {
            AveCodec::H264 => {
                let slice_len = info.total_bytes as usize;
                if slice_len > 0 {
                    self.ave_bs[slot].read(0, &mut out[prefix_len..total]);
                }
            }
            AveCodec::Hevc => {
                let mut dst_pos = prefix_len;
                let mut bs_off = 0usize;
                for i in 0..info.num_slices as usize {
                    let sbase = 0x120 + i * 0x10;
                    let data_len = self.ave_hdr[slot].r32(sbase) as usize;
                    let hdr_len = self.ave_hdr[slot].r32(sbase + 0x08) as usize;
                    #[cfg(feature = "video-selftest")]
                    if frame_num == 0 && i == 0 {
                        let w1 = self.ave_hdr[slot].r32(sbase + 0x04);
                        let w3 = self.ave_hdr[slot].r32(sbase + 0x0c);
                        let mut sh_head = [0u8; 32];
                        let mut bs_head = [0u8; 16];
                        self.ave_slice_hdr[slot].read(0, &mut sh_head);
                        self.ave_bs[slot].read(0, &mut bs_head);
                        vlog!(
                            "[video] HEVC F0 pCodedHeader: slices={} status={} s0=(data={},w1={:#x},hdr={},w3={:#x}) slice_hdr={:02x?} bs={:02x?}",
                            info.num_slices,
                            info.frame_status,
                            data_len,
                            w1,
                            hdr_len,
                            w3,
                            &sh_head[..28],
                            &bs_head,
                        );
                    }
                    if hdr_len > 0 {
                        let sh_off = i * AVE_HEVC_SLICE_HDR_SLOT_STRIDE;
                        if hdr_len > AVE_HEVC_SLICE_HDR_SLOT_STRIDE {
                            vlog!("[video] AVE frame {} slice {i}: invalid header length {hdr_len}", frame_num);
                            return Err(-EIO);
                        }
                        if sh_off + hdr_len > self.ave_slice_hdr[slot].len() || dst_pos + hdr_len > out.len() {
                            return Err(-ENOSPC);
                        }
                        self.ave_slice_hdr[slot].read(sh_off, &mut out[dst_pos..dst_pos + hdr_len]);
                        if i == 0 && !self.hevc_order.finish(&mut out[dst_pos..dst_pos + hdr_len], is_key) {
                            vlog!("[video] unexpected autonomous HEVC slice at frame {}", frame_num);
                            return Err(-EIO);
                        }
                        dst_pos += hdr_len;
                    }
                    if data_len > 0 {
                        if bs_off + data_len > self.ave_bs[slot].len() {
                            vlog!("[video] AVE frame {} slice {i}: invalid data length {data_len} at {bs_off}", frame_num);
                            return Err(-EIO);
                        }
                        if dst_pos + data_len > out.len() {
                            return Err(-ENOSPC);
                        }
                        self.ave_bs[slot].read(bs_off, &mut out[dst_pos..dst_pos + data_len]);
                        dst_pos += data_len;
                        bs_off += data_len;
                    }
                }
            }
        }
        Ok((total, is_key))
    }

    /// SCALER0 may still read a source its caller can recycle on return, so the
    /// session's owner stops the unhealthy session before that return.
    fn scaler_failure(&mut self, e: ScalerError) -> i32 {
        vlog!("[video] SCALER0 frame {}: {e:?}, DART {:?}", self.frame_num, self.scaler_dart.take_fault());
        self.healthy = false;
        if e == ScalerError::Timeout { -ETIMEDOUT } else { -EIO }
    }

    /// Runs `SCALER0` (`BGRA8888/RGBX8888 -> NV12`, zero CPU copies) followed by `AVE` H.264 encode
    /// directly from a `dart-scaler`-mapped `src_iova`. Returns `(bytes_written, is_keyframe, scaler_us, ave_us)`.
    #[allow(clippy::too_many_arguments)]
    fn encode_scaler_iova(
        &mut self,
        src_iova: u64,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        kbps: u32,
        out: &mut [u8],
    ) -> Result<(usize, bool, u64, u64), i32> {
        if !self.is_healthy() {
            return Err(-ENODEV);
        }
        let words = self.prepare_scaler_cmd(0, src_iova, stride_bytes, format)?;
        self.scaler_seq = self.scaler_seq.wrapping_add(1).max(1);
        let ts0 = timer::monotonic_ns();
        let prepared = frame::prepare_during_scale(
            || kick_piodma_frame(
                &self.scaler_desc,
                &self.scaler_core,
                &self.scaler_piodma,
                self.scaler_cmd_iovas[0],
                words,
                self.scaler_seq,
            ),
            || self.prepare_ave_nv12(0, force_idr, kbps),
            || {
                let remaining = FRAME_TIMEOUT_NS.saturating_sub(timer::monotonic_ns().saturating_sub(ts0));
                wait_piodma_frame(&self.scaler_core, &FrameClock(media::Wait::arm(Engine::Scaler)), remaining)
            },
        )
        .map_err(|e| self.scaler_failure(e))?;
        let scaler_us = apple_trace::video(Event::Scaler, ts0);
        if self.frame_num == 120 {
            media::counts(|id, hits| { vlog!("[video] AIC line {id} hits {hits}"); });
        }
        let frame = prepared?;

        let ta0 = timer::monotonic_ns();
        let (slot, is_idr, need_complete) = self.submit_ave_nv12(frame)?;
        let (total, is_key) = self.finish_ave_frame(slot, is_idr, need_complete, out)?;
        let ave_us = apple_trace::video(Event::Encode, ta0);
        Ok((total, is_key, scaler_us, ave_us))
    }

    /// Whether [`Self::submit_scale`] takes pictures: a lookahead session answers for them out of step.
    fn overlaps(&self) -> bool {
        self.cfg.max_lookahead == 0
    }

    /// Starts `SCALER0` on the picture at `phys_addr`, into the NV12 slot `AVE` does not read, and
    /// returns its ticket. The caller keeps the source until [`Self::poll_scaled`] says so.
    #[allow(clippy::too_many_arguments)]
    fn submit_scale(
        &mut self,
        phys_addr: u64,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        kbps: u32,
    ) -> Result<u64, i32> {
        if !self.overlaps() {
            return Err(-EOPNOTSUPP);
        }
        let slot = self.slots.free().ok_or(-EAGAIN)?;
        let map_bytes = (stride_bytes as usize).checked_mul(self.cfg.height as usize).ok_or(-EINVAL)?;
        // SCALER0 is idle here, so a remap cannot pull a source from under it.
        let src_iova = self.map_scanout_pa(phys_addr, map_bytes)?;
        let words = self.prepare_scaler_cmd(slot, src_iova, stride_bytes, format)?;
        self.scaler_seq = self.scaler_seq.wrapping_add(1).max(1);
        let started_ns = timer::monotonic_ns();
        kick_piodma_frame(
            &self.scaler_desc,
            &self.scaler_core,
            &self.scaler_piodma,
            self.scaler_cmd_iovas[slot],
            words,
            self.scaler_seq,
        )
        .map_err(|e| self.scaler_failure(e))?;
        self.overlap.overlapped += u32::from(self.slots.encoding().is_some());
        let ticket = LAST_TICKET.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        self.slots.scale(slot, ticket, SlotJob {
            force_idr, kbps, started_ns, encode_ns: 0, output: 0, frame: 0, is_idr: false, again: false,
        });
        Ok(ticket)
    }

    /// Whether `SCALER0` is done with the newest picture. An idle `AVE` starts on it at once.
    fn poll_scaled(&mut self) -> Result<bool, i32> {
        let Some(started) = self.slots.scaling().and_then(|slot| self.slots.job(slot)).map(|job| job.started_ns) else {
            return Ok(true);
        };
        match wait_piodma_frame(&self.scaler_core, &TimerClock, 0) {
            Ok(()) => {}
            Err(ScalerError::Timeout) if timer::monotonic_ns().saturating_sub(started) < FRAME_TIMEOUT_NS => return Ok(false),
            Err(e) => return Err(self.scaler_failure(e)),
        }
        self.overlap.scale_us += apple_trace::video(Event::Scaler, started);
        self.slots.scaled();
        self.start_encode()?;
        Ok(true)
    }

    /// Gives an idle `AVE` the oldest scaled picture. True when it got one.
    fn start_encode(&mut self) -> Result<bool, i32> {
        let Some(slot) = self.slots.next_encode() else { return Ok(false) };
        let Some((force_idr, kbps)) = self.slots.job(slot).map(|job| (job.force_idr, job.kbps)) else { return Ok(false) };
        let frame = self.prepare_ave_nv12(slot, force_idr || self.owes_idr, kbps).inspect_err(|_| self.healthy = false)?;
        let number = self.frame_num;
        let encode_ns = timer::monotonic_ns();
        let (output, is_idr, _) = self.submit_ave_nv12(frame)?;
        self.frame_num = number.wrapping_add(1);
        self.owes_idr = false;
        self.slots.encode(slot);
        if let Some(job) = self.slots.job_mut(slot) {
            (job.encode_ns, job.output, job.frame, job.is_idr) = (encode_ns, output, number, is_idr);
        }
        Ok(true)
    }

    /// Takes `AVE`'s answer for picture `ticket`, starts the next one before anything else, and
    /// copies the access unit to `out`, or drops it without one. `None` while `AVE` works. An
    /// engine error leaves the session unhealthy.
    fn poll_encoded(&mut self, ticket: u64, out: Option<&mut [u8]>) -> Result<Option<(usize, bool)>, i32> {
        let slot = self.slots.find(ticket).map_err(|e| match e {
            TicketError::Unknown => -EIO,
            TicketError::NotOldest => -EAGAIN,
        })?;
        if self.slots.encoding() != Some(slot) {
            return Ok(None);
        }
        let encode_ns = self.slots.job(slot).map_or(0, |job| job.encode_ns);
        let reply = match self.ipc.recv_reply(&self.ave_ring, &self.ave_mbox, &TimerClock, 0) {
            Ok(reply) => reply,
            Err(apple_ave::AveError::Timeout) if timer::monotonic_ns().saturating_sub(encode_ns) < FRAME_TIMEOUT_NS => return Ok(None),
            Err(e) => return Err(self.ave_fault("Process reply", e)),
        };
        let encode_us = apple_trace::video(Event::Encode, encode_ns);
        let (output, frame) = self.slots.job(slot).map(|job| (job.output, job.frame)).ok_or(-EIO)?;
        let info = if reply.status == 0 {
            self.coded_info(output, frame)
        } else {
            vlog!("[video] AVE Process frame {frame} status {}", reply.status);
            Err(-EIO)
        };
        // The answer is taken either way: a drain must not wait for it again.
        let info = info.inspect_err(|_| {
            self.healthy = false;
            self.slots.encoded(slot);
        })?;
        if info.dropped || info.total_bytes == 0 {
            // A ticket stands for a picture: one that rate control left out goes once more.
            if let Some(job) = self.slots.job_mut(slot).filter(|job| !job.again) {
                job.again = true;
                self.slots.encode_again(slot);
                self.start_encode()?;
                return Ok(None);
            }
        }
        let job = self.slots.encoded(slot).ok_or(-EIO)?;
        let lost = out.is_none();
        // The next picture writes another bitstream slot than the one read below.
        self.owes_idr |= lost;
        self.overlap.back_to_back += u32::from(self.start_encode()?);
        self.overlap.frames += 1;
        self.overlap.encode_us += encode_us;
        self.log_overlap();
        let Some(out) = out else { return Ok(Some((0, false))) };
        match self.read_access_unit(job.output, job.frame, job.is_idr, info, out) {
            Ok(read) => Ok(Some(read)),
            Err(e) => {
                self.owes_idr = true;
                self.healthy &= e == -ENOSPC;
                Err(e)
            }
        }
    }

    /// One line per `OVERLAP_LOG_NS` of encoding: the share of pictures that overlapped.
    fn log_overlap(&mut self) {
        let now = timer::monotonic_ns();
        if self.overlap.since_ns == 0 {
            self.overlap.since_ns = now;
        }
        let elapsed = now.saturating_sub(self.overlap.since_ns);
        if elapsed < OVERLAP_LOG_NS {
            return;
        }
        let o = core::mem::take(&mut self.overlap);
        let n = u64::from(o.frames.max(1));
        vlog!(
            "[video] two slots: {} pictures in {} ms, {} scaled beside an encode, {} encoded back to back, mean scale {} us, encode {} us",
            o.frames, elapsed / 1_000_000, o.overlapped, o.back_to_back, o.scale_us / n, o.encode_us / n,
        );
        self.overlap.since_ns = now;
    }

    /// Waits for the engines to let go of both slots, so nothing reads or writes a picture and no
    /// late reply answers a teardown command.
    fn drain_slots(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        let scaler = self.slots.scaling().map(|_| wait_piodma_frame(&self.scaler_core, &TimerClock, DRAIN_NS));
        let ave = self.slots.encoding().map(|_| {
            self.ipc.recv_reply(&self.ave_ring, &self.ave_mbox, &TimerClock, DRAIN_NS).map(|reply| reply.status)
        });
        self.slots.clear();
        vlog!("[video] drained both slots: scaler {scaler:?}, AVE {ave:?}");
    }

    /// Encodes `count` zero-copy frames with full `SCALER0 || AVE` double-buffered NV12 hardware
    /// overlap (`§9.15.3`), hiding `SCALER0` completely underneath `AVE`. Returns
    /// `(avg_us, min_us, max_us, total_bytes)`.
    #[cfg(feature = "video-selftest")]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_dma_overlapped_burst(
        &mut self,
        phys_addr: u64,
        stride_bytes: u32,
        format: u32,
        count: u32,
        out: &mut [u8],
    ) -> Result<(u64, u64, u64, usize), i32> {
        if !self.is_healthy() || count == 0 {
            return Err(-EINVAL);
        }
        let map_bytes = (stride_bytes as usize).checked_mul(self.cfg.height as usize).ok_or(-EINVAL)?;
        let src_iova = self.map_scanout_pa(phys_addr, map_bytes)?;
        let words0 = self.prepare_scaler_cmd(0, src_iova, stride_bytes, format)?;
        let words1 = self.prepare_scaler_cmd(1, src_iova, stride_bytes, format)?;
        let words = [words0, words1];

        // Prime NV12 buffer 0 before the overlapped loop begins.
        self.scaler_seq = self.scaler_seq.wrapping_add(1).max(1);
        submit_piodma_frame(
            &self.scaler_desc,
            &self.scaler_core,
            &self.scaler_piodma,
            self.scaler_cmd_iovas[0],
            words[0],
            self.scaler_seq,
            &TimerClock,
            FRAME_TIMEOUT_NS,
        )
        .map_err(|e| self.scaler_failure(e))?;

        let mut cur = 0usize;
        let mut min_us = u64::MAX;
        let mut max_us = 0u64;
        let mut total_bytes = 0usize;
        let tb0 = timer::monotonic_ns();
        for f in 0..count {
            let tf0 = timer::monotonic_ns();
            let frame = self.prepare_ave_nv12(cur, false, 0)?;
            let (slot, is_idr, need_complete) = self.submit_ave_nv12(frame)?;
            let next = 1 - cur;
            let kicked_next = f + 1 < count;
            if kicked_next {
                self.scaler_seq = self.scaler_seq.wrapping_add(1).max(1);
                kick_piodma_frame(
                    &self.scaler_desc,
                    &self.scaler_core,
                    &self.scaler_piodma,
                    self.scaler_cmd_iovas[next],
                    words[next],
                    self.scaler_seq,
                )
                .map_err(|e| self.scaler_failure(e))?;
            }
            let encoded = self.finish_ave_frame(slot, is_idr, need_complete, out);
            if kicked_next {
                wait_piodma_frame(&self.scaler_core, &TimerClock, FRAME_TIMEOUT_NS)
                    .map_err(|e| self.scaler_failure(e))?;
            }
            let (n, _) = encoded?;
            let dt_us = timer::monotonic_ns().saturating_sub(tf0) / 1000;
            min_us = min_us.min(dt_us);
            max_us = max_us.max(dt_us);
            total_bytes += n;
            cur = next;
        }
        let burst_us = timer::monotonic_ns().saturating_sub(tb0) / 1000;
        Ok((burst_us / u64::from(count), min_us, max_us, total_bytes))
    }

    /// Zero-copy encode of a verified physical linear DMA surface (`BGRA8888`, `RGBX8888`, or `NV12`).
    #[allow(clippy::too_many_arguments)]
    pub fn encode_dma_surface(
        &mut self,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        kbps: u32,
        out: &mut [u8],
    ) -> Result<(usize, bool, u64, u64), i32> {
        if width != self.cfg.width || height != self.cfg.height || format == FORMAT_NV12 {
            return Err(-EINVAL);
        }
        // A remap may evict the source SCALER0 reads for a picture in flight.
        if !self.slots.is_empty() {
            return Err(-EAGAIN);
        }
        let map_bytes = (stride_bytes as usize).checked_mul(height as usize).ok_or(-EINVAL)?;
        let src_iova = self.map_scanout_pa(phys_addr, map_bytes)?;
        self.encode_scaler_iova(src_iova, stride_bytes, format, force_idr, kbps, out)
    }

    /// Fallback RGBX (`0x00RRGGBB`) encode via a lazy pre-allocated staging DMA buffer.
    pub fn encode_rgbx(
        &mut self,
        rgbx: &[u32],
        width: u32,
        height: u32,
        force_idr: bool,
        out: &mut [u8],
    ) -> Result<(usize, bool), i32> {
        if width != self.cfg.width || height != self.cfg.height {
            return Err(-EINVAL);
        }
        let expected = (width as usize).checked_mul(height as usize).ok_or(-EINVAL)?;
        if rgbx.len() != expected {
            return Err(-EINVAL);
        }
        let stride = width.checked_mul(4).ok_or(-EINVAL)?;
        let bytes = expected.checked_mul(4).ok_or(-EINVAL)?;
        if !self.is_healthy() {
            return Err(-ENODEV);
        }
        if !self.slots.is_empty() {
            return Err(-EAGAIN);
        }
        if self.rgbx_staging.is_none() {
            let mut alloc = self.scaler_px_alloc;
            for &(_, len, iova) in &self.src_cache {
                if len != 0 {
                    alloc.reserve(iova - PAGE_16K, len as u64 + 2 * PAGE_16K).map_err(|_| -EIO)?;
                }
            }
            let mut staging_dma = VideoDma::default();
            let span = MappedDmaSpan::alloc_and_map(
                &mut staging_dma,
                &mut self.scaler_dart,
                0,
                &mut alloc,
                bytes,
                2 * 1024 * 1024,
                true,
                false,
            )
            .map_err(|_| -EIO)?;
            let iova = span.iova;
            self.rgbx_staging = Some((span, iova));
            self.scaler_dart.dart.invalidate_all().map_err(|_| {
                self.healthy = false;
                -EIO
            })?;
        }
        let (span, src_iova) = self.rgbx_staging.as_ref().ok_or(-EIO)?;
        // SAFETY: `u32` slice reinterpreted as little-endian bytes (`[B, G, R, X]`) of equal byte length.
        let raw = unsafe { core::slice::from_raw_parts(rgbx.as_ptr() as *const u8, bytes) };
        span.write(0, raw);
        let iova = *src_iova;
        let (n, is_key, _, _) = self.encode_scaler_iova(iova, stride, FORMAT_BGRA8888, force_idr, 0, out)?;
        Ok((n, is_key))
    }

    /// Cleanly tears down `AVE` (`Stop(7) -> Close(4) -> Halt(2) -> CPU_STATUS == 0x6e`) and
    /// `SCALER0`, freeing all DMA allocations and powering down PMGR domains (`§9.14.3`).
    pub fn shutdown(mut self: Box<Self>) -> Result<(), String> {
        self.shutdown_inner()
    }

    fn shutdown_inner(&mut self) -> Result<(), String> {
        self.active = false;
        self.drain_slots();
        let stop_off = self.cmd_base + 0x5_2000;
        let close_off = self.cmd_base + 0x5_3000;
        let halt_off = self.cmd_base + 0x5_4000;
        let _ = write_ave_cmd_header(&self.ave_ring, stop_off, AVE_CMD_STOP, u32::from(AVE_CMD_STOP), 500, 0x0a, self.cfg.codec, 0x36);
        let st_stop = self.ipc.submit_and_wait(&self.ave_ring, &self.ave_mbox, stop_off, AVE_CMD_HEADER_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS).map(|(_, s)| s);
        let _ = write_ave_cmd_header(&self.ave_ring, close_off, AVE_CMD_CLOSE, u32::from(AVE_CMD_CLOSE), 500, 0x0a, self.cfg.codec, 0x36);
        let st_close = self.ipc.submit_and_wait(&self.ave_ring, &self.ave_mbox, close_off, AVE_CMD_HEADER_BYTES, &TimerClock, FW_BOOT_TIMEOUT_NS).map(|(_, s)| s);
        let _ = write_ave_halt_cmd(&self.ave_ring, halt_off, timer::monotonic_ns() / 42);
        let st_halt = self.ipc.send_cmd(&self.ave_ring, &self.ave_mbox, halt_off, AVE_CMD_HEADER_BYTES, &TimerClock, 200_000_000);
        // `Halt(2)` transitions `AVEIOP0` directly to `CPU_STATUS = 0x6e`, `MSG0 = 0x0804_2006` (~2 ms).
        let halt_wait_start = timer::monotonic_ns();
        while timer::monotonic_ns().saturating_sub(halt_wait_start) < 200_000_000 {
            if (self.ave_cpu.r32(apple_ave::protocol::AVE_CPU_STATUS) & 0xff) == apple_ave::protocol::AVE_CPU_STATUS_HALTED
                && self.ave_mbox.r32(apple_ave::protocol::AVE_MBOX_MSG0) == apple_ave::AVE_BOOT_MAGIC
            {
                break;
            }
            timer::delay_us(100);
        }
        let sd = shutdown_ave_firmware(&self.ave_fabric, &self.ave_cpu, &self.ave_mbox, &TimerClock, 300_000_000);
        let ave_fault = self.ave_dart.take_fault();
        let scaler_fault = self.scaler_dart.take_fault();
        vlog!(
            "[video] AppleVideoPipeline shutdown: Stop={st_stop:?} Close={st_close:?} Halt={st_halt:?} fw_halt={sd:?} scaler_fault={scaler_fault:?} ave_fault={ave_fault:?}",
        );

        // An engine that may still run keeps its DMA, mappings and clocks until reset;
        // quarantine also refuses kexec and later opens.
        if sd.is_err() {
            vlog!("[video] AVE halt not acknowledged, retaining DMA until reset");
            VideoDma::quarantine();
            return Err(String::from("AVE halt not acknowledged"));
        }
        idle_scaler_fabric(&self.scaler_fabric);
        if self.ave_dart.disable_all().is_err() || self.scaler_dart.disable_all().is_err() {
            VideoDma::quarantine();
            return Err(String::from("DART disable failed"));
        }
        let ave_down = power_down_ave(&self.ave_desc, &self.pmgr, &TimerClock);
        let scaler_down = power_down_scaler(&self.scaler_desc, &self.pmgr, &TimerClock);
        if ave_down.is_err() || scaler_down.is_err() {
            vlog!("[video] power down failed: AVE={ave_down:?} SCALER0={scaler_down:?}, retaining DMA until reset");
            VideoDma::quarantine();
            return Err(format!("power down failed: AVE={ave_down:?} SCALER0={scaler_down:?}"));
        }
        drop(core::mem::take(&mut self.dma));
        if ave_fault.is_some() || scaler_fault.is_some() {
            return Err(format!("DART fault: scaler={scaler_fault:?} ave={ave_fault:?}"));
        }
        Ok(())
    }
}

impl Drop for AppleVideoPipeline {
    fn drop(&mut self) {
        if self.active {
            let _ = self.shutdown_inner();
        }
    }
}

/// The resident DeskLink encoder behind `/sys/apple-video-handoff`. It keeps one engine
/// session at the size of the pictures it is given, reopening the session when that size
/// changes, and holds the PMP's video votes only while a healthy session encodes.
struct ResidentVideo {
    chip: u16,
    scaler: AdtScaler,
    /// As the boot ADT describes it: a reopen copies iBoot's pristine `__DATA` again.
    ave: AdtAve,
    pipe: Option<Box<AppleVideoPipeline>>,
    /// The settings of a faulted session that stopped cleanly: the next frame reopens it once.
    recover: Option<AveSessionConfig>,
    /// Dropped after `pipe`: votes and power requests go once the engines are down.
    pmp: Option<ApplePmp>,
}

impl ResidentVideo {
    fn is_healthy(&self) -> bool {
        self.pipe.as_ref().map_or(self.recover.is_some(), |pipe| pipe.is_healthy())
    }

    /// The healthy session for `width x height` pictures, with the video clocks voted up.
    /// Another size, or a recovering session, first stops the session, freeing every
    /// size-dependent buffer, and opens one at that size, whose first frame is an IDR after
    /// fresh parameter sets.
    fn session(&mut self, width: u32, height: u32) -> Result<&mut AppleVideoPipeline, i32> {
        VIDEO_IDLE.disarm();
        // Each frame answers PMP's queued RTKit messages, so its outbox does not fill.
        if let Some(pmp) = self.pmp.as_mut() {
            pmp.service_mbox();
        }
        let cfg = match &self.pipe {
            Some(pipe) => pipe.is_healthy().then_some(pipe.cfg),
            None => self.recover,
        }
        .ok_or(-ENODEV)?;
        if self.pipe.is_none() || (cfg.width, cfg.height) != (width, height) {
            let cfg = AveSessionConfig { width, height, ..cfg };
            cfg.validate().map_err(|_| -EINVAL)?;
            self.recover = None;
            self.reopen(cfg)?;
        }
        if let Some(pmp) = self.pmp.as_mut().filter(|pmp| !pmp.video_voted()) {
            pmp.boost_video_vmax();
            pmp.boost_video_vovd();
        }
        self.pipe.as_deref_mut().ok_or(-ENODEV)
    }

    fn reopen(&mut self, cfg: AveSessionConfig) -> Result<(), i32> {
        let t0 = timer::monotonic_ns();
        if let Some(old) = self.pipe.take() {
            let (w, h) = (old.cfg.width, old.cfg.height);
            if let Err(e) = old.shutdown() {
                vlog!("[video] {w}x{h} session stopped with {e}");
            }
        }
        let pipe = AppleVideoPipeline::open_engines(self.chip, &self.scaler, &self.ave, cfg, 0).map_err(|e| {
            vlog!("[video] reopen at {}x{} failed: {e}", cfg.width, cfg.height);
            -EIO
        })?;
        vlog!(
            "[video] reopened {:?} at {}x{} in {} ms",
            cfg.codec, cfg.width, cfg.height, timer::monotonic_ns().saturating_sub(t0) / 1_000_000,
        );
        self.pipe = Some(pipe);
        Ok(())
    }

    fn is_idle(&self) -> bool {
        self.pipe.as_ref().is_none_or(|pipe| pipe.slots.is_empty())
    }

    /// A faulted session stops before its caller may recycle the source, and with a missing
    /// session the votes go at once. A clean stop lets the next frame reopen the session. The
    /// idle second of the votes starts only once no picture is in flight.
    fn release_if_faulted<T>(&mut self, encoded: Result<T, i32>) -> Result<T, i32> {
        if let Some(pipe) = self.pipe.take_if(|pipe| !pipe.is_healthy()) {
            let (cfg, frame) = (pipe.cfg, pipe.frame_num);
            let stopped = pipe.shutdown();
            self.recover = (!VideoDma::quarantined()).then_some(cfg);
            vlog!(
                "[video] {}x{} session faulted at frame {frame}: stopped {stopped:?}, {}",
                cfg.width, cfg.height, if self.recover.is_some() { "reopening on the next frame" } else { "encoder off until reset" },
            );
        }
        if self.pipe.is_none() {
            if let Some(pmp) = self.pmp.as_mut() {
                pmp.release_video_votes();
            }
        }
        if self.is_idle() && self.pmp.as_ref().is_some_and(ApplePmp::holds_video_votes) {
            VIDEO_IDLE.finished(timer::monotonic_ns());
        }
        encoded
    }

    /// Withdraws the video votes once they served no frame for a second. Each call takes one
    /// step and never waits. The next frame votes again before it submits.
    fn release_if_idle(&mut self) {
        let now = timer::monotonic_ns();
        // Decided under the claim: a frame may have come and gone since the caller looked.
        if !VIDEO_IDLE.due(now) || !self.is_idle() {
            return;
        }
        if let Some(pmp) = self.pmp.as_mut() {
            if !pmp.release_step(now) {
                return;
            }
        }
        VIDEO_IDLE.disarm();
    }

    /// Starts a picture and returns its ticket. The source stays the caller's to hold until
    /// [`Self::poll_scaled`] answers for that ticket.
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &mut self,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        kbps: u32,
    ) -> Result<u64, i32> {
        if !matches!(format, FORMAT_BGRA8888 | FORMAT_RGBX8888) {
            return Err(-EINVAL);
        }
        self.await_same_size(width, height)?;
        let submitted = self.session(width, height).and_then(|pipe| pipe.submit_scale(phys_addr, stride_bytes, format, force_idr, kbps));
        self.release_if_faulted(submitted)
    }

    /// Another size reopens the session, which has to wait for the pictures in flight.
    fn await_same_size(&self, width: u32, height: u32) -> Result<(), i32> {
        let same = self.pipe.as_ref().is_none_or(|pipe| (pipe.cfg.width, pipe.cfg.height) == (width, height));
        if same || self.is_idle() { Ok(()) } else { Err(-EAGAIN) }
    }

    /// Whether `SCALER0` is done with the source of picture `ticket`.
    fn poll_scaled(&mut self, ticket: u64) -> Result<bool, i32> {
        // A session stopped by the other caller drained this picture and dropped its ticket.
        let Some(pipe) = self.pipe.as_mut().filter(|pipe| pipe.slots.find(ticket) != Err(TicketError::Unknown)) else {
            return Err(-EIO);
        };
        let scaled = pipe.poll_scaled();
        self.release_if_faulted(scaled)
    }

    fn poll_encoded(&mut self, ticket: u64, out: Option<&mut [u8]>) -> Result<Option<(usize, bool)>, i32> {
        let encoded = match self.pipe.as_mut() {
            Some(pipe) => pipe.poll_encoded(ticket, out),
            None => Err(-EIO),
        };
        // Still encoding: nothing changed hands.
        if encoded == Ok(None) { return encoded; }
        self.release_if_faulted(encoded)
    }

    /// Moves on the oldest picture if its client never came for it, so the votes can go.
    fn reap_unclaimed(&mut self, now_ns: u64) {
        let Some(slots) = self.pipe.as_ref().map(|pipe| &pipe.slots) else { return };
        let Some(ticket) = slots.oldest_ticket() else { return };
        let left = |slot: Option<usize>, since: fn(&SlotJob) -> u64| {
            slot.and_then(|slot| slots.job(slot)).is_some_and(|job| now_ns.saturating_sub(since(job)) >= UNCLAIMED_NS)
        };
        let (scaling, encoding) = (left(slots.scaling(), |job| job.started_ns), left(slots.encoding(), |job| job.encode_ns));
        if scaling {
            // Its submitter went away: SCALER0 finished long ago or has failed.
            let _ = self.poll_scaled(ticket);
        }
        if encoding && matches!(self.poll_encoded(ticket, None), Ok(Some(_))) {
            vlog!("[video] nobody finished picture {ticket}, discarded");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_dma_surface(
        &mut self,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        kbps: u32,
        out: &mut [u8],
    ) -> Result<(usize, bool), i32> {
        // Refuse a source SCALER0 cannot read before its size reopens anything.
        if !matches!(format, FORMAT_BGRA8888 | FORMAT_RGBX8888) {
            return Err(-EINVAL);
        }
        self.await_same_size(width, height)?;
        let encoded = self.session(width, height).and_then(|pipe| {
            pipe.encode_dma_surface(phys_addr, width, height, stride_bytes, format, force_idr, kbps, out)
        });
        self.release_if_faulted(encoded.map(|(written, is_key, _, _)| (written, is_key)))
    }

    fn encode_rgbx(&mut self, rgbx: &[u32], width: u32, height: u32, force_idr: bool, out: &mut [u8]) -> Result<(usize, bool), i32> {
        self.await_same_size(width, height)?;
        let encoded = self.session(width, height).and_then(|pipe| pipe.encode_rgbx(rgbx, width, height, force_idr, out));
        self.release_if_faulted(encoded)
    }

    /// Stops the session, then drops the PMP's video votes and power requests.
    fn shutdown(mut self) -> Result<(), String> {
        let stopped = self.pipe.take().map_or(Ok(()), AppleVideoPipeline::shutdown);
        drop(self.pmp.take());
        stopped
    }
}

/// Claims of the resident encoder that ended. Who waits for one sleeps on it.
static ENCODER_FREED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static ENCODER_WAITERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Another look at an encoder nobody gave back.
const ENTER_GUARD_NS: u64 = 4_000_000;

fn encoder_freed() {
    use core::sync::atomic::Ordering;
    ENCODER_FREED.fetch_add(1, Ordering::SeqCst);
    if ENCODER_WAITERS.load(Ordering::SeqCst) != 0 { sched_arm64::futex_wake(ENCODER_FREED.as_ptr(), u32::MAX); }
}

/// The JIT's claim of the resident encoder.
struct EncoderCall(Option<super::apple_m0_contract::MediaCall<'static>>);

impl Drop for EncoderCall {
    fn drop(&mut self) {
        drop(self.0.take());
        encoder_freed();
    }
}

/// Claims the resident encoder for a call from the JIT, waiting out other claims for `limit_ns`.
/// The service thread's, a submission's and a finish's are short. `None` once the device closed.
fn enter_resident(ctx: u64, limit_ns: u64) -> Option<EncoderCall> {
    use core::sync::atomic::Ordering;
    let start = timer::monotonic_ns();
    let seen = core::cell::Cell::new(0);
    // The count is read before each try, so a claim that ends after it is not slept through.
    let claim = || {
        seen.set(ENCODER_FREED.load(Ordering::SeqCst));
        RESIDENT_VIDEO_CTX.enter(ctx)
    };
    let wait = || {
        let left = limit_ns.saturating_sub(timer::monotonic_ns().saturating_sub(start));
        if left == 0 { return false; }
        ENCODER_WAITERS.fetch_add(1, Ordering::SeqCst);
        let slept = sched_arm64::futex_wait(ENCODER_FREED.as_ptr(), seen.get(), left.min(ENTER_GUARD_NS) as i64);
        ENCODER_WAITERS.fetch_sub(1, Ordering::SeqCst);
        // A Hard-RT thread, or none yet, cannot sleep.
        if slept == -22 { sched_arm64::yield_now(); }
        true
    };
    loop {
        if let Some(guard) = SERVICE_HOLD.enter(claim, wait) {
            return Some(EncoderCall(Some(guard)));
        }
        if !wait() {
            return None;
        }
    }
}

extern "C" fn video_handoff_is_healthy(ctx: u64) -> u32 {
    let Some(_guard) = enter_resident(ctx, ENTER_NS) else { return 0 };
    // SAFETY: the guard exclusively holds the published resident encoder until return.
    let resident = unsafe { &*(ctx as usize as *const ResidentVideo) };
    u32::from(resident.is_healthy())
}

extern "C" fn video_handoff_encode_dma(
    ctx: u64,
    phys_addr: u64,
    width: u32,
    height: u32,
    stride_bytes: u32,
    format: u32,
    frame_options: u32,
    out_ptr: *mut u8,
    out_cap: usize,
    out_is_key: *mut u32,
) -> i64 {
    if ctx == 0 || out_ptr.is_null() || out_is_key.is_null() || out_cap == 0 {
        return -i64::from(EINVAL);
    }
    let Some(_guard) = enter_resident(ctx, SUBMIT_ENTER_NS) else { return -i64::from(ENODEV) };
    // SAFETY: the guard exclusively holds the live resident encoder. Caller owns `out_ptr[..out_cap]` & `out_is_key`.
    let resident = unsafe { &mut *(ctx as usize as *mut ResidentVideo) };
    let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) };
    let kbps = frame_options >> 1;
    match resident.encode_dma_surface(phys_addr, width, height, stride_bytes, format, frame_options & 1 != 0, kbps, out) {
        Ok((written, is_key)) => {
            unsafe { out_is_key.write(u32::from(is_key)) };
            written as i64
        }
        Err(errno) => i64::from(errno),
    }
}

extern "C" fn video_handoff_encode_rgbx(
    ctx: u64,
    rgbx_ptr: *const u32,
    width: u32,
    height: u32,
    force_idr: u32,
    out_ptr: *mut u8,
    out_cap: usize,
    out_is_key: *mut u32,
) -> i64 {
    if ctx == 0 || rgbx_ptr.is_null() || out_ptr.is_null() || out_is_key.is_null() || out_cap == 0 {
        return -i64::from(EINVAL);
    }
    let Some(count) = (width as usize).checked_mul(height as usize) else {
        return -i64::from(EINVAL);
    };
    let Some(_guard) = enter_resident(ctx, SUBMIT_ENTER_NS) else { return -i64::from(ENODEV) };
    // SAFETY: the guard exclusively holds the live resident encoder. Caller owns `rgbx_ptr[..count]` and `out_ptr[..out_cap]`.
    let resident = unsafe { &mut *(ctx as usize as *mut ResidentVideo) };
    let rgbx = unsafe { core::slice::from_raw_parts(rgbx_ptr, count) };
    let out = unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) };
    match resident.encode_rgbx(rgbx, width, height, force_idr != 0, out) {
        Ok((written, is_key)) => {
            unsafe { out_is_key.write(u32::from(is_key)) };
            written as i64
        }
        Err(errno) => i64::from(errno),
    }
}

/// Scales one picture and queues it for `AVE`, which may be encoding the one before. Returns its
/// ticket once `SCALER0` no longer reads the source. Between polls the encoder is free, so the
/// older picture's finish runs beside this.
extern "C" fn video_handoff_submit(
    ctx: u64,
    phys_addr: u64,
    width: u32,
    height: u32,
    stride_bytes: u32,
    format: u32,
    frame_options: u32,
) -> i64 {
    let submitted = {
        let Some(_guard) = enter_resident(ctx, SUBMIT_ENTER_NS) else { return -i64::from(ENODEV) };
        // SAFETY: the guard exclusively holds the live resident encoder.
        let resident = unsafe { &mut *(ctx as usize as *mut ResidentVideo) };
        resident.submit(phys_addr, width, height, stride_bytes, format, frame_options & 1 != 0, frame_options >> 1)
    };
    let ticket = match submitted {
        Ok(ticket) => ticket,
        Err(errno) => return i64::from(errno),
    };
    let clock = FrameClock(media::Wait::arm(Engine::Scaler));
    loop {
        {
            let Some(_guard) = enter_resident(ctx, IN_FLIGHT_ENTER_NS) else { return -i64::from(ENODEV) };
            // SAFETY: as above, for this claim.
            let resident = unsafe { &mut *(ctx as usize as *mut ResidentVideo) };
            match resident.poll_scaled(ticket) {
                Ok(true) => return ticket as i64,
                Ok(false) => {}
                Err(errno) => return i64::from(errno),
            }
        }
        clock.wait(20_000);
    }
}

/// Waits for picture `ticket`, the oldest in flight, and copies its access unit to
/// `out_ptr[..out_cap]`. A null `out_ptr` discards it.
extern "C" fn video_handoff_finish(ctx: u64, ticket: u64, out_ptr: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64 {
    if !out_ptr.is_null() && (out_is_key.is_null() || out_cap == 0) {
        return -i64::from(EINVAL);
    }
    let clock = FrameClock(media::Wait::arm(Engine::Ave));
    loop {
        {
            let Some(_guard) = enter_resident(ctx, IN_FLIGHT_ENTER_NS) else { return -i64::from(ENODEV) };
            // SAFETY: the guard exclusively holds the live resident encoder until the end of this pass.
            let resident = unsafe { &mut *(ctx as usize as *mut ResidentVideo) };
            // SAFETY: the caller owns `out_ptr[..out_cap]` for the whole call.
            let out = (!out_ptr.is_null()).then(|| unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) });
            match resident.poll_encoded(ticket, out) {
                Ok(Some((written, is_key))) => {
                    if !out_is_key.is_null() {
                        // SAFETY: a non-null `out_is_key` is the caller's `u32`.
                        unsafe { out_is_key.write(u32::from(is_key)) };
                    }
                    return written as i64;
                }
                Ok(None) => {}
                Err(errno) => return i64::from(errno),
            }
        }
        clock.wait(20_000);
    }
}

/// Publishes the version 3 record beside the version 2 one the launch writes from the same
/// `handoff`, or removes the last boot's. Bound to the boot by the `AppleHandoff` already in the
/// store, as its reader is.
fn publish_v3(handoff: Option<AppleVideoHandoff>) {
    let key = APPLE_VIDEO_HANDOFF_V3_KEY.as_bytes();
    let written = boot_store::with_store(|s| {
        let Some(base) = handoff else {
            return if s.stat_kv(key)?.is_some() { s.delete_kv(key) } else { Ok(()) };
        };
        let mut raw = [0u8; APPLE_HANDOFF_BYTES];
        let len = s.get_kv(APPLE_HANDOFF_KEY.as_bytes(), &mut raw)?;
        let boot = raw.get(..len).and_then(|raw| AppleHandoff::from_bytes(raw).ok()).ok_or(HalError::Unsupported)?;
        let record = AppleVideoHandoffV3 {
            base,
            submit_fn: video_handoff_submit as *const () as usize as u64,
            finish_fn: video_handoff_finish as *const () as usize as u64,
            slots: VIDEO_SLOTS as u32,
        };
        s.put_kv(key, &record.encode(boot.crc()))
    });
    match written {
        Ok(()) if handoff.is_some() => vlog!("[video] wrote {APPLE_VIDEO_HANDOFF_V3_KEY}: {VIDEO_SLOTS} overlapped slots"),
        Ok(()) => {}
        Err(e) => vlog!("[video] {APPLE_VIDEO_HANDOFF_V3_KEY} not updated: {e:?}"),
    }
}

/// [`open_resident_encoder`], with its version 3 record published or the last boot's removed.
pub(super) fn open_resident_pipeline(
    chip: u16,
    reserved: &[DtbMemRegion],
    codec: AveCodec,
    width: u32,
    height: u32,
    fps: u32,
    nominal_kbps: u32,
) -> Result<AppleVideoHandoff, String> {
    let opened = open_resident_encoder(chip, reserved, codec, width, height, fps, nominal_kbps);
    publish_v3(opened.as_ref().ok().copied());
    opened
}

/// Opens the resident `SCALER0 + AVE` encoder for `width x height @ fps`, keeps it pinned on
/// the kernel heap for the lifetime of `makepad-relax`, and returns its `MKPVID01` handoff for
/// `/sys/apple-video-handoff`, through which `makepad-os-relax-host::apple_video_bridge`
/// registers `KIND_APPLE_AVE = 7` on `hwenc_bridge`.
fn open_resident_encoder(
    chip: u16,
    reserved: &[DtbMemRegion],
    codec: AveCodec,
    width: u32,
    height: u32,
    fps: u32,
    nominal_kbps: u32,
) -> Result<AppleVideoHandoff, String> {
    let adt = find_adt(reserved).ok_or_else(|| String::from("ADT not found in reserved RAM"))?;
    let graph: AdtMediaGraph = adt
        .media_graph()
        .map_err(|e| format!("ADT media_graph parse error: {e:?}"))?;
    let (Some(scaler), Some(ave)) = (graph.scalers[0], graph.ave) else {
        return Err(String::from("SCALER0 or AVE absent in ADT"));
    };
    let t0 = timer::monotonic_ns();
    let opening = RESIDENT_VIDEO_CTX.begin_open().ok_or("resident encoder unavailable")?;
    let cfg = match codec {
        AveCodec::Hevc => AveSessionConfig::desklink_hevc(width, height, fps, nominal_kbps),
        AveCodec::H264 => AveSessionConfig::desklink_h264(width, height, fps, nominal_kbps),
    };
    let room = mm_heap::try_room::<ResidentVideo>().ok_or("no memory for the resident encoder")?;
    let pipe = AppleVideoPipeline::open_engines(chip, &scaler, &ave, cfg, 0)?;
    // PMP RTKit needs the boot ADT and is never shut down once started, so it comes up here.
    // Its video votes wait for the first frame.
    let pmp = if chip != 0x8132 {
        None
    } else {
        match ApplePmp::boot_from_adt(&adt, chip, &pipe.pmgr) {
            Ok(pmp) => Some(pmp),
            Err(e) => {
                vlog!("[video] PMP unavailable, encoding at boot clocks: {e}");
                None
            }
        }
    };
    let open_ms = timer::monotonic_ns().saturating_sub(t0) / 1_000_000;
    let pool_mib = pipe.layout.total_pool_bytes() >> 20;
    let parameter_sets = pipe.sps_pps().len();
    // The allocation stays private until `publish` below; only `quiesce_resident_pipeline` frees it.
    let has_pmp = pmp.is_some();
    let resident = Box::into_raw(Box::write(room, ResidentVideo { chip, scaler, ave, pipe: Some(pipe), recover: None, pmp }));
    let handoff = AppleVideoHandoff {
        chip_id: u32::from(chip),
        max_width: width,
        max_height: height,
        nominal_kbps,
        flags: APPLE_VIDEO_FLAG_ZERO_COPY | APPLE_VIDEO_FLAG_FRAME_BITRATE
            | if cfg.codec == AveCodec::Hevc { APPLE_VIDEO_FLAG_HEVC } else { 0 },
        ctx: resident as usize as u64,
        is_healthy_fn: video_handoff_is_healthy as *const () as usize as u64,
        encode_dma_surface_fn: video_handoff_encode_dma as *const () as usize as u64,
        encode_rgbx_fn: video_handoff_encode_rgbx as *const () as usize as u64,
    };
    if media::register(&scaler.irqs[..scaler.irq_count as usize], &ave.irqs[..ave.irq_count as usize]) {
        vlog!("[video] AIC media interrupts ready");
    }
    vlog!(
        "[video] resident SCALER0+AVE {:?} ready in {open_ms} ms: {width}x{height}@{fps} {nominal_kbps}kbps pool={pool_mib}MiB parameter_sets={parameter_sets}B",
        cfg.codec,
    );
    opening.publish(resident as usize);
    if has_pmp {
        RESIDENT_PMP_CTX.store(resident as usize, core::sync::atomic::Ordering::Release);
    }
    Ok(handoff)
}

/// When [`service_resident_pmp`] has rail votes to withdraw, unless a frame comes first. `None`
/// while there is nothing to release.
pub(super) fn rail_release_ns() -> Option<u64> { VIDEO_IDLE.deadline() }

/// Withdraws the video votes of an encoder idle for a second and, when `pump`, answers PMP's
/// queued RTKit messages, so its outbox does not fill between frames. A no-op without a resident
/// PMP, a busy encoder or a detached link. Never waits. Every other call costs one clock read.
pub(super) fn service_resident_pmp(pump: bool) {
    if !pump && !VIDEO_IDLE.due(timer::monotonic_ns()) {
        return;
    }
    let ctx = RESIDENT_PMP_CTX.load(core::sync::atomic::Ordering::Acquire);
    SERVICE_HOLD.with(|| RESIDENT_VIDEO_CTX.enter(ctx as u64), |_guard| {
        // SAFETY: the claim excludes encodes and shutdown, and `ctx` equals the published pointer.
        let resident = unsafe { &mut *(ctx as *mut ResidentVideo) };
        if let Some(pmp) = resident.pmp.as_mut() {
            pmp.service_mbox();
            if pump {
                pmp.log_released();
            }
        }
        if pump {
            resident.reap_unclaimed(timer::monotonic_ns());
        }
        resident.release_if_idle();
    });
    encoder_freed();
}

/// The rail votes of an idle encoder are due to go, or on their way: PMP answers within a few passes.
pub(super) fn pmp_has_pending_release() -> bool {
    RESIDENT_PMP_CTX.load(core::sync::atomic::Ordering::Acquire) != 0 && VIDEO_IDLE.due(timer::monotonic_ns())
}

pub(super) fn drain_resident_calls() {
    RESIDENT_VIDEO_CTX.drain();
}

/// Cleanly halts the resident `AVE` firmware and powers down `SCALER0 + AVE` before rebooting,
/// then releases the PMP's video votes.
pub(super) fn quiesce_resident_pipeline() {
    RESIDENT_PMP_CTX.store(0, core::sync::atomic::Ordering::Release);
    let ptr = RESIDENT_VIDEO_CTX.take();
    if ptr == 0 {
        return;
    }
    // SAFETY: `ptr` was allocated via `Box::into_raw` in `open_resident_pipeline`; taking it once
    // on reboot guarantees exclusive ownership for shutdown.
    let resident = unsafe { Box::from_raw(ptr as *mut ResidentVideo) };
    if let Err(e) = resident.shutdown() {
        vlog!("[video] resident SCALER0+AVE shutdown warning: {e}");
    } else {
        vlog!("[video] resident SCALER0+AVE quiesced cleanly");
    }
}

/// Fills an arbitrary-resolution linear BGRA8888 DMA buffer with 8 full-height vertical color bars.
#[cfg(feature = "video-selftest")]
fn fill_bgra_bars_wide(buf: &AppleDmaBuf, w: usize, h: usize, stride: usize, frame_idx: usize) {
    let mut row = alloc::vec![0u8; w * 4];
    for x in 0..w {
        let bar = (((x + frame_idx * 32) * 8) / w) & 7;
        let r = if (bar & 1) != 0 { 220u8 } else { 24u8 };
        let g = if (bar & 2) != 0 { 220u8 } else { 24u8 };
        let b = if (bar & 4) != 0 { 220u8 } else { 24u8 };
        row[x * 4] = b;
        row[x * 4 + 1] = g;
        row[x * 4 + 2] = r;
        row[x * 4 + 3] = 255;
    }
    for y in 0..h {
        buf.write(y * stride, &row);
    }
}

#[cfg(feature = "video-selftest")]
fn fmt_fps_x10(avg_us: u64) -> (u64, u64) {
    let x10 = if avg_us > 0 { 10_000_000 / avg_us } else { 0 };
    (x10 / 10, x10 % 10)
}

#[cfg(feature = "video-selftest")]
fn flush_usb(pump: &mut dyn FnMut(), ms: u64) {
    let start = timer::monotonic_ns();
    while timer::monotonic_ns().saturating_sub(start) < ms * 1_000_000 {
        pump();
        timer::delay_us(200);
    }
}

#[cfg(feature = "video-selftest")]
#[path = "../../../../../../drivers/apple/ave/desklink_hevc.rs"]
mod desklink_hevc_test;

/// Exercise cold start, a bitrate change, a DeskLink reconnect and two resizes through the
/// resident encoder at the panel size.
#[cfg(feature = "video-selftest")]
fn verify_hevc_scanout(chip: u16, graph: &AdtMediaGraph) -> Result<(), String> {
    let (w, h) = (3840, 2400);
    let stride = w * 4;
    let (Some(scaler), Some(ave)) = (graph.scalers[0], graph.ave) else {
        return Err(String::from("SCALER0 or AVE absent in ADT"));
    };
    let cfg = AveSessionConfig::desklink_hevc(w, h, 120, 35_000);
    let pipe = AppleVideoPipeline::open_engines(chip, &scaler, &ave, cfg, 0)?;
    let mut out = alloc::vec![0u8; pipe.layout.coded_data_slot_bytes() as usize + pipe.param_sets_len];
    let mut resident = ResidentVideo { chip, scaler, ave, pipe: Some(pipe), recover: None, pmp: None };
    let mut dma = AppleDma;
    let scanout = match dma.alloc((stride * h) as usize, false) {
        Ok(buf) => buf,
        Err(e) => { resident.shutdown()?; return Err(format!("allocate HEVC test scanout: {e:?}")); }
    };
    fill_bgra_bars_wide(&scanout, w as usize, h as usize, stride as usize, 0);
    // A new size reopens the session, whose first frame is an IDR after fresh parameter sets.
    let frames = [(w, h, 35_000, true, true), (w, h, 24_000, false, false), (w, h, 24_000, true, true),
        (1920, 1200, 24_000, false, true), (w, h, 24_000, false, true)];
    let encoded = (|| {
        for (frame, (fw, fh, kbps, force, key)) in frames.into_iter().enumerate() {
            let encoded = resident.encode_dma_surface(scanout.bus(), fw, fh, stride, FORMAT_BGRA8888, force, kbps, &mut out);
            let Some(pipe) = resident.pipe.as_ref() else {
                return Err(format!("{fw}x{fh} HEVC frame {frame}: no session after {encoded:?}"));
            };
            let (bytes, is_key) = encoded.map_err(|errno| {
                pipe.dump_fw_diag("HEVC scanout");
                format!("{fw}x{fh} HEVC frame {frame} returned {errno}")
            })?;
            let au = &out[..bytes];
            let has_idr = au.windows(5).any(|n| n[..4] == [0, 0, 0, 1] && matches!((n[4] >> 1) & 63, 19 | 20));
            if (pipe.cfg.width, pipe.cfg.height) != (fw, fh) || has_idr != key || is_key != key
                || (key && !au.starts_with(pipe.param_sets()))
            {
                return Err(format!("{fw}x{fh} HEVC frame {frame}: idr={has_idr} is_key={is_key}"));
            }
        }
        Ok(())
    })();
    let stopped = resident.shutdown();
    dma.free(scanout);
    encoded.and(stopped)
}

/// Gate V6: Full 4K (`3840×2160 @ 120 FPS, 40 Mbps`) **H.265 / HEVC (`codec = 2`, `§9.16`)**
/// zero-copy `BGRA8888 → SCALER0 || AVE` overlap benchmark before AND after safe **`PMP` RTKit
/// `VENC-AVE-VMAX` + `MSR-SOC-VMAX` (`§9.17`)** DVFS boost, plus compact 4K HEVC IDR hex dump
/// for offline macOS VideoToolbox pixel-exact decode verification and a direct VMAX 4K H.264
/// comparison on the same booted `AVE` firmware.
#[cfg(feature = "video-selftest")]
fn run_4k_hevc_vmax_gate(
    chip: u16,
    adt: &AdtView<'_>,
    graph: &AdtMediaGraph,
    pump: &mut dyn FnMut(),
) -> Result<(), String> {
    desklink_hevc_test::desklink_hevc_3840x2400()?;
    verify_hevc_scanout(chip, graph)?;
    vlog!("[video] 3840x2400 HEVC first IDR, bitrate change and reconnect IDR passed");
    const W: u32 = 3840;
    const H: u32 = 2160;
    const STRIDE: u32 = W * 4; // 15,360 B (64-B aligned linear AGX scanout)
    const FPS: u32 = 120;
    const KBPS: u32 = 40_000;

    let bgra_bytes = (STRIDE as usize) * (H as usize);
    let mut dma = AppleDma;
    let scanout = dma.alloc(bgra_bytes, false).map_err(|e| format!("alloc 4K BGRA scanout: {e:?}"))?;
    fill_bgra_bars_wide(&scanout, W as usize, H as usize, STRIDE as usize, 0);

    // Reserve enough working pool for both WPP 4K HEVC (`~112 MiB`) and VMAX 4K H.264 (`109.1 MiB`).
    let min_pool = AveStartAvcLayout::for_resolution(W, H)
        .internal_pool_bytes()
        .max(AveStartHevcLayout::for_resolution(W, H).internal_pool_bytes());
    let cfg_hevc = AveSessionConfig::desklink_hevc(W, H, FPS, KBPS)
        .with_tuning(AveThroughputMode::Normal, true, 0);

    let t_open = timer::monotonic_ns();
    let mut pipe = match AppleVideoPipeline::open_with_config_and_pool(chip, graph, cfg_hevc, min_pool) {
        Ok(p) => p,
        Err(e) => {
            dma.free(scanout);
            return Err(e);
        }
    };
    let open_us = timer::monotonic_ns().saturating_sub(t_open) / 1000;
    let healthy = pipe.is_healthy();
    vlog!(
        "[video] V6 4K HEVC OPEN PASS in {open_us}us: hevc_pool={:#x} bs_slot={:#x} codec={:?} healthy={healthy} VPS+SPS+PPS ({} B)={:02x?}",
        pipe.layout.total_pool_bytes(),
        pipe.layout.coded_data_slot_bytes(),
        pipe.cfg.codec,
        pipe.param_sets().len(),
        pipe.param_sets(),
    );
    flush_usb(pump, 60);

    let mut out = alloc::vec![0u8; 4 * 1024 * 1024];

    // 1. Frame #0 (forced 4K HEVC IDR).
    let mut is_key0 = 0u32;
    let t0 = timer::monotonic_ns();
    let rc0 = match pipe.encode_dma_surface(scanout.bus(), W, H, STRIDE, FORMAT_BGRA8888, true, 0, &mut out) {
        Ok((written, is_key, _, _)) => {
            is_key0 = u32::from(is_key);
            written as i64
        }
        Err(errno) => i64::from(errno),
    };
    let dt0_us = timer::monotonic_ns().saturating_sub(t0) / 1000;
    if rc0 <= 0 {
        pipe.dump_fw_diag("4K_HEVC_F0");
        let _ = pipe.shutdown();
        flush_usb(pump, 80);
        // Still exercise safe `PMP` RTKit + `VENC-AVE-VMAX` + `MSR-SOC-VMAX` on a fresh 4K H.264
        // session so every hardware run validates DVFS boost end-to-end!
        let _ = apple_wdt::arm_recovery(WDT_SECS);
        let pmgr = KernelPmgrBus::new();
        match ApplePmp::boot_from_adt(adt, chip, &pmgr) {
            Ok(mut pmp) => {
                pmp.boost_video_vmax();
                let cfg_h264 = AveSessionConfig::desklink_h264(W, H, FPS, KBPS)
                    .with_tuning(AveThroughputMode::Ultra1, true, 0);
                if let Ok(mut p264) = AppleVideoPipeline::open_with_config_and_pool(chip, graph, cfg_h264, min_pool) {
                    if let Ok((_, _, sc_us, av_us)) = p264.encode_dma_surface(scanout.bus(), W, H, STRIDE, FORMAT_BGRA8888, false, 0, &mut out) {
                        vlog!("[video] V6 VMAX(SOC=2) 4K H.264 SERIAL: scaler={sc_us}us ave={av_us}us");
                    }
                    if let Ok((avg_us, min_us, max_us, bs)) = p264.encode_dma_overlapped_burst(scanout.bus(), STRIDE, FORMAT_BGRA8888, 10, &mut out) {
                        let (fi, ff) = fmt_fps_x10(avg_us);
                        vlog!("[video] V6 VMAX(SOC=2) 4K H.264 OVERLAP (Ultra1=7, 10f): avg={avg_us}us min={min_us}us max={max_us}us (~{fi}.{ff} FPS) bs={bs}B");
                    }
                    flush_usb(pump, 40);
                    pmp.boost_video_vovd();
                    if let Ok((_, _, sc_us, av_us)) = p264.encode_dma_surface(scanout.bus(), W, H, STRIDE, FORMAT_BGRA8888, false, 0, &mut out) {
                        vlog!("[video] V6 VOVD(SOC=3) 4K H.264 SERIAL: scaler={sc_us}us ave={av_us}us");
                    }
                    if let Ok((avg_us, min_us, max_us, bs)) = p264.encode_dma_overlapped_burst(scanout.bus(), STRIDE, FORMAT_BGRA8888, 10, &mut out) {
                        let (fi, ff) = fmt_fps_x10(avg_us);
                        vlog!("[video] V6 VOVD(SOC=3) 4K H.264 OVERLAP (Ultra1=7, 10f): avg={avg_us}us min={min_us}us max={max_us}us (~{fi}.{ff} FPS) bs={bs}B");
                    }
                    let _ = p264.shutdown();
                }
                drop(pmp);
            }
            Err(e) => vlog!("[video] V6 PMP fallback error: {e}"),
        }
        dma.free(scanout);
        return Err(format!("4K HEVC Frame #0 encode failed rc={rc0}"));
    }
    let idr_len = rc0 as usize;
    vlog!(
        "[video] V6 4K HEVC Frame #0 (IDR): bytes={idr_len} is_key={is_key0} total_dt={dt0_us}us head={:02x?}",
        &out[..idr_len.min(32)],
    );
    if idr_len <= 8192 {
        let mut line = String::with_capacity(280);
        let mut off = 0usize;
        while off < idr_len {
            let end = (off + 128).min(idr_len);
            line.clear();
            for &b in &out[off..end] {
                let _ = write!(line, "{b:02x}");
            }
            vlog!("[video] V6 4K_HEVC_IDR[{off}..{end}]: {line}");
            off = end;
            if (off & 0x7ff) == 0 {
                flush_usb(pump, 15);
            }
        }
    }
    flush_usb(pump, 100);

    // 2. Boot-clock 4K HEVC serial split (`SCALER0` vs `AVE`) + Frame #1 P-frame verification.
    let mut sum_sc = 0u64;
    let mut sum_av = 0u64;
    let ts_base = timer::monotonic_ns();
    for f in 0..4u32 {
        let (n, _, sc_us, av_us) = match pipe.encode_dma_surface(
            scanout.bus(),
            W,
            H,
            STRIDE,
            FORMAT_BGRA8888,
            false,
            0,
            &mut out,
        ) {
            Ok(v) => v,
            Err(e) => {
                pipe.dump_fw_diag("4K_HEVC_SER");
                let _ = pipe.shutdown();
                dma.free(scanout);
                return Err(format!("4K HEVC serial frame #{f} failed errno={e}"));
            }
        };
        sum_sc += sc_us;
        sum_av += av_us;
        if f == 0 {
            vlog!(
                "[video] V6 4K HEVC Frame #1 (P, Normal=3): bytes={n} scaler={sc_us}us ave={av_us}us head={:02x?}",
                &out[..n.min(24)],
            );
        }
    }
    let avg_ser = timer::monotonic_ns().saturating_sub(ts_base) / 4_000;
    let (sf_i, sf_f) = fmt_fps_x10(avg_ser);
    vlog!(
        "[video] V6 BOOT 4K HEVC SERIAL (Normal=3, LA={}): avg_scaler={}us avg_ave={}us avg_total={avg_ser}us (~{sf_i}.{sf_f} FPS)",
        cfg_hevc.max_lookahead,
        sum_sc / 4,
        sum_av / 4,
    );

    // 3. Boot-clock 4K HEVC `SCALER0 || AVE` overlap sweep (`Normal=3 -> Turbo=5 -> Ultra=6 -> Ultra1=7`).
    for &(label, mode, frames) in &[
        ("Normal=3", AveThroughputMode::Normal, 5u32),
        ("Turbo=5", AveThroughputMode::Turbo, 5u32),
        ("Ultra=6", AveThroughputMode::Ultra, 5u32),
        ("Ultra1=7", AveThroughputMode::Ultra1, 10u32),
    ] {
        pipe.set_throughput_mode(mode);
        match pipe.encode_dma_overlapped_burst(scanout.bus(), STRIDE, FORMAT_BGRA8888, frames, &mut out) {
            Ok((avg_us, min_us, max_us, bs)) => {
                let (fi, ff) = fmt_fps_x10(avg_us);
                vlog!(
                    "[video] V6 BOOT 4K HEVC OVERLAP ({label}, {frames}f): avg={avg_us}us min={min_us}us max={max_us}us (~{fi}.{ff} FPS) bs={bs}B",
                );
            }
            Err(e) => {
                vlog!("[video] V6 BOOT 4K HEVC ({label}) FAILED errno={e}");
                break;
            }
        }
    }

    // 4. Safe `PMP` RTKit bring-up + `VENC-AVE-VMAX` + `MSR-SOC-VMAX` (`§9.17`) under fresh 30 s WDT!
    // Drain all 4K HEVC logs over USB BEFORE touching PMP so nothing is ever lost.
    flush_usb(pump, 120);
    let _ = apple_wdt::arm_recovery(WDT_SECS);
    let mut live_pmp = match ApplePmp::boot_from_adt(adt, chip, &pipe.pmgr) {
        Ok(mut pmp) => {
            flush_usb(pump, 40);
            pmp.boost_video_vmax();
            flush_usb(pump, 40);
            Some(pmp)
        }
        Err(e) => {
            vlog!("[video] V6 PMP VMAX skipped/failed: {e}");
            flush_usb(pump, 40);
            None
        }
    };

    if live_pmp.is_some() && pipe.is_healthy() {
        // 5a. VMAX 4K HEVC serial split (proves BOTH `MSR-SOC-VMAX` & `VENC-AVE-VMAX`!).
        pipe.set_throughput_mode(AveThroughputMode::Ultra1);
        let (mut vsc, mut vav) = (0u64, 0u64);
        let mut ok_ser = true;
        for _ in 0..4u32 {
            match pipe.encode_dma_surface(scanout.bus(), W, H, STRIDE, FORMAT_BGRA8888, false, 0, &mut out) {
                Ok((_, _, sc_us, av_us)) => {
                    vsc += sc_us;
                    vav += av_us;
                }
                Err(e) => {
                    vlog!("[video] V6 VMAX 4K HEVC serial FAILED errno={e}");
                    ok_ser = false;
                    break;
                }
            }
        }
        if ok_ser {
            vlog!(
                "[video] V6 VMAX 4K HEVC SERIAL (Ultra1=7): avg_scaler={}us avg_ave={}us",
                vsc / 4,
                vav / 4,
            );
        }

        // 5b. VMAX (SOC=2) 4K HEVC `SCALER0 || AVE` overlapped 10-frame hero burst!
        match pipe.encode_dma_overlapped_burst(scanout.bus(), STRIDE, FORMAT_BGRA8888, 10, &mut out) {
            Ok((avg_us, min_us, max_us, bs)) => {
                let (fi, ff) = fmt_fps_x10(avg_us);
                vlog!(
                    "[video] V6 VMAX(SOC=2) 4K HEVC OVERLAP (Ultra1=7, 10f): avg={avg_us}us min={min_us}us max={max_us}us (~{fi}.{ff} FPS) bs={bs}B",
                );
            }
            Err(e) => vlog!("[video] V6 VMAX 4K HEVC OVERLAP FAILED errno={e}"),
        }

        // 5b2. VOVD (SOC=3, 790 mV) 4K HEVC `SCALER0 || AVE` overlapped 10-frame hero burst!
        if let Some(pmp) = live_pmp.as_mut() {
            pmp.boost_video_vovd();
            flush_usb(pump, 30);
            if let Ok((_, _, sc_us, av_us)) = pipe.encode_dma_surface(scanout.bus(), W, H, STRIDE, FORMAT_BGRA8888, false, 0, &mut out) {
                vlog!("[video] V6 VOVD(SOC=3) 4K HEVC SERIAL (Ultra1=7, LA=0): scaler={sc_us}us ave={av_us}us");
            }
            match pipe.encode_dma_overlapped_burst(scanout.bus(), STRIDE, FORMAT_BGRA8888, 10, &mut out) {
                Ok((avg_us, min_us, max_us, bs)) => {
                    let (fi, ff) = fmt_fps_x10(avg_us);
                    vlog!(
                        "[video] V6 VOVD(SOC=3) 4K HEVC OVERLAP (Ultra1=7, LA=0, 10f): avg={avg_us}us min={min_us}us max={max_us}us (~{fi}.{ff} FPS) bs={bs}B",
                    );
                }
                Err(e) => vlog!("[video] V6 VOVD 4K HEVC OVERLAP FAILED errno={e}"),
            }
        }

        // 5c. Direct apples-to-apples VOVD 4K H.264 (`reopen_session` on same booted AVE firmware).
        let cfg_h264 = AveSessionConfig::desklink_h264(W, H, FPS, KBPS)
            .with_tuning(AveThroughputMode::Ultra1, true, 0);
        match pipe.reopen_session(cfg_h264) {
            Ok(()) => match pipe.encode_dma_overlapped_burst(scanout.bus(), STRIDE, FORMAT_BGRA8888, 10, &mut out) {
                Ok((avg_us, min_us, max_us, bs)) => {
                    let (fi, ff) = fmt_fps_x10(avg_us);
                    vlog!(
                        "[video] V6 VOVD(SOC=3) 4K H.264 OVERLAP (Ultra1=7, 10f): avg={avg_us}us min={min_us}us max={max_us}us (~{fi}.{ff} FPS) bs={bs}B",
                    );
                }
                Err(e) => vlog!("[video] V6 VOVD 4K H.264 OVERLAP FAILED errno={e}"),
            },
            Err(e) => vlog!("[video] V6 reopen VOVD 4K H.264 FAILED: {e}"),
        }
    }

    // Shut down `AVE` + `SCALER0` cleanly BEFORE dropping PMP `VMAX` votes.
    let sd_res = pipe.shutdown();
    drop(live_pmp);
    dma.free(scanout);
    sd_res
}

/// Runs the one-shot bare-metal hardware video engine bring-up & self-test (`SCALER0`, `AVE`, `AVD`)
/// under a 30 s hardware recovery watchdog guard.
#[cfg(feature = "video-selftest")]
pub struct VideoSelftest {
    chip: u16,
    reserved: Vec<DtbMemRegion>,
    done: bool,
}

#[cfg(feature = "video-selftest")]
impl VideoSelftest {
    pub fn new(chip: u16, reserved: &[DtbMemRegion]) -> Self {
        Self { chip, reserved: reserved.to_vec(), done: false }
    }

    /// Runs once the host console is reachable so all `[video]` lines stream live over USB-C
    /// `MAKEPAD1`. Returns `true` to hold GPU bring-up idle during the isolated video self-test.
    pub fn poll(&mut self, console_ready: bool, pump: &mut dyn FnMut()) -> bool {
        if self.done || !console_ready {
            return true;
        }
        self.done = true;
        // Drain early boot log over USB before starting hardware bring-up so live milestones stream immediately.
        flush_usb(pump, 200);
        let _ = apple_wdt::arm_recovery(WDT_SECS);
        let Some(adt) = find_adt(&self.reserved) else {
            vlog!("[video] ADT not found in reserved RAM; skipping video bring-up");
            let _ = apple_wdt::arm_recovery(WDT_SECS);
            return true;
        };
        let graph: AdtMediaGraph = match adt.media_graph() {
            Ok(g) => g,
            Err(e) => {
                vlog!("[video] ADT media_graph parse error: {e:?}");
                let _ = apple_wdt::arm_recovery(WDT_SECS);
                return true;
            }
        };
        vlog!(
            "[video] ADT media graph: chip={:#x} scalers={} ave={} avd={} jpegs={}",
            graph.chip_id,
            graph.scalers.iter().flatten().count(),
            graph.ave.is_some(),
            graph.avd.is_some(),
            graph.jpegs.iter().flatten().count(),
        );
        let pmgr = KernelPmgrBus::new();

        // Keep V1 + V6 output well under the 8 KiB USB CDC log ring so zero hex IDR lines wrap.
        let mut scaler_nv12: Option<AppleDmaBuf> = None;
        if let Some(scaler0) = graph.scalers[0] {
            match run_scaler0_gate(&scaler0, self.chip, &pmgr) {
                Ok(buf) => scaler_nv12 = Some(buf),
                Err(e) => vlog!("[video] V1 SCALER0 FAIL: {e}"),
            }
        }
        if let Some(buf) = scaler_nv12 {
            let mut dma = AppleDma;
            dma.free(buf);
        }
        flush_usb(pump, 60);

        // Gate V6: 4K (`3840×2160`) HEVC (`§9.16`) + `PMP` RTKit `VMAX` (`§9.17`) live proof!
        if graph.scalers[0].is_some() && graph.ave.is_some() {
            if let Err(e) = run_4k_hevc_vmax_gate(self.chip, &adt, &graph, pump) {
                vlog!("[video] V6 4K HEVC+VMAX FAIL: {e}");
            }
        }
        flush_usb(pump, 60);

        if let Some(avd) = graph.avd {
            if let Err(e) = run_avd_probe_gate(&avd, &pmgr) {
                vlog!("[video] V3 AVD PROBE FAIL: {e}");
            }
        }

        vlog!("[video] === BARE-METAL VIDEO SELFTEST COMPLETE ===");
        flush_usb(pump, 60);
        let _ = apple_wdt::arm_recovery(WDT_SECS);
        true
    }
}
