//! Bare-metal Apple Silicon Direct-AP `AVD v4` (`t8132`) hardware H.264 decoder engine,
//! `/sys/apple-avd-handoff` (`MKPAVD01`) C-ABI bridge for `makepad-relax`, and isolated
//! `avd-selftest` hardware verification gate.
//!
//! Written strictly against `docs/hw-specs/apple-m4-avd-decode.md`:
//! - Holds Cortex-M3 permanently in reset (`+0x10a_8008 = 0xe`) — zero M3 firmware, zero
//!   `APIODMA 5.0`, and only `dart-avd` `SID 0`.
//! - Maps only 5 compact MMIO sub-windows (128 KiB total instead of 20 MiB).
//! - Outputs cropped pitch-linear NV12 directly from `SWR` (`OUTPUT_FMT = 0x0030_003a`).
use super::super::{apple_aic::media::{self, Engine}, apple_mmu, mmu::phys_to_virt, sched_arm64, timer};
use super::apple_dma::{AppleDma, AppleDmaBuf, ResidentMedia};
use super::apple_hw::{self, Regs, TimerClock};
use super::apple_wdt;
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::String,
    vec::Vec,
};
#[cfg(feature = "avd-selftest")]
use alloc::vec;
#[cfg(feature = "avd-selftest")]
use apple_avd::bprobe::{count_mbs, ProbeCase, ProbePatch, COLOC_MB_BYTES, HW_INTRA_SLOT, PROBE_CASES, PROBE_H, PROBE_W};
use apple_avd::direct::{direct_submit_words_with_wait, int_status, AvdCmdStream, AVD_CH_MCTL, AVD_CTULAST, AVD_FAB_ACTIVE_GATE, AVD_FAB_LINK_ACTIVE};
use apple_avd::{
    build_h264_cmdbuf, direct_drain_axi, direct_idle, direct_init_avd_v4, direct_was_reset,
    init_avd_dart_direct, power_down_avd, power_up_and_reset_avd, AvdDpbSlotDvas, AvdError,
    AvdH264BufferLayout, AvdH264Parser, AvdH264SliceType, AvdOutputQueue, AvdSessionAddresses, AvdStreamRole,
    PreparedH264Picture, AVD_CH_AVP0,
};
use apple_dart::{layout::{t8020, t8110}, Dart, DartFault, DartGen, IoProt};
use core::cell::{Cell, RefCell};
use core::fmt::Write;
use makepad_os_apple_core::apple_adt::{AdtAvd, AdtMediaDart, AdtMediaGraph, AdtView};
use makepad_os_apple_core::apple_dart::{DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::PmgrBus;
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::drv::{DmaAlloc, DmaMem, Mmio};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::HalError;

macro_rules! alog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

const PAGE_16K: u64 = 16384;
const MAX_DART_TRADS: usize = 3;
const FRAME_TIMEOUT_NS: u64 = 500_000_000;
/// A `128x96` probe picture decodes in about 50 us.
#[cfg(feature = "avd-selftest")]
const PROBE_TIMEOUT_NS: u64 = 10_000_000;
/// Head of the VP->BE FIFO the probe clears before a picture and prints after it.
#[cfg(feature = "avd-selftest")]
const PROBE_FIFO_BYTES: usize = 96 * 4;
const MAX_CHUNK_BYTES: usize = 2 << 20;
/// IOVA window of one session: 17 DPB slots at 4K, each with its colocated-MV store, take 254 MiB.
const SESSION_IOVA_BYTES: u64 = 512 << 20;

const EIO: i32 = 5;
const ENOMEM: i32 = 12;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const EOPNOTSUPP: i32 = 95;

pub(super) use makepad_os_apple_core::video_handoff::APPLE_AVD_HANDOFF_KEY;
use makepad_os_apple_core::video_handoff::AppleAvdHandoff;

/// Codec IDs matching `relax_host::hwdec_bridge`.
const CODEC_H264: u32 = 1;
const CODEC_MASK_H264: u32 = 1 << 0;

/// C-ABI per-frame metadata returned by `decode_fn` / `flush_fn` (matches `apple_avd_bridge.rs`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AvdFrameMetaC {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    /// `0` = BT.601, `1` = BT.709, `2` = BT.2020.
    pub matrix: u32,
    /// `0` = Limited, `1` = Full.
    pub full_range: u32,
    /// Tightly-packed NV12 byte count (`width * height * 3 / 2`).
    pub nv12_bytes: u32,
    /// Hardware decode duration in microseconds.
    pub decode_us: u32,
}

#[cfg(feature = "avd-selftest")]
use makepad_os_core::crc32::crc32_ieee;

fn map_ram(pa: u64, len: u64) -> Option<u64> {
    if pa & (PAGE_16K - 1) != 0 || len == 0 {
        return None;
    }
    let direct =
        |at: u64| apple_mmu::translate(phys_to_virt(at)).is_some_and(|(found, _)| found == at);
    if direct(pa) && direct(pa + len.saturating_sub(PAGE_16K)) {
        Some(phys_to_virt(pa))
    } else {
        apple_mmu::map_mmio_16k(pa, len, PteFlags::KernelRw)
    }
}

fn find_adt(reserved: &[DtbMemRegion]) -> Option<AdtView<'static>> {
    reserved.iter().find_map(|r| {
        if r.base & (PAGE_16K - 1) != 0 || r.size < PAGE_16K {
            return None;
        }
        let head = map_ram(r.base, PAGE_16K)?;
        // SAFETY: one mapped boot-time reserved RAM page holding iBoot's read-only ADT.
        let first = unsafe { core::slice::from_raw_parts(head as *const u8, 40) };
        let count =
            |at: usize| u32::from_le_bytes([first[at], first[at + 1], first[at + 2], first[at + 3]]);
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
            // SAFETY: within the mapped reserved boot ADT span.
            let bytes =
                unsafe { core::slice::from_raw_parts(va as *const u8, (pages * PAGE_16K) as usize) };
            AdtView::parse(bytes).ok()
        })
    })
}

struct AvdPmgrBus {
    pages: RefCell<BTreeMap<u64, Regs>>,
}

impl AvdPmgrBus {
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

impl PmgrBus for AvdPmgrBus {
    fn read_u32(&self, pa: u64) -> Result<u32, HalError> {
        let (regs, off) = self.page_for(pa)?;
        regs.read(off).map_err(|_| HalError::Io)
    }

    fn write_u32(&self, pa: u64, val: u32) -> Result<(), HalError> {
        let (regs, off) = self.page_for(pa)?;
        regs.write(off, val).map_err(|_| HalError::Io)
    }
}

/// Five compact guarded MMIO sub-windows covering all Direct-AP `AVD v4` registers (128 KiB total).
#[derive(Clone, Copy)]
struct WindowedAvdMmio {
    fabric: Regs,  // +0x000_0000 .. +0x000_4000
    apiodma: Regs, // +0x107_0000 .. +0x107_4000
    m3_ctrl: Regs, // +0x10a_8000 .. +0x10a_c000
    vdec: Regs,    // +0x110_0000 .. +0x111_0000
    wrapper: Regs, // +0x140_0000 .. +0x140_4000
}

impl WindowedAvdMmio {
    fn map(base_pa: u64) -> Result<Self, String> {
        let map_w = |off: u64, len: u32, name: &str| {
            Regs::map(base_pa + off, len)
                .map_err(|e| format!("map AVD {name} {:#x}+{:#x}: {e}", base_pa, off))
        };
        Ok(Self {
            fabric: map_w(0x000_0000, 0x4000, "fabric")?,
            apiodma: map_w(0x107_0000, 0x4000, "apiodma")?,
            m3_ctrl: map_w(0x10a_8000, 0x4000, "m3_ctrl")?,
            vdec: map_w(0x110_0000, 0x1_0000, "vdec")?,
            wrapper: map_w(0x140_0000, 0x4000, "wrapper")?,
        })
    }

