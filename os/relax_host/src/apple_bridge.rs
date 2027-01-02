//! Apple Silicon (`t8132` M4 AGX G16G) bare-metal hardware bridge for `makepad-relax`.
//!
//! Reads the CRC-32-validated `/sys/apple-handoff` (`MKPAPL01`) envelope written by the kernel,
//! implements `AgxMmio`, `UatMemory` + `UatBarrierOps`, `GfxRtkitTransport`, `AgxScanoutTarget`,
//! and `AgxInputPoller` on top of the kernel's guarded MMIO / HDMI / 16 KiB page / HID seams,
//! and registers `makepad_os_hal_agx` (`backend_id::AGX`, `dialect::AGX`) on `Hal::global()`.

use apple_agx::fw::{
    request_power, BootConfig, FirmwareWindow, FwError, GfxHandshake, GfxRtkitTransport, PerfLevel,
    RtkitMgmt, RtkitPower, SystemBuffers, ThermalPolicy, EP_DOORBELL, ROOT_ADDRESS,
};
use apple_agx::regs::{
    AgxMemError, GfxAscMailbox, GfxIrqRecord, SgxRegs, GFX_HANDOFF_PA, GFX_IRQ_RECORD_KEY, GFX_SHARED_L2_PA,
    GFX_SHARED_REGION_PA, GPTBAT_PA_LIMIT, GPU_PERF_BASE_PSTATE, META_SW_IRQ1_BASE, T8132_PERF_STATES,
};
use apple_agx::uat::{initialize_cold_handoff, UatBarrierOps, UAT_PAGE_SIZE};
use apple_agx::{AgxMmio, PixelFormat, UatMemory};
use makepad_hal::Hal;
use makepad_os_core::abi::{KernelPalTable, VirtioInputEvent, CORE_PREF_ANY, CORE_PREF_PREFER_BIG, SCHED_CLASS_UI};
use makepad_os_apple_core::apple_handoff::{
    apple_set_mode_error, AppleAppliedMode, AppleDisplayCatalog, AppleDisplayModeEntry, AppleHandoff, AppleHandoffFb,
    AppleHandoffWindow, APPLE_DISPLAY_MODES_KEY, APPLE_FB_FORMAT_RGBA8, APPLE_GPU_LOST_SLOT, APPLE_HANDOFF_KEY,
    APPLE_SET_MODE_DONE, APPLE_SET_MODE_PENDING,
};
use makepad_os_hal_agx::{
    AgxBackend, AgxDevice, AgxDisplay, AgxFramebuffer, AgxInputEvent, AgxInputPoller, AgxMode, AgxModeChange,
    AgxScanoutTarget,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{Thread, ThreadId};

/// The table descriptor bits firmware writes into its root for the shared L2 control aperture.
const SHARED_L2_DESCRIPTOR: u64 = 0x403;
const POLLS: u32 = 5000;
const POLL_US: u64 = 200;
const SYSTEM_TRACE_LINES: u32 = 32;

static AGX_REGISTERED: Once = Once::new();

#[inline]
fn dsb_sy() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: memory barrier.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
}

#[inline]
fn dcache_line_size() -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        let ctr: u64;
        // SAFETY: reading CTR_EL0.
        unsafe { core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
        4usize << ((ctr >> 16) & 0xf)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        64
    }
}

