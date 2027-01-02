//! Live AGX G16G bring-up on the Apple M4 (`t8132`), staged so the console drains between
//! steps: power and `sgx` preparation, the firmware boot image inside the borrowed UAT root,
//! the `gfx-asc` RTKit handshake, device open and the opening barrier, then a compute fill, a
//! 3D clear and a textured quad rendered into the surface the HDMI pipe scans out.
//!
//! The firmware and the GPU reach kernel RAM through the UAT, which no DART bounds: every page
//! handed to them stays allocated, and `DMA_OWNER_GPU` keeps kexec off while they run. The
//! recovery watchdog is armed for the whole sequence, so a stalled bus access ends in a reset.
use super::super::{apple_mmu, mm_heap, mmu::phys_to_virt, timer};
use super::apple_display::HdmiScanoutHandoff;
use super::apple_hw::{self, Regs};
use super::apple_m0_contract::{adt_number, Sapt};
use super::apple_wdt;
use alloc::{collections::VecDeque, vec, vec::Vec};
use apple_agx::fw::{
    open_control, prepare_control, request_power, submit_barrier, AgxSession, BootConfig, BootImage,
    FirmwareWindow, FwError, GfxHandshake, GfxRtkitTransport, InitDataHeader, PerfLevel, RtkitMgmt,
    RtkitPower, SystemBuffers, ThermalPolicy, CONTROL_AUX, CONTROL_DATA, EP_DOORBELL,
    MSG_DEVICE_CONTROL_KICK, ROOT_ADDRESS, STATUS_A,
};
use apple_agx::payload::{
    allocate_work_slot, ComputeWork, OperandLayout, OperandPool, RenderPass, RenderScratch, RenderWork,
    TvbPool, WorkLane, COMPUTE_STATS, CONTEXT_BASE, RENDER_SLOT_BYTES, WORK_BASE,
};
use apple_agx::regs::{
    self, AgxMemError, GfxAscMailbox, SgxRegs, GFX_ASC_MMIO_BASE, GFX_ASC_MMIO_SIZE, GFX_HANDOFF_PA,
    GFX_SHARED_REGION_PA, GFX_SHARED_REGION_SIZE, GPTBAT_PA, GPTBAT_PA_LIMIT, GPTBAT_SIZE,
    GPU_PERF_BASE_PSTATE, GFX_SHARED_L2_PA, IOP_GFX_DATA_VA, PRELOADED_FW_VM_SPAN,
    IOP_GFX_TEXT_VA, META_SW_IRQ1_BASE, PMP_REPORT_PA, PS_GFX_PA,
    SGX_MMIO_BASE, SGX_MMIO_SIZE, T8132_PERF_STATES,
};
use apple_agx::ring::{
    allocate_queue, publish_work, queue_event, DeviceControlEntry, G16Event, LaneSubmission, RingError,
    SubmittedLane, TxChannel,
};
use apple_agx::uat::{initialize_cold_handoff, UatBarrierOps, UatMapFlags as Flags, UatTableManager, UAT_PAGE_SIZE};
use apple_agx::{
    build_apple9_clear_3d_pass, build_apple9_compute_fill_cdm_at, build_apple9_hal_draw_pass,
    build_apple9_textured_quad_pass, AgxMmio, Apple9HalDraw, ComputeFillPattern,
    LinearSurfaceTarget, PixelFormat, PrimitiveTopology, SamplerDesc, Texture2dDesc,
    TextureLayoutKind, UatMemory, AGX_ZERO_PAGE_ADDRESS, DRAW_COLOR_PREMUL, PANEL_STRAIGHT,
    TEXTURE_REPLACE,
};
use core::arch::asm;
use core::cell::Cell;
use core::fmt::Write;
use makepad_os_apple_core::apple_adt::AdtView;
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::crc32::crc32_ieee;
use makepad_os_core::dtb::DtbMemRegion;

macro_rules! glog {
    ($($arg:tt)*) => {{ let _ = writeln!(apple_hw::LogWriter, $($arg)*); }};
}

const PAGE: usize = UAT_PAGE_SIZE as usize;
const PAGE_ORDER: usize = mm_heap::order_for(PAGE, PAGE);
const _: () = assert!(PAGE_ORDER == 0);
/// Bounded waits: handshake/control polls use `POLL_US`; hot GPU retirement spins at `RETIRE_POLL_US`.
const POLLS: u32 = 5000;
const POLL_US: u64 = 200;
const RETIRE_POLL_US: u64 = 5;
const RETIRE_MAX_POLLS: u32 = 400_000; // 2.0 s at 5 us per poll
const WDT_SECS: u32 = 30;
/// How long to wait for a USB RAM-store upload before starting standalone GPU gates.
const STANDALONE_GRACE_NS: u64 = 8_000_000_000;
/// How long to wait for the HDMI scanout before rendering into a private surface instead.
const SCANOUT_WAIT_NS: u64 = 10_000_000_000;
const STAGE_GAP_NS: u64 = 150_000_000;
const SERVICE_GAP_NS: u64 = 500_000_000;
const SYSTEM_TRACE_LINES: u32 = 48;

const COMPUTE_ASID: u8 = 3;
const RENDER_ASID: u8 = 2;
const PRIORITY: u8 = 2;
/// Client `TTBR0` placement, the same in the compute and the render space.
/// Spaced by 64 MiB (`0x0400_0000`) so 4K BGRA8 (`31.64 MiB`) scanout buffers never collide.
pub(super) const SURFACE_VA: u64 = 0x20_0000_0000;
pub(super) const SURFACE1_VA: u64 = 0x20_0400_0000;
const PROBE_VA: u64 = 0x20_4000_0000;
const TEXTURE_VA: u64 = 0x20_8000_0000;
const EXEC: u64 = 1 << 40;
pub(super) const EXEC_VA: u64 = EXEC;
const COMPUTE_CODE: u64 = 0x20_c000_0000;
const COMPUTE_SCRATCH: u64 = 0x70_030e_0000;
const COMPUTE_QUEUE: u64 = 0xffff_fc23_0000_0000;
const TVB_BASE: u64 = 0xffff_fc23_0100_0000;
const RENDER_QUEUE: u64 = 0xffff_fc23_0200_0000;
const RENDER_WORK: u64 = WORK_BASE + 0x10_0000;
const RENDER_SCRATCH: u64 = CONTEXT_BASE + 0x0800_0000;
const COMMANDS: u64 = CONTEXT_BASE + 0x1000_0000;
pub(super) const COMMANDS_VA: u64 = COMMANDS;
/// The page holding the empty buffer every TA and 3D work names (§4.2).
const EMPTY_BUFFER_PAGE: u64 = 0xffff_fc20_c060_0000;
/// The table descriptor bits the firmware itself writes into its root.
const SHARED_L2_DESCRIPTOR: u64 = 0x403;
const PMGR_DOMAINS: [u32; 4] = [0x37, 0x13b, 0x13c, 0x13d];
/// Event receive ring (§3.5).
const EVENT_STATE: u64 = 0xffff_fc20_0003_f1c0;
const EVENT_RING: u64 = 0xffff_fc20_0003_f440;
/// Run G1a (compute fill), G1b (3D clear), and G2 (3D textured quad) using the native Apple9
/// (`G16G`) launch stub, descriptor, and ISA builders after Gate 0 passes.
const RENDER_GATES: bool = true;
const PROBE_SIDE: u32 = 64;
const PROBE_PIXEL: u32 = 0xff33_66cc;
const TEXTURE_SIDE: u32 = 64;
const CLEAR_RGBA: [f32; 4] = [0.2, 0.4, 0.8, 1.0];
const CLEAR_PIXEL: u32 = 0xff33_66cc;

fn dsb_sy() {
    // SAFETY: a barrier.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// Maps a page-aligned run of RAM for the CPU: through the direct map where it reaches.
pub(super) fn map_ram(pa: u64, len: u64) -> Option<u64> {
    let direct = |at: u64| apple_mmu::translate(phys_to_virt(at)).is_some_and(|(found, _)| found == at);
    if direct(pa) && direct(pa + len - UAT_PAGE_SIZE) {
        Some(phys_to_virt(pa))
    } else {
        apple_mmu::map_mmio_16k(pa, len, PteFlags::KernelRw)
    }
}

/// What this boot's Apple device tree says about the GPU: iBoot moves the firmware segments
/// and the SAPT table between builds, so none of it is assumed (§1.3).
#[derive(Clone, Copy)]
pub(super) struct Carveouts {
    pub(super) text_pa: u64,
    pub(super) data_pa: u64,
    pub(super) data_size: u64,
    pub(super) sapt: Sapt,
    /// PMGR power-state registers of the `GFX`, `GFX-ASC`, `GFX-BUSY` and `GFX-SGX` domains.
    pub(super) pmgr: [Option<u64>; 4],
    /// Optional ADT `/arm-io/sgx` `gpu-turbo-controller-input` mode (`0`, `1`, or `None`/`2`).
    pub(super) turbo_mode: Option<u32>,
}

/// Finds and parses the Apple Device Tree iBoot left in reserved RAM.
pub(super) fn find_adt(reserved: &[DtbMemRegion]) -> Option<AdtView<'static>> {
    reserved.iter().find_map(|r| Carveouts::tree_at(r.base, r.size))
}