    #[inline]
    fn resolve(&self, off: u32) -> Option<(Regs, u32)> {
        if off < 0x000_4000 {
            Some((self.fabric, off))
        } else if (0x107_0000..0x107_4000).contains(&off) {
            Some((self.apiodma, off - 0x107_0000))
        } else if (0x10a_8000..0x10a_c000).contains(&off) {
            Some((self.m3_ctrl, off - 0x10a_8000))
        } else if (0x110_0000..0x111_0000).contains(&off) {
            Some((self.vdec, off - 0x110_0000))
        } else if (0x140_0000..0x140_4000).contains(&off) {
            Some((self.wrapper, off - 0x140_0000))
        } else {
            None
        }
    }
}

impl Mmio for WindowedAvdMmio {
    fn r8(&self, off: u32) -> u8 {
        self.resolve(off).map_or(u8::MAX, |(r, o)| r.r8(o))
    }
    fn r16(&self, off: u32) -> u16 {
        self.resolve(off).map_or(u16::MAX, |(r, o)| r.r16(o))
    }
    fn r32(&self, off: u32) -> u32 {
        self.resolve(off).map_or(u32::MAX, |(r, o)| r.r32(o))
    }
    fn r64(&self, off: u32) -> u64 {
        self.resolve(off).map_or(u64::MAX, |(r, o)| r.r64(o))
    }
    fn w8(&self, off: u32, v: u8) {
        if let Some((r, o)) = self.resolve(off) {
            r.w8(o, v);
        }
    }
    fn w16(&self, off: u32, v: u16) {
        if let Some((r, o)) = self.resolve(off) {
            r.w16(o, v);
        }
    }
    fn w32(&self, off: u32, v: u32) {
        if let Some((r, o)) = self.resolve(off) {
            r.w32(o, v);
        }
    }
    fn w64(&self, off: u32, v: u64) {
        if let Some((r, o)) = self.resolve(off) {
            r.w64(o, v);
        }
    }
}

#[derive(Clone, Copy)]
struct AvdDartMmio {
    trads: [Option<Regs>; MAX_DART_TRADS],
    count: usize,
}

impl AvdDartMmio {
    fn from_adt(desc: &AdtMediaDart) -> Result<Self, String> {
        let count = usize::from(desc.trad_count).min(MAX_DART_TRADS);
        if count == 0 {
            return Err(String::from("dart-avd has no TRAD regions"));
        }
        let mut trads = [None; MAX_DART_TRADS];
        for (i, slot) in trads.iter_mut().take(count).enumerate() {
            let reg = desc.trads[i].ok_or_else(|| format!("missing dart-avd TRAD[{i}]"))?;
            let map_len = (reg.size.min(0x4000)).max(0x2000) as u32;
            let regs = Regs::map(reg.base, map_len)
                .map_err(|e| format!("map dart-avd TRAD[{i}] {:#x}: {e}", reg.base))?;
            *slot = Some(regs);
        }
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

impl Mmio for AvdDartMmio {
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

struct AvdDart {
    dart: Dart<AvdDartMmio, AppleDma, TimerClock>,
    disabled: bool,
    quarantine: Vec<AppleDmaBuf>,
}

impl AvdDart {
    fn open(desc: &AdtMediaDart, chip: u16) -> Result<Self, String> {
        let mmio = AvdDartMmio::from_adt(desc)?;
        let gen = match chip {
            0x8103 => DartGen::T8020,
            0x6000..=0x6002 => DartGen::T6000,
            _ => DartGen::T8110,
        };
        let dart = Dart::new(mmio, AppleDma, TimerClock, gen)
            .map_err(|e| format!("dart-avd Dart::new: {e:?}"))?;
        Ok(Self { dart, disabled: false, quarantine: Vec::new() })
    }

    fn take_fault(&self) -> Option<DartFault> {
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

    /// Reclaim only after the hardware has acknowledged all invalidations.
    fn release(&mut self, iova: u64, len: usize, chunks: Vec<AppleDmaBuf>) {
        if !self.disabled && (self.unmap_range(0, iova, len).is_err() || self.dart.invalidate_all().is_err()) {
            alog!("[avd] unmap {iova:#x}+{len:#x} failed, pinning DMA until stream disable");
            self.quarantine.extend(chunks);
            return;
        }
        for buf in chunks {
            AppleDma.free(buf);
        }
    }

    fn disable_main(&mut self) -> Result<(), HalError> {
        if !self.disabled {
            self.dart.disable(u16::from(AvdStreamRole::Main as u8))?;
            self.disabled = true;
        }
        for buf in self.quarantine.drain(..) {
            AppleDma.free(buf);
        }
        Ok(())
    }
}

impl DartStreamMapper for AvdDart {
    fn map_range(
        &mut self,
        sid: u8,
        iova: u64,
        pa: u64,
        len: usize,
        read: bool,
        write: bool,
    ) -> Result<(), HalError> {
        if !self.quarantine.is_empty() || self.disabled {
            return Err(HalError::Io);
        }
        self.dart
            .map_iova(u16::from(sid), iova, pa, len as u64, IoProt { read, write })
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

/// Contiguous `SID 0` IOVA region backed by buddy-friendly (`<= 2 MiB`) 16 KiB-aligned DMA chunks.
struct MappedDmaSpan {
    iova: u64,
    len: usize,
    chunks: Vec<AppleDmaBuf>,
}

impl MappedDmaSpan {
    /// Placeholder span that owns no memory (a span being replaced).
    const fn unmapped(iova: u64) -> Self {
        Self { iova, len: 0, chunks: Vec::new() }
    }

    fn alloc_and_map(
        dart: &mut AvdDart,
        alloc: &mut IovaAllocator,
        total_bytes: usize,
    ) -> Result<Self, i32> {
        let len = total_bytes.max(PAGE_16K as usize).next_multiple_of(PAGE_16K as usize);
        let iova = alloc.alloc(len).map_err(|_| -ENOMEM)?;
        let mut dma = AppleDma;
        let mut chunks = Vec::new();
        let mut mapped = 0usize;
        while mapped < len {
            let rem = len - mapped;
            let want = rem.min(MAX_CHUNK_BYTES);
            // Pick largest power-of-two chunk <= want (at least 16 KiB) to avoid buddy waste.
            let mut chunk_bytes = PAGE_16K as usize;
            while chunk_bytes * 2 <= want {
                chunk_bytes *= 2;
            }
            let buf = match dma.alloc(chunk_bytes, false) {
                Ok(b) => b,
                Err(_) => {
                    if mapped > 0 {
                        dart.release(iova, mapped, chunks);
                    }
                    return Err(-ENOMEM);
                }
            };
            let take = buf.len().min(rem);
            if let Err(e) = dart.map_range(0, iova + mapped as u64, buf.bus(), take, true, true) {
                if e == HalError::Io {
                    dart.quarantine.push(buf);
                } else {
                    dma.free(buf);
                }
                if mapped > 0 {
                    dart.release(iova, mapped, chunks);
                }
                return Err(-EIO);
            }
            mapped += take;
            chunks.push(buf);
        }
        Ok(Self { iova, len, chunks })
    }

    fn write_at(&self, mut off: usize, mut src: &[u8]) {
        for c in &self.chunks {
            if src.is_empty() {
                break;
            }
            if off >= c.len() {
                off -= c.len();
                continue;
            }
            let take = (c.len() - off).min(src.len());
            c.write(off, &src[..take]);
            src = &src[take..];
            off = 0;
        }
    }

    fn read_at(&self, mut off: usize, mut dst: &mut [u8]) {
        for c in &self.chunks {
            if dst.is_empty() {
                break;
            }
            if off >= c.len() {
                off -= c.len();
                continue;
            }
            let take = (c.len() - off).min(dst.len());
            c.read(off, &mut dst[..take]);
            dst = &mut dst[take..];
            off = 0;
        }
    }

    fn free(self, dart: &mut AvdDart) {
        if self.chunks.is_empty() {
            return;
        }
        dart.release(self.iova, self.len, self.chunks);
    }
}

struct AvdH264SessionBuffers {
    layout: AvdH264BufferLayout,
    work_span: MappedDmaSpan,
    vp_fifo_dva: u64,
    scratch_pipe0_dva: u64,
    scratch_a_dva: u64,
    scratch_b_dva: u64,
    scratch_c_dva: u64,
    scratch_d_dva: u64,
    coloc_a_dva: u64,
    dpb_spans: Vec<MappedDmaSpan>,
    dpb_dvas: Vec<AvdDpbSlotDvas>,
    out_span: MappedDmaSpan,
    out_y_dva: u64,
    out_uv_dva: u64,
    out_uv_off: usize,
    /// Allocator state just before `bs_span`: the session window's last allocation, so the
    /// bitstream span can grow in place up to the window end.
    bs_iova: IovaAllocator,
    bs_span: MappedDmaSpan,
}

impl AvdH264SessionBuffers {
    fn allocate(
        dart: &mut AvdDart,
        iova_base: u64,
        iova_size: u64,
        width: u32,
        height: u32,
        dpb_slots: usize,
    ) -> Result<Self, i32> {
        let layout = AvdH264BufferLayout::compute(width, height, dpb_slots).map_err(|_| -EINVAL)?;
        let mut alloc = IovaAllocator::new(iova_base, iova_size);

        let work_bytes = layout.vp_fifo_bytes
            + layout.scratch_pipe0_bytes
            + layout.scratch_a_bytes
            + layout.scratch_b_bytes
            + layout.scratch_c_bytes
            + layout.scratch_d_bytes
            + layout.coloc_a_bytes;
        let work_span = MappedDmaSpan::alloc_and_map(dart, &mut alloc, work_bytes)?;
        let mut off = 0u64;
        let mut carve = |sz: usize| -> u64 {
            let dva = work_span.iova + off;
            off += sz as u64;
            dva
        };
        let vp_fifo_dva = carve(layout.vp_fifo_bytes);
        let scratch_pipe0_dva = carve(layout.scratch_pipe0_bytes);
        let scratch_a_dva = carve(layout.scratch_a_bytes);
        let scratch_b_dva = carve(layout.scratch_b_bytes);
        let scratch_c_dva = carve(layout.scratch_c_bytes);
        let scratch_d_dva = carve(layout.scratch_d_bytes);
        let coloc_a_dva = carve(layout.coloc_a_bytes);

        let mut dpb_spans = Vec::with_capacity(dpb_slots);
        let mut dpb_dvas = Vec::with_capacity(dpb_slots);
        for _ in 0..dpb_slots {
            match MappedDmaSpan::alloc_and_map(dart, &mut alloc, layout.dpb_slot_span_bytes()) {
                Ok(span) => {
                    dpb_dvas.push(AvdDpbSlotDvas::from_contiguous(span.iova, &layout));
                    dpb_spans.push(span);
                }
                Err(e) => {
                    work_span.free(dart);
                    for s in dpb_spans {
                        s.free(dart);
                    }
                    return Err(e);
                }
            }
        }

        let out_span =
            match MappedDmaSpan::alloc_and_map(dart, &mut alloc, layout.out_y_bytes + layout.out_uv_bytes)
            {
                Ok(s) => s,
                Err(e) => {
                    work_span.free(dart);
                    for s in dpb_spans {
                        s.free(dart);
                    }
                    return Err(e);
                }
            };
        let out_y_dva = out_span.iova;
        let out_uv_off = layout.out_y_bytes;
        let out_uv_dva = out_span.iova + out_uv_off as u64;

        let bs_iova = alloc;
        let bs_span = match MappedDmaSpan::alloc_and_map(dart, &mut alloc, layout.bitstream_bytes) {
            Ok(s) => s,
            Err(e) => {
                work_span.free(dart);
                for s in dpb_spans {
                    s.free(dart);
                }
                out_span.free(dart);
                return Err(e);
            }
        };

        if dart.dart.invalidate_all().is_err() {
            dart.quarantine.extend(work_span.chunks);
            for span in dpb_spans {
                dart.quarantine.extend(span.chunks);
            }
            dart.quarantine.extend(out_span.chunks);
            dart.quarantine.extend(bs_span.chunks);
            return Err(-EIO);
        }

        Ok(Self {
            layout,
            work_span,
            vp_fifo_dva,
            scratch_pipe0_dva,
            scratch_a_dva,
            scratch_b_dva,
            scratch_c_dva,
            scratch_d_dva,
            coloc_a_dva,
            dpb_spans,
            dpb_dvas,
            out_span,
            out_y_dva,
            out_uv_dva,
            out_uv_off,
            bs_iova,
            bs_span,
        })
    }

    /// Makes the bitstream span hold at least `need` bytes, regrowing it to the next power of two
    /// (`AvdH264BufferLayout::bitstream_span_bytes`) at the same window position.
    fn ensure_bitstream(&mut self, dart: &mut AvdDart, need: usize) -> Result<(), i32> {
        if need <= self.bs_span.len {
            return Ok(());
        }
        let bytes = self.layout.bitstream_span_bytes(need);
        let iova = self.bs_span.iova;
        let old = core::mem::replace(&mut self.bs_span, MappedDmaSpan::unmapped(iova));
        let old_len = old.len;
        old.free(dart);
        if !dart.quarantine.is_empty() {
            return Err(-EIO);
        }
        let mut alloc = self.bs_iova;
        let span = MappedDmaSpan::alloc_and_map(dart, &mut alloc, bytes)?;
        if dart.dart.invalidate_all().is_err() {
            dart.quarantine.extend(span.chunks);
            return Err(-EIO);
        }
        alog!("[avd] bitstream span {old_len:#x} -> {:#x} bytes for a {need:#x}-byte access unit", span.len);
        self.bs_span = span;
        Ok(())
    }

    /// Every working buffer besides the FIFO, bitstream and output.
    #[cfg(feature = "avd-selftest")]
    fn probe_areas(&self) -> Vec<ProbeArea> {
        let l = &self.layout;
        let read = |span: &MappedDmaSpan, off: usize, len: usize| {
            let mut buf = vec![0u8; len];
            span.read_at(off, &mut buf);
            buf
        };
        let work = [
            ("pipe0", self.scratch_pipe0_dva, l.scratch_pipe0_bytes),
            ("scratch_A", self.scratch_a_dva, l.scratch_a_bytes),
            ("scratch_B", self.scratch_b_dva, l.scratch_b_bytes),
            ("scratch_C", self.scratch_c_dva, l.scratch_c_bytes),
            ("scratch_D", self.scratch_d_dva, l.scratch_d_bytes),
            ("coloc_A", self.coloc_a_dva, l.coloc_a_bytes),
        ];
        let mut areas: Vec<ProbeArea> = work
            .into_iter()
            .map(|(name, dva, len)| ProbeArea {
                name: String::from(name),
                slot: None,
                bytes: read(&self.work_span, (dva - self.work_span.iova) as usize, len),
            })
            .collect();
        for (i, span) in self.dpb_spans.iter().enumerate() {
            let recon = read(span, 0, l.dpb_slot_total_bytes);
            let coloc = read(span, l.dpb_slot_total_bytes, l.coloc_b_bytes);
            areas.push(ProbeArea { name: format!("recon[{i}]"), slot: Some(i), bytes: recon });
            areas.push(ProbeArea { name: format!("coloc_B[{i}]"), slot: Some(i), bytes: coloc });
        }
        areas
    }

    fn free(self, dart: &mut AvdDart) {
        self.work_span.free(dart);
        for s in self.dpb_spans {
            s.free(dart);
        }
        self.out_span.free(dart);
        self.bs_span.free(dart);
    }
}

/// Content of one working buffer, and the DPB slot it belongs to.
#[cfg(feature = "avd-selftest")]
struct ProbeArea {
    name: String,
    slot: Option<usize>,
    bytes: Vec<u8>,
}

/// The probe picture being decoded.
#[cfg(feature = "avd-selftest")]
struct ProbePic {
    patch: ProbePatch,
    /// Its exact NV12.
    want: Vec<u8>,
    /// Its DPB slot, the only one it may write.
    slot: usize,
    /// [`AvdH264SessionBuffers::probe_areas`] right before the submit.
    before: Vec<ProbeArea>,
    /// It changed another slot's picture or motion store.
    clobbered: bool,
}

struct AvdH264Session {
    slot_idx: usize,
    iova_base: u64,
    iova_size: u64,
    parser: AvdH264Parser,
    buffers: Option<AvdH264SessionBuffers>,
    bitstream_buf: Vec<u8>,
    cmd: AvdCmdStream,
    /// Pictures decoded since the last fault, by type (`I`, `P`, `B`).
    decoded: [u32; 3],
    output: AvdOutputQueue<AvdFrameMetaC>,
    /// The next picture, while the B-picture probe runs.
    #[cfg(feature = "avd-selftest")]
    probe: Option<ProbePic>,
}

impl AvdH264Session {
    fn new(slot_idx: usize, iova_base: u64, iova_size: u64) -> Self {
        Self {
            slot_idx,
            iova_base,
            iova_size,
            parser: AvdH264Parser::new(4),
            buffers: None,
            bitstream_buf: Vec::new(),
            cmd: AvdCmdStream::default(),
            decoded: [0; 3],
            output: AvdOutputQueue::default(),
            #[cfg(feature = "avd-selftest")]
            probe: None,
        }
    }

    fn frame_timeout_ns(&self) -> u64 {
        #[cfg(feature = "avd-selftest")]
        if self.probe.is_some() {
            return PROBE_TIMEOUT_NS;
        }
        FRAME_TIMEOUT_NS
    }

    fn ensure_buffers(
        &mut self,
        dart: &mut AvdDart,
        mb_w: u32,
        mb_h: u32,
        need_dpb: usize,
    ) -> Result<(), i32> {
        let coded_w = mb_w * 16;
        let coded_h = mb_h * 16;
        let dpb_slots = need_dpb.clamp(2, 17);
        let reuse = self.buffers.as_ref().is_some_and(|b| {
            b.layout.mb_w == mb_w
                && b.layout.mb_h == mb_h
                && b.layout.dpb_slots >= dpb_slots
        });
        if reuse {
            return Ok(());
        }
        if let Some(old) = self.buffers.take() {
            old.free(dart);
        }
        if !dart.quarantine.is_empty() {
            return Err(-EIO);
        }
        let bufs = AvdH264SessionBuffers::allocate(
            dart,
            self.iova_base,
            self.iova_size,
            coded_w,
            coded_h,
            dpb_slots,
        )?;
        self.parser.set_dpb_slot_count(dpb_slots);
        self.buffers = Some(bufs);
        Ok(())
    }

    /// Zeroes one DPB slot's colocated-MV store.
    fn clear_coloc(&self, slot: usize) {
        let Some(bufs) = self.buffers.as_ref() else { return };
        let zeros = [0u8; 4096];
        let end = bufs.layout.dpb_slot_span_bytes();
        for off in (bufs.layout.dpb_slot_total_bytes..end).step_by(zeros.len()) {
            bufs.dpb_spans[slot].write_at(off, &zeros);
        }
    }

    /// Writes the prepared slice payloads (plus 16 zero bytes guarding the hardware bitstream
    /// prefetch) to the bitstream span and builds the picture's command stream.
    fn stage_picture(&mut self, prep: &PreparedH264Picture) -> Result<(), i32> {
        let bufs = self.buffers.as_ref().ok_or(-ENOMEM)?;
        let end = self.bitstream_buf.len() + 16;
        if end > bufs.bs_span.len {
            return Err(-EINVAL);
        }
        bufs.bs_span.write_at(0, &self.bitstream_buf);
        bufs.bs_span.write_at(self.bitstream_buf.len(), &[0u8; 16]);
        #[cfg(feature = "avd-selftest")]
        if let Some(probe) = self.probe.as_mut() {
            bufs.work_span.write_at((bufs.vp_fifo_dva - bufs.work_span.iova) as usize, &[0u8; PROBE_FIFO_BYTES]);
            // Mark what the picture should write, so a partial decode shows how far it came.
            bufs.out_span.write_at(0, &vec![PROBE_MARK; bufs.out_span.len]);
            bufs.work_span.write_at((bufs.coloc_a_dva - bufs.work_span.iova) as usize, &vec![PROBE_MARK; bufs.layout.coloc_a_bytes]);
            let coloc_off = bufs.layout.dpb_slot_total_bytes;
            bufs.dpb_spans[prep.cur_dpb_slot].write_at(coloc_off, &vec![PROBE_MARK; bufs.layout.coloc_b_bytes]);
            for &slot in prep.clear_coloc_slots.iter().filter(|_| probe.patch.hw_intra) {
                let mut intra = [0u8; COLOC_MB_BYTES];
                bufs.dpb_spans[HW_INTRA_SLOT].read_at(coloc_off, &mut intra);
                bufs.dpb_spans[slot].write_at(coloc_off, &intra.repeat(PROBE_W * PROBE_H / 256));
            }
            probe.slot = prep.cur_dpb_slot;
            probe.before = bufs.probe_areas();
            return probe.patch.build(&prep.pic_params, &mut self.cmd).map_err(|_| -EINVAL);
        }
        build_h264_cmdbuf(&prep.pic_params, &mut self.cmd).map_err(|_| -EINVAL)
    }

    fn free(mut self, dart: &mut AvdDart) {
        if let Some(b) = self.buffers.take() {
            b.free(dart);
        }
    }
}

fn vui_matrix_code(matrix_coefficients: u8) -> u32 {
    match matrix_coefficients {
        5 | 6 => 0, // Bt601
        9 | 10 => 2, // Bt2020
        _ => 1, // Bt709 default
    }
}

/// Bytes of a tightly packed NV12 picture.
fn nv12_len(display_w: u32, display_h: u32) -> usize {
    let (dw, dh) = (display_w as usize, display_h as usize);
    dw * dh + dw * (dh / 2)
}

/// Copies the picture out of the output surface to `dst`, which has [`nv12_len`] bytes.
fn copy_cropped_nv12(
    bufs: &AvdH264SessionBuffers,
    display_w: u32,
    display_h: u32,
    crop_left: u32,
    crop_top: u32,
    dst: &mut [u8],
) {
    let dw = display_w as usize;
    let dh = display_h as usize;
    let y_bytes = dw * dh;

    let y_stride = bufs.layout.out_y_stride as usize;
    let uv_stride = bufs.layout.out_uv_stride as usize;
    let cl = crop_left as usize;
    let ct = crop_top as usize;

    if cl == 0 && ct == 0 && dw == y_stride {
        bufs.out_span.read_at(0, &mut dst[..y_bytes]);
    } else {
        for y in 0..dh {
            let src_off = (ct + y) * y_stride + cl;
            bufs.out_span.read_at(src_off, &mut dst[y * dw..(y + 1) * dw]);
        }
    }

    let uv_dst = &mut dst[y_bytes..];
    if cl == 0 && ct == 0 && dw == uv_stride {
        bufs.out_span.read_at(bufs.out_uv_off, uv_dst);
    } else {
        let ct_uv = ct / 2;
        for cy in 0..(dh / 2) {
            let src_off = bufs.out_uv_off + (ct_uv + cy) * uv_stride + cl;
            bufs.out_span.read_at(src_off, &mut uv_dst[cy * dw..(cy + 1) * dw]);
        }
    }
}

fn pop_ready_into(
    queue: &mut AvdOutputQueue<AvdFrameMetaC>,
    out_nv12: &mut [u8],
    out_meta: &mut AvdFrameMetaC,
) -> Result<usize, i32> {
    // On `-ENOSPC` the metadata says how much room the picture needs.
    queue.pop_into(out_nv12, out_meta).map_err(|_| -ENOSPC)
}

/// One picture's wait: on the decoder's interrupt, else a short spin for a tiny picture and then
/// sleeps that grow with the time it takes.
struct DecodeWait {
    irq: Option<media::Wait>,
    start_ns: u64,
    nap_ns: Cell<i64>,
}

impl DecodeWait {
    /// A lost interrupt costs this, [`media::Wait`] times in a row at most.
    const GUARD_NS: i64 = 50_000_000;
    const SPIN_NS: u64 = 50_000;
    const NAP_NS: i64 = 50_000;
    const MAX_NAP_NS: i64 = 500_000;

    fn new() -> Self {
        Self { irq: media::Wait::arm(Engine::Avd), start_ns: timer::monotonic_ns(), nap_ns: Cell::new(Self::NAP_NS) }
    }

    fn sleep(&self) {
        // The self-test decodes before there is a thread to put to sleep.
        if sched_arm64::thread_current() == 0 || sched_arm64::thread_is_rt() != 0 { return timer::delay_us(5); }
        match &self.irq {
            Some(irq) if irq.trusted() => irq.sleep_for(Self::GUARD_NS, || Self::NAP_NS),
            _ if timer::monotonic_ns().saturating_sub(self.start_ns) < Self::SPIN_NS => timer::delay_us(5),
            Some(irq) => irq.sleep_for(Self::GUARD_NS, || self.nap()),
            None => { media::wait(Engine::Avd, media::sequence(Engine::Avd), self.nap()); }
        }
    }

    fn nap(&self) -> i64 { self.nap_ns.replace((self.nap_ns.get() * 2).min(Self::MAX_NAP_NS)) }
}

/// Live bare-metal Direct-AP `AVD v4` H.264 decoder engine managing `dart-avd` `SID 0` and
/// up to 4 concurrent decode sessions.
pub(super) struct AppleAvdEngine {
    chip_id: u32,
    desc: AdtAvd,
    pmgr: AvdPmgrBus,
    mmio: WindowedAvdMmio,
    dart: AvdDart,
    avd_version: u32,
    avd_caps: u32,
    healthy: bool,
    slot_iova_base: u64,
    slot_iova_size: u64,
    max_sessions: usize,
    slot_used: [bool; 4],
    next_session_id: u64,
    sessions: BTreeMap<u64, Box<AvdH264Session>>,
}

impl AppleAvdEngine {
    pub(super) fn open(chip: u16, graph: &AdtMediaGraph) -> Result<Self, String> {
        if apple_hw::dma_owners_outstanding() & apple_hw::DMA_OWNER_AVD != 0 {
            return Err(String::from("AVD DMA quarantined until reset"));
        }
        let desc = graph.avd.ok_or_else(|| String::from("AVD absent in ADT"))?;
        let dart_desc = desc.dart.ok_or_else(|| String::from("dart-avd absent in ADT"))?;
        let pmgr = AvdPmgrBus::new();
        let avd_reg = desc.regs[0].ok_or_else(|| String::from("AVD reg[0] absent in ADT"))?;

        let mmio = WindowedAvdMmio::map(avd_reg.base)?;
        if let Err(e) = power_up_and_reset_avd(&desc, &pmgr, &TimerClock) {
            let _ = power_down_avd(&desc, &pmgr, &TimerClock);
            return Err(format!("power_up_and_reset_avd: {e:?}"));
        }
        let (avd_version, avd_caps, mctl_status) = match direct_init_avd_v4(&mmio, &TimerClock) {
            Ok(v) => v,
            Err(e) => {
                let _ = power_down_avd(&desc, &pmgr, &TimerClock);
                return Err(format!("direct_init_avd_v4: {e:?}"));
            }
        };

        let mut dart = match AvdDart::open(&dart_desc, chip) {
            Ok(d) => d,
            Err(e) => {
                let _ = direct_drain_axi(&mmio, &TimerClock);
                direct_idle(&mmio);
                let _ = power_down_avd(&desc, &pmgr, &TimerClock);
                return Err(e);
            }
        };
        if let Err(e) = init_avd_dart_direct(&desc, &mut dart) {
            if direct_drain_axi(&mmio, &TimerClock).is_err() || dart.disable_main().is_err() {
                apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_AVD);
                return Err(format!("init_avd_dart_direct: {e:?}, DART retained until reset"));
            }
            direct_idle(&mmio);
            let _ = power_down_avd(&desc, &pmgr, &TimerClock);
            return Err(format!("init_avd_dart_direct: {e:?}"));
        }

        let vm_size = dart_desc.vm_size;
        let max_sessions = ((vm_size / SESSION_IOVA_BYTES) as usize).clamp(1, 4);
        let slot_iova_size = (vm_size / max_sessions as u64).min(SESSION_IOVA_BYTES) & !(PAGE_16K - 1);
        alog!(
            "[avd] Direct-AP AVD v4 ready: ver={avd_version:#010x} caps={avd_caps:#010x} mctl={mctl_status:#x} sessions={max_sessions}x{}MiB (M3 held in reset)",
            slot_iova_size >> 20,
        );
        Ok(Self {
            chip_id: u32::from(chip),
            desc,
            pmgr,
            mmio,
            dart,
            avd_version,
            avd_caps,
            healthy: true,
            slot_iova_base: dart_desc.vm_base,
            slot_iova_size,
            max_sessions,
            slot_used: [false; 4],
            next_session_id: 1,
            sessions: BTreeMap::new(),
        })
    }

    pub(super) fn is_healthy(&self) -> bool {
        self.healthy && self.dart.quarantine.is_empty()
    }

    /// Stops AXI, disables the stream and idles the engine. `dart-avd` sits behind the `AVD` fabric,
    /// so it goes before the fabric sleeps.
    fn drain_and_disable(&mut self) -> Result<(), String> {
        direct_drain_axi(&self.mmio, &TimerClock).map_err(|e| format!("AVD AXI drain: {e:?}"))?;
        self.dart.disable_main().map_err(|e| format!("AVD DART disable: {e:?}"))?;
        direct_idle(&self.mmio);
        Ok(())
    }

    /// Frees every session's DMA and DPB, power-cycles `AVD_SYS`, and re-initializes the Direct-AP
    /// engine and `dart-avd` (`apple-m4-avd-decode.md` §4.3.5). `ARST` alone never reaches a wedged
    /// engine, and one stuck inside a picture passes for a reset one, so recovery goes straight to
    /// the power cycle and checks that the fabric really came back from it.
    fn recover_after_fault(&mut self, reason: &str) {
        alog!("[avd] hardware fault ({reason}); running AXI drain + power cycle + Direct-AP/DART re-init");
        // `serror_pending` latches, so the first step that reads `true` is the one that raised it.
        let serr_fault = apple_hw::serror_pending();
        if let Err(e) = self.drain_and_disable() {
            alog!("[avd] {e}, retaining sessions for reboot");
            self.healthy = false;
            return;
        }
        let serr_idle = apple_hw::serror_pending();
        for sess in self.sessions.values_mut() {
            if let Some(bufs) = sess.buffers.take() {
                bufs.free(&mut self.dart);
            }
            sess.parser.reset_dpb();
            sess.decoded = [0; 3];
        }
        for attempt in 1..=2 {
            match self.power_cycle() {
                Ok(state) => {
                    alog!("[avd] recovery complete: attempt={attempt} {state} (before: fault={serr_fault} idle={serr_idle})");
                    self.healthy = true;
                    return;
                }
                Err(e) => alog!("[avd] recovery attempt {attempt}: {e}"),
            }
        }
        alog!("[avd] recovery FAILED; marking AVD unhealthy");
        self.healthy = false;
    }

    /// Takes `AVD_SYS` through power-off and brings it up in the order of [`Self::open`]: domain,
    /// engine init (which wakes the fabric), then `dart-avd` behind it. The engine must be idle, and
    /// is idle again on failure. Returns what the registers read, for the log.
    fn power_cycle(&mut self) -> Result<String, String> {
        power_down_avd(&self.desc, &self.pmgr, &TimerClock).map_err(|e| format!("power down: {e:?}"))?;
        power_up_and_reset_avd(&self.desc, &self.pmgr, &TimerClock).map_err(|e| format!("power up: {e:?}"))?;
        let serr_power = apple_hw::serror_pending();
        let gates = format!("gates={:#x}/{:#x}", self.mmio.r32(AVD_FAB_ACTIVE_GATE), self.mmio.r32(AVD_FAB_LINK_ACTIVE));
        if !direct_was_reset(&self.mmio) {
            return Err(format!("the power cycle did not reset AVD: {gates}"));
        }
        let mctl = match direct_init_avd_v4(&self.mmio, &TimerClock) {
            Ok((_, _, st)) => st,
            Err(e) => {
                direct_idle(&self.mmio);
                return Err(format!("{gates} direct_init_avd_v4: {e:?}"));
            }
        };
        let serr_init = apple_hw::serror_pending();
        let (avp0, mctl13) = (self.mmio.r32(int_status(AVD_CH_AVP0)), self.mmio.r32(int_status(AVD_CH_MCTL)));
        let ctulast = self.mmio.r32(AVD_CTULAST);
        let dart_desc = self.desc.dart.ok_or_else(|| String::from("dart-avd absent in ADT"))?;
        // Retain even a partially initialized DART for shutdown to disable.
        self.dart = AvdDart::open(&dart_desc, self.chip_id as u16)?;
        if let Err(e) = init_avd_dart_direct(&self.desc, &mut self.dart) {
            let idle = self.drain_and_disable();
            return Err(format!("{gates} DART re-init: {e:?} (idle={idle:?})"));
        }
        Ok(format!(
            "{gates} mctl={mctl:#x} avp0={avp0:#x} mctl13={mctl13:#x} ctulast={ctulast:#x} serr: power={serr_power} init={serr_init} dart={}",
            apple_hw::serror_pending(),
        ))
    }

    pub(super) fn open_session(&mut self, codec: u32) -> Result<u64, i32> {
        if !self.is_healthy() {
            return Err(-ENODEV);
        }
        if codec != CODEC_H264 {
            return Err(-EOPNOTSUPP);
        }
        let slot_idx = (0..self.max_sessions)
            .find(|&i| !self.slot_used[i])
            .ok_or(-ENOMEM)?;
        self.slot_used[slot_idx] = true;
        let id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
        let base = self.slot_iova_base + (slot_idx as u64) * self.slot_iova_size;
        self.sessions
            .insert(id, Box::new(AvdH264Session::new(slot_idx, base, self.slot_iova_size)));
        Ok(id)
    }

    pub(super) fn close_session(&mut self, session_id: u64) -> i32 {
        if !self.is_healthy() && !self.dart.disabled {
            return -EIO;
        }
        let Some(sess) = self.sessions.remove(&session_id) else {
            return -EINVAL;
        };
        let idx = sess.slot_idx;
        sess.free(&mut self.dart);
        if !self.dart.quarantine.is_empty() {
            return -EIO;
        }
        if idx < self.slot_used.len() {
            self.slot_used[idx] = false;
        }
        0
    }

    pub(super) fn flush_session(
        &mut self,
        session_id: u64,
        out_nv12: &mut [u8],
        out_meta: &mut AvdFrameMetaC,
    ) -> Result<usize, i32> {
        let sess = self.sessions.get_mut(&session_id).ok_or(-EINVAL)?;
        sess.output.release_all();
        pop_ready_into(&mut sess.output, out_nv12, out_meta)
    }

    /// Decodes one H.264 Annex-B access unit on `AVD v4` (`AVP0`, `ch = 4`).
    /// If `pkt` is empty, pops the next already-queued frame (useful after
    /// resizing on `-ENOSPC` or draining multiple frames after an IDR).
    pub(super) fn decode_packet(
        &mut self,
        session_id: u64,
        pkt: &[u8],
        pts_100ns: i64,
        out_nv12: &mut [u8],
        out_meta: &mut AvdFrameMetaC,
    ) -> Result<usize, i32> {
        if !self.is_healthy() {
            return Err(-ENODEV);
        }
        if pkt.is_empty() {
            let sess = self.sessions.get_mut(&session_id).ok_or(-EINVAL)?;
            return pop_ready_into(&mut sess.output, out_nv12, out_meta);
        }

        // Step 1: Parse parameter sets first so we can lazily allocate/resize `SID 0` buffers.
        let (mb_w, mb_h, max_refs) = {
            let sess = self.sessions.get_mut(&session_id).ok_or(-EINVAL)?;
            let sps_opt = match sess.parser.ingest_parameter_sets(pkt) {
                Ok(s) => s,
                Err(AvdError::UnsupportedCodec) => return Err(-EOPNOTSUPP),
                Err(_) => return Err(-EINVAL),
            };
            let Some(sps) = sps_opt else {
                return pop_ready_into(&mut sess.output, out_nv12, out_meta);
            };
            (
                sps.pic_width_in_mbs,
                sps.pic_height_in_mbs,
                usize::from(sps.max_num_ref_frames),
            )
        };

        {
            let sess = self.sessions.get_mut(&session_id).ok_or(-EINVAL)?;
            sess.ensure_buffers(&mut self.dart, mb_w, mb_h, max_refs + 1)?;
            // The packed slice payloads never exceed the access unit, plus the 16-byte zero pad.
            let bufs = sess.buffers.as_mut().ok_or(-ENOMEM)?;
            if let Err(e) = bufs.ensure_bitstream(&mut self.dart, pkt.len().saturating_add(16)) {
                // This access unit may be a reference picture: restart the chain at the next IDR.
                sess.parser.reset_dpb();
                return Err(e);
            }
        }

        // Step 2: Prepare `AvdH264PicParams` + contiguous raw VCL slice bitstream.
        let (prepared, vp_fifo_dva, vp_fifo_bytes) = {
            let sess = self.sessions.get_mut(&session_id).ok_or(-EINVAL)?;
            let bufs = sess.buffers.as_ref().ok_or(-ENOMEM)?;
            let addrs = AvdSessionAddresses {
                fifo_slot: 0,
                scratch_pipe0: bufs.scratch_pipe0_dva,
                scratch_a: bufs.scratch_a_dva,
                scratch_b: bufs.scratch_b_dva,
                scratch_c: bufs.scratch_c_dva,
                scratch_d: bufs.scratch_d_dva,
                coloc_a: bufs.coloc_a_dva,
                dpb_slots: &bufs.dpb_dvas,
                out_y: bufs.out_y_dva,
                out_y_stride: bufs.layout.out_y_stride,
                out_uv: bufs.out_uv_dva,
                out_uv_stride: bufs.layout.out_uv_stride,
                bitstream_dva: bufs.bs_span.iova,
            };
            let (vp_fifo_dva, vp_fifo_bytes) = (bufs.vp_fifo_dva, bufs.layout.vp_fifo_bytes as u32);
            let prep = match sess
                .parser
                .prepare_access_unit(pkt, &addrs, &mut sess.bitstream_buf)
            {
                Ok(Some(p)) => p,
                Ok(None) => return pop_ready_into(&mut sess.output, out_nv12, out_meta),
                Err(AvdError::UnsupportedCodec) => return Err(-EOPNOTSUPP),
                Err(_) => return Err(-EINVAL),
            };
            for &slot in &prep.clear_coloc_slots {
                sess.clear_coloc(slot);
            }
            if let Err(e) = sess.stage_picture(&prep) {
                if prep.is_ref {
                    sess.parser.reset_dpb();
                }
                return Err(e);
            }
            (prep, vp_fifo_dva, vp_fifo_bytes)
        };

        // Step 3: Submit `CMDBUF[4]` words to `AVP0` and wait for hardware completion.
        let submit_res = {
            let sess = self.sessions.get(&session_id).ok_or(-EINVAL)?;
            let wait = DecodeWait::new();
            direct_submit_words_with_wait(
                &self.mmio,
                AVD_CH_AVP0,
                0,
                vp_fifo_dva,
                vp_fifo_bytes,
                &sess.cmd,
                &TimerClock,
                sess.frame_timeout_ns(),
                || wait.sleep(),
            )
        };
        #[cfg(feature = "avd-selftest")]
        if let Some(sess) = self.sessions.get(&session_id) {
            // Before recovery frees the buffers this reads.
            let clobbered = self.log_probe_state(sess, submit_res.is_ok());
            if let Some(probe) = self.sessions.get_mut(&session_id).and_then(|s| s.probe.as_mut()) {
                probe.clobbered = clobbered;
            }
        }

        let dart_fault = self.dart.take_fault();
        let res = match (submit_res, dart_fault) {
            (Ok(r), None) => r,
            (Err(e), df) => {
                if let Some(sess) = self.sessions.get(&session_id) {
                    self.log_submit_diag(&e, df.as_ref(), sess, &prepared);
                }
                // Recovery frees every session's buffers and resets every DPB.
                self.recover_after_fault(&format!("submit={e:?} dart={df:?}"));
                return Err(-EIO);
            }
            (Ok(_), Some(df)) => {
                self.recover_after_fault(&format!("dart_fault={df:?}"));
                return Err(-EIO);
            }
        };

        let sess = self.sessions.get_mut(&session_id).ok_or(-EINVAL)?;
        sess.parser.commit_picture(&prepared);

        // Step 4: Read cropped pitch-linear NV12 from `SWR` output, in output order.
        let len = nv12_len(prepared.display_width, prepared.display_height);
        sess.output.start_picture(prepared.starts_order, prepared.drops_waiting, len);
        let has_b = prepared
            .pic_params
            .slices
            .iter()
            .any(|s| s.slice_type == AvdH264SliceType::B);
        sess.decoded[if has_b { 2 } else { usize::from(!prepared.pic_params.refs.is_empty()) }] += 1;

        let bufs = sess.buffers.as_ref().ok_or(-ENOMEM)?;
        let copy_to = |dst: &mut [u8]| {
            copy_cropped_nv12(
                bufs,
                prepared.display_width,
                prepared.display_height,
                prepared.crop_left_px,
                prepared.crop_top_px,
                dst,
            )
        };
        let meta = AvdFrameMetaC {
            width: prepared.display_width,
            height: prepared.display_height,
            pts_100ns,
            matrix: vui_matrix_code(prepared.matrix_coefficients),
            full_range: u32::from(prepared.full_range),
            nv12_bytes: len as u32,
            decode_us: (res.elapsed_ns / 1000) as u32,
        };
        if sess.output.is_next(prepared.output_poc, prepared.reorder_depth) {
            if let Some(dst) = out_nv12.get_mut(..len) {
                copy_to(dst);
                *out_meta = meta;
                return Ok(len);
            }
        }
        let mut nv12 = sess.output.buffer();
        copy_to(&mut nv12);
        sess.output.push(prepared.output_poc, meta, nv12, prepared.reorder_depth);
        pop_ready_into(&mut sess.output, out_nv12, out_meta)
    }

    /// One-line picture + engine snapshot for a failed submit. `fe_next` is the first command word
    /// `AVP0` has not consumed, exact once every word was pushed (a `HardwareFault`).
    fn log_submit_diag(&self, err: &AvdError, dart: Option<&DartFault>, sess: &AvdH264Session, prep: &PreparedH264Picture) {
        use apple_avd::direct::{
            cmdbuf_cap, cmdbuf_ctrl, cmdbuf_used, fifo_flag, fifo_rp, fifo_wp, int_enable,
            AVD_DMA_STATUS_CLR, AVD_MCTL_STATUS,
        };
        let cmd = &sess.cmd;
        let pic = &prep.pic_params;
        let types: String = pic
            .slices
            .iter()
            .map(|s| match s.slice_type {
                AvdH264SliceType::I => 'I',
                AvdH264SliceType::P => 'P',
                AvdH264SliceType::B => 'B',
            })
            .collect();
        let avp0_used = self.mmio.r32(cmdbuf_used(AVD_CH_AVP0)) as usize;
        let fe_next = cmd.words.len().saturating_sub(avp0_used);
        let fe_slice = cmd.slice_starts.iter().rposition(|&start| start <= fe_next).unwrap_or(0);
        let fe_word = cmd.words.get(fe_next).copied().unwrap_or(0);
        alog!(
            "[avd] submit diag: err={err:?} dart={dart:?} words={} slices={} types={types} fe_next={fe_next}(slice {fe_slice}, {fe_word:#010x}) mb={}x{} idr={} ref={} poc={} refs={} wp={} scaling={:#x} avp0=(cap={:#x},used={avp0_used:#x},int={:#x},ctrl={:#x},ien={:#x}) mctl13=(cap={:#x},used={:#x},int={:#x},ctrl={:#x},pause={:#x}) fifo0=(wp={:#x},rp={:#x},fl={:#x}) mctl_st={:#x} ctulast={:#x} seam={} serror={}",
            cmd.words.len(),
            cmd.slice_starts.len(),
            pic.mb_w,
            pic.mb_h,
            pic.is_idr,
            pic.is_reference,
            prep.poc,
            pic.refs.len(),
            pic.slices.first().map_or(0, |s| s.wp_mode),
            pic.scaling.scaling_flags_word(),
            self.mmio.r32(cmdbuf_cap(AVD_CH_AVP0)),
            self.mmio.r32(int_status(AVD_CH_AVP0)),
            self.mmio.r32(cmdbuf_ctrl(AVD_CH_AVP0)),
            self.mmio.r32(int_enable(AVD_CH_AVP0)),
            self.mmio.r32(cmdbuf_cap(AVD_CH_MCTL)),
            self.mmio.r32(cmdbuf_used(AVD_CH_MCTL)),
            self.mmio.r32(int_status(AVD_CH_MCTL)),
            self.mmio.r32(cmdbuf_ctrl(AVD_CH_MCTL)),
            self.mmio.r32(0x0110_0120),
            self.mmio.r32(fifo_wp(0)),
            self.mmio.r32(fifo_rp(0)),
            self.mmio.r32(fifo_flag(0)),
            self.mmio.r32(AVD_MCTL_STATUS),
            self.mmio.r32(AVD_CTULAST),
            apple_hw::seam_faults(),
            apple_hw::serror_pending(),
        );
        if let Some(s) = pic.slices.first() {
            alog!(
                "[avd] submit diag: decoded_ipb={:?} l0={:?} l1={:?} temporal={} l1_0_lt={} coloc_cleared={:?} bs_len={} qp={} cabac_init={} t8x8={} d8x8={} poc_diffs={:?} vp_dma={:#x} be_dma=({:#x},{:#x})",
                sess.decoded,
                s.ref_list_l0,
                s.ref_list_l1,
                s.temporal_direct,
                s.b_l1_0_lt,
                prep.clear_coloc_slots,
                s.bs_len,
                s.slice_qp,
                s.cabac_init_idc,
                pic.transform_8x8_mode_flag,
                pic.direct_8x8_inference_flag,
                pic.refs.iter().map(|r| r.poc_diff).collect::<Vec<_>>(),
                self.mmio.r32(AVD_DMA_STATUS_CLR),
                self.mmio.r32(0x0110_e80c),
                self.mmio.r32(0x0110_e810),
            );
        }
        for (row, words) in cmd.words.chunks(16).enumerate() {
            alog!("[avd] cmdbuf[{:3}] {words:08x?}", row * 16);
        }
    }

    /// What a probe submit left behind: completion state, macroblocks in the output surface, which
    /// working buffers changed, and the first two macroblocks' motion as stored. A picture that did not
    /// come out right also prints the stream `AVP0` wrote to the VP->BE FIFO. Returns whether the
    /// picture changed a DPB slot other than its own.
    #[cfg(feature = "avd-selftest")]
    fn log_probe_state(&self, sess: &AvdH264Session, ok: bool) -> bool {
        use apple_avd::direct::{fifo_flag, fifo_rp, fifo_wp, AVD_DMA_STATUS_CLR, AVD_MCTL_STATUS};
        let (Some(probe), Some(bufs)) = (sess.probe.as_ref(), sess.buffers.as_ref()) else { return false };
        let r = |off: u32| self.mmio.r32(off);
        let words = |raw: &[u8]| -> Vec<u32> {
            raw.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
        };
        let mut out = vec![0; nv12_len(PROBE_W as u32, PROBE_H as u32)];
        copy_cropped_nv12(bufs, PROBE_W as u32, PROBE_H as u32, 0, 0, &mut out);
        let (exact, touched) = count_mbs(&out, &probe.want, PROBE_MARK);
        alog!(
            "[avd-probe]   ok={ok} words={} slot={} wp={:#x} rp={:#x} fl={:#x} avp0={:#x} mctl={:#x} mctl_st={:#x} ctulast={:#x} vp_dma={:#x} be_dma={:#x}/{:#x} out_mbs: exact={exact} touched={touched} of {}",
            sess.cmd.words.len(),
            probe.slot,
            r(fifo_wp(0)),
            r(fifo_rp(0)),
            r(fifo_flag(0)),
            r(int_status(AVD_CH_AVP0)),
            r(int_status(AVD_CH_MCTL)),
            r(AVD_MCTL_STATUS),
            r(AVD_CTULAST),
            r(AVD_DMA_STATUS_CLR),
            r(0x0110_e80c),
            r(0x0110_e810),
            PROBE_W * PROBE_H / 256,
        );
        if let Some(at) = (0..out.len()).find(|&i| out[i] != probe.want[i]) {
            alog!("[avd-probe]   out: first wrong byte {at:#x}: {:02x?} want {:02x?}", &out[at..out.len().min(at + 8)], &probe.want[at..out.len().min(at + 8)]);
            let mut raw = [0u8; PROBE_FIFO_BYTES];
            bufs.work_span.read_at((bufs.vp_fifo_dva - bufs.work_span.iova) as usize, &mut raw);
            for (row, w) in words(&raw).chunks(16).enumerate() {
                alog!("[avd-probe]   fifo[{:3}] {w:08x?}", row * 16);
            }
        }
        let mut changes = String::new();
        let mut clobbered = false;
        let areas = bufs.probe_areas();
        for (now, was) in areas.iter().zip(&probe.before) {
            let differs = |i: &usize| now.bytes[*i] != was.bytes[*i];
            let Some(first) = (0..now.bytes.len()).find(differs) else { continue };
            let last = (0..now.bytes.len()).rfind(differs).unwrap_or(first);
            let bytes = (first..=last).filter(differs).count();
            let _ = write!(changes, " {}={bytes}@{first:#x}..{:#x}", now.name, last + 1);
            clobbered |= now.slot.is_some_and(|slot| slot != probe.slot);
        }
        alog!("[avd-probe]   changed bytes:{changes}{}", if clobbered { " CLOBBERED A REFERENCE" } else { "" });
        let mut own = [0u8; 2 * COLOC_MB_BYTES];
        bufs.dpb_spans[probe.slot].read_at(bufs.layout.dpb_slot_total_bytes, &mut own);
        for (mb, raw) in own.chunks(COLOC_MB_BYTES).enumerate() {
            alog!("[avd-probe]   coloc_B[{}] mb{mb} {:08x?}", probe.slot, words(raw));
        }
        clobbered
    }

    /// Decodes one probe case in a session of its own. Its verdict is that of the first picture that
    /// did not come out right: `EXACT`, `PIXELS` (it decoded to another picture), `CLOBBER` (it
    /// changed another DPB slot), `HANG` or `ERROR`; `SETUP` when no session opened.
    #[cfg(feature = "avd-selftest")]
    fn run_probe_case(&mut self, case: &ProbeCase) -> &'static str {
        let clip = case.shape.clip();
        let Ok(sid) = self.open_session(CODEC_H264) else { return "SETUP" };
        let mut verdict = "EXACT";
        for (k, (au, want)) in clip.aus.iter().zip(clip.nv12).enumerate() {
            let mut nv12 = vec![0u8; want.len()];
            if let Some(sess) = self.sessions.get_mut(&sid) {
                let want = want.clone();
                sess.probe = Some(ProbePic { patch: case.patch, want, slot: 0, before: Vec::new(), clobbered: false });
            }
            let mut meta = AvdFrameMetaC::default();
            let mut res = self.decode_packet(sid, au, k as i64, &mut nv12, &mut meta);
            if res == Ok(0) {
                res = self.flush_session(sid, &mut nv12, &mut meta); // a B waits in the reorder queue
            }
            let clobbered = self.sessions.get(&sid).and_then(|s| s.probe.as_ref()).is_some_and(|p| p.clobbered);
            verdict = match res {
                Err(e) if e == -EIO => "HANG",
                Ok(n) if n != want.len() => "ERROR",
                Err(_) => "ERROR",
                Ok(_) if clobbered => "CLOBBER",
                Ok(_) if nv12 != want => "PIXELS",
                Ok(_) => "EXACT",
            };
            let wrong = nv12.iter().zip(&want).filter(|(a, b)| a != b).count();
            alog!("[avd-probe]   {} pic {k}: {verdict} res={res:?} dec={}us wrong_bytes={wrong}", case.name, meta.decode_us);
            if verdict != "EXACT" {
                break;
            }
        }
        let _ = self.close_session(sid);
        verdict
    }

    pub(super) fn build_handoff(&self) -> AppleAvdHandoff {
        let ctx = self as *const Self as usize as u64;
        AppleAvdHandoff {
            chip_id: self.chip_id,
            avd_version: self.avd_version,
            avd_caps: self.avd_caps,
            codec_mask: CODEC_MASK_H264,
            max_width: 4096u32,
            max_height: 4096u32,
            flags: 0u32,
            ctx,
            is_healthy_fn: avd_handoff_is_healthy as *const () as usize as u64,
            open_fn: avd_handoff_open as *const () as usize as u64,
            decode_fn: avd_handoff_decode as *const () as usize as u64,
            flush_fn: avd_handoff_flush as *const () as usize as u64,
            close_fn: avd_handoff_close as *const () as usize as u64,
        }
    }

    pub(super) fn shutdown(mut self) -> Result<(), String> {
        if let Err(e) = self.drain_and_disable() {
            alog!("[avd] {e}, retaining DMA until reset");
            apple_wdt::reboot_now(1);
        }
        for sess in core::mem::take(&mut self.sessions).into_values() {
            sess.free(&mut self.dart);
        }
        power_down_avd(&self.desc, &self.pmgr, &TimerClock)
            .map_err(|e| format!("power_down_avd: {e:?}"))
    }
}

static RESIDENT_AVD_CTX: ResidentMedia = ResidentMedia::new();

extern "C" fn avd_handoff_is_healthy(ctx: u64) -> u32 {
    let Some(_guard) = RESIDENT_AVD_CTX.enter(ctx) else {
        return 0;
    };
    // SAFETY: the exclusive call guard guarantees `ctx` is live and not being torn down.
    let eng = unsafe { &*(ctx as usize as *const AppleAvdEngine) };
    u32::from(eng.is_healthy())
}

extern "C" fn avd_handoff_open(ctx: u64, codec: u32) -> i64 {
    let Some(_guard) = RESIDENT_AVD_CTX.enter(ctx) else {
        return -i64::from(ENODEV);
    };
    // SAFETY: the guard exclusively holds the live decoder.
    let eng = unsafe { &mut *(ctx as usize as *mut AppleAvdEngine) };
    match eng.open_session(codec) {
        Ok(id) => id as i64,
        Err(errno) => i64::from(errno),
    }
}

extern "C" fn avd_handoff_decode(
    ctx: u64,
    session_id: u64,
    pkt_ptr: *const u8,
    pkt_len: usize,
    pts_100ns: i64,
    out_ptr: *mut u8,
    out_cap: usize,
    out_meta: *mut AvdFrameMetaC,
) -> i64 {
    if out_meta.is_null() || (pkt_len > 0 && pkt_ptr.is_null()) || (out_cap > 0 && out_ptr.is_null()) {
        return -i64::from(EINVAL);
    }
    let Some(_guard) = RESIDENT_AVD_CTX.enter(ctx) else {
        return -i64::from(ENODEV);
    };
    // SAFETY: the guard exclusively holds the decoder. Caller owns `pkt`, `out`, and `out_meta`.
    let eng = unsafe { &mut *(ctx as usize as *mut AppleAvdEngine) };
    let pkt = if pkt_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(pkt_ptr, pkt_len) }
    };
    let out = if out_cap == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) }
    };
    let mut meta = AvdFrameMetaC::default();
    let res = eng.decode_packet(session_id, pkt, pts_100ns, out, &mut meta);
    // SAFETY: `out_meta` checked non-null above; write even on `-ENOSPC` so caller learns required dims.
    unsafe { out_meta.write_unaligned(meta) };
    match res {
        Ok(n) => n as i64,
        Err(errno) => i64::from(errno),
    }
}