fn dma_sync_range(va: u64, len: usize) {
    #[cfg(target_arch = "aarch64")]
    {
        if len == 0 {
            return;
        }
        let line = dcache_line_size() as u64;
        let start = va & !(line - 1);
        let end = va.saturating_add(len as u64);
        let mut p = start;
        // SAFETY: clean+invalidate to PoC on mapped normal write-back memory.
        unsafe {
            while p < end {
                core::arch::asm!("dc civac, {}", in(reg) p, options(nostack, preserves_flags));
                p = p.saturating_add(line);
            }
            core::arch::asm!("dsb sy", options(nostack, preserves_flags));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (va, len);
}

type MmioR32Fn = extern "C" fn(u64, u32, u32) -> u32;
type MmioW32Fn = extern "C" fn(u64, u32, u32, u32);
type MmioR64Fn = extern "C" fn(u64, u32, u32) -> u64;
type MmioW64Fn = extern "C" fn(u64, u32, u32, u64);
type HdmiAcquireFn = extern "C" fn() -> i32;
type HdmiPresentFn = extern "C" fn(u32) -> i32;
type HdmiReleaseFn = extern "C" fn(u32);
type GpuAlloc16kFn = extern "C" fn(*mut u64, *mut u64) -> i32;
type GpuFree16kFn = extern "C" fn(u64) -> i32;

#[derive(Clone, Copy)]
struct KernelAgxMmio {
    base_va: u64,
    len: u32,
    r32: MmioR32Fn,
    w32: MmioW32Fn,
    r64: MmioR64Fn,
    w64: MmioW64Fn,
}

// SAFETY: kernel-provided guarded MMIO callbacks operate on fixed mapped MMIO windows.
unsafe impl Send for KernelAgxMmio {}
unsafe impl Sync for KernelAgxMmio {}

impl KernelAgxMmio {
    fn from_handoff(h: &AppleHandoff, base_va: u64, len: u32) -> Result<Self, String> {
        if base_va == 0
            || len == 0
            || h.mmio_r32_fn == 0
            || h.mmio_w32_fn == 0
            || h.mmio_r64_fn == 0
            || h.mmio_w64_fn == 0
        {
            return Err("incomplete AppleHandoff MMIO callbacks".into());
        }
        // SAFETY: function pointers were published by the bare-metal kernel into `AppleHandoff`.
        unsafe {
            Ok(Self {
                base_va,
                len,
                r32: core::mem::transmute::<usize, MmioR32Fn>(h.mmio_r32_fn as usize),
                w32: core::mem::transmute::<usize, MmioW32Fn>(h.mmio_w32_fn as usize),
                r64: core::mem::transmute::<usize, MmioR64Fn>(h.mmio_r64_fn as usize),
                w64: core::mem::transmute::<usize, MmioW64Fn>(h.mmio_w64_fn as usize),
            })
        }
    }
}

impl AgxMmio for KernelAgxMmio {
    fn r32(&self, off: u32) -> u32 {
        (self.r32)(self.base_va, self.len, off)
    }
    fn w32(&self, off: u32, val: u32) {
        (self.w32)(self.base_va, self.len, off, val);
    }
    fn r64(&self, off: u32) -> u64 {
        (self.r64)(self.base_va, self.len, off)
    }
    fn w64(&self, off: u32, val: u64) {
        (self.w64)(self.base_va, self.len, off, val);
    }
}

/// G16G firmware and GPU RAM is hardware-coherent with the CPU's write-back mappings
/// (`docs/hw-specs/apple-m4-agx-g16g.md` §2.4): reads and writes are plain loads and stores,
/// ordered by the callers' `dsb sy` before each doorbell. Cache lines are cleaned only for
/// page-table, `TTBAT` and cold-handoff edits (`dc_cvac`) and for an explicit
/// `clean_invalidate` handing pages to another DMA master.
struct KernelUatMem {
    windows: Vec<AppleHandoffWindow>,
    allocated: BTreeMap<u64, u64>,
    /// Contiguous allocations of the kernel's DMA allocator: `pa` to `(va, bytes)`.
    contiguous: BTreeMap<u64, (u64, u64)>,
    pal: &'static KernelPalTable,
    /// The allocated page touched last, `(pa, va)`: polls and ring writes stay on a few pages.
    hot: core::cell::Cell<(u64, u64)>,
    alloc_fn: GpuAlloc16kFn,
    free_fn: GpuFree16kFn,
}

// SAFETY: `KernelUatMem` owns its exclusive page table & GPU buffer allocations.
unsafe impl Send for KernelUatMem {}

impl KernelUatMem {
    fn from_handoff(h: &AppleHandoff, pal: &'static KernelPalTable) -> Result<Self, String> {
        if h.gpu_alloc_16k_fn == 0 || h.gpu_free_16k_fn == 0 {
            return Err("incomplete AppleHandoff GPU page allocator callbacks".into());
        }
        // SAFETY: kernel-published C-ABI callbacks verified by CRC-32 envelope.
        let (alloc_fn, free_fn) = unsafe {
            (
                core::mem::transmute::<usize, GpuAlloc16kFn>(h.gpu_alloc_16k_fn as usize),
                core::mem::transmute::<usize, GpuFree16kFn>(h.gpu_free_16k_fn as usize),
            )
        };
        Ok(Self {
            windows: h.windows_slice().to_vec(),
            allocated: BTreeMap::new(),
            contiguous: BTreeMap::new(),
            pal,
            hot: core::cell::Cell::new((u64::MAX, 0)),
            alloc_fn,
            free_fn,
        })
    }

    fn va(&self, pa: u64, len: usize) -> Result<u64, AgxMemError> {
        let end = pa.checked_add(len as u64).ok_or(AgxMemError::OutOfBounds)?;
        let page = pa & !(UAT_PAGE_SIZE - 1);
        let (hot_pa, hot_va) = self.hot.get();
        if hot_pa == page && end <= page + UAT_PAGE_SIZE {
            return Ok(hot_va + (pa - page));
        }
        if let Some(w) = self.windows.iter().find(|w| pa >= w.pa && end <= w.pa + w.len) {
            return Ok(w.va + (pa - w.pa));
        }
        if let Some((&base, &(va, bytes))) = self.contiguous.range(..=pa).next_back() {
            if end <= base + bytes { return Ok(va + (pa - base)); }
        }
        if end > page + UAT_PAGE_SIZE {
            return Err(AgxMemError::OutOfBounds);
        }
        let page_va = *self.allocated.get(&page).ok_or(AgxMemError::OutOfBounds)?;
        self.hot.set((page, page_va));
        Ok(page_va + (pa - page))
    }
}

impl UatBarrierOps for KernelUatMem {
    fn dc_cvac(&self, line_pa: u64) {
        if let Ok(va) = self.va(line_pa & !63, 64) {
            #[cfg(target_arch = "aarch64")]
            // SAFETY: cache clean on mapped write-back RAM.
            unsafe {
                core::arch::asm!("dc cvac, {}", in(reg) va, options(nostack, preserves_flags));
            }
            #[cfg(not(target_arch = "aarch64"))]
            let _ = va;
        }
    }
    fn dsb_oshst(&self) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("dsb oshst", options(nostack, preserves_flags));
        }
    }
    fn dsb_osh(&self) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("dsb osh", options(nostack, preserves_flags));
        }
    }
    fn isb(&self) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("isb", options(nostack, preserves_flags));
        }
    }
    fn aside1os(&self, operand: u64) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("sys #0, c8, c1, #2, {}", in(reg) operand, options(nostack, preserves_flags));
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = operand;
    }
    fn vae1os(&self, operand: u64) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("sys #0, c8, c1, #1, {}", in(reg) operand, options(nostack, preserves_flags));
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = operand;
    }
    fn vaae1os(&self, operand: u64) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("sys #0, c8, c1, #3, {}", in(reg) operand, options(nostack, preserves_flags));
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = operand;
    }
}

impl UatMemory for KernelUatMem {
    fn alloc_page_16k(&mut self) -> Result<u64, AgxMemError> {
        let mut pa = 0u64;
        let mut va = 0u64;
        if (self.alloc_fn)(&mut pa, &mut va) != 0 || pa == 0 || va == 0 {
            return Err(AgxMemError::OutOfMemory);
        }
        self.allocated.insert(pa, va);
        Ok(pa)
    }

    fn free_page_16k(&mut self, pa: u64) -> Result<(), AgxMemError> {
        if pa & (UAT_PAGE_SIZE - 1) != 0
            || self.windows.iter().any(|w| pa >= w.pa && pa < w.pa + w.len)
        {
            return Err(AgxMemError::InvalidArg);
        }
        if self.allocated.remove(&pa).is_none() {
            return Err(AgxMemError::InvalidArg);
        }
        if self.hot.get().0 == pa {
            self.hot.set((u64::MAX, 0));
        }
        if (self.free_fn)(pa) != 0 {
            return Err(AgxMemError::InvalidArg);
        }
        Ok(())
    }