impl Carveouts {
    /// Finds the device tree iBoot left in reserved RAM and reads the GPU regions from it. The
    /// regions the driver addresses by constant must be where it expects them.
    pub(super) fn find(reserved: &[DtbMemRegion]) -> Result<Self, &'static str> {
        let adt = find_adt(reserved).ok_or("no Apple device tree in reserved memory")?;
        let node = |path| adt.find_path(path).ok_or("the Apple device tree lacks a GPU node");
        let (sgx, asc) = (node("/arm-io/sgx")?, node("/arm-io/gfx-asc")?);
        // `segment-ranges`: per segment a physical base, a virtual base, a remap base and a size.
        let segments = asc.prop("segment-ranges").filter(|v| v.len() == 64).ok_or("gfx-asc does not list two segments")?;
        let word = |at: usize| u64::from_le_bytes(segments[at..at + 8].try_into().unwrap_or_default());
        let (text_pa, text_size, data_va) = (word(0), word(24) & 0xffff_ffff, word(40));
        let turbo_mode = adt_number(&sgx, "gpu-turbo-controller-input").ok().map(|v| v as u32);
        let found = Self {
            text_pa, data_pa: adt_number(&sgx, "gfx-data-base")?, data_size: adt_number(&sgx, "gfx-data-size")?,
            sapt: Sapt::find(&adt, reserved)?,
            pmgr: PMGR_DOMAINS.map(|id| adt.resolve_pmgr_ps_reg(id)),
            turbo_mode,
        };
        let tag = adt.find_path("/chosen").and_then(|n| n.prop("firmware-version"))
            .and_then(|v| core::str::from_utf8(v.split(|&b| b == 0).next()?).ok()).unwrap_or("?");
        glog!("[agx] ADT {tag}: text {text_pa:#x}+{text_size:#x} data {:#x}+{:#x} at {data_va:#x} sapt {:#x} x {:#x} turbo={:?}",
            found.data_pa, found.data_size, found.sapt.pa, found.sapt.entries, found.turbo_mode);
        let fixed = [("gpu-region-base", GPTBAT_PA), ("gfx-shared-region-base", GFX_SHARED_REGION_PA),
            ("gfx-shared-l2-region-base", GFX_SHARED_L2_PA), ("gfx-handoff-base", GFX_HANDOFF_PA)];
        for (key, expected) in fixed {
            if adt_number(&sgx, key)? != expected {
                return Err("the UAT regions are not where the driver expects them");
            }
        }
        if word(32) != found.data_pa || data_va != IOP_GFX_DATA_VA || text_size + found.data_size != PRELOADED_FW_VM_SPAN {
            return Err("the firmware segments are not the size the driver expects");
        }
        let aligned = [text_pa, found.data_pa, found.data_size].iter().all(|v| v & (UAT_PAGE_SIZE - 1) == 0);
        if !aligned || found.data_size == 0 {
            return Err("the GPU regions of the Apple device tree are not page runs");
        }
        Ok(found)
    }

    /// The device tree starting at `pa`, if one does: its length is not recorded, so the
    /// shortest page run that parses whole is taken.
    fn tree_at(pa: u64, size: u64) -> Option<AdtView<'static>> {
        if pa & (UAT_PAGE_SIZE - 1) != 0 || size < UAT_PAGE_SIZE {
            return None;
        }
        let head = map_ram(pa, UAT_PAGE_SIZE)?;
        // SAFETY: one mapped page of boot-time RAM that nothing writes.
        let first = unsafe { core::slice::from_raw_parts(head as *const u8, 40) };
        let count = |at: usize| u32::from_le_bytes([first[at], first[at + 1], first[at + 2], first[at + 3]]);
        let name = first[8..40].split(|&b| b == 0).next().unwrap_or_default();
        if !(1..=256).contains(&count(0)) || count(4) > 256 || name.is_empty() || !name.iter().all(u8::is_ascii_graphic) {
            return None;
        }
        let size = size & !(UAT_PAGE_SIZE - 1);
        let va = map_ram(pa, size)?;
        (1..=size / UAT_PAGE_SIZE).find_map(|pages| {
            // SAFETY: inside the run just mapped; boot-time RAM that nothing writes.
            let bytes = unsafe { core::slice::from_raw_parts(va as *const u8, (pages * UAT_PAGE_SIZE) as usize) };
            AdtView::parse(bytes).ok()
        })
    }
}

/// One physical run mapped write-back for the CPU: an iBoot carveout or the scanout surface.
struct Window {
    pa: u64,
    len: u64,
    va: u64,
}

/// Physical RAM as the UAT manager sees it: 16 KiB heap frames of the direct map, plus the
/// GPU carveouts. CPU writes are cleaned to the point of coherency as they land and reads
/// clean and invalidate first, so neither side reads the other's stale lines.
struct GpuMem {
    windows: Vec<Window>,
    /// The last direct-map page a table walk confirmed.
    checked: Cell<u64>,
    pages: usize,
    /// Zeroed and cleaned pages of the last run, not handed out yet.
    spare: Vec<u64>,
}

/// Pages taken from the frame allocator, zeroed and cleaned at once: 256 KiB.
const RUN_ORDER: usize = 4;

impl Drop for GpuMem {
    fn drop(&mut self) {
        for &pa in &self.spare { mm_heap::free_frames(pa, PAGE_ORDER); }
    }
}

impl GpuMem {
    /// Fills `spare` from one contiguous run, or a single page where RAM is too fragmented.
    fn refill(&mut self) -> Result<(), AgxMemError> {
        self.spare.try_reserve(1 << RUN_ORDER).map_err(|_| AgxMemError::OutOfMemory)?;
        let (pa, pages) = match mm_heap::alloc_run(RUN_ORDER) {
            Some(pa) => (pa, 1 << RUN_ORDER),
            None => (mm_heap::alloc_frames(PAGE_ORDER).ok_or(AgxMemError::OutOfMemory)?, 1),
        };
        let run = (0..pages as u64).map(|i| pa + i * UAT_PAGE_SIZE);
        if pa + pages as u64 * UAT_PAGE_SIZE > GPTBAT_PA_LIMIT {
            run.for_each(|pa| mm_heap::free_frames(pa, PAGE_ORDER));
            return Err(AgxMemError::OutOfBounds);
        }
        // SAFETY: fresh frames of the direct map that nobody else holds.
        unsafe { mm_heap::zero_frames(pa, pages * PAGE) };
        apple_hw::dcache_clean_range(phys_to_virt(pa), pages * PAGE);
        // Lowest first off the end.
        self.spare.extend(run.rev());
        Ok(())
    }

    fn add_window(&mut self, pa: u64, len: u64) -> Result<(), &'static str> {
        let va = map_ram(pa, len).ok_or("GPU carveout does not map")?;
        glog!("[agx] window {pa:#x}+{len:#x} {}", if va == phys_to_virt(pa) { "in the direct map" } else { "mapped write-back" });
        self.windows.push(Window { pa, len, va });
        Ok(())
    }

    fn va(&self, pa: u64, len: usize) -> Result<u64, AgxMemError> {
        let end = pa.checked_add(len as u64).ok_or(AgxMemError::OutOfBounds)?;
        if let Some(w) = self.windows.iter().find(|w| pa >= w.pa && end <= w.pa + w.len) {
            return Ok(w.va + (pa - w.pa));
        }
        let page = pa & !(UAT_PAGE_SIZE - 1);
        if end > page + UAT_PAGE_SIZE {
            return Err(AgxMemError::OutOfBounds);
        }
        let va = phys_to_virt(pa);
        if self.checked.get() != page {
            if !apple_mmu::translate(va).is_some_and(|(found, _)| found == pa) {
                return Err(AgxMemError::OutOfBounds);
            }
            self.checked.set(page);
        }
        Ok(va)
    }
}

impl UatBarrierOps for GpuMem {
    fn dc_cvac(&self, line_pa: u64) {
        if let Ok(va) = self.va(line_pa & !63, 64) {
            // SAFETY: cache maintenance on a mapped line.
            unsafe { asm!("dc cvac, {}", in(reg) va, options(nostack, preserves_flags)) };
        }
    }
    fn dsb_oshst(&self) {
        // SAFETY: a barrier.
        unsafe { asm!("dsb oshst", options(nostack, preserves_flags)) };
    }
    fn dsb_osh(&self) {
        // SAFETY: a barrier.
        unsafe { asm!("dsb osh", options(nostack, preserves_flags)) };
    }
    fn isb(&self) {
        // SAFETY: a barrier.
        unsafe { asm!("isb", options(nostack, preserves_flags)) };
    }
    // The outer-shareable invalidations reach the UAT (§2.4). They are spelled as `sys` so the
    // assembler needs no ARMv8.4 extension: `tlbi aside1os`, `vae1os` and `vaae1os`.
    fn aside1os(&self, operand: u64) {
        // SAFETY: drops translations only; the kernel's own are walked again.
        unsafe { asm!("sys #0, c8, c1, #2, {}", in(reg) operand, options(nostack, preserves_flags)) };
    }
    fn vae1os(&self, operand: u64) {
        // SAFETY: as `aside1os`.
        unsafe { asm!("sys #0, c8, c1, #1, {}", in(reg) operand, options(nostack, preserves_flags)) };
    }
    fn vaae1os(&self, operand: u64) {
        // SAFETY: as `aside1os`.
        unsafe { asm!("sys #0, c8, c1, #3, {}", in(reg) operand, options(nostack, preserves_flags)) };
    }
}

impl UatMemory for GpuMem {
    fn alloc_page_16k(&mut self) -> Result<u64, AgxMemError> {
        if self.spare.is_empty() { self.refill()?; }
        let pa = self.spare.pop().ok_or(AgxMemError::OutOfMemory)?;
        self.pages += 1;
        Ok(pa)
    }
    fn free_page_16k(&mut self, pa: u64) -> Result<(), AgxMemError> {
        if pa & (UAT_PAGE_SIZE - 1) != 0 || self.windows.iter().any(|w| pa >= w.pa && pa < w.pa + w.len) {
            return Err(AgxMemError::InvalidArg);
        }
        mm_heap::free_frames(pa, PAGE_ORDER);
        self.pages = self.pages.saturating_sub(1);
        Ok(())
    }
    // G16G firmware and GPU RAM is hardware-coherent with write-back CPU mappings (§2.4):
    // plain loads and stores, ordered by the callers' `dsb sy` before each doorbell. Lines are
    // cleaned only for page-table, `TTBAT` and handoff edits and for `clean_invalidate`.
    fn read_bytes(&self, pa: u64, dst: &mut [u8]) -> Result<(), AgxMemError> {
        let va = self.va(pa, dst.len())?;
        // SAFETY: `va` covers `dst.len()` mapped bytes of coherent GPU-shared RAM.
        unsafe { core::ptr::copy_nonoverlapping(va as *const u8, dst.as_mut_ptr(), dst.len()) };
        Ok(())
    }
    fn write_bytes(&mut self, pa: u64, src: &[u8]) -> Result<(), AgxMemError> {
        let va = self.va(pa, src.len())?;
        // SAFETY: as `read_bytes`.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), va as *mut u8, src.len()) };
        Ok(())
    }
    fn clean_invalidate(&mut self, pa: u64, len: usize) {
        if let Ok(va) = self.va(pa, len) {
            apple_hw::dma_sync(va, len);
        }
    }
    fn invalidate_range(&mut self, _pa: u64, _len: usize) {
        dsb_sy();
    }
    fn dsb_sy(&self) {
        dsb_sy();
    }
}

/// The raw `gfx-asc` mailbox, and what arrived on the application endpoints.
struct Link {
    asc: Regs,
    app: VecDeque<(u8, u64)>,
    sent: u32,
    received: u32,
    traced: u32,
    crashed: bool,
}

impl Link {
    fn try_recv(&mut self) -> Option<(u8, u64)> {
        let msg = GfxAscMailbox::new(&self.asc, &dsb_sy).try_recv_msg()?;
        self.received += 1;
        Some(msg)
    }
}

impl GfxRtkitTransport for Link {
    fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.send_ep(0, (5 << 52) | (u64::from(ep) << 32) | 2)
    }
    fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.send_ep(0, (5 << 52) | (u64::from(ep) << 32) | 1)
    }
    fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        let deadline = timer::monotonic_ns() + 100_000_000;
        loop {
            match GfxAscMailbox::new(&self.asc, &dsb_sy).send_msg(ep, msg) {
                Ok(()) => {
                    self.sent += 1;
                    return Ok(());
                }
                Err(AgxMemError::Busy) if timer::monotonic_ns() < deadline => timer::delay_us(50),
                Err(e) => return Err(e.into()),
            }
        }
    }
    fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError> {
        let at = self.app.iter().position(|&(from, _)| from == ep);
        Ok(at.and_then(|i| self.app.remove(i)).map(|(_, msg)| msg))
    }
    // The handshake never changes power state on its own link: `Pumped` owns the
    // acknowledgement wait, which must keep answering the system endpoints.
    fn set_iop_power(&mut self, _state: u16) -> Result<(), FwError> {
        Err(FwError::InvalidState)
    }
    fn set_ap_power(&mut self, _state: u16) -> Result<(), FwError> {
        Err(FwError::InvalidState)
    }
    fn delay_ms(&mut self, ms: u32) {
        timer::delay_us(u64::from(ms) * 1000);
    }
}