extern "C" fn avd_handoff_flush(
    ctx: u64,
    session_id: u64,
    out_ptr: *mut u8,
    out_cap: usize,
    out_meta: *mut AvdFrameMetaC,
) -> i64 {
    if out_meta.is_null() || (out_cap > 0 && out_ptr.is_null()) {
        return -i64::from(EINVAL);
    }
    let Some(_guard) = RESIDENT_AVD_CTX.enter(ctx) else {
        return -i64::from(ENODEV);
    };
    // SAFETY: the guard exclusively holds the decoder. Caller owns `out` and `out_meta`.
    let eng = unsafe { &mut *(ctx as usize as *mut AppleAvdEngine) };
    let out = if out_cap == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(out_ptr, out_cap) }
    };
    let mut meta = AvdFrameMetaC::default();
    let res = eng.flush_session(session_id, out, &mut meta);
    // SAFETY: `out_meta` checked non-null above.
    unsafe { out_meta.write_unaligned(meta) };
    match res {
        Ok(n) => n as i64,
        Err(errno) => i64::from(errno),
    }
}

extern "C" fn avd_handoff_close(ctx: u64, session_id: u64) -> i32 {
    let Some(_guard) = RESIDENT_AVD_CTX.enter(ctx) else {
        return -ENODEV;
    };
    // SAFETY: the guard exclusively holds the live decoder.
    let eng = unsafe { &mut *(ctx as usize as *mut AppleAvdEngine) };
    eng.close_session(session_id)
}