    fn alloc_contiguous(&mut self, bytes: u64) -> Result<u64, AgxMemError> {
        let (mut va, mut pa) = (0u64, 0u64);
        let len = usize::try_from(bytes).map_err(|_| AgxMemError::OutOfMemory)?;
        if (self.pal.dma_alloc)(len, 0, &mut va, &mut pa) != 0 || va == 0 {
            return Err(AgxMemError::OutOfMemory);
        }
        if pa & (UAT_PAGE_SIZE - 1) != 0 || pa.checked_add(bytes).is_none_or(|end| end > GPTBAT_PA_LIMIT) {
            (self.pal.dma_free)(va);
            return Err(AgxMemError::OutOfBounds);
        }
        self.contiguous.insert(pa, (va, bytes));
        Ok(pa)
    }

    fn free_contiguous(&mut self, pa: u64) -> Result<(), AgxMemError> {
        let (va, _) = self.contiguous.remove(&pa).ok_or(AgxMemError::InvalidArg)?;
        if (self.pal.dma_free)(va) == 0 { Ok(()) } else { Err(AgxMemError::InvalidArg) }
    }

    fn read_bytes(&self, pa: u64, dst: &mut [u8]) -> Result<(), AgxMemError> {
        let va = self.va(pa, dst.len())?;
        // SAFETY: `va` covers `dst.len()` mapped bytes of coherent GPU-shared RAM.
        unsafe { core::ptr::copy_nonoverlapping(va as *const u8, dst.as_mut_ptr(), dst.len()) };
        Ok(())
    }

    fn write_bytes(&mut self, pa: u64, src: &[u8]) -> Result<(), AgxMemError> {
        let va = self.va(pa, src.len())?;
        // SAFETY: `va` covers `src.len()` mapped bytes of coherent GPU-shared RAM.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), va as *mut u8, src.len()) };
        Ok(())
    }

    fn clean_invalidate(&mut self, pa: u64, len: usize) {
        if let Ok(va) = self.va(pa, len) {
            dma_sync_range(va, len);
        }
    }

    /// Firmware and GPU writes are snooped: ordering the read is all a stale line needs.
    fn invalidate_range(&mut self, _pa: u64, _len: usize) {
        dsb_sy();
    }

    fn dsb_sy(&self) {
        dsb_sy();
    }
}

#[derive(Default)]
struct FwBuffers {
    crashlog: Option<(u64, u64)>,
}

impl SystemBuffers for FwBuffers {
    fn map_firmware_wb(&mut self, pa: u64, bytes: u64) -> Result<(), FwError> {
        self.crashlog = Some((pa, bytes));
        Ok(())
    }
    fn buffer_iova(&mut self, _ep: u8, offered: u64, _bytes: u64) -> Result<u64, FwError> {
        if offered == 0 {
            return Err(FwError::Transport("gfx-asc requested host system buffer"));
        }
        Ok(offered)
    }
}

/// Inner mailbox endpoint link (used directly by `GfxHandshake::receive`).
struct AscLink {
    asc: KernelAgxMmio,
    pal: &'static KernelPalTable,
    app: VecDeque<(u8, u64)>,
    traced: u32,
    crashed: bool,
    runtime: bool,
    reply: Option<(u8, u64)>,
}

impl AscLink {
    fn try_send(&mut self, ep: u8, msg: u64) -> Result<(), AgxMemError> {
        GfxAscMailbox::new(&self.asc, &dsb_sy).send_msg(ep, msg)
    }

    fn try_recv(&mut self) -> Option<(u8, u64)> {
        GfxAscMailbox::new(&self.asc, &dsb_sy).try_recv_msg()
    }

    fn delay_us(&self, us: u64) {
        let target = (self.pal.monotonic_ns)().saturating_add(us.saturating_mul(1000));
        while (self.pal.monotonic_ns)() < target {
            core::hint::spin_loop();
        }
    }