/// Where the firmware keeps its system buffers: all inside its own preloaded data segment.
#[derive(Default)]
struct Buffers {
    crashlog: Option<(u64, u64)>,
    host_requests: u32,
}

impl SystemBuffers for Buffers {
    fn map_firmware_wb(&mut self, pa: u64, bytes: u64) -> Result<(), FwError> {
        // The whole data segment is already mapped write-back.
        self.crashlog = Some((pa, bytes));
        Ok(())
    }
    fn buffer_iova(&mut self, _ep: u8, offered: u64, _bytes: u64) -> Result<u64, FwError> {
        if offered == 0 {
            self.host_requests += 1;
            return Err(FwError::Transport("gfx-asc asked the host for a system buffer"));
        }
        Ok(offered)
    }
}

/// The transport the driver sees: every wait also answers the system endpoints.
struct Pumped<'a> {
    link: &'a mut Link,
    handshake: &'a mut GfxHandshake,
    buffers: &'a mut Buffers,
    firmware: &'a FirmwareWindow,
}

impl Pumped<'_> {
    fn pump(&mut self) {
        self.drain(false);
    }

    /// Queues application traffic and answers the system endpoints. With `mgmt`, the first
    /// endpoint-`0` message is returned to the caller instead.
    fn drain(&mut self, mgmt: bool) -> Option<u64> {
        while let Some((ep, msg)) = self.link.try_recv() {
            if ep >= 0x20 {
                self.link.app.push_back((ep, msg));
                continue;
            }
            if mgmt && ep == 0 {
                return Some(msg);
            }
            if self.link.traced < SYSTEM_TRACE_LINES {
                self.link.traced += 1;
                glog!("[agx] rtkit ep={ep:#x} msg={msg:#018x}");
            }
            if ep == 1 && self.handshake.ready() {
                self.link.crashed = true;
            }
            if let Err(e) = self.handshake.receive(self.link, self.buffers, self.firmware, ep, msg) {
                glog!("[agx] rtkit ep={ep:#x} msg={msg:#018x} refused: {e:?}");
            }
        }
        None
    }
}

impl RtkitMgmt for Pumped<'_> {
    fn post(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        self.link.send_ep(ep, msg)
    }
    fn next_mgmt(&mut self) -> Option<u64> {
        self.drain(true)
    }
    fn pause(&mut self) {
        timer::delay_us(POLL_US);
    }
}

impl GfxRtkitTransport for Pumped<'_> {
    fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.link.start_endpoint(ep)
    }
    fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.link.stop_endpoint(ep)
    }
    fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        self.link.send_ep(ep, msg)
    }
    fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError> {
        self.pump();
        self.link.recv_ep(ep)
    }
    fn set_iop_power(&mut self, state: u16) -> Result<(), FwError> {
        request_power(self, RtkitPower::Iop, state, POLLS)
    }
    fn set_ap_power(&mut self, state: u16) -> Result<(), FwError> {
        request_power(self, RtkitPower::Ap, state, POLLS)
    }
    fn delay_ms(&mut self, ms: u32) {
        for _ in 0..ms {
            self.pump();
            timer::delay_us(1000);
        }
    }
    fn poll_wait(&mut self) {
        self.pump();
        timer::delay_us(POLL_US);
    }
}

/// The surface the gates render into.
#[derive(Clone, Copy)]
struct Surface {
    pa: u64,
    width: u32,
    height: u32,
    stride: u32,
    hdmi: bool,
}

impl Surface {
    fn bytes(&self) -> u64 {
        (u64::from(self.stride) * u64::from(self.height)).next_multiple_of(UAT_PAGE_SIZE)
    }
    fn target(&self) -> Result<LinearSurfaceTarget, FwError> {
        LinearSurfaceTarget::new(SURFACE_VA, self.width, self.height, self.stride, PixelFormat::B8G8R8A8Unorm)
            .map_err(|_| FwError::InvalidState)
    }
}

/// What a readback found: pixels are little-endian `0xAARRGGBB`.
struct Readback {
    matched: u64,
    nonzero: u64,
    total: u64,
    crc: u32,
    samples: [u32; 4],
}

/// Reads `width` x `height` pixels at `va` after dropping the CPU's cached copy.
fn read_back(va: u64, width: u32, height: u32, stride: u32, expect: impl Fn(u32, u32) -> u32) -> Readback {
    let bytes = stride as usize * height as usize;
    apple_hw::dma_sync(va, bytes);
    // SAFETY: the caller mapped `bytes` of surface at `va`; the GPU has retired its work.
    let data = unsafe { core::slice::from_raw_parts(va as *const u8, bytes) };
    let pixel = |x: u32, y: u32| {
        let at = y as usize * stride as usize + x as usize * 4;
        u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
    };
    let (mut matched, mut nonzero) = (0, 0);
    for y in 0..height {
        for x in 0..width {
            let p = pixel(x, y);
            matched += u64::from(p == expect(x, y));
            nonzero += u64::from(p != 0);
        }
    }
    Readback {
        matched,
        nonzero,
        total: u64::from(width) * u64::from(height),
        crc: crc32_ieee(data),
        samples: [pixel(0, 0), pixel(width - 1, 0), pixel(width / 2, height / 2), pixel(width - 1, height - 1)],
    }
}

fn gradient(x: u32, y: u32) -> u32 {
    (x & 0xff) | ((y & 0xff) << 8) | (((x ^ y) & 0xff) << 16) | 0xff00_0000
}

/// The test texture as R8G8B8A8 texels: four coloured quadrants, each an 8-texel checker of
/// the full and the half colour.
fn texel(x: u32, y: u32) -> [u8; 4] {
    let half = TEXTURE_SIDE / 2;
    let [r, g, b] = match (x < half, y < half) {
        (true, true) => [255, 32, 32],
        (false, true) => [32, 255, 32],
        (true, false) => [32, 64, 255],
        (false, false) => [255, 255, 255],
    };
    let dim = |c: u8| if (x / 8 + y / 8) % 2 == 0 { c } else { c / 2 };
    [dim(r), dim(g), dim(b), 255]
}

fn perf_levels() -> Vec<PerfLevel> {
    // One level per distinct core voltage (§3.3); the SRAM rail never drops below 780 mV.
    let top = T8132_PERF_STATES.iter().map(|s| s.freq_mhz).max().unwrap_or(1).max(1);
    let mut levels = vec![PerfLevel::default()];
    let mut last_mv = T8132_PERF_STATES[0].volt_mv;
    for (index, state) in T8132_PERF_STATES.iter().enumerate().skip(1) {
        let (index, relative) = (index as u32, state.freq_mhz * 100 / top);
        if state.volt_mv == last_mv && levels.len() > 1 {
            let level = levels.last_mut().unwrap();
            (level.freq_b_mhz, level.relative_b, level.index_b) = (state.freq_mhz, relative, index);
        } else {
            levels.push(PerfLevel {
                freq_a_mhz: state.freq_mhz, freq_b_mhz: state.freq_mhz, core_mv: state.volt_mv,
                sram_mv: state.volt_mv.max(780), relative_a: relative, relative_b: relative,
                index_a: index, index_b: index,
            });
            last_mv = state.volt_mv;
        }
    }
    levels
}

struct Compute {
    pool: OperandPool,
    counter: u32,
    code_mapped: u64,
}

struct Render {
    pool: OperandPool,
    tvb: TvbPool,
    counter: u32,
    commands: u64,
    scratch: u64,
    zero_page: Vec<u8>,
    slot_buf: Vec<u8>,
}

pub(super) struct Live {
    sgx: Regs,
    mem: GpuMem,
    uat: UatTableManager,
    link: Link,
    handshake: GfxHandshake,
    buffers: Buffers,
    firmware: FirmwareWindow,
    session: AgxSession,
    revision: u8,
    /// Faults found by `check_fault`, and its reads that found none.
    faults: Cell<u32>,
    fault_reads: Cell<u32>,
    surface: Surface,
    carve: Carveouts,
    pmgr: Vec<Regs>,
    compute: Option<Compute>,
    render: Option<Render>,
}

/// Borrows the transport out of a [`Live`] next to its other fields.
macro_rules! transport {
    ($live:expr) => {
        Pumped { link: &mut $live.link, handshake: &mut $live.handshake, buffers: &mut $live.buffers, firmware: &$live.firmware }
    };
}

/// One lane to wait on, with the addresses its retirement is read from (§3.5).
struct Wait {
    name: &'static str,
    lane: SubmittedLane,
    driver_stamp: u64,
    target: u32,
    notifier: u64,
    shared_notifier: u64,
    total: u32,
    render: bool,
}

impl Live {
    /// Reads the fault registers. They sit in the GPU's own power domain, which the firmware
    /// drops when idle and where a read aborts: this runs only right after the firmware worked,
    /// and not once the domain reports itself gated (a latched fault keeps it up).
    fn check_fault(&self) {
        if self.sgx.read(regs::FNDR_GPC_PSTATE_CTL).is_ok_and(|v| {
            v & regs::FNDR_GPC_PSTATE_GATED != 0 || v & regs::FNDR_GPC_PSTATE_MASK == 0
        }) {
            return;
        }
        let before = apple_hw::seam_faults();
        let fault = SgxRegs::new(&self.sgx).fault();
        if apple_hw::seam_faults() != before {
            glog!("[agx] sgx fault registers abort on read (power {:x?})", self.power_words());
        } else if fault.valid {
            self.faults.set(self.faults.get() + 1);
            glog!("[agx] GPU fault {fault:x?}");
        } else {
            self.fault_reads.set(self.fault_reads.get() + 1);
        }
    }

    pub(super) fn fault_count(&self) -> u32 {
        self.faults.get()
    }

    pub(super) fn primary_surface(&self) -> (u64, u64, u32, u32, u32) {
        (SURFACE_VA, self.surface.pa, self.surface.width, self.surface.height, self.surface.stride)
    }

    pub(super) fn map_extra_scanout(&mut self, va: u64, pa: u64, bytes: u64) -> Result<(), FwError> {
        self.mem.add_window(pa, bytes).map_err(FwError::Transport)?;
        self.uat.map_range(&mut self.mem, RENDER_ASID, va, pa, bytes, Flags::GPU_SHARED_RW)?;
        self.uat.invalidate_tlb(&self.mem, RENDER_ASID)?;
        Ok(())
    }

    pub(super) fn ensure_render_rw(&mut self, base_va: u64, mapped: &mut u64, needed: u64) -> Result<(), FwError> {
        let target = needed.next_multiple_of(UAT_PAGE_SIZE);
        if target <= *mapped {
            return Ok(());
        }
        let delta = target - *mapped;
        self.uat.allocate_buffer(&mut self.mem, Some(RENDER_ASID), base_va + *mapped, delta, Flags::GPU_SHARED_RW)?;
        *mapped = target;
        self.uat.invalidate_tlb(&self.mem, RENDER_ASID)?;
        Ok(())
    }