/// Opens the resident Direct-AP `AVD v4` H.264 decoder engine, pins it on the kernel heap for
/// `makepad-relax`, and returns its `MKPAVD01` handoff.
pub(super) fn open_resident_decoder(
    chip: u16,
    reserved: &[DtbMemRegion],
) -> Result<AppleAvdHandoff, String> {
    let adt = find_adt(reserved).ok_or_else(|| String::from("ADT not found in reserved RAM"))?;
    let graph: AdtMediaGraph = adt
        .media_graph()
        .map_err(|e| format!("ADT media_graph parse error: {e:?}"))?;
    let opening = RESIDENT_AVD_CTX.begin_open().ok_or("resident decoder unavailable")?;
    let t0 = timer::monotonic_ns();
    let engine = AppleAvdEngine::open(chip, &graph)?;
    let lines = &engine.desc.irqs[..usize::from(engine.desc.irq_count)];
    let routed = media::boot_allows() && media::register_engine(Engine::Avd, lines, None);
    alog!("[avd] completion interrupts {lines:#x?} {}", if routed { "ready" } else { "off; polling" });
    let open_ms = timer::monotonic_ns().saturating_sub(t0) / 1_000_000;
    let ptr = Box::into_raw(Box::new(engine));
    // SAFETY: the Box is private until publication, and stays pinned until drain.
    let handoff = unsafe { (&*ptr).build_handoff() };
    opening.publish(ptr as usize);
    alog!("[avd] resident Direct-AP AVD v4 H.264 decoder ready in {open_ms} ms ctx={:#x}", ptr as usize);
    Ok(handoff)
}