    /// Waits up to 100 ms for an inbox slot.
    fn post(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        let deadline = (self.pal.monotonic_ns)().saturating_add(100_000_000);
        loop {
            match self.try_send(ep, msg) {
                Ok(()) => return Ok(()),
                Err(AgxMemError::Busy) if (self.pal.monotonic_ns)() < deadline => self.delay_us(50),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl GfxRtkitTransport for AscLink {
    fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.send_ep(0, (5 << 52) | (u64::from(ep) << 32) | 2)
    }
    fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.send_ep(0, (5 << 52) | (u64::from(ep) << 32) | 1)
    }
    fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        if self.runtime {
            if self.reply.is_some() { return Err(AgxMemError::Busy.into()); }
            return match self.try_send(ep, msg) {
                Err(AgxMemError::Busy) if ep < 0x20 => {
                    // RTKit sends one reply per system message after the handshake.
                    // Stop reading until this reply has a mailbox slot.
                    self.reply = Some((ep, msg));
                    Ok(())
                }
                result => result.map_err(FwError::from),
            };
        }
        self.post(ep, msg)
    }
    fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError> {
        if let Some(pos) = self.app.iter().position(|&(e, _)| e == ep) {
            return Ok(self.app.remove(pos).map(|(_, m)| m));
        }
        Ok(None)
    }
    // The handshake never changes power state on its own link: `KernelRtkitTransport` owns
    // the acknowledgement wait, which must keep answering the system endpoints.
    fn set_iop_power(&mut self, _state: u16) -> Result<(), FwError> {
        Err(FwError::InvalidState)
    }
    fn set_ap_power(&mut self, _state: u16) -> Result<(), FwError> {
        Err(FwError::InvalidState)
    }
    fn delay_ms(&mut self, ms: u32) {
        self.delay_us(u64::from(ms) * 1000);
    }
}

type GfxIrqArmFn = extern "C" fn(*mut u32) -> i32;
type GfxIrqWaitFn = extern "C" fn(u32, i64) -> u32;
type GfxVsyncFn = extern "C" fn(*mut [u64; 2]) -> i32;

/// The kernel's one-shot GFX ASC receive interrupt ([`GfxIrqRecord`]). An `agx-irq` thread
/// sleeps on it and unparks the thread that last drained the mailbox, which re-arms the line
/// once the mailbox is empty again.
struct GfxIrq {
    arm: GfxIrqArmFn,
    wait: GfxIrqWaitFn,
    /// The interrupt count when the line was last armed.
    armed: Option<u32>,
    servicer: Arc<Mutex<Option<Thread>>>,
    servicer_id: Option<ThreadId>,
    /// The `D590` swap clock, when the record has one.
    vsync: Option<GfxVsyncFn>,
}

/// Puts the calling thread, one that carries frames or input, in the UI class.
fn set_ui_class(pal: &KernelPalTable, core_pref: u32) {
    if pal.version < 10 { return; }
    let rc = (pal.thread_set_sched)(SCHED_CLASS_UI, core_pref);
    if rc != 0 { eprintln!("[apple-agx] UI class refused: {rc}"); }
}

impl GfxIrq {
    fn from_store(pal: &'static KernelPalTable, handoff_crc: u32) -> Option<Self> {
        let mut buf = [0u8; GfxIrqRecord::BYTES];
        let key = GFX_IRQ_RECORD_KEY.as_bytes();
        let got = (pal.store_get)(key.as_ptr(), key.len(), buf.as_mut_ptr(), buf.len());
        let record = usize::try_from(got).ok().and_then(|n| GfxIrqRecord::parse(&buf[..n.min(buf.len())], handoff_crc))?;
        // SAFETY: the record carries this boot's handoff CRC, so both addresses are entry points
        // of the resident kernel with the documented signatures.
        let (arm, wait, vsync) = unsafe {
            (
                core::mem::transmute::<usize, GfxIrqArmFn>(record.arm as usize),
                core::mem::transmute::<usize, GfxIrqWaitFn>(record.wait as usize),
                (record.vsync != 0).then(|| core::mem::transmute::<usize, GfxVsyncFn>(record.vsync as usize)),
            )
        };
        let servicer = Arc::new(Mutex::new(None::<Thread>));
        let wake = servicer.clone();
        std::thread::Builder::new()
            .name("agx-irq".into())
            .spawn(move || {
                set_ui_class(pal, CORE_PREF_ANY);
                let mut seen = wait(0, 0);
                loop {
                    let count = wait(seen, -1);
                    if count == seen { continue; }
                    seen = count;
                    if let Some(thread) = wake.lock().ok().and_then(|slot| slot.clone()) {
                        thread.unpark();
                    }
                }
            })
            .map_err(|e| eprintln!("[apple-agx] cannot spawn agx-irq: {e}"))
            .ok()?;
        Some(Self { arm, wait, armed: None, servicer, servicer_id: None, vsync })
    }

    /// Runs on whichever thread just drained the mailbox: it becomes the one to wake, and the
    /// line is re-armed if it fired since it was last armed.
    fn rearm(&mut self) {
        let me = std::thread::current();
        if self.servicer_id != Some(me.id()) {
            self.servicer_id = Some(me.id());
            if let Ok(mut slot) = self.servicer.lock() {
                *slot = Some(me);
            }
        }
        if self.armed == Some((self.wait)(0, 0)) { return; }
        let mut count = 0;
        if (self.arm)(&mut count) == 0 {
            self.armed = Some(count);
        }
    }
}

/// Full `gfx-asc` RTKit transport. Lazily starts the cold ASC and completes `GfxHandshake`
/// on the first `session.boot` transport call — *after* `AgxDevice::boot` has installed
/// `BootImage` into `ROOT_ADDRESS` while the ASC is still halted.
struct KernelRtkitTransport {
    link: AscLink,
    handshake: GfxHandshake,
    buffers: FwBuffers,
    firmware: FirmwareWindow,
    started: bool,
    // The RTKit handshake finishes before AGX opens control and submits its
    // boot barrier. Those doorbells still need synchronous delivery.
    device_ready: Arc<AtomicBool>,
    /// Absent without the kernel record: the HAL's timed poll then services the mailbox.
    irq: Option<GfxIrq>,
}

impl KernelRtkitTransport {
    fn new(asc: KernelAgxMmio, pal: &'static KernelPalTable, data_pa: u64, data_size: u64) -> Self {
        Self {
            link: AscLink { asc, pal, app: VecDeque::new(), traced: 0, crashed: false, runtime: false, reply: None },
            handshake: GfxHandshake::default(),
            buffers: FwBuffers::default(),
            firmware: FirmwareWindow { iova: data_pa, phys: data_pa, bytes: data_size },
            started: false,
            device_ready: Arc::new(AtomicBool::new(false)),
            irq: None,
        }
    }

    fn pump(&mut self) {
        self.drain(false);
    }

    /// Queues application traffic and answers the system endpoints. With `mgmt`, the first
    /// endpoint-`0` message is returned to the caller instead.
    fn drain(&mut self, mgmt: bool) -> Option<u64> {
        self.link.runtime = self.device_ready.load(Ordering::Acquire);
        if let Some((ep, msg)) = self.link.reply {
            if self.link.try_send(ep, msg).is_err() { return None; }
            self.link.reply = None;
        }
        while let Some((ep, msg)) = self.link.try_recv() {
            if ep >= 0x20 {
                // At runtime the RX rings carry the actual events. Doorbells
                // only signal that the rings need servicing on this turn.
                if self.link.runtime && ep == EP_DOORBELL { continue; }
                self.link.app.push_back((ep, msg));
                continue;
            }
            if mgmt && ep == 0 {
                return Some(msg);
            }
            if self.link.traced < SYSTEM_TRACE_LINES {
                self.link.traced += 1;
            }
            if ep == 1 && self.handshake.ready() {
                self.link.crashed = true;
                eprintln!("[apple-agx] gfx-asc reported crashlog ep=1 msg={msg:#018x}");
            }
            let _ = self
                .handshake
                .receive(&mut self.link, &mut self.buffers, &self.firmware, ep, msg);
            if self.link.reply.is_some() { break; }
        }
        // A message left behind by a deferred reply holds the level, so the re-armed line
        // fires again at once and the next turn drains it.
        if let Some(irq) = self.irq.as_mut().filter(|_| self.link.runtime) {
            irq.rearm();
        }
        None
    }