    pub(super) fn write_render_va(&mut self, va: u64, bytes: &[u8]) -> Result<(), FwError> {
        self.uat.write_virtual(&mut self.mem, Some(RENDER_ASID), va, bytes)?;
        Ok(())
    }

    pub(super) fn render_pass_raw(
        &mut self,
        pass: &RenderPass,
        payload: &[u8],
        sampler_heap: u64,
        sampler_count: u32,
    ) -> Result<u64, FwError> {
        self.render_pass_inner(pass, payload, sampler_heap, sampler_count, false)
    }

    /// What iBoot left in the borrowed firmware root, the shared L2, the handoff page and slot 0.
    fn report_root(&self) {
        let word = |pa: u64| self.mem.read_u64(pa).unwrap_or(u64::MAX);
        let live = |pa: u64, entries: u64| (0..entries).filter(|i| word(pa + i * 8) != 0).count();
        glog!("[agx] root {GFX_SHARED_REGION_PA:#x}: l1 live={}/64 [0..4]={:x?} region live={} shared_l2 live={} [0..2]={:x?}",
            live(GFX_SHARED_REGION_PA, 64), [0, 8, 16, 24].map(|o| word(GFX_SHARED_REGION_PA + o)),
            live(GFX_SHARED_REGION_PA, GFX_SHARED_REGION_SIZE / 8), live(GFX_SHARED_L2_PA, 2048),
            [0, 8].map(|o| word(GFX_SHARED_L2_PA + o)));
        if let Some(i) = (0..64).find(|i| word(GFX_SHARED_REGION_PA + i * 8) != 0) {
            let l2 = word(GFX_SHARED_REGION_PA + i * 8) & 0x3ff_ffff_c000;
            let known = self.mem.va(l2, PAGE).is_ok();
            glog!("[agx] root l1[{i}] -> l2 {l2:#x} readable={known} live={} first={:x?}", if known { live(l2, 2048) } else { 0 },
                (0..2048).map(|j| word(l2 + j * 8)).find(|&d| known && d != 0));
        }
        glog!("[agx] handoff={:x?} ttbat[0]={:x?} text live={}/2048 words", [0, 8, 16, 24].map(|o| word(GFX_HANDOFF_PA + o)),
            [0, 8].map(|o| word(GPTBAT_PA + o)), live(self.carve.text_pa, 2048));
    }

    /// Services events and device-control replies until every lane retires. Returns the
    /// microseconds the wait took.
    fn wait_retired(&mut self, waits: &[Wait], reply_queue: u64, check_hw_fault: bool) -> Result<u64, FwError> {
        let start = timer::monotonic_ns();
        let mut replies: VecDeque<DeviceControlEntry> = VecDeque::new();
        for _ in 0..=RETIRE_MAX_POLLS {
            self.trace_events();
            let mut grows = Vec::new();
            let serviced = self.session.service_events(&self.uat, &mut self.mem, &self.sgx, |event| {
                if event != G16Event::Completion {
                    glog!("[agx] event {event:?}");
                }
                if matches!(event, G16Event::Grow { .. }) {
                    grows.push(event);
                } else if let Some(reply) = event.partial_reply(reply_queue) {
                    replies.push_back(reply);
                }
                Ok(())
            });
            if let Err(e) = serviced {
                glog!("[agx] firmware ended the wait after {} us, power {:x?}", (timer::monotonic_ns() - start) / 1000, self.power_words());
                self.check_fault();
                for w in waits {
                    self.report_lane(w);
                }
                return Err(e);
            }
            for event in grows {
                let grown = match (event, self.render.as_mut()) {
                    (G16Event::Grow { slot, .. }, Some(render)) if slot == render.tvb.slot => {
                        let ok = render.tvb.grow(&mut self.uat, &mut self.mem)?;
                        glog!("[agx] TVB grow slot={slot} ok={ok} blocks={}", render.tvb.block_count());
                        ok
                    }
                    _ => false,
                };
                if let Some(reply) = event.growth_reply(grown) {
                    replies.push_back(reply);
                }
            }
            let mut kick = false;
            while let Some(reply) = replies.front() {
                match reply.publish(&self.uat, &mut self.mem, &self.sgx) {
                    Err(FwError::Ring(RingError::Full)) => break,
                    result => result?,
                }
                kick = true;
                replies.pop_front();
            }
            let mut transport = transport!(self);
            if kick {
                transport.send_ep(EP_DOORBELL, MSG_DEVICE_CONTROL_KICK)?;
            }
            let mut done = replies.is_empty();
            for w in waits {
                done &= w.lane.retired(&self.mem, &self.sgx, &self.uat, w.driver_stamp, w.target, w.notifier,
                    w.shared_notifier, w.total, w.render)?;
            }
            if done {
                let us = (timer::monotonic_ns() - start) / 1000;
                if check_hw_fault {
                    self.check_fault();
                }
                return Ok(us);
            }
            if transport.link.crashed {
                return Err(FwError::Transport("gfx-asc reported a crash"));
            }
            transport.pump();
            timer::delay_us(RETIRE_POLL_US);
        }
        self.check_fault();
        for w in waits {
            self.report_lane(w);
        }
        glog!("[agx] timeout diag: work_status=[{:#x}, {:#x}] app_msgs={:x?}",
            self.fw_u32(WORK_BASE + 0x76c), self.fw_u32(WORK_BASE + 0x770),
            self.link.app.iter().take(8).copied().collect::<Vec<_>>());
        Err(FwError::Timeout)
    }

    /// The PMGR state of the GPU domains, then the Fender p-state and power interrupt status.
    pub(super) fn power_words(&self) -> [u32; 6] {
        let mut words = [0; 6];
        for (word, regs) in words.iter_mut().zip(&self.pmgr) {
            *word = regs.read(0).unwrap_or(u32::MAX);
        }
        words[4] = self.sgx.read(regs::FNDR_GPC_PSTATE_CTL).unwrap_or(u32::MAX);
        words[5] = self.sgx.read(regs::FNDR_GPC_IRQ_STATUS).unwrap_or(u32::MAX);
        words
    }

    fn fw_u32(&self, va: u64) -> u32 {
        self.uat.resolve(&self.mem, None, va).and_then(|pa| Ok(self.mem.read_u32(pa)?)).unwrap_or(u32::MAX)
    }

    /// Logs the words of every pending event that is not a completion hint.
    fn trace_events(&self) {
        let (read, write) = (self.fw_u32(EVENT_STATE), self.fw_u32(EVENT_STATE + 0x20));
        let mut at = read;
        while at != write && at < 256 && write < 256 {
            let entry = EVENT_RING + u64::from(at) * 0x48;
            if self.fw_u32(entry) != 1 {
                glog!("[agx] event words {:x?}", core::array::from_fn::<u32, 18, _>(|i| self.fw_u32(entry + i as u64 * 4)));
            }
            at = (at + 1) % 256;
        }
    }

    /// The five retirement conditions of one lane, as last read.
    fn report_lane(&self, w: &Wait) {
        let read = |va: u64| self.uat.resolve(&self.mem, None, va).and_then(|pa| Ok(self.mem.read_u32(pa)?));
        glog!("[agx] {} stuck: target={:#x} fw_stamp={:x?} driver_stamp={:x?} notifier+0x94={:x?} shared+0xc={:x?}/{} done={:x?} read={:x?} head={:#x} outer={:?}/{} devctl={:?}",
            w.name, w.target, read(w.lane.pointers + 0x1040), read(w.driver_stamp), read(w.notifier + 0x94),
            read(w.shared_notifier + 12), w.total, read(w.lane.pointers), read(w.lane.pointers + 0x30), w.lane.head,
            w.lane.channel.cursors(&self.sgx), w.lane.outer_head, TxChannel::DEVICE_CONTROL.cursors(&self.sgx));
    }

    fn report_state(&self) {
        let read = |va: u64| self.uat.resolve(&self.mem, None, va).and_then(|pa| Ok(self.mem.read_u32(pa)?));
        glog!("[agx] state: session={:?} status_a+0x14={:x?} +0x1c={:x?} control+0x48={:x?} aux={:x?} devctl={:?} barrier={:?} faults={} clean_fault_reads={}",
            self.session.state(), read(STATUS_A + 0x14), read(STATUS_A + 0x1c), read(CONTROL_DATA + 0x48), read(CONTROL_AUX),
            TxChannel::DEVICE_CONTROL.cursors(&self.sgx), TxChannel::work(0, 1).map(|c| c.cursors(&self.sgx)),
            self.faults.get(), self.fault_reads.get());
        glog!("[agx] link: sent={} received={} app_pending={} host_buffer_requests={} crash={} seam_faults={} serror={} pages={}",
            self.link.sent, self.link.received, self.link.app.len(), self.buffers.host_requests, self.link.crashed,
            apple_hw::seam_faults(), apple_hw::serror_pending(), self.mem.pages);
        glog!("[agx] power {:x?}", self.power_words());
        self.report_crashlog();
    }

    fn report_crashlog(&self) {
        let Some((pa, bytes)) = self.buffers.crashlog else {
            glog!("[agx] EARLY_CRASHLOG: no buffer registered");
            return;
        };
        let mut head = [0u8; 16];
        let mut nonzero = 0u64;
        let mut chunk = [0u8; 256];
        // The firmware fills the buffer with 0xef when it registers it: only other bytes are a record.
        for off in (0..bytes).step_by(chunk.len()) {
            let n = chunk.len().min((bytes - off) as usize);
            if self.mem.read_bytes(pa + off, &mut chunk[..n]).is_err() {
                break;
            }
            if off == 0 {
                head.copy_from_slice(&chunk[..16]);
            }
            nonzero += chunk[..n].iter().filter(|&&b| b != 0 && b != 0xef).count() as u64;
        }
        let word = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
        glog!("[agx] EARLY_CRASHLOG pa={pa:#x} bytes={bytes:#x} written={nonzero} head=[{:#x}, {:#x}, {:#x}, {:#x}] {}",
            word(0), word(4), word(8), word(12), if nonzero == 0 { "empty" } else { "NOT EMPTY" });
        if nonzero == 0 {
            return;
        }
        // The printable runs of the log: the firmware's own account of why it stopped.
        let mut log = vec![0u8; (word(8) as usize).clamp(16, bytes as usize)];
        if self.mem.read_bytes(pa, &mut log).is_err() {
            return;
        }
        let at = |i: usize| u32::from_le_bytes([log[i], log[i + 1], log[i + 2], log[i + 3]]);
        glog!("[agx] crashlog words {:x?}", (0..log.len().min(0x80) / 4).map(|i| at(i * 4)).collect::<Vec<_>>());
        // Firmware addresses in the record: the faulting access is among them.
        let mut shown = 0;
        for off in (0..log.len() - 7).step_by(4) {
            let v = u64::from(at(off)) | (u64::from(at(off + 4)) << 32);
            if v >> 40 == 0xff_fffc && shown < 48 {
                shown += 1;
                glog!("[agx] crashlog +{off:#x} = {v:#x} (next {:#x})", if off + 12 <= log.len() { at(off + 8) } else { 0 });
            }
        }
        let printable = |b: &u8| (0x20..0x7f).contains(b);
        for run in log.split(|b| !printable(b)).filter(|run| run.len() >= 8).take(16) {
            if let Ok(text) = core::str::from_utf8(&run[..run.len().min(200)]) {
                glog!("[agx] crash_txt {text}");
            }
        }
    }