pub(super) fn drain_resident_calls() {
    RESIDENT_AVD_CTX.drain();
}

/// Cleanly drains `AVD v4`, unmaps `dart-avd` `SID 0`, and powers down `AVD_SYS` before reboot.
pub(super) fn quiesce_resident_decoder() {
    let ptr = RESIDENT_AVD_CTX.take();
    if ptr == 0 {
        return;
    }
    // SAFETY: `ptr` was created by `Box::into_raw` and admission is closed with no callers remaining.
    let eng = unsafe { Box::from_raw(ptr as *mut AppleAvdEngine) };
    if let Err(e) = eng.shutdown() {
        alog!("[avd] resident AVD v4 shutdown warning: {e}");
    } else {
        alog!("[avd] resident AVD v4 quiesced cleanly");
    }
}

/// Isolated bare-metal Direct-AP `AVD v4` live hardware decode proof (`avd-selftest` feature):
/// - Gate D1: Standalone `AVD v4` Direct-AP init + CAVLC Baseline `128x96` IDR + P1 + P2 clip
///   verified byte-for-byte against the clip's reference CRC-32 & Y/UV sums (`0` `dart-avd` faults).
/// - Gate D2: Live `1920x1080` High-Profile CABAC (`AVE` -> `AVD v4`) loopback proving 8 color
///   bars in decoded pitch-linear `1920x1080` NV12, live decode latency in µs, and simultaneous
///   `SCALER0 + AVE + AVD` coexistence with `0` faults & clean teardown.
/// - Gate D3: Synthetic `128x96` I/P/B clips ([`PROBE_CASES`]) with pixel-exact expectations, each in
///   a fresh session: every kind of B picture with the shipping command words, and no picture may
///   touch another one's reconstruction or motion store. Two comparison cases do not count.
#[cfg(feature = "avd-selftest")]
pub(super) struct AvdSelftest {
    chip: u16,
    reserved: Vec<DtbMemRegion>,
    ready_since: Option<u64>,
    done: bool,
    probe: Option<ProbeRun>,
}