    fn ensure_started(&mut self) -> Result<(), FwError> {
        if self.started {
            return Ok(());
        }
        {
            let mut mailbox = GfxAscMailbox::new(&self.link.asc, &dsb_sy);
            if mailbox.is_cpu_running() {
                return Err(FwError::Transport("gfx-asc already running before AgxDevice::boot"));
            }
            mailbox.enable_outbox();
            mailbox.start_cpu();
        }
        for _ in 0..=2 * POLLS {
            self.pump();
            if self.handshake.ready() {
                self.started = true;
                return Ok(());
            }
            self.link.delay_us(POLL_US);
        }
        Err(FwError::Timeout)
    }
}

impl GfxRtkitTransport for KernelRtkitTransport {
    fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.ensure_started()?;
        self.link.start_endpoint(ep)
    }
    fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
        self.link.stop_endpoint(ep)
    }
    fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        self.ensure_started()?;
        // The HAL holds its shared state here. Return Busy without writing
        // either mailbox word. AgxDevice retains pending work and control
        // kicks and retries them on the next service turn.
        if ep == EP_DOORBELL && self.device_ready.load(Ordering::Acquire) {
            if self.link.reply.is_some() { return Err(AgxMemError::Busy.into()); }
            return self.link.try_send(ep, msg).map_err(FwError::from);
        }
        self.link.send_ep(ep, msg)
    }
    fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError> {
        self.ensure_started()?;
        self.pump();
        if self.link.crashed { return Err(FwError::Transport("gfx-asc reported a crash")); }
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
            self.link.delay_us(1000);
        }
    }
    fn poll_wait(&mut self) {
        self.pump();
        self.link.delay_us(POLL_US);
    }
}

impl RtkitMgmt for KernelRtkitTransport {
    fn post(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        // A deferred system reply keeps its place ahead of the request.
        if let Some((reply_ep, reply)) = self.link.reply.take() {
            self.link.post(reply_ep, reply)?;
        }
        self.link.post(ep, msg)
    }
    fn next_mgmt(&mut self) -> Option<u64> {
        self.drain(true)
    }
    fn pause(&mut self) {
        self.link.delay_us(POLL_US);
    }
}

/// What paces the display clock besides the monitor's own rate.
#[derive(Clone, Copy)]
enum Pacing {
    Monitor,
    /// `MAKEPAD_DISPLAY_HZ`.
    Fixed(u64),
}

impl Pacing {
    /// The clock period for a mode of `mode_mhz` (0: unknown); None leaves the clock alone.
    fn period_ns(self, mode_mhz: u32) -> Option<u64> {
        match self {
            Self::Fixed(hz) => Some(1_000_000_000 / hz),
            Self::Monitor => (mode_mhz != 0).then(|| 1_000_000_000_000 / u64::from(mode_mhz)),
        }
    }
}

type HdmiSetModeFn = extern "C" fn(u32, u32, *mut AppleAppliedMode) -> i32;

/// The kernel's `MKPADM01` record of the monitor, kept current as mode requests settle.
struct DisplayCatalog {
    header: AppleDisplayCatalog,
    modes: Vec<AppleDisplayModeEntry>,
    set_mode: Option<HdmiSetModeFn>,
}

impl DisplayCatalog {
    /// None when the kernel published no catalog: the display then has one fixed mode.
    fn read(h: &AppleHandoff) -> Option<Self> {
        let bytes = std::fs::read(APPLE_DISPLAY_MODES_KEY).ok()?;
        let (header, modes) = match AppleDisplayCatalog::decode(&bytes) {
            Ok(catalog) => catalog,
            Err(e) => {
                eprintln!("[apple-agx] invalid {APPLE_DISPLAY_MODES_KEY}: {e:?}");
                return None;
            }
        };
        // A record another boot left names that kernel's callback and that boot's monitor.
        if header.handoff_crc != h.crc() {
            eprintln!("[apple-agx] {APPLE_DISPLAY_MODES_KEY} belongs to another boot; ignored");
            return None;
        }
        if modes.is_empty() {
            return None;
        }
        let set_mode = (header.hdmi_set_mode_delta != 0 && h.seam_faults_fn != 0).then(|| {
            let address = h.seam_faults_fn.wrapping_add_signed(header.hdmi_set_mode_delta.into());
            // SAFETY: both CRC-checked records come from the resident kernel, which publishes
            // this callback of the fixed `AppleAppliedMode` ABI relative to its seam counter.
            unsafe { core::mem::transmute::<u64, HdmiSetModeFn>(address) }
        });
        Some(Self { header, modes: modes.iter().collect(), set_mode })
    }

    fn mode(&self, index: u32) -> Option<AgxMode> {
        self.modes.get(index as usize).map(|m| (m.width, m.height, m.refresh_mhz))
    }

    fn active(&self) -> AgxMode {
        self.mode(self.header.active_index).unwrap_or((self.header.output_width, self.header.output_height, 0))
    }
}

fn framebuffer(fb: &AppleHandoffFb) -> AgxFramebuffer {
    let format = if fb.format == APPLE_FB_FORMAT_RGBA8 {
        PixelFormat::R8G8B8A8Unorm
    } else {
        PixelFormat::B8G8R8A8Unorm
    };
    AgxFramebuffer { pa: fb.pa, gpu_va: fb.gpu_va, width: fb.width, height: fb.height, stride: fb.stride, format }
}