    /// Powers the GPU, prepares `sgx` and maps what iBoot reserved for it (§1.1, §1.3).
    fn power(scanout: Option<HdmiScanoutHandoff>, reserved: &[DtbMemRegion]) -> Result<Self, &'static str> {
        let carve = Carveouts::find(reserved)?;
        let ps_gfx = Regs::map(PS_GFX_PA, 4)?;
        let pmp = Regs::map(PMP_REPORT_PA, 0x2_0000)?;
        let before = ps_gfx.read(0)?;
        let mut mem = GpuMem { windows: Vec::new(), checked: Cell::new(0), pages: 0, spare: Vec::new() };
        let mut sapt = super::SaptMapping::map(carve.sapt)?;
        mem.windows.push(Window { pa: carve.sapt.pa, len: carve.sapt.mapped, va: sapt.va });
        // Handoff, shared L2, the firmware root and its boot tables, and the context table.
        mem.add_window(GFX_HANDOFF_PA, GPTBAT_PA + GPTBAT_SIZE - GFX_HANDOFF_PA)?;
        mem.add_window(carve.data_pa, carve.data_size)?;
        mem.add_window(carve.text_pa, UAT_PAGE_SIZE)?;
        sapt.clear();
        regs::power_on(&ps_gfx, &pmp, |us| timer::delay_us(u64::from(us))).map_err(|_| "ps_gfx or the PMP vote timed out")?;
        glog!("[agx] ps_gfx {before:#x} -> {:#x}, pmp status={:#x} actual={:#x}", ps_gfx.read(0)?,
            AgxMmio::r64(&pmp, 0x10), AgxMmio::r64(&pmp, 0x1900));
        let sgx = Regs::map(SGX_MMIO_BASE, SGX_MMIO_SIZE as u32)?;
        let asc = Regs::map(GFX_ASC_MMIO_BASE, GFX_ASC_MMIO_SIZE as u32)?;
        let regs = SgxRegs::new(&sgx);
        regs.prepare_boot().map_err(|_| "sgx does not answer after power-on")?;
        let info = regs.read_chip_info();
        let revision = (info[0] >> 8) as u8;
        glog!("[agx] sgx id={:#x} rev={revision:#x} counts={:#x}/{:#x} clusters={:#x} fender={:#x}",
            info[0], info[1], info[2], info[3], AgxMmio::r32(&sgx, regs::SGX_FENDER_CONTROL));
        let surface = match scanout {
            Some(h) => Surface { pa: h.phys_addr, width: h.width, height: h.height, stride: h.stride, hdmi: true },
            None => {
                let (width, height) = (1920u32, 1080u32);
                let order = mm_heap::order_for(width as usize * height as usize * 4, PAGE);
                let pa = mm_heap::alloc_frames(order).ok_or("no memory for a private surface")?;
                Surface { pa, width, height, stride: width * 4, hdmi: false }
            }
        };
        if surface.pa & (UAT_PAGE_SIZE - 1) != 0 || surface.stride < surface.width * 4 {
            return Err("scanout surface is not page aligned BGRA");
        }
        mem.add_window(surface.pa, surface.bytes())?;
        let uat = UatTableManager::from_boot_regions(GPTBAT_PA, GFX_SHARED_REGION_PA).map_err(|_| "invalid UAT boot regions")?;
        Ok(Self {
            pmgr: carve.pmgr.iter().flatten().filter_map(|&pa| Regs::map(pa, 4).ok()).collect(),
            sgx, mem, uat, revision, surface, carve,
            link: Link { asc, app: VecDeque::new(), sent: 0, received: 0, traced: 0, crashed: false },
            handshake: GfxHandshake::default(), buffers: Buffers::default(),
            firmware: FirmwareWindow { iova: carve.data_pa, phys: carve.data_pa, bytes: carve.data_size },
            session: AgxSession::new(POLLS), faults: Cell::new(0), fault_reads: Cell::new(0), compute: None, render: None,
        })
    }

    /// Initialises the handoff page and installs the boot graph while the ASC is stopped (§2.4, §3.2-3.4).
    fn install(&mut self) -> Result<(), FwError> {
        if GfxAscMailbox::new(&self.link.asc, &dsb_sy).is_cpu_running() {
            return Err(FwError::Transport("gfx-asc is already running: a cold reset is needed"));
        }
        self.report_root();
        match self.uat.resolve(&self.mem, None, IOP_GFX_TEXT_VA) {
            Ok(text) => glog!("[agx] firmware root maps text {IOP_GFX_TEXT_VA:#x} -> {text:#x} (ADT {:#x})", self.carve.text_pa),
            Err(e) => glog!("[agx] firmware root does not map text {IOP_GFX_TEXT_VA:#x}: {e:x?}"),
        }
        // Owned-hardware telemetry: the root is empty until the firmware starts, and the firmware
        // then points the L1 entry of its control aperture at the shared L2. Seeding that entry
        // first puts everything installed below into the table the firmware adopts.
        let entry = GFX_SHARED_REGION_PA + ((ROOT_ADDRESS >> 36) & 63) * 8;
        if self.mem.read_u64(entry)? == 0 {
            self.mem.write_u64(entry, GFX_SHARED_L2_PA | SHARED_L2_DESCRIPTOR)?;
        }
        initialize_cold_handoff(&mut self.mem, GFX_HANDOFF_PA)?;
        let levels = perf_levels();
        // DVFS starts at the ADT base state; the firmware's Perf controller ramps from there.
        let base = levels.iter().position(|l| l.index_a == GPU_PERF_BASE_PSTATE as u32).unwrap_or(1) as u32;
        let config = BootConfig {
            revision: self.revision, period_ms: 8, max_power_mw: 22_000, base_pstate: base, levels: &levels,
            meta_sw_interrupt: META_SW_IRQ1_BASE, active_mcc: 3, entropy: timer::counter() as u32,
            policy: ThermalPolicy::g16_default(8, self.carve.turbo_mode),
        };
        BootImage::build(&config)?.install(&mut self.mem, &mut self.uat, &self.sgx)?;
        glog!("[agx] boot image installed: {} perf levels, base {base}, {} pages, slot 0 = {:#x}/{:#x}", levels.len(),
            self.mem.pages, self.mem.read_u64(GPTBAT_PA)?, self.mem.read_u64(GPTBAT_PA + 8)?);
        Ok(())
    }

    /// Starts the coprocessor and completes the RTKit management handshake (§3.1).
    fn start_asc(&mut self) -> Result<(), FwError> {
        let start = timer::monotonic_ns();
        {
            let mut mailbox = GfxAscMailbox::new(&self.link.asc, &dsb_sy);
            glog!("[agx] gfx-asc cold: idle={} running={}", mailbox.is_idle(), mailbox.is_cpu_running());
            mailbox.enable_outbox();
            mailbox.start_cpu();
        }
        let mut transport = transport!(self);
        for _ in 0..=2 * POLLS {
            if transport.handshake.ready() {
                break;
            }
            transport.poll_wait();
        }
        self.report_root();
        if !self.handshake.ready() {
            let mailbox = GfxAscMailbox::new(&self.link.asc, &dsb_sy);
            glog!("[agx] gfx-asc silent: idle={} running={}", mailbox.is_idle(), mailbox.is_cpu_running());
            return Err(FwError::Timeout);
        }
        glog!("[agx] gfx-asc RTKit up in {} us: sent={} received={}", (timer::monotonic_ns() - start) / 1000,
            self.link.sent, self.link.received);
        Ok(())
    }

    /// `InitData`, device open and the opening barrier (§3.4 steps 6-8).
    fn open(&mut self) -> Result<(), FwError> {
        let start = timer::monotonic_ns();
        let root = self.uat.resolve(&self.mem, None, ROOT_ADDRESS)?;
        let mut transport = transport!(self);
        self.session.boot(&mut transport, &mut self.mem, &self.uat, root, ROOT_ADDRESS, &InitDataHeader::default())?;
        let init = timer::monotonic_ns();
        glog!("[agx] InitData accepted in {} us", (init - start) / 1000);
        prepare_control(&mut self.mem, &mut self.uat)?;
        open_control(&mut self.mem, &self.uat, &self.sgx, &mut transport, POLLS)?;
        let opened = timer::monotonic_ns();
        glog!("[agx] open_control retired in {} us", (opened - init) / 1000);
        submit_barrier(&mut self.mem, &self.uat, &self.sgx, &mut transport, POLLS)?;
        glog!("[agx] submit_barrier retired in {} us", (timer::monotonic_ns() - opened) / 1000);
        self.check_fault();
        Ok(())
    }

    fn map_surfaces(&mut self, asid: u8) -> Result<(), FwError> {
        self.uat.map_range(&mut self.mem, asid, SURFACE_VA, self.surface.pa, self.surface.bytes(), Flags::GPU_SHARED_RW)?;
        Ok(())
    }

    fn compute_setup(&mut self) -> Result<(), FwError> {
        let (uat, mem) = (&mut self.uat, &mut self.mem);
        let space = uat.new_address_space(mem, COMPUTE_ASID)?;
        uat.bind_space(mem, space)?;
        let pool = OperandPool::install(uat, mem, COMPUTE_ASID, OperandLayout::Compute, 0, 16)?;
        uat.allocate_buffer(mem, None, COMPUTE_STATS & !(UAT_PAGE_SIZE - 1), UAT_PAGE_SIZE, Flags::FW_PRIV_RW)?;
        allocate_queue(mem, uat, COMPUTE_QUEUE, PRIORITY, [31, 32, 33], true)?;
        allocate_work_slot(uat, mem, COMPUTE_ASID, WORK_BASE, false)?;
        uat.allocate_buffer(mem, Some(COMPUTE_ASID), PROBE_VA, UAT_PAGE_SIZE, Flags::GPU_SHARED_RW)?;
        uat.allocate_buffer(mem, Some(COMPUTE_ASID), COMPUTE_SCRATCH, 0x2_4000, Flags::GPU_SHARED_RW)?;
        self.map_surfaces(COMPUTE_ASID)?;
        self.uat.invalidate_tlb(&self.mem, 0)?;
        self.uat.invalidate_tlb(&self.mem, COMPUTE_ASID)?;
        self.compute = Some(Compute { pool, counter: 0, code_mapped: 0 });
        Ok(())
    }

    /// Submits one compute fill and waits for it. Returns the microseconds from the kick.
    fn compute_fill(&mut self, target: &LinearSurfaceTarget, pattern: ComputeFillPattern) -> Result<u64, FwError> {
        let (uat, mem) = (&mut self.uat, &mut self.mem);
        let compute = self.compute.as_mut().ok_or(FwError::InvalidState)?;
        let slot_offset = u64::from(compute.counter) * UAT_PAGE_SIZE;
        let cdm = build_apple9_compute_fill_cdm_at(target, pattern, COMPUTE_CODE, EXEC, slot_offset as usize)
            .map_err(|_| FwError::InvalidState)?;
        if cdm.bytes.len() > PAGE {
            return Err(FwError::BufferTooSmall { needed: cdm.bytes.len(), got: PAGE });
        }
        let mut mapped_new = false;
        while compute.code_mapped < slot_offset + UAT_PAGE_SIZE {
            let at = compute.code_mapped;
            uat.allocate_buffer(mem, Some(COMPUTE_ASID), COMPUTE_CODE + at, UAT_PAGE_SIZE, Flags::GPU_SHARED_RO)?;
            let pa = uat.resolve(mem, Some(COMPUTE_ASID), COMPUTE_CODE + at)?;
            uat.map_range(mem, COMPUTE_ASID, EXEC + at, pa, UAT_PAGE_SIZE, Flags::GPU_SHARED_RO)?;
            compute.code_mapped += UAT_PAGE_SIZE;
            mapped_new = true;
        }
        if mapped_new {
            uat.invalidate_tlb(mem, COMPUTE_ASID)?;
        }
        uat.write_virtual(mem, Some(COMPUTE_ASID), COMPUTE_CODE + slot_offset, &cdm.bytes)?;
        // Zero both scratch (`+0x0000..+0x20000`) and marker (`+0x20000..+0x24000`) before every Compute Work (§4.1).
        let zero = vec![0u8; PAGE];
        for p in 0..9u64 {
            uat.write_virtual(mem, Some(COMPUTE_ASID), COMPUTE_SCRATCH + p * UAT_PAGE_SIZE, &zero)?;
        }
        compute.counter += 1;
        let counter = compute.counter;
        let lane = WorkLane { queue: COMPUTE_QUEUE + 0x1_8000, counter, stamp: counter * 0x100, event: queue_event(0, 2)?, uuid: 33 };
        let work = ComputeWork { va: WORK_BASE, context: COMPUTE_ASID, lane, support: compute.pool.support,
            scratch: COMPUTE_SCRATCH, event_gen: counter, ordinal: counter, sampler_heap: 0, sampler_count: 0 };
        work.upload(uat, mem, &compute.pool, &cdm)?;
        let mut posted = publish_work(mem, &self.sgx, uat, PRIORITY, [None, None, Some(LaneSubmission {
            queue: lane.queue, tag: u64::from(counter), event: lane.event, first_use: counter == 1, items: &[WORK_BASE] })])?;
        posted.kick(&mut transport!(self))?;
        let lane_receipt = posted.lanes[2].ok_or(FwError::InvalidState)?;
        self.wait_retired(&[Wait { name: "compute", lane: lane_receipt, driver_stamp: WORK_BASE + 0x4000, target: lane.stamp,
            notifier: WORK_BASE + 0x1400, shared_notifier: WORK_BASE + 0x1400, total: 1, render: false }], COMPUTE_QUEUE + 0xc000, true)
    }

    fn render_setup(&mut self) -> Result<(), FwError> {
        let (uat, mem) = (&mut self.uat, &mut self.mem);
        let space = uat.new_address_space(mem, RENDER_ASID)?;
        uat.bind_space(mem, space)?;
        let pool = OperandPool::install(uat, mem, RENDER_ASID,
            OperandLayout::Render { start: CONTEXT_BASE, end: CONTEXT_BASE + (1 << 32) }, 1, 24)?;
        let tvb = TvbPool::install(uat, mem, RENDER_ASID, TVB_BASE, 1)?;
        allocate_queue(mem, uat, RENDER_QUEUE, PRIORITY, [41, 42, 43], false)?;
        allocate_work_slot(uat, mem, RENDER_ASID, RENDER_WORK, true)?;
        uat.allocate_buffer(mem, Some(RENDER_ASID), AGX_ZERO_PAGE_ADDRESS, UAT_PAGE_SIZE, Flags::GPU_SHARED_RO)?;
        uat.allocate_buffer(mem, None, EMPTY_BUFFER_PAGE, UAT_PAGE_SIZE, Flags::FW_PRIV_RW)?;
        uat.allocate_buffer(mem, Some(RENDER_ASID), TEXTURE_VA, UAT_PAGE_SIZE, Flags::GPU_SHARED_RW)?;
        let mut texels = vec![0u8; (TEXTURE_SIDE * TEXTURE_SIDE * 4) as usize];
        for (i, out) in texels.chunks_exact_mut(4).enumerate() {
            out.copy_from_slice(&texel(i as u32 % TEXTURE_SIDE, i as u32 / TEXTURE_SIDE));
        }
        uat.write_virtual(mem, Some(RENDER_ASID), TEXTURE_VA, &texels)?;
        self.map_surfaces(RENDER_ASID)?;
        self.uat.invalidate_tlb(&self.mem, 0)?;
        self.uat.invalidate_tlb(&self.mem, RENDER_ASID)?;
        self.render = Some(Render {
            pool,
            tvb,
            counter: 0,
            commands: 0,
            scratch: 0,
            zero_page: vec![0u8; PAGE],
            slot_buf: vec![0u8; RENDER_SLOT_BYTES],
        });
        Ok(())
    }

    /// Submits one TA + 3D pass and waits for both lanes (with post-pass MMIO fault check for gates).
    fn render_pass(&mut self, pass: &RenderPass, payload: &[u8], sampler_heap: u64, sampler_count: u32) -> Result<u64, FwError> {
        self.render_pass_inner(pass, payload, sampler_heap, sampler_count, true)
    }

    /// Submits one TA + 3D pass and waits for both lanes. Returns the microseconds from the kick.
    fn render_pass_inner(&mut self, pass: &RenderPass, payload: &[u8], sampler_heap: u64, sampler_count: u32, check_hw_fault: bool) -> Result<u64, FwError> {
        let (uat, mem) = (&mut self.uat, &mut self.mem);
        let render = self.render.as_mut().ok_or(FwError::InvalidState)?;
        let size = (payload.len() as u64).next_multiple_of(UAT_PAGE_SIZE);
        let mut mapped_new = false;
        while render.commands < size {
            let at = render.commands;
            uat.allocate_buffer(mem, Some(RENDER_ASID), COMMANDS + at, UAT_PAGE_SIZE, Flags::GPU_SHARED_RO)?;
            let pa = uat.resolve(mem, Some(RENDER_ASID), COMMANDS + at)?;
            uat.map_range(mem, RENDER_ASID, EXEC + at, pa, UAT_PAGE_SIZE, Flags::GPU_SHARED_RO)?;
            render.commands += UAT_PAGE_SIZE;
            mapped_new = true;
        }
        uat.write_virtual(mem, Some(RENDER_ASID), COMMANDS, payload)?;
        let scratch = RenderScratch::plan(pass, RENDER_SCRATCH, (32, 32), 8, 1, 1).map_err(|_| FwError::InvalidState)?;
        let size = scratch.meta + 0x1_4000 - RENDER_SCRATCH;
        if RENDER_SCRATCH + size > COMMANDS {
            return Err(FwError::InvalidGpuVa(RENDER_SCRATCH + size));
        }
        if size > render.scratch {
            uat.allocate_buffer(mem, Some(RENDER_ASID), RENDER_SCRATCH + render.scratch, size - render.scratch, Flags::GPU_SHARED_RW)?;
            render.scratch = size;
            mapped_new = true;
        }
        if mapped_new {
            uat.invalidate_tlb(mem, RENDER_ASID)?;
        }
        // The firmware writes status and heap metadata during every pass.
        for i in 0..5 {
            uat.write_virtual(mem, Some(RENDER_ASID), scratch.meta + i * UAT_PAGE_SIZE, &render.zero_page)?;
        }
        uat.write_virtual(mem, Some(RENDER_ASID), scratch.meta + 0x1_0600, &0x0000_035b_6000_0000u64.to_le_bytes())?;
        let first = render.counter == 0;
        render.counter += 1;
        let counter = render.counter;
        let stamp = counter * 0x100;
        let tiling = WorkLane { queue: RENDER_QUEUE, counter, stamp: stamp + 0xb00, event: 32, uuid: 41 };
        let fragment = WorkLane { queue: RENDER_QUEUE + 0xc000, counter, stamp, event: 33, uuid: 42 };
        let work = RenderWork { va: RENDER_WORK, context: RENDER_ASID, scene: 0, tiling, fragment, msaa_ctrl: 0x88,
            support: render.pool.support, dbias: 0, oclqry: 0, aux_flags: 0, depth_clear: 0, stencil_clear: 0,
            depth: None, stencil: None, ta_deps: [None; 2], frag_deps: [None; 2],
            sampler_heap, sampler_count, timestamps: [0; 2] };
        render.slot_buf.fill(0);
        work.encode_commands(render.slot_buf.as_mut_slice().try_into().map_err(|_| FwError::InvalidState)?, &render.tvb, &scratch, pass, first)
            .map_err(|_| FwError::InvalidState)?;
        if first {
            uat.write_virtual(mem, None, RENDER_WORK, &render.slot_buf)?;
        } else {
            for (start, end) in [(0, 0x214), (0x224, 0x228), (0x300, RENDER_SLOT_BYTES)] {
                uat.write_virtual(mem, None, RENDER_WORK + start as u64, &render.slot_buf[start..end])?;
            }
        }
        render.pool.advance(uat, mem)?;
        render.tvb.advance(uat, mem)?;
        let shared_notifier = RENDER_WORK + 0x200;
        let ta = [RENDER_WORK + 0x4000, RENDER_WORK + 0x2940];
        let frag = [RENDER_WORK + 0xc000, RENDER_WORK + 0x9b40];
        let mut posted = publish_work(mem, &self.sgx, uat, PRIORITY, [
            Some(LaneSubmission { queue: tiling.queue, tag: u64::from(counter), event: tiling.event, first_use: first,
                items: if first { &ta } else { &ta[1..] } }),
            Some(LaneSubmission { queue: fragment.queue, tag: u64::from(counter), event: fragment.event, first_use: first, items: &frag }),
            None])?;
        posted.kick(&mut transport!(self))?;
        let wait = |stage: usize, name, lane: WorkLane| Ok::<_, FwError>(Wait { name, lane: posted.lanes[stage].ok_or(FwError::InvalidState)?,
            driver_stamp: RENDER_WORK + 0x1_8000 + stage as u64 * 0x40, target: lane.stamp, notifier: RENDER_WORK + 0x200,
            shared_notifier, total: 2, render: true });
        self.wait_retired(&[wait(0, "tiling", tiling)?, wait(1, "fragment", fragment)?], RENDER_QUEUE + 0xc000, check_hw_fault)
    }

    fn surface_readback(&self, expect: impl Fn(u32, u32) -> u32) -> Readback {
        read_back(phys_to_virt(self.surface.pa), self.surface.width, self.surface.height, self.surface.stride, expect)
    }

    fn gate_compute_probe(&mut self) -> Result<bool, FwError> {
        self.compute_setup()?;
        let target = LinearSurfaceTarget::new(PROBE_VA, PROBE_SIDE, PROBE_SIDE, PROBE_SIDE * 4, PixelFormat::B8G8R8A8Unorm)
            .map_err(|_| FwError::InvalidState)?;
        let res = self.compute_fill(&target, ComputeFillPattern::Solid(PROBE_PIXEL));
        let pa = self.uat.resolve(&self.mem, Some(COMPUTE_ASID), PROBE_VA)?;
        let r = read_back(phys_to_virt(pa), PROBE_SIDE, PROBE_SIDE, PROBE_SIDE * 4, |_, _| PROBE_PIXEL);
        match res {
            Ok(us) => {
                glog!("[agx] G1a probe {PROBE_SIDE}x{PROBE_SIDE} solid {PROBE_PIXEL:#010x}: {us} us, matched {}/{} nonzero={} crc32={:#010x} samples={:x?} faults={}",
                    r.matched, r.total, r.nonzero, r.crc, r.samples, self.fault_count());
                Ok(r.matched == r.total)
            }
            Err(e) => {
                glog!("[agx] G1a probe readback on err: matched {}/{} nonzero={} crc32={:#010x} samples={:x?}",
                    r.matched, r.total, r.nonzero, r.crc, r.samples);
                Err(e)
            }
        }
    }

    fn gate_compute_surface(&mut self) -> Result<bool, FwError> {
        let s = self.surface;
        let res = self.compute_fill(&s.target()?, ComputeFillPattern::XyGradient);
        let r = self.surface_readback(gradient);
        match res {
            Ok(us) => {
                glog!("[agx] G1a fill {}x{} xy-gradient (hdmi={}): {us} us, matched {}/{} nonzero={} crc32={:#010x} samples={:x?} faults={}",
                    s.width, s.height, s.hdmi, r.matched, r.total, r.nonzero, r.crc, r.samples, self.fault_count());
                Ok(r.matched == r.total)
            }
            Err(e) => {
                glog!("[agx] G1a fill readback on err: matched {}/{} nonzero={} crc32={:#010x} samples={:x?}",
                    r.matched, r.total, r.nonzero, r.crc, r.samples);
                Err(e)
            }
        }
    }

    fn gate_clear(&mut self) -> Result<bool, FwError> {
        self.render_setup()?;
        let s = self.surface;
        let clear = build_apple9_clear_3d_pass(&s.target()?, CLEAR_RGBA, COMMANDS, EXEC).map_err(|_| FwError::InvalidState)?;
        let us = self.render_pass(&RenderPass::from_apple9_clear(&clear), &clear.bytes, 0, 0)?;
        let near = |p: u32| p.to_le_bytes().iter().zip(CLEAR_PIXEL.to_le_bytes()).all(|(&a, b)| a.abs_diff(b) <= 1);
        let exact = self.surface_readback(|_, _| CLEAR_PIXEL);
        let close = self.surface_readback(|_, _| CLEAR_PIXEL).samples.iter().all(|&p| near(p));
        glog!("[agx] G1b clear {}x{} to {CLEAR_PIXEL:#010x} (hdmi={}): {us} us, matched {}/{} nonzero={} crc32={:#010x} samples={:x?} faults={}",
            s.width, s.height, s.hdmi, exact.matched, exact.total, exact.nonzero, exact.crc, exact.samples, self.fault_count());
        Ok(exact.matched == exact.total || (close && exact.nonzero == exact.total))
    }

    fn gate_quad(&mut self) -> Result<bool, FwError> {
        let s = self.surface;
        let texture = Texture2dDesc::new(TEXTURE_VA, TEXTURE_SIDE, TEXTURE_SIDE, PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: TEXTURE_SIDE * 4 }, UAT_PAGE_SIZE).map_err(|_| FwError::InvalidState)?;
        let quad = build_apple9_textured_quad_pass(&s.target()?, &texture, &SamplerDesc::default(), [0.0, 0.0, 0.0, 1.0], COMMANDS, EXEC)
            .map_err(|_| FwError::InvalidState)?;
        let us = self.render_pass(&RenderPass::from_apple9_quad(&quad), &quad.bytes, 0, 0)?;
        let r = self.surface_readback(|_, _| 0);
        // The quad covers the surface: the centre of every checker cell shows its texel, in
        // one of the two vertical orientations.
        let va = phys_to_virt(s.pa);
        let cells = TEXTURE_SIDE / 8;
        let (mut upright, mut flipped) = (0, 0);
        for cy in 0..cells {
            for cx in 0..cells {
                let (x, y) = ((2 * cx + 1) * s.width / (2 * cells), (2 * cy + 1) * s.height / (2 * cells));
                // SAFETY: inside the mapped surface, read after the pass retired.
                let p = unsafe { ((va + u64::from(y) * u64::from(s.stride) + u64::from(x) * 4) as *const u32).read_volatile() };
                let [b, g, red, _] = p.to_le_bytes();
                let shows = |ty: u32| {
                    let [tr, tg, tb, _] = texel(cx * 8 + 4, ty * 8 + 4);
                    red.abs_diff(tr) <= 3 && g.abs_diff(tg) <= 3 && b.abs_diff(tb) <= 3
                };
                upright += u32::from(shows(cy));
                flipped += u32::from(shows(cells - 1 - cy));
            }
        }
        let total = cells * cells;
        glog!("[agx] G2 quad {}x{} texture {TEXTURE_SIDE}x{TEXTURE_SIDE} (hdmi={}): {us} us, cells upright {upright}/{total} flipped {flipped}/{total} background={} nonzero={} crc32={:#010x} samples={:x?} faults={}",
            s.width, s.height, s.hdmi, r.matched, r.nonzero, r.crc, r.samples, self.fault_count());
        Ok(upright == total || flipped == total)
    }

    /// Gate G4-HAL: executes three genuine `ShaderIR -> Apple9 ISA`-compiled Makepad shaders
    /// (`DRAW_COLOR_PREMUL` 3-instance indexed draw, `TEXTURE_REPLACE` perspective-interpolated
    /// textured quad, and `PANEL_STRAIGHT` SDF rounded-rect card with border + drop shadow +
    /// `if/else` control flow) in one single-pass Apple9 HAL-ABI frame on 1080p HDMI.
    fn gate_hal_shaders(&mut self) -> Result<bool, FwError> {
        let s = self.surface;
        let (w, h) = (s.width, s.height);
        let quad_geom: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let geom_bytes: Vec<u8> = quad_geom.iter().flat_map(|f| f.to_le_bytes()).collect();
        let indices: [u16; 6] = [0, 1, 2, 2, 1, 3];

        // Draw 1: DRAW_COLOR_PREMUL (3 instances: opaque navy, opaque coral, 50% translucent cyan overlap).
        let dc_instances: [f32; 24] = [
            60.0, 100.0, 360.0, 220.0, 0.12, 0.28, 0.56, 1.0,
            60.0, 380.0, 360.0, 220.0, 0.88, 0.24, 0.28, 1.0,
            180.0, 440.0, 260.0, 140.0, 0.10, 0.80, 0.90, 0.50,
        ];
        let dc_inst_bytes: Vec<u8> = dc_instances.iter().flat_map(|f| f.to_le_bytes()).collect();
        let dc_unif_bytes: Vec<u8> = [w as f32, h as f32].iter().flat_map(|f| f.to_le_bytes()).collect();

        // Draw 2: TEXTURE_REPLACE (perspective-interpolated 64x64 RGBA checkerboard in [520..904, 120..504]).
        let texture = Texture2dDesc::new(
            TEXTURE_VA,
            TEXTURE_SIDE,
            TEXTURE_SIDE,
            PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: TEXTURE_SIDE * 4 },
            UAT_PAGE_SIZE,
        )
        .map_err(|_| FwError::InvalidState)?;
        let sampler = SamplerDesc::default();

        // Draw 3: PANEL_STRAIGHT (SDF rounded-rect card + border + drop shadow in [1000..1520, 140..660]).
        let panel_tint: [f32; 4] = [0.16, 0.52, 0.88, 1.0];
        let panel_inst_bytes: Vec<u8> = panel_tint.iter().flat_map(|f| f.to_le_bytes()).collect();
        let panel_unif_bytes = 0.20f32.to_le_bytes();

        let draws = [
            Apple9HalDraw {
                shader: &DRAW_COLOR_PREMUL,
                geometry: &geom_bytes,
                instances: &dc_inst_bytes,
                uniforms: &dc_unif_bytes,
                textures: &[],
                samplers: &[],
                indices_u16: Some(&indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: 3,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: None,
                scissor_rect: None,
            },
            Apple9HalDraw {
                shader: &TEXTURE_REPLACE,
                geometry: &geom_bytes,
                instances: &[],
                uniforms: &[],
                textures: core::slice::from_ref(&texture),
                samplers: core::slice::from_ref(&sampler),
                indices_u16: Some(&indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: 1,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: Some([520.0 - 384.0, 120.0, 768.0, 768.0]),
                scissor_rect: None,
            },
            Apple9HalDraw {
                shader: &PANEL_STRAIGHT,
                geometry: &geom_bytes,
                instances: &panel_inst_bytes,
                uniforms: &panel_unif_bytes,
                textures: &[],
                samplers: &[],
                indices_u16: Some(&indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: 1,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: Some([1000.0 - 520.0, 140.0, 1040.0, 1040.0]),
                scissor_rect: None,
            },
        ];

        let clear = [0.10f32, 0.14, 0.20, 1.0];
        let payload = build_apple9_hal_draw_pass(&s.target()?, clear, &draws, COMMANDS, EXEC)
            .map_err(|_| FwError::InvalidState)?;
        let rp = RenderPass::from_apple9_wm_scene(&payload);
        let us = self.render_pass(&rp, &payload.bytes, 0, 0)?;

        let va = phys_to_virt(s.pa);
        let bytes = s.stride as usize * h as usize;
        apple_hw::dma_sync(va, bytes);
        // SAFETY: `va` covers the retired GPU render target mapped write-back in direct map.
        let data = unsafe { core::slice::from_raw_parts(va as *const u8, bytes) };
        let crc = crc32_ieee(data);
        let px = |x: u32, y: u32| -> [u8; 4] {
            let at = y.min(h - 1) as usize * s.stride as usize + x.min(w - 1) as usize * 4;
            // BGRA8888 -> [R, G, B, A]
            [data[at + 2], data[at + 1], data[at], data[at + 3]]
        };
        let near = |got: [u8; 4], want: [u8; 3], tol: u8| {
            got[0].abs_diff(want[0]) <= tol
                && got[1].abs_diff(want[1]) <= tol
                && got[2].abs_diff(want[2]) <= tol
        };

        let bg = px(20, 20);
        let dc0 = px(120, 180);
        let dc1 = px(120, 460);
        let dc_blend = px(280, 500);
        let panel_ctr = px(1260, 400);
        let panel_bdr = px(1463, 400);
        let panel_shd = px(1478, 400);
        let panel_out = px(1510, 150);

        // Verify all 64 perspective-interpolated checkerboard cells of TEXTURE_REPLACE.
        let cells = TEXTURE_SIDE / 8;
        let mut tex_ok = 0u32;
        for cy in 0..cells {
            for cx in 0..cells {
                let sx = 520 + ((2 * cx + 1) * 384) / (2 * cells);
                let sy = 120 + ((2 * (cells - 1 - cy) + 1) * 384) / (2 * cells);
                let got = px(sx, sy);
                let [tr, tg, tb, _] = texel(cx * 8 + 4, cy * 8 + 4);
                if near(got, [tr, tg, tb], 3) {
                    tex_ok += 1;
                }
            }
        }
        let tex_total = cells * cells;

        let checks = [
            ("bg", near(bg, [26, 36, 51], 2)),
            ("dc_inst0", near(dc0, [31, 71, 143], 2)),
            ("dc_inst1", near(dc1, [224, 61, 71], 2)),
            ("dc_premul", near(dc_blend, [125, 133, 150], 3)),
            ("tex_persp", tex_ok == tex_total),
            ("panel_fill", near(panel_ctr, [41, 133, 224], 2)),
            ("panel_border", panel_bdr[0] > 70 && panel_bdr[1] > 140 && panel_bdr[2] > 200),
            ("panel_shadow", panel_shd[0] < 22 && panel_shd[1] < 30 && panel_shd[2] < 42),
            ("panel_corner", panel_out[0] >= 21 && panel_out[1] >= 30 && panel_out[2] >= 44 && panel_out[2] < 80),
        ];
        let passed = checks.iter().filter(|c| c.1).count();
        for (name, ok) in checks {
            if !ok {
                glog!("[agx] G4-HAL check FAIL {name}");
            }
        }
        let faults = self.fault_count();
        let all_ok = passed == checks.len() && faults == 0;
        glog!(
            "[agx] G4-HAL {} ({us} us, 3 ShaderIR->Apple9 pipelines): checks={passed}/{} tex={tex_ok}/{tex_total} crc32={crc:#010x} bg={bg:?} dc0={dc0:?} dc1={dc1:?} premul={dc_blend:?} panel={panel_ctr:?}/{panel_bdr:?}/{panel_shd:?}/{panel_out:?} faults={faults}",
            if all_ok { "PASS" } else { "FAIL" },
            checks.len(),
        );
        Ok(all_ok)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Waiting,
    Install,
    StartAsc,
    Open,
    ComputeProbe,
    ComputeSurface,
    Clear,
    Quad,
    HalShaders,
    WmInit,
    WindowManager,
    Running,
    Stopped,
}

/// The staged bring-up, polled from the boot loop.
pub struct GpuBringup {
    stage: Stage,
    live: Option<Live>,
    wm: Option<super::apple_wm::WmRuntime>,
    reserved: Vec<DtbMemRegion>,
    next_ns: u64,
    results: [Option<bool>; 5],
}

impl GpuBringup {
    /// `reserved` is the reserved memory of the boot device tree: iBoot's own tree lies in it.
    pub fn new(chip: u16, reserved: &[DtbMemRegion]) -> Self {
        let next_ns = if chip == 0x8132 {
            timer::monotonic_ns().saturating_add(STANDALONE_GRACE_NS)
        } else {
            0
        };
        Self { stage: if chip == 0x8132 { Stage::Waiting } else { Stage::Stopped }, live: None, wm: None, reserved: reserved.to_vec(),
            next_ns, results: [None; 5] }
    }

    pub fn is_cold(&self) -> bool {
        self.live.is_none()
    }

    fn summary(&self) {
        let word = |r: Option<bool>| match r {
            Some(true) => "PASS",
            Some(false) => "FAIL",
            None => "not run",
        };
        glog!("[agx] gates: Gate0={} G1a={} G1b={} G2={} G4-HAL={} faults={} seam_faults={} serror={}", word(self.results[0]),
            word(self.results[1]), word(self.results[2]), word(self.results[3]), word(self.results[4]),
            self.live.as_ref().map_or(0, Live::fault_count), apple_hw::seam_faults(), apple_hw::serror_pending());
    }

    fn stop(&mut self, running: bool) {
        self.summary();
        self.stage = if running { Stage::Running } else { Stage::Stopped };
    }

    /// Runs at most one stage, and once the GPU gates pass drives the live MakepadOS Window Manager.
    /// Returns `true` if the user confirmed "Switch OS -> Restart" inside the WM dialog.
    pub fn poll(
        &mut self,
        display: &mut super::apple_display::DisplayBringup,
        bringup: &mut super::apple_bringup::Bringup,
        hw_telem: super::apple_wm::LiveHwTelemetry,
        pause_standalone: bool,
    ) -> bool {
        let now = timer::monotonic_ns();
        if self.stage == Stage::Stopped {
            return false;
        }
        if pause_standalone && self.stage == Stage::Waiting {
            self.next_ns = now.saturating_add(1_000_000_000);
            return false;
        }
        if self.stage == Stage::WindowManager {
            let Some(wm) = self.wm.as_mut() else {
                self.stage = Stage::Running;
                return false;
            };
            if super::apple_wm::drain_and_ingest(wm, bringup) {
                glog!("[wm-agx] Switch OS restart confirmed by user");
                return true;
            }
            let Some(live) = self.live.as_mut() else {
                self.stage = Stage::Stopped;
                return false;
            };
            let flips = display.hdmi_flip_counts();
            wm.maybe_report_swapchain(flips, live.fault_count());
            // Pace directly off hardware D590 VSync backbuffer release (`acquire_backbuffer`) with
            // zero artificial timer delay so 59.94 Hz HDMI stays locked at full 60 FPS!
            if wm.has_swapchain() {
                if let Some((slot, _)) = display.hdmi_acquire_backbuffer() {
                    if let Err(e) = wm.tick_content(now, flips, hw_telem) {
                        glog!("[wm-agx] WM tick failed: {e:x?}");
                        self.stage = Stage::Stopped;
                        return false;
                    }
                    match wm.render_slot(live, slot) {
                        Ok(_) => {
                            if let Err(e) = display.hdmi_present(slot) {
                                glog!("[wm-agx] HDMI present slot {slot} failed: {e}");
                                self.stage = Stage::Running;
                            }
                        }
                        Err(e) => {
                            glog!("[wm-agx] GPU render failed: {e:x?}");
                            live.report_state();
                            self.stage = Stage::Stopped;
                        }
                    }
                    return false;
                }
            }
            if now < self.next_ns {
                return false;
            }
            self.next_ns = now + SERVICE_GAP_NS;
            transport!(live).pump();
            if let Err(e) = live.session.service_events(&live.uat, &mut live.mem, &live.sgx, |_| Ok(())) {
                glog!("[agx] firmware stopped during WM: {e:x?}");
                live.report_state();
                self.stage = Stage::Stopped;
            }
            return false;
        }
        if now < self.next_ns {
            return false;
        }
        self.next_ns = now + STAGE_GAP_NS;
        if self.stage == Stage::Running {
            self.next_ns = now + SERVICE_GAP_NS;
            let Some(live) = self.live.as_mut() else { return false };
            transport!(live).pump();
            if let Err(e) = live.session.service_events(&live.uat, &mut live.mem, &live.sgx, |_| Ok(())) {
                glog!("[agx] firmware stopped after bring-up: {e:x?}");
                live.report_state();
                self.stage = Stage::Stopped;
            }
            return false;
        }
        let scanout = display.hdmi_scanout();
        if self.stage == Stage::Waiting {
            if scanout.is_none() && now < SCANOUT_WAIT_NS {
                return false;
            }
            let armed = apple_wdt::arm_recovery(WDT_SECS);
            glog!("[agx] G16G bring-up starts at {} ms, hdmi={}, recovery watchdog armed={armed}", now / 1_000_000, scanout.is_some());
            match Live::power(scanout, &self.reserved) {
                Ok(live) => {
                    // From here the firmware may reach kernel RAM: no kexec under it.
                    apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_GPU);
                    self.live = Some(live);
                    self.stage = Stage::Install;
                }
                Err(e) => {
                    glog!("[agx] power-on failed: {e} (seam_faults={} serror={})", apple_hw::seam_faults(), apple_hw::serror_pending());
                    self.stop(false);
                }
            }
            return false;
        }
        let _ = apple_wdt::arm_recovery(WDT_SECS);
        let Some(live) = self.live.as_mut() else { return false };
        if self.stage == Stage::WmInit {
            let swapchain = display.hdmi_init_swapchain();
            glog!("[wm-agx] initializing Makepad Splash Shader Studio WM (swapchain={})", swapchain.is_some());
            match super::apple_wm::WmRuntime::new(live, swapchain, now, hw_telem) {
                Ok(mut wm) => {
                    let initial_slot = if wm.has_swapchain() { 1 } else { 0 };
                    match wm.render_slot(live, initial_slot) {
                        Ok(_) => {
                            if wm.has_swapchain() {
                                if let Err(e) = display.hdmi_present(initial_slot) {
                                    glog!("[wm-agx] initial HDMI present failed: {e}");
                                }
                            }
                            self.wm = Some(wm);
                            self.stage = Stage::WindowManager;
                            self.next_ns = now + SERVICE_GAP_NS;
                        }
                        Err(e) => {
                            glog!("[wm-agx] initial WM render failed: {e:x?}");
                            live.report_state();
                            self.stop(false);
                        }
                    }
                }
                Err(e) => {
                    glog!("[wm-agx] WM init failed: {e:x?}");
                    self.stop(true);
                }
            }
            return false;
        }
        let stage = self.stage;
        let step = match stage {
            Stage::Install => live.install().map(|()| true),
            Stage::StartAsc => live.start_asc().map(|()| true),
            Stage::Open => live.open().map(|()| true),
            Stage::ComputeProbe => live.gate_compute_probe(),
            Stage::ComputeSurface => live.gate_compute_surface(),
            Stage::Clear => live.gate_clear(),
            Stage::Quad => live.gate_quad(),
            _ => live.gate_hal_shaders(),
        };
        let passed = match step {
            Ok(passed) => passed,
            Err(e) => {
                glog!("[agx] {stage:?} failed: {e:x?}");
                false
            }
        };
        if !passed || matches!(stage, Stage::Open | Stage::HalShaders) {
            live.report_state();
        }
        let gate = match stage {
            Stage::Install | Stage::StartAsc | Stage::Open => 0,
            Stage::ComputeProbe | Stage::ComputeSurface => 1,
            Stage::Clear => 2,
            Stage::Quad => 3,
            _ => 4,
        };
        if !passed {
            self.results[gate] = Some(false);
        } else if !matches!(stage, Stage::Install | Stage::StartAsc | Stage::ComputeProbe) {
            self.results[gate] = Some(true);
        }
        // A failed render gate leaves the firmware usable for the next one only if it still
        // answers; a failed Gate 0 or a fault ends the sequence.
        let alive = live.session.state() == apple_agx::AgxSessionState::Running && live.fault_count() == 0 && !live.link.crashed;
        self.stage = match stage {
            Stage::Install if passed => Stage::StartAsc,
            Stage::StartAsc if passed => Stage::Open,
            Stage::Open if passed && RENDER_GATES => Stage::ComputeProbe,
            Stage::Open if passed => { self.stop(true); return false; }
            Stage::ComputeProbe if passed => Stage::ComputeSurface,
            Stage::ComputeProbe | Stage::ComputeSurface if alive => Stage::Clear,
            Stage::Clear if alive => Stage::Quad,
            Stage::Quad if alive => Stage::HalShaders,
            Stage::HalShaders if alive && self.results == [Some(true); 5] => {
                self.summary();
                Stage::WmInit
            }
            Stage::HalShaders => { self.stop(alive); return false; }
            _ => { self.stop(false); return false; }
        };
        false
    }
}