/// Gate D3 in progress. Each `poll` runs one case, so the console drains the 64 KiB log ring before
/// the next.
#[cfg(feature = "avd-selftest")]
struct ProbeRun {
    engine: AppleAvdEngine,
    verdicts: Vec<&'static str>,
    next_at: u64,
    seam_pre: u32,
    serror_pre: bool,
}

#[cfg(feature = "avd-selftest")]
const PROBE_MARK: u8 = 0xa5;

#[cfg(feature = "avd-selftest")]
mod selftest_clip {
    // Our own MIT/Apache-2.0 128x96 CAVLC Baseline clip (3 frames: IDR + P1 + P2), with the CRC-32
    // and Y/UV sums of its reference decode.
    pub const CLIP_W: u32 = 128;
    pub const CLIP_H: u32 = 96;
    pub const AU_0_IDR: &[u8] = &[
        0x00,0x00,0x00,0x01,0x67,0x42,0xc0,0x1e,0xda,0x08,0x36,0x9a,0x80,0x80,0x80,0x83,
        0xc5,0x8b,0xa8,0x00,0x00,0x00,0x01,0x68,0xce,0x3c,0x80,0x00,0x00,0x00,0x01,0x65,
        0x88,0x84,0x2f,0x11,0x8a,0x00,0x02,0x22,0x31,0xc0,0x00,0x40,0x46,0x38,0x00,0x08,
        0x0f,0xc4,0x62,0x80,0x00,0x81,0x84,0x70,0x00,0x10,0x5c,0xa2,0x31,0x40,0x00,0x40,
        0xc2,0x38,0x00,0x08,0x2f,0xc7,0x00,0x01,0x07,0x88,0x8c,0x50,0x00,0x10,0x30,0x8e,
        0x00,0x02,0x0b,0xd4,0x46,0x28,0x00,0x08,0x18,0x47,0x00,0x01,0x05,0xf8,0xe0,0x00,
        0x20,0xf3,0x11,0x8a,0x00,0x02,0x06,0x11,0xc0,0x00,0x41,0x7a,0x88,0xc5,0x00,0x01,
        0x03,0x08,0xe0,0x00,0x20,0xbf,0x1c,0x00,0x04,0x1e,0x22,0x31,0x40,0x00,0x40,0xc2,
        0x38,0x00,0x08,0x2f,0x51,0x1f,0xa6,0xe1,0x80,0x01,0xf0,0x18,0x07,0x53,0x70,0xc0,
        0x00,0xf0,0x0e,0x03,0xe1,0x80,0x00,0x80,0x28,0x02,0x00,0x2a,0x6e,0x18,0x00,0x1f,
        0x01,0x80,0x75,0x37,0x0c,0x00,0x0f,0x00,0xe0,0x3e,0x18,0x00,0x08,0x02,0x00,0x28,
        0x02,0xe6,0xe1,0x80,0x01,0xf0,0x18,0x07,0x53,0x70,0xc0,0x00,0xf0,0x0e,0x03,0xe1,
        0x80,0x00,0x80,0x28,0x02,0x00,0x2a,0x6e,0x18,0x00,0x1f,0x01,0x80,0x75,0x27,0x37,
        0x0c,0x00,0x0f,0x80,0xc0,0x3a,0x9b,0x86,0x00,0x07,0x80,0x70,0x1f,0x0c,0x00,0x04,
        0x01,0x40,0x10,0x01,0x53,0x70,0xc0,0x00,0xf8,0x0c,0x03,0xa9,0xb8,0x60,0x00,0x78,
        0x07,0x01,0xf0,0xc0,0x00,0x40,0x10,0x01,0x40,0x1b,0x37,0x0c,0x00,0x0f,0x80,0xc0,
        0x3a,0x9b,0x86,0x00,0x07,0x80,0x70,0x1f,0x0c,0x00,0x04,0x01,0x40,0x10,0x01,0x13,
        0x70,0xc0,0x00,0xf8,0x0c,0x03,0xa9,0x39,0xb8,0x60,0x00,0x7c,0x06,0x01,0xd4,0xdc,
        0x30,0x00,0x3c,0x03,0x80,0xf8,0x60,0x00,0x20,0x0a,0x00,0x80,0x0a,0x9b,0x86,0x00,
        0x07,0xc0,0x60,0x1d,0x4d,0xc3,0x00,0x03,0xc0,0x38,0x0f,0x86,0x00,0x02,0x00,0x80,
        0x0a,0x00,0xb9,0xb8,0x60,0x00,0x7c,0x06,0x01,0xd4,0xdc,0x30,0x00,0x3c,0x03,0x80,
        0xf8,0x60,0x00,0x20,0x0a,0x00,0x80,0x0a,0x9b,0x86,0x00,0x07,0xc0,0x60,0x1d,0x49,
        0xcd,0xc3,0x00,0x03,0xe0,0x30,0x0e,0xa6,0xe1,0x80,0x01,0xe0,0x1c,0x07,0xc3,0x00,
        0x01,0x00,0x50,0x04,0x00,0x54,0xdc,0x30,0x00,0x3e,0x03,0x00,0xea,0x6e,0x18,0x00,
        0x1e,0x01,0xc0,0x7c,0x30,0x00,0x10,0x04,0x00,0x50,0x06,0xcd,0xc3,0x00,0x03,0xe0,
        0x30,0x0e,0xa6,0xe1,0x80,0x01,0xe0,0x1c,0x07,0xc3,0x00,0x01,0x00,0x50,0x04,0x00,
        0x54,0xdc,0x30,0x00,0x3e,0x03,0x00,0xea,0x4e,0x6e,0x18,0x00,0x1f,0x01,0x80,0x75,
        0x37,0x0c,0x00,0x0f,0x00,0xe0,0x3e,0x18,0x00,0x08,0x02,0x80,0x20,0x02,0xa6,0xe1,
        0x80,0x01,0xf0,0x18,0x07,0x53,0x70,0xc0,0x00,0xf0,0x0e,0x03,0xe1,0x80,0x00,0x80,
        0x20,0x02,0x80,0x2e,0x6e,0x18,0x00,0x1f,0x01,0x80,0x75,0x37,0x0c,0x00,0x0f,0x00,
        0xe0,0x3e,0x18,0x00,0x08,0x02,0x80,0x20,0x02,0x26,0xe1,0x80,0x01,0xf0,0x18,0x07,
        0x58,
    ];
    pub const AU_1_P: &[u8] = &[
        0x00,0x00,0x00,0x01,0x61,0x9a,0x20,0xff,0x02,0x07,0xff,0xff,0xff,0xff,0x82,0x78,
        0xa0,0x00,0x21,0x03,0x14,0x00,0x04,0x20,0x62,0x80,0x00,0x84,0x0c,0x50,0x00,0x10,
        0x81,0x8a,0x00,0x02,0x10,0x31,0x40,0x00,0x42,0x06,0x28,0x00,0x08,0x40,0xc5,0x00,
        0x01,0x08,0x18,0x80,0x00,0x20,0x48,0x00,0x02,0x01,0x31,0x00,0x00,0x40,0xc8,0x00,
        0x04,0x05,0xff,0x38,0xbe,0x10,0x00,0x11,0x08,0x41,0x21,0x00,0x01,0x30,0x43,0x0f,
        0xf9,0xc5,0xf0,0x80,0x00,0x88,0x42,0x09,0x08,0x00,0x0a,0x86,0x30,0xdf,0x9c,0x5f,
        0x08,0x00,0x08,0x84,0x20,0x90,0x80,0x00,0xa8,0x21,0x86,0xfc,0xe2,0xf8,0x40,0x00,
        0x44,0x21,0x04,0x84,0x00,0x05,0x41,0x0a,0x37,0xe7,0x17,0xc2,0x00,0x02,0x21,0x08,
        0x24,0x20,0x00,0x2a,0x18,0xc2,0xe0,
    ];
    pub const AU_2_P: &[u8] = &[
        0x00,0x00,0x00,0x01,0x61,0x9a,0x40,0x4f,0xc0,0x81,0xff,0xff,0xff,0xff,0xeb,0xc7,
        0x7f,0x11,0xe2,0x3c,0x47,0x88,0xf1,0x10,
    ];
    pub const EXPECTED_CRC32: [(u32, u32); 3] = [
        (0x9b94_1925, 0xabfb_2016),
        (0x2134_00ef, 0x863f_3bbe),
        (0x7b7f_8356, 0xdf23_4682),
    ];
    pub const EXPECTED_SUM: [(u64, u64); 3] = [
        (1_511_424, 835_952),
        (1_511_424, 836_110),
        (1_511_424, 836_162),
    ];
}