struct KernelHdmiScanout {
    buffers: Vec<AgxFramebuffer>,
    acquire: HdmiAcquireFn,
    present: HdmiPresentFn,
    release: HdmiReleaseFn,
    catalog: Option<DisplayCatalog>,
    pacing: Pacing,
    vsync: Option<GfxVsyncFn>,
}

// SAFETY: kernel callbacks exchange slot ownership atomically with the display service.
unsafe impl Send for KernelHdmiScanout {}

impl KernelHdmiScanout {
    fn from_handoff(h: &AppleHandoff, pacing: Pacing) -> Result<Self, String> {
        if h.hdmi_acquire_fn == 0 || h.hdmi_present_fn == 0 || h.hdmi_release_fn == 0 {
            return Err("incomplete AppleHandoff HDMI swapchain callbacks".into());
        }
        let buffers: Vec<_> = h.fbs_slice().iter().map(framebuffer).collect();
        if buffers.len() < 2 {
            return Err("AppleHandoff requires at least 2 scanout buffers".into());
        }
        // SAFETY: kernel-published C-ABI callbacks verified by CRC-32 envelope.
        let (acquire, present, release) = unsafe {
            (
                core::mem::transmute::<usize, HdmiAcquireFn>(h.hdmi_acquire_fn as usize),
                core::mem::transmute::<usize, HdmiPresentFn>(h.hdmi_present_fn as usize),
                core::mem::transmute::<usize, HdmiReleaseFn>(h.hdmi_release_fn as usize),
            )
        };
        let catalog = DisplayCatalog::read(h);
        if let Some(c) = &catalog {
            let (width, height, mhz) = c.active();
            println!(
                "[apple-agx] monitor {:?} {width}x{height}@{}.{:03} Hz, {} modes, modesetting={}",
                c.header.name(), mhz / 1000, mhz % 1000, c.modes.len(), c.set_mode.is_some()
            );
        }
        Ok(Self { buffers, acquire, present, release, catalog, pacing, vsync: None })
    }

    /// Follows the display an applied mode request left. The swapchain is replaced only when
    /// the kernel reports a new one.
    fn adopt(&mut self, applied: &AppleAppliedMode) {
        let Some(catalog) = &mut self.catalog else { return };
        let mode = (applied.output_width, applied.output_height, applied.refresh_mhz);
        let active = catalog.modes.iter().position(|m| (m.width, m.height, m.refresh_mhz) == mode);
        catalog.header.generation = applied.generation;
        catalog.header.active_index = active.map_or(applied.active_index, |i| i as u32);
        (catalog.header.output_width, catalog.header.output_height) = (applied.output_width, applied.output_height);
        if let Some(fb) = applied.fbs_slice().first() {
            (catalog.header.render_width, catalog.header.render_height) = (fb.width, fb.height);
            self.buffers = applied.fbs_slice().iter().map(framebuffer).collect();
        }
    }
}

impl AgxScanoutTarget for KernelHdmiScanout {
    fn buffers(&self) -> &[AgxFramebuffer] {
        &self.buffers
    }
    fn acquire(&mut self) -> Result<Option<usize>, String> {
        let slot = (self.acquire)();
        Ok((slot >= 0).then_some(slot as usize))
    }
    fn present(&mut self, index: usize) -> Result<(), String> {
        if (self.present)(index as u32) == 0 {
            Ok(())
        } else {
            Err(format!("HDMI swapchain present({index}) failed"))
        }
    }
    fn release(&mut self, index: usize) {
        (self.release)(index as u32);
    }
    fn display(&self) -> Option<AgxDisplay> {
        let c = self.catalog.as_ref()?;
        let active = c.active();
        Some(AgxDisplay {
            generation: c.header.generation.into(),
            monitor: c.header.name().into(),
            fingerprint: c.header.fingerprint,
            active,
            native: c.mode(c.header.native_index),
            modes: c.modes.iter().map(|m| (m.width, m.height, m.refresh_mhz)).collect(),
            period_ns: self.pacing.period_ns(active.2).unwrap_or(16_666_667),
        })
    }
    /// The kernel's watchdog then records the crash and resets the machine.
    fn gpu_lost(&mut self) {
        (self.release)(APPLE_GPU_LOST_SLOT);
    }
    fn vsync_clock(&self) -> Option<makepad_os_hal_agx::VsyncClock> {
        let read = self.vsync?;
        Some(Arc::new(move || {
            let mut out = [0u64; 2];
            // The kernel fills both words or answers -EAGAIN before the first swap.
            (read(&mut out) == 0).then_some((out[0], out[1]))
        }))
    }

    fn set_mode(&mut self, mode: AgxMode) -> Result<AgxModeChange, String> {
        let catalog = self.catalog.as_ref().ok_or("this display has no modesetting")?;
        let set_mode = catalog.set_mode.ok_or("this display has no modesetting")?;
        let entry = catalog.modes.iter().find(|m| (m.width, m.height, m.refresh_mhz) == mode)
            .ok_or("the monitor does not offer this mode")?;
        let mut applied = AppleAppliedMode::default();
        let code = set_mode(entry.timing_id, entry.color_id, &mut applied);
        match code {
            APPLE_SET_MODE_PENDING => Ok(AgxModeChange::Pending),
            APPLE_SET_MODE_DONE => {
                self.adopt(&applied);
                Ok(AgxModeChange::Applied)
            }
            // The kernel kept, or restored, the mode and the swapchain this side knows.
            _ => Err(apple_set_mode_error(code).into()),
        }
    }
}

struct PalAgxInput {
    pal: &'static KernelPalTable,
    inbox: Option<makepad_os_hal_agx::AgxInputInbox>,
}

impl AgxInputPoller for PalAgxInput {
    fn set_session(&mut self, owner: Option<u32>) {
        if let Some(inbox) = &self.inbox { inbox.set_session(owner); }
    }

    /// The kernel's watchdog resets a machine whose desktop pump stops polling for 22 s. Without
    /// the reader thread nothing rings for a key, so the pump looks at every display period.
    fn poll_every_ns(&self) -> Option<u64> {
        Some(if self.inbox.is_some() { 5_000_000_000 } else { 16_666_667 })
    }

    fn poll_events(&mut self, out: &mut [AgxInputEvent]) -> usize {
        if let Some(inbox) = &mut self.inbox {
            if let Some(n) = inbox.drain(out) {
                // Report this desktop pump even when the input worker is asleep.
                // A zero-capacity poll cannot consume the next physical event.
                (self.pal.input_poll_events)(std::ptr::null_mut(), 0, 0);
                return n;
            }
            self.inbox = None;
        }
        read_input(self.pal, out, 0)
    }
}

fn read_input(pal: &'static KernelPalTable, out: &mut [AgxInputEvent], timeout_ns: i64) -> usize {
        if out.is_empty() {
            return 0;
        }
        let mut raw = [VirtioInputEvent::default(); 64];
        let want = out.len().min(raw.len());
        let n = loop {
            let n = (pal.input_poll_events)(raw.as_mut_ptr(), want, timeout_ns);
            if n != -4 || timeout_ns == 0 { break n; } // EINTR
        };
        if n <= 0 {
            return 0;
        }
        let count = (n as usize).min(want);
        for i in 0..count {
            out[i] = AgxInputEvent {
                event_type: raw[i].event_type,
                code: raw[i].code,
                value: raw[i].value,
            };
        }
        count
}

fn perf_levels() -> Vec<PerfLevel> {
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
                freq_a_mhz: state.freq_mhz,
                freq_b_mhz: state.freq_mhz,
                core_mv: state.volt_mv,
                sram_mv: state.volt_mv.max(780),
                relative_a: relative,
                relative_b: relative,
                index_a: index,
                index_b: index,
            });
            last_mv = state.volt_mv;
        }
    }
    levels
}

/// Routes generic `mkp_input_inject` evdev-style pointer/button/scroll/key events into `AgxBackend`.
fn inject_agx_input(event_type: u16, code: u16, value: i32) {
    makepad_os_hal_agx::inject_input_event(AgxInputEvent { event_type, code, value });
    if event_type == 0 {
        Hal::global().wake();
    }
}

/// Resident implementation of the optional outbound record accelerator.
unsafe extern "C" fn aes128_gcm_ctr(keys: *const u8, nonce: *const u8, data: *mut u8, len: usize) -> i32 {
    if keys.is_null() || nonce.is_null() || data.is_null() || len == 0 || len > (1 << 14) + 1 {
        return 0;
    }
    // SAFETY: the TLS adapter lends 11 expanded round keys, a 12-byte nonce and
    // an exclusive payload slice for this call. JIT key alignment may differ.
    let (keys, nonce, data) = unsafe {
        (keys.cast::<[u128; 11]>().read_unaligned(), &*nonce.cast::<[u8; 12]>(), std::slice::from_raw_parts_mut(data, len))
    };
    if !crate::apple_aes::xor(&keys, nonce, data) {
        return 0;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.load(Ordering::Relaxed) && !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!("[apple-net] hardware AES-128 active on outbound TLS records");
    }
    1
}