#[cfg(feature = "avd-selftest")]
impl AvdSelftest {
    pub(super) fn new(chip: u16, reserved: &[DtbMemRegion]) -> Self {
        Self { chip, reserved: reserved.to_vec(), ready_since: None, done: false, probe: None }
    }

    pub(super) fn poll(&mut self, console_ready: bool) -> bool {
        if self.done {
            self.poll_probe();
            return true;
        }
        if !console_ready {
            self.ready_since = None;
            return true;
        }
        let now = timer::monotonic_ns();
        let since = *self.ready_since.get_or_insert(now);
        // Wait 1.5 s after DTR asserts so brief `apple-img ping` probes get their Stage-2 reply
        // before synchronous AVD hardware execution starts.
        if now.saturating_sub(since) < 1_500_000_000 {
            return true;
        }
        self.done = true;
        let _ = apple_wdt::arm_recovery(30);
        let seam_pre = apple_hw::seam_faults();
        let serror_pre = apple_hw::serror_pending();
        alog!("[avd-test] === BARE-METAL DIRECT-AP AVD v4 SELFTEST START ===");

        let Some(adt) = find_adt(&self.reserved) else {
            alog!("[avd-test] FAIL: ADT not found in reserved RAM");
            let _ = apple_wdt::arm_recovery(30);
            return true;
        };
        let graph = match adt.media_graph() {
            Ok(g) => g,
            Err(e) => {
                alog!("[avd-test] FAIL: ADT media_graph parse error: {e:?}");
                let _ = apple_wdt::arm_recovery(30);
                return true;
            }
        };

        let mut engine = match AppleAvdEngine::open(self.chip, &graph) {
            Ok(e) => e,
            Err(e) => {
                alog!("[avd-test] FAIL: AppleAvdEngine::open: {e}");
                alog!("[avd-test] === BARE-METAL DIRECT-AP AVD v4 SELFTEST COMPLETE ===");
                let _ = apple_wdt::arm_recovery(30);
                return true;
            }
        };

        // Gate D1: Standalone CAVLC Baseline `128x96` IDR + P1 + P2 exact pixel verification.
        if !selftest_clip::AU_0_IDR.is_empty() {
            match engine.open_session(CODEC_H264) {
                Ok(sid) => {
                    let aus = [selftest_clip::AU_0_IDR, selftest_clip::AU_1_P, selftest_clip::AU_2_P];
                    let nv12_len = (selftest_clip::CLIP_W * selftest_clip::CLIP_H * 3 / 2) as usize;
                    let y_len = (selftest_clip::CLIP_W * selftest_clip::CLIP_H) as usize;
                    let mut nv12 = vec![0u8; nv12_len];
                    let mut all_ok = true;
                    for (idx, au) in aus.iter().enumerate() {
                        let mut meta = AvdFrameMetaC::default();
                        match engine.decode_packet(sid, au, idx as i64 * 333_333, &mut nv12, &mut meta) {
                            Ok(n) if n == nv12_len => {
                                let y_crc = crc32_ieee(&nv12[..y_len]);
                                let uv_crc = crc32_ieee(&nv12[y_len..]);
                                let y_sum: u64 = nv12[..y_len].iter().map(|&b| u64::from(b)).sum();
                                let uv_sum: u64 = nv12[y_len..].iter().map(|&b| u64::from(b)).sum();
                                let (exp_yc, exp_uc) = selftest_clip::EXPECTED_CRC32[idx];
                                let (exp_ys, exp_us) = selftest_clip::EXPECTED_SUM[idx];
                                let exact = y_crc == exp_yc && uv_crc == exp_uc && y_sum == exp_ys && uv_sum == exp_us;
                                if !exact {
                                    all_ok = false;
                                }
                                alog!(
                                    "[avd-test] D1 CAVLC frame#{idx} {}x{} dec={}us y_crc={y_crc:#010x} (exp {exp_yc:#010x}) uv_crc={uv_crc:#010x} (exp {exp_uc:#010x}) y_sum={y_sum} uv_sum={uv_sum} exact={exact}",
                                    meta.width, meta.height, meta.decode_us,
                                );
                            }
                            other => {
                                all_ok = false;
                                alog!("[avd-test] D1 CAVLC frame#{idx} FAIL: {other:?}");
                            }
                        }
                    }
                    let _ = engine.close_session(sid);
                    alog!("[avd-test] GATE D1 (Standalone CAVLC 128x96 IDR+P1+P2): {}", if all_ok { "PASS" } else { "FAIL" });
                }
                Err(e) => alog!("[avd-test] D1 open_session FAIL: errno={e}"),
            }
        }

        // Gate D2: Live `1920x1080` High-Profile CABAC (`AVE` -> `AVD v4`) loopback + coexistence.
        #[cfg(feature = "board-apple")]
        if graph.scalers[0].is_some() && graph.ave.is_some() {
            use apple_ave::AveCodec;
            const W: u32 = 1920;
            const H: u32 = 1080;
            match super::apple_video::open_resident_pipeline(self.chip, &self.reserved, AveCodec::H264, W, H, 60, 12_000) {
                Ok(vid_handoff) => {
                    let vctx = vid_handoff.ctx;
                    let enc_rgbx_addr = vid_handoff.encode_rgbx_fn;
                    type EncRgbxFn = extern "C" fn(u64, *const u32, u32, u32, u32, *mut u8, usize, *mut u32) -> i64;
                    // SAFETY: `vid_handoff` was freshly built by `apple_video::open_resident_pipeline`.
                    let enc_rgbx: EncRgbxFn = unsafe { core::mem::transmute(enc_rgbx_addr as usize) };

                    let mut rgbx = vec![0u32; (W * H) as usize];
                    let mut au_buf = vec![0u8; 2 << 20];
                    let mut nv12 = vec![0u8; (W * H * 3 / 2) as usize];
                    let y_len = (W * H) as usize;

                    if let Ok(sid) = engine.open_session(CODEC_H264) {
                        let mut d2_ok = true;
                        let mut total_dec_us = 0u64;
                        // The encoder's SPS says nothing of reordering, so the decoder holds pictures back: they
                        // come with later calls or the flush, and `pts_100ns` tells which one it is.
                        const FRAMES: usize = 4;
                        const FRAME_100NS: i64 = 166_667;
                        let mut shown = 0usize;
                        let mut check = |nv12: &[u8], meta: &AvdFrameMetaC| {
                            let frame = shown;
                            shown += 1;
                            if meta.pts_100ns != frame as i64 * FRAME_100NS {
                                alog!("[avd-test] D2 1080p picture#{frame} FAIL: pts={}", meta.pts_100ns);
                                d2_ok = false;
                            }
                            total_dec_us += u64::from(meta.decode_us);
                            // Sample center row `y = 540` across all 8 bars (offset by shift) for both Y and UV.
                            let row = 540usize * W as usize;
                            let uv_row = y_len + 270usize * W as usize;
                            let mut bar_y = [0u8; 8];
                            let mut bar_u = [0u8; 8];
                            let mut bar_v = [0u8; 8];
                            for bar in 0..8usize {
                                let cx = ((bar * 240 + 120 + W as usize) - frame * 32) % W as usize;
                                bar_y[bar] = nv12[row + cx];
                                let uv_x = cx & !1;
                                bar_u[bar] = nv12[uv_row + uv_x];
                                bar_v[bar] = nv12[uv_row + uv_x + 1];
                            }
                            // Limited-range BT.709 targets for r/g/b in {24, 220}:
                            // Bar 0 = Dark (Y~37), Bar 1 = Red (Y~72, U~109, V~216),
                            // Bar 2 = Green (Y~157), Bar 4 = Blue (Y~49, U~215, V~120),
                            // Bar 7 = White (Y~205).
                            let bars_valid = bar_y[0] < 50
                                && bar_y[7] > 190
                                && bar_y[2] > bar_y[4]
                                && bar_v[1] > 180
                                && bar_u[4] > 180
                                && bar_u[1] < 120
                                && bar_v[4] <= 124;
                            if !bars_valid {
                                d2_ok = false;
                            }
                            let y_sum: u64 = nv12[..y_len].iter().map(|&b| u64::from(b)).sum();
                            alog!(
                                "[avd-test] D2 1080p CABAC frame#{frame} dec={}us y_sum={y_sum} y={bar_y:?} u1/4={}/{} v1/4={}/{} ok={bars_valid}",
                                meta.decode_us,
                                bar_u[1], bar_u[4], bar_v[1], bar_v[4],
                            );
                        };
                        let mut fed_ok = true;
                        for f in 0..FRAMES as u32 {
                            // Fill 8 vertical color bars shifted slightly per frame so P-frames have motion.
                            let shift = (f as usize) * 32;
                            for x in 0..W as usize {
                                let bar = (((x + shift) * 8) / W as usize) & 7;
                                let r = if (bar & 1) != 0 { 220u32 } else { 24u32 };
                                let g = if (bar & 2) != 0 { 220u32 } else { 24u32 };
                                let b = if (bar & 4) != 0 { 220u32 } else { 24u32 };
                                rgbx[x] = (r << 16) | (g << 8) | b;
                            }
                            for y in 1..H as usize {
                                let dst_off = y * W as usize;
                                rgbx.copy_within(0..W as usize, dst_off);
                            }
                            let mut is_key = 0u32;
                            let enc_rc = enc_rgbx(
                                vctx,
                                rgbx.as_ptr(),
                                W,
                                H,
                                u32::from(f == 0),
                                au_buf.as_mut_ptr(),
                                au_buf.len(),
                                &mut is_key,
                            );
                            if enc_rc <= 0 {
                                alog!("[avd-test] D2 AVE encode frame#{f} FAIL rc={enc_rc}");
                                fed_ok = false;
                                break;
                            }
                            let au_len = enc_rc as usize;
                            alog!("[avd-test] D2 1080p CABAC frame#{f} key={is_key} au={au_len}B");
                            let mut meta = AvdFrameMetaC::default();
                            match engine.decode_packet(sid, &au_buf[..au_len], i64::from(f) * FRAME_100NS, &mut nv12, &mut meta) {
                                Ok(0) => {}
                                Ok(n) if n == nv12.len() => check(&nv12, &meta),
                                other => {
                                    alog!("[avd-test] D2 1080p AVD decode frame#{f} FAIL: {other:?}");
                                    fed_ok = false;
                                    break;
                                }
                            }
                        }
                        while fed_ok {
                            let mut meta = AvdFrameMetaC::default();
                            match engine.flush_session(sid, &mut nv12, &mut meta) {
                                Ok(0) => break,
                                Ok(n) if n == nv12.len() => check(&nv12, &meta),
                                other => {
                                    alog!("[avd-test] D2 1080p AVD flush FAIL: {other:?}");
                                    fed_ok = false;
                                }
                            }
                        }
                        if shown != FRAMES {
                            alog!("[avd-test] D2 1080p FAIL: {shown} of {FRAMES} pictures came out");
                        }
                        let d2_ok = d2_ok && fed_ok && shown == FRAMES;
                        let _ = engine.close_session(sid);
                        if d2_ok {
                            let avg_us = total_dec_us / FRAMES as u64;
                            let fps_x10 = if avg_us > 0 { 10_000_000 / avg_us } else { 0 };
                            alog!(
                                "[avd-test] GATE D2 (1920x1080 CABAC AVE->AVD loopback, 4f): PASS avg={avg_us}us (~{}.{} FPS)",
                                fps_x10 / 10,
                                fps_x10 % 10,
                            );
                        } else {
                            alog!("[avd-test] GATE D2 (1920x1080 CABAC AVE->AVD loopback): FAIL");
                        }
                    }
                    super::apple_video::quiesce_resident_pipeline();
                }
                Err(e) => alog!("[avd-test] D2 AVE open_resident_pipeline skipped: {e}"),
            }
        }

        let _ = apple_wdt::arm_recovery(30);
        self.probe = Some(ProbeRun { engine, verdicts: Vec::new(), next_at: 0, seam_pre, serror_pre });
        true
    }