/// Reads `/sys/apple-handoff` and registers `makepad_os_hal_agx` (`backend_id::AGX`,
/// `dialect::AGX`) + HDMI swapchain + M4 USB-C HID + optional zero-copy `SCALER0 + AVE`
/// hardware video encoder on `Hal::global()` and `hwenc_bridge`.
pub fn init_apple_agx(pal: &'static KernelPalTable) -> Result<(), String> {
    let bytes = std::fs::read(APPLE_HANDOFF_KEY)
        .map_err(|e| format!("failed to read {APPLE_HANDOFF_KEY}: {e}"))?;
    let handoff = AppleHandoff::from_bytes(&bytes)
        .map_err(|e| format!("invalid {APPLE_HANDOFF_KEY}: {e:?}"))?;

    let mut reg_err: Option<String> = None;
    AGX_REGISTERED.call_once(|| {
        if !makepad_os_std_shim::register_host_symbol("mkp_aes128_gcm_ctr_v1", aes128_gcm_ctr as *const () as usize) {
            eprintln!("[apple-net] no host symbol slot for hardware AES-128");
        }
        crate::set_input_inject_hook(inject_agx_input);
        #[cfg(feature = "relax")]
        {
            use crate::apple_video_bridge::{init_apple_video_encoder, PresentedSurface};
            // The media records name this boot's handoff: an earlier kernel's entry points stay in the store.
            let handoff_crc = handoff.crc();
            match init_apple_video_encoder(pal, handoff_crc, || {
                let guard = makepad_os_hal_agx::try_read_presented_surface()?;
                let s = guard.surface;
                Some((PresentedSurface {
                    phys_addr: s.phys_addr,
                    width: s.width,
                    height: s.height,
                    stride_bytes: s.stride_bytes,
                    frame: s.frame,
                    present_ns: s.present_ns,
                }, guard))
            }) {
                Ok(vh) => {
                    let hevc = vh.flags & makepad_os_apple_core::video_handoff::APPLE_VIDEO_FLAG_HEVC != 0;
                    println!(
                        "[apple-video] registered zero-copy SCALER0+AVE {} encoder ({}x{}, {} kbps, chip={:#x})",
                        if hevc { "H.265" } else { "H.264" }, vh.max_width, vh.max_height, vh.nominal_kbps, vh.chip_id
                    );
                }
                Err(e) => {
                    println!("[apple-video] hardware video encoder not active: {e}");
                }
            }
            match crate::apple_avd_bridge::init_apple_avd_decoder(pal, handoff_crc) {
                Ok(ah) => {
                    println!(
                        "[apple-avd] registered Direct-AP AVD v4 hardware video decoder (ver={:#x} codecs={:#x} max={}x{} chip={:#x})",
                        ah.avd_version, ah.codec_mask, ah.max_width, ah.max_height, ah.chip_id
                    );
                }
                Err(e) => {
                    println!("[apple-avd] hardware AVD v4 decoder not active: {e}");
                }
            }
        }
        let pacing = match std::env::var("MAKEPAD_DISPLAY_HZ")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&hz| (30..=240).contains(&hz))
        {
            Some(hz) => Pacing::Fixed(hz),
            // DeskLink encodes the surface HDMI presents, at the monitor's rate.
            None => Pacing::Monitor,
        };
        if let Some(fb0) = handoff.fbs_slice().first() {
            println!(
                "[apple-agx] handoff chip={:#x} {}x{}x{} windows={} turbo={:?}",
                handoff.chip_id,
                fb0.width,
                fb0.height,
                handoff.fb_count,
                handoff.window_count,
                handoff.turbo_mode_opt(),
            );
        }
        let physical_input = std::sync::OnceLock::new();
        makepad_os_hal_agx::open_shader_cache(std::path::Path::new("/cache/agx_isa"));
        makepad_os_hal_agx::register(Hal::global(), move |ctx| {
            let sgx = KernelAgxMmio::from_handoff(&handoff, handoff.sgx_va, handoff.sgx_len)?;
            let asc = KernelAgxMmio::from_handoff(&handoff, handoff.asc_va, handoff.asc_len)?;
            let mut ram = KernelUatMem::from_handoff(&handoff, pal)?;
            let mut scanout = KernelHdmiScanout::from_handoff(&handoff, pacing)?;
            let mut transport = KernelRtkitTransport::new(asc, pal, handoff.data_pa, handoff.data_size);
            transport.irq = GfxIrq::from_store(pal, handoff.crc());
            scanout.vsync = transport.irq.as_ref().and_then(|irq| irq.vsync);
            let completion_irq = transport.irq.is_some();
            println!(
                "[apple-agx] gfx-asc receive {}",
                if transport.irq.is_some() { "interrupt-driven" } else { "polled (no kernel IRQ record)" }
            );
            let device_ready = transport.device_ready.clone();

            // Seed the firmware control-aperture L1 -> shared L2 entry and cold handoff page
            // while `gfx-asc` is still halted (matches verified `apple_gpu::Live::install`).
            let l1_entry = GFX_SHARED_REGION_PA + ((ROOT_ADDRESS >> 36) & 63) * 8;
            if ram.read_u64(l1_entry).map_err(|e| format!("AGX root read: {e:?}"))? == 0 {
                ram.write_u64(l1_entry, GFX_SHARED_L2_PA | SHARED_L2_DESCRIPTOR)
                    .map_err(|e| format!("AGX root seed: {e:?}"))?;
            }
            initialize_cold_handoff(&mut ram, GFX_HANDOFF_PA)
                .map_err(|e| format!("AGX cold handoff: {e:?}"))?;

            let info = SgxRegs::new(&sgx).read_chip_info();
            let revision = (info[0] >> 8) as u8;
            let levels = perf_levels();
            let base = levels
                .iter()
                .position(|l| l.index_a == GPU_PERF_BASE_PSTATE as u32)
                .unwrap_or(1) as u32;
            let entropy = ((pal.monotonic_ns)() & 0xffff_ffff) as u32;
            let config = BootConfig {
                revision,
                period_ms: 8,
                max_power_mw: 22_000,
                base_pstate: base,
                levels: &levels,
                meta_sw_interrupt: META_SW_IRQ1_BASE,
                active_mcc: 3,
                entropy,
                policy: ThermalPolicy::g16_default(8, handoff.turbo_mode_opt()),
            };
            let t0 = (pal.monotonic_ns)();
            let device = AgxDevice::boot(
                sgx,
                ram,
                transport,
                handoff.ttbat_pa,
                handoff.root_pa,
                &config,
                POLLS,
            )
            .map_err(|e| format!("AGX G16G boot failed: {e:?}"))?;
            device_ready.store(true, Ordering::Release);
            let boot_ms = (pal.monotonic_ns)().saturating_sub(t0) / 1_000_000;
            println!(
                "[apple-agx] G16G booted in {boot_ms} ms (rev={revision:#x} base_pstate={base})"
            );
            let mut device = device;
            if handoff.gpu_trace_v1_delta != 0 && handoff.seam_faults_fn != 0 {
                let address = handoff.seam_faults_fn.wrapping_add_signed(handoff.gpu_trace_v1_delta.into());
                // SAFETY: this CRC-checked handoff is installed by the resident kernel.
                // The optional relative callback uses the fixed v1 row ABI for this boot.
                let sink = unsafe { std::mem::transmute::<u64, makepad_os_apple_core::apple_trace::GpuSink>(address) };
                device.set_trace_sink(sink);
            }
            let backend = AgxBackend::new(device, scanout)?;
            let inbox = physical_input.get_or_init(|| {
                // The reader's first call is the first thing its thread does.
                let mut classed = false;
                makepad_os_hal_agx::AgxInputInbox::start(ctx.sessions.clone(), move |out| {
                    if !std::mem::replace(&mut classed, true) { set_ui_class(pal, CORE_PREF_ANY); }
                    read_input(pal, out, -1)
                })
                    .map_err(|e| eprintln!("[apple-agx] HID input worker: {e}")).ok()
            }).clone();
            let backend = backend
                .with_input(PalAgxInput { pal, inbox })
                .with_completion_irq(completion_irq)
                .with_worker_setup(move || set_ui_class(pal, CORE_PREF_PREFER_BIG))
                .with_worker(ctx.sessions.clone(), ctx.notify.clone())?;
            #[cfg(all(feature = "relax", feature = "vm-host", not(test)))]
            crate::makepados_vm::register(&backend);
            Ok(backend)
        });
        std::env::set_var("MAKEPAD_HAL_BACKEND", "agx");
        // Until the backend opens and reads the monitor's own rate.
        if let Some(period_ns) = pacing.period_ns(0) {
            makepad_os_hal_agx::set_display_period_ns(period_ns);
        }
        reg_err = None;
    });
    if let Some(err) = reg_err {
        return Err(err);
    }
    Ok(())
}