    /// Gate D3: one case, or the summary and shutdown after the last.
    fn poll_probe(&mut self) {
        let Some(run) = self.probe.as_mut() else { return };
        if timer::monotonic_ns() < run.next_at {
            return;
        }
        let _ = apple_wdt::arm_recovery(30);
        let i = run.verdicts.len();
        if let Some(case) = PROBE_CASES.get(i).filter(|_| run.engine.is_healthy()) {
            alog!("[avd-probe] case {i:02} {}", case.name);
            let verdict = run.engine.run_probe_case(case);
            alog!("[avd-probe] case {i:02} {} -> {verdict}", case.name);
            run.verdicts.push(verdict);
            run.next_at = timer::monotonic_ns() + 100_000_000;
            return;
        }
        let Some(ProbeRun { engine, verdicts, seam_pre, serror_pre, .. }) = self.probe.take() else { return };
        alog!("[avd-probe] SUMMARY {i}/{} cases healthy={}", PROBE_CASES.len(), engine.is_healthy());
        for (i, (case, verdict)) in PROBE_CASES.iter().zip(&verdicts).enumerate() {
            alog!("[avd-probe] SUMMARY {i:02} {verdict:7} {}{}", case.name, if case.ships() { "" } else { " (comparison)" });
        }
        let shipping_ok = PROBE_CASES.iter().enumerate().all(|(i, c)| !c.ships() || verdicts.get(i) == Some(&"EXACT"));
        alog!("[avd-test] GATE D3 (128x96 I/P/B GOPs, every B kind with the shipping words): {}", if shipping_ok { "PASS" } else { "FAIL" });

        let sd = engine.shutdown();
        alog!(
            "[avd-test] shutdown={sd:?} seam={seam_pre}->{} serror={serror_pre}->{}",
            apple_hw::seam_faults(),
            apple_hw::serror_pending(),
        );
        alog!("[avd-test] === BARE-METAL DIRECT-AP AVD v4 SELFTEST COMPLETE ===");
        // Keep a rolling 20 s AP watchdog armed after selftest so any host/teardown stall
        // automatically returns cleanly to Stage-1 instead of hanging.
        let _ = apple_wdt::arm_recovery(20);
    }
}
